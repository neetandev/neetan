//! Shared test-only image builders for the floppy modules.

use super::{
    FloppyImage,
    d88::{D88_SINGLE_DENSITY_FLAG, D88Disk, D88MediaType, D88Sector},
};

const NFD_COMMON_HEADER_SIZE: usize = 0x120;
const NFD_R1_TRACK_TABLE_SIZE: usize = 164 * 4;
const NFD_R1_TRACK_HEADER_SIZE: usize = 16;
const NFD_SECTOR_ENTRY_SIZE: usize = 16;
const NFD_R1_FIXED_HEADER_END: usize = NFD_COMMON_HEADER_SIZE + NFD_R1_TRACK_TABLE_SIZE;

/// Offsets of the header size, and of the special read count in a track header.
const NFD_HEADER_SIZE_OFFSET: usize = 0x110;
const NFD_R1_SPECIAL_READ_COUNT_OFFSET: usize = 2;

/// Bytes of the one sector of [`build_nfd_r1`].
pub(crate) const NFD_R1_SECTOR_BYTES: usize = 256;

/// Builds a compact NFD R1 image: one track with the 256-byte MFM sector
/// C0 H0 R1 N1, a "KEEP-TITLE" comment, and an optional
/// `additional_info_offset` written into a 16-byte header gap. `copies` holds
/// the recorded data of the sector: the sector data first, then its retry
/// copies.
pub(crate) fn build_nfd_r1(copies: &[Vec<u8>], additional_info_offset: u32) -> Vec<u8> {
    let gap = if additional_info_offset != 0 { 16 } else { 0 };
    let track_metadata_size = NFD_R1_TRACK_HEADER_SIZE + NFD_SECTOR_ENTRY_SIZE;
    let head_size = NFD_R1_FIXED_HEADER_END + gap + track_metadata_size;
    let mut original = vec![0u8; head_size];

    original[..15].copy_from_slice(b"T98FDDIMAGE.R1\0");
    original[0x10..0x1A].copy_from_slice(b"KEEP-TITLE");
    original[0x110..0x114].copy_from_slice(&(head_size as u32).to_le_bytes());

    if gap != 0 {
        original[NFD_R1_FIXED_HEADER_END..NFD_R1_FIXED_HEADER_END + 4]
            .copy_from_slice(&additional_info_offset.to_le_bytes());
    }

    let track_meta_offset = NFD_R1_FIXED_HEADER_END + gap;
    original[NFD_COMMON_HEADER_SIZE..NFD_COMMON_HEADER_SIZE + 4]
        .copy_from_slice(&(track_meta_offset as u32).to_le_bytes());
    original[track_meta_offset..track_meta_offset + 2].copy_from_slice(&1u16.to_le_bytes());

    let entry = track_meta_offset + NFD_R1_TRACK_HEADER_SIZE;
    original[entry] = 0;
    original[entry + 1] = 0;
    original[entry + 2] = 1;
    original[entry + 3] = 1;
    original[entry + 4] = 1;
    original[entry + 10] = (copies.len() - 1) as u8;
    original[entry + 11] = 0x90;

    for copy in copies {
        assert_eq!(copy.len(), NFD_R1_SECTOR_BYTES);
        original.extend_from_slice(copy);
    }

    original
}

/// Builds the image of [`build_nfd_r1`] with special reads on its track. Each
/// has the FDC command index, C/H/R/N, the disk BIOS result and the data.
pub(crate) fn build_nfd_r1_special_reads(reads: &[(u8, [u8; 4], u8, Vec<u8>)]) -> Vec<u8> {
    let mut image = build_nfd_r1(&[vec![0xA5; NFD_R1_SECTOR_BYTES]], 0);
    let mut entries = Vec::new();
    for (command, identifier, status, data) in reads {
        let mut entry = [0u8; NFD_SECTOR_ENTRY_SIZE];
        entry[0] = *command;
        entry[1..5].copy_from_slice(identifier);
        entry[5] = *status;
        entry[10..14].copy_from_slice(&(data.len() as u32).to_le_bytes());
        entries.extend_from_slice(&entry);
        image.extend_from_slice(data);
    }
    let head_size = image.len()
        - NFD_R1_SECTOR_BYTES
        - reads.iter().map(|(.., data)| data.len()).sum::<usize>();
    image[NFD_R1_FIXED_HEADER_END + NFD_R1_SPECIAL_READ_COUNT_OFFSET] = reads.len() as u8;
    image[NFD_HEADER_SIZE_OFFSET..NFD_HEADER_SIZE_OFFSET + 4]
        .copy_from_slice(&((head_size + entries.len()) as u32).to_le_bytes());
    image.splice(head_size..head_size, entries);
    image
}

