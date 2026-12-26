//! Construction of CHD files and compressed hunks for tests.

use common::cd_sector::{HEADER_OFFSET, P_PARITY_OFFSET, has_valid_sync_and_parity};
use deflate::Encoder as DeflateEncoder;
use flac::{FrameEncoder, Level};
use lzma::{EndMarker, LzmaEncoder};
use zstd_oxide::{compress_with_options, compress_workspace_bound};

use crate::{
    ChdError, ChdImage, FRAME_SIZE, HunkDecoder, Pregap, SECTOR_DATA_SIZE, SubcodeType, Track,
    TrackType,
    bit_writer::BitWriter,
    checksum::{Checksum, checksum},
    decoder::flac_properties,
    header::{FILE_TAG, HEADER_LENGTH, VERSION},
    hunk_encoder::ZSTANDARD_OPTIONS,
    map::{
        MAP_HEADER_LENGTH, TYPE_REPEAT, TYPE_REPEAT_NEXT, TYPE_REPEAT_SAME, TYPE_UNCOMPRESSED,
        expand_entry,
    },
    metadata::{ENTRY_HEADER_LENGTH, TRACK_TAG},
};

/// Number of bits of a length in the map.
const LENGTH_BITS: u8 = 24;

/// Number of bits of the index of a repeated hunk in the map.
const SOURCE_BITS: u8 = 20;

/// Number of bits of a checksum in the map.
const CHECKSUM_BITS: u8 = 16;

/// The stored lengths of a code with 16 code words of 4 bits. Each code word is its symbol.
const FLAT_CODE: [u32; 4] = [4, 1, 4, 12];

/// A hunk of a test file.
#[derive(Clone, Debug)]
pub(crate) enum TestHunk {
    /// Compressed bytes with the index of their codec and the checksum of their frames.
    Compressed(u8, Vec<u8>, u16),
    /// Frames without compression.
    Uncompressed(Vec<u8>),
    /// A repeated hunk with a stored index.
    Repeat(u32),
    /// The same source as the last repeated hunk.
    RepeatSame,
    /// The hunk after the source of the last repeated hunk.
    RepeatNext,
    /// An entry with only a type.
    Type(u8),
}

/// The parts of a test file.
#[derive(Clone, Debug)]
pub(crate) struct TestImage {
    /// The tags of the codecs.
    pub(crate) codecs: Vec<[u8; 4]>,
    /// Number of bytes in a hunk.
    pub(crate) hunk_size: u32,
    /// Number of frames in the file.
    pub(crate) frame_count: u64,
    /// The metadata entries.
    pub(crate) metadata: Vec<([u8; 4], Vec<u8>)>,
    /// The hunks.
    pub(crate) hunks: Vec<TestHunk>,
    /// Symbols of the map that replace the types of the hunks.
    pub(crate) symbols: Option<Vec<u8>>,
}

impl TestImage {
    /// Creates a file with one raw Mode 1 track from hunks with a single codec. Frames of zero
    /// bytes pad the track.
    pub(crate) fn new(codec: [u8; 4], hunk_frames: usize, frames: &[u8]) -> Self {
        let hunk_size = hunk_frames * FRAME_SIZE;
        let frame_count = frames.len() / FRAME_SIZE;
        let mut padded = frames.to_vec();
        padded.resize(frame_count.next_multiple_of(4) * FRAME_SIZE, 0);
        let hunks = padded
            .chunks(hunk_size)
            .map(|frames| {
                let mut hunk = frames.to_vec();
                hunk.resize(hunk_size, 0);
                TestHunk::Compressed(0, compress_hunk(codec, &hunk), checksum(&hunk))
            })
            .collect();
        Self {
            codecs: vec![codec],
            hunk_size: hunk_size as u32,
            frame_count: (padded.len() / FRAME_SIZE) as u64,
            metadata: vec![track_entry(1, frame_count as u32)],
            hunks,
            symbols: None,
        }
    }

