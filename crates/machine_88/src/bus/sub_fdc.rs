//! Disk sub-CPU FDC orchestration: non-DMA (PIO) byte transfers.
//!
//! The PC80S31K disk unit drives its single uPD765A by programmed I/O: the sub
//! CPU moves each data byte through port 0xFB while polling the MSR, and
//! asserts terminal count through port 0xF8. The device is a passive byte FIFO
//! (see [`device::upd765a_fdc`]). This layer resolves sectors, paces bytes at
//! the data rate via `Event88::FdcDrqByte`, and finalizes commands.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy::D88MediaType,
    upd765a_fdc::{
        FdcAction, FdcCommand, FdcPhase, SECTOR_ID_DISTANCE_BYTES, ST0_NOT_READY,
        ST1_MISSING_ADDRESS_MARK, ST1_NOT_WRITABLE,
    },
};

use super::Pc8801Bus;
use crate::scheduler::Event88;

/// Delay (main-clock units) before a seek/recalibrate raises its completion
/// interrupt. Calibration item: models the head-settle latency the disk ROM
/// expects before issuing Sense Interrupt Status.
const SEEK_INTERRUPT_DELAY_CYCLES: u64 = 2000;

impl<T: TraceSink> Pc8801Bus<T> {
    /// Reads an FDC data byte (port 0xFB), then advances the PIO read sequence.
    pub(crate) fn read_fdc_data(&mut self) -> u8 {
        let value = self.fdc.read_data();
        if self.sector_search_active() {
            return value;
        }
        if self.fdc.pio_active() && self.fdc.state.exec_reading {
            if !self.fdc.pio_sector_done() {
                self.schedule_drq_byte();
            } else if self.fdc.end_command_at_sector() {
                return value;
            } else if self.fdc.at_last_sector() {
                // The CPU consumed the final byte of the last (EOT) sector: the
                // uPD765A terminates into the result phase at once, without a
                // further DRQ tick or a host terminal-count pulse. C/H/R name the
                // sector after the last one.
                self.fdc.advance_sector();
                self.fdc.complete_success();
            } else {
                self.schedule_drq_byte();
            }
        }
        value
    }

    /// Writes an FDC data byte (port 0xFB): a command/parameter byte, or a PIO
    /// data byte during a write/format/SCAN execution phase.
    pub(crate) fn write_fdc_data(&mut self, value: u8) {
        let was_pio_write = self.fdc.pio_active() && !self.fdc.state.exec_reading;
        let action = self.fdc.write_data(value);
        if self.sector_search_active() && was_pio_write {
            return;
        }
        if was_pio_write {
            if self.fdc.pio_sector_done() {
                self.advance_pio_write();
            } else {
                self.schedule_drq_byte();
            }
        } else {
            let context = TraceContext::sub_cpu(
                self.current_cycle,
                self.sub_cycle,
                Some(u64::from(self.sub_clock_hz())),
            );
            self.on_fdc_action(action, context);
        }
    }

