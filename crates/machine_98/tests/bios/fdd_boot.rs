use common::{Bus, Cpu, CpuMode, Machine, MachineModel, NoTrace};
use device::{
    disk::HddImage,
    floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage},
};
use machine_98::{BootDevice, Pc98Machine, Pc98RuntimeCpu, Pc9801Bus};

fn make_2hd_128_byte_sector_int1b_boot_disk() -> FloppyImage {
    let mut boot_sector = vec![0u8; 128];
    let code = [
        0xFA, // CLI
        0xB8, 0x60, 0x00, // MOV AX,0060h
        0x8E, 0xC0, // MOV ES,AX
        0xB8, 0x90, 0x16, // MOV AX,1690h
        0xBB, 0x00, 0x02, // MOV BX,0200h
        0xB9, 0x00, 0x00, // MOV CX,0000h
        0xBA, 0x01, 0x00, // MOV DX,0001h
        0x33, 0xED, // XOR BP,BP
        0xCD, 0x1B, // INT 1Bh
        0x72, 0x06, // JC fail
        0xEA, 0x00, 0x01, 0x60, 0x00, // JMP 0060:0100
        0xF4, // fail: HLT
    ];
    boot_sector[..code.len()].copy_from_slice(&code);

    let sector2 = vec![0x22u8; 128];
    let mut sector3 = vec![0u8; 128];
    sector3[0] = 0xFA; // CLI
    sector3[1] = 0xF4; // HLT
    let sector4 = vec![0x44u8; 128];

    let sectors: &[(u8, &[u8])] = &[
        (1, &boot_sector),
        (2, &sector2),
        (3, &sector3),
        (4, &sector4),
    ];
    let tracks = &[(0, 0, sectors)];
    let d88 = super::build_2hd_d88(tracks, false);
    FloppyImage::from_d88_bytes(&d88).expect("2HD 128-byte INT 1Bh boot disk")
}

fn make_2hd_128_byte_multi_sector_halt_boot_disk() -> FloppyImage {
    // Sector 1: CLI + HLT prologue so the bootstrap target halts immediately,
    // followed by a marker byte (0x11) we can locate at 0x1FE04.
    let mut boot_sector = vec![0u8; 128];
    boot_sector[0] = 0xFA; // CLI
    boot_sector[1] = 0xF4; // HLT
    boot_sector[2] = 0xEB; // JMP $-2 fallback (covers spurious resume).
    boot_sector[3] = 0xFE;
    boot_sector[4] = 0x11; // sector 1 marker

    // Sectors 2..=8 hold distinct marker bytes. The IPL of an FM track is
    // 200h bytes long.
    let sector_markers: [u8; 7] = [0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let mut sector_data: Vec<Vec<u8>> = Vec::with_capacity(sector_markers.len());
    for &marker in &sector_markers {
        sector_data.push(vec![marker; 128]);
    }

    let mut sectors: Vec<(u8, &[u8])> = Vec::with_capacity(8);
    sectors.push((1, boot_sector.as_slice()));
    for (offset, data) in sector_data.iter().enumerate() {
        sectors.push(((offset + 2) as u8, data.as_slice()));
    }

    let tracks = &[(0, 0, sectors.as_slice())];
    let d88 = super::build_2hd_d88(tracks, false);
    FloppyImage::from_d88_bytes(&d88).expect("2HD multi-sector halt boot disk")
}

#[test]
fn hle_bootstrap_2hd_loads_the_ipl_of_an_fm_track() {
    let mut machine = super::create_machine_vx();
    machine
        .bus
        .insert_floppy(0, make_2hd_128_byte_multi_sector_halt_boot_disk(), None);

    const MAX_CYCLES: u64 = 50_000_000;
    const CHECK_INTERVAL: u64 = 200_000;

    let mut total_cycles = 0u64;
    while !machine.cpu.halted() {
        total_cycles += machine.run_for(CHECK_INTERVAL);
        assert!(
            total_cycles < MAX_CYCLES,
            "Machine did not halt within {MAX_CYCLES} cycles"
        );
    }

    let state = machine.inspection_state();
    assert_eq!(state.memory.ram[0x0584], 0x90, "2HD boot device");
    assert_eq!(state.memory.ram[0x1FE00], 0xFA, "sector 1 CLI");
    assert_eq!(state.memory.ram[0x1FE04], 0x11, "sector 1 marker");
    for (address, marker) in [
        (0x1FE80, 0x22),
        (0x1FF00, 0x33),
        (0x1FF80, 0x44),
        (0x1FFFF, 0x44),
        (0x20000, 0x00),
        (0x1FC00, 0x00),
    ] {
        assert_eq!(state.memory.ram[address], marker, "{address:#07X}");
    }
    assert_eq!(machine.cpu.cs(), 0x1FE0, "CS of the IPL");
}

#[test]
fn hle_bootstrap_pc9801f_2hd_128_byte_boot_sector_can_read_with_da90h() {
    let mut machine = super::create_machine_f();
    machine
        .bus
        .insert_floppy(0, make_2hd_128_byte_sector_int1b_boot_disk(), None);

    const MAX_CYCLES: u64 = 500_000_000;
    const CHECK_INTERVAL: u64 = 1_000_000;

    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(CHECK_INTERVAL);
        if machine.cpu.halted() {
            break;
        }
        assert!(
            total_cycles < MAX_CYCLES,
            "Machine did not halt within {MAX_CYCLES} cycles"
        );
    }

    let state = machine.inspection_state();
    assert_eq!(state.memory.ram[0x0584], 0x90, "2HD boot device");
    assert_eq!(machine.cpu.cs(), 0x0060, "stage-two CS");
    assert_eq!(state.memory.ram[0x00600], 0xFA, "sector 1 copied");
    assert_eq!(state.memory.ram[0x00680], 0x22, "sector 2 copied");
    assert_eq!(state.memory.ram[0x00700], 0xFA, "sector 3 copied");
    assert_eq!(state.memory.ram[0x00701], 0xF4, "stage-two HLT copied");
    assert_eq!(state.memory.ram[0x00780], 0x44, "sector 4 copied");
}

