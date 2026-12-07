//! Microsequencer: one microword per clock, the delay word after every jump, call, return and
//! RNI, the redirect of a protection test, the start of the next decoded instruction or event,
//! stalls, the entry of the fault dispatch and the count of the protection violations of an
//! instruction.

use super::{
    Intel286,
    microcode_generated::{
        DIVIDE_ERROR_ENTRY, DOUBLE_FAULT_ENTRY, FAULT_DISPATCH_ENTRY, PROBE_VIOLATION_ENTRY,
        SHUTDOWN_ENTRY,
    },
};
use crate::UnimplementedPath;

/// Sequencer address that takes the next decoded instruction.
pub(super) const NEXT_INSTRUCTION: u16 = 0xFFFF;

/// Number of protection violations of an instruction that enters the double fault entry.
const DOUBLE_FAULT_VIOLATIONS: u8 = 2;
/// Number of protection violations of an instruction that enters the shutdown entry.
const SHUTDOWN_VIOLATIONS: u8 = 3;
/// Clocks between the entry of the fault dispatch and its first word. The value is fitted: every
/// limit fault of the suite delivers its exception two clocks later than the words give.
pub(super) const FAULT_DISPATCH_DELAY_CLOCKS: u8 = 2;

save_state::runtime_state! {
    /// Addresses of the microsequencer.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Sequencer {
        /// Address of the word that runs in the next clock.
        pub next_address: u16,
        /// Address of the word after it.
        pub following_address: u16,
        /// Return address of the microcode subroutine call.
        pub return_address: u16,
        /// True when the current word took a jump.
        pub jump_taken: bool,
        /// True when the previous word took a jump.
        pub previous_jump_taken: bool,
        /// Redirect of a protection test that waits for its word.
        pub redirect: Option<Redirect>,
    }
}

save_state::runtime_state_enum! {
    /// Event of a failed check that runs no bus cycle.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum CheckEvent {
        /// A failed LIMIT_CHECK: the fault dispatch.
        LimitFault = 0,
        /// A limit violation of an M_RD_PROBE: the event entry PROBE_VIOLATION_ENTRY (assumed).
        ProbeViolation = 1,
    }
}

save_state::runtime_state! {
    /// Redirect of a protection test: the target address replaces a later word.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Redirect {
        /// Microcode address that runs in place of the replaced word.
        pub target: u16,
        /// Completed words, the test word included, until the target runs.
        pub words_left: u8,
        /// True when a firing term of the test drives Q0, the violation output.
        pub violation: bool,
    }
}

impl Default for Sequencer {
    /// Returns a sequencer that waits for the next instruction.
    fn default() -> Self {
        Self {
            next_address: NEXT_INSTRUCTION,
            following_address: NEXT_INSTRUCTION,
            return_address: 0,
            jump_taken: false,
            previous_jump_taken: false,
            redirect: None,
        }
    }
}

impl Intel286 {
    /// Runs the execution unit for one clock. Returns the address of the executed microword.
    ///
    /// The second clock of an effective address keeps the address unit busy. A stalled
    /// microword repeats in the next clock. A pending fault starts the fault dispatch in the
    /// next clock. A divide error or a failed check without a bus cycle in the previous clock
    /// discards the word of this clock. The discard is fitted to D8 after a failed LIMIT_CHECK
    /// and assumed after a violating M_RD_PROBE.
    #[inline(always)]
    pub(super) fn step_execution_unit(&mut self) -> Option<u16> {
        self.address_unit.busy = core::mem::take(&mut self.address_unit.second_clock_requested);
        if self.fault_dispatch_delay > 0 {
            self.fault_dispatch_delay -= 1;
            return None;
        }
        if self.divide_error_pending {
            self.divide_error_pending = false;
            self.enter_divide_error();
            return None;
        }
        if let Some(check_event) = self.check_event {
            self.check_event = None;
            match check_event {
                CheckEvent::LimitFault => self.enter_fault_dispatch(),
                CheckEvent::ProbeViolation => self.enter_probe_violation(),
            }
            return None;
        }
        if self.sequencer.next_address == NEXT_INSTRUCTION {
            if self.fault_pending {
                self.enter_fault_dispatch();
            } else if !self.start_next_instruction() {
                return None;
            }
        }
        if self.stop.is_some() {
            return None;
        }
        let sequencer = self.sequencer;
        let address = self.execute_next_microword();
        if self.stalled {
            self.sequencer = sequencer;
        } else {
            self.count_step_in_previous_word = core::mem::take(&mut self.count_step_in_word);
            if !self.fault_pending {
                self.advance_redirect();
            }
        }
        if self.fault_pending {
            self.enter_fault_dispatch();
        }
        Some(address)
    }

