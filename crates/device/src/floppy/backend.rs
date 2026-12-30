//! The host file behind a mounted floppy disk image.
//!
//! An uncompressed file takes every write at once. A compressed file has no fixed place for a
//! sector. Its content stays decompressed in memory, takes the writes there and replaces the file at
//! the next flush.

use std::{
    fmt,
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};

use common::{
    atomic_file::{Replacement, write_atomically},
    error,
};

use super::compression::{Compression, split_compression};
use crate::disk_backend::DiskBackend;

/// The host file of a floppy disk image.
#[derive(Debug)]
pub(super) enum FloppyBackend {
    /// A file with the plain bytes of the image.
    Plain(DiskBackend),
    /// A file with a compression around the image.
    Compressed(CompressedFile),
}

impl FloppyBackend {
    /// Opens the image file at `path` for reading and writing.
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        match split_compression(&path) {
            (_, None) => DiskBackend::open(path).map(Self::Plain),
            (image_path, Some(compression)) => {
                CompressedFile::open(path, image_path, compression).map(Self::Compressed)
            }
        }
    }

    /// Returns the path of the file.
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Plain(backend) => backend.path(),
            Self::Compressed(file) => &file.path,
        }
    }

    /// Returns the path without the ending of a compression. Its extension names the format of the
    /// image.
    pub(super) fn image_path(&self) -> &Path {
        match self {
            Self::Plain(backend) => backend.path(),
            Self::Compressed(file) => &file.image_path,
        }
    }

    /// Writes `data` at `offset` of the uncompressed image.
    pub(super) fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(backend) => backend.write_at(offset, data),
            Self::Compressed(file) => file.write_at(offset, data),
        }
    }

    /// Replaces the entire uncompressed image with `bytes`.
    pub(super) fn replace(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(backend) => backend.replace_atomic(bytes),
            Self::Compressed(file) => {
                file.replace(bytes);
                Ok(())
            }
        }
    }

    /// Writes all pending changes to the file.
    pub(super) fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(backend) => backend.flush(),
            Self::Compressed(file) => file.flush(),
        }
    }

    /// Returns whether all writes stay in memory after a failed flush.
    pub(super) fn keeps_content(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Compressed(_) => true,
        }
    }

    /// Returns whether a repeated write can succeed after it failed with `error`. Missing permissions
    /// make a plain file unwritable. The content of a compressed file stays in memory in every case.
    pub(super) fn can_retry(&self, error: &io::Error) -> bool {
        match self {
            Self::Plain(_) => !is_permission_error(error),
            Self::Compressed(_) => true,
        }
    }
}

/// Returns whether `error` comes from missing permissions or a read-only file system.
pub(super) fn is_permission_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Checks the permission to create files in the folder of `path`. A flush replaces the file there.
fn check_folder(path: &Path) -> io::Result<()> {
    match Replacement::create(path) {
        Ok((replacement, file)) => {
            drop(file);
            drop(replacement);
            Ok(())
        }
        Err(error) if is_permission_error(&error) => Err(error),
        Err(_) => Ok(()),
    }
}

/// A compressed image file with its decompressed content.
pub(super) struct CompressedFile {
    /// The path of the file.
    path: PathBuf,
    /// The path without the ending of the compression.
    image_path: PathBuf,
    compression: Compression,
    /// The decompressed content with all writes.
    content: Vec<u8>,
    /// Whether the content differs from the file.
    changed: bool,
    /// Whether the last flush failed and no write followed it.
    flush_failed: bool,
}

impl CompressedFile {
    /// Opens and decompresses the file at `path`. The file and its folder must be writable.
    fn open(path: PathBuf, image_path: PathBuf, compression: Compression) -> io::Result<Self> {
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?
            .read_to_end(&mut bytes)?;
        check_folder(&path)?;
        let content = compression
            .decompress(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Self {
            path,
            image_path,
            compression,
            content,
            changed: false,
            flush_failed: false,
        })
    }

    /// Writes `data` at `offset` of the content. A write past the end extends the content.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let range = usize::try_from(offset)
            .ok()
            .and_then(|start| Some(start..start.checked_add(data.len())?))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if self.content.len() < range.end {
            self.content.resize(range.end, 0);
            self.mark_changed();
        }
        let target = &mut self.content[range];
        if target != data {
            target.copy_from_slice(data);
            self.mark_changed();
        }
        Ok(())
    }

    /// Replaces the content with `bytes`.
    fn replace(&mut self, bytes: &[u8]) {
        if self.content != bytes {
            self.content = bytes.to_vec();
            self.mark_changed();
        }
    }

    /// Records a write to the content.
    fn mark_changed(&mut self) {
        self.changed = true;
        self.flush_failed = false;
    }

    /// Compresses changed content and replaces the file in one step. An error keeps the file and the
    /// pending change.
    fn flush(&mut self) -> io::Result<()> {
        if !self.changed {
            return Ok(());
        }
        let result = self.write_file();
        self.changed = result.is_err();
        self.flush_failed = result.is_err();
        result
    }

    /// Compresses the content and replaces the file.
    fn write_file(&self) -> io::Result<()> {
        let bytes = self
            .compression
            .compress(&self.content)
            .map_err(io::Error::other)?;
        write_atomically(&self.path, &bytes)?;
        Ok(())
    }
}

