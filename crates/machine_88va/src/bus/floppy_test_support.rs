//! Disks, register accesses and guest sequences of the floppy tests.

use device::{
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
    upd765a_fdc::FdcPhase,
};

use super::test_support::test_bus;

/// Bus of the floppy tests.
pub(super) type TestBus = super::Pc88VaBus<common::NoTrace>;

/// Bytes of a sector of the test disks.
pub(super) const SECTOR_BYTES: usize = 256;

/// Size code (128 << N) of a sector of the test disks.
pub(super) const SECTOR_SIZE_CODE: u8 = 1;

/// Drive control port of the sub CPU.
pub(super) const DRIVE_CONTROL: u16 = 0xF4;

/// Motor control port of the sub CPU. A read asserts the terminal count.
pub(super) const MOTOR_CONTROL: u16 = 0xF8;

/// FDC main status port of the sub CPU.
pub(super) const FDC_STATUS: u16 = 0xFA;

/// FDC data port of the sub CPU.
pub(super) const FDC_DATA: u16 = 0xFB;

/// Interface mode port of the V30.
pub(super) const MAIN_MODE: u16 = 0x1B0;

/// Drive control port of the V30.
pub(super) const MAIN_DRIVE_CONTROL: u16 = 0x1B2;

/// Motor control port of the V30.
pub(super) const MAIN_MOTOR_CONTROL: u16 = 0x1B4;

/// FDC control port of the V30.
pub(super) const MAIN_CONTROL: u16 = 0x1B6;

/// FDC main status port of the V30.
pub(super) const MAIN_STATUS: u16 = 0x1B8;

/// FDC data port of the V30.
pub(super) const MAIN_DATA: u16 = 0x1BA;

/// Control port value that passes the byte requests to the DMA controller.
pub(super) const DMA_ENABLE: u8 = 0x10;

/// Motor control value with both motors on.
pub(super) const BOTH_MOTORS: u8 = 0x03;

/// Drive control value with both drives in the 2D mode.
pub(super) const MODE_2D: u8 = 0x00;

/// Drive control value with both drives in the 2DD mode.
pub(super) const MODE_2DD: u8 = 0x0C;

/// Drive control value with both drives in the 2HD mode.
pub(super) const MODE_2HD: u8 = 0x2F;

/// Memory address of the DMA buffer.
pub(super) const DMA_BUFFER: u32 = 0x3_0000;

/// Main status bit of a byte request (RQM).
const STATUS_REQUEST: u8 = 0x80;

/// Main status bit of a byte for the host (DIO).
const STATUS_TO_HOST: u8 = 0x40;

/// ST3 bit of the two side input, which carries the ready signal of the drive.
const ST3_DRIVE_READY: u8 = 0x08;

/// ST0 of an abnormal termination.
pub(super) const ABNORMAL: u8 = 0x40;

/// Deleted flag and D88 status of a sector.
pub(super) type SectorMark = (u8, u8);

/// CPU that is connected to the floppy interface in a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Path {
    /// The sub CPU in the intelligent mode. It serves each byte itself.
    Sub,
    /// The V30 in the DMA mode. The DMA controller serves each byte.
    Main,
}

/// Both CPUs.
pub(super) const PATHS: [Path; 2] = [Path::Sub, Path::Main];

/// Bytes that crossed the data port during the execution phase of a command, and
/// its result bytes.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Transfer {
    /// Bytes that the host read.
    pub data: Vec<u8>,
    /// Bytes that the host read or wrote.
    pub byte_count: usize,
    /// Result bytes.
    pub result: [u8; 7],
}

/// Returns the CPU that is connected to the floppy interface.
fn connected_path(bus: &TestBus) -> Path {
    if bus.fdc_dma_mode {
        Path::Main
    } else {
        Path::Sub
    }
}

/// Returns the sub-CPU cycles of `duration` milliseconds.
pub(super) fn milliseconds(bus: &TestBus, duration: u64) -> u64 {
    u64::from(bus.clocks.sub_clock_hz) * duration / 1000
}

/// Sets the time of both CPUs and serves what is due.
fn set_time(bus: &mut TestBus, main_cycle: u64) {
    common::Bus::set_current_cycle(bus, main_cycle);
    bus.set_sub_cycle(main_cycle >> bus.sub_to_main_shift);
}

/// Advances to the next FDC step or main event up to the sub-CPU cycle `limit`.
/// Returns `false` when none is due by then.
fn step_event(bus: &mut TestBus, limit: u64) -> bool {
    let shift = bus.sub_to_main_shift;
    let sub_step = bus.fdc_due_sub_cycle.saturating_mul(1 << shift);
    let next = bus
        .next_event_cycle()
        .unwrap_or(u64::MAX)
        .min(sub_step)
        .max(bus.current_cycle);
    if next > limit << shift {
        return false;
    }
    set_time(bus, next);
    true
}

