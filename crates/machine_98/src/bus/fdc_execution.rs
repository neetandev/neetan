//! PC-98 adapter of the floppy execution phase sequencer.
//!
//! Each FDC interface owns a [`FdcSequencer`]. The adapter converts CPU cycles
//! to drive time and schedules one event at the earliest due item of both
//! sequencers. It moves each data byte between the data register and memory
//! through the DMA channel of the interface, signals the terminal count of the
//! DMA wrap, stores written sectors and raises the interrupt of the interface.
//! It passes SEEK, RECALIBRATE and the reset bit of the control port to the
//! sequencer. Before each command byte it passes the track 0 signals of the
//! drive carriages to the controller. When the controller turns idle it
//! delivers the Seek End statuses that waited.
//!
//! The spindle speed of a drive follows the density of port BEh, the access mode
//! of the drive in port 04BEh and its disk. The sequencers follow each change of
//! the modes, the control ports and the disks. The drives turn at the selected speed
//! from the power-on, and from each start of the HLE BIOS.
//!
//! The four drives of a set share one motor signal, and the [`MotorWiring`] of
//! the model selects its control. Both interfaces of a model with dual mode
//! drives share one set. Each interface of the PC-9801F has a set of its own.
//! The PC-9801 models have FD1155D drives and the PC-9821 models FD235HG drives.

use common::{
    MachineModel, TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField,
    TraceValue, trace_id,
};
use device::{
    floppy_drive::{
        DriveModel, FD235HG, FD1155D, MediaDensity,
        disk_access::{
            AccessMode, clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle, recorded_density,
        },
    },
    floppy_presence::FloppyPresence,
    upd765a_fdc::{
        FdcCommand, FdcPhase, FloppyController, SeekTarget,
        sequencer::{
            DRIVE_COUNT, DriveSelect, FORMAT_ID_BYTES, FdcSequencer, SequencerAction,
            SequencerMedium, SequencerTiming, StepWidth,
        },
    },
};

use crate::{Pc9801Bus, TraceSink, scheduler::Event98};

/// Control port bit 3: MTON, the spindle motor control.
const FDC_CONTROL_MOTOR_ON: u8 = 0x08;

/// Control port bit 5 of the 640 KB interface: AIE, which lets a write change
/// the forced ready signal in bit 6.
const FDC_CONTROL_FORCED_READY_CHANGE: u8 = 0x20;

/// Control port bit 6: FRY, the forced ready signal.
const FDC_CONTROL_FORCED_READY: u8 = 0x40;

/// Port BEh bit 2: EMTON, which enables MTON in the 1 MB interface mode.
const FDC_MEDIA_ENABLE_MOTOR_ON: u8 = 0x04;

/// DMA access control bit that limits DMA addresses to 20 bits.
const DMA_ACCESS_CONTROL_20BIT: u8 = 0x04;

/// Address mask of a 20-bit DMA access.
const DMA_ADDRESS_MASK_20BIT: u32 = 0xF_FFFF;

/// Port BEh bit of the 2HD mode of the dual mode drives.
const FDC_MEDIA_HIGH_DENSITY: u8 = 0x02;

/// Port BEh bit of the 1 MB interface mode.
const FDC_MEDIA_1MB_INTERFACE: u8 = 0x01;

/// Number of FDC interfaces: 0 for 1 MB and 1 for 640 KB.
pub(super) const FDC_INTERFACES: u8 = 2;

/// Work area address of the BIOS flags.
pub(super) const BIOS_FLAG: usize = 0x0500;

/// BIOS flag of the 1 MB interface mode.
const BIOS_FLAG_1MB_INTERFACE: u8 = 0x02;

/// Returns the model of the floppy drives of a machine model.
pub(crate) const fn floppy_drive_model(model: MachineModel) -> DriveModel {
    match model {
        MachineModel::PC9801F
        | MachineModel::PC9801VM
        | MachineModel::PC9801VX
        | MachineModel::PC9801RS
        | MachineModel::PC9801RA => FD1155D,
        MachineModel::PC9821AS | MachineModel::PC9821AP => FD235HG,
    }
}

/// Wiring of the spindle motors of a machine model. MTON of the 640 KB
/// interface always controls the motors of the drives on that interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MotorWiring {
    /// The motors of the separate 1 MB drives always run.
    SeparateDrives,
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
            MachineModel::PC9801F => Self::SeparateDrives,
            MachineModel::PC9801VM | MachineModel::PC9801VX => Self::AlwaysOn,
            MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => Self::EnabledByEmton,
        }
    }
}

/// Returns the media density of a BIOS device type.
pub(super) const fn bios_media_density(device_type: u8) -> MediaDensity {
    match device_type & 0xF0 {
        0x10 | 0x50 | 0x70 => MediaDensity::Double,
        _ => MediaDensity::High,
    }
}

