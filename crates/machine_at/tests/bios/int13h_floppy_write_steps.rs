//! INT 13h diskette calls that change the disk or select its media: writes and
//! formats with their time, their data on the disk and their ends without a
//! transfer, the disk change check and the DASD types, a save state in the middle
//! of a call and a V86 monitor.

use common::{
    Bus as _, Cpu as _, Machine as _, NoTrace, TraceAccessKind, TraceAddressSpace, TraceContext,
    TraceEvent, TraceSink,
};
use machine_at::{AtBootDevice, AtMachine, AtModel, LoadedRoms};

use super::{
    FLOPPY_360K_SIZE, FLOPPY_720K_SIZE, FLOPPY_1200K_SIZE, FLOPPY_1440K_SIZE, RESULT, TEST_CODE,
    create_machine_dx50, harness, inject_and_run, insert_arrived_floppy,
    int13h_floppy_steps::{
        BDA_CYLINDERS, BDA_FLOPPY_RESULTS, BDA_FLOPPY_STATUS, BDA_MEDIA_STATES, BDA_MOTOR_COUNT,
        BDA_MOTOR_STATUS, BUFFER, BUFFER_OFFSET, BUFFER_SEGMENT, CYCLES_PER_MILLISECOND,
        CallRegisters, FLAGS_INTERRUPT, GUEST_PARAMETER_TABLE, INTERRUPT_TIMEOUT_MILLISECONDS,
        MOTOR_START_MILLISECONDS, PARAMETER_TABLE, PARAMETER_TABLE_VECTOR,
        POSITIONING_MILLISECONDS, REVOLUTION_MILLISECONDS, SECTOR_SIZE, V86_PORTS, assert_time,
        booted_machine, close_irq6, install_parameter_table, machine_with_empty_drive,
        machine_with_stopped_motor, make_call_code, make_v86_call, read_returned, run_call,
        run_to_halt,
    },
    make_halt_boot_hdd, make_pattern_floppy, make_pattern_floppy_data, read_ivt_vector,
    read_ram_u8, read_ram_u16,
    v86_monitor::run_under_v86_monitor,
    write_bytes,
};

/// Write of the sector 2 on cylinder 0 and head 0.
const WRITE_SECTOR: CallRegisters = (0x0301, 0x0002, 0x0000);
/// Format of the track on cylinder 5 and head 0 of a 1.44 MB disk.
const FORMAT_TRACK: CallRegisters = (0x0512, 0x0500, 0x0000);
/// Sector size code of 512 byte sectors.
const SIZE_CODE_512: u8 = 2;
/// Fill byte of the ROM parameter table.
const FILL_BYTE: u8 = 0xF6;
/// Index of the head settle time in the parameter table.
const TABLE_HEAD_SETTLE: usize = 9;
/// Index of the motor start time in the parameter table.
const TABLE_MOTOR_START: usize = 10;

/// Index of the last sector of a track in the parameter table.
const TABLE_LAST_SECTOR: usize = 4;
/// Index of the format gap length in the parameter table.
const TABLE_FORMAT_GAP: usize = 7;
/// BIOS data area: diskette media control.
const BDA_MEDIA_CONTROL: u32 = 0x48B;
/// Format of the track on cylinder 5 and head 0 of a 720 KB disk.
const FORMAT_9_SECTORS: CallRegisters = (0x0509, 0x0500, 0x0000);
/// Data rate register value of 250 kbps.
const RATE_250_KBPS: u64 = 2;
/// Port of the data rate register.
const DATA_RATE_PORT: u64 = 0x3F7;

/// Writes bytes into the guest RAM of a machine with any trace sink.
fn write_ram<T: TraceSink>(machine: &mut AtMachine<T>, address: u32, bytes: &[u8]) {
    for (offset, &byte) in bytes.iter().enumerate() {
        machine.bus.write_byte(address + offset as u32, byte);
    }
}

/// Returns `count` sectors of data that no pattern floppy holds.
fn make_payload(count: usize, seed: usize) -> Vec<u8> {
    (0..count * SECTOR_SIZE)
        .map(|index| (index * 7 + index / SECTOR_SIZE * 31 + seed) as u8)
        .collect()
}

/// Returns the sector IDs of a track with ascending sector numbers.
fn make_sector_ids(cylinder: u8, head: u8, sectors: u8, size_code: u8) -> Vec<u8> {
    (1..=sectors)
        .flat_map(|sector| [cylinder, head, sector, size_code])
        .collect()
}

/// Writes the sector IDs of the track that `registers` format into the buffer.
fn place_sector_ids(machine: &mut AtMachine<NoTrace>, registers: CallRegisters) {
    let [sectors, _] = registers.0.to_le_bytes();
    let [_, cylinder] = registers.1.to_le_bytes();
    let [_, head] = registers.2.to_le_bytes();
    let ids = make_sector_ids(cylinder, head, sectors, SIZE_CODE_512);
    write_bytes(machine, BUFFER, &ids);
}

/// Returns the bytes of the disk in drive 0.
fn disk_bytes(machine: &AtMachine<NoTrace>) -> Vec<u8> {
    machine.bus.floppy_image_bytes(0).expect("a mounted disk")
}

