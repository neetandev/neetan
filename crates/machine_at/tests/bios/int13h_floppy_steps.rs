//! INT 13h diskette calls that run in steps on the floppy controller: their
//! time, the state of the caller, their ends without a transfer, a save state in
//! the middle of a call and a V86 monitor.

use common::{
    Bus as _, Cpu as _, Machine as _, NoTrace, TraceCallInterface, TraceCallPhase, TraceContext,
    TraceEvent, TraceSink, TraceValue,
};
use device::floppy::FloppyImage;
use machine_at::{AtBootDevice, AtMachine, AtModel, LoadedRoms};

use super::{
    FLOPPY_1440K_SIZE, IDLE_LOOP_CODE, RESULT, TEST_CODE, create_machine_dx50, harness,
    inject_and_run, make_halt_boot_hdd, make_pattern_floppy, make_pattern_floppy_data, read_ram_u8,
    read_ram_u16, v86_monitor::run_under_v86_monitor, write_bytes,
};

/// Cycles of one millisecond at 50 MHz.
pub(super) const CYCLES_PER_MILLISECOND: u64 = 50_000;

/// Cycles between two checks for the end of a call.
const SLICE_CYCLES: u64 = 5_000;

/// Milliseconds of one revolution of a 1.44 MB disk.
pub(super) const REVOLUTION_MILLISECONDS: f64 = 200.0;

/// Milliseconds of the motor start in the ROM parameter table.
pub(super) const MOTOR_START_MILLISECONDS: f64 = 1000.0;

/// Longest wait for an interrupt of the controller in milliseconds.
pub(super) const INTERRUPT_TIMEOUT_MILLISECONDS: f64 = 2000.0;

/// Milliseconds in which a call without a rotation wait ends: the commands and
/// short head movements.
pub(super) const POSITIONING_MILLISECONDS: f64 = 80.0;

/// Milliseconds that the longest call of a test takes.
const CALL_LIMIT_MILLISECONDS: u64 = 10_000;

/// BIOS data area: calibrated drives and interrupt flag.
const BDA_RECALIBRATE: u32 = 0x43E;
/// BIOS data area: media state of drive 0 and of drive 1.
pub(super) const BDA_MEDIA_STATES: u32 = 0x490;
/// BIOS data area: cylinder of drive 0 and of drive 1.
pub(super) const BDA_CYLINDERS: u32 = 0x494;
/// Port of the digital output register.
const DIGITAL_OUTPUT_PORT: u16 = 0x3F2;
/// BIOS data area: motor status.
pub(super) const BDA_MOTOR_STATUS: u32 = 0x43F;
/// BIOS data area: status of the last diskette operation.
pub(super) const BDA_FLOPPY_STATUS: u32 = 0x441;
/// BIOS data area: controller result bytes of the last operation.
pub(super) const BDA_FLOPPY_RESULTS: u32 = 0x442;
/// BIOS data area: motor shutoff counter.
pub(super) const BDA_MOTOR_COUNT: u32 = 0x440;
/// BIOS data area: timer ticks.
const BDA_TIMER_COUNT: u32 = 0x46C;
/// BIOS data area: status of the last hard disk operation.
const BDA_HDD_STATUS: u32 = 0x474;
/// IVT address of INT 1Eh, the diskette parameter table.
pub(super) const PARAMETER_TABLE_VECTOR: u32 = 0x1E * 4;
/// Address of a parameter table in guest RAM.
pub(super) const GUEST_PARAMETER_TABLE: u32 = 0x7000;
/// Parameter table of the 1.44 MB drive type.
pub(super) const PARAMETER_TABLE: [u8; 11] = [
    0xAF, 0x02, 0x25, 0x02, 0x12, 0x1B, 0xFF, 0x6C, 0xF6, 0x0F, 0x08,
];

/// Segment of the buffer.
pub(super) const BUFFER_SEGMENT: u16 = 0x3000;
/// Offset of the buffer.
pub(super) const BUFFER_OFFSET: u16 = 0x0100;
/// Linear address of the buffer.
pub(super) const BUFFER: u32 = 0x3_0100;

/// Bytes of a sector.
pub(super) const SECTOR_SIZE: usize = 512;

/// Interrupt flag in the FLAGS register.
pub(super) const FLAGS_INTERRUPT: u16 = 0x0200;
/// Flags that a call returns to its caller: OF, DF, IF, SF, ZF, AF and PF.
const CALLER_FLAGS: u16 = 0x0ED4;

/// Port of the master interrupt mask.
const MASTER_MASK_PORT: u8 = 0x21;
/// Master interrupt mask of the BIOS with IRQ 6 closed.
const MASTER_MASK_WITHOUT_IRQ6: u8 = 0xF8;

/// Registers of a call: AX, CX and DX.
pub(super) type CallRegisters = (u16, u16, u16);

