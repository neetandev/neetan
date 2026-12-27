//! Bus-level tests for the AT FDC wiring: DMA channel 2 transfers,
//! terminal count, DIR media change, data-rate mismatch, the reset
//! polling drain, and CMOS floppy drive types. A boot sector program drives the
//! controller with DMA and IRQ 6.

#[path = "common/harness.rs"]
mod harness;

use common::{Bus, Machine, NoTrace};
use device::floppy::{
    D88Disk, D88MediaType, D88Sector, FloppyImage,
    d88::{
        D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR, D88_STATUS_DELETED,
        D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK, D88_STATUS_NO_ID_ADDRESS_MARK,
    },
};
use harness::machine_with_roms;
use machine_at::{AtBus, AtMachine, AtModel, LoadedRoms};

/// DOR value: reset released, IRQ/DMA gate on, drive 0 selected, motor 0 on.
const DOR_RUNNING: u8 = 0x1C;

/// Test CPU clock (the DX2-50 configuration).
const CPU_CLOCK_HZ: u32 = 50_000_000;

fn build_bus() -> AtBus {
    let roms = LoadedRoms {
        system_bios: vec![0u8; 0x1_0000],
        vga_bios: vec![0u8; 0x8000],
        hle: false,
    };
    AtBus::new(CPU_CLOCK_HZ, 16 << 20, roms, 48_000)
}

/// Builds a 1.44 MB image where every 512-byte sector is filled with its
/// linear sector index.
fn patterned_1440k() -> FloppyImage {
    let mut data = vec![0u8; 1_474_560];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = (index / 512) as u8;
    }
    FloppyImage::from_img_bytes(&data).unwrap()
}

fn image_720k() -> FloppyImage {
    FloppyImage::from_img_bytes(&vec![0u8; 737_280]).unwrap()
}

fn image_1200k() -> FloppyImage {
    FloppyImage::from_img_bytes(&vec![0u8; 1_228_800]).unwrap()
}

/// Initializes both PICs and unmasks only the FDC cascade path
/// (IRQ 2 on the master, IRQ 6).
fn initialize_pic(bus: &mut AtBus) {
    bus.io_write_byte(0x20, 0x11);
    bus.io_write_byte(0x21, 0x08);
    bus.io_write_byte(0x21, 0x04);
    bus.io_write_byte(0x21, 0x01);
    bus.io_write_byte(0xA0, 0x11);
    bus.io_write_byte(0xA1, 0x70);
    bus.io_write_byte(0xA1, 0x02);
    bus.io_write_byte(0xA1, 0x01);
    bus.io_write_byte(0x21, !0x44);
    bus.io_write_byte(0xA1, 0xFF);
}

/// Programs DMA channel 2 for a device-to-memory (write) or
/// memory-to-device (read) transfer of `length` bytes at `address`.
fn program_dma_channel2(bus: &mut AtBus, address: u32, length: u16, to_memory: bool) {
    let mode = if to_memory { 0x46 } else { 0x4A };
    bus.io_write_byte(0x0B, mode);
    bus.io_write_byte(0x0C, 0x00);
    bus.io_write_byte(0x04, address as u8);
    bus.io_write_byte(0x04, (address >> 8) as u8);
    bus.io_write_byte(0x81, (address >> 16) as u8);
    let count = length - 1;
    bus.io_write_byte(0x0C, 0x00);
    bus.io_write_byte(0x05, count as u8);
    bus.io_write_byte(0x05, (count >> 8) as u8);
    bus.io_write_byte(0x0A, 0x02);
    bus.io_write_byte(0xD4, 0x00);
}

/// Longest time of a command in milliseconds.
const COMMAND_MILLISECONDS: u64 = 3_000;

/// Time in milliseconds that covers the reset polling at every data rate.
const RESET_POLL_MILLISECONDS: u64 = 5;

/// Time in milliseconds that covers the signal hold after a motor start.
const MOTOR_START_MILLISECONDS: u64 = 700;

/// Runs the scheduled events until the FDC enters the result phase
/// (MSR = RQM | DIO | CB).
fn pump_until_result(bus: &mut AtBus) {
    let limit = bus.current_cycle() + u64::from(CPU_CLOCK_HZ) / 1000 * COMMAND_MILLISECONDS;
    while bus.current_cycle() < limit {
        if bus.io_read_byte(0x3F4) & 0xD0 == 0xD0 {
            return;
        }
        let next = bus.next_event_cycle().expect("a pending event");
        bus.set_current_cycle(next.max(bus.current_cycle() + 1));
    }
    panic!(
        "FDC did not reach the result phase, MSR = {:#04X}",
        bus.io_read_byte(0x3F4)
    );
}