    /// Dispatches the action returned by the FDC after a command is assembled.
    fn on_fdc_action(&mut self, action: FdcAction, context: TraceContext) {
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => {
                self.fdc.complete_seek_at_once(drive, target);
                // Defer the seek/recalibrate completion interrupt by the head-settle
                // delay, then raise it for the sub CPU to service.
                self.fdc.state.interrupt_pending = false;
                self.scheduler.schedule(
                    Event88::FdcSeekComplete,
                    self.current_cycle + SEEK_INTERRUPT_DELAY_CYCLES,
                );
                self.update_next_event_cycle();
            }
            FdcAction::StartReadData | FdcAction::StartScan => self.start_pio_read(context),
            FdcAction::StartWriteData => self.start_pio_write(context),
            FdcAction::StartReadId => self.handle_read_id(),
            FdcAction::StartFormatTrack => self.start_pio_format(),
        }
    }

    /// Releases the next PIO byte slot at a data-rate DRQ tick, or ends READ ID.
    pub(crate) fn on_fdc_drq_byte(&mut self, _fire_cycle: u64) {
        if self.read_id_active() {
            self.complete_read_id();
            return;
        }
        if self.fdc.pio_active()
            && self.fdc.state.active_command != FdcCommand::FormatTrack
            && self.fdc.pio_sector_done()
        {
            self.advance_pio_sector(TraceContext::scheduler_main(
                self.current_cycle,
                Some(u64::from(self.cpu_clock_hz())),
            ));
        }
        self.fdc.pio_release_byte();
    }

    /// Asserts the FDC terminal count (port 0xF8 read): ends the active PIO
    /// transfer and schedules the line to deassert after the TC pulse.
    pub(crate) fn assert_fdc_terminal_count(&mut self) {
        self.tc_active = true;
        self.fdc.signal_terminal_count();
        if self.fdc.pio_active() {
            self.end_pio_transfer();
        }
        // TC pulse width ~50 us.
        let pulse = (u64::from(self.clocks.main_clock_hz) / 20_000).max(1);
        self.scheduler
            .schedule(Event88::FdcTcClear, self.current_cycle + pulse);
        self.update_next_event_cycle();
    }

    fn schedule_drq_byte(&mut self) {
        self.scheduler.schedule(
            Event88::FdcDrqByte,
            self.current_cycle + self.drq_byte_cycles,
        );
        self.update_next_event_cycle();
    }

    /// Completes a data command issued to a drive with no disk. The PC80S31K
    /// forces the drive ready while the motor is driven, so the µPD765A does not
    /// report "not ready"; the read instead finds no address marks (ST1 MA),
    /// which N88 reads as "no bootable disk" and falls through to ROM BASIC.
    /// Only an unforced, genuinely idle drive returns "not ready".
    fn complete_no_disk(&mut self) {
        if self.fdc.forced_ready() {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        } else {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
        }
    }

    /// Starts READ DATA or SCAN.
    fn start_pio_read(&mut self, context: TraceContext) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        }
        self.start_pio_transfer(drive, context);
    }

    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize, context: TraceContext) {
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        if T::ENABLED
            && self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC88_FDC,
                action: trace_id::action::READ,
            })
        {
            self.tracer.trace(
                context,
                TraceEvent::Device(TraceDeviceEvent {
                    device: trace_id::device::PC88_FDC,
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
    }

    /// Starts the sector named by the current FDC C/H/R/N: loads the read
    /// sector into the PIO FIFO, arms the FIFO for the write sector or arms the
    /// comparison of a SCAN. A skipped sector takes no byte. Returns `false`
    /// when the command ended before the data field.
    fn begin_current_sector(&mut self, drive: usize, context: TraceContext) -> bool {
        let image = self.floppy.drive(drive);
        let Some((sector, outcome)) = self.fdc.command_sector(image) else {
            self.complete_missing_sector(drive);
            return false;
        };
        if self.fdc.state.active_command == FdcCommand::WriteData {
            let sector_size = self.fdc_sector_size();
            if !self.fdc.begin_sector(outcome) {
                return false;
            }
            self.fdc.begin_pio_write(sector_size);
            return true;
        }
        let data = outcome.read_data(sector);
        if !self.fdc.begin_sector(outcome) {
            return false;
        }
        self.floppy.record_drive_access();
        if self.fdc.state.active_command == FdcCommand::Scan {
            self.fdc.begin_pio_scan_sector(&data);
        } else {
            self.trace_fdc_read(drive, context);
            self.fdc.begin_pio_read(&data);
        }
        true
    }

    /// Ends a data command whose sector the disk does not have.
    fn complete_missing_sector(&mut self, drive: usize) {
        let (st1, st2) = self.fdc.missing_sector_status(self.floppy.drive(drive));
        self.fdc.complete_error(0, st1, st2);
    }

    /// Starts the sector named by the current FDC C/H/R/N when the command
    /// transfers its data. Starts the search for any other sector. Returns
    /// whether the transfer started.
    fn begin_sector_or_search(&mut self, drive: usize, context: TraceContext) -> bool {
        let image = self.floppy.drive(drive);
        match self.fdc.command_sector(image) {
            Some((_, outcome)) if outcome.transfers_data() => {
                self.begin_current_sector(drive, context)
            }
            Some(_) => {
                let cycles = self.drq_byte_cycles * SECTOR_ID_DISTANCE_BYTES;
                self.begin_sector_search(self.current_cycle + cycles);
                false
            }
            None => {
                self.begin_sector_search(self.second_index_pulse(drive));
                false
            }
        }
    }

    /// Returns the main-clock cycles of one revolution of a drive.
    fn revolution_cycles(&self, drive: usize) -> u64 {
        u64::from(self.clocks.main_clock_hz) * 60 / self.floppy_revolutions_per_minute(drive)
    }

    /// Returns the cycle of the second index pulse of a drive from now on.
    fn second_index_pulse(&self, drive: usize) -> u64 {
        let revolution_cycles = self.revolution_cycles(drive);
        self.current_cycle.next_multiple_of(revolution_cycles) + revolution_cycles
    }

    /// Starts a search that ends at `end_cycle`: at the ID field of a sector
    /// without a data transfer, or at the second index pulse for a sector the
    /// disk does not have. The FIFO is empty during the search, and the DRQ
    /// event fires at its end.
    fn begin_sector_search(&mut self, end_cycle: u64) {
        if self.fdc.state.exec_reading {
            self.fdc.begin_pio_read(&[]);
        } else {
            self.fdc.begin_pio_write(0);
        }
        self.scheduler.schedule(Event88::FdcDrqByte, end_cycle);
        self.update_next_event_cycle();
    }

    /// Returns whether a READ DATA, WRITE DATA or SCAN searches a sector. The data
    /// register requests no byte during the search.
    fn sector_search_active(&self) -> bool {
        self.fdc.pio_active()
            && self.fdc.state.exec_len == 0
            && self.fdc.state.active_command != FdcCommand::FormatTrack
    }

    /// Goes on with the next sector after a finished one, or ends the search
    /// for a sector. A latched terminal count ends the command at a found
    /// sector.
    fn advance_pio_sector(&mut self, context: TraceContext) {
        let drive = self.fdc.current_drive();
        let terminal_count = self.fdc.state.tc;
        if self.sector_search_active() {
            if !self.begin_current_sector(drive, context) {
                return;
            }
            if !terminal_count && !self.fdc.pio_sector_done() {
                return;
            }
        }
        if self.fdc.state.active_command == FdcCommand::Scan {
            self.advance_pio_scan(drive, context);
            return;
        }
        if self.fdc.end_command_at_sector() {
            return;
        }
        let ends_before_data = terminal_count && !self.fdc.state.sector_outcome.skipped;
        if ends_before_data || self.fdc.advance_sector() || terminal_count {
            self.fdc.complete_success();
        } else if self.begin_sector_or_search(drive, context) && self.fdc.pio_sector_done() {
            self.schedule_drq_byte();
        }
    }

    fn start_pio_write(&mut self, context: TraceContext) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        }
        self.start_pio_transfer(drive, context);
    }

    /// Ends a SCAN at the current sector or goes on with the next one. A
    /// latched terminal count ends the command at the first sector.
    fn advance_pio_scan(&mut self, drive: usize, context: TraceContext) {
        let outcome = self.fdc.state.sector_outcome;
        let terminal_count = self.fdc.state.tc;
        if terminal_count && !outcome.skipped && !outcome.ends_command {
            self.fdc.complete_scan_before_data();
        } else if terminal_count || self.fdc.scan_ends_at_sector() {
            self.fdc.complete_scan();
        } else {
            self.fdc.advance_scan_sector();
            if self.begin_sector_or_search(drive, context) && self.fdc.pio_sector_done() {
                self.schedule_drq_byte();
            }
        }
    }

    /// Starts the transfer of the first sector or the search for it.
    fn start_pio_transfer(&mut self, drive: usize, context: TraceContext) {
        self.fdc.state.exec_reading = self.fdc.state.active_command == FdcCommand::ReadData;
        if self.begin_sector_or_search(drive, context) {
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

    /// Ends a PIO transfer at the terminal count. The final sector is the last
    /// one that transferred at least one byte. Its mark or its defect ends the
    /// command at it. Otherwise C/H/R name the sector after it. Zeros fill the
    /// rest of a written final sector. A SCAN ends with the verdict of its final
    /// sector. The search for the first sector goes on.
    fn end_pio_transfer(&mut self) {
        if self.fdc.state.active_command == FdcCommand::FormatTrack {
            self.flush_pio_format();
            return;
        }
        if self.sector_search_active() && self.fdc.at_first_sector() {
            return;
        }
        if self.fdc.state.active_command == FdcCommand::Scan {
            if self.fdc.state.exec_index > 0 {
                self.fdc.complete_scan();
            } else {
                self.fdc.complete_scan_before_data();
            }
            return;
        }
        if self.fdc.state.exec_index > 0 {
            if !self.fdc.state.exec_reading && !self.fdc.pio_sector_done() {
                self.flush_pio_write_sector();
            }
            if self.fdc.end_command_at_sector() {
                return;
            }
            self.fdc.advance_sector();
        }
        self.fdc.complete_success();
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
        if !self.pc88_density_matches(drive) {
            if let Some(image) = self.floppy.drive(drive) {
                let selected = self.pc88_drive_media_type(drive);
                common::warn!(
                    "PC-88 FDC FORMAT TRACK density mismatch: drive={drive} selected={selected:?} image={:?}",
                    image.media_type
                );
            }
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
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

    /// Starts READ ID. It ends when the next ID field has passed the head, or
    /// at the second index pulse on a track without a readable ID field. The
    /// interrupt of an earlier seek waits until the host has read the result.
    fn handle_read_id(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        let end_cycle = match self.next_identifier(drive) {
            Some(((c, h, r, n), end_cycle)) => {
                self.fdc.provide_read_id(c, h, r, n);
                end_cycle
            }
            None => {
                self.fdc.state.sector_outcome.abnormal = true;
                self.second_index_pulse(drive)
            }
        };
        self.fdc.state.interrupt_pending = false;
        self.scheduler.schedule(Event88::FdcDrqByte, end_cycle);
        self.update_next_event_cycle();
    }

    /// Ends READ ID with the ID field that its start provided, or with a missing
    /// address mark on a track without a readable ID field.
    fn complete_read_id(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
        } else if !self.fdc.state.sector_outcome.abnormal && self.next_identifier(drive).is_some() {
            self.fdc.complete_success();
        } else {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        }
    }

    /// Returns C/H/R/N of the next ID field that the active READ ID can read,
    /// and the cycle at which the field has passed the head.
    fn next_identifier(&self, drive: usize) -> Option<((u8, u8, u8, u8), u64)> {
        let image = self
            .floppy
            .drive(drive)
            .filter(|_| self.pc88_density_matches(drive))?;
        self.fdc
            .next_identifier(image, self.current_cycle, self.revolution_cycles(drive))
    }

    /// Returns whether READ ID waits for an ID field or for the index pulse.
    fn read_id_active(&self) -> bool {
        self.fdc.state.phase == FdcPhase::Execution
            && self.fdc.state.active_command == FdcCommand::ReadId
    }

    /// Raises the interrupt of a finished seek. During READ ID the interrupt
    /// waits until the host has read the result of the command.
    pub(crate) fn on_fdc_seek_complete(&mut self) {
        if !self.read_id_active() {
            self.fdc.state.interrupt_pending = true;
        }
    }

    /// Sector size in bytes for the current command's N parameter.
    fn fdc_sector_size(&self) -> usize {
        128usize << (self.fdc.state.n as usize).min(7)
    }

    /// Returns the drive type selected by the PC80S31K port 0xF4 latch.
    pub(super) fn pc88_drive_media_type(&self, drive: usize) -> D88MediaType {
        let two_hd_bit = if drive == 0 { 0x01 } else { 0x02 };
        let two_dd_bit = if drive == 0 { 0x04 } else { 0x08 };
        if self.drive_mode & two_hd_bit != 0 {
            D88MediaType::Disk2HD
        } else if self.drive_mode & two_dd_bit != 0 {
            D88MediaType::Disk2DD
        } else {
            D88MediaType::Disk2D
        }
    }

    /// Whether the drive-mode (port 0xF4) density expectation matches the disk.
    fn pc88_density_matches(&self, drive: usize) -> bool {
        let Some(image) = self.floppy.drive(drive) else {
            return true;
        };
        match self.pc88_drive_media_type(drive) {
            D88MediaType::Disk1D | D88MediaType::Disk2D => matches!(
                image.media_type,
                D88MediaType::Disk1D | D88MediaType::Disk2D
            ),
            D88MediaType::Disk1DD | D88MediaType::Disk2DD => matches!(
                image.media_type,
                D88MediaType::Disk1D
                    | D88MediaType::Disk1DD
                    | D88MediaType::Disk2D
                    | D88MediaType::Disk2DD
            ),
            D88MediaType::Disk2HD => image.media_type == D88MediaType::Disk2HD,
        }
    }
}

#[cfg(test)]
mod tests {
    use device::{
        floppy::{
            D88Disk, D88MediaType, D88Sector, FloppyImage,
            d88::{
                D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
                D88_STATUS_DELETED, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
                D88_STATUS_NO_ID_ADDRESS_MARK,
            },
        },
        upd765a_fdc::ST1_NO_DATA,
    };

    use super::*;
    use crate::config::{ClockSelect, Pc8801Model};

    const SECTOR_SIZE: usize = 256;
    const SIZE_CODE_256: u8 = 1;

    #[derive(Default)]
    struct DeviceContextTrace {
        contexts: Vec<TraceContext>,
    }

    impl TraceSink for DeviceContextTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Device(device) = event
                && device.device == trace_id::device::PC88_FDC
                && device.action == trace_id::action::READ
            {
                self.contexts.push(context);
            }
        }
    }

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

    fn single_sector_image_with_media(media_type: D88MediaType) -> FloppyImage {
        let sector = sector(1, 1, 0);
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("DRQ-IRQ"),
            false,
            media_type,
            vec![Some(vec![sector])],
        ))
    }

    fn single_sector_image() -> FloppyImage {
        single_sector_image_with_media(D88MediaType::Disk2D)
    }

    fn two_sector_image() -> FloppyImage {
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("TC-BOUNDARY"),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![sector(1, 2, 0), sector(2, 2, 0x80)])],
        ))
    }

    /// Builds a disk with the given sectors on its first track. Sector 2 has the
    /// given deleted flag and D88 status.
    fn marked_image((deleted, status): (u8, u8), records: &[u8]) -> FloppyImage {
        let mut sectors: Vec<D88Sector> = records
            .iter()
            .map(|&record| sector(record, records.len() as u16, record * 0x40))
            .collect();
        for sector in sectors.iter_mut().filter(|sector| sector.record == 2) {
            (sector.deleted, sector.status) = (deleted, status);
        }
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("MARKS"),
            false,
            D88MediaType::Disk2D,
            vec![Some(sectors)],
        ))
    }

    fn read_ready_pio_byte<T: TraceSink>(bus: &mut Pc8801Bus<T>) -> u8 {
        for _ in 0..1024 {
            let event_cycle = bus.next_event_cycle().expect("event while waiting for RQM");
            bus.set_current_cycle(event_cycle);
            if bus.sub_io_read(0xFA).0 & 0x80 != 0 {
                return bus.sub_io_read(0xFB).0;
            }
        }
        panic!("FDC did not release a PIO byte");
    }

    fn write_ready_pio_byte<T: TraceSink>(bus: &mut Pc8801Bus<T>, value: u8) {
        for _ in 0..1024 {
            let event_cycle = bus.next_event_cycle().expect("event while waiting for RQM");
            bus.set_current_cycle(event_cycle);
            if bus.sub_io_read(0xFA).0 & 0x80 != 0 {
                bus.sub_io_write(0xFB, value);
                return;
            }
        }
        panic!("FDC did not release a PIO byte slot");
    }

    /// Advances to the result phase of READ ID.
    fn finish_read_id(bus: &mut Pc8801Bus<common::NoTrace>) {
        while bus.fdc.state.phase == FdcPhase::Execution {
            let event_cycle = bus.next_event_cycle().expect("end of READ ID");
            bus.set_current_cycle(event_cycle);
        }
    }

    #[test]
    fn pio_read_drq_wakes_the_disk_sub_cpu() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, single_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);

        bus.sub_io_write(0xFB, 0x46);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
            bus.sub_io_write(0xFB, byte);
        }

        assert!(!bus.sub_irq_pending());
        let drq_cycle = bus.next_event_cycle().expect("DRQ event");
        bus.set_current_cycle(drq_cycle);

        assert_ne!(bus.sub_io_read(0xFA).0 & 0x80, 0, "RQM is set");
        assert!(bus.sub_irq_pending(), "DRQ asserts the disk sub-CPU IRQ");
        bus.acknowledge_sub_irq();
        assert!(
            bus.sub_irq_pending(),
            "PIO byte-ready IRQ remains asserted until the byte is consumed"
        );
        assert_eq!(bus.sub_io_read(0xFB).0, 0x00, "first sector byte");
        assert!(
            !bus.sub_irq_pending(),
            "PIO byte-ready IRQ clears after the byte is consumed"
        );
    }

    /// The terminal count arrives inside of sector 1, after its last byte, with
    /// sector 2 loaded and inside of the last sector of the track.
    #[test]
    fn pio_read_terminal_count_reports_the_sector_after_the_final_one() {
        for (byte_count, next_sector_loaded, end_of_track, expected_cylinder, expected_record) in [
            (3, false, 2, 0, 2),
            (SECTOR_SIZE, false, 2, 0, 2),
            (SECTOR_SIZE, true, 2, 0, 2),
            (3, false, 1, 1, 1),
        ] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, two_sector_image(), None);
            bus.sub_io_write(0xF4, 0x00);

            bus.sub_io_write(0xFB, 0x46);
            for byte in [
                0x00,
                0x00,
                0x00,
                0x01,
                SIZE_CODE_256,
                end_of_track,
                0x1B,
                0xFF,
            ] {
                bus.sub_io_write(0xFB, byte);
            }
            for expected_index in 0..byte_count {
                assert_eq!(read_ready_pio_byte(&mut bus), expected_index as u8);
            }
            while next_sector_loaded && bus.fdc.pio_sector_done() {
                let event_cycle = bus.next_event_cycle().expect("DRQ event");
                bus.set_current_cycle(event_cycle);
            }
            assert_eq!(bus.fdc.state.r, 1 + u8::from(next_sector_loaded));
            assert!(bus.fdc.pio_active());

            bus.sub_io_read(0xF8);
            assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
            let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(
                result_bytes,
                [
                    0,
                    0,
                    0,
                    expected_cylinder,
                    0,
                    expected_record,
                    SIZE_CODE_256
                ]
            );
            assert!(bus.take_drive_activity().floppy);
        }
    }

    #[test]
    fn pio_multi_track_read_to_the_end_of_side_1_reports_the_next_cylinder() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        let mut side_1_sector = sector(1, 1, 0x80);
        side_1_sector.head = 1;
        let image = FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("MULTI-TRACK"),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![sector(1, 1, 0)]), Some(vec![side_1_sector])],
        ));
        bus.insert_floppy(0, image, None);
        bus.sub_io_write(0xF4, 0x00);

        bus.sub_io_write(0xFB, 0xC6);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
            bus.sub_io_write(0xFB, byte);
        }
        for first_value in [0x00, 0x80] {
            for index in 0..SECTOR_SIZE {
                assert_eq!(
                    read_ready_pio_byte(&mut bus),
                    (index as u8).wrapping_add(first_value)
                );
            }
        }

        assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
        let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
        assert_eq!(result_bytes, [0x04, 0x00, 0x00, 1, 0, 1, SIZE_CODE_256]);
    }

    /// The IDs of side 1 carry H = 0 and the ID of side 0 carries H = 1, the
    /// value H takes at the end of the command.
    #[test]
    fn pio_multi_track_command_on_side_1_with_h_0_ends_on_side_1() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        let mut side_0_sector = sector(1, 1, 0x00);
        side_0_sector.head = 1;
        let side_0_data = side_0_sector.data.clone();
        let image = FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("SIDE-1-H-0"),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![side_0_sector]), Some(vec![sector(1, 1, 0x80)])],
        ));
        bus.insert_floppy(0, image, None);
        bus.sub_io_write(0xF4, 0x00);

        for command in [0xC6, 0xC5] {
            bus.sub_io_write(0xFB, command);
            for byte in [0x04, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
                bus.sub_io_write(0xFB, byte);
            }
            for index in 0..SECTOR_SIZE {
                if command == 0xC6 {
                    let expected = (index as u8).wrapping_add(0x80);
                    assert_eq!(read_ready_pio_byte(&mut bus), expected);
                } else {
                    write_ready_pio_byte(&mut bus, 0x5A);
                }
            }

            assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
            let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result_bytes, [0x04, 0x00, 0x00, 1, 1, 1, SIZE_CODE_256]);
        }
        let side_0 = bus.floppy.sector_at_index(0, 0, 0).unwrap();
        assert_eq!(side_0.data, side_0_data);
        let side_1 = bus.floppy.sector_at_index(0, 1, 0).unwrap();
        assert_eq!(side_1.data, vec![0x5A; SECTOR_SIZE]);
    }

    #[test]
    fn read_trace_uses_initiating_clock_context() {
        let mut bus = Pc8801Bus::new_with_trace_sink(
            Pc8801Model::PC8801MC,
            ClockSelect::FourMhz,
            48_000,
            DeviceContextTrace::default(),
        );
        bus.insert_floppy(0, two_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);
        bus.current_cycle = 37;
        bus.sub_cycle = 19;
        let main_clock_hz = u64::from(bus.cpu_clock_hz());
        let sub_clock_hz = u64::from(bus.sub_clock_hz());

        bus.sub_io_write(0xFB, 0x46);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x02, 0x1B, 0xFF] {
            bus.sub_io_write(0xFB, byte);
        }

        assert_eq!(
            bus.tracer().contexts,
            [TraceContext::sub_cpu(37, 19, Some(sub_clock_hz))]
        );

        for _ in 0..SECTOR_SIZE {
            read_ready_pio_byte(&mut bus);
        }
        read_ready_pio_byte(&mut bus);

        assert_eq!(bus.tracer().contexts.len(), 2);
        let scheduler_context = bus.tracer().contexts[1];
        assert_eq!(
            scheduler_context,
            TraceContext::scheduler_main(scheduler_context.tick, Some(main_clock_hz))
        );
    }

    /// The disk has no sector 3. READ DATA, WRITE DATA and WRITE DELETED DATA
    /// search it for one to two revolutions of 200 ms without a data request.
    /// A terminal count during the search ends a started transfer normally. The
    /// search for the first sector ignores it. The state restores before the
    /// search ends.
    #[test]
    fn pio_search_for_a_missing_sector_ends_at_the_second_index_pulse() {
        const READ_DATA: u8 = 0x46;

        for command in [READ_DATA, 0x45, 0x49] {
            for (first_record, terminal_count) in [(3, false), (3, true), (2, false), (2, true)] {
                let mut bus = Pc8801Bus::<common::NoTrace>::new(
                    Pc8801Model::PC8801MC,
                    ClockSelect::FourMhz,
                    48_000,
                );
                let revolution = u64::from(bus.clocks.main_clock_hz) / 5;
                bus.insert_floppy(0, two_sector_image(), None);
                bus.sub_io_write(0xF4, 0x00);

                bus.sub_io_write(0xFB, command);
                for byte in [0, 0, 0, first_record, SIZE_CODE_256, 4, 0x1B, 0xFF] {
                    bus.sub_io_write(0xFB, byte);
                }
                if first_record == 2 {
                    for _ in 0..SECTOR_SIZE {
                        if command == READ_DATA {
                            read_ready_pio_byte(&mut bus);
                        } else {
                            write_ready_pio_byte(&mut bus, 0x5A);
                        }
                    }
                }

                let state = bus
                    .capture_runtime_state()
                    .expect("capture of the bus state");
                bus.restore_runtime_state(state)
                    .expect("restore of the bus state");
                let start = bus.current_cycle;
                while bus.fdc.pio_active() {
                    let event_cycle = bus.next_event_cycle().expect("search event");
                    bus.set_current_cycle(event_cycle);
                    assert!(!bus.fdc.pio_byte_ready());
                    if bus.current_cycle - start > revolution / 2 && bus.fdc.pio_active() {
                        if command == READ_DATA {
                            bus.sub_io_read(0xFB);
                        } else {
                            bus.sub_io_write(0xFB, 0xA5);
                        }
                        if terminal_count {
                            bus.sub_io_read(0xF8);
                        }
                    }
                }
                let elapsed = bus.current_cycle - start;
                let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
                if terminal_count && first_record == 2 {
                    assert_eq!(result_bytes, [0, 0, 0, 0, 0, 3, SIZE_CODE_256]);
                } else {
                    assert_eq!(result_bytes, [0x40, 0x04, 0, 0, 0, 3, SIZE_CODE_256]);
                    assert!((revolution..=2 * revolution).contains(&elapsed));
                }
                if first_record == 2 && command != READ_DATA {
                    let written = bus.floppy.sector_at_index(0, 0, 1).unwrap();
                    assert_eq!(written.data, vec![0x5A; SECTOR_SIZE]);
                }
            }
        }
    }

    /// Sector 2 has an empty data field. The read goes on with sector 3.
    /// A terminal count right after the command ends a read of sector 2 normally.
    #[test]
    fn pio_read_goes_on_after_an_empty_sector() {
        let mut empty_sector = sector(2, 3, 0);
        empty_sector.data.clear();
        let image = FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("EMPTY"),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![
                sector(1, 3, 0),
                empty_sector,
                sector(3, 3, 0x80),
            ])],
        ));
        for (first_record, expected_result) in [
            (1, [0, 0, 0, 1, 0, 1, SIZE_CODE_256]),
            (2, [0, 0, 0, 0, 0, 2, SIZE_CODE_256]),
        ] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, image.clone(), None);
            bus.sub_io_write(0xF4, 0x00);

            bus.sub_io_write(0xFB, 0x46);
            for byte in [0, 0, 0, first_record, SIZE_CODE_256, 3, 0x1B, 0xFF] {
                bus.sub_io_write(0xFB, byte);
            }
            if first_record == 1 {
                for first_value in [0, 0x80u8] {
                    for index in 0..SECTOR_SIZE {
                        let expected = first_value.wrapping_add(index as u8);
                        assert_eq!(read_ready_pio_byte(&mut bus), expected);
                    }
                }
            } else {
                bus.sub_io_read(0xF8);
                while bus.fdc.pio_active() {
                    assert!(!bus.fdc.pio_byte_ready());
                    let event_cycle = bus.next_event_cycle().expect("DRQ event");
                    bus.set_current_cycle(event_cycle);
                }
            }
            let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result_bytes, expected_result);
        }
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    /// The state restores into a new bus with the same disk inside of every read
    /// sector.
    #[test]
    fn pio_command_follows_the_mark_and_the_defect_of_a_sector() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);
        const NO_DATA_MARK: (u8, u8) = (0, D88_STATUS_NO_DATA_ADDRESS_MARK);
        const NO_ID_MARK: (u8, u8) = (0, D88_STATUS_NO_ID_ADDRESS_MARK);

        for (mark, command, first_record, read_records, expected) in [
            (DELETED, 0x46, 1, vec![1, 2], [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 1, vec![1, 3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x66, 2, vec![3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x4C, 2, vec![2, 3], [0, 0, 0x40, 0, 0, 3]),
            (DATA_CRC, 0x46, 1, vec![1, 2], [0x40, 0x20, 0x20, 0, 0, 2]),
            (ID_CRC, 0x46, 1, vec![1], [0x40, 0x20, 0, 0, 0, 2]),
            (ID_CRC, 0x45, 2, vec![], [0x40, 0x20, 0, 0, 0, 2]),
            (NO_DATA_MARK, 0x46, 1, vec![1], [0x40, 0x01, 0x01, 0, 0, 2]),
            (NO_ID_MARK, 0x46, 1, vec![1], [0x40, 0x01, 0, 0, 0, 2]),
        ] {
            let new_bus = || {
                Pc8801Bus::<common::NoTrace>::new(
                    Pc8801Model::PC8801MC,
                    ClockSelect::FourMhz,
                    48_000,
                )
            };
            let mut bus = new_bus();
            bus.insert_floppy(0, marked_image(mark, &[1, 2, 3]), None);
            bus.sub_io_write(0xF4, 0x00);
            bus.sub_io_write(0xFB, command);
            for byte in [0, 0, 0, first_record, SIZE_CODE_256, 3, 0x1B, 0xFF] {
                bus.sub_io_write(0xFB, byte);
            }

            let mut data = Vec::new();
            while bus.fdc.pio_active() {
                let event_cycle = bus.next_event_cycle().expect("DRQ event");
                bus.set_current_cycle(event_cycle);
                if bus.fdc.pio_byte_ready() {
                    assert!(bus.fdc.state.exec_reading, "a write requests no byte");
                    data.push(bus.sub_io_read(0xFB).0);
                    if data.len() % SECTOR_SIZE == 100 {
                        let state = bus
                            .capture_runtime_state()
                            .expect("capture of the bus state");
                        let floppy = bus.floppy;
                        bus = new_bus();
                        bus.floppy = floppy;
                        bus.restore_runtime_state(state)
                            .expect("restore of the bus state");
                    }
                }
            }
            let expected_data: Vec<u8> = read_records
                .iter()
                .flat_map(|&record| sector(record, 3, record * 0x40).data)
                .collect();
            assert!(data == expected_data, "{mark:X?} {command:#04X}");
            let result: [u8; 6] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result, expected, "{mark:X?} {command:#04X}");
        }
    }

    /// Sector 2 is defective or has a deleted mark. A terminal count inside of
    /// it reports its status. A terminal count in the gap before it ends the
    /// command normally after sector 1. Before the first sector of the command,
    /// the terminal count takes effect after the skipped sector.
    #[test]
    fn pio_terminal_count_reports_only_a_started_sector() {
        const GAP_BYTES: u64 = 20;
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);
        const ALL: &[u8] = &[1, 2, 3];

        for (mark, command, records, first_record, byte_count, expected) in [
            (DATA_CRC, 0x46, ALL, 1, 259, [0x40, 0x20, 0x20, 0, 0, 2]),
            (DELETED, 0x46, ALL, 1, 259, [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, ALL, 1, 256, [0, 0, 0, 0, 0, 2]),
            (ID_CRC, 0x46, ALL, 1, 256, [0, 0, 0, 0, 0, 2]),
            (DELETED, 0x66, ALL, 2, 0, [0, 0, 0x40, 0, 0, 3]),
            (DELETED, 0x66, &[2], 2, 0, [0, 0, 0x40, 0, 0, 3]),
        ] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, marked_image(mark, records), None);
            bus.sub_io_write(0xF4, 0x00);
            bus.sub_io_write(0xFB, command);
            for byte in [0, 0, 0, first_record, SIZE_CODE_256, 3, 0x1B, 0xFF] {
                bus.sub_io_write(0xFB, byte);
            }
            for _ in 0..byte_count {
                read_ready_pio_byte(&mut bus);
            }
            if byte_count % SECTOR_SIZE == 0 {
                bus.set_current_cycle(bus.current_cycle + GAP_BYTES * bus.drq_byte_cycles);
            }
            bus.sub_io_read(0xF8);
            for _ in 0..SECTOR_ID_DISTANCE_BYTES {
                bus.set_current_cycle(bus.current_cycle + bus.drq_byte_cycles);
            }
            let label = format!("{mark:X?} {command:#04X} {records:?} {first_record}");
            assert!(!bus.fdc.pio_active(), "{label}");
            let result: [u8; 6] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result, expected, "{label}");
        }
    }

    #[test]
    fn pio_write_terminal_count_fills_only_a_started_sector_with_zeros() {
        for byte_count in [SECTOR_SIZE, 3] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, two_sector_image(), None);
            bus.sub_io_write(0xF4, 0x00);

            bus.sub_io_write(0xFB, 0x45);
            for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x02, 0x1B, 0xFF] {
                bus.sub_io_write(0xFB, byte);
            }
            for _ in 0..byte_count {
                write_ready_pio_byte(&mut bus, 0x5A);
            }
            bus.sub_io_read(0xF8);

            assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
            let result_bytes: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result_bytes, [0x00, 0x00, 0x00, 0, 0, 2, SIZE_CODE_256]);
            let mut expected = vec![0x5A; byte_count];
            expected.resize(SECTOR_SIZE, 0x00);
            let written = bus.floppy.sector_at_index(0, 0, 0).unwrap();
            assert_eq!(written.data, expected);
            let next = bus.floppy.sector_at_index(0, 0, 1).unwrap();
            assert_eq!(next.data, sector(2, 2, 0x80).data);
        }
    }

    /// Builds a disk with sectors 1 to 3 on both sides of cylinder 0. Sector 2 of
    /// side 0 has the given deleted flag and D88 status.
    fn scan_image((deleted, status): (u8, u8)) -> FloppyImage {
        let mut track: Vec<D88Sector> = (1..=3).map(|record| sector(record, 3, 0)).collect();
        let mut side_1 = track.clone();
        for sector in &mut side_1 {
            sector.head = 1;
        }
        (track[1].deleted, track[1].status) = (deleted, status);
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("SCAN"),
            false,
            D88MediaType::Disk2D,
            vec![Some(track), Some(side_1)],
        ))
    }

    /// The rows name the mark of sector 2, the command, R, EOT, STP, the value
    /// and the number of the host bytes of each compared sector, whether a
    /// terminal count follows and the result. `MATCH` fits every sector and
    /// `MISS` none.
    #[test]
    fn pio_scan_result_names_the_verdict_and_the_position() {
        const NORMAL: (u8, u8) = (0, 0);
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const MATCH: (u8, usize) = (0xFF, SECTOR_SIZE);
        const MISS: (u8, usize) = (0x5A, SECTOR_SIZE);
        const PARTIAL: (u8, usize) = (0xFF, 100);

        for (mark, command, record, end_of_track, step, host, terminal_count, expected) in [
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                vec![MISS, MATCH],
                false,
                [0, 0, 0x08, 0, 0, 2],
            ),
            (
                NORMAL,
                0x51,
                3,
                3,
                1,
                vec![MISS],
                false,
                [0, 0, 0x04, 1, 0, 1],
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                vec![MISS],
                true,
                [0, 0, 0x04, 0, 0, 2],
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                vec![MATCH],
                false,
                [0, 0, 0x08, 0, 0, 1],
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                vec![PARTIAL],
                true,
                [0, 0, 0x04, 0, 0, 1],
            ),
            (DELETED, 0x71, 2, 3, 1, vec![], true, [0, 0, 0x44, 0, 0, 3]),
            (
                NORMAL,
                0x51,
                2,
                3,
                2,
                vec![MISS],
                false,
                [0x40, 0x04, 0, 0, 0, 4],
            ),
            (
                NORMAL,
                0xD1,
                3,
                3,
                2,
                vec![MISS, MATCH],
                false,
                [0x04, 0, 0x08, 0, 1, 1],
            ),
            (
                DELETED,
                0x51,
                1,
                3,
                1,
                vec![MISS, MISS],
                false,
                [0, 0, 0x44, 0, 0, 2],
            ),
            (
                DELETED,
                0x51,
                1,
                3,
                1,
                vec![MISS, MATCH],
                false,
                [0, 0, 0x48, 0, 0, 2],
            ),
            (
                DELETED,
                0x71,
                1,
                3,
                1,
                vec![MISS, MISS],
                false,
                [0, 0, 0x44, 1, 0, 1],
            ),
            (
                DATA_CRC,
                0x51,
                2,
                3,
                1,
                vec![MATCH],
                false,
                [0x40, 0x20, 0x20, 0, 0, 2],
            ),
        ] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, scan_image(mark), None);
            bus.sub_io_write(0xF4, 0x00);
            bus.sub_io_write(0xFB, command);
            for byte in [0, 0, 0, record, SIZE_CODE_256, end_of_track, 0x1B, step] {
                bus.sub_io_write(0xFB, byte);
            }
            for &(value, byte_count) in &host {
                for _ in 0..byte_count {
                    write_ready_pio_byte(&mut bus, value);
                }
            }
            if terminal_count {
                bus.sub_io_read(0xF8);
            }
            while bus.fdc.pio_active() {
                let event_cycle = bus.next_event_cycle().expect("DRQ event");
                bus.set_current_cycle(event_cycle);
                assert!(!bus.fdc.pio_byte_ready());
            }
            let result: [u8; 6] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result, expected, "{mark:X?} {command:#04X} {host:X?}");
            assert!(!bus.floppy.is_drive_dirty(0));
        }
    }

    /// A terminal count in the gap before sector 2 and one before its first byte
    /// end a SCAN at sector 2 without the status of that sector.
    #[test]
    fn pio_scan_terminal_count_before_the_next_sector_reports_its_position() {
        for loaded in [false, true] {
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, scan_image((0, D88_STATUS_DATA_CRC_ERROR)), None);
            bus.sub_io_write(0xF4, 0x00);
            for byte in [0x51, 0, 0, 0, 1, SIZE_CODE_256, 3, 0x1B, 1] {
                bus.sub_io_write(0xFB, byte);
            }
            for _ in 0..SECTOR_SIZE {
                write_ready_pio_byte(&mut bus, 0x5A);
            }
            while loaded && bus.fdc.pio_sector_done() {
                let event_cycle = bus.next_event_cycle().expect("DRQ event");
                bus.set_current_cycle(event_cycle);
            }
            bus.sub_io_read(0xF8);
            let result: [u8; 6] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            assert_eq!(result, [0, 0, 0x04, 0, 0, 2]);
        }
    }

    #[test]
    fn pio_format_track_completes_after_streamed_id_bytes() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, single_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);

        bus.sub_io_write(0xFB, 0x4D);
        for byte in [0x00, SIZE_CODE_256, 0x02, 0x1B, 0xE5] {
            bus.sub_io_write(0xFB, byte);
        }
        for byte in [
            0x00,
            0x00,
            0x01,
            SIZE_CODE_256,
            0x00,
            0x00,
            0x02,
            SIZE_CODE_256,
        ] {
            write_ready_pio_byte(&mut bus, byte);
        }

        assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
        assert!(!bus.fdc.pio_active());
        assert_eq!(bus.floppy.sector_count(0, 0), 2);
        assert!(bus.take_drive_activity().floppy);
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[1], 0x00);
        assert_eq!(result_bytes[2], 0x00);
    }

    #[test]
    fn drive_mode_accepts_the_media_of_its_density() {
        for (drive_mode, accepted) in [
            (0x00, vec![D88MediaType::Disk1D, D88MediaType::Disk2D]),
            (
                0x04,
                vec![
                    D88MediaType::Disk1D,
                    D88MediaType::Disk1DD,
                    D88MediaType::Disk2D,
                    D88MediaType::Disk2DD,
                ],
            ),
            (0x01, vec![D88MediaType::Disk2HD]),
        ] {
            for media_type in [
                D88MediaType::Disk1D,
                D88MediaType::Disk1DD,
                D88MediaType::Disk2D,
                D88MediaType::Disk2DD,
                D88MediaType::Disk2HD,
            ] {
                let mut bus = Pc8801Bus::<common::NoTrace>::new(
                    Pc8801Model::PC8801MC,
                    ClockSelect::FourMhz,
                    48_000,
                );
                bus.insert_floppy(0, single_sector_image_with_media(media_type), None);
                bus.sub_io_write(0xF4, drive_mode);
                assert_eq!(
                    bus.pc88_density_matches(0),
                    accepted.contains(&media_type),
                    "mode {drive_mode:#04X} {media_type:?}"
                );
            }
        }
    }

    #[test]
    fn pio_format_track_rejects_density_mismatch_before_streaming_ids() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(
            0,
            single_sector_image_with_media(D88MediaType::Disk2HD),
            None,
        );
        bus.sub_io_write(0xF4, 0x00);

        bus.sub_io_write(0xFB, 0x4D);
        for byte in [0x00, SIZE_CODE_256, 0x02, 0x1B, 0xE5] {
            bus.sub_io_write(0xFB, byte);
        }

        assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
        assert!(!bus.fdc.pio_active());
        assert_eq!(bus.floppy.sector_count(0, 0), 1);
        assert!(!bus.floppy.is_drive_dirty(0));
        assert!(bus.take_drive_activity().is_idle());
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[0] & 0xC0, 0x40);
        assert_eq!(
            result_bytes[1] & ST1_MISSING_ADDRESS_MARK,
            ST1_MISSING_ADDRESS_MARK
        );
    }

    #[test]
    fn pio_format_track_accepts_matching_2hd_mode() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(
            0,
            single_sector_image_with_media(D88MediaType::Disk2HD),
            None,
        );
        bus.sub_io_write(0xF4, 0x01);

        bus.sub_io_write(0xFB, 0x4D);
        for byte in [0x00, SIZE_CODE_256, 0x02, 0x1B, 0xE5] {
            bus.sub_io_write(0xFB, byte);
        }
        for byte in [
            0x00,
            0x00,
            0x01,
            SIZE_CODE_256,
            0x00,
            0x00,
            0x02,
            SIZE_CODE_256,
        ] {
            write_ready_pio_byte(&mut bus, byte);
        }

        assert!(matches!(bus.fdc.state.phase, FdcPhase::Result));
        assert!(!bus.fdc.pio_active());
        assert_eq!(bus.floppy.sector_count(0, 0), 2);
        assert!(bus.floppy.is_drive_dirty(0));
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[1], 0x00);
        assert_eq!(result_bytes[2], 0x00);
    }

    #[test]
    fn pio_read_and_write_record_floppy_activity_until_taken() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, single_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);
        assert!(bus.take_drive_activity().is_idle());

        bus.sub_io_write(0xFB, 0x46);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
            bus.sub_io_write(0xFB, byte);
        }
        for expected_index in 0..SECTOR_SIZE {
            assert_eq!(read_ready_pio_byte(&mut bus), expected_index as u8);
        }
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[0] & 0xC0, 0x00);
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());

        bus.sub_io_write(0xFB, 0x45);
        for byte in [0x00, 0x00, 0x00, 0x01, SIZE_CODE_256, 0x01, 0x1B, 0xFF] {
            bus.sub_io_write(0xFB, byte);
        }
        for value in 0..SECTOR_SIZE {
            write_ready_pio_byte(&mut bus, value as u8 ^ 0x5A);
        }
        assert!(bus.floppy.is_drive_dirty(0));
        assert!(bus.take_drive_activity().floppy);
    }

    /// The MFM track holds the sectors 1, 3 and 2 in this order. A seek of
    /// drive 1 ends during the execution of the first READ ID and between the
    /// command bytes of the second one. Its interrupt follows the result. The
    /// state restores inside of every command. The drive mode latch fits the disk
    /// only after the start of the last command.
    #[test]
    fn read_id_returns_the_next_id_of_the_recording_mode() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        let revolution = u64::from(bus.clocks.main_clock_hz) / 5;
        bus.insert_floppy(0, marked_image((0, 0), &[1, 3, 2]), None);
        bus.sub_io_write(0xF4, 0x00);
        bus.set_current_cycle(revolution / 2);

        for (command, seek_lead, expected_record) in [
            (0x0A, Some(0), None),
            (0x4A, Some(SEEK_INTERRUPT_DELAY_CYCLES), Some(1)),
            (0x4A, None, Some(3)),
            (0x4A, None, Some(2)),
            (0x4A, None, Some(1)),
        ] {
            if seek_lead.is_some() {
                for byte in [0x0F, 0x01, 0x02] {
                    bus.sub_io_write(0xFB, byte);
                }
            }
            bus.sub_io_write(0xFB, command);
            bus.set_current_cycle(bus.current_cycle + seek_lead.unwrap_or(0));
            let start = bus.current_cycle;
            bus.sub_io_write(0xFB, 0x00);
            let state = bus
                .capture_runtime_state()
                .expect("capture of the bus state");
            bus.restore_runtime_state(state)
                .expect("restore of the bus state");
            while bus.fdc.state.phase == FdcPhase::Execution {
                assert_eq!(
                    bus.sub_io_read(0xFA).0 & 0x90,
                    0x10,
                    "busy without a request"
                );
                assert!(!bus.sub_irq_pending());
                let event_cycle = bus.next_event_cycle().expect("end of READ ID");
                bus.set_current_cycle(event_cycle);
            }
            let elapsed = bus.current_cycle - start;
            assert!(bus.sub_irq_pending());
            let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
            if let Some(record) = expected_record {
                assert_eq!(result, [0, 0, 0, 0, 0, record, SIZE_CODE_256]);
                assert!((1..revolution).contains(&elapsed));
            } else {
                assert_eq!(result[..3], [0x40, 0x01, 0]);
                assert_eq!(bus.current_cycle, 2 * revolution);
            }
            if seek_lead.is_some() {
                assert!(bus.sub_irq_pending(), "the seek of drive 1 ended");
                bus.sub_io_write(0xFB, 0x08);
                assert_eq!([0; 2].map(|_: u8| bus.sub_io_read(0xFB).0), [0x21, 0x02]);
            }
        }

        bus.sub_io_write(0xF4, 0x01);
        bus.sub_io_write(0xFB, 0x4A);
        bus.sub_io_write(0xFB, 0x00);
        bus.sub_io_write(0xF4, 0x00);
        finish_read_id(&mut bus);
        let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
        assert_eq!(result[..3], [0x40, 0x01, 0]);
    }

    #[test]
    fn read_id_in_fm_reads_a_track_formatted_in_fm() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, single_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);

        for byte in [0x0D, 0x00, SIZE_CODE_256, 0x02, 0x1B, 0xE5] {
            bus.sub_io_write(0xFB, byte);
        }
        for byte in [0, 0, 7, SIZE_CODE_256, 0, 0, 8, SIZE_CODE_256] {
            write_ready_pio_byte(&mut bus, byte);
        }
        for _ in 0..7 {
            bus.sub_io_read(0xFB);
        }

        bus.sub_io_write(0xFB, 0x0A);
        bus.sub_io_write(0xFB, 0x00);
        finish_read_id(&mut bus);
        let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
        assert_eq!(result, [0, 0, 0, 0, 0, 7, SIZE_CODE_256]);
    }

    #[test]
    fn read_id_seek_media_handling_and_state_record_no_floppy_activity() {
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, single_sector_image(), None);
        bus.sub_io_write(0xF4, 0x00);

        bus.sub_io_write(0xFB, 0x4A);
        bus.sub_io_write(0xFB, 0x00);
        finish_read_id(&mut bus);
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[0] & 0xC0, 0x00);
        for byte in [0x0F, 0x00, 0x02] {
            bus.sub_io_write(0xFB, byte);
        }
        bus.set_current_cycle(bus.current_cycle + SEEK_INTERRUPT_DELAY_CYCLES);
        assert!(bus.fdc.state.interrupt_pending, "the seek completed");
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.insert_floppy(0, single_sector_image(), None);

        assert!(bus.take_drive_activity().is_idle());
    }

    /// Sector 1 is on the track in FM and in MFM. Each command reads and writes
    /// the copy of its recording mode, and READ ID returns only the IDs of it.
    #[test]
    fn mixed_track_answers_in_the_recording_mode_of_the_command() {
        let mut fm_sector = sector(1, 3, 0x40);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        let image = FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("MIXED"),
            false,
            D88MediaType::Disk2D,
            vec![Some(vec![fm_sector, sector(1, 3, 0x80), sector(2, 3, 0)])],
        ));
        let mut bus =
            Pc8801Bus::<common::NoTrace>::new(Pc8801Model::PC8801MC, ClockSelect::FourMhz, 48_000);
        bus.insert_floppy(0, image, None);
        bus.sub_io_write(0xF4, 0x00);

        for (mode, slot, first_value, records) in
            [(0x00, 0, 0x40, [1, 1, 1]), (0x40, 1, 0x80, [1, 2, 1])]
        {
            for record in records {
                bus.sub_io_write(0xFB, mode | 0x0A);
                bus.sub_io_write(0xFB, 0x00);
                finish_read_id(&mut bus);
                let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
                assert_eq!(result, [0, 0, 0, 0, 0, record, SIZE_CODE_256]);
            }
            let other_data = bus
                .floppy
                .sector_at_index(0, 0, 1 - slot)
                .unwrap()
                .data
                .clone();
            for command in [0x06, 0x05] {
                bus.sub_io_write(0xFB, mode | command);
                for byte in [0, 0, 0, 1, SIZE_CODE_256, 1, 0x1B, 0xFF] {
                    bus.sub_io_write(0xFB, byte);
                }
                for index in 0..SECTOR_SIZE {
                    if command == 0x06 {
                        let expected = sector(1, 3, first_value).data[index];
                        assert_eq!(read_ready_pio_byte(&mut bus), expected);
                    } else {
                        write_ready_pio_byte(&mut bus, 0x5A);
                    }
                }
                let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
                assert_eq!(result[..3], [0, 0, 0]);
            }
            let written = bus.floppy.sector_at_index(0, 0, slot).unwrap();
            assert_eq!(written.data, [0x5A; SECTOR_SIZE]);
            let other = bus.floppy.sector_at_index(0, 0, 1 - slot).unwrap();
            assert_eq!(other.data, other_data);
        }
    }

    /// Track 0 has sector 1 in FM and track 2 has the same ID in MFM. An MFM
    /// command on track 0 does not find the sector.
    #[test]
    fn id_in_the_other_mode_under_the_head_hides_the_neighbor_track() {
        let mut fm_sector = sector(1, 1, 0x40);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        for (track, expected_st1) in [
            (vec![fm_sector.clone()], ST1_MISSING_ADDRESS_MARK),
            (vec![fm_sector, sector(5, 2, 0)], ST1_NO_DATA),
        ] {
            let image = FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("NEIGHBOR"),
                false,
                D88MediaType::Disk2D,
                vec![Some(track), None, Some(vec![sector(1, 1, 0x80)])],
            ));
            let mut bus = Pc8801Bus::<common::NoTrace>::new(
                Pc8801Model::PC8801MC,
                ClockSelect::FourMhz,
                48_000,
            );
            bus.insert_floppy(0, image, None);
            bus.sub_io_write(0xF4, 0x00);

            for opcode in [0x46, 0x45] {
                bus.sub_io_write(0xFB, opcode);
                for byte in [0, 0, 0, 1, SIZE_CODE_256, 1, 0x1B, 0xFF] {
                    bus.sub_io_write(0xFB, byte);
                }
                while bus.fdc.state.phase == FdcPhase::Execution {
                    let event_cycle = bus.next_event_cycle().expect("end of the search");
                    bus.set_current_cycle(event_cycle);
                }
                let result: [u8; 7] = std::array::from_fn(|_| bus.sub_io_read(0xFB).0);
                assert_eq!(result[..3], [0x40, expected_st1, 0x00]);
            }
            let neighbor = bus.floppy.sector_at_index(0, 2, 0).unwrap();
            assert_eq!(neighbor.data, sector(1, 1, 0x80).data);
        }
    }
}
