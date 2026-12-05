//! Protected mode ring changes: the call gates, the transfers to an inner level through call
//! gates and interrupt gates of INT and INTR, and the returns to an outer level with RETF and
//! IRET.
//!
//! The expected results come from [PRM] CALL, JMP, INT, RETF and IRET. A ring 3 program calls
//! the ring 0 code segment through the call gate at TEST_SELECTOR, and the TSS holds the ring 0
//! stack at INNER_STACK_POINTER. Each ring change path runs CLI as its first instruction at the
//! new level to check the IOPL decision against the new CPL.

#[path = "common/protected_mode_machine.rs"]
mod machine;

use cpu_286::{CS_CACHE, DS_CACHE, ES_CACHE, SS_CACHE};
use machine::*;

/// IRET.
const IRET: u8 = 0xCF;
/// RETF.
const FAR_RETURN: u8 = 0xCB;
/// CLI.
const CLI: u8 = 0xFA;
/// Opcode of a direct far CALL.
const FAR_CALL: u8 = 0x9A;
/// Opcode of a direct far JMP.
const FAR_JUMP: u8 = 0xEA;
/// Offset of the target code in the ring 0 code segment.
const TARGET_OFFSET: u16 = 0x0300;
/// Offset of the target code in the ring 3 code segment.
const RING3_TARGET_OFFSET: u16 = 0x0200;
/// Stack pointer of ring 0 in the TSS.
const INNER_STACK_POINTER: u16 = 0x8000;
/// Stack pointer of ring 3 in a return frame.
const OUTER_STACK_POINTER: u16 = 0x8000;
/// Vector of the software interrupt of the inner interrupt tests.
const SOFTWARE_VECTOR: u16 = 0x40;
/// NOP.
const NOP: u8 = 0x90;

/// Returns the error code of a fault with a selector: the selector with the two low bits clear.
const fn selector_error_code(selector: u16) -> u16 {
    selector & !3
}

/// Returns the bytes of a far CALL through a selector.
fn far_call(selector: u16) -> Vec<u8> {
    program(&[&[FAR_CALL], &far_pointer(0x9999, selector)])
}

/// Returns a ring 3 machine that runs a far CALL through the call gate at TEST_SELECTOR with
/// RPL 3. The gate has DPL 3, the parameter word count and the ring 0 code target. The TSS
/// holds the ring 0 stack, and the target holds the code.
fn inner_call_machine(word_count: u8, target_code: &[u8]) -> Machine {
    let mut machine = Machine::ring3(&far_call(TEST_SELECTOR | 3));
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (CODE_SELECTOR, TARGET_OFFSET), word_count);
    machine
        .bus
        .task_stack(0, STACK_SELECTOR, INNER_STACK_POINTER);
    machine
        .bus
        .place(CODE_BASE + u32::from(TARGET_OFFSET), target_code);
    machine
}

/// Returns the word of the ring 0 stack at an offset.
fn inner_stack_word(machine: &Machine, offset: u16) -> u16 {
    machine.bus.word(STACK_BASE + u32::from(offset))
}

/// Returns the words of the ring 0 stack from an offset on.
fn inner_stack_words<const COUNT: usize>(machine: &Machine, offset: u16) -> [u16; COUNT] {
    core::array::from_fn(|index| inner_stack_word(machine, offset + 2 * index as u16))
}

/// Places words at the stack pointer of a ring 0 machine.
fn place_inner_stack(machine: &mut Machine, words: &[u16]) {
    let top = STACK_BASE + u32::from(machine.state.sp);
    for (index, &word) in words.iter().enumerate() {
        machine.bus.place_word(top + 2 * index as u32, word);
    }
}

/// Returns a ring 0 machine that runs a return instruction with an outer frame on its stack:
/// the ring 3 target, the frame words between the CS and the outer SP, and the ring 3 stack.
fn outer_return_machine(instruction: &[u8], middle: &[u16], target_code: &[u8]) -> Machine {
    let mut machine = Machine::protected(instruction);
    let mut words = vec![RING3_TARGET_OFFSET, RING3_CODE_SELECTOR];
    words.extend_from_slice(middle);
    words.extend_from_slice(&[OUTER_STACK_POINTER, RING3_STACK_SELECTOR]);
    place_inner_stack(&mut machine, &words);
    machine.bus.place(
        RING3_CODE_BASE + u32::from(RING3_TARGET_OFFSET),
        target_code,
    );
    machine
}

