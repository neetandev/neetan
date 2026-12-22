//! Coding of the code lengths in the header of a dynamic block.

use crate::{
    bit_writer::BitWriter,
    format::{
        CODE_LENGTH_ORDER, CODE_LENGTH_SYMBOL_COUNT, MAXIMUM_CODE_LENGTH_CODE_LENGTH,
        MAXIMUM_DECLARED_LITERAL_LENGTH_CODES,
    },
    huffman::{assign_codes, compute_code_lengths},
    symbols::{CodeLengths, USED_DISTANCE_CODES},
};

/// Largest number of code lengths of a header.
const MAXIMUM_LENGTH_COUNT: usize = MAXIMUM_DECLARED_LITERAL_LENGTH_CODES + USED_DISTANCE_CODES;

/// Smallest number of declared literal/length codes.
const MINIMUM_LITERAL_LENGTH_CODES: usize = 257;

/// Smallest number of declared codes of the code length alphabet.
const MINIMUM_CODE_LENGTH_CODES: usize = 4;

/// Symbol that repeats the previous code length 3 to 6 times.
const REPEAT_PREVIOUS: usize = 16;

/// Symbol for 3 to 10 zeros.
const SHORT_ZERO_RUN: usize = 17;

/// Symbol for 11 to 138 zeros.
const LONG_ZERO_RUN: usize = 18;

/// Smallest repeat count of the symbols 16, 17 and 18.
const REPEAT_BASE: [usize; 3] = [3, 3, 11];

/// Largest repeat count of the symbols 16, 17 and 18.
const REPEAT_LIMIT: [usize; 3] = [6, 10, 138];

/// Number of extra bits of the symbols 16, 17 and 18.
const REPEAT_EXTRA_BITS: [u32; 3] = [2, 3, 7];

/// Number of repeat counts below the largest one that a choice of a run tries. The rest of the run
/// never needs more to reach a repeat of its own.
const TRIED_SHORTER_REPEATS: usize = 3;

/// Prices of the code length symbols that favor long runs.
const FIRST_PRICES: [u32; CODE_LENGTH_SYMBOL_COUNT] = {
    let mut prices = [1; CODE_LENGTH_SYMBOL_COUNT];
    prices[REPEAT_PREVIOUS] = 0;
    prices[SHORT_ZERO_RUN] = 0;
    prices[LONG_ZERO_RUN] = 0;
    prices
};

/// Symbol of the code length alphabet with the number of code lengths that it covers.
#[derive(Clone, Copy, Default)]
struct RunSymbol {
    /// The symbol.
    symbol: u8,
    /// Number of covered code lengths.
    covered: u8,
}

/// Header of a dynamic block in its shortest form.
pub(crate) struct DynamicHeader {
    /// Number of declared literal/length codes.
    literal_length_count: usize,
    /// Number of declared distance codes.
    distance_count: usize,
    /// Symbols of the coded code lengths.
    symbols: [RunSymbol; MAXIMUM_LENGTH_COUNT],
    /// Number of entries of `symbols`.
    symbol_count: usize,
    /// Code lengths of the code length alphabet.
    code_lengths: [u8; CODE_LENGTH_SYMBOL_COUNT],
    /// Number of declared codes of the code length alphabet.
    code_length_count: usize,
    /// Number of bits of the header without the block type.
    bits: u32,
}

impl DynamicHeader {
    /// Chooses the coding of the code lengths.
    pub(crate) fn new(code_lengths: &CodeLengths) -> Self {
        let literal_length_count =
            used_length(&code_lengths.literal_length).max(MINIMUM_LITERAL_LENGTH_CODES);
        let distance_count = used_length(&code_lengths.distance).max(1);
        let mut lengths = [0u8; MAXIMUM_LENGTH_COUNT];
        let lengths = &mut lengths[..literal_length_count + distance_count];
        lengths[..literal_length_count]
            .copy_from_slice(&code_lengths.literal_length[..literal_length_count]);
        lengths[literal_length_count..].copy_from_slice(&code_lengths.distance[..distance_count]);

        // The second choice uses the code of the first one. More rounds give almost no gain.
        let first = Self::with_prices(lengths, literal_length_count, &FIRST_PRICES);
        let second = Self::with_prices(lengths, literal_length_count, &first.prices());
        if second.bits < first.bits {
            second
        } else {
            first
        }
    }