/// Advances to the sub-CPU cycle `cycle` and serves the events on the way.
pub(super) fn run_to(bus: &mut TestBus, cycle: u64) {
    while step_event(bus, cycle) {}
    set_time(bus, cycle << bus.sub_to_main_shift);
}

/// Advances the bus by `duration` milliseconds.
pub(super) fn run_milliseconds(bus: &mut TestBus, duration: u64) {
    let end = bus.sub_cycle + milliseconds(bus, duration);
    run_to(bus, end);
}

/// Advances the bus until `condition` holds after an event. Fails after two
/// seconds of machine time.
pub(super) fn run_until(bus: &mut TestBus, mut condition: impl FnMut(&mut TestBus) -> bool) {
    let limit = bus.sub_cycle + milliseconds(bus, 2_000);
    while !condition(bus) {
        assert!(step_event(bus, limit), "the condition holds in time");
    }
}

/// Reads the main status register from the connected CPU.
pub(super) fn read_status(bus: &mut TestBus) -> u8 {
    match connected_path(bus) {
        Path::Sub => bus.sub_io_read(FDC_STATUS).0,
        Path::Main => bus.io_read(MAIN_STATUS).0,
    }
}

/// Reads the data register from the connected CPU.
pub(super) fn read_data(bus: &mut TestBus) -> u8 {
    match connected_path(bus) {
        Path::Sub => bus.sub_io_read(FDC_DATA).0,
        Path::Main => bus.io_read(MAIN_DATA).0,
    }
}

/// Writes the bytes of a command to the data register of the connected CPU.
pub(super) fn write_fdc_command(bus: &mut TestBus, bytes: &[u8]) {
    for &value in bytes {
        match connected_path(bus) {
            Path::Sub => bus.sub_io_write(FDC_DATA, value),
            Path::Main => bus.io_write(MAIN_DATA, value),
        };
    }
}

/// Writes the drive control port of the connected CPU.
pub(super) fn write_drive_control(bus: &mut TestBus, value: u8) {
    match connected_path(bus) {
        Path::Sub => bus.sub_io_write(DRIVE_CONTROL, value),
        Path::Main => bus.io_write(MAIN_DRIVE_CONTROL, value),
    };
}

/// Writes the motor control port of the connected CPU.
pub(super) fn write_motor_control(bus: &mut TestBus, value: u8) {
    match connected_path(bus) {
        Path::Sub => bus.sub_io_write(MOTOR_CONTROL, value),
        Path::Main => bus.io_write(MAIN_MOTOR_CONTROL, value),
    };
}

/// Returns whether the FDC interrupts the connected CPU.
pub(super) fn interrupted(bus: &TestBus) -> bool {
    match connected_path(bus) {
        Path::Sub => bus.sub_irq_pending(),
        Path::Main => bus.fdc_irq_active,
    }
}

/// Reads the seven result bytes of a data command.
pub(super) fn read_result(bus: &mut TestBus) -> [u8; 7] {
    assert_eq!(bus.fdc.state.phase, FdcPhase::Result);
    std::array::from_fn(|_| read_data(bus))
}

/// Advances to the next byte request for the host. Returns `false` when the
/// result phase starts first.
pub(super) fn run_to_byte(bus: &mut TestBus) -> bool {
    run_until(bus, |bus| {
        bus.fdc.state.phase == FdcPhase::Result || read_status(bus) & STATUS_REQUEST != 0
    });
    bus.fdc.state.phase == FdcPhase::Execution
}

/// Serves every byte of a started command as the sub CPU and reads its result.
/// A write takes the bytes of `host` and then its last one again. The terminal
/// count follows byte number `terminal_count` at once.
pub(super) fn serve_command(
    bus: &mut TestBus,
    host: &[u8],
    terminal_count: Option<usize>,
) -> Transfer {
    let mut data = Vec::new();
    let mut byte_count = 0;
    while run_to_byte(bus) {
        if read_status(bus) & STATUS_TO_HOST != 0 {
            data.push(read_data(bus));
        } else {
            let value = host.get(byte_count).or(host.last());
            write_fdc_command(bus, &[*value.expect("the host has a byte")]);
        }
        byte_count += 1;
        if terminal_count == Some(byte_count) {
            bus.sub_io_read(MOTOR_CONTROL);
        }
    }
    Transfer {
        data,
        byte_count,
        result: read_result(bus),
    }
}

