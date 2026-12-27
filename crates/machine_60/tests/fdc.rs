//! Built-in uPD765A FDC tests on the ports of the machine. The bus transfers are
//! in non-DMA mode, and programs on the main CPU use both transfer modes.

use common::Machine;
use device::floppy::{D88MediaType, D88Sector};
use machine_60::{Pc6000Bus, Pc6000Machine, Pc6000Model};

mod harness;
use harness::{
    build_machine, build_machine_with_synthetic_roms, make_sector, run_bus_cycles, synthetic_d88,
};

const SECTOR_SIZE: usize = 256;
const SIZE_CODE_256: u8 = 1;
/// Main status register bit 7: RQM (host may transfer a byte).
const MSR_RQM: u8 = 0x80;

/// Time of the motor start until the spindle is at full speed in milliseconds.
const SPIN_UP_MILLISECONDS: u64 = 501;

/// Builds a machine with `sectors` mounted in drive 0 and the spindle at full
/// speed.
fn machine_with_disk(model: Pc6000Model, sectors: Vec<D88Sector>) -> Pc6000Machine {
    let image = synthetic_d88("DISK", D88MediaType::Disk2D, sectors);
    let mut machine = build_machine(model);
    machine.bus.insert_floppy(0, image, None);
    start_motor(&mut machine.bus);
    specify_non_dma(&mut machine.bus);
    machine
}

/// Powers the motors and waits for the full speed.
fn start_motor(bus: &mut Pc6000Bus) {
    bus.io_write(0xD6, 0x00);
    let cycles = u64::from(bus.cpu_clock_hz()) * SPIN_UP_MILLISECONDS / 1000;
    run_bus_cycles(bus, cycles);
}

/// Issues a READ DATA command for drive 0, head 0, sectors 1..=eot at 256 bytes.
fn issue_read(bus: &mut Pc6000Bus, eot: u8) {
    issue_read_cmd(bus, 0x46, eot); // READ DATA, MFM
}

/// Issues a read-family command (`command` includes flag bits) for drive 0,
/// head 0, starting at sector 1, with the given EOT and a 256-byte size code.
fn issue_read_cmd(bus: &mut Pc6000Bus, command: u8, eot: u8) {
    bus.io_write(0xDD, command);
    for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, eot, 0x1B, 0xFF] {
        bus.io_write(0xDD, byte);
    }
}

fn specify_non_dma(bus: &mut Pc6000Bus) {
    bus.io_write(0xDD, 0x03);
    bus.io_write(0xDD, 0xBF);
    bus.io_write(0xDD, 0x27);
}

/// Builds a 256-byte sector with explicit deleted-mark and FDC status bytes.
fn sector_with(
    record: u8,
    sector_count: u16,
    first_value: u8,
    deleted: u8,
    status: u8,
) -> D88Sector {
    let mut sector = make_sector(record, sector_count, first_value);
    sector.deleted = deleted;
    sector.status = status;
    sector
}

/// Drains `count` sectors' worth of PIO bytes, returning the 7 result bytes.
fn drain_and_result(bus: &mut Pc6000Bus, sectors: usize) -> Vec<u8> {
    for _ in 0..(sectors * SECTOR_SIZE) {
        read_ready_byte(bus);
    }
    read_result(bus)
}

/// Waits for the interrupt of the result phase and reads the 7 result bytes.
fn read_result(bus: &mut Pc6000Bus) -> Vec<u8> {
    for _ in 0..16_384 {
        if bus.io_read(0xB2).0 & 0x01 != 0 {
            return (0..7).map(|_| bus.io_read(0xDD).0).collect();
        }
        let fire = bus.next_event_cycle().expect("an event before the result");
        bus.set_current_cycle(fire);
        bus.process_events();
    }
    panic!("FDC did not end the command");
}

/// D88 deleted-data address-mark flag.
const D88_DELETED: u8 = 0x10;
/// D88 status byte: data-field CRC error.
const D88_DATA_CRC_ERROR: u8 = 0xB0;
/// Status of a command that passed EOT without a terminal count: ST0 with an
/// abnormal termination and ST1 with End of Cylinder.
const END_OF_CYLINDER: [u8; 2] = [0x40, 0x80];
/// ST2 bit 6: control mark.
const ST2_CONTROL_MARK: u8 = 0x40;
/// ST1 bit 2: no data.
const ST1_NO_DATA: u8 = 0x04;
/// ST1 bit 5: data error (CRC).
const ST1_DATA_ERROR: u8 = 0x20;
/// ST2 bit 5: data error in data field (CRC).
const ST2_DATA_ERROR: u8 = 0x20;

