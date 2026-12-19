//! AT FDC glue: ports 0x3F0-0x3F7, IRQ 6, DMA channel 2.
//!
//! Commands execute through the immediate-DMA model: the FDC action arms a
//! short execution delay, the execution event moves whole sectors through
//! DMA channel 2, and a completion event raises IRQ 6 when the DOR gate is
//! open. Seek completion is paced by the SPECIFY step rate time.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::upd765a_fdc::{
    DorEffect, FdcAction, FdcCommand, ST0_NOT_READY, ST1_MISSING_ADDRESS_MARK, ST1_NOT_WRITABLE,
};
use stack_vec::StackVec;

use crate::{
    bus::{AtBus, IRQ_FDC},
    scheduler::EventAt,
};

/// DMA channel wired to the FDC on the AT.
const FDC_DMA_CHANNEL: usize = 2;

/// Delay from command assembly to execution, in microseconds.
const FDC_EXECUTION_DELAY_MICROS: u64 = 200;

/// Delay from execution completion to the interrupt, in microseconds.
const FDC_INTERRUPT_DELAY_MICROS: u64 = 100;

/// Delay from reset release to the drive polling interrupt, in microseconds.
const FDC_RESET_POLL_MICROS: u64 = 8;

/// Maximum sector IDs accepted by one FORMAT TRACK command.
const FORMAT_TRACK_MAX_SECTORS: usize = 40;

/// Number of consecutive SCAN sectors without a compared byte that ends the
/// command. The sector number has wrapped by then.
const SCAN_MAX_EMPTY_SECTORS: usize = 256;

impl<T: TraceSink> AtBus<T> {
    /// Reads one FDC register (ports 0x3F0-0x3F5 and 0x3F7).
    pub(super) fn fdc_io_read(&mut self, port: u16) -> u8 {
        match port {
            0x3F2 => self.fdc.read_dor(),
            0x3F4 => self.fdc.read_main_status(),
            0x3F5 => self.fdc.chip_mut().read_data(),
            0x3F7 => self.fdc.read_dir(),
            _ => super::OPEN_BUS_BYTE,
        }
    }

    /// Writes one FDC register (ports 0x3F0-0x3F5 and 0x3F7).
    pub(super) fn fdc_io_write(&mut self, port: u16, value: u8) {
        match port {
            0x3F2 => {
                let effect = self.fdc.write_dor(value);
                self.on_fdc_dor_effect(effect);
            }
            0x3F4 => {
                if self.fdc.write_dsr(value) {
                    self.schedule_fdc_reset_poll();
                }
            }
            0x3F5 => {
                let cylinders_before = self.fdc.chip().state.drive_cylinder;
                let action = self.fdc.write_data(value);
                self.on_fdc_action(action, cylinders_before);
            }
            0x3F7 => self.fdc.write_ccr(value),
            _ => {}
        }
    }

    /// Applies the bus-side effects of a DOR write.
    fn on_fdc_dor_effect(&mut self, effect: DorEffect) {
        if effect.irq_gate_dropped {
            self.clear_irq(IRQ_FDC);
        }
        if effect.reset_started {
            self.fdc_reset_poll_pending = false;
            self.scheduler.cancel(EventAt::FdcExecution);
            self.scheduler.cancel(EventAt::FdcInterrupt);
            self.update_next_event_cycle();
        }
        if effect.reset_released {
            self.schedule_fdc_reset_poll();
        }
        // Re-opening the gate delivers an interrupt that completed while the
        // gate was closed.
        if effect.irq_gate_raised
            && self.fdc.irq_enabled()
            && self.fdc.chip_mut().take_interrupt_pending()
        {
            self.raise_irq(IRQ_FDC);
        }
    }

    /// Schedules the post-reset drive polling interrupt.
    fn schedule_fdc_reset_poll(&mut self) {
        self.fdc_reset_poll_pending = true;
        let cycles =
            (u64::from(self.clocks.cpu_clock_hz) * FDC_RESET_POLL_MICROS / 1_000_000).max(1);
        self.scheduler
            .schedule(EventAt::FdcInterrupt, self.current_cycle + cycles);
        self.update_next_event_cycle();
    }