    /// Returns the bytes of the file: header, metadata, hunks and map.
    pub(crate) fn build(&self) -> Vec<u8> {
        let mut file = vec![0; HEADER_LENGTH];
        file[..8].copy_from_slice(&FILE_TAG);
        file[8..12].copy_from_slice(&(HEADER_LENGTH as u32).to_be_bytes());
        file[12..16].copy_from_slice(&VERSION.to_be_bytes());
        for (place, tag) in file[16..32].chunks_mut(4).zip(&self.codecs) {
            place.copy_from_slice(tag);
        }
        file[32..40].copy_from_slice(&(self.frame_count * FRAME_SIZE as u64).to_be_bytes());
        if !self.metadata.is_empty() {
            file[48..56].copy_from_slice(&(HEADER_LENGTH as u64).to_be_bytes());
        }
        file[56..60].copy_from_slice(&self.hunk_size.to_be_bytes());
        file[60..64].copy_from_slice(&(FRAME_SIZE as u32).to_be_bytes());
        self.append_metadata(&mut file);
        if self.codecs.is_empty() {
            self.append_uncompressed(&mut file);
        } else {
            self.append_compressed(&mut file);
        }
        file
    }

    /// Appends the linked list of the metadata entries.
    fn append_metadata(&self, file: &mut Vec<u8>) {
        for (index, (tag, data)) in self.metadata.iter().enumerate() {
            let next = if index + 1 < self.metadata.len() {
                (file.len() + ENTRY_HEADER_LENGTH + data.len()) as u64
            } else {
                0
            };
            file.extend_from_slice(tag);
            file.extend_from_slice(&(data.len() as u32 | 1 << 24).to_be_bytes());
            file.extend_from_slice(&next.to_be_bytes());
            file.extend_from_slice(data);
        }
    }

    /// Appends the frames of a file without compression at multiples of the hunk size and the map.
    fn append_uncompressed(&self, file: &mut Vec<u8>) {
        let hunk_size = self.hunk_size as usize;
        let mut map = Vec::new();
        for hunk in &self.hunks {
            let position = if let TestHunk::Uncompressed(frames) = hunk {
                file.resize(file.len().next_multiple_of(hunk_size), 0);
                file.extend_from_slice(frames);
                (file.len() / hunk_size - 1) as u32
            } else {
                0
            };
            map.extend_from_slice(&position.to_be_bytes());
        }
        set_map_offset(file);
        file.extend_from_slice(&map);
    }

    /// Appends the stored hunks and the compressed map.
    fn append_compressed(&self, file: &mut Vec<u8>) {
        let first_offset = file.len() as u64;
        let mut types = Vec::new();
        let mut fields = Vec::new();
        let mut map_checksum = Checksum::new();
        let mut last_source = 0;
        for hunk in &self.hunks {
            let offset = file.len() as u64;
            let (repeat_type, source) = match hunk {
                TestHunk::RepeatSame => (TYPE_REPEAT_SAME, last_source),
                TestHunk::RepeatNext => (TYPE_REPEAT_NEXT, last_source + 1),
                TestHunk::Repeat(source) => (TYPE_REPEAT, *source),
                TestHunk::Compressed(..) | TestHunk::Uncompressed(_) | TestHunk::Type(_) => (0, 0),
            };
            match hunk {
                TestHunk::Compressed(codec, bytes, checksum) => {
                    let length = bytes.len() as u32;
                    file.extend_from_slice(bytes);
                    fields.push((length, LENGTH_BITS));
                    fields.push((u32::from(*checksum), CHECKSUM_BITS));
                    map_checksum.update(&expand_entry(*codec, length, offset, *checksum));
                    types.push(*codec);
                }
                TestHunk::Uncompressed(frames) => {
                    let (length, checksum) = (frames.len() as u32, checksum(frames));
                    file.extend_from_slice(frames);
                    fields.push((u32::from(checksum), CHECKSUM_BITS));
                    let entry = expand_entry(TYPE_UNCOMPRESSED, length, offset, checksum);
                    map_checksum.update(&entry);
                    types.push(TYPE_UNCOMPRESSED);
                }
                TestHunk::Repeat(_) | TestHunk::RepeatSame | TestHunk::RepeatNext => {
                    if repeat_type == TYPE_REPEAT {
                        fields.push((source, SOURCE_BITS));
                    }
                    last_source = source;
                    map_checksum.update(&expand_entry(TYPE_REPEAT, 0, u64::from(source), 0));
                    types.push(repeat_type);
                }
                TestHunk::Type(hunk_type) => types.push(*hunk_type),
            }
        }

        let mut map = BitWriter::default();
        for field in FLAT_CODE {
            map.write(field, 4);
        }
        for &symbol in self.symbols.as_ref().unwrap_or(&types) {
            map.write(u32::from(symbol), 4);
        }
        for (value, count) in fields {
            map.write(value, u32::from(count));
        }
        let map = map.finish();
        set_map_offset(file);
        let mut header = [0; MAP_HEADER_LENGTH];
        header[..4].copy_from_slice(&(map.len() as u32).to_be_bytes());
        header[4..10].copy_from_slice(&first_offset.to_be_bytes()[2..]);
        header[10..12].copy_from_slice(&map_checksum.value().to_be_bytes());
        header[12] = LENGTH_BITS;
        header[13] = SOURCE_BITS;
        file.extend_from_slice(&header);
        file.extend_from_slice(&map);
    }
}

