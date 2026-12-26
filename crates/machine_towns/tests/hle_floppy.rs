//! Integration tests of the floppy functions of the disk BIOS and of the IPL
//! load from a floppy. The CPU runs the script interpreter of the HLE system
//! ROM.

#[path = "common/harness.rs"]
mod harness;

use common::{Bus, Cpu, Machine, MediaBacking, MediaImage};
use cpu::{CPU_MODEL_386_DX, CPU_MODEL_386_SX, CPU_MODEL_486_DX};
use device::floppy::{D88Disk, D88MediaType, D88Sector, FloppyImage};
use harness::{linear_pc, load_code, machine_hle_of, real_mode_state};
use machine_towns::{TownsBootDevice, TownsMachine, TownsModel};

/// Segment of the test code.
const CODE_SEGMENT: u16 = 0x1000;
/// Linear address of the test code.
const CODE: u32 = 0x1_0000;
/// Linear address of the register double words and the flags that the test code
/// stores after the call.
const RESULT: u32 = 0x1_0800;
/// Linear address of the byte that the test code sets at its end.
const RETURNED: u32 = 0x1_0840;
/// Linear address of the word that counts the timer interrupts.
const TICKS: u32 = 0x1_0850;
/// Linear address of the byte that the IRQ 6 handler sets.
const FLOPPY_INTERRUPTED: u32 = 0x1_0852;
/// Linear address of the sector buffer.
const BUFFER: u32 = 0x3_0000;
/// Stack pointer of the test code in segment 2000h.
const STACK_POINTER: u16 = 0x1000;
/// Linear address of the stack pointer of the test code.
const STACK: u32 = 0x2_1000;
/// Bytes below the far return address that a call writes at most: the near
/// return address of the stub and its AX and DX.
const CALL_STACK_BYTES: u32 = 6;

/// Physical address of the IPL.
const IPL_ADDRESS: u32 = 0xB_0000;
/// Milliseconds between two timer interrupts.
const TICK_MILLISECONDS: u64 = 10;

/// FLAGS image with a clear interrupt flag.
const FLAGS_INTERRUPTS_DISABLED: u16 = 0x0002;
/// FLAGS image with a set interrupt flag.
const FLAGS_INTERRUPTS_ENABLED: u16 = 0x0202;

/// Linear address of the task state segment of the V86 test.
const TASK_STATE: u32 = 0x0_4000;
/// Bytes of the task state segment ahead of its I/O permission bitmap.
const TASK_STATE_BYTES: u32 = 0x68;
/// Limit of the task state segment with a bitmap for all ports.
const TASK_STATE_LIMIT: u32 = 0x2068;
/// Access rights of a busy 32-bit task state segment.
const TASK_STATE_RIGHTS: u8 = 0x8B;
/// EFLAGS bit of the V86 mode.
const EFLAGS_VIRTUAL_MODE: u32 = 0x0002_0000;
/// FLAGS bits of the I/O privilege level 3.
const FLAGS_IO_PRIVILEGE_LEVEL_3: u16 = 0x3000;

/// Linear address of the GDT of the V86 monitor.
const MONITOR_GDT: u32 = 0x0_6800;
/// GDT of the V86 monitor: the null descriptor, flat 32-bit code and flat data.
const MONITOR_GDT_ENTRIES: [u64; 3] = [0, 0x00CF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF];
/// Selector of the code segment of the V86 monitor.
const MONITOR_CODE_SELECTOR: u16 = 0x08;
/// Selector of the data segment of the V86 monitor.
const MONITOR_DATA_SELECTOR: u16 = 0x10;
/// Linear address of the IDT of the V86 monitor.
const MONITOR_IDT: u32 = 0x0_6900;
/// Vector of the general protection exception.
const GENERAL_PROTECTION: u32 = 13;
/// Limit of the IDT of the V86 monitor.
const MONITOR_IDT_LIMIT: u16 = 0x006F;
/// Type of a present 32-bit interrupt gate.
const INTERRUPT_GATE: u16 = 0x8E00;
/// Linear address of the general protection handler of the V86 monitor.
const MONITOR_HANDLER: u32 = 0x0_7000;
/// Linear address of the virtual interrupt flag of the V86 monitor.
const VIRTUAL_INTERRUPT_FLAG: u32 = 0x0_7100;
/// Initial stack pointer of the V86 monitor.
const MONITOR_STACK: u32 = 0x0_7800;

