//! Protected mode functional tests of the clocked core on a flat host with descriptor builders.
//!
//! The expected results come from [PRM]. The tests check results only, and the protected mode
//! timing of the core is assumed. A fault ends with the interrupt delivery to its handler in the
//! conforming handler segment, and the test reads the error code and the frame from the stack.
//! The ring changes through gates and the returns to an outer level have their tests in
//! `protected_mode_rings.rs`, and the task switches in `protected_mode_tasks.rs`. The tests with
//! an external interrupt are in `protected_mode_interrupts.rs`, `protected_mode_rings.rs` and
//! `protected_mode_tasks.rs`.
//!
//! LMSW loads MSW bits 3 to 0 only, [PRM] LMSW. The error code of a fault with a selector has
//! the two low bits clear, where bit 0 is EXT and bit 1 is IDT, [PRM] p.9-13.

#[path = "common/protected_mode_machine.rs"]
mod machine;

use cpu_286::{CS_CACHE, CpuState, DS_CACHE, ES_CACHE, GDTR_CACHE, LDTR_CACHE, SS_CACHE, TR_CACHE};
use machine::*;

#[test]
fn store_machine_status_reads_the_machine_status_word() {
    let mut machine = Machine::real(&[0x0F, 0x01, 0xE0, HALT]);
    assert_eq!(machine.run_to_halt().ax, REAL_MACHINE_STATUS);
}

#[test]
fn load_machine_status_sets_protection_enable() {
    let mut machine = Machine::real(&[0xB8, 0x01, 0x00, 0x0F, 0x01, 0xF0, HALT]);
    assert_eq!(machine.run_to_halt().msw & 1, 1);
}

#[test]
fn load_machine_status_writes_only_bits_3_to_0() {
    let mut machine = Machine::real(&[0xB8, 0x06, 0x00, 0x0F, 0x01, 0xF0, HALT]);
    machine.state.msw = 0x7FF0;
    assert_eq!(machine.run_to_halt().msw, 0x7FF6);
}

#[test]
fn load_machine_status_cannot_clear_protection_enable() {
    let mut machine = Machine::real(&[
        0xB8, 0x01, 0x00, 0x0F, 0x01, 0xF0, 0xB8, 0x00, 0x00, 0x0F, 0x01, 0xF0, HALT,
    ]);
    assert_eq!(machine.run_to_halt().msw & 1, 1);
}

/// Asserts that an opcode raises interrupt 6 in real mode with a 6 byte frame and the IP of
/// the opcode.
fn assert_real_mode_invalid_opcode(opcode: u8) {
    let mut machine = Machine::real(&[opcode, 0x90]);
    machine
        .bus
        .place(u32::from(INVALID_OPCODE) * 4, &[0x00, 0x00, 0x00, 0x20]);
    machine.bus.place(0x2_0000, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs, state.ip),
        (0x2000, 0x0001),
        "opcode {opcode:02X}"
    );
    assert_eq!(state.sp, 0x1000 - 6);
    assert_eq!(machine.bus.word(0x3_0000 + 0x1000 - 6), 0x0050);
}

#[test]
fn opcode_66_raises_invalid_opcode_in_real_mode() {
    assert_real_mode_invalid_opcode(0x66);
}

#[test]
fn opcode_67_raises_invalid_opcode_in_real_mode() {
    assert_real_mode_invalid_opcode(0x67);
}

/// Asserts that an instruction longer than 10 bytes raises interrupt 13 in real mode without a
/// shutdown, [PRM] p.8-9, with a 6 byte frame of `flags`, CS and the IP of its first prefix.
fn assert_over_length_instruction_raises_interrupt_13(code: &[u8], flags: u16) {
    let mut machine = Machine::real(code);
    machine.state.flags = flags;
    machine
        .bus
        .place(u32::from(GENERAL_PROTECTION) * 4, &[0x40, 0x00, 0x00, 0x20]);
    machine.bus.place(0x2_0040, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (0x2000, 0x0041));
    assert_eq!(state.sp, 0x0FFA);
    assert_eq!(
        [0x0FFA, 0x0FFC, 0x0FFE].map(|offset| machine.bus.word(0x3_0000 + offset)),
        [0x0050, 0x1000, flags]
    );
}

#[test]
fn over_length_int_imm_raises_interrupt_13() {
    let mut code = vec![0x2E; 9];
    code.extend_from_slice(&[0xCD, 0x21]);
    assert_over_length_instruction_raises_interrupt_13(&code, INITIAL_FLAGS);
}

#[test]
fn over_length_int3_raises_interrupt_13() {
    let mut code = vec![0x2E; 10];
    code.push(0xCC);
    assert_over_length_instruction_raises_interrupt_13(&code, INITIAL_FLAGS);
}

#[test]
fn over_length_into_with_overflow_raises_interrupt_13() {
    let mut code = vec![0x2E; 10];
    code.push(0xCE);
    assert_over_length_instruction_raises_interrupt_13(&code, INITIAL_FLAGS | 0x0800);
}

#[test]
fn move_from_memory_offset_reads_through_the_segment_base() {
    let mut machine = Machine::protected(&[0xA0, 0x05, 0x00, HALT]);
    machine.bus.place(DATA_BASE + 5, &[0xAB]);
    assert_eq!(machine.run_to_halt().ax & 0xFF, 0xAB);
}

#[test]
fn move_from_memory_offset_beyond_the_limit_raises_general_protection() {
    let mut machine = Machine::protected(&[0xA0, 0x20, 0x00, HALT]);
    machine.state.caches[DS_CACHE].limit = 0x000F;
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
}

#[test]
fn move_to_memory_offset_writes_through_the_segment_base() {
    let mut machine = Machine::protected(&[0xA2, 0x10, 0x00, HALT]);
    machine.state.ax = 0x0042;
    machine.run_to_halt();
    assert_eq!(machine.bus.memory[(DATA_BASE + 0x10) as usize], 0x42);
}

#[test]
fn word_write_beyond_the_data_limit_raises_general_protection_without_a_write() {
    let mut machine = Machine::protected(&[0xA3, 0x20, 0x00, HALT]);
    machine.state.caches[DS_CACHE].limit = 0x0010;
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert!(machine.memory_writes_before_delivery().is_empty());
}

#[test]
fn translate_reads_through_the_segment_base() {
    let mut machine = Machine::protected(&[0xD7, HALT]);
    machine.state.bx = 0x0100;
    machine.state.ax = 0x0005;
    machine.bus.place(DATA_BASE + 0x105, &[0x7E]);
    assert_eq!(machine.run_to_halt().ax & 0xFF, 0x7E);
}

#[test]
fn translate_beyond_the_limit_raises_general_protection() {
    let mut machine = Machine::protected(&[0xD7, HALT]);
    machine.state.caches[DS_CACHE].limit = 0x000F;
    machine.state.bx = 0x0020;
    machine.state.ax = 0x0005;
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
}

