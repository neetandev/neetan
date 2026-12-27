//! MB8877 floppy controller glue for the X1.
//!
//! The MB8877 (WD1793 family) hangs straight off the main Z80 and moves sector
//! data one byte at a time through the data register, paced by the DRQ line:
//! the BIOS polls the status register for BUSY / DRQ, while X1 turbo software
//! arms the Z80 DMA, whose ready input the same DRQ line feeds. The
//! controller's completion interrupt is not routed to the daisy chain; the
//! BIOS polls instead.
//!
//! Registers live at `0x0FF8-0x0FFB`; `0x0FFC` is the drive/side/motor control
//! latch. On the turbo, reads of `0x0FFC`/`0x0FFD` select FM / MFM recording and
//! reads of `0x0FFE`/`0x0FFF` select 2HD / 2D and 2DD media with the spindle
//! speed of all drives.
//!
//! The drives follow the physical model of a 5.25-inch drive. A command waits
//! for the head and for the sectors on the turning disk.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! MB8877 status reads not ready while the selected drive holds no present
//! disk and while the drive gives no ready signal.
//!
//! The drive interface keeps the motor on for [`MOTOR_OFF_DELAY_NANOSECONDS`]
//! after the motor bit of the control latch clears. Disk loaders clear the bit
//! and go on with commands to the drive in this time.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive::{self, FD1155D_DUAL_SPEED, MediaDensity},
    wd17xx_fdc::RotationalTiming,
};

use super::{OPEN_BUS, X1Bus};
use crate::scheduler::EventX1;

/// Status register (read) and command register (write).
const FDC_STATUS_COMMAND: u16 = 0x0FF8;
/// Track register.
const FDC_TRACK: u16 = 0x0FF9;
/// Sector register.
const FDC_SECTOR: u16 = 0x0FFA;
/// Data register (PIO transfer).
const FDC_DATA: u16 = 0x0FFB;
/// Drive/side/motor control latch (write); FM density select (read).
const FDC_CONTROL_FM: u16 = 0x0FFC;
/// MFM density select (read).
const FDC_CONTROL_MFM: u16 = 0x0FFD;
/// 2HD media select (read).
const FDC_CONTROL_2HD: u16 = 0x0FFE;
/// 2D and 2DD media select (read).
const FDC_CONTROL_2D: u16 = 0x0FFF;

/// Spindle speed in revolutions per minute that sets the arrival delay of an
/// inserted disk.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Timing of the MB8877 with 5.25-inch drives. The disk turns at 360 rpm for
/// 2HD and at 300 rpm for 2D and 2DD.
pub(super) const FDC_TIMING: RotationalTiming = RotationalTiming::fd179x(FD1155D_DUAL_SPEED);

/// Time from the clear of the motor bit until the drive interface stops the
/// motor, in nanoseconds. The motor signal stays active for about 1.2 s.
const MOTOR_OFF_DELAY_NANOSECONDS: u64 = 1_200_000_000;

/// Control-latch bit fields at `0x0FFC`.
const CONTROL_DRIVE_MASK: u8 = 0x03;
const CONTROL_SIDE: u8 = 0x10;
const CONTROL_MOTOR: u8 = 0x80;

