//! Disks, register accesses and guest sequences of the floppy tests.

use device::{
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
    upd765a_fdc::FdcPhase,
};

use crate::{config::Pc6000Model, scheduler::Event60};

/// Bus of the floppy tests.
pub(super) type TestBus = super::Pc6000Bus<common::NoTrace>;

/// Bytes of a block of the sector buffer and of a sector of the test disks.
pub(super) const SECTOR_BYTES: usize = 256;

/// Size code (128 << N) of a sector of the test disks.
pub(super) const SECTOR_SIZE_CODE: u8 = 1;

/// First page of the sector buffer.
pub(super) const BUFFER_PAGE_0: u16 = 0xD0;

/// Motor port.
pub(super) const MOTOR_CONTROL: u16 = 0xD6;

/// Block count port of the sector buffer.
pub(super) const BLOCK_COUNT: u16 = 0xDA;

/// Main status port of the controller.
pub(super) const FDC_STATUS: u16 = 0xDC;

/// Data port of the controller.
pub(super) const FDC_DATA: u16 = 0xDD;

/// Motor port value with both motors on.
pub(super) const BOTH_MOTORS: u8 = 0xFC;

/// Motor port value with both motors off.
pub(super) const MOTORS_OFF: u8 = 0xFF;

/// Main status bit of a byte request (RQM).
const STATUS_REQUEST: u8 = 0x80;

/// Main status bit of a byte for the host (DIO).
const STATUS_TO_HOST: u8 = 0x40;

/// Block count port value of zero blocks. Each block lowers it by one.
const ZERO_BLOCKS: u8 = 0x0F;

/// ST0 of an abnormal termination.
pub(super) const ABNORMAL: u8 = 0x40;

/// ST0 of a command that ends with Not Ready on drive 0.
pub(super) const NOT_READY: u8 = 0x48;

/// ST1 bit of a missing address mark.
pub(super) const MISSING_ADDRESS_MARK: u8 = 0x01;

/// ST1 bit of End of Cylinder.
pub(super) const END_OF_CYLINDER: u8 = 0x80;

/// Milliseconds from the motor start until the spindle is at full speed.
pub(super) const SPIN_UP_MILLISECONDS: u64 = 500;

/// Both models with a built-in drive.
pub(super) const MODELS: [Pc6000Model; 2] = [Pc6000Model::Pc6601, Pc6000Model::Pc6601Sr];

/// Transfer mode of a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    /// The CPU transfers each byte.
    Pio,
    /// The controller transfers with the sector buffer.
    Buffer,
}

/// Both transfer modes.
pub(super) const MODES: [Mode; 2] = [Mode::Pio, Mode::Buffer];

/// Returns the main clock cycles of `duration` milliseconds.
pub(super) fn milliseconds(bus: &TestBus, duration: u64) -> u64 {
    u64::from(bus.clocks.main_clock_hz) * duration / 1000
}

/// Advances to the next event up to `limit`. Returns `false` when none is due by
/// then.
fn step_event(bus: &mut TestBus, limit: u64) -> bool {
    let next = bus.scheduler.next_event_cycle().unwrap_or(u64::MAX);
    if next > limit {
        return false;
    }
    bus.set_current_cycle(next.max(bus.current_cycle));
    bus.process_events();
    true
}

/// Advances to `cycle` and serves the events on the way.
pub(super) fn run_to(bus: &mut TestBus, cycle: u64) {
    while step_event(bus, cycle) {}
    bus.set_current_cycle(cycle);
}

/// Advances the bus by `duration` milliseconds.
pub(super) fn run_milliseconds(bus: &mut TestBus, duration: u64) {
    let end = bus.current_cycle + milliseconds(bus, duration);
    run_to(bus, end);
}

/// Advances the bus until `condition` holds after an event. Fails after two
/// seconds of machine time.
pub(super) fn run_until(bus: &mut TestBus, mut condition: impl FnMut(&mut TestBus) -> bool) {
    let limit = bus.current_cycle + milliseconds(bus, 2_000);
    while !condition(bus) {
        assert!(step_event(bus, limit), "the condition holds in time");
    }
}

/// Writes bytes to the data register.
pub(super) fn write_fdc_command(bus: &mut TestBus, bytes: &[u8]) {
    for &value in bytes {
        bus.fdc_write(FDC_DATA, value);
    }
}

/// Reads the seven result bytes of a data command.
pub(super) fn read_result(bus: &mut TestBus) -> [u8; 7] {
    assert_eq!(bus.fdc.state.phase, FdcPhase::Result);
    std::array::from_fn(|_| bus.fdc_read(FDC_DATA))
}

/// Advances to the next byte request for the CPU. Returns `false` when the result
/// phase starts first.
pub(super) fn run_to_byte(bus: &mut TestBus) -> bool {
    run_until(bus, |bus| {
        bus.fdc.state.phase == FdcPhase::Result || bus.fdc_read(FDC_STATUS) & STATUS_REQUEST != 0
    });
    bus.fdc.state.phase == FdcPhase::Execution
}

/// Serves every byte of a started command and reads its result. A write takes the
/// bytes of `host` and then its last one again. Returns the bytes that the CPU
/// read and the result.
pub(super) fn serve_command(bus: &mut TestBus, host: &[u8]) -> (Vec<u8>, [u8; 7]) {
    let mut data = Vec::new();
    let mut written = 0;
    while run_to_byte(bus) {
        if bus.fdc_read(FDC_STATUS) & STATUS_TO_HOST != 0 {
            data.push(bus.fdc_read(FDC_DATA));
        } else {
            let value = host.get(written).or(host.last());
            bus.fdc_write(FDC_DATA, *value.expect("the host has a byte"));
            written += 1;
        }
    }
    (data, read_result(bus))
}

