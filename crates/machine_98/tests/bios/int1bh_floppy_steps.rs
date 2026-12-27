//! INT 1Bh floppy calls that run in steps on the FDC, called from guest code.

use common::{
    Bus, CpuMode, Machine, MachineModel, TraceCallInterface, TraceCallPhase, TraceContext,
    TraceEvent, TraceSink, TraceValue,
};
use device::floppy::FloppyImage;
use machine_98::Pc9801Bus;

use super::{
    TEST_CALLBACK, TEST_CODE, build_2dd_d88, build_2hd_d88, create_machine_pc9821,
    create_machine_ra, create_machine_vm, start_cpu,
    v86_monitor::{
        Register, TrappedAccess, load_register, make_v86_call_code, run_under_v86_monitor_trapping,
    },
    write_bytes, write_vm_test_code,
};

/// Address of the register words that the test code stores after the call.
const RESULT: u32 = 0x0600;

/// Address of the word that counts the timer interrupts.
const TICKS: u32 = 0x0620;

/// Address of the byte that the test code sets after the call.
const RETURNED: u32 = 0x0630;

/// Address of the AX word that a call inside an interrupt handler returns.
const NESTED_RESULT: u32 = 0x0632;

/// Work area address of the current cylinder of unit 0.
const CURRENT_CYLINDER: u32 = 0x056B;

/// IVT address of INT 08h.
const TIMER_VECTOR: u32 = 0x08 * 4;

/// IVT address of INT 13h.
const FDC_VECTOR: u32 = 0x13 * 4;

/// Address of an interrupt handler that leaves the FDC status untaken.
const LOST_INTERRUPT_HANDLER: u32 = 0x2100;

/// Milliseconds between two timer interrupts.
const TICK_MILLISECONDS: f64 = 10.0;

/// Registers that the caller sets before the call: BX, BP, SI, DI, ES and DS.
const CALLER_REGISTERS: [u16; 6] = [0x5678, 0x9ABC, 0x1357, 0x2468, 0x4444, 0x5555];

/// Linear address of the buffer of the reads.
const BUFFER: u32 = 0x3_0000;

/// Bytes of a track with 8 sectors of 1024 bytes.
const TRACK_BYTES: u32 = 0x2000;

/// Bytes of a track with 18 sectors of 512 bytes.
const TRACK_BYTES_1440K: u32 = 0x2400;

/// Models with 3-mode floppy drives.
const PC9821_MODELS: [MachineModel; 2] = [MachineModel::PC9821AS, MachineModel::PC9821AP];

/// Disks of the 3-mode drives: device type, sector size code, bytes of a track
/// and milliseconds of a revolution.
const THREE_MODE_DISKS: [(u16, u16, u32, f64); 3] = [
    (0x90, 0x03, TRACK_BYTES, REVOLUTION_MILLISECONDS),
    (0x30, 0x02, TRACK_BYTES_1440K, 200.0),
    (0x70, 0x02, 0x1000, 200.0),
];

/// Milliseconds without signals after a speed change of a 3-mode drive.
const SIGNAL_HOLD_MILLISECONDS: f64 = 484.2;

/// Registers of a read of a whole track in the order of `CALLER_REGISTERS`,
/// with the buffer 3000:0000.
const READ_REGISTERS: [u16; 6] = [TRACK_BYTES as u16, 0x0000, 0x1357, 0x2468, 0x3000, 0x5555];

/// Work area address of the interrupt flags of both interfaces.
const INTERRUPT_FLAGS: u32 = 0x055E;

/// Milliseconds of one revolution of the disk.
const REVOLUTION_MILLISECONDS: f64 = 1000.0 / 6.0;

/// Interrupt handler that ends a slave interrupt and does nothing else.
#[rustfmt::skip]
const END_SLAVE_INTERRUPT: &[u8] = &[
    0x50,                   // PUSH AX
    0xB0, 0x20,             // MOV AL, 0x20
    0xE6, 0x08,             // OUT 0x08, AL
    0xE6, 0x00,             // OUT 0x00, AL
    0x58,                   // POP AX
    0xCF,                   // IRET
];

/// Timer handler that counts its interrupts.
#[rustfmt::skip]
const COUNT_TICK: &[u8] = &[
    0x50,                               // PUSH AX
    0x2E, 0xFF, 0x06, 0x20, 0x06,       // INC WORD CS:[TICKS]
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x58,                               // POP AX
    0xCF,                               // IRET
];

/// Timer handler that points INT 13h to `LOST_INTERRUPT_HANDLER`.
#[rustfmt::skip]
const REPLACE_FDC_VECTOR: &[u8] = &[
    0x1E,                               // PUSH DS
    0x50,                               // PUSH AX
    0x31, 0xC0,                         // XOR AX, AX
    0x8E, 0xD8,                         // MOV DS, AX
    0xC7, 0x06, 0x4C, 0x00, 0x00, 0x21, // MOV WORD [0x004C], LOST_INTERRUPT_HANDLER
    0xC7, 0x06, 0x4E, 0x00, 0x00, 0x00, // MOV WORD [0x004E], 0
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x58,                               // POP AX
    0x1F,                               // POP DS
    0xCF,                               // IRET
];

/// Timer handler whose third interrupt runs INT 1Bh with AX=1090h and CL=20h.
#[rustfmt::skip]
const SEEK_IN_THE_THIRD_TICK: &[u8] = &[
    0x50,                               // PUSH AX
    0x51,                               // PUSH CX
    0xB0, 0x20,                         // MOV AL, 0x20
    0xE6, 0x00,                         // OUT 0x00, AL
    0x2E, 0xFF, 0x06, 0x20, 0x06,       // INC WORD CS:[TICKS]
    0x2E, 0x83, 0x3E, 0x20, 0x06, 0x03, // CMP WORD CS:[TICKS], 3
    0x75, 0x0B,                         // JNE done
    0xB8, 0x90, 0x10,                   // MOV AX, 0x1090
    0xB1, 0x20,                         // MOV CL, 0x20
    0xCD, 0x1B,                         // INT 0x1B
    0x2E, 0xA3, 0x32, 0x06,             // MOV CS:[NESTED_RESULT], AX
    0x59,                               // done: POP CX
    0x58,                               // POP AX
    0xCF,                               // IRET
];

