//! Built-in (non-intelligent) uPD765A FDC, driven by the main CPU.
//!
//! The PC-6601 wires a uPD765A straight to the main Z80. The CPU can move bytes
//! through the data register (port 0xDD), while the ROM also uses the controller
//! in DMA mode and waits for the command to retire. This layer resolves sectors
//! against the mounted image, paces bytes at the data rate via
//! [`Event60::FdcDrqByte`], and finalizes commands. The FDC interrupt line is
//! polled through port 0xB2 rather than delivered to the vectored controller.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::d88::SectorDefect,
    upd765a_fdc::{
        FdcAction, FdcCommand, FdcPhase, ST0_NOT_READY, ST1_MISSING_ADDRESS_MARK, ST1_NOT_WRITABLE,
        ST2_CONTROL_MARK, SectorCommand, SectorOutcome, sector_outcome,
    },
};

use super::{FDC_FORCED_READY, OPEN_BUS, Pc6000Bus};
use crate::scheduler::Event60;

/// Delay (main-clock units) before a seek/recalibrate raises its completion
/// interrupt, modelling the head-settle latency the disk BIOS expects before it
/// issues Sense Interrupt Status.
const SEEK_INTERRUPT_DELAY_CYCLES: u64 = 2000;

/// Outcome of loading the sector named by the current command.
enum ReadLoad {
    /// A sector was loaded into the FIFO and is ready to drain.
    Loaded,
    /// No matching sector exists; the caller reports a missing address mark.
    Missing,
    /// SK skipped past EOT, so the command has already completed.
    Done,
}

save_state::runtime_state! {
/// Read-path bookkeeping for deleted-mark / CRC handling and READ TRACK.
#[derive(Clone, Default)]
pub(crate) struct FdcReadState {
    /// Termination status computed for the sector currently draining.
    end: SectorOutcome,
    /// Next physical sector index for a READ TRACK transfer.
    phys_index: usize,
    /// Sectors still to transfer for a READ TRACK.
    phys_remaining: usize,
    /// ST1 bits accumulated across a READ TRACK.
    track_st1: u8,
    /// ST2 bits accumulated across a READ TRACK.
    track_st2: u8,
    /// Sector bytes currently being transferred by the built-in DMA path.
    dma_data: Vec<u8>,
    /// Next byte index to transfer at the FDC data rate.
    dma_transfer_index: usize,
    /// Completed DMA pages exposed through ports 0xD0..0xDE.
    dma_pages: Vec<Vec<u8>>,
    /// Next byte exposed from each completed DMA page.
    dma_read_indices: Vec<usize>,
}}

impl FdcReadState {
    pub(crate) fn validate_runtime_state(&self) -> Result<(), save_state::StateValidationError> {
        if self.dma_transfer_index > self.dma_data.len()
            || self.dma_pages.len() != self.dma_read_indices.len()
            || self
                .dma_pages
                .iter()
                .zip(&self.dma_read_indices)
                .any(|(page, index)| *index > page.len())
        {
            return Err(save_state::StateValidationError::new(
                "PC-6000 FDC read progress is invalid",
            ));
        }
        Ok(())
    }
}

impl<T: TraceSink> Pc6000Bus<T> {
    /// Reads a built-in FDC port (0xB2 status, 0xD0 DMA, 0xD4 motor,
    /// 0xDC MSR, 0xDD data).
    /// Only the internal interface is implemented; the external intelligent unit
    /// reports absent so the BIOS falls back to the built-in drive.
    pub(super) fn fdc_read(&mut self, port: u16) -> u8 {
        match port & 0xFF {
            // FDC interrupt-request line: set during the result phase, after a
            // seek/recalibrate, or while a non-DMA data byte is due.
            0xB2 => u8::from(
                self.fdc.state.interrupt_pending
                    || (self.fdc.state.nd && self.fdc.pio_byte_ready()),
            ),
            _ if self.fdc_external_selected => OPEN_BUS,
            // Motor status line (active low); the reference returns zero.
            0xD4 => 0x00,
            0xDC => self.fdc.read_status(),
            0xDD => self.read_fdc_data(),
            0xD0..=0xDE => self.read_fdc_dma_data(port),
            _ => OPEN_BUS,
        }
    }

    /// Writes a built-in FDC port (0xB1 interface select, 0xD6 motor, 0xDD data).
    pub(super) fn fdc_write(&mut self, port: u16, value: u8) {
        match port & 0xFF {
            0xB1 => self.fdc_external_selected = value & 0x04 != 0,
            _ if self.fdc_external_selected => {}
            // Motor control (active low): the built-in drive forces ready while
            // driven so empty-drive reads fail on a missing address mark.
            0xD6 => {
                self.fdc_motor_on = value & 0x01 == 0;
                if self.fdc_motor_on {
                    self.fdc.state.control |= FDC_FORCED_READY;
                } else {
                    self.fdc.state.control &= !FDC_FORCED_READY;
                }
            }
            0xDD => self.write_fdc_data(value),
            _ => {}
        }
    }

    /// Reads an FDC data byte (port 0xDD), then advances the PIO read sequence.
    fn read_fdc_data(&mut self) -> u8 {
        let value = self.fdc.read_data();
        if !(self.fdc.pio_active() && self.fdc.state.exec_reading) {
            return value;
        }
        if !self.fdc.pio_sector_done() {
            self.schedule_drq_byte();
            return value;
        }
        // The CPU consumed the final byte of the current sector.
        self.finish_read_sector();
        value
    }

    /// Writes an FDC data byte (port 0xDD): a command/parameter byte, or a PIO
    /// data byte during a write/format/SCAN execution phase.
    fn write_fdc_data(&mut self, value: u8) {
        let was_pio_write = self.fdc.pio_active() && !self.fdc.state.exec_reading;
        let action = self.fdc.write_data(value);
        if was_pio_write {
            if self.fdc.pio_sector_done() {
                self.advance_pio_write();
            } else {
                self.schedule_drq_byte();
            }
        } else {
            self.on_fdc_action(action);
        }
    }

