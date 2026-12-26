//! Floppy drives of the machine: motors, ready signals and disks.
//!
//! The machine has two FD1155D drives on the units 0 and 1. The unit number of
//! an FDC command selects the drive.
//!
//! The drives share one MOTOR ON line (Inside X68000, Outside X68000 and the
//! service manual). The motor bit of the drive select register controls it. The
//! motors run on after the bit clears.
//!
//! A drive is ready when its disk is clamped and its spindle turns at full
//! speed (Inside X68000, X68000 Technical Guide). The CT2 output of the OPM
//! forces the ready signal of the controller on every unit.
//!
//! The insert and the eject of a disk raise the FDD interrupt of the I/O
//! controller. A write to either drive control register clears it.

use common::TraceSink;
use device::{
    floppy::{FloppyImage, MountedFloppy},
    floppy_drive::{
        DriveModel, FD1155D, FloppyDrive,
        disk_access::{AccessMode, nanoseconds_to_clock_cycle, recorded_density},
    },
    upd765a_fdc::{AUXILIARY_RESET, sequencer::DRIVE_COUNT},
};

use super::X68kBus;
use crate::{IocSource, scheduler::EventX68k};

/// Drive units with an internal drive.
const INSTALLED_DRIVES: usize = 2;

/// Model of the internal floppy drives.
pub(super) const FLOPPY_DRIVE_MODEL: DriveModel = FD1155D;

/// Rotation speed of a 2HD floppy disk in revolutions per minute.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 360;

/// Seconds the motors run on after the motor bit clears. The motor stops "after
/// a while" (Inside X68000). XEiJ holds the ready signal for 3 seconds.
const MOTOR_RUN_ON_SECONDS: u64 = 3;

/// Creates the drives of the four units with the motors off and the heads on
/// cylinder 0.
pub(super) fn stopped_floppy_drives() -> [FloppyDrive; DRIVE_COUNT] {
    std::array::from_fn(|_| FloppyDrive::stopped(FLOPPY_DRIVE_MODEL))
}

impl<T: TraceSink> X68kBus<T> {
    /// Writes the drive option control register.
    pub(super) fn write_fdd_control(&mut self, value: u8) {
        let effects = self.fdd.write_control(value);
        if effects.clear_fdd_interrupt {
            self.interrupts.ioc.clear(IocSource::Fdd);
        }
        if effects.eject_request_mask != 0 {
            self.process_fdd_ejects(effects.eject_request_mask);
        }
    }

    /// Writes the drive select register: the motor line and the data rate.
    pub(super) fn write_fdd_select(&mut self, value: u8) {
        let run_on_cycles = self.motor_run_on_cycles();
        let effects = self.change_floppy_drives(|bus| {
            bus.fdd
                .write_select(value, bus.current_cycle, run_on_cycles)
        });
        if effects.clear_fdd_interrupt {
            self.interrupts.ioc.clear(IocSource::Fdd);
        }
    }

    /// Resets the controller and the drive control block. The reset of the OPM
    /// clears the forced ready signal. The disks and the head positions stay.
    pub(super) fn reset_floppy(&mut self) {
        let run_on_cycles = self.motor_run_on_cycles();
        self.write_fdc_auxiliary_command(AUXILIARY_RESET);
        self.change_floppy_drives(|bus| {
            bus.fdc.set_forced_ready(false);
            bus.fdd.reset(bus.current_cycle, run_on_cycles);
        });
    }

    /// Applies the OPM CT forced-ready control to the FDC ready lines.
    pub(super) fn set_fdc_forced_ready(&mut self, forced: bool) {
        if self.fdc.forced_ready() != forced {
            self.change_floppy_drives(|bus| bus.fdc.set_forced_ready(forced));
        }
    }

