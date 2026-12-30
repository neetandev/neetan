//! Floppy disk image format parsers for FDC emulation.
//!
//! Supports these floppy image formats:
//! - **D88** (.d88/.d98/.88d/.98d): Standard D88 format with per-sector metadata.
//! - **D77** (.d77): Fujitsu FM-7 disk format; a byte-compatible D88 container.
//! - **HDM** (.hdm): Headerless raw sector format for 2HD floppies.
//! - **NFD** (.nfd): T98Next format with per-sector metadata (R0 and R1 revisions).
//! - **FDI** (.fdi): Anex86 PC-98 format with a geometry header and raw sectors.
//! - **2D** (.2d): Headerless raw sector format for Sharp X1 2D floppies.
//! - **1D** (.dsk, 163,840 bytes): Headerless raw sector format for PC-6601 1D floppies.
//! - **DIM** (.dim): X68000 DIFC.X container with a per-track saved-flag table.
//! - **XDF** (.xdf/.2hd): Headerless raw sector format for X68000 2HD floppies.
//! - **IMG** (.img/.ima): Headerless raw sector format for IBM PC floppies.
//! - **IBM XDF** (.xdf/.img, 1,884,160 bytes): IBM Extended Density Format.
//! - **MSX DSK** (.dsk): Headerless raw sector format for MSX floppies.
//!
//! A file of every format can have a compression around it: lzip (.lz), gzip (.gz) or
//! Zstandard (.zst).

mod backend;
mod blank;
pub mod compression;
pub mod d88;
pub mod dim;
pub mod fdi;
pub mod file;
pub mod format;
mod geometry;
pub mod hdm;
pub mod ibm_xdf;
pub mod img;
pub mod msx_dsk;
pub mod nfd;
pub mod one_d;
#[cfg(test)]
pub(crate) mod test_support;
pub mod two_d;
pub mod xdf;

use std::{
    error::Error,
    fmt,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};

use backend::{FloppyBackend, is_permission_error};
pub use blank::{FloppyContainer, blank_floppy_image_bytes};
use common::{error, info};
pub use d88::{D88Disk, D88Error, D88MediaType, D88Sector};
pub use geometry::FloppyGeometry;
pub use msx_dsk::{MsxDskError, MsxDskGeometry};
use nfd::NfdR1TrackExtra;
pub use nfd::{NfdExtra, NfdRevision};

use crate::floppy_drive::{FloppyDrive, TrackPitch};

/// The original format of a loaded floppy image (used for serialization).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloppyFormat {
    /// Standard D88 format (.d88/.d98/.88d/.98d).
    D88,
    /// Fujitsu FM-7 disk format (.d77); a byte-compatible D88 container.
    D77,
    /// Headerless raw sector format (.hdm).
    Hdm,
    /// T98Next floppy format, R0 revision (.nfd, magic `T98FDDIMAGE.R0`).
    NfdR0,
    /// T98Next floppy format, R1 revision (.nfd, magic `T98FDDIMAGE.R1`).
    NfdR1,
    /// Headerless raw 2D sector format (.2d).
    TwoD,
    /// Headerless raw 1D sector format (.dsk, 163,840 bytes).
    OneD,
    /// X68000 DIFC.X container (.dim).
    Dim,
    /// Headerless raw X68000 2HD sector format (.xdf/.2hd).
    Xdf,
    /// Headerless raw IBM PC sector format (.img/.ima).
    Img,
    /// IBM Extended Density Format (.xdf/.img, 1,884,160 bytes).
    IbmXdf,
    /// Headerless raw MSX sector format (.dsk).
    MsxDsk(MsxDskGeometry),
    /// Anex86 FDI format (.fdi) with a geometry header.
    Fdi,
}

impl FloppyFormat {
    /// Returns whether the parser of the format fills the track table from one
    /// geometry and stores the sectors of a track in logical order.
    pub const fn has_fixed_layout(self) -> bool {
        match self {
            FloppyFormat::Hdm
            | FloppyFormat::Xdf
            | FloppyFormat::TwoD
            | FloppyFormat::OneD
            | FloppyFormat::Img
            | FloppyFormat::MsxDsk(_)
            | FloppyFormat::Dim
            | FloppyFormat::Fdi => true,
            FloppyFormat::D88
            | FloppyFormat::D77
            | FloppyFormat::NfdR0
            | FloppyFormat::NfdR1
            | FloppyFormat::IbmXdf => false,
        }
    }
}

/// Format-specific metadata preserved so an image can be re-emitted
/// losslessly. Exactly one variant is present per non-canonical container
/// format; canonical formats carry no extra.
#[derive(Debug, Clone)]
pub enum FormatExtra {
    /// DIM (X68000 DIFC.X) container header, preserved verbatim.
    Dim(Box<[u8; dim::DIM_HEADER_SIZE]>),
    /// NFD (T98-Next) container and per-sector metadata.
    Nfd(Box<NfdExtra>),
    /// FDI (Anex86) header up to its declared size, preserved verbatim.
    Fdi(Box<[u8]>),
}

/// A parsed floppy disk image.
#[derive(Debug, Clone)]
pub struct FloppyImage {
    /// The underlying D88 disk data (canonical internal representation).
    disk: D88Disk,
    /// Original image format.
    pub format: FloppyFormat,
    /// Format-specific metadata preserved for lossless re-emit. For NFD it is
    /// kept aligned with the disk tracks and sectors, so the disk structure
    /// must only be mutated through `FloppyImage` methods.
    extra: Option<FormatExtra>,
}

impl Deref for FloppyImage {
    type Target = D88Disk;
    fn deref(&self) -> &Self::Target {
        &self.disk
    }
}

impl DerefMut for FloppyImage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.disk
    }
}

impl FloppyImage {
    /// Creates a `FloppyImage` from a pre-parsed `D88Disk`.
    pub fn from_d88(disk: D88Disk) -> Self {
        Self {
            disk,
            format: FloppyFormat::D88,
            extra: None,
        }
    }

