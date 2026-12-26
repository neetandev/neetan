//! The write back in front of a disk change. A failed write whose changes stay
//! in memory cancels the change, and the user can discard those changes.

use common::FlushError;

use super::{Session, flush_guarded, flush_machine_media, overlay::SessionOverlay};
use crate::{host::Host, manager::error_dialog::ErrorDialog, media_dialog::MediaChoice};

/// An action that replaces or removes floppy disks.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum DiskChange {
    /// The choice of the media dialog.
    Media(MediaChoice),
    /// The hard reset.
    HardReset,
    /// The quick load.
    QuickLoad,
}

impl Session {
    /// Decides whether a disk change can follow a flush with `result`. A write
    /// that failed for good is kept for the end of the session. A pending
    /// write cancels the change and is an error, unless the user discards it.
    fn check_flush_result(&mut self, result: Result<(), FlushError>) -> Result<(), String> {
        let Err(FlushError { messages, pending }) = result else {
            return Ok(());
        };
        if !messages.is_empty() {
            self.earlier_flush_errors.push(FlushError {
                messages,
                pending: Vec::new(),
            });
        }
        if pending.is_empty() {
            return Ok(());
        }
        if let Some(discarded) = self.discarded_writes.as_mut() {
            discarded.extend(pending);
            return Ok(());
        }
        let error = FlushError {
            messages: Vec::new(),
            pending,
        };
        let message = error.to_string();
        self.cancelled_flush = Some(error);
        Err(message)
    }

    /// Writes the floppy disks back before a floppy swap or eject. An error
    /// cancels the change.
    pub(super) fn flush_floppies_before_swap(&mut self) -> Result<(), String> {
        let machine = self.machine.as_mut();
        let result = flush_guarded("floppy disks", || machine.flush_floppies());
        self.check_flush_result(result)
    }

    /// Writes all media back before a hard reset. An error cancels the reset.
    pub(super) fn flush_media_before_reset(&mut self) -> Result<(), String> {
        let result = flush_machine_media(self.machine.as_mut());
        self.check_flush_result(result)
    }

    /// Opens the error dialog when a failed write cancelled `change`.
    pub(super) fn show_cancelled_change(&mut self, change: DiskChange, host: &mut Host) {
        if let Some(error) = self.cancelled_flush.take()
            && host.gui_available()
        {
            let dialog = Box::new(ErrorDialog::disk_change_cancelled(&error));
            self.open_overlay(SessionOverlay::Error { dialog, change }, host);
        }
    }

    /// Runs `change` again and discards the pending writes of the disks that
    /// it replaces or removes.
    pub(super) fn repeat_change(&mut self, change: DiskChange, host: &mut Host) {
        self.discard_writes(|session| match change {
            DiskChange::Media(choice) => session.apply_media_choice(choice),
            DiskChange::HardReset => session.hard_reset(host),
            DiskChange::QuickLoad => session.quick_load(host),
        });
    }

