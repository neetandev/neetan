//! Flat 1 MiB test bus of the SingleStepTests harness.
//!
//! Code fetches return either the memory at the fetch address or, as on the test bus of the
//! reference runner, the instruction bytes of the test after the prefetched ones and then NOP,
//! independent of the fetch address. I/O reads return all ones. An interrupt acknowledge cycle
//! reads the vector byte of the capture. Every operand and I/O byte transfer is recorded in
//! order. The INTR input follows the level that the runner sets.

use cpu_808x::{BusStatus, Host};

/// Size of the memory in bytes.
const MEMORY_SIZE: usize = 1 << 20;
/// Mask of a 20-bit memory address.
const MEMORY_MASK: u32 = 0xF_FFFF;
/// Mask of a 16-bit I/O address.
const PORT_MASK: u32 = 0xFFFF;
/// Byte returned by a fetch after the instruction bytes of the test.
const NOP: u8 = 0x90;
/// Byte that the capture drives on the data bus in both interrupt acknowledge cycles.
const INTERRUPT_VECTOR: u8 = 0x20;

/// Source of the bytes that code fetches return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeSource {
    /// The instruction bytes of the test after the prefetched ones, then NOP, independent of
    /// the fetch address.
    InstructionStream,
    /// The memory at the fetch address.
    Memory,
}

/// One byte of an operand or I/O transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusAccess {
    /// Memory or port address of the byte.
    pub address: u32,
    /// Byte read or written.
    pub value: u8,
    /// True for a write.
    pub write: bool,
    /// True for an I/O transfer.
    pub port: bool,
}

/// Test bus with flat memory, an instruction byte stream and an access log.
pub struct SingleStepBus {
    /// Flat 1 MiB memory.
    memory: Box<[u8]>,
    /// Addresses written since the last reset.
    written: Vec<u32>,
    /// Address of the current byte access.
    address: u32,
    /// Bus status of the current byte access.
    status: BusStatus,
    /// Address of the current transfer.
    transfer_address: u32,
    /// Width of the current transfer in bytes.
    transfer_width: u8,
    /// Bus status of the current transfer.
    transfer_status: BusStatus,
    /// Source of the bytes that code fetches return.
    code_source: CodeSource,
    /// Instruction bytes of the test.
    stream: Vec<u8>,
    /// Index of the instruction byte the next fetch returns.
    stream_cursor: usize,
    /// Operand and I/O byte transfers in bus order.
    accesses: Vec<BusAccess>,
    /// Level of the INTR input.
    interrupt_request: bool,
}

impl SingleStepBus {
    /// Creates a bus with zeroed memory.
    pub fn new() -> Self {
        Self {
            memory: vec![0; MEMORY_SIZE].into_boxed_slice(),
            written: Vec::new(),
            address: 0,
            status: BusStatus::Passive,
            transfer_address: 0,
            transfer_width: 1,
            transfer_status: BusStatus::Passive,
            code_source: CodeSource::InstructionStream,
            stream: Vec::new(),
            stream_cursor: 0,
            accesses: Vec::new(),
            interrupt_request: false,
        }
    }

    /// Zeroes the memory, clears the instruction stream and the access log.
    pub fn reset(&mut self) {
        for &address in &self.written {
            self.memory[address as usize] = 0;
        }
        self.written.clear();
        self.address = 0;
        self.status = BusStatus::Passive;
        self.transfer_address = 0;
        self.transfer_width = 1;
        self.transfer_status = BusStatus::Passive;
        self.stream.clear();
        self.stream_cursor = 0;
        self.accesses.clear();
        self.interrupt_request = false;
    }

    /// Writes a memory byte. The address wraps at 20 bits.
    pub fn set_memory(&mut self, address: u32, value: u8) {
        let address = address & MEMORY_MASK;
        self.memory[address as usize] = value;
        self.written.push(address);
    }

    /// Returns a memory byte. The address wraps at 20 bits.
    pub fn memory(&self, address: u32) -> u8 {
        self.memory[(address & MEMORY_MASK) as usize]
    }

