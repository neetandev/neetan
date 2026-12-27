//! Floppy drives of the PC80S31K disk unit: motors, speeds, signals and disks.
//!
//! The unit has two 5.25-inch drives on the unit selects 0 and 1. They take 2D,
//! 2DD and 2HD disks.
//!
//! Port 0xF8 has a motor bit for each drive (PC-88VA Technical Manual, the ports
//! of the FDD subsystem). A drive needs up to 600 ms after the motor start.
//!
//! Port 0xF4 selects the spindle speed and the track density of each drive and
//! the clock of the controller. In the 48 TPI mode a step of the controller
//! takes the head over two cylinders. The controller reads a disk when its data
//! rate fits the speed of the drive and the density of the disk.
//!
//! A pull-up holds the RDY input of the controller active. The ready signal of
//! the drive arrives on the two side input. The disk ROM polls this bit of ST3
//! ahead of its data commands. A drive is ready with a disk and with the motor at
//! its speed. A data command on an empty drive waits for a disk.

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive::{
        self, DriveModel, FD55GFR_DUAL_SPEED, FloppyDrive, MediaDensity,
        disk_access::{AccessMode, recorded_density},
    },
    floppy_presence::PresenceEdges,
    upd765a_fdc::sequencer::{ControllerDataRate, DRIVE_COUNT, StepWidth},
};

use super::Pc8801Bus;
use crate::scheduler::Event88;

/// Drive units with a drive.
const INSTALLED_DRIVES: usize = 2;

/// Model of the drives of the disk unit.
pub(super) const FLOPPY_DRIVE_MODEL: DriveModel = FD55GFR_DUAL_SPEED;

/// Port 0xF4 bits 0 and 1: 360 rpm of drive 0 and drive 1 for 2HD disks. A clear
/// bit selects 300 rpm.
const DRIVE_CONTROL_HIGH_SPEED: u8 = 0x01;

/// Port 0xF4 bits 2 and 3: 96 TPI of drive 0 and drive 1. A clear bit selects 48
/// TPI.
const DRIVE_CONTROL_96_TPI: u8 = 0x04;

/// Port 0xF4 bit 5: controller clock for 500 kbit/s. A clear bit selects the
/// clock for 250 kbit/s.
const DRIVE_CONTROL_HIGH_RATE: u8 = 0x20;

/// Port 0xF8 bits 0 and 1: motor of drive 0 and drive 1.
const MOTOR_CONTROL_ON: u8 = 0x01;

/// Spindle speed of a drive for 2D and 2DD disks in revolutions per minute.
const FLOPPY_2D_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Spindle speed of a drive for 2HD disks in revolutions per minute.
const FLOPPY_2HD_REVOLUTIONS_PER_MINUTE: u64 = 360;

/// Creates the drives of the four units with the motors off and the heads on
/// cylinder 0.
pub(super) fn stopped_floppy_drives() -> [FloppyDrive; DRIVE_COUNT] {
    std::array::from_fn(|_| FloppyDrive::stopped(FLOPPY_DRIVE_MODEL))
}

impl<T: TraceSink> Pc8801Bus<T> {
    /// Writes the drive control port (0xF4). A changed speed begins a new signal
    /// hold of a drive with a running motor.
    pub(super) fn write_drive_control(&mut self, value: u8) {
        self.change_floppy_drives(|bus| bus.drive_mode = value);
    }

    /// Writes the motor control port (0xF8).
    pub(super) fn write_motor_control(&mut self, value: u8) {
        self.change_floppy_drives(|bus| bus.motor_on = value);
    }

    /// Returns the density whose speed port 0xF4 selects for a drive.
    fn drive_speed_density(&self, drive: usize) -> MediaDensity {
        if self.drive_mode & (DRIVE_CONTROL_HIGH_SPEED << (drive % INSTALLED_DRIVES)) != 0 {
            MediaDensity::High
        } else {
            MediaDensity::Double
        }
    }

