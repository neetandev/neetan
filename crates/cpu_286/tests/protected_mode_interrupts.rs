//! Protected mode interrupt and exception delivery through interrupt and trap gates at the same
//! privilege level, the faults of the delivery with the EXT bit of INTR and NMI, the double
//! fault, the shutdown and RESET.
//!
//! The expected results come from [PRM] INT, IRET and chapter 9. The tests check results only,
//! and the protected mode timing of the core is assumed.

#[path = "common/protected_mode_machine.rs"]
mod machine;

use cpu_286::{CS_CACHE, IDTR_CACHE, SS_CACHE};
use machine::*;

/// INT imm8.
const INT: u8 = 0xCD;
/// INT 3.
const INT3: u8 = 0xCC;
/// INTO.
const INTO: u8 = 0xCE;
/// IRET.
const IRET: u8 = 0xCF;
/// Vector of the hardware interrupt beyond the shortened IDT.
const HARDWARE_VECTOR: u16 = 14;
/// NOP.
const NOP: u8 = 0x90;
/// Vector of the software interrupts of the tests.
const SOFTWARE_VECTOR: u8 = 0x40;
/// Offset of the software interrupt handler in its code segment.
const SOFTWARE_HANDLER_OFFSET: u16 = 0x3000;
/// Length of INT imm8.
const INT_LENGTH: u16 = 2;
/// Overflow flag.
const OVERFLOW_FLAG: u16 = 1 << 11;
/// EM bit of the machine status word.
const EMULATE_EXTENSION: u16 = 1 << 2;
/// Address of the first code fetch after RESET, [HRM87] p.3-65.
const RESET_FETCH_ADDRESS: u32 = 0xFF_FFF0;
/// Address of a shutdown halt cycle: A1 low, [PRM] p.11-7.
const SHUTDOWN_ADDRESS: u32 = 0;

/// Returns a CPL 0 machine that runs INT 40 through a gate of a type and a DPL to the handler
/// offset in a code selector.
fn software_interrupt(gate_type: u8, privilege: u8, selector: u16) -> Machine {
    let mut machine = Machine::protected(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        gate_type,
        privilege,
        selector,
        SOFTWARE_HANDLER_OFFSET,
    );
    machine
}

/// Returns the error code of the software interrupt vector in the IDT.
fn software_vector_error_code() -> u16 {
    interrupt_table_error_code(u16::from(SOFTWARE_VECTOR))
}

/// Runs the machine and asserts a shutdown halt cycle without a stop.
fn assert_shutdown(machine: &mut Machine) {
    machine.run();
    assert_eq!(machine.cpu.stop_reason(), None, "trace {}", machine.tail());
    assert_eq!(
        machine.bus.halt_cycles,
        [SHUTDOWN_ADDRESS],
        "trace {}",
        machine.tail()
    );
}

/// Returns true when the run read the AR word of the IDT entry of a vector.
fn read_gate(machine: &Machine, vector: u16) -> bool {
    machine
        .bus
        .memory_reads
        .contains(&(IDT_BASE + u32::from(vector) * 8 + 4))
}

#[test]
fn interrupt_gate_clears_if_and_nt_and_pushes_flags_cs_and_the_next_ip() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, CODE_SELECTOR);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG;
    let fault = machine.run_to_delivery(CODE_SELECTOR, SOFTWARE_HANDLER_OFFSET, None);
    let state = fault.state;
    assert_eq!(fault.ip, PROGRAM_OFFSET + INT_LENGTH);
    assert_eq!(fault.cs, CODE_SELECTOR);
    assert_eq!(
        fault.flags,
        INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG
    );
    assert_eq!(state.flags, INITIAL_FLAGS);
    assert_eq!(state.sp, STACK_POINTER - 6);
    assert_eq!(state.cpl, 0);
    assert_eq!(
        state.caches[CS_CACHE],
        cache(CODE_BASE, 0xFFFF, CODE_RIGHTS)
    );
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn trap_gate_keeps_if_and_clears_nt() {
    let mut machine = software_interrupt(TRAP_GATE, 3, CODE_SELECTOR);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG;
    let fault = machine.run_to_delivery(CODE_SELECTOR, SOFTWARE_HANDLER_OFFSET, None);
    assert_eq!(fault.state.flags, INITIAL_FLAGS | INTERRUPT_FLAG);
    assert_eq!(
        fault.flags,
        INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG
    );
}

