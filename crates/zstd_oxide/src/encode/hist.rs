use crate::{ErrorCode, Result};

/// Number of elements in the workspace of the parallel count.
pub(super) const HIST_WKSP_SIZE_U32: usize = 1024;
/// Smallest source size for the parallel count.
const HIST_FAST_THRESHOLD: usize = 1500;
/// Largest symbol.
const MAX_SYMBOL_VALUE: usize = 255;

/// Whether the count checks for symbols above the maximum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CheckInput {
    TrustInput,
    CheckMaxSymbolValue,
}

/// Counts the symbols, updates the largest symbol and returns the largest count.
pub(super) fn count_simple(
    count: &mut [u32],
    max_symbol_value: &mut u32,
    src: &[u8],
) -> Result<usize> {
    let max_sv = *max_symbol_value as usize;
    if max_sv > MAX_SYMBOL_VALUE || count.len() <= max_sv {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }

    count[..=max_sv].fill(0);
    if src.is_empty() {
        *max_symbol_value = 0;
        return Ok(0);
    }

    for &symbol in src {
        debug_assert!(usize::from(symbol) <= max_sv);
        if usize::from(symbol) > max_sv {
            return Err(ErrorCode::MaxSymbolValueTooSmall);
        }
        count[usize::from(symbol)] += 1;
    }

    let mut max_symbol = max_sv;
    while max_symbol > 0 && count[max_symbol] == 0 {
        max_symbol -= 1;
    }
    *max_symbol_value = max_symbol as u32;

    let mut largest_count = 0usize;
    for &value in &count[..=max_symbol] {
        largest_count = largest_count.max(value as usize);
    }
    Ok(largest_count)
}

/// Counts symbols that are known to be at or below `max_symbol_value`.
pub(super) fn count_fast_wksp(
    count: &mut [u32],
    max_symbol_value: &mut u32,
    src: &[u8],
    workspace: &mut [u32],
) -> Result<usize> {
    if src.len() < HIST_FAST_THRESHOLD {
        return count_simple(count, max_symbol_value, src);
    }
    count_parallel_wksp(
        count,
        max_symbol_value,
        src,
        CheckInput::TrustInput,
        workspace,
    )
}

/// Counts symbols and rejects those above `max_symbol_value`.
pub(super) fn count_wksp(
    count: &mut [u32],
    max_symbol_value: &mut u32,
    src: &[u8],
    workspace: &mut [u32],
) -> Result<usize> {
    if *max_symbol_value < MAX_SYMBOL_VALUE as u32 {
        return count_parallel_wksp(
            count,
            max_symbol_value,
            src,
            CheckInput::CheckMaxSymbolValue,
            workspace,
        );
    }
    *max_symbol_value = MAX_SYMBOL_VALUE as u32;
    count_fast_wksp(count, max_symbol_value, src, workspace)
}

