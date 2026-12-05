//! Task switches through JMP, CALL, task gates and IRET with NT, and LOADALL and STOREALL.
//!
//! The expected results of the task switches come from [PRM] chapter 8 and section 9.6. The
//! tests check results only, and the protected mode timing of the core is assumed. A test that
//! fixes a result of the microcode against [PRM] says so in its doc comment. LOADALL and
//! STOREALL lie outside [PRM], and their tests fix the table at 0800 that the microcode loops
//! read and write.

#[path = "common/protected_mode_machine.rs"]
mod machine;

use cpu_286::{
    CS_CACHE, CpuState, DS_CACHE, DescriptorCache, ES_CACHE, GDTR_CACHE, IDTR_CACHE, LDTR_CACHE,
    SS_CACHE, TR_CACHE,
};
use machine::*;

/// Selector of the TSS descriptor of the current task, GDT index 10.
const CURRENT_TASK_SELECTOR: u16 = 0x0050;
/// Selector of the TSS descriptor of the second task, GDT index 11.
const NEW_TASK_SELECTOR: u16 = 0x0058;
/// Selector of a task gate in the GDT, GDT index 12.
const TASK_GATE_SELECTOR: u16 = 0x0060;
/// Selector of the LDT descriptor of the second task, GDT index 13.
const LDT_SELECTOR: u16 = 0x0068;
/// Selector of the TSS descriptor of the exception handler task, GDT index 14.
const HANDLER_TASK_SELECTOR: u16 = 0x0070;
/// Base of the TSS of the second task.
const NEW_TASK_BASE: u32 = 0x7_1000;
/// Base of the LDT of the second task.
const LDT_BASE: u32 = 0x7_2000;
/// Base of the TSS of the exception handler task.
const HANDLER_TASK_BASE: u32 = 0x7_3000;
/// Limit of the LDT of the second task: two descriptors.
const LDT_LIMIT: u16 = 0x000F;
/// Limit of a TSS: 44 bytes, [PRM] p.8-3.
const TASK_STATE_LIMIT: u16 = 0x002B;
/// Access rights of a present available TSS.
const AVAILABLE_TASK_RIGHTS: u8 = 0x81;
/// Access rights of a present busy TSS.
const BUSY_TASK_RIGHTS: u8 = 0x83;
/// Access rights of a present LDT descriptor.
const LDT_RIGHTS: u8 = 0x82;
/// Present bit of an access rights byte.
const PRESENT: u8 = 0x80;
/// DPL 3 in an access rights byte.
const PRIVILEGE_3_RIGHTS: u8 = 0x60;
/// Offset of the first instruction of the second task in the ring 0 code segment.
const NEW_TASK_OFFSET: u16 = 0x0400;
/// Offset of the first instruction of the exception handler task in the ring 0 code segment.
const HANDLER_TASK_OFFSET: u16 = 0x0500;
/// Stack pointer of the second task.
const NEW_TASK_STACK_POINTER: u16 = 0xE000;
/// Stack pointer of the exception handler task.
const HANDLER_TASK_STACK_POINTER: u16 = 0xD000;
/// Back link that the TSS of the second task holds before a switch.
const LINK_MARKER: u16 = 0x1230;
/// Table indicator bit of a selector.
const TABLE_INDICATOR: u16 = 1 << 2;

/// Offset of the back link in a TSS.
const LINK_OFFSET: u32 = 0x00;
/// Offset of IP in a TSS.
const IP_OFFSET: u32 = 0x0E;
/// Offset of FLAGS in a TSS.
const FLAGS_OFFSET: u32 = 0x10;
/// Offset of AX in a TSS. CX, DX, BX, SP, BP, SI and DI follow it.
const GENERAL_OFFSET: u32 = 0x12;
/// Offset of ES in a TSS. CS, SS and DS follow it.
const SEGMENT_OFFSET: u32 = 0x22;
/// Offset of the LDT selector in a TSS.
const LDT_OFFSET: u32 = 0x2A;

/// JMP far ptr16:16.
const JUMP_FAR: u8 = 0xEA;
/// CALL far ptr16:16.
const CALL_FAR: u8 = 0x9A;
/// INT imm8.
const INT: u8 = 0xCD;
/// IRET.
const IRET: u8 = 0xCF;
/// NOP.
const NOP: u8 = 0x90;
/// LOADALL.
const LOADALL: [u8; 2] = [0x0F, 0x05];
/// STOREALL.
const STOREALL: [u8; 2] = [0x0F, 0x04];
/// Length of JMP far and CALL far.
const FAR_TRANSFER_LENGTH: u16 = 5;
/// Length of MOV AX, imm16.
const MOVE_AX_LENGTH: u16 = 3;
/// Vector of the software interrupt of the tests.
const SOFTWARE_VECTOR: u8 = 0x40;
/// Length of INT imm8.
const INT_LENGTH: u16 = 2;
/// Task switched bit of the machine status word.
const TASK_SWITCHED: u16 = 1 << 3;
/// Carry flag.
const CARRY_FLAG: u16 = 1 << 0;

/// General registers AX, CX, DX, BX, SP, BP, SI and DI of the current task.
const CURRENT_GENERAL: [u16; 8] = [
    0x1111,
    0x2222,
    0x3333,
    0x4444,
    STACK_POINTER,
    0x6666,
    0x7777,
    0x8888,
];
/// General registers AX, CX, DX, BX, SP, BP, SI and DI in the TSS of the second task.
const NEW_GENERAL: [u16; 8] = [
    0xA1A1,
    0xB2B2,
    0xC3C3,
    0xD4D4,
    NEW_TASK_STACK_POINTER,
    0xE5E5,
    0xF6F6,
    0x0707,
];
/// Segment registers ES, CS, SS and DS of the ring 0 tasks.
const RING0_SEGMENTS: [u16; 4] = [DATA_SELECTOR, CODE_SELECTOR, STACK_SELECTOR, DATA_SELECTOR];
/// Index of SS in the segment registers of a TSS.
const STACK_SEGMENT_INDEX: usize = 2;
/// Index of DS in the segment registers of a TSS.
const DATA_SEGMENT_INDEX: usize = 3;