    /// Returns the cylinders that a drive passes for one step of the controller.
    pub(super) fn drive_step_width(&self, drive: usize) -> StepWidth {
        if self.drive_mode & (DRIVE_CONTROL_96_TPI << (drive % INSTALLED_DRIVES)) != 0 {
            StepWidth::OneCylinder
        } else {
            StepWidth::TwoCylinders
        }
    }

    /// Returns the data rate of the controller on a drive. A drive at the speed
    /// of the other density reads no disk at this rate.
    pub(super) fn fdc_data_rate(&self, drive: usize) -> ControllerDataRate {
        let (rate_density, bits_per_second) = if self.drive_mode & DRIVE_CONTROL_HIGH_RATE != 0 {
            (
                MediaDensity::High,
                FLOPPY_DRIVE_MODEL.high_density_bits_per_second,
            )
        } else {
            (
                MediaDensity::Double,
                FLOPPY_DRIVE_MODEL.double_density_bits_per_second,
            )
        };
        if rate_density == self.drive_speed_density(drive) {
            ControllerDataRate::Density(rate_density)
        } else {
            ControllerDataRate::Unmatched(bits_per_second)
        }
    }

    /// Applies `change` to the motors, the speeds or the disks. The steps that
    /// are due run before it. The drives and the sequencer then follow the
    /// change. Returns the result of `change`.
    fn change_floppy_drives<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        self.handle_fdc_execution();
        let result = change(self);
        self.update_floppy_spindles();
        self.update_write_protect_signals();
        self.follow_floppy_spindles();
        result
    }

    /// Selects the speed of the drives and powers their motors on or off.
    fn update_floppy_spindles(&mut self) {
        let now = self.fdc_now();
        for drive in 0..INSTALLED_DRIVES {
            let density = self.drive_speed_density(drive);
            let disk = self.floppy.drive(drive).map(recorded_density);
            let floppy_drive = &mut self.floppy_drives[drive];
            floppy_drive.select_speed(density, AccessMode::Standard, disk, now);
            if self.motor_on & (MOTOR_CONTROL_ON << drive) != 0 {
                floppy_drive.start_motor(now);
            } else {
                floppy_drive.stop_motor(now);
            }
        }
    }

    /// Passes the write protect signals of the drives to the controller.
    fn update_write_protect_signals(&mut self) {
        let mask = (0..INSTALLED_DRIVES)
            .filter(|&drive| self.floppy.is_write_protected(drive))
            .fold(0u8, |mask, drive| mask | 1 << drive);
        self.fdc.set_drive_write_protected_mask(mask);
    }

    /// Passes the track 0 signals and the ready signals of the drives to the
    /// controller. The ready signal arrives on the two side input.
    pub(super) fn update_drive_signals(&mut self, now: u64) {
        for drive in 0..INSTALLED_DRIVES {
            let floppy_drive = &self.floppy_drives[drive];
            let at_speed = floppy_drive
                .signal_start()
                .is_some_and(|start| start <= now);
            let ready = at_speed && self.floppy.has_drive(drive);
            let at_track_zero = floppy_drive.at_track_zero(now);
            self.fdc.set_two_side_line(drive, ready);
            self.fdc.set_track_zero_line(drive, at_track_zero);
        }
    }

    /// Mounts a floppy image into a drive.
    #[cfg(test)]
    pub(crate) fn insert_floppy(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<std::path::PathBuf>,
    ) {
        self.insert_floppy_backed(drive, image, path.into());
    }

    /// Mounts a floppy image with the requested backing. A disk that replaces
    /// another one empties the drive first. A disk inserted while the machine
    /// runs arrives after `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions.
    /// A disk mounted at power-on is present at once.
    pub(crate) fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into a drive, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub(crate) fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.main_clock_hz),
            self.floppy_revolutions_per_minute(drive),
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
    pub(crate) fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.floppy.mounted_image(drive)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub(crate) fn floppy_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.floppy.drive_image_bytes(drive)
    }

    /// Ejects the floppy from a drive, flushing if dirty. A disk on its way
    /// never arrives.
    pub(crate) fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes the floppy out of a drive without a flush. The drive becomes empty
    /// and a disk on its way never arrives.
    pub(crate) fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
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
            Some(cycle) => self.scheduler.schedule(Event88::FloppyArrival, cycle),
            None => self.scheduler.cancel(Event88::FloppyArrival),
        }
        self.update_next_event_cycle();
    }

    /// Tells the drives whose disk left or arrived about their new medium.
    fn change_floppy_media(&mut self, edges: PresenceEdges) {
        for (drive, floppy_drive) in self.floppy_drives.iter_mut().enumerate() {
            if edges.removed(drive) || edges.arrived(drive) {
                floppy_drive.change_medium();
            }
        }
    }

    /// Returns the spindle speed that port 0xF4 selects for a drive.
    fn floppy_revolutions_per_minute(&self, drive: usize) -> u64 {
        match self.drive_speed_density(drive) {
            MediaDensity::High => FLOPPY_2HD_REVOLUTIONS_PER_MINUTE,
            MediaDensity::Double => FLOPPY_2D_REVOLUTIONS_PER_MINUTE,
        }
    }
}