/// Code that runs INT 1Bh with a clear interrupt flag and stores the registers
/// and the flags at `RESULT`. The timer interrupt runs with 100 Hz. `others`
/// holds the registers of `CALLER_REGISTERS`.
#[rustfmt::skip]
fn make_call_code(clock_hz: u32, (ax, cx, dx): (u16, u16, u16), others: [u16; 6]) -> Vec<u8> {
    let count = (f64::from(clock_hz) * TICK_MILLISECONDS / 1000.0) as u16;
    let [count_low, count_high] = count.to_le_bytes();
    let [bx, bp, si, di, es, ds] = others;
    let mut code = vec![
        0xFA,                           // CLI
        0xB0, 0x36,                     // MOV AL, 0x36
        0xE6, 0x77,                     // OUT 0x77, AL
        0xB0, count_low,                // MOV AL, count_low
        0xE6, 0x71,                     // OUT 0x71, AL
        0xB0, count_high,               // MOV AL, count_high
        0xE6, 0x71,                     // OUT 0x71, AL
        0xE4, 0x02,                     // IN AL, 0x02
        0x24, 0xFE,                     // AND AL, 0xFE
        0xE6, 0x02,                     // OUT 0x02, AL
    ];
    for (opcode, value) in [
        ([0xB8].as_slice(), es), (&[0x8E, 0xC0, 0xB8], ds), (&[0x8E, 0xD8, 0xBB], bx),
        (&[0xBD], bp), (&[0xBE], si), (&[0xBF], di), (&[0xB9], cx), (&[0xBA], dx), (&[0xB8], ax),
    ] {
        code.extend_from_slice(opcode);
        code.extend_from_slice(&value.to_le_bytes());
    }
    code.extend_from_slice(&[
        0xCD, 0x1B,                         // INT 0x1B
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
        0x2E, 0xC6, 0x06, 0x30, 0x06, 0xAA, // MOV BYTE CS:[RETURNED], 0xAA
        0xF4,                               // HLT
    ]);
    code
}

/// Registers that INT 1Bh returned.
#[derive(Debug, PartialEq, Eq)]
struct Returned {
    ax: u16,
    carry: bool,
    interrupts: bool,
    cx: u16,
    dx: u16,
    others: [u16; 6],
}

/// Returns the word at a linear address.
fn read_word(bus: &mut impl Bus, address: u32) -> u16 {
    u16::from_le_bytes([bus.read_byte(address), bus.read_byte(address + 1)])
}

/// Reads the registers that the test code stored.
fn read_returned(bus: &mut impl Bus) -> Returned {
    let flags = read_word(bus, RESULT + 2);
    Returned {
        ax: read_word(bus, RESULT),
        carry: flags & 0x0001 != 0,
        interrupts: flags & 0x0200 != 0,
        cx: read_word(bus, RESULT + 4),
        dx: read_word(bus, RESULT + 6),
        others: std::array::from_fn(|index| read_word(bus, RESULT + 8 + index as u32 * 2)),
    }
}

/// Points an IVT entry to a handler in segment 0000h.
fn write_vector(bus: &mut impl Bus, vector_address: u32, handler: u32) {
    write_bytes(bus, vector_address, &(handler as u16).to_le_bytes());
    write_bytes(bus, vector_address + 2, &[0x00, 0x00]);
}

/// Boots a machine and starts INT 1Bh in guest code. `$timer` handles the timer
/// interrupts.
macro_rules! start_call {
    ($machine:expr, $registers:expr, $timer:expr) => {{
        boot_to_halt!($machine);
        start_call_after_boot!($machine, $registers, CALLER_REGISTERS, $timer);
    }};
}

/// Boots a machine from `$disk`.
macro_rules! boot_from {
    ($machine:expr, $disk:expr) => {{
        $machine.bus.insert_floppy(0, $disk, None);
        let mut cycles = 0;
        while !common::Cpu::halted(&$machine.cpu) {
            assert!(cycles < 500_000_000, "the machine did not boot");
            cycles += $machine.run_for(1_000_000);
        }
    }};
}

/// Writes the source of a write or of a format to the buffer. A write takes
/// `pattern_byte`, a format the IDs of the sectors.
fn write_source(bus: &mut impl Bus, (ax, cx, dx): (u16, u16, u16)) {
    for offset in 0..TRACK_BYTES_1440K {
        let byte = if ax & 0x0F00 == 0x0D00 {
            let identifier = [cx as u8, (dx >> 8) as u8, (offset / 4 + 1) as u8];
            let size_code = (cx >> 8) as u8;
            *identifier.get(offset as usize % 4).unwrap_or(&size_code)
        } else {
            pattern_byte(offset)
        };
        bus.write_byte(BUFFER + offset, byte);
    }
}

/// Returns the byte of the write pattern at an offset.
fn pattern_byte(offset: u32) -> u8 {
    (offset ^ offset >> 8) as u8 ^ 0x5A
}

/// Returns whether a disk holds the result of a write or a format of track 0
/// that `write_source` prepared.
fn track_is_written(image: &FloppyImage, ax: u16) -> bool {
    let formats = ax & 0x0F00 == 0x0D00;
    let sectors = if ax & 0x00F0 == 0x0030 { 18 } else { 8 };
    let mut offset = 0;
    (0..sectors).all(|slot| {
        let Some(sector) = image.sector_at_index(0, slot) else {
            return false;
        };
        sector.data.iter().all(|&byte| {
            let expected = if formats { 0xE5 } else { pattern_byte(offset) };
            offset += 1;
            byte == expected
        })
    })
}

/// Starts INT 1Bh in guest code of a booted machine. `$others` holds the
/// registers of `CALLER_REGISTERS`.
macro_rules! start_call_after_boot {
    ($machine:expr, $registers:expr, $others:expr, $timer:expr) => {{
        for address in RESULT..NESTED_RESULT + 2 {
            $machine.bus.write_byte(address, 0);
        }
        let clock_hz = $machine.inspection_state().clocks.pit_clock_hz;
        let code = make_call_code(clock_hz, $registers, $others);
        write_vm_test_code(&mut $machine.bus, TEST_CODE, &code);
        write_bytes(&mut $machine.bus, TEST_CALLBACK, $timer);
        write_vector(&mut $machine.bus, TIMER_VECTOR, TEST_CALLBACK);
        start_cpu(&mut $machine.cpu, TEST_CODE as u16, 0x4000);
    }};
}

/// Runs a started call until it returned or `$limit` milliseconds passed.
/// Returns its time in milliseconds.
macro_rules! finish_call {
    ($machine:expr, $limit:expr) => {{
        let clock_hz = f64::from($machine.inspection_state().clocks.cpu_clock_hz);
        let limit = (clock_hz * f64::from($limit) / 1000.0) as u64;
        let mut cycles = 0;
        while $machine.bus.read_byte(RETURNED) != 0xAA {
            assert!(cycles < limit, "the call did not return");
            cycles += $machine.run_for(1_000);
        }
        cycles as f64 * 1000.0 / clock_hz
    }};
}

