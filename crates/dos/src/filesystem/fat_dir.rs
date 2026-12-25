//! Directory entry parsing, creation, 8.3 name handling.

use common::{is_shift_jis_lead_byte, is_shift_jis_trail_byte};

use crate::{DiskIo, filesystem::fat::FatVolume};

pub(crate) const DIR_ENTRY_SIZE: usize = 32;

/// Offset of the reserved bytes in a directory entry.
const RESERVED_OFFSET: usize = 12;

/// Length of the reserved bytes of a directory entry.
pub(crate) const RESERVED_LENGTH: usize = 10;

/// Offset of the extension in a directory entry.
const EXTENSION_OFFSET: usize = 8;

/// Offset of the time field in a directory entry, the first byte after
/// the reserved bytes.
const TIME_OFFSET: usize = 22;

/// Length of the 8.3 name of a directory entry.
const FCB_NAME_LENGTH: usize = 11;

/// First byte of the name of a deleted entry.
const DELETED_ENTRY_MARKER: u8 = 0xE5;

/// Stored first byte of a name that starts with the byte `E5h`.
const ESCAPED_DELETED_MARKER: u8 = 0x05;

pub(crate) const ATTR_READ_ONLY: u8 = 0x01;
pub(crate) const ATTR_HIDDEN: u8 = 0x02;
pub(crate) const ATTR_SYSTEM: u8 = 0x04;
pub(crate) const ATTR_VOLUME_ID: u8 = 0x08;
pub(crate) const ATTR_DIRECTORY: u8 = 0x10;
pub(crate) const ATTR_ARCHIVE: u8 = 0x20;

/// A parsed directory entry with its on-disk location.
#[derive(Debug, Clone)]
pub(crate) struct DirEntry {
    /// 8.3 name. A name that starts with `E5h` holds `E5h` here and `05h`
    /// on disk.
    pub name: [u8; 11],
    pub attribute: u8,
    /// Bytes 12 to 21: the Human68k name continuation or the creation time
    /// fields of later DOS versions.
    pub reserved: [u8; RESERVED_LENGTH],
    pub time: u16,
    pub date: u16,
    pub start_cluster: u16,
    pub file_size: u32,
    /// Absolute sector containing this entry.
    pub dir_sector: u32,
    /// Byte offset of this entry within the sector.
    pub dir_offset: u16,
}

state_struct_codec!(DirEntry {
    name,
    attribute,
    reserved,
    time,
    date,
    start_cluster,
    file_size,
    dir_sector,
    dir_offset,
});

impl DirEntry {
    /// Serializes the entry back to a 32-byte buffer. A first name byte
    /// `E5h` is stored as `05h`.
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut buf = [0u8; 32];
        buf[..FCB_NAME_LENGTH].copy_from_slice(&self.name);
        if buf[0] == DELETED_ENTRY_MARKER {
            buf[0] = ESCAPED_DELETED_MARKER;
        }
        buf[11] = self.attribute;
        buf[RESERVED_OFFSET..RESERVED_OFFSET + RESERVED_LENGTH].copy_from_slice(&self.reserved);
        let time_bytes = self.time.to_le_bytes();
        buf[TIME_OFFSET] = time_bytes[0];
        buf[TIME_OFFSET + 1] = time_bytes[1];
        let date_bytes = self.date.to_le_bytes();
        buf[24] = date_bytes[0];
        buf[25] = date_bytes[1];
        let cluster_bytes = self.start_cluster.to_le_bytes();
        buf[26] = cluster_bytes[0];
        buf[27] = cluster_bytes[1];
        let size_bytes = self.file_size.to_le_bytes();
        buf[28] = size_bytes[0];
        buf[29] = size_bytes[1];
        buf[30] = size_bytes[2];
        buf[31] = size_bytes[3];
        buf
    }

    /// Returns the display name of a Human68k entry: the base, the name
    /// continuation, a dot and the extension.
    pub fn human68k_display_name(&self) -> Vec<u8> {
        let mut result = self.name[..EXTENSION_OFFSET].to_vec();
        result.extend_from_slice(human68k_name_continuation(&self.reserved));
        let base_end = result
            .iter()
            .rposition(|&byte| byte != b' ')
            .map_or(0, |position| position + 1);
        result.truncate(base_end);

        let extension = &self.name[EXTENSION_OFFSET..];
        let extension_end = extension
            .iter()
            .rposition(|&byte| byte != b' ')
            .map_or(0, |position| position + 1);
        if extension_end > 0 {
            result.push(b'.');
            result.extend_from_slice(&extension[..extension_end]);
        }
        result
    }
}

