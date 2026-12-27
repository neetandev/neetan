//! uPD765A registers and the interrupt of the controller.
//!
//! The INT output of the controller drives the interrupt input of the sub CPU in
//! the intelligent mode and IRQ 11 of the V30 in the DMA mode. Each byte of a
//! non-DMA transfer, the start of a result phase and each drive status hold it
//! active.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::upd765a_fdc::{FdcAction, FdcCommand, FdcPhase};

use super::Pc88VaBus;

/// IRQ line of the controller: IR3 of the slave 8259.
const FDC_IRQ_LINE: u8 = 11;

impl<T: TraceSink> Pc88VaBus<T> {
    /// Reads the main status register.
    pub(super) fn read_fdc_status(&self) -> u8 {
        self.fdc_sequencer
            .filter_status(self.fdc_now(), self.fdc.read_status())
    }

    /// Reads the data register.
    pub(super) fn read_fdc_data(&mut self) -> u8 {
        let value = self.fdc.read_data();
        self.sync_fdc_interrupt();
        value
    }

    /// Writes the data register. The track 0 and the two side signals of the
    /// drives reach the controller first.
    pub(super) fn write_fdc_data(&mut self, value: u8) {
        let now = self.fdc_now();
        self.update_drive_signals(now);
        let phase_before = self.fdc.state.phase;
        let action = self.fdc.write_data(value);
        let data_rate = self.fdc_data_rate(self.fdc.current_drive());
        self.fdc_sequencer
            .note_data_write(now, phase_before, &self.fdc, data_rate);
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
        self.sync_fdc_interrupt();
    }

    /// Passes the Seek End statuses that waited for the end of a command to an
    /// idle controller. IRQ 11 then follows the INT output in the DMA mode. The
    /// interrupt controller takes the edges of the line.
    pub(super) fn sync_fdc_interrupt(&mut self) {
        if self.fdc.state.phase == FdcPhase::Idle && self.fdc.has_waiting_drive_status() {
            self.fdc.release_waiting_drive_statuses();
        }
        let active = self.fdc_dma_mode && self.fdc_interrupt_active();
        if active == self.fdc_irq_active {
            return;
        }
        self.fdc_irq_active = active;
        if active {
            self.pic.set_irq(FDC_IRQ_LINE);
        } else {
            self.pic.clear_irq(FDC_IRQ_LINE);
        }
    }

    /// Returns whether the controller interrupts the sub CPU.
    pub(crate) fn sub_irq_pending(&self) -> bool {
        !self.fdc_dma_mode && self.fdc_interrupt_active()
    }

