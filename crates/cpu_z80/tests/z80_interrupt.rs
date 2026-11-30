#[path = "common/recording_bus.rs"]
mod recording_bus;

use common::CpuZ80 as _;
use cpu_z80::{Z80, Z80Model};
use recording_bus::{
    AccessKind::{
        self, InterruptAcknowledge, MemoryRead, MemoryWrite, NmiAcknowledge, OpcodeFetch,
        ReturnFromInterrupt,
    },
    RecordingBus,
};

/// A bus at cycle zero with the IRQ line raised and `acknowledge_bytes` queued for the
/// acknowledge cycles.
fn interrupt_bus(acknowledge_bytes: &[u8]) -> RecordingBus {
    let mut bus = RecordingBus::new(0);
    bus.irq = true;
    bus.acknowledge_bytes.extend(acknowledge_bytes);
    bus
}

/// Number of recorded accesses of `kind`.
fn count(bus: &RecordingBus, kind: AccessKind) -> usize {
    bus.accesses
        .iter()
        .filter(|access| access.kind == kind)
        .count()
}

/// Little-endian word in memory, read without a bus access.
fn memory_word(bus: &RecordingBus, address: u16) -> u16 {
    u16::from_le_bytes([
        bus.memory[usize::from(address)],
        bus.memory[usize::from(address.wrapping_add(1))],
    ])
}

fn cpu_in_interrupt_mode_0() -> Z80 {
    let mut cpu = Z80::new(4_000_000);
    cpu.state.iff1 = true;
    cpu.state.iff2 = true;
    cpu.state.im = 0;
    cpu.state.sp = 0x8000;
    cpu
}

#[test]
fn im0_nop_acknowledge_does_not_push_pc() {
    let mut cpu = cpu_in_interrupt_mode_0();
    let mut bus = interrupt_bus(&[0x00]);

    cpu.run_for(32, &mut bus);

    assert_eq!(count(&bus, AccessKind::InterruptAcknowledge), 1);
    assert_eq!(cpu.state.sp, 0x8000, "IM0 NOP has no stack effect");
}

#[test]
fn im0_rst_acknowledge_pushes_via_rst_instruction() {
    let mut cpu = cpu_in_interrupt_mode_0();
    let mut bus = interrupt_bus(&[0xFF]);

    cpu.run_for(32, &mut bus);

    assert_eq!(count(&bus, AccessKind::InterruptAcknowledge), 1);
    assert_eq!(cpu.state.sp, 0x7FFE);
    assert_eq!(memory_word(&bus, 0x7FFE), 0x0001);
}

/// Runs one instruction placed at 0x0000 with a return address staged on the
/// stack, returning the bus so the test can inspect the daisy-chain callback.
fn execute_return_opcode(opcode: [u8; 2]) -> RecordingBus {
    let mut cpu = Z80::new(4_000_000);
    cpu.state.iff1 = true;
    cpu.state.iff2 = true;
    cpu.state.sp = 0x8000;
    cpu.state.pc = 0x0000;

    let mut bus = interrupt_bus(&[0x00]);
    bus.irq = false;
    bus.memory[0x0000] = opcode[0];
    bus.memory[0x0001] = opcode[1];
    bus.memory[0x8000] = 0x34;
    bus.memory[0x8001] = 0x12;

    cpu.run_for(14, &mut bus);
    assert_eq!(cpu.pc(), 0x1234, "the return address is popped");
    assert_eq!(cpu.state.sp, 0x8002);
    bus
}

#[test]
fn reti_notifies_the_daisy_chain() {
    // ED 4D = RETI: the CPU signals the interrupt daisy chain.
    let bus = execute_return_opcode([0xED, 0x4D]);
    assert_eq!(count(&bus, AccessKind::ReturnFromInterrupt), 1);
}

#[test]
fn retn_does_not_notify_the_daisy_chain() {
    // ED 45 = RETN: shares the return path but must not signal RETI.
    let bus = execute_return_opcode([0xED, 0x45]);
    assert_eq!(count(&bus, AccessKind::ReturnFromInterrupt), 0);
}

