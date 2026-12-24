//! Restart of the instruction stream at a new address from outside the core.

use super::{CS, EVENT_EXPIRY_CLOCKS, FlushWait, IP, NecVx0};
use crate::TState;

impl NecVx0 {
    /// Flushes the prefetch queue and restarts fetching at `segment:offset`.
    ///
    /// Between instructions a pending interrupt still starts. The CPU selects it again from the
    /// interrupt inputs and the flags at the new address. A halted CPU stays halted and
    /// continues at the new address after it wakes up. Inside an instruction the execution unit
    /// aborts the instruction or interrupt sequence and its bus cycle. An aborted instruction or
    /// interrupt sequence leaves the registers with the values of that clock. A code fetch on
    /// the bus completes without entering the queue.
    /// An aborted interrupt sequence is lost together with the request it took, also when the
    /// interrupt controller has already acknowledged it.
    pub fn redirect(&mut self, segment: u16, offset: u16) {
        if self.instruction_started {
            self.abort_instruction();
        }
        self.registers[CS] = segment;
        self.cs_clock = self.clocks.wrapping_sub(EVENT_EXPIRY_CLOCKS);
        self.registers[IP] = offset;
        self.boundary_interrupt = None;
        self.flush_wait = FlushWait::None;
        self.flush_overlaps_interrupt = false;
        self.suspend_after_flush = false;
        self.complete_prefetch_flush(offset, false, false);
        self.halt_fetch_clocks = 0;
        if !self.halted {
            self.halt_bus_earliest = None;
        }
        self.prefetch_suspended = self.halted;
        self.next_queue_status = 2;
    }

    /// Returns the loader, the execution unit and every latch of the instruction in flight to
    /// the state between instructions and cancels the execution unit bus cycle in flight.
    fn abort_instruction(&mut self) {
        self.clear_instruction_state();
        self.finish_flags_writeback();
        self.interrupt_entry = false;
        self.request_pending = false;
        self.request_queued = false;
        self.request_write_accepted = false;
        self.prefix_lock_held = false;
        self.interrupt_lock = false;
        self.micro_branch_delay = false;
        self.alu_repeat_delay = false;
        self.group_decode_delay = false;
        if self.t_state != TState::TIdle && !self.bus_prefetch {
            self.t_state = TState::TIdle;
            self.bus_write = false;
            self.bus_io = false;
            self.bus_inta = false;
            self.bus_bridge.abandon_cycle();
        }
        self.bus_bridge.end_acknowledge_pair();
        let initial = Self::with_mode(self.model, self.single_instruction);
        self.adjust_kind = initial.adjust_kind;
        self.adjust_carry = initial.adjust_carry;
        self.adjust_auxiliary = initial.adjust_auxiliary;
        self.alu_zero = initial.alu_zero;
        self.division_negative = initial.division_negative;
        self.division_high = initial.division_high;
        self.alu_flags = initial.alu_flags;
        self.alu_flag_mask = initial.alu_flag_mask;
        self.alu_old_tmp_b = initial.alu_old_tmp_b;
        self.absolute_negative = initial.absolute_negative;
        self.positive_or_nonzero = initial.positive_or_nonzero;
        self.waiting_queue_bytes = initial.waiting_queue_bytes;
        self.k = initial.k;
        self.request_delay = initial.request_delay;
        self.request_reserve_delay = initial.request_reserve_delay;
        self.active_request = initial.active_request;
        self.queued_request = initial.queued_request;
        self.queued_request_delay = initial.queued_request_delay;
        self.queued_write_data = initial.queued_write_data;
        self.queued_write_data_ready = initial.queued_write_data_ready;
        self.queued_forward_read = initial.queued_forward_read;
        self.displacement_bytes = initial.displacement_bytes;
        self.displacement_read = initial.displacement_read;
        self.ea_delay = initial.ea_delay;
        self.ea_reserved_clocks = initial.ea_reserved_clocks;
        self.displacement_stalled = initial.displacement_stalled;
        self.displacement = initial.displacement;
        self.effective_address = initial.effective_address;
        self.write_waited = initial.write_waited;
        self.write_lookahead = initial.write_lookahead;
        self.request_bytes_completed = initial.request_bytes_completed;
        self.request_read_data = initial.request_read_data;
        self.write_data = initial.write_data;
        self.flush_from_operand = initial.flush_from_operand;
        self.flush_from_alu = initial.flush_from_alu;
        self.flush_delay = initial.flush_delay;
        self.flush_ip = initial.flush_ip;
        self.segment_shadow = initial.segment_shadow;
        self.boundary_trap_flag = initial.boundary_trap_flag;
        self.boundary_irq_enabled = initial.boundary_irq_enabled;
        self.boundary_sample_clock = initial.boundary_sample_clock;
        self.trap_pending = initial.trap_pending;
        self.instruction_trap = initial.instruction_trap;
    }
}