#[test]
fn interrupt_sets_the_rpl_of_cs_to_cpl() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, CODE_SELECTOR | 3);
    let fault = machine.run_to_delivery(CODE_SELECTOR, SOFTWARE_HANDLER_OFFSET, None);
    assert_eq!(fault.state.cs, CODE_SELECTOR);
}

#[test]
fn interrupt_at_level_3_to_conforming_code_keeps_cpl_3() {
    let mut machine = Machine::ring3(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        INTERRUPT_GATE,
        3,
        HANDLER_SELECTOR,
        SOFTWARE_HANDLER_OFFSET,
    );
    let fault = machine.run_to_delivery(HANDLER_SELECTOR, SOFTWARE_HANDLER_OFFSET, None);
    let state = fault.state;
    assert_eq!(state.cs, HANDLER_SELECTOR | 3);
    assert_eq!(state.cpl, 3);
    assert_eq!(
        (fault.cs, fault.ip),
        (RING3_CODE_SELECTOR, PROGRAM_OFFSET + 2)
    );
    assert_eq!(state.sp, STACK_POINTER - 6);
    machine.assert_segment_kept(&state, SS_CACHE);
}

#[test]
fn software_interrupt_through_a_gate_below_cpl_raises_general_protection() {
    let mut machine = Machine::ring3(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        INTERRUPT_GATE,
        0,
        HANDLER_SELECTOR,
        SOFTWARE_HANDLER_OFFSET,
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(software_vector_error_code()));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
    assert_eq!(fault.stack_pointer, STACK_POINTER);
}

#[test]
fn exception_through_a_gate_below_cpl_is_delivered() {
    let mut machine = Machine::ring3(&[HALT]);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
    assert_eq!((fault.cs, fault.ip), (RING3_CODE_SELECTOR, PROGRAM_OFFSET));
    assert_eq!(fault.state.cpl, 3);
}

#[test]
fn gate_of_another_descriptor_type_raises_general_protection() {
    for rights in [0xE4, 0xE1, 0xE3, 0xF3, 0xFB, 0x60] {
        let mut machine = Machine::protected(&[INT, SOFTWARE_VECTOR, HALT]);
        machine.bus.gate_rights(
            u16::from(SOFTWARE_VECTOR),
            rights,
            CODE_SELECTOR,
            SOFTWARE_HANDLER_OFFSET,
        );
        let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(software_vector_error_code()));
        assert_eq!(fault.ip, PROGRAM_OFFSET, "rights {rights:02X}");
    }
}

#[test]
fn software_interrupt_through_a_gate_that_is_not_present_raises_not_present() {
    let mut machine = Machine::protected(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate_rights(
        u16::from(SOFTWARE_VECTOR),
        0x60 | INTERRUPT_GATE,
        CODE_SELECTOR,
        SOFTWARE_HANDLER_OFFSET,
    );
    let fault = machine.run_to_fault(NOT_PRESENT, Some(software_vector_error_code()));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

#[test]
fn extension_not_available_through_a_gate_that_is_not_present_sets_ext() {
    let mut machine = Machine::protected(&[0xD9, 0xC0, HALT]);
    machine.state.msw = PROTECTED_MACHINE_STATUS | EMULATE_EXTENSION;
    machine.bus.gate_rights(
        EXTENSION_NOT_AVAILABLE,
        INTERRUPT_GATE,
        HANDLER_SELECTOR,
        handler_offset(EXTENSION_NOT_AVAILABLE),
    );
    machine.run_to_fault(
        NOT_PRESENT,
        Some(interrupt_table_error_code(EXTENSION_NOT_AVAILABLE) | ERROR_CODE_EXT),
    );
}

#[test]
fn handler_segment_that_is_not_present_raises_not_present_with_its_selector() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, TEST_SELECTOR);
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0xFFFF, CODE_RIGHTS & 0x7F);
    let fault = machine.run_to_fault(NOT_PRESENT, Some(TEST_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

#[test]
fn handler_selector_of_a_data_segment_raises_general_protection_with_its_selector() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, DATA_SELECTOR);
    machine.run_to_fault(GENERAL_PROTECTION, Some(DATA_SELECTOR));
}

