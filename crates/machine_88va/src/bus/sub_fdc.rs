//! Floppy sub-CPU FDC orchestration: non-DMA (PIO) byte transfers.
//!
//! The single PC80S31K uPD765A is driven by programmed I/O: the sub CPU moves
//! each data byte through port 0xFB while polling the MSR, and asserts terminal
//! count through port 0xF8. The device is a passive byte FIFO (see
//! [`device::upd765a_fdc`]); this layer resolves sectors, paces bytes at the
//! data rate via `Event88Va::FdcDrqByte`, and finalizes commands.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceValue, trace_id,
};
use device::{
    floppy::D88MediaType,
    upd765a_fdc::{
        FdcAction, FdcCommand, FdcPhase, SECTOR_ID_DISTANCE_BYTES, ST0_NOT_READY,
        ST1_MISSING_ADDRESS_MARK, ST1_NOT_WRITABLE,
    },
};

use super::Pc88VaBus;
use crate::scheduler::Event88Va;

/// Delay (main-clock units) before a seek/recalibrate raises its completion
/// interrupt. Calibration item: models the head-settle latency the disk ROM
/// expects before issuing Sense Interrupt Status.
const SEEK_INTERRUPT_DELAY_CYCLES: u64 = 2000;

/// Number of consecutive DMA SCAN sectors without a compared byte that ends the
/// command. The sector number has wrapped by then.
const SCAN_MAX_EMPTY_SECTORS: usize = 256;

