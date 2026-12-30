use std::fs;

use common::temporary::TemporaryFolder;

use crate::{file_copy_harness::*, harness::*};

/// Cycles that the shells of a recursive `COMMAND /C` need to unwind after
/// the insufficient-memory error.
const BOMB_UNWIND_CYCLES: u64 = 500_000_000;

fn boot_with_batch_file(batch_content: &[u8]) -> machine_98::Pc9801Ra {
    let floppy_image = create_test_floppy_with_program(b"TEST    BAT", batch_content);
    boot_hle_with_floppy_image(floppy_image)
}

fn submit_command(machine: &mut machine_98::Pc9801Ra, command: &[u8]) {
    type_string(&mut machine.bus, command);
    run_until_prompt(machine);
}

fn submit_long_command(machine: &mut machine_98::Pc9801Ra, command: &[u8]) {
    type_string_long(machine, command);
    run_until_prompt(machine);
}

fn format_drive_a(machine: &mut machine_98::Pc9801Ra) {
    type_string_long(machine, b"FORMAT A:\r");
    machine.run_for(10_000_000);
    type_string(&mut machine.bus, b"Y");
    run_until_prompt(machine);
}

fn prepare_test_batch(machine: &mut machine_98::Pc9801Ra) {
    submit_command(machine, b"A:\r");
    submit_command(machine, b"CLS\r");
}

fn run_batch_command(mut machine: machine_98::Pc9801Ra, command: &[u8]) -> machine_98::Pc9801Ra {
    prepare_test_batch(&mut machine);
    submit_command(&mut machine, command);
    machine
}

fn run_test_batch(batch_content: &[u8]) -> machine_98::Pc9801Ra {
    run_batch_command(boot_with_batch_file(batch_content), b"TEST\r")
}

fn run_test_batch_with_long_command(batch_content: &[u8], command: &[u8]) -> machine_98::Pc9801Ra {
    let mut machine = boot_with_batch_file(batch_content);
    prepare_test_batch(&mut machine);
    submit_long_command(&mut machine, command);
    machine
}

fn run_test_batch_with_two_floppy_images(
    first_floppy_image: device::floppy::FloppyImage,
    second_floppy_image: device::floppy::FloppyImage,
) -> machine_98::Pc9801Ra {
    run_batch_command(
        boot_hle_with_two_floppy_images(first_floppy_image, second_floppy_image),
        b"TEST\r",
    )
}

fn screen_contains(machine: &machine_98::Pc9801Ra, text: &str) -> bool {
    assert!(text.is_ascii(), "screen text helper only supports ASCII");
    let characters = text.bytes().map(u16::from).collect::<Vec<_>>();
    find_string_in_text_vram(&machine.bus, &characters)
}

fn screen_contains_ap(machine: &machine_98::Pc9821Ap, text: &str) -> bool {
    assert!(text.is_ascii(), "screen text helper only supports ASCII");
    let characters = text.bytes().map(u16::from).collect::<Vec<_>>();
    find_string_in_text_vram(&machine.bus, &characters)
}

fn assert_screen_contains(machine: &machine_98::Pc9801Ra, text: &str, message: &str) {
    assert!(screen_contains(machine, text), "{message}");
}

fn assert_screen_lacks(machine: &machine_98::Pc9801Ra, text: &str, message: &str) {
    assert!(!screen_contains(machine, text), "{message}");
}

fn run_until_screen_contains(machine: &mut machine_98::Pc9801Ra, text: &str, message: &str) {
    let max_cycles: u64 = 500_000_000;
    let check_interval: u64 = 100_000;
    let mut total_cycles = 0u64;
    loop {
        total_cycles += machine.run_for(check_interval);
        if screen_contains(machine, text) {
            break;
        }
        assert!(total_cycles < max_cycles, "{message}");
    }
}

fn current_shell_program_segment_prefix(machine: &mut machine_98::Pc9801Ra) -> u16 {
    #[rustfmt::skip]
    let code: &[u8] = &[
        0xB4, 0x62,                         // MOV AH, 62h
        0xCD, 0x21,                         // INT 21h
        0x89, 0x1E, 0x00, 0x01,             // MOV [0100h], BX
        0xC3,                               // RET
    ];
    inject_and_run_via_int28(machine, code, INJECT_BUDGET_DISK_IO);
    result_word(&machine.bus, 0)
}

#[test]
fn batch_echo() {
    let machine = run_test_batch(b"ECHO BATCH OUTPUT\r\n");
    assert_screen_contains(
        &machine,
        "BATCH OUTPUT",
        "batch file should display 'BATCH OUTPUT'",
    );
}

#[test]
fn batch_runs_from_cdrom() {
    let mut machine = boot_hle_with_cdrom();
    type_string(&mut machine.bus, b"Q:\r");
    run_until_prompt_ap(&mut machine);
    type_string(&mut machine.bus, b"RUNBAT\r");
    run_until_prompt_ap(&mut machine);

    assert!(
        screen_contains_ap(&machine, "CDBATCH"),
        "batch file on CD-ROM should execute"
    );
    assert!(
        !screen_contains_ap(&machine, "Bad command"),
        "CD-ROM batch file should be found by command lookup"
    );
}

