//! `common::Bus` of the tests of the `common::Cpu` interface: 1 MiB of RAM mirrored over the
//! 24-bit address space, wait cycles per access, a maskable interrupt request, an NMI request,
//! a yield trap port, a reset port and a record of every access.

#![allow(dead_code)]

use core::cell::Cell;

/// Size of the RAM.
pub const RAM_SIZE: usize = 0x10_0000;
/// Mask of the RAM address lines.
pub const RAM_MASK: u32 = 0x0F_FFFF;
/// Port whose write requests a yield.
pub const TRAP_PORT: u16 = 0x07F0;
/// Port whose write requests a reset.
pub const RESET_PORT: u16 = 0x00F0;

/// Kind of a recorded bus access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    /// Code fetch.
    Fetch,
    /// Memory read.
    Read,
    /// Memory write.
    Write,
    /// I/O read.
    IoRead,
    /// I/O write.
    IoWrite,
    /// Interrupt acknowledge.
    Acknowledge,
    /// NMI acknowledge.
    NmiAcknowledge,
}

/// One recorded bus access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access {
    /// Bus cycle counter at the access.
    pub cycle: u64,
    /// Kind of the access.
    pub kind: AccessKind,
    /// Address or port.
    pub address: u32,
    /// Data of the access, the vector of an acknowledge.
    pub value: u16,
    /// True for a word access.
    pub word: bool,
}

/// Test bus with RAM, interrupt requests, wait cycles and trap ports.
#[derive(Debug, Clone)]
pub struct SystemBus {
    /// RAM bytes.
    pub memory: Vec<u8>,
    /// Wait cycles of a memory access and a code fetch.
    pub memory_wait_cycles: i64,
    /// Wait cycles of an I/O access.
    pub io_wait_cycles: i64,
    /// Wait cycles not drained yet.
    pending_wait_cycles: i64,
    /// Bus cycle counter.
    pub cycle: u64,
    /// A maskable interrupt request waits.
    pub irq_pending: bool,
    /// Vector of the interrupt acknowledge.
    pub irq_vector: u8,
    /// A memory write to this address raises the maskable interrupt request once.
    pub irq_trigger_address: Option<u32>,
    /// Bus cycle from which the maskable interrupt request rises once.
    pub irq_from_cycle: Option<u64>,
    /// An NMI request waits.
    pub nmi_pending: bool,
    /// An I/O write to this port raises the NMI request once.
    pub nmi_trigger_port: Option<u16>,
    /// Bus cycle from which the NMI request rises once.
    pub nmi_from_cycle: Option<u64>,
    /// A yield request waits for the CPU.
    yield_requested: Cell<bool>,
    /// A reset request waits.
    pub reset_requested: bool,
    /// Every access in order.
    pub accesses: Vec<Access>,
}

impl SystemBus {
    /// Returns a bus with cleared RAM, no wait cycles and no requests.
    pub fn new() -> Self {
        Self {
            memory: vec![0; RAM_SIZE],
            memory_wait_cycles: 0,
            io_wait_cycles: 0,
            pending_wait_cycles: 0,
            cycle: 0,
            irq_pending: false,
            irq_vector: 0,
            irq_trigger_address: None,
            irq_from_cycle: None,
            nmi_pending: false,
            nmi_trigger_port: None,
            nmi_from_cycle: None,
            yield_requested: Cell::new(false),
            reset_requested: false,
            accesses: Vec::new(),
        }
    }

    /// Copies bytes to a physical address.
    pub fn place(&mut self, address: u32, bytes: &[u8]) {
        for (index, byte) in bytes.iter().enumerate() {
            self.memory[((address + index as u32) & RAM_MASK) as usize] = *byte;
        }
    }

    /// Writes a word to a physical address.
    pub fn place_word(&mut self, address: u32, value: u16) {
        self.place(address, &value.to_le_bytes());
    }

    /// Writes a real mode interrupt vector.
    pub fn vector(&mut self, vector: u8, segment: u16, offset: u16) {
        let entry = u32::from(vector) * 4;
        self.place_word(entry, offset);
        self.place_word(entry + 2, segment);
    }

    /// Returns the byte at a physical address.
    pub fn byte(&self, address: u32) -> u8 {
        self.memory[(address & RAM_MASK) as usize]
    }

    /// Returns the word at a physical address.
    pub fn word(&self, address: u32) -> u16 {
        u16::from_le_bytes([self.byte(address), self.byte(address + 1)])
    }