#[test]
fn software_interrupt_beyond_the_table_limit_raises_general_protection_without_ext() {
    let mut machine = Machine::protected(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.state.caches[IDTR_CACHE].limit = u16::from(SOFTWARE_VECTOR) * 8 - 1;
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(software_vector_error_code()));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

#[test]
fn breakpoint_and_overflow_push_the_ip_of_the_next_instruction() {
    let mut machine = Machine::protected(&[INT3, HALT]);
    let fault = machine.run_to_fault(BREAKPOINT, None);
    assert_eq!(fault.ip, PROGRAM_OFFSET + 1);

    let mut machine = Machine::protected(&[INTO, HALT]);
    machine.state.flags = INITIAL_FLAGS | OVERFLOW_FLAG;
    let fault = machine.run_to_fault(OVERFLOW, None);
    assert_eq!(fault.ip, PROGRAM_OFFSET + 1);
}

#[test]
fn general_protection_fault_pushes_the_ip_of_the_faulting_instruction() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!((fault.cs, fault.ip), (CODE_SELECTOR, PROGRAM_OFFSET + 3));
    assert_eq!(fault.flags, INITIAL_FLAGS);
}

#[test]
fn pop_beyond_the_stack_limit_raises_a_stack_fault() {
    let mut machine = Machine::protected(&[0x58, HALT]);
    machine.state.caches[SS_CACHE].limit = 0x7FFF;
    machine.state.sp = 0x8000;
    let fault = machine.run_to_fault(STACK_FAULT, Some(0));
    assert_eq!(fault.stack_pointer, 0x8000);
}

#[test]
fn gate_offset_beyond_the_code_limit_raises_general_protection_with_error_code_0() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, TEST_SELECTOR);
    machine
        .bus
        .place_word(IDT_BASE + u32::from(SOFTWARE_VECTOR) * 8, 0x0100);
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0x0010, CODE_RIGHTS);
    machine.bus.place(
        HANDLER_BASE + u32::from(handler_offset(GENERAL_PROTECTION)),
        &[HALT],
    );
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs & !3, state.ip),
        (HANDLER_SELECTOR, handler_offset(GENERAL_PROTECTION) + 1)
    );
    let top = state.caches[SS_CACHE].base + u32::from(state.sp);
    assert_eq!(machine.bus.word(top), 0);
}

#[test]
fn fault_in_the_general_protection_delivery_raises_the_double_fault() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine
        .bus
        .gate(GENERAL_PROTECTION, INTERRUPT_GATE, 0, OUTSIDE_SELECTOR, 0);
    machine.run_to_fault(DOUBLE_FAULT, Some(0));
    assert!(read_gate(&machine, GENERAL_PROTECTION));
}

#[test]
fn not_present_after_invalid_opcode_is_delivered_without_double_fault() {
    let mut machine = Machine::protected(&[0x0F, 0xFF, HALT]);
    machine
        .bus
        .gate(INVALID_OPCODE, INTERRUPT_GATE, 0, TEST_SELECTOR, 0);
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0xFFFF, CODE_RIGHTS & 0x7F);
    let fault = machine.run_to_delivery(HANDLER_SELECTOR, handler_offset(NOT_PRESENT), None);
    let error_code = machine
        .bus
        .word(fault.state.caches[SS_CACHE].base + u32::from(fault.state.sp));
    assert_eq!(error_code & !ERROR_CODE_EXT, TEST_SELECTOR);
    assert!(!read_gate(&machine, DOUBLE_FAULT));
}

#[test]
fn fault_in_the_double_fault_delivery_shuts_down() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine
        .bus
        .gate(GENERAL_PROTECTION, INTERRUPT_GATE, 0, OUTSIDE_SELECTOR, 0);
    machine
        .bus
        .gate(DOUBLE_FAULT, INTERRUPT_GATE, 0, OUTSIDE_SELECTOR, 0);
    assert_shutdown(&mut machine);
    assert!(read_gate(&machine, DOUBLE_FAULT));
}

