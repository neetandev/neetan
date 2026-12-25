use common::Bus;

use crate::harness;

const IOSYS_BASE: u32 = 0x0600;
const BDA_BOOT_DEVICE: u32 = 0x0584;
const AUTOEXEC_LINES: &[u8] = b"@ECHO OFF\r\n";

fn assert_boot_and_current_drive_are_a(machine: &mut machine_98::Pc9801Ra) {
    let sysvars = harness::get_sysvars_address(machine);
    let boot_drive = harness::read_byte(&machine.bus, sysvars + 0x43);
    assert_eq!(
        boot_drive, 1,
        "Boot drive should be 1 (A:), got {}",
        boot_drive
    );

    let code: &[u8] = &[
        0xB4, 0x19, // MOV AH, 19h
        0xCD, 0x21, // INT 21h
        0xA2, 0x00, 0x01, // MOV [0100h], AL
        0xFA, // CLI
        0xF4, // HLT
    ];
    harness::inject_and_run(machine, code);
    let current_drive = harness::result_byte(&machine.bus, 0);
    assert_eq!(
        current_drive, 0,
        "Current drive should be 0 (A:), got {}",
        current_drive
    );
}

#[test]
fn hdd_gets_lower_drive_letters_when_present() {
    let mut machine = harness::create_hle_machine();

    // Set BDA DISK_EQUIP: bit 0 = 1MB FDD unit 0, bit 8 = HDD unit 0.
    machine.bus.write_byte(0x055C, 0x01);
    machine.bus.write_byte(0x055D, 0x01);

    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(1_000_000);
        if harness::hle_prompt_visible(&machine.bus) {
            break;
        }
        assert!(total_cycles < 500_000_000, "HLE DOS did not show prompt");
    }

    // PC-98 convention: HDD gets A:, FDD skips B: and starts at C:.
    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x80,
        "Drive A: should be HDD (0x80) when HDDs are present, got {:#04X}",
        drive_a_daua
    );

    let drive_b_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 1);
    assert_eq!(
        drive_b_daua, 0x00,
        "Drive B: should be empty (0x00) -- reserved gap, got {:#04X}",
        drive_b_daua
    );

    let drive_c_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 2);
    assert_eq!(
        drive_c_daua, 0x90,
        "Drive C: should be FDD (0x90) -- secondary type starts at C:, got {:#04X}",
        drive_c_daua
    );
}

#[test]
fn floppy_gets_lower_drive_letters_without_hdd() {
    let mut machine = harness::create_hle_machine();

    // Set BDA DISK_EQUIP: bit 0 = 1MB FDD unit 0, no HDDs.
    machine.bus.write_byte(0x055C, 0x01);
    machine.bus.write_byte(0x055D, 0x00);

    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(1_000_000);
        if harness::hle_prompt_visible(&machine.bus) {
            break;
        }
        assert!(total_cycles < 500_000_000, "HLE DOS did not show prompt");
    }

    // No HDDs: FDD gets A:.
    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x90,
        "Drive A: should be FDD (0x90) when no HDDs exist, got {:#04X}",
        drive_a_daua
    );
}

#[test]
fn fdd_autoexec_takes_drive_a_when_hdd_is_also_present() {
    let floppy = harness::create_test_floppy_with_autoexec(AUTOEXEC_LINES);
    let hdd = harness::create_test_hdd_with_autoexec(256, AUTOEXEC_LINES);
    let mut machine = harness::boot_hle_with_forced_os(Some(floppy), Some(hdd));

    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x90,
        "Drive A: should be FDD (0x90) when floppy AUTOEXEC.BAT is present, got {:#04X}",
        drive_a_daua
    );

    let drive_b_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 1);
    assert_eq!(
        drive_b_daua, 0x00,
        "Drive B: should be reserved when only one floppy is present, got {:#04X}",
        drive_b_daua
    );

    let drive_c_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 2);
    assert_eq!(
        drive_c_daua, 0x80,
        "Drive C: should be HDD (0x80) when floppy AUTOEXEC.BAT takes priority, got {:#04X}",
        drive_c_daua
    );

    assert_boot_and_current_drive_are_a(&mut machine);

    let boot_device = harness::read_byte(&machine.bus, BDA_BOOT_DEVICE);
    assert_eq!(
        boot_device, 0x90,
        "BDA boot device should report 2HD floppy boot (0x90), got {:#04X}",
        boot_device
    );
}

