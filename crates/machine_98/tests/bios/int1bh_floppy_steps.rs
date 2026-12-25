//! INT 1Bh floppy calls that run in steps on the FDC, called from guest code.

use common::{
    Bus, CpuMode, Machine, MachineModel, TraceCallInterface, TraceCallPhase, TraceContext,
    TraceEvent, TraceSink, TraceValue,
};
use machine_98::Pc9801Bus;

use super::{
    TEST_CALLBACK, TEST_CODE, create_machine_pc9821as, create_machine_ra, create_machine_vm,
    start_cpu,
    v86_monitor::{
        Register, TrappedAccess, load_register, make_v86_call_code, run_under_v86_monitor_trapping,
    },
    write_bytes, write_vm_test_code,
};

/// Address of the register words that the test code stores after the call.
const RESULT: u32 = 0x0600;

/// Address of the word that counts the timer interrupts.
const TICKS: u32 = 0x0620;

/// Address of the byte that the test code sets after the call.
const RETURNED: u32 = 0x0630;

/// Address of the AX word that a call inside an interrupt handler returns.
const NESTED_RESULT: u32 = 0x0632;

/// Work area address of the current cylinder of unit 0.
const CURRENT_CYLINDER: u32 = 0x056B;

/// IVT address of INT 08h.
const TIMER_VECTOR: u32 = 0x08 * 4;

/// IVT address of INT 13h.
const FDC_VECTOR: u32 = 0x13 * 4;

/// Address of an interrupt handler that leaves the FDC status untaken.
const LOST_INTERRUPT_HANDLER: u32 = 0x2100;

/// Milliseconds between two timer interrupts.
const TICK_MILLISECONDS: f64 = 10.0;

/// Registers that the caller sets before the call: BX, BP, SI, DI, ES and DS.
const CALLER_REGISTERS: [u16; 6] = [0x5678, 0x9ABC, 0x1357, 0x2468, 0x4444, 0x5555];

/// Interrupt handler that ends a slave interrupt and does nothing else.
#[rustfmt::skip]
const END_SLAVE_INTERRUPT: &[u8] = &[
    0x50,                   // PUSH AX
    0xB0, 0x20,             // MOV AL, 0x20
    0xE6, 0x08,             // OUT 0x08, AL
    0xE6, 0x00,             // OUT 0x00, AL
    0x58,                   // POP AX
    0xCF,                   // IRET
];

/// Timer handler that counts its interrupts.
#[rustfmt::skip]
const COUNT_TICK: &[u8] = &[
    0x50,                               // PUSH AX
    0x2E, 0xFF, 0x06, 0x20, 0x06,       // INC WORD CS:[TICKS]
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x58,                               // POP AX
    0xCF,                               // IRET
];

/// Timer handler that points INT 13h to `LOST_INTERRUPT_HANDLER`.
#[rustfmt::skip]
const REPLACE_FDC_VECTOR: &[u8] = &[
    0x1E,                               // PUSH DS
    0x50,                               // PUSH AX
    0x31, 0xC0,                         // XOR AX, AX
    0x8E, 0xD8,                         // MOV DS, AX
    0xC7, 0x06, 0x4C, 0x00, 0x00, 0x21, // MOV WORD [0x004C], LOST_INTERRUPT_HANDLER
    0xC7, 0x06, 0x4E, 0x00, 0x00, 0x00, // MOV WORD [0x004E], 0
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x58,                               // POP AX
    0x1F,                               // POP DS
    0xCF,                               // IRET
];

/// Timer handler whose third interrupt runs INT 1Bh with AX=1090h and CL=20h.
#[rustfmt::skip]
const SEEK_IN_THE_THIRD_TICK: &[u8] = &[
    0x50,                               // PUSH AX
    0x51,                               // PUSH CX
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x2E, 0xFF, 0x06, 0x20, 0x06,       // INC WORD CS:[TICKS]
    0x2E, 0x83, 0x3E, 0x20, 0x06, 0x03, // CMP WORD CS:[TICKS], 3
    0x75, 0x0B,                         // JNE done
    0xB8, 0x90, 0x10,                   // MOV AX, 0x1090
    0xB1, 0x20,                         // MOV CL, 0x20
    0xCD, 0x1B,                         // INT 0x1B
    0x2E, 0xA3, 0x32, 0x06,             // MOV CS:[NESTED_RESULT], AX
    0x59,                               // done: POP CX
    0x58,                               // POP AX
    0xCF,                               // IRET
];

