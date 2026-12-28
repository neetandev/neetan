//! Joystick ports of the PC-98 sound boards.

use common::{
    AutomatedMachine, Bus, CpuMode, JoystickState, Machine, MachineModel,
    tracing::ApplicationTraceSink,
};
use machine_98::{Pc98Machine, Pc9801Bus, pc9801vx_cpu};

type TracedBus = Pc9801Bus<ApplicationTraceSink>;
type TracedVx = Pc98Machine<cpu_286::Intel286, ApplicationTraceSink>;
type InstallBoards = fn(&mut TracedBus);

/// Address port of the primary OPN or OPNA.
const PRIMARY_ADDRESS: u16 = 0x0188;
/// Address port of the PC-9801-26K beside a PC-9801-86.
const SECONDARY_ADDRESS: u16 = 0x0088;
/// Address ports of PSG 1 and PSG 2 of the AMD-98.
const AMD98_ADDRESSES: [u16; 2] = [0x00D8, 0x00D9];
/// Addresses of the game port of the Sound Blaster 16.
const GAME_PORTS: [u16; 4] = [0x04D2, 0x05D2, 0x06D2, 0x07D2];
/// Time after which every axis of the game port is low.
const AXES_SETTLED_MICROS: u64 = 1_200;
/// Distance from the address port to the data port.
const DATA_PORT_OFFSET: u16 = 2;

/// Mixer value with port A as an input and port B as an output.
const PORT_B_OUTPUT: u8 = 0xBF;
/// Mixer value with both ports as inputs.
const PORTS_INPUT: u8 = 0x3F;
/// Port B value that selects joystick 1.
const SELECT_JOYSTICK_1: u8 = 0x8F;
/// Port B value that selects joystick 2.
const SELECT_JOYSTICK_2: u8 = 0xCF;

const RELEASED: JoystickState = JoystickState {
    up: false,
    down: false,
    left: false,
    right: false,
    trigger1: false,
    trigger2: false,
    button_c: false,
    button_x: false,
    button_y: false,
    button_z: false,
    run: false,
    select: false,
};
const LEFT: JoystickState = JoystickState {
    left: true,
    ..RELEASED
};
const TRIGGER_1: JoystickState = JoystickState {
    trigger1: true,
    ..RELEASED
};
const TRIGGER_2: JoystickState = JoystickState {
    trigger2: true,
    ..RELEASED
};

fn machine_with(install: impl FnOnce(&mut TracedBus)) -> TracedVx {
    let mut bus = Pc9801Bus::new_with_trace_sink(
        MachineModel::PC9801VX,
        CpuMode::High,
        48_000,
        ApplicationTraceSink::default(),
    );
    install(&mut bus);
    Pc98Machine::new(pc9801vx_cpu(), bus)
}

fn write_register(machine: &mut TracedVx, address_port: u16, register: u8, value: u8) {
    machine.bus.io_write_byte(address_port, register);
    machine
        .bus
        .io_write_byte(address_port + DATA_PORT_OFFSET, value);
}

fn read_port_a(machine: &mut TracedVx, address_port: u16) -> u8 {
    machine.bus.io_write_byte(address_port, 0x0E);
    machine.bus.io_read_byte(address_port + DATA_PORT_OFFSET)
}

/// Reads port A with joystick 1 and with joystick 2 selected.
fn read_both_joysticks(machine: &mut TracedVx, address_port: u16) -> [u8; 2] {
    write_register(machine, address_port, 0x07, PORT_B_OUTPUT);
    [SELECT_JOYSTICK_1, SELECT_JOYSTICK_2].map(|select| {
        write_register(machine, address_port, 0x0F, select);
        read_port_a(machine, address_port)
    })
}

/// Reads the game port at each of its addresses.
fn read_game_ports(machine: &mut TracedVx) -> [u8; 4] {
    GAME_PORTS.map(|port| machine.bus.io_read_byte(port))
}

fn advance_micros(machine: &mut TracedVx, micros: u64) {
    let cycles = u64::from(machine.bus.cpu_clock_hz()) * micros / 1_000_000;
    let cycle = machine.bus.current_cycle() + cycles;
    machine.bus.set_current_cycle(cycle);
}

