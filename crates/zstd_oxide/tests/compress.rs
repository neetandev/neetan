//! Tests of the encoder.
#![forbid(unsafe_code)]

mod common;

use common::{Fixture, Random, fixture, stored, synthetic};
use zstd_oxide::{
    DecodeDictionary, DecodeOptions, DecodedFrame, EncodeDictionary, EncodeOptions, ErrorCode,
    MAX_LEVEL, MIN_LEVEL, compress, compress_bound, compress_using_dict,
    compress_using_prepared_dict, compress_with_options, compress_workspace_bound,
    decompress_frame, decompress_using_dict, decompress_using_prepared_dict,
    decompress_workspace_bound, encode_dictionary_workspace_bound, frame_content_size,
    frame_header,
};

/// Kinds of generated content.
const KINDS: [&str; 6] = ["zero", "random", "text", "wave", "records", "mixed"];

/// Largest size of a frame with one raw block above the size of its content.
const RAW_OVERHEAD: usize = 18;

/// Returns the workspace of an encoder.
fn encoder_workspace(options: EncodeOptions, length: usize, dictionary: usize) -> Vec<u8> {
    vec![0; compress_workspace_bound(options, length, dictionary).unwrap()]
}

/// Compresses `original` with the given level and checks the frame.
fn round_trip(original: &[u8], level: u8) -> Vec<u8> {
    let options = EncodeOptions {
        level,
        ..EncodeOptions::DEFAULT
    };
    let mut workspace = encoder_workspace(options, original.len(), 0);
    let mut compressed = vec![0; compress_bound(original.len()).unwrap()];
    let written = compress_with_options(&mut compressed, original, options, &mut workspace);
    compressed.truncate(written.unwrap());
    assert_eq!(
        frame_content_size(&compressed),
        Ok(Some(original.len() as u64))
    );

    let mut output = vec![0; original.len()];
    let mut workspace = vec![0; decompress_workspace_bound()];
    let options = DecodeOptions::DEFAULT;
    let decoded = decompress_frame(&mut output, &compressed, options, &mut workspace);
    let expected = DecodedFrame {
        read: compressed.len(),
        written: original.len(),
    };
    assert_eq!(decoded, Ok(expected));
    assert!(output == original);
    compressed
}

/// Compresses content of every kind with sizes around the limits of the format.
#[test]
fn round_trips() {
    for kind in KINDS {
        for length in [
            8, 63, 64, 255, 256, 257, 768, 1023, 1024, 18_816, 131_071, 131_072, 131_073, 400_000,
        ] {
            round_trip(&synthetic(kind, length), 9);
        }
    }
}

/// Compresses content of every small size.
#[test]
fn small_sizes() {
    for length in 0..300 {
        round_trip(&synthetic("text", length), 9);
        round_trip(&vec![7; length], 9);
    }
}

/// Compresses with and without a checksum. The checksum adds its size to the frame, and a changed
/// checksum gives an error.
#[test]
fn checksums() {
    let unchecked = EncodeOptions {
        checksum: false,
        ..EncodeOptions::DEFAULT
    };
    for kind in KINDS {
        for length in [0, 1, 200, 131_071, 131_072, 131_073, 400_000] {
            let original = synthetic(kind, length);
            let mut compressed = round_trip(&original, EncodeOptions::DEFAULT.level);
            assert!(frame_header(&compressed).unwrap().checksum_flag);

            let mut workspace = encoder_workspace(unchecked, length, 0);
            let mut plain = vec![0; compress_bound(length).unwrap()];
            let written =
                compress_with_options(&mut plain, &original, unchecked, &mut workspace).unwrap();
            plain.truncate(written);
            assert_eq!(written + 4, compressed.len());
            assert!(!frame_header(&plain).unwrap().checksum_flag);

            let mut output = vec![0; length];
            let mut workspace = vec![0; decompress_workspace_bound()];
            let options = DecodeOptions::DEFAULT;
            let decoded = decompress_frame(&mut output, &plain, options, &mut workspace);
            assert_eq!(decoded.map(|frame| frame.written), Ok(length));
            assert!(output == original);

            *compressed.last_mut().unwrap() ^= 1;
            let decoded = decompress_frame(&mut output, &compressed, options, &mut workspace);
            assert_eq!(decoded, Err(ErrorCode::ChecksumWrong));
        }
    }
}

/// Compresses with every level.
#[test]
fn levels() {
    let original = synthetic("mixed", 200_000);
    for level in MIN_LEVEL..=MAX_LEVEL {
        round_trip(&original, level);
    }
}