/// Pumps scheduled events until the FDC releases the next PIO byte and reads it.
fn read_ready_byte(bus: &mut Pc6000Bus) -> u8 {
    for _ in 0..16_384 {
        let fire = bus
            .next_event_cycle()
            .expect("an event while waiting for RQM");
        bus.set_current_cycle(fire);
        bus.process_events();
        if bus.io_read(0xDC).0 & MSR_RQM != 0 {
            return bus.io_read(0xDD).0;
        }
    }
    panic!("FDC did not release a PIO byte");
}

#[test]
fn pio_read_streams_a_sector() {
    let mut machine = machine_with_disk(Pc6000Model::Pc6601, vec![make_sector(1, 1, 0)]);
    let bus = &mut machine.bus;
    issue_read(bus, 1);

    for expected in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), expected as u8);
    }

    let result = read_result(bus);
    assert_eq!(result[..2], END_OF_CYLINDER);
    assert_eq!(result[3..6], [0, 0, 1], "C/H/R name the last sector");
}

#[test]
fn save_state_replays_a_partial_pio_sector() {
    let mut machine = machine_with_disk(Pc6000Model::Pc6601, vec![make_sector(1, 1, 0x20)]);
    issue_read(&mut machine.bus, 1);
    for _ in 0..37 {
        read_ready_byte(&mut machine.bus);
    }
    let snapshot = machine.capture_state().unwrap();

    let expected: Vec<u8> = (37..SECTOR_SIZE)
        .map(|_| read_ready_byte(&mut machine.bus))
        .collect();
    let expected_result = read_result(&mut machine.bus);
    let expected_state = machine.capture_state().unwrap();

    machine.restore_state(&snapshot).unwrap();
    let replayed: Vec<u8> = (37..SECTOR_SIZE)
        .map(|_| read_ready_byte(&mut machine.bus))
        .collect();
    let replayed_result = read_result(&mut machine.bus);
    let replayed_state = machine.capture_state().unwrap();

    assert_eq!(replayed, expected);
    assert_eq!(replayed_result, expected_result);
    assert_eq!(replayed_state.payload(), expected_state.payload());
}

#[test]
fn pio_read_continues_across_two_sectors() {
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![make_sector(1, 2, 0x00), make_sector(2, 2, 0x80)],
    );
    let bus = &mut machine.bus;
    issue_read(bus, 2);

    for expected in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), expected as u8);
    }
    for offset in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), 0x80u8.wrapping_add(offset as u8));
    }

    let result = read_result(bus);
    assert_eq!(result[..2], END_OF_CYLINDER);
    assert_eq!(result[3..6], [0, 0, 2], "C/H/R name the last sector");
}

#[test]
fn pio_write_round_trips_through_the_image() {
    let mut machine = machine_with_disk(Pc6000Model::Pc6601, vec![make_sector(1, 1, 0)]);
    let bus = &mut machine.bus;

    bus.io_write(0xDD, 0x45); // WRITE DATA, MFM
    for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
        bus.io_write(0xDD, byte);
    }
    for value in 0..SECTOR_SIZE {
        for _ in 0..16_384 {
            let fire = bus.next_event_cycle().expect("a write event");
            bus.set_current_cycle(fire);
            bus.process_events();
            if bus.io_read(0xDC).0 & MSR_RQM != 0 {
                bus.io_write(0xDD, 0xA0u8.wrapping_add(value as u8));
                break;
            }
        }
    }
    read_result(bus);

    issue_read(bus, 1);
    for value in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), 0xA0u8.wrapping_add(value as u8));
    }
}

#[test]
fn empty_drive_read_reports_not_ready() {
    for model in [Pc6000Model::Pc6601, Pc6000Model::Pc6601Sr] {
        let mut machine = build_machine(model);
        let bus = &mut machine.bus;
        start_motor(bus);
        specify_non_dma(bus);
        issue_read(bus, 1);
        assert_eq!(read_result(bus)[..3], [0x48, 0x00, 0x00], "{model:?}");
    }
}

#[test]
fn pc6601sr_reads_a_sector_identically() {
    let mut machine = machine_with_disk(Pc6000Model::Pc6601Sr, vec![make_sector(1, 1, 0)]);
    let bus = &mut machine.bus;
    issue_read(bus, 1);

    for expected in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), expected as u8);
    }
}

#[test]
fn read_data_over_deleted_sector_raises_the_control_mark() {
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![sector_with(1, 1, 0, D88_DELETED, 0)],
    );
    let bus = &mut machine.bus;
    issue_read(bus, 1);

    // The sector data still transfers, then the command stops with the mark set.
    for expected in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), expected as u8);
    }
    let result = read_result(bus);
    assert_eq!(result[..2], [0x00, 0x00], "normal termination");
    assert_eq!(
        result[2] & ST2_CONTROL_MARK,
        ST2_CONTROL_MARK,
        "ST2 control mark"
    );
}

