use common::{Bus, CpuMode, MachineModel, NoTrace};
use machine_98::Pc9801Bus;

const OUTPUT_SAMPLE_RATE: u32 = 48_000;

const OPNA_ADDR_LO: u16 = 0x0188;
const OPNA_DATA_LO: u16 = 0x018A;
const OPNA_ADDR_HI: u16 = 0x018C;
const OPNA_DATA_HI: u16 = 0x018E;

const MEMORY_SWITCH_4: u32 = 0xA3FEE;
const MEMORY_SWITCH_4_EXPANSION_ROM_CC000: u8 = 0x08;

fn setup_86_bus(model: MachineModel) -> Pc9801Bus<NoTrace> {
    let mut bus = Pc9801Bus::<NoTrace>::new(model, CpuMode::High, OUTPUT_SAMPLE_RATE);
    bus.install_soundboard_86(None, true);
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
fn soundboard_86_io_wait_opna_read_20mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);

    for port in [OPNA_ADDR_LO, OPNA_DATA_LO, OPNA_ADDR_HI, OPNA_DATA_HI] {
        bus.io_read_byte(port);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_opna_read_66mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);

    for port in [OPNA_ADDR_LO, OPNA_DATA_LO, OPNA_ADDR_HI, OPNA_DATA_HI] {
        bus.io_read_byte(port);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_opna_write_20mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);

    for port in [OPNA_ADDR_LO, OPNA_DATA_LO, OPNA_ADDR_HI, OPNA_DATA_HI] {
        bus.io_write_byte(port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_opna_write_66mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);

    for port in [OPNA_ADDR_LO, OPNA_DATA_LO, OPNA_ADDR_HI, OPNA_DATA_HI] {
        bus.io_write_byte(port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_pcm86_read_20mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);

    for port in [0xA460u16, 0xA466, 0xA46E, 0xA66E] {
        bus.io_read_byte(port);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_pcm86_read_66mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);

    for port in [0xA460u16, 0xA466, 0xA46E, 0xA66E] {
        bus.io_read_byte(port);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_pcm86_write_20mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9801RA);
    let expected = expected_wait(MachineModel::PC9801RA);

    for port in [0xA460u16, 0xA468, 0xA46C, 0xA66E] {
        bus.io_write_byte(port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_io_wait_pcm86_write_66mhz() {
    let mut bus = setup_86_bus(MachineModel::PC9821AP);
    let expected = expected_wait(MachineModel::PC9821AP);

    for port in [0xA460u16, 0xA468, 0xA46C, 0xA66E] {
        bus.io_write_byte(port, 0x00);
        assert_eq!(bus.drain_wait_cycles(), expected, "port {port:#06X}");
    }
}

#[test]
fn soundboard_86_declares_sound_rom_in_memory_switch_4() {
    let mut bus = setup_86_bus(MachineModel::PC9801RA);
    assert_eq!(
        bus.read_byte(MEMORY_SWITCH_4),
        MEMORY_SWITCH_4_EXPANSION_ROM_CC000
    );
}
