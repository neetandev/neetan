//! Drive trait, DiskIo trait, drive mapping, error types.

use common::is_shift_jis_lead_byte;

use crate::{
    DiskIo, DosState, DriveIo, MemoryAccess, disk_identity::DiskReference, dos,
    process::COMMAND_COM_STUB, tables,
};

pub mod fat;
pub mod fat_api;
pub mod fat_bpb;
pub(crate) mod fat_dir;
pub(crate) mod fat_file;
pub(crate) mod fat_partition;
pub(crate) mod iso9660;
pub(crate) mod mbr_partition;
pub mod towns_partition;
pub(crate) mod virtual_drive;

/// Open FAT file of a DOS handle with the values of its SFT entry.
#[derive(Debug, Clone)]
pub(crate) struct FatHandle {
    /// Disk that holds the file.
    pub disk: DiskReference,
    /// Directory entry with the changes that the handle made.
    pub entry: fat_dir::DirEntry,
    /// File position.
    pub position: u32,
}

#[derive(Debug, Clone, Copy)]
/// Deferred FAT write data owned by an open DOS handle.
pub(crate) struct PendingFatFile {
    pub drive_index: u8,
    pub dir_cluster: u16,
    pub name: [u8; 11],
    pub attribute: u8,
    pub time: u16,
    pub date: u16,
    pub start_cluster: u16,
    pub file_size: u32,
    pub position: u32,
}

state_struct_codec!(PendingFatFile {
    drive_index,
    dir_cluster,
    name,
    attribute,
    time,
    date,
    start_cluster,
    file_size,
    position,
});

#[derive(Debug, Clone)]
pub(crate) enum ReadDirectory {
    Fat(u16),
    Iso(iso9660::IsoDirectory),
}

impl save_state::StateEncode for ReadDirectory {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Fat(cluster) => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(cluster, output);
            }
            Self::Iso(directory) => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(directory, output);
            }
        }
    }
}

impl save_state::StateDecode for ReadDirectory {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Fat(save_state::StateDecode::decode_state(decoder)?)),
            1 => Ok(Self::Iso(save_state::StateDecode::decode_state(decoder)?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

#[derive(Debug, Clone)]
/// Parsed path for a pending file read.
pub(crate) struct ReadFilePath {
    pub drive_index: u8,
    pub directory: ReadDirectory,
    pub name: [u8; 11],
}

state_struct_codec!(ReadFilePath {
    drive_index,
    directory,
    name,
});

#[derive(Debug, Clone)]
/// Parsed path for a pending directory read.
pub(crate) struct ReadDirPath {
    pub drive_index: u8,
    pub directory: ReadDirectory,
}

state_struct_codec!(ReadDirPath {
    drive_index,
    directory,
});

#[derive(Debug, Clone)]
/// Filesystem-neutral directory entry returned to DOS services.
pub(crate) struct ReadDirEntry {
    pub name: [u8; 11],
    pub attribute: u8,
    pub time: u16,
    pub date: u16,
    pub file_size: u32,
    pub source: ReadDirEntrySource,
}

state_struct_codec!(ReadDirEntry {
    name,
    attribute,
    time,
    date,
    file_size,
    source,
});

#[derive(Debug, Clone)]
pub(crate) enum ReadDirEntrySource {
    Fat(fat_dir::DirEntry),
    Iso(iso9660::IsoDirEntry),
}

impl save_state::StateEncode for ReadDirEntrySource {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Fat(entry) => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(entry, output);
            }
            Self::Iso(entry) => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(entry, output);
            }
        }
    }
}

