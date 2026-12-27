//! Main-CPU ports of the floppy interface (0x1B0 to 0x1BA).
//!
//! The PC-88VA Technical Manual describes the ports in its I/O port map and in
//! the chapter about the disk interface. Port 0x1B0 connects the uPD765A and the
//! drives to the V30 or to the sub CPU. The V30 reaches the other ports in the
//! DMA mode only.
//!
//! Both CPUs write the same latches of the drives and of the controller clock.
//! The system software relies on it: after a mode change the V30 starts the
//! motors only when the sub CPU reports them as off, and the sub CPU follows the
//! same rule.
//!
//! Some bits have no effect in this model:
//!
//! - DSI of port 0x1B2 keeps the drive select away from the drives while the
//!   track density changes. The disk ROM and the BIOS set it only for this
//!   change, and no command runs then.
//! - PCM of port 0x1B4 selects the write precompensation. A disk image keeps no
//!   bit shift.
//! - XTMASK and TTRG of port 0x1B6 control the FDC timer. Its interrupt lets the
//!   BIOS count the time to the motor stop. Without it the motors run on, and
//!   the drives stay ready.

use common::TraceSink;

use super::Pc88VaBus;

/// Port 0x1B0 bit 0: DMA mode. A clear bit selects the intelligent mode.
const INTERFACE_MODE_DMA: u8 = 0x01;

/// Port 0x1B6 bit 7: reset of the controller (FDCRST).
const CONTROL_RESET: u8 = 0x80;

/// Port 0x1B6 bit 6: forced ready signal (FDCFRY).
const CONTROL_FORCED_READY: u8 = 0x40;

/// Port 0x1B6 bit 5: the write changes the forced ready signal (FRYCEN).
const CONTROL_FORCED_READY_CHANGE: u8 = 0x20;

/// Port 0x1B6 bit 4: passes the byte requests to the DMA controller (DMAE).
const CONTROL_DMA_ENABLE: u8 = 0x10;

/// Port 0x1B6 bit 4 of a read: the selected drive is ready (RDY).
const STATUS_DRIVE_READY: u8 = 0x10;

/// Value of a port that is not connected to the V30.
const DISCONNECTED: u8 = 0xFF;

impl<T: TraceSink> Pc88VaBus<T> {
    /// Reads a port of the floppy interface.
    pub(super) fn read_main_fdc_port(&mut self, port: u16) -> u8 {
        match port {
            0x1B6 if self.fdc_dma_mode => self.read_fdc_main_status(),
            0x1B8 if self.fdc_dma_mode => self.read_fdc_status(),
            0x1BA if self.fdc_dma_mode => self.read_fdc_data(),
            0x1B8 | 0x1BA => DISCONNECTED,
            _ => 0x00,
        }
    }

    /// Writes a port of the floppy interface.
    pub(super) fn write_main_fdc_port(&mut self, port: u16, value: u8) {
        match port {
            0x1B0 => self.select_fdc_mode(value & INTERFACE_MODE_DMA != 0),
            0x1B2 if self.fdc_dma_mode => self.write_drive_control(value),
            0x1B4 if self.fdc_dma_mode => self.write_motor_control(value),
            0x1B6 if self.fdc_dma_mode => self.write_fdc_main_control(value),
            0x1BA if self.fdc_dma_mode => self.write_fdc_data(value),
            _ => {}
        }
    }

    /// Connects the controller and the drives to the V30 in the DMA mode or to
    /// the sub CPU. The drive time continues from its present value.
    fn select_fdc_mode(&mut self, dma_mode: bool) {
        if dma_mode == self.fdc_dma_mode {
            return;
        }
        self.fdc_mode_change_nanoseconds = self.fdc_now();
        self.fdc_dma_mode = dma_mode;
        self.change_floppy_drives(Self::update_forced_ready_signal);
    }

