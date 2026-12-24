//! Tests of the interrupt, trap, HALT and LOCK behavior at the pins.

#[path = "common/pin_host.rs"]
mod pin_host;

use cpu_vx0::{BusStatus, NecVx0, NecVx0Model, QueueReadState, Register, TState};
use pin_host::{DATA, PROGRAM, PinHost, STACK, run, run_until, setup};

/// Models under test.
const MODELS: [NecVx0Model; 2] = [NecVx0Model::V20, NecVx0Model::V30];
/// FLAGS with all status and control flags clear.
const FLAGS: u16 = 0xF002;
/// Trap flag.
const TF: u16 = 0x0100;
/// Interrupt enable flag.
const IF: u16 = 0x0200;
/// Zero flag.
const ZF: u16 = 0x0040;

/// Runs until the next entry of the handler at 1000:0200.
fn run_to_handler(cpu: &mut NecVx0, host: &mut PinHost) {
    let mut outside = false;
    let reached = run_until(cpu, host, 1000, |cpu, _, _| {
        let entry = cpu.instruction_boundary()
            && cpu.register(Register::Cs) == 0x1000
            && cpu.next_instruction_pointer() == 0x200;
        outside |= !entry;
        outside && entry
    });
    assert!(reached, "{:?}: the handler starts", cpu.model());
}

#[test]
fn interrupt_at_every_clock_keeps_the_result_of_a_scan() {
    for model in MODELS {
        for clock in 1..250 {
            // REPNE SCASB; HLT; HLT
            let (mut cpu, mut host) = setup(model, FLAGS | IF, &[0xF2, 0xAE, 0xF4, 0xF4]);
            host.set_vector(0x20, 0x1000, 0x200);
            host.put(PROGRAM + 0x200, &[0xCF]);
            host.put(DATA, &[1, 1, 1, 1, 1, 0]);
            cpu.set_register(Register::Cx, 0x20);
            run(&mut cpu, &mut host, clock);
            host.interrupt = true;
            run(&mut cpu, &mut host, 1000);
            let context = format!("{model:?} clock {clock}");
            assert!(cpu.halted(), "{context}");
            assert_eq!(cpu.register(Register::Di), 6, "{context}");
            assert_eq!(cpu.register(Register::Cx), 0x1A, "{context}");
            assert_eq!(host.acknowledges, 2, "{context}");
        }
    }
}

#[test]
fn interrupt_during_a_compare_restarts_only_an_unfinished_repeat() {
    for model in MODELS {
        for prefix in [0xF3, 0xF2] {
            for continues in [false, true] {
                let context = format!("{model:?} prefix {prefix:02X} continues {continues}");
                // REPE or REPNE CMPSB; HLT
                let (mut cpu, mut host) = setup(model, FLAGS | IF, &[prefix, 0xA6, 0xF4]);
                cpu.set_register(Register::Cx, 3);
                cpu.set_register(Register::Si, 0x100);
                cpu.set_register(Register::Di, 0x200);
                host.put(DATA + 0x100, &[0x33; 3]);
                let equal = (prefix == 0xF3) == continues;
                let first = if equal { 0x33 } else { 0x44 };
                let other = if prefix == 0xF3 { 0x33 } else { 0x44 };
                host.put(DATA + 0x200, &[first, other, other]);
                host.set_vector(0x20, 0x1000, 0x200);
                host.put(PROGRAM + 0x200, &[0xCF]);
                assert!(run_until(&mut cpu, &mut host, 100, |_, host, snapshot| {
                    host.interrupt = snapshot.ale && snapshot.status == BusStatus::MemoryRead;
                    host.interrupt
                }));
                run_to_handler(&mut cpu, &mut host);
                assert_eq!(cpu.register(Register::Cx), 2, "{context}");
                let return_offset = if continues { 0 } else { 2 };
                assert_eq!(host.stack_word(0xFFA), return_offset, "{context}");

                run(&mut cpu, &mut host, 500);
                let compared = if continues { 3 } else { 1 };
                assert!(cpu.halted(), "{context}");
                assert_eq!(cpu.register(Register::Cx), 3 - compared, "{context}");
                assert_eq!(cpu.register(Register::Si), 0x100 + compared, "{context}");
                assert_eq!(cpu.register(Register::Di), 0x200 + compared, "{context}");
                assert_eq!(cpu.register(Register::Flags) & ZF != 0, equal, "{context}");
            }
        }
    }
}

