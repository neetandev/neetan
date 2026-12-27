//! SEEK and RECALIBRATE of the four drives.
//!
//! In the 48 TPI mode of a 96 TPI drive one step of the controller takes the
//! head over two cylinders. The drive interface then sends two step pulses. The
//! second pulse follows half a step period after the first one. This distance
//! is an assumption: it spreads the pulses evenly over the seek. The interface
//! sends the second pulse also when the seek ends, a new seek begins, or a
//! reset or a standby stops the controller. The step count, the target and the
//! recalibrate limit count controller steps. The controller tests Track 0 on
//! its own steps. A head that rests on an odd cylinder after a change of the
//! mode keeps to the odd cylinders until it reaches Track 0, where the drive
//! ignores the second pulse.

use super::{
    DRIVE_COUNT, FdcSequencer, SequencerAction, SequencerMedium,
    timing::{ControllerDataRate, SequencerLatencies},
};
use crate::{
    floppy_drive::{MAX_STATE_TIME_OR_POSITION, StepDirection},
    upd765a_fdc::{
        FdcPhase, ST0_ABNORMAL_TERMINATION, ST0_EQUIPMENT_CHECK, ST0_NOT_READY, ST0_SEEK_END,
        SeekTarget, Upd765aFdc,
    },
};

/// Step rate units of one SRT step: the step period is 16 - SRT units.
const UPD765A_STEP_RATE_BASE: u64 = 16;

/// Whether a step pulse to the drive with the loaded head unloads the head.
/// The next data command on that drive then waits the head load time again.
/// Measured on a PC-9801VM2: after a seek with steps the first READ ID waits
/// the HLT, with HLT=01h as with HLT=19h.
pub(super) const STEP_PULSE_UNLOADS_HEAD: bool = true;

/// Cylinders the head passes in one step of the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepWidth {
    /// The drive gets one pulse for each step.
    OneCylinder,
    /// The drive gets two pulses for each step: a 96 TPI drive in its 48 TPI
    /// mode.
    TwoCylinders,
}

save_state::runtime_state_enum! {
/// Step of a seek slot that runs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekStep {
    /// No seek runs on the drive.
    Idle = 0,
    /// A tick of the internal timer: compare, then step or end.
    Tick = 1,
    /// The seek ends with its Seek End status and the interrupt.
    End = 2,
}}

save_state::runtime_state! {
/// Second pulse of a step over two cylinders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecondPulse {
    /// Drive time of the pulse in nanoseconds.
    pub due_nanoseconds: u64,
    /// Whether the step goes inward.
    pub inward: bool,
}}

save_state::runtime_state! {
/// Authoritative state of the seek of one drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeekSlotState {
    /// Step that runs next.
    pub step: SeekStep,
    /// Drive time at which the step is due in nanoseconds.
    pub due_nanoseconds: u64,
    /// Whether the seek is a RECALIBRATE.
    pub recalibrate: bool,
    /// Target cylinder of a SEEK.
    pub target: u8,
    /// Steps a RECALIBRATE issued so far.
    pub pulses: u8,
    /// Time between two steps in nanoseconds.
    pub step_period_nanoseconds: u64,
    /// Whether a step takes the head over two cylinders.
    pub two_cylinders: bool,
    /// ST0 bits of the end, without the unit select bits.
    pub end_st0: u8,
    /// Seek decision to the Seek End interrupt in nanoseconds.
    pub end_delay_nanoseconds: u64,
}}

impl SeekSlotState {
    /// Returns the state of a seek slot without a seek.
    pub(super) fn idle() -> Self {
        Self {
            step: SeekStep::Idle,
            due_nanoseconds: 0,
            recalibrate: false,
            target: 0,
            pulses: 0,
            step_period_nanoseconds: 0,
            two_cylinders: false,
            end_st0: 0,
            end_delay_nanoseconds: 0,
        }
    }