/// Address of the LOADALL and STOREALL table.
const TABLE_BASE: u32 = 0x0800;
/// Offset of MSW in the table.
const TABLE_MACHINE_STATUS: u32 = 0x06;
/// Offset of TR in the table. FLAGS, IP, LDTR, DS, SS, CS and ES follow it.
const TABLE_TASK_REGISTER: u32 = 0x16;
/// Offset of DI in the table. SI, BP, SP, BX, DX, CX and AX follow it.
const TABLE_DESTINATION_INDEX: u32 = 0x26;
/// Offset of the X0, X1 and X2 words in the table.
const TABLE_X0: u32 = 0x00;
/// Offset of the X3 to X9 words in the table.
const TABLE_X3: u32 = 0x08;
/// Offset of the caches in the table: ES, CS, SS, DS, GDTR, LDTR, IDTR and TR, each as LOWER
/// (base 15-0), UPPER (base 23-16 and access rights) and LIMIT.
const TABLE_CACHES: u32 = 0x36;
/// Size of a cache in the table.
const TABLE_CACHE_SIZE: u32 = 6;
/// Offset of the terminating read of STOREALL.
const TABLE_LAST_WORD: u32 = 0x64;
/// IP of the program of a real mode machine.
const REAL_PROGRAM_OFFSET: u16 = 0x0050;
/// Offset of IP in the table.
const TABLE_IP: u32 = 0x1A;
/// Offset of CS in the table.
const TABLE_CODE_SEGMENT: u32 = 0x22;
/// Offset of AX in the table.
const TABLE_ACCUMULATOR: u32 = 0x34;
/// Offset of the program in the code segment of a LOADALL table.
const LOADALL_TARGET_OFFSET: u16 = 0x0100;

/// Register image of a TSS.
#[derive(Debug, Clone, Copy)]
struct TaskImage {
    /// Back link.
    link: u16,
    /// IP.
    ip: u16,
    /// FLAGS.
    flags: u16,
    /// AX, CX, DX, BX, SP, BP, SI and DI.
    general: [u16; 8],
    /// ES, CS, SS and DS.
    segments: [u16; 4],
    /// LDT selector.
    ldt: u16,
}

/// Returns the image of the second task: ring 0 code, stack and data and the LDT.
fn new_task_image() -> TaskImage {
    TaskImage {
        link: LINK_MARKER,
        ip: NEW_TASK_OFFSET,
        flags: INITIAL_FLAGS | CARRY_FLAG,
        general: NEW_GENERAL,
        segments: RING0_SEGMENTS,
        ldt: LDT_SELECTOR,
    }
}

/// Writes a register image into the TSS at a base.
fn place_task(bus: &mut FlatBus, base: u32, image: &TaskImage) {
    bus.place_word(base + LINK_OFFSET, image.link);
    bus.place_word(base + IP_OFFSET, image.ip);
    bus.place_word(base + FLAGS_OFFSET, image.flags);
    for (index, value) in image.general.iter().enumerate() {
        bus.place_word(base + GENERAL_OFFSET + 2 * index as u32, *value);
    }
    for (index, value) in image.segments.iter().enumerate() {
        bus.place_word(base + SEGMENT_OFFSET + 2 * index as u32, *value);
    }
    bus.place_word(base + LDT_OFFSET, image.ldt);
}

/// Returns the general registers of a state in TSS order.
fn general_registers(state: &CpuState) -> [u16; 8] {
    [
        state.ax, state.cx, state.dx, state.bx, state.sp, state.bp, state.si, state.di,
    ]
}

/// Returns the segment registers of a state in TSS order.
fn segment_registers(state: &CpuState) -> [u16; 4] {
    [state.es, state.cs, state.ss, state.ds]
}

/// Returns the general registers in the TSS at a base.
fn stored_general(bus: &FlatBus, base: u32) -> [u16; 8] {
    core::array::from_fn(|index| bus.word(base + GENERAL_OFFSET + 2 * index as u32))
}

/// Returns the segment registers in the TSS at a base.
fn stored_segments(bus: &FlatBus, base: u32) -> [u16; 4] {
    core::array::from_fn(|index| bus.word(base + SEGMENT_OFFSET + 2 * index as u32))
}

/// Returns a protected mode machine whose current task has the busy TSS at TSS_BASE, with a
/// second, available task at NEW_TASK_BASE and a HLT at the first instruction of that task.
fn task_machine(program: &[u8]) -> Machine {
    let mut machine = Machine::protected(program);
    let bus = &mut machine.bus;
    bus.descriptor(
        CURRENT_TASK_SELECTOR,
        TSS_BASE,
        TASK_STATE_LIMIT,
        BUSY_TASK_RIGHTS,
    );
    bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT,
        AVAILABLE_TASK_RIGHTS,
    );
    bus.descriptor(LDT_SELECTOR, LDT_BASE, LDT_LIMIT, LDT_RIGHTS);
    place_task(bus, NEW_TASK_BASE, &new_task_image());
    bus.place(CODE_BASE + u32::from(NEW_TASK_OFFSET), &[HALT]);
    let state = &mut machine.state;
    state.tr = CURRENT_TASK_SELECTOR;
    state.caches[TR_CACHE] = cache(TSS_BASE, TASK_STATE_LIMIT, BUSY_TASK_RIGHTS);
    [
        state.ax, state.cx, state.dx, state.bx, state.sp, state.bp, state.si, state.di,
    ] = CURRENT_GENERAL;
    machine
}

/// Installs the exception handler task with a HLT at its first instruction and a task gate to
/// it for an exception vector, [PRM] section 9.6.
fn install_handler_task(machine: &mut Machine, vector: u16) {
    let bus = &mut machine.bus;
    bus.descriptor(
        HANDLER_TASK_SELECTOR,
        HANDLER_TASK_BASE,
        TASK_STATE_LIMIT,
        AVAILABLE_TASK_RIGHTS,
    );
    let mut general = [0; 8];
    general[4] = HANDLER_TASK_STACK_POINTER;
    let image = TaskImage {
        link: 0,
        ip: HANDLER_TASK_OFFSET,
        flags: INITIAL_FLAGS,
        general,
        segments: RING0_SEGMENTS,
        ldt: 0,
    };
    place_task(bus, HANDLER_TASK_BASE, &image);
    bus.place(CODE_BASE + u32::from(HANDLER_TASK_OFFSET), &[HALT]);
    bus.gate(vector, TASK_GATE, 0, HANDLER_TASK_SELECTOR, 0);
}

/// Runs to the HLT of the exception handler task and asserts the error code on its stack, the
/// only word on it. Returns the state.
fn run_to_handler_task(machine: &mut Machine, error_code: u16) -> CpuState {
    let state = machine.run_to_halt();
    assert_eq!(state.tr, HANDLER_TASK_SELECTOR, "trace {}", machine.tail());
    assert_eq!(state.sp, HANDLER_TASK_STACK_POINTER - 2);
    assert_eq!(
        machine.bus.word(STACK_BASE + u32::from(state.sp)),
        error_code
    );
    state
}

/// Returns the bytes of a far transfer to a selector with offset 0, followed by a HLT.
fn far_transfer(opcode: u8, selector: u16) -> Vec<u8> {
    program(&[&[opcode], &far_pointer(0, selector), &[HALT]])
}

/// Returns a machine whose program jumps to the second task with a changed image.
fn jump_with_image(change: impl FnOnce(&mut TaskImage)) -> Machine {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    let mut image = new_task_image();
    change(&mut image);
    place_task(&mut machine.bus, NEW_TASK_BASE, &image);
    machine
}