/// Writes `data` to the sector buffer from its first byte.
pub(super) fn fill_buffer(bus: &mut TestBus, data: &[u8]) {
    for (page, block) in (BUFFER_PAGE_0..).zip(data.chunks(SECTOR_BYTES)) {
        for (address, &value) in (0u16..).zip(block) {
            bus.fdc_write(address << 8 | page, value);
        }
    }
}

/// Reads the first `length` bytes of the sector buffer.
pub(super) fn read_buffer(bus: &mut TestBus, length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| {
            let page = BUFFER_PAGE_0 + (index / SECTOR_BYTES) as u16;
            bus.fdc_read(((index % SECTOR_BYTES) as u16) << 8 | page)
        })
        .collect()
}

/// Writes the block count of the sector buffer.
pub(super) fn write_block_count(bus: &mut TestBus, blocks: u8) {
    bus.fdc_write(BLOCK_COUNT, ZERO_BLOCKS - blocks);
}

/// Runs a started command to its result phase and reads the result.
pub(super) fn finish_command(bus: &mut TestBus) -> [u8; 7] {
    run_until(bus, |bus| bus.fdc.state.phase == FdcPhase::Result);
    run_until(bus, |bus| bus.fdc_interrupt_line());
    read_result(bus)
}

/// Runs a data command through the sector buffer with `blocks` blocks.
pub(super) fn run_buffer_command(bus: &mut TestBus, bytes: &[u8], blocks: u8) -> [u8; 7] {
    write_block_count(bus, blocks);
    write_fdc_command(bus, bytes);
    finish_command(bus)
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
        0x14,
        last,
    ]
}

/// Reads ST0 of every waiting drive status with SENSE INTERRUPT STATUS.
pub(super) fn take_drive_statuses(bus: &mut TestBus) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        write_fdc_command(bus, &[0x08]);
        let status = bus.fdc_read(FDC_DATA);
        if status == 0x80 {
            return statuses;
        }
        bus.fdc_read(FDC_DATA);
        statuses.push(status);
    }
}

/// Runs a SEEK of drive 0 to its end.
pub(super) fn seek(bus: &mut TestBus, cylinder: u8) {
    write_fdc_command(bus, &[0x0F, 0, cylinder]);
    run_until(bus, |bus| bus.fdc_interrupt_line());
    assert_eq!(take_drive_statuses(bus), [0x20]);
}

/// Returns the byte that fills a sector of [`disk`].
pub(super) const fn sector_value(cylinder: u8, record: u8) -> u8 {
    cylinder << 2 | record
}

/// Builds a sector that holds `value` in each byte.
pub(super) fn sector(cylinder: u8, record: u8, sector_count: u16, value: u8) -> D88Sector {
    D88Sector {
        cylinder,
        head: 0,
        record,
        size_code: SECTOR_SIZE_CODE,
        sector_count,
        mfm_flag: 0x00,
        deleted: 0x00,
        status: 0x00,
        reserved: [0; 5],
        data: vec![value; SECTOR_BYTES],
        source_offset: None,
    }
}

/// Builds a disk of one track.
pub(super) fn one_track_disk(sectors: Vec<D88Sector>) -> FloppyImage {
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::from("TEST"),
        false,
        D88MediaType::Disk1D,
        vec![Some(sectors)],
    ))
}

/// Builds a disk with one side and `sectors` sectors on each track. Every sector
/// holds [`sector_value`].
pub(super) fn disk(media_type: D88MediaType, sectors: u8) -> FloppyImage {
    let cylinders = match media_type {
        D88MediaType::Disk1D | D88MediaType::Disk2D => 40,
        D88MediaType::Disk1DD | D88MediaType::Disk2DD | D88MediaType::Disk2HD => 80,
    };
    let tracks = (0..cylinders)
        .flat_map(|cylinder| {
            let track = (1..=sectors)
                .map(|record| {
                    let value = sector_value(cylinder, record);
                    sector(cylinder, record, u16::from(sectors), value)
                })
                .collect();
            [Some(track), None]
        })
        .collect();
    let disk = D88Disk::from_tracks(String::from("TEST"), false, media_type, tracks);
    FloppyImage::from_d88(D88Disk::from_bytes(&disk.to_bytes()).expect("a valid image"))
}

/// Builds a bus without the periodic events. SPECIFY has the step rate of the ROM
/// and selects the transfer mode.
pub(super) fn new_bus(model: Pc6000Model, mode: Mode) -> TestBus {
    let mut bus = TestBus::new(model, 48_000);
    for event in [
        Event60::Vrtc,
        Event60::KeyScan,
        Event60::Scanline,
        Event60::BusReqEnd,
    ] {
        bus.scheduler.cancel(event);
    }
    let non_dma = u8::from(mode == Mode::Pio);
    if model.is_sr() {
        write_fdc_command(&mut bus, &[0x03, 0xEF, 0x0C | non_dma]);
    } else {
        write_fdc_command(&mut bus, &[0x03, 0xBF, 0x26 | non_dma]);
    }
    bus
}

/// Builds a bus with a disk in drive 0 and both spindles at full speed.
pub(super) fn ready_bus(model: Pc6000Model, mode: Mode, image: FloppyImage) -> TestBus {
    let mut bus = new_bus(model, mode);
    bus.insert_floppy(0, image, None);
    bus.fdc_write(MOTOR_CONTROL, BOTH_MOTORS);
    run_milliseconds(&mut bus, SPIN_UP_MILLISECONDS + 1);
    bus
}
