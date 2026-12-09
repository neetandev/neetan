//! ALU of the execution unit and the internal flag latches.

use super::{AluInput, AluOp, GROUP_INC_DEC, Intel808x};

/// Parity flag value (0 or 4) of every byte.
const PARITY_TABLE: [u16; 256] = [
    4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0,
    0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4,
    0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4,
    4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0,
    0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4,
    4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0,
    4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0,
    0, 4, 4, 0, 4, 0, 0, 4, 4, 0, 0, 4, 0, 4, 4, 0, 4, 0, 0, 4, 0, 4, 4, 0, 0, 4, 4, 0, 4, 0, 0, 4,
];

/// Returns bit 0 of `value`.
const fn low_bit(value: u32) -> bool {
    (value & 1) != 0
}

impl Intel808x {
    /// Sets the internal ALU carry.
    pub(super) fn set_internal_carry(&mut self, value: bool) {
        self.carry = value;
    }

    /// Runs the ALU operation and input selected by the microcode.
    pub(super) fn do_alu(&mut self) -> u16 {
        self.calculate_alu(self.alu, self.alu_input)
    }

    /// Runs an ALU operation that the generator resolved statically.
    #[inline(always)]
    pub(super) fn do_alu_fixed(&mut self, operation: AluOp, input: AluInput) -> u16 {
        debug_assert!(
            self.alu == operation && self.alu_input == input,
            "invalid static ALU specialization"
        );
        self.calculate_alu(operation, input)
    }

    /// Returns the internal ALU carry, independent of FLAGS.CF.
    pub(super) fn get_alu_cf(&self) -> bool {
        self.carry
    }

    /// Returns the carry flag of FLAGS.
    pub(super) fn cf(&self) -> bool {
        (self.flags() & 1) != 0
    }

    /// Returns the parity flag of FLAGS.
    pub(super) fn pf(&self) -> bool {
        (self.flags() & 4) != 0
    }

    /// Returns the auxiliary carry flag of FLAGS.
    pub(super) fn af(&self) -> bool {
        (self.flags() & 0x10) != 0
    }

    /// Returns the zero flag of FLAGS.
    pub(super) fn zf(&self) -> bool {
        (self.flags() & 0x40) != 0
    }

    /// Returns the sign flag of FLAGS.
    pub(super) fn sf(&self) -> bool {
        (self.flags() & 0x80) != 0
    }

    /// Returns the overflow flag of FLAGS.
    pub(super) fn of(&self) -> bool {
        (self.flags() & 0x800) != 0
    }

    /// Returns the direction flag of FLAGS.
    pub(super) fn df(&self) -> bool {
        (self.flags() & 0x400) != 0
    }

    /// Sets the internal carry when the carry latch is open and the instruction is no INC/DEC.
    fn set_alu_cf(&mut self, value: bool) {
        if self.carry_latch && (self.group & GROUP_INC_DEC) == 0 {
            self.carry = value;
        }
    }

    /// Loads the internal flag latches from FLAGS.
    pub(super) fn read_flags(&mut self) {
        self.carry = self.cf();
        self.overflow = self.of();
        self.parity = if self.pf() { 0x04 } else { 0 };
        self.sign = self.sf();
        self.zero = self.zf();
        self.auxiliary = self.af();
    }

    /// Writes the internal flag latches to FLAGS.
    pub(super) fn update_flags(&mut self) {
        self.set_flags(
            (self.flags() & 0xF702)
                | if self.overflow { 0x800 } else { 0 }
                | if self.sign { 0x80 } else { 0 }
                | if self.zero { 0x40 } else { 0 }
                | if self.auxiliary { 0x10 } else { 0 }
                | self.parity
                | u16::from(self.carry),
        );
    }

    /// Sets CF and OF of a rotate and returns `value`.
    fn do_rotate(&mut self, value: u16, operand: u16, carry: bool) -> u16 {
        self.carry = carry;
        self.overflow = self.top_bit(u32::from(value ^ operand));

        value
    }

