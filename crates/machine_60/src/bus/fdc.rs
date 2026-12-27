//! Registers and interrupt line of the built-in floppy interface.
//!
//! The PC-6601 and the PC-6601SR wire a uPD765A straight to the main Z80:
//!
//! - Port 0xB1 selects the interface. Bit 2 selects the external unit. The ROM
//!   also gives the sector buffer to the controller with bit 0 and selects the
//!   direction with bit 1. The controller transfers without a look at these bits.
//! - Port 0xB2 holds the INT output of the controller in bit 0. The ROM polls it.
//! - The ports 0xD0 to 0xD3 are the pages of the sector buffer, and port 0xDA sets
//!   its block count.
//! - Port 0xD6 holds the motor bits of the drives 0 and 1, active low. Port 0xD4
//!   reads them back. The ROM waits for the spindle after it starts a motor that
//!   was off.
//! - The ports 0xDC and 0xDD are the registers of the controller.
//!
//! Ports 0xD8 and 0xDE hold the write precompensation and the data window of the
//! read circuit. They have no effect here.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::upd765a_fdc::{FdcAction, FdcCommand, FdcPhase};

use super::{OPEN_BUS, Pc6000Bus, fdc_execution::DATA_RATE};

/// Port 0xB1 bit that selects the external floppy interface.
const INTERFACE_SELECT_EXTERNAL: u8 = 0x04;

impl<T: TraceSink> Pc6000Bus<T> {
    /// Returns the INT output of the controller. Each byte of a non-DMA
    /// transfer, the start of a result phase and each drive status hold it
    /// active. The first result byte ends the interrupt of the result phase. The
    /// result phase of SENSE INTERRUPT STATUS has none.
    pub(super) fn fdc_interrupt_line(&mut self) -> bool {
        self.handle_fdc_execution();
        match self.fdc.state.phase {
            FdcPhase::Idle => self.fdc.drive_status_pending(),
            FdcPhase::Command => false,
            FdcPhase::Execution => self.fdc.pio_byte_ready(),
            FdcPhase::Result => {
                self.fdc.state.interrupt_pending
                    && !self.fdc.state.sense_interrupt_result
                    && self.fdc.state.result_index == 0
            }
        }
    }

    /// Reads a port of the floppy interface. The external interface has no unit
    /// and reads as open bus.
    pub(super) fn fdc_read(&mut self, port: u16) -> u8 {
        self.handle_fdc_execution();
        match port & 0xFF {
            0xB2 => u8::from(self.fdc_interrupt_line()),
            _ if self.fdc_external_selected => OPEN_BUS,
            0xD0..=0xD3 => self.sector_buffer.read(port),
            0xD4 => self.floppy_motor_latch,
            0xDC => self
                .fdc_sequencer
                .filter_status(self.fdc_now(), self.fdc.read_status()),
            0xDD => self.read_fdc_data(),
            _ => OPEN_BUS,
        }
    }

    /// Writes a port of the floppy interface.
    pub(super) fn fdc_write(&mut self, port: u16, value: u8) {
        self.handle_fdc_execution();
        match port & 0xFF {
            0xB1 => self.fdc_external_selected = value & INTERFACE_SELECT_EXTERNAL != 0,
            _ if self.fdc_external_selected => {}
            0xD0..=0xD3 => self.sector_buffer.write(port, value),
            0xD6 => self.write_floppy_motor_latch(value),
            0xDA => self.sector_buffer.write_block_count(value),
            0xDD => self.write_fdc_data(value),
            _ => {}
        }
    }

    /// Reads the data register. The register gives the CPU no byte while a DMA
    /// transfer runs.
    fn read_fdc_data(&mut self) -> u8 {
        if self.fdc.execution_active() {
            return OPEN_BUS;
        }
        let value = self.fdc.read_data();
        self.release_waiting_drive_statuses();
        value
    }

    /// Writes the data register. The signals of the drives reach the controller
    /// first. The register takes no byte of the CPU while a DMA transfer runs.
    fn write_fdc_data(&mut self, value: u8) {
        if self.fdc.execution_active() {
            return;
        }
        let now = self.fdc_now();
        self.update_drive_signals();
        let phase_before = self.fdc.state.phase;
        let action = self.fdc.write_data(value);
        self.fdc_sequencer
            .note_data_write(now, phase_before, &self.fdc, DATA_RATE);
        match action {
            FdcAction::None | FdcAction::ReadyChangeInterrupt => {}
            FdcAction::StartSeek { drive, target } => self.start_fdc_seek(drive, target),
            FdcAction::StartReadData
            | FdcAction::StartWriteData
            | FdcAction::StartReadId
            | FdcAction::StartFormatTrack
            | FdcAction::StartScan => {
                if self.fdc.state.active_command == FdcCommand::ReadData {
                    self.trace_fdc_read(self.fdc.current_drive());
                }
                self.start_fdc_execution();
            }
        }
        self.release_waiting_drive_statuses();
    }