/// Returns a ring 3 machine that runs INT SOFTWARE_VECTOR through a gate of DPL 3 to the ring
/// 0 code target.
fn inner_interrupt_machine(gate_type: u8, target_code: &[u8]) -> Machine {
    let mut machine = Machine::ring3(&[0xCD, SOFTWARE_VECTOR as u8]);
    machine
        .bus
        .gate(SOFTWARE_VECTOR, gate_type, 3, CODE_SELECTOR, TARGET_OFFSET);
    machine
        .bus
        .task_stack(0, STACK_SELECTOR, INNER_STACK_POINTER);
    machine
        .bus
        .place(CODE_BASE + u32::from(TARGET_OFFSET), target_code);
    machine
}

#[test]
fn far_call_through_a_call_gate_at_the_same_level_takes_the_gate_target() {
    let mut machine = Machine::protected(&far_call(TEST_SELECTOR));
    machine
        .bus
        .call_gate(TEST_SELECTOR, 0, (CODE_SELECTOR, TARGET_OFFSET), 0);
    machine
        .bus
        .place(CODE_BASE + u32::from(TARGET_OFFSET), &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, TARGET_OFFSET + 1));
    assert_eq!((state.ss, state.sp), (STACK_SELECTOR, STACK_POINTER - 4));
    assert_eq!(
        inner_stack_words::<2>(&machine, STACK_POINTER - 4),
        [PROGRAM_OFFSET + 5, CODE_SELECTOR]
    );
    assert_eq!(state.cpl, 0);
}

#[test]
fn far_jump_through_a_call_gate_at_the_same_level_pushes_nothing() {
    let mut machine = Machine::protected(&program(&[
        &[FAR_JUMP],
        &far_pointer(0x9999, TEST_SELECTOR),
    ]));
    machine
        .bus
        .call_gate(TEST_SELECTOR, 0, (CODE_SELECTOR, TARGET_OFFSET), 0);
    machine
        .bus
        .place(CODE_BASE + u32::from(TARGET_OFFSET), &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, TARGET_OFFSET + 1));
    assert_eq!(state.sp, STACK_POINTER);
    assert!(
        machine
            .bus
            .memory_writes()
            .iter()
            .all(|write| !(STACK_BASE..STACK_BASE + 0x1_0000).contains(&write.address))
    );
}

#[test]
fn far_call_through_a_call_gate_to_level_0_switches_to_the_stack_of_the_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, TARGET_OFFSET + 1));
    assert_eq!(state.cpl, 0);
    assert_eq!(
        (state.ss, state.sp),
        (STACK_SELECTOR, INNER_STACK_POINTER - 8)
    );
    assert_eq!(
        state.caches[SS_CACHE],
        cache(STACK_BASE, 0xFFFF, DATA_RIGHTS)
    );
    assert_eq!(
        state.caches[CS_CACHE],
        cache(CODE_BASE, 0xFFFF, CODE_RIGHTS)
    );
    assert_eq!(
        inner_stack_words::<4>(&machine, INNER_STACK_POINTER - 8),
        [
            PROGRAM_OFFSET + 5,
            RING3_CODE_SELECTOR,
            STACK_POINTER,
            RING3_STACK_SELECTOR
        ]
    );
}

#[test]
fn far_call_through_a_call_gate_to_level_0_copies_the_parameter_words() {
    let mut machine = inner_call_machine(3, &[HALT]);
    machine.state.sp = STACK_POINTER - 6;
    machine.bus.place(
        RING3_STACK_BASE + u32::from(STACK_POINTER - 6),
        &[0xAA, 0xAA, 0xBB, 0xBB, 0xCC, 0xCC],
    );
    let state = machine.run_to_halt();
    assert_eq!(state.sp, INNER_STACK_POINTER - 8 - 6);
    assert_eq!(
        inner_stack_words::<7>(&machine, INNER_STACK_POINTER - 14),
        [
            PROGRAM_OFFSET + 5,
            RING3_CODE_SELECTOR,
            0xAAAA,
            0xBBBB,
            0xCCCC,
            STACK_POINTER - 6,
            RING3_STACK_SELECTOR
        ]
    );
}