/// General protection handler of a V86 monitor. It emulates CLI, STI, PUSHF and
/// POPF with the virtual interrupt flag and halts on any other instruction.
#[rustfmt::skip]
const MONITOR_HANDLER_CODE: [u8; 144] = [
    0x60, // gp: PUSHAD
    0x66, 0xB8, 0x10, 0x00, // MOV ax, 0x10
    0x8E, 0xD8, // MOV ds, ax
    0x0F, 0xB7, 0x5C, 0x24, 0x28, // MOVZX ebx, word [esp+40]
    0xC1, 0xE3, 0x04, // SHL ebx, 4
    0x03, 0x5C, 0x24, 0x24, // ADD ebx, [esp+36]
    0x8A, 0x0B, // MOV cl, [ebx]
    0x0F, 0xB7, 0x54, 0x24, 0x34, // MOVZX edx, word [esp+52]
    0xC1, 0xE2, 0x04, // SHL edx, 4
    0x80, 0xF9, 0x9C, // CMP cl, 0x9C
    0x74, 0x15, // JE pushf_handler
    0x80, 0xF9, 0x9D, // CMP cl, 0x9D
    0x74, 0x33, // JE popf_handler
    0x80, 0xE9, 0xFA, // SUB cl, 0xFA
    0x80, 0xF9, 0x01, // CMP cl, 1
    0x77, 0x5D, // JA stop
    0x88, 0x0D, 0x00, 0x71, 0x00, 0x00, // MOV [0x7100], cl
    0xEB, 0x4B, // JMP next
    0x66, 0x83, 0x6C, 0x24, 0x30, 0x02, // pushf_handler: SUB word [esp+48], 2
    0x0F, 0xB7, 0x74, 0x24, 0x30, // MOVZX esi, word [esp+48]
    0x66, 0x8B, 0x44, 0x24, 0x2C, // MOV ax, [esp+44]
    0x80, 0xE4, 0xFD, // AND ah, 0xFD
    0x8A, 0x0D, 0x00, 0x71, 0x00, 0x00, // MOV cl, [0x7100]
    0xD0, 0xE1, // SHL cl, 1
    0x08, 0xCC, // OR ah, cl
    0x66, 0x89, 0x04, 0x32, // MOV [edx+esi], ax
    0xEB, 0x28, // JMP next
    0x0F, 0xB7, 0x74, 0x24, 0x30, // popf_handler: MOVZX esi, word [esp+48]
    0x66, 0x83, 0x44, 0x24, 0x30, 0x02, // ADD word [esp+48], 2
    0x66, 0x8B, 0x04, 0x32, // MOV ax, [edx+esi]
    0x88, 0xE1, // MOV cl, ah
    0xD0, 0xE9, // SHR cl, 1
    0x80, 0xE1, 0x01, // AND cl, 1
    0x88, 0x0D, 0x00, 0x71, 0x00, 0x00, // MOV [0x7100], cl
    0x66, 0x25, 0xD5, 0x0C, // AND ax, 0x0CD5
    0x80, 0xCC, 0x02, // OR ah, 0x02
    0x66, 0x89, 0x44, 0x24, 0x2C, // MOV [esp+44], ax
    0x66, 0xFF, 0x44, 0x24, 0x24, // next: INC word [esp+36]
    0x61, // POPAD
    0x83, 0xC4, 0x04, // ADD esp, 4
    0xCF, // IRETD
    0xFA, // stop: CLI
    0xF4, // HLT
    0xEB, 0xFC, // JMP stop
];

/// Registers of the caller: EAX, ECX, EDX, EBX, EBP, ESI and EDI in the order of
/// their register numbers without ESP.
type Registers = [u32; 7];

/// Layout of a disk.
#[derive(Clone, Copy)]
struct DiskFormat {
    media_type: D88MediaType,
    sectors: u8,
    size_code: u8,
}

