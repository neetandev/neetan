//! Tests for the WD17xx-family floppy disk controller.

use device::{
    floppy::{
        FloppyImage, MountedFloppy,
        d88::{D88Disk, D88MediaType, D88Sector},
    },
    floppy_drive::{FD1155D, MediaDensity},
    wd17xx_fdc::{
        RotationalTiming, WD17XX_PLATFORM_FM_TOWNS, WD17XX_PLATFORM_MSX, WD17XX_PLATFORM_X1,
        Wd17xxFdc, Wd17xxOutcome,
    },
};

type TownsWd17xxFdc = Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS>;
type X1Wd17xxFdc = Wd17xxFdc<WD17XX_PLATFORM_X1>;
type MsxWd17xxFdc = Wd17xxFdc<WD17XX_PLATFORM_MSX>;

/// Controller clock used by the tests.
const CPU_CLOCK_HZ: u32 = 16_000_000;
/// Timing of the controller with 5.25-inch drives.
const TIMING: RotationalTiming = RotationalTiming::fd179x(FD1155D);
/// Machine cycle of the first command. An index pulse passed the head just ahead
/// of it: the disk turned 3 times in 500 ms after the first 250 ms.
const COMMAND_CYCLE: u64 = 12_000_000;
/// Machine cycle of the power-on mounts.
const POWER_ON_CYCLE: u64 = 0;
/// Insert delay of the power-on mounts: the disk is present at once.
const NO_INSERT_DELAY_CYCLES: u64 = 0;
/// Number of sectors in the fixture track.
const SECTORS_PER_TRACK: u8 = 8;
/// Fixture sector size in bytes.
const SECTOR_SIZE: usize = 256;
/// Fixture sector size code.
const SIZE_CODE: u8 = 1;

/// Drive-control IRQ-enable bit.
const IRQ_ENABLE: u8 = 0x01;
/// Drive-control double-density bit.
const DOUBLE_DENSITY: u8 = 0x02;
/// Drive-control side-one bit.
const SIDE_ONE: u8 = 0x04;
/// Drive-control motor bit.
const MOTOR: u8 = 0x10;

/// Status busy bit.
const STATUS_BUSY: u8 = 0x01;
/// Status data-request bit.
const STATUS_DRQ: u8 = 0x02;
/// Status track-zero bit.
const STATUS_TRACK00: u8 = 0x04;
/// Status lost-data bit.
const STATUS_LOST_DATA: u8 = 0x04;
/// Status CRC-error bit.
const STATUS_CRC_ERROR: u8 = 0x08;
/// Status record-not-found bit.
const STATUS_RECORD_NOT_FOUND: u8 = 0x10;
/// Status write-protect bit.
const STATUS_WRITE_PROTECT: u8 = 0x40;

fn sector_fill(record: u8) -> u8 {
    0x10u8.wrapping_add(record)
}

/// Builds a single-track (cylinder 0, head 0) 2HD disk with 8 known sectors.
fn make_disk() -> D88Disk {
    let mut sectors = Vec::new();
    for record in 1..=SECTORS_PER_TRACK {
        sectors.push(D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code: SIZE_CODE,
            sector_count: u16::from(SECTORS_PER_TRACK),
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0u8; 5],
            data: vec![sector_fill(record); SECTOR_SIZE],
            source_offset: None,
        });
    }
    D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk2HD,
        vec![Some(sectors)],
    )
}

/// Builds a controller with a disk in drive 0 and the high density selected.
fn controller_with_disk<const PLATFORM: u8>(disk: D88Disk) -> Wd17xxFdc<PLATFORM> {
    let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
    fdc.insert(
        0,
        MountedFloppy::new(FloppyImage::from_d88(disk), None),
        POWER_ON_CYCLE,
        NO_INSERT_DELAY_CYCLES,
    );
    fdc.set_media_density(MediaDensity::High, POWER_ON_CYCLE);
    fdc
}

fn make_controller() -> TownsWd17xxFdc {
    let mut fdc = controller_with_disk(make_disk());
    // Enable IRQ and spin up the motor; select side 0.
    fdc.write_drive_control(IRQ_ENABLE | DOUBLE_DENSITY | MOTOR, POWER_ON_CYCLE);
    fdc
}

