//! INT 1Bh floppy calls of the PC-9801F, served by the HLE BIOS and by the
//! extension ROM for floppy disks.

use std::path::PathBuf;

use common::{
    Bus, Cpu, CpuMode, MachineModel, NoTrace, OwnedTraceEvent, OwnedTraceValue, TraceCallPhase,
    TraceContext, TraceEvent, TraceSink,
};
use device::{
    disk::{HddFormat, HddGeometry, HddImage},
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage, d88::D88_STATUS_DATA_CRC_ERROR},
};
use machine_98::{BUILTIN_FONT_ROM, Pc98Machine, Pc9801Bus, load_rom_set};

/// Segment of the test code.
const CODE_SEGMENT: u16 = 0x4000;

/// Offset of the result words in the test code segment.
const RESULTS: u16 = 0x0100;

/// Offset of the byte that the test code sets after the call.
const RETURNED: u16 = 0x0110;

/// Stack segment of the test code.
const STACK_SEGMENT: u16 = 0x5000;

/// Segment of the transfer buffer.
const BUFFER_SEGMENT: u16 = 0x6000;

/// Linear address of the transfer buffer.
const BUFFER: u32 = (BUFFER_SEGMENT as u32) << 4;

/// Trap port of the extension ROM.
const TRAP_PORT: u16 = 0x07ED;

/// Cycles between two looks at the state of a running call.
const SLICE_CYCLES: u64 = 20_000;

/// Cycles of a second at 8 MHz.
const SECOND_CYCLES: u64 = 8_000_000;

/// Slave PIC mask bits of both FDC interrupts.
const FDC_INTERRUPT_MASKS: u8 = 0x0C;

/// Results of INT 1Bh.
const NOT_READY: u8 = 0x60;
const DMA_BOUNDARY: u8 = 0x20;
const EQUIPMENT_CHECK: u8 = 0x40;
const WRITE_PROTECTED: u8 = 0x70;
const NO_DATA: u8 = 0xC0;
const MISSING_ADDRESS_MARK: u8 = 0xE0;

/// Way of a floppy call into the firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Firmware {
    /// INT 1Bh of the HLE BIOS.
    HleBios,
    /// Entry 8 of the extension ROM, next to the HLE BIOS.
    ExtensionRom,
    /// INT 1Bh of the original ROM BIOS, which calls the extension ROM.
    OriginalBios,
}

/// Records the calls of the extension ROM with their cycles.
#[derive(Default)]
struct CallTrace {
    /// Phase, function, device type with unit, result and cycle of each event.
    calls: Vec<(TraceCallPhase, u64, u64, Option<u64>, u64)>,
}

impl TraceSink for CallTrace {
    fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
        let TraceEvent::Call(call) = event else {
            return;
        };
        if call.provider != "pc98.fdd.640k" {
            return;
        }
        let OwnedTraceEvent::Call(call) = OwnedTraceEvent::from(TraceEvent::Call(call)) else {
            return;
        };
        let field = |name| {
            call.fields
                .iter()
                .find(|field| field.name == name)
                .and_then(|field| match field.value {
                    OwnedTraceValue::Unsigned(value) => Some(value),
                    _ => None,
                })
        };
        self.calls.push((
            call.phase,
            field("function").expect("the call has a function"),
            field("subfunction").expect("the call has a device type"),
            field("result"),
            context.clock_cycle,
        ));
    }
}

/// Registers of a floppy call. The buffer starts at `BUFFER_SEGMENT`.
#[derive(Clone, Copy)]
struct Registers {
    ax: u16,
    bx: u16,
    cx: u16,
    dx: u16,
    bp: u16,
}

impl Registers {
    /// Returns the registers for a sector given as C, H, R and N.
    fn sector(
        function: u8,
        device: u8,
        (cylinder, head, record, size_code): (u8, u8, u8, u8),
        bytes: u16,
    ) -> Self {
        Self {
            ax: u16::from_be_bytes([function, device]),
            bx: bytes,
            cx: u16::from_be_bytes([size_code, cylinder]),
            dx: u16::from_be_bytes([head, record]),
            bp: 0,
        }
    }
}

/// Registers after a floppy call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Outcome {
    result: u8,
    cx: u16,
    dx: u16,
    carry: bool,
}

type TestBus = Pc9801Bus<CallTrace>;

/// PC-9801F that runs floppy calls from guest code.
struct TestMachine {
    machine: Pc98Machine<cpu_808x::Intel808x, CallTrace>,
    firmware: Firmware,
}

/// Returns the original ROM BIOS of the PC-9801F, or `None` without the ROM
/// folder.
fn original_bios() -> Option<Vec<u8>> {
    let folder = PathBuf::from(std::env::var("NEETAN_PC98_ROMS").ok()?);
    let roms = load_rom_set(MachineModel::PC9801F, &folder).expect("the ROM folder is readable");
    Some(roms.bios.expect("the ROM folder holds the PC-9801F BIOS"))
}

