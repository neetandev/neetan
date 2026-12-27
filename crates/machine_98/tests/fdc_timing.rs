use common::{Bus, CpuMode, MachineModel, NoTrace};
use device::floppy::FloppyImage;
use machine_98::Pc9801Bus;

/// Cylinders of the test disk.
const CYLINDERS: u8 = 77;

/// Sectors per track of the test disk.
const SECTORS_PER_TRACK: u8 = 8;

/// Bytes of a sector with size code 3.
const SECTOR_BYTES: usize = 1024;

/// Time from one ID to the next on a track of eight 1024-byte sectors,
/// measured on a PC-9801VM2.
const SECTOR_SPACING_MICROSECONDS: u64 = 19_233;

/// HLT=01h: 2 ms at 8 MHz.
const HLT_SHORT: u8 = 0x01;

/// HLT=19h of the PC-98 BIOS: 50 ms at 8 MHz.
const HLT_BIOS: u8 = 0x19;

/// Head load time of HLT=19h: 25 units of two step rate units of 1023.25 us.
const HLT_BIOS_MICROSECONDS: u64 = 51_163;

/// Time after the start of a head load at which a PC-9801VM2 with HLT=01h
/// misses an ID.
const HEAD_LOAD_MISSED_MICROSECONDS: u64 = 7_060;

/// Time after the start of a head load at which a PC-9801VM2 with HLT=01h
/// reads an ID.
const HEAD_LOAD_READ_MICROSECONDS: u64 = 7_160;

/// Head load time of HLT=01h.
const HLT_SHORT_MICROSECONDS: u64 = 2_046;

/// Time from the start of a head load to the READ ID result of an ID,
/// without the time to its address mark: the decode of the command
/// (19.5 us), the ID field with its CRC (160 us) and the completion (24 us).
const ID_MARK_TO_RESULT_MICROSECONDS: u64 = 204;

/// Time after a command with HUT=1 until the head left the disk: the head
/// unload time of 16 ms at 8 MHz and the lift time of 24 ms, with a margin.
const HEAD_LIFTED_MICROSECONDS: u64 = 42_000;

/// Time after a command with HUT=1 at which the head is unloaded and still on
/// the disk.
const HEAD_ON_DISK_MICROSECONDS: u64 = 36_400;

/// Drive statuses a uPD765A holds: one per drive.
const DRIVE_STATUSES: usize = 4;

/// SRT=Bh of the PC-98 BIOS: 5 ms at 8 MHz.
const SRT_BIOS: u8 = 0x0B;

/// Rest of the carriage before and after a seek of the lost step tests.
const REST_MICROSECONDS: u64 = 50_000;

/// CPU cycles between two polls.
const POLL_STEP_CYCLES: u64 = 100;

/// Upper bound of the polls of one wait: two seconds at 10 MHz.
const POLL_LIMIT: u64 = 200_000;

/// Builds a 2HD D88 image with eight 1024-byte sectors on head 0 of every
/// cylinder. The ID of each sector holds its cylinder.
fn full_disk() -> FloppyImage {
    const HEADER_SIZE: usize = 0x2B0;
    const TRACK_TABLE: usize = 0x20;
    const SECTOR_HEADER_SIZE: usize = 16;
    let mut image = vec![0u8; HEADER_SIZE];
    image[..4].copy_from_slice(b"TEST");
    image[0x1B] = 0x20;
    for cylinder in 0..CYLINDERS {
        let track_offset = image.len() as u32;
        let entry = TRACK_TABLE + usize::from(cylinder) * 2 * 4;
        image[entry..entry + 4].copy_from_slice(&track_offset.to_le_bytes());
        for record in 1..=SECTORS_PER_TRACK {
            let mut header = [0u8; SECTOR_HEADER_SIZE];
            header[0] = cylinder;
            header[2] = record;
            header[3] = 3;
            header[4..6].copy_from_slice(&u16::from(SECTORS_PER_TRACK).to_le_bytes());
            header[0x0E..0x10].copy_from_slice(&(SECTOR_BYTES as u16).to_le_bytes());
            image.extend_from_slice(&header);
            image.extend(std::iter::repeat_n(cylinder, SECTOR_BYTES));
        }
    }
    let disk_size = image.len() as u32;
    image[0x1C..0x20].copy_from_slice(&disk_size.to_le_bytes());
    FloppyImage::from_d88_bytes(&image).expect("floppy image parse failed")
}

