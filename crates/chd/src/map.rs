//! The map: the storage of each hunk in the file.

use std::{
    io::{Read, Seek},
    ops::Range,
};

use crate::{
    ChdError,
    bit_reader::{BitReader, MAXIMUM_FIELD_BITS},
    checksum::Checksum,
    code_tree::CodeTree,
    file_reader::{FileReader, big_endian},
    header::{CODEC_COUNT, Codec, Layout},
};

/// Number of bytes in front of a compressed map.
pub(crate) const MAP_HEADER_LENGTH: usize = 16;

/// Largest number of bytes that a hunk takes in a compressed map.
const MAXIMUM_ENTRY_LENGTH: usize = 7;

/// Largest number of bytes that the code of the hunk types takes in a compressed map.
const MAXIMUM_CODE_LENGTH: usize = 64;

/// Largest number of bits of a compressed length.
const MAXIMUM_LENGTH_BITS: u32 = 24;

/// Number of bits of a checksum.
pub(crate) const CHECKSUM_BITS: u32 = 16;

/// Number of bytes of an entry in an uncompressed map.
const UNCOMPRESSED_ENTRY_LENGTH: usize = 4;

/// Type of the first codec. The types of the other codecs follow.
pub(crate) const TYPE_FIRST_CODEC: u8 = 0;

/// Type of the last codec.
const TYPE_LAST_CODEC: u8 = TYPE_FIRST_CODEC + CODEC_COUNT as u8 - 1;

/// Type of a hunk without compression.
pub(crate) const TYPE_UNCOMPRESSED: u8 = 4;

/// Type of a hunk that repeats the hunk with a stored index.
pub(crate) const TYPE_REPEAT: u8 = 5;

/// Symbol for a short run of the last type. One symbol with the length follows.
pub(crate) const SYMBOL_SHORT_RUN: u8 = 7;

/// Symbol for a long run of the last type. Two symbols with the length follow.
pub(crate) const SYMBOL_LONG_RUN: u8 = 8;

/// Type of a hunk that repeats the same hunk as the last repeated hunk.
pub(crate) const TYPE_REPEAT_SAME: u8 = 9;

/// Type of a hunk that repeats the hunk after the source of the last repeated hunk.
pub(crate) const TYPE_REPEAT_NEXT: u8 = 10;

/// Number of hunks in a short run with the length 0.
pub(crate) const MINIMUM_SHORT_RUN: usize = 3;

/// Number of hunks in a long run with the length 0.
pub(crate) const MINIMUM_LONG_RUN: usize = 19;

/// The storage of a hunk in the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapEntry {
    /// The file holds the hunk.
    Stored(Storage),
    /// The hunk repeats the hunk with this index. The file holds that hunk.
    Repeat(u32),
}

/// The storage of a hunk in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Storage {
    /// The hunk is compressed.
    Compressed {
        /// Position in the file.
        offset: u64,
        /// Number of bytes in the file.
        length: u32,
        /// Checksum of the frames.
        checksum: u16,
        /// The codec.
        codec: Codec,
    },
    /// The file holds the frames without compression.
    Uncompressed {
        /// Position in the file.
        offset: u64,
        /// Checksum of the frames, if the file has one.
        checksum: Option<u16>,
    },
    /// All bytes of the hunk are zero, and the file holds none of them.
    Zero,
}

/// A hunk of a CHD file and its place in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// Index of the hunk.
    index: u32,
    /// Index of the hunk with the same frames that the file holds.
    source: u32,
    /// Storage of the source.
    storage: Storage,
    /// Number of bytes of the frames.
    size: u32,
}

impl Hunk {
    /// Returns the index of the hunk.
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Returns the index of the first hunk with the same stored bytes.
    ///
    /// It is equal to [`index`](Self::index) for a hunk with own bytes in the file and lower for a
    /// repeated hunk. The source of a source is the source itself.
    ///
    /// Decode each source once and copy its frames for the repeated hunks. A small file can repeat
    /// one hunk several hundred thousand times.
    pub fn source(&self) -> u32 {
        self.source
    }

    /// Returns the range of the stored bytes in the file. It is empty for a hunk of zero bytes.
    ///
    /// The range lies in the file, and its length is at most the size of a hunk. All other hunks
    /// have at least one stored byte.
    pub fn stored_range(&self) -> Range<u64> {
        match self.storage {
            Storage::Compressed { offset, length, .. } => offset..offset + u64::from(length),
            Storage::Uncompressed { offset, .. } => offset..offset + u64::from(self.size),
            Storage::Zero => 0..0,
        }
    }