#[test]
fn hle_bootstrap_pc9801f_records_the_drives_of_both_interfaces_in_disk_equip() {
    let mut machine = super::create_machine_f();
    machine
        .bus
        .insert_floppy(0, make_2hd_128_byte_multi_sector_halt_boot_disk(), None);

    const MAX_CYCLES: u64 = 500_000_000;
    const CHECK_INTERVAL: u64 = 1_000_000;

    let mut total_cycles = 0u64;
    while !machine.cpu.halted() {
        total_cycles += machine.run_for(CHECK_INTERVAL);
        assert!(
            total_cycles < MAX_CYCLES,
            "Machine did not halt within {MAX_CYCLES} cycles"
        );
    }

    let state = machine.inspection_state();
    assert_eq!(state.memory.ram[0x0584], 0x90, "2HD boot device");
    let disk_equip = super::read_ram_u16(&state.memory.ram, 0x055C);
    assert_eq!(
        disk_equip, 0x3003,
        "DISK_EQUIP should list the drives of both interfaces (got {disk_equip:#06X})"
    );
}

/// Segment of an IPL.
const IPL_SEGMENT: u16 = 0x1FC0;

/// Segment of an IPL from an FM track.
const IPL_SEGMENT_FM: u16 = 0x1FE0;

/// Address of the DA/UA table in the IO.SYS work area.
const DOS_DEVICE_TABLE: u32 = 0x066C;

/// Every PC-98 model.
const MODELS: [MachineModel; 7] = [
    MachineModel::PC9801F,
    MachineModel::PC9801VM,
    MachineModel::PC9801VX,
    MachineModel::PC9801RS,
    MachineModel::PC9801RA,
    MachineModel::PC9821AS,
    MachineModel::PC9821AP,
];

/// Sector layout of the tracks of a test disk.
#[derive(Clone, Copy)]
struct Format {
    media: D88MediaType,
    sectors: u8,
    size_code: u8,
    is_fm: bool,
}

/// 2HD disk with 1024 bytes per sector.
const FORMAT_2HD: Format = Format {
    media: D88MediaType::Disk2HD,
    sectors: 8,
    size_code: 3,
    is_fm: false,
};

/// 2DD disk with 8 sectors per track.
const FORMAT_2DD: Format = Format {
    media: D88MediaType::Disk2DD,
    sectors: 8,
    size_code: 2,
    is_fm: false,
};

/// 1.44 MB disk.
const FORMAT_1440K: Format = Format {
    media: D88MediaType::Disk2HD,
    sectors: 18,
    size_code: 2,
    is_fm: false,
};

/// 2HD disk with FM tracks.
const FORMAT_2HD_FM: Format = Format {
    media: D88MediaType::Disk2HD,
    sectors: 26,
    size_code: 0,
    is_fm: true,
};

/// 2DD disk with FM tracks.
const FORMAT_2DD_FM: Format = Format {
    media: D88MediaType::Disk2DD,
    sectors: 16,
    size_code: 0,
    is_fm: true,
};

/// D88 status codes of a defective sector: a CRC error in the ID field, a CRC
/// error in the data field, a missing ID mark and a missing data mark.
const SECTOR_DEFECTS: [u8; 4] = [0xA0, 0xB0, 0xE0, 0xF0];

/// Bytes of an IPL that jumps to itself.
const LOOPING_IPL: [u8; 2] = [0xEB, 0xFE];

/// Builds a disk of 80 cylinders. The first sector starts with `ipl`. Every
/// other byte of a sector holds a value that names the record.
fn make_disk(format: Format, ipl: &[u8]) -> FloppyImage {
    make_changed_disk(format, ipl, |_| {})
}