/// Returns a machine whose program calls the second task, whose first instruction is IRET.
fn call_and_return_machine() -> Machine {
    let mut machine = task_machine(&far_transfer(CALL_FAR, NEW_TASK_SELECTOR));
    machine
        .bus
        .place(CODE_BASE + u32::from(NEW_TASK_OFFSET), &[IRET]);
    machine
}

/// Returns a machine whose program runs INT 40 through a task gate to the second task.
fn task_gate_machine() -> Machine {
    let mut machine = task_machine(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        TASK_GATE,
        0,
        NEW_TASK_SELECTOR,
        0,
    );
    machine
}

/// [PRM] p.8-5: a task switch loads all registers of the incoming task from its TSS, and TR
/// names the new TSS.
#[test]
fn jump_to_an_available_tss_loads_the_new_task() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    let state = machine.run_to_halt();
    assert_eq!(general_registers(&state), NEW_GENERAL);
    assert_eq!(segment_registers(&state), RING0_SEGMENTS);
    assert_eq!((state.ldtr, state.tr), (LDT_SELECTOR, NEW_TASK_SELECTOR));
    assert_eq!(state.ip, NEW_TASK_OFFSET + 1);
    assert_eq!(state.flags, INITIAL_FLAGS | CARRY_FLAG);
    assert_eq!(
        state.caches[CS_CACHE],
        cache(CODE_BASE, 0xFFFF, CODE_RIGHTS)
    );
    assert_eq!(
        state.caches[SS_CACHE],
        cache(STACK_BASE, 0xFFFF, DATA_RIGHTS)
    );
    assert_eq!(
        state.caches[DS_CACHE],
        cache(DATA_BASE, 0xFFFF, DATA_RIGHTS)
    );
    assert_eq!(
        state.caches[ES_CACHE],
        cache(DATA_BASE, 0xFFFF, DATA_RIGHTS)
    );
    assert_eq!(
        state.caches[LDTR_CACHE],
        cache(LDT_BASE, LDT_LIMIT, LDT_RIGHTS)
    );
    assert_eq!(
        state.caches[TR_CACHE],
        cache(NEW_TASK_BASE, TASK_STATE_LIMIT, BUSY_TASK_RIGHTS)
    );
    assert_eq!(state.cpl, 0);
}

/// [PRM] p.8-5: the TSS of the outgoing task receives its registers, and the task resumes after
/// the instruction that caused the switch.
#[test]
fn jump_to_a_tss_stores_the_outgoing_task() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine.state.flags = INITIAL_FLAGS | ZERO_FLAG;
    machine.run_to_halt();
    let bus = &machine.bus;
    assert_eq!(stored_general(bus, TSS_BASE), CURRENT_GENERAL);
    assert_eq!(stored_segments(bus, TSS_BASE), RING0_SEGMENTS);
    assert_eq!(
        bus.word(TSS_BASE + IP_OFFSET),
        PROGRAM_OFFSET + FAR_TRANSFER_LENGTH
    );
    assert_eq!(bus.word(TSS_BASE + FLAGS_OFFSET), INITIAL_FLAGS | ZERO_FLAG);
}

