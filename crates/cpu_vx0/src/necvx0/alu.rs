//! ALU of the execution unit: operation setup, SIGMA evaluation and the flag results.

use super::{AF, ALU_FLAGS, Alu, CF, FLAGS, InstructionGroup, LC, NecVx0, OF, PF, SF, TA, TB, ZF};

impl NecVx0 {
    /// Returns the constant source K of the selected operation. A BITMASK or decimal adjust
    /// operation computes it first. A decimal adjust operation drives the low byte only and the high
    /// byte reads ones. Every other operation reads all ones.
    pub(super) fn read_k(&mut self) -> u16 {
        if self.alu_operation == Alu::BitMask {
            self.evaluate_alu();
        } else if self.alu_operation == Alu::AdjustDecimal || self.alu_operation == Alu::AdjustAscii
        {
            self.adjust_kind = self.alu_operation;

            let decimal = self.alu_operation == Alu::AdjustDecimal;
            let value = self.registers[if self.instruction_native { TB } else { TA }] as u8;
            let flags = self.registers[FLAGS];
            let auxiliary = (flags & AF) != 0;

            self.adjust_auxiliary = auxiliary || (value & 0x0F) > 9;
            self.adjust_carry = if decimal {
                (flags & CF) != 0 || value > if auxiliary { 0x9F } else { 0x99 }
            } else {
                self.adjust_auxiliary
            };

            self.k = 0xFF00
                | (if self.adjust_auxiliary { 0x06 } else { 0 })
                | (if decimal && self.adjust_carry {
                    0x60
                } else {
                    0
                });
        } else {
            self.k = 0xFFFF;
        }

        self.k
    }

    /// Returns the carry of the last ALU result.
    pub(super) fn alu_carry(&self) -> bool {
        (self.alu_flags & CF) != 0
    }

    /// Returns the zero condition of the last ALU result.
    pub(super) fn alu_zero(&self) -> bool {
        self.alu_zero
    }

    /// Returns the less-than condition (SF xor OF) of the last ALU result.
    pub(super) fn alu_less(&self) -> bool {
        ((self.alu_flags & SF) != 0) != ((self.alu_flags & OF) != 0)
    }

    /// Records whether the signs of a signed multiply or divide are equal.
    pub(super) fn capture_arithmetic_sign(&mut self) {
        let sign = if self.word_size { 0x8000 } else { 0x80 };
        self.positive_or_nonzero = self.absolute_negative == ((self.registers[TB] & sign) != 0);
    }

    /// Starts a BCD string operation: clears CF and clears the nonzero condition.
    pub(super) fn begin_decimal_string(&mut self) {
        self.registers[FLAGS] &= !CF;
        self.positive_or_nonzero = false;
    }

    /// Accumulates the nonzero condition of a BCD string operation from the ZF flag.
    pub(super) fn accumulate_decimal_zero(&mut self) {
        self.positive_or_nonzero |= (self.registers[FLAGS] & ZF) == 0;
    }

    /// Returns the recorded JPOS/NZ4S condition.
    pub(super) fn nonnegative_result(&self) -> bool {
        self.positive_or_nonzero
    }

    /// Shifts `value` right by one bit. A byte shift treats both halves of the word
    /// independently.
    const fn shift_right(value: u32, wide: bool) -> u32 {
        (value >> 1) & if wide { 0x7FFF } else { 0x7F7F }
    }

    /// Rotates `value` right by one bit and shifts `incoming` in at the top. A byte rotation
    /// shifts it into both halves of the word.
    const fn rotate_right(value: u32, incoming: bool, wide: bool) -> u32 {
        let incoming_mask = match (incoming, wide) {
            (false, _) => 0,
            (true, true) => 0x8000,
            (true, false) => 0x8080,
        };
        Self::shift_right(value, wide) | incoming_mask
    }