#[cfg(test)]
mod tests {
    use common::{Cpu as _, SegmentRegister};

    use crate::necvx0::test_support::*;

    #[test]
    fn redirect_around_a_halt_exit_restarts_prefetching() {
        for model in MODELS {
            for trap in [false, true] {
                let mut redirects = 0;
                for clock in 1..120 {
                    let (mut cpu, mut bus) = setup(model, &[0xF4]);
                    bus.set_vector(1, HANDLER_SEGMENT);
                    let flags = cpu.flags();
                    if trap {
                        cpu.set_flags(flags | 0x0100);
                    } else {
                        bus.interrupts.nmi_at = Some(12);
                    }
                    cpu.run_for(clock, &mut bus);
                    if cpu.halted() {
                        continue;
                    }
                    redirects += 1;
                    bus.interrupts.nmi_at = None;
                    cpu.set_flags(flags);
                    cpu.load_segment_real_mode(SegmentRegister::CS, TARGET_SEGMENT);
                    cpu.set_ip(0);
                    run_to_halt(&mut cpu, &mut bus);
                    let context = format!("{model:?} trap {trap} clock {clock}");
                    assert_eq!(bus.memory[MARKER], 0xA5, "{context}");
                    assert_eq!(
                        (cpu.cs(), cpu.ip()),
                        (TARGET_SEGMENT, TARGET_END),
                        "{context}"
                    );
                }
                assert!(redirects != 0, "{model:?} trap {trap}");
            }
        }
    }

    #[test]
    fn redirect_at_a_yield_stop_works_in_every_bus_state() {
        let mut program = Vec::new();
        for _ in 0..60 {
            program.extend_from_slice(&[0x43, 0xF7, 0xE1, 0x43, 0x43, 0x90]);
        }
        program.push(0xF4);
        for model in MODELS {
            let mut states = Vec::new();
            let mut latch_states = Vec::new();
            for fetch_waits in 0..=3 {
                for alignment in 0..=1u16 {
                    for latch_clock in 1..=150 {
                        let (mut cpu, mut bus) = setup(model, &[]);
                        let start = 0x300 + alignment * 0x101;
                        bus.put(
                            (usize::from(CODE_SEGMENT) << 4) + usize::from(start),
                            &program,
                        );
                        bus.waits.fetch = fetch_waits;
                        cpu.set_ip(start);
                        cpu.run_for(latch_clock, &mut bus);
                        if !latch_states.contains(&bus_state(&cpu)) {
                            latch_states.push(bus_state(&cpu));
                        }
                        cpu.bus_bridge.latch_yield();
                        cpu.run_for(LONG_RUN, &mut bus);
                        let context = format!(
                            "{model:?} waits {fetch_waits} alignment {alignment} clock {latch_clock}"
                        );
                        assert!(!instruction_in_progress(&cpu), "{context}");
                        if !states.contains(&bus_state(&cpu)) {
                            states.push(bus_state(&cpu));
                        }
                        let counter = cpu.bx();
                        cpu.load_segment_real_mode(SegmentRegister::CS, TARGET_SEGMENT);
                        cpu.set_ip(0);
                        run_to_halt(&mut cpu, &mut bus);
                        assert_eq!(cpu.bx(), counter, "{context}");
                        assert_eq!(cpu.ax(), 0x1234, "{context}");
                        assert_eq!(bus.memory[MARKER], 0xA5, "{context}");
                        assert_eq!(
                            (cpu.cs(), cpu.ip()),
                            (TARGET_SEGMENT, TARGET_END),
                            "{context}"
                        );
                    }
                }
            }
            for state in STOP_STATES {
                assert!(
                    latch_states.contains(&state),
                    "{model:?}: no latch in {state:?}"
                );
                assert!(states.contains(&state), "{model:?}: no stop in {state:?}");
            }
        }
    }

