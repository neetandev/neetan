use core::cmp::min;

use super::{
    DecodedFrame, ErrorCode, FrameHeader, FrameType, Result, block,
    context::{DContext, DecodeDictionary},
    dict::{load_dictionary, load_prepared_dictionary},
    literals::decode_literals,
    seq_tables::decode_sequence_headers,
    sequences::decompress_sequences,
};
use crate::{
    endian::{read_le16, read_le32, read_le64},
    frame::{
        ZSTD_BLOCKHEADERSIZE, ZSTD_BLOCKSIZE_MAX, ZSTD_CONTENTSIZE_UNKNOWN, ZSTD_FRAMEIDSIZE,
        ZSTD_MAGIC_SKIPPABLE_MASK, ZSTD_MAGIC_SKIPPABLE_START, ZSTD_MAGICNUMBER,
        ZSTD_SKIPPABLEHEADERSIZE, ZSTD_WINDOWLOG_ABSOLUTEMIN, ZSTD_WINDOWLOG_MAX,
    },
    hash::xxh64,
};

/// Smallest size of the header of a standard frame.
const FRAME_HEADER_SIZE_MIN: usize = ZSTD_FRAMEIDSIZE + 1;

/// The dictionary of a frame.
#[derive(Clone, Copy)]
pub(super) enum Dictionary<'a> {
    /// The bytes of a raw or full dictionary. An empty slice is no dictionary.
    Unprepared(&'a [u8]),
    /// A dictionary with parsed tables.
    Prepared(&'a DecodeDictionary<'a>),
}

/// Returns whether `magic` starts a skippable frame.
const fn is_skippable(magic: u32) -> bool {
    magic & ZSTD_MAGIC_SKIPPABLE_MASK == ZSTD_MAGIC_SKIPPABLE_START
}

/// Decompresses all frames of `src` into `dst` and returns the number of written bytes.
///
/// Skippable frames produce no output.
pub(super) fn decompress_frames(
    dctx: &mut DContext,
    dst: &mut [u8],
    src: &[u8],
    dict: Dictionary<'_>,
    workspace: &mut [u8],
) -> Result<usize> {
    let mut ip = 0usize;
    let mut op = 0usize;

    while src.len() - ip >= FRAME_HEADER_SIZE_MIN {
        if is_skippable(read_le32(&src[ip..])?) {
            ip += read_skippable_frame_size(&src[ip..])?;
            continue;
        }
        let frame = decompress_frame(dctx, &mut dst[op..], &src[ip..], dict, workspace)?;
        ip += frame.read;
        op += frame.written;
    }

    if ip == src.len() {
        Ok(op)
    } else if ip == 0 {
        Err(ErrorCode::PrefixUnknown)
    } else {
        Err(ErrorCode::SrcSizeWrong)
    }
}

