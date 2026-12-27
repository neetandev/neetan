//! Drives of the built-in floppy interface: motors, signals and disks.
//!
//! The interface has the unit selects 0 and 1. The PC-6601 has 3.5-inch drives
//! for 1D disks with 40 cylinders. The PC-6601SR has 3.5-inch drives for 1DD
//! disks with 80 cylinders, which also read 1D disks. All disks turn at 300 rpm.
//! Port 0xD6 has a motor bit for each drive.
//!
//! The ROMs prove two facts about an empty drive. RECALIBRATE succeeds on it, and
//! a read ends by itself, since the ROMs wait for its end without a time limit.
//! They do not show the result of that read.
//!
//! The wiring of the ready signal is an assumption that fits both facts. A drive
//! is ready with a disk and with its spindle at full speed. RDY carries this
//! signal for the data commands and is active for SEEK and RECALIBRATE. A data
//! command on an empty drive or with a stopped motor ends with Not Ready. The
//! interface reports no ready change.
//!
//! A disk inserted while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive.

use std::path::PathBuf;

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive::{self, DriveModel, F353, FloppyDrive, JU312},
    floppy_presence::PresenceEdges,
    upd765a_fdc::sequencer::DRIVE_COUNT,
};

use super::Pc6000Bus;
use crate::{config::Pc6000Model, scheduler::Event60};

/// Unit selects with a drive.
const INSTALLED_DRIVES: usize = 2;

/// Motor latch bit of drive 0. Drive 1 has the next bit. A clear bit powers the
/// motor.
const MOTOR_LATCH_OFF: u8 = 0x01;

/// Motor latch with every motor off.
pub(super) const MOTOR_LATCH_ALL_OFF: u8 = 0xFF;

/// Spindle speed of the drives in revolutions per minute.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Returns the model of the drives of a machine. The machines without a built-in
/// drive leave the interface without a disk.
pub(super) const fn floppy_drive_model(model: Pc6000Model) -> DriveModel {
    match model {
        Pc6000Model::Pc6001
        | Pc6000Model::Pc6001Mk2
        | Pc6000Model::Pc6601
        | Pc6000Model::Pc6001Mk2Sr => JU312,
        Pc6000Model::Pc6601Sr => F353,
    }
}

/// Creates the drives of the four units with the motors off and the heads on
/// cylinder 0.
pub(super) fn stopped_floppy_drives(model: Pc6000Model) -> [FloppyDrive; DRIVE_COUNT] {
    std::array::from_fn(|_| FloppyDrive::stopped(floppy_drive_model(model)))
}

impl<T: TraceSink> Pc6000Bus<T> {
    /// Writes the motor latch (port 0xD6).
    pub(super) fn write_floppy_motor_latch(&mut self, value: u8) {
        self.change_floppy_drives(|bus| bus.floppy_motor_latch = value);
    }

