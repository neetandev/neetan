//! D88 floppy disk image format parser.
//!
//! D88 is the standard disk image format used by Japanese PC emulators.
//! It stores per-sector metadata (C/H/R/N, status, density) alongside
//! raw sector data, preserving copy-protection quirks and format
//! variations that flat images cannot represent.
//!
//! The status byte of a sector holds the PC-98 disk BIOS result code of the
//! read that dumped it. A sector with status E0h counts as a sector without a
//! readable ID address mark. The real BIOS returns E0h for Missing Address
//! Mark in ST1, so the dump recorded the result of an ID search that failed.

use std::{cmp::Ordering, fmt};

use crate::floppy_drive::TrackPitch;

/// D88 header size: 32 bytes name/flags + 164 track pointers × 4 bytes.
const HEADER_SIZE: usize = 0x2B0;

/// Maximum number of track entries in a D88 image.
const TRACK_MAX: usize = 164;

/// D88 sector header size.
const SECTOR_HEADER_SIZE: usize = 16;

/// Largest size code with a defined sector length (16384 bytes).
const MAX_SIZE_CODE: u8 = 7;

/// D88 disk media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum D88MediaType {
    /// 2D: 320 KB, 40 tracks, single-sided or double-sided.
    Disk2D,
    /// 2DD: 640 KB / 720 KB, 80 tracks, double-sided.
    Disk2DD,
    /// 2HD: 1.2 MB (PC-98) / 1.44 MB, 77 or 80 tracks, double-sided.
    Disk2HD,
    /// 1D: 160 KB, 40 tracks, single-sided.
    Disk1D,
    /// 1DD: 320 KB, 80 tracks, single-sided.
    Disk1DD,
}

impl D88MediaType {
    /// Decodes the high nibble of the media byte in the image header.
    const fn from_code(code: u8) -> Option<Self> {
        match code {
            0x00 => Some(Self::Disk2D),
            0x01 => Some(Self::Disk2DD),
            0x02 => Some(Self::Disk2HD),
            0x03 => Some(Self::Disk1D),
            0x04 => Some(Self::Disk1DD),
            _ => None,
        }
    }

    /// Returns the media byte of the image header.
    const fn media_byte(self) -> u8 {
        match self {
            Self::Disk2D => 0x00,
            Self::Disk2DD => 0x10,
            Self::Disk2HD => 0x20,
            Self::Disk1D => 0x30,
            Self::Disk1DD => 0x40,
        }
    }

    /// Returns whether the media type describes a disk with one side.
    pub const fn is_single_sided(self) -> bool {
        match self {
            Self::Disk1D | Self::Disk1DD => true,
            Self::Disk2D | Self::Disk2DD | Self::Disk2HD => false,
        }
    }

    /// Returns whether the media type describes a disk with 40 cylinders.
    pub const fn has_40_cylinders(self) -> bool {
        match self {
            Self::Disk1D | Self::Disk2D => true,
            Self::Disk1DD | Self::Disk2DD | Self::Disk2HD => false,
        }
    }

    /// Returns the media type with 80 cylinders and the same sides and
    /// recording density.
    const fn with_80_cylinders(self) -> Self {
        match self {
            Self::Disk1D | Self::Disk1DD => Self::Disk1DD,
            Self::Disk2D | Self::Disk2DD => Self::Disk2DD,
            Self::Disk2HD => Self::Disk2HD,
        }
    }

    /// Returns the double-sided media type with the same recording density and
    /// cylinder count.
    const fn double_sided(self) -> Self {
        match self {
            Self::Disk1D | Self::Disk2D => Self::Disk2D,
            Self::Disk1DD | Self::Disk2DD => Self::Disk2DD,
            Self::Disk2HD => Self::Disk2HD,
        }
    }
}

/// The order of the tracks in the track table of a D88 image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackOrder {
    /// Slot `cylinder * 2 + head` holds a track.
    CylinderAndHead,
    /// Slot `cylinder` holds the track of side 0. The table has no side 1.
    Cylinder,
}

impl TrackOrder {
    /// Returns the track index (cylinder * 2 + head) of a slot of the track
    /// table.
    const fn track_index(self, slot: usize) -> usize {
        match self {
            Self::CylinderAndHead => slot,
            Self::Cylinder => slot * 2,
        }
    }

    /// Detects the order of the track table of a disk with a single-sided
    /// media type.
    ///
    /// The first matching rule gives the order:
    ///
    /// 1. An odd slot whose sectors all have the head ID 0 gives `Cylinder`.
    /// 2. Odd slots whose sectors all have the head ID 1 and the cylinder ID
    ///    slot / 2 give `CylinderAndHead`.
    /// 3. The cylinder IDs vote. A track votes for each order that gives its
    ///    slot the cylinder of one of its sectors.
    /// 4. A tie gives `CylinderAndHead` for a table that uses only even slots
    ///    and a slot above slot 0. Any other tie gives `Cylinder`.
    fn detect(slots: &[Option<&D88Track>]) -> Self {
        let used_slots = || {
            slots
                .iter()
                .enumerate()
                .filter_map(|(slot, track)| track.map(|track| (slot, &track.sectors)))
        };
        let odd_slots = || used_slots().filter(|(slot, _)| slot % 2 == 1);
        let uses_odd_slot = odd_slots().next().is_some();
        if odd_slots().any(|(_, sectors)| sectors.iter().all(|sector| sector.head == 0)) {
            return Self::Cylinder;
        }
        let holds_side_1 = |(slot, sectors): (usize, &Vec<D88Sector>)| {
            sectors
                .iter()
                .all(|sector| sector.head == 1 && usize::from(sector.cylinder) == slot / 2)
        };
        if uses_odd_slot && odd_slots().all(holds_side_1) {
            return Self::CylinderAndHead;
        }

        let votes = |cylinder_of_slot: fn(usize) -> usize| {
            used_slots()
                .filter(|(slot, sectors)| {
                    sectors
                        .iter()
                        .any(|sector| usize::from(sector.cylinder) == cylinder_of_slot(*slot))
                })
                .count()
        };
        match votes(|slot| slot).cmp(&votes(|slot| slot / 2)) {
            Ordering::Greater => Self::Cylinder,
            Ordering::Less => Self::CylinderAndHead,
            Ordering::Equal => {
                if !uses_odd_slot && used_slots().any(|(slot, _)| slot > 0) {
                    Self::CylinderAndHead
                } else {
                    Self::Cylinder
                }
            }
        }
    }
}

/// Error type for D88 parsing.
#[derive(Debug, Clone)]
pub enum D88Error {
    /// Image data too small for header.
    TooSmall,
    /// Header disk size field doesn't match data length.
    SizeMismatch {
        /// Size from the D88 header.
        header: u32,
        /// Actual byte count of the image data.
        actual: usize,
    },
    /// Unknown media type byte.
    UnknownMediaType(u8),
    /// Sector header extends past end of image.
    TruncatedSector {
        /// Track index where truncation was detected.
        track: usize,
        /// Byte offset within the image.
        offset: usize,
    },
}

impl fmt::Display for D88Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            D88Error::TooSmall => write!(f, "D88 image too small for header"),
            D88Error::SizeMismatch { header, actual } => {
                write!(
                    f,
                    "D88 size mismatch: header says {header}, data is {actual}"
                )
            }
            D88Error::UnknownMediaType(t) => write!(f, "Unknown D88 media type: {t:#04X}"),
            D88Error::TruncatedSector { track, offset } => {
                write!(
                    f,
                    "D88 sector header truncated at track {track}, offset {offset}"
                )
            }
        }
    }
}

/// Recording flag of a sector recorded in FM.
pub const D88_SINGLE_DENSITY_FLAG: u8 = 0x40;

/// D88 deleted flag value of a sector recorded with a deleted data address
/// mark.
pub const D88_DELETED_MARK: u8 = 0x10;

/// D88 status of a sector read without an error.
pub const D88_STATUS_NORMAL: u8 = 0x00;

/// D88 status of a sector with a deleted data address mark read without an
/// error.
pub const D88_STATUS_DELETED: u8 = 0x10;

/// D88 status of a CRC error in the ID field.
pub const D88_STATUS_ID_CRC_ERROR: u8 = 0xA0;

/// D88 status of a CRC error in the data field.
pub const D88_STATUS_DATA_CRC_ERROR: u8 = 0xB0;

/// D88 status of a missing ID address mark.
pub const D88_STATUS_NO_ID_ADDRESS_MARK: u8 = 0xE0;

/// D88 status of a missing data address mark.
pub const D88_STATUS_NO_DATA_ADDRESS_MARK: u8 = 0xF0;

/// Mask of the status byte bits that hold the result code. The low nibble
/// holds detail bits of the PC-98 disk BIOS result code.
const D88_STATUS_CODE_MASK: u8 = 0xF0;

/// Recorded defect of a sector that a read meets.
///
/// The D88 status byte holds the PC-98 disk BIOS result code (AH) of the read
/// that dumped the sector. The codes A0h, B0h, E0h and F0h are the BIOS codes
/// of the four defects (undoc98 int1b_h.txt). Common Source Code Project and
/// MAME decode A0h and B0h. NP21W passes the byte on as the BIOS AH. Other
/// codes describe no defect of the recorded fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorDefect {
    /// The sector reads without an error.
    None,
    /// The CRC of the ID field does not match (status A0h).
    IdCrcError,
    /// The CRC of the data field does not match (status B0h).
    DataCrcError,
    /// The ID address mark cannot be read (status E0h).
    NoIdAddressMark,
    /// The data address mark is missing (status F0h).
    NoDataAddressMark,
}

