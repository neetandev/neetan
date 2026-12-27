//! Terminal count that the host asserts at any time of a command.
//!
//! The last sector of the transfer is the last one with a transferred byte. A
//! terminal count inside it lets its data field pass, with the CRC check of a
//! read and with zeros in the rest of a write. A later sector without a
//! transferred byte ends the command at once and normally. C, H and R then name
//! this sector, and the result has no status of it, also when SK skips the
//! sector. A terminal count ahead of the first sector lets the search go on,
//! and the command ends at the found sector ahead of its data. A first sector
//! that SK skips counts as passed.

use super::{FdcSequencer, SequencerStep};
use crate::upd765a_fdc::{FdcCommand, FdcPhase, ST2_SCAN_NOT_SATISFIED, Upd765aFdc};

impl FdcSequencer {
    /// Asserts the terminal count input at `now`, in either transfer mode. The
    /// controller requests no more bytes. READ ID, a command that waits for its
    /// result phase and a controller in standby ignore the terminal count.
    pub fn assert_terminal_count(&mut self, now: u64, fdc: &mut Upd765aFdc) {
        if self.state.standby_since_nanoseconds.is_some()
            || fdc.state.phase != FdcPhase::Execution
            || matches!(
                self.state.step,
                SequencerStep::Idle | SequencerStep::Complete | SequencerStep::Interrupt
            )
        {
            return;
        }
        match fdc.state.active_command {
            FdcCommand::None | FdcCommand::ReadId => return,
            FdcCommand::ReadData
            | FdcCommand::WriteData
            | FdcCommand::FormatTrack
            | FdcCommand::Scan => {}
        }
        fdc.signal_terminal_count();
        fdc.withdraw_pio_byte();
        if fdc.state.active_command != FdcCommand::FormatTrack && self.awaits_first_byte(fdc) {
            self.end_before_data(fdc, now);
        }
    }

    /// Returns whether a sector is current whose data field transferred no byte,
    /// or the command searches a sector after the first one.
    fn awaits_first_byte(&self, fdc: &Upd765aFdc) -> bool {
        match self.state.step {
            SequencerStep::HeadLoad
            | SequencerStep::IdFound
            | SequencerStep::SearchEnd
            | SequencerStep::SectorSkipped => !fdc.at_first_sector(),
            SequencerStep::DataByte | SequencerStep::SectorEnd => {
                self.state.byte_count > 0 && fdc.state.exec_index == 0
            }
            SequencerStep::Idle
            | SequencerStep::Start
            | SequencerStep::DiagnosticIndex
            | SequencerStep::SectorStored
            | SequencerStep::FormatIndex
            | SequencerStep::FormatIdByte
            | SequencerStep::FormatEnd
            | SequencerStep::Complete
            | SequencerStep::Interrupt => false,
        }
    }

    /// Ends READ DATA, WRITE DATA or SCAN normally ahead of the data of the
    /// current sector and drops its status. The status of the sectors before it
    /// stays in the result.
    pub(super) fn end_before_data(&mut self, fdc: &Upd765aFdc, now: u64) {
        self.discard_sector_status();
        let verdict = if fdc.state.active_command == FdcCommand::Scan {
            ST2_SCAN_NOT_SATISFIED
        } else {
            0
        };
        self.schedule_completion(fdc, now, false, 0, 0, verdict);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        floppy::{
            FloppyImage,
            d88::{
                D88_DELETED_MARK, D88_STATUS_DATA_CRC_ERROR, D88_STATUS_DELETED, D88_STATUS_NORMAL,
            },
        },
        upd765a_fdc::{
            MSR_RQM, ST1_NO_DATA,
            sequencer::{
                SequencerAction,
                tests::{
                    HIGH_DENSITY, LATENCIES, SECTOR_BYTES, SPECIFY_NON_DMA, TIMING,
                    controller_with_command, disk_with_sector, drives, medium, result_bytes,
                    track_disk,
                },
            },
        },
    };

    /// Byte the host writes. It matches no byte pair of a whole sector.
    const HOST_BYTE: u8 = 0x5A;