#[test]
fn batch_echoed_command_includes_prompt() {
    let machine = run_test_batch(b"ECHO BATCH OUTPUT\r\n");
    assert_screen_contains(
        &machine,
        "A:\\>ECHO BATCH OUTPUT",
        "echoed batch command should include the active prompt",
    );
}

#[test]
fn batch_multi_line() {
    let machine = run_test_batch(b"ECHO ALPHA\r\nECHO BETA\r\n");
    assert_screen_contains(&machine, "ALPHA", "batch should display 'ALPHA'");
    assert_screen_contains(&machine, "BETA", "batch should display 'BETA'");
}

#[test]
fn batch_echo_off() {
    let machine = run_test_batch(b"@ECHO OFF\r\nECHO QUIET\r\n");
    assert_screen_contains(&machine, "QUIET", "batch should display 'QUIET'");
}

#[test]
fn batch_echo_backslash_prints_blank_line() {
    let machine = run_test_batch(b"ECHO\\\r\nECHO AFTER\r\n");
    assert_screen_contains(&machine, "AFTER", "batch should continue after ECHO\\");
    assert_screen_lacks(
        &machine,
        "Bad command",
        "ECHO\\ should be accepted as an ECHO command",
    );
}

#[test]
fn batch_goto() {
    let machine = run_test_batch(b"GOTO SKIP\r\nECHO BAD\r\n:SKIP\r\nECHO GOOD\r\n");
    assert_screen_contains(
        &machine,
        "GOOD",
        "GOTO should skip to label and display 'GOOD'",
    );
    assert_screen_lacks(&machine, "BAD", "'BAD' should not be displayed after GOTO");
}

#[test]
fn batch_goto_accepts_colon_and_label_comments() {
    let machine = run_test_batch(
        b"GOTO :SKIP trailing note\r\nECHO BAD\r\n:SKIP target label\r\nECHO GOOD\r\n",
    );
    assert_screen_contains(
        &machine,
        "GOOD",
        "GOTO should accept a leading colon and ignore text after the label",
    );
    assert_screen_lacks(&machine, "BAD", "GOTO should skip the false branch");
}

#[test]
fn batch_goto_missing_label_reports_error() {
    let machine = run_test_batch(b"GOTO NOWHERE\r\nECHO BAD\r\n");
    assert_screen_contains(
        &machine,
        "Label not found",
        "missing GOTO labels should report an error",
    );
    assert_screen_lacks(&machine, "BAD", "batch should stop after a missing label");
}

#[test]
fn batch_if_exist() {
    let machine = run_test_batch(b"IF EXIST TESTFILE.TXT ECHO FOUND\r\n");
    assert_screen_contains(
        &machine,
        "FOUND",
        "IF EXIST should detect TESTFILE.TXT and display 'FOUND'",
    );
}

#[test]
fn batch_if_exist_false_skips_command() {
    let machine = run_test_batch(b"@ECHO OFF\r\nIF EXIST NOFILE.TXT ECHO BAD\r\nECHO AFTER\r\n");
    assert_screen_contains(
        &machine,
        "AFTER",
        "false IF EXIST should continue with the next line",
    );
    assert_screen_lacks(
        &machine,
        "BAD",
        "false IF EXIST should skip the conditional command",
    );
}

#[test]
fn batch_if_not_exist() {
    let machine = run_test_batch(b"IF NOT EXIST NOFILE.TXT ECHO MISSING\r\n");
    assert_screen_contains(
        &machine,
        "MISSING",
        "IF NOT EXIST should display 'MISSING' for nonexistent file",
    );
}

#[test]
fn batch_if_errorlevel() {
    let machine = run_test_batch(b"NOSUCHCMD\r\nIF ERRORLEVEL 1 ECHO ERROR\r\n");
    assert_screen_contains(
        &machine,
        "ERROR",
        "IF ERRORLEVEL should detect non-zero exit code and display 'ERROR'",
    );
}

#[test]
fn batch_if_not_errorlevel_equals_with_spaces() {
    let machine = run_test_batch(
        b"NOSUCHCMD\r\nIF NOT ERRORLEVEL == 2 ECHO BELOW\r\nIF ERRORLEVEL == 1 ECHO HIT\r\n",
    );
    assert_screen_contains(
        &machine,
        "BELOW",
        "IF NOT ERRORLEVEL == n should accept spaces around ==",
    );
    assert_screen_contains(
        &machine,
        "HIT",
        "IF ERRORLEVEL == n should accept spaces around ==",
    );
}

#[test]
fn batch_if_errorlevel_equals_is_exact() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"@ECHO OFF\r\nB:\\RUNME\r\nIF ERRORLEVEL==65 ECHO BAD\r\nIF ERRORLEVEL==66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "IF ERRORLEVEL==n should match an exact return code",
    );
    assert_screen_lacks(
        &machine,
        "BAD",
        "IF ERRORLEVEL==n should not use threshold matching",
    );
}