impl<T: common::TraceSink> Pc88VaBus<T> {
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
                self.update_main_fdc_irq();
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
        self.update_main_fdc_irq();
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
            self.on_fdc_action(action);
        }
        self.update_main_fdc_irq();
    }

    /// Dispatches the action returned by the FDC after a command is assembled.
    fn on_fdc_action(&mut self, action: FdcAction) {
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => {
                self.fdc.complete_seek_at_once(drive, target);
                // Defer the seek/recalibrate completion interrupt by the head-settle
                // delay, then raise it for the sub CPU to service.
                self.fdc.state.interrupt_pending = false;
                self.scheduler.schedule(
                    Event88Va::FdcSeekComplete,
                    self.current_cycle + SEEK_INTERRUPT_DELAY_CYCLES,
                );
                self.update_next_event_cycle();
            }
            FdcAction::StartReadData => {
                if self.fdc_dma_mode {
                    self.start_dma_read();
                } else {
                    self.start_pio_read();
                }
            }
            FdcAction::StartWriteData => {
                if self.fdc_dma_mode {
                    self.start_dma_write();
                } else {
                    self.start_pio_write();
                }
            }
            FdcAction::StartReadId => self.handle_read_id(),
            FdcAction::StartFormatTrack => {
                if self.fdc_dma_mode {
                    self.start_dma_format();
                } else {
                    self.start_pio_format();
                }
            }
            FdcAction::StartScan => {
                if self.fdc_dma_mode {
                    self.start_dma_scan();
                } else {
                    self.start_pio_read();
                }
            }
        }
    }

    /// Releases the next PIO byte slot at a data-rate DRQ tick, or ends READ ID.
    pub(crate) fn on_fdc_drq_byte(&mut self, _fire_cycle: u64) {
        if self.read_id_active() {
            self.complete_read_id();
            self.update_main_fdc_irq();
            return;
        }
        if self.fdc.pio_active()
            && self.fdc.state.active_command != FdcCommand::FormatTrack
            && self.fdc.pio_sector_done()
        {
            self.advance_pio_sector();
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
            .schedule(Event88Va::FdcTcClear, self.current_cycle + pulse);
        self.update_next_event_cycle();
    }

    fn schedule_drq_byte(&mut self) {
        self.scheduler.schedule(
            Event88Va::FdcDrqByte,
            self.current_cycle + self.drq_byte_cycles,
        );
        self.update_next_event_cycle();
    }

    /// Completes a data command issued to a drive with no disk. The PC80S31K
    /// forces the drive ready while the motor is driven, so the µPD765A does not
    /// report "not ready"; the read instead finds no address marks (ST1 MA),
    /// which the BIOS reads as "no bootable disk". Only an unforced, genuinely
    /// idle drive returns "not ready".
    fn complete_no_disk(&mut self) {
        if self.fdc.forced_ready() {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        } else {
            self.fdc.complete_error(ST0_NOT_READY, 0, 0);
        }
    }

    /// uPD71071 DMA channel wired to the uPD765A in native (DMA) mode.
    const FDC_DMA_CHANNEL: usize = 2;

    /// Arms the FDC data-command completion interrupt for the main-CPU DMA path,
    /// after the same head-settle delay the seek path uses.
    fn finish_dma_command(&mut self) {
        self.fdc.state.interrupt_pending = false;
        self.scheduler.schedule(
            Event88Va::FdcResultComplete,
            self.current_cycle + SEEK_INTERRUPT_DELAY_CYCLES,
        );
        self.update_next_event_cycle();
    }

    /// Performs a native-mode READ DATA as a block DMA transfer: streams sector
    /// bytes into memory at the channel-2 address up to the programmed count,
    /// spanning sectors until the count or the command's EOT is reached.
    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC88VA_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        self.tracer.trace(
            TraceContext::sub_cpu(
                self.current_cycle,
                self.sub_cycle,
                Some(u64::from(self.clocks.sub_clock_hz)),
            ),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::PC88VA_FDC,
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

    /// Reads one byte from main memory as the DMA controller. The graphics access
    /// controller answers for the graphics window.
    fn dma_read_byte(&mut self, address: u32) -> u8 {
        if let Some(offset) = self.memory.dma_graphics_window_offset(address) {
            self.gactrlva
                .gvram_read(self.memory.graphics_vram(), offset)
        } else {
            self.memory.dma_read_byte(address)
        }
    }

    /// Writes one byte to main memory as the DMA controller. The graphics access
    /// controller takes the writes to the graphics window.
    fn dma_write_byte(&mut self, address: u32, value: u8) {
        if let Some(offset) = self.memory.dma_graphics_window_offset(address) {
            self.gactrlva
                .gvram_write(self.memory.graphics_vram_mut(), offset, value);
        } else {
            self.memory.dma_write_byte(address, value);
        }
    }

    fn start_dma_read(&mut self) {
        let drive = self.fdc.current_drive();
        self.trace_fdc_read(drive);
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            self.finish_dma_command();
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            self.finish_dma_command();
            return;
        }

        let mut remaining = self.dmac.transfer_length(Self::FDC_DMA_CHANNEL);
        let mut address = self.dmac.address(Self::FDC_DMA_CHANNEL);
        let mut transferred = 0usize;
        loop {
            let image = self.floppy.drive(drive);
            let Some((sector, outcome)) = self.fdc.command_sector(image) else {
                self.complete_missing_sector(drive);
                break;
            };
            let data = outcome.read_data(sector);
            if !self.fdc.begin_sector(outcome) {
                break;
            }
            self.floppy.record_drive_access();
            for &byte in &data {
                if remaining == 0 {
                    break;
                }
                self.dma_write_byte(address, byte);
                address = address.wrapping_add(1);
                remaining -= 1;
                transferred += 1;
            }
            if self.fdc.end_command_at_sector() {
                break;
            }
            // The uPD765A advances its sector ID after every sector it reads,
            // so the result phase reports the next sector even when the host
            // terminal count ends the command. Mirror that here.
            let command_ended = self.fdc.advance_sector();
            if remaining == 0 || command_ended {
                self.fdc.complete_success();
                break;
            }
        }
        self.dmac.advance(Self::FDC_DMA_CHANNEL, transferred);
        self.finish_dma_command();
    }

    /// Performs a native-mode WRITE DATA as a block DMA transfer: streams bytes
    /// from memory at the channel-2 address into sectors up to the programmed
    /// count, spanning sectors until the count or the command's EOT is reached.
    fn start_dma_write(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            self.finish_dma_command();
            return;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            self.finish_dma_command();
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            self.finish_dma_command();
            return;
        }

        let sector_size = self.fdc_sector_size();
        let mut remaining = self.dmac.transfer_length(Self::FDC_DMA_CHANNEL);
        let mut address = self.dmac.address(Self::FDC_DMA_CHANNEL);
        let mut transferred = 0usize;
        loop {
            let image = self.floppy.drive(drive);
            let found = self.fdc.command_sector_slot(image);
            let Some((_, outcome)) = self.fdc.command_sector(image) else {
                self.complete_missing_sector(drive);
                break;
            };
            if !self.fdc.begin_sector(outcome) {
                break;
            }
            let mut sector = vec![0u8; sector_size];
            for byte in sector.iter_mut() {
                if remaining == 0 {
                    break;
                }
                *byte = self.dma_read_byte(address);
                address = address.wrapping_add(1);
                remaining -= 1;
                transferred += 1;
            }
            let deleted_mark = self.fdc.is_write_deleted();
            if let Some((track_index, slot)) = found {
                self.floppy
                    .write_sector_at(drive, track_index, slot, &sector, deleted_mark);
            }
            let command_ended = self.fdc.advance_sector();
            if remaining == 0 || command_ended {
                self.fdc.complete_success();
                break;
            }
        }
        self.dmac.advance(Self::FDC_DMA_CHANNEL, transferred);
        self.finish_dma_command();
    }

    /// Performs a native-mode SCAN as a block DMA transfer: compares the bytes
    /// from memory at the channel-2 address with the sectors until a sector ends
    /// the command or the programmed count is reached.
    fn start_dma_scan(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            self.finish_dma_command();
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            self.finish_dma_command();
            return;
        }

        let mut remaining = self.dmac.transfer_length(Self::FDC_DMA_CHANNEL);
        let mut address = self.dmac.address(Self::FDC_DMA_CHANNEL);
        let mut transferred = 0usize;
        let mut empty_sectors = 0;
        loop {
            let image = self.floppy.drive(drive);
            let Some((sector, outcome)) = self.fdc.command_sector(image) else {
                self.complete_missing_sector(drive);
                break;
            };
            let data = outcome.read_data(sector);
            if !self.fdc.begin_sector(outcome) {
                break;
            }
            self.floppy.record_drive_access();
            self.fdc.begin_scan_sector(&data);
            empty_sectors = if self.fdc.execution_sector_done() {
                empty_sectors + 1
            } else {
                0
            };
            while remaining > 0 && !self.fdc.execution_sector_done() {
                let host_byte = self.dma_read_byte(address);
                self.fdc.write_data(host_byte);
                address = address.wrapping_add(1);
                remaining -= 1;
                transferred += 1;
            }
            if remaining == 0 || self.fdc.scan_ends_at_sector() {
                self.fdc.complete_scan();
                break;
            }
            self.fdc.advance_scan_sector();
            if empty_sectors == SCAN_MAX_EMPTY_SECTORS {
                self.complete_missing_sector(drive);
                break;
            }
        }
        self.dmac.advance(Self::FDC_DMA_CHANNEL, transferred);
        self.finish_dma_command();
    }

    /// Performs a native-mode FORMAT TRACK: reads the ID bytes of the sectors
    /// from memory at the channel-2 address, up to the programmed count, and
    /// formats the track with them.
    fn start_dma_format(&mut self) {
        let drive = self.fdc.current_drive();
        if self.reject_format(drive) {
            self.finish_dma_command();
            return;
        }
        let length = self
            .format_id_length()
            .min(self.dmac.transfer_length(Self::FDC_DMA_CHANNEL));
        let address = self.dmac.address(Self::FDC_DMA_CHANNEL);
        let ids: Vec<u8> = (0..length)
            .map(|offset| self.dma_read_byte(address.wrapping_add(offset as u32)))
            .collect();
        self.dmac.advance(Self::FDC_DMA_CHANNEL, length);
        self.format_current_track(drive, &ids);
        self.finish_dma_command();
    }

    /// Starts READ DATA or SCAN.
    fn start_pio_read(&mut self) {
        let drive = self.fdc.current_drive();
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return;
        }
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        }
        self.start_pio_transfer(drive);
    }

    /// Starts the sector named by the current FDC C/H/R/N: loads the read
    /// sector into the PIO FIFO, arms the FIFO for the write sector or arms the
    /// comparison of a SCAN. A skipped sector takes no byte. Returns `false`
    /// when the command ended before the data field.
    fn begin_current_sector(&mut self, drive: usize) -> bool {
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
    fn begin_sector_or_search(&mut self, drive: usize) -> bool {
        let image = self.floppy.drive(drive);
        match self.fdc.command_sector(image) {
            Some((_, outcome)) if outcome.transfers_data() => self.begin_current_sector(drive),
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
        self.scheduler.schedule(Event88Va::FdcDrqByte, end_cycle);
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
    fn advance_pio_sector(&mut self) {
        let drive = self.fdc.current_drive();
        let terminal_count = self.fdc.state.tc;
        if self.sector_search_active() {
            if !self.begin_current_sector(drive) {
                return;
            }
            if !terminal_count && !self.fdc.pio_sector_done() {
                return;
            }
        }
        if self.fdc.state.active_command == FdcCommand::Scan {
            self.advance_pio_scan(drive);
            return;
        }
        if self.fdc.end_command_at_sector() {
            return;
        }
        let ends_before_data = terminal_count && !self.fdc.state.sector_outcome.skipped;
        if ends_before_data || self.fdc.advance_sector() || terminal_count {
            self.fdc.complete_success();
        } else if self.begin_sector_or_search(drive) && self.fdc.pio_sector_done() {
            self.schedule_drq_byte();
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
        if !self.pc88_density_matches(drive) {
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        }
        self.start_pio_transfer(drive);
    }

    /// Ends a SCAN at the current sector or goes on with the next one. A
    /// latched terminal count ends the command at the first sector.
    fn advance_pio_scan(&mut self, drive: usize) {
        let outcome = self.fdc.state.sector_outcome;
        let terminal_count = self.fdc.state.tc;
        if terminal_count && !outcome.skipped && !outcome.ends_command {
            self.fdc.complete_scan_before_data();
        } else if terminal_count || self.fdc.scan_ends_at_sector() {
            self.fdc.complete_scan();
        } else {
            self.fdc.advance_scan_sector();
            if self.begin_sector_or_search(drive) && self.fdc.pio_sector_done() {
                self.schedule_drq_byte();
            }
        }
    }

    /// Starts the transfer of the first sector or the search for it.
    fn start_pio_transfer(&mut self, drive: usize) {
        self.fdc.state.exec_reading = self.fdc.state.active_command == FdcCommand::ReadData;
        if self.begin_sector_or_search(drive) {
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

    /// Ends FORMAT TRACK with an error when the drive has no disk, a write
    /// protected disk or a disk of another density. Returns whether it did.
    fn reject_format(&mut self, drive: usize) -> bool {
        if !self.floppy.has_drive(drive) {
            self.complete_no_disk();
            return true;
        }
        if self.floppy.is_write_protected(drive) {
            self.fdc.complete_error(0, ST1_NOT_WRITABLE, 0);
            return true;
        }
        if !self.pc88_density_matches(drive) {
            if let Some(image) = self.floppy.drive(drive) {
                let selected = self.pc88_drive_media_type(drive);
                common::warn!(
                    "PC-88VA2 FDC FORMAT TRACK density mismatch: drive={drive} selected={selected:?} image={:?}",
                    image.media_type
                );
            }
            self.fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
            return true;
        }
        false
    }

    /// Number of ID bytes of the active FORMAT TRACK: C, H, R and N per sector.
    fn format_id_length(&self) -> usize {
        usize::from(self.fdc.state.eot) * 4
    }

    /// Starts FORMAT TRACK in PIO mode: the CPU streams the ID bytes of the sectors.
    fn start_pio_format(&mut self) {
        let drive = self.fdc.current_drive();
        if self.reject_format(drive) {
            return;
        }
        self.fdc.begin_pio_write(self.format_id_length());
        self.schedule_drq_byte();
    }

    /// Formats the track with the streamed ID bytes.
    fn flush_pio_format(&mut self) {
        let drive = self.fdc.current_drive();
        let ids = self.fdc.take_pio_write_buf().to_vec();
        self.format_current_track(drive, &ids);
    }

    /// Formats the current track with one sector for each C/H/R/N group in `ids`
    /// and ends FORMAT TRACK.
    fn format_current_track(&mut self, drive: usize, ids: &[u8]) {
        let track_index = self.fdc.current_track_index();
        let data_n = self.fdc.state.n;
        let fill_byte = self.fdc.state.dtl;
        let mfm = self.fdc.state.mf;
        let chrn: Vec<(u8, u8, u8, u8)> = ids
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[c, h, r, n]| (c, h, r, n))
            .collect();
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
        self.scheduler.schedule(Event88Va::FdcDrqByte, end_cycle);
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

    /// Raises the delayed interrupt of a finished seek or DMA command. During
    /// READ ID the interrupt of a seek waits until the host has read the result
    /// of the command.
    pub(crate) fn raise_delayed_fdc_interrupt(&mut self) {
        if !self.read_id_active() {
            self.fdc.state.interrupt_pending = true;
        }
        self.update_main_fdc_irq();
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
    use common::Bus;
    use device::floppy::{
        D88Disk, D88MediaType, D88Sector, FloppyImage,
        d88::{
            D88_DELETED_MARK, D88_SINGLE_DENSITY_FLAG, D88_STATUS_DATA_CRC_ERROR,
            D88_STATUS_DELETED, D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
            D88_STATUS_NO_ID_ADDRESS_MARK,
        },
    };

    use super::*;
    use crate::{bus::test_support::test_bus, scheduler::Event88Va};

    const SECTOR_SIZE: usize = 256;
    const SIZE_CODE_256: u8 = 1;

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

    fn read_ready_pio_byte(bus: &mut Pc88VaBus) -> u8 {
        for _ in 0..1024 {
            let event_cycle = bus.next_event_cycle().expect("event while waiting for RQM");
            bus.set_current_cycle(event_cycle);
            if bus.sub_io_read(0xFA).0 & 0x80 != 0 {
                return bus.sub_io_read(0xFB).0;
            }
        }
        panic!("FDC did not release a PIO byte");
    }

    fn write_ready_pio_byte(bus: &mut Pc88VaBus, value: u8) {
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

    #[test]
    fn pio_read_drq_wakes_the_disk_sub_cpu() {
        let mut bus = test_bus();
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
            let mut bus = test_bus();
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
        let mut bus = test_bus();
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
                let mut bus = test_bus();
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
            let mut bus = test_bus();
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
            let new_bus = || test_bus();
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
            let mut bus = test_bus();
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
            let mut bus = test_bus();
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
            let mut bus = test_bus();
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
            let mut bus = test_bus();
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
        let mut bus = test_bus();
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
                let mut bus = test_bus();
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
        let mut bus = test_bus();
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
        let result_bytes: Vec<u8> = (0..7).map(|_| bus.sub_io_read(0xFB).0).collect();
        assert_eq!(result_bytes[0] & 0xC0, 0x40);
        assert_eq!(
            result_bytes[1] & ST1_MISSING_ADDRESS_MARK,
            ST1_MISSING_ADDRESS_MARK
        );
    }

    #[test]
    fn pio_format_track_accepts_matching_2hd_mode() {
        let mut bus = test_bus();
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

    // --- Main-CPU (native DMA) floppy path ---

    const HD_SECTOR_SIZE: usize = 1024;
    const SIZE_CODE_1024: u8 = 3;
    /// uPD765A interrupt vector on the main 8259 (slave IR3 = IRQ 11).
    const FDC_IRQ_VECTOR: u8 = 0x13;
    /// DMA target inside plain main RAM (page 3).
    const DMA_TARGET: u32 = 0x3_0000;

    /// A 1024-byte (N=3) 2HD sector whose bytes encode its record number.
    fn hd_sector(record: u8, sector_count: u16) -> D88Sector {
        D88Sector {
            cylinder: 0,
            head: 0,
            record,
            size_code: SIZE_CODE_1024,
            sector_count,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: (0..HD_SECTOR_SIZE)
                .map(|index| record.wrapping_mul(0x20).wrapping_add(index as u8))
                .collect(),
            source_offset: None,
        }
    }

    /// A 2HD disk with `num_sectors` 1024-byte sectors on track 0 (R1..=N).
    fn hd_track0_image(num_sectors: u8) -> FloppyImage {
        let sectors: Vec<D88Sector> = (1..=num_sectors)
            .map(|record| hd_sector(record, u16::from(num_sectors)))
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("DMA"),
            false,
            D88MediaType::Disk2HD,
            vec![Some(sectors)],
        ))
    }

    /// Masks the 8259s so only the FDC interrupt (slave IR3 / IRQ 11) can be
    /// delivered, making IRQ assertions deterministic.
    fn isolate_fdc_irq(bus: &mut Pc88VaBus) {
        bus.io_write(0x18A, 0x7F); // master: only the slave cascade (IR7) open
        bus.io_write(0x186, 0xF7); // slave: only IR3 (IRQ 11) open
    }

    /// Selects 2HD DMA-mode access and arms uPD71071 channel 2 for `length` bytes.
    fn setup_dma(bus: &mut Pc88VaBus, address: u32, length: u16) {
        bus.io_write(0x1B2, 0x01); // 2HD density, drive 0
        bus.io_write(0x1B0, 0x01); // FDC DMA mode
        bus.io_write(0x161, 0x02); // select DMA channel 2
        let count = length - 1;
        bus.io_write(0x162, count as u8);
        bus.io_write(0x163, (count >> 8) as u8);
        bus.io_write(0x164, address as u8);
        bus.io_write(0x165, (address >> 8) as u8);
        bus.io_write(0x166, (address >> 16) as u8);
        bus.io_write(0x16F, 0xFB); // unmask DMA channel 2
        isolate_fdc_irq(bus);
    }

    /// Issues a main-path data command (opcode includes the MFM bit) for drive 0.
    fn issue_data_command(bus: &mut Pc88VaBus, opcode: u8, head: u8, c: u8, r: u8, n: u8, eot: u8) {
        bus.io_write(0x1BA, opcode);
        let hd_us = (head & 1) << 2;
        for param in [hd_us, c, head, r, n, eot, 0x1B, 0xFF] {
            bus.io_write(0x1BA, param);
        }
    }

    /// Advances the scheduler to the given FDC completion event so the deferred
    /// main IRQ asserts.
    fn fire_fdc_completion(bus: &mut Pc88VaBus, event: Event88Va) {
        let fire = bus.scheduler.state.fire_cycles[event as usize].expect("completion scheduled");
        bus.set_current_cycle(fire);
    }

    /// Reads the seven-byte result phase through the main data port.
    fn read_result(bus: &mut Pc88VaBus) -> [u8; 7] {
        let mut result = [0u8; 7];
        for byte in result.iter_mut() {
            *byte = bus.io_read(0x1BA).0;
        }
        result
    }

    #[test]
    fn dma_read_transfers_sector_to_memory() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        // The block transfer runs synchronously: sector 2 lands at the target.
        for index in 0..HD_SECTOR_SIZE {
            let expected = 2u8.wrapping_mul(0x20).wrapping_add(index as u8);
            assert_eq!(
                bus.read_byte(DMA_TARGET + index as u32),
                expected,
                "byte {index}"
            );
        }
        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0xC0, 0x00, "ST0 reports normal termination");
    }

    #[test]
    fn dma_read_reaches_graphics_vram_through_the_cpu_bank() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x153, 0x44); // graphics VRAM window
        setup_dma(&mut bus, 0xD_0002, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        for index in 0..HD_SECTOR_SIZE {
            let expected = 2u8.wrapping_mul(0x20).wrapping_add(index as u8);
            assert_eq!(
                bus.memory.graphics_vram()[0x3_0002 + index],
                expected,
                "byte {index}"
            );
        }
    }

    #[test]
    fn dma_write_reads_graphics_vram_through_the_cpu_bank() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x153, 0x44); // graphics VRAM window
        for index in 0..HD_SECTOR_SIZE {
            bus.write_byte(0xB_0000 + index as u32, 0xC0u8.wrapping_add(index as u8));
        }
        setup_dma(&mut bus, 0xB_0000, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x45, 0, 0, 3, SIZE_CODE_1024, 8);

        let written = bus
            .floppy
            .read_sector_data(0, 0, 0, 0, 3, SIZE_CODE_1024)
            .expect("sector 3 exists");
        for (index, byte) in written.iter().enumerate() {
            assert_eq!(*byte, 0xC0u8.wrapping_add(index as u8), "byte {index}");
        }
    }

    #[test]
    fn dma_bank_port_selects_the_window_of_the_dma() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x153, 0x44); // graphics VRAM window of the CPU
        bus.io_write(0x180, 0x81); // text VRAM window of the DMA
        setup_dma(&mut bus, 0xA_0000, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        assert_eq!(bus.memory.text_vram()[..4], [0x40, 0x41, 0x42, 0x43]);
        assert_eq!(bus.memory.graphics_vram()[..4], [0; 4]);
    }

    #[test]
    fn dma_bank_port_without_its_enable_bit_keeps_the_cpu_bank() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x153, 0x44); // graphics VRAM window of the CPU
        bus.io_write(0x180, 0x01); // text VRAM bank, bit 7 clear
        setup_dma(&mut bus, 0xA_0000, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        assert_eq!(bus.memory.graphics_vram()[..4], [0x40, 0x41, 0x42, 0x43]);
        assert_eq!(bus.memory.text_vram()[..4], [0; 4]);
    }

    #[test]
    fn dma_read_follows_the_write_planes_of_the_access_controller() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x153, 0x44); // graphics VRAM window, multi-plane
        bus.io_write(0x510, 0x01); // extended access mode
        bus.io_write(0x516, 0x0A); // planes 1 and 3 are protected
        bus.io_write(0x518, 0x10); // the written data goes to the planes
        setup_dma(&mut bus, 0xA_0000, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        let sector = [0x40, 0x41, 0x42, 0x43];
        for (plane, expected) in [sector, [0; 4], sector, [0; 4]].into_iter().enumerate() {
            let start = plane * 0x1_0000;
            assert_eq!(
                bus.memory.graphics_vram()[start..start + 4],
                expected,
                "plane {plane}"
            );
        }
    }

    #[test]
    fn dma_read_advances_result_sector() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        let result = read_result(&mut bus);
        assert_eq!(result[3], 0, "C unchanged");
        assert_eq!(result[5], 3, "result reports the next sector after R2");
    }

    #[test]
    fn dma_read_spans_multiple_sectors() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, (HD_SECTOR_SIZE * 2) as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 1, SIZE_CODE_1024, 8);

        assert_eq!(bus.read_byte(DMA_TARGET), 1u8.wrapping_mul(0x20));
        assert_eq!(
            bus.read_byte(DMA_TARGET + HD_SECTOR_SIZE as u32),
            2u8.wrapping_mul(0x20)
        );
        let result = read_result(&mut bus);
        assert_eq!(result[5], 3, "result reports the next sector after R1+R2");
    }

    #[test]
    fn dma_read_missing_sector_reports_error() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        // Sector 9 does not exist on the eight-sector track.
        issue_data_command(&mut bus, 0x46, 0, 0, 9, SIZE_CODE_1024, 9);

        let result = read_result(&mut bus);
        assert_eq!(result[0] & 0x40, 0x40, "ST0 abnormal termination");
        assert_eq!(result[1], 0x04, "ST1 no data");
    }

    #[test]
    fn dma_read_raises_main_irq_11() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);

        assert!(
            !bus.pic.has_pending_irq(),
            "completion interrupt is deferred until the event fires"
        );
        fire_fdc_completion(&mut bus, Event88Va::FdcResultComplete);
        assert!(bus.pic.has_pending_irq());
        assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);
    }

    #[test]
    fn dma_write_transfers_memory_to_sector() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        for index in 0..HD_SECTOR_SIZE {
            bus.write_byte(DMA_TARGET + index as u32, 0xC0u8.wrapping_add(index as u8));
        }
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x45, 0, 0, 3, SIZE_CODE_1024, 8);

        let written = bus
            .floppy
            .read_sector_data(0, 0, 0, 0, 3, SIZE_CODE_1024)
            .expect("sector 3 exists")
            .to_vec();
        for (index, byte) in written.iter().enumerate() {
            assert_eq!(
                *byte,
                0xC0u8.wrapping_add(index as u8),
                "written byte {index}"
            );
        }
    }

    /// The track ends with sector 8. The write of sector 9 fails without a DMA
    /// transfer.
    #[test]
    fn dma_write_to_a_missing_sector_reports_error() {
        for (first_record, sector_count) in [(9, 1), (8, 2)] {
            let mut bus = test_bus();
            bus.insert_floppy(0, hd_track0_image(8), None);
            setup_dma(&mut bus, DMA_TARGET, (HD_SECTOR_SIZE * sector_count) as u16);
            issue_data_command(&mut bus, 0x45, 0, 0, first_record, SIZE_CODE_1024, 10);

            assert_eq!(
                read_result(&mut bus),
                [0x40, 0x04, 0, 0, 0, 9, SIZE_CODE_1024]
            );
            let transferred = HD_SECTOR_SIZE * (sector_count - 1);
            assert_eq!(
                bus.dmac
                    .address(Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL),
                DMA_TARGET + transferred as u32
            );
            assert_eq!(bus.floppy.is_drive_dirty(0), transferred > 0);
        }
    }

    /// Places the ID bytes of `sector_count` 1024-byte sectors at the DMA target,
    /// arms a transfer of `length` bytes and issues FORMAT TRACK with the fill
    /// byte 0x5A for drive 0.
    fn issue_dma_format(bus: &mut Pc88VaBus, sector_count: u8, length: u16) {
        for record in 1..=sector_count {
            let address = DMA_TARGET + u32::from(record - 1) * 4;
            for (offset, byte) in [0, 0, record, SIZE_CODE_1024].into_iter().enumerate() {
                bus.write_byte(address + offset as u32, byte);
            }
        }
        setup_dma(bus, DMA_TARGET, length);
        for byte in [0x4D, 0x00, SIZE_CODE_1024, sector_count, 0x74, 0x5A] {
            bus.io_write(0x1BA, byte);
        }
    }

    #[test]
    fn dma_format_track_reads_the_ids_from_memory() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(2), None);
        issue_dma_format(&mut bus, 8, 32);

        assert_eq!(bus.floppy.sector_count(0, 0), 8);
        for record in 1..=8 {
            let data = bus
                .floppy
                .read_sector_data(0, 0, 0, 0, record, SIZE_CODE_1024)
                .expect("formatted sector exists");
            assert_eq!(data, [0x5A; HD_SECTOR_SIZE], "sector {record}");
        }
        assert!(bus.floppy.is_drive_dirty(0));
        let channel = Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL;
        assert_eq!(bus.dmac.address(channel), DMA_TARGET + 32);
        assert!(bus.dmac.terminal_count(channel));

        assert!(!bus.pic.has_pending_irq());
        fire_fdc_completion(&mut bus, Event88Va::FdcResultComplete);
        assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);
        assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
    }

    #[test]
    fn dma_format_track_stops_at_the_programmed_count() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(2), None);
        issue_dma_format(&mut bus, 8, 16);

        assert_eq!(bus.floppy.sector_count(0, 0), 4);
        assert_eq!(
            bus.dmac
                .address(Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL),
            DMA_TARGET + 16
        );
    }

    /// FORMAT TRACK fails without a DMA transfer and raises its interrupt.
    #[test]
    fn dma_format_track_reports_an_unusable_disk() {
        let mut protected = hd_track0_image(2);
        protected.write_protected = true;
        for (image, expected_st1) in [
            (protected, ST1_NOT_WRITABLE),
            (single_sector_image(), ST1_MISSING_ADDRESS_MARK),
        ] {
            let mut bus = test_bus();
            bus.insert_floppy(0, image, None);
            issue_dma_format(&mut bus, 8, 32);

            assert!(!bus.floppy.is_drive_dirty(0));
            assert_eq!(
                bus.dmac
                    .address(Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL),
                DMA_TARGET
            );
            fire_fdc_completion(&mut bus, Event88Va::FdcResultComplete);
            assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);
            assert_eq!(read_result(&mut bus)[..2], [0x40, expected_st1]);
        }
    }

    /// Sector 2 of three sectors carries a data address mark and a D88 status.
    /// The DMA count covers two sectors.
    #[test]
    fn dma_command_follows_the_mark_and_the_defect_of_a_sector() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0, D88_STATUS_DATA_CRC_ERROR);
        const ID_CRC: (u8, u8) = (0, D88_STATUS_ID_CRC_ERROR);

        for (mark, command, first_record, read_records, expected) in [
            (DELETED, 0x46, 1, vec![1, 2], [0, 0, 0x40, 0, 0, 2]),
            (DELETED, 0x66, 1, vec![1, 3], [0, 0, 0x40, 1, 0, 1]),
            (DELETED, 0x4C, 2, vec![2, 3], [0, 0, 0x40, 0, 0, 3]),
            (DATA_CRC, 0x46, 2, vec![2], [0x40, 0x20, 0x20, 0, 0, 2]),
            (ID_CRC, 0x46, 1, vec![1], [0x40, 0x20, 0, 0, 0, 2]),
            (ID_CRC, 0x45, 2, vec![], [0x40, 0x20, 0, 0, 0, 2]),
        ] {
            let mut image = hd_track0_image(3);
            let marked = image.sector_at_index_mut(0, 1).expect("sector 2");
            (marked.deleted, marked.status) = mark;
            let mut bus = test_bus();
            bus.insert_floppy(0, image, None);
            setup_dma(&mut bus, DMA_TARGET, (HD_SECTOR_SIZE * 2) as u16);
            issue_data_command(&mut bus, command, 0, 0, first_record, SIZE_CODE_1024, 3);

            assert_eq!(
                read_result(&mut bus)[..6],
                expected,
                "{mark:X?} {command:#04X}"
            );
            for (index, &record) in read_records.iter().enumerate() {
                let address = DMA_TARGET + (index * HD_SECTOR_SIZE) as u32;
                assert_eq!(bus.read_byte(address), record * 0x20);
            }
            assert_eq!(
                bus.dmac
                    .address(Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL),
                DMA_TARGET + (read_records.len() * HD_SECTOR_SIZE) as u32
            );
            assert!(!bus.floppy.is_drive_dirty(0));
        }
    }

    /// The rows name the mark of sector 2, the command, R, EOT, STP, the host
    /// value of the first 1024 bytes and of the rest, the DMA length, the result
    /// and the number of transferred bytes. `MATCH` fits every sector and `MISS`
    /// none. The DMA status reports a terminal count only for a full transfer.
    #[test]
    fn dma_scan_result_names_the_verdict_and_the_position() {
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const NORMAL: (u8, u8) = (0, 0);
        const MATCH: u8 = 0xFF;
        const MISS: u8 = 0x5A;

        for (mark, command, record, end_of_track, step, host, length, expected, transferred) in [
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                [MATCH, MATCH],
                4096,
                [0, 0, 0x08, 0, 0, 1],
                1024,
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                [MISS, MATCH],
                4096,
                [0, 0, 0x08, 0, 0, 2],
                2048,
            ),
            (
                NORMAL,
                0x51,
                3,
                3,
                1,
                [MISS, MISS],
                4096,
                [0, 0, 0x04, 1, 0, 1],
                1024,
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                [MISS, MISS],
                1024,
                [0, 0, 0x04, 0, 0, 2],
                1024,
            ),
            (
                NORMAL,
                0x51,
                1,
                3,
                1,
                [MATCH, MISS],
                100,
                [0, 0, 0x04, 0, 0, 1],
                100,
            ),
            (
                NORMAL,
                0x51,
                2,
                3,
                2,
                [MISS, MISS],
                4096,
                [0x40, 0x04, 0, 0, 0, 4],
                1024,
            ),
            (
                NORMAL,
                0xD1,
                3,
                3,
                1,
                [MISS, MATCH],
                4096,
                [0x04, 0, 0x08, 0, 1, 1],
                2048,
            ),
            (
                DELETED,
                0x51,
                1,
                3,
                1,
                [MISS, MISS],
                4096,
                [0, 0, 0x44, 0, 0, 2],
                2048,
            ),
            (
                DELETED,
                0x71,
                1,
                3,
                1,
                [MISS, MISS],
                4096,
                [0, 0, 0x44, 1, 0, 1],
                2048,
            ),
        ] {
            let mut track: Vec<D88Sector> = (1..=3).map(|record| hd_sector(record, 3)).collect();
            let mut side_1 = track.clone();
            for sector in &mut side_1 {
                sector.head = 1;
            }
            (track[1].deleted, track[1].status) = mark;
            let image = FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("SCAN"),
                false,
                D88MediaType::Disk2HD,
                vec![Some(track), Some(side_1)],
            ));
            let mut bus = test_bus();
            bus.insert_floppy(0, image, None);
            for offset in 0..4096 {
                let value = host[usize::from(offset >= HD_SECTOR_SIZE as u32)];
                bus.write_byte(DMA_TARGET + offset, value);
            }
            setup_dma(&mut bus, DMA_TARGET, length);
            for byte in [
                command,
                0,
                0,
                0,
                record,
                SIZE_CODE_1024,
                end_of_track,
                0x1B,
                step,
            ] {
                bus.io_write(0x1BA, byte);
            }
            fire_fdc_completion(&mut bus, Event88Va::FdcResultComplete);
            assert!(bus.fdc.state.interrupt_pending);
            assert_eq!(
                read_result(&mut bus)[..6],
                expected,
                "{mark:X?} {command:#04X}"
            );
            assert_eq!(
                bus.dmac
                    .address(Pc88VaBus::<common::NoTrace>::FDC_DMA_CHANNEL),
                DMA_TARGET + transferred
            );
            let count = u16::from_le_bytes([bus.io_read(0x162).0, bus.io_read(0x163).0]);
            assert_eq!(count, (length - 1).wrapping_sub(transferred as u16));
            let terminal_count = u32::from(length) == transferred;
            assert_eq!(bus.io_read(0x16B).0, u8::from(terminal_count) << 2);
        }
    }

    /// The track has the empty records 0 to 255. A step of 2 from record 2 never
    /// reaches the odd EOT.
    #[test]
    fn dma_scan_of_only_empty_sectors_ends_with_an_error() {
        let sectors = (0..=u8::MAX)
            .map(|record| D88Sector {
                data: Vec::new(),
                ..hd_sector(record, 256)
            })
            .collect();
        let mut bus = test_bus();
        bus.insert_floppy(
            0,
            FloppyImage::from_d88(D88Disk::from_tracks(
                String::from("EMPTY"),
                false,
                D88MediaType::Disk2HD,
                vec![Some(sectors)],
            )),
            None,
        );
        setup_dma(&mut bus, DMA_TARGET, 1024);
        for byte in [0x51, 0, 0, 0, 2, SIZE_CODE_1024, 5, 0x1B, 2] {
            bus.io_write(0x1BA, byte);
        }
        assert_eq!(
            read_result(&mut bus),
            [0x40, 0x04, 0, 0, 0, 2, SIZE_CODE_1024]
        );
    }

    #[test]
    fn recalibrate_raises_main_irq_in_dma_mode() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        bus.io_write(0x1B0, 0x01); // DMA mode
        isolate_fdc_irq(&mut bus);

        // SPECIFY timing, then RECALIBRATE drive 0.
        for byte in [0x03, 0xDF, 0x30] {
            bus.io_write(0x1BA, byte);
        }
        bus.io_write(0x1BA, 0x07);
        bus.io_write(0x1BA, 0x00);

        assert!(!bus.pic.has_pending_irq(), "seek interrupt is deferred");
        fire_fdc_completion(&mut bus, Event88Va::FdcSeekComplete);
        assert!(bus.pic.has_pending_irq());
        assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);

        // The ISR's SENSE INTERRUPT STATUS returns seek-end ST0 and PCN 0.
        bus.io_write(0x1BA, 0x08);
        let st0 = bus.io_read(0x1BA).0;
        let pcn = bus.io_read(0x1BA).0;
        assert_eq!(st0 & 0x20, 0x20, "ST0 seek-end set");
        assert_eq!(pcn, 0, "recalibrated to track 0");
    }

    #[test]
    fn sub_irq_gated_off_in_dma_mode() {
        let mut bus = test_bus();
        bus.fdc.state.interrupt_pending = true;

        bus.io_write(0x1B0, 0x01); // DMA mode: the main CPU owns the FDC
        assert!(
            !bus.sub_irq_pending(),
            "sub-CPU must not consume the main-path FDC interrupt"
        );

        bus.io_write(0x1B0, 0x00); // PIO mode: the sub-CPU owns the FDC again
        assert!(bus.sub_irq_pending());
    }

    #[test]
    fn dma_read_and_write_record_floppy_activity_until_taken() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        assert!(bus.take_drive_activity().is_idle());

        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x46, 0, 0, 2, SIZE_CODE_1024, 8);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00);
        assert_eq!(
            bus.take_drive_activity(),
            common::DriveActivity {
                floppy: true,
                ..common::DriveActivity::default()
            }
        );
        assert!(bus.take_drive_activity().is_idle());

        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        issue_data_command(&mut bus, 0x45, 0, 0, 3, SIZE_CODE_1024, 8);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00);
        assert!(bus.floppy.is_drive_dirty(0));
        assert!(bus.take_drive_activity().floppy);
    }

    /// The MFM track holds the sectors 1 to 3. A seek of drive 1 ends during
    /// the execution of the first READ ID and between the command bytes of the
    /// second one. Its interrupt follows the result. The state restores inside of
    /// every command. A reset ends the last command.
    #[test]
    fn read_id_returns_the_next_id_of_the_recording_mode() {
        let mut bus = test_bus();
        let revolution = u64::from(bus.clocks.main_clock_hz) / 6;
        bus.insert_floppy(0, hd_track0_image(3), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
        bus.set_current_cycle(revolution / 2);

        for (command, seek_lead, expected_record) in [
            (0x0A, Some(0), None),
            (0x4A, Some(SEEK_INTERRUPT_DELAY_CYCLES), Some(1)),
            (0x4A, None, Some(2)),
            (0x4A, None, Some(3)),
            (0x4A, None, Some(1)),
        ] {
            if seek_lead.is_some() {
                for byte in [0x0F, 0x01, 0x02] {
                    bus.io_write(0x1BA, byte);
                }
            }
            bus.io_write(0x1BA, command);
            bus.set_current_cycle(bus.current_cycle + seek_lead.unwrap_or(0));
            let start = bus.current_cycle;
            bus.io_write(0x1BA, 0x00);
            let state = bus
                .capture_runtime_state()
                .expect("capture of the bus state");
            bus.restore_runtime_state(state)
                .expect("restore of the bus state");
            while bus.fdc.state.phase == FdcPhase::Execution {
                assert_eq!(bus.io_read(0x1B8).0 & 0x90, 0x10, "busy without a request");
                assert!(!bus.has_irq());
                let event_cycle = bus.next_event_cycle().expect("end of READ ID");
                bus.set_current_cycle(event_cycle);
            }
            let elapsed = bus.current_cycle - start;
            assert!(bus.has_irq());
            let result = read_result(&mut bus);
            if let Some(record) = expected_record {
                assert_eq!(result, [0, 0, 0, 0, 0, record, SIZE_CODE_1024]);
                assert!((1..revolution).contains(&elapsed));
            } else {
                assert_eq!(result[..3], [0x40, 0x01, 0]);
                assert_eq!(bus.current_cycle, 2 * revolution);
            }
            if seek_lead.is_some() {
                assert!(bus.has_irq(), "the seek of drive 1 ended");
                bus.io_write(0x1BA, 0x08);
                assert_eq!([0; 2].map(|_: u8| bus.io_read(0x1BA).0), [0x21, 0x02]);
            }
        }

        bus.io_write(0x1BA, 0x4A);
        bus.io_write(0x1BA, 0x00);
        bus.io_write(0x1B6, 0x80);
        fire_fdc_completion(&mut bus, Event88Va::FdcDrqByte);
        assert_eq!(bus.io_read(0x1B8).0, 0x80);
        assert!(!bus.has_irq());
    }

    #[test]
    fn read_id_seek_media_handling_and_state_record_no_floppy_activity() {
        let mut bus = test_bus();
        bus.insert_floppy(0, hd_track0_image(8), None);
        setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);

        bus.io_write(0x1BA, 0x4A);
        bus.io_write(0x1BA, 0x00);
        fire_fdc_completion(&mut bus, Event88Va::FdcDrqByte);
        assert_eq!(read_result(&mut bus)[0] & 0xC0, 0x00);
        for byte in [0x0F, 0x00, 0x02] {
            bus.io_write(0x1BA, byte);
        }
        fire_fdc_completion(&mut bus, Event88Va::FdcSeekComplete);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        bus.restore_runtime_state(state)
            .expect("restore of the bus state");
        bus.flush_floppies().expect("flush succeeds");
        bus.eject_floppy(0);
        bus.insert_floppy(0, hd_track0_image(8), None);

        assert!(bus.take_drive_activity().is_idle());
    }

    /// Sector 1 is on the track in FM and in MFM. Each command reads and writes
    /// the copy of its recording mode.
    #[test]
    fn dma_of_a_mixed_track_answers_in_the_recording_mode_of_the_command() {
        let mut fm_sector = hd_sector(1, 2);
        fm_sector.mfm_flag = D88_SINGLE_DENSITY_FLAG;
        fm_sector.data.fill(0xF1);
        let image = FloppyImage::from_d88(D88Disk::from_tracks(
            String::from("MIXED"),
            false,
            D88MediaType::Disk2HD,
            vec![Some(vec![fm_sector, hd_sector(1, 2)])],
        ));
        let mut bus = test_bus();
        bus.insert_floppy(0, image, None);

        for (mode, slot, first_value) in [(0x00, 0, 0xF1), (0x40, 1, 0x20)] {
            setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
            issue_data_command(&mut bus, mode | 0x06, 0, 0, 1, SIZE_CODE_1024, 1);
            assert_eq!(bus.read_byte(DMA_TARGET), first_value);
            assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);

            let written_value = 0x50 + slot as u8;
            for index in 0..HD_SECTOR_SIZE as u32 {
                bus.write_byte(DMA_TARGET + index, written_value);
            }
            setup_dma(&mut bus, DMA_TARGET, HD_SECTOR_SIZE as u16);
            issue_data_command(&mut bus, mode | 0x05, 0, 0, 1, SIZE_CODE_1024, 1);
            assert_eq!(read_result(&mut bus)[..3], [0, 0, 0]);
            let written = bus.floppy.sector_at_index(0, 0, slot).unwrap();
            assert_eq!(written.data, [written_value; HD_SECTOR_SIZE]);
        }
        let fm_sector = bus.floppy.sector_at_index(0, 0, 0).unwrap();
        assert_eq!(fm_sector.data, [0x50; HD_SECTOR_SIZE]);
    }
}