impl DiskFormat {
    /// Returns the bytes of a sector.
    const fn sector_bytes(&self) -> usize {
        128 << self.size_code
    }

    /// Builds a disk image file with four cylinders. The first sector begins with
    /// `prefix`. The other bytes of a sector hold [`fill`].
    fn image(&self, prefix: &[u8]) -> Vec<u8> {
        let track = |cylinder: u8, head: u8| {
            (1..=self.sectors)
                .map(|record| D88Sector {
                    cylinder,
                    head,
                    record,
                    size_code: self.size_code,
                    sector_count: u16::from(self.sectors),
                    mfm_flag: 0x00,
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0; 5],
                    data: vec![fill(cylinder, head, record); self.sector_bytes()],
                    source_offset: None,
                })
                .collect::<Vec<_>>()
        };
        let mut tracks: Vec<_> = (0..8)
            .map(|index| Some(track(index / 2, index % 2)))
            .collect();
        if let Some(Some(first)) = tracks.first_mut() {
            first[0].data[..prefix.len()].copy_from_slice(prefix);
        }
        self.image_of(tracks)
    }

    /// Builds a disk image file of the given tracks.
    fn image_of(&self, tracks: Vec<Option<Vec<D88Sector>>>) -> Vec<u8> {
        let disk = D88Disk::from_tracks(String::new(), false, self.media_type, tracks);
        FloppyImage::from_d88(disk).to_bytes()
    }
}

/// 1.23 MB format.
const FORMAT_2HD: DiskFormat = DiskFormat {
    media_type: D88MediaType::Disk2HD,
    sectors: 8,
    size_code: 3,
};

/// 720 KB format.
const FORMAT_2DD: DiskFormat = DiskFormat {
    media_type: D88MediaType::Disk2DD,
    sectors: 9,
    size_code: 2,
};

/// 1.44 MB format.
const FORMAT_HIGH_CAPACITY: DiskFormat = DiskFormat {
    media_type: D88MediaType::Disk2HD,
    sectors: 18,
    size_code: 2,
};

/// Returns the data byte of a sector.
const fn fill(cylinder: u8, head: u8, record: u8) -> u8 {
    0x80 | cylinder << 5 ^ head << 6 ^ record
}

/// Mounts a disk image.
fn insert<const CPU_MODEL: u8>(
    machine: &mut TownsMachine<CPU_MODEL>,
    drive: usize,
    bytes: Vec<u8>,
) {
    let image = MediaImage {
        name: "test.d88",
        bytes: &bytes,
    };
    machine
        .insert_floppy(drive, image, MediaBacking::Ram)
        .expect("floppy image");
}

/// Returns the machine cycles of a time.
fn cycles<const CPU_MODEL: u8>(machine: &TownsMachine<CPU_MODEL>, milliseconds: u64) -> u64 {
    machine.cpu_clock_hz() as u64 * milliseconds / 1_000
}

/// Runs the machine in steps of 10 us until `done` or for `limit` milliseconds.
/// Returns the milliseconds that passed.
fn run_until<const CPU_MODEL: u8>(
    machine: &mut TownsMachine<CPU_MODEL>,
    limit: u64,
    done: impl Fn(&mut TownsMachine<CPU_MODEL>) -> bool,
) -> u64 {
    let start = machine.bus.current_cycle();
    let end = start + cycles(machine, limit);
    let step = machine.cpu_clock_hz() as u64 / 100_000;
    while !done(machine) {
        assert!(machine.bus.current_cycle() < end, "the limit passed");
        machine.run_for(step);
    }
    (machine.bus.current_cycle() - start) * 1_000 / machine.cpu_clock_hz() as u64
}

/// Reads a little-endian word.
fn read_word(bus: &mut impl Bus, address: u32) -> u16 {
    u16::from_le_bytes([bus.read_byte(address), bus.read_byte(address + 1)])
}