/// IM0 adds two clocks to the supplied instruction. IM1 and IM2 take 13 and 19.
#[test]
fn acknowledge_clocks() {
    for (mode, opcode, expected) in [(0, 0x00, 6), (0, 0xFF, 13), (1, 0xFF, 13), (2, 0xFF, 19)] {
        let mut cpu = cpu_in_interrupt_mode_0();
        cpu.state.im = mode;
        cpu.state.pc = 0x1233;
        cpu.state.i = 0x20;
        let mut bus = interrupt_bus(&[opcode]);
        bus.memory[0x20FF..0x2101].copy_from_slice(&[0x00, 0x40]);

        assert_eq!(cpu.run_for(4, &mut bus), 4, "sample IRQ after a NOP");

        // This core also executes the first instruction after acknowledging.
        assert_eq!(
            cpu.run_for(1, &mut bus),
            expected + 4,
            "mode {mode}, opcode {opcode:02X}"
        );
        assert_eq!(bus.current_cycle, expected + 8);
        assert_eq!(count(&bus, AccessKind::InterruptAcknowledge), 1);
        assert!(!cpu.state.iff1);
        assert!(!cpu.state.iff2);
        assert_eq!(cpu.state.r(), 3);
        if opcode == 0x00 {
            assert_eq!(cpu.state.sp, 0x8000);
            assert_eq!(cpu.pc(), 0x1235);
        } else {
            assert_eq!(cpu.state.sp, 0x7FFE);
            assert_eq!(memory_word(&bus, 0x7FFE), 0x1234);
            assert_eq!(cpu.pc(), if mode == 2 { 0x4001 } else { 0x0039 });
        }
    }
}

/// HALT repeats four-clock M1 cycles without executing the following instruction.
#[test]
fn halt_runs_m1_cycles() {
    let mut cpu = cpu_in_interrupt_mode_0();
    cpu.state.iff1 = false;
    let mut bus = interrupt_bus(&[0xFF]);
    bus.memory[..2].copy_from_slice(&[0x76, 0x3C]);

    assert_eq!(cpu.run_for(4, &mut bus), 4);
    for refresh in 2..=4 {
        assert_eq!(cpu.run_for(4, &mut bus), 4);
        assert_eq!(cpu.state.r(), refresh);
    }
    assert!(cpu.halted());
    assert_eq!(cpu.pc(), 1);
    assert_eq!(cpu.state.a, 0);
    assert_eq!(
        count(&bus, AccessKind::InterruptAcknowledge),
        0,
        "a masked IRQ must not end HALT"
    );
    assert_eq!(bus.current_cycle, 16);
}

/// The test stepping entry point also advances HALT and preserves refresh bit 7.
#[test]
fn halted_step_wraps_refresh_low_bits() {
    for high_bit in [0x00, 0x80] {
        let mut cpu = cpu_in_interrupt_mode_0();
        cpu.state.halted = true;
        cpu.state.pc = 1;
        cpu.state.set_r(high_bit | 0x7F);
        let mut bus = interrupt_bus(&[0xFF]);
        bus.irq = false;

        cpu.step(&mut bus);

        assert_eq!(cpu.cycles_consumed(), 4);
        assert_eq!(cpu.state.r(), high_bit);
        assert_eq!(cpu.pc(), 1);
        assert!(cpu.halted());
    }
}

/// An accepted IRQ ends HALT and saves the address following HALT.
#[test]
fn interrupt_ends_the_halt() {
    let mut cpu = cpu_in_interrupt_mode_0();
    cpu.state.im = 1;
    let mut bus = interrupt_bus(&[0xFF]);
    bus.irq = false;
    bus.memory[0] = 0x76;

    assert_eq!(cpu.run_for(8, &mut bus), 8);
    bus.irq = true;
    assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);

    assert!(!cpu.halted());
    assert_eq!(cpu.pc(), 0x0039, "the handler's first NOP also executes");
    assert_eq!(memory_word(&bus, 0x7FFE), 1);
    assert_eq!(cpu.state.r(), 4);
}

