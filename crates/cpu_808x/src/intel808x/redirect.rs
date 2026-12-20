//! Restart of the instruction stream at a new address from outside the core.

use super::Intel808x;
use crate::{BusStatus, QueueReadState, TState};

impl Intel808x {
    /// Flushes the prefetch queue and restarts fetching at `segment:offset`.
    ///
    /// Between instructions a loaded first byte is dropped and a pending interrupt still starts.
    /// A halted CPU stays halted and continues at the new address after it wakes up. Inside an
    /// instruction the execution unit aborts the instruction or interrupt sequence and its bus
    /// cycle before T4. An aborted instruction or interrupt sequence leaves the registers with
    /// the values of that clock. A code fetch on the bus completes without entering the queue.
    /// An aborted interrupt sequence is lost together with the request it took, also when the
    /// interrupt controller has already acknowledged it.
    pub fn redirect(&mut self, segment: u16, offset: u16) {
        let halting = self.halting();
        self.halt_blocks_prefetch = halting;
        if !halting && !self.at_instruction_boundary() {
            self.abort_instruction();
        }
        if self.interrupt_entry == 0 && !halting {
            self.loader = 0;
        }
        self.next_instruction = false;
        self.set_sr(1, segment);
        self.set_pc(offset);
        self.queue.clear();
        self.queue_bytes = 0;
        self.dequeueing = false;
        self.queue_filled = false;
        self.prefetching = true;
        self.next_queue_status = QueueReadState::Flush;
        self.next_queue_byte = self.last_queue_byte;

        match self.bus_t_state {
            TState::T1 if self.bus_status == BusStatus::InstructionFetch => {
                self.io_index = self.pc();
                self.io_address = self.physical(1, self.pc());
                self.bus_word = self.is_8086() && (self.io_address & 1) == 0;
            }
            TState::T2 | TState::T3 | TState::TWait
                if self.bus_status == BusStatus::InstructionFetch =>
            {
                self.bus_status = BusStatus::MemoryRead;
            }
            TState::T4 if self.last_bus_status == BusStatus::InstructionFetch => {
                self.last_bus_status = BusStatus::MemoryRead;
            }
            _ => {}
        }
    }

    /// Returns the execution unit, the loader and every latch of the instruction in flight to
    /// the state between instructions. An execution unit bus cycle that has not reached T4 is
    /// cancelled. The FLAGS writes of the instruction take effect.
    fn abort_instruction(&mut self) {
        if self.bus_status != BusStatus::InstructionFetch && self.bus_status != BusStatus::Passive {
            if self.bus_t_state != TState::T4 {
                self.bus_t_state = TState::TIdle;
            }
            self.bus_status = BusStatus::Passive;
            self.bus_bridge.abandon_cycle();
        }
        self.bus_bridge.end_acknowledge_pair();
        self.finish_flags_writeback();
        self.finish_flag_control();
        let initial = Self::new(self.model);
        self.group = initial.group;
        self.alu = initial.alu;
        self.alu_input = initial.alu_input;
        self.carry_latch = initial.carry_latch;
        self.nx = initial.nx;
        self.f1 = initial.f1;
        self.repne = initial.repne;
        self.super_zero = initial.super_zero;
        self.counter = initial.counter;
        self.rni = initial.rni;
        self.in_instruction = initial.in_instruction;
        self.word_size = initial.word_size;
        self.m_is_m = initial.m_is_m;
        self.use_memory = initial.use_memory;
        self.skip_rni = initial.skip_rni;
        self.segment = initial.segment;
        self.segment_override = initial.segment_override;
        self.microcode_pointer = initial.microcode_pointer;
        self.microcode_return = initial.microcode_return;
        self.state = initial.state;
        self.execution_unit = initial.execution_unit;
        self.request = initial.request;
        self.io_requested = initial.io_requested;
        self.flushing = initial.flushing;
        self.lock = initial.lock;
        self.locking = initial.locking;
        self.read_prefix = initial.read_prefix;
        self.interrupt_lock = initial.interrupt_lock;
        self.boundary_checked = initial.boundary_checked;
        self.trap = initial.trap;
        self.boundary_interrupt_enabled = initial.boundary_interrupt_enabled;
        self.all_shadow = initial.all_shadow;
        self.inhibit_all = initial.inhibit_all;
        self.interrupt_entry = initial.interrupt_entry;
        self.pending = initial.pending;
    }
}

#[cfg(test)]
mod tests {
    use common::{Cpu as _, SegmentRegister};

    use crate::intel808x::test_support::*;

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
            assert!(inside > 50, "{model:?}: {inside} stops inside MUL");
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