    /// Returns whether a restored slot is invalid for a controller that gives
    /// up RECALIBRATE after `recalibrate_step_limit` steps.
    pub(super) fn is_invalid(&self, recalibrate_step_limit: u8) -> bool {
        self.due_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || self.step_period_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || self.end_delay_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || self.pulses > recalibrate_step_limit
            || (self.step == SeekStep::Tick && self.step_period_nanoseconds == 0)
    }

    /// Returns the time from the first to the second pulse of a step over two
    /// cylinders in nanoseconds.
    fn second_pulse_delay(&self) -> u64 {
        self.step_period_nanoseconds / 2
    }
}

impl FdcSequencer {
    /// Starts SEEK or RECALIBRATE on a drive whose last command byte arrived
    /// at `now`. The seek keeps the step rate of the controller clock of
    /// `data_rate` and the step width. A drive that is not ready ends the seek
    /// with Not Ready. The controller turns idle and polls the ready lines.
    /// Returns [`SequencerAction::Interrupt`] when the polling reported a
    /// change.
    pub fn start_seek(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drive: usize,
        target: SeekTarget,
        data_rate: ControllerDataRate,
        step_width: StepWidth,
    ) -> SequencerAction {
        let reported = fdc.poll_ready_lines();
        let latencies = self.timing.latencies(data_rate);
        self.schedule_seek(now, fdc, drive, target, latencies, step_width);
        if reported {
            SequencerAction::Interrupt
        } else {
            SequencerAction::None
        }
    }

    /// Fills the seek slot of a drive for SEEK or RECALIBRATE.
    fn schedule_seek(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drive: usize,
        target: SeekTarget,
        latencies: SequencerLatencies,
        step_width: StepWidth,
    ) {
        let drive = drive % DRIVE_COUNT;
        let recalibrate = target == SeekTarget::TrackZero;
        let target_cylinder = match target {
            SeekTarget::Cylinder(cylinder) => cylinder,
            SeekTarget::TrackZero => 0,
        };
        let step_rate = UPD765A_STEP_RATE_BASE - u64::from(fdc.state.srt & 0x0F);
        let mut slot = SeekSlotState {
            step: SeekStep::End,
            due_nanoseconds: 0,
            recalibrate,
            target: target_cylinder,
            pulses: 0,
            step_period_nanoseconds: step_rate * latencies.step_unit_nanoseconds,
            two_cylinders: step_width == StepWidth::TwoCylinders,
            end_st0: ST0_SEEK_END,
            end_delay_nanoseconds: latencies.seek_end_nanoseconds,
        };
        if !Self::ready_input(fdc, drive) {
            slot.end_st0 = ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_NOT_READY;
            slot.due_nanoseconds = now
                .saturating_add(latencies.execution_start_nanoseconds)
                .saturating_add(latencies.seek_end_nanoseconds);
            self.state.seek_slots[drive] = slot;
            return;
        }
        let decision = now.saturating_add(latencies.execution_start_nanoseconds);
        if recalibrate {
            fdc.state.drive_cylinder[drive] = 0;
        } else if fdc.state.drive_cylinder[drive] == target_cylinder {
            slot.due_nanoseconds = decision.saturating_add(latencies.seek_end_nanoseconds);
            self.state.seek_slots[drive] = slot;
            return;
        }
        slot.step = SeekStep::Tick;
        slot.due_nanoseconds = self.next_tick(decision, latencies.step_unit_nanoseconds);
        self.state.seek_slots[drive] = slot;
    }

    /// Returns the first tick of the internal timer at or after `at`.
    fn next_tick(&self, at: u64, step_unit: u64) -> u64 {
        let origin = self.state.tick_origin_nanoseconds;
        if at <= origin {
            return origin;
        }
        origin + (at - origin).div_ceil(step_unit) * step_unit
    }