#[test]
fn hdd_autoexec_takes_drive_a_when_floppy_has_no_autoexec() {
    let floppy = harness::create_test_floppy();
    let hdd = harness::create_test_hdd_with_autoexec(256, AUTOEXEC_LINES);
    let mut machine = harness::boot_hle_with_forced_os(Some(floppy), Some(hdd));

    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x80,
        "Drive A: should be HDD (0x80) when only HDD has AUTOEXEC.BAT, got {:#04X}",
        drive_a_daua
    );

    let boot_device = harness::read_byte(&machine.bus, BDA_BOOT_DEVICE);
    assert_eq!(
        boot_device, 0x80,
        "BDA boot device should report HDD boot (0x80), got {:#04X}",
        boot_device
    );

    let drive_b_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 1);
    assert_eq!(
        drive_b_daua, 0x00,
        "Drive B: should be reserved when only one HDD is present, got {:#04X}",
        drive_b_daua
    );

    let drive_c_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 2);
    assert_eq!(
        drive_c_daua, 0x90,
        "Drive C: should be FDD (0x90) when HDD AUTOEXEC.BAT takes priority, got {:#04X}",
        drive_c_daua
    );

    assert_boot_and_current_drive_are_a(&mut machine);
}

#[test]
fn hle_boot_sets_bda_boot_device_from_selected_physical_medium() {
    let floppy = harness::create_test_floppy_with_autoexec(AUTOEXEC_LINES);
    let hdd = harness::create_test_hdd_with_autoexec(256, AUTOEXEC_LINES);
    let machine = harness::boot_hle_with_forced_os(Some(floppy), Some(hdd));
    assert_eq!(
        harness::read_byte(&machine.bus, BDA_BOOT_DEVICE),
        0x90,
        "BDA boot device should report the selected floppy DA/UA when floppy AUTOEXEC.BAT wins"
    );

    let floppy = harness::create_test_floppy();
    let hdd = harness::create_test_hdd_with_autoexec(256, AUTOEXEC_LINES);
    let machine = harness::boot_hle_with_forced_os(Some(floppy), Some(hdd));
    assert_eq!(
        harness::read_byte(&machine.bus, BDA_BOOT_DEVICE),
        0x80,
        "BDA boot device should report the selected HDD DA/UA when HDD AUTOEXEC.BAT wins"
    );
}

#[test]
fn hdd_stays_drive_a_when_no_autoexec_exists() {
    let floppy = harness::create_test_floppy();
    let hdd = harness::create_test_hdd(256);
    let mut machine = harness::boot_hle_with_forced_os(Some(floppy), Some(hdd));

    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x80,
        "Drive A: should default to HDD (0x80) when no AUTOEXEC.BAT exists, got {:#04X}",
        drive_a_daua
    );

    let drive_c_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C + 2);
    assert_eq!(
        drive_c_daua, 0x90,
        "Drive C: should be FDD (0x90) when HDD defaults to primary, got {:#04X}",
        drive_c_daua
    );

    assert_boot_and_current_drive_are_a(&mut machine);
}

#[test]
fn fdd_stays_drive_a_when_only_floppy_is_present_without_autoexec() {
    let floppy = harness::create_test_floppy();
    let mut machine = harness::boot_hle_with_forced_os(Some(floppy), None);

    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x90,
        "Drive A: should be FDD (0x90) when only floppy media is present, got {:#04X}",
        drive_a_daua
    );

    assert_boot_and_current_drive_are_a(&mut machine);
}

#[test]
fn fdd_stays_drive_a_when_only_floppy_is_present_with_autoexec() {
    let floppy = harness::create_test_floppy_with_autoexec(AUTOEXEC_LINES);
    let mut machine = harness::boot_hle_with_forced_os(Some(floppy), None);

    let drive_a_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        drive_a_daua, 0x90,
        "Drive A: should be FDD (0x90) when only floppy AUTOEXEC.BAT is present, got {:#04X}",
        drive_a_daua
    );

    assert_boot_and_current_drive_are_a(&mut machine);
}

