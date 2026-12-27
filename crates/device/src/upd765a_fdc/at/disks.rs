//! Disks in the drives of the PC/AT floppy controller: inserts, ejects, the
//! arrival of a disk, the disk-change latches and the direct access to the
//! sectors.

use std::path::PathBuf;

use super::{AT_DRIVE_COUNT, AT_DRIVE_MODEL, AtFloppyController};
use crate::{
    floppy::{
        FloppyImage, MountedFloppy,
        d88::{D88MediaType, D88Sector},
    },
    floppy_drive::{
        MediaDensity,
        disk_access::{AccessMode, recorded_density},
    },
    floppy_presence::PresenceEdges,
    upd765a_fdc::sector_outcome::find_sector_slot,
};

/// Sector count and size code of a track of the formats that turn at 360 rpm:
/// 1.2 MB and 1.23 MB.
const FAST_TRACK_LAYOUTS: [(usize, u8); 2] = [(15, 2), (8, 3)];

/// Returns the access mode whose spindle speed the format of a disk needs: the
/// standard mode turns a high density disk at 360 rpm and the high capacity mode
/// at 300 rpm. Double density disks turn at 300 rpm in both modes.
pub(super) fn disk_access_mode(image: &FloppyImage) -> AccessMode {
    let sector_count = image.sector_count(0);
    let size_code = image.sector_at_index(0, 0).map(|sector| sector.size_code);
    let fast = image.media_type == D88MediaType::Disk2HD
        && FAST_TRACK_LAYOUTS
            .into_iter()
            .any(|(sectors, size)| sectors == sector_count && Some(size) == size_code);
    if fast {
        AccessMode::Standard
    } else {
        AccessMode::HighCapacity
    }
}

/// Returns the revolution time of a disk in the drives in nanoseconds.
pub fn at_disk_revolution_nanoseconds(image: &FloppyImage) -> u64 {
    match disk_access_mode(image) {
        AccessMode::Standard => AT_DRIVE_MODEL.high_density_revolution_nanoseconds,
        AccessMode::HighCapacity => AT_DRIVE_MODEL.high_capacity_revolution_nanoseconds,
    }
}

impl AtFloppyController {
    /// Returns stable identities for mounted floppy slots.
    pub fn mounted_media_manifest(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        for (drive_index, mounted) in self.disks.iter().enumerate() {
            let Some(mounted) = mounted else {
                continue;
            };
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new(format!("floppy-{drive_index}"))?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::Floppy, drive_index as u32),
                source_path: mounted.source_path().cloned(),
                media_type: mounted.image().format_name().to_owned(),
                identity: mounted.identity(),
                geometry: None,
                write_protected: mounted.image().write_protected,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    /// Returns whether a sector data transfer happened since the last call
    /// and clears the record.
    pub fn take_drive_access(&self) -> bool {
        self.access.take()
    }

    /// Records a sector data transfer.
    pub fn record_drive_access(&self) {
        self.access.record();
    }

    /// Returns whether the AT disk-change latch is set for the drive. Also
    /// true when the drive holds no present disk.
    pub fn disk_changed(&self, drive: usize) -> bool {
        if drive >= AT_DRIVE_COUNT {
            return true;
        }
        self.disk_change[drive] || self.reachable(drive).is_none()
    }

    /// Clears an AT disk-change latch after a head step. A step without a
    /// present disk keeps the latch.
    pub fn clear_disk_change_on_step(&mut self, drive: usize) {
        if drive < AT_DRIVE_COUNT && self.reachable(drive).is_some() {
            self.disk_change[drive] = false;
        }
    }

    /// Returns the mounted disk of an AT drive when it is present. A disk on
    /// its way stays hidden.
    fn reachable(&self, drive: usize) -> Option<&MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.disks.get(drive)?.as_ref()
    }

