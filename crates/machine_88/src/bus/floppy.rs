//! Disks in the drives of the PC80S31K disk unit: inserts, ejects and the
//! arrival of a disk inserted while the machine runs.
//!
//! The uPD765A sees a disk through the drive's ready output. A removal clears
//! it at once. A disk inserted while the machine runs sets it after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive.

use common::TraceSink;
use device::{
    floppy::{self, D88MediaType, FloppyImage, MountedFloppy},
    floppy_drive,
    floppy_presence::PresenceEdges,
};

use super::Pc8801Bus;
use crate::scheduler::Event88;

/// Number of drive unit selects of the uPD765A.
const FDC_DRIVE_COUNT: usize = 4;

/// Spindle speed of a PC80S31K drive in 2D or 2DD mode in revolutions per
/// minute. The dual-speed 5.25-inch drives of the PC-8801MC spin at 300 rpm for
/// 2D and 2DD media.
const FLOPPY_2D_REVOLUTIONS_PER_MINUTE: u64 = 300;

/// Spindle speed of a PC80S31K drive in 2HD mode in revolutions per minute.
/// The drive mode latch (port 0xF4) switches a drive to 360 rpm for 2HD media.
const FLOPPY_2HD_REVOLUTIONS_PER_MINUTE: u64 = 360;

impl<T: TraceSink> Pc8801Bus<T> {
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
        let edges = self
            .floppy
            .insert_mounted(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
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

    /// Takes the floppy out of a drive without a flush, with the ready output
    /// change of an eject. A disk on its way never arrives.
    pub(crate) fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let (mounted, edges) = self.floppy.take_drive(drive);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
        mounted
    }

    /// Makes the floppy disks on their way present and sets their ready
    /// outputs.
    pub(super) fn on_floppy_arrival(&mut self) {
        let edges = self.floppy.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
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

    /// Updates the ready outputs of the drives for the presence changes of an
    /// operation. A removal clears the output before an arrival sets it.
    fn signal_floppy_presence_edges(&mut self, edges: PresenceEdges) {
        for drive in 0..FDC_DRIVE_COUNT {
            if edges.removed(drive) {
                self.fdc.state.drive_has_disk &= !(1 << drive);
            }
        }
        for drive in 0..FDC_DRIVE_COUNT {
            if edges.arrived(drive) {
                self.fdc.state.drive_has_disk |= 1 << drive;
            }
        }
    }

    /// Returns the spindle speed of a drive in the mode the drive mode latch
    /// selects.
    pub(super) fn floppy_revolutions_per_minute(&self, drive: usize) -> u64 {
        match self.pc88_drive_media_type(drive) {
            D88MediaType::Disk2HD => FLOPPY_2HD_REVOLUTIONS_PER_MINUTE,
            D88MediaType::Disk1D
            | D88MediaType::Disk1DD
            | D88MediaType::Disk2D
            | D88MediaType::Disk2DD => FLOPPY_2D_REVOLUTIONS_PER_MINUTE,
        }
    }
}

#[cfg(test)]
mod tests {
    use common::NoTrace;
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::{FLOPPY_2D_REVOLUTIONS_PER_MINUTE, FLOPPY_2HD_REVOLUTIONS_PER_MINUTE};
    use crate::{
        bus::{PORT40_BOOT_ROM, Pc8801Bus},
        config::{ClockSelect, Pc8801Model},
        scheduler::Event88,
    };

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1000;

    /// Size code (128 << N) of the sector of the test disks.
    const SIZE_CODE_256: u8 = 1;

    /// ST3 bit of a ready drive.
    const ST3_READY: u8 = 0x20;

    /// Main-CPU port of the strobe port with the BOOT device select.
    const SYSTEM_PORT_40: u16 = 0x40;

    /// Disk sub-CPU port of the uPD765A data register.
    const FDC_DATA_PORT: u16 = 0xFB;

    /// Disk sub-CPU port of the drive mode latch.
    const DRIVE_MODE_PORT: u16 = 0xF4;

    /// uPD765A command byte of SENSE DRIVE STATUS.
    const SENSE_DRIVE_STATUS: u8 = 0x04;

    /// SENSE DRIVE STATUS parameter that selects drive 0 head 0.
    const DRIVE_0_HEAD_0: u8 = 0x00;

    /// Drive mode latch value with both drives in 2D mode.
    const DRIVE_MODE_2D: u8 = 0x00;

    /// Drive mode latch value with drive 0 in 2HD mode.
    const DRIVE_MODE_2HD_DRIVE_0: u8 = 0x01;