/// Counts the symbols in four tables.
fn count_parallel_wksp(
    count: &mut [u32],
    max_symbol_value: &mut u32,
    src: &[u8],
    check: CheckInput,
    workspace: &mut [u32],
) -> Result<usize> {
    let count_size = *max_symbol_value as usize + 1;
    if *max_symbol_value as usize > MAX_SYMBOL_VALUE || count.len() < count_size {
        return Err(ErrorCode::MaxSymbolValueTooLarge);
    }
    if workspace.len() < HIST_WKSP_SIZE_U32 {
        return Err(ErrorCode::WorkSpaceTooSmall);
    }

    if src.is_empty() {
        count[..count_size].fill(0);
        *max_symbol_value = 0;
        return Ok(0);
    }

    let (counting1, rest) = workspace.split_at_mut(256);
    let (counting2, rest) = rest.split_at_mut(256);
    let (counting3, rest) = rest.split_at_mut(256);
    let counting4 = &mut rest[..256];
    counting1.fill(0);
    counting2.fill(0);
    counting3.fill(0);
    counting4.fill(0);

    let mut ip = 0usize;
    while src.len().saturating_sub(ip) >= 16 {
        let chunk = &src[ip..ip + 16];
        counting1[usize::from(chunk[0])] += 1;
        counting2[usize::from(chunk[1])] += 1;
        counting3[usize::from(chunk[2])] += 1;
        counting4[usize::from(chunk[3])] += 1;
        counting1[usize::from(chunk[4])] += 1;
        counting2[usize::from(chunk[5])] += 1;
        counting3[usize::from(chunk[6])] += 1;
        counting4[usize::from(chunk[7])] += 1;
        counting1[usize::from(chunk[8])] += 1;
        counting2[usize::from(chunk[9])] += 1;
        counting3[usize::from(chunk[10])] += 1;
        counting4[usize::from(chunk[11])] += 1;
        counting1[usize::from(chunk[12])] += 1;
        counting2[usize::from(chunk[13])] += 1;
        counting3[usize::from(chunk[14])] += 1;
        counting4[usize::from(chunk[15])] += 1;
        ip += 16;
    }

    for &symbol in &src[ip..] {
        counting1[usize::from(symbol)] += 1;
    }

    let mut largest_count = 0usize;
    for symbol in 0..=MAX_SYMBOL_VALUE {
        counting1[symbol] += counting2[symbol] + counting3[symbol] + counting4[symbol];
        largest_count = largest_count.max(counting1[symbol] as usize);
    }

    let mut max_symbol = MAX_SYMBOL_VALUE;
    while max_symbol > 0 && counting1[max_symbol] == 0 {
        max_symbol -= 1;
    }
    if check == CheckInput::CheckMaxSymbolValue && max_symbol >= count_size {
        return Err(ErrorCode::MaxSymbolValueTooSmall);
    }
    *max_symbol_value = max_symbol as u32;
    count[..count_size].copy_from_slice(&counting1[..count_size]);
    Ok(largest_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_simple_tracks_largest_and_max_symbol() {
        let mut count = [0u32; 256];
        let mut max_symbol = 255;

        let largest = count_simple(&mut count, &mut max_symbol, b"banana").unwrap();

        assert_eq!(largest, 3);
        assert_eq!(max_symbol, b'n' as u32);
        assert_eq!(count[usize::from(b'a')], 3);
        assert_eq!(count[usize::from(b'b')], 1);
        assert_eq!(count[usize::from(b'n')], 2);
    }

    #[test]
    fn count_wksp_rejects_symbols_above_checked_max() {
        let mut count = [0u32; 4];
        let mut workspace = [0u32; HIST_WKSP_SIZE_U32];
        let mut max_symbol = 3;

        let err = count_wksp(&mut count, &mut max_symbol, &[0, 4], &mut workspace).unwrap_err();

        assert_eq!(err, ErrorCode::MaxSymbolValueTooSmall);
    }

    #[test]
    fn count_fast_wksp_matches_simple_for_large_input() {
        let mut src = [0u8; 2048];
        for (idx, byte) in src.iter_mut().enumerate() {
            *byte = (idx % 251) as u8;
        }
        let mut simple_count = [0u32; 256];
        let mut fast_count = [0u32; 256];
        let mut simple_max = 255;
        let mut fast_max = 255;
        let mut workspace = [0u32; HIST_WKSP_SIZE_U32];

        let simple = count_simple(&mut simple_count, &mut simple_max, &src).unwrap();
        let fast = count_fast_wksp(&mut fast_count, &mut fast_max, &src, &mut workspace).unwrap();

        assert_eq!(fast, simple);
        assert_eq!(fast_max, simple_max);
        assert_eq!(fast_count, simple_count);
    }

    #[test]
    fn empty_input_resets_max_symbol() {
        let mut count = [1u32; 256];
        let mut max_symbol = 255;

        let largest = count_simple(&mut count, &mut max_symbol, b"").unwrap();

        assert_eq!(largest, 0);
        assert_eq!(max_symbol, 0);
        assert_eq!(count[0], 0);
    }
}