/// Runs the bus for a time in milliseconds.
fn pump_milliseconds(bus: &mut AtBus, milliseconds: u64) {
    let target = bus.current_cycle() + u64::from(CPU_CLOCK_HZ) / 1000 * milliseconds;
    while bus.current_cycle() < target {
        let step = bus
            .next_event_cycle()
            .unwrap_or(target)
            .clamp(bus.current_cycle() + 1, target);
        bus.set_current_cycle(step);
    }
}

/// Releases the controller from its reset with the motor of drive 0 on, takes
/// the four statuses of the reset polling, sends SPECIFY for the DMA mode and
/// selects a data rate. The drive gives its signals at the end.
fn start_controller(bus: &mut AtBus, rate_select: u8) {
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_milliseconds(bus, RESET_POLL_MILLISECONDS);
    for _ in 0..4 {
        bus.io_write_byte(0x3F5, 0x08);
        bus.io_read_byte(0x3F5);
        bus.io_read_byte(0x3F5);
    }
    for byte in [0x03, 0xDF, 0x02] {
        bus.io_write_byte(0x3F5, byte);
    }
    bus.io_write_byte(0x3F7, rate_select);
    pump_milliseconds(bus, MOTOR_START_MILLISECONDS);
}

/// Largest number of scheduled events a runtime floppy insert waits for its
/// arrival.
const ARRIVAL_EVENT_LIMIT: usize = 100_000;

/// Inserts `image` into `drive` while the bus runs and advances the bus
/// through its scheduled events until the disk arrives.
fn insert_arrived_floppy(bus: &mut AtBus, drive: usize, image: FloppyImage) {
    bus.insert_floppy(drive, image, None).unwrap();
    for _ in 0..ARRIVAL_EVENT_LIMIT {
        if bus.floppy_present(drive) {
            return;
        }
        let next_event = bus.next_event_cycle().expect("the arrival is scheduled");
        let next_cycle = next_event.max(bus.current_cycle() + 1);
        bus.set_current_cycle(next_cycle);
    }
    panic!("the disk in drive {drive} did not arrive");
}

/// Reads the seven result bytes from the data register.
fn read_result7(bus: &mut AtBus) -> [u8; 7] {
    let mut result = [0u8; 7];
    for byte in &mut result {
        *byte = bus.io_read_byte(0x3F5);
    }
    result
}

/// Issues READ DATA for C/H/R with N=2 and EOT=18.
fn issue_read(bus: &mut AtBus, cylinder: u8, head: u8, record: u8) {
    for byte in [0x46, head << 2, cylinder, head, record, 2, 18, 0x1B, 0xFF] {
        bus.io_write_byte(0x3F5, byte);
    }
}

#[test]
fn multi_sector_dma_read_stops_at_terminal_count_and_raises_irq6() {
    let mut bus = build_bus();
    initialize_pic(&mut bus);
    bus.insert_floppy(0, patterned_1440k(), None).unwrap();

    start_controller(&mut bus, 0x00);

    // Two sectors into RAM at 0x2000; EOT allows the full track.
    program_dma_channel2(&mut bus, 0x2000, 1024, true);
    issue_read(&mut bus, 0, 0, 1);
    pump_until_result(&mut bus);

    assert!(bus.has_irq(), "IRQ 6 pending after completion");
    let vector = bus.acknowledge_irq();
    assert_eq!(vector, 0x08 + 6);

    let result = read_result7(&mut bus);
    assert_eq!(result[0], 0x00, "ST0 normal termination");
    assert_eq!(result[1], 0x00, "ST1 clear");
    assert_eq!(&result[3..7], &[0, 0, 3, 2], "C/H/R/N after two sectors");

    for offset in 0..512u32 {
        assert_eq!(bus.read_byte(0x2000 + offset), 0, "sector 1 byte {offset}");
    }
    for offset in 0..512u32 {
        assert_eq!(bus.read_byte(0x2200 + offset), 1, "sector 2 byte {offset}");
    }
}

#[test]
fn dma_write_persists_sector_data() {
    let mut bus = build_bus();
    bus.insert_floppy(0, patterned_1440k(), None).unwrap();
    start_controller(&mut bus, 0x00);

    for offset in 0..512u32 {
        bus.write_byte(0x3000 + offset, 0xC3);
    }
    program_dma_channel2(&mut bus, 0x3000, 512, false);
    // WRITE DATA, C=0 H=0 R=5, N=2, EOT=5.
    for byte in [0x45, 0x00, 0, 0, 5, 2, 5, 0x1B, 0xFF] {
        bus.io_write_byte(0x3F5, byte);
    }
    pump_until_result(&mut bus);
    let result = read_result7(&mut bus);
    assert_eq!(result[0], 0x00);
    assert_eq!(&result[3..7], &[1, 0, 1, 2], "C/H/R/N after EOT");

    // Read the sector back through the FDC.
    program_dma_channel2(&mut bus, 0x4000, 512, true);
    issue_read(&mut bus, 0, 0, 5);
    pump_until_result(&mut bus);
    read_result7(&mut bus);
    for offset in 0..512u32 {
        assert_eq!(bus.read_byte(0x4000 + offset), 0xC3);
    }
}