#[test]
fn batch_if_string_compare() {
    let machine = run_test_batch_with_long_command(
        b"@ECHO OFF\r\nIF \"%1\"==\"FOO\" ECHO MATCH\r\nIF \"%2\"==\"NOPE\" ECHO BAD\r\n",
        b"TEST FOO BAR\r",
    );
    assert_screen_contains(
        &machine,
        "MATCH",
        "IF string comparison should run the matching command",
    );
    assert_screen_lacks(
        &machine,
        "BAD",
        "IF string comparison should skip non-matching commands",
    );
}

#[test]
fn batch_if_not_string_compare() {
    let machine = run_test_batch_with_long_command(
        b"IF NOT \"%1\"==\"BAR\" ECHO MISMATCH\r\n",
        b"TEST FOO\r",
    );
    assert_screen_contains(
        &machine,
        "MISMATCH",
        "IF NOT string comparison should invert the condition",
    );
}

#[test]
fn batch_if_errorlevel_after_external_program() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"B:\\RUNME\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "batch should wait for external programs before evaluating following lines",
    );
}

#[test]
fn batch_echo_preserves_errorlevel_after_external_program() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"B:\\RUNME\r\nECHO.\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "ECHO should not clear ERRORLEVEL from an external program",
    );
}

#[test]
fn batch_if_errorlevel_equals_goto_after_external_program() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"B:\\RUNME\r\nIF ERRORLEVEL==66 GOTO EXITOK   66=EXTERNAL\r\nECHO BAD\r\n:EXITOK\r\nECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "IF ERRORLEVEL==n should jump to a batch label after an external program",
    );
    assert_screen_lacks(&machine, "BAD", "inline GOTO should skip the false branch");
}

#[test]
fn batch_regular_command_supports_inline_output_redirection() {
    let machine = run_test_batch(b"@ECHO OFF\r\nECHO HIDDEN>NUL\r\nECHO VISIBLE\r\n");
    assert_screen_contains(
        &machine,
        "VISIBLE",
        "batch should continue after a redirected command",
    );
    assert_screen_lacks(
        &machine,
        "HIDDEN",
        "regular batch commands should parse inline output redirection",
    );
}

#[test]
fn batch_external_command_supports_inline_output_redirection() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"@ECHO OFF\r\nB:\\RUNME.COM>NUL\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "external batch commands should parse inline output redirection",
    );
    assert_screen_lacks(
        &machine,
        "Bad command",
        "inline output redirection must not be part of the executable name",
    );
}

#[test]
fn batch_external_command_output_redirects_to_nul() {
    #[rustfmt::skip]
    let print_and_exit_com: &[u8] = &[
        0xBA, 0x0C, 0x01,       // MOV DX, 010Ch
        0xB4, 0x09,             // MOV AH, 09h
        0xCD, 0x21,             // INT 21h
        0xB8, 0x42, 0x4C,       // MOV AX, 4C42h
        0xCD, 0x21,             // INT 21h
        b'L', b'O', b'U', b'D', b'$',
    ];
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"@ECHO OFF\r\nB:\\RUNME.COM>NUL\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", print_and_exit_com);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "redirected external command should still return its exit code",
    );
    assert_screen_lacks(
        &machine,
        "LOUD",
        "external program stdout should be discarded by >NUL",
    );
}

#[test]
fn batch_external_command_output_redirect_restores_stdout_for_next_external_command() {
    #[rustfmt::skip]
    let print_and_exit_com: &[u8] = &[
        0xBA, 0x0C, 0x01,       // MOV DX, 010Ch
        0xB4, 0x09,             // MOV AH, 09h
        0xCD, 0x21,             // INT 21h
        0xB8, 0x42, 0x4C,       // MOV AX, 4C42h
        0xCD, 0x21,             // INT 21h
        b'L', b'O', b'U', b'D', b'$',
    ];
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"@ECHO OFF\r\nB:\\RUNME.COM>NUL\r\nB:\\RUNME.COM\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", print_and_exit_com);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "LOUD",
        "external command stdout should be restored after a preceding >NUL child",
    );
}

#[test]
fn child_with_output_redirected_to_nul_inherits_only_the_standard_handles() {
    #[rustfmt::skip]
    let duplicate_stdin_com: &[u8] = &[
        0xBB, 0x00, 0x00,       // MOV BX, 0000h
        0xB4, 0x45,             // MOV AH, 45h
        0xCD, 0x21,             // INT 21h
        0xB4, 0x4C,             // MOV AH, 4Ch
        0xCD, 0x21,             // INT 21h
    ];
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"@ECHO OFF\r\nB:\\RUNME.COM>NUL\r\nIF ERRORLEVEL 6 GOTO LEAK\r\nIF ERRORLEVEL 5 ECHO HANDLEFIVE\r\nGOTO END\r\n:LEAK\r\nECHO LEAKED\r\n:END\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", duplicate_stdin_com);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "HANDLEFIVE",
        "the first free handle of the child follows the five standard handles",
    );
    assert_screen_lacks(&machine, "LEAKED", "the redirect handle must not leak");
}

/// Builds a file of a test floppy.
fn test_file(name: [u8; 11], data: &[u8]) -> TestFileSpec<'_> {
    TestFileSpec {
        name,
        data,
        attributes: 0x20,
        time: TEST_FILE_TIME,
        date: TEST_FILE_DATE,
    }
}

