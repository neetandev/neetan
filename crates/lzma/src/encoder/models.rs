//! Probability models and cached prices from the normal 7-Zip encoder.

/// The probability models for fixed LZMA properties.
pub(super) struct Models {
    pub(super) literals: [u16; 6144],
    pub(super) is_match: [[u16; 4]; 12],
    pub(super) is_repeat: [u16; 12],
    pub(super) repeat_first: [u16; 12],
    pub(super) repeat_second: [u16; 12],
    pub(super) repeat_third: [u16; 12],
    pub(super) short_repeat: [[u16; 4]; 12],
    pub(super) length: [u16; 512],
    pub(super) repeat_length: [u16; 512],
    pub(super) slots: [[u16; 64]; 4],
    pub(super) distances: [u16; 128],
    pub(super) alignment: [u16; 16],
}

impl Models {
    /// Set all probabilities to one half.
    pub(super) fn new() -> Self {
        Self {
            literals: [1024; 6144],
            is_match: [[1024; 4]; 12],
            is_repeat: [1024; 12],
            repeat_first: [1024; 12],
            repeat_second: [1024; 12],
            repeat_third: [1024; 12],
            short_repeat: [[1024; 4]; 12],
            length: [1024; 512],
            repeat_length: [1024; 512],
            slots: [[1024; 64]; 4],
            distances: [1024; 128],
            alignment: [1024; 16],
        }
    }
}

/// Cached prices with the reference refresh schedule.
pub(super) struct Prices {
    bits: [u32; 128],
    distance_table_size: usize,
    pub(super) lengths: [[u32; 272]; 4],
    pub(super) repeat_lengths: [[u32; 272]; 4],
    distances: [[u32; 128]; 4],
    slots: [[u32; 64]; 4],
    alignment: [u32; 16],
}

/// Calculate the distance slot with portable integer operations.
pub(super) fn distance_slot(distance: u32) -> usize {
    if distance < 2 {
        return distance as usize;
    }
    let shift = 30 - distance.leading_zeros();
    (shift * 2 + (distance >> shift)) as usize
}

impl Prices {
    /// Create the reference table of integer bit prices.
    pub(super) fn new(dictionary_size: u32) -> Self {
        let mut bits = [0; 128];
        for (index, price) in bits.iter_mut().enumerate() {
            let mut weight = ((index as u32) << 4) + 8;
            let mut bit_count = 0;
            for _ in 0..4 {
                weight *= weight;
                bit_count <<= 1;
                while weight >= 1 << 16 {
                    weight >>= 1;
                    bit_count += 1;
                }
            }
            *price = (11 << 4) - 15 - bit_count;
        }
        Self {
            bits,
            distance_table_size: ((32 - (dictionary_size - 1).leading_zeros()) * 2) as usize,
            lengths: [[0; 272]; 4],
            repeat_lengths: [[0; 272]; 4],
            distances: [[0; 128]; 4],
            slots: [[0; 64]; 4],
            alignment: [0; 16],
        }
    }

    /// Return the integer price of one modeled bit.
    #[inline(always)]
    pub(super) fn bit(&self, probability: u16, bit: u32) -> u32 {
        self.bits[((u32::from(probability) ^ (0_u32.wrapping_sub(bit) & 2047)) >> 4) as usize]
    }

    /// Return the price of a literal and its optional matched context.
    #[inline(always)]
    pub(super) fn literal(
        &self,
        models: &Models,
        previous: u8,
        byte: u8,
        matched: Option<u8>,
    ) -> u32 {
        let probabilities = &models.literals[usize::from(previous >> 5) * 768..];
        let mut symbol = u32::from(byte) | 256;
        let Some(matched) = matched else {
            let mut price = 0;
            while symbol >= 2 {
                let bit = symbol & 1;
                symbol >>= 1;
                price += self.bit(probabilities[symbol as usize], bit);
            }
            return price;
        };
        let mut match_byte = u32::from(matched);
        let mut offset = 256;
        let mut price = 0;
        while symbol < 65536 {
            match_byte <<= 1;
            price += self.bit(
                probabilities[(offset + (match_byte & offset) + (symbol >> 8)) as usize],
                (symbol >> 7) & 1,
            );
            symbol <<= 1;
            offset &= !(match_byte ^ symbol);
        }
        price
    }

    /// Return the selection price for a repeated distance.
    #[inline(always)]
    pub(super) fn repeat(
        &self,
        models: &Models,
        index: usize,
        state: usize,
        position_state: usize,
    ) -> u32 {
        if index == 0 {
            self.bit(models.repeat_first[state], 0)
                + self.bit(models.short_repeat[state][position_state], 1)
        } else {
            self.bit(models.repeat_first[state], 1)
                + if index == 1 {
                    self.bit(models.repeat_second[state], 0)
                } else {
                    self.bit(models.repeat_second[state], 1)
                        + self.bit(models.repeat_third[state], (index - 2) as u32)
                }
        }
    }

    /// Return the complete selection price for repeated distance zero.
    pub(super) fn repeat_zero(&self, models: &Models, state: usize, position_state: usize) -> u32 {
        self.bit(models.is_match[state][position_state], 1)
            + self.bit(models.is_repeat[state], 1)
            + self.repeat(models, 0, state, position_state)
    }