/// Builds a disk like `make_disk`. `change` edits the first track.
fn make_changed_disk(
    format: Format,
    ipl: &[u8],
    change: impl Fn(&mut Vec<D88Sector>),
) -> FloppyImage {
    let tracks = (0..160u8)
        .map(|track| {
            let mut sectors: Vec<D88Sector> = (1..=format.sectors)
                .map(|record| D88Sector {
                    cylinder: track / 2,
                    head: track % 2,
                    record,
                    size_code: format.size_code,
                    sector_count: u16::from(format.sectors),
                    mfm_flag: if format.is_fm { 0x40 } else { 0x00 },
                    deleted: 0,
                    status: 0,
                    reserved: [0; 5],
                    data: vec![0xC0 | record; 128 << format.size_code],
                    source_offset: None,
                })
                .collect();
            if track == 0 {
                if let Some(first) = sectors.first_mut() {
                    first.data[..ipl.len()].copy_from_slice(ipl);
                }
                change(&mut sectors);
            }
            Some(sectors)
        })
        .collect();
    FloppyImage::from_d88(D88Disk::from_tracks(
        String::new(),
        false,
        format.media,
        tracks,
    ))
}

/// Builds a disk whose sectors hold zeros.
fn make_blank_disk(format: Format) -> FloppyImage {
    make_changed_disk(format, &[], |sectors| {
        for sector in sectors {
            sector.data.fill(0);
        }
    })
}

/// Creates the machine of a model and evaluates the expression with it.
macro_rules! with_machine {
    ($model:expr, |$machine:ident| $body:expr) => {{
        let mut bus = Pc9801Bus::<NoTrace>::new($model, CpuMode::High, 48_000);
        bus.load_font_rom(machine_98::BUILTIN_FONT_ROM);
        match $model {
            MachineModel::PC9801F => {
                let mut $machine = Pc98Machine::new(machine_98::pc9801f_cpu(), bus);
                $body
            }
            MachineModel::PC9801VM => {
                let mut $machine = Pc98Machine::new(machine_98::pc9801vm_cpu(), bus);
                $body
            }
            MachineModel::PC9801VX => {
                let mut $machine = Pc98Machine::new(machine_98::pc9801vx_cpu(), bus);
                $body
            }
            MachineModel::PC9801RS | MachineModel::PC9801RA => {
                let cpu = cpu::I386::<{ cpu::CPU_MODEL_386_DX }>::new();
                let mut $machine = Pc98Machine::new(cpu, bus);
                $body
            }
            MachineModel::PC9821AS | MachineModel::PC9821AP => {
                let cpu = cpu::I386::<{ cpu::CPU_MODEL_486_DX }>::new();
                let mut $machine = Pc98Machine::new(cpu, bus);
                $body
            }
        }
    }};
}

/// Runs the machine until an IPL starts and returns the elapsed milliseconds.
fn run_until_ipl<C: Pc98RuntimeCpu>(machine: &mut Pc98Machine<C>, name: &str) -> f64 {
    const STEP: u64 = 500;
    const MAX_MILLISECONDS: f64 = 5_000.0;

    let clock = f64::from(machine.bus.cpu_clock_hz());
    let mut cycles = 0;
    loop {
        cycles += machine.run_for(STEP);
        let milliseconds = cycles as f64 * 1_000.0 / clock;
        if matches!(machine.cpu.cs(), IPL_SEGMENT | IPL_SEGMENT_FM) {
            return milliseconds;
        }
        assert!(milliseconds < MAX_MILLISECONDS, "{name}: no IPL starts");
    }
}

#[test]
fn every_model_boots_each_disk_format_from_both_drives() {
    let format = |media, sectors, size_code, is_fm| Format {
        media,
        sectors,
        size_code,
        is_fm,
    };
    let (high, double, single) = (
        D88MediaType::Disk2HD,
        D88MediaType::Disk2DD,
        D88MediaType::Disk2D,
    );
    for (name, format, device_type) in [
        ("2HD, N=3", FORMAT_2HD, 0x90),
        ("2HD, N=2", format(high, 15, 2, false), 0x90),
        ("2HD, N=1", format(high, 26, 1, false), 0x90),
        ("2HD, FM", format(high, 26, 0, true), 0x90),
        ("1.44 MB", format(high, 18, 2, false), 0x30),
        ("2DD, 8 sectors", FORMAT_2DD, 0x70),
        ("2DD, 9 sectors", format(double, 9, 2, false), 0x70),
        ("2DD, N=1", format(double, 16, 1, false), 0x70),
        ("2D", format(single, 16, 1, false), 0x70),
    ] {
        for model in MODELS {
            for drive in 0..2u8 {
                let name = format!("{model:?}, {name}, drive {drive}");
                let device_type = match (model, device_type) {
                    (MachineModel::PC9801F, 0x30) => 0x90,
                    _ => device_type,
                };
                with_machine!(model, |machine| {
                    let disk = make_disk(format, &LOOPING_IPL);
                    machine.bus.insert_floppy(usize::from(drive), disk, None);
                    run_until_ipl(&mut machine, &name);

                    let (segment, bytes) = if format.is_fm {
                        (IPL_SEGMENT_FM, 0x200)
                    } else {
                        (IPL_SEGMENT, 0x400)
                    };
                    assert_eq!(machine.cpu.cs(), segment, "{name}: CS");
                    assert_eq!(machine.cpu.al(), device_type | drive, "{name}: AL");
                    let state = machine.inspection_state();
                    let ram = &state.memory.ram;
                    assert_eq!(ram[0x0584], device_type | drive, "{name}: boot device");
                    let start = usize::from(segment) << 4;
                    assert_eq!(ram[start..start + 2], LOOPING_IPL, "{name}");
                    for offset in 2..bytes {
                        let record = (offset >> (7 + format.size_code)) as u8 + 1;
                        assert_eq!(ram[start + offset], 0xC0 | record, "{name}: {offset:#X}");
                    }
                    assert_eq!(ram[start + bytes], 0x00, "{name}: end of the IPL");

                    let is_high_density = device_type != 0x70;
                    let (equipment, media) = match (model, is_high_density) {
                        (MachineModel::PC9801F, _) => (0x3003, 0x03),
                        (_, true) => (0x0003, 0x03),
                        (_, false) => (0x3000, 0x00),
                    };
                    let equipment_word = super::read_ram_u16(ram, 0x055C);
                    assert_eq!(equipment_word, equipment, "{name}: equipment");
                    assert_eq!(state.fdc_media & 0x03, media, "{name}: interface");
                    if matches!(model, MachineModel::PC9821AS | MachineModel::PC9821AP) {
                        machine.bus.io_write_byte(0x04BE, drive << 5);
                        let access_mode = machine.bus.io_read_byte(0x04BE) & 0x01;
                        let is_1440k = u8::from(device_type == 0x30);
                        assert_eq!(access_mode, is_1440k, "{name}: access mode");
                    }
                });
            }
        }
    }
}