/// Returns the buffer.
fn read_buffer(machine: &AtMachine<NoTrace>, count: usize) -> Vec<u8> {
    (0..count as u32)
        .map(|offset| read_ram_u8(machine, BUFFER + offset))
        .collect()
}

/// Runs a call that must succeed and returns its time in milliseconds.
fn run_successful_call(machine: &mut AtMachine<NoTrace>, registers: CallRegisters) -> f64 {
    let (returned, milliseconds) = run_call(machine, registers);
    assert_eq!(
        (returned.ax, returned.carry()),
        (registers.0 & 0x00FF, false),
        "{registers:04X?}"
    );
    milliseconds
}

/// Builds a machine with a stopped motor, a 1.44 MB pattern floppy and its
/// parameter table.
fn machine_for_writes() -> AtMachine<NoTrace> {
    let mut machine = machine_with_stopped_motor();
    install_parameter_table(&mut machine, PARAMETER_TABLE);
    machine
}

/// Builds a machine with a stopped motor and a write-protected 1.44 MB disk.
fn machine_with_protected_disk() -> AtMachine<NoTrace> {
    let mut machine = machine_for_writes();
    let mut disk = make_pattern_floppy(FLOPPY_1440K_SIZE);
    disk.write_protected = true;
    insert_arrived_floppy(&mut machine, 0, disk);
    let (returned, _) = run_call(&mut machine, (0x0201, 0x0002, 0x0000));
    assert_eq!(returned.ax, 0x0600);
    let _ = run_successful_call(&mut machine, (0x0201, 0x0002, 0x0000));
    machine
}

#[test]
fn a_write_waits_for_the_motor_and_a_second_write_only_for_the_sector() {
    let mut machine = machine_for_writes();
    let payload = make_payload(1, 0x11);
    write_bytes(&mut machine, BUFFER, &payload);
    let first = run_successful_call(&mut machine, WRITE_SECTOR);
    let latest = 2.0 * REVOLUTION_MILLISECONDS;
    assert_time(first, MOTOR_START_MILLISECONDS, latest, "stopped motor");
    assert!(disk_bytes(&machine)[SECTOR_SIZE..2 * SECTOR_SIZE] == payload);

    // The sector starts one revolution after its last pass.
    let second = run_successful_call(&mut machine, WRITE_SECTOR);
    let start = REVOLUTION_MILLISECONDS - 5.0;
    assert_time(second, start, 10.0, "running motor");
}

/// The track runs from one index pulse to the next one.
#[test]
fn a_format_waits_for_the_motor_and_takes_a_revolution_from_the_index() {
    let mut machine = machine_for_writes();
    place_sector_ids(&mut machine, FORMAT_TRACK);
    let first = run_successful_call(&mut machine, FORMAT_TRACK);
    let start = MOTOR_START_MILLISECONDS + REVOLUTION_MILLISECONDS;
    let span = REVOLUTION_MILLISECONDS + POSITIONING_MILLISECONDS;
    assert_time(first, start, span, "stopped motor");

    let second = run_successful_call(&mut machine, FORMAT_TRACK);
    let start = REVOLUTION_MILLISECONDS;
    assert_time(
        second,
        start,
        REVOLUTION_MILLISECONDS + 5.0,
        "running motor",
    );
}

/// The table holds eighths of a second. A write and a format wait at least eight.
/// A read waits at least five.
#[test]
fn a_write_and_a_format_wait_at_least_one_second_for_the_motor() {
    for (eighths, registers, start) in [
        (0u8, (0x0201, 0x0002, 0x0000), 625.0),
        (0, WRITE_SECTOR, 1000.0),
        (5, WRITE_SECTOR, 1000.0),
        (16, WRITE_SECTOR, 2000.0),
        (0, FORMAT_TRACK, 1000.0 + REVOLUTION_MILLISECONDS),
        (16, FORMAT_TRACK, 2000.0 + REVOLUTION_MILLISECONDS),
    ] {
        let mut machine = machine_for_writes();
        let mut table = PARAMETER_TABLE;
        table[TABLE_MOTOR_START] = eighths;
        install_parameter_table(&mut machine, table);
        place_sector_ids(&mut machine, FORMAT_TRACK);
        let milliseconds = run_successful_call(&mut machine, registers);
        let span = REVOLUTION_MILLISECONDS + POSITIONING_MILLISECONDS;
        let label = format!("{registers:04X?} with {eighths} eighths");
        assert_time(milliseconds, start, span, &label);
    }
}