/// [PRM] Table 8-2: JMP sets the busy bit of the incoming TSS, clears it in the outgoing TSS and
/// keeps the back link. [PRM] p.8-5: every task switch sets TS.
#[test]
fn jump_to_a_tss_marks_the_tasks_and_keeps_the_back_link() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    let state = machine.run_to_halt();
    assert_eq!(
        machine.bus.rights(CURRENT_TASK_SELECTOR),
        AVAILABLE_TASK_RIGHTS
    );
    assert_eq!(machine.bus.rights(NEW_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_eq!(machine.bus.word(NEW_TASK_BASE + LINK_OFFSET), LINK_MARKER);
    assert_ne!(state.msw & TASK_SWITCHED, 0);
}

/// [PRM] Table 8-2 clears NT in the flag word of the task that JMP enters, and no word of the
/// JMP path clears it: the core keeps the NT of the TSS image.
#[test]
fn jump_to_a_tss_keeps_the_nested_task_flag_of_the_new_task() {
    let mut machine = jump_with_image(|image| image.flags |= NESTED_TASK_FLAG);
    let state = machine.run_to_halt();
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
}

/// [PRM] Table 8-2: CALL sets the busy bit and NT of the incoming task, keeps the busy bit of
/// the outgoing task and links the incoming TSS to the outgoing one.
#[test]
fn call_to_an_available_tss_links_the_tasks() {
    let mut machine = task_machine(&far_transfer(CALL_FAR, NEW_TASK_SELECTOR));
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
    assert_eq!(
        machine.bus.word(NEW_TASK_BASE + LINK_OFFSET),
        CURRENT_TASK_SELECTOR
    );
    assert_eq!(machine.bus.rights(CURRENT_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_eq!(machine.bus.rights(NEW_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_ne!(state.msw & TASK_SWITCHED, 0);
}

/// [PRM] p.8-6 and Table 8-2: IRET with NT returns to the task of the back link, clears the busy
/// bit and the stored NT of the outgoing task and keeps both links.
#[test]
fn interrupt_return_with_nested_task_returns_to_the_linked_task() {
    let mut machine = call_and_return_machine();
    let state = machine.run_to_halt();
    assert_eq!(state.tr, CURRENT_TASK_SELECTOR);
    assert_eq!(state.ip, PROGRAM_OFFSET + FAR_TRANSFER_LENGTH + 1);
    assert_eq!(machine.bus.rights(CURRENT_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_eq!(machine.bus.rights(NEW_TASK_SELECTOR), AVAILABLE_TASK_RIGHTS);
    let bus = &machine.bus;
    assert_eq!(bus.word(NEW_TASK_BASE + FLAGS_OFFSET) & NESTED_TASK_FLAG, 0);
    assert_eq!(bus.word(NEW_TASK_BASE + IP_OFFSET), NEW_TASK_OFFSET + 1);
    assert_eq!(bus.word(NEW_TASK_BASE + LINK_OFFSET), CURRENT_TASK_SELECTOR);
}

/// [PRM] p.8-5: a task that resumes finds the register values of its last switch.
#[test]
fn task_switch_saves_and_restores_registers() {
    let mut machine = call_and_return_machine();
    let state = machine.run_to_halt();
    assert_eq!(general_registers(&state), CURRENT_GENERAL);
    assert_eq!(segment_registers(&state), RING0_SEGMENTS);
    assert_eq!(state.flags & NESTED_TASK_FLAG, 0);
}

/// [PRM] section 9.5 and Table 8-2: an interrupt through a task gate switches like CALL, and
/// the outgoing task resumes after INT.
#[test]
fn interrupt_through_a_task_gate_links_the_tasks() {
    let mut machine = task_gate_machine();
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_eq!(state.ip, NEW_TASK_OFFSET + 1);
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
    let bus = &machine.bus;
    assert_eq!(bus.word(NEW_TASK_BASE + LINK_OFFSET), CURRENT_TASK_SELECTOR);
    assert_eq!(bus.word(TSS_BASE + IP_OFFSET), PROGRAM_OFFSET + INT_LENGTH);
    assert_eq!(bus.rights(NEW_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_eq!(bus.rights(CURRENT_TASK_SELECTOR), BUSY_TASK_RIGHTS);
}

/// [PRM] section 9.5 and Table 8-2: INTR through a task gate switches like CALL, and the
/// outgoing task resumes at the next instruction.
#[test]
fn hardware_interrupt_through_a_task_gate_links_the_tasks() {
    let mut machine = task_machine(&[NOP, NOP, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        TASK_GATE,
        0,
        NEW_TASK_SELECTOR,
        0,
    );
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.interrupt_vector = SOFTWARE_VECTOR;
    machine.bus.pins.interrupt_request_from = Some(0);
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
    let bus = &machine.bus;
    assert_eq!(bus.word(NEW_TASK_BASE + LINK_OFFSET), CURRENT_TASK_SELECTOR);
    assert_eq!(bus.word(TSS_BASE + IP_OFFSET), PROGRAM_OFFSET + 1);
    assert_eq!(
        bus.word(TSS_BASE + FLAGS_OFFSET),
        INITIAL_FLAGS | INTERRUPT_FLAG
    );
}

/// [PRM] Table 9-5 and p.9-13: a fault in the new task of a task switch through the task gate of
/// INTR carries the EXT bit in its error code.
#[test]
fn hardware_interrupt_through_a_task_gate_with_a_bad_stack_raises_invalid_tss_with_ext() {
    let mut image = new_task_image();
    image.segments[STACK_SEGMENT_INDEX] = RING3_STACK_SELECTOR;
    let mut machine = task_machine(&[NOP, NOP, HALT]);
    place_task(&mut machine.bus, NEW_TASK_BASE, &image);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        TASK_GATE,
        0,
        NEW_TASK_SELECTOR,
        0,
    );
    install_handler_task(&mut machine, INVALID_TSS);
    machine.state.flags = INITIAL_FLAGS | INTERRUPT_FLAG;
    machine.bus.interrupt_vector = SOFTWARE_VECTOR;
    machine.bus.pins.interrupt_request_from = Some(0);
    run_to_handler_task(&mut machine, (RING3_STACK_SELECTOR & !3) | ERROR_CODE_EXT);
}

/// [PRM] p.9-4 and section 9.6.1: an exception through a task gate stores the address of the
/// faulting instruction in the old TSS and pushes its error code on the stack of the new task.
#[test]
fn exception_through_a_task_gate_stores_the_faulting_instruction_and_pushes_the_error_code() {
    let mut machine = task_machine(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine
        .bus
        .gate(GENERAL_PROTECTION, TASK_GATE, 0, NEW_TASK_SELECTOR, 0);
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
    assert_eq!(
        machine.bus.word(TSS_BASE + IP_OFFSET),
        PROGRAM_OFFSET + MOVE_AX_LENGTH
    );
    assert_eq!(state.sp, NEW_TASK_STACK_POINTER - 2);
    assert_eq!(
        machine.bus.word(STACK_BASE + u32::from(state.sp)),
        OUTSIDE_SELECTOR
    );
}

/// [PRM] section 8.5: a JMP to a task gate has the effect of a JMP to its TSS.
#[test]
fn jump_to_a_task_gate_switches_like_a_jump_to_the_tss() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, TASK_GATE_SELECTOR));
    machine.bus.call_gate_rights(
        TASK_GATE_SELECTOR,
        PRESENT | TASK_GATE,
        (NEW_TASK_SELECTOR, 0),
        0,
    );
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_eq!(
        machine.bus.rights(CURRENT_TASK_SELECTOR),
        AVAILABLE_TASK_RIGHTS
    );
    assert_eq!(state.flags & NESTED_TASK_FLAG, 0);
}

/// [PRM] Table 8-1 test 2 and p.8-7: a busy incoming TSS raises #GP with its selector, and the
/// state appears as if the instruction had not run.
#[test]
fn jump_to_a_busy_tss_raises_general_protection() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine.bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT,
        BUSY_TASK_RIGHTS,
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(NEW_TASK_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
    assert_eq!(fault.state.tr, CURRENT_TASK_SELECTOR);
    assert_eq!(general_registers(&fault.state)[..4], CURRENT_GENERAL[..4]);
}

/// [PRM] Table 8-1 test 1: an incoming TSS that is not present raises #NP with its selector.
#[test]
fn jump_to_a_tss_that_is_not_present_raises_not_present() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine.bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT,
        AVAILABLE_TASK_RIGHTS & !PRESENT,
    );
    let fault = machine.run_to_fault(NOT_PRESENT, Some(NEW_TASK_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
    assert_eq!(fault.state.tr, CURRENT_TASK_SELECTOR);
}

/// [PRM] Table 8-1 test 2 through a task gate of the IDT.
#[test]
fn task_gate_to_a_busy_tss_raises_general_protection() {
    let mut machine = task_gate_machine();
    machine.bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT,
        BUSY_TASK_RIGHTS,
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(NEW_TASK_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
    assert_eq!(fault.state.tr, CURRENT_TASK_SELECTOR);
}

/// [PRM] Table 8-1 test 3 and Table 9-5: a TSS limit below 43 raises #TS with the selector of
/// the TSS.
#[test]
fn tss_limit_below_43_raises_invalid_tss() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine.bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT - 2,
        AVAILABLE_TASK_RIGHTS,
    );
    machine.run_to_fault(INVALID_TSS, Some(NEW_TASK_SELECTOR));
}

/// [PRM] Table 8-1 test 15 and section 9.6.5: a DS of the new task that is not present raises
/// #NP in the new task, whose return pointer names its first instruction.
#[test]
fn data_segment_that_is_not_present_raises_not_present_in_the_new_task() {
    let mut machine = jump_with_image(|image| image.segments[DATA_SEGMENT_INDEX] = TEST_SELECTOR);
    machine
        .bus
        .descriptor(TEST_SELECTOR, DATA_BASE, 0xFFFF, DATA_RIGHTS & !PRESENT);
    let fault = machine.run_to_fault(NOT_PRESENT, Some(TEST_SELECTOR));
    assert_eq!(fault.state.tr, NEW_TASK_SELECTOR);
    assert_eq!((fault.cs, fault.ip), (CODE_SELECTOR, NEW_TASK_OFFSET));
    assert_eq!(fault.stack_pointer, NEW_TASK_STACK_POINTER);
}

/// [PRM] Table 9-5, p.B-13 and section 9.6.4: an SS whose RPL differs from the new CPL raises
/// #TS with the SS selector in the context of the new task, through the task gate that #TS
/// needs.
#[test]
fn stack_with_another_rpl_raises_invalid_tss_in_the_new_task() {
    let mut machine =
        jump_with_image(|image| image.segments[STACK_SEGMENT_INDEX] = RING3_STACK_SELECTOR);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, RING3_STACK_SELECTOR & !3);
    assert_eq!(
        machine.bus.word(HANDLER_TASK_BASE + LINK_OFFSET),
        NEW_TASK_SELECTOR
    );
}

/// [PRM] Table 9-5 and p.B-12: an LDT selector with the table indicator raises #TS with that
/// selector.
#[test]
fn ldt_selector_with_the_table_indicator_raises_invalid_tss() {
    let mut machine = jump_with_image(|image| image.ldt = LDT_SELECTOR | TABLE_INDICATOR);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, LDT_SELECTOR | TABLE_INDICATOR);
}

/// [PRM] Table 9-5 and p.B-12: an LDT descriptor that is not present raises #TS with the LDT
/// selector.
#[test]
fn ldt_that_is_not_present_raises_invalid_tss() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine
        .bus
        .descriptor(LDT_SELECTOR, LDT_BASE, LDT_LIMIT, LDT_RIGHTS & !PRESENT);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, LDT_SELECTOR);
}

/// [PRM] Table 9-5 and p.B-13: a CS selector that names a data segment raises #TS with the CS
/// selector.
#[test]
fn code_selector_of_a_data_segment_raises_invalid_tss() {
    let mut machine = jump_with_image(|image| image.segments[1] = DATA_SELECTOR);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, DATA_SELECTOR);
}

/// [PRM] section 7.2.3: ES and DS of the new task may hold the null selector.
#[test]
fn null_data_selectors_of_the_new_task_load_without_a_fault() {
    let mut machine = jump_with_image(|image| {
        image.segments[0] = 0;
        image.segments[DATA_SEGMENT_INDEX] = 0;
    });
    let state = machine.run_to_halt();
    assert_eq!((state.es, state.ds), (0, 0));
}

/// [PRM] section 8.3: a null LDT selector loads without a fault. A later selector with the
/// table indicator then raises #GP with that selector.
#[test]
fn null_ldt_selector_leaves_the_ldt_unusable() {
    let mut machine = jump_with_image(|image| image.ldt = 0);
    machine.bus.place(
        CODE_BASE + u32::from(NEW_TASK_OFFSET),
        &program(&[&move_ax(TABLE_INDICATOR), &MOVE_DS_AX, &[HALT]]),
    );
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(TABLE_INDICATOR));
    assert_eq!(fault.state.ldtr, 0);
    assert_eq!(fault.ip, NEW_TASK_OFFSET + MOVE_AX_LENGTH);
}

