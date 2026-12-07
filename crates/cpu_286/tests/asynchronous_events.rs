//! Asynchronous events on the clocked core: READY# wait states, INTR with its interrupt
//! acknowledge cycles, NMI, the single step trap, the interrupt inhibit, the halt and shutdown
//! states, RESET and HOLD.
//!
//! The host drives the input pins by clock number. Clock 0 is the first clock after the state
//! load. Each timing assertion cites its source or says `assumed`.

#[path = "common/protected_mode_machine.rs"]
mod machine;

use cpu_286::{BusStatus, CpuState, CycleSnapshot, IDTR_CACHE, TState};
use machine::*;

/// NOP.
const NOP: u8 = 0x90;
/// IRET.
const IRET: u8 = 0xCF;
/// LOCK prefix.
const LOCK: u8 = 0xF0;
/// STI.
const STI: u8 = 0xFB;
/// CLI.
const CLI: u8 = 0xFA;
/// POPF.
const POPF: u8 = 0x9D;
/// INC BX.
const INCREMENT_BX: u8 = 0x43;
/// PUSH imm16.
const PUSH_IMMEDIATE: u8 = 0x68;
/// MOV AX, [imm16].
const LOAD_AX: u8 = 0xA1;
/// POP SS.
const POP_SS: u8 = 0x17;
/// POP DS.
const POP_DS: u8 = 0x1F;
/// REP prefix.
const REPEAT: u8 = 0xF3;
/// REPNE prefix.
const REPEAT_NOT_EQUAL: u8 = 0xF2;
/// MOVSW.
const MOVE_STRING_WORD: u8 = 0xA5;
/// STOSB.
const STORE_STRING_BYTE: u8 = 0xAA;
/// SCASB.
const SCAN_STRING_BYTE: u8 = 0xAE;
/// SCASW.
const SCAN_STRING_WORD: u8 = 0xAF;
/// XCHG [imm16], AX.
const EXCHANGE_MEMORY_AX: [u8; 2] = [0x87, 0x06];

/// Vector of the external interrupt of the tests.
const EXTERNAL_VECTOR: u8 = 0x20;
/// Real mode segment of the interrupt handlers.
const HANDLER_SEGMENT: u16 = 0x2000;
/// Physical address of the real mode handler of the external interrupt.
const EXTERNAL_HANDLER: u32 = 0x2_0000;
/// Physical address of the real mode NMI handler.
const NMI_HANDLER: u32 = 0x2_0100;
/// Physical address of the real mode single step handler.
const SINGLE_STEP_HANDLER: u32 = 0x2_0200;
/// Offset of the program of a real mode machine.
const REAL_PROGRAM_OFFSET: u16 = 0x0050;
/// Physical address of the stack top of a real mode machine.
const REAL_STACK_TOP: u32 = 0x3_1000;
/// Code segment of a real mode machine.
const REAL_CODE_SEGMENT: u16 = 0x1000;
/// Clock budget of a run with a fixed number of clocks.
const RUN_CLOCKS: usize = 400;
/// Number of idle clocks between the two interrupt acknowledge cycles, [HAR] p.34 and p.37
/// Figure 29, [HRM87] p.3-23.
const ACKNOWLEDGE_IDLE_CLOCKS: usize = 3;
/// Minimum number of idle clocks after the second interrupt acknowledge cycle, [HRM87] p.3-23.
const AFTER_ACKNOWLEDGE_IDLE_CLOCKS: usize = 5;
/// Clocks from the first clock with RESET low to the Ts of the first code fetch. [HRM87] p.3-67
/// gives at least 38 CLK, 19 processor clocks, before it. The exact count is assumed.
const RESET_TO_FIRST_FETCH: usize = 19;
/// Physical address of the first code fetch after RESET.
const RESET_FETCH_ADDRESS: u32 = 0xFF_FFF0;
/// Status nibble while RESET is high: COD/INTA and M/IO low, S1 and S0 high, [HRM87] Table 3-7.
const RESET_STATUS_LINES: u8 = 0b0011;
/// Address lines while RESET is high, [HRM87] Table 3-7.
const RESET_ADDRESS: u32 = 0xFF_FFFF;

/// Returns a real mode machine with IF set and the handlers of the external interrupt, NMI and
/// the single step trap in segment 2000.
fn real_machine(program: &[u8], external: &[u8], nmi: &[u8], single_step: &[u8]) -> Machine {
    let mut machine = Machine::real(program);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    for (vector, address, code) in [
        (u16::from(EXTERNAL_VECTOR), EXTERNAL_HANDLER, external),
        (NMI_VECTOR, NMI_HANDLER, nmi),
        (SINGLE_STEP, SINGLE_STEP_HANDLER, single_step),
    ] {
        machine
            .bus
            .place_word(u32::from(vector) * 4, address as u16);
        machine
            .bus
            .place_word(u32::from(vector) * 4 + 2, HANDLER_SEGMENT);
        machine.bus.place(address, code);
    }
    machine.bus.interrupt_vector = EXTERNAL_VECTOR;
    machine
}

/// Returns the frame of a real mode interrupt at the stack top: IP, CS and FLAGS.
fn real_frame(machine: &Machine) -> [u16; 3] {
    [
        machine.bus.word(REAL_STACK_TOP - 6),
        machine.bus.word(REAL_STACK_TOP - 4),
        machine.bus.word(REAL_STACK_TOP - 2),
    ]
}

/// Returns the snapshot of a clock.
fn at(machine: &Machine, clock: usize) -> CycleSnapshot {
    machine.snapshots[clock]
}

/// Returns the clock of the first Ts at or after a clock.
fn next_start(machine: &Machine, from: usize) -> usize {
    (from..machine.snapshots.len())
        .find(|&clock| at(machine, clock).t_state == TState::Ts)
        .expect("a later bus cycle")
}

/// Returns the clocks with HLDA high.
fn hold_clocks(machine: &Machine) -> Vec<usize> {
    (0..machine.snapshots.len())
        .filter(|&clock| at(machine, clock).hold_acknowledge)
        .collect()
}

/// [HAR] p.5 READY: a Tc that samples READY# inactive repeats, and the cycle ends in the Tc
/// that samples it active. Each wait state adds one clock and keeps the result.
#[test]
fn wait_states_repeat_tc_and_add_their_clocks() {
    let program = [LOAD_AX, 0x00, 0x02, HALT];
    let mut machine = Machine::real(&program);
    machine.bus.place_word(0x0200, 0xBEEF);
    machine.run_for(RUN_CLOCKS);
    let read = machine.cycle_starts(BusStatus::MemoryRead)[0];
    let halt = machine.cycle_starts(BusStatus::HaltOrShutdown)[0];

    let mut waiting = Machine::real(&program);
    waiting.bus.place_word(0x0200, 0xBEEF);
    waiting
        .bus
        .pins
        .not_ready
        .push(read as u64 + 1..read as u64 + 4);
    let state = waiting.run_for(RUN_CLOCKS);
    assert_eq!(state.ax, 0xBEEF);
    assert_eq!(waiting.cycle_starts(BusStatus::MemoryRead)[0], read);
    for clock in read + 1..=read + 4 {
        assert_eq!(at(&waiting, clock).t_state, TState::Tc, "clock {clock}");
    }
    assert_eq!(at(&waiting, read + 4).data, 0xBEEF);
    assert_eq!(waiting.cycle_starts(BusStatus::HaltOrShutdown)[0], halt + 3);
}