/// Read of the sector 2 on cylinder 0 and head 0.
const READ_SECTOR: CallRegisters = (0x0201, 0x0002, 0x0000);

/// Registers that a call returned.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Returned {
    pub(super) ax: u16,
    flags: u16,
    cx: u16,
    dx: u16,
    pub(super) bx: u16,
    bp: u16,
    si: u16,
    pub(super) di: u16,
    pub(super) es: u16,
    ds: u16,
}

impl Returned {
    /// Returns whether the call set the carry flag.
    pub(super) fn carry(&self) -> bool {
        self.flags & 0x0001 != 0
    }
}

/// Machine code that runs INT 13h with FLAGS = `flags`, stores the returned
/// registers at `RESULT` and halts.
#[rustfmt::skip]
pub(super) fn make_call_code((ax, cx, dx): CallRegisters, flags: u16) -> Vec<u8> {
    let mut code = Vec::new();
    for (opcode, value) in [
        ([0xB8].as_slice(), BUFFER_SEGMENT),    // MOV AX, BUFFER_SEGMENT
        (&[0x8E, 0xC0, 0xB8], 0x5555),          // MOV ES, AX; MOV AX, 0x5555
        (&[0x8E, 0xD8, 0xBB], BUFFER_OFFSET),   // MOV DS, AX; MOV BX, BUFFER_OFFSET
        (&[0xBD], 0x9ABC),                      // MOV BP, 0x9ABC
        (&[0xBE], 0x1357),                      // MOV SI, 0x1357
        (&[0xBF], 0x2468),                      // MOV DI, 0x2468
        (&[0xB9], cx),                          // MOV CX, cx
        (&[0xBA], dx),                          // MOV DX, dx
        (&[0xB8], ax),                          // MOV AX, ax
        (&[0x68], flags),                       // PUSH flags
    ] {
        code.extend_from_slice(opcode);
        code.extend_from_slice(&value.to_le_bytes());
    }
    code.extend_from_slice(&[
        0x9D,                               // POPF
        0xCD, 0x13,                         // INT 0x13
        0x2E, 0xA3, 0x00, 0x06,             // MOV CS:[0x0600], AX
        0x9C,                               // PUSHF
        0x58,                               // POP AX
        0xFA,                               // CLI
        0x2E, 0xA3, 0x02, 0x06,             // MOV CS:[0x0602], AX
        0x2E, 0x89, 0x0E, 0x04, 0x06,       // MOV CS:[0x0604], CX
        0x2E, 0x89, 0x16, 0x06, 0x06,       // MOV CS:[0x0606], DX
        0x2E, 0x89, 0x1E, 0x08, 0x06,       // MOV CS:[0x0608], BX
        0x2E, 0x89, 0x2E, 0x0A, 0x06,       // MOV CS:[0x060A], BP
        0x2E, 0x89, 0x36, 0x0C, 0x06,       // MOV CS:[0x060C], SI
        0x2E, 0x89, 0x3E, 0x0E, 0x06,       // MOV CS:[0x060E], DI
        0x2E, 0x8C, 0x06, 0x10, 0x06,       // MOV CS:[0x0610], ES
        0x2E, 0x8C, 0x1E, 0x12, 0x06,       // MOV CS:[0x0612], DS
        0xF4,                               // HLT
    ]);
    code
}

/// Reads the registers that the call code stored.
pub(super) fn read_returned(machine: &AtMachine<NoTrace>) -> Returned {
    let word = |index: u32| read_ram_u16(machine, RESULT + index * 2);
    Returned {
        ax: word(0),
        flags: word(1),
        cx: word(2),
        dx: word(3),
        bx: word(4),
        bp: word(5),
        si: word(6),
        di: word(7),
        es: word(8),
        ds: word(9),
    }
}

/// Runs the machine until the CPU halts. Returns the time in milliseconds.
pub(super) fn run_to_halt<T: TraceSink>(machine: &mut AtMachine<T>) -> f64 {
    let mut cycles = 0;
    while !machine.cpu.halted() {
        cycles += machine.run_for(SLICE_CYCLES);
        assert!(
            cycles < CALL_LIMIT_MILLISECONDS * CYCLES_PER_MILLISECOND,
            "the call did not end"
        );
    }
    cycles as f64 / CYCLES_PER_MILLISECOND as f64
}

/// Runs one call with open interrupts. Returns its registers and its time in
/// milliseconds.
pub(super) fn run_call(
    machine: &mut AtMachine<NoTrace>,
    registers: CallRegisters,
) -> (Returned, f64) {
    let code = make_call_code(registers, FLAGS_INTERRUPT);
    inject_and_run(machine, &code, &[], 0);
    let milliseconds = run_to_halt(machine);
    (read_returned(machine), milliseconds)
}