/// Returns the access mode of a BIOS device type.
pub(super) const fn bios_access_mode(device_type: u8) -> AccessMode {
    match device_type & 0xF0 {
        0x30 | 0xB0 => AccessMode::HighCapacity,
        _ => AccessMode::Standard,
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Starts the execution phase of a data command of an interface.
    pub(super) fn start_fdc_execution(&mut self, interface: u8) {
        if self
            .floppy
            .interface_fdc_mut(interface)
            .state
            .active_command
            == FdcCommand::ReadData
        {
            self.trace_fdc_read(interface);
        }
        let now = self.fdc_now();
        let density = self.floppy.interface_density(interface);
        self.fdc_sequencers[usize::from(interface)].start(now, density.into());
        self.handle_fdc_execution();
    }

    /// Runs every due step of both sequencers and schedules the next one.
    pub(super) fn handle_fdc_execution(&mut self) {
        let now = self.fdc_now();
        for interface in 0..FDC_INTERFACES {
            let index = usize::from(interface);
            let drive_set = self.floppy_drive_set(interface);
            while let Some(due) = self.fdc_sequencers[index].next_due() {
                if due > now {
                    break;
                }
                let density = self.floppy.interface_density(interface);
                let drive = self.floppy.interface_fdc_mut(interface).current_drive();
                let access_mode = self.floppy_access_mode(drive);
                let (fdc, image) = self.floppy.interface_fdc_with_image_mut(interface, drive);
                let mut medium = SequencerMedium {
                    image,
                    drives: &mut self.floppy_drives[drive_set],
                    data_rate: density.into(),
                    access_mode,
                    drive_select: DriveSelect::UnitSelect,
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
                let cycle = nanoseconds_to_clock_cycle(due, self.clocks.cpu_clock_hz);
                self.scheduler.schedule(Event98::FdcExecution, cycle);
            }
            None => self.scheduler.cancel(Event98::FdcExecution),
        }
        self.update_next_event_cycle();
    }

    /// Returns the index of the drives on an interface. Both interfaces of dual
    /// mode drives share the first set.
    pub(super) fn floppy_drive_set(&self, interface: u8) -> usize {
        if self.machine_model.has_dual_mode_floppy_drives() {
            0
        } else {
            usize::from(interface)
        }
    }

    /// Returns the drive time of the current CPU cycle.
    pub(super) fn fdc_now(&self) -> u64 {
        clock_cycles_to_nanoseconds(self.current_cycle, self.clocks.cpu_clock_hz)
    }

    /// Starts SEEK or RECALIBRATE of an interface on a drive.
    pub(super) fn start_fdc_seek(&mut self, interface: u8, drive: usize, target: SeekTarget) {
        let now = self.fdc_now();
        let density = self.floppy.interface_density(interface);
        let fdc = self.floppy.interface_fdc_mut(interface);
        let action = self.fdc_sequencers[usize::from(interface)].start_seek(
            now,
            fdc,
            drive,
            target,
            density.into(),
            StepWidth::OneCylinder,
        );
        self.perform_fdc_sequencer_action(interface, drive, action);
        self.handle_fdc_execution();
    }

    /// Writes the data register of an interface. The track 0 signals of the
    /// drives reach the controller first. A write that returns the controller
    /// to idle delivers the waiting Seek End statuses.
    pub(super) fn write_fdc_data(&mut self, interface: u8, value: u8) {
        let now = self.fdc_now();
        let drive_set = self.floppy_drive_set(interface);
        let fdc = self.floppy.interface_fdc_mut(interface);
        for (drive, floppy_drive) in self.floppy_drives[drive_set].iter().enumerate() {
            fdc.set_track_zero_line(drive, floppy_drive.at_track_zero(now));
        }
        let phase_before = fdc.state.phase;
        let action = fdc.write_data(value);
        self.note_fdc_data_write(interface, phase_before);
        self.handle_fdc_action(action, interface);
        self.deliver_waiting_fdc_statuses(interface);
    }

    /// Delivers the Seek End statuses that waited for the controller to turn
    /// idle and raises the interrupt for them. An interrupt that became due
    /// during the last command follows.
    pub(super) fn deliver_waiting_fdc_statuses(&mut self, interface: u8) {
        let fdc = self.floppy.interface_fdc_mut(interface);
        if fdc.state.phase != FdcPhase::Idle {
            return;
        }
        if fdc.has_waiting_drive_status() && fdc.release_waiting_drive_statuses() {
            self.raise_fdc_ready_change_interrupt(interface);
        }
        self.deliver_due_fdc_interrupt(interface);
    }

    /// Writes the control port of an interface. The reset signal goes to the
    /// sequencer, and MTON to the spindle motors. The 640 KB interface of the
    /// dual mode drives keeps the forced ready signal in bit 6 when AIE in bit
    /// 5 is clear.
    pub(super) fn write_fdc_control(&mut self, interface: u8, value: u8) {
        let now = self.fdc_now();
        let density = self.floppy.interface_density(interface);
        let index = usize::from(interface);
        let drive_set = self.floppy_drive_set(interface);
        let keeps_forced_ready = interface == 1
            && value & FDC_CONTROL_FORCED_READY_CHANGE == 0
            && self.machine_model.has_dual_mode_floppy_drives();
        self.change_floppy_drives(|bus| {
            let fdc = bus.floppy.interface_fdc_mut(interface);
            let value = if keeps_forced_ready {
                value & !FDC_CONTROL_FORCED_READY | fdc.state.control & FDC_CONTROL_FORCED_READY
            } else {
                value
            };
            fdc.write_control(value);
            if fdc.reset_asserted_by_control() {
                let drives = &mut bus.floppy_drives[drive_set];
                bus.fdc_sequencers[index].assert_reset(now, fdc, drives);
            }
            if fdc.reset_released_by_control() {
                bus.fdc_sequencers[index].release_reset(now, density.into());
            }
        });
        self.handle_fdc_execution();
    }

    /// Returns whether the motor control powers the spindle motors of the drives
    /// on an interface.
    fn floppy_motor_requested(&self, interface: u8) -> bool {
        let motor_on_of_640k = self.floppy.fdc_640k().state.control & FDC_CONTROL_MOTOR_ON != 0;
        let is_1mb = self.floppy.port_exc_is_1mb();
        match MotorWiring::of_model(self.machine_model) {
            MotorWiring::SeparateDrives => interface == 0 || motor_on_of_640k,
            MotorWiring::AlwaysOn => is_1mb || motor_on_of_640k,
            MotorWiring::EnabledByEmton if is_1mb => {
                self.floppy.fdc_media() & FDC_MEDIA_ENABLE_MOTOR_ON == 0
                    || self.floppy.fdc_1mb().state.control & FDC_CONTROL_MOTOR_ON != 0
            }
            MotorWiring::EnabledByEmton => motor_on_of_640k,
        }
    }

    /// Applies `change` to the modes, the motor control or the disks of the
    /// drives. The steps that are due run before it at the present speed. The
    /// drives then take their new speed and motor control, and the sequencers
    /// follow the speeds, the disks and the ready signals. Returns the result
    /// of `change`.
    pub(super) fn change_floppy_drives<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        self.handle_fdc_execution();
        let result = change(self);
        self.update_floppy_spindles(FloppyPresence::is_power_on(self.current_cycle));
        self.update_floppy_ready_signals();
        self.sync_floppy_ready_event();
        self.follow_fdc_spindles();
        result
    }

    /// Selects the speed of every drive and powers its motor on or off as the
    /// motor control requests. With `turns_already` a drive has the selected
    /// speed at once.
    fn update_floppy_spindles(&mut self, turns_already: bool) {
        let now = self.fdc_now();
        for interface in 0..FDC_INTERFACES {
            let density = self.floppy.interface_density(interface);
            let motor_requested = self.floppy_motor_requested(interface);
            let drive_set = self.floppy_drive_set(interface);
            for drive in 0..DRIVE_COUNT {
                let access_mode = self
                    .floppy_access_mode(drive)
                    .unwrap_or(AccessMode::Standard);
                let disk = self.floppy.drive(drive).map(recorded_density);
                let floppy_drive = &mut self.floppy_drives[drive_set][drive];
                if turns_already {
                    floppy_drive.run_at_selected_speed(density, access_mode, disk, now);
                } else {
                    floppy_drive.select_speed(density, access_mode, disk, now);
                }
                if motor_requested {
                    floppy_drive.start_motor(now);
                } else {
                    floppy_drive.stop_motor(now);
                }
            }
        }
    }

    /// Lets both sequencers follow the spindle speed, the disk and the ready
    /// signal of their drives.
    fn follow_fdc_spindles(&mut self) {
        let now = self.fdc_now();
        for interface in 0..FDC_INTERFACES {
            let density = self.floppy.interface_density(interface);
            let drive_set = self.floppy_drive_set(interface);
            let drive = self.floppy.interface_fdc_mut(interface).current_drive();
            let access_mode = self.floppy_access_mode(drive);
            let (fdc, image) = self.floppy.interface_fdc_with_image_mut(interface, drive);
            let mut medium = SequencerMedium {
                image,
                drives: &mut self.floppy_drives[drive_set],
                data_rate: density.into(),
                access_mode,
                drive_select: DriveSelect::UnitSelect,
            };
            self.fdc_sequencers[usize::from(interface)].follow_spindle(now, fdc, &mut medium);
        }
        self.schedule_fdc_execution();
    }

    /// Returns the access mode of a drive with 1.44 MB access, or `None` on the
    /// models without such drives.
    pub(super) fn floppy_access_mode(&self, drive: usize) -> Option<AccessMode> {
        let interface_is_1mb = self.floppy.port_exc_is_1mb();
        self.three_mode_port
            .as_ref()
            .map(|port| port.access_mode(drive, interface_is_1mb))
    }

    /// Stops both sequencers, places every head on cylinder 0 and turns the
    /// disks at the full selected speed.
    pub(super) fn initialize_floppy_drives(&mut self) {
        let timing = SequencerTiming::upd765a(&floppy_drive_model(self.machine_model));
        self.fdc_sequencers = std::array::from_fn(|_| FdcSequencer::new(timing));
        for drive in self.floppy_drives.iter_mut().flatten() {
            drive.place_head(0);
        }
        self.update_floppy_spindles(true);
        self.update_floppy_ready_signals();
        self.sync_floppy_ready_event();
        self.schedule_fdc_execution();
    }

    /// Writes port BEh, the interface mode, the density and the motor control
    /// enable of dual mode drives.
    pub(super) fn write_floppy_interface_mode(&mut self, value: u8) {
        self.change_floppy_drives(|bus| bus.floppy.set_fdc_media(value));
    }

    /// Writes port 04BEh, the access mode of the drives with 1.44 MB access.
    pub(super) fn write_floppy_access_mode(&mut self, value: u8) {
        self.change_floppy_drives(|bus| {
            if let Some(port) = bus.three_mode_port.as_mut() {
                port.write(value);
            }
        });
    }

    /// Selects the 1 MB interface mode and the 1 MB access mode of dual mode
    /// drives.
    pub(super) fn initialize_floppy_interface_mode(&mut self) {
        if let Some(port) = self.three_mode_port.as_mut() {
            port.reset();
        }
        if self.machine_model.has_dual_mode_floppy_drives() {
            self.floppy
                .set_fdc_media(FDC_MEDIA_1MB_INTERFACE | FDC_MEDIA_HIGH_DENSITY);
        }
    }

    /// Selects the 1 MB or the 640 KB interface mode of dual mode drives with
    /// the access mode of the same name. A BIOS flag reports the 1 MB interface
    /// mode.
    pub(super) fn select_floppy_interface_mode(&mut self, is_1mb: bool) {
        if !self.machine_model.has_dual_mode_floppy_drives() {
            return;
        }
        let modes = FDC_MEDIA_1MB_INTERFACE | FDC_MEDIA_HIGH_DENSITY;
        let other_bits = self.floppy.fdc_media() & !modes;
        self.write_floppy_interface_mode(other_bits | if is_1mb { modes } else { 0 });
        if is_1mb {
            self.memory.state.ram[BIOS_FLAG] |= BIOS_FLAG_1MB_INTERFACE;
        } else {
            self.memory.state.ram[BIOS_FLAG] &= !BIOS_FLAG_1MB_INTERFACE;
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
            SequencerAction::None | SequencerAction::StepPulse => {}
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
            SequencerAction::FormatTrack { cylinder, head } => {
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
                let drive_set = self.floppy_drive_set(interface);
                let drive_pitch = self.floppy_drives[drive_set][drive].model().track_pitch;
                self.floppy.format_track_under_head(
                    drive,
                    cylinder,
                    head,
                    drive_pitch,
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
        let channel = FloppyController::interface_dma_channel(interface);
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
        let density = self.floppy.interface_density(interface);
        let fdc = self.floppy.interface_fdc_mut(interface);
        self.fdc_sequencers[usize::from(interface)].note_data_write(
            now,
            phase_before,
            fdc,
            density.into(),
        );
    }

    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, interface: u8) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC98_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let fdc = self.floppy.interface_fdc_mut(interface);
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
    use device::{
        floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
        floppy_drive::disk_access::AccessMode,
    };

    use super::{FD235HG, FD1155D, FDC_CONTROL_FORCED_READY, MotorWiring};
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
    fn floppy_drives_follow_the_machine_model() {
        for (model, drive_model) in [
            (MachineModel::PC9801F, FD1155D),
            (MachineModel::PC9801VM, FD1155D),
            (MachineModel::PC9801VX, FD1155D),
            (MachineModel::PC9801RS, FD1155D),
            (MachineModel::PC9801RA, FD1155D),
            (MachineModel::PC9821AS, FD235HG),
            (MachineModel::PC9821AP, FD235HG),
        ] {
            let bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
            for drive in bus.floppy_drives.iter().flatten() {
                assert_eq!(drive.model(), &drive_model, "{model:?}");
            }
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
        bus.floppy_drives[0][0].spindle().motor_on()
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
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
            MachineModel::PC9821AS,
            MachineModel::PC9821AP,
        ] {
            assert_eq!(MotorWiring::of_model(model), MotorWiring::EnabledByEmton);
        }
        assert_eq!(
            MotorWiring::of_model(MachineModel::PC9801F),
            MotorWiring::SeparateDrives
        );
    }

    /// Models with 1.44 MB floppy drives.
    const THREE_MODE_MODELS: [MachineModel; 2] = [MachineModel::PC9821AS, MachineModel::PC9821AP];

    /// Access mode values of ports BEh and 04BEh for drive 0: 640 KB, 1 MB and
    /// 1.44 MB in the 1 MB interface mode.
    const ACCESS_MODES: [(u8, u8); 3] = [(0x01, 0x10), (0x03, 0x10), (0x03, 0x11)];

    /// Builds a disk whose track 0 holds `count` sectors of a size code.
    fn uniform_disk(media_type: D88MediaType, count: u8, size_code: u8) -> FloppyImage {
        let sectors = (1..=count)
            .map(|record| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code,
                sector_count: u16::from(count),
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data: vec![0xE5; 128 << size_code],
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            media_type,
            vec![Some(sectors)],
        ))
    }

    /// Cycles after which a disk swap and a READ ID are complete.
    const SETTLE_CYCLES: u64 = 200_000_000;

    /// Runs READ ID on drive 0 head 0 of the 1MB interface and returns whether
    /// it finds an ID.
    fn finds_an_id(bus: &mut Pc9801Bus<NoTrace>) -> bool {
        time_of_read_id(bus, 0).1
    }

    /// Runs READ ID on a drive of the 1MB interface. Returns its time in
    /// milliseconds and whether it finds an ID.
    fn time_of_read_id(bus: &mut Pc9801Bus<NoTrace>, drive: u8) -> (f64, bool) {
        bus.io_write_byte(0x92, 0x4A);
        bus.io_write_byte(0x92, drive);
        let start = bus.current_cycle();
        let step = cycles_of_microseconds(bus, 100);
        for _ in 0..12_000 {
            bus.set_current_cycle(bus.current_cycle() + step);
            if bus.io_read_byte(0x90) & 0xC0 == 0xC0 {
                let milliseconds = milliseconds_since(bus, start);
                let result: Vec<u8> = (0..7).map(|_| bus.io_read_byte(0x92)).collect();
                return (milliseconds, result[0] & 0xC0 == 0);
            }
        }
        panic!("READ ID does not end");
    }

    /// Returns the milliseconds since a CPU cycle.
    fn milliseconds_since(bus: &Pc9801Bus<NoTrace>, start: u64) -> f64 {
        let cycles = bus.current_cycle() - start;
        cycles as f64 * 1_000.0 / f64::from(bus.clocks.cpu_clock_hz)
    }

    /// Signal hold of the 3-mode drives in milliseconds.
    const HOLD: f64 = 484.2;

    /// Milliseconds in which a READ ID at 300 rpm finds an ID.
    const REVOLUTION: f64 = 201.0;

    /// Creates a bus after its power-on with a disk in drives 0 and 1.
    fn bus_with_two_disks(
        model: MachineModel,
        disk: impl Fn() -> FloppyImage,
    ) -> Pc9801Bus<NoTrace> {
        let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
        bus.insert_floppy(0, disk(), None);
        bus.insert_floppy(1, disk(), None);
        bus.set_current_cycle(1000);
        bus
    }

    /// Holds the RDY input of the 1 MB FDC active and turns the motors on. A
    /// command then starts during a signal hold.
    fn force_ready(bus: &mut Pc9801Bus<NoTrace>) {
        bus.io_write_byte(0x94, 0x58);
    }

    #[test]
    fn a_read_id_on_an_empty_drive_ends_when_the_forced_ready_signal_goes_away() {
        for model in [
            MachineModel::PC9801VM,
            MachineModel::PC9801RA,
            MachineModel::PC9821AP,
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
            bus.set_current_cycle(1000);
            bus.io_write_byte(0x94, 0x58);
            issue_read_id(&mut bus);
            let limit = cycles_of_microseconds(&bus, 1_000_000);
            assert_eq!(wait_for_read_id(&mut bus, limit), None, "{model:?}");

            bus.io_write_byte(0x94, 0x18);
            bus.set_current_cycle(bus.current_cycle() + cycles_of_microseconds(&bus, 1_000));
            assert_eq!(bus.io_read_byte(0x90) & 0xC0, 0xC0, "{model:?}: result");
            assert_eq!(bus.io_read_byte(0x92), 0x48, "{model:?}: Not Ready");
        }
    }

    #[test]
    fn a_2hd_disk_has_a_signal_hold_after_a_change_between_1_mb_and_1440k() {
        let disk = || uniform_disk(D88MediaType::Disk2HD, 8, 3);
        for model in THREE_MODE_MODELS {
            let mut bus = bus_with_two_disks(model, disk);
            force_ready(&mut bus);
            let (milliseconds, found) = time_of_read_id(&mut bus, 0);
            assert!(found && milliseconds < REVOLUTION, "{model:?}: cold start");

            bus.io_write_byte(0x04BE, 0x11);
            let (milliseconds, found) = time_of_read_id(&mut bus, 1);
            assert!(
                found && milliseconds < REVOLUTION,
                "{model:?}: drive 1 keeps its mode"
            );
            let (_, found) = time_of_read_id(&mut bus, 0);
            assert!(!found, "{model:?}: the 1.44 MB mode reads no 1 MB track");

            bus.io_write_byte(0x04BE, 0x10);
            let (milliseconds, found) = time_of_read_id(&mut bus, 0);
            assert!(
                found && (HOLD..HOLD + REVOLUTION).contains(&milliseconds),
                "{model:?}: {milliseconds} ms after the change"
            );
            bus.io_write_byte(0x04BE, 0x10);
            let (milliseconds, _) = time_of_read_id(&mut bus, 0);
            assert!(milliseconds < REVOLUTION, "{model:?}: the same mode");
        }
    }

    #[test]
    fn a_2dd_disk_has_no_signal_hold_after_a_mode_change() {
        let disk = || uniform_disk(D88MediaType::Disk2DD, 8, 2);
        for model in THREE_MODE_MODELS {
            let mut bus = bus_with_two_disks(model, disk);
            for (media, access_mode) in [(0x03, 0x10), (0x03, 0x11), (0x03, 0x10)] {
                bus.io_write_byte(0xBE, media);
                bus.io_write_byte(0x04BE, access_mode);
                bus.set_current_cycle(bus.current_cycle() + 1000);
                bus.io_write_byte(0xBE, 0x01);
                bus.io_write_byte(0x04BE, 0x10);
                let (milliseconds, found) = time_of_read_id(&mut bus, 0);
                assert!(
                    found && milliseconds < REVOLUTION,
                    "{model:?}: {milliseconds} ms"
                );
            }
        }
    }

    #[test]
    fn a_motor_start_through_mton_begins_a_signal_hold() {
        let disk = || uniform_disk(D88MediaType::Disk2HD, 8, 3);
        for model in THREE_MODE_MODELS {
            let mut bus = bus_with_two_disks(model, disk);
            bus.io_write_byte(0xBE, 0x07);
            force_ready(&mut bus);
            let (milliseconds, _) = time_of_read_id(&mut bus, 0);
            assert!(milliseconds < REVOLUTION, "{model:?}: the motor runs");

            bus.io_write_byte(0x94, 0x50);
            issue_read_id(&mut bus);
            let limit = cycles_of_microseconds(&bus, 300_000);
            assert_eq!(wait_for_read_id(&mut bus, limit), None, "{model:?}");
            let start = bus.current_cycle();
            force_ready(&mut bus);
            wait_for_read_id(&mut bus, 4 * limit).expect("the disk turns again");
            let milliseconds = milliseconds_since(&bus, start);
            assert!(
                (HOLD..HOLD + REVOLUTION).contains(&milliseconds),
                "{model:?}: {milliseconds} ms after the motor start"
            );
        }
    }

    #[test]
    fn the_first_access_after_a_cold_start_finds_a_disk_at_full_speed() {
        for model in THREE_MODE_MODELS {
            for (media_type, count, size_code, media, access_mode) in [
                (D88MediaType::Disk2HD, 8, 3, 0x03, 0x10),
                (D88MediaType::Disk2HD, 18, 2, 0x03, 0x11),
                (D88MediaType::Disk2DD, 8, 2, 0x01, 0x10),
            ] {
                for mounts_first in [true, false] {
                    let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
                    let disk = uniform_disk(media_type, count, size_code);
                    if mounts_first {
                        bus.insert_floppy(0, disk.clone(), None);
                    }
                    bus.io_write_byte(0xBE, media);
                    bus.io_write_byte(0x04BE, access_mode);
                    if !mounts_first {
                        bus.insert_floppy(0, disk, None);
                    }
                    let (milliseconds, found) = time_of_read_id(&mut bus, 0);
                    assert!(
                        found && milliseconds < REVOLUTION,
                        "{model:?}, {media_type:?}: {milliseconds} ms"
                    );
                }
            }
        }
    }

    #[test]
    fn an_inserted_disk_has_a_signal_hold_after_its_arrival_changes_the_speed() {
        for model in THREE_MODE_MODELS {
            let double = || uniform_disk(D88MediaType::Disk2DD, 8, 2);
            let mut bus = bus_with_two_disks(model, double);
            force_ready(&mut bus);
            bus.insert_floppy(0, uniform_disk(D88MediaType::Disk2HD, 8, 3), None);
            while !bus.floppy_present(0) {
                bus.set_current_cycle(bus.current_cycle() + 1000);
            }
            let (milliseconds, found) = time_of_read_id(&mut bus, 0);
            assert!(
                found && (HOLD - 1.0..HOLD + REVOLUTION).contains(&milliseconds),
                "{model:?}: {milliseconds} ms after the arrival"
            );
        }
    }

    /// The carriage settles 14.6 ms after its last step. The head load takes 2 ms,
    /// and an ID passes every 6.4 ms.
    #[test]
    fn the_head_of_a_3_mode_drive_reads_after_the_settle_time() {
        for model in THREE_MODE_MODELS {
            let disk = || uniform_disk(D88MediaType::Disk2HD, 26, 1);
            let mut bus = bus_with_two_disks(model, disk);
            for byte in [0x03, 0xCF, 0x02] {
                bus.io_write_byte(0x92, byte);
            }
            for cylinder in [5, 0] {
                for byte in [0x0F, 0x00, cylinder] {
                    bus.io_write_byte(0x92, byte);
                }
                while bus.floppy.fdc_1mb().state.drive_st0[0] & 0x20 == 0 {
                    bus.set_current_cycle(bus.current_cycle() + 100);
                }
                bus.io_write_byte(0x92, 0x08);
                bus.io_read_byte(0x92);
                bus.io_read_byte(0x92);
            }
            let last_step = bus.floppy_drives[0][0]
                .capture_state()
                .carriage
                .pulse_start_nanoseconds
                .expect("the seek stepped");
            let (_, found) = time_of_read_id(&mut bus, 0);
            let milliseconds = (bus.fdc_now() - last_step) as f64 / 1_000_000.0;
            assert!(
                found && (14.6..14.6 + 2.3 + 8.0).contains(&milliseconds),
                "{model:?}: {milliseconds} ms after the last step"
            );
        }
    }

    #[test]
    fn state_captured_during_a_signal_hold_resumes_the_same_transfer() {
        for model in THREE_MODE_MODELS {
            let mut bus = bus_with_two_disks(model, patterned_disk);
            force_ready(&mut bus);
            bus.io_write_byte(0x04BE, 0x11);
            bus.io_write_byte(0x04BE, 0x10);
            let start = bus.current_cycle();
            start_read_of_two_sectors(&mut bus);
            let middle = start + cycles_of_microseconds(&bus, 200_000);
            bus.set_current_cycle(middle);
            let state = bus
                .capture_runtime_state()
                .expect("capture of the bus state");

            let first_run = finish_transfer(&mut bus);
            assert!(milliseconds_since(&bus, start) > HOLD, "{model:?}");
            assert_eq!(first_run.1[..3], [0x00, 0x00, 0x00], "{model:?}");
            assert_eq!(first_run.2[TRANSFER_BYTES as usize - 1], (2047 % 251) as u8);

            bus.restore_runtime_state(state)
                .expect("restore of the bus state");
            assert_eq!(finish_transfer(&mut bus), first_run, "{model:?}");
        }
    }

    #[test]
    fn three_mode_drive_reads_each_disk_in_its_access_mode_after_a_swap() {
        for model in THREE_MODE_MODELS {
            let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
            force_ready(&mut bus);
            for (name, media_type, count, size_code, readable_mode) in [
                ("2DD 8 sectors", D88MediaType::Disk2DD, 8, 2, 0),
                ("2HD 8 sectors", D88MediaType::Disk2HD, 8, 3, 1),
                ("2DD 9 sectors", D88MediaType::Disk2DD, 9, 2, 0),
                ("2HD 18 sectors", D88MediaType::Disk2HD, 18, 2, 2),
                ("2HD 15 sectors", D88MediaType::Disk2HD, 15, 2, 1),
                ("2DD 16 sectors", D88MediaType::Disk2DD, 16, 1, 0),
                ("2HD 26 sectors", D88MediaType::Disk2HD, 26, 1, 1),
            ] {
                bus.insert_floppy(0, uniform_disk(media_type, count, size_code), None);
                bus.set_current_cycle(bus.current_cycle() + SETTLE_CYCLES);
                for (index, (media, access_mode)) in ACCESS_MODES.into_iter().enumerate() {
                    bus.io_write_byte(0xBE, media);
                    bus.io_write_byte(0x04BE, access_mode);
                    assert_eq!(bus.io_read_byte(0xBE), 0xF8 | media, "{model:?} {name}");
                    assert_eq!(bus.io_read_byte(0x04BE), 0xEE | access_mode);
                    assert_eq!(
                        finds_an_id(&mut bus),
                        index == readable_mode,
                        "{model:?} {name}, mode {index}"
                    );
                }
            }
        }
    }

    #[test]
    fn access_mode_port_exists_on_the_models_with_1440k_drives() {
        for (model, value) in [
            (MachineModel::PC9801F, 0xFF),
            (MachineModel::PC9801VM, 0xFF),
            (MachineModel::PC9801VX, 0xFF),
            (MachineModel::PC9801RS, 0xFF),
            (MachineModel::PC9801RA, 0xFF),
            (MachineModel::PC9821AS, 0xFE),
            (MachineModel::PC9821AP, 0xFE),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
            bus.io_write_byte(0x04BE, 0x10);
            assert_eq!(bus.io_read_byte(0x04BE), value, "{model:?}");
        }
    }

    #[test]
    fn state_restores_the_access_mode_and_rejects_invalid_ports() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9821AP, CpuMode::High, 48000);
        let capture = |bus: &mut Pc9801Bus<NoTrace>| {
            bus.capture_runtime_state()
                .expect("capture of the bus state")
        };
        bus.io_write_byte(0x04BE, 0x31);
        let state = capture(&mut bus);
        bus.io_write_byte(0x04BE, 0x30);
        bus.io_write_byte(0x04BE, 0x00);
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(bus.io_read_byte(0x04BE), 0xFF);
        assert_eq!(bus.floppy_access_mode(0), Some(AccessMode::Standard));
        assert_eq!(bus.floppy_access_mode(1), Some(AccessMode::HighCapacity));

        let mut without_port = capture(&mut bus);
        without_port.three_mode_port = None;
        assert!(bus.restore_runtime_state(without_port).is_err());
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
    fn the_pc9801f_controls_only_the_motors_of_the_640k_drives() {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::High, 48000);
        let motors = |bus: &Pc9801Bus<NoTrace>| {
            [0, 1].map(|interface| bus.floppy_drives[interface][1].spindle().motor_on())
        };
        assert_eq!(motors(&bus), [true, true], "the disks spin at power-on");
        bus.set_current_cycle(1000);
        bus.io_write_byte(0x94, 0x00);
        assert_eq!(motors(&bus), [true, true]);
        bus.io_write_byte(0xCC, 0x00);
        assert_eq!(motors(&bus), [true, false]);
        bus.io_write_byte(0xCC, 0x08);
        assert_eq!(motors(&bus), [true, true]);
    }

    #[test]
    fn a_command_with_forced_ready_waits_for_the_signals_of_the_drive() {
        /// Signal hold of the FD1155D in milliseconds.
        const HOLD: f64 = 403.5;
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801RS, CpuMode::High, 48000);
        bus.insert_floppy(0, patterned_disk(), None);
        bus.set_current_cycle(1000);
        bus.io_write_byte(0xBE, 0x07);
        bus.io_write_byte(0x94, 0x58);
        let limit = cycles_of_microseconds(&bus, 300_000);
        issue_read_id(&mut bus);
        bus.io_write_byte(0x94, 0x50);
        assert_eq!(wait_for_read_id(&mut bus, limit), None);
        let start = bus.current_cycle();
        bus.io_write_byte(0x94, 0x58);
        wait_for_read_id(&mut bus, 2 * limit).expect("the disk turns again");
        let milliseconds = milliseconds_since(&bus, start);
        assert!(
            (HOLD..HOLD + REVOLUTION).contains(&milliseconds),
            "{milliseconds} ms after the motor start"
        );
    }

    #[test]
    fn the_ready_signal_follows_the_motor() {
        for (model, hold_microseconds) in [
            (MachineModel::PC9801RS, 403_500),
            (MachineModel::PC9821AP, 484_200),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, 48000);
            bus.insert_floppy(0, patterned_disk(), None);
            bus.set_current_cycle(1000);
            bus.io_write_byte(0xBE, 0x07);
            bus.io_write_byte(0x94, 0x18);
            let ready = |bus: &mut Pc9801Bus<NoTrace>| {
                bus.io_write_byte(0x92, 0x04);
                bus.io_write_byte(0x92, 0x00);
                let end = bus.current_cycle() + 1_000;
                bus.set_current_cycle(end);
                bus.io_read_byte(0x92) & 0x20 != 0
            };
            assert!(ready(&mut bus), "{model:?}: the drives turn at power-on");
            for _ in 0..2 {
                bus.io_write_byte(0x92, 0x08);
                bus.io_read_byte(0x92);
                bus.io_read_byte(0x92);
            }

            bus.io_write_byte(0x94, 0x10);
            assert!(!ready(&mut bus), "{model:?}: the motor is off");
            bus.io_write_byte(0x92, 0x08);
            assert_eq!(bus.io_read_byte(0x92), 0xC8, "{model:?}");
            bus.io_read_byte(0x92);

            let start = bus.current_cycle();
            bus.io_write_byte(0x94, 0x18);
            let end = start + cycles_of_microseconds(&bus, hold_microseconds);
            bus.set_current_cycle(end - 2_000);
            assert!(!ready(&mut bus), "{model:?}: the signal hold runs");
            let state = bus.capture_runtime_state().expect("capture of the bus");
            for _ in 0..2 {
                bus.set_current_cycle(end + 10);
                assert!(ready(&mut bus), "{model:?}: the signal hold is over");
                bus.io_write_byte(0x92, 0x08);
                assert_eq!(bus.io_read_byte(0x92), 0xC0, "{model:?}");
                bus.io_read_byte(0x92);
                bus.restore_runtime_state(state.clone())
                    .expect("restore of the bus");
            }
        }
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
            (cycle, bus.floppy_drives[0][0].resting_cylinder())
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

    #[test]
    fn the_640k_control_changes_the_forced_ready_signal_only_with_its_enable_bit() {
        for (machine_model, interface, kept) in [
            (MachineModel::PC9801F, 1, false),
            (MachineModel::PC9801VM, 1, true),
            (MachineModel::PC9801RA, 1, true),
            (MachineModel::PC9801RA, 0, false),
        ] {
            let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::Low, 48_000);
            for (value, forced_ready) in [
                (0x68, true),
                (0x08, kept),
                (0x28, false),
                (0x48, !kept),
                (0x60, true),
            ] {
                bus.write_fdc_control(interface, value);
                let control = bus.floppy.interface_fdc_mut(interface).state.control;
                assert_eq!(
                    control & FDC_CONTROL_FORCED_READY != 0,
                    forced_ready,
                    "{machine_model:?} interface {interface} value {value:02X}h"
                );
            }
        }
    }
}