/// [HAR] p.36: a halt cycle ends without READY#.
#[test]
fn halt_cycle_ends_without_ready() {
    let mut machine = Machine::real(&[HALT]);
    machine.run_for(RUN_CLOCKS);
    let halt = machine.cycle_starts(BusStatus::HaltOrShutdown)[0];
    let mut waiting = Machine::real(&[HALT]);
    waiting
        .bus
        .pins
        .not_ready
        .push(halt as u64 + 1..RUN_CLOCKS as u64);
    waiting.run_for(RUN_CLOCKS);
    assert_eq!(at(&waiting, halt + 1).t_state, TState::Tc);
    assert_eq!(at(&waiting, halt + 2).t_state, TState::Ti);
}

/// [HAR] p.5 INTR and p.37 Figure 29, [HRM87] p.3-23: INTR with IF set runs two
/// interrupt acknowledge cycles with three idle clocks between them and at least five after
/// the second. LOCK is active in Ts and Tc of each cycle and inactive between them, [HAR] p.30.
/// The vector comes from the second cycle. BHE stays inactive (assumed). The frame holds the IP
/// of the next instruction, [PRM] p.9-2.
#[test]
fn interrupt_request_runs_two_locked_acknowledge_cycles() {
    let mut machine = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(6);
    let state = machine.run();
    let acknowledges = machine.cycle_starts(BusStatus::InterruptAcknowledge);
    assert_eq!(acknowledges.len(), 2);
    let [first, second] = [acknowledges[0], acknowledges[1]];
    assert_eq!(second, first + 2 + ACKNOWLEDGE_IDLE_CLOCKS);
    assert!(next_start(&machine, second + 1) >= second + 2 + AFTER_ACKNOWLEDGE_IDLE_CLOCKS);
    for start in [first, second] {
        assert!(at(&machine, start).lock_active && at(&machine, start + 1).lock_active);
        assert!(!at(&machine, start).bhe_active);
    }
    for clock in first + 2..second {
        assert_eq!(at(&machine, clock).t_state, TState::Ti);
        assert!(!at(&machine, clock).lock_active);
    }
    assert_eq!((state.cs, state.ip), (HANDLER_SEGMENT, 1));
    assert_eq!(state.flags & INTERRUPT_FLAG, 0);
    assert_eq!(
        real_frame(&machine),
        [
            REAL_PROGRAM_OFFSET + 1,
            REAL_CODE_SEGMENT,
            INITIAL_FLAGS | INTERRUPT_FLAG
        ]
    );
}

/// [HAR] p.30: the LOCK output of an interrupt acknowledge cycle ends with its first Tc
/// regardless of the wait states.
#[test]
fn acknowledge_lock_ends_with_the_first_tc() {
    let mut machine = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(6);
    machine.run();
    let first = machine.cycle_starts(BusStatus::InterruptAcknowledge)[0];

    let mut waiting = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    waiting.bus.pins.interrupt_request_from = Some(6);
    waiting
        .bus
        .pins
        .not_ready
        .push(first as u64 + 1..first as u64 + 3);
    let state = waiting.run();
    assert_eq!(state.cs, HANDLER_SEGMENT);
    let levels: Vec<bool> = (first..first + 4)
        .map(|clock| at(&waiting, clock).lock_active)
        .collect();
    assert_eq!(levels, [true, true, false, false]);
    assert_eq!(at(&waiting, first + 3).t_state, TState::Tc);
}

/// [HAR] p.34 and p.37 Figure 29: the three idle clocks between the interrupt acknowledge
/// cycles follow the end of the first cycle, also when it has wait states.
#[test]
fn acknowledge_gap_follows_a_first_cycle_with_wait_states() {
    let mut machine = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(6);
    machine.run();
    let first = machine.cycle_starts(BusStatus::InterruptAcknowledge)[0];

    let mut waiting = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    waiting.bus.pins.interrupt_request_from = Some(6);
    waiting
        .bus
        .pins
        .not_ready
        .push(first as u64 + 1..first as u64 + 3);
    waiting.run();
    let acknowledges = waiting.cycle_starts(BusStatus::InterruptAcknowledge);
    let end = first + 4;
    assert_eq!(acknowledges, [first, end + ACKNOWLEDGE_IDLE_CLOCKS]);
    for clock in end..end + ACKNOWLEDGE_IDLE_CLOCKS {
        assert_eq!(at(&waiting, clock).t_state, TState::Ti, "clock {clock}");
    }
}

/// [HAR] p.30: LOCK of a locked cycle followed by the last cycle of the sequence ends with its
/// first Tc whatever the number of wait states. The read of XCHG with memory runs two wait
/// states, and its write is the last cycle with LOCK inactive.
#[test]
fn locked_read_drops_lock_after_its_first_tc() {
    let program = [
        EXCHANGE_MEMORY_AX[0],
        EXCHANGE_MEMORY_AX[1],
        0x00,
        0x02,
        HALT,
    ];
    let mut machine = Machine::real(&program);
    machine.run_for(RUN_CLOCKS);
    let read = machine.cycle_starts(BusStatus::MemoryRead)[0];

    let mut waiting = Machine::real(&program);
    waiting
        .bus
        .pins
        .not_ready
        .push(read as u64 + 1..read as u64 + 3);
    waiting.run_for(RUN_CLOCKS);
    let levels: Vec<bool> = (read..read + 4)
        .map(|clock| at(&waiting, clock).lock_active)
        .collect();
    assert_eq!(levels, [true, true, false, false]);
    assert_eq!(at(&waiting, read + 3).t_state, TState::Tc);
    let write = waiting.cycle_starts(BusStatus::MemoryWrite)[0];
    assert!(!at(&waiting, write).lock_active && !at(&waiting, write + 1).lock_active);
}

