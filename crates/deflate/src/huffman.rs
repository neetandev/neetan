//! Length limited Huffman codes.
//!
//! The Huffman algorithm computes the optimal code lengths. When a code exceeds the limit, the
//! package merge algorithm of Larmore and Hirschberg computes the optimal lengths under it. The
//! codes are canonical and have reversed bits for a writer that starts with the least significant
//! bit.

use crate::format::{LITERAL_LENGTH_SYMBOL_COUNT, MAXIMUM_CODE_LENGTH};

/// Largest number of items of a merge step: all symbols and one package for each two items.
const MAXIMUM_ITEM_COUNT: usize = 2 * LITERAL_LENGTH_SYMBOL_COUNT;

/// Position of the count in a sort key. The symbol is below it.
const COUNT_SHIFT: u32 = 16;

/// Computes the optimal code lengths of at most `limit` bits for symbol counts.
///
/// A symbol with the count 0 gets the length 0. A single used symbol gets the length 1.
pub(crate) fn compute_code_lengths(counts: &[u32], limit: usize, code_lengths: &mut [u8]) {
    code_lengths.fill(0);
    let mut sorted = [0u64; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut used = 0;
    for (symbol, &count) in counts.iter().enumerate() {
        if count != 0 {
            sorted[used] = u64::from(count) << COUNT_SHIFT | symbol as u64;
            used += 1;
        }
    }
    let sorted = &mut sorted[..used];
    if let [entry] = sorted {
        code_lengths[*entry as u16 as usize] = 1;
    }
    if used < 2 {
        return;
    }
    sorted.sort_unstable();

    let mut depths = [0u8; LITERAL_LENGTH_SYMBOL_COUNT];
    let depths = &mut depths[..used];
    if !compute_huffman_depths(sorted, limit, depths) {
        merge_packages(sorted, limit, depths);
    }
    for (entry, &depth) in sorted.iter().zip(&*depths) {
        code_lengths[*entry as u16 as usize] = depth;
    }
}

/// Computes the code lengths of the Huffman code of at least two symbols with rising weights.
/// Returns false when a code is longer than `limit`.
fn compute_huffman_depths(sorted: &[u64], limit: usize, depths: &mut [u8]) -> bool {
    // The weights of the inner nodes rise as well. The next node joins the two smallest items
    // among the symbols and the nodes without a parent.
    let node_count = sorted.len() - 1;
    let mut weights = [u64::MAX; LITERAL_LENGTH_SYMBOL_COUNT + 1];
    let mut node_parents = [0u16; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut symbol_parents = [0u16; LITERAL_LENGTH_SYMBOL_COUNT];
    let mut symbol = 0;
    let mut child = 0;
    for node in 0..node_count {
        let mut sum = 0;
        for _ in 0..2 {
            let weight = sorted
                .get(symbol)
                .map_or(u64::MAX, |entry| entry >> COUNT_SHIFT);
            if weight <= weights[child] {
                symbol_parents[symbol] = node as u16;
                symbol += 1;
                sum += weight;
            } else {
                sum += weights[child];
                node_parents[child] = node as u16;
                child += 1;
            }
        }
        weights[node] = sum;
    }

    // The last node is the root. A parent has a higher index than its children.
    let mut node_depths = [0u16; LITERAL_LENGTH_SYMBOL_COUNT];
    for node in (0..node_count - 1).rev() {
        node_depths[node] = node_depths[usize::from(node_parents[node])] + 1;
    }
    for (depth, &parent) in depths.iter_mut().zip(&symbol_parents) {
        *depth = (node_depths[usize::from(parent)] + 1).min(255) as u8;
    }
    usize::from(depths[0]) <= limit
}

/// Computes the optimal code lengths of at most `limit` bits for symbols with rising weights.
fn merge_packages(sorted: &[u64], limit: usize, depths: &mut [u8]) {
    // Each step merges the symbols with packages of two items of the step before. The table holds
    // the number of symbols among the first items of each step.
    let used = sorted.len();
    let mut symbols_before = [[0u16; MAXIMUM_ITEM_COUNT + 1]; MAXIMUM_CODE_LENGTH];
    let mut items = [0u64; MAXIMUM_ITEM_COUNT];
    let mut item_count = 0;
    for symbols_before in &mut symbols_before[..limit] {
        let mut merged = [0u64; MAXIMUM_ITEM_COUNT];
        let mut merged_count = 0;
        let mut symbol_count = 0;
        let mut packages = items[..item_count]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[left, right]| left + right)
            .peekable();
        while symbol_count < used || packages.peek().is_some() {
            let weight = sorted.get(symbol_count).map(|entry| entry >> COUNT_SHIFT);
            merged[merged_count] =
                match packages.next_if(|&package| weight.is_none_or(|weight| package < weight)) {
                    Some(package) => package,
                    None => {
                        symbol_count += 1;
                        weight.unwrap_or_default()
                    }
                };
            merged_count += 1;
            symbols_before[merged_count] = symbol_count as u16;
        }
        items = merged;
        item_count = merged_count;
    }

    // Each selection of a symbol adds one bit to its code.
    depths.fill(0);
    let mut selected = 2 * used - 2;
    for symbols_before in symbols_before[..limit].iter().rev() {
        let symbol_count = usize::from(symbols_before[selected]);
        for depth in &mut depths[..symbol_count] {
            *depth += 1;
        }
        selected = 2 * (selected - symbol_count);
    }
}

/// Computes the canonical codes of code lengths, with the first bit of a code in bit 0.
pub(crate) fn assign_codes(code_lengths: &[u8], codes: &mut [u16]) {
    let mut counts = [0u16; MAXIMUM_CODE_LENGTH + 1];
    for &length in code_lengths {
        counts[usize::from(length)] += 1;
    }
    counts[0] = 0;
    let mut next_codes = [0u16; MAXIMUM_CODE_LENGTH + 1];
    for length in 1..=MAXIMUM_CODE_LENGTH {
        next_codes[length] = (next_codes[length - 1] + counts[length - 1]) << 1;
    }
    for (code, &length) in codes.iter_mut().zip(code_lengths) {
        if length != 0 {
            let next_code = &mut next_codes[usize::from(length)];
            *code = next_code.reverse_bits() >> (16 - length);
            *next_code = next_code.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_data::Random;

    fn code_lengths_of(counts: &[u32], limit: usize) -> Vec<u8> {
        let mut code_lengths = vec![9; counts.len()];
        compute_code_lengths(counts, limit, &mut code_lengths);
        code_lengths
    }

    fn weight_of(counts: &[u32], code_lengths: &[u8]) -> u64 {
        counts
            .iter()
            .zip(code_lengths)
            .map(|(&count, &length)| u64::from(count) * u64::from(length))
            .sum()
    }

    /// Checks a code of at least two used symbols.
    fn check(counts: &[u32], limit: usize) -> Vec<u8> {
        let code_lengths = code_lengths_of(counts, limit);
        let mut kraft_sum = 0;
        for (&count, &length) in counts.iter().zip(&code_lengths) {
            assert_eq!(count == 0, length == 0);
            assert!(usize::from(length) <= limit);
            if length != 0 {
                kraft_sum += 1u32 << (limit - usize::from(length));
            }
        }
        assert_eq!(kraft_sum, 1 << limit);
        code_lengths
    }

    /// Returns the weight of an unlimited Huffman code.
    fn huffman_weight(counts: &[u32]) -> u64 {
        let mut weights: Vec<u64> = counts
            .iter()
            .filter(|&&count| count != 0)
            .map(|&count| u64::from(count))
            .collect();
        let mut total = 0;
        while weights.len() > 1 {
            weights.sort_unstable_by(|left, right| right.cmp(left));
            let sum = weights.pop().unwrap() + weights.pop().unwrap();
            total += sum;
            weights.push(sum);
        }
        total
    }

    #[test]
    fn no_symbol_and_one_symbol() {
        assert_eq!(code_lengths_of(&[0; 30], 15), [0; 30]);
        let mut counts = [0; 30];
        counts[7] = 1000;
        let mut expected = [0; 30];
        expected[7] = 1;
        assert_eq!(code_lengths_of(&counts, 15), expected);
    }

    #[test]
    fn code_is_optimal_without_a_limit() {
        let mut random = Random::new(3);
        for symbol_count in [2, 3, 19, 30, 286, 288] {
            for range in [2, 10, 1000] {
                let counts: Vec<u32> = (0..symbol_count)
                    .map(|_| 1 + random.below(range) as u32)
                    .collect();
                let code_lengths = check(&counts, 15);
                assert_eq!(weight_of(&counts, &code_lengths), huffman_weight(&counts));
            }
        }
    }

    #[test]
    fn skewed_counts_keep_the_limit() {
        let mut counts = vec![1u32, 1];
        while counts.len() < 40 {
            counts.push(counts[counts.len() - 1] + counts[counts.len() - 2]);
        }
        let code_lengths = check(&counts, 15);
        assert_eq!(code_lengths.iter().max(), Some(&15));
        let code_lengths = check(&counts[..19], 7);
        assert_eq!(code_lengths.iter().max(), Some(&7));
        let mut counts = [1; 288];
        counts[5] = u32::MAX;
        check(&counts, 15);
        check(&counts, 9);
    }

    #[test]
    fn limited_code_is_optimal() {
        // All complete codes of five symbols with at most three bits.
        let shapes = [[2, 2, 2, 3, 3], [1, 3, 3, 3, 3]];
        let mut random = Random::new(4);
        for _ in 0..500 {
            let mut counts: Vec<u32> = (0..5).map(|_| 1 << random.below(9)).collect();
            let weight = weight_of(&counts, &check(&counts, 3));
            counts.sort_unstable_by(|left, right| right.cmp(left));
            let best = shapes.iter().map(|shape| weight_of(&counts, shape)).min();
            assert_eq!(Some(weight), best, "{counts:?}");
        }
    }

    #[test]
    fn canonical_codes_have_reversed_bits() {
        let mut codes = [0; 8];
        assign_codes(&[3, 3, 3, 3, 3, 2, 4, 4], &mut codes);
        assert_eq!(
            codes,
            [0b010, 0b110, 0b001, 0b101, 0b011, 0b00, 0b0111, 0b1111]
        );
        let mut codes = [7; 3];
        assign_codes(&[0, 1, 0], &mut codes);
        assert_eq!(codes, [7, 0, 7]);
    }
}
