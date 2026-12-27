//! Adapter of the floppy execution phase sequencer of the PC80S31K disk unit.
//!
//! The drive time follows the T-states of the sub CPU. Its position advances
//! after each instruction, and the steps that are due run at this time. A data
//! byte thus reaches the sub CPU with the resolution of one instruction, for
//! any interleave of the two CPUs. The adapter stores written sectors and
//! formats tracks.

use common::TraceSink;
use device::{
    floppy_drive::disk_access::{clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle},
    upd765a_fdc::{
        SeekTarget, Upd765aFdc,
        sequencer::{DriveSelect, FORMAT_ID_BYTES, FdcSequencer, SequencerAction, SequencerMedium},
    },
};

use super::Pc8801Bus;

impl<T: TraceSink> Pc8801Bus<T> {
    /// Returns the sequencer and the controller with the medium of the active
    /// command.
    fn fdc_with_medium(&mut self) -> (&mut FdcSequencer, &mut Upd765aFdc, SequencerMedium<'_>) {
        let drive = self.fdc.current_drive();
        let medium = SequencerMedium {
            data_rate: self.fdc_data_rate(drive),
            image: self.floppy.drive(drive),
            drives: &mut self.floppy_drives,
            access_mode: None,
            drive_select: DriveSelect::UnitSelect,
        };
        (&mut self.fdc_sequencer, &mut self.fdc, medium)
    }

    /// Returns the drive time of the current sub-CPU cycle.
    pub(super) fn fdc_now(&self) -> u64 {
        clock_cycles_to_nanoseconds(self.sub_cycle, self.sub_clock_hz())
    }

    /// Starts the execution phase of a data command.
    pub(super) fn start_fdc_execution(&mut self) {
        let data_rate = self.fdc_data_rate(self.fdc.current_drive());
        self.fdc_sequencer.start(self.fdc_now(), data_rate);
        self.handle_fdc_execution();
    }

    /// Starts SEEK or RECALIBRATE on a drive.
    pub(super) fn start_fdc_seek(&mut self, drive: usize, target: SeekTarget) {
        let now = self.fdc_now();
        let data_rate = self.fdc_data_rate(drive);
        let step_width = self.drive_step_width(drive);
        let action =
            self.fdc_sequencer
                .start_seek(now, &mut self.fdc, drive, target, data_rate, step_width);
        self.perform_fdc_sequencer_action(drive, action);
        self.handle_fdc_execution();
    }

    /// Runs every due step of the sequencer and schedules the next one.
    pub(super) fn handle_fdc_execution(&mut self) {
        let now = self.fdc_now();
        while self.fdc_sequencer.next_due().is_some_and(|due| due <= now) {
            let drive = self.fdc.current_drive();
            let (sequencer, fdc, mut medium) = self.fdc_with_medium();
            let action = sequencer.advance(now, fdc, &mut medium);
            self.perform_fdc_sequencer_action(drive, action);
        }
        self.schedule_fdc_execution();
    }

    /// Schedules the next due step of the sequencer in sub-CPU cycles.
    pub(super) fn schedule_fdc_execution(&mut self) {
        self.fdc_due_cycle = self.fdc_sequencer.next_due().map_or(u64::MAX, |due| {
            nanoseconds_to_clock_cycle(due, self.sub_clock_hz())
        });
    }

    /// Lets the sequencer follow the spindle speed and the disk of the drives.
    pub(super) fn follow_floppy_spindles(&mut self) {
        let now = self.fdc_now();
        let (sequencer, fdc, mut medium) = self.fdc_with_medium();
        sequencer.follow_spindle(now, fdc, &mut medium);
        self.schedule_fdc_execution();
    }

    /// Asserts the terminal count input of the controller (port 0xF8 read).
    pub(super) fn on_fdc_terminal_count(&mut self) {
        self.fdc_sequencer
            .assert_terminal_count(self.fdc_now(), &mut self.fdc);
        self.schedule_fdc_execution();
    }

    /// Performs the action of a sequencer step on the drive of the active
    /// command.
    fn perform_fdc_sequencer_action(&mut self, drive: usize, action: SequencerAction) {
        match action {
            SequencerAction::None | SequencerAction::StepPulse | SequencerAction::Interrupt => {}
            SequencerAction::TransferByte => self.floppy.record_drive_access(),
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

    /// Formats the track under the head with the sector IDs that the controller
    /// received.
    fn format_floppy_track(&mut self, drive: usize, cylinder: u8, head: u8) {
        let data_size_code = self.fdc.state.n;
        let fill_byte = self.fdc.state.dtl;
        let mfm = self.fdc.state.mf;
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
            data_size_code,
            fill_byte,
            mfm,
        );
    }
}

#[cfg(test)]
mod tests {
    use device::{
        floppy::{
            D88MediaType, FloppyImage,
            d88::{
                D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
                D88_STATUS_DELETED, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
                D88_STATUS_NO_ID_ADDRESS_MARK,
            },
        },
        upd765a_fdc::sequencer::SequencerStep,
    };

    use crate::{
        bus::floppy_test_support::{
            ABNORMAL, BOTH_MOTORS, DRIVE_CONTROL, FDC_DATA, FDC_STATUS, MODE_2D, MODE_2DD,
            MODE_2HD, MOTOR_CONTROL, SECTOR_BYTES, SECTOR_SIZE_CODE, SectorMark, TestBus, Transfer,
            data_command, disk, disk_from_tracks, disk_with_media, make_ready, milliseconds,
            new_bus, read_result, ready_bus, ready_bus_in_mode, run_command, run_milliseconds,
            run_to, run_to_byte, run_until, sector, sector_value, seek, serve_command,
            take_drive_statuses, write_fdc_command,
        },
        config::{ClockSelect, Pc8801Model},
        machine::Pc8801Machine,
    };

