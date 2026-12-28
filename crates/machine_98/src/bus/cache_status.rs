//! Cache hit status of the 486 machines (port 043Dh bit 2).
//!
//! The chipset latches a memory read cycle of the CPU that fills a cache line. The ITF reads its
//! test buffer in main memory and checks after each read that a cached line causes no memory
//! cycle and that a new line causes one. The status follows from a directory of the 8 KB
//! internal cache with 4 ways and lines of 16 bytes.
//!
//! The directory is active while the ITF ROM is selected and covers the first megabyte.
//! Ref: undoc98 `io_mem.txt` (port 043Dh)

/// Number of sets of the internal cache.
const CACHE_SET_COUNT: usize = 128;
/// Number of ways of a set.
const CACHE_WAY_COUNT: usize = 4;
/// Number of lines of the internal cache.
const CACHE_LINE_COUNT: usize = CACHE_SET_COUNT * CACHE_WAY_COUNT;
/// Shift from an address to the number of its 16-byte line.
const CACHE_LINE_SHIFT: u32 = 4;
/// Directory entry of an invalid line.
const INVALID_LINE: u32 = u32::MAX;

/// Port 043Dh: a read since the last read of the port filled a cache line.
const STATUS_LINE_FILL: u8 = 0x04;

/// Replacement bit of a set: the last access used way 0 or 1.
const LRU_LOWER_PAIR: u8 = 0x01;
/// Replacement bit of a set: the last access to the lower pair used way 0.
const LRU_WAY_0: u8 = 0x02;
/// Replacement bit of a set: the last access to the upper pair used way 2.
const LRU_WAY_2: u8 = 0x04;

save_state::runtime_state! {
/// Authoritative cache status state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CacheStatusState {
    /// Line number of every directory entry.
    lines: Box<[u32; CACHE_LINE_COUNT]>,
    /// Pseudo least recently used bits of every set.
    replacement: Box<[u8; CACHE_SET_COUNT]>,
    /// Whether a read filled a line since the last read of the status.
    line_filled: bool,
}}

/// Directory of the internal cache and the line fill latch.
pub(super) struct CacheStatus {
    pub(super) state: CacheStatusState,
}

impl CacheStatus {
    /// Creates an empty directory.
    pub(super) fn new() -> Self {
        Self {
            state: CacheStatusState {
                lines: Box::new([INVALID_LINE; CACHE_LINE_COUNT]),
                replacement: Box::new([0; CACHE_SET_COUNT]),
                line_filled: false,
            },
        }
    }

    /// Invalidates every line (FLUSH#).
    pub(super) fn flush(&mut self) {
        self.state.lines.fill(INVALID_LINE);
        self.state.replacement.fill(0);
    }

    /// Records a CPU read of `bytes` bytes of main memory at `address`.
    pub(super) fn record_read(&mut self, address: u32, bytes: u32) {
        let first_line = address >> CACHE_LINE_SHIFT;
        let last_line = address.wrapping_add(bytes - 1) >> CACHE_LINE_SHIFT;
        self.record_line(first_line);
        if last_line != first_line {
            self.record_line(last_line);
        }
    }

    /// Looks up a line, fills it on a miss and updates the replacement bits.
    fn record_line(&mut self, line: u32) {
        let set = line as usize % CACHE_SET_COUNT;
        let ways = &mut self.state.lines[set * CACHE_WAY_COUNT..(set + 1) * CACHE_WAY_COUNT];
        let replacement = &mut self.state.replacement[set];
        let way = ways
            .iter()
            .position(|entry| *entry == line)
            .unwrap_or_else(|| {
                self.state.line_filled = true;
                let way = ways
                    .iter()
                    .position(|entry| *entry == INVALID_LINE)
                    .unwrap_or(match *replacement {
                        bits if bits & LRU_LOWER_PAIR == 0 => usize::from(bits & LRU_WAY_0 != 0),
                        bits => 2 + usize::from(bits & LRU_WAY_2 != 0),
                    });
                ways[way] = line;
                way
            });
        *replacement = match way {
            0 => *replacement | LRU_LOWER_PAIR | LRU_WAY_0,
            1 => (*replacement | LRU_LOWER_PAIR) & !LRU_WAY_0,
            2 => (*replacement | LRU_WAY_2) & !LRU_LOWER_PAIR,
            _ => *replacement & !(LRU_LOWER_PAIR | LRU_WAY_2),
        };
    }

    /// Reads the status of port 043Dh and clears the line fill latch.
    pub(super) fn read_status(&mut self) -> u8 {
        if std::mem::take(&mut self.state.line_filled) {
            STATUS_LINE_FILL
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Start of the test buffer of the ITF.
    const BUFFER_START: u32 = 0x8000;
    /// Size of the internal cache in bytes.
    const CACHE_SIZE: u32 = 0x2000;

    fn read_buffer(cache: &mut CacheStatus, start: u32) {
        for address in (start..start + CACHE_SIZE).step_by(4) {
            cache.record_read(address, 4);
        }
    }

    #[test]
    fn a_second_read_of_8_kb_fills_no_line() {
        let mut cache = CacheStatus::new();
        read_buffer(&mut cache, BUFFER_START);
        assert_eq!(cache.read_status(), STATUS_LINE_FILL);
        read_buffer(&mut cache, BUFFER_START);
        assert_eq!(cache.read_status(), 0);
    }

    #[test]
    fn a_read_of_a_new_buffer_fills_a_line_at_every_16_bytes() {
        let mut cache = CacheStatus::new();
        read_buffer(&mut cache, BUFFER_START);
        cache.read_status();
        for address in (BUFFER_START + CACHE_SIZE..BUFFER_START + 2 * CACHE_SIZE).step_by(4) {
            cache.record_read(address, 4);
            let expected = if address % 16 == 0 {
                STATUS_LINE_FILL
            } else {
                0
            };
            assert_eq!(cache.read_status(), expected, "address {address:#X}");
        }
    }

    #[test]
    fn a_flush_invalidates_the_lines() {
        let mut cache = CacheStatus::new();
        cache.record_read(BUFFER_START, 4);
        cache.read_status();
        cache.flush();
        cache.record_read(BUFFER_START, 4);
        assert_eq!(cache.read_status(), STATUS_LINE_FILL);
    }
}