/// [HAR] p.5 INTR: IF clear masks INTR.
#[test]
fn interrupt_request_waits_for_the_interrupt_flag() {
    let mut machine = real_machine(&[NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(0);
    let state = machine.run_to_halt();
    assert!(machine.bus.interrupt_acknowledges.is_empty());
    assert_eq!(state.ip, REAL_PROGRAM_OFFSET + 3);
}

/// STI takes INTR after the next instruction: the boundary decision of STI uses IF of the start
/// of its RNI clock (assumed).
#[test]
fn sti_takes_the_interrupt_after_the_next_instruction() {
    let mut machine = real_machine(&[STI, NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(0);
    machine.run();
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 2);
}

/// A second STI takes INTR at its own boundary: IF is set at the start of its RNI clock
/// (assumed).
#[test]
fn sti_then_sti_takes_the_interrupt_after_the_second_sti() {
    let mut machine = real_machine(&[STI, STI, NOP, HALT], &[HALT], &[], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(0);
    machine.run();
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 2);
}

/// CLI after STI masks INTR before it is taken: the hold clock after CLI chooses the event again
/// with the cleared flag (assumed).
#[test]
fn sti_then_cli_takes_no_interrupt() {
    let mut machine = real_machine(&[STI, CLI, NOP, HALT], &[HALT], &[], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(0);
    let state = machine.run_to_halt();
    assert!(machine.bus.interrupt_acknowledges.is_empty());
    assert_eq!(state.ip, REAL_PROGRAM_OFFSET + 4);
}

/// POPF that sets IF takes INTR after the next instruction, as STI does: the boundary decision
/// of POPF uses IF of the start of its RNI clock (assumed).
#[test]
fn popf_that_sets_if_takes_the_interrupt_after_the_next_instruction() {
    let program = [PUSH_IMMEDIATE, 0x02, 0x02, POPF, NOP, NOP, HALT];
    let mut machine = real_machine(&program, &[HALT], &[], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(0);
    machine.run();
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 5);
}

/// CLI masks INTR at its own boundary: the hold clock after CLI chooses the event again with the
/// cleared flag (assumed).
#[test]
fn cli_masks_the_interrupt_at_its_own_boundary() {
    let mut machine = real_machine(&[CLI, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(0);
    let state = machine.run_to_halt();
    assert!(machine.bus.interrupt_acknowledges.is_empty());
    assert_eq!(state.ip, REAL_PROGRAM_OFFSET + 3);
}

/// [PRM] p.8-73: a move into SS inhibits all interrupts until after the next instruction. A move
/// into DS does not.
#[test]
fn move_to_ss_delays_the_interrupt_by_one_instruction() {
    for (load, frame_ip) in [
        (MOVE_SS_AX, REAL_PROGRAM_OFFSET + 3),
        (MOVE_DS_AX, REAL_PROGRAM_OFFSET + 2),
    ] {
        let program = program(&[&load, &[NOP, NOP, HALT]]);
        let mut machine = real_machine(&program, &[HALT], &[], &[]);
        machine.state.ax = 0x3000;
        machine.bus.pins.interrupt_request_from = Some(0);
        machine.run();
        assert_eq!(real_frame(&machine)[0], frame_ip, "{load:02X?}");
    }
}

/// [PRM] p.8-83: POP SS inhibits all interrupts including NMI until after the next instruction.
/// POP DS does not.
#[test]
fn pop_ss_delays_nmi_by_one_instruction() {
    for (pop, frame_ip) in [
        (POP_SS, REAL_PROGRAM_OFFSET + 2),
        (POP_DS, REAL_PROGRAM_OFFSET + 1),
    ] {
        let mut machine = real_machine(&[pop, NOP, NOP, HALT], &[], &[HALT], &[]);
        machine.state.sp = 0x0FFE;
        machine.bus.place_word(REAL_STACK_TOP - 2, 0x3000);
        machine.bus.pins.nmi.push(0..4);
        machine.run();
        assert_eq!(real_frame(&machine)[0], frame_ip, "{pop:02X}");
    }
}

/// [PRM] p.8-73 and p.9-14: a move into SS also inhibits the single step trap. The trap follows
/// the next instruction.
#[test]
fn move_to_ss_with_tf_traps_after_the_next_instruction() {
    let program = program(&[&MOVE_SS_AX, &[NOP, NOP, HALT]]);
    let mut machine = real_machine(&program, &[], &[], &[HALT]);
    machine.state.ax = 0x3000;
    machine.state.flags = INITIAL_FLAGS | TRAP_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs, u32::from(state.ip)),
        (HANDLER_SEGMENT, (SINGLE_STEP_HANDLER & 0xFFFF) + 1)
    );
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 3);
}

/// [PRM] p.B-93 REP: the repeated string instruction takes a pending interrupt between its
/// iterations. The frame holds the IP of its first byte, CX counts the moved words, and the
/// instruction continues after IRET.
#[test]
fn repeated_move_takes_an_interrupt_between_iterations() {
    let program = [REPEAT, MOVE_STRING_WORD, HALT];
    let mut machine = real_machine(&program, &[IRET], &[], &[]);
    machine.state.cx = 40;
    machine.state.ds = 0x4000;
    machine.state.es = 0x5000;
    machine.state = machine.state.with_real_mode_caches();
    for index in 0..40u32 {
        machine
            .bus
            .place_word(0x4_0000 + 2 * index, 0x1000 + index as u16);
    }
    machine.bus.pins.interrupt_request_from = Some(60);
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert_eq!(state.cx, 0);
    for index in 0..40u32 {
        assert_eq!(
            machine.bus.word(0x5_0000 + 2 * index),
            0x1000 + index as u16
        );
    }
    let pushes: Vec<Write> = machine
        .bus
        .memory_writes()
        .into_iter()
        .filter(|write| write.address == REAL_STACK_TOP - 6)
        .collect();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].value, REAL_PROGRAM_OFFSET);
}

/// [PRM] p.B-93 and p.9-14: the single step trap is an internal interrupt, and the repeated
/// string instruction takes it after each iteration (assumed). The frame holds the IP of the
/// first byte, also after the last iteration, and the instruction continues after IRET. The
/// restart with CX zero moves nothing and traps after the instruction.
#[test]
fn repeated_move_with_tf_traps_after_each_iteration() {
    let program = [REPEAT, MOVE_STRING_WORD, POPF, HALT];
    let mut machine = real_machine(&program, &[], &[], &[INCREMENT_BX, IRET]);
    machine.state.cx = 5;
    machine.state.ds = 0x4000;
    machine.state.es = 0x5000;
    machine.state.sp = 0x0FFE;
    machine.state.flags = INITIAL_FLAGS | TRAP_FLAG;
    machine.state = machine.state.with_real_mode_caches();
    machine.bus.place_word(REAL_STACK_TOP - 2, INITIAL_FLAGS);
    for index in 0..5u32 {
        machine
            .bus
            .place_word(0x4_0000 + 2 * index, 0x1000 + index as u16);
    }
    let state = machine.run_to_halt();
    assert_eq!(state.cx, 0);
    for index in 0..5u32 {
        assert_eq!(
            machine.bus.word(0x5_0000 + 2 * index),
            0x1000 + index as u16
        );
    }
    let returns: Vec<u16> = machine
        .bus
        .memory_writes()
        .into_iter()
        .filter(|write| write.address == REAL_STACK_TOP - 8)
        .map(|write| write.value)
        .collect();
    let mut expected = vec![REAL_PROGRAM_OFFSET; 5];
    expected.push(REAL_PROGRAM_OFFSET + 2);
    assert_eq!(returns, expected);
    assert_eq!(state.bx, 7);
}

/// Returns a real mode machine that runs the repeated string `opcode` with the prefix
/// `prefix` on CX elements at ES:0000 and DS:0000 with an interrupt request from clock 0.
fn interrupted_repeat_machine(prefix: u8, opcode: u8, count: u16) -> Machine {
    let mut machine = real_machine(&[prefix, opcode, HALT], &[IRET], &[], &[]);
    machine.state.cx = count;
    machine.state.ds = 0x4000;
    machine.state.es = 0x5000;
    machine.state = machine.state.with_real_mode_caches();
    machine.bus.pins.interrupt_request_from = Some(0);
    machine
}

/// [PRM] p.B-93 REP: REP STOSB takes the interrupt after its first byte and continues with
/// the whole count after IRET, also with a count above FF.
#[test]
fn repeated_byte_store_keeps_its_count_across_an_interrupt() {
    let mut machine = interrupted_repeat_machine(REPEAT, STORE_STRING_BYTE, 0x0101);
    machine.state.ax = 0x005A;
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert_eq!((state.cx, state.di), (0, 0x0101));
    assert!((0..0x0101).all(|offset| machine.bus.memory[0x5_0000 + offset] == 0x5A));
}

/// [PRM] p.B-93 REP: REPE SCASB with equal elements takes the interrupt and continues after
/// IRET, also when the count left is FF.
#[test]
fn repeated_equal_byte_scan_continues_after_an_interrupt() {
    let mut machine = interrupted_repeat_machine(REPEAT, SCAN_STRING_BYTE, 0x0100);
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert_eq!((state.cx, state.di), (0, 0x0100));
}

/// [PRM] p.B-93 REPNE: REPNE SCASW with unequal elements takes the interrupt and continues
/// after IRET.
#[test]
fn repeated_not_equal_word_scan_continues_after_an_interrupt() {
    let mut machine = interrupted_repeat_machine(REPEAT_NOT_EQUAL, SCAN_STRING_WORD, 0x0010);
    machine.state.ax = 0x1234;
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert_eq!((state.cx, state.di), (0, 0x0020));
}

/// [HAR] p.5 NMI and [PRM] p.9-3: NMI enters vector 2 regardless of IF. A second NMI during the
/// handler waits until IRET and enters before the next instruction of the program.
#[test]
fn nmi_waits_for_iret_of_its_handler() {
    let handler = [INCREMENT_BX, NOP, NOP, NOP, NOP, IRET];
    let mut machine = real_machine(&[NOP, NOP, NOP, NOP, HALT], &[], &handler, &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.nmi = vec![4..8, 40..44];
    let state = machine.run_to_halt();
    assert_eq!(state.bx, 2);
    let returns: Vec<u16> = machine
        .bus
        .memory_writes()
        .into_iter()
        .filter(|write| write.address == REAL_STACK_TOP - 6)
        .map(|write| write.value)
        .collect();
    assert_eq!(returns, [REAL_PROGRAM_OFFSET + 1, REAL_PROGRAM_OFFSET + 1]);
}

/// [HAR] p.5 NMI: NMI is edge triggered. A held level enters the handler once.
#[test]
fn nmi_is_edge_triggered() {
    let handler = [INCREMENT_BX, IRET];
    let mut machine = real_machine(&[NOP, NOP, NOP, NOP, HALT], &[], &handler, &[]);
    machine.bus.pins.nmi.push(4..RUN_CLOCKS as u64);
    let state = machine.run_to_halt();
    assert_eq!(state.bx, 1);
}

/// [PRM] p.9-14: TF traps after each instruction. The trap clears TF, and IRET restores it for
/// the next instruction. An instruction that starts with TF set traps after it, also when it
/// clears TF.
#[test]
fn single_step_traps_after_each_instruction() {
    let program = [NOP, NOP, POPF, HALT];
    let mut machine = real_machine(&program, &[], &[], &[INCREMENT_BX, IRET]);
    machine.state.flags = INITIAL_FLAGS | TRAP_FLAG;
    machine.state.sp = 0x0FFE;
    machine.bus.place_word(REAL_STACK_TOP - 2, INITIAL_FLAGS);
    let state = machine.run_to_halt();
    assert_eq!(state.bx, 3);
    let returns: Vec<u16> = machine
        .bus
        .memory_writes()
        .chunks(3)
        .map(|frame| frame[2].value)
        .collect();
    assert_eq!(
        returns,
        [
            REAL_PROGRAM_OFFSET + 1,
            REAL_PROGRAM_OFFSET + 2,
            REAL_PROGRAM_OFFSET + 3
        ]
    );
}

/// [PRM] p.9-14: after POPF sets TF, the trap follows the next instruction.
#[test]
fn popf_that_sets_tf_traps_after_the_next_instruction() {
    let program = [PUSH_IMMEDIATE, 0x02, 0x01, POPF, NOP, NOP, HALT];
    let mut machine = real_machine(&program, &[], &[], &[HALT]);
    machine.state.flags = INITIAL_FLAGS;
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs, u32::from(state.ip)),
        (HANDLER_SEGMENT, (SINGLE_STEP_HANDLER & 0xFFFF) + 1)
    );
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 5);
}