    /// Runs the due step of the seek of a drive. The controller holds one
    /// status per drive: the Seek End status replaces an untaken ready line
    /// change of the drive. It waits while the controller is busy with a
    /// command and follows when the controller turns idle.
    pub(super) fn advance_seek(
        &mut self,
        drive: usize,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> SequencerAction {
        let slot = self.state.seek_slots[drive].clone();
        let now = slot.due_nanoseconds;
        match slot.step {
            SeekStep::Idle => SequencerAction::None,
            SeekStep::Tick => self.seek_tick(drive, now, fdc, medium),
            SeekStep::End => {
                self.state.seek_slots[drive] = SeekSlotState::idle();
                let status = slot.end_st0 | drive as u8;
                if fdc.state.phase == FdcPhase::Idle {
                    fdc.state.drive_st0[drive] = status;
                    fdc.state.interrupt_pending = true;
                    SequencerAction::Interrupt
                } else {
                    fdc.state.drive_st0_waiting[drive] = status;
                    SequencerAction::None
                }
            }
        }
    }

    /// Runs one tick of a seek: it compares the head position with the
    /// target, then sends the first pulse of a step or ends the seek. A second
    /// pulse that is still owed goes ahead of the step.
    fn seek_tick(
        &mut self,
        drive: usize,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> SequencerAction {
        let slot = &mut self.state.seek_slots[drive];
        let track_zero = fdc.state.drive_equipped & (1u8 << medium.drive_number(drive)) != 0
            && medium
                .stepped_drive(drive)
                .is_some_and(|floppy_drive| floppy_drive.at_track_zero(now));
        let direction = if slot.recalibrate {
            if track_zero {
                None
            } else if slot.pulses >= fdc.recalibrate_step_limit {
                slot.end_st0 = ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK;
                None
            } else {
                slot.pulses += 1;
                Some(StepDirection::Outward)
            }
        } else {
            let cylinder = &mut fdc.state.drive_cylinder[drive];
            match slot.target.cmp(cylinder) {
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => {
                    *cylinder += 1;
                    Some(StepDirection::Inward)
                }
                std::cmp::Ordering::Less => {
                    *cylinder -= 1;
                    Some(StepDirection::Outward)
                }
            }
        };
        match direction {
            Some(direction) => {
                slot.due_nanoseconds = now.saturating_add(slot.step_period_nanoseconds);
                let second_pulse = slot.two_cylinders.then(|| SecondPulse {
                    due_nanoseconds: now.saturating_add(slot.second_pulse_delay()),
                    inward: direction == StepDirection::Inward,
                });
                self.send_second_pulse(drive, now, fdc, medium);
                self.send_step_pulse(drive, now, direction, fdc, medium);
                self.state.second_pulses[drive] = second_pulse;
                if STEP_PULSE_UNLOADS_HEAD
                    && self.state.head_loaded_drive == Some(medium.drive_number(drive))
                {
                    self.unload_head(now, medium.drives);
                }
                SequencerAction::StepPulse
            }
            None => {
                slot.step = SeekStep::End;
                slot.due_nanoseconds = now.saturating_add(slot.end_delay_nanoseconds);
                SequencerAction::None
            }
        }
    }

    /// Sends the second pulse the drive interface owes a drive, if any, at
    /// `now`.
    pub(super) fn send_second_pulse(
        &mut self,
        drive: usize,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        let Some(pulse) = self.state.second_pulses[drive].take() else {
            return;
        };
        let direction = if pulse.inward {
            StepDirection::Inward
        } else {
            StepDirection::Outward
        };
        self.send_step_pulse(drive, now, direction, fdc, medium);
    }

    /// Sends a step pulse of a unit select to its drive at `now`. A data command
    /// that waits on this drive follows the pulse.
    fn send_step_pulse(
        &mut self,
        unit: usize,
        now: u64,
        direction: StepDirection,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        if let Some(floppy_drive) = medium.stepped_drive(unit) {
            floppy_drive.step_pulse(now, direction);
            self.follow_step_pulse(now, fdc, medium);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        floppy_drive::{DriveModel, FD55GFR, FD55GFR_DUAL_SPEED, FloppyDrive},
        upd765a_fdc::{
            CTRL_FORCED_READY, CTRL_RESET, ST0_READY_LINE_CHANGED,
            sequencer::{
                DriveSelect, SequencerTiming,
                tests::{
                    DOUBLE_DENSITY, DRIVE, HIGH_DENSITY, TIMING, controller_with_step_rate, drives,
                    medium, patterned_disk, result_bytes, round_trip, run_dma, run_to_interrupt,
                    sense_interrupt, write_seek,
                },
            },
        },
    };

    #[test]
    fn seek_steps_on_the_ticks_of_the_internal_timer() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for data_rate in [HIGH_DENSITY, DOUBLE_DENSITY] {
            let latencies = timing.latencies(data_rate);
            let unit = latencies.step_unit_nanoseconds;
            for step_rate in [0x0B, 0x06] {
                for cylinders in [1u8, 10, 76] {
                    let mut drives = drives();
                    let mut fdc = controller_with_step_rate(step_rate);
                    let mut sequencer = FdcSequencer::new(timing);
                    write_seek(&mut fdc, &mut sequencer, 0, 0, Some(cylinders), data_rate);
                    let interrupt =
                        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
                    let period = u64::from(16 - step_rate) * unit;
                    assert_eq!(
                        interrupt,
                        unit + u64::from(cylinders) * period + latencies.seek_end_nanoseconds,
                        "{data_rate:?} SRT={step_rate:X} n={cylinders}"
                    );
                    assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, cylinders));
                    assert_eq!(drives[0].resting_cylinder(), cylinders);
                }
            }
        }
        assert_eq!(timing.high_density.step_unit_nanoseconds, 1_023_250);
    }

