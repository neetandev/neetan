//! The quick save and the quick load of a session with the removable media
//! changes a snapshot asks for.

use std::time::Instant;

use common::{info, warn};
use save_state::{MachineStateBlob, MediaKind, MediaMismatch, MediaSlot, SaveStateError};

use super::{
    Session,
    disk_change::DiskChange,
    hotkey_message::HotkeyMessage,
    removable_media::{
        RemovableMediaAction, RemovableMediaRollback, RemovableMediaSelection,
        RemovableMediaTransaction, apply_media_and_state_transactionally,
        plan_removable_media_actions,
    },
};
use crate::{host::Host, input::KeyboardForwardingState};

impl Session {
    /// Captures the machine state into the runtime snapshot.
    pub(super) fn quick_save(&mut self) {
        match self.machine.capture_state() {
            Ok(snapshot) => {
                self.runtime_snapshot = Some(snapshot);
                info!("Quick save captured");
                self.show_message(HotkeyMessage::QuickSaveCreated);
            }
            Err(error) => {
                warn!("Quick save failed: {error}");
                self.show_message(HotkeyMessage::QuickSaveFailed);
            }
        }
    }

    /// Returns the current host-selected removable media state.
    fn removable_media_selection(&self, mismatch: &MediaMismatch) -> RemovableMediaSelection {
        let cassette = mismatch.entries().iter().find_map(|entry| {
            let binding = entry.expected().or(entry.active())?;
            (binding.slot.kind == MediaKind::Cassette).then_some(entry.active().is_some())
        });
        RemovableMediaSelection {
            floppy: [self.fdd1_index, self.fdd2_index],
            cdrom: self.cdrom_index,
            cassette,
        }
    }

    /// Applies one planned removable-media change.
    fn apply_removable_media_action(&mut self, action: RemovableMediaAction) -> Result<(), String> {
        match action {
            RemovableMediaAction::EjectFloppy { drive } => self.eject_floppy(drive)?,
            RemovableMediaAction::SelectFloppy { drive, index } => {
                self.select_floppy(drive, index)?;
            }
            RemovableMediaAction::EjectCdRom => self.eject_cdrom(),
            RemovableMediaAction::SelectCdRom { index } => {
                self.select_cdrom(index)?;
            }
            RemovableMediaAction::EjectCassette => self.eject_cassette(),
            RemovableMediaAction::SelectCassette => self.select_cassette()?,
        }
        Ok(())
    }

    /// Restores a previously recorded removable-media selection.
    fn restore_removable_media_selection(
        &mut self,
        rollback: &RemovableMediaRollback,
    ) -> Result<(), String> {
        let selection = rollback.selection;
        for (drive, &selected) in selection.floppy.iter().enumerate() {
            let current = match drive {
                0 => self.fdd1_index,
                1 => self.fdd2_index,
                _ => unreachable!(),
            };
            let slot = MediaSlot::new(MediaKind::Floppy, drive as u32);
            if current == selected && !rollback.slots.contains(&slot) {
                continue;
            }
            match selected {
                Some(index) => self.select_floppy(drive, index)?,
                None => self.eject_floppy(drive)?,
            }
        }
        let cdrom_slot = MediaSlot::new(MediaKind::CdRom, 0);
        if self.cdrom_index != selection.cdrom || rollback.slots.contains(&cdrom_slot) {
            match selection.cdrom {
                Some(index) => self.select_cdrom(index)?,
                None => self.eject_cdrom(),
            }
        }
        let cassette_slot = MediaSlot::new(MediaKind::Cassette, 0);
        if let Some(cassette_mounted) = selection.cassette
            && rollback.slots.contains(&cassette_slot)
        {
            if cassette_mounted {
                self.select_cassette()?;
            } else {
                self.eject_cassette();
            }
        }
        Ok(())
    }