/// Writes the end of the file to the header as the position of the map.
fn set_map_offset(file: &mut [u8]) {
    let offset = file.len() as u64;
    file[40..48].copy_from_slice(&offset.to_be_bytes());
}

/// Returns the position of the map from the header.
pub(crate) fn map_offset(file: &[u8]) -> usize {
    u64::from_be_bytes(file[40..48].try_into().unwrap()) as usize
}

/// Returns the metadata entry of a raw Mode 1 track without gaps.
pub(crate) fn track_entry(number: u32, frames: u32) -> ([u8; 4], Vec<u8>) {
    let text = format!(
        "TRACK:{number} TYPE:MODE1_RAW SUBTYPE:RW FRAMES:{frames} PREGAP:0 PGTYPE:MODE1 \
         PGSUB:NONE POSTGAP:0\0"
    );
    (TRACK_TAG, text.into_bytes())
}

/// Opens a file from memory.
pub(crate) fn open(file: &[u8]) -> Result<ChdImage, ChdError> {
    ChdImage::open(&mut std::io::Cursor::new(file))
}

/// A small generator of pseudo random numbers with a fixed sequence for each seed.
pub(crate) struct Random(pub(crate) u64);

impl Random {
    /// Returns a number below a limit.
    pub(crate) fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.0 >> 33) as usize) % limit
    }
}

/// Returns frames with text, sound, silence and noise. All data sectors except each seventh have
/// a valid parity. Each third frame has subcode.
pub(crate) fn test_frames(count: usize) -> Vec<u8> {
    let mut random = Random(11);
    let mut frames = vec![0; count * FRAME_SIZE];
    for (index, frame) in frames
        .as_chunks_mut::<FRAME_SIZE>()
        .0
        .iter_mut()
        .enumerate()
    {
        let sector = frame.first_chunk_mut::<SECTOR_DATA_SIZE>().unwrap();
        match index % 4 {
            0 | 1 => {
                let text = format!("Test sector {index} with text. ").repeat(100);
                sector[16..2064].copy_from_slice(&text.as_bytes()[..2048]);
                sector[HEADER_OFFSET..16].copy_from_slice(&[
                    0,
                    2,
                    index as u8,
                    1 + index as u8 % 2,
                ]);
                common::cd_sector::restore_sync_and_parity(sector);
                sector[2351] ^= u8::from(index % 7 == 0);
            }
            2 => {
                for (sample, bytes) in sector.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let phase = (index * 1176 + sample) as i32 % 200 - 100;
                    *bytes = ((phase * phase - 5000 + random.below(8) as i32) as i16).to_be_bytes();
                }
            }
            _ => sector[..1000].fill_with(|| random.below(256) as u8),
        }
        if index % 3 == 0 {
            frame[SECTOR_DATA_SIZE..].fill_with(|| random.below(64) as u8);
        }
    }
    frames
}

/// Returns the streams of a hunk: the sector data without its restorable parts and the subcode.
/// The bitmap marks the frames with restorable parts.
pub(crate) fn split_hunk(frames: &[u8], removes_parity: bool) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let frames = frames.as_chunks::<FRAME_SIZE>().0;
    let mut bitmap = vec![0; frames.len().div_ceil(8)];
    let (mut sectors, mut subcodes) = (Vec::new(), Vec::new());
    for (index, frame) in frames.iter().enumerate() {
        let mut sector = *frame.first_chunk::<SECTOR_DATA_SIZE>().unwrap();
        if removes_parity && has_valid_sync_and_parity(&sector) {
            bitmap[index / 8] |= 1 << (index % 8);
            sector[..HEADER_OFFSET].fill(0);
            sector[P_PARITY_OFFSET..].fill(0);
        }
        sectors.extend_from_slice(&sector);
        subcodes.extend_from_slice(&frame[SECTOR_DATA_SIZE..]);
    }
    (bitmap, sectors, subcodes)
}

