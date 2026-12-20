//! Smoke tests of the V20 and V30 core on a flat test bus.
//!
//! The expected clock counts and pin traces record the behavior of the core. The SingleStepTests
//! suite checks the timing of the V20.

use cpu_vx0::{BusStatus, Host, NecVx0, NecVx0Model, QueueReadState, Register};

/// Physical address of the test program (1000:0100).
const PROGRAM_ADDRESS: usize = 0x10100;
/// Physical address of the data block (2000:0010).
const DATA_ADDRESS: usize = 0x20010;
/// Physical address of the copy destination (2000:0040).
const COPY_ADDRESS: usize = 0x20040;
/// Physical address of the lowest stack byte the tests inspect (3000:00F8).
const STACK_ADDRESS: usize = 0x300F8;
/// Clock limit of a test run.
const CLOCK_LIMIT: u64 = 4000;

/// Program of the loaded-state test.
const PROGRAM: [u8; 47] = [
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
    0x0F, 0x1D, 0xC3, 0x0F, // SET1 BX,15
    0xCD, 0x21, // INT 21h
    0xF4, // HLT
];

/// Flat 1 MiB memory bus with an INTR line, an interrupt vector and optional wait states.
struct TestBus {
    /// 1 MiB of memory.
    memory: Vec<u8>,
    /// Clocks since the start.
    cycle: u64,
    /// Clock at which INTR rises.
    interrupt_from_cycle: Option<u64>,
    /// INTR level.
    interrupt_line: bool,
    /// Vector of the interrupt acknowledge.
    interrupt_vector: u8,
    /// A wait state every this many clocks, 0 for none.
    wait_period: u64,
    /// Clocks of the interrupt acknowledge cycles.
    acknowledge_cycles: Vec<u64>,
}

impl TestBus {
    /// Creates a bus with zeroed memory, no interrupt and no wait states.
    fn new() -> Self {
        Self {
            memory: vec![0; 1 << 20],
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
    fn tick(&mut self) {
        self.cycle += 1;
    }

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        if self.interrupt_from_cycle == Some(self.cycle) {
            self.interrupt_line = true;
        }
        self.interrupt_line
    }

    fn ready(&mut self) -> bool {
        self.wait_period == 0 || !self.cycle.is_multiple_of(self.wait_period)
    }

    fn start_access(&mut self, _address: u32, _status: BusStatus, _width: u8) {}

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self, address: u32, status: BusStatus, width: u8) -> u16 {
        if status == BusStatus::IoRead {
            return if width == 2 { 0xFFFF } else { 0xFF };
        }
        let address = address as usize & 0xFFFFF;
        let mut value = u16::from(self.memory[address]);
        if width == 2 {
            value |= u16::from(self.memory[(address + 1) & 0xFFFFF]) << 8;
        }
        value
    }

    fn write(&mut self, address: u32, value: u16, status: BusStatus, width: u8) {
        if status != BusStatus::MemoryWrite {
            return;
        }
        let address = address as usize & 0xFFFFF;
        self.memory[address] = value as u8;
        if width == 2 {
            self.memory[(address + 1) & 0xFFFFF] = (value >> 8) as u8;
        }
    }

    fn acknowledge(&mut self) -> u16 {
        self.acknowledge_cycles.push(self.cycle);
        self.interrupt_line = false;
        u16::from(self.interrupt_vector)
    }
}

/// Clocks of a run that take a first instruction byte, and the pin trace of its first clocks.
struct Run {
    /// Clocks that took a first instruction byte.
    instruction_starts: Vec<u64>,
    /// Pin trace of the first clocks.
    trace: Vec<String>,
}

