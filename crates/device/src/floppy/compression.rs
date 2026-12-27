//! The compression around a floppy disk image file.
//!
//! The last ending of the file name selects the compression, for example `game.d88.gz`. The name
//! without this ending names the format of the image.

use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use deflate::{GzipError, compress_gzip, decompress_gzip_with_limit};
use lzma::{LzipError, compress_lzip, decompress_lzip_with_limit};
use zstd_oxide::{
    EncodeOptions, ErrorCode, compress_bound, compress_with_options, compress_workspace_bound,
    decompress, decompress_workspace_bound, frame_content_size,
};

/// The largest decompressed size of an image. It bounds the memory that a damaged file takes.
const MAXIMUM_IMAGE_SIZE: usize = 64 << 20;

/// The first size of the Zstandard output for a file without a content size.
const FIRST_OUTPUT_SIZE: usize = 2 << 20;

/// The endings of compressed files in lowercase without the dot.
pub const COMPRESSION_EXTENSIONS: &[&str] = &["lz", "gz", "zst"];

/// The compression around an image file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// The lzip format (.lz).
    Lzip,
    /// The gzip format (.gz).
    Gzip,
    /// The Zstandard format (.zst).
    Zstandard,
}

/// Cause of a failed compression or decompression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionError {
    /// The lzip file is invalid.
    Lzip(LzipError),
    /// The gzip file is invalid.
    Gzip(GzipError),
    /// The Zstandard file is invalid.
    Zstandard(ErrorCode),
    /// The decompressed image exceeds the size limit.
    TooLarge,
}

impl fmt::Display for CompressionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lzip(error) => error.fmt(formatter),
            Self::Gzip(error) => error.fmt(formatter),
            Self::Zstandard(error) => error.fmt(formatter),
            Self::TooLarge => write!(
                formatter,
                "the decompressed image is larger than {} MB",
                MAXIMUM_IMAGE_SIZE >> 20
            ),
        }
    }
}

impl Error for CompressionError {}

/// Returns `path` without the ending of its compression, and the compression. A path without such
/// an ending returns unchanged. The case of the ending is ignored.
pub fn split_compression(path: &Path) -> (PathBuf, Option<Compression>) {
    let compression = path
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(Compression::from_extension);
    match compression {
        Some(_) => (path.with_extension(""), compression),
        None => (path.to_path_buf(), None),
    }
}

impl Compression {
    /// Returns the compression of a file ending, given without the dot.
    fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "lz" => Some(Self::Lzip),
            "gz" => Some(Self::Gzip),
            "zst" => Some(Self::Zstandard),
            _ => None,
        }
    }

    /// Compresses `image` into the content of a file.
    pub fn compress(self, image: &[u8]) -> Result<Vec<u8>, CompressionError> {
        match self {
            Self::Lzip => compress_lzip(image).map_err(CompressionError::Lzip),
            Self::Gzip => Ok(compress_gzip(image)),
            Self::Zstandard => compress_zstandard(image).map_err(CompressionError::Zstandard),
        }
    }

    /// Decompresses the content of a file.
    pub fn decompress(self, file: &[u8]) -> Result<Vec<u8>, CompressionError> {
        match self {
            Self::Lzip => {
                decompress_lzip_with_limit(file, MAXIMUM_IMAGE_SIZE).map_err(|error| match error {
                    LzipError::TooLarge => CompressionError::TooLarge,
                    error => CompressionError::Lzip(error),
                })
            }
            Self::Gzip => {
                decompress_gzip_with_limit(file, MAXIMUM_IMAGE_SIZE).map_err(|error| match error {
                    GzipError::TooLarge => CompressionError::TooLarge,
                    error => CompressionError::Gzip(error),
                })
            }
            Self::Zstandard => decompress_zstandard(file),
        }
    }
}

/// Compresses `image` into one Zstandard frame with a checksum.
fn compress_zstandard(image: &[u8]) -> Result<Vec<u8>, ErrorCode> {
    let options = EncodeOptions::DEFAULT;
    let mut workspace = vec![0; compress_workspace_bound(options, image.len(), 0)?];
    let mut file = vec![0; compress_bound(image.len())?];
    let length = compress_with_options(&mut file, image, options, &mut workspace)?;
    file.truncate(length);
    Ok(file)
}