#[test]
fn far_call_through_a_call_gate_masks_the_parameter_count_to_5_bits() {
    let mut machine = inner_call_machine(0xE2, &[HALT]);
    machine.state.sp = STACK_POINTER - 4;
    machine.bus.place(
        RING3_STACK_BASE + u32::from(STACK_POINTER - 4),
        &[0xAA, 0xAA, 0xBB, 0xBB],
    );
    let state = machine.run_to_halt();
    assert_eq!(state.sp, INNER_STACK_POINTER - 8 - 4);
    assert_eq!(
        inner_stack_words::<6>(&machine, INNER_STACK_POINTER - 12),
        [
            PROGRAM_OFFSET + 5,
            RING3_CODE_SELECTOR,
            0xAAAA,
            0xBBBB,
            STACK_POINTER - 4,
            RING3_STACK_SELECTOR
        ]
    );
}

#[test]
fn far_call_through_a_call_gate_to_conforming_code_keeps_the_level_and_the_stack() {
    let mut machine = inner_call_machine(0, &[]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (HANDLER_SELECTOR, RING3_TARGET_OFFSET), 0);
    machine
        .bus
        .place(HANDLER_BASE + u32::from(RING3_TARGET_OFFSET), &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(
        (fault.cs, fault.ip),
        (HANDLER_SELECTOR | 3, RING3_TARGET_OFFSET)
    );
    assert_eq!(
        (fault.state.cpl, fault.state.ss, fault.stack_pointer),
        (3, RING3_STACK_SELECTOR, STACK_POINTER - 4)
    );
    let top = RING3_STACK_BASE + u32::from(STACK_POINTER - 4);
    assert_eq!(
        (machine.bus.word(top), machine.bus.word(top + 2)),
        (PROGRAM_OFFSET + 5, RING3_CODE_SELECTOR)
    );
}

#[test]
fn far_jump_through_a_call_gate_to_conforming_code_of_a_lower_dpl_keeps_the_level() {
    let mut machine = inner_call_machine(0, &[]);
    machine.bus.place(
        RING3_CODE_BASE + u32::from(PROGRAM_OFFSET),
        &program(&[&[FAR_JUMP], &far_pointer(0, TEST_SELECTOR | 3)]),
    );
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (HANDLER_SELECTOR, RING3_TARGET_OFFSET), 0);
    machine
        .bus
        .place(HANDLER_BASE + u32::from(RING3_TARGET_OFFSET), &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(
        (fault.cs, fault.ip),
        (HANDLER_SELECTOR | 3, RING3_TARGET_OFFSET)
    );
    assert_eq!((fault.state.cpl, fault.stack_pointer), (3, STACK_POINTER));
}

#[test]
fn call_gate_to_a_call_gate_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (SECOND_TEST_SELECTOR, TARGET_OFFSET), 0);
    machine
        .bus
        .call_gate(SECOND_TEST_SELECTOR, 3, (CODE_SELECTOR, TARGET_OFFSET), 0);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(SECOND_TEST_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
}

#[test]
fn far_call_to_level_0_runs_cli_at_the_new_level() {
    let mut machine = inner_call_machine(0, &[CLI, HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & INTERRUPT_FLAG, 0);
}

#[test]
fn far_jump_through_a_call_gate_to_an_inner_level_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine.bus.place(
        RING3_CODE_BASE + u32::from(PROGRAM_OFFSET),
        &program(&[&[FAR_JUMP], &far_pointer(0, TEST_SELECTOR | 3)]),
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(CODE_SELECTOR));
    assert_eq!(
        (fault.cs, fault.ip, fault.stack_pointer),
        (RING3_CODE_SELECTOR, PROGRAM_OFFSET, STACK_POINTER)
    );
}

#[test]
fn call_gate_below_the_cpl_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 0, (CODE_SELECTOR, TARGET_OFFSET), 0);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
}

#[test]
fn call_gate_below_the_rpl_raises_general_protection() {
    let mut machine = Machine::protected(&far_call(TEST_SELECTOR | 3));
    machine
        .bus
        .call_gate(TEST_SELECTOR, 0, (CODE_SELECTOR, TARGET_OFFSET), 0);
    machine.run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR));
}

#[test]
fn call_gate_that_is_not_present_raises_not_present() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine.bus.call_gate_rights(
        TEST_SELECTOR,
        0x60 | CALL_GATE,
        (CODE_SELECTOR, TARGET_OFFSET),
        0,
    );
    machine.run_to_fault(NOT_PRESENT, Some(TEST_SELECTOR));
}

