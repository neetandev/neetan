//! MB8877 floppy controller PIO-path tests.

mod harness;

use std::path::PathBuf;

use common::{CpuZ80, Machine};
use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};
use harness::{build_machine, run_bus_cycles};
use machine_x1::X1Model;

/// FDC register ports.
const FDC_STATUS_COMMAND: u16 = 0x0FF8;
const FDC_TRACK: u16 = 0x0FF9;
const FDC_SECTOR: u16 = 0x0FFA;
const FDC_DATA: u16 = 0x0FFB;
const FDC_CONTROL: u16 = 0x0FFC;
const FDC_CONTROL_MFM: u16 = 0x0FFD;

/// WD1793 command opcodes.
const CMD_RESTORE: u8 = 0x00;
const CMD_READ_SECTOR: u8 = 0x80;
const CMD_READ_MULTI_SECTOR: u8 = 0x90;
const CMD_WRITE_MULTI_SECTOR: u8 = 0xB0;

/// Status register bits.
const STATUS_BUSY: u8 = 0x01;
const STATUS_DRQ: u8 = 0x02;
const STATUS_RECORD_NOT_FOUND: u8 = 0x10;

/// Machine cycles that cover the time from a motor start to the ready signal
/// of the drive.
const MOTOR_START_CYCLES: u64 = 1_700_000;

/// Cycles between two polls of the status register, below one byte period.
const DRQ_POLL_CYCLES: u64 = 32;
/// Polls until a missing data request fails a test. They last longer than the
/// spin-up of the drive and one revolution.
const DRQ_POLL_LIMIT: usize = 100_000;

/// Machine cycles that cover the spin-up of the drive, the wait for the
/// sectors of a command and their transfer.
const SECTOR_ACCESS_CYCLES: u64 = 4_000_000;

/// Machine cycles that cover a multi-sector command. It searches for the record
/// after the last one until the fifth index pulse.
const MULTI_SECTOR_CYCLES: u64 = 2 * SECTOR_ACCESS_CYCLES;

/// Builds a 256-byte sector whose data ramps from `first_value`.
fn make_sector(record: u8, sector_count: u16, first_value: u8) -> D88Sector {
    D88Sector {
        cylinder: 0,
        head: 0,
        record,
        size_code: 1,
        sector_count,
        mfm_flag: 0x00,
        deleted: 0x00,
        status: 0x00,
        reserved: [0; 5],
        data: (0..256)
            .map(|index| first_value.wrapping_add(index as u8))
            .collect(),
        source_offset: None,
    }
}

fn synthetic_disk(sectors: Vec<D88Sector>) -> FloppyImage {
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::from("TEST"),
        false,
        D88MediaType::Disk2D,
        vec![Some(sectors)],
    ))
}

/// Selects drive 0 (motor on, side 0) and MFM density, and waits until the
/// drive is ready.
fn select_drive(bus: &mut machine_x1::X1Bus) {
    bus.io_write(FDC_CONTROL, 0x80); // drive 0, motor on
    bus.io_read(FDC_CONTROL_MFM); // MFM density
    run_bus_cycles(bus, MOTOR_START_CYCLES);
}

/// Polls the status register until the controller requests a byte.
fn wait_for_drq(bus: &mut machine_x1::X1Bus) {
    for _ in 0..DRQ_POLL_LIMIT {
        if bus.io_read(FDC_STATUS_COMMAND).0 & STATUS_DRQ != 0 {
            return;
        }
        run_bus_cycles(bus, DRQ_POLL_CYCLES);
    }
    panic!("FDC did not assert DRQ");
}

/// Polls for the next data request and reads its byte.
fn read_ready_byte(bus: &mut machine_x1::X1Bus) -> u8 {
    wait_for_drq(bus);
    bus.io_read(FDC_DATA).0
}

