//! Test typed metadata and all nested length boundaries.

mod common;

use common::{Frame, Stream, Subframe, decode, decode_chunks};
use flac::{DecodeEvent, Error, FlacDecoder, Metadata};

/// Write Vorbis comments with little-endian string lengths.
fn comments(fields: &[&str]) -> Vec<u8> {
    let mut bytes = 4u32.to_le_bytes().to_vec();
    bytes.extend_from_slice(b"test");
    bytes.extend_from_slice(&(fields.len() as u32).to_le_bytes());

    for field in fields {
        bytes.extend_from_slice(&(field.len() as u32).to_le_bytes());
        bytes.extend_from_slice(field.as_bytes());
    }

    bytes
}

/// Write an artwork block with a passive URI.
fn picture(kind: u32) -> Vec<u8> {
    let mut bytes = kind.to_be_bytes().to_vec();

    for text in ["-->", "Cover image"] {
        bytes.extend_from_slice(&(text.len() as u32).to_be_bytes());
        bytes.extend_from_slice(text.as_bytes());
    }

    bytes.extend_from_slice(&[0; 16]);
    let uri = b"https://example.invalid/art.png";
    bytes.extend_from_slice(&(uri.len() as u32).to_be_bytes());
    bytes.extend_from_slice(uri);
    bytes
}

/// Write a cuesheet with one regular track and one lead-out track.
fn cuesheet(is_cd: bool) -> Vec<u8> {
    let mut bytes = vec![0; 396];
    bytes[..13].copy_from_slice(b"1234567890123");
    bytes[128..136].copy_from_slice(&88200u64.to_be_bytes());
    bytes[136] = if is_cd { 0x80 } else { 0 };
    bytes[395] = 2;

    let mut track = [0; 36];
    track[8] = 1;
    track[9..21].copy_from_slice(b"AB1234567890");
    track[35] = 1;
    bytes.extend_from_slice(&track);

    let mut index = [0; 12];
    index[8] = 1;
    bytes.extend_from_slice(&index);

    track.fill(0);
    track[..8].copy_from_slice(&588u64.to_be_bytes());
    track[8] = if is_cd { 170 } else { 255 };
    bytes.extend_from_slice(&track);
    bytes
}

/// Write a sorted table with a usable point and a placeholder.
fn seek_table() -> Vec<u8> {
    let mut bytes = vec![0; 18];
    bytes[17] = 16;
    bytes.extend_from_slice(&u64::MAX.to_be_bytes());
    bytes.extend_from_slice(&[0xFF; 10]);
    bytes
}

/// Place metadata blocks before a valid audio frame.
fn stream_with_metadata(blocks: Vec<(u8, Vec<u8>)>) -> Vec<u8> {
    let frame = Frame::mono(Subframe::constant(0, 16), 16);
    let mut stream = Stream::for_frame(&frame);
    stream.metadata = blocks;
    stream.encode(&[frame.encode()])
}

/// Check public metadata fields, iterators, and case-insensitive tag lookup.
#[test]
fn exposes_every_metadata_type_without_fetching_picture_links() {
    let bytes = stream_with_metadata(vec![
        (1, vec![0; 3]),
        (2, b"TESTpayload".to_vec()),
        (3, seek_table()),
        (
            4,
            comments(&[
                "Title=First",
                "TITLE=Second=Part",
                "waveformatextensible_channel_mask=0X0000",
                "UNICODE=\u{5E9}\u{5DC}\u{5D5}\u{5DD}",
            ]),
        ),
        (5, cuesheet(true)),
        (6, picture(3)),
        (99, vec![1, 2, 3]),
    ]);

    let mut decoder = FlacDecoder::new();
    let mut offset = 0;
    let mut count = 0;

    loop {
        let step = decoder.decode(&bytes[offset..], true).unwrap();
        offset += step.consumed;

        match step.event {
            DecodeEvent::Metadata(metadata) => {
                count += 1;

                match metadata {
                    Metadata::StreamInfo(information) => assert_eq!(information.total_samples, 16),
                    Metadata::Padding(length) => assert_eq!(length, 3),
                    Metadata::Application(application) => {
                        assert_eq!(application.identifier, *b"TEST");
                        assert_eq!(application.data, b"payload");
                    }
                    Metadata::SeekTable(table) => {
                        let points: Vec<_> = table.points().collect();
                        assert_eq!(points.len(), 2);
                        assert_eq!(points[0].frame_samples, 16);
                        assert_eq!(points[1].sample_number, u64::MAX);
                    }
                    Metadata::VorbisComment(comments) => {
                        assert_eq!(comments.vendor, "test");
                        assert_eq!(comments.fields().count(), 4);
                        assert_eq!(comments.get("title"), Some("First"));
                        assert_eq!(
                            comments.get("unicode"),
                            Some("\u{5E9}\u{5DC}\u{5D5}\u{5DD}")
                        );
                        assert_eq!(comments.channel_mask(), Some(0));
                    }
                    Metadata::CueSheet(sheet) => {
                        assert!(sheet.is_cd);
                        assert_eq!(sheet.lead_in, 88200);
                        let tracks: Vec<_> = sheet.tracks().collect();
                        assert_eq!(tracks.len(), 2);
                        assert_eq!(tracks[0].isrc, b"AB1234567890");
                        assert_eq!(tracks[0].indexes().next().unwrap().number, 1);
                        assert_eq!(tracks[1].number, 170);
                        assert_eq!(tracks[1].indexes().len(), 0);
                    }
                    Metadata::Picture(picture) => {
                        assert_eq!(picture.picture_type, 3);
                        assert_eq!(picture.media_type, "-->");
                        assert_eq!(picture.description, "Cover image");
                        assert_eq!(picture.data, b"https://example.invalid/art.png");
                    }
                    Metadata::Unknown { block_type, data } => {
                        assert_eq!(block_type, 99);
                        assert_eq!(data, [1, 2, 3]);
                    }
                    _ => panic!("unexpected metadata"),
                }
            }
            DecodeEvent::End(_) => break,
            DecodeEvent::NeedInput | DecodeEvent::Frame(_) => {}
        }
    }

    assert_eq!(count, 8);
    assert_eq!(
        decode_chunks(&bytes, &(0..bytes.len()).collect::<Vec<_>>()).unwrap(),
        decode(&bytes).unwrap()
    );
}