    /// Returns the accesses of a kind.
    pub fn accesses_of(&self, kind: AccessKind) -> Vec<Access> {
        self.accesses
            .iter()
            .copied()
            .filter(|access| access.kind == kind)
            .collect()
    }

    /// Records an access.
    fn record(&mut self, kind: AccessKind, address: u32, value: u16, word: bool) {
        self.accesses.push(Access {
            cycle: self.cycle,
            kind,
            address,
            value,
            word,
        });
    }

    /// Adds the wait cycles of a memory access.
    fn memory_access(&mut self) {
        self.pending_wait_cycles += self.memory_wait_cycles;
    }

    /// Adds the wait cycles of an I/O access and handles the trap ports.
    fn io_write(&mut self, port: u16) {
        self.pending_wait_cycles += self.io_wait_cycles;
        if port == TRAP_PORT {
            self.yield_requested.set(true);
        }
        if port == RESET_PORT {
            self.reset_requested = true;
        }
        if self.nmi_trigger_port == Some(port) {
            self.nmi_trigger_port = None;
            self.nmi_pending = true;
        }
    }
}

impl common::Bus for SystemBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        self.memory_access();
        let value = self.byte(address);
        self.record(AccessKind::Read, address, u16::from(value), false);
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        self.memory_access();
        self.record(AccessKind::Write, address, u16::from(value), false);
        self.memory[(address & RAM_MASK) as usize] = value;
        if self.irq_trigger_address == Some(address & RAM_MASK) {
            self.irq_trigger_address = None;
            self.irq_pending = true;
        }
    }

    fn read_word(&mut self, address: u32) -> u16 {
        self.memory_access();
        let value = self.word(address);
        self.record(AccessKind::Read, address, value, true);
        value
    }

    fn write_word(&mut self, address: u32, value: u16) {
        self.memory_access();
        self.record(AccessKind::Write, address, value, true);
        let [low, high] = value.to_le_bytes();
        self.memory[(address & RAM_MASK) as usize] = low;
        self.memory[((address + 1) & RAM_MASK) as usize] = high;
        if self
            .irq_trigger_address
            .is_some_and(|trigger| trigger & !1 == address & RAM_MASK)
        {
            self.irq_trigger_address = None;
            self.irq_pending = true;
        }
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        self.memory_access();
        let value = self.byte(address);
        self.record(AccessKind::Fetch, address, u16::from(value), false);
        value
    }

    fn fetch_opcode_word(&mut self, address: u32) -> u16 {
        self.memory_access();
        let value = self.word(address);
        self.record(AccessKind::Fetch, address, value, true);
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.pending_wait_cycles += self.io_wait_cycles;
        self.record(AccessKind::IoRead, u32::from(port), 0xFF, false);
        0xFF
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        self.record(
            AccessKind::IoWrite,
            u32::from(port),
            u16::from(value),
            false,
        );
        self.io_write(port);
    }

    fn io_read_word(&mut self, port: u16) -> u16 {
        self.pending_wait_cycles += self.io_wait_cycles;
        self.record(AccessKind::IoRead, u32::from(port), 0xFFFF, true);
        0xFFFF
    }

    fn io_write_word(&mut self, port: u16, value: u16) {
        self.record(AccessKind::IoWrite, u32::from(port), value, true);
        self.io_write(port);
    }

    fn has_irq(&self) -> bool {
        self.irq_pending || self.irq_from_cycle.is_some_and(|cycle| self.cycle >= cycle)
    }

    fn acknowledge_irq(&mut self) -> u8 {
        self.irq_pending = false;
        self.irq_from_cycle = None;
        self.record(
            AccessKind::Acknowledge,
            0,
            u16::from(self.irq_vector),
            false,
        );
        self.irq_vector
    }

    fn has_nmi(&self) -> bool {
        self.nmi_pending || self.nmi_from_cycle.is_some_and(|cycle| self.cycle >= cycle)
    }

    fn acknowledge_nmi(&mut self) {
        self.nmi_pending = false;
        self.nmi_from_cycle = None;
        self.record(AccessKind::NmiAcknowledge, 0, 0, false);
    }

    fn current_cycle(&self) -> u64 {
        self.cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.cycle = cycle;
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.pending_wait_cycles)
    }

    fn reset_pending(&self) -> bool {
        self.reset_requested
    }

    fn cpu_should_yield(&self) -> bool {
        self.yield_requested.replace(false)
    }

    fn io_write_raises_yield(&self, port: u16) -> bool {
        port == TRAP_PORT
    }
}
