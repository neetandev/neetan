//! Register access of the `common::Cpu` interface.

use super::{Intel808x, microcode_generated::INTERRUPT_GROUP};
use crate::Register;

/// FLAGS bits that a write from outside the core can change.
const FLAGS_WRITABLE_MASK: u16 = 0x0FD5;
/// FLAGS bits that read as one.
const FLAGS_FIXED_BITS: u16 = 0xF002;

impl Intel808x {
    /// Returns the IP of the next instruction between instructions and in a halt state, the
    /// return address inside an interrupt sequence, else the IP of the executing instruction.
    fn architectural_ip(&self) -> u16 {
        let next_byte = self.pc().wrapping_sub(self.queue.len() as u16);
        if self.halting() {
            next_byte
        } else if self.at_instruction_boundary() {
            if self.loader == 1 && self.interrupt_entry == 0 {
                self.next_ip
            } else {
                next_byte
            }
        } else if self.group == INTERRUPT_GROUP {
            self.interrupt_return_ip
        } else {
            self.instruction_ip
        }
    }
}

impl common::Cpu for Intel808x {
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl common::Bus) -> u64 {
        self.run_on_bus(cycles_to_run, bus)
    }

    fn reset(&mut self) {
        Intel808x::reset(self);
    }

    fn halted(&self) -> bool {
        Intel808x::halted(self)
    }

    fn ax(&self) -> u16 {
        self.register(Register::Ax)
    }

    fn set_ax(&mut self, v: u16) {
        self.set_register(Register::Ax, v);
    }

    fn bx(&self) -> u16 {
        self.register(Register::Bx)
    }

    fn set_bx(&mut self, v: u16) {
        self.set_register(Register::Bx, v);
    }

    fn cx(&self) -> u16 {
        self.register(Register::Cx)
    }

    fn set_cx(&mut self, v: u16) {
        self.set_register(Register::Cx, v);
    }

    fn dx(&self) -> u16 {
        self.register(Register::Dx)
    }

    fn set_dx(&mut self, v: u16) {
        self.set_register(Register::Dx, v);
    }

    fn sp(&self) -> u16 {
        self.register(Register::Sp)
    }

    fn set_sp(&mut self, v: u16) {
        self.set_register(Register::Sp, v);
    }

    fn bp(&self) -> u16 {
        self.register(Register::Bp)
    }

    fn set_bp(&mut self, v: u16) {
        self.set_register(Register::Bp, v);
    }

    fn si(&self) -> u16 {
        self.register(Register::Si)
    }

    fn set_si(&mut self, v: u16) {
        self.set_register(Register::Si, v);
    }

    fn di(&self) -> u16 {
        self.register(Register::Di)
    }

    fn set_di(&mut self, v: u16) {
        self.set_register(Register::Di, v);
    }

    fn es(&self) -> u16 {
        self.register(Register::Es)
    }

    fn set_es(&mut self, v: u16) {
        self.set_register(Register::Es, v);
    }

    fn cs(&self) -> u16 {
        self.register(Register::Cs)
    }

    fn set_cs(&mut self, v: u16) {
        let ip = self.architectural_ip();
        self.redirect(v, ip);
    }

    fn ss(&self) -> u16 {
        self.register(Register::Ss)
    }

    fn set_ss(&mut self, v: u16) {
        self.set_register(Register::Ss, v);
    }

    fn ds(&self) -> u16 {
        self.register(Register::Ds)
    }

    fn set_ds(&mut self, v: u16) {
        self.set_register(Register::Ds, v);
    }

    fn ip(&self) -> u16 {
        self.architectural_ip()
    }

    fn set_ip(&mut self, v: u16) {
        self.redirect(self.register(Register::Cs), v);
    }

    fn flags(&self) -> u16 {
        self.register(Register::Flags)
    }

    fn set_flags(&mut self, v: u16) {
        self.set_register(
            Register::Flags,
            (v & FLAGS_WRITABLE_MASK) | FLAGS_FIXED_BITS,
        );
    }

    fn cpu_type(&self) -> common::CpuType {
        common::CpuType::I8086
    }

    fn load_segment_real_mode(&mut self, seg: common::SegmentRegister, selector: u16) {
        match seg {
            common::SegmentRegister::ES => self.set_register(Register::Es, selector),
            common::SegmentRegister::CS => common::Cpu::set_cs(self, selector),
            common::SegmentRegister::SS => self.set_register(Register::Ss, selector),
            common::SegmentRegister::DS => self.set_register(Register::Ds, selector),
        }
    }

    fn segment_base(&self, seg: common::SegmentRegister) -> u32 {
        let selector = match seg {
            common::SegmentRegister::ES => self.register(Register::Es),
            common::SegmentRegister::CS => self.register(Register::Cs),
            common::SegmentRegister::SS => self.register(Register::Ss),
            common::SegmentRegister::DS => self.register(Register::Ds),
        };
        u32::from(selector) << 4
    }
}