/// Reject incomplete nested structures even when their outer lengths are valid.
#[test]
fn rejects_nested_metadata_truncation() {
    for (kind, payload) in [
        (2, b"TEST".to_vec()),
        (4, comments(&["TITLE=test"])),
        (5, cuesheet(false)),
        (6, picture(3)),
    ] {
        for length in 0..payload.len() {
            let bytes = stream_with_metadata(vec![(kind, payload[..length].to_vec())]);
            assert_eq!(
                decode(&bytes).unwrap_err(),
                Error::Metadata,
                "type {kind}, length {length}"
            );
        }
    }
}

/// Reject duplicate singleton blocks and duplicate icon types.
#[test]
fn rejects_duplicate_metadata_and_forbidden_block_type() {
    for (kind, payload) in [
        (3, seek_table()),
        (4, comments(&[])),
        (6, picture(1)),
        (6, picture(2)),
    ] {
        let bytes = stream_with_metadata(vec![(kind, payload.clone()), (kind, payload)]);
        assert_eq!(decode(&bytes).unwrap_err(), Error::Metadata);
    }

    assert_eq!(
        decode(&stream_with_metadata(vec![(0, vec![0; 34])])).unwrap_err(),
        Error::Metadata
    );
    assert_eq!(
        decode(&stream_with_metadata(vec![(127, vec![])])).unwrap_err(),
        Error::Metadata
    );
    assert!(
        decode(&stream_with_metadata(vec![
            (6, picture(3)),
            (6, picture(3))
        ]))
        .is_ok()
    );
}

/// Reject invalid seek ordering while accepting repeated trailing placeholders.
#[test]
fn validates_seek_points_and_placeholders() {
    let mut table = seek_table();
    table.extend_from_slice(&[0; 18]);
    assert_eq!(
        decode(&stream_with_metadata(vec![(3, table)])).unwrap_err(),
        Error::Metadata
    );

    let mut table = seek_table();
    table.extend_from_within(18..36);
    assert!(decode(&stream_with_metadata(vec![(3, table)])).is_ok());

    let mut table = vec![0; 36];
    table[17] = 16;
    table[35] = 16;
    assert_eq!(
        decode(&stream_with_metadata(vec![(3, table)])).unwrap_err(),
        Error::Metadata
    );

    assert!(decode(&stream_with_metadata(vec![(3, vec![])])).is_ok());
    assert_eq!(
        decode(&stream_with_metadata(vec![(3, vec![0; 17])])).unwrap_err(),
        Error::Metadata
    );
}

/// Reject invalid text and lengths before following nested fields.
#[test]
fn validates_comment_text_and_length_fields() {
    for field in [
        "NO_SEPARATOR",
        "BAD\nNAME=value",
        "WAVEFORMATEXTENSIBLE_CHANNEL_MASK=oops",
    ] {
        assert_eq!(
            decode(&stream_with_metadata(vec![(4, comments(&[field]))])).unwrap_err(),
            Error::Metadata
        );
    }

    let mut payload = comments(&["TITLE=value"]);
    payload[4] = 0xFF;
    assert_eq!(
        decode(&stream_with_metadata(vec![(4, payload)])).unwrap_err(),
        Error::Metadata
    );

    let mut payload = comments(&[]);
    payload[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        decode(&stream_with_metadata(vec![(4, payload)])).unwrap_err(),
        Error::Metadata
    );

    let mut payload = picture(3);
    payload[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        decode(&stream_with_metadata(vec![(6, payload)])).unwrap_err(),
        Error::Metadata
    );
}