#[test]
fn trap_follows_every_iteration_of_a_repeat() {
    for model in MODELS {
        // REP STOSB; REPE SCASB; HLT
        let (mut cpu, mut host) = setup(model, FLAGS | TF, &[0xF3, 0xAA, 0xF3, 0xAE, 0xF4]);
        cpu.set_register(Register::Ax, 0x5A);
        cpu.set_register(Register::Cx, 3);
        host.set_vector(1, 0x1000, 0x200);
        host.put(PROGRAM + 0x200, &[0xCF]);
        for iteration in 1..=3 {
            run_to_handler(&mut cpu, &mut host);
            assert_eq!(cpu.register(Register::Cx), 3 - iteration, "{model:?}");
            assert_eq!(cpu.register(Register::Di), iteration, "{model:?}");
            let return_offset = if iteration == 3 { 2 } else { 0 };
            assert_eq!(host.stack_word(0xFFA), return_offset, "{model:?}");
        }
        cpu.set_register(Register::Cx, 3);
        run_to_handler(&mut cpu, &mut host);
        assert_eq!(cpu.register(Register::Cx), 2, "{model:?}");
        assert_eq!(cpu.register(Register::Di), 4, "{model:?}");
        assert_eq!(host.stack_word(0xFFA), 4, "{model:?}");
    }
}

#[test]
fn trap_restarts_a_busy_wait_and_follows_a_completed_wait() {
    for model in MODELS {
        for busy in [false, true] {
            // WAIT; HLT
            let (mut cpu, mut host) = setup(model, FLAGS | TF, &[0x9B, 0xF4]);
            host.set_vector(1, 0x1000, 0x200);
            cpu.set_busy_pin(busy);
            run_to_handler(&mut cpu, &mut host);
            let return_offset = u16::from(!busy);
            assert_eq!(host.stack_word(0xFFA), return_offset, "{model:?} {busy}");
        }
    }
}

#[test]
fn trap_follows_the_entry_of_an_external_interrupt() {
    for model in MODELS {
        for nmi in [false, true] {
            let (mut cpu, mut host) = setup(model, FLAGS | TF | IF, &[0x90; 8]);
            host.set_vector(1, 0x1000, 0x200);
            host.set_vector(if nmi { 2 } else { 0x20 }, 0x2000, 0x123);
            // INC BX; HLT
            host.put(DATA + 0x123, &[0x43, 0xF4]);
            cpu.set_nmi_line(nmi);
            host.interrupt = !nmi;
            run_to_handler(&mut cpu, &mut host);
            let context = format!("{model:?} nmi {nmi}");
            assert_eq!(cpu.register(Register::Sp), 0xFF4, "{context}");
            assert_eq!(host.stack_word(0xFF4), 0x123, "{context}");
            assert_eq!(host.stack_word(0xFF6), 0x2000, "{context}");
            assert_eq!(cpu.register(Register::Bx), 0, "{context}");
        }
    }
}

