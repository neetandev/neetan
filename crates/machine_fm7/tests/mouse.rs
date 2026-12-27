//! Joystick-port mouse tests through the native OPN ports of the FM-77AV and
//! the PSG ports of the FM-7.

mod harness;

use common::JoystickState;
use harness::{build_av_bus_with_synthetic_roms, build_bus_with_mouse, run_bus_cycles};
use machine_fm7::{BootMode, Fm7Bus, Fm7Model};

/// `0xFD0D` PSG command port.
const PSG_COMMAND_PORT: u16 = 0xFD0D;
/// `0xFD0E` PSG data port.
const PSG_DATA_PORT: u16 = 0xFD0E;
/// Command reading the latched PSG register.
const PSG_READ_DATA: u8 = 1;
/// Command latching the PSG register address from the data byte.
const PSG_LATCH_ADDRESS: u8 = 3;

/// `0xFD15` native OPN command port.
const OPN_COMMAND_PORT: u16 = 0xFD15;
/// `0xFD16` native OPN data port.
const OPN_DATA_PORT: u16 = 0xFD16;

/// Command latching the OPN register address from the data byte.
const OPN_LATCH_ADDRESS: u8 = 3;
/// Command writing the data byte to the latched OPN register.
const OPN_WRITE_DATA: u8 = 2;
/// Command reading the latched OPN register.
const OPN_READ_DATA: u8 = 1;
/// Command reading the joystick/mouse byte.
const OPN_READ_JOYSTICK: u8 = 9;

/// SSG register index of parallel port A.
const SSG_PORT_A: u8 = 0x0E;
/// SSG register index of parallel port B.
const SSG_PORT_B: u8 = 0x0F;

/// Port B values used by the Psy-O-Blade mouse reader.
const PORT_B_STROBE_HIGH: u8 = 0x3F;
const PORT_B_STROBE_LOW: u8 = 0x0F;
const PORT_B_PRESENCE_POLL: u8 = 0x2F;
/// Port B value selecting joystick port 2.
const PORT_B_SECOND_PORT: u8 = 0x5F;

fn write_opn_register(bus: &mut Fm7Bus, address: u8, value: u8) {
    bus.write_byte(OPN_COMMAND_PORT, OPN_LATCH_ADDRESS);
    bus.write_byte(OPN_DATA_PORT, address);
    bus.write_byte(OPN_COMMAND_PORT, OPN_WRITE_DATA);
    bus.write_byte(OPN_DATA_PORT, value);
}

fn write_port_b(bus: &mut Fm7Bus, value: u8) {
    write_opn_register(bus, SSG_PORT_B, value);
}

fn read_joystick(bus: &mut Fm7Bus) -> u8 {
    bus.write_byte(OPN_COMMAND_PORT, OPN_READ_JOYSTICK);
    bus.read_byte(OPN_DATA_PORT).0
}

#[test]
fn idle_mouse_is_visible_to_the_boot_probe() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic);

    write_port_b(&mut bus, PORT_B_PRESENCE_POLL);

    assert_eq!(read_joystick(&mut bus), 0xF0);
}

#[test]
fn mouse_delta_reads_negated_high_nibble_first() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic);
    bus.push_mouse_delta(0x21, -0x12);

    // Wire deltas are negated: X = -0x21 = 0xDF, Y = 0x12.
    write_port_b(&mut bus, PORT_B_STROBE_HIGH);
    assert_eq!(read_joystick(&mut bus), 0xFD);
    write_port_b(&mut bus, PORT_B_STROBE_LOW);
    assert_eq!(read_joystick(&mut bus), 0xFF);
    write_port_b(&mut bus, PORT_B_STROBE_HIGH);
    assert_eq!(read_joystick(&mut bus), 0xF1);
    write_port_b(&mut bus, PORT_B_STROBE_LOW);
    assert_eq!(read_joystick(&mut bus), 0xF2);

    // The accumulators are consumed by the latch; the next sequence is idle.
    write_port_b(&mut bus, PORT_B_STROBE_HIGH);
    assert_eq!(read_joystick(&mut bus), 0xF0);
}

#[test]
fn mouse_buttons_are_active_low_through_the_button_gate() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic);
    write_port_b(&mut bus, PORT_B_PRESENCE_POLL);

    bus.set_mouse_buttons(true, false);
    assert_eq!(read_joystick(&mut bus), 0xE0);

    bus.set_mouse_buttons(false, true);
    assert_eq!(read_joystick(&mut bus), 0xD0);

    bus.set_mouse_buttons(true, true);
    assert_eq!(read_joystick(&mut bus), 0xC0);

    bus.set_mouse_buttons(false, false);
    assert_eq!(read_joystick(&mut bus), 0xF0);
}

