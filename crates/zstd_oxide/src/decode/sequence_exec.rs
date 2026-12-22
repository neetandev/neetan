use super::{ErrorCode, Result, WILDCOPY_OVERLENGTH, WILDCOPY_VECLEN, sequence_state::Sequence};
use crate::endian::load_le64;

/// Smallest multiple of each offset that is at least 8.
const WIDE_OFFSETS: [usize; 8] = [8, 8, 8, 9, 8, 10, 12, 14];
/// Factors that repeat the low bytes of a word, as many as the index, over the whole word.
const PATTERN_FACTORS: [u64; 8] = [
    0,
    0x0101_0101_0101_0101,
    0x0001_0001_0001_0001,
    0x0001_0000_0100_0001,
    0x0000_0001_0000_0001,
    0x0000_0100_0000_0001,
    0x0001_0000_0000_0001,
    0x0100_0000_0000_0001,
];

/// The literals of a block that the sequences have not used yet.
pub(super) struct LiteralSource<'a> {
    /// The literals and, when possible, `WILDCOPY_OVERLENGTH` further bytes of any content.
    bytes: &'a [u8],
    position: usize,
    end: usize,
    /// Copies that end before this position can read `WILDCOPY_OVERLENGTH` bytes more.
    wild_limit: usize,
}

impl<'a> LiteralSource<'a> {
    /// Uses the first `length` bytes of `bytes`.
    pub(super) fn new(bytes: &'a [u8], length: usize) -> Result<Self> {
        if length > bytes.len() {
            return Err(ErrorCode::CorruptionDetected);
        }
        Ok(Self {
            bytes,
            position: 0,
            end: length,
            wild_limit: (length + 1).min((bytes.len() + 1).saturating_sub(WILDCOPY_OVERLENGTH)),
        })
    }

    /// Copies all remaining literals to `output` at `op` and returns their number.
    pub(super) fn copy_rest(self, output: &mut [u8], op: usize) -> Result<usize> {
        let rest = &self.bytes[self.position..self.end];
        output
            .get_mut(op..op + rest.len())
            .ok_or(ErrorCode::DstSizeTooSmall)?
            .copy_from_slice(rest);
        Ok(rest.len())
    }
}

/// Copies `LANE` bytes at `position`.
#[inline(always)]
fn copy_from<const LANE: usize>(target: &mut [u8], source: &[u8], position: usize) {
    target[position..position + LANE].copy_from_slice(&source[position..position + LANE]);
}

/// Executes `sequence` at `op` and returns the number of written bytes.
#[inline(always)]
pub(super) fn execute_sequence(
    output: &mut [u8],
    op: usize,
    sequence: Sequence,
    literals: &mut LiteralSource<'_>,
    dictionary: &[u8],
) -> Result<usize> {
    let Sequence {
        lit_length,
        match_length,
        offset,
    } = sequence;
    let literal_end = literals.position + lit_length;
    let match_start = op + lit_length;
    let match_end = match_start + match_length;
    if literal_end >= literals.wild_limit
        || match_end + WILDCOPY_OVERLENGTH > output.len()
        || offset > match_start
        || offset == 0
    {
        return execute_sequence_exact(output, op, sequence, literals, dictionary);
    }

    let source = &literals.bytes[literals.position..];
    let target = &mut output[op..];
    copy_from::<16>(target, source, 0);
    let mut position = 16;
    while position < lit_length {
        copy_from::<32>(target, source, position);
        position += 32;
    }
    literals.position = literal_end;

    let window = &mut output[match_start - offset..match_end + WILDCOPY_OVERLENGTH];
    if offset >= WILDCOPY_VECLEN {
        window.copy_within(..16, offset);
        let mut from = 16;
        while from < match_length {
            window.copy_within(from..from + 16, from + offset);
            window.copy_within(from + 16..from + 32, from + 16 + offset);
            from += 32;
        }
    } else {
        copy_overlapping_match(window, offset, match_length);
    }
    Ok(lit_length + match_length)
}

/// Repeats the first `offset` bytes of `window` over the `length` bytes after them.
///
/// Writes up to seven bytes more.
#[inline(always)]
fn copy_overlapping_match(window: &mut [u8], offset: usize, length: usize) {
    let mut from = 0;
    let mut distance = offset;
    if offset < 8 {
        let pattern = load_le64(window, 0) & (u64::MAX >> (64 - 8 * offset));
        let repeated = pattern.wrapping_mul(PATTERN_FACTORS[offset]);
        window[offset..offset + 8].copy_from_slice(&repeated.to_le_bytes());
        distance = WIDE_OFFSETS[offset];
        from = 8 + offset - distance;
    }
    let end = offset + length;
    while from + distance < end {
        window.copy_within(from..from + 8, from + distance);
        from += 8;
    }
}

/// Executes `sequence` without a write or a read past its bytes.
#[cold]
#[inline(never)]
fn execute_sequence_exact(
    output: &mut [u8],
    op: usize,
    sequence: Sequence,
    literals: &mut LiteralSource<'_>,
    dictionary: &[u8],
) -> Result<usize> {
    let length = sequence.lit_length + sequence.match_length;
    if length > output.len().saturating_sub(op) {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    if sequence.lit_length > literals.end - literals.position {
        return Err(ErrorCode::CorruptionDetected);
    }
    let match_start = op + sequence.lit_length;
    let literal_end = literals.position + sequence.lit_length;
    output[op..match_start].copy_from_slice(&literals.bytes[literals.position..literal_end]);
    literals.position = literal_end;
    copy_match(
        output,
        match_start,
        sequence.offset,
        sequence.match_length,
        dictionary,
    )?;
    Ok(length)
}

/// Copies `length` bytes at `offset` before `op`, where `dictionary` precedes the output.
pub(super) fn copy_match(
    output: &mut [u8],
    mut op: usize,
    offset: usize,
    mut length: usize,
    dictionary: &[u8],
) -> Result<()> {
    if offset == 0 {
        return Err(ErrorCode::CorruptionDetected);
    }
    if offset > op {
        let dictionary_start = dictionary
            .len()
            .checked_sub(offset - op)
            .ok_or(ErrorCode::CorruptionDetected)?;
        let source = &dictionary[dictionary_start..];
        let source = &source[..length.min(source.len())];
        output[op..op + source.len()].copy_from_slice(source);
        op += source.len();
        length -= source.len();
    }
    while length > 0 {
        let count = length.min(offset);
        output.copy_within(op - offset..op - offset + count, op);
        op += count;
        length -= count;
    }
    Ok(())
}