/// Idles with open interrupts for a time in milliseconds.
pub(super) fn idle(machine: &mut AtMachine<NoTrace>, milliseconds: u64) {
    let cycles = milliseconds * CYCLES_PER_MILLISECOND;
    inject_and_run(machine, IDLE_LOOP_CODE, &[], cycles);
}

/// Boots a 1.44 MB pattern floppy and idles until the timer stopped the motor.
pub(super) fn machine_with_stopped_motor() -> AtMachine<NoTrace> {
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_floppy(0, make_pattern_floppy(FLOPPY_1440K_SIZE), None)
        .expect("insert pattern floppy");
    boot_to_halt!(machine);
    idle(&mut machine, 2500);
    assert_eq!(read_ram_u8(&machine, BDA_MOTOR_STATUS) & 0x0F, 0, "40:3F");
    machine
}

/// Boots from a hard disk with an empty floppy drive.
pub(super) fn machine_with_empty_drive() -> AtMachine<NoTrace> {
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_hdd(0, make_halt_boot_hdd(), None)
        .expect("insert boot hard disk");
    machine.bus.set_boot_device(AtBootDevice::HddFirst);
    boot_to_halt!(machine);
    machine
}

/// Points INT 1Eh to a parameter table in guest RAM.
pub(super) fn install_parameter_table(machine: &mut AtMachine<NoTrace>, table: [u8; 11]) {
    write_bytes(machine, GUEST_PARAMETER_TABLE, &table);
    write_bytes(
        machine,
        PARAMETER_TABLE_VECTOR,
        &GUEST_PARAMETER_TABLE.to_le_bytes(),
    );
}

/// Closes IRQ 6 in the master interrupt controller.
pub(super) fn close_irq6(machine: &mut AtMachine<NoTrace>) {
    let code = [
        0xB0,
        MASTER_MASK_WITHOUT_IRQ6,
        0xE6,
        MASTER_MASK_PORT,
        0xF4, // HLT
    ];
    inject_and_run(machine, &code, &[], CYCLES_PER_MILLISECOND);
}

/// Asserts that a time is at least `start` and below `start` plus `span`.
pub(super) fn assert_time(milliseconds: f64, start: f64, span: f64, label: &str) {
    assert!(
        (start..start + span).contains(&milliseconds),
        "{label}: {milliseconds} ms, expected {start} ms to {} ms",
        start + span
    );
}

/// Asserts that the buffer holds the sectors of the pattern floppy from the
/// linear sector number `first`.
fn assert_buffer(machine: &AtMachine<NoTrace>, address: u32, first: usize, count: usize) {
    let pattern = make_pattern_floppy_data(FLOPPY_1440K_SIZE);
    let expected = &pattern[first * SECTOR_SIZE..(first + count) * SECTOR_SIZE];
    for (offset, &byte) in expected.iter().enumerate() {
        let address = address + offset as u32;
        assert_eq!(read_ram_u8(machine, address), byte, "{address:05X}h");
    }
}

#[test]
fn a_read_waits_for_the_motor_and_a_second_read_only_for_the_sector() {
    let mut machine = machine_with_stopped_motor();
    let (returned, first) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x0001, false));
    assert_buffer(&machine, BUFFER, 1, 1);
    let latest = 2.0 * REVOLUTION_MILLISECONDS;
    assert_time(
        first,
        MOTOR_START_MILLISECONDS,
        latest,
        "after a motor start",
    );

    // The sector starts one revolution after its last pass.
    let (returned, second) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x0001, false));
    let start = REVOLUTION_MILLISECONDS - 5.0;
    assert_time(second, start, 10.0, "with a running motor");
}

#[test]
fn a_read_of_a_track_takes_its_revolution() {
    let mut machine = machine_with_stopped_motor();
    let _ = run_call(&mut machine, READ_SECTOR);
    let (returned, milliseconds) = run_call(&mut machine, (0x0212, 0x0001, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0012, false));
    assert_buffer(&machine, BUFFER, 0, 18);
    let start = 18.0 / 20.0 * REVOLUTION_MILLISECONDS;
    assert_time(milliseconds, start, 1.5 * REVOLUTION_MILLISECONDS, "track");
}

#[test]
fn a_verify_takes_the_time_of_a_read_and_leaves_the_buffer() {
    let mut machine = machine_with_stopped_motor();
    let (returned, first) = run_call(&mut machine, (0x0401, 0x0002, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0001, false));
    let latest = 2.0 * REVOLUTION_MILLISECONDS;
    assert_time(
        first,
        MOTOR_START_MILLISECONDS,
        latest,
        "after a motor start",
    );
    let (_, second) = run_call(&mut machine, (0x0401, 0x0002, 0x0000));
    let start = REVOLUTION_MILLISECONDS - 5.0;
    assert_time(second, start, 10.0, "with a running motor");
    for offset in 0..SECTOR_SIZE as u32 {
        assert_eq!(read_ram_u8(&machine, BUFFER + offset), 0, "{offset:03X}h");
    }
}

