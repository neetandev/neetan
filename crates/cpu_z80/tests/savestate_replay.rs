use common::{Bus, CpuZ80};
use cpu_z80::Z80;
use save_state::{RuntimeState, decode_runtime_state, encode_runtime_state};

#[derive(Debug, Clone, PartialEq, Eq)]
enum BusEvent {
    Read(u32, u8),
    Write(u32, u8),
    Opcode(u32, u8),
    Irq,
    Nmi,
}

#[derive(Clone)]
struct TraceBus {
    memory: Vec<u8>,
    events: Vec<BusEvent>,
    current_cycle: u64,
    irq: bool,
    nmi: bool,
    irq_vector: u8,
}

impl TraceBus {
    fn new() -> Self {
        Self {
            memory: vec![0; 0x10_0000],
            events: Vec::new(),
            current_cycle: 0,
            irq: false,
            nmi: false,
            irq_vector: 0xFF,
        }
    }

    fn set_bytes(&mut self, address: u32, bytes: &[u8]) {
        let start = address as usize;
        self.memory[start..start + bytes.len()].copy_from_slice(bytes);
    }

    fn clear_events(&mut self) {
        self.events.clear();
    }
}

impl Bus for TraceBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        let address = address & 0x000F_FFFF;
        let value = self.memory[address as usize];
        self.events.push(BusEvent::Read(address, value));
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let address = address & 0x000F_FFFF;
        self.memory[address as usize] = value;
        self.events.push(BusEvent::Write(address, value));
    }

    fn io_read_byte(&mut self, _port: u16) -> u8 {
        0xFF
    }

    fn io_write_byte(&mut self, _port: u16, _value: u8) {}

    fn has_irq(&self) -> bool {
        self.irq
    }

    fn acknowledge_irq(&mut self) -> u8 {
        self.events.push(BusEvent::Irq);
        self.irq = false;
        self.irq_vector
    }

    fn has_nmi(&self) -> bool {
        self.nmi
    }

    fn acknowledge_nmi(&mut self) {
        self.events.push(BusEvent::Nmi);
        self.nmi = false;
    }

    fn current_cycle(&self) -> u64 {
        self.current_cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.current_cycle = cycle;
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let address = address & 0x000F_FFFF;
        let value = self.memory[address as usize];
        self.events.push(BusEvent::Opcode(address, value));
        value
    }
}

fn codec_round_trip<State: RuntimeState>(state: &State) -> State {
    let encoded = encode_runtime_state(state);
    decode_runtime_state(&encoded, 4096).unwrap()
}

fn replay_z80(source: &Z80, source_bus: &TraceBus, operation: impl Fn(&mut Z80, &mut TraceBus)) {
    let state = codec_round_trip(&source.capture_state());
    let mut restored = Z80::new(source.clock_hz());
    restored.restore_state(state).unwrap();

    let mut uninterrupted = Z80::new(source.clock_hz());
    uninterrupted.load_state(&source.capture_state());
    let mut uninterrupted_bus = source_bus.clone();
    let mut restored_bus = source_bus.clone();
    uninterrupted_bus.clear_events();
    restored_bus.clear_events();

    operation(&mut uninterrupted, &mut uninterrupted_bus);
    operation(&mut restored, &mut restored_bus);

    assert_eq!(restored.capture_state(), uninterrupted.capture_state());
    assert_eq!(restored_bus.events, uninterrupted_bus.events);
    assert_eq!(restored_bus.memory, uninterrupted_bus.memory);
    assert_eq!(restored_bus.current_cycle, uninterrupted_bus.current_cycle);
    assert_eq!(restored_bus.irq, uninterrupted_bus.irq);
    assert_eq!(restored_bus.nmi, uninterrupted_bus.nmi);
}

#[test]
fn z80_replays_halt_with_pending_nmi() {
    let mut cpu = Z80::default();
    let mut bus = TraceBus::new();
    cpu.state.pc = 0x1000;
    cpu.state.sp = 0x9000;
    bus.set_bytes(0x1000, &[0x76]);
    bus.set_bytes(0x0066, &[0x00]);

    assert_eq!(cpu.run_for(4, &mut bus), 4);
    assert!(cpu.state.halted);
    bus.nmi = true;

    replay_z80(&cpu, &bus, |replayed, replayed_bus| {
        replayed.run_for(1, replayed_bus);
        assert!(replayed_bus.events.contains(&BusEvent::Nmi));
    });
}

#[test]
fn z80_replays_ei_interrupt_deferral() {
    let mut cpu = Z80::default();
    let mut bus = TraceBus::new();
    cpu.state.pc = 0x1000;
    cpu.state.sp = 0x9000;
    cpu.state.im = 1;
    bus.set_bytes(0x1000, &[0xFB, 0x00, 0x00]);
    bus.set_bytes(0x0038, &[0x00]);
    bus.irq = true;

    cpu.run_for(1, &mut bus);
    assert_eq!(cpu.state.ei, 1);
    assert_eq!(cpu.state.pending_irq, 1);

    replay_z80(&cpu, &bus, |replayed, replayed_bus| {
        replayed.run_for(4, replayed_bus);
        assert_eq!(replayed.state.pc, 0x1002);
        assert!(!replayed_bus.events.contains(&BusEvent::Irq));
        replayed.run_for(1, replayed_bus);
        assert!(replayed_bus.events.contains(&BusEvent::Irq));
    });
}

#[test]
fn z80_replays_repeating_ldir() {
    let mut cpu = Z80::default();
    let mut bus = TraceBus::new();
    cpu.state.pc = 0x1000;
    cpu.state.set_bc(2);
    cpu.state.set_hl(0x2000);
    cpu.state.set_de(0x3000);
    bus.set_bytes(0x1000, &[0xED, 0xB0]);
    bus.set_bytes(0x2000, &[0x41, 0x42]);

    cpu.run_for(1, &mut bus);
    assert_eq!(cpu.state.bc(), 1);
    assert_eq!(cpu.state.pc, 0x1000);

    replay_z80(&cpu, &bus, |replayed, replayed_bus| {
        replayed.run_for(1, replayed_bus);
        assert_eq!(replayed.state.bc(), 0);
        assert_eq!(replayed_bus.memory[0x3001], 0x42);
    });
}

#[test]
fn z80_rejects_invalid_state_transactionally() {
    let mut cpu = Z80::default();
    cpu.state.pc = 0x1234;
    let before = cpu.capture_state();
    let mut invalid = before.clone();
    invalid.im = 3;

    assert!(cpu.restore_state(invalid).is_err());
    assert_eq!(cpu.capture_state(), before);
}