    #[test]
    fn redirect_inside_an_instruction_restarts_at_the_new_address() {
        let program = [
            0xFB, 0xB8, 0xFF, 0xFF, 0xBB, 0xFF, 0xFF, 0xF7, 0xE3, 0xF7, 0xE3, 0xB9, 0x20, 0x00,
            0xBF, 0x00, 0x08, 0xF3, 0xAB, 0xEB, 0xFE,
        ];
        for model in MODELS {
            let mut inside = 0;
            for stop_clock in 1..=600 {
                let (mut cpu, mut bus) = setup(model, &program);
                bus.set_vector(IRQ_VECTOR, RETURN_HANDLER_SEGMENT);
                bus.interrupts.raise(150, IRQ_VECTOR);
                cpu.run_for(stop_clock, &mut bus);
                inside += u32::from(instruction_in_progress(&cpu));
                cpu.load_segment_real_mode(SegmentRegister::CS, TARGET_SEGMENT);
                cpu.set_ip(0);
                let context = format!("{model:?} clock {stop_clock}");
                run_to_halt(&mut cpu, &mut bus);
                assert_eq!(cpu.ax(), 0x1234, "{context}");
                assert_eq!(bus.memory[MARKER], 0xA5, "{context}");
                assert_eq!(
                    (cpu.cs(), cpu.ip()),
                    (TARGET_SEGMENT, TARGET_END),
                    "{context}"
                );
                bus.interrupts.raise(bus.cycle, SECOND_IRQ_VECTOR);
                run_to_halt(&mut cpu, &mut bus);
                assert_eq!(cpu.ax(), 0x5678, "{context}");
                assert_eq!(cpu.cs(), SECOND_HANDLER_SEGMENT, "{context}");
            }
            assert!(
                inside > 300,
                "{model:?}: {inside} stops inside an instruction"
            );
        }
    }

    #[test]
    fn abort_drops_the_interrupt_shadow_of_mov_ss() {
        let program = [0xFB, 0xB8, 0x00, 0x20, 0x8E, 0xD0, 0x90, 0x90, 0xF4];
        for model in MODELS {
            let mut inside = 0;
            for stop_clock in 1..=60 {
                let (mut cpu, mut bus) = setup(model, &program);
                cpu.run_for(stop_clock, &mut bus);
                if opcode_in_progress(&cpu) != Some(0x8E) {
                    continue;
                }
                inside += 1;
                bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
                cpu.load_segment_real_mode(SegmentRegister::CS, INCREMENT_TARGET_SEGMENT);
                cpu.set_ip(0);
                run_to_halt(&mut cpu, &mut bus);
                let context = format!("{model:?} clock {stop_clock}");
                assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{context}");
                assert_eq!(
                    stack_top(&cpu, &bus),
                    0,
                    "{context}: interrupt before the target"
                );
            }
            assert!(inside > 0, "{model:?}: no stop inside MOV SS");
        }
    }

    #[test]
    fn abort_drops_the_trap_of_the_aborted_instruction() {
        for model in MODELS {
            let mut inside = 0;
            for stop_clock in 1..=150 {
                let (mut cpu, mut bus) = setup(model, &[0xF7, 0xE3, 0xF4]);
                common::Cpu::set_flags(&mut cpu, 0x0100);
                cpu.run_for(stop_clock, &mut bus);
                if opcode_in_progress(&cpu) != Some(0xF7) {
                    continue;
                }
                inside += 1;
                cpu.load_segment_real_mode(SegmentRegister::CS, INCREMENT_TARGET_SEGMENT);
                cpu.set_ip(0);
                run_to_halt(&mut cpu, &mut bus);
                let context = format!("{model:?} clock {stop_clock}");
                assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{context}");
                assert_eq!(
                    stack_top(&cpu, &bus),
                    1,
                    "{context}: trap after the first INC"
                );
            }
            assert!(inside > 10, "{model:?}: {inside} stops inside MUL");
        }
    }

    #[test]
    fn abort_drops_the_adjust_latches() {
        for model in MODELS {
            let mut inside = 0;
            for stop_clock in 1..=60 {
                let (mut cpu, mut bus) = setup(model, &[0xB0, 0x9A, 0x27, 0xF4]);
                cpu.run_for(stop_clock, &mut bus);
                if opcode_in_progress(&cpu) != Some(0x27) {
                    continue;
                }
                inside += 1;
                cpu.load_segment_real_mode(SegmentRegister::CS, ADD_TARGET_SEGMENT);
                cpu.set_ip(0);
                run_to_halt(&mut cpu, &mut bus);
                let context = format!("{model:?} clock {stop_clock}");
                assert_eq!(cpu.cs(), ADD_TARGET_SEGMENT, "{context}");
                assert_eq!(cpu.flags() & CARRY_FLAGS, 0, "{context}");
            }
            assert!(inside > 0, "{model:?}: no stop inside DAA");
        }
    }
}
