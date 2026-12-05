//! Multiply and divide unit of the execution unit. It runs the shift and add or subtract
//! algorithms at one bit position per clock on the register pair SIGMA:X2, [P484] col. 27,
//! l. 22-28. SIGMA holds the high half, the partial product or the partial remainder. X2 holds
//! the low half, the multiplier or the quotient.

use super::{
    Intel286,
    alu::{AluWidth, add, add_or_subtract, flag_if, result_flags, subtract},
    register_file::{ARITHMETIC_FLAGS, AUXILIARY_FLAG, CARRY_FLAG, OVERFLOW_FLAG, Register},
};

/// Operation field bit that selects the signed form of a multiply or divide (IMUL, IDIV).
const OPERATION_SIGNED: u8 = 0x01;

save_state::runtime_state! {
    /// Signs of a signed divide.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct DivideSigns {
        /// True when the dividend is negative.
        pub dividend_negative: bool,
        /// True when the divisor is negative.
        pub divisor_negative: bool,
        /// True when the zero correction accepted its result. The quotient magnitude takes one
        /// more unit.
        pub quotient_increment: bool,
    }
}

impl DivideSigns {
    /// Returns true when a divide pass subtracts the divisor: dividend and divisor have the
    /// same sign.
    fn subtracts(self) -> bool {
        self.dividend_negative == self.divisor_negative
    }
}

/// Trial operation of one divide pass.
struct DivideTrial {
    /// Result of the adder.
    result: u16,
    /// Arithmetic flags of the adder.
    flags: u16,
    /// True when the pass accepts the result and sets the quotient bit.
    accepted: bool,
}

impl Intel286 {
    /// Returns true for the signed form of the instruction: bit 0 of the operation field.
    pub(super) fn instruction_signed(&self) -> bool {
        self.current.operation & OPERATION_SIGNED != 0
    }

    /// MUL_STEP and IMUL_STEP: one pass of the multiply. When bit 0 of X2 is set the adder adds
    /// the multiplicand to the high half, in the last pass of a signed multiply it subtracts
    /// it. SIGMA:X2 then shifts right by one bit and takes the carry (unsigned) or the sign of
    /// the exact sum (signed) as its top bit. The last pass is the pass with a count of 0.
    ///
    /// The carry output of the pass is fitted: it reports that the high half differs from the
    /// zero or sign extension of the low half. MULDIV_FLAGS takes it for the carry and the
    /// overflow flag of MUL and IMUL.
    pub(super) fn multiply_step(
        &mut self,
        high: u16,
        multiplicand: u16,
        signed: bool,
        width: AluWidth,
    ) {
        let mask = width.mask();
        let sign = width.sign();
        let low = self.registers.read(Register::X2) & mask;
        let addend = if low & 1 != 0 { multiplicand } else { 0 };
        let (sum, flags) = if signed && self.count_is(0) {
            subtract(high, addend, false, width)
        } else {
            add(high, addend, false, width)
        };
        let top = if signed {
            (sum & sign != 0) != (flags & OVERFLOW_FLAG != 0)
        } else {
            flags & CARRY_FLAG != 0
        };
        let shifted_low = (low >> 1) | flag_if(sum & 1 != 0, sign);
        let shifted_high = (sum >> 1) | flag_if(top, sign);
        let extension = if signed && shifted_low & sign != 0 {
            mask
        } else {
            0
        };
        self.registers.write(Register::X2, shifted_low);
        self.set_sigma_with_flags(
            shifted_high,
            result_flags(shifted_high, width) | flag_if(shifted_high != extension, CARRY_FLAG),
        );
    }