/// Runs the tasks until a transfer starts or the command ends. Returns the last
/// cycle, which is at least `now`, and the last outcome.
fn run_tasks<const PLATFORM: u8>(fdc: &mut Wd17xxFdc<PLATFORM>, now: u64) -> (u64, Wd17xxOutcome) {
    let mut last = now;
    while let Some(cycle) = fdc.next_task_cycle() {
        let outcome = fdc.run_task(cycle);
        last = cycle;
        let transfers_block = outcome.dma_read.is_some() || outcome.dma_write_len.is_some();
        if transfers_block || fdc.next_drq_cycle().is_some() {
            return (last, outcome);
        }
    }
    (last, Wd17xxOutcome::default())
}

/// Writes a command at cycle `now` and runs it as [`run_tasks`] does.
fn run_command<const PLATFORM: u8>(
    fdc: &mut Wd17xxFdc<PLATFORM>,
    command: u8,
    now: u64,
) -> (u64, Wd17xxOutcome) {
    fdc.write_command(command, now);
    run_tasks(fdc, now)
}

/// Runs a read command at cycle `now` and takes its block. Returns the end cycle
/// of the command and the block.
fn read_block(fdc: &mut TownsWd17xxFdc, command: u8, now: u64) -> (u64, Vec<u8>) {
    let (cycle, outcome) = run_command(fdc, command, now);
    let data = outcome.dma_read.expect("the read yields DMA data");
    fdc.on_read_dma_complete(cycle, data.len());
    (run_tasks(fdc, cycle).0, data)
}

/// Runs a write command at cycle `now` with a block that `fill` builds from the
/// requested length. Returns the end cycle of the command.
fn write_block(
    fdc: &mut TownsWd17xxFdc,
    command: u8,
    now: u64,
    fill: impl FnOnce(usize) -> Vec<u8>,
) -> u64 {
    let (cycle, outcome) = run_command(fdc, command, now);
    let length = outcome.dma_write_len.expect("the write requests DMA data");
    fdc.on_write_dma_complete(&fill(length));
    run_tasks(fdc, cycle).0
}

#[test]
fn restore_seeks_to_track_zero() {
    let mut fdc = make_controller();
    // Move off track 0 first.
    fdc.write_data_register(5);
    let (now, _) = run_command(&mut fdc, 0x10, COMMAND_CYCLE); // Seek to 5
    assert_eq!(fdc.read_status(now) & STATUS_TRACK00, 0);

    let (now, _) = run_command(&mut fdc, 0x00, now); // Restore
    assert!(fdc.irq_line(), "Restore should raise IRQ when enabled");

    let status = fdc.read_status(now);
    assert_eq!(status & STATUS_BUSY, 0, "BUSY must clear after Restore");
    assert_ne!(status & STATUS_TRACK00, 0, "TRACK0 must be set at track 0");
    assert!(!fdc.irq_line(), "reading status clears the IRQ");
    assert_eq!(fdc.read_track_register(), 0);
}

#[test]
fn seek_updates_track_register() {
    let mut fdc = make_controller();
    fdc.write_data_register(12);
    run_command(&mut fdc, 0x10, COMMAND_CYCLE); // Seek
    assert_eq!(fdc.read_track_register(), 12);
}

#[test]
fn read_sector_returns_data_and_completes() {
    let mut fdc = make_controller();
    fdc.write_sector_register(3, 0);
    let (now, data) = read_block(&mut fdc, 0x80, COMMAND_CYCLE); // Read single sector
    assert_eq!(data, [sector_fill(3); SECTOR_SIZE]);

    assert!(fdc.irq_line());
    let status = fdc.read_status(now);
    assert_eq!(status & STATUS_BUSY, 0);
    assert_eq!(status & STATUS_LOST_DATA, 0);
    assert_eq!(status & STATUS_RECORD_NOT_FOUND, 0);
}

#[test]
fn short_dma_read_sets_lost_data() {
    let mut fdc = make_controller();
    fdc.write_sector_register(1, 0);
    let (now, outcome) = run_command(&mut fdc, 0x80, COMMAND_CYCLE);
    let data = outcome.dma_read.unwrap();
    // The DMA channel accepted fewer bytes than the sector length.
    fdc.on_read_dma_complete(now, data.len() - 1);
    let status = fdc.read_status(now);
    assert_ne!(
        status & STATUS_LOST_DATA,
        0,
        "partial read must flag LOST DATA"
    );
}

#[test]
fn missing_sector_reports_record_not_found() {
    let mut fdc = make_controller();
    fdc.write_sector_register(99, 0); // No such record on the track.
    let (now, outcome) = run_command(&mut fdc, 0x80, COMMAND_CYCLE);
    assert!(outcome.dma_read.is_none());
    let status = fdc.read_status(now);
    assert_ne!(status & STATUS_RECORD_NOT_FOUND, 0);
}

