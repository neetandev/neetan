//! Cause of a failed read of a CHD file.

use std::{fmt, io};

/// Cause of a failed read of a CHD file.
#[derive(Debug)]
pub enum ChdError {
    /// The file does not start with the tag of CHD files.
    NotChd,
    /// The file has another version of the format than 5.
    UnsupportedVersion(u32),
    /// The file holds only the differences to a parent file.
    ParentRequired,
    /// The file holds a GD-ROM.
    GdRom,
    /// The file holds a hard disk, a DVD or other content without CD tracks.
    NoCdTracks,
    /// The file has its tracks in the binary form of old CHD versions.
    OldTrackList,
    /// The file uses a codec that is unknown or has no use for CD-ROMs. The value is its tag.
    UnsupportedCodec([u8; 4]),
    /// The size of a unit differs from the size of a CD frame.
    UnsupportedUnitSize(u32),
    /// The size of a hunk is above the limit or no multiple of the size of a CD frame.
    UnsupportedHunkSize(u32),
    /// The disc is larger than the largest supported disc. The value is the number of its bytes.
    DiscTooLarge(u64),
    /// The header holds invalid values.
    DamagedHeader,
    /// The map of the hunks is invalid.
    DamagedMap,
    /// The metadata is invalid.
    DamagedMetadata,
    /// The file ends before the data that its header, its metadata or its map refers to.
    Truncated,
    /// The hunk with this index has invalid compressed data or a wrong checksum.
    DamagedHunk(u32),
    /// The read of the file failed.
    Io(io::Error),
}

impl fmt::Display for ChdError {
    /// Writes a description of the error in simple English.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotChd => formatter.write_str("The file is not a CHD file"),
            Self::UnsupportedVersion(version) => write!(
                formatter,
                "The CHD file has the format version {version}, but only version 5 is supported"
            ),
            Self::ParentRequired => {
                formatter.write_str("The CHD file needs a parent file, which is not supported")
            }
            Self::GdRom => {
                formatter.write_str("The CHD file holds a GD-ROM, which is not supported")
            }
            Self::NoCdTracks => formatter.write_str(
                "The CHD file holds no CD tracks. It can be the image of a hard disk or a DVD",
            ),
            Self::OldTrackList => {
                formatter.write_str("The CHD file has a track list in an old, unsupported form")
            }
            Self::UnsupportedCodec(tag) => write!(
                formatter,
                "The CHD file uses the unsupported codec \"{}\"",
                tag.escape_ascii()
            ),
            Self::UnsupportedUnitSize(size) => write!(
                formatter,
                "The CHD file has the unsupported unit size of {size} bytes"
            ),
            Self::UnsupportedHunkSize(size) => write!(
                formatter,
                "The CHD file has the unsupported hunk size of {size} bytes"
            ),
            Self::DiscTooLarge(size) => write!(
                formatter,
                "The CHD file holds {size} bytes, which is more than the largest supported disc"
            ),
            Self::DamagedHeader => formatter.write_str("The header of the CHD file is damaged"),
            Self::DamagedMap => formatter.write_str("The hunk map of the CHD file is damaged"),
            Self::DamagedMetadata => formatter.write_str("The metadata of the CHD file is damaged"),
            Self::Truncated => formatter.write_str("The CHD file is incomplete"),
            Self::DamagedHunk(index) => {
                write!(formatter, "The hunk {index} of the CHD file is damaged")
            }
            Self::Io(error) => write!(formatter, "The CHD file cannot be read: {error}"),
        }
    }
}

impl std::error::Error for ChdError {
    /// Returns the I/O error behind this error.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::NotChd
            | Self::UnsupportedVersion(_)
            | Self::ParentRequired
            | Self::GdRom
            | Self::NoCdTracks
            | Self::OldTrackList
            | Self::UnsupportedCodec(_)
            | Self::UnsupportedUnitSize(_)
            | Self::UnsupportedHunkSize(_)
            | Self::DiscTooLarge(_)
            | Self::DamagedHeader
            | Self::DamagedMap
            | Self::DamagedMetadata
            | Self::Truncated
            | Self::DamagedHunk(_) => None,
        }
    }
}

impl From<io::Error> for ChdError {
    /// Turns the end of the file into [`ChdError::Truncated`] and keeps all other errors.
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Self::Truncated
        } else {
            Self::Io(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    /// Verifies that the messages name the version, the codec, the sizes and the hunk.
    #[test]
    fn messages_name_the_cause() {
        for (error, part) in [
            (ChdError::UnsupportedVersion(4), "version 4,"),
            (ChdError::UnsupportedCodec(*b"avhu"), "codec \"avhu\""),
            (
                ChdError::UnsupportedCodec([b'c', 0, b'"', 0xFF]),
                "codec \"c\\x00\\\"\\xff\"",
            ),
            (ChdError::UnsupportedUnitSize(512), "512 bytes"),
            (ChdError::UnsupportedHunkSize(4096), "4096 bytes"),
            (ChdError::DiscTooLarge(1 << 40), "1099511627776 bytes"),
            (ChdError::DamagedHunk(17), "hunk 17 "),
            (ChdError::NoCdTracks, "a hard disk or a DVD"),
            (
                ChdError::Io(io::Error::other("broken cable")),
                "broken cable",
            ),
        ] {
            let message = error.to_string();
            assert!(message.contains(part), "{message}");
        }
    }

    /// Verifies that the end of the file gives its own error and that other causes are kept.
    #[test]
    fn io_errors_are_converted() {
        let end = ChdError::from(io::Error::from(io::ErrorKind::UnexpectedEof));
        assert!(matches!(end, ChdError::Truncated));
        assert!(end.source().is_none());
        let denied = ChdError::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, ChdError::Io(_)));
        assert!(denied.source().is_some());
    }
}
