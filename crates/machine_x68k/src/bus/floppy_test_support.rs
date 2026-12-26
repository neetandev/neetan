//! Disks, register accesses and guest sequences of the floppy tests.

use common::{Bus, CpuMode, M68000AccessSize, M68000FunctionCode};
use device::{
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
    upd765a_fdc::FdcPhase,
};

use super::{
    X68kBus,
    test_support::{TEST_SAMPLE_RATE, access, bus, test_roms},
};
use crate::X68kModel;

/// Bytes of a sector of the test disks.
pub(super) const SECTOR_BYTES: usize = 1024;

/// Size code (128 << N) of a sector of the test disks.
pub(super) const SECTOR_SIZE_CODE: u8 = 3;

/// RAM address of the DMA transfers that `program_fdc_dmac` starts.
pub(super) const DMA_BUFFER: u32 = 0x0000_2000;

/// FDC status and auxiliary command register.
pub(super) const FDC_STATUS: u32 = 0xE94001;

/// FDC data register.
pub(super) const FDC_DATA: u32 = 0xE94003;

/// Drive status and drive option control register.
pub(super) const FDD_CONTROL: u32 = 0xE94005;

/// Drive select register.
pub(super) const FDD_SELECT: u32 = 0xE94007;

/// Interrupt status and mask register of the I/O controller.
pub(super) const IOC_STATUS: u32 = 0xE9C001;

/// Drive select value with the motor on at the 2HD data rate.
pub(super) const MOTOR_ON: u8 = 0x80;

/// FDC signal of the interrupt status.
pub(super) const FDC_SIGNAL: u8 = 0x80;

/// FDD signal of the interrupt status.
pub(super) const FDD_SIGNAL: u8 = 0x40;

/// Writes one byte register through the supervisor bus.
pub(super) fn write_register(bus: &mut X68kBus, address: u32, value: u8) {
    bus.m68000_write(
        access(
            address,
            M68000AccessSize::Byte,
            M68000FunctionCode::SupervisorData,
        ),
        u16::from(value),
    )
    .expect("register write must not raise a CPU bus error");
}

/// Reads one byte register through the supervisor bus.
pub(super) fn read_register(bus: &mut X68kBus, address: u32) -> u8 {
    bus.m68000_read(access(
        address,
        M68000AccessSize::Byte,
        M68000FunctionCode::SupervisorData,
    ))
    .expect("register read must not raise a CPU bus error") as u8
}

/// Returns whether the I/O controller sees the INT output of the FDC active.
pub(super) fn fdc_signal(bus: &mut X68kBus) -> bool {
    read_register(bus, IOC_STATUS) & FDC_SIGNAL != 0
}

/// Returns the CPU cycles of `milliseconds`.
pub(super) fn milliseconds(bus: &X68kBus, milliseconds: u64) -> u64 {
    bus.cpu_clock_hz * milliseconds / 1000
}

/// Serves the next device event up to `limit`. Returns `false` when none is due
/// by then.
fn step_event(bus: &mut X68kBus, limit: u64) -> bool {
    match bus.next_event_cycle() {
        Some(cycle) if cycle <= limit => {
            bus.advance_idle_to(cycle);
            bus.process_due_events();
            true
        }
        Some(_) | None => false,
    }
}

/// Advances the bus to `cycle` and serves the events on the way.
pub(super) fn run_to(bus: &mut X68kBus, cycle: u64) {
    while step_event(bus, cycle) {}
    bus.advance_idle_to(cycle);
}

/// Advances the bus by `duration` milliseconds.
pub(super) fn run_milliseconds(bus: &mut X68kBus, duration: u64) {
    let end = bus.current_cycle + milliseconds(bus, duration);
    run_to(bus, end);
}

/// Advances the bus until `condition` holds after an event. Fails after two
/// seconds of machine time.
pub(super) fn run_until(bus: &mut X68kBus, mut condition: impl FnMut(&mut X68kBus) -> bool) {
    let limit = bus.current_cycle + milliseconds(bus, 2_000);
    while !condition(bus) {
        assert!(step_event(bus, limit), "the condition holds in time");
    }
}

/// Writes the bytes of an FDC command to the data register.
pub(super) fn write_fdc_command(bus: &mut X68kBus, bytes: &[u8]) {
    for &value in bytes {
        write_register(bus, FDC_DATA, value);
    }
}

/// Runs a started data command to its interrupt and reads its result bytes.
pub(super) fn finish_command(bus: &mut X68kBus) -> [u8; 7] {
    run_until(bus, |bus| {
        bus.fdc.state.phase == FdcPhase::Result && fdc_signal(bus)
    });
    std::array::from_fn(|_| read_register(bus, FDC_DATA))
}

/// Runs a data command and returns its result bytes.
pub(super) fn run_command(bus: &mut X68kBus, bytes: &[u8]) -> [u8; 7] {
    write_fdc_command(bus, bytes);
    finish_command(bus)
}

