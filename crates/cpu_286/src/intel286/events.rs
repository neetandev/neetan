//! Asynchronous events of the execution unit: the INTR and NMI inputs, the single step trap,
//! the interrupt inhibit after a load of SS, the choice of the event at an instruction boundary
//! and the halt and shutdown states.

use super::{
    Intel286,
    instruction_unit::DecodedInstruction,
    microcode_generated::{INTERRUPT_ACKNOWLEDGE_ENTRY, NMI_ENTRY, SINGLE_STEP_ENTRY},
    register_file::{INTERRUPT_FLAG, SegmentRegister, TRAP_FLAG},
};
use crate::Host;

/// A1 of a halt cycle: high for HLT, low for the shutdown.
const HALT_ADDRESS_A1: u32 = 1 << 1;

save_state::runtime_state_enum! {
    /// Halt state of the execution unit.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) enum HaltState {
        /// The execution unit runs instructions.
        #[default]
        Running = 0,
        /// After the halt cycle of HLT. NMI, INTR with IF set and RESET end it, [HAR] p.36.
        Halted = 1,
        /// After the shutdown cycle. NMI and RESET end it, [HAR] p.36.
        ShutDown = 2,
    }
}

save_state::runtime_state_enum! {
    /// Event that the execution unit enters in place of the next instruction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Event {
        /// The single step trap after an instruction that started with TF set.
        SingleStep = 0,
        /// A latched rising edge of NMI.
        Nmi = 1,
        /// INTR with IF set.
        InterruptRequest = 2,
    }
}

impl Event {
    /// Returns the microcode entry of the event, event ROM rows 5, 3 and 1.
    fn entry(self) -> u16 {
        match self {
            Event::SingleStep => SINGLE_STEP_ENTRY,
            Event::Nmi => NMI_ENTRY,
            Event::InterruptRequest => INTERRUPT_ACKNOWLEDGE_ENTRY,
        }
    }
}

save_state::runtime_state! {
    /// Inputs, latches and the boundary decision of the asynchronous events.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct EventState {
        /// INTR level of the current clock.
        interrupt_request: bool,
        /// NMI level of the current clock.
        nmi_level: bool,
        /// True from a rising NMI edge until the NMI entry. It holds one request, [PRM] p.9-3.
        nmi_latched: bool,
        /// True from the NMI entry until UNBLOCK_NMI of IRET or RESET, [PRM] p.9-3.
        nmi_blocked: bool,
        /// Interrupt flag at the start of the current clock. An STI or a POPF that sets IF thus
        /// takes INTR one instruction later (assumed).
        interrupt_enabled: bool,
        /// True when the current instruction started with TF set.
        single_step_armed: bool,
        /// True after the RNI of a load of SS. The boundary after the instruction takes no event.
        inhibited: bool,
        /// Event chosen at the RNI word of the current instruction.
        boundary_event: Option<Event>,
        /// True when the current instruction wrote IP.
        instruction_pointer_written: bool,
        /// True from RESET until the RNI of the reset routine. NMI and INTR are not recognized in
        /// that time, [HRM87] p.3-67 (assumed). The NMI edge detector tracks the level.
        pub reset_routine: bool,
        /// Halt state.
        pub halt: HaltState,
    }
}

impl Intel286 {
    /// Samples INTR and NMI and takes the interrupt flag of the start of the clock. A rising
    /// NMI edge between two samples sets the NMI latch, [HAR] p.5. The synchronizer delay of the
    /// inputs is assumed to be zero. The core latches an edge of one processor clock and has no
    /// synchronizer with the 4 CLK low and 4 CLK high of [HAR] p.5.
    pub(super) fn sample_event_inputs<H: Host>(&mut self, host: &mut H) {
        let events = &mut self.events;
        events.interrupt_request = host.interrupt_request();
        let nmi = host.nmi_active();
        events.nmi_latched |= nmi && !events.nmi_level && !events.reset_routine;
        events.nmi_level = nmi;
        events.interrupt_enabled = self.registers.flags & INTERRUPT_FLAG != 0;
    }

    /// Returns true while an unmasked NMI or an INTR with IF set waits. The single step trap
    /// does not count (assumed).
    pub(super) fn interrupt_request_pending(&self) -> bool {
        !self.events.reset_routine
            && (self.nmi_pending()
                || (self.events.interrupt_request && self.registers.flags & INTERRUPT_FLAG != 0))
    }

