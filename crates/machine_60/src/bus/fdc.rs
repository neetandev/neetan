//! Built-in (non-intelligent) uPD765A FDC, driven by the main CPU.
//!
//! The PC-6601 and the PC-6601SR wire a uPD765A straight to the main Z80. In
//! non-DMA mode the CPU transfers each byte through the data register (port
//! 0xDD). In DMA mode the FDC transfers its bytes to and from the
//! [`super::sector_buffer::SectorBuffer`]. The CPU fills the buffer before a
//! command that writes and reads it after a command that reads. This layer
//! resolves sectors against the mounted image, paces bytes at the data rate via
//! [`Event60::FdcDrqByte`], and finalizes commands. The CPU polls the FDC
//! interrupt line at port 0xB2.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::d88::SectorDefect,
    upd765a_fdc::{
        FdcAction, FdcCommand, ST0_NOT_READY, ST1_END_OF_CYLINDER, ST1_MISSING_ADDRESS_MARK,
        ST1_NOT_WRITABLE, ST2_CONTROL_MARK, SectorCommand, SectorOutcome, sector_outcome,
    },
};

use super::{FDC_FORCED_READY, OPEN_BUS, Pc6000Bus};
use crate::scheduler::Event60;

/// Delay (main-clock units) before a seek/recalibrate raises its completion
/// interrupt, modelling the head-settle latency the disk BIOS expects before it
/// issues Sense Interrupt Status.
const SEEK_INTERRUPT_DELAY_CYCLES: u64 = 2000;

/// Number of ID bytes that FORMAT TRACK takes for each sector: C, H, R and N.
const FORMAT_ID_SIZE: usize = 4;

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
}}

impl<T: TraceSink> Pc6000Bus<T> {
    /// Returns the FDC interrupt request line: set during the result phase,
    /// after a seek or a recalibrate, and while a non-DMA data byte is due.
    pub(super) fn fdc_interrupt_line(&self) -> bool {
        self.fdc.state.interrupt_pending || (self.fdc.state.nd && self.fdc.pio_byte_ready())
    }

    /// Reads a built-in FDC port (0xB2 interrupt line, 0xD0-0xD3 sector buffer,
    /// 0xD4 motor, 0xDC MSR, 0xDD data).
    /// Only the internal interface is implemented; the external intelligent unit
    /// reports absent so the BIOS falls back to the built-in drive.
    pub(super) fn fdc_read(&mut self, port: u16) -> u8 {
        match port & 0xFF {
            0xB2 => u8::from(self.fdc_interrupt_line()),
            _ if self.fdc_external_selected => OPEN_BUS,
            0xD0..=0xD3 => self.sector_buffer.read(port),
            // Motor status line (active low); the reference returns zero.
            0xD4 => 0x00,
            0xDC => self.fdc.read_status(),
            0xDD => self.read_fdc_data(),
            _ => OPEN_BUS,
        }
    }

    /// Writes a built-in FDC port (0xB1 interface select, 0xD0-0xD3 sector
    /// buffer, 0xD6 motor, 0xDA block count, 0xDD data).
    pub(super) fn fdc_write(&mut self, port: u16, value: u8) {
        match port & 0xFF {
            0xB1 => self.fdc_external_selected = value & 0x04 != 0,
            _ if self.fdc_external_selected => {}
            0xD0..=0xD3 => self.sector_buffer.write(port, value),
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
            0xDA => self.sector_buffer.write_block_count(value),
            0xDD => self.write_fdc_data(value),
            _ => {}
        }
    }