/// Creates a PC-9801VM bus with the full disk in drive 0, the PICs set up for
/// the interrupt of the 1MB FDC and no pending drive status.
fn timing_bus() -> Pc9801Bus<NoTrace> {
    let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801VM, CpuMode::High, 48000);
    bus.insert_floppy(0, full_disk(), None);
    bus.io_write_byte(0x00, 0x11);
    bus.io_write_byte(0x02, 0x08);
    bus.io_write_byte(0x02, 0x80);
    bus.io_write_byte(0x02, 0x1D);
    bus.io_write_byte(0x02, 0x7F);
    bus.io_write_byte(0x08, 0x11);
    bus.io_write_byte(0x0A, 0x10);
    bus.io_write_byte(0x0A, 0x07);
    bus.io_write_byte(0x0A, 0x09);
    bus.io_write_byte(0x0A, 0xF7);
    bus.set_current_cycle(1000);
    for _ in 0..=DRIVE_STATUSES {
        bus.io_write_byte(0x92, 0x08);
        if bus.io_read_byte(0x92) == 0x80 {
            return bus;
        }
        bus.io_read_byte(0x92);
    }
    panic!("SENSE INTERRUPT STATUS reports more statuses than drives");
}

/// Returns the microseconds of a CPU cycle count.
fn microseconds(bus: &Pc9801Bus<NoTrace>, cycles: u64) -> u64 {
    cycles * 1_000_000 / u64::from(bus.cpu_clock_hz())
}

/// Returns the CPU cycles of a time in microseconds.
fn cycles(bus: &Pc9801Bus<NoTrace>, microseconds: u64) -> u64 {
    microseconds * u64::from(bus.cpu_clock_hz()) / 1_000_000
}

/// Advances the bus by a time in microseconds.
fn rest(bus: &mut Pc9801Bus<NoTrace>, microseconds: u64) {
    let target = bus.current_cycle() + cycles(bus, microseconds);
    bus.set_current_cycle(target);
}

/// Advances the bus until `done` holds and returns the cycle of the first
/// poll that saw it.
fn poll_until(bus: &mut Pc9801Bus<NoTrace>, done: fn(&mut Pc9801Bus<NoTrace>) -> bool) -> u64 {
    let mut cycle = bus.current_cycle();
    for _ in 0..POLL_LIMIT {
        if done(bus) {
            return cycle;
        }
        cycle += POLL_STEP_CYCLES;
        bus.set_current_cycle(cycle);
    }
    panic!("the FDC did not respond");
}

/// Issues SPECIFY with a step rate, a head unload time and a head load time
/// in DMA mode.
fn specify(bus: &mut Pc9801Bus<NoTrace>, step_rate: u8, head_unload: u8, head_load: u8) {
    for byte in [0x03, (step_rate << 4) | head_unload, head_load << 1] {
        bus.io_write_byte(0x92, byte);
    }
}

/// Issues SEEK of drive 0 to a cylinder, or RECALIBRATE without one, waits
/// for the interrupt and takes the Seek End status. Returns the cycle of the
/// interrupt and the time from the last command byte to it in microseconds.
fn seek(bus: &mut Pc9801Bus<NoTrace>, cylinder: Option<u8>) -> (u64, u64) {
    match cylinder {
        Some(cylinder) => {
            for byte in [0x0F, 0x00, cylinder] {
                bus.io_write_byte(0x92, byte);
            }
        }
        None => {
            for byte in [0x07, 0x00] {
                bus.io_write_byte(0x92, byte);
            }
        }
    }
    let start = bus.current_cycle();
    let interrupt = poll_until(bus, |bus| bus.has_irq());
    bus.acknowledge_irq();
    bus.io_write_byte(0x92, 0x08);
    let st0 = bus.io_read_byte(0x92);
    bus.io_read_byte(0x92);
    bus.io_write_byte(0x08, 0x20);
    bus.io_write_byte(0x00, 0x20);
    assert_eq!(st0 & 0xF8, 0x20, "Seek End");
    (interrupt, microseconds(bus, interrupt - start))
}