/// Builds code that loads the registers, enables the interrupts of `flags`,
/// calls the disk BIOS with DS=3000h and ES=4444h and stores the registers, the
/// segments and the flags.
fn call_code(registers: Registers, flags: u16) -> Vec<u8> {
    let mut code = vec![
        0xB8,
        0x00,
        0x30,
        0x8E,
        0xD8, // MOV AX, 3000h; MOV DS, AX
        0xB8,
        0x44,
        0x44,
        0x8E,
        0xC0, // MOV AX, 4444h; MOV ES, AX
        0x68,
        flags as u8,
        (flags >> 8) as u8, // PUSH flags
        0x9D,               // POPF
    ];
    // The opcodes of MOV r32, imm32 and the ModRM bytes of MOV [disp16], r32.
    const REGISTER_CODES: [(u8, u8); 7] = [
        (0xB8, 0x06),
        (0xB9, 0x0E),
        (0xBA, 0x16),
        (0xBB, 0x1E),
        (0xBD, 0x2E),
        (0xBE, 0x36),
        (0xBF, 0x3E),
    ];
    for ((opcode, _), value) in REGISTER_CODES.into_iter().zip(registers) {
        code.extend([0x66, opcode]);
        code.extend(value.to_le_bytes());
    }
    code.extend([0x9A, 0x14, 0x00, 0xFB, 0xFF]); // CALL FFFB:0014
    let mut offset = 0x0800_u16;
    for (_, modrm) in REGISTER_CODES {
        code.extend([0x2E, 0x66, 0x89, modrm, offset as u8, (offset >> 8) as u8]);
        offset += 4;
    }
    code.extend([0x2E, 0x8C, 0x1E, 0x1C, 0x08]); // MOV CS:[081Ch], DS
    code.extend([0x2E, 0x8C, 0x06, 0x1E, 0x08]); // MOV CS:[081Eh], ES
    code.extend([0x2E, 0x8C, 0x16, 0x20, 0x08]); // MOV CS:[0820h], SS
    code.extend([0x2E, 0x89, 0x26, 0x22, 0x08]); // MOV CS:[0822h], SP
    code.push(0x9C); // PUSHF
    code.extend([0x2E, 0x8F, 0x06, 0x24, 0x08]); // POP WORD CS:[0824h]
    code.extend([0x2E, 0xC6, 0x06, 0x40, 0x08, 0x01]); // MOV BYTE CS:[0840h], 1
    code.extend([0xEB, 0xFE]); // JMP $
    code
}

/// Loads the test code and enters it in real mode.
fn enter_code<const CPU_MODEL: u8>(machine: &mut TownsMachine<CPU_MODEL>, code: &[u8]) {
    load_code(&mut machine.bus, CODE, code);
    machine.bus.write_byte(RETURNED, 0);
    for offset in 0..0x40 {
        machine.bus.write_byte(STACK - 0x40 + offset, 0xEE);
    }
    machine.cpu.state = real_mode_state(CODE, 0, 0x2_0000, STACK_POINTER);
}

/// Returns whether the test code ended.
fn returned<const CPU_MODEL: u8>(machine: &mut TownsMachine<CPU_MODEL>) -> bool {
    machine.bus.read_byte(RETURNED) != 0
}

/// Points the timer interrupt at a handler that counts and the IRQ 6 at a
/// handler that leaves a mark. Runs the timer with [`TICK_MILLISECONDS`].
fn install_interrupt_handlers(bus: &mut impl Bus) {
    let counter = [
        0x50, // PUSH AX
        0x2E, 0xFF, 0x06, 0x50, 0x08, // INC WORD CS:[0850h]
        0xB0, 0x81, 0xE6, 0x60, // MOV AL, 81h; OUT 60h, AL
        0xB0, 0x20, 0xE6, 0x00, // MOV AL, 20h; OUT 00h, AL
        0x58, 0xCF, // POP AX; IRET
    ];
    let marker = [
        0x2E, 0xC6, 0x06, 0x52, 0x08, 0x01, // MOV BYTE CS:[0852h], 1
        0xCF, // IRET
    ];
    for (vector, offset, handler) in [
        (0x40_u32, 0x0600_u16, &counter[..]),
        (0x46, 0x0640, &marker),
    ] {
        load_code(bus, CODE + u32::from(offset), handler);
        load_code(bus, vector * 4, &offset.to_le_bytes());
        load_code(bus, vector * 4 + 2, &CODE_SEGMENT.to_le_bytes());
    }
    for (port, value) in [
        (0x0000, 0x19),
        (0x0002, 0x40),
        (0x0002, 0x80),
        (0x0002, 0x1D),
        (0x0002, 0xBE),
        (0x0010, 0x19),
        (0x0012, 0x48),
        (0x0012, 0x87),
        (0x0012, 0x09),
        (0x0012, 0xFF),
        (0x0046, 0x36),
        (0x0040, 0x00),
        (0x0040, 0x0C),
        (0x0060, 0x81),
    ] {
        bus.io_write_byte(port, value);
    }
}