/// Parses a 32-byte directory entry. Returns None for deleted (0xE5) or
/// end-of-directory (0x00) markers. A stored first byte `05h` becomes
/// `E5h`. On a Human68k volume the name also passes with the 18-byte name
/// of base and continuation.
pub(crate) fn parse_entry(
    data: &[u8],
    sector: u32,
    offset: u16,
    human68k: bool,
) -> Option<DirEntry> {
    if data.len() < 32 {
        return None;
    }
    let first_byte = data[0];
    if first_byte == 0x00 || first_byte == DELETED_ENTRY_MARKER {
        return None;
    }
    let mut name: [u8; FCB_NAME_LENGTH] = data[..FCB_NAME_LENGTH].try_into().unwrap();
    if name[0] == ESCAPED_DELETED_MARKER {
        name[0] = DELETED_ENTRY_MARKER;
    }
    let attribute = data[11];
    if attribute & 0xC0 != 0 || attribute == 0x0F {
        return None;
    }
    let reserved: [u8; RESERVED_LENGTH] = data[RESERVED_OFFSET..RESERVED_OFFSET + RESERVED_LENGTH]
        .try_into()
        .unwrap();
    let name_is_valid =
        is_valid_fcb_name(&name) || (human68k && is_valid_human68k_name(&name, &reserved));
    if !name_is_valid {
        return None;
    }
    Some(DirEntry {
        name,
        attribute,
        reserved,
        time: u16::from_le_bytes([data[TIME_OFFSET], data[TIME_OFFSET + 1]]),
        date: u16::from_le_bytes([data[24], data[25]]),
        start_cluster: u16::from_le_bytes([data[26], data[27]]),
        file_size: u32::from_le_bytes([data[28], data[29], data[30], data[31]]),
        dir_sector: sector,
        dir_offset: offset,
    })
}

fn is_valid_fcb_name(name: &[u8]) -> bool {
    is_valid_entry_name(name, &[])
}

/// Checks the 18.3 name of a Human68k entry: the base with the name
/// continuation up to its first zero byte, and the extension.
fn is_valid_human68k_name(name: &[u8], reserved: &[u8; RESERVED_LENGTH]) -> bool {
    is_valid_entry_name(name, human68k_name_continuation(reserved))
}

/// Checks an 8.3 name whose base continues with `continuation`.
fn is_valid_entry_name(name: &[u8], continuation: &[u8]) -> bool {
    if name.len() != FCB_NAME_LENGTH || continuation.len() > RESERVED_LENGTH {
        return false;
    }
    if name == b".          " || name == b"..         " {
        return true;
    }
    if name[0] == b' ' {
        return false;
    }

    let base_length = EXTENSION_OFFSET + continuation.len();
    let mut base = [0u8; EXTENSION_OFFSET + RESERVED_LENGTH];
    base[..EXTENSION_OFFSET].copy_from_slice(&name[..EXTENSION_OFFSET]);
    base[EXTENSION_OFFSET..base_length].copy_from_slice(continuation);
    is_valid_fcb_field(&base[..base_length]) && is_valid_fcb_field(&name[EXTENSION_OFFSET..])
}

/// Returns the Human68k name continuation: the reserved bytes up to the
/// first zero byte.
fn human68k_name_continuation(reserved: &[u8; RESERVED_LENGTH]) -> &[u8] {
    let end = reserved
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(RESERVED_LENGTH);
    &reserved[..end]
}

/// Checks one field of an 8.3 name. The field holds ASCII bytes from 20h up
/// without the reserved name characters, half-width katakana and complete
/// Shift-JIS characters. Trailing spaces pad the field and a space inside the
/// field is part of the name.
fn is_valid_fcb_field(field: &[u8]) -> bool {
    let end = field
        .iter()
        .rposition(|&byte| byte != b' ')
        .map_or(0, |index| index + 1);
    let mut index = 0;
    while index < end {
        let byte = field[index];
        if byte < b' ' || is_invalid_ascii_name_byte(byte) {
            return false;
        }
        if is_shift_jis_lead_byte(byte) {
            if index + 1 >= end || !is_shift_jis_trail_byte(field[index + 1]) {
                return false;
            }
            index += 2;
        } else if byte >= 0x80 && !(0xA1..=0xDF).contains(&byte) {
            return false;
        } else {
            index += 1;
        }
    }
    true
}

fn is_invalid_ascii_name_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'"' | b'*'
            | b'+'
            | b','
            | b'.'
            | b'/'
            | b':'
            | b';'
            | b'<'
            | b'='
            | b'>'
            | b'?'
            | b'['
            | b'\\'
            | b']'
            | b'|'
    )
}

