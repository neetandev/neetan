//! The core behind the `common::Cpu` interface on a `common::Bus`: reset, real mode programs,
//! wait cycles, INTR, NMI, the halt state, the yield stop, the reset request with the warm
//! reset and the save state of a run on the bus.

#[path = "common/system_bus.rs"]
mod system_bus;

use common::Cpu as _;
use cpu_286::{CpuState, GDTR_CACHE, IDTR_CACHE, Intel286};
use save_state::{decode_runtime_state, encode_runtime_state};
use system_bus::*;

/// Code segment of a test program.
const CODE_SEGMENT: u16 = 0x1000;
/// Offset of the first instruction of a test program.
const PROGRAM_OFFSET: u16 = 0x0100;
/// Stack segment of a test program.
const STACK_SEGMENT: u16 = 0x3000;
/// Stack pointer of a test program.
const STACK_POINTER: u16 = 0x1000;
/// Data segment of a test program.
const DATA_SEGMENT: u16 = 0x4000;
/// Segment of the interrupt handlers.
const HANDLER_SEGMENT: u16 = 0x2000;
/// Flags with bit 1 set.
const INITIAL_FLAGS: u16 = 0x0002;
/// Interrupt flag.
const INTERRUPT_FLAG: u16 = 1 << 9;
/// Machine status word in real mode.
const REAL_MACHINE_STATUS: u16 = 0xFFF0;
/// Clock budget of a run that ends at a HLT.
const RUN_BUDGET: u64 = 100_000;
/// Interrupt vector of the maskable interrupt tests.
const EXTERNAL_VECTOR: u8 = 0x0A;
/// Interrupt vector of NMI.
const NMI_VECTOR: u8 = 2;
/// HLT.
const HALT: u8 = 0xF4;
/// IRET.
const IRET: u8 = 0xCF;
/// NOP.
const NOP: u8 = 0x90;
/// STI.
const STI: u8 = 0xFB;

/// Returns the physical address of a real mode segment and offset.
fn linear(segment: u16, offset: u16) -> u32 {
    (u32::from(segment) << 4) + u32::from(offset)
}

