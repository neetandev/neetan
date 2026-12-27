//! Reset and standby of the controller.
//!
//! A reset line ends every operation while the host holds it and starts the
//! ready polling at its release. The SOFTWARE RESET command of the uPD72065
//! gives the state of a hardware reset (Inside X68000, FDC commands). The model
//! assumes that its ready polling follows after the time measured on a uPD765A.
//!
//! SET STANDBY of the uPD72065 stops the internal clock, and the controller
//! keeps its state and its outputs (Inside X68000, FDC commands). Every time
//! the controller counts pauses until RESET STANDBY. The disk keeps turning. An
//! ID search, a wait for the index and a found sector whose data field has not
//! begun start the search again at the end of the standby. A data field or a
//! format track in progress lost its bytes during the standby. The model
//! assumes that it ends with Overrun at the end of the standby.

use super::{
    DRIVE_COUNT, FdcSequencer, NEVER, SequencerAction, SequencerMedium, SequencerStep,
    seek::SeekStep, timing::ControllerDataRate,
};
use crate::{
    floppy_drive::FloppyDrive,
    upd765a_fdc::{FdcPhase, ST0_READY_LINE_CHANGED, ST1_OVERRUN, Upd765aFdc},
};

impl FdcSequencer {
    /// Holds the controller in reset from `now`: every operation ends, the head
    /// load ends, and the ready polling stops with every drive reported as not ready. The
    /// drive interface still sends the second pulse of a step.
    pub fn assert_reset(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
    ) {
        self.unload_head(now, drives);
        let busy = self.state.status_busy_until_nanoseconds;
        let origin = self.state.tick_origin_nanoseconds;
        let second_pulses = self.state.second_pulses.clone();
        self.state = Self::new(self.timing).state;
        self.state.second_pulses = second_pulses;
        self.state.status_busy_until_nanoseconds = busy;
        self.state.tick_origin_nanoseconds = origin;
        fdc.state.drive_ready_reported = 0;
        fdc.state.ready_polling_held = true;
    }

    /// Releases the reset at `now`. The ready polling follows after the reset
    /// polling latency of the controller clock of `data_rate`, and the internal
    /// timer restarts with it.
    pub fn release_reset(&mut self, now: u64, data_rate: ControllerDataRate) {
        let latencies = self.timing.latencies(data_rate);
        self.state.reset_poll_pending = true;
        self.state.reset_poll_nanoseconds = now.saturating_add(latencies.reset_poll_nanoseconds);
        self.state.tick_origin_nanoseconds = self.state.reset_poll_nanoseconds;
    }

    /// Ends the ready polling after a reset release at once, as if the host had
    /// taken each of its statuses.
    pub fn finish_reset_polling(&mut self, fdc: &mut Upd765aFdc) {
        self.state.reset_poll_pending = false;
        fdc.state.ready_polling_held = false;
        fdc.state.drive_ready_reported = fdc.state.drive_ready_line;
    }

    /// Follows a reset command at `now` that has no reset line: every operation
    /// and a standby end, and the ready polling follows after the reset polling
    /// latency of the controller clock of `data_rate`.
    pub fn software_reset(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
        data_rate: ControllerDataRate,
    ) {
        self.assert_reset(now, fdc, drives);
        self.release_reset(now, data_rate);
    }

    /// Stops the controller clock at `now`. No step of the controller is due
    /// until [`Self::leave_standby`] or a reset.
    pub fn enter_standby(&mut self, now: u64) {
        self.state.standby_since_nanoseconds.get_or_insert(now);
    }

