//! Disks in the floppy drives of the FM Towns: inserts, ejects and the
//! arrival of a disk inserted while the machine runs.
//!
//! A disk that replaces another one empties the drive first. A disk inserted
//! while the machine runs arrives after
//! `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions of the drive. The
//! MB8877 status and the drive status port `0x208` report no disk until the
//! arrival. A removal and a runtime arrival latch DSKCHG. Each presence change
//! drops the DOS caches of the drive.

use common::TraceSink;
use device::{
    floppy::{self, FloppyImage, MountedFloppy},
    floppy_drive,
    floppy_presence::PresenceEdges,
};

use super::TownsBus;
use crate::scheduler::EventTowns;

/// Number of drive selects of the MB8877 drive-select register.
const FDC_DRIVE_COUNT: usize = 4;

/// Spindle speed of the 3-mode drive in revolutions per minute. The drive
/// spins at 360 rpm in its 1.2 MB 2HD mode, the mode of the FM Towns system
/// disks.
const FLOPPY_REVOLUTIONS_PER_MINUTE: u64 = 360;

impl<T: TraceSink> TownsBus<T> {
    /// Mounts a floppy image into `drive` with the requested backing. A disk
    /// that replaces another one empties the drive first. A disk inserted
    /// while the machine runs arrives after
    /// `floppy_drive::INSERT_DELAY_REVOLUTIONS` revolutions. A disk mounted at
    /// power-on is present at once.
    pub(crate) fn insert_floppy_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
    ) {
        self.insert_mounted_floppy(drive, floppy::mounted_from_backing(image, backing));
    }

    /// Mounts a mounted floppy into `drive`, with the arrival of
    /// [`Self::insert_floppy_backed`].
    pub(crate) fn insert_mounted_floppy(&mut self, drive: usize, mounted: MountedFloppy) {
        let delay_cycles = floppy_drive::insert_delay_cycles(
            u64::from(self.clocks.cpu_clock_hz),
            FLOPPY_REVOLUTIONS_PER_MINUTE,
        );
        let edges = self
            .fdc
            .insert(drive, mounted, self.current_cycle, delay_cycles);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub(crate) fn mounted_floppy_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.fdc.mounted_image(drive)
    }

    /// Returns whether the disk in `drive` is present. A disk on its way is
    /// absent.
    pub fn floppy_present(&self, drive: usize) -> bool {
        self.fdc.drive_has_media(drive)
    }

    /// Ejects a drive's floppy, flushing it. A disk on its way never arrives.
    pub(crate) fn eject_floppy(&mut self, drive: usize) {
        if let Some(mounted) = self.take_floppy(drive) {
            mounted.eject();
        }
    }

    /// Takes a drive's floppy out without a flush. A disk on its way never
    /// arrives.
    pub(crate) fn take_floppy(&mut self, drive: usize) -> Option<MountedFloppy> {
        let (mounted, edges) = self.fdc.take(drive);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
        mounted
    }

    /// Makes the floppy disks on their way present.
    pub(super) fn on_floppy_arrival(&mut self) {
        let edges = self.fdc.complete_arrivals(self.current_cycle);
        self.sync_floppy_arrival_event();
        self.signal_floppy_presence_edges(edges);
    }

    /// Arms the floppy arrival event at the arrival cycle of the disks on
    /// their way, or cancels it when no disk is on its way.
    pub(super) fn sync_floppy_arrival_event(&mut self) {
        match self.fdc.arrival_cycle() {
            Some(cycle) => self.scheduler.schedule(EventTowns::FloppyArrival, cycle),
            None => self.scheduler.cancel(EventTowns::FloppyArrival),
        }
        self.update_next_event_cycle();
    }

    /// Drops the DOS caches of every drive whose disk left or arrived and
    /// re-evaluates the FDC IRQ.
    fn signal_floppy_presence_edges(&mut self, edges: PresenceEdges) {
        for drive in 0..FDC_DRIVE_COUNT {
            if edges.removed(drive) || edges.arrived(drive) {
                self.invalidate_dos_floppy(drive);
            }
        }
        self.refresh_fdc_irq();
    }
}