#[test]
fn each_board_shows_its_joysticks_and_its_irq_setting() {
    let single_26k = || machine_with(|bus| bus.install_soundboard_26k(false));
    let single_86 = || machine_with(|bus| bus.install_soundboard_86(None, true));
    let both = || {
        machine_with(|bus| {
            bus.install_soundboard_26k(true);
            bus.install_soundboard_86(None, true);
        })
    };
    // Each case holds left on joystick 1 and trigger 2 on joystick 2.
    let cases = [
        ("26K", single_26k(), PRIMARY_ADDRESS, 0xC0, [0x3B, 0x1F]),
        ("86", single_86(), PRIMARY_ADDRESS, 0xC0, [0x3B, 0x3F]),
        ("86 of 86+26K", both(), PRIMARY_ADDRESS, 0xC0, [0x3B, 0x3F]),
        (
            "26K of 86+26K",
            both(),
            SECONDARY_ADDRESS,
            0x80,
            [0x3B, 0x1F],
        ),
    ];
    for (name, mut machine, address_port, irq_setting, held) in cases {
        let idle = irq_setting | 0x3F;
        let held = held.map(|lines| irq_setting | lines);
        assert_eq!(read_port_a(&mut machine, address_port), idle, "{name}");

        machine.set_joystick(0, LEFT);
        machine.set_joystick(1, TRIGGER_2);
        machine.set_joystick(
            2,
            JoystickState {
                up: true,
                ..RELEASED
            },
        );
        assert_eq!(
            read_port_a(&mut machine, address_port),
            held[0],
            "{name} selects joystick 1 at power-on"
        );
        assert_eq!(
            read_both_joysticks(&mut machine, address_port),
            held,
            "{name}"
        );

        for (select, lines) in [(SELECT_JOYSTICK_2, held[1]), (SELECT_JOYSTICK_1, held[0])] {
            write_register(&mut machine, address_port, 0x07, PORTS_INPUT);
            write_register(&mut machine, address_port, 0x0F, select);
            assert_eq!(
                read_port_a(&mut machine, address_port),
                lines,
                "{name} selects with port B while it is an input"
            );
        }

        write_register(&mut machine, address_port, 0x07, 0xFF);
        write_register(&mut machine, address_port, 0x0E, 0x00);
        assert_eq!(
            read_port_a(&mut machine, address_port),
            held[0],
            "{name} reads the pins while port A is an output"
        );

        machine.disconnect_joystick(0);
        machine.disconnect_joystick(1);
        assert_eq!(
            read_both_joysticks(&mut machine, address_port),
            [idle; 2],
            "{name}"
        );
    }
}

#[test]
fn amd98_shows_each_joystick_on_its_own_psg() {
    let mut machine = machine_with(|bus| bus.install_soundboard_amd98());
    for (joysticks, ports) in [
        ([RELEASED, RELEASED], [0xFF, 0xFF]),
        ([LEFT, TRIGGER_2], [0xFB, 0xDF]),
    ] {
        for (index, state) in joysticks.into_iter().enumerate() {
            machine.set_joystick(index, state);
        }
        assert_eq!(
            AMD98_ADDRESSES.map(|address_port| read_port_a(&mut machine, address_port)),
            ports
        );
    }
}

#[test]
fn game_port_times_the_axes_and_shows_the_buttons_at_every_address() {
    let mut machine = machine_with(|bus| bus.install_sound_blaster_16());
    machine.set_joystick(0, TRIGGER_1);
    machine.set_joystick(1, TRIGGER_2);
    machine.set_joystick_axes(0, Some((i16::MIN, 0)));
    machine.set_joystick_axes(1, Some((i16::MAX, i16::MIN / 2)));
    for port in GAME_PORTS {
        machine.bus.io_write_byte(port, 0x00);
        // Each step waits, then reads the axes that are still high.
        for (wait_micros, value) in [
            (0, 0xFF),
            (100, 0xFE),
            (300, 0xF6),
            (300, 0xF4),
            (500, 0x60),
        ] {
            advance_micros(&mut machine, wait_micros);
            assert_eq!(read_game_ports(&mut machine), [value; 4], "{port:#06X}");
        }
    }
}

#[test]
fn game_port_hides_an_absent_stick() {
    let mut machine = machine_with(|bus| bus.install_sound_blaster_16());
    machine.set_joystick(0, TRIGGER_1);
    machine.set_joystick(1, TRIGGER_2);
    machine.set_joystick_axes(0, Some((0, 0)));
    let fire_and_settle = |machine: &mut TracedVx| {
        machine.bus.io_write_byte(GAME_PORTS[0], 0x00);
        let fired = machine.bus.io_read_byte(GAME_PORTS[0]);
        advance_micros(machine, AXES_SETTLED_MICROS);
        [fired, machine.bus.io_read_byte(GAME_PORTS[0])]
    };
    assert_eq!(fire_and_settle(&mut machine), [0xF3, 0xE0]);

    machine.set_joystick_axes(0, None);
    assert_eq!(fire_and_settle(&mut machine), [0xF0, 0xF0]);

    machine.set_joystick_axes(0, Some((0, 0)));
    machine.disconnect_joystick(0);
    assert_eq!(fire_and_settle(&mut machine), [0xF0, 0xF0]);

    machine.set_joystick_axes(0, Some((0, 0)));
    assert_eq!(
        fire_and_settle(&mut machine),
        [0xF3, 0xF0],
        "the disconnect releases the buttons"
    );
}