/// Runs `batch` from drive A. Drive B holds `program` as `RUNME.COM` and
/// `input` as `INPUT.TXT`.
fn run_batch_with_program_and_input(
    batch: &[u8],
    program: &[u8],
    input: &[u8],
) -> machine_98::Pc9801Ra {
    let files = [
        test_file(*b"RUNME   COM", program),
        test_file(*b"INPUT   TXT", input),
    ];
    run_test_batch_with_two_floppy_images(
        create_test_floppy_with_program(b"TEST    BAT", batch),
        build_test_floppy_image("INPUT", &files),
    )
}

#[test]
fn external_command_reads_lines_of_the_redirected_input_file() {
    #[rustfmt::skip]
    let read_two_lines_com: &[u8] = &[
        0xBA, 0x00, 0x02,             // MOV DX, 0200h
        0xBF, 0x00, 0x02,             // MOV DI, 0200h
        0xC6, 0x05, 0x40,             // MOV BYTE [DI], 40h
        0xB4, 0x0A,                   // MOV AH, 0Ah
        0xCD, 0x21,                   // INT 21h
        0xB4, 0x0A,                   // MOV AH, 0Ah
        0xCD, 0x21,                   // INT 21h
        0x8A, 0x45, 0x01,             // MOV AL, [DI+1]
        0xB4, 0x4C,                   // MOV AH, 4Ch
        0xCD, 0x21,                   // INT 21h
    ];
    let machine = run_batch_with_program_and_input(
        b"@ECHO OFF\r\nB:\\RUNME.COM <B:\\INPUT.TXT\r\nIF ERRORLEVEL 6 GOTO END\r\nIF ERRORLEVEL 5 ECHO FIVEBYTES\r\n:END\r\n",
        read_two_lines_com,
        b"FIRST LINE\r\nLINE2\r\n",
    );
    assert_screen_contains(
        &machine,
        "FIVEBYTES",
        "the second read should return the second line without the line feed of the first line",
    );
}

#[test]
fn character_input_functions_read_the_redirected_input_file() {
    const DIGIT_SUM: u8 = 250;
    #[rustfmt::skip]
    let sum_characters_com: &[u8] = &[
        0x30, 0xDB,                   // XOR BL, BL
        0xB4, 0x01,                   // MOV AH, 01h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x07,                   // MOV AH, 07h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x08,                   // MOV AH, 08h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x0B,                   // MOV AH, 0Bh
        0xCD, 0x21,                   // INT 21h
        0xFE, 0xC0,                   // INC AL
        0x75, 0x26,                   // JNZ fail
        0xB4, 0x06,                   // MOV AH, 06h
        0xB2, 0xFF,                   // MOV DL, FFh
        0xCD, 0x21,                   // INT 21h
        0x74, 0x1E,                   // JZ fail
        0x00, 0xC3,                   // ADD BL, AL
        0xB8, 0x08, 0x0C,             // MOV AX, 0C08h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x0B,                   // MOV AH, 0Bh
        0xCD, 0x21,                   // INT 21h
        0x08, 0xC0,                   // OR AL, AL
        0x75, 0x0D,                   // JNZ fail
        0xB4, 0x06,                   // MOV AH, 06h
        0xCD, 0x21,                   // INT 21h
        0x75, 0x07,                   // JNZ fail
        0x88, 0xD8,                   // MOV AL, BL
        0xB4, 0x4C,                   // MOV AH, 4Ch
        0xCD, 0x21,                   // INT 21h
        0x90,                         // NOP
        0xB8, 0x00, 0x4C,             // fail: MOV AX, 4C00h
        0xCD, 0x21,                   // INT 21h
    ];
    let batch = format!(
        "@ECHO OFF\r\nB:\\RUNME.COM <B:\\INPUT.TXT\r\nIF ERRORLEVEL {} GOTO END\r\nIF ERRORLEVEL {DIGIT_SUM} ECHO SUMOK\r\n:END\r\n",
        DIGIT_SUM + 1
    );
    let machine = run_batch_with_program_and_input(batch.as_bytes(), sum_characters_com, b"01234");
    assert_screen_contains(
        &machine,
        "SUMOK",
        "every character input function should read the redirected file up to its end",
    );
}

#[test]
fn input_redirect_restores_stdin_for_the_next_external_command() {
    #[rustfmt::skip]
    let stdin_device_information_com: &[u8] = &[
        0xB8, 0x00, 0x44,             // MOV AX, 4400h
        0x31, 0xDB,                   // XOR BX, BX
        0xCD, 0x21,                   // INT 21h
        0x88, 0xD0,                   // MOV AL, DL
        0xB4, 0x4C,                   // MOV AH, 4Ch
        0xCD, 0x21,                   // INT 21h
    ];
    let machine = run_batch_with_program_and_input(
        b"@ECHO OFF\r\nB:\\RUNME.COM <B:\\INPUT.TXT\r\nIF NOT ERRORLEVEL 128 ECHO DISKFILE\r\nB:\\RUNME.COM\r\nIF ERRORLEVEL 128 ECHO CONSOLE\r\n",
        stdin_device_information_com,
        b"INPUT",
    );
    assert_screen_contains(
        &machine,
        "DISKFILE",
        "the standard input of the redirected command should be the file",
    );
    assert_screen_contains(
        &machine,
        "CONSOLE",
        "the standard input of the next command should be the console",
    );
}