    /// Sets up one step of a multiplication. A repeated step first shifts B:A.
    #[inline(never)]
    pub(super) fn setup_mul<const ALU_REPEAT: bool, const WRITE_FLAGS: bool>(
        &mut self,
        temporary: usize,
    ) {
        if ALU_REPEAT {
            let mask: u32 = if self.word_size { 0xFFFF } else { 0xFF };
            let high: u32 = if (self.registers[TA] & 1) != 0 {
                (u32::from(self.registers[TB]) & mask) | if self.alu_carry() { mask + 1 } else { 0 }
            } else {
                u32::from(self.alu_old_tmp_b) & mask
            };
            self.registers[TA] = Self::rotate_right(
                u32::from(self.registers[TA]),
                (high & 1) != 0,
                self.word_size,
            ) as u16;
            self.registers[TB] = (high >> 1) as u16;
        }
        self.setup_alu::<ALU_REPEAT, WRITE_FLAGS>(Alu::Mul, temporary);
    }

    /// Sets up one step of a division. A repeated step first shifts the partial remainder. The
    /// first repeated step after PASS shifts a zero into the quotient.
    #[inline(never)]
    pub(super) fn setup_div<const ALU_REPEAT: bool, const WRITE_FLAGS: bool>(
        &mut self,
        temporary: usize,
    ) {
        let mask: u32 = if self.word_size { 0xFFFF } else { 0xFF };
        let sign: u32 = if self.word_size { 0x8000 } else { 0x80 };
        self.division_negative = self.alu_carry();
        let mut quotient_bit = !self.division_negative;

        if ALU_REPEAT {
            if self.alu_operation == Alu::Pass {
                self.registers[TB] = self.alu_old_tmp_b;
                quotient_bit = false;
            }

            let partial = (u32::from(self.registers[TB]) & mask) as i32
                - if self.division_negative {
                    (mask + 1) as i32
                } else {
                    0
                };
            let shifted = partial * 2
                + if (u32::from(self.registers[TA]) & sign) != 0 {
                    1
                } else {
                    0
                };
            self.division_high = shifted - ((shifted as u32) & mask) as i32;
            self.registers[TB] = ((shifted as u32) & mask) as u16;
        } else if self.division_negative {
            self.registers[TB] = ((u32::from(self.registers[TB])
                + u32::from(self.registers[temporary]))
                & mask) as u16;
        }

        self.registers[TA] =
            (((u32::from(self.registers[TA]) << 1) | u32::from(quotient_bit)) & mask) as u16;
        self.setup_alu::<ALU_REPEAT, WRITE_FLAGS>(Alu::Div, temporary);
    }

    /// Sets up the operation that the instruction decoder selected.
    #[inline(never)]
    pub(super) fn setup_decoded_alu<const ALU_REPEAT: bool, const WRITE_FLAGS: bool>(
        &mut self,
        temporary: usize,
    ) {
        if ALU_REPEAT && self.decoded_alu_operation == Alu::Mul {
            self.setup_mul::<ALU_REPEAT, WRITE_FLAGS>(temporary);
            return;
        }
        if self.decoded_alu_operation == Alu::Div {
            self.setup_div::<ALU_REPEAT, WRITE_FLAGS>(temporary);
            return;
        }
        self.setup_alu::<ALU_REPEAT, WRITE_FLAGS>(self.decoded_alu_operation, temporary);
    }

    /// Latches ALU `operation` on temporary register `temporary`. A repeated operation
    /// decrements the loop counter and repeats the word until it reaches zero.
    #[inline(never)]
    pub(super) fn setup_alu<const ALU_REPEAT: bool, const WRITE_FLAGS: bool>(
        &mut self,
        operation: Alu,
        temporary: usize,
    ) {
        self.alu_operation = operation;
        self.alu_temporary = temporary;
        self.alu_commit_flags_on_sigma = ALU_REPEAT && WRITE_FLAGS;

        if ALU_REPEAT {
            self.registers[LC] = self.registers[LC].wrapping_sub(1);
            if self.registers[LC] != 0 {
                self.next_micro_address = self.micro_address;
            } else if operation == Alu::Rol12
                || (!WRITE_FLAGS
                    && operation as u8 >= Alu::Rol as u8
                    && operation as u8 <= Alu::Sar as u8)
            {
                self.registers[temporary] = self.evaluate_alu();
            }
            if self.registers[LC] == 0 {
                self.alu_repeat_delay = true;
            }
        }
    }

