//! Smoke tests of the 8088 and 8086 core on a flat test bus.
//!
//! The expected clock counts and pin traces are those of the reference core by Daniel Balsom.

use cpu_808x::{BusStatus, Host, Intel808x, Intel808xModel, QueueReadState, Register};

/// Physical address of the test program (1000:0100).
const PROGRAM_ADDRESS: usize = 0x10100;
/// Physical address of the data block (2000:0010).
const DATA_ADDRESS: usize = 0x20010;
/// Physical address of the copy destination (2000:0040).
const COPY_ADDRESS: usize = 0x20040;
/// Physical address of the lowest stack byte the tests inspect (3000:00F8).
const STACK_ADDRESS: usize = 0x300F8;
/// Clock limit of a test run.
const CLOCK_LIMIT: u64 = 2000;

/// Program of the loaded-state test.
const PROGRAM: [u8; 43] = [
    0xB8, 0x34, 0x12, // MOV AX,1234h
    0x03, 0x1E, 0x10, 0x00, // ADD BX,[0010h]
    0x01, 0x06, 0x11, 0x00, // ADD [0011h],AX
    0x3D, 0x34, 0x12, // CMP AX,1234h
    0x74, 0x02, // JZ +2 (taken)
    0xB0, 0xFF, // MOV AL,FFh (skipped)
    0x75, 0x02, // JNZ +2 (not taken)
    0x50, // PUSH AX
    0x59, // POP CX
    0xBE, 0x10, 0x00, // MOV SI,0010h
    0xBF, 0x40, 0x00, // MOV DI,0040h
    0xB9, 0x03, 0x00, // MOV CX,3
    0xFC, // CLD
    0xF3, 0xA4, // REP MOVSB
    0xB3, 0x05, // MOV BL,5
    0xB0, 0x07, // MOV AL,7
    0xF6, 0xE3, // MUL BL
    0xCD, 0x21, // INT 21h
    0xF4, // HLT
];

/// Flat 1 MiB memory bus with an INTR line, an interrupt vector and optional wait states.
struct TestBus {
    memory: Vec<u8>,
    address: u32,
    status: BusStatus,
    width: u8,
    cycle: u64,
    interrupt_from_cycle: Option<u64>,
    interrupt_line: bool,
    interrupt_vector: u8,
    wait_period: u64,
    acknowledge_cycles: Vec<u64>,
}

impl TestBus {
    /// Creates a bus with zeroed memory, no interrupt and no wait states.
    fn new() -> Self {
        Self {
            memory: vec![0; 1 << 20],
            address: 0,
            status: BusStatus::Passive,
            width: 1,
            cycle: 0,
            interrupt_from_cycle: None,
            interrupt_line: false,
            interrupt_vector: 0,
            wait_period: 0,
            acknowledge_cycles: Vec::new(),
        }
    }

    /// Writes `bytes` to memory at `address`.
    fn put(&mut self, address: usize, bytes: &[u8]) {
        self.memory[address..address + bytes.len()].copy_from_slice(bytes);
    }

    /// Returns `count` memory bytes at `address`.
    fn bytes(&self, address: usize, count: usize) -> &[u8] {
        &self.memory[address..address + count]
    }
}

impl Host for TestBus {
    fn ready(&mut self) -> bool {
        self.wait_period == 0 || !self.cycle.is_multiple_of(self.wait_period)
    }

    fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        self.address = address;
        self.status = status;
        self.width = width;
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self) -> u16 {
        match self.status {
            BusStatus::InterruptAcknowledge => {
                self.acknowledge_cycles.push(self.cycle);
                self.interrupt_line = false;
                u16::from(self.interrupt_vector)
            }
            BusStatus::IoRead => {
                if self.width == 2 {
                    0xFFFF
                } else {
                    0xFF
                }
            }
            _ => {
                let address = self.address as usize & 0xFFFFF;
                let mut value = u16::from(self.memory[address]);
                if self.width == 2 {
                    value |= u16::from(self.memory[(address + 1) & 0xFFFFF]) << 8;
                }
                value
            }
        }
    }

    fn write(&mut self, value: u16) {
        if self.status != BusStatus::MemoryWrite {
            return;
        }
        let address = self.address as usize & 0xFFFFF;
        self.memory[address] = value as u8;
        if self.width == 2 {
            self.memory[(address + 1) & 0xFFFFF] = (value >> 8) as u8;
        }
    }

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        if self.interrupt_from_cycle == Some(self.cycle + 1) {
            self.interrupt_line = true;
        }
        self.interrupt_line
    }

    fn tick(&mut self) {
        self.cycle += 1;
    }
}