/// [PRM] p.8-5: the privilege level of the incoming task does not depend on the outgoing task,
/// and it resumes at the RPL of its CS.
#[test]
fn task_switch_loads_cpl_from_the_new_code_segment() {
    let mut machine = jump_with_image(|image| {
        image.segments = [
            RING3_DATA_SELECTOR,
            RING3_CODE_SELECTOR,
            RING3_STACK_SELECTOR,
            RING3_DATA_SELECTOR,
        ];
    });
    machine
        .bus
        .place(RING3_CODE_BASE + u32::from(NEW_TASK_OFFSET), &[HALT]);
    let fault = machine.run_to_ring3_halt();
    assert_eq!((fault.cs, fault.ip), (RING3_CODE_SELECTOR, NEW_TASK_OFFSET));
}

/// [PRM] p.B-51: an IRET to a task that is not busy raises #TS with the selector of its TSS.
/// [PRM] p.8-7 gives #GP for the same case, and the core follows p.B-51.
#[test]
fn interrupt_return_to_an_idle_task_raises_invalid_tss() {
    let mut machine = task_machine(&[IRET, HALT]);
    machine.state.flags = INITIAL_FLAGS | NESTED_TASK_FLAG;
    machine
        .bus
        .place_word(TSS_BASE + LINK_OFFSET, NEW_TASK_SELECTOR);
    let fault = machine.run_to_fault(INVALID_TSS, Some(NEW_TASK_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

/// [PRM] p.8-5 and p.B-12: a task switch loads the whole flag word of the incoming task, also
/// IOPL and IF from a task at CPL 3.
#[test]
fn task_switch_from_level_3_loads_iopl_and_if() {
    let mut machine = task_machine(&[]);
    machine.bus.place(
        RING3_CODE_BASE + u32::from(PROGRAM_OFFSET),
        &[INT, SOFTWARE_VECTOR, HALT],
    );
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        TASK_GATE,
        3,
        NEW_TASK_SELECTOR,
        0,
    );
    machine.bus.descriptor(
        NEW_TASK_SELECTOR,
        NEW_TASK_BASE,
        TASK_STATE_LIMIT,
        AVAILABLE_TASK_RIGHTS | PRIVILEGE_3_RIGHTS,
    );
    let mut image = new_task_image();
    image.flags = INITIAL_FLAGS | IOPL_FIELD | INTERRUPT_FLAG;
    place_task(&mut machine.bus, NEW_TASK_BASE, &image);
    let state = &mut machine.state;
    state.cs = RING3_CODE_SELECTOR;
    state.ss = RING3_STACK_SELECTOR;
    state.cpl = 3;
    state.caches[CS_CACHE] = cache(RING3_CODE_BASE, 0xFFFF, RING3_CODE_RIGHTS);
    state.caches[SS_CACHE] = cache(RING3_STACK_BASE, 0xFFFF, RING3_DATA_RIGHTS);
    let state = machine.run_to_halt();
    assert_eq!((state.tr, state.cpl), (NEW_TASK_SELECTOR, 0));
    assert_eq!(
        state.flags & (IOPL_FIELD | INTERRUPT_FLAG),
        IOPL_FIELD | INTERRUPT_FLAG
    );
}

/// [PRM] section 9.6.2: a fault while the task switch of an exception runs raises the double
/// fault, whose task gate handler finds the error code 0 alone on its stack.
#[test]
fn fault_in_the_task_switch_of_an_exception_raises_a_double_fault() {
    let mut machine = task_machine(&program(&[
        &move_ax(OUTSIDE_SELECTOR),
        &MOVE_DS_AX,
        &[HALT],
    ]));
    machine
        .bus
        .gate(GENERAL_PROTECTION, TASK_GATE, 0, NEW_TASK_SELECTOR, 0);
    let mut image = new_task_image();
    image.segments[STACK_SEGMENT_INDEX] = RING3_STACK_SELECTOR;
    place_task(&mut machine.bus, NEW_TASK_BASE, &image);
    install_handler_task(&mut machine, DOUBLE_FAULT);
    run_to_handler_task(&mut machine, 0);
}

/// Segment registers ES, CS, SS and DS of a ring 3 task.
const RING3_SEGMENTS: [u16; 4] = [
    RING3_DATA_SELECTOR,
    RING3_CODE_SELECTOR,
    RING3_STACK_SELECTOR,
    RING3_DATA_SELECTOR,
];
/// Access rights of a present read only data segment.
const READ_ONLY_DATA_RIGHTS: u8 = 0x91;
/// Selector of entry 0 of the LDT.
const LOCAL_GATE_SELECTOR: u16 = TABLE_INDICATOR;

/// Returns a task machine whose current task runs a program at CPL 3.
fn ring3_task_machine(program: &[u8]) -> Machine {
    let mut machine = task_machine(&[]);
    machine
        .bus
        .place(RING3_CODE_BASE + u32::from(PROGRAM_OFFSET), program);
    let state = &mut machine.state;
    state.cs = RING3_CODE_SELECTOR;
    state.ss = RING3_STACK_SELECTOR;
    state.cpl = 3;
    state.caches[CS_CACHE] = cache(RING3_CODE_BASE, 0xFFFF, RING3_CODE_RIGHTS);
    state.caches[SS_CACHE] = cache(RING3_STACK_BASE, 0xFFFF, RING3_DATA_RIGHTS);
    machine
}

/// Returns a machine whose program jumps to the second task, whose SS names TEST_SELECTOR
/// with access rights.
fn jump_with_stack_rights(rights: u8) -> Machine {
    let mut machine = jump_with_image(|image| image.segments[STACK_SEGMENT_INDEX] = TEST_SELECTOR);
    machine
        .bus
        .descriptor(TEST_SELECTOR, STACK_BASE, 0xFFFF, rights);
    machine
}

/// Returns a machine whose program runs IRET with NT and a back link.
fn task_return_machine(link: u16) -> Machine {
    let mut machine = task_machine(&[IRET, HALT]);
    machine.state.flags = INITIAL_FLAGS | NESTED_TASK_FLAG;
    machine.bus.place_word(TSS_BASE + LINK_OFFSET, link);
    machine
}

/// [PRM] p.B-13: a stack segment of the new task that is not present raises #SS with its
/// selector.
#[test]
fn stack_that_is_not_present_raises_stack_fault() {
    let mut machine = jump_with_stack_rights(DATA_RIGHTS & !PRESENT);
    install_handler_task(&mut machine, STACK_FAULT);
    run_to_handler_task(&mut machine, TEST_SELECTOR);
}

/// [PRM] p.B-13 and Table 9-5: a read only stack segment raises #TS with its selector.
#[test]
fn read_only_stack_raises_invalid_tss() {
    let mut machine = jump_with_stack_rights(READ_ONLY_DATA_RIGHTS);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, TEST_SELECTOR);
}

/// [PRM] p.B-13 and Table 8-1 test 7: a code segment that is not present raises #NP with its
/// selector.
#[test]
fn code_segment_that_is_not_present_raises_not_present() {
    let mut machine = jump_with_image(|image| image.segments[1] = TEST_SELECTOR);
    machine
        .bus
        .descriptor(TEST_SELECTOR, CODE_BASE, 0xFFFF, CODE_RIGHTS & !PRESENT);
    install_handler_task(&mut machine, NOT_PRESENT);
    run_to_handler_task(&mut machine, TEST_SELECTOR);
}

/// [PRM] p.B-13: a DS whose DPL lies below the CPL of the new task raises #TS with its
/// selector.
#[test]
fn data_segment_below_the_new_cpl_raises_invalid_tss() {
    let mut machine = jump_with_image(|image| {
        image.segments = RING3_SEGMENTS;
        image.segments[DATA_SEGMENT_INDEX] = DATA_SELECTOR;
    });
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, DATA_SELECTOR);
}

