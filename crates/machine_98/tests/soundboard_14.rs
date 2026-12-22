use common::{
    AutomatedMachine, Bus, CpuMode, MachineModel, NoTrace, RunRequest, RunTarget, StopReason,
    TraceSink, tracing::ApplicationTraceSink,
};
use machine_98::Pc9801Bus;

const OUTPUT_SAMPLE_RATE: u32 = 48_000;

const PPI_PORT_A: u16 = 0x0088;
const PPI_PORT_B: u16 = 0x008A;
const PPI_PORT_C: u16 = 0x008C;
const PPI_MODE: u16 = 0x008E;
const ENABLE_MASK: u16 = 0x0188;
const ENABLE_MASK_MIRROR: u16 = 0x018A;
const PIT_COUNTER: u16 = 0x018C;
const PIT_CONTROL: u16 = 0x018E;

const ALL_PORTS: &[u16] = &[
    PPI_PORT_A,
    PPI_PORT_B,
    PPI_PORT_C,
    PPI_MODE,
    ENABLE_MASK,
    ENABLE_MASK_MIRROR,
    PIT_COUNTER,
    PIT_CONTROL,
];

fn setup_14_bus(model: MachineModel) -> Pc9801Bus<NoTrace> {
    let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, OUTPUT_SAMPLE_RATE);
    bus.install_soundboard_14();
    bus
}

/// Wait states of an I/O cycle of 450 ns, as measured on a PC-9801VM2, on a CPU whose data
/// clock follows T1 by one bus clock. The 486DX2 of the PC-9821AP runs two CPU clocks in one
/// bus clock.
fn expected_wait(model: MachineModel) -> i64 {
    let cpu_clocks_per_bus_clock = match model {
        MachineModel::PC9821AP => 2,
        MachineModel::PC9801F
        | MachineModel::PC9801VM
        | MachineModel::PC9801VX
        | MachineModel::PC9801RS
        | MachineModel::PC9801RA
        | MachineModel::PC9821AS => 1,
    };
    (u64::from(model.cpu_clock_hz(CpuMode::High)) * 45).div_ceil(100_000_000) as i64
        - cpu_clocks_per_bus_clock
}

#[test]
fn soundboard_14_io_wait_read_20mhz() {
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);
    for port in ALL_PORTS {
        let _ = bus.io_read_byte(*port);
        assert_eq!(bus.drain_wait_cycles(), expected, "read port {port:#06X}");
    }
}

#[test]
fn soundboard_14_io_wait_read_66mhz() {
    let mut bus = setup_14_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);
    for port in ALL_PORTS {
        let _ = bus.io_read_byte(*port);
        assert_eq!(bus.drain_wait_cycles(), expected, "read port {port:#06X}");
    }
}

#[test]
fn soundboard_14_io_wait_write_20mhz() {
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);
    for port in ALL_PORTS {
        bus.io_write_byte(*port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "write port {port:#06X}");
    }
}

#[test]
fn soundboard_14_io_wait_write_66mhz() {
    let mut bus = setup_14_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);
    for port in ALL_PORTS {
        bus.io_write_byte(*port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "write port {port:#06X}");
    }
}

#[test]
fn soundboard_14_read_dip_switch_returns_0x08() {
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    bus.drain_wait_cycles();
    assert_eq!(bus.io_read_byte(PPI_MODE), 0x08);
}

#[test]
fn soundboard_14_read_strap_returns_0x80() {
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    bus.drain_wait_cycles();
    assert_eq!(bus.io_read_byte(PIT_CONTROL), 0x80);
}

#[test]
fn soundboard_14_enable_mask_round_trips() {
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    bus.io_write_byte(ENABLE_MASK, 0x5A);
    bus.drain_wait_cycles();
    assert_eq!(bus.io_read_byte(ENABLE_MASK), 0x5A);
    // Port 0x018A is a mirror; it should return the same value.
    assert_eq!(bus.io_read_byte(ENABLE_MASK_MIRROR), 0x5A);
}

#[test]
fn soundboard_14_timer_interrupts_again_after_each_end_of_interrupt() {
    /// Interrupt vector of IRQ 12: the slave base 0x10 plus 4.
    const TIMER_IRQ_VECTOR: u8 = 0x14;
    /// CPU cycles of a count of 1000 on the 249.6 kHz clock of the counter.
    const TIMER_PERIOD_CYCLES: u64 = 1000 * 20_000_000 / 249_600;
    let mut bus = setup_14_bus(MachineModel::PC9801RA);
    // Initialize both PICs and unmask only the cascade and IRQ 12.
    for (port, value) in [
        (0x00, 0x11),
        (0x02, 0x08),
        (0x02, 0x80),
        (0x02, 0x1D),
        (0x02, 0x7F),
        (0x08, 0x11),
        (0x0A, 0x10),
        (0x0A, 0x07),
        (0x0A, 0x09),
        (0x0A, 0xEF),
    ] {
        bus.io_write_byte(port, value);
    }
    // Counter #2 as a square wave generator with a count of 1000.
    bus.io_write_byte(PIT_CONTROL, 0xB6);
    bus.io_write_byte(PIT_COUNTER, 0xE8);
    bus.io_write_byte(PIT_COUNTER, 0x03);

    for period in 1..=3 {
        bus.set_current_cycle(period * TIMER_PERIOD_CYCLES - 1);
        assert!(!bus.has_irq(), "period {period}");
        bus.set_current_cycle(period * TIMER_PERIOD_CYCLES);
        assert!(bus.has_irq(), "period {period}");
        assert_eq!(bus.acknowledge_irq(), TIMER_IRQ_VECTOR);
        bus.io_write_byte(0x08, 0x20);
        bus.io_write_byte(0x00, 0x20);
    }
}

