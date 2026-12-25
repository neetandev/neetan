//! Identity of the disks in the FAT drives.
//!
//! Every disk that a drive mounts gets an id. A disk that leaves its drive is
//! remembered by a fingerprint of its boot record and its FAT. The disk gets
//! its id back when it returns with the same fingerprint and with the
//! unchanged directory entry of one of its open files or without open files.
//! An open file whose entry differs loses its disk. Every reference that
//! outlives a DOS entry (open files, directory searches, clusters of a running
//! command) names the id of its disk and fails while the drive holds another
//! disk.

use crate::{
    DiskIo, DosState, ERROR_INVALID_DRIVE, MemoryAccess,
    drive_map::DRIVE_LETTER_COUNT,
    filesystem::{
        self,
        fat::FatVolume,
        fat_dir::{self, DirEntry},
    },
    layout,
};

/// DOS error code of a reference to a disk that the drive does not hold.
pub(crate) const ERROR_INVALID_DISK_CHANGE: u16 = 0x0022;

/// Disk id of a drive that has mounted no disk.
const NO_DISK: u32 = 0;

/// Number of disks that are remembered after they left their drive.
const REMEMBERED_DISK_LIMIT: usize = 16;

save_state::runtime_state! {
    /// Disk in a drive that a cluster or a directory position refers to.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct DiskReference {
        /// Drive of the disk.
        pub(crate) drive_index: u8,
        /// Id of the disk.
        pub(crate) disk_id: u32,
    }
}

save_state::runtime_state! {
    /// Disk that left its drive.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RememberedDisk {
        /// Drive and id of the disk.
        reference: DiskReference,
        /// Fingerprint of the volume at the time of the change.
        fingerprint: [u8; 32],
    }
}

save_state::runtime_state! {
    /// File on a FAT volume behind an SFT entry.
    #[derive(Clone, Debug)]
    pub(crate) struct OpenFatFile {
        /// Disk that holds the file.
        pub(crate) disk: DiskReference,
        /// Directory entry as DOS last read or wrote it on the disk.
        pub(crate) entry: DirEntry,
    }
}

save_state::runtime_state! {
    /// Ids of the disks in the drives and the files that refer to them.
    #[derive(Clone, Debug)]
    pub(crate) struct DiskIdentities {
        /// Id of the last disk that got a new one.
        last_disk_id: u32,
        /// Id of the disk in each drive.
        current: Vec<u32>,
        /// Disks that left their drives, the oldest first.
        remembered: Vec<RememberedDisk>,
        /// Open FAT files, indexed by SFT slot.
        open_files: Vec<Option<OpenFatFile>>,
        /// Drives with a new disk whose current directory is unchecked
        /// (bit n = drive n).
        unchecked_directories: u32,
    }
}

impl Default for DiskIdentities {
    fn default() -> Self {
        Self {
            last_disk_id: NO_DISK,
            current: vec![NO_DISK; DRIVE_LETTER_COUNT],
            remembered: Vec::new(),
            open_files: vec![None; layout::SFT_INDEX_COUNT],
            unchecked_directories: 0,
        }
    }
}

impl DiskIdentities {
    /// Checks the table sizes and the drives of a restored state.
    pub(crate) fn is_valid(&self) -> bool {
        let is_valid_reference = |reference: &DiskReference| {
            usize::from(reference.drive_index) < DRIVE_LETTER_COUNT
                && reference.disk_id <= self.last_disk_id
        };
        self.current.len() == DRIVE_LETTER_COUNT
            && self.current.iter().all(|&id| id <= self.last_disk_id)
            && self.open_files.len() == layout::SFT_INDEX_COUNT
            && self.remembered.len() <= REMEMBERED_DISK_LIMIT
            && self
                .remembered
                .iter()
                .all(|disk| is_valid_reference(&disk.reference))
            && self
                .open_files
                .iter()
                .flatten()
                .all(|file| is_valid_reference(&file.disk))
            && self.unchecked_directories >> DRIVE_LETTER_COUNT == 0
    }

