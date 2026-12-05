//! Processor extension interface of the execution unit: the BUSY# and ERROR# inputs and the
//! condition latches of the ESC routines. PEREQ, PEACK and the exception 9 entry 2DC are outside
//! the model.

use super::Intel286;
use crate::Host;

save_state::runtime_state! {
    /// Levels of the processor extension inputs, sampled once a clock.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct ExtensionInputs {
        /// True while BUSY# is active.
        pub busy: bool,
        /// True while ERROR# is active.
        pub error: bool,
    }
}

impl Intel286 {
    /// Samples BUSY# and ERROR# for the microwords of the clock.
    pub(super) fn sample_extension_inputs<H: Host>(&mut self, host: &mut H) {
        self.extension_inputs = ExtensionInputs {
            busy: host.busy_active(),
            error: host.error_active(),
        };
    }

    /// Returns true while BUSY# is active.
    pub(super) fn extension_busy(&self) -> bool {
        self.extension_inputs.busy
    }

    /// Returns true while ERROR# is active.
    pub(super) fn extension_error(&self) -> bool {
        self.extension_inputs.error
    }

    /// Sets a condition latch (AJ 31, 32, 33 and 35 set the latches 1, 2, 3 and 5). The latches
    /// clear at the start of every instruction, an assumed rule.
    pub(super) fn set_condition_latch(&mut self, latch: u8) {
        self.condition_latches |= 1 << latch;
    }

    /// Clears a condition latch (AJ 2F clears latch 5, assumed).
    pub(super) fn clear_condition_latch(&mut self, latch: u8) {
        self.condition_latches &= !(1 << latch);
    }

    /// Returns true when a condition latch is set.
    pub(super) fn condition_latch(&self, latch: u8) -> bool {
        self.condition_latches & (1 << latch) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condition_latches_are_independent() {
        let mut cpu = Intel286::new();
        cpu.set_condition_latch(3);
        assert!(cpu.condition_latch(3));
        assert!(!cpu.condition_latch(1));
        assert!(!cpu.condition_latch(5));
    }

    #[test]
    fn clear_condition_latch_keeps_the_other_latches() {
        let mut cpu = Intel286::new();
        cpu.set_condition_latch(2);
        cpu.set_condition_latch(3);
        cpu.set_condition_latch(5);
        cpu.clear_condition_latch(5);
        assert!(!cpu.condition_latch(5));
        assert!(cpu.condition_latch(2));
        assert!(cpu.condition_latch(3));
    }
}