/// Converts a display filename (e.g. "FILE.TXT") to 8.3 FCB format (11 bytes, space-padded).
pub(crate) fn name_to_fcb(name: &[u8]) -> [u8; 11] {
    let mut fcb = [b' '; 11];

    // Handle special wildcard names
    if name == b"*.*" || name == b"*" {
        return [b'?'; 11];
    }

    let mut src = 0;
    let mut dst = 0;
    let name_upper: Vec<u8> = name.iter().map(|b| b.to_ascii_uppercase()).collect();

    // Copy base name (up to 8 chars, stop at '.')
    while src < name_upper.len() && dst < 8 {
        if name_upper[src] == b'.' {
            break;
        }
        if name_upper[src] == b'*' {
            while dst < 8 {
                fcb[dst] = b'?';
                dst += 1;
            }
            break;
        }
        fcb[dst] = name_upper[src];
        src += 1;
        dst += 1;
    }

    // Skip to extension
    while src < name_upper.len() && name_upper[src] != b'.' {
        src += 1;
    }
    if src < name_upper.len() && name_upper[src] == b'.' {
        src += 1;
    }

    // Copy extension (up to 3 chars)
    dst = 8;
    while src < name_upper.len() && dst < 11 {
        if name_upper[src] == b'*' {
            while dst < 11 {
                fcb[dst] = b'?';
                dst += 1;
            }
            break;
        }
        fcb[dst] = name_upper[src];
        src += 1;
        dst += 1;
    }

    fcb
}

/// Converts an FCB-format filename to a display name (e.g. "FILE.TXT").
pub(crate) fn fcb_to_display_name(fcb: &[u8; 11]) -> Vec<u8> {
    let mut result = Vec::with_capacity(13);

    // Base name (trim trailing spaces)
    let base_end = fcb[..8]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |p| p + 1);
    result.extend_from_slice(&fcb[..base_end]);

    // Extension (trim trailing spaces)
    let ext_end = fcb[8..11]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |p| p + 1);
    if ext_end > 0 {
        result.push(b'.');
        result.extend_from_slice(&fcb[8..8 + ext_end]);
    }

    result
}

/// Returns true if the FCB name matches the pattern (with '?' wildcards).
pub(crate) fn matches_pattern(name: &[u8; 11], pattern: &[u8; 11]) -> bool {
    for i in 0..11 {
        if pattern[i] != b'?' && pattern[i] != name[i] {
            return false;
        }
    }
    true
}

/// Searches a directory for an entry with the exact FCB name.
/// `dir_cluster` == 0 means root directory.
pub(crate) fn find_entry(
    vol: &FatVolume,
    dir_cluster: u16,
    name: &[u8; 11],
    disk: &mut dyn DiskIo,
) -> Result<Option<DirEntry>, u16> {
    for_each_entry(vol, dir_cluster, disk, |entry| {
        if entry.name == *name {
            return IterAction::Return(entry);
        }
        IterAction::Continue
    })
}

/// Searches a directory for the next entry matching the pattern (with wildcards)
/// and attribute mask, starting at `start_index`.
/// Returns the entry and the next index to resume from. The search ends in
/// front of the entry 65535, whose next index does not fit into 16 bits.
pub(crate) fn find_matching(
    vol: &FatVolume,
    dir_cluster: u16,
    pattern: &[u8; 11],
    attr_mask: u8,
    start_index: u16,
    disk: &mut dyn DiskIo,
) -> Result<Option<(DirEntry, u16)>, u16> {
    let mut current_index = 0u16;
    let result = for_each_entry(vol, dir_cluster, disk, |entry| {
        let index = current_index;
        let Some(next_index) = index.checked_add(1) else {
            return IterAction::End;
        };
        current_index = next_index;
        if index < start_index {
            return IterAction::Continue;
        }

        // Skip volume labels unless specifically requested
        if entry.attribute & ATTR_VOLUME_ID != 0 && attr_mask & ATTR_VOLUME_ID == 0 {
            return IterAction::Continue;
        }
        // A search for volume labels alone finds nothing else
        if attr_mask == ATTR_VOLUME_ID && entry.attribute & ATTR_VOLUME_ID == 0 {
            return IterAction::Continue;
        }

        // Hidden/system/directory entries only shown if attr_mask includes them
        if entry.attribute & ATTR_HIDDEN != 0 && attr_mask & ATTR_HIDDEN == 0 {
            return IterAction::Continue;
        }
        if entry.attribute & ATTR_SYSTEM != 0 && attr_mask & ATTR_SYSTEM == 0 {
            return IterAction::Continue;
        }
        if entry.attribute & ATTR_DIRECTORY != 0 && attr_mask & ATTR_DIRECTORY == 0 {
            return IterAction::Continue;
        }

        if matches_pattern(&entry.name, pattern) {
            return IterAction::Return(entry);
        }
        IterAction::Continue
    })?;

    Ok(result.map(|entry| (entry, current_index)))
}