    /// Parses a D88 floppy image from raw bytes.
    pub fn from_d88_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = D88Disk::from_bytes(data).map_err(FloppyError::D88)?;
        Ok(Self {
            disk,
            format: FloppyFormat::D88,
            extra: None,
        })
    }

    /// Parses a D77 floppy image from raw bytes. D77 is the FM-7 disk format and
    /// shares the D88 container layout, so it parses through the same path while
    /// keeping its own format tag for lossless re-emit.
    pub fn from_d77_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = D88Disk::from_bytes(data).map_err(FloppyError::D88)?;
        Ok(Self {
            disk,
            format: FloppyFormat::D77,
            extra: None,
        })
    }

    /// Parses an HDM floppy image from raw bytes.
    pub fn from_hdm_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = hdm::from_bytes(data).map_err(FloppyError::Hdm)?;
        Ok(Self {
            disk,
            format: FloppyFormat::Hdm,
            extra: None,
        })
    }

    /// Parses an NFD floppy image from raw bytes, keeping the container and
    /// per-sector metadata for lossless re-emit.
    pub fn from_nfd_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let (disk, extra) = nfd::from_bytes(data).map_err(FloppyError::Nfd)?;
        let format = match extra.revision() {
            NfdRevision::R0 => FloppyFormat::NfdR0,
            NfdRevision::R1 => FloppyFormat::NfdR1,
        };
        Ok(Self {
            disk,
            format,
            extra: Some(FormatExtra::Nfd(extra)),
        })
    }

    /// Parses a 2D floppy image from raw bytes.
    pub fn from_2d_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = two_d::from_bytes(data).map_err(FloppyError::TwoD)?;
        Ok(Self {
            disk,
            format: FloppyFormat::TwoD,
            extra: None,
        })
    }

    /// Parses a raw 1D floppy image from raw bytes.
    pub fn from_1d_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = one_d::from_bytes(data).map_err(FloppyError::OneD)?;
        Ok(Self {
            disk,
            format: FloppyFormat::OneD,
            extra: None,
        })
    }

    /// Parses a DIM floppy image from raw bytes, keeping the container header.
    pub fn from_dim_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let (disk, header) = dim::from_bytes(data).map_err(FloppyError::Dim)?;
        Ok(Self {
            disk,
            format: FloppyFormat::Dim,
            extra: Some(FormatExtra::Dim(header)),
        })
    }

    /// Parses an FDI floppy image from raw bytes, keeping the header.
    pub fn from_fdi_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let (disk, header) = fdi::from_bytes(data).map_err(FloppyError::Fdi)?;
        Ok(Self {
            disk,
            format: FloppyFormat::Fdi,
            extra: Some(FormatExtra::Fdi(header)),
        })
    }

    /// Parses an XDF floppy image from raw bytes.
    pub fn from_xdf_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = xdf::from_bytes(data).map_err(FloppyError::Xdf)?;
        Ok(Self {
            disk,
            format: FloppyFormat::Xdf,
            extra: None,
        })
    }

    /// Parses a raw IMG floppy image from raw bytes.
    pub fn from_img_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = img::from_bytes(data).map_err(FloppyError::Img)?;
        Ok(Self {
            disk,
            format: FloppyFormat::Img,
            extra: None,
        })
    }

    /// Parses an IBM XDF floppy image from raw bytes.
    pub fn from_ibm_xdf_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let disk = ibm_xdf::from_bytes(data).map_err(FloppyError::IbmXdf)?;
        Ok(Self {
            disk,
            format: FloppyFormat::IbmXdf,
            extra: None,
        })
    }

    /// Parses a raw MSX DSK floppy image with detected geometry.
    pub fn from_msx_dsk_bytes(data: &[u8]) -> Result<Self, FloppyError> {
        let (disk, geometry) = msx_dsk::from_bytes(data).map_err(FloppyError::MsxDsk)?;
        Ok(Self {
            disk,
            format: FloppyFormat::MsxDsk(geometry),
            extra: None,
        })
    }

    /// Parses a raw MSX DSK floppy image with explicit geometry.
    pub fn from_msx_dsk_bytes_with_geometry(
        data: &[u8],
        geometry: MsxDskGeometry,
    ) -> Result<Self, FloppyError> {
        let disk =
            msx_dsk::from_bytes_with_geometry(data, geometry).map_err(FloppyError::MsxDsk)?;
        Ok(Self {
            disk,
            format: FloppyFormat::MsxDsk(geometry),
            extra: None,
        })
    }

    /// Returns a human-readable format name.
    pub fn format_name(&self) -> &'static str {
        match self.format {
            FloppyFormat::D88 => "D88",
            FloppyFormat::D77 => "D77",
            FloppyFormat::Hdm => "HDM",
            FloppyFormat::NfdR0 => "NFD R0",
            FloppyFormat::NfdR1 => "NFD R1",
            FloppyFormat::TwoD => "2D",
            FloppyFormat::OneD => "1D",
            FloppyFormat::Dim => "DIM",
            FloppyFormat::Xdf => "XDF",
            FloppyFormat::Img => "IMG",
            FloppyFormat::IbmXdf => "IBM XDF",
            FloppyFormat::MsxDsk(_) => "MSX DSK",
            FloppyFormat::Fdi => "FDI",
        }
    }

    /// Serializes the image back to its source on-disk format.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self.format {
            FloppyFormat::D88 | FloppyFormat::D77 => self.disk.to_bytes(),
            FloppyFormat::Hdm => hdm::to_bytes(&self.disk),
            FloppyFormat::NfdR0 => nfd::to_bytes_r0(&self.disk, self.nfd_extra()),
            FloppyFormat::NfdR1 => nfd::to_bytes_r1(&self.disk, self.nfd_extra()),
            FloppyFormat::TwoD => two_d::to_bytes(&self.disk),
            FloppyFormat::OneD => one_d::to_bytes(&self.disk),
            FloppyFormat::Dim => dim::to_bytes(&self.disk, self.dim_header()),
            FloppyFormat::Xdf => xdf::to_bytes(&self.disk),
            FloppyFormat::Img => img::to_bytes(&self.disk),
            FloppyFormat::IbmXdf => ibm_xdf::to_bytes(&self.disk),
            FloppyFormat::MsxDsk(geometry) => msx_dsk::to_bytes(&self.disk, geometry),
            FloppyFormat::Fdi => fdi::to_bytes(&self.disk, self.fdi_header()),
        }
    }

    fn lossless_reemit_error(&self) -> Option<&'static str> {
        match self.format {
            FloppyFormat::D88 | FloppyFormat::D77 => {
                if self.disk.is_representable() {
                    None
                } else {
                    Some("D88 cannot represent the current track layout")
                }
            }
            FloppyFormat::Hdm => {
                if hdm::is_representable(&self.disk) {
                    None
                } else {
                    Some("HDM cannot represent the current track layout")
                }
            }
            FloppyFormat::NfdR0 => nfd::r0_reemit_error(&self.disk),
            FloppyFormat::NfdR1 => nfd::r1_reemit_error(&self.disk, self.nfd_extra()),
            FloppyFormat::TwoD => {
                if two_d::is_representable(&self.disk) {
                    None
                } else {
                    Some("2D cannot represent the current track layout")
                }
            }
            FloppyFormat::OneD => {
                if one_d::is_representable(&self.disk) {
                    None
                } else {
                    Some("1D cannot represent the current track layout")
                }
            }
            FloppyFormat::Dim => {
                if dim::is_representable(&self.disk, self.dim_header()) {
                    None
                } else {
                    Some("DIM cannot represent the current track layout")
                }
            }
            FloppyFormat::Xdf => {
                if xdf::is_representable(&self.disk) {
                    None
                } else {
                    Some("XDF cannot represent the current track layout")
                }
            }
            FloppyFormat::Img => {
                if img::is_representable(&self.disk) {
                    None
                } else {
                    Some("IMG cannot represent the current track layout")
                }
            }
            FloppyFormat::IbmXdf => {
                if ibm_xdf::is_representable(&self.disk) {
                    None
                } else {
                    Some("IBM XDF cannot represent the current track layout")
                }
            }
            FloppyFormat::MsxDsk(geometry) => {
                if msx_dsk::is_representable(&self.disk, geometry) {
                    None
                } else {
                    Some("MSX DSK cannot represent the current track layout")
                }
            }
            FloppyFormat::Fdi => {
                if fdi::is_representable(&self.disk, self.fdi_header()) {
                    None
                } else {
                    Some("FDI cannot represent the current track layout")
                }
            }
        }
    }

    /// Returns the preserved DIM header, or a blank 2HD header when absent.
    fn dim_header(&self) -> &[u8; dim::DIM_HEADER_SIZE] {
        const DEFAULT_DIM_HEADER: [u8; dim::DIM_HEADER_SIZE] = dim::blank_header();
        match &self.extra {
            Some(FormatExtra::Dim(header)) => header,
            _ => &DEFAULT_DIM_HEADER,
        }
    }

    /// Returns the preserved FDI header, or the standard 2HD header when absent.
    fn fdi_header(&self) -> &[u8] {
        const DEFAULT_FDI_HEADER: [u8; fdi::FDI_STANDARD_HEADER_SIZE] = fdi::standard_2hd_header();
        if let Some(FormatExtra::Fdi(header)) = &self.extra {
            header
        } else {
            &DEFAULT_FDI_HEADER
        }
    }

    /// Returns the preserved NFD metadata, when this is an NFD image.
    fn nfd_extra(&self) -> Option<&NfdExtra> {
        match &self.extra {
            Some(FormatExtra::Nfd(extra)) => Some(extra),
            _ => None,
        }
    }

    /// Returns the preserved NFD R1 metadata of a track.
    fn nfd_r1_track(&self, track_index: usize) -> Option<&NfdR1TrackExtra> {
        match self.nfd_extra() {
            Some(NfdExtra {
                revision: nfd::NfdRevisionExtra::R1(r1),
                ..
            }) => r1.tracks.get(track_index)?.as_ref(),
            _ => None,
        }
    }

    /// Returns the recorded retry copies of the data of the sector at `slot`
    /// of a track. Only an NFD R1 image records them, for a weak sector.
    fn retry_copies(&self, track_index: usize, slot: usize) -> &[Vec<u8>] {
        self.nfd_r1_track(track_index)
            .and_then(|track| track.sectors.get(slot))
            .map_or(&[], |sector| sector.retry_data.as_slice())
    }

    /// Finds the recorded special read of a track with the given FDC command
    /// index and C/H/R/N and returns its slot. Only an NFD R1 image records
    /// special reads. The slots of the special reads follow the slots of the
    /// sectors. A special read of a listed C/H/R is not found.
    #[allow(clippy::too_many_arguments)]
    pub fn find_special_read_slot(
        &self,
        track_index: usize,
        command: u8,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
    ) -> Option<usize> {
        let index = self
            .nfd_r1_track(track_index)?
            .diag
            .iter()
            .position(|diag| {
                diag.command() == command
                    && diag.unlisted_sector.as_ref().is_some_and(|sector| {
                        (
                            sector.cylinder,
                            sector.head,
                            sector.record,
                            sector.size_code,
                        ) == (cylinder, head, record, size_code)
                    })
            })?;
        Some(self.disk.sector_count(track_index) + index)
    }

    /// Returns the sector at `slot` of a track, or the sector of the special
    /// read at `slot`.
    pub fn sector_or_special_read(&self, track_index: usize, slot: usize) -> Option<&D88Sector> {
        match slot.checked_sub(self.disk.sector_count(track_index)) {
            Some(index) => self
                .nfd_r1_track(track_index)?
                .diag
                .get(index)?
                .unlisted_sector
                .as_ref(),
            None => self.disk.sector_at_index(track_index, slot),
        }
    }

    /// Returns the data a read of the sector at `slot` of a track returns. A
    /// weak sector, recorded with retry copies of its data, returns its data
    /// and the copies in turn. `drive` counts its reads of weak sectors. A
    /// special read returns its recorded data.
    pub fn read_sector_copy(
        &self,
        track_index: usize,
        slot: usize,
        drive: &mut FloppyDrive,
    ) -> Option<&[u8]> {
        let sector = self.sector_or_special_read(track_index, slot)?;
        let retry_copies = self.retry_copies(track_index, slot);
        if retry_copies.is_empty() {
            return Some(&sector.data);
        }
        match drive.read_weak_copy(track_index, slot, 1 + retry_copies.len()) {
            0 => Some(&sector.data),
            copy => Some(&retry_copies[copy - 1]),
        }
    }

    /// Returns a mutable reference to the preserved NFD metadata, when this is
    /// an NFD image.
    fn nfd_extra_mut(&mut self) -> Option<&mut NfdExtra> {
        match &mut self.extra {
            Some(FormatExtra::Nfd(extra)) => Some(extra),
            _ => None,
        }
    }

    /// Prepares a format under a head and returns the index of the track it
    /// replaces. An erased track loses its NFD metadata. See
    /// [`D88Disk::prepare_format_under_head`].
    pub fn prepare_format_under_head(
        &mut self,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
    ) -> usize {
        let erased_track =
            self.disk
                .second_track_index_under_head(drive_cylinder, head, drive_pitch);
        if let (Some(track_index), Some(extra)) = (erased_track, self.nfd_extra_mut()) {
            extra.erase_track(track_index);
        }
        self.disk
            .prepare_format_under_head(drive_cylinder, head, drive_pitch)
    }

    /// Formats a track in place and resets the NFD per-track metadata so the
    /// image can still be re-emitted losslessly. Delegates the disk mutation
    /// to `D88Disk::format_track`.
    pub fn format_track(
        &mut self,
        track_index: usize,
        chrn: &[(u8, u8, u8, u8)],
        data_n: u8,
        fill_byte: u8,
        mfm: bool,
    ) {
        self.disk
            .format_track(track_index, chrn, data_n, fill_byte, mfm);
        let media_type = self.disk.media_type;
        if let Some(extra) = self.nfd_extra_mut() {
            extra.reset_track(track_index, chrn.len(), media_type, mfm);
        }
    }

    /// Applies a guest sector write to the sector with the C/H/R/N near
    /// `track_index`. A copy with a readable ID address mark wins over a copy
    /// without one, as for a read. See [`FloppyImage::write_sector_payload_at`].
    #[allow(clippy::too_many_arguments)]
    pub fn write_sector_payload(
        &mut self,
        track_index: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        size_code: u8,
        payload: &[u8],
        deleted_mark: bool,
    ) -> Option<SectorWriteBack> {
        let (track, slot) = self.disk.find_readable_sector_slot_near_track_index(
            track_index,
            cylinder,
            head,
            record,
            size_code,
        )?;
        self.write_sector_payload_at(track, slot, payload, deleted_mark)
    }

    /// Applies a guest sector write to the sector in a slot of a track: the
    /// data and the data address mark, deleted or normal. It refreshes any
    /// NFD retry copies so every stored read returns the new data, and
    /// returns where the file copies live for synchronous write-through.
    pub fn write_sector_payload_at(
        &mut self,
        track: usize,
        slot: usize,
        payload: &[u8],
        deleted_mark: bool,
    ) -> Option<SectorWriteBack> {
        let sector = self.disk.sector_at_index_mut(track, slot)?;
        let copy_len = payload.len().min(sector.data.len());
        sector.data[..copy_len].copy_from_slice(&payload[..copy_len]);
        let mark_changed = match &mut self.extra {
            Some(FormatExtra::Nfd(extra)) => {
                extra.record_data_field(track, slot, sector, deleted_mark)
            }
            _ => sector.record_data_field(if deleted_mark {
                d88::D88_DELETED_MARK
            } else {
                0x00
            }),
        };
        let source_offset = sector.source_offset;
        let sector_size = sector.data.len();
        let updated = sector.data.clone();

        let mut retry_copies = 0;
        if let Some(NfdExtra {
            revision: nfd::NfdRevisionExtra::R1(r1),
            ..
        }) = self.nfd_extra_mut()
            && let Some(Some(track_extra)) = r1.tracks.get_mut(track)
            && let Some(sector_extra) = track_extra.sectors.get_mut(slot)
        {
            for copy in &mut sector_extra.retry_data {
                *copy = updated.clone();
            }
            retry_copies = sector_extra.retry_data.len();
        }

        let full_sector = if retry_copies > 0 {
            Some(updated)
        } else {
            None
        };
        Some(SectorWriteBack {
            source_offset,
            sector_size,
            retry_copies,
            full_sector,
            mark_changed,
        })
    }
}

/// A data field that a format command writes into one sector of the new track.
#[derive(Debug, Clone, Copy)]
pub struct FormatDataField<'a> {
    /// The slot of the sector in the formatted track.
    pub slot: usize,
    /// The written data. A shorter field keeps the fill byte after it.
    pub data: &'a [u8],
    /// Whether the field carries the deleted data address mark.
    pub deleted_mark: bool,
}

/// File write-back targets produced by an in-memory sector write.
#[derive(Debug, Clone)]
pub struct SectorWriteBack {
    /// Offset of the primary sector data in the source file, when known.
    pub source_offset: Option<u64>,
    /// Full sector data length in bytes.
    pub sector_size: usize,
    /// Number of NFD R1 retry copies following the primary copy in the file.
    pub retry_copies: usize,
    /// The full updated sector bytes, present only when retry copies exist.
    pub full_sector: Option<Vec<u8>>,
    /// Whether the deleted flag or the status of the sector changed. The
    /// file then needs a re-emit of the image.
    pub mark_changed: bool,
}

/// A floppy image bound to its source file. An uncompressed file takes every
/// write at once, a compressed file takes the writes with the next flush.
#[derive(Debug)]
pub struct MountedFloppy {
    image: FloppyImage,
    backend: Option<FloppyBackend>,
    /// The host file that could not be opened for writing and the reason.
    unwritable_path: Option<(PathBuf, String)>,
    /// The error of the last flush. An eject does not log it again.
    last_flush_error: Option<common::FlushError>,
    dirty: bool,
    read_only: bool,
    identity: save_state::ResourceIdentity,
    source_path: Option<save_state::MediaSourcePath>,
}

/// Returns the host description of a floppy image: its name and its format.
pub fn floppy_description(image: &FloppyImage) -> String {
    format!("{} ({})", image.name, image.format_name())
}