#[test]
fn daua_floppy_assignment() {
    let machine = harness::boot_hle();
    // DA/UA table at 0060:006Ch, 16 bytes for A:-P:.
    // HLE boots with 2 built-in 1MB FDD drives: A:=0x90, B:=0x91.
    let first_drive_daua = harness::read_byte(&machine.bus, IOSYS_BASE + 0x006C);
    assert_eq!(
        first_drive_daua, 0x90,
        "Boot drive A: DA/UA should be 0x90 (1MB FDD unit 0), got {:#04X}",
        first_drive_daua
    );
}

#[test]
fn dpb_chain_matches_drives() {
    let mut machine = harness::boot_hle();
    let sysvars = harness::get_sysvars_address(&mut machine);
    let (seg, off) = harness::read_far_ptr(&machine.bus, sysvars);
    let mut dpb_addr = harness::far_to_linear(seg, off);

    let mut drive_numbers = Vec::new();
    for _ in 0..26 {
        if dpb_addr == 0 || dpb_addr >= 0xA0000 {
            break;
        }

        let drive_num = harness::read_byte(&machine.bus, dpb_addr);
        drive_numbers.push(drive_num);

        // Next DPB pointer is at offset +0x19 in the DPB (DOS 4.0+ format).
        // For DOS 3.x it might be at a different offset. Try +0x19 first.
        let (next_seg, next_off) = harness::read_far_ptr(&machine.bus, dpb_addr + 0x19);
        if next_seg == 0xFFFF && next_off == 0xFFFF {
            break;
        }
        dpb_addr = harness::far_to_linear(next_seg, next_off);
    }

    assert!(
        !drive_numbers.is_empty(),
        "DPB chain should contain at least one entry"
    );

    for &drive in &drive_numbers {
        assert!(drive < 26, "DPB drive number should be < 26, got {}", drive);
    }
}

#[test]
fn boot_drive_is_first_drive_when_media_present() {
    let mut machine = harness::create_hle_machine();

    // Set BDA DISK_EQUIP: bit 8 = HDD unit 0.
    machine.bus.write_byte(0x055C, 0x00);
    machine.bus.write_byte(0x055D, 0x01);

    // Insert HDD with media BEFORE boot so sector_size() returns Some.
    let hdd = harness::create_empty_hdd(256);
    machine.bus.insert_hdd(0, hdd, None);

    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(1_000_000);
        if harness::hle_prompt_visible(&machine.bus) {
            break;
        }
        assert!(total_cycles < 500_000_000, "HLE DOS did not show prompt");
    }

    // Boot drive should be 1 (A:, 1-based) since HDD has media.
    let sysvars = harness::get_sysvars_address(&mut machine);
    let boot_drive = harness::read_byte(&machine.bus, sysvars + 0x43);
    assert_eq!(
        boot_drive, 1,
        "Boot drive should be 1 (A:) when HDD has media, got {}",
        boot_drive
    );

    // Current drive (INT 21h AH=19h) should be 0 (A:, 0-based).
    let code: &[u8] = &[
        0xB4, 0x19, // MOV AH, 19h
        0xCD, 0x21, // INT 21h
        0xA2, 0x00, 0x01, // MOV [0100h], AL
        0xFA, // CLI
        0xF4, // HLT
    ];
    harness::inject_and_run(&mut machine, code);
    let current_drive = harness::result_byte(&machine.bus, 0);
    assert_eq!(
        current_drive, 0,
        "Current drive should be 0 (A:) when HDD has media, got {}",
        current_drive
    );
}

#[test]
fn boot_drive_is_virtual_when_floppy_has_no_media() {
    let mut machine = harness::create_hle_machine();

    // Set BDA DISK_EQUIP: bit 0 = 1MB FDD unit 0, no HDDs.
    machine.bus.write_byte(0x055C, 0x01);
    machine.bus.write_byte(0x055D, 0x00);

    // Do NOT insert floppy media -- drive exists but has no disk.
    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(1_000_000);
        if harness::hle_prompt_visible(&machine.bus) {
            break;
        }
        assert!(total_cycles < 500_000_000, "HLE DOS did not show prompt");
    }

    // Boot drive should be 26 (Z:, 1-based) since floppy has no media.
    let sysvars = harness::get_sysvars_address(&mut machine);
    let boot_drive = harness::read_byte(&machine.bus, sysvars + 0x43);
    assert_eq!(
        boot_drive, 26,
        "Boot drive should be 26 (Z:) when floppy has no media, got {}",
        boot_drive
    );
}