/// Returns a core in real mode at CS:IP of the test program with the stack and data segments
/// of the tests and `flags`.
fn real_mode_core(flags: u16) -> Intel286 {
    let mut cpu = Intel286::new();
    cpu.load_state(
        &CpuState {
            cs: CODE_SEGMENT,
            ip: PROGRAM_OFFSET,
            ss: STACK_SEGMENT,
            sp: STACK_POINTER,
            ds: DATA_SEGMENT,
            es: DATA_SEGMENT,
            flags,
            msw: REAL_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches(),
    );
    cpu
}

/// Returns a bus with the program at CS:IP of the tests.
fn bus_with_program(program: &[u8]) -> SystemBus {
    let mut bus = SystemBus::new();
    bus.place(linear(CODE_SEGMENT, PROGRAM_OFFSET), program);
    bus
}

/// Runs until the core halts and returns the clocks run.
fn run_to_halt(cpu: &mut Intel286, bus: &mut SystemBus) -> u64 {
    let consumed = cpu.run_for(RUN_BUDGET, bus);
    assert!(cpu.halted(), "no HLT within {RUN_BUDGET} clocks");
    assert_eq!(cpu.stop_reason(), None);
    consumed
}

/// Returns the word at an offset of the stack segment of the tests.
fn stack_word(bus: &SystemBus, offset: u16) -> u16 {
    bus.word(linear(STACK_SEGMENT, offset))
}

/// [HRM87] p.3-67 and Table 3-6 p.3-66: after RESET the CPU runs in real mode and fetches its
/// first instruction at FFFFF0 with CS F000 and IP FFF0. `reset` runs the RESET pulse and the
/// reset routine without bus cycles. The first bus access is that fetch, with its Ts in the
/// first clock of the run and the access in its Tc.
#[test]
fn reset_through_the_trait_fetches_the_first_instruction_at_ffff0() {
    let mut cpu = Intel286::new();
    cpu.reset();
    assert_eq!((cpu.cs(), cpu.ip(), cpu.flags()), (0xF000, 0xFFF0, 0x0002));
    assert_eq!(cpu.state().msw, REAL_MACHINE_STATUS);
    assert_eq!(cpu.segment_base(common::SegmentRegister::CS), 0xFF_0000);
    assert!(!cpu.halted());
    let mut bus = SystemBus::new();
    bus.place(0xFF_FFF0, &[0xB8, 0x34, 0x12, HALT]);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(consumed < RUN_BUDGET, "the halted run returns early");
    assert!(cpu.halted());
    assert_eq!(cpu.ax(), 0x1234);
    let first = bus.accesses[0];
    assert_eq!(
        (first.cycle, first.kind, first.address, first.word),
        (1, AccessKind::Fetch, 0xFF_FFF0, true)
    );
}

/// RESET clears PE, and MSW reads FFF0, [HRM87] Table 3-6 p.3-66. The GP registers keep their
/// values.
#[test]
fn reset_clears_protection_enable_and_keeps_the_general_registers() {
    let mut cpu = Intel286::new();
    cpu.load_state(&CpuState {
        ax: 0x1234,
        bx: 0x5678,
        cx: 0x9ABC,
        dx: 0xDEF0,
        sp: 0x1000,
        bp: 0x2000,
        si: 0x3000,
        di: 0x4000,
        msw: REAL_MACHINE_STATUS | 1,
        ..CpuState::default()
    });
    cpu.reset();
    let state = cpu.state();
    assert_eq!(state.msw, REAL_MACHINE_STATUS);
    assert_eq!(
        [
            state.ax, state.bx, state.cx, state.dx, state.sp, state.bp, state.si, state.di
        ],
        [
            0x1234, 0x5678, 0x9ABC, 0xDEF0, 0x1000, 0x2000, 0x3000, 0x4000
        ]
    );
}

/// The program of `real_mode_program_transfers_bytes_and_words_on_the_lanes`.
const LANE_PROGRAM: [u8; 26] = [
    0xB8, 0x34, 0x12, // MOV AX, 1234
    0xA3, 0x00, 0x02, // MOV [0200], AX
    0xA3, 0x01, 0x03, // MOV [0301], AX
    0x8B, 0x1E, 0x00, 0x02, // MOV BX, [0200]
    0xBA, 0x22, 0x00, // MOV DX, 0022
    0xEF, // OUT DX, AX
    0x42, // INC DX
    0xEE, // OUT DX, AL
    0xE4, 0x61, // IN AL, 61
    0x8B, 0x0E, 0x01, 0x03, // MOV CX, [0301]
    HALT,
];

/// A word at an even address travels in one cycle and a word at an odd address in two byte
/// cycles, low byte first. A byte at an odd port uses D15-D8, which the bridge maps to a byte
/// access of that port. Wait cycles of the bus lengthen the run and change no data access.
#[test]
fn real_mode_program_transfers_bytes_and_words_on_the_lanes() {
    let mut fast_bus = bus_with_program(&LANE_PROGRAM);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let fast_clocks = run_to_halt(&mut cpu, &mut fast_bus);
    assert_eq!(
        (cpu.ax(), cpu.bx(), cpu.cx(), cpu.dx()),
        (0x12FF, 0x1234, 0x1234, 0x0023)
    );
    let data = linear(DATA_SEGMENT, 0);
    let writes: Vec<(u32, u16, bool)> = fast_bus
        .accesses_of(AccessKind::Write)
        .iter()
        .map(|access| (access.address - data, access.value, access.word))
        .collect();
    assert_eq!(
        writes,
        [
            (0x200, 0x1234, true),
            (0x301, 0x34, false),
            (0x302, 0x12, false)
        ]
    );
    let io_writes: Vec<(u32, u16, bool)> = fast_bus
        .accesses_of(AccessKind::IoWrite)
        .iter()
        .map(|access| (access.address, access.value, access.word))
        .collect();
    assert_eq!(io_writes, [(0x22, 0x1234, true), (0x23, 0x34, false)]);

    let mut slow_bus = bus_with_program(&LANE_PROGRAM);
    slow_bus.memory_wait_cycles = 2;
    slow_bus.io_wait_cycles = 3;
    let mut slow_cpu = real_mode_core(INITIAL_FLAGS);
    let slow_clocks = run_to_halt(&mut slow_cpu, &mut slow_bus);
    assert_eq!(slow_cpu.state().cx, 0x1234);
    let data_accesses = |bus: &SystemBus| {
        bus.accesses
            .iter()
            .filter(|access| access.kind != AccessKind::Fetch)
            .map(|access| (access.kind, access.address, access.value, access.word))
            .collect::<Vec<_>>()
    };
    assert_eq!(data_accesses(&slow_bus), data_accesses(&fast_bus));
    assert!(
        slow_clocks > fast_clocks + 2 * 10,
        "{slow_clocks} {fast_clocks}"
    );
}

/// IDIV BX, MOV CX,1234, six INC CX and HLT. The code queue fills during the long divide.
const DIVIDE_AND_COUNT: [u8; 12] = [
    0xF7, 0xFB, 0xB9, 0x34, 0x12, 0x41, 0x41, 0x41, 0x41, 0x41, 0x41, HALT,
];

/// Wait cycles of the code fetches change only the timing. With every number of memory wait
/// cycles the registers at the HLT equal the run without waits.
#[test]
fn memory_wait_cycles_on_code_fetches_keep_the_results() {
    let run = |memory_wait_cycles: i64| {
        let mut bus = bus_with_program(&DIVIDE_AND_COUNT);
        bus.memory_wait_cycles = memory_wait_cycles;
        let mut cpu = real_mode_core(INITIAL_FLAGS);
        cpu.set_ax(0x9234);
        cpu.set_dx(0xFFFF);
        cpu.set_bx(7);
        run_to_halt(&mut cpu, &mut bus);
        cpu.state()
    };
    let expected = run(0);
    assert_eq!(
        (expected.ax, expected.dx, expected.cx),
        (0xF051, 0xFFFD, 0x123A)
    );
    for memory_wait_cycles in 1..=3 {
        assert_eq!(
            run(memory_wait_cycles),
            expected,
            "{memory_wait_cycles} wait cycles"
        );
    }
}

/// A HLT ends the run early. INTR wakes the halted CPU, [HAR] p.36, the vector comes from the
/// interrupt acknowledge of the bus, and the handler returns behind the HLT. Bus time that
/// passes while the CPU halts counts as halted clocks.
#[test]
fn interrupt_request_wakes_the_halt_and_takes_the_vector_of_the_bus() {
    let mut bus = bus_with_program(&[STI, HALT, 0xBA, 0x05, 0x00, HALT]);
    bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &[0xBB, 0x77, 0x00, IRET]);
    bus.irq_vector = EXTERNAL_VECTOR;
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(cpu.halted());
    assert!(consumed < RUN_BUDGET);
    assert_eq!(cpu.ip(), PROGRAM_OFFSET + 2);
    let consumed_again = cpu.run_for(RUN_BUDGET, &mut bus);
    assert_eq!(
        consumed_again, 0,
        "a halted CPU without a request runs no clock"
    );

    bus.cycle += 5_000;
    bus.irq_pending = true;
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!((cpu.bx(), cpu.dx()), (0x0077, 0x0005));
    let acknowledges = bus.accesses_of(AccessKind::Acknowledge);
    assert_eq!(acknowledges.len(), 1);
    assert!(acknowledges[0].cycle >= consumed + 5_000);
    assert_eq!(stack_word(&bus, STACK_POINTER - 6), PROGRAM_OFFSET + 2);
    assert_eq!(stack_word(&bus, STACK_POINTER - 4), CODE_SEGMENT);
}

