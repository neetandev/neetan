//! Adapter of the floppy execution phase sequencer.
//!
//! The drive time follows the cycle counter of the bus. The main CPU has one
//! fixed clock, and the counter also runs while the video circuit holds the bus.
//! Each due step is an event of the scheduler. An access to a port of the
//! interface also runs the steps that are due by then.
//!
//! In non-DMA mode the CPU transfers each byte through the data register. In DMA
//! mode the interface serves each byte request with the
//! [`super::sector_buffer::SectorBuffer`]. The buffer sends its terminal count
//! with the byte that completes its last block. With zero blocks it sends the
//! terminal count with the first byte. The controller then passes one sector: a
//! read checks it and leaves the pages unchanged, a write records zeros.

use common::TraceSink;
use device::{
    floppy_drive::{
        MediaDensity,
        disk_access::{clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle},
    },
    upd765a_fdc::{
        FdcCommand, SeekTarget, Upd765aFdc,
        sequencer::{
            ControllerDataRate, DriveSelect, FORMAT_ID_BYTES, FdcSequencer, SequencerAction,
            SequencerMedium, StepWidth,
        },
    },
};

use super::Pc6000Bus;
use crate::scheduler::Event60;

/// Data rate of the controller: 250 kbit/s in MFM.
pub(super) const DATA_RATE: ControllerDataRate = ControllerDataRate::Density(MediaDensity::Double);

/// Byte that the interface sends to the controller past its last block.
const BYTE_PAST_LAST_BLOCK: u8 = 0x00;

impl<T: TraceSink> Pc6000Bus<T> {
    /// Returns the sequencer and the controller with the medium of the active
    /// command.
    fn fdc_with_medium(&mut self) -> (&mut FdcSequencer, &mut Upd765aFdc, SequencerMedium<'_>) {
        let medium = SequencerMedium {
            image: self.floppy.drive(self.fdc.current_drive()),
            drives: &mut self.floppy_drives,
            data_rate: DATA_RATE,
            access_mode: None,
            drive_select: DriveSelect::UnitSelect,
        };
        (&mut self.fdc_sequencer, &mut self.fdc, medium)
    }

    /// Returns the drive time in nanoseconds.
    pub(super) fn fdc_now(&self) -> u64 {
        clock_cycles_to_nanoseconds(self.current_cycle, self.clocks.main_clock_hz)
    }

    /// Starts the execution phase of a data command and the buffer transfer of
    /// the DMA mode.
    pub(super) fn start_fdc_execution(&mut self) {
        self.sector_buffer.begin_transfer();
        self.fdc_sequencer.start(self.fdc_now(), DATA_RATE);
        self.run_due_fdc_steps();
        self.schedule_fdc_execution();
    }

    /// Starts SEEK or RECALIBRATE on a drive with an active RDY input. The drive
    /// gets one pulse for each step. The ROM of the PC-6601SR doubles the target
    /// cylinder itself for a disk with 40 cylinders.
    pub(super) fn start_fdc_seek(&mut self, drive: usize, target: SeekTarget) {
        let now = self.fdc_now();
        self.fdc.set_forced_ready(true);
        let action = self.fdc_sequencer.start_seek(
            now,
            &mut self.fdc,
            drive,
            target,
            DATA_RATE,
            StepWidth::OneCylinder,
        );
        self.fdc.set_forced_ready(false);
        self.perform_fdc_sequencer_action(drive, action);
        self.run_due_fdc_steps();
        self.schedule_fdc_execution();
    }

    /// Runs the due steps of the sequencer and schedules the next one. Without a
    /// due step the schedule keeps its event.
    pub(super) fn handle_fdc_execution(&mut self) {
        let now = self.fdc_now();
        if self.fdc_sequencer.next_due().is_some_and(|due| due <= now) {
            self.run_due_fdc_steps();
            self.schedule_fdc_execution();
        }
    }

    /// Runs every due step of the sequencer.
    fn run_due_fdc_steps(&mut self) {
        let now = self.fdc_now();
        while self.fdc_sequencer.next_due().is_some_and(|due| due <= now) {
            let drive = self.fdc.current_drive();
            let (sequencer, fdc, mut medium) = self.fdc_with_medium();
            let action = sequencer.advance(now, fdc, &mut medium);
            self.perform_fdc_sequencer_action(drive, action);
        }
        self.release_waiting_drive_statuses();
    }

    /// Schedules the next due step of the sequencer.
    pub(super) fn schedule_fdc_execution(&mut self) {
        match self.fdc_sequencer.next_due() {
            Some(due) => {
                let cycle = nanoseconds_to_clock_cycle(due, self.clocks.main_clock_hz);
                self.scheduler.schedule(Event60::FdcExecution, cycle);
            }
            None => self.scheduler.cancel(Event60::FdcExecution),
        }
    }

    /// Lets the sequencer follow the spindle speed and the disk of the drives.
    pub(super) fn follow_floppy_spindles(&mut self) {
        let now = self.fdc_now();
        let (sequencer, fdc, mut medium) = self.fdc_with_medium();
        sequencer.follow_spindle(now, fdc, &mut medium);
        self.schedule_fdc_execution();
    }