/// Builds a single-track disk mixing 1024-byte and 512-byte records, like the
/// Arcus data disks (five N=3 records plus one N=2 record per track).
fn make_mixed_size_disk() -> D88Disk {
    let mut sectors = Vec::new();
    for record in 1..=5u8 {
        sectors.push(D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code: 3,
            sector_count: 6,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0u8; 5],
            data: vec![sector_fill(record); 1024],
            source_offset: None,
        });
    }
    sectors.push(D88Sector {
        cylinder: 0,
        head: 0,
        record: 6,
        size_code: 2,
        sector_count: 6,
        mfm_flag: 0x00,
        deleted: 0x00,
        status: 0x00,
        reserved: [0u8; 5],
        data: vec![sector_fill(6); 512],
        source_offset: None,
    });
    D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk2HD,
        vec![Some(sectors)],
    )
}

#[test]
fn read_sector_matches_by_id_and_ignores_the_size_code() {
    // The WD179x compares only the ID's track and record (and optionally the
    // side) when searching for a sector; the size code is taken from the found
    // ID, so a track mixing sector sizes delivers each record's own length.
    let mut fdc = controller_with_disk(make_mixed_size_disk());
    fdc.write_drive_control(IRQ_ENABLE | DOUBLE_DENSITY | MOTOR, POWER_ON_CYCLE);

    fdc.write_sector_register(6, 0);
    let (now, data) = read_block(&mut fdc, 0x80, COMMAND_CYCLE); // Read single sector
    assert_eq!(data, [sector_fill(6); 512]);

    let status = fdc.read_status(now);
    assert_eq!(status & STATUS_BUSY, 0);
    assert_eq!(status & STATUS_RECORD_NOT_FOUND, 0);
}

#[test]
fn write_sector_round_trips() {
    let mut fdc = make_controller();
    fdc.write_sector_register(4, 0);
    // Write single sector
    let now = write_block(&mut fdc, 0xA0, COMMAND_CYCLE, |length| {
        assert_eq!(length, SECTOR_SIZE);
        vec![0xAB; length]
    });
    assert!(fdc.irq_line());

    // Read it back.
    let (_, read) = read_block(&mut fdc, 0x80, now);
    assert_eq!(read, [0xAB; SECTOR_SIZE]);
}

#[test]
fn read_address_returns_chrn() {
    let mut fdc = make_controller();
    fdc.write_sector_register(7, 0);
    // The head loads and settles ahead of the index pulse.
    let start = COMMAND_CYCLE - 400_000;
    let (_, id) = read_block(&mut fdc, 0xC0, start); // Read Address
    assert_eq!(id.len(), 6);
    assert_eq!(id[0], 0, "cylinder");
    assert_eq!(id[1], 0, "head");
    assert_eq!(id[2], 1, "first record");
    assert_eq!(id[3], SIZE_CODE, "size code");
    // Read Address copies the track address into the sector register.
    assert_eq!(fdc.read_sector_register(), 0);
}

#[test]
fn force_interrupt_clears_busy() {
    let mut fdc = make_controller();
    fdc.write_sector_register(1, 0);
    fdc.write_command(0x80, COMMAND_CYCLE); // start a command (BUSY)
    assert_ne!(fdc.read_status(COMMAND_CYCLE) & STATUS_BUSY, 0);
    fdc.write_command(0xD0, COMMAND_CYCLE); // Force Interrupt, no IRQ
    let status = fdc.read_status(COMMAND_CYCLE);
    assert_eq!(status & STATUS_BUSY, 0);
    assert!(!fdc.irq_line());
    assert_eq!(fdc.next_task_cycle(), None);
}

#[test]
fn force_interrupt_with_immediate_flag_raises_irq() {
    let mut fdc = make_controller();
    fdc.write_command(0xD8, COMMAND_CYCLE); // Force Interrupt, immediate IRQ
    let cycle = fdc.next_task_cycle().expect("the interrupt is scheduled");
    fdc.run_task(cycle);
    assert!(fdc.irq_line());
}

#[test]
fn command_fe_is_a_noop() {
    let mut fdc = make_controller();
    fdc.write_command(0xFE, COMMAND_CYCLE);
    let status = fdc.read_status(COMMAND_CYCLE);
    assert_eq!(status & STATUS_BUSY, 0);
    assert_eq!(fdc.next_task_cycle(), None);
}