    /// Returns the trial operation of a divide pass on the partial remainder.
    ///
    /// The unsigned divide subtracts the divisor and accepts the result when the subtraction
    /// borrows nothing or when the previous pass shifted a set bit out of SIGMA. The signed
    /// divide subtracts the divisor when dividend and divisor have the same sign, else it adds
    /// it. It accepts the result when the carry out of the adder differs from the sign of the
    /// dividend.
    fn divide_trial(&self, remainder: u16, divisor: u16, width: AluWidth) -> DivideTrial {
        if self.instruction_signed() {
            let subtracts = self.divide_signs.subtracts();
            let (result, flags) = add_or_subtract(remainder, divisor, subtracts, width);
            let carry_out = (flags & CARRY_FLAG != 0) != subtracts;
            DivideTrial {
                result,
                flags,
                accepted: carry_out != self.divide_signs.dividend_negative,
            }
        } else {
            let (result, flags) = subtract(remainder, divisor, false, width);
            DivideTrial {
                result,
                flags,
                accepted: self.registers.sigma_extension || flags & CARRY_FLAG == 0,
            }
        }
    }

    /// DIV_STEP: one pass of the divide. The adder runs the trial operation on the partial
    /// remainder, an accepted result replaces it. SIGMA:X2 then shifts left by one bit and X2
    /// takes the quotient bit. The pass writes the flags of the adder to the flags register.
    /// In the last pass (count 0) a set top bit of X2 raises the divide error: the quotient bit
    /// of the first pass of an unsigned divide reaches that bit.
    pub(super) fn divide_step(&mut self, high: u16, divisor: u16, width: AluWidth) {
        let mask = width.mask();
        let sign = width.sign();
        let low = self.registers.read(Register::X2) & mask;
        let trial = self.divide_trial(high, divisor, width);
        let remainder = if trial.accepted { trial.result } else { high } & mask;
        let shifted_high = ((remainder << 1) | u16::from(low & sign != 0)) & mask;
        let shifted_low = ((low << 1) | u16::from(trial.accepted)) & mask;
        self.registers.write(Register::X2, shifted_low);
        self.set_sigma_with_flags(shifted_high, trial.flags);
        self.registers.sigma_extension = remainder & sign != 0;
        self.update_flags(ARITHMETIC_FLAGS, trial.flags);
        if self.count_is(0) && shifted_low & sign != 0 {
            self.raise_divide_error();
        }
    }

    /// DIV_LAST: the last pass of the divide. It runs the trial operation, keeps the accepted
    /// result in SIGMA without a shift and shifts the quotient bit into X2. The carry of the
    /// adder stays in the flags of SIGMA for MULDIV_FLAGS.
    pub(super) fn divide_last_step(&mut self, high: u16, divisor: u16, width: AluWidth) {
        let mask = width.mask();
        let low = self.registers.read(Register::X2) & mask;
        let trial = self.divide_trial(high, divisor, width);
        let remainder = if trial.accepted { trial.result } else { high } & mask;
        self.registers.write(
            Register::X2,
            ((low << 1) | u16::from(trial.accepted)) & mask,
        );
        self.set_sigma_with_flags(remainder, trial.flags);
        self.update_flags(ARITHMETIC_FLAGS, trial.flags);
    }

    /// IDIV_FIRST: the first pass of the signed divide. It latches the signs of the dividend
    /// (the high half in SIGMA) and of the divisor and shifts SIGMA:X2 left by one bit with a
    /// clear quotient bit. The pass computes no quotient bit of its own.
    pub(super) fn divide_first_signed(&mut self, high: u16, divisor: u16, width: AluWidth) {
        let mask = width.mask();
        let sign = width.sign();
        let low = self.registers.read(Register::X2) & mask;
        self.divide_signs.dividend_negative = high & sign != 0;
        self.divide_signs.divisor_negative = divisor & sign != 0;
        self.registers.write(Register::X2, (low << 1) & mask);
        self.set_sigma(((high << 1) | u16::from(low & sign != 0)) & mask, width);
    }

    /// IDIV_ZERO_FIX: the correction pass of the signed divide. It runs the signed trial
    /// operation on the remainder. A zero result becomes the remainder and adds one unit to the
    /// quotient magnitude, else the remainder keeps its value. The carry of the adder stays in
    /// the flags of SIGMA for MULDIV_FLAGS.
    pub(super) fn divide_zero_correction(&mut self, remainder: u16, divisor: u16, width: AluWidth) {
        let (result, flags) =
            add_or_subtract(remainder, divisor, self.divide_signs.subtracts(), width);
        let zero = result == 0;
        self.divide_signs.quotient_increment = zero;
        let value = if zero { 0 } else { remainder & width.mask() };
        self.set_sigma_with_flags(value, flags);
    }

