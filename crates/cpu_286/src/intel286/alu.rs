//! ALU functions of the execution unit: the result latch SIGMA with its sign, the operations of
//! the microcode and of the instruction, the flags they produce and the loop counter.

use super::{
    Intel286,
    instruction_unit::RepeatPrefix,
    microcode_generated::INDEXED_SOURCES,
    protection_test::TASK_SWITCHED,
    register_file::{
        ARITHMETIC_FLAGS, AUXILIARY_FLAG, CARRY_FLAG, DIRECTION_FLAG, INTERRUPT_FLAG,
        OVERFLOW_FLAG, PARITY_FLAG, SIGN_FLAG, ZERO_FLAG,
    },
};
use crate::UnimplementedPath;

/// Mask of the shift count that COUNT_LOAD takes from the M bus.
const SHIFT_COUNT_MASK: u16 = 0x1F;

/// Mask of the condition field of a conditional jump opcode.
const CONDITION_FIELD_MASK: u8 = 0x0F;

/// Bit of the condition field that negates the condition.
const CONDITION_NEGATE: u8 = 0x01;

/// Bit of the LOOPNE and LOOPE opcodes that selects the zero flag value that continues the loop.
const LOOP_ZERO_FLAG_SELECT: u8 = 0x01;

/// Step of STRING_STEP for a byte element.
const BYTE_ELEMENT_STEP: u16 = 1;

/// Step of STRING_STEP for a word element.
const WORD_ELEMENT_STEP: u16 = 2;

/// Mask of the low nibble of a byte.
const LOW_NIBBLE: u16 = 0x0F;

/// Highest value of a decimal digit.
const LARGEST_DIGIT: u16 = 9;

/// Correction of a decimal digit after a carry or a value above 9.
const DIGIT_CORRECTION: u16 = 0x06;

/// Correction of the high decimal digit of a byte.
const HIGH_DIGIT_CORRECTION: u16 = 0x60;

/// Highest packed decimal byte.
const LARGEST_DECIMAL_BYTE: u16 = 0x99;

/// Increment of AH by the ASCII adjust after a correction.
const HIGH_BYTE_INCREMENT: u16 = 0x0100;

/// Bits of AX that the ASCII adjust keeps: AH and the low digit of AL.
const ASCII_ADJUST_RESULT_MASK: u16 = 0xFF0F;

/// Bit that receives the carry out of bit 3 of an addition.
const AUXILIARY_CARRY_BIT: u16 = 0x10;

/// Operation field value of ADD.
const BINARY_ADD: u8 = 0;
/// Operation field value of OR.
const BINARY_OR: u8 = 1;
/// Operation field value of ADC.
const BINARY_ADD_WITH_CARRY: u8 = 2;
/// Operation field value of SBB.
const BINARY_SUBTRACT_WITH_BORROW: u8 = 3;
/// Operation field value of AND.
const BINARY_AND: u8 = 4;
/// Operation field value of SUB.
const BINARY_SUBTRACT: u8 = 5;
/// Operation field value of XOR.
const BINARY_XOR: u8 = 6;
/// Operation field value of CMP.
const BINARY_COMPARE: u8 = 7;

/// Operation field value of INC in the unary group.
const UNARY_INCREMENT: u8 = 0;
/// Operation field value of DEC in the unary group.
const UNARY_DECREMENT: u8 = 1;
/// Operation field value of NOT in the unary group.
const UNARY_NOT: u8 = 2;
/// Operation field bits that select the unary operation.
const UNARY_OPERATION_MASK: u8 = 0x03;

/// Operation field value of ROL.
const SHIFT_ROTATE_LEFT: u8 = 0;
/// Operation field value of ROR.
const SHIFT_ROTATE_RIGHT: u8 = 1;
/// Operation field value of RCL.
const SHIFT_ROTATE_CARRY_LEFT: u8 = 2;
/// Operation field value of RCR.
const SHIFT_ROTATE_CARRY_RIGHT: u8 = 3;
/// Operation field value of SHL.
const SHIFT_LEFT: u8 = 4;
/// Operation field value of SHR.
const SHIFT_RIGHT: u8 = 5;
/// Operation field value of the undocumented alias of SHL.
const SHIFT_LEFT_ALIAS: u8 = 6;
/// Operation field value of SAR.
const SHIFT_ARITHMETIC_RIGHT: u8 = 7;

/// Operation field bit of the adjusts that selects the subtraction (AAS, DAS).
const ADJUST_SUBTRACT: u8 = 1;