/// Runs a started read until its first sector is in the buffer.
macro_rules! run_into_read {
    ($machine:expr) => {{
        let mut cycles = 0;
        while $machine.bus.read_byte(BUFFER + 0x1FF) == 0 {
            assert!(cycles < 100_000_000, "the read did not start");
            cycles += $machine.run_for(100);
        }
        $machine.run_for(1_000);
        assert_eq!($machine.bus.read_byte(RETURNED), 0x00);
    }};
}

/// Checks a seek to cylinder 10 with a clear interrupt flag.
macro_rules! check_seek_to_cylinder_10 {
    ($machine:expr, $milliseconds:expr) => {{
        start_call!($machine, (0x1090, 0x030A, 0x0001), COUNT_TICK);
        let milliseconds = finish_call!($machine, 1000);
        assert!(
            $milliseconds.contains(&milliseconds),
            "the seek took {milliseconds} ms"
        );
        assert_eq!(
            read_returned(&mut $machine.bus),
            Returned {
                ax: 0x0090,
                carry: false,
                interrupts: false,
                cx: 0x030A,
                dx: 0x0001,
                others: CALLER_REGISTERS,
            }
        );
        assert_eq!($machine.bus.read_byte(CURRENT_CYLINDER), 10);
        assert_eq!($machine.inspection_state().fdc_1mb.drive_cylinder[0], 10);
        let ticks = f64::from(read_word(&mut $machine.bus, TICKS));
        assert!(
            (ticks - milliseconds / TICK_MILLISECONDS).abs() <= 1.0,
            "{ticks} timer interrupts in {milliseconds} ms"
        );
    }};
}

#[test]
fn a_seek_takes_the_time_of_the_drive_and_timer_interrupts_arrive_vm() {
    let mut machine = create_machine_vm();
    check_seek_to_cylinder_10!(machine, 50.0..55.0);
}

#[test]
fn a_seek_takes_the_time_of_the_drive_and_timer_interrupts_arrive_ra() {
    let mut machine = create_machine_ra();
    check_seek_to_cylinder_10!(machine, 40.0..45.0);
}

#[test]
fn a_seek_takes_the_time_of_the_drive_and_timer_interrupts_arrive_pc9821() {
    for model in PC9821_MODELS {
        let mut machine = create_machine_pc9821(model);
        check_seek_to_cylinder_10!(machine, 40.0..45.0);
    }
}

#[test]
fn a_recalibration_without_a_disk_returns_not_ready_with_the_carry_flag() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x0791, 0x0000, 0x0000), COUNT_TICK);
    let _milliseconds = finish_call!(machine, 1000);
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x6091, true));
}

#[test]
fn an_initialization_finds_the_drives_and_takes_the_time_of_their_recalibration() {
    let mut machine = create_machine_vm();
    start_call!(machine, (0x0390, 0x0000, 0x0000), COUNT_TICK);
    let milliseconds = finish_call!(machine, 2000);
    assert!(
        (750.0..850.0).contains(&milliseconds),
        "the initialization took {milliseconds} ms"
    );
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x0090, false));
    assert_eq!(read_word(&mut machine.bus, 0x055C), 0x0003);
}

#[test]
fn a_call_without_an_fdc_interrupt_times_out() {
    for registers in [
        (0x3090, 0x000A, 0x0000),
        (0x6690, 0x0300, 0x0001),
        (0x6590, 0x0300, 0x0001),
        (0x6D90, 0x0300, 0x00E5),
    ] {
        let mut machine = create_machine_ra();
        boot_from!(machine, bootable_disk(0x90, 0x00));
        start_call_after_boot!(machine, registers, READ_REGISTERS, COUNT_TICK);
        write_bytes(
            &mut machine.bus,
            LOST_INTERRUPT_HANDLER,
            END_SLAVE_INTERRUPT,
        );
        write_vector(&mut machine.bus, FDC_VECTOR, LOST_INTERRUPT_HANDLER);
        let milliseconds = finish_call!(machine, 20_000);

        let returned = read_returned(&mut machine.bus);
        assert_eq!((returned.ax, returned.carry), (0x9090, true));
        assert!(
            milliseconds > 1000.0,
            "the call gave up after {milliseconds} ms"
        );
        let handler = read_word(&mut machine.bus, FDC_VECTOR + 2);
        assert_eq!(handler, 0xFD80, "the initialization restores the vector");
    }
}

#[test]
fn a_call_ends_when_the_fdc_interrupt_stays_lost_in_all_attempts() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x1090, 0x000A, 0x0000), REPLACE_FDC_VECTOR);
    write_bytes(
        &mut machine.bus,
        LOST_INTERRUPT_HANDLER,
        END_SLAVE_INTERRUPT,
    );
    write_vector(&mut machine.bus, FDC_VECTOR, LOST_INTERRUPT_HANDLER);
    let _milliseconds = finish_call!(machine, 200_000);

    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x9090, true));
}

#[test]
fn a_call_in_an_interrupt_handler_lets_the_waiting_call_end() {
    let mut machine = create_machine_ra();
    start_call!(machine, (0x1090, 0x0046, 0x0000), SEEK_IN_THE_THIRD_TICK);
    let _milliseconds = finish_call!(machine, 40_000);

    assert_eq!(read_word(&mut machine.bus, NESTED_RESULT), 0x0090);
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0x0090, false));
    assert_eq!(machine.bus.read_byte(CURRENT_CYLINDER), 0x46);
    assert_eq!(returned.cx, 0x0046);
    assert_eq!(returned.others, CALLER_REGISTERS);
}

#[test]
fn a_state_in_the_middle_of_a_call_resumes_and_finishes() {
    let mut machine = create_machine_vm();
    start_call!(machine, (0x1090, 0x030A, 0x0001), COUNT_TICK);
    machine.run_for(200_000);
    assert_eq!(machine.bus.read_byte(RETURNED), 0x00);
    let snapshot = machine.capture_state().expect("the capture succeeds");

    let expected_time = finish_call!(machine, 1000);
    let expected = read_returned(&mut machine.bus);
    assert_eq!((expected.ax, expected.carry), (0x0090, false));
    let expected_state = machine.capture_state().expect("the capture succeeds");

    machine
        .restore_state(&snapshot)
        .expect("a state in the middle of a call restores");
    assert_eq!(machine.bus.read_byte(RETURNED), 0x00);
    assert_eq!(finish_call!(machine, 1000), expected_time);
    assert_eq!(read_returned(&mut machine.bus), expected);
    let state = machine.capture_state().expect("the capture succeeds");
    assert!(
        state.payload() == expected_state.payload(),
        "the restored machine diverged from the original"
    );
}