/// A write and a format on a protected disk end directly after the head settle
/// time. The time of the table applies when it is above zero.
#[test]
fn a_write_without_a_settle_time_waits_the_time_of_the_drive() {
    for (size, minimum) in [
        (FLOPPY_360K_SIZE, 20u8),
        (FLOPPY_720K_SIZE, 20),
        (FLOPPY_1200K_SIZE, 15),
        (FLOPPY_1440K_SIZE, 15),
    ] {
        let mut machine = create_machine_dx50();
        let mut disk = make_pattern_floppy(size);
        disk.write_protected = true;
        machine
            .bus
            .insert_floppy(0, disk, None)
            .expect("insert protected floppy");
        boot_to_halt!(machine);
        for (registers, ax) in [
            ((0x0509, 0x0000, 0x0000), 0x0309),
            ((0x0301, 0x0001, 0x0000), 0x0300),
        ] {
            let label = format!("{size} bytes, {:04X}h", registers.0);
            let mut time = |cylinder: u16, settle_milliseconds: u8| {
                let mut table = PARAMETER_TABLE;
                table[TABLE_HEAD_SETTLE] = settle_milliseconds;
                install_parameter_table(&mut machine, table);
                let registers = (registers.0, registers.1 | cylinder << 8, registers.2);
                let (returned, milliseconds) = run_call(&mut machine, registers);
                assert_eq!(returned.ax, ax, "{label}");
                milliseconds
            };
            let _ = time(10, 1);
            let shortest = time(20, 1);
            let settle = f64::from(minimum) - 1.0;
            assert_time(time(10, 0) - shortest, settle - 0.5, 2.0, &label);
            assert_time(time(20, 50) - shortest, 48.5, 4.0, &label);
        }
    }
}

#[test]
fn a_write_goes_on_with_head_1_after_the_last_sector() {
    const FIRST_SECTOR: usize = 8 * 36 + 16;
    let mut machine = machine_for_writes();
    let mut expected = disk_bytes(&machine);
    let payload = make_payload(5, 0x23);
    write_bytes(&mut machine, BUFFER, &payload);

    // Two sectors of head 0 and three of head 1. AL counts the sectors of head 0.
    let (returned, _) = run_call(&mut machine, (0x0305, 0x0811, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0002, false));
    let results = [3, 4, 5, 6].map(|index| read_ram_u8(&machine, BDA_FLOPPY_RESULTS + index));
    assert_eq!(results, [8, 1, 4, SIZE_CODE_512], "end position");
    let start = FIRST_SECTOR * SECTOR_SIZE;
    expected[start..start + payload.len()].copy_from_slice(&payload);
    assert!(disk_bytes(&machine) == expected, "disk");
}

#[test]
fn a_write_and_a_format_on_a_protected_disk_end_with_status_03() {
    let mut machine = machine_with_protected_disk();
    let expected = disk_bytes(&machine);
    for (registers, ax) in [((0x0301, 0x0501, 0x0000), 0x0300), (FORMAT_TRACK, 0x0312)] {
        place_sector_ids(&mut machine, FORMAT_TRACK);
        let (returned, milliseconds) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        assert_time(milliseconds, 0.0, POSITIONING_MILLISECONDS, "protected");
        let results = [0, 1].map(|index| read_ram_u8(&machine, BDA_FLOPPY_RESULTS + index));
        assert_eq!(results, [0x40, 0x02], "ST0 and ST1");
        assert_eq!(read_ram_u8(&machine, BDA_CYLINDERS), 5, "40:94");
        assert!(disk_bytes(&machine) == expected, "disk");
    }
}

/// The table selects eight sectors of 1024 bytes, their gap and the fill byte.
#[test]
fn a_format_takes_the_layout_of_the_parameter_table() {
    const SIZE_CODE_1024: u8 = 3;
    const SECTORS: u8 = 8;
    const TABLE_FILL_BYTE: u8 = 0x5C;
    let mut machine = machine_for_writes();
    let mut table = PARAMETER_TABLE;
    table[3] = SIZE_CODE_1024;
    table[4] = SECTORS;
    table[5] = 0x35;
    table[7] = 0x74;
    table[8] = TABLE_FILL_BYTE;
    install_parameter_table(&mut machine, table);
    let ids = make_sector_ids(5, 0, SECTORS, SIZE_CODE_1024);
    write_bytes(&mut machine, BUFFER, &ids);
    let _ = run_successful_call(&mut machine, (0x0508, 0x0500, 0x0000));

    let length = usize::from(SECTORS) * 1024;
    write_bytes(&mut machine, BUFFER, &vec![0; length]);
    let _ = run_successful_call(&mut machine, (0x0208, 0x0501, 0x0000));
    let buffer = read_buffer(&machine, length);
    assert!(buffer.iter().all(|&byte| byte == TABLE_FILL_BYTE), "fill");
    let (returned, _) = run_call(&mut machine, (0x0201, 0x0509, 0x0000));
    assert_eq!(returned.ax, 0x0400, "sector 9");
}