#[test]
fn read_sector_streams_the_data_over_pio() {
    let mut machine = build_machine(X1Model::X1);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x10)]),
        PathBuf::from("test.d88"),
    );

    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);

    let data: Vec<u8> = (0..256).map(|_| read_ready_byte(bus)).collect();
    let expected: Vec<u8> = (0..256)
        .map(|index| 0x10u8.wrapping_add(index as u8))
        .collect();
    assert_eq!(data, expected);

    // The command ends once the CRC bytes passed the head.
    run_bus_cycles(bus, SECTOR_ACCESS_CYCLES);
    let status = bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status & (STATUS_DRQ | STATUS_BUSY), 0);
}

#[test]
fn save_state_replays_a_partial_pio_sector() {
    let mut machine = build_machine(X1Model::X1);
    machine.bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x30)]),
        PathBuf::from("test.d88"),
    );
    select_drive(&mut machine.bus);
    machine.bus.io_write(FDC_TRACK, 0);
    machine.bus.io_write(FDC_SECTOR, 1);
    machine.bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    for _ in 0..43 {
        read_ready_byte(&mut machine.bus);
    }
    let snapshot = machine.capture_state().unwrap();

    let expected: Vec<u8> = (43..256)
        .map(|_| read_ready_byte(&mut machine.bus))
        .collect();
    let expected_state = machine.capture_state().unwrap();

    machine.restore_state(&snapshot).unwrap();
    let replayed: Vec<u8> = (43..256)
        .map(|_| read_ready_byte(&mut machine.bus))
        .collect();
    let replayed_state = machine.capture_state().unwrap();

    assert_eq!(replayed, expected);
    assert_eq!(replayed_state.payload(), expected_state.payload());
}

#[test]
fn restore_seeks_to_track_zero() {
    let mut machine = build_machine(X1Model::X1);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x00)]),
        PathBuf::from("test.d88"),
    );

    select_drive(bus);
    // Pretend the head is elsewhere, then restore.
    bus.io_write(FDC_TRACK, 5);
    bus.io_write(FDC_STATUS_COMMAND, CMD_RESTORE);
    run_bus_cycles(bus, 200_000);

    // Restore clears busy and zeroes the track register.
    let status = bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status & STATUS_BUSY, 0);
    assert_eq!(bus.io_read(FDC_TRACK).0, 0);
}

#[test]
fn read_without_media_reports_not_ready() {
    let mut machine = build_machine(X1Model::X1);
    let bus = &mut machine.bus;

    select_drive(bus);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    run_bus_cycles(bus, 100_000);

    // With no disk the drive is not ready (status bit 7) and no data is staged.
    let status = bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status & 0x80, 0x80);
    assert_eq!(status & STATUS_DRQ, 0);
}

/// Work RAM address of the endless loop the CPU runs during a DMA transfer.
const IDLE_LOOP_ADDRESS: u16 = 0xF000;

/// Runs the CPU in an endless loop for one budget of `cycles`. The CPU takes
/// over the bus time that a DMA transfer steals from it.
fn run_idle_loop(machine: &mut machine_x1::X1Machine, cycles: u64) {
    machine.bus.poke_byte(IDLE_LOOP_ADDRESS, 0x18); // JR -2
    machine.bus.poke_byte(IDLE_LOOP_ADDRESS + 1, 0xFE);
    machine.main_cpu.set_pc(IDLE_LOOP_ADDRESS);
    machine.run_for(cycles);
}

/// Z80 DMA control port (mirror 0x1F80-0x1F8F).
const DMA_PORT: u16 = 0x1F80;
/// Z80 DMA WR6 command: load the running address/counter from the programmed values.
const DMA_CMD_LOAD: u8 = 0xCF;
/// Z80 DMA WR6 command: enable the controller.
const DMA_CMD_ENABLE: u8 = 0x87;