    /// Evaluates the latched operation on TMPB and the selected temporary (SIGMA) and
    /// computes the ALU flags.
    pub(super) fn evaluate_alu(&mut self) -> u16 {
        let wide =
            self.word_size || self.alu_operation == Alu::Inc2 || self.alu_operation == Alu::Dec2;
        let mask: u32 = if wide { 0xFFFF } else { 0xFF };
        let sign: u32 = if wide { 0x8000 } else { 0x80 };
        let accumulator = u32::from(self.registers[TB]);
        let operand = u32::from(self.registers[self.alu_temporary]);
        let carry_in = u32::from(self.registers[FLAGS] & CF);
        let mut carry = false;
        let mut overflow = false;
        let mut auxiliary = false;
        let mut result: u32;

        self.alu_old_tmp_b = accumulator as u16;
        self.alu_flag_mask = ALU_FLAGS;

        match self.alu_operation {
            Alu::Add | Alu::Adc | Alu::Mul => {
                let carry_term = if self.alu_operation == Alu::Adc {
                    carry_in
                } else {
                    0
                };
                result = accumulator + operand + carry_term;
                carry = (accumulator & mask) + (operand & mask) + carry_term > mask;
                overflow = (!(accumulator ^ operand) & (accumulator ^ result) & sign) != 0;
                auxiliary = ((accumulator ^ operand ^ result) & 0x10) != 0;
            }
            Alu::Sub | Alu::Sbb | Alu::Cmp => {
                let borrow_term = if self.alu_operation == Alu::Sbb {
                    carry_in
                } else {
                    0
                };
                result = accumulator.wrapping_sub(operand).wrapping_sub(borrow_term);
                carry = (accumulator & mask) < (operand & mask) + borrow_term;
                overflow = ((accumulator ^ operand) & (accumulator ^ result) & sign) != 0;
                auxiliary = ((accumulator ^ operand ^ result) & 0x10) != 0;
            }
            Alu::Or => result = accumulator | operand,
            Alu::And => result = accumulator & operand,
            Alu::Xor => result = accumulator ^ operand,
            Alu::Inc | Alu::Inc2 => {
                let step = if self.alu_operation == Alu::Inc { 1 } else { 2 };
                result = operand + step;
                carry = (operand & mask) + step > mask;
                overflow = (operand & mask) == sign - 1;
                auxiliary = ((operand ^ result ^ step) & 0x10) != 0;
                self.alu_flag_mask &= !CF;
            }
            Alu::Dec | Alu::Dec2 => {
                let step = if self.alu_operation == Alu::Dec { 1 } else { 2 };
                result = operand.wrapping_sub(step);
                carry = (operand & mask) < step;
                overflow = (operand & mask) == sign;
                auxiliary = ((operand ^ result ^ step) & 0x10) != 0;
                self.alu_flag_mask &= !CF;
            }
            Alu::Not => {
                result = !operand;
                self.alu_flag_mask = 0;
            }
            Alu::Neg => {
                result = 0u32.wrapping_sub(operand);
                carry = (operand & mask) != 0;
                overflow = (operand & mask) == sign;
                auxiliary = ((operand ^ result) & 0x10) != 0;
            }
            Alu::Rol => {
                carry = (operand & sign) != 0;
                result = (operand << 1) | u32::from(carry);
                overflow = ((result & sign) != 0) != carry;
                self.alu_flag_mask = CF | OF;
            }
            Alu::Ror => {
                carry = (operand & 1) != 0;
                result = Self::rotate_right(operand, carry, wide);
                overflow = ((result ^ (result << 1)) & sign) != 0;
                self.alu_flag_mask = CF | OF;
            }
            Alu::Rcl => {
                carry = (operand & sign) != 0;
                result = (operand << 1) | carry_in;
                overflow = ((result & sign) != 0) != carry;
                self.alu_flag_mask = CF | OF;
            }
            Alu::Rcr => {
                carry = (operand & 1) != 0;
                result = Self::rotate_right(operand, carry_in != 0, wide);
                overflow = ((result ^ (result << 1)) & sign) != 0;
                self.alu_flag_mask = CF | OF;
            }
            Alu::Shl => {
                carry = (operand & sign) != 0;
                result = operand << 1;
                overflow = ((result & sign) != 0) != carry;
            }
            Alu::Shr => {
                carry = (operand & 1) != 0;
                result = Self::shift_right(operand, wide);
                overflow = (operand & sign) != 0;
            }
            Alu::Sar => {
                carry = (operand & 1) != 0;
                result = Self::shift_right(operand, wide) | (operand & sign);
            }
            Alu::Rol12 => {
                result = (operand << 1) | ((operand >> 11) & 1);
                self.alu_flag_mask = 0;
            }
            Alu::MulDiv => {
                self.absolute_negative = (operand & sign) != 0;
                result = if self.absolute_negative {
                    u32::from(0u32.wrapping_sub(operand) as u16)
                } else {
                    operand
                };
                result &= mask;
            }
            Alu::AdjustAscii => {
                self.registers[self.alu_temporary] &= 15;
                result = u32::from(self.registers[self.alu_temporary]);
            }
            Alu::AdjustDecimal | Alu::Pass => {
                result = u32::from(self.registers[self.alu_temporary]);
            }
            Alu::Div => {
                let partial = (accumulator & mask) as i32 + self.division_high;
                let candidate = partial
                    + if self.division_negative {
                        (operand & mask) as i32
                    } else {
                        -((operand & mask) as i32)
                    };
                result = candidate as u32;
                carry = candidate < 0;
            }
            Alu::BitMask => {
                self.k = (1u32 << (operand & if wide { 15 } else { 7 })) as u16;
                result = u32::from(self.k);
            }
        }

        let mask_ascii_result = self.adjust_kind == Alu::AdjustAscii;

        if self.adjust_kind == Alu::AdjustDecimal || mask_ascii_result {
            carry = self.adjust_carry;
            auxiliary = self.adjust_auxiliary;
            self.adjust_kind = Alu::Pass;
        }

        let masked = result & mask;

        self.alu_zero = (if self.alu_operation == Alu::Pass {
            u32::from(result as u16)
        } else {
            masked
        }) == 0;
        let mut parity = masked as u8;

        parity ^= parity >> 4;
        parity &= 15;
        self.alu_flags = (if carry { CF } else { 0 })
            | (if auxiliary { AF } else { 0 })
            | (if overflow { OF } else { 0 })
            | (if masked == 0 { ZF } else { 0 })
            | (if (masked & sign) != 0 { SF } else { 0 })
            | (if ((0x6996u32 >> parity) & 1) == 0 {
                PF
            } else {
                0
            });

        if !self.instruction_native {
            self.alu_flag_mask &= !OF;
            if !self.extended_opcode && self.decode_info().is_group(InstructionGroup::Dad) {
                self.registers[FLAGS] = (self.registers[FLAGS] & !CF) | (self.alu_flags & CF);
            }
        }

        if self.alu_commit_flags_on_sigma {
            self.commit_alu_flags();
        }

        (if mask_ascii_result {
            result & 15
        } else {
            result
        }) as u16
    }

