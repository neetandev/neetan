//! Decode the independent hexadecimal examples from RFC 9639 Appendix D.

mod common;

use common::{Frame, Stream, Subframe, decode, decode_chunks};
use flac::Md5Status;

/// Convert a hexadecimal reference value to bytes.
fn hex_bytes(text: &str) -> Vec<u8> {
    let text: String = text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    (0..text.len())
        .step_by(2)
        .map(|offset| u8::from_str_radix(&text[offset..offset + 2], 16).unwrap())
        .collect()
}

/// Compare the decoded PCM with each RFC example and its MD5.
#[test]
fn appendix_d_examples_match_the_specification() {
    for (bytes, reference, channels, width) in [
        (
            include_bytes!("fixtures/rfc-example-1.flac").as_slice(),
            "F463 B028",
            2,
            2,
        ),
        (
            include_bytes!("fixtures/rfc-example-2.flac").as_slice(),
            "8428 B617 7946 3129 5E3A 2722 D445 D128 0B3D B723 EB45 DF28
          723F 1E25 9D46 4929 B841 7026 5747 B829 8F43 8127 AEC7 14DF
          9FC4 41DD 54C7 E4DE A5C4 40DD 1EC6 33DE 82C3 90DC 0BC4 02DD 4AC1 3EDB",
            2,
            2,
        ),
        (
            include_bytes!("fixtures/rfc-example-3.flac").as_slice(),
            "004F 6F4E 08C3 A6BC F32A 4335 0DE5 D2DA F40E 1813 06FC FB00",
            1,
            1,
        ),
    ] {
        let expected = hex_bytes(reference);
        let result = decode_chunks(bytes, &(0..bytes.len()).collect::<Vec<_>>()).unwrap();
        let mut actual = Vec::new();

        for (information, samples) in result.frames {
            for sample in 0..usize::from(information.block_size) {
                for channel in samples.iter().take(channels) {
                    actual.extend_from_slice(&channel[sample].to_le_bytes()[..width]);
                }
            }
        }

        assert_eq!(actual, expected);
        assert_eq!(result.integrity.md5, Md5Status::Verified);
    }
}

/// Check independent MD5 answers for sign extension at partial-byte depths.
#[test]
fn pcm_md5_uses_sign_extended_little_endian_samples() {
    for (depth, digest) in [
        (4, "e992fe3b8739962a54a79af21e0ed3b9"),
        (6, "ee11adee4a6f263b89ae0391bd888c8f"),
        (12, "07df19f2d3e8f3f226901fb996a53d11"),
        (20, "12264f63e931d8632cea60b5626ad10c"),
        (24, "f972673c3584d5d0c0836e4d66937acc"),
        (32, "af3b353638fd68fc7bb024d469eca92a"),
    ] {
        let bound = 1i64 << (depth - 1);
        let frame = Frame::mono(Subframe::verbatim(vec![-bound, -1, 0, 1, bound - 1]), depth);
        let mut stream = Stream::for_frame(&frame);
        stream.digest.copy_from_slice(&hex_bytes(digest));

        let result = decode(&stream.encode(&[frame.encode()])).unwrap();
        assert_eq!(result.integrity.md5, Md5Status::Verified);
    }
}
