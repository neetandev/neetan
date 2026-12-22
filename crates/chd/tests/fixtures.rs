//! Decoding of small files that `chdman` wrote.
//!
//! The files with the name of a codec, `all_codecs.chd` and `uncompressed.chd` hold the same disc:
//! a Mode 1 track with a Mode 2 sector, a sector with a wrong parity and repeated sectors, and an
//! audio track with a stored pregap. `track_types.chd` holds a track of each type with subcode.

use std::{io::Cursor, num::NonZeroUsize, ops::ControlFlow};

use chd::{
    ChdImage, DEFAULT_CODECS, FRAME_SIZE, HunkDecoder, Pregap, SUBCODE_SIZE, SubcodeType, Track,
    TrackType, WriteOptions, write_chd,
};

/// The disc without compression.
const UNCOMPRESSED: &[u8] = include_bytes!("fixtures/uncompressed.chd");

/// The disc with each codec alone and with all codecs, and the number of repeated hunks.
const COMPRESSED: [(&str, &[u8], usize); 5] = [
    ("deflate", include_bytes!("fixtures/deflate.chd"), 2),
    ("lzma", include_bytes!("fixtures/lzma.chd"), 2),
    ("zstandard", include_bytes!("fixtures/zstandard.chd"), 2),
    ("flac", include_bytes!("fixtures/flac.chd"), 2),
    ("all codecs", include_bytes!("fixtures/all_codecs.chd"), 4),
];

/// The disc with a track of each type. A hunk has 27 frames and more than 65536 bytes.
const TRACK_TYPES: &[u8] = include_bytes!("fixtures/track_types.chd");

/// Opens a file and decodes all of its frames.
fn decode(file: &[u8]) -> (ChdImage, Vec<u8>) {
    let mut file = Cursor::new(file);
    let image = ChdImage::open(&mut file).unwrap();
    let mut decoder = HunkDecoder::new(&image);
    let mut frames = vec![0; image.hunk_count() as usize * image.hunk_size()];
    for (index, output) in frames.chunks_mut(image.hunk_size()).enumerate() {
        let hunk = image.hunk(index as u32).unwrap();
        decoder.read_hunk(&mut file, &hunk, output).unwrap();
    }
    frames.truncate(image.frame_count() as usize * FRAME_SIZE);
    (image, frames)
}

/// Verifies that all codecs give the frames of the file without compression.
#[test]
fn all_codecs_give_the_same_frames() {
    let (uncompressed, expected) = decode(UNCOMPRESSED);
    assert_eq!(expected.len(), 20 * FRAME_SIZE);
    for (name, file, repeated) in COMPRESSED {
        let (image, frames) = decode(file);
        assert!(frames == expected, "{name}");
        assert_eq!(image.tracks(), uncompressed.tracks(), "{name}");
        let count = (0..image.hunk_count())
            .filter(|&index| image.hunk(index).unwrap().source() != index)
            .count();
        assert_eq!(count, repeated, "{name}");
    }
}

/// Verifies the tracks of the disc.
#[test]
fn tracks_of_the_disc() {
    let (image, _) = decode(UNCOMPRESSED);
    let pregap = |frames, track_type, is_stored| Pregap {
        frames,
        track_type,
        subcode_type: SubcodeType::None,
        is_stored,
    };
    let expected = [
        Track {
            number: 1,
            session: 1,
            track_type: TrackType::Mode1Raw,
            subcode_type: SubcodeType::None,
            first_frame: 0,
            frames: 12,
            pregap: pregap(0, TrackType::Mode1, false),
            postgap_frames: 0,
        },
        Track {
            number: 2,
            session: 1,
            track_type: TrackType::Audio,
            subcode_type: SubcodeType::None,
            first_frame: 12,
            frames: 7,
            pregap: pregap(2, TrackType::Audio, true),
            postgap_frames: 0,
        },
    ];
    assert_eq!(image.tracks(), expected);
}

/// Verifies the place of the sector data and of the subcode for each track type.
#[test]
fn frames_of_each_track_type() {
    let (image, frames) = decode(TRACK_TYPES);
    let types: Vec<TrackType> = image
        .tracks()
        .iter()
        .map(|track| track.track_type)
        .collect();
    assert_eq!(
        types,
        [
            TrackType::Mode1,
            TrackType::Mode1Raw,
            TrackType::Mode2,
            TrackType::Mode2Form1,
            TrackType::Mode2Form2,
            TrackType::Mode2FormMix,
            TrackType::Mode2Raw,
            TrackType::Audio,
        ]
    );
    let mut first_frame = 0;
    for track in image.tracks() {
        let number = usize::from(track.number);
        let subcode_type = if number % 2 == 1 {
            SubcodeType::Cooked
        } else {
            SubcodeType::Raw
        };
        assert_eq!(track.subcode_type, subcode_type);
        assert_eq!(track.frames as usize, number);
        assert_eq!(track.first_frame, first_frame);
        first_frame += track.frames.next_multiple_of(4);
        for index in 0..number {
            let start = (track.first_frame as usize + index) * FRAME_SIZE;
            let frame = &frames[start..start + FRAME_SIZE];
            let (data, rest) = frame.split_at(track.track_type.data_size());
            let (subcode, padding) = rest.split_at(SUBCODE_SIZE);
            let text = format!("track {number} frame {index} ").repeat(200);
            assert_eq!(data, &text.as_bytes()[..data.len()]);
            assert!(
                subcode
                    .iter()
                    .all(|&byte| byte == (number * 16 + index) as u8)
            );
            assert!(padding.iter().all(|&byte| byte == 0));
        }
    }
    assert_eq!(first_frame, image.frame_count());
}

/// Verifies that a written file has the metadata and both SHA-1 values of the files of `chdman`.
#[test]
fn written_files_have_the_same_metadata_and_hashes() {
    /// The place of both SHA-1 values in the header.
    const HASHES: std::ops::Range<usize> = 64..104;
    /// The end of the header and the start of the metadata.
    const METADATA_START: usize = 124;

    for file in [COMPRESSED[4].1, TRACK_TYPES] {
        let (image, frames) = decode(file);
        let mut output = Cursor::new(Vec::new());
        write_chd(
            &mut output,
            image.tracks(),
            &|track: &Track, frame, place: &mut [u8]| {
                let start = (track.first_frame + frame) as usize * FRAME_SIZE;
                place.copy_from_slice(&frames[start..start + place.len()]);
            },
            &WriteOptions {
                codecs: &DEFAULT_CODECS,
                thread_count: NonZeroUsize::MIN,
            },
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let written = output.into_inner();
        assert_eq!(written[HASHES], file[HASHES]);
        let metadata_end = image.hunk(0).unwrap().stored_range().start as usize;
        let metadata = METADATA_START..metadata_end;
        assert_eq!(written[metadata.clone()], file[metadata]);
        assert!(decode(&written).1 == frames);
    }
}