/// [PRM] p.9-3: the NMI mask ends with the IRET of a protected mode handler. A second NMI
/// during the handler enters before the next instruction of the program.
#[test]
fn nmi_mask_ends_with_a_protected_mode_iret() {
    let mut machine = Machine::protected(&[NOP, NOP, NOP, NOP, HALT]);
    let offset = handler_offset(NMI_VECTOR);
    machine
        .bus
        .gate(NMI_VECTOR, INTERRUPT_GATE, 0, HANDLER_SELECTOR, offset);
    let handler = [INCREMENT_BX, NOP, NOP, NOP, NOP, NOP, NOP, IRET];
    machine
        .bus
        .place(HANDLER_BASE + u32::from(offset), &handler);
    machine.bus.pins.nmi = vec![4..8, 70..74];
    let state = machine.run_to_halt();
    assert_eq!(state.bx, 2);
    let returns: Vec<u16> = machine
        .bus
        .memory_writes()
        .into_iter()
        .filter(|write| write.address == STACK_BASE + u32::from(STACK_POINTER) - 6)
        .map(|write| write.value)
        .collect();
    assert_eq!(returns, [PROGRAM_OFFSET + 1, PROGRAM_OFFSET + 1]);
}

/// Returns a protected mode machine with IF set whose INTR runs the HLT of the handler of the
/// external vector, and whose gate of an event vector is a trap gate.
fn protected_event_machine(trap_vector: u16) -> Machine {
    let mut machine = Machine::protected(&[NOP, NOP, HALT]);
    let external = u16::from(EXTERNAL_VECTOR);
    machine.bus.gate(
        external,
        INTERRUPT_GATE,
        0,
        HANDLER_SELECTOR,
        handler_offset(external),
    );
    machine.bus.gate(
        trap_vector,
        TRAP_GATE,
        0,
        HANDLER_SELECTOR,
        handler_offset(trap_vector),
    );
    machine
        .bus
        .place(HANDLER_BASE + u32::from(handler_offset(external)), &[HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.interrupt_vector = EXTERNAL_VECTOR;
    machine.bus.pins.interrupt_request_from = Some(0);
    machine
}

/// Returns the IP, CS and FLAGS words of two stacked protected mode frames, the newer first.
fn protected_frames(machine: &Machine, state: &CpuState) -> [u16; 6] {
    let top = STACK_BASE + u32::from(state.sp);
    core::array::from_fn(|index| machine.bus.word(top + 2 * index as u32))
}

/// [PRM] p.9-14 and p.9-9 Table 9-4: the single step trap goes before a pending INTR. INTR
/// enters before the first instruction of the trap handler, whose trap gate keeps IF.
#[test]
fn single_step_goes_before_a_pending_interrupt_request() {
    let mut machine = protected_event_machine(SINGLE_STEP);
    machine.state.flags |= TRAP_FLAG;
    let state = machine.run_to_halt();
    let external = u16::from(EXTERNAL_VECTOR);
    assert_eq!(
        (state.cs, state.ip),
        (HANDLER_SELECTOR, handler_offset(external) + 1)
    );
    assert_eq!(
        protected_frames(&machine, &state),
        [
            handler_offset(SINGLE_STEP),
            HANDLER_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG,
            PROGRAM_OFFSET + 1,
            CODE_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG | TRAP_FLAG
        ]
    );
}

/// [PRM] p.9-3 and p.9-9 Table 9-4: NMI goes before a pending INTR. INTR enters before the
/// first instruction of the NMI handler, whose trap gate keeps IF.
#[test]
fn nmi_goes_before_a_pending_interrupt_request() {
    let mut machine = protected_event_machine(NMI_VECTOR);
    machine.bus.pins.nmi.push(0..4);
    let state = machine.run_to_halt();
    assert_eq!(
        protected_frames(&machine, &state),
        [
            handler_offset(NMI_VECTOR),
            HANDLER_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG,
            PROGRAM_OFFSET + 1,
            CODE_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG
        ]
    );
}

/// [HAR] p.14: INTR with IF set ends the halt, and the frame holds the IP after HLT.
#[test]
fn halt_ends_with_an_interrupt_request() {
    let mut machine = real_machine(&[HALT, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(40);
    let state = machine.run_for(RUN_CLOCKS);
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert_eq!((state.cs, state.ip), (HANDLER_SEGMENT, 1));
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 1);
}

/// [HAR] p.14 and p.36: without IF the halt ignores INTR, and NMI ends it.
#[test]
fn halt_without_the_interrupt_flag_ends_with_nmi() {
    let mut machine = real_machine(&[HALT, NOP, HALT], &[HALT], &[HALT], &[]);
    machine.state.flags = INITIAL_FLAGS;
    machine.bus.pins.interrupt_request_from = Some(20);
    machine.bus.pins.nmi.push(60..64);
    let state = machine.run_for(RUN_CLOCKS);
    assert!(machine.bus.interrupt_acknowledges.is_empty());
    assert_eq!(
        (state.cs, u32::from(state.ip)),
        (HANDLER_SEGMENT, (NMI_HANDLER & 0xFFFF) + 1)
    );
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 1);
}

/// [HAR] p.36 and [PRM] p.9-10: INTR does not end the shutdown, and NMI ends it. The IDT covers
/// vectors 0 to 2: the #GP of a bad selector, its #GP on the IDT limit and the double fault on
/// it shut down.
#[test]
fn shutdown_ends_with_nmi_only() {
    let program = program(&[&move_ax(OUTSIDE_SELECTOR), &MOVE_DS_AX, &[HALT]]);
    let mut machine = Machine::protected(&program);
    machine.state.caches[IDTR_CACHE].limit = 3 * 8 - 1;
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.place(
        HANDLER_BASE + u32::from(handler_offset(NMI_VECTOR)),
        &[HALT],
    );
    machine.bus.interrupt_vector = EXTERNAL_VECTOR;
    machine.bus.pins.interrupt_request_from = Some(150);
    machine.bus.pins.nmi.push(250..254);
    let state = machine.run_for(RUN_CLOCKS);
    assert!(machine.bus.interrupt_acknowledges.is_empty());
    assert_eq!(machine.bus.halt_cycles, [0, HALT_ADDRESS_A1]);
    assert!(machine.cycle_starts(BusStatus::HaltOrShutdown)[0] < 150);
    assert_eq!(
        (state.cs, state.ip),
        (HANDLER_SELECTOR, handler_offset(NMI_VECTOR) + 1)
    );
    let frame_flags = machine.bus.word(STACK_BASE + u32::from(state.sp) + 4);
    assert_ne!(
        frame_flags & INTERRUPT_FLAG,
        0,
        "IF stays set in the shutdown"
    );
}

/// [HRM87] p.3-67 and Table 3-7: RESET idles the bus with A23-A0, S1 and S0 high and M/IO,
/// COD/INTA, BHE, LOCK and HLDA inactive, ignores NMI, and the first code fetch at FFFFF0
/// starts 19 clocks after its release (the count is assumed).
#[test]
fn reset_idles_the_bus_and_restarts_at_ffff0() {
    let mut machine = real_machine(&[NOP, NOP, NOP, NOP, NOP, NOP, HALT], &[], &[HALT], &[]);
    machine.bus.place(RESET_FETCH_ADDRESS, &[HALT]);
    machine.bus.pins.reset.push(10..10 + RESET_PULSE_CLOCKS);
    machine.bus.pins.nmi.push(14..18);
    let release = 10 + RESET_PULSE_CLOCKS as usize;
    let state = machine.run_for(RUN_CLOCKS);
    for clock in 10..release {
        let snapshot = at(&machine, clock);
        assert_eq!(snapshot.t_state, TState::Ti);
        assert_eq!(snapshot.address, RESET_ADDRESS);
        assert_eq!(snapshot.bus_status, RESET_STATUS_LINES);
        assert!(!snapshot.bhe_active && !snapshot.lock_active && !snapshot.hold_acknowledge);
    }
    let first_fetch = next_start(&machine, release);
    assert_eq!(first_fetch, release + RESET_TO_FIRST_FETCH);
    assert_eq!(at(&machine, first_fetch).address, RESET_FETCH_ADDRESS);
    assert_eq!((state.cs, state.ip), (0xF000, 0xFFF1));
    assert_eq!(machine.bus.halt_cycles, [HALT_ADDRESS_A1]);
}

/// HLT with TF set traps at once after its halt cycle and ends the halt state (assumed). The
/// frame holds the IP after HLT.
#[test]
fn halt_with_tf_traps_after_the_halt_cycle() {
    let mut machine = real_machine(&[HALT, HALT], &[], &[], &[HALT]);
    machine.state.flags = INITIAL_FLAGS | TRAP_FLAG;
    let state = machine.run_for(RUN_CLOCKS);
    assert_eq!(machine.bus.halt_cycles, [HALT_ADDRESS_A1, HALT_ADDRESS_A1]);
    assert_eq!(
        (state.cs, u32::from(state.ip)),
        (HANDLER_SEGMENT, (SINGLE_STEP_HANDLER & 0xFFFF) + 1)
    );
    assert_eq!(real_frame(&machine)[0], REAL_PROGRAM_OFFSET + 1);
}

/// [HRM87] p.3-67: NMI is not recognized during the internal reset. A pulse after the release
/// and before the end of the reset routine is lost, and the first fetch is at FFFFF0.
#[test]
fn nmi_pulse_in_the_reset_routine_is_ignored() {
    let mut machine = real_machine(&[NOP, NOP, NOP, NOP, NOP, NOP, HALT], &[], &[HALT], &[]);
    machine.bus.place(RESET_FETCH_ADDRESS, &[HALT]);
    machine.bus.pins.reset.push(10..10 + RESET_PULSE_CLOCKS);
    let release = 10 + RESET_PULSE_CLOCKS;
    machine.bus.pins.nmi.push(release + 2..release + 6);
    let state = machine.run_for(RUN_CLOCKS);
    let first_fetch = next_start(&machine, release as usize);
    assert_eq!(first_fetch, release as usize + RESET_TO_FIRST_FETCH);
    assert_eq!(at(&machine, first_fetch).address, RESET_FETCH_ADDRESS);
    assert_eq!((state.cs, state.ip), (0xF000, 0xFFF1));
    assert_eq!(machine.bus.halt_cycles, [HALT_ADDRESS_A1]);
}

/// [HRM87] p.3-67 and [HAR] p.5: NMI held high across RESET gives no rising edge after the
/// release, and the core takes no NMI.
#[test]
fn nmi_held_across_reset_is_not_taken() {
    let mut machine = real_machine(&[NOP, NOP, NOP, NOP, NOP, NOP, HALT], &[], &[HALT], &[]);
    machine.bus.place(RESET_FETCH_ADDRESS, &[HALT]);
    machine.bus.pins.reset.push(10..10 + RESET_PULSE_CLOCKS);
    machine.bus.pins.nmi.push(12..RUN_CLOCKS as u64);
    let state = machine.run_for(RUN_CLOCKS);
    assert_eq!((state.cs, state.ip), (0xF000, 0xFFF1));
    assert_eq!(machine.bus.halt_cycles, [HALT_ADDRESS_A1]);
}

/// [P849] col. 13, l. 1-11 and [HRM87] p.3-64: HOLD on an idle bus gives HLDA after two clocks.
/// After HOLD falls, HLDA falls one clock later, and the next Ts follows one clock after that.
#[test]
fn hold_releases_an_idle_bus_and_returns_it() {
    let mut machine = Machine::real(&[HALT]);
    machine.run_for(RUN_CLOCKS);
    let halt = machine.cycle_starts(BusStatus::HaltOrShutdown)[0];
    let request = halt as u64 + 6;
    let mut held = Machine::real(&[HALT]);
    held.bus.pins.hold.push(request..request + 10);
    held.run_for(RUN_CLOCKS);
    let clocks = hold_clocks(&held);
    let request = request as usize;
    assert_eq!(clocks.first(), Some(&(request + 2)));
    assert_eq!(clocks.last(), Some(&(request + 10)));
    assert_eq!(at(&held, request + 11).t_state, TState::Th);
    assert!(!at(&held, request + 11).hold_acknowledge);
}

/// [HAR] p.36 and [P849] col. 12, l. 57-68: HOLD takes the bus after the current cycle, with one
/// idle clock after its Tc, and the next cycle starts after the release.
#[test]
fn hold_takes_the_bus_after_the_current_cycle() {
    let program = [NOP, NOP, NOP, NOP, NOP, NOP, NOP, NOP, HALT];
    let mut machine = Machine::real(&program);
    machine.run_for(RUN_CLOCKS);
    let fetch = machine.cycle_starts(BusStatus::CodeRead)[1];
    let request = fetch as u64;
    let mut held = Machine::real(&program);
    held.bus.pins.hold.push(request..request + 6);
    let state = held.run_for(RUN_CLOCKS);
    let clocks = hold_clocks(&held);
    assert_eq!(at(&held, fetch + 1).t_state, TState::Tc);
    assert_eq!(at(&held, fetch + 2).t_state, TState::Ti);
    assert_eq!(clocks.first(), Some(&(fetch + 3)));
    let release = request as usize + 6;
    assert_eq!(clocks.last(), Some(&release));
    assert_eq!(next_start(&held, release), release + 2);
    assert_eq!(state.ip, REAL_PROGRAM_OFFSET + program.len() as u16);
}

/// [HAR] p.36: HOLD waits for the end of a locked sequence. XCHG with memory locks its read and
/// write, [PRM] p.C-2.
#[test]
fn hold_waits_for_a_locked_exchange() {
    let program = [
        EXCHANGE_MEMORY_AX[0],
        EXCHANGE_MEMORY_AX[1],
        0x00,
        0x02,
        HALT,
    ];
    let mut machine = Machine::real(&program);
    machine.run_for(RUN_CLOCKS);
    let read = machine.cycle_starts(BusStatus::MemoryRead)[0];
    let write = machine.cycle_starts(BusStatus::MemoryWrite)[0];
    let mut held = Machine::real(&program);
    held.bus.pins.hold.push(read as u64..read as u64 + 12);
    held.run_for(RUN_CLOCKS);
    assert_eq!(held.cycle_starts(BusStatus::MemoryRead)[0], read);
    assert_eq!(held.cycle_starts(BusStatus::MemoryWrite)[0], write);
    assert_eq!(hold_clocks(&held).first(), Some(&(write + 3)));
}

/// [HAR] p.36: HOLD waits for the interrupt acknowledge sequence. The lock of the real mode
/// sequence ends with the push of FLAGS, LOCK_END of word 23F.
#[test]
fn hold_waits_for_the_interrupt_acknowledge_sequence() {
    let mut machine = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    machine.bus.pins.interrupt_request_from = Some(6);
    machine.run();
    let first = machine.cycle_starts(BusStatus::InterruptAcknowledge)[0];
    let push = machine.cycle_starts(BusStatus::MemoryWrite)[0];

    let mut held = real_machine(&[NOP, NOP, NOP, HALT], &[HALT], &[], &[]);
    held.bus.pins.interrupt_request_from = Some(6);
    held.bus.pins.hold.push(first as u64..first as u64 + 30);
    held.run_for(RUN_CLOCKS);
    assert_eq!(held.cycle_starts(BusStatus::InterruptAcknowledge)[0], first);
    assert_eq!(held.cycle_starts(BusStatus::MemoryWrite)[0], push);
    assert_eq!(hold_clocks(&held).first(), Some(&(push + 3)));
}

/// Returns a machine that runs REP MOVSW with an interrupt request between its
/// iterations, READY# inactive in every third clock and HOLD inside the string.
fn interrupted_string_machine() -> Machine {
    let mut machine = real_machine(&[REPEAT, MOVE_STRING_WORD, HALT], &[IRET], &[], &[]);
    machine.state.cx = 12;
    machine.state.ds = 0x4000;
    machine.state.es = 0x5000;
    machine.state = machine.state.with_real_mode_caches();
    for index in 0..12u32 {
        machine
            .bus
            .place_word(0x4_0000 + 2 * index, 0x2000 + index as u16);
    }
    machine.bus.pins.interrupt_request_from = Some(40);
    machine.bus.pins.not_ready = (0..400).step_by(3).map(|clock| clock..clock + 1).collect();
    machine.bus.pins.hold.push(100..108);
    machine
}

/// A save at every clock of REP MOVSW with wait states, an interrupt acknowledge and
/// HOLD restores into a fresh core that runs on like the core without the restore.
#[test]
fn repeated_move_with_interrupt_waits_and_hold_restores_at_every_clock() {
    let mut machine = interrupted_string_machine();
    machine.run_to_halt();
    assert_eq!(machine.bus.interrupt_acknowledges.len(), 2);
    assert!(!hold_clocks(&machine).is_empty());
    let clocks = clocks_to_end(interrupted_string_machine, &[], 4);
    assert_restore_at_every_clock(interrupted_string_machine, clocks);
}

/// `clock` and `clock_with_snapshot` leave the core in the same saved state after every clock
/// of REP MOVSW with wait states, an interrupt acknowledge and HOLD.
#[test]
fn clock_without_snapshot_saves_the_state_of_clock_with_snapshot() {
    let clocks = clocks_to_end(interrupted_string_machine, &[], 4);
    let mut capturing = interrupted_string_machine();
    let mut plain = interrupted_string_machine();
    capturing.cpu.load_state(&capturing.state);
    plain.cpu.load_state(&plain.state);
    let mut wait_states = 0;
    let mut previous_t_state = TState::Ti;
    for clock in 0..clocks {
        let snapshot = capturing.cpu.clock_with_snapshot(&mut capturing.bus);
        plain.cpu.clock(&mut plain.bus);
        assert!(
            save_state::encode_runtime_state(&plain.cpu.capture_state())
                == save_state::encode_runtime_state(&capturing.cpu.capture_state()),
            "clock {clock}"
        );
        wait_states +=
            usize::from(previous_t_state == TState::Tc && snapshot.t_state == TState::Tc);
        previous_t_state = snapshot.t_state;
        capturing.snapshots.push(snapshot);
    }
    assert!(capturing.bus.halted && plain.bus.halted);
    assert!(wait_states > 0);
    assert!(!hold_clocks(&capturing).is_empty());
    assert_eq!(capturing.bus.interrupt_acknowledges.len(), 2);
    assert_eq!(plain.bus.interrupt_acknowledges.len(), 2);
}

/// Returns a machine that runs a locked exchange with memory with READY# inactive in every
/// third clock.
fn locked_exchange_machine() -> Machine {
    let mut machine = Machine::real(&[
        LOCK,
        EXCHANGE_MEMORY_AX[0],
        EXCHANGE_MEMORY_AX[1],
        0x00,
        0x02,
        HALT,
    ]);
    machine.state.ax = 0x1234;
    machine.bus.place_word(0x0200, 0xABCD);
    machine.bus.pins.not_ready = (0..400).step_by(3).map(|clock| clock..clock + 1).collect();
    machine
}

/// A save at every clock of a locked exchange with wait states restores into a fresh core that
/// runs on like the core without the restore.
#[test]
fn locked_exchange_with_waits_restores_at_every_clock() {
    let mut machine = locked_exchange_machine();
    let state = machine.run_to_halt();
    assert_eq!((state.ax, machine.bus.word(0x0200)), (0xABCD, 0x1234));
    assert!(
        machine
            .snapshots
            .iter()
            .any(|snapshot| snapshot.lock_active)
    );
    let clocks = clocks_to_end(locked_exchange_machine, &[], 4);
    assert_restore_at_every_clock(locked_exchange_machine, clocks);
}

/// IDIV BX, MOV CX,1234, six INC CX and HLT. The long divide lets the code queue fill while the
/// prefetches run wait states.
const DIVIDE_AND_COUNT: [u8; 12] = [
    0xF7, 0xFB, 0xB9, 0x34, 0x12, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, HALT,
];

/// Returns a machine that runs `DIVIDE_AND_COUNT` with DX:AX = FFFF:9234, BX = 7 and READY#
/// inactive in the clocks of `not_ready`.
fn divide_and_count_machine(not_ready: Vec<core::ops::Range<u64>>) -> Machine {
    let mut machine = Machine::real(&DIVIDE_AND_COUNT);
    machine.state.ax = 0x9234;
    machine.state.dx = 0xFFFF;
    machine.state.bx = 7;
    machine.bus.pins.not_ready = not_ready;
    machine
}

/// Returns the clock ranges of one READY# inactive clock at every `period` clocks from
/// `first` on.
fn every_nth_clock(first: u64, period: usize) -> Vec<core::ops::Range<u64>> {
    (first..RUN_CLOCKS as u64)
        .step_by(period)
        .map(|clock| clock..clock + 1)
        .collect()
}

/// A prefetch is requested when at least two bytes of the 6 byte queue are empty, [HRM87]. The
/// bytes of a prefetch that runs wait states count as occupied. Wait states then change only
/// the timing: the registers at the halt equal the run without waits, and the queue never
/// holds more than six bytes.
#[test]
fn prefetch_wait_states_keep_the_code_queue_within_its_size() {
    let mut reference = divide_and_count_machine(Vec::new());
    let expected = reference.run_to_halt();
    assert_eq!(
        (expected.ax, expected.dx, expected.cx),
        (0xF051, 0xFFFD, 0x123A)
    );
    let patterns = [
        every_nth_clock(0, 3),
        every_nth_clock(1, 3),
        every_nth_clock(2, 3),
        every_nth_clock(0, 2),
        every_nth_clock(1, 4),
        (0..RUN_CLOCKS as u64)
            .step_by(5)
            .map(|clock| clock..clock + 3)
            .collect(),
    ];
    for (index, not_ready) in patterns.into_iter().enumerate() {
        let mut machine = divide_and_count_machine(not_ready);
        let state = machine.run_to_halt();
        assert_eq!(state, expected, "pattern {index}");
    }
}

/// Carry flag.
const CARRY_FLAG: u16 = 1 << 0;
/// Parity flag.
const PARITY_FLAG: u16 = 1 << 2;
/// Sign flag.
const SIGN_FLAG: u16 = 1 << 7;
/// Overflow flag.
const OVERFLOW_FLAG: u16 = 1 << 11;
/// Arithmetic flags of the condition tests: CF, PF, ZF, SF and OF.
const CONDITION_FLAGS: u16 = CARRY_FLAG | PARITY_FLAG | ZERO_FLAG | SIGN_FLAG | OVERFLOW_FLAG;
/// Short displacement of the transfer tests: the target FFF2 differs from the instruction
/// address 0050 in the high byte.
const SHORT_DISPLACEMENT: u8 = 0xA0;
/// Target of a short transfer at 0050 with `SHORT_DISPLACEMENT`.
const SHORT_TARGET: u16 = 0xFFF2;
/// Target of the near transfers and returns.
const NEAR_TARGET: u16 = 0x1234;
/// Physical address of the stack top of the real mode machine.
const REAL_STACK_BASE: u32 = 0x3_0000;
/// Clocks over which the event sweeps raise their request.
const SWEEP_CLOCKS: u64 = 80;

/// A control transfer at 0050 with its start state and the IP of the next instruction.
struct Transfer {
    /// Name in the failure messages.
    name: String,
    /// Code at 0050.
    program: Vec<u8>,
    /// Arithmetic flags at the start.
    flags: u16,
    /// CX at the start.
    count: u16,
    /// Word at the stack top at the start.
    stack_word: u16,
    /// IP of the instruction behind the transfer.
    next_ip: u16,
}

/// Returns a real mode machine with a HLT at the next IP of `transfer` and a HLT as every
/// handler.
fn transfer_machine(transfer: &Transfer, extra_flags: u16) -> Machine {
    let mut machine = real_machine(&transfer.program, &[HALT], &[HALT], &[HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | extra_flags | transfer.flags;
    machine.state.cx = transfer.count;
    machine.bus.place_word(REAL_STACK_TOP, transfer.stack_word);
    machine
        .bus
        .place(0x1_0000 + u32::from(transfer.next_ip), &[HALT]);
    machine
}

/// Runs a machine to its first HLT and returns the IP of the interrupt frame when a handler
/// runs.
fn pushed_ip(machine: &mut Machine) -> Option<u16> {
    let state = machine.run_to_halt();
    (state.cs == HANDLER_SEGMENT).then(|| machine.bus.word(REAL_STACK_BASE + u32::from(state.sp)))
}

/// Asserts that an INTR and an NMI raised at every clock of a sweep and a single step trap
/// push 0050 or the next IP of `transfer`, and that both requests reach the boundary behind
/// the transfer.
fn assert_events_push_the_next_ip(transfer: &Transfer) {
    let name = &transfer.name;
    let allowed = [REAL_PROGRAM_OFFSET, transfer.next_ip];
    for nmi in [false, true] {
        let mut behind = 0;
        for clock in 0..SWEEP_CLOCKS {
            let mut machine = transfer_machine(transfer, 0);
            if nmi {
                machine.bus.pins.nmi.push(clock..RUN_CLOCKS as u64);
            } else {
                machine.bus.pins.interrupt_request_from = Some(clock);
            }
            if let Some(ip) = pushed_ip(&mut machine) {
                assert!(
                    allowed.contains(&ip),
                    "{name}: NMI {nmi}, request at clock {clock} pushes IP {ip:04X}"
                );
                behind += usize::from(ip == transfer.next_ip);
            }
        }
        assert!(
            behind > 0,
            "{name}: NMI {nmi} never reaches the boundary behind"
        );
    }
    let mut machine = transfer_machine(transfer, TRAP_FLAG);
    assert_eq!(
        pushed_ip(&mut machine),
        Some(transfer.next_ip),
        "{name}: single step"
    );
}

/// Returns true when the condition of a Jcc opcode holds for `flags`.
fn condition_holds(opcode: u8, flags: u16) -> bool {
    let flag = |mask: u16| flags & mask != 0;
    let condition = match (opcode >> 1) & 7 {
        0 => flag(OVERFLOW_FLAG),
        1 => flag(CARRY_FLAG),
        2 => flag(ZERO_FLAG),
        3 => flag(CARRY_FLAG) || flag(ZERO_FLAG),
        4 => flag(SIGN_FLAG),
        5 => flag(PARITY_FLAG),
        6 => flag(SIGN_FLAG) != flag(OVERFLOW_FLAG),
        _ => flag(ZERO_FLAG) || (flag(SIGN_FLAG) != flag(OVERFLOW_FLAG)),
    };
    condition != (opcode & 1 != 0)
}

/// [PRM] p.9-3: an interrupt at an instruction boundary pushes the address of the next
/// instruction. Every Jcc, taken and not taken, with a target that differs from the
/// instruction address in the high byte, leaves that address for an INTR, an NMI and a single
/// step trap behind it.
#[test]
fn events_behind_a_conditional_jump_push_the_next_instruction() {
    let flag_sets = [0, CONDITION_FLAGS, CONDITION_FLAGS & !OVERFLOW_FLAG];
    for opcode in 0x70..=0x7F_u8 {
        let mut outcomes = [false; 2];
        for flags in flag_sets {
            let taken = condition_holds(opcode, flags);
            outcomes[usize::from(taken)] = true;
            assert_events_push_the_next_ip(&Transfer {
                name: format!("Jcc {opcode:02X} flags {flags:04X}"),
                program: vec![opcode, SHORT_DISPLACEMENT, HALT],
                flags,
                count: 0,
                stack_word: 0,
                next_ip: if taken {
                    SHORT_TARGET
                } else {
                    REAL_PROGRAM_OFFSET + 2
                },
            });
        }
        assert_eq!(
            outcomes,
            [true, true],
            "Jcc {opcode:02X} taken and not taken"
        );
    }
}

/// [PRM] p.9-3: the short and near transfers, the loops and the near returns leave the
/// address of the next instruction for an INTR, an NMI and a single step trap behind them.
#[test]
fn events_behind_short_and_near_transfers_push_the_next_instruction() {
    let short = |name: &str, opcode: u8, flags: u16, count: u16, taken: bool| Transfer {
        name: name.to_string(),
        program: vec![opcode, SHORT_DISPLACEMENT, HALT],
        flags,
        count,
        stack_word: 0,
        next_ip: if taken {
            SHORT_TARGET
        } else {
            REAL_PROGRAM_OFFSET + 2
        },
    };
    let near_displacement = NEAR_TARGET
        .wrapping_sub(REAL_PROGRAM_OFFSET + 3)
        .to_le_bytes();
    let near = |name: &str, opcode: u8| Transfer {
        name: name.to_string(),
        program: vec![opcode, near_displacement[0], near_displacement[1]],
        flags: 0,
        count: 0,
        stack_word: 0,
        next_ip: NEAR_TARGET,
    };
    let near_return = |name: &str, program: Vec<u8>| Transfer {
        name: name.to_string(),
        program,
        flags: 0,
        count: 0,
        stack_word: NEAR_TARGET,
        next_ip: NEAR_TARGET,
    };
    let transfers = [
        short("JMP short", 0xEB, 0, 0, true),
        near("JMP near", 0xE9),
        near("CALL near", 0xE8),
        short("JCXZ taken", 0xE3, 0, 0, true),
        short("JCXZ not taken", 0xE3, 0, 1, false),
        short("LOOP taken", 0xE2, 0, 2, true),
        short("LOOP not taken", 0xE2, 0, 1, false),
        short("LOOPE taken", 0xE1, ZERO_FLAG, 2, true),
        short("LOOPE not taken", 0xE1, 0, 2, false),
        short("LOOPNE taken", 0xE0, 0, 2, true),
        short("LOOPNE not taken", 0xE0, ZERO_FLAG, 2, false),
        near_return("RET", vec![0xC3]),
        near_return("RET imm", vec![0xC2, 0x04, 0x00]),
    ];
    for transfer in &transfers {
        assert_events_push_the_next_ip(transfer);
    }
}