#[test]
fn read_deleted_data_reads_a_deleted_sector_without_the_mark() {
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![sector_with(1, 1, 0, D88_DELETED, 0)],
    );
    let bus = &mut machine.bus;
    issue_read_cmd(bus, 0x4C, 1); // READ DELETED DATA, MFM

    let result = drain_and_result(bus, 1);
    assert_eq!(result[..2], END_OF_CYLINDER);
    assert_eq!(
        result[2] & ST2_CONTROL_MARK,
        0,
        "no control mark when marks match"
    );
}

#[test]
fn skip_flag_skips_a_deleted_mismatch() {
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![
            sector_with(1, 2, 0x00, D88_DELETED, 0),
            sector_with(2, 2, 0x80, 0, 0),
        ],
    );
    let bus = &mut machine.bus;
    issue_read_cmd(bus, 0x66, 2); // READ DATA, MFM, SK

    // The deleted sector 1 is skipped; sector 2's data is delivered instead.
    for offset in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), 0x80u8.wrapping_add(offset as u8));
    }
    let result = read_result(bus);
    assert_eq!(result[..2], END_OF_CYLINDER);
    assert_eq!(
        result[2] & ST2_CONTROL_MARK,
        ST2_CONTROL_MARK,
        "the skipped sector sets the mark"
    );
}

#[test]
fn data_crc_error_sets_the_data_error_bits() {
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![sector_with(1, 1, 0, 0, D88_DATA_CRC_ERROR)],
    );
    let bus = &mut machine.bus;
    issue_read(bus, 1);

    let result = drain_and_result(bus, 1);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1] & ST1_DATA_ERROR, ST1_DATA_ERROR, "ST1 data error");
    assert_eq!(result[2] & ST2_DATA_ERROR, ST2_DATA_ERROR, "ST2 data error");
}

#[test]
fn read_track_returns_every_sector_in_physical_order() {
    // Records are out of numeric order to prove physical-order traversal.
    let mut machine = machine_with_disk(
        Pc6000Model::Pc6601,
        vec![sector_with(3, 2, 0x10, 0, 0), sector_with(1, 2, 0x90, 0, 0)],
    );
    let bus = &mut machine.bus;
    issue_read_cmd(bus, 0x42, 2); // READ DIAGNOSTIC (READ TRACK), MFM

    for offset in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), 0x10u8.wrapping_add(offset as u8));
    }
    for offset in 0..SECTOR_SIZE {
        assert_eq!(read_ready_byte(bus), 0x90u8.wrapping_add(offset as u8));
    }
    let result = read_result(bus);
    assert_eq!(
        result[..2],
        [END_OF_CYLINDER[0], END_OF_CYLINDER[1] | ST1_NO_DATA],
        "the records differ from the counted sector numbers"
    );
}

#[test]
fn external_interface_select_returns_open_bus_then_built_in() {
    let mut machine = machine_with_disk(Pc6000Model::Pc6601, vec![make_sector(1, 1, 0)]);
    let bus = &mut machine.bus;

    // Selecting the external intelligent unit (port 0xB1 bit 2) masks the
    // built-in data port.
    bus.io_write(0xB1, 0x04);
    assert_eq!(bus.io_read(0xDC).0, 0xFF, "external select reads open bus");

    // Returning to the built-in interface restores normal PIO operation.
    bus.io_write(0xB1, 0x00);
    issue_read(bus, 1);
    assert_eq!(read_ready_byte(bus), 0x00, "built-in drive streams again");
}

/// Bytes of the buffer read program that wait for the interrupt line.
const WAIT_FOR_INTERRUPT: [u8; 6] = [
    0xDB, 0xB2, // IN A, (0xB2)
    0x0F, // RRCA
    0x30, 0xFB, // JR NC, -5
    0x00, // NOP
];

/// Work RAM address of the sector that a program reads.
const PROGRAM_BUFFER: u16 = 0xD000;

/// Work RAM address of the result bytes that a program reads.
const PROGRAM_RESULT: u16 = 0xD200;

/// Appends the output of `value` to `port`.
fn emit_output(program: &mut Vec<u8>, port: u8, value: u8) {
    program.extend([0x3E, value, 0xD3, port]);
}

/// Appends a loop that sends `bytes` to the data port with the RQM handshake.
fn emit_command(program: &mut Vec<u8>, bytes: &[u8]) {
    for &value in bytes {
        program.extend([
            0xDB, 0xDC, // IN A, (0xDC)
            0x07, // RLCA
            0x30, 0xFB, // JR NC, -5
        ]);
        emit_output(program, 0xDD, value);
    }
}

