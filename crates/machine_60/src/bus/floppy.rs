//! Disks in the drives of the built-in floppy interface: inserts, ejects and
//! the arrival of a disk inserted while the machine runs.
//!
//! The uPD765A sees a disk through the drive's ready output. A removal clears
//! it at once. A disk inserted while the machine runs sets it after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive.

use std::path::PathBuf;

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    floppy_presence::PresenceEdges,
};

use super::Pc6000Bus;
use crate::scheduler::Event60;

/// Number of drive unit selects of the uPD765A.
const FDC_DRIVE_COUNT: usize = 4;

/// Spindle speed of the built-in drive in revolutions per minute. The 3.5-inch
/// 1D and 1DD drives of the PC-6601 and PC-6601SR spin at 300 rpm.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 300;

impl<T: TraceSink> Pc6000Bus<T> {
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
        let edges = self
            .floppy
            .insert_mounted(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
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

    /// Takes the floppy out of a drive without a flush, with the ready output
    /// change of an eject. A disk on its way never arrives.
    pub fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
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
            Some(cycle) => self.scheduler.schedule(Event60::FloppyArrival, cycle),
            None => self.scheduler.cancel(Event60::FloppyArrival),
        }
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
}

#[cfg(test)]
mod tests {
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::FLOPPY_REVOLUTIONS_PER_MINUTE;
    use crate::{bus::Pc6000Bus, config::Pc6000Model, scheduler::Event60};

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1000;

    /// Size code (128 << N) of the sector of the test disks.
    const SIZE_CODE_256: u8 = 1;

    /// ST3 bit of a ready drive.
    const ST3_READY: u8 = 0x20;

    /// uPD765A data port of the built-in interface.
    const FDC_DATA_PORT: u16 = 0xDD;

    /// uPD765A command byte of SENSE DRIVE STATUS.
    const SENSE_DRIVE_STATUS: u8 = 0x04;

    /// SENSE DRIVE STATUS parameter that selects drive 0 head 0.
    const DRIVE_0_HEAD_0: u8 = 0x00;

    /// Builds a single-sector disk whose sector bytes hold `fill`.
    fn disk(fill: u8) -> FloppyImage {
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
            D88MediaType::Disk2D,
            vec![Some(vec![sector])],
        ))
    }

    /// Advances the bus to `cycle` and runs the due events.
    fn advance_to(bus: &mut Pc6000Bus, cycle: u64) {
        bus.set_current_cycle(cycle);
        bus.process_events();
    }

    /// Returns ST3 of drive 0 head 0 from SENSE DRIVE STATUS.
    fn sense_drive_status(bus: &mut Pc6000Bus) -> u8 {
        bus.fdc_write(FDC_DATA_PORT, SENSE_DRIVE_STATUS);
        bus.fdc_write(FDC_DATA_PORT, DRIVE_0_HEAD_0);
        bus.fdc_read(FDC_DATA_PORT)
    }

    /// Returns whether the floppy arrival event is armed.
    fn arrival_scheduled(bus: &Pc6000Bus) -> bool {
        bus.scheduler
            .capture_state()
            .is_scheduled(Event60::FloppyArrival as usize)
    }

    /// Mounts a disk at power-on, swaps it in place at [`SWAP_CYCLE`] and
    /// returns the arrival cycle of the new disk.
    fn swap_disk() -> (Pc6000Bus, u64) {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601, 48_000);
        bus.insert_floppy(0, disk(0x55), None);
        assert_ne!(sense_drive_status(&mut bus) & ST3_READY, 0);
        advance_to(&mut bus, SWAP_CYCLE);

        bus.insert_floppy(0, disk(0xAA), None);
        let arrival = SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.main_clock_hz),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Asserts that drive 0 reports no disk to the FDC.
    fn assert_drive_empty(bus: &mut Pc6000Bus) {
        assert_eq!(sense_drive_status(bus) & ST3_READY, 0);
        assert!(!bus.floppy.has_drive(0));
        assert!(bus.floppy.read_sector_data(0, 0, 0, 0, 1, 1).is_none());
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut Pc6000Bus, arrival: u64) {
        advance_to(bus, arrival - 1);
        assert_drive_empty(bus);

        advance_to(bus, arrival);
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
        assert_eq!(
            bus.scheduler.capture_state().fire_cycles[Event60::FloppyArrival as usize],
            Some(arrival)
        );
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn eject_during_the_arrival_keeps_the_drive_empty() {
        let (mut bus, arrival) = swap_disk();
        bus.eject_floppy(0);
        assert!(!arrival_scheduled(&bus));

        advance_to(&mut bus, arrival + 1000);
        assert_drive_empty(&mut bus);
        assert!(bus.floppy.mounted_image(0).is_none());
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[Event60::FloppyArrival as usize] = None;
        advance_to(&mut bus, arrival + 1000);
        assert!(bus.floppy.has_drive(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert!(arrival_scheduled(&bus));
        assert_new_disk_arrives(&mut bus, arrival);
    }

    #[test]
    fn power_on_insert_is_present_at_once() {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601, 48_000);
        bus.insert_floppy(0, disk(0xAA), None);
        assert!(!arrival_scheduled(&bus));
        assert_ne!(sense_drive_status(&mut bus) & ST3_READY, 0);
        assert!(bus.floppy.has_drive(0));
    }
}
