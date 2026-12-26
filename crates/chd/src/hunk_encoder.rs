//! The encoder of the hunks.

use common::cd_sector::{HEADER_OFFSET, P_PARITY_OFFSET, has_valid_sync_and_parity};
use deflate::{Encoder as DeflateEncoder, maximum_encoded_length};
use flac::{FrameEncoder, Level};
use lzma::{EndMarker, LzmaEncoder};
use zstd_oxide::{EncodeOptions, compress_bound, compress_with_options, compress_workspace_bound};

use crate::{
    FRAME_SIZE, SECTOR_DATA_SIZE, SUBCODE_SIZE,
    decoder::{LONG_STREAM_LENGTH_HUNK_SIZE, MINIMUM_DICTIONARY_SIZE, flac_properties},
    disc::{FRAMES_PER_HUNK, HUNK_SIZE},
    header::Codec,
};

/// Number of bytes of the sector data in a hunk.
const HUNK_SECTOR_SIZE: usize = FRAMES_PER_HUNK as usize * SECTOR_DATA_SIZE;

/// Number of bytes of the subcode in a hunk.
const HUNK_SUBCODE_SIZE: usize = FRAMES_PER_HUNK as usize * SUBCODE_SIZE;

/// Number of bytes of the bitmap of the frames without parity.
const BITMAP_SIZE: usize = (FRAMES_PER_HUNK as usize).div_ceil(8);

/// Number of bytes of the bitmap and of the length of the stream of the sector data.
const STREAM_HEADER_SIZE: usize = BITMAP_SIZE + size_of::<u16>();

/// Dictionary of the LZMA encoder. It covers all sector data of a hunk.
const DICTIONARY_SIZE: usize = HUNK_SECTOR_SIZE;

const _: () = assert!(HUNK_SIZE < LONG_STREAM_LENGTH_HUNK_SIZE);
const _: () = assert!(DICTIONARY_SIZE >= MINIMUM_DICTIONARY_SIZE);

/// Encoder that finds the codec with the smallest result for each hunk.
///
/// The encoder allocates its memory at creation, except for the growth of the Deflate buffers. The
/// result of a hunk depends only on its frames and on the list of the codecs.
pub(crate) struct HunkEncoder {
    /// The list of the codecs.
    codecs: Vec<Codec>,
    /// Encoder of raw Deflate streams.
    deflate: DeflateEncoder,
    /// Encoder of LZMA streams, if the list has the codec.
    lzma: Option<LzmaEncoder>,
    /// Encoder of FLAC frames, if the list has the codec.
    flac: Option<FrameEncoder>,
    /// Encoder of Zstandard frames, if the list has the codec.
    zstandard: Option<ZstandardEncoder>,
    /// The sector data as the frames hold it.
    sectors: Vec<u8>,
    /// The sector data with zero bytes in place of the parts that the reader restores.
    reduced_sectors: Vec<u8>,
    /// The subcode of all frames.
    subcode: Vec<u8>,
    /// The Deflate stream of the subcode with free space after it.
    subcode_stream: Vec<u8>,
    /// The result of the last codec.
    candidate: Vec<u8>,
}

/// The smallest result of a hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EncodedHunk {
    /// Index of the codec in the list.
    pub(crate) codec: u8,
    /// Number of bytes.
    pub(crate) length: usize,
}

impl HunkEncoder {
    /// Creates an encoder for a list of codecs.
    pub(crate) fn new(codecs: &[Codec]) -> Self {
        let uses = |codec| codecs.contains(&codec);
        Self {
            codecs: codecs.to_vec(),
            deflate: DeflateEncoder::new(),
            lzma: uses(Codec::Lzma).then(|| {
                LzmaEncoder::new(DICTIONARY_SIZE as u32, EndMarker::Omitted)
                    .expect("the size of a hunk is a valid dictionary size")
            }),
            flac: uses(Codec::Flac).then(|| {
                FrameEncoder::new(flac_properties(HUNK_SECTOR_SIZE), Level::Balanced)
                    .expect("the properties of CD audio are valid")
            }),
            zstandard: uses(Codec::Zstandard).then(ZstandardEncoder::new),
            sectors: vec![0; HUNK_SECTOR_SIZE],
            reduced_sectors: vec![0; HUNK_SECTOR_SIZE],
            subcode: vec![0; HUNK_SUBCODE_SIZE],
            subcode_stream: vec![0; maximum_encoded_length(HUNK_SUBCODE_SIZE)],
            candidate: vec![0; HUNK_SIZE],
        }
    }

