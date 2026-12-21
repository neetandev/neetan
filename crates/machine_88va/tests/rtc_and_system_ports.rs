//! RTC and system-port integration tests: the uPD4990A real-time clock readout
//! and the SYSPORTVA mode switch, speed/DIP-switch and CRT-mode ports, all driven
//! through the public bus surface.

use common::{Bus, HostDateTime, Machine as _};
use machine_88va::Pc88VaMachine;

#[path = "common/harness.rs"]
mod harness;
use harness::*;

fn test_time() -> HostDateTime {
    HostDateTime {
        year: 2026,
        month: 3,
        day: 3,
        day_of_week: 1,
        hour: 14,
        minute: 30,
        second: 45,
    }
}

fn rtc_stb_command(machine: &mut Pc88VaMachine, command: u8) {
    // DATA phase latches the command on port 0x010.
    machine.bus.io_write_byte(0x010, command & 0x07);
    machine.bus.io_write_byte(0x040, 0x00);
    // STB rising edge (port 0x040 bit 1).
    machine.bus.io_write_byte(0x040, 0x02);
    // Release STB.
    machine.bus.io_write_byte(0x040, 0x00);
}

fn rtc_clock_pulse(machine: &mut Pc88VaMachine) {
    // CLK rising edge (port 0x040 bit 2), then release.
    machine.bus.io_write_byte(0x040, 0x04);
    machine.bus.io_write_byte(0x040, 0x00);
}

fn rtc_cdat(machine: &mut Pc88VaMachine) -> u8 {
    (machine.bus.io_read_byte(0x040) >> 4) & 0x01
}

#[test]
fn rtc_time_read_shifts_out_calendar() {
    let mut machine = machine();
    machine.set_host_date_time_source(std::sync::Arc::new(common::FixedHostDateTime(test_time())));

    // Time Read loads the calendar; Register Shift starts the readout.
    rtc_stb_command(&mut machine, 0x03);
    rtc_stb_command(&mut machine, 0x01);

    // reg[7] = seconds = 0x45 = 0100_0101, shifted out LSB-first per position.
    assert_eq!(rtc_cdat(&mut machine), 1);
    rtc_clock_pulse(&mut machine);
    assert_eq!(rtc_cdat(&mut machine), 0);
    rtc_clock_pulse(&mut machine);
    assert_eq!(rtc_cdat(&mut machine), 1);
}

/// Runs a serial command: four command bits, then C0-C2 = 7 and an STB pulse.
fn rtc_serial_command(machine: &mut Pc88VaMachine, command: u8) {
    for bit in 0..4 {
        machine
            .bus
            .io_write_byte(0x010, ((command >> bit) & 1) << 3);
        rtc_clock_pulse(machine);
    }
    rtc_stb_command(machine, 0x07);
}

/// Reads the clock with serial commands.
fn rtc_read(machine: &mut Pc88VaMachine) -> [u8; 6] {
    rtc_serial_command(machine, 0x03);
    rtc_serial_command(machine, 0x01);
    let mut calendar = [0u8; 6];
    for index in 0..48 {
        calendar[5 - index / 8] |= rtc_cdat(machine) << (index % 8);
        rtc_clock_pulse(machine);
    }
    calendar
}

/// Shifts `calendar` into the active shift register with `command` on C0-C2,
/// the last byte first.
fn rtc_shift_in(machine: &mut Pc88VaMachine, command: u8, calendar: &[u8]) {
    for byte in calendar.iter().rev() {
        for bit in 0..8 {
            machine
                .bus
                .io_write_byte(0x010, command | (byte >> bit & 1) << 3);
            rtc_clock_pulse(machine);
        }
    }
}

/// Sets the host time to the test time plus `seconds`.
fn set_host_time_after(machine: &mut Pc88VaMachine, seconds: u64) {
    let host_time = HostDateTime::from_unix_seconds(test_time().to_unix_seconds() + seconds);
    machine.set_host_date_time_source(std::sync::Arc::new(common::FixedHostDateTime(host_time)));
}

#[test]
fn rtc_serial_time_set_starts_a_running_clock() {
    let mut machine = machine();
    set_host_time_after(&mut machine, 0);

    let calendar = [0x87, 0xC4, 0x31, 0x23, 0x59, 0x00];
    rtc_serial_command(&mut machine, 0x01);
    rtc_shift_in(&mut machine, 0x00, &calendar);
    rtc_serial_command(&mut machine, 0x02);
    assert_eq!(rtc_read(&mut machine), calendar);

    set_host_time_after(&mut machine, 61);
    assert_eq!(rtc_read(&mut machine), [0x88, 0x15, 0x01, 0x00, 0x00, 0x01]);
}

#[test]
fn rtc_parallel_time_set_keeps_the_year() {
    let mut machine = machine();
    set_host_time_after(&mut machine, 0);

    rtc_stb_command(&mut machine, 0x01);
    rtc_shift_in(&mut machine, 0x01, &[0x45, 0x30, 0x23, 0x59, 0x59]);
    rtc_stb_command(&mut machine, 0x02);

    set_host_time_after(&mut machine, 1);
    assert_eq!(rtc_read(&mut machine), [0x26, 0x56, 0x01, 0x00, 0x00, 0x00]);
}

#[test]
fn mode_switch_round_trips_through_0x150_0x151() {
    let mut machine = machine();
    machine.bus.io_write_byte(0x1C6, 0x01);
    assert_eq!(machine.bus.io_read_byte(0x150), 0xFE);
    assert_eq!(machine.bus.io_read_byte(0x151), 0xFF);

    machine.bus.io_write_byte(0x1C6, 0x00);
    assert_eq!(machine.bus.io_read_byte(0x150), 0xFD);
    assert_eq!(machine.bus.io_read_byte(0x151), 0xFF);
}

#[test]
fn speed_bit_and_dip_switches_read_back() {
    let mut machine = machine();
    // bit1 sets the SPEED bit (bit5) in the DIP-switch read at 0x1C9.
    machine.bus.io_write_byte(0x1C6, 0x02);
    assert_eq!(machine.bus.io_read_byte(0x1C9) & 0x20, 0x20);
    // Fixed bits 7,6,0 are always set.
    assert_eq!(machine.bus.io_read_byte(0x1C9) & 0xC1, 0xC1);
}

#[test]
fn crt_mode_bit_reflects_configured_dip() {
    let mut machine = machine();
    // Default DIP selects 24.8 kHz: 0x040 bit1 clear, 0x1CB bit3 set.
    assert_eq!(machine.bus.io_read_byte(0x040) & 0x02, 0x00);
    assert_eq!(machine.bus.io_read_byte(0x1CB) & 0x08, 0x08);
    // System port 4 fixed bits: 7,6,0.
    assert_eq!(machine.bus.io_read_byte(0x040) & 0xC1, 0xC1);
}

#[test]
fn system_port_5_round_trips_masked() {
    let mut machine = machine();
    machine.bus.io_write_byte(0x190, 0xFF);
    assert_eq!(machine.bus.io_read_byte(0x190), 0x1D);
}