/// Clocks of a run that start an instruction, and the pin trace of its first clocks.
struct Run {
    instruction_starts: Vec<u64>,
    trace: Vec<String>,
}

/// Clocks the CPU until it halts and records the clocks that take a first instruction byte.
fn run_until_halt(cpu: &mut Intel808x, bus: &mut TestBus, trace_length: usize) -> Run {
    let mut run = Run {
        instruction_starts: Vec::new(),
        trace: Vec::new(),
    };
    for clock in 0..CLOCK_LIMIT {
        if cpu.halted() {
            break;
        }
        let snapshot = cpu.clock_with_cycles(bus);
        if cpu.queue_status() == QueueReadState::FirstByte {
            run.instruction_starts.push(clock);
        }
        if run.trace.len() < trace_length {
            run.trace.push(format!(
                "{}{}{}{:05X}{}{:02X}",
                snapshot.t_state as u8,
                u8::from(snapshot.ale),
                snapshot.status as u8,
                snapshot.address,
                snapshot.queue_status() as u8,
                snapshot.queue_byte
            ));
        }
    }
    run
}

/// Loads the register state of the loaded-state tests and preloads the queue from memory.
fn load_state(cpu: &mut Intel808x, bus: &TestBus, flags: u16, queue_length: usize) {
    cpu.set_register(Register::Es, 0x2000);
    cpu.set_register(Register::Cs, 0x1000);
    cpu.set_register(Register::Ss, 0x3000);
    cpu.set_register(Register::Ds, 0x2000);
    cpu.set_register(Register::Pc, 0x0100);
    cpu.set_register(Register::Flags, flags);
    cpu.set_register(Register::Sp, 0x0100);
    cpu.set_prefetch_queue(bus.bytes(PROGRAM_ADDRESS, queue_length));
}

/// Returns the prefetch queue size of `model` in bytes.
fn queue_size(model: Intel808xModel) -> usize {
    match model {
        Intel808xModel::I8086 => 6,
        Intel808xModel::I8088 => 4,
    }
}

/// Asserts the value of every listed register.
fn assert_registers(cpu: &Intel808x, expected: &[(Register, u16)]) {
    for &(register, value) in expected {
        assert_eq!(
            cpu.register(register),
            value,
            "register {register:?} of the {:?}",
            cpu.model()
        );
    }
}

/// Runs a short program from reset until HLT.
fn run_from_reset(model: Intel808xModel) -> (Intel808x, Run) {
    let mut cpu = Intel808x::new(model);
    let mut bus = TestBus::new();
    // MOV AX,1234h; XOR BX,BX; INC BX; HLT
    bus.put(0xFFFF0, &[0xB8, 0x34, 0x12, 0x31, 0xDB, 0x43, 0xF4]);
    let run = run_until_halt(&mut cpu, &mut bus, 0);
    (cpu, run)
}

#[test]
fn reset_runs_from_ffff0() {
    for (model, starts, cycles) in [
        (Intel808xModel::I8086, vec![7, 12, 17, 19], 23),
        (Intel808xModel::I8088, vec![7, 19, 27, 31], 35),
    ] {
        let (cpu, run) = run_from_reset(model);
        assert!(cpu.halted());
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_registers(
            &cpu,
            &[
                (Register::Cs, 0xFFFF),
                (Register::Ax, 0x1234),
                (Register::Bx, 0x0001),
                (Register::Flags, 0xF002),
            ],
        );
        assert_eq!(cpu.next_instruction_pointer(), 0x0006);
    }
}

/// Runs the loaded-state program until HLT with a wait state every `wait_period` clocks (0 for none).
fn run_program(model: Intel808xModel, wait_period: u64) -> (Intel808x, TestBus, Run) {
    let mut cpu = Intel808x::new(model);
    let mut bus = TestBus::new();
    bus.wait_period = wait_period;
    bus.put(DATA_ADDRESS, &[0x78, 0x56, 0x00, 0x00]);
    bus.put(0x21 * 4, &[0x00, 0x02, 0x00, 0x10]);
    // INC DX; IRET
    bus.put(0x10200, &[0x42, 0xCF]);
    bus.put(PROGRAM_ADDRESS, &PROGRAM);
    load_state(&mut cpu, &bus, 0xF002, queue_size(model));
    let run = run_until_halt(&mut cpu, &mut bus, 48);
    (cpu, bus, run)
}