/// DI masks a raised IRQ until EI and its following HALT have executed.
#[test]
fn di_masks_interrupt_until_after_ei_and_halt() {
    let mut cpu = cpu_in_interrupt_mode_0();
    cpu.state.im = 1;
    let mut bus = interrupt_bus(&[0xFF]);
    bus.memory[..4].copy_from_slice(&[0xF3, 0x00, 0xFB, 0x76]);

    for _ in 0..4 {
        assert_eq!(cpu.run_for(4, &mut bus), 4);
        assert_eq!(count(&bus, AccessKind::InterruptAcknowledge), 0);
    }
    assert!(cpu.halted());
    assert_eq!(cpu.pc(), 4);
    assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);
    assert_eq!(count(&bus, AccessKind::InterruptAcknowledge), 1);
    assert!(!cpu.halted());
    assert_eq!(memory_word(&bus, 0x7FFE), 4);
}

/// Address of the NOP that samples the interrupt line.
const NOP_ADDRESS: u16 = 0x1233;
/// Address after the sampling NOP, pushed as the return address.
const RETURN_ADDRESS: u16 = 0x1234;
/// Initial stack pointer.
const STACK_TOP: u16 = 0x8000;
/// I register, the page of the IM2 vector table.
const VECTOR_TABLE_PAGE: u8 = 0x20;
/// WZ before an IM0 response whose instruction does not load WZ.
const PRE_INTERRUPT_WZ: u16 = 0xBEEF;

fn interrupt_cpu(mode: u8) -> Z80 {
    model_interrupt_cpu(Z80Model::Nmos, mode)
}

fn model_interrupt_cpu(model: Z80Model, mode: u8) -> Z80 {
    let mut cpu = Z80::with_model(4_000_000, model);
    cpu.state.iff1 = true;
    cpu.state.iff2 = true;
    cpu.state.im = mode;
    cpu.state.sp = STACK_TOP;
    cpu.state.pc = NOP_ADDRESS;
    cpu.state.i = VECTOR_TABLE_PAGE;
    cpu
}

/// Runs the NOP at [`NOP_ADDRESS`], which samples the interrupt lines, and returns the bus
/// cycle where the interrupt response starts.
fn run_sampling_nop(cpu: &mut Z80, bus: &mut RecordingBus) -> u64 {
    assert_eq!(cpu.run_for(4, bus), 4);
    bus.accesses.clear();
    bus.current_cycle
}

/// The pushes of [`RETURN_ADDRESS`] at the given offsets.
fn return_address_pushes(high_offset: u64) -> [(u64, AccessKind, u16, u8); 2] {
    [
        (high_offset, MemoryWrite, STACK_TOP - 1, 0x12),
        (high_offset + 3, MemoryWrite, STACK_TOP - 2, 0x34),
    ]
}

fn assert_maskable_response_state(cpu: &Z80, handler: u16) {
    assert!(!cpu.state.iff1);
    assert!(!cpu.state.iff2);
    assert_eq!(cpu.state.wz, handler);
    assert_eq!(cpu.pc(), handler.wrapping_add(1));
    assert_eq!(cpu.state.r(), 3, "sampling NOP, acknowledge, handler fetch");
}

#[test]
fn im1_response_is_acknowledge_then_pushes_in_13_clocks() {
    let mut cpu = interrupt_cpu(1);
    let mut bus = interrupt_bus(&[0xFF]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);

    let mut expected = vec![(3, InterruptAcknowledge, 0, 0xFF)];
    expected.extend(return_address_pushes(8));
    expected.push((14, OpcodeFetch, 0x0038, 0x00));
    assert_eq!(bus.transactions(start), expected);
    assert_eq!(cpu.state.sp, STACK_TOP - 2);
    assert_maskable_response_state(&cpu, 0x0038);
}

#[test]
fn im2_response_pushes_before_it_reads_the_vector_table() {
    let mut cpu = interrupt_cpu(2);
    let mut bus = interrupt_bus(&[0xFE]);
    bus.load(0x20FE, &[0x00, 0x40]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 19 + 4);

    let mut expected = vec![(3, InterruptAcknowledge, 0, 0xFE)];
    expected.extend(return_address_pushes(8));
    expected.extend([
        (14, MemoryRead, 0x20FE, 0x00),
        (17, MemoryRead, 0x20FF, 0x40),
        (20, OpcodeFetch, 0x4000, 0x00),
    ]);
    assert_eq!(bus.transactions(start), expected);
    assert_eq!(cpu.state.sp, STACK_TOP - 2);
    assert_maskable_response_state(&cpu, 0x4000);
}