/// Builds the sectors of a track that starts with a boot sector of CLI and HLT.
/// The other bytes of each sector hold its record number and `mark`.
fn boot_track(sectors: u8, sector_bytes: usize, mark: u8) -> Vec<(u8, Vec<u8>)> {
    (1..=sectors)
        .map(|record| {
            let mut data = vec![record | mark; sector_bytes];
            if record == 1 {
                data[..2].copy_from_slice(&[0xFA, 0xF4]);
            }
            (record, data)
        })
        .collect()
}

/// Returns the `boot_track` of the device type 90h, 30h or 70h.
fn boot_track_of_device(device: u16, mark: u8) -> Vec<(u8, Vec<u8>)> {
    match device & 0xF0 {
        0x90 => boot_track(8, 1024, mark),
        0x30 => boot_track(18, 512, mark),
        _ => boot_track(8, 512, mark),
    }
}

/// Builds a disk for the device type 90h, 30h or 70h. Both tracks of cylinder 0
/// are `boot_track_of_device`.
fn bootable_disk(device: u16, mark: u8) -> FloppyImage {
    let track = boot_track_of_device(device, mark);
    let sectors: Vec<(u8, &[u8])> = track
        .iter()
        .map(|(record, data)| (*record, data.as_slice()))
        .collect();
    let tracks = [(0, 0, sectors.as_slice()), (0, 1, sectors.as_slice())];
    let bytes = if device & 0xF0 == 0x70 {
        build_2dd_d88(&tracks, false)
    } else {
        build_2hd_d88(&tracks, false)
    };
    FloppyImage::from_d88_bytes(&bytes).expect("the disk parses")
}

/// Returns whether the buffer holds track 0 of `bootable_disk(0x90, 0x00)`.
fn buffer_holds_the_track(bus: &mut impl Bus) -> bool {
    boot_track(8, 1024, 0x00)
        .into_iter()
        .flat_map(|(_, data)| data)
        .zip(BUFFER..)
        .all(|(byte, address)| bus.read_byte(address) == byte)
}

#[test]
fn a_read_of_a_track_takes_the_time_of_the_disk_and_timer_interrupts_arrive_vm() {
    let mut machine = create_machine_vm();
    boot_from!(machine, bootable_disk(0x90, 0x00));
    let registers = (0x5690, 0x0300, 0x0001);
    start_call_after_boot!(machine, registers, READ_REGISTERS, COUNT_TICK);
    let milliseconds = finish_call!(machine, 1000);
    let revolutions = milliseconds / REVOLUTION_MILLISECONDS;
    assert!(
        (0.9..2.2).contains(&revolutions),
        "the read took {revolutions} revolutions"
    );
    assert_eq!(
        read_returned(&mut machine.bus),
        Returned {
            ax: 0x0090,
            carry: false,
            interrupts: false,
            cx: 0x0300,
            dx: 0x0001,
            others: READ_REGISTERS,
        }
    );
    assert!(buffer_holds_the_track(&mut machine.bus));
    assert_eq!(machine.bus.read_byte(BUFFER + TRACK_BYTES), 0x00);
    let ticks = f64::from(read_word(&mut machine.bus, TICKS));
    assert!(
        (ticks - milliseconds / TICK_MILLISECONDS).abs() <= 1.0,
        "{ticks} timer interrupts in {milliseconds} ms"
    );
}

#[test]
fn a_state_in_the_middle_of_a_read_resumes_and_finishes_with_the_data() {
    let mut machine = create_machine_vm();
    boot_from!(machine, bootable_disk(0x90, 0x00));
    let registers = (0x5690, 0x0300, 0x0001);
    start_call_after_boot!(machine, registers, READ_REGISTERS, COUNT_TICK);
    run_into_read!(machine);
    let snapshot = machine.capture_state().expect("the capture succeeds");

    let expected_time = finish_call!(machine, 1000);
    let expected = read_returned(&mut machine.bus);
    assert_eq!((expected.ax, expected.carry), (0x0090, false));
    for address in BUFFER..BUFFER + TRACK_BYTES {
        machine.bus.write_byte(address, 0xEE);
    }

    machine
        .restore_state(&snapshot)
        .expect("a state in the middle of a read restores");
    assert_eq!(machine.bus.read_byte(RETURNED), 0x00);
    assert_eq!(finish_call!(machine, 1000), expected_time);
    assert_eq!(read_returned(&mut machine.bus), expected);
    assert!(buffer_holds_the_track(&mut machine.bus));
}

/// Reads track 0 and ejects or swaps the disk in the middle of the read. The
/// call ends with Not Ready and leaves no interrupt flag. A read of the new disk
/// succeeds.
macro_rules! check_disk_change_during_a_read {
    ($machine:expr, $device:expr, $size_code:expr, $swaps:expr) => {{
        let name = format!("{:02X}h, swap {}", $device, $swaps);
        boot_from!($machine, bootable_disk($device, 0x00));
        let registers = (0x5600 | $device, $size_code << 8, 0x0001);
        let mut others = READ_REGISTERS;
        others[0] = 8 * (128 << $size_code);
        start_call_after_boot!($machine, registers, others, COUNT_TICK);
        run_into_read!($machine);
        if $swaps {
            $machine
                .bus
                .insert_floppy(0, bootable_disk($device, 0x80), None);
        } else {
            $machine.bus.eject_floppy(0);
        }
        let _milliseconds = finish_call!($machine, 5000);
        let returned = read_returned(&mut $machine.bus);
        assert_eq!(
            (returned.ax, returned.carry),
            (0x6000 | $device, true),
            "{name}"
        );
        assert_eq!(read_word(&mut $machine.bus, INTERRUPT_FLAGS), 0, "{name}");

        if !$swaps {
            $machine
                .bus
                .insert_floppy(0, bootable_disk($device, 0x80), None);
        }
        while !$machine.bus.floppy_present(0) {
            $machine.run_for(100_000);
        }
        start_call_after_boot!($machine, registers, others, COUNT_TICK);
        let _milliseconds = finish_call!($machine, 5000);
        let returned = read_returned(&mut $machine.bus);
        assert_eq!((returned.ax, returned.carry), ($device, false), "{name}");
        assert_eq!($machine.bus.read_byte(BUFFER + 2), 0x81, "{name}");
        assert_eq!(read_word(&mut $machine.bus, INTERRUPT_FLAGS), 0, "{name}");
    }};
}

