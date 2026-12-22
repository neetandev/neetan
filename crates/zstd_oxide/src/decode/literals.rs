use super::{ErrorCode, Result, block, context::DContext, huf, sequence_exec::LiteralSource};
use crate::endian::{read_le16, read_le24, read_le32};

/// Decodes the literals section at the start of `src`.
///
/// The literals must fit into `block_size_max` and `dst_capacity`. RLE and compressed literals use
/// `workspace`. Returns the literals and the size of the section.
pub(super) fn decode_literals<'a>(
    dctx: &mut DContext,
    workspace: &'a mut [u8],
    src: &'a [u8],
    block_size_max: usize,
    dst_capacity: usize,
) -> Result<(LiteralSource<'a>, usize)> {
    if src.len() < block::MIN_CBLOCK_SIZE {
        return Err(ErrorCode::CorruptionDetected);
    }
    let check_size = |lit_size: usize| {
        if lit_size > block_size_max {
            Err(ErrorCode::CorruptionDetected)
        } else if lit_size > dst_capacity {
            Err(ErrorCode::DstSizeTooSmall)
        } else {
            Ok(())
        }
    };

    match block::SymbolEncodingType::from_code(src[0]) {
        block::SymbolEncodingType::Basic => {
            let (header_size, lit_size) = basic_or_rle_literal_size(src)?;
            check_size(lit_size)?;
            let literals = LiteralSource::new(&src[header_size..], lit_size)?;
            Ok((literals, header_size + lit_size))
        }
        block::SymbolEncodingType::Rle => {
            let (header_size, lit_size) = basic_or_rle_literal_size(src)?;
            check_size(lit_size)?;
            let byte = *src.get(header_size).ok_or(ErrorCode::CorruptionDetected)?;
            workspace
                .get_mut(..lit_size)
                .ok_or(ErrorCode::WorkSpaceTooSmall)?
                .fill(byte);
            Ok((LiteralSource::new(workspace, lit_size)?, header_size + 1))
        }
        encoding_type @ (block::SymbolEncodingType::Compressed
        | block::SymbolEncodingType::Repeat) => {
            let repeat = encoding_type == block::SymbolEncodingType::Repeat;
            if src.len() < 5 {
                return Err(ErrorCode::CorruptionDetected);
            }
            if repeat && !dctx.lit_entropy {
                return Err(ErrorCode::DictionaryCorrupted);
            }
            let header = compressed_literal_header(src)?;
            check_size(header.lit_size)?;
            if !header.single_stream && header.lit_size < block::MIN_LITERALS_FOR_4_STREAMS {
                return Err(ErrorCode::LiteralsHeaderWrong);
            }
            let section_size = header.header_size + header.compressed_size;
            let payload = src
                .get(header.header_size..section_size)
                .ok_or(ErrorCode::CorruptionDetected)?;
            decode_huf_literals(
                workspace
                    .get_mut(..header.lit_size)
                    .ok_or(ErrorCode::WorkSpaceTooSmall)?,
                payload,
                header.single_stream,
                repeat,
                dctx.huf_table.get_or_insert_with(huf::DTable::new),
            )?;
            dctx.lit_entropy = true;
            Ok((
                LiteralSource::new(workspace, header.lit_size)?,
                section_size,
            ))
        }
    }
}

/// Header of a compressed literals section.
struct CompressedLiteralHeader {
    single_stream: bool,
    header_size: usize,
    lit_size: usize,
    compressed_size: usize,
}

/// Reads the header of a compressed literals section from at least 5 bytes.
fn compressed_literal_header(src: &[u8]) -> Result<CompressedLiteralHeader> {
    let bits = u64::from(read_le32(src)?) | u64::from(src[4]) << 32;
    let size_format = (bits >> 2) & 3;
    let (header_size, size_bits) = match size_format {
        0 | 1 => (3, 10),
        2 => (4, 14),
        _ => (5, 18),
    };
    let mask = (1u64 << size_bits) - 1;
    Ok(CompressedLiteralHeader {
        single_stream: size_format == 0,
        header_size,
        lit_size: ((bits >> 4) & mask) as usize,
        compressed_size: ((bits >> (4 + size_bits)) & mask) as usize,
    })
}

/// Decompresses Huffman coded literals to `dst`.
fn decode_huf_literals(
    dst: &mut [u8],
    payload: &[u8],
    single_stream: bool,
    repeat: bool,
    huf_table: &mut huf::DTable,
) -> Result<()> {
    if single_stream {
        if repeat {
            huf::decompress1x_using_dtable(dst, payload, huf_table)?;
        } else {
            let h_size = huf::read_dtable_into(huf_table, payload, dst.len(), payload.len())?;
            if h_size >= payload.len() {
                return Err(ErrorCode::SrcSizeWrong);
            }
            huf::decompress1x_using_dtable(dst, &payload[h_size..], huf_table)?;
        }
    } else if repeat {
        huf::decompress4x_using_dtable(dst, payload, huf_table)?;
    } else {
        let h_size = huf::read_dtable_into(huf_table, payload, dst.len(), payload.len())?;
        if h_size >= payload.len() {
            return Err(ErrorCode::SrcSizeWrong);
        }
        huf::decompress4x_using_dtable(dst, &payload[h_size..], huf_table)?;
    }
    Ok(())
}

/// Returns the size of the header and the number of raw or RLE literals.
fn basic_or_rle_literal_size(src: &[u8]) -> Result<(usize, usize)> {
    let lhl_code = (src[0] >> 2) & 3;
    match lhl_code {
        0 | 2 => Ok((1, usize::from(src[0] >> 3))),
        1 => Ok((2, usize::from(read_le16(src)? >> 4))),
        3 => {
            if src.len() < 3 {
                return Err(ErrorCode::CorruptionDetected);
            }
            Ok((3, (read_le24(src) >> 4) as usize))
        }
        _ => unreachable!(),
    }
}