/// Vector that the core reads from the floating data bus.
const FLOATING_VECTOR: u8 = 0xFF;

/// Offset of the handler of the floating vector in the handler segment.
const FLOATING_HANDLER_OFFSET: u16 = 0x0010;

/// INTR rises at every clock of a loop of a memory write with nine wait cycles and a short
/// jump. The jump leaves a fetch restart pending at the interrupt, and the code fetch runs
/// between the two interrupt acknowledge cycles. Every run takes the vector of the bus with
/// one acknowledge.
#[test]
fn interrupt_after_a_short_jump_takes_the_vector_of_the_bus() {
    const LOOP_PROGRAM: [u8; 6] = [
        STI, //
        0xA2, 0x00, 0x02, // MOV [0200], AL
        0xEB, 0xFB, // JMP SHORT to the MOV
    ];
    const WAIT_CYCLES: i64 = 9;
    for start_cycle in 20..100 {
        let mut bus = bus_with_program(&LOOP_PROGRAM);
        bus.memory_wait_cycles = WAIT_CYCLES;
        bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
        bus.vector(FLOATING_VECTOR, HANDLER_SEGMENT, FLOATING_HANDLER_OFFSET);
        bus.place(linear(HANDLER_SEGMENT, 0), &[0xBB, 0x77, 0x00, HALT]);
        bus.place(
            linear(HANDLER_SEGMENT, FLOATING_HANDLER_OFFSET),
            &[0xBB, 0xFF, 0x00, HALT],
        );
        bus.irq_vector = EXTERNAL_VECTOR;
        bus.irq_from_cycle = Some(start_cycle);
        let mut cpu = real_mode_core(INITIAL_FLAGS);
        run_to_halt(&mut cpu, &mut bus);
        assert_eq!(cpu.bx(), 0x0077, "INTR from cycle {start_cycle}");
        assert_eq!(
            bus.accesses_of(AccessKind::Acknowledge).len(),
            1,
            "INTR from cycle {start_cycle}"
        );
    }
}

/// A halt with IF clear ignores INTR, [HAR] p.36. The run ends early and a further run takes
/// no clock and no acknowledge. Once IF is set, the pending request wakes the CPU.
#[test]
fn halt_with_the_interrupt_flag_clear_ignores_the_interrupt_request() {
    let mut bus = bus_with_program(&[HALT, 0xBA, 0x05, 0x00, HALT]);
    bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &[0xBB, 0x77, 0x00, IRET]);
    bus.irq_vector = EXTERNAL_VECTOR;
    bus.irq_pending = true;
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(cpu.halted());
    assert!(consumed < RUN_BUDGET);
    assert_eq!(cpu.run_for(RUN_BUDGET, &mut bus), 0);
    assert!(bus.accesses_of(AccessKind::Acknowledge).is_empty());

    cpu.set_flags(INITIAL_FLAGS | INTERRUPT_FLAG);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!((cpu.bx(), cpu.dx()), (0x0077, 0x0005));
    assert_eq!(bus.accesses_of(AccessKind::Acknowledge).len(), 1);
}

/// INT 5 with an IDT limit of 3 raises interrupt 8, [PRM] p.5-7. Vector 8 lies outside the limit
/// as well and the CPU shuts down. A shutdown ignores INTR with IF set, [PRM] p.11-7 and [HAR]
/// p.36. The run ends early, a further run takes no clock, and the bus sees no acknowledge.
#[test]
fn shutdown_ignores_the_interrupt_request() {
    let mut bus = bus_with_program(&[0xCD, 0x05, 0xBB, 0x01, 0x00, HALT]);
    bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &[IRET]);
    bus.irq_vector = EXTERNAL_VECTOR;
    let mut cpu = real_mode_core(INITIAL_FLAGS | INTERRUPT_FLAG);
    let mut state = cpu.state();
    state.caches[IDTR_CACHE].limit = 3;
    cpu.load_state(&state);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(cpu.halted());
    assert!(consumed < RUN_BUDGET);
    assert_eq!(
        cpu.bx(),
        0,
        "the CPU halts before the instruction behind INT 5"
    );

    bus.irq_pending = true;
    assert_eq!(cpu.run_for(RUN_BUDGET, &mut bus), 0);
    assert!(cpu.halted());
    assert!(bus.accesses_of(AccessKind::Acknowledge).is_empty());
}

