//! The emulation of a session: the audio paced frame, fast forward and the
//! hard reset.

use std::time::{Duration, Instant};

use common::{Machine, info, warn};
use device::floppy::file::insert_floppy_from_path;

use super::{Session, SessionExit, disk_change::DiskChange, hotkey_message::HotkeyMessage};
use crate::{
    host::Host,
    machines::{initialize_machine, sdl_host_date_time_source},
};

/// The most audio steps of one emulation frame.
const MAX_AUDIO_STEPS: usize = 40;

/// The audio sample rate as a float.
const SAMPLE_RATE: f64 = audio_engine::SAMPLE_RATE as f64;

/// Emulation speed multiplier applied while fast forward is held.
const FAST_FORWARD_FACTOR: f64 = 8.0;

/// Upper bound on the wall-clock interval used to pace a fast-forward step,
/// preventing a large burst after a host stall.
const FAST_FORWARD_MAX_ELAPSED: Duration = Duration::from_millis(100);

impl Session {
    /// Runs the emulation for one frame, polls the drive activity while the
    /// emulation runs and ticks the text extractor.
    pub(crate) fn run_frame(&mut self, host: &mut Host) {
        self.run_emulation(host);
        if self.overlay.is_none() {
            self.poll_drive_activity(Instant::now());
        }
        self.machine.tick_text_extractor();
    }

    /// Replaces the machine with a new one. The keys, mouse buttons and
    /// joystick controls the host holds stay held on the new machine. A pending
    /// write of a floppy disk cancels the reset and opens the error dialog.
    pub(super) fn hard_reset(&mut self, host: &mut Host) {
        if self.replace_machine() {
            self.update_joystick(host);
            host.audio_engine.reset_buffer();
        } else {
            self.show_cancelled_change(DiskChange::HardReset, host);
        }
    }

    /// Flushes the media of the machine, creates the machine again and
    /// inserts the current image of every drive. An empty drive stays empty.
    /// The new machine takes over the battery-backed memory, the held keys and
    /// the held mouse buttons. Returns whether the new machine is in place. A
    /// message reports the result, except for a reset that a pending write of a
    /// floppy disk cancels.
    fn replace_machine(&mut self) -> bool {
        if let Err(error) = self.flush_media_before_reset() {
            warn!("Hard reset cancelled: {error}");
            return false;
        }

        let mut machine = match initialize_machine(
            &self.config,
            audio_engine::SAMPLE_RATE as u32,
            sdl_host_date_time_source(),
        ) {
            Ok(machine) => machine,
            Err(error) => {
                warn!("Hard reset failed to re-create the machine: {error:#}");
                self.show_message(HotkeyMessage::HardResetFailed);
                return false;
            }
        };

        if self.config.enable_extractor {
            machine.install_text_extractor(Box::new(text_extractor::ClipboardExtractor::new()));
        }

        self.hand_over_battery_memory(machine.as_mut());
        self.insert_current_media(machine.as_mut());

        self.machine = machine;
        self.cpu_hz = self.machine.cpu_clock_hz();
        self.cycle_overshoot = 0;
        self.cycle_fraction = 0.0;
        self.keyboard_forwarding_state
            .press_held_keys(self.machine.as_mut());
        self.machine
            .set_mouse_buttons(self.mouse_left, self.mouse_right, self.mouse_middle);
        info!("Hard reset complete");
        self.show_message(HotkeyMessage::HardResetComplete);
        true
    }

    /// Gives `machine` the battery-backed memory of the current machine.
    fn hand_over_battery_memory(&self, machine: &mut dyn Machine) {
        if let Some(battery_memory) = self.machine.battery_memory() {
            machine.restore_battery_memory(battery_memory);
        }
    }