impl save_state::StateDecode for ReadDirEntrySource {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::Fat(save_state::StateDecode::decode_state(decoder)?)),
            1 => Ok(Self::Iso(save_state::StateDecode::decode_state(decoder)?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

impl ReadDirEntry {
    pub(crate) fn from_fat(entry: fat_dir::DirEntry) -> Self {
        Self {
            name: entry.name,
            attribute: entry.attribute,
            time: entry.time,
            date: entry.date,
            file_size: entry.file_size,
            source: ReadDirEntrySource::Fat(entry),
        }
    }

    pub(crate) fn from_iso(entry: iso9660::IsoDirEntry) -> Self {
        Self {
            name: entry.name,
            attribute: entry.attribute,
            time: entry.time,
            date: entry.date,
            file_size: entry.file_size,
            source: ReadDirEntrySource::Iso(entry),
        }
    }
}

pub(crate) fn find_read_entry(
    state: &DosState,
    path: &ReadFilePath,
    device: &mut dyn DriveIo,
) -> Result<Option<ReadDirEntry>, u16> {
    match &path.directory {
        ReadDirectory::Fat(dir_cluster) => {
            let volume = state.fat_volumes[path.drive_index as usize]
                .as_ref()
                .ok_or(0x000Fu16)?;
            let entry = fat_dir::find_entry(volume, *dir_cluster, &path.name, device)?;
            Ok(entry.map(ReadDirEntry::from_fat))
        }
        ReadDirectory::Iso(directory) => {
            let cdrom = state.drive_cdrom(path.drive_index, device);
            let volume = iso9660::IsoVolume::mount(&cdrom)?;
            let entry = iso9660::find_entry(&volume, directory, &path.name, &cdrom)?;
            Ok(entry.map(ReadDirEntry::from_iso))
        }
    }
}

pub(crate) fn find_matching_read_entry(
    state: &DosState,
    drive_index: u8,
    directory: &ReadDirectory,
    pattern: &[u8; 11],
    attr_mask: u8,
    start_index: u16,
    device: &mut dyn DriveIo,
) -> Result<Option<(ReadDirEntry, u16)>, u16> {
    match directory {
        ReadDirectory::Fat(dir_cluster) => {
            let volume = state.fat_volumes[drive_index as usize]
                .as_ref()
                .ok_or(0x000Fu16)?;
            let entry = fat_dir::find_matching(
                volume,
                *dir_cluster,
                pattern,
                attr_mask,
                start_index,
                device,
            )?;
            Ok(entry.map(|(entry, next_index)| (ReadDirEntry::from_fat(entry), next_index)))
        }
        ReadDirectory::Iso(directory) => {
            let cdrom = state.drive_cdrom(drive_index, device);
            let volume = iso9660::IsoVolume::mount(&cdrom)?;
            let entry = iso9660::find_matching(
                &volume,
                directory,
                pattern,
                attr_mask,
                start_index,
                &cdrom,
            )?;
            Ok(entry.map(|(entry, next_index)| (ReadDirEntry::from_iso(entry), next_index)))
        }
    }
}

pub(crate) fn read_entry_all(
    state: &DosState,
    drive_index: u8,
    entry: &ReadDirEntry,
    device: &mut dyn DriveIo,
) -> Result<Vec<u8>, u16> {
    match &entry.source {
        ReadDirEntrySource::Fat(entry) => {
            let volume = state.fat_volumes[drive_index as usize]
                .as_ref()
                .ok_or(0x000Fu16)?;
            fat_file::read_all(volume, entry, device)
        }
        ReadDirEntrySource::Iso(entry) => {
            iso9660::read_all(entry, &state.drive_cdrom(drive_index, device))
        }
    }
}

/// Returns true if the byte is a DBCS (Shift-JIS) lead byte.
pub(crate) fn is_dbcs_lead_byte(b: u8) -> bool {
    is_shift_jis_lead_byte(b)
}

/// Splits a DOS path into components, handling SJIS double-byte characters
/// where 0x5C can appear as a trail byte and must not be treated as backslash.
/// Returns (drive_index, components, is_absolute).
/// `drive_index` is None if no drive letter prefix.
pub(crate) fn split_path(path: &[u8]) -> (Option<u8>, Vec<&[u8]>, bool) {
    if path.is_empty() {
        return (None, Vec::new(), false);
    }

    let mut pos = 0;
    let mut drive_index = None;

    // Check for drive letter prefix "X:"
    if path.len() >= 2 && path[1] == b':' {
        let letter = path[0].to_ascii_uppercase();
        if letter.is_ascii_uppercase() {
            drive_index = Some(letter - b'A');
            pos = 2;
        }
    }

    // Check if path is absolute (starts with backslash after optional drive)
    let is_absolute = pos < path.len() && path[pos] == b'\\';

    // Split remaining path on backslash, respecting DBCS
    let mut components = Vec::new();
    let mut comp_start = pos;
    let mut i = pos;

    while i < path.len() {
        if path[i] == 0 {
            break;
        }
        if is_dbcs_lead_byte(path[i]) && i + 1 < path.len() {
            i += 2;
            continue;
        }
        if path[i] == b'\\' {
            if i > comp_start {
                components.push(&path[comp_start..i]);
            }
            i += 1;
            comp_start = i;
            continue;
        }
        i += 1;
    }
    // Last component
    if i > comp_start {
        components.push(&path[comp_start..i]);
    }

    (drive_index, components, is_absolute)
}

/// Length of the path of a CDS entry.
const CDS_PATH_LENGTH: usize = 67;

/// Error code of a path whose drive does not exist.
const ERROR_PATH_NOT_FOUND: u16 = 0x0003;

/// Error code of a removal of the current directory of its drive.
pub(crate) const ERROR_CURRENT_DIRECTORY: u16 = 0x0010;

/// Error of [`remove_directory`] for a directory that still holds entries.
pub(crate) const ERROR_DIRECTORY_NOT_EMPTY: u16 = 0x0012;

/// Checks that the drive of a path exists. A drive letter without a drive
/// fails with "path not found", like the path translation of MS-DOS.
fn ensure_path_drive_exists(state: &DosState, drive_index: u8) -> Result<(), u16> {
    if state.drive_map.entry(drive_index).is_none() {
        return Err(ERROR_PATH_NOT_FOUND);
    }
    Ok(())
}

/// Returns true when the drive of `path`, or the current drive for a path
/// without one, exists.
pub(crate) fn path_drive_exists(state: &DosState, path: &[u8]) -> bool {
    let normalized_path = dos::normalize_path(path);
    let (drive, _, _) = split_path(&normalized_path);
    ensure_path_drive_exists(state, drive.unwrap_or(state.current_drive)).is_ok()
}

/// Mounts the volume of the drive of a path that exists.
fn ensure_path_volume_mounted(
    state: &mut DosState,
    drive_index: u8,
    disk: &mut dyn DiskIo,
) -> Result<(), u16> {
    ensure_path_drive_exists(state, drive_index)?;
    state.ensure_volume_mounted(drive_index, disk)
}

/// Resolves a path to `(drive_index, directory_cluster, fcb_name)`.
/// If the path has no explicit drive, uses `current_drive`.
pub(crate) fn resolve_file_path(
    state: &mut DosState,
    path: &[u8],
    mem: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
) -> Result<(u8, u16, [u8; 11]), u16> {
    let normalized_path = dos::normalize_path(path);
    let (drive_opt, components, is_absolute) = split_path(&normalized_path);
    let drive_index = drive_opt.unwrap_or(state.current_drive);

    if components.is_empty() {
        return Err(0x0002);
    }

    if drive_index != 25 {
        ensure_path_volume_mounted(state, drive_index, disk)?;
    }

    let mut dir_cluster = if is_absolute || drive_index == 25 {
        0
    } else {
        current_dir_cluster(state, drive_index, mem, disk)?
    };

    if components.len() > 1 {
        let volume = state.fat_volumes[drive_index as usize]
            .as_ref()
            .ok_or(0x000Fu16)?;
        for component in &components[..components.len() - 1] {
            let fcb = fat_dir::name_to_fcb(component);
            let entry = fat_dir::find_entry(volume, dir_cluster, &fcb, disk)?.ok_or(0x0003u16)?;
            if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 {
                return Err(0x0003);
            }
            dir_cluster = entry.start_cluster;
        }
    }

    let fcb_name = fat_dir::name_to_fcb(components.last().unwrap());
    Ok((drive_index, dir_cluster, fcb_name))
}

pub(crate) fn resolve_read_file_path(
    state: &mut DosState,
    path: &[u8],
    mem: &dyn MemoryAccess,
    device: &mut dyn DriveIo,
) -> Result<ReadFilePath, u16> {
    let normalized_path = dos::normalize_path(path);
    let (drive_opt, components, is_absolute) = split_path(&normalized_path);
    let drive_index = drive_opt.unwrap_or(state.current_drive);

    if components.is_empty() {
        return Err(0x0002);
    }

    if drive_index == 25 {
        let (drive_index, dir_cluster, name) = resolve_file_path(state, path, mem, device)?;
        return Ok(ReadFilePath {
            drive_index,
            directory: ReadDirectory::Fat(dir_cluster),
            name,
        });
    }

    ensure_path_drive_exists(state, drive_index)?;
    state.ensure_readable_drive_ready(drive_index, device)?;

    let mut directory = if is_absolute {
        if state.drive_has_cdrom_filesystem(drive_index) {
            let volume = iso9660::IsoVolume::mount(&state.drive_cdrom(drive_index, device))?;
            ReadDirectory::Iso(volume.root_directory)
        } else {
            ReadDirectory::Fat(0)
        }
    } else {
        current_read_directory(state, drive_index, mem, device)?
    };

    for component in &components[..components.len() - 1] {
        let fcb = fat_dir::name_to_fcb(component);
        directory = match &directory {
            ReadDirectory::Fat(dir_cluster) => {
                let volume = state.fat_volumes[drive_index as usize]
                    .as_ref()
                    .ok_or(0x000Fu16)?;
                let entry =
                    fat_dir::find_entry(volume, *dir_cluster, &fcb, device)?.ok_or(0x0003u16)?;
                if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 {
                    return Err(0x0003);
                }
                ReadDirectory::Fat(entry.start_cluster)
            }
            ReadDirectory::Iso(directory) => {
                let cdrom = state.drive_cdrom(drive_index, device);
                let volume = iso9660::IsoVolume::mount(&cdrom)?;
                let entry =
                    iso9660::find_entry(&volume, directory, &fcb, &cdrom)?.ok_or(0x0003u16)?;
                let next_directory = entry.directory.ok_or(0x0003u16)?;
                ReadDirectory::Iso(next_directory)
            }
        };
    }

    Ok(ReadFilePath {
        drive_index,
        directory,
        name: fat_dir::name_to_fcb(components.last().unwrap()),
    })
}

/// Resolves a path to a directory, returning `(drive_index, dir_cluster)`.
pub(crate) fn resolve_dir_path(
    state: &mut DosState,
    path: &[u8],
    mem: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
) -> Result<(u8, u16), u16> {
    let normalized_path = dos::normalize_path(path);
    let (drive_opt, components, is_absolute) = split_path(&normalized_path);
    let drive_index = drive_opt.unwrap_or(state.current_drive);

    if drive_index == 25 {
        if components.is_empty() {
            return Ok((25, 0));
        }
        return Err(0x0003);
    }
    ensure_path_volume_mounted(state, drive_index, disk)?;

    let volume = state.fat_volumes[drive_index as usize]
        .as_ref()
        .ok_or(0x000Fu16)?;

    let start_cluster = if is_absolute || components.is_empty() {
        if components.is_empty() && !is_absolute {
            current_dir_cluster(state, drive_index, mem, disk)?
        } else {
            0
        }
    } else {
        current_dir_cluster(state, drive_index, mem, disk)?
    };

    let mut dir_cluster = start_cluster;
    for component in &components {
        let fcb = fat_dir::name_to_fcb(component);
        let entry = fat_dir::find_entry(volume, dir_cluster, &fcb, disk)?.ok_or(0x0003u16)?;
        if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 {
            return Err(0x0003);
        }
        dir_cluster = entry.start_cluster;
    }

    Ok((drive_index, dir_cluster))
}

pub(crate) fn resolve_read_dir_path(
    state: &mut DosState,
    path: &[u8],
    mem: &dyn MemoryAccess,
    device: &mut dyn DriveIo,
) -> Result<ReadDirPath, u16> {
    let normalized_path = dos::normalize_path(path);
    let (drive_opt, components, is_absolute) = split_path(&normalized_path);
    let drive_index = drive_opt.unwrap_or(state.current_drive);

    if drive_index == 25 {
        let (drive_index, dir_cluster) = resolve_dir_path(state, path, mem, device)?;
        return Ok(ReadDirPath {
            drive_index,
            directory: ReadDirectory::Fat(dir_cluster),
        });
    }

    ensure_path_drive_exists(state, drive_index)?;
    state.ensure_readable_drive_ready(drive_index, device)?;

    let mut directory = if is_absolute || components.is_empty() {
        if state.drive_has_cdrom_filesystem(drive_index) {
            let volume = iso9660::IsoVolume::mount(&state.drive_cdrom(drive_index, device))?;
            ReadDirectory::Iso(volume.root_directory)
        } else if components.is_empty() && !is_absolute {
            current_read_directory(state, drive_index, mem, device)?
        } else {
            ReadDirectory::Fat(0)
        }
    } else {
        current_read_directory(state, drive_index, mem, device)?
    };

    for component in &components {
        let fcb = fat_dir::name_to_fcb(component);
        directory = match &directory {
            ReadDirectory::Fat(dir_cluster) => {
                let volume = state.fat_volumes[drive_index as usize]
                    .as_ref()
                    .ok_or(0x000Fu16)?;
                let entry =
                    fat_dir::find_entry(volume, *dir_cluster, &fcb, device)?.ok_or(0x0003u16)?;
                if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 {
                    return Err(0x0003);
                }
                ReadDirectory::Fat(entry.start_cluster)
            }
            ReadDirectory::Iso(directory) => {
                let cdrom = state.drive_cdrom(drive_index, device);
                let volume = iso9660::IsoVolume::mount(&cdrom)?;
                let entry =
                    iso9660::find_entry(&volume, directory, &fcb, &cdrom)?.ok_or(0x0003u16)?;
                let next_directory = entry.directory.ok_or(0x0003u16)?;
                ReadDirectory::Iso(next_directory)
            }
        };
    }

    Ok(ReadDirPath {
        drive_index,
        directory,
    })
}

pub(crate) fn change_directory(
    state: &mut DosState,
    memory: &mut dyn MemoryAccess,
    device: &mut dyn DriveIo,
    path_bytes: &[u8],
) -> Result<(), u16> {
    if path_bytes.is_empty() {
        return Err(0x0003);
    }

    let (drive_index, path_start) = if path_bytes.len() >= 2 && path_bytes[1] == b':' {
        let letter = path_bytes[0].to_ascii_uppercase();
        if !letter.is_ascii_uppercase() {
            return Err(0x0003);
        }
        (letter - b'A', 2)
    } else {
        (state.current_drive, 0)
    };

    let cds_addr = state.cds_entry_addr(drive_index, memory);
    let cds_flags = memory.read_word(cds_addr + tables::CDS_OFF_FLAGS);
    if cds_flags == 0 {
        return Err(ERROR_PATH_NOT_FOUND);
    }

    let remaining = &path_bytes[path_start..];
    let mut new_path = Vec::with_capacity(CDS_PATH_LENGTH);
    new_path.push(b'A' + drive_index);
    new_path.push(b':');

    if remaining.is_empty() || remaining[0] == b'\\' || remaining[0] == b'/' {
        if remaining.is_empty() {
            new_path.push(b'\\');
        } else {
            new_path.extend_from_slice(remaining);
        }
    } else {
        let current = read_cds_path(state, memory, drive_index);
        if current.len() > 2 {
            new_path.extend_from_slice(&current[2..]);
        } else {
            new_path.push(b'\\');
        }
        if new_path.last() != Some(&b'\\') {
            new_path.push(b'\\');
        }
        new_path.extend_from_slice(remaining);
    }

    let normalized = dos::normalize_path(&new_path);
    let final_path = if normalized.len() > 3 && normalized.last() == Some(&b'\\') {
        &normalized[..normalized.len() - 1]
    } else {
        &normalized
    };

    if final_path.len() > CDS_PATH_LENGTH {
        return Err(0x0003);
    }

    if final_path.len() > 3 {
        if drive_index == 25 {
            return Err(0x0003);
        }
        resolve_read_dir_path(state, final_path, memory, device)?;
    }

    write_cds_path(state, memory, drive_index, final_path);
    Ok(())
}

pub(crate) fn create_directory(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    path: &[u8],
) -> Result<(), u16> {
    let (drive_index, parent_cluster, fcb_name) = resolve_file_path(state, path, memory, disk)?;
    create_directory_in_parent(
        state,
        memory,
        disk,
        drive_index,
        parent_cluster,
        fcb_name,
        None,
    )
}

pub(crate) fn remove_directory(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    path: &[u8],
) -> Result<(), u16> {
    let (drive_index, parent_cluster, fcb_name) = resolve_file_path(state, path, memory, disk)?;

    if drive_index == 25 {
        return Err(0x0005);
    }

    let current_cluster = current_dir_cluster(state, drive_index, memory, disk)?;
    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let entry = fat_dir::find_entry(volume, parent_cluster, &fcb_name, disk)?.ok_or(0x0003u16)?;

    if entry.attribute & fat_dir::ATTR_DIRECTORY == 0 {
        return Err(0x0003);
    }

    if entry.start_cluster == current_cluster {
        return Err(ERROR_CURRENT_DIRECTORY);
    }

    if !directory_is_empty(volume, entry.start_cluster, disk)? {
        return Err(ERROR_DIRECTORY_NOT_EMPTY);
    }

    fat_dir::delete_entry(volume, &entry, disk)?;
    if entry.start_cluster >= 2 {
        volume.free_chain(entry.start_cluster);
    }
    volume.flush_fat(disk)?;
    Ok(())
}

pub(crate) fn create_or_truncate_file(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    path: &[u8],
    attributes: u8,
) -> Result<fat_dir::DirEntry, u16> {
    let (drive_index, dir_cluster, fcb_name) = resolve_file_path(state, path, memory, disk)?;

    if drive_index == 25 {
        return Err(0x0005);
    }

    let (time, date) = state.dos_timestamp_now();
    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;

    if let Some(existing) = fat_dir::find_entry(volume, dir_cluster, &fcb_name, disk)? {
        let old_chain = existing.start_cluster;
        let mut updated = existing;
        updated.file_size = 0;
        updated.start_cluster = 0;
        updated.attribute = attributes & 0x27;
        updated.time = time;
        updated.date = date;
        fat_dir::update_entry(volume, &updated, disk)?;
        volume.free_chain(old_chain);
        volume.flush_fat(disk)?;
        return Ok(updated);
    }

    let new_entry = fat_dir::DirEntry {
        name: fcb_name,
        attribute: attributes & 0x27,
        reserved: [0; fat_dir::RESERVED_LENGTH],
        time,
        date,
        start_cluster: 0,
        file_size: 0,
        dir_sector: 0,
        dir_offset: 0,
    };
    let created = fat_dir::create_entry(volume, dir_cluster, &new_entry, disk)?;
    volume.flush_fat(disk)?;
    Ok(created)
}

pub(crate) fn delete_file(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    path: &[u8],
) -> Result<(), u16> {
    let (drive_index, dir_cluster, fcb_name) = resolve_file_path(state, path, memory, disk)?;

    delete_file_by_components(state, disk, drive_index, dir_cluster, fcb_name)
}

pub(crate) fn delete_file_by_components(
    state: &mut DosState,
    disk: &mut dyn DiskIo,
    drive_index: u8,
    dir_cluster: u16,
    fcb_name: [u8; 11],
) -> Result<(), u16> {
    if drive_index == 25 {
        return Err(0x0005);
    }

    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let entry = fat_dir::find_entry(volume, dir_cluster, &fcb_name, disk)?.ok_or(0x0002u16)?;

    if entry.attribute & (fat_dir::ATTR_DIRECTORY | fat_dir::ATTR_VOLUME_ID) != 0 {
        return Err(0x0005);
    }

    fat_dir::delete_entry(volume, &entry, disk)?;
    volume.free_chain(entry.start_cluster);
    volume.flush_fat(disk)?;
    Ok(())
}

pub(crate) fn rename_entry(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    old_path: &[u8],
    new_path: &[u8],
) -> Result<(), u16> {
    let (drive_old, dir_old, fcb_old) = resolve_file_path(state, old_path, memory, disk)?;
    let (drive_new, dir_new, fcb_new) = resolve_file_path(state, new_path, memory, disk)?;

    rename_entry_by_components(
        state,
        memory,
        disk,
        (drive_old, dir_old, fcb_old),
        (drive_new, dir_new, fcb_new),
    )
}

/// Renames an entry. The name of a character device fails with an access error.
pub(crate) fn rename_entry_by_components(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    old_entry: (u8, u16, [u8; 11]),
    new_entry: (u8, u16, [u8; 11]),
) -> Result<(), u16> {
    let (drive_old, dir_old, fcb_old) = old_entry;
    let (drive_new, dir_new, fcb_new) = new_entry;

    if drive_old != drive_new {
        return Err(0x0011);
    }
    if drive_old == 25 || state.device_of_name(memory, &fcb_new).is_some() {
        return Err(0x0005);
    }

    let volume = state.fat_volumes[drive_old as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let mut entry = fat_dir::find_entry(volume, dir_old, &fcb_old, disk)?.ok_or(0x0002u16)?;

    if fat_dir::find_entry(volume, dir_new, &fcb_new, disk)?.is_some() {
        return Err(0x0005);
    }

    entry.name = fcb_new;
    if volume.is_human68k() {
        entry.reserved = [0; fat_dir::RESERVED_LENGTH];
    }
    fat_dir::write_entry(volume, &entry, disk)?;
    Ok(())
}

pub(crate) fn get_attributes(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
    path: &[u8],
) -> Result<u8, u16> {
    let read_path = resolve_read_file_path(state, path, memory, disk)?;
    let drive_index = read_path.drive_index;

    if drive_index == 25 {
        let (_, _, fcb_name) = resolve_file_path(state, path, memory, disk)?;
        if let Some(virtual_entry) = state.virtual_drive.find_entry(&fcb_name) {
            return Ok(virtual_entry.attribute);
        }
        return Err(0x0002);
    }

    let entry = find_read_entry(state, &read_path, disk)?.ok_or(0x0002u16)?;
    Ok(entry.attribute)
}

pub(crate) fn set_attributes(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DriveIo,
    path: &[u8],
    attributes: u8,
) -> Result<u8, u16> {
    let read_path = resolve_read_file_path(state, path, memory, disk)?;
    let ReadDirEntrySource::Fat(entry) = find_read_entry(state, &read_path, disk)?
        .ok_or(0x0002u16)?
        .source
    else {
        return Err(0x0005);
    };

    let volume = state.fat_volumes[read_path.drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let mut updated = entry;
    updated.attribute = attributes & 0x27;
    fat_dir::update_entry(volume, &updated, disk)?;
    Ok(updated.attribute)
}

/// Writes `data` at the position of an open file on the mounted disk and
/// writes the FAT. Returns the number of written bytes: 0 for data that does
/// not fit on the disk, as measured on MS-DOS 6.20. After another error the
/// directory entry of `handle` covers every written byte and the position
/// stays.
pub(crate) fn write_fat_handle(
    state: &mut DosState,
    disk: &mut dyn DiskIo,
    handle: &mut FatHandle,
    data: &[u8],
) -> Result<u16, u16> {
    let volume = state.fat_volumes[usize::from(handle.disk.drive_index)]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let mut writer = fat_file::FatFileWriter::new(handle.entry.start_cluster, handle.position);
    let result = writer.write_chunk(volume, disk, data);
    if result == Err(fat_file::ERROR_DISK_FULL) {
        return Ok(0);
    }
    volume.flush_fat(disk)?;

    handle.entry.start_cluster = writer.start_cluster();
    if writer.position() > handle.position {
        handle.entry.file_size = handle.entry.file_size.max(writer.position());
    }
    result?;
    handle.position = writer.position();
    Ok(data.len() as u16)
}

/// Appends data to a file and writes its directory entry and the FAT. The
/// part that reached the disk stays in the file.
pub(crate) fn append_to_file(
    volume: &mut fat::FatVolume,
    entry: &fat_dir::DirEntry,
    data: &[u8],
    disk: &mut dyn DiskIo,
) -> Result<(), u16> {
    let mut writer = fat_file::FatFileWriter::new(entry.start_cluster, entry.file_size);
    let write_result = writer.write_chunk(volume, disk, data);
    volume.flush_fat(disk)?;
    let updated = fat_dir::DirEntry {
        start_cluster: writer.start_cluster(),
        file_size: writer.position(),
        ..entry.clone()
    };
    fat_dir::update_entry(volume, &updated, disk)?;
    write_result
}

/// Writes data to a file without a directory entry. A failed write frees the
/// clusters of the file.
pub(crate) fn write_pending_file_chunk(
    state: &mut DosState,
    disk: &mut dyn DiskIo,
    mut pending_file: PendingFatFile,
    data: &[u8],
) -> Result<(PendingFatFile, u16), u16> {
    let volume = state.fat_volumes[pending_file.drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let mut writer =
        fat_file::FatFileWriter::new(pending_file.start_cluster, pending_file.position);
    let result = writer.write_chunk(volume, disk, data);
    pending_file.start_cluster = writer.start_cluster();
    if let Err(error) = result {
        discard_pending_file(volume, disk, &pending_file);
        return Err(error);
    }
    pending_file.position = writer.position();
    pending_file.file_size = pending_file.file_size.max(pending_file.position);
    Ok((pending_file, writer.current_cluster()))
}

/// Frees the clusters of a file without a directory entry and writes the FAT.
fn discard_pending_file(
    volume: &mut fat::FatVolume,
    disk: &mut dyn DiskIo,
    pending_file: &PendingFatFile,
) {
    volume.free_chain(pending_file.start_cluster);
    let _ = volume.flush_fat(disk);
}

/// Ends a copy without its file. The clusters of the file become free while
/// the drive still holds one of `disks`.
pub(crate) fn abort_pending_file(
    state: &mut DosState,
    disk: &mut dyn DiskIo,
    disks: &[DiskReference],
    pending_file: &PendingFatFile,
) {
    let drive_index = pending_file.drive_index;
    if !disks.contains(&state.disks.reference(drive_index)) {
        return;
    }
    if let Some(volume) = state.fat_volumes[usize::from(drive_index)].as_mut() {
        discard_pending_file(volume, disk, pending_file);
    }
}

/// Stores the directory entry of a written file and writes the FAT. An error
/// frees the clusters of the file. An existing file then keeps its entry and
/// its data.
pub(crate) fn finish_pending_file(
    state: &mut DosState,
    disk: &mut dyn DiskIo,
    pending_file: PendingFatFile,
) -> Result<(), u16> {
    let volume = state.fat_volumes[pending_file.drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    match store_pending_entry(volume, disk, &pending_file) {
        Ok(old_chain) => {
            volume.free_chain(old_chain);
            volume.flush_fat(disk)
        }
        Err(error) => {
            discard_pending_file(volume, disk, &pending_file);
            Err(error)
        }
    }
}

/// Writes the FAT and stores the directory entry of a pending file. Returns
/// the start cluster of the file that it replaces, or 0.
fn store_pending_entry(
    volume: &mut fat::FatVolume,
    disk: &mut dyn DiskIo,
    pending_file: &PendingFatFile,
) -> Result<u16, u16> {
    volume.flush_fat(disk)?;
    let existing = fat_dir::find_entry(volume, pending_file.dir_cluster, &pending_file.name, disk)?;
    if existing
        .as_ref()
        .is_some_and(|existing| existing.attribute & fat_dir::ATTR_DIRECTORY != 0)
    {
        return Err(0x0005);
    }
    let new_entry = fat_dir::DirEntry {
        name: pending_file.name,
        attribute: pending_file.attribute,
        reserved: [0; fat_dir::RESERVED_LENGTH],
        time: pending_file.time,
        date: pending_file.date,
        start_cluster: pending_file.start_cluster,
        file_size: pending_file.file_size,
        dir_sector: 0,
        dir_offset: 0,
    };
    fat_file::store_file_entry(
        volume,
        pending_file.dir_cluster,
        existing.as_ref(),
        new_entry,
        disk,
    )?;
    Ok(existing.map_or(0, |existing| existing.start_cluster))
}

pub(crate) fn ensure_directory(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    drive_index: u8,
    parent_cluster: u16,
    name: [u8; 11],
    timestamp: Option<(u16, u16)>,
) -> Result<u16, u16> {
    if drive_index == 25 {
        return Err(0x0005);
    }

    if let Some(existing) = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)
        .and_then(|volume| fat_dir::find_entry(volume, parent_cluster, &name, disk))?
    {
        if existing.attribute & fat_dir::ATTR_DIRECTORY == 0 {
            return Err(0x0005);
        }
        return Ok(existing.start_cluster);
    }

    let (time, date) = timestamp.unwrap_or_else(|| state.dos_timestamp_now());
    create_directory_in_parent(
        state,
        memory,
        disk,
        drive_index,
        parent_cluster,
        name,
        Some((time, date)),
    )?;

    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;
    let entry = fat_dir::find_entry(volume, parent_cluster, &name, disk)?.ok_or(0x0003u16)?;
    Ok(entry.start_cluster)
}

pub(crate) fn create_dos_mock_files(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    drive_index: u8,
) -> Result<(), u16> {
    if drive_index == 25 {
        return Err(0x0005);
    }

    let cds_addr = state.cds_entry_addr(drive_index, memory);
    let cds_flags = memory.read_word(cds_addr + tables::CDS_OFF_FLAGS);
    if cds_flags == 0 {
        return Err(0x000Fu16);
    }
    if state.mscdex.drive_letter == drive_index && cds_flags & tables::CDS_FLAG_PHYSICAL == 0 {
        return Err(0x0005);
    }

    state.ensure_volume_mounted(drive_index, disk)?;

    let (time, date) = state.dos_timestamp_now();
    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;

    let io_sys = fat_dir::name_to_fcb(b"IO.SYS");
    let msdos_sys = fat_dir::name_to_fcb(b"MSDOS.SYS");
    let command_com = fat_dir::name_to_fcb(b"COMMAND.COM");

    for name in [io_sys, msdos_sys, command_com] {
        if fat_dir::find_entry(volume, 0, &name, disk)?.is_some() {
            return Err(0x0050);
        }
    }

    let mut created = Vec::new();
    let files = [
        (
            io_sys,
            &[][..],
            fat_dir::ATTR_READ_ONLY | fat_dir::ATTR_HIDDEN | fat_dir::ATTR_SYSTEM,
        ),
        (
            msdos_sys,
            &[][..],
            fat_dir::ATTR_READ_ONLY | fat_dir::ATTR_HIDDEN | fat_dir::ATTR_SYSTEM,
        ),
        (
            command_com,
            COMMAND_COM_STUB,
            fat_dir::ATTR_READ_ONLY | fat_dir::ATTR_ARCHIVE,
        ),
    ];

    for (name, content, attributes) in files {
        if fat_file::create_or_replace_file(
            volume,
            0,
            &name,
            content,
            fat_file::FileCreateOptions {
                attributes,
                time,
                date,
            },
            disk,
        )
        .is_err()
        {
            rollback_created_files(volume, disk, &created);
            let _ = volume.flush_fat(disk);
            return Err(0x001Fu16);
        }
        created.push(name);
    }

    if volume.flush_fat(disk).is_err() {
        rollback_created_files(volume, disk, &created);
        let _ = volume.flush_fat(disk);
        return Err(0x001Fu16);
    }

    Ok(())
}

/// Creates a directory. The name of a character device fails with an access
/// error.
fn create_directory_in_parent(
    state: &mut DosState,
    memory: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
    drive_index: u8,
    parent_cluster: u16,
    fcb_name: [u8; 11],
    timestamp: Option<(u16, u16)>,
) -> Result<(), u16> {
    if drive_index == 25 || state.device_of_name(memory, &fcb_name).is_some() {
        return Err(0x0005);
    }

    let (time, date) = timestamp.unwrap_or_else(|| state.dos_timestamp_now());
    let volume = state.fat_volumes[drive_index as usize]
        .as_mut()
        .ok_or(0x000Fu16)?;

    fat_dir::create_subdirectory(volume, parent_cluster, fcb_name, time, date, disk)?;

    Ok(())
}

fn directory_is_empty(
    volume: &fat::FatVolume,
    dir_cluster: u16,
    disk: &mut dyn DiskIo,
) -> Result<bool, u16> {
    let all_pattern = [b'?'; 11];
    let mut start_index = 0u16;

    loop {
        let result = fat_dir::find_matching(
            volume,
            dir_cluster,
            &all_pattern,
            fat_dir::ATTR_HIDDEN | fat_dir::ATTR_SYSTEM | fat_dir::ATTR_DIRECTORY,
            start_index,
            disk,
        )?;

        match result {
            Some((entry, next_index)) => {
                if entry.name == *b".          " || entry.name == *b"..         " {
                    start_index = next_index;
                    continue;
                }
                return Ok(false);
            }
            None => return Ok(true),
        }
    }
}

/// Returns the start cluster of the current directory of a drive, or 0 for
/// the root directory. A disk without the directory gives the root.
fn current_dir_cluster(
    state: &DosState,
    drive_index: u8,
    mem: &dyn MemoryAccess,
    disk: &mut dyn DiskIo,
) -> Result<u16, u16> {
    let cds_path = read_cds_path(state, mem, drive_index);
    let (_, components, _) = split_path(&cds_path);
    let volume = state.fat_volumes[drive_index as usize]
        .as_ref()
        .ok_or(0x000Fu16)?;

    let mut dir_cluster = 0u16;
    for component in &components {
        let fcb = fat_dir::name_to_fcb(component);
        match fat_dir::find_entry(volume, dir_cluster, &fcb, disk)? {
            Some(entry) if entry.attribute & fat_dir::ATTR_DIRECTORY != 0 => {
                dir_cluster = entry.start_cluster;
            }
            Some(_) | None => return Ok(0),
        }
    }

    Ok(dir_cluster)
}

/// Sets the current directory of a drive to the root when the mounted disk
/// does not hold it. An unreadable directory keeps the path. A CDS entry
/// without the drive letter is not set up yet.
pub(crate) fn reset_missing_directory(
    state: &DosState,
    drive_index: u8,
    memory: &mut dyn MemoryAccess,
    disk: &mut dyn DiskIo,
) {
    let root = [b'A' + drive_index, b':', b'\\'];
    let path = read_cds_path(state, memory, drive_index);
    if path.starts_with(&root)
        && path.len() > root.len()
        && current_dir_cluster(state, drive_index, memory, disk) == Ok(0)
    {
        write_cds_path(state, memory, drive_index, &root);
    }
}

/// Writes the current directory path of a drive with its drive letter.
fn write_cds_path(state: &DosState, memory: &mut dyn MemoryAccess, drive_index: u8, path: &[u8]) {
    let mut field = [0u8; CDS_PATH_LENGTH];
    field[..path.len()].copy_from_slice(path);
    memory.write_block(
        state.cds_entry_addr(drive_index, memory) + tables::CDS_OFF_PATH,
        &field,
    );
}

fn current_read_directory(
    state: &mut DosState,
    drive_index: u8,
    mem: &dyn MemoryAccess,
    device: &mut dyn DriveIo,
) -> Result<ReadDirectory, u16> {
    if state.drive_has_cdrom_filesystem(drive_index) {
        let cdrom = state.drive_cdrom(drive_index, device);
        let volume = iso9660::IsoVolume::mount(&cdrom)?;
        let cds_path = read_cds_path(state, mem, drive_index);
        let (_, components, _) = split_path(&cds_path);
        let mut directory = volume.root_directory.clone();

        for component in &components {
            let fcb = fat_dir::name_to_fcb(component);
            let entry = iso9660::find_entry(&volume, &directory, &fcb, &cdrom)?.ok_or(0x0003u16)?;
            directory = entry.directory.ok_or(0x0003u16)?;
        }

        Ok(ReadDirectory::Iso(directory))
    } else {
        Ok(ReadDirectory::Fat(current_dir_cluster(
            state,
            drive_index,
            mem,
            device,
        )?))
    }
}

fn read_cds_path(state: &DosState, mem: &dyn MemoryAccess, drive_index: u8) -> Vec<u8> {
    let cds_addr = state.cds_entry_addr(drive_index, mem);
    let mut path = Vec::new();
    for i in 0..CDS_PATH_LENGTH as u32 {
        let byte = mem.read_byte(cds_addr + tables::CDS_OFF_PATH + i);
        if byte == 0 {
            break;
        }
        path.push(byte);
    }
    path
}

fn rollback_created_files(
    volume: &mut fat::FatVolume,
    disk: &mut dyn DiskIo,
    created: &[[u8; 11]],
) {
    for name in created {
        if let Ok(Some(entry)) = fat_dir::find_entry(volume, 0, name, disk) {
            if entry.start_cluster >= 2 {
                volume.free_chain(entry.start_cluster);
            }
            let _ = fat_dir::delete_entry(volume, &entry, disk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DosPlatform, ERROR_GENERAL_FAILURE, IoAccess, NeetanDos,
        commands::{Command, StepResult, copy::Copy, xcopy::Xcopy},
        drive_map::pc98,
        filesystem::fat::FatVolume,
        test_support::{
            FLOPPY_2HD_DATA_CLUSTER_COUNT, FLOPPY_2HD_DEVICE_ID, FLOPPY_2HD_ROOT_SECTOR,
            FailingDisk, MockDisk, MockMemory, directory_entry_bytes, formatted_2hd_floppy,
            human68k_2hd_boot_sector, pc98_2hd_boot_sector, set_2hd_fat_entries,
            store_2hd_single_cluster, store_directory_entry,
        },
    };

    /// Drive index of the mounted test volume.
    const DRIVE_INDEX: u8 = 0;

    /// Mounts a 2HD floppy as drive A of a PC-98 HLE DOS.
    fn dos_with_volume(disk: &mut MockDisk) -> NeetanDos {
        let mut dos = NeetanDos::new(DosPlatform::pc98(common::HleDosVersion::Dos620));
        let volume =
            FatVolume::mount(FLOPPY_2HD_DEVICE_ID, 0, &pc98::floppy_2hd_geometry(), disk).unwrap();
        dos.state.fat_volumes[usize::from(DRIVE_INDEX)] = Some(volume);
        dos
    }

    /// Returns the volume of drive A.
    fn volume(dos: &NeetanDos) -> &FatVolume {
        dos.state.fat_volumes[usize::from(DRIVE_INDEX)]
            .as_ref()
            .unwrap()
    }

    /// Renames `LONGNAMEX` with the name continuation `1A` to `NEWX` and
    /// returns the stored entry bytes.
    fn rename_long_name(boot_sector: &[u8]) -> Vec<u8> {
        let mut disk = formatted_2hd_floppy(boot_sector);
        let raw = directory_entry_bytes(b"LONGNAMEX  ", fat_dir::ATTR_ARCHIVE, b"1A", 0, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &raw);
        let mut dos = dos_with_volume(&mut disk);
        rename_entry_by_components(
            &mut dos.state,
            &memory(),
            &mut disk,
            (DRIVE_INDEX, 0, *b"LONGNAMEX  "),
            (DRIVE_INDEX, 0, *b"NEW     X  "),
        )
        .unwrap();
        assert!(
            fat_dir::find_entry(volume(&dos), 0, b"NEW     X  ", &mut disk)
                .unwrap()
                .is_some()
        );
        disk.sector(FLOPPY_2HD_ROOT_SECTOR)[..fat_dir::DIR_ENTRY_SIZE].to_vec()
    }

    #[test]
    fn rename_on_a_human68k_volume_clears_the_name_continuation() {
        let stored = rename_long_name(&human68k_2hd_boot_sector());
        assert_eq!(&stored[..11], b"NEW     X  ");
        assert_eq!(&stored[12..22], &[0; fat_dir::RESERVED_LENGTH]);
    }

    #[test]
    fn rename_on_another_volume_keeps_the_reserved_bytes() {
        let stored = rename_long_name(&pc98_2hd_boot_sector());
        assert_eq!(&stored[..11], b"NEW     X  ");
        assert_eq!(&stored[12..22], b"1A\0\0\0\0\0\0\0\0");
    }

    /// Writes a pending file of one cluster onto drive A and returns it.
    fn pending_file(dos: &mut NeetanDos, disk: &mut MockDisk, name: [u8; 11]) -> PendingFatFile {
        let volume = dos.state.fat_volumes[usize::from(DRIVE_INDEX)]
            .as_mut()
            .unwrap();
        let mut writer = fat_file::FatFileWriter::new(0, 0);
        writer.write_chunk(volume, disk, b"pending").unwrap();
        PendingFatFile {
            drive_index: DRIVE_INDEX,
            dir_cluster: 0,
            name,
            attribute: fat_dir::ATTR_ARCHIVE,
            time: 0x1234,
            date: 0x5678,
            start_cluster: writer.start_cluster(),
            file_size: writer.position(),
            position: writer.position(),
        }
    }

    #[test]
    fn finished_pending_file_replaces_an_existing_file_in_its_slot() {
        let mut disk = formatted_2hd_floppy(&human68k_2hd_boot_sector());
        let deleted = directory_entry_bytes(b"\xE5LD     X  ", 0x20, &[], 0, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &deleted);
        let existing = directory_entry_bytes(b"LONGNAMEX  ", 0x20, b"1A", 10, 5);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 1, &existing);
        store_2hd_single_cluster(&mut disk, 10, b"short");
        let mut dos = dos_with_volume(&mut disk);

        let pending = pending_file(&mut dos, &mut disk, *b"LONGNAMEX  ");
        finish_pending_file(&mut dos.state, &mut disk, pending).unwrap();

        let root = disk.sector(FLOPPY_2HD_ROOT_SECTOR).to_vec();
        assert_eq!(root[..32], deleted);
        assert_eq!(&root[32..43], b"LONGNAMEX  ");
        assert_eq!(&root[44..54], b"1A\0\0\0\0\0\0\0\0");
        assert_eq!(&root[54..58], &[0x34, 0x12, 0x78, 0x56]);
        assert_eq!(volume(&dos).read_fat_entry(10), 0);
        let entry = fat_dir::find_entry(volume(&dos), 0, b"LONGNAMEX  ", &mut disk)
            .unwrap()
            .unwrap();
        assert_eq!(entry.dir_offset, 32);
        assert_eq!(
            fat_file::read_all(volume(&dos), &entry, &mut disk).unwrap(),
            b"pending"
        );
    }

    #[test]
    fn finished_pending_file_creates_a_new_entry() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let mut dos = dos_with_volume(&mut disk);
        let pending = pending_file(&mut dos, &mut disk, *b"NEW     TXT");
        finish_pending_file(&mut dos.state, &mut disk, pending).unwrap();
        let entry = fat_dir::find_entry(volume(&dos), 0, b"NEW     TXT", &mut disk)
            .unwrap()
            .unwrap();
        assert_eq!(
            fat_file::read_all(volume(&dos), &entry, &mut disk).unwrap(),
            b"pending"
        );
    }

    #[test]
    fn finished_pending_file_fails_on_a_directory_and_frees_its_chain() {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let directory = directory_entry_bytes(b"TARGET     ", fat_dir::ATTR_DIRECTORY, &[], 10, 0);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &directory);
        store_2hd_single_cluster(&mut disk, 10, &[]);
        let mut dos = dos_with_volume(&mut disk);

        let pending = pending_file(&mut dos, &mut disk, *b"TARGET     ");
        let pending_cluster = pending.start_cluster;
        assert_eq!(
            finish_pending_file(&mut dos.state, &mut disk, pending),
            Err(0x0005)
        );
        assert_eq!(volume(&dos).read_fat_entry(pending_cluster), 0);
        assert_ne!(volume(&dos).read_fat_entry(10), 0);
        assert_eq!(disk.sector(FLOPPY_2HD_ROOT_SECTOR)[..32], directory);
    }

    /// Name of the file on the disk of the failure tests.
    const STORED_NAME: [u8; 11] = *b"STORED  DAT";

    /// First cluster of the source directory. The source file lies behind it.
    const SOURCE_CLUSTER: u16 = FLOPPY_2HD_DATA_CLUSTER_COUNT - 10;

    /// Mounts a disk with a file of three clusters and `free_clusters` free
    /// clusters. The directory `SOURCE` holds a file of 5000 bytes with the
    /// same name.
    fn dos_with_stored_file(free_clusters: u16) -> (NeetanDos, MockDisk) {
        let mut disk = formatted_2hd_floppy(&pc98_2hd_boot_sector());
        let entry = directory_entry_bytes(&STORED_NAME, fat_dir::ATTR_ARCHIVE, &[], 2, 3000);
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 0, &entry);
        for (cluster, next) in [(2, 3), (3, 4), (4, 0x0FFF)] {
            set_2hd_fat_entries(&mut disk, [cluster], next);
        }
        let used_clusters = 5 + free_clusters..FLOPPY_2HD_DATA_CLUSTER_COUNT + 2;
        set_2hd_fat_entries(&mut disk, used_clusters, 0x0FFF);

        let directory = directory_entry_bytes(
            b"SOURCE     ",
            fat_dir::ATTR_DIRECTORY,
            &[],
            SOURCE_CLUSTER,
            0,
        );
        store_directory_entry(&mut disk, FLOPPY_2HD_ROOT_SECTOR, 1, &directory);
        let source_file = SOURCE_CLUSTER + 1;
        let source =
            directory_entry_bytes(&STORED_NAME, fat_dir::ATTR_ARCHIVE, &[], source_file, 5000);
        store_2hd_single_cluster(&mut disk, SOURCE_CLUSTER, &source);
        for cluster in source_file..source_file + 4 {
            set_2hd_fat_entries(&mut disk, [cluster], cluster + 1);
        }
        let mut dos = dos_with_volume(&mut disk);
        dos.state.drive_map.set(
            DRIVE_INDEX,
            pc98::drive_entry(FLOPPY_2HD_DEVICE_ID).unwrap(),
        );
        (dos, disk)
    }

    /// Returns the open handle of the stored file at its end.
    fn stored_file_handle(dos: &NeetanDos, disk: &mut dyn DiskIo) -> FatHandle {
        let entry = fat_dir::find_entry(volume(dos), 0, &STORED_NAME, disk)
            .unwrap()
            .unwrap();
        FatHandle {
            disk: dos.state.disks.reference(DRIVE_INDEX),
            position: entry.file_size,
            entry,
        }
    }

    /// Runs a command to its end.
    fn run_command(
        dos: &mut NeetanDos,
        disk: &mut FailingDisk,
        command: &dyn Command,
        arguments: &[u8],
    ) -> Result<(), u16> {
        let mut memory = memory();
        let mut io = IoAccess {
            console: &mut dos.console,
            console_device: &mut dos.console_device,
            memory: &mut memory,
            redirect_output: Some(Vec::new()),
            redirect_input: None,
            console_nul: false,
        };
        let mut running = command.start(arguments);
        for _ in 0..100 {
            match running.step(&mut dos.state, &mut io, disk) {
                StepResult::Continue => {}
                StepResult::Done(0) | StepResult::DonePreserve => return Ok(()),
                StepResult::Done(_) => return Err(ERROR_GENERAL_FAILURE),
            }
        }
        panic!("the command did not end");
    }

    /// Returns a memory without a device chain.
    fn memory() -> MockMemory {
        MockMemory::with_extended_memory(0x10_0000, 0)
    }

    #[test]
    fn failed_writes_leave_the_cached_fat_equal_to_the_disk() {
        type Operation = fn(&mut NeetanDos, &mut FailingDisk) -> Result<(), u16>;
        const DATA: &[u8] = &[0x5A; 5000];
        let operations: [(&str, Operation); 9] = [
            ("write to an open file", |dos, disk| {
                let mut handle = stored_file_handle(dos, disk);
                write_fat_handle(&mut dos.state, disk, &mut handle, DATA)?;
                dos.state
                    .write_open_file_entry(handle.disk, &handle.entry, disk)
            }),
            ("append to a file", |dos, disk| {
                let handle = stored_file_handle(dos, disk);
                let volume = dos.state.fat_volumes[0].as_mut().unwrap();
                append_to_file(volume, &handle.entry, DATA, disk)
            }),
            ("replace a file", |dos, disk| {
                let options = fat_file::FileCreateOptions {
                    attributes: 0,
                    time: 0,
                    date: 0,
                };
                let volume = dos.state.fat_volumes[0].as_mut().unwrap();
                fat_file::create_or_replace_file(volume, 0, &STORED_NAME, DATA, options, disk)?;
                volume.flush_fat(disk)
            }),
            ("copy over a file", |dos, disk| {
                let file = PendingFatFile {
                    drive_index: DRIVE_INDEX,
                    dir_cluster: 0,
                    name: STORED_NAME,
                    attribute: 0,
                    time: 0,
                    date: 0,
                    start_cluster: 0,
                    file_size: 0,
                    position: 0,
                };
                let (file, _) = write_pending_file_chunk(&mut dos.state, disk, file, DATA)?;
                finish_pending_file(&mut dos.state, disk, file)
            }),
            ("COPY over a file", |dos, disk| {
                run_command(dos, disk, &Copy, b"A:\\SOURCE\\STORED.DAT A:\\ /Y")
            }),
            ("XCOPY over a file", |dos, disk| {
                run_command(dos, disk, &Xcopy, b"A:\\SOURCE\\*.* A:\\ /Y")
            }),
            ("delete a file", |dos, disk| {
                delete_file_by_components(&mut dos.state, disk, DRIVE_INDEX, 0, STORED_NAME)
            }),
            ("create a directory", |dos, disk| {
                let name = *b"SUB        ";
                create_directory_in_parent(
                    &mut dos.state,
                    &memory(),
                    disk,
                    DRIVE_INDEX,
                    0,
                    name,
                    None,
                )
            }),
            ("grow a directory", |dos, disk| {
                let name = *b"SUB        ";
                create_directory_in_parent(
                    &mut dos.state,
                    &memory(),
                    disk,
                    DRIVE_INDEX,
                    0,
                    name,
                    None,
                )?;
                let volume = dos.state.fat_volumes[0].as_mut().unwrap();
                let directory = fat_dir::find_entry(volume, 0, &name, disk)?.unwrap();
                for index in 0..32u8 {
                    let mut name = *b"FILE    TXT";
                    name[4..6].copy_from_slice(&[b'A' + index / 16, b'A' + index % 16]);
                    let options = fat_file::FileCreateOptions {
                        attributes: 0,
                        time: 0,
                        date: 0,
                    };
                    let parent = directory.start_cluster;
                    fat_file::create_or_replace_file(volume, parent, &name, &[], options, disk)?;
                }
                volume.flush_fat(disk)
            }),
        ];
        for (name, operation) in operations {
            for free_clusters in [0, 1, 2, 20] {
                for successful_writes in 0..45 {
                    for failing_writes in [0, 1, usize::MAX] {
                        let case = format!(
                            "{name}: {free_clusters} free clusters, {failing_writes} failures \
                             after {successful_writes} writes"
                        );
                        let (mut dos, disk) = dos_with_stored_file(free_clusters);
                        let mut disk = FailingDisk {
                            disk,
                            successful_writes,
                            failing_writes,
                        };
                        let result = operation(&mut dos, &mut disk);
                        if failing_writes == 0 && free_clusters == 20 {
                            assert_eq!(result, Ok(()), "{case}");
                        }

                        let geometry = pc98::floppy_2hd_geometry();
                        let on_disk =
                            FatVolume::mount(FLOPPY_2HD_DEVICE_ID, 0, &geometry, &mut disk)
                                .unwrap();
                        assert!(
                            volume(&dos).fingerprint() == on_disk.fingerprint(),
                            "{case}"
                        );
                        let stored =
                            fat_dir::find_entry(&on_disk, 0, &STORED_NAME, &mut disk).unwrap();
                        if let Some(stored) = stored {
                            assert!(
                                fat_file::read_all(&on_disk, &stored, &mut disk).is_ok(),
                                "{case}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn write_reports_the_part_that_reached_the_disk() {
        // Free clusters, successful writes, failing writes, result, size and
        // number of free clusters behind the write of 5000 bytes at 3000.
        for (free_clusters, successful_writes, failing_writes, result, size, free) in [
            (20, 0, 0, Ok(5000), 8000, 15),
            (5, 0, 0, Ok(5000), 8000, 0),
            (4, 0, 0, Ok(0), 3000, 4),
            (0, 0, 0, Ok(0), 3000, 0),
            (20, 0, 1, Err(0x001F), 3000, 20),
            (20, 1, 1, Err(0x001F), 3072, 20),
            (20, 2, 1, Err(0x001F), 3072, 20),
            (20, 3, 1, Err(0x001F), 4096, 19),
            (20, 0, usize::MAX, Err(0x001F), 3000, 20),
        ] {
            let case = format!("{free_clusters} free, {failing_writes} after {successful_writes}");
            let (mut dos, disk) = dos_with_stored_file(free_clusters);
            let mut disk = FailingDisk {
                disk,
                successful_writes,
                failing_writes,
            };
            let mut handle = stored_file_handle(&dos, &mut disk);
            assert_eq!(
                write_fat_handle(&mut dos.state, &mut disk, &mut handle, &[0x5A; 5000]),
                result,
                "{case}"
            );
            assert_eq!(handle.entry.file_size, size, "{case}");
            let position = if result.is_ok() { size } else { 3000 };
            assert_eq!(handle.position, position, "{case}");
            assert_eq!(volume(&dos).free_cluster_count(), free, "{case}");
        }
    }
}
