//! Tests of the AMD-98 sound board behind the ports of the PC-98 bus.

use common::{
    AutomatedMachine, Bus, CpuMode, MachineModel, NoTrace, RunRequest, RunTarget, StopReason,
    tracing::ApplicationTraceSink,
};
use machine_98::Pc9801Bus;

const OUTPUT_SAMPLE_RATE: u32 = 48_000;

const PSG1_ADDRESS: u16 = 0x00D8;
const PSG2_ADDRESS: u16 = 0x00D9;
const PSG1_DATA: u16 = 0x00DA;
const PSG2_DATA: u16 = 0x00DB;
const TIMER_COUNTER: u16 = 0x00DC;
const TIMER_CONTROL: u16 = 0x00DE;
const BOARD_ID: u16 = 0x00F0;

const MOUSE_PPI_CONTROL: u16 = 0x7FDF;
/// Bit set command for port C bit 4 (INT#) of the mouse PPI.
const MOUSE_TIMER_STOP: u8 = 0x09;

const BOARD_PORTS: &[u16] = &[
    PSG1_ADDRESS,
    PSG2_ADDRESS,
    PSG1_DATA,
    PSG2_DATA,
    TIMER_COUNTER,
    TIMER_CONTROL,
];

const TIMER_CLOCK_HZ: u64 = 2_000_000;
/// Timer count of 10 ms.
const TIMER_COUNT: u16 = 20_000;
/// Interrupt vector of IRQ 13 (INT6).
const BOARD_INTERRUPT_VECTOR: u8 = 0x15;

/// Tone period of 1 kHz at the PSG clock of 2 MHz.
const TONE_PERIOD: u8 = 125;

fn setup_amd98_bus(model: MachineModel) -> Pc9801Bus<NoTrace> {
    let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, OUTPUT_SAMPLE_RATE);
    bus.install_soundboard_amd98();
    bus
}

fn write_psg1(bus: &mut impl Bus, register: u8, value: u8) {
    bus.io_write_byte(PSG1_ADDRESS, register);
    bus.io_write_byte(PSG1_DATA, value);
}

fn write_psg2(bus: &mut impl Bus, register: u8, value: u8) {
    bus.io_write_byte(PSG2_ADDRESS, register);
    bus.io_write_byte(PSG2_DATA, value);
}

/// Writes a register of the third PSG through the parallel ports of the other two.
fn write_psg3(bus: &mut impl Bus, register: u8, value: u8) {
    for (data, strobe) in [(register, 0x43), (value, 0x41)] {
        write_psg1(bus, 15, data);
        for control in [0x40, strobe, 0x40] {
            write_psg2(bus, 15, control);
        }
    }
}

/// Programs timer counter 2 as a rate generator with a period of 10 ms.
fn start_timer(bus: &mut impl Bus) {
    bus.io_write_byte(TIMER_CONTROL, 0xB4);
    bus.io_write_byte(TIMER_COUNTER, TIMER_COUNT as u8);
    bus.io_write_byte(TIMER_COUNTER, (TIMER_COUNT >> 8) as u8);
}

/// Stops the mouse timer, which shares IRQ 13. Initializes both interrupt controllers
/// and unmasks the line of the board.
fn unmask_board_interrupt(bus: &mut impl Bus) {
    for (port, value) in [
        (MOUSE_PPI_CONTROL, MOUSE_TIMER_STOP),
        (0x00, 0x11),
        (0x02, 0x08),
        (0x02, 0x80),
        (0x02, 0x1D),
        (0x08, 0x11),
        (0x0A, 0x10),
        (0x0A, 0x07),
        (0x0A, 0x09),
        (0x02, 0x7F),
        (0x0A, 0xDF),
    ] {
        bus.io_write_byte(port, value);
    }
}

/// Returns 100 ms of stereo audio.
fn render(bus: &mut Pc9801Bus<NoTrace>) -> Vec<[f32; 2]> {
    let mut output = vec![0.0; OUTPUT_SAMPLE_RATE as usize / 10 * 2];
    bus.set_current_cycle(bus.current_cycle() + u64::from(bus.cpu_clock_hz()) / 10);
    bus.generate_audio_samples(1.0, &mut output);
    output.as_chunks::<2>().0.to_vec()
}

/// Counts the rising steps of one side of the audio through the middle of a square wave.
fn rising_edges(audio: &[[f32; 2]], side: usize) -> usize {
    const MIDDLE_LEVEL: f32 = 1.0 / 12.0;
    audio
        .windows(2)
        .filter(|pair| pair[0][side] < MIDDLE_LEVEL && pair[1][side] >= MIDDLE_LEVEL)
        .count()
}

#[test]
fn board_id_appears_at_port_f0_without_a_system_status_port() {
    for model in [MachineModel::PC9801F, MachineModel::PC9801VM] {
        assert_eq!(setup_amd98_bus(model).io_read_byte(BOARD_ID), 0x18);

        let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, OUTPUT_SAMPLE_RATE);
        assert_eq!(bus.io_read_byte(BOARD_ID), 0xFF);
        for port in BOARD_PORTS {
            bus.io_write_byte(*port, 0x00);
            assert_eq!(bus.io_read_byte(*port), 0xFF, "port {port:#06X}");
        }
    }
}

#[test]
fn system_status_port_keeps_its_value_with_the_board() {
    let mut bus = setup_amd98_bus(MachineModel::PC9801RA);
    assert_eq!(bus.io_read_byte(BOARD_ID), 0x00);
}

