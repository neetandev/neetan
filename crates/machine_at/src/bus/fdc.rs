//! PC/AT floppy controller on the bus: ports 0x3F0-0x3F7, IRQ 6 and DMA channel
//! 2.
//!
//! The time of the controller follows the cycle of the CPU, whose clock is fixed
//! for a machine. Each due step is one scheduler event. The steps that are due
//! run before every register access that changes the controller.
//!
//! Each byte request of a transfer takes one cycle of DMA channel 2. The last
//! byte of its count gives the terminal count. A masked channel serves no
//! request, and the command ends with Overrun. A verify cycle of a read drops
//! the byte.
//!
//! IRQ 6 follows the interrupt request of the controller. The interrupt
//! controller takes the edges of the line.

use common::{
    TraceContext, TraceDeviceEvent, TraceEvent, TraceEventKey, TraceField, TraceSink, TraceValue,
    trace_id,
};
use device::{
    floppy_drive::disk_access::{clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle},
    upd765a_fdc::{AtFloppyController, AtFloppyRequest},
};

use crate::{
    bus::{AtBus, IRQ_FDC},
    scheduler::EventAt,
};

/// DMA channel wired to the FDC on the AT.
const FDC_DMA_CHANNEL: usize = 2;

/// Digital Output Register port.
const DIGITAL_OUTPUT_PORT: u16 = 0x3F2;

/// Main status register and Data Rate Select Register port.
const MAIN_STATUS_PORT: u16 = 0x3F4;

/// Data register port.
const DATA_PORT: u16 = 0x3F5;

/// Digital Input Register and Configuration Control Register port.
const DIGITAL_INPUT_PORT: u16 = 0x3F7;

impl<T: TraceSink> AtBus<T> {
    /// Reads one FDC register (ports 0x3F0-0x3F5 and 0x3F7).
    pub(super) fn fdc_io_read(&mut self, port: u16) -> u8 {
        match port {
            DIGITAL_OUTPUT_PORT => self.fdc.read_dor(),
            MAIN_STATUS_PORT => self.fdc.read_main_status(self.fdc_now()),
            DATA_PORT => self.change_fdc(|fdc, _| fdc.read_data()),
            DIGITAL_INPUT_PORT => self.fdc.read_dir(),
            _ => super::OPEN_BUS_BYTE,
        }
    }

    /// Writes one FDC register (ports 0x3F0-0x3F5 and 0x3F7).
    pub(super) fn fdc_io_write(&mut self, port: u16, value: u8) {
        match port {
            DIGITAL_OUTPUT_PORT => self.change_fdc(|fdc, now| fdc.write_dor(value, now)),
            MAIN_STATUS_PORT => self.change_fdc(|fdc, now| fdc.write_dsr(value, now)),
            DATA_PORT => {
                if self.change_fdc(|fdc, now| fdc.write_data(value, now)) {
                    self.trace_fdc_read();
                }
            }
            DIGITAL_INPUT_PORT => self.change_fdc(|fdc, now| fdc.write_ccr(value, now)),
            _ => {}
        }
    }

    /// Ends the ready polling after a reset at once and leaves no status and no
    /// interrupt of it.
    pub(super) fn finish_fdc_reset_polling(&mut self) {
        self.change_fdc(|fdc, _| fdc.finish_reset_polling());
    }

    /// Returns the drive time of the current cycle.
    fn fdc_now(&self) -> u64 {
        clock_cycles_to_nanoseconds(self.current_cycle, self.clocks.cpu_clock_hz)
    }

    /// Applies `change` to the controller at the current drive time. The steps
    /// that are due run before it. IRQ 6 and the event of the next step follow
    /// it. Returns the result of `change`.
    pub(super) fn change_fdc<R>(
        &mut self,
        change: impl FnOnce(&mut AtFloppyController, u64) -> R,
    ) -> R {
        let now = self.fdc_now();
        self.run_due_fdc_steps(now);
        let result = change(&mut self.fdc, now);
        self.sync_fdc_interrupt();
        self.schedule_fdc_execution();
        result
    }

