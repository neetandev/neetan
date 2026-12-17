//! Warm versus cold reboot through the BDA reset flag at 40:72.
//!
//! Probed on the real AMI BIOS (see tempt_real_bios_probes.rs): the POST
//! memory test zeroes conventional memory on every boot path, and the reset
//! flag ends as 0x1200 after a warm boot (40:72 was 0x1234) or 0 after a
//! cold one.

use common::{Bus, Cpu, Machine};

use super::{
    IDLE_LOOP_CODE, create_machine_dx50, inject_and_run, make_halt_boot_floppy, read_ram_u8,
    read_ram_u16, write_bytes,
};

/// Conventional memory byte that probes the A20 wrap at 1 MiB.
const A20_PROBE: u32 = 0x7F0;

/// Conventional memory markers planted before a reboot.
const MARKERS: &[(u32, u8)] = &[(0x600, 0x5A), (0x50000, 0xC3), (0x9F000, 0xA5)];

/// Fast reset through port 0x92 bit 0.
#[rustfmt::skip]
const PORT_92_RESET_CODE: &[u8] = &[
    0xB0, 0x01,             // MOV AL, 0x01
    0xE6, 0x92,             // OUT 0x92, AL
    0xF4,                   // HLT (never reached)
];

/// Closes Gate A20 through INT 15h AX=2400h. With the POST register 0x1C
/// (0xB2) the output port command closes the chipset's emulated gate.
#[rustfmt::skip]
const CLOSE_A20_CODE: &[u8] = &[
    0xB8, 0x00, 0x24,       // MOV AX, 0x2400
    0xCD, 0x15,             // INT 0x15
    0xF4,                   // HLT
];

/// Clears CS4031 register 0x1C, so the 8042 owns the reset and Gate A20
/// lines, then closes Gate A20 through INT 15h AX=2400h, which writes the
/// 8042 output port.
#[rustfmt::skip]
const CLOSE_A20_AT_THE_8042_CODE: &[u8] = &[
    0xB0, 0x1C,             // MOV AL, 0x1C
    0xE6, 0x22,             // OUT 0x22, AL
    0xB0, 0x00,             // MOV AL, 0x00
    0xE6, 0x23,             // OUT 0x23, AL
    0xB8, 0x00, 0x24,       // MOV AX, 0x2400
    0xCD, 0x15,             // INT 0x15
    0xF4,                   // HLT
];

/// Keyboard command 0xFE. With register 0x1C bit 4 set the chipset takes it
/// as an emulated reset, otherwise the 8042 pulses its reset output.
#[rustfmt::skip]
const KEYBOARD_RESET_COMMAND_CODE: &[u8] = &[
    0xB0, 0xFE,             // MOV AL, 0xFE
    0xE6, 0x64,             // OUT 0x64, AL
    0xF4,                   // HLT (never reached)
];

/// Port 0x92 reset with the fast Gate A20 opened through INT 15h AX=2401h.
#[rustfmt::skip]
const PORT_92_RESET_WITH_A20_OPEN_CODE: &[u8] = &[
    0xB8, 0x01, 0x24,       // MOV AX, 0x2401
    0xCD, 0x15,             // INT 0x15
    0xB0, 0x03,             // MOV AL, 0x03
    0xE6, 0x92,             // OUT 0x92, AL
    0xF4,                   // HLT (never reached)
];

/// Emulated reset after the output port command (0xD1, 0xDF) opened the
/// chipset's emulated Gate A20 under the POST register 0x1C (0xB2).
#[rustfmt::skip]
const EMULATED_RESET_WITH_EMULATED_A20_OPEN_CODE: &[u8] = &[
    0xB0, 0xD1,             // MOV AL, 0xD1
    0xE6, 0x64,             // OUT 0x64, AL
    0xB0, 0xDF,             // MOV AL, 0xDF
    0xE6, 0x60,             // OUT 0x60, AL
    0xB0, 0xFE,             // MOV AL, 0xFE
    0xE6, 0x64,             // OUT 0x64, AL
    0xF4,                   // HLT (never reached)
];

/// Queries Gate A20 through INT 15h AX=2402h and stores AL at 0x700.
#[rustfmt::skip]
const QUERY_A20_CODE: &[u8] = &[
    0xB8, 0x02, 0x24,       // MOV AX, 0x2402
    0xCD, 0x15,             // INT 0x15
    0xA2, 0x00, 0x07,       // MOV [0x700], AL
    0xF4,                   // HLT
];

fn boot_and_plant_markers() -> machine_at::AtMachine<common::NoTrace> {
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_floppy(0, make_halt_boot_floppy(), None)
        .expect("insert boot floppy");
    boot_to_halt!(machine);
    for &(address, value) in MARKERS {
        write_bytes(&mut machine, address, &[value]);
    }
    machine
}

