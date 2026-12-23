//! CD-ROM disc image abstraction.
//!
//! Supports CUE, CloneCD (CCD/IMG/SUB), Alcohol 120% (MDS/MDF), Nero (NRG), CHD and
//! ISO disc images. CUE sheets and CCD control files describe the disc layout (tracks,
//! indices, sector sizes) while the BIN/IMG file contains raw sector data. A CUE sheet
//! can also name WAVE and FLAC files with the samples of audio tracks. The optional SUB
//! file that accompanies a CCD image carries 96 bytes of subchannel data per sector:
//! the channels P to W one after the other with 12 bytes each. An MDS file describes the
//! layout of its MDF file, and an NRG file holds the layout and the sectors. Both store the
//! subchannel data as raw subcode behind each sector. A CHD file holds the layout, the
//! compressed sectors and the subchannel data of the disc.
//!
//! Sector sizes:
//! - 2048 bytes: cooked data (user data only, typical for MODE1/2048)
//! - 2352 bytes: raw sector (sync + header + user data + EDC/ECC for data;
//!   raw audio for CDDA tracks, typical for MODE1/2352 and AUDIO)
//!
//! Pregaps:
//! - The sectors from INDEX 00 to INDEX 01 are stored in the data file and read as stored.
//! - The CUE directive PREGAP adds sectors that the data file lacks. They read as zero and
//!   shift the start of their track, all later tracks and the lead-out. The track data
//!   begins at INDEX 00 when the track has both.
//! - PREGAP has no effect on the first track of the disc. It describes the 2 second lead-in
//!   before LBA 0, which lies outside of the LBA range.
//! - INDEX 00 can lie in the data file before the one of INDEX 01. The sectors from there to the
//!   end of that file are the first part of the pregap.
//!
//! Postgaps:
//! - The CUE directive POSTGAP adds sectors after a track that the data file lacks. They read
//!   as zero, belong to the track before them and shift all later tracks and the lead-out.

use std::{
    ffi::OsStr,
    fmt,
    fs::File,
    io::{self, Read, Seek},
    num::NonZero,
    path::{Path, PathBuf},
    thread::available_parallelism,
};

use chd::{ChdError, ChdImage};
use common::cd_sector::FRAME_SIZE;

mod ccd;
mod chd_export;
mod chd_image;
mod cue;
mod extent;
mod iso;
mod mds;
mod nrg;
mod sector_frame;
mod sheet;
mod sound_file;
pub(crate) mod subchannel;
mod wave_file;

pub use chd_export::{ChdCodecs, ChdExport};
use extent::DiscLayout;
pub(crate) use sector_frame::mode1_header;
use sheet::{DiscSheet, Placement, SectorLayout};
use subchannel::{SUBCHANNEL_BYTES_PER_SECTOR, SubQ, read_sub_q};

/// CD-ROM sector sizes.
const SECTOR_SIZE_COOKED: u16 = 2048;
const SECTOR_SIZE_RAW: u16 = 2352;

/// Offset of user data within a raw Mode 1 sector (12-byte sync + 4-byte header).
const RAW_MODE1_DATA_OFFSET: usize = 16;

/// Offset of user data within a raw Mode 2/XA sector.
const RAW_MODE2_DATA_OFFSET: usize = 24;

/// Number of frames (sectors) per second of CD audio.
const FRAMES_PER_SECOND: u32 = 75;

/// Number of seconds per minute.
const SECONDS_PER_MINUTE: u32 = 60;

/// The optional character at the start of a UTF-8 text file.
const BYTE_ORDER_MARK: char = '\u{FEFF}';

/// Track type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackType {
    /// Data track (Mode 1 CD-ROM).
    Data,
    /// Audio track (CD-DA).
    Audio,
}

/// A single track on the disc.
#[derive(Debug, Clone)]
pub struct Track {
    /// 1-based track number.
    pub number: u8,
    /// Track type (data or audio).
    pub track_type: TrackType,
    /// Sector size in the data file (2048 or 2352).
    pub sector_size: u16,
    /// LBA of INDEX 01 (track start).
    pub start_lba: u32,
    /// LBA of the pregap start, or same as start_lba for a track without a pregap.
    pub pregap_lba: u32,
    /// Whether the track has a pregap whose sectors are stored in the data file.
    pub has_stored_pregap: bool,
    /// Number of sectors in this track (excluding pregap and postgap).
    pub sector_count: u32,
    /// Number of sectors that follow the track without data in the data file.
    pub postgap_sectors: u32,
    /// Byte offset of the sector at start_lba in the sector data of all data files.
    pub file_offset: u64,
    sector_layout: SectorLayout,
}

impl Track {
    /// Returns the length of the pregap in sectors.
    pub fn pregap_sectors(&self) -> u32 {
        self.start_lba - self.pregap_lba
    }

    /// Returns the first LBA after the track and its postgap.
    pub fn end_lba(&self) -> u32 {
        self.start_lba + self.sector_count + self.postgap_sectors
    }

    /// Returns whether the data file holds the sector at `lba`. `lba` belongs to the track, its
    /// pregap or its postgap.
    pub fn is_stored(&self, lba: u32) -> bool {
        self.stored_offset(lba).is_some()
    }

    /// Returns the first LBA of the track whose sector is stored, with its byte offset.
    fn stored_start(&self) -> (u32, u64) {
        if self.has_stored_pregap {
            let pregap_bytes = u64::from(self.pregap_sectors()) * u64::from(self.sector_size);
            (self.pregap_lba, self.file_offset - pregap_bytes)
        } else {
            (self.start_lba, self.file_offset)
        }
    }

    /// Returns the number of stored sectors of the track and its pregap.
    fn stored_sectors(&self) -> u32 {
        self.start_lba + self.sector_count - self.stored_start().0
    }

    /// Returns the byte offset of the sector at `lba`, or `None` in a gap that is not stored.
    /// `lba` belongs to the track, its pregap or its postgap.
    fn stored_offset(&self, lba: u32) -> Option<usize> {
        if lba >= self.start_lba + self.sector_count {
            return None;
        }
        let (first_lba, first_offset) = self.stored_start();
        let sector_index = lba.checked_sub(first_lba)?;
        Some((first_offset + u64::from(sector_index) * u64::from(self.sector_size)) as usize)
    }
}

/// The sectors that were not readable on the disc when the image was made. The image holds fill
/// bytes for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableSectors {
    /// Number of the sectors.
    pub count: u32,
    /// The lowest LBA of the sectors.
    pub first_lba: u32,
    /// The highest LBA of the sectors.
    pub last_lba: u32,
}

/// A loaded CD-ROM disc image.
#[derive(Debug, Clone)]
pub struct CdImage {
    tracks: Vec<Track>,
    data: Vec<u8>,
    total_sectors: u32,
    /// Subchannel data in the layout of a CloneCD .sub file, when available.
    /// Each absolute LBA has 96 bytes: the channels P to W with 12 bytes each.
    subchannel: Option<Vec<u8>>,
    identity: save_state::ResourceIdentity,
    source_path: Option<save_state::MediaSourcePath>,
    /// The control file and all data files that the image was loaded from.
    source_files: Vec<PathBuf>,
    /// The first sign of damage in the source files, or a property of the disc that the image does
    /// not hold.
    source_defect: Option<String>,
    /// Descriptions of the data of the source files that belongs to no track.
    unused_data: Vec<String>,
    /// The sectors that the control file names as unreadable.
    unreadable_sectors: Option<UnreadableSectors>,
}

/// Errors that can occur when parsing or reading CD-ROM images.
#[derive(Debug, Clone)]
pub enum CdError {
    /// CUE sheet parsing error.
    ParseError(String),
    /// Unsupported format or feature.
    UnsupportedFormat(String),
    /// The cause of a failed read or write of a CHD file.
    Chd(String),
    /// A sound file that is damaged or that a CD cannot hold.
    SoundFile {
        /// The name of the file in the CUE sheet.
        name: String,
        /// The problem of the file.
        problem: String,
    },
    /// The size of the SUB file does not match the number of sectors of the disc.
    SubchannelSizeMismatch {
        /// Expected size in bytes.
        expected: u64,
        /// Actual size in bytes.
        actual: u64,
    },
}

impl fmt::Display for CdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CdError::ParseError(msg) => write!(f, "parse error: {msg}"),
            CdError::UnsupportedFormat(msg) => write!(f, "unsupported format: {msg}"),
            CdError::Chd(msg) => f.write_str(msg),
            CdError::SoundFile { name, problem } => write!(f, "the sound file {name} {problem}"),
            CdError::SubchannelSizeMismatch { expected, actual } => {
                write!(
                    f,
                    "the SUB file has {actual} bytes, but the disc needs {expected} bytes"
                )
            }
        }
    }
}