#[test]
fn a_disk_that_does_not_boot_leads_to_the_next_drive() {
    let unformatted = || {
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            Vec::new(),
        ))
    };
    let with_data_error =
        |format| make_changed_disk(format, &LOOPING_IPL, |sectors| sectors[0].status = 0xB0);
    for (name, disk) in [
        ("no disk", None),
        ("blank 2HD", Some(make_blank_disk(FORMAT_2HD))),
        ("blank 2DD", Some(make_blank_disk(FORMAT_2DD))),
        ("unformatted", Some(unformatted())),
        ("2HD, data error", Some(with_data_error(FORMAT_2HD))),
        ("2DD, data error", Some(with_data_error(FORMAT_2DD))),
    ] {
        for model in MODELS {
            let name = format!("{model:?}, {name}");
            with_machine!(model, |machine| {
                if let Some(disk) = disk.clone() {
                    machine.bus.insert_floppy(0, disk, None);
                }
                let disk = make_disk(FORMAT_2HD, &LOOPING_IPL);
                machine.bus.insert_floppy(1, disk, None);
                let milliseconds = run_until_ipl(&mut machine, &name);
                // The read of a defective first sector runs with retries.
                let limit = if name.ends_with("data error") {
                    4_000.0
                } else {
                    3_000.0
                };
                assert!(milliseconds < limit, "{name}: {milliseconds} ms");
                assert_eq!(machine.bus.read_byte(0x0584), 0x91, "{name}");
                let state = machine.inspection_state();
                assert_eq!(state.fdc_media & 0x03, 0x03, "{name}: interface");
            });
        }
    }
}

#[test]
fn a_disk_with_an_incomplete_ipl_area_boots_with_its_first_sector() {
    let short_format = |media, size_code| Format {
        media,
        sectors: 1,
        size_code,
        is_fm: false,
    };
    let second_sector_error = make_changed_disk(FORMAT_2DD, &LOOPING_IPL, |sectors| {
        sectors[1].status = 0xB0;
    });
    let mixed_sizes = make_changed_disk(FORMAT_2DD, &LOOPING_IPL, |sectors| {
        for sector in &mut sectors[1..] {
            sector.size_code = 1;
            sector.data.truncate(256);
        }
    });
    let single = |media, size_code| make_disk(short_format(media, size_code), &LOOPING_IPL);
    for (name, disk, device) in [
        ("one 2HD sector", single(D88MediaType::Disk2HD, 1), 0x90),
        ("one 2DD sector", single(D88MediaType::Disk2DD, 2), 0x70),
        ("2DD, error in sector 2", second_sector_error, 0x70),
        ("2DD, mixed sizes", mixed_sizes, 0x70),
    ] {
        for model in MODELS {
            let name = format!("{model:?}, {name}");
            with_machine!(model, |machine| {
                machine.bus.insert_floppy(0, disk.clone(), None);
                run_until_ipl(&mut machine, &name);
                assert_eq!(machine.bus.read_byte(0x0584), device, "{name}");
                assert_eq!(machine.bus.read_byte(0x1FC00), LOOPING_IPL[0], "{name}");
            });
        }
    }
}