    /// Dispatches the action returned by an assembled FDC command.
    fn on_fdc_action(&mut self, action: FdcAction, cylinders_before: [u8; 4]) {
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => {
                self.fdc.chip_mut().complete_seek_at_once(drive, target);
                self.schedule_fdc_seek_interrupt(cylinders_before);
            }
            FdcAction::StartReadData
            | FdcAction::StartWriteData
            | FdcAction::StartReadId
            | FdcAction::StartFormatTrack
            | FdcAction::StartScan => self.schedule_fdc_execution(),
        }
    }

    /// Defers the seek/recalibrate completion by the stepped distance
    /// at the SPECIFY step rate time (milliseconds per step = 16 - SRT).
    fn schedule_fdc_seek_interrupt(&mut self, cylinders_before: [u8; 4]) {
        self.fdc.chip_mut().state.interrupt_pending = false;
        let drive = (self.fdc.chip().state.params[0] & 0x03) as usize;
        self.fdc.chip_mut().defer_drive_status(drive);
        self.fdc.clear_disk_change_on_step(drive);
        let steps = cylinders_before[drive].abs_diff(self.fdc.chip().state.drive_cylinder[drive]);
        let step_milliseconds = 16 - u64::from(self.fdc.chip().state.srt & 0x0F);
        let cycles =
            u64::from(steps).max(1) * step_milliseconds * u64::from(self.clocks.cpu_clock_hz)
                / 1000;
        self.scheduler
            .schedule(EventAt::FdcInterrupt, self.current_cycle + cycles.max(1));
        self.update_next_event_cycle();
    }

    /// Schedules the command execution event.
    fn schedule_fdc_execution(&mut self) {
        let cycles =
            (u64::from(self.clocks.cpu_clock_hz) * FDC_EXECUTION_DELAY_MICROS / 1_000_000).max(1);
        self.scheduler
            .schedule(EventAt::FdcExecution, self.current_cycle + cycles);
        self.update_next_event_cycle();
    }

    /// Schedules the completion interrupt event.
    fn schedule_fdc_interrupt(&mut self) {
        let cycles =
            (u64::from(self.clocks.cpu_clock_hz) * FDC_INTERRUPT_DELAY_MICROS / 1_000_000).max(1);
        self.scheduler
            .schedule(EventAt::FdcInterrupt, self.current_cycle + cycles);
        self.update_next_event_cycle();
    }

    /// Delivers a deferred FDC interrupt: reset polling statuses, released
    /// seek statuses, and command completions.
    pub(super) fn handle_fdc_interrupt(&mut self) {
        if self.fdc_reset_poll_pending {
            self.fdc_reset_poll_pending = false;
            self.fdc.raise_reset_polling_status();
        }
        if self.fdc.chip().has_waiting_drive_status() {
            self.fdc.chip_mut().release_waiting_drive_statuses();
        }
        if self.fdc.irq_enabled() && self.fdc.chip_mut().take_interrupt_pending() {
            self.raise_irq(IRQ_FDC);
        }
    }

    /// Executes the armed FDC command through DMA channel 2.
    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize, track_index: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::AT_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let state = &self.fdc.chip().state;
        self.tracer.trace(
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.cpu_clock_hz)),
            ),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::AT_FDC,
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

    pub(super) fn handle_fdc_execution(&mut self) {
        match self.fdc.chip().state.active_command {
            FdcCommand::ReadData => self.handle_fdc_read_data(),
            FdcCommand::ReadId => self.handle_fdc_read_id(),
            FdcCommand::WriteData => self.handle_fdc_write_data(),
            FdcCommand::FormatTrack => self.handle_fdc_format_track(),
            FdcCommand::Scan => self.handle_fdc_scan(),
            FdcCommand::None => {}
        }
        self.schedule_fdc_interrupt();
    }

    /// Ends a data command whose sector the disk does not have.
    fn complete_fdc_missing_sector(&mut self, drive: usize) {
        let (st1, st2) = self.fdc.chip().missing_sector_status(self.fdc.drive(drive));
        self.fdc.chip_mut().complete_error(0, st1, st2);
    }

    /// Starts the sector named by C/H/R/N and returns the data that a read or a
    /// SCAN of it uses. Returns `None` when the command ends before the data
    /// field.
    fn begin_fdc_sector(&mut self, drive: usize) -> Option<Vec<u8>> {
        let Some((sector, outcome)) = self.fdc.chip().command_sector(self.fdc.drive(drive)) else {
            self.complete_fdc_missing_sector(drive);
            return None;
        };
        let data = outcome.read_data(sector);
        if !self.fdc.chip_mut().begin_sector(outcome) {
            return None;
        }
        self.fdc.record_drive_access();
        Some(data)
    }

    fn handle_fdc_read_data(&mut self) {
        let drive = self.fdc.chip().current_drive();
        self.trace_fdc_read(drive, self.fdc.chip().current_track_index());

        if !self.fdc.has_drive(drive) {
            self.fdc
                .chip_mut()
                .complete_error(ST0_NOT_READY, 0x00, 0x00);
            return;
        }
        if !self.fdc.data_rate_matches(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_MISSING_ADDRESS_MARK, 0x00);
            return;
        }

        while let Some(data) = self.begin_fdc_sector(drive) {
            let dma_result = self.dma.transfer_write_to_memory(FDC_DMA_CHANNEL, &data);
            for (address, byte) in &dma_result.writes {
                self.memory.write_physical(*address, *byte);
            }

            if dma_result.terminal_count {
                self.fdc.chip_mut().signal_terminal_count();
            }
            if self.fdc.chip_mut().end_command_at_sector() {
                break;
            }
            if self.fdc.chip_mut().advance_sector() || dma_result.terminal_count {
                self.fdc.chip_mut().complete_success();
                break;
            }
        }
    }

    fn handle_fdc_read_id(&mut self) {
        let drive = self.fdc.chip().current_drive();

        if !self.fdc.has_drive(drive) {
            self.fdc
                .chip_mut()
                .complete_error(ST0_NOT_READY, 0x00, 0x00);
            return;
        }
        if !self.fdc.data_rate_matches(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_MISSING_ADDRESS_MARK, 0x00);
            return;
        }

        let track_index = self.fdc.chip().current_track_index();
        let rotation = self.fdc.chip().state.crcn as usize;
        match self.fdc.read_id_at_index(drive, track_index, rotation) {
            Some((c, h, r, n)) => {
                let count = self.fdc.sector_count(drive, track_index);
                self.fdc.chip_mut().provide_read_id(c, h, r, n);
                self.fdc.chip_mut().state.crcn = if count > 0 {
                    ((rotation + 1) % count) as u8
                } else {
                    0
                };
                self.fdc.chip_mut().complete_success();
            }
            None => self
                .fdc
                .chip_mut()
                .complete_error(0x00, ST1_MISSING_ADDRESS_MARK, 0x00),
        }
    }

    fn handle_fdc_write_data(&mut self) {
        let drive = self.fdc.chip().current_drive();

        if !self.fdc.has_drive(drive) {
            self.fdc
                .chip_mut()
                .complete_error(ST0_NOT_READY, 0x00, 0x00);
            return;
        }
        if self.fdc.is_write_protected(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_NOT_WRITABLE, 0x00);
            return;
        }
        if !self.fdc.data_rate_matches(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_MISSING_ADDRESS_MARK, 0x00);
            return;
        }

        loop {
            let track_index = self.fdc.chip().current_track_index();
            let c = self.fdc.chip().state.c;
            let h = self.fdc.chip().state.h;
            let r = self.fdc.chip().state.r;
            let n = self.fdc.chip().state.n;
            let sector_size = 128usize << (n as usize).min(7);

            if self.begin_fdc_sector(drive).is_none() {
                break;
            }

            let dma_result = self
                .dma
                .transfer_read_from_memory(FDC_DMA_CHANNEL, sector_size);
            // Zeros fill the rest of a sector after the terminal count. A sector
            // without a transferred byte keeps its data.
            if !dma_result.addresses.is_empty() {
                let mut sector_data = vec![0; sector_size];
                for (byte, &address) in sector_data.iter_mut().zip(&dma_result.addresses) {
                    *byte = self.memory.read_physical(address);
                }
                let deleted_mark = self.fdc.chip().is_write_deleted();
                self.fdc.write_sector_data(
                    drive,
                    track_index,
                    c,
                    h,
                    r,
                    n,
                    &sector_data,
                    deleted_mark,
                );
            }

            if dma_result.terminal_count {
                self.fdc.chip_mut().signal_terminal_count();
                self.fdc.chip_mut().advance_sector();
                self.fdc.chip_mut().complete_success();
                break;
            }
            if self.fdc.chip_mut().advance_sector() {
                self.fdc.chip_mut().complete_success();
                break;
            }
        }
    }

    fn handle_fdc_format_track(&mut self) {
        let drive = self.fdc.chip().current_drive();
        let track_index = self.fdc.chip().current_track_index();

        if !self.fdc.has_drive(drive) {
            self.fdc
                .chip_mut()
                .complete_error(ST0_NOT_READY, 0x00, 0x00);
            return;
        }
        if self.fdc.is_write_protected(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_NOT_WRITABLE, 0x00);
            return;
        }

        let data_n = self.fdc.chip().state.n;
        let sector_count = self.fdc.chip().state.eot as usize;
        let fill_byte = self.fdc.chip().state.dtl;
        let mfm = self.fdc.chip().state.mf;

        let mut chrn: StackVec<(u8, u8, u8, u8), FORMAT_TRACK_MAX_SECTORS> = StackVec::new();
        for _ in 0..sector_count.min(FORMAT_TRACK_MAX_SECTORS) {
            let dma_result = self.dma.transfer_read_from_memory(FDC_DMA_CHANNEL, 4);
            let mut identifier = [0u8; 4];
            for (index, &address) in dma_result.addresses.iter().enumerate() {
                identifier[index] = self.memory.read_physical(address);
            }
            chrn.push((identifier[0], identifier[1], identifier[2], identifier[3]));
        }

        self.fdc
            .format_track(drive, track_index, &chrn, data_n, fill_byte, mfm);
        self.fdc.chip_mut().complete_success();
    }

    fn handle_fdc_scan(&mut self) {
        let drive = self.fdc.chip().current_drive();

        if !self.fdc.has_drive(drive) {
            self.fdc
                .chip_mut()
                .complete_error(ST0_NOT_READY, 0x00, 0x00);
            return;
        }
        if !self.fdc.data_rate_matches(drive) {
            self.fdc
                .chip_mut()
                .complete_error(0x00, ST1_MISSING_ADDRESS_MARK, 0x00);
            return;
        }

        let mut empty_sectors = 0;
        while let Some(data) = self.begin_fdc_sector(drive) {
            self.fdc.chip_mut().begin_scan_sector(&data);
            let dma_result = self
                .dma
                .transfer_read_from_memory(FDC_DMA_CHANNEL, self.fdc.chip().state.exec_len);
            for &address in &dma_result.addresses {
                let host_byte = self.memory.read_physical(address);
                self.fdc.write_data(host_byte);
            }

            if dma_result.terminal_count {
                self.fdc.chip_mut().signal_terminal_count();
            }
            if dma_result.terminal_count || self.fdc.chip().scan_ends_at_sector() {
                self.fdc.chip_mut().complete_scan();
                break;
            }
            self.fdc.chip_mut().advance_scan_sector();

            empty_sectors = if dma_result.addresses.is_empty() {
                empty_sectors + 1
            } else {
                0
            };
            if empty_sectors == SCAN_MAX_EMPTY_SECTORS {
                self.complete_fdc_missing_sector(drive);
                break;
            }
        }
    }
}