impl std::error::Error for CdError {}

impl From<ChdError> for CdError {
    fn from(error: ChdError) -> Self {
        CdError::Chd(error.to_string())
    }
}

/// Extracts the name of the first data file from the `FILE` directives of a CUE sheet.
pub fn extract_data_filename(cue_content: &str) -> Result<String, CdError> {
    extract_data_filenames(cue_content)?
        .into_iter()
        .next()
        .ok_or_else(|| CdError::ParseError("no FILE directive found in CUE sheet".into()))
}

/// Extracts the names of all data files from the `FILE` directives of a CUE sheet in order.
pub fn extract_data_filenames(cue_content: &str) -> Result<Vec<String>, CdError> {
    let files = cue::parse_cue_sheet(cue_content)?.files;
    Ok(files.into_iter().map(|file| file.name).collect())
}

impl CdImage {
    /// Returns the cached logical identity of this disc source.
    pub const fn identity(&self) -> save_state::ResourceIdentity {
        self.identity
    }

    /// Returns the normalized configured source path, when file-backed.
    pub const fn source_path(&self) -> Option<&save_state::MediaSourcePath> {
        self.source_path.as_ref()
    }

    /// Returns the paths of the control file and of all data files, when file-backed.
    pub fn source_files(&self) -> &[PathBuf] {
        &self.source_files
    }

    /// Returns a description of each part of the data files that belongs to no track.
    pub fn unused_data(&self) -> &[String] {
        &self.unused_data
    }

    /// Returns the sectors that the control file names as unreadable on the disc.
    pub const fn unreadable_sectors(&self) -> Option<UnreadableSectors> {
        self.unreadable_sectors
    }

    /// Returns the number of sectors of the volume that the volume descriptor in sector 16 declares,
    /// or `None` without a primary volume descriptor.
    pub fn volume_sectors(&self) -> Option<u32> {
        let mut descriptor = [0; SECTOR_SIZE_COOKED as usize];
        self.read_sector(iso::VOLUME_DESCRIPTOR_SECTOR as u32, &mut descriptor)?;
        iso::volume_sectors(&descriptor)
    }

    fn identity_structure(&self) -> Vec<u8> {
        let mut layout = Vec::with_capacity(self.tracks.len() * 30 + 13);
        layout.extend_from_slice(&self.total_sectors.to_le_bytes());
        layout.extend_from_slice(&(self.data.len() as u64).to_le_bytes());
        layout.push(u8::from(self.subchannel.is_some()));
        for track in &self.tracks {
            layout.push(track.number);
            layout.push(match track.track_type {
                TrackType::Data => 0,
                TrackType::Audio => 1,
            });
            layout.push(match track.sector_layout {
                SectorLayout::Cooked | SectorLayout::CookedMode2 => 0,
                SectorLayout::RawMode1 => 1,
                SectorLayout::RawMode2 => 2,
                SectorLayout::Audio => 3,
            });
            layout.extend_from_slice(&track.sector_size.to_le_bytes());
            layout.extend_from_slice(&track.start_lba.to_le_bytes());
            layout.extend_from_slice(&track.pregap_lba.to_le_bytes());
            layout.push(u8::from(track.has_stored_pregap));
            layout.extend_from_slice(&track.sector_count.to_le_bytes());
            layout.extend_from_slice(&track.postgap_sectors.to_le_bytes());
            layout.extend_from_slice(&track.file_offset.to_le_bytes());
        }
        layout
    }

    fn identity_byte_length(&self) -> u64 {
        self.data.len() as u64
            + self
                .subchannel
                .as_ref()
                .map_or(0, |subchannel| subchannel.len() as u64)
    }

    fn assign_anonymous_identity(&mut self) {
        self.source_path = None;
        self.identity = crate::media_identity::anonymous_identity(
            "neetan-cdrom-source-v1",
            self.identity_byte_length(),
            &self.identity_structure(),
        );
    }

    fn assign_source_identity(&mut self, path: &Path) {
        let source_path = save_state::MediaSourcePath::from_path(path);
        self.identity = crate::media_identity::path_identity(
            "neetan-cdrom-source-v1",
            &source_path,
            self.identity_byte_length(),
            &self.identity_structure(),
        );
        self.source_path = Some(source_path);
    }

    /// Parses a CUE sheet with one data file into a `CdImage`. `file` is the entire content of the
    /// data file.
    pub fn from_cue(cue_content: &str, file: Vec<u8>) -> Result<Self, CdError> {
        Self::from_cue_files(cue_content, vec![file])
    }

    /// Parses a CUE sheet into a `CdImage`. `files` holds the entire contents of the data files in
    /// the order of the sheet. Several threads decode the sound files.
    pub fn from_cue_files(cue_content: &str, files: Vec<Vec<u8>>) -> Result<Self, CdError> {
        let maximum_threads = available_parallelism().map_or(1, NonZero::get);
        Self::from_cue_with_threads(cue_content, files, maximum_threads)
    }

    /// Parses a CUE sheet and decodes its sound files with at most the given number of threads.
    fn from_cue_with_threads(
        cue_content: &str,
        mut files: Vec<Vec<u8>>,
        maximum_threads: usize,
    ) -> Result<Self, CdError> {
        let mut sheet = cue::parse_cue_sheet(cue_content)?;
        if sheet.files.len() != files.len() {
            return Err(CdError::ParseError(format!(
                "sheet references {} files, but {} were provided",
                sheet.files.len(),
                files.len()
            )));
        }
        let sound_defect = sound_file::decode_sound_files(
            &sheet.files,
            &mut files,
            sound_file::MAXIMUM_SAMPLE_BYTES,
            maximum_threads,
        )?;
        sheet.defect = sheet.defect.or(sound_defect);
        Self::build_from_sheet(&sheet, files)
    }

    /// Parses a CloneCD control file (.ccd) plus the raw image (.img) and the
    /// optional subchannel data (.sub) into a `CdImage`.
    ///
    /// `ccd_content` is the textual contents of the .ccd control file, `img_data`
    /// is the .img file (contiguous raw 2352-byte sectors), and `sub_data` is
    /// the optional .sub file (96 bytes per sector, the channels P to W with 12
    /// bytes each). An IMG file can lack the end of the disc. The SUB file then covers
    /// the disc or the sectors of the IMG file.
    pub fn from_ccd(
        ccd_content: &str,
        img_data: Vec<u8>,
        sub_data: Option<Vec<u8>>,
    ) -> Result<Self, CdError> {
        let sheet = ccd::parse_ccd_sheet(ccd_content, &img_data, sub_data.as_deref())?;
        let image_sectors = (img_data.len() / usize::from(SECTOR_SIZE_RAW)) as u64;
        let mut image = Self::build_from_sheet(&sheet, vec![img_data])?;
        if let Some(sub) = sub_data {
            let subchannel_size = |sectors: u64| sectors * SUBCHANNEL_BYTES_PER_SECTOR as u64;
            let expected = subchannel_size(image.total_sectors.into());
            let covers_image = image_sectors < u64::from(image.total_sectors)
                && sub.len() as u64 == subchannel_size(image_sectors);
            if sub.len() as u64 != expected && !covers_image {
                return Err(CdError::SubchannelSizeMismatch {
                    expected,
                    actual: sub.len() as u64,
                });
            }
            image.subchannel = Some(sub);
        }
        image.assign_anonymous_identity();
        Ok(image)
    }

    /// Parses a control file of Alcohol 120% (.mds) into a `CdImage`. `data` is the entire content
    /// of its data file (.mdf), which can lack the end of the disc.
    pub fn from_mds(mds_content: &[u8], data: Vec<u8>) -> Result<Self, CdError> {
        let mds = mds::parse_mds(mds_content)?;
        let layout = DiscLayout::new(&mds.extents, mds.session_count, data.len() as u64)?;
        let mut image = Self::from_layout(layout, data)?;
        if let [first_lba, .., last_lba] | [first_lba @ last_lba] = *mds.unreadable_sectors
            && last_lba < image.total_sectors
        {
            image.unreadable_sectors = Some(UnreadableSectors {
                count: mds.unreadable_sectors.len() as u32,
                first_lba,
                last_lba,
            });
        }
        Ok(image)
    }

    /// Parses the entire content of an image of Nero (.nrg) into a `CdImage`.
    pub fn from_nrg(data: Vec<u8>) -> Result<Self, CdError> {
        let layout = nrg::parse_nrg(&data)?;
        Self::from_layout(layout, data)
    }

