//! Changes of encoded states.

/// Overwrites `value` at `distance` bytes after the start of the only `pattern` in `encoded`.
///
/// Panics when `encoded` holds the pattern never or more than once, or when the value ends outside of
/// `encoded`.
pub fn overwrite_after(encoded: &mut [u8], pattern: &[u8], distance: usize, value: &[u8]) {
    let mut starts = encoded
        .windows(pattern.len())
        .enumerate()
        .filter(|(_, window)| *window == pattern)
        .map(|(start, _)| start);
    let start = starts.next().expect("the pattern is missing");
    assert!(starts.next().is_none(), "the pattern is not unique");
    let target = start + distance;
    encoded[target..target + value.len()].copy_from_slice(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_replaces_the_bytes_after_the_pattern() {
        let mut encoded = [1, 2, 3, 4, 5, 6];
        overwrite_after(&mut encoded, &[2, 3], 2, &[0, 9]);
        assert_eq!(encoded, [1, 2, 3, 0, 9, 6]);
    }

    #[test]
    #[should_panic(expected = "the pattern is not unique")]
    fn repeated_pattern_panics() {
        overwrite_after(&mut [1, 2, 1, 2], &[1, 2], 0, &[0]);
    }
}
