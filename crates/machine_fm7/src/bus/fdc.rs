//! MB8877 floppy controller glue for the FM-7.
//!
//! The MB8877 (WD1793 family) hangs off the main 6809 at `0xFD18-0xFD1F` and moves
//! sector data one byte at a time through the data register: the base FM-7 has no
//! DMA, so software polls the `0xFD1F` DRQ line to transfer each byte and the
//! `0xFD1F` IRQ line / `0xFD18` status for completion. Motor spin-up is deferred
//! 0.3 s and spin-down 0.05 s after the `0xFD1D` motor bit changes; the controller
//! only sees the motor once the delay elapses.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! MB8877 status reads not ready while the selected drive holds no present
//! disk.

use std::path::PathBuf;

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    wd17xx_fdc::{FixedDelayTiming, FixedSeek, WD17XX_PLATFORM_FM7, Wd17xxFdc, Wd17xxTiming},
};

use super::{Fm7Bus, OPEN_BUS};
use crate::scheduler::EventFm7;

/// `0xFD18` MB8877 status (read) and command (write) register.
const PORT_FDC_STATUS_COMMAND: u8 = 0x18;
/// `0xFD19` MB8877 track register.
const PORT_FDC_TRACK: u8 = 0x19;
/// `0xFD1A` MB8877 sector register.
const PORT_FDC_SECTOR: u8 = 0x1A;
/// `0xFD1B` MB8877 data register (PIO transfer).
const PORT_FDC_DATA: u8 = 0x1B;
/// `0xFD1C` side-select register.
const PORT_FDC_SIDE: u8 = 0x1C;
/// `0xFD1D` drive-select and motor register.
const PORT_FDC_DRIVE_MOTOR: u8 = 0x1D;
/// `0xFD1E` register present only on the AV40 (out of scope); reads open bus.
const PORT_FDC_UNUSED: u8 = 0x1E;
/// `0xFD1F` DRQ/IRQ status register (read-only).
const PORT_FDC_DRQ_IRQ: u8 = 0x1F;

/// `0xFD1C` write bit selecting the head/side.
const SIDE_SELECT_MASK: u8 = 0x01;
/// `0xFD1C` read base with only the side bit meaningful; upper bits read as one.
const SIDE_READBACK_BASE: u8 = 0xFE;

/// `0xFD1D` write bits selecting the active drive.
const DRIVE_SELECT_MASK: u8 = 0x03;
/// `0xFD1D` write bit requesting the motor to spin.
const MOTOR_REQUEST_BIT: u8 = 0x80;
/// `0xFD1D` read base with the drive-select and motor bits overlaid.
const DRIVE_MOTOR_READBACK_BASE: u8 = 0x3C;
/// `0xFD1D` read bit reporting the motor as spinning on a fitted drive.
const MOTOR_READY_BIT: u8 = 0x80;

/// `0xFD1F` read base; the low six bits always read as one.
const DRQ_IRQ_READBACK_BASE: u8 = 0x3F;
/// `0xFD1F` read bit reporting a pending data request (DRQ).
const DRQ_STATUS_BIT: u8 = 0x80;
/// `0xFD1F` read bit reporting a pending controller interrupt (IRQ).
const IRQ_STATUS_BIT: u8 = 0x40;

/// Spindle speed of the 2D drive in revolutions per minute. The 2D drive
/// spins at 300 rpm.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Timing of the MB8877 and its drives. A seek takes the step period of rate 0
/// at the 1 MHz controller clock of the 2D drives. The sector delay covers the
/// head settle and the wait for the addressed record.
const FDC_TIMING: Wd17xxTiming = Wd17xxTiming::FixedDelay(FixedDelayTiming {
    seek: FixedSeek::WholeSeek(6_000_000),
    sector_delay_nanoseconds: 15_000_000,
    revolution_nanoseconds: 200_000_000,
});

/// Motor spin-up delay before the controller sees the motor, in microseconds.
const MOTOR_SPIN_UP_MICROS: u64 = 300_000;
/// Motor spin-down delay after the motor request clears, in microseconds.
const MOTOR_SPIN_DOWN_MICROS: u64 = 50_000;

