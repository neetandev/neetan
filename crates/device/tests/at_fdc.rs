//! Integration tests for the AT FDC front-end.

use device::{
    floppy::FloppyImage,
    upd765a_fdc::{
        AtFloppyController, AtFloppyRequest, FdcDataRate, FdcPhase, ST0_READY_LINE_CHANGED,
        ST0_SEEK_END,
    },
};

/// DOR value: reset released, IRQ/DMA gate on, drive 0 selected, motor 0 on.
const DOR_RUNNING: u8 = 0x1C;

/// DOR bit that releases the reset.
const DOR_NOT_RESET: u8 = 0x04;

/// DOR bit that opens the gate of INT and DRQ.
const DOR_GATE: u8 = 0x08;

/// Machine cycle of a power-on insert, which makes the disk present at once.
const POWER_ON_CYCLE: u64 = 0;

/// Insert delay of a runtime insert in machine cycles.
const INSERT_DELAY_CYCLES: u64 = 500;

/// Drive time after the signal hold of a motor start at time 0, in nanoseconds.
const DRIVE_RUNNING: u64 = 600_000_000;

/// Drive time after the uPD765A took a byte written at time 0, in nanoseconds.
const COMMAND_BYTE_TAKEN: u64 = 1_000_000;

/// SENSE INTERRUPT STATUS command.
const SENSE_INTERRUPT_STATUS: u8 = 0x08;

/// ST0 of SENSE INTERRUPT STATUS without a cause.
const ST0_INVALID: u8 = 0x80;

fn image_1440k() -> FloppyImage {
    FloppyImage::from_img_bytes(&vec![0u8; 1_474_560]).unwrap()
}

/// Returns a controller whose DOR released the reset at time 0. The statuses of
/// the reset polling are taken.
fn running_fdc() -> AtFloppyController {
    let mut fdc = AtFloppyController::new();
    fdc.write_dor(DOR_RUNNING, 0);
    fdc.finish_reset_polling();
    fdc
}

/// Runs the due steps up to the first interrupt request and returns its time.
fn run_to_interrupt(fdc: &mut AtFloppyController) -> u64 {
    while let Some(now) = fdc.next_due() {
        assert_eq!(fdc.advance(now), AtFloppyRequest::None);
        if fdc.interrupt_requested() {
            return now;
        }
    }
    panic!("the controller stopped without an interrupt");
}

/// Writes the bytes of a command at `now`.
fn write_command(fdc: &mut AtFloppyController, command: &[u8], now: u64) {
    for &byte in command {
        fdc.write_data(byte, now);
    }
}

/// Takes ST0 and PCN of SENSE INTERRUPT STATUS at `now`.
fn sense_interrupt(fdc: &mut AtFloppyController, now: u64) -> (u8, u8) {
    fdc.write_data(SENSE_INTERRUPT_STATUS, now);
    (fdc.read_data(), fdc.read_data())
}

#[test]
fn power_on_holds_reset() {
    let mut fdc = AtFloppyController::new();
    assert_eq!(fdc.read_main_status(0), 0x00);
    assert!(!fdc.write_data(0x03, 0));
    assert_eq!(fdc.chip().state.phase, FdcPhase::Idle);
}

#[test]
fn dor_reset_edges() {
    let mut fdc = AtFloppyController::new();

    fdc.write_dor(DOR_RUNNING, 0);
    assert_ne!(fdc.read_main_status(0), 0x00, "MSR live after release");

    // Start a command, then assert reset: the command is aborted.
    fdc.write_data(0x06, 0);
    assert_eq!(fdc.chip().state.phase, FdcPhase::Command);
    fdc.write_dor(DOR_RUNNING & !DOR_NOT_RESET, 0);
    assert_eq!(fdc.chip().state.phase, FdcPhase::Idle);
    assert_eq!(fdc.read_main_status(0), 0x00, "MSR reads 0 while held");
    assert_eq!(fdc.next_due(), None, "a held reset polls no drive");
}

#[test]
fn reset_keeps_the_cylinder_numbers_and_the_motors() {
    let mut fdc = running_fdc();
    write_command(&mut fdc, &[0x0F, 0x00, 3], DRIVE_RUNNING);
    let now = run_to_interrupt(&mut fdc);

    fdc.write_dor(DOR_RUNNING & !DOR_NOT_RESET, now);
    fdc.write_dor(DOR_RUNNING, now);
    let now = run_to_interrupt(&mut fdc);
    assert_eq!(sense_interrupt(&mut fdc, now), (ST0_READY_LINE_CHANGED, 3));
    assert_eq!(fdc.floppy_drives()[0].resting_cylinder(), 3);
    assert!(fdc.motor_on(0));
}

/// The polling takes 8664 clocks of the controller after the release.
#[test]
fn reset_polling_follows_the_data_rate_and_gives_one_interrupt() {
    for (rate_select, delay) in [(0, 1_083_000), (1, 1_805_000), (2, 2_166_000), (3, 541_500)] {
        for soft_reset in [false, true] {
            let mut fdc = running_fdc();
            if soft_reset {
                fdc.write_dsr(0x80 | rate_select, 0);
            } else {
                fdc.write_dor(DOR_RUNNING & !DOR_NOT_RESET, 0);
                fdc.write_ccr(rate_select, 0);
                fdc.write_dor(DOR_RUNNING, 0);
            }
            assert!(!fdc.interrupt_requested());
            let now = run_to_interrupt(&mut fdc);
            assert_eq!(now, delay, "rate select {rate_select}");

            for unit in 0..4u8 {
                assert_eq!(fdc.interrupt_requested(), unit == 0, "unit {unit}");
                assert_eq!(
                    sense_interrupt(&mut fdc, now),
                    (ST0_READY_LINE_CHANGED | unit, 0)
                );
            }
            fdc.write_data(SENSE_INTERRUPT_STATUS, now);
            assert_eq!(fdc.read_data(), ST0_INVALID);
            assert!(!fdc.interrupt_requested());
        }
    }
}