    /// Writes the ALU flags selected by the flag mask to FLAGS.
    pub(super) fn commit_alu_flags(&mut self) {
        self.registers[FLAGS] =
            (self.registers[FLAGS] & !self.alu_flag_mask) | (self.alu_flags & self.alu_flag_mask);
    }
}

#[cfg(test)]
mod tests {
    use common::Cpu as _;

    use super::*;
    use crate::{
        NecVx0Model, Register,
        necvx0::{
            TC,
            test_support::{MODELS, run_to_halt, setup},
        },
    };

    /// Creates a native CPU with the given operand width and TMPA/TMPB values.
    fn cpu_with(word_size: bool, tmpa: u16, tmpb: u16) -> NecVx0 {
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        cpu.word_size = word_size;
        cpu.registers[TA] = tmpa;
        cpu.registers[TB] = tmpb;
        cpu
    }

    #[test]
    fn add_sets_carry_overflow_and_auxiliary() {
        let mut cpu = cpu_with(false, 0x01, 0x7F);
        cpu.setup_alu::<false, false>(Alu::Add, TA);
        assert_eq!(cpu.evaluate_alu(), 0x80);
        assert_eq!(cpu.alu_flags, OF | SF | AF);

        let mut cpu = cpu_with(true, 0x0001, 0xFFFF);
        cpu.setup_alu::<false, false>(Alu::Add, TA);
        assert_eq!(cpu.evaluate_alu(), 0x0000);
        assert_eq!(cpu.alu_flags, CF | ZF | AF | PF);
        assert!(cpu.alu_carry() && cpu.alu_zero());
    }

