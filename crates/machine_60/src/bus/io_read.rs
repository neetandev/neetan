//! I/O port reads, dispatched per machine generation.

use common::TraceSink;

use super::{OPEN_BUS, Pc6000Bus};
use crate::config::Pc6000Model;

impl<T: TraceSink> Pc6000Bus<T> {
    /// Reads a byte and reports whether the hardware decoded the port.
    pub fn io_read(&mut self, port: u16) -> (u8, bool) {
        match port & 0xF0 {
            0x90 => {
                let offset = (port & 0x03) as u8;
                let latch = if offset == 0 {
                    self.sub.read_latch()
                } else {
                    self.sub.latch()
                };
                (self.ppi.read(offset, latch), true)
            }
            0xA0 => (self.psg_read(port), true),
            0xB0 if !self.model.is_sr() && self.model.has_builtin_fdd() && port & 0xFF == 0xB2 => {
                (self.fdc_read(port), true)
            }
            0xD0 if self.model.has_builtin_fdd() => (self.fdc_read(port), true),
            _ => self.io_read_extended(port),
        }
    }

    /// Reads the generation-specific ports. The base PC-6001 leaves them as
    /// open bus.
    fn io_read_extended(&mut self, port: u16) -> (u8, bool) {
        match self.model {
            Pc6000Model::Pc6001 => (OPEN_BUS, false),
            Pc6000Model::Pc6001Mk2 | Pc6000Model::Pc6601 => self.io_read_mk2(port),
            Pc6000Model::Pc6001Mk2Sr | Pc6000Model::Pc6601Sr => self.io_read_sr(port),
        }
    }

    /// Reads the PC-6001mkII / PC-6601 ports.
    fn io_read_mk2(&mut self, port: u16) -> (u8, bool) {
        let value = match port & 0xFF {
            0xE0..=0xEF => self.voice.read((port & 0x03) as u8),
            0xF0 => self
                .memory
                .banked()
                .map_or(OPEN_BUS, |memory| memory.read_bank_low()),
            0xF1 => self
                .memory
                .banked()
                .map_or(OPEN_BUS, |memory| memory.read_bank_high()),
            0xF2 => self
                .memory
                .banked()
                .map_or(OPEN_BUS, |memory| memory.write_bank()),
            _ => return (OPEN_BUS, false),
        };
        (value, true)
    }

    /// Reads port 0xB2 of the PC-6001mkIISR / PC-6601SR. Bit 1 is set on the
    /// PC-6601SR, and bit 0 holds the interrupt line of its built-in FDC.
    fn read_sr_floppy_status(&self) -> u8 {
        match self.model {
            Pc6000Model::Pc6601Sr => 0x02 | u8::from(self.fdc_interrupt_line()),
            Pc6000Model::Pc6001
            | Pc6000Model::Pc6001Mk2
            | Pc6000Model::Pc6601
            | Pc6000Model::Pc6001Mk2Sr => 0x01,
        }
    }

    /// Reads the PC-6001mkIISR / PC-6601SR ports.
    fn io_read_sr(&mut self, port: u16) -> (u8, bool) {
        let value = match port & 0xFF {
            0x60..=0x67 => self
                .memory
                .sr()
                .map_or(OPEN_BUS, |memory| memory.read_page((port & 0x07) as usize)),
            0x68..=0x6F => self
                .memory
                .sr()
                .map_or(OPEN_BUS, |memory| memory.write_page((port & 0x07) as usize)),
            0x80 => self.serial.read_data().0,
            0x81 => self.serial.read_status(),
            0xB2 => self.read_sr_floppy_status(),
            0xB8..=0xBF => self.interrupt.sr_vector((port & 0x07) as usize),
            0xE0..=0xEF => self.voice.read((port & 0x03) as u8),
            0xF0 => self
                .memory
                .sr()
                .map_or(OPEN_BUS, |memory| memory.compat_read_bank_low()),
            0xF1 => self
                .memory
                .sr()
                .map_or(OPEN_BUS, |memory| memory.compat_read_bank_high()),
            0xF2 => self
                .memory
                .sr()
                .map_or(OPEN_BUS, |memory| memory.compat_write_bank()),
            _ => return (OPEN_BUS, false),
        };
        (value, true)
    }
}

#[cfg(test)]
mod tests {
    use crate::{bus::Pc6000Bus, config::Pc6000Model, scheduler::Event60};

    /// The seek interrupt sets bit 0, and SENSE INTERRUPT STATUS clears it.
    #[test]
    fn port_b2_of_the_pc6601sr_follows_the_fdc_interrupt() {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6601Sr, 48_000);
        assert_eq!(bus.io_read(0xB2), (0x02, true));

        for byte in [0x0F, 0x00, 0x05] {
            bus.io_write(0xDD, byte);
        }
        assert_eq!(bus.io_read(0xB2), (0x02, true));
        let seek_end =
            bus.scheduler.capture_state().fire_cycles[Event60::FdcSeekComplete as usize].unwrap();
        bus.set_current_cycle(seek_end);
        bus.process_events();
        assert_eq!(bus.io_read(0xB2), (0x03, true));

        bus.io_write(0xDD, 0x08);
        bus.io_read(0xDD);
        bus.io_read(0xDD);
        assert_eq!(bus.io_read(0xB2), (0x02, true));
    }

    #[test]
    fn port_b2_of_the_pc6001mk2sr_is_constant() {
        let mut bus = Pc6000Bus::new(Pc6000Model::Pc6001Mk2Sr, 48_000);
        assert_eq!(bus.io_read(0xB2), (0x01, true));
    }

    /// The power-on test of the ROM writes 55H and AAH and reads them back.
    #[test]
    fn page_ports_read_back_on_the_models_with_a_built_in_drive() {
        for model in [Pc6000Model::Pc6601, Pc6000Model::Pc6601Sr] {
            let mut bus = Pc6000Bus::new(model, 48_000);
            bus.io_write(0xB1, 0xF3);
            for page in 0xD0..=0xD3 {
                bus.io_write(page, 0x55);
                bus.io_write(0x0100 | page, 0xAA);
                assert_eq!(bus.io_read(0x0100 | page), (0xAA, true));
                assert_eq!(bus.io_read(page), (0x55, true));
            }
        }
    }
}