#[test]
fn a_boot_waits_for_the_motor_and_the_sector() {
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_floppy(0, make_pattern_floppy(FLOPPY_1440K_SIZE), None)
        .expect("insert pattern floppy");
    let milliseconds = run_to_halt(&mut machine);
    assert_time(milliseconds, MOTOR_START_MILLISECONDS, 1000.0, "boot");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_STATUS), 0x00, "40:41");
}

/// The table holds eighths of a second. A read waits at least five.
#[test]
fn the_motor_start_time_comes_from_the_parameter_table() {
    for (eighths, expected) in [(0u8, 625.0), (2, 625.0), (16, 2000.0)] {
        let mut machine = machine_with_stopped_motor();
        let mut table = PARAMETER_TABLE;
        table[2] = 0x40;
        table[10] = eighths;
        install_parameter_table(&mut machine, table);
        let (returned, milliseconds) = run_call(&mut machine, READ_SECTOR);
        assert_eq!(returned.ax, 0x0001, "{eighths} eighths");
        let latest = 2.0 * REVOLUTION_MILLISECONDS;
        assert_time(milliseconds, expected, latest, "motor start");
        assert_eq!(read_ram_u8(&machine, BDA_MOTOR_COUNT), 0x40, "40:40");
    }
}

/// The timer decrements the counter from 0 to FFh and stops the motor after 256
/// ticks of 54.9 ms.
#[test]
fn a_motor_off_time_of_zero_stops_the_motor() {
    let mut machine = machine_with_stopped_motor();
    let mut table = PARAMETER_TABLE;
    table[2] = 0;
    install_parameter_table(&mut machine, table);
    let (returned, _) = run_call(&mut machine, READ_SECTOR);
    assert_eq!(returned.ax, 0x0001);
    assert_eq!(read_ram_u8(&machine, BDA_MOTOR_COUNT), 0, "40:40");
    idle(&mut machine, 13_900);
    assert_eq!(read_ram_u8(&machine, BDA_MOTOR_STATUS) & 0x0F, 1, "40:3F");
    idle(&mut machine, 300);
    assert_eq!(read_ram_u8(&machine, BDA_MOTOR_STATUS) & 0x0F, 0, "40:3F");
    let digital_output = machine.bus.io_read_byte(DIGITAL_OUTPUT_PORT);
    assert_eq!(digital_output & 0xF0, 0, "motors in the DOR");
}

/// Reads sector 1 of cylinder 5 from `drive`. Asserts AX, the digital output
/// register, 40:3E, 40:3F, both media states and both cylinders. Returns the time
/// in milliseconds.
fn check_drive_read(
    machine: &mut AtMachine<NoTrace>,
    drive: u16,
    ax: u16,
    expected: [u8; 7],
    label: &str,
) -> f64 {
    let (returned, milliseconds) = run_call(machine, (0x0201, 0x0501, drive));
    let state = [
        machine.bus.io_read_byte(DIGITAL_OUTPUT_PORT),
        read_ram_u8(machine, BDA_RECALIBRATE),
        read_ram_u8(machine, BDA_MOTOR_STATUS),
        read_ram_u8(machine, BDA_MEDIA_STATES),
        read_ram_u8(machine, BDA_MEDIA_STATES + 1),
        read_ram_u8(machine, BDA_CYLINDERS),
        read_ram_u8(machine, BDA_CYLINDERS + 1),
    ];
    assert_eq!(returned.ax, ax, "{label}: AX");
    assert_eq!(state, expected, "{label}: {state:02X?}");
    milliseconds
}

/// Returns the data of the disk in `drive`: the pattern floppy in drive 0 and its
/// complement in drive 1.
fn drive_data(drive: usize) -> Vec<u8> {
    let mut data = make_pattern_floppy_data(FLOPPY_1440K_SIZE);
    if drive == 1 {
        for byte in &mut data {
            *byte = !*byte;
        }
    }
    data
}

/// Asserts that the buffer holds sector 1 of cylinder 5 from the disk in `drive`.
fn assert_drive_data(machine: &AtMachine<NoTrace>, drive: usize, label: &str) {
    let first = 5 * 36 * SECTOR_SIZE;
    let expected = &drive_data(drive)[first..first + SECTOR_SIZE];
    let buffer: Vec<u8> = (0..SECTOR_SIZE as u32)
        .map(|offset| read_ram_u8(machine, BUFFER + offset))
        .collect();
    assert!(buffer == expected, "{label}: data of drive {drive}");
}

