//! Data for the unit tests.

/// Pseudo random numbers with a fixed sequence for each seed.
pub(crate) struct Random(u64);

impl Random {
    /// Creates a generator.
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Returns a number below `limit`.
    pub(crate) fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % limit
    }

    /// Returns bytes below `alphabet`, which is at most 256.
    pub(crate) fn bytes(&mut self, length: usize, alphabet: usize) -> Vec<u8> {
        (0..length).map(|_| self.below(alphabet) as u8).collect()
    }
}

/// Returns the start of the infinite Fibonacci word.
pub(crate) fn fibonacci_word(length: usize) -> Vec<u8> {
    let (mut previous, mut word) = (vec![1u8], vec![0u8]);
    while word.len() < length {
        let next = [word.as_slice(), &previous].concat();
        previous = core::mem::replace(&mut word, next);
    }
    word.truncate(length);
    word
}
