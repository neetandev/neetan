//! The atomic replacement of a file.

use std::{
    fs::{File, Metadata, Permissions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use common::warn;

/// The extension of the temporary file of a write.
const TEMPORARY_EXTENSION: &str = "tmp";
/// The most characters of the file name of the target in the name of its temporary file.
const TEMPORARY_NAME_CHARACTERS: usize = 40;
/// The most symbolic links that a write follows to its real target.
const MAXIMUM_LINK_DEPTH: usize = 40;
/// Counter that keeps the temporary files of concurrent writes apart.
static TEMPORARY_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A new file in the folder of a target that takes the place of the target when its content is
/// complete.
///
/// The drop of the value removes the file unless [`Self::place`] succeeded.
#[derive(Debug)]
pub(crate) struct Replacement {
    /// The path of the new file.
    temporary: PathBuf,
    /// The path that the file gets in the end.
    target: PathBuf,
    is_placed: bool,
}

impl Replacement {
    /// Creates an empty file with an unused name for the replacement of the file at `path`. A
    /// symbolic link at `path` is followed to its real target.
    pub(crate) fn create(path: &Path) -> io::Result<(Self, File)> {
        let target = link_target(path)?;
        loop {
            let temporary = temporary_path(&target)?;
            match File::create_new(&temporary) {
                Ok(file) => {
                    let replacement = Self {
                        temporary,
                        target,
                        is_placed: false,
                    };
                    return Ok((replacement, file));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Returns the path of the new file.
    pub(crate) fn temporary_path(&self) -> &Path {
        &self.temporary
    }

    /// Gives the file the name of the target. Windows needs all handles of the file closed.
    pub(crate) fn place(mut self) -> io::Result<()> {
        std::fs::rename(&self.temporary, &self.target)?;
        self.is_placed = true;
        if let Err(error) = sync_folder(&self.target) {
            warn!(
                "Failed to flush the folder of {}: {error}",
                self.target.display()
            );
        }
        Ok(())
    }
}

impl Drop for Replacement {
    /// Removes the file if it did not get the name of the target.
    fn drop(&mut self) {
        if !self.is_placed
            && let Err(error) = std::fs::remove_file(&self.temporary)
        {
            warn!("Failed to remove {}: {error}", self.temporary.display());
        }
    }
}

/// Replaces the file at `path` with `bytes` in one step.
///
/// A symbolic link at `path` is followed to its real target. The bytes go
/// into a temporary file in the folder of the target, with the permissions of
/// an existing target. A rename then replaces the target. A rename on one
/// file system is atomic, and it replaces an existing target on Windows as
/// well. The folder of the target is created when it is absent. On Unix the
/// folder is flushed after the rename as a best effort. A failed flush ends
/// with a warning. A failed write removes the temporary file.
///
/// Returns the metadata of the written file. The open temporary file gives
/// it after the sync, before the rename puts the file in place.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<Metadata> {
    let target = link_target(path)?;
    if let Some(folder) = target
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        std::fs::create_dir_all(folder)?;
    }
    let permissions = std::fs::metadata(&target)
        .ok()
        .map(|metadata| metadata.permissions());
    let (replacement, file) = Replacement::create(&target)?;
    let metadata = write_synced(file, bytes, permissions)?;
    replacement.place()?;
    Ok(metadata)
}

/// Returns the file that a save of `path` writes: the end of a chain of symbolic links.
fn link_target(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..MAXIMUM_LINK_DEPTH {
        let is_link = std::fs::symlink_metadata(&target)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if !is_link {
            return Ok(target);
        }
        let link = std::fs::read_link(&target)?;
        target = match target.parent() {
            Some(folder) if link.is_relative() => folder.join(link),
            Some(_) | None => link,
        };
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} has too many levels of symbolic links", path.display()),
    ))
}

/// Flushes the folder of `path` to the disk.
#[cfg(unix)]
fn sync_folder(path: &Path) -> io::Result<()> {
    match path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        Some(folder) => File::open(folder)?.sync_all(),
        None => File::open(".")?.sync_all(),
    }
}

/// Flushes the folder of `path` to the disk. Other systems commit the rename on their own.
#[cfg(not(unix))]
fn sync_folder(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Returns a temporary path in the folder of `path`. The name holds the first characters of the file
/// name of `path`. The limit keeps it valid next to a long file name.
fn temporary_path(path: &Path) -> io::Result<PathBuf> {
    let Some(file_name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        ));
    };
    let mut temporary_name = std::ffi::OsString::from(".");
    let first_characters: String = file_name
        .to_string_lossy()
        .chars()
        .take(TEMPORARY_NAME_CHARACTERS)
        .collect();
    temporary_name.push(first_characters);
    temporary_name.push(format!(
        ".{}.{}.{TEMPORARY_EXTENSION}",
        std::process::id(),
        TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(temporary_name))
}

/// Writes `bytes` into a new file, gives it `permissions` when there are some
/// and flushes it to the disk. Returns the metadata of the open file after the
/// flush and closes the file.
fn write_synced(
    mut file: File,
    bytes: &[u8],
    permissions: Option<Permissions>,
) -> io::Result<Metadata> {
    file.write_all(bytes)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()?;
    file.metadata()
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFolder;

    use super::*;

    /// Verifies that a write follows a symbolic link, keeps the permissions and creates the folder.
    #[cfg(unix)]
    #[test]
    fn writes_follow_links_and_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = TemporaryFolder::new("atomic_file_test_link");
        let folder = temporary.path();
        let real = folder.join("real.conf");
        std::fs::write(&real, "machine=X1\n").expect("file is written");
        std::fs::set_permissions(&real, Permissions::from_mode(0o640))
            .expect("permissions are set");
        let link = folder.join("link.conf");
        std::os::unix::fs::symlink("real.conf", &link).expect("link is created");

        write_atomically(&link, b"machine = X1TURBO\n").expect("link writes");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link exists")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&real).expect("file reads"),
            "machine = X1TURBO\n"
        );
        let mode = std::fs::metadata(&real)
            .expect("file exists")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);

        let nested = folder.join("new").join("folder").join("game.conf");
        write_atomically(&nested, b"bios = on\n").expect("nested file writes");
        assert_eq!(
            std::fs::read_to_string(&nested).expect("file reads"),
            "bios = on\n"
        );
    }

    /// Verifies that a write replaces the target, returns the metadata of the placed file and leaves no temporary file.
    #[test]
    fn writes_replace_the_target() {
        let temporary = TemporaryFolder::new("atomic_file_test_replace");
        let folder = temporary.path();
        let path = folder.join("game.conf");
        std::fs::write(&path, "machine=X1\n").expect("file is written");
        write_atomically(&path, b"machine = X1TURBO\n").expect("file writes");
        let written = write_atomically(&path, b"machine = X1\n").expect("file writes again");
        let placed = std::fs::metadata(&path).expect("file exists");
        assert_eq!(written.len(), b"machine = X1\n".len() as u64);
        assert_eq!(written.len(), placed.len());
        assert_eq!(
            written.modified().expect("the file system keeps the time"),
            placed.modified().expect("the file system keeps the time")
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("file reads"),
            "machine = X1\n"
        );
        let names: Vec<_> = std::fs::read_dir(folder)
            .expect("folder reads")
            .map(|entry| entry.expect("entry reads").file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("game.conf")]);
    }

    /// Verifies that the drop of a replacement removes its file and keeps the target, and that a
    /// long name of the target gives a valid temporary name.
    #[test]
    fn a_dropped_replacement_leaves_only_the_target() {
        let temporary = TemporaryFolder::new("atomic_file_test_drop");
        let path = temporary.write_file("\u{3042}".repeat(83) + ".chd", b"old");
        let (replacement, mut file) = Replacement::create(&path).expect("file is created");
        file.write_all(b"new").expect("file writes");
        drop(file);
        assert!(replacement.temporary_path().exists());
        assert_eq!(replacement.temporary_path().parent(), path.parent());
        drop(replacement);
        assert_eq!(std::fs::read(&path).expect("file reads"), b"old");
        let entries = std::fs::read_dir(temporary.path()).expect("folder reads");
        assert_eq!(entries.count(), 1);
    }

    /// Verifies that the temporary names of two writes differ.
    #[test]
    fn temporary_names_differ_for_each_write() {
        let path = Path::new("/games/edge.conf");
        let first = temporary_path(path).expect("path has a file name");
        let second = temporary_path(path).expect("path has a file name");
        assert_ne!(first, second);
        assert_eq!(first.parent(), path.parent());
        assert!(
            first
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".edge.conf.") && name.ends_with(".tmp"))
        );
    }
}