    #[test]
    fn increment_leaves_the_carry_flag_out_of_the_commit() {
        let mut cpu = cpu_with(true, 0xFFFF, 0);
        cpu.registers[FLAGS] |= CF;
        cpu.setup_alu::<false, false>(Alu::Inc, TA);
        assert_eq!(cpu.evaluate_alu(), 0x0000);
        cpu.commit_alu_flags();
        assert_eq!(cpu.register(Register::Flags) & (CF | ZF), CF | ZF);
    }

    #[test]
    fn subtraction_sets_the_less_condition() {
        let mut cpu = cpu_with(true, 0x0002, 0x0001);
        cpu.setup_alu::<false, false>(Alu::Sub, TA);
        assert_eq!(cpu.evaluate_alu(), 0xFFFF);
        assert!(cpu.alu_less() && cpu.alu_carry());
    }

    #[test]
    fn rol12_rotates_twelve_bits() {
        let mut cpu = cpu_with(true, 0x0801, 0);
        cpu.setup_alu::<false, false>(Alu::Rol12, TA);
        assert_eq!(cpu.evaluate_alu(), 0x1003);
        assert_eq!(cpu.alu_flag_mask, 0);
    }

    #[test]
    fn bit_mask_sets_k() {
        let mut cpu = cpu_with(false, 0x000B, 0);
        cpu.setup_alu::<false, false>(Alu::BitMask, TA);
        assert_eq!(cpu.read_k(), 0x0008);
        cpu.word_size = true;
        assert_eq!(cpu.read_k(), 0x0800);
    }

    #[test]
    fn decimal_adjust_computes_k_and_the_flags() {
        let mut cpu = cpu_with(false, 0, 0x9A);
        cpu.setup_alu::<false, false>(Alu::AdjustDecimal, TB);
        assert_eq!(cpu.read_k(), 0xFF66);
        assert_eq!(cpu.evaluate_alu(), 0x9A);
        assert!(cpu.alu_carry());
        assert_eq!(cpu.adjust_kind, Alu::Pass);
    }

    #[test]
    fn k_is_all_ones_after_a_decimal_adjust() {
        let mut cpu = cpu_with(false, 0, 0x9A);
        cpu.setup_alu::<false, false>(Alu::AdjustDecimal, TB);
        assert_eq!(cpu.read_k(), 0xFF66);
        cpu.evaluate_alu();
        cpu.setup_alu::<false, false>(Alu::Pass, TA);
        assert_eq!(cpu.read_k(), 0xFFFF);
    }