#[test]
fn call_gate_to_a_null_selector_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (0, TARGET_OFFSET), 0);
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
}

#[test]
fn call_gate_to_a_data_segment_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (DATA_SELECTOR, TARGET_OFFSET), 0);
    machine.run_to_fault(GENERAL_PROTECTION, Some(DATA_SELECTOR));
}

#[test]
fn call_gate_to_a_code_segment_that_is_not_present_raises_not_present() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .call_gate(TEST_SELECTOR, 3, (SECOND_TEST_SELECTOR, TARGET_OFFSET), 0);
    machine
        .bus
        .descriptor(SECOND_TEST_SELECTOR, CODE_BASE, 0xFFFF, 0x1B);
    machine.run_to_fault(NOT_PRESENT, Some(SECOND_TEST_SELECTOR));
}

#[test]
fn call_gate_to_an_outer_level_raises_general_protection() {
    let mut machine = Machine::protected(&far_call(TEST_SELECTOR));
    machine
        .bus
        .call_gate(TEST_SELECTOR, 0, (RING3_CODE_SELECTOR, TARGET_OFFSET), 0);
    machine.run_to_fault(
        GENERAL_PROTECTION,
        Some(selector_error_code(RING3_CODE_SELECTOR)),
    );
}

/// Runs an inner transfer to a fault and asserts the vector, the error code and the frame of
/// the transfer instruction. The fault runs its handler at the level of the caller on the
/// stack of the caller, [PRM] CALL and INT. Returns the delivery.
fn run_to_inner_transfer_fault(machine: &mut Machine, vector: u16, error_code: u16) -> Fault {
    let fault = machine.run_to_fault(vector, Some(error_code));
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, PROGRAM_OFFSET),
        "trace {}",
        machine.tail()
    );
    assert_eq!(
        (fault.state.cpl, fault.state.ss, fault.stack_pointer),
        (3, RING3_STACK_SELECTOR, STACK_POINTER),
        "trace {}",
        machine.tail()
    );
    fault
}

#[test]
fn inner_call_with_a_null_stack_selector_in_the_tss_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine.bus.task_stack(0, 0, INNER_STACK_POINTER);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, 0);
}

#[test]
fn inner_call_with_a_stack_selector_beyond_the_table_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .task_stack(0, OUTSIDE_SELECTOR, INNER_STACK_POINTER);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, OUTSIDE_SELECTOR);
}

#[test]
fn inner_call_with_a_stack_rpl_other_than_the_new_level_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .task_stack(0, STACK_SELECTOR | 3, INNER_STACK_POINTER);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, STACK_SELECTOR);
}

#[test]
fn inner_call_with_a_stack_dpl_other_than_the_new_level_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .descriptor(STACK_SELECTOR, STACK_BASE, 0xFFFF, RING3_DATA_RIGHTS);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, STACK_SELECTOR);
}

#[test]
fn inner_call_with_a_read_only_stack_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .descriptor(STACK_SELECTOR, STACK_BASE, 0xFFFF, 0x91);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, STACK_SELECTOR);
}

#[test]
fn inner_call_with_a_stack_that_is_not_present_raises_a_stack_fault() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .descriptor(STACK_SELECTOR, STACK_BASE, 0xFFFF, 0x13);
    run_to_inner_transfer_fault(&mut machine, STACK_FAULT, STACK_SELECTOR);
}

#[test]
fn inner_call_with_a_stack_without_room_raises_a_stack_fault() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .descriptor(STACK_SELECTOR, STACK_BASE, 0x7FFF, DATA_RIGHTS);
    machine.bus.task_stack(0, STACK_SELECTOR, 4);
    run_to_inner_transfer_fault(&mut machine, STACK_FAULT, 0);
}

#[test]
fn inner_call_with_a_tss_below_the_stack_slot_raises_invalid_tss() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine.state.tr = SECOND_TEST_SELECTOR;
    machine.state.caches[cpu_286::TR_CACHE].limit = 3;
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, SECOND_TEST_SELECTOR);
}

#[test]
fn inner_call_with_an_offset_beyond_the_code_limit_raises_general_protection() {
    let mut machine = inner_call_machine(0, &[HALT]);
    machine
        .bus
        .descriptor(CODE_SELECTOR, CODE_BASE, TARGET_OFFSET - 1, CODE_RIGHTS);
    run_to_inner_transfer_fault(&mut machine, GENERAL_PROTECTION, 0);
}