#[test]
fn push_beyond_the_stack_limit_shuts_down_in_the_deliveries_on_the_same_stack() {
    let mut machine = Machine::protected(&[0x50, HALT]);
    machine.state.caches[SS_CACHE].limit = 0x0004;
    machine.run();
    assert!(machine.bus.shut_down(), "trace {}", machine.tail());
    let handler_rights_word = GDT_BASE + u32::from(HANDLER_SELECTOR) + 4;
    assert!(
        machine
            .bus
            .memory_writes()
            .iter()
            .all(|write| write.address == handler_rights_word)
    );
}

#[test]
fn data_segment_load_sets_the_accessed_bit() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_DS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x1234, 0x92);
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.rights(TEST_SELECTOR), 0x93);
    assert_eq!(state.ds, TEST_SELECTOR);
    assert_eq!(state.caches[DS_CACHE], cache(0x4_0000, 0x1234, 0x93));
}

#[test]
fn null_selector_loads_into_a_data_segment_register() {
    let mut machine = Machine::protected(&program(&[&move_ax(0x0003), &MOVE_ES_AX, &[HALT]]));
    let state = machine.run_to_halt();
    assert_eq!(state.es, 0x0003);
}

#[test]
fn null_selector_into_ss_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[&move_ax(0x0000), &MOVE_SS_AX, &[HALT]]));
    let state = machine.run_to_fault(GENERAL_PROTECTION, Some(0)).state;
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn selector_beyond_the_table_limit_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR))
        .state;
    assert!(machine.memory_writes_before_delivery().is_empty());
    machine.assert_segment_kept(&state, DS_CACHE);
}

#[test]
fn execute_only_code_into_ds_raises_general_protection_before_not_present() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_DS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, DATA_BASE, 0xFFFF, 0x18);
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR))
        .state;
    assert!(machine.memory_writes_before_delivery().is_empty());
    machine.assert_segment_kept(&state, DS_CACHE);
}

#[test]
fn not_present_data_segment_raises_not_present() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_DS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, DATA_BASE, 0xFFFF, 0x12);
    let state = machine.run_to_fault(NOT_PRESENT, Some(TEST_SELECTOR)).state;
    assert!(machine.memory_writes_before_delivery().is_empty());
    machine.assert_segment_kept(&state, DS_CACHE);
}

#[test]
fn data_segment_above_the_current_level_raises_general_protection() {
    let mut machine = Machine::ring3(&program(&[
        &move_ax(DATA_SELECTOR | 3),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(DATA_SELECTOR))
        .state;
    machine.assert_segment_kept(&state, DS_CACHE);
}

#[test]
fn code_segment_into_ss_raises_general_protection() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_SS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, STACK_BASE, 0xFFFF, 0x9B);
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR))
        .state;
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn stack_segment_of_another_level_raises_general_protection() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_SS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, STACK_BASE, 0xFFFF, 0xF3);
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR))
        .state;
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn not_present_stack_segment_raises_a_stack_fault() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_SS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, STACK_BASE, 0xFFFF, 0x13);
    let state = machine.run_to_fault(STACK_FAULT, Some(TEST_SELECTOR)).state;
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn stack_segment_load_takes_the_descriptor() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(TEST_SELECTOR), &MOVE_SS_AX, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x7FFF, 0x93);
    let state = machine.run_to_halt();
    assert_eq!(state.ss, TEST_SELECTOR);
    assert_eq!(state.caches[SS_CACHE], cache(0x4_0000, 0x7FFF, 0x93));
}

#[test]
fn pop_ds_loads_the_descriptor_and_advances_sp() {
    let mut machine = Machine::protected(&[0x1F, HALT]);
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x00FF, 0x93);
    machine
        .bus
        .place_word(STACK_BASE + u32::from(STACK_POINTER), TEST_SELECTOR);
    let state = machine.run_to_halt();
    assert_eq!(state.ds, TEST_SELECTOR);
    assert_eq!(state.sp, STACK_POINTER + 2);
    assert_eq!(state.caches[DS_CACHE], cache(0x4_0000, 0x00FF, 0x93));
}

#[test]
fn pop_es_with_a_bad_selector_keeps_sp() {
    let mut machine = Machine::protected(&[0x07, HALT]);
    machine
        .bus
        .place_word(STACK_BASE + u32::from(STACK_POINTER), OUTSIDE_SELECTOR);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
    machine.assert_segment_kept(&fault.state, ES_CACHE);
}

#[test]
fn load_far_pointer_into_ds_and_es() {
    let mut machine = Machine::protected(&[0xC5, 0x36, 0x00, 0x02, 0xC4, 0x3E, 0x04, 0x02, HALT]);
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x0FFF, 0x93);
    machine
        .bus
        .descriptor(SECOND_TEST_SELECTOR, 0x4_8000, 0x0FFF, 0x93);
    machine.bus.place_word(DATA_BASE + 0x200, 0x1234);
    machine.bus.place_word(DATA_BASE + 0x202, TEST_SELECTOR);
    machine.bus.place_word(0x4_0204, 0x5678);
    machine.bus.place_word(0x4_0206, SECOND_TEST_SELECTOR);
    let state = machine.run_to_halt();
    assert_eq!((state.si, state.ds), (0x1234, TEST_SELECTOR));
    assert_eq!((state.di, state.es), (0x5678, SECOND_TEST_SELECTOR));
    assert_eq!(state.caches[ES_CACHE], cache(0x4_8000, 0x0FFF, 0x93));
}

#[test]
fn load_far_pointer_with_a_null_selector_loads_es() {
    let mut machine = Machine::protected(&[0xC4, 0x3E, 0x00, 0x02, HALT]);
    machine.bus.place_word(DATA_BASE + 0x200, 0x5678);
    machine.bus.place_word(DATA_BASE + 0x202, 0x0000);
    let state = machine.run_to_halt();
    assert_eq!((state.di, state.es), (0x5678, 0x0000));
}

#[test]
fn load_far_pointer_with_a_bad_selector_keeps_the_offset_register() {
    let mut machine = Machine::protected(&[0xC5, 0x36, 0x00, 0x02, HALT]);
    machine.state.si = 0x4321;
    machine.bus.place_word(DATA_BASE + 0x200, 0x1234);
    machine.bus.place_word(DATA_BASE + 0x202, OUTSIDE_SELECTOR);
    let state = machine
        .run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR))
        .state;
    assert_eq!(state.si, 0x4321);
    machine.assert_segment_kept(&state, DS_CACHE);
}

#[test]
fn load_global_table_at_level_3_raises_general_protection() {
    let mut machine = Machine::ring3(&[0x0F, 0x01, 0x16, 0x00, 0x02, HALT]);
    let state = machine.run_to_fault(GENERAL_PROTECTION, Some(0)).state;
    assert!(!machine.trace.contains(&HALT_ENTRY));
    assert_eq!(
        state.caches[GDTR_CACHE],
        cache(GDT_BASE, GDT_ENTRIES * 8 - 1, 0)
    );
}