/// Asserts the registers and memory after the loaded-state program.
fn assert_program_result(cpu: &Intel808x, bus: &TestBus) {
    assert!(cpu.halted());
    assert_registers(
        cpu,
        &[
            (Register::Ax, 0x0023),
            (Register::Bx, 0x5605),
            (Register::Cx, 0x0000),
            (Register::Dx, 0x0001),
            (Register::Sp, 0x0100),
            (Register::Si, 0x0013),
            (Register::Di, 0x0043),
            (Register::Flags, 0xF046),
        ],
    );
    assert_eq!(cpu.next_instruction_pointer(), 0x012A);
    assert_eq!(bus.bytes(DATA_ADDRESS, 4), &[0x78, 0x8A, 0x12, 0x00]);
    assert_eq!(bus.bytes(COPY_ADDRESS, 4), &[0x78, 0x8A, 0x12, 0x00]);
    assert_eq!(
        bus.bytes(STACK_ADDRESS, 8),
        &[0x00, 0x00, 0x2A, 0x01, 0x00, 0x10, 0x46, 0xF0]
    );
}

#[test]
fn program_from_loaded_state_on_the_8086() {
    let (cpu, bus, run) = run_program(Intel808xModel::I8086, 0);
    assert_program_result(&cpu, &bus);
    assert_eq!(
        run.instruction_starts,
        [
            1, 5, 22, 52, 56, 74, 78, 88, 97, 101, 106, 111, 114, 116, 176, 180, 184, 257, 311,
            313, 346
        ]
    );
    assert_eq!(cpu.cycle_count(), 350);
    assert_eq!(
        run.trace,
        [
            "00700000000",
            "007000001B8",
            "00700000000",
            "00700000334",
            "00700000312",
            "11410106103",
            "2042010631E",
            "30720100000",
            "40720100310",
            "11410108000",
            "20420108300",
            "30721106000",
            "40721106000",
            "00721106000",
            "00721106000",
            "11520010000",
            "20530010000",
            "30735678000",
            "40735678000",
            "1141010A000",
            "2042010A000",
            "30723D00000",
            "40723D00101",
            "00723D00306",
            "00723D00000",
            "00723D00311",
            "1141010C300",
            "2042010C000",
            "30721234000",
            "40721234000",
            "11520011000",
            "20530011000",
            "30735611000",
            "40735611000",
            "11520012000",
            "20530012000",
            "30730000000",
            "40730000000",
            "1141010E000",
            "2042010E000",
            "30720274000",
            "40720274000",
            "00720274000",
            "00720274000",
            "00720274000",
            "11620011000",
            "20638A12000",
            "30738A12000",
        ]
    );
}

#[test]
fn program_from_loaded_state_on_the_8088() {
    let (cpu, bus, run) = run_program(Intel808xModel::I8088, 0);
    assert_program_result(&cpu, &bus);
    assert_eq!(
        run.instruction_starts,
        [
            1, 5, 32, 70, 76, 94, 102, 116, 129, 138, 150, 162, 166, 170, 232, 236, 240, 315, 385,
            391, 436
        ]
    );
    assert_eq!(cpu.cycle_count(), 440);
    assert_eq!(
        run.trace,
        [
            "00700000000",
            "007000001B8",
            "00700000000",
            "11410104334",
            "20420104312",
            "3072011E103",
            "4072011E000",
            "11410105000",
            "2042010531E",
            "30720110000",
            "40720110000",
            "11410106000",
            "20420106310",
            "30720100000",
            "40720100000",
            "11410107000",
            "20420107300",
            "30720101000",
            "40720101000",
            "00720101000",
            "00720101000",
            "11520010000",
            "20530010000",
            "30730078000",
            "40730078000",
            "11520011000",
            "20530011000",
            "30730056000",
            "40730056000",
            "11410108000",
            "20420108000",
            "30720106000",
            "40720106101",
            "11410109000",
            "20420109306",
            "30720111000",
            "40720111000",
            "1141010A000",
            "2042010A311",
            "30720100000",
            "40720100000",
            "1141010B000",
            "2042010B300",
            "3072013D000",
            "4072013D000",
            "0072013D000",
            "0072013D000",
            "11520011000",
        ]
    );
}