    /// Builds a single-sector disk of `media_type` whose sector bytes hold
    /// `fill`.
    fn disk_with_media(fill: u8, media_type: D88MediaType) -> FloppyImage {
        let sector = D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: SIZE_CODE_256,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![fill; 128 << SIZE_CODE_256],
            source_offset: None,
        };
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("SWAP"),
            false,
            media_type,
            vec![Some(vec![sector])],
        ))
    }

    /// Builds a single-sector 2D disk whose sector bytes hold `fill`.
    fn disk(fill: u8) -> FloppyImage {
        disk_with_media(fill, D88MediaType::Disk2D)
    }

    /// Returns ST3 of drive 0 head 0 from SENSE DRIVE STATUS.
    fn sense_drive_status(bus: &mut Pc8801Bus<NoTrace>) -> u8 {
        bus.sub_io_write(FDC_DATA_PORT, SENSE_DRIVE_STATUS);
        bus.sub_io_write(FDC_DATA_PORT, DRIVE_0_HEAD_0);
        bus.sub_io_read(FDC_DATA_PORT).0
    }

    /// Returns whether the floppy arrival event is armed.
    fn arrival_scheduled(bus: &Pc8801Bus<NoTrace>) -> bool {
        bus.scheduler
            .capture_state()
            .is_scheduled(Event88::FloppyArrival as usize)
    }

    /// Returns the arrival cycle of a disk inserted at [`SWAP_CYCLE`] into a
    /// drive that spins at `revolutions_per_minute`.
    fn arrival_cycle(bus: &Pc8801Bus<NoTrace>, revolutions_per_minute: u64) -> u64 {
        SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.main_clock_hz),
                revolutions_per_minute,
            )
    }

    /// Mounts a disk at power-on, selects `drive_mode` and swaps the disk in
    /// place at [`SWAP_CYCLE`].
    fn swap_disk_in_mode(drive_mode: u8, media_type: D88MediaType) -> Pc8801Bus<NoTrace> {
        let mut bus =
            Pc8801Bus::<NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, disk_with_media(0x55, media_type), None);
        bus.sub_io_write(DRIVE_MODE_PORT, drive_mode);
        assert_ne!(sense_drive_status(&mut bus) & ST3_READY, 0);
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy(0, disk_with_media(0xAA, media_type), None);
        bus
    }

    /// Swaps a 2D disk in place at [`SWAP_CYCLE`] and returns the arrival cycle
    /// of the new disk.
    fn swap_disk() -> (Pc8801Bus<NoTrace>, u64) {
        let bus = swap_disk_in_mode(DRIVE_MODE_2D, D88MediaType::Disk2D);
        let arrival = arrival_cycle(&bus, FLOPPY_2D_REVOLUTIONS_PER_MINUTE);
        (bus, arrival)
    }

    /// Asserts that drive 0 reports no disk to the FDC.
    fn assert_drive_empty(bus: &mut Pc8801Bus<NoTrace>) {
        assert_eq!(sense_drive_status(bus) & ST3_READY, 0);
        assert!(!bus.floppy.has_drive(0));
        assert!(bus.floppy.read_sector_data(0, 0, 0, 0, 1, 1).is_none());
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut Pc8801Bus<NoTrace>, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        assert_drive_empty(bus);

        bus.set_current_cycle(arrival);
        assert_ne!(sense_drive_status(bus) & ST3_READY, 0);
        assert_eq!(
            bus.floppy.read_sector_data(0, 0, 0, 0, 1, 1).unwrap()[0],
            0xAA
        );
        assert!(!arrival_scheduled(bus));
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_drive_empty(&mut bus);
        assert_eq!(
            bus.floppy.mounted_image(0).map(|image| image.to_bytes()),
            Some(disk(0xAA).to_bytes()),
            "the host view sees the disk on its way"
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn drive_in_2hd_mode_arrives_after_three_revolutions_at_360_rpm() {
        let mut bus = swap_disk_in_mode(DRIVE_MODE_2HD_DRIVE_0, D88MediaType::Disk2HD);
        let arrival = arrival_cycle(&bus, FLOPPY_2HD_REVOLUTIONS_PER_MINUTE);
        assert_eq!(
            bus.scheduler.capture_state().fire_cycles[Event88::FloppyArrival as usize],
            Some(arrival)
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn swap_keeps_the_boot_device_select() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(bus.io_read(SYSTEM_PORT_40).0 & PORT40_BOOT_ROM, 0);
        bus.set_current_cycle(arrival);
        assert_eq!(bus.io_read(SYSTEM_PORT_40).0 & PORT40_BOOT_ROM, 0);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert!(!arrival_scheduled(&bus));

        bus.set_current_cycle(arrival + 1000);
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
        bus.set_current_cycle(arrival + 1000);
        assert!(bus.floppy.has_drive(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(arrival_scheduled(&bus));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn power_on_insert_is_present_at_once() {
        let mut bus =
            Pc8801Bus::<NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, disk(0xAA), None);
        assert!(!arrival_scheduled(&bus));
        assert_ne!(sense_drive_status(&mut bus) & ST3_READY, 0);
        assert!(bus.floppy.has_drive(0));
    }
}
