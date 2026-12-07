//! Prefetcher with the 6 byte code queue.

/// Capacity of the code queue in bytes.
pub(super) const CODE_QUEUE_CAPACITY: usize = 6;

/// Highest code segment offset of the next fetch: the offset behind a fetch that ends at FFFF.
const FETCH_OFFSET_LIMIT: u32 = 0x1_0000;

/// Free bytes in the code queue that a new code fetch needs.
pub(super) const FETCH_FREE_BYTES: usize = 2;

/// Clocks during which a byte that the instruction unit removed still counts as occupied for
/// the fetch decision: the clock of the removal and the next one. The value is fitted and
/// applies to every prefetch.
const RELEASE_DELAY_CLOCKS: usize = 2;

save_state::runtime_state! {
    /// Code queue and the fetch pointer of the prefetcher.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct Prefetcher {
        /// Queued code bytes, `length` of them starting at `head`.
        bytes: [u8; CODE_QUEUE_CAPACITY],
        /// Index of the oldest byte.
        head: usize,
        /// Number of queued bytes.
        length: usize,
        /// Code segment offset of the next fetch. Bit 16 marks a fetch past offset FFFF.
        pub fetch_offset: u32,
        /// True while a fetch restart waits for the bus.
        pub restart_pending: bool,
        /// True after a fetch beyond the code segment limit. Fetching stops until a restart.
        pub limit_reached: bool,
        /// True while the code limit marker follows the queued bytes.
        limit_marker: bool,
        /// True while the execution unit suspends the prefetch requests until a restart.
        pub suspended: bool,
        /// True when the execution unit asked for a suspension in the current clock.
        pub suspend_requested: bool,
        /// Bytes removed in the current clock and in the clocks before it, newest first.
        pending_release: [usize; RELEASE_DELAY_CLOCKS],
    }
}

impl Prefetcher {
    /// Empties the queue and sets the offset of the next fetch.
    pub fn flush(&mut self, offset: u16) {
        self.head = 0;
        self.length = 0;
        self.fetch_offset = u32::from(offset);
        self.limit_reached = false;
        self.limit_marker = false;
        self.suspended = false;
        self.suspend_requested = false;
        self.pending_release = [0; RELEASE_DELAY_CLOCKS];
    }

    /// Starts a clock: the removals of the oldest tracked clock become free for the fetch
    /// decision.
    pub fn begin_clock(&mut self) {
        self.pending_release.rotate_right(1);
        self.pending_release[0] = 0;
    }

    /// Returns true when the queue indices and the release counts fit the queue capacity and
    /// the fetch offset is at most the offset behind FFFF.
    pub fn is_valid(&self) -> bool {
        self.fetch_offset <= FETCH_OFFSET_LIMIT
            && self.head < CODE_QUEUE_CAPACITY
            && self.length <= CODE_QUEUE_CAPACITY
            && self
                .pending_release
                .iter()
                .all(|&count| count <= CODE_QUEUE_CAPACITY)
    }

    /// Returns the number of queued bytes.
    pub fn len(&self) -> usize {
        self.length
    }

    /// Returns the number of free bytes.
    pub fn free(&self) -> usize {
        CODE_QUEUE_CAPACITY - self.length
    }

    /// Returns the number of free bytes that the fetch decision sees. A removed byte counts as
    /// occupied for `RELEASE_DELAY_CLOCKS` clocks.
    pub fn free_for_fetch(&self) -> usize {
        self.free()
            .saturating_sub(self.pending_release.iter().sum::<usize>())
    }

    /// Returns the oldest byte without removing it.
    pub fn peek(&self) -> Option<u8> {
        (self.length > 0).then(|| self.bytes[self.head])
    }

    /// Removes and returns the oldest byte.
    #[cfg(test)]
    pub fn pop(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.remove_oldest();
        Some(byte)
    }

    /// Removes the oldest byte of a queue that holds at least one byte.
    pub fn remove_oldest(&mut self) {
        debug_assert!(self.length > 0);
        self.head = if self.head + 1 == CODE_QUEUE_CAPACITY {
            0
        } else {
            self.head + 1
        };
        self.length -= 1;
        self.pending_release[0] += 1;
    }

    /// Appends a fetched byte.
    pub fn push(&mut self, byte: u8) {
        debug_assert!(self.length < CODE_QUEUE_CAPACITY);
        self.bytes[(self.head + self.length) % CODE_QUEUE_CAPACITY] = byte;
        self.length += 1;
    }

    /// Places the code limit marker behind the queued bytes. A fetch beyond the code segment
    /// limit generates no memory cycle and places a marker in the code queue, [P484] col. 28,
    /// l. 17-20.
    pub fn place_limit_marker(&mut self) {
        self.limit_marker = true;
    }

    /// Removes the code limit marker when it is the oldest entry of the queue. Returns true when
    /// the marker was removed.
    pub fn take_limit_marker(&mut self) -> bool {
        let reached = self.length == 0 && self.limit_marker;
        if reached {
            self.limit_marker = false;
        }
        reached
    }

    /// Returns the number of bytes the next fetch transfers: 1 at an odd offset, else 2.
    pub fn fetch_size(&self) -> u32 {
        if self.fetch_offset & 1 == 1 { 1 } else { 2 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_keeps_byte_order_across_the_wrap() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x1000);
        for byte in 0..6 {
            prefetcher.push(byte);
        }
        assert_eq!(prefetcher.free(), 0);
        assert_eq!(prefetcher.pop(), Some(0));
        assert_eq!(prefetcher.pop(), Some(1));
        prefetcher.push(6);
        prefetcher.push(7);
        let drained: [u8; 6] = core::array::from_fn(|_| prefetcher.pop().unwrap());
        assert_eq!(drained, [2, 3, 4, 5, 6, 7]);
        assert_eq!(prefetcher.pop(), None);
    }

    #[test]
    fn removed_bytes_free_space_for_fetches_two_clocks_later() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x1000);
        for byte in 0..6 {
            prefetcher.push(byte);
        }
        prefetcher.begin_clock();
        prefetcher.pop();
        prefetcher.pop();
        assert_eq!((prefetcher.free(), prefetcher.free_for_fetch()), (2, 0));
        prefetcher.begin_clock();
        assert_eq!(prefetcher.free_for_fetch(), 0);
        prefetcher.begin_clock();
        assert_eq!(prefetcher.free_for_fetch(), 2);
    }

    #[test]
    fn limit_marker_follows_the_queued_bytes() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0xFFFE);
        prefetcher.push(0x90);
        prefetcher.place_limit_marker();
        assert!(!prefetcher.take_limit_marker());
        assert_eq!(prefetcher.pop(), Some(0x90));
        assert!(prefetcher.take_limit_marker());
        assert!(!prefetcher.take_limit_marker());
        prefetcher.place_limit_marker();
        prefetcher.flush(0x0100);
        assert!(!prefetcher.take_limit_marker());
    }

    #[test]
    fn odd_offsets_fetch_one_byte() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x1001);
        assert_eq!(prefetcher.fetch_size(), 1);
        prefetcher.flush(0x1002);
        assert_eq!(prefetcher.fetch_size(), 2);
    }
}