    /// Runs the due steps of the controller and schedules the next one.
    pub(super) fn handle_fdc_execution(&mut self) {
        self.change_fdc(|_, _| {});
    }

    /// Runs every step that is due at `now`.
    fn run_due_fdc_steps(&mut self, now: u64) {
        while self.fdc.next_due().is_some_and(|due| due <= now) {
            let request = self.fdc.advance(now);
            self.serve_fdc_dma_request(request);
            self.sync_fdc_interrupt();
        }
    }

    /// Schedules the event of the next due step of the controller.
    pub(super) fn schedule_fdc_execution(&mut self) {
        match self.fdc.next_due() {
            Some(due) => {
                let cycle = nanoseconds_to_clock_cycle(due, self.clocks.cpu_clock_hz);
                self.scheduler.schedule(EventAt::FdcExecution, cycle);
            }
            None => self.scheduler.cancel(EventAt::FdcExecution),
        }
        self.update_next_event_cycle();
    }

    /// Lets IRQ 6 follow the interrupt request of the controller.
    fn sync_fdc_interrupt(&mut self) {
        let active = self.fdc.interrupt_requested();
        if active == self.fdc_irq_active {
            return;
        }
        self.fdc_irq_active = active;
        if active {
            self.raise_irq(IRQ_FDC);
        } else {
            self.clear_irq(IRQ_FDC);
        }
    }

    /// Serves a byte request of the controller with one DMA cycle.
    fn serve_fdc_dma_request(&mut self, request: AtFloppyRequest) {
        if request == AtFloppyRequest::None || !self.dma.channel_unmasked(FDC_DMA_CHANNEL) {
            return;
        }
        let cycle = self.dma.transfer_step(FDC_DMA_CHANNEL);
        match request {
            AtFloppyRequest::None => {}
            AtFloppyRequest::DmaRead => {
                let value = self.fdc.read_dma_byte();
                if !cycle.verify {
                    self.memory.write_physical(cycle.address, value);
                }
            }
            AtFloppyRequest::DmaWrite => {
                let value = (!cycle.verify).then(|| self.memory.read_physical(cycle.address));
                self.fdc.write_dma_byte(value);
            }
        }
        if cycle.terminal_count {
            self.fdc.signal_terminal_count();
        }
    }

    /// Emits an FDC read device trace event for the first sector of the active
    /// command.
    fn trace_fdc_read(&mut self) {
        if !T::ENABLED
            || !self.tracer.interested(TraceEventKey::Device {
                device: trace_id::device::AT_FDC,
                action: trace_id::action::READ,
            })
        {
            return;
        }
        let drive = self.fdc.selected_drive();
        let head = usize::from(self.fdc.chip().selected_head());
        let cylinder = usize::from(self.fdc.floppy_drives()[drive].resting_cylinder());
        let track_index = cylinder * 2 + head;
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
}

#[cfg(test)]
mod tests {
    use common::{Bus, NoTrace};
    use device::floppy::FloppyImage;

    use super::*;
    use crate::rom::LoadedRoms;

    /// CPU clock of the test bus in Hz.
    const CPU_CLOCK_HZ: u32 = 50_000_000;

    /// Cycles after a motor start at which a drive gives its signals.
    const DRIVE_RUNNING: u64 = 30_000_000;

    /// DOR value with motor 0 on, drive 0 selected and the gate open.
    const DOR_RUNNING: u8 = 0x1C;

    /// Address of the DMA buffer.
    const DMA_BUFFER: u32 = 0x9000;

    /// Byte of the DMA buffer before a transfer.
    const BUFFER_FILL: u8 = 0x5A;

    /// Mask bit of IRQ 6 in the interrupt request register.
    const FDC_REQUEST_MASK: u8 = 0x40;

    /// SPECIFY for the DMA mode.
    const SPECIFY_DMA: [u8; 3] = [0x03, 0xDF, 0x02];