#[test]
fn delivery_without_room_on_the_stack_shuts_down_after_the_double_fault() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, CODE_SELECTOR);
    machine.state.caches[SS_CACHE].limit = 0x7FFF;
    machine.state.sp = 0x8002;
    assert_shutdown(&mut machine);
    assert!(read_gate(&machine, STACK_FAULT));
    assert!(read_gate(&machine, DOUBLE_FAULT));
    assert!(
        machine
            .bus
            .memory_writes()
            .iter()
            .all(|write| write.address < STACK_BASE || write.address > STACK_BASE + 0xFFFF)
    );
}

#[test]
fn reset_after_a_shutdown_keeps_the_general_registers_and_fetches_at_ffff0() {
    let mut machine = Machine::protected(&[0x0F, 0xFF]);
    for vector in [INVALID_OPCODE, GENERAL_PROTECTION, DOUBLE_FAULT] {
        machine
            .bus
            .gate(vector, INTERRUPT_GATE, 0, OUTSIDE_SELECTOR, 0);
    }
    machine.state.ax = 0x1234;
    machine.state.bx = 0x5678;
    machine.state.cx = 0x9ABC;
    machine.state.dx = 0xDEF0;
    machine.state.bp = 0x2000;
    machine.state.si = 0x3000;
    machine.state.di = 0x4000;
    assert_shutdown(&mut machine);
    let stack_pointer = machine.cpu.state().sp;
    machine.bus.place(RESET_FETCH_ADDRESS, &[HALT]);
    machine.bus.halted = false;
    let clock = machine.bus.clock;
    machine
        .bus
        .pins
        .reset
        .push(clock..clock + RESET_PULSE_CLOCKS);
    for _ in 0..CLOCK_BUDGET {
        machine.cpu.clock(&mut machine.bus);
        if machine.bus.halted || machine.cpu.stop_reason().is_some() {
            break;
        }
    }
    let state = machine.cpu.state();
    assert_eq!(machine.cpu.stop_reason(), None);
    assert_eq!(machine.bus.halt_cycles, [SHUTDOWN_ADDRESS, HALT_ADDRESS_A1]);
    assert_eq!(
        (state.ax, state.bx, state.cx, state.dx),
        (0x1234, 0x5678, 0x9ABC, 0xDEF0)
    );
    assert_eq!((state.bp, state.si, state.di), (0x2000, 0x3000, 0x4000));
    assert_eq!(state.sp, stack_pointer);
    assert_eq!(state.msw, REAL_MACHINE_STATUS);
    assert_eq!(state.flags, INITIAL_FLAGS);
    assert_eq!((state.cs, state.ip), (0xF000, 0xFFF1));
}

#[test]
fn interrupt_return_at_the_same_level_restores_the_flags_and_the_stack() {
    let mut machine = software_interrupt(INTERRUPT_GATE, 3, CODE_SELECTOR);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG;
    machine
        .bus
        .place(CODE_BASE + u32::from(SOFTWARE_HANDLER_OFFSET), &[IRET]);
    let state = machine.run_to_halt();
    assert_eq!(
        (state.cs, state.ip),
        (CODE_SELECTOR, PROGRAM_OFFSET + INT_LENGTH + 1)
    );
    assert_eq!(
        state.flags,
        INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG
    );
    assert_eq!(state.sp, STACK_POINTER);
}

