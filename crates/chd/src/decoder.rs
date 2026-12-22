//! The decoder of the hunks.

use std::io::{Read, Seek, SeekFrom};

use common::cd_sector::restore_sync_and_parity;
use deflate::Decoder as DeflateDecoder;
use flac::{FrameDecoder, FrameProperties};
use lzma::{DecodeStatus, LzmaDecoder, StreamEnd};
use zstd_oxide::{DecodeOptions, decompress_frame, decompress_workspace_bound};

use crate::{
    ChdError, ChdImage, FRAME_SIZE, Hunk, SECTOR_DATA_SIZE, SUBCODE_SIZE, checksum::checksum,
    header::Codec, map::Storage,
};

/// Hunks with at least this number of bytes have a stream length of 3 bytes.
pub(crate) const LONG_STREAM_LENGTH_HUNK_SIZE: usize = 65536;

/// Smallest dictionary of the LZMA decoder.
pub(crate) const MINIMUM_DICTIONARY_SIZE: usize = 4096;

/// Number of bytes of a stereo sample.
const STEREO_SAMPLE_SIZE: usize = 4;

/// Largest number of stereo samples in a FLAC frame.
const MAXIMUM_BLOCK_SIZE: usize = 2352;

/// Decoder of the hunks of one [`ChdImage`].
///
/// The decoder allocates all its memory at creation. Each thread needs an own decoder. A failed
/// hunk has no effect on the hunks after it.
pub struct HunkDecoder {
    /// Decoder of raw Deflate streams.
    deflate: DeflateDecoder,
    /// Decoder of LZMA streams, if the file uses them.
    lzma: Option<LzmaDecoder>,
    /// Decoder of FLAC frames, if the file uses them.
    flac: Option<FrameDecoder>,
    /// Working memory for Zstandard frames. It is empty if the file does not use them.
    zstandard_workspace: Vec<u8>,
    /// The decoded sector data of all frames.
    sector_data: Vec<u8>,
    /// The decoded subcode of all frames.
    subcode: Vec<u8>,
    /// The stored bytes of the hunk that [`HunkDecoder::read_hunk`] decodes.
    stored: Vec<u8>,
}

impl HunkDecoder {
    /// Creates a decoder for the hunks of a file.
    pub fn new(image: &ChdImage) -> Self {
        let layout = image.layout();
        let uses = |codec: Codec| layout.codecs.contains(&Some(codec));
        let frame_count = layout.frames_per_hunk as usize;
        let sector_data_size = frame_count * SECTOR_DATA_SIZE;
        Self {
            deflate: DeflateDecoder::new(),
            lzma: uses(Codec::Lzma).then(|| {
                let dictionary_size = layout.hunk_size().max(MINIMUM_DICTIONARY_SIZE) as u32;
                LzmaDecoder::new(dictionary_size, StreamEnd::Marker)
                    .expect("the size of a hunk is a valid dictionary size")
            }),
            flac: uses(Codec::Flac).then(|| {
                FrameDecoder::new(flac_properties(sector_data_size))
                    .expect("the properties of CD audio are valid")
            }),
            zstandard_workspace: if uses(Codec::Zstandard) {
                vec![0; decompress_workspace_bound()]
            } else {
                Vec::new()
            },
            sector_data: vec![0; sector_data_size],
            subcode: vec![0; frame_count * SUBCODE_SIZE],
            stored: vec![0; layout.hunk_size()],
        }
    }

    /// Reads a hunk from the file and decodes it like [`decode`](Self::decode).
    ///
    /// # Panics
    ///
    /// Panics when `output` has another length than [`ChdImage::hunk_size`].
    pub fn read_hunk(
        &mut self,
        reader: &mut (impl Read + Seek + ?Sized),
        hunk: &Hunk,
        output: &mut [u8],
    ) -> Result<(), ChdError> {
        self.assert_output_size(output);
        let range = hunk.stored_range();
        let length = (range.end - range.start) as usize;
        let mut stored = std::mem::take(&mut self.stored);
        let result = match stored.get_mut(..length) {
            Some(bytes) => reader
                .seek(SeekFrom::Start(range.start))
                .and_then(|_| reader.read_exact(bytes))
                .map_err(ChdError::from)
                .and_then(|()| self.decode(hunk, bytes, output)),
            None => Err(ChdError::DamagedHunk(hunk.index())),
        };
        self.stored = stored;
        result
    }