#[test]
fn partial_write_fills_the_sector_with_zeros() {
    // WRITE DATA and WRITE DELETED DATA of 100 bytes to sector 5. A verify
    // transfer of 512 bytes puts no byte on the bus, and the controller writes the
    // last command byte that is in its data latch.
    for (command, dma_mode, length, written, filled) in [
        (0x45, 0x4A, 100, 0xC3, 0x00),
        (0x49, 0x4A, 100, 0xC3, 0x00),
        (0x45, 0x42, 512, 0xFF, 0xFF),
    ] {
        let mut bus = build_bus();
        bus.insert_floppy(0, patterned_1440k(), None).unwrap();
        start_controller(&mut bus, 0x00);

        for offset in 0..512 {
            bus.write_byte(0x3000 + offset, 0xC3);
        }
        program_dma_channel2(&mut bus, 0x3000, length, false);
        bus.io_write_byte(0x0B, dma_mode);
        for byte in [command, 0x00, 0, 0, 5, 2, 18, 0x1B, 0xFF] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        assert_eq!(read_result7(&mut bus), [0, 0, 0, 0, 0, 6, 2]);

        for (address, record) in [(0x4000, 5), (0x4200, 6)] {
            program_dma_channel2(&mut bus, address, 512, true);
            issue_read(&mut bus, 0, 0, record);
            pump_until_result(&mut bus);
            read_result7(&mut bus);
        }
        for (range, expected) in [(0..100, written), (100..512, filled), (512..1024, 0x05)] {
            for offset in range {
                assert_eq!(bus.read_byte(0x4000 + offset), expected, "byte {offset}");
            }
        }
    }
}

#[test]
fn multi_track_read_continues_on_side_1() {
    let mut bus = build_bus();
    bus.insert_floppy(0, patterned_1440k(), None).unwrap();
    start_controller(&mut bus, 0x00);

    program_dma_channel2(&mut bus, 0x2000, 1024, true);
    for byte in [0xC6, 0x00, 0, 0, 18, 2, 18, 0x1B, 0xFF] {
        bus.io_write_byte(0x3F5, byte);
    }
    pump_until_result(&mut bus);
    assert_eq!(read_result7(&mut bus), [0x04, 0, 0, 0, 1, 2, 2]);
    for (address, expected) in [(0x2000, 17), (0x21FF, 17), (0x2200, 18), (0x23FF, 18)] {
        assert_eq!(bus.read_byte(address), expected);
    }
}

#[test]
fn scan_result_names_the_position_and_the_side() {
    const SCAN_EQUAL: u8 = 0x51;
    const MULTI_TRACK: u8 = 0x80;
    // The host value fits every sector or none.
    const MATCH: u8 = 0xFF;
    const MISS: u8 = 0x5A;

    // The host sends the first value for 512 bytes and the second value after it.
    for (command, record, end_of_track, step, length, host, expected) in [
        (
            SCAN_EQUAL,
            6,
            18,
            1,
            512,
            [MATCH, MISS],
            [0, 0, 0x08, 0, 0, 6],
        ),
        (
            SCAN_EQUAL,
            6,
            18,
            1,
            512,
            [MISS, MISS],
            [0, 0, 0x04, 0, 0, 7],
        ),
        (
            SCAN_EQUAL,
            6,
            18,
            1,
            100,
            [MATCH, MATCH],
            [0, 0, 0x04, 0, 0, 6],
        ),
        (
            SCAN_EQUAL,
            6,
            6,
            1,
            512,
            [MISS, MISS],
            [0, 0, 0x04, 1, 0, 1],
        ),
        (
            SCAN_EQUAL,
            6,
            6,
            1,
            1024,
            [MISS, MISS],
            [0, 0, 0x04, 1, 0, 1],
        ),
        (
            SCAN_EQUAL,
            17,
            18,
            2,
            1024,
            [MISS, MISS],
            [0x40, 0x04, 0, 0, 0, 19],
        ),
        (
            SCAN_EQUAL | MULTI_TRACK,
            18,
            18,
            2,
            512,
            [MISS, MISS],
            [0, 0, 0x04, 0, 1, 1],
        ),
        (
            SCAN_EQUAL | MULTI_TRACK,
            18,
            18,
            2,
            1024,
            [MISS, MATCH],
            [0x04, 0, 0x08, 0, 1, 1],
        ),
    ] {
        let mut bus = build_bus();
        bus.insert_floppy(0, patterned_1440k(), None).unwrap();
        start_controller(&mut bus, 0x00);

        for offset in 0..1024 {
            bus.write_byte(0x3000 + offset, host[offset as usize / 512]);
        }
        program_dma_channel2(&mut bus, 0x3000, length, false);
        for byte in [command, 0, 0, 0, record, 2, end_of_track, 0x1B, step] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        let result = read_result7(&mut bus);
        assert_eq!(result[..6], expected);
    }
}