impl TestMachine {
    /// Creates a PC-9801F without disks. Returns `None` for the original ROM
    /// BIOS without its files.
    fn powered_off(firmware: Firmware) -> Option<Self> {
        let mut machine = Pc98Machine::new(
            machine_98::pc9801f_cpu(),
            Pc9801Bus::new_with_trace_sink(
                MachineModel::PC9801F,
                CpuMode::High,
                48_000,
                CallTrace::default(),
            ),
        );
        machine.bus.load_font_rom(BUILTIN_FONT_ROM);
        if firmware == Firmware::OriginalBios {
            machine.bus.load_bios_rom(&original_bios()?);
        }
        Some(Self { machine, firmware })
    }

    /// Creates a PC-9801F that booted a disk and has empty drives.
    fn booted(firmware: Firmware) -> Option<Self> {
        let mut test = Self::powered_off(firmware)?;
        test.machine
            .bus
            .insert_floppy(0, boot_disk(D88MediaType::Disk2HD), None);
        test.run_until_halt(60 * SECOND_CYCLES)
            .expect("the boot disk halts the machine");
        test.machine.bus.eject_floppy(0);
        if firmware == Firmware::ExtensionRom {
            // CALL D600:000F
            test.run_code(&[0x9A, 0x0F, 0x00, 0x00, 0xD6], |_, _| {});
        }
        Some(test)
    }

    /// Runs until the CPU halts with disabled interrupts. Returns the cycles,
    /// or `None` after `limit` cycles.
    fn run_until_halt(&mut self, limit: u64) -> Option<u64> {
        let start = self.machine.bus.current_cycle();
        loop {
            self.machine.run_for(SLICE_CYCLES);
            let elapsed = self.machine.bus.current_cycle() - start;
            if self.machine.cpu.halted() && self.machine.cpu.flags() & 0x0200 == 0 {
                return Some(elapsed);
            }
            if elapsed > limit {
                return None;
            }
        }
    }

    /// Inserts a disk and waits until it is present.
    fn insert(&mut self, drive: usize, image: FloppyImage) {
        self.machine.bus.insert_floppy(drive, image, None);
        while !self.machine.bus.floppy_present(drive) {
            self.idle(SLICE_CYCLES);
        }
    }

    /// Runs guest code that waits with enabled interrupts.
    fn idle(&mut self, cycles: u64) {
        // STI, HLT, JMP $-1
        self.start(&[0xFB, 0xF4, 0xEB, 0xFD]);
        self.machine.run_for(cycles);
    }

    /// Starts code at the start of the code segment with DS = 0.
    fn start(&mut self, code: &[u8]) {
        let base = u32::from(CODE_SEGMENT) << 4;
        for (address, &byte) in (base..).zip(code) {
            self.machine.bus.write_byte(address, byte);
        }
        let cpu = &mut self.machine.cpu;
        cpu.reset();
        cpu.set_cs(CODE_SEGMENT);
        cpu.set_ip(0);
        cpu.set_ss(STACK_SEGMENT);
        cpu.set_sp(0x1000);
    }

    /// Runs code to its end with enabled interrupts. `disturb` gets the bus and
    /// the cycles since the start after each slice.
    fn run_code(&mut self, code: &[u8], mut disturb: impl FnMut(&mut TestBus, u64)) {
        let returned = (u32::from(CODE_SEGMENT) << 4) + u32::from(RETURNED);
        self.machine.bus.write_byte(returned, 0);
        let mut program = vec![0xFB]; // STI
        program.extend_from_slice(code);
        program.extend_from_slice(&[0x2E, 0xC6, 0x06]); // MOV BYTE CS:[RETURNED],1
        program.extend_from_slice(&RETURNED.to_le_bytes());
        program.push(0x01);
        program.extend_from_slice(&[0xF4, 0xEB, 0xFD]); // HLT, JMP $-1
        assert!(program.len() < usize::from(RESULTS));
        self.start(&program);
        let start = self.machine.bus.current_cycle();
        while self.machine.bus.read_byte(returned) == 0 {
            self.machine.run_for(SLICE_CYCLES);
            let elapsed = self.machine.bus.current_cycle() - start;
            assert!(elapsed < 60 * SECOND_CYCLES, "the call returns");
            disturb(&mut self.machine.bus, elapsed);
        }
    }

    /// Runs a floppy call.
    fn call(&mut self, registers: Registers) -> Outcome {
        self.call_with(registers, |_, _| {})
    }