/// Boots drive 0 with a disk in both drives and idles until the motor stopped.
fn machine_with_two_drives() -> AtMachine<NoTrace> {
    let mut machine = create_machine_dx50();
    for drive in 0..2 {
        let disk = FloppyImage::from_img_bytes(&drive_data(drive)).expect("build floppy");
        machine
            .bus
            .insert_floppy(drive, disk, None)
            .expect("insert floppy");
    }
    boot_to_halt!(machine);
    idle(&mut machine, 2500);
    machine
}

/// The disk change line of drive 1 is active from the insert before the start. Its
/// media state is 07h, not established, until the first read without a disk change.
/// The motor of a drive keeps running while the other drive works. The call that
/// reports the change leaves the buffer.
#[test]
fn both_drives_keep_their_motor_their_media_and_their_cylinder() {
    let mut machine = machine_with_two_drives();
    let state = [0x1C, 0x01, 0x01, 0x17, 0x07, 0x05, 0x00];
    let time = check_drive_read(&mut machine, 0, 0x0001, state, "drive 0");
    let motor_start = MOTOR_START_MILLISECONDS;
    assert_time(time, motor_start, 2.0 * REVOLUTION_MILLISECONDS, "drive 0");
    assert_drive_data(&machine, 0, "drive 0");

    let state = [0x3D, 0x02, 0x13, 0x17, 0x07, 0x05, 0x00];
    let time = check_drive_read(&mut machine, 1, 0x0600, state, "drive 1 changed");
    assert_time(
        time,
        motor_start,
        POSITIONING_MILLISECONDS,
        "drive 1 changed",
    );
    assert_drive_data(&machine, 0, "drive 1 changed");

    let state = [0x3D, 0x02, 0x13, 0x17, 0x17, 0x05, 0x05];
    let time = check_drive_read(&mut machine, 1, 0x0001, state, "drive 1");
    assert_time(time, 0.0, 2.0 * REVOLUTION_MILLISECONDS, "drive 1");
    assert_drive_data(&machine, 1, "drive 1");

    let state = [0x3C, 0x03, 0x03, 0x17, 0x17, 0x05, 0x05];
    let time = check_drive_read(&mut machine, 0, 0x0001, state, "drive 0 again");
    assert_time(time, 0.0, 2.0 * REVOLUTION_MILLISECONDS, "drive 0 again");
    assert_drive_data(&machine, 0, "drive 0 again");
}

#[test]
fn a_disk_change_in_one_drive_leaves_the_other_drive() {
    for (changed, kept) in [(0u16, 1u16), (1, 0)] {
        let mut machine = machine_with_two_drives();
        let _ = run_call(&mut machine, (0x0201, 0x0501, 1));
        for drive in [0, 1] {
            let (returned, _) = run_call(&mut machine, (0x0201, 0x0501, drive));
            assert_eq!(returned.ax, 0x0001, "drive {drive}");
        }
        let disk = make_pattern_floppy(FLOPPY_1440K_SIZE);
        super::insert_arrived_floppy(&mut machine, usize::from(changed), disk);

        for (drive, ax, label) in [
            (kept, 0x0001, "the other drive"),
            (changed, 0x0600, "the changed drive"),
            (kept, 0x0001, "the other drive after the change"),
            (changed, 0x0001, "the changed drive again"),
        ] {
            let (returned, _) = run_call(&mut machine, (0x0201, 0x0501, drive));
            assert_eq!(returned.ax, ax, "drive {drive}: {label}");
            let states = [0, 1].map(|index| read_ram_u8(&machine, BDA_MEDIA_STATES + index));
            let mut expected = [0x17, 0x17];
            if ax == 0x0600 || label == "the other drive after the change" {
                expected[usize::from(changed)] = 0x07;
            }
            assert_eq!(states, expected, "drive {drive}: {label}");
        }
    }
}

/// The call on an empty drive steps in and out once and waits for no sector. Its
/// time shows the settle time and the step rate of the table.
#[test]
fn the_step_rate_and_the_settle_time_come_from_the_parameter_table() {
    let mut machine = machine_with_empty_drive();
    let _ = run_call(&mut machine, READ_SECTOR);
    let mut times = [(0xAF, 15), (0xAF, 100), (0x0F, 15)].map(|(step_rate, settle)| {
        let mut table = PARAMETER_TABLE;
        table[0] = step_rate;
        table[9] = settle;
        install_parameter_table(&mut machine, table);
        let (returned, milliseconds) = run_call(&mut machine, READ_SECTOR);
        assert_eq!(returned.ax, 0x8000);
        milliseconds
    });
    let reference = times[0];
    for time in &mut times {
        *time -= reference;
    }
    assert_time(times[1], 168.0, 5.0, "two settle times of 85 ms more");
    // Two steps of 6 ms and of 16 ms. The data rate of 250 kbit/s doubles them.
    assert_time(times[2], 39.0, 5.0, "two slower steps");
}