/// A pending NMI of the bus enters the NMI handler once and is acknowledged once, [PRM] p.9-3.
#[test]
fn nmi_runs_its_handler_once_per_request() {
    let mut program = vec![0xB9, 0x00, 0x00];
    program.extend_from_slice(&[0x41; 10]);
    program.push(HALT);
    let mut bus = bus_with_program(&program);
    bus.vector(NMI_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &[0x43, IRET]);
    bus.nmi_from_cycle = Some(20);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!((cpu.bx(), cpu.cx()), (1, 10));
    assert_eq!(bus.accesses_of(AccessKind::NmiAcknowledge).len(), 1);
}

/// The NMI handler of this test: INC BX, a store of SP at 0500 + 2 * BX in segment 0, OUT 50,
/// four NOPs and IRET.
const NESTING_HANDLER: [u8; 18] = [
    0x43, // INC BX
    0x89, 0xDE, // MOV SI, BX
    0xD1, 0xE6, // SHL SI, 1
    0x89, 0xA4, 0x00, 0x05, // MOV [SI+0500], SP
    0xE6, 0x50, // OUT 50, AL
    NOP, NOP, NOP, NOP, IRET, HALT, HALT,
];

/// [PRM] p.9-3: NMI stays masked until the IRET of its handler and one NMI that arrives in
/// that time waits. The handler raises the second request with its port write. The second
/// NMI enters after the IRET with the same stack pointer as the first.
#[test]
fn nmi_during_the_nmi_handler_is_taken_after_iret() {
    let mut program = vec![NOP; 8];
    program.push(HALT);
    let mut bus = bus_with_program(&program);
    bus.vector(NMI_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &NESTING_HANDLER);
    bus.nmi_from_cycle = Some(10);
    bus.nmi_trigger_port = Some(0x50);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    cpu.load_segment_real_mode(common::SegmentRegister::DS, 0);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!(cpu.bx(), 2);
    let acknowledges = bus.accesses_of(AccessKind::NmiAcknowledge);
    assert_eq!(acknowledges.len(), 2);
    let port_write = bus.accesses_of(AccessKind::IoWrite)[0];
    assert!(acknowledges[1].cycle >= port_write.cycle);
    assert_eq!(
        bus.word(0x0502),
        bus.word(0x0504),
        "the second NMI does not nest"
    );
}

/// A device access that requests a yield ends the run when the CPU waits at the next
/// instruction start. Registers set then apply to the rest of the program.
#[test]
fn yield_ends_the_run_at_the_next_instruction_start() {
    let program = [0xBA, 0xF0, 0x07, 0xB0, 0x05, 0xEE, 0x40, HALT];
    let mut bus = bus_with_program(&program);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(consumed < RUN_BUDGET);
    assert!(!cpu.halted());
    assert_eq!((cpu.ip(), cpu.al()), (PROGRAM_OFFSET + 6, 0x05));
    cpu.set_ax(0x0100);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!(cpu.ax(), 0x0101);
}

/// A yield request inside a repeated OUTSB waits for the end of the string. The one clock
/// slice of the first port write runs past its budget to the next instruction start.
#[test]
fn yield_inside_a_string_runs_past_the_budget_to_the_next_instruction_start() {
    let program = [
        0xBA, 0xF0, 0x07, // MOV DX, 07F0
        0xB9, 0x03, 0x00, // MOV CX, 0003
        0xBE, 0x00, 0x02, // MOV SI, 0200
        0xF3, 0x6E, // REP OUTSB
        0x40, // INC AX
        HALT,
    ];
    let mut bus = bus_with_program(&program);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let mut slices = 0;
    let mut last_slice = 0;
    while bus.accesses_of(AccessKind::IoWrite).is_empty() {
        last_slice = cpu.run_for(1, &mut bus);
        slices += 1;
        assert!(slices < 1_000);
    }
    assert!(last_slice > 1, "{last_slice}");
    assert_eq!(bus.accesses_of(AccessKind::IoWrite).len(), 3);
    assert_eq!((cpu.ip(), cpu.cx()), (PROGRAM_OFFSET + 11, 0));
}

