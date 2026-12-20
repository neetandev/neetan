//! Memory switches of the PC-88VA in the battery-backed memory.
//!
//! The setup menu of the ROM edits eight switch bytes. The ROM accepts them when
//! the signature and the checksum behind them are valid.

use common::LineCount;

/// Offset of the first switch byte in the battery-backed memory.
const SWITCH_OFFSET: usize = 0x1FC0;
/// Number of switch bytes that the checksum covers.
const SWITCH_COUNT: usize = 8;
/// Offset of the switch byte with the line count.
const LINE_COUNT_OFFSET: usize = 0x1FC2;
/// Line count bit: set for 20 text lines, clear for 25.
const LINE_COUNT_20: u8 = 0x08;
/// Offset of the signature.
const SIGNATURE_OFFSET: usize = 0x1FC8;
/// Offset of the checksum, the byte sum of the switch bytes.
const CHECKSUM_OFFSET: usize = 0x1FCD;

/// Factory settings of the switch bytes.
const FACTORY_SWITCHES: [u8; SWITCH_COUNT] = [0x00, 0x00, 0xDB, 0x02, 0x63, 0x04, 0xF9, 0x00];
/// Signature of initialized memory switches and the two bytes behind it.
const SIGNATURE: [u8; 5] = [0x4B, 0x5A, 0x4D, 0xFF, 0xFF];

/// Writes the factory settings into the battery-backed memory.
pub(crate) fn write_factory_settings(backup: &mut [u8]) {
    backup[SWITCH_OFFSET..SWITCH_OFFSET + SWITCH_COUNT].copy_from_slice(&FACTORY_SWITCHES);
    backup[SIGNATURE_OFFSET..SIGNATURE_OFFSET + SIGNATURE.len()].copy_from_slice(&SIGNATURE);
    update_checksum(backup);
}

/// Sets the number of text lines at power-on.
pub(crate) fn set_line_count(backup: &mut [u8], line_count: LineCount) {
    match line_count {
        LineCount::Lines20 => backup[LINE_COUNT_OFFSET] |= LINE_COUNT_20,
        LineCount::Lines25 => backup[LINE_COUNT_OFFSET] &= !LINE_COUNT_20,
    }
    update_checksum(backup);
}

/// Writes the byte sum of the switch bytes into the checksum.
fn update_checksum(backup: &mut [u8]) {
    backup[CHECKSUM_OFFSET] = backup[SWITCH_OFFSET..SWITCH_OFFSET + SWITCH_COUNT]
        .iter()
        .fold(0, |sum: u8, value| sum.wrapping_add(*value));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies the switch byte and the checksum that the setup menu writes for
    /// both line counts.
    #[test]
    fn line_count_matches_the_bytes_of_the_setup_menu() {
        let mut backup = vec![0; 0x4000];
        write_factory_settings(&mut backup);
        assert_eq!(backup[LINE_COUNT_OFFSET], 0xDB);
        assert_eq!(backup[CHECKSUM_OFFSET], 0x3D);

        set_line_count(&mut backup, LineCount::Lines25);
        assert_eq!(backup[LINE_COUNT_OFFSET], 0xD3);
        assert_eq!(backup[CHECKSUM_OFFSET], 0x35);

        set_line_count(&mut backup, LineCount::Lines20);
        assert_eq!(backup[LINE_COUNT_OFFSET], 0xDB);
        assert_eq!(backup[CHECKSUM_OFFSET], 0x3D);
    }
}
