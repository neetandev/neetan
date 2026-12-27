//! Disks, register accesses and guest sequences of the floppy tests.

use common::TraceSink;
use device::{
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
    floppy_drive::disk_access::clock_cycles_to_nanoseconds,
    upd765a_fdc::FdcPhase,
};

use super::Pc8801Bus;
use crate::config::{ClockSelect, Pc8801Model};

/// Bus of the floppy tests.
pub(super) type TestBus = Pc8801Bus<common::NoTrace>;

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

/// Motor control value with both motors on.
pub(super) const BOTH_MOTORS: u8 = 0x03;

/// Drive control value with both drives in the 2D mode.
pub(super) const MODE_2D: u8 = 0x00;

/// Drive control value with both drives in the 2DD mode.
pub(super) const MODE_2DD: u8 = 0x0C;

/// Drive control value with both drives in the 2HD mode.
pub(super) const MODE_2HD: u8 = 0x2F;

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

/// Builds a bus at the 4 MHz main clock.
pub(super) fn new_bus() -> TestBus {
    TestBus::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000)
}

/// Returns the sub-CPU cycles of `duration` milliseconds.
pub(super) fn milliseconds<T: TraceSink>(bus: &Pc8801Bus<T>, duration: u64) -> u64 {
    u64::from(bus.sub_clock_hz()) * duration / 1000
}

/// Sets the time of both CPUs and serves what is due.
fn set_time<T: TraceSink>(bus: &mut Pc8801Bus<T>, sub_cycle: u64) {
    bus.set_current_cycle(sub_cycle << bus.sub_to_main_shift);
    bus.set_sub_cycle(sub_cycle);
}

/// Advances to the next FDC step or main event up to `limit`. Returns `false`
/// when none is due by then.
fn step_event<T: TraceSink>(bus: &mut Pc8801Bus<T>, limit: u64) -> bool {
    let event_cycle = bus
        .next_event_cycle()
        .map_or(u64::MAX, |cycle| cycle.div_ceil(1 << bus.sub_to_main_shift));
    let next = event_cycle.min(bus.fdc_due_cycle).max(bus.sub_cycle);
    if next > limit {
        return false;
    }
    set_time(bus, next);
    true
}

/// Advances to the sub-CPU cycle `cycle` and serves the events on the way.
pub(super) fn run_to<T: TraceSink>(bus: &mut Pc8801Bus<T>, cycle: u64) {
    while step_event(bus, cycle) {}
    set_time(bus, cycle);
}

/// Advances the bus by `duration` milliseconds.
pub(super) fn run_milliseconds<T: TraceSink>(bus: &mut Pc8801Bus<T>, duration: u64) {
    let end = bus.sub_cycle + milliseconds(bus, duration);
    run_to(bus, end);
}

/// Advances the bus until `condition` holds after an event. Fails after two
/// seconds of machine time.
pub(super) fn run_until<T: TraceSink>(
    bus: &mut Pc8801Bus<T>,
    mut condition: impl FnMut(&mut Pc8801Bus<T>) -> bool,
) {
    let limit = bus.sub_cycle + milliseconds(bus, 2_000);
    while !condition(bus) {
        assert!(step_event(bus, limit), "the condition holds in time");
    }
}

/// Writes the bytes of a command to the data register.
pub(super) fn write_fdc_command<T: TraceSink>(bus: &mut Pc8801Bus<T>, bytes: &[u8]) {
    for &value in bytes {
        bus.sub_io_write(FDC_DATA, value);
    }
}

/// Reads the seven result bytes of a data command.
pub(super) fn read_result<T: TraceSink>(bus: &mut Pc8801Bus<T>) -> [u8; 7] {
    assert_eq!(bus.fdc.state.phase, FdcPhase::Result);
    std::array::from_fn(|_| bus.sub_io_read(FDC_DATA).0)
}

