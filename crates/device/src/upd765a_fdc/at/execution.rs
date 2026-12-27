//! Execution of the seeks and the data commands of the PC/AT floppy controller
//! on its drives.

use super::{AT_DRIVE_COUNT, AtFloppyController, FdcDataRate};
use crate::{
    floppy_drive::{MediaDensity, disk_access::recorded_density},
    upd765a_fdc::{
        FdcCommand, Upd765aFdc,
        sequencer::{
            ControllerDataRate, DRIVE_COUNT, DriveSelect, FORMAT_ID_BYTES, FdcSequencer,
            SequencerAction, SequencerMedium,
        },
    },
};

/// Unit selects of the uPD765A, one bit each.
const ALL_UNITS_MASK: u8 = 0x0F;

/// Request of the uPD765A to the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtFloppyRequest {
    /// Nothing.
    None,
    /// The DMA channel takes a byte from the data register.
    DmaRead,
    /// The DMA channel puts a byte into the data register.
    DmaWrite,
}

impl AtFloppyController {
    /// Returns the drive time of the next due step.
    pub fn next_due(&self) -> Option<u64> {
        self.sequencer.next_due()
    }

    /// Runs the step that is due at `now` and returns the request of the
    /// uPD765A. A byte of a non-DMA transfer waits in the data register. Without
    /// the DOR gate the bus sees no DMA request.
    pub fn advance(&mut self, now: u64) -> AtFloppyRequest {
        let (sequencer, chip, mut medium) = self.chip_with_medium();
        let action = sequencer.advance(now, chip, &mut medium);
        self.release_drive_statuses();
        match action {
            SequencerAction::None | SequencerAction::Interrupt => {}
            SequencerAction::StepPulse => {
                if self.drive_selected() {
                    self.clear_disk_change_on_step(self.selected_drive());
                }
            }
            SequencerAction::TransferByte => {
                self.access.record();
                if !self.chip.state.nd && self.gate_open() {
                    return if self.chip.state.active_command == FdcCommand::ReadData {
                        AtFloppyRequest::DmaRead
                    } else {
                        AtFloppyRequest::DmaWrite
                    };
                }
            }
            SequencerAction::StoreSector {
                track_index,
                slot,
                deleted_mark,
            } => {
                let drive = self.selected_drive();
                let data = self.chip.execution_write_buf().to_vec();
                self.write_sector_at(drive, track_index, slot, &data, deleted_mark);
            }
            SequencerAction::FormatTrack { cylinder, head } => {
                self.format_track_under_head(cylinder, head);
            }
        }
        AtFloppyRequest::None
    }

    /// Takes the byte of a DMA request from the data register.
    pub fn read_dma_byte(&mut self) -> u8 {
        self.chip.read_data()
    }

    /// Puts the byte of a DMA request into the data register. A verify cycle has
    /// no byte. The uPD765A then takes the byte that is still in the data latch,
    /// which is an assumption.
    pub fn write_dma_byte(&mut self, value: Option<u8>) {
        let value = value.unwrap_or(self.chip.state.data_latch);
        self.chip.write_data(value);
    }

    /// Passes the terminal count of the DMA channel to the uPD765A.
    pub fn signal_terminal_count(&mut self) {
        self.chip.signal_terminal_count();
    }

    /// Returns the data rate of the uPD765A on the disk of the selected drive.
    /// The drive reads and writes a disk only at the data rate of its density.
    pub(super) fn controller_data_rate(&self) -> ControllerDataRate {
        let density = match self.rate {
            FdcDataRate::Rate500Kbps => Some(MediaDensity::High),
            FdcDataRate::Rate250Kbps => Some(MediaDensity::Double),
            FdcDataRate::Rate300Kbps | FdcDataRate::Rate1Mbps => None,
        };
        let disk = self.drive(self.selected_drive()).map(recorded_density);
        density
            .filter(|&density| disk.is_none_or(|disk| disk == density))
            .map_or(
                ControllerDataRate::Unmatched(self.rate.bits_per_second()),
                ControllerDataRate::Density,
            )
    }

    /// Returns whether the DOR selects a drive.
    pub(super) fn drive_selected(&self) -> bool {
        let drive = self.selected_drive();
        drive < AT_DRIVE_COUNT && self.motor_on(drive)
    }

    /// Returns the sequencer and the uPD765A with the medium of the selected
    /// drive.
    fn chip_with_medium(&mut self) -> (&mut FdcSequencer, &mut Upd765aFdc, SequencerMedium<'_>) {
        let drive = self.selected_drive();
        let selected = self.drive_selected();
        let data_rate = self.controller_data_rate();
        let image = self
            .disks
            .get(drive)
            .and_then(Option::as_ref)
            .filter(|_| self.presence.present(drive))
            .map(|mounted| mounted.image());
        let medium = SequencerMedium {
            image,
            drives: &mut self.floppy_drives,
            drive_select: DriveSelect::Register { drive, selected },
            data_rate,
            access_mode: None,
        };
        (&mut self.sequencer, &mut self.chip, medium)
    }

