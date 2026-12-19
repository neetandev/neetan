//! Handling of a found sector by READ DATA, WRITE DATA and SCAN.
//!
//! The data address mark and the recorded defect of the sector decide whether
//! the command transfers it, skips it or ends at it, and with which status.

use super::{
    FdcCommand, ST1_DATA_ERROR, ST1_MISSING_ADDRESS_MARK, ST2_CONTROL_MARK, ST2_DATA_ERROR,
    ST2_MISSING_DATA_ADDRESS_MARK, Upd765aFdc,
    missing_sector::{SectorIdentifier, identifier_readable, sector_identifier},
};
use crate::floppy::{
    FloppyImage,
    d88::{D88Sector, SectorDefect},
};

/// Data command that meets a sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorCommand {
    /// READ DATA.
    ReadData,
    /// READ DELETED DATA.
    ReadDeletedData,
    /// WRITE DATA or WRITE DELETED DATA.
    WriteData,
    /// SCAN EQUAL, SCAN LOW OR EQUAL or SCAN HIGH OR EQUAL.
    Scan,
}

save_state::runtime_state! {
/// Handling of a sector by a data command. The default transfers the sector
/// and goes on with the next one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SectorOutcome {
    /// ST1 bits the sector sets.
    pub st1: u8,
    /// ST2 bits the sector sets.
    pub st2: u8,
    /// Whether the command passes over the sector without a data transfer.
    pub skipped: bool,
    /// Whether the command ends before the data field of the sector.
    pub rejected: bool,
    /// Whether the command ends at the sector.
    pub ends_command: bool,
    /// Whether the end at the sector is an abnormal termination.
    pub abnormal: bool,
}}

impl SectorOutcome {
    /// Returns the outcome of a sector whose error ends the command before the
    /// data field.
    fn rejection(st1: u8, st2: u8) -> Self {
        Self {
            st1,
            st2,
            skipped: false,
            rejected: true,
            ends_command: true,
            abnormal: true,
        }
    }

    /// Returns whether the data field of the sector passes to or from the host.
    pub fn transfers_data(&self) -> bool {
        !self.skipped && !self.rejected
    }

    /// Returns a copy of the sector data a read or a comparison uses. A sector
    /// without a transfer gives no byte.
    pub fn read_data(&self, sector: &D88Sector) -> Vec<u8> {
        if self.transfers_data() {
            sector.data.clone()
        } else {
            Vec::new()
        }
    }
}

/// Returns how a command handles a found sector with the given data address
/// mark and defect. `skip` is the SK bit of the command. The controller checks
/// the ID first, then the mark and at the end the CRC of the data.
pub fn sector_outcome(
    command: SectorCommand,
    skip: bool,
    deleted_mark: bool,
    defect: SectorDefect,
) -> SectorOutcome {
    let writes = command == SectorCommand::WriteData;
    match defect {
        SectorDefect::IdCrcError => return SectorOutcome::rejection(ST1_DATA_ERROR, 0),
        SectorDefect::NoIdAddressMark => {
            return SectorOutcome::rejection(ST1_MISSING_ADDRESS_MARK, 0);
        }
        SectorDefect::NoDataAddressMark if !writes => {
            return SectorOutcome::rejection(
                ST1_MISSING_ADDRESS_MARK,
                ST2_MISSING_DATA_ADDRESS_MARK,
            );
        }
        SectorDefect::None | SectorDefect::DataCrcError | SectorDefect::NoDataAddressMark => {}
    }

    let mut outcome = SectorOutcome::default();
    if writes {
        return outcome;
    }
    if deleted_mark != (command == SectorCommand::ReadDeletedData) {
        outcome.st2 |= ST2_CONTROL_MARK;
        if skip {
            outcome.skipped = true;
            return outcome;
        }
        outcome.ends_command = true;
    }
    if defect == SectorDefect::DataCrcError {
        outcome.st1 |= ST1_DATA_ERROR;
        outcome.st2 |= ST2_DATA_ERROR;
        outcome.ends_command = true;
        outcome.abnormal = true;
    }
    outcome
}