    /// Runs a floppy call like `call` and disturbs it like `run_code`.
    fn call_with(
        &mut self,
        registers: Registers,
        disturb: impl FnMut(&mut TestBus, u64),
    ) -> Outcome {
        let mut code = Vec::new();
        let load = |code: &mut Vec<u8>, opcode: u8, value: u16| {
            code.push(opcode);
            code.extend_from_slice(&value.to_le_bytes());
        };
        load(&mut code, 0xB8, BUFFER_SEGMENT);
        code.extend_from_slice(&[0x8E, 0xC0]); // MOV ES,AX
        load(&mut code, 0xBB, registers.bx);
        load(&mut code, 0xB9, registers.cx);
        load(&mut code, 0xBA, registers.dx);
        load(&mut code, 0xBD, registers.bp);
        load(&mut code, 0xB8, registers.ax);
        match self.firmware {
            Firmware::HleBios | Firmware::OriginalBios => code.extend_from_slice(&[0xCD, 0x1B]),
            Firmware::ExtensionRom => code.extend_from_slice(&[
                0x9C, 0xFA, 0x0E, // PUSHF, CLI, PUSH CS
                0xE8, 0x02, 0x00, // CALL $+5
                0xEB, 0x13, // JMP over the entry
                0xFB, 0x1E, 0x56, 0x57, 0x06, 0x55, 0x52, 0x51, 0x53,
                0x50, // STI, PUSH DS, SI, DI, ES, BP, DX, CX, BX, AX
                0x31, 0xC0, 0x8E, 0xD8, // XOR AX,AX, MOV DS,AX
                0xEA, 0x18, 0x00, 0x00, 0xD6, // JMP D600:0018
            ]),
        }
        for (index, opcode) in [&[0xA3][..], &[0x89, 0x0E], &[0x89, 0x16]]
            .into_iter()
            .enumerate()
        {
            code.push(0x2E); // MOV CS:[RESULTS + index * 2], AX, CX, DX
            code.extend_from_slice(opcode);
            code.extend_from_slice(&(RESULTS + index as u16 * 2).to_le_bytes());
        }
        code.extend_from_slice(&[0x9C, 0x58, 0x2E, 0xA3]); // PUSHF, POP AX, MOV CS:[..],AX
        code.extend_from_slice(&(RESULTS + 6).to_le_bytes());
        self.run_code(&code, disturb);
        let [ax, cx, dx, flags] = [0, 2, 4, 6].map(|offset| {
            let address = (u32::from(CODE_SEGMENT) << 4) + u32::from(RESULTS) + offset;
            self.machine.bus.read_word(address)
        });
        Outcome {
            result: (ax >> 8) as u8,
            cx,
            dx,
            carry: flags & 1 != 0,
        }
    }

    /// Fills the transfer buffer.
    fn fill_buffer(&mut self, bytes: u32, value: u8) {
        for address in BUFFER..BUFFER + bytes {
            self.machine.bus.write_byte(address, value);
        }
    }

    /// Returns the start of the transfer buffer.
    fn buffer(&mut self, bytes: u32) -> Vec<u8> {
        (BUFFER..BUFFER + bytes)
            .map(|address| self.machine.bus.read_byte(address))
            .collect()
    }
}

/// Runs a test on every firmware. The original ROM BIOS needs the folder in
/// `NEETAN_PC98_ROMS`.
fn on_every_firmware(mut test: impl FnMut(&mut TestMachine)) {
    for firmware in [
        Firmware::HleBios,
        Firmware::ExtensionRom,
        Firmware::OriginalBios,
    ] {
        if let Some(mut machine) = TestMachine::booted(firmware) {
            test(&mut machine);
        }
    }
}

/// Returns the sectors, the size code, the last sector and the cylinders of the
/// usual format of a media type.
fn format_of(media_type: D88MediaType) -> (u8, u8, u8) {
    match media_type {
        D88MediaType::Disk2HD => (8, 3, 77),
        D88MediaType::Disk2D => (9, 2, 40),
        _ => (9, 2, 80),
    }
}

/// Returns the fill byte of a sector of a test disk.
fn fill_byte(cylinder: u8, head: u8, record: u8) -> u8 {
    cylinder.wrapping_mul(31) ^ head << 7 ^ record.wrapping_mul(5) ^ 0x5A
}

/// Builds a disk with the usual format. Each sector holds its fill byte.
fn disk(media_type: D88MediaType) -> D88Disk {
    let (records, size_code, cylinders) = format_of(media_type);
    let track = |cylinder: u8, head: u8| {
        (1..=records)
            .map(|record| D88Sector {
                cylinder,
                head,
                record,
                size_code,
                sector_count: u16::from(records),
                mfm_flag: 0,
                deleted: 0,
                status: 0,
                reserved: [0; 5],
                data: vec![fill_byte(cylinder, head, record); 128 << size_code],
                source_offset: None,
            })
            .collect()
    };
    let tracks = (0..cylinders)
        .flat_map(|cylinder| [0, 1].map(|head| Some(track(cylinder, head))))
        .collect();
    D88Disk::from_tracks(String::new(), false, media_type, tracks)
}

/// Builds a disk image with the usual format.
fn image(media_type: D88MediaType) -> FloppyImage {
    FloppyImage::from_d88(disk(media_type))
}

/// Builds a disk whose IPL halts the machine with disabled interrupts.
fn boot_disk(media_type: D88MediaType) -> FloppyImage {
    let (records, size_code, _) = format_of(media_type);
    let track = (1..=records)
        .map(|record| D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code,
            sector_count: u16::from(records),
            mfm_flag: 0,
            deleted: 0,
            status: 0,
            reserved: [0; 5],
            data: [0xFA, 0xF4].repeat(64 << size_code), // CLI, HLT
            source_offset: None,
        })
        .collect();
    let tracks = vec![Some(track)];
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::new(),
        false,
        media_type,
        tracks,
    ))
}

/// Builds a hard disk whose IPL halts the machine with disabled interrupts.
fn boot_hard_disk() -> HddImage {
    let geometry = HddGeometry {
        cylinders: 153,
        heads: 4,
        sectors_per_track: 33,
        sector_size: 256,
    };
    let mut data = vec![0; 153 * 4 * 33 * 256];
    data[..2].copy_from_slice(&[0xFA, 0xF4]); // CLI, HLT
    HddImage::from_raw(geometry, HddFormat::Hdi, data)
}