/// Reads ST0 of every waiting drive status with SENSE INTERRUPT STATUS.
pub(super) fn take_drive_statuses(bus: &mut X68kBus) -> Vec<u8> {
    let mut statuses = Vec::new();
    loop {
        write_register(bus, FDC_DATA, 0x08);
        let status = read_register(bus, FDC_DATA);
        if status == 0x80 {
            return statuses;
        }
        read_register(bus, FDC_DATA);
        statuses.push(status);
    }
}

/// Returns ST3 of a drive.
pub(super) fn sense_drive(bus: &mut X68kBus, drive: u8) -> u8 {
    write_fdc_command(bus, &[0x04, drive]);
    read_register(bus, FDC_DATA)
}

/// Starts DMAC channel 0 for `length` bytes between the FDC and the buffer.
pub(super) fn program_fdc_dmac(bus: &mut X68kBus, to_memory: bool, length: usize) {
    let [length_high, length_low] = (length as u16).to_be_bytes();
    for (address, value) in [
        (0xE84007, 0x10),
        (0xE84000, 0xFF),
        (0xE84004, 0x00),
        (0xE84005, if to_memory { 0x82 } else { 0x02 }),
        (0xE84006, 0x04),
        (0xE8400A, length_high),
        (0xE8400B, length_low),
        (0xE8400C, 0x00),
        (0xE8400D, 0x00),
        (0xE8400E, 0x20),
        (0xE8400F, 0x00),
        (0xE84014, 0x00),
        (0xE84015, 0xE9),
        (0xE84016, 0x40),
        (0xE84017, 0x03),
        (0xE84025, 0x40),
        (0xE84007, 0x80),
    ] {
        write_register(bus, address, value);
    }
}

/// Fills the DMA buffer with one value.
pub(super) fn fill_buffer(bus: &mut X68kBus, length: usize, value: u8) {
    for offset in 0..length as u32 {
        write_register(bus, DMA_BUFFER + offset, value);
    }
}

/// Returns bytes of the DMA buffer.
pub(super) fn buffer(bus: &X68kBus, length: usize) -> Vec<u8> {
    (0..length as u32)
        .map(|offset| bus.ram_byte(DMA_BUFFER + offset).unwrap())
        .collect()
}

/// Returns the byte that fills a sector of [`disk`].
pub(super) const fn sector_value(cylinder: u8, head: u8, record: u8) -> u8 {
    cylinder << 4 | head << 3 | record
}

/// Builds a disk whose sectors hold the data that `data` returns for cylinder,
/// head and record.
pub(super) fn disk_with(
    media_type: D88MediaType,
    cylinders: u8,
    sectors: u8,
    data: impl Fn(u8, u8, u8) -> Vec<u8>,
) -> FloppyImage {
    let tracks = (0..cylinders * 2)
        .map(|track| {
            let (cylinder, head) = (track / 2, track % 2);
            let sectors = (1..=sectors)
                .map(|record| D88Sector {
                    cylinder,
                    head,
                    record,
                    size_code: SECTOR_SIZE_CODE,
                    sector_count: u16::from(sectors),
                    mfm_flag: 0x00,
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0; 5],
                    data: data(cylinder, head, record),
                    source_offset: None,
                })
                .collect();
            Some(sectors)
        })
        .collect();
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::from("TEST"),
        false,
        media_type,
        tracks,
    ))
}

/// Builds a 2HD disk with four cylinders. Every sector holds
/// [`sector_value`].
pub(super) fn disk(sectors: u8) -> FloppyImage {
    disk_with(
        D88MediaType::Disk2HD,
        4,
        sectors,
        |cylinder, head, record| vec![sector_value(cylinder, head, record); SECTOR_BYTES],
    )
}

/// Builds the bus of an X68000 XVI at its high clock.
pub(super) fn fast_bus() -> X68kBus {
    let model = X68kModel::X68000Xvi;
    X68kBus::new(model, CpuMode::High, test_roms(model), TEST_SAMPLE_RATE).unwrap()
}

/// Mounts the disk in drive 0 and runs the bus until the drive is ready. The
/// guest takes the ready status. The controller steps with 3 ms.
pub(super) fn make_ready(bus: &mut X68kBus, image: FloppyImage) {
    bus.insert_floppy(0, image, None).unwrap();
    write_fdc_command(bus, &[0x03, 0xD1, 0x02]);
    write_register(bus, FDD_SELECT, MOTOR_ON);
    run_until(bus, |bus| sense_drive(bus, 0) & 0x20 != 0);
    take_drive_statuses(bus);
    write_register(bus, FDD_CONTROL, 0x00);
}

/// Builds the bus of an X68000 with a disk in the ready drive 0.
pub(super) fn ready_bus(image: FloppyImage) -> X68kBus {
    let mut bus = bus(X68kModel::X68000);
    make_ready(&mut bus, image);
    bus
}