    /// Returns the storage of the frames.
    pub(crate) fn storage(&self) -> Storage {
        self.storage
    }
}

/// The storage of all hunks.
#[derive(Clone, Debug)]
pub(crate) struct Map {
    /// One entry for each hunk.
    entries: Vec<MapEntry>,
    /// Number of bytes in a hunk.
    hunk_size: u32,
}

impl Map {
    /// Reads and checks the map at an offset.
    pub(crate) fn read(
        reader: &mut FileReader<'_, impl Read + Seek + ?Sized>,
        offset: u64,
        layout: &Layout,
    ) -> Result<Self, ChdError> {
        // An interrupted conversion leaves a file without a map.
        if offset == 0 {
            return Err(ChdError::Truncated);
        }
        let hunk_size = layout.hunk_size() as u32;
        let entries = if layout.is_compressed() {
            read_compressed_map(reader, offset, layout)?
        } else {
            read_uncompressed_map(reader, offset, layout)?
        };
        let map = Self { entries, hunk_size };
        for index in 0..layout.hunk_count {
            if let Some(hunk) = map.hunk(index)
                && hunk.source == index
            {
                let range = hunk.stored_range();
                reader.check_range(range.start, range.end - range.start)?;
            }
        }
        Ok(map)
    }

    /// Returns the hunk with an index.
    pub(crate) fn hunk(&self, index: u32) -> Option<Hunk> {
        let entry = |index: u32| self.entries.get(index as usize).copied();
        let source = match entry(index)? {
            MapEntry::Stored(_) => index,
            MapEntry::Repeat(source) => source,
        };
        match entry(source)? {
            MapEntry::Stored(storage) => Some(Hunk {
                index,
                source,
                storage,
                size: self.hunk_size,
            }),
            MapEntry::Repeat(_) => None,
        }
    }
}

/// Reads the map of a file without compression: the position of each hunk in hunks.
fn read_uncompressed_map(
    reader: &mut FileReader<'_, impl Read + Seek + ?Sized>,
    offset: u64,
    layout: &Layout,
) -> Result<Vec<MapEntry>, ChdError> {
    let length = layout.hunk_count as usize * UNCOMPRESSED_ENTRY_LENGTH;
    let map = reader.read_vector(offset, length)?;
    let entries =
        map.as_chunks::<UNCOMPRESSED_ENTRY_LENGTH>().0.iter().map(
            |&entry| match u32::from_be_bytes(entry) {
                0 => MapEntry::Stored(Storage::Zero),
                position => MapEntry::Stored(Storage::Uncompressed {
                    offset: u64::from(position) * layout.hunk_size() as u64,
                    checksum: None,
                }),
            },
        );
    Ok(entries.collect())
}

/// The header of a compressed map.
struct MapHeader {
    /// Number of bytes of the map after the header.
    length: usize,
    /// Position of the first stored hunk.
    first_offset: u64,
    /// Checksum of the entries.
    checksum: u16,
    /// Number of bits of a compressed length.
    length_bits: u32,
    /// Number of bits of the index of a repeated hunk.
    source_bits: u32,
}

/// Reads a compressed map.
fn read_compressed_map(
    reader: &mut FileReader<'_, impl Read + Seek + ?Sized>,
    offset: u64,
    layout: &Layout,
) -> Result<Vec<MapEntry>, ChdError> {
    let header = reader.read_array::<MAP_HEADER_LENGTH>(offset)?;
    let header = MapHeader {
        length: big_endian(&header[0..4]) as usize,
        first_offset: big_endian(&header[4..10]),
        checksum: big_endian(&header[10..12]) as u16,
        length_bits: u32::from(header[12]),
        source_bits: u32::from(header[13]),
    };
    let maximum_length = MAXIMUM_CODE_LENGTH + layout.hunk_count as usize * MAXIMUM_ENTRY_LENGTH;
    if header.length > maximum_length
        || header.length_bits > MAXIMUM_LENGTH_BITS
        || header.source_bits > MAXIMUM_FIELD_BITS
    {
        return Err(ChdError::DamagedMap);
    }
    // The read of the header shows that this sum is in the file.
    let map = reader.read_vector(offset + MAP_HEADER_LENGTH as u64, header.length)?;
    decode_map(&map, &header, layout).ok_or(ChdError::DamagedMap)
}