/// Parses the header of a standard or skippable frame.
pub(super) fn get_frame_header_advanced(src: &[u8]) -> Result<FrameHeader> {
    let min_input_size = FRAME_HEADER_SIZE_MIN;
    if src.len() < min_input_size {
        return Err(ErrorCode::SrcSizeWrong);
    }

    if read_le32(src)? != ZSTD_MAGICNUMBER {
        let magic = read_le32(src)?;
        if is_skippable(magic) {
            if src.len() < ZSTD_SKIPPABLEHEADERSIZE {
                return Err(ErrorCode::SrcSizeWrong);
            }
            return Ok(FrameHeader {
                frame_content_size: read_le32(&src[ZSTD_FRAMEIDSIZE..])? as u64,
                window_size: 0,
                block_size_max: 0,
                frame_type: FrameType::Skippable,
                header_size: ZSTD_SKIPPABLEHEADERSIZE as u32,
                dict_id: magic - ZSTD_MAGIC_SKIPPABLE_START,
                checksum_flag: false,
            });
        }
        return Err(ErrorCode::PrefixUnknown);
    }

    let fh_size = frame_header_size_internal(src)?;
    if src.len() < fh_size {
        return Err(ErrorCode::SrcSizeWrong);
    }

    let fhd_byte = src[min_input_size - 1];
    let mut pos = min_input_size;
    let dict_id_size_code = fhd_byte & 3;
    let checksum_flag = ((fhd_byte >> 2) & 1) != 0;
    let single_segment = ((fhd_byte >> 5) & 1) != 0;
    let fcs_id = fhd_byte >> 6;
    if (fhd_byte & 0x08) != 0 {
        return Err(ErrorCode::FrameParameterUnsupported);
    }

    let mut window_size = 0u64;
    if !single_segment {
        let wl_byte = src[pos];
        pos += 1;
        let window_log = ((wl_byte >> 3) as u32) + ZSTD_WINDOWLOG_ABSOLUTEMIN;
        if window_log > ZSTD_WINDOWLOG_MAX {
            return Err(ErrorCode::FrameParameterWindowTooLarge);
        }
        window_size = 1u64 << window_log;
        window_size += (window_size >> 3) * u64::from(wl_byte & 7);
    }

    let dict_id = match dict_id_size_code {
        0 => 0,
        1 => {
            let v = src[pos] as u32;
            pos += 1;
            v
        }
        2 => {
            let v = read_le16(&src[pos..])? as u32;
            pos += 2;
            v
        }
        3 => {
            let v = read_le32(&src[pos..])?;
            pos += 4;
            v
        }
        _ => unreachable!(),
    };

    let mut frame_content_size = ZSTD_CONTENTSIZE_UNKNOWN;
    match fcs_id {
        0 => {
            if single_segment {
                frame_content_size = src[pos] as u64;
            }
        }
        1 => frame_content_size = u64::from(read_le16(&src[pos..])?) + 256,
        2 => frame_content_size = u64::from(read_le32(&src[pos..])?),
        3 => frame_content_size = read_le64(&src[pos..])?,
        _ => unreachable!(),
    }
    if single_segment {
        window_size = frame_content_size;
    }

    Ok(FrameHeader {
        frame_content_size,
        window_size,
        block_size_max: min(window_size, ZSTD_BLOCKSIZE_MAX as u64) as u32,
        frame_type: FrameType::Zstd,
        header_size: fh_size as u32,
        dict_id,
        checksum_flag,
    })
}

/// Returns the content size that a standard frame declares.
pub(super) fn frame_content_size(src: &[u8]) -> Result<Option<u64>> {
    let header = get_frame_header_advanced(src)?;
    if header.frame_type != FrameType::Zstd || header.frame_content_size == ZSTD_CONTENTSIZE_UNKNOWN
    {
        Ok(None)
    } else {
        Ok(Some(header.frame_content_size))
    }
}

/// Decompresses the standard frame at the start of `src`.
pub(super) fn decompress_frame(
    dctx: &mut DContext,
    dst: &mut [u8],
    src: &[u8],
    dict: Dictionary<'_>,
    workspace: &mut [u8],
) -> Result<DecodedFrame> {
    let header = get_frame_header_advanced(src)?;
    if header.frame_type != FrameType::Zstd {
        return Err(ErrorCode::PrefixUnknown);
    }
    if header.window_size > dctx.max_window_size {
        return Err(ErrorCode::FrameParameterWindowTooLarge);
    }
    dctx.reset_entropy();
    let dict_content = match dict {
        Dictionary::Unprepared(dict) => load_dictionary(dctx, dict)?,
        Dictionary::Prepared(dict) => load_prepared_dictionary(dctx, dict),
    };
    if header.dict_id != 0 && dctx.dict_id != header.dict_id {
        return Err(ErrorCode::DictionaryWrong);
    }

    let mut ip = header.header_size as usize;
    let mut op = 0usize;
    loop {
        let (c_size, block) = block::get_cblock_size(&src[ip..])?;
        ip += ZSTD_BLOCKHEADERSIZE;
        let block_size_max = header.block_size_max as usize;
        let known_size = match block.block_type {
            block::BlockType::Raw | block::BlockType::Rle => block.orig_size,
            block::BlockType::Compressed => 0,
        };
        if known_size > block_size_max {
            return Err(ErrorCode::CorruptionDetected);
        }
        let block_src = src.get(ip..ip + c_size).ok_or(ErrorCode::SrcSizeWrong)?;
        ip += c_size;

        op += match block.block_type {
            block::BlockType::Raw => block::copy_raw_block(&mut dst[op..], block_src)?,
            block::BlockType::Rle => {
                block::set_rle_block(&mut dst[op..], block_src[0], block.orig_size)?
            }
            block::BlockType::Compressed => decompress_compressed_block(
                dctx,
                dst,
                op,
                block_src,
                block_size_max,
                dict_content,
                workspace,
            )?,
        };
        if block.last_block {
            break;
        }
    }

    if header.frame_content_size != ZSTD_CONTENTSIZE_UNKNOWN
        && header.frame_content_size != op as u64
    {
        return Err(ErrorCode::CorruptionDetected);
    }
    if header.checksum_flag {
        if src.len() - ip < 4 {
            return Err(ErrorCode::ChecksumWrong);
        }
        let expected = read_le32(&src[ip..])?;
        let actual = xxh64(&dst[..op], 0) as u32;
        if expected != actual {
            return Err(ErrorCode::ChecksumWrong);
        }
        ip += 4;
    }

    Ok(DecodedFrame {
        read: ip,
        written: op,
    })
}