    /// Performs the action of a sequencer step on the drive of the active
    /// command.
    fn perform_fdc_sequencer_action(&mut self, drive: usize, action: SequencerAction) {
        match action {
            SequencerAction::None | SequencerAction::StepPulse | SequencerAction::Interrupt => {}
            SequencerAction::TransferByte => {
                self.floppy.record_drive_access();
                if !self.fdc.state.nd {
                    self.transfer_buffer_byte();
                }
            }
            SequencerAction::StoreSector {
                track_index,
                slot,
                deleted_mark,
            } => {
                let data = self.fdc.execution_write_buf().to_vec();
                self.floppy
                    .write_sector_at(drive, track_index, slot, &data, deleted_mark);
            }
            SequencerAction::FormatTrack { cylinder, head } => {
                self.format_floppy_track(drive, cylinder, head);
            }
        }
    }

    /// Serves a byte request of the controller from the sector buffer and sends
    /// the terminal count of the buffer.
    fn transfer_buffer_byte(&mut self) {
        let past_last_block = self.sector_buffer.transfer_complete();
        if self.fdc.state.active_command == FdcCommand::ReadData {
            let value = self.fdc.read_data();
            if !past_last_block {
                self.sector_buffer.store_next(value);
            }
        } else {
            let value = if past_last_block {
                BYTE_PAST_LAST_BLOCK
            } else {
                self.sector_buffer.fetch_next()
            };
            self.fdc.write_data(value);
        }
        if self.sector_buffer.transfer_complete() {
            self.fdc.signal_terminal_count();
        }
    }

    /// Formats the track under the head with the sector IDs that the controller
    /// received.
    fn format_floppy_track(&mut self, drive: usize, cylinder: u8, head: u8) {
        let identifiers: Vec<(u8, u8, u8, u8)> = self
            .fdc
            .execution_write_buf()
            .as_chunks::<FORMAT_ID_BYTES>()
            .0
            .iter()
            .map(|&[cylinder, head, record, size_code]| (cylinder, head, record, size_code))
            .collect();
        let drive_pitch = self.floppy_drives[drive].model().track_pitch;
        self.floppy.format_track_under_head(
            drive,
            cylinder,
            head,
            drive_pitch,
            &identifiers,
            self.fdc.state.n,
            self.fdc.state.dtl,
            self.fdc.state.mf,
        );
    }
}

#[cfg(test)]
mod tests {
    use common::DriveActivity;
    use device::{
        floppy::{
            D88Disk, D88MediaType, D88Sector, FloppyImage,
            d88::{
                D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
                D88_STATUS_DELETED, D88_STATUS_NO_DATA_ADDRESS_MARK,
            },
        },
        upd765a_fdc::{FdcPhase, sequencer::SequencerStep},
    };

    use crate::{
        bus::{
            OPEN_BUS,
            floppy_test_support::{
                ABNORMAL, BUFFER_PAGE_0, END_OF_CYLINDER, FDC_DATA, FDC_STATUS,
                MISSING_ADDRESS_MARK, MODELS, MODES, Mode, SECTOR_BYTES, SECTOR_SIZE_CODE, TestBus,
                data_command, disk, fill_buffer, finish_command, milliseconds, one_track_disk,
                read_buffer, read_result, ready_bus, run_buffer_command, run_milliseconds,
                run_to_byte, run_until, sector, sector_value, seek, serve_command,
                take_drive_statuses, write_block_count, write_fdc_command,
            },
        },
        config::Pc6000Model,
    };