/// Builds a 2HD disk with one track of 1024-byte sectors that hold the given
/// data. The records count up from 1.
fn image_1024(track: Vec<Vec<u8>>) -> FloppyImage {
    let sector_count = track.len() as u16;
    let sectors = (1..=u8::MAX)
        .zip(track)
        .map(|(record, data)| D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code: 3,
            sector_count,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data,
            source_offset: None,
        })
        .collect();
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::from("SCAN"),
        false,
        D88MediaType::Disk2HD,
        vec![Some(sectors)],
    ))
}

/// SCAN EQUAL compares 1024 bytes of each sector. A sector with less recorded
/// data never fits. The host sends the first value for 1024 bytes and
/// the second value after it.
#[test]
fn scan_compares_the_length_of_the_size_code() {
    for (track, host, length, expected) in [
        // The sector holds more data than its size code names.
        (
            vec![vec![0x11; 2048]],
            [0x11, 0x11],
            1024,
            [0, 0, 0x08, 0, 0, 1],
        ),
        (
            vec![vec![0x11; 512]],
            [0x11, 0x11],
            1024,
            [0, 0, 0x04, 1, 0, 1],
        ),
        (
            vec![vec![], vec![0x11; 1024]],
            [0x11, 0x11],
            2048,
            [0, 0, 0x08, 0, 0, 2],
        ),
        (
            vec![vec![0x22; 1024], vec![], vec![0x11; 1024]],
            [0x33, 0x11],
            3072,
            [0, 0, 0x08, 0, 0, 3],
        ),
        (
            vec![vec![0x22; 1024], vec![]],
            [0x33, 0x33],
            2048,
            [0, 0, 0x04, 1, 0, 1],
        ),
    ] {
        let sector_count = track.len() as u8;
        let mut bus = build_bus();
        bus.insert_floppy(0, image_1024(track), None).unwrap();
        start_controller(&mut bus, 0x00);

        for offset in 0..3072 {
            bus.write_byte(0x3000 + offset, host[usize::from(offset >= 1024)]);
        }
        program_dma_channel2(&mut bus, 0x3000, length, false);
        for byte in [0x51, 0, 0, 0, 1, 3, sector_count, 0x1B, 1] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        let result = read_result7(&mut bus);
        assert_eq!(result[..6], expected);
    }
}

/// Sector 2 of three sectors carries a data address mark and a D88 status. The
/// DMA count covers three sectors. A read that skips sector 2 reaches the end of
/// the track before the terminal count. The host sends 0x22, the content of sector 2,
/// for a WRITE DATA and 0x22 or 0x33, the content of sector 3, for a SCAN EQUAL.
#[test]
fn command_follows_the_mark_and_the_defect_of_a_sector() {
    const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
    const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
    const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);
    const NO_DATA_MARK: (u8, u8) = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);
    const NO_ID_MARK: (u8, u8) = (0, D88_STATUS_NO_ID_ADDRESS_MARK);

    for (mark, command, first_record, host, read_values, expected) in [
        (DELETED, 0x46, 1, 0, vec![0x11, 0x22], [0, 0, 0x40, 0, 0, 2]),
        (
            DELETED,
            0x66,
            1,
            0,
            vec![0x11, 0x33],
            [0x40, 0x80, 0x40, 0, 0, 3],
        ),
        (DELETED, 0x4C, 2, 0, vec![0x22, 0x33], [0, 0, 0x40, 0, 0, 3]),
        (
            DATA_CRC,
            0x46,
            1,
            0,
            vec![0x11, 0x22],
            [0x40, 0x20, 0x20, 0, 0, 2],
        ),
        (ID_CRC, 0x46, 1, 0, vec![0x11], [0x40, 0x20, 0, 0, 0, 2]),
        (ID_CRC, 0x45, 2, 0x22, vec![], [0x40, 0x20, 0, 0, 0, 2]),
        (
            NO_DATA_MARK,
            0x46,
            1,
            0,
            vec![0x11],
            [0x40, 0x01, 0x01, 0, 0, 2],
        ),
        (NO_ID_MARK, 0x46, 1, 0, vec![0x11], [0x40, 0x01, 0, 0, 0, 2]),
        (DELETED, 0x51, 1, 0x33, vec![], [0, 0, 0x44, 0, 0, 2]),
        (DELETED, 0x51, 1, 0x22, vec![], [0, 0, 0x48, 0, 0, 2]),
        (DELETED, 0x71, 1, 0x33, vec![], [0, 0, 0x48, 0, 0, 3]),
        (DELETED, 0x71, 1, 0x22, vec![], [0, 0, 0x44, 1, 0, 1]),
        (DATA_CRC, 0x51, 1, 0x22, vec![], [0x40, 0x20, 0x20, 0, 0, 2]),
    ] {
        let reads = matches!(command & 0x1F, 0x06 | 0x0C);
        let track = [0x11, 0x22, 0x33].map(|value| vec![value; 1024]);
        let mut image = image_1024(track.to_vec());
        let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
        (marked.deleted, marked.status) = mark;
        let mut bus = build_bus();
        bus.insert_floppy(0, image, None).unwrap();
        start_controller(&mut bus, 0x00);

        for offset in 0..3072 {
            bus.write_byte(0x3000 + offset, host);
        }
        program_dma_channel2(&mut bus, 0x3000, 3072, reads);
        for byte in [command, 0, 0, 0, first_record, 3, 3, 0x1B, 1] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        let result = read_result7(&mut bus);
        assert_eq!(
            result[..6],
            expected,
            "{mark:X?} {command:#04X} {host:#04X}"
        );
        for (index, &value) in (0..).zip(&read_values) {
            assert_eq!(bus.read_byte(0x3000 + index * 1024), value);
        }
        if reads {
            let end = 0x3000 + read_values.len() as u32 * 1024;
            assert_eq!(bus.read_byte(end), 0, "{mark:X?} {command:#04X}");
        }
    }
}