/// Builds a machine whose main CPU reads sector 1 of the disk into work RAM and
/// then stores the result bytes. The spindle is at full speed. `crt_on` lets the
/// video circuit hold the bus.
fn machine_with_program(model: Pc6000Model, buffer_mode: bool, crt_on: bool) -> Pc6000Machine {
    let [buffer_low, buffer_high] = PROGRAM_BUFFER.to_le_bytes();
    let [result_low, result_high] = PROGRAM_RESULT.to_le_bytes();
    let mut program = vec![0xF3]; // DI
    if !crt_on {
        emit_output(&mut program, 0x93, 0x02);
    }
    if buffer_mode {
        emit_command(&mut program, &[0x03, 0xBF, 0x26]);
        emit_output(&mut program, 0xDA, 0x0E);
        emit_command(&mut program, &[0x46, 0, 0, 0, 1, 1, 16, 0x14, 0xFF]);
        program.extend(WAIT_FOR_INTERRUPT);
        program.extend([
            0x21,
            buffer_low,
            buffer_high, // LD HL, buffer
            0x01,
            0xD0,
            0x00, // LD BC, 0x00D0
            0xED,
            0x78, // IN A, (C)
            0x77, // LD (HL), A
            0x23, // INC HL
            0x04, // INC B
            0x20,
            0xF9, // JR NZ, -7
        ]);
    } else {
        emit_command(&mut program, &[0x03, 0xBF, 0x27]);
        emit_command(&mut program, &[0x46, 0, 0, 0, 1, 1, 1, 0x14, 0xFF]);
        program.extend([
            0x21,
            buffer_low,
            buffer_high, // LD HL, buffer
            0x01,
            0xDD,
            0x00, // LD BC, 0x00DD
            0xDB,
            0xDC, // IN A, (0xDC)
            0x07, // RLCA
            0x30,
            0xFB, // JR NC, -5
            0xED,
            0xA2, // INI
            0x20,
            0xF7, // JR NZ, -9
        ]);
        program.extend(WAIT_FOR_INTERRUPT);
    }
    program.extend([
        0x21,
        result_low,
        result_high, // LD HL, result
        0x06,
        0x07, // LD B, 7
        0xDB,
        0xDC, // IN A, (0xDC)
        0x07, // RLCA
        0x30,
        0xFB, // JR NC, -5
        0xDB,
        0xDD, // IN A, (0xDD)
        0x77, // LD (HL), A
        0x23, // INC HL
        0x10,
        0xF5, // DJNZ -11
        0x18,
        0xFE, // JR $
    ]);

    let mut machine = build_machine_with_synthetic_roms(model, |roms| {
        let rom = if model.is_sr() {
            &mut roms.system_rom1.as_mut().unwrap()[0x8000..]
        } else {
            &mut roms.basic.as_mut().unwrap()[..]
        };
        rom[..program.len()].copy_from_slice(&program);
    });
    let sectors = vec![make_sector(1, 1, 0x30)];
    let image = synthetic_d88("PROGRAM", D88MediaType::Disk1D, sectors);
    machine.bus.insert_floppy(0, image, None);
    start_motor(&mut machine.bus);
    machine
}

/// Runs the program of a machine to its end and returns the sector and the
/// result bytes in work RAM.
fn run_program(machine: &mut Pc6000Machine) -> (Vec<u8>, Vec<u8>) {
    let budget = u64::from(machine.bus.cpu_clock_hz()) / 2;
    machine.run_for(budget);
    let read = |address: u16, length: u16| -> Vec<u8> {
        (address..address + length)
            .map(|address| machine.bus.peek_byte(address))
            .collect()
    };
    (read(PROGRAM_BUFFER, 256), read(PROGRAM_RESULT, 7))
}

/// A program on the main CPU reads a sector. The CPU keeps up with the data rate
/// while the display is blanked. The sector buffer also works while the video
/// circuit holds the bus.
#[test]
fn main_cpu_program_reads_a_sector() {
    let sector = make_sector(1, 1, 0x30).data;
    for model in [Pc6000Model::Pc6601, Pc6000Model::Pc6601Sr] {
        for (buffer_mode, crt_on, expected) in [
            (true, true, [0, 0, 0, 0, 0, 2, 1]),
            (true, false, [0, 0, 0, 0, 0, 2, 1]),
            (false, false, [0x40, 0x80, 0, 0, 0, 1, 1]),
        ] {
            let mut machine = machine_with_program(model, buffer_mode, crt_on);
            let (data, result) = run_program(&mut machine);
            assert_eq!(result, expected, "{model:?} {buffer_mode} {crt_on}");
            assert_eq!(data, sector, "{model:?} {buffer_mode} {crt_on}");
        }
    }
}
