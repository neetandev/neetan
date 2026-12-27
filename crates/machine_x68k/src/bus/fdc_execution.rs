//! Adapter of the floppy execution phase sequencer.
//!
//! The adapter converts CPU cycles to drive time and schedules one event at
//! the next due step of the sequencer. Each data byte raises one external
//! request on DMAC channel 0. In the non-DMA mode the byte raises the FDC
//! interrupt and waits for the CPU. The adapter stores written sectors and
//! formats tracks.

use common::TraceSink;
use device::{
    floppy::MountedFloppy,
    floppy_drive::disk_access::{clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle},
    upd765a_fdc::{
        SeekTarget, Upd765aFdc,
        sequencer::{
            DriveSelect, FORMAT_ID_BYTES, FdcSequencer, SequencerAction, SequencerMedium, StepWidth,
        },
    },
};

use super::X68kBus;
use crate::scheduler::EventX68k;

impl<T: TraceSink> X68kBus<T> {
    /// Returns the sequencer and the controller with the medium of the active
    /// command.
    fn fdc_with_medium(&mut self) -> (&mut FdcSequencer, &mut Upd765aFdc, SequencerMedium<'_>) {
        let drive = self.fdc.current_drive();
        let image = if self.fdd.inserted(drive) {
            self.mounted_floppies[drive]
                .as_ref()
                .map(MountedFloppy::image)
        } else {
            None
        };
        let medium = SequencerMedium {
            image,
            drives: &mut self.floppy_drives,
            data_rate: self.fdd.media_density().into(),
            access_mode: None,
            drive_select: DriveSelect::UnitSelect,
        };
        (&mut self.fdc_sequencer, &mut self.fdc, medium)
    }

    /// Returns the drive time of the current bus cycle.
    pub(super) fn fdc_now(&self) -> u64 {
        clock_cycles_to_nanoseconds(self.cycle_after_waits(), self.floppy_clock_hz())
    }

    /// Returns the rate of the CPU cycles in Hz.
    pub(super) fn floppy_clock_hz(&self) -> u32 {
        self.model.cpu_clock_hz(self.cpu_mode)
    }

    /// Starts the execution phase of a data command.
    pub(super) fn start_fdc_execution(&mut self) {
        self.fdc_sequencer
            .start(self.fdc_now(), self.fdd.media_density().into());
        self.handle_fdc_execution();
    }

