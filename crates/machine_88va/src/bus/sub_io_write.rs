//! Floppy sub-CPU (PC80S31K) I/O writes.

use super::Pc88VaBus;

impl<T: common::TraceSink> Pc88VaBus<T> {
    /// Writes a sub-CPU I/O byte and reports whether the port was decoded. The
    /// uPD765A and the drives take writes in the intelligent mode of the floppy
    /// interface only.
    pub(crate) fn sub_io_write(&mut self, port: u16, value: u8) -> bool {
        match port & 0xFF {
            // Interrupt acknowledge latch: no-op (no vector latch).
            0xF0 => {}
            0xF4 | 0xF8 | 0xFB if self.fdc_dma_mode => {}
            // Modes of the drives and clock of the uPD765A.
            0xF4 => self.write_drive_control(value),
            // Write precompensation: no-op.
            0xF7 => {}
            // Motors of the drives.
            0xF8 => self.write_motor_control(value),
            // uPD765A data register: command/parameter bytes or PIO data bytes.
            0xFB => self.write_fdc_data(value),
            // PPI mailbox (disk side): A->peer B, B->peer A, C/control -> resync.
            0xFC => {
                self.ppi_link.write_sub(0, value);
            }
            0xFD => {
                self.ppi_link.write_sub(1, value);
            }
            0xFE | 0xFF => {
                if self.ppi_link.write_sub((port & 0x03) as u8, value) {
                    self.arm_ppi_resync();
                }
            }
            _ => return false,
        }
        true
    }
}
