//! Bus cycle of every access and wait states charged at the access.

#[path = "common/recording_bus.rs"]
mod recording_bus;

use common::CpuZ80;
use cpu_z80::Z80;
use recording_bus::{
    AccessKind::{self, IoWrite, MemoryRead, MemoryWrite, OpcodeFetch},
    RecordingBus,
};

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

type Transaction = (u64, AccessKind, u16, u8);

/// A bus at [`INSTRUCTION_START_CYCLE`] with `program` at [`PROGRAM_BASE`].
fn program_bus(program: &[u8]) -> RecordingBus {
    let mut bus = RecordingBus::new(INSTRUCTION_START_CYCLE);
    bus.load(PROGRAM_BASE, program);
    bus
}

fn indexed_cpu() -> Z80 {
    let mut cpu = Z80::default();
    cpu.state.pc = PROGRAM_BASE;
    cpu.state.ix = INDEX_BASE;
    cpu
}

/// The accesses of INC (IX+5) on a zeroed operand at the given offsets.
fn increment_indexed_transactions(offsets: [u64; 5]) -> [Transaction; 5] {
    [
        (offsets[0], OpcodeFetch, PROGRAM_BASE, 0xDD),
        (offsets[1], OpcodeFetch, PROGRAM_BASE + 1, 0x34),
        (offsets[2], MemoryRead, PROGRAM_BASE + 2, 0x05),
        (offsets[3], MemoryRead, INDEX_BASE + 5, 0x00),
        (offsets[4], MemoryWrite, INDEX_BASE + 5, 0x01),
    ]
}

/// The accesses of OUT (0x10),A and the following NOP at the given offsets.
fn output_then_nop_transactions(offsets: [u64; 4]) -> [Transaction; 4] {
    [
        (offsets[0], OpcodeFetch, PROGRAM_BASE, 0xD3),
        (offsets[1], MemoryRead, PROGRAM_BASE + 1, 0x10),
        (offsets[2], IoWrite, 0x0010, 0x00),
        (offsets[3], OpcodeFetch, PROGRAM_BASE + 2, 0x00),
    ]
}

/// Steps INC (IX+5) and returns its transactions and cycles.
fn step_increment_indexed(bus: &mut RecordingBus) -> (Vec<Transaction>, u64) {
    let mut cpu = indexed_cpu();
    cpu.step(bus);
    assert_eq!(
        bus.current_cycle,
        INSTRUCTION_START_CYCLE + cpu.cycles_consumed()
    );
    (
        bus.transactions(INSTRUCTION_START_CYCLE),
        cpu.cycles_consumed(),
    )
}

#[test]
fn accesses_see_the_cycle_of_their_sample_point() {
    let mut bus = program_bus(&INCREMENT_INDEXED);
    let (transactions, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        transactions,
        increment_indexed_transactions([1, 5, 9, 17, 21])
    );
    assert_eq!(cycles, 23);
}

#[test]
fn opcode_fetch_wait_delays_later_accesses() {
    let mut bus = program_bus(&INCREMENT_INDEXED).with_wait(OpcodeFetch, PROGRAM_BASE + 1, 2);
    let (transactions, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        transactions,
        increment_indexed_transactions([1, 5, 11, 19, 23])
    );
    assert_eq!(cycles, 25);
}

#[test]
fn memory_read_wait_delays_later_accesses() {
    let mut bus = program_bus(&INCREMENT_INDEXED).with_wait(MemoryRead, INDEX_BASE + 5, 3);
    let (transactions, cycles) = step_increment_indexed(&mut bus);
    assert_eq!(
        transactions,
        increment_indexed_transactions([1, 5, 9, 17, 24])
    );
    assert_eq!(cycles, 26);
}

#[test]
fn io_wait_delays_the_next_instruction_in_run_for() {
    let mut plain_bus = program_bus(&OUTPUT_THEN_NOP);
    let mut plain_cpu = Z80::default();
    plain_cpu.state.pc = PROGRAM_BASE;
    assert_eq!(plain_cpu.run_for(15, &mut plain_bus), 15);
    assert_eq!(
        plain_bus.transactions(INSTRUCTION_START_CYCLE),
        output_then_nop_transactions([1, 5, 9, 12])
    );

    let mut waiting_bus = program_bus(&OUTPUT_THEN_NOP).with_wait(IoWrite, 0x0010, 1);
    let mut waiting_cpu = Z80::default();
    waiting_cpu.state.pc = PROGRAM_BASE;
    assert_eq!(waiting_cpu.run_for(15, &mut waiting_bus), 16);
    assert_eq!(
        waiting_bus.transactions(INSTRUCTION_START_CYCLE),
        output_then_nop_transactions([1, 5, 9, 13])
    );
    assert_eq!(waiting_bus.current_cycle, INSTRUCTION_START_CYCLE + 16);
}

#[test]
fn step_and_run_for_agree_on_access_cycles_with_waits() {
    let waiting_bus = || {
        program_bus(&INCREMENT_INDEXED)
            .with_wait(OpcodeFetch, PROGRAM_BASE, 1)
            .with_wait(MemoryWrite, INDEX_BASE + 5, 2)
    };

    let mut step_bus = waiting_bus();
    let (step_transactions, step_cycles) = step_increment_indexed(&mut step_bus);

    let mut run_for_bus = waiting_bus();
    let mut cpu = indexed_cpu();
    let run_for_cycles = cpu.run_for(1, &mut run_for_bus);

    assert_eq!(
        step_transactions,
        increment_indexed_transactions([1, 6, 10, 18, 22])
    );
    assert_eq!(step_cycles, 26);
    assert_eq!(run_for_cycles, step_cycles);
    assert_eq!(
        run_for_bus.transactions(INSTRUCTION_START_CYCLE),
        step_transactions
    );
    assert_eq!(run_for_bus.current_cycle, step_bus.current_cycle);
}

#[test]
fn wait_pending_before_the_call_delays_the_first_fetch() {
    const PENDING_WAIT: i64 = 3;
    let expected_transactions = increment_indexed_transactions([4, 8, 12, 20, 24]);

    let mut step_bus = program_bus(&INCREMENT_INDEXED);
    step_bus.pending_wait_cycles = PENDING_WAIT;
    let (step_transactions, step_cycles) = step_increment_indexed(&mut step_bus);
    assert_eq!(step_transactions, expected_transactions);
    assert_eq!(step_cycles, 26);

    let mut run_for_bus = program_bus(&INCREMENT_INDEXED);
    run_for_bus.pending_wait_cycles = PENDING_WAIT;
    let mut cpu = indexed_cpu();
    assert_eq!(cpu.run_for(1, &mut run_for_bus), 26);
    assert_eq!(
        run_for_bus.transactions(INSTRUCTION_START_CYCLE),
        expected_transactions
    );
    assert_eq!(run_for_bus.current_cycle, INSTRUCTION_START_CYCLE + 26);
}
