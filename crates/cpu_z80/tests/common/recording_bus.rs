//! A 64 KiB test bus that records every bus access and bus callback with the bus cycle the
//! CPU published before it, charges scripted wait states and drives the interrupt lines.

use std::collections::{HashMap, VecDeque};

use common::Bus;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessKind {
    OpcodeFetch,
    MemoryRead,
    MemoryWrite,
    IoRead,
    IoWrite,
    InterruptAcknowledge,
    NmiAcknowledge,
    ReturnFromInterrupt,
}

/// One access or callback. A callback without an address or data records zero for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedAccess {
    pub cycle: u64,
    pub kind: AccessKind,
    pub address: u16,
    pub data: u8,
}

pub struct RecordingBus {
    pub memory: Vec<u8>,
    pub current_cycle: u64,
    pub pending_wait_cycles: i64,
    pub access_wait_cycles: HashMap<(AccessKind, u16), i64>,
    pub accesses: Vec<RecordedAccess>,
    pub irq: bool,
    pub nmi: bool,
    /// Bytes the interrupting device puts on the bus, one per acknowledge cycle.
    pub acknowledge_bytes: VecDeque<u8>,
}

impl RecordingBus {
    pub fn new(start_cycle: u64) -> Self {
        Self {
            memory: vec![0; 0x1_0000],
            current_cycle: start_cycle,
            pending_wait_cycles: 0,
            access_wait_cycles: HashMap::new(),
            accesses: Vec::new(),
            irq: false,
            nmi: false,
            acknowledge_bytes: VecDeque::new(),
        }
    }

    pub fn load(&mut self, address: u16, bytes: &[u8]) {
        let start = usize::from(address);
        self.memory[start..start + bytes.len()].copy_from_slice(bytes);
    }

    /// Charges `wait_cycles` at every access of `kind` to `address`. Callbacks use address
    /// zero.
    pub fn with_wait(mut self, kind: AccessKind, address: u16, wait_cycles: i64) -> Self {
        self.access_wait_cycles.insert((kind, address), wait_cycles);
        self
    }

    /// Cycle offset from `start_cycle`, kind, address and data of every access.
    pub fn transactions(&self, start_cycle: u64) -> Vec<(u64, AccessKind, u16, u8)> {
        self.accesses
            .iter()
            .map(|access| {
                (
                    access.cycle - start_cycle,
                    access.kind,
                    access.address,
                    access.data,
                )
            })
            .collect()
    }

    fn record(&mut self, kind: AccessKind, address: u16, data: u8) {
        self.accesses.push(RecordedAccess {
            cycle: self.current_cycle,
            kind,
            address,
            data,
        });
        self.pending_wait_cycles += self
            .access_wait_cycles
            .get(&(kind, address))
            .copied()
            .unwrap_or(0);
    }
}

impl Bus for RecordingBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let value = self.memory[usize::from(address)];
        self.record(AccessKind::MemoryRead, address, value);
        value
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        let value = self.memory[usize::from(address)];
        self.record(AccessKind::OpcodeFetch, address, value);
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address as u16;
        self.record(AccessKind::MemoryWrite, address, value);
        self.memory[usize::from(address)] = value;
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.record(AccessKind::IoRead, port, 0xFF);
        0xFF
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        self.record(AccessKind::IoWrite, port, value);
    }

    fn has_irq(&self) -> bool {
        self.irq
    }

    fn acknowledge_irq(&mut self) -> u8 {
        self.irq = false;
        let data = self
            .acknowledge_bytes
            .pop_front()
            .expect("an acknowledge cycle without a queued byte");
        self.record(AccessKind::InterruptAcknowledge, 0, data);
        data
    }

    fn has_nmi(&self) -> bool {
        self.nmi
    }

    fn acknowledge_nmi(&mut self) {
        self.nmi = false;
        self.record(AccessKind::NmiAcknowledge, 0, 0);
    }

    fn notify_reti(&mut self) {
        self.record(AccessKind::ReturnFromInterrupt, 0, 0);
    }

    fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.pending_wait_cycles)
    }
}