#[test]
fn the_boot_device_setting_selects_the_drives() {
    let hard_disk = |model: MachineModel| -> HddImage {
        if model.has_ide() {
            super::make_halt_boot_ide_hdd()
        } else {
            super::make_halt_boot_hdd()
        }
    };
    let blank = || make_blank_disk(FORMAT_2HD);
    let high = || make_disk(FORMAT_2HD, &LOOPING_IPL);
    let double = || make_disk(FORMAT_2DD, &LOOPING_IPL);
    for (name, setting, disks, device) in [
        (
            "both",
            BootDevice::Auto,
            [Some(high()), Some(double())],
            0x90,
        ),
        (
            "both",
            BootDevice::Fdd1,
            [Some(high()), Some(double())],
            0x90,
        ),
        (
            "both",
            BootDevice::Fdd2,
            [Some(high()), Some(double())],
            0x71,
        ),
        (
            "both",
            BootDevice::Hdd1,
            [Some(high()), Some(double())],
            0x80,
        ),
        (
            "both",
            BootDevice::Dos,
            [Some(high()), Some(double())],
            0x00,
        ),
        ("blank", BootDevice::Auto, [Some(blank()), None], 0x80),
        (
            "blank",
            BootDevice::Fdd1,
            [Some(blank()), Some(high())],
            0x00,
        ),
        ("empty", BootDevice::Auto, [None, None], 0x80),
        ("empty", BootDevice::Fdd1, [None, Some(high())], 0x00),
        ("empty", BootDevice::Fdd2, [Some(high()), None], 0x00),
        ("empty", BootDevice::Hdd2, [Some(high()), None], 0x00),
    ] {
        for model in MODELS {
            let name = format!("{model:?}, {name}, {setting:?}");
            with_machine!(model, |machine| {
                machine.bus.set_boot_device(setting);
                machine.bus.insert_hdd(0, hard_disk(model), None);
                for (drive, disk) in disks.clone().into_iter().enumerate() {
                    if let Some(disk) = disk {
                        machine.bus.insert_floppy(drive, disk, None);
                    }
                }
                if device == 0x00 {
                    let clock = u64::from(machine.bus.cpu_clock_hz());
                    machine.run_for(clock * 3);
                    assert_ne!(machine.cpu.cs(), IPL_SEGMENT, "{name}");
                    let first_drive = machine.bus.read_byte(DOS_DEVICE_TABLE);
                    assert_ne!(first_drive, 0x00, "{name}: DOS device table");
                } else {
                    let milliseconds = run_until_ipl(&mut machine, &name);
                    if name.contains("empty") {
                        assert!(milliseconds < 150.0, "{name}: {milliseconds} ms");
                    }
                    assert_eq!(machine.bus.read_byte(0x0584), device, "{name}");
                }
            });
        }
    }
}

/// IPL that reads one sector of cylinder 0, head 1 from the boot device with a
/// seek and then jumps to itself.
#[rustfmt::skip]
const READING_IPL: &[u8] = &[
    0x31, 0xC0,             // XOR AX, AX
    0x8E, 0xD8,             // MOV DS, AX
    0xA0, 0x84, 0x05,       // MOV AL, [0584h]
    0xB4, 0x56,             // MOV AH, 56h
    0xBB, 0x00, 0x20,       // MOV BX, 2000h
    0x8E, 0xC3,             // MOV ES, BX
    0xBB, 0x00, 0x02,       // MOV BX, 0200h
    0xB9, 0x00, 0x02,       // MOV CX, 0200h
    0xBA, 0x01, 0x01,       // MOV DX, 0101h
    0x31, 0xED,             // XOR BP, BP
    0xCD, 0x1B,             // INT 1Bh
    0xEB, 0xFE,             // JMP $
];

#[test]
fn the_first_read_of_the_ipl_starts_without_a_motor_wait() {
    const READ_DATA: u8 = 0x06;
    const MAX_MILLISECONDS: f64 = 30.0;

    let high = Format {
        size_code: 2,
        sectors: 15,
        ..FORMAT_2HD
    };
    for (name, format) in [("2HD", high), ("2DD", FORMAT_2DD)] {
        for model in MODELS {
            let name = format!("{model:?}, {name}");
            with_machine!(model, |machine| {
                let disk = make_disk(format, READING_IPL);
                machine.bus.insert_floppy(0, disk, None);
                run_until_ipl(&mut machine, &name);
                let clock = f64::from(machine.bus.cpu_clock_hz());
                let step = (clock / 10_000.0) as u64;
                let mut cycles = 0;
                loop {
                    cycles += machine.run_for(step);
                    let milliseconds = cycles as f64 * 1_000.0 / clock;
                    let state = machine.inspection_state();
                    let is_reading = [&state.fdc_1mb, &state.fdc_640k].iter().any(|fdc| {
                        fdc.command_byte & 0x1F == READ_DATA
                            && fdc.params_received == 8
                            && fdc.params[1..3] == [0, 1]
                    });
                    if is_reading || machine.bus.read_byte(0x20000) != 0 {
                        break;
                    }
                    assert!(milliseconds < MAX_MILLISECONDS, "{name}: no read starts");
                }
            });
        }
    }
}