    #[test]
    fn cwd_after_a_decimal_adjust_extends_the_sign() {
        let program = [0xB8, 0x9A, 0x00, 0x27, 0xB8, 0x00, 0x80, 0x99, 0xF4];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.ax(), 0x8000, "{model:?}");
            assert_eq!(cpu.dx(), 0xFFFF, "{model:?}");
        }
    }

    #[test]
    fn repeated_operation_counts_down_the_loop_counter() {
        let mut cpu = cpu_with(true, 0x8001, 0);
        cpu.registers[LC] = 2;
        cpu.micro_address = 0x1234;
        cpu.setup_alu::<true, false>(Alu::Shr, TA);
        assert_eq!(cpu.next_micro_address, 0x1234);
        assert!(!cpu.alu_repeat_delay);
        cpu.next_micro_address = 0;
        cpu.setup_alu::<true, false>(Alu::Shr, TA);
        assert_eq!(cpu.registers[TA], 0x4000);
        assert_eq!(cpu.next_micro_address, 0);
        assert!(cpu.alu_repeat_delay);
    }

    #[test]
    fn byte_shift_right_shifts_both_halves() {
        let mut cpu = cpu_with(false, 0x8381, 0);
        cpu.setup_alu::<false, false>(Alu::Shr, TA);
        assert_eq!(cpu.evaluate_alu(), 0x4140);
        assert!(cpu.alu_carry());
        cpu.word_size = true;
        assert_eq!(cpu.evaluate_alu(), 0x41C0);
    }

    #[test]
    fn byte_rotate_right_shifts_the_carry_into_both_halves() {
        let mut cpu = cpu_with(false, 0x7FB9, 0);
        cpu.setup_alu::<false, false>(Alu::Ror, TA);
        assert_eq!(cpu.evaluate_alu(), 0xBFDC);
        cpu.registers[TA] = 0x374A;
        cpu.registers[FLAGS] |= CF;
        cpu.setup_alu::<false, false>(Alu::Rcr, TA);
        assert_eq!(cpu.evaluate_alu(), 0x9BA5);
        cpu.word_size = true;
        assert_eq!(cpu.evaluate_alu(), 0x9BA5);
        cpu.registers[TA] = 0x3700;
        assert_eq!(cpu.evaluate_alu(), 0x9B80);
    }

    #[test]
    fn byte_arithmetic_shift_right_extends_the_sign_of_the_low_half() {
        let mut cpu = cpu_with(false, 0xB183, 0);
        cpu.setup_alu::<false, false>(Alu::Sar, TA);
        assert_eq!(cpu.evaluate_alu(), 0x58C1);
        cpu.word_size = true;
        assert_eq!(cpu.evaluate_alu(), 0xD8C1);
    }

    #[test]
    fn first_division_step_after_pass_shifts_in_a_zero() {
        let mut cpu = cpu_with(true, 0x0001, 0x0000);
        cpu.registers[TC] = 0x0010;
        cpu.registers[LC] = 4;
        cpu.setup_alu::<false, false>(Alu::Pass, TB);
        cpu.evaluate_alu();
        cpu.setup_div::<true, false>(TC);
        assert_eq!(cpu.registers[TA], 0x0002);
        cpu.alu_flags = 0;
        cpu.setup_div::<true, false>(TC);
        assert_eq!(cpu.registers[TA], 0x0005);
    }

    #[test]
    fn decimal_string_condition_follows_the_zero_flag() {
        let mut cpu = cpu_with(false, 0, 0);
        cpu.begin_decimal_string();
        cpu.registers[FLAGS] |= ZF;
        cpu.accumulate_decimal_zero();
        assert!(!cpu.nonnegative_result());
        cpu.registers[FLAGS] &= !ZF;
        cpu.accumulate_decimal_zero();
        cpu.registers[FLAGS] |= ZF;
        cpu.accumulate_decimal_zero();
        assert!(cpu.nonnegative_result());
        cpu.clear_instruction_state();
        assert!(!cpu.nonnegative_result());
    }
}