/// Creates a new directory entry in the given directory.
/// Finds the first free slot (0x00 or 0xE5) and writes the entry.
pub(crate) fn create_entry(
    vol: &mut FatVolume,
    dir_cluster: u16,
    entry: &DirEntry,
    disk: &mut dyn DiskIo,
) -> Result<DirEntry, u16> {
    let sector_size = vol.bpb.bytes_per_sector as usize;
    let entries_per_sector = sector_size / DIR_ENTRY_SIZE;

    let sectors = dir_sectors(vol, dir_cluster, disk)?;
    for abs_sector in &sectors {
        let sector_data = vol.read_sector_abs(*abs_sector, disk)?;
        for i in 0..entries_per_sector {
            let offset = i * DIR_ENTRY_SIZE;
            let first_byte = sector_data[offset];
            if first_byte == 0x00 || first_byte == 0xE5 {
                let mut new_sector = sector_data;
                let entry_bytes = entry.to_bytes();
                new_sector[offset..offset + DIR_ENTRY_SIZE].copy_from_slice(&entry_bytes);
                vol.write_sector_abs(*abs_sector, &new_sector, disk)?;
                let mut created = entry.clone();
                created.dir_sector = *abs_sector;
                created.dir_offset = offset as u16;
                return Ok(created);
            }
        }
    }

    if dir_cluster == 0 {
        return Err(0x0005);
    }

    let mut last_cluster = dir_cluster;
    while let Some(next_cluster) = vol.next_cluster(last_cluster) {
        last_cluster = next_cluster;
    }

    let mut cluster_data = vec![0u8; vol.bpb.cluster_size() as usize];
    cluster_data[..DIR_ENTRY_SIZE].copy_from_slice(&entry.to_bytes());
    let new_cluster = vol
        .append_cluster(last_cluster, &cluster_data, disk)?
        .ok_or(0x0005u16)?;

    let mut created = entry.clone();
    created.dir_sector = vol.cluster_to_lba(new_cluster);
    created.dir_offset = 0;
    Ok(created)
}

/// Returns the byte range of a directory entry in its sector.
fn entry_range(entry: &DirEntry) -> std::ops::Range<usize> {
    let offset = usize::from(entry.dir_offset);
    offset..offset + DIR_ENTRY_SIZE
}

/// Changes the stored bytes of a directory entry on disk. An entry outside
/// its sector fails with `0x001F`.
fn change_stored_entry(
    vol: &FatVolume,
    entry: &DirEntry,
    disk: &mut dyn DiskIo,
    change: impl FnOnce(&mut [u8]),
) -> Result<(), u16> {
    let mut sector_data = vol.read_sector_abs(entry.dir_sector, disk)?;
    let stored = sector_data.get_mut(entry_range(entry)).ok_or(0x001Fu16)?;
    change(stored);
    vol.write_sector_abs(entry.dir_sector, &sector_data, disk)
}

/// Returns true when the volume holds a directory entry at its stored
/// location with the same name, time, date, start cluster and size.
pub(crate) fn holds_entry(vol: &FatVolume, entry: &DirEntry, disk: &mut dyn DiskIo) -> bool {
    let Ok(sector_data) = vol.read_sector_abs(entry.dir_sector, disk) else {
        return false;
    };
    sector_data
        .get(entry_range(entry))
        .and_then(|data| parse_entry(data, entry.dir_sector, entry.dir_offset, vol.is_human68k()))
        .is_some_and(|stored| {
            stored.name == entry.name
                && stored.time == entry.time
                && stored.date == entry.date
                && stored.start_cluster == entry.start_cluster
                && stored.file_size == entry.file_size
        })
}

/// Updates an existing directory entry on disk at its stored location.
/// Writes bytes 0 to 11 and 22 to 31 and keeps the reserved bytes 12 to 21
/// of the entry on disk.
pub(crate) fn update_entry(
    vol: &FatVolume,
    entry: &DirEntry,
    disk: &mut dyn DiskIo,
) -> Result<(), u16> {
    let entry_bytes = entry.to_bytes();
    change_stored_entry(vol, entry, disk, |stored| {
        stored[..RESERVED_OFFSET].copy_from_slice(&entry_bytes[..RESERVED_OFFSET]);
        stored[TIME_OFFSET..].copy_from_slice(&entry_bytes[TIME_OFFSET..]);
    })
}

/// Writes all 32 bytes of an existing directory entry at its stored
/// location, the reserved bytes included.
pub(crate) fn write_entry(
    vol: &FatVolume,
    entry: &DirEntry,
    disk: &mut dyn DiskIo,
) -> Result<(), u16> {
    change_stored_entry(vol, entry, disk, |stored| {
        stored.copy_from_slice(&entry.to_bytes());
    })
}

/// Marks a directory entry as deleted (sets first byte to 0xE5).
pub(crate) fn delete_entry(
    vol: &FatVolume,
    entry: &DirEntry,
    disk: &mut dyn DiskIo,
) -> Result<(), u16> {
    change_stored_entry(vol, entry, disk, |stored| {
        stored[0] = DELETED_ENTRY_MARKER;
    })
}

/// The reaction to an entry of a directory.
enum IterAction {
    /// Goes on with the next entry.
    Continue,
    /// Ends the walk with this entry.
    Return(DirEntry),
    /// Ends the walk without an entry.
    End,
}