#[test]
fn im0_rst_response_takes_13_clocks() {
    for (vector, handler) in [(0xFF, 0x0038), (0xCF, 0x0008)] {
        let mut cpu = interrupt_cpu(0);
        let mut bus = interrupt_bus(&[vector]);
        let start = run_sampling_nop(&mut cpu, &mut bus);

        assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);

        let mut expected = vec![(3, InterruptAcknowledge, 0, vector)];
        expected.extend(return_address_pushes(8));
        expected.push((14, OpcodeFetch, handler, 0x00));
        assert_eq!(bus.transactions(start), expected, "vector {vector:02X}");
        assert_maskable_response_state(&cpu, handler);
    }
}

#[test]
fn im0_nop_response_is_the_acknowledge_cycle() {
    let mut cpu = interrupt_cpu(0);
    cpu.state.wz = PRE_INTERRUPT_WZ;
    let mut bus = interrupt_bus(&[0x00]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 6 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0x00),
            (7, OpcodeFetch, RETURN_ADDRESS, 0x00),
        ]
    );
    assert_eq!(cpu.state.sp, STACK_TOP);
    assert_eq!(cpu.state.wz, PRE_INTERRUPT_WZ);
    assert_eq!(cpu.pc(), RETURN_ADDRESS + 1);
}

/// Operand bytes of an IM0 response are memory reads at the frozen PC, and CALL pushes the
/// unadvanced PC.
#[test]
fn im0_call_response_reads_its_operands_at_the_frozen_pc() {
    let mut cpu = interrupt_cpu(0);
    let mut bus = interrupt_bus(&[0xCD]);
    bus.load(RETURN_ADDRESS, &[0x50]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 19 + 4);

    let mut expected = vec![
        (3, InterruptAcknowledge, 0, 0xCD),
        (7, MemoryRead, RETURN_ADDRESS, 0x50),
        (10, MemoryRead, RETURN_ADDRESS, 0x50),
    ];
    expected.extend(return_address_pushes(14));
    expected.push((20, OpcodeFetch, 0x5050, 0x00));
    assert_eq!(bus.transactions(start), expected);
    assert_eq!(cpu.state.sp, STACK_TOP - 2);
    assert_maskable_response_state(&cpu, 0x5050);
}

/// Every opcode byte of an IM0 response comes from an acknowledge cycle and PC stays.
#[test]
fn im0_prefixed_response_takes_every_opcode_byte_from_an_acknowledge_cycle() {
    let mut cpu = interrupt_cpu(0);
    cpu.state.wz = PRE_INTERRUPT_WZ;
    let mut bus = interrupt_bus(&[0xED, 0x56]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 12 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0xED),
            (9, InterruptAcknowledge, 0, 0x56),
            (13, OpcodeFetch, RETURN_ADDRESS, 0x00),
        ]
    );
    assert_eq!(cpu.state.im, 1);
    assert_eq!(cpu.state.wz, PRE_INTERRUPT_WZ);
    assert_eq!(cpu.pc(), RETURN_ADDRESS + 1);
    assert_eq!(
        cpu.state.r(),
        4,
        "sampling NOP, two acknowledges, next fetch"
    );
}

#[test]
fn im0_index_prefixed_load_reads_its_operands_at_the_frozen_pc() {
    let mut cpu = interrupt_cpu(0);
    cpu.state.wz = PRE_INTERRUPT_WZ;
    let mut bus = interrupt_bus(&[0xDD, 0x21]);
    bus.load(RETURN_ADDRESS, &[0x40]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 18 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0xDD),
            (9, InterruptAcknowledge, 0, 0x21),
            (13, MemoryRead, RETURN_ADDRESS, 0x40),
            (16, MemoryRead, RETURN_ADDRESS, 0x40),
            (19, OpcodeFetch, RETURN_ADDRESS, 0x40),
        ]
    );
    assert_eq!(cpu.state.ix, 0x4040);
    assert_eq!(cpu.state.wz, PRE_INTERRUPT_WZ);
    assert_eq!(cpu.pc(), RETURN_ADDRESS + 1);
}

