//! Tests of the decoder with frames of the reference library.
//!
//! The library zstd 1.5.7 wrote the stored frames from the output of `common::synthetic`. The name
//! of a frame tells the kind and the length of the content and the compression level. The part
//! `checksum` stands for `ZSTD_c_checksumFlag` 1 and the part `unsized` for `ZSTD_c_contentSizeFlag`
//! 0. A single call of `ZSTD_compress2` wrote each frame.
//!
//! `ZDICT_trainFromBuffer` made `text.dictionary` from 256 samples of 256 bytes, which are
//! `synthetic("text", 65536)`. The frames with the part `raw` use `synthetic("text", 700)` as a raw
//! dictionary. `ZSTD_CCtx_loadDictionary` loaded the dictionaries.
#![forbid(unsafe_code)]

mod common;

use common::{Fixture, Random, fixture, stored, synthetic};
use zstd_oxide::{
    DecodeDictionary, DecodeOptions, DecodedFrame, ErrorCode, decompress, decompress_frame,
    decompress_using_dict, decompress_using_prepared_dict, decompress_with_options,
    decompress_workspace_bound, frame_content_size, frame_header,
};

/// The first four bytes of a standard frame.
const MAGIC_NUMBER: u32 = 0xFD2F_B528;

/// The smallest number in the first four bytes of a skippable frame.
const SKIPPABLE_MAGIC_NUMBER: u32 = 0x184D_2A50;

/// The stored frames without a dictionary.
const FRAMES: [&str; 21] = [
    "zero-0-level22",
    "zero-0-level3-checksum-unsized",
    "text-1-level22",
    "zero-18816-level22",
    "zero-300000-level3-checksum-unsized",
    "random-4000-level22",
    "random-200-level1-checksum",
    "text-768-level22",
    "text-5000-level1",
    "text-5000-level9-checksum-unsized",
    "text-18816-level22",
    "text-18816-level3-checksum",
    "text-140000-level19-checksum",
    "wave-18816-level22",
    "wave-6000-level1-unsized",
    "records-18816-level22",
    "records-18816-level5-checksum-unsized",
    "records-768-level22",
    "mixed-400000-level22-checksum",
    "mixed-200000-level1-unsized",
    "mixed-18816-level15",
];
/// The stored frames with a dictionary.
const DICTIONARY_FRAMES: [&str; 4] = [
    "text-3000-level22-dictionary",
    "text-3000-level3-checksum-unsized-dictionary",
    "text-2000-level22-raw",
    "records-5000-level3-raw",
];

/// Returns the dictionary of a stored frame.
fn dictionary(name: &str) -> Vec<u8> {
    if name.ends_with("-dictionary") {
        stored("text.dictionary")
    } else {
        synthetic("text", 700)
    }
}

/// Decompresses `src` to a buffer of `capacity` bytes.
fn decode(src: &[u8], capacity: usize) -> Result<Vec<u8>, ErrorCode> {
    let mut output = vec![0; capacity];
    let mut workspace = vec![0; decompress_workspace_bound()];
    let written = decompress(&mut output, src, &mut workspace)?;
    output.truncate(written);
    Ok(output)
}

/// Decompresses the first frame of `src` to a buffer of `capacity` bytes.
fn decode_frame(src: &[u8], capacity: usize) -> Result<DecodedFrame, ErrorCode> {
    let mut output = vec![0; capacity];
    let mut workspace = vec![0; decompress_workspace_bound()];
    decompress_frame(&mut output, src, DecodeOptions::DEFAULT, &mut workspace)
}

/// Returns a frame with one block and a content size below 256.
fn single_block_frame(
    block_type: u32,
    block_size: usize,
    content_size: u8,
    block: &[u8],
) -> Vec<u8> {
    let mut frame = MAGIC_NUMBER.to_le_bytes().to_vec();
    frame.extend_from_slice(&[0b0010_0000, content_size]);
    let header = (block_size as u32) << 3 | block_type << 1 | 1;
    frame.extend_from_slice(&header.to_le_bytes()[..3]);
    frame.extend_from_slice(block);
    frame
}