/// MOV BX, imm16.
fn move_bx(value: u16) -> [u8; 3] {
    let [low, high] = value.to_le_bytes();
    [0xBB, low, high]
}

/// LLDT AX.
const LOAD_LOCAL_TABLE_AX: [u8; 3] = [0x0F, 0x00, 0xD0];
/// LTR AX.
const LOAD_TASK_REGISTER_AX: [u8; 3] = [0x0F, 0x00, 0xD8];
/// SLDT CX.
const STORE_LOCAL_TABLE_CX: [u8; 3] = [0x0F, 0x00, 0xC1];
/// STR DX.
const STORE_TASK_REGISTER_DX: [u8; 3] = [0x0F, 0x00, 0xCA];
/// VERR AX.
const VERIFY_READ_AX: [u8; 3] = [0x0F, 0x00, 0xE0];
/// VERW AX.
const VERIFY_WRITE_AX: [u8; 3] = [0x0F, 0x00, 0xE8];
/// LAR AX, BX.
const LOAD_ACCESS_RIGHTS: [u8; 3] = [0x0F, 0x02, 0xC3];
/// LSL AX, BX.
const LOAD_SEGMENT_LIMIT: [u8; 3] = [0x0F, 0x03, 0xC3];
/// ARPL AX, BX.
const ADJUST_RPL: [u8; 2] = [0x63, 0xD8];

#[test]
fn load_local_table_with_ti_set_raises_general_protection() {
    let mut machine =
        Machine::protected(&program(&[&move_ax(0x0004), &LOAD_LOCAL_TABLE_AX, &[HALT]]));
    machine.run_to_fault(GENERAL_PROTECTION, Some(0x0004));
}

#[test]
fn load_local_table_loads_the_cache_and_store_reads_the_selector() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(TEST_SELECTOR),
        &LOAD_LOCAL_TABLE_AX,
        &STORE_LOCAL_TABLE_CX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x00FF, 0x82);
    let state = machine.run_to_halt();
    assert_eq!(state.ldtr, TEST_SELECTOR);
    assert_eq!(state.cx, TEST_SELECTOR);
    let table = state.caches[LDTR_CACHE];
    assert_eq!((table.base, table.limit), (0x4_0000, 0x00FF));
}

#[test]
fn local_selector_after_load_local_table_reads_the_local_table() {
    let local_selector = 0x0008 | 0x0004;
    let mut machine = Machine::protected(&program(&[
        &move_ax(TEST_SELECTOR),
        &LOAD_LOCAL_TABLE_AX,
        &move_ax(local_selector),
        &MOVE_ES_AX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x00FF, 0x82);
    machine
        .bus
        .place(0x4_0008, &[0xFF, 0x0F, 0x00, 0x80, 0x04, 0x93, 0x00, 0x00]);
    let state = machine.run_to_halt();
    assert_eq!(state.es, local_selector);
    assert_eq!(state.caches[ES_CACHE], cache(0x4_8000, 0x0FFF, 0x93));
}

#[test]
fn null_local_table_faults_a_local_reference() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(0x0000),
        &LOAD_LOCAL_TABLE_AX,
        &move_ax(0x000C),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine.state.caches[LDTR_CACHE] = cache(0x4_0000, 0x00FF, 0x82);
    machine.run_to_fault(GENERAL_PROTECTION, Some(0x000C));
}

#[test]
fn load_local_table_of_a_data_segment_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(TEST_SELECTOR),
        &LOAD_LOCAL_TABLE_AX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x00FF, 0x93);
    machine.run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR));
}

#[test]
fn load_task_register_marks_the_descriptor_busy() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(TEST_SELECTOR),
        &LOAD_TASK_REGISTER_AX,
        &STORE_TASK_REGISTER_DX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x6_0000, 0x002B, 0x81);
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.rights(TEST_SELECTOR), 0x83);
    assert_eq!((state.tr, state.dx), (TEST_SELECTOR, TEST_SELECTOR));
    assert_eq!(state.caches[TR_CACHE], cache(0x6_0000, 0x002B, 0x83));
}

#[test]
fn load_task_register_of_a_busy_descriptor_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(TEST_SELECTOR),
        &LOAD_TASK_REGISTER_AX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x6_0000, 0x002B, 0x83);
    machine.run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR));
    assert!(machine.memory_writes_before_delivery().is_empty());
}

#[test]
fn load_task_register_with_a_null_selector_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(0x0000),
        &LOAD_TASK_REGISTER_AX,
        &[HALT],
    ]));
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
}