/// Clocks the CPU until it halts and records the clocks that take a first instruction byte.
fn run_until_halt(cpu: &mut NecVx0, bus: &mut TestBus, trace_length: usize) -> Run {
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
fn load_state(cpu: &mut NecVx0, bus: &TestBus, flags: u16, queue_length: usize) {
    cpu.set_register(Register::Es, 0x2000);
    cpu.set_register(Register::Cs, 0x1000);
    cpu.set_register(Register::Ss, 0x3000);
    cpu.set_register(Register::Ds, 0x2000);
    cpu.set_register(Register::Pc, 0x0100);
    cpu.set_register(Register::Flags, flags);
    cpu.set_register(Register::Sp, 0x0100);
    cpu.set_prefetch_queue(bus.bytes(PROGRAM_ADDRESS, queue_length));
}

/// Asserts the value of every listed register.
fn assert_registers(cpu: &NecVx0, expected: &[(Register, u16)]) {
    for &(register, value) in expected {
        assert_eq!(
            cpu.register(register),
            value,
            "register {register:?} of the {:?}",
            cpu.model()
        );
    }
}

#[test]
fn reset_runs_from_ffff0() {
    for (model, starts, cycles) in [
        (NecVx0Model::V30, vec![5, 10, 15, 17], 18),
        (NecVx0Model::V20, vec![5, 17, 25, 29], 30),
    ] {
        let mut cpu = NecVx0::new(model);
        let mut bus = TestBus::new();
        // MOV AX,1234h; XOR BX,BX; INC BX; HLT
        bus.put(0xFFFF0, &[0xB8, 0x34, 0x12, 0x31, 0xDB, 0x43, 0xF4]);
        let run = run_until_halt(&mut cpu, &mut bus, 0);

        assert!(cpu.halted());
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_eq!(cpu.instruction_count(), 4, "{model:?}");
        assert_registers(
            &cpu,
            &[
                (Register::Cs, 0xFFFF),
                (Register::Ax, 0x1234),
                (Register::Bx, 0x0001),
                (Register::Flags, 0xF002),
            ],
        );
        assert_eq!(cpu.next_instruction_pointer(), 0x0007);
    }
}

/// Runs the loaded-state program until HLT with a wait state every `wait_period` clocks (0 for none).
fn run_program(model: NecVx0Model, wait_period: u64) -> (NecVx0, TestBus, Run) {
    let mut cpu = NecVx0::new(model);
    let mut bus = TestBus::new();
    bus.wait_period = wait_period;
    bus.put(DATA_ADDRESS, &[0x78, 0x56, 0x00, 0x00]);
    bus.put(0x21 * 4, &[0x00, 0x02, 0x00, 0x10]);
    // INC DX; IRET
    bus.put(0x10200, &[0x42, 0xCF]);
    bus.put(PROGRAM_ADDRESS, &PROGRAM);
    let queue_length = cpu.queue_capacity();
    load_state(&mut cpu, &bus, 0xF002, queue_length);
    let run = run_until_halt(&mut cpu, &mut bus, 48);
    (cpu, bus, run)
}

/// Asserts the registers and memory after the loaded-state program.
fn assert_program_result(cpu: &NecVx0, bus: &TestBus) {
    assert!(cpu.halted());
    assert_eq!(cpu.instruction_count(), 21);
    assert_registers(
        cpu,
        &[
            (Register::Ax, 0x0023),
            (Register::Bx, 0xD605),
            (Register::Cx, 0x0000),
            (Register::Dx, 0x0001),
            (Register::Sp, 0x0100),
            (Register::Si, 0x0013),
            (Register::Di, 0x0043),
            (Register::Flags, 0xF046),
        ],
    );
    assert_eq!(cpu.next_instruction_pointer(), 0x012F);
    assert_eq!(bus.bytes(DATA_ADDRESS, 4), &[0x78, 0x8A, 0x12, 0x00]);
    assert_eq!(bus.bytes(COPY_ADDRESS, 4), &[0x78, 0x8A, 0x12, 0x00]);
    assert_eq!(
        bus.bytes(STACK_ADDRESS, 8),
        &[0x00, 0x00, 0x2E, 0x01, 0x00, 0x10, 0x46, 0xF0]
    );
}

#[test]
fn program_from_loaded_state_on_the_v30() {
    let (cpu, bus, run) = run_program(NecVx0Model::V30, 0);
    assert_program_result(&cpu, &bus);
    assert_eq!(
        run.instruction_starts,
        [
            0, 4, 20, 48, 52, 65, 69, 80, 90, 94, 99, 104, 107, 109, 143, 147, 151, 175, 181, 223,
            225, 247
        ]
    );
    assert_eq!(cpu.cycle_count(), 248);
    assert_eq!(
        run.trace,
        [
            "007000001B8",
            "00700000000",
            "00700000334",
            "00700000312",
            "11410106103",
            "2041010631E",
            "30710106310",
            "40710106000",
            "11410108000",
            "20410108000",
            "30710108300",
            "40710108000",
            "00700000000",
            "00700000000",
            "11520010000",
            "20520010000",
            "30720010000",
            "40720010000",
            "1141010A000",
            "2041010A000",
            "3071010A101",
            "4071010A306",
            "1141010C311",
            "2041010C000",
            "3071010C300",
            "4071010C000",
            "00700000000",
            "00700000000",
            "11520011000",
            "20520011000",
            "30720011000",
            "40720011000",
            "11520012000",
            "20520012000",
            "30720012000",
            "40720012000",
            "1141010E000",
            "2041010E000",
            "3071010E000",
            "4071010E000",
            "11620011000",
            "20620011000",
            "30720011000",
            "40720011000",
            "11620012000",
            "20620012000",
            "30720012000",
            "40720012000",
        ]
    );
}

#[test]
fn program_from_loaded_state_on_the_v20() {
    let (cpu, bus, run) = run_program(NecVx0Model::V20, 0);
    assert_program_result(&cpu, &bus);
    assert_eq!(
        run.instruction_starts,
        [
            0, 4, 30, 66, 75, 91, 99, 114, 126, 135, 147, 159, 163, 167, 199, 203, 211, 238, 245,
            310, 314, 348
        ]
    );
    assert_eq!(cpu.cycle_count(), 349);
    assert_eq!(
        run.trace,
        [
            "007000001B8",
            "00700000000",
            "11410104334",
            "20410104312",
            "30710104103",
            "40710104000",
            "11410105000",
            "2041010531E",
            "30710105000",
            "40710105000",
            "11410106000",
            "20410106310",
            "30710106000",
            "40710106000",
            "11410107000",
            "20410107000",
            "30710107300",
            "40710107000",
            "00700000000",
            "00700000000",
            "11520010000",
            "20520010000",
            "30720010000",
            "40720010000",
            "11520011000",
            "20520011000",
            "30720011000",
            "40720011000",
            "11410108000",
            "20410108000",
            "30710108101",
            "40710108000",
            "11410109000",
            "20410109306",
            "30710109000",
            "40710109000",
            "1141010A000",
            "2041010A311",
            "3071010A000",
            "4071010A000",
            "1141010B000",
            "2041010B000",
            "3071010B300",
            "4071010B000",
            "00700000000",
            "00700000000",
            "11520011000",
            "20520011000",
        ]
    );
}

#[test]
fn program_with_wait_states() {
    for (model, starts, cycles) in [
        (
            NecVx0Model::V30,
            vec![
                0, 4, 20, 51, 55, 69, 73, 83, 92, 96, 102, 107, 111, 113, 147, 151, 155, 179, 185,
                231, 233, 258,
            ],
            259,
        ),
        (
            NecVx0Model::V20,
            vec![
                0, 4, 32, 72, 82, 100, 109, 123, 137, 151, 165, 178, 183, 187, 223, 228, 237, 264,
                271, 343, 348, 385,
            ],
            386,
        ),
    ] {
        let (cpu, bus, run) = run_program(model, 3);
        assert_program_result(&cpu, &bus);
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
    }
}

/// Runs the stores and LEA forms with displacements on the V30 and pins the EA delay split:
/// the stores use the delay of the operand transfer, LEA keeps the delay of its displacement.
#[test]
fn stores_and_lea_with_displacements_on_the_v30() {
    let mut cpu = NecVx0::new(NecVx0Model::V30);
    let mut bus = TestBus::new();
    bus.put(
        PROGRAM_ADDRESS,
        &[
            0x89, 0x84, 0x34, 0x12, // MOV [SI+1234h],AX
            0x89, 0x44, 0x12, // MOV [SI+12h],AX
            0x8D, 0x84, 0x34, 0x12, // LEA AX,[SI+1234h]
            0x8D, 0x44, 0x12, // LEA AX,[SI+12h]
            0xC7, 0x84, 0x34, 0x12, 0x78, 0x56, // MOV word [SI+1234h],5678h
            0xF4, // HLT
        ],
    );
    let queue_length = cpu.queue_capacity();
    load_state(&mut cpu, &bus, 0xF002, queue_length);
    cpu.set_register(Register::Ax, 0xABCD);
    cpu.set_register(Register::Si, 0x0010);
    let run = run_until_halt(&mut cpu, &mut bus, 0);

    assert_eq!(run.instruction_starts, [0, 13, 25, 30, 36, 53]);
    assert_eq!(bus.bytes(0x21244, 2), &[0x78, 0x56]);
    assert_eq!(bus.bytes(0x20022, 2), &[0xCD, 0xAB]);
    assert_eq!(cpu.register(Register::Ax), 0x0022);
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
            NecVx0Model::V30,
            vec![5, 8, 11, 14, 17, 20, 23, 26, 29, 87, 89],
            vec![39, 46],
            90,
            0x0109u16,
        ),
        (
            NecVx0Model::V20,
            vec![5, 9, 13, 17, 21, 25, 29, 106, 110],
            vec![39, 43],
            111,
            0x0107,
        ),
    ] {
        let mut cpu = NecVx0::new(model);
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
        assert_eq!(cpu.next_instruction_pointer(), 0x0302);
        let [low, high] = return_ip.to_le_bytes();
        assert_eq!(
            bus.bytes(STACK_ADDRESS, 8),
            &[0x00, 0x00, low, high, 0x00, 0x10, 0x02, 0xF2]
        );
    }
}