/// A device access that requests a reset ends the run. The warm reset then runs the reset,
/// clears PE and continues at CS:IP with SS:SP in real mode. The GP registers keep their
/// values. The first bus access after the warm reset is the code fetch at CS:IP.
#[test]
fn reset_request_ends_the_run_and_the_warm_reset_continues_at_cs_ip() {
    let program = [
        0xB8, 0x01, 0x00, // MOV AX, 0001
        0x0F, 0x01, 0xF0, // LMSW AX
        0xBB, 0x78, 0x56, // MOV BX, 5678
        0xE6, 0xF0, // OUT F0, AL
        HALT,
    ];
    let mut bus = bus_with_program(&program);
    bus.place(linear(0x5000, 0x0010), &[0xB9, 0x11, 0x11, 0x50, HALT]);
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let consumed = cpu.run_for(RUN_BUDGET, &mut bus);
    assert!(consumed < RUN_BUDGET);
    assert!(!cpu.halted());
    assert_eq!(cpu.state().msw & 1, 1);
    bus.reset_requested = false;
    let accesses_before = bus.accesses.len();
    cpu.warm_reset(0x3000, 0x0800, 0x5000, 0x0010);
    assert_eq!(
        (cpu.cs(), cpu.ip(), cpu.ss(), cpu.sp()),
        (0x5000, 0x0010, 0x3000, 0x0800)
    );
    assert_eq!(cpu.state().msw, REAL_MACHINE_STATUS);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!((cpu.ax(), cpu.bx(), cpu.cx()), (0x0001, 0x5678, 0x1111));
    assert_eq!(cpu.sp(), 0x07FE);
    assert_eq!(bus.word(linear(0x3000, 0x07FE)), 0x0001);
    let first = bus.accesses[accesses_before];
    assert_eq!(
        (first.kind, first.address),
        (AccessKind::Fetch, linear(0x5000, 0x0010))
    );
    assert!(
        bus.accesses[accesses_before..]
            .iter()
            .all(|access| access.address != 0xFF_FFF0)
    );
}

/// Stack segment of the reset programs.
const RESET_STACK_SEGMENT: u16 = 0x3000;
/// Stack pointer of the reset programs.
const RESET_STACK_POINTER: u16 = 0x0800;
/// Code segment of the warm reset programs.
const WARM_CODE_SEGMENT: u16 = 0x5000;
/// Offset of the first instruction of the warm reset programs.
const WARM_PROGRAM_OFFSET: u16 = 0x0010;
/// Offset of the first instruction after RESET.
const RESET_PROGRAM_OFFSET: u16 = 0xFFF0;
/// NOPs of a reset program in front of its HLT. Every offset of the program is an instruction
/// boundary.
const RESET_PROGRAM_NOPS: u16 = 14;
/// Clocks behind a reset at which the interrupt request rises.
const RESET_INTERRUPT_CLOCKS: u64 = 30;
/// Clocks within which the first instruction after a reset ends.
const FIRST_INSTRUCTION_CLOCK_LIMIT: u32 = 64;

/// Returns the program of the reset tests: NOPs and a HLT.
fn reset_program() -> Vec<u8> {
    let mut program = vec![NOP; usize::from(RESET_PROGRAM_NOPS)];
    program.push(HALT);
    program
}

/// Places the reset program at `segment:offset` and a handler with a HLT at the vector of the
/// maskable interrupt.
fn reset_bus(segment: u16, offset: u16) -> SystemBus {
    let mut bus = SystemBus::new();
    bus.place(linear(segment, offset), &reset_program());
    bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(linear(HANDLER_SEGMENT, 0), &[HALT]);
    bus.irq_vector = EXTERNAL_VECTOR;
    bus
}

/// Returns a core in protected mode at IP 1234 whose IP register differs from the IP after a
/// reset.
fn core_before_reset() -> Intel286 {
    let mut cpu = Intel286::new();
    cpu.load_state(&CpuState {
        ip: 0x1234,
        msw: REAL_MACHINE_STATUS | 1,
        ..CpuState::default()
    });
    cpu
}

/// Runs one clock at a time from a reset to the end of the first instruction and checks that
/// `state().ip` equals `ip()` at every clock.
fn assert_state_ip_follows_ip_to_the_first_boundary(
    cpu: &mut Intel286,
    bus: &mut SystemBus,
    start: u16,
) {
    assert_eq!((cpu.ip(), cpu.state().ip), (start, start));
    for clock in 0..FIRST_INSTRUCTION_CLOCK_LIMIT {
        cpu.run_for(1, bus);
        assert_eq!(cpu.state().ip, cpu.ip(), "clock {clock}");
        if cpu.ip() != start {
            assert_eq!(cpu.ip(), start.wrapping_add(1), "clock {clock}");
            return;
        }
    }
    panic!("the first instruction does not end within {FIRST_INSTRUCTION_CLOCK_LIMIT} clocks");
}

/// Runs the core to the HLT of the handler after an interrupt request that rises `clock`
/// clocks behind the reset, and returns the CS and IP of the frame.
fn interrupted_frame(cpu: &mut Intel286, bus: &mut SystemBus, clock: u64) -> (u16, u16) {
    bus.irq_from_cycle = Some(bus.cycle + clock);
    run_to_halt(cpu, bus);
    assert_eq!(cpu.cs(), HANDLER_SEGMENT, "clock {clock}");
    let frame_ip = bus.word(linear(RESET_STACK_SEGMENT, RESET_STACK_POINTER - 6));
    let frame_cs = bus.word(linear(RESET_STACK_SEGMENT, RESET_STACK_POINTER - 4));
    (frame_cs, frame_ip)
}

/// Returns true when `ip` is a boundary of the reset program at `start`, the offset behind its
/// HLT included.
fn is_reset_program_boundary(start: u16, ip: u16) -> bool {
    ip.wrapping_sub(start) <= RESET_PROGRAM_NOPS + 1
}