/// Builds the MB8877 controller with the FM-7 wiring.
pub(super) fn new_fdc(cpu_clock_hz: u32) -> Wd17xxFdc<WD17XX_PLATFORM_FM7> {
    let mut fdc = Wd17xxFdc::new(cpu_clock_hz, FDC_TIMING);
    // The real WD1793 always asserts its interrupt line on command completion;
    // the FM-7 gates delivery to the CPU with the `0xFD02` bit 4 mask instead. So
    // the chip output stays enabled and `0xFD1F` bit 6 reports the raw line.
    fdc.set_irq_enable(true);
    fdc
}

impl<T: TraceSink> Fm7Bus<T> {
    /// Reads an FDC port (`0xFD18-0xFD1F`).
    pub(crate) fn fdc_read(&mut self, port: u8) -> u8 {
        let now = self.current_cycle();
        match port {
            PORT_FDC_STATUS_COMMAND => {
                let value = self.fdc.read_status(now);
                self.sync_fdc_schedule();
                self.sync_fdc_interrupt();
                value
            }
            PORT_FDC_TRACK => self.fdc.read_track_register(),
            PORT_FDC_SECTOR => self.fdc.read_sector_register(),
            PORT_FDC_DATA => {
                let value = self.fdc.read_data_pio(now);
                self.sync_fdc_schedule();
                self.sync_fdc_interrupt();
                value
            }
            PORT_FDC_SIDE => SIDE_READBACK_BASE | self.fdc_side,
            PORT_FDC_DRIVE_MOTOR => self.fdc_drive_motor_readback(),
            PORT_FDC_UNUSED => OPEN_BUS,
            PORT_FDC_DRQ_IRQ => {
                let mut value = DRQ_IRQ_READBACK_BASE;
                if self.fdc.drq_line(now) {
                    value |= DRQ_STATUS_BIT;
                }
                if self.fdc.irq_line() {
                    value |= IRQ_STATUS_BIT;
                }
                value
            }
            _ => OPEN_BUS,
        }
    }