/// Registers of a read of `count` sectors from cylinder 1, head 0, sector 2 of
/// drive 0 to 3000:0000.
const fn read_registers(count: u16) -> Registers {
    [
        0x1111_0520,
        0x2222_0001,
        0x3333_0002,
        0x4444_0000 | count as u32,
        0x5555_BBBB,
        0x6666_5151,
        0x7777_0000,
    ]
}

/// Asserts that a read with [`read_registers`] ended with success and kept the
/// registers of the caller.
fn assert_read(machine: &mut TownsMachine<{ CPU_MODEL_486_DX }>, count: u16, interrupts: bool) {
    let mut expected = read_registers(count);
    expected[0] = 0x1111_0020;
    expected[3] = 0x4444_0000;
    let bus = &mut machine.bus;
    let results: Vec<u32> = (0..7)
        .map(|index| {
            let address = RESULT + index * 4;
            u32::from(read_word(bus, address)) | u32::from(read_word(bus, address + 2)) << 16
        })
        .collect();
    assert_eq!(results, expected);
    assert_eq!(read_word(bus, RESULT + 0x1C), 0x3000);
    assert_eq!(read_word(bus, RESULT + 0x1E), 0x4444);
    assert_eq!(read_word(bus, RESULT + 0x20), 0x2000);
    assert_eq!(read_word(bus, RESULT + 0x22), STACK_POINTER);
    let flags = read_word(bus, RESULT + 0x24);
    assert_eq!(flags & 0x0001, 0);
    assert_eq!(flags & 0x0200 != 0, interrupts);
    let length = FORMAT_2HD.sector_bytes() as u32;
    for sector in 0..u32::from(count) {
        let expected = fill(1, 0, 2 + sector as u8);
        assert_eq!(bus.read_byte(BUFFER + sector * length), expected);
        assert_eq!(bus.read_byte(BUFFER + (sector + 1) * length - 1), expected);
    }
}

/// Builds an FM Towns II MX with the 2HD disk in drive 0.
fn machine_with_disk() -> TownsMachine<{ CPU_MODEL_486_DX }> {
    let mut machine = machine_hle_of(TownsModel::FmTownsIIMx);
    insert(&mut machine, 0, FORMAT_2HD.image(&[]));
    machine
}

/// Boots a disk whose IPL halts. Returns the milliseconds from the power on to
/// the halt.
fn boot<const CPU_MODEL: u8>(model: TownsModel, format: &DiskFormat) -> u64 {
    let mut machine = machine_hle_of::<CPU_MODEL>(model);
    insert(&mut machine, 0, format.image(b"IPL4\xF4"));
    machine.set_boot_device(TownsBootDevice::Floppy);
    run_until(&mut machine, 5_000, |machine| machine.cpu.halted());
    assert_eq!(machine.cpu.cs(), 0xB000);
    assert_eq!(machine.cpu.ip(), 0x0005);
    assert_eq!(machine.cpu.ebx(), 0x0000_0002);
    assert_eq!(machine.cpu.sp(), 0x0574);
    let last = IPL_ADDRESS + 4 * format.sector_bytes() as u32 - 1;
    assert_eq!(machine.bus.read_byte(last), fill(0, 0, 4));
    machine.bus.current_cycle() * 1_000 / machine.cpu_clock_hz() as u64
}