    /// MULDIV_FLAGS: sets the flags after a multiply or a divide. The sign, zero and parity
    /// flags come from SIGMA, the carry and the overflow flag from the carry output of the
    /// previous pass. SIGMA keeps its value.
    ///
    /// The auxiliary flag is fitted: it is set after every MUL, IMUL, DIV and IDIV of the
    /// traces. AAM and AAD overwrite these flags with a later ADD_CARRY_OF.
    pub(super) fn multiply_divide_flags(&mut self, high: u16, width: AluWidth) {
        let value = high & width.mask();
        let carry = self.registers.sigma_flags & CARRY_FLAG != 0;
        let flags = result_flags(value, width)
            | AUXILIARY_FLAG
            | flag_if(carry, CARRY_FLAG | OVERFLOW_FLAG);
        self.set_sigma_with_flags(value, flags);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// QUOTIENT_SIGN: the quotient of the signed divide. The magnitude is X2 plus the unit of
    /// the zero correction. It becomes negative when the signs of dividend and divisor differ.
    /// A magnitude beyond the range of the signed result raises the divide error: a positive
    /// quotient up to 7F or 7FFF, a negative one up to 80 or 8000. A negative quotient passes
    /// without a divide error when X2 plus the correction unit is 80 or 8000, also when the true
    /// quotient lies outside the range.
    pub(super) fn quotient_sign(&mut self, low: u16, width: AluWidth) {
        let mask = width.mask();
        let limit = u32::from(width.sign());
        let magnitude = u32::from(low & mask) + u32::from(self.divide_signs.quotient_increment);
        let negative = self.divide_signs.dividend_negative != self.divide_signs.divisor_negative;
        let out_of_range = if negative {
            magnitude > limit
        } else {
            magnitude >= limit
        };
        let value = if negative {
            (magnitude as u16).wrapping_neg()
        } else {
            magnitude as u16
        };
        self.set_sigma(value & mask, width);
        if out_of_range {
            self.raise_divide_error();
        }
    }

    /// Requests the divide error event. The execution unit discards the word of the next clock
    /// and continues at the divide error entry in the clock after it.
    fn raise_divide_error(&mut self) {
        self.divide_error_pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel286::register_file::{PARITY_FLAG, SIGN_FLAG, ZERO_FLAG};

    /// Operation field of MUL.
    const OPERATION_MUL: u8 = 4;
    /// Operation field of IMUL.
    const OPERATION_IMUL: u8 = 5;
    /// Operation field of DIV.
    const OPERATION_DIV: u8 = 6;
    /// Operation field of IDIV.
    const OPERATION_IDIV: u8 = 7;

    /// Runs the multiply passes of a byte multiply and returns AH:AL.
    fn byte_multiply(operation: u8, multiplicand: u16, multiplier: u16) -> (u16, Intel286) {
        let mut cpu = Intel286::new();
        cpu.current.operation = operation;
        cpu.registers.write(Register::X2, multiplier);
        cpu.load_count(7);
        let mut high = 0;
        loop {
            cpu.multiply_step(high, multiplicand, cpu.instruction_signed(), AluWidth::Byte);
            high = cpu.registers.sigma;
            if !cpu.iterate_alu() {
                break;
            }
        }
        let product = (high << 8) | cpu.registers.read(Register::X2);
        (product, cpu)
    }

    /// Runs the passes of a byte divide of AX by `divisor` and returns AH:AL.
    fn byte_divide(operation: u8, dividend: u16, divisor: u16) -> (u16, Intel286) {
        let mut cpu = Intel286::new();
        cpu.current.operation = operation;
        cpu.set_sigma(dividend >> 8, AluWidth::Byte);
        cpu.registers.write(Register::X2, dividend & 0xFF);
        let signed = cpu.instruction_signed();
        if signed {
            cpu.divide_first_signed(cpu.registers.sigma, divisor, AluWidth::Byte);
            cpu.load_count(6);
        } else {
            cpu.load_count(7);
        }
        loop {
            cpu.divide_step(cpu.registers.sigma, divisor, AluWidth::Byte);
            if !cpu.iterate_alu() {
                break;
            }
        }
        cpu.divide_last_step(cpu.registers.sigma, divisor, AluWidth::Byte);
        let mut quotient = cpu.registers.read(Register::X2);
        if signed {
            cpu.divide_zero_correction(cpu.registers.sigma, divisor, AluWidth::Byte);
        }
        cpu.multiply_divide_flags(cpu.registers.sigma, AluWidth::Byte);
        let remainder = cpu.registers.sigma;
        if signed {
            cpu.quotient_sign(quotient, AluWidth::Byte);
            quotient = cpu.registers.sigma;
        }
        ((remainder << 8) | quotient, cpu)
    }

    #[test]
    fn unsigned_multiply_shifts_the_carry_into_the_high_half() {
        let (product, mut cpu) = byte_multiply(OPERATION_MUL, 0xFF, 0xFF);
        assert_eq!(product, 0xFE01);
        cpu.multiply_divide_flags(0xFE, AluWidth::Byte);
        assert_ne!(cpu.registers.flags & (CARRY_FLAG | OVERFLOW_FLAG), 0);
    }

    #[test]
    fn signed_multiply_subtracts_in_the_last_pass() {
        let (product, mut cpu) = byte_multiply(OPERATION_IMUL, 0xFF, 0x80);
        assert_eq!(product, 0x0080);
        cpu.multiply_divide_flags(0x00, AluWidth::Byte);
        assert_ne!(cpu.registers.flags & CARRY_FLAG, 0);
        let (product, mut cpu) = byte_multiply(OPERATION_IMUL, 0xFE, 0x03);
        assert_eq!(product, 0xFFFA);
        cpu.multiply_divide_flags(0xFF, AluWidth::Byte);
        assert_eq!(
            cpu.registers.flags & ARITHMETIC_FLAGS,
            SIGN_FLAG | AUXILIARY_FLAG | PARITY_FLAG
        );
    }

    #[test]
    fn unsigned_divide_leaves_quotient_and_remainder() {
        let (result, cpu) = byte_divide(OPERATION_DIV, 0x950A, 0xFF);
        assert_eq!(result, 0x9F95);
        assert!(!cpu.divide_error_pending);
        assert_eq!(cpu.registers.flags & ARITHMETIC_FLAGS, 0x0895);
    }

    #[test]
    fn unsigned_divide_overflow_raises_the_divide_error() {
        let (_, cpu) = byte_divide(OPERATION_DIV, 0xFFF7, 0x85);
        assert!(cpu.divide_error_pending);
    }

    #[test]
    fn signed_divide_corrects_a_zero_remainder() {
        let (result, cpu) = byte_divide(OPERATION_IDIV, 0xFFFA, 0x03);
        assert_eq!(result, 0x00FE);
        assert!(!cpu.divide_error_pending);
        assert_ne!(cpu.registers.flags & ZERO_FLAG, 0);
    }

    #[test]
    fn signed_divide_accepts_the_most_negative_quotient() {
        let (result, cpu) = byte_divide(OPERATION_IDIV, 0x3F87, 0x81);
        assert_eq!(result, 0x0780);
        assert!(!cpu.divide_error_pending);
        let (_, cpu) = byte_divide(OPERATION_IDIV, 0x4080, 0x80);
        assert!(cpu.divide_error_pending);
    }

    #[test]
    fn signed_divide_passes_the_magnitude_80_beyond_the_range() {
        let (result, cpu) = byte_divide(OPERATION_IDIV, 0x7F00, 0x82);
        assert_eq!(result & 0x00FF, 0x0080);
        assert!(!cpu.divide_error_pending);
    }
}