#[test]
fn mouse_timeout_resynchronizes_to_x_high() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic);
    bus.push_mouse_delta(0x34, 0);

    write_port_b(&mut bus, PORT_B_STROBE_HIGH);
    assert_eq!(read_joystick(&mut bus), 0xFC);
    write_port_b(&mut bus, PORT_B_STROBE_LOW);
    assert_eq!(read_joystick(&mut bus), 0xFC);

    run_bus_cycles(&mut bus, 5_000);
    bus.push_mouse_delta(0x12, 0);

    write_port_b(&mut bus, PORT_B_STROBE_HIGH);
    assert_eq!(read_joystick(&mut bus), 0xFE);
}

#[test]
fn default_port_reads_an_idle_joystick_after_mouse_input() {
    let mut bus = build_av_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    write_port_b(&mut bus, PORT_B_PRESENCE_POLL);
    assert_eq!(read_joystick(&mut bus), 0xFF);

    bus.push_mouse_delta(0x21, -0x12);
    bus.set_mouse_buttons(true, true);

    for port_b in [PORT_B_STROBE_HIGH, PORT_B_STROBE_LOW, PORT_B_PRESENCE_POLL] {
        write_port_b(&mut bus, port_b);
        assert_eq!(read_joystick(&mut bus), 0xFF, "port B {port_b:#04X}");
    }
}

#[test]
fn default_port_reads_the_joystick_after_mouse_input() {
    let mut bus = build_av_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    write_port_b(&mut bus, PORT_B_PRESENCE_POLL);

    bus.set_joystick(
        0,
        JoystickState {
            left: true,
            trigger1: true,
            ..JoystickState::default()
        },
    );
    bus.push_mouse_delta(1, 0);

    assert_eq!(read_joystick(&mut bus), 0xEB);
}

#[test]
fn mouse_port_ignores_joystick_input() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic);
    bus.set_joystick(
        0,
        JoystickState {
            up: true,
            left: true,
            trigger1: true,
            ..JoystickState::default()
        },
    );

    write_port_b(&mut bus, PORT_B_PRESENCE_POLL);
    assert_eq!(read_joystick(&mut bus), 0xF0);

    write_port_b(&mut bus, PORT_B_SECOND_PORT);
    assert_eq!(read_joystick(&mut bus), 0xFF);

    write_opn_register(&mut bus, SSG_PORT_A, 0x00);
    bus.write_byte(OPN_COMMAND_PORT, OPN_READ_DATA);
    assert_eq!(bus.read_byte(OPN_DATA_PORT).0, 0xFF);
}

#[test]
fn port_b_selects_the_second_joystick() {
    for (mut bus, first_port) in [
        (
            build_av_bus_with_synthetic_roms(BootMode::Basic, |_| {}),
            0xFF,
        ),
        (
            build_bus_with_mouse(Fm7Model::Fm77Av, BootMode::Basic),
            0xF0,
        ),
    ] {
        bus.set_joystick(
            1,
            JoystickState {
                right: true,
                ..JoystickState::default()
            },
        );

        write_port_b(&mut bus, PORT_B_SECOND_PORT);
        assert_eq!(read_joystick(&mut bus), 0xF7);
        write_opn_register(&mut bus, SSG_PORT_A, 0x00);
        bus.write_byte(OPN_COMMAND_PORT, OPN_READ_DATA);
        assert_eq!(bus.read_byte(OPN_DATA_PORT).0, 0xF7);

        write_port_b(&mut bus, PORT_B_PRESENCE_POLL);
        assert_eq!(read_joystick(&mut bus), first_port);
    }
}

#[test]
fn base_fm7_reads_the_joystick_with_the_mouse_device() {
    let mut bus = build_bus_with_mouse(Fm7Model::Fm7, BootMode::Basic);
    bus.set_joystick(
        0,
        JoystickState {
            left: true,
            ..JoystickState::default()
        },
    );

    bus.write_byte(PSG_COMMAND_PORT, PSG_LATCH_ADDRESS);
    bus.write_byte(PSG_DATA_PORT, SSG_PORT_A);
    bus.write_byte(PSG_COMMAND_PORT, PSG_READ_DATA);

    assert_eq!(bus.read_byte(PSG_DATA_PORT).0, 0xFB);
}
