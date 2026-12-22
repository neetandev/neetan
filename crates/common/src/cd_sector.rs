//! Layout and checksums of the 2352-byte sector frames of a CD-ROM (ECMA-130): the sync pattern,
//! the EDC and the Reed-Solomon P and Q parity.

/// Size of a complete sector frame in bytes.
pub const FRAME_SIZE: usize = 2352;

/// The 12-byte sync pattern at the start of a sector frame.
pub const SYNC_PATTERN: [u8; HEADER_OFFSET] = [
    0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
];

/// Offset of the header: minute, second, frame and mode.
pub const HEADER_OFFSET: usize = 12;

/// Offset of the mode byte, the last byte of the header.
pub const MODE_OFFSET: usize = 15;

/// End of the header. The Mode 1 user data and the Mode 2 sub-header start here.
pub const HEADER_END: usize = 16;

/// Offset of the little-endian EDC of a Mode 1 sector, the end of its user data.
pub const EDC_OFFSET: usize = 2064;

/// Offset of the 8 zero bytes between the EDC and the P parity of a Mode 1 sector.
pub const ZERO_OFFSET: usize = 2068;

/// Offset of the P parity.
pub const P_PARITY_OFFSET: usize = 2076;

/// Offset of the Q parity.
pub const Q_PARITY_OFFSET: usize = 2248;

/// The mode byte of a Mode 1 sector.
pub const MODE1: u8 = 1;

/// The mode byte of a Mode 2 sector.
pub const MODE2: u8 = 2;

/// Reflected generator polynomial of the EDC.
const EDC_POLYNOMIAL: u32 = 0xD801_8001;

/// Low byte of the field generator polynomial of the GF(2^8) arithmetic of the parity.
const PARITY_POLYNOMIAL: u8 = 0x1D;

/// Number of bytes in a row of the parity matrix. Each P parity vector is a column.
const ROW_SIZE: usize = 86;

/// Number of 16-bit words in a row of the parity matrix.
const ROW_WORDS: usize = ROW_SIZE / 2;

/// Number of rows that the Q parity covers: header, data and P parity.
const ROW_COUNT: usize = 26;

/// Number of Q parity vectors, two for each row.
const Q_VECTOR_COUNT: usize = 2 * ROW_COUNT;

/// CRC table of the EDC, one entry for each byte value.
static EDC_TABLE: [u32; 256] = build_edc_table();

/// Maps `value ^ 2 * value` back to `value` in GF(2^8), the division by 3.
static DIVIDE_BY_THREE: [u8; 256] = build_divide_by_three_table();

/// Builds the CRC table of the EDC.
const fn build_edc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ EDC_POLYNOMIAL
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

/// Builds the table of the division by 3 in GF(2^8).
const fn build_divide_by_three_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut index = 0;
    while index < 256 {
        table[(index as u8 ^ double(index as u8)) as usize] = index as u8;
        index += 1;
    }
    table
}

/// Multiplies a value by 2 in GF(2^8).
const fn double(value: u8) -> u8 {
    (value << 1) ^ ((value >> 7) * PARITY_POLYNOMIAL)
}

/// Computes the EDC of the given bytes.
pub fn edc(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |crc, &byte| {
        (crc >> 8) ^ EDC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize]
    })
}

/// The sums of a group of parity vectors, one byte of each vector in a lane.
struct ParitySums<const VECTORS: usize> {
    /// Sum of the bytes, weighted with descending powers of 2.
    weighted: [u8; VECTORS],
    /// Plain sum of the bytes.
    plain: [u8; VECTORS],
}

impl<const VECTORS: usize> ParitySums<VECTORS> {
    /// Creates the sums of empty vectors.
    fn new() -> Self {
        Self {
            weighted: [0; VECTORS],
            plain: [0; VECTORS],
        }
    }

    /// Appends one byte to each vector.
    fn push(&mut self, bytes: &[u8; VECTORS]) {
        for ((weighted, plain), &byte) in self.weighted.iter_mut().zip(&mut self.plain).zip(bytes) {
            *weighted = double(*weighted ^ byte);
            *plain ^= byte;
        }
    }

    /// Writes the first parity bytes of all vectors and then the second ones.
    fn write(&self, parity: &mut [u8]) {
        let (first, second) = parity.split_at_mut(VECTORS);
        for (vector, (first, second)) in first.iter_mut().zip(second).enumerate() {
            let plain = self.plain[vector];
            *first = DIVIDE_BY_THREE[usize::from(double(self.weighted[vector]) ^ plain)];
            *second = *first ^ plain;
        }
    }
}

/// Computes the P and Q parity of a frame and writes it to the end of the frame.
///
/// The header counts as zero when the mode byte is 2.
pub fn write_parity(frame: &mut [u8; FRAME_SIZE]) {
    let mut header = [0u8; HEADER_END - HEADER_OFFSET];
    header.copy_from_slice(&frame[HEADER_OFFSET..HEADER_END]);
    let is_mode2 = frame[MODE_OFFSET] == MODE2;
    if is_mode2 {
        frame[HEADER_OFFSET..HEADER_END].fill(0);
    }

    let (data, parity) = frame.split_at_mut(P_PARITY_OFFSET);
    let mut sums = ParitySums::<ROW_SIZE>::new();
    for row in data[HEADER_OFFSET..].as_chunks::<ROW_SIZE>().0 {
        sums.push(row);
    }
    sums.write(&mut parity[..Q_PARITY_OFFSET - P_PARITY_OFFSET]);

    let (data, parity) = frame.split_at_mut(Q_PARITY_OFFSET);
    let rows = data[HEADER_OFFSET..].as_chunks::<ROW_SIZE>().0;
    let mut sums = ParitySums::<Q_VECTOR_COUNT>::new();
    for word in 0..ROW_WORDS {
        // Each vector goes down one row with every word and wraps at the last row.
        let (above, below) = rows.split_at(word % ROW_COUNT);
        let mut bytes = [0u8; Q_VECTOR_COUNT];
        for (pair, row) in bytes
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(below.iter().chain(above))
        {
            *pair = [row[2 * word], row[2 * word + 1]];
        }
        sums.push(&bytes);
    }
    sums.write(parity);

    if is_mode2 {
        frame[HEADER_OFFSET..HEADER_END].copy_from_slice(&header);
    }
}