    /// Takes the sectors and the subchannel data of a disc from the content of its data file.
    fn from_layout(layout: DiscLayout, mut data: Vec<u8>) -> Result<Self, CdError> {
        let subchannel = layout.extract(&mut data);
        let mut image = Self::build_from_sheet(&layout.sheet, vec![data])?;
        image.subchannel = subchannel;
        image.unused_data = layout.unused_data;
        image.assign_anonymous_identity();
        Ok(image)
    }

    /// Builds a one-track data disc from the sectors of an ISO image.
    pub fn from_iso(data: Vec<u8>) -> Result<Self, CdError> {
        let layout = iso::detect_iso_layout(&data)?;
        Self::build_from_sheet(&iso::iso_sheet(layout), vec![data])
    }

    /// Decodes a CHD file with the image of a CD-ROM into a `CdImage`. Large files are decoded by
    /// several threads.
    pub fn from_chd(file: impl Read + Seek + Send) -> Result<Self, CdError> {
        let maximum_threads = available_parallelism().map_or(1, NonZero::get);
        Self::from_chd_with_threads(file, maximum_threads)
    }

    /// Decodes a CHD file with at most the given number of threads.
    fn from_chd_with_threads(
        mut file: impl Read + Seek + Send,
        maximum_threads: usize,
    ) -> Result<Self, CdError> {
        let chd = ChdImage::open(&mut file)?;
        let (sheet, data_length) = chd_image::chd_sheet(&chd)?;
        let placement = sheet::place_tracks(&sheet, &[data_length])?;
        let (data, subchannel) = chd_image::decode_disc(
            file,
            &chd,
            &placement.tracks,
            data_length,
            placement.total_sectors,
            maximum_threads,
        )?;
        Ok(Self::from_parts(placement, data, subchannel))
    }

    /// Builds the tracks of a parsed sheet and takes over the sectors of its files.
    fn build_from_sheet(sheet: &DiscSheet, files: Vec<Vec<u8>>) -> Result<Self, CdError> {
        let mut file_lengths: Vec<u64> = files.iter().map(|file| file.len() as u64).collect();
        if let (Some(length), Some(declared)) = (file_lengths.last_mut(), sheet.declared_length) {
            *length = declared.max(*length);
        }
        let placement = sheet::place_tracks(sheet, &file_lengths)?;
        Ok(Self::from_parts(placement, join_files(files), None))
    }

    /// Creates an image with an anonymous identity.
    fn from_parts(placement: Placement, data: Vec<u8>, subchannel: Option<Vec<u8>>) -> Self {
        let mut image = CdImage {
            tracks: placement.tracks,
            data,
            total_sectors: placement.total_sectors,
            subchannel,
            identity: save_state::ResourceIdentity::new([0; 32], 0),
            source_path: None,
            source_files: Vec::new(),
            source_defect: placement.defect,
            unused_data: placement.unused_data,
            unreadable_sectors: None,
        };
        image.assign_anonymous_identity();
        image
    }

    /// Returns `true` if subchannel data is attached to this image.
    pub fn has_subchannel(&self) -> bool {
        self.subchannel.is_some()
    }

    /// Returns the 12-byte Sub-Q as stored for the given absolute LBA.
    ///
    /// Returns `None` when no subchannel data is attached or the LBA is past
    /// the end of the disc. A block with ADR 1 holds Control/ADR, the track
    /// number, the index, the relative M:S:F, a zero byte, the absolute M:S:F
    /// and the CRC-16. The CRC is not checked.
    pub fn read_subchannel_q(&self, lba: u32) -> Option<SubQ> {
        let sub = self.subchannel.as_ref()?;
        if lba >= self.total_sectors {
            return None;
        }
        read_sub_q(sub, lba)
    }

    /// Returns the number of tracks.
    pub fn track_count(&self) -> u8 {
        self.tracks.len() as u8
    }

    /// Returns the total number of addressable sectors on the disc.
    pub fn total_sectors(&self) -> u32 {
        self.total_sectors
    }

    /// Returns a track by its 1-based track number.
    pub fn track(&self, number: u8) -> Option<&Track> {
        self.tracks.iter().find(|t| t.number == number)
    }

    /// Returns a slice of all tracks.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Finds the track whose sectors from INDEX 01 on contain the given LBA.
    ///
    /// Returns `None` for an LBA in a pregap. A postgap belongs to the track before it.
    pub fn track_for_lba(&self, lba: u32) -> Option<&Track> {
        self.track_with_pregap_for_lba(lba)
            .filter(|track| lba >= track.start_lba)
    }

    /// Finds the track that owns the given LBA. A pregap belongs to the track that follows it, a
    /// postgap to the track before it.
    pub fn track_with_pregap_for_lba(&self, lba: u32) -> Option<&Track> {
        self.tracks
            .iter()
            .rev()
            .find(|track| lba >= track.pregap_lba)
            .filter(|track| lba < track.end_lba())
    }

    /// Returns the first LBA from `lba` on that [`Self::read_sector_raw`] cannot read.
    pub fn first_unreadable_sector(&self, lba: u32) -> u32 {
        let mut lba = lba;
        while let Some(track) = self.track_with_pregap_for_lba(lba) {
            let (first_lba, first_offset) = track.stored_start();
            let stored_end = track.start_lba + track.sector_count;
            let available_bytes = (self.data.len() as u64).saturating_sub(first_offset);
            let available_sectors = available_bytes / u64::from(track.sector_size);
            let is_complete = available_sectors >= u64::from(stored_end - first_lba);
            let readable_end = if is_complete || lba >= stored_end {
                track.end_lba()
            } else {
                first_lba + available_sectors as u32
            };
            if readable_end <= lba {
                break;
            }
            lba = readable_end;
        }
        lba
    }

    /// Returns how many of `count` sectors from `lba` on lie in front of the first sector that
    /// [`Self::read_sector_raw`] cannot read.
    pub(crate) fn readable_sectors(&self, lba: u32, count: u32) -> u32 {
        count.min(self.first_unreadable_sector(lba) - lba)
    }

    /// Reads 2048 bytes of user data from the sector at the given LBA.
    ///
    /// For raw (2352-byte) sectors, extracts the 2048-byte user data portion
    /// starting at offset 16 (after sync + header). For cooked (2048-byte)
    /// sectors, returns the sector data directly. A gap of a data track that is not stored reads
    /// as zero.
    ///
    /// Returns the number of bytes copied, or `None` if the LBA is out of range or belongs
    /// to an audio track or its gaps.
    pub fn read_sector(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
        let track = self.track_with_pregap_for_lba(lba)?;

        let copy_size = SECTOR_SIZE_COOKED as usize;
        if buf.len() < copy_size {
            return None;
        }

        let data_offset = match track.sector_layout {
            SectorLayout::Cooked | SectorLayout::CookedMode2 => 0,
            SectorLayout::RawMode1 => RAW_MODE1_DATA_OFFSET,
            SectorLayout::RawMode2 => RAW_MODE2_DATA_OFFSET,
            SectorLayout::Audio => return None,
        };

        let Some(byte_offset) = track.stored_offset(lba) else {
            buf[..copy_size].fill(0);
            return Some(copy_size);
        };

        let start = byte_offset + data_offset;
        let end = start + copy_size;
        if end > self.data.len() {
            return None;
        }
        buf[..copy_size].copy_from_slice(&self.data[start..end]);

        Some(copy_size)
    }

    /// Reads the 2352-byte frame of the sector at the given LBA. A cooked sector gets a
    /// Mode 1 frame with sync, header, EDC and ECC. A gap that is not stored reads as zero.
    ///
    /// Returns the number of bytes copied. Returns `None` when the LBA lies outside every
    /// track and gap, when the buffer is shorter than 2352 bytes or when the image misses
    /// the data of the sector.
    pub fn read_sector_raw(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
        let track = self.track_with_pregap_for_lba(lba)?;

        let frame = buf.first_chunk_mut::<FRAME_SIZE>()?;
        let Some(byte_offset) = track.stored_offset(lba) else {
            frame.fill(0);
            return Some(FRAME_SIZE);
        };
        let stored = self
            .data
            .get(byte_offset..byte_offset + usize::from(track.sector_size))?;

        match track.sector_layout {
            SectorLayout::Cooked | SectorLayout::CookedMode2 => {
                let user_data = stored.first_chunk::<{ sector_frame::USER_DATA_SIZE }>()?;
                sector_frame::build_mode1_frame(lba, user_data, frame);
            }
            SectorLayout::RawMode1 | SectorLayout::RawMode2 | SectorLayout::Audio => {
                frame.copy_from_slice(stored.first_chunk::<FRAME_SIZE>()?);
            }
        }
        Some(FRAME_SIZE)
    }
}

/// The file extensions of the CD-ROM disc images in lowercase without the dot.
pub const CDROM_EXTENSIONS: &[&str] = &["cue", "ccd", "mds", "nrg", "chd", "iso"];