/// Formats the first, a middle and the last cylinder of a disk, fills them with
/// data and reads them back. AH=18h selects the media and its parameter table
/// before the format.
fn check_format_and_fill(size: usize, cylinders: u8, sectors: u8) {
    let label = format!("{size} bytes");
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_floppy(0, make_pattern_floppy(size), None)
        .expect("insert pattern floppy");
    boot_to_halt!(machine);
    let media = u16::from(cylinders - 1) << 8 | u16::from(sectors);
    let (returned, _) = run_call(&mut machine, (0x1800, media, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0000, false), "{label}");
    let table = u32::from(returned.es) * 16 + u32::from(returned.di);
    let table = std::array::from_fn(|index| read_ram_u8(&machine, table + index as u32));
    install_parameter_table(&mut machine, table);

    let mut expected = disk_bytes(&machine);
    let track_size = usize::from(sectors) * SECTOR_SIZE;
    let tracks = [0, cylinders / 2, cylinders - 1]
        .into_iter()
        .flat_map(|cylinder| [(cylinder, 0u8), (cylinder, 1)])
        .map(|(cylinder, head)| {
            let start = (usize::from(cylinder) * 2 + usize::from(head)) * track_size;
            (u16::from(cylinder) << 8, u16::from(head) << 8, start)
        });
    for (cylinder, head, start) in tracks.clone() {
        let format = (0x0500 | u16::from(sectors), cylinder, head);
        place_sector_ids(&mut machine, format);
        let _ = run_successful_call(&mut machine, format);
        expected[start..][..track_size].fill(FILL_BYTE);
    }
    assert!(disk_bytes(&machine) == expected, "{label}: formatted");

    for (cylinder, head, start) in tracks.clone() {
        let payload = make_payload(usize::from(sectors), start / track_size * 13);
        write_bytes(&mut machine, BUFFER, &payload);
        let write = (0x0300 | u16::from(sectors), cylinder | 1, head);
        let _ = run_successful_call(&mut machine, write);
        expected[start..][..track_size].copy_from_slice(&payload);
    }
    assert!(disk_bytes(&machine) == expected, "{label}: filled");
    for (cylinder, head, start) in tracks {
        write_bytes(&mut machine, BUFFER, &vec![0; track_size]);
        let read = (0x0200 | u16::from(sectors), cylinder | 1, head);
        let _ = run_successful_call(&mut machine, read);
        let track = &expected[start..][..track_size];
        assert!(read_buffer(&machine, track_size) == track, "{label}");
    }
}

#[test]
fn a_formatted_and_filled_360k_disk_reads_back() {
    check_format_and_fill(FLOPPY_360K_SIZE, 40, 9);
}

#[test]
fn a_formatted_and_filled_720k_disk_reads_back() {
    check_format_and_fill(FLOPPY_720K_SIZE, 80, 9);
}

#[test]
fn a_formatted_and_filled_1200k_disk_reads_back() {
    check_format_and_fill(FLOPPY_1200K_SIZE, 80, 15);
}

#[test]
fn a_formatted_and_filled_1440k_disk_reads_back() {
    check_format_and_fill(FLOPPY_1440K_SIZE, 80, 18);
}

/// Saves the state at several times of a call, ends the call and compares the end
/// of the restored machine. A restore keeps the bytes of the disk. The old bytes
/// go back to the disk before it. `rewrite` names the sectors that the call
/// changes.
fn check_state_in_the_middle(
    registers: CallRegisters,
    buffer: &[u8],
    changed: std::ops::Range<usize>,
    rewrite: CallRegisters,
    times: &[u64],
) {
    for &milliseconds in times {
        let mut machine = machine_for_writes();
        let before = disk_bytes(&machine);
        write_bytes(&mut machine, BUFFER, buffer);
        let code = make_call_code(registers, FLAGS_INTERRUPT);
        inject_and_run(&mut machine, &code, &[], 0);
        machine.run_for(milliseconds * CYCLES_PER_MILLISECOND);
        assert!(!machine.cpu.halted(), "{milliseconds} ms");
        let state = machine.capture_state().expect("the capture succeeds");

        let expected_time = run_to_halt(&mut machine);
        let expected = read_returned(&machine);
        assert_eq!(expected.ax, registers.0 & 0x00FF, "{milliseconds} ms");
        let expected_disk = disk_bytes(&machine);
        assert!(expected_disk[changed.clone()] != before[changed.clone()]);
        let expected_state = machine.capture_state().expect("the capture succeeds");

        write_bytes(&mut machine, BUFFER, &before[changed.clone()]);
        let _ = run_successful_call(&mut machine, rewrite);
        assert!(
            disk_bytes(&machine) == before,
            "{milliseconds} ms: old bytes"
        );
        machine.restore_state(&state).expect("the restore succeeds");
        assert!(
            disk_bytes(&machine) == before,
            "{milliseconds} ms: old bytes after the restore"
        );
        assert!(!machine.cpu.halted(), "{milliseconds} ms");
        let time = run_to_halt(&mut machine);
        assert_eq!(time, expected_time, "{milliseconds} ms");
        assert_eq!(read_returned(&machine), expected, "{milliseconds} ms");
        assert!(
            disk_bytes(&machine) == expected_disk,
            "{milliseconds} ms: disk"
        );
        let state = machine.capture_state().expect("the capture succeeds");
        assert!(
            state.payload() == expected_state.payload(),
            "{milliseconds} ms: the restored machine diverged"
        );
    }
}

/// The motor start, the head movement and the transfer.
#[test]
fn a_state_in_the_middle_of_a_write_resumes_to_the_same_disk() {
    let first = (10 * 36 + 18) * SECTOR_SIZE;
    let payload = make_payload(9, 0x35);
    check_state_in_the_middle(
        (0x0309, 0x0A01, 0x0100),
        &payload,
        first..first + payload.len(),
        (0x0309, 0x0A01, 0x0100),
        &[0, 1, 500, 1001, 1020, 1060, 1100],
    );
}