impl Drop for CompressedFile {
    /// Writes the changes since the last flush. A failed flush already reported its error.
    fn drop(&mut self) {
        if !self.flush_failed
            && let Err(error) = self.flush()
        {
            error!(
                "Floppy image {} could not be written: {error}",
                self.path.display()
            );
        }
    }
}

impl fmt::Debug for CompressedFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompressedFile")
            .field("path", &self.path)
            .field("compression", &self.compression)
            .field("changed", &self.changed)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::{TemporaryFile, TemporaryFolder};

    use super::*;

    /// The content of the test file.
    const CONTENT: [u8; 1024] = [0x4E; 1024];

    /// Creates a compressed file and returns it with its bytes.
    fn compressed_file() -> (TemporaryFile, Vec<u8>) {
        let bytes = Compression::Gzip.compress(&CONTENT).unwrap();
        let file = TemporaryFile::new("floppy_backend_test", "image.img.gz", &bytes);
        (file, bytes)
    }

    /// Returns the decompressed content of `file`.
    fn read_content(file: &TemporaryFile) -> Vec<u8> {
        let bytes = std::fs::read(file.path()).unwrap();
        Compression::Gzip.decompress(&bytes).unwrap()
    }

    #[test]
    fn writes_reach_a_compressed_file_with_the_flush() {
        let (file, original) = compressed_file();
        let mut backend = FloppyBackend::open(file.path().to_path_buf()).unwrap();
        assert_eq!(backend.path(), file.path());
        assert_eq!(backend.image_path(), file.path().with_extension(""));

        backend.write_at(512, &[1, 2, 3]).unwrap();
        backend.write_at(1022, &[4; 4]).unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), original);

        backend.flush().unwrap();
        let mut expected = CONTENT.to_vec();
        expected[512..515].copy_from_slice(&[1, 2, 3]);
        expected.truncate(1022);
        expected.extend_from_slice(&[4; 4]);
        assert_eq!(read_content(&file), expected);

        backend.replace(b"new image").unwrap();
        drop(backend);
        assert_eq!(read_content(&file), b"new image");
    }

    #[test]
    fn equal_content_leaves_a_compressed_file_untouched() {
        let (file, _) = compressed_file();
        let mut backend = FloppyBackend::open(file.path().to_path_buf()).unwrap();
        std::fs::write(file.path(), b"marker").unwrap();
        backend.write_at(100, &CONTENT[..256]).unwrap();
        backend.replace(&CONTENT).unwrap();
        backend.flush().unwrap();
        drop(backend);
        assert_eq!(std::fs::read(file.path()).unwrap(), b"marker");
    }

    #[test]
    fn the_drop_repeats_no_failed_flush() {
        let folder = TemporaryFolder::new("floppy_backend_test");
        let bytes = Compression::Gzip.compress(&CONTENT).unwrap();
        for writes_again in [false, true] {
            let path = folder.write_file("disks/image.img.gz", &bytes);
            let disks = path.parent().unwrap();
            let mut backend = FloppyBackend::open(path.clone()).unwrap();
            backend.write_at(0, &[1]).unwrap();
            std::fs::remove_dir_all(disks).unwrap();
            std::fs::write(disks, b"a file in place of the folder").unwrap();
            assert!(backend.flush().is_err());
            assert!(backend.flush().is_err());

            std::fs::remove_file(disks).unwrap();
            if writes_again {
                backend.write_at(1, &[2]).unwrap();
            }
            drop(backend);
            assert_eq!(path.exists(), writes_again);
        }
    }

    #[test]
    fn the_open_leaves_no_other_file_in_the_folder() {
        let (file, _) = compressed_file();
        let folder = file.path().parent().unwrap();
        let count = || std::fs::read_dir(folder).unwrap().count();
        let before = count();
        let backend = FloppyBackend::open(file.path().to_path_buf()).unwrap();
        assert_eq!(count(), before);
        drop(backend);
    }

    #[test]
    fn a_damaged_file_does_not_open() {
        let file = TemporaryFile::new("floppy_backend_test", "image.img.gz", b"damaged");
        let error = FloppyBackend::open(file.path().to_path_buf()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