/// Returns the index of the track on which a command in MFM or FM searches the
/// ID C/H/R/N. The track under the head wins when it holds the ID in any mode.
/// Otherwise it is the nearest track that holds the ID in the mode of the
/// command.
pub(super) fn find_search_track(
    image: &FloppyImage,
    track_index: usize,
    target: SectorIdentifier,
    mfm: bool,
) -> Option<usize> {
    let under_the_head = (0..image.sector_count(track_index))
        .filter_map(|slot| image.sector_at_index(track_index, slot))
        .any(|sector| sector_identifier(sector) == target);
    if under_the_head {
        return Some(track_index);
    }
    image
        .find_slot_near_track_index(track_index, |sector| {
            sector.recorded_in_mfm() == mfm && sector_identifier(sector) == target
        })
        .map(|(found_track, _)| found_track)
}

/// Returns the track index and the slot of each sector with the ID C/H/R/N near a
/// track of `image` that a command in MFM or FM can find, in recording order.
fn sector_slots(
    image: &FloppyImage,
    track_index: usize,
    target: SectorIdentifier,
    mfm: bool,
) -> Vec<(usize, usize)> {
    let Some(found_track) = find_search_track(image, track_index, target, mfm) else {
        return Vec::new();
    };
    image
        .slots_in_mode(found_track, mfm)
        .into_iter()
        .filter(|&slot| {
            image
                .sector_at_index(found_track, slot)
                .is_some_and(|sector| sector_identifier(sector) == target)
        })
        .map(|slot| (found_track, slot))
        .collect()
}

/// Returns the track index and the slot of the sector with the ID C/H/R/N near a
/// track of `image` that a command in MFM or FM finds. A copy with a readable ID
/// address mark wins over a copy without one.
pub fn find_sector_slot(
    image: &FloppyImage,
    track_index: usize,
    target: SectorIdentifier,
    mfm: bool,
) -> Option<(usize, usize)> {
    sector_slots(image, track_index, target, mfm)
        .into_iter()
        .min_by_key(|&(found_track, slot)| {
            !image
                .sector_at_index(found_track, slot)
                .is_some_and(identifier_readable)
        })
}

/// Returns the sector with the ID C/H/R/N near a track of `image` and its
/// handling by a command in MFM or FM. A sector without a readable ID address
/// mark counts as missing.
pub fn find_sector_outcome(
    image: &FloppyImage,
    track_index: usize,
    target: SectorIdentifier,
    command: SectorCommand,
    skip: bool,
    mfm: bool,
) -> Option<(&D88Sector, SectorOutcome)> {
    let (found_track, slot) = find_sector_slot(image, track_index, target, mfm)?;
    let sector = image
        .sector_at_index(found_track, slot)
        .filter(|sector| identifier_readable(sector))?;
    let outcome = sector_outcome(command, skip, sector.has_deleted_mark(), sector.defect());
    Some((sector, outcome))
}