#[cfg(test)]
mod tests {
    use common::Bus;
    use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};

    use super::{FLOPPY_REVOLUTIONS_PER_MINUTE, TownsBus};
    use crate::{bus::bios::tests::hle_bus, scheduler::EventTowns};

    /// Machine cycle of the disk swap.
    const SWAP_CYCLE: u64 = 1_000;

    /// MB8877 status register port.
    const FDC_STATUS_PORT: u16 = 0x0200;

    /// Drive status and control port.
    const FDC_DRIVE_STATUS_PORT: u16 = 0x0208;

    /// Drive select port.
    const FDC_DRIVE_SELECT_PORT: u16 = 0x020C;

    /// Drive control value with the motor on.
    const DRIVE_CONTROL_MOTOR: u8 = 0x10;

    /// Drive select value of drive 0.
    const SELECT_DRIVE_0: u8 = 0x01;

    /// MB8877 status bit of a drive without a present disk.
    const STATUS_NOT_READY: u8 = 0x80;

    /// Drive status bit of a latched disk change.
    const DRIVE_STATUS_DISK_CHANGED: u8 = 0x01;

    /// Drive status bit of a ready drive.
    const DRIVE_STATUS_READY: u8 = 0x02;

    /// Builds a 2HD disk whose single 1024-byte sector on track 0 holds
    /// `fill`.
    fn disk(fill: u8) -> FloppyImage {
        let sector = D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 3,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![fill; 1024],
            source_offset: None,
        };
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(vec![sector])],
        ))
    }

    /// Mounts a disk at power-on, selects drive 0 with the motor on and swaps
    /// the disk in place at [`SWAP_CYCLE`]. Returns the bus and the arrival
    /// cycle.
    fn swap_disk() -> (TownsBus, u64) {
        let mut bus = hle_bus();
        bus.insert_floppy_backed(0, disk(0x55), common::MediaBacking::Ram);
        bus.io_write_byte(FDC_DRIVE_SELECT_PORT, SELECT_DRIVE_0);
        bus.io_write_byte(FDC_DRIVE_STATUS_PORT, DRIVE_CONTROL_MOTOR);
        assert_eq!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
        bus.set_current_cycle(SWAP_CYCLE);
        bus.insert_floppy_backed(0, disk(0xAA), common::MediaBacking::Ram);
        let arrival = SWAP_CYCLE
            + device::floppy_drive::insert_delay_cycles(
                u64::from(bus.clocks.cpu_clock_hz),
                FLOPPY_REVOLUTIONS_PER_MINUTE,
            );
        (bus, arrival)
    }

    /// Returns the armed cycle of the floppy arrival event.
    fn arrival_event_cycle(bus: &TownsBus) -> Option<u64> {
        bus.scheduler.capture_state().fire_cycles[EventTowns::FloppyArrival as usize]
    }

    /// Asserts that drive 0 reports no present disk.
    fn assert_drive_empty(bus: &mut TownsBus) {
        assert_ne!(bus.io_read_byte(FDC_STATUS_PORT) & STATUS_NOT_READY, 0);
        assert_eq!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_READY,
            0
        );
        assert!(!bus.floppy_present(0));
        assert!(bus.fdc.read_sector_direct(0, 0, 0, 1).is_none());
    }

    /// Advances to the arrival cycle and asserts the readable new disk.
    fn assert_new_disk_arrives(bus: &mut TownsBus, arrival: u64) {
        bus.set_current_cycle(arrival - 1);
        assert_drive_empty(bus);

        bus.set_current_cycle(arrival);
        assert_eq!(arrival_event_cycle(bus), None);
        assert_eq!(bus.io_read_byte(FDC_STATUS_PORT) & STATUS_NOT_READY, 0);
        assert_ne!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_READY,
            0
        );
        assert!(bus.floppy_present(0));
        let (data, _) = bus
            .fdc
            .read_sector_direct(0, 0, 0, 1)
            .expect("the sector of the new disk");
        assert_eq!(data[0], 0xAA);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let (mut bus, arrival) = swap_disk();
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_drive_empty(&mut bus);
        assert_ne!(
            bus.io_read_byte(FDC_DRIVE_STATUS_PORT) & DRIVE_STATUS_DISK_CHANGED,
            0,
            "the removal latches DSKCHG"
        );
        assert_eq!(
            bus.floppy_image_bytes(0),
            Some(disk(0xAA).to_bytes()),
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
        assert_drive_empty(&mut bus);
        assert_eq!(bus.floppy_image_bytes(0), None);
    }

    #[test]
    fn state_restore_during_the_arrival_keeps_the_disk_on_its_way() {
        let (mut bus, arrival) = swap_disk();
        let mut state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        state.scheduler.fire_cycles[EventTowns::FloppyArrival as usize] = None;
        bus.set_current_cycle(arrival);
        assert!(bus.floppy_present(0));

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(arrival_event_cycle(&bus), Some(arrival));
        assert_new_disk_arrives(&mut bus, arrival);
    }
}