/// Advances to the next byte request of an execution phase. Returns `false` when
/// the result phase starts first.
pub(super) fn run_to_byte<T: TraceSink>(bus: &mut Pc8801Bus<T>) -> bool {
    run_until(bus, |bus| {
        bus.fdc.state.phase == FdcPhase::Result
            || bus.sub_io_read(FDC_STATUS).0 & STATUS_REQUEST != 0
    });
    bus.fdc.state.phase == FdcPhase::Execution
}

/// Serves every byte of a started command and reads its result. A write takes
/// the bytes of `host` and then its last one again. The terminal count follows
/// byte number `terminal_count` at once.
pub(super) fn serve_command<T: TraceSink>(
    bus: &mut Pc8801Bus<T>,
    host: &[u8],
    terminal_count: Option<usize>,
) -> Transfer {
    let mut data = Vec::new();
    let mut byte_count = 0;
    while run_to_byte(bus) {
        if bus.sub_io_read(FDC_STATUS).0 & STATUS_TO_HOST != 0 {
            data.push(bus.sub_io_read(FDC_DATA).0);
        } else {
            let value = host.get(byte_count).or(host.last());
            bus.sub_io_write(FDC_DATA, *value.expect("the host has a byte"));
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

/// Runs a data command with [`serve_command`].
pub(super) fn run_command<T: TraceSink>(
    bus: &mut Pc8801Bus<T>,
    bytes: &[u8],
    host: &[u8],
    terminal_count: Option<usize>,
) -> Transfer {
    write_fdc_command(bus, bytes);
    serve_command(bus, host, terminal_count)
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

/// Reads ST0 of every waiting Seek End with SENSE INTERRUPT STATUS.
pub(super) fn take_drive_statuses<T: TraceSink>(bus: &mut Pc8801Bus<T>) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        bus.sub_io_write(FDC_DATA, 0x08);
        let status = bus.sub_io_read(FDC_DATA).0;
        if status == 0x80 {
            return statuses;
        }
        bus.sub_io_read(FDC_DATA);
        statuses.push(status);
    }
}

/// Runs a SEEK of drive 0 to its end.
pub(super) fn seek<T: TraceSink>(bus: &mut Pc8801Bus<T>, head: u8, cylinder: u8) {
    write_fdc_command(bus, &[0x0F, head << 2, cylinder]);
    run_until(bus, |bus| bus.sub_irq_pending());
    assert_eq!(take_drive_statuses(bus), [0x20]);
}

/// Returns ST3 of a drive.
pub(super) fn sense_drive<T: TraceSink>(bus: &mut Pc8801Bus<T>, drive: u8) -> u8 {
    write_fdc_command(bus, &[0x04, drive]);
    bus.sub_io_read(FDC_DATA).0
}

/// Returns whether the two side input carries the ready signal of a drive.
pub(super) fn drive_ready<T: TraceSink>(bus: &mut Pc8801Bus<T>, drive: u8) -> bool {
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

/// Selects the non-DMA mode with 6 ms a step, selects the drive mode and runs
/// the bus until drive 0 is ready.
pub(super) fn make_ready<T: TraceSink>(bus: &mut Pc8801Bus<T>, mode: u8) {
    write_fdc_command(bus, &[0x03, 0xDF, 0x03]);
    bus.sub_io_write(DRIVE_CONTROL, mode);
    bus.sub_io_write(MOTOR_CONTROL, BOTH_MOTORS);
    let signal_start = bus.floppy_drives[0]
        .signal_start()
        .expect("a running motor");
    while clock_cycles_to_nanoseconds(bus.sub_cycle, bus.sub_clock_hz()) < signal_start {
        run_milliseconds(bus, 1);
    }
    assert!(drive_ready(bus, 0));
}

/// Builds a bus with a disk in the ready drive 0.
pub(super) fn ready_bus_in_mode(image: FloppyImage, mode: u8) -> TestBus {
    let mut bus = new_bus();
    bus.insert_floppy(0, image, None);
    make_ready(&mut bus, mode);
    bus
}

/// Builds a bus with a disk in the ready drive 0 and the drives in the 2D mode.
pub(super) fn ready_bus(image: FloppyImage) -> TestBus {
    ready_bus_in_mode(image, MODE_2D)
}