    /// Lets a running command follow the selected drive, its spindle, its disk
    /// and the data rate at `now`.
    pub(super) fn follow_drives(&mut self, now: u64) {
        let (sequencer, chip, mut medium) = self.chip_with_medium();
        sequencer.follow_spindle(now, chip, &mut medium);
    }

    /// Powers the motors of the drives on or off at `now` as the DOR selects.
    pub(super) fn update_motors(&mut self, now: u64) {
        for drive in 0..AT_DRIVE_COUNT {
            if self.motor_on(drive) {
                self.floppy_drives[drive].start_motor(now);
            } else {
                self.floppy_drives[drive].stop_motor(now);
            }
        }
    }

    /// Passes the Track 0 and the write protect signal of the selected drive at
    /// `now` to every unit select of the uPD765A.
    pub(super) fn update_drive_signals(&mut self, now: u64) {
        let drive = self.selected_drive();
        let selected = self.drive_selected();
        let at_track_zero = selected && self.floppy_drives[drive].at_track_zero(now);
        for unit in 0..DRIVE_COUNT {
            self.chip.set_track_zero_line(unit, at_track_zero);
        }
        let write_protected = selected && self.gives_write_protect_signal(drive);
        self.chip
            .set_drive_write_protected_mask(if write_protected { ALL_UNITS_MASK } else { 0 });
    }