    /// Passes the Seek End statuses that waited for the end of a command to an
    /// idle controller.
    pub(super) fn release_waiting_drive_statuses(&mut self) {
        if self.fdc.state.phase == FdcPhase::Idle && self.fdc.has_waiting_drive_status() {
            self.fdc.release_waiting_drive_statuses();
        }
    }

    /// Emits an FDC read device trace event for the first sector of the active
    /// command.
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
}

#[cfg(test)]
mod tests {
    use common::DriveActivity;

    use super::OPEN_BUS;
    use crate::bus::floppy_test_support::{
        BOTH_MOTORS, FDC_DATA, MODELS, MOTOR_CONTROL, MOTORS_OFF, Mode, data_command, new_bus,
        one_track_disk, ready_bus, run_to_byte, run_until, sector, take_drive_statuses,
        write_fdc_command,
    };

    /// Port that reads the motor bits back.
    const MOTOR_STATUS: u16 = 0xD4;

    /// Interrupt port of the PC-6601.
    const INTERRUPT_STATUS: u16 = 0xB2;

    /// The motors are off at power-on, and port 0xD4 reads the written value.
    #[test]
    fn motor_status_reads_the_motor_bits() {
        for model in MODELS {
            let mut bus = new_bus(model, Mode::Buffer);
            assert_eq!(bus.fdc_read(MOTOR_STATUS), MOTORS_OFF);
            for value in [0xFE, BOTH_MOTORS, 0xFD, MOTORS_OFF] {
                bus.fdc_write(MOTOR_CONTROL, value);
                assert_eq!(bus.fdc_read(MOTOR_STATUS), value);
            }
        }
    }

    #[test]
    fn external_interface_select_hides_the_interface() {
        for model in MODELS {
            let mut bus = new_bus(model, Mode::Buffer);
            bus.fdc_write(0x12D0, 0x55);
            bus.fdc_write(0xB1, 0xF7);
            bus.fdc_write(0x12D0, 0xAA);
            bus.fdc_write(MOTOR_CONTROL, BOTH_MOTORS);
            for port in [0x12D0, MOTOR_STATUS, 0xDC, FDC_DATA] {
                assert_eq!(bus.fdc_read(port), OPEN_BUS);
            }
            bus.fdc_write(0xB1, 0xF3);
            assert_eq!(bus.fdc_read(0x12D0), 0x55);
            assert_eq!(bus.fdc_read(MOTOR_STATUS), MOTORS_OFF);
        }
    }

    /// Each byte of a non-DMA transfer and the start of the result phase hold the
    /// interrupt line active. The first result byte ends it.
    #[test]
    fn interrupt_line_follows_the_bytes_and_the_result() {
        for model in MODELS {
            let image = one_track_disk(vec![sector(0, 1, 1, 0x5A)]);
            let mut bus = ready_bus(model, Mode::Pio, image);
            write_fdc_command(&mut bus, &data_command(0x46, 1, 1, 0xFF));
            assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 0);
            while run_to_byte(&mut bus) {
                assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 1);
                assert_eq!(bus.fdc_read(FDC_DATA), 0x5A);
                assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 0);
            }
            run_until(&mut bus, |bus| bus.fdc_read(INTERRUPT_STATUS) == 1);
            bus.fdc_read(FDC_DATA);
            assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 0);
        }
    }

    /// A Seek End holds the interrupt line until SENSE INTERRUPT STATUS takes it.
    #[test]
    fn seek_interrupt_ends_with_sense_interrupt_status() {
        for model in MODELS {
            let mut bus = new_bus(model, Mode::Buffer);
            write_fdc_command(&mut bus, &[0x0F, 0, 3]);
            assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 0);
            run_until(&mut bus, |bus| bus.fdc_read(INTERRUPT_STATUS) == 1);
            assert_eq!(take_drive_statuses(&mut bus), [0x20]);
            assert_eq!(bus.fdc_read(INTERRUPT_STATUS), 0);
            assert_eq!(bus.take_drive_activity(), DriveActivity::default());
        }
    }
}