    /// Decodes a hunk from its stored bytes and writes its frames to `output`.
    ///
    /// `stored` holds the bytes of the file in the range [`Hunk::stored_range`]. A frame has
    /// [`FRAME_SIZE`] bytes: the sector data and the subcode as the file holds them. The checksum
    /// of the frames is verified, if the file has one. After an error the contents of `output`
    /// are unspecified.
    ///
    /// # Panics
    ///
    /// Panics when `output` has another length than [`ChdImage::hunk_size`].
    pub fn decode(
        &mut self,
        hunk: &Hunk,
        stored: &[u8],
        output: &mut [u8],
    ) -> Result<(), ChdError> {
        self.assert_output_size(output);
        self.decode_storage(hunk.storage(), stored, output)
            .ok_or(ChdError::DamagedHunk(hunk.index()))
    }

    /// Panics when the output has another size than a hunk.
    fn assert_output_size(&self, output: &[u8]) {
        assert_eq!(
            output.len(),
            self.sector_data.len() + self.subcode.len(),
            "the output must have the size of a hunk"
        );
    }

    /// Decodes the stored bytes of a hunk. Returns `None` for invalid data or a wrong checksum.
    fn decode_storage(&mut self, storage: Storage, stored: &[u8], output: &mut [u8]) -> Option<()> {
        let expected = match storage {
            Storage::Compressed {
                length,
                checksum,
                codec,
                ..
            } => {
                if stored.len() != length as usize {
                    return None;
                }
                match codec {
                    Codec::Flac => self.decode_audio(stored, output)?,
                    Codec::Deflate | Codec::Lzma | Codec::Zstandard => {
                        self.decode_data(codec, stored, output)?;
                    }
                }
                Some(checksum)
            }
            Storage::Uncompressed { checksum, .. } => {
                if stored.len() != output.len() {
                    return None;
                }
                output.copy_from_slice(stored);
                checksum
            }
            Storage::Zero => {
                if !stored.is_empty() {
                    return None;
                }
                output.fill(0);
                None
            }
        };
        expected
            .is_none_or(|expected| checksum(output) == expected)
            .then_some(())
    }

    /// Decodes a hunk with a general codec: a bitmap of the frames without parity, the length of
    /// the stream of the sector data, this stream, and the stream of the subcode.
    fn decode_data(&mut self, codec: Codec, stored: &[u8], output: &mut [u8]) -> Option<()> {
        let bitmap_size = (output.len() / FRAME_SIZE).div_ceil(8);
        let length_size = if output.len() < LONG_STREAM_LENGTH_HUNK_SIZE {
            2
        } else {
            3
        };
        let (bitmap, rest) = stored.split_at_checked(bitmap_size)?;
        let (length, rest) = rest.split_at_checked(length_size)?;
        let length = length
            .iter()
            .fold(0, |length, &byte| (length << 8) | usize::from(byte));
        let (sector_stream, subcode_stream) = rest.split_at_checked(length)?;

        match codec {
            Codec::Deflate => {
                inflate(&mut self.deflate, sector_stream, &mut self.sector_data)?;
                inflate(&mut self.deflate, subcode_stream, &mut self.subcode)?;
            }
            Codec::Lzma => {
                let lzma = self.lzma.as_mut()?;
                decode_lzma(lzma, sector_stream, &mut self.sector_data)?;
                inflate(&mut self.deflate, subcode_stream, &mut self.subcode)?;
            }
            Codec::Zstandard => {
                let workspace = &mut self.zstandard_workspace;
                decode_zstandard(sector_stream, &mut self.sector_data, workspace)?;
                decode_zstandard(subcode_stream, &mut self.subcode, workspace)?;
            }
            Codec::Flac => return None,
        }

        self.write_frames(output);
        for (index, frame) in output
            .as_chunks_mut::<FRAME_SIZE>()
            .0
            .iter_mut()
            .enumerate()
        {
            if bitmap[index / 8] >> (index % 8) & 1 != 0 {
                restore_sync_and_parity(frame.first_chunk_mut()?);
            }
        }
        Some(())
    }