#[test]
fn a_state_from_the_middle_of_the_boot_resumes() {
    for model in MODELS {
        let name = format!("{model:?}");
        with_machine!(model, |machine| {
            let disk = make_disk(FORMAT_2DD, &LOOPING_IPL);
            machine.bus.insert_floppy(0, disk, None);
            let clock = u64::from(machine.bus.cpu_clock_hz());
            let mut snapshots = Vec::new();
            for _ in 0..40 {
                if machine.cpu.cs() == IPL_SEGMENT {
                    break;
                }
                snapshots.push(machine.capture_state().expect("the state is complete"));
                let step = if model.has_1440k_floppy_drives() {
                    clock / 1_000
                } else {
                    clock / 25
                };
                machine.run_for(step);
            }
            assert!(snapshots.len() > 5, "{name}: {}", snapshots.len());
            for (index, snapshot) in snapshots.iter().enumerate() {
                machine.restore_state(snapshot).expect("the state restores");
                run_until_ipl(&mut machine, &name);
                let boot_device = machine.bus.read_byte(0x0584);
                assert_eq!(boot_device, 0x70, "{name}, snapshot {index}");
                assert_eq!(machine.bus.read_byte(0x1FC00), LOOPING_IPL[0], "{name}");
            }
        });
    }
}

/// IPL that waits for a byte at 0000:2000h and jumps to the reset vector.
#[rustfmt::skip]
const WAITING_IPL: &[u8] = &[
    0x31, 0xC0,                   // XOR AX, AX
    0x8E, 0xD8,                   // MOV DS, AX
    0x80, 0x3E, 0x00, 0x20, 0x00, // CMP BYTE [2000h], 0
    0x74, 0xF9,                   // JE $-5
    0xEA, 0x00, 0x00, 0xFF, 0xFF, // JMP FFFF:0000
];

#[test]
fn a_jump_to_the_reset_vector_boots_a_changed_disk() {
    let boots = [
        (FORMAT_2DD, FORMAT_2HD, 0x90),
        (FORMAT_2HD, FORMAT_2DD, 0x70),
    ];
    for (first, second, device) in boots {
        for model in MODELS {
            let name = format!("{model:?} to {device:02X}h");
            with_machine!(model, |machine| {
                let disk = make_disk(first, WAITING_IPL);
                machine.bus.insert_floppy(0, disk, None);
                run_until_ipl(&mut machine, &name);

                // The program took over the vectors and masked all interrupts.
                for vector in [0x08u32, 0x12, 0x13, 0x1B] {
                    for offset in 0..4 {
                        machine.bus.write_byte(vector * 4 + offset, 0x55);
                    }
                }
                machine.bus.io_write_byte(0x02, 0xFF);
                machine.bus.io_write_byte(0x0A, 0xFF);
                let disk = make_disk(second, &LOOPING_IPL);
                machine.bus.insert_floppy(0, disk, None);
                machine.bus.write_byte(0x2000, 1);
                while machine.cpu.cs() == IPL_SEGMENT {
                    machine.run_for(100);
                }
                run_until_ipl(&mut machine, &name);
                assert_eq!(machine.bus.read_byte(0x0584), device, "{name}");
                assert_eq!(machine.bus.read_byte(0x1FC01), LOOPING_IPL[1], "{name}");
            });
        }
    }
}

/// Returns the value of the memory switch at an offset of the text VRAM.
fn memory_switch<C: Pc98RuntimeCpu>(machine: &mut Pc98Machine<C>, offset: u32) -> u8 {
    machine.bus.read_byte(0xA0000 + offset)
}

#[test]
fn a_defect_after_the_first_sector_leaves_a_disk_bootable() {
    let formats = [
        ("2HD", FORMAT_2HD, 0x90),
        (
            "2HD with 512 bytes",
            Format {
                sectors: 15,
                size_code: 2,
                ..FORMAT_2HD
            },
            0x90,
        ),
        (
            "2HD with 256 bytes",
            Format {
                sectors: 26,
                size_code: 1,
                ..FORMAT_2HD
            },
            0x90,
        ),
        ("2HD FM", FORMAT_2HD_FM, 0x90),
        ("1.44 MB", FORMAT_1440K, 0x30),
        ("2DD", FORMAT_2DD, 0x70),
        ("2DD FM", FORMAT_2DD_FM, 0x70),
    ];
    for (format_name, format, device) in formats {
        for status in SECTOR_DEFECTS {
            let disk = make_changed_disk(format, &LOOPING_IPL, |sectors| {
                sectors[1].status = status;
            });
            for model in MODELS {
                if device == 0x30 && model == MachineModel::PC9801F {
                    continue;
                }
                let name = format!("{model:?}, {format_name}, defect {status:02X}h");
                with_machine!(model, |machine| {
                    machine.bus.insert_floppy(0, disk.clone(), None);
                    run_until_ipl(&mut machine, &name);
                    assert_eq!(machine.bus.read_byte(0x0584), device, "{name}");
                    let segment = if format.is_fm {
                        IPL_SEGMENT_FM
                    } else {
                        IPL_SEGMENT
                    };
                    assert_eq!(machine.cpu.cs(), segment, "{name}: segment");
                    let start = u32::from(segment) << 4;
                    for (offset, value) in [(0, LOOPING_IPL[0]), (1, LOOPING_IPL[1]), (127, 0xC1)] {
                        let byte = machine.bus.read_byte(start + offset);
                        assert_eq!(byte, value, "{name}: IPL byte {offset}");
                    }
                });
            }
        }
    }
}