#[test]
fn interrupt_to_level_0_with_a_null_stack_selector_in_the_tss_raises_invalid_tss() {
    let mut machine = inner_interrupt_machine(INTERRUPT_GATE, &[HALT]);
    machine.bus.task_stack(0, 0, INNER_STACK_POINTER);
    run_to_inner_transfer_fault(&mut machine, INVALID_TSS, 0);
}

/// INT with TF set traps after the INT, at the first instruction of its handler, [PRM] p.9-14
/// and p.C-2.
#[test]
fn interrupt_to_level_0_switches_to_the_stack_of_the_tss_and_traps_after_the_int() {
    let mut machine = inner_interrupt_machine(INTERRUPT_GATE, &[HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | TRAP_FLAG;
    machine.bus.place(
        HANDLER_BASE + u32::from(handler_offset(SINGLE_STEP)),
        &[HALT],
    );
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs, state.ip),
        (HANDLER_SELECTOR, handler_offset(SINGLE_STEP) + 1)
    );
    assert_eq!(state.cpl, 0);
    assert_eq!(
        (state.ss, state.sp),
        (STACK_SELECTOR, INNER_STACK_POINTER - 16)
    );
    assert_eq!(
        inner_stack_words::<8>(&machine, INNER_STACK_POINTER - 16),
        [
            TARGET_OFFSET,
            CODE_SELECTOR,
            INITIAL_FLAGS,
            PROGRAM_OFFSET + 2,
            RING3_CODE_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG | TRAP_FLAG,
            STACK_POINTER,
            RING3_STACK_SELECTOR
        ]
    );
    assert_eq!(state.flags & (INTERRUPT_FLAG | TRAP_FLAG), 0);
}

/// [PRM] Table 9-1 p.9-6: the gate DPL check applies to INT instructions only. INTR at level 3
/// through an interrupt gate of DPL 0 switches to the level 0 stack of the TSS.
#[test]
fn hardware_interrupt_at_level_3_ignores_the_gate_dpl() {
    let mut machine = inner_interrupt_machine(INTERRUPT_GATE, &[HALT]);
    machine.bus.place(
        RING3_CODE_BASE + u32::from(PROGRAM_OFFSET),
        &[NOP, NOP, HALT],
    );
    machine.bus.gate(
        SOFTWARE_VECTOR,
        INTERRUPT_GATE,
        0,
        CODE_SELECTOR,
        TARGET_OFFSET,
    );
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.interrupt_vector = SOFTWARE_VECTOR as u8;
    machine.bus.pins.interrupt_request_from = Some(0);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, TARGET_OFFSET + 1));
    assert_eq!(state.cpl, 0);
    assert_eq!(
        (state.ss, state.sp),
        (STACK_SELECTOR, INNER_STACK_POINTER - 10)
    );
    assert_eq!(
        inner_stack_words::<5>(&machine, INNER_STACK_POINTER - 10),
        [
            PROGRAM_OFFSET + 1,
            RING3_CODE_SELECTOR,
            INITIAL_FLAGS | INTERRUPT_FLAG,
            STACK_POINTER,
            RING3_STACK_SELECTOR
        ]
    );
}

#[test]
fn stack_fault_at_level_3_runs_its_handler_at_level_0_on_the_stack_of_the_tss() {
    let mut machine = Machine::ring3(&[0x50]);
    machine.state.caches[SS_CACHE].limit = 0x0004;
    machine
        .bus
        .gate(STACK_FAULT, INTERRUPT_GATE, 0, CODE_SELECTOR, TARGET_OFFSET);
    machine
        .bus
        .task_stack(0, STACK_SELECTOR, INNER_STACK_POINTER);
    machine
        .bus
        .place(CODE_BASE + u32::from(TARGET_OFFSET), &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, TARGET_OFFSET + 1));
    assert_eq!(
        (state.cpl, state.ss, state.sp),
        (0, STACK_SELECTOR, INNER_STACK_POINTER - 12)
    );
    assert_eq!(
        inner_stack_words::<6>(&machine, INNER_STACK_POINTER - 12),
        [
            0,
            PROGRAM_OFFSET,
            RING3_CODE_SELECTOR,
            INITIAL_FLAGS,
            STACK_POINTER,
            RING3_STACK_SELECTOR
        ]
    );
}