/// Code that runs INT 1Bh with a clear interrupt flag and stores the registers
/// and the flags at `RESULT`. The timer interrupt runs with 100 Hz.
#[rustfmt::skip]
fn make_call_code(clock_hz: u32, ax: u16, cx: u16, dx: u16) -> Vec<u8> {
    let count = (f64::from(clock_hz) * TICK_MILLISECONDS / 1000.0) as u16;
    let [count_low, count_high] = count.to_le_bytes();
    let [bx, bp, si, di, es, ds] = CALLER_REGISTERS;
    let mut code = vec![
        0xFA,                           // CLI
        0xB0, 0x36,                     // MOV AL, 0x36
        0xE6, 0x77,                     // OUT 0x77, AL
        0xB0, count_low,                // MOV AL, count_low
        0xE6, 0x71,                     // OUT 0x71, AL
        0xB0, count_high,               // MOV AL, count_high
        0xE6, 0x71,                     // OUT 0x71, AL
        0xE4, 0x02,                     // IN AL, 0x02
        0x24, 0xFE,                     // AND AL, 0xFE
        0xE6, 0x02,                     // OUT 0x02, AL
    ];
    for (opcode, value) in [
        ([0xB8].as_slice(), es), (&[0x8E, 0xC0, 0xB8], ds), (&[0x8E, 0xD8, 0xBB], bx),
        (&[0xBD], bp), (&[0xBE], si), (&[0xBF], di), (&[0xB9], cx), (&[0xBA], dx), (&[0xB8], ax),
    ] {
        code.extend_from_slice(opcode);
        code.extend_from_slice(&value.to_le_bytes());
    }
    code.extend_from_slice(&[
        0xCD, 0x1B,                         // INT 0x1B
        0x2E, 0xA3, 0x00, 0x06,             // MOV CS:[0x0600], AX
        0x9C,                               // PUSHF
        0x58,                               // POP AX
        0xFA,                               // CLI
        0x2E, 0xA3, 0x02, 0x06,             // MOV CS:[0x0602], AX
        0x2E, 0x89, 0x0E, 0x04, 0x06,       // MOV CS:[0x0604], CX
        0x2E, 0x89, 0x16, 0x06, 0x06,       // MOV CS:[0x0606], DX
        0x2E, 0x89, 0x1E, 0x08, 0x06,       // MOV CS:[0x0608], BX
        0x2E, 0x89, 0x2E, 0x0A, 0x06,       // MOV CS:[0x060A], BP
        0x2E, 0x89, 0x36, 0x0C, 0x06,       // MOV CS:[0x060C], SI
        0x2E, 0x89, 0x3E, 0x0E, 0x06,       // MOV CS:[0x060E], DI
        0x2E, 0x8C, 0x06, 0x10, 0x06,       // MOV CS:[0x0610], ES
        0x2E, 0x8C, 0x1E, 0x12, 0x06,       // MOV CS:[0x0612], DS
        0x2E, 0xC6, 0x06, 0x30, 0x06, 0xAA, // MOV BYTE CS:[RETURNED], 0xAA
        0xF4,                               // HLT
    ]);
    code
}

/// Registers that INT 1Bh returned.
#[derive(Debug, PartialEq, Eq)]
struct Returned {
    ax: u16,
    carry: bool,
    interrupts: bool,
    cx: u16,
    dx: u16,
    others: [u16; 6],
}

/// Returns the word at a linear address.
fn read_word(bus: &mut impl Bus, address: u32) -> u16 {
    u16::from_le_bytes([bus.read_byte(address), bus.read_byte(address + 1)])
}

/// Reads the registers that the test code stored.
fn read_returned(bus: &mut impl Bus) -> Returned {
    let flags = read_word(bus, RESULT + 2);
    Returned {
        ax: read_word(bus, RESULT),
        carry: flags & 0x0001 != 0,
        interrupts: flags & 0x0200 != 0,
        cx: read_word(bus, RESULT + 4),
        dx: read_word(bus, RESULT + 6),
        others: std::array::from_fn(|index| read_word(bus, RESULT + 8 + index as u32 * 2)),
    }
}

/// Points an IVT entry to a handler in segment 0000h.
fn write_vector(bus: &mut impl Bus, vector_address: u32, handler: u32) {
    write_bytes(bus, vector_address, &(handler as u16).to_le_bytes());
    write_bytes(bus, vector_address + 2, &[0x00, 0x00]);
}

/// Boots a machine and starts INT 1Bh in guest code. `$timer` handles the timer
/// interrupts.
macro_rules! start_call {
    ($machine:expr, $registers:expr, $timer:expr) => {{
        boot_to_halt!($machine);
        for address in RESULT..NESTED_RESULT + 2 {
            $machine.bus.write_byte(address, 0);
        }
        let clock_hz = $machine.inspection_state().clocks.pit_clock_hz;
        let (ax, cx, dx) = $registers;
        let code = make_call_code(clock_hz, ax, cx, dx);
        write_vm_test_code(&mut $machine.bus, TEST_CODE, &code);
        write_bytes(&mut $machine.bus, TEST_CALLBACK, $timer);
        write_vector(&mut $machine.bus, TIMER_VECTOR, TEST_CALLBACK);
        start_cpu(&mut $machine.cpu, TEST_CODE as u16, 0x4000);
    }};
}