    /// Returns true while a string loop leaves for an event: a pending NMI or INTR, or the armed
    /// single step trap. Every iteration acknowledges pending interrupts, [PRM] p.B-93, and the
    /// trap is an internal interrupt, [PRM] p.9-14 (assumed).
    pub(super) fn string_event_pending(&self) -> bool {
        self.interrupt_request_pending() || self.events.single_step_armed
    }

    /// Returns true when the NMI edge detector takes a new edge without losing one: outside the
    /// reset routine and with the NMI latch free.
    pub(super) fn nmi_edge_accepted(&self) -> bool {
        !self.events.reset_routine && !self.events.nmi_latched
    }

    /// Returns true when the NMI state changes in the next clock or ends a halt: a latched NMI
    /// that is not masked, or a high NMI level that the next sample compares.
    pub(super) fn nmi_wake_latched(&self) -> bool {
        self.nmi_pending() || self.events.nmi_level
    }

    /// Returns true when INTR ends the halt state: after HLT with IF set, [HAR] p.36.
    pub(super) fn interrupt_request_wakes_halt(&self) -> bool {
        self.events.halt == HaltState::Halted && self.registers.flags & INTERRUPT_FLAG != 0
    }

    /// Returns true while a latched NMI is not masked.
    fn nmi_pending(&self) -> bool {
        self.events.nmi_latched && !self.events.nmi_blocked
    }

    /// Chooses the event of the next instruction boundary in the clock of the RNI word, two
    /// clocks before the boundary: single step, then NMI, then INTR, [PRM] p.9-9 Table 9-4.
    /// INTR counts with IF of the start of the clock, which gives the delay after STI, [HAR] p.5
    /// INTR. The clock of the decision follows the delay of the dynamic CROM, [P484] col. 30,
    /// l. 55-65. The first RNI ends the reset routine.
    pub(super) fn choose_boundary_event(&mut self) {
        self.events.reset_routine = false;
        let events = &self.events;
        self.events.boundary_event = if events.single_step_armed {
            Some(Event::SingleStep)
        } else if self.nmi_pending() {
            Some(Event::Nmi)
        } else if events.interrupt_request && events.interrupt_enabled {
            Some(Event::InterruptRequest)
        } else {
            None
        };
    }

    /// Takes the event chosen for this boundary. A load of SS in the finished instruction
    /// drops it, [PRM] p.8-73 and p.8-83.
    pub(super) fn take_boundary_event(&mut self) -> Option<Event> {
        self.events.boundary_event?;
        let event = self.events.boundary_event.take();
        if self.events.inhibited { None } else { event }
    }

    /// Returns the event that ends the halt state: NMI, or INTR with IF set after HLT, [HAR]
    /// p.36. The halt state checks the inputs in every clock (assumed).
    pub(super) fn halt_wake_event(&self) -> Option<Event> {
        let interrupt = self.events.interrupt_request && self.events.interrupt_enabled;
        match self.events.halt {
            HaltState::Running => None,
            _ if self.nmi_pending() => Some(Event::Nmi),
            HaltState::Halted if interrupt => Some(Event::InterruptRequest),
            HaltState::Halted | HaltState::ShutDown => None,
        }
    }

    /// Ends the NMI mask (UNBLOCK_NMI, CT 07 of IRET).
    pub(super) fn unblock_nmi(&mut self) {
        self.events.nmi_blocked = false;
    }

    /// Blocks the events at the end of the instruction when it loads SS. The gate on SS is
    /// assumed.
    pub(super) fn inhibit_events_after_stack_load(&mut self) {
        if self.current.segment_operand == SegmentRegister::Ss {
            self.events.inhibited = true;
        }
    }

    /// Records a write of IP. The event entry pushes the written IP.
    pub(super) fn record_instruction_pointer_write(&mut self) {
        self.events.instruction_pointer_written = true;
    }

    /// Starts the event state of a decoded instruction: TF arms the single step trap, [PRM]
    /// p.9-14, and the inhibit and the record of an IP write clear. Only a decoded instruction
    /// arms the trap (assumed).
    pub(super) fn begin_instruction_events(&mut self) {
        self.events.single_step_armed = self.registers.flags & TRAP_FLAG != 0;
        self.events.inhibited = false;
        self.events.instruction_pointer_written = false;
    }