    /// Applies `change` to the motor line, the data rate, the disks or the
    /// forced ready signal. The steps that are due run before it. The drives,
    /// the ready signals and the sequencer then follow the change. Returns the
    /// result of `change`.
    fn change_floppy_drives<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        self.handle_fdc_execution();
        let result = change(self);
        self.update_floppy_spindles();
        self.sync_floppy_motor_event();
        self.update_floppy_signals();
        self.follow_floppy_spindles();
        self.sync_fdc_interrupt();
        result
    }

    /// Selects the speed of the drives and powers their motors on or off.
    fn update_floppy_spindles(&mut self) {
        let now = self.fdc_now();
        let density = self.fdd.media_density();
        let motors_powered = self.fdd.motors_powered();
        for drive in 0..INSTALLED_DRIVES {
            let disk = self
                .inserted_floppy(drive)
                .map(|mounted| recorded_density(mounted.image()));
            let floppy_drive = &mut self.floppy_drives[drive];
            floppy_drive.select_speed(density, AccessMode::Standard, disk, now);
            if motors_powered {
                floppy_drive.start_motor(now);
            } else {
                floppy_drive.stop_motor(now);
            }
        }
    }

    /// Passes the ready and the write protect signals of the drives to the
    /// controller. Its ready polling reports a changed ready signal.
    fn update_floppy_signals(&mut self) {
        let now = self.fdc_now();
        let mut ready_mask = 0u8;
        let mut protected_mask = 0u8;
        for drive in 0..INSTALLED_DRIVES {
            let mask = 1u8 << drive;
            let at_full_speed = self.floppy_drives[drive]
                .spindle()
                .full_speed_from()
                .is_some_and(|start| start <= now);
            if let Some(mounted) = self.inserted_floppy(drive) {
                if at_full_speed {
                    ready_mask |= mask;
                }
                if mounted.image().write_protected {
                    protected_mask |= mask;
                }
            }
        }
        self.fdc.set_drive_ready_mask(ready_mask);
        self.fdc.set_drive_write_protected_mask(protected_mask);
        for drive in 0..INSTALLED_DRIVES {
            self.fdc
                .signal_ready_line_change(drive, ready_mask & (1 << drive) != 0);
        }
    }

    /// Passes the track 0 signals of the drives to the controller. A unit
    /// without a drive gives none.
    pub(super) fn update_track_zero_lines(&mut self, now: u64) {
        for (drive, floppy_drive) in self.floppy_drives.iter().enumerate() {
            let at_track_zero = drive < INSTALLED_DRIVES && floppy_drive.at_track_zero(now);
            self.fdc.set_track_zero_line(drive, at_track_zero);
        }
    }

    /// Returns the run on time of the motors in CPU cycles.
    fn motor_run_on_cycles(&self) -> u64 {
        MOTOR_RUN_ON_SECONDS * self.cpu_clock_hz
    }

    /// Follows the drives at their full speed and at the end of the run on.
    pub(super) fn on_floppy_motor(&mut self) {
        self.change_floppy_drives(|bus| bus.fdd.complete_motor_run_on(bus.current_cycle));
    }

    /// Arms the motor event at the next time at which a drive reaches its full
    /// speed or the motors stop, or cancels it.
    fn sync_floppy_motor_event(&mut self) {
        let now = self.fdc_now();
        let clock_hz = self.floppy_clock_hz();
        let next = self.floppy_drives[..INSTALLED_DRIVES]
            .iter()
            .filter_map(|drive| drive.spindle().full_speed_from())
            .filter(|&start| start > now)
            .map(|start| nanoseconds_to_clock_cycle(start, clock_hz))
            .chain(self.fdd.motor_stop_cycle())
            .min();
        match next {
            Some(cycle) => self.scheduler.schedule(EventX68k::FloppyMotor, cycle),
            None => self.scheduler.cancel(EventX68k::FloppyMotor),
        }
    }

    /// Arms the events of the FDC, the motors and the arriving disks.
    pub(super) fn sync_floppy_events(&mut self) {
        self.schedule_fdc_execution();
        self.sync_floppy_motor_event();
        self.sync_floppy_arrival_event();
    }

    /// Returns the disk that is present in `drive`. A disk on its way stays out
    /// of reach of the FDC.
    fn inserted_floppy(&self, drive: usize) -> Option<&MountedFloppy> {
        if !self.fdd.inserted(drive) {
            return None;
        }
        self.mounted_floppies.get(drive)?.as_ref()
    }

    /// Returns the writable disk that is present in `drive`.
    pub(super) fn inserted_floppy_mut(&mut self, drive: usize) -> Option<&mut MountedFloppy> {
        if !self.fdd.inserted(drive) {
            return None;
        }
        self.mounted_floppies.get_mut(drive)?.as_mut()
    }

    /// Latches an IOC FDD interrupt for a media insert or eject.
    fn sync_fdd_interrupt(&mut self) {
        if self.fdd.take_status_changed() {
            self.interrupts.ioc.signal(IocSource::Fdd);
        }
    }

    /// Ejects every drive requested by a drive option control write.
    fn process_fdd_ejects(&mut self, mask: u8) {
        self.change_floppy_drives(|bus| {
            for drive in 0..bus.mounted_floppies.len() {
                if mask & (1 << drive) == 0 {
                    continue;
                }
                if let Some(mounted) = bus.mounted_floppies[drive].take() {
                    let earlier = bus.guest_eject_result.clone();
                    bus.guest_eject_result =
                        common::FlushError::combine([earlier, mounted.close()]);
                }
                bus.fdd.eject(drive);
                bus.floppy_drives[drive].change_medium();
            }
        });
        self.sync_floppy_arrival_event();
        self.sync_fdd_interrupt();
    }

    /// Mounts a floppy image into `drive`, remembering its backing path.
    pub fn insert_floppy(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<std::path::PathBuf>,
    ) -> Result<(), String> {
        self.insert_floppy_backed(drive, image, path.into())
    }

    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first, like the removal of
    /// a physical disk. A disk inserted while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted
    /// at power-on arrives at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) -> Result<(), String> {
        self.check_floppy_drive(drive)?;
        self.insert_mounted_floppy(drive, device::floppy::mounted_from_backing(image, backing));
        Ok(())
    }

    /// Returns an error for a floppy drive the machine lacks.
    pub fn check_floppy_drive(&self, drive: usize) -> Result<(), String> {
        if drive >= INSTALLED_DRIVES {
            return Err(format!("X68000 drive {drive} is not installed"));
        }
        Ok(())
    }

    /// Mounts a mounted floppy into `drive`. A disk that replaces another one
    /// empties the drive first. A disk inserted while the machine runs
    /// arrives after `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A
    /// disk mounted at power-on arrives at once. The drive passed
    /// [`Self::check_floppy_drive`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = device::floppy_drive::insert_delay_cycles(
            self.cpu_clock_hz,
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.change_floppy_drives(|bus| {
            if let Some(previous) = bus.mounted_floppies[drive].replace(mounted) {
                previous.eject();
            }
            bus.fdd.insert(drive, bus.current_cycle, delay_cycles);
            bus.floppy_drives[drive].change_medium();
        });
        self.sync_floppy_arrival_event();
        self.sync_fdd_interrupt();
    }

    /// Inserts the floppy disks that are on their way into their drives.
    pub(super) fn on_floppy_arrival(&mut self) {
        self.change_floppy_drives(|bus| bus.fdd.complete_arrivals(bus.current_cycle));
        self.sync_floppy_arrival_event();
        self.sync_fdd_interrupt();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdd.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventX68k::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventX68k::FloppyArrival),
        }
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.mounted_floppies
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects and flushes the floppy in `drive`.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of `drive` without a flush. The drive becomes
    /// empty and a disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        self.mounted_floppies.get(drive)?.as_ref()?;
        let mounted = self.change_floppy_drives(|bus| {
            bus.fdd.eject(drive);
            bus.floppy_drives[drive].change_medium();
            bus.mounted_floppies[drive].take()
        })?;
        self.sync_floppy_arrival_event();
        self.sync_fdd_interrupt();
        Some(mounted)
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.mounted_floppies
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image)
    }

    /// Flushes every mounted floppy to its backing file.
    pub fn flush_floppies(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine(
            self.mounted_floppies
                .iter_mut()
                .flatten()
                .map(|drive| drive.flush())
                .chain(std::iter::once(self.guest_eject_result.clone())),
        )
    }
}