    /// Moment of the terminal count, after a number of transferred bytes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Moment {
        /// The host transferred the last of these bytes.
        Transferred(usize),
        /// The controller searches a sector.
        Search(usize),
        /// The controller requests the next byte.
        Request(usize),
        /// The controller found a sector that SK skips.
        Skip(usize),
    }

    /// Result of a non-DMA command with a terminal count.
    struct NonDmaRun {
        result: Vec<u8>,
        stored: Vec<(usize, Vec<u8>)>,
        formatted: Vec<Vec<u8>>,
        delay: u64,
    }

    /// Runs a non-DMA command and asserts the terminal count at a moment. The
    /// host serves every requested byte ahead of it. `delay` is the time from the
    /// terminal count to the interrupt.
    fn run_non_dma(image: &FloppyImage, command: &[u8], moment: Moment) -> NonDmaRun {
        let mut drives = drives();
        let mut medium = medium(Some(image), &mut drives);
        let mut fdc = controller_with_command(SPECIFY_NON_DMA, command);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut transferred = 0;
        let mut asserted = None;
        let mut stored = Vec::new();
        let mut formatted = Vec::new();
        while let Some(now) = sequencer.next_due() {
            let reached = match sequencer.advance(now, &mut fdc, &mut medium) {
                SequencerAction::TransferByte => {
                    assert_eq!(asserted, None, "a request after the terminal count");
                    if moment == Moment::Request(transferred) {
                        true
                    } else {
                        if fdc.state.exec_reading {
                            fdc.read_data();
                        } else {
                            fdc.write_data(HOST_BYTE);
                        }
                        transferred += 1;
                        moment == Moment::Transferred(transferred)
                    }
                }
                SequencerAction::StoreSector { slot, .. } => {
                    stored.push((slot, fdc.execution_write_buf().to_vec()));
                    false
                }
                SequencerAction::FormatTrack { .. } => {
                    formatted.push(fdc.execution_write_buf().to_vec());
                    false
                }
                SequencerAction::Interrupt => {
                    return NonDmaRun {
                        result: result_bytes(&mut fdc),
                        stored,
                        formatted,
                        delay: now - asserted.expect("the terminal count was asserted"),
                    };
                }
                SequencerAction::None | SequencerAction::StepPulse => {
                    let current = match sequencer.state.step {
                        SequencerStep::IdFound | SequencerStep::SearchEnd => {
                            Some(Moment::Search(transferred))
                        }
                        SequencerStep::SectorSkipped => Some(Moment::Skip(transferred)),
                        _ => None,
                    };
                    current == Some(moment)
                }
            };
            if reached && asserted.is_none() {
                sequencer.assert_terminal_count(now, &mut fdc);
                asserted = Some(now);
                assert_eq!(
                    fdc.read_status() & MSR_RQM,
                    0,
                    "RQM after the terminal count"
                );
                fdc.write_data(0xEE);
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    #[test]
    fn terminal_count_ends_a_command_at_the_last_started_sector() {
        const DELETED: (usize, u8, u8) = (0, D88_DELETED_MARK, D88_STATUS_DELETED);
        const NEXT_DELETED: (usize, u8, u8) = (1, D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (usize, u8, u8) = (0, 0, D88_STATUS_DATA_CRC_ERROR);
        const NORMAL: (usize, u8, u8) = (0, 0, D88_STATUS_NORMAL);
        const INSIDE: Moment = Moment::Transferred(3);
        const FIRST_SEARCH: Moment = Moment::Search(0);
        const NEXT_SEARCH: Moment = Moment::Search(SECTOR_BYTES);
        const NEXT_REQUEST: Moment = Moment::Request(SECTOR_BYTES);
        const NEXT_SKIP: Moment = Moment::Skip(SECTOR_BYTES);

        for (mark, command, record, moment, expected) in [
            (NORMAL, 0x46, 1, INSIDE, [0, 0, 0, 0, 0, 2]),
            (DATA_CRC, 0x46, 1, INSIDE, [0x40, 0x20, 0x20, 0, 0, 1]),
            (NEXT_DELETED, 0x46, 1, NEXT_SEARCH, [0, 0, 0, 0, 0, 2]),
            (NEXT_DELETED, 0x46, 1, NEXT_REQUEST, [0, 0, 0, 0, 0, 2]),
            (NORMAL, 0x46, 1, FIRST_SEARCH, [0, 0, 0, 0, 0, 1]),
            (DELETED, 0x66, 1, FIRST_SEARCH, [0, 0, 0x40, 0, 0, 2]),
            (
                NORMAL,
                0x46,
                9,
                FIRST_SEARCH,
                [0x40, ST1_NO_DATA, 0, 0, 0, 9],
            ),
            (NORMAL, 0x51, 1, INSIDE, [0, 0, 0x04, 0, 0, 1]),
            (NEXT_DELETED, 0x51, 1, NEXT_SEARCH, [0, 0, 0x04, 0, 0, 2]),
            (NEXT_DELETED, 0x51, 1, NEXT_REQUEST, [0, 0, 0x04, 0, 0, 2]),
            (NORMAL, 0x51, 1, FIRST_SEARCH, [0, 0, 0x04, 0, 0, 1]),
            (DELETED, 0x71, 1, FIRST_SEARCH, [0, 0, 0x44, 0, 0, 2]),
            (NEXT_DELETED, 0x66, 1, NEXT_SKIP, [0, 0, 0, 0, 0, 2]),
            (NEXT_DELETED, 0x71, 1, NEXT_SKIP, [0, 0, 0x04, 0, 0, 2]),
            (DELETED, 0x66, 1, Moment::Skip(0), [0, 0, 0x40, 0, 0, 2]),
            (NEXT_DELETED, 0x42, 1, NEXT_REQUEST, [0, 0, 0, 0, 0, 2]),
            (NORMAL, 0x42, 5, NEXT_REQUEST, [0, ST1_NO_DATA, 0, 0, 0, 6]),
            (NORMAL, 0x42, 1, INSIDE, [0, 0, 0, 0, 0, 2]),
            (NORMAL, 0x42, 1, NEXT_SEARCH, [0, 0, 0, 0, 0, 2]),
            (NORMAL, 0x42, 1, FIRST_SEARCH, [0, 0, 0, 0, 0, 1]),
            (NORMAL, 0x4A, 1, FIRST_SEARCH, [0, 0, 0, 0, 0, 1]),
        ] {
            let (slot, deleted, status) = mark;
            let image = disk_with_sector(slot, deleted, status);
            let bytes = if command == 0x4A {
                vec![command, 0]
            } else {
                vec![command, 0, 0, 0, record, 3, 9, 0x35, 1]
            };
            let run = run_non_dma(&image, &bytes, moment);
            let label = format!("{command:02X}h {mark:X?} {moment:?}");
            assert_eq!(run.result[..6], expected, "{label}");
            assert_eq!(run.stored.len(), 0, "{label}");
            if matches!(moment, NEXT_SEARCH | NEXT_REQUEST | NEXT_SKIP) {
                assert_eq!(run.delay, LATENCIES.read_completion_nanoseconds, "{label}");
            }
        }
    }

    #[test]
    fn read_diagnostic_reports_no_status_of_a_sector_without_a_transferred_byte() {
        let interleaved = track_disk(&[
            (1, 3, vec![0x11; SECTOR_BYTES]),
            (3, 3, vec![0x33; SECTOR_BYTES]),
            (2, 3, vec![0x22; SECTOR_BYTES]),
        ]);
        let command = [0x42, 0, 0, 0, 1, 3, 9, 0x35, 0xFF];
        for (moment, st1, record) in [
            (Moment::Request(SECTOR_BYTES), 0, 2),
            (Moment::Transferred(SECTOR_BYTES + 1), ST1_NO_DATA, 3),
        ] {
            let run = run_non_dma(&interleaved, &command, moment);
            assert_eq!(run.result[..6], [0, st1, 0, 0, 0, record], "{moment:?}");
        }
    }

    #[test]
    fn a_controller_in_standby_ignores_the_terminal_count() {
        let mut fdc =
            controller_with_command(SPECIFY_NON_DMA, &[0x46, 0, 0, 0, 1, 3, 8, 0x35, 0xFF]);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        sequencer.enter_standby(1_000);
        let before = fdc.state.clone();
        sequencer.assert_terminal_count(2_000, &mut fdc);
        assert_eq!(fdc.state, before);
    }

    #[test]
    fn terminal_count_fills_only_a_started_write_sector_with_zeros() {
        let image = disk_with_sector(0, 0, D88_STATUS_NORMAL);
        for (moment, written, record) in [
            (Moment::Transferred(3), 3, 2),
            (Moment::Request(3), 3, 2),
            (Moment::Transferred(SECTOR_BYTES), SECTOR_BYTES, 2),
            (Moment::Search(SECTOR_BYTES), SECTOR_BYTES, 2),
            (Moment::Request(SECTOR_BYTES), SECTOR_BYTES, 2),
            (Moment::Search(0), 0, 1),
            (Moment::Request(0), 0, 1),
        ] {
            let run = run_non_dma(&image, &[0x45, 0, 0, 0, 1, 3, 8, 0x35, 0xFF], moment);
            assert_eq!(run.result, [0, 0, 0, 0, 0, record, 3], "{moment:?}");
            let expected = (written > 0).then(|| {
                let mut data = vec![HOST_BYTE; written];
                data.resize(SECTOR_BYTES, 0);
                (0, data)
            });
            assert_eq!(run.stored, Vec::from_iter(expected), "{moment:?}");
        }
    }

    #[test]
    fn terminal_count_formats_the_track_with_zeros_for_the_missing_id_bytes() {
        let image = disk_with_sector(0, 0, D88_STATUS_NORMAL);
        for moment in [Moment::Transferred(6), Moment::Request(6)] {
            let run = run_non_dma(&image, &[0x4D, 0, 3, 8, 0x74, 0xE5], moment);
            assert_eq!(run.result[..3], [0, 0, 0], "{moment:?}");
            let mut identifiers = vec![HOST_BYTE; 6];
            identifiers.resize(32, 0);
            assert_eq!(run.formatted, [identifiers], "{moment:?}");
        }
    }
}
