//! Integration tests for the uPD72065 FDC specialization.

use device::upd765a_fdc::{FdcAction, FdcCommand, FdcPhase, ST0_SEEK_END, SeekTarget, Upd765aFdc};

/// Issues a READ DATA command up to the start of the execution phase.
fn issue_read_data(fdc: &mut Upd765aFdc) -> FdcAction {
    fdc.write_data(0x06);
    let mut action = FdcAction::None;
    for parameter in [0x00u8, 0, 0, 1, 3, 8, 0x74, 0xFF] {
        action = fdc.write_data(parameter);
    }
    action
}

/// Issues a SCAN command and returns the final action.
fn issue_scan(fdc: &mut Upd765aFdc, command: u8, eot: u8, stp: u8) -> FdcAction {
    fdc.write_data(command);
    let mut action = FdcAction::None;
    for parameter in [0x00u8, 0, 0, 1, 0, eot, 0x74, stp] {
        action = fdc.write_data(parameter);
    }
    action
}

#[test]
fn auxiliary_reset_aborts_command() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.set_drive_ready_mask(0x01);
    fdc.state.drive_cylinder[0] = 42;

    let action = issue_read_data(&mut fdc);
    assert_eq!(action, FdcAction::StartReadData);
    assert_eq!(fdc.state.phase, FdcPhase::Execution);

    fdc.write_auxiliary_command(0x36);
    assert_eq!(fdc.state.phase, FdcPhase::Idle);
    assert_eq!(fdc.state.active_command, FdcCommand::None);
    assert_eq!(fdc.state.drive_cylinder[0], 42, "head position survives");
}

#[test]
fn auxiliary_reset_keeps_the_forced_ready_signal() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.set_forced_ready(true);
    fdc.write_auxiliary_command(0x36);
    assert!(fdc.forced_ready());
    fdc.set_forced_ready(false);
    assert!(!fdc.forced_ready());
}

#[test]
fn standby_set_and_reset_gate_command_writes() {
    let mut fdc = Upd765aFdc::new_upd72065();
    assert!(!fdc.standby());

    fdc.write_auxiliary_command(0x35);
    assert!(fdc.standby());
    assert_eq!(fdc.write_data(0x06), FdcAction::None);
    assert_eq!(fdc.state.phase, FdcPhase::Idle);

    fdc.write_auxiliary_command(0x34);
    assert!(!fdc.standby());
    fdc.write_data(0x06);
    assert_eq!(fdc.state.phase, FdcPhase::Command);

    fdc.write_auxiliary_command(0x35);
    fdc.write_auxiliary_command(0x36);
    assert_eq!(issue_read_data(&mut fdc), FdcAction::StartReadData);
}

/// A ready change during a standby gives its status at the end of the standby.
#[test]
fn ready_polling_pauses_during_a_standby() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.latch_ready_line(0, true);
    fdc.write_auxiliary_command(0x35);
    assert!(!fdc.signal_ready_line_change(0, false));
    assert!(!fdc.drive_status_pending());
    fdc.write_auxiliary_command(0x34);
    assert!(fdc.drive_status_pending());
    fdc.write_data(0x08);
    assert_eq!(fdc.read_data(), 0xC8);
    fdc.read_data();
    assert!(!fdc.drive_status_pending());
}

#[test]
fn unknown_auxiliary_commands_are_ignored() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.write_auxiliary_command(0x00);
    fdc.write_auxiliary_command(0xFF);
    assert!(!fdc.standby());
    assert_eq!(fdc.state.phase, FdcPhase::Idle);
}

#[test]
fn scan_equal_hit_reports_satisfied_sector() {
    let mut fdc = Upd765aFdc::new_upd72065();
    assert_eq!(issue_scan(&mut fdc, 0x11, 8, 1), FdcAction::StartScan);

    fdc.begin_scan_sector(&[0x01, 0x02]);
    fdc.write_data(0x01);
    fdc.write_data(0x02);
    assert!(fdc.execution_sector_done());
    assert!(fdc.scan_sector_satisfied());
}

#[test]
fn scan_low_or_equal_and_high_or_equal_verdicts() {
    let mut fdc = Upd765aFdc::new_upd72065();
    issue_scan(&mut fdc, 0x19, 8, 1);
    fdc.begin_scan_sector(&[0x10, 0x30]);
    fdc.write_data(0x20);
    fdc.write_data(0x30);
    assert!(fdc.scan_sector_satisfied(), "disk <= host holds");

    // Read the result away so a new command can start.
    fdc.complete_success();
    while fdc.state.phase == FdcPhase::Result {
        fdc.read_data();
    }

    issue_scan(&mut fdc, 0x1D, 8, 1);
    fdc.begin_scan_sector(&[0x10, 0x30]);
    fdc.write_data(0x20);
    fdc.write_data(0x30);
    assert!(
        !fdc.scan_sector_satisfied(),
        "disk >= host fails on 0x10 < 0x20"
    );
}

#[test]
fn scan_step_two_reports_alternate_stepping() {
    let mut fdc = Upd765aFdc::new_upd72065();
    issue_scan(&mut fdc, 0x11, 7, 2);
    assert_eq!(fdc.scan_step(), 2);
}

#[test]
fn recalibrate_reaches_track_zero_within_255_steps() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.state.drive_cylinder[0] = 200;

    fdc.write_data(0x07);
    let action = fdc.write_data(0x00);
    assert_eq!(
        action,
        FdcAction::StartSeek {
            drive: 0,
            target: SeekTarget::TrackZero
        }
    );
    fdc.complete_seek_at_once(0, SeekTarget::TrackZero);
    assert_eq!(fdc.state.drive_cylinder[0], 0);
    assert_eq!(fdc.state.drive_st0[0], ST0_SEEK_END);
}

#[test]
fn recalibrate_at_255_steps_reaches_track_zero() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.state.drive_cylinder[0] = 255;

    fdc.write_data(0x07);
    let action = fdc.write_data(0x00);
    assert_eq!(
        action,
        FdcAction::StartSeek {
            drive: 0,
            target: SeekTarget::TrackZero
        }
    );
    fdc.complete_seek_at_once(0, SeekTarget::TrackZero);
    assert_eq!(fdc.state.drive_cylinder[0], 0);
    assert_eq!(fdc.state.drive_st0[0], ST0_SEEK_END);
}

#[test]
fn dma_execution_fifo_serves_bytes_without_ndm() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.set_drive_ready_mask(0x01);
    issue_read_data(&mut fdc);

    fdc.begin_execution_read(&[0xDE, 0xAD]);
    assert_eq!(fdc.read_status(), 0x10, "MSR shows only controller busy");
    assert_eq!(fdc.read_data(), 0xDE);
    assert_eq!(fdc.read_data(), 0xAD);
    assert!(fdc.execution_sector_done());
}

#[test]
fn sense_drive_status_reports_the_head_of_the_command() {
    let mut fdc = Upd765aFdc::new_upd72065();
    for head_and_drive in [0x01u8, 0x05] {
        fdc.write_data(0x04);
        fdc.write_data(head_and_drive);
        assert_eq!(fdc.read_data() & 0x07, head_and_drive);
    }
}

#[test]
fn ready_mask_reflects_motor_and_media() {
    let mut fdc = Upd765aFdc::new_upd72065();
    fdc.set_drive_ready_mask(0x02);
    assert_eq!(fdc.state.drive_has_disk, 0x02);
    fdc.set_drive_write_protected_mask(0x01);
    assert_eq!(fdc.state.drive_write_protected, 0x01);
}