#[test]
fn a_call_returns_the_registers_and_the_flags_of_the_caller() {
    for registers in [
        READ_SECTOR,
        (0x0401, 0x0002, 0x0000),
        (0x0000, 0x1234, 0x0000),
    ] {
        for flags in [0x0000, FLAGS_INTERRUPT, 0x0CD4, 0x0ED4] {
            let mut machine = machine_with_stopped_motor();
            let ticks = read_ram_u16(&machine, BDA_TIMER_COUNT);
            let code = make_call_code(registers, flags);
            inject_and_run(&mut machine, &code, &[], 0);
            let milliseconds = run_to_halt(&mut machine);
            let returned = read_returned(&machine);
            let expected = Returned {
                ax: if registers.0 == 0 { 0x0000 } else { 0x0001 },
                flags: returned.flags,
                cx: registers.1,
                dx: registers.2,
                bx: BUFFER_OFFSET,
                bp: 0x9ABC,
                si: 0x1357,
                di: 0x2468,
                es: BUFFER_SEGMENT,
                ds: 0x5555,
            };
            assert_eq!(returned, expected, "{registers:04X?}");
            assert_eq!(returned.flags & CALLER_FLAGS, flags, "{registers:04X?}");
            assert!(!returned.carry(), "{registers:04X?}");

            // The timer interrupt runs during the waits.
            let ticks = read_ram_u16(&machine, BDA_TIMER_COUNT) - ticks;
            let expected = (milliseconds / 54.9) as u16;
            assert!(ticks.abs_diff(expected) <= 1, "{ticks} of {expected} ticks");
        }
    }
}

#[test]
fn a_reset_takes_the_interrupt_of_the_controller() {
    let mut machine = machine_with_stopped_motor();
    let (returned, milliseconds) = run_call(&mut machine, (0x0000, 0x0000, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0000, false));
    assert_time(milliseconds, 0.5, 5.0, "reset");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_RESULTS), 0xC0, "ST0");
}

#[test]
fn a_reset_through_a_hard_disk_number_resets_the_diskette_controller() {
    let mut machine = machine_with_empty_drive();
    let (returned, _) = run_call(&mut machine, READ_SECTOR);
    assert_eq!(returned.ax, 0x8000);
    write_bytes(&mut machine, BDA_FLOPPY_RESULTS, &[0x55]);
    write_bytes(&mut machine, BDA_HDD_STATUS, &[0x55]);
    let (returned, milliseconds) = run_call(&mut machine, (0x0000, 0x0000, 0x0080));
    assert_eq!((returned.ax, returned.carry()), (0x0000, false));
    assert_time(milliseconds, 0.5, 5.0, "reset");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_RESULTS), 0xC0, "ST0");
    assert_eq!(read_ram_u8(&machine, BDA_HDD_STATUS), 0x00, "40:74");
    assert_eq!(read_ram_u8(&machine, BDA_FLOPPY_STATUS), 0x80, "40:41");
}

#[test]
fn an_empty_drive_ends_with_a_timeout() {
    let mut machine = machine_with_empty_drive();
    let (returned, milliseconds) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x8000, true));
    let start = MOTOR_START_MILLISECONDS;
    assert_time(
        milliseconds,
        start,
        POSITIONING_MILLISECONDS,
        "stopped motor",
    );
    let (returned, milliseconds) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x8000, true));
    assert_time(milliseconds, 0.0, POSITIONING_MILLISECONDS, "running motor");
}

#[test]
fn a_disk_change_ends_with_its_status_and_the_next_read_succeeds() {
    let mut machine = machine_with_stopped_motor();
    super::insert_arrived_floppy(&mut machine, 0, make_pattern_floppy(FLOPPY_1440K_SIZE));
    let (returned, milliseconds) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x0600, true));
    let start = MOTOR_START_MILLISECONDS;
    assert_time(milliseconds, start, POSITIONING_MILLISECONDS, "disk change");
    let (returned, _) = run_call(&mut machine, READ_SECTOR);
    assert_eq!((returned.ax, returned.carry()), (0x0001, false));
}

/// The disk leaves during the motor start, the head movement, the wait for the
/// first sector and the transfer. The last case cuts the data of a sector.
#[test]
fn an_eject_during_a_read_ends_with_an_error() {
    for (milliseconds, status) in [(500, 0x80), (1020, 0x80), (1100, 0x80), (1250, 0x10)] {
        let mut machine = machine_with_stopped_motor();
        let code = make_call_code((0x0212, 0x0A01, 0x0000), FLAGS_INTERRUPT);
        inject_and_run(&mut machine, &code, &[], 0);
        machine.run_for(milliseconds * CYCLES_PER_MILLISECOND);
        assert!(!machine.cpu.halted(), "{milliseconds} ms");
        machine.bus.eject_floppy(0);
        let _ = run_to_halt(&mut machine);
        let returned = read_returned(&machine);
        assert_eq!(returned.ax >> 8, status, "{milliseconds} ms");
        assert!(returned.carry(), "{milliseconds} ms");
        let (returned, _) = run_call(&mut machine, READ_SECTOR);
        assert_eq!(returned.ax, 0x8000, "{milliseconds} ms");
    }
}