#[test]
fn sysvars_max_sector_size() {
    let mut machine = harness::boot_hle();
    let sysvars = harness::get_sysvars_address(&mut machine);
    let max_sector = harness::read_word(&machine.bus, sysvars + 0x10);
    // HDD uses 512-byte sectors, so max should be at least 512.
    assert!(
        max_sector >= 512,
        "SYSVARS max bytes per sector should be >= 512, got {}",
        max_sector
    );
}

/// Returns the linear address of the first DPB of the DPB chain.
fn first_dpb_address(machine: &mut machine_98::Pc9801Ra) -> u32 {
    let sysvars = harness::get_sysvars_address(machine);
    let (segment, offset) = harness::read_far_ptr(&machine.bus, sysvars);
    harness::far_to_linear(segment, offset)
}

#[test]
fn hdd_dpb_comes_from_the_volume_bpb() {
    let mut machine = harness::boot_hle_with_sasi_hdd_mismatched_sectors();
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x06,                                   // PUSH ES
        0x0E,                                   // PUSH CS
        0x07,                                   // POP ES
        0xB2, 0x01,                             // MOV DL, 01h (A:)
        0xB4, 0x32,                             // MOV AH, 32h
        0xCD, 0x21,                             // INT 21h
        0x26, 0xA2, 0x00, 0x01,                 // MOV ES:[0100h], AL
        0x26, 0x89, 0x1E, 0x01, 0x01,           // MOV ES:[0101h], BX
        0x26, 0x8C, 0x1E, 0x03, 0x01,           // MOV ES:[0103h], DS
        0x07,                                   // POP ES
        0xFA, 0xF4,                             // CLI; HLT
    ];
    harness::inject_and_run(&mut machine, code);

    assert_eq!(harness::result_byte(&machine.bus, 0), 0x00);
    let offset = harness::read_word(&machine.bus, harness::INJECT_RESULT_BASE + 1);
    let segment = harness::read_word(&machine.bus, harness::INJECT_RESULT_BASE + 3);
    let dpb = harness::far_to_linear(segment, offset);
    assert_eq!(dpb, first_dpb_address(&mut machine));
    assert_eq!(harness::read_byte(&machine.bus, dpb), 0x00);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x02), 1024);
    assert_eq!(harness::read_byte(&machine.bus, dpb + 0x04), 3);
    assert_eq!(harness::read_byte(&machine.bus, dpb + 0x05), 2);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x09), 192);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x0F), 2);
}

#[test]
fn floppy_without_bpb_dpb_uses_the_2hd_default() {
    let mut machine =
        harness::boot_hle_with_floppy_image(harness::create_test_floppy_without_bpb());
    let dpb = first_dpb_address(&mut machine);
    assert_eq!(harness::read_byte(&machine.bus, dpb), 0x00);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x02), 1024);
    assert_eq!(harness::read_byte(&machine.bus, dpb + 0x04), 0);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x09), 192);
    assert_eq!(harness::read_word(&machine.bus, dpb + 0x0D), 1222);
    assert_eq!(harness::read_byte(&machine.bus, dpb + 0x17), 0xFE);
}

#[test]
fn int25h_reads_logical_sectors_of_the_hdd_volume() {
    let mut machine = harness::boot_hle_with_sasi_hdd_mismatched_sectors();
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x0E,                                   // PUSH CS
        0x1F,                                   // POP DS
        0xB0, 0x00,                             // MOV AL, 00h (A:)
        0xB9, 0x01, 0x00,                       // MOV CX, 1
        0xBA, 0x00, 0x00,                       // MOV DX, 0
        0xBB, 0x00, 0x02,                       // MOV BX, 0200h
        0xCD, 0x25,                             // INT 25h
        0xFA, 0xF4,                             // CLI; HLT
    ];
    harness::inject_and_run(&mut machine, code);

    let buffer = harness::INJECT_CODE_BASE + 0x0200;
    assert_eq!(harness::read_word(&machine.bus, buffer + 0x0B), 1024);
    assert_eq!(harness::read_byte(&machine.bus, buffer + 0x0D), 4);
    assert_eq!(harness::read_word(&machine.bus, buffer + 0x11), 192);
}