/// [PRM] p.B-12 and Table 9-5: an LDT selector that names another descriptor type raises #TS
/// with that selector.
#[test]
fn ldt_of_the_wrong_type_raises_invalid_tss() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    machine
        .bus
        .descriptor(LDT_SELECTOR, LDT_BASE, LDT_LIMIT, DATA_RIGHTS);
    install_handler_task(&mut machine, INVALID_TSS);
    run_to_handler_task(&mut machine, LDT_SELECTOR);
}

/// [PRM] p.B-51: a null back link raises #TS with the error code 0.
#[test]
fn interrupt_return_with_a_null_back_link_raises_invalid_tss() {
    let mut machine = task_return_machine(0);
    let fault = machine.run_to_fault(INVALID_TSS, Some(0));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

/// [PRM] p.B-51: a back link to a descriptor other than a TSS raises #TS with that selector.
#[test]
fn interrupt_return_to_an_ldt_descriptor_raises_invalid_tss() {
    let mut machine = task_return_machine(LDT_SELECTOR);
    let fault = machine.run_to_fault(INVALID_TSS, Some(LDT_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

/// [PRM] JMP and CALL: a TSS whose DPL lies below CPL raises #GP with its selector.
#[test]
fn jump_from_level_3_to_a_tss_of_level_0_raises_general_protection() {
    let mut machine = ring3_task_machine(&far_transfer(JUMP_FAR, NEW_TASK_SELECTOR));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(NEW_TASK_SELECTOR));
    assert_eq!((fault.cs, fault.ip), (RING3_CODE_SELECTOR, PROGRAM_OFFSET));
    assert_eq!(fault.state.tr, CURRENT_TASK_SELECTOR);
}

/// [PRM] INT: a software interrupt through a task gate whose DPL lies below CPL raises
/// #GP with the IDT entry of the vector.
#[test]
fn interrupt_from_level_3_through_a_task_gate_of_level_0_raises_general_protection() {
    let mut machine = ring3_task_machine(&[INT, SOFTWARE_VECTOR, HALT]);
    machine.bus.gate(
        u16::from(SOFTWARE_VECTOR),
        TASK_GATE,
        0,
        NEW_TASK_SELECTOR,
        0,
    );
    let error_code = interrupt_table_error_code(u16::from(SOFTWARE_VECTOR));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(error_code));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

/// [PRM] JMP: a task gate that is not present raises #NP with its selector.
#[test]
fn jump_to_a_task_gate_that_is_not_present_raises_not_present() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, TASK_GATE_SELECTOR));
    machine
        .bus
        .call_gate_rights(TASK_GATE_SELECTOR, TASK_GATE, (NEW_TASK_SELECTOR, 0), 0);
    let fault = machine.run_to_fault(NOT_PRESENT, Some(TASK_GATE_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
}

/// [PRM] Table 8-2: a JMP to the TSS of the running task finds it busy and raises #GP with its
/// selector.
#[test]
fn jump_to_the_running_task_raises_general_protection() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, CURRENT_TASK_SELECTOR));
    let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(CURRENT_TASK_SELECTOR));
    assert_eq!(fault.ip, PROGRAM_OFFSET);
    assert_eq!(fault.state.tr, CURRENT_TASK_SELECTOR);
}