#[cfg(test)]
mod tests {
    use common::Bus;

    use super::{FLOPPY_REVOLUTIONS_PER_MINUTE, MOTOR_RUN_ON_SECONDS};
    use crate::{
        X68kModel,
        bus::{
            X68kBus,
            floppy_test_support::{
                DMA_BUFFER, FDC_DATA, FDC_STATUS, FDD_CONTROL, FDD_SELECT, FDD_SIGNAL, IOC_STATUS,
                MOTOR_ON, SECTOR_BYTES, SECTOR_SIZE_CODE, disk, fast_bus, fdc_signal,
                finish_command, make_ready, milliseconds, program_fdc_dmac, read_register,
                ready_bus, run_command, run_milliseconds, run_to, run_until, sense_drive,
                take_drive_statuses, write_fdc_command, write_register,
            },
            test_support::bus,
        },
        scheduler::EventX68k,
    };

    /// READ DATA of the sectors 1 and 2 on cylinder 0, head 0, drive 0.
    const READ_TWO_SECTORS: [u8; 9] = [0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF];

    /// Machine cycle of a disk swap with the drives at full speed.
    const SWAP_CYCLE: u64 = 6_000_000;

    /// READY bit of ST3.
    const READY: u8 = 0x20;

    /// The CT2 output forces the ready signal of the controller.
    fn force_ready(bus: &mut X68kBus, forced: bool) {
        write_register(bus, 0xE90001, 0x1B);
        write_register(bus, 0xE90003, if forced { 0x40 } else { 0x00 });
    }