    /// Starts the controller clock again at `now`. Every time the controller
    /// counts ends later by the length of the standby. The running command
    /// then follows the drive and the disk as they are at `now`. A search
    /// starts again and takes no sector it found before the standby. A data
    /// field or a format track in progress ends with Overrun.
    pub fn leave_standby(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        let Some(since) = self.state.standby_since_nanoseconds.take() else {
            return;
        };
        let pause = now.saturating_sub(since);
        let state = &mut self.state;
        let running_times = [
            &mut state.status_busy_until_nanoseconds,
            &mut state.reset_poll_nanoseconds,
            &mut state.head_unload_nanoseconds,
        ];
        for time in running_times {
            if (since..NEVER).contains(time) {
                *time = time.saturating_add(pause);
            }
        }
        state.tick_origin_nanoseconds = state.tick_origin_nanoseconds.saturating_add(pause);
        for slot in &mut state.seek_slots {
            if slot.step != SeekStep::Idle {
                slot.due_nanoseconds = slot.due_nanoseconds.saturating_add(pause);
            }
        }
        if state.step != SequencerStep::Idle && state.wait.position.is_none() && !state.wait.held {
            state.wait.time_nanoseconds = state.wait.time_nanoseconds.saturating_add(pause);
        }
        if !self.resume_at_spindle(now, fdc, medium) {
            self.follow_spindle(now, fdc, medium);
        }
    }

    /// Resumes a command at `now` that waited for a spindle position when the
    /// standby began. Returns `false` for any other command and for a drive
    /// that is no longer ready.
    fn resume_at_spindle(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> bool {
        if fdc.state.phase != FdcPhase::Execution || self.lost_ready_signal(fdc) {
            return false;
        }
        match self.state.step {
            SequencerStep::DataByte
            | SequencerStep::SectorEnd
            | SequencerStep::FormatIdByte
            | SequencerStep::FormatEnd => {
                self.schedule_completion(fdc, now, true, 0, ST1_OVERRUN, 0);
                true
            }
            SequencerStep::IdFound
            | SequencerStep::SearchEnd
            | SequencerStep::SectorSkipped
            | SequencerStep::FormatIndex
            | SequencerStep::DiagnosticIndex => {
                self.discard_sector_status();
                if medium.image.is_none() && self.follow_removal(now, fdc) {
                    return true;
                }
                let active = medium.active(fdc);
                if !self.end_protected_write(now, fdc, &active) {
                    self.restart_search(now, fdc, &active);
                }
                true
            }
            SequencerStep::Idle
            | SequencerStep::Start
            | SequencerStep::HeadLoad
            | SequencerStep::SectorStored
            | SequencerStep::Complete
            | SequencerStep::Interrupt => false,
        }
    }

    /// Polls the ready lines after a reset release. Every drive whose RDY
    /// input is active reports a ready line change. The forced ready signal and
    /// a pull-up hold RDY active on all four unit selects.
    pub(super) fn poll_after_reset(&mut self, fdc: &mut Upd765aFdc) -> SequencerAction {
        self.state.reset_poll_pending = false;
        fdc.state.ready_polling_held = false;
        let ready_held = fdc.ready_input_held();
        let mut reported = false;
        for drive in 0..DRIVE_COUNT {
            let mask = 1u8 << drive;
            let ready =
                ready_held || fdc.state.drive_equipped & fdc.state.drive_ready_line & mask != 0;
            if ready && fdc.state.drive_st0[drive] == 0 {
                fdc.state.drive_st0[drive] = ST0_READY_LINE_CHANGED | drive as u8;
                reported = true;
            }
        }
        fdc.state.drive_ready_reported = fdc.state.drive_ready_line;
        if reported && fdc.state.phase == FdcPhase::Idle {
            fdc.state.interrupt_pending = true;
            SequencerAction::Interrupt
        } else {
            SequencerAction::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        floppy::{
            FloppyImage,
            d88::{D88_DELETED_MARK, D88_STATUS_DELETED},
        },
        upd765a_fdc::{
            AuxiliaryCommand, CTRL_FORCED_READY, CTRL_RESET, MSR_RQM, ST0_NOT_READY, ST0_SEEK_END,
            ST1_END_OF_CYLINDER, ST1_NO_DATA, ST1_NOT_WRITABLE,
            sequencer::{
                SequencerTiming,
                tests::{
                    DRIVE, HIGH_DENSITY, LATENCIES, SECTOR_BYTES, SPECIFY_NON_DMA, TIMING,
                    controller_with_command, controller_with_step_rate, disk_with_sector, drives,
                    medium, patterned_disk, result_bytes, run_to_interrupt, sense_interrupt,
                    track_disk, write_seek,
                },
            },
        },
    };

    #[test]
    fn reset_ends_a_running_seek() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        fdc.latch_ready_line(0, true);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 0, Some(10), HIGH_DENSITY);
        let mut medium = medium(None, &mut drives);
        while let Some(now) = sequencer.next_due() {
            if now > 12_000_000 {
                break;
            }
            sequencer.advance(now, &mut fdc, &mut medium);
        }
        fdc.write_control(CTRL_RESET);
        sequencer.assert_reset(12_000_000, &mut fdc, medium.drives);
        assert_eq!(sequencer.next_due(), None);
        fdc.write_control(0);
        sequencer.release_reset(13_000_000, HIGH_DENSITY);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(
            interrupt,
            13_000_000 + timing.high_density.reset_poll_nanoseconds
        );
        let (status, _) = sense_interrupt(&mut fdc);
        assert_eq!(status, ST0_READY_LINE_CHANGED);
        assert_eq!(sense_interrupt(&mut fdc).0, 0x80);
        assert_eq!(sequencer.next_due(), None);
        let cylinder = medium.drives[0].resting_cylinder();
        assert!(
            (1..10).contains(&cylinder),
            "the head stopped at {cylinder}"
        );
    }

