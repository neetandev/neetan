//! The compressed map of a new file.

use crate::{
    bit_writer::BitWriter,
    checksum::Checksum,
    code_tree::{CodeWords, SYMBOL_COUNT},
    map::{
        CHECKSUM_BITS, MAP_HEADER_LENGTH, MINIMUM_LONG_RUN, MINIMUM_SHORT_RUN, SYMBOL_LONG_RUN,
        SYMBOL_SHORT_RUN, TYPE_FIRST_CODEC, TYPE_REPEAT, TYPE_REPEAT_NEXT, TYPE_REPEAT_SAME,
        TYPE_UNCOMPRESSED, expand_entry,
    },
};

/// Largest number of hunks in a short run.
const MAXIMUM_SHORT_RUN: usize = MINIMUM_SHORT_RUN + 15;

/// Largest number of hunks in a long run.
const MAXIMUM_LONG_RUN: usize = MINIMUM_LONG_RUN + 255;

/// The storage of a hunk in a new file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HunkRecord {
    /// The hunk is compressed.
    Compressed {
        /// Index of the codec in the list of the file.
        codec: u8,
        /// Number of bytes in the file.
        length: u32,
        /// Checksum of the frames.
        checksum: u16,
    },
    /// The file holds the frames without compression.
    Uncompressed {
        /// Checksum of the frames.
        checksum: u16,
    },
    /// The hunk has the frames of the earlier hunk with this index.
    Repeat(u32),
}

/// Encodes the map with its header. The stored hunks follow each other from `first_offset`.
pub(crate) fn encode_map(records: &[HunkRecord], hunk_size: u32, first_offset: u64) -> Vec<u8> {
    let mut types = Vec::with_capacity(records.len());
    let mut checksum = Checksum::new();
    let mut offset = first_offset;
    let mut last_source = 0;
    let (mut maximum_length, mut maximum_source) = (0, 0);
    for record in records {
        let (hunk_type, entry) = match *record {
            HunkRecord::Compressed {
                codec,
                length,
                checksum,
            } => {
                let hunk_type = TYPE_FIRST_CODEC + codec;
                let entry = expand_entry(hunk_type, length, offset, checksum);
                maximum_length = maximum_length.max(length);
                offset += u64::from(length);
                (hunk_type, entry)
            }
            HunkRecord::Uncompressed { checksum } => {
                let entry = expand_entry(TYPE_UNCOMPRESSED, hunk_size, offset, checksum);
                offset += u64::from(hunk_size);
                (TYPE_UNCOMPRESSED, entry)
            }
            HunkRecord::Repeat(source) => {
                let hunk_type = if source == last_source {
                    TYPE_REPEAT_SAME
                } else if source == last_source + 1 {
                    TYPE_REPEAT_NEXT
                } else {
                    maximum_source = maximum_source.max(source);
                    TYPE_REPEAT
                };
                last_source = source;
                (
                    hunk_type,
                    expand_entry(TYPE_REPEAT, 0, u64::from(source), 0),
                )
            }
        };
        checksum.update(&entry);
        types.push(hunk_type);
    }
    let length_bits = u32::BITS - u32::leading_zeros(maximum_length);
    let source_bits = u32::BITS - u32::leading_zeros(maximum_source);

    let mut writer = BitWriter::default();
    write_types(&mut writer, &types);
    for (record, &hunk_type) in records.iter().zip(&types) {
        match *record {
            HunkRecord::Compressed {
                length, checksum, ..
            } => {
                writer.write(length, length_bits);
                writer.write(u32::from(checksum), CHECKSUM_BITS);
            }
            HunkRecord::Uncompressed { checksum } => {
                writer.write(u32::from(checksum), CHECKSUM_BITS);
            }
            HunkRecord::Repeat(source) => {
                if hunk_type == TYPE_REPEAT {
                    writer.write(source, source_bits);
                }
            }
        }
    }
    let fields = writer.finish();

    let mut map = Vec::with_capacity(MAP_HEADER_LENGTH + fields.len());
    map.extend_from_slice(&(fields.len() as u32).to_be_bytes());
    map.extend_from_slice(&first_offset.to_be_bytes()[2..]);
    map.extend_from_slice(&checksum.value().to_be_bytes());
    map.extend_from_slice(&[length_bits as u8, source_bits as u8, 0, 0]);
    map.extend_from_slice(&fields);
    map
}

