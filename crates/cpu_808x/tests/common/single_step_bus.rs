//! Flat 1 MiB test bus of the SingleStepTests harness.
//!
//! Code fetches and memory reads return the memory at their address. I/O reads return all ones.
//! The interrupt acknowledge cycles read the bytes that the capture drives on the data bus.
//! Every operand and I/O byte transfer is recorded in order. The READY and INTR inputs follow
//! the levels that the runner sets.

use std::collections::VecDeque;

use cpu_808x::{BusStatus, Host};

/// Size of the memory in bytes.
const MEMORY_SIZE: usize = 1 << 20;
/// Mask of a 20-bit memory address.
const MEMORY_MASK: u32 = 0xF_FFFF;
/// Mask of a 16-bit I/O address.
const PORT_MASK: u32 = 0xFFFF;
/// Byte returned by a read that no device answers.
const OPEN_BUS: u8 = 0xFF;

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

/// Test bus with flat memory and an access log.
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
    /// Bytes that the interrupt acknowledge cycles read, in bus order.
    acknowledge_bytes: VecDeque<u8>,
    /// Operand and I/O byte transfers in bus order.
    accesses: Vec<BusAccess>,
    /// Level of the INTR input.
    interrupt_request: bool,
    /// Level of the READY input.
    ready: bool,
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
            acknowledge_bytes: VecDeque::new(),
            accesses: Vec::new(),
            interrupt_request: false,
            ready: true,
        }
    }

    /// Zeroes the memory, clears the acknowledge bytes and the access log and sets INTR low and
    /// READY high.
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
        self.acknowledge_bytes.clear();
        self.accesses.clear();
        self.interrupt_request = false;
        self.ready = true;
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

    /// Sets the bytes that the interrupt acknowledge cycles read, in bus order.
    pub fn set_acknowledge_bytes(&mut self, bytes: impl IntoIterator<Item = u8>) {
        self.acknowledge_bytes.clear();
        self.acknowledge_bytes.extend(bytes);
    }

    /// Sets the level of the READY input.
    pub fn set_ready(&mut self, level: bool) {
        self.ready = level;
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
        if self.status == BusStatus::InstructionFetch {
            return self.memory(self.address);
        }
        let value = match self.status {
            BusStatus::MemoryRead => self.memory(self.address),
            _ => OPEN_BUS,
        };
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
        self.ready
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
            return u16::from(self.acknowledge_bytes.pop_front().unwrap_or(OPEN_BUS));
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