#[test]
fn halt_wakes_on_a_hardware_interrupt() {
    for (model, first_halt, starts, acknowledge, cycles) in [
        (NecVx0Model::V30, 7, vec![55, 57], vec![69, 76], 120),
        (NecVx0Model::V20, 9, vec![74, 78], vec![69, 73], 141),
    ] {
        let mut cpu = NecVx0::new(model);
        let mut bus = interrupt_bus(60);
        // STI; HLT
        bus.put(PROGRAM_ADDRESS, &[0xFB, 0xF4]);
        load_state(&mut cpu, &bus, 0xF002, 0);

        let mut halted_at = None;
        for clock in 0..CLOCK_LIMIT {
            cpu.clock(&mut bus);
            if cpu.halted() {
                halted_at = Some(clock);
                break;
            }
        }
        assert_eq!(halted_at, Some(first_halt), "{model:?}");
        for _ in 0..200 {
            if !cpu.halted() {
                break;
            }
            cpu.clock(&mut bus);
        }
        assert_eq!(cpu.cycle_count(), 62, "{model:?}");
        let run = run_until_halt(&mut cpu, &mut bus, 0);

        assert!(cpu.halted());
        assert_eq!(run.instruction_starts, starts, "{model:?}");
        assert_eq!(bus.acknowledge_cycles, acknowledge, "{model:?}");
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_eq!(cpu.instruction_count(), 4, "{model:?}");
        assert_registers(&cpu, &[(Register::Dx, 0x0001), (Register::Sp, 0x00FA)]);
    }
}