    /// Sets the flags of a shift and returns `value`.
    fn do_shift(&mut self, value: u16, operand: u16, carry: bool, auxiliary: bool) -> u16 {
        self.auxiliary = auxiliary;
        self.do_pzs(value);

        self.do_rotate(value, operand, carry)
    }

    /// Sets the flags of a pass-through and returns `value`.
    fn do_pass(&mut self, value: u16) -> u16 {
        self.auxiliary = false;
        self.do_pzs(value);

        value
    }

    /// Sets the flags of SETMO and returns minus one.
    fn do_setmo(&mut self) -> u16 {
        self.carry = false;
        self.overflow = false;
        self.auxiliary = false;
        self.do_pzs(0xFFFF);

        0xFFFF
    }

    /// Shifts `value` right by one with `incoming` as the new top bit.
    fn shift_right(&self, value: u16, incoming: bool) -> u16 {
        if !self.is_8086() {
            return ((value & self.word_mask()) >> 1) | self.top_bit_mask(incoming);
        }

        // A byte operation cuts the carry between the lanes but still shifts the upper lane.
        // Both lane inputs receive the incoming bit.
        let lane_mask = if self.word_size { 0xFFFF } else { 0xFF7F };
        let incoming_bits = if incoming {
            if self.word_size { 0x8000 } else { 0x8080 }
        } else {
            0
        };
        ((value >> 1) & lane_mask) | incoming_bits
    }