#[test]
fn game_port_needs_the_sound_blaster_16() {
    let mut machine = machine_with(|bus| bus.install_soundboard_26k(false));
    machine.set_joystick_axes(0, Some((0, 0)));
    for port in GAME_PORTS {
        machine.bus.io_write_byte(port, 0x00);
    }
    assert_eq!(read_game_ports(&mut machine), [0xFF; 4]);
}

#[test]
fn sound_blaster_16_and_26k_both_show_the_joysticks() {
    let mut machine = machine_with(|bus| {
        bus.install_soundboard_26k(false);
        bus.install_sound_blaster_16();
    });
    machine.set_joystick(0, LEFT);
    machine.set_joystick(1, TRIGGER_2);
    machine.set_joystick_axes(0, Some((i16::MIN, 0)));
    machine.set_joystick_axes(1, Some((0, 0)));
    assert_eq!(
        read_both_joysticks(&mut machine, PRIMARY_ADDRESS),
        [0xFB, 0xDF]
    );
    assert_eq!(read_game_ports(&mut machine), [0x70; 4]);
}

#[test]
fn joystick_port_count_follows_the_installed_boards() {
    let cases: [(&str, InstallBoards, u8); 8] = [
        ("none", |_| {}, 0),
        ("14", |bus| bus.install_soundboard_14(), 0),
        ("26K", |bus| bus.install_soundboard_26k(false), 2),
        ("86", |bus| bus.install_soundboard_86(None, true), 1),
        (
            "86+26K",
            |bus| {
                bus.install_soundboard_26k(true);
                bus.install_soundboard_86(None, true);
            },
            2,
        ),
        ("SB16", |bus| bus.install_sound_blaster_16(), 2),
        (
            "SB16+26K",
            |bus| {
                bus.install_soundboard_26k(false);
                bus.install_sound_blaster_16();
            },
            2,
        ),
        ("AMD-98", |bus| bus.install_soundboard_amd98(), 2),
    ];
    for (name, install, joystick_ports) in cases {
        let machine = machine_with(install);
        let capabilities = machine.startup_capabilities();
        assert_eq!(capabilities.joystick_ports, joystick_ports, "{name}");
        assert!(!capabilities.mouse_shares_joystick_2, "{name}");
        let input = machine.automation_descriptor().input;
        assert_eq!(input.joystick_ports, joystick_ports, "{name}");
    }
}

#[test]
fn save_state_keeps_the_held_joysticks() {
    let mut machine = machine_with(|bus| {
        bus.install_soundboard_26k(true);
        bus.install_soundboard_86(None, true);
        bus.install_soundboard_amd98();
    });
    machine.set_joystick(0, LEFT);
    machine.set_joystick(1, TRIGGER_2);
    let snapshot = machine.capture_state().expect("capture succeeds");
    machine.disconnect_joystick(0);
    machine.disconnect_joystick(1);
    machine.restore_state(&snapshot).expect("restore succeeds");
    assert_eq!(
        read_both_joysticks(&mut machine, PRIMARY_ADDRESS),
        [0xFB, 0xFF]
    );
    assert_eq!(
        read_both_joysticks(&mut machine, SECONDARY_ADDRESS),
        [0xBB, 0x9F]
    );
    assert_eq!(
        AMD98_ADDRESSES.map(|address_port| read_port_a(&mut machine, address_port)),
        [0xFB, 0xDF]
    );
}

#[test]
fn save_state_keeps_the_game_port() {
    let mut machine = machine_with(|bus| bus.install_sound_blaster_16());
    machine.set_joystick(1, TRIGGER_2);
    machine.set_joystick_axes(1, Some((0, 0)));
    machine.bus.io_write_byte(GAME_PORTS[0], 0x00);
    let snapshot = machine.capture_state().expect("capture succeeds");
    machine.disconnect_joystick(1);
    machine.bus.io_write_byte(GAME_PORTS[0], 0x00);
    machine.restore_state(&snapshot).expect("restore succeeds");
    assert_eq!(machine.bus.io_read_byte(GAME_PORTS[0]), 0xFC);
    advance_micros(&mut machine, AXES_SETTLED_MICROS);
    assert_eq!(machine.bus.io_read_byte(GAME_PORTS[0]), 0x70);
}