#[test]
fn a_missing_sector_ends_after_two_revolutions() {
    let mut machine = machine_with_stopped_motor();
    let _ = run_call(&mut machine, READ_SECTOR);
    let (returned, milliseconds) = run_call(&mut machine, (0x0201, 0x001E, 0x0000));
    assert_eq!((returned.ax, returned.carry()), (0x0400, true));
    let start = REVOLUTION_MILLISECONDS;
    assert_time(
        milliseconds,
        start,
        REVOLUTION_MILLISECONDS + 10.0,
        "search",
    );
}

#[test]
fn a_lost_interrupt_ends_with_a_timeout() {
    for registers in [READ_SECTOR, (0x0000, 0x0000, 0x0000)] {
        let mut machine = machine_with_stopped_motor();
        let _ = run_call(&mut machine, READ_SECTOR);
        close_irq6(&mut machine);
        let (returned, milliseconds) = run_call(&mut machine, registers);
        assert_eq!(returned.ax & 0xFF00, 0x8000, "{registers:04X?}");
        assert!(returned.carry(), "{registers:04X?}");
        let start = INTERRUPT_TIMEOUT_MILLISECONDS - 1.0;
        assert_time(milliseconds, start, 10.0, "time-out");
    }
}

#[test]
fn a_state_in_the_middle_of_a_call_resumes_to_the_same_result() {
    const FIRST_SECTOR: usize = 10 * 36 + 18;
    const SECTORS: usize = 9;

    // The motor start, the head movement and the transfer.
    for milliseconds in [0, 1, 500, 1001, 1020, 1060, 1100] {
        let mut machine = machine_with_stopped_motor();
        let code = make_call_code((0x0209, 0x0A01, 0x0100), FLAGS_INTERRUPT);
        inject_and_run(&mut machine, &code, &[], 0);
        machine.run_for(milliseconds * CYCLES_PER_MILLISECOND);
        assert!(!machine.cpu.halted(), "{milliseconds} ms");
        let state = machine.capture_state().expect("the capture succeeds");

        let expected_time = run_to_halt(&mut machine);
        let expected = read_returned(&machine);
        assert_eq!((expected.ax, expected.carry()), (0x0009, false));
        assert_buffer(&machine, BUFFER, FIRST_SECTOR, SECTORS);
        let expected_state = machine.capture_state().expect("the capture succeeds");

        write_bytes(&mut machine, BUFFER, &[0xEE; SECTORS * SECTOR_SIZE]);
        machine.restore_state(&state).expect("the restore succeeds");
        assert!(!machine.cpu.halted(), "{milliseconds} ms");
        assert_eq!(
            run_to_halt(&mut machine),
            expected_time,
            "{milliseconds} ms"
        );
        assert_eq!(read_returned(&machine), expected, "{milliseconds} ms");
        assert_buffer(&machine, BUFFER, FIRST_SECTOR, SECTORS);
        let state = machine.capture_state().expect("the capture succeeds");
        assert!(
            state.payload() == expected_state.payload(),
            "{milliseconds} ms: the restored machine diverged"
        );
    }
}

/// V86 code that calls the handler of INT 13h with the buffer 3456:1234.
#[rustfmt::skip]
pub(super) fn make_v86_call(machine: &AtMachine<NoTrace>, ax: u16) -> Vec<u8> {
    let (segment, offset) = super::read_ivt_vector(machine, 0x13);
    vec![
        0xB8, 0x56, 0x34,                                   // MOV AX, 0x3456
        0x8E, 0xC0,                                         // MOV ES, AX
        0xBB, 0x34, 0x12,                                   // MOV BX, 0x1234
        0xB9, 0x02, 0x00,                                   // MOV CX, 0x0002
        0xBA, 0x00, 0x00,                                   // MOV DX, 0x0000
        0xB8, ax as u8, (ax >> 8) as u8,                    // MOV AX, ax
        0x9C,                                               // PUSHF
        0x9A, offset as u8, (offset >> 8) as u8,
        segment as u8, (segment >> 8) as u8,                // CALL FAR segment:offset
        0xA3, 0x00, 0x06,                                   // MOV [0x0600], AX
    ]
}

/// Linear address of the buffer 3456:1234.
const V86_BUFFER: u32 = 0x3_5794;

/// Ports of DMA channel 2.
pub(super) const V86_PORTS: [u16; 6] = [0x04, 0x05, 0x0A, 0x0B, 0x0C, 0x81];