#[test]
fn a_second_copy_of_the_first_sector_boots_on_rotating_drives() {
    for (format_name, format, device) in [
        ("2HD", FORMAT_2HD, 0x90),
        ("2HD FM", FORMAT_2HD_FM, 0x90),
        ("1.44 MB", FORMAT_1440K, 0x30),
        ("2DD", FORMAT_2DD, 0x70),
    ] {
        let disk = make_changed_disk(format, &LOOPING_IPL, |sectors| {
            let mut copy = sectors[0].clone();
            copy.status = 0xB0;
            sectors.insert(0, copy);
            let sector_count = sectors.len() as u16;
            for sector in sectors {
                sector.sector_count = sector_count;
            }
        });
        for model in [
            MachineModel::PC9801F,
            MachineModel::PC9801VM,
            MachineModel::PC9801VX,
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
        ] {
            if device == 0x30 && model == MachineModel::PC9801F {
                continue;
            }
            let name = format!("{model:?}, {format_name}");
            with_machine!(model, |machine| {
                machine.bus.insert_floppy(0, disk.clone(), None);
                run_until_ipl(&mut machine, &name);
                assert_eq!(machine.bus.read_byte(0x0584), device, "{name}");
            });
        }
    }
}

#[test]
fn a_floppy_ipl_of_the_pc9801f_starts_with_the_registers_of_its_bios() {
    for (format, source_index) in [
        (FORMAT_2HD, 0x02D6),
        (FORMAT_2DD, 0x02D6),
        (FORMAT_2HD_FM, 0x02D0),
        (FORMAT_2DD_FM, 0x02D0),
    ] {
        let mut machine = super::create_machine_f();
        let disk = make_disk(format, &LOOPING_IPL);
        machine.bus.insert_floppy(0, disk, None);
        run_until_ipl(&mut machine, "PC9801F");
        machine.run_for(1_000);
        assert_eq!(machine.cpu.si(), source_index, "SI");
        assert_eq!(machine.cpu.di(), 0x0500, "DI");
        assert_eq!(machine.cpu.sp(), 0x00E4, "SP");
    }
}

/// IPL that waits for a byte at 0000:2000h and requests a cold reset.
#[rustfmt::skip]
const COLD_RESET_IPL: &[u8] = &[
    0x31, 0xC0,                   // XOR AX, AX
    0x8E, 0xD8,                   // MOV DS, AX
    0x80, 0x3E, 0x00, 0x20, 0x00, // CMP BYTE [2000h], 0
    0x74, 0xF9,                   // JE $-5
    0xB0, 0x0F,                   // MOV AL, 0Fh
    0xE6, 0x37,                   // OUT 37h, AL
    0xB0, 0x0B,                   // MOV AL, 0Bh
    0xE6, 0x37,                   // OUT 37h, AL
    0xE6, 0xF0,                   // OUT F0h, AL
    0xF4,                         // HLT
];

#[test]
fn the_memory_switches_keep_their_values_over_a_restart() {
    const MEMORY_SWITCH_2: u32 = 0x3FE6;
    const MEMORY_SWITCH_3: u32 = 0x3FEA;

    for (restart, ipl) in [("jump", WAITING_IPL), ("cold reset", COLD_RESET_IPL)] {
        for model in MODELS {
            let name = format!("{model:?}, {restart}");
            with_machine!(model, |machine| {
                machine
                    .bus
                    .insert_floppy(0, make_disk(FORMAT_2HD, ipl), None);
                run_until_ipl(&mut machine, &name);
                assert_eq!(memory_switch(&mut machine, MEMORY_SWITCH_2), 0x05, "{name}");
                assert_eq!(memory_switch(&mut machine, MEMORY_SWITCH_3), 0x04, "{name}");

                machine.bus.io_write_byte(0x68, 0x0D);
                machine.bus.write_byte(0xA0000 + MEMORY_SWITCH_2, 0x55);
                machine.bus.write_byte(0xA0000 + MEMORY_SWITCH_3, 0x02);
                machine.bus.io_write_byte(0x68, 0x0C);
                machine.bus.write_byte(0x2000, 1);
                while machine.cpu.cs() == IPL_SEGMENT {
                    machine.run_for(100);
                }
                // The first instructions of the BIOS find the byte in the memory.
                machine.bus.write_byte(0x2000, 0);
                run_until_ipl(&mut machine, &name);
                assert_eq!(memory_switch(&mut machine, MEMORY_SWITCH_2), 0x55, "{name}");
                assert_eq!(memory_switch(&mut machine, MEMORY_SWITCH_3), 0x02, "{name}");
                let memory_size = machine.bus.read_byte(0x0501) & 0x07;
                assert_eq!(memory_size, 0x02, "{name}: memory size");
            });
        }
    }
}