/// Loads a CD-ROM disc image (`.cue`, `.ccd`, `.mds`, `.nrg`, `.chd` or `.iso`) with its companion
/// data files, returning the image and a short description of the loaded disc.
pub fn load_cd_image(path: &Path) -> Result<(CdImage, String), String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());

    match extension.as_deref() {
        Some("cue") => load_cd_image_cue(path),
        Some("ccd") => load_cd_image_ccd(path),
        Some("mds") => load_cd_image_mds(path),
        Some("nrg") => load_cd_image_nrg(path),
        Some("chd") => load_cd_image_chd(path),
        Some("iso") => load_cd_image_iso(path),
        _ => {
            let extensions: Vec<String> = CDROM_EXTENSIONS
                .iter()
                .map(|extension| format!(".{extension}"))
                .collect();
            Err(format!(
                "Unsupported CD-ROM image {}. The supported extensions are {}",
                path.display(),
                extensions.join(" ")
            ))
        }
    }
}

/// The largest number of bytes of a CUE, CCD or MDS file.
const MAXIMUM_CONTROL_FILE_SIZE: u64 = 8 << 20;

/// The largest number of bytes of a file with the sectors, the samples or the subchannel data of a
/// CD: the longest disc with subchannel data, and room for headers and tags.
const MAXIMUM_DATA_FILE_SIZE: u64 = 1200 << 20;

/// The largest number of bytes of a file with the sectors of a DVD: the capacity of a disc with two
/// layers.
const MAXIMUM_DVD_FILE_SIZE: u64 = 8_543_666_176;

/// A file of an image with its length.
struct ImageFile {
    path: PathBuf,
    length: u64,
}

impl ImageFile {
    /// Finds the file at `path`. Fails for a folder, a device and a pipe.
    fn at(path: &Path) -> io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("it is not a regular file"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            length: metadata.len(),
        })
    }

    /// Finds a file. When it does not exist, finds the file of the same folder whose name differs
    /// only in the case. The first of several such files in name order wins. Returns `None` when no
    /// such file exists and when the folder cannot be listed.
    fn in_any_case(path: &Path) -> Result<Option<Self>, String> {
        match Self::at(path) {
            Ok(file) => return Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(read_failed(path, &error)),
        }

        let parent = path.parent().unwrap_or(Path::new(""));
        let folder = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let lowercase =
            |name: &str| -> String { name.chars().flat_map(char::to_lowercase).collect() };
        let Some(wanted_name) = path.file_name().and_then(OsStr::to_str).map(lowercase) else {
            return Ok(None);
        };
        let Ok(entries) = std::fs::read_dir(folder) else {
            return Ok(None);
        };
        let names = entries
            .map_while(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| {
                name.to_str()
                    .is_some_and(|name| lowercase(name) == wanted_name)
            });
        // A broken link with the exact name also wins over the other names.
        let Some(name) = names.min_by_key(|name| (path.file_name() != Some(name), name.clone()))
        else {
            return Ok(None);
        };
        let found_path = parent.join(name);
        Self::at(&found_path)
            .map(Some)
            .map_err(|error| read_failed(&found_path, &error))
    }

    /// Finds a file that an image needs. Fails when it does not exist, also in another case.
    fn required(path: &Path) -> Result<Self, String> {
        Self::in_any_case(path)?
            .ok_or_else(|| format!("Failed to read {}: the file does not exist", path.display()))
    }

    /// Reads the content of the file. Fails for a file with more than `maximum_length` bytes.
    fn read(&self, maximum_length: u64) -> Result<Vec<u8>, String> {
        if self.length > maximum_length {
            return Err(format!(
                "Failed to read {}: the file has {} bytes. The limit is {maximum_length} bytes",
                self.path.display(),
                self.length
            ));
        }
        let read_content = || {
            let mut content = Vec::new();
            let capacity = usize::try_from(self.length).map_err(io::Error::other)?;
            content.try_reserve_exact(capacity)?;
            File::open(&self.path)?
                .take(self.length)
                .read_to_end(&mut content)?;
            Ok(content)
        };
        read_content().map_err(|error: io::Error| read_failed(&self.path, &error))
    }
}

/// Describes a file that cannot be read.
fn read_failed(path: &Path, error: &io::Error) -> String {
    format!("Failed to read {}: {error}", path.display())
}

/// Reads the entire content of the file at `path`. Fails for a file with more than `maximum_length`
/// bytes.
fn read_file(path: &Path, maximum_length: u64) -> Result<Vec<u8>, String> {
    ImageFile::at(path)
        .map_err(|error| read_failed(path, &error))?
        .read(maximum_length)
}

/// Reads the text of a CUE or CCD file without its byte order mark.
fn read_control_text(path: &Path) -> Result<String, String> {
    let mut content = String::from_utf8(read_file(path, MAXIMUM_CONTROL_FILE_SIZE)?)
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    if content.starts_with(BYTE_ORDER_MARK) {
        content.drain(..BYTE_ORDER_MARK.len_utf8());
    }
    Ok(content)
}

/// Checks the total length of the data files of a sheet. All files together can exceed the longest
/// of them by the length of one CD.
fn check_total_length(lengths: impl Iterator<Item = u64> + Clone) -> Result<(), String> {
    let longest = lengths.clone().max().unwrap_or(0);
    let total = lengths.fold(0, u64::saturating_add);
    let limit = longest.saturating_add(sound_file::MAXIMUM_SAMPLE_BYTES);
    if total > limit {
        return Err(format!(
            "the data files have {total} bytes together. The limit is {limit} bytes"
        ));
    }
    Ok(())
}

/// Joins the contents of the data files. Each file is freed after its copy.
fn join_files(files: Vec<Vec<u8>>) -> Vec<u8> {
    let length = files.iter().map(Vec::len).sum::<usize>();
    let mut files = files.into_iter();
    let mut data = files.next().unwrap_or_default();
    data.reserve_exact(length - data.len());
    for file in files {
        data.extend_from_slice(&file);
    }
    data
}

/// Loads a CUE sheet with its data files and describes the disc.
fn load_cd_image_cue(path: &Path) -> Result<(CdImage, String), String> {
    let cue_content = read_control_text(path)?;
    let file_names = extract_data_filenames(&cue_content)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    let base_path = path.parent().unwrap_or(Path::new("."));
    let data_files = file_names
        .iter()
        .map(|file_name| ImageFile::required(&base_path.join(file_name)))
        .collect::<Result<Vec<_>, _>>()?;
    check_total_length(data_files.iter().map(|file| file.length))
        .map_err(|error| format!("Failed to load {}: {error}", path.display()))?;
    let contents = data_files
        .iter()
        .map(|file| file.read(MAXIMUM_DATA_FILE_SIZE))
        .collect::<Result<Vec<_>, _>>()?;
    let mut source_files = vec![path.to_path_buf()];
    source_files.extend(data_files.into_iter().map(|file| file.path));
    let mut image = CdImage::from_cue_files(&cue_content, contents)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    image.assign_source_identity(path);
    image.source_files = source_files;
    let description = format!(
        "{} ({} tracks, {} sectors)",
        file_names[0],
        image.track_count(),
        image.total_sectors()
    );
    Ok((image, description))
}

/// Loads a CloneCD control file with its IMG and optional SUB file and describes the disc.
fn load_cd_image_ccd(path: &Path) -> Result<(CdImage, String), String> {
    let ccd_content = read_control_text(path)?;
    let img_file = ImageFile::required(&path.with_extension("img"))?;
    let img_data = img_file.read(MAXIMUM_DATA_FILE_SIZE)?;
    let sub_file = ImageFile::in_any_case(&path.with_extension("sub"))?;
    let sub_data = sub_file
        .as_ref()
        .map(|file| file.read(MAXIMUM_DATA_FILE_SIZE))
        .transpose()?;
    let mut image = CdImage::from_ccd(&ccd_content, img_data, sub_data)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    image.assign_source_identity(path);
    let description = describe_disc(&img_file.path, &image, "CCD");
    image.source_files = vec![path.to_path_buf(), img_file.path];
    image.source_files.extend(sub_file.map(|file| file.path));
    Ok((image, description))
}

/// Describes a loaded disc with the name of its data file and the name of its format.
fn describe_disc(data_path: &Path, image: &CdImage, format: &str) -> String {
    let file_name = data_path.file_name().unwrap_or_default();
    format!(
        "{} ({} tracks, {} sectors, {format}{})",
        file_name.display(),
        image.track_count(),
        image.total_sectors(),
        if image.has_subchannel() { "+SUB" } else { "" }
    )
}