/// Sector of a test track: whether it is recorded in MFM, its R, its N and the
/// byte that fills it.
pub(crate) type ModeSector = (bool, u8, u8, u8);

/// Builds a 2HD disk from the sectors of each track in recording order. Every
/// sector has C 0 and H 0.
pub(crate) fn build_mode_tracks(tracks: &[&[ModeSector]]) -> FloppyImage {
    let tracks = tracks
        .iter()
        .map(|sectors| {
            let track = sectors
                .iter()
                .map(|&(mfm, record, size_code, fill)| D88Sector {
                    cylinder: 0,
                    head: 0,
                    record,
                    size_code,
                    sector_count: sectors.len() as u16,
                    mfm_flag: if mfm { 0x00 } else { D88_SINGLE_DENSITY_FLAG },
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0; 5],
                    data: vec![fill; 128 << size_code],
                    source_offset: None,
                })
                .collect();
            (!sectors.is_empty()).then_some(track)
        })
        .collect();
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk2HD,
        tracks,
    ))
}

/// Builds a 2HD disk whose track 0 holds the given sectors in recording order.
pub(crate) fn build_mode_track(sectors: &[ModeSector]) -> FloppyImage {
    build_mode_tracks(&[sectors])
}

/// Builds the track of a measurement on a PC-9801VM2: three FM sectors after the
/// index and seven MFM sectors. Each sector holds its record number.
pub(crate) fn build_mixed_track() -> FloppyImage {
    let fm = (0x21..=0x23).map(|record| (false, record, 0, record));
    let mfm = (2..=8).map(|record| (true, record, 3, record));
    build_mode_track(&fm.chain(mfm).collect::<Vec<_>>())
}

/// Sectors on each track of [`build_single_sided_d88`].
pub(crate) const SINGLE_SIDED_SECTORS_PER_TRACK: usize = 16;

/// Bytes of a track of [`build_single_sided_d88`]: 16 sector headers of 16
/// bytes with 256 bytes of data each.
pub(crate) const SINGLE_SIDED_TRACK_BYTES: usize = SINGLE_SIDED_SECTORS_PER_TRACK * (16 + 256);

/// Offset of the first track in a D88 image.
pub(crate) const D88_FIRST_TRACK_OFFSET: usize = 0x2B0;

/// Builds the bytes of a D88 image with the media byte and side 0 of
/// `cylinders` cylinders. The track of a cylinder is in the table slot
/// `cylinder * slots_per_cylinder`. Every data byte holds the cylinder number.
pub(crate) fn build_single_sided_d88(
    media_byte: u8,
    cylinders: u8,
    slots_per_cylinder: usize,
) -> Vec<u8> {
    let mut image = vec![0u8; D88_FIRST_TRACK_OFFSET];
    image[0x1B] = media_byte;
    for cylinder in 0..cylinders {
        let pointer = 0x20 + usize::from(cylinder) * slots_per_cylinder * 4;
        let track_offset = image.len() as u32;
        image[pointer..pointer + 4].copy_from_slice(&track_offset.to_le_bytes());
        for record in 1..=SINGLE_SIDED_SECTORS_PER_TRACK as u8 {
            let mut header = [0u8; 16];
            header[0] = cylinder;
            header[2] = record;
            header[3] = 1;
            header[4] = SINGLE_SIDED_SECTORS_PER_TRACK as u8;
            header[0x0F] = 1;
            image.extend_from_slice(&header);
            image.extend_from_slice(&[cylinder; 256]);
        }
    }
    let disk_size = image.len() as u32;
    image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
    image
}
