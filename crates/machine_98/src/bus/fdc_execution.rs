//! PC-98 adapter of the floppy execution phase sequencer.
//!
//! Each FDC interface owns a [`FdcSequencer`]. The adapter converts CPU cycles
//! to drive time and schedules one event at the earliest due item of both
//! sequencers. It moves each data byte between the data register and memory
//! through DMA channel 2, signals the terminal count of the DMA wrap, stores
//! written sectors and raises the interrupt of the interface. It passes SEEK,
//! RECALIBRATE and the reset bit of the control port to the sequencer. Before
//! each command byte it passes the track 0 signals of the drive carriages to
//! the controller. When the controller turns idle it delivers the Seek End
//! statuses that waited. A motor start or stop and a disk insertion let the
//! sequencers follow the new spindle speed or disk.
//!
//! The four drives share one motor signal. In the 640 KB interface mode MTON
//! controls it. In the 1 MB interface mode the [`MotorWiring`] of the model
//! decides. The PC-9801 models turn the disk in FD1155D drives. The PC-9821
//! models use the fixed-delay profile.

use common::{
    MachineModel, TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField,
    TraceValue, trace_id,
};
use device::{
    floppy_drive::{DriveModel, MediaDensity},
    upd765a_fdc::{
        FdcCommand, FdcPhase, FloppyController, SeekTarget,
        sequencer::{
            FORMAT_ID_BYTES, FdcSequencer, SequencerAction, SequencerMedium, SequencerTiming,
        },
    },
};

use crate::{Pc9801Bus, TraceSink, scheduler::Event98};

/// Nanoseconds per second.
const NANOSECONDS_PER_SECOND: u128 = 1_000_000_000;

/// NEC FD1155D 5.25-inch dual mode drive of the PC-9801.
///
/// - Revolution: the median measured on a PC-9801VM2 (360.01 rpm).
/// - Spin-up 500 ms and coast-down 1 s: assumed typical values of a
///   5.25-inch drive.
/// - Rotor step time 2.9 ms: fitted to a PC-9801VM2. Steps 3 ms apart arrive.
///   From rest, 40 steps 2 ms apart end after 29 cylinders and 40 steps 1 ms
///   apart outward after 15 cylinders. Inward at 1 ms the PC-9801VM2 ends
///   after 11 cylinders and the model after 15.
/// - Phase count 4: assumed. It sets the pull-out limit to a lag of 2 steps.
///   The run-on after the loss of synchronism and the restart from the stop
///   position are a rule fitted to the measured end cylinders.
/// - One step per cylinder: assumed.
/// - Step settle 15 ms: assumed. A PC-9801VM2 reads 19 ms after the last
///   step, which bounds it from above.
/// - Head load settle 12 ms: bounded by a PC-9801VM2 with HLT=01h. Its first
///   READ ID after a seek misses an ID 11.1 ms after the start of the head
///   load and reads an ID 12.9 ms after it.
/// - Last cylinder 83: an assumption.
pub(crate) const FD1155D: DriveModel = DriveModel {
    revolution_nanoseconds: 166_666_000,
    spin_up_nanoseconds: 500_000_000,
    coast_down_nanoseconds: 1_000_000_000,
    high_density_bits_per_second: 500_000,
    double_density_bits_per_second: 300_000,
    rotor_step_time_nanoseconds: 2_900_000,
    stepper_phase_count: 4,
    stepper_steps_per_cylinder: 1,
    step_settle_nanoseconds: 15_000_000,
    head_load_settle_nanoseconds: 12_000_000,
    last_cylinder: 83,
};

/// Fixed delay of the PC-9821 models from the last command byte to the
/// execution step, and from the result phase to the interrupt.
const FIXED_DELAY_CYCLES: u64 = 512;

/// Fixed delay of the PC-9821 models from the last byte of SEEK or
/// RECALIBRATE to the Seek End interrupt.
const FIXED_SEEK_DELAY_CYCLES: u64 = 5000;

