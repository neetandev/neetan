//! Shared test-only image builders for the floppy modules.

const NFD_COMMON_HEADER_SIZE: usize = 0x120;
const NFD_R1_TRACK_TABLE_SIZE: usize = 164 * 4;
const NFD_R1_TRACK_HEADER_SIZE: usize = 16;
const NFD_SECTOR_ENTRY_SIZE: usize = 16;
const NFD_R1_FIXED_HEADER_END: usize = NFD_COMMON_HEADER_SIZE + NFD_R1_TRACK_TABLE_SIZE;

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