    /// Runs ALU `operation` on input `input` and TMPB and updates the flag latches.
    #[inline(always)]
    fn calculate_alu(&mut self, operation: AluOp, input: AluInput) -> u16 {
        let operand = u32::from(self.registers[input as usize + 12]);
        let mut result: u32 = 0;

        match operation {
            AluOp::ADD | AluOp::ADC => {
                return self.add(
                    operand,
                    u32::from(self.tmpb()),
                    self.carry && operation != AluOp::ADD,
                );
            }
            AluOp::OR => return self.bitwise((operand | u32::from(self.tmpb())) as u16),
            AluOp::SBB | AluOp::SUBT | AluOp::CMP => {
                return self.sub(
                    operand,
                    u32::from(self.tmpb()),
                    self.carry && operation == AluOp::SBB,
                );
            }
            AluOp::AND => return self.bitwise((operand & u32::from(self.tmpb())) as u16),
            AluOp::XOR => return self.bitwise((operand ^ u32::from(self.tmpb())) as u16),
            AluOp::ROL => {
                let top = self.top_bit(operand);
                return self.do_rotate(
                    ((operand << 1) | u32::from(top)) as u16,
                    operand as u16,
                    top,
                );
            }
            AluOp::ROR => {
                let rotated = self.shift_right(operand as u16, low_bit(operand));
                return self.do_rotate(rotated, operand as u16, low_bit(operand));
            }
            AluOp::LRCY => {
                let top = self.top_bit(operand);
                return self.do_rotate(
                    ((operand << 1) | u32::from(self.carry)) as u16,
                    operand as u16,
                    top,
                );
            }
            AluOp::RRCY => {
                let rotated = self.shift_right(operand as u16, self.carry);
                return self.do_rotate(rotated, operand as u16, low_bit(operand));
            }
            AluOp::SHL => {
                let top = self.top_bit(operand);
                return self.do_shift(
                    (operand << 1) as u16,
                    operand as u16,
                    top,
                    (operand & 0x08) != 0,
                );
            }
            AluOp::SHR => {
                let shifted = self.shift_right(operand as u16, false);
                return self.do_shift(shifted, operand as u16, low_bit(operand), false);
            }
            AluOp::SETMO => return self.do_setmo(),
            AluOp::SAR => {
                let shifted = self.shift_right(operand as u16, self.top_bit(operand));
                return self.do_shift(shifted, operand as u16, low_bit(operand), false);
            }
            AluOp::PASS => return self.do_pass(operand as u16),
            AluOp::DAA => {
                let al = operand as u8;
                let low_greater_than_9 = (al & 0x0F) > 9;

                // CF is computed before AF changes.
                self.carry = self.carry
                    || (al >> 4) > 9
                    || ((al >> 4) == 9 && low_greater_than_9 && !self.auxiliary);
                self.auxiliary = self.auxiliary || low_greater_than_9;

                result = (u32::from(al)
                    + if self.auxiliary { 0x06 } else { 0 }
                    + if self.carry { 0x60 } else { 0 })
                    & 0xFF;
                self.overflow = (!u32::from(al) & result & 0x80) != 0;
                self.do_pzs(result as u16);
            }
            AluOp::DAS => {
                let al = operand as u8;

                self.carry = self.carry || al > if self.auxiliary { 0x9F } else { 0x99 };
                self.auxiliary = self.auxiliary || (al & 0x0F) > 9;

                result = u32::from(
                    al.wrapping_sub(if self.auxiliary { 0x06 } else { 0 })
                        .wrapping_sub(if self.carry { 0x60 } else { 0 }),
                );
                self.overflow = (u32::from(al) & !result & 0x80) != 0;
                self.do_pzs(result as u16);
            }
            AluOp::AAA => {
                self.carry = self.auxiliary || (operand & 0x0F) > 9;
                self.auxiliary = self.carry;
                result = operand.wrapping_add(if self.carry { 6 } else { 0 });
                self.overflow = (!operand & result & 0x80) != 0;
                self.do_pzs(result as u16);

                return (result & 0x0F) as u16;
            }
            AluOp::AAS => {
                self.carry = self.auxiliary || (operand & 0x0F) > 9;
                self.auxiliary = self.carry;
                result = operand.wrapping_sub(if self.carry { 6 } else { 0 });
                self.overflow = (operand & !result & 0x80) != 0;
                self.do_pzs(result as u16);

                return (result & 0x0F) as u16;
            }
            AluOp::INC => {
                result = operand.wrapping_add(1);
                self.do_pzs(result as u16);
                self.overflow = self.top_bit((result ^ operand) & (result ^ 1));
                self.auxiliary = ((result ^ operand ^ 1) & 0x10) != 0;
            }
            AluOp::DEC => {
                result = operand.wrapping_sub(1);
                self.do_pzs(result as u16);
                self.overflow = self.top_bit((operand ^ 1) & (result ^ operand));
                self.auxiliary = ((result ^ operand ^ 1) & 0x10) != 0;
            }
            AluOp::COM1 => {
                self.carry = false;
                self.overflow = false;

                return !operand as u16;
            }
            AluOp::NEG => return self.sub(0, operand, false),
            AluOp::INC2 => return operand.wrapping_add(2) as u16,
            AluOp::DEC2 => return operand.wrapping_sub(2) as u16,
            AluOp::XI => {
                debug_assert!(
                    operation != AluOp::XI,
                    "XI must be resolved by generated code before using the ALU"
                );
            }
            _ => {}
        }

        result as u16
    }

    /// Returns the operand mask of the operand width.
    fn word_mask(&self) -> u16 {
        if self.word_size { 0xFFFF } else { 0xFF }
    }

    /// Sets PF, ZF and SF from `value`.
    fn do_pzs(&mut self, value: u16) {
        self.parity = PARITY_TABLE[usize::from(value & 0xFF)];
        self.zero = (value & self.word_mask()) == 0;
        self.super_zero = value == 0;
        self.sign = self.top_bit(u32::from(value));
    }

    /// Sets PF, ZF, SF, OF and AF.
    fn do_flags(&mut self, result: u32, overflow: bool, auxiliary: bool) {
        self.do_pzs(result as u16);
        self.overflow = overflow;
        self.auxiliary = auxiliary;
    }

    /// Sets the flags of a logic operation and returns `data`.
    fn bitwise(&mut self, data: u16) -> u16 {
        self.do_flags(u32::from(data), false, false);
        self.carry = false;

        data
    }

    /// Sets the flags of an addition or subtraction.
    fn do_add_sub_flags(&mut self, result: u32, operands: u32, overflow: bool, auxiliary: bool) {
        self.do_flags(result, overflow, auxiliary);
        let carry_bit = if self.word_size { 0x10000 } else { 0x100 };
        self.set_alu_cf(((result ^ operands) & carry_bit) != 0);
    }