    /// Encodes the frames of a hunk and writes the smallest result to the start of `output`. The
    /// first codec in the list wins for equal sizes.
    ///
    /// Returns `None` when no codec gives fewer bytes than the frames have. `output` has the size
    /// of a hunk, and the bytes after the result are unspecified.
    pub(crate) fn encode(&mut self, frames: &[u8], output: &mut Vec<u8>) -> Option<EncodedHunk> {
        let bitmap = self.split_frames(frames);
        let subcode_length = self
            .deflate
            .encode(&self.subcode, &mut self.subcode_stream)
            .expect("the output has space for the largest stream");

        // Sound compresses best with FLAC. A small first result ends the other codecs early.
        let first = if bitmap == [0; BITMAP_SIZE] {
            self.codecs.iter().position(|&codec| codec == Codec::Flac)
        } else {
            None
        };
        let others = (0..self.codecs.len()).filter(|&index| Some(index) != first);
        let mut best: Option<EncodedHunk> = None;
        for index in first.into_iter().chain(others) {
            let limit = match best {
                Some(best) if index < usize::from(best.codec) => best.length,
                Some(best) => best.length - 1,
                None => HUNK_SIZE - 1,
            };
            let length = match self.codecs[index] {
                Codec::Flac => self.encode_audio(subcode_length, limit),
                codec @ (Codec::Deflate | Codec::Lzma | Codec::Zstandard) => {
                    self.encode_data(codec, bitmap, subcode_length, limit)
                }
            };
            if let Some(length) = length {
                std::mem::swap(&mut self.candidate, output);
                best = Some(EncodedHunk {
                    codec: index as u8,
                    length,
                });
            }
        }
        best
    }

    /// Separates the sector data and the subcode. Returns the bitmap of the frames with parts that
    /// the reader restores.
    fn split_frames(&mut self, frames: &[u8]) -> [u8; BITMAP_SIZE] {
        let mut bitmap = [0; BITMAP_SIZE];
        let sectors = self.sectors.as_chunks_mut::<SECTOR_DATA_SIZE>().0;
        let reduced_sectors = self.reduced_sectors.as_chunks_mut::<SECTOR_DATA_SIZE>().0;
        let subcodes = self.subcode.as_chunks_mut::<SUBCODE_SIZE>().0;
        for (index, (((frame, sector), reduced_sector), subcode)) in frames
            .as_chunks::<FRAME_SIZE>()
            .0
            .iter()
            .zip(sectors)
            .zip(reduced_sectors)
            .zip(subcodes)
            .enumerate()
        {
            let (sector_part, subcode_part) = frame.split_at(SECTOR_DATA_SIZE);
            sector.copy_from_slice(sector_part);
            subcode.copy_from_slice(subcode_part);
            *reduced_sector = *sector;
            if has_valid_sync_and_parity(sector) {
                bitmap[index / 8] |= 1 << (index % 8);
                reduced_sector[..HEADER_OFFSET].fill(0);
                reduced_sector[P_PARITY_OFFSET..].fill(0);
            }
        }
        bitmap
    }