/// A single sector parsed from a D88 image.
#[derive(Debug, Clone)]
pub struct D88Sector {
    /// Cylinder (C register).
    pub cylinder: u8,
    /// Head (H register).
    pub head: u8,
    /// Record/sector number (R register).
    pub record: u8,
    /// Size code (N register): actual size = 128 << n.
    pub size_code: u8,
    /// Number of sectors on this track (from sector header).
    pub sector_count: u16,
    /// Recording-density flag (bit 6: 0 = double density, 0x40 = single density).
    pub mfm_flag: u8,
    /// Deleted data flag.
    pub deleted: u8,
    /// FDC result status byte.
    pub status: u8,
    /// Reserved bytes 9-13 of the D88 sector header (preserved for lossless roundtrip).
    pub reserved: [u8; 5],
    /// Sector data.
    pub data: Vec<u8>,
    /// Byte offset of this sector's data within the on-disk image.
    /// Populated by every parser (D88, HDM, NFD); used by `MountedFloppy`
    /// to seek-and-overwrite the sector in the file. `None` for sectors
    /// created by `D88Disk::format_track` until a re-emit + reparse runs.
    pub source_offset: Option<u64>,
}

impl D88Sector {
    /// Returns whether the sector is recorded in MFM.
    pub fn recorded_in_mfm(&self) -> bool {
        self.mfm_flag & D88_SINGLE_DENSITY_FLAG == 0
    }

    /// Returns whether a read in MFM or FM finds the sector. Image formats do
    /// not keep the recording mode of 128-byte sectors reliably. Such a sector
    /// marked as MFM fits both modes.
    pub fn readable_in_mode(&self, mfm: bool) -> bool {
        self.recorded_in_mfm() == mfm || !mfm && self.size_code == 0
    }

    /// Returns whether the data field carries a deleted data address mark.
    pub fn has_deleted_mark(&self) -> bool {
        self.deleted != 0
    }

    /// Returns the recorded defect the status byte describes.
    pub fn defect(&self) -> SectorDefect {
        match self.status & D88_STATUS_CODE_MASK {
            D88_STATUS_ID_CRC_ERROR => SectorDefect::IdCrcError,
            D88_STATUS_DATA_CRC_ERROR => SectorDefect::DataCrcError,
            D88_STATUS_NO_ID_ADDRESS_MARK => SectorDefect::NoIdAddressMark,
            D88_STATUS_NO_DATA_ADDRESS_MARK => SectorDefect::NoDataAddressMark,
            _ => SectorDefect::None,
        }
    }

    /// Records a newly written data field: the deleted flag in the encoding of
    /// the image format, zero for a normal mark, and the status of a field
    /// that reads without an error. A defect of the ID field stays. Returns
    /// whether the deleted flag or the status changed.
    pub fn record_data_field(&mut self, deleted: u8) -> bool {
        let written_status = if deleted != 0 {
            D88_STATUS_DELETED
        } else {
            D88_STATUS_NORMAL
        };
        let status = match self.defect() {
            SectorDefect::IdCrcError | SectorDefect::NoIdAddressMark => self.status,
            SectorDefect::None | SectorDefect::DataCrcError | SectorDefect::NoDataAddressMark => {
                written_status
            }
        };
        let changed = self.deleted != deleted || self.status != status;
        self.deleted = deleted;
        self.status = status;
        changed
    }
}

/// A parsed track containing its sectors.
#[derive(Debug, Clone)]
struct D88Track {
    sectors: Vec<D88Sector>,
    /// Slot of the first sector after the index.
    index_slot: usize,
}

impl D88Track {
    /// Creates a track from the sectors of an image file. A dump can begin at
    /// any sector of a track, and the file records the following sectors in the
    /// order in which they passed the head. A track of one recording mode with
    /// the records from 1 up to its sector count in ascending order has its
    /// index ahead of record 1. Every other track begins at the index.
    fn from_dump(sectors: Vec<D88Sector>) -> Self {
        let first_record = sectors.iter().position(|sector| sector.record == 1);
        let ascends_from = |first_slot: &usize| {
            let (before, after) = sectors.split_at(*first_slot);
            let recorded_in_mfm = after[0].recorded_in_mfm();
            after
                .iter()
                .chain(before)
                .zip(1usize..)
                .all(|(sector, record)| {
                    usize::from(sector.record) == record
                        && sector.recorded_in_mfm() == recorded_in_mfm
                })
        };
        let index_slot = first_record.filter(ascends_from).unwrap_or(0);
        Self {
            sectors,
            index_slot,
        }
    }

    /// Creates a track from the sectors that a format records after the index.
    fn from_format(sectors: Vec<D88Sector>) -> Self {
        Self {
            sectors,
            index_slot: 0,
        }
    }
}

/// Most track slots of a disk whose tracks have the pitch of two cylinders of
/// an 80-cylinder drive: 42 cylinders with 2 heads.
const WIDE_PITCH_TRACK_SLOTS: usize = 84;

/// Returns whether the tracks of a disk have the pitch of two cylinders of an
/// 80-cylinder drive. The media type names a disk with 40 cylinders. A disk of
/// that type with more tracks than such a disk holds has the narrow pitch.
fn has_wide_pitch(media_type: D88MediaType, tracks: &[Option<D88Track>]) -> bool {
    media_type.has_40_cylinders()
        && tracks
            .iter()
            .rposition(Option::is_some)
            .is_none_or(|index| index < WIDE_PITCH_TRACK_SLOTS)
}

/// A parsed D88 disk image.
#[derive(Debug, Clone)]
pub struct D88Disk {
    /// Disk name from header.
    pub name: String,
    /// Write-protect flag.
    pub write_protected: bool,
    /// Media type.
    pub media_type: D88MediaType,
    /// Parsed tracks indexed by track number (cylinder*2 + head).
    tracks: Vec<Option<D88Track>>,
    /// Order of the track table in the image file.
    track_order: TrackOrder,
    /// Whether each track covers two cylinders of an 80-cylinder drive.
    wide_pitch: bool,
}

impl D88Disk {
    /// Constructs a D88Disk from pre-built sector vectors.
    ///
    /// Each entry in `track_sectors` corresponds to a track index
    /// (cylinder * 2 + head). `None` means the track is empty. A disk with a
    /// single-sided media type and no track on side 1 serializes with one table
    /// slot for each cylinder.
    pub fn from_tracks(
        name: String,
        write_protected: bool,
        media_type: D88MediaType,
        track_sectors: Vec<Option<Vec<D88Sector>>>,
    ) -> Self {
        let tracks: Vec<Option<D88Track>> = track_sectors
            .into_iter()
            .map(|opt| opt.map(D88Track::from_dump))
            .collect();
        let uses_side_1 = tracks.iter().skip(1).step_by(2).any(Option::is_some);
        let track_order = if media_type.is_single_sided() && !uses_side_1 {
            TrackOrder::Cylinder
        } else {
            TrackOrder::CylinderAndHead
        };

        D88Disk {
            name,
            write_protected,
            media_type,
            wide_pitch: has_wide_pitch(media_type, &tracks),
            tracks,
            track_order,
        }
    }

    /// Parses a D88 disk image from raw bytes.
    ///
    /// The track table of an image with a single-sided media type holds one
    /// slot for each cylinder or one slot for each cylinder and head. The
    /// parser detects the order and indexes the tracks by cylinder * 2 + head.
    ///
    /// The size fields of the sector headers give the layout of a track. Some
    /// dumps give a sector without a readable data field the size zero and
    /// still store its slot. When the size fields lead past the end of the
    /// track, a track whose area is filled exactly by slots of nominal length
    /// for the size zero sectors parses with that layout. A track that fits
    /// neither layout keeps the layout of the size fields, or gives an error
    /// when that layout leads past the end of the image.
    #[allow(clippy::needless_range_loop)]
    pub fn from_bytes(data: &[u8]) -> Result<Self, D88Error> {
        if data.len() < HEADER_SIZE {
            return Err(D88Error::TooSmall);
        }

        // Parse name (first 17 bytes, null-terminated).
        let name_end = data[..17].iter().position(|&b| b == 0).unwrap_or(17);
        let name = String::from_utf8_lossy(&data[..name_end]).into_owned();

        let write_protected = data[0x1A] & 0x10 != 0;

        let media_type = D88MediaType::from_code(data[0x1B] >> 4)
            .ok_or(D88Error::UnknownMediaType(data[0x1B]))?;

        let disk_size = u32::from_le_bytes([data[0x1C], data[0x1D], data[0x1E], data[0x1F]]);
        if disk_size as usize != data.len() {
            return Err(D88Error::SizeMismatch {
                header: disk_size,
                actual: data.len(),
            });
        }

        // Parse track pointers.
        let mut track_offsets = [0u32; TRACK_MAX];
        for i in 0..TRACK_MAX {
            let base = 0x20 + i * 4;
            track_offsets[i] =
                u32::from_le_bytes([data[base], data[base + 1], data[base + 2], data[base + 3]]);
        }

        // Parse each track's sectors.
        let mut slots: Vec<Option<D88Track>> = vec![None; TRACK_MAX];

        for (track_idx, &offset) in track_offsets.iter().enumerate() {
            if offset == 0 {
                continue;
            }
            let track_start = offset as usize;
            let track_end = Self::find_track_end(&track_offsets, offset, disk_size);
            let sized_walk = Self::parse_track(data, track_start, track_end, false);
            let fits_track = matches!(&sized_walk, Ok((_, walk_end)) if *walk_end <= track_end);
            let slot_walk = if fits_track {
                None
            } else {
                Self::parse_track(data, track_start, track_end, true)
                    .ok()
                    .filter(|(sectors, walk_end)| {
                        *walk_end == track_end
                            && sectors
                                .first()
                                .is_some_and(|first| first.sector_count as usize == sectors.len())
                    })
            };
            let (sectors, _) = match slot_walk {
                Some(walk) => walk,
                None => sized_walk.map_err(|error_offset| D88Error::TruncatedSector {
                    track: track_idx,
                    offset: error_offset,
                })?,
            };

            if !sectors.is_empty() {
                slots[track_idx] = Some(D88Track::from_dump(sectors));
            }
        }

        let track_order = if media_type.is_single_sided() {
            TrackOrder::detect(&slots.iter().map(Option::as_ref).collect::<Vec<_>>())
        } else {
            TrackOrder::CylinderAndHead
        };
        let mut tracks: Vec<Option<D88Track>> = vec![None; track_order.track_index(TRACK_MAX)];
        for (slot, track) in slots.into_iter().enumerate() {
            tracks[track_order.track_index(slot)] = track;
        }

        Ok(D88Disk {
            name,
            write_protected,
            media_type,
            wide_pitch: has_wide_pitch(media_type, &tracks),
            tracks,
            track_order,
        })
    }