#[test]
fn nmi_wins_against_the_trap_up_to_the_first_byte_of_a_nop() {
    for model in MODELS {
        for delay in [0, 1] {
            let (mut cpu, mut host) = setup(model, FLAGS | TF, &[0x90, 0x90]);
            host.set_vector(1, 0x2000, 0x100);
            host.set_vector(2, 0x2000, 0x200);
            host.put(DATA + 0x100, &[0xF4]);
            host.put(DATA + 0x200, &[0xF4]);
            assert!(run_until(&mut cpu, &mut host, 100, |cpu, _, _| {
                cpu.queue_status() == QueueReadState::FirstByte
            }));
            run(&mut cpu, &mut host, delay);
            cpu.set_nmi_line(true);
            run(&mut cpu, &mut host, 500);
            let context = format!("{model:?} delay {delay}");
            assert!(cpu.halted(), "{context}");
            assert_eq!(cpu.register(Register::Sp), 0xFF4, "{context}");
            let first_handler = if delay == 0 { 0x200 } else { 0x100 };
            assert_eq!(host.stack_word(0xFF4), first_handler, "{context}");
        }
    }
}

#[test]
fn lock_prefix_holds_the_pin_through_a_jump() {
    for model in MODELS {
        // LOCK CS: JMP SHORT +2; INT3; INT3; INC AX; HLT
        let program = [0xF0, 0x2E, 0xEB, 0x02, 0xCC, 0xCC, 0x40, 0xF4];
        let (mut cpu, mut host) = setup(model, FLAGS, &program);
        let mut prefix = false;
        let mut target = false;
        for clock in 0..100 {
            let snapshot = cpu.clock_with_cycles(&mut host);
            let first = cpu.queue_status() == QueueReadState::FirstByte;
            target |= first && cpu.queue_byte() == 0x40;
            let expected = prefix && !target;
            assert_eq!(snapshot.lock, expected, "{model:?} clock {clock}");
            assert_eq!(host.locked, expected, "{model:?} clock {clock}");
            prefix |= first && cpu.queue_byte() == 0xF0;
        }
        assert!(prefix && target, "{model:?}");
    }
}

#[test]
fn halt_announces_itself_once_after_the_last_fetch() {
    for model in MODELS {
        // HLT; INC AX; HLT
        let (mut cpu, mut host) = setup(model, FLAGS, &[0xF4, 0x40, 0xF4]);
        let mut decode = 0;
        let mut fetch = 0;
        let mut halt = None;
        for clock in 0..40u32 {
            let pins = cpu.clock_with_cycles(&mut host);
            let context = format!("{model:?} clock {clock}");
            if cpu.queue_status() == QueueReadState::FirstByte {
                decode = clock;
            }
            if pins.ale && pins.status == BusStatus::InstructionFetch {
                fetch = clock;
            }
            if pins.status == BusStatus::Halt {
                assert_eq!(halt, None, "{context}");
                assert_eq!(clock, (decode + 2).max(fetch + 5), "{context}");
                assert!(pins.ale && pins.t_state == TState::T1, "{context}");
                assert_eq!(pins.bhe, model == NecVx0Model::V30, "{context}");
                halt = Some(clock);
                host.ready = false;
            }
            if let Some(halt) = halt {
                assert_eq!((pins.memory, pins.io), (0, 0), "{context}");
                assert!(!pins.data_valid, "{context}");
                let state = match clock - halt {
                    0 => TState::T1,
                    1 => TState::T2,
                    2 => TState::T3,
                    3 => TState::T4,
                    _ => TState::TIdle,
                };
                assert_eq!(pins.t_state, state, "{context}");
            }
        }
        assert!(halt.is_some() && cpu.halted(), "{model:?}");

        host.ready = true;
        host.interrupt = true;
        run(&mut cpu, &mut host, 1);
        host.interrupt = false;
        run(&mut cpu, &mut host, 60);
        assert_eq!(host.acknowledges, 0, "{model:?}");
        assert_eq!(cpu.register(Register::Ax), 1, "{model:?}");
        assert!(cpu.halted(), "{model:?}");
        assert_eq!(cpu.instruction_count(), 3, "{model:?}");
    }
}