    /// Applies `change` to the motors or the disks. The steps that are due run
    /// before it. The drives, their signals and the sequencer then follow the
    /// change. Returns the result of `change`.
    fn change_floppy_drives<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        self.handle_fdc_execution();
        let result = change(self);
        self.update_floppy_motors();
        self.update_drive_signals();
        self.follow_floppy_spindles();
        result
    }

    /// Powers the motors of the drives on or off.
    fn update_floppy_motors(&mut self) {
        let now = self.fdc_now();
        for (drive, floppy_drive) in self.floppy_drives[..INSTALLED_DRIVES]
            .iter_mut()
            .enumerate()
        {
            if self.floppy_motor_latch & (MOTOR_LATCH_OFF << drive) == 0 {
                floppy_drive.start_motor(now);
            } else {
                floppy_drive.stop_motor(now);
            }
        }
    }

    /// Returns whether a drive sends its ready signal at `now`.
    fn drive_ready_signal(&self, drive: usize, now: u64) -> bool {
        self.floppy.has_drive(drive)
            && self.floppy_drives[drive]
                .spindle()
                .full_speed_from()
                .is_some_and(|start| start <= now)
    }

    /// Passes the ready, write protect and track 0 signals of the drives to the
    /// controller.
    pub(super) fn update_drive_signals(&mut self) {
        let now = self.fdc_now();
        let mut ready_mask = 0;
        let mut write_protected_mask = 0;
        for drive in 0..INSTALLED_DRIVES {
            ready_mask |= u8::from(self.drive_ready_signal(drive, now)) << drive;
            write_protected_mask |= u8::from(self.floppy.is_write_protected(drive)) << drive;
            let at_track_zero = self.floppy_drives[drive].at_track_zero(now);
            self.fdc.set_track_zero_line(drive, at_track_zero);
        }
        self.fdc.set_drive_ready_mask(ready_mask);
        self.fdc
            .set_drive_write_protected_mask(write_protected_mask);
    }

    /// Mounts a floppy image into a drive.
    pub fn insert_floppy(&mut self, drive: usize, image: FloppyImage, path: Option<PathBuf>) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image with the requested backing. A disk that replaces
    /// another one empties the drive first. A disk inserted while the machine
    /// runs arrives after `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions.
    /// A disk mounted at power-on is present at once.
    pub fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into a drive, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.main_clock_hz),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        self.change_floppy_drives(|bus| {
            let edges = bus
                .floppy
                .insert_mounted(drive, mounted, bus.current_cycle, delay_cycles);
            bus.change_floppy_media(edges);
        });
        self.sync_floppy_arrival_event();
    }

    /// Returns the floppy image mounted in a drive, present or on its way.
    pub fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.floppy.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.floppy.drive_image_bytes(drive)
    }

    /// Ejects the floppy from a drive, flushing if dirty. A disk on its way
    /// never arrives.
    pub fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of a drive without a flush. The drive becomes empty
    /// and a disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let mounted = self.change_floppy_drives(|bus| {
            let (mounted, edges) = bus.floppy.take_drive(drive);
            bus.change_floppy_media(edges);
            mounted
        });
        self.sync_floppy_arrival_event();
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        self.change_floppy_drives(|bus| {
            let edges = bus.floppy.complete_arrivals(bus.current_cycle);
            bus.change_floppy_media(edges);
        });
        self.sync_floppy_arrival_event();
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.floppy.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(Event60::FloppyArrival, cycle),
            None => self.scheduler.cancel(Event60::FloppyArrival),
        }
    }

    /// Tells the drives whose disk left or arrived about their new medium.
    fn change_floppy_media(&mut self, edges: PresenceEdges) {
        for (drive, floppy_drive) in self.floppy_drives.iter_mut().enumerate() {
            if edges.removed(drive) || edges.arrived(drive) {
                floppy_drive.change_medium();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use device::floppy::FloppyImage;

    use super::FLOPPY_REVOLUTIONS_PER_MINUTE;
    use crate::{
        bus::floppy_test_support::{
            ABNORMAL, BOTH_MOTORS, FDC_DATA, MODELS, MODES, MOTOR_CONTROL, MOTORS_OFF, Mode,
            NOT_READY, SECTOR_BYTES, SPIN_UP_MILLISECONDS, TestBus, data_command, finish_command,
            milliseconds, new_bus, one_track_disk, read_buffer, ready_bus, run_buffer_command,
            run_milliseconds, run_to, run_to_byte, run_until, sector, take_drive_statuses,
            write_block_count, write_fdc_command,
        },
        config::Pc6000Model,
        scheduler::Event60,
    };

    /// ST3 bit of a ready drive.
    const ST3_READY: u8 = 0x20;

    /// Builds a disk with one sector that holds `fill`.
    fn filled_disk(fill: u8) -> FloppyImage {
        one_track_disk(vec![sector(0, 1, 1, fill)])
    }

    /// Returns whether SENSE DRIVE STATUS reports a ready drive.
    fn drive_ready(bus: &mut TestBus, drive: u8) -> bool {
        write_fdc_command(bus, &[0x04, drive]);
        bus.fdc_read(FDC_DATA) & ST3_READY != 0
    }

    /// Returns whether the floppy arrival event is armed.
    fn arrival_scheduled(bus: &TestBus) -> bool {
        bus.scheduler
            .capture_state()
            .is_scheduled(Event60::FloppyArrival as usize)
    }

    /// Swaps the disk in the ready drive 0 and returns the arrival cycle of the
    /// new disk.
    fn swap_disk(model: Pc6000Model) -> (TestBus, u64) {
        let mut bus = ready_bus(model, Mode::Buffer, filled_disk(0x55));
        assert!(drive_ready(&mut bus, 0));
        bus.insert_floppy(0, filled_disk(0xAA), None);
        let arrival = bus.current_cycle
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.main_clock_hz),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Asserts that drive 0 is empty for the guest.
    fn assert_drive_empty(bus: &mut TestBus) {
        assert!(!drive_ready(bus, 0));
        assert!(!bus.floppy.has_drive(0));
    }

    /// Advances to the arrival cycle and reads the new disk.
    fn assert_new_disk_arrives(bus: &mut TestBus, arrival: u64) {
        run_to(bus, arrival - 1);
        assert_drive_empty(bus);
        run_to(bus, arrival);
        assert!(drive_ready(bus, 0));
        assert!(!arrival_scheduled(bus));
        assert!(!bus.fdc_interrupt_line(), "no ready change is reported");
        let result = run_buffer_command(bus, &data_command(0x46, 1, 1, 0xFF), 1);
        assert_eq!(result[..3], [0, 0, 0]);
        assert_eq!(read_buffer(bus, SECTOR_BYTES), [0xAA; SECTOR_BYTES]);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        for model in MODELS {
            let (mut bus, arrival) = swap_disk(model);
            assert_drive_empty(&mut bus);
            assert_eq!(
                bus.floppy.mounted_image(0).map(|image| image.to_bytes()),
                Some(filled_disk(0xAA).to_bytes()),
                "the host view sees the disk on its way"
            );
            assert_new_disk_arrives(&mut bus, arrival);
        }
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk(Pc6000Model::Pc6601);
        bus.eject_floppy(0);
        assert!(!arrival_scheduled(&bus));
        run_to(&mut bus, arrival + 1000);
        assert_drive_empty(&mut bus);
        assert!(bus.floppy.mounted_image(0).is_none());
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk(Pc6000Model::Pc6601Sr);
        let mut state = bus.capture_runtime_state().unwrap();
        state.scheduler.fire_cycles[Event60::FloppyArrival as usize] = None;
        run_to(&mut bus, arrival + 1000);
        assert!(bus.floppy.has_drive(0));

        bus.restore_runtime_state(state).unwrap();
        assert!(arrival_scheduled(&bus));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn power_on_insert_is_present_at_once() {
        let mut bus = new_bus(Pc6000Model::Pc6601, Mode::Pio);
        bus.insert_floppy(0, filled_disk(0xAA), None);
        assert!(!arrival_scheduled(&bus));
        assert!(bus.floppy.has_drive(0));
    }

    /// Each motor bit starts one drive. The drive is ready with its spindle at
    /// full speed, and no ready change interrupts the CPU.
    #[test]
    fn motor_bit_makes_its_drive_ready() {
        for model in MODELS {
            for (drive, value) in [(0, 0xFE), (1, 0xFD)] {
                let mut bus = new_bus(model, Mode::Buffer);
                bus.insert_floppy(0, filled_disk(1), None);
                bus.insert_floppy(1, filled_disk(2), None);
                bus.fdc_write(MOTOR_CONTROL, value);
                run_milliseconds(&mut bus, SPIN_UP_MILLISECONDS - 1);
                assert!(!drive_ready(&mut bus, drive));
                run_milliseconds(&mut bus, 2);
                assert!(drive_ready(&mut bus, drive));
                assert!(!drive_ready(&mut bus, 1 - drive));
                bus.fdc_write(MOTOR_CONTROL, MOTORS_OFF);
                assert!(!drive_ready(&mut bus, drive));
                assert!(!bus.fdc_interrupt_line());
            }
        }
    }

    /// The ROM detects a drive with RECALIBRATE, also without a disk. The units
    /// 2 and 3 have no drive.
    #[test]
    fn recalibrate_finds_the_two_drives() {
        for model in MODELS {
            let mut bus = new_bus(model, Mode::Buffer);
            for (unit, expected) in [(0, 0x20), (1, 0x21), (2, 0x72), (3, 0x73)] {
                write_fdc_command(&mut bus, &[0x07, unit]);
                run_until(&mut bus, |bus| bus.fdc_interrupt_line());
                assert_eq!(take_drive_statuses(&mut bus), [expected], "{model:?}");
            }
        }
    }

    /// Every data command on an empty drive and on a stopped drive ends with Not
    /// Ready within a millisecond.
    #[test]
    fn data_command_without_a_ready_drive_ends_with_not_ready() {
        for model in MODELS {
            for mode in MODES {
                for has_disk in [false, true] {
                    let mut bus = new_bus(model, mode);
                    if has_disk {
                        bus.insert_floppy(0, filled_disk(1), None);
                    } else {
                        bus.fdc_write(MOTOR_CONTROL, BOTH_MOTORS);
                        run_milliseconds(&mut bus, SPIN_UP_MILLISECONDS + 1);
                    }
                    for command in [0x46, 0x4C, 0x42, 0x45, 0x49, 0x51] {
                        let start = bus.current_cycle;
                        write_fdc_command(&mut bus, &data_command(command, 1, 1, 1));
                        let result = finish_command(&mut bus);
                        assert_eq!(result[..3], [NOT_READY, 0, 0], "{command:02X}");
                        assert!(bus.current_cycle - start < milliseconds(&bus, 1));
                    }
                    for bytes in [&[0x4A, 0][..], &[0x4D, 0, 1, 1, 0x33, 0xE5]] {
                        write_fdc_command(&mut bus, bytes);
                        assert_eq!(finish_command(&mut bus)[..3], [NOT_READY, 0, 0]);
                    }
                }
            }
        }
    }

    /// The disk leaves or the motor stops in the middle of a sector. The command
    /// ends with Not Ready. A change of the other drive has no effect.
    #[test]
    fn eject_and_motor_stop_during_a_command_end_it() {
        for model in MODELS {
            for mode in MODES {
                for (motors, eject, ended) in [
                    (0xFD, None, true),
                    (BOTH_MOTORS, Some(0), true),
                    (0xFE, None, false),
                    (BOTH_MOTORS, Some(1), false),
                ] {
                    let mut bus = ready_bus(model, mode, filled_disk(0x5A));
                    write_block_count(&mut bus, 1);
                    write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
                    match mode {
                        Mode::Pio => {
                            for _ in 0..100 {
                                assert!(run_to_byte(&mut bus));
                                bus.fdc_read(FDC_DATA);
                            }
                        }
                        Mode::Buffer => run_until(&mut bus, |bus| bus.take_drive_activity().floppy),
                    }
                    match eject {
                        Some(drive) => bus.eject_floppy(drive),
                        None => bus.fdc_write(MOTOR_CONTROL, motors),
                    }
                    while !ended && mode == Mode::Pio && run_to_byte(&mut bus) {
                        bus.fdc_read(FDC_DATA);
                    }
                    let status = finish_command(&mut bus)[0];
                    let expected = match (ended, mode) {
                        (true, Mode::Pio | Mode::Buffer) => NOT_READY,
                        (false, Mode::Pio) => ABNORMAL,
                        (false, Mode::Buffer) => 0,
                    };
                    assert_eq!(status & 0xD8, expected, "{mode:?} {motors:02X} {eject:?}");
                }
            }
        }
    }

    /// A state with a motor on its way to full speed keeps the time of the ready
    /// signal.
    #[test]
    fn state_restore_keeps_the_motor_time() {
        for model in MODELS {
            let mut bus = new_bus(model, Mode::Buffer);
            bus.insert_floppy(0, filled_disk(1), None);
            bus.fdc_write(MOTOR_CONTROL, BOTH_MOTORS);
            run_milliseconds(&mut bus, SPIN_UP_MILLISECONDS / 2);
            let state = bus.capture_runtime_state().unwrap();
            run_milliseconds(&mut bus, 1_000);
            bus.restore_runtime_state(state).unwrap();
            assert!(!drive_ready(&mut bus, 0));
            run_milliseconds(&mut bus, SPIN_UP_MILLISECONDS / 2 + 1);
            assert!(drive_ready(&mut bus, 0));
        }
    }
}