/// Returns a frame with one compressed block, a window of 1024 bytes and no content size.
fn compressed_block_frame(block: &[u8]) -> Vec<u8> {
    let mut frame = single_block_frame(2, block.len(), 0, block);
    frame[4..6].fill(0);
    frame
}

/// Returns a skippable frame.
fn skippable(payload: &[u8]) -> Vec<u8> {
    let mut frame = (SKIPPABLE_MAGIC_NUMBER + 5).to_le_bytes().to_vec();
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Decodes every stored frame to a buffer of the exact size and to a larger one.
#[test]
fn reference_frames() {
    for name in FRAMES {
        let Fixture {
            original,
            compressed,
        } = fixture(name);
        for extra in [0, 1, 31, 32, 33, 300_000] {
            let output = decode(&compressed, original.len() + extra)
                .unwrap_or_else(|error| panic!("{name} with {extra} more bytes: {error:?}"));
            assert!(output == original, "{name} with {extra} more bytes");
        }
        assert_eq!(
            decode_frame(&compressed, original.len()),
            Ok(DecodedFrame {
                read: compressed.len(),
                written: original.len(),
            }),
            "{name}"
        );
    }
}

/// Decodes matches with offsets above 16 MB.
#[test]
fn far_matches() {
    let fixture = fixture("far-17000000-level22");
    let output = decode(&fixture.compressed, fixture.original.len()).unwrap();
    assert!(output == fixture.original);
}

/// Checks the header fields of the stored frames.
#[test]
fn frame_headers() {
    for name in FRAMES {
        let fixture = fixture(name);
        let header = frame_header(&fixture.compressed).unwrap();
        let size = (!name.contains("unsized")).then_some(fixture.original.len() as u64);
        assert_eq!(frame_content_size(&fixture.compressed), Ok(size), "{name}");
        assert_eq!(header.checksum_flag, name.contains("checksum"), "{name}");
        assert_eq!(header.dict_id, 0, "{name}");
    }
}

/// Decodes the stored frames that need a dictionary with the plain and the prepared dictionary.
#[test]
fn dictionary_frames() {
    let options = DecodeOptions::DEFAULT;
    let mut workspace = vec![0; decompress_workspace_bound()];
    for name in DICTIONARY_FRAMES {
        let Fixture {
            original,
            compressed,
        } = fixture(name);
        let dictionary = dictionary(name);
        let prepared = DecodeDictionary::new(&dictionary).unwrap();
        let header = frame_header(&compressed).unwrap();
        assert_eq!(header.dict_id, prepared.dict_id(), "{name}");

        for extra in [0, 100] {
            let mut output = vec![0; original.len() + extra];
            let written = decompress_using_dict(
                &mut output,
                &compressed,
                &dictionary,
                options,
                &mut workspace,
            );
            assert_eq!(written, Ok(original.len()), "{name}");
            assert!(output[..original.len()] == original, "{name}");

            output.fill(0);
            let written = decompress_using_prepared_dict(
                &mut output,
                &compressed,
                &prepared,
                options,
                &mut workspace,
            );
            assert_eq!(written, Ok(original.len()), "{name}");
            assert!(output[..original.len()] == original, "{name}");
        }
    }
}

/// Rejects a full dictionary with another number and a missing dictionary.
#[test]
fn wrong_dictionary() {
    let fixture = fixture("text-3000-level22-dictionary");
    let mut dictionary = stored("text.dictionary");
    dictionary[4] ^= 1;
    let mut output = vec![0; fixture.original.len()];
    let mut workspace = vec![0; decompress_workspace_bound()];
    for dictionary in [&dictionary[..], &[]] {
        let result = decompress_using_dict(
            &mut output,
            &fixture.compressed,
            dictionary,
            DecodeOptions::DEFAULT,
            &mut workspace,
        );
        assert_eq!(result, Err(ErrorCode::DictionaryWrong));
    }
}

/// Reports the size of the first frame and leaves the data behind it alone.
#[test]
fn data_behind_a_frame() {
    let first = fixture("text-768-level22");
    let second = fixture("text-5000-level9-checksum-unsized");
    let expected = Ok(DecodedFrame {
        read: first.compressed.len(),
        written: first.original.len(),
    });

    for behind in [&[0][..], &[1, 2, 3, 4, 5, 6, 7], &second.compressed] {
        let mut src = first.compressed.clone();
        src.extend_from_slice(behind);
        assert_eq!(decode_frame(&src, first.original.len()), expected);
        assert_eq!(decode_frame(&src, 100_000), expected);
    }

    let mut src = first.compressed.clone();
    src.push(0);
    assert_eq!(decode(&src, 100_000), Err(ErrorCode::SrcSizeWrong));
    src.extend_from_slice(&[0; 8]);
    assert_eq!(decode(&src, 100_000), Err(ErrorCode::PrefixUnknown));
}

/// Decodes several frames with skippable frames between them.
#[test]
fn several_frames() {
    let first = fixture("text-768-level22");
    let second = fixture("text-5000-level9-checksum-unsized");
    let mut src = skippable(b"sidecar");
    src.extend_from_slice(&first.compressed);
    src.extend_from_slice(&skippable(b""));
    src.extend_from_slice(&second.compressed);

    let expected = [first.original, second.original].concat();
    assert!(decode(&src, expected.len()).unwrap() == expected);
    assert_eq!(decode_frame(&src, 100_000), Err(ErrorCode::PrefixUnknown));
    assert_eq!(decode(&[], 0), Ok(Vec::new()));
    assert_eq!(decode_frame(&[], 0), Err(ErrorCode::SrcSizeWrong));
}

/// A match of a frame does not reach the output of an earlier frame.
#[test]
fn matches_stay_in_their_frame() {
    // One literal and one match of length 3. All codes are RLE, and the offset is `1 + bits`.
    let frame =
        |bits: u8| compressed_block_frame(&[1 << 3, b'x', 1, 0b0101_0100, 1, 2, 0, 4 | bits]);
    let first = single_block_frame(0, 5, 5, b"first");
    let output = decode(&[&first[..], &frame(0)].concat(), 100).unwrap();
    assert_eq!(output, b"firstxxxx");
    let output = decode(&[&first[..], &frame(1)].concat(), 100);
    assert_eq!(output, Err(ErrorCode::CorruptionDetected));
}

/// Every shorter prefix of a frame and every smaller output is an error.
#[test]
fn truncation() {
    for name in [
        "zero-0-level3-checksum-unsized",
        "zero-18816-level22",
        "random-200-level1-checksum",
        "text-768-level22",
        "text-5000-level9-checksum-unsized",
        "records-768-level22",
    ] {
        let fixture = fixture(name);
        for length in 1..fixture.compressed.len() {
            let src = &fixture.compressed[..length];
            assert!(
                decode(src, fixture.original.len()).is_err(),
                "{name} {length}"
            );
        }
        let sizes = (0..fixture.original.len().min(200))
            .chain(fixture.original.len().saturating_sub(70)..fixture.original.len());
        for capacity in sizes {
            assert!(
                decode(&fixture.compressed, capacity).is_err(),
                "{name} {capacity}"
            );
        }
    }
}

/// Damaged frames give an error or an output within the buffer.
#[test]
fn damage() {
    let mut random = Random::new(1);
    let mut workspace = vec![0; decompress_workspace_bound()];
    let options = DecodeOptions::DEFAULT;
    for name in FRAMES.into_iter().chain(DICTIONARY_FRAMES) {
        let fixture = fixture(name);
        if fixture.compressed.len() > 6000 {
            continue;
        }
        let dictionary = if DICTIONARY_FRAMES.contains(&name) {
            dictionary(name)
        } else {
            Vec::new()
        };
        for _ in 0..300 {
            let mut src = fixture.compressed.clone();
            let mut dictionary = dictionary.clone();
            for _ in 0..1 + random.below(4) {
                let position = random.below(src.len());
                src[position] = random.bits() as u8;
            }
            if !dictionary.is_empty() && random.below(2) == 0 {
                let position = random.below(dictionary.len().min(200));
                dictionary[position] = random.bits() as u8;
            }
            let mut output = vec![0; fixture.original.len() + random.below(40)];
            let result =
                decompress_using_dict(&mut output, &src, &dictionary, options, &mut workspace);
            assert!(result.is_err() || result.unwrap() <= output.len());
        }
    }
}

/// Detects damage of the content with the checksum.
#[test]
fn checksum() {
    let mut fixture = fixture("random-200-level1-checksum");
    fixture.compressed[50] ^= 1;
    let result = decode(&fixture.compressed, fixture.original.len());
    assert_eq!(result, Err(ErrorCode::ChecksumWrong));
}

/// Rejects a frame with a window above the limit of the caller.
#[test]
fn window_limit() {
    let fixture = fixture("text-5000-level9-checksum-unsized");
    let window_size = frame_header(&fixture.compressed).unwrap().window_size as usize;
    let mut output = vec![0; fixture.original.len()];
    let mut workspace = vec![0; decompress_workspace_bound()];
    let mut decode = |max_window_size| {
        let options = DecodeOptions { max_window_size };
        decompress_with_options(&mut output, &fixture.compressed, options, &mut workspace)
    };
    assert_eq!(decode(window_size), Ok(fixture.original.len()));
    assert_eq!(
        decode(window_size - 1),
        Err(ErrorCode::FrameParameterWindowTooLarge)
    );
}

/// Compressed blocks need the workspace. Blocks of the other types do not use it.
#[test]
fn small_workspace() {
    let mut output = vec![0; 20_000];
    let compressed = fixture("text-768-level22").compressed;
    for size in [0, 1, 767] {
        let result = decompress(&mut output, &compressed, &mut vec![0; size]);
        assert_eq!(result, Err(ErrorCode::WorkSpaceTooSmall));
    }
    assert_eq!(decompress(&mut output, &compressed, &mut [0; 768]), Ok(768));
    let raw = fixture("random-4000-level22").compressed;
    assert_eq!(decompress(&mut output, &raw, &mut []), Ok(4000));
}

/// Decodes raw and RLE blocks.
#[test]
fn raw_and_rle_blocks() {
    let raw = single_block_frame(0, 5, 5, b"hello");
    assert_eq!(decode(&raw, 5).unwrap(), b"hello");
    let rle = single_block_frame(1, 64, 64, b"z");
    assert_eq!(decode(&rle, 64).unwrap(), [b'z'; 64]);
    let reserved = single_block_frame(3, 5, 5, b"hello");
    assert_eq!(decode(&reserved, 5), Err(ErrorCode::CorruptionDetected));
}

/// Rejects a compressed block that is larger than the largest content of a block.
#[test]
fn large_compressed_block() {
    let block = [&[5 << 3][..], b"hello", &[0]].concat();
    let frame = single_block_frame(2, block.len(), 5, &block);
    assert_eq!(decode(&frame, 5), Err(ErrorCode::SrcSizeWrong));
}

/// Rejects blocks of every type with more content than the window of the frame allows.
#[test]
fn block_content_limit() {
    let frame = |block_type: u32, size: usize, block: &[u8]| {
        let mut frame = MAGIC_NUMBER.to_le_bytes().to_vec();
        frame.extend_from_slice(&[0, 0]);
        let header = (size as u32) << 3 | block_type << 1 | 1;
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(block);
        frame
    };
    let raw = |size: usize| frame(0, size, &vec![b'r'; size]);
    let rle = |size: usize| frame(1, size, b"r");
    let rle_literals = |size: usize| {
        let header = 1 | 3 << 2 | (size as u32) << 4;
        frame(2, 5, &[&header.to_le_bytes()[..3], b"r", &[0]].concat())
    };
    // One literal and one match with offset 1. The match length code 45 has the base 515 and 9
    // additional bits. The code 46 has the base 1027 and 10 additional bits.
    let sequence = |size: usize| {
        let match_length = size - 1;
        let (code, base, nb_bits) = if match_length < 1027 {
            (45, 515, 9)
        } else {
            (46, 1027, 10)
        };
        let bits = 1 << (nb_bits + 2) | (match_length - base) as u32;
        let bits = &bits.to_le_bytes()[..2];
        frame(
            2,
            9,
            &[&[1 << 3, b'r', 1, 0b0101_0100, 1, 2, code][..], bits].concat(),
        )
    };

    let blocks: [&dyn Fn(usize) -> Vec<u8>; 4] = [&raw, &rle, &rle_literals, &sequence];
    for block in blocks {
        for capacity in [1024, 1025, 1100, 5000] {
            assert_eq!(decode(&block(1023), capacity), Ok(vec![b'r'; 1023]));
            assert_eq!(decode(&block(1024), capacity), Ok(vec![b'r'; 1024]));
            for size in [1025, 1026, 1030, 1100] {
                let result = decode(&block(size), capacity);
                assert_eq!(result, Err(ErrorCode::CorruptionDetected));
            }
        }
        assert_eq!(decode(&block(1024), 1023), Err(ErrorCode::DstSizeTooSmall));
    }
}

/// Decodes compressed blocks without sequences and each type of literals.
#[test]
fn blocks_with_literals_only() {
    let raw = compressed_block_frame(&[&[5 << 3][..], b"hello", &[0]].concat());
    assert_eq!(decode(&raw, 5).unwrap(), b"hello");

    let rle = compressed_block_frame(&[6 << 3 | 1, b'z', 0]);
    assert_eq!(decode(&rle, 6).unwrap(), b"zzzzzz");

    let expected = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaabbbbbbbbbbbbbbbbccccccccdddd";
    let huffman = [
        0x06, 0xE0, 0xE9, 0xBB, 0x01, 0xD4, 0x11, 0x49, 0x02, 0x00, 0x00, 0x50, 0x55, 0x55, 0x55,
        0xF5, 0xFF, 0xFF, 0xFF, 0x1F,
    ];
    let header = 2 | (expected.len() as u32) << 4 | (huffman.len() as u32) << 14;
    let block = [&header.to_le_bytes()[..3], &huffman, &[0]].concat();
    let frame = compressed_block_frame(&block);
    assert_eq!(decode(&frame, expected.len()).unwrap(), expected);
}

/// Parses the headers of skippable frames and of frames with large windows.
#[test]
fn window_sizes() {
    let header = frame_header(&skippable(b"metadata")).unwrap();
    assert_eq!(header.frame_type, zstd_oxide::FrameType::Skippable);
    assert_eq!(header.frame_content_size, 8);

    let with_window_log = |window_log: u8| {
        let mut frame = MAGIC_NUMBER.to_le_bytes().to_vec();
        frame.extend_from_slice(&[0, (window_log - 10) << 3]);
        frame_header(&frame).map(|header| header.window_size)
    };
    assert_eq!(with_window_log(10), Ok(1 << 10));
    assert_eq!(with_window_log(30), Ok(1 << 30));
    let log31 = if usize::BITS == 64 {
        Ok(1 << 31)
    } else {
        Err(ErrorCode::FrameParameterWindowTooLarge)
    };
    assert_eq!(with_window_log(31), log31);
}