/// Operation field bit of the bit control that is clear for the complement of the carry flag.
const FLAG_CONTROL_SET_OR_CLEAR: u8 = 0x01;
/// Opcode register field bit of the bit control that selects a set or a clear.
const FLAG_CONTROL_SET: u8 = 0x01;
/// Opcode register field bits of the bit control that select the flag.
const FLAG_CONTROL_SELECT: u8 = 0x06;
/// Flag selection of the carry flag.
const FLAG_CONTROL_CARRY: u8 = 0x00;
/// Flag selection of the interrupt flag.
const FLAG_CONTROL_INTERRUPT: u8 = 0x02;

/// Width of an ALU operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AluWidth {
    /// 8 bit operation.
    Byte,
    /// 16 bit operation.
    Word,
}

impl AluWidth {
    /// Returns the mask of the result bits.
    pub(super) fn mask(self) -> u16 {
        match self {
            AluWidth::Byte => 0x00FF,
            AluWidth::Word => 0xFFFF,
        }
    }

    /// Returns the sign bit.
    pub(super) fn sign(self) -> u16 {
        match self {
            AluWidth::Byte => 0x0080,
            AluWidth::Word => 0x8000,
        }
    }
}

/// Returns true when the low byte of a value holds an even number of set bits.
fn even_parity(value: u16) -> bool {
    (value as u8).count_ones().is_multiple_of(2)
}

/// Returns `flag` when `condition` holds, else 0.
pub(super) fn flag_if(condition: bool, flag: u16) -> u16 {
    if condition { flag } else { 0 }
}

/// Returns the sign, zero and parity flags of a result.
pub(super) fn result_flags(result: u16, width: AluWidth) -> u16 {
    flag_if(result & width.sign() != 0, SIGN_FLAG)
        | flag_if(result & width.mask() == 0, ZERO_FLAG)
        | flag_if(even_parity(result), PARITY_FLAG)
}

/// Returns the result and the arithmetic flags of `augend + addend + carry`.
pub(super) fn add(augend: u16, addend: u16, carry: bool, width: AluWidth) -> (u16, u16) {
    let mask = width.mask();
    let (augend, addend) = (augend & mask, addend & mask);
    let sum = u32::from(augend) + u32::from(addend) + u32::from(carry);
    let result = sum as u16 & mask;
    let flags = result_flags(result, width)
        | flag_if(sum > u32::from(mask), CARRY_FLAG)
        | flag_if(
            (augend ^ addend ^ result) & AUXILIARY_CARRY_BIT != 0,
            AUXILIARY_FLAG,
        )
        | flag_if(
            (augend ^ result) & (addend ^ result) & width.sign() != 0,
            OVERFLOW_FLAG,
        );
    (result, flags)
}

/// Returns the result and the arithmetic flags of `minuend - subtrahend - borrow`.
pub(super) fn subtract(minuend: u16, subtrahend: u16, borrow: bool, width: AluWidth) -> (u16, u16) {
    let mask = width.mask();
    let (minuend, subtrahend) = (minuend & mask, subtrahend & mask);
    let result = minuend
        .wrapping_sub(subtrahend)
        .wrapping_sub(u16::from(borrow))
        & mask;
    let flags = result_flags(result, width)
        | flag_if(
            u32::from(minuend) < u32::from(subtrahend) + u32::from(borrow),
            CARRY_FLAG,
        )
        | flag_if(
            (minuend ^ subtrahend ^ result) & AUXILIARY_CARRY_BIT != 0,
            AUXILIARY_FLAG,
        )
        | flag_if(
            (minuend ^ subtrahend) & (minuend ^ result) & width.sign() != 0,
            OVERFLOW_FLAG,
        );
    (result, flags)
}

/// Returns the result and the flags of `augend + addend` or `augend - addend`.
pub(super) fn add_or_subtract(
    augend: u16,
    addend: u16,
    subtract_selected: bool,
    width: AluWidth,
) -> (u16, u16) {
    if subtract_selected {
        subtract(augend, addend, false, width)
    } else {
        add(augend, addend, false, width)
    }
}

/// Returns the result and the flags of a logic operation. The carry, overflow and auxiliary
/// flags are clear.
fn logic(result: u16, width: AluWidth) -> (u16, u16) {
    let result = result & width.mask();
    (result, result_flags(result, width))
}

impl Intel286 {
    /// Latches an ALU result with the sign, zero and parity flags of the value at the operation
    /// width. The value is the SIGMA source from the next microword on. The sign of the result
    /// is the SIGN_RESULT source.
    pub(super) fn set_sigma(&mut self, value: u16, width: AluWidth) {
        self.set_sigma_with_flags(value, result_flags(value, width));
    }