    /// Dispatches the action returned by the FDC after a command is assembled.
    fn on_fdc_action(&mut self, action: FdcAction) {
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => {
                self.fdc.complete_seek_at_once(drive, target);
                self.fdc.state.interrupt_pending = false;
                self.scheduler.schedule(
                    Event60::FdcSeekComplete,
                    self.current_cycle + SEEK_INTERRUPT_DELAY_CYCLES,
                );
            }
            FdcAction::StartReadData => self.start_pio_read(),
            FdcAction::StartWriteData => self.start_pio_write(),
            FdcAction::StartReadId => self.handle_read_id(),
            FdcAction::StartFormatTrack => self.start_pio_format(),
            FdcAction::StartScan => self.start_pio_scan(),
        }
    }

    /// Releases the next PIO byte slot at a data-rate DRQ tick.
    pub(super) fn on_fdc_drq_byte(&mut self) {
        if self.dma_read_active() {
            if self.fdc_read.dma_transfer_index >= self.fdc_read.dma_data.len() {
                self.advance_read();
                if !self.dma_read_active() {
                    return;
                }
            }
            self.transfer_dma_read_byte();
            return;
        }

        if self.fdc.pio_active() && self.fdc.pio_sector_done() {
            if self.fdc.state.active_command == FdcCommand::WriteData {
                self.advance_pio_write_sector();
            } else if self.fdc.state.active_command == FdcCommand::Scan {
                self.advance_pio_scan();
            } else if self.fdc.state.exec_reading {
                self.advance_read();
            }
        }
        self.fdc.pio_release_byte();
    }

    fn schedule_drq_byte(&mut self) {
        self.scheduler.schedule(
            Event60::FdcDrqByte,
            self.current_cycle + self.fdc_drq_byte_cycles,
        );
    }

    fn dma_read_active(&self) -> bool {
        self.fdc.state.phase == FdcPhase::Execution
            && self.fdc.state.active_command == FdcCommand::ReadData
            && !self.fdc.state.nd
    }

    fn transfer_dma_read_byte(&mut self) {
        if self.fdc_read.dma_transfer_index >= self.fdc_read.dma_data.len() {
            return;
        }

        self.fdc.note_sector_transfer();
        self.fdc_read.dma_transfer_index += 1;

        if self.fdc_read.dma_transfer_index < self.fdc_read.dma_data.len() {
            self.schedule_drq_byte();
            return;
        }

        self.fdc_read
            .dma_read_indices
            .push(self.fdc_read.dma_data.len());
        self.fdc_read.dma_pages.push(self.fdc_read.dma_data.clone());
        self.finish_read_sector();
    }

    /// Completes a data command issued to a drive with no disk. While the motor
    /// drives the drive ready, the read finds no address marks (ST1 MA), which
    /// BASIC reads as "no bootable disk"; an idle drive returns "not ready".
    fn complete_no_disk(&mut self) {
        if self.fdc.forced_ready() {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        } else {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
        }
    }

    /// Ends a data command whose sector the disk does not have.
    fn complete_missing_sector(&mut self, drive: usize) {
        let (st1, st2) = self.fdc.missing_sector_status(self.floppy.drive(drive));
        self.fdc.complete_error(0, st1, st2);
    }

    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC60_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle, Some(u64::from(self.cpu_clock_hz()))),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::PC60_FDC,
                action: trace_id::action::READ,
                fields: &[
                    TraceField {
                        name: trace_id::field::DRIVE,
                        value: TraceValue::Unsigned(drive as u64),
                    },
                    TraceField {
                        name: trace_id::field::TRACK_INDEX,
                        value: TraceValue::Unsigned(track_index as u64),
                    },
                    TraceField {
                        name: trace_id::field::CYLINDER,
                        value: TraceValue::Unsigned(u64::from(state.c)),
                    },
                    TraceField {
                        name: trace_id::field::HEAD,
                        value: TraceValue::Unsigned(u64::from(state.h)),
                    },
                    TraceField {
                        name: trace_id::field::RECORD,
                        value: TraceValue::Unsigned(u64::from(state.r)),
                    },
                    TraceField {
                        name: trace_id::field::SIZE_CODE,
                        value: TraceValue::Unsigned(u64::from(state.n)),
                    },
                ],
            }),
        );
    }

    fn start_pio_read(&mut self) {
        self.fdc_read.dma_data.clear();
        self.fdc_read.dma_transfer_index = 0;
        self.fdc_read.dma_pages.clear();
        self.fdc_read.dma_read_indices.clear();
        let drive = self.fdc.current_drive();
        self.trace_fdc_read(drive);
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.fdc.is_read_track() {
            self.start_read_track(drive);
            return;
        }
        match self.load_current_read_sector(drive) {
            ReadLoad::Loaded => self.schedule_drq_byte(),
            ReadLoad::Missing => self.complete_missing_sector(drive),
            ReadLoad::Done => {}
        }
    }

    /// Loads the sector named by the current FDC C/H/R/N into the PIO FIFO,
    /// skipping deleted-mark mismatches when the SK flag is set.
    fn load_current_read_sector(&mut self, drive: usize) -> ReadLoad {
        loop {
            let image = self.floppy.drive(drive);
            let Some(sector) = self.fdc.first_recorded_sector(image) else {
                return ReadLoad::Missing;
            };
            let data = sector.data.clone();
            let end = self.read_outcome(sector.has_deleted_mark(), sector.defect());

            // SK set skips a deleted-mark mismatch instead of flagging it.
            if end.skipped {
                if self.fdc.advance_sector() {
                    self.fdc.complete_success();
                    return ReadLoad::Done;
                }
                continue;
            }

            self.fdc_read.end = end;
            self.begin_read_transfer(&data);
            return ReadLoad::Loaded;
        }
    }

    /// Starts the transfer of a read sector and records a drive access. The
    /// next DRQ tick ends a sector with an empty data field.
    fn begin_read_transfer(&mut self, data: &[u8]) {
        self.floppy.record_drive_access();
        if self.fdc.state.nd {
            self.fdc.begin_pio_read(data);
        } else {
            self.fdc_read.dma_data.clear();
            self.fdc_read.dma_data.extend_from_slice(data);
            self.fdc_read.dma_transfer_index = 0;
        }
        if data.is_empty() {
            self.schedule_drq_byte();
        }
    }

    /// Reads a built-in DMA data latch. The PC-6601 ROM disk routines transfer
    /// completed pages with INDR from ports 0xD0 upward, so bytes are exposed
    /// from the end of each page toward the beginning.
    fn read_fdc_dma_data(&mut self, port: u16) -> u8 {
        let page = (port & 0x0F) as usize;
        let Some(read_index) = self.fdc_read.dma_read_indices.get_mut(page) else {
            return OPEN_BUS;
        };
        if *read_index == 0 {
            return OPEN_BUS;
        }
        let Some(data) = self.fdc_read.dma_pages.get(page) else {
            return OPEN_BUS;
        };
        *read_index -= 1;
        data[*read_index]
    }

    /// Ends the read command when the current sector is its last one, applying
    /// any deleted-mark / CRC status. Returns `false` when more sectors follow.
    fn end_read_at_final_sector(&mut self) -> bool {
        if self.fdc.is_read_track() {
            if self.fdc_read.phys_remaining > 1 {
                return false;
            }
            self.complete_read_track();
            return true;
        }
        let end = self.fdc_read.end;
        if end.ends_command {
            self.fdc.note_sector_transfer();
            if end.abnormal {
                self.fdc.complete_error(0, end.st1, end.st2);
            } else {
                self.fdc.complete_success_with_status(end.st1, end.st2);
            }
            return true;
        }
        if !self.fdc.at_last_sector() {
            return false;
        }
        self.fdc.advance_sector();
        self.fdc.complete_success_with_status(end.st1, end.st2);
        true
    }

    /// Completes a drained read sector. The next DRQ tick goes on with the next
    /// sector.
    fn finish_read_sector(&mut self) {
        if !self.end_read_at_final_sector() {
            self.schedule_drq_byte();
        }
    }

    /// Goes on with the next read sector on a DRQ tick. A sector with an empty
    /// data field ends here.
    fn advance_read(&mut self) {
        if self.end_read_at_final_sector() {
            return;
        }
        if self.fdc.is_read_track() {
            self.advance_read_track();
        } else {
            self.advance_pio_read();
        }
    }

    /// Advances C/H/R and loads the next READ DATA sector.
    fn advance_pio_read(&mut self) {
        self.fdc.advance_sector();
        let drive = self.fdc.current_drive();
        match self.load_current_read_sector(drive) {
            ReadLoad::Loaded | ReadLoad::Done => {}
            ReadLoad::Missing => self.complete_missing_sector(drive),
        }
    }

    /// Returns how the active read command handles a sector with the given data
    /// address mark and recorded defect. The data of a sector with any defect
    /// transfers, and the status reports the mark and the defect together.
    fn read_outcome(&self, deleted_mark: bool, defect: SectorDefect) -> SectorOutcome {
        let reads_deleted = self.fdc.is_read_deleted();
        let command = if reads_deleted {
            SectorCommand::ReadDeletedData
        } else {
            SectorCommand::ReadData
        };
        let skip = self.fdc.state.sk;
        let mark_outcome = sector_outcome(command, skip, deleted_mark, SectorDefect::None);
        let defect_outcome = sector_outcome(command, skip, reads_deleted, defect);
        SectorOutcome {
            st1: mark_outcome.st1 | defect_outcome.st1,
            st2: mark_outcome.st2 | defect_outcome.st2,
            skipped: mark_outcome.skipped,
            rejected: false,
            ends_command: mark_outcome.ends_command || defect_outcome.ends_command,
            abnormal: defect_outcome.abnormal,
        }
    }

    /// Begins a READ TRACK (READ DIAGNOSTIC): transfers every sector on the track
    /// that the recording mode of the command finds, in physical order and
    /// regardless of the requested C/H/R.
    fn start_read_track(&mut self, drive: usize) {
        let available = self.read_track_slots(drive).len();
        let count = (self.fdc.state.eot as usize).min(available);
        if count == 0 {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        }
        self.fdc_read.phys_index = 0;
        self.fdc_read.phys_remaining = count;
        self.fdc_read.track_st1 = 0;
        self.fdc_read.track_st2 = 0;
        if self.load_read_track_sector(drive) {
            self.schedule_drq_byte();
        } else {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        }
    }

    /// Returns the slots of the sectors that READ TRACK transfers.
    fn read_track_slots(&self, drive: usize) -> Vec<usize> {
        self.floppy.drive(drive).map_or_else(Vec::new, |image| {
            image.slots_in_mode(self.fdc.current_track_index(), self.fdc.state.mf)
        })
    }

    /// Loads the physical sector at the current READ TRACK index into the FIFO.
    fn load_read_track_sector(&mut self, drive: usize) -> bool {
        let track_index = self.fdc.current_track_index();
        let slots = self.read_track_slots(drive);
        let Some(sector) = slots
            .get(self.fdc_read.phys_index)
            .and_then(|&slot| self.floppy.sector_at_index(drive, track_index, slot))
        else {
            return false;
        };
        let (c, h, r, n) = (
            sector.cylinder,
            sector.head,
            sector.record,
            sector.size_code,
        );
        let deleted_mark = sector.has_deleted_mark();
        let defect = sector.defect();
        let data = sector.data.clone();
        // The result registers reflect the most recently read sector's ID.
        self.fdc.provide_read_id(c, h, r, n);
        let end = self.read_outcome(deleted_mark, defect);
        self.fdc_read.track_st1 |= end.st1;
        self.fdc_read.track_st2 |= end.st2;
        self.begin_read_transfer(&data);
        true
    }

    /// Advances READ TRACK to the next physical sector on a DRQ tick.
    fn advance_read_track(&mut self) {
        self.fdc_read.phys_remaining -= 1;
        self.fdc_read.phys_index += 1;
        let drive = self.fdc.current_drive();
        if !self.load_read_track_sector(drive) {
            self.complete_read_track();
        }
    }

    /// Finalizes a READ TRACK, reporting any CRC / missing-mark errors seen.
    fn complete_read_track(&mut self) {
        let st1 = self.fdc_read.track_st1;
        let st2 = self.fdc_read.track_st2;
        if st1 != 0 || st2 & !ST2_CONTROL_MARK != 0 {
            self.fdc.complete_error(0, st1, st2);
        } else {
            self.fdc.complete_success_with_status(st1, st2);
        }
    }

    fn start_pio_write(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        if self.begin_current_write_sector(drive) {
            self.schedule_drq_byte();
        } else {
            self.complete_missing_sector(drive);
        }
    }

    /// Arms the FIFO for the write sector named by the current FDC C/H/R/N.
    /// Returns `false` when the disk does not have it.
    fn begin_current_write_sector(&mut self, drive: usize) -> bool {
        let found = self
            .fdc
            .command_sector_slot(self.floppy.drive(drive))
            .is_some();
        if found {
            let sector_size = self.fdc_sector_size();
            self.fdc.begin_pio_write(sector_size);
        }
        found
    }

    /// Goes on with the write sector after a finished one.
    fn advance_pio_write_sector(&mut self) {
        self.fdc.advance_sector();
        let drive = self.fdc.current_drive();
        if !self.begin_current_write_sector(drive) {
            self.complete_missing_sector(drive);
        }
    }

    /// Starts a SCAN. The CPU writes the compare bytes to the data register in
    /// both transfer modes.
    fn start_pio_scan(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.begin_current_scan_sector(drive) {
            self.schedule_drq_byte();
        }
    }

    /// Arms the comparison with the sector named by the current FDC C/H/R/N. A
    /// skipped sector takes no byte. Returns `false` when the command ended
    /// before the data field.
    fn begin_current_scan_sector(&mut self, drive: usize) -> bool {
        let Some((sector, outcome)) = self.fdc.command_sector(self.floppy.drive(drive)) else {
            self.complete_missing_sector(drive);
            return false;
        };
        let data = outcome.read_data(sector);
        if !self.fdc.begin_sector(outcome) {
            return false;
        }
        self.floppy.record_drive_access();
        self.fdc.begin_pio_scan_sector(&data);
        true
    }

    /// Goes on with the next SCAN sector on a DRQ tick. The next tick ends a
    /// sector without data.
    fn advance_pio_scan(&mut self) {
        if self.fdc.scan_ends_at_sector() {
            self.fdc.complete_scan();
            return;
        }
        self.fdc.advance_scan_sector();
        let drive = self.fdc.current_drive();
        if self.begin_current_scan_sector(drive) && self.fdc.pio_sector_done() {
            self.schedule_drq_byte();
        }
    }

    /// Handles a full write sector: persist it, then finish at EOT. A fully
    /// compared SCAN sector can end its command. The next DRQ tick goes on with
    /// the next sector.
    fn advance_pio_write(&mut self) {
        if self.fdc.state.active_command == FdcCommand::Scan {
            if self.fdc.scan_ends_at_sector() {
                self.fdc.complete_scan();
            } else {
                self.schedule_drq_byte();
            }
            return;
        }
        self.flush_pio_write_sector();
        if self.fdc.state.active_command == FdcCommand::FormatTrack {
            return;
        }
        if self.fdc.at_last_sector() {
            self.fdc.advance_sector();
            self.fdc.complete_success();
            return;
        }
        self.schedule_drq_byte();
    }

    /// Persists the accumulated PIO write bytes to the target sector.
    fn flush_pio_write_sector(&mut self) {
        if self.fdc.state.active_command == FdcCommand::FormatTrack {
            self.flush_pio_format();
            return;
        }
        let drive = self.fdc.current_drive();
        let found = self.fdc.command_sector_slot(self.floppy.drive(drive));
        let data = self.fdc.take_pio_write_buf().to_vec();
        let deleted_mark = self.fdc.is_write_deleted();
        if let Some((track_index, slot)) = found {
            self.floppy
                .write_sector_at(drive, track_index, slot, &data, deleted_mark);
        }
    }

    fn start_pio_format(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        // FORMAT TRACK streams four ID bytes (C, H, R, N) per sector via PIO.
        let sector_count = self.fdc.state.eot as usize;
        self.fdc.begin_pio_write(sector_count * 4);
        self.schedule_drq_byte();
    }

    /// Builds the track from the streamed ID bytes and formats it.
    fn flush_pio_format(&mut self) {
        let drive = self.fdc.current_drive();
        let track_index = self.fdc.current_track_index();
        let data_n = self.fdc.state.n;
        let fill_byte = self.fdc.state.dtl;
        let mfm = self.fdc.state.mf;
        let ids = self.fdc.take_pio_write_buf().to_vec();
        let mut chrn: Vec<(u8, u8, u8, u8)> = Vec::with_capacity(ids.len() / 4);
        for entry in ids.as_chunks::<4>().0 {
            chrn.push((entry[0], entry[1], entry[2], entry[3]));
        }
        self.floppy
            .format_track(drive, track_index, &chrn, data_n, fill_byte, mfm);
        self.fdc.complete_success();
    }

    fn handle_read_id(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        let image = self.floppy.drive(drive);
        match self.fdc.identifier_in_sequence(image) {
            Some(((c, h, r, n), next)) => {
                self.fdc.provide_read_id(c, h, r, n);
                self.fdc.state.crcn = next;
                self.fdc.complete_success();
            }
            None => self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0),
        }
    }

    /// Sector size in bytes for the current command's N parameter.
    fn fdc_sector_size(&self) -> usize {
        128usize << (self.fdc.state.n as usize).min(7)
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
                D88_STATUS_DELETED,
            },
        },
        upd765a_fdc::FdcPhase,
    };

    use super::{OPEN_BUS, Pc6000Bus};
    use crate::{config::Pc6000Model, scheduler::Event60};

    const SECTOR_SIZE: usize = 256;
    const SIZE_CODE_256: u8 = 1;
    /// MSR bit 7: RQM (host may transfer a byte).
    const MSR_RQM: u8 = 0x80;
    /// MSR bit 6: DIO (controller transfers data to host).
    const MSR_DIO: u8 = 0x40;
    /// MSR bit 4: CB (controller busy).
    const MSR_CB: u8 = 0x10;

    fn sector(record: u8, sector_count: u16, first_value: u8) -> D88Sector {
        D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code: SIZE_CODE_256,
            sector_count,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: (0..SECTOR_SIZE)
                .map(|index| first_value.wrapping_add(index as u8))
                .collect(),
            source_offset: None,
        }
    }

    fn image_with_sectors(name: &str, sectors: Vec<D88Sector>) -> FloppyImage {
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from(name),
            false,
            D88MediaType::Disk2D,
            vec![Some(sectors)],
        ))
    }

    /// Builds a PC-6601 bus with the disk mounted, the motor running, and the
    /// periodic events cancelled so the FDC DRQ tick is the only event.
    fn bus_with_disk(image: FloppyImage) -> Pc6000Bus {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.scheduler.cancel(Event60::Scanline);
        bus.scheduler.cancel(Event60::BusReqEnd);
        bus.insert_floppy(0, image, None);
        // Motor on (port 0xD6 bit 0 active low).
        bus.fdc_write(0xD6, 0x00);
        bus
    }

    /// Issues a READ DATA command for drive 0, head 0, sectors 1..=eot at 256 B.
    fn issue_read(bus: &mut Pc6000Bus, eot: u8) {
        // 0x46 = READ DATA with the MFM flag set.
        bus.fdc_write(0xDD, 0x46);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, eot, 0x1B, 0xFF] {
            bus.fdc_write(0xDD, byte);
        }
    }

    fn specify_dma_mode(bus: &mut Pc6000Bus) {
        bus.fdc_write(0xDD, 0x03);
        bus.fdc_write(0xDD, 0xBF);
        bus.fdc_write(0xDD, 0x26);
    }

    fn specify_non_dma_mode(bus: &mut Pc6000Bus) {
        bus.fdc_write(0xDD, 0x03);
        bus.fdc_write(0xDD, 0xBF);
        bus.fdc_write(0xDD, 0x27);
    }

    fn pump_next_event(bus: &mut Pc6000Bus) {
        let fire = bus
            .scheduler
            .next_event_cycle()
            .expect("an event while pumping the FDC");
        bus.set_current_cycle(fire);
        bus.process_events();
    }

    fn pump_until_result_phase(bus: &mut Pc6000Bus, sectors: usize) {
        for _ in 0..=(SECTOR_SIZE * sectors) + 8 {
            pump_next_event(bus);
            if bus.fdc_read(0xDC) & (MSR_RQM | MSR_DIO | MSR_CB) == (MSR_RQM | MSR_DIO | MSR_CB) {
                return;
            }
        }
        panic!("FDC did not enter the result phase");
    }

    fn read_result(bus: &mut Pc6000Bus) -> Vec<u8> {
        (0..7).map(|_| bus.fdc_read(0xDD)).collect()
    }

    fn read_dma_sector(bus: &mut Pc6000Bus, port: u16) -> [u8; SECTOR_SIZE] {
        let mut data = [0; SECTOR_SIZE];
        for address in (0..SECTOR_SIZE).rev() {
            data[address] = bus.fdc_read(port);
        }
        data
    }

    fn assert_sector_pattern(data: &[u8], first_value: u8) {
        for (index, value) in data.iter().enumerate() {
            assert_eq!(*value, first_value.wrapping_add(index as u8));
        }
    }

    /// Pumps the scheduler until the FDC releases the next PIO byte, then reads it.
    fn read_ready_byte(bus: &mut Pc6000Bus) -> u8 {
        for _ in 0..4096 {
            let fire = bus
                .scheduler
                .next_event_cycle()
                .expect("an event while waiting for RQM");
            bus.set_current_cycle(fire);
            bus.process_events();
            if bus.fdc_read(0xDC) & MSR_RQM != 0 {
                return bus.fdc_read(0xDD);
            }
        }
        panic!("FDC did not release a PIO byte");
    }

    #[test]
    fn pio_read_streams_a_sector_then_enters_result_phase() {
        let mut bus = bus_with_disk(image_with_sectors("ONE", vec![sector(1, 1, 0)]));
        specify_non_dma_mode(&mut bus);
        issue_read(&mut bus, 1);

        for expected in 0..SECTOR_SIZE {
            assert_eq!(read_ready_byte(&mut bus), expected as u8);
        }

        // The last byte of the EOT sector terminates straight into the result
        // phase: seven result bytes are readable and report sector 1.
        assert_ne!(bus.fdc_read(0xDC) & MSR_RQM, 0, "result phase asserts RQM");
        let result: Vec<u8> = (0..7).map(|_| bus.fdc_read(0xDD)).collect();
        assert_eq!(result[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(result[5], 1, "result reports the last sector read");
    }

    #[test]
    fn pio_read_continues_across_two_sectors() {
        let mut bus = bus_with_disk(image_with_sectors(
            "TWO",
            vec![sector(1, 2, 0x00), sector(2, 2, 0x80)],
        ));
        specify_non_dma_mode(&mut bus);
        issue_read(&mut bus, 2);

        for expected in 0..SECTOR_SIZE {
            assert_eq!(read_ready_byte(&mut bus), expected as u8);
        }
        for offset in 0..SECTOR_SIZE {
            assert_eq!(read_ready_byte(&mut bus), 0x80u8.wrapping_add(offset as u8));
        }

        let result: Vec<u8> = (0..7).map(|_| bus.fdc_read(0xDD)).collect();
        assert_eq!(result[3..6], [1, 0, 1], "C/H/R name the next cylinder");
    }

    #[test]
    fn dma_mode_read_can_finish_after_partial_cpu_reads() {
        let mut bus = bus_with_disk(image_with_sectors("DMA", vec![sector(1, 1, 0x10)]));
        specify_dma_mode(&mut bus);
        issue_read(&mut bus, 1);

        assert_eq!(bus.fdc_read(0xDD), 0xFF);
        assert_eq!(bus.fdc_read(0xD0), OPEN_BUS);

        pump_until_result_phase(&mut bus, 1);

        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(result[5], 1, "result reports the last sector read");

        let data = read_dma_sector(&mut bus, 0xD0);
        assert_sector_pattern(&data, 0x10);
        assert_eq!(bus.fdc_read(0xD0), OPEN_BUS);
    }

    #[test]
    fn dma_mode_read_buffers_sectors_on_consecutive_ports() {
        let mut bus = bus_with_disk(image_with_sectors(
            "DMA2",
            vec![sector(1, 2, 0x00), sector(2, 2, 0x80)],
        ));
        specify_dma_mode(&mut bus);
        issue_read(&mut bus, 2);

        pump_until_result_phase(&mut bus, 2);

        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(result[3..6], [1, 0, 1], "C/H/R name the next cylinder");

        let first_sector = read_dma_sector(&mut bus, 0xD0);
        let second_sector = read_dma_sector(&mut bus, 0xD1);
        assert_sector_pattern(&first_sector, 0x00);
        assert_sector_pattern(&second_sector, 0x80);
        assert_eq!(bus.fdc_read(0xD0), OPEN_BUS);
        assert_eq!(bus.fdc_read(0xD1), OPEN_BUS);
        assert_eq!(bus.fdc_read(0xD2), OPEN_BUS);
    }

    #[test]
    fn multi_track_read_to_the_end_of_side_1_reports_the_next_cylinder() {
        for dma_mode in [false, true] {
            let mut side_1_sector = sector(1, 1, 0x80);
            side_1_sector.head = 1;
            let mut bus = bus_with_disk(FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("MULTI-TRACK"),
                false,
                D88MediaType::Disk2D,
                vec![Some(vec![sector(1, 1, 0)]), Some(vec![side_1_sector])],
            )));
            if dma_mode {
                specify_dma_mode(&mut bus);
            } else {
                specify_non_dma_mode(&mut bus);
            }
            bus.fdc_write(0xDD, 0xC6);
            for byte in [0, 0, 0, 1, SIZE_CODE_256, 1, 0x1B, 0xFF] {
                bus.fdc_write(0xDD, byte);
            }

            if dma_mode {
                pump_until_result_phase(&mut bus, 2);
            } else {
                for first_value in [0, 0x80] {
                    let data: Vec<u8> = (0..SECTOR_SIZE)
                        .map(|_| read_ready_byte(&mut bus))
                        .collect();
                    assert_sector_pattern(&data, first_value);
                }
            }
            assert_eq!(read_result(&mut bus), [0x04, 0, 0, 1, 0, 1, SIZE_CODE_256]);
            if dma_mode {
                assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 0);
                assert_sector_pattern(&read_dma_sector(&mut bus, 0xD1), 0x80);
            }
        }
    }

    /// A track lists the first data value of each sector, and `None` is an empty
    /// data field with the given D88 status. READ DATA and READ TRACK treat an
    /// empty sector like one with data in both transfer modes.
    #[test]
    fn read_processes_a_sector_with_an_empty_data_field() {
        const FIRST: Option<u8> = Some(0);
        const SECOND: Option<u8> = Some(0x80);
        const NO_DATA_ADDRESS_MARK: u8 = 0xF0;

        for (command, track, empty_status, end_of_track, expected_data, expected_result) in [
            (
                0x46,
                vec![FIRST, None, SECOND],
                0,
                3,
                vec![0, 0x80],
                [0, 0, 0, 1, 0, 1],
            ),
            (
                0x46,
                vec![FIRST, None, SECOND],
                NO_DATA_ADDRESS_MARK,
                3,
                vec![0],
                [0x40, 1, 1, 0, 0, 2],
            ),
            (
                0x46,
                vec![FIRST, None],
                NO_DATA_ADDRESS_MARK,
                2,
                vec![0],
                [0x40, 1, 1, 0, 0, 2],
            ),
            (
                0x46,
                vec![None, FIRST],
                NO_DATA_ADDRESS_MARK,
                2,
                vec![],
                [0x40, 1, 1, 0, 0, 1],
            ),
            (
                0x42,
                vec![FIRST, None, SECOND],
                0,
                3,
                vec![0, 0x80],
                [0, 0, 0, 0, 0, 3],
            ),
            (
                0x42,
                vec![FIRST, SECOND, None],
                0,
                3,
                vec![0, 0x80],
                [0, 0, 0, 0, 0, 3],
            ),
            (
                0x42,
                vec![FIRST, None, SECOND],
                0,
                2,
                vec![0],
                [0, 0, 0, 0, 0, 2],
            ),
            (0x42, vec![None], 0, 1, vec![], [0, 0, 0, 0, 0, 1]),
        ] {
            for dma_mode in [false, true] {
                let sectors = (1..)
                    .zip(&track)
                    .map(|(record, first_value)| {
                        let sector_count = track.len() as u16;
                        let mut sector = sector(record, sector_count, first_value.unwrap_or(0));
                        if first_value.is_none() {
                            sector.data.clear();
                            sector.status = empty_status;
                        }
                        sector
                    })
                    .collect();
                let mut bus = bus_with_disk(image_with_sectors("EMPTY", sectors));
                if dma_mode {
                    specify_dma_mode(&mut bus);
                } else {
                    specify_non_dma_mode(&mut bus);
                }
                bus.fdc_write(0xDD, command);
                for byte in [0, 0, 0, 1, SIZE_CODE_256, end_of_track, 0x1B, 0xFF] {
                    bus.fdc_write(0xDD, byte);
                }

                if !dma_mode {
                    for &first_value in &expected_data {
                        let data: Vec<u8> = (0..SECTOR_SIZE)
                            .map(|_| read_ready_byte(&mut bus))
                            .collect();
                        assert_sector_pattern(&data, first_value);
                    }
                }
                if bus.fdc.state.phase != FdcPhase::Result {
                    pump_until_result_phase(&mut bus, expected_data.len());
                }
                assert_eq!(read_result(&mut bus)[..6], expected_result);
                if dma_mode {
                    assert_eq!(bus.fdc_read.dma_pages.len(), expected_data.len());
                    for (port, &first_value) in (0xD0..).zip(&expected_data) {
                        assert_sector_pattern(&read_dma_sector(&mut bus, port), first_value);
                    }
                }
            }
        }
    }

    /// Writes sector 1 of drive 0 in non-DMA mode with a pattern that starts
    /// at `first_value` and drains the result phase.
    fn write_sector_one(bus: &mut Pc6000Bus, first_value: u8) {
        // 0x45 = WRITE DATA with the MFM flag set.
        bus.fdc_write(0xDD, 0x45);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
            bus.fdc_write(0xDD, byte);
        }
        for value in 0..SECTOR_SIZE {
            // Wait for the write slot (RQM), then push the byte.
            for _ in 0..4096 {
                let fire = bus.scheduler.next_event_cycle().expect("a write event");
                bus.set_current_cycle(fire);
                bus.process_events();
                if bus.fdc_read(0xDC) & MSR_RQM != 0 {
                    bus.fdc_write(0xDD, first_value.wrapping_add(value as u8));
                    break;
                }
            }
        }
        let _result = read_result(bus);
    }

    #[test]
    fn pio_write_round_trips_through_the_image() {
        let mut bus = bus_with_disk(image_with_sectors("RW", vec![sector(1, 1, 0)]));
        specify_non_dma_mode(&mut bus);
        write_sector_one(&mut bus, 0xA0);

        // Reading the sector back yields the written pattern.
        issue_read(&mut bus, 1);
        for value in 0..SECTOR_SIZE {
            assert_eq!(read_ready_byte(&mut bus), 0xA0u8.wrapping_add(value as u8));
        }
    }

    /// The disk has no sector 2. READ DATA, WRITE DATA and WRITE DELETED DATA
    /// end with the same error and request no byte of that sector.
    #[test]
    fn missing_sector_ends_read_and_write_without_a_data_request() {
        const READ_DATA: u8 = 0x46;

        for command in [READ_DATA, 0x45, 0x49] {
            for first_record in [2, 1] {
                let mut bus = bus_with_disk(image_with_sectors("ONE", vec![sector(1, 1, 0)]));
                specify_non_dma_mode(&mut bus);
                bus.fdc_write(0xDD, command);
                for byte in [0, 0, 0, first_record, SIZE_CODE_256, 3, 0x1B, 0xFF] {
                    bus.fdc_write(0xDD, byte);
                }
                if first_record == 1 {
                    for _ in 0..SECTOR_SIZE {
                        pump_next_event(&mut bus);
                        assert!(bus.fdc.pio_byte_ready());
                        if command == READ_DATA {
                            bus.fdc_read(0xDD);
                        } else {
                            bus.fdc_write(0xDD, 0x5A);
                        }
                    }
                    assert!(bus.fdc.pio_active());
                    pump_next_event(&mut bus);
                }

                assert!(!bus.fdc.pio_active());
                assert_eq!(
                    read_result(&mut bus),
                    [0x40, 0x04, 0, 0, 0, 2, SIZE_CODE_256]
                );
            }
        }
    }

    /// The rows name the mark of sector 2, the command, R, EOT, STP, the host
    /// value of each compared sector and the result. `MATCH` fits every sector
    /// and `MISS` none. Sector 2 of side 0 has the given deleted flag and D88
    /// status.
    #[test]
    fn scan_result_names_the_verdict_and_the_position() {
        const NORMAL: (u8, u8) = (0, 0);
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const MATCH: u8 = 0xFF;
        const MISS: u8 = 0x5A;

        for (mark, command, record, end_of_track, step, host, expected) in [
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                vec![MISS, MATCH],
                [0, 0, 0x08, 0, 0, 2],
            ),
            (NORMAL, 0x51, 3, 3, 1, vec![MISS], [0, 0, 0x04, 1, 0, 1]),
            (NORMAL, 0x51, 2, 3, 2, vec![MISS], [0x40, 0x04, 0, 0, 0, 4]),
            (
                NORMAL,
                0xD1,
                3,
                3,
                2,
                vec![MISS, MATCH],
                [0x04, 0, 0x08, 0, 1, 1],
            ),
            (
                DELETED,
                0x51,
                1,
                3,
                1,
                vec![MISS, MISS],
                [0, 0, 0x44, 0, 0, 2],
            ),
            (
                DELETED,
                0x51,
                1,
                3,
                1,
                vec![MISS, MATCH],
                [0, 0, 0x48, 0, 0, 2],
            ),
            (
                DELETED,
                0x71,
                1,
                3,
                1,
                vec![MISS, MISS],
                [0, 0, 0x44, 1, 0, 1],
            ),
            (
                DATA_CRC,
                0x51,
                2,
                3,
                1,
                vec![MATCH],
                [0x40, 0x20, 0x20, 0, 0, 2],
            ),
        ] {
            for dma_mode in [false, true] {
                let mut track: Vec<D88Sector> =
                    (1..=3).map(|record| sector(record, 3, 0)).collect();
                let mut side_1 = track.clone();
                for sector in &mut side_1 {
                    sector.head = 1;
                }
                (track[1].deleted, track[1].status) = mark;
                let mut bus = bus_with_disk(FloppyImage::from_d88(D88Disk::from_tracks(
                    String::from("SCAN"),
                    false,
                    D88MediaType::Disk2D,
                    vec![Some(track), Some(side_1)],
                )));
                if dma_mode {
                    specify_dma_mode(&mut bus);
                } else {
                    specify_non_dma_mode(&mut bus);
                }
                for byte in [
                    command,
                    0,
                    0,
                    0,
                    record,
                    SIZE_CODE_256,
                    end_of_track,
                    0x1B,
                    step,
                ] {
                    bus.fdc_write(0xDD, byte);
                }
                for &value in &host {
                    for _ in 0..SECTOR_SIZE {
                        while !bus.fdc.pio_byte_ready() {
                            pump_next_event(&mut bus);
                        }
                        bus.fdc_write(0xDD, value);
                    }
                }
                while bus.fdc.pio_active() {
                    pump_next_event(&mut bus);
                    assert!(!bus.fdc.pio_byte_ready());
                }
                assert_eq!(
                    read_result(&mut bus)[..6],
                    expected,
                    "{mark:X?} {command:#04X} {host:X?}"
                );
            }
        }
    }

    #[test]
    fn empty_drive_read_reports_a_missing_address_mark() {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601, 48_000);
        bus.scheduler.cancel(Event60::Vrtc);
        bus.scheduler.cancel(Event60::KeyScan);
        bus.fdc_write(0xD6, 0x00);

        specify_non_dma_mode(&mut bus);
        issue_read(&mut bus, 1);
        let result: Vec<u8> = (0..7).map(|_| bus.fdc_read(0xDD)).collect();
        assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
        assert_eq!(result[1] & 0x01, 0x01, "ST1 missing address mark");
    }

    #[test]
    fn controller_read_and_write_record_floppy_activity_until_taken() {
        let mut bus = bus_with_disk(image_with_sectors("ACT", vec![sector(1, 1, 0x10)]));
        assert!(bus.take_drive_activity().is_idle());

        specify_dma_mode(&mut bus);
        issue_read(&mut bus, 1);
        pump_until_result_phase(&mut bus, 1);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(
            bus.take_drive_activity(),
            DriveActivity {
                floppy: true,
                ..DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());

        specify_non_dma_mode(&mut bus);
        write_sector_one(&mut bus, 0x40);
        assert!(bus.take_drive_activity().floppy);
        assert!(bus.take_drive_activity().is_idle());
    }

    #[test]
    fn read_track_and_format_record_floppy_activity() {
        let mut bus = bus_with_disk(image_with_sectors(
            "TRK",
            vec![sector(1, 2, 0x00), sector(2, 2, 0x80)],
        ));
        specify_dma_mode(&mut bus);
        // 0x42 = READ TRACK with the MFM flag set.
        bus.fdc_write(0xDD, 0x42);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x02, 0x1B, 0xFF] {
            bus.fdc_write(0xDD, byte);
        }
        pump_until_result_phase(&mut bus, 2);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00, "normal termination");
        assert!(bus.take_drive_activity().floppy);
        assert!(bus.take_drive_activity().is_idle());

        specify_non_dma_mode(&mut bus);
        // 0x4D = FORMAT TRACK with the MFM flag set, one sector.
        for byte in [0x4D, 0x00, SIZE_CODE_256, 0x01, 0x1B, 0xE5] {
            bus.fdc_write(0xDD, byte);
        }
        for byte in [0x00, 0x00, 0x01, SIZE_CODE_256] {
            for _ in 0..4096 {
                pump_next_event(&mut bus);
                if bus.fdc_read(0xDC) & MSR_RQM != 0 {
                    bus.fdc_write(0xDD, byte);
                    break;
                }
            }
        }
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(bus.floppy.sector_count(0, 0), 1);
        assert!(bus.take_drive_activity().floppy);
    }

    #[test]
    fn read_id_seek_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = bus_with_disk(image_with_sectors("IDLE", vec![sector(1, 1, 0)]));
        specify_non_dma_mode(&mut bus);
        // 0x4A = READ ID with the MFM flag set.
        bus.fdc_write(0xDD, 0x4A);
        bus.fdc_write(0xDD, 0x00);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00, "normal termination");
        // 0x0F = SEEK of drive 0 to cylinder 2.
        for byte in [0x0F, 0x00, 0x02] {
            bus.fdc_write(0xDD, byte);
        }
        pump_next_event(&mut bus);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.insert_floppy(0, image_with_sectors("NEW", vec![sector(1, 1, 0)]), None);

        assert!(bus.take_drive_activity().is_idle());
    }

    /// Sector 1 is on the track in FM and in MFM. Each command reads and writes
    /// the copy of its recording mode. READ ID and READ TRACK pass the sectors of
    /// the other mode.
    #[test]
    fn mixed_track_answers_in_the_recording_mode_of_the_command() {
        let mut fm_sector = sector(1, 3, 0x40);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let mut bus = bus_with_disk(image_with_sectors(
            "MIXED",
            vec![fm_sector, sector(1, 3, 0x80), sector(2, 3, 0xC0)],
        ));
        specify_non_dma_mode(&mut bus);

        for (mode, records, first_values) in [
            (0x00, [1, 1, 1], vec![0x40]),
            (0x40, [1, 2, 1], vec![0x80, 0xC0]),
        ] {
            bus.fdc.state.crcn = 0;
            for record in records {
                bus.fdc_write(0xDD, mode | 0x0A);
                bus.fdc_write(0xDD, 0x00);
                assert_eq!(
                    read_result(&mut bus),
                    [0, 0, 0, 0, 0, record, SIZE_CODE_256]
                );
            }
            // READ DATA of sector 1 and READ TRACK of up to 3 sectors.
            for (command, end_of_track, sectors) in [(0x06, 1, 1), (0x02, 3, first_values.len())] {
                bus.fdc_write(0xDD, mode | command);
                for byte in [0, 0, 0, 1, SIZE_CODE_256, end_of_track, 0x1B, 0xFF] {
                    bus.fdc_write(0xDD, byte);
                }
                for &first_value in &first_values[..sectors] {
                    let data: Vec<u8> = (0..SECTOR_SIZE)
                        .map(|_| read_ready_byte(&mut bus))
                        .collect();
                    assert_sector_pattern(&data, first_value);
                }
                assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
            }
        }

        write_sector_one(&mut bus, 0x11);
        let data = |slot| &bus.floppy.sector_at_index(0, 0, slot).unwrap().data;
        assert_sector_pattern(data(0), 0x40);
        assert_sector_pattern(data(1), 0x11);
    }
}