/// Runs a started call of the 640 KB interface until its command waits for the
/// first ID or the index.
macro_rules! run_into_search {
    ($machine:expr) => {{
        const FDC_STATUS_PORT: u16 = 0xC8;
        const FDC_BUSY: u8 = 0x10;
        const FDC_REQUEST: u8 = 0x80;
        let mut busy_polls = 0;
        let mut cycles = 0;
        while busy_polls < 20 {
            assert!(cycles < 100_000_000, "the FDC did not start the command");
            cycles += $machine.run_for(100);
            let status = $machine.bus.io_read_byte(FDC_STATUS_PORT);
            let searches = status & (FDC_BUSY | FDC_REQUEST) == FDC_BUSY;
            busy_polls = if searches { busy_polls + 1 } else { 0 };
        }
    }};
}

/// Swaps the disk while a read of the 640 KB interface searches its first ID.
macro_rules! check_swap_before_the_first_id {
    ($machine:expr) => {{
        boot_from!($machine, bootable_disk(0x70, 0x00));
        let mut others = READ_REGISTERS;
        others[0] = 0x0400;
        start_call_after_boot!($machine, (0x5670, 0x0200, 0x0002), others, COUNT_TICK);
        run_into_search!($machine);
        assert_eq!(
            $machine.bus.read_byte(BUFFER),
            0x00,
            "the search still runs"
        );
        $machine
            .bus
            .insert_floppy(0, bootable_disk(0x70, 0x80), None);
        let _milliseconds = finish_call!($machine, 5000);
        let returned = read_returned(&mut $machine.bus);
        assert_eq!((returned.ax, returned.carry), (0x0070, false));
        assert_eq!($machine.bus.read_byte(BUFFER), 0x82);
        assert_eq!($machine.bus.read_byte(BUFFER + 0x3FF), 0x83);
        assert_eq!(read_word(&mut $machine.bus, INTERRUPT_FLAGS), 0);
    }};
}

#[test]
fn a_disk_change_during_a_read_ends_the_call_with_not_ready() {
    for swaps in [false, true] {
        for (device, size_code) in [(0x0090u16, 3u16), (0x0070, 2)] {
            let mut machine = create_machine_vm();
            check_disk_change_during_a_read!(machine, device, size_code, swaps);
            let mut machine = create_machine_ra();
            check_disk_change_during_a_read!(machine, device, size_code, swaps);
        }
    }
}

/// The 640 KB interface holds the ready signal of the drive active. A search
/// for the first ID waits for the next disk and reads it.
#[test]
fn a_disk_swap_before_the_first_id_of_a_640k_read_reads_the_new_disk() {
    let mut machine = create_machine_vm();
    check_swap_before_the_first_id!(machine);
    let mut machine = create_machine_ra();
    check_swap_before_the_first_id!(machine);
}

/// Writes and formats of track 0: AX, CX, DX and BX.
const TRACK_WRITES: [((u16, u16, u16), u16); 4] = [
    ((0x5590, 0x0300, 0x0001), 0x2000),
    ((0x5D90, 0x0300, 0x00E5), 0x0020),
    ((0x5570, 0x0200, 0x0001), 0x1000),
    ((0x5D70, 0x0200, 0x00E5), 0x0020),
];

/// Prepares the source and starts a write or a format of a booted machine.
macro_rules! start_write {
    ($machine:expr, $registers:expr, $bytes:expr) => {{
        write_source(&mut $machine.bus, $registers);
        let mut others = READ_REGISTERS;
        others[0] = $bytes;
        start_call_after_boot!($machine, $registers, others, COUNT_TICK);
    }};
}

/// Runs a machine for some milliseconds.
macro_rules! run_milliseconds {
    ($machine:expr, $milliseconds:expr) => {{
        let clock_hz = f64::from($machine.inspection_state().clocks.cpu_clock_hz);
        let target = (clock_hz * $milliseconds / 1000.0) as u64;
        let mut cycles = 0;
        while cycles < target {
            cycles += $machine.run_for(1_000);
        }
    }};
}

/// Milliseconds before the end of a write or a format of a track at which the
/// command runs in the middle of the track.
const BEFORE_THE_END: f64 = 80.0;

#[test]
fn a_track_write_and_a_format_take_the_time_of_the_disk_and_timer_interrupts_arrive_vm() {
    for ((registers, bytes), revolutions) in
        TRACK_WRITES
            .into_iter()
            .zip([0.9..2.3, 1.0..2.3, 0.9..4.0, 1.0..4.0])
    {
        let mut machine = create_machine_vm();
        boot_from!(machine, bootable_disk(registers.0 & 0x00FF, 0x00));
        start_write!(machine, registers, bytes);
        let milliseconds = finish_call!(machine, 2000);
        let name = format!("{:04X}h took {milliseconds} ms", registers.0);
        assert!(
            revolutions.contains(&(milliseconds / REVOLUTION_MILLISECONDS)),
            "{name}"
        );
        let mut others = READ_REGISTERS;
        others[0] = bytes;
        assert_eq!(
            read_returned(&mut machine.bus),
            Returned {
                ax: registers.0 & 0x00FF,
                carry: false,
                interrupts: false,
                cx: registers.1,
                dx: registers.2,
                others,
            },
            "{name}"
        );
        let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
        assert!(track_is_written(disk, registers.0), "{name}");
        let ticks = f64::from(read_word(&mut machine.bus, TICKS));
        assert!(
            (ticks - milliseconds / TICK_MILLISECONDS).abs() <= 1.5,
            "{ticks} timer interrupts, {name}"
        );
    }
}

/// Boots a machine and replaces the boot disk by `$disk` with the file `$path`.
macro_rules! boot_and_insert {
    ($machine:expr, $device:expr, $disk:expr, $path:expr) => {{
        boot_from!($machine, bootable_disk($device, 0x00));
        $machine.bus.insert_floppy(0, $disk, Some($path.clone()));
        while !$machine.bus.floppy_present(0) {
            $machine.run_for(100_000);
        }
    }};
}

/// Returns the path of a disk file of this test process.
fn disk_path(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{name}_{}.d88", std::process::id()))
}

