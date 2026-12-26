//! Flat 1 MiB test bus of the SingleStepTests harness.
//!
//! Code fetches return either the memory at the fetch address or the instruction bytes of the
//! test after the prefetched ones and then NOP, independent of the fetch address. I/O reads
//! return all ones. An interrupt acknowledge cycle reads the vector byte of the capture. Every
//! operand and I/O byte transfer is recorded in order. The INTR input follows the level that
//! the runner sets.

use cpu_vx0::{BusStatus, Host};

/// Size of the memory in bytes.
const MEMORY_SIZE: usize = 1 << 20;
/// Mask of a 20-bit memory address.
const MEMORY_MASK: u32 = 0xF_FFFF;
/// Mask of a 16-bit I/O address.
const PORT_MASK: u32 = 0xFFFF;
/// Byte returned by a fetch after the instruction bytes of the test.
const NOP: u8 = 0x90;
/// Byte returned by an I/O read.
const OPEN_BUS: u8 = 0xFF;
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
            code_source: CodeSource::InstructionStream,
            stream: Vec::new(),
            stream_cursor: 0,
            accesses: Vec::new(),
            interrupt_request: false,
        }
    }

    /// Zeroes the memory, clears the instruction stream and the access log and sets INTR low.
    pub fn reset(&mut self) {
        for &address in &self.written {
            self.memory[address as usize] = 0;
        }
        self.written.clear();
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

    /// Returns the code byte at `address`, or the next byte of the instruction stream and NOP
    /// after its end.
    fn fetch_byte(&mut self, address: u32) -> u8 {
        match self.code_source {
            CodeSource::Memory => self.memory(address),
            CodeSource::InstructionStream => match self.stream.get(self.stream_cursor) {
                Some(&byte) => {
                    self.stream_cursor += 1;
                    byte
                }
                None => NOP,
            },
        }
    }

    /// Reads one byte of an operand or I/O transfer and records it.
    fn read_byte(&mut self, address: u32, port: bool) -> u8 {
        let (address, value) = if port {
            (address & PORT_MASK, OPEN_BUS)
        } else {
            (address & MEMORY_MASK, self.memory(address))
        };
        self.accesses.push(BusAccess {
            address,
            value,
            write: false,
            port,
        });
        value
    }

    /// Writes one byte of an operand or I/O transfer and records it.
    fn write_byte(&mut self, address: u32, value: u8, port: bool) {
        let address = if port {
            address & PORT_MASK
        } else {
            self.set_memory(address, value);
            address & MEMORY_MASK
        };
        self.accesses.push(BusAccess {
            address,
            value,
            write: true,
            port,
        });
    }
}

impl Host for SingleStepBus {
    fn tick(&mut self) {}

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        self.interrupt_request
    }

    fn ready(&mut self) -> bool {
        true
    }

    fn start_access(&mut self, _address: u32, _status: BusStatus, width: u8) {
        debug_assert!(width == 1 || width == 2);
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self, address: u32, status: BusStatus, width: u8) -> u16 {
        let port = status == BusStatus::IoRead;
        let mask = if port { PORT_MASK } else { MEMORY_MASK };
        let mut value = 0;
        for lane in 0..u32::from(width) {
            let lane_address = address.wrapping_add(lane) & mask;
            let byte = if status == BusStatus::InstructionFetch {
                self.fetch_byte(lane_address)
            } else {
                self.read_byte(lane_address, port)
            };
            value |= u16::from(byte) << (8 * lane);
        }
        value
    }

    fn write(&mut self, address: u32, value: u16, status: BusStatus, width: u8) {
        let port = status == BusStatus::IoWrite;
        let mask = if port { PORT_MASK } else { MEMORY_MASK };
        for lane in 0..u32::from(width) {
            self.write_byte(
                address.wrapping_add(lane) & mask,
                (value >> (8 * lane)) as u8,
                port,
            );
        }
    }

    fn acknowledge(&mut self) -> u16 {
        u16::from(INTERRUPT_VECTOR)
    }
}