/// The motor start, the head movement, the wait for the index and the track.
#[test]
fn a_state_in_the_middle_of_a_format_resumes_to_the_same_disk() {
    let first = 10 * 36 * SECTOR_SIZE;
    check_state_in_the_middle(
        (0x0512, 0x0A00, 0x0000),
        &make_sector_ids(10, 0, 18, SIZE_CODE_512),
        first..first + 18 * SECTOR_SIZE,
        (0x0312, 0x0A01, 0x0000),
        &[0, 500, 1001, 1020, 1060, 1100, 1200, 1240],
    );
}

/// The disk leaves during the motor start, the head movement, the wait for the
/// rotation and the transfer. The last case cuts the data of a sector.
#[test]
fn an_eject_during_a_write_and_a_format_ends_with_an_error() {
    for registers in [(0x0312, 0x0A01, 0x0000), (0x0512, 0x0A00, 0x0000)] {
        for (milliseconds, status) in [(500, 0x80), (1020, 0x80), (1100, 0x80), (1200, 0x20)] {
            let label = format!("{registers:04X?} at {milliseconds} ms");
            let mut machine = machine_for_writes();
            place_sector_ids(&mut machine, (0x0512, 0x0A00, 0x0000));
            let code = make_call_code(registers, FLAGS_INTERRUPT);
            inject_and_run(&mut machine, &code, &[], 0);
            machine.run_for(milliseconds * CYCLES_PER_MILLISECOND);
            assert!(!machine.cpu.halted(), "{label}");
            machine.bus.eject_floppy(0);
            let rest = run_to_halt(&mut machine);
            let limit = INTERRUPT_TIMEOUT_MILLISECONDS + 600.0;
            assert_time(rest, 0.0, limit, &label);
            let returned = read_returned(&machine);
            assert_eq!(returned.ax >> 8, status, "{label}");
            assert!(returned.carry(), "{label}");
            let (returned, _) = run_call(&mut machine, WRITE_SECTOR);
            assert_eq!(returned.ax, 0x8000, "{label}");
        }
    }
}

#[test]
fn an_empty_drive_ends_a_write_and_a_format_with_a_timeout() {
    for (registers, ax) in [(WRITE_SECTOR, 0x8000), (FORMAT_TRACK, 0x8012)] {
        let mut machine = machine_with_empty_drive();
        let (returned, milliseconds) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        let start = MOTOR_START_MILLISECONDS;
        assert_time(milliseconds, start, POSITIONING_MILLISECONDS, "stopped");
        let (returned, milliseconds) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        assert_time(milliseconds, 0.0, POSITIONING_MILLISECONDS, "running");
    }
}

/// The first call after the change leaves the new disk.
#[test]
fn a_disk_change_ends_a_write_and_a_format_before_the_disk_changes() {
    for (registers, ax) in [(WRITE_SECTOR, 0x0600), (FORMAT_TRACK, 0x0612)] {
        let mut machine = machine_for_writes();
        insert_arrived_floppy(&mut machine, 0, make_pattern_floppy(FLOPPY_1440K_SIZE));
        place_sector_ids(&mut machine, FORMAT_TRACK);
        let (returned, _) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        assert!(disk_bytes(&machine) == make_pattern_floppy_data(FLOPPY_1440K_SIZE));
        // The reset of the controller clears the write bit.
        assert_eq!(read_ram_u8(&machine, BDA_MOTOR_STATUS), 0x01, "40:3F");
        let _ = run_successful_call(&mut machine, registers);
        assert!(disk_bytes(&machine) != make_pattern_floppy_data(FLOPPY_1440K_SIZE));
    }
}

#[test]
fn a_write_of_a_missing_sector_ends_after_two_revolutions() {
    let mut machine = machine_for_writes();
    let _ = run_successful_call(&mut machine, WRITE_SECTOR);
    let (returned, milliseconds) = run_call(&mut machine, (0x0301, 0x001E, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0400, true));
    let start = REVOLUTION_MILLISECONDS;
    assert_time(milliseconds, start, start + 10.0, "search");
}

#[test]
fn a_lost_interrupt_ends_a_write_and_a_format_with_a_timeout() {
    for (registers, ax) in [(WRITE_SECTOR, 0x8000), ((0x0512, 0x0000, 0x0000), 0x8012)] {
        let mut machine = machine_for_writes();
        let _ = run_successful_call(&mut machine, WRITE_SECTOR);
        close_irq6(&mut machine);
        let (returned, milliseconds) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        let start = INTERRUPT_TIMEOUT_MILLISECONDS - 1.0;
        assert_time(milliseconds, start, 10.0, "time-out");
    }
}

/// The disk change check and a DASD type leave the bit of the last transfer.
#[test]
fn the_motor_status_shows_a_write_until_the_next_read_or_reset() {
    let mut machine = machine_for_writes();
    for (registers, motor_status) in [
        (WRITE_SECTOR, 0x81),
        ((0x1600, 0x0000, 0x0000), 0x81),
        ((0x1704, 0x0000, 0x0000), 0x81),
        ((0x1800, 0x4F12, 0x0000), 0x81),
        ((0x0201, 0x0002, 0x0000), 0x01),
        ((0x1600, 0x0000, 0x0000), 0x01),
        ((0x0512, 0x0000, 0x0000), 0x81),
        ((0x0401, 0x0002, 0x0000), 0x01),
        (WRITE_SECTOR, 0x81),
        ((0x0000, 0x0000, 0x0000), 0x01),
    ] {
        place_sector_ids(&mut machine, (0x0512, 0x0000, 0x0000));
        let (returned, _) = run_call(&mut machine, registers);
        assert!(!returned.carry(), "{registers:04X?}");
        let actual = read_ram_u8(&machine, BDA_MOTOR_STATUS);
        assert_eq!(actual, motor_status, "{registers:04X?}");
    }
}