/// Issues READ ID on drive 0 head 0 and waits for the result. Returns the
/// cycle of the result, C and R.
fn read_id(bus: &mut Pc9801Bus<NoTrace>) -> (u64, u8, u8) {
    bus.io_write_byte(0x92, 0x4A);
    bus.io_write_byte(0x92, 0x00);
    let cycle = poll_until(bus, |bus| bus.io_read_byte(0x90) & 0xC0 == 0xC0);
    if bus.has_irq() {
        bus.acknowledge_irq();
        bus.io_write_byte(0x08, 0x20);
        bus.io_write_byte(0x00, 0x20);
    }
    let mut result = [0u8; 7];
    for byte in &mut result {
        *byte = bus.io_read_byte(0x92);
    }
    assert_eq!(result[0] & 0xC0, 0x00, "READ ID terminates normally");
    (cycle, result[3], result[5])
}

/// Issues READ ID until the ID of `record` passes and returns its cycle.
fn wait_for_id(bus: &mut Pc9801Bus<NoTrace>, record: u8) -> u64 {
    for _ in 0..16 {
        let (cycle, _, found) = read_id(bus);
        if found == record {
            return cycle;
        }
    }
    panic!("the ID of record {record} did not pass");
}

#[test]
fn rotational_seek_of_76_cylinders_takes_the_measured_time() {
    // Measured on a PC-9801VM2 from the last command byte to the interrupt.
    for (step_rate, measured) in [(SRT_BIOS, 389_609), (0x06, 778_426)] {
        let mut bus = timing_bus();
        specify(&mut bus, step_rate, 0x0A, HLT_BIOS);
        seek(&mut bus, None);
        let (_, elapsed) = seek(&mut bus, Some(76));
        assert!(
            elapsed.abs_diff(measured) <= 1_100,
            "SRT={step_rate:X}h: {elapsed} us, measured {measured} us"
        );
    }
}

#[test]
fn rotational_head_load_waits_the_hlt_and_the_settle() {
    for (head_load, after_start, reads) in [
        (HLT_SHORT, HEAD_LOAD_MISSED_MICROSECONDS, false),
        (HLT_SHORT, HEAD_LOAD_READ_MICROSECONDS, true),
        (HLT_BIOS, HLT_BIOS_MICROSECONDS - 500, false),
        (HLT_BIOS, HLT_BIOS_MICROSECONDS + 500, true),
    ] {
        let mut bus = timing_bus();
        specify(&mut bus, SRT_BIOS, 0x01, head_load);
        let first = wait_for_id(&mut bus, 1);
        let lead = after_start + ID_MARK_TO_RESULT_MICROSECONDS;
        let spacings = (lead + HEAD_LIFTED_MICROSECONDS).div_ceil(SECTOR_SPACING_MICROSECONDS);
        let id = first + cycles(&bus, spacings * SECTOR_SPACING_MICROSECONDS);
        bus.set_current_cycle(id - cycles(&bus, lead));
        let (_, _, found) = read_id(&mut bus);
        let expected = 1 + spacings as u8 + u8::from(!reads);
        assert_eq!(
            found, expected,
            "HLT={head_load:02X}h, ID {after_start} us after the start of the head load"
        );
    }
}