/// Media type and usual format of each device type.
const DEVICES: [(u8, D88MediaType); 3] = [
    (0x90, D88MediaType::Disk2HD),
    (0x70, D88MediaType::Disk2DD),
    (0x50, D88MediaType::Disk2D),
];

#[test]
fn only_the_pc9801f_has_the_extension_rom() {
    for (machine_model, signature) in [
        (MachineModel::PC9801F, [0x55, 0xAA]),
        (MachineModel::PC9801VM, [0xFF, 0xFF]),
        (MachineModel::PC9801VX, [0xFF, 0xFF]),
        (MachineModel::PC9801RA, [0xFF, 0xFF]),
    ] {
        let mut bus = Pc9801Bus::<NoTrace>::new(machine_model, CpuMode::High, 48_000);
        let bytes = [0xD6009, 0xD600A].map(|address| bus.read_byte(address));
        assert_eq!(bytes, signature, "{machine_model:?}");
        bus.io_write_byte(TRAP_PORT, 0x00);
        let traps = bus.cpu_should_yield();
        assert_eq!(traps, signature == [0x55, 0xAA], "{machine_model:?}");
    }
}

#[test]
fn the_setup_entry_registers_the_floppy_devices_and_the_interrupt_handlers() {
    const DISK_XROM: u32 = 0x04B0;
    const INT1BH_VECTOR: u32 = 0x006C;
    let mut test = TestMachine::booted(Firmware::HleBios).expect("the HLE BIOS is built in");
    let int1bh_vector = test.machine.bus.read_dword(INT1BH_VECTOR);
    test.machine.bus.write_word(0x05CA, 0x0000);
    // The masked timer interrupt keeps the motor counters.
    test.machine.bus.io_write_byte(0x02, 0xFF);
    test.machine.bus.io_write_byte(0x0A, 0xFF);
    test.run_code(&[0x9A, 0x0F, 0x00, 0x00, 0xD6], |_, _| {});

    let bus = &mut test.machine.bus;
    for device_type in 0x0..=0xF_u32 {
        let expected = if matches!(device_type, 0x5 | 0x7 | 0x9) {
            0xD6
        } else {
            0x00
        };
        let segment = bus.read_byte(DISK_XROM + device_type);
        assert_eq!(segment, expected, "device type {device_type:X}xh");
    }
    assert_eq!(bus.read_dword(INT1BH_VECTOR), int1bh_vector);
    for vector in [0x12, 0x13] {
        assert_eq!(bus.read_word(vector * 4 + 2), 0xD600, "INT {vector:02X}h");
    }
    assert_eq!(bus.io_read_byte(0x0A), !FDC_INTERRUPT_MASKS);
    assert_eq!(
        [0x0493, 0x05CA].map(|address| bus.read_byte(address)),
        [0xFF; 2]
    );
    assert_eq!(
        [0x05CB, 0x05D7].map(|address| bus.read_byte(address)),
        [0x96; 2]
    );
    assert_eq!(bus.read_word(0x055C) & 0x3003, 0x3003);
}

#[test]
fn the_transfers_of_every_device_type_reach_the_sectors() {
    on_every_firmware(|test| {
        for (device, media_type) in DEVICES {
            let (records, size_code, cylinders) = format_of(media_type);
            let bytes = 128u16 << size_code;
            for drive in 0..2u8 {
                let device = device | drive;
                let name = format!("{:?} {device:02X}h", test.firmware);
                test.insert(usize::from(drive), image(media_type));
                for cylinder in [0, 1, 17, cylinders - 1] {
                    for (head, record) in [(0, 1), (1, records)] {
                        let sector = (cylinder, head, record, size_code);
                        test.fill_buffer(u32::from(bytes), 0x00);
                        let verify = Registers::sector(0x51, device, sector, bytes);
                        assert_eq!(test.call(verify).result, 0x00, "{name} {sector:?}");
                        assert_eq!(test.buffer(u32::from(bytes)), vec![0; usize::from(bytes)]);

                        let read = Registers::sector(0x56, device, sector, bytes);
                        let outcome = test.call(read);
                        assert!(!outcome.carry, "{name} {sector:?}");
                        assert_eq!(outcome.result, 0x00, "{name} {sector:?}");
                        let fill = fill_byte(cylinder, head, record);
                        assert_eq!(
                            test.buffer(u32::from(bytes)),
                            vec![fill; usize::from(bytes)],
                            "{name} {sector:?}"
                        );

                        test.fill_buffer(u32::from(bytes), !fill);
                        let write = Registers::sector(0x55, device, sector, bytes);
                        assert_eq!(test.call(write).result, 0x00, "{name} {sector:?}");
                        let track = usize::from(cylinder) * 2 + usize::from(head);
                        let disk = test.machine.bus.floppy_disk(usize::from(drive)).unwrap();
                        let slot = usize::from(record - 1);
                        let stored = disk.sector_at_index(track, slot).unwrap();
                        assert_eq!(stored.data[0], !fill, "{name} {sector:?}");
                    }
                }
                let read_id = Registers::sector(0x5A, device, (17, 1, 0, 0), 0);
                let outcome = test.call(read_id);
                let [found_size_code, found_cylinder] = outcome.cx.to_be_bytes();
                let [found_head, found_record] = outcome.dx.to_be_bytes();
                assert_eq!(outcome.result, 0x00, "{name}");
                assert_eq!(
                    (found_cylinder, found_head, found_size_code),
                    (17, 1, size_code),
                    "{name}"
                );
                assert!((1..=records).contains(&found_record), "{name}");
                test.machine.bus.eject_floppy(usize::from(drive));
            }
        }
    });
}

