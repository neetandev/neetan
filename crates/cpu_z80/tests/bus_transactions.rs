//! Bus cycle of every access and wait states charged at the access.

use std::collections::HashMap;

use common::{Bus, CpuZ80};
use cpu_z80::Z80;

/// Bus cycle at which the timed instructions start.
const INSTRUCTION_START_CYCLE: u64 = 1000;
/// Address of the first instruction.
const PROGRAM_BASE: u16 = 0x1000;
/// Index register of the indexed instruction.
const INDEX_BASE: u16 = 0x2000;
/// INC (IX+5).
const INCREMENT_INDEXED: [u8; 3] = [0xDD, 0x34, 0x05];
/// OUT (0x10),A followed by NOP.
const OUTPUT_THEN_NOP: [u8; 3] = [0xD3, 0x10, 0x00];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AccessKind {
    OpcodeFetch,
    MemoryRead,
    MemoryWrite,
    IoRead,
    IoWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordedAccess {
    cycle: u64,
    kind: AccessKind,
    address: u16,
}

/// A 64 KiB bus that charges scripted wait states at single accesses.
struct WaitBus {
    memory: Vec<u8>,
    current_cycle: u64,
    pending_wait_cycles: i64,
    access_wait_cycles: HashMap<(AccessKind, u16), i64>,
    accesses: Vec<RecordedAccess>,
}

impl WaitBus {
    fn new(program: &[u8]) -> Self {
        let mut memory = vec![0; 0x1_0000];
        let start = usize::from(PROGRAM_BASE);
        memory[start..start + program.len()].copy_from_slice(program);
        Self {
            memory,
            current_cycle: INSTRUCTION_START_CYCLE,
            pending_wait_cycles: 0,
            access_wait_cycles: HashMap::new(),
            accesses: Vec::new(),
        }
    }

    fn with_wait(mut self, kind: AccessKind, address: u16, wait_cycles: i64) -> Self {
        self.access_wait_cycles.insert((kind, address), wait_cycles);
        self
    }

    fn record(&mut self, kind: AccessKind, address: u16) {
        self.accesses.push(RecordedAccess {
            cycle: self.current_cycle,
            kind,
            address,
        });
        self.pending_wait_cycles += self
            .access_wait_cycles
            .get(&(kind, address))
            .copied()
            .unwrap_or(0);
    }

    /// Bus cycle offset of every access from the instruction start.
    fn access_offsets(&self) -> Vec<(u64, AccessKind)> {
        self.accesses
            .iter()
            .map(|access| (access.cycle - INSTRUCTION_START_CYCLE, access.kind))
            .collect()
    }
}

impl Bus for WaitBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        self.record(AccessKind::MemoryRead, address);
        self.memory[usize::from(address)]
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address as u16;
        self.record(AccessKind::OpcodeFetch, address);
        self.memory[usize::from(address)]
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address as u16;
        self.record(AccessKind::MemoryWrite, address);
        self.memory[usize::from(address)] = value;
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        self.record(AccessKind::IoRead, port);
        0xFF
    }

    fn io_write_byte(&mut self, port: u16, _value: u8) {
        self.record(AccessKind::IoWrite, port);
    }

    fn has_irq(&self) -> bool {
        false
    }

    fn acknowledge_irq(&mut self) -> u8 {
        0xFF
    }

    fn has_nmi(&self) -> bool {
        false
    }

    fn acknowledge_nmi(&mut self) {}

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

fn indexed_cpu() -> Z80 {
    let mut cpu = Z80::default();
    cpu.state.pc = PROGRAM_BASE;
    cpu.state.ix = INDEX_BASE;
    cpu
}

/// Steps INC (IX+5) and returns the access offsets and the cycles of the instruction.
fn step_increment_indexed(bus: &mut WaitBus) -> (Vec<(u64, AccessKind)>, u64) {
    let mut cpu = indexed_cpu();
    cpu.step(bus);
    assert_eq!(
        bus.current_cycle,
        INSTRUCTION_START_CYCLE + cpu.cycles_consumed()
    );
    (bus.access_offsets(), cpu.cycles_consumed())
}

#[test]
fn accesses_see_the_cycle_of_their_sample_point() {
    let mut bus = WaitBus::new(&INCREMENT_INDEXED);
    let (offsets, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        offsets,
        [
            (1, AccessKind::OpcodeFetch),
            (5, AccessKind::OpcodeFetch),
            (9, AccessKind::MemoryRead),
            (17, AccessKind::MemoryRead),
            (21, AccessKind::MemoryWrite),
        ]
    );
    assert_eq!(cycles, 23);
}