/// Loads a control file of Alcohol 120% with its data file and describes the disc.
fn load_cd_image_mds(path: &Path) -> Result<(CdImage, String), String> {
    let parse_failed = |error| format!("Failed to parse {}: {error}", path.display());
    let content = read_file(path, MAXIMUM_CONTROL_FILE_SIZE)?;
    let mds = mds::parse_mds(&content).map_err(parse_failed)?;
    let data_file = ImageFile::required(&mds.data_file_path(path))?;
    let mut image = CdImage::from_mds(&content, data_file.read(MAXIMUM_DVD_FILE_SIZE)?)
        .map_err(parse_failed)?;
    image.assign_source_identity(path);
    let description = describe_disc(&data_file.path, &image, "MDS");
    image.source_files = vec![path.to_path_buf(), data_file.path];
    Ok((image, description))
}

/// Loads an image of Nero and describes the disc.
fn load_cd_image_nrg(path: &Path) -> Result<(CdImage, String), String> {
    let data = read_file(path, MAXIMUM_DATA_FILE_SIZE)?;
    let mut image = CdImage::from_nrg(data)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    image.assign_source_identity(path);
    image.source_files = vec![path.to_path_buf()];
    let description = describe_disc(path, &image, "NRG");
    Ok((image, description))
}

/// Loads a CHD file and describes the disc.
fn load_cd_image_chd(path: &Path) -> Result<(CdImage, String), String> {
    let file = ImageFile::at(path)
        .and_then(|file| File::open(file.path))
        .map_err(|error| read_failed(path, &error))?;
    let mut image = CdImage::from_chd(file)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    image.assign_source_identity(path);
    image.source_files = vec![path.to_path_buf()];
    let description = describe_disc(path, &image, "CHD");
    Ok((image, description))
}

/// Loads an ISO image file and describes the disc.
fn load_cd_image_iso(path: &Path) -> Result<(CdImage, String), String> {
    let data = read_file(path, MAXIMUM_DVD_FILE_SIZE)?;
    let mut image = CdImage::from_iso(data)
        .map_err(|error| format!("Failed to parse {}: {error}", path.display()))?;
    image.assign_source_identity(path);
    image.source_files = vec![path.to_path_buf()];
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("image.iso");
    let description = format!(
        "{} (1 track, {} sectors, ISO)",
        file_name,
        image.total_sectors()
    );
    Ok((image, description))
}

#[cfg(test)]
mod tests {
    use common::{
        cd_sector::{SYNC_PATTERN, edc},
        temporary::TemporaryFolder,
    };
    use test_support::allocation::count_allocated_bytes;

    use super::*;

    #[test]
    fn path_identity_uses_layout_without_hashing_disc_content() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let mut first = CdImage::from_cue(cue, vec![0x11; 2048 * 300]).unwrap();
        let mut second = CdImage::from_cue(cue, vec![0x22; 2048 * 300]).unwrap();
        first.assign_source_identity(Path::new("media/disc.cue"));
        second.assign_source_identity(Path::new("./media/disc.cue"));

        assert_eq!(first.identity(), second.identity());
        assert_eq!(first.clone().identity(), first.identity());
        assert_eq!(
            first.source_path(),
            Some(&save_state::MediaSourcePath::from_path(Path::new(
                "media/disc.cue"
            )))
        );

        second.assign_source_identity(Path::new("media/other.cue"));
        assert_ne!(first.identity(), second.identity());
    }

    /// Builds a raw Mode 1 sector whose user data holds `user_data_byte`.
    pub(super) fn make_raw_data_sector(user_data_byte: u8) -> Vec<u8> {
        let mut sector = vec![0u8; 2352];
        sector[..SYNC_PATTERN.len()].copy_from_slice(&SYNC_PATTERN);
        // Header (4 bytes): minute, second, frame, mode.
        sector[12] = 0x00;
        sector[13] = 0x02;
        sector[14] = 0x00;
        sector[15] = 0x01; // Mode 1
        // User data (2048 bytes).
        for b in &mut sector[16..16 + 2048] {
            *b = user_data_byte;
        }
        sector
    }

    #[test]
    fn single_data_track_cooked() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let sectors = 100u32;
        let bin_data = vec![0xABu8; sectors as usize * 2048];
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        assert_eq!(image.track_count(), 1);
        assert_eq!(image.total_sectors(), 100);

        let track = image.track(1).unwrap();
        assert_eq!(track.number, 1);
        assert_eq!(track.track_type, TrackType::Data);
        assert_eq!(track.sector_size, 2048);
        assert_eq!(track.start_lba, 0);
        assert_eq!(track.sector_count, 100);

        let mut buf = [0u8; 2048];
        let n = image.read_sector(0, &mut buf).unwrap();
        assert_eq!(n, 2048);
        assert!(buf.iter().all(|&b| b == 0xAB));
    }

    /// Verifies that a raw read of a cooked sector returns a built Mode 1 frame.
    #[test]
    fn raw_read_of_a_cooked_sector_builds_a_frame() {
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        let mut bin_data = vec![0u8; 5 * 2048];
        bin_data[3 * 2048..4 * 2048].fill(0xCD);
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        let mut frame = [0u8; 2352];
        assert_eq!(image.read_sector_raw(3, &mut frame), Some(2352));
        assert_eq!(frame[..12], SYNC_PATTERN);
        assert_eq!(frame[12..16], [0x00, 0x02, 0x03, 0x01]);
        assert!(frame[16..2064].iter().all(|&byte| byte == 0xCD));
        assert_eq!(
            u32::from_le_bytes(frame[2064..2068].try_into().unwrap()),
            edc(&frame[..2064])
        );
        assert!(frame[2068..2076].iter().all(|&byte| byte == 0));

        let mut short_buffer = [0u8; 2048];
        assert_eq!(image.read_sector_raw(3, &mut short_buffer), None);
    }

    #[test]
    fn single_data_track_raw() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