#[cfg(test)]
mod tests {
    use common::{Cpu as _, SegmentRegister};

    use crate::intel808x::test_support::*;

    #[test]
    fn register_access_follows_the_trait() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xEB, 0xFE]);
            common::Cpu::set_flags(&mut cpu, 0xFFFF);
            assert_eq!(cpu.flags(), 0xFFD7, "{model:?}");
            common::Cpu::set_flags(&mut cpu, 0);
            assert_eq!(cpu.flags(), 0xF002, "{model:?}");
            cpu.load_segment_real_mode(SegmentRegister::DS, 0x1234);
            cpu.load_segment_real_mode(SegmentRegister::ES, 0x2345);
            cpu.load_segment_real_mode(SegmentRegister::SS, 0x3456);
            assert_eq!(cpu.segment_base(SegmentRegister::DS), 0x12340);
            assert_eq!(cpu.segment_base(SegmentRegister::ES), 0x23450);
            assert_eq!(cpu.segment_base(SegmentRegister::SS), 0x34560);
            assert_eq!(cpu.segment_base(SegmentRegister::CS), 0x01000);
            cpu.set_bx(0x1122);
            cpu.set_cx(0x3344);
            cpu.set_dx(0x5566);
            cpu.set_bp(0x7788);
            cpu.set_si(0x99AA);
            cpu.set_di(0xBBCC);
            assert_eq!(
                [cpu.bx(), cpu.cx(), cpu.dx(), cpu.bp(), cpu.si(), cpu.di()],
                [0x1122, 0x3344, 0x5566, 0x7788, 0x99AA, 0xBBCC]
            );
            assert_eq!(cpu.cpu_type(), CPU_TYPE);
            cpu.run_for(10, &mut bus);
            common::Cpu::reset(&mut cpu);
            assert_eq!((cpu.cs(), cpu.ip()), (0xFFFF, 0), "{model:?}");
        }
    }

    #[test]
    fn reset_keeps_the_input_pin_levels() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xEB, 0xFE]);
            cpu.set_test_pin(false);
            cpu.set_nmi_line(true);
            common::Cpu::reset(&mut cpu);
            assert!(!cpu.test_pin, "{model:?}");
            assert!(cpu.nmi_line && !cpu.nmi_pending, "{model:?}");
            cpu.set_cs(CODE_SEGMENT);
            cpu.set_ip(0);
            cpu.run_for(100, &mut bus);
            assert_eq!(bus.interrupts.nmi_acknowledges, 0, "{model:?}");
            assert_eq!(cpu.cs(), CODE_SEGMENT, "{model:?}: no NMI from a held line");
        }
    }

    #[test]
    fn ip_inside_an_interrupt_sequence_is_the_return_address() {
        let program = [0xFB, 0x40, 0x40, 0x40, 0x40, 0xF4];
        for model in MODELS {
            let mut inside = 0;
            for stop_clock in 1..=120 {
                let (mut cpu, mut bus) = setup(model, &program);
                bus.set_vector(IRQ_VECTOR, RETURN_HANDLER_SEGMENT);
                bus.interrupts.raise(12, IRQ_VECTOR);
                cpu.run_for(stop_clock, &mut bus);
                if !interrupt_sequence_in_progress(&cpu)
                    || !bus.interrupts.acknowledge_cycles.is_empty()
                {
                    continue;
                }
                inside += 1;
                let context = format!("{model:?} clock {stop_clock}");
                let return_ip = cpu.ip();
                cpu.load_segment_real_mode(SegmentRegister::CS, cpu.cs());
                assert_eq!(cpu.ip(), return_ip, "{context}");
                run_to_halt(&mut cpu, &mut bus);
                assert_eq!(cpu.ax(), 4, "{context}: every INC AX runs once");
                assert_eq!((cpu.cs(), cpu.ip()), (CODE_SEGMENT, 6), "{context}");
            }
            assert!(
                inside > 0,
                "{model:?}: no stop inside the acknowledge sequence"
            );
        }
    }
}