/// IPL that sets 640x480 with 31 kHz and the pages 1, then waits for a byte at
/// 0000:2000h and jumps to the reset vector. The second start keeps the mode of
/// the BIOS.
#[rustfmt::skip]
const VIDEO_MODE_IPL: &[u8] = &[
    0x31, 0xC0,                   // XOR AX, AX
    0x8E, 0xD8,                   // MOV DS, AX
    0x80, 0x3E, 0x02, 0x20, 0x01, // CMP BYTE [2002h], 1
    0x74, 0xFE,                   // JE $
    0xB8, 0x0C, 0x30,             // MOV AX, 300Ch
    0xBB, 0x00, 0x32,             // MOV BX, 3200h
    0xCD, 0x18,                   // INT 18h
    0xB0, 0x01,                   // MOV AL, 1
    0xE6, 0xA4,                   // OUT A4h, AL
    0xE6, 0xA6,                   // OUT A6h, AL
    0xC6, 0x06, 0x02, 0x20, 0x01, // MOV BYTE [2002h], 1
    0x80, 0x3E, 0x00, 0x20, 0x00, // CMP BYTE [2000h], 0
    0x74, 0xF9,                   // JE $-5
    0xEA, 0x00, 0x00, 0xFF, 0xFF, // JMP FFFF:0000
];

/// Enables the EGC and writes its registers at 04A0h-04AEh.
fn write_egc_registers(bus: &mut Pc9801Bus) {
    for (port, value) in [(0x6A, 0x07), (0x6A, 0x05), (0x7C, 0x80)] {
        bus.io_write_byte(port, value);
    }
    for (port, value) in [
        (0x04A0, 0xFFF5),
        (0x04A2, 0x00FF),
        (0x04A4, 0x28F0),
        (0x04A6, 0x0003),
        (0x04A8, 0x0F0F),
        (0x04AA, 0x0005),
        (0x04AC, 0x1023),
        (0x04AE, 0x0123),
    ] {
        bus.io_write_word(port, value);
    }
}

#[test]
fn a_restart_sets_the_display_and_the_beep_to_the_state_of_a_power_on() {
    for model in MODELS {
        let name = format!("{model:?}");
        with_machine!(model, |machine| {
            let before = machine.inspection_state();
            let disk = make_disk(FORMAT_2HD, VIDEO_MODE_IPL);
            machine.bus.insert_floppy(0, disk, None);
            run_until_ipl(&mut machine, &name);
            while machine.bus.read_byte(0x2002) == 0 {
                machine.run_for(100);
            }
            let has_31khz = machine.inspection_state().display_control.crt_31khz_enabled;
            assert_eq!(has_31khz, model.has_31khz_display(), "{name}: 31 kHz mode");
            for port_value in [0x34, 0x12] {
                machine.bus.io_write_byte(0x73, port_value);
            }
            machine.bus.write_byte(0x0002_5000, 0x5A);
            machine.bus.io_write_byte(0x0461, 0x0A);
            write_egc_registers(&mut machine.bus);
            let has_egc = machine.inspection_state().egc != before.egc;
            assert_eq!(has_egc, model.has_egc(), "{name}: written EGC registers");

            machine.bus.write_byte(0x2000, 1);
            while machine.cpu.cs() == IPL_SEGMENT {
                machine.run_for(100);
            }
            machine.bus.write_byte(0x2000, 0);
            run_until_ipl(&mut machine, &name);
            let after = machine.inspection_state();

            for (gdc, before, after) in [
                ("text GDC", &before.gdc_master, &after.gdc_master),
                ("graphics GDC", &before.gdc_slave, &after.gdc_slave),
            ] {
                assert_eq!(after.al, before.al, "{name}: lines of the {gdc}");
                assert_eq!(after.aw, before.aw, "{name}: words of the {gdc}");
                assert_eq!(after.vfp, before.vfp, "{name}: front porch of the {gdc}");
                assert_eq!(after.vbp, before.vbp, "{name}: back porch of the {gdc}");
                assert_eq!(after.pitch, before.pitch, "{name}: pitch of the {gdc}");
            }
            let display = &after.display_control;
            assert!(!display.crt_31khz_enabled, "{name}: 31 kHz mode");
            assert_eq!(display.display_page, 0, "{name}: display page");
            assert_eq!(display.access_page, 0, "{name}: access page");
            assert_eq!(after.ram_window, before.ram_window, "{name}: RAM window");
            assert_eq!(
                after.pit.channels[1].value, before.pit.channels[1].value,
                "{name}: beep count"
            );
            assert_eq!(
                after.memory.ram[0x0459], before.memory.ram[0x0459],
                "{name}: CRT status"
            );
            assert_eq!(after.egc, before.egc, "{name}: EGC registers");
            assert_eq!(after.memory.ram[0x2_5000], 0x5A, "{name}: main memory");
        });
    }
}