/// Decodes a compressed map. Returns `None` for an invalid map or a wrong checksum.
fn decode_map(map: &[u8], header: &MapHeader, layout: &Layout) -> Option<Vec<MapEntry>> {
    let mut reader = BitReader::new(map);
    let types = read_types(&mut reader, layout.hunk_count as usize)?;
    let hunk_size = layout.hunk_size() as u32;
    let mut entries = Vec::with_capacity(types.len());
    let mut checksum = Checksum::new();
    let mut offset = header.first_offset;
    let mut last_source = 0u32;
    for (index, hunk_type) in types.into_iter().enumerate() {
        let entry = match hunk_type {
            TYPE_FIRST_CODEC..=TYPE_LAST_CODEC => {
                let codec = layout.codecs[usize::from(hunk_type - TYPE_FIRST_CODEC)]?;
                let length = reader.read(header.length_bits)?;
                // No codec has a stream without bytes.
                if length == 0 || length > hunk_size {
                    return None;
                }
                let hunk_checksum = reader.read(CHECKSUM_BITS)? as u16;
                checksum.update(&expand_entry(hunk_type, length, offset, hunk_checksum));
                let storage = Storage::Compressed {
                    offset,
                    length,
                    checksum: hunk_checksum,
                    codec,
                };
                offset += u64::from(length);
                MapEntry::Stored(storage)
            }
            TYPE_UNCOMPRESSED => {
                let hunk_checksum = reader.read(CHECKSUM_BITS)? as u16;
                checksum.update(&expand_entry(hunk_type, hunk_size, offset, hunk_checksum));
                let storage = Storage::Uncompressed {
                    offset,
                    checksum: Some(hunk_checksum),
                };
                offset += u64::from(hunk_size);
                MapEntry::Stored(storage)
            }
            TYPE_REPEAT | TYPE_REPEAT_SAME | TYPE_REPEAT_NEXT => {
                last_source = match hunk_type {
                    TYPE_REPEAT => reader.read(header.source_bits)?,
                    TYPE_REPEAT_NEXT => last_source.checked_add(1)?,
                    _ => last_source,
                };
                checksum.update(&expand_entry(TYPE_REPEAT, 0, u64::from(last_source), 0));
                if last_source as usize >= index {
                    return None;
                }
                match entries[last_source as usize] {
                    MapEntry::Stored(_) => MapEntry::Repeat(last_source),
                    MapEntry::Repeat(source) => MapEntry::Repeat(source),
                }
            }
            // The other types are references to a parent file or have no meaning.
            _ => return None,
        };
        entries.push(entry);
    }
    (checksum.value() == header.checksum).then_some(entries)
}

/// Reads the types of all hunks and resolves the runs.
fn read_types(reader: &mut BitReader<'_>, hunk_count: usize) -> Option<Vec<u8>> {
    let tree = CodeTree::read(reader)?;
    let mut types = Vec::new();
    let mut last_type = TYPE_FIRST_CODEC;
    while types.len() < hunk_count {
        let mut read_symbol = || tree.read_symbol(reader);
        let run = match read_symbol()? {
            SYMBOL_SHORT_RUN => MINIMUM_SHORT_RUN + usize::from(read_symbol()?),
            SYMBOL_LONG_RUN => {
                let high = usize::from(read_symbol()?);
                MINIMUM_LONG_RUN + (high << 4) + usize::from(read_symbol()?)
            }
            hunk_type => {
                last_type = hunk_type;
                1
            }
        };
        let end = hunk_count.min(types.len() + run);
        types.resize(end, last_type);
    }
    Some(types)
}

