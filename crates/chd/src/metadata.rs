//! The metadata of a CHD file: a linked list of entries with the tracks of the disc.

use std::io::{Read, Seek};

use crate::{
    ChdError, MAXIMUM_DISC_FRAMES, MAXIMUM_TRACK_COUNT, Pregap, SubcodeType, Track, TrackType,
    file_reader::{FileReader, big_endian},
    track::TRACK_PADDING,
};

/// Number of bytes in front of the data of an entry.
pub(crate) const ENTRY_HEADER_LENGTH: usize = 16;

/// Largest number of entries. It also ends the walk through a list with a cycle.
const MAXIMUM_ENTRY_COUNT: usize = 1024;

/// Largest number of bytes of an entry with text.
const MAXIMUM_TEXT_LENGTH: usize = 256;

/// Tag of a track with its pregap and postgap.
pub(crate) const TRACK_TAG: [u8; 4] = *b"CHT2";

/// Tag of a track without a pregap and a postgap.
pub(crate) const SHORT_TRACK_TAG: [u8; 4] = *b"CHTR";

/// Tag of the first track of a session.
pub(crate) const SESSION_TAG: [u8; 4] = *b"CHSE";

/// Tag of the binary track list of old versions.
pub(crate) const OLD_TRACK_LIST_TAG: [u8; 4] = *b"CHCD";

/// Tags of the tracks of a GD-ROM.
pub(crate) const GD_ROM_TAGS: [[u8; 4]; 2] = [*b"CHGD", *b"CHGT"];

/// The start of a pregap type when the file holds the frames of the pregap.
pub(crate) const STORED_PREGAP_PREFIX: char = 'V';

/// Reads the tracks from the list of entries that starts at `offset`.
pub(crate) fn read_tracks(
    reader: &mut FileReader<'_, impl Read + Seek + ?Sized>,
    mut offset: u64,
) -> Result<Vec<Track>, ChdError> {
    let mut parser = TrackParser::default();
    let mut has_old_track_list = false;
    let mut entry_count = 0;
    while offset != 0 {
        entry_count += 1;
        if entry_count > MAXIMUM_ENTRY_COUNT {
            return Err(ChdError::DamagedMetadata);
        }
        let header = reader.read_array::<ENTRY_HEADER_LENGTH>(offset)?;
        let tag = [header[0], header[1], header[2], header[3]];
        let length = big_endian(&header[5..8]);
        // The read of the header shows that this sum is in the file.
        let data_offset = offset + ENTRY_HEADER_LENGTH as u64;
        reader.check_range(data_offset, length)?;
        offset = big_endian(&header[8..16]);

        if GD_ROM_TAGS.contains(&tag) {
            return Err(ChdError::GdRom);
        }
        has_old_track_list |= tag == OLD_TRACK_LIST_TAG;
        if [TRACK_TAG, SHORT_TRACK_TAG, SESSION_TAG].contains(&tag) {
            let mut buffer = [0; MAXIMUM_TEXT_LENGTH];
            let data = buffer
                .get_mut(..length as usize)
                .ok_or(ChdError::DamagedMetadata)?;
            reader.read_into(data_offset, data)?;
            parser
                .add_entry(tag, data)
                .ok_or(ChdError::DamagedMetadata)?;
        }
    }
    if parser.tracks.is_empty() {
        return Err(if has_old_track_list {
            ChdError::OldTrackList
        } else {
            ChdError::NoCdTracks
        });
    }
    parser.finish().ok_or(ChdError::DamagedMetadata)
}

/// Builds the tracks from the text entries.
#[derive(Default)]
struct TrackParser {
    /// The tracks so far. All are in the first session until the end.
    tracks: Vec<Track>,
    /// The number of the first track of each session.
    session_starts: Vec<usize>,
    /// Number of frames of the tracks so far with their padding.
    next_frame: u32,
}

impl TrackParser {
    /// Adds a text entry. Returns `None` for an invalid entry.
    fn add_entry(&mut self, tag: [u8; 4], data: &[u8]) -> Option<()> {
        let length = data
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(data.len());
        let text = str::from_utf8(&data[..length]).ok()?;
        if tag == SESSION_TAG {
            self.add_session(text)
        } else {
            self.add_track(text, tag == TRACK_TAG)
        }
    }