    /// Emits an FDC read device trace event for a read-sector command.
    fn trace_fdc_read_command(&mut self, command: u8) {
        // WD17xx Type II Read Sector opcodes are 0x80..0x9F.
        if command & 0xE0 != 0x80 {
            return;
        }
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::FM7_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let drive = self.fdc_drive_select;
        let head = self.fdc_side;
        let cylinder = self.fdc.read_track_register();
        let record = self.fdc.read_sector_register();
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle(), Some(u64::from(self.cpu_clock_hz()))),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::FM7_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::DRIVE,
                        value: TraceValue::Unsigned(u64::from(drive)),
                    },
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(cylinder)),
                    },
                    TraceField {
                        name: trace_id::field::HEAD,
                        value: TraceValue::Unsigned(u64::from(head)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(record)),
                    },
                ],
            }),
        );
    }

    /// Writes an FDC port (`0xFD18-0xFD1F`).
    pub(crate) fn fdc_write(&mut self, port: u8, value: u8) {
        let now = self.current_cycle();
        match port {
            PORT_FDC_STATUS_COMMAND => {
                self.fdc.write_command(value, now);
                self.trace_fdc_read_command(value);
                self.sync_fdc_schedule();
                self.sync_fdc_interrupt();
            }
            PORT_FDC_TRACK => self.fdc.write_track_register(value, now),
            PORT_FDC_SECTOR => self.fdc.write_sector_register(value, now),
            PORT_FDC_DATA => {
                self.fdc.write_data_pio(value, now);
                self.sync_fdc_schedule();
                self.sync_fdc_interrupt();
            }
            PORT_FDC_SIDE => {
                self.fdc_side = value & SIDE_SELECT_MASK;
                self.fdc.set_side(self.fdc_side, now);
            }
            PORT_FDC_DRIVE_MOTOR => {
                self.fdc_drive_select = value & DRIVE_SELECT_MASK;
                self.fdc
                    .select_drive(usize::from(self.fdc_drive_select), now);
                self.request_fdc_motor(value & MOTOR_REQUEST_BIT != 0);
            }
            PORT_FDC_UNUSED | PORT_FDC_DRQ_IRQ => {}
            _ => {}
        }
    }

    /// The `0xFD1D` readback: drive-select bits over the fixed base, plus the motor
    /// bit when the motor is requested and the selected drive is fitted. The bit
    /// reflects the written control latch immediately; the boot ROM checks it a
    /// few microseconds after switching the motor on and performs the physical
    /// spin-up wait itself.
    fn fdc_drive_motor_readback(&self) -> u8 {
        let mut value = DRIVE_MOTOR_READBACK_BASE | self.fdc_drive_select;
        if self.fdc_motor_requested && self.fdc_drive_select < self.model().drive_count() {
            value |= MOTOR_READY_BIT;
        }
        value
    }

    /// Requests the motor on or off, scheduling the spin-up/spin-down delay after
    /// which the controller sees the change. A new request cancels any pending
    /// transition so rapid toggles do not stack.
    fn request_fdc_motor(&mut self, requested: bool) {
        if requested == self.fdc_motor_requested {
            return;
        }
        self.fdc_motor_requested = requested;
        self.scheduler.cancel(EventFm7::FdcMotorOn);
        self.scheduler.cancel(EventFm7::FdcMotorOff);
        if requested {
            let delay = self.micros_to_main_cycles(MOTOR_SPIN_UP_MICROS);
            self.scheduler
                .schedule(EventFm7::FdcMotorOn, self.current_cycle() + delay);
        } else {
            let delay = self.micros_to_main_cycles(MOTOR_SPIN_DOWN_MICROS);
            self.scheduler
                .schedule(EventFm7::FdcMotorOff, self.current_cycle() + delay);
        }
    }

    /// Handles the motor spin-up event: the controller now sees the motor.
    pub(crate) fn on_fdc_motor_on(&mut self) {
        self.fdc_motor_on = true;
        self.fdc.set_motor(true, self.current_cycle);
    }

    /// Handles the motor spin-down event: the controller now sees the motor stop.
    pub(crate) fn on_fdc_motor_off(&mut self) {
        self.fdc_motor_on = false;
        self.fdc.set_motor(false, self.current_cycle);
    }

    /// Schedules (or cancels) the controller's next command-completion task or
    /// lost-data deadline.
    pub(crate) fn sync_fdc_schedule(&mut self) {
        match self.fdc.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventFm7::FdcSeekComplete, cycle),
            None => self.scheduler.cancel(EventFm7::FdcSeekComplete),
        }
    }

    /// Runs the controller's scheduled command task (seek settle, sector fetch, or
    /// the next record of a multi-sector transfer). Transfer commands stage their
    /// bytes behind the DRQ line for the CPU-polled data register to drain.
    pub(crate) fn on_fdc_seek_complete(&mut self, now: u64) {
        let outcome = self.fdc.run_task(now);
        debug_assert!(outcome.dma_read.is_none() && outcome.dma_write_len.is_none());
        self.sync_fdc_schedule();
        self.sync_fdc_interrupt();
    }

    /// Mirrors the controller's interrupt line into the main IRQ controller, where
    /// the `0xFD02` bit 4 mask gates delivery to the CPU.
    fn sync_fdc_interrupt(&mut self) {
        let line = self.fdc.irq_line();
        self.interrupts.set_fdc_pending(
            line,
            common::TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.cpu_clock_hz())),
            ),
            &mut self.tracer,
        );
    }

    /// Mounts a floppy image into `drive`, remembering its backing path.
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: PathBuf) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions at the main clock
    /// in effect. A disk mounted at power-on is present at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into `drive`, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.cpu_clock_hz()),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.fdc
            .insert(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.fdc.drive_image_bytes(drive)
    }

    /// Ejects and flushes the floppy in `drive`. A disk on its way never
    /// arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of `drive` without a flush. A disk on its way
    /// never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let (mounted, _) = self.fdc.take(drive);
        self.sync_floppy_arrival_event();
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(crate) fn on_floppy_arrival(&mut self) {
        self.fdc.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(crate) fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventFm7::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventFm7::FloppyArrival),
        }
    }

    /// Flushes every mounted floppy to its backing file.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        self.fdc.flush_all()
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them.
    pub fn take_drive_activity(&mut self) -> common::DriveActivity {
        common::DriveActivity {
            floppy: self.fdc.take_drive_access(),
            ..common::DriveActivity::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use device::floppy::d88::{D88Disk, D88MediaType, D88Sector};

    use super::*;
    use crate::{BootMode, Fm7Model, JoystickPortDevice};

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// MB8877 status bit of a drive without a present disk.
    const STATUS_NOT_READY: u8 = 0x80;

    /// MB8877 command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// Builds a 2D disk with one 256-byte sector on track 0.
    fn single_sector_image() -> FloppyImage {
        filled_image(0xA5)
    }

    /// Mounts a disk at power-on, selects drive 0 and swaps the disk in place
    /// at [`SWAP_CYCLE`]. Returns the bus and the arrival cycle.
    fn swap_disk() -> (Fm7Bus, u64) {
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Dos,
            JoystickPortDevice::Joystick,
            48_000,
        );
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.fdc_write(PORT_FDC_DRIVE_MOTOR, 0);
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy_backed(0, filled_image(0xAA), common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + floppy_drive::insert_delay_cycles(
                u64::from(bus.cpu_clock_hz()),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Returns the armed cycle of the floppy arrival event.
    fn arrival_event_cycle(bus: &Fm7Bus) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[EventFm7::FloppyArrival as usize]
    }

    /// Reads sector 1 of drive 0 and returns its first byte, or `None` when
    /// the command transfers no data.
    fn read_first_byte(bus: &mut Fm7Bus) -> Option<u8> {
        bus.fdc_write(PORT_FDC_SECTOR, 1);
        bus.fdc_write(PORT_FDC_STATUS_COMMAND, COMMAND_READ_SECTOR);
        let task_cycle = bus
            .fdc
            .next_task_cycle()
            .expect("the read sector task is scheduled");
        bus.set_current_cycle(task_cycle);
        bus.process_events();
        let first_byte_cycle = bus.fdc.next_drq_cycle()?;
        bus.set_current_cycle(first_byte_cycle);
        Some(bus.fdc_read(PORT_FDC_DATA))
    }

    /// Asserts that drive 0 reports no present disk.
    fn assert_drive_empty(bus: &mut Fm7Bus) {
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), None);
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut Fm7Bus, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        bus.process_events();
        assert_ne!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);

        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_eq!(arrival_event_cycle(bus), None);
        assert_eq!(bus.fdc_read(PORT_FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), Some(0xAA));
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(filled_image(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert_eq!(arrival_event_cycle(&bus), None);

        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_drive_empty(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventFm7::FloppyArrival as usize] = None;
        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_eq!(arrival_event_cycle(&bus), None);

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    /// Builds a 2D disk whose single 256-byte sector on track 0 holds `fill`.
    fn filled_image(fill: u8) -> FloppyImage {
        let sector = D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 1,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![fill; 256],
            source_offset: None,
        };
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![sector])],
        ))
    }

    #[test]
    fn guest_sector_read_records_floppy_activity_until_taken() {
        let mut bus = Fm7Bus::new(
            Fm7Model::Fm7,
            BootMode::Dos,
            JoystickPortDevice::Joystick,
            48_000,
        );
        bus.insert_floppy_backed(0, single_sector_image(), common::MediaBacking::Ram);
        bus.fdc_write(PORT_FDC_SECTOR, 1);
        bus.fdc_write(PORT_FDC_STATUS_COMMAND, 0x80);
        assert!(bus.take_drive_activity().is_idle());

        let task_cycle = bus
            .fdc
            .next_task_cycle()
            .expect("the read sector task is scheduled");
        bus.on_fdc_seek_complete(task_cycle);
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());
    }
}