/// The warm reset finishes the reset routine. `ip()` and `state().ip` read the new IP up to the
/// first instruction boundary.
#[test]
fn warm_reset_reads_the_new_ip_up_to_the_first_boundary() {
    let mut bus = reset_bus(WARM_CODE_SEGMENT, WARM_PROGRAM_OFFSET);
    let mut cpu = core_before_reset();
    cpu.warm_reset(
        RESET_STACK_SEGMENT,
        RESET_STACK_POINTER,
        WARM_CODE_SEGMENT,
        WARM_PROGRAM_OFFSET,
    );
    assert_state_ip_follows_ip_to_the_first_boundary(&mut cpu, &mut bus, WARM_PROGRAM_OFFSET);
}

/// With IF set behind the warm reset, an interrupt request at each of the first clocks pushes
/// the new CS and an instruction boundary of the program.
#[test]
fn warm_reset_with_the_interrupt_flag_pushes_a_boundary_of_the_program() {
    for clock in 0..RESET_INTERRUPT_CLOCKS {
        let mut bus = reset_bus(WARM_CODE_SEGMENT, WARM_PROGRAM_OFFSET);
        let mut cpu = core_before_reset();
        cpu.warm_reset(
            RESET_STACK_SEGMENT,
            RESET_STACK_POINTER,
            WARM_CODE_SEGMENT,
            WARM_PROGRAM_OFFSET,
        );
        cpu.set_flags(INITIAL_FLAGS | INTERRUPT_FLAG);
        let (frame_cs, frame_ip) = interrupted_frame(&mut cpu, &mut bus, clock);
        assert_eq!(frame_cs, WARM_CODE_SEGMENT, "clock {clock}");
        assert!(
            is_reset_program_boundary(WARM_PROGRAM_OFFSET, frame_ip),
            "clock {clock}: IP {frame_ip:04X}"
        );
    }
}

/// The reset finishes the reset routine. `ip()` and `state().ip` read FFF0 up to the first
/// instruction boundary.
#[test]
fn reset_reads_ffff0_up_to_the_first_boundary() {
    let mut bus = reset_bus(0xF000, RESET_PROGRAM_OFFSET);
    let mut cpu = core_before_reset();
    cpu.reset();
    assert_state_ip_follows_ip_to_the_first_boundary(&mut cpu, &mut bus, RESET_PROGRAM_OFFSET);
}

/// With IF set behind the reset, an interrupt request at each of the first clocks pushes CS
/// F000 and an instruction boundary of the program at the reset vector.
#[test]
fn reset_with_the_interrupt_flag_pushes_a_boundary_of_the_program() {
    for clock in 0..RESET_INTERRUPT_CLOCKS {
        let mut bus = reset_bus(0xF000, RESET_PROGRAM_OFFSET);
        let mut cpu = core_before_reset();
        cpu.reset();
        cpu.load_segment_real_mode(common::SegmentRegister::SS, RESET_STACK_SEGMENT);
        cpu.set_sp(RESET_STACK_POINTER);
        cpu.set_flags(INITIAL_FLAGS | INTERRUPT_FLAG);
        let (frame_cs, frame_ip) = interrupted_frame(&mut cpu, &mut bus, clock);
        assert_eq!(frame_cs, 0xF000, "clock {clock}");
        assert!(
            is_reset_program_boundary(RESET_PROGRAM_OFFSET, frame_ip),
            "clock {clock}: IP {frame_ip:04X}"
        );
    }
}