#[test]
fn rotational_head_load_after_a_short_unload_needs_no_settle() {
    // Measured on a PC-9801VM2: READ ID after a rest of 36.4 ms with HUT=1 and
    // HLT=01h reads an ID that passes 2.1 ms after the command.
    let mut bus = timing_bus();
    specify(&mut bus, SRT_BIOS, 0x01, HLT_SHORT);
    let first = wait_for_id(&mut bus, 1);
    let command = first + cycles(&bus, HEAD_ON_DISK_MICROSECONDS);
    let (_, _, found) = {
        let id = first + cycles(&bus, 2 * SECTOR_SPACING_MICROSECONDS);
        let lead = cycles(
            &bus,
            HLT_SHORT_MICROSECONDS + ID_MARK_TO_RESULT_MICROSECONDS + 50,
        );
        bus.set_current_cycle((id - lead).min(command));
        read_id(&mut bus)
    };
    assert_eq!(found, 3);
}

#[test]
fn rotational_seek_with_steps_waits_the_full_head_load() {
    // After SEEK 20 to 30 and at once 30 to 40, or 20 to 21 and at once back
    // to 20, READ ID finds the target. Its result comes after the head load
    // wait, counted from the interrupt of the last seek, and within two
    // sector spacings after it. The single steps unload the head for a shorter
    // time than its lift time.
    for (head_load, waits) in [
        (HLT_BIOS, [HLT_BIOS_MICROSECONDS, HLT_BIOS_MICROSECONDS]),
        (
            HLT_SHORT,
            [HEAD_LOAD_MISSED_MICROSECONDS, HLT_SHORT_MICROSECONDS],
        ),
    ] {
        for ((middle, target), waited) in [(30, 40), (21, 20)].into_iter().zip(waits) {
            let mut bus = timing_bus();
            specify(&mut bus, SRT_BIOS, 0x0A, head_load);
            seek(&mut bus, None);
            seek(&mut bus, Some(20));
            read_id(&mut bus);
            rest(&mut bus, REST_MICROSECONDS);
            seek(&mut bus, Some(middle));
            let (interrupt, _) = seek(&mut bus, Some(target));
            let (result, cylinder, _) = read_id(&mut bus);
            let elapsed = microseconds(&bus, result - interrupt);
            assert_eq!(cylinder, target);
            let latest = waited + 2 * SECTOR_SPACING_MICROSECONDS;
            assert!(
                (waited..latest).contains(&elapsed),
                "HLT={head_load:02X}h, 20 to {middle} to {target}: {elapsed} us"
            );
        }
    }
}

#[test]
fn rotational_fast_steps_end_on_the_measured_cylinders() {
    // Measured on a PC-9801VM2, 40 steps from rest: SRT=Fh ends on 15 inward
    // and on 25 outward, SRT=Eh on 29 inward and on 11 outward, SRT=Dh on
    // the target.
    for (step_rate, start, target, measured) in [
        (0x0F, 0, 40, 15),
        (0x0F, 40, 0, 25),
        (0x0E, 0, 40, 29),
        (0x0E, 40, 0, 11),
        (0x0D, 0, 40, 40),
        (0x0D, 40, 0, 0),
    ] {
        let mut bus = timing_bus();
        specify(&mut bus, SRT_BIOS, 0x0A, HLT_BIOS);
        seek(&mut bus, None);
        if start != 0 {
            seek(&mut bus, Some(start));
        }
        rest(&mut bus, REST_MICROSECONDS);
        specify(&mut bus, step_rate, 0x0A, HLT_BIOS);
        seek(&mut bus, Some(target));
        specify(&mut bus, SRT_BIOS, 0x0A, HLT_BIOS);
        rest(&mut bus, REST_MICROSECONDS);
        let (_, cylinder, _) = read_id(&mut bus);
        assert_eq!(
            cylinder, measured,
            "SRT={step_rate:X}h, {start} to {target}"
        );
        seek(&mut bus, None);
        let (_, cylinder, _) = read_id(&mut bus);
        assert_eq!(cylinder, 0, "RECALIBRATE after the lost steps");
    }
}