#[test]
fn each_model_boots_its_formats() {
    for (format, limit) in [(FORMAT_2HD, 1_500), (FORMAT_2DD, 2_500)] {
        for time in [
            boot::<{ CPU_MODEL_386_SX }>(TownsModel::FmTowns, &format),
            boot::<{ CPU_MODEL_386_DX }>(TownsModel::FmTownsIICx, &format),
            boot::<{ CPU_MODEL_486_DX }>(TownsModel::FmTownsIIMx, &format),
        ] {
            assert!(time < limit, "{time} ms");
        }
    }
    let time = boot::<{ CPU_MODEL_486_DX }>(TownsModel::FmTownsIIMx, &FORMAT_HIGH_CAPACITY);
    assert!(time < 3_000, "{time} ms");
}

#[test]
fn the_boot_search_passes_empty_drives_and_disks_without_an_ipl() {
    let mut machine = machine_hle_of::<{ CPU_MODEL_486_DX }>(TownsModel::FmTownsIIMx);
    insert(&mut machine, 1, FORMAT_2HD.image_of(vec![None]));
    insert(&mut machine, 2, FORMAT_2HD.image(&[]));
    insert(&mut machine, 3, FORMAT_2DD.image(b"\xEB\x05\x90IPL4\xF4"));
    run_until(&mut machine, 15_000, |machine| machine.cpu.halted());
    assert_eq!(machine.cpu.cs(), 0xB000);
    assert_eq!(machine.cpu.ip(), 0x0008);
    assert_eq!(machine.cpu.ebx(), 0x0000_0302);
}

#[test]
fn a_call_keeps_the_registers_and_the_clear_interrupt_flag_of_the_caller() {
    let mut machine = machine_with_disk();
    install_interrupt_handlers(&mut machine.bus);
    let code = call_code(read_registers(3), FLAGS_INTERRUPTS_DISABLED);
    enter_code(&mut machine, &code);
    run_until(&mut machine, 2_000, returned);
    assert_read(&mut machine, 3, false);
    assert_eq!(read_word(&mut machine.bus, TICKS), 0);
    // The far return address of the caller lies above the bytes of the call.
    let used = STACK - 4 - CALL_STACK_BYTES;
    for address in STACK - 0x40..used {
        assert_eq!(machine.bus.read_byte(address), 0xEE);
    }
    let saved_stack_pointer = u16::from_le_bytes([
        machine.bus.io_read_byte(0x31A0),
        machine.bus.io_read_byte(0x31A2),
    ]);
    assert_eq!(saved_stack_pointer, STACK_POINTER - 8);
}

#[test]
fn the_interrupts_of_the_caller_run_during_a_call() {
    let mut machine = machine_with_disk();
    install_interrupt_handlers(&mut machine.bus);
    let code = call_code(read_registers(3), FLAGS_INTERRUPTS_ENABLED);
    enter_code(&mut machine, &code);
    let time = run_until(&mut machine, 2_000, returned);
    assert_read(&mut machine, 3, true);
    let ticks = u64::from(read_word(&mut machine.bus, TICKS));
    assert!(
        ticks.abs_diff(time / TICK_MILLISECONDS) <= 1,
        "{ticks} in {time} ms"
    );
    assert_eq!(machine.bus.read_byte(FLOPPY_INTERRUPTED), 0);
}

/// Switches the test code to the V86 mode with the EFLAGS bits `flags`. The task
/// state segment permits all ports.
fn enter_v86_mode(machine: &mut TownsMachine<{ CPU_MODEL_486_DX }>, flags: u16) {
    let bus = &mut machine.bus;
    for offset in 0..=TASK_STATE_LIMIT {
        bus.write_byte(TASK_STATE + offset, 0);
    }
    load_code(
        bus,
        TASK_STATE + TASK_STATE_BYTES - 2,
        &(TASK_STATE_BYTES as u16).to_le_bytes(),
    );
    load_code(bus, TASK_STATE + 4, &MONITOR_STACK.to_le_bytes());
    load_code(bus, TASK_STATE + 8, &MONITOR_DATA_SELECTOR.to_le_bytes());
    let state = &mut machine.cpu.state;
    state.cr0 |= 1;
    state.set_eflags(EFLAGS_VIRTUAL_MODE | u32::from(flags));
    state.stored_cpl = 3;
    state.tr_base = TASK_STATE;
    state.tr_limit = TASK_STATE_LIMIT;
    state.tr_rights = TASK_STATE_RIGHTS;
}