    /// Records the halt or shutdown state of a halt cycle: A1 high for HLT, low for the
    /// shutdown, [HAR] p.36.
    pub(super) fn enter_halt_state(&mut self, address: u32) {
        self.events.halt = if address & HALT_ADDRESS_A1 != 0 {
            HaltState::Halted
        } else {
            HaltState::ShutDown
        };
    }

    /// Returns true while the execution unit halts after a halt or shutdown cycle.
    pub(super) fn halted(&self) -> bool {
        self.events.halt != HaltState::Running
    }

    /// Enters the microcode of an event like a new instruction at the IP of the next
    /// instruction, or at the IP that the finished instruction wrote. The event runs with an
    /// empty decoded instruction at that offset. The NMI entry masks NMI, the single step entry
    /// disarms the trap, and the violation count survives a shutdown, [PRM] p.9-10.
    pub(super) fn enter_event(&mut self, event: Event) {
        let restart = if self.events.instruction_pointer_written {
            self.registers.instruction_pointer
        } else {
            self.instruction_unit.next_instruction_offset()
        };
        match event {
            Event::SingleStep => self.events.single_step_armed = false,
            Event::Nmi => {
                self.events.nmi_latched = false;
                self.events.nmi_blocked = true;
            }
            Event::InterruptRequest => {}
        }
        let violations = self.violation_count;
        let leaving_shutdown = self.events.halt == HaltState::ShutDown;
        self.events.halt = HaltState::Running;
        self.events.inhibited = false;
        self.events.instruction_pointer_written = false;
        self.current = DecodedInstruction {
            offset: restart,
            ..DecodedInstruction::default()
        };
        self.registers.instruction_pointer = restart;
        self.begin_instruction(event.entry());
        if leaving_shutdown {
            self.violation_count = violations;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_step_wins_over_nmi_and_intr() {
        let mut cpu = Intel286::new();
        cpu.events.single_step_armed = true;
        cpu.events.nmi_latched = true;
        cpu.events.interrupt_request = true;
        cpu.events.interrupt_enabled = true;
        cpu.choose_boundary_event();
        assert_eq!(cpu.take_boundary_event(), Some(Event::SingleStep));
        cpu.events.single_step_armed = false;
        cpu.choose_boundary_event();
        assert_eq!(cpu.take_boundary_event(), Some(Event::Nmi));
    }

    #[test]
    fn intr_needs_the_interrupt_flag_of_the_clock_start() {
        let mut cpu = Intel286::new();
        cpu.events.interrupt_request = true;
        cpu.registers.flags |= INTERRUPT_FLAG;
        cpu.choose_boundary_event();
        assert_eq!(cpu.take_boundary_event(), None);
        assert!(cpu.interrupt_request_pending());
    }

    #[test]
    fn a_blocked_nmi_waits_until_unblock() {
        let mut cpu = Intel286::new();
        cpu.events.nmi_latched = true;
        cpu.events.nmi_blocked = true;
        assert!(!cpu.interrupt_request_pending());
        cpu.unblock_nmi();
        assert!(cpu.interrupt_request_pending());
    }

    #[test]
    fn an_inhibit_drops_the_boundary_event() {
        let mut cpu = Intel286::new();
        cpu.events.nmi_latched = true;
        cpu.current.segment_operand = SegmentRegister::Ss;
        cpu.inhibit_events_after_stack_load();
        cpu.choose_boundary_event();
        assert_eq!(cpu.take_boundary_event(), None);
    }

    #[test]
    fn shutdown_wakes_on_nmi_only() {
        let mut cpu = Intel286::new();
        cpu.enter_halt_state(0);
        cpu.events.interrupt_request = true;
        cpu.events.interrupt_enabled = true;
        assert_eq!(cpu.halt_wake_event(), None);
        cpu.enter_halt_state(2);
        assert_eq!(cpu.halt_wake_event(), Some(Event::InterruptRequest));
        cpu.events.nmi_latched = true;
        assert_eq!(cpu.halt_wake_event(), Some(Event::Nmi));
    }
}