/// [PRM] section 8.5 and Table 8-2: a CALL through a task gate links the tasks, sets NT and
/// keeps both tasks busy.
#[test]
fn call_through_a_task_gate_links_the_tasks() {
    let mut machine = task_machine(&far_transfer(CALL_FAR, TASK_GATE_SELECTOR));
    machine.bus.call_gate_rights(
        TASK_GATE_SELECTOR,
        PRESENT | TASK_GATE,
        (NEW_TASK_SELECTOR, 0),
        0,
    );
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_ne!(state.flags & NESTED_TASK_FLAG, 0);
    let bus = &machine.bus;
    assert_eq!(bus.word(NEW_TASK_BASE + LINK_OFFSET), CURRENT_TASK_SELECTOR);
    assert_eq!(bus.rights(CURRENT_TASK_SELECTOR), BUSY_TASK_RIGHTS);
    assert_eq!(bus.rights(NEW_TASK_SELECTOR), BUSY_TASK_RIGHTS);
}

/// [PRM] section 8.5: a task gate may reside in the LDT, and a JMP to it switches the task.
#[test]
fn task_gate_in_the_ldt_switches_the_task() {
    let mut machine = task_machine(&far_transfer(JUMP_FAR, LOCAL_GATE_SELECTOR));
    let gate = [
        0,
        0,
        NEW_TASK_SELECTOR as u8,
        0,
        0,
        PRESENT | TASK_GATE,
        0,
        0,
    ];
    machine.bus.place(LDT_BASE, &gate);
    machine.state.ldtr = LDT_SELECTOR;
    machine.state.caches[LDTR_CACHE] = cache(LDT_BASE, LDT_LIMIT, LDT_RIGHTS);
    let state = machine.run_to_halt();
    assert_eq!(state.tr, NEW_TASK_SELECTOR);
    assert_eq!(
        machine.bus.rights(CURRENT_TASK_SELECTOR),
        AVAILABLE_TASK_RIGHTS
    );
}

/// Writes a cache into the LOADALL table.
fn place_table_cache(bus: &mut FlatBus, index: u32, value: DescriptorCache) {
    let address = TABLE_BASE + TABLE_CACHES + index * TABLE_CACHE_SIZE;
    bus.place_word(address, value.base as u16);
    bus.place_word(
        address + 2,
        (value.base >> 16) as u16 | (u16::from(value.access_rights) << 8),
    );
    bus.place_word(address + 4, value.limit);
}

/// Caches of the LOADALL table in table order: ES, CS, SS, DS, GDTR, LDTR, IDTR and TR.
const TABLE_CACHE_VALUES: [DescriptorCache; 8] = [
    DescriptorCache {
        base: 0x23_4560,
        limit: 0x1FFF,
        access_rights: DATA_RIGHTS,
    },
    DescriptorCache {
        base: 0x12_0000,
        limit: 0xFFFF,
        access_rights: CODE_RIGHTS,
    },
    DescriptorCache {
        base: 0x34_0000,
        limit: 0xFFFF,
        access_rights: DATA_RIGHTS,
    },
    DescriptorCache {
        base: 0x45_6780,
        limit: 0x0FFF,
        access_rights: DATA_RIGHTS,
    },
    DescriptorCache {
        base: 0x08_0000,
        limit: 0x007F,
        access_rights: 0,
    },
    DescriptorCache {
        base: 0x07_2000,
        limit: LDT_LIMIT,
        access_rights: LDT_RIGHTS,
    },
    DescriptorCache {
        base: 0x09_0000,
        limit: 0x07FF,
        access_rights: 0,
    },
    DescriptorCache {
        base: 0x07_0000,
        limit: TASK_STATE_LIMIT,
        access_rights: BUSY_TASK_RIGHTS,
    },
];
/// Selectors of the LOADALL table: TR, LDTR, DS, SS, CS and ES.
const TABLE_SELECTORS: [u16; 6] = [
    CURRENT_TASK_SELECTOR,
    LDT_SELECTOR,
    0x1111,
    0x2222,
    0x3333,
    0x4444,
];
/// Internal registers X0 to X9 of the LOADALL table.
const TABLE_INTERNAL: [u16; 10] = [
    0x9000, 0x9101, 0x9202, 0x9303, 0x9404, 0x9505, 0x9606, 0x9707, 0x9808, 0x9909,
];

/// Internal registers X1 and X8, which the words of LOADALL after the load loop overwrite.
const LOADALL_WORK_REGISTERS: [usize; 2] = [1, 8];

/// Returns the table offset of an internal register: X0 to X2 precede MSW, X3 to X9 follow it.
fn table_internal_offset(index: usize) -> u32 {
    let index = index as u32;
    if index < 3 {
        TABLE_X0 + 2 * index
    } else {
        TABLE_X3 + 2 * (index - 3)
    }
}
/// General registers of the LOADALL table in table order: DI, SI, BP, SP, BX, DX, CX and AX.
const TABLE_GENERAL: [u16; 8] = [
    0x0D1D, 0x051E, 0x0B0E, 0x0F00, 0x0B1B, 0x0D1A, 0x0C1C, 0x0A1A,
];

/// Returns a real mode machine that runs LOADALL with a table that loads caches beyond the
/// first megabyte and continues at a HLT in the new code segment.
fn loadall_machine() -> Machine {
    let mut machine = Machine::real(&LOADALL);
    let bus = &mut machine.bus;
    bus.place_word(TABLE_BASE + TABLE_MACHINE_STATUS, REAL_MACHINE_STATUS);
    let control = [
        TABLE_SELECTORS[0],
        INITIAL_FLAGS | CARRY_FLAG,
        LOADALL_TARGET_OFFSET,
        TABLE_SELECTORS[1],
        TABLE_SELECTORS[2],
        TABLE_SELECTORS[3],
        TABLE_SELECTORS[4],
        TABLE_SELECTORS[5],
    ];
    for (index, value) in control.iter().enumerate() {
        bus.place_word(TABLE_BASE + TABLE_TASK_REGISTER + 2 * index as u32, *value);
    }
    for (index, value) in TABLE_GENERAL.iter().enumerate() {
        bus.place_word(
            TABLE_BASE + TABLE_DESTINATION_INDEX + 2 * index as u32,
            *value,
        );
    }
    for (index, value) in TABLE_CACHE_VALUES.iter().enumerate() {
        place_table_cache(bus, index as u32, *value);
    }
    for (index, value) in TABLE_INTERNAL.iter().enumerate() {
        bus.place_word(TABLE_BASE + table_internal_offset(index), *value);
    }
    bus.place(
        TABLE_CACHE_VALUES[1].base + u32::from(LOADALL_TARGET_OFFSET),
        &[HALT],
    );
    machine
}