#[test]
fn irq_mask_disabled_suppresses_interrupt() {
    let mut fdc: TownsWd17xxFdc = controller_with_disk(make_disk());
    // Motor on but IRQ mask cleared (bit0 = 0 -> disabled per errata).
    fdc.write_drive_control(MOTOR, POWER_ON_CYCLE);
    let (now, _) = run_command(&mut fdc, 0x00, COMMAND_CYCLE); // Restore
    assert!(
        !fdc.irq_line(),
        "IRQ must stay low when the mask bit is clear"
    );
    assert_eq!(fdc.read_status(now) & STATUS_BUSY, 0);
}

#[test]
fn drive_status_reports_ready_and_no_change() {
    let mut fdc = make_controller();
    let status = fdc.read_drive_status(COMMAND_CYCLE);
    // Disk present from power-on -> DSKCHG clear (bit 0). Motor on + ready -> bit 1.
    assert_eq!(status & 0x01, 0, "no media change for a power-on disk");
    assert_ne!(
        status & 0x02,
        0,
        "FREADY set with motor on and disk present"
    );

    fdc.eject(0);
    let status = fdc.read_drive_status(COMMAND_CYCLE);
    assert_ne!(status & 0x01, 0, "DSKCHG latches after ejecting the disk");
}

#[test]
fn side_select_bit_sets_head_one() {
    let mut fdc = make_controller();
    // Side bit high should select side 1 (errata: 0 = side 0, 1 = side 1).
    let control = IRQ_ENABLE | DOUBLE_DENSITY | MOTOR | SIDE_ONE;
    fdc.write_drive_control(control, POWER_ON_CYCLE);
    // The single-track fixture has no head-1 track, so a read finds no ID field.
    let (_, outcome) = run_command(&mut fdc, 0xC0, COMMAND_CYCLE);
    assert!(
        outcome.dma_read.is_none(),
        "selecting side 1 must address head 1, which has no sectors here"
    );
}

fn make_pio_controller() -> X1Wd17xxFdc {
    let mut fdc = controller_with_disk(make_disk());
    fdc.set_motor(true, POWER_ON_CYCLE);
    fdc.set_irq_enable(true);
    fdc
}

/// Reads one sector through the data register with a read at every data request.
/// The command starts at cycle `now`. Returns the end cycle and the data.
fn read_sector_pio(fdc: &mut X1Wd17xxFdc, now: u64) -> (u64, Vec<u8>) {
    let (mut now, outcome) = run_command(fdc, 0x80, now);
    // PIO mode stages the data internally instead of requesting a DMA block.
    assert!(outcome.dma_read.is_none());
    let mut bytes = Vec::new();
    while let Some(request) = fdc.next_drq_cycle() {
        assert_eq!(fdc.read_status(request - 1) & STATUS_DRQ, 0);
        assert_ne!(fdc.read_status(request) & STATUS_DRQ, 0);
        bytes.push(fdc.read_data_pio(request));
        assert!(!fdc.drq(), "a read drops DRQ until the next slot");
        now = request;
    }
    (run_tasks(fdc, now).0, bytes)
}

#[test]
fn pio_read_sector_streams_bytes_via_data_register() {
    let mut fdc = make_pio_controller();
    fdc.write_sector_register(3, 0);
    let (now, bytes) = read_sector_pio(&mut fdc, COMMAND_CYCLE);
    assert_eq!(bytes, [sector_fill(3); SECTOR_SIZE]);
    assert!(fdc.irq_line(), "the command completes with an IRQ");
    assert_eq!(fdc.read_status(now), 0);
}

#[test]
fn pio_write_sector_round_trips_via_data_register() {
    let mut fdc = make_pio_controller();
    fdc.write_sector_register(4, 0);
    let (mut now, outcome) = run_command(&mut fdc, 0xA0, COMMAND_CYCLE); // Write single sector
    assert!(outcome.dma_write_len.is_none(), "PIO does not request DMA");

    let new_data: Vec<u8> = (0..=255).collect();
    for &byte in &new_data {
        now = fdc.next_drq_cycle().expect("the write requests each byte");
        assert_ne!(
            fdc.read_status(now) & STATUS_DRQ,
            0,
            "DRQ asserts at each data-rate slot"
        );
        fdc.write_data_pio(byte, now);
        assert!(!fdc.drq(), "accepting a byte drops DRQ until the next slot");
    }
    assert_eq!(fdc.next_drq_cycle(), None);
    let (now, _) = run_tasks(&mut fdc, now);
    assert!(fdc.irq_line());
    assert_eq!(fdc.read_status(now), 0);

    // Read it back over the DMA-free PIO path.
    let (_, read) = read_sector_pio(&mut fdc, now);
    assert_eq!(read, new_data);
}