    /// Encodes the hunk with a general codec: the bitmap, the length of the stream of the sector
    /// data, this stream, and the stream of the subcode. Returns `None` above the limit.
    fn encode_data(
        &mut self,
        codec: Codec,
        bitmap: [u8; BITMAP_SIZE],
        deflated_subcode_length: usize,
        limit: usize,
    ) -> Option<usize> {
        let (header, streams) = self.candidate[..limit].split_at_mut_checked(STREAM_HEADER_SIZE)?;
        let deflated_subcode = &self.subcode_stream[..deflated_subcode_length];
        let sector_limit = streams.len().checked_sub(deflated_subcode_length);
        let (sector_length, subcode_stream) = match codec {
            Codec::Deflate => {
                let output = &mut streams[..sector_limit?];
                let length = self.deflate.encode(&self.reduced_sectors, output).ok()?;
                (length, deflated_subcode)
            }
            Codec::Lzma => {
                let output = &mut streams[..sector_limit?];
                let length = self
                    .lzma
                    .as_mut()?
                    .encode(&self.reduced_sectors, output)
                    .ok()?;
                (length, deflated_subcode)
            }
            Codec::Zstandard => {
                let (sector_stream, subcode_stream) = self
                    .zstandard
                    .as_mut()?
                    .encode(&self.reduced_sectors, &self.subcode);
                streams
                    .get_mut(..sector_stream.len())?
                    .copy_from_slice(sector_stream);
                (sector_stream.len(), subcode_stream)
            }
            Codec::Flac => return None,
        };
        let end = sector_length + subcode_stream.len();
        streams
            .get_mut(sector_length..end)?
            .copy_from_slice(subcode_stream);
        let (bitmap_part, length_part) = header.split_at_mut(BITMAP_SIZE);
        bitmap_part.copy_from_slice(&bitmap);
        length_part.copy_from_slice(&(sector_length as u16).to_be_bytes());
        Some(STREAM_HEADER_SIZE + end)
    }

    /// Encodes the hunk as audio: the FLAC frames of the sector data and the stream of the subcode.
    /// Returns `None` above the limit.
    fn encode_audio(&mut self, subcode_length: usize, limit: usize) -> Option<usize> {
        let sector_limit = limit.checked_sub(subcode_length)?;
        let sector_length = self
            .flac
            .as_mut()?
            .encode_big_endian(&self.sectors, &mut self.candidate[..sector_limit])
            .ok()?;
        let end = sector_length + subcode_length;
        self.candidate[sector_length..end].copy_from_slice(&self.subcode_stream[..subcode_length]);
        Some(end)
    }
}

/// Options of the Zstandard frames. The map holds a checksum of each hunk.
pub(crate) const ZSTANDARD_OPTIONS: EncodeOptions = EncodeOptions {
    checksum: false,
    ..EncodeOptions::DEFAULT
};

/// Encoder of the two Zstandard frames of a hunk.
struct ZstandardEncoder {
    /// The working memory.
    workspace: Vec<u8>,
    /// The frame of the sector data with free space after it.
    sector_stream: Vec<u8>,
    /// The frame of the subcode with free space after it.
    subcode_stream: Vec<u8>,
}

impl ZstandardEncoder {
    /// Creates an encoder for the size of a hunk.
    fn new() -> Self {
        let output =
            |size| vec![0; compress_bound(size).expect("the size of a hunk is a valid input size")];
        let workspace_size = |size| {
            compress_workspace_bound(ZSTANDARD_OPTIONS, size, 0)
                .expect("the size of a hunk is a valid input size")
        };
        let size = workspace_size(HUNK_SECTOR_SIZE).max(workspace_size(HUNK_SUBCODE_SIZE));
        Self {
            workspace: vec![0; size],
            sector_stream: output(HUNK_SECTOR_SIZE),
            subcode_stream: output(HUNK_SUBCODE_SIZE),
        }
    }

    /// Returns the frame of the sector data and the frame of the subcode.
    fn encode(&mut self, sectors: &[u8], subcode: &[u8]) -> (&[u8], &[u8]) {
        let workspace = &mut self.workspace;
        let mut encode = |input: &[u8], output: &mut [u8]| {
            compress_with_options(output, input, ZSTANDARD_OPTIONS, workspace)
                .expect("the output and the workspace have the largest size")
        };
        let sector_length = encode(sectors, &mut self.sector_stream);
        let subcode_length = encode(subcode, &mut self.subcode_stream);
        (
            &self.sector_stream[..sector_length],
            &self.subcode_stream[..subcode_length],
        )
    }
}