    #[test]
    fn reset_release_polls_the_ready_lines() {
        for (control, has_disk, expected) in [
            (0x00, 0x01, vec![0xC0]),
            (CTRL_FORCED_READY, 0x01, vec![0xC0, 0xC1, 0xC2, 0xC3]),
        ] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_has_disk = has_disk;
            fdc.latch_ready_line(0, true);
            let mut sequencer = FdcSequencer::new(TIMING);
            fdc.write_control(control | CTRL_RESET);
            assert!(fdc.reset_asserted_by_control());
            sequencer.assert_reset(1_000_000, &mut fdc, &mut drives);
            let release = 2_000_000;
            fdc.write_control(control);
            assert!(fdc.reset_released_by_control());
            sequencer.release_reset(release, HIGH_DENSITY);
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(interrupt, release + LATENCIES.reset_poll_nanoseconds);
            let mut statuses = Vec::new();
            loop {
                let (status, _) = sense_interrupt(&mut fdc);
                if status == 0x80 {
                    break;
                }
                statuses.push(status);
            }
            assert_eq!(statuses, expected, "control {control:02X}");
        }
    }

    /// Returns a uPD72065 after SPECIFY with SRT = Bh and a disk in drive 0.
    fn upd72065() -> Upd765aFdc {
        let mut fdc = Upd765aFdc::new_upd72065();
        fdc.state.drive_has_disk = 0x01;
        fdc.latch_ready_line(0, true);
        for byte in [0x03, 0xBF, 0x02] {
            fdc.write_data(byte);
        }
        fdc
    }

    #[test]
    fn software_reset_ends_every_operation_and_polls_the_ready_lines() {
        for in_standby in [false, true] {
            let mut drives = drives();
            let mut fdc = upd72065();
            let mut sequencer = FdcSequencer::new(TIMING);
            write_seek(&mut fdc, &mut sequencer, 0, 0, Some(10), HIGH_DENSITY);
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            sequencer.start(0, HIGH_DENSITY);
            if in_standby {
                fdc.write_auxiliary_command(0x35);
                sequencer.enter_standby(500_000);
            }

            let reset = 700_000;
            let command = fdc.write_auxiliary_command(0x36);
            assert_eq!(command, Some(AuxiliaryCommand::SoftwareReset));
            sequencer.software_reset(reset, &mut fdc, &mut drives, HIGH_DENSITY);
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(interrupt, reset + LATENCIES.reset_poll_nanoseconds);
            assert_eq!(sense_interrupt(&mut fdc).0, ST0_READY_LINE_CHANGED);
            assert_eq!(sense_interrupt(&mut fdc).0, 0x80);
            assert_eq!(sequencer.next_due(), None);
            assert_eq!(drives[0].resting_cylinder(), 0);
        }
    }

    #[test]
    fn standby_pauses_a_seek_and_the_busy_time() {
        let pause = 300_000_000;
        let mut interrupts = Vec::new();
        for in_standby in [false, true] {
            let mut drives = drives();
            let mut medium = medium(None, &mut drives);
            let mut fdc = upd72065();
            let mut sequencer = FdcSequencer::new(TIMING);
            write_seek(&mut fdc, &mut sequencer, 0, 0, Some(10), HIGH_DENSITY);
            let first_tick = sequencer.next_due().unwrap();
            sequencer.advance(first_tick, &mut fdc, &mut medium);
            if in_standby {
                sequencer.state.status_busy_until_nanoseconds = first_tick + 10;
                sequencer.enter_standby(first_tick);
                assert_eq!(sequencer.next_due(), None);
                let end = first_tick + pause;
                assert_eq!(sequencer.filter_status(end, MSR_RQM), 0);
                let state = sequencer.capture_state();
                assert!(FdcSequencer::validate_state(&state, &fdc).is_ok());
                sequencer.leave_standby(end, &mut fdc, &mut medium);
                assert_eq!(sequencer.filter_status(end + 9, MSR_RQM), 0);
                assert_eq!(sequencer.filter_status(end + 10, MSR_RQM), MSR_RQM);
            }
            interrupts.push(run_to_interrupt(&mut sequencer, &mut fdc, &mut medium));
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 10));
        }
        assert_eq!(interrupts[1], interrupts[0] + pause);
    }

    #[test]
    fn standby_pauses_a_data_command_that_follows_the_drive_afterwards() {
        let image = patterned_disk();
        for disk_returns in [false, true] {
            let mut drives = drives();
            let mut fdc = upd72065();
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, HIGH_DENSITY);
            sequencer.enter_standby(1_000);
            if !disk_returns {
                fdc.state.drive_has_disk = 0;
            }
            let mut medium = medium(disk_returns.then_some(&image), &mut drives);
            sequencer.follow_spindle(2_000, &mut fdc, &mut medium);
            assert_eq!(sequencer.next_due(), None);
            let end = 50_000_000;
            sequencer.leave_standby(end, &mut fdc, &mut medium);
            let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
            assert!(interrupt > end);
            let expected = if disk_returns {
                0
            } else {
                0x40 | ST0_NOT_READY
            };
            assert_eq!(result_bytes(&mut fdc)[0], expected);
        }
    }

    /// Runs a non-DMA command and puts the controller into standby when `step`
    /// is due next. Another disk is in the drive at the end of the standby.
    /// Returns the result, the read bytes, the number of formatted tracks and
    /// the time from the end of the standby to the interrupt.
    fn run_with_standby(
        command: &[u8],
        disks: [&FloppyImage; 2],
        step: SequencerStep,
    ) -> (Vec<u8>, Vec<u8>, usize, u64) {
        let pause = 1_234_567_890;
        let mut drives = drives();
        let mut fdc = controller_with_command(SPECIFY_NON_DMA, command);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut wake = None;
        let mut last_byte = 0;
        let mut bytes = Vec::new();
        let mut formatted = 0;
        while let Some(now) = sequencer.next_due() {
            let image = disks[usize::from(wake.is_some())];
            match sequencer.advance(now, &mut fdc, &mut medium(Some(image), &mut drives)) {
                SequencerAction::TransferByte => {
                    assert!(now > last_byte && wake.is_none_or(|wake| now > wake));
                    last_byte = now;
                    if fdc.state.exec_reading {
                        bytes.push(fdc.read_data());
                    } else {
                        fdc.write_data(0x01);
                    }
                }
                SequencerAction::FormatTrack { .. } => formatted += 1,
                SequencerAction::Interrupt => {
                    let delay = now - wake.expect("the standby ended");
                    return (result_bytes(&mut fdc), bytes, formatted, delay);
                }
                SequencerAction::StoreSector { .. }
                | SequencerAction::None
                | SequencerAction::StepPulse => {}
            }
            if wake.is_none() && sequencer.state.step == step {
                sequencer.enter_standby(now);
                let end = now + pause;
                let mut medium = medium(Some(disks[1]), &mut drives);
                sequencer.leave_standby(end, &mut fdc, &mut medium);
                wake = Some(end);
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    #[test]
    fn a_search_starts_again_on_the_disk_in_the_drive_after_a_standby() {
        let first_disk = disk_with_sector(0, D88_DELETED_MARK, D88_STATUS_DELETED);
        let contents: Vec<Vec<u8>> = (1..=3).map(|value| vec![value; SECTOR_BYTES]).collect();
        let second_disk = track_disk(&[
            (3, 3, contents[2].clone()),
            (2, 3, contents[1].clone()),
            (1, 3, contents[0].clone()),
        ]);
        let disks = [&first_disk, &second_disk];
        for (opcode, step, order) in [
            (0x46, SequencerStep::IdFound, [0, 1]),
            (0x66, SequencerStep::SectorSkipped, [0, 1]),
            (0x42, SequencerStep::DiagnosticIndex, [2, 1]),
        ] {
            let command = [opcode, 0, 0, 0, 1, 3, 2, 0x35, 0xFF];
            let (result, bytes, _, _) = run_with_standby(&command, disks, step);
            let diagnostic = opcode == 0x42;
            let st1 = ST1_END_OF_CYLINDER | if diagnostic { ST1_NO_DATA } else { 0 };
            assert_eq!(result[..3], [0x40, st1, 0], "{step:?}");
            let expected = order.map(|index: usize| contents[index].clone()).concat();
            assert!(bytes == expected, "{step:?}");
        }

        let command = [0x4D, 0, 3, 8, 0x35, 0xE5];
        let (result, _, formatted, _) =
            run_with_standby(&command, disks, SequencerStep::FormatIndex);
        assert_eq!((result[0], formatted), (0, 1));
    }

    #[test]
    fn a_protected_disk_that_arrives_during_a_standby_keeps_its_data() {
        let first_disk = patterned_disk();
        let mut protected_disk = patterned_disk();
        protected_disk.write_protected = true;
        let write: &[u8] = &[0x45, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];
        let format: &[u8] = &[0x4D, 0, 3, 8, 0x35, 0xE5];
        for (command, step) in [
            (write, SequencerStep::IdFound),
            (format, SequencerStep::FormatIndex),
        ] {
            let (result, _, formatted, delay) =
                run_with_standby(command, [&first_disk, &protected_disk], step);
            assert_eq!(result[..3], [0x40, ST1_NOT_WRITABLE, 0], "{step:?}");
            let completion = LATENCIES.write_completion_nanoseconds;
            assert_eq!((formatted, delay), (0, completion), "{step:?}");
        }
    }

    #[test]
    fn a_data_field_or_a_format_track_in_progress_overruns_at_the_end_of_a_standby() {
        let image = patterned_disk();
        let read: &[u8] = &[0x46, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];
        let write: &[u8] = &[0x45, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];
        let format: &[u8] = &[0x4D, 0, 3, 8, 0x35, 0xE5];
        for (command, step, completion) in [
            (
                read,
                SequencerStep::DataByte,
                LATENCIES.read_completion_nanoseconds,
            ),
            (
                read,
                SequencerStep::SectorEnd,
                LATENCIES.read_completion_nanoseconds,
            ),
            (
                write,
                SequencerStep::DataByte,
                LATENCIES.write_completion_nanoseconds,
            ),
            (
                format,
                SequencerStep::FormatIdByte,
                LATENCIES.write_completion_nanoseconds,
            ),
            (
                format,
                SequencerStep::FormatEnd,
                LATENCIES.write_completion_nanoseconds,
            ),
        ] {
            let (result, _, formatted, delay) = run_with_standby(command, [&image; 2], step);
            assert_eq!(result[..3], [0x40, ST1_OVERRUN, 0], "{step:?}");
            assert_eq!((formatted, delay), (0, completion), "{step:?}");
        }
    }
}