/// Boots a pattern floppy and stops with a running motor.
pub(super) fn booted_machine() -> AtMachine<NoTrace> {
    let mut machine = create_machine_dx50();
    machine
        .bus
        .insert_floppy(0, make_pattern_floppy(FLOPPY_1440K_SIZE), None)
        .expect("insert pattern floppy");
    boot_to_halt!(machine);
    machine
}

/// The V86 code writes the linear address of the buffer.
#[test]
fn a_v86_monitor_observes_the_dma_setup_of_the_transfers() {
    for (ax, mode) in [(0x0202, 0x46), (0x0402, 0x42)] {
        let mut machine = booted_machine();
        let code = make_v86_call(&machine, ax);
        let writes = run_under_v86_monitor(&mut machine, &code, &V86_PORTS, &[]);
        assert_eq!(read_ram_u16(&machine, RESULT), 0x0002, "{ax:04X}h");
        assert_eq!(
            writes,
            [
                (0x0C, mode),
                (0x0B, mode),
                (0x05, 0xFF),
                (0x05, 0x03),
                (0x04, 0x94),
                (0x04, 0x57),
                (0x81, 0x03),
                (0x0A, 0x02),
            ],
            "{ax:04X}h"
        );
    }
}

/// The buffer covers two linear pages that the page table maps to other physical
/// pages.
#[test]
fn a_v86_monitor_translates_the_dma_address_of_a_read() {
    const LINEAR_PAGE: u32 = 0x3_5000;
    const PHYSICAL_PAGE: u32 = 0x5_9000;
    let mut machine = booted_machine();
    let code = make_v86_call(&machine, 0x0208);
    let pages = [
        (LINEAR_PAGE, PHYSICAL_PAGE),
        (LINEAR_PAGE + 0x1000, PHYSICAL_PAGE + 0x1000),
    ];
    let writes = run_under_v86_monitor(&mut machine, &code, &V86_PORTS, &pages);
    assert_eq!(read_ram_u16(&machine, RESULT), 0x0008, "AX");
    assert_eq!(writes[4..7], [(0x04, 0x94), (0x04, 0x57), (0x81, 0x03)]);
    assert_buffer(&machine, V86_BUFFER - LINEAR_PAGE + PHYSICAL_PAGE, 1, 8);
    for offset in 0..8 * SECTOR_SIZE as u32 {
        assert_eq!(
            read_ram_u8(&machine, V86_BUFFER + offset),
            0,
            "{offset:04X}h"
        );
    }
}

/// INT 13h and INT 40h events of a trace: phase, AX of the call and result.
#[derive(Default)]
struct DiskBiosTrace {
    events: Vec<(TraceCallPhase, u64, Option<u64>)>,
}

impl TraceSink for DiskBiosTrace {
    fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
        let TraceEvent::Call(call) = event else {
            return;
        };
        if !matches!(call.interface, TraceCallInterface::Interrupt(0x13 | 0x40)) {
            return;
        }
        let field = |name| {
            call.fields
                .iter()
                .find(|field| field.name == name)
                .and_then(|field| match field.value {
                    TraceValue::Unsigned(value) => Some(value),
                    _ => None,
                })
        };
        let function = field("function").expect("a function");
        let subfunction = field("subfunction").expect("a subfunction");
        self.events
            .push((call.phase, function << 8 | subfunction, field("result")));
    }
}

#[test]
fn a_trace_shows_one_entry_and_one_exit_of_a_call() {
    for (registers, result) in [
        (READ_SECTOR, 0x0001),
        ((0x0401, 0x001E, 0x0000), 0x0400),
        ((0x0000, 0x0000, 0x0000), 0x0000),
        ((0x0201, 0x0002, 0x0002), 0x0100),
    ] {
        let mut machine: AtMachine<DiskBiosTrace> =
            harness::machine_with_roms(AtModel::At486Dx50, LoadedRoms::hle_stub_set());
        machine
            .bus
            .insert_floppy(0, make_pattern_floppy(FLOPPY_1440K_SIZE), None)
            .expect("insert pattern floppy");
        boot_to_halt!(machine);
        *machine.bus.tracer_mut() = DiskBiosTrace::default();
        for (offset, byte) in make_call_code(registers, 0).into_iter().enumerate() {
            machine.bus.write_byte(TEST_CODE + offset as u32, byte);
        }
        let mut state = cpu::I386State {
            ip: TEST_CODE as u16,
            ..Default::default()
        };
        state.set_esp(0x4000);
        machine.cpu.load_state(&state);
        let _milliseconds = run_to_halt(&mut machine);

        let ax = u64::from(registers.0);
        assert_eq!(
            machine.bus.tracer().events,
            [
                (TraceCallPhase::Enter, ax, None),
                (TraceCallPhase::Exit, ax, Some(result)),
            ]
        );
    }
}