#[test]
fn program_with_wait_states() {
    for (model, starts, cycles) in [
        (
            Intel808xModel::I8086,
            vec![
                1, 5, 22, 54, 58, 77, 82, 93, 102, 106, 112, 117, 121, 123, 186, 190, 194, 267,
                323, 325, 359,
            ],
            364,
        ),
        (
            Intel808xModel::I8088,
            vec![
                1, 5, 34, 77, 83, 103, 112, 128, 142, 152, 166, 179, 184, 188, 253, 257, 261, 337,
                411, 418, 466,
            ],
            470,
        ),
    ] {
        let (cpu, bus, run) = run_program(model, 3);
        assert_program_result(&cpu, &bus);
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
    }
}

/// Creates a bus that raises INTR with vector 30h and holds the handler INC DX; HLT.
fn interrupt_bus(interrupt_from_cycle: u64) -> TestBus {
    let mut bus = TestBus::new();
    bus.interrupt_from_cycle = Some(interrupt_from_cycle);
    bus.interrupt_vector = 0x30;
    bus.put(0x30 * 4, &[0x00, 0x03, 0x00, 0x10]);
    // INC DX; HLT
    bus.put(0x10300, &[0x42, 0xF4]);
    bus
}

#[test]
fn hardware_interrupt_enters_the_vector() {
    for (model, starts, acknowledge, cycles, return_ip) in [
        (
            Intel808xModel::I8086,
            vec![7, 10, 13, 16, 19, 22, 25, 28, 93, 95],
            vec![38, 45],
            99,
            0x0108u16,
        ),
        (
            Intel808xModel::I8088,
            vec![7, 11, 15, 19, 23, 27, 112, 118],
            vec![38, 42],
            122,
            0x0106,
        ),
    ] {
        let mut cpu = Intel808x::new(model);
        let mut bus = interrupt_bus(30);
        bus.put(PROGRAM_ADDRESS, &[0x90; 16]);
        // JMP $
        bus.put(PROGRAM_ADDRESS + 16, &[0xEB, 0xFE]);
        load_state(&mut cpu, &bus, 0xF202, 0);
        let run = run_until_halt(&mut cpu, &mut bus, 0);

        assert!(cpu.halted());
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(bus.acknowledge_cycles, acknowledge, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_registers(
            &cpu,
            &[
                (Register::Dx, 0x0001),
                (Register::Sp, 0x00FA),
                (Register::Flags, 0xF002),
            ],
        );
        assert_eq!(cpu.next_instruction_pointer(), 0x0301);
        let [low, high] = return_ip.to_le_bytes();
        assert_eq!(
            bus.bytes(STACK_ADDRESS, 8),
            &[0x00, 0x00, low, high, 0x00, 0x10, 0x02, 0xF2]
        );
    }
}

#[test]
fn halt_wakes_on_a_hardware_interrupt() {
    for (model, starts, acknowledge, cycles) in [
        (Intel808xModel::I8086, vec![62, 64], vec![68, 75], 129),
        (Intel808xModel::I8088, vec![81, 87], vec![68, 72], 152),
    ] {
        let mut cpu = Intel808x::new(model);
        let mut bus = interrupt_bus(60);
        // STI; HLT
        bus.put(PROGRAM_ADDRESS, &[0xFB, 0xF4]);
        load_state(&mut cpu, &bus, 0xF002, 0);

        let mut first_halt = None;
        for clock in 0..CLOCK_LIMIT {
            cpu.clock(&mut bus);
            if cpu.halted() {
                first_halt = Some(clock);
                break;
            }
        }
        assert_eq!(first_halt, Some(14), "{model:?}");
        for _ in 0..200 {
            if !cpu.halted() {
                break;
            }
            cpu.clock(&mut bus);
        }
        let run = run_until_halt(&mut cpu, &mut bus, 0);

        assert!(cpu.halted());
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(bus.acknowledge_cycles, acknowledge, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_registers(&cpu, &[(Register::Dx, 0x0001), (Register::Sp, 0x00FA)]);
    }
}