/// Runs a started call until it returned or `$limit` milliseconds passed.
/// Returns its time in milliseconds.
macro_rules! finish_call {
    ($machine:expr, $limit:expr) => {{
        let clock_hz = f64::from($machine.inspection_state().clocks.cpu_clock_hz);
        let limit = (clock_hz * f64::from($limit) / 1000.0) as u64;
        let mut cycles = 0;
        while $machine.bus.read_byte(RETURNED) != 0xAA {
            assert!(cycles < limit, "the call did not return");
            cycles += $machine.run_for(1_000);
        }
        cycles as f64 * 1000.0 / clock_hz
    }};
}

/// Checks a seek to cylinder 10 with a clear interrupt flag.
macro_rules! check_seek_to_cylinder_10 {
    ($machine:expr, $milliseconds:expr) => {{
        start_call!($machine, (0x1090, 0x030A, 0x0001), COUNT_TICK);
        let milliseconds = finish_call!($machine, 1000);
        assert!(
            $milliseconds.contains(&milliseconds),
            "the seek took {milliseconds} ms"
        );
        assert_eq!(
            read_returned(&mut $machine.bus),
            Returned {
                ax: 0x0090,
                carry: false,
                interrupts: false,
                cx: 0x030A,
                dx: 0x0001,
                others: CALLER_REGISTERS,
            }
        );
        assert_eq!($machine.bus.read_byte(CURRENT_CYLINDER), 10);
        assert_eq!($machine.inspection_state().fdc_1mb.drive_cylinder[0], 10);
        let ticks = f64::from(read_word(&mut $machine.bus, TICKS));
        assert!(
            (ticks - milliseconds / TICK_MILLISECONDS).abs() <= 1.0,
            "{ticks} timer interrupts in {milliseconds} ms"
        );
    }};
}

#[test]
fn a_seek_takes_the_time_of_the_drive_and_timer_interrupts_arrive_vm() {
    let mut machine = create_machine_vm();
    check_seek_to_cylinder_10!(machine, 50.0..55.0);
}

#[test]
fn a_seek_takes_the_time_of_the_drive_and_timer_interrupts_arrive_ra() {
    let mut machine = create_machine_ra();
    check_seek_to_cylinder_10!(machine, 40.0..45.0);
}

#[test]
fn a_seek_takes_the_fixed_delay_pc9821as() {
    let mut machine = create_machine_pc9821as();
    check_seek_to_cylinder_10!(machine, 0.0..2.0);
}

#[test]
fn a_recalibration_without_a_disk_returns_not_ready_with_the_carry_flag() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x0791, 0x0000, 0x0000), COUNT_TICK);
    let _milliseconds = finish_call!(machine, 1000);
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x6091, true));
}

#[test]
fn an_initialization_finds_the_drives_and_takes_the_time_of_their_recalibration() {
    let mut machine = create_machine_vm();
    start_call!(machine, (0x0390, 0x0000, 0x0000), COUNT_TICK);
    let milliseconds = finish_call!(machine, 2000);
    assert!(
        (750.0..850.0).contains(&milliseconds),
        "the initialization took {milliseconds} ms"
    );
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x0090, false));
    assert_eq!(read_word(&mut machine.bus, 0x055C), 0x0003);
}

#[test]
fn a_call_without_an_fdc_interrupt_times_out() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x3090, 0x000A, 0x0000), COUNT_TICK);
    write_bytes(
        &mut machine.bus,
        LOST_INTERRUPT_HANDLER,
        END_SLAVE_INTERRUPT,
    );
    write_vector(&mut machine.bus, FDC_VECTOR, LOST_INTERRUPT_HANDLER);
    let milliseconds = finish_call!(machine, 20_000);

    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x9090, true));
    assert!(
        milliseconds > 1000.0,
        "the call gave up after {milliseconds} ms"
    );
    let handler = read_word(&mut machine.bus, FDC_VECTOR + 2);
    assert_eq!(handler, 0xFD80, "the initialization restores the vector");
}

#[test]
fn a_call_ends_when_the_fdc_interrupt_stays_lost_in_all_attempts() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x1090, 0x000A, 0x0000), REPLACE_FDC_VECTOR);
    write_bytes(
        &mut machine.bus,
        LOST_INTERRUPT_HANDLER,
        END_SLAVE_INTERRUPT,
    );
    write_vector(&mut machine.bus, FDC_VECTOR, LOST_INTERRUPT_HANDLER);
    let _milliseconds = finish_call!(machine, 200_000);

    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x9090, true));
}