/// Carry flag and interrupt flag of the CPU flags.
const CARRY_AND_INTERRUPT_FLAGS: u16 = 0x0201;

/// The program sets the carry flag and clears the interrupt flag in front of
/// the call. It then removes the flags that the call leaves on the stack.
#[test]
fn absolute_disk_calls_leave_the_flags_of_the_program_on_the_stack() {
    let mut machine = harness::boot_hle_with_floppy();
    for (interrupt, drive, is_error) in [
        (0x25u8, 0x00u8, false),
        (0x25, 0x18, true),
        (0x26, 0x00, false),
        (0x26, 0x18, true),
    ] {
        let case = format!("INT {interrupt:02X}h on drive {drive:02X}h");
        #[rustfmt::skip]
        let code = vec![
            0x0E, 0x1F,                             // PUSH CS; POP DS
            0xB0, drive,                            // MOV AL, drive
            0xB9, 0x01, 0x00,                       // MOV CX, 1
            0xBA, 0x08, 0x00,                       // MOV DX, 8
            0xBB, 0x00, 0x08,                       // MOV BX, 0800h
            0x89, 0x26, 0x00, 0x04,                 // MOV [0400h], SP
            0xF9,                                   // STC
            0xFA,                                   // CLI
            0xCD, interrupt,                        // INT interrupt
            0x89, 0x26, 0x02, 0x04,                 // MOV [0402h], SP
            0x9C,                                   // PUSHF
            0x8F, 0x06, 0x04, 0x04,                 // POP [0404h]
            0x8F, 0x06, 0x06, 0x04,                 // POP [0406h]
            0x89, 0x26, 0x08, 0x04,                 // MOV [0408h], SP
        ];
        let code = [code.as_slice(), &[0xFA, 0xF4]].concat(); // CLI; HLT
        harness::inject_and_run(&mut machine, &code);

        let result = harness::INJECT_CODE_BASE + 0x0400;
        let [before, behind, flags, stacked, end] =
            [0, 2, 4, 6, 8].map(|offset| harness::read_word(&machine.bus, result + offset));
        assert_eq!(before.wrapping_sub(behind), 2, "{case}");
        assert_eq!(end, before, "{case}");
        let expected = 0x0200 | u16::from(is_error);
        assert_eq!(flags & CARRY_AND_INTERRUPT_FLAGS, expected, "{case}");
        assert_eq!(stacked & CARRY_AND_INTERRUPT_FLAGS, 0x0001, "{case}");
    }
}

#[test]
fn ioctl_4408h_reports_fixed_media_and_rejects_unassigned_drives() {
    let mut machine = harness::boot_hle_with_sasi_hdd_mismatched_sectors();
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x0E,                                   // PUSH CS
        0x07,                                   // POP ES
        0xB8, 0x08, 0x44,                       // MOV AX, 4408h
        0xB3, 0x00,                             // MOV BL, 00h (default drive A:)
        0xCD, 0x21,                             // INT 21h
        0x26, 0xA3, 0x00, 0x01,                 // MOV ES:[0100h], AX
        0x9C,                                   // PUSHF
        0x58,                                   // POP AX
        0x26, 0xA3, 0x02, 0x01,                 // MOV ES:[0102h], AX
        0xB8, 0x08, 0x44,                       // MOV AX, 4408h
        0xB3, 0x18,                             // MOV BL, 18h (X:)
        0xCD, 0x21,                             // INT 21h
        0x26, 0xA3, 0x04, 0x01,                 // MOV ES:[0104h], AX
        0x9C,                                   // PUSHF
        0x58,                                   // POP AX
        0x26, 0xA3, 0x06, 0x01,                 // MOV ES:[0106h], AX
        0xFA, 0xF4,                             // CLI; HLT
    ];
    harness::inject_and_run(&mut machine, code);

    assert_eq!(harness::result_word(&machine.bus, 0), 0x0001);
    assert_eq!(harness::result_word(&machine.bus, 2) & 0x0001, 0);
    assert_eq!(harness::result_word(&machine.bus, 4), 0x000F);
    assert_ne!(harness::result_word(&machine.bus, 6) & 0x0001, 0);
}