#[test]
fn interrupt_to_level_0_through_a_trap_gate_keeps_if() {
    let mut machine = inner_interrupt_machine(TRAP_GATE, &[HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & INTERRUPT_FLAG, INTERRUPT_FLAG);
    assert_eq!(state.sp, INNER_STACK_POINTER - 10);
}

#[test]
fn interrupt_to_level_0_runs_cli_at_the_new_level() {
    let mut machine = inner_interrupt_machine(TRAP_GATE, &[CLI, HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & INTERRUPT_FLAG, 0);
}

#[test]
fn far_return_to_level_3_loads_the_outer_stack() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, RING3_TARGET_OFFSET)
    );
    assert_eq!(fault.state.ss, RING3_STACK_SELECTOR);
    assert_eq!(fault.stack_pointer, OUTER_STACK_POINTER);
    assert_eq!(
        fault.state.caches[SS_CACHE],
        cache(RING3_STACK_BASE, 0xFFFF, RING3_DATA_RIGHTS)
    );
}

#[test]
fn far_return_with_an_immediate_to_level_3_releases_the_parameters_on_both_stacks() {
    let mut machine = outer_return_machine(&[0xCA, 0x04, 0x00], &[0x1111, 0x2222], &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(fault.ip, RING3_TARGET_OFFSET);
    assert_eq!(fault.stack_pointer, OUTER_STACK_POINTER + 4);
}

#[test]
fn far_return_to_level_3_with_iopl_0_faults_on_cli() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[CLI, HALT]);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, RING3_TARGET_OFFSET)
    );
}

#[test]
fn far_return_to_level_3_clears_a_data_segment_of_level_0() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine.state.es = RING3_DATA_SELECTOR;
    machine.state.caches[ES_CACHE] = cache(DATA_BASE, 0xFFFF, RING3_DATA_RIGHTS);
    let state = machine.run_to_ring3_halt().state;
    assert_eq!(state.ds, 0);
    assert_eq!(state.es, RING3_DATA_SELECTOR);
}

#[test]
fn far_return_to_level_3_clears_non_conforming_code_of_level_0() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine.state.es = CODE_SELECTOR;
    machine.state.caches[ES_CACHE] = cache(CODE_BASE, 0xFFFF, CODE_RIGHTS);
    let state = machine.run_to_ring3_halt().state;
    assert_eq!(state.es, 0);
}

#[test]
fn far_return_to_level_3_keeps_conforming_code_and_code_of_level_3() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine.state.ds = HANDLER_SELECTOR;
    machine.state.caches[DS_CACHE] = cache(HANDLER_BASE, 0xFFFF, CONFORMING_CODE_RIGHTS);
    machine.state.es = RING3_CODE_SELECTOR;
    machine.state.caches[ES_CACHE] = cache(RING3_CODE_BASE, 0xFFFF, RING3_CODE_RIGHTS);
    let state = machine.run_to_ring3_halt().state;
    assert_eq!(
        (state.ds, state.es),
        (HANDLER_SELECTOR, RING3_CODE_SELECTOR)
    );
    assert_eq!(
        state.caches[DS_CACHE],
        cache(HANDLER_BASE, 0xFFFF, CONFORMING_CODE_RIGHTS)
    );
}

#[test]
fn far_return_to_conforming_code_with_rpl_3_runs_at_level_3() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[]);
    place_inner_stack(
        &mut machine,
        &[
            RING3_TARGET_OFFSET,
            HANDLER_SELECTOR | 3,
            OUTER_STACK_POINTER,
            RING3_STACK_SELECTOR,
        ],
    );
    machine
        .bus
        .place(HANDLER_BASE + u32::from(RING3_TARGET_OFFSET), &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(
        (fault.cs, fault.ip),
        (HANDLER_SELECTOR | 3, RING3_TARGET_OFFSET)
    );
    assert_eq!(fault.state.cpl, 3);
    assert_eq!(fault.state.ss, RING3_STACK_SELECTOR);
}

#[test]
fn far_return_to_level_3_with_a_stack_rpl_other_than_3_raises_general_protection() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    place_inner_stack(
        &mut machine,
        &[
            RING3_TARGET_OFFSET,
            RING3_CODE_SELECTOR,
            OUTER_STACK_POINTER,
            RING3_STACK_SELECTOR & !3,
        ],
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(RING3_STACK_SELECTOR & !3));
    assert_eq!((fault.cs, fault.ip), (CODE_SELECTOR, PROGRAM_OFFSET));
}