/// Programs DMA channel 2 with an address and a count of `length` bytes. A
/// length of 0 selects 64 KiB.
pub(super) fn program_dma(bus: &mut TestBus, address: u32, length: usize) {
    let count = (length as u16).wrapping_sub(1);
    bus.io_write(0x161, 0x02);
    for (port, value) in (0x162..).zip(count.to_le_bytes()) {
        bus.io_write(port, value);
    }
    for (port, value) in (0x164..).zip(&address.to_le_bytes()[..3]) {
        bus.io_write(port, *value);
    }
}

/// Selects the direction of DMA channel 2 for a data command and unmasks it.
pub(super) fn open_dma(bus: &mut TestBus, command: u8) {
    const DIRECTION_TO_MEMORY: u8 = 0x04;
    const DIRECTION_FROM_MEMORY: u8 = 0x08;

    let reads = matches!(command & 0x1F, 0x02 | 0x06 | 0x0C);
    bus.io_write(
        0x16A,
        if reads {
            DIRECTION_TO_MEMORY
        } else {
            DIRECTION_FROM_MEMORY
        },
    );
    bus.io_write(0x16F, 0xFB);
    bus.io_write(MAIN_CONTROL, DMA_ENABLE);
}

/// Returns the next address of DMA channel 2.
pub(super) fn dma_address(bus: &TestBus) -> u32 {
    bus.dmac.address(2)
}

/// Programs the DMA controller at [`DMA_BUFFER`] for `length` bytes and starts a
/// command as the V30. A write takes the bytes of `host` and then its last one
/// again.
pub(super) fn start_dma_command(bus: &mut TestBus, bytes: &[u8], host: &[u8], length: usize) {
    for index in 0..length {
        let value = host.get(index).or(host.last()).copied().unwrap_or(0);
        common::Bus::write_byte(bus, DMA_BUFFER + index as u32, value);
    }
    program_dma(bus, DMA_BUFFER, length);
    open_dma(bus, bytes[0]);
    write_fdc_command(bus, bytes);
}

/// Runs a started command of the V30 to its interrupt and reads its result and
/// the bytes in the DMA buffer.
pub(super) fn finish_dma_command(bus: &mut TestBus) -> Transfer {
    run_until(bus, |bus| bus.fdc.state.phase == FdcPhase::Result);
    assert!(interrupted(bus));
    let byte_count = (dma_address(bus) - DMA_BUFFER) as usize;
    let data = if bus.fdc.state.exec_reading {
        (0..byte_count as u32)
            .map(|offset| common::Bus::read_byte(bus, DMA_BUFFER + offset))
            .collect()
    } else {
        Vec::new()
    };
    Transfer {
        data,
        byte_count,
        result: read_result(bus),
    }
}

/// Runs a data command on the connected CPU. The terminal count follows byte
/// number `terminal_count`. The DMA count of the V30 is larger than every
/// transfer of the tests without a terminal count.
pub(super) fn run_command(
    bus: &mut TestBus,
    bytes: &[u8],
    host: &[u8],
    terminal_count: Option<usize>,
) -> Transfer {
    const LONG_DMA_COUNT: usize = 0x4000;

    match connected_path(bus) {
        Path::Sub => {
            write_fdc_command(bus, bytes);
            serve_command(bus, host, terminal_count)
        }
        Path::Main => {
            start_dma_command(bus, bytes, host, terminal_count.unwrap_or(LONG_DMA_COUNT));
            finish_dma_command(bus)
        }
    }
}

/// Returns the bytes of a data command on cylinder 0, head 0, drive 0.
pub(super) fn data_command(command: u8, record: u8, end_of_track: u8, last: u8) -> [u8; 9] {
    [
        command,
        0,
        0,
        0,
        record,
        SECTOR_SIZE_CODE,
        end_of_track,
        0x1B,
        last,
    ]
}

/// Reads ST0 of every waiting drive status with SENSE INTERRUPT STATUS.
pub(super) fn take_drive_statuses(bus: &mut TestBus) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        write_fdc_command(bus, &[0x08]);
        let status = read_data(bus);
        if status == 0x80 {
            return statuses;
        }
        read_data(bus);
        statuses.push(status);
    }
}

/// Runs a SEEK of drive 0 to its end.
pub(super) fn seek(bus: &mut TestBus, head: u8, cylinder: u8) {
    write_fdc_command(bus, &[0x0F, head << 2, cylinder]);
    run_until(bus, |bus| interrupted(bus));
    assert_eq!(take_drive_statuses(bus), [0x20]);
}

/// Returns ST3 of a drive.
pub(super) fn sense_drive(bus: &mut TestBus, drive: u8) -> u8 {
    write_fdc_command(bus, &[0x04, drive]);
    read_data(bus)
}