#[test]
fn a_format_records_the_sectors_of_the_buffer() {
    on_every_firmware(|test| {
        for (device, media_type) in DEVICES {
            let (records, size_code, _) = format_of(media_type);
            let name = format!("{:?} {device:02X}h", test.firmware);
            test.insert(0, image(media_type));
            for (index, record) in (1..=records).enumerate() {
                let address = BUFFER + index as u32 * 4;
                for (offset, byte) in (0..).zip([5, 1, record, size_code]) {
                    test.machine.bus.write_byte(address + offset, byte);
                }
            }
            let sector = (5, 1, 0xE5, size_code);
            let format = Registers::sector(0x5D, device, sector, u16::from(records) * 4);
            assert_eq!(test.call(format).result, 0x00, "{name}");
            let disk = test.machine.bus.floppy_disk(0).unwrap();
            assert_eq!(disk.sector_count(11), usize::from(records), "{name}");
            for slot in 0..usize::from(records) {
                let sector = disk.sector_at_index(11, slot).unwrap();
                assert_eq!(sector.data, vec![0xE5; 128 << size_code], "{name}");
            }
            assert_eq!(
                disk.sector_at_index(9, 0).unwrap().data[0],
                fill_byte(4, 1, 1)
            );
            test.machine.bus.eject_floppy(0);
        }
    });
}

#[test]
fn the_calls_report_the_errors_of_the_disk() {
    on_every_firmware(|test| {
        for (device, media_type) in DEVICES {
            let (_, size_code, _) = format_of(media_type);
            let bytes = 128u16 << size_code;
            let name = format!("{:?} {device:02X}h", test.firmware);
            let sector = (1, 0, 1, size_code);

            for function in [0x56, 0x51, 0x55, 0x5A, 0x04] {
                let empty = test.call(Registers::sector(function, device, sector, bytes));
                assert_eq!((empty.result, empty.carry), (NOT_READY, true), "{name}");
            }

            test.insert(0, image(media_type));
            let missing = Registers::sector(0x56, device, (1, 0, 40, size_code), bytes);
            assert_eq!(test.call(missing).result, NO_DATA, "{name}");
            let across = Registers {
                bp: 0xFFF0,
                ..Registers::sector(0x56, device, sector, bytes)
            };
            assert_eq!(test.call(across).result, DMA_BOUNDARY, "{name}");
            if device != 0x50 {
                let fm = Registers::sector(0x16, device, sector, bytes);
                assert_eq!(test.call(fm).result, MISSING_ADDRESS_MARK, "{name}");
            }

            let mut protected = disk(media_type);
            protected.write_protected = true;
            test.machine.bus.eject_floppy(0);
            test.insert(0, FloppyImage::from_d88(protected));
            let write = Registers::sector(0x55, device, sector, bytes);
            assert_eq!(test.call(write).result, WRITE_PROTECTED, "{name}");
            let sense = test.call(Registers::sector(0x04, device, sector, 0));
            let expected = match device {
                0x90 => 0x11,
                0x70 => 0x17,
                _ => 0x13,
            };
            assert_eq!((sense.result, sense.carry), (expected, false), "{name}");
            test.machine.bus.eject_floppy(0);

            let other_density = match media_type {
                D88MediaType::Disk2HD => D88MediaType::Disk2DD,
                _ => D88MediaType::Disk2HD,
            };
            test.insert(0, image(other_density));
            let read = Registers::sector(0x56, device, sector, bytes);
            assert_eq!(test.call(read).result, MISSING_ADDRESS_MARK, "{name}");
            test.machine.bus.eject_floppy(0);
        }
    });
}

#[test]
fn a_call_without_a_drive_for_its_device_type_reports_an_equipment_check() {
    for firmware in [Firmware::HleBios, Firmware::ExtensionRom] {
        let mut test = TestMachine::booted(firmware).expect("the HLE BIOS is built in");
        test.insert(0, image(D88MediaType::Disk2HD));
        for device in [0x10, 0x30, 0xB0, 0xF0] {
            for function in [0x56, 0x04, 0x03] {
                let call = Registers::sector(function, device, (0, 0, 1, 3), 1024);
                let outcome = test.call(call);
                let name = format!("{firmware:?} {function:02X}h {device:02X}h");
                let expected = (EQUIPMENT_CHECK, true);
                assert_eq!((outcome.result, outcome.carry), expected, "{name}");
            }
        }
    }
}