/// Decompresses all Zstandard frames of `file`. The content size of the first frame gives the first
/// size of the output. The output grows for files with more data.
fn decompress_zstandard(file: &[u8]) -> Result<Vec<u8>, CompressionError> {
    let content_size = frame_content_size(file).map_err(CompressionError::Zstandard)?;
    let mut size = match content_size {
        Some(size) => usize::try_from(size)
            .ok()
            .filter(|&size| size <= MAXIMUM_IMAGE_SIZE)
            .ok_or(CompressionError::TooLarge)?,
        None => FIRST_OUTPUT_SIZE,
    };
    let mut workspace = vec![0; decompress_workspace_bound()];
    loop {
        let mut image = vec![0; size];
        match decompress(&mut image, file, &mut workspace) {
            Ok(length) => {
                image.truncate(length);
                return Ok(image);
            }
            Err(ErrorCode::DstSizeTooSmall) if size < MAXIMUM_IMAGE_SIZE => {
                size = (size * 2).clamp(FIRST_OUTPUT_SIZE, MAXIMUM_IMAGE_SIZE);
            }
            Err(ErrorCode::DstSizeTooSmall) => return Err(CompressionError::TooLarge),
            Err(error) => return Err(CompressionError::Zstandard(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::floppy::{FddType, FloppyContainer, blank_floppy_image_bytes};

    /// Every compression with its ending.
    const COMPRESSIONS: [(Compression, &str); 3] = [
        (Compression::Lzip, "lz"),
        (Compression::Gzip, "gz"),
        (Compression::Zstandard, "zst"),
    ];

    /// The data of the files of other encoders.
    const DATA: &[u8] = b"track 1 track 2 track 3";

    /// A gzip file of another encoder.
    const GZIP_FILE: &[u8] = &[
        0x1F, 0x8B, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x2B, 0x29, 0x4A, 0x4C, 0xCE,
        0x56, 0x30, 0x54, 0x28, 0x01, 0xD3, 0x46, 0x50, 0xDA, 0x18, 0x00, 0x32, 0x02, 0x94, 0x8B,
        0x17, 0x00, 0x00, 0x00,
    ];

    /// A Zstandard file of another encoder with a content size and a checksum.
    const SIZED_ZSTANDARD_FILE: &[u8] = &[
        0x28, 0xB5, 0x2F, 0xFD, 0x24, 0x17, 0x95, 0x00, 0x00, 0x50, 0x74, 0x72, 0x61, 0x63, 0x6B,
        0x20, 0x31, 0x20, 0x32, 0x33, 0x02, 0x00, 0x20, 0x8B, 0x0D, 0x85, 0x0B, 0x58, 0x0E, 0x4A,
        0x10,
    ];

    /// A Zstandard file of another encoder without a content size.
    const UNSIZED_ZSTANDARD_FILE: &[u8] = &[
        0x28, 0xB5, 0x2F, 0xFD, 0x04, 0x58, 0x95, 0x00, 0x00, 0x50, 0x74, 0x72, 0x61, 0x63, 0x6B,
        0x20, 0x31, 0x20, 0x32, 0x33, 0x02, 0x00, 0x20, 0x8B, 0x0D, 0x85, 0x0B, 0x58, 0x0E, 0x4A,
        0x10,
    ];

    /// Returns bytes without repetitions.
    fn noise(length: usize) -> Vec<u8> {
        let mut state = 1u64;
        (0..length)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn every_compression_restores_the_image() {
        let images = [
            Vec::new(),
            vec![0xE5],
            vec![0; 3 << 20],
            noise(1_261_568),
            blank_floppy_image_bytes(FddType::Hd2, FloppyContainer::D88).unwrap(),
        ];
        for (compression, extension) in COMPRESSIONS {
            for image in &images {
                let file = compression.compress(image).unwrap();
                assert!(
                    compression.decompress(&file).as_ref() == Ok(image),
                    "{extension} with {} bytes",
                    image.len()
                );
            }
        }
    }

    #[test]
    fn files_of_other_encoders_decompress() {
        for (compression, file) in [
            (Compression::Gzip, GZIP_FILE),
            (Compression::Zstandard, SIZED_ZSTANDARD_FILE),
            (Compression::Zstandard, UNSIZED_ZSTANDARD_FILE),
        ] {
            assert_eq!(compression.decompress(file).as_deref(), Ok(DATA));
        }
    }

    #[test]
    fn several_zstandard_frames_are_joined() {
        let large = vec![0x4E; 3 << 20];
        let file = [
            SIZED_ZSTANDARD_FILE,
            &Compression::Zstandard.compress(&large).unwrap(),
        ]
        .concat();
        let expected = [DATA, &large].concat();
        assert!(Compression::Zstandard.decompress(&file) == Ok(expected));
    }

    #[test]
    fn truncated_and_foreign_files_are_errors() {
        for (compression, extension) in COMPRESSIONS {
            let file = compression.compress(&noise(5000)).unwrap();
            for length in [0, 3, file.len() / 2, file.len() - 1] {
                assert!(
                    compression.decompress(&file[..length]).is_err(),
                    "{extension} with {length} bytes"
                );
            }
            assert!(compression.decompress(DATA).is_err(), "{extension}");
        }
    }

    #[test]
    fn a_damaged_image_is_an_error() {
        let image: Vec<u8> = (0..1000_u32)
            .map(|value| ((value * value) >> 3) as u8)
            .collect();
        for (compression, extension) in COMPRESSIONS {
            let mut file = compression.compress(&image).unwrap();
            let middle = file.len() / 2;
            file[middle] ^= 1;
            assert!(compression.decompress(&file).is_err(), "{extension}");
        }
    }

    #[test]
    fn an_image_above_the_limit_is_an_error() {
        let image = vec![0; MAXIMUM_IMAGE_SIZE + 1];
        for (compression, extension) in COMPRESSIONS {
            let file = compression.compress(&image).unwrap();
            assert_eq!(
                compression.decompress(&file),
                Err(CompressionError::TooLarge),
                "{extension}"
            );
        }
    }

    #[test]
    fn the_last_ending_selects_the_compression() {
        for (compression, extension) in COMPRESSIONS {
            assert!(COMPRESSION_EXTENSIONS.contains(&extension));
            for extension in [extension.to_owned(), extension.to_uppercase()] {
                assert_eq!(
                    split_compression(Path::new(&format!("games/Disk 1.5.D88.{extension}"))),
                    (PathBuf::from("games/Disk 1.5.D88"), Some(compression))
                );
            }
        }
        assert_eq!(COMPRESSION_EXTENSIONS.len(), COMPRESSIONS.len());
        for name in ["game.d88", "game.gz.d88", "gz", "game.zstd", "game"] {
            assert_eq!(
                split_compression(Path::new(name)),
                (PathBuf::from(name), None)
            );
        }
    }
}