/// The check starts the motor, reads the line and leaves the change pending.
#[test]
fn a_disk_change_check_starts_the_motor_and_leaves_the_change() {
    const CHECK: CallRegisters = (0x1600, 0x0000, 0x0000);
    let mut machine = machine_for_writes();
    let (returned, milliseconds) = run_call(&mut machine, CHECK);
    assert_eq!((returned.ax, returned.carry()), (0x0000, false));
    assert_time(milliseconds, MOTOR_START_MILLISECONDS, 5.0, "stopped");
    assert_eq!(read_ram_u8(&machine, BDA_MOTOR_COUNT), PARAMETER_TABLE[2]);

    insert_arrived_floppy(&mut machine, 0, make_pattern_floppy(FLOPPY_1440K_SIZE));
    for _ in 0..2 {
        let (returned, milliseconds) = run_call(&mut machine, CHECK);
        assert_eq!((returned.ax, returned.carry()), (0x0600, true));
        assert_time(milliseconds, 0.0, 5.0, "running");
    }
    let (returned, _) = run_call(&mut machine, WRITE_SECTOR);
    assert_eq!(returned.ax, 0x0600);
    let (returned, _) = run_call(&mut machine, CHECK);
    assert_eq!(returned.ax, 0x0000);
}

/// Records the values that guest code writes to the data rate register.
#[derive(Default)]
struct DataRateTrace {
    writes: Vec<u64>,
}

impl TraceSink for DataRateTrace {
    fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
        if let TraceEvent::Access(access) = event
            && access.space == TraceAddressSpace::MAIN_IO
            && access.kind == TraceAccessKind::Write
            && access.address == DATA_RATE_PORT
        {
            self.writes.extend(access.value);
        }
    }
}

/// Boots from a hard disk with a pattern floppy of `size` bytes in drive 0 and
/// records the writes to the data rate register. The change line is active.
fn machine_with_data_rate_trace(size: usize) -> AtMachine<DataRateTrace> {
    let mut machine: AtMachine<DataRateTrace> =
        harness::machine_with_roms(AtModel::At486Dx50, LoadedRoms::hle_stub_set());
    machine
        .bus
        .insert_hdd(0, make_halt_boot_hdd(), None)
        .expect("insert boot hard disk");
    machine.bus.set_boot_device(AtBootDevice::HddFirst);
    machine
        .bus
        .insert_floppy(0, make_pattern_floppy(size), None)
        .expect("insert pattern floppy");
    boot_to_halt!(machine);
    let vector = GUEST_PARAMETER_TABLE.to_le_bytes();
    write_ram(&mut machine, PARAMETER_TABLE_VECTOR, &vector);
    machine
}

/// Runs a call. Returns AX and the values that it wrote to the data rate register.
fn run_traced_call(
    machine: &mut AtMachine<DataRateTrace>,
    registers: CallRegisters,
) -> (u16, Vec<u64>) {
    let code = make_call_code(registers, FLAGS_INTERRUPT);
    write_ram(machine, TEST_CODE, &code);
    let mut state = cpu::I386State {
        ip: TEST_CODE as u16,
        ..Default::default()
    };
    state.set_esp(0x4000);
    machine.cpu.load_state(&state);
    machine.bus.tracer_mut().writes.clear();
    let _milliseconds = run_to_halt(machine);
    let ax = [RESULT, RESULT + 1].map(|address| machine.bus.peek_byte(address));
    let writes = std::mem::take(&mut machine.bus.tracer_mut().writes);
    (u16::from_le_bytes(ax), writes)
}

/// Parameter table of 720 KB media.
fn parameter_table_720k() -> [u8; 11] {
    let mut table = PARAMETER_TABLE;
    table[TABLE_LAST_SECTOR] = 9;
    table[TABLE_FORMAT_GAP] = 0x50;
    table
}

/// Returns the bytes of a 720 KB pattern floppy with an empty track on cylinder 5
/// and head 0.
fn pattern_720k_with_formatted_track() -> Vec<u8> {
    let mut data = make_pattern_floppy_data(FLOPPY_720K_SIZE);
    data[5 * 18 * SECTOR_SIZE..][..9 * SECTOR_SIZE].fill(FILL_BYTE);
    data
}

