//! An opened CHD file.

use std::io::{Read, Seek};

use crate::{
    ChdError, Hunk, MAXIMUM_DISC_FRAMES, Track,
    file_reader::FileReader,
    header::{Header, Layout},
    map::Map,
    metadata::read_tracks,
    track::TRACK_PADDING,
};

/// The header, the tracks and the hunk map of a CHD file with a CD-ROM.
///
/// The value does not keep the file. [`HunkDecoder`](crate::HunkDecoder) decodes the hunks.
#[derive(Clone, Debug)]
pub struct ChdImage {
    /// The sizes and codecs.
    layout: Layout,
    /// SHA-1 of the frames.
    raw_sha1: [u8; 20],
    /// The tracks of the disc.
    tracks: Vec<Track>,
    /// The storage of the hunks.
    map: Map,
}

impl ChdImage {
    /// Reads and checks the header, the metadata and the map of a file.
    ///
    /// The file has the following valid properties after a successful call:
    ///
    /// - The tracks have the numbers from 1 to at most
    ///   [`MAXIMUM_TRACK_COUNT`](crate::MAXIMUM_TRACK_COUNT) in order, and at least one frame.
    /// - All frames of the tracks are below [`frame_count`](Self::frame_count).
    /// - The tracks have at most [`MAXIMUM_DISC_FRAMES`] frames together.
    /// - The stored bytes of all hunks lie in the file.
    pub fn open(reader: &mut (impl Read + Seek + ?Sized)) -> Result<Self, ChdError> {
        let mut reader = FileReader::new(reader)?;
        let header = Header::read(&mut reader)?;
        let tracks = read_tracks(&mut reader, header.metadata_offset)?;
        let layout = header.layout()?;
        let track_end = tracks.last().map_or(0, |track| {
            track.first_frame + track.frames.next_multiple_of(TRACK_PADDING)
        });
        if track_end > layout.frame_count {
            return Err(ChdError::DamagedMetadata);
        }
        let disc_frames: u32 = tracks.iter().map(|track| track.frames).sum();
        if disc_frames > MAXIMUM_DISC_FRAMES {
            return Err(ChdError::DiscTooLarge(header.logical_size));
        }
        let map = Map::read(&mut reader, header.map_offset, &layout)?;
        Ok(Self {
            layout,
            raw_sha1: header.raw_sha1,
            tracks,
            map,
        })
    }

    /// Returns the tracks in the order of their numbers.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Returns the number of frames in the file with the padding of the tracks.
    pub fn frame_count(&self) -> u32 {
        self.layout.frame_count
    }

    /// Returns the number of frames in a hunk.
    ///
    /// The last hunk can have more frames than the file. The frames at and above
    /// [`frame_count`](Self::frame_count) have no meaning.
    pub fn frames_per_hunk(&self) -> u32 {
        self.layout.frames_per_hunk
    }

    /// Returns the number of bytes of the frames of a hunk.
    pub fn hunk_size(&self) -> usize {
        self.layout.hunk_size()
    }

    /// Returns the number of hunks.
    pub fn hunk_count(&self) -> u32 {
        self.layout.hunk_count
    }

    /// Returns the hunk with an index, or `None` at and above [`hunk_count`](Self::hunk_count).
    pub fn hunk(&self, index: u32) -> Option<Hunk> {
        self.map.hunk(index)
    }

    /// Returns the SHA-1 of all frames that the header declares. A file without compression can
    /// have zero bytes here.
    pub fn raw_sha1(&self) -> [u8; 20] {
        self.raw_sha1
    }