/// Compresses the frames of a hunk with the codec of a tag.
pub(crate) fn compress_hunk(codec: [u8; 4], frames: &[u8]) -> Vec<u8> {
    let (bitmap, sectors, subcodes) = split_hunk(frames, codec != *b"cdfl");
    let (sector_stream, subcode_stream) = match &codec {
        b"cdzl" => (deflate(&sectors), deflate(&subcodes)),
        b"cdlz" => (compress_lzma(&sectors), deflate(&subcodes)),
        b"cdzs" => (compress_zstandard(&sectors), compress_zstandard(&subcodes)),
        b"cdfl" => return [compress_flac(&sectors), deflate(&subcodes)].concat(),
        _ => panic!("the codec has no encoder"),
    };
    join_streams(&bitmap, &sector_stream, &subcode_stream, frames.len())
}

/// Joins the parts of a hunk with a general codec.
pub(crate) fn join_streams(
    bitmap: &[u8],
    sector_stream: &[u8],
    subcode_stream: &[u8],
    hunk_size: usize,
) -> Vec<u8> {
    let length = (sector_stream.len() as u32).to_be_bytes();
    let length = if hunk_size < 65536 {
        &length[2..]
    } else {
        &length[1..]
    };
    [bitmap, length, sector_stream, subcode_stream].concat()
}

/// Encodes bytes into a buffer with space for data that does not shrink.
fn encode(input: &[u8], encode: impl FnOnce(&mut [u8]) -> usize) -> Vec<u8> {
    let mut output = vec![0; input.len() + input.len() / 8 + 1024];
    let length = encode(&mut output);
    output.truncate(length);
    output
}

/// Compresses bytes with Deflate.
pub(crate) fn deflate(input: &[u8]) -> Vec<u8> {
    encode(input, |output| {
        DeflateEncoder::new().encode(input, output).unwrap()
    })
}

/// Compresses bytes with LZMA without an end marker.
pub(crate) fn compress_lzma(input: &[u8]) -> Vec<u8> {
    encode(input, |output| {
        let dictionary_size = input.len().max(4096) as u32;
        let mut encoder = LzmaEncoder::new(dictionary_size, EndMarker::Omitted).unwrap();
        encoder.encode(input, output).unwrap()
    })
}

/// Compresses bytes with Zstandard.
pub(crate) fn compress_zstandard(input: &[u8]) -> Vec<u8> {
    let size = compress_workspace_bound(ZSTANDARD_OPTIONS, input.len(), 0).unwrap();
    let mut workspace = vec![0; size];
    encode(input, |output| {
        compress_with_options(output, input, ZSTANDARD_OPTIONS, &mut workspace).unwrap()
    })
}

/// Compresses sector data with FLAC.
pub(crate) fn compress_flac(input: &[u8]) -> Vec<u8> {
    let mut encoder = FrameEncoder::new(flac_properties(input.len()), Level::Balanced).unwrap();
    encode(input, |output| {
        encoder.encode_big_endian(input, output).unwrap()
    })
}

/// Returns consecutive tracks without gaps in one session.
pub(crate) fn test_tracks(kinds: &[(TrackType, SubcodeType, u32)]) -> Vec<Track> {
    let mut tracks: Vec<Track> = Vec::new();
    for (number, &(track_type, subcode_type, frames)) in (1..).zip(kinds) {
        tracks.push(Track {
            number,
            session: 1,
            track_type,
            subcode_type,
            first_frame: tracks.last().map_or(0, Track::end_frame),
            frames,
            pregap: Pregap {
                frames: 0,
                track_type: TrackType::Mode1,
                subcode_type: SubcodeType::None,
                is_stored: false,
            },
            postgap_frames: 0,
        });
    }
    tracks
}

/// Opens a file and decodes its frames without the frames after the last track.
pub(crate) fn decode(file: &[u8]) -> (ChdImage, Vec<u8>) {
    let image = open(file).unwrap();
    let mut decoder = HunkDecoder::new(&image);
    let mut frames = vec![0; image.hunk_count() as usize * image.hunk_size()];
    for (index, output) in (0..).zip(frames.chunks_mut(image.hunk_size())) {
        let hunk = image.hunk(index).unwrap();
        decoder
            .read_hunk(&mut std::io::Cursor::new(file), &hunk, output)
            .unwrap();
    }
    frames.truncate(image.frame_count() as usize * FRAME_SIZE);
    (image, frames)
}