/// Programs and arms the DMA for a floppy read into memory the way real
/// loaders do: port A fixed on the FDC data register (0x0FFB) in I/O space as
/// the source, port B incrementing over `target` in memory as the destination,
/// byte operating mode, `block_len + 1` bytes. Optionally arms an end-of-block
/// interrupt vectored through `vector`.
fn program_dma(bus: &mut machine_x1::X1Bus, target: u16, block_len: u16, interrupt: Option<u8>) {
    bus.io_write(DMA_PORT, 0xC3); // WR6: reset
    bus.io_write(DMA_PORT, 0x7D); // WR0: transfer, port A source, addr/len follow
    bus.io_write(DMA_PORT, 0xFB); // port A = FDC data register 0x0FFB
    bus.io_write(DMA_PORT, 0x0F);
    bus.io_write(DMA_PORT, (block_len & 0xFF) as u8);
    bus.io_write(DMA_PORT, (block_len >> 8) as u8);
    bus.io_write(DMA_PORT, 0x2C); // WR1: port A addresses I/O, fixed
    bus.io_write(DMA_PORT, 0x10); // WR2: port B addresses memory, incrementing
    if let Some(vector) = interrupt {
        // WR4: byte mode, port B address low/high and interrupt control follow.
        bus.io_write(DMA_PORT, 0x9D);
        bus.io_write(DMA_PORT, (target & 0xFF) as u8);
        bus.io_write(DMA_PORT, (target >> 8) as u8);
        // Interrupt on end of block, and an interrupt vector follows.
        bus.io_write(DMA_PORT, 0x02 | 0x10);
        bus.io_write(DMA_PORT, vector);
        // WR3: enable interrupts.
        bus.io_write(DMA_PORT, 0xA0);
    } else {
        // WR4: byte mode, port B address low/high follow.
        bus.io_write(DMA_PORT, 0x8D);
        bus.io_write(DMA_PORT, (target & 0xFF) as u8);
        bus.io_write(DMA_PORT, (target >> 8) as u8);
    }
    bus.io_write(DMA_PORT, DMA_CMD_LOAD);
    bus.io_write(DMA_PORT, DMA_CMD_ENABLE);
}

#[test]
fn turbo_read_sector_transfers_over_dma() {
    let mut machine = build_machine(X1Model::X1Turbo);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x10)]),
        PathBuf::from("test.d88"),
    );

    // Target the always-RAM upper half so the read-back is unambiguous.
    program_dma(bus, 0x8000, 0x00FF, None);

    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    run_idle_loop(&mut machine, SECTOR_ACCESS_CYCLES);
    let bus = &mut machine.bus;

    // The DMA moved the whole sector into work RAM; the bytes match the PIO test's
    // expected ramp.
    let data: Vec<u8> = (0..256)
        .map(|index| bus.peek_byte(0x8000 + index))
        .collect();
    let expected: Vec<u8> = (0..256)
        .map(|index| 0x10u8.wrapping_add(index as u8))
        .collect();
    assert_eq!(data, expected);

    // The DMA path never asserts the PIO DRQ handshake; the command completes.
    let status = bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status & (STATUS_DRQ | STATUS_BUSY), 0);
}

/// Programs the DMA the way the Arcus loader does for a VRAM-bound read: port A
/// fixed on the FDC data register (0x0FFB) in I/O space as the source, port B
/// incrementing over `target` in I/O space as the destination.
fn program_dma_to_io(bus: &mut machine_x1::X1Bus, target: u16, block_len: u16) {
    bus.io_write(DMA_PORT, 0xC3); // WR6: reset
    bus.io_write(DMA_PORT, 0x83); // WR6: disable
    bus.io_write(DMA_PORT, 0x7D); // WR0: mode 1, port A source, addr/len follow
    bus.io_write(DMA_PORT, 0xFB);
    bus.io_write(DMA_PORT, 0x0F);
    bus.io_write(DMA_PORT, (block_len & 0xFF) as u8);
    bus.io_write(DMA_PORT, (block_len >> 8) as u8);
    bus.io_write(DMA_PORT, 0x2C); // WR1: port A addresses I/O, fixed
    bus.io_write(DMA_PORT, 0x18); // WR2: port B addresses I/O, incrementing
    bus.io_write(DMA_PORT, 0x8D); // WR4: port B address low/high follow
    bus.io_write(DMA_PORT, (target & 0xFF) as u8);
    bus.io_write(DMA_PORT, (target >> 8) as u8);
    bus.io_write(DMA_PORT, DMA_CMD_LOAD);
    bus.io_write(DMA_PORT, DMA_CMD_ENABLE);
}