    /// Walks the sector headers of a track and returns its sectors and the
    /// offset after the last one. The size field of a header gives the length
    /// of the data that follows it. With `nominal_empty_slots`, a size field of
    /// zero stands for a slot with the nominal length of the size code, and the
    /// sector holds the bytes of the slot. Returns the offset of the header
    /// whose data extends past the end of the image as the error.
    fn parse_track(
        data: &[u8],
        track_start: usize,
        track_end: usize,
        nominal_empty_slots: bool,
    ) -> Result<(Vec<D88Sector>, usize), usize> {
        let mut pos = track_start;
        let mut sectors = Vec::new();

        while pos + SECTOR_HEADER_SIZE <= data.len() && pos < track_end {
            let size_code = data[pos + 3];
            let sector_count = u16::from_le_bytes([data[pos + 4], data[pos + 5]]);
            let mut reserved = [0u8; 5];
            reserved.copy_from_slice(&data[pos + 9..pos + 14]);
            let size_field = u16::from_le_bytes([data[pos + 0x0E], data[pos + 0x0F]]) as usize;
            let data_size = if size_field == 0 && nominal_empty_slots {
                128usize << size_code.min(MAX_SIZE_CODE)
            } else {
                size_field
            };

            let data_start = pos + SECTOR_HEADER_SIZE;
            let data_end = data_start + data_size;
            let sector_data = data.get(data_start..data_end).ok_or(pos)?.to_vec();

            sectors.push(D88Sector {
                cylinder: data[pos],
                head: data[pos + 1],
                record: data[pos + 2],
                size_code,
                sector_count,
                mfm_flag: data[pos + 6],
                deleted: data[pos + 7],
                status: data[pos + 8],
                reserved,
                data: sector_data,
                source_offset: Some(data_start as u64),
            });

            pos = data_end;

            if sectors.len() >= sector_count as usize && sector_count > 0 {
                break;
            }
        }

        Ok((sectors, pos))
    }

