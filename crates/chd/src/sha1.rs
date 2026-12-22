//! The SHA-1 of the frames and of the metadata (FIPS 180-4).

/// Number of bytes in a block.
const BLOCK_SIZE: usize = 64;

/// Number of bytes at the end of the last block that hold the length of the message in bits.
const LENGTH_SIZE: usize = 8;

/// The first byte after the message. Zero bytes and the length follow.
const END_OF_MESSAGE: u8 = 0x80;

/// The state before the first block.
const INITIAL_STATE: [u32; 5] = [
    0x6745_2301,
    0xEFCD_AB89,
    0x98BA_DCFE,
    0x1032_5476,
    0xC3D2_E1F0,
];

/// The constant of the rounds 0 to 19.
const CHOICE_CONSTANT: u32 = 0x5A82_7999;

/// The constant of the rounds 20 to 39.
const FIRST_PARITY_CONSTANT: u32 = 0x6ED9_EBA1;

/// The constant of the rounds 40 to 59.
const MAJORITY_CONSTANT: u32 = 0x8F1B_BCDC;

/// The constant of the rounds 60 to 79.
const SECOND_PARITY_CONSTANT: u32 = 0xCA62_C1D6;

/// The state of a SHA-1 over data in several parts.
#[derive(Clone)]
pub(crate) struct Sha1 {
    /// The state after all complete blocks.
    state: [u32; 5],
    /// Number of bytes so far.
    length: u64,
    /// The start of an incomplete block.
    pending: [u8; BLOCK_SIZE],
}

impl Sha1 {
    /// Creates the SHA-1 of no data.
    pub(crate) fn new() -> Self {
        Self {
            state: INITIAL_STATE,
            length: 0,
            pending: [0; BLOCK_SIZE],
        }
    }

    /// Appends data.
    pub(crate) fn update(&mut self, mut data: &[u8]) {
        let filled = (self.length % BLOCK_SIZE as u64) as usize;
        self.length += data.len() as u64;
        if filled != 0 {
            let space = &mut self.pending[filled..];
            let taken = space.len().min(data.len());
            let (head, rest) = data.split_at(taken);
            space[..taken].copy_from_slice(head);
            if filled + taken < BLOCK_SIZE {
                return;
            }
            add_block(&mut self.state, &self.pending);
            data = rest;
        }
        let (blocks, rest) = data.as_chunks::<BLOCK_SIZE>();
        for block in blocks {
            add_block(&mut self.state, block);
        }
        self.pending[..rest.len()].copy_from_slice(rest);
    }

    /// Returns the SHA-1 of all data.
    pub(crate) fn finish(mut self) -> [u8; 20] {
        let filled = (self.length % BLOCK_SIZE as u64) as usize;
        self.pending[filled] = END_OF_MESSAGE;
        self.pending[filled + 1..].fill(0);
        if filled + 1 > BLOCK_SIZE - LENGTH_SIZE {
            add_block(&mut self.state, &self.pending);
            self.pending.fill(0);
        }
        let bit_length = self.length * u64::from(u8::BITS);
        self.pending[BLOCK_SIZE - LENGTH_SIZE..].copy_from_slice(&bit_length.to_be_bytes());
        add_block(&mut self.state, &self.pending);
        let mut digest = [0; 20];
        for (bytes, word) in digest.as_chunks_mut().0.iter_mut().zip(self.state) {
            *bytes = word.to_be_bytes();
        }
        digest
    }
}

/// Returns the SHA-1 of a slice.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut sha1 = Sha1::new();
    sha1.update(data);
    sha1.finish()
}

/// Selects the bits of `c` or `d` with the bits of `b`.
#[inline(always)]
fn choice(b: u32, c: u32, d: u32) -> u32 {
    d ^ (b & (c ^ d))
}

/// Returns the parity of each bit.
#[inline(always)]
fn parity(b: u32, c: u32, d: u32) -> u32 {
    b ^ c ^ d
}

/// Returns the majority of each bit.
#[inline(always)]
fn majority(b: u32, c: u32, d: u32) -> u32 {
    (b & c) | (d & (b ^ c))
}

/// Returns the message word of a round. The words of the last 16 rounds replace each other.
#[inline(always)]
fn message_word(words: &mut [u32; 16], round: usize) -> u32 {
    if round >= 16 {
        words[round % 16] = (words[(round - 3) % 16]
            ^ words[(round - 8) % 16]
            ^ words[(round - 14) % 16]
            ^ words[round % 16])
            .rotate_left(1);
    }
    words[round % 16]
}