/// Control port bit 3: MTON, the spindle motor control.
const FDC_CONTROL_MOTOR_ON: u8 = 0x08;

/// Port BEh bit 2: EMTON, which enables MTON in the 1 MB interface mode.
const FDC_MEDIA_ENABLE_MOTOR_ON: u8 = 0x04;

/// DMA access control bit that limits DMA addresses to 20 bits.
const DMA_ACCESS_CONTROL_20BIT: u8 = 0x04;

/// Address mask of a 20-bit DMA access.
const DMA_ADDRESS_MASK_20BIT: u32 = 0xF_FFFF;

/// Port BEh bit of the 2HD mode of the dual mode drives.
const FDC_MEDIA_HIGH_DENSITY: u8 = 0x02;

/// FDD timing profile of a machine model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloppyTiming {
    /// The FD1155D drives turn the disk under the head of the uPD765A. The
    /// execution phase follows the rotation and the data rate, and the MSR
    /// shows the command and result phase latencies.
    Rotational,
    /// Every execution step completes after fixed delays.
    FixedDelay,
}

impl FloppyTiming {
    /// Returns the FDD timing profile of a machine model.
    pub(crate) const fn of_model(model: MachineModel) -> Self {
        match model {
            MachineModel::PC9801F
            | MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA => Self::Rotational,
            MachineModel::PC9821AS | MachineModel::PC9821AP => Self::FixedDelay,
        }
    }

    /// Returns the sequencer timing of the profile at a CPU clock.
    pub(crate) fn sequencer_timing(self, cpu_clock_hz: u32) -> SequencerTiming {
        match self {
            Self::Rotational => SequencerTiming::upd765a(&FD1155D),
            Self::FixedDelay => SequencerTiming::fixed_delay(
                cycles_nanoseconds(FIXED_DELAY_CYCLES, cpu_clock_hz),
                cycles_nanoseconds(FIXED_SEEK_DELAY_CYCLES, cpu_clock_hz),
            ),
        }
    }
}

/// Wiring of the MTON bit of the 1 MB interface mode of a machine model. In
/// the 640 KB interface mode MTON always controls the spindle motors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MotorWiring {
    /// The motors always run in the 1 MB interface mode.
    AlwaysOn,
    /// MTON controls the motors in the 1 MB interface mode when EMTON is set.
    /// Without EMTON the motors run.
    EnabledByEmton,
}

impl MotorWiring {
    /// Returns the motor wiring of a machine model. The PC-9801VM2 and VX2
    /// lineage ignores MTON in the 1 MB interface mode (undoc98 io_fdd.txt,
    /// measured on a PC-9801VM2).
    pub(crate) const fn of_model(model: MachineModel) -> Self {
        match model {
            MachineModel::PC9801VM | MachineModel::PC9801VX => Self::AlwaysOn,
            MachineModel::PC9801F
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => Self::EnabledByEmton,
        }
    }
}