    /// Starts the work after an instruction boundary. Returns true when its first word runs in
    /// this clock.
    ///
    /// The instruction start hold input keeps the execution unit waiting before any other
    /// decision.
    /// The clear of the interrupt flag holds the start for one clock, and the hold clock
    /// chooses the boundary event again with the cleared flag (assumed). An event chosen at the
    /// RNI word enters its microcode in place of the next instruction. The single step trap
    /// of a HLT with TF set enters at once after the halt cycle (assumed). In the halt state an
    /// event enters its microcode in the next clock (assumed). Else the next decoded
    /// instruction starts when it is ready. While the execution unit waits for it, no new
    /// event is chosen (assumed).
    fn start_next_instruction(&mut self) -> bool {
        if self.instruction_start_held {
            self.held_at_instruction_start = true;
            return false;
        }
        if self.interrupt_clear_hold {
            self.interrupt_clear_hold = false;
            self.choose_boundary_event();
            return false;
        }
        if let Some(event) = self.take_boundary_event() {
            self.enter_event(event);
            return true;
        }
        if self.halted() {
            if let Some(event) = self.halt_wake_event() {
                self.enter_event(event);
            }
            return false;
        }
        let io_privilege = self.io_privilege_allowed();
        let Some(instruction) = self
            .instruction_unit
            .take_ready(self.clock_count, io_privilege)
        else {
            return false;
        };
        self.current = instruction;
        self.registers.instruction_pointer = instruction.offset;
        self.begin_instruction_events();
        self.begin_instruction(instruction.entry);
        true
    }

    /// Clears the per-instruction state and continues at the entry of an instruction or event.
    pub(super) fn begin_instruction(&mut self, entry: u16) {
        self.instruction_finished = false;
        self.violation_count = 0;
        self.word_mode = false;
        self.count_recovery_pending = false;
        self.stack_recovery_pending = false;
        self.condition_latches = 0;
        self.protection.error_code_flag = false;
        self.sequencer.redirect = None;
        self.sequencer.next_address = entry;
        self.sequencer.following_address = entry.wrapping_add(1);
    }

    /// Executes the microword at the next address and advances the addresses.
    fn execute_next_microword(&mut self) -> u16 {
        self.sequencer.previous_jump_taken = core::mem::take(&mut self.sequencer.jump_taken);
        let address = self.sequencer.next_address;
        self.sequencer.next_address = self.sequencer.following_address;
        self.sequencer.following_address = self.sequencer.next_address.wrapping_add(1);
        self.stalled = false;
        self.lock.last_marked = false;
        self.transfer_requested_in_word = false;
        self.execute_microword(address);
        address
    }

    /// Continues at the fault dispatch entry and drops the outstanding transfers and a waiting
    /// redirect, also one whose target would run in this clock (fitted to LLDT with TI set). The
    /// first word of the dispatch runs FAULT_DISPATCH_DELAY_CLOCKS clocks later. The fault
    /// counts as a protection violation, and the second and third violation of the instruction
    /// enter the double fault and the shutdown entry in the same clock (assumed).
    fn enter_fault_dispatch(&mut self) {
        self.fault_pending = false;
        self.cancel_transfers();
        let entry = match self.count_violation() {
            Some(entry) => entry,
            None => {
                self.fault_dispatch_delay = FAULT_DISPATCH_DELAY_CLOCKS;
                FAULT_DISPATCH_ENTRY
            }
        };
        self.instruction_finished = false;
        self.sequencer.next_address = entry;
        self.sequencer.following_address = entry + 1;
        self.sequencer.jump_taken = false;
        self.sequencer.redirect = None;
    }