/// Loads `key` into the first `channels` channels through the handshake on port C.
fn write_keys<T: TraceSink>(bus: &mut Pc9801Bus<T>, channels: usize, key: u8) {
    bus.io_write_byte(PPI_PORT_C, 0x00);
    bus.io_write_byte(PPI_PORT_C, 0x80);
    for _ in 0..channels {
        bus.io_write_byte(PPI_PORT_C, 0x80 | key);
        bus.io_write_byte(PPI_PORT_C, 0xC0 | key);
        bus.io_write_byte(PPI_PORT_C, 0x80 | key);
    }
}

#[test]
fn soundboard_14_pulse_comes_47_frames_after_its_writes() {
    /// Delay of the mixer in frames.
    const DELAY: f64 = 47.0;
    /// Lowest key.
    const LOWEST_KEY: u8 = 0x01;
    /// Peak of a side channel.
    const PEAK: f64 = 0.018_310_546_875;
    /// Half cycles of the chip clock in a second.
    const TICK_HERTZ: f64 = 2.0 * 1_996_800.0;
    /// Half cycles of the chip clock in half a period of the 2' foot: 478 * 2^3.
    const HALF_PERIOD: f64 = 478.0 * 8.0;
    let cpu_clock_hz = MachineModel::PC9801VM.cpu_clock_hz(CpuMode::High);
    let frames = |cycle: u64| cycle as f64 * 48_000.0 / f64::from(cpu_clock_hz);
    for (start, end) in [(1_003, 2_003), (20_011, 27_777), (47_777, 48_000)] {
        let mut bus = setup_14_bus(MachineModel::PC9801VM);
        write_keys(&mut bus, 3, LOWEST_KEY);
        bus.set_current_cycle(start);
        bus.io_write_byte(ENABLE_MASK, 0x04);
        bus.set_current_cycle(end);
        bus.io_write_byte(ENABLE_MASK, 0x00);
        bus.set_current_cycle(200_000);
        let mut output = [0.0; 4_096];
        let count = bus.generate_audio_samples(1.0, &mut output);

        // The area and the center of a band limited pulse are those of the exact pulse.
        let (mut area, mut moment) = (0.0, 0.0);
        for (frame, [left, right]) in output[..count].as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(*right, 0.0);
            let part = f64::from(*left);
            area += part;
            moment += part * frame as f64;
        }

        // The dividers run from cycle 0 on. The feet mix is a staircase of 16 levels from -PEAK to
        // PEAK. The last tick of a half period has the edge.
        let edge_frame = |step: u32| {
            let tick = f64::from(step) * HALF_PERIOD - 1.0;
            tick.max(0.0) * f64::from(OUTPUT_SAMPLE_RATE) / TICK_HERTZ
        };
        let (mut expected_area, mut expected_moment) = (0.0, 0.0);
        for step in 0..16 {
            let step_start = edge_frame(step).max(frames(start));
            let step_end = edge_frame(step + 1).min(frames(end));
            if step_start < step_end {
                let level = PEAK * (f64::from(step) * 2.0 - 15.0) / 15.0;
                let part = level * (step_end - step_start);
                expected_area += part;
                expected_moment += part * 0.5 * (step_start + step_end);
            }
        }
        let error = (area - expected_area) / PEAK;
        assert!(error.abs() < 0.001, "{area} {expected_area}");
        let center = moment / area - DELAY;
        let expected = expected_moment / expected_area;
        assert!((center - expected).abs() < 0.01, "{center} {expected}");
    }
}

/// Builds a PC-9801VM that plays tones on all channels.
fn build_machine(with_board: bool) -> Box<dyn AutomatedMachine> {
    let model = MachineModel::PC9801VM;
    let mut bus = Pc9801Bus::new_with_trace_sink(
        model,
        CpuMode::High,
        OUTPUT_SAMPLE_RATE,
        ApplicationTraceSink::default(),
    );
    if with_board {
        bus.install_soundboard_14();
        write_keys(&mut bus, 8, 0x2A);
        bus.io_write_byte(ENABLE_MASK, 0xFF);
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
fn soundboard_14_saved_state_restores_and_replays_exactly() {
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