#[test]
fn im0_relative_jump_is_relative_to_the_frozen_pc() {
    let mut cpu = interrupt_cpu(0);
    let mut bus = interrupt_bus(&[0x18]);
    bus.load(RETURN_ADDRESS, &[0x10]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 14 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0x18),
            (7, MemoryRead, RETURN_ADDRESS, 0x10),
            (15, OpcodeFetch, RETURN_ADDRESS + 0x10, 0x00),
        ]
    );
    assert_maskable_response_state(&cpu, RETURN_ADDRESS + 0x10);
}

/// DD CB d op takes DD and CB from acknowledge cycles and reads d and op at the frozen PC.
#[test]
fn im0_indexed_bit_instruction_reads_displacement_and_opcode_at_the_frozen_pc() {
    let mut cpu = interrupt_cpu(0);
    cpu.state.ix = 0x2000;
    let mut bus = interrupt_bus(&[0xDD, 0xCB]);
    bus.load(RETURN_ADDRESS, &[0x06]);
    bus.load(0x2006, &[0x81]);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 27 + 7);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0xDD),
            (9, InterruptAcknowledge, 0, 0xCB),
            (13, MemoryRead, RETURN_ADDRESS, 0x06),
            (16, MemoryRead, RETURN_ADDRESS, 0x06),
            (21, MemoryRead, 0x2006, 0x81),
            (25, MemoryWrite, 0x2006, 0x03),
            (28, OpcodeFetch, RETURN_ADDRESS, 0x06),
            (32, MemoryRead, RETURN_ADDRESS + 1, 0x00),
        ]
    );
    assert_eq!(cpu.state.wz, 0x2006);
    assert_eq!(cpu.pc(), RETURN_ADDRESS + 2);
    assert_eq!(
        cpu.state.r(),
        4,
        "sampling NOP, two acknowledges, next fetch"
    );
}

#[test]
fn acknowledge_wait_delays_the_response() {
    let mut cpu = interrupt_cpu(1);
    let mut bus = interrupt_bus(&[0xFF]).with_wait(InterruptAcknowledge, 0, 2);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 15 + 4);

    let mut expected = vec![(3, InterruptAcknowledge, 0, 0xFF)];
    expected.extend(return_address_pushes(10));
    expected.push((16, OpcodeFetch, 0x0038, 0x00));
    assert_eq!(bus.transactions(start), expected);
}

fn nmi_bus() -> RecordingBus {
    let mut bus = interrupt_bus(&[0xFF]);
    bus.irq = false;
    bus.nmi = true;
    bus.load(RETURN_ADDRESS, &[0x3C]);
    bus
}

fn assert_nmi_response_state(cpu: &Z80) {
    assert!(!cpu.state.iff1);
    assert!(cpu.state.iff2, "NMI keeps IFF2");
    assert_eq!(cpu.state.a, 0, "the fetched opcode is ignored");
    assert_eq!(cpu.state.sp, STACK_TOP - 2);
    assert_eq!(cpu.state.wz, 0x0066);
    assert_eq!(cpu.pc(), 0x0067);
    assert_eq!(cpu.state.r(), 3, "sampling NOP, NMI fetch, handler fetch");
}

#[test]
fn nmi_response_fetches_at_pc_then_pushes_in_11_clocks() {
    let mut cpu = interrupt_cpu(1);
    let mut bus = nmi_bus();
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 11 + 4);

    let mut expected = vec![
        (1, OpcodeFetch, RETURN_ADDRESS, 0x3C),
        (1, NmiAcknowledge, 0, 0),
    ];
    expected.extend(return_address_pushes(6));
    expected.push((12, OpcodeFetch, 0x0066, 0x00));
    assert_eq!(bus.transactions(start), expected);
    assert_nmi_response_state(&cpu);
}