/// AH=18h selects 720 KB media while the change line is active. The first format
/// reports the change and clears the established bit. The second one formats at
/// 250 kbps and keeps the media state. A high density disk takes no data at this
/// rate.
#[test]
fn a_format_after_a_disk_change_keeps_the_selected_media_type() {
    const SELECT_720K: CallRegisters = (0x1800, 0x4F09, 0x0000);
    for (size, expected) in [
        (
            FLOPPY_1440K_SIZE,
            make_pattern_floppy_data(FLOPPY_1440K_SIZE),
        ),
        (FLOPPY_720K_SIZE, pattern_720k_with_formatted_track()),
    ] {
        let label = format!("{size} bytes");
        let mut machine = machine_with_data_rate_trace(size);
        write_ram(&mut machine, GUEST_PARAMETER_TABLE, &parameter_table_720k());
        let ids = make_sector_ids(5, 0, 9, SIZE_CODE_512);
        write_ram(&mut machine, BUFFER, &ids);

        let (ax, _) = run_traced_call(&mut machine, SELECT_720K);
        assert_eq!(ax, 0x0000, "{label}");
        assert_eq!(machine.bus.peek_byte(BDA_MEDIA_STATES), 0x97, "{label}");
        let (ax, writes) = run_traced_call(&mut machine, FORMAT_9_SECTORS);
        assert_eq!((ax, writes), (0x0609, vec![]), "{label}");
        assert_eq!(machine.bus.peek_byte(BDA_MEDIA_STATES), 0x87, "{label}");
        let (ax, writes) = run_traced_call(&mut machine, FORMAT_9_SECTORS);
        assert_eq!((ax, writes), (0x0009, vec![RATE_250_KBPS]), "{label}");
        assert_eq!(machine.bus.peek_byte(BDA_MEDIA_STATES), 0x87, "{label}");
        assert_eq!(machine.bus.peek_byte(BDA_MEDIA_CONTROL), 0x81, "{label}");
        let actual = machine.bus.floppy_image_bytes(0).expect("a mounted disk");
        assert!(actual == expected, "{label}: disk");
    }
}

/// The rate comes from the media state. The format writes it to the data rate
/// register and to the upper bits of 40:8B. The media state keeps its value.
#[test]
fn a_format_takes_the_data_rate_of_the_media_state() {
    let mut machine = machine_with_data_rate_trace(FLOPPY_1440K_SIZE);
    write_ram(&mut machine, GUEST_PARAMETER_TABLE, &PARAMETER_TABLE);
    let (ax, _) = run_traced_call(&mut machine, (0x0201, 0x0002, 0x0000));
    assert_eq!(ax, 0x0600);
    let ids = make_sector_ids(5, 0, 18, SIZE_CODE_512);
    write_ram(&mut machine, BUFFER, &ids);
    for (media_state, control, rate, expected_control) in [
        (0x17, 0x81, 0, 0x01),
        (0x07, 0x41, 0, 0x01),
        (0x07, 0x3F, 0, 0x3F),
        (0x97, 0x01, 2, 0x81),
        (0x97, 0x81, 2, 0x81),
        (0x61, 0x00, 1, 0x40),
    ] {
        let label = format!("{media_state:02X}h with {control:02X}h");
        write_ram(&mut machine, BDA_MEDIA_STATES, &[media_state]);
        write_ram(&mut machine, BDA_MEDIA_CONTROL, &[control]);
        let (ax, writes) = run_traced_call(&mut machine, FORMAT_TRACK);
        assert_eq!((ax, writes), (0x0012, vec![rate]), "{label}");
        let actual = machine.bus.peek_byte(BDA_MEDIA_STATES);
        assert_eq!(actual, media_state, "{label}: 40:90");
        let actual = machine.bus.peek_byte(BDA_MEDIA_CONTROL);
        assert_eq!(actual, expected_control, "{label}: 40:8B");
    }
}

/// The read that establishes a 1.44 MB disk sets 500 kbps and leaves 81h in 40:8B.
/// AH=17h then selects a 720 KB disk without a write to the data rate register.
#[test]
fn a_720k_format_after_a_1440k_read_sets_its_data_rate() {
    const READ: CallRegisters = (0x0201, 0x0002, 0x0000);
    const VERIFY_9_SECTORS: CallRegisters = (0x0409, 0x0501, 0x0000);
    let call_with_retry = |machine: &mut AtMachine<NoTrace>, registers: CallRegisters| {
        let (returned, _) = run_call(machine, registers);
        if returned.ax >> 8 == 0x06 {
            let _ = run_successful_call(machine, registers);
        } else {
            assert_eq!(returned.ax, registers.0 & 0x00FF, "{registers:04X?}");
        }
    };
    let mut machine = machine_with_empty_drive();
    insert_arrived_floppy(&mut machine, 0, make_pattern_floppy(FLOPPY_1440K_SIZE));
    call_with_retry(&mut machine, READ);
    assert_eq!(read_ram_u8(&machine, BDA_MEDIA_STATES), 0x17, "40:90");
    assert_eq!(read_ram_u8(&machine, BDA_MEDIA_CONTROL), 0x81, "40:8B");

    insert_arrived_floppy(&mut machine, 0, make_pattern_floppy(FLOPPY_720K_SIZE));
    install_parameter_table(&mut machine, parameter_table_720k());
    call_with_retry(&mut machine, (0x1704, 0x0000, 0x0000));
    place_sector_ids(&mut machine, FORMAT_9_SECTORS);
    call_with_retry(&mut machine, FORMAT_9_SECTORS);
    assert_eq!(read_ram_u8(&machine, BDA_MEDIA_STATES), 0x97, "40:90");
    assert!(disk_bytes(&machine) == pattern_720k_with_formatted_track());
    call_with_retry(&mut machine, VERIFY_9_SECTORS);
}