#[cfg(test)]
mod tests {
    use test_support::allocation::count_allocations;

    use super::*;
    use crate::test_image::{compress_hunk, test_frames};

    /// Lists of codecs in different orders.
    const LISTS: [&[Codec]; 7] = [
        &[Codec::Deflate],
        &[Codec::Lzma],
        &[Codec::Zstandard],
        &[Codec::Flac],
        &[Codec::Lzma, Codec::Deflate, Codec::Flac],
        &[Codec::Zstandard, Codec::Flac],
        &[Codec::Flac, Codec::Zstandard, Codec::Deflate, Codec::Lzma],
    ];

    /// Returns hunks with single kinds of content and with mixed content.
    fn test_hunks() -> Vec<Vec<u8>> {
        let frames = test_frames(64);
        let mut hunks: Vec<Vec<u8>> = frames.chunks(HUNK_SIZE).map(<[u8]>::to_vec).collect();
        for kind in 0..4 {
            hunks.push(
                frames
                    .chunks(FRAME_SIZE)
                    .skip(kind)
                    .step_by(4)
                    .take(FRAMES_PER_HUNK as usize)
                    .flatten()
                    .copied()
                    .collect(),
            );
        }
        hunks.push(vec![0; HUNK_SIZE]);
        hunks
    }

    /// Verifies that the Zstandard frames of a hunk have no checksum.
    #[test]
    fn zstandard_frames_have_no_checksum() {
        let mut encoder = ZstandardEncoder::new();
        let (sectors, subcode) = encoder.encode(&[1; HUNK_SECTOR_SIZE], &[2; HUNK_SUBCODE_SIZE]);
        for frame in [sectors, subcode] {
            assert!(!zstd_oxide::frame_header(frame).unwrap().checksum_flag);
        }
    }

    /// Verifies the result against the complete results of all codecs.
    #[test]
    fn the_smallest_result_wins() {
        for codecs in LISTS {
            let mut encoder = HunkEncoder::new(codecs);
            let mut output = vec![0; HUNK_SIZE];
            for hunk in test_hunks() {
                let expected = codecs
                    .iter()
                    .map(|codec| compress_hunk(codec.tag(), &hunk))
                    .enumerate()
                    .min_by_key(|(_, bytes)| bytes.len())
                    .filter(|(_, bytes)| bytes.len() < HUNK_SIZE);
                let result = encoder.encode(&hunk, &mut output);
                let found = result.map(|result| {
                    let bytes = output[..result.length].to_vec();
                    (usize::from(result.codec), bytes)
                });
                assert!(found == expected, "{codecs:?}");
            }
        }
    }

    /// Verifies that noise in all bytes of a hunk has no smaller result.
    #[test]
    fn noise_does_not_compress() {
        let mut random = crate::test_image::Random(3);
        let noise: Vec<u8> = (0..HUNK_SIZE).map(|_| random.below(256) as u8).collect();
        for codecs in LISTS {
            let mut output = vec![0; HUNK_SIZE];
            assert_eq!(HunkEncoder::new(codecs).encode(&noise, &mut output), None);
        }
    }

    /// Verifies that an encoder allocates no memory for hunks after the first ones.
    #[test]
    fn hunks_need_no_allocation() {
        for codecs in LISTS {
            let mut encoder = HunkEncoder::new(codecs);
            let mut output = vec![0; HUNK_SIZE];
            let hunks = test_hunks();
            let mut encode_all = || {
                for hunk in &hunks {
                    encoder.encode(hunk, &mut output);
                }
            };
            encode_all();
            assert_eq!(count_allocations(encode_all).0, 0, "{codecs:?}");
        }
    }
}