    /// Plans snapshot media changes and captures their rollback selection.
    fn removable_media_transaction(
        &mut self,
        mismatch: &MediaMismatch,
    ) -> Result<(Vec<RemovableMediaAction>, RemovableMediaRollback), String> {
        let actions = plan_removable_media_actions(
            mismatch,
            &self.fdd1_entries,
            &self.fdd2_entries,
            &self.cdrom_entries,
            self.config.cassette.as_deref(),
        )?;
        let previous = RemovableMediaRollback {
            selection: self.removable_media_selection(mismatch),
            slots: actions.iter().map(|action| action.slot()).collect(),
        };
        Ok((actions, previous))
    }

    /// Restores one runtime snapshot, including its removable-media set.
    fn restore_runtime_snapshot(
        &mut self,
        snapshot: &MachineStateBlob,
    ) -> Result<(), SaveStateError> {
        let mismatch = match self.machine.restore_state(snapshot) {
            Err(SaveStateError::MediaMismatch(mismatch)) => mismatch,
            result => return result,
        };
        info!("Quick load is changing removable media: {mismatch}");
        let rollback_snapshot = self.machine.capture_state()?;
        let (actions, previous_media) =
            self.removable_media_transaction(&mismatch)
                .map_err(|error| {
                    SaveStateError::InvalidInvariant(format!(
                        "quick load media change failed: {mismatch}: {error}"
                    ))
                })?;
        if actions
            .iter()
            .any(|action| action.slot().kind == MediaKind::Floppy)
        {
            self.flush_floppies_before_swap().map_err(|error| {
                SaveStateError::InvalidInvariant(format!(
                    "quick load media change cancelled: {error}"
                ))
            })?;
        }
        apply_media_and_state_transactionally(
            self,
            RemovableMediaTransaction {
                actions,
                previous_media,
                previous_state: rollback_snapshot,
            },
            Session::apply_removable_media_action,
            |session| {
                session
                    .machine
                    .restore_state(snapshot)
                    .map_err(|error| error.to_string())
            },
            Session::restore_removable_media_selection,
            |session, rollback_snapshot| {
                session
                    .machine
                    .restore_state(rollback_snapshot)
                    .map_err(|error| error.to_string())
            },
        )
        .map_err(|error| {
            SaveStateError::InvalidInvariant(format!(
                "quick load media change failed: {mismatch}: {error}"
            ))
        })
    }

    /// Restores the runtime snapshot and resumes the audio. A pending write of
    /// a floppy disk cancels the quick load and opens the error dialog.
    pub(super) fn quick_load(&mut self, host: &mut Host) {
        if self.load_runtime_snapshot() {
            self.update_joystick(host);
            self.last_emulation_tick = Instant::now();
            self.set_fast_forward(false, host);
            host.audio_engine.reset_buffer();
            host.audio_engine.resume();
        } else {
            self.show_cancelled_change(DiskChange::QuickLoad, host);
        }
    }