#[test]
fn the_setup_entry_resets_a_busy_fdc() {
    let mut test = TestMachine::booted(Firmware::HleBios).expect("the HLE BIOS is built in");
    for port in [0x90, 0xC8] {
        // The first two bytes of READ DATA.
        for byte in [0x46, 0x00] {
            test.machine.bus.io_write_byte(port + 2, byte);
            test.idle(SLICE_CYCLES);
        }
        assert_eq!(test.machine.bus.io_read_byte(port), 0x90, "{port:02X}h");
    }
    // CALL D600:000F
    test.run_code(&[0x9A, 0x0F, 0x00, 0x00, 0xD6], |_, _| {});
    for port in [0x90, 0xC8] {
        assert_eq!(test.machine.bus.io_read_byte(port), 0x80, "{port:02X}h");
    }
    for (device, media_type) in DEVICES {
        let (_, size_code, _) = format_of(media_type);
        test.insert(0, image(media_type));
        let read = Registers::sector(0x56, device, (2, 1, 3, size_code), 128 << size_code);
        assert_eq!(test.call(read).result, 0x00, "{device:02X}h");
        assert_eq!(test.buffer(1), [fill_byte(2, 1, 3)], "{device:02X}h");
        test.machine.bus.eject_floppy(0);
    }
}

#[test]
fn disks_of_different_density_work_in_turn() {
    use D88MediaType::{Disk2DD, Disk2HD};
    on_every_firmware(|test| {
        for disks in [
            [(Disk2DD, 0x70), (Disk2HD, 0x91)],
            [(Disk2HD, 0x90), (Disk2DD, 0x71)],
        ] {
            for (drive, (media_type, _)) in disks.into_iter().enumerate() {
                test.insert(drive, image(media_type));
            }
            for cylinder in [3, 40, 0] {
                for (media_type, device) in disks {
                    let (_, size_code, _) = format_of(media_type);
                    let bytes = 128u16 << size_code;
                    let sector = (cylinder, 1, 2, size_code);
                    let read = Registers::sector(0x56, device, sector, bytes);
                    let name = format!("{:?} {device:02X}h", test.firmware);
                    assert_eq!(test.call(read).result, 0x00, "{name}");
                    assert_eq!(test.buffer(1), [fill_byte(cylinder, 1, 2)], "{name}");
                }
            }
            test.machine.bus.eject_floppy(0);
            test.machine.bus.eject_floppy(1);
        }
    });
}

#[test]
fn a_disk_change_in_another_drive_keeps_the_running_command() {
    use D88MediaType::{Disk2DD, Disk2HD};
    on_every_firmware(|test| {
        for (media_type, device, other) in [
            (Disk2DD, 0x71, Disk2HD),
            (Disk2DD, 0x71, Disk2DD),
            (Disk2HD, 0x91, Disk2DD),
            (Disk2HD, 0x91, Disk2HD),
        ] {
            for swapped in [false, true] {
                test.insert(0, image(other));
                test.insert(1, image(media_type));
                let (records, size_code, _) = format_of(media_type);
                let bytes = u16::from(records) * (128 << size_code);
                let sector = (30, 0, 1, size_code);
                test.fill_buffer(u32::from(bytes), 0x00);
                let mut changes = 0;
                let read = Registers::sector(0x76, device, sector, bytes);
                let outcome = test.call_with(read, |bus, elapsed| {
                    if changes == 0 && elapsed > SECOND_CYCLES / 5 {
                        bus.eject_floppy(0);
                        if swapped {
                            bus.insert_floppy(0, image(media_type), None);
                        }
                        changes += 1;
                    }
                });
                let name = format!("{:?} {device:02X}h {swapped}", test.firmware);
                assert_eq!((outcome.result, changes), (0x00, 1), "{name}");
                let expected: Vec<u8> = (1..=records)
                    .flat_map(|record| vec![fill_byte(30, 0, record); 128 << size_code])
                    .collect();
                assert_eq!(test.buffer(u32::from(bytes)), expected, "{name}");
                test.machine.bus.eject_floppy(0);
                test.machine.bus.eject_floppy(1);
            }
        }
    });
}

#[test]
fn a_new_disk_works_after_an_eject_during_a_read() {
    on_every_firmware(|test| {
        for (device, media_type) in DEVICES {
            let (records, size_code, _) = format_of(media_type);
            let bytes = u16::from(records) * (128 << size_code);
            let sector = (20, 0, 1, size_code);
            let name = format!("{:?} {device:02X}h", test.firmware);
            let read = Registers::sector(0x56, device, sector, bytes);
            test.insert(0, image(media_type));
            let mut ejected = false;
            let outcome = test.call_with(read, |bus, elapsed| {
                if !ejected && elapsed > SECOND_CYCLES / 5 {
                    bus.eject_floppy(0);
                    ejected = true;
                }
            });
            assert_eq!((outcome.result, ejected), (NOT_READY, true), "{name}");
            let mask = test.machine.bus.io_read_byte(0x0A);
            assert_eq!(mask & FDC_INTERRUPT_MASKS, 0x00, "{name}");

            test.insert(0, image(media_type));
            assert_eq!(test.call(read).result, 0x00, "{name}");
            assert_eq!(test.buffer(1), [fill_byte(20, 0, 1)], "{name}");
            test.machine.bus.eject_floppy(0);
        }
    });
}