    /// Counts a protection violation of the current instruction. Returns the double fault entry
    /// for the second violation, the shutdown entry from the third on and None for the first.
    /// [P849] col. 8, l. 39-40 gives the shutdown at the third violation, and [PRM] 9.6.2 the
    /// double fault after the exceptions 0 and 10 to 13. The count of the address unit faults,
    /// the divide error and the PLA03 terms with Q0 is assumed.
    ///
    /// The words after a violation run with word width: assumed for the fault dispatch and the
    /// divide error, fitted for the PLA03 violations (HLT at CPL 3, a byte instruction whose
    /// exception reads a gate). The double fault and the shutdown entry drop the data of the
    /// outstanding reads like FLUSH39 of the fault tail (fitted to a double fault in place of a
    /// gate test redirect, whose gate selector read is still on the bus).
    pub(super) fn count_violation(&mut self) -> Option<u16> {
        self.word_mode = true;
        self.violation_count = self.violation_count.saturating_add(1);
        let entry = match self.violation_count {
            DOUBLE_FAULT_VIOLATIONS => DOUBLE_FAULT_ENTRY,
            count if count >= SHUTDOWN_VIOLATIONS => SHUTDOWN_ENTRY,
            _ => return None,
        };
        self.flush_bus_unit_work();
        Some(entry)
    }

    /// Continues at the event entry of a violating M_RD_PROBE and drops the outstanding
    /// transfers and a waiting redirect like the fault dispatch entry (assumed). The words from
    /// the entry on restart the code fetch at IP_NEXT and clear ZF.
    fn enter_probe_violation(&mut self) {
        self.cancel_transfers();
        self.instruction_finished = false;
        self.sequencer.next_address = PROBE_VIOLATION_ENTRY;
        self.sequencer.following_address = PROBE_VIOLATION_ENTRY + 1;
        self.sequencer.jump_taken = false;
        self.sequencer.redirect = None;
    }

    /// Continues at the divide error entry. The word of this clock runs without an effect, and
    /// the dynamic CROM delays the entry word by one clock, [P484] col. 30, l. 55-58.
    ///
    /// The discard of the word is fitted: the divide errors of AAM (D4) fix the timing, and the
    /// IDIV traces keep AL and AX, which the word after QUOTIENT_SIGN writes. The divide error
    /// counts as a protection violation of the instruction.
    fn enter_divide_error(&mut self) {
        let entry = self.count_violation().unwrap_or(DIVIDE_ERROR_ENTRY);
        self.instruction_finished = false;
        self.sequencer.next_address = entry;
        self.sequencer.following_address = entry + 1;
        self.sequencer.jump_taken = false;
        self.sequencer.redirect = None;
    }

    /// Latches the redirect of a protection test word, whose target replaces the word `delay`
    /// words after the test word. A redirect that still waits stops the core.
    pub(super) fn request_redirect(&mut self, target: u16, violation: bool, delay: u8) {
        if self.sequencer.redirect.is_some() {
            self.unimplemented(UnimplementedPath::RedirectWhileRedirectWaits);
            return;
        }
        self.sequencer.redirect = Some(Redirect {
            target,
            words_left: delay,
            violation,
        });
    }

    /// Counts a completed word for the waiting redirect. After the last delay word behind the
    /// test word the target runs next, in place of the address that the words chose, and an
    /// execution unit transfer that this last word requested and that waits in the request latch
    /// is discarded. A stalled clock does not count. The redirect of a violation counts
    /// the violation when its target runs (fitted, see `protection_test`).
    fn advance_redirect(&mut self) {
        let Some(redirect) = self.sequencer.redirect.as_mut() else {
            return;
        };
        redirect.words_left -= 1;
        if redirect.words_left > 0 {
            return;
        }
        let Redirect {
            target, violation, ..
        } = *redirect;
        self.sequencer.redirect = None;
        self.discard_waiting_transfer();
        let target = if violation {
            self.count_violation().unwrap_or(target)
        } else {
            target
        };
        self.sequencer.next_address = target;
        self.sequencer.following_address = target.wrapping_add(1);
        self.instruction_finished = false;
    }

