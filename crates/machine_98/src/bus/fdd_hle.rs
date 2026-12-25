use common::Cpu;
use device::fdd640k_hle::{TRAP_FLOPPY_STEP, TRAP_INTERRUPT_1MB, TRAP_INTERRUPT_640K};

use crate::{Pc9801Bus, TraceSink};

impl<T: TraceSink> Pc9801Bus<T> {
    /// Returns `true` if a trap of the floppy extension ROM is pending.
    pub(crate) fn fdd640k_hle_pending(&self) -> bool {
        self.fdd640k_hle.hle_pending()
    }

    /// Executes the pending trap of the floppy extension ROM. The ROM saves AX
    /// and DX on the stack before each trap.
    pub(crate) fn execute_fdd640k_hle(&mut self, cpu: &mut impl Cpu) {
        let trap = self.fdd640k_hle.take_pending_trap();
        device::bios::restore_trap_registers(cpu, |address| self.read_mem_word(address));
        match trap {
            Some(TRAP_FLOPPY_STEP) => self.hle_extension_rom_floppy_step(cpu),
            Some(TRAP_INTERRUPT_640K) => self.hle_int12h(cpu),
            Some(TRAP_INTERRUPT_1MB) => self.hle_int13h(cpu),
            _ => {}
        }
    }
}