    /// Runs `change` with pending writes allowed. Keeps the writes that are
    /// lost after it for the end of the session. A disk that stays in its
    /// drive keeps its pending writes.
    fn discard_writes(&mut self, change: impl FnOnce(&mut Self)) {
        self.discarded_writes = Some(Vec::new());
        change(self);
        let mut lost = self.discarded_writes.take().unwrap_or_default();
        if lost.is_empty() {
            return;
        }
        let machine = self.machine.as_mut();
        if let Err(remaining) = flush_guarded("floppy disks", || machine.flush_floppies()) {
            lost.retain(|message| !remaining.pending.contains(message));
        }
        if !lost.is_empty() {
            self.earlier_flush_errors.push(FlushError {
                messages: lost,
                pending: Vec::new(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use common::{FlushError, temporary::TemporaryFolder};

    use super::super::{
        Session,
        test_support::{CallLog, FakeMachine, fake_machine, floppy_entries, session_with},
    };

    /// The error of the disk in drive 1.
    const FIRST: &str = "floppy image /games/a.d88 could not be written";

    /// The error of the disk in drive 2.
    const SECOND: &str = "floppy image /games/b.d88 could not be written";

    /// A session over `machine` with two images for drive 1, the first one
    /// inserted. The folder holds the images.
    fn session_with_floppies(machine: FakeMachine) -> (TemporaryFolder, Session) {
        let folder = TemporaryFolder::new("session_disk_change");
        let mut session = session_with(machine);
        session.fdd1_entries = floppy_entries(&folder, ["a.d88", "b.d88"]);
        session.fdd1_index = Some(0);
        (folder, session)
    }

    /// Whether `log` holds the insert or the eject of a disk.
    fn has_disk_change(log: &CallLog) -> bool {
        log.borrow()
            .iter()
            .any(|call| call.contains("insert") || call.contains("eject"))
    }

    /// Verifies that a pending write cancels an eject, a swap and a reset, that the session keeps
    /// its disk, and that a later successful flush leaves no error.
    #[test]
    fn a_pending_write_cancels_the_disk_change() {
        let log = CallLog::default();
        let machine = fake_machine(&log);
        let pending = machine.pending_floppies.clone();
        let (_folder, mut session) = session_with_floppies(machine);
        pending.set([Some(FIRST), None]);

        let expected = Err(FIRST.to_owned());
        assert_eq!(session.eject_floppy(0), expected);
        assert_eq!(session.select_floppy(0, 1), expected);
        assert_eq!(session.flush_media_before_reset(), expected);
        assert_eq!(session.fdd1_index, Some(0));
        assert!(session.cancelled_flush.is_some());
        assert!(!has_disk_change(&log));

        pending.set([None, None]);
        assert_eq!(session.select_floppy(0, 1), Ok(()));
        assert_eq!(session.fdd1_index, Some(1));
        assert_eq!(session.flush_media(), Ok(()));
    }

    /// Verifies that the cancelled change holds the pending writes only, and that the end of the
    /// session reports the write that failed for good.
    #[test]
    fn a_cancelled_change_names_the_pending_writes_only() {
        let machine = FakeMachine {
            floppy_flush_error: Some(SECOND),
            ..fake_machine(&CallLog::default())
        };
        let pending = machine.pending_floppies.clone();
        let (_folder, mut session) = session_with_floppies(machine);
        pending.set([Some(FIRST), None]);

        assert_eq!(session.eject_floppy(0), Err(FIRST.to_owned()));
        assert_eq!(session.cancelled_flush, Some(FlushError::pending(FIRST)));
        pending.set([None, None]);
        assert_eq!(session.flush_media(), Err(FlushError::new(SECOND)));
    }

    /// Verifies that a discard carries the change out, that the end of the session reports the lost
    /// writes, and that the disk in the other drive keeps its pending writes.
    #[test]
    fn a_discard_loses_the_writes_of_the_replaced_disk_only() {
        let machine = fake_machine(&CallLog::default());
        let pending = machine.pending_floppies.clone();
        let (_folder, mut session) = session_with_floppies(machine);
        pending.set([Some(FIRST), Some(SECOND)]);

        session.discard_writes(|session| {
            assert_eq!(session.select_floppy(0, 1), Ok(()));
        });
        assert_eq!(session.fdd1_index, Some(1));
        assert_eq!(pending.get(), [None, Some(SECOND)]);
        assert_eq!(session.eject_floppy(0), Err(SECOND.to_owned()));

        pending.set([None, None]);
        assert_eq!(session.flush_media(), Err(FlushError::new(FIRST)));
    }

    /// Verifies that a discard whose insert fails keeps the disk with its pending writes.
    #[test]
    fn a_failed_insert_after_a_discard_keeps_the_writes() {
        let machine = FakeMachine {
            unreadable_image: Some("b.d88"),
            ..fake_machine(&CallLog::default())
        };
        let pending = machine.pending_floppies.clone();
        let (_folder, mut session) = session_with_floppies(machine);
        pending.set([Some(FIRST), None]);

        session.discard_writes(|session| {
            assert!(session.select_floppy(0, 1).is_err());
        });
        assert_eq!(session.fdd1_index, Some(0));
        pending.set([None, None]);
        assert_eq!(session.flush_media(), Ok(()));
    }
}