#[test]
fn emulation_mode_round_trip() {
    for (model, starts, cycles) in [
        (NecVx0Model::V30, vec![5, 50, 54, 58, 61, 86], 87),
        (NecVx0Model::V20, vec![5, 74, 82, 90, 94, 132], 133),
    ] {
        let mut cpu = NecVx0::new(model);
        let mut bus = TestBus::new();
        // BRKEM 40h; HLT
        bus.put(PROGRAM_ADDRESS, &[0x0F, 0xFF, 0x40, 0xF4]);
        bus.put(0x40 * 4, &[0x00, 0x04, 0x00, 0x10]);
        // 8080 code: MVI A,12h; MVI B,34h; ADD B; RETEM
        bus.put(0x10400, &[0x3E, 0x12, 0x06, 0x34, 0x80, 0xED, 0xFD]);
        load_state(&mut cpu, &bus, 0xF002, 0);

        let mut instruction_starts = Vec::new();
        let mut native_at_starts = Vec::new();
        for clock in 0..CLOCK_LIMIT {
            if cpu.halted() {
                break;
            }
            cpu.clock(&mut bus);
            if cpu.queue_status() == QueueReadState::FirstByte {
                instruction_starts.push(clock);
                native_at_starts.push(cpu.native_mode());
            }
        }

        assert!(cpu.halted());
        assert_eq!(instruction_starts, starts, "{model:?}");
        assert_eq!(
            native_at_starts,
            [true, false, false, false, false, true],
            "{model:?}"
        );
        assert_eq!(cpu.cycle_count(), cycles, "{model:?}");
        assert_eq!(cpu.instruction_count(), 6, "{model:?}");
        assert_registers(
            &cpu,
            &[
                (Register::Ax, 0x0046),
                (Register::Cx, 0x3400),
                (Register::Sp, 0x0100),
                (Register::Flags, 0xF002),
            ],
        );
        assert_eq!(cpu.next_instruction_pointer(), 0x0104);
        assert_eq!(
            bus.bytes(STACK_ADDRESS, 8),
            &[0x00, 0x00, 0x03, 0x01, 0x00, 0x10, 0x02, 0xF0]
        );
    }
}