    /// Returns a reference to the disk in a drive.
    pub(crate) fn reference(&self, drive_index: u8) -> DiskReference {
        DiskReference {
            drive_index,
            disk_id: self
                .current
                .get(usize::from(drive_index))
                .copied()
                .unwrap_or(NO_DISK),
        }
    }

    /// Returns the open FAT file behind an SFT entry.
    pub(crate) fn open_file(&self, sft_index: u8) -> Option<&OpenFatFile> {
        self.open_files.get(usize::from(sft_index))?.as_ref()
    }

    /// Records the FAT file that an SFT entry opened from the disk in the
    /// drive.
    pub(crate) fn file_opened(&mut self, sft_index: u8, drive_index: u8, entry: DirEntry) {
        let disk = self.reference(drive_index);
        if let Some(slot) = self.open_files.get_mut(usize::from(sft_index)) {
            *slot = Some(OpenFatFile { disk, entry });
        }
    }

    /// Forgets the FAT file behind an SFT entry.
    pub(crate) fn file_closed(&mut self, sft_index: u8) {
        if let Some(slot) = self.open_files.get_mut(usize::from(sft_index)) {
            *slot = None;
        }
    }

    /// Records a directory entry that was written to `disk` for every open
    /// file at its position.
    fn entry_written(&mut self, disk: DiskReference, entry: &DirEntry) {
        for file in self.open_files.iter_mut().flatten() {
            if file.disk == disk
                && file.entry.dir_sector == entry.dir_sector
                && file.entry.dir_offset == entry.dir_offset
            {
                file.entry = entry.clone();
            }
        }
    }

    /// Takes the id from the disk that leaves a drive. A disk without a
    /// mounted volume has no fingerprint and gets a new id when it returns.
    fn disk_left(&mut self, drive_index: u8, volume: Option<&FatVolume>) {
        let reference = self.reference(drive_index);
        if reference.disk_id == NO_DISK {
            return;
        }
        self.current[usize::from(drive_index)] = NO_DISK;
        if let Some(volume) = volume {
            if self.remembered.len() == REMEMBERED_DISK_LIMIT {
                self.remembered.remove(0);
            }
            self.remembered.push(RememberedDisk {
                reference,
                fingerprint: volume.fingerprint(),
            });
        }
    }

    /// Gives an id to the disk that a drive mounted. A remembered disk with
    /// open files comes in front of one without. An open file whose directory
    /// entry differs on the returned disk loses its disk.
    fn disk_mounted(&mut self, drive_index: u8, volume: &FatVolume, disk: &mut dyn DiskIo) {
        if self.reference(drive_index).disk_id != NO_DISK {
            return;
        }
        let returned = self.returned_disk(drive_index, volume, disk);
        self.current[usize::from(drive_index)] = match returned {
            Some(index) => {
                let reference = self.remembered.remove(index).reference;
                for file in self.open_files.iter_mut().flatten() {
                    if file.disk == reference && !fat_dir::holds_entry(volume, &file.entry, disk) {
                        file.disk.disk_id = NO_DISK;
                    }
                }
                reference.disk_id
            }
            None => {
                self.last_disk_id = self.last_disk_id.wrapping_add(1).max(1);
                self.unchecked_directories |= 1 << drive_index;
                self.last_disk_id
            }
        };
    }