/// A host that takes one status of the reset polling gets the interrupt of the
/// next seek at its end.
#[test]
fn seek_after_one_status_of_the_reset_polling_interrupts_at_its_end() {
    for unit in 0..2u8 {
        let mut fdc = AtFloppyController::new();
        fdc.write_dor(0x3C | unit, 0);
        let now = run_to_interrupt(&mut fdc);
        assert_eq!(sense_interrupt(&mut fdc, now).0, ST0_READY_LINE_CHANGED);

        write_command(&mut fdc, &[0x0F, unit, 5], now);
        assert!(!fdc.interrupt_requested());
        let end = run_to_interrupt(&mut fdc);
        assert!(end > now + 4 * 2_000_000, "the four step times passed");
        assert_eq!(sense_interrupt(&mut fdc, end), (ST0_SEEK_END | unit, 5));
    }
}

#[test]
fn finished_reset_polling_leaves_no_status() {
    let mut fdc = AtFloppyController::new();
    fdc.write_dor(DOR_RUNNING, 0);
    fdc.finish_reset_polling();
    assert_eq!(fdc.next_due(), None);
    fdc.write_data(SENSE_INTERRUPT_STATUS, 0);
    assert_eq!(fdc.read_data(), ST0_INVALID);
}

/// The interrupt of a finished seek waits behind a closed gate.
#[test]
fn gate_hides_the_interrupt_and_shows_it_again() {
    let mut fdc = running_fdc();
    write_command(&mut fdc, &[0x0F, 0x00, 2], DRIVE_RUNNING);
    let now = run_to_interrupt(&mut fdc);

    fdc.write_dor(DOR_RUNNING & !DOR_GATE, now);
    assert!(!fdc.interrupt_requested());
    fdc.write_dor(DOR_RUNNING, now);
    assert!(fdc.interrupt_requested());
    assert_eq!(sense_interrupt(&mut fdc, now), (ST0_SEEK_END, 2));
    assert!(!fdc.interrupt_requested());
}

#[test]
fn dir_change_latch_over_insert_step_and_motor() {
    let mut fdc = running_fdc();

    // Empty drive with motor on: change bit set.
    assert_eq!(fdc.read_dir(), 0xFF);

    // Motor off: bit gated away.
    fdc.write_dor(DOR_RUNNING & !0x10, 0);
    assert_eq!(fdc.read_dir(), 0x7F);
    fdc.write_dor(DOR_RUNNING, 0);

    // Insert latches the change bit until a step with media.
    fdc.insert_drive(0, image_1440k(), None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
    assert_eq!(fdc.read_dir(), 0xFF);
    fdc.clear_disk_change_on_step(0);
    assert_eq!(fdc.read_dir(), 0x7F);

    // Eject latches it again; a step without media does not clear it.
    fdc.eject_drive(0);
    fdc.clear_disk_change_on_step(0);
    assert_eq!(fdc.read_dir(), 0xFF);
}

#[test]
fn dsr_and_ccr_select_the_data_rate() {
    let rates = [
        FdcDataRate::Rate500Kbps,
        FdcDataRate::Rate300Kbps,
        FdcDataRate::Rate250Kbps,
        FdcDataRate::Rate1Mbps,
    ];
    let mut fdc = running_fdc();
    for (select, rate) in (0u8..).zip(rates) {
        fdc.write_ccr(select, 0);
        assert_eq!(fdc.data_rate(), rate);
        fdc.write_ccr(!select, 0);
        fdc.write_dsr(select, 0);
        assert_eq!(fdc.data_rate(), rate);
    }
}

#[test]
fn dsr_soft_reset_is_self_clearing() {
    let mut fdc = running_fdc();
    fdc.write_data(0x06, 0);
    assert_eq!(fdc.chip().state.phase, FdcPhase::Command);

    fdc.write_dsr(0x80, 0);
    assert_eq!(fdc.chip().state.phase, FdcPhase::Idle);
    assert_ne!(
        fdc.read_main_status(COMMAND_BYTE_TAKEN),
        0x00,
        "reset is not held"
    );

    // While DOR holds reset, DSR bit 7 does not release anything.
    fdc.write_dor(DOR_RUNNING & !DOR_NOT_RESET, 0);
    fdc.write_dsr(0x80, 0);
    assert_eq!(fdc.read_main_status(0), 0x00);
    assert_eq!(fdc.next_due(), None);
}

/// SENSE DRIVE STATUS returns Track 0, write protect and ready of the drive that
/// the DOR selects for every unit select.
#[test]
fn sense_drive_status_reports_the_selected_drive() {
    let mut fdc = running_fdc();
    let mut image = image_1440k();
    image.write_protected = true;
    fdc.insert_drive(1, image, None, POWER_ON_CYCLE, INSERT_DELAY_CYCLES);
    for unit in 0..4u8 {
        for (dor, expected) in [
            (0x3C, 0x30),
            (0x3D, 0x70),
            // The motor bit of drive 1 is clear.
            (0x1D, 0x20),
            (0xFE, 0x20),
        ] {
            fdc.write_dor(dor, 0);
            write_command(&mut fdc, &[0x04, unit], 0);
            let status = fdc.read_data();
            assert_eq!(status & 0x77, expected | unit, "unit {unit} DOR {dor:#04X}");
        }
    }
}
