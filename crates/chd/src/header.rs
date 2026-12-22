//! The header of a CHD file.

use std::io::{Read, Seek};

use crate::{
    ChdError, FRAME_SIZE, MAXIMUM_DISC_FRAMES, MAXIMUM_TRACK_COUNT,
    file_reader::{FileReader, big_endian},
    track::TRACK_PADDING,
};

/// The first bytes of a CHD file.
pub(crate) const FILE_TAG: [u8; 8] = *b"MComprHD";

/// Number of bytes in the header.
pub(crate) const HEADER_LENGTH: usize = 124;

/// Version of the format.
pub(crate) const VERSION: u32 = 5;

/// Number of bytes at the start of the file that all versions of the format share.
const COMMON_LENGTH: usize = 16;

/// Number of codecs in the header.
pub(crate) const CODEC_COUNT: usize = 4;

/// Largest number of bytes in a hunk.
const MAXIMUM_HUNK_SIZE: usize = 1 << 20;

/// Largest number of frames in a file.
const MAXIMUM_FRAMES: u64 =
    MAXIMUM_DISC_FRAMES as u64 + MAXIMUM_TRACK_COUNT as u64 * (TRACK_PADDING as u64 - 1);

/// A codec of the frames of a CD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Deflate for the sector data and the subcode.
    Deflate,
    /// LZMA for the sector data and Deflate for the subcode.
    Lzma,
    /// Zstandard for the sector data and the subcode.
    Zstandard,
    /// FLAC for the sector data and Deflate for the subcode.
    Flac,
}

impl Codec {
    /// Returns the codec with a tag.
    fn from_tag(tag: [u8; 4]) -> Result<Self, ChdError> {
        match &tag {
            b"cdzl" => Ok(Self::Deflate),
            b"cdlz" => Ok(Self::Lzma),
            b"cdzs" => Ok(Self::Zstandard),
            b"cdfl" => Ok(Self::Flac),
            _ => Err(ChdError::UnsupportedCodec(tag)),
        }
    }

    /// Returns the tag that names the codec in the header of a file.
    pub fn tag(self) -> [u8; 4] {
        match self {
            Self::Deflate => *b"cdzl",
            Self::Lzma => *b"cdlz",
            Self::Zstandard => *b"cdzs",
            Self::Flac => *b"cdfl",
        }
    }
}

/// The values of the header without an interpretation of the sizes and codecs.
pub(crate) struct Header {
    /// Tags of the codecs. Unused places are zero.
    codec_tags: [[u8; 4]; CODEC_COUNT],
    /// Number of bytes of data.
    pub(crate) logical_size: u64,
    /// Position of the map in the file, or zero when the map is missing.
    pub(crate) map_offset: u64,
    /// Position of the first metadata entry in the file, or zero without metadata.
    pub(crate) metadata_offset: u64,
    /// Number of bytes in a hunk.
    hunk_size: u32,
    /// Number of bytes in a unit.
    unit_size: u32,
    /// SHA-1 of the data.
    pub(crate) raw_sha1: [u8; 20],
}

/// The sizes and codecs of a file with CD frames.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    /// Number of frames in the file.
    pub(crate) frame_count: u32,
    /// Number of frames in a hunk.
    pub(crate) frames_per_hunk: u32,
    /// Number of hunks in the file.
    pub(crate) hunk_count: u32,
    /// The codecs of the compressed hunks. A file without compression has none.
    pub(crate) codecs: [Option<Codec>; CODEC_COUNT],
}

impl Layout {
    /// Returns the number of bytes in a hunk.
    pub(crate) fn hunk_size(&self) -> usize {
        self.frames_per_hunk as usize * FRAME_SIZE
    }

    /// Returns whether the file has compressed hunks and a compressed map.
    pub(crate) fn is_compressed(&self) -> bool {
        self.codecs[0].is_some()
    }
}