/// Iterates over all valid entries in a directory, calling the callback for each.
fn for_each_entry(
    vol: &FatVolume,
    dir_cluster: u16,
    disk: &mut dyn DiskIo,
    mut callback: impl FnMut(DirEntry) -> IterAction,
) -> Result<Option<DirEntry>, u16> {
    let sector_size = vol.bpb.bytes_per_sector as usize;
    let entries_per_sector = sector_size / DIR_ENTRY_SIZE;

    let sectors = dir_sectors(vol, dir_cluster, disk)?;
    for abs_sector in &sectors {
        let sector_data = vol.read_sector_abs(*abs_sector, disk)?;
        for i in 0..entries_per_sector {
            let offset = i * DIR_ENTRY_SIZE;
            let first_byte = sector_data[offset];
            if first_byte == 0x00 {
                return Ok(None);
            }
            if first_byte == 0xE5 {
                continue;
            }
            if let Some(entry) = parse_entry(
                &sector_data[offset..offset + DIR_ENTRY_SIZE],
                *abs_sector,
                offset as u16,
                vol.is_human68k(),
            ) {
                match callback(entry) {
                    IterAction::Continue => {}
                    IterAction::Return(e) => return Ok(Some(e)),
                    IterAction::End => return Ok(None),
                }
            }
        }
    }
    Ok(None)
}

/// Collects the physical LBAs for each BPB logical sector in a directory.
/// Root directory (dir_cluster == 0) uses fixed sectors; subdirectories follow cluster chain.
/// Each returned LBA points to the start of one BPB logical sector
/// (which may span multiple physical sectors when sector_ratio > 1).
/// A chain with a cluster outside the data area or with more clusters than
/// the volume holds fails with `0x001F`.
fn dir_sectors(vol: &FatVolume, dir_cluster: u16, disk: &mut dyn DiskIo) -> Result<Vec<u32>, u16> {
    let _ = disk;
    let ratio = vol.sector_ratio();
    if dir_cluster == 0 {
        let start = vol.root_dir_lba();
        let count = vol.root_dir_sectors();
        Ok((0..count).map(|i| start + i * ratio).collect())
    } else {
        if !vol.is_data_cluster(dir_cluster) {
            return Err(0x001F);
        }
        let mut sectors = Vec::new();
        let spc = vol.bpb.sectors_per_cluster as u32;
        let mut cluster = dir_cluster;
        let mut cluster_count = 0u32;
        loop {
            cluster_count += 1;
            if cluster_count > vol.data_cluster_count {
                return Err(0x001F);
            }
            let base = vol.cluster_to_lba(cluster);
            for i in 0..spc {
                sectors.push(base + i * ratio);
            }
            match vol.next_chain_cluster(cluster)? {
                Some(next) => cluster = next,
                None => break,
            }
        }
        Ok(sectors)
    }
}