"#;
        let mut bin_data = Vec::new();
        for _ in 0..10 {
            bin_data.extend_from_slice(&make_raw_data_sector(0xCD));
        }
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        assert_eq!(image.track_count(), 1);
        assert_eq!(image.total_sectors(), 10);

        // Read cooked (extracts user data from raw sector).
        let mut buf = [0u8; 2048];
        let n = image.read_sector(0, &mut buf).unwrap();
        assert_eq!(n, 2048);
        assert!(buf.iter().all(|&b| b == 0xCD));

        // Read raw (returns full 2352-byte sector).
        let mut raw_buf = [0u8; 2352];
        let n = image.read_sector_raw(0, &mut raw_buf).unwrap();
        assert_eq!(n, 2352);
        assert_eq!(raw_buf[15], 0x01); // Mode 1
    }

    #[test]
    fn multi_track_data_and_audio() {
        let cue = r#"FILE "game.bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:04:00
    INDEX 01 00:06:00
"#;
        // Total file: 300 sectors (track 1) + 150 pregap + 200 sectors (track 2 audio) = 650 sectors.
        let mut bin_data = Vec::new();
        // Track 1: 300 raw data sectors.
        for _ in 0..300 {
            bin_data.extend_from_slice(&make_raw_data_sector(0x11));
        }
        // Track 2 pregap (150 sectors of silence).
        for _ in 0..150 {
            bin_data.extend_from_slice(&[0u8; 2352]);
        }
        // Track 2: 200 audio sectors.
        for _ in 0..200 {
            bin_data.extend_from_slice(&[0xAAu8; 2352]);
        }

        let image = CdImage::from_cue(cue, bin_data).unwrap();

        assert_eq!(image.track_count(), 2);
        assert_eq!(image.total_sectors(), 650); // 450 + 200

        let t1 = image.track(1).unwrap();
        assert_eq!(t1.track_type, TrackType::Data);
        assert_eq!(t1.start_lba, 0);
        assert_eq!(t1.sector_count, 300);

        let t2 = image.track(2).unwrap();
        assert_eq!(t2.track_type, TrackType::Audio);
        assert_eq!(t2.start_lba, 450);
        assert_eq!(t2.pregap_lba, 300);
        assert_eq!(t2.sector_count, 200);

        // Read from track 1.
        let mut buf = [0u8; 2048];
        assert!(image.read_sector(0, &mut buf).is_some());
        assert!(buf.iter().all(|&b| b == 0x11));

        // Read from track 2 (audio, raw read).
        let mut raw_buf = [0u8; 2352];
        assert!(image.read_sector_raw(450, &mut raw_buf).is_some());
        assert!(raw_buf.iter().all(|&b| b == 0xAA));

        // Track lookup.
        assert_eq!(image.track_for_lba(0).unwrap().number, 1);
        assert_eq!(image.track_for_lba(299).unwrap().number, 1);
        assert_eq!(image.track_for_lba(450).unwrap().number, 2);
        assert_eq!(image.track_for_lba(649).unwrap().number, 2);

        // Out of range.
        assert!(image.track_for_lba(300).is_none()); // Pregap of track 2.
        assert!(image.track_for_lba(650).is_none());

        // Track lookup with pregap.
        for (lba, number) in [(0, 1), (299, 1), (300, 2), (449, 2), (450, 2), (649, 2)] {
            assert_eq!(image.track_with_pregap_for_lba(lba).unwrap().number, number);
        }
        assert!(image.track_with_pregap_for_lba(650).is_none());
    }

    #[test]
    fn track_for_lba_empty_disc() {
        // Edge case: valid disc but LBA way out of range.
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0u8; 2048 * 10];
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        assert!(image.track_for_lba(10).is_none());
        assert!(image.track_for_lba(1000).is_none());
    }

    #[test]
    fn read_sector_buffer_too_small() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0u8; 2048 * 5];
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        let mut small_buf = [0u8; 1024];
        assert!(image.read_sector(0, &mut small_buf).is_none());
    }

    #[test]
    fn read_sector_out_of_range() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0u8; 2048 * 5];
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        let mut buf = [0u8; 2048];
        assert!(image.read_sector(5, &mut buf).is_none());
        assert!(image.read_sector(100, &mut buf).is_none());
    }

    /// Builds a file of raw audio sectors. Each byte of a sector holds its number.
    pub(super) fn numbered_sectors(numbers: std::ops::Range<u8>) -> Vec<u8> {
        numbers.flat_map(|number| [number; 2352]).collect()
    }

    /// Checks number, pregap start, track start, sector count and pregap storage of all tracks.
    pub(super) fn assert_layout(image: &CdImage, expected: &[(u8, u32, u32, u32, bool)]) {
        let layout: Vec<_> = image
            .tracks()
            .iter()
            .map(|track| {
                (
                    track.number,
                    track.pregap_lba,
                    track.start_lba,
                    track.sector_count,
                    track.has_stored_pregap,
                )
            })
            .collect();
        assert_eq!(layout, expected);
    }

    /// Checks that the disc consists of raw sectors with the given bytes.
    pub(super) fn assert_raw_sectors(image: &CdImage, expected: &[u8]) {
        assert_eq!(image.total_sectors(), expected.len() as u32);
        let mut frame = [0xEE; 2352];
        for (lba, &byte) in expected.iter().enumerate() {
            assert_eq!(image.read_sector_raw(lba as u32, &mut frame), Some(2352));
            assert!(frame.iter().all(|&value| value == byte), "LBA {lba}");
        }
        assert!(
            image
                .read_sector_raw(expected.len() as u32, &mut frame)
                .is_none()
        );
        assert_eq!(image.first_unreadable_sector(0), expected.len() as u32);
    }

    #[test]
    fn only_a_data_pregap_gives_user_data() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    PREGAP 00:00:01
    INDEX 01 00:00:00
FILE \"3.bin\" BINARY
  TRACK 03 MODE1/2352
    PREGAP 00:00:01
    INDEX 01 00:00:00
FILE \"4.bin\" BINARY
  TRACK 04 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:00:01
FILE \"5.bin\" BINARY
  TRACK 05 MODE1/2352
    INDEX 00 00:00:00
    INDEX 01 00:00:01
";
        let data_pregap = [make_raw_data_sector(0x55), make_raw_data_sector(0x66)].concat();
        let files = vec![
            make_raw_data_sector(0x11),
            numbered_sectors(2..3),
            make_raw_data_sector(0x33),
            numbered_sectors(4..6),
            data_pregap,
        ];
        let image = CdImage::from_cue_files(sheet, files).unwrap();
        let expected = [
            Some(0x11),
            None,
            None,
            Some(0),
            Some(0x33),
            None,
            None,
            Some(0x55),
            Some(0x66),
        ];
        assert_eq!(image.total_sectors(), expected.len() as u32);
        for (lba, byte) in expected.into_iter().enumerate() {
            let mut user_data = [0xEE; 2048];
            let length = image.read_sector(lba as u32, &mut user_data);
            assert_eq!(length, byte.map(|_| 2048), "LBA {lba}");
            assert!(byte.is_none_or(|byte| user_data == [byte; 2048]));
        }
    }

    #[test]
    fn identity_tells_a_stored_from_a_missing_pregap() {
        let identities = ["PREGAP 00:00:02", "INDEX 00 00:00:00"].map(|pregap| {
            let sheet = format!(
                "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    {pregap}
    INDEX 01 00:00:02
"
            );
            let files = vec![numbered_sectors(1..2), numbered_sectors(2..7)];
            let image = CdImage::from_cue_files(&sheet, files).unwrap();
            assert_eq!(image.track(2).unwrap().start_lba, 3);
            assert_eq!(image.track(2).unwrap().file_offset, 3 * 2352);
            image.identity()
        });
        assert_ne!(identities[0], identities[1]);
    }

    #[test]
    fn first_unreadable_sector_agrees_with_raw_reads() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 00:00:05
  TRACK 03 AUDIO
    INDEX 00 00:00:09
    INDEX 01 00:00:12
  TRACK 04 AUDIO
    PREGAP 00:00:03
    INDEX 01 00:00:17
";
        for sectors in [8, 11, 12, 17, 20] {
            let image = CdImage::from_cue(sheet, vec![1; sectors * 2352]).unwrap();
            let mut frame = [0; 2352];
            for lba in 0..30 {
                let expected = (lba..)
                    .find(|&lba| image.read_sector_raw(lba, &mut frame).is_none())
                    .unwrap();
                assert_eq!(image.first_unreadable_sector(lba), expected);
            }
        }
        // The end of the data is missing.
        let mut image = CdImage::from_cue(sheet, vec![1; 20 * 2352]).unwrap();
        image.data.truncate(15 * 2352 + 100);
        assert_eq!(image.first_unreadable_sector(0), 15);
        assert_eq!(image.first_unreadable_sector(12), 15);
        assert_eq!(image.first_unreadable_sector(15), 15);
        assert_eq!(image.first_unreadable_sector(u32::MAX), u32::MAX);
    }

    #[test]
    fn sector_read_at_track_boundary() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 MODE1/2048
    INDEX 01 00:02:00
"#;
        // Track 1: LBA 0-149 (150 sectors), Track 2: LBA 150+.
        let mut bin_data = vec![0x11u8; 2048 * 150]; // Track 1.
        bin_data.extend_from_slice(&vec![0x22u8; 2048 * 50]); // Track 2.

        let image = CdImage::from_cue(cue, bin_data).unwrap();

        let mut buf = [0u8; 2048];

        // Last sector of track 1.
        let n = image.read_sector(149, &mut buf).unwrap();
        assert_eq!(n, 2048);
        assert!(buf.iter().all(|&b| b == 0x11));

        // First sector of track 2.
        let n = image.read_sector(150, &mut buf).unwrap();
        assert_eq!(n, 2048);
        assert!(buf.iter().all(|&b| b == 0x22));
    }

    #[test]
    fn mode2_track() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0u8; 2352 * 10];
        let image = CdImage::from_cue(cue, bin_data).unwrap();
        assert_eq!(image.track_count(), 1);
        assert_eq!(image.track(1).unwrap().track_type, TrackType::Data);
        assert_eq!(image.track(1).unwrap().sector_size, 2352);
    }

    #[test]
    fn mode2_track_cooked_read_uses_mode2_user_data_offset() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE2/2352
    INDEX 01 00:00:00