    /// Decodes a hunk of audio: the FLAC frames of the sector data and the stream of the subcode.
    fn decode_audio(&mut self, stored: &[u8], output: &mut [u8]) -> Option<()> {
        let length = self
            .flac
            .as_mut()?
            .decode_big_endian(stored, &mut self.sector_data)
            .ok()?;
        inflate(&mut self.deflate, stored.get(length..)?, &mut self.subcode)?;
        self.write_frames(output);
        Some(())
    }

    /// Joins the sector data and the subcode of each frame.
    fn write_frames(&self, output: &mut [u8]) {
        let sectors = self.sector_data.as_chunks::<SECTOR_DATA_SIZE>().0;
        let subcodes = self.subcode.as_chunks::<SUBCODE_SIZE>().0;
        for ((frame, sector), subcode) in output
            .as_chunks_mut::<FRAME_SIZE>()
            .0
            .iter_mut()
            .zip(sectors)
            .zip(subcodes)
        {
            let (sector_part, subcode_part) = frame.split_at_mut(SECTOR_DATA_SIZE);
            sector_part.copy_from_slice(sector);
            subcode_part.copy_from_slice(subcode);
        }
    }
}

/// Decodes a Deflate stream. The stream must take all input and fill the output.
fn inflate(decoder: &mut DeflateDecoder, input: &[u8], output: &mut [u8]) -> Option<()> {
    let lengths = decoder.decode(input, output).ok()?;
    (lengths.consumed == input.len() && lengths.produced == output.len()).then_some(())
}

/// Decodes an LZMA stream without an end marker. The stream must take all input and fill the
/// output.
fn decode_lzma(decoder: &mut LzmaDecoder, input: &[u8], output: &mut [u8]) -> Option<()> {
    decoder.reset(StreamEnd::OutputSize(output.len() as u64));
    let progress = decoder.decode(input, output, true).ok()?;
    (progress.status == DecodeStatus::Finished
        && progress.input_consumed == input.len()
        && progress.output_written == output.len())
    .then_some(())
}

/// Decodes a Zstandard frame. The frame must take all input and fill the output.
fn decode_zstandard(input: &[u8], output: &mut [u8], workspace: &mut [u8]) -> Option<()> {
    let frame = decompress_frame(output, input, DecodeOptions::DEFAULT, workspace).ok()?;
    (frame.read == input.len() && frame.written == output.len()).then_some(())
}

/// Returns the properties of the FLAC frames of a hunk.
pub(crate) fn flac_properties(sector_data_size: usize) -> FrameProperties {
    FrameProperties {
        sample_rate: 44100,
        channels: 2,
        bits_per_sample: 16,
        block_size: flac_block_size(sector_data_size),
    }
}