/// A state names the disk by its path and holds no disk content. The second
/// machine gets the content of the disk at the capture.
#[test]
fn a_state_in_the_middle_of_a_write_or_a_format_resumes_and_finishes_the_track() {
    for (registers, bytes) in TRACK_WRITES {
        let name = format!("{:04X}h", registers.0);
        let path = disk_path(&format!("int1bh_state_{name}"));
        let device = registers.0 & 0x00FF;
        let mut machine = create_machine_vm();
        boot_and_insert!(machine, device, bootable_disk(device, 0x00), path);
        start_write!(machine, registers, bytes);
        let total = finish_call!(machine, 2000);

        let mut machine = create_machine_vm();
        boot_and_insert!(machine, device, bootable_disk(device, 0x00), path);
        start_write!(machine, registers, bytes);
        run_milliseconds!(machine, total - BEFORE_THE_END);
        assert_eq!(machine.bus.read_byte(RETURNED), 0x00, "{name}");
        let snapshot = machine.capture_state().expect("the capture succeeds");
        let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
        assert!(!track_is_written(disk, registers.0), "{name}");
        let snapshot_disk = FloppyImage::from_d88_bytes(&disk.to_bytes()).expect("the disk parses");
        let expected_time = finish_call!(machine, 1000);
        let expected = read_returned(&mut machine.bus);
        assert_eq!((expected.ax >> 8, expected.carry), (0, false), "{name}");
        let expected_image = machine.bus.floppy_image_bytes(0);

        let mut resumed = create_machine_vm();
        boot_and_insert!(resumed, device, snapshot_disk, path);
        resumed
            .restore_state(&snapshot)
            .expect("a state in the middle of a write restores");
        assert_eq!(resumed.bus.read_byte(RETURNED), 0x00, "{name}");
        assert_eq!(finish_call!(resumed, 1000), expected_time, "{name}");
        assert_eq!(read_returned(&mut resumed.bus), expected, "{name}");
        assert_eq!(resumed.bus.floppy_image_bytes(0), expected_image, "{name}");
        let disk = resumed.bus.floppy_disk(0).expect("the disk is inserted");
        assert!(track_is_written(disk, registers.0), "{name}");
    }
}

/// Ejects or swaps the disk in the middle of a write or a format. The call ends
/// with Not Ready, leaves no interrupt flag and keeps the content of the new
/// disk. The same call on the new disk succeeds.
macro_rules! check_disk_change_during_a_write {
    ($create:expr, $registers:expr, $bytes:expr, $swaps:expr) => {{
        let device = $registers.0 & 0x00FF;
        let name = format!("{:04X}h, swap {}", $registers.0, $swaps);
        let mut machine = $create;
        boot_from!(machine, bootable_disk(device, 0x00));
        start_write!(machine, $registers, $bytes);
        let total = finish_call!(machine, 2000);

        let mut machine = $create;
        boot_from!(machine, bootable_disk(device, 0x00));
        start_write!(machine, $registers, $bytes);
        run_milliseconds!(machine, total - BEFORE_THE_END);
        assert_eq!(machine.bus.read_byte(RETURNED), 0x00, "{name}");
        if $swaps {
            machine
                .bus
                .insert_floppy(0, bootable_disk(device, 0x80), None);
        } else {
            machine.bus.eject_floppy(0);
        }
        let _milliseconds = finish_call!(machine, 5000);
        let returned = read_returned(&mut machine.bus);
        assert_eq!(
            (returned.ax, returned.carry),
            (0x6000 | device, true),
            "{name}"
        );
        assert_eq!(read_word(&mut machine.bus, INTERRUPT_FLAGS), 0, "{name}");

        if !$swaps {
            machine
                .bus
                .insert_floppy(0, bootable_disk(device, 0x80), None);
        }
        while !machine.bus.floppy_present(0) {
            machine.run_for(100_000);
        }
        let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
        assert_eq!(
            disk.to_bytes(),
            bootable_disk(device, 0x80).to_bytes(),
            "{name}"
        );
        start_write!(machine, $registers, $bytes);
        let _milliseconds = finish_call!(machine, 5000);
        let returned = read_returned(&mut machine.bus);
        assert_eq!((returned.ax, returned.carry), (device, false), "{name}");
        assert_eq!(read_word(&mut machine.bus, INTERRUPT_FLAGS), 0, "{name}");
        let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
        assert!(track_is_written(disk, $registers.0), "{name}");
    }};
}

#[test]
fn a_disk_change_during_a_write_or_a_format_ends_the_call_with_not_ready() {
    for swaps in [false, true] {
        for (registers, bytes) in TRACK_WRITES {
            check_disk_change_during_a_write!(create_machine_vm(), registers, bytes, swaps);
            check_disk_change_during_a_write!(create_machine_ra(), registers, bytes, swaps);
        }
    }
}

/// Swaps the disk while a write or a format of the 640 KB interface waits for
/// the first ID or the index. The command runs on the new disk. A new disk with
/// write protection keeps its content and gives 70h.
macro_rules! check_swap_before_the_track {
    ($machine:expr, $registers:expr, $bytes:expr, $protected:expr) => {{
        let name = format!("{:04X}h, protected {}", $registers.0, $protected);
        let mut new_disk = bootable_disk(0x70, 0x80);
        new_disk.write_protected = $protected;
        let before = new_disk.to_bytes();
        boot_from!($machine, bootable_disk(0x70, 0x00));
        start_write!($machine, $registers, $bytes);
        run_into_search!($machine);
        $machine.bus.insert_floppy(0, new_disk, None);
        let _milliseconds = finish_call!($machine, 5000);
        let returned = read_returned(&mut $machine.bus);
        let result = if $protected { 0x7070 } else { 0x0070 };
        assert_eq!(
            (returned.ax, returned.carry),
            (result, $protected),
            "{name}"
        );
        assert_eq!(read_word(&mut $machine.bus, INTERRUPT_FLAGS), 0, "{name}");
        let disk = $machine.bus.floppy_disk(0).expect("the disk is inserted");
        assert_eq!(track_is_written(disk, $registers.0), !$protected, "{name}");
        assert_eq!(disk.to_bytes() == before, $protected, "{name}");
    }};
}

#[test]
fn a_disk_swap_before_the_track_of_a_640k_write_or_format_uses_the_new_disk() {
    for ((mut registers, bytes), without_retries, protected) in
        TRACK_WRITES[2..].iter().flat_map(|&write| {
            [
                (write, false, false),
                (write, false, true),
                (write, true, true),
            ]
        })
    {
        if without_retries {
            registers.0 |= 0x2000;
        }
        let mut machine = create_machine_vm();
        check_swap_before_the_track!(machine, registers, bytes, protected);
        let mut machine = create_machine_ra();
        check_swap_before_the_track!(machine, registers, bytes, protected);
    }
}

