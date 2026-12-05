use super::I286;

impl I286 {
    #[inline(always)]
    pub(super) fn alu_add_byte(&mut self, dst: u8, src: u8) -> u8 {
        let result = dst as u32 + src as u32;
        self.flags.set_cf_byte(result);
        self.flags.set_of_add_byte(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_add_word(&mut self, dst: u16, src: u16) -> u16 {
        let result = dst as u32 + src as u32;
        self.flags.set_cf_word(result);
        self.flags.set_of_add_word(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_adc_byte(&mut self, dst: u8, src: u8, cf: u32) -> u8 {
        let result = dst as u32 + src as u32 + cf;
        self.flags.set_cf_byte(result);
        self.flags.set_of_add_byte(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_adc_word(&mut self, dst: u16, src: u16, cf: u32) -> u16 {
        let result = dst as u32 + src as u32 + cf;
        self.flags.set_cf_word(result);
        self.flags.set_of_add_word(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_sbb_byte(&mut self, dst: u8, src: u8, cf: u32) -> u8 {
        let result = (dst as u32).wrapping_sub(src as u32).wrapping_sub(cf);
        self.flags.set_cf_byte(result);
        self.flags.set_of_sub_byte(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_sbb_word(&mut self, dst: u16, src: u16, cf: u32) -> u16 {
        let result = (dst as u32).wrapping_sub(src as u32).wrapping_sub(cf);
        self.flags.set_cf_word(result);
        self.flags.set_of_sub_word(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_sub_byte(&mut self, dst: u8, src: u8) -> u8 {
        let result = (dst as u32).wrapping_sub(src as u32);
        self.flags.set_cf_byte(result);
        self.flags.set_of_sub_byte(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_sub_word(&mut self, dst: u16, src: u16) -> u16 {
        let result = (dst as u32).wrapping_sub(src as u32);
        self.flags.set_cf_word(result);
        self.flags.set_of_sub_word(result, src as u32, dst as u32);
        self.flags.set_af(result, src as u32, dst as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_or_byte(&mut self, dst: u8, src: u8) -> u8 {
        let result = dst | src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_or_word(&mut self, dst: u16, src: u16) -> u16 {
        let result = dst | src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_and_byte(&mut self, dst: u8, src: u8) -> u8 {
        let result = dst & src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_and_word(&mut self, dst: u16, src: u16) -> u16 {
        let result = dst & src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_xor_byte(&mut self, dst: u8, src: u8) -> u8 {
        let result = dst ^ src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_xor_word(&mut self, dst: u16, src: u16) -> u16 {
        let result = dst ^ src;
        self.flags.carry_val = 0;
        self.flags.overflow_val = 0;
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result as u32);
        result
    }

    #[inline(always)]
    pub(super) fn alu_inc_byte(&mut self, val: u8) -> u8 {
        let result = val as u32 + 1;
        self.flags.set_of_add_byte(result, 1, val as u32);
        self.flags.set_af(result, 1, val as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_inc_word(&mut self, val: u16) -> u16 {
        let result = val as u32 + 1;
        self.flags.set_of_add_word(result, 1, val as u32);
        self.flags.set_af(result, 1, val as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_dec_byte(&mut self, val: u8) -> u8 {
        let result = (val as u32).wrapping_sub(1);
        self.flags.set_of_sub_byte(result, 1, val as u32);
        self.flags.set_af(result, 1, val as u32);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_dec_word(&mut self, val: u16) -> u16 {
        let result = (val as u32).wrapping_sub(1);
        self.flags.set_of_sub_word(result, 1, val as u32);
        self.flags.set_af(result, 1, val as u32);
        self.flags.set_szpf_word(result);
        result as u16
    }

    #[inline(always)]
    pub(super) fn alu_neg_byte(&mut self, val: u8) -> u8 {
        let result = 0u32.wrapping_sub(val as u32);
        self.flags.carry_val = if val != 0 { 1 } else { 0 };
        self.flags.set_of_sub_byte(result, val as u32, 0);
        self.flags.set_af(result, val as u32, 0);
        self.flags.set_szpf_byte(result);
        result as u8
    }

    #[inline(always)]
    pub(super) fn alu_neg_word(&mut self, val: u16) -> u16 {
        let result = 0u32.wrapping_sub(val as u32);
        self.flags.carry_val = if val != 0 { 1 } else { 0 };
        self.flags.set_of_sub_word(result, val as u32, 0);
        self.flags.set_af(result, val as u32, 0);
        self.flags.set_szpf_word(result);
        result as u16
    }

    pub(super) fn alu_shl_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let result = if count < 8 {
            (val as u32) << count
        } else {
            0u32
        };
        self.flags.carry_val = if count <= 8 {
            ((val as u32) << (count - 1)) & 0x80
        } else {
            0
        };
        self.flags.overflow_val = (((result >> 7) & 1) ^ self.flags.cf_val()) * 0x80;
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result);
        result as u8
    }

    pub(super) fn alu_shl_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let result = if count < 16 {
            (val as u32) << count
        } else {
            0u32
        };
        self.flags.carry_val = if count <= 16 {
            ((val as u32) << (count - 1)) & 0x8000
        } else {
            0
        };
        self.flags.overflow_val = (((result >> 15) & 1) ^ self.flags.cf_val()) * 0x8000;
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result);
        result as u16
    }

    pub(super) fn alu_shr_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        self.flags.overflow_val = if count == 1 { val as u32 & 0x80 } else { 0 };
        let result = if count < 8 {
            self.flags.carry_val = ((val >> (count - 1)) & 1) as u32;
            val >> count
        } else {
            self.flags.carry_val = if count == 8 { (val >> 7) as u32 } else { 0 };
            0u8
        };
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result as u32);
        result
    }

    pub(super) fn alu_shr_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        self.flags.overflow_val = if count == 1 { val as u32 & 0x8000 } else { 0 };
        let result = if count < 16 {
            self.flags.carry_val = ((val >> (count - 1)) & 1) as u32;
            val >> count
        } else {
            self.flags.carry_val = if count == 16 { (val >> 15) as u32 } else { 0 };
            0u16
        };
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result as u32);
        result
    }

    pub(super) fn alu_sar_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        self.flags.overflow_val = 0;
        let signed = val as i8;
        let result = if count < 8 {
            self.flags.carry_val = ((signed >> (count - 1)) & 1) as u32;
            (signed >> count) as u8
        } else {
            self.flags.carry_val = if signed < 0 { 1 } else { 0 };
            (signed >> 7) as u8
        };
        self.flags.aux_val = 0;
        self.flags.set_szpf_byte(result as u32);
        result
    }

    pub(super) fn alu_sar_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        self.flags.overflow_val = 0;
        let signed = val as i16;
        let result = if count < 16 {
            self.flags.carry_val = ((signed >> (count - 1)) & 1) as u32;
            (signed >> count) as u16
        } else {
            self.flags.carry_val = if signed < 0 { 1 } else { 0 };
            (signed >> 15) as u16
        };
        self.flags.aux_val = 0;
        self.flags.set_szpf_word(result as u32);
        result
    }

    pub(super) fn alu_rol_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count & 7;
        if count == 0 {
            count = 8;
        }
        let result = val.rotate_left(count as u32);
        self.flags.carry_val = (result & 1) as u32;
        self.flags.overflow_val = ((result >> 7) ^ (result & 1)) as u32 * 0x80;
        result
    }

    pub(super) fn alu_rol_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count & 15;
        if count == 0 {
            count = 16;
        }
        let result = val.rotate_left(count as u32);
        self.flags.carry_val = (result & 1) as u32;
        self.flags.overflow_val = ((result >> 15) ^ (result & 1)) as u32 * 0x8000;
        result
    }

    pub(super) fn alu_ror_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count & 7;
        if count == 0 {
            count = 8;
        }
        let result = val.rotate_right(count as u32);
        self.flags.carry_val = ((result >> 7) & 1) as u32;
        self.flags.overflow_val = ((result ^ (result << 1)) & 0x80) as u32;
        result
    }

    pub(super) fn alu_ror_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count & 15;
        if count == 0 {
            count = 16;
        }
        let result = val.rotate_right(count as u32);
        self.flags.carry_val = ((result >> 15) & 1) as u32;
        self.flags.overflow_val = ((result ^ (result << 1)) & 0x8000) as u32;
        result
    }

    pub(super) fn alu_rcl_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count % 9;
        if count == 0 {
            count = 9;
        }
        let cf = self.flags.cf_val();
        let wide = (val as u32) | (cf << 8);
        let rotated = (wide << count) | (wide >> (9 - count));
        let result = rotated as u8;
        self.flags.carry_val = (rotated >> 8) & 1;
        self.flags.overflow_val = ((result as u32 >> 7) ^ self.flags.carry_val) * 0x80;
        result
    }

    pub(super) fn alu_rcl_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count % 17;
        if count == 0 {
            count = 17;
        }
        let cf = self.flags.cf_val();
        let wide = (val as u32) | (cf << 16);
        let rotated = (wide << count) | (wide >> (17 - count));
        let result = rotated as u16;
        self.flags.carry_val = (rotated >> 16) & 1;
        self.flags.overflow_val = ((result as u32 >> 15) ^ self.flags.carry_val) * 0x8000;
        result
    }

    pub(super) fn alu_rcr_byte(&mut self, val: u8, count: u8) -> u8 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count % 9;
        if count == 0 {
            count = 9;
        }
        let cf = self.flags.cf_val();
        let wide = (val as u32) | (cf << 8);
        let result = ((wide >> count) | (wide << (9 - count))) as u8;
        self.flags.carry_val = (wide >> (count - 1)) & 1;
        self.flags.overflow_val = ((result ^ (result << 1)) & 0x80) as u32;
        result
    }

    pub(super) fn alu_rcr_word(&mut self, val: u16, count: u8) -> u16 {
        let count = count & 0x1F;
        if count == 0 {
            return val;
        }
        let mut count = count % 17;
        if count == 0 {
            count = 17;
        }
        let cf = self.flags.cf_val();
        let wide = (val as u32) | (cf << 16);
        let result = ((wide >> count) | (wide << (17 - count))) as u16;
        self.flags.carry_val = (wide >> (count - 1)) & 1;
        self.flags.overflow_val = (result as u32 ^ ((result as u32) << 1)) & 0x8000;
        result
    }
}

/// Divides a signed dividend of `2 * width` bits by a signed divisor of `width` bits
/// (8 or 16) with the 80286 sign-magnitude divide. Returns the quotient and the
/// remainder, or `None` for a divide error.
///
/// The divide runs a restoring shift and subtract on the magnitudes in a partial
/// remainder of `width` bits. A bit shifted out of the partial remainder is lost.
/// The CPU checks only the magnitude quotient and accepts the most negative
/// quotient. Some dividends whose true quotient overflows therefore return a
/// quotient of 80h or 8000h. A Harris 80C286 shows this behavior.
pub(super) fn signed_divide(dividend: u32, divisor: u16, width: u32) -> Option<(u16, u16)> {
    let operand_mask = (1u32 << width) - 1;
    let sign_bit = 1u32 << (width - 1);
    let dividend_mask = if width == 16 {
        u32::MAX
    } else {
        (1u32 << (2 * width)) - 1
    };
    let dividend_negative = dividend & (sign_bit << width) != 0;
    let divisor_negative = u32::from(divisor) & sign_bit != 0;

    let dividend_magnitude = if dividend_negative {
        dividend.wrapping_neg() & dividend_mask
    } else {
        dividend & dividend_mask
    };
    let divisor_magnitude = if divisor_negative {
        u32::from(divisor).wrapping_neg() & operand_mask
    } else {
        u32::from(divisor) & operand_mask
    };

    let mut partial_remainder = dividend_magnitude >> width;
    let mut low_half = dividend_magnitude & operand_mask;
    if partial_remainder & sign_bit != 0 {
        return None;
    }

    let mut quotient = 0u32;
    for _ in 0..width {
        let incoming_bit = u32::from(low_half & sign_bit != 0);
        partial_remainder = ((partial_remainder << 1) | incoming_bit) & operand_mask;
        low_half = (low_half << 1) & operand_mask;
        quotient <<= 1;
        if partial_remainder >= divisor_magnitude {
            partial_remainder -= divisor_magnitude;
            quotient |= 1;
        }
    }

    let quotient_negative = dividend_negative != divisor_negative;
    if quotient > sign_bit || (quotient == sign_bit && !quotient_negative) {
        return None;
    }
    let quotient = if quotient_negative {
        quotient.wrapping_neg() & operand_mask
    } else {
        quotient
    };
    let remainder = if dividend_negative {
        partial_remainder.wrapping_neg() & operand_mask
    } else {
        partial_remainder
    };
    Some((quotient as u16, remainder as u16))
}

#[cfg(test)]
mod tests {
    use super::signed_divide;

    #[test]
    fn signed_divide_matches_exact_division() {
        assert_eq!(
            signed_divide(0xFFFF_FF9C, 0x0007, 16),
            Some((0xFFF2, 0xFFFE))
        );
        assert_eq!(
            signed_divide(0x0000_0064, 0xFFF9, 16),
            Some((0xFFF2, 0x0002))
        );
        assert_eq!(signed_divide(0xFF80, 0x01, 8), Some((0x80, 0x00)));
        assert_eq!(signed_divide(0x8000_0000, 0x0001, 16), None);
        assert_eq!(signed_divide(0x0080, 0x01, 8), None);
        assert_eq!(signed_divide(0x1234, 0x00, 8), None);
    }

    #[test]
    fn signed_divide_returns_most_negative_quotient_for_lost_remainder_bits() {
        assert_eq!(
            signed_divide(0x8000_7FFF, 0x7FFF, 16),
            Some((0x8000, 0xFFFF))
        );
        assert_eq!(
            signed_divide(0x7FFF_8001, 0x8001, 16),
            Some((0x8000, 0x0001))
        );
        assert_eq!(signed_divide(0x8C60, 0x67, 8), Some((0x80, 0xE0)));
        assert_eq!(signed_divide(0x63B9, 0xB9, 8), Some((0x80, 0x39)));
    }

    #[test]
    fn signed_divide_faults_when_the_dividend_magnitude_fills_the_high_half() {
        assert_eq!(signed_divide(0x8000_0000, 0x8000, 16), None);
    }
}
