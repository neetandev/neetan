//! The read and the insert of floppy disk image files.

use std::path::Path;

use common::{Machine, MediaBacking, MediaImage};

use super::compression::{CompressionError, split_compression};

/// The content of an image file without its compression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloppyFile {
    /// The file name without the ending of a compression.
    pub name: String,
    /// The uncompressed bytes of the image.
    pub bytes: Vec<u8>,
}

/// Reads the image file at `path` and removes its compression.
pub fn read_floppy_file(path: &Path) -> Result<FloppyFile, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let (image_path, compression) = split_compression(path);
    let bytes = match compression {
        Some(compression) => compression
            .decompress(&bytes)
            .map_err(|error| error.to_string())?,
        None => bytes,
    };
    let name = image_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("floppy")
        .to_owned();
    Ok(FloppyFile { name, bytes })
}

/// Returns the content of the image file at `path` for the uncompressed bytes `image`. The ending of
/// `path` selects the compression.
pub fn floppy_file_bytes(path: &Path, image: Vec<u8>) -> Result<Vec<u8>, CompressionError> {
    match split_compression(path).1 {
        Some(compression) => compression.compress(&image),
        None => Ok(image),
    }
}

/// Inserts the image file at `path` into `drive` of `machine`. Guest writes go back to the file.
/// Returns the description of the image.
pub fn insert_floppy_from_path(
    machine: &mut dyn Machine,
    drive: usize,
    path: &Path,
) -> Result<String, String> {
    let file = read_floppy_file(path)
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    machine.insert_floppy(
        drive,
        MediaImage {
            name: &file.name,
            bytes: &file.bytes,
        },
        MediaBacking::WriteThrough(path.to_path_buf()),
    )
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFolder;

    use super::*;
    use crate::floppy::compression::Compression;

    #[test]
    fn a_file_loses_its_compression() {
        let folder = TemporaryFolder::new("floppy_file_test");
        let bytes = b"image".to_vec();
        let expected = FloppyFile {
            name: "Disk 1.D88".to_owned(),
            bytes: bytes.clone(),
        };
        let plain = folder.write_file("Disk 1.D88", &bytes);
        assert_eq!(read_floppy_file(&plain).as_ref(), Ok(&expected));
        for (compression, name) in [
            (Compression::Lzip, "Disk 1.D88.LZ"),
            (Compression::Gzip, "Disk 1.D88.gz"),
            (Compression::Zstandard, "Disk 1.D88.zst"),
        ] {
            let path = folder.write_file(name, &compression.compress(&bytes).unwrap());
            assert_eq!(read_floppy_file(&path).as_ref(), Ok(&expected), "{name}");
        }
    }

    #[test]
    fn missing_and_damaged_files_are_errors() {
        let folder = TemporaryFolder::new("floppy_file_test");
        assert!(read_floppy_file(&folder.path().join("absent.d88")).is_err());
        let damaged = folder.write_file("damaged.d88.gz", b"image");
        assert!(read_floppy_file(&damaged).is_err());
    }
}