    /// Reads an FDC data byte (port 0xDD), then advances the PIO read sequence.
    /// The data register gives the CPU no byte while a DMA transfer runs.
    fn read_fdc_data(&mut self) -> u8 {
        if self.fdc.execution_active() {
            return OPEN_BUS;
        }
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
    /// data byte during a write/format/SCAN execution phase. The data register
    /// takes no byte of the CPU while a DMA transfer runs.
    fn write_fdc_data(&mut self, value: u8) {
        if self.fdc.execution_active() {
            return;
        }
        let was_pio_write = self.fdc.pio_active() && !self.fdc.state.exec_reading;
        let action = self.fdc.write_data(value);
        if was_pio_write {
            if self.fdc.pio_sector_done() {
                self.finish_write_sector();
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
            FdcAction::StartReadData => self.start_read(),
            FdcAction::StartWriteData => self.start_write(),
            FdcAction::StartReadId => self.handle_read_id(),
            FdcAction::StartFormatTrack => self.start_format(),
            FdcAction::StartScan => self.start_scan(),
        }
    }

    /// Goes on with the next sector when the current one is done. Then releases
    /// the next PIO byte slot or transfers the next DMA byte.
    pub(super) fn on_fdc_drq_byte(&mut self) {
        let transfer_active = self.fdc.pio_active() || self.fdc.execution_active();
        if transfer_active && self.fdc.execution_sector_done() {
            if self.fdc.state.active_command == FdcCommand::WriteData {
                self.advance_write_sector();
            } else if self.fdc.state.active_command == FdcCommand::Scan {
                self.advance_scan();
            } else if self.fdc.state.exec_reading {
                self.advance_read();
            }
        }
        if self.fdc.execution_active() {
            self.transfer_buffer_byte();
        } else {
            self.fdc.pio_release_byte();
        }
    }

    fn schedule_drq_byte(&mut self) {
        self.scheduler.schedule(
            Event60::FdcDrqByte,
            self.current_cycle + self.fdc_drq_byte_cycles,
        );
    }

    /// Starts the buffer transfer of a command. A DMA transfer without a block
    /// has its terminal count from the start.
    fn begin_buffer_transfer(&mut self) {
        self.sector_buffer.begin_transfer();
        if !self.fdc.state.nd && self.sector_buffer.transfer_complete() {
            self.fdc.signal_terminal_count();
        }
    }

    /// Ends a read or write command after its current sector at the terminal
    /// count or at EOT, with the given status bits. In DMA mode EOT without a
    /// terminal count is the error End of Cylinder, and C keeps its value.
    /// Returns `false` when more sectors follow.
    fn end_after_sector(&mut self, st1: u8, st2: u8) -> bool {
        let at_last_sector = self.fdc.at_last_sector();
        if self.fdc.state.tc || (at_last_sector && self.fdc.state.nd) {
            self.fdc.advance_sector();
            self.fdc.complete_success_with_status(st1, st2);
            return true;
        }
        if at_last_sector {
            if self.fdc.state.mt {
                self.fdc.state.h ^= 1;
                self.fdc.state.r = 1;
            }
            self.fdc.complete_error(0, st1 | ST1_END_OF_CYLINDER, st2);
        }
        at_last_sector
    }

    /// Transfers one byte between the FDC and the sector buffer. The terminal
    /// count of the buffer ends the transfer. The FDC then reads the rest of the
    /// sector without a transfer or fills it with zeros. A SCAN ends at once.
    fn transfer_buffer_byte(&mut self) {
        if self.fdc.execution_sector_done() {
            return;
        }
        let transfer_ended = self.fdc.state.tc;
        if self.fdc.state.exec_reading {
            let value = self.fdc.read_data();
            if !transfer_ended {
                self.sector_buffer.store_next(value);
            }
        } else {
            let value = if transfer_ended {
                0
            } else {
                self.sector_buffer.fetch_next()
            };
            self.fdc.write_data(value);
        }
        if !transfer_ended && self.sector_buffer.transfer_complete() {
            self.fdc.signal_terminal_count();
        }

        let scan_ended = self.fdc.state.active_command == FdcCommand::Scan && self.fdc.state.tc;
        if !self.fdc.execution_sector_done() && !scan_ended {
            self.schedule_drq_byte();
        } else if self.fdc.state.exec_reading {
            self.finish_read_sector();
        } else {
            self.finish_write_sector();
        }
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

    /// Starts a READ DATA, a READ DELETED DATA or a READ TRACK.
    fn start_read(&mut self) {
        self.begin_buffer_transfer();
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

    /// Loads the sector named by the current FDC C/H/R/N into the FIFO,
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
                if self.end_after_sector(0, 0) {
                    return ReadLoad::Done;
                }
                self.fdc.advance_sector();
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
            self.fdc.begin_execution_read(data);
        }
        if data.is_empty() {
            self.schedule_drq_byte();
        }
    }

    /// Ends the read command when the current sector is its last one or the
    /// terminal count is active, applying any deleted-mark / CRC status.
    /// Returns `false` when more sectors follow.
    fn end_read_at_final_sector(&mut self) -> bool {
        if self.fdc.is_read_track() {
            if self.fdc_read.phys_remaining > 1 && !self.fdc.state.tc {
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
        self.end_after_sector(end.st1, end.st2)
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
            self.advance_read_sector();
        }
    }

    /// Advances C/H/R and loads the next READ DATA sector.
    fn advance_read_sector(&mut self) {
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
    /// regardless of the requested C/H/R. In DMA mode the command reads as many
    /// sectors as EOT names and goes around the track again when it has fewer.
    fn start_read_track(&mut self, drive: usize) {
        let available = self.read_track_slots(drive).len();
        let count = if self.fdc.state.nd {
            usize::from(self.fdc.state.eot).min(available)
        } else {
            usize::from(self.fdc.state.eot.wrapping_sub(1)) + 1
        };
        if count == 0 || available == 0 {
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

    /// Returns the slots of the sectors that READ TRACK transfers, in the order
    /// from the index.
    fn read_track_slots(&self, drive: usize) -> Vec<usize> {
        self.floppy.drive(drive).map_or_else(Vec::new, |image| {
            image.slots_in_mode_from_index(self.fdc.current_track_index(), self.fdc.state.mf)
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
        let drive = self.fdc.current_drive();
        let available = self.read_track_slots(drive).len().max(1);
        self.fdc_read.phys_index = (self.fdc_read.phys_index + 1) % available;
        if !self.load_read_track_sector(drive) {
            self.complete_read_track();
        }
    }

    /// Finalizes a READ TRACK, reporting any CRC / missing-mark errors seen. In
    /// DMA mode the terminal count ends it normally, and the last sector without
    /// a terminal count is the error End of Cylinder.
    fn complete_read_track(&mut self) {
        let st1 = self.fdc_read.track_st1;
        let st2 = self.fdc_read.track_st2;
        if self.fdc.state.tc {
            self.fdc.advance_sector();
            self.fdc.complete_success_with_status(st1, st2);
        } else if !self.fdc.state.nd {
            self.fdc.complete_error(0, st1 | ST1_END_OF_CYLINDER, st2);
        } else if st1 != 0 || st2 & !ST2_CONTROL_MARK != 0 {
            self.fdc.complete_error(0, st1, st2);
        } else {
            self.fdc.complete_success_with_status(st1, st2);
        }
    }

    /// Starts a WRITE DATA or a WRITE DELETED DATA.
    fn start_write(&mut self) {
        self.begin_buffer_transfer();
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
            self.begin_write_transfer(sector_size);
        }
        found
    }

    /// Arms the FIFO to take `length` bytes in the transfer mode of the FDC.
    fn begin_write_transfer(&mut self, length: usize) {
        if self.fdc.state.nd {
            self.fdc.begin_pio_write(length);
        } else {
            self.fdc.begin_execution_write(length);
        }
    }

    /// Goes on with the write sector after a finished one.
    fn advance_write_sector(&mut self) {
        self.fdc.advance_sector();
        let drive = self.fdc.current_drive();
        if !self.begin_current_write_sector(drive) {
            self.complete_missing_sector(drive);
        }
    }

    /// Starts a SCAN. The compare bytes come from the CPU in non-DMA mode and
    /// from the sector buffer in DMA mode.
    fn start_scan(&mut self) {
        self.begin_buffer_transfer();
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
        if self.fdc.state.nd {
            self.fdc.begin_pio_scan_sector(&data);
        } else {
            self.fdc.begin_scan_sector(&data);
        }
        true
    }

    /// Goes on with the next SCAN sector on a DRQ tick. The next tick ends a
    /// sector without data.
    fn advance_scan(&mut self) {
        if self.fdc.state.tc || self.fdc.scan_ends_at_sector() {
            self.fdc.complete_scan();
            return;
        }
        self.fdc.advance_scan_sector();
        let drive = self.fdc.current_drive();
        if self.begin_current_scan_sector(drive) && self.fdc.execution_sector_done() {
            self.schedule_drq_byte();
        }
    }

    /// Handles a full write sector: persist it, then finish at the terminal
    /// count or at EOT. A compared SCAN sector can end its command. The next DRQ
    /// tick goes on with the next sector.
    fn finish_write_sector(&mut self) {
        if self.fdc.state.active_command == FdcCommand::Scan {
            if self.fdc.state.tc || self.fdc.scan_ends_at_sector() {
                self.fdc.complete_scan();
            } else {
                self.schedule_drq_byte();
            }
            return;
        }
        self.flush_write_sector();
        if self.fdc.state.active_command == FdcCommand::FormatTrack {
            return;
        }
        if !self.end_after_sector(0, 0) {
            self.schedule_drq_byte();
        }
    }

    /// Persists the accumulated write bytes to the target sector.
    fn flush_write_sector(&mut self) {
        if self.fdc.state.active_command == FdcCommand::FormatTrack {
            self.flush_format();
            return;
        }
        let drive = self.fdc.current_drive();
        let found = self.fdc.command_sector_slot(self.floppy.drive(drive));
        let data = self.fdc.execution_write_buf().to_vec();
        let deleted_mark = self.fdc.is_write_deleted();
        if let Some((track_index, slot)) = found {
            self.floppy
                .write_sector_at(drive, track_index, slot, &data, deleted_mark);
        }
    }

    /// Starts a FORMAT TRACK. It takes the four ID bytes (C, H, R, N) of each
    /// sector.
    fn start_format(&mut self) {
        self.begin_buffer_transfer();
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        let sector_count = self.fdc.state.eot as usize;
        self.begin_write_transfer(sector_count * FORMAT_ID_SIZE);
        self.schedule_drq_byte();
    }

    /// Builds the track from the transferred ID bytes and formats it.
    fn flush_format(&mut self) {
        let drive = self.fdc.current_drive();
        let track_index = self.fdc.current_track_index();
        let data_n = self.fdc.state.n;
        let fill_byte = self.fdc.state.dtl;
        let mfm = self.fdc.state.mf;
        let ids = self.fdc.execution_write_buf().to_vec();
        let mut chrn: Vec<(u8, u8, u8, u8)> = Vec::with_capacity(ids.len() / FORMAT_ID_SIZE);
        for entry in ids.as_chunks::<FORMAT_ID_SIZE>().0 {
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
        upd765a_fdc::{FdcPhase, ST1_END_OF_CYLINDER},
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
            data[address] = bus.fdc_read(((address as u16) << 8) | port);
        }
        data
    }

    /// Writes a pattern that starts at `first_value` to a buffer page.
    fn fill_page(bus: &mut Pc6000Bus, port: u16, first_value: u8) {
        for address in 0..SECTOR_SIZE {
            bus.fdc_write(
                ((address as u16) << 8) | port,
                first_value.wrapping_add(address as u8),
            );
        }
    }

    /// Writes a data command for drive 0, head 0 with 256-byte sectors.
    fn issue_command(bus: &mut Pc6000Bus, command: u8, cylinder: u8, record: u8, eot: u8) {
        for byte in [
            command,
            0x00,
            cylinder,
            0x00,
            record,
            SIZE_CODE_256,
            eot,
            0x14,
            0xFF,
        ] {
            bus.fdc_write(0xDD, byte);
        }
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
        bus.fdc_write(0xDA, 0x0E);
        issue_read(&mut bus, 1);

        assert_eq!(bus.fdc_read(0xDD), OPEN_BUS);

        pump_until_result_phase(&mut bus, 1);

        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(result[5], 1, "result reports the last sector read");

        let data = read_dma_sector(&mut bus, 0xD0);
        assert_sector_pattern(&data, 0x10);
    }

    #[test]
    fn dma_mode_read_buffers_sectors_on_consecutive_ports() {
        let mut bus = bus_with_disk(image_with_sectors(
            "DMA2",
            vec![sector(1, 2, 0x00), sector(2, 2, 0x80)],
        ));
        specify_dma_mode(&mut bus);
        bus.fdc_write(0xDA, 0x0D);
        issue_read(&mut bus, 2);

        pump_until_result_phase(&mut bus, 2);

        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0xC0, 0x00, "normal termination");
        assert_eq!(result[3..6], [1, 0, 1], "C/H/R name the next cylinder");

        let first_sector = read_dma_sector(&mut bus, 0xD0);
        let second_sector = read_dma_sector(&mut bus, 0xD1);
        assert_sector_pattern(&first_sector, 0x00);
        assert_sector_pattern(&second_sector, 0x80);
        assert_eq!(read_dma_sector(&mut bus, 0xD2), [0; SECTOR_SIZE]);
    }

    /// The CPU fills the pages before WRITE DATA. The block count ends the
    /// command after two sectors, and the other sectors keep their data.
    #[test]
    fn dma_mode_write_takes_the_pages_and_ends_at_the_block_count() {
        for command in [0x45, 0x49] {
            let sectors = (1..=4).map(|record| sector(record, 4, record)).collect();
            let mut bus = bus_with_disk(image_with_sectors("WRITE", sectors));
            specify_dma_mode(&mut bus);
            fill_page(&mut bus, 0xD0, 0xA0);
            fill_page(&mut bus, 0xD1, 0xC0);
            bus.fdc_write(0xDA, 0x0D);
            issue_command(&mut bus, command, 0, 2, 16);
            bus.fdc_write(0xDD, 0x5A);
            pump_until_result_phase(&mut bus, 2);

            assert!(bus.fdc_interrupt_line());
            assert_eq!(read_result(&mut bus), [0, 0, 0, 0, 0, 4, SIZE_CODE_256]);
            for (slot, first_value) in [1, 0xA0, 0xC0, 4].into_iter().enumerate() {
                let sector = bus.floppy.sector_at_index(0, 0, slot).unwrap();
                assert_sector_pattern(&sector.data, first_value);
                assert_eq!(
                    sector.has_deleted_mark(),
                    command == 0x49 && matches!(slot, 1 | 2)
                );
            }
        }
    }

    #[test]
    fn dma_mode_read_ends_at_the_block_count() {
        let mut bus = dma_bus_with_16_sectors();
        fill_page(&mut bus, 0xD1, 0x77);
        bus.fdc_write(0xDA, 0x0E);
        issue_command(&mut bus, 0x46, 0, 5, 16);
        pump_until_result_phase(&mut bus, 1);

        assert_eq!(read_result(&mut bus), [0, 0, 0, 0, 0, 6, SIZE_CODE_256]);
        assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 5);
        assert_sector_pattern(&read_dma_sector(&mut bus, 0xD1), 0x77);
    }

    /// The terminal count comes in the middle of a 512-byte sector. A write
    /// fills the rest with zeros, and a read leaves the next page as it is.
    #[test]
    fn terminal_count_inside_a_sector_ends_the_transfer() {
        let mut long_sector = sector(1, 1, 0x11);
        long_sector.size_code = 2;
        long_sector.data = vec![0x11; 2 * SECTOR_SIZE];
        let mut bus = bus_with_disk(image_with_sectors("LONG", vec![long_sector]));
        specify_dma_mode(&mut bus);
        bus.fdc_write(0xDA, 0x0E);
        for (command, expected_page_1) in [(0x45, 0x80), (0x46, 0x33)] {
            fill_page(&mut bus, 0xD0, 0x40);
            fill_page(&mut bus, 0xD1, expected_page_1);
            for byte in [command, 0, 0, 0, 1, 2, 1, 0x14, 0xFF] {
                bus.fdc_write(0xDD, byte);
            }
            pump_until_result_phase(&mut bus, 2);
            assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
            assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 0x40);
            assert_sector_pattern(&read_dma_sector(&mut bus, 0xD1), expected_page_1);
        }
        let data = &bus.floppy.sector_at_index(0, 0, 0).unwrap().data;
        assert_sector_pattern(&data[..SECTOR_SIZE], 0x40);
        assert_eq!(data[SECTOR_SIZE..], [0; SECTOR_SIZE]);
    }

    /// Builds a bus in DMA mode with sectors 1 to 16 of cylinder 0. The data of
    /// each sector starts with its record number.
    fn dma_bus_with_16_sectors() -> Pc6000Bus {
        let sectors = (1..=16).map(|record| sector(record, 16, record)).collect();
        let mut bus = bus_with_disk(image_with_sectors("SIXTEEN", sectors));
        specify_dma_mode(&mut bus);
        bus
    }

    /// The ROM verifies a copy of the file allocation table with a block count
    /// of zero. The command checks one sector and leaves the pages as they are.
    #[test]
    fn zero_blocks_verify_one_sector() {
        for (bad_record, bad_status, expected) in [
            (None, 0, [0, 0, 0, 0, 0, 16]),
            (Some(16), D88_STATUS_DATA_CRC_ERROR, [0, 0, 0, 0, 0, 16]),
            (
                Some(15),
                D88_STATUS_DATA_CRC_ERROR,
                [0x40, 0x20, 0x20, 0, 0, 15],
            ),
        ] {
            let mut sectors: Vec<D88Sector> =
                (1..=16).map(|record| sector(record, 16, record)).collect();
            for sector in &mut sectors {
                if Some(sector.record) == bad_record {
                    sector.status = bad_status;
                }
            }
            let mut bus = bus_with_disk(image_with_sectors("VERIFY", sectors));
            specify_dma_mode(&mut bus);
            fill_page(&mut bus, 0xD0, 0x55);
            fill_page(&mut bus, 0xD1, 0x66);
            bus.fdc_write(0xDA, 0x0F);
            issue_command(&mut bus, 0x46, 0, 15, 16);
            pump_until_result_phase(&mut bus, 1);
            assert_eq!(read_result(&mut bus)[..6], expected, "{bad_record:?}");
            assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 0x55);
            assert_sector_pattern(&read_dma_sector(&mut bus, 0xD1), 0x66);
        }
    }

    #[test]
    fn zero_blocks_verify_passes_with_the_next_sector_missing() {
        let sectors = (1..=15).map(|record| sector(record, 15, record)).collect();
        let mut bus = bus_with_disk(image_with_sectors("VERIFY", sectors));
        specify_dma_mode(&mut bus);
        bus.fdc_write(0xDA, 0x0F);
        issue_command(&mut bus, 0x46, 0, 15, 16);
        pump_until_result_phase(&mut bus, 1);
        assert_eq!(read_result(&mut bus)[..6], [0, 0, 0, 0, 0, 16]);

        issue_command(&mut bus, 0x46, 0, 16, 16);
        assert_eq!(read_result(&mut bus)[..2], [0x40, 0x04]);
    }

    /// The terminal count is active before the first byte. WRITE DATA records
    /// zeros in one sector, and FORMAT TRACK records zeros in the sector IDs.
    #[test]
    fn zero_blocks_write_and_format_record_zeros() {
        let mut bus = dma_bus_with_16_sectors();
        fill_page(&mut bus, 0xD0, 0x55);
        bus.fdc_write(0xDA, 0x0F);
        issue_command(&mut bus, 0x45, 0, 2, 16);
        pump_until_result_phase(&mut bus, 1);
        assert_eq!(read_result(&mut bus)[..6], [0, 0, 0, 0, 0, 3]);
        let written = bus.floppy.sector_at_index(0, 0, 1).unwrap();
        assert_eq!(written.data, [0; SECTOR_SIZE]);
        let next = bus.floppy.sector_at_index(0, 0, 2).unwrap();
        assert_sector_pattern(&next.data, 3);

        for byte in [0x4D, 0x00, SIZE_CODE_256, 2, 0x33, 0xE5] {
            bus.fdc_write(0xDD, byte);
        }
        pump_until_result_phase(&mut bus, 1);
        assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
        assert_eq!(bus.floppy.sector_count(0, 0), 2);
        let formatted = bus.floppy.sector_at_index(0, 0, 0).unwrap();
        assert_eq!(
            (formatted.cylinder, formatted.head, formatted.record),
            (0, 0, 0)
        );
    }

    /// A transfer of 15 blocks wraps in the four pages. Blocks 13 to 15 stay in
    /// pages 0 to 2, and block 12 stays in page 3.
    #[test]
    fn fifteen_blocks_wrap_in_the_pages() {
        let mut bus = dma_bus_with_16_sectors();
        bus.fdc_write(0xDA, 0x00);
        issue_command(&mut bus, 0x46, 0, 1, 16);
        pump_until_result_phase(&mut bus, 15);
        assert_eq!(read_result(&mut bus)[..6], [0, 0, 0, 0, 0, 16]);
        for (port, record) in (0xD0..).zip([13, 14, 15, 12]) {
            assert_sector_pattern(&read_dma_sector(&mut bus, port), record);
        }
    }

    /// Four blocks from sector 15 reach EOT after two sectors. Two blocks bring
    /// the terminal count with the last byte of the sector at EOT.
    #[test]
    fn end_of_track_without_a_terminal_count_is_an_error() {
        for command in [0x46, 0x45] {
            for (block_count_latch, expected) in [
                (0x0B, [0x40, ST1_END_OF_CYLINDER, 0, 0, 0, 16]),
                (0x0D, [0, 0, 0, 1, 0, 1]),
            ] {
                let mut bus = dma_bus_with_16_sectors();
                for (page, first_value) in (0xD0..).zip([0x20, 0x30, 0x40, 0x50]) {
                    fill_page(&mut bus, page, first_value);
                }
                bus.fdc_write(0xDA, block_count_latch);
                issue_command(&mut bus, command, 0, 15, 16);
                pump_until_result_phase(&mut bus, 2);
                assert_eq!(read_result(&mut bus)[..6], expected, "{command:#04X}");

                let first_values = if command == 0x46 {
                    [15, 16]
                } else {
                    [0x20, 0x30]
                };
                for (slot, first_value) in (14..).zip(first_values) {
                    let sector = bus.floppy.sector_at_index(0, 0, slot).unwrap();
                    assert_sector_pattern(&sector.data, first_value);
                }
                for (port, first_value) in (0xD0..).zip(first_values) {
                    assert_sector_pattern(&read_dma_sector(&mut bus, port), first_value);
                }
                assert_sector_pattern(&read_dma_sector(&mut bus, 0xD2), 0x40);
            }
        }
    }

    /// READ TRACK of a track with two sectors. The terminal count ends it
    /// normally. Without one it reads EOT sectors, around the track again.
    #[test]
    fn read_track_ends_at_the_terminal_count_or_after_eot_sectors() {
        for (block_count_latch, pages, expected) in [
            (0x0F, vec![], [0, 0, 0, 0, 0, 2]),
            (0x0E, vec![0x10], [0, 0, 0, 0, 0, 2]),
            (0x0D, vec![0x10, 0x20], [0, 0, 0, 0, 0, 3]),
            (
                0x0B,
                vec![0x10, 0x20, 0x10],
                [0x40, ST1_END_OF_CYLINDER, 0, 0, 0, 1],
            ),
        ] {
            let mut bus = bus_with_disk(image_with_sectors(
                "TRACK",
                vec![sector(1, 2, 0x10), sector(2, 2, 0x20)],
            ));
            specify_dma_mode(&mut bus);
            bus.fdc_write(0xDA, block_count_latch);
            issue_command(&mut bus, 0x42, 0, 1, 3);
            pump_until_result_phase(&mut bus, pages.len().max(1));
            assert_eq!(
                read_result(&mut bus)[..6],
                expected,
                "{block_count_latch:#04X}"
            );
            for (port, &first_value) in (0xD0..).zip(&pages) {
                assert_sector_pattern(&read_dma_sector(&mut bus, port), first_value);
            }
            let unused_page = 0xD0 + pages.len() as u16;
            assert_eq!(read_dma_sector(&mut bus, unused_page), [0; SECTOR_SIZE]);
        }
    }

    /// READ TRACK of a rotated track begins with the sector after the index.
    #[test]
    fn read_track_of_a_rotated_track_begins_at_the_index() {
        let mut bus = bus_with_disk(image_with_sectors(
            "TRACK",
            vec![sector(2, 2, 0x20), sector(3, 2, 0x30), sector(1, 2, 0x10)],
        ));
        specify_dma_mode(&mut bus);
        bus.fdc_write(0xDA, 0x0D);
        issue_command(&mut bus, 0x42, 0, 1, 3);
        pump_until_result_phase(&mut bus, 2);
        assert_eq!(read_result(&mut bus)[..6], [0, 0, 0, 0, 0, 3]);
        assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 0x10);
        assert_sector_pattern(&read_dma_sector(&mut bus, 0xD1), 0x20);
    }

    /// The terminal count ends SCAN EQUAL with the verdict of the current
    /// sector. A SCAN that reaches EOT without a hit ends normally.
    #[test]
    fn scan_ends_at_the_terminal_count() {
        for (block_count_latch, size_code, end_of_track, first_value, expected) in [
            (0x0F, SIZE_CODE_256, 3, 1, [0, 0, 0x04, 0, 0, 1]),
            (0x0E, SIZE_CODE_256, 3, 1, [0, 0, 0x08, 0, 0, 1]),
            (0x0E, SIZE_CODE_256, 3, 9, [0, 0, 0x04, 0, 0, 2]),
            (0x0D, SIZE_CODE_256, 3, 9, [0, 0, 0x04, 0, 0, 3]),
            (0x0B, SIZE_CODE_256, 3, 9, [0, 0, 0x04, 1, 0, 1]),
            (0x0E, 2, 3, 1, [0, 0, 0x04, 0, 0, 1]),
        ] {
            let sectors = (1..=3)
                .map(|record| {
                    let mut sector = sector(record, 3, record);
                    sector.size_code = size_code;
                    sector.data = sector.data.repeat(usize::from(size_code));
                    sector
                })
                .collect();
            let mut bus = bus_with_disk(image_with_sectors("SCAN", sectors));
            specify_dma_mode(&mut bus);
            for page in 0xD0..=0xD3 {
                fill_page(&mut bus, page, first_value);
            }
            bus.fdc_write(0xDA, block_count_latch);
            for byte in [0x51, 0, 0, 0, 1, size_code, end_of_track, 0x1B, 1] {
                bus.fdc_write(0xDD, byte);
            }
            pump_until_result_phase(&mut bus, 3);
            assert_eq!(
                read_result(&mut bus)[..6],
                expected,
                "{block_count_latch:#04X} {size_code} {first_value}"
            );
        }
    }

    /// The CPU puts the ID bytes of 16 sectors into page 0 before FORMAT TRACK.
    #[test]
    fn dma_mode_format_takes_the_sector_ids_from_the_first_page() {
        let mut bus = bus_with_disk(image_with_sectors("FORMAT", vec![sector(1, 1, 0)]));
        specify_dma_mode(&mut bus);
        for byte in [0x0F, 0x00, 0x03] {
            bus.fdc_write(0xDD, byte);
        }
        pump_next_event(&mut bus);
        let identifiers = (1..=16u8).flat_map(|record| [3, 0, record, SIZE_CODE_256]);
        for (address, value) in (0u16..).zip(identifiers) {
            bus.fdc_write((address << 8) | 0xD0, value);
        }
        bus.fdc_write(0xDA, 0x0E);
        for byte in [0x4D, 0x00, SIZE_CODE_256, 16, 0x33, 0xE5] {
            bus.fdc_write(0xDD, byte);
        }
        pump_until_result_phase(&mut bus, 1);

        assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
        assert_eq!(bus.floppy.sector_count(0, 6), 16);
        for slot in 0..16 {
            let sector = bus.floppy.sector_at_index(0, 6, slot).unwrap();
            assert_eq!(
                (sector.cylinder, sector.head, sector.size_code),
                (3, 0, SIZE_CODE_256)
            );
            assert_eq!(usize::from(sector.record), slot + 1);
            assert_eq!(sector.data, [0xE5; SECTOR_SIZE]);
        }
    }

    /// The PC-6601SR steps its 80-cylinder drive twice for each cylinder of a
    /// 40-cylinder disk. The sector ID names the cylinder of the disk.
    #[test]
    fn doubled_seek_reads_a_40_cylinder_disk() {
        for media_type in [D88MediaType::Disk2D, D88MediaType::Disk1D] {
            let tracks = (0..80)
                .map(|track| {
                    (track % 2 == 0).then(|| {
                        let mut sector = sector(1, 1, track);
                        sector.cylinder = track / 2;
                        vec![sector]
                    })
                })
                .collect();
            let disk = D88Disk::from_tracks(String::from("40"), false, media_type, tracks);
            let image = FloppyImage::from_d88(D88Disk::from_bytes(&disk.to_bytes()).unwrap());
            let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601Sr, 48_000);
            bus.scheduler.cancel(Event60::Vrtc);
            bus.scheduler.cancel(Event60::KeyScan);
            bus.scheduler.cancel(Event60::Scanline);
            bus.insert_floppy(0, image, None);
            bus.fdc_write(0xD6, 0x00);
            specify_dma_mode(&mut bus);
            bus.fdc_write(0xDA, 0x0E);
            for cylinder in [0, 1, 18, 39] {
                for byte in [0x0F, 0x00, cylinder * 2] {
                    bus.fdc_write(0xDD, byte);
                }
                while !bus.fdc_interrupt_line() {
                    pump_next_event(&mut bus);
                }
                bus.fdc_write(0xDD, 0x08);
                assert_eq!(
                    [bus.fdc_read(0xDD), bus.fdc_read(0xDD)],
                    [0x20, cylinder * 2]
                );
                issue_command(&mut bus, 0x46, cylinder, 1, 16);
                pump_until_result_phase(&mut bus, 1);
                assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
                assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), cylinder * 2);
            }
        }
    }

    #[test]
    fn state_restore_goes_on_with_a_dma_transfer() {
        let mut bus = bus_with_disk(image_with_sectors("STATE", vec![sector(1, 1, 0x10)]));
        specify_dma_mode(&mut bus);
        bus.fdc_write(0xDA, 0x0E);
        issue_read(&mut bus, 16);
        for _ in 0..100 {
            pump_next_event(&mut bus);
        }
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        pump_until_result_phase(&mut bus, 1);
        read_result(&mut bus);
        fill_page(&mut bus, 0xD0, 0x99);

        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        pump_until_result_phase(&mut bus, 1);
        assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
        assert_sector_pattern(&read_dma_sector(&mut bus, 0xD0), 0x10);
    }

    #[test]
    fn external_interface_select_hides_the_sector_buffer() {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601Sr, 48_000);
        bus.fdc_write(0x12D0, 0x55);
        bus.fdc_write(0xB1, 0xF7);
        bus.fdc_write(0x12D0, 0xAA);
        assert_eq!(bus.fdc_read(0x12D0), OPEN_BUS);
        bus.fdc_write(0xB1, 0xF3);
        assert_eq!(bus.fdc_read(0x12D0), 0x55);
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
                bus.fdc_write(0xDA, 0x0D);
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
    /// empty sector like one with data in both transfer modes. The block count
    /// of the DMA mode is past EOT, and a sector at EOT ends with End of
    /// Cylinder.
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
                let expected_result = if dma_mode && expected_result[0] == 0 {
                    [0x40, ST1_END_OF_CYLINDER, 0, 0, 0, end_of_track]
                } else {
                    expected_result
                };
                assert_eq!(read_result(&mut bus)[..6], expected_result);
                if dma_mode {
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
                if dma_mode {
                    for (page, &value) in (0xD0..).zip(&host) {
                        for address in 0..SECTOR_SIZE as u16 {
                            bus.fdc_write((address << 8) | page, value);
                        }
                    }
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
                if !dma_mode {
                    for &value in &host {
                        for _ in 0..SECTOR_SIZE {
                            while !bus.fdc.pio_byte_ready() {
                                pump_next_event(&mut bus);
                            }
                            bus.fdc_write(0xDD, value);
                        }
                    }
                }
                while bus.fdc.state.phase != FdcPhase::Result {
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
        bus.fdc_write(0xDA, 0x0E);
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
        bus.fdc_write(0xDA, 0x0D);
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