    /// Starts SEEK or RECALIBRATE on a drive.
    pub(super) fn start_fdc_seek(&mut self, drive: usize, target: SeekTarget) {
        let action = self.fdc_sequencer.start_seek(
            self.fdc_now(),
            &mut self.fdc,
            drive,
            target,
            self.fdd.media_density().into(),
            StepWidth::OneCylinder,
        );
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

    /// Schedules the execution event at the next due step of the sequencer.
    pub(super) fn schedule_fdc_execution(&mut self) {
        match self.fdc_sequencer.next_due() {
            Some(due) => {
                let cycle = nanoseconds_to_clock_cycle(due, self.floppy_clock_hz());
                self.scheduler.schedule(EventX68k::Fdc, cycle);
            }
            None => self.scheduler.cancel(EventX68k::Fdc),
        }
    }

    /// Lets the sequencer follow the spindle speed, the disk and the ready
    /// signal of the drives.
    pub(super) fn follow_floppy_spindles(&mut self) {
        let now = self.fdc_now();
        let (sequencer, fdc, mut medium) = self.fdc_with_medium();
        sequencer.follow_spindle(now, fdc, &mut medium);
        self.schedule_fdc_execution();
    }

    /// Starts the controller clock again after a standby.
    pub(super) fn leave_fdc_standby(&mut self) {
        let now = self.fdc_now();
        let (sequencer, fdc, mut medium) = self.fdc_with_medium();
        sequencer.leave_standby(now, fdc, &mut medium);
    }

    /// Passes the end of the DMAC transfer count to the terminal count input of
    /// the controller.
    pub(super) fn on_fdc_terminal_count(&mut self) {
        self.fdc_sequencer
            .assert_terminal_count(self.fdc_now(), &mut self.fdc);
        self.sync_fdc_interrupt();
        self.schedule_fdc_execution();
    }

    /// Performs the action of a sequencer step on the drive of the active
    /// command.
    fn perform_fdc_sequencer_action(&mut self, drive: usize, action: SequencerAction) {
        match action {
            SequencerAction::None | SequencerAction::StepPulse => {}
            SequencerAction::TransferByte => {
                self.floppy_access.record();
                if self.fdc.state.nd {
                    self.sync_fdc_interrupt();
                } else {
                    self.assert_fdc_dmac_request();
                }
            }
            SequencerAction::StoreSector {
                track_index,
                slot,
                deleted_mark,
            } => {
                let data = self.fdc.execution_write_buf().to_vec();
                if let Some(mounted) = self.inserted_floppy_mut(drive)
                    && mounted.write_sector_at(track_index, slot, &data, deleted_mark)
                {
                    self.floppy_access.record();
                }
            }
            SequencerAction::FormatTrack { cylinder, head } => {
                self.format_floppy_track(drive, cylinder, head);
            }
            SequencerAction::Interrupt => self.raise_fdc_interrupt(),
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
        if let Some(mounted) = self.inserted_floppy_mut(drive) {
            mounted.format_track_under_head(
                cylinder,
                head,
                drive_pitch,
                &identifiers,
                data_size_code,
                fill_byte,
                mfm,
            );
            self.floppy_access.record();
        }
    }
}

#[cfg(test)]
mod tests {
    use device::floppy::{
        D88MediaType,
        d88::{
            D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
            D88_STATUS_DELETED, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
            D88_STATUS_NO_ID_ADDRESS_MARK,
        },
    };

    use crate::{
        X68kModel,
        bus::{
            X68kBus,
            floppy_test_support::{
                DMA_BUFFER, FDC_STATUS, FDD_SELECT, MOTOR_ON, SECTOR_BYTES, SECTOR_SIZE_CODE,
                buffer, disk, disk_with, fast_bus, fdc_signal, fill_buffer, finish_command,
                make_ready, milliseconds, program_fdc_dmac, read_register, ready_bus, run_command,
                run_milliseconds, run_until, sector_value, take_drive_statuses, write_fdc_command,
                write_register,
            },
            test_support::bus,
        },
    };

    /// ST0 of an abnormal termination.
    const ABNORMAL: u8 = 0x40;

    /// Returns the bytes of a data command on cylinder 0, head 0, drive 0.
    fn data_command(command: u8, record: u8, end_of_track: u8, last: u8) -> [u8; 9] {
        [
            command,
            0,
            0,
            0,
            record,
            SECTOR_SIZE_CODE,
            end_of_track,
            0x1B,
            last,
        ]
    }

    /// READ DATA follows the terminal count and the sectors of the track. The
    /// disk has the sectors 1 and 2.
    #[test]
    fn read_data_ends_at_the_terminal_count_or_at_a_sector() {
        for (end_of_track, count, expected) in [
            (2, 2, [0, 0, 0, 1, 0, 1]),
            (3, 2, [0, 0, 0, 0, 0, 3]),
            (3, 3, [ABNORMAL, 0x04, 0, 0, 0, 3]),
            (2, 3, [ABNORMAL, 0x80, 0, 0, 0, 2]),
        ] {
            let mut bus = ready_bus(disk(2));
            program_fdc_dmac(&mut bus, true, SECTOR_BYTES * count);
            let result = run_command(&mut bus, &data_command(0x46, 1, end_of_track, 0xFF));
            assert_eq!(result[..6], expected, "EOT {end_of_track} count {count}");
            let data = [sector_value(0, 0, 1), sector_value(0, 0, 2)];
            assert_eq!(
                buffer(&bus, SECTOR_BYTES * 2),
                data.map(|value| [value; SECTOR_BYTES]).concat()
            );
        }
    }

    /// The terminal count arrives inside of sector 1 or with its last byte.
    #[test]
    fn terminal_count_reports_the_sector_after_the_final_one() {
        for command in [0x46, 0x45] {
            for (byte_count, end_of_track, expected) in [
                (3, 2, [0, 0, 2]),
                (SECTOR_BYTES, 2, [0, 0, 2]),
                (3, 1, [1, 0, 1]),
            ] {
                let mut bus = ready_bus(disk(2));
                fill_buffer(&mut bus, SECTOR_BYTES, 0x5A);
                program_fdc_dmac(&mut bus, command == 0x46, byte_count);
                let result = run_command(&mut bus, &data_command(command, 1, end_of_track, 0xFF));
                assert_eq!(result[..3], [0, 0, 0]);
                assert_eq!(result[3..6], expected);
                let image = bus.mounted_floppy_image(0).unwrap();
                let second_sector = image.sector_at_index(0, 1).unwrap();
                assert_eq!(second_sector.data[0], sector_value(0, 0, 2));
                if command == 0x45 {
                    let mut written = vec![0x5A; byte_count];
                    written.resize(SECTOR_BYTES, 0);
                    assert_eq!(image.sector_at_index(0, 0).unwrap().data, written);
                }
            }
        }
    }

    /// The disk has no sector 3. Reads and writes end with No Data there.
    #[test]
    fn missing_sector_ends_read_and_write_with_no_data() {
        for command in [0x46, 0x45, 0x49] {
            for first_record in [2, 3] {
                let mut bus = ready_bus(disk(2));
                program_fdc_dmac(&mut bus, command == 0x46, SECTOR_BYTES * 8);
                let result = run_command(&mut bus, &data_command(command, first_record, 8, 0xFF));
                assert_eq!(result, [ABNORMAL, 0x04, 0, 0, 0, 3, SECTOR_SIZE_CODE]);
            }
        }
    }

    #[test]
    fn multi_track_read_continues_on_side_1() {
        let mut bus = ready_bus(disk(2));
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
        let result = run_command(&mut bus, &data_command(0xC6, 2, 2, 0xFF));
        assert_eq!(result, [0x04, 0, 0, 0, 1, 2, SECTOR_SIZE_CODE]);
        assert_eq!(bus.ram_byte(DMA_BUFFER), Some(sector_value(0, 0, 2)));
        assert_eq!(
            bus.ram_byte(DMA_BUFFER + SECTOR_BYTES as u32),
            Some(sector_value(0, 1, 1))
        );
    }

    /// WRITE DATA and WRITE DELETED DATA store the bytes and the address mark.
    /// READ DELETED DATA reads the marked sector back.
    #[test]
    fn writes_store_the_data_and_the_mark() {
        for (write, read, deleted) in [(0x45, 0x46, false), (0x49, 0x4C, true)] {
            let mut bus = ready_bus(disk(2));
            fill_buffer(&mut bus, SECTOR_BYTES, 0x5A);
            program_fdc_dmac(&mut bus, false, SECTOR_BYTES);
            let result = run_command(&mut bus, &data_command(write, 2, 2, 0xFF));
            assert_eq!(result[..3], [0, 0, 0]);
            let image = bus.mounted_floppy_image(0).unwrap();
            let sector = image.sector_at_index(0, 1).unwrap();
            assert_eq!(sector.data, [0x5A; SECTOR_BYTES]);
            assert_eq!(sector.deleted == D88_DELETED_MARK, deleted);

            fill_buffer(&mut bus, SECTOR_BYTES, 0x00);
            program_fdc_dmac(&mut bus, true, SECTOR_BYTES);
            let result = run_command(&mut bus, &data_command(read, 2, 2, 0xFF));
            assert_eq!(result[..3], [0, 0, 0]);
            assert_eq!(buffer(&bus, SECTOR_BYTES), [0x5A; SECTOR_BYTES]);
        }
    }

    /// READ DIAGNOSTIC reads from the index on and reports the differing IDs.
    #[test]
    fn read_diagnostic_reads_the_track_from_the_index() {
        let mut bus = ready_bus(disk(3));
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
        let result = run_command(&mut bus, &data_command(0x42, 1, 3, 0xFF));
        assert_eq!(result[..3], [0, 0, 0]);
        assert_eq!(bus.ram_byte(DMA_BUFFER), Some(sector_value(0, 0, 1)));
        assert_eq!(
            bus.ram_byte(DMA_BUFFER + SECTOR_BYTES as u32),
            Some(sector_value(0, 0, 2))
        );
    }

    /// The host sends the same byte for every compared position. The byte FFh
    /// fits every sector and 5Ah none.
    #[test]
    fn scan_result_names_the_position_and_the_side() {
        const SCAN_EQUAL: u8 = 0x51;
        const MULTI_TRACK: u8 = 0x80;

        for (command, record, step, host, count, expected) in [
            (
                SCAN_EQUAL,
                1,
                1,
                0xFF,
                2 * SECTOR_BYTES,
                [0, 0, 0x08, 0, 0, 1],
            ),
            (SCAN_EQUAL, 1, 1, 0x5A, SECTOR_BYTES, [0, 0, 0x04, 0, 0, 2]),
            (SCAN_EQUAL, 1, 1, 0xFF, 100, [0, 0, 0x04, 0, 0, 1]),
            (SCAN_EQUAL, 2, 1, 0x5A, SECTOR_BYTES, [0, 0, 0x04, 1, 0, 1]),
            (
                SCAN_EQUAL,
                1,
                2,
                0x5A,
                4 * SECTOR_BYTES,
                [ABNORMAL, 0x04, 0, 0, 0, 3],
            ),
            (
                SCAN_EQUAL | MULTI_TRACK,
                2,
                2,
                0x5A,
                SECTOR_BYTES,
                [0, 0, 0x04, 0, 1, 1],
            ),
        ] {
            let mut bus = ready_bus(disk(2));
            fill_buffer(&mut bus, count, host);
            program_fdc_dmac(&mut bus, false, count);
            let result = run_command(&mut bus, &data_command(command, record, 2, step));
            assert_eq!(result[..6], expected, "{command:02X} {host:02X} {count}");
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
            fill_buffer(&mut bus, SECTOR_BYTES * 4, host);
            program_fdc_dmac(&mut bus, false, SECTOR_BYTES * 4);
            let result = run_command(&mut bus, &data_command(command, 1, 3, 1));
            assert_eq!(result[..6], expected, "{command:02X} {host:02X}");
        }
    }

    /// The size code of the command sets the length of a comparison. A sector
    /// without data gives no hit.
    #[test]
    fn scan_compares_the_length_of_the_size_code() {
        for (length, expected) in [
            (2 * SECTOR_BYTES, [0, 0, 0x08, 0, 0, 1]),
            (0, [0, 0, 0x04, 1, 0, 1]),
        ] {
            let image = disk_with(D88MediaType::Disk2HD, 1, 1, |_, _, _| vec![0x11; length]);
            let mut bus = ready_bus(image);
            fill_buffer(&mut bus, SECTOR_BYTES, 0x11);
            program_fdc_dmac(&mut bus, false, SECTOR_BYTES);
            let result = run_command(&mut bus, &data_command(0x51, 1, 1, 1));
            assert_eq!(result[..6], expected, "{length} bytes");
        }
    }

    /// FORMAT TRACK with a sector count of zero leaves a track without
    /// sectors.
    #[test]
    fn format_track_without_sectors_erases_the_track() {
        let mut bus = ready_bus(disk(2));
        let result = run_command(&mut bus, &[0x4D, 0, SECTOR_SIZE_CODE, 0, 0x54, 0xE5]);
        assert_eq!(result[..3], [0, 0, 0]);
        assert_eq!(bus.mounted_floppy_image(0).unwrap().sector_count(0), 0);
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    /// The host sends 02h, the content of sector 2, or 03h, the content of
    /// sector 3, for a SCAN EQUAL.
    #[test]
    fn command_follows_the_mark_and_the_defect_of_a_sector() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);
        const NO_DATA_MARK: (u8, u8) = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);
        const NO_ID_MARK: (u8, u8) = (0, D88_STATUS_NO_ID_ADDRESS_MARK);

        for (mark, command, first_record, host, count, read_values, expected) in [
            (DELETED, 0x46, 1, 0, 3, vec![1, 2], [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 1, 0, 2, vec![1, 3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x4C, 2, 0, 3, vec![2, 3], [0, 0, 0x40, 0, 0, 3]),
            (
                DATA_CRC,
                0x46,
                1,
                0,
                3,
                vec![1, 2],
                [ABNORMAL, 0x20, 0x20, 0, 0, 2],
            ),
            (ID_CRC, 0x46, 1, 0, 3, vec![1], [ABNORMAL, 0x20, 0, 0, 0, 2]),
            (ID_CRC, 0x45, 2, 2, 3, vec![], [ABNORMAL, 0x20, 0, 0, 0, 2]),
            (
                NO_DATA_MARK,
                0x46,
                1,
                0,
                3,
                vec![1],
                [ABNORMAL, 0x01, 0x01, 0, 0, 2],
            ),
            (
                NO_ID_MARK,
                0x46,
                1,
                0,
                3,
                vec![1],
                [ABNORMAL, 0x01, 0, 0, 0, 2],
            ),
            (DELETED, 0x51, 1, 3, 3, vec![], [0, 0, 0x44, 0, 0, 2]),
            (DELETED, 0x51, 1, 2, 3, vec![], [0, 0, 0x48, 0, 0, 2]),
            (DELETED, 0x71, 1, 3, 3, vec![], [0, 0, 0x48, 0, 0, 3]),
            (DELETED, 0x71, 1, 2, 2, vec![], [0, 0, 0x44, 1, 0, 1]),
            (
                DATA_CRC,
                0x51,
                1,
                2,
                3,
                vec![],
                [ABNORMAL, 0x20, 0x20, 0, 0, 2],
            ),
        ] {
            let reads = matches!(command & 0x1F, 0x06 | 0x0C);
            let mut image = disk(3);
            let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
            (marked.deleted, marked.status) = mark;
            let mut bus = ready_bus(image);
            fill_buffer(&mut bus, SECTOR_BYTES * 3, host);
            program_fdc_dmac(&mut bus, reads, SECTOR_BYTES * count);
            let result = run_command(&mut bus, &data_command(command, first_record, 3, 1));
            assert_eq!(result[..6], expected, "{mark:X?} {command:#04X} {host}");
            for (index, &value) in read_values.iter().enumerate() {
                let address = DMA_BUFFER + (index * SECTOR_BYTES) as u32;
                assert_eq!(bus.ram_byte(address), Some(value));
            }
            if reads {
                let end = DMA_BUFFER + (read_values.len() * SECTOR_BYTES) as u32;
                assert_eq!(bus.ram_byte(end), Some(0), "{mark:X?} {command:#04X}");
            }
        }
    }

    /// FORMAT TRACK takes four bytes for each sector by DMA and replaces the
    /// track under the head.
    #[test]
    fn format_track_writes_the_sectors_of_the_track() {
        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &[0x0F, 0x04, 0x01]);
        run_until(&mut bus, fdc_signal);
        take_drive_statuses(&mut bus);
        let identifiers = [1, 1, 5, 2, 1, 1, 6, 2, 1, 1, 7, 2];
        for (offset, value) in (0..).zip(identifiers) {
            write_register(&mut bus, DMA_BUFFER + offset, value);
        }
        program_fdc_dmac(&mut bus, false, identifiers.len());
        let result = run_command(&mut bus, &[0x4D, 0x04, 2, 3, 0x54, 0xE5]);
        assert_eq!(result[..3], [0x04, 0, 0]);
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

    #[test]
    fn write_protect_ends_writes_and_formats() {
        for command in [
            &data_command(0x45, 1, 1, 0xFF)[..],
            &[0x4D, 0, 3, 1, 0x54, 0xE5],
        ] {
            let mut image = disk(2);
            image.write_protected = true;
            let mut bus = ready_bus(image);
            program_fdc_dmac(&mut bus, false, SECTOR_BYTES);
            assert_eq!(run_command(&mut bus, command)[..3], [ABNORMAL, 0x02, 0]);
        }
    }

    /// READ ID returns the IDs in the order in which they pass the head. The
    /// distance of two IDs follows from the layout of the track.
    #[test]
    fn read_id_returns_the_passing_identifiers() {
        let mut bus = ready_bus(disk(8));
        let mut records = Vec::new();
        let mut times = Vec::new();
        for _ in 0..9 {
            let result = run_command(&mut bus, &[0x4A, 0x00]);
            assert_eq!(result[..3], [0, 0, 0]);
            records.push(result[5]);
            times.push(bus.current_cycle);
        }
        for pair in records.windows(2) {
            assert_eq!(pair[1], pair[0] % 8 + 1);
        }
        let revolution = milliseconds(&bus, 1_000) / 6;
        let elapsed = times[8] - times[0];
        assert!(
            elapsed.abs_diff(revolution) < milliseconds(&bus, 1),
            "{elapsed}"
        );
    }

    /// The FDC reads the ID of a disk only at the data rate of its density.
    #[test]
    fn read_id_needs_the_data_rate_of_the_disk() {
        for (media_type, matching_select) in
            [(D88MediaType::Disk2HD, 0x80), (D88MediaType::Disk2DD, 0x90)]
        {
            let mut image = disk(1);
            image.media_type = media_type;
            let mut bus = ready_bus(image);
            for select in [0x80, 0x90] {
                write_register(&mut bus, FDD_SELECT, select);
                let result = run_command(&mut bus, &[0x4A, 0]);
                let expected = if select == matching_select {
                    [0, 0]
                } else {
                    [ABNORMAL, 0x01]
                };
                assert_eq!(result[..2], expected, "{select:02X}");
            }
        }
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

        for (mode, slot, value, records) in [(0x00, 0, 0x01, vec![1]), (0x40, 1, 0x02, vec![1, 2])]
        {
            let mut found: Vec<u8> = (0..4)
                .map(|_| run_command(&mut bus, &[mode | 0x0A, 0])[5])
                .collect();
            found.sort_unstable();
            found.dedup();
            assert_eq!(found, records);
            program_fdc_dmac(&mut bus, true, SECTOR_BYTES);
            let result = run_command(&mut bus, &data_command(mode | 0x06, 1, 1, 0xFF));
            assert_eq!(result[..3], [0, 0, 0]);
            assert_eq!(buffer(&bus, SECTOR_BYTES), [value; SECTOR_BYTES]);
            fill_buffer(&mut bus, SECTOR_BYTES, value | 0xA0);
            program_fdc_dmac(&mut bus, false, SECTOR_BYTES);
            let result = run_command(&mut bus, &data_command(mode | 0x05, 1, 1, 0xFF));
            assert_eq!(result[..3], [0, 0, 0]);
            let image = bus.mounted_floppy_image(0).unwrap();
            let written = image.sector_at_index(0, slot).unwrap();
            assert_eq!(written.data, [value | 0xA0; SECTOR_BYTES]);
        }
    }

    /// Returns the CPU cycles from the first to the last data byte of a read of
    /// one sector.
    fn transfer_cycles(bus: &mut X68kBus) -> u64 {
        program_fdc_dmac(bus, true, SECTOR_BYTES);
        fill_buffer(bus, SECTOR_BYTES, 0);
        write_fdc_command(bus, &data_command(0x46, 1, 1, 0xFF));
        run_until(bus, |bus| bus.ram_byte(DMA_BUFFER) != Some(0));
        let start = bus.current_cycle;
        run_until(bus, |bus| {
            bus.ram_byte(DMA_BUFFER + SECTOR_BYTES as u32 - 1) != Some(0)
        });
        let cycles = bus.current_cycle - start;
        assert_eq!(finish_command(bus)[..3], [0, 0, 0]);
        cycles
    }

    /// The bytes follow the data rate at both CPU clocks: 16 us at 500 kbit/s
    /// and 26.7 us at 300 kbit/s.
    #[test]
    fn data_bytes_follow_the_data_rate_at_every_cpu_clock() {
        for (media_type, select, bits_per_second) in [
            (D88MediaType::Disk2HD, MOTOR_ON, 500_000),
            (D88MediaType::Disk2DD, MOTOR_ON | 0x10, 300_000),
        ] {
            for mut bus in [bus(X68kModel::X68000), fast_bus()] {
                let image = disk_with(media_type, 1, 1, |_, _, _| vec![0x5A; SECTOR_BYTES]);
                make_ready(&mut bus, image);
                write_register(&mut bus, FDD_SELECT, select);
                let expected = (SECTOR_BYTES as u64 - 1) * 8 * bus.cpu_clock_hz / bits_per_second;
                let cycles = transfer_cycles(&mut bus);
                let two_bytes = expected / 512;
                assert!(
                    cycles.abs_diff(expected) < two_bytes,
                    "{cycles} and {expected}"
                );
            }
        }
    }

    /// Nothing serves the data bytes while DMAC channel 0 is idle.
    #[test]
    fn unserved_bytes_end_with_overrun() {
        for command in [0x46, 0x45] {
            let mut bus = ready_bus(disk(2));
            let result = run_command(&mut bus, &data_command(command, 1, 2, 0xFF));
            assert_eq!(result[..2], [ABNORMAL, 0x10], "{command:02X}");
        }
    }

    /// Both drives step at the same time. Each one reports its own end.
    #[test]
    fn seeks_on_both_drives_overlap() {
        let mut bus = ready_bus(disk(2));
        bus.insert_floppy(1, disk(2), None).unwrap();
        run_milliseconds(&mut bus, 600);
        take_drive_statuses(&mut bus);

        let start = bus.current_cycle;
        write_fdc_command(&mut bus, &[0x0F, 0x00, 40]);
        write_fdc_command(&mut bus, &[0x0F, 0x01, 20]);
        assert_eq!(read_register(&mut bus, FDC_STATUS) & 0x0F, 0x03);
        run_until(&mut bus, fdc_signal);
        assert_eq!(take_drive_statuses(&mut bus), [0x21]);
        assert_eq!(read_register(&mut bus, FDC_STATUS) & 0x0F, 0x01);
        run_until(&mut bus, fdc_signal);
        let elapsed = bus.current_cycle - start;
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 40);
        assert_eq!(bus.floppy_drives[1].resting_cylinder(), 20);
        let expected = milliseconds(&bus, 40 * 3);
        assert!(
            elapsed.abs_diff(expected) < milliseconds(&bus, 4),
            "{elapsed}"
        );

        write_fdc_command(&mut bus, &[0x07, 0x00]);
        run_until(&mut bus, fdc_signal);
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 0);
    }