#[test]
fn pio_data_register_write_latches_seek_target() {
    let mut fdc = make_pio_controller();

    // Leave a stale, nonzero value in the data register by reading a sector.
    fdc.write_sector_register(3, 0);
    let (now, _) = read_sector_pio(&mut fdc, COMMAND_CYCLE);
    assert_eq!(fdc.read_data_register(), sector_fill(3));

    // The IPL loads the target track into the data register, then issues SEEK.
    fdc.write_data_pio(5, now);
    run_command(&mut fdc, 0x10, now); // Seek

    assert_eq!(
        fdc.read_track_register(),
        5,
        "SEEK must use the freshly written data-register target, not a stale byte"
    );
}

fn make_msx_controller(disk: D88Disk) -> MsxWd17xxFdc {
    let mut controller = controller_with_disk(disk);
    controller.set_irq_enable(true);
    controller.set_motor(true, POWER_ON_CYCLE);
    controller
}

#[test]
fn msx_unserviced_drq_sets_lost_data() {
    let mut controller = make_msx_controller(make_disk());
    run_command(&mut controller, 0x80, COMMAND_CYCLE);

    let assertion = controller
        .next_pio_event_cycle()
        .expect("the first byte requests service");
    controller.run_pio_event(assertion);
    assert!(controller.drq());

    let deadline = controller
        .next_pio_event_cycle()
        .expect("an asserted request has a deadline");
    controller.run_pio_event(deadline);
    assert_ne!(controller.read_status(deadline) & STATUS_LOST_DATA, 0);
}

#[test]
fn msx_propagates_sector_crc_errors() {
    let mut disk = make_disk();
    disk.find_sector_on_track_index_mut(0, 0, 0, 1, SIZE_CODE)
        .expect("fixture sector exists")
        .status = 0xB0;
    let mut controller = make_msx_controller(disk);
    let (mut now, _) = run_command(&mut controller, 0x80, COMMAND_CYCLE);
    let mut bytes = 0;
    while let Some(request) = controller.next_drq_cycle() {
        controller.read_data_pio(request);
        bytes += 1;
        now = request;
    }
    assert_eq!(bytes, SECTOR_SIZE);
    let (now, _) = run_tasks(&mut controller, now);
    assert_eq!(controller.read_status(now), STATUS_CRC_ERROR);
}

#[test]
fn write_protected_media_rejects_sector_writes() {
    let mut disk = make_disk();
    disk.write_protected = true;
    let mut controller = make_msx_controller(disk);
    let (now, _) = run_command(&mut controller, 0xA0, COMMAND_CYCLE);
    assert_eq!(controller.next_drq_cycle(), None);
    assert_eq!(controller.read_status(now), STATUS_WRITE_PROTECT);
}

#[test]
fn multi_sector_read_advances_until_no_record_follows() {
    let mut controller = make_controller();
    controller.write_sector_register(1, 0);
    controller.write_command(0x90, COMMAND_CYCLE);
    let mut now = COMMAND_CYCLE;
    for record in 1..=SECTORS_PER_TRACK {
        let (cycle, outcome) = run_tasks(&mut controller, now);
        let data = outcome.dma_read.expect("each record produces data");
        assert_eq!(data, [sector_fill(record); SECTOR_SIZE]);
        controller.on_read_dma_complete(cycle, data.len());
        now = cycle;
    }
    let (now, outcome) = run_tasks(&mut controller, now);
    assert!(outcome.dma_read.is_none());
    assert_eq!(controller.read_sector_register(), SECTORS_PER_TRACK + 1);
    assert_eq!(controller.read_status(now), STATUS_RECORD_NOT_FOUND);
}

#[test]
fn read_and_write_track_use_hardware_commands() {
    let mut controller = make_controller();
    let (now, track) = read_block(&mut controller, 0xE0, COMMAND_CYCLE);
    assert_eq!(track.len(), usize::from(SECTORS_PER_TRACK) * SECTOR_SIZE);

    let now = write_block(&mut controller, 0xF0, now, |length| {
        let mut format_stream = vec![0x4E; length];
        // MFM sync byte, ID address mark and ID field.
        format_stream[..6].copy_from_slice(&[0xF5, 0xFE, 0, 0, 1, SIZE_CODE]);
        format_stream
    });

    controller.write_sector_register(1, now);
    let (_, data) = read_block(&mut controller, 0x80, now);
    assert_eq!(data, [0xE5; SECTOR_SIZE]);
}