    /// Sets the source of the bytes that code fetches return and the instruction bytes of the
    /// test. A stream starts after the `prefetched` bytes that the initial queue already holds.
    pub fn set_code(&mut self, source: CodeSource, bytes: &[u8], prefetched: usize) {
        self.code_source = source;
        self.stream.clear();
        self.stream.extend_from_slice(bytes);
        self.stream_cursor = prefetched;
    }

    /// Sets the level of the INTR input.
    pub fn set_interrupt_request(&mut self, level: bool) {
        self.interrupt_request = level;
    }

    /// Returns the operand and I/O byte transfers in bus order.
    pub fn accesses(&self) -> &[BusAccess] {
        &self.accesses
    }

    /// Latches the address and bus status of one byte access.
    fn start_byte_access(&mut self, address: u32, status: BusStatus) {
        self.address = address;
        self.status = status;
    }

    /// Returns true when the current bus status addresses the I/O space.
    fn is_port_status(&self) -> bool {
        matches!(self.status, BusStatus::IoRead | BusStatus::IoWrite)
    }

    /// Returns the address of the current byte access.
    fn byte_address(&self) -> u32 {
        let mask = if self.is_port_status() {
            PORT_MASK
        } else {
            MEMORY_MASK
        };
        self.address & mask
    }

    /// Reads the byte of the current access and records operand and I/O reads.
    fn read_byte(&mut self) -> u8 {
        let mut value = 0xFF;
        if matches!(
            self.status,
            BusStatus::InstructionFetch | BusStatus::MemoryRead | BusStatus::MemoryWrite
        ) {
            if self.status == BusStatus::InstructionFetch {
                return match self.code_source {
                    CodeSource::Memory => self.memory(self.address),
                    CodeSource::InstructionStream => {
                        let byte = self.stream.get(self.stream_cursor).copied().unwrap_or(NOP);
                        self.stream_cursor += 1;
                        byte
                    }
                };
            }
            value = self.memory(self.address);
        }
        self.accesses.push(BusAccess {
            address: self.byte_address(),
            value,
            write: false,
            port: self.status == BusStatus::IoRead,
        });
        value
    }

    /// Writes the byte of the current access and records it.
    fn write_byte(&mut self, value: u8) {
        if matches!(
            self.status,
            BusStatus::InstructionFetch | BusStatus::MemoryRead | BusStatus::MemoryWrite
        ) {
            self.set_memory(self.address, value);
        }
        self.accesses.push(BusAccess {
            address: self.byte_address(),
            value,
            write: true,
            port: self.status == BusStatus::IoWrite,
        });
    }

    /// Returns the address mask of a transfer with bus status `status`.
    fn transfer_mask(status: BusStatus, port_status: BusStatus) -> u32 {
        if status == port_status {
            PORT_MASK
        } else {
            MEMORY_MASK
        }
    }
}

impl Host for SingleStepBus {
    fn ready(&mut self) -> bool {
        true
    }

    fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        debug_assert!(width == 1 || width == 2);
        self.transfer_address = address;
        self.transfer_width = width;
        self.transfer_status = status;
        self.start_byte_access(address, status);
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self) -> u16 {
        if self.transfer_status == BusStatus::InterruptAcknowledge {
            return u16::from(INTERRUPT_VECTOR);
        }
        if self.transfer_width == 1 {
            return u16::from(self.read_byte());
        }
        let mask = Self::transfer_mask(self.transfer_status, BusStatus::IoRead);
        let mut value = 0;
        for lane in 0..u32::from(self.transfer_width) {
            self.start_byte_access(
                self.transfer_address.wrapping_add(lane) & mask,
                self.transfer_status,
            );
            value |= u16::from(self.read_byte()) << (8 * lane);
        }
        value
    }

    fn write(&mut self, value: u16) {
        if self.transfer_width == 1 {
            self.write_byte(value as u8);
            return;
        }
        let mask = Self::transfer_mask(self.transfer_status, BusStatus::IoWrite);
        for lane in 0..u32::from(self.transfer_width) {
            self.start_byte_access(
                self.transfer_address.wrapping_add(lane) & mask,
                self.transfer_status,
            );
            self.write_byte((value >> (8 * lane)) as u8);
        }
    }

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        self.interrupt_request
    }

    fn tick(&mut self) {}
}