    /// Finds the sector matching the given C/H/R/N on the appropriate track.
    pub fn find_sector(
        &self,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&D88Sector> {
        let track_index = (cylinder as usize) * 2 + head as usize;
        self.find_sector_near_track_index(track_index, cylinder, head, record, size_code)
    }

    /// Finds a sector by C/H/R/N, preferring the exact physical track index.
    pub fn find_sector_on_track_index(
        &self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&D88Sector> {
        let track = self.tracks.get(track_index)?.as_ref()?;
        track.sectors.iter().find(|sector| {
            sector.cylinder == cylinder
                && sector.head == head
                && sector.record == record
                && sector.size_code == size_code
        })
    }

    /// Finds a sector by C/H/R/N near the provided physical track index.
    ///
    /// Some protected dumps place logical tracks at non-canonical pointer
    /// indices. This method preserves physical-track locality by searching
    /// outward from `track_index` instead of globally.
    pub fn find_sector_near_track_index(
        &self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&D88Sector> {
        if track_index >= self.tracks.len() {
            return None;
        }
        if let Some(sector) =
            self.find_sector_on_track_index(track_index, cylinder, head, record, size_code)
        {
            return Some(sector);
        }

        for distance in 1..self.tracks.len() {
            if let Some(upper) = track_index.checked_add(distance)
                && upper < self.tracks.len()
                && let Some(sector) =
                    self.find_sector_on_track_index(upper, cylinder, head, record, size_code)
            {
                return Some(sector);
            }
            if let Some(lower) = track_index.checked_sub(distance)
                && let Some(sector) =
                    self.find_sector_on_track_index(lower, cylinder, head, record, size_code)
            {
                return Some(sector);
            }
        }

        None
    }

    /// Finds a sector by C/H/R/N near the provided physical track index and
    /// returns its track index and its position in the image file. On the
    /// track of the sector, a copy with a readable ID address mark wins over a
    /// copy without one.
    pub fn find_readable_sector_slot_near_track_index(
        &self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<(usize, usize)> {
        let target =
            self.find_target_track_index(track_index, cylinder, head, record, size_code)?;
        let track = self.tracks.get(target)?.as_ref()?;
        let mut matching = track.sectors.iter().enumerate().filter(|(_, sector)| {
            sector.cylinder == cylinder
                && sector.head == head
                && sector.record == record
                && sector.size_code == size_code
        });
        let (first, first_sector) = matching.next()?;
        if first_sector.defect() != SectorDefect::NoIdAddressMark {
            return Some((target, first));
        }
        let slot = matching
            .find(|(_, sector)| sector.defect() != SectorDefect::NoIdAddressMark)
            .map_or(first, |(slot, _)| slot);
        Some((target, slot))
    }

    /// Finds the first sector that `accepts` takes, searching outward from the
    /// provided physical track index, and returns its track index and its
    /// position in the image file.
    pub fn find_slot_near_track_index(
        &self,
        track_index: usize,
        accepts: impl Fn(&D88Sector) -> bool,
    ) -> Option<(usize, usize)> {
        if track_index >= self.tracks.len() {
            return None;
        }
        (0..self.tracks.len())
            .flat_map(|distance| {
                [
                    track_index.checked_add(distance),
                    track_index.checked_sub(distance),
                ]
            })
            .flatten()
            .find_map(|index| {
                let track = self.tracks.get(index)?.as_ref()?;
                let slot = track.sectors.iter().position(&accepts)?;
                Some((index, slot))
            })
    }

    /// Finds a sector by C/H/R near the provided physical track index, ignoring
    /// the size code. Mirrors [`Self::find_sector_near_track_index`] but matches
    /// on the sector ID alone.
    pub fn find_sector_id_near_track_index(
        &self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
    ) -> Option<&D88Sector> {
        let (index, slot) = self.find_slot_near_track_index(track_index, |sector| {
            sector.cylinder == cylinder && sector.head == head && sector.record == record
        })?;
        self.sector_at_index(index, slot)
    }

    /// Returns the sector of a track at the given position in the image file.
    pub fn sector_at_index(&self, track_index: usize, sector_index: usize) -> Option<&D88Sector> {
        let track = self.tracks.get(track_index)?.as_ref()?;
        if track.sectors.is_empty() {
            return None;
        }
        let idx = sector_index % track.sectors.len();
        Some(&track.sectors[idx])
    }

    /// Returns a mutable reference to the sector of a track at the given
    /// position in the image file.
    pub fn sector_at_index_mut(
        &mut self,
        track_index: usize,
        sector_index: usize,
    ) -> Option<&mut D88Sector> {
        let track = self.tracks.get_mut(track_index)?.as_mut()?;
        if track.sectors.is_empty() {
            return None;
        }
        let idx = sector_index % track.sectors.len();
        Some(&mut track.sectors[idx])
    }

    /// Finds the sector matching C/H/R/N on the given track index, returning a mutable reference.
    pub fn find_sector_on_track_index_mut(
        &mut self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&mut D88Sector> {
        let track = self.tracks.get_mut(track_index)?.as_mut()?;
        track.sectors.iter_mut().find(|sector| {
            sector.cylinder == cylinder
                && sector.head == head
                && sector.record == record
                && sector.size_code == size_code
        })
    }

    /// Finds a sector by C/H/R/N near the provided physical track index,
    /// returning a mutable reference. Uses a two-pass approach: first locates
    /// the target track index immutably, then gets a mutable reference.
    pub fn find_sector_near_track_index_mut(
        &mut self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<&mut D88Sector> {
        let target =
            self.find_target_track_index(track_index, cylinder, head, record, size_code)?;
        self.find_sector_on_track_index_mut(target, cylinder, head, record, size_code)
    }

    /// Locates which track index holds a sector matching C/H/R/N,
    /// searching outward from `track_index`.
    fn find_target_track_index(
        &self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<usize> {
        if track_index >= self.tracks.len() {
            return None;
        }
        if self
            .find_sector_on_track_index(track_index, cylinder, head, record, size_code)
            .is_some()
        {
            return Some(track_index);
        }
        for distance in 1..self.tracks.len() {
            if let Some(upper) = track_index.checked_add(distance)
                && upper < self.tracks.len()
                && self
                    .find_sector_on_track_index(upper, cylinder, head, record, size_code)
                    .is_some()
            {
                return Some(upper);
            }
            if let Some(lower) = track_index.checked_sub(distance)
                && self
                    .find_sector_on_track_index(lower, cylinder, head, record, size_code)
                    .is_some()
            {
                return Some(lower);
            }
        }
        None
    }

    /// Formats a track by replacing its sectors with new ones.
    ///
    /// Each entry in `chrn` is a `(cylinder, head, record, size_code)` tuple
    /// describing one sector. The data area of each sector is filled with
    /// `fill_byte`. `mfm` names the recording mode of the track.
    ///
    /// A format of side 1 turns a single-sided disk into the double-sided media
    /// type of the same density. Its track table then has one slot for each
    /// cylinder and head.
    pub fn format_track(
        &mut self,
        track_index: usize,
        chrn: &[(u8, u8, u8, u8)],
        data_n: u8,
        fill_byte: u8,
        mfm: bool,
    ) {
        if track_index >= self.tracks.len() {
            self.tracks.resize_with(track_index + 1, || None);
        }
        let sector_size = 128usize << (data_n as usize).min(7);
        let sector_count = chrn.len() as u16;
        let mfm_flag = if mfm { 0x00 } else { D88_SINGLE_DENSITY_FLAG };
        let sectors = chrn
            .iter()
            .map(|&(c, h, r, n)| D88Sector {
                cylinder: c,
                head: h,
                record: r,
                size_code: n,
                sector_count,
                mfm_flag,
                deleted: 0x00,
                status: 0x00,
                reserved: [0u8; 5],
                data: vec![fill_byte; sector_size],
                source_offset: None,
            })
            .collect();
        self.tracks[track_index] = Some(D88Track::from_format(sectors));
        if track_index % 2 == 1 {
            self.media_type = self.media_type.double_sided();
            self.track_order = TrackOrder::CylinderAndHead;
        }
    }

    /// Returns the tracks with sectors in the slots of a track table with the
    /// given order.
    fn table_slots(&self, track_order: TrackOrder) -> Vec<Option<&D88Track>> {
        (0..TRACK_MAX)
            .map(|slot| {
                self.tracks
                    .get(track_order.track_index(slot))
                    .and_then(Option::as_ref)
                    .filter(|track| !track.sectors.is_empty())
            })
            .collect()
    }

    /// Returns the media type and the track order of the serialized image. A
    /// single-sided disk whose own track table parses with another order takes
    /// the double-sided media type, which has a fixed order.
    fn serialized_layout(&self) -> (D88MediaType, TrackOrder) {
        if self.media_type.is_single_sided()
            && TrackOrder::detect(&self.table_slots(self.track_order)) != self.track_order
        {
            (self.media_type.double_sided(), TrackOrder::CylinderAndHead)
        } else {
            (self.media_type, self.track_order)
        }
    }

    /// Returns whether the track table of the serialized image has a slot for
    /// every track with sectors.
    pub(crate) fn is_representable(&self) -> bool {
        let (_, track_order) = self.serialized_layout();
        self.tracks
            .iter()
            .skip(track_order.track_index(TRACK_MAX))
            .flatten()
            .all(|track| track.sectors.is_empty())
    }

    /// Serializes the disk image back to the D88 binary format. A parse of the
    /// image gives every track the same track index. The image leaves out the
    /// tracks past the end of the track table.
    pub fn to_bytes(&self) -> Vec<u8> {
        let (media_type, track_order) = self.serialized_layout();
        let mut track_blobs: Vec<Option<Vec<u8>>> = Vec::with_capacity(TRACK_MAX);
        for track in self.table_slots(track_order) {
            match track {
                Some(track) => {
                    let mut blob = Vec::new();
                    for sector in &track.sectors {
                        let mut header = [0u8; SECTOR_HEADER_SIZE];
                        header[0] = sector.cylinder;
                        header[1] = sector.head;
                        header[2] = sector.record;
                        header[3] = sector.size_code;
                        header[4..6].copy_from_slice(&sector.sector_count.to_le_bytes());
                        header[6] = sector.mfm_flag;
                        header[7] = sector.deleted;
                        header[8] = sector.status;
                        header[9..14].copy_from_slice(&sector.reserved);
                        let data_size = sector.data.len() as u16;
                        header[0x0E..0x10].copy_from_slice(&data_size.to_le_bytes());
                        blob.extend_from_slice(&header);
                        blob.extend_from_slice(&sector.data);
                    }
                    track_blobs.push(Some(blob));
                }
                None => track_blobs.push(None),
            }
        }

        let mut offset = HEADER_SIZE as u32;
        let mut track_offsets = [0u32; TRACK_MAX];
        for (i, blob_opt) in track_blobs.iter().enumerate() {
            if let Some(blob) = blob_opt {
                track_offsets[i] = offset;
                offset += blob.len() as u32;
            }
        }
        let disk_size = offset;

        let mut image = vec![0u8; HEADER_SIZE];

        let name_bytes = self.name.as_bytes();
        let copy_len = name_bytes.len().min(16);
        image[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

        if self.write_protected {
            image[0x1A] = 0x10;
        }

        image[0x1B] = media_type.media_byte();

        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());

        for (i, &off) in track_offsets.iter().enumerate() {
            let base = 0x20 + i * 4;
            image[base..base + 4].copy_from_slice(&off.to_le_bytes());
        }

        for blob in track_blobs.iter().flatten() {
            image.extend_from_slice(blob);
        }

        image
    }

    /// Returns the index of the track under a head of a drive with the track
    /// pitch `drive_pitch`. The image numbers its tracks by the cylinders of the
    /// disk. A wide head on a narrow pitch disk covers two tracks and reads the
    /// first one.
    pub fn track_index_under_head(
        &self,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
    ) -> usize {
        let drive_cylinder = usize::from(drive_cylinder);
        let cylinder = match (drive_pitch, self.wide_pitch) {
            (TrackPitch::Narrow, false)
            | (TrackPitch::Wide, true)
            | (TrackPitch::Disk, false | true) => drive_cylinder,
            (TrackPitch::Narrow, true) => drive_cylinder / 2,
            (TrackPitch::Wide, false) => drive_cylinder * 2,
        };
        cylinder * 2 + usize::from(head)
    }

    /// Returns the index of the second track that a wide head covers on a narrow
    /// pitch disk. All other heads cover one track.
    pub(crate) fn second_track_index_under_head(
        &self,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
    ) -> Option<usize> {
        match (drive_pitch, self.wide_pitch) {
            (TrackPitch::Wide, false) => {
                Some((usize::from(drive_cylinder) * 2 + 1) * 2 + usize::from(head))
            }
            (TrackPitch::Narrow | TrackPitch::Disk, false | true) | (TrackPitch::Wide, true) => {
                None
            }
        }
    }

    /// Returns the index of the track that a format under a head of a drive with
    /// the track pitch `drive_pitch` replaces.
    ///
    /// On an odd cylinder of a wide pitch disk, a narrow head first gives the
    /// disk the narrow pitch. The two drive cylinders of each track then have a
    /// track of their own. A wide head on a narrow pitch disk erases the second
    /// track it covers.
    pub fn prepare_format_under_head(
        &mut self,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
    ) -> usize {
        match drive_pitch {
            TrackPitch::Narrow => {
                if self.wide_pitch && drive_cylinder % 2 == 1 {
                    self.narrow_pitch();
                }
            }
            TrackPitch::Wide => {
                if let Some(track) = self
                    .second_track_index_under_head(drive_cylinder, head, drive_pitch)
                    .and_then(|track_index| self.tracks.get_mut(track_index))
                {
                    *track = None;
                }
            }
            TrackPitch::Disk => {}
        }
        self.track_index_under_head(drive_cylinder, head, drive_pitch)
    }

    /// Turns a wide pitch disk into a disk with 80 cylinders. The tracks of
    /// each cylinder go to the first of its two drive cylinders.
    fn narrow_pitch(&mut self) {
        self.tracks.truncate(self.track_slot_count());
        let wide_tracks = std::mem::take(&mut self.tracks);
        self.tracks.resize_with(wide_tracks.len() * 2, || None);
        for (track_index, track) in wide_tracks.into_iter().enumerate() {
            let (cylinder, head) = (track_index / 2, track_index % 2);
            let drive_cylinder = cylinder * 2;
            self.tracks[drive_cylinder * 2 + head] = track;
        }
        self.media_type = self.media_type.with_80_cylinders();
        self.wide_pitch = false;
    }

    /// Returns whether every track slot holds the number of sectors that
    /// `expected_count` gives for its track index.
    pub(crate) fn has_sector_counts(&self, expected_count: impl Fn(usize) -> usize) -> bool {
        (0..self.track_slot_count())
            .all(|track_index| self.sector_count(track_index) == expected_count(track_index))
    }

    /// Returns the total number of track slots (cylinder * 2 + head).
    pub fn track_slot_count(&self) -> usize {
        self.tracks
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |index| index + 1)
    }

    /// Returns the number of sectors on the specified track.
    pub fn sector_count(&self, track_index: usize) -> usize {
        self.tracks
            .get(track_index)
            .and_then(|t| t.as_ref())
            .map(|t| t.sectors.len())
            .unwrap_or(0)
    }

    /// Returns the slots of the sectors on a track in the order in which they
    /// pass the head after the index.
    pub fn slots_from_index(&self, track_index: usize) -> impl Iterator<Item = usize> {
        let (index_slot, count) = self
            .tracks
            .get(track_index)
            .and_then(Option::as_ref)
            .map_or((0, 0), |track| (track.index_slot, track.sectors.len()));
        (index_slot..count).chain(0..index_slot)
    }

    /// Copies the place of the index on each track from a disk with the same
    /// sectors.
    pub(crate) fn copy_index_slots(&mut self, source: &D88Disk) {
        for (track, source) in self.tracks.iter_mut().zip(&source.tracks) {
            if let (Some(track), Some(source)) = (track, source)
                && track.sectors.len() == source.sectors.len()
            {
                track.index_slot = source.index_slot;
            }
        }
    }

    /// Returns the slots of the sectors on a track that are recorded in MFM or
    /// in FM, in the order in which they pass the head after the index.
    pub fn slots_in_mode_from_index(&self, track_index: usize, mfm: bool) -> Vec<usize> {
        self.slots_from_index(track_index)
            .filter(|&slot| {
                self.sector_at_index(track_index, slot)
                    .is_some_and(|sector| sector.recorded_in_mfm() == mfm)
            })
            .collect()
    }

    /// Returns the slots of the sectors on a track that are recorded in MFM or in
    /// FM, in the order of the image file.
    pub fn slots_in_mode(&self, track_index: usize, mfm: bool) -> Vec<usize> {
        let sectors = self
            .tracks
            .get(track_index)
            .and_then(Option::as_ref)
            .map_or(&[][..], |track| track.sectors.as_slice());
        (0..sectors.len())
            .filter(|&slot| sectors[slot].recorded_in_mfm() == mfm)
            .collect()
    }

    fn find_track_end(offsets: &[u32; TRACK_MAX], current: u32, disk_size: u32) -> usize {
        let mut end = disk_size;
        for &off in offsets {
            if off > current && off < end {
                end = off;
            }
        }
        end as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::floppy::test_support::{ModeSector, build_mode_track, build_single_sided_d88};

    /// Builds a minimal D88 image with one track (track 0) containing
    /// the given sectors.
    fn build_test_d88(media_type: u8, sectors: &[(u8, u8, u8, u8, &[u8])]) -> Vec<u8> {
        let mut image = vec![0u8; HEADER_SIZE];

        let name = b"TEST";
        image[..name.len()].copy_from_slice(name);

        image[0x1B] = media_type;

        // Build track 0 data.
        let track_offset = HEADER_SIZE as u32;
        // Set track pointer 0.
        image[0x20..0x24].copy_from_slice(&track_offset.to_le_bytes());

        let mut track_data = Vec::new();
        for &(c, h, r, n, data) in sectors {
            // Sector header (16 bytes).
            let mut header = [0u8; SECTOR_HEADER_SIZE];
            header[0] = c;
            header[1] = h;
            header[2] = r;
            header[3] = n;
            let sc = sectors.len() as u16;
            header[4..6].copy_from_slice(&sc.to_le_bytes());
            header[6] = 0x00; // MFM flag
            header[7] = 0x00; // deleted
            header[8] = 0x00; // status (OK)
            let data_size = data.len() as u16;
            header[0x0E..0x10].copy_from_slice(&data_size.to_le_bytes());
            track_data.extend_from_slice(&header);
            track_data.extend_from_slice(data);
        }

        image.extend_from_slice(&track_data);

        let disk_size = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());

        image
    }

    /// Builds a minimal D88 image where one logical track is stored at an
    /// arbitrary track pointer index.
    fn build_test_d88_with_track_index(
        media_type: u8,
        track_index: usize,
        sectors: &[(u8, u8, u8, u8, &[u8])],
    ) -> Vec<u8> {
        assert!(track_index < TRACK_MAX);
        let mut image = vec![0u8; HEADER_SIZE];

        let name = b"TEST";
        image[..name.len()].copy_from_slice(name);
        image[0x1B] = media_type;

        let track_offset = HEADER_SIZE as u32;
        let pointer_base = 0x20 + track_index * 4;
        image[pointer_base..pointer_base + 4].copy_from_slice(&track_offset.to_le_bytes());

        let mut track_data = Vec::new();
        for &(cylinder, head, record, size_code, data) in sectors {
            let mut header = [0u8; SECTOR_HEADER_SIZE];
            header[0] = cylinder;
            header[1] = head;
            header[2] = record;
            header[3] = size_code;
            let sector_count = sectors.len() as u16;
            header[4..6].copy_from_slice(&sector_count.to_le_bytes());
            header[6] = 0x00;
            header[7] = 0x00;
            header[8] = 0x00;
            let data_size = data.len() as u16;
            header[0x0E..0x10].copy_from_slice(&data_size.to_le_bytes());
            track_data.extend_from_slice(&header);
            track_data.extend_from_slice(data);
        }

        image.extend_from_slice(&track_data);
        let disk_size = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
        image
    }

    #[test]
    fn parse_minimal_2hd_image() {
        let sector_data = vec![0xAA; 1024];
        let image = build_test_d88(0x20, &[(0, 0, 1, 3, &sector_data)]);
        let disk = D88Disk::from_bytes(&image).unwrap();

        assert_eq!(disk.name, "TEST");
        assert_eq!(disk.media_type, D88MediaType::Disk2HD);
        assert!(!disk.write_protected);
    }

    #[test]
    fn find_sector_by_chrs() {
        let data1 = vec![0x11; 512];
        let data2 = vec![0x22; 512];
        let data3 = vec![0x33; 512];
        let image = build_test_d88(
            0x20,
            &[
                (0, 0, 1, 2, &data1),
                (0, 0, 2, 2, &data2),
                (0, 0, 3, 2, &data3),
            ],
        );
        let disk = D88Disk::from_bytes(&image).unwrap();

        let s = disk.find_sector(0, 0, 2, 2).unwrap();
        assert_eq!(s.record, 2);
        assert_eq!(s.data[0], 0x22);

        assert!(disk.find_sector(0, 0, 4, 2).is_none());
    }

    #[test]
    fn find_sector_falls_back_for_non_canonical_track_pointer_layout() {
        let sector_data = vec![0x5A; 1024];
        let image =
            build_test_d88_with_track_index(0x20, 5, &[(0, 1, 1, 3, sector_data.as_slice())]);
        let disk = D88Disk::from_bytes(&image).unwrap();

        // Canonical index for C=0,H=1 is 1, but this image stores the track
        // at pointer index 5 to emulate non-canonical/protected layouts.
        assert_eq!(disk.sector_count(1), 0);
        assert_eq!(disk.sector_count(5), 1);

        let sector = disk.find_sector(0, 1, 1, 3).unwrap();
        assert_eq!(sector.cylinder, 0);
        assert_eq!(sector.head, 1);
        assert_eq!(sector.record, 1);
        assert_eq!(sector.size_code, 3);
        assert_eq!(sector.data[0], 0x5A);
    }

    #[test]
    fn find_sector_near_track_index_preserves_duplicate_track_variant() {
        let mut image = vec![0u8; HEADER_SIZE];
        image[..4].copy_from_slice(b"TEST");
        image[0x1B] = 0x20; // 2HD

        let append_single_sector_track =
            |image: &mut Vec<u8>, pointer_index: usize, fill: u8| -> usize {
                let track_offset = image.len() as u32;
                let pointer_base = 0x20 + pointer_index * 4;
                image[pointer_base..pointer_base + 4].copy_from_slice(&track_offset.to_le_bytes());

                let mut header = [0u8; SECTOR_HEADER_SIZE];
                header[0] = 0; // C
                header[1] = 1; // H
                header[2] = 1; // R
                header[3] = 3; // N (1024 bytes)
                header[4..6].copy_from_slice(&1u16.to_le_bytes());
                header[0x0E..0x10].copy_from_slice(&1024u16.to_le_bytes());

                image.extend_from_slice(&header);
                image.extend_from_slice(&vec![fill; 1024]);
                track_offset as usize
            };

        let _track2_offset = append_single_sector_track(&mut image, 2, 0xAA);
        let _track3_offset = append_single_sector_track(&mut image, 3, 0xBB);

        let disk_size = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());

        let disk = D88Disk::from_bytes(&image).unwrap();

        assert_eq!(
            disk.find_sector_on_track_index(2, 0, 1, 1, 3).unwrap().data[0],
            0xAA
        );
        assert_eq!(
            disk.find_sector_on_track_index(3, 0, 1, 1, 3).unwrap().data[0],
            0xBB
        );

        assert_eq!(
            disk.find_sector_near_track_index(2, 0, 1, 1, 3)
                .unwrap()
                .data[0],
            0xAA
        );
        assert_eq!(
            disk.find_sector_near_track_index(3, 0, 1, 1, 3)
                .unwrap()
                .data[0],
            0xBB
        );
    }

    #[test]
    fn find_readable_sector_prefers_a_copy_with_a_readable_id_address_mark() {
        let sector = |status: u8, fill: u8| D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 1,
            sector_count: 2,
            mfm_flag: 0x00,
            deleted: 0x00,
            status,
            reserved: [0; 5],
            data: vec![fill; 256],
            source_offset: None,
        };
        let disk = D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(vec![
                sector(D88_STATUS_NO_ID_ADDRESS_MARK, 0xEE),
                sector(D88_STATUS_NORMAL, 0x11),
            ])],
        );
        let unreadable = D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(vec![sector(D88_STATUS_NO_ID_ADDRESS_MARK, 0xEE)])],
        );

        assert_eq!(
            disk.find_readable_sector_slot_near_track_index(0, 0, 0, 1, 1),
            Some((0, 1))
        );
        assert_eq!(
            unreadable.find_readable_sector_slot_near_track_index(0, 0, 0, 1, 1),
            Some((0, 0))
        );
        assert_eq!(
            disk.find_readable_sector_slot_near_track_index(0, 0, 0, 2, 1),
            None
        );
    }