    /// Returns the sign bit of `value` at the operand width.
    fn top_bit(&self, value: u32) -> bool {
        (value & if self.word_size { 0x8000 } else { 0x80 }) != 0
    }

    /// Returns the sign bit mask at the operand width when `set` is true, else zero.
    fn top_bit_mask(&self, set: bool) -> u16 {
        if set {
            if self.word_size { 0x8000 } else { 0x80 }
        } else {
            0
        }
    }

    /// Adds `left`, `right` and the carry input and sets the flags.
    fn add(&mut self, left: u32, right: u32, carry_in: bool) -> u16 {
        let result = left.wrapping_add(right).wrapping_add(u32::from(carry_in));
        let overflow = self.top_bit((result ^ left) & (result ^ right));
        self.do_add_sub_flags(
            result,
            left ^ right,
            overflow,
            ((left ^ right ^ result) & 0x10) != 0,
        );

        result as u16
    }

    /// Subtracts `right` and the carry input from `left` and sets the flags.
    fn sub(&mut self, left: u32, right: u32, carry_in: bool) -> u16 {
        let result = left.wrapping_sub(right.wrapping_add(u32::from(carry_in)));
        let overflow = self.top_bit((left ^ right) & (result ^ left));
        self.do_add_sub_flags(
            result,
            left ^ right,
            overflow,
            ((left ^ right ^ result) & 0x10) != 0,
        );

        result as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Intel808xModel, Register};

    /// Creates a CPU with the given operand width and temporary registers.
    fn cpu_with(model: Intel808xModel, word_size: bool, tmpa: u16, tmpb: u16) -> Intel808x {
        let mut cpu = Intel808x::new(model);
        cpu.word_size = word_size;
        cpu.carry_latch = true;
        cpu.set_tmpa(tmpa);
        cpu.set_tmpb(tmpb);
        cpu
    }

    #[test]
    fn add_sets_carry_overflow_and_auxiliary() {
        let mut cpu = cpu_with(Intel808xModel::I8088, false, 0x7F, 0x01);
        assert_eq!(cpu.calculate_alu(AluOp::ADD, AluInput::TmpA), 0x80);
        assert!(cpu.overflow && cpu.sign && cpu.auxiliary && !cpu.carry && !cpu.zero);

        let mut cpu = cpu_with(Intel808xModel::I8088, true, 0xFFFF, 0x0001);
        assert_eq!(cpu.calculate_alu(AluOp::ADD, AluInput::TmpA), 0x0000);
        assert!(cpu.carry && cpu.zero && !cpu.overflow);
    }

    #[test]
    fn carry_latch_closed_keeps_the_carry() {
        let mut cpu = cpu_with(Intel808xModel::I8088, true, 0xFFFF, 0x0001);
        cpu.carry_latch = false;
        cpu.carry = false;
        cpu.calculate_alu(AluOp::ADD, AluInput::TmpA);
        assert!(!cpu.carry);
    }

    #[test]
    fn daa_and_das_adjust_bcd() {
        let mut cpu = cpu_with(Intel808xModel::I8088, false, 0x1A, 0);
        cpu.carry = false;
        cpu.auxiliary = false;
        assert_eq!(cpu.calculate_alu(AluOp::DAA, AluInput::TmpA), 0x20);
        assert!(cpu.auxiliary && !cpu.carry);

        let mut cpu = cpu_with(Intel808xModel::I8088, false, 0x9A, 0);
        cpu.carry = false;
        cpu.auxiliary = false;
        assert_eq!(cpu.calculate_alu(AluOp::DAS, AluInput::TmpA), 0x34);
        assert!(cpu.auxiliary && cpu.carry);
    }

    /// Stale TMPA high bytes that DAA and DAS must ignore.
    const STALE_HIGH_BYTES: [u16; 3] = [0x0000, 0xAB00, 0xFF00];