    /// A state in the middle of a transfer replays to the same end.
    #[test]
    fn state_restore_during_a_transfer_replays_exactly() {
        let mut bus = ready_bus(disk(2));
        bus.insert_floppy(1, disk(2), None).unwrap();
        run_milliseconds(&mut bus, 600);
        take_drive_statuses(&mut bus);
        write_fdc_command(&mut bus, &[0x0F, 0x01, 60]);
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES);
        write_fdc_command(&mut bus, &data_command(0x46, 2, 2, 0xFF));
        run_until(&mut bus, |bus| bus.fdc.state.exec_index == 500);
        let state = bus.capture_runtime_state().unwrap();

        let finish = |bus: &mut X68kBus| {
            let result = finish_command(bus);
            let result_cycle = bus.current_cycle;
            run_until(bus, fdc_signal);
            let statuses = take_drive_statuses(bus);
            (
                result,
                result_cycle,
                statuses,
                bus.current_cycle,
                buffer(bus, SECTOR_BYTES),
            )
        };
        let expected = finish(&mut bus);
        assert_eq!(expected.0[..3], [0, 0, 0]);
        assert_eq!(expected.2, [0x21]);
        fill_buffer(&mut bus, SECTOR_BYTES, 0);
        bus.restore_runtime_state(state).unwrap();
        assert_eq!(finish(&mut bus), expected);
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
            program_fdc_dmac(&mut bus, command == 0x46, SECTOR_BYTES);
            run_command(&mut bus, &data_command(command, 2, 2, 0xFF));
            assert_eq!(bus.take_drive_activity(), floppy);
            assert!(bus.take_drive_activity().is_idle());
        }
    }

    #[test]
    fn read_id_head_movement_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = ready_bus(disk(2));
        run_command(&mut bus, &[0x4A, 0x00]);
        for command in [&[0x0F, 0x00, 0x05][..], &[0x07, 0x00]] {
            write_fdc_command(&mut bus, command);
            run_until(&mut bus, fdc_signal);
            take_drive_statuses(&mut bus);
        }
        let state = bus.capture_runtime_state().unwrap();
        bus.restore_runtime_state(state).unwrap();
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);

        assert!(bus.take_drive_activity().is_idle());
    }
}