    #[test]
    fn sector_at_index_wraps() {
        let data = vec![0xBB; 256];
        let image = build_test_d88(
            0x20,
            &[
                (0, 0, 1, 1, &data),
                (0, 0, 2, 1, &data),
                (0, 0, 3, 1, &data),
            ],
        );
        let disk = D88Disk::from_bytes(&image).unwrap();

        // Track 0 = cylinder 0, head 0 -> index 0.
        assert_eq!(disk.sector_count(0), 3);
        assert_eq!(disk.sector_at_index(0, 0).unwrap().record, 1);
        assert_eq!(disk.sector_at_index(0, 1).unwrap().record, 2);
        assert_eq!(disk.sector_at_index(0, 2).unwrap().record, 3);
        // Wraps around.
        assert_eq!(disk.sector_at_index(0, 3).unwrap().record, 1);
    }

    #[test]
    fn empty_track_returns_none() {
        let data = vec![0xCC; 512];
        let image = build_test_d88(0x20, &[(0, 0, 1, 2, &data)]);
        let disk = D88Disk::from_bytes(&image).unwrap();

        // Track 1 has no data.
        assert_eq!(disk.sector_count(1), 0);
        assert!(disk.sector_at_index(1, 0).is_none());
    }

    #[test]
    fn too_small_image_rejected() {
        let image = vec![0u8; 100];
        assert!(matches!(
            D88Disk::from_bytes(&image),
            Err(D88Error::TooSmall)
        ));
    }

    #[test]
    fn size_mismatch_rejected() {
        let mut image = vec![0u8; HEADER_SIZE];
        image[0x1B] = 0x20;
        // Set disk size to something different from actual size.
        let wrong_size = 9999u32;
        image[0x1C..0x20].copy_from_slice(&wrong_size.to_le_bytes());
        assert!(matches!(
            D88Disk::from_bytes(&image),
            Err(D88Error::SizeMismatch { .. })
        ));
    }

    #[test]
    fn write_protect_flag() {
        let image = build_test_d88(0x20, &[(0, 0, 1, 2, &[0; 512])]);
        let disk = D88Disk::from_bytes(&image).unwrap();
        assert!(!disk.write_protected);

        let mut wp_image = image.clone();
        wp_image[0x1A] = 0x10;
        let disk = D88Disk::from_bytes(&wp_image).unwrap();
        assert!(disk.write_protected);
    }

    #[test]
    fn to_bytes_roundtrip() {
        let mut sectors = Vec::new();
        for r in 1..=8 {
            let mut data = vec![0u8; 1024];
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = (r as usize).wrapping_add(i) as u8;
            }
            sectors.push((0u8, 0u8, r, 3u8, data));
        }
        let sector_refs: Vec<(u8, u8, u8, u8, &[u8])> = sectors
            .iter()
            .map(|(c, h, r, n, d)| (*c, *h, *r, *n, d.as_slice()))
            .collect();
        let image = build_test_d88(0x20, &sector_refs);
        let disk = D88Disk::from_bytes(&image).unwrap();

