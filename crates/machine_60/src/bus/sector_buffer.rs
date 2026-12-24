//! Sector buffer of the built-in floppy interface.
//!
//! The buffer RAM holds four pages of 256 bytes between the CPU and the DMA
//! transfers of the uPD765A. The CPU reads and writes page `n` at port 0xD0 + n,
//! and the upper byte of the port address selects the byte in the page. A
//! command transfers its data from the first byte of page 0 upward. The value
//! at port 0xDA sets the length of the transfer in blocks of 256 bytes, and the
//! buffer raises the terminal count after the last block. With zero blocks the
//! terminal count is active before the first byte, and a read command verifies
//! a sector without a change to the pages.

/// Byte count of a buffer page and of a transfer block.
const PAGE_SIZE: usize = 256;

/// Byte count of the buffer RAM.
const BUFFER_SIZE: usize = 4 * PAGE_SIZE;

/// Mask of the port address bits that select a page.
const PAGE_MASK: u16 = 0x03;

/// Block count latch value of a transfer without a block. Each lower value adds
/// one block.
const BLOCK_COUNT_LATCH_ZERO: u8 = 0x0F;

save_state::runtime_state! {
/// Sector buffer RAM with the position and the length of its DMA transfer.
#[derive(Clone)]
pub(crate) struct SectorBuffer {
    /// Buffer RAM, page 0 first.
    memory: Box<[u8; BUFFER_SIZE]>,
    /// Last value written to the block count port.
    block_count_latch: u8,
    /// Bytes the active command has transferred.
    transferred: u32,
}}

impl SectorBuffer {
    /// Creates a cleared buffer.
    pub(super) fn new() -> Self {
        Self {
            memory: Box::new([0; BUFFER_SIZE]),
            block_count_latch: 0,
            transferred: 0,
        }
    }

    /// Returns the byte a page port address selects.
    pub(super) fn read(&self, port: u16) -> u8 {
        self.memory[Self::port_address(port)]
    }

    /// Writes the byte a page port address selects.
    pub(super) fn write(&mut self, port: u16, value: u8) {
        self.memory[Self::port_address(port)] = value;
    }

    /// Latches the block count of the transfers.
    pub(super) fn write_block_count(&mut self, value: u8) {
        self.block_count_latch = value;
    }

    /// Starts the transfer of a command at the first byte of page 0.
    pub(super) fn begin_transfer(&mut self) {
        self.transferred = 0;
    }

    /// Stores the next byte that the FDC reads from the disk.
    pub(super) fn store_next(&mut self, value: u8) {
        self.memory[self.transfer_address()] = value;
        self.transferred = self.transferred.wrapping_add(1);
    }

    /// Returns the next byte for the FDC.
    pub(super) fn fetch_next(&mut self) -> u8 {
        let value = self.memory[self.transfer_address()];
        self.transferred = self.transferred.wrapping_add(1);
        value
    }

    /// Returns whether all blocks of the transfer have ended. A transfer of zero
    /// blocks is complete at its start.
    pub(super) fn transfer_complete(&self) -> bool {
        let blocks = BLOCK_COUNT_LATCH_ZERO.wrapping_sub(self.block_count_latch);
        self.transferred as usize == usize::from(blocks) * PAGE_SIZE
    }

    /// Returns the buffer address of a page port address.
    fn port_address(port: u16) -> usize {
        usize::from(port & PAGE_MASK) * PAGE_SIZE + usize::from(port >> 8)
    }

    /// Returns the buffer address of the next transfer byte.
    fn transfer_address(&self) -> usize {
        self.transferred as usize % BUFFER_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::{BUFFER_SIZE, SectorBuffer};

    #[test]
    fn page_ports_read_back_the_written_bytes() {
        let mut buffer = SectorBuffer::new();
        for page in 0..4u16 {
            buffer.write(0xD0 + page, 0x50 + page as u8);
            buffer.write(0xFFD0 + page, 0xA0 + page as u8);
        }
        for page in 0..4u16 {
            assert_eq!(buffer.read(0xD0 + page), 0x50 + page as u8);
            assert_eq!(buffer.read(0xFFD0 + page), 0xA0 + page as u8);
            assert_eq!(buffer.read(0x80D0 + page), 0x00);
        }
    }

    #[test]
    fn transfer_fills_the_pages_in_ascending_order() {
        let mut buffer = SectorBuffer::new();
        buffer.begin_transfer();
        for index in 0..BUFFER_SIZE {
            buffer.store_next((index / 256 * 64 + index % 64) as u8);
        }
        assert_eq!(buffer.read(0x00D0), 0x00);
        assert_eq!(buffer.read(0x01D0), 0x01);
        assert_eq!(buffer.read(0x3FD2), 0xBF);
        assert_eq!(buffer.read(0xFFD3), 0xFF);

        buffer.write(0x00D0, 0x5A);
        buffer.begin_transfer();
        assert_eq!(buffer.fetch_next(), 0x5A);
        assert_eq!(buffer.fetch_next(), 0x01);
    }

    #[test]
    fn block_count_ends_the_transfer() {
        for (latch, blocks) in [(0x0E, 1), (0x0D, 2), (0x0C, 3), (0x0B, 4)] {
            let mut buffer = SectorBuffer::new();
            buffer.write_block_count(latch);
            buffer.begin_transfer();
            for _ in 0..blocks * 256 {
                assert!(!buffer.transfer_complete());
                buffer.fetch_next();
            }
            assert!(buffer.transfer_complete());
        }
    }
}