/// Does 5 rounds. The five words of the state change their places with each round.
macro_rules! five_rounds {
    ($words:ident, $mix:ident, $constant:ident, $round:expr,
     $a:ident, $b:ident, $c:ident, $d:ident, $e:ident) => {
        five_rounds!(@one $words, $mix, $constant, $round, $a, $b, $c, $d, $e);
        five_rounds!(@one $words, $mix, $constant, $round + 1, $e, $a, $b, $c, $d);
        five_rounds!(@one $words, $mix, $constant, $round + 2, $d, $e, $a, $b, $c);
        five_rounds!(@one $words, $mix, $constant, $round + 3, $c, $d, $e, $a, $b);
        five_rounds!(@one $words, $mix, $constant, $round + 4, $b, $c, $d, $e, $a);
    };
    (@one $words:ident, $mix:ident, $constant:ident, $round:expr,
     $a:ident, $b:ident, $c:ident, $d:ident, $e:ident) => {
        $e = $e
            .wrapping_add($constant)
            .wrapping_add(message_word(&mut $words, $round))
            .wrapping_add($mix($b, $c, $d))
            .wrapping_add($a.rotate_left(5));
        $b = $b.rotate_left(30);
    };
}

/// Does 20 rounds with the same function and constant.
macro_rules! twenty_rounds {
    ($words:ident, $mix:ident, $constant:ident, $round:expr,
     $a:ident, $b:ident, $c:ident, $d:ident, $e:ident) => {
        five_rounds!($words, $mix, $constant, $round, $a, $b, $c, $d, $e);
        five_rounds!($words, $mix, $constant, $round + 5, $a, $b, $c, $d, $e);
        five_rounds!($words, $mix, $constant, $round + 10, $a, $b, $c, $d, $e);
        five_rounds!($words, $mix, $constant, $round + 15, $a, $b, $c, $d, $e);
    };
}

/// Adds a block to the state.
fn add_block(state: &mut [u32; 5], block: &[u8; BLOCK_SIZE]) {
    let mut words = [0; 16];
    for (word, &bytes) in words.iter_mut().zip(block.as_chunks().0) {
        *word = u32::from_be_bytes(bytes);
    }
    let [mut a, mut b, mut c, mut d, mut e] = *state;
    twenty_rounds!(words, choice, CHOICE_CONSTANT, 0, a, b, c, d, e);
    twenty_rounds!(words, parity, FIRST_PARITY_CONSTANT, 20, a, b, c, d, e);
    twenty_rounds!(words, majority, MAJORITY_CONSTANT, 40, a, b, c, d, e);
    twenty_rounds!(words, parity, SECOND_PARITY_CONSTANT, 60, a, b, c, d, e);
    for (word, addend) in state.iter_mut().zip([a, b, c, d, e]) {
        *word = word.wrapping_add(addend);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a digest as hexadecimal digits.
    fn hexadecimal(digest: [u8; 20]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Verifies the published test vectors of the algorithm.
    #[test]
    fn published_test_vectors() {
        for (message, expected) in [
            ("", "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            ("abc", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "84983e441c3bd26ebaae4aa1f95129e5e54670f1",
            ),
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopq\
                 klmnopqrlmnopqrsmnopqrstnopqrstu",
                "a49b2446a02c645bf419f995b67091253a04a259",
            ),
        ] {
            assert_eq!(hexadecimal(sha1(message.as_bytes())), expected, "{message}");
        }
        assert_eq!(
            hexadecimal(sha1(&vec![b'a'; 1_000_000])),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    /// Verifies that the parts of a message have no effect, for all lengths around the block size.
    #[test]
    fn parts_have_no_effect() {
        let data: Vec<u8> = (0..200u32).map(|index| (index * 37 + 5) as u8).collect();
        for length in 0..data.len() {
            let expected = sha1(&data[..length]);
            for part_length in [1, 7, 63, 64, 65] {
                let mut parts = Sha1::new();
                for part in data[..length].chunks(part_length) {
                    parts.update(part);
                    parts.update(&[]);
                }
                assert_eq!(parts.finish(), expected, "length {length}");
            }
        }
    }
}