/// Writes the sync pattern and the P and Q parity of a frame from its header and data.
///
/// The header counts as zero for the parity when the mode byte is 2.
pub fn restore_sync_and_parity(frame: &mut [u8; FRAME_SIZE]) {
    frame[..HEADER_OFFSET].copy_from_slice(&SYNC_PATTERN);
    write_parity(frame);
}

/// Returns whether [`restore_sync_and_parity`] gives the same frame.
pub fn has_valid_sync_and_parity(frame: &[u8; FRAME_SIZE]) -> bool {
    if frame[..HEADER_OFFSET] != SYNC_PATTERN {
        return false;
    }
    let mut restored = *frame;
    write_parity(&mut restored);
    restored == *frame
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Number of bytes in a P parity vector with its two parity bytes.
    const P_VECTOR_LENGTH: usize = 26;

    /// Number of bytes in a Q parity vector without its two parity bytes.
    const Q_VECTOR_LENGTH: usize = 43;

    /// Returns a frame with pseudo random header and data for a mode.
    fn random_frame(seed: u32, mode: u8) -> [u8; FRAME_SIZE] {
        let mut state = seed;
        let mut frame = [0u8; FRAME_SIZE];
        for byte in &mut frame {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (state >> 24) as u8;
        }
        frame[MODE_OFFSET] = mode;
        frame
    }

    /// Returns whether the plain sum and the weighted sum of a vector with its parity are zero.
    fn is_code_word(vector: impl Iterator<Item = u8>) -> bool {
        let (plain, weighted) = vector.fold((0, 0), |(plain, weighted), byte| {
            (plain ^ byte, double(weighted) ^ byte)
        });
        plain == 0 && weighted == 0
    }

    /// Verifies all P and Q vectors of a frame against the parity equations of ECMA-130.
    fn assert_parity_equations(frame: &[u8; FRAME_SIZE]) {
        let mut words = *frame;
        if frame[MODE_OFFSET] == MODE2 {
            words[HEADER_OFFSET..HEADER_END].fill(0);
        }
        let words = &words[HEADER_OFFSET..];
        for column in 0..ROW_SIZE {
            let vector = (0..P_VECTOR_LENGTH).map(|row| words[row * ROW_SIZE + column]);
            assert!(is_code_word(vector), "P vector {column}");
        }
        let covered = ROW_COUNT * ROW_SIZE;
        for vector in 0..Q_VECTOR_COUNT {
            let start = vector / 2 * ROW_SIZE + vector % 2;
            let data = (0..Q_VECTOR_LENGTH).map(|step| words[(start + step * 88) % covered]);
            let parity = [words[covered + vector], words[covered + 52 + vector]];
            assert!(is_code_word(data.chain(parity)), "Q vector {vector}");
        }
    }

    /// Verifies the parity of random frames of both modes against the parity equations.
    #[test]
    fn the_parity_fulfills_the_equations() {
        for seed in 0..20 {
            for mode in [0, MODE1, MODE2, 0xFF] {
                let original = random_frame(seed, mode);
                let mut frame = original;
                write_parity(&mut frame);
                assert_eq!(frame[..P_PARITY_OFFSET], original[..P_PARITY_OFFSET]);
                assert_parity_equations(&frame);
            }
        }
    }

    /// Verifies that the parity of a Mode 2 frame is independent of its address.
    #[test]
    fn the_mode_2_parity_ignores_the_header() {
        let mut first = random_frame(1, MODE2);
        let mut second = first;
        second[HEADER_OFFSET] ^= 0x55;
        write_parity(&mut first);
        write_parity(&mut second);
        assert_eq!(first[P_PARITY_OFFSET..], second[P_PARITY_OFFSET..]);

        let mut first = random_frame(1, MODE1);
        let mut second = first;
        second[HEADER_OFFSET] ^= 0x55;
        write_parity(&mut first);
        write_parity(&mut second);
        assert_ne!(first[P_PARITY_OFFSET..], second[P_PARITY_OFFSET..]);
    }

    /// Verifies that a restored frame is valid and that every damaged byte makes it invalid. The
    /// address of a Mode 2 frame has no protection.
    #[test]
    fn a_damaged_frame_is_invalid() {
        for mode in [MODE1, MODE2] {
            let mut frame = random_frame(7, mode);
            assert!(!has_valid_sync_and_parity(&frame));
            restore_sync_and_parity(&mut frame);
            assert!(has_valid_sync_and_parity(&frame));
            for index in 0..FRAME_SIZE {
                let mut damaged = frame;
                damaged[index] ^= 0x40;
                let is_address = (HEADER_OFFSET..MODE_OFFSET).contains(&index);
                assert_eq!(
                    has_valid_sync_and_parity(&damaged),
                    mode == MODE2 && is_address,
                    "mode {mode} byte {index}"
                );
            }
        }
    }
}