#[test]
fn missing_sector_reports_no_data() {
    // READ DATA, WRITE DATA and SCAN EQUAL of sector 19 on an 18 sector track.
    for command in [0x46, 0x45, 0x51] {
        let mut bus = build_bus();
        bus.insert_floppy(0, patterned_1440k(), None).unwrap();
        start_controller(&mut bus, 0x00);

        program_dma_channel2(&mut bus, 0x3000, 512, command == 0x46);
        for byte in [command, 0x00, 0, 0, 19, 2, 36, 0x1B, 0x01] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        assert_eq!(read_result7(&mut bus), [0x40, 0x04, 0x00, 0, 0, 19, 2]);
    }
}

#[test]
fn dir_media_change_clears_on_seek() {
    let mut bus = build_bus();
    start_controller(&mut bus, 0x00);

    // Motor on, empty drive: change bit set.
    assert_eq!(bus.io_read_byte(0x3F7), 0xFF);

    insert_arrived_floppy(&mut bus, 0, patterned_1440k());
    assert_eq!(bus.io_read_byte(0x3F7), 0xFF, "insert latches the bit");

    // SEEK drive 0 to cylinder 1 steps the head and clears the latch.
    bus.io_write_byte(0x3F5, 0x0F);
    bus.io_write_byte(0x3F5, 0x00);
    bus.io_write_byte(0x3F5, 0x01);
    pump_milliseconds(&mut bus, 5);
    assert_eq!(bus.io_read_byte(0x3F7), 0x7F, "step clears the bit");
}