fn assert_rebooted_state(machine: &machine_at::AtMachine<common::NoTrace>, reset_flag: u16) {
    assert!(machine.cpu.halted(), "re-halted at the boot sector");
    for &(address, value) in MARKERS {
        assert_eq!(
            read_ram_u8(machine, address),
            0,
            "POST wiped the marker {value:#04X} at {address:#07X}"
        );
    }
    assert_eq!(read_ram_u16(machine, 0x472), reset_flag, "BDA 40:72");
    assert_eq!(read_ram_u16(machine, 0x413), 640, "BDA rebuilt");
}

#[test]
fn ctrl_alt_del_reboots_with_the_warm_residue() {
    let mut machine = boot_and_plant_markers();
    machine.push_keyboard_scancode(0x1D);
    machine.push_keyboard_scancode(0x38);
    machine.push_keyboard_scancode(0x53);
    inject_and_run(&mut machine, IDLE_LOOP_CODE, &[], 100_000_000);
    assert_rebooted_state(&machine, 0x1200);
}

#[test]
fn port_92_reset_reboots_cold() {
    let mut machine = boot_and_plant_markers();
    inject_and_run(&mut machine, PORT_92_RESET_CODE, &[], 100_000_000);
    assert_rebooted_state(&machine, 0x0000);
}

#[test]
fn warm_flag_survives_a_port_92_reset() {
    let mut machine = boot_and_plant_markers();
    write_bytes(&mut machine, 0x472, &[0x34, 0x12]);
    inject_and_run(&mut machine, PORT_92_RESET_CODE, &[], 100_000_000);
    assert_rebooted_state(&machine, 0x1200);
}

/// Checks that the chipset gate and the A20 mask both report Gate A20
/// closed.
fn assert_a20_closed(machine: &mut machine_at::AtMachine<common::NoTrace>) {
    assert!(!machine.inspection_state().a20_enabled, "the chipset gate");
    write_bytes(machine, A20_PROBE, &[0xA7]);
    assert_eq!(
        machine.bus.read_byte(A20_PROBE + 0x10_0000),
        0xA7,
        "the A20 mask wraps 1 MiB onto 0"
    );
}

/// Checks that the A20 mask, the chipset gate and INT 15h AX=2402h all
/// report Gate A20 closed.
fn assert_post_left_a20_closed(machine: &mut machine_at::AtMachine<common::NoTrace>) {
    assert_a20_closed(machine);
    write_bytes(machine, 0x700, &[0xEE]);
    inject_and_run(machine, QUERY_A20_CODE, &[], 1_000_000);
    assert_eq!(read_ram_u8(machine, 0x700), 0, "INT 15h AX=2402h");
}

/// Closes Gate A20 with `close_code`, checks it, and resets through the
/// keyboard command 0xFE.
fn keyboard_reset_with_a20_closed(close_code: &[u8]) -> machine_at::AtMachine<common::NoTrace> {
    let mut machine = boot_and_plant_markers();
    inject_and_run(&mut machine, close_code, &[], 1_000_000);
    assert_a20_closed(&mut machine);
    inject_and_run(&mut machine, KEYBOARD_RESET_COMMAND_CODE, &[], 100_000_000);
    machine
}

#[test]
fn emulated_keyboard_reset_with_a20_closed_reboots_cold() {
    let machine = keyboard_reset_with_a20_closed(CLOSE_A20_CODE);
    assert_rebooted_state(&machine, 0x0000);
}

#[test]
fn keyboard_controller_reset_pulse_with_a20_closed_reboots_cold() {
    let machine = keyboard_reset_with_a20_closed(CLOSE_A20_AT_THE_8042_CODE);
    assert_rebooted_state(&machine, 0x0000);
}

#[test]
fn post_leaves_a20_closed_at_power_on() {
    let mut machine = boot_and_plant_markers();
    assert_post_left_a20_closed(&mut machine);
}

#[test]
fn post_closes_a20_after_a_port_92_reboot_with_a20_open() {
    let mut machine = boot_and_plant_markers();
    inject_and_run(
        &mut machine,
        PORT_92_RESET_WITH_A20_OPEN_CODE,
        &[],
        100_000_000,
    );
    assert_rebooted_state(&machine, 0x0000);
    assert_post_left_a20_closed(&mut machine);
}

#[test]
fn post_closes_a20_after_an_emulated_reboot_with_the_emulated_gate_open() {
    let mut machine = boot_and_plant_markers();
    inject_and_run(
        &mut machine,
        EMULATED_RESET_WITH_EMULATED_A20_OPEN_CODE,
        &[],
        100_000_000,
    );
    assert_rebooted_state(&machine, 0x0000);
    assert_post_left_a20_closed(&mut machine);
}

#[test]
fn post_closes_a20_after_a_reboot_with_a20_closed() {
    let mut machine = boot_and_plant_markers();
    inject_and_run(&mut machine, PORT_92_RESET_CODE, &[], 100_000_000);
    assert_rebooted_state(&machine, 0x0000);
    assert_post_left_a20_closed(&mut machine);

    for close_code in [CLOSE_A20_CODE, CLOSE_A20_AT_THE_8042_CODE] {
        let mut machine = keyboard_reset_with_a20_closed(close_code);
        assert_rebooted_state(&machine, 0x0000);
        assert_post_left_a20_closed(&mut machine);
    }
}