impl Header {
    /// Reads the header and checks the version and the need for a parent.
    pub(crate) fn read(
        reader: &mut FileReader<'_, impl Read + Seek + ?Sized>,
    ) -> Result<Self, ChdError> {
        let tag = match reader.read_array::<{ FILE_TAG.len() }>(0) {
            Err(ChdError::Truncated) => return Err(ChdError::NotChd),
            result => result?,
        };
        if tag != FILE_TAG {
            return Err(ChdError::NotChd);
        }
        let common = reader.read_array::<COMMON_LENGTH>(0)?;
        let version = number(&common, 12);
        if version != VERSION {
            return Err(ChdError::UnsupportedVersion(version));
        }
        let header = reader.read_array::<HEADER_LENGTH>(0)?;
        if number(&header, 8) as usize != HEADER_LENGTH {
            return Err(ChdError::DamagedHeader);
        }
        if header[104..HEADER_LENGTH].iter().any(|&byte| byte != 0) {
            return Err(ChdError::ParentRequired);
        }
        let mut codec_tags = [[0; 4]; CODEC_COUNT];
        codec_tags.copy_from_slice(header[16..32].as_chunks().0);
        let mut raw_sha1 = [0; 20];
        raw_sha1.copy_from_slice(&header[64..84]);
        Ok(Self {
            codec_tags,
            logical_size: big_endian(&header[32..40]),
            map_offset: big_endian(&header[40..48]),
            metadata_offset: big_endian(&header[48..56]),
            hunk_size: number(&header, 56),
            unit_size: number(&header, 60),
            raw_sha1,
        })
    }

    /// Checks the sizes and the codecs of a file with CD tracks.
    pub(crate) fn layout(&self) -> Result<Layout, ChdError> {
        if self.unit_size as usize != FRAME_SIZE {
            return Err(ChdError::UnsupportedUnitSize(self.unit_size));
        }
        let hunk_size = self.hunk_size as usize;
        if hunk_size == 0 || hunk_size > MAXIMUM_HUNK_SIZE || !hunk_size.is_multiple_of(FRAME_SIZE)
        {
            return Err(ChdError::UnsupportedHunkSize(self.hunk_size));
        }
        let codecs = self.codecs()?;
        if !self.logical_size.is_multiple_of(FRAME_SIZE as u64) {
            return Err(ChdError::DamagedHeader);
        }
        let frame_count = self.logical_size / FRAME_SIZE as u64;
        if frame_count > MAXIMUM_FRAMES {
            return Err(ChdError::DiscTooLarge(self.logical_size));
        }
        let frame_count = frame_count as u32;
        let frames_per_hunk = (hunk_size / FRAME_SIZE) as u32;
        Ok(Layout {
            frame_count,
            frames_per_hunk,
            hunk_count: frame_count.div_ceil(frames_per_hunk),
            codecs,
        })
    }

    /// Returns the codecs. Only unused places can follow an unused place.
    fn codecs(&self) -> Result<[Option<Codec>; CODEC_COUNT], ChdError> {
        let used = self
            .codec_tags
            .iter()
            .take_while(|&&tag| tag != [0; 4])
            .count();
        if self.codec_tags[used..].iter().any(|&tag| tag != [0; 4]) {
            return Err(ChdError::DamagedHeader);
        }
        let mut codecs = [None; CODEC_COUNT];
        for (codec, &tag) in codecs.iter_mut().zip(&self.codec_tags[..used]) {
            *codec = Some(Codec::from_tag(tag)?);
        }
        Ok(codecs)
    }
}