    /// SPECIFY for the non-DMA mode.
    const SPECIFY_NON_DMA: [u8; 3] = [0x03, 0xDF, 0x03];

    /// READ DATA of sector 1 of cylinder 0.
    const READ_SECTOR: [u8; 9] = [0x46, 0, 0, 0, 1, 2, 18, 0x1B, 0xFF];

    /// Builds a bus with a 1.44 MB disk of 0x11 bytes in drive 0, a running motor
    /// and a controller after SPECIFY.
    fn running_bus(specify: [u8; 3]) -> AtBus<NoTrace> {
        let roms = LoadedRoms {
            system_bios: vec![0; 0x1_0000],
            vga_bios: vec![0; 0x8000],
            hle: false,
        };
        let mut bus = AtBus::new(CPU_CLOCK_HZ, 0x10_0000, roms, 48_000);
        let image = FloppyImage::from_img_bytes(&vec![0x11; 1_474_560]).expect("valid image");
        bus.insert_floppy(0, image, None).expect("insert succeeds");
        Bus::io_write_byte(&mut bus, DIGITAL_OUTPUT_PORT, DOR_RUNNING);
        Bus::io_write_byte(&mut bus, DIGITAL_INPUT_PORT, 0);
        bus.finish_fdc_reset_polling();
        send(&mut bus, &specify);
        Bus::set_current_cycle(&mut bus, DRIVE_RUNNING);
        for offset in 0..512 {
            Bus::write_byte(&mut bus, DMA_BUFFER + offset, BUFFER_FILL);
        }
        bus
    }

    /// Writes command bytes to the data register.
    fn send(bus: &mut AtBus<NoTrace>, command: &[u8]) {
        for &byte in command {
            Bus::io_write_byte(bus, DATA_PORT, byte);
        }
    }

    /// Programs DMA channel 2 for 512 bytes with a mode and a mask value.
    fn program_dma(bus: &mut AtBus<NoTrace>, mode: u8, mask: u8) {
        for (port, value) in [
            (0x0B, mode),
            (0x0C, 0x00),
            (0x04, 0x00),
            (0x04, 0x90),
            (0x05, 0xFF),
            (0x05, 0x01),
            (0x81, 0x00),
            (0x0A, mask),
            (0xD4, 0x00),
        ] {
            Bus::io_write_byte(bus, port, value);
        }
    }

    /// Runs the next event of the bus.
    fn run_event(bus: &mut AtBus<NoTrace>) {
        let next = bus.next_event_cycle().expect("an event is scheduled");
        Bus::set_current_cycle(bus, next.max(bus.current_cycle + 1));
    }

    /// Returns whether the controller holds IRQ 6 active in the interrupt request
    /// register.
    fn interrupt_requested(bus: &mut AtBus<NoTrace>) -> bool {
        Bus::io_write_byte(bus, 0x20, 0x0A);
        Bus::io_read_byte(bus, 0x20) & FDC_REQUEST_MASK != 0
    }

    /// Runs the bus until IRQ 6 is active.
    fn run_to_interrupt(bus: &mut AtBus<NoTrace>) {
        while !interrupt_requested(bus) {
            run_event(bus);
        }
    }

    /// Reads the seven result bytes. The first byte releases IRQ 6.
    fn result(bus: &mut AtBus<NoTrace>) -> [u8; 7] {
        std::array::from_fn(|index| {
            let value = Bus::io_read_byte(bus, DATA_PORT);
            assert!(!interrupt_requested(bus), "result byte {index}");
            value
        })
    }

    #[test]
    fn dma_read_requests_one_interrupt_at_its_end() {
        let mut bus = running_bus(SPECIFY_DMA);
        program_dma(&mut bus, 0x46, 0x02);
        send(&mut bus, &READ_SECTOR);
        run_to_interrupt(&mut bus);
        assert_eq!(result(&mut bus), [0, 0, 0, 0, 0, 2, 2]);
        assert_eq!(Bus::read_byte(&mut bus, DMA_BUFFER), 0x11);
        assert_eq!(Bus::read_byte(&mut bus, DMA_BUFFER + 511), 0x11);
        assert_eq!(bus.fdc.next_due(), None);
    }