    /// Returns the writable mounted disk of an AT drive when it is present.
    pub(super) fn reachable_mut(&mut self, drive: usize) -> Option<&mut MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.disks.get_mut(drive)?.as_mut()
    }

    /// Latches DSKCHG for the presence changes of an operation. A removal and an
    /// arrival both latch it.
    fn apply_presence_edges(&mut self, edges: PresenceEdges) {
        for (drive, disk_change) in self.disk_change.iter_mut().enumerate() {
            *disk_change |= edges.removed(drive) || edges.arrived(drive);
        }
    }

    /// Tells the drives and a running command at drive time `now` about the
    /// presence changes of an operation. A drive takes the spindle speed of a
    /// disk that arrived.
    pub fn follow_presence_edges(&mut self, edges: PresenceEdges, now: u64) {
        for drive in 0..AT_DRIVE_COUNT {
            if !edges.removed(drive) && !edges.arrived(drive) {
                continue;
            }
            let format = self
                .drive(drive)
                .map(|image| (disk_access_mode(image), recorded_density(image)));
            let floppy_drive = &mut self.floppy_drives[drive];
            floppy_drive.change_medium();
            if let Some((access_mode, density)) = format {
                floppy_drive.select_speed(MediaDensity::High, access_mode, Some(density), now);
            }
        }
        self.follow_drives(now);
    }

    /// Inserts an AT floppy disk image at machine cycle `now`. Returns the
    /// presence changes, see [`Self::insert_drive_backed`].
    pub fn insert_drive(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<PathBuf>,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_drive_backed(drive, image, path.into(), now, delay_cycles)
    }

    /// Inserts an AT floppy disk image with the requested backing at machine
    /// cycle `now`. The disk in the drive leaves first. The new disk is
    /// present at once at power-on or with a zero `delay_cycles`, and arrives
    /// after `delay_cycles` otherwise. Returns the presence changes.
    pub fn insert_drive_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_mounted(
            drive,
            crate::floppy::mounted_from_backing(image, backing),
            now,
            delay_cycles,
        )
    }

    /// Inserts a mounted AT floppy at machine cycle `now`. The disk in the
    /// drive leaves first. The new disk is present at once at power-on or
    /// with a zero `delay_cycles`, and arrives after `delay_cycles` otherwise.
    /// Returns the presence changes.
    pub fn insert_mounted(
        &mut self,
        drive: usize,
        mounted: MountedFloppy,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        if drive >= AT_DRIVE_COUNT {
            return PresenceEdges::default();
        }
        if let Some(previous) = self.disks[drive].take() {
            previous.eject();
        }
        self.disks[drive] = Some(mounted);
        let edges = self.presence.insert(drive, now, delay_cycles);
        self.apply_presence_edges(edges);
        edges
    }

    /// Makes the AT disks on their way present once machine cycle `now`
    /// reached their arrival cycle. Returns the presence changes.
    pub fn complete_arrivals(&mut self, now: u64) -> PresenceEdges {
        let edges = self.presence.complete_arrivals(now);
        self.apply_presence_edges(edges);
        edges
    }

    /// Returns the machine cycle at which the AT disks on their way arrive.
    pub fn arrival_cycle(&self) -> Option<u64> {
        self.presence.arrival_cycle()
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn drive_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.disks
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects an AT floppy disk image. A disk on its way never arrives.
    /// Returns the presence changes.
    pub fn eject_drive(&mut self, drive: usize) -> PresenceEdges {
        let (mounted, edges) = self.take_drive(drive);
        if let Some(mounted) = mounted {
            mounted.eject();
        }
        edges
    }

    /// Takes the mounted AT floppy out of a drive without a flush. The drive
    /// becomes empty and a disk on its way never arrives. Returns the mount
    /// and the presence changes.
    pub fn take_drive(&mut self, drive: usize) -> (Option<MountedFloppy>, PresenceEdges) {
        if drive >= AT_DRIVE_COUNT {
            return (None, PresenceEdges::default());
        }
        let mounted = self.disks[drive].take();
        let edges = self.presence.eject(drive);
        self.apply_presence_edges(edges);
        (mounted, edges)
    }

    /// Flushes all dirty AT floppy images. Returns the errors of the failed
    /// writes.
    pub fn flush_all_drives(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine(self.disks.iter_mut().flatten().map(|drive| drive.flush()))
    }

    /// Returns the present AT floppy image of a drive.
    pub fn drive(&self, drive: usize) -> Option<&FloppyImage> {
        self.reachable(drive).map(MountedFloppy::image)
    }

    /// Returns the mounted AT floppy image of a drive, present or on its way.
    pub fn mounted_image(&self, drive: usize) -> Option<&FloppyImage> {
        self.disks.get(drive)?.as_ref().map(MountedFloppy::image)
    }

    /// Returns whether an AT drive holds a present disk.
    pub fn has_drive(&self, drive: usize) -> bool {
        self.reachable(drive).is_some()
    }

    /// Returns whether the present AT floppy of a drive is write-protected.
    pub fn is_write_protected(&self, drive: usize) -> bool {
        self.reachable(drive)
            .is_some_and(|mounted| mounted.image().write_protected)
    }

    /// Returns whether a drive gives its write protect signal: the present disk is
    /// write-protected, or its mount takes no writes.
    pub(super) fn gives_write_protect_signal(&self, drive: usize) -> bool {
        self.reachable(drive)
            .is_some_and(|mounted| mounted.image().write_protected || mounted.is_read_only())
    }

    /// Reads the data of the MFM sector C/H/R/N on a track. A found sector records
    /// a drive access.
    pub fn read_sector_data(
        &self,
        drive: usize,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&[u8]> {
        let data = self
            .reachable(drive)
            .and_then(|mounted| {
                let image = mounted.image();
                let target = (cylinder, head, record, size_code);
                let slot = find_sector_slot(image, track_index, target, true)?;
                image.sector_at_index(track_index, slot)
            })
            .map(|sector| sector.data.as_slice())?;
        self.access.record();
        Some(data)
    }

    /// Returns an AT sector at a rotational track index.
    pub fn sector_at_index(
        &self,
        drive: usize,
        track_index: usize,
        sector_index: usize,
    ) -> Option<&D88Sector> {
        self.reachable(drive)
            .and_then(|mounted| mounted.image().sector_at_index(track_index, sector_index))
    }

    /// Writes AT sector data and its data address mark, deleted or normal, to
    /// the sector in a slot of a track. A successful write records a drive access.
    pub fn write_sector_at(
        &mut self,
        drive: usize,
        track_index: usize,
        slot: usize,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        let written = match self.reachable_mut(drive) {
            Some(mounted) => mounted.write_sector_at(track_index, slot, data, deleted_mark),
            None => false,
        };
        if written {
            self.access.record();
        }
        written
    }

    /// Formats an AT floppy track in the recording mode `mfm` names. Formatting
    /// a mounted disk records a drive access.
    pub fn format_track(
        &mut self,
        drive: usize,
        track_index: usize,
        identifiers: &[(u8, u8, u8, u8)],
        data_size_code: u8,
        fill_byte: u8,
        mfm: bool,
    ) {
        if let Some(mounted) = self.reachable_mut(drive) {
            mounted.format_track(
                track_index,
                identifiers,
                data_size_code,
                fill_byte,
                mfm,
                &[],
            );
            self.access.record();
        }
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFile;

    use super::*;
    use crate::floppy::test_support::build_mode_track;

    /// Machine cycle of the power-on.
    const POWER_ON_CYCLE: u64 = 0;

    /// Machine cycle of the runtime inserts of the presence tests.
    const RUNTIME_CYCLE: u64 = 1_000;

    /// Insert delay of the tests in machine cycles.
    const INSERT_DELAY_CYCLES: u64 = 500;

    /// Arrival cycle of a runtime insert.
    const ARRIVAL_CYCLE: u64 = RUNTIME_CYCLE + INSERT_DELAY_CYCLES;

    /// DOR value with the drive 0 motor on, drive 0 selected and the
    /// controller out of reset.
    const DOR_DRIVE_0_MOTOR_ON: u8 = 0x1C;

    /// DIR bit 7: the disk-change line.
    const DIR_DISK_CHANGE: u8 = 0x80;

    /// Size of a 1.44 MB image in bytes.
    const IMAGE_1440K_SIZE: usize = 1_474_560;

    fn image_1440k() -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![0u8; IMAGE_1440K_SIZE]).unwrap()
    }

    /// Builds a 1.44 MB image whose bytes all hold `fill`.
    fn filled_1440k(fill: u8) -> FloppyImage {
        FloppyImage::from_img_bytes(&vec![fill; IMAGE_1440K_SIZE]).unwrap()
    }

    /// Builds a controller with a power-on disk filled with 0x11 in drive 0,
    /// the drive 0 motor on and its disk-change latch cleared by a step.
    fn controller_with_settled_disk() -> AtFloppyController {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(
            0,
            filled_1440k(0x11),
            None,
            POWER_ON_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        fdc.write_dor(DOR_DRIVE_0_MOTOR_ON, 0);
        fdc.clear_disk_change_on_step(0);
        assert_eq!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc
    }

    /// Asserts that drive 0 reports no present disk to the guest.
    fn assert_drive_hidden(fdc: &AtFloppyController) {
        assert!(!fdc.has_drive(0));
        assert!(fdc.drive(0).is_none());
        assert!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).is_none());
        assert!(fdc.disk_changed(0));
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
    }

    #[test]
    fn power_on_insert_is_present_and_latches_disk_change() {
        let mut fdc = AtFloppyController::new();
        let edges = fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        assert!(edges.arrived(0));
        assert!(fdc.has_drive(0));
        assert!(fdc.disk_changed(0));
        assert_eq!(fdc.arrival_cycle(), None);
    }

    #[test]
    fn swap_hides_the_new_disk_until_it_arrives() {
        let mut fdc = controller_with_settled_disk();
        let edges = fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert!(edges.removed(0));
        assert!(!edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert_drive_hidden(&fdc);
        assert!(fdc.mounted_image(0).is_some());
        assert_eq!(fdc.drive_image_bytes(0).unwrap()[0], 0x22);

        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE - 1).is_empty());
        assert_drive_hidden(&fdc);

        let edges = fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), None);
        assert_eq!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).unwrap()[0], 0x22);
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc.clear_disk_change_on_step(0);
        assert_eq!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
    }

    #[test]
    fn step_during_the_arrival_keeps_the_disk_change_latch() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        fdc.clear_disk_change_on_step(0);
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.disk_changed(0));
    }

    #[test]
    fn arrival_into_an_empty_drive_latches_disk_change() {
        let mut fdc = AtFloppyController::new();
        fdc.write_dor(DOR_DRIVE_0_MOTOR_ON, 0);
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert_drive_hidden(&fdc);

        let edges = fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(edges.arrived(0));
        assert!(fdc.has_drive(0));
        assert!(fdc.disk_changed(0), "the arrival latches DSKCHG");
        assert_ne!(fdc.read_dir() & DIR_DISK_CHANGE, 0);
        fdc.clear_disk_change_on_step(0);
        assert!(!fdc.disk_changed(0));
    }

    #[test]
    fn eject_during_the_arrival_cancels_it() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        let edges = fdc.eject_drive(0);
        assert!(edges.is_empty());
        assert_eq!(fdc.arrival_cycle(), None);
        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE).is_empty());
        assert_drive_hidden(&fdc);
        assert!(fdc.mounted_image(0).is_none());
    }

    #[test]
    fn write_protection_follows_the_present_disk() {
        let mut fdc = AtFloppyController::new();
        let mut image = image_1440k();
        image.write_protected = true;
        fdc.insert_drive(0, image, None, RUNTIME_CYCLE, INSERT_DELAY_CYCLES);
        assert!(!fdc.is_write_protected(0));
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.is_write_protected(0));
        fdc.eject_drive(0);
        assert!(!fdc.is_write_protected(0));
    }

    #[test]
    fn state_restore_keeps_the_disk_on_its_way() {
        let mut fdc = controller_with_settled_disk();
        fdc.insert_drive(
            0,
            filled_1440k(0x22),
            None,
            RUNTIME_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        let state = fdc.capture_mounted_state().unwrap();
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.has_drive(0));

        fdc.restore_mounted_state(state).unwrap();
        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert_drive_hidden(&fdc);
    }

    #[test]
    fn state_restore_rejects_presence_without_mounted_media() {
        let mut fdc = controller_with_settled_disk();
        let mut state = fdc.capture_mounted_state().unwrap();
        fdc.eject_drive(0);
        state.media = fdc.mounted_media_manifest().unwrap();
        assert!(fdc.restore_mounted_state(state).is_err());
    }

    #[test]
    fn sector_read_records_drive_access_until_taken() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        assert!(!fdc.take_drive_access());

        assert!(fdc.read_sector_data(0, 0, 0, 0, 1, 2).is_some());
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn sector_read_finds_only_mfm_sectors() {
        for (mfm, expected) in [(false, None), (true, Some(0x31))] {
            let image = build_mode_track(&[(mfm, 1, 2, 0x31)]);
            let mut fdc = AtFloppyController::new();
            fdc.insert_drive(0, image, None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
            let data = fdc.read_sector_data(0, 0, 0, 0, 1, 2);
            assert_eq!(data.map(|data| data[0]), expected);
        }
    }

    #[test]
    fn sector_write_and_format_record_drive_access() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);

        assert!(fdc.write_sector_at(0, 0, 0, &[0x22; 512], false));
        assert!(fdc.take_drive_access());
        fdc.format_track(0, 0, &[(0, 0, 1, 2)], 2, 0xF6, true);
        assert!(fdc.take_drive_access());
    }

    /// The 1.2 MB and the 1.23 MB format turn at 360 rpm.
    #[test]
    fn drive_takes_the_speed_of_the_disk_that_arrives() {
        /// Revolution time at 360 rpm in nanoseconds.
        const FAST: u64 = 166_666_000;
        /// Revolution time at 300 rpm in nanoseconds.
        const SLOW: u64 = 200_000_000;
        let mut fdc = AtFloppyController::new();
        for (size, revolution) in [
            (1_228_800, FAST),
            (368_640, SLOW),
            (1_261_568, FAST),
            (737_280, SLOW),
            (1_228_800, FAST),
            (1_474_560, SLOW),
        ] {
            let image = FloppyImage::from_img_bytes(&vec![0u8; size]).unwrap();
            assert_eq!(at_disk_revolution_nanoseconds(&image), revolution, "{size}");
            let edges = fdc.insert_drive(1, image, None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
            fdc.follow_presence_edges(edges, 0);
            assert_eq!(
                fdc.floppy_drives()[1].spindle().revolution_nanoseconds(),
                revolution,
                "{size}"
            );
        }
    }

    #[test]
    fn metadata_queries_and_missing_sectors_record_no_drive_access() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);

        assert!(fdc.drive(0).is_some());
        assert!(fdc.has_drive(0));
        assert!(!fdc.is_write_protected(0));
        assert!(fdc.sector_at_index(0, 0, 0).is_some());
        assert!(fdc.read_sector_data(0, 0, 0, 0, 30, 2).is_none());
        assert!(!fdc.write_sector_at(1, 0, 0, &[0; 512], false));
        fdc.format_track(1, 0, &[(0, 0, 1, 2)], 2, 0xF6, true);
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn sector_reads_use_only_the_given_track() {
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
        for (track_index, found) in [(0, false), (1, false), (2, true), (3, false)] {
            let data = fdc.read_sector_data(0, track_index, 1, 0, 1, 2);
            assert_eq!(data.is_some(), found, "track {track_index}");
        }
    }

    #[test]
    fn media_handling_and_state_record_no_drive_access() {
        let image = image_1440k();
        let file = TemporaryFile::new("at_fdc_access", "image.img", &vec![0u8; 1_474_560]);
        let mut fdc = AtFloppyController::new();
        fdc.insert_drive(
            0,
            image,
            Some(file.path().to_path_buf()),
            POWER_ON_CYCLE,
            INSERT_DELAY_CYCLES,
        );
        assert!(fdc.write_sector_at(0, 0, 0, &[0x22; 512], false));
        assert!(fdc.take_drive_access());
        fdc.flush_all_drives().expect("flush succeeds");
        let state = fdc.capture_mounted_state().unwrap();
        fdc.restore_mounted_state(state).unwrap();
        assert!(fdc.drive_image_bytes(0).is_some());
        fdc.eject_drive(0);

        assert!(!fdc.take_drive_access());
    }
}