/// Returns the number with 4 bytes at an offset.
fn number(bytes: &[u8], offset: usize) -> u32 {
    big_endian(&bytes[offset..offset + 4]) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_image::{TestHunk, TestImage, open, test_frames};

    /// Returns a small valid file.
    fn valid_file() -> Vec<u8> {
        TestImage::new(*b"cdzl", 2, &test_frames(4)).build()
    }

    /// Returns a valid file after a change of the bytes at an offset.
    fn changed_file(offset: usize, bytes: &[u8]) -> Vec<u8> {
        let mut file = valid_file();
        file[offset..offset + bytes.len()].copy_from_slice(bytes);
        file
    }

    /// Verifies the values of a valid file.
    #[test]
    fn values_of_a_valid_file() {
        let sha1: Vec<u8> = (1..=20).collect();
        let image = open(&changed_file(64, &sha1)).unwrap();
        assert_eq!(image.raw_sha1().as_slice(), sha1);
        assert_eq!(image.frame_count(), 4);
        assert_eq!(image.frames_per_hunk(), 2);
        assert_eq!(image.hunk_count(), 2);
        assert_eq!(image.hunk_size(), 4896);
    }

    /// Verifies the error for files with other content.
    #[test]
    fn other_files_are_no_chd_files() {
        for file in [
            b"".as_slice(),
            b"MComprH",
            b"MComprHX and more data",
            &changed_file(0, b"m"),
        ] {
            assert!(matches!(open(file), Err(ChdError::NotChd)));
        }
    }

    /// Verifies that other versions are named, also when their header is shorter.
    #[test]
    fn other_versions_are_refused() {
        for version in [0, 1, 4, 6, u32::MAX] {
            let mut file = changed_file(12, &version.to_be_bytes());
            assert!(
                matches!(open(&file), Err(ChdError::UnsupportedVersion(found)) if found == version)
            );
            file.truncate(108);
            assert!(matches!(open(&file), Err(ChdError::UnsupportedVersion(_))));
        }
    }

    /// Verifies the errors for a wrong header length and for a parent.
    #[test]
    fn header_length_and_parent() {
        let file = changed_file(8, &120u32.to_be_bytes());
        assert!(matches!(open(&file), Err(ChdError::DamagedHeader)));
        for offset in [104, 123] {
            let file = changed_file(offset, &[1]);
            assert!(matches!(open(&file), Err(ChdError::ParentRequired)));
        }
    }

    /// Verifies the limits of the unit size and of the hunk size.
    #[test]
    fn sizes_at_the_limits() {
        for size in [0, 512, 2352, 2447, 2449] {
            let file = changed_file(60, &u32::to_be_bytes(size));
            assert!(
                matches!(open(&file), Err(ChdError::UnsupportedUnitSize(found)) if found == size)
            );
        }
        for size in [0, 2447, 2449, 429 * 2448, 1 << 20, u32::MAX] {
            let file = changed_file(56, &size.to_be_bytes());
            assert!(
                matches!(open(&file), Err(ChdError::UnsupportedHunkSize(found)) if found == size)
            );
        }
        let largest = TestImage::new(*b"cdzl", 428, &test_frames(4)).build();
        assert_eq!(open(&largest).unwrap().frames_per_hunk(), 428);
    }

    /// Verifies the limit of the data size.
    #[test]
    fn data_size_at_the_limit() {
        let mut image = TestImage::new(*b"cdzl", 1, &test_frames(4));
        image.frame_count = MAXIMUM_FRAMES;
        image
            .hunks
            .resize(MAXIMUM_FRAMES as usize, TestHunk::RepeatSame);
        let opened = open(&image.build()).unwrap();
        assert_eq!(opened.hunk_count(), 450_297);
        assert_eq!(opened.hunk(450_296).unwrap().source(), 0);

        image.frame_count += 1;
        assert!(matches!(
            open(&image.build()),
            Err(ChdError::DiscTooLarge(1_102_329_504))
        ));
        let file = changed_file(32, &u64::MAX.to_be_bytes());
        assert!(matches!(open(&file), Err(ChdError::DamagedHeader)));
        let file = changed_file(32, &(4 * 2448 + 1u64).to_be_bytes());
        assert!(matches!(open(&file), Err(ChdError::DamagedHeader)));
    }

    /// Verifies the errors for unknown codecs and for a gap in the list of the codecs.
    #[test]
    fn unknown_codecs_are_refused() {
        for (offset, tag) in [(16, b"zlib"), (20, b"avhu"), (16, b"\0\0\0x")] {
            let file = changed_file(offset, tag);
            assert!(matches!(open(&file), Err(ChdError::UnsupportedCodec(found)) if found == *tag));
        }
        let file = changed_file(24, b"cdfl");
        assert!(matches!(open(&file), Err(ChdError::DamagedHeader)));
        let file = changed_file(20, b"cdflcdzscdlz");
        assert!(open(&file).is_ok());
    }
}