    /// Returns the index of the remembered disk that a drive mounted again.
    fn returned_disk(
        &self,
        drive_index: u8,
        volume: &FatVolume,
        disk: &mut dyn DiskIo,
    ) -> Option<usize> {
        if !self
            .remembered
            .iter()
            .any(|remembered| remembered.reference.drive_index == drive_index)
        {
            return None;
        }
        let fingerprint = volume.fingerprint();
        let mut without_files = None;
        for (index, remembered) in self.remembered.iter().enumerate().rev() {
            if remembered.reference.drive_index != drive_index
                || remembered.fingerprint != fingerprint
            {
                continue;
            }
            let mut files = self
                .open_files
                .iter()
                .flatten()
                .filter(|file| file.disk == remembered.reference)
                .peekable();
            if files.peek().is_none() {
                without_files = without_files.or(Some(index));
            } else if files.any(|file| fat_dir::holds_entry(volume, &file.entry, disk)) {
                return Some(index);
            }
        }
        without_files
    }
}

impl DosState {
    /// Drops the volume of a drive whose disk left it or got a new format.
    pub(crate) fn disk_left(&mut self, drive_index: u8) {
        let Some(slot) = self.fat_volumes.get_mut(usize::from(drive_index)) else {
            return;
        };
        let volume = slot.take();
        self.disks.disk_left(drive_index, volume.as_ref());
    }

    /// Stores the volume that a drive mounted and gives its disk an id.
    pub(crate) fn disk_mounted(
        &mut self,
        drive_index: u8,
        volume: FatVolume,
        disk: &mut dyn DiskIo,
    ) {
        self.disks.disk_mounted(drive_index, &volume, disk);
        self.fat_volumes[usize::from(drive_index)] = Some(volume);
    }

    /// Checks that a drive holds the disk of a reference and mounts it. A
    /// drive without a FAT volume passes. Another disk fails with "invalid
    /// disk change". A mounted volume of a guest unit passes without a media
    /// check, its image holds the whole volume.
    pub(crate) fn ensure_disk_present(
        &mut self,
        reference: DiskReference,
        disk: &mut dyn DiskIo,
    ) -> Result<(), u16> {
        let drive_index = reference.drive_index;
        if drive_index == crate::drive_map::VIRTUAL_DRIVE_INDEX
            || self.drive_has_cdrom_filesystem(drive_index)
        {
            return Ok(());
        }
        self.mount_missing_volume(drive_index, disk)?;
        if self.disks.reference(drive_index) != reference {
            return Err(ERROR_INVALID_DISK_CHANGE);
        }
        Ok(())
    }

    /// Mounts the volume of a drive that has none.
    fn mount_missing_volume(&mut self, drive_index: u8, disk: &mut dyn DiskIo) -> Result<(), u16> {
        if self
            .fat_volumes
            .get(usize::from(drive_index))
            .is_none_or(Option::is_none)
        {
            self.ensure_volume_mounted(drive_index, disk)?;
        }
        Ok(())
    }

    /// Checks that the drive of the open FAT file behind an SFT entry holds
    /// its disk. The mount of a returned disk decides which files keep it.
    pub(crate) fn ensure_file_present(
        &mut self,
        sft_index: u8,
        disk: &mut dyn DiskIo,
    ) -> Result<(), u16> {
        let drive_index = self.open_fat_file(sft_index)?.disk.drive_index;
        self.mount_missing_volume(drive_index, disk)?;
        let reference = self.open_fat_file(sft_index)?.disk;
        self.ensure_disk_present(reference, disk)
    }

    /// Returns the open FAT file behind an SFT entry for a write. The drive
    /// must hold its disk. A guest unit checks its medium.
    pub(crate) fn file_for_write(
        &mut self,
        sft_index: u8,
        disk: &mut dyn DiskIo,
    ) -> Result<OpenFatFile, u16> {
        let drive_index = self.open_fat_file(sft_index)?.disk.drive_index;
        self.ensure_volume_mounted(drive_index, disk)?;
        let file = self.open_fat_file(sft_index)?.clone();
        self.ensure_disk_present(file.disk, disk)?;
        Ok(file)
    }

    /// Returns the open FAT file behind an SFT entry.
    fn open_fat_file(&self, sft_index: u8) -> Result<&OpenFatFile, u16> {
        self.disks.open_file(sft_index).ok_or(ERROR_INVALID_DRIVE)
    }