    #[test]
    fn opm_ct_output_forces_the_drive_ready_line() {
        let mut bus = bus(X68kModel::X68000);
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
        force_ready(&mut bus, true);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
        write_register(&mut bus, 0xE94001, 0x36);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0, "a reset of the FDC");
        force_ready(&mut bus, false);
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
    }

    /// The IPL finds the connected drives with RECALIBRATE under the forced
    /// ready signal (X68000 Technical Guide).
    #[test]
    fn forced_ready_recalibrate_finds_only_the_two_internal_drives() {
        let mut bus = bus(X68kModel::X68000);
        write_fdc_command(&mut bus, &[0x03, 0xD1, 0x02]);
        force_ready(&mut bus, true);
        let mut statuses = Vec::new();
        for drive in 0..4 {
            write_fdc_command(&mut bus, &[0x07, drive]);
            run_until(&mut bus, fdc_signal);
            statuses.extend(take_drive_statuses(&mut bus));
        }
        assert_eq!(statuses, [0x20, 0x21, 0x72, 0x73]);
    }

    #[test]
    fn drive_control_and_select_clear_the_fdd_interrupt() {
        let mut bus = bus(X68kModel::X68000);
        bus.signal_ioc_interrupt(crate::IocSource::Fdd);
        assert_ne!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);
        write_register(&mut bus, 0xE94005, 0x00);
        assert_eq!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);

        bus.signal_ioc_interrupt(crate::IocSource::Fdd);
        write_register(&mut bus, 0xE94007, 0x80);
        assert_eq!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);
    }

    #[test]
    fn insert_and_eject_latch_the_fdd_interrupt_with_subvector_one() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, IOC_STATUS, 0x0F);
        write_register(&mut bus, 0xE9C003, 0x40);

        bus.insert_floppy(0, disk(1), None).unwrap();
        assert_ne!(
            read_register(&mut bus, IOC_STATUS) & 0x40,
            0,
            "insert latches FDD"
        );
        assert_eq!(bus.m68000_interrupt_level(), 1);
        assert_eq!(bus.m68000_acknowledge_interrupt(1), 0x41, "FDD subvector 1");
        assert_eq!(bus.m68000_interrupt_level(), 0);

        bus.eject_floppy(0);
        assert_ne!(
            read_register(&mut bus, IOC_STATUS) & 0x40,
            0,
            "eject latches FDD"
        );
        assert_eq!(bus.m68000_acknowledge_interrupt(1), 0x41);
    }

    /// Returns the cycles from a runtime insert until the disk arrives.
    fn insert_delay(bus: &X68kBus) -> u64 {
        device::floppy_drive::insert_delay_cycles(bus.cpu_clock_hz, FLOPPY_REVOLUTIONS_PER_MINUTE)
    }

    /// Mounts a disk at power-on in drive 0, starts the motor, swaps the disk
    /// at `swap_cycle` and returns the arrival cycle of the new disk.
    fn swap_disk_at(bus: &mut X68kBus, swap_cycle: u64) -> u64 {
        bus.insert_floppy(0, disk(1), None).unwrap();
        write_register(bus, FDD_SELECT, MOTOR_ON);
        write_register(bus, 0xE94005, 0x01);
        run_to(bus, swap_cycle);
        bus.insert_floppy(0, disk(2), None).unwrap();
        swap_cycle + insert_delay(bus)
    }

    #[test]
    fn swap_reports_the_empty_drive_until_the_new_disk_arrives() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, IOC_STATUS, 0x0F);
        let arrival = swap_disk_at(&mut bus, SWAP_CYCLE);

        assert_ne!(
            read_register(&mut bus, IOC_STATUS) & 0x40,
            0,
            "the old disk leaves the drive"
        );
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_eq!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_none());
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);

        run_to(&mut bus, arrival - 1);
        assert_eq!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);
        assert_eq!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);

        run_to(&mut bus, arrival);
        assert_ne!(
            read_register(&mut bus, IOC_STATUS) & 0x40,
            0,
            "the new disk arrives"
        );
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_ne!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
    }

    #[test]
    fn reset_keeps_a_disk_on_its_way() {
        let mut bus = bus(X68kModel::X68000);
        let arrival = swap_disk_at(&mut bus, SWAP_CYCLE);
        bus.m68000_reset_line(true);
        assert!(bus.inserted_floppy(0).is_none(), "the disk is on its way");
        assert_eq!(
            bus.scheduler.event_cycle(EventX68k::FloppyArrival),
            Some(arrival)
        );

        run_to(&mut bus, arrival);
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_ne!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let mut bus = bus(X68kModel::X68000);
        write_register(&mut bus, IOC_STATUS, 0x0F);
        let arrival = swap_disk_at(&mut bus, SWAP_CYCLE);
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_eq!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);

        run_to(&mut bus, arrival / 2);
        bus.eject_floppy(0);
        assert_eq!(
            read_register(&mut bus, IOC_STATUS) & 0x40,
            0,
            "a disk on its way leaves unseen"
        );
        assert_eq!(bus.scheduler.event_cycle(EventX68k::FloppyArrival), None);

        run_to(&mut bus, arrival);
        assert_eq!(read_register(&mut bus, IOC_STATUS) & 0x40, 0);
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_eq!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_none());
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let mut bus = bus(X68kModel::X68000);
        let arrival = swap_disk_at(&mut bus, SWAP_CYCLE);
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventX68k::FloppyArrival as usize] = None;

        run_to(&mut bus, arrival);
        assert!(bus.inserted_floppy(0).is_some());
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(bus.inserted_floppy(0).is_none(), "the disk is on its way");
        assert_eq!(
            bus.scheduler.event_cycle(EventX68k::FloppyArrival),
            Some(arrival)
        );

        run_to(&mut bus, arrival);
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_ne!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        assert!(bus.inserted_floppy(0).is_some());
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
    }

    #[test]
    fn drive_status_reports_inserted_media_for_the_control_target() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(1, disk(1), None).unwrap();
        write_register(&mut bus, FDD_CONTROL, 0x02);
        assert_ne!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
        write_register(&mut bus, FDD_CONTROL, 0x01);
        assert_eq!(read_register(&mut bus, FDD_CONTROL) & 0x80, 0);
    }

    #[test]
    fn a_failed_write_at_a_guest_eject_reaches_every_later_flush() {
        let mut bus = bus(X68kModel::X68000);
        let path = std::env::temp_dir().join("neetan-missing-folder/disk.d88");
        bus.insert_floppy(0, disk(1), Some(path)).unwrap();
        assert_eq!(bus.flush_floppies(), Ok(()));
        let mounted = bus.mounted_floppies[0].as_mut().unwrap();
        assert!(mounted.write_sector_data(0, 0, 0, 1, 3, &[0x42; SECTOR_BYTES], false));

        bus.process_fdd_ejects(1);
        assert!(bus.mounted_floppies[0].is_none());
        for _ in 0..2 {
            let error = bus.flush_floppies().expect_err("the file is missing");
            assert_eq!(error.messages.len(), 1);
            assert!(error.pending.is_empty());
        }
    }

    /// The drive with a disk turns ready at the full speed of the spindle. The
    /// ready polling reports the change.
    #[test]
    fn motor_start_makes_the_drive_ready_at_full_speed() {
        for mut bus in [bus(X68kModel::X68000), fast_bus()] {
            bus.insert_floppy(0, disk(1), None).unwrap();
            run_milliseconds(&mut bus, 1);
            assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
            let start = bus.current_cycle;
            write_register(&mut bus, FDD_SELECT, MOTOR_ON | 0x01);
            let full_speed = start + milliseconds(&bus, 500);
            run_to(&mut bus, full_speed - 100);
            assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
            assert!(!fdc_signal(&mut bus));
            run_to(&mut bus, full_speed + 100);
            assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
            assert_eq!(sense_drive(&mut bus, 1) & READY, 0, "the empty drive");
            assert!(fdc_signal(&mut bus));
            assert_eq!(take_drive_statuses(&mut bus), [0xC0]);
            assert!(
                bus.floppy_drives[1].spindle().motor_on(),
                "the drives share the motor line"
            );
        }
    }

    /// The motors run on after the motor bit clears. A new motor start in this
    /// time keeps the drive ready.
    #[test]
    fn motor_stop_keeps_the_drive_ready_for_the_run_on() {
        let mut bus = ready_bus(disk(1));
        write_register(&mut bus, FDD_SELECT, 0x00);
        run_milliseconds(&mut bus, 2_000);
        write_register(&mut bus, FDD_SELECT, MOTOR_ON);
        run_milliseconds(&mut bus, 4_000);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
        assert!(!fdc_signal(&mut bus));

        let stop = bus.current_cycle + MOTOR_RUN_ON_SECONDS * bus.cpu_clock_hz;
        write_register(&mut bus, FDD_SELECT, 0x00);
        run_to(&mut bus, stop - 1);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
        run_to(&mut bus, stop + 100);
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
        assert_eq!(take_drive_statuses(&mut bus), [0xC8]);
        assert!(!bus.floppy_drives[0].spindle().motor_on());

        let result = run_command(&mut bus, &[0x4A, 0x00]);
        assert_eq!(result[0], 0x48, "the drive is not ready");
    }

    /// A disk inserted with running motors turns the drive ready at its
    /// arrival.
    #[test]
    fn disk_swap_reports_both_ready_changes() {
        let mut bus = bus(X68kModel::X68000);
        let arrival = swap_disk_at(&mut bus, SWAP_CYCLE);
        assert!(fdc_signal(&mut bus));
        assert_eq!(take_drive_statuses(&mut bus), [0xC0, 0xC8]);
        run_to(&mut bus, arrival);
        assert_eq!(take_drive_statuses(&mut bus), [0xC0]);
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES);
        let result = run_command(
            &mut bus,
            &[0x46, 0, 0, 0, 2, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
        );
        assert_eq!(result[..3], [0, 0, 0], "sector 2 of the new disk");
        assert_eq!(bus.ram_byte(DMA_BUFFER), Some(2));
    }

    /// The eject by the guest, the eject by the host and a disk swap end a read
    /// with Not Ready.
    #[test]
    fn lost_disk_ends_a_command_with_not_ready() {
        let changes: [fn(&mut X68kBus); 3] = [
            |bus| write_register(bus, FDD_CONTROL, 0x21),
            |bus| bus.eject_floppy(0),
            |bus| bus.insert_floppy(0, disk(1), None).unwrap(),
        ];
        for change in changes {
            let mut bus = ready_bus(disk(2));
            program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
            write_fdc_command(&mut bus, &READ_TWO_SECTORS);
            run_until(&mut bus, |bus| bus.fdc.state.exec_index == 100);
            change(&mut bus);
            let result = finish_command(&mut bus);
            assert_eq!(result[0], 0x48);
            assert_eq!(take_drive_statuses(&mut bus), [0xC8]);
            assert_ne!(read_register(&mut bus, IOC_STATUS) & FDD_SIGNAL, 0);
        }
    }

    /// An eject of the other drive leaves the command alone.
    #[test]
    fn eject_of_the_other_drive_keeps_the_command() {
        let mut bus = ready_bus(disk(2));
        bus.insert_floppy(1, disk(2), None).unwrap();
        run_milliseconds(&mut bus, 600);
        take_drive_statuses(&mut bus);
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
        write_fdc_command(&mut bus, &READ_TWO_SECTORS);
        run_until(&mut bus, |bus| bus.fdc.state.exec_index == 100);
        write_register(&mut bus, FDD_CONTROL, 0x22);
        assert_eq!(finish_command(&mut bus)[..3], [0, 0, 0]);
        assert_eq!(take_drive_statuses(&mut bus), [0xC9]);
    }

    /// A command goes on after the motor bit clears. The end of the run on ends
    /// a search with Not Ready.
    #[test]
    fn motor_stop_during_a_command() {
        let mut bus = ready_bus(disk(2));
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
        write_fdc_command(&mut bus, &READ_TWO_SECTORS);
        run_until(&mut bus, |bus| bus.fdc.state.exec_index == 100);
        write_register(&mut bus, FDD_SELECT, 0x00);
        assert_eq!(finish_command(&mut bus)[..3], [0, 0, 0]);

        let stop = bus.fdd.motor_stop_cycle().unwrap();
        let start = stop - milliseconds(&bus, 5);
        run_to(&mut bus, start);
        write_fdc_command(
            &mut bus,
            &[0x46, 0, 0, 0, 9, SECTOR_SIZE_CODE, 9, 0x1B, 0xFF],
        );
        assert_eq!(finish_command(&mut bus)[0], 0x48);
        assert!(bus.current_cycle - stop < milliseconds(&bus, 1));
    }

    /// ST3 names the write protection and track 0 of the drive.
    #[test]
    fn sense_drive_status_reports_the_drive_signals() {
        let mut image = disk(1);
        image.write_protected = true;
        let mut bus = bus(X68kModel::X68000);
        make_ready(&mut bus, image);
        assert_eq!(sense_drive(&mut bus, 0), 0x70);
        assert_eq!(sense_drive(&mut bus, 1), 0x11);
        assert_eq!(sense_drive(&mut bus, 2), 0x02);
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x05]);
        run_until(&mut bus, fdc_signal);
        take_drive_statuses(&mut bus);
        assert_eq!(sense_drive(&mut bus, 0), 0x60);
    }

    /// The CPU cycle of a capture lies before the full speed of the spindle, and
    /// the pending wait cycles reach past it.
    #[test]
    fn state_restore_with_wait_cycles_keeps_the_ready_change() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, disk(1), None).unwrap();
        run_milliseconds(&mut bus, 1);
        write_register(&mut bus, FDD_SELECT, MOTOR_ON);
        let full_speed = bus.scheduler.event_cycle(EventX68k::FloppyMotor).unwrap();
        run_to(&mut bus, full_speed - 10);
        bus.add_test_wait_cycles(20);
        let state = bus.capture_runtime_state().unwrap();

        for _ in 0..2 {
            assert_eq!(
                bus.scheduler.event_cycle(EventX68k::FloppyMotor),
                Some(full_speed)
            );
            assert!(!fdc_signal(&mut bus));
            run_to(&mut bus, full_speed);
            assert!(fdc_signal(&mut bus));
            assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
            bus.restore_runtime_state(state.clone()).unwrap();
        }
    }

    /// The controller reports a lost ready signal at the end of a standby.
    #[test]
    fn ready_change_waits_for_the_end_of_a_standby() {
        let changes: [fn(&mut X68kBus); 2] = [
            |bus| write_register(bus, FDD_SELECT, 0x00),
            |bus| write_register(bus, FDD_CONTROL, 0x21),
        ];
        for change in changes {
            let mut bus = ready_bus(disk(1));
            write_register(&mut bus, FDC_STATUS, 0x35);
            change(&mut bus);
            run_milliseconds(&mut bus, MOTOR_RUN_ON_SECONDS * 1_000 + 100);
            assert!(!fdc_signal(&mut bus));
            write_register(&mut bus, FDC_STATUS, 0x34);
            assert!(fdc_signal(&mut bus));
            assert_eq!(take_drive_statuses(&mut bus), [0xC8]);
            assert!(!fdc_signal(&mut bus));
        }
    }

    /// A state of the spin-up and of the run on keeps the times of the ready
    /// signal.
    #[test]
    fn state_restore_keeps_the_motor_times() {
        let mut bus = bus(X68kModel::X68000);
        bus.insert_floppy(0, disk(1), None).unwrap();
        write_register(&mut bus, FDD_SELECT, MOTOR_ON);
        run_milliseconds(&mut bus, 200);
        let state = bus.capture_runtime_state().unwrap();
        run_milliseconds(&mut bus, 1_000);
        bus.restore_runtime_state(state).unwrap();
        run_milliseconds(&mut bus, 290);
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
        run_milliseconds(&mut bus, 20);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);

        write_register(&mut bus, FDD_SELECT, 0x00);
        let state = bus.capture_runtime_state().unwrap();
        run_milliseconds(&mut bus, 4_000);
        bus.restore_runtime_state(state).unwrap();
        run_milliseconds(&mut bus, 2_900);
        assert_ne!(sense_drive(&mut bus, 0) & READY, 0);
        run_milliseconds(&mut bus, 200);
        assert_eq!(sense_drive(&mut bus, 0) & READY, 0);
        write_register(&mut bus, FDC_DATA, 0x08);
        assert_eq!(read_register(&mut bus, FDC_DATA), 0xC0);
    }
}