/// Returns a CPL 0 machine with IF set that runs IRET to a frame with a CS beyond the
/// GDT limit, with a gate of a type for the general protection exception.
fn interrupt_return_to_an_outside_selector(gate_type: u8) -> Machine {
    let mut machine = Machine::protected(&[IRET]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    let top = STACK_BASE + u32::from(STACK_POINTER);
    machine.bus.place_word(top, 0x0200);
    machine.bus.place_word(top + 2, OUTSIDE_SELECTOR);
    machine.bus.place_word(top + 4, INITIAL_FLAGS);
    machine.bus.gate(
        GENERAL_PROTECTION,
        gate_type,
        0,
        HANDLER_SELECTOR,
        handler_offset(GENERAL_PROTECTION),
    );
    machine
}

#[test]
fn interrupt_gate_clears_if_after_a_fault_of_iret() {
    let mut machine = interrupt_return_to_an_outside_selector(INTERRUPT_GATE);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!(fault.flags, INITIAL_FLAGS | INTERRUPT_FLAG);
    assert_eq!(fault.state.flags, INITIAL_FLAGS);
}

#[test]
fn trap_gate_keeps_if_after_a_fault_of_iret() {
    let mut machine = interrupt_return_to_an_outside_selector(TRAP_GATE);
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!(fault.state.flags, INITIAL_FLAGS | INTERRUPT_FLAG);
}

#[test]
fn interrupt_gate_clears_if_after_a_fault_inside_a_delivery() {
    let mut machine = Machine::protected(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.gate_rights(
        u16::from(SOFTWARE_VECTOR),
        DATA_RIGHTS,
        CODE_SELECTOR,
        SOFTWARE_HANDLER_OFFSET,
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(software_vector_error_code()));
    assert_eq!(fault.state.flags, INITIAL_FLAGS);

    let mut machine = Machine::ring3(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        INTERRUPT_GATE,
        0,
        HANDLER_SELECTOR,
        SOFTWARE_HANDLER_OFFSET,
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(software_vector_error_code()));
    assert_eq!(fault.state.flags, INITIAL_FLAGS);
}

#[test]
fn exception_entry_clears_if_and_nt() {
    let mut machine = Machine::protected(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG;
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(OUTSIDE_SELECTOR));
    assert_eq!(
        fault.flags,
        INITIAL_FLAGS | INTERRUPT_FLAG | NESTED_TASK_FLAG
    );
    assert_eq!(fault.state.flags, INITIAL_FLAGS);
}

#[test]
fn interrupt_and_trap_gates_clear_tf() {
    for gate_type in [INTERRUPT_GATE, TRAP_GATE] {
        let mut machine = software_interrupt(gate_type, 3, CODE_SELECTOR);
        machine.state.flags = INITIAL_FLAGS | TRAP_FLAG;
        let fault = machine.run_to_delivery(CODE_SELECTOR, SOFTWARE_HANDLER_OFFSET, None);
        assert_eq!(fault.flags, INITIAL_FLAGS | TRAP_FLAG, "gate {gate_type}");
        assert_eq!(fault.state.flags, INITIAL_FLAGS, "gate {gate_type}");
    }
}

#[test]
fn breakpoint_and_overflow_through_a_gate_below_cpl_raise_general_protection() {
    for (code, vector) in [(INT3, BREAKPOINT), (INTO, OVERFLOW)] {
        let mut machine = Machine::ring3(&[code, HALT]);
        machine.state.flags = INITIAL_FLAGS | OVERFLOW_FLAG;
        let fault =
            machine.run_to_fault(GENERAL_PROTECTION, Some(interrupt_table_error_code(vector)));
        assert_eq!(fault.ip, PROGRAM_OFFSET, "vector {vector}");
    }
}

/// [PRM] Table 9-1 p.9-6 and p.9-13: a vector of INTR beyond the IDT limit raises #GP with the
/// entry offset, the IDT bit and the EXT bit. The frame holds the IP of the next instruction.
#[test]
fn hardware_interrupt_beyond_the_table_limit_raises_general_protection_with_ext() {
    let mut machine = Machine::protected(&[NOP, NOP, HALT]);
    machine.state.caches[IDTR_CACHE].limit = HARDWARE_VECTOR * 8 - 1;
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.interrupt_vector = HARDWARE_VECTOR as u8;
    machine.bus.pins.interrupt_request_from = Some(0);
    let error_code = interrupt_table_error_code(HARDWARE_VECTOR) | ERROR_CODE_EXT;
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(error_code));
    assert_eq!(fault.ip, PROGRAM_OFFSET + 1);
}

/// [PRM] Table 9-1 p.9-6 and p.9-13: NMI through a gate that is not present raises #NP with the
/// entry offset, the IDT bit and the EXT bit.
#[test]
fn nmi_through_a_gate_that_is_not_present_raises_not_present_with_ext() {
    let mut machine = Machine::protected(&[NOP, NOP, HALT]);
    machine
        .bus
        .gate_rights(NMI_VECTOR, INTERRUPT_GATE, HANDLER_SELECTOR, 0);
    machine.bus.pins.nmi.push(0..4);
    let error_code = interrupt_table_error_code(NMI_VECTOR) | ERROR_CODE_EXT;
    let fault = machine.run_to_fault(NOT_PRESENT, Some(error_code));
    assert_eq!(fault.ip, PROGRAM_OFFSET + 1);
}