/// Returns a bus and a core at a REP MOVSB of four bytes from 0300 to 0400 in segment 0.
fn rep_movsb_setup(irq_trigger_address: Option<u32>) -> (Intel286, SystemBus) {
    let mut bus = SystemBus::new();
    bus.place(0x0100, &[0xF3, 0xA4, HALT]);
    bus.place(0x0300, &[0x11, 0x22, 0x33, 0x44]);
    bus.irq_trigger_address = irq_trigger_address;
    let mut cpu = Intel286::new();
    cpu.load_state(
        &CpuState {
            ip: 0x0100,
            sp: 0xFF00,
            flags: INITIAL_FLAGS | INTERRUPT_FLAG,
            msw: REAL_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches(),
    );
    cpu.set_si(0x0300);
    cpu.set_di(0x0400);
    cpu.set_cx(0x0004);
    (cpu, bus)
}

/// One clock slices run REP MOVSB one clock at a time. IP points at the REP prefix until the
/// RNI of the last iteration. That RNI runs before the write of the last byte, so IP switches
/// to the HLT after the third byte lands and before the fourth. The first byte lands before
/// the second.
#[test]
fn rep_movsb_in_one_clock_slices_keeps_ip_at_the_prefix() {
    let (mut cpu, mut bus) = rep_movsb_setup(None);
    let mut slices = 0;
    let mut first_byte_seen = false;
    let mut switched = false;
    while !cpu.halted() {
        assert_eq!(cpu.run_for(1, &mut bus), 1);
        slices += 1;
        assert!(slices < 1_000);
        if !switched && cpu.ip() != 0x0100 {
            switched = true;
            assert_eq!(cpu.ip(), 0x0102, "slice {slices}");
            assert_eq!(
                (bus.byte(0x0402), bus.byte(0x0403)),
                (0x33, 0x00),
                "slice {slices}"
            );
        }
        if bus.byte(0x0400) == 0x11 && !first_byte_seen {
            first_byte_seen = true;
            assert_eq!(bus.byte(0x0401), 0x00);
        }
    }
    assert!(switched);
    assert_eq!((cpu.cx(), cpu.si(), cpu.di()), (0, 0x0304, 0x0404));
    assert_eq!(
        [0x0400, 0x0401, 0x0402, 0x0403].map(|address| bus.byte(address)),
        [0x11, 0x22, 0x33, 0x44]
    );
}

/// An interrupt request that the first byte of REP MOVSB raises runs its handler between two
/// iterations, and the string continues after IRET, [PRM] p.B-93.
#[test]
fn rep_movsb_with_an_interrupt_resumes_after_iret() {
    let (mut cpu, mut bus) = rep_movsb_setup(Some(0x0400));
    bus.irq_vector = 0x20;
    bus.vector(0x20, 0x0000, 0x0200);
    bus.place(0x0200, &[0xC6, 0x06, 0x00, 0x05, 0x01, IRET]);
    run_to_halt(&mut cpu, &mut bus);
    assert_eq!(bus.accesses_of(AccessKind::Acknowledge).len(), 1);
    assert_eq!(bus.byte(0x0500), 0x01);
    assert_eq!(
        [0x0400, 0x0401, 0x0402, 0x0403].map(|address| bus.byte(address)),
        [0x11, 0x22, 0x33, 0x44]
    );
    assert_eq!(cpu.cx(), 0);
}

/// Copies the complete state of a core through its encoding into a fresh core.
fn restored_copy(cpu: &Intel286) -> Intel286 {
    let bytes = encode_runtime_state(&cpu.capture_state());
    let mut restored = Intel286::new();
    restored
        .restore_state(decode_runtime_state(&bytes, 0).unwrap())
        .unwrap();
    restored
}

/// Runs a restored copy and the original core with a copy of the bus through `operation` and
/// asserts equal states and bus records.
fn assert_replay(
    cpu: &Intel286,
    bus: &SystemBus,
    operation: impl Fn(&mut Intel286, &mut SystemBus),
) {
    let mut restored = restored_copy(cpu);
    let mut restored_bus = bus.clone();
    let mut uninterrupted = cpu.clone();
    let mut uninterrupted_bus = bus.clone();
    operation(&mut uninterrupted, &mut uninterrupted_bus);
    operation(&mut restored, &mut restored_bus);
    assert_eq!(restored, uninterrupted);
    assert_eq!(restored_bus.accesses, uninterrupted_bus.accesses);
    assert_eq!(restored_bus.memory, uninterrupted_bus.memory);
    assert_eq!(restored_bus.cycle, uninterrupted_bus.cycle);
}

/// A save inside a repeated MOVSB, after its first byte, restores into a core that finishes
/// the string like the core without the restore.
#[test]
fn repeating_movsb_replays_after_a_restore() {
    let mut bus = SystemBus::new();
    bus.place(0x1000, &[0xF3, 0xA4, HALT]);
    bus.place(0x2000, &[0x41, 0x42]);
    let mut cpu = Intel286::new();
    cpu.load_state(
        &CpuState {
            ip: 0x1000,
            sp: 0x9000,
            cx: 2,
            si: 0x2000,
            di: 0x3000,
            flags: INITIAL_FLAGS,
            msw: REAL_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches(),
    );
    for _ in 0..200 {
        cpu.run_for(1, &mut bus);
        if bus.byte(0x3000) == 0x41 {
            break;
        }
    }
    assert_eq!((bus.byte(0x3000), bus.byte(0x3001)), (0x41, 0x00));
    assert_replay(&cpu, &bus, |replayed, replayed_bus| {
        replayed.run_for(200, replayed_bus);
        assert!(replayed.halted());
        assert_eq!(replayed.cx(), 0);
        assert_eq!(replayed_bus.byte(0x3001), 0x42);
    });
}

/// A save after STI with a waiting interrupt request restores into a core that takes the
/// interrupt after the next instruction, [HAR] p.5 INTR, like the core without the restore.
#[test]
fn sti_interrupt_deferral_replays_after_a_restore() {
    let mut bus = SystemBus::new();
    bus.place(0x1000, &[STI, NOP, NOP, HALT]);
    bus.vector(0xFF, 0x0000, 0x2000);
    bus.place(0x2000, &[HALT]);
    bus.irq_vector = 0xFF;
    bus.irq_pending = true;
    let mut cpu = Intel286::new();
    cpu.load_state(
        &CpuState {
            ip: 0x1000,
            sp: 0x9000,
            flags: INITIAL_FLAGS,
            msw: REAL_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches(),
    );
    for _ in 0..200 {
        cpu.run_for(1, &mut bus);
        if cpu.flags() & INTERRUPT_FLAG != 0 {
            break;
        }
    }
    assert_ne!(cpu.flags() & INTERRUPT_FLAG, 0);
    assert!(bus.accesses_of(AccessKind::Acknowledge).is_empty());
    assert_replay(&cpu, &bus, |replayed, replayed_bus| {
        replayed.run_for(200, replayed_bus);
        assert!(replayed.halted());
        assert_eq!(replayed_bus.accesses_of(AccessKind::Acknowledge).len(), 1);
        assert_eq!(replayed_bus.word(0x9000 - 6), 0x1002);
    });
}

/// A state with a descriptor cache base beyond the 24 address lines fails the validation and
/// leaves the core unchanged.
#[test]
fn invalid_state_is_rejected_transactionally() {
    let mut donor = Intel286::new();
    let mut caches = CpuState::default().caches;
    caches[GDTR_CACHE].base = 0x0100_0000;
    donor.load_state(&CpuState {
        caches,
        ..CpuState::default()
    });
    let invalid = donor.capture_state();
    let mut cpu = real_mode_core(INITIAL_FLAGS);
    let before = cpu.clone();
    assert!(cpu.restore_state(invalid).is_err());
    assert_eq!(cpu, before);
}

/// Program of the save state run on the bus: REP MOVSW whose first write raises an
/// interrupt request and a HLT. The handler writes the yield port, which also raises NMI.
const SAVE_STATE_PROGRAM: [u8; 7] = [0xB9, 0x06, 0x00, 0xF3, 0xA5, NOP, HALT];

/// Returns the core and the bus of the save state run on the bus: wait cycles, an interrupt
/// request, a yield and an NMI from the same port write.
fn save_state_setup() -> (Intel286, SystemBus) {
    let mut bus = bus_with_program(&SAVE_STATE_PROGRAM);
    bus.memory_wait_cycles = 1;
    bus.io_wait_cycles = 2;
    for index in 0..6u16 {
        bus.place_word(linear(DATA_SEGMENT, 0x0200 + 2 * index), 0x7000 + index);
    }
    bus.irq_trigger_address = Some(linear(DATA_SEGMENT, 0x0300));
    bus.irq_vector = EXTERNAL_VECTOR;
    bus.vector(EXTERNAL_VECTOR, HANDLER_SEGMENT, 0);
    bus.place(
        linear(HANDLER_SEGMENT, 0),
        &[0xBA, 0xF0, 0x07, 0xEE, 0x43, IRET],
    );
    bus.vector(NMI_VECTOR, HANDLER_SEGMENT, 0x0040);
    bus.place(linear(HANDLER_SEGMENT, 0x0040), &[0x47, IRET]);
    bus.nmi_trigger_port = Some(TRAP_PORT);
    let mut cpu = real_mode_core(INITIAL_FLAGS | INTERRUPT_FLAG);
    cpu.set_si(0x0200);
    cpu.set_di(0x0300);
    (cpu, bus)
}

/// Runs one clock slices until the core halts and returns the number of slices.
fn run_slices_to_halt(cpu: &mut Intel286, bus: &mut SystemBus) -> usize {
    let mut slices = 0;
    while !cpu.halted() {
        cpu.run_for(1, bus);
        slices += 1;
        assert!(slices < 10_000, "no HLT");
    }
    slices
}

/// A save at every one clock slice of a run on the bus restores into a fresh core that runs on
/// like the core without the restore, with equal bus records and an equal final state. The
/// bridge state, the NMI line, the acknowledge pairing and the latches travel with the core.
#[test]
fn every_slice_of_a_bus_run_restores_into_a_fresh_core() {
    let (mut reference, mut reference_bus) = save_state_setup();
    run_slices_to_halt(&mut reference, &mut reference_bus);
    assert_eq!(reference.cx(), 0);
    assert_eq!(reference_bus.accesses_of(AccessKind::Acknowledge).len(), 1);
    assert_eq!(
        reference_bus.accesses_of(AccessKind::NmiAcknowledge).len(),
        1
    );
    assert_eq!((reference.bx(), reference.di() & 0xFF), (1, 0x0D));
    let final_state = encode_runtime_state(&reference.capture_state());

    let (mut cpu, mut bus) = save_state_setup();
    let mut slice = 0;
    loop {
        let mut restored = restored_copy(&cpu);
        let mut restored_bus = bus.clone();
        run_slices_to_halt(&mut restored, &mut restored_bus);
        assert!(
            encode_runtime_state(&restored.capture_state()) == final_state,
            "saved at slice {slice}"
        );
        assert_eq!(
            restored_bus.accesses, reference_bus.accesses,
            "slice {slice}"
        );
        if cpu.halted() {
            break;
        }
        cpu.run_for(1, &mut bus);
        slice += 1;
    }
}

/// Two runs of the same program give the same encoded state at every slice, and a decoded
/// state encodes to the same bytes.
#[test]
fn the_encoding_is_deterministic() {
    let (mut first, mut first_bus) = save_state_setup();
    let (mut second, mut second_bus) = save_state_setup();
    while !first.halted() {
        let bytes = encode_runtime_state(&first.capture_state());
        assert_eq!(bytes, encode_runtime_state(&second.capture_state()));
        assert_eq!(
            bytes,
            encode_runtime_state(&restored_copy(&first).capture_state())
        );
        first.run_for(1, &mut first_bus);
        second.run_for(1, &mut second_bus);
    }
}