/// Checks a move of the floppy in drive `from` to drive `to` of a machine
/// with `drive_count` drives. `source` is the image mounted in `from` and
/// `target_occupied` tells whether `to` holds a disk. Returns the description
/// of the source image.
pub fn check_floppy_move(
    from: usize,
    to: usize,
    drive_count: usize,
    source: Option<&FloppyImage>,
    target_occupied: bool,
) -> Result<String, String> {
    if from == to {
        return Err(format!("floppy drive {from} cannot move to itself"));
    }
    if from >= drive_count || to >= drive_count {
        return Err(format!(
            "floppy drives {from} and {to} must be below the {drive_count} drives"
        ));
    }
    let source = source.ok_or_else(|| format!("floppy drive {from} is empty"))?;
    if target_occupied {
        return Err(format!("floppy drive {to} holds a disk"));
    }
    Ok(floppy_description(source))
}

/// Builds a mount from a media backing.
pub fn mounted_from_backing(image: FloppyImage, backing: common::MediaBacking) -> MountedFloppy {
    match backing {
        common::MediaBacking::Ram => MountedFloppy::new(image, None),
        common::MediaBacking::WriteThrough(path) => MountedFloppy::new(image, Some(path)),
        common::MediaBacking::ReadOnly => MountedFloppy::new_read_only(image),
    }
}

impl MountedFloppy {
    /// Constructs a read-only mount whose guest writes are dropped.
    ///
    /// The image stays pristine in memory and nothing is written back.
    pub fn new_read_only(image: FloppyImage) -> Self {
        let mut mount = Self::new(image, None);
        mount.read_only = true;
        mount
    }

    /// Returns the current in-memory image bytes.
    pub fn image_bytes(&self) -> Vec<u8> {
        self.image.to_bytes()
    }

    /// Returns whether guest writes to this mount are dropped.
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Constructs a new mount. If `path` is `None` or the file cannot be
    /// opened for write, writes only land in memory. A file without write
    /// permission gives a write-protected disk.
    pub fn new(mut image: FloppyImage, path: Option<PathBuf>) -> Self {
        let structure = [floppy_format_tag(image.format)];
        let source_path = path.as_deref().map(save_state::MediaSourcePath::from_path);
        let identity = match source_path.as_ref() {
            Some(source_path) => crate::media_identity::path_identity(
                "neetan-floppy-source-v1",
                source_path,
                0,
                &structure,
            ),
            None => {
                crate::media_identity::anonymous_identity("neetan-floppy-source-v1", 0, &structure)
            }
        };
        let mut unwritable_path = None;
        let backend = path.and_then(|p| match FloppyBackend::open(p.clone()) {
            Ok(b) => Some(b),
            Err(err) => {
                if is_permission_error(&err) {
                    info!(
                        "Floppy image {} is read-only. The disk is write-protected",
                        p.display()
                    );
                    image.write_protected = true;
                } else {
                    error!(
                        "Failed to open floppy {} for write-through: {err}",
                        p.display()
                    );
                }
                unwritable_path = Some((p, err.to_string()));
                None
            }
        });
        Self {
            image,
            backend,
            unwritable_path,
            last_flush_error: None,
            dirty: false,
            read_only: false,
            identity,
            source_path,
        }
    }

    /// Returns a read-only reference to the parsed image.
    pub fn image(&self) -> &FloppyImage {
        &self.image
    }

    /// Returns the stable identity recorded when the image was mounted.
    pub const fn identity(&self) -> save_state::ResourceIdentity {
        self.identity
    }

    /// Returns the normalized configured source path, when file-backed.
    pub const fn source_path(&self) -> Option<&save_state::MediaSourcePath> {
        self.source_path.as_ref()
    }

    /// Returns whether the in-memory image has unwritten changes.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Writes sector data and its data address mark, deleted or normal, to
    /// the sector identified by C/H/R/N near `track_index`. A read-only disk
    /// keeps its data. Returns `false` if the sector does not exist on a
    /// writable disk.
    #[allow(clippy::too_many_arguments)]
    pub fn write_sector_data(
        &mut self,
        track_index: usize,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        if self.read_only {
            return true;
        }
        let Some(writeback) =
            self.image
                .write_sector_payload(track_index, c, h, r, n, data, deleted_mark)
        else {
            return false;
        };
        self.write_through(&writeback, data);
        true
    }

    /// Writes sector data and its data address mark, deleted or normal, to
    /// the sector in a slot of a track. A read-only disk keeps its data.
    /// Returns `false` if the slot holds no sector on a writable disk.
    pub fn write_sector_at(
        &mut self,
        track_index: usize,
        slot: usize,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        if self.read_only {
            return true;
        }
        let Some(writeback) =
            self.image
                .write_sector_payload_at(track_index, slot, data, deleted_mark)
        else {
            return false;
        };
        self.write_through(&writeback, data);
        true
    }

    /// Writes the data of an in-memory sector write to the file. A changed
    /// data address mark or status marks the image dirty for a re-emit.
    fn write_through(&mut self, writeback: &SectorWriteBack, data: &[u8]) {
        let copy_len = data.len().min(writeback.sector_size);
        if writeback.mark_changed {
            self.dirty = true;
        }
        if let (Some(backend), Some(offset)) = (self.backend.as_mut(), writeback.source_offset) {
            if let Err(err) = backend.write_at(offset, &data[..copy_len]) {
                self.dirty = true;
                error!("Floppy write-through failed at offset {offset}: {err}");
            } else if let Some(full_sector) = writeback.full_sector.as_ref() {
                // Refresh the NFD retry copies in the file with the full
                // updated sector so every stored read returns the new data.
                for copy in 1..=writeback.retry_copies {
                    let retry_offset = offset + (copy * writeback.sector_size) as u64;
                    if let Err(err) = backend.write_at(retry_offset, full_sector) {
                        self.dirty = true;
                        error!(
                            "Floppy retry-copy write-through failed at offset {retry_offset}: {err}"
                        );
                    }
                }
            }
        } else {
            self.dirty = true;
        }
    }

    /// Formats a track, stores the written data fields in their slots and
    /// re-emits the image atomically. The image is reparsed from the new
    /// bytes so per-sector source offsets stay valid for subsequent
    /// write-through.
    pub fn format_track(
        &mut self,
        track_index: usize,
        chrn: &[(u8, u8, u8, u8)],
        data_n: u8,
        fill_byte: u8,
        mfm: bool,
        data_fields: &[FormatDataField<'_>],
    ) {
        if self.read_only {
            return;
        }
        self.image
            .format_track(track_index, chrn, data_n, fill_byte, mfm);
        for field in data_fields {
            self.image.write_sector_payload_at(
                track_index,
                field.slot,
                field.data,
                field.deleted_mark,
            );
        }
        self.dirty = true;

        let Some(backend) = self.backend.as_mut() else {
            return;
        };
        if let Some(reason) = self.image.lossless_reemit_error() {
            error!(
                "Floppy FORMAT TRACK cannot be written back to {} without loss: {reason}",
                self.image.format_name()
            );
            return;
        }
        let bytes = self.image.to_bytes();
        if let Err(err) = backend.replace(&bytes) {
            error!("Floppy FORMAT TRACK re-emit failed: {err}");
            return;
        }
        match load_floppy_image(backend.image_path(), &bytes) {
            Ok(reparsed) => self.adopt_written_image(reparsed),
            Err(err) => error!("Floppy reparse after FORMAT TRACK failed: {err}"),
        }
    }

    /// Takes over the image that was parsed from the written file. Each track
    /// keeps the place of its index, which the file does not record.
    fn adopt_written_image(&mut self, mut reparsed: FloppyImage) {
        reparsed.copy_index_slots(&self.image);
        self.image = reparsed;
        self.dirty = false;
    }

    /// Formats the track under a head of a drive with the track pitch
    /// `drive_pitch`. See [`D88Disk::prepare_format_under_head`] for the track and
    /// [`MountedFloppy::format_track`] for the write-back.
    #[allow(clippy::too_many_arguments)]
    pub fn format_track_under_head(
        &mut self,
        drive_cylinder: u8,
        head: u8,
        drive_pitch: TrackPitch,
        chrn: &[(u8, u8, u8, u8)],
        data_n: u8,
        fill_byte: u8,
        mfm: bool,
    ) {
        if self.read_only {
            return;
        }
        let track_index = self
            .image
            .prepare_format_under_head(drive_cylinder, head, drive_pitch);
        self.format_track(track_index, chrn, data_n, fill_byte, mfm, &[]);
    }

    /// Re-emits the entire image if dirty and reparses it so per-sector
    /// source offsets match the rewritten file. The dirty flag remains set
    /// only when a write-through or re-emit step reported an error.
    ///
    /// Returns an error when the changes of a file-backed image could not
    /// be written. Changes of an image without a host file stay in memory
    /// and count as written.
    pub fn flush_if_dirty(&mut self) -> Result<(), common::FlushError> {
        if !self.dirty {
            return Ok(());
        }
        let Some(backend) = self.backend.as_mut() else {
            return match self.unwritable_path.as_ref() {
                Some((path, reason)) => Err(common::FlushError::new(format!(
                    "floppy image {} could not be opened for writing: {reason}. Its changes are lost",
                    path.display()
                ))),
                None => Ok(()),
            };
        };
        if let Some(reason) = self.image.lossless_reemit_error() {
            return Err(common::FlushError::new(format!(
                "floppy image {} cannot be written back as {} without loss: {reason}",
                backend.path().display(),
                self.image.format_name()
            )));
        }
        let bytes = self.image.to_bytes();
        if let Err(err) = backend.replace(&bytes) {
            return Err(write_error(backend, &err));
        }
        match load_floppy_image(backend.image_path(), &bytes) {
            Ok(reparsed) => {
                self.adopt_written_image(reparsed);
                Ok(())
            }
            Err(err) => Err(common::FlushError::new(format!(
                "floppy image {} could not be read back after the write: {err}",
                backend.path().display()
            ))),
        }
    }

    /// Flushes dirty fallback data and any buffered successful writes.
    /// Returns the error of a write that failed.
    pub fn flush(&mut self) -> Result<(), common::FlushError> {
        let dirty_result = self.flush_if_dirty();
        let buffered_result = match self.backend.as_mut() {
            Some(backend) => backend.flush().map_err(|err| {
                self.dirty |= !backend.keeps_content();
                write_error(backend, &err)
            }),
            None => Ok(()),
        };
        let result = common::FlushError::combine([dirty_result, buffered_result]);
        self.last_flush_error = result.clone().err();
        result
    }

    /// Flushes any pending writes and drops the backend handle. Returns the
    /// error of a failed write. Its changes are lost.
    pub fn close(mut self) -> Result<(), common::FlushError> {
        self.flush().map_err(|mut error| {
            error.messages.append(&mut error.pending);
            error
        })
    }

    /// Closes the mount. Logs a failed write unless the last flush already
    /// reported the same error.
    pub fn eject(mut self) {
        let reported = self.last_flush_error.take();
        if let Err(err) = self.flush()
            && reported.as_ref() != Some(&err)
        {
            error!("Floppy eject flush failed: {err}");
        }
    }
}

/// Returns the flush error of a write to the file of `backend` that failed with `error`.
fn write_error(backend: &FloppyBackend, error: &std::io::Error) -> common::FlushError {
    let message = format!(
        "floppy image {} could not be written: {error}",
        backend.path().display()
    );
    if backend.can_retry(error) {
        common::FlushError::pending(message)
    } else {
        common::FlushError::new(message)
    }
}

/// Returns the stable media-manifest tag for a floppy format.
const fn floppy_format_tag(format: FloppyFormat) -> u8 {
    match format {
        FloppyFormat::D88 => 0,
        FloppyFormat::D77 => 1,
        FloppyFormat::Hdm => 2,
        FloppyFormat::NfdR0 => 3,
        FloppyFormat::NfdR1 => 4,
        FloppyFormat::TwoD => 5,
        FloppyFormat::Dim => 6,
        FloppyFormat::Xdf => 7,
        FloppyFormat::Img => 8,
        FloppyFormat::IbmXdf => 9,
        FloppyFormat::MsxDsk(MsxDskGeometry::Tracks80Sides1) => 10,
        FloppyFormat::MsxDsk(MsxDskGeometry::Tracks40Sides2) => 11,
        FloppyFormat::MsxDsk(MsxDskGeometry::Tracks80Sides2) => 12,
        FloppyFormat::Fdi => 13,
        FloppyFormat::OneD => 14,
    }
}

/// The file extensions of the floppy disk images in lowercase without the dot.
/// `load_floppy_image` maps each of them to its format.
pub const FLOPPY_EXTENSIONS: &[&str] = &[
    "d88", "d98", "88d", "98d", "d77", "hdm", "nfd", "fdi", "2d", "dim", "xdf", "2hd", "img",
    "ima", "dsk",
];

/// Loads a floppy image, auto-detecting the format by file extension.
pub fn load_floppy_image(path: &Path, data: &[u8]) -> Result<FloppyImage, FloppyError> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    match extension.as_deref() {
        Some("hdm") => FloppyImage::from_hdm_bytes(data),
        Some("nfd") => FloppyImage::from_nfd_bytes(data),
        Some("fdi") => FloppyImage::from_fdi_bytes(data),
        Some("2d") => FloppyImage::from_2d_bytes(data),
        Some("d77") => FloppyImage::from_d77_bytes(data),
        Some("dim") => FloppyImage::from_dim_bytes(data),
        Some("xdf") if data.len() == ibm_xdf::IBM_XDF_FILE_SIZE => {
            FloppyImage::from_ibm_xdf_bytes(data)
        }
        Some("xdf") | Some("2hd") => FloppyImage::from_xdf_bytes(data),
        Some("img") | Some("ima") if data.len() == ibm_xdf::IBM_XDF_FILE_SIZE => {
            FloppyImage::from_ibm_xdf_bytes(data)
        }
        Some("img") | Some("ima") => FloppyImage::from_img_bytes(data),
        Some("dsk") if data.len() == one_d::ONE_D_FILE_SIZE => FloppyImage::from_1d_bytes(data),
        Some("dsk") => FloppyImage::from_msx_dsk_bytes(data),
        Some("d88") | Some("d98") | Some("88d") | Some("98d") => FloppyImage::from_d88_bytes(data),
        _ => FloppyImage::from_d88_bytes(data),
    }
}