/// Returns the form of an entry that the checksum of the map covers.
pub(crate) fn expand_entry(hunk_type: u8, length: u32, offset: u64, checksum: u16) -> [u8; 12] {
    let mut entry = [0; 12];
    entry[0] = hunk_type;
    entry[1..4].copy_from_slice(&length.to_be_bytes()[1..]);
    entry[4..10].copy_from_slice(&offset.to_be_bytes()[2..]);
    entry[10..].copy_from_slice(&checksum.to_be_bytes());
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FRAME_SIZE,
        test_image::{TestHunk, TestImage, map_offset, open, test_frames},
    };

    /// Returns a file with one frame in each hunk.
    fn image(frame_count: usize) -> TestImage {
        TestImage::new(*b"cdzl", 1, &test_frames(frame_count))
    }

    /// Returns the sources of all hunks of a file.
    fn sources(file: &[u8]) -> Result<Vec<u32>, ChdError> {
        let image = open(file)?;
        Ok((0..image.hunk_count())
            .map(|index| {
                let hunk = image.hunk(index).unwrap();
                assert_eq!(hunk.index(), index);
                hunk.source()
            })
            .collect())
    }

    /// Asserts that a file has a damaged map.
    fn assert_damaged(image: &TestImage) {
        assert!(matches!(open(&image.build()), Err(ChdError::DamagedMap)));
    }

    /// Verifies the ranges of the stored bytes and the end of the hunks.
    #[test]
    fn ranges_of_the_hunks() {
        let mut image = image(4);
        image.hunks[1] = TestHunk::Uncompressed(test_frames(1));
        let file = image.build();
        let opened = open(&file).unwrap();
        let ranges: Vec<_> = (0..4)
            .map(|index| opened.hunk(index).unwrap().stored_range())
            .collect();
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        assert_eq!(ranges[1].end - ranges[1].start, FRAME_SIZE as u64);
        assert_eq!(ranges[3].end, map_offset(&file) as u64);
        assert!(opened.hunk(4).is_none());
        assert!(opened.hunk(u32::MAX).is_none());
    }

    /// Verifies that all forms of repeated hunks give the first hunk with the same bytes.
    #[test]
    fn repeated_hunks_give_the_stored_hunk() {
        let mut image = image(12);
        image.hunks[2] = TestHunk::RepeatSame;
        image.hunks[3] = TestHunk::RepeatNext;
        image.hunks[5] = TestHunk::Repeat(4);
        image.hunks[6] = TestHunk::Repeat(5);
        image.hunks[7] = TestHunk::RepeatNext;
        image.hunks[8] = TestHunk::Repeat(3);
        let file = image.build();
        assert_eq!(
            sources(&file).unwrap(),
            [0, 1, 0, 1, 4, 4, 4, 4, 1, 9, 10, 11]
        );
        let opened = open(&file).unwrap();
        assert_eq!(
            opened.hunk(8).unwrap().stored_range(),
            opened.hunk(1).unwrap().stored_range()
        );
    }

    /// Verifies the refusal of references to the hunk itself, to a later hunk and to no hunk.
    #[test]
    fn references_go_to_earlier_hunks() {
        for (index, hunk) in [
            (0, TestHunk::RepeatSame),
            (0, TestHunk::Repeat(0)),
            (1, TestHunk::RepeatNext),
            (2, TestHunk::Repeat(2)),
            (2, TestHunk::Repeat(3)),
            (2, TestHunk::Repeat(1000)),
        ] {
            let mut image = image(4);
            image.hunks[index] = hunk;
            assert_damaged(&image);
        }
    }

    /// Verifies the refusal of references to a parent, of types without a meaning, and of codecs
    /// that the header does not name.
    #[test]
    fn unknown_types_are_refused() {
        for hunk_type in [1, 3, 6, 11, 12, 13, 14, 15] {
            let mut image = image(4);
            image.hunks[2] = TestHunk::Type(hunk_type);
            assert_damaged(&image);
        }
    }

    /// Returns the sources of a file with stored hunks at both ends and repeated hunks between
    /// them, and with symbols for the types.
    fn sources_with_runs(repeat_count: usize, symbols: &[u8]) -> Result<Vec<u32>, ChdError> {
        let mut image = image(4);
        image.frame_count = repeat_count as u64 + 2;
        let last = image.hunks.pop().unwrap();
        image.hunks.truncate(1);
        image.hunks.resize(repeat_count + 1, TestHunk::RepeatSame);
        image.hunks.push(last);
        image.symbols = Some(symbols.to_vec());
        sources(&image.build())
    }

    /// Verifies the lengths of short and long runs, a run in front of the first type, and a run
    /// past the last hunk.
    #[test]
    fn runs_of_types() {
        for (repeat_count, run) in [
            (4, [SYMBOL_SHORT_RUN, 0].as_slice()),
            (19, &[SYMBOL_SHORT_RUN, 15]),
            (20, &[SYMBOL_LONG_RUN, 0, 0]),
            (55, &[SYMBOL_LONG_RUN, 2, 3]),
            (275, &[SYMBOL_LONG_RUN, 15, 15]),
        ] {
            let symbols = [&[0, TYPE_REPEAT_SAME], run, &[0]].concat();
            let mut expected = vec![0; repeat_count + 1];
            expected.push(repeat_count as u32 + 1);
            assert_eq!(sources_with_runs(repeat_count, &symbols).unwrap(), expected);
            assert!(matches!(
                sources_with_runs(repeat_count + 1, &symbols),
                Err(ChdError::DamagedMap)
            ));
        }

        let mut image = image(4);
        for symbols in [[SYMBOL_SHORT_RUN, 1], [SYMBOL_SHORT_RUN, 15]] {
            image.symbols = Some(symbols.to_vec());
            assert_eq!(sources(&image.build()).unwrap(), [0, 1, 2, 3]);
        }
    }

    /// Verifies that every changed bit of the map gives an error.
    #[test]
    fn changed_bits_are_detected() {
        let mut image = image(8);
        image.hunks[5] = TestHunk::Repeat(3);
        let file = image.build();
        let start = map_offset(&file);
        for bit in start * 8..file.len() * 8 {
            let mut damaged = file.clone();
            damaged[bit / 8] ^= 0x80 >> (bit % 8);
            // The size of an unused field, the reserved byte and the unused end have no effect.
            let byte = bit / 8 - start;
            if ![14, 15].contains(&byte) && bit / 8 + 1 != file.len() {
                assert!(open(&damaged).is_err(), "byte {byte} bit {}", bit % 8);
            }
        }
    }

    /// Verifies the limits of the fields in the map header.
    #[test]
    fn map_header_at_the_limits() {
        let file = image(4).build();
        let start = map_offset(&file);
        for (offset, value) in [(0, 0xFF), (12, 25), (12, 0xFF), (13, 33), (13, 0xFF)] {
            let mut damaged = file.clone();
            damaged[start + offset] = value;
            assert!(matches!(open(&damaged), Err(ChdError::DamagedMap)));
        }
        let mut long_hunk = image(4);
        long_hunk.hunks[3] = TestHunk::Compressed(0, vec![0; FRAME_SIZE], 0);
        assert!(open(&long_hunk.build()).is_ok());
        long_hunk.hunks[3] = TestHunk::Compressed(0, vec![0; FRAME_SIZE + 1], 0);
        assert_damaged(&long_hunk);
    }

    /// Verifies that a compressed hunk has at least one stored byte.
    #[test]
    fn compressed_hunks_without_bytes_are_refused() {
        for index in 0..4 {
            let mut image = image(4);
            image.hunks[index] = TestHunk::Compressed(0, vec![0], 0);
            let opened = open(&image.build()).unwrap();
            let range = opened.hunk(index as u32).unwrap().stored_range();
            assert_eq!(range.end - range.start, 1);
            image.hunks[index] = TestHunk::Compressed(0, Vec::new(), 0);
            assert_damaged(&image);
        }
    }

    /// Verifies the error for a file without a map and for hunks behind the end of the file.
    #[test]
    fn incomplete_files_are_named() {
        let file = image(4).build();
        for offset in [0, file.len() as u64 - 15, file.len() as u64, u64::MAX] {
            let mut damaged = file.clone();
            damaged[40..48].copy_from_slice(&offset.to_be_bytes());
            assert!(matches!(open(&damaged), Err(ChdError::Truncated)));
        }

        // The map lies in front of the hunks, and the last hunk misses its last byte.
        let mut image = image(4);
        let hunk_size = image.hunk_size as usize;
        image.codecs.clear();
        image.hunks = vec![TestHunk::Uncompressed(test_frames(1)); 4];
        let mut file = image.build();
        let map = file.split_off(map_offset(&file));
        file[hunk_size - 100..][..map.len()].copy_from_slice(&map);
        file[40..48].copy_from_slice(&(hunk_size as u64 - 100).to_be_bytes());
        assert!(open(&file).is_ok());
        file.pop();
        assert!(matches!(open(&file), Err(ChdError::Truncated)));
    }

    /// Verifies that a map entry stays small.
    #[test]
    fn size_of_a_map_entry() {
        assert!(size_of::<MapEntry>() <= 16);
    }
}
