//! Subchannel data in the layout of a CloneCD SUB file: 96 bytes per sector, the channels P to W
//! one after the other with 12 bytes each.

/// Bytes of subchannel data per sector: the eight channels P to W.
pub(super) const SUBCHANNEL_BYTES_PER_SECTOR: usize = 96;

/// Bytes of one subchannel per sector.
const SUBCHANNEL_CHANNEL_BYTES: usize = 12;

/// Offset of the Q channel within the subchannel data of a sector.
const SUBCHANNEL_Q_OFFSET: usize = 12;

/// ADR value of a Sub-Q block that holds a position.
const SUB_Q_ADR_POSITION: u8 = 0x01;

/// Generator polynomial of the Sub-Q CRC, x^16 + x^12 + x^5 + 1.
const SUB_Q_CRC_POLYNOMIAL: u16 = 0x1021;

/// The Q channel of one sector.
pub(crate) type SubQ = [u8; SUBCHANNEL_CHANNEL_BYTES];

/// Returns the stored Q channel of the sector at `lba`, or `None` past the end of the data.
pub(super) fn read_sub_q(subchannel: &[u8], lba: u32) -> Option<SubQ> {
    let offset = lba as usize * SUBCHANNEL_BYTES_PER_SECTOR + SUBCHANNEL_Q_OFFSET;
    subchannel.get(offset..)?.first_chunk().copied()
}

/// Returns the subchannel data of a sector in the layout of a SUB file. A byte of the raw subcode
/// holds one bit of each channel, from the P channel in bit 7 to the W channel in bit 0.
pub(super) fn deinterleave(
    raw_subcode: &[u8; SUBCHANNEL_BYTES_PER_SECTOR],
) -> [u8; SUBCHANNEL_BYTES_PER_SECTOR] {
    let mut subchannel = [0; SUBCHANNEL_BYTES_PER_SECTOR];
    for (index, &byte) in raw_subcode.iter().enumerate() {
        for channel in 0..8 {
            let bit = byte >> (7 - channel) & 1;
            subchannel[channel * SUBCHANNEL_CHANNEL_BYTES + index / 8] |= bit << (7 - index % 8);
        }
    }
    subchannel
}

/// Returns the raw subcode of a sector from its subchannel data in the layout of a SUB file. This is
/// the inverse of [`deinterleave`].
pub(super) fn interleave(
    subchannel: &[u8; SUBCHANNEL_BYTES_PER_SECTOR],
) -> [u8; SUBCHANNEL_BYTES_PER_SECTOR] {
    let mut raw_subcode = [0; SUBCHANNEL_BYTES_PER_SECTOR];
    for (index, byte) in raw_subcode.iter_mut().enumerate() {
        for channel in 0..8 {
            let stored = subchannel[channel * SUBCHANNEL_CHANNEL_BYTES + index / 8];
            let bit = stored >> (7 - index % 8) & 1;
            *byte |= bit << (7 - channel);
        }
    }
    raw_subcode
}

/// Returns the CRC bytes that follow the first ten bytes of a Sub-Q block. The
/// CRC-16 starts at zero and is stored inverted with the high byte first.
pub(crate) fn sub_q_crc(data: &[u8]) -> [u8; 2] {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ SUB_Q_CRC_POLYNOMIAL
            } else {
                crc << 1
            };
        }
    }
    (!crc).to_be_bytes()
}

/// Returns `true` if a Sub-Q block has a valid CRC and holds a position. A block with another
/// ADR carries the catalog number or the ISRC.
pub(crate) fn sub_q_holds_position(sub_q: &SubQ) -> bool {
    sub_q[0] & 0x0F == SUB_Q_ADR_POSITION && sub_q[10..12] == sub_q_crc(&sub_q[..10])
}

/// Returns `true` if the Q channel of at least one sector holds a position.
pub(super) fn holds_any_position(subchannel: &[u8]) -> bool {
    let sectors = (subchannel.len() / SUBCHANNEL_BYTES_PER_SECTOR) as u32;
    (0..sectors)
        .filter_map(|lba| read_sub_q(subchannel, lba))
        .any(|sub_q| sub_q_holds_position(&sub_q))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_sub_q_takes_the_q_channel_of_the_sector() {
        let mut subchannel = vec![0xFF; 2 * SUBCHANNEL_BYTES_PER_SECTOR];
        subchannel[96 + 12..96 + 24].fill(0x5A);
        assert_eq!(read_sub_q(&subchannel, 0), Some([0xFF; 12]));
        assert_eq!(read_sub_q(&subchannel, 1), Some([0x5A; 12]));
        assert_eq!(read_sub_q(&subchannel, 2), None);
        assert_eq!(read_sub_q(&subchannel, u32::MAX), None);
    }

    /// Verifies the bit of each channel and the order of the bits in a channel.
    #[test]
    fn deinterleave_collects_the_bits_of_each_channel() {
        assert_eq!(deinterleave(&[0; 96]), [0; 96]);
        for (index, bit, position, value) in [
            (0, 0x80, 0, 0x80),
            (0, 0x40, 12, 0x80),
            (15, 0x40, 13, 0x01),
            (94, 0x20, 35, 0x02),
            (95, 0x01, 95, 0x01),
        ] {
            let mut raw_subcode = [0; 96];
            raw_subcode[index] = bit;
            let mut expected = [0; 96];
            expected[position] = value;
            assert_eq!(deinterleave(&raw_subcode), expected);
            assert_eq!(interleave(&expected), raw_subcode);
        }
    }

    #[test]
    fn a_position_block_needs_adr_1_and_a_valid_crc() {
        let position = [
            0x01, 0x04, 0x01, 0x05, 0x16, 0x11, 0x00, 0x10, 0x56, 0x34, 0x9A, 0xE2,
        ];
        assert!(sub_q_holds_position(&position));
        let mut damaged = position;
        damaged[4] ^= 0x10;
        assert!(!sub_q_holds_position(&damaged));
        // A media catalog number block with a valid CRC.
        assert!(!sub_q_holds_position(&[
            0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x15, 0x11, 0xFB,
        ]));
        assert!(!sub_q_holds_position(&[0; 12]));
    }
}