/// The type of a blank floppy disk image.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum FddType {
    /// 2HD 1.2 MB: 77 cylinders, 2 heads, 8 sectors of 1024 bytes.
    Hd2,
    /// 2HC 1.2 MB: 80 cylinders, 2 heads, 15 sectors of 512 bytes.
    Hc2,
    /// 2HD 1 MB: 77 cylinders, 2 heads, 26 sectors of 256 bytes.
    Hd2Fmt256,
    /// 2HD 1.44 MB: 80 cylinders, 2 heads, 18 sectors of 512 bytes.
    Hd2Fmt144,
    /// 2DD 640 KB: 80 cylinders, 2 heads, 16 sectors of 256 bytes.
    Dd2,
    /// 2DD 640 KB: 80 cylinders, 2 heads, 8 sectors of 512 bytes.
    Dd2Fmt512,
    /// 2DD 720 KB: 80 cylinders, 2 heads, 9 sectors of 512 bytes.
    Dd2Fmt720,
    /// 2D 320 KB: 40 cylinders, 2 heads, 16 sectors of 256 bytes.
    D2,
    /// 2D 360 KB: 40 cylinders, 2 heads, 9 sectors of 512 bytes.
    D2Fmt360,
    /// 1DD 320 KB: 80 cylinders, 1 head, 16 sectors of 256 bytes.
    Dd1,
    /// 1D 160 KB: 40 cylinders, 1 head, 16 sectors of 256 bytes.
    D1,
}

impl std::str::FromStr for FddType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "2hd" => Ok(Self::Hd2),
            "2hc" => Ok(Self::Hc2),
            "2hd256" => Ok(Self::Hd2Fmt256),
            "2hd144" => Ok(Self::Hd2Fmt144),
            "2dd" => Ok(Self::Dd2),
            "2dd512" => Ok(Self::Dd2Fmt512),
            "2dd720" => Ok(Self::Dd2Fmt720),
            "2d" => Ok(Self::D2),
            "2d360" => Ok(Self::D2Fmt360),
            "1dd" => Ok(Self::Dd1),
            "1d" => Ok(Self::D1),
            _ => Err(format!(
                "unknown floppy type '{s}', expected 2hd, 2hc, 2hd256, 2hd144, 2dd, 2dd512, \
                 2dd720, 2d, 2d360, 1dd or 1d"
            )),
        }
    }
}

impl FddType {
    /// Every floppy type.
    pub const ALL: [Self; 11] = [
        Self::Hd2,
        Self::Hc2,
        Self::Hd2Fmt256,
        Self::Hd2Fmt144,
        Self::Dd2,
        Self::Dd2Fmt512,
        Self::Dd2Fmt720,
        Self::D2,
        Self::D2Fmt360,
        Self::Dd1,
        Self::D1,
    ];

    /// Returns the token of the type, the text that `from_str` parses.
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::Hd2 => "2hd",
            Self::Hc2 => "2hc",
            Self::Hd2Fmt256 => "2hd256",
            Self::Hd2Fmt144 => "2hd144",
            Self::Dd2 => "2dd",
            Self::Dd2Fmt512 => "2dd512",
            Self::Dd2Fmt720 => "2dd720",
            Self::D2 => "2d",
            Self::D2Fmt360 => "2d360",
            Self::Dd1 => "1dd",
            Self::D1 => "1d",
        }
    }
}

/// Error type for floppy image parsing.
#[derive(Debug, Clone)]
pub enum FloppyError {
    /// D88 format parsing error.
    D88(D88Error),
    /// HDM format parsing error.
    Hdm(hdm::HdmError),
    /// NFD format parsing error.
    Nfd(nfd::NfdError),
    /// 2D format parsing error.
    TwoD(two_d::TwoDError),
    /// 1D format parsing error.
    OneD(one_d::OneDError),
    /// DIM format parsing error.
    Dim(dim::DimError),
    /// XDF format parsing error.
    Xdf(xdf::XdfError),
    /// IMG format parsing error.
    Img(img::ImgError),
    /// IBM XDF format parsing error.
    IbmXdf(ibm_xdf::IbmXdfError),
    /// Raw MSX DSK parsing error.
    MsxDsk(MsxDskError),
    /// FDI format parsing error.
    Fdi(fdi::FdiError),
    /// File extension not recognized as a supported floppy format.
    UnrecognizedFormat,
}

impl fmt::Display for FloppyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FloppyError::D88(err) => write!(f, "{err}"),
            FloppyError::Hdm(err) => write!(f, "{err}"),
            FloppyError::Nfd(err) => write!(f, "{err}"),
            FloppyError::TwoD(err) => write!(f, "{err}"),
            FloppyError::OneD(err) => write!(f, "{err}"),
            FloppyError::Dim(err) => write!(f, "{err}"),
            FloppyError::Xdf(err) => write!(f, "{err}"),
            FloppyError::Img(err) => write!(f, "{err}"),
            FloppyError::IbmXdf(err) => write!(f, "{err}"),
            FloppyError::MsxDsk(err) => write!(f, "{err}"),
            FloppyError::Fdi(err) => write!(f, "{err}"),
            FloppyError::UnrecognizedFormat => write!(f, "unrecognized floppy image format"),
        }
    }
}

