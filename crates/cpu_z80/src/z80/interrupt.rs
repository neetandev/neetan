use super::{Z80, Z80Model};

impl Z80 {
    pub(crate) fn check_interrupts(&mut self, bus: &mut impl common::Bus) {
        if self.pending_irq & crate::PENDING_NMI != 0 {
            self.service_nmi(bus);
        } else if self.pending_irq & crate::PENDING_IRQ != 0 && self.iff1 && self.ei == 0 {
            self.service_irq(bus);
        }
    }

    /// Takes an NMI in 11 clocks: an opcode fetch at PC whose data is ignored, one internal
    /// clock and the push of PC.
    fn service_nmi(&mut self, bus: &mut impl common::Bus) {
        self.halted = false;
        self.iff1 = false;
        self.begin_access(bus, 1);
        bus.fetch_opcode_byte(u32::from(self.pc));
        bus.acknowledge_nmi();
        self.increment_r();
        self.finish_access(bus, 3);
        self.clk(1);
        let return_pc = self.pc;
        self.push(bus, return_pc);
        self.pc = 0x0066;
        self.wz = self.pc;
        self.q = 0;
        self.pending_irq &= !crate::PENDING_NMI;
    }

    /// Takes an IRQ. IM1 and IM0 RST take 13 clocks, IM2 takes 19. In IM0 every opcode byte
    /// of the response instruction comes from an acknowledge cycle, its operand bytes are
    /// read at the interrupted PC, and PC only changes when the instruction loads it.
    fn service_irq(&mut self, bus: &mut impl common::Bus) {
        self.halted = false;
        self.iff1 = false;
        self.iff2 = false;
        if self.model == Z80Model::Nmos && self.p != 0 {
            self.flags.set_parity_overflow(false);
        }
        let vector = self.acknowledge_interrupt(bus);
        match self.im & 3 {
            2 => {
                self.clk(1);
                let return_pc = self.pc;
                self.push(bus, return_pc);
                let table = (u16::from(self.i) << 8) | u16::from(vector);
                let low = self.read_byte(bus, table);
                let high = self.read_byte(bus, table.wrapping_add(1));
                self.pc = u16::from(low) | (u16::from(high) << 8);
                self.wz = self.pc;
                self.q = 0;
            }
            1 => {
                self.clk(1);
                let return_pc = self.pc;
                self.push(bus, return_pc);
                self.pc = 0x0038;
                self.wz = self.pc;
                self.q = 0;
            }
            _ => {
                self.set_q_latch(false);
                self.interrupt_mode_0_response = true;
                self.execute_opcode(vector, bus);
                self.interrupt_mode_0_response = false;
                self.finish_q();
            }
        }
        self.pending_irq &= !crate::PENDING_IRQ;
    }
}