    /// Codes `lengths` with the cheapest symbols for `prices`.
    fn with_prices(
        lengths: &[u8],
        literal_length_count: usize,
        prices: &[u32; CODE_LENGTH_SYMBOL_COUNT],
    ) -> Self {
        let mut header = Self {
            literal_length_count,
            distance_count: lengths.len() - literal_length_count,
            symbols: [RunSymbol::default(); MAXIMUM_LENGTH_COUNT],
            symbol_count: 0,
            code_lengths: [0; CODE_LENGTH_SYMBOL_COUNT],
            code_length_count: 0,
            bits: 0,
        };
        header.choose_runs(lengths, prices);
        header.build_code();
        header
    }

    /// Returns the number of bits of each symbol of the code length alphabet.
    fn prices(&self) -> [u32; CODE_LENGTH_SYMBOL_COUNT] {
        self.code_lengths.map(|length| match length {
            0 => MAXIMUM_CODE_LENGTH_CODE_LENGTH as u32,
            1..=u8::MAX => u32::from(length),
        })
    }

    /// Returns the number of bits of the header without the block type.
    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    /// Finds the cheapest sequence of symbols for `lengths`.
    fn choose_runs(&mut self, lengths: &[u8], prices: &[u32; CODE_LENGTH_SYMBOL_COUNT]) {
        let mut costs = [0u32; MAXIMUM_LENGTH_COUNT + 1];
        let mut choices = [RunSymbol::default(); MAXIMUM_LENGTH_COUNT];
        let mut run = 0;
        for index in (0..lengths.len()).rev() {
            let length = lengths[index];
            run = if lengths.get(index + 1) == Some(&length) {
                run + 1
            } else {
                1
            };
            let mut cost = costs[index + 1] + prices[usize::from(length)];
            let mut choice = RunSymbol {
                symbol: length,
                covered: 1,
            };
            let repeats_previous = index > 0 && lengths[index - 1] == length;
            for (kind, is_usable) in [repeats_previous, length == 0, length == 0]
                .into_iter()
                .enumerate()
            {
                let largest = REPEAT_LIMIT[kind].min(run);
                if !is_usable || largest < REPEAT_BASE[kind] {
                    continue;
                }
                let symbol = REPEAT_PREVIOUS + kind;
                let price = prices[symbol] + REPEAT_EXTRA_BITS[kind];
                let smallest = (largest - TRIED_SHORTER_REPEATS).max(REPEAT_BASE[kind]);
                for covered in smallest..=largest {
                    let candidate = costs[index + covered] + price;
                    if candidate <= cost {
                        cost = candidate;
                        choice = RunSymbol {
                            symbol: symbol as u8,
                            covered: covered as u8,
                        };
                    }
                }
            }
            costs[index] = cost;
            choices[index] = choice;
        }

        let mut index = 0;
        while index < lengths.len() {
            self.symbols[self.symbol_count] = choices[index];
            self.symbol_count += 1;
            index += usize::from(choices[index].covered);
        }
    }