    /// Latches an ALU result and its arithmetic flags and clears the SIGMA extension bit. The
    /// flags register keeps its value.
    pub(super) fn set_sigma_with_flags(&mut self, value: u16, flags: u16) {
        self.registers.sigma = value;
        self.registers.sigma_flags = flags & ARITHMETIC_FLAGS;
        self.registers.sigma_extension = false;
    }

    /// Latches a value in SIGMA and keeps the arithmetic flags of the last ALU function (PASS_B
    /// and {12}). The rule is fitted to the not taken exit of word 29B of the D8 memory forms.
    pub(super) fn pass_keeping_flags(&mut self, value: u16) {
        self.registers.sigma = value;
        self.registers.sigma_extension = false;
    }

    /// ADD: latches the sum of the operands in SIGMA. The flags register keeps its value. The sum
    /// has word width also in a byte instruction (`assumed`, [PRM] p.B-93).
    pub(super) fn alu_add(&mut self, left: u16, right: u16) {
        let (result, flags) = add(left, right, false, AluWidth::Word);
        self.set_sigma_with_flags(result, flags);
    }

    /// SUB: latches the difference of the operands in SIGMA. The flags register keeps its value.
    pub(super) fn alu_subtract(&mut self, left: u16, right: u16, width: AluWidth) {
        let (result, flags) = subtract(left, right, false, width);
        self.set_sigma_with_flags(result, flags);
    }