#[test]
fn a_call_in_an_interrupt_handler_lets_the_waiting_call_end() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x1090, 0x0046, 0x0000), SEEK_IN_THE_THIRD_TICK);
    let _milliseconds = finish_call!(machine, 40_000);

    assert_eq!(read_word(&mut machine.bus, NESTED_RESULT), 0x0090);
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x0090, false));
    assert_eq!(machine.bus.read_byte(CURRENT_CYLINDER), 0x46);
    assert_eq!(returned.cx, 0x0046);
    assert_eq!(returned.others, CALLER_REGISTERS);
}

#[test]
fn a_state_in_the_middle_of_a_call_resumes_and_finishes() {
    let mut machine = create_machine_vm();
    start_call!(machine, (0x1090, 0x030A, 0x0001), COUNT_TICK);
    machine.run_for(200_000);
    assert_eq!(machine.bus.read_byte(RETURNED), 0x00);
    let snapshot = machine.capture_state().expect("the capture succeeds");

    let expected_time = finish_call!(machine, 1000);
    let expected = read_returned(&mut machine.bus);
    assert_eq!((expected.ax, expected.carry), (0x0090, false));
    let expected_state = machine.capture_state().expect("the capture succeeds");

    machine
        .restore_state(&snapshot)
        .expect("a state in the middle of a call restores");
    assert_eq!(machine.bus.read_byte(RETURNED), 0x00);
    assert_eq!(finish_call!(machine, 1000), expected_time);
    assert_eq!(read_returned(&mut machine.bus), expected);
    let state = machine.capture_state().expect("the capture succeeds");
    assert!(
        state.payload() == expected_state.payload(),
        "the restored machine diverged from the original"
    );
}

#[test]
fn a_v86_monitor_observes_the_port_accesses_of_a_call() {
    const PORTS: [u16; 2] = [0x94, 0xBE];
    let mut machine = create_machine_ra();
    boot_to_halt!(machine);
    let vector = super::read_ivt_vector(&machine.inspection_state().memory.ram, 0x1B);
    let code = make_v86_call_code(&load_register(Register::Ax, 0x8390), vector);
    let accesses = run_under_v86_monitor_trapping(&mut machine, 0xFF, &code, &PORTS);

    let write = |port, value| TrappedAccess::Out { port, value };
    assert_eq!(
        accesses,
        [
            write(0xBE, 0x07),
            write(0x94, 0x08),
            write(0x94, 0x09),
            write(0x94, 0x0C),
        ]
    );
}

/// INT 1Bh events of a trace: phase, AX of the call and result.
#[derive(Default)]
struct DiskBiosTrace {
    events: Vec<(TraceCallPhase, u64, Option<u64>)>,
    other_calls: Vec<TraceCallInterface>,
}

impl TraceSink for DiskBiosTrace {
    fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
        let TraceEvent::Call(call) = event else {
            return;
        };
        if call.interface != TraceCallInterface::Interrupt(0x1B) {
            self.other_calls.push(call.interface);
            return;
        }
        let field = |name| {
            call.fields
                .iter()
                .find(|field| field.name == name)
                .and_then(|field| match field.value {
                    TraceValue::Unsigned(value) => Some(value),
                    _ => None,
                })
        };
        let ax = field("function").unwrap() << 8 | field("subfunction").unwrap();
        self.events.push((call.phase, ax, field("result")));
    }
}

#[test]
fn a_trace_shows_one_entry_and_one_exit_of_a_call() {
    for (ax, result) in [(0x1090, 0x0090), (0x1091, 0x6091), (0x0790, 0x0090)] {
        let mut machine = machine_98::Pc98Machine::new(
            cpu::I386::<{ cpu::CPU_MODEL_386_DX }>::new(),
            Pc9801Bus::new_with_trace_sink(
                MachineModel::PC9801RA,
                CpuMode::High,
                48_000,
                DiskBiosTrace::default(),
            ),
        );
        machine.bus.load_font_rom(machine_98::BUILTIN_FONT_ROM);
        start_call!(machine, (ax, 0x000A, 0x0000), COUNT_TICK);
        *machine.bus.tracer_mut() = DiskBiosTrace::default();
        let _milliseconds = finish_call!(machine, 1000);

        let trace = machine.bus.tracer();
        let ax = u64::from(ax);
        assert_eq!(
            trace.events,
            [
                (TraceCallPhase::Enter, ax, None),
                (TraceCallPhase::Exit, ax, Some(result)),
            ]
        );
        assert!(
            trace
                .other_calls
                .iter()
                .all(|&interface| interface == TraceCallInterface::Interrupt(0x13)),
            "{:?}",
            trace.other_calls
        );
    }
}