#[cfg(test)]
mod tests {
    use common::NoTrace;
    use device::floppy::{D88MediaType, FloppyImage};

    use super::{FLOPPY_2D_REVOLUTIONS_PER_MINUTE, FLOPPY_2HD_REVOLUTIONS_PER_MINUTE};
    use crate::{
        bus::{
            PORT40_BOOT_ROM, Pc8801Bus,
            floppy_test_support::{
                ABNORMAL, BOTH_MOTORS, DRIVE_CONTROL, FDC_DATA, MODE_2D, MODE_2DD, MODE_2HD,
                MOTOR_CONTROL, SECTOR_BYTES, data_command, disk, disk_from_tracks, disk_with_media,
                drive_ready, make_ready, milliseconds, new_bus, ready_bus, ready_bus_in_mode,
                run_command, run_milliseconds, run_to, run_to_byte, run_until, sector, seek,
                sense_drive, serve_command, take_drive_statuses, write_fdc_command,
            },
        },
        scheduler::Event88,
    };

    /// ST3 bit of the RDY input of the controller.
    const ST3_READY: u8 = 0x20;

    /// Main-CPU port of the strobe port with the BOOT device select.
    const SYSTEM_PORT_40: u16 = 0x40;

    /// Milliseconds from the motor start to the ready signal of the drive.
    const READY_MILLISECONDS: u64 = 510;

    /// Builds a disk of `media_type` with one sector that holds `fill`.
    fn filled_disk_of(media_type: D88MediaType, fill: u8) -> FloppyImage {
        let track = vec![sector(0, 0, 1, 1, vec![fill; SECTOR_BYTES])];
        disk_from_tracks(media_type, vec![Some(track)])
    }

    /// Builds a 2D disk with one sector that holds `fill`.
    fn filled_disk(fill: u8) -> FloppyImage {
        filled_disk_of(D88MediaType::Disk2D, fill)
    }

    /// Returns whether the floppy arrival event is armed.
    fn arrival_scheduled(bus: &Pc8801Bus<NoTrace>) -> bool {
        bus.scheduler
            .capture_state()
            .is_scheduled(Event88::FloppyArrival as usize)
    }

