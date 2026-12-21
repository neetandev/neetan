use common::{Bus, CpuMode, HostDateTime, Machine as _, MachineModel, NoTrace};
use machine_98::{Pc9801Bus, Pc9801Vm};

/// Test time: 2026-03-03 14:30:45, Monday (day_of_week=1).
const TEST_TIME: [u8; 6] = [0x26, 0x31, 0x03, 0x14, 0x30, 0x45];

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

fn make_machine() -> Pc9801Vm {
    let bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    let mut machine = machine_98::Pc98Machine::new(machine_98::pc9801vm_cpu(), bus);
    machine.set_host_date_time_source(std::sync::Arc::new(common::FixedHostDateTime(test_time())));
    machine
}

/// Writes a port 0x20 value to the RTC via the bus.
fn rtc_write(bus: &mut Pc9801Bus<NoTrace>, value: u8) {
    bus.io_write_byte(0x20, value);
}

/// Reads CDAT (bit 0 of port 0x33).
fn read_cdat(bus: &mut Pc9801Bus<NoTrace>) -> u8 {
    bus.io_read_byte(0x33) & 0x01
}

/// Issues a TIME_READ command: DATA phase (cmd=3), STB rising edge, release.
fn time_read(bus: &mut Pc9801Bus<NoTrace>) {
    rtc_write(bus, 0x03); // DATA phase: parallel = 3.
    rtc_write(bus, 0x0B); // STB rising edge (0x03 | 0x08).
    rtc_write(bus, 0x00); // Release.
}

/// Issues a REGISTER_SHIFT command.
fn register_shift(bus: &mut Pc9801Bus<NoTrace>) {
    rtc_write(bus, 0x01); // DATA phase: parallel = 1.
    rtc_write(bus, 0x09); // STB rising edge (0x01 | 0x08).
    rtc_write(bus, 0x00); // Release.
}

/// Pulses CLK once.
fn clock_pulse(bus: &mut Pc9801Bus<NoTrace>) {
    rtc_write(bus, 0x10);
    rtc_write(bus, 0x00);
}

#[test]
fn rtc_time_read_and_shift_out_48_bits() {
    let mut machine = make_machine();
    let bus = &mut machine.bus;

    time_read(bus);
    register_shift(bus);

    // Clock out all 48 BCD time bits from CDAT (positions 63 down to 16).
    let mut bits = Vec::new();
    bits.push(read_cdat(bus));
    for _ in 0..47 {
        clock_pulse(bus);
        bits.push(read_cdat(bus));
    }

    // Reconstruct the 6 BCD bytes.
    // The shift register outputs reg[7] first (seconds), then reg[6] (minutes), etc.
    // Within each byte, bits come out LSB-first due to the bit indexing scheme:
    //   pos 63 -> bit 0 of reg[7], pos 62 -> bit 1, ..., pos 56 -> bit 7.
    let mut reconstructed = [0u8; 6];
    for (i, bit) in bits.iter().enumerate() {
        let byte_index = 5 - (i / 8);
        let bit_index = i % 8;
        reconstructed[byte_index] |= bit << bit_index;
    }

    assert_eq!(reconstructed, TEST_TIME);
}

#[test]
fn rtc_cdat_starts_at_zero() {
    let mut machine = make_machine();
    assert_eq!(read_cdat(&mut machine.bus), 0);
}

#[test]
fn rtc_cdat_reflects_time_data_after_read() {
    let mut machine = make_machine();
    time_read(&mut machine.bus);

    // After TIME_READ, CDAT should reflect the LSB of the seconds byte (0x45).
    // reg[7] = 0x45 = 0100_0101, bit 0 = 1.
    assert_eq!(read_cdat(&mut machine.bus), 1);
}

/// Runs a serial command: four command bits, then C0-C2 = 7 and an STB pulse.
fn serial_command(bus: &mut Pc9801Bus<NoTrace>, command: u8) {
    for bit in 0..4 {
        shift_in_bit(bus, command >> bit & 1);
    }
    rtc_write(bus, 0x07);
    rtc_write(bus, 0x0F);
    rtc_write(bus, 0x07);
}

/// Clocks one DATA IN bit in.
fn shift_in_bit(bus: &mut Pc9801Bus<NoTrace>, bit: u8) {
    rtc_write(bus, bit << 5);
    rtc_write(bus, bit << 5 | 0x10);
    rtc_write(bus, bit << 5);
}

/// Reads the clock through the ports.
fn read_calendar(bus: &mut Pc9801Bus<NoTrace>) -> [u8; 6] {
    time_read(bus);
    register_shift(bus);
    let mut calendar = [0u8; 6];
    for index in 0..48 {
        calendar[5 - index / 8] |= read_cdat(bus) << (index % 8);
        clock_pulse(bus);
    }
    calendar
}

/// Shifts `calendar` into the active shift register, the last byte first.
fn shift_in_calendar(bus: &mut Pc9801Bus<NoTrace>, calendar: &[u8]) {
    for byte in calendar.iter().rev() {
        for bit in 0..8 {
            shift_in_bit(bus, byte >> bit & 1);
        }
    }
}

/// Sets the host time to the test time plus `seconds`.
fn set_host_time_after(machine: &mut Pc9801Vm, seconds: u64) {
    let host_time = HostDateTime::from_unix_seconds(test_time().to_unix_seconds() + seconds);
    machine.set_host_date_time_source(std::sync::Arc::new(common::FixedHostDateTime(host_time)));
}

#[test]
fn rtc_serial_time_set_starts_a_running_clock() {
    let mut machine = make_machine();
    set_host_time_after(&mut machine, 0);

    let calendar = [0x92, 0x26, 0x29, 0x23, 0x59, 0x50];
    serial_command(&mut machine.bus, 0x01);
    shift_in_calendar(&mut machine.bus, &calendar);
    serial_command(&mut machine.bus, 0x02);
    assert_eq!(read_calendar(&mut machine.bus), calendar);

    set_host_time_after(&mut machine, 15);
    assert_eq!(
        read_calendar(&mut machine.bus),
        [0x92, 0x30, 0x01, 0x00, 0x00, 0x05]
    );
}

#[test]
fn rtc_parallel_time_set_keeps_the_year() {
    let mut machine = make_machine();
    set_host_time_after(&mut machine, 0);

    register_shift(&mut machine.bus);
    shift_in_calendar(&mut machine.bus, &[0xC5, 0x31, 0x23, 0x59, 0x59]);
    rtc_write(&mut machine.bus, 0x02);
    rtc_write(&mut machine.bus, 0x0A);
    rtc_write(&mut machine.bus, 0x02);

    set_host_time_after(&mut machine, 1);
    assert_eq!(
        read_calendar(&mut machine.bus),
        [0x27, 0x16, 0x01, 0x00, 0x00, 0x00]
    );
}
