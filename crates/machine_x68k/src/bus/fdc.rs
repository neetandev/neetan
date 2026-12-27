//! uPD72065 FDC and drive control registers and the interrupts of the FDC.
//!
//! The FDC data register serves the CPU and DMAC channel 0. Every access of
//! the data register and every step of the sequencer updates the FDC signal of
//! the I/O controller to the level of the INT output of the chip.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::upd765a_fdc::{AuxiliaryCommand, FdcAction, FdcCommand, FdcPhase};

use super::X68kBus;
use crate::IocSource;

impl<T: TraceSink> X68kBus<T> {
    /// Reads one odd-address FDC block register.
    pub(super) fn read_fdc_register(&mut self, address: u32) -> u8 {
        match address & 7 {
            1 => self
                .fdc_sequencer
                .filter_status(self.fdc_now(), self.fdc.read_status()),
            3 => {
                let value = self.fdc.read_data();
                self.sync_fdc_interrupt();
                value
            }
            5 => self.fdd.read_status(),
            _ => 0xFF,
        }
    }

    /// Writes one odd-address FDC block register.
    pub(super) fn write_fdc_register(&mut self, address: u32, value: u8) {
        match address & 7 {
            1 => self.write_fdc_auxiliary_command(value),
            3 => self.write_fdc_data(value),
            5 => self.write_fdd_control(value),
            7 => self.write_fdd_select(value),
            _ => {}
        }
    }

    /// Writes the auxiliary command register. The steps that are due run before
    /// the command.
    pub(super) fn write_fdc_auxiliary_command(&mut self, value: u8) {
        self.handle_fdc_execution();
        let now = self.fdc_now();
        match self.fdc.write_auxiliary_command(value) {
            Some(AuxiliaryCommand::SoftwareReset) => {
                let data_rate = self.fdd.media_density().into();
                self.fdc_sequencer.software_reset(
                    now,
                    &mut self.fdc,
                    &mut self.floppy_drives,
                    data_rate,
                );
            }
            Some(AuxiliaryCommand::SetStandby) => self.fdc_sequencer.enter_standby(now),
            Some(AuxiliaryCommand::ResetStandby) => self.leave_fdc_standby(),
            None => {}
        }
        self.sync_fdc_interrupt();
        self.schedule_fdc_execution();
    }