#[test]
fn turbo_dma_with_io_destination_streams_into_bitmap_vram() {
    let mut machine = build_machine(X1Model::X1Turbo);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x10)]),
        PathBuf::from("test.d88"),
    );

    // Games stream sector data straight into the I/O-mapped bitmap VRAM; the
    // blue-plane window starts at port 0x4000.
    program_dma_to_io(bus, 0x4000, 0x00FF);

    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    run_idle_loop(&mut machine, SECTOR_ACCESS_CYCLES);
    let bus = &mut machine.bus;

    let data: Vec<u8> = (0..256)
        .map(|index| bus.io_read(0x4000 + index).0)
        .collect();
    let expected: Vec<u8> = (0..256)
        .map(|index| 0x10u8.wrapping_add(index as u8))
        .collect();
    assert_eq!(data, expected);

    // The bytes went to VRAM through I/O cycles, not to work RAM.
    assert!((0..256).all(|index| bus.peek_byte(0x4000 + index) == 0));

    let status = bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status & (STATUS_DRQ | STATUS_BUSY), 0);
}

#[test]
fn turbo_dma_end_of_block_raises_its_interrupt() {
    let mut machine = build_machine(X1Model::X1Turbo);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x00)]),
        PathBuf::from("test.d88"),
    );

    program_dma(bus, 0x8000, 0x00FF, Some(0x60));
    assert!(!bus.has_irq());

    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    run_idle_loop(&mut machine, SECTOR_ACCESS_CYCLES);
    let bus = &mut machine.bus;

    // The end-of-block interrupt vectors through the DMA's programmed vector.
    assert!(bus.has_irq());
    assert_eq!(bus.acknowledge_irq().1, 0x60);
    assert!(!bus.has_irq());
}

/// Data bytes of a 512-byte sector.
const LARGE_SECTOR_SIZE: usize = 512;
/// Bytes of the two-sector transfer.
const MULTI_SECTOR_SIZE: usize = 2 * LARGE_SECTOR_SIZE;
/// Work RAM address of the two-sector transfer.
const MULTI_SECTOR_BUFFER: u16 = 0x8000;

/// Direction of a DMA transfer between the FDC and work RAM.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DmaDirection {
    FdcToMemory,
    MemoryToFdc,
}

/// Programs and arms a continuous mode DMA of the two-sector transfer between
/// the FDC data register on port A and `MULTI_SECTOR_BUFFER` on port B.
fn program_continuous_dma(bus: &mut machine_x1::X1Bus, direction: DmaDirection) {
    let [length_low, length_high] = ((MULTI_SECTOR_SIZE - 1) as u16).to_le_bytes();
    let [address_low, address_high] = MULTI_SECTOR_BUFFER.to_le_bytes();
    // WR0: transfer with port A or port B as source, addr/len follow.
    let transfer = match direction {
        DmaDirection::FdcToMemory => 0x7D,
        DmaDirection::MemoryToFdc => 0x79,
    };
    bus.io_write(DMA_PORT, 0xC3); // WR6: reset
    bus.io_write(DMA_PORT, transfer);
    bus.io_write(DMA_PORT, 0xFB); // port A = FDC data register 0x0FFB
    bus.io_write(DMA_PORT, 0x0F);
    bus.io_write(DMA_PORT, length_low);
    bus.io_write(DMA_PORT, length_high);
    bus.io_write(DMA_PORT, 0x2C); // WR1: port A addresses I/O, fixed
    bus.io_write(DMA_PORT, 0x10); // WR2: port B addresses memory, incrementing
    bus.io_write(DMA_PORT, 0xAD); // WR4: continuous mode, port B address follows
    bus.io_write(DMA_PORT, address_low);
    bus.io_write(DMA_PORT, address_high);
    bus.io_write(DMA_PORT, DMA_CMD_LOAD);
    bus.io_write(DMA_PORT, DMA_CMD_ENABLE);
}