#[test]
fn blocking_input_functions_return_the_end_of_file_mark_behind_the_last_byte() {
    #[rustfmt::skip]
    let sum_past_the_end_com: &[u8] = &[
        0x30, 0xDB,                   // XOR BL, BL
        0xB4, 0x08,                   // MOV AH, 08h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x08,                   // MOV AH, 08h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0xB4, 0x07,                   // MOV AH, 07h
        0xCD, 0x21,                   // INT 21h
        0x00, 0xC3,                   // ADD BL, AL
        0x88, 0xD8,                   // MOV AL, BL
        0xB4, 0x4C,                   // MOV AH, 4Ch
        0xCD, 0x21,                   // INT 21h
    ];
    let batch = b"@ECHO OFF\r\nB:\\RUNME.COM <B:\\INPUT.TXT\r\nIF ERRORLEVEL 102 GOTO NUL\r\nIF ERRORLEVEL 101 ECHO FILEEND\r\n:NUL\r\nB:\\RUNME.COM <NUL\r\nIF ERRORLEVEL 79 GOTO END\r\nIF ERRORLEVEL 78 ECHO NULEND\r\n:END\r\n";
    let machine = run_batch_with_program_and_input(batch, sum_past_the_end_com, b"1");
    assert_screen_contains(&machine, "FILEEND", "a file should end with 1Ah");
    assert_screen_contains(&machine, "NULEND", "the NUL device should give 1Ah");
}

#[test]
fn piped_command_gets_only_its_own_input_file() {
    #[rustfmt::skip]
    let report_standard_input_com: &[u8] = &[
        0xB8, 0x00, 0x44,             // MOV AX, 4400h
        0x31, 0xDB,                   // XOR BX, BX
        0xCD, 0x21,                   // INT 21h
        0xF6, 0xC2, 0x80,             // TEST DL, 80h
        0xBA, 0x1B, 0x01,             // MOV DX, 011Bh
        0x74, 0x03,                   // JZ print
        0xBA, 0x25, 0x01,             // MOV DX, 0125h
        0xB4, 0x09,                   // print: MOV AH, 09h
        0xCD, 0x21,                   // INT 21h
        0xB8, 0x00, 0x4C,             // MOV AX, 4C00h
        0xCD, 0x21,                   // INT 21h
        b'F', b'I', b'L', b'E', b'S', b'T', b'D', b'I', b'N', b'$',
        b'C', b'O', b'N', b'S', b'T', b'D', b'I', b'N', b'$',
    ];
    let files = [
        test_file(*b"RUNME   COM", report_standard_input_com),
        test_file(*b"INPUT   TXT", b"INPUT"),
    ];
    let mut machine = boot_hle_with_two_floppy_images(
        build_test_floppy_image("EMPTY", &[]),
        build_test_floppy_image("INPUT", &files),
    );
    submit_command(&mut machine, b"B:\r");
    submit_command(&mut machine, b"CLS\r");

    type_string_long(&mut machine, b"VER <INPUT.TXT\r");
    machine.run_for(30_000_000);
    type_string_long(&mut machine, b"RUNME | VER\r");
    machine.run_for(30_000_000);
    assert_screen_contains(
        &machine,
        "CONSTDIN",
        "the input file of the previous line should not reach the piped command",
    );
    assert_screen_lacks(
        &machine,
        "FILESTDIN",
        "no command of the first two lines has an input file",
    );

    type_string_long(&mut machine, b"RUNME <INPUT.TXT | VER\r");
    machine.run_for(30_000_000);
    assert_screen_contains(
        &machine,
        "FILESTDIN",
        "the first command of a pipe should read its input file",
    );
}

#[test]
fn batch_if_can_run_external_program() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"IF EXIST TESTFILE.TXT B:\\RUNME\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"RUNME   COM", TEST_COM_PROGRAM);
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "EXITOK",
        "IF should wait for external programs before continuing",
    );
}