#[test]
fn both_fdcs_take_commands_from_the_ports_at_the_same_time() {
    /// Writes a command to the FDC with the status port `port`.
    fn command(bus: &mut Pc9801Bus<NoTrace>, port: u16, bytes: &[u8]) {
        for &byte in bytes {
            for _ in 0..1_000 {
                if bus.io_read_byte(port) & 0xC0 == 0x80 {
                    break;
                }
                bus.set_current_cycle(bus.current_cycle() + 100);
            }
            assert_eq!(bus.io_read_byte(port) & 0xC0, 0x80, "port {port:02X}h");
            bus.io_write_byte(port + 2, byte);
        }
    }

    use D88MediaType::{Disk2DD, Disk2HD};
    for first in [None, Some(Disk2HD), Some(Disk2DD)] {
        let mut bus = Pc9801Bus::<NoTrace>::new(MachineModel::PC9801F, CpuMode::High, 48_000);
        if let Some(media_type) = first {
            bus.insert_floppy(0, image(media_type), None);
        }
        bus.insert_floppy(1, image(Disk2DD), None);
        bus.io_write_byte(0x0A, 0xFF);
        bus.io_write_byte(0xCC, 0x08);
        bus.io_write_byte(0x94, 0x18);
        command(&mut bus, 0xC8, &[0x4A, 0x01]);
        command(&mut bus, 0x90, &[0x4A, 0x00]);
        let mut results = [None, None];
        let end = bus.current_cycle() + 3 * SECOND_CYCLES;
        while results.iter().any(Option::is_none) && bus.current_cycle() < end {
            let next = bus.current_cycle() + 1_000;
            bus.set_current_cycle(next);
            for (port, result) in [0xC8, 0x90].into_iter().zip(&mut results) {
                if result.is_none() && bus.io_read_byte(port) & 0xC0 == 0xC0 {
                    *result = Some([(); 7].map(|()| bus.io_read_byte(port + 2)));
                }
            }
        }
        let [double, high] = results.map(|result| result.expect("the command ends"));
        assert_eq!((double[0], double[6]), (0x01, 2), "640 KB FDC");
        let expected = match first {
            None => 0x48,
            Some(Disk2HD) => 0x00,
            Some(_) => 0x40,
        };
        assert_eq!(high[0], expected, "1 MB FDC");
    }
}

#[test]
fn the_pc9801f_boots_every_disk_from_both_drives() {
    use D88MediaType::{Disk2D, Disk2DD, Disk2HD};
    for firmware in [Firmware::HleBios, Firmware::OriginalBios] {
        for (media_type, device) in [(Disk2HD, 0x90), (Disk2DD, 0x70), (Disk2D, 0x70)] {
            for drive in 0..2u8 {
                let Some(mut test) = TestMachine::powered_off(firmware) else {
                    continue;
                };
                let name = format!("{firmware:?} {media_type:?} {drive}");
                let disk = boot_disk(media_type);
                test.machine
                    .bus
                    .insert_floppy(usize::from(drive), disk, None);
                test.run_until_halt(60 * SECOND_CYCLES).expect(&name);
                let boot_device = test.machine.bus.read_byte(0x0584);
                assert_eq!(boot_device, device | drive, "{name}");
            }
        }
    }
}

/// Defect of the IPL track of a test disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootDefect {
    /// The track has no format.
    Blank,
    /// The track has no sector 1.
    NoFirstSector,
    /// The data field of each sector has a CRC error.
    DataCrc,
}

/// All defects of the IPL track.
const BOOT_DEFECTS: [BootDefect; 3] = [
    BootDefect::Blank,
    BootDefect::NoFirstSector,
    BootDefect::DataCrc,
];

/// Builds a disk that cannot boot.
fn bad_boot_disk(media_type: D88MediaType, defect: BootDefect) -> FloppyImage {
    let mut disk = disk(media_type);
    let sectors = disk.sector_count(0);
    let mut track: Vec<D88Sector> = (0..sectors)
        .map(|slot| disk.sector_at_index(0, slot).unwrap().clone())
        .collect();
    match defect {
        BootDefect::Blank => track.clear(),
        BootDefect::NoFirstSector => {
            track.remove(0);
        }
        BootDefect::DataCrc => {
            for sector in &mut track {
                sector.status = D88_STATUS_DATA_CRC_ERROR;
            }
        }
    }
    let track = (!track.is_empty()).then_some(track);
    disk = D88Disk::from_tracks(String::new(), false, media_type, vec![track]);
    FloppyImage::from_d88(disk)
}

/// Runs the boot scan of the original ROM BIOS with a disk in drive 0. Checks
/// that it tries each unit once and that the floppy calls take less than
/// `limit` cycles.
fn check_boot_scan(disk: Option<FloppyImage>, limit: u64, name: &str) {
    let Some(mut test) = TestMachine::powered_off(Firmware::OriginalBios) else {
        return;
    };
    if let Some(disk) = disk {
        test.machine.bus.insert_floppy(0, disk, None);
    }
    // The scan is over when no floppy call follows for a second.
    loop {
        test.machine.run_for(SLICE_CYCLES);
        let cycle = test.machine.bus.current_cycle();
        assert!(cycle < 60 * SECOND_CYCLES, "{name}: the scan ends");
        let calls = &test.machine.bus.tracer().calls;
        if calls
            .last()
            .is_some_and(|call| call.0 == TraceCallPhase::Exit && cycle - call.4 > SECOND_CYCLES)
        {
            break;
        }
    }
    let calls = &test.machine.bus.tracer().calls;
    let probes: Vec<u64> = calls
        .iter()
        .filter(|call| call.0 == TraceCallPhase::Enter && call.1 == 0x04)
        .map(|call| call.2)
        .collect();
    let units = [0x90, 0x70, 0x91, 0x71, 0x92, 0x72, 0x93, 0x73];
    assert_eq!(probes, units, "{name}: one probe for each unit");
    let cycles = calls.last().unwrap().4 - calls.first().unwrap().4;
    assert!(cycles < limit, "{name}: {cycles}");
}