    /// Formats the track under the head of the selected drive with the sector
    /// IDs that the uPD765A received.
    fn format_track_under_head(&mut self, cylinder: u8, head: u8) {
        let drive = self.selected_drive();
        let drive_pitch = self.floppy_drives[drive].model().track_pitch;
        let data_size_code = self.chip.state.n;
        let fill_byte = self.chip.state.dtl;
        let mfm = self.chip.state.mf;
        let identifiers: Vec<(u8, u8, u8, u8)> = self
            .chip
            .execution_write_buf()
            .as_chunks::<FORMAT_ID_BYTES>()
            .0
            .iter()
            .map(|&[cylinder, head, record, size_code]| (cylinder, head, record, size_code))
            .collect();
        if let Some(mounted) = self.reachable_mut(drive) {
            mounted.format_track_under_head(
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
}

#[cfg(test)]
mod tests {
    use common::MediaBacking;

    use super::*;
    use crate::{
        floppy::{FloppyImage, mounted_from_backing},
        upd765a_fdc::{ST0_EQUIPMENT_CHECK, ST0_SEEK_END, at::AtFloppyControllerState},
    };

    /// Drive time at which a drive gives its signals after a motor start at 0.
    const DRIVE_RUNNING: u64 = 1_000_000_000;

    /// Signal hold of the drives after a motor start in nanoseconds.
    const SIGNAL_HOLD: u64 = 484_200_000;

    /// DOR value with both motors on, the gate open and drive 0 selected.
    const DOR_BOTH_MOTORS: u8 = 0x3C;

    /// SPECIFY parameters with SRT = Dh, HUT = Fh, HLT = 1 and the DMA mode.
    const SPECIFY_DMA: [u8; 3] = [0x03, 0xDF, 0x02];

    /// SPECIFY parameters with SRT = Dh, HUT = Fh, HLT = 1 and the non-DMA mode.
    const SPECIFY_NON_DMA: [u8; 3] = [0x03, 0xDF, 0x03];

    /// Image size, rate select, sectors per track and size code of each format.
    const FORMATS: [(usize, u8, u8, u8); 5] = [
        (368_640, 2, 9, 2),
        (737_280, 2, 9, 2),
        (1_228_800, 0, 15, 2),
        (1_261_568, 0, 8, 3),
        (1_474_560, 0, 18, 2),
    ];

    /// Returns a disk whose sectors hold their linear number plus `seed`.
    fn numbered_disk(size: usize, size_code: u8, seed: u8) -> FloppyImage {
        let sector_bytes = 128 << size_code;
        let bytes: Vec<u8> = (0..size)
            .map(|offset| (offset / sector_bytes) as u8 ^ seed)
            .collect();
        FloppyImage::from_img_bytes(&bytes).expect("the image has a known size")
    }

    /// Returns a controller with disks in its drives, whose motors run since
    /// time 0, after SPECIFY.
    fn running_controller(
        disks: impl IntoIterator<Item = FloppyImage>,
        specify: [u8; 3],
    ) -> AtFloppyController {
        let mut fdc = AtFloppyController::new();
        for (drive, image) in disks.into_iter().enumerate() {
            let edges =
                fdc.insert_mounted(drive, mounted_from_backing(image, MediaBacking::Ram), 0, 0);
            fdc.follow_presence_edges(edges, 0);
        }
        fdc.write_dor(DOR_BOTH_MOTORS, 0);
        fdc.finish_reset_polling();
        write_command(&mut fdc, &specify, 0);
        fdc
    }

    /// Writes the bytes of a command to the data register at `now`.
    fn write_command(fdc: &mut AtFloppyController, command: &[u8], now: u64) {
        for &byte in command {
            fdc.write_data(byte, now);
        }
    }

    /// Transfer of a command up to its result phase.
    struct Transfer {
        /// Bytes of a read.
        bytes: Vec<u8>,
        /// Result bytes.
        result: [u8; 7],
        /// Time of the result phase.
        end: u64,
    }

    /// Runs a command up to its result phase. The host serves `count` bytes and
    /// gives the terminal count with the last one. It writes the bytes of
    /// `source` in turn. It serves no byte past them.
    fn run_transfer(fdc: &mut AtFloppyController, source: &[u8], count: usize) -> Transfer {
        let mut bytes = Vec::new();
        let mut served = 0;
        while let Some(now) = fdc.next_due() {
            let request = fdc.advance(now);
            let waiting = request != AtFloppyRequest::None || fdc.chip.pio_byte_ready();
            if waiting && served < count {
                if fdc.chip.state.exec_reading {
                    bytes.push(fdc.read_data());
                } else {
                    fdc.write_data(source[served % source.len()], now);
                }
                served += 1;
                if served == count {
                    fdc.signal_terminal_count();
                }
            } else if fdc.interrupt_requested() && !waiting {
                return Transfer {
                    bytes,
                    result: std::array::from_fn(|_| fdc.read_data()),
                    end: now,
                };
            }
        }
        panic!("the command did not end");
    }

    /// Runs the due steps up to an interrupt and returns its time.
    fn run_to_interrupt(fdc: &mut AtFloppyController) -> u64 {
        while let Some(now) = fdc.next_due() {
            fdc.advance(now);
            if fdc.interrupt_requested() {
                return now;
            }
        }
        panic!("the controller stopped without an interrupt");
    }

    /// Seeks a unit from `now`, takes the status and returns the end of the seek.
    fn seek(fdc: &mut AtFloppyController, unit: u8, cylinder: u8, now: u64) -> u64 {
        write_command(fdc, &[0x0F, unit, cylinder], now);
        let end = run_to_interrupt(fdc);
        fdc.write_data(0x08, end);
        assert_eq!(
            (fdc.read_data(), fdc.read_data()),
            (ST0_SEEK_END | unit, cylinder)
        );
        end
    }

    #[test]
    fn dsr_and_ccr_select_the_data_rate() {
        let rates = [
            FdcDataRate::Rate500Kbps,
            FdcDataRate::Rate300Kbps,
            FdcDataRate::Rate250Kbps,
            FdcDataRate::Rate1Mbps,
        ];
        let mut fdc = AtFloppyController::new();
        for (select, rate) in (0u8..).zip(rates) {
            fdc.write_ccr(select, 0);
            assert_eq!(fdc.rate, rate);
            fdc.write_ccr(!select, 0);
            fdc.write_dsr(select, 0);
            assert_eq!(fdc.rate, rate);
        }
    }

    #[test]
    fn each_format_reads_and_writes_only_at_its_data_rate() {
        for (size, right_rate, sectors, size_code) in FORMATS {
            let sector_bytes = 128usize << size_code;
            for specify in [SPECIFY_DMA, SPECIFY_NON_DMA] {
                let mut fdc = running_controller([numbered_disk(size, size_code, 0)], specify);
                fdc.write_ccr(right_rate, 0);
                let mut now = seek(&mut fdc, 0, 3, DRIVE_RUNNING);
                for rate in [right_rate, 0, 1, 2, 3] {
                    fdc.write_ccr(rate, now);
                    for opcode in [0x46, 0x45] {
                        let command = [opcode, 0x04, 3, 1, 2, size_code, sectors, 0x1B, 0xFF];
                        write_command(&mut fdc, &command, now);
                        let data = [0x5A];
                        let transfer = run_transfer(&mut fdc, &data, sector_bytes);
                        now = transfer.end;
                        let name = format!("{size} rate {rate} command {opcode:02X}h");
                        if rate != right_rate {
                            assert!(transfer.bytes.is_empty(), "{name}");
                            assert_eq!(transfer.result[..3], [0x44, 0x01, 0x00], "{name}");
                            continue;
                        }
                        assert_eq!(transfer.result[..3], [0x04, 0, 0], "{name}");
                        assert_eq!(transfer.result[3..], [3, 1, 3, size_code], "{name}");
                    }
                }
                let track_index = 3 * 2 + 1;
                let number = track_index * usize::from(sectors) + 1;
                let image = fdc.drive(0).unwrap();
                let written = image.sector_at_index(track_index, 1).unwrap();
                let next = image.sector_at_index(track_index, 2).unwrap();
                assert!(written.data.iter().all(|&byte| byte == 0x5A), "{size}");
                assert!(next.data.iter().all(|&byte| byte == number as u8 + 1));
            }
        }
    }

    /// The 1.84 MB format mixes sectors of 512 to 8192 bytes on a track.
    #[test]
    fn each_sector_of_a_track_with_mixed_sizes_reads_only_at_500_kbit_per_second() {
        const IMAGE_BYTES: usize = 1_884_160;
        let bytes: Vec<u8> = (0..IMAGE_BYTES)
            .map(|offset| (offset / 512) as u8)
            .collect();
        let image = FloppyImage::from_ibm_xdf_bytes(&bytes).expect("the image has a known size");
        let mut fdc = running_controller([image.clone()], SPECIFY_DMA);
        for cylinder in [0u8, 1] {
            let mut now = seek(
                &mut fdc,
                0,
                cylinder,
                DRIVE_RUNNING * (u64::from(cylinder) + 1),
            );
            for head in [0u8, 1] {
                let track_index = usize::from(cylinder * 2 + head);
                for slot in 0..image.sector_count(track_index) {
                    let sector = image.sector_at_index(track_index, slot).unwrap();
                    let (record, size_code) = (sector.record, sector.size_code);
                    for rate in 0..4 {
                        fdc.write_ccr(rate, now);
                        write_command(
                            &mut fdc,
                            &[
                                0x46,
                                head << 2,
                                cylinder,
                                head,
                                record,
                                size_code,
                                record,
                                1,
                                0xFF,
                            ],
                            now,
                        );
                        let transfer = run_transfer(&mut fdc, &[], sector.data.len());
                        now = transfer.end;
                        let name = format!("track {track_index} slot {slot} rate {rate}");
                        if rate == 0 {
                            assert_eq!(transfer.result[..3], [head << 2, 0, 0], "{name}");
                            assert!(transfer.bytes == sector.data, "{name}");
                        } else {
                            assert_eq!(transfer.result[..3], [0x40 | head << 2, 1, 0], "{name}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn format_track_replaces_the_track_only_at_the_right_rate() {
        for (size, right_rate, sectors, size_code) in FORMATS {
            for specify in [SPECIFY_DMA, SPECIFY_NON_DMA] {
                for rate in 0..4 {
                    let mut fdc = running_controller([numbered_disk(size, size_code, 1)], specify);
                    fdc.write_ccr(rate, 0);
                    let now = seek(&mut fdc, 0, 7, DRIVE_RUNNING);
                    write_command(&mut fdc, &[0x4D, 0, size_code, sectors, 0x1B, 0xF6], now);
                    let identifiers: Vec<u8> = (1..=sectors)
                        .flat_map(|record| [7, 0, record, size_code])
                        .collect();
                    let transfer = run_transfer(&mut fdc, &identifiers, identifiers.len());
                    assert_eq!(transfer.result[..3], [0, 0, 0], "{size} rate {rate}");
                    let image = fdc.drive(0).unwrap();
                    let filled = image
                        .sector_at_index(14, 0)
                        .is_some_and(|sector| sector.data.iter().all(|&byte| byte == 0xF6));
                    assert_eq!(filled, rate == right_rate, "{size} rate {rate}");
                    assert_eq!(image.sector_count(14), usize::from(sectors));
                }
            }
        }
    }

    #[test]
    fn read_id_and_scan_run_in_both_transfer_modes() {
        for specify in [SPECIFY_DMA, SPECIFY_NON_DMA] {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0x40)], specify);
            fdc.write_ccr(0, 0);
            write_command(&mut fdc, &[0x4A, 0x00], DRIVE_RUNNING);
            let read_id = run_transfer(&mut fdc, &[], 0);
            assert_eq!(read_id.result[..5], [0, 0, 0, 0, 0]);
            assert!((1..=18).contains(&read_id.result[5]));
            assert_eq!(read_id.result[6], 2);

            write_command(&mut fdc, &[0x51, 0, 0, 0, 3, 2, 18, 0x1B, 1], read_id.end);
            let scan = run_transfer(&mut fdc, &[0x42], 512);
            assert_eq!(scan.result, [0, 0, 0x08, 0, 0, 3, 2]);

            write_command(&mut fdc, &[0x42, 0, 0, 0, 1, 2, 2, 0x1B, 0xFF], scan.end);
            let diagnostic = run_transfer(&mut fdc, &[], 1024);
            assert_eq!(diagnostic.result[..3], [0, 0, 0]);
            assert_eq!((diagnostic.bytes[0], diagnostic.bytes[512]), (0x40, 0x41));

            write_command(
                &mut fdc,
                &[0x49, 0, 0, 0, 5, 2, 18, 0x1B, 0xFF],
                diagnostic.end,
            );
            let deleted = run_transfer(&mut fdc, &[0x77], 512);
            assert_eq!(deleted.result[..3], [0, 0, 0]);
            write_command(
                &mut fdc,
                &[0x4C, 0, 0, 0, 5, 2, 18, 0x1B, 0xFF],
                deleted.end,
            );
            let read = run_transfer(&mut fdc, &[], 512);
            assert_eq!(read.result[..3], [0, 0, 0]);
            assert_eq!(read.bytes, [0x77; 512]);
        }
    }

    /// The steps take three units of SRT = Dh: 3 ms at 500 kbit/s.
    #[test]
    fn step_rate_follows_the_data_rate() {
        for (rate, step) in [
            (0, 3_000_000u64),
            (1, 5_000_000),
            (2, 6_000_000),
            (3, 1_500_000),
        ] {
            let mut fdc = running_controller([], SPECIFY_DMA);
            fdc.write_ccr(rate, 0);
            let short = seek(&mut fdc, 0, 10, DRIVE_RUNNING) - DRIVE_RUNNING;
            let start = 2 * DRIVE_RUNNING;
            let long = seek(&mut fdc, 0, 50, start) - start;
            let measured = (long - short) / 30;
            assert!(
                measured.abs_diff(step) < step / 20,
                "rate {rate}: {measured} ns"
            );
        }
    }

    #[test]
    fn two_drives_with_different_formats_share_the_controller() {
        let disks = [
            numbered_disk(1_228_800, 2, 0),
            numbered_disk(368_640, 2, 0x80),
        ];
        let mut fdc = running_controller(disks, SPECIFY_DMA);
        let mut now = DRIVE_RUNNING;
        for (drive, rate, sectors, expected) in
            [(0u8, 0, 15u8, 30), (1, 2, 9, 0x92), (0, 0, 15, 30)]
        {
            fdc.write_dor(DOR_BOTH_MOTORS | drive, now);
            fdc.write_ccr(rate, now);
            now = seek(&mut fdc, drive, 1, now);
            write_command(
                &mut fdc,
                &[0x46, drive, 1, 0, 1, 2, sectors, 0x1B, 0xFF],
                now,
            );
            let transfer = run_transfer(&mut fdc, &[], 512);
            now = transfer.end;
            assert_eq!(transfer.result[..3], [drive, 0, 0]);
            assert_eq!(transfer.bytes, [expected; 512]);
        }
    }

    /// The unit bits of the command only name the status.
    #[test]
    fn register_selects_the_drive_of_a_data_command() {
        let disks = [
            numbered_disk(1_474_560, 2, 0),
            numbered_disk(1_474_560, 2, 0x80),
        ];
        let mut fdc = running_controller(disks, SPECIFY_DMA);
        fdc.write_ccr(0, 0);
        fdc.write_dor(DOR_BOTH_MOTORS | 1, 0);
        write_command(
            &mut fdc,
            &[0x46, 2, 0, 0, 1, 2, 18, 0x1B, 0xFF],
            DRIVE_RUNNING,
        );
        let transfer = run_transfer(&mut fdc, &[], 512);
        assert_eq!(transfer.result[..3], [2, 0, 0]);
        assert_eq!(transfer.bytes, [0x80; 512]);
    }

    #[test]
    fn step_pulses_clear_the_latch_of_the_selected_drive() {
        let disks = [
            numbered_disk(1_474_560, 2, 0),
            numbered_disk(1_474_560, 2, 0),
        ];
        let mut fdc = running_controller(disks, SPECIFY_DMA);
        // Head on track 0: RECALIBRATE sends no pulse.
        write_command(&mut fdc, &[0x07, 0], DRIVE_RUNNING);
        let now = run_to_interrupt(&mut fdc);
        fdc.write_data(0x08, now);
        assert_eq!(fdc.read_data(), ST0_SEEK_END);
        fdc.read_data();
        assert_eq!(fdc.read_dir(), 0xFF);

        write_command(&mut fdc, &[0x0F, 0, 1], now);
        while fdc.floppy_drives()[0].resting_cylinder() == 0 {
            assert_eq!(fdc.read_dir(), 0xFF, "the latch is set up to the pulse");
            fdc.advance(fdc.next_due().unwrap());
        }
        assert_eq!(fdc.read_dir(), 0x7F, "the pulse clears the latch");
        assert!(fdc.disk_changed(1));
        run_to_interrupt(&mut fdc);

        fdc.take_drive(0);
        fdc.write_data(0x08, now);
        fdc.read_data();
        fdc.read_data();
        seek(&mut fdc, 0, 3, 2 * DRIVE_RUNNING);
        assert_eq!(fdc.read_dir(), 0xFF, "an empty drive keeps the latch");
    }

    #[test]
    fn seek_without_a_selected_drive_moves_no_head() {
        // The motor of drive 1 is off, and the select 2 has no drive.
        for dor in [0x1D, 0xFE] {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
            fdc.write_dor(dor, 0);
            let now = seek(&mut fdc, 1, 4, DRIVE_RUNNING);
            write_command(&mut fdc, &[0x07, 1], now);
            let end = run_to_interrupt(&mut fdc);
            fdc.write_data(0x08, end);
            assert_eq!(
                fdc.read_data(),
                0x40 | ST0_SEEK_END | ST0_EQUIPMENT_CHECK | 1
            );
            assert!(
                fdc.floppy_drives()
                    .iter()
                    .all(|drive| drive.resting_cylinder() == 0)
            );
        }
    }

    #[test]
    fn seeks_of_both_drives_end_one_after_the_other() {
        let mut fdc = running_controller([], SPECIFY_DMA);
        write_command(&mut fdc, &[0x0F, 0, 4], DRIVE_RUNNING);
        // The first drive finishes its steps before the select changes.
        let first = run_to_interrupt(&mut fdc);
        fdc.write_dor(DOR_BOTH_MOTORS | 1, first);
        write_command(&mut fdc, &[0x0F, 1, 9], first);
        fdc.write_data(0x08, first);
        assert_eq!((fdc.read_data(), fdc.read_data()), (ST0_SEEK_END, 4));
        assert!(!fdc.interrupt_requested());
        let second = run_to_interrupt(&mut fdc);
        fdc.write_data(0x08, second);
        assert_eq!((fdc.read_data(), fdc.read_data()), (ST0_SEEK_END | 1, 9));
        let cylinders = fdc
            .floppy_drives()
            .each_ref()
            .map(|drive| drive.resting_cylinder());
        assert_eq!(cylinders, [4, 9, 0, 0]);
    }

    /// The Seek End waits for the last byte of the command and raises one
    /// interrupt.
    #[test]
    fn a_seek_that_ends_between_the_bytes_of_a_command_raises_one_interrupt() {
        for command in [&SPECIFY_DMA[..], &[0x0F, 1, 6]] {
            let mut fdc = running_controller([], SPECIFY_DMA);
            write_command(&mut fdc, &[0x0F, 0, 4], DRIVE_RUNNING);
            let (&last, first) = command.split_last().unwrap();
            write_command(&mut fdc, first, DRIVE_RUNNING);
            let mut now = DRIVE_RUNNING;
            while let Some(due) = fdc.next_due() {
                now = due;
                fdc.advance(now);
                assert!(!fdc.interrupt_requested(), "{command:X?}");
            }
            fdc.write_data(last, now);
            assert!(fdc.interrupt_requested(), "{command:X?}");
            fdc.write_data(0x08, now);
            assert_eq!((fdc.read_data(), fdc.read_data()), (ST0_SEEK_END, 4));
            assert!(!fdc.interrupt_requested(), "{command:X?}");
            if command.len() == 3 && command[0] == 0x0F {
                now = run_to_interrupt(&mut fdc);
                fdc.write_data(0x08, now);
                assert_eq!((fdc.read_data(), fdc.read_data()), (ST0_SEEK_END | 1, 6));
            }
            fdc.write_data(0x08, now);
            assert_eq!(fdc.read_data(), 0x80, "{command:X?}");
        }
    }

    #[test]
    fn cleared_motor_bit_ends_a_transfer_in_progress() {
        for (opcode, expected) in [
            (0x46, [0x40, 0x20, 0x20]),
            (0x45, [0x40 | ST0_EQUIPMENT_CHECK, 0, 0]),
        ] {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
            fdc.write_ccr(0, 0);
            let command = [opcode, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF];
            write_command(&mut fdc, &command, DRIVE_RUNNING);
            let mut now = DRIVE_RUNNING;
            for _ in 0..100 {
                let request = loop {
                    now = fdc.next_due().unwrap();
                    match fdc.advance(now) {
                        AtFloppyRequest::None => {}
                        request => break request,
                    }
                };
                if request == AtFloppyRequest::DmaRead {
                    fdc.read_dma_byte();
                } else {
                    fdc.write_dma_byte(Some(0));
                }
            }
            fdc.write_dor(DOR_BOTH_MOTORS & !0x10, now);
            let transfer = run_transfer(&mut fdc, &[0], usize::MAX);
            assert_eq!(transfer.result[..3], expected, "{opcode:02X}h");
            assert!(transfer.bytes.is_empty());
        }
    }

    /// The drive gives no index and no data before the end of its signal hold.
    #[test]
    fn read_after_a_motor_start_waits_for_the_signals_of_the_drive() {
        let mut fdc = running_controller([numbered_disk(1_474_560, 2, 7)], SPECIFY_DMA);
        fdc.write_ccr(0, 0);
        write_command(&mut fdc, &[0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF], 10_000_000);
        let transfer = run_transfer(&mut fdc, &[], 512);
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert!(transfer.end > SIGNAL_HOLD);
        assert!(transfer.end < SIGNAL_HOLD + 500_000_000);
    }

    /// Starts a READ DATA of the first track at `now` and serves `count` bytes.
    fn start_read(fdc: &mut AtFloppyController, count: usize) -> u64 {
        fdc.write_ccr(0, 0);
        write_command(fdc, &[0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF], DRIVE_RUNNING);
        let mut now = DRIVE_RUNNING;
        let mut served = 0;
        while served < count {
            now = fdc.next_due().unwrap();
            if fdc.advance(now) == AtFloppyRequest::DmaRead {
                fdc.read_dma_byte();
                served += 1;
            }
        }
        now
    }

    #[test]
    fn closed_gate_ends_a_dma_transfer_with_overrun() {
        let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
        let now = start_read(&mut fdc, 100);
        fdc.write_dor(DOR_BOTH_MOTORS & !0x08, now);
        while let Some(now) = fdc.next_due() {
            assert_eq!(fdc.advance(now), AtFloppyRequest::None);
            assert!(!fdc.interrupt_requested());
        }
        fdc.write_dor(DOR_BOTH_MOTORS, now + DRIVE_RUNNING);
        assert!(fdc.interrupt_requested(), "the open gate shows INT");
        let result: [u8; 7] = std::array::from_fn(|_| fdc.read_data());
        assert_eq!(result[..3], [0x40, 0x10, 0]);
    }

    #[test]
    fn missing_dma_service_and_missing_host_end_with_overrun() {
        for specify in [SPECIFY_DMA, SPECIFY_NON_DMA] {
            for (opcode, source) in [(0x46, &[][..]), (0x45, &[0u8][..])] {
                let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], specify);
                fdc.write_ccr(0, 0);
                write_command(
                    &mut fdc,
                    &[opcode, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF],
                    DRIVE_RUNNING,
                );
                let mut served = 0;
                while fdc.chip.state.phase != crate::upd765a_fdc::FdcPhase::Result {
                    let now = fdc.next_due().unwrap();
                    let request = fdc.advance(now);
                    let waiting = request != AtFloppyRequest::None || fdc.chip.pio_byte_ready();
                    if waiting && served < 10 {
                        served += 1;
                        if source.is_empty() {
                            fdc.read_data();
                        } else {
                            fdc.write_data(source[0], now);
                        }
                    }
                }
                let result: [u8; 7] = std::array::from_fn(|_| fdc.read_data());
                assert_eq!(result[..3], [0x40, 0x10, 0], "{opcode:02X}h {specify:X?}");
            }
        }
    }

    #[test]
    fn reset_during_a_transfer_ends_it_without_a_result() {
        for soft_reset in [false, true] {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
            let now = start_read(&mut fdc, 100);
            if soft_reset {
                fdc.write_dsr(0x80, now);
            } else {
                fdc.write_dor(DOR_BOTH_MOTORS & !0x04, now);
                assert_eq!(fdc.next_due(), None);
                fdc.write_dor(DOR_BOTH_MOTORS, now);
            }
            let end = run_to_interrupt(&mut fdc);
            fdc.write_data(0x08, end);
            assert_eq!(fdc.read_data(), 0xC0);
        }
    }

    #[test]
    fn running_search_follows_the_motor_the_disk_and_the_rate() {
        /// Change of the drive during a search and the change that ends it.
        type Change = fn(&mut AtFloppyController, u64);
        let stop: Change = |fdc, now| fdc.write_dor(DOR_BOTH_MOTORS & !0x10, now);
        let start: Change = |fdc, now| fdc.write_dor(DOR_BOTH_MOTORS, now);
        let eject: Change = |fdc, now| {
            let (_, edges) = fdc.take_drive(0);
            fdc.follow_presence_edges(edges, now);
        };
        let insert: Change = |fdc, now| {
            let edges = fdc.insert_mounted(
                0,
                mounted_from_backing(numbered_disk(1_474_560, 2, 0), MediaBacking::Ram),
                0,
                0,
            );
            fdc.follow_presence_edges(edges, now);
        };
        for (interrupted, continued) in [(stop, start), (eject, insert)] {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
            fdc.write_ccr(0, 0);
            write_command(
                &mut fdc,
                &[0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF],
                DRIVE_RUNNING,
            );
            interrupted(&mut fdc, DRIVE_RUNNING + 1_000_000);
            while let Some(now) = fdc.next_due() {
                assert_eq!(fdc.advance(now), AtFloppyRequest::None);
            }
            assert!(!fdc.interrupt_requested(), "the command waits");
            continued(&mut fdc, 3 * DRIVE_RUNNING);
            let transfer = run_transfer(&mut fdc, &[], 512);
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            assert!(transfer.end > 3 * DRIVE_RUNNING);
        }

        let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
        fdc.write_ccr(2, 0);
        write_command(
            &mut fdc,
            &[0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF],
            DRIVE_RUNNING,
        );
        fdc.write_ccr(0, DRIVE_RUNNING + 5_000_000);
        let transfer = run_transfer(&mut fdc, &[], 512);
        assert_eq!(transfer.result[..3], [0, 0, 0]);
    }

    #[test]
    fn eject_during_a_data_field_ends_the_read() {
        let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
        let now = start_read(&mut fdc, 100);
        let (_, edges) = fdc.take_drive(0);
        fdc.follow_presence_edges(edges, now);
        let transfer = run_transfer(&mut fdc, &[], usize::MAX);
        assert_eq!(transfer.result[..3], [0x40, 0x20, 0x20]);
    }

    #[test]
    fn command_on_an_empty_drive_waits_for_a_disk() {
        let mut fdc = running_controller([], SPECIFY_DMA);
        fdc.write_ccr(0, 0);
        write_command(&mut fdc, &[0x4A, 0], DRIVE_RUNNING);
        while let Some(now) = fdc.next_due() {
            fdc.advance(now);
        }
        assert!(!fdc.interrupt_requested());
        let edges = fdc.insert_mounted(
            0,
            mounted_from_backing(numbered_disk(1_474_560, 2, 0), MediaBacking::Ram),
            0,
            0,
        );
        fdc.follow_presence_edges(edges, 3 * DRIVE_RUNNING);
        assert_eq!(run_transfer(&mut fdc, &[], 0).result[..3], [0, 0, 0]);
    }

    #[test]
    fn sense_drive_status_reports_a_mount_that_takes_no_writes() {
        for (backing, status) in [(MediaBacking::Ram, 0x38), (MediaBacking::ReadOnly, 0x78)] {
            let mut fdc = running_controller([], SPECIFY_DMA);
            fdc.insert_mounted(
                0,
                mounted_from_backing(numbered_disk(1_474_560, 2, 0), backing),
                0,
                0,
            );
            write_command(&mut fdc, &[0x04, 0], DRIVE_RUNNING);
            assert_eq!(fdc.read_data(), status);
        }
    }

    #[test]
    fn write_to_a_protected_disk_ends_with_not_writable() {
        for opcode in [0x45, 0x49, 0x4D] {
            let mut image = numbered_disk(1_474_560, 2, 0);
            image.write_protected = true;
            let mut fdc = running_controller([image], SPECIFY_DMA);
            fdc.write_ccr(0, 0);
            let command: &[u8] = if opcode == 0x4D {
                &[0x4D, 0, 2, 18, 0x1B, 0xF6]
            } else {
                &[opcode, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF]
            };
            write_command(&mut fdc, command, DRIVE_RUNNING);
            let transfer = run_transfer(&mut fdc, &[0], 512);
            assert_eq!(transfer.result[..2], [0x40, 0x02], "{opcode:02X}h");
        }
    }

    /// Serves up to 2000 due steps like a DMA channel. Returns the time, the byte
    /// and the signals of each step.
    fn record_steps(fdc: &mut AtFloppyController) -> Vec<(u64, Option<u8>, bool, u8, u8)> {
        let mut steps = Vec::new();
        while let Some(now) = fdc.next_due().filter(|_| steps.len() < 2_000) {
            let request = fdc.advance(now);
            let byte = (request == AtFloppyRequest::DmaRead).then(|| fdc.read_dma_byte());
            steps.push((
                now,
                byte,
                fdc.interrupt_requested(),
                fdc.read_main_status(now),
                fdc.read_dir(),
            ));
        }
        steps
    }

    #[test]
    fn restored_state_continues_exactly() {
        /// Commands of a transfer, a search, a seek and a reset polling with the
        /// number of due steps that run before the capture.
        const CASES: [(&[u8], usize); 4] = [
            (&[0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF], 200),
            (&[0x46, 0, 0, 0, 9, 2, 18, 0x1B, 0xFF], 2),
            (&[0x0F, 0, 20], 5),
            (&[], 0),
        ];
        for (command, steps) in CASES {
            let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
            fdc.write_ccr(0, 0);
            if command.is_empty() {
                fdc.write_dsr(0x80, DRIVE_RUNNING);
            }
            write_command(&mut fdc, command, DRIVE_RUNNING);
            for _ in 0..steps {
                let now = fdc.next_due().unwrap();
                if fdc.advance(now) == AtFloppyRequest::DmaRead {
                    fdc.read_dma_byte();
                }
            }
            let state = fdc.capture_mounted_state().unwrap();
            let encoded = save_state::encode_runtime_state(&state);
            let recorded = record_steps(&mut fdc);
            assert!(!recorded.is_empty(), "{command:X?}");
            let state: AtFloppyControllerState =
                save_state::decode_runtime_state(&encoded, 1 << 20).expect("the state decodes");
            fdc.restore_mounted_state(state).unwrap();
            assert!(record_steps(&mut fdc) == recorded, "{command:X?}");
        }
    }

    #[test]
    fn invalid_sequencer_and_drive_states_are_rejected() {
        let mut fdc = running_controller([numbered_disk(1_474_560, 2, 0)], SPECIFY_DMA);
        let state = fdc.capture_mounted_state().unwrap();
        let mut invalid = state.clone();
        invalid.sequencer.search_drive = DRIVE_COUNT;
        assert!(fdc.restore_mounted_state(invalid).is_err());
        assert!(fdc.restore_mounted_state(state).is_ok());
    }
}