#[test]
fn batch_if_can_replace_with_another_batch() {
    let first_floppy_image = create_test_floppy_with_program(
        b"TEST    BAT",
        b"IF EXIST B:\\CHILD.BAT B:\\CHILD\r\nECHO BAD\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"CHILD   BAT", b"ECHO CHILD\r\n");
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(
        &machine,
        "CHILD",
        "IF should be able to replace the current batch with another batch",
    );
    assert_screen_lacks(
        &machine,
        "BAD",
        "batch replacement should not return to the parent without CALL",
    );
}

#[test]
fn batch_replaced_child_inherits_echo_off() {
    let first_floppy_image =
        create_test_floppy_with_program(b"TEST    BAT", b"@ECHO OFF\r\nB:\\CHILD\r\n");
    let second_floppy_image =
        create_test_floppy_with_program(b"CHILD   BAT", b"ECHO OFF\r\nECHO CHILD\r\n");
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(&machine, "CHILD", "child batch should run");
    assert_screen_lacks(
        &machine,
        "ECHO OFF",
        "child batch should inherit ECHO OFF from its parent",
    );
}

#[test]
fn batch_call_runs_child_and_returns_to_parent_batch() {
    let first_floppy_image =
        create_test_floppy_with_program(b"TEST    BAT", b"CALL B:\\CHILD ARG\r\nECHO PARENT\r\n");
    let second_floppy_image = create_test_floppy_with_program(b"CHILD   BAT", b"ECHO CHILD %1\r\n");
    let machine = run_test_batch_with_two_floppy_images(first_floppy_image, second_floppy_image);
    assert_screen_contains(&machine, "CHILD", "CALL should run the child batch");
    assert_screen_contains(
        &machine,
        "ARG",
        "CALL should pass arguments to the child batch",
    );
    assert_screen_contains(&machine, "PARENT", "CALL should return to the parent batch");
}

#[test]
fn batch_call_missing_child_reports_error_and_continues() {
    let machine = run_test_batch(b"CALL NOFILE\r\nECHO AFTER\r\n");
    assert_screen_contains(
        &machine,
        "Batch file not found",
        "CALL should report a missing batch file",
    );
    assert_screen_contains(
        &machine,
        "AFTER",
        "CALL should continue after a missing child batch",
    );
}

#[test]
fn batch_if_can_run_immediate_shell_command() {
    let machine = run_test_batch(b"IF EXIST TESTFILE.TXT A:\r\nECHO AFTER\r\n");
    assert_screen_contains(
        &machine,
        "AFTER",
        "IF should advance after immediate shell commands",
    );
}

#[test]
fn batch_if_command_supports_redirection() {
    let machine = run_test_batch(b"IF EXIST TESTFILE.TXT ECHO REDIR > OUT.TXT\r\nTYPE OUT.TXT\r\n");
    assert_screen_contains(
        &machine,
        "REDIR",
        "IF command output redirection should be written and readable",
    );
}

#[test]
fn batch_if_unknown_condition_continues() {
    let machine = run_test_batch(b"@ECHO OFF\r\nIF UNKNOWN ECHO BAD\r\nECHO AFTER\r\n");
    assert_screen_contains(
        &machine,
        "AFTER",
        "unknown IF conditions should continue with the next line",
    );
    assert_screen_lacks(
        &machine,
        "BAD",
        "unknown IF conditions should not run their command",
    );
}

#[test]
fn batch_params() {
    let machine = run_test_batch_with_long_command(b"ECHO %1 %2\r\n", b"TEST FOO BAR\r");
    assert_screen_contains(&machine, "FOO", "batch params should substitute 'FOO'");
    assert_screen_contains(&machine, "BAR", "batch params should substitute 'BAR'");
}

#[test]
fn batch_env_var() {
    let machine = run_test_batch(b"ECHO %COMSPEC%\r\n");
    assert_screen_contains(
        &machine,
        "COMMAND",
        "batch %COMSPEC% should display COMMAND.COM path",
    );
}

#[test]
fn batch_rem() {
    let machine = run_test_batch(b"REM This is a comment\r\nECHO VISIBLE\r\n");
    assert_screen_contains(
        &machine,
        "VISIBLE",
        "batch should display 'VISIBLE' after REM",
    );
}

#[test]
fn batch_pause() {
    let mut machine = boot_with_batch_file(b"ECHO BEFORE\r\nPAUSE\r\nECHO AFTER\r\n");
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");

    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE should display 'Press any key'",
    );
    submit_command(&mut machine, b" ");

    assert_screen_contains(
        &machine,
        "AFTER",
        "batch should continue after PAUSE and display 'AFTER'",
    );
}

#[test]
fn batch_pause_redirected_to_nul_hides_message() {
    let mut machine =
        boot_with_batch_file(b"@ECHO OFF\r\nECHO BEFORE\r\nPAUSE > NUL\r\nECHO AFTER\r\n");
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");

    run_until_screen_contains(&mut machine, "BEFORE", "batch should start");
    machine.run_for(20_000_000);
    assert_screen_lacks(&machine, "AFTER", "PAUSE > NUL should still wait for a key");
    submit_command(&mut machine, b" ");

    assert_screen_contains(&machine, "AFTER", "batch should continue after PAUSE > NUL");
    assert_screen_lacks(
        &machine,
        "Press",
        "PAUSE > NUL should send its message to NUL",
    );
}

#[test]
fn batch_pause_redirected_to_the_console_shows_message_before_the_key() {
    let mut machine = boot_with_batch_file(b"@ECHO OFF\r\nPAUSE > CON\r\nECHO AFTER\r\n");
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");

    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE > CON should display its message while it waits",
    );
    assert_screen_lacks(&machine, "AFTER", "PAUSE > CON should wait for a key");
    submit_command(&mut machine, b" ");

    assert_screen_contains(&machine, "AFTER", "batch should continue after PAUSE > CON");
}