/// Returns whether the two side input carries the ready signal of a drive.
pub(super) fn drive_ready(bus: &mut TestBus, drive: u8) -> bool {
    sense_drive(bus, drive) & ST3_DRIVE_READY != 0
}

/// Returns the byte that fills a sector of [`disk`].
pub(super) const fn sector_value(cylinder: u8, head: u8, record: u8) -> u8 {
    cylinder << 4 | head << 3 | record
}

/// Builds a sector with the given data.
pub(super) fn sector(
    cylinder: u8,
    head: u8,
    record: u8,
    sector_count: u16,
    data: Vec<u8>,
) -> D88Sector {
    D88Sector {
        cylinder,
        head,
        record,
        size_code: SECTOR_SIZE_CODE,
        sector_count,
        mfm_flag: 0x00,
        deleted: 0x00,
        status: 0x00,
        reserved: [0; 5],
        data,
        source_offset: None,
    }
}

/// Builds a disk from its tracks.
pub(super) fn disk_from_tracks(
    media_type: D88MediaType,
    tracks: Vec<Option<Vec<D88Sector>>>,
) -> FloppyImage {
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::from("TEST"),
        false,
        media_type,
        tracks,
    ))
}

/// Builds a disk with four cylinders. Every sector holds [`sector_value`].
pub(super) fn disk_with_media(media_type: D88MediaType, sectors: u8) -> FloppyImage {
    let tracks = (0..8)
        .map(|track| {
            let (cylinder, head) = (track / 2, track % 2);
            let sectors = (1..=sectors)
                .map(|record| {
                    let data = vec![sector_value(cylinder, head, record); SECTOR_BYTES];
                    sector(cylinder, head, record, u16::from(sectors), data)
                })
                .collect();
            Some(sectors)
        })
        .collect();
    disk_from_tracks(media_type, tracks)
}

/// Builds a 2D disk of [`disk_with_media`].
pub(super) fn disk(sectors: u8) -> FloppyImage {
    disk_with_media(D88MediaType::Disk2D, sectors)
}

/// Connects the floppy interface to `path`. The controller works in the transfer
/// mode of the CPU with a step rate of 3 units. Only IRQ 11 passes the interrupt
/// controllers.
pub(super) fn connect(bus: &mut TestBus, path: Path) {
    const MASTER_MASK_CASCADE_OPEN: u8 = 0x7F;
    const SLAVE_MASK_FDC_OPEN: u8 = 0xF7;
    const SPECIFY_NON_DMA: u8 = 0x03;
    const SPECIFY_DMA: u8 = 0x02;

    bus.io_write(0x18A, MASTER_MASK_CASCADE_OPEN);
    bus.io_write(0x186, SLAVE_MASK_FDC_OPEN);
    let last = match path {
        Path::Sub => SPECIFY_NON_DMA,
        Path::Main => {
            bus.io_write(MAIN_MODE, 0x01);
            SPECIFY_DMA
        }
    };
    write_fdc_command(bus, &[0x03, 0xDF, last]);
}

/// Builds a bus whose floppy interface is connected to `path`.
pub(super) fn new_bus_on(path: Path) -> TestBus {
    let mut bus = test_bus();
    connect(&mut bus, path);
    bus
}

/// Selects the drive mode, starts both motors, runs the bus until drive 0 is
/// ready and takes the ready changes.
pub(super) fn make_ready(bus: &mut TestBus, mode: u8) {
    write_drive_control(bus, mode);
    write_motor_control(bus, BOTH_MOTORS);
    run_milliseconds(bus, 511);
    assert!(drive_ready(bus, 0));
    take_drive_statuses(bus);
}

/// Builds a bus with a disk in the ready drive 0.
pub(super) fn ready_bus_in_mode(path: Path, image: FloppyImage, mode: u8) -> TestBus {
    let mut bus = new_bus_on(path);
    bus.insert_floppy(0, image, None);
    make_ready(&mut bus, mode);
    bus
}

/// Builds a bus with a disk in the ready drive 0 and the drives in the 2D mode.
pub(super) fn ready_bus(path: Path, image: FloppyImage) -> TestBus {
    ready_bus_in_mode(path, image, MODE_2D)
}

/// Builds a bus with a disk in both ready drives and the drives in the 2D mode.
pub(super) fn ready_bus_with_two_disks(path: Path) -> TestBus {
    let mut bus = new_bus_on(path);
    bus.insert_floppy(0, disk(2), None);
    bus.insert_floppy(1, disk(2), None);
    make_ready(&mut bus, MODE_2D);
    bus
}
