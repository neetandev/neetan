//! The 7-Zip range encoder with borrowed output.

use crate::ErrorKind;

/// State for range encoding and delayed carry bytes.
pub(super) struct RangeEncoder {
    range: u32,
    low: u64,
    cache: u8,
    cache_size: usize,
    pub(super) output_position: usize,
}

impl RangeEncoder {
    /// Create an empty range encoder.
    pub(super) fn new() -> Self {
        Self {
            range: u32::MAX,
            low: 0,
            cache: 0,
            cache_size: 0,
            output_position: 0,
        }
    }

    /// Write one byte within the output limit.
    fn write(&mut self, output: &mut [u8], byte: u8) -> Result<(), ErrorKind> {
        let destination = output
            .get_mut(self.output_position)
            .ok_or(ErrorKind::OutputTooSmall)?;
        *destination = byte;
        self.output_position += 1;
        Ok(())
    }

    /// Resolve a carry and shift the low register by one byte.
    #[inline(never)]
    fn shift_low(&mut self, output: &mut [u8]) -> Result<(), ErrorKind> {
        let low = self.low as u32;
        let high = (self.low >> 32) as u8;
        self.low = u64::from(low << 8);
        if low < 0xFF00_0000 || high != 0 {
            self.write(output, self.cache.wrapping_add(high))?;
            self.cache = (low >> 24) as u8;
            while self.cache_size != 0 {
                self.write(output, high.wrapping_add(255))?;
                self.cache_size -= 1;
            }
        } else {
            self.cache_size += 1;
        }
        Ok(())
    }

    /// Normalize a local range register after a bit.
    #[inline(always)]
    fn normalize(&mut self, output: &mut [u8], range: &mut u32) -> Result<(), ErrorKind> {
        if *range < 1 << 24 {
            *range <<= 8;
            self.shift_low(output)?;
        }
        Ok(())
    }

    /// Encode one bit with the reference integer masks.
    #[inline(always)]
    fn bit_with_range(
        &mut self,
        output: &mut [u8],
        range: &mut u32,
        probability: &mut u16,
        bit: u32,
    ) -> Result<(), ErrorKind> {
        let weight = u32::from(*probability);
        let bound = (*range >> 11) * weight;
        let mask = 0_u32.wrapping_sub(bit);
        *range = (*range & mask) - (bound & mask);
        self.low += u64::from(bound & mask);
        let mask = bit.wrapping_sub(1);
        *range += bound & mask;
        let target = (mask & (2048 - 31)) + 31;
        *probability = (weight as i32 + ((target as i32 - weight as i32) >> 5)) as u16;
        self.normalize(output, range)
    }

    /// Encode one bit and update its probability.
    #[inline(always)]
    pub(super) fn bit(
        &mut self,
        output: &mut [u8],
        probability: &mut u16,
        bit: u32,
    ) -> Result<(), ErrorKind> {
        let mut range = self.range;
        self.bit_with_range(output, &mut range, probability, bit)?;
        self.range = range;
        Ok(())
    }

    /// Encode a normal bit tree.
    pub(super) fn tree(
        &mut self,
        output: &mut [u8],
        probabilities: &mut [u16],
        bits: usize,
        value: u32,
    ) -> Result<(), ErrorKind> {
        let mut range = self.range;
        let mut symbol = 1;
        for shift in (0..bits).rev() {
            let bit = (value >> shift) & 1;
            self.bit_with_range(output, &mut range, &mut probabilities[symbol], bit)?;
            symbol = (symbol << 1) | bit as usize;
        }
        self.range = range;
        Ok(())
    }

    /// Encode a tree with the least significant bit first.
    pub(super) fn reverse_tree(
        &mut self,
        output: &mut [u8],
        probabilities: &mut [u16],
        bits: usize,
        value: u32,
    ) -> Result<(), ErrorKind> {
        let mut range = self.range;
        let mut symbol = 1;
        for shift in 0..bits {
            let bit = (value >> shift) & 1;
            self.bit_with_range(output, &mut range, &mut probabilities[symbol], bit)?;
            symbol = (symbol << 1) | bit as usize;
        }
        self.range = range;
        Ok(())
    }

    /// Encode bits without probability models.
    pub(super) fn direct(
        &mut self,
        output: &mut [u8],
        bits: usize,
        value: u32,
    ) -> Result<(), ErrorKind> {
        let mut range = self.range;
        for shift in (0..bits).rev() {
            range >>= 1;
            if (value >> shift) & 1 != 0 {
                self.low += u64::from(range);
            }
            self.normalize(output, &mut range)?;
        }
        self.range = range;
        Ok(())
    }

    /// Encode a literal with an optional matched context.
    pub(super) fn literal(
        &mut self,
        output: &mut [u8],
        probabilities: &mut [u16],
        byte: u8,
        matched: Option<u8>,
    ) -> Result<(), ErrorKind> {
        let mut range = self.range;
        let mut symbol = u32::from(byte) | 256;
        let Some(matched) = matched else {
            while symbol < 65536 {
                let index = (symbol >> 8) as usize;
                let bit = (symbol >> 7) & 1;
                symbol <<= 1;
                self.bit_with_range(output, &mut range, &mut probabilities[index], bit)?;
            }
            self.range = range;
            return Ok(());
        };
        let mut match_byte = u32::from(matched);
        let mut offset = 256;
        while symbol < 65536 {
            match_byte <<= 1;
            let index = offset + (match_byte & offset) + (symbol >> 8);
            let bit = (symbol >> 7) & 1;
            symbol <<= 1;
            offset &= !(match_byte ^ symbol);
            self.bit_with_range(output, &mut range, &mut probabilities[index as usize], bit)?;
        }
        self.range = range;
        Ok(())
    }

    /// Encode a match length with the reference model layout.
    pub(super) fn length(
        &mut self,
        output: &mut [u8],
        probabilities: &mut [u16; 512],
        length: usize,
        position_state: usize,
    ) -> Result<(), ErrorKind> {
        let mut symbol = length - 2;
        let mut range = self.range;
        let mut offset = 0;
        if symbol >= 8 {
            self.bit_with_range(output, &mut range, &mut probabilities[0], 1)?;
            offset = 8;
            if symbol >= 16 {
                self.bit_with_range(output, &mut range, &mut probabilities[8], 1)?;
                self.range = range;
                return self.literal(output, &mut probabilities[256..], (symbol - 16) as u8, None);
            }
            symbol -= 8;
        }
        self.bit_with_range(output, &mut range, &mut probabilities[offset], 0)?;
        let probabilities = &mut probabilities[position_state * 16 + offset..];
        let bit = (symbol >> 2) as u32;
        self.bit_with_range(output, &mut range, &mut probabilities[1], bit)?;
        let mut node = 2 + bit as usize;
        let bit = ((symbol >> 1) & 1) as u32;
        self.bit_with_range(output, &mut range, &mut probabilities[node], bit)?;
        node = node * 2 + bit as usize;
        self.bit_with_range(
            output,
            &mut range,
            &mut probabilities[node],
            (symbol & 1) as u32,
        )?;
        self.range = range;
        Ok(())
    }

    /// Flush the five final range bytes.
    pub(super) fn finish(&mut self, output: &mut [u8]) -> Result<(), ErrorKind> {
        for _ in 0..5 {
            self.shift_low(output)?;
        }
        Ok(())
    }
}
