//! The metadata of a new file: the text entries of the tracks.

use crate::{
    Track,
    metadata::{ENTRY_HEADER_LENGTH, SESSION_TAG, STORED_PREGAP_PREFIX, TRACK_TAG},
    sha1::{Sha1, sha1},
};

/// Flag of an entry that the SHA-1 of the file covers.
const CHECKSUM_FLAG: u8 = 1;

/// An entry with text.
pub(crate) struct MetadataEntry {
    /// The tag of the entry.
    tag: [u8; 4],
    /// The text with a zero byte at the end.
    data: Vec<u8>,
}

/// Returns the entries of the tracks. A disc with several sessions has an entry in front of the
/// first track of each session.
pub(crate) fn track_entries(tracks: &[Track]) -> Vec<MetadataEntry> {
    let has_sessions = tracks.last().is_some_and(|track| track.session > 1);
    let mut session = 0;
    let mut entries = Vec::with_capacity(tracks.len());
    let mut add_entry = |tag, text: String| {
        entries.push(MetadataEntry {
            tag,
            data: text.into_bytes(),
        });
    };
    for track in tracks {
        if has_sessions && track.session != session {
            session = track.session;
            add_entry(
                SESSION_TAG,
                format!("SESSION:{session} TRACK:{}\0", track.number),
            );
        }
        let pregap = &track.pregap;
        let prefix = if pregap.is_stored {
            STORED_PREGAP_PREFIX.to_string()
        } else {
            String::new()
        };
        let text = format!(
            "TRACK:{} TYPE:{} SUBTYPE:{} FRAMES:{} PREGAP:{} PGTYPE:{prefix}{} PGSUB:{} \
             POSTGAP:{}\0",
            track.number,
            track.track_type.name(),
            track.subcode_type.name(),
            track.frames,
            pregap.frames,
            pregap.track_type.name(),
            pregap.subcode_type.name(),
            track.postgap_frames,
        );
        add_entry(TRACK_TAG, text);
    }
    entries
}

/// Returns the linked list of the entries for a position in the file.
pub(crate) fn encode_entries(entries: &[MetadataEntry], position: u64) -> Vec<u8> {
    let mut list = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let next = if index + 1 < entries.len() {
            position + (list.len() + ENTRY_HEADER_LENGTH + entry.data.len()) as u64
        } else {
            0
        };
        list.extend_from_slice(&entry.tag);
        list.push(CHECKSUM_FLAG);
        list.extend_from_slice(&(entry.data.len() as u32).to_be_bytes()[1..]);
        list.extend_from_slice(&next.to_be_bytes());
        list.extend_from_slice(&entry.data);
    }
    list
}

/// Returns the SHA-1 of a file: it covers the SHA-1 of the frames, and the tags and the SHA-1 of all
/// entries in ascending order.
pub(crate) fn file_sha1(raw_sha1: &[u8; 20], entries: &[MetadataEntry]) -> [u8; 20] {
    let mut digests: Vec<([u8; 4], [u8; 20])> = entries
        .iter()
        .map(|entry| (entry.tag, sha1(&entry.data)))
        .collect();
    digests.sort_unstable();
    let mut file_sha1 = Sha1::new();
    file_sha1.update(raw_sha1);
    for (tag, digest) in &digests {
        file_sha1.update(tag);
        file_sha1.update(digest);
    }
    file_sha1.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Pregap, SubcodeType, TrackType, test_image::test_tracks};

    /// Returns the tags and texts of the entries of tracks.
    fn texts(tracks: &[Track]) -> Vec<([u8; 4], String)> {
        track_entries(tracks)
            .into_iter()
            .map(|entry| (entry.tag, String::from_utf8(entry.data).unwrap()))
            .collect()
    }

    /// Verifies the text of tracks with and without a stored pregap.
    #[test]
    fn text_of_the_tracks() {
        let mut tracks = test_tracks(&[
            (TrackType::Mode1Raw, SubcodeType::Raw, 100),
            (TrackType::Audio, SubcodeType::None, 200),
        ]);
        tracks[0].postgap_frames = 75;
        tracks[1].pregap = Pregap {
            frames: 150,
            track_type: TrackType::Audio,
            subcode_type: SubcodeType::Cooked,
            is_stored: true,
        };
        let expected = [
            "TRACK:1 TYPE:MODE1_RAW SUBTYPE:RW_RAW FRAMES:100 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE \
             POSTGAP:75\0",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:200 PREGAP:150 PGTYPE:VAUDIO PGSUB:RW \
             POSTGAP:0\0",
        ];
        assert_eq!(
            texts(&tracks),
            expected.map(|text| (*b"CHT2", text.to_string()))
        );
    }

    /// Verifies that each session of a disc with several sessions has an entry.
    #[test]
    fn text_of_the_sessions() {
        let mut tracks = test_tracks(&[(TrackType::Audio, SubcodeType::None, 4); 4]);
        tracks[2].session = 2;
        tracks[3].session = 3;
        let entries = texts(&tracks);
        let tags: Vec<[u8; 4]> = entries.iter().map(|entry| entry.0).collect();
        assert_eq!(
            tags,
            [
                *b"CHSE", *b"CHT2", *b"CHT2", *b"CHSE", *b"CHT2", *b"CHSE", *b"CHT2"
            ]
        );
        assert_eq!(entries[0].1, "SESSION:1 TRACK:1\0");
        assert_eq!(entries[3].1, "SESSION:2 TRACK:3\0");
        assert_eq!(entries[5].1, "SESSION:3 TRACK:4\0");
    }

    /// Verifies the bytes of the linked list.
    #[test]
    fn bytes_of_the_list() {
        let entries = [("AB", *b"CHSE"), ("CDE", *b"CHT2")].map(|(text, tag)| MetadataEntry {
            tag,
            data: text.as_bytes().to_vec(),
        });
        let list = encode_entries(&entries, 0x1000);
        let expected = b"CHSE\x01\0\0\x02\0\0\0\0\0\0\x10\x12AB\
                         CHT2\x01\0\0\x03\0\0\0\0\0\0\0\0CDE";
        assert_eq!(list, expected);
    }
}