#[test]
fn single_instruction_stops_at_the_next_first_byte() {
    for (model, next_first_byte) in [(NecVx0Model::V30, 32), (NecVx0Model::V20, 32)] {
        let mut cpu = NecVx0::new_single_instruction(model);
        let mut bus = TestBus::new();
        // ADD [BX+SI+10h],AX; NOP
        bus.put(
            PROGRAM_ADDRESS,
            &[0x01, 0x40, 0x10, 0x90, 0x90, 0x90, 0x90, 0x90],
        );
        bus.put(DATA_ADDRESS + 7, &[0x22, 0x33]);
        load_state(&mut cpu, &bus, 0xF002, 2);
        cpu.set_register(Register::Ax, 0x1111);
        cpu.set_register(Register::Bx, 0x0003);
        cpu.set_register(Register::Si, 0x0004);

        let mut first_bytes = Vec::new();
        let mut clocks = 0;
        while clocks < CLOCK_LIMIT && !cpu.single_instruction_done() {
            cpu.clock(&mut bus);
            if cpu.queue_status() == QueueReadState::FirstByte {
                first_bytes.push(clocks);
            }
            clocks += 1;
        }

        assert_eq!(clocks, next_first_byte + 1, "{model:?}");
        assert_eq!(first_bytes, [0, next_first_byte], "{model:?}");
        assert_eq!(cpu.instruction_count(), 1, "{model:?}");
        assert_eq!(cpu.current_instruction_pointer(), 0x0103, "{model:?}");
        assert_eq!(bus.bytes(DATA_ADDRESS + 7, 2), &[0x33, 0x44], "{model:?}");
        cpu.clock(&mut bus);
        assert_eq!(cpu.cycle_count(), next_first_byte + 2, "{model:?}");
        assert_eq!(cpu.next_instruction_pointer(), 0x0103, "{model:?}");
    }
}