#[test]
fn nmi_fetch_takes_the_m1_wait() {
    let mut cpu = interrupt_cpu(1);
    let mut bus = nmi_bus().with_wait(OpcodeFetch, RETURN_ADDRESS, 2);
    let start = run_sampling_nop(&mut cpu, &mut bus);

    assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);

    let mut expected = vec![
        (1, OpcodeFetch, RETURN_ADDRESS, 0x3C),
        (1, NmiAcknowledge, 0, 0),
    ];
    expected.extend(return_address_pushes(8));
    expected.push((14, OpcodeFetch, 0x0066, 0x00));
    assert_eq!(bus.transactions(start), expected);
    assert_nmi_response_state(&cpu);
}

/// A CPU halted by the HALT at 0x0000 with INC A after it.
fn halted_cpu(bus: &mut RecordingBus) -> Z80 {
    let mut cpu = interrupt_cpu(1);
    cpu.state.pc = 0x0000;
    bus.irq = false;
    bus.load(0x0000, &[0x76, 0x3C]);
    assert_eq!(cpu.run_for(4, bus), 4);
    assert!(cpu.halted());
    bus.accesses.clear();
    cpu
}

#[test]
fn halted_cycles_fetch_the_opcode_after_halt() {
    let mut bus = interrupt_bus(&[0xFF]);
    let mut cpu = halted_cpu(&mut bus);
    let start = bus.current_cycle;

    assert_eq!(cpu.run_for(8, &mut bus), 8);

    assert_eq!(
        bus.transactions(start),
        [
            (1, OpcodeFetch, 0x0001, 0x3C),
            (5, OpcodeFetch, 0x0001, 0x3C)
        ]
    );
    assert!(cpu.halted());
    assert_eq!(cpu.pc(), 0x0001);
    assert_eq!(cpu.state.a, 0);
    assert_eq!(cpu.state.r(), 3);
}

#[test]
fn halted_cycles_take_the_m1_wait() {
    let mut bus = interrupt_bus(&[0xFF]).with_wait(OpcodeFetch, 0x0001, 1);
    let mut cpu = halted_cpu(&mut bus);
    let start = bus.current_cycle;

    assert_eq!(cpu.run_for(8, &mut bus), 10);

    assert_eq!(
        bus.transactions(start),
        [
            (1, OpcodeFetch, 0x0001, 0x3C),
            (6, OpcodeFetch, 0x0001, 0x3C)
        ]
    );
    assert!(cpu.halted());
    assert_eq!(cpu.pc(), 0x0001);
    assert_eq!(bus.current_cycle, start + 10);
}

#[test]
fn irq_leaves_halt_with_the_address_after_halt() {
    let mut bus = interrupt_bus(&[0xFF]);
    let mut cpu = halted_cpu(&mut bus);
    let start = bus.current_cycle;
    bus.irq = true;

    assert_eq!(cpu.run_for(1, &mut bus), 13 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (3, InterruptAcknowledge, 0, 0xFF),
            (8, MemoryWrite, STACK_TOP - 1, 0x00),
            (11, MemoryWrite, STACK_TOP - 2, 0x01),
            (14, OpcodeFetch, 0x0038, 0x00),
        ]
    );
    assert!(!cpu.halted());
    assert_eq!(cpu.state.sp, STACK_TOP - 2);
    assert_maskable_response_state(&cpu, 0x0038);
}

#[test]
fn nmi_leaves_halt_with_the_address_after_halt() {
    let mut bus = interrupt_bus(&[0xFF]);
    let mut cpu = halted_cpu(&mut bus);
    let start = bus.current_cycle;
    bus.nmi = true;

    assert_eq!(cpu.run_for(1, &mut bus), 11 + 4);

    assert_eq!(
        bus.transactions(start),
        [
            (1, OpcodeFetch, 0x0001, 0x3C),
            (1, NmiAcknowledge, 0, 0),
            (6, MemoryWrite, STACK_TOP - 1, 0x00),
            (9, MemoryWrite, STACK_TOP - 2, 0x01),
            (12, OpcodeFetch, 0x0066, 0x00),
        ]
    );
    assert!(!cpu.halted());
    assert_nmi_response_state(&cpu);
}