/// Writes the types of all hunks with a prefix code.
fn write_types(writer: &mut BitWriter, types: &[u8]) {
    let symbols = type_symbols(types);
    let mut counts = [0; SYMBOL_COUNT];
    for &symbol in &symbols {
        counts[usize::from(symbol)] += 1;
    }
    let code = CodeWords::new(&counts);
    code.write(writer);
    for &symbol in &symbols {
        code.write_symbol(writer, symbol);
    }
}

/// Returns the symbols of the types with symbols for the runs. The last type before the first hunk
/// is the type of the first codec.
fn type_symbols(types: &[u8]) -> Vec<u8> {
    let mut symbols = Vec::new();
    let mut last_type = TYPE_FIRST_CODEC;
    for run in types.chunk_by(|first, second| first == second) {
        let mut rest = run.len();
        if run[0] != last_type {
            last_type = run[0];
            symbols.push(last_type);
            rest -= 1;
        }
        while rest > 0 {
            if rest < MINIMUM_SHORT_RUN {
                symbols.push(last_type);
                rest -= 1;
            } else if rest <= MAXIMUM_SHORT_RUN {
                symbols.extend([SYMBOL_SHORT_RUN, (rest - MINIMUM_SHORT_RUN) as u8]);
                rest = 0;
            } else {
                let length = rest.min(MAXIMUM_LONG_RUN);
                let count = length - MINIMUM_LONG_RUN;
                symbols.extend([SYMBOL_LONG_RUN, (count >> 4) as u8, (count & 15) as u8]);
                rest -= length;
            }
        }
    }
    symbols
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FRAME_SIZE,
        test_image::{Random, TestImage, map_offset, open, test_frames},
    };

    /// Number of frames in the hunks of the test files.
    const HUNK_FRAMES: usize = 4;

    /// Writes a map after the hunks of a file, verifies the reader, and returns the map.
    fn assert_round_trip(records: &[HunkRecord]) -> Vec<u8> {
        let hunk_size = (HUNK_FRAMES * FRAME_SIZE) as u32;
        let mut image = TestImage::new(*b"cdzl", HUNK_FRAMES, &test_frames(1));
        image.codecs = vec![*b"cdzl", *b"cdlz", *b"cdzs", *b"cdfl"];
        image.frame_count = (records.len() * HUNK_FRAMES) as u64;
        image.hunks.clear();
        let mut file = image.build();
        let first_offset = map_offset(&file);
        file.truncate(first_offset);
        let mut expected: Vec<(u32, std::ops::Range<u64>)> = Vec::new();
        for (index, record) in records.iter().enumerate() {
            let length = match *record {
                HunkRecord::Compressed { length, .. } => length,
                HunkRecord::Uncompressed { .. } => hunk_size,
                HunkRecord::Repeat(source) => {
                    expected.push(expected[source as usize].clone());
                    continue;
                }
            };
            let start = file.len();
            file.resize(start + length as usize, 0);
            expected.push((index as u32, start as u64..file.len() as u64));
        }
        let map = encode_map(records, hunk_size, first_offset as u64);
        let offset = file.len() as u64;
        file[40..48].copy_from_slice(&offset.to_be_bytes());
        file.extend_from_slice(&map);
        let image = open(&file).unwrap();
        for (index, expected) in (0..).zip(expected) {
            let hunk = image.hunk(index).unwrap();
            assert_eq!((hunk.source(), hunk.stored_range()), expected);
        }
        map
    }

    /// Returns a compressed hunk with a codec and a length.
    fn compressed(codec: u8, length: u32) -> HunkRecord {
        HunkRecord::Compressed {
            codec,
            length,
            checksum: 0x1234,
        }
    }

    /// Verifies the symbols of runs with lengths around the limits.
    #[test]
    fn symbols_of_runs() {
        for (length, expected) in [
            (1, vec![3]),
            (3, vec![3, 3, 3]),
            (4, vec![3, 7, 0]),
            (19, vec![3, 7, 15]),
            (20, vec![3, 8, 0, 0]),
            (275, vec![3, 8, 15, 15]),
            (276, vec![3, 8, 15, 15, 3]),
            (278, vec![3, 8, 15, 15, 7, 0]),
        ] {
            assert_eq!(type_symbols(&vec![3; length]), expected, "length {length}");
        }
        assert_eq!(type_symbols(&[0]), [0]);
        assert_eq!(type_symbols(&[0; 3]), [7, 0]);
        assert_eq!(type_symbols(&[0, 1, 1, 0]), [0, 1, 1, 0]);
    }

    /// Verifies the short forms of repeated hunks and the bits of the map header.
    #[test]
    fn forms_of_repeated_hunks() {
        let stored = [compressed(0, 100), compressed(0, 7), compressed(0, 1)];
        let types = |sources: &[u32]| {
            let mut records = stored.to_vec();
            records.extend(sources.iter().map(|&source| HunkRecord::Repeat(source)));
            let map = assert_round_trip(&records);
            (map[12], map[13], map.len())
        };
        // The sources 0, 1 and 2 have the short forms after the source 0 at the start.
        assert_eq!(types(&[0, 0, 1, 1, 2]).0, 7);
        assert_eq!(types(&[0, 0, 1, 1, 2]).1, 0);
        assert_eq!(types(&[2]).1, 2);
        assert_eq!(types(&[1, 0]).1, 0);
        assert_eq!(types(&[1, 2, 1]).1, 1);
    }

    /// Verifies maps with one hunk, with a single symbol, and with lengths of all sizes.
    #[test]
    fn small_maps_round_trip() {
        let checksum = 0xFFFF;
        assert_round_trip(&[compressed(0, 1)]);
        assert_round_trip(&[compressed(3, 9792)]);
        assert_round_trip(&[HunkRecord::Uncompressed { checksum }]);
        assert_round_trip(&[HunkRecord::Uncompressed { checksum }; 2]);
        let all_types = [
            HunkRecord::Uncompressed { checksum },
            compressed(0, 9791),
            compressed(1, 1),
            compressed(2, 4096),
            compressed(3, 4095),
            HunkRecord::Repeat(4),
            HunkRecord::Repeat(4),
            HunkRecord::Repeat(0),
            HunkRecord::Repeat(1),
        ];
        for length in 1..=all_types.len() {
            assert_round_trip(&all_types[..length]);
        }
    }

    /// Verifies pseudo random maps with runs of all types.
    #[test]
    fn random_maps_round_trip() {
        let mut random = Random(9);
        for _ in 0..50 {
            let mut records = vec![compressed(1, 50)];
            let mut stored = vec![0];
            for _ in 0..random.below(30) {
                let run_limit = [2, 20, 300][random.below(3)];
                let run = 1 + random.below(run_limit);
                let kind = random.below(8);
                for _ in 0..run {
                    let record = match kind {
                        0..=3 => compressed(kind as u8, 1 + random.below(200) as u32),
                        4 => HunkRecord::Uncompressed { checksum: 7 },
                        5 => HunkRecord::Repeat(0),
                        _ => HunkRecord::Repeat(stored[random.below(stored.len())]),
                    };
                    if !matches!(record, HunkRecord::Repeat(_)) {
                        stored.push(records.len() as u32);
                    }
                    records.push(record);
                }
            }
            assert_round_trip(&records);
        }
    }
}