    /// Adds a session. An entry without a track number belongs to the next track.
    fn add_session(&mut self, text: &str) -> Option<()> {
        let first_track = match read_fields(text, ["SESSION", "TRACK"]) {
            Some([_, track]) => track.parse().ok()?,
            None => self.tracks.len() + 1,
        };
        let [session] = read_fields(text, ["SESSION"])?;
        let is_in_order = match self.session_starts.last() {
            Some(&previous) => first_track > previous,
            None => first_track == 1,
        };
        if !is_in_order || session.parse() != Ok(self.session_starts.len() + 1) {
            return None;
        }
        self.session_starts.push(first_track);
        Some(())
    }

    /// Adds a track. The gaps are present in the long form.
    fn add_track(&mut self, text: &str, has_gaps: bool) -> Option<()> {
        let [number, track_type, subcode_type, frames] =
            read_fields(text, ["TRACK", "TYPE", "SUBTYPE", "FRAMES"])?;
        let number: usize = number.parse().ok()?;
        if number != self.tracks.len() + 1 || number > MAXIMUM_TRACK_COUNT {
            return None;
        }
        let track_type = TrackType::from_name(track_type)?;
        let subcode_type = SubcodeType::from_name(subcode_type)?;
        let frames: u32 = frames.parse().ok()?;
        if frames == 0 {
            return None;
        }
        let padded_frames = frames.checked_next_multiple_of(TRACK_PADDING)?;
        let next_frame = self.next_frame.checked_add(padded_frames)?;

        let mut pregap = Pregap {
            frames: 0,
            track_type,
            subcode_type,
            is_stored: false,
        };
        let mut postgap_frames = 0;
        if has_gaps {
            let [.., pregap_frames, pregap_type, pregap_subcode, postgap] = read_fields(
                text,
                [
                    "TRACK", "TYPE", "SUBTYPE", "FRAMES", "PREGAP", "PGTYPE", "PGSUB", "POSTGAP",
                ],
            )?;
            let stored_type = pregap_type.strip_prefix(STORED_PREGAP_PREFIX);
            pregap = Pregap {
                frames: pregap_frames.parse().ok()?,
                track_type: TrackType::from_name(stored_type.unwrap_or(pregap_type))?,
                subcode_type: SubcodeType::from_name(pregap_subcode)?,
                is_stored: stored_type.is_some(),
            };
            postgap_frames = postgap.parse().ok()?;
            let maximum_pregap = if pregap.is_stored {
                frames
            } else {
                MAXIMUM_DISC_FRAMES
            };
            if pregap.frames > maximum_pregap || postgap_frames > MAXIMUM_DISC_FRAMES {
                return None;
            }
        }

        self.tracks.push(Track {
            number: number as u8,
            session: 1,
            track_type,
            subcode_type,
            first_frame: self.next_frame,
            frames,
            pregap,
            postgap_frames,
        });
        self.next_frame = next_frame;
        Some(())
    }

    /// Assigns the sessions and returns the tracks. Returns `None` when a session has no tracks.
    fn finish(mut self) -> Option<Vec<Track>> {
        for (session, &first_track) in self.session_starts.iter().enumerate() {
            let tracks = self.tracks.get_mut(first_track - 1..)?;
            if tracks.is_empty() {
                return None;
            }
            for track in tracks {
                track.session = session as u8 + 1;
            }
        }
        Some(self.tracks)
    }
}