        let serialized = disk.to_bytes();
        assert_eq!(serialized, image);
    }

    /// Builds an image with two tracks of 256 byte slots. The size field of
    /// the second sector of track 0 is zero and its slot holds FFh bytes.
    fn build_test_d88_with_zero_size_field() -> Vec<u8> {
        let mut sectors = [[0xFFu8; 256]; 3];
        sectors[0].fill(0x11);
        sectors[2].fill(0x33);
        let mut image = build_test_d88(
            0x00,
            &[
                (0x26, 0, 1, 1, &sectors[0]),
                (0x26, 0, 2, 1, &sectors[1]),
                (0x26, 0, 3, 1, &sectors[2]),
            ],
        );
        let second_header = HEADER_SIZE + SECTOR_HEADER_SIZE + 256;
        image[second_header + 0x08] = D88_STATUS_ID_CRC_ERROR;
        image[second_header + 0x0E..second_header + 0x10].fill(0);

        let next_track = image.len() as u32;
        image[0x24..0x28].copy_from_slice(&next_track.to_le_bytes());
        let mut header = [0u8; SECTOR_HEADER_SIZE];
        header[..5].copy_from_slice(&[0x26, 1, 1, 1, 1]);
        header[0x0F] = 1;
        image.extend_from_slice(&header);
        image.extend_from_slice(&[0x44; 256]);
        let disk_size = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
        image
    }

    #[test]
    fn zero_size_field_with_a_stored_slot_keeps_all_sectors() {
        let image = build_test_d88_with_zero_size_field();
        let disk = D88Disk::from_bytes(&image).unwrap();

        assert_eq!(disk.sector_count(0), 3);
        assert_eq!(disk.sector_count(1), 1);
        let sector = disk.sector_at_index(0, 1).unwrap();
        assert_eq!(sector.record, 2);
        assert_eq!(sector.defect(), SectorDefect::IdCrcError);
        assert_eq!(sector.data, [0xFF; 256]);
        let sector = disk.sector_at_index(0, 2).unwrap();
        assert_eq!((sector.record, sector.data[0]), (3, 0x33));
        let data_start = HEADER_SIZE + 2 * (SECTOR_HEADER_SIZE + 256) + SECTOR_HEADER_SIZE;
        assert_eq!(sector.source_offset, Some(data_start as u64));
    }

    #[test]
    fn saved_zero_size_field_records_the_slot_length() {
        let image = build_test_d88_with_zero_size_field();
        let disk = D88Disk::from_bytes(&image).unwrap();

        let saved = disk.to_bytes();
        let mut expected = image;
        let second_header = HEADER_SIZE + SECTOR_HEADER_SIZE + 256;
        expected[second_header + 0x0F] = 1;
        assert_eq!(saved, expected);

        let reloaded = D88Disk::from_bytes(&saved).unwrap();
        assert_eq!(reloaded.sector_count(0), 3);
        assert_eq!(
            reloaded.sector_at_index(0, 1).unwrap().defect(),
            SectorDefect::IdCrcError
        );
        assert_eq!(reloaded.to_bytes(), saved);
    }

    #[test]
    fn zero_size_field_in_front_of_a_large_image_keeps_all_sectors() {
        let mut image = build_test_d88_with_zero_size_field();
        image.resize(image.len() + 0x11000, 0);
        let disk_size = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());

        let disk = D88Disk::from_bytes(&image).unwrap();
        let records: Vec<u8> = (0..disk.sector_count(0))
            .map(|slot| disk.sector_at_index(0, slot).unwrap().record)
            .collect();
        assert_eq!(records, [1, 2, 3]);

        for slot in 0..3 {
            image[HEADER_SIZE + slot * (SECTOR_HEADER_SIZE + 256) + 4] = 4;
        }
        let disk = D88Disk::from_bytes(&image).unwrap();
        assert_eq!(disk.sector_at_index(0, 2).unwrap().data.len(), 0xFFFF);
    }

    #[test]
    fn zero_size_field_without_a_stored_slot_holds_no_data() {
        let image = build_test_d88(
            0x00,
            &[
                (0, 0, 1, 1, &[0x11; 256]),
                (0, 0, 2, 1, &[]),
                (0, 0, 3, 1, &[0x33; 256]),
            ],
        );
        let disk = D88Disk::from_bytes(&image).unwrap();

        assert_eq!(disk.sector_count(0), 3);
        assert!(disk.sector_at_index(0, 1).unwrap().data.is_empty());
        assert_eq!(disk.sector_at_index(0, 2).unwrap().data, [0x33; 256]);
        assert_eq!(disk.to_bytes(), image);
    }

    #[test]
    fn truncated_track_is_rejected() {
        let second_header = HEADER_SIZE + SECTOR_HEADER_SIZE + 256;

        let mut short_slot = build_test_d88_with_zero_size_field();
        short_slot.truncate(second_header + 2 * SECTOR_HEADER_SIZE + 256 + 128);
        short_slot[0x24..0x28].fill(0);
        let disk_size = short_slot.len() as u32;
        short_slot[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
        assert!(matches!(
            D88Disk::from_bytes(&short_slot),
            Err(D88Error::TruncatedSector { track: 0, offset })
                if offset == second_header + SECTOR_HEADER_SIZE
        ));

        let mut missing_sector = build_test_d88_with_zero_size_field();
        for slot in 0..3 {
            missing_sector[HEADER_SIZE + slot * (SECTOR_HEADER_SIZE + 256) + 4] = 4;
        }
        assert!(matches!(
            D88Disk::from_bytes(&missing_sector),
            Err(D88Error::TruncatedSector { track: 0, .. })
        ));
    }

    #[test]
    fn find_sector_mut_modifies_data() {
        let sector_data = vec![0xAA; 1024];
        let image = build_test_d88(0x20, &[(0, 0, 1, 3, &sector_data)]);
        let mut disk = D88Disk::from_bytes(&image).unwrap();

        let sector = disk.find_sector_on_track_index_mut(0, 0, 0, 1, 3).unwrap();
        sector.data[0] = 0xBB;

        let sector = disk.find_sector(0, 0, 1, 3).unwrap();
        assert_eq!(sector.data[0], 0xBB);
    }

    #[test]
    fn find_sector_near_mut_modifies_data() {
        let sector_data = vec![0x5A; 1024];
        let image =
            build_test_d88_with_track_index(0x20, 5, &[(0, 1, 1, 3, sector_data.as_slice())]);
        let mut disk = D88Disk::from_bytes(&image).unwrap();

        let sector = disk
            .find_sector_near_track_index_mut(1, 0, 1, 1, 3)
            .unwrap();
        sector.data[0] = 0xCC;

        let sector = disk.find_sector(0, 1, 1, 3).unwrap();
        assert_eq!(sector.data[0], 0xCC);
    }

    #[test]
    fn multi_sector_boot_track() {
        // Simulate a typical PC-98 2HD boot track: 8 sectors × 1024 bytes.
        let mut sectors = Vec::new();
        for r in 1..=8 {
            let mut data = vec![0u8; 1024];
            data[0] = r;
            sectors.push((0u8, 0u8, r, 3u8, data));
        }
        let sector_refs: Vec<(u8, u8, u8, u8, &[u8])> = sectors
            .iter()
            .map(|(c, h, r, n, d)| (*c, *h, *r, *n, d.as_slice()))
            .collect();
        let image = build_test_d88(0x20, &sector_refs);
        let disk = D88Disk::from_bytes(&image).unwrap();

        assert_eq!(disk.sector_count(0), 8);
        for r in 1..=8u8 {
            let s = disk.find_sector(0, 0, r, 3).unwrap();
            assert_eq!(s.data[0], r);
        }
    }

    #[test]
    fn parser_records_source_offsets() {
        let image = build_test_d88(
            0x10,
            &[(0, 0, 1, 0, &[0xAA; 128]), (0, 0, 2, 0, &[0xBB; 128])],
        );
        let disk = D88Disk::from_bytes(&image).unwrap();

        // First sector data starts at HEADER_SIZE + SECTOR_HEADER_SIZE.
        let s1 = disk.find_sector(0, 0, 1, 0).unwrap();
        assert_eq!(
            s1.source_offset,
            Some((HEADER_SIZE + SECTOR_HEADER_SIZE) as u64)
        );
        // Second sector follows the first sector's data plus its own header.
        let s2 = disk.find_sector(0, 0, 2, 0).unwrap();
        assert_eq!(
            s2.source_offset,
            Some((HEADER_SIZE + SECTOR_HEADER_SIZE + 128 + SECTOR_HEADER_SIZE) as u64),
        );
    }

    fn sector_with(deleted: u8, status: u8) -> D88Sector {
        D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 0,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted,
            status,
            reserved: [0; 5],
            data: vec![0; 128],
            source_offset: None,
        }
    }

    #[test]
    fn status_byte_decodes_the_recorded_defect() {
        for (status, defect) in [
            (D88_STATUS_NORMAL, SectorDefect::None),
            (D88_STATUS_DELETED, SectorDefect::None),
            (D88_STATUS_ID_CRC_ERROR, SectorDefect::IdCrcError),
            (D88_STATUS_DATA_CRC_ERROR, SectorDefect::DataCrcError),
            (0xB8, SectorDefect::DataCrcError),
            (D88_STATUS_NO_ID_ADDRESS_MARK, SectorDefect::NoIdAddressMark),
            (
                D88_STATUS_NO_DATA_ADDRESS_MARK,
                SectorDefect::NoDataAddressMark,
            ),
            (0xC0, SectorDefect::None),
        ] {
            assert_eq!(sector_with(0, status).defect(), defect, "{status:#04X}");
        }
        assert!(sector_with(D88_DELETED_MARK, D88_STATUS_DELETED).has_deleted_mark());
        assert!(!sector_with(0, D88_STATUS_DELETED).has_deleted_mark());
    }

    #[test]
    fn written_data_field_replaces_data_defects_and_keeps_id_defects() {
        let mut sector = sector_with(0, D88_STATUS_DATA_CRC_ERROR);
        assert!(sector.record_data_field(D88_DELETED_MARK));
        assert_eq!(
            (sector.deleted, sector.status),
            (D88_DELETED_MARK, D88_STATUS_DELETED)
        );
        assert!(!sector.record_data_field(D88_DELETED_MARK));
        assert!(sector.record_data_field(0));
        assert_eq!((sector.deleted, sector.status), (0, D88_STATUS_NORMAL));

        let mut sector = sector_with(0, D88_STATUS_NO_DATA_ADDRESS_MARK);
        sector.record_data_field(0);
        assert_eq!(sector.defect(), SectorDefect::None);

        let mut sector = sector_with(0, D88_STATUS_ID_CRC_ERROR);
        assert!(sector.record_data_field(D88_DELETED_MARK));
        assert_eq!(
            (sector.deleted, sector.status),
            (D88_DELETED_MARK, D88_STATUS_ID_CRC_ERROR)
        );
    }

    #[test]
    fn format_track_clears_source_offsets() {
        let image = build_test_d88(0x10, &[(0, 0, 1, 0, &[0xAA; 128])]);
        let mut disk = D88Disk::from_bytes(&image).unwrap();

        disk.format_track(0, &[(0, 0, 1, 0)], 0, 0xE5, true);
        let sector = disk.sector_at_index(0, 0).unwrap();
        assert!(sector.source_offset.is_none());
    }

    /// Formats the track under a head with IDs of the drive cylinder.
    fn format_under_head(
        disk: &mut D88Disk,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
    ) {
        let track_index = disk.prepare_format_under_head(drive_cylinder, head, drive_pitch);
        disk.format_track(track_index, &track_ids(drive_cylinder, head), 1, 0xE5, true);
    }

    /// Returns the cylinder and head ID of the first sector under a head.
    fn id_under_head(disk: &D88Disk, drive_cylinder: u8, head: u8) -> Option<(u8, u8)> {
        let track_index = disk.track_index_under_head(drive_cylinder, head, TrackPitch::Narrow);
        disk.sector_at_index(track_index, 0)
            .map(|sector| (sector.cylinder, sector.head))
    }

    #[test]
    fn a_format_of_even_cylinders_keeps_the_wide_pitch() {
        for media_type in [D88MediaType::Disk1D, D88MediaType::Disk2D] {
            let mut disk = D88Disk::from_tracks(String::new(), false, media_type, Vec::new());
            for cylinder in 0..42 {
                format_under_head(&mut disk, cylinder * 2, 0, TrackPitch::Narrow);
            }
            assert_eq!(disk.media_type, media_type);
            for cylinder in 0..42 {
                let expected = Some((cylinder * 2, 0));
                assert_eq!(id_under_head(&disk, cylinder * 2, 0), expected);
                assert_eq!(id_under_head(&disk, cylinder * 2 + 1, 0), expected);
            }
        }
    }

    #[test]
    fn a_drive_with_the_pitch_of_the_disk_finds_one_track_on_each_cylinder() {
        for media_type in [
            D88MediaType::Disk2D,
            D88MediaType::Disk2DD,
            D88MediaType::Disk2HD,
        ] {
            let mut disk = D88Disk::from_tracks(String::new(), false, media_type, Vec::new());
            for cylinder in 0..40 {
                for head in 0..2 {
                    format_under_head(&mut disk, cylinder, head, TrackPitch::Disk);
                }
            }
            assert_eq!(disk.media_type, media_type);
            for cylinder in 0..40 {
                for head in 0..2 {
                    let track_index = disk.track_index_under_head(cylinder, head, TrackPitch::Disk);
                    let sector = disk.sector_at_index(track_index, 0).unwrap();
                    assert_eq!((sector.cylinder, sector.head), (cylinder, head));
                }
            }
        }
    }

    #[test]
    fn a_format_of_an_odd_cylinder_gives_a_wide_pitch_disk_80_cylinders() {
        use D88MediaType::{Disk1D, Disk1DD, Disk2D, Disk2DD};
        for (media_type, heads, converted) in [(Disk1D, 1, Disk1DD), (Disk2D, 2, Disk2DD)] {
            let tracks = (0..80u8)
                .map(|track| {
                    let mut sector = sector_with(0, 0);
                    (sector.cylinder, sector.head) = (track / 2, track % 2);
                    sector.data.fill(track);
                    (track % 2 < heads).then(|| vec![sector])
                })
                .collect();
            let mut disk = D88Disk::from_tracks(String::new(), false, media_type, tracks);
            format_under_head(&mut disk, 21, 0, TrackPitch::Narrow);
            let reloaded = D88Disk::from_bytes(&disk.to_bytes()).unwrap();
            assert_eq!(disk.to_bytes()[0x1B], converted.media_byte());
            for disk in [&disk, &reloaded] {
                assert_eq!(disk.media_type, converted);
                for cylinder in 0..40 {
                    for head in 0..heads {
                        let track_index =
                            disk.track_index_under_head(cylinder * 2, head, TrackPitch::Narrow);
                        let sector = disk.sector_at_index(track_index, 0).unwrap();
                        assert_eq!((sector.cylinder, sector.head), (cylinder, head));
                        assert_eq!(sector.data, [cylinder * 2 + head; 128]);
                        let odd = (cylinder == 10 && head == 0).then_some((21, 0));
                        assert_eq!(id_under_head(disk, cylinder * 2 + 1, head), odd);
                    }
                }
            }
        }
    }

    #[test]
    fn a_format_of_80_cylinders_keeps_every_track_through_the_image_file() {
        for media_type in [D88MediaType::Disk1D, D88MediaType::Disk2D] {
            for heads in [1, 2] {
                let mut disk = D88Disk::from_tracks(String::new(), false, media_type, Vec::new());
                for cylinder in 0..80 {
                    for head in 0..heads {
                        format_under_head(&mut disk, cylinder, head, TrackPitch::Narrow);
                        disk = D88Disk::from_bytes(&disk.to_bytes()).unwrap();
                    }
                }
                for cylinder in 0..80 {
                    for head in 0..heads {
                        let expected = Some((cylinder, head));
                        assert_eq!(id_under_head(&disk, cylinder, head), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn a_format_of_a_wide_head_replaces_the_tracks_it_covers() {
        use D88MediaType::{Disk2D, Disk2DD};
        for (media_type, track_count, drive_cylinder, head, replaced, erased) in [
            (Disk2D, 80u8, 21, 0, 42, None),
            (Disk2D, 80, 41, 1, 83, None),
            (Disk2DD, 160, 21, 0, 84, Some(86)),
            (Disk2DD, 160, 10, 1, 41, Some(43)),
            (Disk2DD, 10, 2, 1, 9, None),
        ] {
            let tracks = (0..track_count)
                .map(|track| {
                    let mut sector = sector_with(0, 0);
                    sector.data.fill(track);
                    Some(vec![sector])
                })
                .collect();
            let mut disk = D88Disk::from_tracks(String::new(), false, media_type, tracks);
            format_under_head(&mut disk, drive_cylinder, head, TrackPitch::Wide);
            let reloaded = D88Disk::from_bytes(&disk.to_bytes()).unwrap();
            for disk in [&disk, &reloaded] {
                assert_eq!(disk.media_type, media_type);
                assert_eq!(
                    disk.track_index_under_head(drive_cylinder, head, TrackPitch::Wide),
                    replaced
                );
                for track_index in 0..usize::from(track_count).max(replaced + 1) {
                    let data = disk
                        .sector_at_index(track_index, 0)
                        .map(|sector| sector.data[0]);
                    let expected = if track_index == replaced {
                        Some(0xE5)
                    } else if Some(track_index) == erased || track_index >= track_count.into() {
                        None
                    } else {
                        Some(track_index as u8)
                    };
                    assert_eq!(data, expected, "{media_type:?}, track {track_index}");
                }
            }
        }
    }

    #[test]
    fn slots_in_mode_hide_the_sectors_of_the_other_mode() {
        let mixed = build_mode_track(&[(false, 1, 0, 0), (true, 1, 3, 0), (true, 2, 3, 0)]);
        assert_eq!(mixed.slots_in_mode(0, false), [0]);
        assert_eq!(mixed.slots_in_mode(0, true), [1, 2]);
        let single = build_mode_track(&[(true, 1, 0, 0), (true, 2, 0, 0)]);
        assert_eq!(single.slots_in_mode(0, true), [0, 1]);
        assert!(single.slots_in_mode(0, false).is_empty());
        assert!(single.slots_in_mode(1, true).is_empty());
        for (disk, track_index, mfm) in [(&mixed, 0, false), (&mixed, 0, true), (&single, 1, true)]
        {
            assert_eq!(
                disk.slots_in_mode_from_index(track_index, mfm),
                disk.slots_in_mode(track_index, mfm)
            );
        }
    }

    #[test]
    fn slots_in_mode_of_a_rotated_track_begin_at_the_index_or_in_the_file() {
        let sectors = [2, 3, 1].map(|record| (true, record, 0, 0));
        let rotated = build_mode_track(&sectors);
        assert_eq!(rotated.slots_in_mode(0, true), [0, 1, 2]);
        assert_eq!(rotated.slots_in_mode_from_index(0, true), [2, 0, 1]);
        assert!(rotated.slots_in_mode_from_index(0, false).is_empty());
    }

    /// Returns the record numbers of a track in the order from the index.
    fn records_from_index(disk: &D88Disk, track_index: usize) -> Vec<u8> {
        disk.slots_from_index(track_index)
            .map(|slot| disk.sector_at_index(track_index, slot).unwrap().record)
            .collect()
    }

    #[test]
    fn a_dump_that_begins_within_the_track_has_its_index_ahead_of_record_1() {
        for (recorded, from_index) in [
            (&[5, 1, 2, 3, 4][..], &[1, 2, 3, 4, 5][..]),
            (&[3, 4, 5, 1, 2], &[1, 2, 3, 4, 5]),
            (&[0xF7, 1, 2, 3], &[0xF7, 1, 2, 3]),
            (&[1, 2, 3, 0], &[1, 2, 3, 0]),
            (&[4, 5, 2, 3], &[4, 5, 2, 3]),
            (&[1, 2, 3, 4, 5], &[1, 2, 3, 4, 5]),
            (&[1, 4, 2, 5, 3], &[1, 4, 2, 5, 3]),
            (&[5, 4, 3, 2, 1], &[5, 4, 3, 2, 1]),
            (&[7, 7, 7], &[7, 7, 7]),
            (&[9], &[9]),
        ] {
            let sectors: Vec<ModeSector> = recorded
                .iter()
                .map(|&record| (true, record, 0, 0))
                .collect();
            let disk = build_mode_track(&sectors);
            assert_eq!(records_from_index(&disk, 0), from_index, "{recorded:?}");
            assert_eq!(disk.sector_at_index(0, 0).unwrap().record, recorded[0]);
            assert!(records_from_index(&disk, 1).is_empty());
        }
    }

    #[test]
    fn a_dump_of_two_recording_modes_begins_at_the_index() {
        let disk = build_mode_track(&[(false, 2, 0, 0), (true, 1, 0, 0)]);
        assert_eq!(records_from_index(&disk, 0), [2, 1]);
    }

    #[test]
    fn a_format_records_its_first_sector_after_the_index() {
        let mut disk = build_mode_track(&[(true, 2, 0, 0), (true, 1, 0, 0)]);
        assert_eq!(records_from_index(&disk, 0), [1, 2]);
        let sectors = [3, 1, 2].map(|record| (0, 0, record, 1));
        disk.format_track(0, &sectors, 1, 0xE5, true);
        assert_eq!(records_from_index(&disk, 0), [3, 1, 2]);
    }

    /// Media byte, media type and cylinder count of the single-sided disks.
    const SINGLE_SIDED_MEDIA: [(u8, D88MediaType, u8); 2] = [
        (0x30, D88MediaType::Disk1D, 40),
        (0x40, D88MediaType::Disk1DD, 80),
    ];

    /// Returns the C/H/R/N of the 16 sectors of a formatted track.
    fn track_ids(cylinder: u8, head: u8) -> Vec<(u8, u8, u8, u8)> {
        (1..=16).map(|record| (cylinder, head, record, 1)).collect()
    }

    /// Checks that the disk holds side 0 of each cylinder at its even track
    /// index and nothing on side 1.
    fn assert_single_sided_tracks(disk: &D88Disk, cylinders: u8) {
        assert_eq!(disk.track_slot_count(), usize::from(cylinders) * 2 - 1);
        for cylinder in 0..cylinders {
            let track_index = usize::from(cylinder) * 2;
            assert_eq!(disk.sector_count(track_index), 16);
            assert_eq!(disk.sector_count(track_index + 1), 0);
            let sector = disk.sector_at_index(track_index, 15).unwrap();
            assert_eq!((sector.cylinder, sector.head), (cylinder, 0));
            assert_eq!(sector.data, [cylinder; 256]);
        }
    }

    #[test]
    fn single_sided_images_keep_their_track_order() {
        for (media_byte, media_type, cylinders) in SINGLE_SIDED_MEDIA {
            for slots_per_cylinder in [1, 2] {
                let image = build_single_sided_d88(media_byte, cylinders, slots_per_cylinder);
                let disk = D88Disk::from_bytes(&image).unwrap();

                assert_eq!(disk.media_type, media_type);
                assert_single_sided_tracks(&disk, cylinders);
                assert_eq!(disk.to_bytes(), image);
            }
        }
    }

    #[test]
    fn cylinder_ids_give_the_track_order_of_a_sparse_table() {
        for slots_per_cylinder in [1, 2] {
            let mut image = build_single_sided_d88(0x40, 40, slots_per_cylinder);
            for cylinder in (1..40).step_by(2) {
                let pointer = 0x20 + cylinder * slots_per_cylinder * 4;
                image[pointer..pointer + 4].fill(0);
            }
            let disk = D88Disk::from_bytes(&image).unwrap();
            for cylinder in (0..40u8).step_by(2) {
                let sector = disk.sector_at_index(usize::from(cylinder) * 2, 0).unwrap();
                assert_eq!(sector.cylinder, cylinder);
            }
        }
    }

    #[test]
    fn slot_usage_gives_the_track_order_without_matching_cylinder_ids() {
        for slots_per_cylinder in [1, 2] {
            let mut image = build_single_sided_d88(0x30, 4, slots_per_cylinder);
            for header in (HEADER_SIZE..image.len()).step_by(SECTOR_HEADER_SIZE + 256) {
                image[header] = 0xF0;
            }
            let disk = D88Disk::from_bytes(&image).unwrap();
            assert_eq!(disk.sector_at_index(6, 0).unwrap().data[0], 3);
            assert_eq!(disk.to_bytes(), image);
        }
    }

    #[test]
    fn single_sided_disk_from_tracks_uses_one_slot_for_each_cylinder() {
        for (media_byte, media_type, cylinders) in SINGLE_SIDED_MEDIA {
            let image = build_single_sided_d88(media_byte, cylinders, 1);
            let parsed = D88Disk::from_bytes(&image).unwrap();
            let tracks = parsed
                .tracks
                .iter()
                .map(|track| track.as_ref().map(|track| track.sectors.clone()))
                .collect();
            let disk = D88Disk::from_tracks(String::new(), false, media_type, tracks);
            assert_eq!(disk.to_bytes(), image);
        }
    }

    #[test]
    fn format_of_side_0_keeps_a_disk_single_sided() {
        for (media_byte, media_type, cylinders) in SINGLE_SIDED_MEDIA {
            for slots_per_cylinder in [1, 2] {
                let image = build_single_sided_d88(media_byte, cylinders, slots_per_cylinder);
                let mut disk = D88Disk::from_bytes(&image).unwrap();
                disk.format_track(10, &track_ids(5, 0), 1, 5, true);
                assert_eq!(disk.media_type, media_type);
                assert_eq!(disk.to_bytes(), image);
            }
        }
    }

    #[test]
    fn format_of_side_1_gives_a_double_sided_disk_with_all_tracks() {
        for (media_byte, expected, cylinders) in [
            (0x30, D88MediaType::Disk2D, 40),
            (0x40, D88MediaType::Disk2DD, 80),
        ] {
            for slots_per_cylinder in [1, 2] {
                let image = build_single_sided_d88(media_byte, cylinders, slots_per_cylinder);
                let mut disk = D88Disk::from_bytes(&image).unwrap();
                disk.format_track(11, &track_ids(5, 1), 1, 0xE5, true);

                let reparsed = D88Disk::from_bytes(&disk.to_bytes()).unwrap();
                assert_eq!(reparsed.media_type, expected);
                for cylinder in 0..cylinders {
                    let sector = reparsed.find_sector(cylinder, 0, 16, 1).unwrap();
                    assert_eq!(sector.data, [cylinder; 256]);
                }
                let sector = reparsed.sector_at_index(11, 0).unwrap();
                assert_eq!((sector.cylinder, sector.head), (5, 1));
                assert_eq!(sector.data, [0xE5; 256]);
                assert_eq!(reparsed.sector_count(9), 0);
            }
        }
    }

    #[test]
    fn track_past_the_end_of_the_table_has_no_representation() {
        for (slots_per_cylinder, last_cylinder) in [(1, 163), (2, 81)] {
            let image = build_single_sided_d88(0x40, 80, slots_per_cylinder);
            let mut disk = D88Disk::from_bytes(&image).unwrap();
            disk.format_track(last_cylinder * 2, &track_ids(0, 0), 1, 0xE5, true);
            assert!(disk.is_representable());
            let expected = disk.to_bytes();

            disk.format_track(last_cylinder * 2 + 2, &track_ids(0, 0), 1, 0xE5, true);
            assert!(!disk.is_representable());
            assert_eq!(disk.to_bytes(), expected);
        }
    }

    #[test]
    fn head_ids_of_the_odd_slots_give_the_track_order() {
        let odd_slot_cylinder = |head: u8, cylinder: u8| {
            let mut image = build_single_sided_d88(0x40, 4, 1);
            for slot in [1, 3] {
                for sector in 0..16 {
                    let header = HEADER_SIZE + (slot * 16 + sector) * (SECTOR_HEADER_SIZE + 256);
                    image[header] = (slot / 2) as u8 + cylinder;
                    image[header + 1] = head;
                }
            }
            let disk = D88Disk::from_bytes(&image).unwrap();
            assert_eq!(disk.to_bytes(), image);
            disk.track_order
        };
        assert_eq!(odd_slot_cylinder(0, 0), TrackOrder::Cylinder);
        assert_eq!(odd_slot_cylinder(1, 0), TrackOrder::CylinderAndHead);
        assert_eq!(odd_slot_cylinder(1, 0x80), TrackOrder::Cylinder);
    }

    #[test]
    fn ambiguous_single_sided_table_past_the_double_sided_table_has_no_representation() {
        let mut disk = D88Disk::from_bytes(&build_single_sided_d88(0x40, 0, 1)).unwrap();
        for cylinder in (2..=80).step_by(2) {
            disk.format_track(cylinder * 2, &track_ids(cylinder as u8 / 2, 0), 1, 0, true);
        }
        assert!(disk.is_representable());
        assert_eq!(disk.to_bytes()[0x1B], 0x10);
        disk.format_track(82 * 2, &track_ids(41, 0), 1, 0, true);
        assert!(!disk.is_representable());
        disk.format_track(83 * 2, &track_ids(83, 0), 1, 0, true);
        assert!(disk.is_representable());
        assert_eq!(disk.to_bytes()[0x1B], 0x40);
    }

    #[test]
    fn track_without_sectors_serializes_as_an_empty_slot() {
        let image = build_single_sided_d88(0x40, 80, 1);
        let mut disk = D88Disk::from_bytes(&image).unwrap();
        disk.format_track(10, &[], 1, 0xE5, true);
        let reparsed = D88Disk::from_bytes(&disk.to_bytes()).unwrap();
        assert_eq!(reparsed.sector_count(10), 0);
        assert_eq!(reparsed.sector_at_index(12, 0).unwrap().cylinder, 6);
    }
}