/// LOADALL loads the registers, the internal registers but X1 and X8, the selectors and the
/// caches with the raw values of the table, also in real mode. It continues at the CS:IP of the
/// table.
#[test]
fn loadall_loads_registers_and_caches_from_the_table() {
    let mut machine = loadall_machine();
    let state = machine.run_to_halt();
    assert_eq!(
        [
            state.di, state.si, state.bp, state.sp, state.bx, state.dx, state.cx, state.ax
        ],
        TABLE_GENERAL
    );
    assert_eq!(
        [state.tr, state.ldtr, state.ds, state.ss, state.cs, state.es],
        TABLE_SELECTORS
    );
    assert_eq!(state.ip, LOADALL_TARGET_OFFSET + 1);
    assert_eq!(state.flags, INITIAL_FLAGS | CARRY_FLAG);
    assert_eq!(state.msw, REAL_MACHINE_STATUS);
    for index in (0..10).filter(|index| !LOADALL_WORK_REGISTERS.contains(index)) {
        assert_eq!(state.internal[index], TABLE_INTERNAL[index], "X{index}");
    }
    let cache_order = [
        ES_CACHE, CS_CACHE, SS_CACHE, DS_CACHE, GDTR_CACHE, LDTR_CACHE, IDTR_CACHE, TR_CACHE,
    ];
    for (index, expected) in cache_order.iter().zip(TABLE_CACHE_VALUES) {
        assert_eq!(state.caches[*index], expected, "cache {index}");
    }
}

/// LOADALL leaves PE set: MSW passes the LMSW rule.
#[test]
fn loadall_keeps_protection_enable() {
    let mut machine = loadall_machine();
    machine.state.msw = PROTECTED_MACHINE_STATUS;
    machine.state.caches[CS_CACHE] = cache(0x1_0000, 0xFFFF, CODE_RIGHTS);
    let state = machine.run_to_halt();
    assert_eq!(state.msw, PROTECTED_MACHINE_STATUS);
}

/// LOADALL and STOREALL at a CPL other than 0 raise #GP(0) before they touch the table.
#[test]
fn loadall_and_storeall_above_level_0_raise_general_protection() {
    for opcode in [LOADALL, STOREALL] {
        let mut machine = Machine::ring3(&program(&[&opcode, &[HALT]]));
        let fault = machine.run_to_fault(GENERAL_PROTECTION, Some(0));
        assert_eq!(fault.ip, PROGRAM_OFFSET, "opcode {opcode:02X?}");
        let table = TABLE_BASE..=TABLE_BASE + TABLE_LAST_WORD;
        assert!(
            !machine
                .bus
                .memory_reads
                .iter()
                .any(|address| table.contains(address)),
            "opcode {opcode:02X?}"
        );
    }
}

/// STOREALL writes X0 to X2, MSW, X3 to X9, TR, FLAGS, the IP after the instruction, LDTR,
/// DS, SS, CS, ES, DI, SI, BP, SP, BX, DX, CX, AX and the caches into the table, reads its last
/// word and continues as LOADALL from the stored table.
#[test]
fn storeall_stores_the_registers_and_caches_and_reloads_them() {
    let mut machine = Machine::real(&program(&[&STOREALL, &[HALT]]));
    machine.state.internal = core::array::from_fn(|index| 0x5A00 | index as u16);
    machine.state.ax = 0xAAAA;
    machine.state.di = 0xD1D1;
    let start = machine.state;
    let state = machine.run_to_halt();
    let bus = &machine.bus;
    let word = |offset: u32| bus.word(TABLE_BASE + offset);
    let internal: [u16; 10] = core::array::from_fn(|index| word(table_internal_offset(index)));
    assert_eq!(internal, start.internal);
    assert_eq!(word(TABLE_MACHINE_STATUS), REAL_MACHINE_STATUS);
    let next_ip = REAL_PROGRAM_OFFSET + STOREALL.len() as u16;
    assert_eq!(word(TABLE_IP), next_ip);
    assert_eq!(word(TABLE_CODE_SEGMENT), start.cs);
    assert_eq!(word(TABLE_DESTINATION_INDEX), start.di);
    assert_eq!(word(TABLE_ACCUMULATOR), start.ax);
    let code_cache = TABLE_CACHES + TABLE_CACHE_SIZE;
    assert_eq!(word(code_cache), start.caches[CS_CACHE].base as u16);
    assert_eq!(word(code_cache + 4), start.caches[CS_CACHE].limit);
    assert!(bus.memory_reads.contains(&(TABLE_BASE + TABLE_LAST_WORD)));
    assert_eq!(
        (state.cs, state.ip, state.ax),
        (start.cs, next_ip + 1, start.ax)
    );
}

/// STOREALL in protected mode at CPL 0 stores the table and runs on to the next instruction.
/// No source states its protected mode behavior, and the test checks only that the core runs
/// on.
#[test]
fn storeall_in_protected_mode_runs_on() {
    let mut machine = Machine::protected(&program(&[&STOREALL, &[HALT]]));
    machine.run_to_halt();
    let next_ip = PROGRAM_OFFSET + STOREALL.len() as u16;
    assert_eq!(machine.bus.word(TABLE_BASE + TABLE_IP), next_ip);
}

/// LOADALL in protected mode with an SS cache of DPL 3 sets CPL 3. The result follows from the
/// microcode, where test 27 at 43F loads CPL from SS.UPPER, and no manual states it.
#[test]
fn loadall_takes_cpl_from_the_ss_cache() {
    let mut machine = loadall_machine();
    machine
        .bus
        .place_word(TABLE_BASE + TABLE_MACHINE_STATUS, PROTECTED_MACHINE_STATUS);
    machine.state.msw = PROTECTED_MACHINE_STATUS;
    let mut values = TABLE_CACHE_VALUES;
    values[1].access_rights = RING3_CODE_RIGHTS;
    values[2].access_rights = RING3_DATA_RIGHTS;
    for (index, value) in values.iter().enumerate() {
        place_table_cache(&mut machine.bus, index as u32, *value);
    }
    let state = machine.run_until(&[HALT_ENTRY]);
    assert_eq!(machine.cpu.stop_reason(), None, "trace {}", machine.tail());
    assert!(
        machine.trace.contains(&HALT_ENTRY),
        "trace {}",
        machine.tail()
    );
    assert_eq!(state.cpl, 3);
}

/// LOADALL in real mode with PE set in the MSW of the table enters protected mode at CPL 0.
/// The result follows from the microcode, and no manual states it.
#[test]
fn loadall_from_real_mode_enters_protected_mode_at_level_0() {
    let mut machine = loadall_machine();
    machine
        .bus
        .place_word(TABLE_BASE + TABLE_MACHINE_STATUS, PROTECTED_MACHINE_STATUS);
    let state = machine.run_to_halt();
    assert_eq!((state.msw, state.cpl), (PROTECTED_MACHINE_STATUS, 0));
}

/// A save at every clock of a call to a task and the return to the calling task restores into
/// a fresh core that runs on like the core without the restore.
#[test]
fn task_call_and_return_restore_at_every_clock() {
    let state = call_and_return_machine().run_to_halt();
    assert_eq!(state.tr, CURRENT_TASK_SELECTOR);
    let clocks = clocks_to_end(call_and_return_machine, &[], 4);
    assert_restore_at_every_clock(call_and_return_machine, clocks);
}

/// A save at every clock of LOADALL restores into a fresh core that runs on like the core
/// without the restore.
#[test]
fn loadall_restores_at_every_clock() {
    let clocks = clocks_to_end(loadall_machine, &[], 4);
    assert_restore_at_every_clock(loadall_machine, clocks);
}