impl Upd765aFdc {
    /// Returns the first recorded sector C/H/R/N near the track under the
    /// selected head of `image`. It needs no readable ID address mark.
    pub fn first_recorded_sector<'a>(
        &self,
        image: Option<&'a FloppyImage>,
    ) -> Option<&'a D88Sector> {
        let image = image?;
        let state = &self.state;
        let target = (state.c, state.h, state.r, state.n);
        let slots = sector_slots(image, self.current_track_index(), target, state.mf);
        let &(track_index, slot) = slots.first()?;
        image.sector_at_index(track_index, slot)
    }

    /// Returns the track index and the slot of the sector C/H/R/N near the track
    /// under the selected head of `image`.
    pub fn command_sector_slot(&self, image: Option<&FloppyImage>) -> Option<(usize, usize)> {
        let state = &self.state;
        let target = (state.c, state.h, state.r, state.n);
        find_sector_slot(image?, self.current_track_index(), target, state.mf)
    }

    /// Returns the sector C/H/R/N near the track under the selected head of
    /// `image` and its handling by the active data command. READ TRACK transfers
    /// every sector.
    pub fn command_sector<'a>(
        &self,
        image: Option<&'a FloppyImage>,
    ) -> Option<(&'a D88Sector, SectorOutcome)> {
        if self.is_read_track() {
            return self
                .first_recorded_sector(image)
                .map(|sector| (sector, SectorOutcome::default()));
        }
        let state = &self.state;
        let command = match state.active_command {
            FdcCommand::WriteData => SectorCommand::WriteData,
            FdcCommand::Scan => SectorCommand::Scan,
            _ if self.is_read_deleted() => SectorCommand::ReadDeletedData,
            _ => SectorCommand::ReadData,
        };
        let target = (state.c, state.h, state.r, state.n);
        find_sector_outcome(
            image?,
            self.current_track_index(),
            target,
            command,
            state.sk,
            state.mf,
        )
    }

    /// Starts a sector with the given handling. Returns `false` when it ends
    /// the command before the data field.
    pub fn begin_sector(&mut self, outcome: SectorOutcome) -> bool {
        self.state.sector_outcome = outcome;
        self.state.mark_skipped |= outcome.skipped;
        if outcome.rejected {
            self.complete_error(0, outcome.st1, outcome.st2);
        }
        !outcome.rejected
    }

    /// Ends the command after the data of the current sector when the mark or
    /// the defect of the sector demands it. C/H/R keep the sector. Returns
    /// whether the command ended.
    pub fn end_command_at_sector(&mut self) -> bool {
        let outcome = self.state.sector_outcome;
        if !outcome.ends_command {
            return false;
        }
        self.note_sector_transfer();
        if outcome.abnormal {
            self.complete_error(0, outcome.st1, outcome.st2);
        } else {
            self.complete_success_with_status(outcome.st1, outcome.st2);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_follows_the_command_the_mark_and_the_defect() {
        use SectorCommand::{ReadData, ReadDeletedData, Scan, WriteData};
        use SectorDefect::{
            DataCrcError, IdCrcError, NoDataAddressMark, NoIdAddressMark, None as NoDefect,
        };

        const CM: u8 = ST2_CONTROL_MARK;
        const DE: u8 = ST1_DATA_ERROR;
        const DD: u8 = ST2_DATA_ERROR;
        const MA: u8 = ST1_MISSING_ADDRESS_MARK;
        const MD: u8 = ST2_MISSING_DATA_ADDRESS_MARK;
        const REJECT: (bool, bool, bool, bool) = (false, true, true, true);
        const SKIP: (bool, bool, bool, bool) = (true, false, false, false);
        const GO_ON: (bool, bool, bool, bool) = (false, false, false, false);
        const END: (bool, bool, bool, bool) = (false, false, true, false);
        const FAIL: (bool, bool, bool, bool) = (false, false, true, true);

        for (command, skip, deleted_mark, defect, st1, st2, flags) in [
            (ReadData, false, false, NoDefect, 0, 0, GO_ON),
            (ReadData, true, false, NoDefect, 0, 0, GO_ON),
            (ReadData, false, true, NoDefect, 0, CM, END),
            (ReadData, true, true, NoDefect, 0, CM, SKIP),
            (ReadDeletedData, false, true, NoDefect, 0, 0, GO_ON),
            (ReadDeletedData, false, false, NoDefect, 0, CM, END),
            (ReadDeletedData, true, false, NoDefect, 0, CM, SKIP),
            (Scan, false, false, NoDefect, 0, 0, GO_ON),
            (Scan, false, true, NoDefect, 0, CM, END),
            (Scan, true, true, NoDefect, 0, CM, SKIP),
            (WriteData, false, true, NoDefect, 0, 0, GO_ON),
            (WriteData, true, true, NoDefect, 0, 0, GO_ON),
            (ReadData, false, false, DataCrcError, DE, DD, FAIL),
            (ReadData, false, true, DataCrcError, DE, DD | CM, FAIL),
            (ReadData, true, true, DataCrcError, 0, CM, SKIP),
            (ReadDeletedData, true, true, DataCrcError, DE, DD, FAIL),
            (Scan, false, false, DataCrcError, DE, DD, FAIL),
            (WriteData, false, false, DataCrcError, 0, 0, GO_ON),
            (ReadData, true, true, IdCrcError, DE, 0, REJECT),
            (Scan, false, false, IdCrcError, DE, 0, REJECT),
            (WriteData, false, false, IdCrcError, DE, 0, REJECT),
            (ReadData, false, false, NoIdAddressMark, MA, 0, REJECT),
            (WriteData, false, false, NoIdAddressMark, MA, 0, REJECT),
            (ReadData, true, true, NoDataAddressMark, MA, MD, REJECT),
            (Scan, false, false, NoDataAddressMark, MA, MD, REJECT),
            (WriteData, false, false, NoDataAddressMark, 0, 0, GO_ON),
        ] {
            let (skipped, rejected, ends_command, abnormal) = flags;
            assert_eq!(
                sector_outcome(command, skip, deleted_mark, defect),
                SectorOutcome {
                    st1,
                    st2,
                    skipped,
                    rejected,
                    ends_command,
                    abnormal,
                },
                "{command:?} skip={skip} deleted={deleted_mark} {defect:?}"
            );
        }
    }
}
