//! The frames of a disc for a new file.

use crate::{
    ChdWriteError, FRAME_SIZE, MAXIMUM_DISC_FRAMES, MAXIMUM_TRACK_COUNT, Track,
    track::TRACK_PADDING,
};

/// Number of frames in a hunk of a new file.
pub(crate) const FRAMES_PER_HUNK: u32 = 8;

/// Number of bytes in a hunk of a new file.
pub(crate) const HUNK_SIZE: usize = FRAMES_PER_HUNK as usize * FRAME_SIZE;

/// Tracks with valid values and the source of their frames.
pub(crate) struct Disc<'a, S> {
    /// The tracks.
    tracks: &'a [Track],
    /// Function that writes a frame of a track.
    source: &'a S,
}

impl<'a, S: Fn(&Track, u32, &mut [u8]) + Sync> Disc<'a, S> {
    /// Checks the tracks with the rules and limits of the reader.
    pub(crate) fn new(tracks: &'a [Track], source: &'a S) -> Result<Self, ChdWriteError> {
        if tracks.is_empty() || tracks.len() > MAXIMUM_TRACK_COUNT {
            return Err(ChdWriteError::InvalidTrackCount(tracks.len()));
        }
        let disc_frames: u64 = tracks.iter().map(|track| u64::from(track.frames)).sum();
        if disc_frames > u64::from(MAXIMUM_DISC_FRAMES) {
            return Err(ChdWriteError::DiscTooLarge(disc_frames));
        }
        let mut previous: Option<&Track> = None;
        for (index, track) in tracks.iter().enumerate() {
            let number = index + 1;
            if usize::from(track.number) != number || !is_valid_track(track, previous) {
                return Err(ChdWriteError::InvalidTrack(number));
            }
            previous = Some(track);
        }
        Ok(Self { tracks, source })
    }

    /// Returns the number of frames with the padding of the tracks.
    pub(crate) fn frame_count(&self) -> u32 {
        self.tracks.last().map_or(0, Track::end_frame)
    }

    /// Returns the number of hunks.
    pub(crate) fn hunk_count(&self) -> u32 {
        self.frame_count().div_ceil(FRAMES_PER_HUNK)
    }

    /// Writes the frames of a hunk. The padding and the frames after the last track are zero.
    pub(crate) fn read_hunk(&self, index: u32, output: &mut [u8]) {
        output.fill(0);
        let first_frame = index * FRAMES_PER_HUNK;
        let mut track_index = self
            .tracks
            .partition_point(|track| track.end_frame() <= first_frame);
        for (frame, output) in (first_frame..).zip(output.as_chunks_mut::<FRAME_SIZE>().0) {
            let Some(mut track) = self.tracks.get(track_index) else {
                return;
            };
            if frame == track.end_frame() {
                track_index += 1;
                let Some(next_track) = self.tracks.get(track_index) else {
                    return;
                };
                track = next_track;
            }
            let track_frame = frame - track.first_frame;
            if track_frame < track.frames {
                let size = track.track_type.data_size() + track.subcode_type.data_size();
                (self.source)(track, track_frame, &mut output[..size]);
            }
        }
    }
}

/// Returns whether a track has frames, valid gaps, and the place and the session after the previous
/// track.
fn is_valid_track(track: &Track, previous: Option<&Track>) -> bool {
    let (first_frame, sessions) = match previous {
        Some(previous) => (
            previous.end_frame(),
            previous.session..=previous.session + 1,
        ),
        None => (0, 1..=1),
    };
    let maximum_pregap = if track.pregap.is_stored {
        track.frames
    } else {
        MAXIMUM_DISC_FRAMES
    };
    track.frames > 0
        && track.first_frame == first_frame
        && sessions.contains(&track.session)
        && track.pregap.frames <= maximum_pregap
        && track.postgap_frames <= MAXIMUM_DISC_FRAMES
}