"#;
        let mut sector = vec![0u8; 2352];
        sector[15] = 0x02;
        sector[16..24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x11, 0x22, 0x33, 0x44]);
        sector[24] = 0x01;
        sector[25..30].copy_from_slice(b"CD001");
        sector[30] = 0x01;

        let image = CdImage::from_cue(cue, sector).unwrap();

        let mut buf = [0u8; 2048];
        let count = image.read_sector(0, &mut buf).unwrap();
        assert_eq!(count, 2048);
        assert_eq!(buf[0], 0x01);
        assert_eq!(&buf[1..6], b"CD001");
        assert_eq!(buf[6], 0x01);
    }

    /// Builds a raw Mode 2 sector whose user data holds `user_byte`.
    pub(super) fn make_raw_mode2_sector(user_byte: u8) -> Vec<u8> {
        let mut sector = vec![0u8; 2352];
        sector[..SYNC_PATTERN.len()].copy_from_slice(&SYNC_PATTERN);
        sector[12] = 0x00;
        sector[13] = 0x02;
        sector[14] = 0x00;
        sector[15] = 0x02;
        for b in &mut sector[24..24 + 2048] {
            *b = user_byte;
        }
        sector
    }

    /// Builds the subchannel block of a sector with the given Q channel and
    /// ones in all other channels.
    fn subchannel_block(sub_q: &[u8; 12]) -> [u8; 96] {
        let mut block = [0xFFu8; 96];
        block[12..24].copy_from_slice(sub_q);
        block
    }

    #[test]
    fn read_subchannel_q_returns_the_q_channel() {
        let ccd = "[TRACK 1]\nMODE=1\nINDEX 1=0\n";
        let img: Vec<u8> = (0..2).flat_map(|_| make_raw_data_sector(0x00)).collect();
        let expected_q = [
            0x41u8, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x28, 0x32,
        ];
        let mut sub = Vec::new();
        sub.extend_from_slice(&subchannel_block(&expected_q));
        sub.extend_from_slice(&[0u8; 96]); // Second sector: all zeros.
        let image = CdImage::from_ccd(ccd, img, Some(sub)).unwrap();
        assert_eq!(image.read_subchannel_q(0).unwrap(), expected_q);
        assert_eq!(image.read_subchannel_q(1).unwrap(), [0u8; 12]);
    }

    #[test]
    fn read_subchannel_q_out_of_range() {
        let ccd = "[TRACK 1]\nMODE=1\nINDEX 1=0\n";
        let img: Vec<u8> = (0..2).flat_map(|_| make_raw_data_sector(0x00)).collect();
        let sub = vec![0u8; 2 * 96];
        let image = CdImage::from_ccd(ccd, img, Some(sub)).unwrap();
        assert!(image.read_subchannel_q(2).is_none());
    }

    #[test]
    fn read_subchannel_q_returns_none_without_data() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let image = CdImage::from_cue(cue, vec![0u8; 2048 * 5]).unwrap();
        assert!(!image.has_subchannel());
        assert!(image.read_subchannel_q(0).is_none());
    }

    /// Verifies that a one-file sheet keeps the file vector as the disc data and that a
    /// two-file sheet reads the sectors of both files.
    #[test]
    fn single_file_sheet_keeps_the_data() {
        let single_cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let single_data: Vec<u8> = (0..8u8).flat_map(|index| [index; 2048]).collect();
        let single_pointer = single_data.as_ptr();
        let single = CdImage::from_cue(single_cue, single_data).unwrap();
        assert_eq!(single.data.as_ptr(), single_pointer);
        assert_eq!(single.total_sectors(), 8);
        let mut buffer = [0u8; 2048];
        for lba in 0..8u32 {
            assert_eq!(single.read_sector(lba, &mut buffer), Some(2048));
            assert!(buffer.iter().all(|&byte| byte == lba as u8));
        }

        let double_cue = r#"FILE "track01.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
FILE "track02.bin" BINARY
  TRACK 02 MODE1/2048
    INDEX 01 00:00:00
"#;
        let first_file = vec![0x11u8; 3 * 2048];
        let second_file = vec![0x22u8; 2 * 2048];
        let double = CdImage::from_cue_files(double_cue, vec![first_file, second_file]).unwrap();
        assert_eq!(double.total_sectors(), 5);
        for (lba, expected) in [(0, 0x11), (2, 0x11), (3, 0x22), (4, 0x22)] {
            assert_eq!(double.read_sector(lba, &mut buffer), Some(2048));
            assert!(buffer.iter().all(|&byte| byte == expected));
        }
    }

    /// Verifies that `load_cd_image` loads an ISO file by its extension in any case.
    #[test]
    fn load_cd_image_reads_iso_file() {
        let folder = common::temporary::TemporaryFolder::new("cdrom_iso");
        let mut data = vec![0u8; 20 * 2048];
        data[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
        let path = folder.write_file("disc.ISO", &data);

        let (image, description) = load_cd_image(&path).unwrap();
        assert_eq!(description, "disc.ISO (1 track, 20 sectors, ISO)");
        assert_eq!(
            image.source_path(),
            Some(&save_state::MediaSourcePath::from_path(&path))
        );
    }

    /// Verifies the search for the files beside a CCD file, the list of the source files, and that a
    /// SUB file that cannot be read is an error.
    #[test]
    fn load_cd_image_finds_the_files_beside_a_ccd_file() {
        let load = |folder: &TemporaryFolder| load_cd_image(&folder.path().join("disc.ccd"));
        let new_folder = |img_name: &str| {
            let folder = TemporaryFolder::new("ccd-companions");
            folder.write_file("disc.ccd", b"[TRACK 1]\nMODE=0\nINDEX 1=0\n");
            folder.write_file(img_name, &numbered_sectors(1..3));
            folder.write_file("other.sub", &[0; 7]);
            folder
        };

        for (img_name, sub_name) in [
            ("disc.img", None),
            ("disc.IMG", None),
            ("disc.Img", Some("disc.sub")),
            ("disc.img", Some("disc.SUB")),
            ("DISC.img", Some("Disc.SUB")),
        ] {
            let folder = new_folder(img_name);
            if let Some(name) = sub_name {
                folder.write_file(name, &[0x5A; 2 * 96]);
            }
            let (image, _) = load(&folder).unwrap();
            assert_eq!(image.has_subchannel(), sub_name.is_some());
            let names = ["disc.ccd", img_name].into_iter().chain(sub_name);
            let expected: Vec<PathBuf> = names.map(|name| folder.path().join(name)).collect();
            assert_eq!(image.source_files(), expected);
        }

        let folder = new_folder("disc.bin");
        let error = load(&folder).unwrap_err();
        assert!(
            error.contains("disc.img: the file does not exist"),
            "{error}"
        );
        for name in ["disc.sub", "disc.SUB"] {
            let folder = new_folder("disc.img");
            std::fs::create_dir(folder.path().join(name)).unwrap();
            let error = load(&folder).unwrap_err();
            assert!(error.contains("Failed to read") && error.contains(name));
        }
    }

    /// Verifies that a folder without read permission gives the files with the exact names, and that
    /// a missing file has the error of its name.
    #[cfg(unix)]
    #[test]
    fn load_cd_image_works_in_a_folder_that_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let folder = TemporaryFolder::new("unreadable-folder");
        let set_mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(folder.path(), permissions).unwrap();
        };
        let ccd = folder.write_file("disc.ccd", b"[TRACK 1]\nMODE=0\nINDEX 1=0\n");
        folder.write_file("disc.img", &numbered_sectors(1..3));
        let other_ccd = folder.write_file("other.ccd", b"[TRACK 1]\nMODE=0\nINDEX 1=0\n");
        set_mode(0o311);
        // The user root can list every folder.
        let is_listable = std::fs::read_dir(folder.path()).is_ok();
        let results = [&ccd, &other_ccd].map(|path| load_cd_image(path));
        set_mode(0o755);
        if is_listable {
            return;
        }
        let [image, missing] = results;
        assert!(!image.unwrap().0.has_subchannel());
        let error = missing.unwrap_err();
        assert!(
            error.ends_with("other.img: the file does not exist"),
            "{error}"
        );
    }

    /// Verifies that the exact extension wins and that a broken link is an error.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_companion_file_with_the_exact_extension_wins() {
        let folder = TemporaryFolder::new("ccd-companion-order");
        let path = folder.write_file("disc.ccd", b"");
        let upper = folder.write_file("disc.SUB", b"upper");
        let mixed = folder.write_file("disc.Sub", b"mixed");
        let read = || {
            let file = ImageFile::in_any_case(&path.with_extension("sub")).unwrap()?;
            let content = file.read(MAXIMUM_DATA_FILE_SIZE).unwrap();
            Some((file.path, content))
        };
        assert_eq!(read(), Some((upper, b"upper".to_vec())));
        let exact = folder.write_file("disc.sub", b"exact");
        assert_eq!(read(), Some((exact.clone(), b"exact".to_vec())));
        std::fs::remove_file(&exact).unwrap();
        std::fs::remove_file(folder.path().join("disc.SUB")).unwrap();
        std::fs::remove_file(mixed).unwrap();
        assert_eq!(read(), None);
        std::os::unix::fs::symlink("missing", &exact).unwrap();
        assert!(ImageFile::in_any_case(&path.with_extension("sub")).is_err());
    }

    /// Verifies the search for the data files of a CUE sheet with a missing file, a file name in
    /// another case, and an exact match beside other cases. Linux file systems tell the case apart.
    #[cfg(target_os = "linux")]
    #[test]
    fn load_cd_image_finds_the_files_of_a_cue_sheet_in_any_case() {
        for (sheet_name, file_names, expected) in [
            ("disc.BIN", vec!["disc.bin"], "disc.bin"),
            ("DISC 1.bin", vec!["Disc 1.Bin", "disc.bin"], "Disc 1.Bin"),
            (
                "\u{c4}\u{3a3}.bin",
                vec!["\u{e4}\u{3c3}.BIN"],
                "\u{e4}\u{3c3}.BIN",
            ),
            (
                "data/disc.bin",
                vec!["data/DISC.bin", "Disc.bin"],
                "data/DISC.bin",
            ),
            (
                "disc.bin",
                vec!["DISC.BIN", "disc.bin", "Disc.bin"],
                "disc.bin",
            ),
            (
                "disc.bin",
                vec!["disc.BIN", "Disc.bin", "DISC.BIN"],
                "DISC.BIN",
            ),
        ] {
            let folder = TemporaryFolder::new("cue-names");
            std::fs::create_dir(folder.path().join("data")).unwrap();
            let sheet =
                format!("FILE \"{sheet_name}\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n");
            let sheet_path = folder.write_file("disc.cue", sheet.as_bytes());
            for name in &file_names {
                let sector_count = if *name == expected { 3 } else { 1 };
                folder.write_file(name, &vec![0x5A; sector_count * 2352]);
            }
            let (image, _) = load_cd_image(&sheet_path).unwrap();
            assert_eq!(image.total_sectors(), 3, "{sheet_name}");
            assert_eq!(
                image.source_files(),
                [sheet_path, folder.path().join(expected)]
            );
        }

        for missing_name in ["Disc.bin", "folder/Disc.bin"] {
            let folder = TemporaryFolder::new("cue-missing");
            let sheet =
                format!("FILE \"{missing_name}\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n");
            let sheet_path = folder.write_file("disc.cue", sheet.as_bytes());
            folder.write_file("disc.img", &[0x5A; 2352]);
            let error = load_cd_image(&sheet_path).unwrap_err();
            let expected = format!("{missing_name}: the file does not exist");
            assert!(error.ends_with(&expected), "{error}");
        }

        let folder = TemporaryFolder::new("cue-broken-link");
        folder.write_file("DISC.BIN", b"other");
        let link = folder.path().join("disc.bin");
        std::os::unix::fs::symlink("missing", &link).unwrap();
        let error = ImageFile::required(&link)
            .map(|file| file.path)
            .unwrap_err();
        assert!(error.contains("disc.bin"), "{error}");
    }

    /// Verifies that `load_cd_image` rejects an unknown or a missing extension and lists the
    /// known ones.
    #[test]
    fn load_cd_image_rejects_unknown_extension() {
        let error = load_cd_image(Path::new("disc.bin")).unwrap_err();
        assert!(error.contains("Unsupported CD-ROM image"), "{error}");
        assert!(error.contains(".cue .ccd .mds .nrg .chd .iso"), "{error}");

        let error = load_cd_image(Path::new("disc")).unwrap_err();
        assert!(error.contains("Unsupported CD-ROM image"), "{error}");
        assert!(error.contains(".cue .ccd .mds .nrg .chd .iso"), "{error}");
    }

    /// Verifies that a CUE and a CCD file with a byte order mark load.
    #[test]
    fn load_cd_image_skips_a_byte_order_mark() {
        let folder = common::temporary::TemporaryFolder::new("cdrom_byte_order_mark");
        folder.write_file("disc.img", &numbered_sectors(1..4));
        for (name, content) in [
            (
                "disc.cue",
                "\u{FEFF}FILE \"disc.img\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
            ),
            ("disc.ccd", "\u{FEFF}[TRACK 1]\nMODE=0\nINDEX 1=0\n"),
        ] {
            let path = folder.write_file(name, content.as_bytes());
            let (image, _) = load_cd_image(&path).unwrap();
            assert_raw_sectors(&image, &[1, 2, 3]);
        }
    }

    /// Returns the number of allocated bytes and the error of the load of an image.
    fn failed_load(path: &Path) -> (usize, String) {
        let (allocated, result) = count_allocated_bytes(|| load_cd_image(path));
        (allocated, result.unwrap_err())
    }

    /// Verifies that the size of the data files of a CUE sheet is checked before their content is
    /// read.
    #[test]
    fn a_repeated_data_file_does_not_multiply_the_memory() {
        let folder = TemporaryFolder::new("repeated-data-file");
        let sheet = |file_name: &str, count: usize| -> String {
            (1..=count)
                .map(|number| {
                    format!(
                        "FILE \"{file_name}\" BINARY\nTRACK {number} AUDIO\nINDEX 01 00:00:00\n"
                    )
                })
                .collect()
        };
        folder.write_file("small.bin", &numbered_sectors(1..3));
        let path = folder.write_file("small.cue", sheet("small.bin", 2).as_bytes());
        let (image, _) = load_cd_image(&path).unwrap();
        assert_raw_sectors(&image, &[1, 2, 1, 2]);

        let data_file = File::create(folder.path().join("big.bin")).unwrap();
        data_file.set_len(600 << 20).unwrap();
        let path = folder.write_file("big.cue", sheet("big.bin", 3).as_bytes());
        let (allocated, error) = failed_load(&path);
        assert!(
            error.contains("the data files have 1887436800 bytes together"),
            "{error}"
        );
        assert!(allocated < 1 << 16, "{allocated} bytes");
    }

    #[test]
    fn control_files_have_a_size_limit() {
        let folder = TemporaryFolder::new("control-file-size");
        for name in ["disc.cue", "disc.ccd", "disc.mds"] {
            let path = folder.path().join(name);
            let file = File::create(&path).unwrap();
            file.set_len(MAXIMUM_CONTROL_FILE_SIZE + 1).unwrap();
            let (allocated, error) = failed_load(&path);
            assert!(
                error.contains("the file has 8388609 bytes. The limit is"),
                "{error}"
            );
            assert!(allocated < 1 << 16, "{allocated} bytes");
        }
    }

    #[test]
    fn only_regular_files_are_read() {
        let folder = TemporaryFolder::new("regular-files");
        for extension in CDROM_EXTENSIONS {
            let path = folder.path().join("disc").with_extension(extension);
            std::fs::create_dir(&path).unwrap();
            let (_, error) = failed_load(&path);
            assert!(error.ends_with("it is not a regular file"), "{error}");
        }
    }

    /// Verifies that a sheet cannot name a device with endless data.
    #[cfg(unix)]
    #[test]
    fn a_device_as_a_data_file_is_an_error() {
        let sheet = b"FILE \"/dev/zero\" BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n";
        let folder = TemporaryFolder::new("device-as-data-file");
        let (_, error) = failed_load(&folder.write_file("disc.cue", sheet));
        assert!(
            error.ends_with("/dev/zero: it is not a regular file"),
            "{error}"
        );
    }

    /// Verifies that the declared length of a sparse file is checked before its content is read.
    #[test]
    fn data_files_have_a_size_limit() {
        let folder = TemporaryFolder::new("data-file-size");
        let sheet = |name: &str, format: &str| {
            format!("FILE \"{name}\" {format}\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n")
        };
        let ccd = "[TRACK 1]\nMODE=0\nINDEX 1=0\n";
        folder.write_file("raw.cue", sheet("raw.bin", "BINARY").as_bytes());
        folder.write_file("wave.cue", sheet("wave.wav", "WAVE").as_bytes());
        folder.write_file("image.ccd", ccd.as_bytes());
        folder.write_file("subchannel.ccd", ccd.as_bytes());
        folder.write_file("subchannel.img", &numbered_sectors(1..3));
        folder.write_file("alcohol.mds", &mds::tests::valid_file());
        for (name, data_name, limit) in [
            ("raw.cue", "raw.bin", MAXIMUM_DATA_FILE_SIZE),
            ("wave.cue", "wave.wav", MAXIMUM_DATA_FILE_SIZE),
            ("image.ccd", "image.img", MAXIMUM_DATA_FILE_SIZE),
            ("subchannel.ccd", "subchannel.sub", MAXIMUM_DATA_FILE_SIZE),
            ("alcohol.mds", "alcohol.mdf", MAXIMUM_DVD_FILE_SIZE),
            ("nero.nrg", "nero.nrg", MAXIMUM_DATA_FILE_SIZE),
            ("dvd.iso", "dvd.iso", MAXIMUM_DVD_FILE_SIZE),
        ] {
            let data_path = folder.path().join(data_name);
            let file = File::create(&data_path).unwrap();
            file.set_len(limit + 1).unwrap();
            let (allocated, error) = failed_load(&folder.path().join(name));
            let expected = format!(
                "{data_name}: the file has {} bytes. The limit is {limit} bytes",
                limit + 1
            );
            assert!(error.ends_with(&expected), "{error}");
            assert!(allocated < 1 << 16, "{name}: {allocated} bytes");
        }
    }
}