/// Finds matches at a distance that only a large window covers.
#[test]
fn window_of_a_level() {
    let chunk = synthetic("random", 60_000);
    let original = [&chunk[..], &vec![0; 1 << 20], &chunk].concat();
    let small = round_trip(&original, 1).len();
    let large = round_trip(&original, 9).len();
    assert!(small > 2 * chunk.len());
    assert!(large < chunk.len() + 2000);
}

/// Compares the sizes with those of `ZSTD_compress2` of zstd 1.5.7 at level 9.
#[test]
fn compressed_sizes() {
    for (kind, length, reference) in [
        ("zero", 18_816, 19),
        ("random", 18_816, 18_826),
        ("text", 100_000, 20_578),
        ("wave", 18_816, 16_530),
        ("records", 18_816, 1460),
        ("mixed", 400_000, 44_536),
    ] {
        let size = round_trip(&synthetic(kind, length), 9).len();
        assert!(size <= reference + reference / 50, "{kind}: {size}");
    }
}

/// Compresses with a raw and with a full dictionary, both plain and prepared.
#[test]
fn dictionaries() {
    let full = stored("text.dictionary");
    let raw = synthetic("text", 3000);
    let large = synthetic("mixed", 200_000);
    for dictionary in [&full[..], &raw, &large, b"short", b""] {
        for level in [1, 9, 22] {
            let options = EncodeOptions {
                level,
                ..EncodeOptions::DEFAULT
            };
            let size = encode_dictionary_workspace_bound(options, dictionary.len()).unwrap();
            let mut storage = vec![0; size];
            let encode = EncodeDictionary::new(dictionary, options, &mut storage).unwrap();
            let decode = DecodeDictionary::new(dictionary).unwrap();
            assert_eq!(encode.dict_id(), decode.dict_id());
            assert!(dictionary.ends_with(encode.dict_content()));

            for length in [0, 1, 100, 3000, 40_000, 300_000] {
                let original = synthetic("text", length);
                let mut encoder = encoder_workspace(options, length, dictionary.len());
                let mut decoder = vec![0; decompress_workspace_bound()];
                let mut plain = vec![0; compress_bound(length).unwrap()];
                let mut prepared = plain.clone();
                let written =
                    compress_using_dict(&mut plain, &original, dictionary, options, &mut encoder);
                plain.truncate(written.unwrap());
                let written =
                    compress_using_prepared_dict(&mut prepared, &original, &encode, &mut encoder);
                prepared.truncate(written.unwrap());

                for frame in [&plain, &prepared] {
                    assert_eq!(frame_header(frame).unwrap().dict_id, encode.dict_id());
                    let options = DecodeOptions::DEFAULT;
                    let mut output = vec![0; length];
                    let written = decompress_using_dict(
                        &mut output,
                        frame,
                        dictionary,
                        options,
                        &mut decoder,
                    );
                    assert_eq!(written, Ok(length));
                    assert!(output == original);
                    output.fill(0);
                    let written = decompress_using_prepared_dict(
                        &mut output,
                        frame,
                        &decode,
                        options,
                        &mut decoder,
                    );
                    assert_eq!(written, Ok(length));
                    assert!(output == original);
                }
            }
        }
    }
}

/// A dictionary makes the frame of a short text smaller.
#[test]
fn dictionary_gain() {
    let dictionary = stored("text.dictionary");
    let Fixture {
        original,
        compressed: reference,
    } = fixture("text-768-level22");
    let options = EncodeOptions::DEFAULT;
    let mut workspace = encoder_workspace(options, original.len(), dictionary.len());
    let mut compressed = vec![0; compress_bound(original.len()).unwrap()];
    let written = compress_using_dict(
        &mut compressed,
        &original,
        &dictionary,
        options,
        &mut workspace,
    );
    assert!(written.unwrap() < reference.len());
}

/// Damaged dictionaries give an error or a frame that decodes with the same dictionary.
#[test]
fn damaged_dictionaries() {
    let mut random = Random::new(2);
    let original = synthetic("text", 3000);
    let options = EncodeOptions {
        level: 1,
        ..EncodeOptions::DEFAULT
    };
    let valid = stored("text.dictionary");
    let mut encoder = encoder_workspace(options, original.len(), valid.len());
    let mut decoder = vec![0; decompress_workspace_bound()];
    let mut compressed = vec![0; compress_bound(original.len()).unwrap()];
    for _ in 0..300 {
        let mut dictionary = valid.clone();
        let position = 4 + random.below(200);
        dictionary[position] = random.bits() as u8;
        let written = compress_using_dict(
            &mut compressed,
            &original,
            &dictionary,
            options,
            &mut encoder,
        );
        let Ok(written) = written else {
            continue;
        };
        let mut output = vec![0; original.len()];
        let written = decompress_using_dict(
            &mut output,
            &compressed[..written],
            &dictionary,
            DecodeOptions::DEFAULT,
            &mut decoder,
        );
        assert_eq!(written, Ok(original.len()));
        assert!(output == original);
    }
}