/// Checks the boot scan with a bad disk of each media type.
fn check_boot_scan_with_defect(defect: BootDefect) {
    for (_, media_type) in DEVICES {
        let disk = bad_boot_disk(media_type, defect);
        let name = format!("{media_type:?} {defect:?}");
        check_boot_scan(Some(disk), 5 * SECOND_CYCLES, &name);
    }
}

#[test]
fn the_boot_entry_leaves_empty_drives_soon() {
    check_boot_scan(None, SECOND_CYCLES / 10, "empty");
}

#[test]
fn the_boot_entry_leaves_a_blank_disk_soon() {
    check_boot_scan_with_defect(BootDefect::Blank);
}

#[test]
fn the_boot_entry_leaves_a_disk_without_the_first_sector_soon() {
    check_boot_scan_with_defect(BootDefect::NoFirstSector);
}

#[test]
fn the_boot_entry_leaves_a_disk_with_crc_errors_soon() {
    check_boot_scan_with_defect(BootDefect::DataCrc);
}

#[test]
fn the_pc9801f_boots_from_drive_1_behind_a_bad_disk() {
    use D88MediaType::{Disk2D, Disk2DD, Disk2HD};
    for defect in BOOT_DEFECTS {
        for (bad, media_type, device) in [
            (Disk2DD, Disk2HD, 0x91),
            (Disk2HD, Disk2DD, 0x71),
            (Disk2D, Disk2D, 0x71),
        ] {
            let Some(mut test) = TestMachine::powered_off(Firmware::OriginalBios) else {
                return;
            };
            let name = format!("{bad:?} {defect:?}, {media_type:?}");
            let bus = &mut test.machine.bus;
            bus.insert_floppy(0, bad_boot_disk(bad, defect), None);
            bus.insert_floppy(1, boot_disk(media_type), None);
            test.run_until_halt(60 * SECOND_CYCLES).expect(&name);
            let boot_device = test.machine.bus.read_byte(0x0584);
            assert_eq!(boot_device, device, "{name}");
        }
    }
}

#[test]
fn the_pc9801f_boots_the_device_of_the_memory_switch() {
    use D88MediaType::{Disk2DD, Disk2HD};
    for (switch, media_type, drive, device) in [
        (0x20, Some(Disk2DD), 0, 0x70),
        (0x20, Some(Disk2DD), 1, 0x71),
        (0x40, Some(Disk2HD), 0, 0x90),
        (0x40, Some(Disk2HD), 1, 0x91),
        (0x00, None, 0, 0x80),
        (0xA0, None, 0, 0x80),
        (0xA0, Some(Disk2HD), 0, 0x80),
        (0xA0, Some(Disk2DD), 0, 0x80),
    ] {
        let Some(mut test) = TestMachine::powered_off(Firmware::OriginalBios) else {
            return;
        };
        let name = format!("{switch:02X}h {media_type:?} {drive}");
        let bus = &mut test.machine.bus;
        if let Some(media_type) = media_type {
            bus.insert_floppy(drive, boot_disk(media_type), None);
        }
        bus.insert_hdd(0, boot_hard_disk(), None);
        bus.io_write_byte(0x68, 0x0D);
        bus.write_byte(0xA3FF2, switch);
        bus.io_write_byte(0x68, 0x0C);
        test.run_until_halt(60 * SECOND_CYCLES).expect(&name);
        assert_eq!(test.machine.bus.read_byte(0xA3FF2), switch, "{name}");
        let boot_device = test.machine.bus.read_byte(0x0584);
        assert_eq!(boot_device, device, "{name}");
    }
}

#[test]
fn a_call_leaves_one_enter_and_one_exit_in_the_trace() {
    let mut test = TestMachine::booted(Firmware::ExtensionRom).expect("the HLE BIOS is built in");
    test.insert(0, image(D88MediaType::Disk2DD));
    test.machine.bus.tracer_mut().calls.clear();
    let read = Registers::sector(0x56, 0x70, (0, 0, 1, 2), 512);
    assert_eq!(test.call(read).result, 0x00);
    let calls = &test.machine.bus.tracer().calls;
    let [enter, exit] = calls[..] else {
        panic!("{calls:?}");
    };
    assert_eq!(
        (enter.0, enter.1, enter.2, enter.3),
        (TraceCallPhase::Enter, 0x56, 0x70, None)
    );
    assert_eq!(
        (exit.0, exit.1, exit.2, exit.3),
        (TraceCallPhase::Exit, 0x56, 0x70, Some(0x00))
    );
    assert!(exit.4 > enter.4);
}