    /// Inserts the current image of every drive into `machine`. A drive without
    /// a current image stays empty. A failed insert is logged and leaves the
    /// drive without a current image.
    ///
    /// The first insert attaches the CD-ROM drive on some machines. With
    /// configured images and no current disc, the first image is inserted and
    /// ejected, and the machine starts with an empty drive.
    fn insert_current_media(&mut self, machine: &mut dyn Machine) {
        for (drive, entries, current) in [
            (0, &self.fdd1_entries, &mut self.fdd1_index),
            (1, &self.fdd2_entries, &mut self.fdd2_index),
        ] {
            let Some(entry) = current.and_then(|index| entries.get(index)) else {
                continue;
            };
            let number = drive + 1;
            match insert_floppy_from_path(machine, drive, &entry.path) {
                Ok(description) => info!(
                    "Re-inserted FDD{number}: {description} from {}",
                    entry.path.display()
                ),
                Err(error) => {
                    warn!("Hard reset failed to re-insert FDD{number}: {error}");
                    *current = None;
                }
            }
        }

        let Some(entry) = self
            .cdrom_index
            .and_then(|index| self.cdrom_entries.get(index))
            .or(self.cdrom_entries.first())
        else {
            return;
        };
        match machine.insert_cdrom(&entry.path) {
            Ok(_) if self.cdrom_index.is_none() => {
                machine.eject_cdrom();
                info!("The CD-ROM drive stays empty");
            }
            Ok(description) => info!(
                "Re-inserted CD-ROM: {description} from {}",
                entry.path.display()
            ),
            Err(error) => {
                warn!("Hard reset failed to re-insert CD-ROM: {error}");
                self.cdrom_index = None;
            }
        }
    }

    /// Starts or stops fast forward. Fast forward pauses the audio.
    pub(super) fn set_fast_forward(&mut self, enabled: bool, host: &mut Host) {
        if enabled == self.fast_forward {
            return;
        }
        self.fast_forward = enabled;
        if enabled {
            self.last_emulation_tick = Instant::now();
            host.audio_engine.pause();
        } else {
            host.audio_engine.reset_buffer();
            host.audio_engine.resume();
        }
    }

    /// Runs the machine until the audio engine holds its target buffer, or
    /// at the fast forward rate while fast forward is held. Then forgets the
    /// floppies that the guest ejected.
    fn run_emulation(&mut self, host: &mut Host) {
        if self.overlay.is_some() {
            return;
        }

        if self.mouse_captured {
            let dx = self.mouse_dx.round() as i16;
            let dy = self.mouse_dy.round() as i16;
            self.machine.push_mouse_delta(dx, dy);
            self.mouse_dx = 0.0;
            self.mouse_dy = 0.0;
        }

        if self.fast_forward {
            self.run_emulation_fast_forward(host);
        } else {
            self.run_emulation_audio_paced(host);
        }
        self.forget_guest_ejected_floppies();
    }

    /// Runs the machine until the audio engine holds its target buffer.
    fn run_emulation_audio_paced(&mut self, host: &mut Host) {
        let audio_engine = &mut host.audio_engine;
        for _ in 0..MAX_AUDIO_STEPS {
            let needed_frames = audio_engine.frames_needed() as u64;
            if needed_frames == 0 {
                break;
            }
            self.run_audio_step(needed_frames);
            audio_engine.push_samples(self.machine.as_mut());

            if self.machine.shutdown_requested() {
                info!("Guest triggered system shutdown");
                self.request_exit(SessionExit::GuestShutdown);
                return;
            }
        }
    }

    /// Runs the machine for an audio step of `frames` and returns the cycles of
    /// the step. The fraction of a cycle carries to the next step. The cycles
    /// that earlier steps ran past their budget count toward this step, and the
    /// cycles this step runs past its budget count toward the next steps.
    fn run_audio_step(&mut self, frames: u64) -> u64 {
        let exact_cycles = frames as f64 * self.cpu_hz / SAMPLE_RATE + self.cycle_fraction;
        let cycles = exact_cycles.floor();
        self.cycle_fraction = exact_cycles - cycles;
        let cycles = cycles as u64;
        if self.cycle_overshoot >= cycles {
            self.cycle_overshoot -= cycles;
            return cycles;
        }
        let budget = cycles - self.cycle_overshoot;
        self.cycle_overshoot = self.machine.run_for(budget).saturating_sub(budget);
        cycles
    }