/// Returns the number of stereo samples in a FLAC frame: all samples of the hunk, halved until
/// they fit the largest block.
fn flac_block_size(sector_data_size: usize) -> u16 {
    let mut block_size = sector_data_size / STEREO_SAMPLE_SIZE;
    while block_size > MAXIMUM_BLOCK_SIZE {
        block_size /= 2;
    }
    block_size as u16
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use test_support::allocation::count_allocations;

    use super::*;
    use crate::test_image::{
        TestHunk, TestImage, compress_flac, compress_hunk, compress_lzma, compress_zstandard,
        deflate, join_streams, open, split_hunk, test_frames,
    };

    /// The tags of all codecs.
    const CODEC_TAGS: [[u8; 4]; 4] = [*b"cdzl", *b"cdlz", *b"cdzs", *b"cdfl"];

    /// A function that compresses bytes.
    type Encoder = fn(&[u8]) -> Vec<u8>;

    /// Number of frames in the hunks of the damaged files.
    const HUNK_FRAMES: usize = 8;

    /// Decodes all hunks of a file.
    fn decode_all(file: &[u8]) -> Result<Vec<u8>, ChdError> {
        let image = open(file)?;
        let mut decoder = HunkDecoder::new(&image);
        let mut frames = vec![0xEE; image.hunk_count() as usize * image.hunk_size()];
        for (index, output) in frames.chunks_mut(image.hunk_size()).enumerate() {
            let hunk = image.hunk(index as u32).unwrap();
            decoder.read_hunk(&mut std::io::Cursor::new(file), &hunk, output)?;
        }
        Ok(frames)
    }

    /// Decodes a file with a single hunk of compressed bytes and the correct checksum.
    fn decode_bytes(codec: [u8; 4], frames: &[u8], bytes: Vec<u8>) -> Result<Vec<u8>, ChdError> {
        let mut image = TestImage::new(codec, frames.len() / FRAME_SIZE, frames);
        image.hunks = vec![TestHunk::Compressed(0, bytes, checksum(frames))];
        decode_all(&image.build())
    }

    /// Asserts that a file with a single hunk of compressed bytes has a damaged hunk.
    fn assert_damaged(codec: [u8; 4], frames: &[u8], bytes: Vec<u8>) {
        assert!(matches!(
            decode_bytes(codec, frames, bytes),
            Err(ChdError::DamagedHunk(0))
        ));
    }

    /// Verifies all codecs with hunk sizes around the limits of the length field, the bitmap and
    /// the FLAC blocks. The last hunk of each file has frames past the end of the data.
    #[test]
    fn all_codecs_and_hunk_sizes() {
        for hunk_frames in [1, 4, 7, 8, 9, 26, 27, 40] {
            let frames = test_frames(hunk_frames + 5);
            for codec in CODEC_TAGS {
                let decoded = decode_all(&TestImage::new(codec, hunk_frames, &frames).build());
                let decoded = decoded.unwrap();
                assert!(decoded.starts_with(&frames), "{hunk_frames} {codec:?}");
                assert!(decoded[frames.len()..].iter().all(|&byte| byte == 0));
            }
        }
    }

    /// Verifies the largest hunk size with all codecs.
    #[test]
    fn largest_hunk() {
        let frames = test_frames(428);
        for codec in CODEC_TAGS {
            let bytes = compress_hunk(codec, &frames);
            assert!(decode_bytes(codec, &frames, bytes).unwrap() == frames);
        }
    }

    /// Verifies a file with all codecs, hunks without compression, and repeated hunks.
    #[test]
    fn mixed_hunks() {
        let frames = test_frames(8);
        let mut image = TestImage::new(*b"cdzl", 1, &frames);
        image.codecs = CODEC_TAGS.to_vec();
        for (index, hunk) in frames.chunks(FRAME_SIZE).enumerate().take(4) {
            let bytes = compress_hunk(CODEC_TAGS[index], hunk);
            image.hunks[index] = TestHunk::Compressed(index as u8, bytes, checksum(hunk));
        }
        image.hunks[4] = TestHunk::Uncompressed(frames[4 * FRAME_SIZE..5 * FRAME_SIZE].to_vec());
        image.hunks[5] = TestHunk::Repeat(3);
        let mut expected = frames[..5 * FRAME_SIZE].to_vec();
        expected.extend_from_slice(&frames[3 * FRAME_SIZE..4 * FRAME_SIZE]);
        expected.extend_from_slice(&frames[6 * FRAME_SIZE..]);
        assert!(decode_all(&image.build()).unwrap() == expected);
    }

    /// Verifies the frames of a file without compression and the hunks of zero bytes.
    #[test]
    fn files_without_compression() {
        let frames = test_frames(4);
        let mut image = TestImage::new(*b"cdzl", 2, &frames);
        image.codecs.clear();
        image.hunks = vec![
            TestHunk::Type(0),
            TestHunk::Uncompressed(frames[2 * FRAME_SIZE..].to_vec()),
        ];
        let mut expected = frames;
        expected[..2 * FRAME_SIZE].fill(0);
        assert!(decode_all(&image.build()).unwrap() == expected);
    }

    /// Verifies that a wrong checksum is an error for all codecs and without compression, and that
    /// the error names a repeated hunk.
    #[test]
    fn wrong_checksums_are_detected() {
        let frames = test_frames(HUNK_FRAMES);
        for codec in CODEC_TAGS {
            let mut image = TestImage::new(codec, HUNK_FRAMES, &frames);
            let TestHunk::Compressed(_, _, checksum) = &mut image.hunks[0] else {
                panic!("the hunk is compressed");
            };
            *checksum ^= 1;
            assert!(matches!(
                decode_all(&image.build()),
                Err(ChdError::DamagedHunk(0))
            ));
        }

        let mut image = TestImage::new(*b"cdzl", 1, &test_frames(4));
        image.hunks[1] = TestHunk::Uncompressed(test_frames(1));
        image.hunks[2] = TestHunk::Repeat(1);
        let mut file = image.build();
        let opened = open(&file).unwrap();
        let hunk = opened.hunk(2).unwrap();
        file[hunk.stored_range().start as usize + 100] ^= 1;
        let mut decoder = HunkDecoder::new(&opened);
        let mut output = vec![0; FRAME_SIZE];
        let result = decoder.read_hunk(&mut std::io::Cursor::new(&file), &hunk, &mut output);
        assert!(matches!(result, Err(ChdError::DamagedHunk(2))));
    }

    /// Verifies that streams with fewer or more bytes of output than a hunk are errors.
    #[test]
    fn streams_with_a_wrong_output_size_are_refused() {
        let frames = test_frames(HUNK_FRAMES);
        let (bitmap, sectors, subcodes) = split_hunk(&frames, true);
        let resized = |data: &[u8], change: isize| {
            let mut data = data.to_vec();
            data.resize(data.len().strict_add_signed(change), 0);
            data
        };
        let encoders: [([u8; 4], Encoder, Encoder); 3] = [
            (*b"cdzl", deflate, deflate),
            (*b"cdlz", compress_lzma, deflate),
            (*b"cdzs", compress_zstandard, compress_zstandard),
        ];
        for (codec, encode_sectors, encode_subcode) in encoders {
            for (sector_change, subcode_change) in [(0, 0), (-1, 0), (1, 0), (0, -1), (0, 1)] {
                let bytes = join_streams(
                    &bitmap,
                    &encode_sectors(&resized(&sectors, sector_change)),
                    &encode_subcode(&resized(&subcodes, subcode_change)),
                    frames.len(),
                );
                if (sector_change, subcode_change) == (0, 0) {
                    assert!(decode_bytes(codec, &frames, bytes).unwrap() == frames);
                } else {
                    assert_damaged(codec, &frames, bytes);
                }
            }
        }

        let audio = &test_frames(3)[2 * FRAME_SIZE..];
        let frames = audio.repeat(HUNK_FRAMES);
        let (_, sectors, subcodes) = split_hunk(&frames, false);
        for (sector_change, subcode_change) in [(-2352, 0), (2352, 0), (0, -1), (0, 1)] {
            let bytes = [
                compress_flac(&resized(&sectors, sector_change)),
                deflate(&resized(&subcodes, subcode_change)),
            ]
            .concat();
            assert_damaged(*b"cdfl", &frames, bytes);
        }
    }

    /// Verifies that streams must take exactly their stored length.
    #[test]
    fn streams_with_a_wrong_stored_length_are_refused() {
        let frames = test_frames(HUNK_FRAMES);
        let length_offset = HUNK_FRAMES.div_ceil(8);
        for codec in CODEC_TAGS {
            let bytes = compress_hunk(codec, &frames);
            let longer = [bytes.as_slice(), &[0]].concat();
            assert_damaged(codec, &frames, longer);
            assert!(matches!(
                decode_bytes(codec, &frames, Vec::new()),
                Err(ChdError::DamagedMap)
            ));
            for length in [1, length_offset, length_offset + 1, bytes.len() - 1] {
                assert_damaged(codec, &frames, bytes[..length].to_vec());
            }
            if codec == *b"cdfl" {
                continue;
            }
            let field = [bytes[length_offset], bytes[length_offset + 1]];
            let sector_length = u16::from_be_bytes(field);
            for wrong in [0, sector_length - 1, sector_length + 1, u16::MAX] {
                let mut bytes = bytes.clone();
                bytes[length_offset..length_offset + 2].copy_from_slice(&wrong.to_be_bytes());
                assert_damaged(codec, &frames, bytes);
            }

            // A byte between the two streams belongs to the first one.
            let end = length_offset + 2 + usize::from(sector_length);
            let mut bytes = bytes;
            bytes.insert(end, 0);
            let field = (sector_length + 1).to_be_bytes();
            bytes[length_offset..length_offset + 2].copy_from_slice(&field);
            assert_damaged(codec, &frames, bytes);
        }
    }

    /// Verifies that a decoder gives correct frames after an error.
    #[test]
    fn a_decoder_works_after_an_error() {
        let frames = test_frames(HUNK_FRAMES);
        for codec in CODEC_TAGS {
            let file = TestImage::new(codec, HUNK_FRAMES, &frames).build();
            let image = open(&file).unwrap();
            let hunk = image.hunk(0).unwrap();
            let range = hunk.stored_range();
            let stored = &file[range.start as usize..range.end as usize];
            let mut decoder = HunkDecoder::new(&image);
            let mut output = vec![0; image.hunk_size()];
            for index in (0..stored.len()).step_by(stored.len() / 20) {
                let mut damaged = stored.to_vec();
                damaged[index] ^= 0x10;
                let _ = decoder.decode(&hunk, &damaged, &mut output);
                decoder.decode(&hunk, stored, &mut output).unwrap();
                assert!(output == frames);
            }
        }
    }

    /// Verifies the panic for an output with a wrong length and that the decoder works after it.
    #[test]
    fn a_wrong_output_length_panics() {
        let frames = test_frames(HUNK_FRAMES);
        let file = TestImage::new(*b"cdzl", HUNK_FRAMES, &frames).build();
        let image = open(&file).unwrap();
        let hunk = image.hunk(0).unwrap();
        let mut decoder = HunkDecoder::new(&image);
        let mut reader = std::io::Cursor::new(&file);
        let mut output = vec![0; image.hunk_size() + 1];
        for length in [0, image.hunk_size() - 1, image.hunk_size() + 1] {
            let result = catch_unwind(AssertUnwindSafe(|| {
                decoder.read_hunk(&mut reader, &hunk, &mut output[..length])
            }));
            assert!(result.is_err(), "{length}");
        }
        output.pop();
        decoder.read_hunk(&mut reader, &hunk, &mut output).unwrap();
        assert!(output == frames);
    }

    /// Verifies that the decode of a hunk allocates no memory.
    #[test]
    fn decoding_allocates_nothing() {
        let frames = test_frames(HUNK_FRAMES);
        for codec in CODEC_TAGS {
            let file = TestImage::new(codec, HUNK_FRAMES, &frames).build();
            let image = open(&file).unwrap();
            let hunk = image.hunk(0).unwrap();
            let mut decoder = HunkDecoder::new(&image);
            let mut output = vec![0; image.hunk_size()];
            let mut reader = std::io::Cursor::new(&file);
            let (allocations, result) =
                count_allocations(|| decoder.read_hunk(&mut reader, &hunk, &mut output));
            result.unwrap();
            assert_eq!(allocations, 0, "{codec:?}");
        }
    }

    /// Verifies the block sizes of the FLAC frames for the default hunk and at the limits.
    #[test]
    fn flac_block_sizes() {
        for (frames, block_size) in [(1, 588), (4, 2352), (5, 1470), (8, 2352), (27, 1984)] {
            assert_eq!(flac_block_size(frames * SECTOR_DATA_SIZE), block_size);
        }
    }
}