    /// Writes the data register. The track 0 signals of the drives reach the
    /// controller first.
    fn write_fdc_data(&mut self, value: u8) {
        let now = self.fdc_now();
        self.update_track_zero_lines(now);
        let phase_before = self.fdc.state.phase;
        let action = self.fdc.write_data(value);
        self.fdc_sequencer.note_data_write(
            now,
            phase_before,
            &self.fdc,
            self.fdd.media_density().into(),
        );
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

    /// Lets the FDC signal of the I/O controller follow the INT output of the
    /// chip. An idle controller first takes the Seek End statuses that waited
    /// for the end of a command, and holds INT active while a drive status is
    /// untaken. An idle controller in standby keeps its INT level. A non-DMA
    /// byte holds INT active until its transfer. The first result byte ends the
    /// interrupt of the result phase.
    pub(super) fn sync_fdc_interrupt(&mut self) {
        let active = match self.fdc.state.phase {
            FdcPhase::Idle if self.fdc.standby() => return,
            FdcPhase::Idle => {
                if self.fdc.has_waiting_drive_status() {
                    self.fdc.release_waiting_drive_statuses();
                }
                self.fdc.drive_status_pending()
            }
            FdcPhase::Command => false,
            FdcPhase::Execution => self.fdc.pio_byte_ready(),
            FdcPhase::Result if self.fdc.state.result_index == 0 => return,
            FdcPhase::Result => false,
        };
        self.interrupts.ioc.follow_output(IocSource::Fdc, active);
    }

    /// Raises the interrupt of a sequencer step: the start of a result phase or
    /// a new drive status.
    pub(super) fn raise_fdc_interrupt(&mut self) {
        let raised = self.fdc.take_interrupt_pending();
        if raised && self.fdc.state.phase == FdcPhase::Result {
            self.interrupts.ioc.signal(IocSource::Fdc);
        } else {
            self.sync_fdc_interrupt();
        }
    }

    /// Emits an FDC read device trace event for the active command sector.
    fn trace_fdc_read(&mut self, drive: usize) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::X68K_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let track_index = self.fdc.current_track_index();
        let state = &self.fdc.state;
        self.tracer.trace(
            TraceContext::main_cpu(self.current_cycle, Some(self.cpu_clock_hz)),
            TraceEvent::Device(TraceDeviceEvent {
                device: trace_id::device::X68K_FDC,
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
    use common::{Bus, CpuMode, TraceContext, TraceEvent, TraceSink, TraceValue, trace_id};

    use crate::{
        X68kModel,
        bus::{
            X68kBus, X68kRegion,
            floppy_test_support::{
                FDC_DATA, FDC_STATUS, FDD_SELECT, IOC_STATUS, MOTOR_ON, SECTOR_BYTES,
                SECTOR_SIZE_CODE, disk, fdc_signal, finish_command, make_ready, program_fdc_dmac,
                read_register, ready_bus, run_command, run_milliseconds, run_until, sense_drive,
                take_drive_statuses, write_fdc_command, write_register,
            },
            test_support::{TEST_SAMPLE_RATE, bus, test_roms},
        },
    };

    /// Trace sink that keeps the field values of the FDC read events.
    #[derive(Default)]
    struct ReadTrace {
        reads: Vec<Vec<u64>>,
    }

    impl TraceSink for ReadTrace {
        fn trace(&mut self, _context: TraceContext, event: TraceEvent<'_>) {
            if let TraceEvent::Device(event) = event
                && event.device == trace_id::device::X68K_FDC
                && event.action == trace_id::action::READ
            {
                let values = event.fields.iter().map(|field| match field.value {
                    TraceValue::Unsigned(value) => value,
                    _ => panic!("the fields are unsigned"),
                });
                self.reads.push(values.collect());
            }
        }
    }

    /// READ DATA reports the drive, the track under the head and the sector ID.
    #[test]
    fn read_data_emits_the_read_trace_event() {
        let model = X68kModel::X68000;
        let mut bus = X68kBus::new_with_trace_sink(
            model,
            CpuMode::High,
            test_roms(model),
            TEST_SAMPLE_RATE,
            ReadTrace::default(),
        )
        .unwrap();
        for byte in [0x46, 0x05, 2, 1, 4, SECTOR_SIZE_CODE, 8, 0x1B, 0xFF] {
            bus.write_fdc_register(FDC_DATA, byte);
        }
        assert_eq!(bus.tracer().reads, [[1, 1, 2, 1, 4, 3]]);
    }

    #[test]
    fn decoder_places_the_fdc_window() {
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE93FFF),
            X68kRegion::Adpcm
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE94000),
            X68kRegion::Fdc
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE95FFF),
            X68kRegion::Fdc
        );
        assert_eq!(
            X68kBus::<common::NoTrace>::decode_region(0xE96000),
            X68kRegion::StorageController
        );
    }

    #[test]
    fn even_bytes_read_ff_and_registers_mirror_every_eight_bytes() {
        let mut bus = bus(X68kModel::X68000);
        // Even byte reads are open bus.
        assert_eq!(read_register(&mut bus, 0xE94000), 0xFF);
        assert_eq!(read_register(&mut bus, 0xE94002), 0xFF);
        // The MSR reports RQM ready at reset, mirrored across the window.
        assert_eq!(read_register(&mut bus, 0xE94001), 0x80);
        assert_eq!(read_register(&mut bus, 0xE94009), 0x80);
        assert_eq!(read_register(&mut bus, 0xE95001), 0x80);
    }