#[test]
fn opcode_fetch_wait_delays_later_accesses() {
    let mut bus =
        WaitBus::new(&INCREMENT_INDEXED).with_wait(AccessKind::OpcodeFetch, PROGRAM_BASE + 1, 2);
    let (offsets, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        offsets,
        [
            (1, AccessKind::OpcodeFetch),
            (5, AccessKind::OpcodeFetch),
            (11, AccessKind::MemoryRead),
            (19, AccessKind::MemoryRead),
            (23, AccessKind::MemoryWrite),
        ]
    );
    assert_eq!(cycles, 25);
}

#[test]
fn memory_read_wait_delays_later_accesses() {
    let mut bus =
        WaitBus::new(&INCREMENT_INDEXED).with_wait(AccessKind::MemoryRead, INDEX_BASE + 5, 3);
    let (offsets, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        offsets,
        [
            (1, AccessKind::OpcodeFetch),
            (5, AccessKind::OpcodeFetch),
            (9, AccessKind::MemoryRead),
            (17, AccessKind::MemoryRead),
            (24, AccessKind::MemoryWrite),
        ]
    );
    assert_eq!(cycles, 26);
}

#[test]
fn io_wait_delays_the_next_instruction_in_run_for() {
    let mut plain_bus = WaitBus::new(&OUTPUT_THEN_NOP);
    let mut plain_cpu = Z80::default();
    plain_cpu.state.pc = PROGRAM_BASE;
    assert_eq!(plain_cpu.run_for(15, &mut plain_bus), 15);
    assert_eq!(
        plain_bus.access_offsets(),
        [
            (1, AccessKind::OpcodeFetch),
            (5, AccessKind::MemoryRead),
            (9, AccessKind::IoWrite),
            (12, AccessKind::OpcodeFetch),
        ]
    );

    let mut waiting_bus = WaitBus::new(&OUTPUT_THEN_NOP).with_wait(AccessKind::IoWrite, 0x0010, 1);
    let mut waiting_cpu = Z80::default();
    waiting_cpu.state.pc = PROGRAM_BASE;
    assert_eq!(waiting_cpu.run_for(15, &mut waiting_bus), 16);
    assert_eq!(
        waiting_bus.access_offsets(),
        [
            (1, AccessKind::OpcodeFetch),
            (5, AccessKind::MemoryRead),
            (9, AccessKind::IoWrite),
            (13, AccessKind::OpcodeFetch),
        ]
    );
    assert_eq!(waiting_bus.current_cycle, INSTRUCTION_START_CYCLE + 16);
}

#[test]
fn step_and_run_for_agree_on_access_cycles_with_waits() {
    let waiting_bus = || {
        WaitBus::new(&INCREMENT_INDEXED)
            .with_wait(AccessKind::OpcodeFetch, PROGRAM_BASE, 1)
            .with_wait(AccessKind::MemoryWrite, INDEX_BASE + 5, 2)
    };

    let mut step_bus = waiting_bus();
    let (step_offsets, step_cycles) = step_increment_indexed(&mut step_bus);

    let mut run_for_bus = waiting_bus();
    let mut cpu = indexed_cpu();
    let run_for_cycles = cpu.run_for(1, &mut run_for_bus);

    assert_eq!(
        step_offsets,
        [
            (1, AccessKind::OpcodeFetch),
            (6, AccessKind::OpcodeFetch),
            (10, AccessKind::MemoryRead),
            (18, AccessKind::MemoryRead),
            (22, AccessKind::MemoryWrite),
        ]
    );
    assert_eq!(step_cycles, 26);
    assert_eq!(run_for_cycles, step_cycles);
    assert_eq!(run_for_bus.access_offsets(), step_offsets);
    assert_eq!(run_for_bus.current_cycle, step_bus.current_cycle);
}

#[test]
fn wait_pending_before_the_call_delays_the_first_fetch() {
    const PENDING_WAIT: i64 = 3;
    let expected_offsets = [
        (4, AccessKind::OpcodeFetch),
        (8, AccessKind::OpcodeFetch),
        (12, AccessKind::MemoryRead),
        (20, AccessKind::MemoryRead),
        (24, AccessKind::MemoryWrite),
    ];

    let mut step_bus = WaitBus::new(&INCREMENT_INDEXED);
    step_bus.pending_wait_cycles = PENDING_WAIT;
    let (step_offsets, step_cycles) = step_increment_indexed(&mut step_bus);
    assert_eq!(step_offsets, expected_offsets);
    assert_eq!(step_cycles, 26);

    let mut run_for_bus = WaitBus::new(&INCREMENT_INDEXED);
    run_for_bus.pending_wait_cycles = PENDING_WAIT;
    let mut cpu = indexed_cpu();
    assert_eq!(cpu.run_for(1, &mut run_for_bus), 26);
    assert_eq!(run_for_bus.access_offsets(), expected_offsets);
    assert_eq!(run_for_bus.current_cycle, INSTRUCTION_START_CYCLE + 26);
}
