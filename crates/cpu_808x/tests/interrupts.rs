//! Interrupt, halt and flag write timing of the 8088 and 8086 core at the pins.

use cpu_808x::{BusStatus, Host, Intel808x, Intel808xModel, QueueReadState, Register, TState};

/// Models under test.
const MODELS: [Intel808xModel; 2] = [Intel808xModel::I8088, Intel808xModel::I8086];
/// Code segment of the test programs. The programs start at offset 0.
const CODE_SEGMENT: u16 = 0x1000;
/// Stack segment of the test programs.
const STACK_SEGMENT: u16 = 0x2000;
/// Initial stack pointer.
const STACK_POINTER: u16 = 0x0100;
/// Segment of the interrupt handlers.
const HANDLER_SEGMENT: u16 = 0x3000;
/// Vector of the maskable interrupt.
const IRQ_VECTOR: u8 = 0x20;
/// Vector of the single step trap.
const TRAP_VECTOR: u8 = 1;
/// Vector of the NMI.
const NMI_VECTOR: u8 = 2;
/// Clock limit of a run.
const CLOCK_LIMIT: u32 = 2_000;
/// FLAGS without any settable flag.
const FLAGS_CLEAR: u16 = 0xF002;
/// Interrupt enable flag.
const FLAG_INTERRUPT: u16 = 0x0200;
/// Trap flag.
const FLAG_TRAP: u16 = 0x0100;
/// Opcode of HLT.
const HLT: u8 = 0xF4;

/// Flat 1 MiB memory without wait states and with an INTR line.
struct PinHost {
    /// Memory.
    memory: Vec<u8>,
    /// Address of the current bus cycle.
    address: usize,
    /// Bus status of the current bus cycle.
    status: BusStatus,
    /// Width of the current bus cycle in bytes.
    width: usize,
    /// Level of the INTR input.
    interrupt_line: bool,
    /// Number of interrupt acknowledge cycles.
    acknowledges: u32,
}

impl PinHost {
    /// Creates a host with `program` at the start of the code segment and handlers that halt.
    fn new(program: &[u8]) -> Self {
        let mut host = Self {
            memory: vec![0; 1 << 20],
            address: 0,
            status: BusStatus::Passive,
            width: 1,
            interrupt_line: false,
            acknowledges: 0,
        };
        host.put(CODE_SEGMENT, 0, program);
        host.put(HANDLER_SEGMENT, 0, &[HLT]);
        for vector in [TRAP_VECTOR, NMI_VECTOR, IRQ_VECTOR] {
            host.put(0, u16::from(vector) * 4 + 2, &HANDLER_SEGMENT.to_le_bytes());
        }
        host
    }

    /// Writes `bytes` to memory at `segment:offset`.
    fn put(&mut self, segment: u16, offset: u16, bytes: &[u8]) {
        let address = usize::from(segment) * 16 + usize::from(offset);
        self.memory[address..address + bytes.len()].copy_from_slice(bytes);
    }

    /// Returns the word on the top of the stack of `cpu`.
    fn stack_top(&self, cpu: &Intel808x) -> u16 {
        let address = usize::from(STACK_SEGMENT) * 16 + usize::from(cpu.register(Register::Sp));
        u16::from_le_bytes([self.memory[address], self.memory[address + 1]])
    }
}

impl Host for PinHost {
    fn ready(&mut self) -> bool {
        true
    }

    fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        self.address = address as usize;
        self.status = status;
        self.width = usize::from(width);
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self) -> u16 {
        if self.status == BusStatus::InterruptAcknowledge {
            self.acknowledges += 1;
            return u16::from(IRQ_VECTOR);
        }
        let mut bytes = [0; 2];
        bytes[..self.width].copy_from_slice(&self.memory[self.address..self.address + self.width]);
        u16::from_le_bytes(bytes)
    }

    fn write(&mut self, value: u16) {
        self.memory[self.address..self.address + self.width]
            .copy_from_slice(&value.to_le_bytes()[..self.width]);
    }

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        self.interrupt_line
    }

    fn tick(&mut self) {}
}

/// Creates a core at the start of the code segment with `flags` and `queue` in the prefetch
/// queue, and a host with `program`.
fn setup(model: Intel808xModel, program: &[u8], queue: &[u8], flags: u16) -> (Intel808x, PinHost) {
    let mut cpu = Intel808x::new(model);
    cpu.set_register(Register::Cs, CODE_SEGMENT);
    cpu.set_register(Register::Ss, STACK_SEGMENT);
    cpu.set_register(Register::Sp, STACK_POINTER);
    cpu.set_register(Register::Flags, flags);
    cpu.set_prefetch_queue(queue);
    (cpu, PinHost::new(program))
}

/// Clocks the CPU until `done` holds after a clock. Fails after `CLOCK_LIMIT` clocks.
fn run_until(cpu: &mut Intel808x, host: &mut PinHost, done: impl Fn(&Intel808x) -> bool) {
    for _ in 0..CLOCK_LIMIT {
        cpu.clock(host);
        if done(cpu) {
            return;
        }
    }
    panic!("no end within {CLOCK_LIMIT} clocks");
}

/// Clocks the CPU until it halts.
fn run_to_halt(cpu: &mut Intel808x, host: &mut PinHost) {
    run_until(cpu, host, Intel808x::halted);
}