const _: () = assert!(FRAMES_PER_HUNK.is_multiple_of(TRACK_PADDING));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SubcodeType, TrackType, test_image::test_tracks};

    /// Returns the error for tracks.
    fn track_error(tracks: &[Track]) -> Option<ChdWriteError> {
        Disc::new(tracks, &|_: &Track, _, _: &mut [u8]| {}).err()
    }

    /// Verifies the frames of the tracks, the padding, and the size of each place.
    #[test]
    fn hunks_of_several_tracks() {
        let tracks = test_tracks(&[
            (TrackType::Mode1, SubcodeType::Raw, 5),
            (TrackType::Audio, SubcodeType::None, 1),
            (TrackType::Mode2, SubcodeType::Cooked, 7),
        ]);
        let source = |track: &Track, frame: u32, output: &mut [u8]| {
            assert!(output.iter().all(|&byte| byte == 0));
            output.fill(track.number * 16 + frame as u8);
        };
        let disc = Disc::new(&tracks, &source).ok().unwrap();
        assert_eq!((disc.frame_count(), disc.hunk_count()), (20, 3));
        let mut found = Vec::new();
        for index in 0..3 {
            let mut hunk = vec![0xEE; HUNK_SIZE];
            disc.read_hunk(index, &mut hunk);
            for frame in hunk.chunks(FRAME_SIZE) {
                let size = frame.iter().position(|&byte| byte == 0);
                let size = size.unwrap_or(FRAME_SIZE);
                assert!(frame[..size].iter().all(|&byte| byte == frame[0]));
                assert!(frame[size..].iter().all(|&byte| byte == 0));
                found.push((frame[0], size));
            }
        }
        let mut expected = Vec::new();
        for (number, size, count, padding) in [
            (1, 2048 + 96, 5, 3),
            (2, 2352, 1, 3),
            (3, 2336 + 96, 7, 1 + 4),
        ] {
            expected.extend((0..count).map(|frame| (number * 16 + frame, size)));
            expected.extend([(0, 0)].repeat(padding));
        }
        assert_eq!(found, expected);
    }

    /// Verifies the limits of the number of tracks and of the number of frames.
    #[test]
    fn disc_size_at_the_limit() {
        let kind = (TrackType::Audio, SubcodeType::None, 1);
        assert!(matches!(
            track_error(&[]),
            Some(ChdWriteError::InvalidTrackCount(0))
        ));
        assert!(track_error(&test_tracks(&[kind; 99])).is_none());
        assert!(matches!(
            track_error(&test_tracks(&[kind; 100])),
            Some(ChdWriteError::InvalidTrackCount(100))
        ));
        let mut tracks = test_tracks(&[kind, (TrackType::Audio, SubcodeType::None, 449_999)]);
        assert!(track_error(&tracks).is_none());
        tracks[1].frames += 1;
        assert!(matches!(
            track_error(&tracks),
            Some(ChdWriteError::DiscTooLarge(450_001))
        ));
        tracks[0].frames = u32::MAX;
        tracks[1].frames = u32::MAX;
        assert!(matches!(
            track_error(&tracks),
            Some(ChdWriteError::DiscTooLarge(8_589_934_590))
        ));
    }

    /// Verifies the refusal of invalid values of a track.
    #[test]
    fn invalid_tracks_are_refused() {
        let kind = (TrackType::Audio, SubcodeType::None, 6);
        let assert_invalid = |change: fn(&mut Track)| {
            let mut tracks = test_tracks(&[kind; 3]);
            change(&mut tracks[1]);
            assert!(matches!(
                track_error(&tracks),
                Some(ChdWriteError::InvalidTrack(2))
            ));
        };
        assert_invalid(|track| track.number = 3);
        assert_invalid(|track| track.first_frame = 6);
        assert_invalid(|track| track.first_frame = 12);
        assert_invalid(|track| track.frames = 0);
        assert_invalid(|track| track.session = 0);
        assert_invalid(|track| track.session = 3);
        assert_invalid(|track| track.pregap.frames = MAXIMUM_DISC_FRAMES + 1);
        assert_invalid(|track| track.postgap_frames = MAXIMUM_DISC_FRAMES + 1);
        assert_invalid(|track| {
            track.pregap.is_stored = true;
            track.pregap.frames = 7;
        });

        let mut tracks = test_tracks(&[kind; 3]);
        tracks[0].session = 2;
        assert!(matches!(
            track_error(&tracks),
            Some(ChdWriteError::InvalidTrack(1))
        ));
        let mut tracks = test_tracks(&[kind; 3]);
        tracks[1].session = 2;
        assert!(matches!(
            track_error(&tracks),
            Some(ChdWriteError::InvalidTrack(3))
        ));
        tracks[2].session = 2;
        tracks[2].pregap.is_stored = true;
        tracks[2].pregap.frames = 6;
        assert!(track_error(&tracks).is_none());
    }
}