    /// Mark of a sector with the deleted data address mark.
    const DELETED: SectorMark = (D88_DELETED_MARK, D88_STATUS_DELETED);

    /// Mark of a sector with a data CRC error.
    const DATA_CRC: SectorMark = (0, D88_STATUS_DATA_CRC_ERROR);

    /// Mark of a sector with an ID CRC error.
    const ID_CRC: SectorMark = (0, D88_STATUS_ID_CRC_ERROR);

    /// Mark of a sector without a data address mark.
    const NO_DATA_MARK: SectorMark = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);

    /// Mark of a sector without an ID address mark.
    const NO_ID_MARK: SectorMark = (0, D88_STATUS_NO_ID_ADDRESS_MARK);

    /// Milliseconds of a revolution at 300 rpm.
    const REVOLUTION_MILLISECONDS: u64 = 200;

    /// Builds a disk with three sectors on a track. Sector 2 of track 0 has the
    /// given mark.
    fn marked_disk(mark: SectorMark) -> FloppyImage {
        let mut image = disk(3);
        let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
        (marked.deleted, marked.status) = mark;
        image
    }

    /// Returns the data of sectors that hold `values`.
    fn sectors_of(values: &[u8]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|&value| [value; SECTOR_BYTES])
            .collect()
    }

    /// READ DATA follows the terminal count and the sectors of the track. The
    /// disk has the sectors 1 and 2.
    #[test]
    fn read_data_ends_at_the_terminal_count_or_at_a_sector() {
        for (end_of_track, terminal_count, expected) in [
            (2, Some(2 * SECTOR_BYTES), [0, 0, 0, 1, 0, 1]),
            (3, Some(2 * SECTOR_BYTES), [0, 0, 0, 0, 0, 3]),
            (3, None, [ABNORMAL, 0x04, 0, 0, 0, 3]),
            (2, None, [ABNORMAL, 0x80, 0, 0, 0, 2]),
        ] {
            let mut bus = ready_bus(disk(2));
            let command = data_command(0x46, 1, end_of_track, 0xFF);
            let transfer = run_command(&mut bus, &command, &[], terminal_count);
            assert_eq!(transfer.result[..6], expected, "EOT {end_of_track}");
            assert_eq!(transfer.data, sectors_of(&[1, 2]));
        }
    }

    #[test]
    fn read_data_returns_the_bytes_in_order() {
        let data: Vec<u8> = (0..SECTOR_BYTES).map(|index| index as u8).collect();
        let track = vec![sector(0, 0, 1, 1, data.clone())];
        let mut bus = ready_bus(disk_from_tracks(D88MediaType::Disk2D, vec![Some(track)]));
        let command = data_command(0x46, 1, 1, 0xFF);
        let transfer = run_command(&mut bus, &command, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.data, data);
    }

    /// The terminal count arrives inside of sector 1 or with its last byte.
    /// WRITE DATA fills the rest of a started sector with zeros.
    #[test]
    fn terminal_count_reports_the_sector_after_the_final_one() {
        for command in [0x46, 0x45] {
            for (byte_count, end_of_track, expected) in [
                (3, 2, [0, 0, 2]),
                (SECTOR_BYTES, 2, [0, 0, 2]),
                (3, 1, [1, 0, 1]),
            ] {
                let mut bus = ready_bus(disk(2));
                let bytes = data_command(command, 1, end_of_track, 0xFF);
                let transfer = run_command(&mut bus, &bytes, &[0x5A], Some(byte_count));
                assert_eq!(transfer.byte_count, byte_count);
                assert_eq!(transfer.result[..3], [0, 0, 0]);
                assert_eq!(transfer.result[3..6], expected);
                let image = bus.mounted_floppy_image(0).unwrap();
                assert_eq!(image.sector_at_index(0, 1).unwrap().data, [2; SECTOR_BYTES]);
                if command == 0x45 {
                    let mut written = vec![0x5A; byte_count];
                    written.resize(SECTOR_BYTES, 0);
                    assert_eq!(image.sector_at_index(0, 0).unwrap().data, written);
                }
            }
        }
    }

    /// Sector 2 is defective or has a deleted mark. The terminal count in the
    /// gap ahead of it ends the command normally after sector 1. The terminal
    /// count inside of it reports its status.
    #[test]
    fn terminal_count_reports_only_a_started_sector() {
        for (mark, command, byte_count, expected) in [
            (DATA_CRC, 0x46, 259, [ABNORMAL, 0x20, 0x20, 0, 0, 2]),
            (DELETED, 0x46, 259, [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 256, [0, 0, 0, 0, 0, 2]),
            (ID_CRC, 0x46, 256, [0, 0, 0, 0, 0, 2]),
        ] {
            let mut bus = ready_bus(marked_disk(mark));
            write_fdc_command(&mut bus, &data_command(command, 1, 3, 0xFF));
            for _ in 0..byte_count {
                assert!(run_to_byte(&mut bus));
                bus.sub_io_read(FDC_DATA);
            }
            if byte_count == SECTOR_BYTES {
                let gap = bus.sub_cycle + milliseconds(&bus, 1) / 2;
                run_to(&mut bus, gap);
            }
            bus.sub_io_read(MOTOR_CONTROL);
            let transfer = serve_command(&mut bus, &[], None);
            assert_eq!(transfer.byte_count, 0);
            assert_eq!(transfer.result[..6], expected, "{mark:X?} {command:02X}");
        }
    }

    /// The disk has no sector 3. Reads and writes search it for one to two
    /// revolutions without a byte request. The terminal count during the search
    /// ends a started transfer normally. The search for the first sector ignores
    /// it.
    #[test]
    fn missing_sector_ends_read_and_write_at_the_second_index_pulse() {
        for command in [0x46, 0x45, 0x49] {
            for (first_record, terminal_count) in [(3, false), (3, true), (2, false), (2, true)] {
                let mut bus = ready_bus(disk(2));
                write_fdc_command(&mut bus, &data_command(command, first_record, 8, 0xFF));
                if first_record == 2 {
                    for _ in 0..SECTOR_BYTES {
                        assert!(run_to_byte(&mut bus));
                        if command == 0x46 {
                            bus.sub_io_read(FDC_DATA);
                        } else {
                            bus.sub_io_write(FDC_DATA, 0x5A);
                        }
                    }
                }
                let start = bus.sub_cycle;
                run_milliseconds(&mut bus, 1);
                if terminal_count {
                    bus.sub_io_read(MOTOR_CONTROL);
                }
                let transfer = serve_command(&mut bus, &[0x5A], None);
                assert_eq!(transfer.byte_count, 0);
                if terminal_count && first_record == 2 {
                    assert_eq!(transfer.result, [0, 0, 0, 0, 0, 3, SECTOR_SIZE_CODE]);
                } else {
                    let expected = [ABNORMAL, 0x04, 0, 0, 0, 3, SECTOR_SIZE_CODE];
                    assert_eq!(transfer.result, expected);
                    let revolution = milliseconds(&bus, REVOLUTION_MILLISECONDS);
                    let elapsed = bus.sub_cycle - start;
                    assert!((revolution..=2 * revolution).contains(&elapsed));
                }
                if first_record == 2 && command != 0x46 {
                    let image = bus.mounted_floppy_image(0).unwrap();
                    let written = image.sector_at_index(0, 1).unwrap();
                    assert_eq!(written.data, [0x5A; SECTOR_BYTES]);
                }
            }
        }
    }

    #[test]
    fn multi_track_read_continues_on_side_1() {
        let mut bus = ready_bus(disk(2));
        let command = data_command(0xC6, 2, 2, 0xFF);
        let transfer = run_command(&mut bus, &command, &[], Some(3 * SECTOR_BYTES));
        assert_eq!(transfer.result, [0x04, 0, 0, 1, 0, 1, SECTOR_SIZE_CODE]);
        let expected = [
            sector_value(0, 0, 2),
            sector_value(0, 1, 1),
            sector_value(0, 1, 2),
        ];
        assert_eq!(transfer.data, sectors_of(&expected));
    }

    /// The IDs of side 1 carry H = 0. The command ends on side 1 and leaves side
    /// 0 unchanged.
    #[test]
    fn multi_track_command_on_side_1_with_h_0_ends_on_side_1() {
        let image = disk_from_tracks(
            D88MediaType::Disk2D,
            vec![
                Some(vec![sector(0, 1, 1, 1, vec![0x11; SECTOR_BYTES])]),
                Some(vec![sector(0, 0, 1, 1, vec![0x80; SECTOR_BYTES])]),
            ],
        );
        let mut bus = ready_bus(image);
        for command in [0xC6, 0xC5] {
            let mut bytes = data_command(command, 1, 1, 0xFF);
            bytes[1] = 0x04;
            let transfer = run_command(&mut bus, &bytes, &[0x5A], Some(SECTOR_BYTES));
            assert_eq!(transfer.result, [0x04, 0, 0, 1, 1, 1, SECTOR_SIZE_CODE]);
            if command == 0xC6 {
                assert_eq!(transfer.data, [0x80; SECTOR_BYTES]);
            }
        }
        let image = bus.mounted_floppy_image(0).unwrap();
        assert_eq!(image.sector_at_index(0, 0).unwrap().data[0], 0x11);
        assert_eq!(image.sector_at_index(1, 0).unwrap().data[0], 0x5A);
    }

    /// Sector 2 has an empty data field. The read takes the CRC and the gap that
    /// follow on the track and goes on with sector 3.
    #[test]
    fn read_goes_on_after_an_empty_sector() {
        const GAP_BYTE: u8 = 0x4E;

        let mut image = disk(3);
        image.sector_at_index_mut(0, 1).unwrap().data.clear();
        let mut bus = ready_bus(image);
        let command = data_command(0x46, 1, 3, 0xFF);
        let transfer = run_command(&mut bus, &command, &[], Some(3 * SECTOR_BYTES));
        assert_eq!(transfer.result, [0, 0, 0, 1, 0, 1, SECTOR_SIZE_CODE]);
        let sectors: Vec<&[u8]> = transfer.data.chunks(SECTOR_BYTES).collect();
        assert_eq!(sectors[0], [1; SECTOR_BYTES]);
        assert_eq!(sectors[1][2..], [GAP_BYTE; SECTOR_BYTES - 2]);
        assert_eq!(sectors[2], [3; SECTOR_BYTES]);
    }

    /// WRITE DATA and WRITE DELETED DATA store the bytes and the address mark.
    /// READ DELETED DATA reads the marked sector back.
    #[test]
    fn writes_store_the_data_and_the_mark() {
        for (write, read, deleted) in [(0x45, 0x46, false), (0x49, 0x4C, true)] {
            let mut bus = ready_bus(disk(2));
            let command = data_command(write, 2, 2, 0xFF);
            let transfer = run_command(&mut bus, &command, &[0x5A], Some(SECTOR_BYTES));
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            let image = bus.mounted_floppy_image(0).unwrap();
            let sector = image.sector_at_index(0, 1).unwrap();
            assert_eq!(sector.deleted == D88_DELETED_MARK, deleted);

            let command = data_command(read, 2, 2, 0xFF);
            let transfer = run_command(&mut bus, &command, &[], Some(SECTOR_BYTES));
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            assert_eq!(transfer.data, [0x5A; SECTOR_BYTES]);
        }
    }

    /// READ DIAGNOSTIC reads the sectors from the index on.
    #[test]
    fn read_diagnostic_reads_the_track_from_the_index() {
        let mut bus = ready_bus(disk(3));
        let command = data_command(0x42, 1, 3, 0xFF);
        let transfer = run_command(&mut bus, &command, &[], Some(2 * SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, sectors_of(&[1, 2]));
    }

    /// The rows name the mark of sector 2, the command, the first record, the
    /// bytes the host sends for each compared sector, whether the terminal count
    /// follows them, the step and the result. The byte FFh fits every sector
    /// and 5Ah none.
    #[test]
    fn scan_result_names_the_verdict_and_the_position() {
        const NORMAL: SectorMark = (0, 0);
        const MATCH: u8 = 0xFF;
        const MISS: u8 = 0x5A;
        const NONE: Option<usize> = None;

        for (mark, command, record, host, terminal_count, step, expected) in [
            (
                NORMAL,
                0x51,
                1,
                vec![MISS, MATCH],
                NONE,
                1,
                [0, 0, 0x08, 0, 0, 2],
            ),
            (NORMAL, 0x51, 1, vec![MATCH], NONE, 1, [0, 0, 0x08, 0, 0, 1]),
            (NORMAL, 0x51, 3, vec![MISS], NONE, 1, [0, 0, 0x04, 1, 0, 1]),
            (
                NORMAL,
                0x51,
                1,
                vec![MISS],
                Some(SECTOR_BYTES),
                1,
                [0, 0, 0x04, 0, 0, 2],
            ),
            (
                NORMAL,
                0x51,
                1,
                vec![MATCH],
                Some(100),
                1,
                [0, 0, 0x04, 0, 0, 1],
            ),
            (
                NORMAL,
                0x51,
                2,
                vec![MISS],
                NONE,
                2,
                [ABNORMAL, 0x04, 0, 0, 0, 4],
            ),
            (
                NORMAL,
                0xD1,
                3,
                vec![MISS, MATCH],
                NONE,
                2,
                [0x04, 0, 0x08, 0, 1, 1],
            ),
            (
                DELETED,
                0x51,
                1,
                vec![MISS, MISS],
                NONE,
                1,
                [0, 0, 0x44, 0, 0, 2],
            ),
            (
                DELETED,
                0x51,
                1,
                vec![MISS, MATCH],
                NONE,
                1,
                [0, 0, 0x48, 0, 0, 2],
            ),
            (
                DELETED,
                0x71,
                1,
                vec![MISS, MISS],
                NONE,
                1,
                [0, 0, 0x44, 1, 0, 1],
            ),
            (
                DATA_CRC,
                0x51,
                2,
                vec![MATCH],
                NONE,
                1,
                [ABNORMAL, 0x20, 0x20, 0, 0, 2],
            ),
        ] {
            let mut bus = ready_bus(marked_disk(mark));
            let bytes = data_command(command, record, 3, step);
            let host_bytes = sectors_of(&host);
            let transfer = run_command(&mut bus, &bytes, &host_bytes, terminal_count);
            let label = format!("{mark:X?} {command:02X} {record} {host:X?}");
            assert_eq!(transfer.result[..6], expected, "{label}");
            let expected_count = terminal_count.unwrap_or(host_bytes.len());
            assert_eq!(transfer.byte_count, expected_count, "{label}");
            assert!(!bus.floppy.is_drive_dirty(0));
        }
    }

    /// SCAN LOW OR EQUAL finds the first sector at or below the host value, and
    /// SCAN HIGH OR EQUAL the first one at or above it.
    #[test]
    fn scan_conditions_select_the_sector() {
        for (command, host, expected) in [
            (0x51, 2, [0, 0, 0x08, 0, 0, 2]),
            (0x59, 1, [0, 0, 0x08, 0, 0, 1]),
            (0x59, 4, [0, 0, 0x00, 0, 0, 1]),
            (0x5D, 3, [0, 0, 0x08, 0, 0, 3]),
            (0x5D, 0, [0, 0, 0x00, 0, 0, 1]),
        ] {
            let mut bus = ready_bus(disk(3));
            let transfer = run_command(&mut bus, &data_command(command, 1, 3, 1), &[host], None);
            assert_eq!(transfer.result[..6], expected, "{command:02X} {host:02X}");
        }
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    #[test]
    fn command_follows_the_mark_and_the_defect_of_a_sector() {
        for (mark, command, first_record, records, expected) in [
            (DELETED, 0x46, 1, vec![1, 2], [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 1, vec![1, 3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x66, 2, vec![3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x4C, 2, vec![2, 3], [0, 0, 0x40, 0, 0, 3]),
            (
                DATA_CRC,
                0x46,
                1,
                vec![1, 2],
                [ABNORMAL, 0x20, 0x20, 0, 0, 2],
            ),
            (ID_CRC, 0x46, 1, vec![1], [ABNORMAL, 0x20, 0, 0, 0, 2]),
            (ID_CRC, 0x45, 2, vec![], [ABNORMAL, 0x20, 0, 0, 0, 2]),
            (
                NO_DATA_MARK,
                0x46,
                1,
                vec![1],
                [ABNORMAL, 0x01, 0x01, 0, 0, 2],
            ),
            (NO_ID_MARK, 0x46, 1, vec![1], [ABNORMAL, 0x01, 0, 0, 0, 2]),
        ] {
            let mut bus = ready_bus(marked_disk(mark));
            let bytes = data_command(command, first_record, 3, 0xFF);
            let ends_at_sector_3 = records.last() == Some(&3);
            let terminal_count = ends_at_sector_3.then_some(records.len() * SECTOR_BYTES);
            let transfer = run_command(&mut bus, &bytes, &[0x5A], terminal_count);
            assert_eq!(
                transfer.data,
                sectors_of(&records),
                "{mark:X?} {command:02X}"
            );
            assert_eq!(transfer.result[..6], expected, "{mark:X?} {command:02X}");
            assert_eq!(transfer.byte_count, transfer.data.len());
        }
    }

    /// FORMAT TRACK takes four bytes for each sector and replaces the track
    /// under the head in every drive mode.
    #[test]
    fn format_track_writes_the_sectors_of_the_track() {
        for (media_type, mode) in [
            (D88MediaType::Disk2D, MODE_2D),
            (D88MediaType::Disk2DD, MODE_2DD),
            (D88MediaType::Disk2HD, MODE_2HD),
        ] {
            let mut bus = ready_bus_in_mode(disk_with_media(media_type, 2), mode);
            seek(&mut bus, 1, 1);
            let identifiers = [1, 1, 5, 2, 1, 1, 6, 2, 1, 1, 7, 2];
            let command = [0x4D, 0x04, 2, 3, 0x54, 0xE5];
            let transfer = run_command(&mut bus, &command, &identifiers, None);
            assert_eq!(transfer.byte_count, identifiers.len());
            assert_eq!(transfer.result[..3], [0x04, 0, 0], "{media_type:?}");
            assert!(bus.take_drive_activity().floppy);
            assert!(bus.floppy.is_drive_dirty(0));
            let image = bus.mounted_floppy_image(0).unwrap();
            assert_eq!(image.sector_count(3), 3);
            for (slot, record) in (5..=7).enumerate() {
                let sector = image.sector_at_index(3, slot).unwrap();
                assert_eq!((sector.cylinder, sector.head), (1, 1));
                assert_eq!((sector.record, sector.size_code), (record, 2));
                assert_eq!(sector.data, [0xE5; 512]);
            }
            assert_eq!(image.sector_count(2), 2, "the other side keeps its track");
        }
    }

    #[test]
    fn write_protect_ends_writes_and_formats() {
        for command in [
            &data_command(0x45, 1, 1, 0xFF)[..],
            &[0x4D, 0, 3, 1, 0x54, 0xE5],
        ] {
            let mut image = disk(2);
            image.write_protected = true;
            let mut bus = ready_bus(image);
            let transfer = run_command(&mut bus, command, &[], None);
            assert_eq!(transfer.result[..3], [ABNORMAL, 0x02, 0]);
        }
    }

    /// Reads an ID in the given recording mode and returns the result.
    fn read_id(bus: &mut TestBus, command: u8) -> [u8; 7] {
        run_command(bus, &[command, 0x00], &[], None).result
    }

    /// READ ID returns the IDs in the order in which they pass the head. Eight
    /// IDs take one revolution of 200 ms.
    #[test]
    fn read_id_returns_the_passing_identifiers() {
        let mut bus = ready_bus(disk(8));
        let mut records = Vec::new();
        let mut times = Vec::new();
        for _ in 0..9 {
            let result = read_id(&mut bus, 0x4A);
            assert_eq!(result[..3], [0, 0, 0]);
            records.push(result[5]);
            times.push(bus.sub_cycle);
        }
        for pair in records.windows(2) {
            assert_eq!(pair[1], pair[0] % 8 + 1);
        }
        let revolution = milliseconds(&bus, REVOLUTION_MILLISECONDS);
        let elapsed = times[8] - times[0];
        assert!(elapsed.abs_diff(revolution) < milliseconds(&bus, 1));
    }

    /// An MFM track has no ID for READ ID in FM until FORMAT TRACK writes one.
    #[test]
    fn read_id_in_fm_reads_a_track_formatted_in_fm() {
        let mut bus = ready_bus(disk(2));
        assert_eq!(read_id(&mut bus, 0x0A)[..3], [ABNORMAL, 0x01, 0]);
        let format = [0x0D, 0, SECTOR_SIZE_CODE, 1, 0x1B, 0xE5];
        run_command(&mut bus, &format, &[0, 0, 7, SECTOR_SIZE_CODE], None);
        let expected = [0, 0, 0, 0, 0, 7, SECTOR_SIZE_CODE];
        assert_eq!(read_id(&mut bus, 0x0A), expected);
        assert_eq!(read_id(&mut bus, 0x4A)[..3], [ABNORMAL, 0x01, 0]);
    }

    /// Sector 1 is on the track in FM and in MFM. Each command reads and writes
    /// the copy of its recording mode, and READ ID returns only the IDs of it.
    #[test]
    fn mixed_track_answers_in_the_recording_mode_of_the_command() {
        let mut image = disk(3);
        for (slot, record) in [1, 1, 2].into_iter().enumerate() {
            image.sector_at_index_mut(0, slot).unwrap().record = record;
        }
        image.sector_at_index_mut(0, 0).unwrap().mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let mut bus = ready_bus(image);

        for (mode, slot, value, records) in [(0x00, 0, 1, vec![1]), (0x40, 1, 2, vec![1, 2])] {
            let mut found: Vec<u8> = (0..4).map(|_| read_id(&mut bus, mode | 0x0A)[5]).collect();
            found.sort_unstable();
            found.dedup();
            assert_eq!(found, records);
            let read = data_command(mode | 0x06, 1, 1, 0xFF);
            let transfer = run_command(&mut bus, &read, &[], Some(SECTOR_BYTES));
            assert_eq!(transfer.data, [value; SECTOR_BYTES]);
            let write = data_command(mode | 0x05, 1, 1, 0xFF);
            let transfer = run_command(&mut bus, &write, &[value | 0xA0], Some(SECTOR_BYTES));
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            let image = bus.mounted_floppy_image(0).unwrap();
            let written = image.sector_at_index(0, slot).unwrap();
            assert_eq!(written.data, [value | 0xA0; SECTOR_BYTES]);
        }
    }

    /// Track 0 has sector 1 in FM and track 2 has the same ID in MFM. An MFM
    /// command on track 0 does not find the sector.
    #[test]
    fn id_in_the_other_mode_under_the_head_hides_the_neighbor_track() {
        let mut fm_sector = sector(0, 0, 1, 1, vec![0x40; SECTOR_BYTES]);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let mfm_sector = |record, value| sector(0, 0, record, 1, vec![value; SECTOR_BYTES]);
        for (track, expected_st1) in [
            (vec![fm_sector.clone()], 0x01),
            (vec![fm_sector.clone(), mfm_sector(5, 0)], 0x04),
        ] {
            let tracks = vec![Some(track), None, Some(vec![mfm_sector(1, 0x80)])];
            let mut bus = ready_bus(disk_from_tracks(D88MediaType::Disk2D, tracks));
            for command in [0x46, 0x45] {
                let bytes = data_command(command, 1, 1, 0xFF);
                let transfer = run_command(&mut bus, &bytes, &[0x5A], None);
                assert_eq!(transfer.result[..3], [ABNORMAL, expected_st1, 0]);
            }
            let image = bus.mounted_floppy_image(0).unwrap();
            assert_eq!(image.sector_at_index(2, 0).unwrap().data[0], 0x80);
        }
    }

    /// An unformatted disk has no address mark. FORMAT TRACK makes its track
    /// readable.
    #[test]
    fn unformatted_disk_reads_after_a_format() {
        let mut bus = ready_bus(disk_from_tracks(D88MediaType::Disk2D, Vec::new()));
        let read = data_command(0x46, 1, 1, 0xFF);
        assert_eq!(read_id(&mut bus, 0x4A)[..3], [ABNORMAL, 0x01, 0]);
        let transfer = run_command(&mut bus, &read, &[], None);
        assert_eq!(transfer.result[..3], [ABNORMAL, 0x01, 0]);
        let format = [0x4D, 0, SECTOR_SIZE_CODE, 1, 0x36, 0xE5];
        run_command(&mut bus, &format, &[0, 0, 1, SECTOR_SIZE_CODE], None);
        let transfer = run_command(&mut bus, &read, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert_eq!(transfer.data, [0xE5; SECTOR_BYTES]);
    }

    /// The bytes follow the data rate: 32 us at 250 kbit/s and 16 us at 500
    /// kbit/s.
    #[test]
    fn data_bytes_follow_the_data_rate() {
        for (media_type, mode, bytes_per_second) in [
            (D88MediaType::Disk2D, MODE_2D, 31_250),
            (D88MediaType::Disk2DD, MODE_2DD, 31_250),
            (D88MediaType::Disk2HD, MODE_2HD, 62_500),
        ] {
            let mut bus = ready_bus_in_mode(disk_with_media(media_type, 2), mode);
            write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
            assert!(run_to_byte(&mut bus));
            let start = bus.sub_cycle;
            for _ in 1..SECTOR_BYTES {
                bus.sub_io_read(FDC_DATA);
                assert!(run_to_byte(&mut bus));
            }
            let expected =
                (SECTOR_BYTES as u64 - 1) * u64::from(bus.sub_clock_hz()) / bytes_per_second;
            assert!((bus.sub_cycle - start).abs_diff(expected) <= 2);
        }
    }

    /// A program of the sub CPU serves the bytes of a 2HD sector. The interrupt of
    /// each byte ends HALT, and the loop takes less than the 16 us of a byte.
    #[test]
    fn sub_cpu_program_reads_a_2hd_sector_without_overrun() {
        const PROGRAM_START: u16 = 0x4000;
        const PROGRAM: [u8; 19] = [
            0x31, 0x00, 0x7F, // LD SP,7F00
            0x21, 0x00, 0x50, // LD HL,5000
            0x01, 0xFB, 0x00, // LD BC,00FB
            0xFB, // EI
            0x76, // HALT
            0xED, 0xA2, // INI
            0x20, 0xFA, // JR NZ,4009
            0xDB, 0xF8, // IN A,(F8)
            0xF3, // DI
            0x76, // HALT
        ];
        const BUFFER_START: u16 = 0x5000;

        let data: Vec<u8> = (0..SECTOR_BYTES).map(|index| index as u8).collect();
        for clock_select in [ClockSelect::FourMhz, ClockSelect::EightMhz] {
            let mut bus = TestBus::new(Pc8801Model::PC8801MC, clock_select, 48_000);
            let track = vec![sector(0, 0, 1, 1, data.clone())];
            let image = disk_from_tracks(D88MediaType::Disk2HD, vec![Some(track)]);
            bus.insert_floppy(0, image, None);
            make_ready(&mut bus, MODE_2HD);
            for (address, value) in (PROGRAM_START..).zip(PROGRAM) {
                bus.sub_mem.write(address, value);
            }
            write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));

            let main_cpu = cpu_z80::Z80::new(bus.cpu_clock_hz());
            let mut sub_cpu = cpu_z80::Z80::new(bus.sub_clock_hz());
            sub_cpu.pc = PROGRAM_START;
            let mut machine = Pc8801Machine::new(main_cpu, sub_cpu, bus);
            let two_revolutions = u64::from(machine.bus.cpu_clock_hz()) / 3;
            machine.run_for(two_revolutions);

            assert_eq!(read_result(&mut machine.bus)[..3], [0, 0, 0]);
            let buffer: Vec<u8> = (BUFFER_START..)
                .take(SECTOR_BYTES)
                .map(|address| machine.bus.sub_mem.read(address))
                .collect();
            assert_eq!(buffer, data);
        }
    }

    /// The host serves three bytes and misses the next one.
    #[test]
    fn unserved_byte_ends_with_overrun() {
        for command in [0x46, 0x45] {
            let mut bus = ready_bus(disk(2));
            write_fdc_command(&mut bus, &data_command(command, 1, 2, 0xFF));
            for _ in 0..3 {
                assert!(run_to_byte(&mut bus));
                if command == 0x46 {
                    bus.sub_io_read(FDC_DATA);
                } else {
                    bus.sub_io_write(FDC_DATA, 0x5A);
                }
            }
            run_until(&mut bus, |bus| {
                bus.sub_io_read(FDC_STATUS).0 & 0x20 == 0 && bus.sub_irq_pending()
            });
            let transfer = serve_command(&mut bus, &[], None);
            assert_eq!(transfer.result[..2], [ABNORMAL, 0x10], "{command:02X}");
        }
    }

    /// Both drives step at the same time. Each one reports its own end. A step
    /// of the 48 TPI mode takes the head over two cylinders.
    #[test]
    fn seeks_on_both_drives_overlap() {
        let mut bus = ready_bus(disk(2));
        let start = bus.sub_cycle;
        write_fdc_command(&mut bus, &[0x0F, 0x00, 30]);
        write_fdc_command(&mut bus, &[0x0F, 0x01, 15]);
        assert_eq!(bus.sub_io_read(FDC_STATUS).0 & 0x0F, 0x03);
        run_until(&mut bus, |bus| bus.sub_irq_pending());
        assert_eq!(take_drive_statuses(&mut bus), [0x21]);
        assert_eq!(bus.sub_io_read(FDC_STATUS).0 & 0x0F, 0x01);
        run_until(&mut bus, |bus| bus.sub_irq_pending());
        let elapsed = bus.sub_cycle - start;
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 60);
        assert_eq!(bus.floppy_drives[1].resting_cylinder(), 30);
        let expected = milliseconds(&bus, 30 * 6);
        assert!(elapsed.abs_diff(expected) < milliseconds(&bus, 10));

        write_fdc_command(&mut bus, &[0x07, 0x00]);
        run_until(&mut bus, |bus| bus.sub_irq_pending());
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 0);
    }

    /// A state in the middle of a transfer and of a seek replays to the same end.
    #[test]
    fn state_restore_during_a_transfer_replays_exactly() {
        for command in [0x46, 0x45] {
            let mut bus = ready_bus(disk(2));
            write_fdc_command(&mut bus, &[0x0F, 0x01, 39]);
            write_fdc_command(&mut bus, &data_command(command, 2, 2, 0xFF));
            for _ in 0..100 {
                assert!(run_to_byte(&mut bus));
                if command == 0x46 {
                    bus.sub_io_read(FDC_DATA);
                } else {
                    bus.sub_io_write(FDC_DATA, 0x5A);
                }
            }
            let state = bus.capture_runtime_state().unwrap();
            let finish = |bus: &mut TestBus| -> (Transfer, u64, Vec<u8>, u64) {
                let transfer = serve_command(bus, &[0xA5], Some(SECTOR_BYTES - 100));
                let result_cycle = bus.sub_cycle;
                run_until(bus, |bus| bus.sub_irq_pending());
                let statuses = take_drive_statuses(bus);
                (transfer, result_cycle, statuses, bus.sub_cycle)
            };
            let expected = finish(&mut bus);
            assert_eq!(expected.0.result[..3], [0, 0, 0]);
            assert_eq!(expected.2, [0x21]);

            let mut restored = new_bus();
            std::mem::swap(&mut restored.floppy, &mut bus.floppy);
            restored.restore_runtime_state(state).unwrap();
            assert_eq!(finish(&mut restored), expected);
        }
    }

    /// Advances past the head load to the ID search of a data command.
    fn run_to_search(bus: &mut TestBus) {
        run_until(bus, |bus| {
            matches!(
                bus.fdc_sequencer.capture_state().step,
                SequencerStep::IdFound | SequencerStep::SearchEnd
            )
        });
    }

    /// Reads sector 1 and returns the transfer with the cycle of its end.
    fn finish_sector_read(bus: &mut TestBus) -> (Transfer, u64) {
        let transfer = serve_command(bus, &[], Some(SECTOR_BYTES));
        (transfer, bus.sub_cycle)
    }

    #[test]
    fn state_restore_during_an_id_search_replays_exactly() {
        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        run_to_search(&mut bus);
        let state = bus.capture_runtime_state().unwrap();
        let expected = finish_sector_read(&mut bus);
        assert_eq!(expected.0.data, [1; SECTOR_BYTES]);

        let mut restored = new_bus();
        std::mem::swap(&mut restored.floppy, &mut bus.floppy);
        restored.restore_runtime_state(state).unwrap();
        assert_eq!(finish_sector_read(&mut restored), expected);
    }

    #[test]
    fn state_restore_while_a_command_waits_for_a_disk_replays_exactly() {
        let mut bus = new_bus();
        write_fdc_command(&mut bus, &[0x03, 0xDF, 0x03]);
        bus.sub_io_write(MOTOR_CONTROL, BOTH_MOTORS);
        write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
        run_milliseconds(&mut bus, 1_000);
        let state = bus.capture_runtime_state().unwrap();
        let finish = |bus: &mut TestBus| {
            assert!(!bus.sub_irq_pending());
            bus.insert_floppy(0, disk(2), None);
            finish_sector_read(bus)
        };
        let expected = finish(&mut bus);
        assert_eq!(expected.0.data, [1; SECTOR_BYTES]);

        let mut restored = new_bus();
        restored.restore_runtime_state(state).unwrap();
        assert_eq!(finish(&mut restored), expected);
    }

    /// Port 0xF4 changes the controller clock alone while READ DATA searches its
    /// sector. The search goes on at the new data rate.
    #[test]
    fn clock_change_during_a_search_takes_the_new_data_rate() {
        const CLOCK_2HD_ONLY: u8 = 0x20;

        for (first_mode, second_mode, readable) in [
            (MODE_2D, CLOCK_2HD_ONLY, false),
            (CLOCK_2HD_ONLY, MODE_2D, true),
        ] {
            let mut bus = ready_bus_in_mode(disk(2), first_mode);
            write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
            run_to_search(&mut bus);
            bus.sub_io_write(DRIVE_CONTROL, second_mode);
            let start = bus.sub_cycle;
            let transfer = serve_command(&mut bus, &[], Some(SECTOR_BYTES));
            if readable {
                assert_eq!(transfer.result[..3], [0, 0, 0]);
                assert_eq!(transfer.data, [1; SECTOR_BYTES]);
            } else {
                assert_eq!(transfer.result[..3], [ABNORMAL, 0x01, 0]);
                assert_eq!(transfer.byte_count, 0);
                let revolution = milliseconds(&bus, REVOLUTION_MILLISECONDS);
                let elapsed = bus.sub_cycle - start;
                assert!((revolution..=2 * revolution).contains(&elapsed));
            }
        }
    }

    #[test]
    fn invalid_sequencer_and_drive_states_are_rejected() {
        let mut bus = ready_bus(disk(2));
        let mut state = bus.capture_runtime_state().unwrap();
        state.fdc_sequencer.byte_index = 1;
        assert!(bus.restore_runtime_state(state).is_err());
        let mut state = bus.capture_runtime_state().unwrap();
        state.floppy_drives[1].spindle.reference_speed = u64::MAX;
        assert!(bus.restore_runtime_state(state).is_err());
        let state = bus.capture_runtime_state().unwrap();
        assert!(bus.restore_runtime_state(state).is_ok());
    }

    #[test]
    fn sector_read_and_write_record_floppy_activity_until_taken() {
        let floppy = common::DriveActivity {
            floppy: true,
            ..common::DriveActivity::default()
        };
        for command in [0x46, 0x45] {
            let mut bus = ready_bus(disk(2));
            assert!(bus.take_drive_activity().is_idle());
            let bytes = data_command(command, 2, 2, 0xFF);
            run_command(&mut bus, &bytes, &[0x5A], Some(SECTOR_BYTES));
            assert_eq!(bus.take_drive_activity(), floppy);
            assert!(bus.take_drive_activity().is_idle());
        }
    }

    #[test]
    fn read_id_head_movement_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = ready_bus(disk(2));
        read_id(&mut bus, 0x4A);
        seek(&mut bus, 0, 2);
        write_fdc_command(&mut bus, &[0x07, 0x00]);
        run_until(&mut bus, |bus| bus.sub_irq_pending());
        take_drive_statuses(&mut bus);
        let state = bus.capture_runtime_state().unwrap();
        bus.restore_runtime_state(state).unwrap();
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.insert_floppy(0, disk(2), None);
        assert!(bus.take_drive_activity().is_idle());
    }
}