#[test]
fn halted_v30_wakes_up_with_the_measured_bus_cycles() {
    for (interrupt, nmi, entry) in [(true, false, 8), (false, true, 13), (true, true, 12)] {
        let (mut cpu, mut host) = setup(NecVx0Model::V30, FLAGS | IF, &[0xF4]);
        run(&mut cpu, &mut host, 40);
        assert!(cpu.halted());
        host.interrupt = interrupt;
        cpu.set_nmi_line(nmi);
        for clock in 1..=entry {
            let pins = cpu.clock_with_cycles(&mut host);
            let context = format!("INTR {interrupt} NMI {nmi} clock {clock}");
            assert_eq!(
                pins.ale,
                (interrupt && clock == 4) || clock == entry,
                "{context}"
            );
            if pins.ale {
                let expected = match (clock, nmi) {
                    (4, _) => BusStatus::InstructionFetch,
                    (_, true) => BusStatus::MemoryRead,
                    (_, false) => BusStatus::InterruptAcknowledge,
                };
                assert_eq!(pins.status, expected, "{context}");
            }
        }
    }
}

#[test]
fn halt_keeps_both_lanes_of_a_split_write_on_the_v30() {
    // NEG WORD [0001h]; HLT; NOP
    let program = [0xF7, 0x1E, 0x01, 0x00, 0xF4, 0x90];
    let (mut cpu, mut host) = setup(NecVx0Model::V30, FLAGS, &program);
    cpu.set_prefetch_queue(&program);
    host.put(DATA + 1, &[0x34, 0x12]);
    let mut address = None;
    assert!(run_until(&mut cpu, &mut host, 100, |_, _, pins| {
        address = Some(pins.address & 0xFFFF);
        pins.status == BusStatus::Halt
    }));
    assert_eq!(address, Some(0xCCED));
}

#[test]
fn interrupted_repeat_fetches_its_prefix_after_the_acknowledge_on_the_v20() {
    for (model, acknowledges) in [(NecVx0Model::V20, 2), (NecVx0Model::V30, 0)] {
        // REPNE MOVSB; HLT
        let (mut cpu, mut host) = setup(model, FLAGS | IF, &[0xF2, 0xA4, 0xF4]);
        cpu.set_register(Register::Cx, 3);
        cpu.set_register(Register::Si, 0x10);
        cpu.set_register(Register::Di, 0x20);
        let mut acknowledges_at_fetch = None;
        assert!(run_until(&mut cpu, &mut host, 100, |_, host, pins| {
            if pins.ale && pins.status == BusStatus::MemoryRead && host.acknowledges == 0 {
                host.interrupt = true;
            }
            if pins.ale
                && pins.status == BusStatus::InstructionFetch
                && pins.address as usize == PROGRAM
                && (host.interrupt || host.acknowledges != 0)
            {
                acknowledges_at_fetch.get_or_insert(host.acknowledges);
            }
            acknowledges_at_fetch.is_some() && host.acknowledges == 2
        }));
        assert_eq!(acknowledges_at_fetch, Some(acknowledges), "{model:?}");
    }
}

#[test]
fn nested_enter_pushes_the_new_frame_pointer() {
    for model in MODELS {
        // ENTER 10h,2; NOP
        let program = [0xC8, 0x10, 0x00, 0x02, 0x90, 0xF4];
        let (mut cpu, mut host) = setup(model, FLAGS, &program);
        cpu.set_prefetch_queue(&program[..4]);
        cpu.set_register(Register::Bp, 0x1100);
        host.put(STACK + 0x10FE, &[0x3C, 0x5A]);
        run(&mut cpu, &mut host, 300);
        assert!(cpu.halted(), "{model:?}");
        assert_eq!(cpu.register(Register::Sp), 0x0FEA, "{model:?}");
        assert_eq!(cpu.register(Register::Bp), 0x0FFE, "{model:?}");
        let words = [0xFFA, 0xFFC, 0xFFE].map(|pointer| host.stack_word(pointer));
        assert_eq!(words, [0x0FFE, 0x5A3C, 0x1100], "{model:?}");
    }
}