/// A write to a sector ID that the new disk lacks keeps the new disk.
#[test]
fn a_disk_swap_before_a_640k_write_needs_the_id_on_the_new_disk() {
    let mut machine = create_machine_vm();
    boot_from!(machine, bootable_disk(0x70, 0x00));
    start_write!(machine, (0x7570, 0x0200, 0x0008), 0x0200);
    run_into_search!(machine);
    let sectors: Vec<(u8, Vec<u8>)> = boot_track(7, 512, 0x80);
    let sectors: Vec<(u8, &[u8])> = sectors
        .iter()
        .map(|(record, data)| (*record, data.as_slice()))
        .collect();
    let bytes = build_2dd_d88(&[(0, 0, sectors.as_slice())], false);
    let new_disk = || FloppyImage::from_d88_bytes(&bytes).expect("the disk parses");
    machine.bus.insert_floppy(0, new_disk(), None);
    let _milliseconds = finish_call!(machine, 5000);
    let returned = read_returned(&mut machine.bus);
    assert_eq!((returned.ax, returned.carry), (0xC070, true));
    let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
    assert_eq!(disk.to_bytes(), new_disk().to_bytes());
}

#[test]
fn the_file_of_a_mounted_disk_gets_the_written_and_formatted_track() {
    for (registers, bytes) in TRACK_WRITES {
        let name = format!("{:04X}h", registers.0);
        let path = disk_path(&format!("int1bh_file_{name}"));
        let device = registers.0 & 0x00FF;
        let disk = bootable_disk(device, 0x00);
        std::fs::write(&path, disk.to_bytes()).expect("the file is written");
        let mut machine = create_machine_ra();
        boot_and_insert!(machine, device, disk, path);
        start_write!(machine, registers, bytes);
        let _milliseconds = finish_call!(machine, 5000);
        assert_eq!(read_returned(&mut machine.bus).ax >> 8, 0x00, "{name}");
        machine.bus.eject_floppy(0);
        let stored = std::fs::read(&path).expect("the file is readable");
        std::fs::remove_file(&path).expect("the file is removed");
        let stored = FloppyImage::from_d88_bytes(&stored).expect("the disk parses");
        assert!(track_is_written(&stored, registers.0), "{name}");
    }
}

/// The buffer 3456:1234 crosses a 64 KB boundary. The call programs the DMA
/// controller and ends before the FDC command. A verify reaches port CCh only
/// after a passed boundary check.
#[test]
fn a_v86_monitor_observes_the_dma_setup_of_the_transfers() {
    const PORTS: [u16; 11] = [
        0x09, 0x0B, 0x0D, 0x0F, 0x15, 0x17, 0x19, 0x23, 0x25, 0x94, 0xCC,
    ];
    for (function, mode) in [
        (0x4690, 0x46),
        (0x4190, 0x42),
        (0x4590, 0x4A),
        (0x4D90, 0x4A),
    ] {
        let mut machine = create_machine_ra();
        boot_from!(machine, bootable_disk(0x90, 0x00));
        let vector = super::read_ivt_vector(&machine.inspection_state().memory.ram, 0x1B);
        let setup: Vec<u8> = [
            load_register(Register::Bx, 0x3456),
            [0x8E, 0xC3, 0x90], // MOV ES, BX and NOP
            [0xBD, 0x34, 0x12], // MOV BP, 0x1234
            load_register(Register::Bx, 0xB000),
            load_register(Register::Cx, 0x0300),
            load_register(Register::Dx, 0x0001),
            load_register(Register::Ax, function),
        ]
        .concat();
        let code = make_v86_call_code(&setup, vector);
        let accesses = run_under_v86_monitor_trapping(&mut machine, 0xFF, &code, &PORTS);

        let write = |port, value| TrappedAccess::Out { port, value };
        assert_eq!(
            accesses,
            [
                write(0x19, mode),
                write(0x17, mode),
                write(0x09, 0x94),
                write(0x09, 0x57),
                write(0x23, 0x03),
                write(0x0B, 0xFF),
                write(0x0B, 0xAF),
                write(0x15, 0x02),
                write(0x15, 0x06),
            ],
            "{function:04X}h"
        );
    }
}

#[test]
fn a_v86_monitor_observes_the_port_accesses_of_a_call() {
    const PORTS: [u16; 2] = [0x94, 0xBE];
    let mut machine = create_machine_ra();
    boot_to_halt!(machine);
    let vector = super::read_ivt_vector(&machine.inspection_state().memory.ram, 0x1B);
    let code = make_v86_call_code(&load_register(Register::Ax, 0x8390), vector);
    let accesses = run_under_v86_monitor_trapping(&mut machine, 0xFF, &code, &PORTS);

    let write = |port, value| TrappedAccess::Out { port, value };
    assert_eq!(
        accesses,
        [
            write(0xBE, 0x07),
            write(0x94, 0x08),
            write(0x94, 0x09),
            write(0x94, 0x0C),
        ]
    );
}

/// INT 1Bh events of a trace: phase, AX of the call and result.
#[derive(Default)]
struct DiskBiosTrace {
    events: Vec<(TraceCallPhase, u64, Option<u64>)>,
    other_calls: Vec<TraceCallInterface>,
}

impl TraceSink for DiskBiosTrace {
    fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
        let TraceEvent::Call(call) = event else {
            return;
        };
        if call.interface != TraceCallInterface::Interrupt(0x1B) {
            self.other_calls.push(call.interface);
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
        let ax = field("function").unwrap() << 8 | field("subfunction").unwrap();
        self.events.push((call.phase, ax, field("result")));
    }
}

#[test]
fn a_trace_shows_one_entry_and_one_exit_of_a_call() {
    for (ax, result) in [(0x1090, 0x0090), (0x1091, 0x6091), (0x0790, 0x0090)] {
        let mut machine = machine_98::Pc98Machine::new(
            cpu::I386::<{ cpu::CPU_MODEL_386_DX }>::new(),
            Pc9801Bus::new_with_trace_sink(
                MachineModel::PC9801RA,
                CpuMode::High,
                48_000,
                DiskBiosTrace::default(),
            ),
        );
        machine.bus.load_font_rom(machine_98::BUILTIN_FONT_ROM);
        start_call!(machine, (ax, 0x000A, 0x0000), COUNT_TICK);
        *machine.bus.tracer_mut() = DiskBiosTrace::default();
        let _milliseconds = finish_call!(machine, 1000);

        let trace = machine.bus.tracer();
        let ax = u64::from(ax);
        assert_eq!(
            trace.events,
            [
                (TraceCallPhase::Enter, ax, None),
                (TraceCallPhase::Exit, ax, Some(result)),
            ]
        );
        assert!(
            trace
                .other_calls
                .iter()
                .all(|&interface| interface == TraceCallInterface::Interrupt(0x13)),
            "{:?}",
            trace.other_calls
        );
    }
}