    /// Continues at `target` after the delay word. The generator checks that no delay word of a
    /// firing RNI holds a jump.
    pub(super) fn jump(&mut self, target: u16) {
        self.sequencer.following_address = target;
        self.sequencer.jump_taken = true;
    }

    /// Calls the subroutine at `target` after the delay word. It returns behind the delay word.
    pub(super) fn call(&mut self, target: u16) {
        self.sequencer.return_address = self.sequencer.next_address.wrapping_add(1);
        self.jump(target);
    }

    /// Returns from the subroutine after the delay word. The return counts as a jump without
    /// a taken branch: an RNI in its delay word fires, and the return target runs as the last
    /// word (fitted, word 3E4 of LAR, LSL, VERR and VERW).
    pub(super) fn micro_return(&mut self) {
        self.sequencer.following_address = self.sequencer.return_address;
    }

    /// Ends the instruction. The next decoded instruction or an event starts after the delay
    /// word. The transfer of the word is the last of the instruction, and a prefetch halt of an
    /// exception entry ends.
    fn run_next_instruction(&mut self) {
        self.sequencer.following_address = NEXT_INSTRUCTION;
        self.instruction_finished = true;
        self.choose_boundary_event();
        self.mark_last_transfer();
        self.end_exception_prefetch_halt();
    }

    /// Ends the instruction when the previous word took its jump (RNI_IF_TAKEN). The jump target
    /// becomes the delay word. Returns true when the instruction ends.
    pub(super) fn run_next_instruction_if_taken(&mut self) -> bool {
        let taken = self.sequencer.previous_jump_taken;
        if taken {
            self.run_next_instruction();
        }
        taken
    }

    /// Ends the instruction unless the previous word took its jump (RNI). In the delay word of a
    /// taken jump the sequence continues at the jump target.
    pub(super) fn run_next_instruction_unless_taken(&mut self) {
        if !self.sequencer.previous_jump_taken {
            self.run_next_instruction();
        }
    }

    /// Returns true in protected mode.
    pub(super) fn protected_mode(&self) -> bool {
        self.registers.machine_status & 1 != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rni_in_the_delay_word_of_a_taken_jump_continues_at_the_target() {
        let mut cpu = Intel286::new();
        cpu.instruction_finished = false;
        cpu.sequencer.previous_jump_taken = true;
        cpu.sequencer.following_address = 0x2E7;
        cpu.run_next_instruction_unless_taken();
        assert_eq!(cpu.sequencer.following_address, 0x2E7);
        assert!(!cpu.instruction_finished);
        assert!(cpu.run_next_instruction_if_taken());
        assert_eq!(cpu.sequencer.following_address, NEXT_INSTRUCTION);
    }

    #[test]
    fn fault_dispatch_of_a_byte_instruction_runs_with_word_width() {
        let mut cpu = Intel286::new();
        cpu.current.word = false;
        cpu.enter_fault_dispatch();
        assert!(cpu.word_mode);
        assert_eq!(cpu.sequencer.next_address, FAULT_DISPATCH_ENTRY);
        assert_eq!(cpu.stop_reason(), None);
    }

    #[test]
    fn second_and_third_fault_enter_the_double_fault_and_the_shutdown() {
        let mut cpu = Intel286::new();
        cpu.enter_fault_dispatch();
        assert_eq!(cpu.sequencer.next_address, FAULT_DISPATCH_ENTRY);
        cpu.enter_fault_dispatch();
        assert_eq!(cpu.sequencer.next_address, DOUBLE_FAULT_ENTRY);
        cpu.enter_fault_dispatch();
        assert_eq!(cpu.sequencer.next_address, SHUTDOWN_ENTRY);
        assert_eq!(cpu.stop_reason(), None);
    }

    #[test]
    fn rni_after_a_word_without_a_jump_ends_the_instruction() {
        let mut cpu = Intel286::new();
        cpu.sequencer.next_address = 0x2E9;
        cpu.run_next_instruction_unless_taken();
        assert_eq!(cpu.sequencer.following_address, NEXT_INSTRUCTION);
        assert!(!cpu.run_next_instruction_if_taken());
    }
}