    #[test]
    fn seek_to_the_same_cylinder_ends_after_the_decode() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        let start = 700_000;
        write_seek(&mut fdc, &mut sequencer, start, 0, Some(0), HIGH_DENSITY);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt - start,
            latencies.execution_start_nanoseconds + latencies.seek_end_nanoseconds
        );
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
    }

    #[test]
    fn recalibrate_steps_out_until_track_0() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        for cylinders in [76u8, 0] {
            let mut drives = drives();
            drives[0].place_head(cylinders);
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_cylinder[0] = cylinders;
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(&mut fdc, &mut sequencer, 0, 0, None, HIGH_DENSITY);
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(
                interrupt,
                unit + u64::from(cylinders) * 5 * unit + latencies.seek_end_nanoseconds,
                "from {cylinders}"
            );
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
            assert!(drives[0].at_track_zero(interrupt));
        }
    }

    #[test]
    fn recalibrate_without_track_0_after_77_pulses_ends_with_equipment_check() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        let mut drives = drives();
        drives[0].place_head(DRIVE.last_cylinder);
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 0, None, HIGH_DENSITY);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt,
            unit + 77 * 5 * unit + latencies.seek_end_nanoseconds
        );
        assert_eq!(
            sense_interrupt(&mut fdc),
            (
                ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK,
                0
            )
        );
        assert_eq!(drives[0].resting_cylinder(), DRIVE.last_cylinder - 77);
    }

    /// Returns the drives of a machine whose register selects the drive.
    fn register_medium(
        drives: &mut [FloppyDrive; DRIVE_COUNT],
        drive: usize,
        selected: bool,
    ) -> SequencerMedium<'_> {
        SequencerMedium {
            drive_select: DriveSelect::Register { drive, selected },
            ..medium(None, drives)
        }
    }

    #[test]
    fn a_register_sends_the_steps_of_every_unit_to_the_selected_drive() {
        for unit in 0..4u8 {
            for (cylinder, end) in [(Some(5), 5), (None, 0)] {
                let mut drives = drives();
                drives[1].place_head(2);
                let mut fdc = controller_with_step_rate(0x0B);
                fdc.state.control = CTRL_FORCED_READY;
                fdc.state.drive_cylinder[usize::from(unit)] = 2;
                let mut sequencer = FdcSequencer::new(TIMING);
                write_seek(&mut fdc, &mut sequencer, 0, unit, cylinder, HIGH_DENSITY);
                let mut medium = register_medium(&mut drives, 1, true);
                let mut pulses = 0;
                loop {
                    let now = sequencer.next_due().expect("the seek runs");
                    match sequencer.advance(now, &mut fdc, &mut medium) {
                        SequencerAction::StepPulse => pulses += 1,
                        SequencerAction::Interrupt => break,
                        action => assert_eq!(action, SequencerAction::None),
                    }
                }
                assert_eq!(pulses, 2u8.abs_diff(end));
                assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END | unit, end));
                assert_eq!(
                    drives.each_ref().map(FloppyDrive::resting_cylinder),
                    [0, end, 0, 0]
                );
            }
        }
    }

    #[test]
    fn an_unselected_drive_takes_no_step_and_gives_no_track_0() {
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(TIMING);
        write_seek(&mut fdc, &mut sequencer, 0, 0, Some(5), HIGH_DENSITY);
        let mut medium = register_medium(&mut drives, 0, false);
        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 5));

        write_seek(&mut fdc, &mut sequencer, 0, 0, None, HIGH_DENSITY);
        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(
            sense_interrupt(&mut fdc).0,
            ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK
        );
        assert_eq!(drives[0].resting_cylinder(), 0);
    }

    #[test]
    fn seek_on_a_drive_without_ready_ends_with_not_ready() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 2, Some(5), HIGH_DENSITY);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt,
            latencies.execution_start_nanoseconds + latencies.seek_end_nanoseconds
        );
        assert_eq!(
            sense_interrupt(&mut fdc),
            (
                ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_NOT_READY | 2,
                0
            )
        );
        assert_eq!(drives[2].resting_cylinder(), 0);
    }

    #[test]
    fn recalibrate_of_a_unit_without_a_drive_ends_with_equipment_check() {
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        fdc.state.drive_equipped = 0x03;
        fdc.write_control(CTRL_FORCED_READY);
        let mut sequencer = FdcSequencer::new(TIMING);
        write_seek(&mut fdc, &mut sequencer, 0, 2, None, HIGH_DENSITY);
        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            sense_interrupt(&mut fdc),
            (
                ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK | 2,
                0
            )
        );
    }

    #[test]
    fn seek_to_cylinder_0_from_a_cylinder_above_the_head_ends_on_cylinder_0() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for present_cylinder in 3..=14 {
            let mut drives = drives();
            drives[0].place_head(2);
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_cylinder[0] = present_cylinder;
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(&mut fdc, &mut sequencer, 0, 0, Some(0), HIGH_DENSITY);
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
            assert_eq!(drives[0].resting_cylinder(), 0, "PCN {present_cylinder}");
            assert!(drives[0].at_track_zero(interrupt));
        }
    }

    #[test]
    fn steps_faster_than_the_drive_follows_end_on_a_wrong_cylinder() {
        let image = patterned_disk();
        let timing = SequencerTiming::upd765a(&DRIVE);
        for (step_rate, arrives) in [(0x0F, false), (0x0E, false), (0x0D, true)] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(step_rate);
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(&mut fdc, &mut sequencer, 0, 0, Some(40), HIGH_DENSITY);
            let interrupt = run_to_interrupt(
                &mut sequencer,
                &mut fdc,
                &mut medium(Some(&image), &mut drives),
            );
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 40));
            let reached = drives[0].resting_cylinder();
            assert_eq!(
                reached == 40,
                arrives,
                "SRT={step_rate:X} ends on {reached}"
            );
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            let run = run_dma(
                fdc,
                timing,
                &mut medium(Some(&image), &mut drives),
                interrupt,
                None,
                |_| 0,
            );
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[3], reached, "SRT={step_rate:X}");
        }
    }

    #[test]
    fn seeks_on_two_drives_run_in_parallel() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 0, Some(10), HIGH_DENSITY);
        write_seek(&mut fdc, &mut sequencer, 200_000, 1, Some(5), HIGH_DENSITY);
        let mut medium = medium(None, &mut drives);
        let first = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(first, unit + 5 * 5 * unit + latencies.seek_end_nanoseconds);
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END | 1, 5));
        let second = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(
            second,
            unit + 10 * 5 * unit + latencies.seek_end_nanoseconds
        );
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 10));
        assert_eq!(drives[0].resting_cylinder(), 10);
        assert_eq!(drives[1].resting_cylinder(), 5);
    }

    #[test]
    fn seek_end_during_a_command_waits_until_the_controller_is_idle() {
        let image = patterned_disk();
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 1, Some(1), HIGH_DENSITY);
        fdc.write_data(0x4A);
        fdc.write_data(0x00);
        sequencer.start(5_000_000, HIGH_DENSITY);
        let mut medium = medium(Some(&image), &mut drives);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert!(interrupt > 7_000_000, "READ ID ends after the seek");
        assert_eq!(fdc.state.drive_st0[1], 0);
        assert_eq!(fdc.state.drive_st0_waiting[1], ST0_SEEK_END | 1);
        assert_eq!(fdc.read_status() & 0x0F, 0x02, "drive 1 stays busy");
        result_bytes(&mut fdc);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
        assert!(fdc.has_waiting_drive_status());
        assert!(fdc.release_waiting_drive_statuses());
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END | 1, 1));
        assert_eq!(fdc.read_status() & 0x0F, 0);
    }

    #[test]
    fn seek_end_replaces_a_ready_change_of_the_same_drive() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 0, Some(2), HIGH_DENSITY);
        fdc.state.drive_st0[0] = ST0_READY_LINE_CHANGED;
        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 2));
        assert_eq!(sense_interrupt(&mut fdc).0, 0x80);
    }

    #[test]
    fn seek_start_reports_a_pending_ready_line_change() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut fdc = controller_with_step_rate(0x0B);
        fdc.state.drive_ready_line = 0x01;
        fdc.state.drive_ready_reported = 0x00;
        let mut sequencer = FdcSequencer::new(timing);
        for byte in [0x0F, 0x01, 3] {
            fdc.write_data(byte);
        }
        let action = sequencer.start_seek(
            0,
            &mut fdc,
            1,
            SeekTarget::Cylinder(3),
            HIGH_DENSITY,
            StepWidth::OneCylinder,
        );
        assert_eq!(action, SequencerAction::Interrupt);
        assert_eq!(sense_interrupt(&mut fdc), (ST0_READY_LINE_CHANGED, 0));
    }

    #[test]
    fn state_captured_during_a_seek_or_the_reset_poll_resumes_it() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for reset in [false, true] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.latch_ready_line(0, true);
            let mut sequencer = FdcSequencer::new(timing);
            if reset {
                fdc.write_control(CTRL_RESET);
                sequencer.assert_reset(0, &mut fdc, &mut drives);
                fdc.write_control(0);
                sequencer.release_reset(0, HIGH_DENSITY);
            } else {
                write_seek(&mut fdc, &mut sequencer, 0, 0, Some(10), HIGH_DENSITY);
            }
            {
                let mut medium = medium(None, &mut drives);
                while let Some(now) = sequencer.next_due() {
                    if now > 500_000 && !reset || now > 0 && reset {
                        break;
                    }
                    sequencer.advance(now, &mut fdc, &mut medium);
                }
            }
            let sequencer_state = sequencer.capture_state();
            let drive_states: Vec<_> = drives.iter().map(FloppyDrive::capture_state).collect();
            let fdc_state = fdc.state.clone();
            let first = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            let first_cylinder = drives[0].resting_cylinder();

            assert!(FdcSequencer::validate_state(&sequencer_state, &fdc).is_ok());
            let mut restored = FdcSequencer::new(timing);
            restored.restore_state(sequencer_state);
            let mut restored_drives = self::drives();
            for (drive, state) in restored_drives.iter_mut().zip(drive_states) {
                assert!(drive.validate_state(&state).is_ok());
                drive.restore_state(state);
            }
            fdc.state = fdc_state;
            let second = run_to_interrupt(
                &mut restored,
                &mut fdc,
                &mut medium(None, &mut restored_drives),
            );
            assert_eq!(second, first, "reset {reset}");
            assert_eq!(restored_drives[0].resting_cylinder(), first_cylinder);
        }
    }

    #[test]
    fn a_upd72065_gives_up_recalibrate_after_255_steps() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        let mut drives = drives();
        let mut fdc = Upd765aFdc::new_upd72065();
        fdc.state.drive_equipped = 0x03;
        for byte in [0x03, 0xDF, 0x02] {
            fdc.write_data(byte);
        }
        fdc.write_control(CTRL_FORCED_READY);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(&mut fdc, &mut sequencer, 0, 2, None, HIGH_DENSITY);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt,
            unit + 255 * 3 * unit + latencies.seek_end_nanoseconds
        );
        assert_eq!(
            sense_interrupt(&mut fdc).0,
            ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK | 2
        );

        let mut state = sequencer.capture_state();
        state.seek_slots[2].pulses = 255;
        assert!(FdcSequencer::validate_state(&state, &fdc).is_ok());
        assert!(FdcSequencer::validate_state(&state, &Upd765aFdc::new()).is_err());
    }

    /// Starts a SEEK, or a RECALIBRATE when `cylinder` is `None`, on drive 0 with
    /// two cylinders per step.
    fn start_wide_seek(
        sequencer: &mut FdcSequencer,
        fdc: &mut Upd765aFdc,
        now: u64,
        cylinder: Option<u8>,
    ) {
        let target = cylinder.map_or(SeekTarget::TrackZero, SeekTarget::Cylinder);
        sequencer.start_seek(now, fdc, 0, target, DOUBLE_DENSITY, StepWidth::TwoCylinders);
    }

    /// The step rate value Dh gives 3.07 ms for each cylinder at the 4 MHz clock
    /// of the drive with two speeds, and 2.56 ms at the 4.8 MHz clock of the
    /// drive with one speed.
    #[test]
    fn a_step_over_two_cylinders_reaches_every_second_cylinder() {
        for model in [FD55GFR_DUAL_SPEED, FD55GFR] {
            let timing = SequencerTiming::upd765a(&model);
            let latencies = timing.double_density;
            let period = 3 * latencies.step_unit_nanoseconds;
            let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(model));
            let mut fdc = controller_with_step_rate(0x0D);
            let mut sequencer = FdcSequencer::new(timing);
            let mut now = 0;
            for (target, steps) in [(Some(39), 39), (Some(3), 36), (Some(4), 1), (None, 4)] {
                start_wide_seek(&mut sequencer, &mut fdc, now, target);
                let first_tick = sequencer.next_due().unwrap();
                now = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
                assert_eq!(
                    now,
                    first_tick + steps * period + latencies.seek_end_nanoseconds,
                    "{target:?}"
                );
                let cylinder = target.unwrap_or(0);
                assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, cylinder));
                assert_eq!(drives[0].resting_cylinder(), 2 * cylinder);
                assert_eq!(drives[0].cylinder_at(now), 2 * cylinder);
            }
        }
    }

    #[test]
    fn the_second_pulse_of_a_step_follows_whatever_the_controller_does_next() {
        /// Event between the two pulses.
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Event {
            Seek(u8),
            Reset,
            Standby,
        }

        /// Drive that takes the pulses of two seeks in succession.
        const FAST_DRIVE: DriveModel = DriveModel {
            rotor_step_time_nanoseconds: 1_000,
            ..FD55GFR_DUAL_SPEED
        };

        let timing = SequencerTiming::upd765a(&FAST_DRIVE);
        for (event, rest) in [
            (Event::Seek(1), 2),
            (Event::Seek(0), 0),
            (Event::Seek(2), 4),
            (Event::Reset, 2),
            (Event::Standby, 2),
        ] {
            let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(FAST_DRIVE));
            let mut medium = medium(None, &mut drives);
            let mut fdc = controller_with_step_rate(0x0D);
            let mut sequencer = FdcSequencer::new(timing);
            start_wide_seek(&mut sequencer, &mut fdc, 0, Some(1));
            let first_pulse = sequencer.next_due().unwrap();
            sequencer.advance(first_pulse, &mut fdc, &mut medium);
            let between = first_pulse + 100_000;
            match event {
                Event::Seek(target) => {
                    start_wide_seek(&mut sequencer, &mut fdc, between, Some(target));
                }
                Event::Reset => {
                    sequencer.software_reset(between, &mut fdc, medium.drives, DOUBLE_DENSITY)
                }
                Event::Standby => sequencer.enter_standby(between),
            }
            while let Some(now) = sequencer.next_due() {
                sequencer.advance(now, &mut fdc, &mut medium);
            }
            assert_eq!(medium.drives[0].resting_cylinder(), rest, "{event:?}");
        }
    }

    #[test]
    fn a_wide_step_from_an_odd_cylinder_keeps_to_odd_cylinders_or_stops_at_track_0() {
        let timing = SequencerTiming::upd765a(&FD55GFR_DUAL_SPEED);
        for (target, steps, rest) in [(None, 3, 0), (Some(4), 2, 9)] {
            let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(FD55GFR_DUAL_SPEED));
            drives[0].place_head(5);
            let mut fdc = controller_with_step_rate(0x0D);
            fdc.state.drive_cylinder[0] = 2;
            let mut sequencer = FdcSequencer::new(timing);
            start_wide_seek(&mut sequencer, &mut fdc, 0, target);
            let unit = timing.double_density.step_unit_nanoseconds;
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(
                interrupt,
                unit + steps * 3 * unit + timing.double_density.seek_end_nanoseconds
            );
            assert_eq!(
                sense_interrupt(&mut fdc),
                (ST0_SEEK_END, target.unwrap_or(0))
            );
            assert_eq!(drives[0].resting_cylinder(), rest);
        }
    }

    #[test]
    fn state_captured_between_the_two_pulses_of_a_step_resumes_the_seek() {
        let timing = SequencerTiming::upd765a(&FD55GFR_DUAL_SPEED);
        let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(FD55GFR_DUAL_SPEED));
        let mut fdc = controller_with_step_rate(0x0D);
        let mut sequencer = FdcSequencer::new(timing);
        start_wide_seek(&mut sequencer, &mut fdc, 0, Some(1));
        let first_tick = sequencer.next_due().unwrap();
        sequencer.advance(first_tick, &mut fdc, &mut medium(None, &mut drives));
        let state = round_trip(&sequencer.capture_state());
        assert!(state.second_pulses[0].is_some());
        assert!(FdcSequencer::validate_state(&state, &fdc).is_ok());

        let mut restored = FdcSequencer::new(timing);
        restored.restore_state(state);
        run_to_interrupt(&mut restored, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(drives[0].resting_cylinder(), 2);

        let mut corrupt = restored.capture_state();
        corrupt.second_pulses[0] = Some(SecondPulse {
            due_nanoseconds: MAX_STATE_TIME_OR_POSITION + 1,
            inward: true,
        });
        assert!(FdcSequencer::validate_state(&corrupt, &fdc).is_err());
    }
}
