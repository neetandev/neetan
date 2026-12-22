//! Cause of a failed write of a CHD file.

use std::{fmt, io};

/// Cause of a failed write of a CHD file.
#[derive(Debug)]
pub enum ChdWriteError {
    /// The list of the codecs is empty, too long, or names a codec twice.
    InvalidCodecList,
    /// The disc has no tracks or more than [`MAXIMUM_TRACK_COUNT`](crate::MAXIMUM_TRACK_COUNT).
    /// The value is the number of tracks.
    InvalidTrackCount(usize),
    /// The track at this place of the list, from 1, has invalid values.
    InvalidTrack(usize),
    /// The tracks have more than [`MAXIMUM_DISC_FRAMES`](crate::MAXIMUM_DISC_FRAMES) together. The
    /// value is the number of their frames.
    DiscTooLarge(u64),
    /// The progress function cancelled the work.
    Cancelled,
    /// The write of the file failed, or the system could not start a thread.
    Io(io::Error),
}

impl fmt::Display for ChdWriteError {
    /// Writes a description of the error in simple English.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCodecList => {
                formatter.write_str("A CHD file needs 1 to 4 different CD codecs")
            }
            Self::InvalidTrackCount(count) => write!(
                formatter,
                "The disc has {count} tracks, but a CHD file needs 1 to 99 tracks"
            ),
            Self::InvalidTrack(number) => {
                write!(formatter, "The track {number} has invalid values")
            }
            Self::DiscTooLarge(frames) => write!(
                formatter,
                "The disc has {frames} frames, which is more than the largest supported disc"
            ),
            Self::Cancelled => formatter.write_str("The write of the CHD file was cancelled"),
            Self::Io(error) => write!(formatter, "The CHD file cannot be written: {error}"),
        }
    }
}

impl std::error::Error for ChdWriteError {
    /// Returns the I/O error behind this error.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::InvalidCodecList
            | Self::InvalidTrackCount(_)
            | Self::InvalidTrack(_)
            | Self::DiscTooLarge(_)
            | Self::Cancelled => None,
        }
    }
}

impl From<io::Error> for ChdWriteError {
    /// Keeps the I/O error as the source.
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    /// Verifies that the messages name the cause and that an I/O error is the source.
    #[test]
    fn messages_name_the_cause() {
        for (error, part) in [
            (ChdWriteError::InvalidCodecList, "1 to 4 different"),
            (ChdWriteError::InvalidTrackCount(100), "100 tracks"),
            (ChdWriteError::InvalidTrack(7), "track 7 "),
            (ChdWriteError::DiscTooLarge(450_001), "450001 frames"),
            (ChdWriteError::Cancelled, "cancelled"),
        ] {
            let message = error.to_string();
            assert!(message.contains(part), "{message}");
            assert!(error.source().is_none());
        }
        let error = ChdWriteError::from(io::Error::other("full disk"));
        assert!(error.to_string().contains("full disk"));
        assert!(error.source().is_some());
    }
}
