//! Disk sub-CPU (PC80S31K) I/O writes.

use common::TraceSink;

use super::Pc8801Bus;

impl<T: TraceSink> Pc8801Bus<T> {
    /// Writes a disk sub-CPU port and reports whether it was decoded.
    pub fn sub_io_write(&mut self, port: u16, value: u8) -> bool {
        match port & 0xFF {
            // Interrupt acknowledge latch: no-op (no vector latch).
            0xF0 => {}
            // Drive control: speed and track density of each drive, FDC clock.
            0xF4 => self.write_drive_control(value),
            // Write precompensation: no-op.
            0xF7 => {}
            // Motor of each drive.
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