#[test]
fn data_rate_mismatch_fails_with_missing_address_mark() {
    let mut bus = build_bus();
    bus.insert_floppy(0, image_720k(), None).unwrap();
    start_controller(&mut bus, 0x00);

    // 500 kbps against 720 KB media.
    bus.io_write_byte(0x3F7, 0x00);
    program_dma_channel2(&mut bus, 0x2000, 512, true);
    issue_read(&mut bus, 0, 0, 1);
    pump_until_result(&mut bus);
    let result = read_result7(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
    assert_eq!(result[1], 0x01, "ST1 missing address mark");

    // 250 kbps matches.
    bus.io_write_byte(0x3F7, 0x02);
    program_dma_channel2(&mut bus, 0x2000, 512, true);
    issue_read(&mut bus, 0, 0, 1);
    pump_until_result(&mut bus);
    let result = read_result7(&mut bus);
    assert_eq!(result[0] & 0xC0, 0x00, "normal termination at 250 kbps");
}

#[test]
fn dor_reset_release_yields_polling_drain() {
    let mut bus = build_bus();

    // Release reset with the gate open.
    bus.io_write_byte(0x3F2, 0x0C);
    pump_milliseconds(&mut bus, RESET_POLL_MILLISECONDS);

    for drive in 0..4u8 {
        bus.io_write_byte(0x3F5, 0x08);
        let st0 = bus.io_read_byte(0x3F5);
        let pcn = bus.io_read_byte(0x3F5);
        assert_eq!(st0, 0xC0 | drive, "polling ST0 for drive {drive}");
        assert_eq!(pcn, 0);
    }
    bus.io_write_byte(0x3F5, 0x08);
    assert_eq!(bus.io_read_byte(0x3F5), 0x80, "fifth sense is invalid");
}

#[test]
fn cmos_floppy_types_follow_mounted_media() {
    let mut bus = build_bus();

    // Default: one 1.44 MB drive A.
    assert_eq!(bus.cmos_byte(0x10), 0x40);
    assert_eq!(bus.cmos_byte(0x14) & 0xC1, 0x01);

    // A 1.2 MB image in drive A and a 720 KB image in drive B.
    bus.insert_floppy(0, image_1200k(), None).unwrap();
    bus.insert_floppy(1, image_720k(), None).unwrap();
    assert_eq!(bus.cmos_byte(0x10), 0x23);
    assert_eq!(bus.cmos_byte(0x14) & 0xC1, 0x41, "two drives reported");

    // Ejecting drive B returns to a single 1.44 MB drive A default.
    bus.eject_floppy(1);
    bus.eject_floppy(0);
    assert_eq!(bus.cmos_byte(0x10), 0x40);
    assert_eq!(bus.cmos_byte(0x14) & 0xC1, 0x01);

    // The standard checksum stays valid after every update.
    let checksum: u16 = (0x10..=0x2D)
        .map(|index| u16::from(bus.cmos_byte(index)))
        .fold(0u16, u16::wrapping_add);
    let stored = (u16::from(bus.cmos_byte(0x2E)) << 8) | u16::from(bus.cmos_byte(0x2F));
    assert_eq!(checksum, stored);
}

/// Sector 1 is on the track in FM and in MFM. Each command reads and writes the
/// copy of its recording mode, and READ ID returns only the IDs of it.
#[test]
fn mixed_track_answers_in_the_recording_mode_of_the_command() {
    let track = [0xF1, 0x11, 0x22].map(|value| vec![value; 1024]);
    let mut image = image_1024(track.to_vec());
    for (slot, record) in [1, 1, 2].into_iter().enumerate() {
        image.sector_at_index_mut(0, slot).unwrap().record = record;
    }
    image.sector_at_index_mut(0, 0).unwrap().mfm_flag = D88_SINGLE_DENSITY_FLAG;
    let mut bus = build_bus();
    bus.insert_floppy(0, image, None).unwrap();
    start_controller(&mut bus, 0x00);

    // Four IDs end the sequence of two MFM IDs at its start.
    for (mode, value, records) in [(0x40, 0x11, [1, 2, 1, 2]), (0x00, 0xF1, [1, 1, 1, 1])] {
        for record in records {
            bus.io_write_byte(0x3F5, mode | 0x0A);
            bus.io_write_byte(0x3F5, 0x00);
            pump_until_result(&mut bus);
            assert_eq!(read_result7(&mut bus), [0, 0, 0, 0, 0, record, 3]);
        }
        // READ DATA, WRITE DATA of another value and READ DATA again.
        for (command, host) in [(0x06, value), (0x05, value + 1), (0x06, value + 1)] {
            if command == 0x05 {
                for offset in 0..1024 {
                    bus.write_byte(0x3000 + offset, host);
                }
            }
            program_dma_channel2(&mut bus, 0x3000, 1024, command == 0x06);
            for byte in [mode | command, 0, 0, 0, 1, 3, 1, 0x1B, 0xFF] {
                bus.io_write_byte(0x3F5, byte);
            }
            pump_until_result(&mut bus);
            assert_eq!(read_result7(&mut bus)[..3], [0, 0, 0]);
            assert_eq!(bus.read_byte(0x3000), host);
        }
    }
}

/// Address of the progress byte of [`READ_PROGRAM`]. It counts the start of the
/// reset, of the seek and of the read, and the end of the read.
const PROGRAM_STAGE: u32 = 0x7A00;

/// Address of the number of the IRQ 6 requests of [`READ_PROGRAM`].
const PROGRAM_INTERRUPTS: u32 = 0x7A01;

/// Address of the statuses and the result bytes of [`READ_PROGRAM`].
const PROGRAM_RESULTS: u32 = 0x7A10;

/// Address of the DMA buffer of [`READ_PROGRAM`].
const PROGRAM_BUFFER: u32 = 0x9000;

/// Stage of [`READ_PROGRAM`] after the read.
const PROGRAM_FINISHED: u8 = 4;

/// Boot sector at 0000:7C00. It hooks IRQ 6, resets the controller, takes the
/// four statuses, seeks to cylinder 2 and reads a sector through DMA channel 2.
/// It waits for IRQ 6 after the reset, the seek and the read.
#[rustfmt::skip]
const READ_PROGRAM: &[u8] = &[
    0xFA, // start: cli
    0x31, 0xC0, // xor ax, ax
    0x8E, 0xD8, // mov ds, ax
    0x8E, 0xD0, // mov ss, ax
    0xBC, 0x00, 0x7A, // mov sp, 0x7a00
    0xC7, 0x06, 0x38, 0x00, 0xCD, 0x7C, // mov word [0x0e*4], isr
    0xA3, 0x3A, 0x00, // mov [0x0e*4+2], ax
    0xA3, 0x00, 0x7A, // mov [STAGE], ax
    0xE4, 0x21, // in al, 0x21
    0x24, 0xBF, // and al, 0xbf
    0xE6, 0x21, // out 0x21, al
    0xFB, // sti
    0xBA, 0xF2, 0x03, // mov dx, 0x3f2
    0xB0, 0x18, // mov al, 0x18
    0xEE, // out dx, al
    0xB0, 0x1C, // mov al, 0x1c
    0xEE, // out dx, al
    0xFE, 0x06, 0x00, 0x7A, // inc byte [STAGE]
    0xB3, 0x01, // mov bl, 1
    0xE8, 0x74, 0x00, // call wait_irq
    0xBF, 0x10, 0x7A, // mov di, RESULT
    0xB9, 0x04, 0x00, // mov cx, 4
    0x51, // drain: push cx
    0xBE, 0xD8, 0x7C, // mov si, sense
    0xB9, 0x01, 0x00, // mov cx, 1
    0xE8, 0x6C, 0x00, // call send
    0xB9, 0x02, 0x00, // mov cx, 2
    0xE8, 0x76, 0x00, // call receive
    0x59, // pop cx
    0xE2, 0xED, // loop drain
    0xBA, 0xF7, 0x03, // mov dx, 0x3f7
    0x30, 0xC0, // xor al, al
    0xEE, // out dx, al
    0xBE, 0xD9, 0x7C, // mov si, specify
    0xB9, 0x03, 0x00, // mov cx, 3
    0xE8, 0x54, 0x00, // call send
    0xB9, 0x03, 0x00, // mov cx, 3
    0xE8, 0x4E, 0x00, // call send
    0xFE, 0x06, 0x00, 0x7A, // inc byte [STAGE]
    0x43, // inc bx
    0xE8, 0x3E, 0x00, // call wait_irq
    0xBE, 0xD8, 0x7C, // mov si, sense
    0xB9, 0x01, 0x00, // mov cx, 1
    0xE8, 0x3D, 0x00, // call send
    0xB9, 0x02, 0x00, // mov cx, 2
    0xE8, 0x47, 0x00, // call receive
    0xBE, 0xDF, 0x7C, // mov si, dma
    0xAD, // program: lodsw
    0x84, 0xC0, // test al, al
    0x74, 0x09, // jz read
    0x31, 0xD2, // xor dx, dx
    0x88, 0xC2, // mov dl, al
    0x88, 0xE0, // mov al, ah
    0xEE, // out dx, al
    0xEB, 0xF2, // jmp program
    0xBE, 0xF1, 0x7C, // read: mov si, command
    0xB9, 0x09, 0x00, // mov cx, 9
    0xE8, 0x1D, 0x00, // call send
    0xFE, 0x06, 0x00, 0x7A, // inc byte [STAGE]
    0x43, // inc bx
    0xE8, 0x0D, 0x00, // call wait_irq
    0xB9, 0x07, 0x00, // mov cx, 7
    0xE8, 0x1F, 0x00, // call receive
    0xFE, 0x06, 0x00, 0x7A, // inc byte [STAGE]
    0xF4, // park: hlt
    0xEB, 0xFD, // jmp park
    0xF4, // wait_irq: hlt
    0x38, 0x1E, 0x01, 0x7A, // cmp [IRQS], bl
    0x72, 0xF9, // jb wait_irq
    0xC3, // ret
    0xBA, 0xF4, 0x03, // send: mov dx, 0x3f4
    0xEC, // busy: in al, dx
    0x24, 0xC0, // and al, 0xc0
    0x3C, 0x80, // cmp al, 0x80
    0x75, 0xF9, // jne busy
    0x42, // inc dx
    0xAC, // lodsb
    0xEE, // out dx, al
    0xE2, 0xF1, // loop send
    0xC3, // ret
    0xBA, 0xF4, 0x03, // receive: mov dx, 0x3f4
    0xEC, // busy: in al, dx
    0x24, 0xC0, // and al, 0xc0
    0x3C, 0xC0, // cmp al, 0xc0
    0x75, 0xF9, // jne busy
    0x42, // inc dx
    0xEC, // in al, dx
    0x88, 0x05, // mov [di], al
    0x47, // inc di
    0xE2, 0xEF, // loop receive
    0xC3, // ret
    0x50, // isr: push ax
    0xFE, 0x06, 0x01, 0x7A, // inc byte [IRQS]
    0xB0, 0x20, // mov al, 0x20
    0xE6, 0x20, // out 0x20, al
    0x58, // pop ax
    0xCF, // iret
    0x08, // sense: SENSE INTERRUPT STATUS
    0x03, 0xDF, 0x02, // SPECIFY: SRT = Dh, HUT = Fh, HLT = 1, DMA
    0x0F, 0x00, 0x02, // SEEK of drive 0 to cylinder 2
    0x0B, 0x46, // dma: mode: device to memory
    0x0C, 0x00, // dma: clear the flip-flop
    0x04, 0x00, // dma: address 9000h, low byte
    0x04, 0x90, // dma: address, high byte
    0x05, 0xFF, // dma: count 1FFh, low byte
    0x05, 0x01, // dma: count, high byte
    0x81, 0x00, // dma: page 0
    0x0A, 0x02, // dma: unmask channel 2
    0x00, 0x00, // dma: end of the DMA ports
    0x46, 0x00, 0x02, 0x00, 0x04, 0x02, 0x12, 0x1B, 0xFF, // READ DATA of C/H/R 2/0/4
];

/// Returns a machine that boots [`READ_PROGRAM`] through the HLE BIOS from a 1.44
/// MB disk whose other sectors hold their linear number.
fn machine_with_read_program() -> AtMachine<NoTrace> {
    let mut data: Vec<u8> = (0..1_474_560).map(|offset| (offset / 512) as u8).collect();
    data[..512].fill(0);
    data[..READ_PROGRAM.len()].copy_from_slice(READ_PROGRAM);
    data[510..512].copy_from_slice(&[0x55, 0xAA]);
    let mut machine = machine_with_roms(AtModel::At486Dx50, LoadedRoms::hle_stub_set());
    machine
        .bus
        .insert_floppy(0, FloppyImage::from_img_bytes(&data).unwrap(), None)
        .unwrap();
    machine
}

/// Runs the machine until `reached` returns `true`.
fn run_until(
    machine: &mut AtMachine<NoTrace>,
    mut reached: impl FnMut(&mut AtMachine<NoTrace>) -> bool,
) {
    /// Cycles of one slice of the run.
    const SLICE: u64 = 2_000;
    /// Longest run in slices: 10 seconds.
    const SLICES: u64 = 10 * 50_000_000 / SLICE;
    for _ in 0..SLICES {
        if reached(machine) {
            return;
        }
        machine.run_for(SLICE);
    }
    panic!("the program did not reach the stage");
}

/// Checks the interrupts, the statuses, the result and the data of the program.
fn assert_program_result(machine: &mut AtMachine<NoTrace>) {
    assert_eq!(machine.bus.read_byte(PROGRAM_INTERRUPTS), 3);
    let results: Vec<u8> = (0..17)
        .map(|offset| machine.bus.read_byte(PROGRAM_RESULTS + offset))
        .collect();
    assert_eq!(results[..8], [0xC0, 0, 0xC1, 0, 0xC2, 0, 0xC3, 0]);
    assert_eq!(results[8..10], [0x20, 2], "status of the seek");
    assert_eq!(results[10..], [0, 0, 0, 2, 0, 5, 2], "result of the read");
    // Cylinder 2, head 0, record 4.
    let expected = (2 * 2 * 18 + 3) as u8;
    for offset in 0..512 {
        assert_eq!(machine.bus.read_byte(PROGRAM_BUFFER + offset), expected);
    }
}

#[test]
fn boot_program_reads_a_sector_with_dma_and_irq_6() {
    let mut machine = machine_with_read_program();
    run_until(&mut machine, |machine| {
        machine.bus.read_byte(PROGRAM_STAGE) == PROGRAM_FINISHED
            && machine.bus.read_byte(PROGRAM_INTERRUPTS) == 3
    });
    assert_program_result(&mut machine);
}

/// The program continues from a state of its reset polling, its seek, its search
/// and its transfer in the same way.
#[test]
fn boot_program_continues_exactly_from_a_save_state() {
    /// Cycles from the capture to the comparison: two seconds.
    const REPLAY_CYCLES: u64 = 100_000_000;
    let mut machine = machine_with_read_program();
    run_until(&mut machine, |machine| {
        machine.bus.read_byte(PROGRAM_INTERRUPTS) == 0 && machine.bus.read_byte(PROGRAM_STAGE) == 1
    });
    let mut states = vec![machine.capture_state().unwrap()];
    for stage in [2, 3] {
        run_until(&mut machine, |machine| {
            machine.bus.read_byte(PROGRAM_STAGE) == stage
        });
        states.push(machine.capture_state().unwrap());
    }
    run_until(&mut machine, |machine| {
        machine.bus.read_byte(PROGRAM_BUFFER + 100) != 0
    });
    assert_eq!(machine.bus.read_byte(PROGRAM_BUFFER + 511), 0);
    states.push(machine.capture_state().unwrap());

    for state in &states {
        let ends = [(), ()].map(|()| {
            machine.restore_state(state).unwrap();
            machine.run_for(REPLAY_CYCLES);
            machine.capture_state().unwrap().payload().to_vec()
        });
        assert!(ends[0] == ends[1]);
        assert_eq!(machine.bus.read_byte(PROGRAM_STAGE), PROGRAM_FINISHED);
        assert_program_result(&mut machine);
    }
}
