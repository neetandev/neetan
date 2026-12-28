//! Settings block of the system setup menu in the PC-9821 ITF ROM.
//!
//! The block takes 16 bytes of a battery-backed store. Bytes 1 to 7 hold the settings, bytes 8 and
//! 9 the signature AAh, 55h and byte 10 the checksum. Bytes 1 to 10 add up to zero. The ITF ROM
//! checks the signature and the checksum at every start and asks for the setup menu when one of
//! them is wrong.

/// Size of the settings block in bytes.
pub const SETTINGS_SIZE: usize = 16;

/// DIP switch 1. A set bit selects the setting that port 841Eh names with a set bit.
const DIP_SWITCH_1_OFFSET: usize = 1;
/// Hard disk sector size in DIP switch 1. A set bit selects 512 bytes, a clear bit 256 bytes.
const DIP_SWITCH_1_SECTOR_SIZE_512: u8 = 0x40;
/// DIP switch 2. A set bit is a switch in the ON position.
const DIP_SWITCH_2_OFFSET: usize = 2;
/// Checksum of the settings and the signature.
const CHECKSUM_OFFSET: usize = 10;

/// Stores the value that port 31h returns for DIP switch 2.
pub fn set_dip_switch_2(settings: &mut [u8], port_value: u8) {
    settings[DIP_SWITCH_2_OFFSET] = !port_value;
    update_checksum(settings);
}

/// Selects hard disk sectors of 512 bytes or 256 bytes.
pub fn set_hard_disk_sector_size_512(settings: &mut [u8], enabled: bool) {
    if enabled {
        settings[DIP_SWITCH_1_OFFSET] |= DIP_SWITCH_1_SECTOR_SIZE_512;
    } else {
        settings[DIP_SWITCH_1_OFFSET] &= !DIP_SWITCH_1_SECTOR_SIZE_512;
    }
    update_checksum(settings);
}

/// Returns the 8-bit sum of the settings, the signature and the checksum.
pub fn checksum(settings: &[u8]) -> u8 {
    settings[DIP_SWITCH_1_OFFSET..=CHECKSUM_OFFSET]
        .iter()
        .fold(0, |sum, value| sum.wrapping_add(*value))
}

/// Sets the checksum byte to the value that brings the sum to zero.
fn update_checksum(settings: &mut [u8]) {
    settings[CHECKSUM_OFFSET] = 0;
    settings[CHECKSUM_OFFSET] = checksum(settings).wrapping_neg();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_change_of_a_setting_keeps_the_sum_at_zero() {
        let mut settings = [0u8; SETTINGS_SIZE];
        settings[8..10].copy_from_slice(&[0xAA, 0x55]);
        set_dip_switch_2(&mut settings, 0xE3);
        assert_eq!(settings[2], 0x1C);
        assert_eq!(checksum(&settings), 0);
        set_hard_disk_sector_size_512(&mut settings, true);
        assert_eq!(settings[1], 0x40);
        assert_eq!(checksum(&settings), 0);
        set_hard_disk_sector_size_512(&mut settings, false);
        assert_eq!(settings[1], 0x00);
        assert_eq!(checksum(&settings), 0);
    }
}