    #[test]
    fn verify_transfer_reads_the_sector_and_leaves_the_memory() {
        let mut bus = running_bus(SPECIFY_DMA);
        program_dma(&mut bus, 0x42, 0x02);
        send(&mut bus, &READ_SECTOR);
        run_to_interrupt(&mut bus);
        assert_eq!(result(&mut bus), [0, 0, 0, 0, 0, 2, 2]);
        assert_eq!(Bus::read_byte(&mut bus, DMA_BUFFER), BUFFER_FILL);
    }

    #[test]
    fn masked_channel_ends_the_read_with_overrun() {
        let mut bus = running_bus(SPECIFY_DMA);
        program_dma(&mut bus, 0x46, 0x06);
        send(&mut bus, &READ_SECTOR);
        run_to_interrupt(&mut bus);
        assert_eq!(result(&mut bus)[..3], [0x40, 0x10, 0]);
        assert_eq!(Bus::read_byte(&mut bus, DMA_BUFFER), BUFFER_FILL);
    }

    /// Without a terminal count the read ends after the last sector of the track.
    #[test]
    fn non_dma_read_requests_an_interrupt_for_each_byte() {
        let mut bus = running_bus(SPECIFY_NON_DMA);
        send(&mut bus, &[0x46, 0, 0, 0, 1, 2, 1, 0x1B, 0xFF]);
        for index in 0..512 {
            run_to_interrupt(&mut bus);
            // RQM, DIO, EXM and CB: a byte of the execution phase.
            assert_eq!(Bus::io_read_byte(&mut bus, MAIN_STATUS_PORT) & 0xF0, 0xF0);
            assert_eq!(Bus::io_read_byte(&mut bus, DATA_PORT), 0x11);
            assert!(!interrupt_requested(&mut bus), "byte {index}");
        }
        run_to_interrupt(&mut bus);
        assert_eq!(result(&mut bus)[..3], [0x40, 0x80, 0]);
    }

    #[test]
    fn interrupt_waits_behind_the_closed_gate() {
        let mut bus = running_bus(SPECIFY_DMA);
        Bus::io_write_byte(&mut bus, DIGITAL_OUTPUT_PORT, DOR_RUNNING & !0x08);
        send(&mut bus, &[0x0F, 0, 5]);
        while bus.fdc.next_due().is_some() {
            run_event(&mut bus);
        }
        assert!(!interrupt_requested(&mut bus));
        Bus::io_write_byte(&mut bus, DIGITAL_OUTPUT_PORT, DOR_RUNNING);
        assert!(interrupt_requested(&mut bus));
        send(&mut bus, &[0x08]);
        assert!(!interrupt_requested(&mut bus));
        assert_eq!(Bus::io_read_byte(&mut bus, DATA_PORT), 0x20);
        assert_eq!(Bus::io_read_byte(&mut bus, DATA_PORT), 5);
    }

    #[test]
    fn finished_reset_polling_leaves_no_event_and_no_interrupt() {
        let mut bus = running_bus(SPECIFY_DMA);
        Bus::io_write_byte(&mut bus, DIGITAL_OUTPUT_PORT, DOR_RUNNING & !0x04);
        Bus::io_write_byte(&mut bus, DIGITAL_OUTPUT_PORT, DOR_RUNNING);
        assert!(bus.fdc.next_due().is_some());
        bus.finish_fdc_reset_polling();
        assert_eq!(bus.fdc.next_due(), None);
        assert!(!interrupt_requested(&mut bus));
        send(&mut bus, &[0x08]);
        assert_eq!(Bus::io_read_byte(&mut bus, DATA_PORT), 0x80);
    }
}