/// Creates a new subdirectory under `parent_cluster`. Allocates a fresh cluster,
/// zeroes it, writes `.` and `..` entries, and links the directory entry into
/// the parent. Flushes the FAT on success; rolls back the cluster allocation
/// on failure. `parent_cluster == 0` means the root directory.
pub(crate) fn create_subdirectory(
    vol: &mut FatVolume,
    parent_cluster: u16,
    fcb_name: [u8; 11],
    time: u16,
    date: u16,
    disk: &mut dyn DiskIo,
) -> Result<DirEntry, u16> {
    if find_entry(vol, parent_cluster, &fcb_name, disk)?.is_some() {
        return Err(0x0005);
    }

    let zeros = vec![0u8; vol.bpb.cluster_size() as usize];
    let new_cluster = vol.append_cluster(0, &zeros, disk)?.ok_or(0x0005u16)?;

    let dot_entry = DirEntry {
        name: *b".          ",
        attribute: ATTR_DIRECTORY,
        reserved: [0; RESERVED_LENGTH],
        time,
        date,
        start_cluster: new_cluster,
        file_size: 0,
        dir_sector: 0,
        dir_offset: 0,
    };
    if let Err(error) = create_entry(vol, new_cluster, &dot_entry, disk) {
        vol.free_chain(new_cluster);
        let _ = vol.flush_fat(disk);
        return Err(error);
    }

    let dotdot_entry = DirEntry {
        name: *b"..         ",
        attribute: ATTR_DIRECTORY,
        reserved: [0; RESERVED_LENGTH],
        time,
        date,
        start_cluster: parent_cluster,
        file_size: 0,
        dir_sector: 0,
        dir_offset: 0,
    };
    if let Err(error) = create_entry(vol, new_cluster, &dotdot_entry, disk) {
        vol.free_chain(new_cluster);
        let _ = vol.flush_fat(disk);
        return Err(error);
    }

    let dir_entry = DirEntry {
        name: fcb_name,
        attribute: ATTR_DIRECTORY,
        reserved: [0; RESERVED_LENGTH],
        time,
        date,
        start_cluster: new_cluster,
        file_size: 0,
        dir_sector: 0,
        dir_offset: 0,
    };
    let created = match create_entry(vol, parent_cluster, &dir_entry, disk) {
        Ok(entry) => entry,
        Err(error) => {
            vol.free_chain(new_cluster);
            let _ = vol.flush_fat(disk);
            return Err(error);
        }
    };

    vol.flush_fat(disk).map_err(|_| 0x001Fu16)?;
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drive_map::{BpbSource, DriveGeometry, pc98},
        filesystem::fat_bpb::Bpb,
        test_support::{
            FLOPPY_2HD_DEVICE_ID, FLOPPY_2HD_ROOT_SECTOR, MockDisk, directory_entry_bytes,
            formatted_2hd_floppy, human68k_2hd_boot_sector, pc98_2hd_boot_sector,
            set_2hd_fat_entries, set_fat12_entry, store_directory_entry,
        },
    };

    /// FAT12 entry of a reserved cluster value: no data cluster and no end-of-chain marker.
    const RESERVED_FAT12_ENTRY: u16 = 0x0FF0;

    #[test]
    fn entry_outside_its_sector_fails_without_a_write() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let stored = directory_entry_bytes(b"FILE    TXT", ATTR_ARCHIVE, &[], 0, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &stored);
        let vol = mount(&mut disk);
        let entry = find_entry(&vol, 0, b"FILE    TXT", &mut disk)
            .unwrap()
            .unwrap();
        let image = disk.data.clone();
        for dir_offset in [1008, 1024, u16::MAX] {
            let entry = DirEntry {
                dir_offset,
                ..entry.clone()
            };
            assert!(!holds_entry(&vol, &entry, &mut disk), "{dir_offset}");
            for change in [update_entry, write_entry, delete_entry] {
                assert_eq!(change(&vol, &entry, &mut disk), Err(0x001F), "{dir_offset}");
            }
        }
        assert!(disk.data == image);
    }

    #[test]
    fn dir_sectors_rejects_a_self_looping_chain() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        set_2hd_fat_entries(&mut disk, [2], 2);
        let vol = mount(&mut disk);
        assert_eq!(dir_sectors(&vol, 2, &mut disk), Err(0x001F));
    }

    #[test]
    fn dir_sectors_rejects_a_chain_that_leaves_the_data_area() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        set_2hd_fat_entries(&mut disk, [2], RESERVED_FAT12_ENTRY);
        let vol = mount(&mut disk);
        assert_eq!(dir_sectors(&vol, 2, &mut disk), Err(0x001F));

        set_2hd_fat_entries(&mut disk, [2], 0x0FFF);
        let vol = mount(&mut disk);
        assert_eq!(
            dir_sectors(&vol, 2, &mut disk).map(|sectors| sectors.len()),
            Ok(1)
        );
        assert_eq!(dir_sectors(&vol, 1300, &mut disk), Err(0x001F));
    }

    /// Name of `ﾊﾟﾀｰﾝ一覧.X`: the lead byte of `覧` ends the base.
    const SPANNING_NAME: &[u8; 11] = b"\xCA\xDF\xC0\xB0\xDD\x88\xEA\x97X  ";

    /// Name continuation of `ﾊﾟﾀｰﾝ一覧.X`: the trail byte of `覧`.
    const SPANNING_CONTINUATION: &[u8] = &[0x97];

    fn mount(disk: &mut MockDisk) -> FatVolume {
        FatVolume::mount(FLOPPY_2HD_DEVICE_ID, 0, &pc98::floppy_2hd_geometry(), disk).unwrap()
    }

    fn raw_entry(name: [u8; 11], attribute: u8) -> [u8; 32] {
        let mut data = [0u8; 32];
        data[..11].copy_from_slice(&name);
        data[11] = attribute;
        data
    }

    #[test]
    fn a_search_ends_at_the_last_index() {
        const DEVICE_ID: u8 = 0x80;
        const LAST_CLUSTER: u16 = 34;
        let bpb = Bpb {
            bytes_per_sector: 1024,
            sectors_per_cluster: 64,
            reserved_sectors: 1,
            num_fats: 1,
            root_entry_count: 32,
            total_sectors_16: 3 + (LAST_CLUSTER - 1) * 64,
            media_descriptor: 0xF8,
            sectors_per_fat: 1,
            total_sectors_32: 0,
        };
        let mut disk = MockDisk::new(DEVICE_ID, 1024, 8, 2, bpb.total_sectors());
        let mut fat = vec![0; 1024];
        for cluster in 2..LAST_CLUSTER {
            set_fat12_entry(&mut fat, cluster, cluster + 1);
        }
        set_fat12_entry(&mut fat, LAST_CLUSTER, 0x0FFF);
        disk.write_sector(1, &fat);
        let sector = raw_entry(*b"A          ", ATTR_ARCHIVE).repeat(32);
        for data_sector in bpb.first_data_sector()..bpb.total_sectors() {
            disk.write_sector(data_sector, &sector);
        }
        let geometry = DriveGeometry::new(BpbSource::Default, bpb);
        let volume = FatVolume::mount(DEVICE_ID, 0, &geometry, &mut disk).unwrap();
        let mut next_index = |pattern: &[u8; 11], start_index| {
            find_matching(&volume, 2, pattern, 0, start_index, &mut disk)
                .unwrap()
                .map(|(_, next_index)| next_index)
        };
        assert_eq!(next_index(b"???????????", 0), Some(1));
        assert_eq!(next_index(b"???????????", 65_534), Some(65_535));
        assert_eq!(next_index(b"???????????", 65_535), None);
        assert_eq!(next_index(b"B          ", 0), None);
    }

    #[test]
    fn parse_entry_accepts_dot_directory_entries() {
        assert!(parse_entry(&raw_entry(*b".          ", ATTR_DIRECTORY), 0, 0, false).is_some());
        assert!(parse_entry(&raw_entry(*b"..         ", ATTR_DIRECTORY), 0, 0, false).is_some());
    }

    #[test]
    fn parse_entry_rejects_invalid_attribute_bits() {
        assert!(parse_entry(&raw_entry(*b"FILE    TXT", 0x40), 0, 0, false).is_none());
        assert!(parse_entry(&raw_entry(*b"LONGNAMEEXT", 0x0F), 0, 0, false).is_none());
    }

    #[test]
    fn parse_entry_rejects_invalid_fcb_names() {
        assert!(parse_entry(&raw_entry(*b" FILE   TXT", ATTR_ARCHIVE), 0, 0, false).is_none());
        assert!(parse_entry(&raw_entry(*b"BAD.NAMEEXT", ATTR_ARCHIVE), 0, 0, false).is_none());

        let mut shift_jis_name = *b"        TXT";
        shift_jis_name[0] = 0x82;
        assert!(parse_entry(&raw_entry(shift_jis_name, ATTR_ARCHIVE), 0, 0, false).is_none());
    }

    #[test]
    fn parse_entry_accepts_a_space_inside_the_name() {
        let entry = parse_entry(&raw_entry(*b"ED2-98 DSK5", 0x27), 0, 0, false).unwrap();
        assert_eq!(&entry.name, b"ED2-98 DSK5");
        assert!(parse_entry(&raw_entry(*b"A B     T X", ATTR_ARCHIVE), 0, 0, false).is_some());
        assert!(parse_entry(&raw_entry(*b"A\x01B     TXT", ATTR_ARCHIVE), 0, 0, false).is_none());
    }

    #[test]
    fn parse_entry_and_to_bytes_keep_the_reserved_bytes() {
        let raw = directory_entry_bytes(b"LONGNAMEX  ", ATTR_ARCHIVE, b"1Abcdefghi", 0x0123, 4567);
        let mut data = raw;
        data[22..26].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        let entry = parse_entry(&data, 5, 0, false).unwrap();
        assert_eq!(&entry.reserved, b"1Abcdefghi");
        assert_eq!(entry.to_bytes(), data);
    }

    #[test]
    fn update_entry_keeps_the_reserved_bytes_on_disk() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let reserved = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        let raw = directory_entry_bytes(b"FILE    TXT", ATTR_ARCHIVE, &reserved, 0, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 3, &raw);
        let volume = mount(&mut disk);

        let entry = DirEntry {
            name: *b"FILE    TXT",
            attribute: ATTR_READ_ONLY,
            reserved: [0; RESERVED_LENGTH],
            time: 0x1111,
            date: 0x2222,
            start_cluster: 7,
            file_size: 1000,
            dir_sector: FLOPPY_2HD_ROOT_SECTOR,
            dir_offset: 3 * DIR_ENTRY_SIZE as u16,
        };
        update_entry(&volume, &entry, &mut disk).unwrap();

        let stored = &disk.sector(FLOPPY_2HD_ROOT_SECTOR)[96..128];
        assert_eq!(stored[11], ATTR_READ_ONLY);
        assert_eq!(&stored[12..22], &reserved);
        let mut expected = entry.to_bytes();
        expected[12..22].copy_from_slice(&reserved);
        assert_eq!(stored, expected);
    }

    #[test]
    fn human68k_volume_parses_a_character_across_base_and_continuation() {
        let raw = directory_entry_bytes(SPANNING_NAME, ATTR_ARCHIVE, SPANNING_CONTINUATION, 2, 1);

        let mut disk = formatted_2hd_floppy(&human68k_2hd_boot_sector());
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &raw);
        let volume = mount(&mut disk);
        assert!(volume.is_human68k());
        let entry = find_entry(&volume, 0, SPANNING_NAME, &mut disk)
            .unwrap()
            .unwrap();
        assert_eq!(
            entry.human68k_display_name(),
            b"\xCA\xDF\xC0\xB0\xDD\x88\xEA\x97\x97.X"
        );

        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &raw);
        let volume = mount(&mut disk);
        assert!(!volume.is_human68k());
        assert!(
            find_entry(&volume, 0, SPANNING_NAME, &mut disk)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn human68k_display_name_joins_base_continuation_and_extension() {
        let raw = directory_entry_bytes(b"LONGNAMEX  ", ATTR_ARCHIVE, b"1a", 0, 0);
        let entry = parse_entry(&raw, 0, 0, true).unwrap();
        assert_eq!(entry.human68k_display_name(), b"LONGNAME1a.X");

        let raw = directory_entry_bytes(b"SHORT      ", ATTR_DIRECTORY, &[], 0, 0);
        let entry = parse_entry(&raw, 0, 0, true).unwrap();
        assert_eq!(entry.human68k_display_name(), b"SHORT");
    }

    #[test]
    fn human68k_name_check_rejects_a_lone_lead_byte() {
        let raw = directory_entry_bytes(SPANNING_NAME, ATTR_ARCHIVE, &[], 0, 0);
        assert!(parse_entry(&raw, 0, 0, true).is_none());
    }

    /// Name of a file whose first character has the lead byte `E5h`.
    const E5_LEAD_NAME: &[u8; 11] = b"\xE5\xA0      TXT";

    #[test]
    fn stored_first_byte_05_reads_as_e5() {
        let mut raw = directory_entry_bytes(E5_LEAD_NAME, ATTR_ARCHIVE, &[], 0, 0);
        raw[0] = ESCAPED_DELETED_MARKER;

        let entry = parse_entry(&raw, 0, 0, false).unwrap();
        assert_eq!(&entry.name, E5_LEAD_NAME);
        assert_eq!(entry.to_bytes(), raw);
        assert_eq!(fcb_to_display_name(&entry.name), b"\xE5\xA0.TXT");
        assert_eq!(entry.human68k_display_name(), b"\xE5\xA0.TXT");

        let human68k_entry = parse_entry(&raw, 0, 0, true).unwrap();
        assert_eq!(&human68k_entry.name, E5_LEAD_NAME);
    }

    #[test]
    fn create_entry_stores_a_first_byte_e5_as_05() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let mut volume = mount(&mut disk);
        let entry = DirEntry {
            name: *E5_LEAD_NAME,
            attribute: ATTR_ARCHIVE,
            reserved: [0; RESERVED_LENGTH],
            time: 0,
            date: 0,
            start_cluster: 0,
            file_size: 0,
            dir_sector: 0,
            dir_offset: 0,
        };
        create_entry(&mut volume, 0, &entry, &mut disk).unwrap();

        let stored = &disk.sector(FLOPPY_2HD_ROOT_SECTOR)[..DIR_ENTRY_SIZE];
        assert_eq!(stored[0], ESCAPED_DELETED_MARKER);
        assert_eq!(&stored[1..FCB_NAME_LENGTH], &E5_LEAD_NAME[1..]);
        let found = find_entry(&volume, 0, E5_LEAD_NAME, &mut disk)
            .unwrap()
            .unwrap();
        assert_eq!(found.dir_offset, 0);
    }

    #[test]
    fn human68k_volume_accepts_an_8_3_name_with_a_continuation_it_cannot_join() {
        let raw = directory_entry_bytes(b"AB      X  ", ATTR_ARCHIVE, b"c*", 0, 0);
        let mut reserved = [0u8; RESERVED_LENGTH];
        reserved[..2].copy_from_slice(b"c*");
        assert!(!is_valid_human68k_name(b"AB      X  ", &reserved));
        assert!(is_valid_fcb_name(b"AB      X  "));
        assert!(parse_entry(&raw, 0, 0, true).is_some());
        assert!(parse_entry(&raw, 0, 0, false).is_some());
    }

    #[test]
    fn write_entry_writes_the_reserved_bytes() {
        let mut disk = formatted_2hd_floppy(&human68k_2hd_boot_sector());
        let raw = directory_entry_bytes(b"LONGNAMEX  ", ATTR_ARCHIVE, b"1A", 0, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &raw);
        let volume = mount(&mut disk);
        let mut entry = find_entry(&volume, 0, b"LONGNAMEX  ", &mut disk)
            .unwrap()
            .unwrap();
        entry.reserved = [0; RESERVED_LENGTH];
        write_entry(&volume, &entry, &mut disk).unwrap();
        assert_eq!(
            &disk.sector(FLOPPY_2HD_ROOT_SECTOR)[..DIR_ENTRY_SIZE],
            entry.to_bytes()
        );
    }
}