    /// Builds the code of the chosen symbols and computes the size of the header.
    ///
    /// The code is complete because the code lengths of a valid block need at least two symbols.
    fn build_code(&mut self) {
        let mut counts = [0u32; CODE_LENGTH_SYMBOL_COUNT];
        for entry in &self.symbols[..self.symbol_count] {
            counts[usize::from(entry.symbol)] += 1;
        }
        compute_code_lengths(
            &counts,
            MAXIMUM_CODE_LENGTH_CODE_LENGTH,
            &mut self.code_lengths,
        );
        self.code_length_count = CODE_LENGTH_ORDER
            .iter()
            .rposition(|&symbol| self.code_lengths[usize::from(symbol)] != 0)
            .map_or(0, |index| index + 1)
            .max(MINIMUM_CODE_LENGTH_CODES);
        self.bits = 5 + 5 + 4 + 3 * self.code_length_count as u32;
        for entry in &self.symbols[..self.symbol_count] {
            let symbol = usize::from(entry.symbol);
            self.bits += u32::from(self.code_lengths[symbol]);
            if symbol >= REPEAT_PREVIOUS {
                self.bits += REPEAT_EXTRA_BITS[symbol - REPEAT_PREVIOUS];
            }
        }
    }

    /// Writes the header behind the block type.
    pub(crate) fn write(&self, writer: &mut BitWriter) {
        writer.write(
            (self.literal_length_count - MINIMUM_LITERAL_LENGTH_CODES) as u32,
            5,
        );
        writer.write((self.distance_count - 1) as u32, 5);
        writer.write(
            (self.code_length_count - MINIMUM_CODE_LENGTH_CODES) as u32,
            4,
        );
        for &symbol in &CODE_LENGTH_ORDER[..self.code_length_count] {
            writer.write(u32::from(self.code_lengths[usize::from(symbol)]), 3);
        }
        let mut codes = [0u16; CODE_LENGTH_SYMBOL_COUNT];
        assign_codes(&self.code_lengths, &mut codes);
        for entry in &self.symbols[..self.symbol_count] {
            let symbol = usize::from(entry.symbol);
            writer.write(
                u32::from(codes[symbol]),
                u32::from(self.code_lengths[symbol]),
            );
            if symbol >= REPEAT_PREVIOUS {
                let kind = symbol - REPEAT_PREVIOUS;
                writer.write(
                    (usize::from(entry.covered) - REPEAT_BASE[kind]) as u32,
                    REPEAT_EXTRA_BITS[kind],
                );
            }
        }
    }
}