    /// Writes the control port 2 (0x1B6): the reset, the forced ready signal and
    /// the DMA enable.
    fn write_fdc_main_control(&mut self, value: u8) {
        self.change_floppy_drives(|bus| {
            bus.fdc_dma_enabled = value & CONTROL_DMA_ENABLE != 0;
            if value & CONTROL_FORCED_READY_CHANGE != 0 {
                bus.fdc_forced_ready = value & CONTROL_FORCED_READY != 0;
            }
            bus.update_forced_ready_signal();
            let kept = bus.fdc.state.control & !CONTROL_RESET;
            bus.fdc.write_control(kept | value & CONTROL_RESET);
            if bus.fdc.reset_asserted_by_control() {
                let now = bus.fdc_now();
                bus.fdc_sequencer
                    .assert_reset(now, &mut bus.fdc, &mut bus.floppy_drives);
            }
            if bus.fdc.reset_released_by_control() {
                let data_rate = bus.fdc_data_rate(bus.fdc.current_drive());
                bus.fdc_sequencer.release_reset(bus.fdc_now(), data_rate);
            }
        });
    }

    /// Reads the status of the control port 2 (0x1B6). The RDY bit follows the
    /// RDY input of the controller for the drive of its last data command.
    fn read_fdc_main_status(&self) -> u8 {
        if self.fdc.drive_ready(self.fdc.current_drive()) {
            STATUS_DRIVE_READY
        } else {
            0x00
        }
    }
}

#[cfg(test)]
mod tests {
    use device::upd765a_fdc::FdcPhase;

    use crate::bus::floppy_test_support::{
        DMA_BUFFER, DMA_ENABLE, DRIVE_CONTROL, MAIN_CONTROL, MAIN_DRIVE_CONTROL, MAIN_MODE,
        MAIN_MOTOR_CONTROL, MODE_2D, MODE_2DD, MODE_2HD, MOTOR_CONTROL, Path, SECTOR_BYTES,
        data_command, disk, dma_address, drive_ready, interrupted, new_bus_on, ready_bus,
        ready_bus_with_two_disks, run_command, run_milliseconds, run_until, sense_drive,
        start_dma_command, take_drive_statuses, write_drive_control, write_fdc_command,
        write_motor_control,
    };

    /// Control value of the reset with the forced ready signal of the BIOS.
    const RESET_FORCED_READY: u8 = 0xE0;

    /// Control value that sets the forced ready signal.
    const FORCED_READY_ON: u8 = 0x60;

    /// Control value that clears the forced ready signal.
    const FORCED_READY_OFF: u8 = 0x20;

    /// ST3 bit of the RDY input.
    const ST3_READY: u8 = 0x20;

    /// Port 0x1B0 routes a pending interrupt to the V30 or to the sub CPU.
    #[test]
    fn mode_port_routes_the_interrupt() {
        const FDC_IRQ_VECTOR: u8 = 0x13;

        let mut bus = ready_bus(Path::Sub, disk(2));
        write_fdc_command(&mut bus, &[0x0F, 0x00, 0x02]);
        run_until(&mut bus, |bus| interrupted(bus));
        assert!(!bus.pic.has_pending_irq());
        bus.io_write(MAIN_MODE, 0x01);
        assert!(!bus.sub_irq_pending());
        assert_eq!(bus.pic.acknowledge(), FDC_IRQ_VECTOR);
        bus.io_write(MAIN_MODE, 0x00);
        assert!(bus.sub_irq_pending());
        assert!(!bus.pic.has_pending_irq());
        assert_eq!(take_drive_statuses(&mut bus), [0x20]);
    }