    /// Return the selection price for a one-byte repeated match.
    pub(super) fn short_repeat(&self, models: &Models, state: usize, position_state: usize) -> u32 {
        self.bit(models.repeat_first[state], 0)
            + self.bit(models.short_repeat[state][position_state], 0)
    }

    /// Return a cached distance price for a match length.
    pub(super) fn distance(&self, distance: u32, length: usize) -> u32 {
        self.distance_with_slot(distance, length, distance_slot(distance))
    }

    /// Return a distance price with the slot retained by the match loop.
    #[inline(always)]
    pub(super) fn distance_with_slot(&self, distance: u32, length: usize, slot: usize) -> u32 {
        let length_state = (length - 2).min(3);
        if distance < 128 {
            self.distances[length_state][distance as usize]
        } else {
            self.slots[length_state][slot] + self.alignment[(distance & 15) as usize]
        }
    }

    /// Calculate paired leaves from a shared tree path.
    fn paired_prices(&self, probabilities: &[u16], parent: usize, start: u32) -> [u32; 2] {
        let mut symbol = parent;
        let mut price = start;
        while symbol >= 2 {
            let bit = (symbol & 1) as u32;
            symbol >>= 1;
            price += self.bit(probabilities[symbol], bit);
        }
        [
            price + self.bit(probabilities[parent], 0),
            price + self.bit(probabilities[parent], 1),
        ]
    }

    /// Refresh distance and alignment prices with shared tree paths.
    pub(super) fn update_distances(&mut self, models: &Models) {
        for value in 0..8 {
            let mut symbol = 1;
            let mut price = 0;
            for shift in 0..3 {
                let bit = (value >> shift) & 1;
                price += self.bit(models.alignment[symbol], bit as u32);
                symbol = symbol * 2 + bit;
            }
            self.alignment[value] = price + self.bit(models.alignment[symbol], 0);
            self.alignment[value + 8] = price + self.bit(models.alignment[symbol], 1);
        }
        let mut temporary = [0; 128];
        for value in 2..64 {
            let slot = distance_slot(value as u32);
            let bits = slot / 2 - 1;
            let base = (2 | (slot & 1)) << bits;
            let probabilities = &models.distances[base * 2..];
            let mut symbol = 1;
            let mut price = 0;
            for shift in 0..bits {
                let bit = (value >> shift) & 1;
                price += self.bit(probabilities[symbol], bit as u32);
                symbol = symbol * 2 + bit;
            }
            temporary[base + value] = price + self.bit(probabilities[symbol], 0);
            temporary[base + value + (1 << bits)] = price + self.bit(probabilities[symbol], 1);
        }
        for length_state in 0..4 {
            for slot in 0..self.distance_table_size / 2 {
                let prices = self.paired_prices(&models.slots[length_state], slot + 32, 0);
                let extra = if slot >= 7 {
                    ((slot - 5) as u32) << 4
                } else {
                    0
                };
                self.slots[length_state][slot * 2] = prices[0] + extra;
                self.slots[length_state][slot * 2 + 1] = prices[1] + extra;
            }
            self.distances[length_state][..4].copy_from_slice(&self.slots[length_state][..4]);
            for distance in (4..128).step_by(2) {
                let price = self.slots[length_state][distance_slot(distance as u32)];
                self.distances[length_state][distance] = price + temporary[distance];
                self.distances[length_state][distance + 1] = price + temporary[distance + 1];
            }
        }
    }

    /// Refresh length prices with shared paths and shared high symbols.
    pub(super) fn update_lengths(&mut self, models: &Models, repeat: bool) {
        let probabilities = if repeat {
            &models.repeat_length
        } else {
            &models.length
        };
        let low = self.bit(probabilities[0], 0);
        let high = self.bit(probabilities[0], 1);
        let middle = high + self.bit(probabilities[8], 0);
        let high = high + self.bit(probabilities[8], 1);
        let mut prices = [[0; 32]; 4];
        for (position_state, prices) in prices.iter_mut().enumerate() {
            for offset in [0, 8] {
                let models = &probabilities[position_state * 16 + offset..];
                let start = if offset == 0 { low } else { middle };
                for symbol in (0..8).step_by(2) {
                    let price = start
                        + self.bit(models[1], (symbol >> 2) as u32)
                        + self.bit(models[2 + (symbol >> 2)], ((symbol >> 1) & 1) as u32);
                    prices[offset + symbol] = price + self.bit(models[4 + (symbol >> 1)], 0);
                    prices[offset + symbol + 1] = price + self.bit(models[4 + (symbol >> 1)], 1);
                }
            }
        }
        for symbol in (0..8).rev() {
            let pair = self.paired_prices(&probabilities[256..], symbol + 128, high);
            prices[0][16 + symbol * 2..18 + symbol * 2].copy_from_slice(&pair);
        }
        let high_prices: [u32; 16] = prices[0][16..32].try_into().unwrap();
        for row in &mut prices[1..] {
            row[16..32].copy_from_slice(&high_prices);
        }
        let destination = if repeat {
            &mut self.repeat_lengths
        } else {
            &mut self.lengths
        };
        for (destination, prices) in destination.iter_mut().zip(prices) {
            destination[..31].copy_from_slice(&prices[..31]);
        }
    }
}