/// RETI reports the return to the daisy chain at the M1 fetch of its 4D opcode.
#[test]
fn reti_notification_comes_with_the_4d_fetch() {
    let bus = execute_return_opcode([0xED, 0x4D]);

    assert_eq!(
        bus.transactions(0),
        [
            (1, OpcodeFetch, 0x0000, 0xED),
            (5, OpcodeFetch, 0x0001, 0x4D),
            (5, ReturnFromInterrupt, 0, 0),
            (9, MemoryRead, STACK_TOP, 0x34),
            (12, MemoryRead, STACK_TOP + 1, 0x12),
        ]
    );
}

#[test]
fn ei_defers_the_acknowledge_past_the_next_instruction() {
    let mut cpu = interrupt_cpu(1);
    cpu.state.iff1 = false;
    cpu.state.iff2 = false;
    let mut bus = interrupt_bus(&[0xFF]);
    bus.load(NOP_ADDRESS, &[0xFB, 0x00]);

    assert_eq!(cpu.run_for(21, &mut bus), 4 + 4 + 13 + 4);

    assert_eq!(
        bus.transactions(0),
        [
            (1, OpcodeFetch, NOP_ADDRESS, 0xFB),
            (5, OpcodeFetch, RETURN_ADDRESS, 0x00),
            (11, InterruptAcknowledge, 0, 0xFF),
            (16, MemoryWrite, STACK_TOP - 1, 0x12),
            (19, MemoryWrite, STACK_TOP - 2, 0x35),
            (22, OpcodeFetch, 0x0038, 0x00),
        ]
    );
}

/// CP 0x28 with A = 0 leaves F = 0xBB, so Q = 0xBB with X and Y set.
const COMPARE_SETTING_Q: [u8; 2] = [0xFE, 0x28];
/// F after CP 0x28 with A = 0.
const COMPARE_FLAGS: u8 = 0xBB;
/// SCF.
const SET_CARRY_FLAG: u8 = 0x37;
/// F after SCF with A = 0, F = 0xBB and Q = 0: X and Y come from F.
const SET_CARRY_FLAGS_AFTER_CLEARED_Q: u8 = 0xA9;
/// F after SCF with A = 0, F = 0xBB and Q = 0xBB: X and Y come from A.
const SET_CARRY_FLAGS_AFTER_SET_Q: u8 = 0x81;

#[test]
fn nmi_im1_and_im2_responses_clear_q() {
    for (name, mode, nmi, handler) in [
        ("IM1", 1, false, 0x0038),
        ("IM2", 2, false, 0x4000),
        ("NMI", 1, true, 0x0066),
    ] {
        let mut cpu = interrupt_cpu(mode);
        let mut bus = interrupt_bus(&[0xFE]);
        bus.irq = !nmi;
        bus.nmi = nmi;
        bus.load(NOP_ADDRESS, &COMPARE_SETTING_Q);
        bus.load(0x20FE, &[0x00, 0x40]);
        bus.load(handler, &[SET_CARRY_FLAG]);

        assert_eq!(cpu.run_for(7, &mut bus), 7);
        assert_eq!(cpu.state.q, COMPARE_FLAGS, "{name}");
        cpu.run_for(1, &mut bus);

        assert_eq!(cpu.pc(), handler + 1, "{name}");
        assert_eq!(
            cpu.state.flags.compress(),
            SET_CARRY_FLAGS_AFTER_CLEARED_Q,
            "{name}"
        );
    }
}

/// The instruction of an IM0 response sets Q like any instruction.
#[test]
fn im0_response_instruction_sets_q() {
    let mut cpu = interrupt_cpu(0);
    cpu.state.set_hl(0x3000);
    let mut bus = interrupt_bus(&[0xBE]);
    bus.load(0x3000, &[0x28]);
    bus.load(RETURN_ADDRESS, &[SET_CARRY_FLAG]);
    run_sampling_nop(&mut cpu, &mut bus);
    assert_eq!(cpu.state.q, 0);

    cpu.run_for(1, &mut bus);

    assert_eq!(cpu.pc(), RETURN_ADDRESS + 1);
    assert_eq!(cpu.state.flags.compress(), SET_CARRY_FLAGS_AFTER_SET_Q);
}

/// LD A,I.
const LOAD_A_FROM_I: [u8; 2] = [0xED, 0x57];