    /// Swaps the disk in the ready drive 0 and returns the sub-CPU cycle at
    /// which the new disk arrives.
    fn swap_disk_in_mode(mode: u8, media_type: D88MediaType) -> (Pc8801Bus<NoTrace>, u64) {
        let mut bus = ready_bus_in_mode(filled_disk_of(media_type, 0x55), mode);
        let revolutions_per_minute = if mode == MODE_2HD {
            FLOPPY_2HD_REVOLUTIONS_PER_MINUTE
        } else {
            FLOPPY_2D_REVOLUTIONS_PER_MINUTE
        };
        let arrival = bus.sub_cycle
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.sub_clock_hz()),
                revolutions_per_minute,
            );
        bus.insert_floppy(0, filled_disk_of(media_type, 0xAA), None);
        (bus, arrival)
    }

    /// Swaps a 2D disk with [`swap_disk_in_mode`].
    fn swap_disk() -> (Pc8801Bus<NoTrace>, u64) {
        swap_disk_in_mode(MODE_2D, D88MediaType::Disk2D)
    }

    /// Asserts that drive 0 is empty for the guest.
    fn assert_drive_empty(bus: &mut Pc8801Bus<NoTrace>) {
        assert!(!drive_ready(bus, 0));
        assert!(!bus.floppy.has_drive(0));
    }

    /// Advances to the arrival cycle and reads the new disk.
    fn assert_new_disk_arrives(bus: &mut Pc8801Bus<NoTrace>, arrival: u64) {
        run_to(bus, arrival - 1);
        assert_drive_empty(bus);

        run_to(bus, arrival);
        assert!(drive_ready(bus, 0));
        assert!(!arrival_scheduled(bus));
        let command = data_command(0x46, 1, 1, 0xFF);
        let transfer = run_command(bus, &command, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, [0xAA; SECTOR_BYTES]);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy.mounted_image(0).map(|image| image.to_bytes()),
            Some(filled_disk(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn drive_in_2hd_mode_arrives_after_three_revolutions_at_360_rpm() {
        let (mut bus, arrival) = swap_disk_in_mode(MODE_2HD, D88MediaType::Disk2HD);
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn swap_keeps_the_boot_device_select() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(bus.io_read(SYSTEM_PORT_40).0 & PORT40_BOOT_ROM, 0);
        run_to(&mut bus, arrival);
        assert_eq!(bus.io_read(SYSTEM_PORT_40).0 & PORT40_BOOT_ROM, 0);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert!(!arrival_scheduled(&bus));

        run_to(&mut bus, arrival + 1000);
        assert_drive_empty(&mut bus);
        assert!(bus.floppy.mounted_image(0).is_none());
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[Event88::FloppyArrival as usize] = None;
        run_to(&mut bus, arrival + 1000);
        assert!(bus.floppy.has_drive(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(arrival_scheduled(&bus));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn power_on_insert_is_present_at_once() {
        let mut bus = new_bus();
        bus.insert_floppy(0, filled_disk(0xAA), None);
        assert!(!arrival_scheduled(&bus));
        assert!(bus.floppy.has_drive(0));
    }

    /// Port 0xF8 has one motor bit for each drive. The drive reports ready 510 ms
    /// after its motor start. The RDY input of the controller stays active.
    #[test]
    fn motor_start_makes_only_its_drive_ready() {
        for started in [0u8, 1] {
            let mut bus = new_bus();
            bus.insert_floppy(0, disk(2), None);
            bus.insert_floppy(1, disk(2), None);
            assert!(!drive_ready(&mut bus, started));
            bus.sub_io_write(MOTOR_CONTROL, 1 << started);
            run_milliseconds(&mut bus, READY_MILLISECONDS - 1);
            assert!(!drive_ready(&mut bus, started));
            run_milliseconds(&mut bus, 2);
            assert!(drive_ready(&mut bus, started));
            assert!(!drive_ready(&mut bus, 1 - started));
            assert_ne!(sense_drive(&mut bus, 1 - started) & ST3_READY, 0);

            bus.sub_io_write(MOTOR_CONTROL, 0);
            assert!(!drive_ready(&mut bus, started));
        }
    }

    /// A changed speed bit holds back the signals of its drive. The density bits
    /// and the bits of the other drive keep them.
    #[test]
    fn speed_change_of_a_running_drive_holds_its_signals() {
        const SPEED_OF_DRIVE_0: u8 = 0x01;
        const SPEED_OF_DRIVE_1: u8 = 0x02;

        let mut bus = ready_bus(disk(2));
        for mode in [MODE_2DD, SPEED_OF_DRIVE_1, MODE_2D] {
            bus.sub_io_write(DRIVE_CONTROL, mode);
            assert!(drive_ready(&mut bus, 0), "{mode:02X}");
        }
        for mode in [SPEED_OF_DRIVE_0, MODE_2D] {
            bus.sub_io_write(DRIVE_CONTROL, mode);
            assert!(!drive_ready(&mut bus, 0), "{mode:02X}");
            run_milliseconds(&mut bus, READY_MILLISECONDS + 1);
            assert!(drive_ready(&mut bus, 0), "{mode:02X}");
        }
    }

    /// READ ID finds an ID when the speed, the clock and the disk have the same
    /// density.
    #[test]
    fn controller_reads_the_disks_of_the_selected_density() {
        const SPEED_2HD_ONLY: u8 = 0x0F;
        const CLOCK_2HD_ONLY: u8 = 0x2C;
        let double_density = [
            D88MediaType::Disk1D,
            D88MediaType::Disk1DD,
            D88MediaType::Disk2D,
            D88MediaType::Disk2DD,
        ];

        for (mode, reads_double, reads_high) in [
            (MODE_2D, true, false),
            (MODE_2DD, true, false),
            (MODE_2HD, false, true),
            (SPEED_2HD_ONLY, false, false),
            (CLOCK_2HD_ONLY, false, false),
        ] {
            for media_type in double_density.into_iter().chain([D88MediaType::Disk2HD]) {
                let mut bus = ready_bus_in_mode(filled_disk_of(media_type, 0), mode);
                let result = run_command(&mut bus, &[0x4A, 0x00], &[], None).result;
                let readable = if media_type == D88MediaType::Disk2HD {
                    reads_high
                } else {
                    reads_double
                };
                let expected = if readable { [0, 0] } else { [ABNORMAL, 0x01] };
                assert_eq!(result[..2], expected, "{mode:02X} {media_type:?}");
            }
        }
    }

    /// FORMAT TRACK at the rate of the other density leaves the image unchanged.
    #[test]
    fn format_with_an_unmatched_clock_keeps_the_image() {
        const SPEED_2HD_ONLY: u8 = 0x0F;

        let image = disk_with_media(D88MediaType::Disk2HD, 2);
        let mut bus = ready_bus_in_mode(image, SPEED_2HD_ONLY);
        run_command(&mut bus, &[0x4D, 0, 1, 1, 0x36, 0xE5], &[0, 0, 9, 1], None);
        assert_eq!(bus.mounted_floppy_image(0).unwrap().sector_count(0), 2);
        assert!(!bus.floppy.is_drive_dirty(0));
    }

    /// The drive has a track pitch of 96 TPI. A step takes the head over two
    /// cylinders in the 2D mode and over one in the 2DD mode. The ID under the
    /// head names the track of the disk.
    #[test]
    fn track_under_the_head_follows_the_mode_and_the_disk() {
        for (media_type, mode, cylinder, expected_id) in [
            (D88MediaType::Disk2D, MODE_2D, 1, 1),
            (D88MediaType::Disk2D, MODE_2D, 3, 3),
            (D88MediaType::Disk2D, MODE_2DD, 2, 1),
            (D88MediaType::Disk2D, MODE_2DD, 6, 3),
            (D88MediaType::Disk2DD, MODE_2DD, 1, 1),
            (D88MediaType::Disk2DD, MODE_2DD, 3, 3),
            (D88MediaType::Disk2DD, MODE_2D, 1, 2),
        ] {
            let mut bus = ready_bus_in_mode(disk_with_media(media_type, 2), mode);
            seek(&mut bus, 0, cylinder);
            let result = run_command(&mut bus, &[0x4A, 0x00], &[], None).result;
            assert_eq!(result[..2], [0, 0], "{media_type:?} {mode:02X} {cylinder}");
            assert_eq!(
                result[3], expected_id,
                "{media_type:?} {mode:02X} {cylinder}"
            );
        }
    }

    /// READ DATA on an empty drive waits. A disk that arrives ends the wait.
    #[test]
    fn data_command_on_an_empty_drive_waits_for_a_disk() {
        let mut bus = new_bus();
        write_fdc_command(&mut bus, &[0x03, 0xDF, 0x03]);
        bus.sub_io_write(MOTOR_CONTROL, BOTH_MOTORS);
        run_milliseconds(&mut bus, READY_MILLISECONDS + 1);
        assert!(!drive_ready(&mut bus, 0));
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        run_milliseconds(&mut bus, 5_000);
        assert!(!bus.sub_irq_pending());

        bus.insert_floppy(0, filled_disk(0xAA), None);
        let transfer = serve_command(&mut bus, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, [0xAA; SECTOR_BYTES]);
    }

    /// RECALIBRATE finds cylinder 0 on a drive without a disk and with the motor
    /// off. The units without a drive end with Equipment Check.
    #[test]
    fn recalibrate_finds_the_two_drives() {
        let mut bus = new_bus();
        write_fdc_command(&mut bus, &[0x03, 0xDF, 0x03]);
        for (unit, expected) in [(0, 0x20), (1, 0x21), (2, 0x72), (3, 0x73)] {
            write_fdc_command(&mut bus, &[0x07, unit]);
            run_until(&mut bus, |bus| bus.sub_irq_pending());
            assert_eq!(take_drive_statuses(&mut bus), [expected]);
        }
    }

    /// The disk leaves the drive in the middle of a sector. The other drive has
    /// no effect on the command.
    #[test]
    fn eject_during_a_transfer_ends_the_command() {
        for (command, drive, expected) in [
            (0x46, 0, [ABNORMAL, 0x20]),
            (0x45, 0, [ABNORMAL | 0x10, 0x00]),
            (0x46, 1, [0, 0]),
            (0x45, 1, [0, 0]),
        ] {
            let mut bus = new_bus();
            bus.insert_floppy(0, disk(2), None);
            bus.insert_floppy(1, disk(2), None);
            make_ready(&mut bus, MODE_2D);
            write_fdc_command(&mut bus, &data_command(command, 1, 1, 0xFF));
            for _ in 0..100 {
                assert!(run_to_byte(&mut bus));
                if command == 0x46 {
                    bus.sub_io_read(FDC_DATA);
                } else {
                    bus.sub_io_write(FDC_DATA, 0x5A);
                }
            }
            bus.eject_floppy(drive);
            let rest = (drive == 1).then_some(SECTOR_BYTES - 100);
            let transfer = serve_command(&mut bus, &[0x5A], rest);
            assert_eq!(transfer.result[..2], expected, "{command:02X} {drive}");
        }
    }

    /// The motor stops during the search. The command goes on after the next
    /// motor start.
    #[test]
    fn motor_stop_during_a_command_pauses_it() {
        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        bus.sub_io_write(MOTOR_CONTROL, 0x00);
        run_milliseconds(&mut bus, 3_000);
        assert!(!bus.sub_irq_pending());
        let start = bus.sub_cycle;
        bus.sub_io_write(MOTOR_CONTROL, BOTH_MOTORS);
        assert!(run_to_byte(&mut bus));
        assert!(bus.sub_cycle - start >= milliseconds(&bus, READY_MILLISECONDS));
        let transfer = serve_command(&mut bus, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, [1; SECTOR_BYTES]);
    }

    /// A state with a motor that is on its way to full speed keeps the time of
    /// the ready signal.
    #[test]
    fn state_restore_keeps_the_motor_time() {
        let mut bus = new_bus();
        bus.insert_floppy(0, disk(2), None);
        bus.sub_io_write(MOTOR_CONTROL, BOTH_MOTORS);
        run_milliseconds(&mut bus, READY_MILLISECONDS / 2);
        let state = bus.capture_runtime_state().unwrap();
        run_milliseconds(&mut bus, 1_000);
        bus.restore_runtime_state(state).unwrap();
        assert!(!drive_ready(&mut bus, 0));
        run_milliseconds(&mut bus, READY_MILLISECONDS / 2 + 1);
        assert!(drive_ready(&mut bus, 0));
    }
}