#[test]
fn batch_pause_discards_waiting_keys() {
    let mut machine = boot_with_batch_file(b"@ECHO OFF\r\nPAUSE\r\nECHO AFTER\r\n");
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r  ");

    run_until_screen_contains(&mut machine, "Press", "PAUSE should display its message");
    machine.run_for(20_000_000);
    assert_screen_lacks(&machine, "AFTER", "PAUSE should wait for a new key");
    submit_command(&mut machine, b" ");

    assert_screen_contains(&machine, "AFTER", "batch should continue after a new key");
}

#[test]
fn batch_pause_behind_a_condition_waits_for_a_key() {
    let mut machine = boot_with_batch_file(b"@ECHO OFF\r\nIF \"A\"==\"A\" PAUSE\r\nECHO AFTER\r\n");
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");

    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE behind IF should display 'Press any key'",
    );
    machine.run_for(20_000_000);
    assert_screen_lacks(&machine, "AFTER", "PAUSE behind IF should wait for a key");
    submit_command(&mut machine, b" ");

    assert_screen_contains(
        &machine,
        "AFTER",
        "batch should continue after PAUSE behind IF",
    );
}

#[test]
fn batch_internal_command_name_ends_at_backslash_and_dot() {
    let machine = run_test_batch(
        b"@ECHO OFF\r\nMD SUB\r\nCD SUB\r\nCD\\\r\nIF EXIST TESTFILE.TXT ECHO ROOT1\r\nCD SUB\r\nCD..\r\nIF EXIST TESTFILE.TXT ECHO ROOT2\r\n",
    );
    assert_screen_contains(&machine, "ROOT1", "CD\\ should change to the root");
    assert_screen_contains(&machine, "ROOT2", "CD.. should change to the parent");
    assert_screen_lacks(
        &machine,
        "Bad command",
        "CD\\ and CD.. should run the internal CD command",
    );
}

#[test]
fn batch_copy_to_bare_drive_uses_current_directory() {
    let machine = run_test_batch(
        b"@ECHO OFF\r\nMD SUB\r\nCD SUB\r\nCOPY \\TESTFILE.TXT A: > NUL\r\nIF EXIST A:TESTFILE.TXT ECHO COPIED HERE\r\nCD \\\r\n",
    );
    assert_screen_contains(
        &machine,
        "COPIED HERE",
        "COPY to a bare drive should write to the current directory of that drive",
    );
}

#[test]
fn batch_copy_overwrites_without_prompt() {
    let machine = run_test_batch(
        b"@ECHO OFF\r\nCOPY TESTFILE.TXT COPY.TXT > NUL\r\nCOPY TESTFILE.TXT COPY.TXT > NUL\r\nECHO FINISHED\r\n",
    );
    assert_screen_contains(
        &machine,
        "FINISHED",
        "COPY in a batch file should replace a file without asking",
    );
    assert_screen_lacks(
        &machine,
        "Overwrite",
        "COPY in a batch file should not ask before it replaces a file",
    );
}

#[test]
fn batch_copy_with_minus_y_asks_before_overwrite() {
    let mut machine = boot_with_batch_file(
        b"@ECHO OFF\r\nCOPY TESTFILE.TXT COPY.TXT > NUL\r\nCOPY /-Y TESTFILE.TXT COPY.TXT\r\nECHO FINISHED\r\n",
    );
    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");

    run_until_screen_contains(
        &mut machine,
        "Overwrite",
        "COPY /-Y in a batch file should ask before it replaces a file",
    );
    submit_command(&mut machine, b"Y");

    assert_screen_contains(
        &machine,
        "FINISHED",
        "batch should continue after the answer",
    );
}

#[test]
fn batch_drive_change_applies_before_following_lines() {
    let first_floppy_image = create_test_floppy_with_program(
        b"SWITCH  BAT",
        b"B:\r\nIF EXIST TARGET.TXT ECHO FOUND\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"TARGET  TXT", b"B-ONLY\r\n");
    let machine = run_batch_command(
        boot_hle_with_two_floppy_images(first_floppy_image, second_floppy_image),
        b"SWITCH\r",
    );
    assert_screen_contains(
        &machine,
        "FOUND",
        "batch drive change should affect relative paths used by following lines",
    );
}

#[test]
fn batch_if_exist_sees_swapped_floppy_after_pause() {
    let first_floppy_image = create_test_floppy_with_program(
        b"SWAP    BAT",
        b"@ECHO OFF\r\nPAUSE\r\nIF EXIST A:\\ADISK.DAT ECHO FOUND\r\nIF NOT EXIST A:\\ADISK.DAT ECHO MISSING\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"ADISK   DAT", b"SECOND\r\n");
    let mut machine = boot_hle_with_floppy_image(first_floppy_image);

    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"SWAP\r");
    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE should display before the floppy swap",
    );

    insert_arrived_floppy(&mut machine, 0, second_floppy_image);
    submit_command(&mut machine, b" ");

    assert_screen_contains(
        &machine,
        "FOUND",
        "IF EXIST should see files on the newly inserted floppy",
    );
    assert_screen_lacks(
        &machine,
        "MISSING",
        "IF NOT EXIST should not match files on the newly inserted floppy",
    );
}