    /// Returns the level of the INT output of the controller. The first result
    /// byte ends the interrupt of the result phase. The result phase of SENSE
    /// INTERRUPT STATUS has none. A drive status that is left raises INT after
    /// it.
    fn fdc_interrupt_active(&self) -> bool {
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

    /// Emits an FDC read device trace event for the first sector of the active
    /// command.
    fn trace_fdc_read(&mut self, drive: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::PC88VA_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let context = if self.fdc_dma_mode {
            TraceContext::main_cpu(
                self.current_cycle,
                Some(u64::from(self.clocks.main_clock_hz)),
            )
        } else {
            TraceContext::sub_cpu(
                self.current_cycle,
                self.sub_cycle,
                Some(u64::from(self.clocks.sub_clock_hz)),
            )
        };
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        self.tracer.trace(
            context,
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
}

#[cfg(test)]
mod tests {
    use common::{Bus, TraceContext, TraceEvent, TraceSink, trace_id};

    use crate::{
        bus::{
            Pc88VaBus,
            floppy_test_support::{
                FDC_DATA, MAIN_DATA, MAIN_MODE, PATHS, Path, SECTOR_BYTES, data_command, disk,
                interrupted, read_data, read_status, ready_bus, ready_bus_with_two_disks,
                run_command, run_to_byte, run_until, serve_command, take_drive_statuses,
                write_fdc_command,
            },
        },
        config::Pc88VaModel,
        rom::LoadedRoms,
    };

    /// Trace sink that keeps the contexts of the FDC read events.
    #[derive(Default)]
    struct DeviceContextTrace {
        contexts: Vec<TraceContext>,
    }

    impl TraceSink for DeviceContextTrace {
        fn trace(&mut self, context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Device(device) = event
                && device.device == trace_id::device::PC88VA_FDC
                && device.action == trace_id::action::READ
            {
                self.contexts.push(context);
            }
        }
    }

    #[test]
    fn every_data_byte_raises_the_interrupt_of_the_sub_cpu() {
        for command in [0x46, 0x45] {
            let mut bus = ready_bus(Path::Sub, disk(2));
            write_fdc_command(&mut bus, &data_command(command, 1, 1, 0xFF));
            for _ in 0..SECTOR_BYTES {
                assert!(!bus.sub_irq_pending());
                assert!(run_to_byte(&mut bus));
                assert!(bus.sub_irq_pending());
                bus.acknowledge_sub_irq();
                assert!(bus.sub_irq_pending(), "the acknowledge keeps the request");
                if command == 0x46 {
                    bus.sub_io_read(FDC_DATA);
                } else {
                    bus.sub_io_write(FDC_DATA, 0x5A);
                }
            }
            assert!(!run_to_byte(&mut bus));
        }
    }

    #[test]
    fn result_interrupt_ends_with_the_first_result_byte() {
        for path in PATHS {
            let mut bus = ready_bus(path, disk(2));
            write_fdc_command(&mut bus, &[0x4A, 0x00]);
            assert!(!run_to_byte(&mut bus));
            for index in 0..7 {
                assert_eq!(interrupted(&bus), index == 0);
                read_data(&mut bus);
            }
            assert!(!interrupted(&bus));
        }
    }

    #[test]
    fn seek_interrupt_ends_with_sense_interrupt_status() {
        for path in PATHS {
            let mut bus = ready_bus(path, disk(2));
            write_fdc_command(&mut bus, &[0x0F, 0x00, 0x02]);
            assert_eq!(read_status(&mut bus) & 0x1F, 0x01);
            assert!(!interrupted(&bus));
            run_until(&mut bus, |bus| interrupted(bus));
            write_fdc_command(&mut bus, &[0x08]);
            assert!(!interrupted(&bus));
            assert_eq!([0; 2].map(|_: u8| read_data(&mut bus)), [0x20, 2]);
            assert_eq!(read_status(&mut bus) & 0x1F, 0);
        }
    }

    /// The seeks of both drives end before the first SENSE INTERRUPT STATUS. INT
    /// is inactive during its result phase and rises after it for the status
    /// that is left.
    #[test]
    fn second_seek_end_raises_the_interrupt_after_the_result_of_the_first() {
        for path in PATHS {
            let mut bus = ready_bus_with_two_disks(path);
            write_fdc_command(&mut bus, &[0x0F, 0x00, 0x02]);
            write_fdc_command(&mut bus, &[0x0F, 0x01, 0x01]);
            run_until(&mut bus, |bus| bus.fdc.state.drive_st0[..2] == [0x20, 0x21]);
            for (status, cylinder, left) in [(0x20, 2, true), (0x21, 1, false)] {
                assert!(interrupted(&bus));
                write_fdc_command(&mut bus, &[0x08]);
                assert!(!interrupted(&bus));
                assert_eq!(read_data(&mut bus), status);
                assert!(!interrupted(&bus));
                assert_eq!(read_data(&mut bus), cylinder);
                assert_eq!(interrupted(&bus), left);
            }
        }
    }

    /// The seek of drive 1 ends between the bytes of READ DATA on drive 0. Its
    /// interrupt follows the result phase.
    #[test]
    fn seek_end_between_command_bytes_waits_for_the_end_of_the_command() {
        let mut bus = ready_bus(Path::Sub, disk(2));
        write_fdc_command(&mut bus, &[0x0F, 0x01, 0x01]);
        let command = data_command(0x46, 1, 1, 0xFF);
        let (first_bytes, last_bytes) = command.split_at(4);
        write_fdc_command(&mut bus, first_bytes);
        assert!(!bus.fdc.has_waiting_drive_status());
        run_until(&mut bus, |bus| bus.fdc.has_waiting_drive_status());
        assert!(!bus.sub_irq_pending());
        write_fdc_command(&mut bus, last_bytes);
        assert!(!bus.sub_irq_pending());
        let transfer = serve_command(&mut bus, &[], Some(SECTOR_BYTES));
        assert_eq!(transfer.result[..3], [0, 0, 0]);
        assert!(bus.sub_irq_pending());
        assert_eq!(take_drive_statuses(&mut bus), [0x21]);
        assert!(!bus.sub_irq_pending());
    }

    /// The seek of drive 1 ends during READ DATA on drive 0. Its interrupt
    /// follows the result phase.
    #[test]
    fn seek_end_waits_for_the_end_of_a_data_command() {
        for path in PATHS {
            let mut bus = ready_bus_with_two_disks(path);
            write_fdc_command(&mut bus, &[0x0F, 0x01, 0x01]);
            let transfer = run_command(
                &mut bus,
                &data_command(0x46, 1, 2, 0xFF),
                &[],
                Some(2 * SECTOR_BYTES),
            );
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            assert!(interrupted(&bus));
            assert_eq!(take_drive_statuses(&mut bus), [0x21]);
            assert!(!interrupted(&bus));
        }
    }

    /// The event carries the time of the connected CPU at the command.
    #[test]
    fn read_data_emits_the_read_trace_event_of_the_connected_cpu() {
        for path in PATHS {
            let roms = LoadedRoms {
                rom00: vec![0; 0x8_0000],
                rom08: vec![0; 0x2_0000],
                rom1: vec![0; 0x2_0000],
                font: vec![0; 0x5_0000],
                dictionary: vec![0; 0x8_0000],
                subsys: vec![0; 0x2000],
            };
            let sink = DeviceContextTrace::default();
            let mut bus = Pc88VaBus::new_with_trace_sink(Pc88VaModel::PC88VA2, roms, 48_000, sink);
            bus.set_current_cycle(1_000);
            bus.set_sub_cycle(510);
            let main_clock = Some(u64::from(bus.clocks.main_clock_hz));
            let sub_clock = Some(u64::from(bus.clocks.sub_clock_hz));
            let expected = match path {
                Path::Sub => TraceContext::sub_cpu(1_000, 510, sub_clock),
                Path::Main => TraceContext::main_cpu(1_000, main_clock),
            };
            bus.io_write(MAIN_MODE, u8::from(path == Path::Main));
            for value in data_command(0x46, 1, 2, 0xFF) {
                match path {
                    Path::Sub => bus.sub_io_write(FDC_DATA, value),
                    Path::Main => bus.io_write(MAIN_DATA, value),
                };
            }
            assert_eq!(bus.tracer().contexts, [expected]);
        }
    }
}