/// Runs a multi-sector `command` over two 512-byte sectors filled with 0x11 and
/// 0x22 while the DMA transfers the data in `direction`.
fn run_multi_sector_dma(command: u8, direction: DmaDirection) -> machine_x1::X1Machine {
    let mut machine = build_machine(X1Model::X1Turbo);
    let sectors = [0x11, 0x22]
        .into_iter()
        .zip(1..)
        .map(|(fill, record)| D88Sector {
            size_code: 2,
            data: vec![fill; LARGE_SECTOR_SIZE],
            ..make_sector(record, 2, 0)
        })
        .collect();
    let bus = &mut machine.bus;
    bus.insert_floppy(0, synthetic_disk(sectors), PathBuf::from("test.d88"));
    if direction == DmaDirection::MemoryToFdc {
        for offset in 0..MULTI_SECTOR_SIZE {
            bus.poke_byte(MULTI_SECTOR_BUFFER + offset as u16, offset as u8);
        }
    }

    program_continuous_dma(bus, direction);
    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, command);
    run_idle_loop(&mut machine, MULTI_SECTOR_CYCLES);
    machine
}

#[test]
fn turbo_continuous_dma_reads_every_byte_of_a_multi_sector_transfer() {
    let mut machine = run_multi_sector_dma(CMD_READ_MULTI_SECTOR, DmaDirection::FdcToMemory);

    let data: Vec<u8> = (0..MULTI_SECTOR_SIZE)
        .map(|offset| machine.bus.peek_byte(MULTI_SECTOR_BUFFER + offset as u16))
        .collect();
    assert!(data[..LARGE_SECTOR_SIZE].iter().all(|&byte| byte == 0x11));
    assert!(data[LARGE_SECTOR_SIZE..].iter().all(|&byte| byte == 0x22));
    let status = machine.bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status, STATUS_RECORD_NOT_FOUND);
}

#[test]
fn turbo_continuous_dma_writes_every_byte_of_a_multi_sector_transfer() {
    let mut machine = run_multi_sector_dma(CMD_WRITE_MULTI_SECTOR, DmaDirection::MemoryToFdc);

    let status = machine.bus.io_read(FDC_STATUS_COMMAND).0;
    assert_eq!(status, STATUS_RECORD_NOT_FOUND);
    let expected: Vec<u8> = (0..LARGE_SECTOR_SIZE).map(|offset| offset as u8).collect();
    let image = machine
        .bus
        .mounted_floppy_image(0)
        .expect("drive 0 holds the disk");
    for record in 1..=2 {
        let sector = image.find_sector(0, 0, record, 2).expect("the sector");
        assert_eq!(sector.data, expected);
    }
}

#[test]
fn base_x1_uses_pio_not_dma() {
    // The base X1 has no DMA controller: 0x1F80 is open bus and the FDC still
    // streams over the PIO DRQ path.
    let mut machine = build_machine(X1Model::X1);
    let bus = &mut machine.bus;
    bus.insert_floppy(
        0,
        synthetic_disk(vec![make_sector(1, 1, 0x10)]),
        PathBuf::from("test.d88"),
    );
    assert_eq!(bus.io_read(DMA_PORT).0, 0xFF);

    select_drive(bus);
    bus.io_write(FDC_TRACK, 0);
    bus.io_write(FDC_SECTOR, 1);
    bus.io_write(FDC_STATUS_COMMAND, CMD_READ_SECTOR);
    wait_for_drq(bus);
}