#[test]
fn batch_if_exist_sees_swapped_floppy_on_drive_c_with_hdd_present() {
    let first_floppy_image = create_test_floppy_with_program(
        b"SWAP    BAT",
        b"@ECHO OFF\r\nPAUSE\r\nIF EXIST C:\\ADISK.DAT ECHO FOUND\r\nIF NOT EXIST C:\\ADISK.DAT ECHO MISSING\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"ADISK   DAT", b"SECOND\r\n");
    let hdd_folder = TemporaryFolder::new("batch-swap-c");
    let hdd_path = hdd_folder.path().join("disk.nhd");
    fs::write(&hdd_path, create_empty_hdd(256).to_bytes()).expect("write temp HDD image");
    let mut machine = boot_hle_with_temp_hdd_and_floppy(&hdd_path, first_floppy_image);

    submit_command(&mut machine, b"C:\r");
    submit_command(&mut machine, b"CLS\r");
    type_string(&mut machine.bus, b"SWAP\r");
    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE should display before the C: floppy swap",
    );

    insert_arrived_floppy(&mut machine, 0, second_floppy_image);
    submit_command(&mut machine, b" ");

    assert_screen_contains(
        &machine,
        "FOUND",
        "IF EXIST should see files on the newly inserted C: floppy",
    );
    assert_screen_lacks(
        &machine,
        "MISSING",
        "IF NOT EXIST should not match files on the newly inserted C: floppy",
    );
}

#[test]
fn batch_copy_wildcard_from_swapped_drive_c_to_hdd_directory() {
    let first_floppy_image = create_test_floppy_with_program(
        b"SWAP    BAT",
        b"@ECHO OFF\r\nPAUSE\r\nCOPY C:\\*.* A:\\ALI_ONLY > NUL\r\nIF EXIST A:\\ALI_ONLY\\ADISK.DAT ECHO COPIED\r\nIF NOT EXIST A:\\ALI_ONLY\\ADISK.DAT ECHO MISSING\r\n",
    );
    let second_floppy_image = create_test_floppy_with_program(b"ADISK   DAT", b"SECOND\r\n");
    let hdd_folder = TemporaryFolder::new("batch-copy-c-wildcard");
    let hdd_path = hdd_folder.path().join("disk.nhd");
    fs::write(&hdd_path, create_empty_hdd(256).to_bytes()).expect("write temp HDD image");
    let mut machine = boot_hle_with_temp_hdd_and_floppy(&hdd_path, first_floppy_image);

    format_drive_a(&mut machine);
    submit_command(&mut machine, b"MD A:\\ALI_ONLY\r");
    submit_command(&mut machine, b"C:\r");
    submit_command(&mut machine, b"CLS\r");
    type_string(&mut machine.bus, b"SWAP\r");
    run_until_screen_contains(
        &mut machine,
        "Press",
        "PAUSE should display before wildcard COPY from C:",
    );

    insert_arrived_floppy(&mut machine, 0, second_floppy_image);
    submit_command(&mut machine, b" ");

    assert_screen_contains(
        &machine,
        "COPIED",
        "COPY C:\\*.* A:\\ALI_ONLY should copy files from the newly inserted C: floppy",
    );
    assert_screen_lacks(
        &machine,
        "MISSING",
        "destination file check should not fail after wildcard COPY from C:",
    );
}

#[test]
fn batch_command_c_resumes_parent_batch() {
    let machine = run_test_batch(b"COMMAND /C ECHO CHILD\r\nECHO PARENT\r\n");
    assert_screen_contains(
        &machine,
        "CHILD",
        "COMMAND /C inside a batch file should execute the child command",
    );
    assert_screen_contains(
        &machine,
        "PARENT",
        "batch execution should resume after COMMAND /C returns",
    );
}

#[test]
fn batch_command_c_preserves_external_program_errorlevel() {
    let machine = run_test_batch(b"COMMAND /C A:\\TEST.COM\r\nIF ERRORLEVEL 66 ECHO EXITOK\r\n");
    assert_screen_contains(
        &machine,
        "EXITOK",
        "COMMAND /C should preserve the external program exit code for the parent batch",
    );
}

#[test]
fn batch_command_c_bomb_reports_oom_and_returns_to_root_shell() {
    let mut machine = boot_with_batch_file(b"@ECHO OFF\r\nCOMMAND /C TEST\r\n");
    let root_program_segment_prefix = current_shell_program_segment_prefix(&mut machine);

    prepare_test_batch(&mut machine);
    type_string(&mut machine.bus, b"TEST\r");
    run_until_screen_contains(
        &mut machine,
        "Error loading program (8)",
        "Recursive COMMAND /C should stop with insufficient-memory error",
    );
    machine.run_for(BOMB_UNWIND_CYCLES);
    run_until_prompt(&mut machine);

    let restored_program_segment_prefix = current_shell_program_segment_prefix(&mut machine);
    assert_eq!(
        restored_program_segment_prefix, root_program_segment_prefix,
        "COMMAND /C bomb should unwind back to the root shell after OOM"
    );

    submit_command(&mut machine, b"VER\r");
    assert_screen_contains(
        &machine,
        "6.20",
        "Root shell should still accept commands after recursive COMMAND /C OOM",
    );
}