    /// Restores the runtime snapshot and passes the held mouse buttons to the
    /// machine. Returns whether the machine has the state of the snapshot. A
    /// message reports the result, except for a quick load that a pending write
    /// of a floppy disk cancels.
    fn load_runtime_snapshot(&mut self) -> bool {
        let Some(snapshot) = self.runtime_snapshot.take() else {
            warn!("Quick load ignored because no runtime snapshot exists");
            self.show_message(HotkeyMessage::QuickSaveMissing);
            return false;
        };
        let restore_result = self.restore_runtime_snapshot(&snapshot);
        self.runtime_snapshot = Some(snapshot);
        match restore_result {
            Ok(()) => {
                self.forget_guest_ejected_floppies();
                self.cycle_overshoot = 0;
                self.cycle_fraction = 0.0;
                self.mouse_dx = 0.0;
                self.mouse_dy = 0.0;
                self.keyboard_forwarding_state = KeyboardForwardingState::new();
                self.machine.set_mouse_buttons(
                    self.mouse_left,
                    self.mouse_right,
                    self.mouse_middle,
                );
                info!("Quick load restored");
                self.show_message(HotkeyMessage::QuickSaveLoaded);
                true
            }
            Err(error) => {
                warn!("Quick load failed: {error}");
                if self.cancelled_flush.is_none() {
                    self.show_message(HotkeyMessage::QuickLoadFailed);
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFolder;
    use save_state::{
        MediaBinding, MediaBindingId, MediaKind, MediaManifest, MediaMismatch, MediaSlot,
        ResourceIdentity,
    };

    use crate::session::{
        hotkey_message::HotkeyMessage,
        test_support::{
            CallLog, FakeMachine, empty_state, fake_machine, floppy_entries, session_with,
        },
    };

    /// The difference of a snapshot without a disk to a machine with a disk in drive 1.
    fn additional_floppy() -> MediaMismatch {
        let active = MediaBinding {
            identifier: MediaBindingId::new("floppy-0").unwrap(),
            slot: MediaSlot::new(MediaKind::Floppy, 0),
            source_path: None,
            media_type: "floppy".to_owned(),
            identity: ResourceIdentity::from_bytes(b"floppy-0"),
            geometry: None,
            write_protected: false,
            backend_generation: None,
        };
        MediaManifest::new(Vec::new())
            .unwrap()
            .compare_current(&MediaManifest::new(vec![active]).unwrap())
            .unwrap()
            .unwrap()
    }

    /// Verifies that the quick save and the quick load show their result.
    #[test]
    fn the_quick_save_and_the_quick_load_show_their_result() {
        let mut session = session_with(fake_machine(&CallLog::default()));
        assert!(!session.load_runtime_snapshot());
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::QuickSaveMissing)
        );
        session.quick_save();
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::QuickSaveCreated)
        );
        assert!(session.load_runtime_snapshot());
        assert_eq!(session.last_message(), Some(HotkeyMessage::QuickSaveLoaded));
    }

    /// Verifies that a failed quick save and a failed quick load show their failure.
    #[test]
    fn a_failed_quick_save_and_a_failed_quick_load_show_their_failure() {
        let mut session = session_with(FakeMachine {
            fails_states: true,
            ..fake_machine(&CallLog::default())
        });
        session.quick_save();
        assert_eq!(session.last_message(), Some(HotkeyMessage::QuickSaveFailed));
        session.runtime_snapshot = Some(empty_state());
        assert!(!session.load_runtime_snapshot());
        assert_eq!(session.last_message(), Some(HotkeyMessage::QuickLoadFailed));
        assert!(session.runtime_snapshot.is_some());
    }

    /// Verifies that a pending write cancels a quick load that changes a floppy disk before any
    /// medium changes and shows no message, and that the quick load ejects the disk after a
    /// successful write.
    #[test]
    fn a_pending_write_cancels_a_quick_load_with_a_floppy_change() {
        const MESSAGE: &str = "floppy image /games/a.d88 could not be written";
        for pending_write in [Some(MESSAGE), None] {
            let log = CallLog::default();
            let folder = TemporaryFolder::new("session_quick_load");
            let machine = FakeMachine {
                media_mismatch: Some(additional_floppy()),
                ..fake_machine(&log)
            };
            machine.pending_floppies.set([pending_write, None]);
            let mut session = session_with(machine);
            session.runtime_snapshot = Some(empty_state());
            session.fdd1_entries = floppy_entries(&folder, ["a.d88", "b.d88"]);
            session.fdd1_index = Some(0);

            let is_loaded = session.load_runtime_snapshot();
            let is_cancelled = pending_write.is_some();
            assert_eq!(is_loaded, !is_cancelled);
            assert_eq!(
                session.last_message(),
                is_loaded.then_some(HotkeyMessage::QuickSaveLoaded)
            );
            assert_eq!(session.cancelled_flush.is_some(), is_cancelled);
            assert_eq!(session.fdd1_index.is_some(), is_cancelled);
            assert_eq!(log.borrow().contains(&"eject floppy 0"), !is_cancelled);
        }
    }
}