/// Installs the V86 monitor with a set virtual interrupt flag. All hardware
/// interrupts are masked.
fn install_v86_monitor(machine: &mut TownsMachine<{ CPU_MODEL_486_DX }>) {
    let bus = &mut machine.bus;
    for (address, entry) in (MONITOR_GDT..).step_by(8).zip(MONITOR_GDT_ENTRIES) {
        load_code(bus, address, &entry.to_le_bytes());
    }
    let gate = [
        MONITOR_HANDLER as u16,
        MONITOR_CODE_SELECTOR,
        INTERRUPT_GATE,
        (MONITOR_HANDLER >> 16) as u16,
    ];
    for (address, word) in (MONITOR_IDT + GENERAL_PROTECTION * 8..)
        .step_by(2)
        .zip(gate)
    {
        load_code(bus, address, &word.to_le_bytes());
    }
    load_code(bus, MONITOR_HANDLER, &MONITOR_HANDLER_CODE);
    bus.io_write_byte(0x0002, 0xFF);
    bus.io_write_byte(0x0012, 0xFF);
    bus.write_byte(VIRTUAL_INTERRUPT_FLAG, 1);
    let state = &mut machine.cpu.state;
    state.gdt_base = MONITOR_GDT;
    state.gdt_limit = 0x0017;
    state.idt_base = MONITOR_IDT;
    state.idt_limit = MONITOR_IDT_LIMIT;
}

#[test]
fn a_call_runs_in_v86_mode() {
    let mut machine = machine_with_disk();
    let flags = FLAGS_INTERRUPTS_DISABLED | FLAGS_IO_PRIVILEGE_LEVEL_3;
    let code = call_code(read_registers(2), flags);
    enter_code(&mut machine, &code);
    enter_v86_mode(&mut machine, flags);
    run_until(&mut machine, 2_000, returned);
    assert_read(&mut machine, 2, false);
    assert_ne!(machine.cpu.state.eflags() & EFLAGS_VIRTUAL_MODE, 0);
}

#[test]
fn a_call_keeps_the_virtual_interrupt_flag_of_a_v86_monitor() {
    for (flags, enabled) in [
        (FLAGS_INTERRUPTS_DISABLED, false),
        (FLAGS_INTERRUPTS_ENABLED, true),
    ] {
        let mut machine = machine_with_disk();
        let code = call_code(read_registers(2), flags);
        enter_code(&mut machine, &code);
        install_v86_monitor(&mut machine);
        enter_v86_mode(&mut machine, FLAGS_INTERRUPTS_ENABLED);
        run_until(&mut machine, 2_000, returned);
        assert_read(&mut machine, 2, enabled);
        let virtual_flag = machine.bus.read_byte(VIRTUAL_INTERRUPT_FLAG);
        assert_eq!(virtual_flag != 0, enabled);
    }
}

#[test]
fn a_restored_state_continues_a_call() {
    let mut machine = machine_with_disk();
    let code = call_code(read_registers(3), FLAGS_INTERRUPTS_DISABLED);
    enter_code(&mut machine, &code);
    let step = cycles(&machine, 75);
    let mut saved_states = 0;
    loop {
        machine.run_for(step);
        if returned(&mut machine) {
            break;
        }
        saved_states += 1;
        assert!((0xF_C000..0x10_0000).contains(&linear_pc(&machine)));
        let saved = machine.capture_state().expect("capture");
        run_until(&mut machine, 2_000, returned);
        assert_read(&mut machine, 3, false);
        let expected = machine.capture_state().expect("capture");
        machine.restore_state(&saved).expect("restore");
        run_until(&mut machine, 2_000, returned);
        assert_eq!(
            expected.payload(),
            machine.capture_state().expect("capture").payload()
        );
        machine.restore_state(&saved).expect("restore");
    }
    assert!(saved_states > 7, "{saved_states} saved states");
}