/// Returns the drive time of a CPU cycle count in nanoseconds.
fn cycles_nanoseconds(cycles: u64, cpu_clock_hz: u32) -> u64 {
    (u128::from(cycles) * NANOSECONDS_PER_SECOND / u128::from(cpu_clock_hz)) as u64
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Starts the execution phase of a data command of an interface.
    pub(super) fn start_fdc_execution(&mut self, interface: u8) {
        self.floppy.set_active_interface(interface);
        if self.floppy.active_fdc().state.active_command == FdcCommand::ReadData {
            self.trace_fdc_read();
        }
        let now = self.fdc_now();
        let density = self.fdc_density();
        self.fdc_sequencers[usize::from(interface)].start(now, density);
        self.handle_fdc_execution();
    }

    /// Runs every due step of both sequencers and schedules the next one.
    pub(super) fn handle_fdc_execution(&mut self) {
        let now = self.fdc_now();
        for interface in 0..2u8 {
            let index = usize::from(interface);
            while let Some(due) = self.fdc_sequencers[index].next_due() {
                if due > now {
                    break;
                }
                let density = self.fdc_density();
                let drive = self.floppy.interface_fdc_mut(interface).current_drive();
                let (fdc, image) = self.floppy.interface_fdc_with_image_mut(interface, drive);
                let mut medium = SequencerMedium {
                    image,
                    drives: &mut self.floppy_drives,
                    density,
                };
                let action = self.fdc_sequencers[index].advance(now, fdc, &mut medium);
                self.perform_fdc_sequencer_action(interface, drive, action);
            }
        }
        self.schedule_fdc_execution();
    }

    /// Schedules the execution event at the earliest due step of both
    /// sequencers.
    fn schedule_fdc_execution(&mut self) {
        let next_due = self
            .fdc_sequencers
            .iter()
            .filter_map(FdcSequencer::next_due)
            .min();
        match next_due {
            Some(due) => {
                let cycle = self.nanoseconds_cycle(due);
                self.scheduler.schedule(Event98::FdcExecution, cycle);
            }
            None => self.scheduler.cancel(Event98::FdcExecution),
        }
        self.update_next_event_cycle();
    }

    /// Returns the drive time of the current CPU cycle.
    fn fdc_now(&self) -> u64 {
        cycles_nanoseconds(self.current_cycle, self.clocks.cpu_clock_hz)
    }

    /// Starts SEEK or RECALIBRATE of an interface on a drive.
    pub(super) fn start_fdc_seek(&mut self, interface: u8, drive: usize, target: SeekTarget) {
        let now = self.fdc_now();
        let density = self.fdc_density();
        let fdc = self.floppy.interface_fdc_mut(interface);
        let action = self.fdc_sequencers[usize::from(interface)].start_seek(
            now,
            fdc,
            drive,
            target,
            density,
            &mut self.floppy_drives,
        );
        self.perform_fdc_sequencer_action(interface, drive, action);
        self.handle_fdc_execution();
    }

    /// Writes the data register of an interface. The track 0 signals of the
    /// drives reach the controller first. A write that returns the controller
    /// to idle delivers the waiting Seek End statuses.
    pub(super) fn write_fdc_data(&mut self, interface: u8, value: u8) {
        let now = self.fdc_now();
        let fdc = self.floppy.interface_fdc_mut(interface);
        for (drive, floppy_drive) in self.floppy_drives.iter().enumerate() {
            fdc.set_track_zero_line(drive, floppy_drive.at_track_zero(now));
        }
        let phase_before = fdc.state.phase;
        let action = fdc.write_data(value);
        self.note_fdc_data_write(interface, phase_before);
        self.handle_fdc_action(action, interface);
        self.deliver_waiting_fdc_statuses(interface);
    }

    /// Delivers the Seek End statuses that waited for the controller to turn
    /// idle and raises the interrupt for them.
    pub(super) fn deliver_waiting_fdc_statuses(&mut self, interface: u8) {
        let fdc = self.floppy.interface_fdc_mut(interface);
        if fdc.state.phase == FdcPhase::Idle
            && fdc.has_waiting_drive_status()
            && fdc.release_waiting_drive_statuses()
        {
            self.raise_fdc_ready_change_interrupt(interface);
        }
    }

    /// Writes the control port of an interface. The reset signal goes to the
    /// sequencer, and MTON to the spindle motors.
    pub(super) fn write_fdc_control(&mut self, interface: u8, value: u8) {
        let now = self.fdc_now();
        let density = self.fdc_density();
        let index = usize::from(interface);
        let fdc = self.floppy.interface_fdc_mut(interface);
        fdc.write_control(value);
        if fdc.reset_asserted_by_control() {
            self.fdc_sequencers[index].assert_reset(fdc);
        }
        if fdc.reset_released_by_control() {
            self.fdc_sequencers[index].release_reset(now, density);
        }
        self.update_floppy_motor();
        self.handle_fdc_execution();
    }

    /// Returns whether the motor control of the active interface mode powers
    /// the spindle motors.
    fn floppy_motor_requested(&self) -> bool {
        if !self.floppy.port_exc_is_1mb() {
            return self.floppy.fdc_640k().state.control & FDC_CONTROL_MOTOR_ON != 0;
        }
        match MotorWiring::of_model(self.machine_model) {
            MotorWiring::AlwaysOn => true,
            MotorWiring::EnabledByEmton => {
                self.floppy.fdc_media() & FDC_MEDIA_ENABLE_MOTOR_ON == 0
                    || self.floppy.fdc_1mb().state.control & FDC_CONTROL_MOTOR_ON != 0
            }
        }
    }

    /// Powers the spindle motors of all drives on or off as the motor control
    /// requests. The sequencers follow the new spindle speed.
    pub(super) fn update_floppy_motor(&mut self) {
        self.handle_fdc_execution();
        let now = self.fdc_now();
        let requested = self.floppy_motor_requested();
        let mut changed = false;
        for drive in &mut self.floppy_drives {
            changed |= drive.spindle().motor_on() != requested;
            if requested {
                drive.start_motor(now);
            } else {
                drive.stop_motor(now);
            }
        }
        if changed {
            self.follow_fdc_spindles();
        }
    }

    /// Lets both sequencers follow a change of the spindle speed or of a
    /// disk.
    pub(super) fn follow_fdc_spindles(&mut self) {
        let now = self.fdc_now();
        let density = self.fdc_density();
        for interface in 0..2u8 {
            let drive = self.floppy.interface_fdc_mut(interface).current_drive();
            let (fdc, image) = self.floppy.interface_fdc_with_image_mut(interface, drive);
            let mut medium = SequencerMedium {
                image,
                drives: &mut self.floppy_drives,
                density,
            };
            self.fdc_sequencers[usize::from(interface)].follow_spindle(now, fdc, &mut medium);
        }
        self.schedule_fdc_execution();
    }

    /// Returns the media density of the data rate port BEh selects.
    fn fdc_density(&self) -> MediaDensity {
        if self.floppy.effective_fdc_media() & FDC_MEDIA_HIGH_DENSITY != 0 {
            MediaDensity::High
        } else {
            MediaDensity::Double
        }
    }

    /// Performs the action of a sequencer step of an interface.
    fn perform_fdc_sequencer_action(
        &mut self,
        interface: u8,
        drive: usize,
        action: SequencerAction,
    ) {
        match action {
            SequencerAction::None => {}
            SequencerAction::TransferByte => {
                self.floppy.record_drive_access();
                if self.floppy.interface_fdc_mut(interface).state.nd {
                    self.raise_pic_irq(FloppyController::interface_irq_line(interface));
                } else {
                    self.transfer_fdc_dma_byte(interface);
                }
            }
            SequencerAction::StoreSector {
                track_index,
                slot,
                deleted_mark,
            } => {
                let data = self
                    .floppy
                    .interface_fdc_mut(interface)
                    .execution_write_buf()
                    .to_vec();
                self.floppy
                    .write_sector_at(drive, track_index, slot, &data, deleted_mark);
            }
            SequencerAction::FormatTrack { track_index } => {
                let fdc = self.floppy.interface_fdc_mut(interface);
                let data_size_code = fdc.state.n;
                let fill_byte = fdc.state.dtl;
                let mfm = fdc.state.mf;
                let identifiers: Vec<(u8, u8, u8, u8)> = fdc
                    .execution_write_buf()
                    .as_chunks::<FORMAT_ID_BYTES>()
                    .0
                    .iter()
                    .map(|&[cylinder, head, record, size_code]| (cylinder, head, record, size_code))
                    .collect();
                self.floppy.format_track(
                    drive,
                    track_index,
                    &identifiers,
                    data_size_code,
                    fill_byte,
                    mfm,
                );
            }
            SequencerAction::Interrupt => {
                if self
                    .floppy
                    .interface_fdc_mut(interface)
                    .take_interrupt_pending()
                {
                    self.raise_pic_irq(FloppyController::interface_irq_line(interface));
                }
            }
        }
    }

    /// Moves one data byte between the data register of an interface and
    /// memory through one DMA cycle. A verify cycle serves the data register
    /// without a memory access. A verify cycle of a write asserts DACK without
    /// IOW and MEMR. The uPD765A then takes the byte still in its data latch.
    /// This is an assumption, not verified on hardware. The DMA wrap signals
    /// the terminal count.
    fn transfer_fdc_dma_byte(&mut self, interface: u8) {
        let channel = self.floppy.dma_channel();
        let step = self.dma.transfer_step(channel);
        let address = if self.dma_access_ctrl & DMA_ACCESS_CONTROL_20BIT != 0 {
            step.address & DMA_ADDRESS_MASK_20BIT
        } else {
            step.address
        };
        let reading = self
            .floppy
            .interface_fdc_mut(interface)
            .state
            .active_command
            == FdcCommand::ReadData;
        if reading {
            let value = self.floppy.interface_fdc_mut(interface).read_data();
            if !step.verify {
                self.write_byte_with_access_page(address, value);
            }
        } else {
            let value = if step.verify {
                self.floppy.interface_fdc_mut(interface).state.data_latch
            } else {
                self.read_byte_with_access_page(address)
            };
            self.floppy.interface_fdc_mut(interface).write_data(value);
        }
        if step.terminal_count {
            self.floppy
                .interface_fdc_mut(interface)
                .signal_terminal_count();
        }
    }

    /// Reads the main status register of an FDC interface through the busy
    /// gate of its sequencer. The gate holds RQM and DIO clear while the
    /// uPD765A decodes a command byte or prepares a result. It applies to the
    /// MSR only: data register accesses during the busy time are accepted.
    pub(super) fn read_fdc_status(&mut self, interface: u8) -> u8 {
        let status = self.floppy.interface_fdc_mut(interface).read_status();
        let now = self.fdc_now();
        self.fdc_sequencers[usize::from(interface)].filter_status(now, status)
    }

    /// Passes a data register write of an interface to the busy gate of its
    /// sequencer.
    pub(super) fn note_fdc_data_write(&mut self, interface: u8, phase_before: FdcPhase) {
        let now = self.fdc_now();
        let density = self.fdc_density();
        let fdc = self.floppy.interface_fdc_mut(interface);
        self.fdc_sequencers[usize::from(interface)].note_data_write(
            now,
            phase_before,
            fdc,
            density,
        );
    }

    /// Returns the first CPU cycle at or after a drive time in nanoseconds.
    fn nanoseconds_cycle(&self, nanoseconds: u64) -> u64 {
        let cycles = (u128::from(nanoseconds) * u128::from(self.clocks.cpu_clock_hz))
            .div_ceil(NANOSECONDS_PER_SECOND);
        u64::try_from(cycles).unwrap_or(u64::MAX)
    }

    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC98_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let fdc = self.floppy.active_fdc();
        let fields = [
            TraceField {
                name: trace_id::field::DRIVE,
                value: TraceValue::Unsigned(fdc.current_drive() as u64),
            },
            TraceField {
                name: trace_id::field::TRACK_INDEX,
                value: TraceValue::Unsigned(fdc.current_track_index() as u64),
            },
            TraceField {
                name: trace_id::field::CYLINDER,
                value: TraceValue::Unsigned(u64::from(fdc.state.c)),
            },
            TraceField {
                name: trace_id::field::HEAD,
                value: TraceValue::Unsigned(u64::from(fdc.state.h)),
            },
            TraceField {
                name: trace_id::field::RECORD,
                value: TraceValue::Unsigned(u64::from(fdc.state.r)),
            },
            TraceField {
                name: trace_id::field::SIZE_CODE,
                value: TraceValue::Unsigned(u64::from(fdc.state.n)),
            },
        ];
        self.tracer.trace(
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::PC98_FDC,
                action: trace_id::action::READ,
                fields: &fields,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, CpuMode, DriveActivity, MachineModel};
    use device::floppy::FloppyImage;

    use super::{FloppyTiming, MotorWiring};
    use crate::{NoTrace, Pc9801Bus};

    /// Bytes of an HDM image: 77 cylinders, 2 heads, 8 sectors of 1024 bytes.
    const HDM_IMAGE_BYTES: usize = 77 * 2 * 8 * 1024;

    /// Physical address of the DMA buffer.
    const DMA_BUFFER: u32 = 0x20000;

    /// Bytes the test transfers: sectors 1 and 2.
    const TRANSFER_BYTES: u16 = 2048;

    fn patterned_disk() -> FloppyImage {
        let bytes: Vec<u8> = (0..HDM_IMAGE_BYTES)
            .map(|offset| (offset % 251) as u8)
            .collect();
        FloppyImage::from_hdm_bytes(&bytes).expect("HDM image parse failed")
    }

    fn start_read_of_two_sectors(bus: &mut Pc9801Bus<NoTrace>) {
        start_transfer_of_two_sectors(bus, 0x46, 0x46);
    }

    /// Programs DMA channel 2 with `dma_mode` and issues the data command
    /// `command` for sectors 1 and 2 of drive 0 on the 1MB interface.
    fn start_transfer_of_two_sectors(bus: &mut Pc9801Bus<NoTrace>, dma_mode: u8, command: u8) {
        let count = TRANSFER_BYTES - 1;
        for (port, value) in [
            (0x19, 0x00),
            (0x09, DMA_BUFFER as u8),
            (0x09, (DMA_BUFFER >> 8) as u8),
            (0x19, 0x00),
            (0x0B, count as u8),
            (0x0B, (count >> 8) as u8),
            (0x23, (DMA_BUFFER >> 16) as u8),
            (0x17, dma_mode),
            (0x15, 0x02),
        ] {
            bus.io_write_byte(port, value);
        }
        for byte in [command, 0x00, 0, 0, 1, 3, 2, 0x35, 0xFF] {
            bus.io_write_byte(0x92, byte);
        }
    }

    fn dma_count(bus: &mut Pc9801Bus<NoTrace>) -> u16 {
        bus.io_write_byte(0x19, 0x00);
        let low = bus.io_read_byte(0x0B);
        let high = bus.io_read_byte(0x0B);
        u16::from_le_bytes([low, high])
    }

    /// Runs the bus until the 1MB FDC enters the result phase and returns the
    /// cycle, the result bytes and the DMA buffer.
    fn finish_transfer(bus: &mut Pc9801Bus<NoTrace>) -> (u64, Vec<u8>, Vec<u8>) {
        let mut cycle = bus.current_cycle();
        while bus.io_read_byte(0x90) & 0xC0 != 0xC0 {
            cycle += 100;
            bus.set_current_cycle(cycle);
        }
        let result = (0..7).map(|_| bus.io_read_byte(0x92)).collect();
        let buffer = (0..u32::from(TRANSFER_BYTES))
            .map(|offset| bus.read_byte(DMA_BUFFER + offset))
            .collect();
        (cycle, result, buffer)
    }

    #[test]
    fn pc9801_models_turn_the_disk_and_pc9821_models_use_fixed_delays() {
        for model in [
            MachineModel::PC9801F,
            MachineModel::PC9801VM,
            MachineModel::PC9801VX,
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
        ] {
            assert_eq!(FloppyTiming::of_model(model), FloppyTiming::Rotational);
        }
        for model in [MachineModel::PC9821AS, MachineModel::PC9821AP] {
            assert_eq!(FloppyTiming::of_model(model), FloppyTiming::FixedDelay);
        }
    }

    #[test]
    fn state_captured_during_a_transfer_resumes_the_same_transfer() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        start_read_of_two_sectors(&mut bus);

        let mut cycle = bus.current_cycle();
        while dma_count(&mut bus) > TRANSFER_BYTES - 500 {
            cycle += 100;
            bus.set_current_cycle(cycle);
        }
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");

        let first_run = finish_transfer(&mut bus);
        assert_eq!(first_run.1[..3], [0x00, 0x00, 0x00]);
        assert!(
            first_run
                .2
                .iter()
                .enumerate()
                .all(|(offset, &byte)| byte == (offset % 251) as u8)
        );

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        let second_run = finish_transfer(&mut bus);
        assert_eq!(second_run, first_run);
    }

    /// Returns the CPU cycles of a time in microseconds.
    fn cycles_of_microseconds(bus: &Pc9801Bus<NoTrace>, microseconds: u64) -> u64 {
        microseconds * u64::from(bus.clocks.cpu_clock_hz) / 1_000_000
    }

    /// Returns whether the spindle motor of drive 0 runs.
    fn motor_on(bus: &Pc9801Bus<NoTrace>) -> bool {
        bus.floppy_drives[0].spindle().motor_on()
    }

    /// Issues READ ID on drive 0 head 0 of the 1MB interface.
    fn issue_read_id(bus: &mut Pc9801Bus<NoTrace>) {
        bus.io_write_byte(0x92, 0x4A);
        bus.io_write_byte(0x92, 0x00);
    }

    /// Runs the bus until the 1MB FDC enters the result phase, at most
    /// `limit` CPU cycles, and returns the cycle and the record of the result.
    fn wait_for_read_id(bus: &mut Pc9801Bus<NoTrace>, limit: u64) -> Option<(u64, u8)> {
        let end = bus.current_cycle() + limit;
        let mut cycle = bus.current_cycle();
        while bus.io_read_byte(0x90) & 0xC0 != 0xC0 {
            if cycle >= end {
                return None;
            }
            cycle += 100;
            bus.set_current_cycle(cycle);
        }
        let result: Vec<u8> = (0..7).map(|_| bus.io_read_byte(0x92)).collect();
        Some((cycle, result[5]))
    }

    #[test]
    fn motor_wiring_follows_the_model() {
        for model in [MachineModel::PC9801VM, MachineModel::PC9801VX] {
            assert_eq!(MotorWiring::of_model(model), MotorWiring::AlwaysOn);
        }
        for model in [
            MachineModel::PC9801F,
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
            MachineModel::PC9821AS,
            MachineModel::PC9821AP,
        ] {
            assert_eq!(MotorWiring::of_model(model), MotorWiring::EnabledByEmton);
        }
    }

    #[test]
    fn motor_control_bits_power_the_spindles() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RS, CpuMode::High, 48000);
        bus.set_current_cycle(1000);
        bus.io_write_byte(0xBE, 0x03);
        bus.io_write_byte(0x94, 0x10);
        assert!(motor_on(&bus), "MTON counts only with EMTON");
        bus.io_write_byte(0xBE, 0x07);
        assert!(!motor_on(&bus), "EMTON with MTON clear");
        bus.io_write_byte(0x94, 0x18);
        assert!(motor_on(&bus));
        bus.io_write_byte(0xBE, 0x02);
        bus.io_write_byte(0xCC, 0x00);
        assert!(!motor_on(&bus), "MTON of the 640 KB interface");
        bus.io_write_byte(0xCC, 0x08);
        assert!(motor_on(&bus));

        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.set_current_cycle(1000);
        bus.io_write_byte(0xBE, 0x07);
        bus.io_write_byte(0x94, 0x10);
        assert!(motor_on(&bus), "the VM ignores MTON in the 1 MB mode");
    }

    #[test]
    fn command_follows_the_spindle_through_a_motor_stop_and_start() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RS, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        bus.set_current_cycle(1000);
        bus.io_write_byte(0xBE, 0x07);
        bus.io_write_byte(0x94, 0x18);
        let revolution = cycles_of_microseconds(&bus, 200_000);
        wait_for_read_id(&mut bus, revolution);
        issue_read_id(&mut bus);
        let start = bus.current_cycle();
        let (full_speed, record) = wait_for_read_id(&mut bus, revolution).unwrap();

        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RS, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        bus.set_current_cycle(1000);
        bus.io_write_byte(0xBE, 0x07);
        bus.io_write_byte(0x94, 0x18);
        wait_for_read_id(&mut bus, revolution);
        issue_read_id(&mut bus);
        assert_eq!(bus.current_cycle(), start);
        bus.io_write_byte(0x94, 0x10);
        let (coasting, coasting_record) = wait_for_read_id(&mut bus, revolution).unwrap();
        assert_eq!(coasting_record, record);
        assert!(
            coasting > full_speed,
            "the coasting disk brings the ID later"
        );

        let stopped = bus.current_cycle() + cycles_of_microseconds(&bus, 2_000_000);
        bus.set_current_cycle(stopped);
        issue_read_id(&mut bus);
        assert_eq!(
            wait_for_read_id(&mut bus, revolution),
            None,
            "the disk stands"
        );
        let motor_start = bus.current_cycle();
        bus.io_write_byte(0x94, 0x18);
        let (cycle, _) = wait_for_read_id(&mut bus, 4 * revolution).unwrap();
        assert!(cycle > motor_start);
    }

    #[test]
    fn state_captured_during_a_seek_resumes_the_seek() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        bus.set_current_cycle(1000);
        loop {
            bus.io_write_byte(0x92, 0x08);
            if bus.io_read_byte(0x92) == 0x80 {
                break;
            }
            bus.io_read_byte(0x92);
        }
        for byte in [0x03, 0xBF, 0x02, 0x0F, 0x00, 10] {
            bus.io_write_byte(0x92, byte);
        }
        let middle = bus.current_cycle() + cycles_of_microseconds(&bus, 20_000);
        bus.set_current_cycle(middle);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let seek_end = |bus: &mut Pc9801Bus<NoTrace>| {
            let mut cycle = bus.current_cycle();
            while bus.floppy.fdc_1mb().state.drive_st0[0] == 0 {
                cycle += 100;
                bus.set_current_cycle(cycle);
            }
            (cycle, bus.floppy_drives[0].resting_cylinder())
        };
        let first = seek_end(&mut bus);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(seek_end(&mut bus), first);
        assert_eq!(first.1, 10);
    }

    #[test]
    fn controller_read_records_floppy_activity_until_taken() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        assert!(bus.take_drive_activity().is_idle());

        start_read_of_two_sectors(&mut bus);
        let (_, result, _) = finish_transfer(&mut bus);
        assert_eq!(result[..3], [0x00, 0x00, 0x00]);
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                floppy: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn controller_write_records_floppy_activity() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        for offset in 0..u32::from(TRANSFER_BYTES) {
            bus.write_byte(DMA_BUFFER + offset, 0x6B);
        }

        start_transfer_of_two_sectors(&mut bus, 0x4A, 0x45);
        let (_, result, _) = finish_transfer(&mut bus);
        assert_eq!(result[..3], [0x00, 0x00, 0x00]);
        assert!(bus.take_drive_activity().floppy);
        assert!(
            bus.floppy
                .read_sector_data(0, 0, 0, 0, 2, 3)
                .unwrap()
                .iter()
                .all(|&byte| byte == 0x6B)
        );
    }

    /// The DMA sends a value that fits no sector for sector 1 and the mask byte
    /// for sector 2.
    #[test]
    fn controller_scan_compares_memory_with_the_disk() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        for offset in 0..u32::from(TRANSFER_BYTES) {
            let value = if offset < 1024 { 0x5A } else { 0xFF };
            bus.write_byte(DMA_BUFFER + offset, value);
        }

        start_transfer_of_two_sectors(&mut bus, 0x4A, 0x51);
        let (_, result, _) = finish_transfer(&mut bus);
        assert_eq!(result, [0x00, 0x00, 0x08, 0, 0, 2, 3]);
        assert!(bus.take_drive_activity().floppy);
    }

    #[test]
    fn read_id_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        issue_read_id(&mut bus);
        let limit = cycles_of_microseconds(&bus, 1_000_000);
        assert!(wait_for_read_id(&mut bus, limit).is_some());
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_all_floppies().expect("flush succeeds");
        bus.eject_floppy(0);

        assert!(bus.take_drive_activity().is_idle());
    }
}