    /// Returns the sizes and codecs.
    pub(crate) fn layout(&self) -> &Layout {
        &self.layout
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use test_support::allocation::count_allocated_bytes;

    use super::*;
    use crate::{
        HunkDecoder,
        test_image::{Random, TestHunk, TestImage, compress_hunk, open, test_frames, track_entry},
    };

    /// Number of damaged files for each test file.
    const DAMAGE_ROUNDS: usize = 3000;

    /// Returns small files with all codecs and without compression.
    fn small_files() -> Vec<Vec<u8>> {
        let frames = test_frames(8);
        let mut files: Vec<Vec<u8>> = [*b"cdzl", *b"cdlz", *b"cdzs", *b"cdfl"]
            .map(|codec| {
                let mut image = TestImage::new(codec, 2, &frames);
                image.hunks[2] = TestHunk::Repeat(1);
                image.build()
            })
            .to_vec();
        let mut image = TestImage::new(*b"cdzl", 2, &frames);
        image.codecs.clear();
        image.hunks = frames
            .chunks(image.hunk_size as usize)
            .map(|frames| TestHunk::Uncompressed(frames.to_vec()))
            .collect();
        files.push(image.build());
        files
    }

    /// Decodes at most the first 16 hunks of a file.
    fn decode(file: &[u8]) -> Result<Vec<u8>, ChdError> {
        let image = open(file)?;
        let mut decoder = HunkDecoder::new(&image);
        let mut hunk_frames = vec![0; image.hunk_size()];
        let mut frames = Vec::new();
        for hunk in (0..16).map_while(|index| image.hunk(index)) {
            decoder.read_hunk(&mut Cursor::new(file), &hunk, &mut hunk_frames)?;
            frames.extend_from_slice(&hunk_frames);
        }
        Ok(frames)
    }

    /// Verifies that a file that ends early is an error for every length.
    #[test]
    fn every_cut_gives_an_error() {
        for file in small_files() {
            assert!(decode(&file).is_ok());
            for length in 0..file.len() {
                let result = open(&file[..length]);
                if length < 8 {
                    assert!(matches!(result, Err(ChdError::NotChd)), "{length}");
                } else {
                    assert!(matches!(result, Err(ChdError::Truncated)), "{length}");
                }
            }
        }
    }

    /// Verifies that random damage causes no panic and no wrong frames in compressed files.
    #[test]
    fn random_damage_causes_no_panic() {
        let mut random = Random(1);
        for file in small_files() {
            let is_compressed = file[16] != 0;
            let expected = decode(&file).unwrap();
            let map_offset = crate::test_image::map_offset(&file);
            for round in 0..DAMAGE_ROUNDS {
                let mut damaged = file.clone();
                let range = match round % 4 {
                    0 => 8..124,
                    1 => 124..300,
                    2 => map_offset..file.len(),
                    _ => 0..file.len(),
                };
                for _ in 0..=random.below(3) {
                    let index = range.start + random.below(range.len());
                    damaged[index] = match random.below(3) {
                        0 => 0,
                        1 => 0xFF,
                        _ => random.below(256) as u8,
                    };
                }
                if let Ok(frames) = decode(&damaged)
                    && is_compressed
                {
                    let length = frames.len().min(expected.len());
                    assert!(frames[..length] == expected[..length], "round {round}");
                }
            }
        }
    }

    /// Opens a file with tracks of the given sizes and the matching size of the data.
    fn open_tracks(track_frames: &[u32]) -> Result<ChdImage, ChdError> {
        let mut image = TestImage::new(*b"cdzl", 1, &test_frames(1));
        let frame_count: u32 = track_frames
            .iter()
            .map(|frames| frames.next_multiple_of(TRACK_PADDING))
            .sum();
        image.frame_count = u64::from(frame_count);
        image.metadata = (1..)
            .zip(track_frames)
            .map(|(number, &frames)| track_entry(number, frames))
            .collect();
        image.hunks.truncate(1);
        image
            .hunks
            .resize(frame_count as usize, TestHunk::RepeatSame);
        open(&image.build())
    }

    /// Verifies that the frames of all tracks without their padding count for the largest disc.
    #[test]
    fn disc_size_at_the_limit() {
        for tracks in [[450_000].as_slice(), &[225_001, 224_999]] {
            assert!(open_tracks(tracks).is_ok(), "{tracks:?}");
        }
        for tracks in [[450_001].as_slice(), &[225_001, 225_000], &[460_000]] {
            let result = open_tracks(tracks);
            assert!(
                matches!(result, Err(ChdError::DiscTooLarge(_))),
                "{tracks:?}"
            );
        }
    }

    /// Verifies that huge declared sizes without the data behind them need little memory.
    #[test]
    fn declared_sizes_allocate_little_memory() {
        let mut image = TestImage::new(*b"cdzl", 1, &test_frames(1));
        image.frame_count = 450_000;
        let mut file = image.build();
        let (bytes, result) = count_allocated_bytes(|| open(&file));
        assert!(matches!(result, Err(ChdError::DamagedMap)));
        assert!(bytes < 4096, "{bytes}");

        let map_offset = crate::test_image::map_offset(&file);
        file[map_offset..map_offset + 4].copy_from_slice(&3_000_000u32.to_be_bytes());
        let (bytes, result) = count_allocated_bytes(|| open(&file));
        assert!(matches!(result, Err(ChdError::Truncated)));
        assert!(bytes < 4096, "{bytes}");

        file[16..20].fill(0);
        let (bytes, result) = count_allocated_bytes(|| open(&file));
        assert!(matches!(result, Err(ChdError::Truncated)));
        assert!(bytes < 4096, "{bytes}");
    }

    /// Verifies the memory limit of the largest map, which fits a small file with long runs.
    #[test]
    fn the_largest_map_has_a_memory_limit() {
        let frames = test_frames(1);
        let mut image = TestImage::new(*b"cdzl", 1, &frames);
        image.frame_count = 450_000;
        image.hunks.truncate(1);
        image.hunks.resize(450_000, TestHunk::RepeatSame);
        let mut symbols = vec![0, 9];
        symbols.extend([8, 15, 15].repeat(450_000 / 274 + 1));
        image.symbols = Some(symbols);
        let file = image.build();
        assert!(file.len() < 6000);
        let (bytes, result) = count_allocated_bytes(|| open(&file));
        assert_eq!(result.unwrap().hunk_count(), 450_000);
        assert!(bytes < 10_000_000, "{bytes}");
    }

    /// Verifies the memory limit of a decoder for the largest hunks.
    #[test]
    fn a_decoder_has_a_memory_limit() {
        let frames = test_frames(428);
        let mut image = TestImage::new(*b"cdzl", 428, &frames);
        image.codecs = vec![*b"cdzl", *b"cdlz", *b"cdzs", *b"cdfl"];
        image.hunks[0] = TestHunk::Compressed(1, compress_hunk(*b"cdlz", &frames), 0);
        let image = open(&image.build()).unwrap();
        let (bytes, _decoder) = count_allocated_bytes(|| HunkDecoder::new(&image));
        assert!(bytes < 4 << 20, "{bytes}");
    }
}