/// Reads the values of fields in the form `KEY:VALUE` that have the given order. Text after the
/// last field is ignored.
fn read_fields<'a, const COUNT: usize>(
    text: &'a str,
    keys: [&str; COUNT],
) -> Option<[&'a str; COUNT]> {
    let mut words = text.split_ascii_whitespace();
    let mut values = [""; COUNT];
    for (value, key) in values.iter_mut().zip(keys) {
        *value = words.next()?.strip_prefix(key)?.strip_prefix(':')?;
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ChdImage,
        test_image::{TestImage, open, test_frames, track_entry},
    };

    /// Number of frames of the test files.
    const TEST_FRAMES: usize = 16;

    /// Opens a file with metadata entries.
    fn open_entries(metadata: Vec<([u8; 4], Vec<u8>)>) -> Result<ChdImage, ChdError> {
        let mut image = TestImage::new(*b"cdzl", 8, &test_frames(TEST_FRAMES));
        image.metadata = metadata;
        open(&image.build())
    }

    /// Opens a file with text entries.
    fn open_texts(entries: &[([u8; 4], &str)]) -> Result<ChdImage, ChdError> {
        open_entries(
            entries
                .iter()
                .map(|(tag, text)| (*tag, text.as_bytes().to_vec()))
                .collect(),
        )
    }

    /// Asserts that a single track entry is damaged metadata.
    fn assert_damaged(tag: [u8; 4], text: &str) {
        assert!(
            matches!(open_texts(&[(tag, text)]), Err(ChdError::DamagedMetadata)),
            "{text}"
        );
    }

    /// Verifies all values of tracks with and without gaps.
    #[test]
    fn values_of_the_tracks() {
        let image = open_texts(&[
            (*b"NOTE", "TRACK:9"),
            (
                TRACK_TAG,
                "TRACK:1 TYPE:MODE1_RAW SUBTYPE:RW FRAMES:5 PREGAP:2 PGTYPE:VMODE1_RAW \
                 PGSUB:RW POSTGAP:75\0",
            ),
            (
                SHORT_TRACK_TAG,
                "TRACK:2 TYPE:AUDIO SUBTYPE:RW_RAW FRAMES:4",
            ),
            (
                TRACK_TAG,
                "TRACK:3 TYPE:MODE2 SUBTYPE:NONE FRAMES:1 PREGAP:150 PGTYPE:MODE1 PGSUB:NONE \
                 POSTGAP:0 MORE:1",
            ),
        ])
        .unwrap();
        let expected = [
            Track {
                number: 1,
                session: 1,
                track_type: TrackType::Mode1Raw,
                subcode_type: SubcodeType::Cooked,
                first_frame: 0,
                frames: 5,
                pregap: Pregap {
                    frames: 2,
                    track_type: TrackType::Mode1Raw,
                    subcode_type: SubcodeType::Cooked,
                    is_stored: true,
                },
                postgap_frames: 75,
            },
            Track {
                number: 2,
                session: 1,
                track_type: TrackType::Audio,
                subcode_type: SubcodeType::Raw,
                first_frame: 8,
                frames: 4,
                pregap: Pregap {
                    frames: 0,
                    track_type: TrackType::Audio,
                    subcode_type: SubcodeType::Raw,
                    is_stored: false,
                },
                postgap_frames: 0,
            },
            Track {
                number: 3,
                session: 1,
                track_type: TrackType::Mode2,
                subcode_type: SubcodeType::None,
                first_frame: 12,
                frames: 1,
                pregap: Pregap {
                    frames: 150,
                    track_type: TrackType::Mode1,
                    subcode_type: SubcodeType::None,
                    is_stored: false,
                },
                postgap_frames: 0,
            },
        ];
        assert_eq!(image.tracks(), expected);
    }

    /// Verifies the names of all track types and the number of their bytes.
    #[test]
    fn names_of_the_track_types() {
        for (name, track_type, data_size) in [
            ("MODE1", TrackType::Mode1, 2048),
            ("MODE1/2048", TrackType::Mode1, 2048),
            ("MODE1_RAW", TrackType::Mode1Raw, 2352),
            ("MODE1/2352", TrackType::Mode1Raw, 2352),
            ("MODE2", TrackType::Mode2, 2336),
            ("MODE2/2336", TrackType::Mode2, 2336),
            ("MODE2_FORM1", TrackType::Mode2Form1, 2048),
            ("MODE2/2048", TrackType::Mode2Form1, 2048),
            ("MODE2_FORM2", TrackType::Mode2Form2, 2324),
            ("MODE2/2324", TrackType::Mode2Form2, 2324),
            ("MODE2_FORM_MIX", TrackType::Mode2FormMix, 2336),
            ("MODE2_RAW", TrackType::Mode2Raw, 2352),
            ("MODE2/2352", TrackType::Mode2Raw, 2352),
            ("CDI/2352", TrackType::Mode2Raw, 2352),
            ("AUDIO", TrackType::Audio, 2352),
            ("CDG", TrackType::Audio, 2352),
        ] {
            let text = format!("TRACK:1 TYPE:{name} SUBTYPE:NONE FRAMES:16");
            let image = open_texts(&[(SHORT_TRACK_TAG, &text)]).unwrap();
            assert_eq!(image.tracks()[0].track_type, track_type);
            assert_eq!(track_type.data_size(), data_size);
        }
    }

    /// Verifies the refusal of invalid text.
    #[test]
    fn invalid_text_is_refused() {
        for text in [
            "",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE",
            "TRACK:1 SUBTYPE:NONE TYPE:AUDIO FRAMES:4",
            "TRACK:0 TYPE:AUDIO SUBTYPE:NONE FRAMES:4",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:4",
            "TRACK:-1 TYPE:AUDIO SUBTYPE:NONE FRAMES:4",
            "TRACK:1 TYPE:VIDEO SUBTYPE:NONE FRAMES:4",
            "TRACK:1 TYPE:AUDIO SUBTYPE:ALL FRAMES:4",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:0",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:x",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:17",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:450001",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:4294967292",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:4294967295",
            "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:4294967296",
        ] {
            assert_damaged(SHORT_TRACK_TAG, text);
        }
        for gaps in [
            "",
            "PREGAP:0 PGTYPE:MODE1 PGSUB:NONE",
            "PREGAP:x PGTYPE:MODE1 PGSUB:NONE POSTGAP:0",
            "PREGAP:450001 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0",
            "PREGAP:9 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0",
            "PREGAP:0 PGTYPE:WAUDIO PGSUB:NONE POSTGAP:0",
            "PREGAP:0 PGTYPE:MODE1 PGSUB:ALL POSTGAP:0",
            "PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:450001",
        ] {
            let text = format!("TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:8 {gaps}");
            assert_damaged(TRACK_TAG, &text);
        }
        assert!(matches!(
            open_entries(vec![(TRACK_TAG, vec![0xFF; 40])]),
            Err(ChdError::DamagedMetadata)
        ));
    }

    /// Verifies the largest length of a text entry.
    #[test]
    fn text_length_at_the_limit() {
        let (tag, mut data) = track_entry(1, 16);
        data.resize(MAXIMUM_TEXT_LENGTH, 0);
        assert!(open_entries(vec![(tag, data.clone())]).is_ok());
        data.push(0);
        assert!(matches!(
            open_entries(vec![(tag, data)]),
            Err(ChdError::DamagedMetadata)
        ));
    }

    /// Verifies that the numbers of the tracks are in order and end at 99.
    #[test]
    fn track_numbers_are_in_order() {
        let entries = |count| (1..=count).map(|number| track_entry(number, 1)).collect();
        let mut image = TestImage::new(*b"cdzl", 8, &test_frames(396));
        image.metadata = entries(99);
        let tracks = open(&image.build()).unwrap().tracks().to_vec();
        assert_eq!(tracks.len(), 99);
        assert_eq!(tracks[98].first_frame, 392);
        image.metadata = entries(100);
        assert!(matches!(
            open(&image.build()),
            Err(ChdError::DamagedMetadata)
        ));
        for numbers in [[1, 1], [1, 3], [2, 1]] {
            let metadata = numbers.map(|number| track_entry(number, 4)).to_vec();
            assert!(matches!(
                open_entries(metadata),
                Err(ChdError::DamagedMetadata)
            ));
        }
    }

    /// Verifies that the padding of the tracks counts for the size of the data.
    #[test]
    fn tracks_fit_the_data() {
        assert!(open_entries(vec![track_entry(1, 9), track_entry(2, 1)]).is_ok());
        assert!(matches!(
            open_entries(vec![track_entry(1, 13), track_entry(2, 1)]),
            Err(ChdError::DamagedMetadata)
        ));
    }

    /// Verifies the sessions with and without the number of their first track.
    #[test]
    fn sessions_of_the_tracks() {
        let track = |number| {
            let (tag, data) = track_entry(number, 4);
            (tag, String::from_utf8(data).unwrap())
        };
        let (first, second, third) = (track(1), track(2), track(3));
        let sessions = |entries: &[([u8; 4], &str)]| -> Option<Vec<u8>> {
            let image = open_texts(entries).ok()?;
            Some(image.tracks().iter().map(|track| track.session).collect())
        };
        let session = |text| (SESSION_TAG, text);
        let (first, second, third) = (
            (first.0, first.1.as_str()),
            (second.0, second.1.as_str()),
            (third.0, third.1.as_str()),
        );
        let expected = Some(vec![1, 2, 2]);
        let (long_first, long_second) = ("SESSION:1 TRACK:1\0", "SESSION:2 TRACK:2\0");
        assert_eq!(
            sessions(&[
                session(long_first),
                first,
                session(long_second),
                second,
                third
            ]),
            expected
        );
        assert_eq!(
            sessions(&[
                session(long_first),
                session(long_second),
                first,
                second,
                third
            ]),
            expected
        );
        assert_eq!(
            sessions(&[
                session("SESSION:1"),
                first,
                session("SESSION:2"),
                second,
                third
            ]),
            expected
        );
        for (first_text, second_text) in [
            ("SESSION:1 TRACK:1", "SESSION:3 TRACK:2"),
            ("SESSION:1 TRACK:1", "SESSION:2 TRACK:1"),
            ("SESSION:1 TRACK:1", "SESSION:2 TRACK:4"),
            ("SESSION:1 TRACK:1", "SESSION:2 TRACK:5"),
            ("SESSION:1 TRACK:2", "SESSION:2 TRACK:3"),
            ("SESSION:2 TRACK:1", "SESSION:3 TRACK:2"),
            ("SESSION", "SESSION:2 TRACK:2"),
        ] {
            let entries = [
                session(first_text),
                first,
                session(second_text),
                second,
                third,
            ];
            assert_eq!(sessions(&entries), None, "{first_text} {second_text}");
        }
    }

    /// Verifies the errors for a GD-ROM, a hard disk, an old track list, and a file without
    /// metadata.
    #[test]
    fn other_content_is_named() {
        for tag in GD_ROM_TAGS {
            assert!(matches!(
                open_entries(vec![track_entry(1, 16), (tag, b"TRACK:1".to_vec())]),
                Err(ChdError::GdRom)
            ));
        }
        let geometry = (*b"GDDD", b"CYLS:10,HEADS:2,SECS:8,BPS:512\0".to_vec());
        assert!(matches!(
            open_entries(vec![geometry]),
            Err(ChdError::NoCdTracks)
        ));
        assert!(matches!(
            open_entries(Vec::new()),
            Err(ChdError::NoCdTracks)
        ));
        assert!(matches!(
            open_entries(vec![(OLD_TRACK_LIST_TAG, vec![0; 2380])]),
            Err(ChdError::OldTrackList)
        ));
    }

    /// Verifies that the content is named before the sizes and codecs of a hard disk are checked.
    #[test]
    fn a_hard_disk_is_named_with_its_own_sizes() {
        let mut image = TestImage::new(*b"cdzl", 8, &test_frames(TEST_FRAMES));
        image.metadata = vec![(*b"GDDD", b"CYLS:10".to_vec())];
        let mut file = image.build();
        file[16..20].copy_from_slice(b"lzma");
        file[56..60].copy_from_slice(&4096u32.to_be_bytes());
        file[60..64].copy_from_slice(&512u32.to_be_bytes());
        assert!(matches!(open(&file), Err(ChdError::NoCdTracks)));
    }

    /// Verifies the end of the walk through a list with a cycle and the limit of the entries.
    #[test]
    fn the_number_of_entries_is_limited() {
        let notes = |count| {
            let mut metadata = vec![(*b"NOTE", Vec::new()); count];
            metadata.push(track_entry(1, 16));
            metadata
        };
        assert!(open_entries(notes(MAXIMUM_ENTRY_COUNT - 1)).is_ok());
        assert!(matches!(
            open_entries(notes(MAXIMUM_ENTRY_COUNT)),
            Err(ChdError::DamagedMetadata)
        ));

        let mut image = TestImage::new(*b"cdzl", 8, &test_frames(TEST_FRAMES));
        image.metadata = vec![(*b"NOTE", vec![0; 8]); 2];
        let mut file = image.build();
        // The second entry points to the first one and then to itself.
        for target in [124u64, 124 + 24] {
            file[124 + 24 + 8..124 + 24 + 16].copy_from_slice(&target.to_be_bytes());
            assert!(matches!(open(&file), Err(ChdError::DamagedMetadata)));
        }
    }

    /// Verifies the error for entries behind the end of the file.
    #[test]
    fn entries_outside_of_the_file_are_refused() {
        let file = TestImage::new(*b"cdzl", 8, &test_frames(TEST_FRAMES)).build();
        for offset in [file.len() as u64 - 15, file.len() as u64, u64::MAX] {
            let mut file = file.clone();
            file[48..56].copy_from_slice(&offset.to_be_bytes());
            assert!(matches!(open(&file), Err(ChdError::Truncated)));
        }
        let mut long_entry = file;
        long_entry[129..132].fill(0xFF);
        assert!(matches!(open(&long_entry), Err(ChdError::Truncated)));
    }
}