/// Returns the number of code lengths up to the last one that is not 0.
fn used_length(code_lengths: &[u8]) -> usize {
    code_lengths
        .iter()
        .rposition(|&length| length != 0)
        .map_or(0, |index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bit_reader::BitReader, symbols::SymbolCounts, test_data::Random};

    /// Reads a header like the decoder and returns the declared counts and the code lengths.
    fn read(input: &[u8]) -> (usize, usize, Vec<u8>, usize) {
        let mut reader = BitReader::new(input);
        let literal_length_count = reader.read(5).unwrap() as usize + 257;
        let distance_count = reader.read(5).unwrap() as usize + 1;
        let code_length_count = reader.read(4).unwrap() as usize + 4;
        let mut code_code_lengths = [0; CODE_LENGTH_SYMBOL_COUNT];
        for &symbol in &CODE_LENGTH_ORDER[..code_length_count] {
            code_code_lengths[usize::from(symbol)] = reader.read(3).unwrap() as u8;
        }
        let mut codes = [0; CODE_LENGTH_SYMBOL_COUNT];
        assign_codes(&code_code_lengths, &mut codes);
        let mut bits = 14 + 3 * code_length_count;
        let mut code_lengths: Vec<u8> = Vec::new();
        while code_lengths.len() < literal_length_count + distance_count {
            let (mut code, mut length) = (0, 0);
            let symbol = loop {
                code |= (reader.read(1).unwrap() as u16) << length;
                length += 1;
                let position = (0..CODE_LENGTH_SYMBOL_COUNT)
                    .find(|&symbol| code_code_lengths[symbol] == length && codes[symbol] == code);
                if let Some(symbol) = position {
                    break symbol;
                }
            };
            bits += usize::from(length);
            if symbol < REPEAT_PREVIOUS {
                code_lengths.push(symbol as u8);
                continue;
            }
            let kind = symbol - REPEAT_PREVIOUS;
            let value = if kind == 0 {
                *code_lengths.last().unwrap()
            } else {
                0
            };
            let count = REPEAT_BASE[kind] + reader.read(REPEAT_EXTRA_BITS[kind]).unwrap() as usize;
            bits += REPEAT_EXTRA_BITS[kind] as usize;
            code_lengths.extend(vec![value; count]);
        }
        (literal_length_count, distance_count, code_lengths, bits)
    }

    fn check(code_lengths: &CodeLengths) -> DynamicHeader {
        let header = DynamicHeader::new(code_lengths);
        let mut output = [0; 400];
        let mut writer = BitWriter::new(&mut output);
        header.write(&mut writer);
        assert_eq!(writer.bit_position(), u64::from(header.bits()));
        writer.finish();

        let (literal_length_count, distance_count, lengths, bits) = read(&output);
        assert_eq!(bits, header.bits() as usize);
        assert_eq!(lengths.len(), literal_length_count + distance_count);
        let (literal_length, distance) = lengths.split_at(literal_length_count);
        let (used, unused) = code_lengths.literal_length.split_at(literal_length_count);
        assert_eq!(literal_length, used);
        assert!(unused.iter().all(|&length| length == 0));
        assert!(literal_length_count == 257 || used.last() != Some(&0));
        let (used, unused) = code_lengths.distance.split_at(distance_count);
        assert_eq!(distance, used);
        assert!(unused.iter().all(|&length| length == 0));
        assert!(distance_count == 1 || used.last() != Some(&0));
        header
    }

    #[test]
    fn random_code_lengths() {
        let mut random = Random::new(21);
        for round in 0..400 {
            let mut counts = SymbolCounts::EMPTY;
            for _ in 0..1 + random.below(300) {
                let symbol = random.below(286);
                counts.literal_length[symbol] += 1 + random.below(50) as u32;
            }
            for _ in 0..round % 31 {
                counts.distance[random.below(30)] += 1 + random.below(50) as u32;
            }
            check(&counts.code_lengths());
        }
    }

    #[test]
    fn smallest_header() {
        // The code lengths are 97 zeros, a one, 158 zeros, a one and the distance code of zero.
        let mut counts = SymbolCounts::EMPTY;
        counts.literal_length[97] = 5;
        let header = check(&counts.code_lengths());
        let symbols: Vec<(u8, u8)> = header.symbols[..header.symbol_count]
            .iter()
            .map(|entry| (entry.symbol, entry.covered))
            .collect();
        assert_eq!(symbols.len(), 6);
        assert_eq!(symbols[0], (18, 97));
        assert_eq!(symbols[1], (1, 1));
        assert_eq!(symbols[2].1 + symbols[3].1, 158);
        assert_eq!(symbols[4..], [(1, 1), (0, 1)]);
        // Three code lengths of the alphabet need codes, the symbol 1 is the last one.
        assert_eq!(header.code_length_count, 18);
        assert_eq!(header.bits(), 14 + 18 * 3 + 6 * 2 - 3 + 3 * 7);
    }

    #[test]
    fn runs_of_every_length() {
        for run in 1..=280 {
            for value in [0, 1, 9] {
                let mut lengths = vec![8; 286 + 30];
                lengths[1..=run].fill(value);
                let first = DynamicHeader::with_prices(&lengths, 286, &FIRST_PRICES);
                let covered: usize = first.symbols[..first.symbol_count]
                    .iter()
                    .map(|entry| usize::from(entry.covered))
                    .sum();
                assert_eq!(covered, lengths.len());
                let mut output = [0; 400];
                let mut writer = BitWriter::new(&mut output);
                first.write(&mut writer);
                writer.finish();
                assert_eq!(read(&output).2, lengths, "run {run} of {value}");
            }
        }
    }
}