#[test]
fn halt_and_wake_of_the_8088_match_the_hardware_capture() {
    for (queue, halt_after_opcode, first_acknowledge) in [
        ([HLT, 0xEB, 0x00, 0xCD], 7, 6),
        ([0x90, HLT, 0xEB, 0x00], 4, 7),
    ] {
        let (mut cpu, mut host) = setup(
            Intel808xModel::I8088,
            &queue,
            &queue,
            FLAGS_CLEAR | FLAG_INTERRUPT,
        );
        let mut opcode_clock = None;
        let mut halt_clock = None;
        for clock in 0..80 {
            let pins = cpu.clock_with_cycles(&mut host);
            if pins.queue_status() == QueueReadState::FirstByte && pins.queue_byte == HLT {
                opcode_clock = Some(clock);
            }
            if halt_clock.is_some() {
                assert_eq!(pins.t_state, TState::TIdle, "{queue:02X?} clock {clock}");
            } else if pins.status == BusStatus::Halt {
                assert_eq!((pins.t_state, pins.ale), (TState::T1, true), "{queue:02X?}");
                halt_clock = Some(clock);
            }
        }
        let latency = halt_clock.unwrap() - opcode_clock.unwrap();
        assert_eq!(latency, halt_after_opcode, "{queue:02X?}");

        let mut acknowledge_clocks = Vec::new();
        for clock in 1..=first_acknowledge + 4 {
            host.interrupt_line = clock == 1;
            let pins = cpu.clock_with_cycles(&mut host);
            if pins.ale {
                assert_eq!(pins.status, BusStatus::InterruptAcknowledge, "{queue:02X?}");
                acknowledge_clocks.push(clock);
            }
        }
        assert_eq!(
            acknowledge_clocks,
            [first_acknowledge, first_acknowledge + 4],
            "{queue:02X?}"
        );
    }
}

#[test]
fn nmi_needs_two_high_samples_and_triggers_once() {
    for model in MODELS {
        let (mut cpu, mut host) = setup(model, &[HLT, 0x40, HLT], &[], FLAGS_CLEAR);
        // INC BX; IRET
        host.put(HANDLER_SEGMENT, 0, &[0x43, 0xCF]);
        run_to_halt(&mut cpu, &mut host);
        cpu.set_nmi_line(true);
        cpu.clock(&mut host);
        cpu.set_nmi_line(false);
        for _ in 0..100 {
            cpu.clock(&mut host);
        }
        assert!(
            cpu.halted(),
            "{model:?}: a pulse of one clock wakes nothing"
        );
        assert_eq!(cpu.register(Register::Bx), 0, "{model:?}");

        cpu.set_nmi_line(true);
        for _ in 0..1_000 {
            cpu.clock(&mut host);
        }
        assert!(cpu.halted(), "{model:?}");
        assert_eq!(cpu.register(Register::Bx), 1, "{model:?}: one NMI");
        assert_eq!(cpu.register(Register::Ax), 1, "{model:?}");
        assert_eq!(host.acknowledges, 0, "{model:?}");
    }
}

#[test]
fn cli_blocks_an_interrupt_from_its_decode_on() {
    for model in MODELS {
        // CLI; INC BX; STI; INC CX; HLT
        let (mut cpu, mut host) = setup(
            model,
            &[0xFA, 0x43, 0xFB, 0x41, HLT],
            &[],
            FLAGS_CLEAR | FLAG_INTERRUPT,
        );
        run_until(&mut cpu, &mut host, |cpu| cpu.instruction_count() != 0);
        host.interrupt_line = true;
        run_to_halt(&mut cpu, &mut host);
        assert_eq!(cpu.register(Register::Cs), HANDLER_SEGMENT, "{model:?}");
        assert_eq!(host.stack_top(&cpu), 4, "{model:?}: return after INC CX");
    }
}

#[test]
fn segment_loads_hold_off_the_trap_for_one_instruction() {
    for model in MODELS {
        // MOV DS,AX and POP ES, each before INC BX; INC BX; HLT.
        for program in [&[0x8E, 0xD8, 0x43, 0x43, HLT][..], &[0x07, 0x43, 0x43, HLT]] {
            let (mut cpu, mut host) = setup(model, program, &[], FLAGS_CLEAR | FLAG_TRAP);
            run_to_halt(&mut cpu, &mut host);
            let context = format!("{model:?} {program:02X?}");
            assert_eq!(cpu.register(Register::Cs), HANDLER_SEGMENT, "{context}");
            assert_eq!(cpu.register(Register::Bx), 1, "{context}");
        }
    }
}

#[test]
fn flag_writes_of_overlapping_instructions_keep_their_order() {
    for model in MODELS {
        // POPF; CMC; PUSHF; HLT
        let program = [0x9D, 0xF5, 0x9C, HLT];
        let (mut cpu, mut host) = setup(model, &program, &program, FLAGS_CLEAR);
        host.put(STACK_SEGMENT, STACK_POINTER, &0xFED7u16.to_le_bytes());
        run_to_halt(&mut cpu, &mut host);
        assert_eq!(host.stack_top(&cpu), 0xFED6, "{model:?}");

        // POPF; RETF; HLT
        let program = [0x9D, 0xCB, HLT];
        let (mut cpu, mut host) = setup(model, &program, &program, FLAGS_CLEAR);
        host.put(STACK_SEGMENT, STACK_POINTER, &[0xD7, 0xF8, 2, 0, 0, 0x10]);
        run_to_halt(&mut cpu, &mut host);
        assert_eq!(cpu.register(Register::Flags), 0xF8D7, "{model:?}");
        assert_eq!(cpu.register(Register::Sp), STACK_POINTER + 6, "{model:?}");

        // ADD AL,1; ADC AL,0; HLT
        let program = [0x04, 1, 0x14, 0];
        let (mut cpu, mut host) = setup(model, &[0x04, 1, 0x14, 0, HLT], &program, FLAGS_CLEAR);
        cpu.set_register(Register::Ax, 0x00FF);
        run_to_halt(&mut cpu, &mut host);
        assert_eq!(cpu.register(Register::Ax), 1, "{model:?}");
    }
}