/// Decompresses a compressed block to `dst` at `dst_pos` and returns the number of written bytes.
fn decompress_compressed_block(
    dctx: &mut DContext,
    dst: &mut [u8],
    dst_pos: usize,
    src: &[u8],
    block_size_max: usize,
    dict: &[u8],
    workspace: &mut [u8],
) -> Result<usize> {
    if src.len() > block_size_max {
        return Err(ErrorCode::SrcSizeWrong);
    }
    if workspace.len() < block_size_max {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }
    let dst_capacity = dst.len() - dst_pos;
    let (literals, literals_size) =
        decode_literals(dctx, workspace, src, block_size_max, dst_capacity)?;
    let seq_src = &src[literals_size..];
    let sequence_header = decode_sequence_headers(dctx, seq_src)?;
    if sequence_header.nb_seq == 0 {
        return literals.copy_rest(dst, dst_pos);
    }

    let result = decompress_sequences(
        dctx,
        dst,
        dst_pos,
        block_size_max,
        literals,
        &seq_src[sequence_header.bytes_read..],
        sequence_header.nb_seq,
        dict,
    );
    match result {
        Ok(written) if written > block_size_max => Err(ErrorCode::CorruptionDetected),
        Err(ErrorCode::DstSizeTooSmall) if dst_capacity >= block_size_max => {
            Err(ErrorCode::CorruptionDetected)
        }
        result => result,
    }
}

/// Returns the size of the header of the standard frame at the start of `src`.
fn frame_header_size_internal(src: &[u8]) -> Result<usize> {
    let min_input_size = FRAME_HEADER_SIZE_MIN;
    if src.len() < min_input_size {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let fhd = src[min_input_size - 1];
    let dict_id_size_code = fhd & 3;
    let single_segment = ((fhd >> 5) & 1) != 0;
    let fcs_id = fhd >> 6;
    let dict_id_size = match dict_id_size_code {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        _ => unreachable!(),
    };
    let fcs_size = match fcs_id {
        0 if single_segment => 1,
        0 => 0,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => unreachable!(),
    };
    Ok(min_input_size + usize::from(!single_segment) + dict_id_size + fcs_size)
}

/// Returns the size of the skippable frame at the start of `src`.
fn read_skippable_frame_size(src: &[u8]) -> Result<usize> {
    if src.len() < ZSTD_SKIPPABLEHEADERSIZE {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let magic = read_le32(src)?;
    if !is_skippable(magic) {
        return Err(ErrorCode::PrefixUnknown);
    }
    let size = read_le32(&src[ZSTD_FRAMEIDSIZE..])? as usize;
    ZSTD_SKIPPABLEHEADERSIZE
        .checked_add(size)
        .filter(|&total| total <= src.len())
        .ok_or(ErrorCode::SrcSizeWrong)
}