impl Error for FloppyError {}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFile;

    use super::{
        compression::Compression,
        file::read_floppy_file,
        test_support::{
            D88_FIRST_TRACK_OFFSET, NFD_R1_SECTOR_BYTES, SINGLE_SIDED_TRACK_BYTES,
            build_mode_tracks, build_nfd_r1, build_nfd_r1_special_reads, build_single_sided_d88,
        },
        *,
    };
    use crate::floppy_drive::FD1155D;

    /// Verifies that every floppy type token parses, ignoring the case, and that the error of an
    /// unknown token names every token.
    #[test]
    fn fdd_type_parses_every_token() {
        let tokens = [
            ("2hd", FddType::Hd2),
            ("2hc", FddType::Hc2),
            ("2hd256", FddType::Hd2Fmt256),
            ("2hd144", FddType::Hd2Fmt144),
            ("2dd", FddType::Dd2),
            ("2dd512", FddType::Dd2Fmt512),
            ("2dd720", FddType::Dd2Fmt720),
            ("2d", FddType::D2),
            ("2d360", FddType::D2Fmt360),
            ("1dd", FddType::Dd1),
            ("1d", FddType::D1),
        ];
        assert_eq!(tokens.map(|(_, fdd_type)| fdd_type), FddType::ALL);
        let error = "2xx".parse::<FddType>().unwrap_err();
        let (_, expected) = error.split_once("expected ").unwrap();
        let named: Vec<&str> = expected
            .split(", ")
            .flat_map(|part| part.split(" or "))
            .collect();
        assert_eq!(named, tokens.map(|(token, _)| token));
        for (token, fdd_type) in tokens {
            assert_eq!(fdd_type.as_token(), token);
            assert_eq!(token.parse::<FddType>(), Ok(fdd_type));
            assert_eq!(token.to_ascii_uppercase().parse::<FddType>(), Ok(fdd_type));
        }
    }

    /// Builds a 2HD FDI image with the standard header and a byte pattern in the sectors.
    fn build_fdi_2hd() -> Vec<u8> {
        let mut image = fdi::standard_2hd_header().to_vec();
        image.extend((0..hdm::HDM_FILE_SIZE).map(|index| (index % 251) as u8));
        image
    }

    fn build_minimal_d88(payload_byte: u8) -> Vec<u8> {
        // One track, one 256-byte sector (N=1), C=0 H=0 R=1.
        const HEADER_SIZE: usize = 0x2B0;
        const SECTOR_HEADER_SIZE: usize = 16;
        let mut image = vec![0u8; HEADER_SIZE];
        image[0x1B] = 0x10; // 2DD
        let track_offset = HEADER_SIZE as u32;
        image[0x20..0x24].copy_from_slice(&track_offset.to_le_bytes());

        let mut sector = vec![0u8; SECTOR_HEADER_SIZE];
        sector[0] = 0; // C
        sector[1] = 0; // H
        sector[2] = 1; // R
        sector[3] = 1; // N (256 bytes)
        sector[4..6].copy_from_slice(&1u16.to_le_bytes()); // sector_count
        sector[0x0E..0x10].copy_from_slice(&256u16.to_le_bytes());
        let mut data = vec![payload_byte; 256];
        sector.append(&mut data);
        image.extend_from_slice(&sector);

        let total = image.len() as u32;
        image[0x1C..0x20].copy_from_slice(&total.to_le_bytes());
        image
    }

    #[test]
    fn d77_extension_loads_as_d77_and_round_trips() {
        // D77 is the FM-7 disk format sharing the D88 container, so a `.d77` file
        // parses through the D88 path but keeps its own format tag.
        let original = build_minimal_d88(0x5A);
        let file = TemporaryFile::new("floppy_test", "image.d77", &original);
        let path = file.path().to_path_buf();

        let image = load_floppy_image(&path, &original).expect("load d77");
        assert_eq!(image.format, FloppyFormat::D77);
        assert_eq!(image.format_name(), "D77");
        assert_eq!(image.to_bytes(), original);
    }

    #[test]
    fn mounted_floppy_d88_sector_write_through() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        let pattern = [0x42u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));

        // Flush the BufWriter before re-reading the file.
        mounted.flush().expect("flush succeeds");
        drop(mounted);
        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        let s = reparsed.find_sector(0, 0, 1, 1).unwrap();
        assert!(s.data.iter().all(|&b| b == 0x42));
    }

    #[test]
    fn mounted_floppy_d88_deleted_mark_reaches_the_file() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));
        let pattern = [0x24u8; 256];
        assert!(mounted.write_sector_at(0, 0, &pattern, true));
        assert!(mounted.is_dirty(), "the changed mark needs a re-emit");
        let sector = mounted.image().sector_at_index(0, 0).unwrap();
        assert_eq!(
            (sector.deleted, sector.status),
            (d88::D88_DELETED_MARK, d88::D88_STATUS_DELETED)
        );

        mounted.flush().expect("flush succeeds");
        drop(mounted);
        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 1).unwrap();
        assert!(sector.has_deleted_mark());
        assert_eq!(sector.status, d88::D88_STATUS_DELETED);
        assert!(sector.data.iter().all(|&byte| byte == 0x24));

        let mut mounted = MountedFloppy::new(reparsed, Some(path.clone()));
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));
        assert!(
            !mounted
                .image()
                .sector_at_index(0, 0)
                .unwrap()
                .has_deleted_mark()
        );
    }

    #[test]
    fn mounted_floppy_d88_format_track_reemits_file() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));
        let identity = mounted.identity();

        // Re-format track 0 with two sectors instead of one.
        mounted.format_track(0, &[(0, 0, 1, 1), (0, 0, 2, 1)], 1, 0xE5, true, &[]);

        // After format_track + re-emit + reparse, source_offsets should be
        // populated again, and a subsequent sector write reaches the file.
        let pattern = [0x55u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 2, 1, &pattern, false));

        mounted.flush().expect("flush succeeds");
        drop(mounted);
        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        assert_eq!(reparsed.sector_count(0), 2);
        let s2 = reparsed.find_sector(0, 0, 2, 1).unwrap();
        assert!(s2.data.iter().all(|&b| b == 0x55));
        let remounted = MountedFloppy::new(reparsed, Some(path.clone()));
        assert_eq!(remounted.identity(), identity);
        assert_eq!(
            remounted.source_path(),
            Some(&save_state::MediaSourcePath::from_path(&path))
        );
        drop(remounted);
    }

    /// Returns the record numbers of a track in the order from the index.
    fn records_from_index(image: &FloppyImage, track_index: usize) -> Vec<u8> {
        image
            .slots_from_index(track_index)
            .map(|slot| image.sector_at_index(track_index, slot).unwrap().record)
            .collect()
    }

    #[test]
    fn a_format_of_a_file_backed_d88_keeps_the_index_of_every_track() {
        let track = |records: [u8; 3]| records.map(|record| (true, record, 1, record));
        let original =
            build_mode_tracks(&[&track([1, 2, 3]), &track([1, 2, 3]), &track([3, 1, 2])])
                .to_bytes();
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let image = load_floppy_image(file.path(), &original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

        let ids = [2, 3, 1].map(|record| (0, 0, record, 1));
        mounted.format_track(0, &ids, 1, 0xE5, true, &[]);
        assert!(!mounted.is_dirty());
        assert_eq!(records_from_index(mounted.image(), 0), [2, 3, 1]);

        let ids = [3, 1, 2].map(|record| (0, 1, record, 1));
        mounted.format_track(1, &ids, 1, 0xE5, true, &[]);
        assert!(mounted.write_sector_at(0, 0, &[0x24; 256], true));
        assert!(mounted.is_dirty());
        mounted.flush().expect("flush succeeds");
        assert!(!mounted.is_dirty());
        assert_eq!(records_from_index(mounted.image(), 0), [2, 3, 1]);
        assert_eq!(records_from_index(mounted.image(), 1), [3, 1, 2]);
        assert_eq!(records_from_index(mounted.image(), 2), [1, 2, 3]);
    }

    #[test]
    fn a_format_that_gives_a_d88_80_cylinders_keeps_the_index_of_every_track() {
        let track = |records: [u8; 3]| records.map(|record| (true, record, 1, record));
        let mut image = build_mode_tracks(&[&track([1, 2, 3]), &[], &track([3, 1, 2])]);
        image.media_type = D88MediaType::Disk2D;
        let original = image.to_bytes();
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let image = load_floppy_image(file.path(), &original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

        for cylinder in [0, 1] {
            let ids = [2, 3, 1].map(|record| (cylinder, 0, record, 1));
            mounted.format_track_under_head(cylinder, 0, TrackPitch::Narrow, &ids, 1, 0xE5, true);
            assert!(!mounted.is_dirty());
        }
        assert_eq!(mounted.image().media_type, D88MediaType::Disk2DD);
        for (cylinder, records) in [(0, [2, 3, 1]), (1, [2, 3, 1]), (2, [1, 2, 3])] {
            let track_index =
                mounted
                    .image()
                    .track_index_under_head(cylinder, 0, TrackPitch::Narrow);
            assert_eq!(records_from_index(mounted.image(), track_index), records);
        }
    }

    #[test]
    fn format_of_an_odd_cylinder_leaves_a_raw_40_cylinder_file_as_it_is() {
        let mut fdi = blank_floppy_image_bytes(FddType::D2, FloppyContainer::Fdi).unwrap();
        fdi[4096..].fill(0x5A);
        let geometry = FddType::D2.geometry();
        let fdi_size_code = geometry.size_code();
        let fdi_sectors = geometry.sectors_per_track;
        for (name, bytes, sectors, size_code) in [
            ("image.2d", vec![0x5A; 327_680], 16, 1),
            ("image.img", vec![0x5A; 368_640], 9, 2),
            ("image.dsk", vec![0x5A; 163_840], 16, 1),
            ("image.fdi", fdi, fdi_sectors, fdi_size_code),
        ] {
            let file = TemporaryFile::new("floppy_test", name, &bytes);
            let image = load_floppy_image(file.path(), &bytes).unwrap();
            let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));
            let ids: Vec<_> = (1..=sectors).map(|r| (1, 0, r, size_code)).collect();
            mounted.format_track_under_head(1, 0, TrackPitch::Narrow, &ids, size_code, 0xE5, true);
            assert!(mounted.is_dirty(), "{name}");
            assert!(mounted.flush().is_err(), "{name}");
            assert_eq!(std::fs::read(file.path()).unwrap(), bytes, "{name}");
            for (drive_cylinder, fill) in [(1, 0xE5), (2, 0x5A)] {
                let track_index =
                    mounted
                        .image()
                        .track_index_under_head(drive_cylinder, 0, TrackPitch::Narrow);
                let sector = mounted.image().sector_at_index(track_index, 0).unwrap();
                assert_eq!((sector.cylinder, sector.data[0]), (1, fill), "{name}");
            }
        }
    }

    #[test]
    fn format_past_the_last_cylinder_of_a_raw_2hd_file_stays_in_memory() {
        let bytes = vec![0x5A; hdm::HDM_FILE_SIZE];
        for name in ["image.hdm", "image.xdf"] {
            for (cylinder, head) in [(77, 0), (79, 1)] {
                let file = TemporaryFile::new("floppy_test", name, &bytes);
                let image = load_floppy_image(file.path(), &bytes).unwrap();
                let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));
                let ids: Vec<_> = (1..=8).map(|r| (cylinder, head, r, 3)).collect();
                mounted.format_track_under_head(
                    cylinder,
                    head,
                    TrackPitch::Narrow,
                    &ids,
                    3,
                    0xE5,
                    true,
                );
                assert!(mounted.is_dirty(), "{name}");
                assert!(mounted.flush().is_err(), "{name}");
                assert_eq!(std::fs::read(file.path()).unwrap(), bytes, "{name}");
                let track_index =
                    mounted
                        .image()
                        .track_index_under_head(cylinder, head, TrackPitch::Narrow);
                assert_eq!(mounted.image().sector_count(track_index), 8, "{name}");
            }
        }
    }

    #[test]
    fn a_format_with_an_extra_track_or_sector_leaves_a_raw_file_as_it_is() {
        let mut dim_header = dim::blank_header();
        dim_header[1..155].fill(0x01);
        let dim = [&dim_header[..], &vec![0x5A; hdm::HDM_FILE_SIZE]].concat();
        let mut fdi = blank_floppy_image_bytes(FddType::Hd2, FloppyContainer::Fdi).unwrap();
        fdi[4096..].fill(0x5A);
        for (name, bytes, extra_track) in [
            ("image.hdm", vec![0x5A; hdm::HDM_FILE_SIZE], 154),
            ("image.xdf", vec![0x5A; hdm::HDM_FILE_SIZE], 154),
            ("image.2d", vec![0x5A; 327_680], 80),
            ("one_side.dsk", vec![0x5A; 163_840], 1),
            ("40_cylinders.dsk", vec![0x5A; 368_640], 160),
            ("80_cylinders.dsk", vec![0x5A; 737_280], 160),
            ("image.img", vec![0x5A; 1_474_560], 160),
            ("ibm.xdf", vec![0x5A; ibm_xdf::IBM_XDF_FILE_SIZE], 160),
            ("image.dim", dim, 154),
            ("image.fdi", fdi, 154),
        ] {
            let image = load_floppy_image(Path::new(name), &bytes).unwrap();
            let ids: Vec<_> = (0..image.sector_count(0))
                .map(|slot| image.sector_at_index(0, slot).unwrap())
                .map(|sector| {
                    (
                        sector.cylinder,
                        sector.head,
                        sector.record,
                        sector.size_code,
                    )
                })
                .collect();
            let size_code = ids[0].3;
            let mut more_ids = ids.clone();
            more_ids.push((0, 0, 0xF0, size_code));
            for (track_index, ids, fits) in [
                (0, &ids, true),
                (0, &more_ids, false),
                (extra_track, &ids, false),
            ] {
                let case = format!("{name}, track {track_index}, {} sectors", ids.len());
                let file = TemporaryFile::new("floppy_test", name, &bytes);
                let image = load_floppy_image(file.path(), &bytes).unwrap();
                let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));
                mounted.format_track(track_index, ids, size_code, 0xE5, true, &[]);
                assert_eq!(mounted.is_dirty(), !fits, "{case}");
                assert_eq!(mounted.flush().is_ok(), fits, "{case}");
                assert_eq!(
                    mounted.image().sector_count(track_index),
                    ids.len(),
                    "{case}"
                );
                let unchanged = std::fs::read(file.path()).unwrap() == bytes;
                assert_eq!(unchanged, !fits, "{case}");
            }
        }
    }

    #[test]
    fn format_of_a_read_only_disk_keeps_its_pitch() {
        let disk = D88Disk::from_tracks(String::new(), false, D88MediaType::Disk2D, Vec::new());
        let mut mounted = MountedFloppy::new_read_only(FloppyImage::from_d88(disk));
        mounted.format_track_under_head(1, 0, TrackPitch::Narrow, &[(1, 0, 1, 1)], 1, 0xE5, true);
        assert_eq!(mounted.image().media_type, D88MediaType::Disk2D);
    }

    #[test]
    fn a_format_of_a_wide_head_drops_the_nfd_metadata_of_the_erased_track() {
        const TRACK_TABLE: usize = 0x120;
        const ERASED_TRACK: usize = 2;
        let read = (0x06, [9, 0, 9, 1], 0x00, vec![0x77; NFD_R1_SECTOR_BYTES]);
        let mut original = build_nfd_r1_special_reads(&[read]);
        original.copy_within(TRACK_TABLE..TRACK_TABLE + 4, TRACK_TABLE + ERASED_TRACK * 4);
        original[TRACK_TABLE..TRACK_TABLE + 4].fill(0);
        let file = TemporaryFile::new("floppy_test", "image.nfd", &original);
        let image = load_floppy_image(file.path(), &original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));
        let special_read = |mounted: &MountedFloppy| {
            mounted
                .image()
                .find_special_read_slot(ERASED_TRACK, 0x06, 9, 0, 9, 1)
        };
        assert_eq!(mounted.image().sector_count(ERASED_TRACK), 1);
        assert!(special_read(&mounted).is_some());

        mounted.format_track_under_head(0, 0, TrackPitch::Wide, &[(0, 0, 1, 1)], 1, 0xE5, true);
        assert!(!mounted.is_dirty());
        assert_eq!(mounted.image().sector_count(0), 1);
        assert_eq!(mounted.image().sector_count(ERASED_TRACK), 0);
        assert!(special_read(&mounted).is_none());
    }

    #[test]
    fn mounted_single_sided_d88_writes_reach_the_track_of_the_cylinder() {
        for (media_byte, cylinders) in [(0x30, 40), (0x40, 80)] {
            for slots_per_cylinder in [1, 2] {
                let original = build_single_sided_d88(media_byte, cylinders, slots_per_cylinder);
                let file = TemporaryFile::new("floppy_test", "image.d88", &original);
                let image = FloppyImage::from_d88_bytes(&original).unwrap();
                let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

                let ids: Vec<(u8, u8, u8, u8)> = (1..=16).map(|record| (7, 0, record, 1)).collect();
                mounted.format_track(14, &ids, 1, 0xE5, true, &[]);
                assert!(!mounted.is_dirty());
                assert!(mounted.write_sector_data(66, 33, 0, 1, 1, &[0xA5; 256], false));
                assert!(!mounted.is_dirty());
                mounted.flush().expect("flush succeeds");

                let mut expected = original;
                let track_start =
                    |cylinder: usize| D88_FIRST_TRACK_OFFSET + cylinder * SINGLE_SIDED_TRACK_BYTES;
                for sector in 0..16 {
                    let data = track_start(7) + sector * (16 + 256) + 16;
                    expected[data..data + 256].fill(0xE5);
                }
                let data = track_start(33) + 16;
                expected[data..data + 256].fill(0xA5);
                assert_eq!(std::fs::read(file.path()).unwrap(), expected);
            }
        }
    }

    #[test]
    fn mounted_single_sided_d88_format_keeps_physical_cylinders_with_other_ids() {
        for (media_byte, stored_cylinders, formats) in [
            (0x40, 0, (0..40).map(|id| (id * 2, id)).collect::<Vec<_>>()),
            (0x40, 70, (0..40).map(|id| (id * 2, id)).collect()),
            (0x30, 1, vec![(1, 0)]),
        ] {
            let original = build_single_sided_d88(media_byte, stored_cylinders, 1);
            let file = TemporaryFile::new("floppy_test", "image.d88", &original);
            let image = FloppyImage::from_d88_bytes(&original).unwrap();
            let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

            let mut expected = vec![None; 164];
            for cylinder in 0..stored_cylinders {
                expected[usize::from(cylinder) * 2] = Some((cylinder, cylinder));
            }
            for (cylinder, id) in formats {
                let track_index = usize::from(cylinder) * 2;
                let fill = 0x80 | id;
                let ids: Vec<(u8, u8, u8, u8)> =
                    (1..=16).map(|record| (id, 0, record, 1)).collect();
                mounted.format_track(track_index, &ids, 1, fill, true, &[]);
                assert!(!mounted.is_dirty());
                expected[track_index] = Some((id, fill));

                let bytes = std::fs::read(file.path()).unwrap();
                let loaded = FloppyImage::from_d88_bytes(&bytes).unwrap();
                for image in [mounted.image(), &loaded] {
                    for (track_index, expected) in expected.iter().enumerate() {
                        let track = image
                            .sector_at_index(track_index, 15)
                            .map(|sector| (sector.cylinder, sector.data.clone()));
                        assert_eq!(
                            track,
                            expected.map(|(id, fill)| (id, vec![fill; 256])),
                            "media {media_byte:#04X} cylinder {cylinder} track {track_index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mounted_single_sided_d88_format_of_side_1_keeps_all_tracks_in_the_file() {
        let original = build_single_sided_d88(0x40, 80, 1);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

        mounted.format_track(1, &[(0, 1, 1, 1)], 1, 0xE5, true, &[]);
        assert!(!mounted.is_dirty());
        assert!(mounted.write_sector_data(158, 79, 0, 16, 1, &[0xA5; 256], false));
        mounted.flush().expect("flush succeeds");

        let reparsed = FloppyImage::from_d88_bytes(&std::fs::read(file.path()).unwrap()).unwrap();
        assert_eq!(reparsed.media_type, D88MediaType::Disk2DD);
        assert_eq!(reparsed.sector_at_index(1, 0).unwrap().data, [0xE5; 256]);
        for cylinder in 0..79 {
            let sector = reparsed.find_sector(cylinder, 0, 16, 1).unwrap();
            assert_eq!(sector.data, [cylinder; 256]);
        }
        let sector = reparsed.find_sector(79, 0, 16, 1).unwrap();
        assert_eq!(sector.data, [0xA5; 256]);
    }

    #[test]
    fn mounted_d88_format_past_the_track_table_keeps_the_file() {
        let original = build_single_sided_d88(0x40, 80, 1);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

        mounted.format_track(164 * 2, &[(164, 0, 1, 1)], 1, 0xE5, true, &[]);
        assert!(mounted.is_dirty());
        assert!(mounted.flush().is_err());
        assert_eq!(std::fs::read(file.path()).unwrap(), original);
    }

    #[test]
    fn mounted_floppy_hdm_sector_write_through() {
        // Build a 1.26MB HDM image with a known pattern.
        let mut original = vec![0u8; 1_261_568];
        for (i, byte) in original.iter_mut().enumerate() {
            *byte = (i & 0xFF) as u8;
        }
        let file = TemporaryFile::new("floppy_test", "image.hdm", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_hdm_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        // Overwrite C=0 H=0 R=1.
        let pattern = [0xCCu8; 1024];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 3, &pattern, false));

        mounted.flush().expect("flush succeeds");
        drop(mounted);
        let raw = std::fs::read(&path).unwrap();
        // First 1024 bytes should now be 0xCC.
        assert!(raw[..1024].iter().all(|&b| b == 0xCC));
        // Subsequent sectors unchanged.
        assert_eq!(raw[1024], (1024 & 0xFF) as u8);
    }

    #[test]
    fn mounted_floppy_hdm_incompatible_format_stays_dirty_and_leaves_file_unchanged() {
        let mut original = vec![0u8; 1_261_568];
        for (i, byte) in original.iter_mut().enumerate() {
            *byte = (i & 0xFF) as u8;
        }
        let file = TemporaryFile::new("floppy_test", "image.hdm", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_hdm_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        // HDM can only represent 1024-byte sectors. Formatting a track as
        // 256-byte sectors must not silently rewrite the file as zeroed HDM.
        mounted.format_track(0, &[(0, 0, 1, 1)], 1, 0xE5, true, &[]);

        assert!(mounted.is_dirty());
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw, original);

        drop(mounted);
    }

    /// Verifies that a guest sector write reaches the FDI file behind its header.
    #[test]
    fn mounted_floppy_fdi_sector_write_through() {
        let original = build_fdi_2hd();
        let file = TemporaryFile::new("floppy_test", "image.fdi", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_fdi_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        let pattern = [0xCCu8; 1024];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 3, &pattern, false));
        assert!(!mounted.is_dirty());

        mounted.flush().expect("flush succeeds");
        drop(mounted);
        let raw = std::fs::read(&path).unwrap();
        let header_size = fdi::FDI_STANDARD_HEADER_SIZE;
        assert_eq!(raw.len(), original.len());
        assert_eq!(raw[..header_size], original[..header_size]);
        assert!(
            raw[header_size..header_size + 1024]
                .iter()
                .all(|&byte| byte == 0xCC)
        );
        assert_eq!(raw[header_size + 1024..], original[header_size + 1024..]);
    }

    /// Verifies that a FORMAT TRACK with the FDI layout re-emits the file with its header.
    #[test]
    fn mounted_floppy_fdi_format_track_reemits_file_with_its_header() {
        let mut original = build_fdi_2hd();
        original[fdi::FDI_GEOMETRY_FIELDS_SIZE..fdi::FDI_GEOMETRY_FIELDS_SIZE + 6]
            .copy_from_slice(b"Anex86");
        let file = TemporaryFile::new("floppy_test", "image.fdi", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_fdi_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));
        let chrn: Vec<(u8, u8, u8, u8)> = (1..=8).map(|record| (0, 1, record, 3)).collect();
        mounted.format_track(1, &chrn, 3, 0xE5, true, &[]);
        assert!(!mounted.is_dirty());

        let pattern = [0x5Au8; 1024];
        assert!(mounted.write_sector_data(1, 0, 1, 2, 3, &pattern, false));
        assert!(!mounted.is_dirty());
        mounted.flush().expect("flush succeeds");
        drop(mounted);

        let raw = std::fs::read(&path).unwrap();
        let header_size = fdi::FDI_STANDARD_HEADER_SIZE;
        let track_size = 8 * 1024;
        let track_start = header_size + track_size;
        assert_eq!(raw.len(), original.len());
        assert_eq!(raw[..track_start], original[..track_start]);
        assert!(
            raw[track_start..track_start + 1024]
                .iter()
                .all(|&byte| byte == 0xE5)
        );
        assert!(
            raw[track_start + 1024..track_start + 2048]
                .iter()
                .all(|&byte| byte == 0x5A)
        );
        assert!(
            raw[track_start + 2048..track_start + track_size]
                .iter()
                .all(|&byte| byte == 0xE5)
        );
        assert_eq!(
            raw[header_size + 2 * track_size..],
            original[header_size + 2 * track_size..]
        );
    }

    /// Verifies that the data fields of an interleaved FORMAT TRACK reach the
    /// file at the position of their records.
    #[test]
    fn mounted_floppy_fdi_format_track_stores_data_fields_of_an_interleaved_track() {
        let original = build_fdi_2hd();
        let file = TemporaryFile::new("floppy_test", "image.fdi", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_fdi_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));
        let records = [1u8, 5, 2, 6, 3, 7, 4, 8];
        let chrn: Vec<(u8, u8, u8, u8)> = records.iter().map(|&record| (0, 1, record, 3)).collect();
        let payloads: Vec<Vec<u8>> = records.iter().map(|&record| vec![record; 1024]).collect();
        let fields: Vec<FormatDataField<'_>> = payloads
            .iter()
            .enumerate()
            .map(|(slot, payload)| FormatDataField {
                slot,
                data: payload,
                deleted_mark: false,
            })
            .collect();
        mounted.format_track(1, &chrn, 3, 0xE5, true, &fields);
        assert!(!mounted.is_dirty());
        mounted.flush().expect("flush succeeds");
        drop(mounted);

        let raw = std::fs::read(&path).unwrap();
        let track_start = fdi::FDI_STANDARD_HEADER_SIZE + 8 * 1024;
        for record in 1..=8usize {
            let start = track_start + (record - 1) * 1024;
            assert!(
                raw[start..start + 1024]
                    .iter()
                    .all(|&byte| usize::from(byte) == record),
                "record {record}"
            );
        }
    }

    /// Verifies that a FORMAT TRACK that FDI cannot represent leaves the file
    /// unchanged and the mount dirty.
    #[test]
    fn mounted_floppy_fdi_incompatible_format_stays_dirty_and_leaves_file_unchanged() {
        let original = build_fdi_2hd();
        let file = TemporaryFile::new("floppy_test", "image.fdi", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_fdi_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        mounted.format_track(0, &[(0, 0, 1, 1)], 1, 0xE5, true, &[]);

        assert!(mounted.is_dirty());
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw, original);

        drop(mounted);
    }

    /// Verifies that an `.fdi` path loads as FDI.
    #[test]
    fn fdi_extension_loads_as_fdi() {
        let original = build_fdi_2hd();
        let image = load_floppy_image(Path::new("Disk 1 [FD].FDI"), &original).expect("load fdi");
        assert_eq!(image.format, FloppyFormat::Fdi);
        assert_eq!(image.format_name(), "FDI");
        assert_eq!(image.media_type, D88MediaType::Disk2HD);
        assert_eq!(image.to_bytes(), original);
    }

    /// Returns a valid image for `extension` and the format that it loads as.
    fn build_image_for_extension(extension: &str) -> (Vec<u8>, FloppyFormat) {
        match extension {
            "d88" | "d98" | "88d" | "98d" => (build_minimal_d88(0x00), FloppyFormat::D88),
            "d77" => (build_minimal_d88(0x00), FloppyFormat::D77),
            "hdm" => (vec![0; hdm::HDM_FILE_SIZE], FloppyFormat::Hdm),
            "nfd" => (build_mount_r1(0, 0), FloppyFormat::NfdR1),
            "fdi" => (build_fdi_2hd(), FloppyFormat::Fdi),
            "2d" => (vec![0; 40 * 2 * 16 * 256], FloppyFormat::TwoD),
            "dim" => (dim::blank_header().to_vec(), FloppyFormat::Dim),
            "xdf" | "2hd" => (vec![0; hdm::HDM_FILE_SIZE], FloppyFormat::Xdf),
            "img" | "ima" => (vec![0; 80 * 2 * 18 * 512], FloppyFormat::Img),
            "dsk" => (
                vec![0; 80 * 2 * 9 * 512],
                FloppyFormat::MsxDsk(MsxDskGeometry::Tracks80Sides2),
            ),
            other => panic!("no test image for the extension {other}"),
        }
    }

    /// Verifies that the loader parses a valid image of every floppy extension into its format.
    #[test]
    fn every_floppy_extension_loads_its_format() {
        for extension in FLOPPY_EXTENSIONS {
            let (bytes, format) = build_image_for_extension(extension);
            let path = PathBuf::from(format!("image.{extension}"));
            let image = load_floppy_image(&path, &bytes)
                .unwrap_or_else(|error| panic!("{extension}: {error}"));
            assert_eq!(image.format, format, "{extension}");

            let upper_path = PathBuf::from(format!("IMAGE.{}", extension.to_ascii_uppercase()));
            let image = load_floppy_image(&upper_path, &bytes)
                .unwrap_or_else(|error| panic!("{extension}: {error}"));
            assert_eq!(image.format, format, "{extension}");
        }
    }

    /// Verifies that the size of a `.dsk` file selects the 1D or the MSX format.
    #[test]
    fn dsk_size_selects_the_format() {
        for (size, expected) in [
            (163_840, Some(FloppyFormat::OneD)),
            (
                368_640,
                Some(FloppyFormat::MsxDsk(MsxDskGeometry::Tracks80Sides1)),
            ),
            (
                737_280,
                Some(FloppyFormat::MsxDsk(MsxDskGeometry::Tracks80Sides2)),
            ),
            (163_839, None),
            (163_841, None),
            (327_680, None),
        ] {
            let image = load_floppy_image(Path::new("disk.dsk"), &vec![0; size]);
            assert_eq!(image.ok().map(|image| image.format), expected, "{size}");
        }
    }

    /// Verifies that guest writes and a guest format of a 1D disk reach the raw file.
    #[test]
    fn mounted_1d_writes_reach_the_raw_file() {
        let original: Vec<u8> = (0..one_d::ONE_D_FILE_SIZE)
            .map(|index| (index / 256) as u8)
            .collect();
        let file = TemporaryFile::new("floppy_test", "image.dsk", &original);
        let image = load_floppy_image(file.path(), &original).unwrap();
        assert_eq!(image.physical_geometry(), Some(FddType::D1.geometry()));
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

        let ids: Vec<(u8, u8, u8, u8)> = (1..=16).map(|record| (7, 0, record, 1)).collect();
        mounted.format_track(14, &ids, 1, 0xE5, true, &[]);
        assert!(mounted.write_sector_data(66, 33, 0, 2, 1, &[0xA5; 256], false));
        mounted.flush().expect("flush succeeds");

        let mut expected = original;
        expected[7 * 4096..8 * 4096].fill(0xE5);
        expected[33 * 4096 + 256..33 * 4096 + 512].fill(0xA5);
        assert_eq!(std::fs::read(file.path()).unwrap(), expected);
        assert_eq!(mounted.image().to_bytes(), expected);

        mounted.format_track(15, &[(7, 1, 1, 1)], 1, 0xE5, true, &[]);
        assert!(mounted.is_dirty());
        assert_eq!(std::fs::read(file.path()).unwrap(), expected);
    }

    /// Builds the NFD R1 image of [`build_nfd_r1`] with `retry` retry copies
    /// of the sector, every copy filled with A5h.
    fn build_mount_r1(retry: u8, additional_info_offset: u32) -> Vec<u8> {
        let copies = vec![vec![0xA5; NFD_R1_SECTOR_BYTES]; 1 + usize::from(retry)];
        build_nfd_r1(&copies, additional_info_offset)
    }

    #[test]
    fn sector_write_targets_the_copy_with_a_readable_id_address_mark() {
        let sector = |status: u8| d88::D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 1,
            sector_count: 2,
            mfm_flag: 0x00,
            deleted: 0x00,
            status,
            reserved: [0; 5],
            data: vec![0xEE; 256],
            source_offset: None,
        };
        let mut image = FloppyImage::from_d88(d88::D88Disk::from_tracks(
            String::new(),
            false,
            d88::D88MediaType::Disk2HD,
            vec![Some(vec![
                sector(d88::D88_STATUS_NO_ID_ADDRESS_MARK),
                sector(d88::D88_STATUS_NORMAL),
            ])],
        ));

        assert!(
            image
                .write_sector_payload(0, 0, 0, 1, 1, &[0x77; 256], false)
                .is_some()
        );

        assert_eq!(image.sector_at_index(0, 0).unwrap().data[0], 0xEE);
        assert_eq!(image.sector_at_index(0, 1).unwrap().data[0], 0x77);
    }

    #[test]
    fn weak_nfd_sector_returns_its_recorded_copies_in_turn() {
        let copies: Vec<Vec<u8>> = (0..3u8)
            .map(|copy| vec![0xA0 + copy; NFD_R1_SECTOR_BYTES])
            .collect();
        let image = FloppyImage::from_nfd_bytes(&build_nfd_r1(&copies, 0)).unwrap();
        let mut drive = FloppyDrive::spinning(FD1155D);

        let first_bytes: Vec<u8> = (0..4)
            .map(|_| image.read_sector_copy(0, 0, &mut drive).unwrap()[0])
            .collect();

        assert_eq!(first_bytes, [0xA0, 0xA1, 0xA2, 0xA0]);
        assert_eq!(drive.capture_state().weak_reads.get(&(0, 0)), Some(&4));
    }

    #[test]
    fn sector_without_retry_copies_reads_its_data_without_a_weak_read() {
        let image = FloppyImage::from_nfd_bytes(&build_mount_r1(0, 0)).unwrap();
        let mut drive = FloppyDrive::spinning(FD1155D);

        assert_eq!(image.read_sector_copy(0, 0, &mut drive).unwrap()[0], 0xA5);
        assert_eq!(image.read_sector_copy(0, 0, &mut drive).unwrap()[0], 0xA5);
        assert!(drive.capture_state().weak_reads.is_empty());
    }

    #[test]
    fn mounted_floppy_nfd_format_track_reemits_file() {
        let original = build_mount_r1(0, 0);
        let file = TemporaryFile::new("floppy_test", "image.nfd", &original);
        let path = file.path().to_path_buf();
        let image = FloppyImage::from_nfd_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        mounted.format_track(0, &[(0, 0, 1, 1), (0, 0, 2, 1)], 1, 0xE5, true, &[]);

        assert!(!mounted.is_dirty());
        mounted.flush().expect("flush succeeds");
        drop(mounted);

        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_nfd_bytes(&raw).unwrap();
        assert_eq!(reparsed.sector_count(0), 2);
        // The preserved comment survives the re-emit.
        assert_eq!(&raw[0x10..0x1A], b"KEEP-TITLE");
    }

    #[test]
    fn mounted_floppy_nfd_gated_format_stays_dirty_and_leaves_file_unchanged() {
        // A nonzero dwAddInfo keeps the image re-emit gated.
        let original = build_mount_r1(0, 0x1234);
        let file = TemporaryFile::new("floppy_test", "image.nfd", &original);
        let path = file.path().to_path_buf();
        let image = FloppyImage::from_nfd_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        mounted.format_track(0, &[(0, 0, 1, 1)], 1, 0xE5, true, &[]);

        assert!(mounted.is_dirty());
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw, original);

        drop(mounted);
    }

    #[test]
    fn mounted_floppy_nfd_write_updates_retry_copies() {
        let original = build_mount_r1(1, 0);
        let head_size = original.len() - 512;
        let file = TemporaryFile::new("floppy_test", "image.nfd", &original);
        let path = file.path().to_path_buf();
        let image = FloppyImage::from_nfd_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        let pattern = [0x77u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));

        mounted.flush().expect("flush succeeds");
        drop(mounted);

        let raw = std::fs::read(&path).unwrap();
        // Both the primary copy and the retry copy carry the new data.
        assert!(raw[head_size..head_size + 256].iter().all(|&b| b == 0x77));
        assert!(
            raw[head_size + 256..head_size + 512]
                .iter()
                .all(|&b| b == 0x77)
        );
    }

    #[test]
    fn mounted_floppy_write_sector_preserves_existing_dirty_bit() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        // Simulate a prior write-through error.
        mounted.dirty = true;

        let pattern = [0x42u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));
        assert!(
            mounted.is_dirty(),
            "dirty must remain set after later successful write"
        );

        drop(mounted);
    }

    #[test]
    fn mounted_floppy_format_track_clears_dirty_only_on_full_success() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();

        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));

        // After a successful format_track + replace_atomic + reparse,
        // dirty must be false. Pins down the success-path post-condition
        // for the planned restructure of the assignment site.
        mounted.format_track(0, &[(0, 0, 1, 1), (0, 0, 2, 1)], 1, 0xE5, true, &[]);
        assert!(
            !mounted.is_dirty(),
            "successful format_track must clear dirty"
        );

        drop(mounted);
    }

    #[test]
    fn ram_backing_keeps_writes_in_memory_only() {
        let original = build_minimal_d88(0x00);
        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = mounted_from_backing(image, common::MediaBacking::Ram);
        assert!(!mounted.is_read_only());

        let pattern = [0x42u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));

        // The write is visible in the in-memory image.
        let reparsed = FloppyImage::from_d88_bytes(&mounted.image_bytes()).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 1).unwrap();
        assert!(sector.data.iter().all(|&byte| byte == 0x42));
    }

    #[test]
    fn read_only_backing_drops_writes_and_stays_pristine() {
        let original = build_minimal_d88(0x11);
        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted = mounted_from_backing(image, common::MediaBacking::ReadOnly);
        assert!(mounted.is_read_only());

        let pattern = [0x42u8; 256];
        // The write reports success to the guest but is dropped.
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));

        let reparsed = FloppyImage::from_d88_bytes(&mounted.image_bytes()).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 1).unwrap();
        assert!(
            sector.data.iter().all(|&byte| byte == 0x11),
            "read-only image must stay pristine"
        );
    }

    #[test]
    fn write_through_backing_persists_to_host_file() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        let path = file.path().to_path_buf();
        let image = FloppyImage::from_d88_bytes(&original).unwrap();
        let mut mounted =
            mounted_from_backing(image, common::MediaBacking::WriteThrough(path.clone()));
        assert!(!mounted.is_read_only());
        assert!(!mounted.image().write_protected);

        let pattern = [0x42u8; 256];
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &pattern, false));
        mounted.flush().expect("flush succeeds");
        drop(mounted);

        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 1).unwrap();
        assert!(sector.data.iter().all(|&byte| byte == 0x42));
    }

    /// Mounts `original` from a file with `extension` and each compression ending, runs `change`
    /// and checks that the file keeps its bytes until the flush. The flushed file must hold the
    /// bytes of the mounted image. `check` gets the image of this file.
    fn with_compressed_mounts(
        extension: &str,
        original: &[u8],
        change: impl Fn(&mut MountedFloppy),
        check: impl Fn(&FloppyImage),
    ) {
        for (compression, ending) in [
            (Compression::Lzip, "lz"),
            (Compression::Gzip, "gz"),
            (Compression::Zstandard, "zst"),
        ] {
            let name = format!("image.{extension}.{ending}");
            let compressed = compression.compress(original).unwrap();
            let file = TemporaryFile::new("floppy_test", &name, &compressed);
            let loaded = read_floppy_file(file.path()).unwrap();
            let image = load_floppy_image(Path::new(&loaded.name), &loaded.bytes).unwrap();
            let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));

            change(&mut mounted);
            assert_eq!(std::fs::read(file.path()).unwrap(), compressed, "{name}");

            mounted.flush().expect("flush succeeds");
            assert!(!mounted.is_dirty(), "{name}");
            let written = read_floppy_file(file.path()).unwrap();
            assert_eq!(written.bytes, mounted.image_bytes(), "{name}");
            check(&load_floppy_image(Path::new(&written.name), &written.bytes).unwrap());
        }
    }

    #[test]
    fn compressed_files_take_sector_writes_with_the_flush() {
        with_compressed_mounts(
            "d88",
            &build_minimal_d88(0x00),
            |mounted| assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x42; 256], false)),
            |image| assert_eq!(image.find_sector(0, 0, 1, 1).unwrap().data, [0x42; 256]),
        );
        with_compressed_mounts(
            "d88",
            &build_minimal_d88(0x00),
            |mounted| assert!(mounted.write_sector_at(0, 0, &[0x24; 256], true)),
            |image| {
                let sector = image.find_sector(0, 0, 1, 1).unwrap();
                assert!(sector.has_deleted_mark());
                assert_eq!(sector.data, [0x24; 256]);
            },
        );
    }

    #[test]
    fn compressed_files_take_formats_with_the_flush() {
        with_compressed_mounts(
            "d88",
            &build_minimal_d88(0x00),
            |mounted| {
                mounted.format_track(0, &[(0, 0, 1, 1), (0, 0, 2, 1)], 1, 0xE5, true, &[]);
                assert!(mounted.write_sector_data(0, 0, 0, 2, 1, &[0x55; 256], false));
            },
            |image| {
                assert_eq!(image.sector_count(0), 2);
                assert_eq!(image.find_sector(0, 0, 1, 1).unwrap().data, [0xE5; 256]);
                assert_eq!(image.find_sector(0, 0, 2, 1).unwrap().data, [0x55; 256]);
            },
        );
    }

    #[test]
    fn compressed_files_take_the_retry_copies_with_the_flush() {
        with_compressed_mounts(
            "nfd",
            &build_mount_r1(1, 0),
            |mounted| assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x77; 256], false)),
            |image| {
                assert_eq!(image.sector_at_index(0, 0).unwrap().data, [0x77; 256]);
                assert_eq!(image.retry_copies(0, 0), [vec![0x77; 256]]);
            },
        );
    }

    #[test]
    fn a_format_that_a_compressed_file_cannot_hold_keeps_the_earlier_writes() {
        let original = vec![0; 1_261_568];
        let compressed = Compression::Gzip.compress(&original).unwrap();
        let file = TemporaryFile::new("floppy_test", "image.hdm.gz", &compressed);
        let image = FloppyImage::from_hdm_bytes(&original).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(file.path().to_path_buf()));
        assert!(mounted.write_sector_data(0, 0, 0, 1, 3, &[0x42; 1024], false));
        mounted.format_track(2, &[(1, 0, 1, 1)], 1, 0xE5, true, &[]);
        mounted
            .flush()
            .expect_err("the file cannot hold the format");
        let written = read_floppy_file(file.path()).unwrap().bytes;
        assert_eq!(written[..1024], [0x42; 1024]);
        assert_eq!(written[1024..], original[1024..]);
    }

    #[test]
    fn every_floppy_extension_loads_with_every_compression() {
        for extension in FLOPPY_EXTENSIONS {
            let (bytes, format) = build_image_for_extension(extension);
            with_compressed_mounts(
                extension,
                &bytes,
                |_| {},
                |image| {
                    assert_eq!(image.format, format, "{extension}");
                },
            );
        }
    }

    /// Runs `action` while the folder of `file` takes no new files. Returns whether the system
    /// enforces this.
    #[cfg(unix)]
    fn with_locked_folder(file: &TemporaryFile, action: impl FnOnce()) -> bool {
        use std::os::unix::fs::PermissionsExt;

        let folder = file.path().parent().unwrap();
        let original = std::fs::metadata(folder).unwrap().permissions();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = folder.join("probe");
        let is_locked = std::fs::write(&probe, b"").is_err();
        if is_locked {
            action();
        }
        std::fs::set_permissions(folder, original).unwrap();
        is_locked
    }

    /// Creates the compressed D88 file with the content `compressed` and mounts it.
    #[cfg(unix)]
    fn mount_compressed(compressed: &[u8]) -> (TemporaryFile, MountedFloppy) {
        let file = TemporaryFile::new("floppy_test", "image.d88.gz", compressed);
        let mounted = mount_file(&file);
        (file, mounted)
    }

    /// Mounts the D88 image in `file`.
    #[cfg(unix)]
    fn mount_file(file: &TemporaryFile) -> MountedFloppy {
        let bytes = read_floppy_file(file.path()).unwrap().bytes;
        let image = FloppyImage::from_d88_bytes(&bytes).unwrap();
        MountedFloppy::new(image, Some(file.path().to_path_buf()))
    }

    /// Verifies that the writes stay in memory after a failed flush, that the next flush writes
    /// them, and that a close after a failed flush drops them.
    #[cfg(unix)]
    #[test]
    fn a_failed_flush_keeps_the_writes_of_a_compressed_file() {
        let original = build_minimal_d88(0x00);
        let compressed = Compression::Gzip.compress(&original).unwrap();
        let (file, mut mounted) = mount_compressed(&compressed);
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x42; 256], false));
        let is_locked = with_locked_folder(&file, || {
            let error = mounted.flush().expect_err("the folder is locked");
            assert_eq!((error.messages.len(), error.pending.len()), (0, 1));
            assert!(!mounted.is_dirty());
        });
        if !is_locked {
            return;
        }
        assert_eq!(std::fs::read(file.path()).unwrap(), compressed);
        assert_eq!(mounted.flush(), Ok(()));
        let written = read_floppy_file(file.path()).unwrap().bytes;
        assert_eq!(written, mounted.image_bytes());

        let flushed = std::fs::read(file.path()).unwrap();
        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x24; 256], false));
        with_locked_folder(&file, || {
            let error = mounted.close().expect_err("the folder is locked");
            assert_eq!((error.messages.len(), error.pending.len()), (1, 0));
        });
        assert_eq!(std::fs::read(file.path()).unwrap(), flushed);
    }

    /// Verifies that a format of a plain file fails for good in a folder that takes no new files.
    #[cfg(unix)]
    #[test]
    fn a_locked_folder_makes_the_format_of_a_plain_file_fail_for_good() {
        let original = build_minimal_d88(0x00);
        let file = TemporaryFile::new("floppy_test", "image.d88", &original);
        with_locked_folder(&file, || {
            let mut mounted = mount_file(&file);
            mounted.format_track(0, &[(0, 0, 1, 1)], 1, 0xE5, true, &[]);
            let error = mounted.flush().expect_err("the folder is locked");
            assert_eq!((error.messages.len(), error.pending.len()), (1, 0));
        });
    }

    /// Verifies that a format of a plain file is pending while its folder is missing, and that a
    /// flush writes it once the folder is back.
    #[cfg(unix)]
    #[test]
    fn a_missing_folder_keeps_the_format_of_a_plain_file_pending() {
        let folder = common::temporary::TemporaryFolder::new("floppy_test");
        let path = folder.write_file("disks/image.d88", &build_minimal_d88(0x00));
        let image = FloppyImage::from_d88_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let mut mounted = MountedFloppy::new(image, Some(path.clone()));
        let (disks, renamed) = (folder.path().join("disks"), folder.path().join("renamed"));
        std::fs::rename(&disks, &renamed).unwrap();
        mounted.format_track(0, &[(0, 0, 1, 1)], 1, 0xE5, true, &[]);
        for _ in 0..2 {
            let error = mounted.flush().expect_err("the folder is missing");
            assert_eq!((error.messages.len(), error.pending.len()), (0, 1));
        }

        std::fs::rename(&renamed, &disks).unwrap();
        assert_eq!(mounted.flush(), Ok(()));
        assert_eq!(std::fs::read(&path).unwrap(), mounted.image_bytes());
    }

    /// Verifies that a compressed file in a folder that takes no new files counts as unwritable at
    /// the mount.
    #[cfg(unix)]
    #[test]
    fn a_locked_folder_makes_a_compressed_file_unwritable() {
        let compressed = Compression::Gzip
            .compress(&build_minimal_d88(0x00))
            .unwrap();
        let file = TemporaryFile::new("floppy_test", "image.d88.gz", &compressed);
        with_locked_folder(&file, || {
            let mut mounted = mount_file(&file);
            assert!(mounted.image().write_protected);
            assert_eq!(mounted.flush(), Ok(()));
            assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x42; 256], false));
            let error = mounted.flush().expect_err("the folder is locked");
            assert!(error.pending.is_empty(), "{error}");
            assert!(
                error
                    .to_string()
                    .contains("could not be opened for writing")
            );
        });
        assert_eq!(std::fs::read(file.path()).unwrap(), compressed);
    }

    /// Verifies that a read-only host file gives a write-protected disk, and that the disk takes
    /// writes again after a new mount of the writable file.
    #[test]
    fn a_read_only_host_file_gives_a_write_protected_disk() {
        for (name, bytes) in read_only_test_files() {
            let file = TemporaryFile::new("floppy_test", name, &bytes);
            let mount = || {
                let image = FloppyImage::from_d88_bytes(&build_minimal_d88(0x00)).unwrap();
                MountedFloppy::new(image, Some(file.path().to_path_buf()))
            };
            with_read_only_file(&file, || {
                let mounted = mount();
                assert!(mounted.image().write_protected, "{name}");
                assert_eq!(mounted.close(), Ok(()), "{name}");
            });
            assert!(!mount().image().write_protected, "{name}");
            assert_eq!(std::fs::read(file.path()).unwrap(), bytes, "{name}");
        }
    }

    /// Verifies that the changes to a read-only host file make the flush fail and
    /// leave the file as it was.
    #[test]
    fn a_read_only_host_file_makes_the_flush_fail() {
        for (name, bytes) in read_only_test_files() {
            let file = TemporaryFile::new("floppy_test", name, &bytes);
            with_read_only_file(&file, || check_flush_to_a_read_only_file(file.path()));
            assert_eq!(std::fs::read(file.path()).unwrap(), bytes, "{name}");
        }
    }

    /// Returns the names and the contents of a plain and a compressed image file.
    fn read_only_test_files() -> [(&'static str, Vec<u8>); 2] {
        let plain = build_minimal_d88(0x00);
        let compressed = Compression::Gzip.compress(&plain).unwrap();
        [("image.d88", plain), ("image.d88.gz", compressed)]
    }

    /// Runs `action` while `file` is read-only. A system that does not enforce this skips the
    /// action.
    fn with_read_only_file(file: &TemporaryFile, action: impl FnOnce()) {
        let original = std::fs::metadata(file.path()).unwrap().permissions();
        let mut permissions = original.clone();
        permissions.set_readonly(true);
        std::fs::set_permissions(file.path(), permissions).unwrap();
        if std::fs::OpenOptions::new()
            .write(true)
            .open(file.path())
            .is_err()
        {
            action();
        }
        std::fs::set_permissions(file.path(), original).unwrap();
    }

    /// Checks the flush of a changed disk to the read-only file at `path`.
    fn check_flush_to_a_read_only_file(path: &Path) {
        let image = FloppyImage::from_d88_bytes(&build_minimal_d88(0x00)).unwrap();
        let mut mounted = mounted_from_backing(
            image,
            common::MediaBacking::WriteThrough(path.to_path_buf()),
        );
        assert!(mounted.flush().is_ok());

        assert!(mounted.write_sector_data(0, 0, 0, 1, 1, &[0x42u8; 256], false));
        let error = mounted.flush().expect_err("the host file is read-only");
        let [message] = error.messages.as_slice() else {
            panic!("one image failed: {error}");
        };
        let prefix = format!(
            "floppy image {} could not be opened for writing: ",
            path.display()
        );
        assert!(message.starts_with(&prefix), "{message}");
        assert!(message.ends_with(". Its changes are lost"), "{message}");
        #[cfg(unix)]
        assert!(message.contains("Permission denied"), "{message}");
    }
}