#[test]
fn psg_registers_are_reached_by_byte_and_word_accesses() {
    let mut bus = setup_amd98_bus(MachineModel::PC9801VM);
    write_psg1(&mut bus, 0, 0x12);
    write_psg2(&mut bus, 0, 0x34);
    assert_eq!(bus.io_read_byte(PSG1_DATA), 0x12);
    assert_eq!(bus.io_read_byte(PSG2_DATA), 0x34);
    assert_eq!(bus.io_read_word(PSG1_DATA), 0x3412);

    bus.io_write_word(PSG1_ADDRESS, 0x0200);
    bus.io_write_word(PSG1_DATA, 0x7856);
    assert_eq!(bus.io_read_byte(PSG1_DATA), 0x56);
    assert_eq!(bus.io_read_byte(PSG2_DATA), 0x78);
    assert_eq!(bus.io_read_byte(PSG1_ADDRESS), 0xFF);
    assert_eq!(bus.io_read_byte(TIMER_CONTROL), 0xFF);
}

#[test]
fn tone_of_the_first_psg_plays_on_the_left() {
    let mut bus = setup_amd98_bus(MachineModel::PC9801F);
    write_psg1(&mut bus, 0, TONE_PERIOD);
    write_psg1(&mut bus, 7, 0xBE);
    write_psg1(&mut bus, 8, 0x0F);

    let audio = render(&mut bus);
    assert!((99..=101).contains(&rising_edges(&audio, 0)));
    assert_eq!(rising_edges(&audio, 1), 0);
}

#[test]
fn register_write_steps_at_its_exact_cycle() {
    // The common delay of the mixer in frames.
    const DELAY: f64 = 47.0;
    const CHANNEL_LEVEL: f64 = 1.0 / 6.0;
    for cycle in [1_001u64, 77_777] {
        let mut bus = setup_amd98_bus(MachineModel::PC9801VM);
        bus.set_current_cycle(cycle);
        write_psg1(&mut bus, 7, 0xBF);
        write_psg1(&mut bus, 8, 0x0F);
        let missing: f64 = render(&mut bus)
            .iter()
            .map(|frame| 1.0 - f64::from(frame[0]) / CHANNEL_LEVEL)
            .sum();
        let expected = cycle as f64 * f64::from(OUTPUT_SAMPLE_RATE) / f64::from(bus.cpu_clock_hz());
        let error = missing - 0.5 - DELAY - expected;
        assert!(error.abs() < 1e-3, "{error} frames");
    }
}

#[test]
fn third_psg_plays_through_the_parallel_ports() {
    let mut bus = setup_amd98_bus(MachineModel::PC9801VM);
    write_psg1(&mut bus, 7, 0xBF);
    write_psg2(&mut bus, 7, 0xBF);
    write_psg3(&mut bus, 7, 0xFB);
    write_psg3(&mut bus, 4, TONE_PERIOD);
    write_psg3(&mut bus, 10, 0x0F);

    let audio = render(&mut bus);
    assert_eq!(rising_edges(&audio, 0), 0);
    assert!((99..=101).contains(&rising_edges(&audio, 1)));
}

#[test]
fn timer_raises_irq_13_once_per_period() {
    for model in [
        MachineModel::PC9801F,
        MachineModel::PC9801VM,
        MachineModel::PC9801RA,
    ] {
        let mut bus = setup_amd98_bus(model);
        unmask_board_interrupt(&mut bus);
        start_timer(&mut bus);

        let period = u64::from(TIMER_COUNT) * u64::from(bus.cpu_clock_hz()) / TIMER_CLOCK_HZ;
        for interrupt in 1..=3 {
            bus.set_current_cycle(period * interrupt - 1);
            assert!(!bus.has_irq(), "{model}");
            bus.set_current_cycle(period * interrupt);
            assert!(bus.has_irq(), "{model}");
            assert_eq!(bus.acknowledge_irq(), BOARD_INTERRUPT_VECTOR);
            bus.io_write_byte(0x08, 0x20);
            bus.io_write_byte(0x00, 0x20);
        }

        bus.io_write_byte(TIMER_CONTROL, 0xB4);
        bus.set_current_cycle(period * 5);
        assert!(!bus.has_irq(), "{model}");
    }
}

/// Builds a PC-9801VM that plays a tone while the timer of the board runs.
fn build_machine(with_board: bool) -> Box<dyn AutomatedMachine> {
    let model = MachineModel::PC9801VM;
    let mut bus = Pc9801Bus::new_with_trace_sink(
        model,
        CpuMode::High,
        OUTPUT_SAMPLE_RATE,
        ApplicationTraceSink::default(),
    );
    if with_board {
        bus.install_soundboard_amd98();
        write_psg1(&mut bus, 0, TONE_PERIOD);
        write_psg1(&mut bus, 7, 0xBE);
        write_psg1(&mut bus, 8, 0x0F);
        start_timer(&mut bus);
    }
    machine_98::build_automated_machine(model, bus)
}

fn run_frames(machine: &mut dyn AutomatedMachine, frames: u64) {
    let outcome = machine.run_automation(RunRequest {
        target: RunTarget::Frames(frames),
        max_ticks: 50_000_000,
        audio_drain_interval_ticks: 1_000_000,
    });
    assert_eq!(outcome.stop_reason, StopReason::TargetReached);
}

#[test]
fn saved_state_restores_and_replays_exactly() {
    let mut machine = build_machine(true);
    run_frames(machine.as_mut(), 3);
    let snapshot = machine.capture_state().expect("capture succeeds");
    run_frames(machine.as_mut(), 5);
    let expected = machine.capture_state().expect("capture succeeds");

    machine
        .restore_state(&snapshot)
        .expect("the state of the same machine restores");
    run_frames(machine.as_mut(), 5);
    let actual = machine.capture_state().expect("capture succeeds");
    assert!(actual.payload() == expected.payload());

    assert!(build_machine(false).restore_state(&snapshot).is_err());
}