    #[test]
    fn das_ignores_the_tmpa_high_byte() {
        // (AL in, FLAGS in, AL out, FLAGS out)
        let cases = [
            (0x34, 0xF8C6, 0x34, 0xF002),
            (0x9A, 0xF002, 0x34, 0xF813),
            (0x00, 0xF802, 0x00, 0xF046),
            (0x00, 0xF003, 0xA0, 0xF087),
            (0x66, 0xF012, 0x60, 0xF016),
        ];
        for high_byte in STALE_HIGH_BYTES {
            for (al, flags, expected_al, expected_flags) in cases {
                let mut cpu = cpu_with(Intel808xModel::I8088, false, high_byte | al, 0);
                cpu.set_register(Register::Flags, flags);
                cpu.read_flags();
                let result = cpu.calculate_alu(AluOp::DAS, AluInput::TmpA);
                cpu.update_flags();
                assert_eq!(result, expected_al, "AL {al:#04X} high {high_byte:#06X}");
                assert_eq!(
                    cpu.register(Register::Flags),
                    expected_flags,
                    "FLAGS of AL {al:#04X} high {high_byte:#06X}"
                );
                assert_eq!(
                    cpu.super_zero,
                    expected_al == 0,
                    "super zero of AL {al:#04X} high {high_byte:#06X}"
                );
            }
        }
    }

    #[test]
    fn daa_ignores_the_tmpa_high_byte() {
        // (AX in, FLAGS in, AX out, FLAGS out)
        let cases = [
            (0x162C, 0xFCC7, 0x1692, 0xFC93),
            (0x4A40, 0xF047, 0x4AA0, 0xF887),
        ];
        for high_byte in STALE_HIGH_BYTES {
            for (ax, flags, expected_ax, expected_flags) in cases {
                let mut cpu = cpu_with(Intel808xModel::I8088, false, high_byte | (ax & 0xFF), 0);
                cpu.set_register(Register::Flags, flags);
                cpu.read_flags();
                let result = cpu.calculate_alu(AluOp::DAA, AluInput::TmpA);
                cpu.update_flags();
                assert_eq!(
                    result,
                    expected_ax & 0xFF,
                    "AX {ax:#06X} high {high_byte:#06X}"
                );
                assert_eq!(
                    cpu.register(Register::Flags),
                    expected_flags,
                    "FLAGS of AX {ax:#06X} high {high_byte:#06X}"
                );
                assert_eq!(
                    cpu.super_zero,
                    result == 0,
                    "super zero of AX {ax:#06X} high {high_byte:#06X}"
                );
            }
        }
    }

    #[test]
    fn aaa_keeps_the_low_nibble() {
        let mut cpu = cpu_with(Intel808xModel::I8088, false, 0x0B, 0);
        cpu.auxiliary = false;
        assert_eq!(cpu.calculate_alu(AluOp::AAA, AluInput::TmpA), 0x01);
        assert!(cpu.carry && cpu.auxiliary);
    }

    #[test]
    fn byte_shift_right_splits_the_lanes_on_the_8086() {
        let cpu = cpu_with(Intel808xModel::I8086, false, 0, 0);
        assert_eq!(cpu.shift_right(0x0302, true), 0x8181);
        let cpu = cpu_with(Intel808xModel::I8088, false, 0, 0);
        assert_eq!(cpu.shift_right(0x0302, true), 0x0081);
    }

    #[test]
    fn undefined_operation_returns_zero_and_keeps_flags() {
        let mut cpu = cpu_with(Intel808xModel::I8088, true, 0x1234, 0x5678);
        cpu.carry = true;
        cpu.zero = false;
        assert_eq!(cpu.calculate_alu(AluOp::from_bits(0x12), AluInput::TmpA), 0);
        assert!(cpu.carry && !cpu.zero);
    }

    #[test]
    fn update_flags_writes_the_latches() {
        let mut cpu = cpu_with(Intel808xModel::I8088, true, 0, 0);
        cpu.set_register(Register::Flags, 0xF002);
        cpu.carry = true;
        cpu.zero = true;
        cpu.parity = 4;
        cpu.update_flags();
        assert_eq!(cpu.register(Register::Flags), 0xF047);
    }
}