/// Runs LD A,I at [`NOP_ADDRESS`], which leaves P/V set from IFF2 and samples the
/// interrupt lines.
fn run_load_a_from_i(cpu: &mut Z80, bus: &mut RecordingBus) {
    bus.load(NOP_ADDRESS, &LOAD_A_FROM_I);
    assert_eq!(cpu.run_for(9, bus), 9);
    assert!(cpu.state.flags.parity_overflow());
    assert_eq!(cpu.state.p, 1);
}

#[test]
fn the_default_model_is_nmos() {
    assert_eq!(Z80::new(4_000_000).model(), Z80Model::Nmos);
    assert_eq!(Z80::default().model(), Z80Model::Nmos);
}

#[test]
fn nmos_irq_after_load_a_from_i_clears_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Nmos, 1);
    let mut bus = interrupt_bus(&[0xFF]);
    run_load_a_from_i(&mut cpu, &mut bus);

    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, InterruptAcknowledge), 1);
    assert_eq!(cpu.pc(), 0x0039);
    assert!(!cpu.state.flags.parity_overflow());
}

#[test]
fn cmos_irq_after_load_a_from_i_keeps_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Cmos, 1);
    assert_eq!(cpu.model(), Z80Model::Cmos);
    let mut bus = interrupt_bus(&[0xFF]);
    run_load_a_from_i(&mut cpu, &mut bus);

    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, InterruptAcknowledge), 1);
    assert_eq!(cpu.pc(), 0x0039);
    assert!(cpu.state.flags.parity_overflow());
}

#[test]
fn nmos_nmi_after_load_a_from_i_keeps_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Nmos, 1);
    let mut bus = interrupt_bus(&[0xFF]);
    bus.irq = false;
    bus.nmi = true;
    run_load_a_from_i(&mut cpu, &mut bus);

    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, NmiAcknowledge), 1);
    assert_eq!(cpu.pc(), 0x0067);
    assert!(cpu.state.flags.parity_overflow());
}

#[test]
fn nmos_irq_after_load_a_from_r_clears_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Nmos, 1);
    let mut bus = interrupt_bus(&[0xFF]);
    bus.load(NOP_ADDRESS, &[0xED, 0x5F]);
    assert_eq!(cpu.run_for(9, &mut bus), 9);
    assert!(cpu.state.flags.parity_overflow());
    assert_eq!(cpu.state.p, 1);

    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, InterruptAcknowledge), 1);
    assert_eq!(cpu.pc(), 0x0039);
    assert!(!cpu.state.flags.parity_overflow());
}

/// An IRQ accepted one instruction after LD A,I leaves P/V alone.
#[test]
fn nmos_irq_one_instruction_after_load_a_from_i_keeps_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Nmos, 1);
    let mut bus = interrupt_bus(&[0xFF]);
    bus.irq = false;
    run_load_a_from_i(&mut cpu, &mut bus);
    bus.irq = true;

    assert_eq!(cpu.run_for(4, &mut bus), 4);
    assert_eq!(count(&bus, InterruptAcknowledge), 0);
    assert_eq!(cpu.state.p, 0);
    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, InterruptAcknowledge), 1);
    assert_eq!(memory_word(&bus, STACK_TOP - 2), NOP_ADDRESS + 3);
    assert!(cpu.state.flags.parity_overflow());
}

/// EI defers the IRQ past LD A,I, which is then accepted right after LD A,I.
#[test]
fn nmos_irq_deferred_by_ei_to_after_load_a_from_i_clears_parity_overflow() {
    let mut cpu = model_interrupt_cpu(Z80Model::Nmos, 1);
    cpu.state.iff1 = false;
    cpu.state.iff2 = false;
    let mut bus = interrupt_bus(&[0xFF]);
    bus.load(NOP_ADDRESS, &[0xFB, 0xED, 0x57]);

    assert_eq!(cpu.run_for(13, &mut bus), 13);
    assert_eq!(count(&bus, InterruptAcknowledge), 0);
    assert!(cpu.state.flags.parity_overflow());
    cpu.run_for(1, &mut bus);

    assert_eq!(count(&bus, InterruptAcknowledge), 1);
    assert_eq!(memory_word(&bus, STACK_TOP - 2), NOP_ADDRESS + 3);
    assert!(!cpu.state.flags.parity_overflow());
}