#[test]
fn a_format_without_a_media_state_ends_at_once_with_a_timeout() {
    let mut machine = machine_for_writes();
    write_bytes(&mut machine, BDA_MEDIA_STATES, &[0x00]);
    let (returned, milliseconds) = run_call(&mut machine, FORMAT_TRACK);
    assert_eq!((returned.ax, returned.carry()), (0x8012, true));
    assert_time(milliseconds, 0.0, 1.0, "no media state");
}

/// Drive 1 has no CMOS type.
#[test]
fn a_rejected_media_type_leaves_the_last_status() {
    let mut machine = machine_with_empty_drive();
    for (registers, ax) in [
        ((0x1800, 0x4F12, 0x0001), 0x0C00),
        ((0x1800, 0x4F63, 0x0000), 0x0C00),
        ((0x1800, 0x4F12, 0x0002), 0x0100),
    ] {
        write_bytes(&mut machine, BDA_FLOPPY_STATUS, &[0x55]);
        let (returned, _) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, true));
        let status = read_ram_u8(&machine, BDA_FLOPPY_STATUS);
        assert_eq!(status, 0x55, "{registers:04X?}");
    }
}

/// The type of a 360 KB drive needs no access to the drive. The state of the other
/// types shows whether the drive holds a disk.
#[test]
fn a_dasd_type_on_an_empty_drive_ends_with_a_timeout() {
    let mut machine = machine_with_empty_drive();
    for (registers, ax, media_state) in [
        ((0x1701, 0x0000, 0x0000), 0x0001, 0x93),
        ((0x1703, 0x0000, 0x0000), 0x8003, 0x61),
        ((0x1704, 0x0000, 0x0000), 0x8004, 0x61),
    ] {
        let (returned, _) = run_call(&mut machine, registers);
        assert_eq!((returned.ax, returned.carry()), (ax, ax > 0x00FF));
        let state = read_ram_u8(&machine, BDA_MEDIA_STATES);
        assert_eq!(state, media_state, "{registers:04X?}");
    }
}

/// The buffer of a format holds four bytes for each sector of the table.
#[test]
fn a_buffer_over_a_64k_boundary_ends_with_status_09() {
    // Buffer 3000:FFFF. The write crosses the boundary with its second byte.
    let place = |registers| {
        let mut code = make_call_code(registers, FLAGS_INTERRUPT);
        let offset = BUFFER_OFFSET.to_le_bytes();
        let position = code
            .windows(3)
            .position(|bytes| bytes == [0xBB, offset[0], offset[1]])
            .expect("MOV BX");
        code[position + 1..position + 3].copy_from_slice(&[0xFF, 0xFF]);
        code
    };
    let mut machine = machine_for_writes();
    for (registers, ax) in [(WRITE_SECTOR, 0x0900), (FORMAT_TRACK, 0x0912)] {
        inject_and_run(&mut machine, &place(registers), &[], 0);
        let _ = run_to_halt(&mut machine);
        let returned = read_returned(&machine);
        assert_eq!((returned.es, returned.bx), (BUFFER_SEGMENT, 0xFFFF));
        assert_eq!((returned.ax, returned.carry()), (ax, true));
    }
    assert!(disk_bytes(&machine) == make_pattern_floppy_data(FLOPPY_1440K_SIZE));
}

/// The V86 code writes the linear address of the buffer. The transfer reads the
/// memory.
#[test]
fn a_v86_monitor_observes_the_dma_setup_of_a_write_and_a_format() {
    const MODE: u8 = 0x4A;
    for (ax, result, count) in [(0x0302, 0x0002, 0x03FF_u16), (0x0512, 0x0012, 0x0047)] {
        let mut machine = booted_machine();
        install_parameter_table(&mut machine, PARAMETER_TABLE);
        let code = make_v86_call(&machine, ax);
        let writes = run_under_v86_monitor(&mut machine, &code, &V86_PORTS, &[]);
        assert_eq!(read_ram_u16(&machine, RESULT), result, "{ax:04X}h");
        let [count_low, count_high] = count.to_le_bytes();
        assert_eq!(
            writes,
            [
                (0x0C, MODE),
                (0x0B, MODE),
                (0x05, count_low),
                (0x05, count_high),
                (0x04, 0x94),
                (0x04, 0x57),
                (0x81, 0x03),
                (0x0A, 0x02),
            ],
            "{ax:04X}h"
        );
    }
}

/// $FDD12.SYS reads bits 5:4 of this byte as the configuration of the drive.
#[test]
fn the_unused_interrupt_vectors_point_to_the_dummy_handler() {
    let machine = booted_machine();
    for vector in [0x01, 0x4B] {
        assert_eq!(
            read_ivt_vector(&machine, vector),
            (0xF000, 0xEA97),
            "INT {vector:02X}h"
        );
    }
    assert_eq!(read_ram_u8(&machine, 0xF_EA97), 0xCF, "IRET");
}