impl<T: TraceSink> X1Bus<T> {
    /// Reads an FDC port (`0x0FF8-0x0FFF`).
    pub(super) fn fdc_read(&mut self, port: u16) -> u8 {
        let now = self.effective_cycle();
        match port {
            FDC_STATUS_COMMAND => {
                let value = self.fdc.read_status(now);
                self.sync_fdc_schedule();
                value
            }
            FDC_TRACK => self.fdc.read_track_register(),
            FDC_SECTOR => self.fdc.read_sector_register(),
            FDC_DATA => {
                let value = self.fdc.read_data_pio(now);
                self.sync_fdc_schedule();
                value
            }
            FDC_CONTROL_FM if self.model.is_turbo() => {
                self.fdc.set_double_density(false, now);
                self.sync_fdc_schedule();
                OPEN_BUS
            }
            FDC_CONTROL_MFM if self.model.is_turbo() => {
                self.fdc.set_double_density(true, now);
                self.sync_fdc_schedule();
                OPEN_BUS
            }
            FDC_CONTROL_2HD if self.model.is_turbo() => {
                self.fdc.set_media_density(MediaDensity::High, now);
                self.sync_fdc_schedule();
                OPEN_BUS
            }
            FDC_CONTROL_2D if self.model.is_turbo() => {
                self.fdc.set_media_density(MediaDensity::Double, now);
                self.sync_fdc_schedule();
                OPEN_BUS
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
                device: trace_id::device::X1_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let cylinder = self.fdc.read_track_register();
        let record = self.fdc.read_sector_register();
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::X1_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(cylinder)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(record)),
                    },
                ],
            }),
        );
    }

    /// Writes an FDC port (`0x0FF8-0x0FFF`).
    pub(super) fn fdc_write(&mut self, port: u16, value: u8) {
        let now = self.effective_cycle();
        match port {
            FDC_STATUS_COMMAND => {
                self.fdc.write_command(value, now);
                self.trace_fdc_read_command(value);
                self.sync_fdc_schedule();
            }
            FDC_TRACK => {
                self.fdc.write_track_register(value, now);
                self.sync_fdc_schedule();
            }
            FDC_SECTOR => {
                self.fdc.write_sector_register(value, now);
                self.sync_fdc_schedule();
            }
            FDC_DATA => {
                self.fdc.write_data_pio(value, now);
                self.sync_fdc_schedule();
            }
            FDC_CONTROL_FM => {
                self.fdc
                    .select_drive((value & CONTROL_DRIVE_MASK) as usize, now);
                self.fdc.set_side(u8::from(value & CONTROL_SIDE != 0), now);
                if value & CONTROL_MOTOR != 0 {
                    self.fdc.set_motor(true, now);
                } else if !self.fdc.motor_stop_pending() {
                    self.fdc.stop_motor_after(MOTOR_OFF_DELAY_NANOSECONDS, now);
                }
                self.sync_fdc_schedule();
            }
            _ => {}
        }
    }

    /// Schedules (or cancels) the controller's next command-completion task or
    /// lost-data deadline.
    pub(super) fn sync_fdc_schedule(&mut self) {
        match self.fdc.next_task_cycle() {
            Some(cycle) => self.scheduler.schedule(EventX1::FdcSeekComplete, cycle),
            None => self.scheduler.cancel(EventX1::FdcSeekComplete),
        }
    }

    /// Runs the controller's scheduled command task (seek settle, sector fetch,
    /// the next record of a multi-sector transfer or a lost-data deadline).
    /// Transfer commands stage their bytes behind the DRQ line; the CPU-polled
    /// data register and the turbo Z80 DMA both drain them from there.
    pub(super) fn on_fdc_seek_complete(&mut self, now: u64) {
        let outcome = self.fdc.run_task(now);
        debug_assert!(outcome.dma_read.is_none() && outcome.dma_write_len.is_none());
        self.sync_fdc_schedule();
        self.sync_interrupts();
        self.sync_dma_tick();
    }

    /// Mounts a floppy image into `drive`, remembering its backing path.
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: std::path::PathBuf) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted at
    /// power-on is present at once.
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
        self.sync_fdc_schedule();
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
        self.sync_fdc_schedule();
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        self.fdc.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.sync_fdc_schedule();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventX1::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventX1::FloppyArrival),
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
    use crate::X1Model;

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// Machine cycles that cover the time from a motor start or a speed change to
    /// the ready signal of the drive.
    const MOTOR_START_CYCLES: u64 = 1_700_000;

    /// MB8877 status bit of a drive without a present disk.
    const STATUS_NOT_READY: u8 = 0x80;

    /// MB8877 status bit of a search that found no sector.
    const STATUS_RECORD_NOT_FOUND: u8 = 0x10;

    /// MB8877 command byte of FORCE INTERRUPT without an interrupt condition.
    const COMMAND_FORCE_INTERRUPT: u8 = 0xD0;

    /// MB8877 command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// Builds a 2D disk with one 256-byte sector on track 0.
    fn single_sector_image() -> FloppyImage {
        filled_image(0xA5)
    }

    /// Mounts a disk at power-on, selects drive 0 with the motor on and swaps
    /// the disk in place at [`SWAP_CYCLE`]. Returns the bus and the arrival
    /// cycle.
    fn swap_disk() -> (X1Bus, u64) {
        let mut bus = X1Bus::new(X1Model::X1, 48_000);
        bus.insert_floppy_backed(0, filled_image(0x55), common::MediaBacking::Ram);
        bus.fdc_write(FDC_CONTROL_FM, CONTROL_MOTOR);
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
    fn arrival_event_cycle(bus: &X1Bus) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[EventX1::FloppyArrival as usize]
    }

    /// Runs the issued command to the start of its data transfer or to its end.
    fn run_to_transfer(bus: &mut X1Bus) {
        while bus.fdc.next_drq_cycle().is_none() {
            let Some(task_cycle) = bus.fdc.next_task_cycle() else {
                return;
            };
            bus.set_current_cycle(task_cycle);
            bus.process_events();
        }
    }

    /// Starts the motor of drive 0 and waits until the drive is ready.
    fn start_motor(bus: &mut X1Bus) {
        bus.fdc_write(FDC_CONTROL_FM, CONTROL_MOTOR);
        bus.set_current_cycle(bus.current_cycle() + MOTOR_START_CYCLES);
        bus.process_events();
    }

    /// Reads sector 1 of drive 0 and returns its first byte, or `None` when
    /// the command transfers no data.
    fn read_first_byte(bus: &mut X1Bus) -> Option<u8> {
        bus.fdc_write(FDC_SECTOR, 1);
        bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_READ_SECTOR);
        run_to_transfer(bus);
        let first_byte_cycle = bus.fdc.next_drq_cycle()?;
        bus.set_current_cycle(first_byte_cycle);
        Some(bus.fdc_read(FDC_DATA))
    }

    /// Asserts that drive 0 reports no present disk.
    fn assert_drive_empty(bus: &mut X1Bus) {
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), None);
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut X1Bus, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        bus.process_events();
        assert_ne!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);

        bus.set_current_cycle(arrival);
        bus.process_events();
        assert_eq!(arrival_event_cycle(bus), None);
        assert_eq!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
        assert_eq!(read_first_byte(bus), Some(0xAA));
    }

    #[test]
    fn the_motor_runs_on_after_its_latch_bit_clears() {
        let mut bus = X1Bus::new(X1Model::X1, 48_000);
        bus.insert_floppy_backed(0, single_sector_image(), common::MediaBacking::Ram);
        start_motor(&mut bus);
        let delay = u64::from(bus.cpu_clock_hz()) * 6 / 5;
        let stop = bus.current_cycle();
        bus.fdc_write(FDC_CONTROL_FM, 0);
        bus.set_current_cycle(stop + delay / 2);
        bus.fdc_write(FDC_CONTROL_FM, 0);
        for (cycle, not_ready) in [(stop + delay - 1, 0), (stop + delay, STATUS_NOT_READY)] {
            bus.set_current_cycle(cycle);
            bus.process_events();
            let status = bus.fdc_read(FDC_STATUS_COMMAND);
            assert_eq!(status & STATUS_NOT_READY, not_ready, "cycle {cycle}");
        }

        start_motor(&mut bus);
        let stop = bus.current_cycle();
        bus.fdc_write(FDC_CONTROL_FM, 0);
        bus.set_current_cycle(stop + delay / 2);
        bus.fdc_write(FDC_CONTROL_FM, CONTROL_MOTOR);
        bus.set_current_cycle(stop + 2 * delay);
        bus.process_events();
        assert_eq!(bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_NOT_READY, 0);
    }

    #[test]
    fn a_state_captured_during_the_motor_stop_delay_keeps_the_stop_time() {
        let mut bus = X1Bus::new(X1Model::X1, 48_000);
        bus.insert_floppy_backed(0, single_sector_image(), common::MediaBacking::Ram);
        start_motor(&mut bus);
        let delay = u64::from(bus.cpu_clock_hz()) * 6 / 5;
        let stop = bus.current_cycle();
        bus.fdc_write(FDC_CONTROL_FM, 0);
        bus.set_current_cycle(stop + delay / 2);
        bus.process_events();
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        for _ in 0..2 {
            assert!(bus.fdc.motor_stop_pending());
            assert_eq!(read_first_byte(&mut bus), Some(0xA5));
            bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_FORCE_INTERRUPT);
            for (cycle, not_ready) in [(stop + delay - 1, 0), (stop + delay, STATUS_NOT_READY)] {
                bus.set_current_cycle(cycle);
                bus.process_events();
                let status = bus.fdc_read(FDC_STATUS_COMMAND);
                assert_eq!(status & STATUS_NOT_READY, not_ready, "cycle {cycle}");
            }
            bus.restore_runtime_state(state.clone())
                .expect("restore of the bus state");
        }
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
        state.scheduler.fire_cycles[EventX1::FloppyArrival as usize] = None;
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
        filled_image_of(D88MediaType::Disk2D, fill)
    }

    /// Builds the disk of [`filled_image`] with a media type.
    fn filled_image_of(media_type: D88MediaType, fill: u8) -> FloppyImage {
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
            media_type,
            vec![Some(vec![sector])],
        ))
    }

    #[test]
    fn the_turbo_reads_a_2hd_disk_only_after_the_2hd_select() {
        let mut bus = X1Bus::new(X1Model::X1Turbo, 48_000);
        let image = filled_image_of(D88MediaType::Disk2HD, 0x5A);
        bus.insert_floppy_backed(0, image, common::MediaBacking::Ram);
        bus.fdc_read(FDC_CONTROL_2HD);
        start_motor(&mut bus);
        assert_eq!(read_first_byte(&mut bus), Some(0x5A));

        bus.fdc_write(FDC_STATUS_COMMAND, COMMAND_FORCE_INTERRUPT);
        bus.fdc_read(FDC_CONTROL_2D);
        start_motor(&mut bus);
        assert_eq!(read_first_byte(&mut bus), None);
        assert_ne!(
            bus.fdc_read(FDC_STATUS_COMMAND) & STATUS_RECORD_NOT_FOUND,
            0
        );
    }

    #[test]
    fn guest_sector_read_records_floppy_activity_until_taken() {
        let mut bus = X1Bus::new(X1Model::X1, 48_000);
        bus.insert_floppy_backed(0, single_sector_image(), common::MediaBacking::Ram);
        start_motor(&mut bus);
        bus.fdc_write(FDC_SECTOR, 1);
        bus.fdc_write(FDC_STATUS_COMMAND, 0x80);
        assert!(bus.take_drive_activity().is_idle());

        run_to_transfer(&mut bus);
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