#[test]
fn load_access_rights_of_a_task_state_segment() {
    let mut machine = Machine::protected(&program(&[
        &move_bx(TEST_SELECTOR),
        &LOAD_ACCESS_RIGHTS,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x6_0000, 0x002B, 0x81);
    let state = machine.run_to_halt();
    assert_ne!(state.flags & ZERO_FLAG, 0);
    assert_eq!(state.ax, 0x8100);
}

#[test]
fn load_access_rights_of_a_null_selector_clears_zf() {
    let mut machine =
        Machine::protected(&program(&[&move_bx(0x0000), &LOAD_ACCESS_RIGHTS, &[HALT]]));
    machine.state.ax = 0x1234;
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & ZERO_FLAG, 0);
    assert_eq!(state.ax, 0x1234);
}

#[test]
fn load_segment_limit_reads_the_limit() {
    let mut machine = Machine::protected(&program(&[
        &move_bx(TEST_SELECTOR),
        &LOAD_SEGMENT_LIMIT,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x4_0000, 0x1234, 0xF3);
    let state = machine.run_to_halt();
    assert_ne!(state.flags & ZERO_FLAG, 0);
    assert_eq!(state.ax, 0x1234);
}

#[test]
fn load_segment_limit_of_a_call_gate_clears_zf() {
    let mut machine = Machine::protected(&program(&[
        &move_bx(TEST_SELECTOR),
        &LOAD_SEGMENT_LIMIT,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x6_0000, 0x002B, 0x84);
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & ZERO_FLAG, 0);
}

#[test]
fn verify_read_of_conforming_code_ignores_the_privilege() {
    let mut machine = Machine::ring3(&program(&[
        &move_ax(TEST_SELECTOR),
        &VERIFY_READ_AX,
        &[HALT],
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0xFFFF, 0x9E);
    let state = machine.run_to_ring3_halt().state;
    assert_ne!(state.flags & ZERO_FLAG, 0);
}

#[test]
fn verify_read_of_a_more_privileged_data_segment_clears_zf() {
    let mut machine = Machine::ring3(&program(&[
        &move_ax(DATA_SELECTOR | 3),
        &VERIFY_READ_AX,
        &[HALT],
    ]));
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    let state = machine.run_to_ring3_halt().state;
    assert_eq!(state.flags & ZERO_FLAG, 0);
}

#[test]
fn verify_write_separates_data_from_code() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(DATA_SELECTOR),
        &VERIFY_WRITE_AX,
        &[HALT],
    ]));
    assert_ne!(machine.run_to_halt().flags & ZERO_FLAG, 0);
    let mut machine = Machine::protected(&program(&[
        &move_ax(CODE_SELECTOR),
        &VERIFY_WRITE_AX,
        &[HALT],
    ]));
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    assert_eq!(machine.run_to_halt().flags & ZERO_FLAG, 0);
}

/// LAR, LSL, VERR and VERW with the selector in BX. LAR and LSL write DX.
const VERIFY_BX: [[u8; 3]; 4] = [
    [0x0F, 0x02, 0xD3],
    [0x0F, 0x03, 0xD3],
    [0x0F, 0x00, 0xE3],
    [0x0F, 0x00, 0xEB],
];

#[test]
fn memory_reads_after_a_failed_verify_see_memory() {
    for verify in VERIFY_BX {
        for selector in [0x0000, 0x0001, OUTSIDE_SELECTOR] {
            let mut machine = Machine::protected(&program(&[
                &move_bx(selector),
                &verify,
                &[0xA1, 0x00, 0x02],
                &[0x8B, 0x0E, 0x02, 0x02],
                &[HALT],
            ]));
            machine.bus.place_word(DATA_BASE + 0x200, 0x1111);
            machine.bus.place_word(DATA_BASE + 0x202, 0x2222);
            let state = machine.run_to_halt();
            assert_eq!(
                (state.ax, state.cx),
                (0x1111, 0x2222),
                "{verify:02X?} selector {selector:04X}"
            );
            assert_eq!(state.flags & ZERO_FLAG, 0);
        }
    }
}

/// Table under test of a verify with a descriptor read outside the table limit.
#[derive(Debug, Clone, Copy)]
enum ProbeTable {
    Global,
    Local,
}

/// Base of the local descriptor table of the verify tests.
const PROBE_LOCAL_TABLE_BASE: u32 = 0x4_0000;

/// Runs LAR, LSL, VERR and VERW with a selector whose descriptor read violates the limit of
/// its table. Asserts ZF clear, DX unchanged, no exception and the next instruction run, [PRM]
/// p.8-60. It also asserts no read of the descriptor: the read of +4 comes first, and the
/// assumed event of its violation ends the path before the read of +0.
fn assert_verify_outside_the_table(table: ProbeTable, limit: u16, selector: u16) {
    for verify in VERIFY_BX {
        let mut machine = Machine::protected(&program(&[
            &move_bx(selector),
            &verify,
            &[0xB9, 0x55, 0x55],
            &[HALT],
        ]));
        let base = match table {
            ProbeTable::Global => {
                machine.state.caches[GDTR_CACHE].limit = limit;
                GDT_BASE
            }
            ProbeTable::Local => {
                machine.state.caches[LDTR_CACHE] = cache(PROBE_LOCAL_TABLE_BASE, limit, 0x82);
                PROBE_LOCAL_TABLE_BASE
            }
        };
        let descriptor = base + u32::from(selector & !7);
        machine.state.dx = 0x1234;
        machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
        let state = machine.run_to_halt();
        let context = format!("{verify:02X?} {table:?} selector {selector:04X}");
        assert_eq!(state.flags & ZERO_FLAG, 0, "{context}");
        assert_eq!(state.dx, 0x1234, "{context}");
        assert_eq!(state.cx, 0x5555, "{context}");
        let descriptor_reads: Vec<u32> = machine
            .bus
            .memory_reads
            .iter()
            .copied()
            .filter(|address| (descriptor..descriptor + 8).contains(address))
            .collect();
        assert!(
            descriptor_reads.is_empty(),
            "{context} reads {descriptor_reads:X?}"
        );
    }
}

#[test]
fn verify_of_a_selector_beyond_the_global_table_limit_clears_zf_without_a_fault() {
    assert_verify_outside_the_table(ProbeTable::Global, GDT_ENTRIES * 8 - 1, OUTSIDE_SELECTOR);
}

#[test]
fn verify_of_a_selector_beyond_the_local_table_limit_clears_zf_without_a_fault() {
    assert_verify_outside_the_table(ProbeTable::Local, 0x000F, 0x0014);
}

#[test]
fn verify_of_a_descriptor_that_crosses_the_global_table_limit_clears_zf_without_a_fault() {
    assert_verify_outside_the_table(ProbeTable::Global, TEST_SELECTOR + 3, TEST_SELECTOR);
}

#[test]
fn verify_of_a_descriptor_that_crosses_the_local_table_limit_clears_zf_without_a_fault() {
    assert_verify_outside_the_table(ProbeTable::Local, 0x000B, 0x000C);
}

#[test]
fn verify_of_a_null_selector_in_a_short_global_table_clears_zf_without_a_fault() {
    assert_verify_outside_the_table(ProbeTable::Global, 0x0003, 0x0000);
}

#[test]
fn adjust_rpl_raises_a_lower_rpl() {
    let mut machine = Machine::protected(&program(&[&ADJUST_RPL, &[HALT]]));
    machine.state.ax = 0x0021;
    machine.state.bx = 0x0013;
    let state = machine.run_to_halt();
    assert_eq!(state.ax, 0x0023);
    assert_ne!(state.flags & ZERO_FLAG, 0);
}

#[test]
fn adjust_rpl_keeps_a_higher_rpl() {
    let mut machine = Machine::protected(&program(&[&ADJUST_RPL, &[HALT]]));
    machine.state.ax = 0x0022;
    machine.state.bx = 0x0011;
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    let state = machine.run_to_halt();
    assert_eq!(state.ax, 0x0022);
    assert_eq!(state.flags & ZERO_FLAG, 0);
}

/// NOP.
const NO_OPERATION: u8 = 0x90;
/// Number of NOPs behind an instruction, more bytes than the code queue holds.
const STRAIGHT_CODE_LENGTH: usize = 16;

/// Returns an instruction followed by straight code longer than the code queue, MOV CX, 5555 and
/// HLT.
fn with_straight_code(instruction: &[u8]) -> Vec<u8> {
    program(&[
        instruction,
        &[NO_OPERATION; STRAIGHT_CODE_LENGTH],
        &[0xB9, 0x55, 0x55],
        &[HALT],
    ])
}

#[test]
fn adjust_rpl_without_an_adjust_continues_with_straight_code() {
    let mut machine = Machine::protected(&with_straight_code(&ADJUST_RPL));
    machine.state.ax = 0x0022;
    machine.state.bx = 0x0011;
    let state = machine.run_to_halt();
    assert_eq!((state.ax, state.cx), (0x0022, 0x5555));
}

#[test]
fn verify_of_a_null_selector_continues_with_straight_code() {
    for verify in VERIFY_BX {
        let mut machine = Machine::protected(&with_straight_code(&verify));
        let state = machine.run_to_halt();
        assert_eq!(state.cx, 0x5555, "{verify:02X?}");
        assert_eq!(state.flags & ZERO_FLAG, 0, "{verify:02X?}");
    }
}

#[test]
fn adjust_rpl_in_memory_adjusts_only_a_lower_rpl() {
    let mut machine = Machine::protected(&[0x63, 0x1E, 0x00, 0x02, HALT]);
    machine.bus.place_word(DATA_BASE + 0x200, 0x0020);
    machine.state.bx = 0x0002;
    let state = machine.run_to_halt();
    assert_eq!(machine.bus.word(DATA_BASE + 0x200), 0x0022);
    assert_ne!(state.flags & ZERO_FLAG, 0);
    let mut machine = Machine::protected(&[0x63, 0x1E, 0x00, 0x02, HALT]);
    machine.bus.place_word(DATA_BASE + 0x200, 0x0023);
    machine.state.bx = 0x0002;
    let state = machine.run_to_halt();
    assert_eq!(state.flags & ZERO_FLAG, 0);
    assert_eq!(machine.bus.word(DATA_BASE + 0x200), 0x0023);
}

#[test]
fn local_table_instructions_raise_invalid_opcode_in_real_mode() {
    for code in [LOAD_LOCAL_TABLE_AX, LOAD_ACCESS_RIGHTS, LOAD_SEGMENT_LIMIT] {
        let mut machine = Machine::real(&[code[0], code[1], code[2], 0x90]);
        machine
            .bus
            .place(u32::from(INVALID_OPCODE) * 4, &[0x00, 0x00, 0x00, 0x20]);
        machine.bus.place(0x2_0000, &[HALT]);
        let state = machine.run_to_halt();
        assert_eq!((state.cs, state.ip), (0x2000, 0x0001), "{code:02X?}");
    }
}

#[test]
fn far_jump_to_conforming_code_sets_the_rpl_to_cpl() {
    let mut machine = Machine::protected(&program(&[
        &[0xEA],
        &far_pointer(0x2000, TEST_SELECTOR | 1),
    ]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0xFFFF, 0x9E);
    machine.bus.place(CODE_BASE + 0x2000, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (TEST_SELECTOR, 0x2001));
    assert_eq!(state.cpl, 0);
}

#[test]
fn far_call_at_the_same_level_pushes_cs_and_ip() {
    let mut machine = Machine::protected(&program(&[&[0x9A], &far_pointer(0x0300, TEST_SELECTOR)]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x5_8000, 0x0FFF, 0x9A);
    machine.bus.place(0x5_8300, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (TEST_SELECTOR, 0x0301));
    assert_eq!(state.sp, STACK_POINTER - 4);
    assert_eq!(
        machine.bus.word(STACK_BASE + u32::from(STACK_POINTER) - 2),
        CODE_SELECTOR
    );
    assert_eq!(
        machine.bus.word(STACK_BASE + u32::from(STACK_POINTER) - 4),
        PROGRAM_OFFSET + 5
    );
    assert_eq!(state.caches[CS_CACHE], cache(0x5_8000, 0x0FFF, 0x9B));
    assert_eq!(machine.bus.rights(TEST_SELECTOR), 0x9B);
}

#[test]
fn indirect_far_call_through_memory_pushes_the_return_address() {
    let mut machine = Machine::protected(&[0xFF, 0x1E, 0x00, 0x01, HALT]);
    machine
        .bus
        .place(DATA_BASE + 0x100, &far_pointer(0x0300, TEST_SELECTOR));
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x5_8000, 0x0FFF, 0x9B);
    machine.bus.place(0x5_8300, &[HALT]);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (TEST_SELECTOR, 0x0301));
    assert_eq!(
        machine.bus.word(STACK_BASE + u32::from(STACK_POINTER) - 4),
        PROGRAM_OFFSET + 4
    );
}

#[test]
fn indirect_far_call_with_an_invalid_selector_pushes_nothing() {
    let mut machine = Machine::protected(&[0xFF, 0x1E, 0x00, 0x01, HALT]);
    machine
        .bus
        .place(DATA_BASE + 0x100, &far_pointer(0x1234, OUTSIDE_SELECTOR));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
    assert!(machine.memory_writes_before_delivery().is_empty());
}

#[test]
fn far_call_to_a_data_segment_raises_general_protection() {
    let mut machine = Machine::protected(&program(&[&[0x9A], &far_pointer(0x0300, DATA_SELECTOR)]));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(DATA_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
}

#[test]
fn far_return_at_the_same_level_pops_ip_and_cs() {
    let mut machine = Machine::protected(&[0xCB]);
    machine
        .bus
        .descriptor(TEST_SELECTOR, 0x5_8000, 0x0FFF, 0x9A);
    machine.bus.place(0x5_8200, &[HALT]);
    machine.bus.place(
        STACK_BASE + u32::from(STACK_POINTER),
        &far_pointer(0x0200, TEST_SELECTOR),
    );
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (TEST_SELECTOR, 0x0201));
    assert_eq!(state.sp, STACK_POINTER + 4);
    assert_eq!(state.cpl, 0);
    assert_eq!(state.caches[CS_CACHE], cache(0x5_8000, 0x0FFF, 0x9B));
}

#[test]
fn far_return_with_an_immediate_releases_the_parameters() {
    let mut machine = Machine::protected(&[0xCA, 0x06, 0x00]);
    machine.bus.place(CODE_BASE + 0x0200, &[HALT]);
    machine.bus.place(
        STACK_BASE + u32::from(STACK_POINTER) - 8,
        &far_pointer(0x0200, CODE_SELECTOR),
    );
    machine.state.sp = STACK_POINTER - 8;
    let state = machine.run_to_halt();
    assert_eq!(state.ip, 0x0201);
    assert_eq!(state.sp, STACK_POINTER - 8 + 4 + 6);
}

/// The test fixes the behavior of the RETF microcode path, which holds no limit test of the new
/// IP, where [PRM] RETF gives #GP(0) at the RETF.
#[test]
fn far_return_beyond_the_code_limit_faults_at_the_target() {
    let mut machine = Machine::protected(&[0xCB]);
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0x0100, CODE_RIGHTS);
    machine.bus.place(
        STACK_BASE + u32::from(STACK_POINTER),
        &far_pointer(0x0200, TEST_SELECTOR),
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert_eq!(
        (fault.cs, fault.ip, fault.stack_pointer),
        (TEST_SELECTOR, 0x0200, STACK_POINTER + 4)
    );
}

#[test]
fn far_return_to_code_with_a_dpl_other_than_the_rpl_raises_general_protection() {
    let mut machine = Machine::protected(&[0xCB]);
    machine
        .bus
        .descriptor(TEST_SELECTOR, RING3_CODE_BASE, 0xFFFF, CODE_RIGHTS);
    let stack = STACK_BASE + u32::from(STACK_POINTER);
    machine
        .bus
        .place(stack, &far_pointer(0x0100, TEST_SELECTOR | 3));
    machine
        .bus
        .place(stack + 4, &far_pointer(0xFF00, RING3_STACK_SELECTOR));
    machine.run_to_fault(GENERAL_PROTECTION, Some(TEST_SELECTOR));
}

#[test]
fn far_return_to_a_more_privileged_level_raises_general_protection() {
    let mut machine = Machine::ring3(&[0xCB]);
    let stack = RING3_STACK_BASE + u32::from(STACK_POINTER);
    machine
        .bus
        .place(stack, &far_pointer(0x0200, CODE_SELECTOR));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(CODE_SELECTOR));
    assert_eq!(fault.stack_pointer, STACK_POINTER);
}

#[test]
fn pop_flags_at_level_0_sets_iopl_and_nested_task() {
    let mut machine = Machine::protected(&[0x68, 0x02, 0x70, 0x9D, 0x9C, 0x58, HALT]);
    let state = machine.run_to_halt();
    assert_eq!(state.ax & IOPL_FIELD, IOPL_FIELD);
    assert_ne!(state.ax & NESTED_TASK_FLAG, 0);
}

#[test]
fn pop_flags_at_level_3_keeps_iopl_and_if_and_sets_nested_task() {
    let mut machine = Machine::ring3(&[0x68, 0xC3, 0x72, 0x9D, HALT]);
    let flags = machine.run_to_ring3_halt().flags;
    assert_eq!(flags & (IOPL_FIELD | INTERRUPT_FLAG), 0);
    assert_ne!(flags & NESTED_TASK_FLAG, 0);
    assert_eq!(flags & 0x00FF, 0x00C3);
}

#[test]
fn pop_flags_at_iopl_changes_if() {
    let mut machine = Machine::ring3(&[0x68, 0x02, 0x32, 0x9D, HALT]);
    machine.state.flags = INITIAL_FLAGS | IOPL_FIELD;
    let flags = machine.run_to_ring3_halt().flags;
    assert_ne!(flags & INTERRUPT_FLAG, 0);
    assert_eq!(flags & IOPL_FIELD, IOPL_FIELD);
}

/// Places an interrupt return frame (IP, CS and FLAGS) at the stack pointer of the machine.
fn place_return_frame(
    machine: &mut Machine,
    stack_base: u32,
    offset: u16,
    selector: u16,
    flags: u16,
) {
    let top = stack_base + u32::from(machine.state.sp);
    machine.bus.place_word(top, offset);
    machine.bus.place_word(top + 2, selector);
    machine.bus.place_word(top + 4, flags);
}

#[test]
fn interrupt_return_at_level_0_restores_every_flag() {
    let mut machine = Machine::protected(&[0xCF]);
    machine.bus.place(CODE_BASE + 0x0200, &[HALT]);
    place_return_frame(&mut machine, STACK_BASE, 0x0200, CODE_SELECTOR, 0x72C3);
    let state = machine.run_to_halt();
    assert_eq!((state.cs, state.ip), (CODE_SELECTOR, 0x0201));
    assert_eq!(state.sp, STACK_POINTER.wrapping_add(6));
    assert_eq!(state.flags, 0x72C3);
}

#[test]
fn interrupt_return_at_level_3_keeps_iopl_and_if_and_sets_nested_task() {
    let mut machine = Machine::ring3(&[0xCF]);
    machine.bus.place(RING3_CODE_BASE + 0x0200, &[HALT]);
    place_return_frame(
        &mut machine,
        RING3_STACK_BASE,
        0x0200,
        RING3_CODE_SELECTOR,
        0x72C3,
    );
    let flags = machine.run_to_ring3_halt().flags;
    assert_eq!(flags & (IOPL_FIELD | INTERRUPT_FLAG), 0);
    assert_ne!(flags & NESTED_TASK_FLAG, 0);
    assert_eq!(flags & 0x00FF, 0x00C3);
}

#[test]
fn clear_interrupts_above_iopl_raises_general_protection() {
    for opcode in [0xFA, 0xFB] {
        let mut machine = Machine::ring3(&[opcode, HALT]);
        machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
        let flags = machine.run_to_fault(GENERAL_PROTECTION, Some(0)).flags;
        assert_ne!(flags & INTERRUPT_FLAG, 0, "opcode {opcode:02X}");
        assert!(!machine.trace.contains(&HALT_ENTRY));
    }
}

#[test]
fn clear_interrupts_at_iopl_runs() {
    let mut machine = Machine::ring3(&[0xFA, HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | IOPL_FIELD;
    let flags = machine.run_to_ring3_halt().flags;
    assert_eq!(flags & INTERRUPT_FLAG, 0);
}

/// IN, OUT, INS, OUTS, REP OUTS, CLI, STI and two instructions with the LOCK prefix: the
/// instructions that need CPL at most IOPL, [HAR] p.29 Table 16 and [PRM] p.8-68.
const IO_PRIVILEGE_INSTRUCTIONS: [&[u8]; 17] = [
    &[0xE4, 0x40],
    &[0xE5, 0x40],
    &[0xEC],
    &[0xED],
    &[0xE6, 0x40],
    &[0xE7, 0x40],
    &[0xEE],
    &[0xEF],
    &[0x6C],
    &[0x6D],
    &[0x6E],
    &[0x6F],
    &[0xF3, 0x6F],
    &[0xFA],
    &[0xFB],
    &[0xF0, 0x90],
    &[0xF0, 0xA4],
];

/// Returns a machine at CPL 0 or 3 with the IOPL `iopl` that runs `code` and then HLT. SI,
/// DI, CX and DX hold string and port operands.
fn io_machine(ring3: bool, iopl: u16, code: &[u8]) -> Machine {
    let bytes = program(&[code, &[HALT]]);
    let mut machine = if ring3 {
        Machine::ring3(&bytes)
    } else {
        Machine::protected(&bytes)
    };
    let state = &mut machine.state;
    state.flags = INITIAL_FLAGS | (iopl << 12);
    state.si = 0x0300;
    state.di = 0x0400;
    state.cx = 0x0002;
    state.dx = 0x0090;
    machine
}

#[test]
fn io_privilege_instructions_run_at_level_0_with_iopl_0() {
    for code in IO_PRIVILEGE_INSTRUCTIONS {
        let mut machine = io_machine(false, 0, code);
        machine.run();
        assert_eq!(machine.cpu.stop_reason(), None, "{code:02X?}");
        assert!(machine.bus.halted, "{code:02X?}, trace {}", machine.tail());
    }
}

#[test]
fn io_privilege_instructions_run_at_level_3_with_iopl_3() {
    for code in IO_PRIVILEGE_INSTRUCTIONS {
        let mut machine = io_machine(true, 3, code);
        machine.run_to_ring3_halt();
    }
}

#[test]
fn io_privilege_instructions_fault_at_level_3_with_iopl_0_before_any_effect() {
    for code in IO_PRIVILEGE_INSTRUCTIONS {
        let mut machine = io_machine(true, 0, code);
        machine.state.flags |= INTERRUPT_FLAG;
        let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
        let state = fault.state;
        assert!(
            machine.io_writes_before_delivery().is_empty(),
            "{code:02X?}"
        );
        assert!(
            machine.memory_writes_before_delivery().is_empty(),
            "{code:02X?}"
        );
        assert!(!machine.trace.contains(&HALT_ENTRY), "{code:02X?}");
        assert_eq!(
            (state.si, state.di, state.cx),
            (0x0300, 0x0400, 0x0002),
            "{code:02X?}"
        );
        assert_eq!(fault.flags, INITIAL_FLAGS | INTERRUPT_FLAG, "{code:02X?}");
    }
}

#[test]
fn repeated_input_string_with_a_zero_count_faults_at_level_3_with_iopl_0() {
    let mut machine = io_machine(true, 0, &[0xF3, 0x6C]);
    machine.state.cx = 0;
    machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert!(!machine.trace.contains(&HALT_ENTRY));
}

#[test]
fn escape_instructions_run_at_level_3_with_iopl_0() {
    for code in [[0xD9, 0xC0], [0xDB, 0xE3]] {
        let mut machine = io_machine(true, 0, &code);
        machine.run_to_ring3_halt();
        assert!(
            !machine.io_writes_before_delivery().is_empty(),
            "{code:02X?}"
        );
    }
}

/// Access rights of a present read only data segment of DPL 0.
const READ_ONLY_DATA_RIGHTS: u8 = 0x91;
/// Offset of the memory operand of the ESC tests.
const ESCAPE_OPERAND_OFFSET: u16 = 0x2000;

/// Returns an ESC instruction with a direct memory operand and a HLT behind it.
fn escape_memory_program(opcode: u8, extension: u8) -> [u8; 5] {
    let [low, high] = ESCAPE_OPERAND_OFFSET.to_le_bytes();
    [opcode, 0x06 | (extension << 3), low, high, HALT]
}

#[test]
fn escape_memory_forms_complete_without_an_extension() {
    for protected in [false, true] {
        for opcode in 0xD8..=0xDF {
            for extension in 0..8 {
                let code = escape_memory_program(opcode, extension);
                let mut machine = if protected {
                    Machine::protected(&code)
                } else {
                    Machine::real(&code)
                };
                machine.run();
                assert_eq!(machine.cpu.stop_reason(), None, "{code:02X?}");
                assert!(machine.bus.halted, "{code:02X?}, trace {}", machine.tail());
                let writes = machine.bus.io_writes();
                assert_eq!(writes[0].address, 0x00F8, "{code:02X?}");
                assert_eq!(writes[0].value, u16::from_le_bytes([code[0], code[1]]));
            }
        }
    }
}

/// FLD m32 reads its operand and FSTP m32 writes it.
#[test]
fn escape_memory_forms_check_the_first_word_of_the_operand() {
    const LOAD: u8 = 0;
    const STORE: u8 = 3;
    let last = ESCAPE_OPERAND_OFFSET + 1;
    for (extension, rights, limit, faults) in [
        (LOAD, DATA_RIGHTS, last, false),
        (LOAD, DATA_RIGHTS, last - 1, true),
        (LOAD, READ_ONLY_DATA_RIGHTS, last, false),
        (
            LOAD,
            EXPAND_DOWN_DATA_RIGHTS,
            ESCAPE_OPERAND_OFFSET - 1,
            false,
        ),
        (LOAD, EXPAND_DOWN_DATA_RIGHTS, ESCAPE_OPERAND_OFFSET, true),
        (STORE, DATA_RIGHTS, last, false),
        (STORE, DATA_RIGHTS, last - 1, true),
        (STORE, READ_ONLY_DATA_RIGHTS, last, true),
        (
            STORE,
            EXPAND_DOWN_DATA_RIGHTS,
            ESCAPE_OPERAND_OFFSET - 1,
            false,
        ),
        (STORE, EXPAND_DOWN_DATA_RIGHTS, ESCAPE_OPERAND_OFFSET, true),
    ] {
        let case = format!("/{extension}, rights {rights:02X}, limit {limit:04X}");
        let mut machine = Machine::protected(&escape_memory_program(0xD9, extension));
        machine.state.caches[ES_CACHE] = cache(DATA_BASE, 0xFFFF, DATA_RIGHTS);
        machine.state.caches[DS_CACHE] = cache(DATA_BASE, limit, rights);
        if faults {
            let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
            assert_eq!(fault.ip, PROGRAM_OFFSET, "{case}");
            assert!(machine.io_writes_before_delivery().is_empty(), "{case}");
        } else {
            machine.run();
            assert_eq!(machine.cpu.stop_reason(), None, "{case}");
            assert!(machine.bus.halted, "{case}, trace {}", machine.tail());
        }
    }
}

#[test]
fn output_at_iopl_runs() {
    let mut machine = Machine::ring3(&[0xE6, 0x40, HALT]);
    machine.state.flags = INITIAL_FLAGS | IOPL_FIELD;
    machine.state.ax = 0x0055;
    machine.run_to_ring3_halt();
    assert_eq!(machine.io_writes_before_delivery().len(), 1);
}

/// A save at every clock of LLDT with TI set, whose fault enters while a redirect of the
/// protection test waits, restores into a fresh core that runs on like the core without the
/// restore.
#[test]
fn fault_with_a_waiting_redirect_restores_at_every_clock() {
    let build = || Machine::protected(&program(&[&move_ax(0x0004), &LOAD_LOCAL_TABLE_AX, &[HALT]]));
    let clocks = clocks_to_end(build, &DELIVERY_END_WORDS, 4);
    assert_restore_at_every_clock(build, clocks);
}

/// REP prefix.
const REPEAT: u8 = 0xF3;
/// SS segment override prefix.
const STACK_SEGMENT_OVERRIDE: u8 = 0x36;
/// MOVSB.
const MOVE_STRING_BYTE: u8 = 0xA4;
/// STOSB.
const STORE_STRING_BYTE: u8 = 0xAA;
/// STOSW.
const STORE_STRING_WORD: u8 = 0xAB;
/// MOV ES, BX.
const MOVE_ES_BX: [u8; 2] = [0x8E, 0xC3];
/// MOV SS, BX.
const MOVE_SS_BX: [u8; 2] = [0x8E, 0xD3];
/// MOV DS, BX.
const MOVE_DS_BX: [u8; 2] = [0x8E, 0xDB];
/// ADD SP, 2 and IRET: drops the error code and returns to the faulting instruction.
const DROP_ERROR_CODE_AND_RETURN: [u8; 4] = [0x83, 0xC4, 0x02, 0xCF];
/// Direction flag.
const DIRECTION_FLAG: u16 = 1 << 10;
/// Expand down data segment: present, DPL 0, writable and accessed.
const EXPAND_DOWN_DATA_RIGHTS: u8 = 0x97;

/// Segment of a repeated string limit fault.
struct LimitFault {
    /// Cache index of the segment register.
    cache_index: usize,
    /// Base of the segment.
    base: u32,
    /// Limit of TEST_SELECTOR, which faults.
    limit: u16,
    /// Limit of SECOND_TEST_SELECTOR, which holds the whole string.
    raised_limit: u16,
    /// Access rights of both descriptors.
    rights: u8,
    /// Handler code that loads the segment register from BX.
    segment_load: [u8; 2],
    /// Exception vector of the fault.
    vector: u16,
}

/// Returns a machine that runs a repeated string and HLT with the segment of `fault` loaded
/// from TEST_SELECTOR. BX holds SECOND_TEST_SELECTOR, and the handler of the fault vector loads
/// it into the segment register and returns to the string.
fn limit_fault_machine(code: &[u8], fault: &LimitFault) -> Machine {
    let mut machine = Machine::protected(&program(&[code, &[HALT]]));
    machine
        .bus
        .descriptor(TEST_SELECTOR, fault.base, fault.limit, fault.rights);
    machine.bus.descriptor(
        SECOND_TEST_SELECTOR,
        fault.base,
        fault.raised_limit,
        fault.rights,
    );
    let handler = HANDLER_BASE + u32::from(handler_offset(fault.vector));
    machine.bus.place(
        handler,
        &program(&[&fault.segment_load, &DROP_ERROR_CODE_AND_RETURN]),
    );
    match fault.cache_index {
        ES_CACHE => machine.state.es = TEST_SELECTOR,
        DS_CACHE => machine.state.ds = TEST_SELECTOR,
        SS_CACHE => machine.state.ss = TEST_SELECTOR,
        index => panic!("no segment register for the cache {index}"),
    }
    machine.state.caches[fault.cache_index] = cache(fault.base, fault.limit, fault.rights);
    machine.state.bx = SECOND_TEST_SELECTOR;
    machine
}

/// Index registers of a repeated string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StringRegisters {
    /// Count.
    cx: u16,
    /// Source index.
    si: u16,
    /// Destination index.
    di: u16,
}

/// Returns the string registers of a state.
fn string_registers(state: &CpuState) -> StringRegisters {
    StringRegisters {
        cx: state.cx,
        si: state.si,
        di: state.di,
    }
}

/// Asserts that a repeated string whose segment limit faults delivers the fault with the IP of
/// its first prefix and the registers `at_fault`. CX holds the count of the fault dispatch: a
/// store fault counts two elements beyond the elements done and a source fault one, as the
/// real mode string faults of the suite (A5, AB) do. The index of the faulting access points
/// past the faulting element. A handler that raises the limit and returns resumes the string
/// with these registers and ends with `at_end`.
fn assert_repeated_string_fault(
    build: impl Fn() -> Machine,
    vector: u16,
    at_fault: StringRegisters,
    at_end: StringRegisters,
) {
    let mut machine = build();
    let fault = machine.run_to_fault(vector, Some(0));
    assert_eq!(fault.ip, PROGRAM_OFFSET, "trace {}", machine.tail());
    assert_eq!(string_registers(&fault.state), at_fault);
    let mut machine = build();
    let state = machine.run_to_halt();
    assert_eq!(string_registers(&state), at_end);
}

/// Segment fault of ES with the limit 000F and the raised limit FFFF.
const DESTINATION_FAULT: LimitFault = LimitFault {
    cache_index: ES_CACHE,
    base: DATA_BASE,
    limit: 0x000F,
    raised_limit: 0xFFFF,
    rights: DATA_RIGHTS,
    segment_load: MOVE_ES_BX,
    vector: GENERAL_PROTECTION,
};

#[test]
fn repeated_byte_store_fault_restores_the_count() {
    let build = || {
        let mut machine = limit_fault_machine(&[REPEAT, STORE_STRING_BYTE], &DESTINATION_FAULT);
        machine.state.ax = 0x005A;
        machine.state.di = 0x0008;
        machine.state.cx = 0x0010;
        machine
    };
    let at_fault = StringRegisters {
        cx: 0x0006,
        si: 0x0000,
        di: 0x0011,
    };
    let at_end = StringRegisters {
        cx: 0x0000,
        si: 0x0000,
        di: 0x0017,
    };
    assert_repeated_string_fault(build, GENERAL_PROTECTION, at_fault, at_end);
}

#[test]
fn repeated_word_store_fault_on_a_word_across_the_limit_restores_the_count() {
    let build = || {
        let mut machine = limit_fault_machine(&[REPEAT, STORE_STRING_WORD], &DESTINATION_FAULT);
        machine.state.ax = 0x1234;
        machine.state.di = 0x0009;
        machine.state.cx = 0x0008;
        machine
    };
    let at_fault = StringRegisters {
        cx: 0x0003,
        si: 0x0000,
        di: 0x0011,
    };
    let at_end = StringRegisters {
        cx: 0x0000,
        si: 0x0000,
        di: 0x0017,
    };
    assert_repeated_string_fault(build, GENERAL_PROTECTION, at_fault, at_end);
}

#[test]
fn repeated_byte_move_fault_on_the_source_restores_the_count() {
    let fault = LimitFault {
        cache_index: DS_CACHE,
        limit: 0x003F,
        segment_load: MOVE_DS_BX,
        ..DESTINATION_FAULT
    };
    let build = || {
        let mut machine = limit_fault_machine(&[REPEAT, MOVE_STRING_BYTE], &fault);
        machine.state.si = 0x0038;
        machine.state.di = 0x0100;
        machine.state.cx = 0x0010;
        machine
    };
    let at_fault = StringRegisters {
        cx: 0x0007,
        si: 0x0041,
        di: 0x0108,
    };
    let at_end = StringRegisters {
        cx: 0x0000,
        si: 0x0048,
        di: 0x010F,
    };
    assert_repeated_string_fault(build, GENERAL_PROTECTION, at_fault, at_end);
}

#[test]
fn repeated_byte_move_from_an_expand_down_stack_restores_the_count() {
    let fault = LimitFault {
        cache_index: SS_CACHE,
        base: STACK_BASE,
        limit: 0x00FF,
        raised_limit: 0x0000,
        rights: EXPAND_DOWN_DATA_RIGHTS,
        segment_load: MOVE_SS_BX,
        vector: STACK_FAULT,
    };
    let build = || {
        let mut machine =
            limit_fault_machine(&[REPEAT, STACK_SEGMENT_OVERRIDE, MOVE_STRING_BYTE], &fault);
        machine.state.si = 0x0103;
        machine.state.di = 0x0200;
        machine.state.cx = 0x0008;
        machine.state.flags = INITIAL_FLAGS | DIRECTION_FLAG;
        machine
    };
    let at_fault = StringRegisters {
        cx: 0x0003,
        si: 0x00FE,
        di: 0x01FC,
    };
    let at_end = StringRegisters {
        cx: 0x0000,
        si: 0x00FB,
        di: 0x01F9,
    };
    assert_repeated_string_fault(build, STACK_FAULT, at_fault, at_end);
}