/// Rejects a level out of range.
#[test]
fn invalid_levels() {
    for level in [0, MAX_LEVEL + 1, u8::MAX] {
        let options = EncodeOptions {
            level,
            ..EncodeOptions::DEFAULT
        };
        let expected = Err(ErrorCode::ParameterOutOfBound);
        assert_eq!(compress_workspace_bound(options, 100, 0), expected);
        assert_eq!(encode_dictionary_workspace_bound(options, 100), expected);
        let result = compress_with_options(&mut [0; 200], &[0; 100], options, &mut []);
        assert_eq!(result, expected);
        assert!(EncodeDictionary::new(b"raw content", options, &mut []).is_err());
    }
}

/// The level selects the size of the window and of the workspace for a dictionary.
#[test]
fn workspace_of_a_level() {
    let size = |level| {
        let options = EncodeOptions {
            level,
            ..EncodeOptions::DEFAULT
        };
        compress_workspace_bound(options, 1 << 28, 1 << 27).unwrap()
    };
    assert!(size(1) < size(9));
    assert!(size(9) < size(22));
}

/// Works with every alignment of the workspace and rejects a workspace that is too small.
#[test]
fn workspace_limits() {
    let original = synthetic("records", 5000);
    let options = EncodeOptions::DEFAULT;
    let bound = compress_workspace_bound(options, original.len(), 0).unwrap();
    let mut storage = vec![0; bound + 64];
    let mut compressed = vec![0; compress_bound(original.len()).unwrap()];
    let expected = round_trip(&original, options.level);
    for start in [0, 1, 2, 3, 5, 31, 63] {
        let workspace = &mut storage[start..start + bound];
        workspace.fill(0xA5);
        let written = compress(&mut compressed, &original, workspace).unwrap();
        assert!(compressed[..written] == expected);
    }
    for size in [0, 1, 63, bound / 2, bound - 200] {
        let result = compress(&mut compressed, &original, &mut storage[..size]);
        assert_eq!(result, Err(ErrorCode::WorkSpaceTooSmall));
    }
}

/// An output with space for a raw block is large enough for every content.
#[test]
fn output_limits() {
    let mut workspace = encoder_workspace(EncodeOptions::DEFAULT, 20_000, 0);
    for kind in KINDS {
        for length in [0, 1, 6, 7, 40, 300, 768, 18_816] {
            let original = synthetic(kind, length);
            let mut compressed = vec![0; length + RAW_OVERHEAD];
            let written = compress(&mut compressed, &original, &mut workspace).unwrap();
            let mut output = vec![0; length];
            let decoded = decompress_frame(
                &mut output,
                &compressed[..written],
                DecodeOptions::DEFAULT,
                &mut vec![0; decompress_workspace_bound()],
            );
            assert_eq!(decoded.unwrap().written, length);
            assert!(output == original);

            for size in [0, 5, length] {
                let result = compress(&mut compressed[..size], &original, &mut workspace);
                assert_eq!(result, Err(ErrorCode::DstSizeTooSmall));
            }
        }
    }
}

/// Every size at every level gives a bound or an error.
#[test]
fn input_limit() {
    let expected = Err(ErrorCode::SrcSizeWrong);
    assert_eq!(compress_bound(usize::MAX), expected);
    assert_eq!(compress_bound(0), Ok(64));

    let mut sizes = vec![0, 1, 513];
    for bits in 6..usize::BITS {
        sizes.extend([(1 << bits) - 1, 1 << bits, (1 << bits) + 1]);
    }
    sizes.extend((0..4).map(|distance| usize::MAX - distance));
    for level in MIN_LEVEL..=MAX_LEVEL {
        let options = EncodeOptions {
            level,
            ..EncodeOptions::DEFAULT
        };
        assert_eq!(compress_workspace_bound(options, usize::MAX, 0), expected);
        assert_eq!(compress_workspace_bound(options, usize::MAX, 1), expected);
        for &dictionary in &sizes {
            let bound = encode_dictionary_workspace_bound(options, dictionary).unwrap();
            assert!(bound >= dictionary.min(1 << 10));
            assert!(bound < 1 << 29);
            for &length in &sizes {
                if let Ok(bound) = compress_workspace_bound(options, length, dictionary) {
                    assert!(dictionary == 0 || bound > length);
                }
            }
            assert!(compress_workspace_bound(options, 0, dictionary).is_ok());
        }
    }
}