#[test]
fn far_return_to_level_3_with_a_null_stack_selector_raises_general_protection() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    place_inner_stack(
        &mut machine,
        &[
            RING3_TARGET_OFFSET,
            RING3_CODE_SELECTOR,
            OUTER_STACK_POINTER,
            0,
        ],
    );
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
}

#[test]
fn far_return_to_level_3_with_a_stack_that_is_not_present_raises_a_stack_fault() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine
        .bus
        .descriptor(RING3_STACK_SELECTOR, RING3_STACK_BASE, 0xFFFF, 0x73);
    machine.run_to_fault(STACK_FAULT, Some(selector_error_code(RING3_STACK_SELECTOR)));
}

#[test]
fn far_return_to_level_3_with_a_stack_dpl_other_than_3_raises_general_protection() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine
        .bus
        .descriptor(RING3_STACK_SELECTOR, RING3_STACK_BASE, 0xFFFF, DATA_RIGHTS);
    let fault = machine.run_to_fault(
        GENERAL_PROTECTION,
        Some(selector_error_code(RING3_STACK_SELECTOR)),
    );
    assert_eq!((fault.cs, fault.ip), (CODE_SELECTOR, PROGRAM_OFFSET));
}

#[test]
fn far_return_to_level_3_with_a_read_only_stack_raises_general_protection() {
    let mut machine = outer_return_machine(&[FAR_RETURN], &[], &[HALT]);
    machine
        .bus
        .descriptor(RING3_STACK_SELECTOR, RING3_STACK_BASE, 0xFFFF, 0xF1);
    let fault = machine.run_to_fault(
        GENERAL_PROTECTION,
        Some(selector_error_code(RING3_STACK_SELECTOR)),
    );
    assert_eq!((fault.cs, fault.ip), (CODE_SELECTOR, PROGRAM_OFFSET));
}

#[test]
fn interrupt_return_to_level_3_with_iopl_0_faults_on_out_without_a_write() {
    let mut machine = outer_return_machine(&[IRET], &[INITIAL_FLAGS], &[0xEE, HALT]);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, RING3_TARGET_OFFSET)
    );
    assert!(machine.io_writes_before_delivery().is_empty());
}

#[test]
fn interrupt_return_to_level_3_loads_the_flags_and_the_outer_stack() {
    let flags = INITIAL_FLAGS | IOPL_FIELD | INTERRUPT_FLAG | ZERO_FLAG;
    let mut machine = outer_return_machine(&[IRET], &[flags], &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, RING3_TARGET_OFFSET)
    );
    assert_eq!(fault.flags, flags);
    assert_eq!(
        (fault.state.ss, fault.stack_pointer),
        (RING3_STACK_SELECTOR, OUTER_STACK_POINTER)
    );
    assert_eq!(fault.state.cpl, 3);
}

#[test]
fn interrupt_return_to_level_3_with_iopl_0_faults_on_cli() {
    let mut machine = outer_return_machine(&[IRET], &[INITIAL_FLAGS], &[CLI, HALT]);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, RING3_TARGET_OFFSET)
    );
}

#[test]
fn interrupt_return_to_level_3_with_iopl_3_runs_cli() {
    let flags = INITIAL_FLAGS | IOPL_FIELD | INTERRUPT_FLAG;
    let mut machine = outer_return_machine(&[IRET], &[flags], &[CLI, HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!(fault.ip, RING3_TARGET_OFFSET + 1);
    assert_eq!(fault.flags & INTERRUPT_FLAG, 0);
}

#[test]
fn interrupt_return_to_level_3_clears_a_data_segment_of_level_0() {
    let mut machine = outer_return_machine(&[IRET], &[INITIAL_FLAGS], &[HALT]);
    let state = machine.run_to_ring3_halt().state;
    assert_eq!((state.ds, state.es), (0, 0));
}

/// A save at every clock of an interrupt through a gate to an inner level restores into a fresh
/// core that runs on like the core without the restore.
#[test]
fn interrupt_to_an_inner_level_restores_at_every_clock() {
    let build = || inner_interrupt_machine(INTERRUPT_GATE, &[HALT]);
    let state = build().run_to_halt();
    assert_eq!(state.cs, CODE_SELECTOR);
    let clocks = clocks_to_end(build, &[], 4);
    assert_restore_at_every_clock(build, clocks);
}