    /// Mark of a sector with the deleted data address mark.
    const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);

    /// Mark of a sector with a data CRC error.
    const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);

    /// Mark of a sector without a data address mark.
    const NO_DATA_MARK: (u8, u8) = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);

    /// Builds a disk with one track. Every sector holds its record number.
    fn numbered_disk(sectors: u8) -> FloppyImage {
        one_track_disk(numbered_sectors(sectors))
    }

    /// Builds the sectors of [`numbered_disk`].
    fn numbered_sectors(sectors: u8) -> Vec<D88Sector> {
        (1..=sectors)
            .map(|record| sector(0, record, u16::from(sectors), record))
            .collect()
    }

    /// Builds a disk with three sectors. Sector 2 has the given mark.
    fn marked_disk(mark: (u8, u8)) -> FloppyImage {
        let mut sectors = numbered_sectors(3);
        (sectors[1].deleted, sectors[1].status) = mark;
        one_track_disk(sectors)
    }

    /// Returns the data of sectors that hold `values`.
    fn sectors_of(values: &[u8]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|&value| [value; SECTOR_BYTES])
            .collect()
    }

    /// Runs a read command in a transfer mode. The buffer has more blocks than
    /// the command transfers. Returns the data and the result.
    fn read_to_end(
        bus: &mut TestBus,
        mode: Mode,
        bytes: &[u8],
        length: usize,
    ) -> (Vec<u8>, [u8; 7]) {
        match mode {
            Mode::Pio => {
                write_fdc_command(bus, bytes);
                serve_command(bus, &[])
            }
            Mode::Buffer => {
                let result = run_buffer_command(bus, bytes, 4);
                (read_buffer(bus, length), result)
            }
        }
    }

    /// Runs a command that takes bytes of the host in a transfer mode. The buffer
    /// has more blocks than the command transfers.
    fn send_to_end(bus: &mut TestBus, mode: Mode, bytes: &[u8], host: &[u8]) -> [u8; 7] {
        match mode {
            Mode::Pio => {
                write_fdc_command(bus, bytes);
                serve_command(bus, host).1
            }
            Mode::Buffer => {
                fill_buffer(bus, host);
                run_buffer_command(bus, bytes, 4)
            }
        }
    }

    /// Without a terminal count the command ends with End of Cylinder after the
    /// sector at EOT.
    #[test]
    fn command_without_a_terminal_count_ends_with_end_of_cylinder() {
        for model in MODELS {
            for mode in MODES {
                let mut bus = ready_bus(model, mode, numbered_disk(4));
                for end_of_track in [1, 3] {
                    let expected = [ABNORMAL, END_OF_CYLINDER, 0, 0, 0, end_of_track, 1];
                    let records: Vec<u8> = (1..=end_of_track).collect();
                    let length = records.len() * SECTOR_BYTES;
                    let command = data_command(0x46, 1, end_of_track, 0xFF);
                    let (data, result) = read_to_end(&mut bus, mode, &command, length);
                    assert_eq!(result, expected, "{model:?} {mode:?}");
                    assert_eq!(data, sectors_of(&records));
                }

                let host = sectors_of(&[0x21, 0x22]);
                let command = data_command(0x45, 2, 3, 0xFF);
                let result = send_to_end(&mut bus, mode, &command, &host);
                assert_eq!(result, [ABNORMAL, END_OF_CYLINDER, 0, 0, 0, 3, 1]);
                for (slot, value) in [1, 0x21, 0x22, 4].into_iter().enumerate() {
                    let sector = bus
                        .floppy
                        .drive(0)
                        .unwrap()
                        .sector_at_index(0, slot)
                        .unwrap();
                    assert_eq!(sector.data, [value; SECTOR_BYTES]);
                }
            }
        }
    }

    /// The buffer raises the terminal count after its last block. The result
    /// names the next sector, and the pages past the last block keep their data.
    #[test]
    fn block_count_ends_a_read() {
        for model in MODELS {
            for (record, blocks, next) in [
                (5, 1, [0, 0, 6]),
                (5, 2, [0, 0, 7]),
                (3, 4, [0, 0, 7]),
                (16, 1, [1, 0, 1]),
                (15, 2, [1, 0, 1]),
            ] {
                let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(16));
                fill_buffer(&mut bus, &[0x77; 4 * SECTOR_BYTES]);
                let command = data_command(0x46, record, 16, 0xFF);
                let result = run_buffer_command(&mut bus, &command, blocks);
                assert_eq!(result[..3], [0, 0, 0], "{model:?} {record} {blocks}");
                assert_eq!(result[3..6], next);
                let mut pages: Vec<u8> = (record..record + blocks).collect();
                pages.resize(4, 0x77);
                assert_eq!(read_buffer(&mut bus, 4 * SECTOR_BYTES), sectors_of(&pages));
            }
        }
    }

    /// Bytes arrive in the order of the disk.
    #[test]
    fn read_data_keeps_the_order_of_the_bytes() {
        let ramp: Vec<u8> = (0..=255).collect();
        for mode in MODES {
            let mut only = sector(0, 1, 1, 0);
            only.data = ramp.clone();
            let mut bus = ready_bus(Pc6000Model::Pc6601, mode, one_track_disk(vec![only]));
            let command = data_command(0x46, 1, 1, 0xFF);
            assert_eq!(
                read_to_end(&mut bus, mode, &command, SECTOR_BYTES).0,
                ramp,
                "{mode:?}"
            );
        }
    }

    /// The block count ends WRITE DATA and WRITE DELETED DATA after two sectors.
    #[test]
    fn block_count_ends_a_write() {
        for model in MODELS {
            for (command, deleted) in [(0x45, false), (0x49, true)] {
                let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(4));
                fill_buffer(&mut bus, &sectors_of(&[0xA0, 0xC0, 0xE0]));
                let bytes = data_command(command, 2, 16, 0xFF);
                let result = run_buffer_command(&mut bus, &bytes, 2);
                assert_eq!(result, [0, 0, 0, 0, 0, 4, SECTOR_SIZE_CODE]);
                for (slot, value) in [1, 0xA0, 0xC0, 4].into_iter().enumerate() {
                    let sector = bus
                        .floppy
                        .drive(0)
                        .unwrap()
                        .sector_at_index(0, slot)
                        .unwrap();
                    assert_eq!(sector.data, [value; SECTOR_BYTES]);
                    assert_eq!(
                        sector.has_deleted_mark(),
                        deleted && matches!(slot, 1 | 2),
                        "{command:02X} {slot}"
                    );
                }
            }
        }
    }

    /// The terminal count comes in the middle of a 512-byte sector. A write
    /// records zeros in the rest, and a read leaves the next page unchanged.
    #[test]
    fn terminal_count_inside_a_sector_ends_the_transfer() {
        let mut long_sector = sector(0, 1, 1, 0);
        long_sector.size_code = 2;
        long_sector.data = vec![0x11; 2 * SECTOR_BYTES];
        let mut bus = ready_bus(
            Pc6000Model::Pc6601,
            Mode::Buffer,
            one_track_disk(vec![long_sector]),
        );
        for command in [0x45, 0x46] {
            fill_buffer(&mut bus, &sectors_of(&[0x40, 0x33]));
            let bytes = [command, 0, 0, 0, 1, 2, 1, 0x14, 0xFF];
            assert_eq!(run_buffer_command(&mut bus, &bytes, 1)[..3], [0, 0, 0]);
            assert_eq!(
                read_buffer(&mut bus, 2 * SECTOR_BYTES),
                sectors_of(&[0x40, 0x33])
            );
        }
        let sector = bus.floppy.drive(0).unwrap().sector_at_index(0, 0).unwrap();
        assert_eq!(sector.data, sectors_of(&[0x40, 0x00]));
    }

    /// The ROM verifies a copy of the file allocation table with a block count of
    /// zero. The command checks one sector and leaves the pages unchanged.
    #[test]
    fn zero_blocks_verify_one_sector() {
        for model in MODELS {
            for (bad_record, expected) in [
                (None, [0, 0, 0, 0, 0, 16]),
                (Some(16), [0, 0, 0, 0, 0, 16]),
                (Some(15), [ABNORMAL, 0x20, 0x20, 0, 0, 15]),
            ] {
                let mut sectors = numbered_sectors(16);
                for sector in &mut sectors {
                    if Some(sector.record) == bad_record {
                        sector.status = D88_STATUS_DATA_CRC_ERROR;
                    }
                }
                let mut bus = ready_bus(model, Mode::Buffer, one_track_disk(sectors));
                fill_buffer(&mut bus, &sectors_of(&[0x55, 0x66]));
                let result = run_buffer_command(&mut bus, &data_command(0x46, 15, 16, 0xFF), 0);
                assert_eq!(result[..6], expected, "{model:?} {bad_record:?}");
                assert_eq!(
                    read_buffer(&mut bus, 2 * SECTOR_BYTES),
                    sectors_of(&[0x55, 0x66])
                );
            }
        }
    }

    #[test]
    fn zero_blocks_verify_passes_with_the_next_sector_missing() {
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Buffer, numbered_disk(15));
        let result = run_buffer_command(&mut bus, &data_command(0x46, 15, 16, 0xFF), 0);
        assert_eq!(result[..6], [0, 0, 0, 0, 0, 16]);
        let result = run_buffer_command(&mut bus, &data_command(0x46, 16, 16, 0xFF), 0);
        assert_eq!(result[..2], [ABNORMAL, 0x04]);
    }

    /// The terminal count comes with the first byte. WRITE DATA records zeros in
    /// one sector, and FORMAT TRACK records zeros in the sector IDs.
    #[test]
    fn zero_blocks_write_and_format_record_zeros() {
        for model in MODELS {
            let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(16));
            fill_buffer(&mut bus, &[0x55; SECTOR_BYTES]);
            let result = run_buffer_command(&mut bus, &data_command(0x45, 2, 16, 0xFF), 0);
            assert_eq!(result[..6], [0, 0, 0, 0, 0, 3]);
            for (slot, value) in [(1, 0), (2, 3)] {
                let sector = bus
                    .floppy
                    .drive(0)
                    .unwrap()
                    .sector_at_index(0, slot)
                    .unwrap();
                assert_eq!(sector.data, [value; SECTOR_BYTES]);
            }

            let result = run_buffer_command(&mut bus, &[0x4D, 0, 1, 2, 0x33, 0xE5], 0);
            assert_eq!(result[..3], [0, 0, 0]);
            assert_eq!(bus.floppy.drive(0).unwrap().sector_count(0), 2);
            let formatted = bus.floppy.drive(0).unwrap().sector_at_index(0, 0).unwrap();
            assert_eq!(
                (formatted.cylinder, formatted.head, formatted.record),
                (0, 0, 0)
            );
        }
    }

    /// A transfer of 15 blocks wraps in the four pages.
    #[test]
    fn fifteen_blocks_wrap_in_the_pages() {
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Buffer, numbered_disk(16));
        let result = run_buffer_command(&mut bus, &data_command(0x46, 1, 16, 0xFF), 15);
        assert_eq!(result[..6], [0, 0, 0, 0, 0, 16]);
        assert_eq!(
            read_buffer(&mut bus, 4 * SECTOR_BYTES),
            sectors_of(&[13, 14, 15, 12])
        );
    }

    /// The image lists sector 1 last, and the index is ahead of it. READ TRACK
    /// begins at the index and ends at the terminal count or after EOT sectors.
    #[test]
    fn read_track_begins_at_the_index() {
        let track = || {
            let records = [2, 3, 1];
            one_track_disk(records.map(|record| sector(0, record, 3, record)).to_vec())
        };
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Buffer, track());
        for (blocks, pages) in [
            (0, [0x77, 0x77, 0x77]),
            (1, [1, 0x77, 0x77]),
            (2, [1, 2, 0x77]),
        ] {
            fill_buffer(&mut bus, &[0x77; 3 * SECTOR_BYTES]);
            let result = run_buffer_command(&mut bus, &data_command(0x42, 1, 3, 0xFF), blocks);
            assert_eq!(result[..3], [0, 0, 0], "{blocks}");
            assert_eq!(read_buffer(&mut bus, 3 * SECTOR_BYTES), sectors_of(&pages));
        }
        for mode in MODES {
            let mut bus = ready_bus(Pc6000Model::Pc6601Sr, mode, track());
            let command = data_command(0x42, 1, 3, 0xFF);
            let (data, result) = read_to_end(&mut bus, mode, &command, 3 * SECTOR_BYTES);
            assert_eq!(result[..3], [ABNORMAL, END_OF_CYLINDER, 0]);
            assert_eq!(data, sectors_of(&[1, 2, 3]), "{mode:?}");
        }
    }

    /// The rows name the command, the host value of each compared sector and the
    /// result. The sectors hold their record number.
    #[test]
    fn scan_result_names_the_verdict_and_the_position() {
        const SATISFIED: u8 = 0x08;
        const NOT_SATISFIED: u8 = 0x04;
        for (mark, command, record, host, expected) in [
            ((0, 0), 0x51, 1, vec![9, 2], [0, 0, SATISFIED, 0, 0, 2]),
            ((0, 0), 0x51, 3, vec![9], [0, 0, NOT_SATISFIED, 1, 0, 1]),
            ((0, 0), 0x59, 1, vec![1], [0, 0, SATISFIED, 0, 0, 1]),
            ((0, 0), 0x5D, 1, vec![1], [0, 0, SATISFIED, 0, 0, 1]),
            (
                DELETED,
                0x51,
                1,
                vec![9, 9],
                [0, 0, 0x40 | NOT_SATISFIED, 0, 0, 2],
            ),
            (DATA_CRC, 0x51, 2, vec![2], [ABNORMAL, 0x20, 0x20, 0, 0, 2]),
        ] {
            for mode in MODES {
                let mut bus = ready_bus(Pc6000Model::Pc6601, mode, marked_disk(mark));
                let bytes = data_command(command, record, 3, 1);
                let result = send_to_end(&mut bus, mode, &bytes, &sectors_of(&host));
                assert_eq!(result[..6], expected, "{mode:?} {command:02X} {host:?}");
            }
        }
    }

    /// The terminal count ends a SCAN with the verdict of the current sector.
    #[test]
    fn scan_ends_at_the_block_count() {
        for (blocks, host, expected) in [
            (0, 1, [0, 0, 0x04, 0, 0, 1]),
            (1, 1, [0, 0, 0x08, 0, 0, 1]),
            (1, 9, [0, 0, 0x04, 0, 0, 2]),
            (2, 9, [0, 0, 0x04, 0, 0, 3]),
        ] {
            let mut bus = ready_bus(Pc6000Model::Pc6601Sr, Mode::Buffer, numbered_disk(3));
            fill_buffer(&mut bus, &[host; 4 * SECTOR_BYTES]);
            let result = run_buffer_command(&mut bus, &data_command(0x51, 1, 3, 1), blocks);
            assert_eq!(result[..6], expected, "{blocks} {host}");
        }
    }

    /// Each command follows the mark and the defect of sector 2.
    #[test]
    fn command_follows_the_mark_and_the_defect_of_a_sector() {
        for (mark, command, values, expected) in [
            (DELETED, 0x46, vec![1, 2], [0, 0, 0x40]),
            (DELETED, 0x66, vec![1, 3], [ABNORMAL, END_OF_CYLINDER, 0x40]),
            (DELETED, 0x4C, vec![1], [0, 0, 0x40]),
            (DATA_CRC, 0x46, vec![1, 2], [ABNORMAL, 0x20, 0x20]),
            (NO_DATA_MARK, 0x46, vec![1], [ABNORMAL, 0x01, 0x01]),
        ] {
            for mode in MODES {
                let mut bus = ready_bus(Pc6000Model::Pc6601, mode, marked_disk(mark));
                let bytes = data_command(command, 1, 3, 0xFF);
                let length = values.len() * SECTOR_BYTES;
                let (data, result) = read_to_end(&mut bus, mode, &bytes, length);
                assert_eq!(result[..3], expected, "{mode:?} {mark:X?} {command:02X}");
                assert_eq!(data, sectors_of(&values), "{mode:?} {mark:X?}");
            }
        }
    }

    /// Sector 2 has an empty data field. The read takes the CRC and the gap that
    /// follow on the track and goes on with sector 3.
    #[test]
    fn read_goes_on_after_an_empty_sector() {
        const GAP_BYTE: u8 = 0x4E;
        for mode in MODES {
            let mut sectors = numbered_sectors(3);
            sectors[1].data.clear();
            let mut bus = ready_bus(Pc6000Model::Pc6601, mode, one_track_disk(sectors));
            let bytes = data_command(0x46, 1, 3, 0xFF);
            let (data, result) = read_to_end(&mut bus, mode, &bytes, 3 * SECTOR_BYTES);
            assert_eq!(result[..6], [ABNORMAL, END_OF_CYLINDER, 0, 0, 0, 3]);
            let sectors: Vec<&[u8]> = data.chunks(SECTOR_BYTES).collect();
            assert_eq!(sectors[0], [1; SECTOR_BYTES]);
            assert_eq!(sectors[1][2..], [GAP_BYTE; SECTOR_BYTES - 2]);
            assert_eq!(sectors[2], [3; SECTOR_BYTES]);
        }
    }

    /// A sector that is not on the track ends the search at the second index
    /// pulse. No byte of it is requested.
    #[test]
    fn missing_sector_ends_the_command_at_the_second_index_pulse() {
        for model in MODELS {
            for mode in MODES {
                for command in [0x46, 0x45, 0x49, 0x4C, 0x51] {
                    let mut bus = ready_bus(model, mode, numbered_disk(1));
                    let start = bus.current_cycle;
                    let bytes = data_command(command, 2, 3, 1);
                    write_block_count(&mut bus, 4);
                    write_fdc_command(&mut bus, &bytes);
                    assert_eq!(finish_command(&mut bus), [ABNORMAL, 0x04, 0, 0, 0, 2, 1]);
                    let elapsed = bus.current_cycle - start;
                    let limits = milliseconds(&bus, 200)..milliseconds(&bus, 401);
                    assert!(limits.contains(&elapsed), "{command:02X} {elapsed}");
                }
            }
        }
    }

    /// A 1D disk has no side 1. A command on head 1 finds no ID.
    #[test]
    fn head_1_of_a_1d_disk_finds_nothing() {
        for model in MODELS {
            for mode in MODES {
                let mut bus = ready_bus(model, mode, disk(D88MediaType::Disk1D, 2));
                let mut bytes = data_command(0x46, 1, 2, 0xFF);
                bytes[1] = 0x04;
                bytes[3] = 1;
                let result = read_to_end(&mut bus, mode, &bytes, 0).1;
                assert_eq!(result[..2], [ABNORMAL | 0x04, MISSING_ADDRESS_MARK]);
            }
        }
    }

    /// A multi-track read of a two-sided disk goes on with side 1.
    #[test]
    fn multi_track_read_continues_on_side_1() {
        for mode in MODES {
            let mut side_1 = sector(0, 1, 1, 0x80);
            side_1.head = 1;
            let tracks = vec![Some(vec![sector(0, 1, 1, 0x10)]), Some(vec![side_1])];
            let image = FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("TWO"),
                false,
                D88MediaType::Disk2D,
                tracks,
            ));
            let mut bus = ready_bus(Pc6000Model::Pc6601, mode, image);
            let bytes = data_command(0xC6, 1, 1, 0xFF);
            let (data, result) = read_to_end(&mut bus, mode, &bytes, 2 * SECTOR_BYTES);
            assert_eq!(data, sectors_of(&[0x10, 0x80]), "{mode:?}");
            assert_eq!(result[..2], [ABNORMAL | 0x04, END_OF_CYLINDER]);
        }
    }

    /// FORMAT TRACK takes the ID of each sector from the host. The track is the
    /// one under the head.
    #[test]
    fn format_track_writes_the_sectors_of_the_track() {
        for (model, media_type) in [
            (Pc6000Model::Pc6601, D88MediaType::Disk1D),
            (Pc6000Model::Pc6601Sr, D88MediaType::Disk1DD),
        ] {
            for mode in MODES {
                let mut bus = ready_bus(model, mode, disk(media_type, 2));
                seek(&mut bus, 3);
                let identifiers: Vec<u8> = (1..=16)
                    .flat_map(|record| [3, 0, record, SECTOR_SIZE_CODE])
                    .collect();
                let command = [0x4D, 0, SECTOR_SIZE_CODE, 16, 0x33, 0xE5];
                let start = bus.current_cycle;
                let result = send_to_end(&mut bus, mode, &command, &identifiers);
                assert_eq!(result[..3], [0, 0, 0], "{model:?} {mode:?}");
                assert!(bus.current_cycle - start >= milliseconds(&bus, 200));

                assert_eq!(bus.floppy.drive(0).unwrap().sector_count(6), 16);
                for slot in 0..16 {
                    let sector = bus
                        .floppy
                        .drive(0)
                        .unwrap()
                        .sector_at_index(6, slot)
                        .unwrap();
                    assert_eq!((sector.cylinder, sector.head, sector.size_code), (3, 0, 1));
                    assert_eq!(usize::from(sector.record), slot + 1);
                    assert_eq!(sector.data, [0xE5; SECTOR_BYTES]);
                }
            }
        }
    }

    #[test]
    fn write_protect_ends_writes_and_formats() {
        for mode in MODES {
            let image = FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("PROTECTED"),
                true,
                D88MediaType::Disk1D,
                vec![Some(numbered_sectors(2))],
            ));
            let mut bus = ready_bus(Pc6000Model::Pc6601, mode, image);
            for bytes in [
                &data_command(0x45, 1, 2, 0xFF)[..],
                &[0x4D, 0, 1, 2, 0x33, 0xE5],
            ] {
                write_fdc_command(&mut bus, bytes);
                assert_eq!(finish_command(&mut bus)[..2], [ABNORMAL, 0x02], "{mode:?}");
            }
        }
    }

    /// READ ID returns the IDs in the order in which they pass the head.
    #[test]
    fn read_id_returns_the_passing_identifiers() {
        for model in MODELS {
            let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(3));
            let records: Vec<u8> = (0..4)
                .map(|_| {
                    write_fdc_command(&mut bus, &[0x4A, 0]);
                    let result = finish_command(&mut bus);
                    assert_eq!(result[..3], [0, 0, 0]);
                    result[5]
                })
                .collect();
            for pair in records.windows(2) {
                assert_eq!(pair[1], pair[0] % 3 + 1, "{records:?}");
            }
        }
    }

    /// Sector 1 is on the track in FM and in MFM. Each command takes the copy of
    /// its recording mode.
    #[test]
    fn mixed_track_answers_in_the_recording_mode_of_the_command() {
        let mut fm_sector = sector(0, 1, 2, 0x40);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let image = one_track_disk(vec![fm_sector, sector(0, 1, 2, 0x80)]);
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Buffer, image);
        for (command, value) in [(0x06, 0x40), (0x46, 0x80)] {
            let result = run_buffer_command(&mut bus, &data_command(command, 1, 1, 0xFF), 1);
            assert_eq!(result[0], 0);
            assert_eq!(read_buffer(&mut bus, SECTOR_BYTES), [value; SECTOR_BYTES]);
        }
        fill_buffer(&mut bus, &[0x11; SECTOR_BYTES]);
        run_buffer_command(&mut bus, &data_command(0x45, 1, 1, 0xFF), 1);
        for (slot, value) in [(0, 0x40), (1, 0x11)] {
            let sector = bus
                .floppy
                .drive(0)
                .unwrap()
                .sector_at_index(0, slot)
                .unwrap();
            assert_eq!(sector.data, [value; SECTOR_BYTES]);
        }
    }

    /// A byte takes 32 microseconds at 250 kbit/s on the clock of each model.
    #[test]
    fn data_bytes_follow_the_data_rate() {
        for model in MODELS {
            for mode in MODES {
                let mut bus = ready_bus(model, mode, numbered_disk(1));
                write_block_count(&mut bus, 1);
                write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
                let transferred = |bus: &mut TestBus, count: u64| match mode {
                    Mode::Pio => {
                        for _ in 0..count {
                            assert!(run_to_byte(bus));
                            bus.fdc_read(FDC_DATA);
                        }
                    }
                    Mode::Buffer => {
                        for _ in 0..count {
                            run_until(bus, |bus| {
                                bus.fdc_sequencer.capture_state().step == SequencerStep::DataByte
                            });
                            let due = bus.fdc_sequencer.next_due();
                            run_until(bus, |bus| bus.fdc_sequencer.next_due() != due);
                        }
                    }
                };
                transferred(&mut bus, 1);
                let first = bus.current_cycle;
                transferred(&mut bus, 200);
                let elapsed = bus.current_cycle - first;
                let expected = u64::from(bus.clocks.main_clock_hz) * 200 * 32 / 1_000_000;
                assert!(
                    elapsed.abs_diff(expected) <= 2,
                    "{model:?} {mode:?} {elapsed} {expected}"
                );
            }
        }
    }

    /// A CPU that serves no byte loses one. The buffer serves every byte.
    #[test]
    fn unserved_byte_ends_with_overrun() {
        const OVERRUN: u8 = 0x10;
        for model in MODELS {
            for (command, served) in [(0x46, 0), (0x46, 10), (0x45, 10)] {
                let mut bus = ready_bus(model, Mode::Pio, numbered_disk(2));
                write_fdc_command(&mut bus, &data_command(command, 1, 2, 0xFF));
                for _ in 0..served {
                    assert!(run_to_byte(&mut bus));
                    if command == 0x46 {
                        bus.fdc_read(FDC_DATA);
                    } else {
                        bus.fdc_write(FDC_DATA, 0x5A);
                    }
                }
                let result = finish_command(&mut bus);
                assert_eq!(result[..2], [ABNORMAL, OVERRUN], "{model:?} {command:02X}");
            }
        }
    }

    /// SEEKs on both drives overlap. The step rate is the one of the ROM: 5 units
    /// on the PC-6601 and 2 units on the PC-6601SR, with 2.048 ms for a unit.
    #[test]
    fn seeks_on_both_drives_overlap_at_the_step_rate_of_the_rom() {
        for (model, step_microseconds) in [
            (Pc6000Model::Pc6601, 10_240),
            (Pc6000Model::Pc6601Sr, 4_096),
        ] {
            let mut bus = ready_bus(model, Mode::Buffer, disk(D88MediaType::Disk1D, 1));
            let start = bus.current_cycle;
            write_fdc_command(&mut bus, &[0x0F, 0, 10]);
            write_fdc_command(&mut bus, &[0x0F, 1, 20]);
            run_until(&mut bus, |bus| bus.fdc_interrupt_line());
            assert_eq!(take_drive_statuses(&mut bus), [0x20]);
            run_until(&mut bus, |bus| bus.fdc_interrupt_line());
            assert_eq!(take_drive_statuses(&mut bus), [0x21]);
            let elapsed =
                (bus.current_cycle - start) * 1_000_000 / u64::from(bus.clocks.main_clock_hz);
            let expected = 20 * step_microseconds;
            assert!(
                elapsed.abs_diff(expected) <= step_microseconds,
                "{model:?} {elapsed}"
            );
        }
    }

    /// The PC-6601 reaches each cylinder of a 1D disk, and the PC-6601SR each
    /// cylinder of a 1DD disk. Its ROM steps twice for each cylinder of a 1D disk.
    #[test]
    fn seek_reaches_the_cylinders_of_the_disk() {
        for (model, media_type, steps, cylinders) in [
            (Pc6000Model::Pc6601, D88MediaType::Disk1D, 1, [1, 18, 39, 0]),
            (
                Pc6000Model::Pc6601Sr,
                D88MediaType::Disk1DD,
                1,
                [1, 40, 79, 0],
            ),
            (
                Pc6000Model::Pc6601Sr,
                D88MediaType::Disk1D,
                2,
                [1, 18, 39, 0],
            ),
            (
                Pc6000Model::Pc6601Sr,
                D88MediaType::Disk2D,
                2,
                [1, 18, 39, 0],
            ),
        ] {
            let mut bus = ready_bus(model, Mode::Buffer, disk(media_type, 2));
            for cylinder in cylinders {
                seek(&mut bus, cylinder * steps);
                let mut bytes = data_command(0x46, 1, 2, 0xFF);
                bytes[2] = cylinder;
                let result = run_buffer_command(&mut bus, &bytes, 1);
                assert_eq!(result[..6], [0, 0, 0, cylinder, 0, 2], "{model:?}");
                let expected = [sector_value(cylinder, 1); SECTOR_BYTES];
                assert_eq!(read_buffer(&mut bus, SECTOR_BYTES), expected);
            }
        }
    }

    /// Restores a state and asserts that the bus reaches the same time and result
    /// again.
    fn assert_exact_replay(bus: &mut TestBus, mut finish: impl FnMut(&mut TestBus) -> Vec<u8>) {
        let state = bus.capture_runtime_state().unwrap();
        let expected = finish(bus);
        let expected_cycle = bus.current_cycle;
        run_milliseconds(bus, 50);
        bus.restore_runtime_state(state).unwrap();
        assert_eq!(finish(bus), expected);
        assert_eq!(bus.current_cycle, expected_cycle);
    }

    #[test]
    fn state_restore_during_a_transfer_replays_exactly() {
        for model in MODELS {
            let mut bus = ready_bus(model, Mode::Pio, numbered_disk(2));
            write_fdc_command(&mut bus, &data_command(0x46, 1, 2, 0xFF));
            for _ in 0..37 {
                assert!(run_to_byte(&mut bus));
                bus.fdc_read(FDC_DATA);
            }
            assert_exact_replay(&mut bus, |bus| {
                let (mut data, result) = serve_command(bus, &[]);
                data.extend(result);
                data
            });

            let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(2));
            write_block_count(&mut bus, 2);
            write_fdc_command(&mut bus, &data_command(0x46, 1, 2, 0xFF));
            run_until(&mut bus, |bus| {
                bus.fdc_sequencer.capture_state().step == SequencerStep::DataByte
            });
            run_milliseconds(&mut bus, 3);
            assert_eq!(bus.fdc.state.phase, FdcPhase::Execution);
            assert_exact_replay(&mut bus, |bus| {
                let mut data = finish_command(bus).to_vec();
                data.extend(read_buffer(bus, 2 * SECTOR_BYTES));
                data
            });
        }
    }

    #[test]
    fn state_restore_during_a_search_and_a_seek_replays_exactly() {
        for model in MODELS {
            let mut bus = ready_bus(model, Mode::Buffer, numbered_disk(1));
            write_fdc_command(&mut bus, &data_command(0x46, 9, 9, 0xFF));
            run_milliseconds(&mut bus, 100);
            assert_exact_replay(&mut bus, |bus| finish_command(bus).to_vec());

            write_fdc_command(&mut bus, &[0x0F, 0, 30]);
            run_milliseconds(&mut bus, 40);
            assert_exact_replay(&mut bus, |bus| {
                run_until(bus, |bus| bus.fdc_interrupt_line());
                take_drive_statuses(bus)
            });
        }
    }

    #[test]
    fn invalid_sequencer_and_drive_states_are_rejected() {
        for model in MODELS {
            let mut bus = ready_bus(model, Mode::Pio, numbered_disk(1));
            let mut state = bus.capture_runtime_state().unwrap();
            state.fdc_sequencer.byte_index = 1;
            assert!(bus.restore_runtime_state(state).is_err());
            let mut state = bus.capture_runtime_state().unwrap();
            state.floppy_drives[1].spindle.reference_speed = u64::MAX;
            assert!(bus.restore_runtime_state(state).is_err());
            let state = bus.capture_runtime_state().unwrap();
            assert!(bus.restore_runtime_state(state).is_ok());
        }
    }

    #[test]
    fn data_transfers_record_floppy_activity_until_taken() {
        let floppy = DriveActivity {
            floppy: true,
            ..DriveActivity::default()
        };
        for mode in MODES {
            let mut bus = ready_bus(Pc6000Model::Pc6601, mode, numbered_disk(2));
            assert!(bus.take_drive_activity().is_idle());
            read_to_end(&mut bus, mode, &data_command(0x46, 1, 2, 0xFF), 0);
            assert_eq!(bus.take_drive_activity(), floppy);
            for command in [
                &data_command(0x45, 1, 2, 0xFF)[..],
                &[0x4D, 0, 1, 1, 0x33, 0xE5],
            ] {
                send_to_end(&mut bus, mode, command, &[0, 0, 1, 1]);
                assert_eq!(bus.take_drive_activity(), floppy);
                assert!(bus.take_drive_activity().is_idle());
            }
        }
    }

    #[test]
    fn read_id_seek_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Pio, numbered_disk(1));
        write_fdc_command(&mut bus, &[0x4A, 0]);
        assert_eq!(finish_command(&mut bus)[0], 0);
        seek(&mut bus, 2);
        let state = bus.capture_runtime_state().unwrap();
        bus.restore_runtime_state(state).unwrap();
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.insert_floppy(0, numbered_disk(1), None);
        assert!(bus.take_drive_activity().is_idle());
    }

    /// The CPU reaches no byte of a transfer through the sector buffer.
    #[test]
    fn data_port_gives_no_byte_during_a_buffer_transfer() {
        let mut bus = ready_bus(Pc6000Model::Pc6601, Mode::Buffer, numbered_disk(1));
        write_block_count(&mut bus, 1);
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        while bus.fdc.state.phase == FdcPhase::Execution {
            bus.fdc_write(FDC_DATA, 0x5A);
            assert_eq!(bus.fdc_read(FDC_DATA), OPEN_BUS);
            assert_eq!(bus.fdc_read(FDC_STATUS) & 0x80, 0);
            let next = bus.scheduler.next_event_cycle().unwrap();
            bus.set_current_cycle(next);
            bus.process_events();
        }
        assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
        assert_eq!(bus.fdc_read(BUFFER_PAGE_0), 1);
    }
}
