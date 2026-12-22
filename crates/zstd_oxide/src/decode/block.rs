use super::{ErrorCode, Result};
use crate::endian::{read_le16, read_le24};

/// Smallest size of a compressed block.
pub(crate) const MIN_CBLOCK_SIZE: usize = 2;
/// Smallest size of a sequences section.
pub(crate) const MIN_SEQUENCES_SIZE: usize = 1;
/// Smallest number of literals in four streams.
pub(crate) const MIN_LITERALS_FOR_4_STREAMS: usize = 6;
/// Smallest number of sequences with a header of three bytes.
pub(crate) const LONG_NB_SEQ: usize = 0x7F00;

/// Type of a block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BlockType {
    Raw,
    Rle,
    Compressed,
}

/// Fields of a block header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BlockProperties {
    pub(super) last_block: bool,
    pub(super) block_type: BlockType,
    pub(super) orig_size: usize,
}

/// Encoding of the literals or of a sequence code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SymbolEncodingType {
    Basic,
    Rle,
    Compressed,
    Repeat,
}

impl SymbolEncodingType {
    /// Returns the type of the two low bits of `code`.
    pub(crate) const fn from_code(code: u8) -> Self {
        match code & 3 {
            0 => Self::Basic,
            1 => Self::Rle,
            2 => Self::Compressed,
            _ => Self::Repeat,
        }
    }
}

/// Header of a sequences section.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SequenceHeader {
    pub(crate) nb_seq: usize,
    pub(crate) bytes_read: usize,
}

/// Reads the number of sequences.
pub(crate) fn decode_sequence_count(src: &[u8]) -> Result<SequenceHeader> {
    if src.len() < MIN_SEQUENCES_SIZE {
        return Err(ErrorCode::SrcSizeWrong);
    }

    let mut ip = 1usize;
    let mut nb_seq = usize::from(src[0]);
    if nb_seq > 0x7F {
        if nb_seq == 0xFF {
            if src.len() < ip + 2 {
                return Err(ErrorCode::SrcSizeWrong);
            }
            nb_seq = usize::from(read_le16(&src[ip..])?) + LONG_NB_SEQ;
            ip += 2;
        } else {
            if src.len() <= ip {
                return Err(ErrorCode::SrcSizeWrong);
            }
            nb_seq = ((nb_seq - 0x80) << 8) + usize::from(src[ip]);
            ip += 1;
        }
    }

    if nb_seq == 0 && ip != src.len() {
        return Err(ErrorCode::CorruptionDetected);
    }

    Ok(SequenceHeader {
        nb_seq,
        bytes_read: ip,
    })
}

/// Reads a block header and returns the size of the block content behind it.
pub(super) fn get_cblock_size(src: &[u8]) -> Result<(usize, BlockProperties)> {
    if src.len() < crate::frame::ZSTD_BLOCKHEADERSIZE {
        return Err(ErrorCode::SrcSizeWrong);
    }
    let header = read_le24(src);
    let c_size = (header >> 3) as usize;
    let block_type = match (header >> 1) & 3 {
        0 => BlockType::Raw,
        1 => BlockType::Rle,
        2 => BlockType::Compressed,
        _ => return Err(ErrorCode::CorruptionDetected),
    };
    let block = BlockProperties {
        last_block: (header & 1) != 0,
        block_type,
        orig_size: c_size,
    };
    let content_size = if block_type == BlockType::Rle {
        1
    } else {
        c_size
    };
    Ok((content_size, block))
}

/// Copies the content of a raw block.
pub(super) fn copy_raw_block(dst: &mut [u8], src: &[u8]) -> Result<usize> {
    if src.len() > dst.len() {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Writes the content of an RLE block.
pub(super) fn set_rle_block(dst: &mut [u8], byte: u8, regen_size: usize) -> Result<usize> {
    if regen_size > dst.len() {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[..regen_size].fill(byte);
    Ok(regen_size)
}
