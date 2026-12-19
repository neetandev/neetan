//! Bus-level tests for the AT FDC wiring: DMA channel 2 transfers,
//! terminal count, DIR media change, data-rate mismatch, the reset
//! polling drain, and CMOS floppy drive types.

use common::Bus;
use device::floppy::{
    D88Disk, D88MediaType, D88Sector, FloppyImage,
    d88::{
        D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR, D88_STATUS_DELETED,
        D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK, D88_STATUS_NO_ID_ADDRESS_MARK,
    },
};
use machine_at::{AtBus, LoadedRoms};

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

/// Pumps scheduled events until the FDC enters the result phase
/// (MSR = RQM | DIO | CB) or the iteration budget runs out.
fn pump_until_result(bus: &mut AtBus) {
    for _ in 0..64 {
        if bus.io_read_byte(0x3F4) & 0xD0 == 0xD0 {
            return;
        }
        let next = bus.next_event_cycle().expect("a pending event");
        bus.set_current_cycle(next);
    }
    panic!(
        "FDC did not reach the result phase, MSR = {:#04X}",
        bus.io_read_byte(0x3F4)
    );
}

/// Pumps events for roughly one millisecond of bus time.
fn pump_one_millisecond(bus: &mut AtBus) {
    let target = bus.current_cycle() + u64::from(CPU_CLOCK_HZ) / 1000;
    while bus.current_cycle() < target {
        let step = bus
            .next_event_cycle()
            .unwrap_or(target)
            .clamp(bus.current_cycle() + 1, target);
        bus.set_current_cycle(step);
    }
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

    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);
    bus.io_write_byte(0x3F7, 0x00);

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
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);
    bus.io_write_byte(0x3F7, 0x00);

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
    // transfer of 1024 bytes sends no byte and leaves both sectors untouched.
    for (command, dma_mode, length, next_record, written, filled) in [
        (0x45, 0x4A, 100, 6, 0xC3, 0x00),
        (0x49, 0x4A, 100, 6, 0xC3, 0x00),
        (0x45, 0x42, 1024, 7, 0x04, 0x04),
    ] {
        let mut bus = build_bus();
        bus.insert_floppy(0, patterned_1440k(), None).unwrap();
        bus.io_write_byte(0x3F2, DOR_RUNNING);
        pump_one_millisecond(&mut bus);
        bus.io_write_byte(0x3F7, 0x00);

        for offset in 0..512 {
            bus.write_byte(0x3000 + offset, 0xC3);
        }
        program_dma_channel2(&mut bus, 0x3000, length, false);
        bus.io_write_byte(0x0B, dma_mode);
        for byte in [command, 0x00, 0, 0, 5, 2, 18, 0x1B, 0xFF] {
            bus.io_write_byte(0x3F5, byte);
        }
        pump_until_result(&mut bus);
        assert_eq!(read_result7(&mut bus), [0, 0, 0, 0, 0, next_record, 2]);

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
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);
    bus.io_write_byte(0x3F7, 0x00);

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
        bus.io_write_byte(0x3F2, DOR_RUNNING);
        pump_one_millisecond(&mut bus);
        bus.io_write_byte(0x3F7, 0x00);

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
/// data. The records count up from `first_record`.
fn image_1024(first_record: u8, track: Vec<Vec<u8>>) -> FloppyImage {
    let sector_count = track.len() as u16;
    let sectors = (first_record..=u8::MAX)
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

/// SCAN EQUAL compares at most 1024 bytes of each sector, and an empty sector
/// takes no byte of the host. The host sends the first value for 1024 bytes and
/// the second value after it.
#[test]
fn scan_compares_the_sector_size_and_passes_an_empty_sector() {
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
            [0, 0, 0x08, 0, 0, 1],
        ),
        (
            vec![vec![], vec![0x11; 1024]],
            [0x11, 0x11],
            1024,
            [0, 0, 0x08, 0, 0, 2],
        ),
        (
            vec![vec![0x22; 1024], vec![], vec![0x11; 1024]],
            [0x33, 0x11],
            2048,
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
        bus.insert_floppy(0, image_1024(1, track), None).unwrap();
        bus.io_write_byte(0x3F2, DOR_RUNNING);
        pump_one_millisecond(&mut bus);
        bus.io_write_byte(0x3F7, 0x00);

        for offset in 0..2048 {
            bus.write_byte(0x3000 + offset, host[offset as usize / 1024]);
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
/// DMA count covers three sectors. The host sends 0x22, the content of sector 2,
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
        (DELETED, 0x66, 1, 0, vec![0x11, 0x33], [0, 0, 0x40, 1, 0, 1]),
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
        let mut image = image_1024(1, track.to_vec());
        let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
        (marked.deleted, marked.status) = mark;
        let mut bus = build_bus();
        bus.insert_floppy(0, image, None).unwrap();
        bus.io_write_byte(0x3F2, DOR_RUNNING);
        pump_one_millisecond(&mut bus);
        bus.io_write_byte(0x3F7, 0x00);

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

/// The track has the empty records 0 to 255. A step of 2 from record 2 never
/// reaches the odd EOT.
#[test]
fn scan_of_only_empty_sectors_ends_with_an_error() {
    let mut bus = build_bus();
    bus.insert_floppy(0, image_1024(0, vec![Vec::new(); 256]), None)
        .unwrap();
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);
    bus.io_write_byte(0x3F7, 0x00);

    program_dma_channel2(&mut bus, 0x3000, 1024, false);
    for byte in [0x51, 0, 0, 0, 2, 3, 5, 0x1B, 2] {
        bus.io_write_byte(0x3F5, byte);
    }
    pump_until_result(&mut bus);
    assert_eq!(read_result7(&mut bus), [0x40, 0x04, 0x00, 0, 0, 2, 3]);
}

#[test]
fn missing_sector_reports_no_data() {
    // READ DATA, WRITE DATA and SCAN EQUAL of sector 19 on an 18 sector track.
    for command in [0x46, 0x45, 0x51] {
        let mut bus = build_bus();
        bus.insert_floppy(0, patterned_1440k(), None).unwrap();
        bus.io_write_byte(0x3F2, DOR_RUNNING);
        pump_one_millisecond(&mut bus);
        bus.io_write_byte(0x3F7, 0x00);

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
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);

    // Motor on, empty drive: change bit set.
    assert_eq!(bus.io_read_byte(0x3F7), 0xFF);

    insert_arrived_floppy(&mut bus, 0, patterned_1440k());
    assert_eq!(bus.io_read_byte(0x3F7), 0xFF, "insert latches the bit");

    // SEEK drive 0 to cylinder 1 steps the head and clears the latch.
    bus.io_write_byte(0x3F5, 0x0F);
    bus.io_write_byte(0x3F5, 0x00);
    bus.io_write_byte(0x3F5, 0x01);
    pump_one_millisecond(&mut bus);
    pump_one_millisecond(&mut bus);
    assert_eq!(bus.io_read_byte(0x3F7), 0x7F, "step clears the bit");
}

#[test]
fn data_rate_mismatch_fails_with_missing_address_mark() {
    let mut bus = build_bus();
    bus.insert_floppy(0, image_720k(), None).unwrap();
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);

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
    pump_one_millisecond(&mut bus);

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
    let mut image = image_1024(1, track.to_vec());
    for (slot, record) in [1, 1, 2].into_iter().enumerate() {
        image.sector_at_index_mut(0, slot).unwrap().record = record;
    }
    image.sector_at_index_mut(0, 0).unwrap().mfm_flag = D88_SINGLE_DENSITY_FLAG;
    let mut bus = build_bus();
    bus.insert_floppy(0, image, None).unwrap();
    bus.io_write_byte(0x3F2, DOR_RUNNING);
    pump_one_millisecond(&mut bus);
    bus.io_write_byte(0x3F7, 0x00);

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