/// Runs INT 1Bh after the boot and returns its time in milliseconds, AH and the
/// carry flag. `$bytes` holds BX.
macro_rules! run_call {
    ($machine:expr, $registers:expr, $bytes:expr) => {{
        let mut others = READ_REGISTERS;
        others[0] = $bytes as u16;
        start_call_after_boot!($machine, $registers, others, COUNT_TICK);
        let milliseconds = finish_call!($machine, 5_000);
        let returned = read_returned(&mut $machine.bus);
        (milliseconds, (returned.ax >> 8, returned.carry))
    }};
}

/// Result of a call without an error: AH and the carry flag.
const SUCCESS: (u16, bool) = (0x00, false);

/// A repeated read waits for the first sector of the next revolution.
#[test]
fn a_track_of_each_disk_reads_in_the_time_of_the_3_mode_drive() {
    for model in PC9821_MODELS {
        for (device, size_code, bytes, revolution) in THREE_MODE_DISKS {
            let name = format!("{model:?}, device type {device:02X}h");
            let mut machine = create_machine_pc9821(model);
            boot_from!(machine, bootable_disk(device, 0x00));
            let registers = (0x5600 | device, size_code << 8, 0x0001);
            let (first, result) = run_call!(machine, registers, bytes);
            assert_eq!(result, SUCCESS, "{name}");
            assert!(
                (0.7 * revolution..2.0 * revolution).contains(&first),
                "{name}: {first} ms"
            );
            let (repeated, result) = run_call!(machine, registers, bytes);
            assert_eq!(result, SUCCESS, "{name}");
            assert!(
                (repeated - revolution).abs() < 0.5,
                "{name}: {repeated} ms for a revolution"
            );
        }
    }
}

#[test]
fn a_write_and_a_format_of_each_disk_read_back_on_the_3_mode_drive() {
    for model in PC9821_MODELS {
        for (device, size_code, bytes, revolution) in THREE_MODE_DISKS {
            let mut machine = create_machine_pc9821(model);
            boot_from!(machine, bootable_disk(device, 0x00));
            for (function, record, source_bytes) in
                [(0x5500, 0x0001, bytes), (0x5D00, 0x00E5, 0x0080)]
            {
                let ax = function | device;
                let name = format!("{model:?}, {ax:04X}h");
                let registers = (ax, size_code << 8, record);
                write_source(&mut machine.bus, registers);
                let (milliseconds, result) = run_call!(machine, registers, source_bytes);
                assert_eq!(result, SUCCESS, "{name}");
                assert!(
                    (0.7 * revolution..2.2 * revolution).contains(&milliseconds),
                    "{name}: {milliseconds} ms"
                );
                let disk = machine.bus.floppy_disk(0).expect("the disk is inserted");
                assert!(track_is_written(disk, ax), "{name}");

                let registers = (0x5600 | device, size_code << 8, 0x0001);
                let (_, result) = run_call!(machine, registers, bytes);
                assert_eq!(result, SUCCESS, "{name}: read back");
                for offset in 0..bytes {
                    let expected = if function == 0x5D00 {
                        0xE5
                    } else {
                        pattern_byte(offset)
                    };
                    let byte = machine.bus.read_byte(BUFFER + offset);
                    assert_eq!(byte, expected, "{name}: read back of byte {offset}");
                }
            }
        }
    }
}

/// The calls run without retries. The wait for the interrupt covers the signal
/// hold, the search and both sides of the disk.
#[test]
fn a_call_without_retries_waits_for_the_speed_change_of_the_3_mode_drive() {
    const MISSING_ADDRESS_MARK: (u16, bool) = (0xE0, true);

    for model in PC9821_MODELS {
        for (device, other_device, size_code, bytes) in [
            (0x90, 0x30, 0x03, TRACK_BYTES),
            (0x30, 0x90, 0x02, TRACK_BYTES_1440K),
        ] {
            let name = format!("{model:?}, device type {device:02X}h");
            let mut machine = create_machine_pc9821(model);
            boot_from!(machine, bootable_disk(device, 0x00));
            let (milliseconds, result) = run_call!(machine, (0x6A00 | other_device, 0, 0), 0);
            assert_eq!(result, MISSING_ADDRESS_MARK, "{name}");
            assert!(milliseconds > SIGNAL_HOLD_MILLISECONDS, "{name}");

            let registers = (0xE600 | device, size_code << 8, 0x0001);
            let (milliseconds, result) = run_call!(machine, registers, 2 * bytes);
            assert_eq!(result, SUCCESS, "{name}");
            assert!(
                (SIGNAL_HOLD_MILLISECONDS + 300.0..SIGNAL_HOLD_MILLISECONDS + 700.0)
                    .contains(&milliseconds),
                "{name}: {milliseconds} ms"
            );
        }
    }
}

/// The first call after a change of the access mode waits for the ready signal.
/// The next call ends at once.
#[test]
fn a_call_on_an_empty_3_mode_drive_returns_not_ready_after_the_ready_wait() {
    const NOT_READY: (u16, bool) = (0x60, true);

    for model in PC9821_MODELS {
        let mut machine = create_machine_pc9821(model);
        boot_from!(machine, bootable_disk(0x90, 0x00));
        for wait in [600.0..680.0, 0.0..5.0] {
            let (milliseconds, result) = run_call!(machine, (0xE631, 0x0200, 0x0001), 512);
            assert_eq!(result, NOT_READY, "{model:?}");
            assert!(
                wait.contains(&milliseconds),
                "{model:?}: {milliseconds} ms, expected {wait:?}"
            );
        }
    }
}

/// The read of the 2DD disk changes the density. The calls on the empty drive
/// run with retries.
#[test]
fn a_density_change_waits_once_for_an_empty_3_mode_drive() {
    const NOT_READY: (u16, bool) = (0x60, true);

    for model in PC9821_MODELS {
        let mut machine = create_machine_pc9821(model);
        boot_from!(machine, bootable_disk(0x90, 0x00));
        machine
            .bus
            .insert_floppy(0, bootable_disk(0x70, 0x00), None);
        run_milliseconds!(machine, 2_000.0);
        let (_, result) = run_call!(machine, (0xD610, 0x0200, 0x0001), 512);
        assert_eq!(result, SUCCESS, "{model:?}");
        for wait in [600.0..680.0, 0.0..5.0] {
            let (milliseconds, result) = run_call!(machine, (0xD611, 0x0200, 0x0001), 512);
            assert_eq!(result, NOT_READY, "{model:?}");
            assert!(
                wait.contains(&milliseconds),
                "{model:?}: {milliseconds} ms, expected {wait:?}"
            );
        }
    }
}
