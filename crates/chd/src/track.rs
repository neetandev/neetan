//! The tracks of a disc.

use crate::SUBCODE_SIZE;

/// Each track takes a multiple of this number of frames in the file.
pub(crate) const TRACK_PADDING: u32 = 4;

/// Type of the sector data of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackType {
    /// Mode 1 sectors with only their 2048 bytes of user data.
    Mode1,
    /// Complete Mode 1 sectors of 2352 bytes.
    Mode1Raw,
    /// Mode 2 sectors with 2336 bytes, without the sync pattern and the header.
    Mode2,
    /// Mode 2 Form 1 sectors with only their 2048 bytes of user data.
    Mode2Form1,
    /// Mode 2 Form 2 sectors with only their 2324 bytes of user data.
    Mode2Form2,
    /// Mode 2 sectors of both forms with 2336 bytes, without the sync pattern and the header.
    Mode2FormMix,
    /// Complete Mode 2 sectors of 2352 bytes.
    Mode2Raw,
    /// Audio sectors with 588 stereo samples of 16 bits. Each sample is big endian.
    Audio,
}

impl TrackType {
    /// Returns the type with a name of the metadata.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "MODE1" | "MODE1/2048" => Some(Self::Mode1),
            "MODE1_RAW" | "MODE1/2352" => Some(Self::Mode1Raw),
            "MODE2" | "MODE2/2336" => Some(Self::Mode2),
            "MODE2_FORM1" | "MODE2/2048" => Some(Self::Mode2Form1),
            "MODE2_FORM2" | "MODE2/2324" => Some(Self::Mode2Form2),
            "MODE2_FORM_MIX" => Some(Self::Mode2FormMix),
            "MODE2_RAW" | "MODE2/2352" | "CDI/2352" => Some(Self::Mode2Raw),
            "AUDIO" | "CDG" => Some(Self::Audio),
            _ => None,
        }
    }

    /// Returns the name that a written file has in its metadata.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Mode1 => "MODE1",
            Self::Mode1Raw => "MODE1_RAW",
            Self::Mode2 => "MODE2",
            Self::Mode2Form1 => "MODE2_FORM1",
            Self::Mode2Form2 => "MODE2_FORM2",
            Self::Mode2FormMix => "MODE2_FORM_MIX",
            Self::Mode2Raw => "MODE2_RAW",
            Self::Audio => "AUDIO",
        }
    }

    /// Returns the number of bytes at the start of each frame that hold the sector.
    ///
    /// The subcode of the track, if it has any, follows directly after these bytes. The rest of
    /// the frame is zero.
    pub fn data_size(self) -> usize {
        match self {
            Self::Mode1 | Self::Mode2Form1 => 2048,
            Self::Mode2Form2 => 2324,
            Self::Mode2 | Self::Mode2FormMix => 2336,
            Self::Mode1Raw | Self::Mode2Raw | Self::Audio => 2352,
        }
    }
}

/// Type of the subcode of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubcodeType {
    /// The file holds no subcode for the track.
    None,
    /// 96 bytes of subcode after the error correction. The metadata names them `RW`.
    Cooked,
    /// 96 bytes of subcode without an error correction. The metadata names them `RW_RAW`.
    Raw,
}

impl SubcodeType {
    /// Returns the type with a name of the metadata.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "NONE" => Some(Self::None),
            "RW" => Some(Self::Cooked),
            "RW_RAW" => Some(Self::Raw),
            _ => None,
        }
    }

    /// Returns the name in the metadata.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Cooked => "RW",
            Self::Raw => "RW_RAW",
        }
    }

    /// Returns the number of bytes of subcode in each frame.
    pub fn data_size(self) -> usize {
        match self {
            Self::None => 0,
            Self::Cooked | Self::Raw => SUBCODE_SIZE,
        }
    }
}

/// The pregap of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pregap {
    /// Number of frames.
    pub frames: u32,
    /// Type of the sector data.
    pub track_type: TrackType,
    /// Type of the subcode.
    pub subcode_type: SubcodeType,
    /// Whether the frames are in the file. They are then the first frames of the track, and
    /// [`Track::frames`] counts them.
    pub is_stored: bool,
}

/// A track of a disc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Track {
    /// Number of the track, from 1.
    pub number: u8,
    /// Number of the session that holds the track, from 1.
    pub session: u8,
    /// Type of the sector data.
    pub track_type: TrackType,
    /// Type of the subcode.
    pub subcode_type: SubcodeType,
    /// Index of the first frame of the track in the file. Padding frames can be between the end
    /// of a track and the start of the next one.
    pub first_frame: u32,
    /// Number of frames of the track in the file, with a stored pregap and without the padding.
    pub frames: u32,
    /// The pregap. It has zero frames for a track without a pregap.
    pub pregap: Pregap,
    /// Number of frames of the postgap. The file never holds them.
    pub postgap_frames: u32,
}

impl Track {
    /// Returns the index of the first frame after the track and its padding. The next track starts
    /// there.
    pub fn end_frame(&self) -> u32 {
        self.first_frame
            .saturating_add(self.frames)
            .checked_next_multiple_of(TRACK_PADDING)
            .unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that the reader knows the names of all types.
    #[test]
    fn names_are_readable() {
        for track_type in [
            TrackType::Mode1,
            TrackType::Mode1Raw,
            TrackType::Mode2,
            TrackType::Mode2Form1,
            TrackType::Mode2Form2,
            TrackType::Mode2FormMix,
            TrackType::Mode2Raw,
            TrackType::Audio,
        ] {
            assert_eq!(TrackType::from_name(track_type.name()), Some(track_type));
        }
        for subcode_type in [SubcodeType::None, SubcodeType::Cooked, SubcodeType::Raw] {
            assert_eq!(
                SubcodeType::from_name(subcode_type.name()),
                Some(subcode_type)
            );
        }
    }
}