/// Check cuesheet flags, track numbers, CD limits, and index constraints.
#[test]
fn validates_cuesheet_constraints() {
    for (offset, value) in [
        (136, 0x81),
        (137, 1),
        (395, 0),
        (404, 0),
        (417, 1),
        (431, 0),
        (440, 2),
        (479, 1),
    ] {
        let mut payload = cuesheet(true);
        payload[offset] = value;
        assert_eq!(
            decode(&stream_with_metadata(vec![(5, payload)])).unwrap_err(),
            Error::Metadata,
            "offset {offset}"
        );
    }

    let mut payload = cuesheet(true);
    payload[128..136].fill(0);
    assert_eq!(
        decode(&stream_with_metadata(vec![(5, payload)])).unwrap_err(),
        Error::Metadata
    );
    assert!(decode(&stream_with_metadata(vec![(5, cuesheet(false))])).is_ok());
}

/// Check padding bytes and require STREAMINFO as the first metadata block.
#[test]
fn validates_padding_and_first_metadata_block() {
    assert_eq!(
        decode(&stream_with_metadata(vec![(1, vec![0, 1, 0])])).unwrap_err(),
        Error::Metadata
    );
    assert!(decode(&stream_with_metadata(vec![(1, vec![])])).is_ok());

    let mut bytes = stream_with_metadata(vec![]);
    bytes[4] = 0x81;
    assert_eq!(decode(&bytes).unwrap_err(), Error::Metadata);
}

/// Accept multiple cuesheets because RFC 9639 does not forbid them.
#[test]
fn permits_multiple_cuesheets() {
    let bytes = stream_with_metadata(vec![(5, cuesheet(false)), (5, cuesheet(true))]);
    assert!(decode(&bytes).is_ok());
}

/// Skip the content of all blocks behind STREAMINFO, and keep the checks of their order and length.
#[test]
fn skips_the_content_of_metadata_blocks() {
    let decode_samples = |bytes: &[u8], chunk_size: usize| -> Result<u64, Error> {
        let mut decoder = FlacDecoder::without_metadata();
        let mut offset = 0;
        let mut end = 0;
        let mut blocks = 0;
        loop {
            let step = decoder.decode(&bytes[offset..end], end == bytes.len())?;
            offset += step.consumed;
            match step.event {
                DecodeEvent::NeedInput => end = end.saturating_add(chunk_size).min(bytes.len()),
                DecodeEvent::Metadata(Metadata::StreamInfo(_)) => blocks += 1,
                DecodeEvent::Metadata(other) => panic!("unexpected event {other:?}"),
                DecodeEvent::Frame(_) => {}
                DecodeEvent::End(integrity) => {
                    assert_eq!(blocks, 1);
                    return Ok(integrity.samples);
                }
            }
        }
    };

    let mut shift_jis = comments(&["TITLE=abcd"]);
    let length = shift_jis.len();
    shift_jis[length - 4..].copy_from_slice(&[0x83, 0x5E, 0x83, 0x43]);
    let mut short_cuesheet = cuesheet(true);
    short_cuesheet[136 + 1] = 1;
    let blocks = vec![
        (1, vec![1, 2, 3]),
        (4, shift_jis),
        (4, comments(&["text"])),
        (5, short_cuesheet),
        (3, vec![0; 5]),
        (6, Vec::new()),
        (127, vec![0xFF; 300]),
    ];
    for block in &blocks {
        let bytes = stream_with_metadata(vec![block.clone()]);
        assert_eq!(decode(&bytes).unwrap_err(), Error::Metadata);
        assert_eq!(decode_samples(&bytes, usize::MAX), Ok(16));
    }
    let bytes = stream_with_metadata(blocks);
    for chunk_size in [1, 7, bytes.len()] {
        assert_eq!(decode_samples(&bytes, chunk_size), Ok(16));
        for length in [46, 47, 200, 500] {
            assert_eq!(
                decode_samples(&bytes[..length], chunk_size),
                Err(Error::Truncated)
            );
        }
    }

    let mut out_of_order = bytes.clone();
    out_of_order[4] = 1;
    assert_eq!(decode_samples(&out_of_order, 9), Err(Error::Metadata));
    let repeated = stream_with_metadata(vec![(0, bytes[8..42].to_vec())]);
    assert_eq!(decode_samples(&repeated, 9), Err(Error::Metadata));
}