    /// The ports 0x1B2 and 0xF4 write one latch, and so do the ports 0x1B4 and
    /// 0xF8. Each port works in its mode only.
    #[test]
    fn both_cpus_write_the_same_drive_latches() {
        let mut bus = new_bus_on(Path::Sub);
        for (path, drive_control, motors) in [
            (Path::Sub, MODE_2HD, 0x01),
            (Path::Main, MODE_2DD, 0x02),
            (Path::Sub, MODE_2D, 0x03),
        ] {
            bus.io_write(MAIN_MODE, u8::from(path == Path::Main));
            write_drive_control(&mut bus, drive_control);
            write_motor_control(&mut bus, motors);
            match path {
                Path::Sub => {
                    bus.io_write(MAIN_DRIVE_CONTROL, 0xFF);
                    bus.io_write(MAIN_MOTOR_CONTROL, 0xFF);
                }
                Path::Main => {
                    bus.sub_io_write(DRIVE_CONTROL, 0xFF);
                    bus.sub_io_write(MOTOR_CONTROL, 0xFF);
                }
            }
            assert_eq!((bus.drive_mode, bus.motor_on), (drive_control, motors));
        }
    }

    /// A reset ends a running command and the seeks of both drives without an
    /// interrupt. The controller reports the ready drives after the release, and
    /// the next command works.
    #[test]
    fn reset_ends_a_running_command_and_the_seeks() {
        for command in [0x46, 0x45] {
            let mut bus = ready_bus_with_two_disks(Path::Main);
            write_fdc_command(&mut bus, &[0x0F, 0x01, 30]);
            let bytes = data_command(command, 1, 1, 0xFF);
            start_dma_command(&mut bus, &bytes, &[0x5A], SECTOR_BYTES);
            run_until(&mut bus, |bus| dma_address(bus) == DMA_BUFFER + 100);
            bus.io_write(MAIN_CONTROL, RESET_FORCED_READY);
            assert_eq!(bus.fdc.state.phase, FdcPhase::Idle);
            assert!(!interrupted(&bus));
            run_milliseconds(&mut bus, 200);
            assert_eq!(dma_address(&bus), DMA_BUFFER + 100);
            assert!(!interrupted(&bus));
            bus.io_write(MAIN_CONTROL, FORCED_READY_OFF);
            run_milliseconds(&mut bus, 5);
            let statuses = take_drive_statuses(&mut bus);
            assert!(statuses.iter().all(|status| status & 0xC0 == 0xC0));

            let read = data_command(0x46, 2, 2, 0xFF);
            let transfer = run_command(&mut bus, &read, &[], Some(SECTOR_BYTES));
            assert_eq!(transfer.result[..3], [0, 0, 0]);
            assert_eq!(transfer.data, [2; SECTOR_BYTES]);
        }
    }

    /// FDCFRY changes the forced ready signal only together with FRYCEN. The RDY
    /// bit of the port and ST3 follow it.
    #[test]
    fn forced_ready_changes_with_its_enable_bit_only() {
        let mut bus = new_bus_on(Path::Main);
        for (control, ready) in [
            (0x00, false),
            (0x40, false),
            (FORCED_READY_ON, true),
            (0x00, true),
            (DMA_ENABLE, true),
            (FORCED_READY_OFF, false),
            (0x40, false),
        ] {
            bus.io_write(MAIN_CONTROL, control);
            assert_eq!(sense_drive(&mut bus, 0) & ST3_READY != 0, ready);
            let expected = if ready { 0x10 } else { 0x00 };
            assert_eq!(bus.io_read(MAIN_CONTROL).0, expected, "{control:02X}");
            assert!(!drive_ready(&mut bus, 0), "the drive stays without a disk");
        }
    }

    /// The RDY bit of the port follows the drive of the last data command.
    #[test]
    fn ready_bit_follows_the_selected_drive() {
        let mut bus = ready_bus(Path::Main, disk(2));
        for (drive, expected) in [(0, 0x10), (1, 0x00)] {
            run_command(&mut bus, &[0x4A, drive], &[], None);
            assert_eq!(bus.io_read(MAIN_CONTROL).0 & 0x10, expected);
        }
    }
}