    /// ADD_CARRY_OF: latches the sum of the operands in SIGMA and sets the arithmetic flags of
    /// the addition with the overflow flag equal to the carry flag.
    ///
    /// The overflow flag is fitted: AAD (D5) shows it equal to the carry of the addition in
    /// every trace.
    pub(super) fn alu_add_carry_to_overflow(&mut self, left: u16, right: u16, width: AluWidth) {
        let (result, flags) = add(left, right, false, width);
        let flags = (flags & !OVERFLOW_FLAG) | flag_if(flags & CARRY_FLAG != 0, OVERFLOW_FLAG);
        self.set_sigma_with_flags(result, flags);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// STRING_STEP: latches the M-bus value plus the element size in SIGMA, minus the element
    /// size when the direction flag is set. The element is a byte or a word by the width of the
    /// instruction.
    pub(super) fn alu_string_step(&mut self, value: u16, width: AluWidth) {
        let step = match width {
            AluWidth::Byte => BYTE_ELEMENT_STEP,
            AluWidth::Word => WORD_ELEMENT_STEP,
        };
        let result = if self.registers.flags & DIRECTION_FLAG != 0 {
            value.wrapping_sub(step)
        } else {
            value.wrapping_add(step)
        };
        self.set_sigma(result, AluWidth::Word);
    }

    /// CMP: latches the difference of the operands in SIGMA and sets the arithmetic flags of the
    /// subtraction.
    pub(super) fn alu_compare(&mut self, left: u16, right: u16, width: AluWidth) {
        let (result, flags) = subtract(left, right, false, width);
        self.set_sigma_with_flags(result, flags);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// Returns true when the last ALU result was zero.
    pub(super) fn sigma_zero(&self) -> bool {
        self.registers.sigma_flags & ZERO_FLAG != 0
    }

    /// Returns true when the last ALU subtraction found the left operand less than the right
    /// one, both signed.
    pub(super) fn sigma_less(&self) -> bool {
        let flags = self.registers.sigma_flags;
        (flags & SIGN_FLAG != 0) != (flags & OVERFLOW_FLAG != 0)
    }

    /// Returns true when the last ALU subtraction found the left operand greater than the right
    /// one, both signed.
    pub(super) fn sigma_greater(&self) -> bool {
        !self.sigma_less() && !self.sigma_zero()
    }

    /// Returns true when the overflow flag is set.
    pub(super) fn overflow_flag(&self) -> bool {
        self.registers.flags & OVERFLOW_FLAG != 0
    }

    /// Returns true when the flags meet the condition field of the conditional jump: opcode
    /// bits 3 to 1 select the condition and bit 0 negates it.
    pub(super) fn instruction_condition(&self) -> bool {
        let flags = self.registers.flags;
        let flag = |mask: u16| flags & mask != 0;
        let field = self.current.opcode & CONDITION_FIELD_MASK;
        let condition = match field >> 1 {
            0 => flag(OVERFLOW_FLAG),
            1 => flag(CARRY_FLAG),
            2 => flag(ZERO_FLAG),
            3 => flag(CARRY_FLAG) || flag(ZERO_FLAG),
            4 => flag(SIGN_FLAG),
            5 => flag(PARITY_FLAG),
            6 => flag(SIGN_FLAG) != flag(OVERFLOW_FLAG),
            7 => flag(ZERO_FLAG) || (flag(SIGN_FLAG) != flag(OVERFLOW_FLAG)),
            _ => unreachable!("condition field wider than four bits"),
        };
        condition != (field & CONDITION_NEGATE != 0)
    }

    /// Returns true when the loop ends (JLOOPX): the last ALU result is zero, or the zero flag
    /// differs from the value that continues the loop. REPE continues on a set zero flag and
    /// REPNE on a clear one (`assumed`, [PRM] p.B-93). Without a repeat prefix bit 0 of the
    /// opcode selects the value, as for LOOPNE and LOOPE.
    pub(super) fn loop_exit_condition(&self) -> bool {
        let zero_flag = self.registers.flags & ZERO_FLAG != 0;
        let continue_value = match self.current.repeat {
            Some(RepeatPrefix::Equal) => true,
            Some(RepeatPrefix::NotEqual) => false,
            None => self.current.opcode & LOOP_ZERO_FLAG_SELECT != 0,
        };
        self.sigma_zero() || zero_flag != continue_value
    }

    /// Returns the width of the current instruction. WORD_MODE makes it a word.
    pub(super) fn instruction_width(&self) -> AluWidth {
        if self.current.word || self.word_mode {
            AluWidth::Word
        } else {
            AluWidth::Byte
        }
    }

    /// Returns SIGN_RESULT: FFFF when the last ALU result was negative, else 0000.
    pub(super) fn sign_result(&self) -> u16 {
        if self.registers.sigma_flags & SIGN_FLAG != 0 {
            0xFFFF
        } else {
            0x0000
        }
    }

    /// Replaces the arithmetic flags in `affected` with the bits of `flags`.
    pub(super) fn update_flags(&mut self, affected: u16, flags: u16) {
        self.registers.flags = (self.registers.flags & !affected) | (flags & affected);
    }

    /// Sets or clears ZF (SET_ZF and CLEAR_ZF).
    pub(super) fn write_zero_flag(&mut self, set: bool) {
        self.update_flags(ZERO_FLAG, flag_if(set, ZERO_FLAG));
    }

    /// Returns true when the carry flag is set.
    pub(super) fn carry_flag(&self) -> bool {
        self.registers.flags & CARRY_FLAG != 0
    }

    /// Returns the result and the flags of a binary operation of the operation field.
    fn binary_operation(
        &self,
        operation: u8,
        left: u16,
        right: u16,
        width: AluWidth,
    ) -> (u16, u16) {
        let carry = self.carry_flag();
        match operation {
            BINARY_ADD => add(left, right, false, width),
            BINARY_OR => logic(left | right, width),
            BINARY_ADD_WITH_CARRY => add(left, right, carry, width),
            BINARY_SUBTRACT_WITH_BORROW => subtract(left, right, carry, width),
            BINARY_AND => logic(left & right, width),
            BINARY_XOR => logic(left ^ right, width),
            BINARY_SUBTRACT | BINARY_COMPARE => subtract(left, right, false, width),
            _ => unreachable!("operation field wider than three bits"),
        }
    }

    /// BINARY_OP: runs the binary operation of the instruction on the M-bus and the R-bus
    /// operands and sets the arithmetic flags.
    pub(super) fn alu_binary(&mut self, left: u16, right: u16, width: AluWidth) {
        let (result, flags) = self.binary_operation(self.current.operation, left, right, width);
        self.set_sigma_with_flags(result, flags);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// CMP_TEST: compares the operands (CMP, operation field 7) or tests their common bits
    /// (TEST, all other values) and sets the arithmetic flags.
    pub(super) fn alu_compare_test(&mut self, left: u16, right: u16, width: AluWidth) {
        let operation = if self.current.operation == BINARY_COMPARE {
            BINARY_COMPARE
        } else {
            BINARY_AND
        };
        let (result, flags) = self.binary_operation(operation, left, right, width);
        self.set_sigma_with_flags(result, flags);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// UNARY_OP: INC, DEC, NOT or NEG of the low two bits of the operation field. INC and DEC
    /// keep the carry flag and NOT changes no flag.
    pub(super) fn alu_unary(&mut self, operand: u16, width: AluWidth) {
        let (result, affected, flags) = match self.current.operation & UNARY_OPERATION_MASK {
            UNARY_INCREMENT => {
                let (result, flags) = add(operand, 1, false, width);
                (result, ARITHMETIC_FLAGS & !CARRY_FLAG, flags)
            }
            UNARY_DECREMENT => {
                let (result, flags) = subtract(operand, 1, false, width);
                (result, ARITHMETIC_FLAGS & !CARRY_FLAG, flags)
            }
            UNARY_NOT => (!operand & width.mask(), 0, 0),
            _ => {
                let (result, flags) = subtract(0, operand, false, width);
                (result, ARITHMETIC_FLAGS, flags)
            }
        };
        self.set_sigma(result, width);
        self.update_flags(affected, flags);
    }

    /// SHIFT_ROTATE: shifts or rotates the operand by one bit with the operation of the
    /// operation field. The rotates change only the carry and the overflow flag. A left shift
    /// is the addition of the operand to itself and takes all flags from the adder. The right
    /// shifts set the auxiliary flag. These undefined flags are fitted to the shift files of the
    /// suite.
    pub(super) fn alu_shift_rotate(&mut self, operand: u16, width: AluWidth) {
        let mask = width.mask();
        let sign = width.sign();
        let operand = operand & mask;
        let carry = self.carry_flag();
        let top = operand & sign != 0;
        let bottom = operand & 1 != 0;
        let rotate_flags = |result: u16, carry_out: bool, overflow: bool| {
            (
                result,
                CARRY_FLAG | OVERFLOW_FLAG,
                flag_if(carry_out, CARRY_FLAG) | flag_if(overflow, OVERFLOW_FLAG),
            )
        };
        let right_shift_flags = |result: u16, overflow: bool| {
            (
                result,
                ARITHMETIC_FLAGS,
                result_flags(result, width)
                    | flag_if(bottom, CARRY_FLAG)
                    | flag_if(overflow, OVERFLOW_FLAG)
                    | AUXILIARY_FLAG,
            )
        };
        let (result, affected, flags) = match self.current.operation {
            SHIFT_ROTATE_LEFT => {
                let result = ((operand << 1) | u16::from(top)) & mask;
                rotate_flags(result, top, (result & sign != 0) != top)
            }
            SHIFT_ROTATE_RIGHT => {
                let result = (operand >> 1) | flag_if(bottom, sign);
                rotate_flags(
                    result,
                    bottom,
                    (result & sign != 0) != (result & (sign >> 1) != 0),
                )
            }
            SHIFT_ROTATE_CARRY_LEFT => {
                let result = ((operand << 1) | u16::from(carry)) & mask;
                rotate_flags(result, top, (result & sign != 0) != top)
            }
            SHIFT_ROTATE_CARRY_RIGHT => {
                let result = (operand >> 1) | flag_if(carry, sign);
                rotate_flags(result, bottom, carry != top)
            }
            SHIFT_RIGHT => right_shift_flags(operand >> 1, top),
            SHIFT_ARITHMETIC_RIGHT => right_shift_flags((operand >> 1) | (operand & sign), false),
            SHIFT_LEFT | SHIFT_LEFT_ALIAS => {
                let (result, flags) = add(operand, operand, false, width);
                (result, ARITHMETIC_FLAGS, flags)
            }
            _ => unreachable!("operation field wider than three bits"),
        };
        self.update_flags(affected, flags);
        self.set_sigma(result, width);
    }

    /// ASCII_ADJUST: AAA or AAS of the operation field on AX. TMP1C holds the original AX. The
    /// adder adds 6 to AL or subtracts 6 from it when the low digit needs a correction, else it
    /// adds 0. The sign, zero, parity and overflow flags come from this adder pass, fitted to
    /// AAA and AAS of the suite.
    pub(super) fn alu_ascii_adjust(&mut self, value: u16) {
        let original = self.registers.adjust_temporary;
        let adjust =
            original & LOW_NIBBLE > LARGEST_DIGIT || self.registers.flags & AUXILIARY_FLAG != 0;
        let subtract_selected = self.current.operation & ADJUST_SUBTRACT != 0;
        let correction = if adjust { DIGIT_CORRECTION } else { 0 };
        let (_, adder_flags) =
            add_or_subtract(original, correction, subtract_selected, AluWidth::Byte);
        let mut result = value;
        if adjust {
            result = if subtract_selected {
                result
                    .wrapping_sub(DIGIT_CORRECTION)
                    .wrapping_sub(HIGH_BYTE_INCREMENT)
            } else {
                result
                    .wrapping_add(DIGIT_CORRECTION)
                    .wrapping_add(HIGH_BYTE_INCREMENT)
            };
        }
        result &= ASCII_ADJUST_RESULT_MASK;
        let flags = flag_if(adjust, CARRY_FLAG | AUXILIARY_FLAG)
            | (adder_flags & (SIGN_FLAG | ZERO_FLAG | PARITY_FLAG | OVERFLOW_FLAG));
        self.set_sigma(result, AluWidth::Word);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// DECIMAL_ADJUST: DAA or DAS of the operation field on AL. TMP1C holds the original AL.
    /// The adder adds the total correction (00, 06, 60 or 66) to AL or subtracts it in one
    /// pass. The high digit correction depends on the original value and the carry flag. A
    /// carry or borrow of the low digit correction or a high digit correction sets the carry
    /// flag. The other flags come from the adder pass, fitted to DAA and DAS of the suite.
    pub(super) fn alu_decimal_adjust(&mut self, value: u16) {
        let subtract_selected = self.current.operation & ADJUST_SUBTRACT != 0;
        let byte_mask = AluWidth::Byte.mask();
        let original = self.registers.adjust_temporary & byte_mask;
        let mut correction = 0;
        let mut carry = false;
        if original & LOW_NIBBLE > LARGEST_DIGIT || self.registers.flags & AUXILIARY_FLAG != 0 {
            correction |= DIGIT_CORRECTION;
            let (_, low_flags) = add_or_subtract(
                original,
                DIGIT_CORRECTION,
                subtract_selected,
                AluWidth::Byte,
            );
            carry |= low_flags & CARRY_FLAG != 0;
        }
        if original > LARGEST_DECIMAL_BYTE || self.carry_flag() {
            correction |= HIGH_DIGIT_CORRECTION;
            carry = true;
        }
        let (result, adder_flags) = add_or_subtract(
            value & byte_mask,
            correction,
            subtract_selected,
            AluWidth::Byte,
        );
        let flags = flag_if(carry, CARRY_FLAG)
            | flag_if(correction & DIGIT_CORRECTION != 0, AUXILIARY_FLAG)
            | (adder_flags & (SIGN_FLAG | ZERO_FLAG | PARITY_FLAG | OVERFLOW_FLAG));
        self.set_sigma(result, AluWidth::Byte);
        self.update_flags(ARITHMETIC_FLAGS, flags);
    }

    /// AND: latches the word AND of the operands in SIGMA with the flags of a logic operation.
    /// The flags register keeps its value.
    pub(super) fn alu_and(&mut self, left: u16, right: u16) {
        let (result, flags) = logic(left & right, AluWidth::Word);
        self.set_sigma_with_flags(result, flags);
    }

    /// BIT_CONTROL: clears the TS bit of the machine status word for a 0F opcode (CLTS).
    /// Else it complements the carry flag when bit 0 of the operation field is clear, or it
    /// sets or clears the carry, the interrupt or the direction flag that the opcode register
    /// field selects. A clear of the interrupt flag holds the start of the next instruction for
    /// one clock.
    pub(super) fn alu_flag_control(&mut self) {
        if self.current.escape {
            self.registers.machine_status &= !TASK_SWITCHED;
            return;
        }
        if self.current.operation & FLAG_CONTROL_SET_OR_CLEAR == 0 {
            self.registers.flags ^= CARRY_FLAG;
            return;
        }
        let selection = self.current.opcode_register;
        let flag = match selection & FLAG_CONTROL_SELECT {
            FLAG_CONTROL_CARRY => CARRY_FLAG,
            FLAG_CONTROL_INTERRUPT => INTERRUPT_FLAG,
            _ => DIRECTION_FLAG,
        };
        if selection & FLAG_CONTROL_SET != 0 {
            self.registers.flags |= flag;
        } else {
            self.registers.flags &= !flag;
            if flag == INTERRUPT_FLAG {
                self.interrupt_clear_hold = true;
            }
        }
    }

    /// Loads the count register with the low 5 bits of a value (COUNT_LOAD).
    pub(super) fn load_shift_count(&mut self, value: u16) {
        self.registers.count_temporary = value & SHIFT_COUNT_MASK;
    }

    /// Loads the count register (LDCNTR).
    pub(super) fn load_count(&mut self, value: u16) {
        self.registers.count_temporary = value;
    }

    /// Decrements the count register.
    fn decrement_count(&mut self) {
        self.registers.count_temporary = self.registers.count_temporary.wrapping_sub(1);
    }

    /// Decrements the count register (COUNT_STEP). A count test in the next microword sees the
    /// count before the step. A repeated string with a count of 1 runs one element, and the
    /// zero test after the step of the words 155, 1A8, 31B and 32B needs the count before it.
    pub(super) fn count_step(&mut self) {
        self.count_before_step = self.registers.count_temporary;
        self.count_step_in_word = true;
        self.decrement_count();
    }

    /// Returns the count that a count test sees.
    fn tested_count(&self) -> u16 {
        if self.count_step_in_previous_word {
            self.count_before_step
        } else {
            self.registers.count_temporary
        }
    }

    /// Returns true when the count test sees `value`.
    pub(super) fn count_is(&self, value: u16) -> bool {
        self.tested_count() == value
    }

    /// Returns true when a repeated compare or scan takes its next element (JLOOPNI): the count
    /// is not zero and the zero flag is set for REPE, clear for REPNE.
    pub(super) fn repeat_continues(&self) -> bool {
        let zero_flag = self.registers.flags & ZERO_FLAG != 0;
        let continue_value = self.current.repeat == Some(RepeatPrefix::Equal);
        !self.count_is(0) && zero_flag == continue_value
    }

    /// Returns the M-bus register number that INDEXED_REG accesses and decrements the count
    /// register. The count register gives the MS or MD value of the register. A count beyond
    /// X0 stops the core and gives None.
    pub(super) fn indexed_register_number(&mut self) -> Option<usize> {
        let number = usize::from(self.registers.count_temporary);
        self.decrement_count();
        if number >= INDEXED_SOURCES.len() {
            self.unimplemented(UnimplementedPath::IndexedRegisterCount);
            return None;
        }
        Some(number)
    }

    /// ALU_ITERATE: repeats the microword while the count register is not zero and decrements
    /// it for every repetition. Returns true when the word repeats.
    pub(super) fn iterate_alu(&mut self) -> bool {
        if self.registers.count_temporary == 0 {
            return false;
        }
        self.decrement_count();
        self.stalled = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CpuState,
        intel286::tests::{HALT, RamHost, program, real_mode_state, run_state},
    };

    #[test]
    fn add_sets_carry_overflow_and_auxiliary() {
        let (result, flags) = add(0x7F, 0x01, false, AluWidth::Byte);
        assert_eq!(result, 0x80);
        assert_eq!(flags, OVERFLOW_FLAG | AUXILIARY_FLAG | SIGN_FLAG);
        let (result, flags) = add(0xFFFF, 0x0001, false, AluWidth::Word);
        assert_eq!(result, 0);
        assert_eq!(flags, CARRY_FLAG | AUXILIARY_FLAG | ZERO_FLAG | PARITY_FLAG);
    }

    #[test]
    fn subtract_with_borrow_sets_carry() {
        let (result, flags) = subtract(0x00, 0x00, true, AluWidth::Byte);
        assert_eq!(result, 0xFF);
        assert_ne!(flags & CARRY_FLAG, 0);
        assert_ne!(flags & SIGN_FLAG, 0);
    }

    #[test]
    fn rotate_through_carry_uses_the_old_carry() {
        let mut cpu = Intel286::new();
        cpu.current.operation = SHIFT_ROTATE_CARRY_LEFT;
        cpu.registers.flags = CARRY_FLAG;
        cpu.alu_shift_rotate(0x80, AluWidth::Byte);
        assert_eq!(cpu.registers.sigma, 0x01);
        assert!(cpu.carry_flag());
    }

    #[test]
    fn left_shift_takes_the_flags_of_the_adder() {
        let mut cpu = Intel286::new();
        cpu.current.operation = SHIFT_LEFT;
        cpu.alu_shift_rotate(0x48, AluWidth::Byte);
        assert_eq!(cpu.registers.sigma, 0x90);
        assert_eq!(
            cpu.registers.flags & ARITHMETIC_FLAGS,
            AUXILIARY_FLAG | OVERFLOW_FLAG | SIGN_FLAG | PARITY_FLAG
        );
    }

    #[test]
    fn right_shift_sets_the_auxiliary_flag() {
        let mut cpu = Intel286::new();
        cpu.current.operation = SHIFT_RIGHT;
        cpu.alu_shift_rotate(0x81, AluWidth::Byte);
        assert_eq!(cpu.registers.sigma, 0x40);
        assert_eq!(
            cpu.registers.flags & ARITHMETIC_FLAGS,
            AUXILIARY_FLAG | CARRY_FLAG | OVERFLOW_FLAG
        );
    }

    #[test]
    fn decimal_adjust_overflow_comes_from_the_total_correction() {
        let mut cpu = Intel286::new();
        cpu.registers.adjust_temporary = 0x7A;
        cpu.alu_decimal_adjust(0x7A);
        assert_eq!(cpu.registers.sigma, 0x80);
        assert_ne!(cpu.registers.flags & OVERFLOW_FLAG, 0);
        assert_ne!(cpu.registers.flags & AUXILIARY_FLAG, 0);
        assert!(!cpu.carry_flag());
    }

    #[test]
    fn ascii_adjust_flags_come_from_the_low_byte_correction() {
        let mut cpu = Intel286::new();
        cpu.registers.adjust_temporary = 0x00FA;
        cpu.alu_ascii_adjust(0x00FA);
        assert_eq!(cpu.registers.sigma, 0x0200);
        assert_eq!(
            cpu.registers.flags & ARITHMETIC_FLAGS,
            CARRY_FLAG | AUXILIARY_FLAG | ZERO_FLAG | PARITY_FLAG
        );
        cpu.registers.flags = 0;
        cpu.registers.adjust_temporary = 0x0085;
        cpu.alu_ascii_adjust(0x0085);
        assert_eq!(cpu.registers.sigma, 0x0005);
        assert_eq!(cpu.registers.flags & ARITHMETIC_FLAGS, SIGN_FLAG);
    }

    #[test]
    fn bit_control_selects_from_the_instruction_fields() {
        let mut cpu = Intel286::new();
        cpu.current.operation = 0b111;
        cpu.current.opcode_register = 0b101;
        cpu.alu_flag_control();
        assert_ne!(cpu.registers.flags & DIRECTION_FLAG, 0);
        cpu.current.opcode_register = 0b010;
        cpu.registers.flags |= INTERRUPT_FLAG;
        cpu.alu_flag_control();
        assert_eq!(cpu.registers.flags & INTERRUPT_FLAG, 0);
        assert!(cpu.interrupt_clear_hold);
        cpu.current.operation = 0b110;
        cpu.alu_flag_control();
        assert!(cpu.carry_flag());
    }

    #[test]
    fn shift_count_holds_five_bits() {
        let mut cpu = Intel286::new();
        cpu.load_shift_count(0x0021);
        assert!(cpu.count_is(1));
        assert!(cpu.iterate_alu());
        assert!(!cpu.iterate_alu());
    }

    #[test]
    fn indexed_register_counts_down() {
        let mut cpu = Intel286::new();
        cpu.load_count(6);
        assert_eq!(cpu.indexed_register_number(), Some(6));
        assert_eq!(cpu.indexed_register_number(), Some(5));
        assert!(cpu.count_is(4));
    }

    #[test]
    fn condition_field_selects_and_negates() {
        let mut cpu = Intel286::new();
        cpu.registers.flags = ZERO_FLAG;
        cpu.current.opcode = 0x74;
        assert!(cpu.instruction_condition());
        cpu.current.opcode = 0x75;
        assert!(!cpu.instruction_condition());
        cpu.registers.flags = SIGN_FLAG;
        cpu.current.opcode = 0x7C;
        assert!(cpu.instruction_condition());
        cpu.current.opcode = 0x7F;
        assert!(!cpu.instruction_condition());
    }

    #[test]
    fn signed_comparison_of_the_last_subtraction() {
        let mut cpu = Intel286::new();
        cpu.alu_subtract(0x8000, 0x0001, AluWidth::Word);
        assert!(cpu.sigma_less());
        cpu.alu_subtract(0x0002, 0x0001, AluWidth::Word);
        assert!(cpu.sigma_greater());
        cpu.alu_subtract(0x0002, 0x0002, AluWidth::Word);
        assert!(!cpu.sigma_greater() && !cpu.sigma_less() && cpu.sigma_zero());
    }

    #[test]
    fn clear_task_switched_clears_only_ts() {
        let code = program(&[&[0x0F, 0x06], &[0x0F, 0x01, 0xE0], &[HALT]]);
        let state = CpuState {
            msw: 0xFFFE,
            ..real_mode_state()
        };
        let cpu = run_state(&mut RamHost::new(&code), &state);
        assert_eq!(cpu.stop_reason(), None);
        assert_eq!(cpu.state().ax, 0xFFF6);
    }
}