    /// Writes the directory entry of an open file and the FAT of its volume.
    pub(crate) fn write_open_file_entry(
        &mut self,
        reference: DiskReference,
        entry: &DirEntry,
        disk: &mut dyn DiskIo,
    ) -> Result<(), u16> {
        let volume = self.fat_volumes[usize::from(reference.drive_index)]
            .as_mut()
            .ok_or(ERROR_INVALID_DRIVE)?;
        fat_dir::update_entry(volume, entry, disk)?;
        volume.flush_fat(disk)?;
        self.disks.entry_written(reference, entry);
        Ok(())
    }

    /// Sets the current directory of each drive with a new disk to the root
    /// when the disk does not hold it.
    pub(crate) fn reset_missing_directories(
        &mut self,
        memory: &mut dyn MemoryAccess,
        disk: &mut dyn DiskIo,
    ) {
        let drives = std::mem::take(&mut self.disks.unchecked_directories);
        for drive_index in 0..DRIVE_LETTER_COUNT as u8 {
            if drives & (1 << drive_index) != 0 {
                filesystem::reset_missing_directory(self, drive_index, memory, disk);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drive_map::pc98,
        test_support::{
            FLOPPY_2HD_DEVICE_ID, FLOPPY_2HD_ROOT_SECTOR, MockDisk, directory_entry_bytes,
            formatted_2hd_floppy, pc98_2hd_boot_sector, store_2hd_single_cluster,
            store_directory_entry,
        },
    };

    /// Drive index of the test disk.
    const DRIVE_INDEX: u8 = 0;

    /// Names of the test files.
    const FILE_NAMES: [&[u8; 11]; 2] = [b"SAVE    DAT", b"OTHER   DAT"];

    /// Returns a 2HD floppy with a file of one cluster and an empty file.
    fn floppy_with_files() -> MockDisk {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        for (slot, cluster, size) in [(0, 2, 4), (1, 0, 0)] {
            let entry = directory_entry_bytes(FILE_NAMES[slot], 0x20, &[], cluster, size);
            store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, slot, &entry);
        }
        store_2hd_single_cluster(&mut disk, 2, b"data");
        disk
    }

    /// Mounts a disk, gives it an id and returns its volume.
    fn insert(identities: &mut DiskIdentities, disk: &mut MockDisk) -> FatVolume {
        let geometry = pc98::floppy_2hd_geometry();
        let volume = FatVolume::mount(FLOPPY_2HD_DEVICE_ID, 0, &geometry, disk).unwrap();
        identities.disk_mounted(DRIVE_INDEX, &volume, disk);
        volume
    }

    #[test]
    fn returned_disk_keeps_its_id_and_its_unchanged_files() {
        type Change = fn(&mut MockDisk);
        // The open files and, for a disk with its id, the files that keep it.
        type Case = (&'static str, &'static [usize], Option<[bool; 2]>, Change);
        let change_first: Change = |disk| {
            let entry = directory_entry_bytes(FILE_NAMES[0], 0x20, &[], 2, 5);
            store_directory_entry(disk, FLOPPY_2HD_ROOT_SECTOR, 0, &entry);
        };
        let delete_second: Change = |disk| {
            let entry = directory_entry_bytes(b"\xE5THER   DAT", 0x20, &[], 0, 0);
            store_directory_entry(disk, FLOPPY_2HD_ROOT_SECTOR, 1, &entry);
        };
        let cases: [Case; 8] = [
            ("unchanged", &[0, 1], Some([true, true]), |_| {}),
            ("other data", &[0, 1], Some([true, true]), |disk| {
                store_2hd_single_cluster(disk, 2, b"DATA")
            }),
            ("other FAT", &[0, 1], None, |disk| {
                store_2hd_single_cluster(disk, 3, b"more")
            }),
            ("other boot record", &[0, 1], None, |disk| {
                disk.data[0x100] ^= 0xFF
            }),
            ("first changed", &[0, 1], Some([false, true]), change_first),
            (
                "second deleted",
                &[0, 1],
                Some([true, false]),
                delete_second,
            ),
            ("only open file changed", &[0], None, change_first),
            (
                "changed file is closed",
                &[],
                Some([false; 2]),
                change_first,
            ),
        ];
        for (name, open_files, expected, change) in cases {
            let mut identities = DiskIdentities::default();
            let mut disk = floppy_with_files();
            let volume = insert(&mut identities, &mut disk);
            let reference = identities.reference(DRIVE_INDEX);
            for &file in open_files {
                let entry = fat_dir::find_entry(&volume, 0, FILE_NAMES[file], &mut disk)
                    .unwrap()
                    .unwrap();
                identities.file_opened(file as u8, DRIVE_INDEX, entry);
            }
            identities.disk_left(DRIVE_INDEX, Some(&volume));
            assert_ne!(identities.reference(DRIVE_INDEX), reference, "{name}");

            let mut other_disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
            let other_volume = insert(&mut identities, &mut other_disk);
            assert_ne!(identities.reference(DRIVE_INDEX), reference, "{name}");
            identities.disk_left(DRIVE_INDEX, Some(&other_volume));

            change(&mut disk);
            insert(&mut identities, &mut disk);
            let returned = identities.reference(DRIVE_INDEX);
            assert_eq!(returned == reference, expected.is_some(), "{name}");
            let holds_disk = [0, 1].map(|file| {
                identities
                    .open_file(file)
                    .is_some_and(|file| file.disk == returned)
            });
            assert_eq!(holds_disk, expected.unwrap_or_default(), "{name}");
            assert!(identities.is_valid(), "{name}");
        }
    }

    #[test]
    fn disk_without_a_volume_at_the_change_gets_a_new_id() {
        let mut identities = DiskIdentities::default();
        let mut disk = floppy_with_files();
        insert(&mut identities, &mut disk);
        let reference = identities.reference(DRIVE_INDEX);
        identities.disk_left(DRIVE_INDEX, None);
        insert(&mut identities, &mut disk);
        assert_ne!(identities.reference(DRIVE_INDEX), reference);
    }

    #[test]
    fn remembered_disks_stay_within_their_limit() {
        let mut identities = DiskIdentities::default();
        let mut disk = floppy_with_files();
        for index in 0..=REMEMBERED_DISK_LIMIT {
            disk.data[0x100] = index as u8;
            let volume = insert(&mut identities, &mut disk);
            identities.disk_left(DRIVE_INDEX, Some(&volume));
        }
        assert_eq!(identities.remembered.len(), REMEMBERED_DISK_LIMIT);
        assert!(identities.is_valid());
    }

    #[test]
    fn restored_ids_and_drives_are_in_range() {
        let changes: [fn(&mut DiskIdentities); 6] = [
            |identities| identities.current.truncate(1),
            |identities| identities.current[0] = 9,
            |identities| identities.open_files.truncate(1),
            |identities| identities.unchecked_directories = 1 << 26,
            |identities| {
                identities.remembered.push(RememberedDisk {
                    reference: DiskReference {
                        drive_index: 26,
                        disk_id: 0,
                    },
                    fingerprint: [0; 32],
                })
            },
            |identities| {
                identities.remembered = vec![
                    RememberedDisk {
                        reference: DiskReference {
                            drive_index: 0,
                            disk_id: 0,
                        },
                        fingerprint: [0; 32],
                    };
                    REMEMBERED_DISK_LIMIT + 1
                ]
            },
        ];
        assert!(DiskIdentities::default().is_valid());
        for (index, change) in changes.into_iter().enumerate() {
            let mut identities = DiskIdentities::default();
            change(&mut identities);
            assert!(!identities.is_valid(), "change {index}");
        }
    }
}