    /// Runs the machine at the fast forward rate for the time since the last
    /// step and drops its audio.
    fn run_emulation_fast_forward(&mut self, host: &mut Host) {
        let elapsed = self
            .last_emulation_tick
            .elapsed()
            .min(FAST_FORWARD_MAX_ELAPSED);
        self.last_emulation_tick = Instant::now();

        let target_cycles = (elapsed.as_secs_f64() * self.cpu_hz * FAST_FORWARD_FACTOR) as u64;
        let mut ran = 0u64;
        while ran < target_cycles {
            ran += self.run_audio_step(audio_engine::STEP_FRAMES as u64);
            host.audio_engine.discard_samples(self.machine.as_mut());

            if self.machine.shutdown_requested() {
                info!("Guest triggered system shutdown");
                self.request_exit(SessionExit::GuestShutdown);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, path::PathBuf, rc::Rc};

    use common::temporary::TemporaryFolder;

    use super::super::test_support::{CallLog, fake_machine, floppy_entries, session_with};
    use crate::{media_dialog::ImageEntry, session::hotkey_message::HotkeyMessage};

    /// A session with two images for each drive and the second image of each
    /// drive as the current one. The folder holds the floppy images.
    fn session_with_second_images() -> (TemporaryFolder, super::Session) {
        let folder = TemporaryFolder::new("session_emulation");
        let mut session = session_with(fake_machine(&CallLog::default()));
        session.fdd1_entries = floppy_entries(&folder, ["first-a.d88", "first-b.d88"]);
        session.fdd2_entries = floppy_entries(&folder, ["second-a.d88", "second-b.d88"]);
        session.cdrom_entries = vec![
            ImageEntry::new(PathBuf::from("disc-a.cue")),
            ImageEntry::new(PathBuf::from("disc-b.cue")),
        ];
        session.fdd1_index = Some(1);
        session.fdd2_index = Some(1);
        session.cdrom_index = Some(1);
        (folder, session)
    }

    /// Verifies that the cycles a machine runs past each budget count toward
    /// the following audio steps.
    #[test]
    fn audio_steps_carry_the_cycles_run_past_the_budget() {
        const STEP_FRAMES: u64 = 240;
        const STEP_CYCLES: u64 = 40_000;
        const STEPS: u64 = 1_000;
        for overshoot_cycles in [7, 50_000] {
            let ran_cycles = Rc::new(Cell::new(0));
            let mut machine = fake_machine(&CallLog::default());
            machine.overshoot_cycles = overshoot_cycles;
            machine.ran_cycles = Some(Rc::clone(&ran_cycles));
            let mut session = session_with(machine);
            for _ in 0..STEPS {
                session.run_audio_step(STEP_FRAMES);
            }
            let expected = STEP_CYCLES * STEPS;
            assert!(
                (expected..=expected + overshoot_cycles).contains(&ran_cycles.get()),
                "{} cycles instead of {expected} with an overshoot of {overshoot_cycles}",
                ran_cycles.get()
            );
        }
    }

    /// Verifies that the audio steps of one hour run the exact cycles of one hour
    /// on a clock whose step is a fraction of a cycle.
    #[test]
    fn audio_steps_carry_the_fraction_of_a_cycle() {
        const CPU_CLOCK_HZ: u64 = 3_579_545;
        const STEP_FRAMES: u64 = 240;
        const STEPS_PER_HOUR: u64 = 720_000;
        let ran_cycles = Rc::new(Cell::new(0));
        let mut machine = fake_machine(&CallLog::default());
        machine.ran_cycles = Some(Rc::clone(&ran_cycles));
        let mut session = session_with(machine);
        session.cpu_hz = CPU_CLOCK_HZ as f64;
        let stepped_cycles: u64 = (0..STEPS_PER_HOUR)
            .map(|_| session.run_audio_step(STEP_FRAMES))
            .sum();
        let expected = CPU_CLOCK_HZ * 3_600;
        assert!(stepped_cycles.abs_diff(expected) <= 1, "{stepped_cycles}");
        assert_eq!(ran_cycles.get(), stepped_cycles);
    }

    /// Verifies that a completed hard reset shows its message.
    #[cfg(feature = "pc98")]
    #[test]
    fn a_new_machine_shows_the_completed_hard_reset() {
        let mut session = session_with(fake_machine(&CallLog::default()));
        assert!(session.replace_machine());
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::HardResetComplete)
        );
    }

