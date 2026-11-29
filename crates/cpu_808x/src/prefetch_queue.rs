//! Ring buffer of the BIU prefetch queue.

/// Storage capacity of the queue in bytes.
pub const PREFETCH_QUEUE_CAPACITY: usize = 6;

save_state::runtime_state! {
    /// One queued byte with the IP at which the BIU fetched it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct PrefetchEntry {
        /// Fetched byte.
        pub data: u8,
        /// IP of the fetch, including wraparound.
        pub address: u16,
    }
}

save_state::runtime_state! {
    /// Fixed capacity ring buffer that holds the prefetched instruction bytes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct PrefetchQueue {
        /// Storage slots.
        entries: [PrefetchEntry; PREFETCH_QUEUE_CAPACITY],
        /// Storage slot of the front entry.
        head: u8,
        /// Number of queued bytes.
        count: u8,
    }
}

impl PrefetchQueue {
    /// Returns true when the queue holds no byte.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Returns true when the storage is full.
    pub const fn is_full(&self) -> bool {
        self.count as usize == PREFETCH_QUEUE_CAPACITY
    }

    /// Returns the number of queued bytes.
    pub const fn len(&self) -> usize {
        self.count as usize
    }

    /// Returns true when the front entry lies in the storage and the queue holds at most
    /// `capacity` bytes.
    pub(crate) const fn is_within(&self, capacity: usize) -> bool {
        (self.head as usize) < PREFETCH_QUEUE_CAPACITY && self.count as usize <= capacity
    }

    /// Returns the number of free slots.
    pub const fn free_space(&self) -> usize {
        PREFETCH_QUEUE_CAPACITY - self.count as usize
    }

    /// Returns the entry at `offset` from the front. Valid offsets are below `len()`. A larger
    /// offset wraps around the storage and returns a stale entry.
    pub fn entry(&self, offset: usize) -> PrefetchEntry {
        debug_assert!(offset < self.len());
        self.entries[self.index(offset)]
    }

    /// Returns the byte at the front of the queue.
    pub fn front(&self) -> u8 {
        self.entry(0).data
    }

    /// Appends a byte fetched at `address`.
    pub fn push_back(&mut self, value: u8, address: u16) {
        debug_assert!(!self.is_full());
        let index = self.index(self.len());
        self.entries[index] = PrefetchEntry {
            data: value,
            address,
        };
        self.count = self.count.wrapping_add(1);
    }

    /// Removes the byte at the front of the queue.
    pub fn pop_front(&mut self) {
        debug_assert!(!self.is_empty());
        self.head += 1;
        if self.head as usize == PREFETCH_QUEUE_CAPACITY {
            self.head = 0;
        }
        self.count = self.count.wrapping_sub(1);
    }

    /// Removes all bytes.
    pub fn clear(&mut self) {
        self.head = 0;
        self.count = 0;
    }

    /// Replaces the content with `bytes`, fetched from consecutive IPs starting at `address`.
    pub fn assign(&mut self, bytes: &[u8], address: u16) {
        let mut replacement = Self::default();
        let mut fetch_address = address;
        for &byte in bytes {
            replacement.push_back(byte, fetch_address);
            fetch_address = fetch_address.wrapping_add(1);
        }
        *self = replacement;
    }

    /// Iterates over the queued bytes from front to back.
    pub fn iter(&self) -> impl Iterator<Item = u8> + '_ {
        (0..self.len()).map(|offset| self.entry(offset).data)
    }

    /// Returns the storage slot of the entry at `offset` from the front.
    fn index(&self, offset: usize) -> usize {
        (self.head as usize + offset % PREFETCH_QUEUE_CAPACITY) % PREFETCH_QUEUE_CAPACITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_pop_wrap_around_the_storage() {
        let mut queue = PrefetchQueue::default();
        for value in 0..6u8 {
            queue.push_back(value, u16::from(value) + 0x100);
        }
        assert!(queue.is_full());
        queue.pop_front();
        queue.pop_front();
        queue.push_back(6, 0x106);
        queue.push_back(7, 0x107);
        assert_eq!(queue.iter().collect::<Vec<_>>(), vec![2, 3, 4, 5, 6, 7]);
        assert_eq!(queue.entry(5).address, 0x107);
        assert_eq!(queue.front(), 2);
    }

    #[test]
    fn assign_wraps_the_fetch_address() {
        let mut queue = PrefetchQueue::default();
        queue.push_back(0xAA, 0);
        queue.assign(&[1, 2, 3], 0xFFFF);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.entry(0).address, 0xFFFF);
        assert_eq!(queue.entry(1).address, 0x0000);
        assert_eq!(queue.free_space(), 3);
        queue.clear();
        assert!(queue.is_empty());
    }
}