    /// The FDC interrupt of the result phase reaches the CPU once. The signal
    /// stays active until the guest reads ST0.
    #[test]
    fn result_interrupt_ends_with_the_first_result_byte() {
        let mut bus = ready_bus(disk(2));
        write_register(&mut bus, IOC_STATUS, 0x04);
        write_register(&mut bus, 0xE9C003, 0x40);
        assert_eq!(bus.m68000_interrupt_level(), 0);
        write_fdc_command(&mut bus, &[0x4A, 0x00]);
        assert!(!fdc_signal(&mut bus));
        run_until(&mut bus, fdc_signal);
        assert_eq!(bus.m68000_interrupt_level(), 1);
        assert_eq!(bus.m68000_acknowledge_interrupt(1), 0x40);
        assert_eq!(bus.m68000_interrupt_level(), 0);
        assert!(fdc_signal(&mut bus), "the INT output stays active");

        read_register(&mut bus, FDC_DATA);
        assert!(!fdc_signal(&mut bus));
        for _ in 0..6 {
            read_register(&mut bus, FDC_DATA);
        }
        assert!(!fdc_signal(&mut bus));
        assert_eq!(bus.m68000_interrupt_level(), 0);
    }

    /// The Seek End status holds INT active until SENSE INTERRUPT STATUS takes
    /// it. Another command hides it and shows it again at its end.
    #[test]
    fn seek_interrupt_ends_with_sense_interrupt_status() {
        let mut bus = ready_bus(disk(2));
        write_register(&mut bus, IOC_STATUS, 0x04);
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x02]);
        run_until(&mut bus, fdc_signal);
        assert_eq!(bus.m68000_acknowledge_interrupt(1) & 0x03, 0);
        assert!(fdc_signal(&mut bus));

        write_fdc_command(&mut bus, &[0x04, 0x00]);
        assert!(!fdc_signal(&mut bus), "a command is in progress");
        read_register(&mut bus, FDC_DATA);
        assert!(fdc_signal(&mut bus), "the status still waits");
        assert_eq!(bus.m68000_interrupt_level(), 1);
        write_fdc_command(&mut bus, &[0x03, 0xD1, 0x02]);
        assert!(fdc_signal(&mut bus), "SPECIFY keeps the status");

        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        assert!(!fdc_signal(&mut bus));
        assert_eq!(bus.m68000_interrupt_level(), 0);
    }

    /// A seek that ends during a data command reports its end after the result
    /// phase of the command.
    #[test]
    fn seek_end_waits_for_the_end_of_a_data_command() {
        let mut bus = ready_bus(disk(2));
        bus.insert_floppy(1, disk(2), None).unwrap();
        run_milliseconds(&mut bus, 600);
        assert_eq!(take_drive_statuses(&mut bus), [0xC1]);

        write_fdc_command(&mut bus, &[0x0F, 0x01, 0x03]);
        program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
        let result = run_command(
            &mut bus,
            &[0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
        );
        assert_eq!(result[..3], [0, 0, 0]);
        assert_eq!(bus.floppy_drives[1].resting_cylinder(), 3);
        assert!(fdc_signal(&mut bus));
        assert_eq!(take_drive_statuses(&mut bus), [0x21]);
        assert!(!fdc_signal(&mut bus));
    }

    /// The result phase of a command on drive 0 ends in a standby. A seek end
    /// that waited for the command and an untaken status of drive 1 raise INT
    /// after the standby.
    #[test]
    fn seek_end_waits_for_the_end_of_a_standby() {
        for (seek, status) in [(true, 0x21), (false, 0xC1)] {
            let mut bus = ready_bus(disk(2));
            bus.insert_floppy(1, disk(2), None).unwrap();
            run_milliseconds(&mut bus, 600);
            assert!(fdc_signal(&mut bus));
            if seek {
                assert_eq!(take_drive_statuses(&mut bus), [0xC1]);
                write_fdc_command(&mut bus, &[0x0F, 0x01, 0x03]);
            }

            program_fdc_dmac(&mut bus, true, SECTOR_BYTES * 2);
            write_fdc_command(
                &mut bus,
                &[0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
            );
            assert!(!fdc_signal(&mut bus));
            run_until(&mut bus, fdc_signal);
            write_register(&mut bus, FDC_STATUS, 0x35);
            for _ in 0..7 {
                read_register(&mut bus, FDC_DATA);
            }
            assert!(!fdc_signal(&mut bus));
            write_register(&mut bus, FDC_STATUS, 0x34);
            assert!(fdc_signal(&mut bus));
            assert_eq!(take_drive_statuses(&mut bus), [status]);
        }
    }

    /// The main status register shows the controller busy while it decodes a
    /// command byte.
    #[test]
    fn main_status_hides_the_request_during_the_command_decode() {
        let mut bus = ready_bus(disk(2));
        run_milliseconds(&mut bus, 1);
        assert_eq!(read_register(&mut bus, FDC_STATUS), 0x80);
        write_register(&mut bus, FDC_DATA, 0x4A);
        assert_eq!(read_register(&mut bus, FDC_STATUS), 0x10);
        run_milliseconds(&mut bus, 1);
        assert_eq!(read_register(&mut bus, FDC_STATUS), 0x90);
    }

    /// SOFTWARE RESET ends a command and reports the ready drives. The heads
    /// keep their cylinder.
    #[test]
    fn software_reset_ends_a_command_and_polls_the_ready_lines() {
        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x03]);
        run_until(&mut bus, fdc_signal);
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
        write_fdc_command(&mut bus, &[0x4A, 0x00]);
        write_register(&mut bus, FDC_STATUS, 0x36);
        assert_eq!(read_register(&mut bus, FDC_STATUS) & 0x1F, 0);
        assert!(!fdc_signal(&mut bus));
        run_until(&mut bus, fdc_signal);
        assert_eq!(take_drive_statuses(&mut bus), [0xC0]);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 3);
        run_milliseconds(&mut bus, 500);
        assert!(!fdc_signal(&mut bus));
    }

    /// A seek stops during the standby and goes on after it.
    #[test]
    fn standby_pauses_a_seek() {
        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x03]);
        write_register(&mut bus, FDC_STATUS, 0x35);
        run_milliseconds(&mut bus, 200);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 0);
        assert!(!fdc_signal(&mut bus));
        write_register(&mut bus, FDC_STATUS, 0x34);
        run_until(&mut bus, fdc_signal);
        assert_eq!(bus.floppy_drives[0].resting_cylinder(), 3);
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
    }

    /// Without DMA each byte raises INT. The guest polls the data register.
    #[test]
    fn non_dma_transfer_raises_int_for_every_byte() {
        const NON_DMA: [u8; 3] = [0x03, 0xD1, 0x03];

        let mut bus = ready_bus(disk(2));
        write_fdc_command(&mut bus, &NON_DMA);
        write_fdc_command(
            &mut bus,
            &[0x46, 0, 0, 0, 1, SECTOR_SIZE_CODE, 1, 0x1B, 0xFF],
        );
        for index in 0..SECTOR_BYTES {
            run_until(&mut bus, fdc_signal);
            assert_eq!(read_register(&mut bus, FDC_STATUS), 0xF0);
            assert_eq!(read_register(&mut bus, FDC_DATA), 0x01, "byte {index}");
            assert!(!fdc_signal(&mut bus));
        }
        assert_eq!(finish_command(&mut bus)[..3], [0x40, 0x80, 0]);

        write_fdc_command(
            &mut bus,
            &[0x45, 0, 0, 0, 2, SECTOR_SIZE_CODE, 2, 0x1B, 0xFF],
        );
        for _ in 0..SECTOR_BYTES {
            run_until(&mut bus, fdc_signal);
            write_register(&mut bus, FDC_DATA, 0x5A);
        }
        assert_eq!(finish_command(&mut bus)[..3], [0x40, 0x80, 0]);
        let image = bus.mounted_floppy_image(0).unwrap();
        assert_eq!(
            image.sector_at_index(0, 1).unwrap().data,
            [0x5A; SECTOR_BYTES]
        );
    }

    /// The machine reset ends a command. The motors run on, and the ready
    /// polling reports the drive.
    #[test]
    fn machine_reset_resets_the_controller() {
        let mut bus = bus(X68kModel::X68000);
        make_ready(&mut bus, disk(2));
        write_fdc_command(&mut bus, &[0x4A, 0x00]);
        bus.m68000_reset_line(true);
        assert!(!fdc_signal(&mut bus));
        run_until(&mut bus, fdc_signal);
        assert_eq!(take_drive_statuses(&mut bus), [0xC0]);
        assert_ne!(sense_drive(&mut bus, 0) & 0x20, 0);
        write_register(&mut bus, FDD_SELECT, MOTOR_ON);
        assert_eq!(run_command(&mut bus, &[0x4A, 0x00])[..3], [0, 0, 0]);
    }
}