    /// Verifies that a hard reset without a new machine shows its failure.
    #[test]
    fn a_machine_that_cannot_be_created_shows_the_failed_hard_reset() {
        let folder = TemporaryFolder::new("session_hard_reset");
        let mut session = session_with(fake_machine(&CallLog::default()));
        session.config.hdd1 = Some(folder.path().join("missing.hdi"));
        assert!(!session.replace_machine());
        assert_eq!(session.last_message(), Some(HotkeyMessage::HardResetFailed));
    }

    /// Verifies that the error dialog alone reports a hard reset that a pending write cancels.
    #[test]
    fn a_cancelled_hard_reset_shows_no_message() {
        let machine = fake_machine(&CallLog::default());
        machine
            .pending_floppies
            .set([Some("floppy image /games/a.d88 could not be written"), None]);
        let mut session = session_with(machine);
        assert!(!session.replace_machine());
        assert!(session.cancelled_flush.is_some());
        assert_eq!(session.last_message(), None);
    }

    /// Verifies that the new machine takes over the battery-backed memory.
    #[test]
    fn the_new_machine_takes_over_the_battery_memory() {
        let mut current = fake_machine(&CallLog::default());
        current.battery_memory = Some(vec![1, 2, 3]);
        let session = session_with(current);
        let mut machine = fake_machine(&CallLog::default());
        session.hand_over_battery_memory(&mut machine);
        assert_eq!(machine.battery_memory, Some(vec![1, 2, 3]));
    }

    /// Verifies that the current image of each drive goes into the same drive
    /// of the new machine.
    #[test]
    fn the_current_image_of_each_drive_goes_into_the_new_machine() {
        let log = CallLog::default();
        let (_folder, mut session) = session_with_second_images();
        let mut machine = fake_machine(&log);
        session.insert_current_media(&mut machine);
        assert_eq!(
            *log.borrow(),
            ["insert floppy 0", "insert floppy 1", "insert cdrom"]
        );
        assert_eq!(
            machine.inserted_names,
            ["first-b.d88", "second-b.d88", "disc-b.cue"]
        );
        assert_eq!(session.fdd1_index, Some(1));
        assert_eq!(session.fdd2_index, Some(1));
        assert_eq!(session.cdrom_index, Some(1));
    }

    /// Verifies that an empty drive stays empty.
    #[test]
    fn an_empty_drive_stays_empty() {
        let log = CallLog::default();
        let (_folder, mut session) = session_with_second_images();
        session.fdd1_index = None;
        session.cdrom_index = None;
        let mut machine = fake_machine(&log);
        session.insert_current_media(&mut machine);
        assert_eq!(
            *log.borrow(),
            ["insert floppy 1", "insert cdrom", "eject cdrom"]
        );
        assert_eq!(session.fdd1_index, None);
        assert_eq!(session.fdd2_index, Some(1));
        assert_eq!(session.cdrom_index, None);
    }

    /// Verifies that the CD-ROM drive is left alone without configured images.
    #[test]
    fn no_configured_disc_leaves_the_cdrom_drive_alone() {
        let log = CallLog::default();
        let (_folder, mut session) = session_with_second_images();
        session.cdrom_entries.clear();
        session.cdrom_index = None;
        let mut machine = fake_machine(&log);
        session.insert_current_media(&mut machine);
        assert_eq!(*log.borrow(), ["insert floppy 0", "insert floppy 1"]);
        assert_eq!(session.cdrom_index, None);
    }

    /// Verifies that a failed insert leaves its drive without a current image
    /// and keeps the other drives.
    #[test]
    fn a_failed_insert_leaves_its_drive_empty() {
        for (unreadable, expected) in [
            ("first-b.d88", [None, Some(1), Some(1)]),
            ("second-b.d88", [Some(1), None, Some(1)]),
            ("disc-b.cue", [Some(1), Some(1), None]),
        ] {
            let (_folder, mut session) = session_with_second_images();
            let mut machine = fake_machine(&CallLog::default());
            machine.unreadable_image = Some(unreadable);
            session.insert_current_media(&mut machine);
            assert_eq!(
                [session.fdd1_index, session.fdd2_index, session.cdrom_index],
                expected,
                "{unreadable}"
            );
        }
    }
}
