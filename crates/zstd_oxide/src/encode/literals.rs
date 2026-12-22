pub(super) use huf::RepeatMode as HuffmanRepeat;

use super::huf;
use crate::{ErrorCode, Result};

/// Encoding of compressed literals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LiteralEncodingType {
    Compressed,
    Repeat,
}

/// Writes a section of raw literals and returns its size.
pub(super) fn no_compress_literals(dst: &mut [u8], src: &[u8]) -> Result<usize> {
    let fl_size = literal_header_size(src.len())?;
    let needed = src
        .len()
        .checked_add(fl_size)
        .ok_or(ErrorCode::DstSizeTooSmall)?;
    if dst.len() < needed {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    match fl_size {
        1 => {
            dst[0] = (src.len() as u8) << 3;
        }
        2 => {
            let header = (1u16 << 2) | ((src.len() as u16) << 4);
            dst[..2].copy_from_slice(&header.to_le_bytes());
        }
        3 => {
            let header = (3u32 << 2) | ((src.len() as u32) << 4);
            write_le24(dst, header)?;
        }
        _ => unreachable!(),
    }
    dst[fl_size..needed].copy_from_slice(src);
    Ok(needed)
}

/// Writes a section of one repeated literal and returns its size.
pub(super) fn compress_rle_literals_block(dst: &mut [u8], src: &[u8]) -> Result<usize> {
    if src.is_empty() {
        return Err(ErrorCode::SrcSizeWrong);
    }
    debug_assert!(all_bytes_identical(src));

    let fl_size = literal_header_size(src.len())?;
    let needed = fl_size.checked_add(1).ok_or(ErrorCode::DstSizeTooSmall)?;
    if dst.len() < needed {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    match fl_size {
        1 => {
            dst[0] = 1 | ((src.len() as u8) << 3);
        }
        2 => {
            let header = 1u16 | (1 << 2) | ((src.len() as u16) << 4);
            dst[..2].copy_from_slice(&header.to_le_bytes());
        }
        3 => {
            let header = 1u32 | (3 << 2) | ((src.len() as u32) << 4);
            write_le24(dst, header)?;
        }
        _ => unreachable!(),
    }
    dst[fl_size] = src[0];
    Ok(needed)
}

/// Writes the literals section in its smallest form and returns its size.
#[allow(clippy::too_many_arguments)]
pub(super) fn compress_literals(
    dst: &mut [u8],
    src: &[u8],
    prev_huf: &huf::CTables,
    next_huf: &mut huf::CTables,
    disable_literal_compression: bool,
    suspect_uncompressible: bool,
    count_workspace: &mut [u32],
    hist_workspace: &mut [u32],
) -> Result<usize> {
    *next_huf = prev_huf.clone();
    let repeat = prev_huf.repeat_mode();
    if disable_literal_compression || src.len() < min_literals_to_compress(repeat) {
        return no_compress_literals(dst, src);
    }

    let lh_size = compressed_literal_header_size(src.len());
    if dst.len() < lh_size + 1 {
        return Err(ErrorCode::DstSizeTooSmall);
    }

    let mut single_stream = src.len() < 256;
    if repeat == huf::RepeatMode::Valid && lh_size == 3 {
        single_stream = true;
    }
    let huf_result = match huf::compress_repeat(
        &mut dst[lh_size..],
        src,
        single_stream,
        prev_huf,
        next_huf,
        suspect_uncompressible,
        count_workspace,
        hist_workspace,
    ) {
        Ok(result) => result,
        Err(ErrorCode::DstSizeTooSmall | ErrorCode::Generic) => huf::CompressResult {
            size: 0,
            reused_table: false,
        },
        Err(err) => return Err(err),
    };
    let c_lit_size = huf_result.size;

    let min_gain = min_gain(src.len());
    if c_lit_size == 0 || min_gain >= src.len() || c_lit_size >= src.len() - min_gain {
        *next_huf = prev_huf.clone();
        return no_compress_literals(dst, src);
    }
    if c_lit_size == 1 && (src.len() >= 8 || all_bytes_identical(src)) {
        *next_huf = prev_huf.clone();
        return compress_rle_literals_block(dst, src);
    }

    let encoding_type = if huf_result.reused_table {
        LiteralEncodingType::Repeat
    } else {
        LiteralEncodingType::Compressed
    };
    write_compressed_literals_header(dst, src.len(), c_lit_size, single_stream, encoding_type)?;
    Ok(lh_size + c_lit_size)
}

/// Returns the size of the header of raw or repeated literals.
pub(super) fn literal_header_size(regenerated_size: usize) -> Result<usize> {
    if regenerated_size <= 31 {
        Ok(1)
    } else if regenerated_size <= 0x0FFF {
        Ok(2)
    } else if regenerated_size <= 0x0F_FFFF {
        Ok(3)
    } else {
        Err(ErrorCode::SrcSizeWrong)
    }
}

/// Returns the smallest number of literals that the encoder tries to compress.
pub(super) fn min_literals_to_compress(repeat: HuffmanRepeat) -> usize {
    if repeat == HuffmanRepeat::Valid {
        6
    } else {
        64
    }
}

/// Returns the number of bytes that a compression must save.
pub(super) fn min_gain(src_size: usize) -> usize {
    (src_size >> 6) + 2
}

/// Returns the size of the header of compressed literals.
fn compressed_literal_header_size(src_size: usize) -> usize {
    3 + usize::from(src_size >= 1024) + usize::from(src_size >= 16 * 1024)
}

/// Writes the header of compressed literals.
fn write_compressed_literals_header(
    dst: &mut [u8],
    regenerated_size: usize,
    compressed_size: usize,
    single_stream: bool,
    encoding_type: LiteralEncodingType,
) -> Result<()> {
    let lh_size = compressed_literal_header_size(regenerated_size);
    match lh_size {
        3 => {
            let header = literal_encoding_code(encoding_type)
                + (u32::from(!single_stream) << 2)
                + ((regenerated_size as u32) << 4)
                + ((compressed_size as u32) << 14);
            write_le24(dst, header)
        }
        4 => {
            if dst.len() < 4 {
                return Err(ErrorCode::DstSizeTooSmall);
            }
            let header = literal_encoding_code(encoding_type)
                + (2 << 2)
                + ((regenerated_size as u32) << 4)
                + ((compressed_size as u32) << 18);
            dst[..4].copy_from_slice(&header.to_le_bytes());
            Ok(())
        }
        5 => {
            if dst.len() < 5 {
                return Err(ErrorCode::DstSizeTooSmall);
            }
            let header = literal_encoding_code(encoding_type)
                + (3 << 2)
                + ((regenerated_size as u32) << 4)
                + ((compressed_size as u32) << 22);
            dst[..4].copy_from_slice(&header.to_le_bytes());
            dst[4] = (compressed_size >> 10) as u8;
            Ok(())
        }
        _ => unreachable!(),
    }
}

/// Returns the header code of an encoding.
const fn literal_encoding_code(encoding_type: LiteralEncodingType) -> u32 {
    match encoding_type {
        LiteralEncodingType::Compressed => 2,
        LiteralEncodingType::Repeat => 3,
    }
}

/// Returns whether `src` repeats one byte.
pub(super) fn all_bytes_identical(src: &[u8]) -> bool {
    src.first()
        .is_some_and(|&byte| src.iter().all(|&candidate| candidate == byte))
}

/// Writes a little endian number of 24 bits.
fn write_le24(dst: &mut [u8], value: u32) -> Result<()> {
    if dst.len() < 3 {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[0] = value as u8;
    dst[1] = (value >> 8) as u8;
    dst[2] = (value >> 16) as u8;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_compress_literals_uses_reference_header_classes() {
        let mut dst = [0u8; 5000];

        let size = no_compress_literals(&mut dst, &[7; 31]).unwrap();
        assert_eq!(size, 32);
        assert_eq!(dst[0], 31 << 3);

        let size = no_compress_literals(&mut dst, &[8; 32]).unwrap();
        assert_eq!(size, 34);
        assert_eq!(&dst[..2], &0x204u16.to_le_bytes());

        let size = no_compress_literals(&mut dst, &[9; 4096]).unwrap();
        assert_eq!(size, 4099);
        assert_eq!(&dst[..3], &[0x0C, 0x00, 0x01]);
    }

    #[test]
    fn compress_rle_literals_writes_symbol_after_header() {
        let mut dst = [0u8; 8];

        let size = compress_rle_literals_block(&mut dst, &[b'z'; 64]).unwrap();

        assert_eq!(size, 3);
        assert_eq!(&dst[..3], &[0x05, 0x04, b'z']);
    }

    #[test]
    fn min_literals_to_compress_matches_lazy2_thresholds() {
        assert_eq!(min_literals_to_compress(HuffmanRepeat::None), 64);
        assert_eq!(min_literals_to_compress(HuffmanRepeat::Valid), 6);
    }

    #[test]
    fn compress_literals_emits_decodable_huf_section_when_profitable() {
        let mut src = [0u8; 384];
        for (idx, byte) in src.iter_mut().enumerate() {
            *byte = match idx % 8 {
                0..=4 => b'a',
                5 | 6 => b'b',
                _ => b'c',
            };
        }
        let mut literal_section = [0u8; 512];
        let mut count_workspace = [0u32; huf::HUF_COUNT_SIZE];
        let mut hist_workspace = [0u32; super::super::hist::HIST_WKSP_SIZE_U32];
        let prev_huf = huf::CTables::new();
        let mut next_huf = huf::CTables::new();

        let lit_size = compress_literals(
            &mut literal_section,
            &src,
            &prev_huf,
            &mut next_huf,
            false,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();

        assert_eq!(literal_section[0] & 3, 2);
        let mut frame = [0u8; 1024];
        let params = super::super::Parameters::default();
        let mut op =
            super::super::write_frame_header(&mut frame, &params, Some(src.len() as u64), 0)
                .unwrap();
        let block_header = op;
        op += crate::frame::ZSTD_BLOCKHEADERSIZE;
        let block_start = op;
        frame[op..op + lit_size].copy_from_slice(&literal_section[..lit_size]);
        op += lit_size;
        frame[op] = 0;
        op += 1;
        super::super::write_block_header(
            &mut frame[block_header..],
            true,
            2,
            (op - block_start) as u32,
        )
        .unwrap();

        let mut decoded = [0u8; 384];
        let mut workspace = [0u8; crate::frame::ZSTD_BLOCKSIZE_MAX];
        let decoded_size = crate::decompress(&mut decoded, &frame[..op], &mut workspace).unwrap();
        assert_eq!(decoded_size, src.len());
        assert_eq!(decoded, src);
    }

    #[test]
    fn compress_literals_reuses_previous_huf_table_when_profitable() {
        let mut src = [0u8; 384];
        for (idx, byte) in src.iter_mut().enumerate() {
            *byte = match idx % 8 {
                0..=4 => b'a',
                5 | 6 => b'b',
                _ => b'c',
            };
        }
        let mut first_section = [0u8; 512];
        let mut second_section = [0u8; 512];
        let mut count_workspace = [0u32; huf::HUF_COUNT_SIZE];
        let mut hist_workspace = [0u32; super::super::hist::HIST_WKSP_SIZE_U32];
        let prev_huf = huf::CTables::new();
        let mut next_huf = huf::CTables::new();

        let first_size = compress_literals(
            &mut first_section,
            &src,
            &prev_huf,
            &mut next_huf,
            false,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();
        assert_eq!(first_section[0] & 3, 2);
        let prev_huf = next_huf.clone();
        let mut next_huf = huf::CTables::new();
        let second_size = compress_literals(
            &mut second_section,
            &src,
            &prev_huf,
            &mut next_huf,
            false,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();
        assert_eq!(second_section[0] & 3, 3);

        let mut frame = [0u8; 2048];
        let params = super::super::Parameters::default();
        let mut op =
            super::super::write_frame_header(&mut frame, &params, Some((src.len() * 2) as u64), 0)
                .unwrap();
        let first_block_header = op;
        op += crate::frame::ZSTD_BLOCKHEADERSIZE;
        let first_block_start = op;
        frame[op..op + first_size].copy_from_slice(&first_section[..first_size]);
        op += first_size;
        frame[op] = 0;
        op += 1;
        super::super::write_block_header(
            &mut frame[first_block_header..],
            false,
            2,
            (op - first_block_start) as u32,
        )
        .unwrap();

        let second_block_header = op;
        op += crate::frame::ZSTD_BLOCKHEADERSIZE;
        let second_block_start = op;
        frame[op..op + second_size].copy_from_slice(&second_section[..second_size]);
        op += second_size;
        frame[op] = 0;
        op += 1;
        super::super::write_block_header(
            &mut frame[second_block_header..],
            true,
            2,
            (op - second_block_start) as u32,
        )
        .unwrap();

        let mut decoded = [0u8; 768];
        let mut workspace = [0u8; crate::frame::ZSTD_BLOCKSIZE_MAX];
        let decoded_size = crate::decompress(&mut decoded, &frame[..op], &mut workspace).unwrap();
        assert_eq!(decoded_size, src.len() * 2);
        assert_eq!(&decoded[..src.len()], &src);
        assert_eq!(&decoded[src.len()..decoded_size], &src);
    }

    #[test]
    fn compress_literals_checks_huf_header_room_before_rle_fallback() {
        let src = [b'x'; 64];
        let mut too_small = [0u8; 3];
        let mut count_workspace = [0u32; huf::HUF_COUNT_SIZE];
        let mut hist_workspace = [0u32; super::super::hist::HIST_WKSP_SIZE_U32];
        let prev_huf = huf::CTables::new();
        let mut next_huf = huf::CTables::new();

        let err = compress_literals(
            &mut too_small,
            &src,
            &prev_huf,
            &mut next_huf,
            false,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap_err();
        assert_eq!(err, ErrorCode::DstSizeTooSmall);

        let mut dst = [0u8; 4];
        let size = compress_literals(
            &mut dst,
            &src,
            &prev_huf,
            &mut next_huf,
            false,
            false,
            &mut count_workspace,
            &mut hist_workspace,
        )
        .unwrap();

        assert_eq!(size, 3);
        assert_eq!(dst[0] & 3, 1);
        assert_eq!(dst[2], b'x');
    }
}
