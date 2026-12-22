//! Reject invalid structures without panics or unbounded allocations.

mod common;

use common::{
    BitWriter, Coding, Frame, Parameter, Residual, Stream, Subframe, checksum, decode,
    decode_chunks,
};
use flac::{DecodeEvent, DecoderLimits, Error, FlacDecoder};

/// Add a valid header and frame CRC around a test subframe.
fn stream_with_body(writer: BitWriter, depth: u8, count: usize) -> Vec<u8> {
    let frame = Frame::mono(Subframe::constant(0, count), depth);
    let mut encoded = frame.header();
    encoded.extend(writer.bytes);
    encoded.extend_from_slice(&checksum(&encoded, 16, 0x8005).to_be_bytes());

    Stream::for_frame(&frame).encode(&[encoded])
}

/// Reject every incomplete prefix of the independent RFC examples.
#[test]
fn rejects_truncation_at_every_byte() {
    for bytes in [
        include_bytes!("fixtures/rfc-example-1.flac").as_slice(),
        include_bytes!("fixtures/rfc-example-2.flac").as_slice(),
        include_bytes!("fixtures/rfc-example-3.flac").as_slice(),
    ] {
        for length in 0..bytes.len() {
            assert!(decode(&bytes[..length]).is_err(), "prefix {length}");
        }
    }
}

/// Separate header CRC, frame CRC, and PCM digest errors.
#[test]
fn rejects_checksum_and_digest_mismatches() {
    let original = include_bytes!("fixtures/rfc-example-1.flac");
    let mut bytes = original.to_vec();
    bytes[48] ^= 1;
    assert_eq!(decode(&bytes).unwrap_err(), Error::HeaderCrc);

    let mut bytes = original.to_vec();
    *bytes.last_mut().unwrap() ^= 1;
    assert_eq!(decode(&bytes).unwrap_err(), Error::FrameCrc);

    let mut bytes = original.to_vec();
    bytes[26] ^= 1;
    assert_eq!(decode(&bytes).unwrap_err(), Error::Md5Mismatch);
}

/// Reject reserved subframe types and a nonzero leading bit.
#[test]
fn rejects_reserved_subframe_headers() {
    for header in [0x80, 0x04, 0x0E, 0x1A, 0x3E] {
        let mut writer = BitWriter::default();
        writer.write(header, 8);
        writer.write(0, 16);

        assert!(decode(&stream_with_body(writer, 16, 16)).is_err());
    }
}

/// Reject wasted bits that remove the complete sample value.
#[test]
fn rejects_excessive_wasted_bits() {
    let mut writer = BitWriter::default();
    writer.write(1, 8);
    writer.unary(3);
    writer.align();

    assert_eq!(
        decode(&stream_with_body(writer, 4, 16)).unwrap_err(),
        Error::Subframe
    );
}

/// Reject forbidden LPC precision and negative shifts.
#[test]
fn rejects_invalid_lpc_parameters() {
    for (precision, shift) in [(15, 0), (0, 16), (0, 31)] {
        let mut writer = BitWriter::default();
        writer.write(64, 8);
        writer.signed(0, 16);
        writer.write(precision, 4);
        writer.write(shift, 5);
        writer.write(0, 32);
        writer.align();

        assert_eq!(
            decode(&stream_with_body(writer, 16, 16)).unwrap_err(),
            Error::Subframe
        );
    }
}

/// Reject reserved residual methods and invalid partition geometry.
#[test]
fn rejects_invalid_residual_parameters() {
    for (method, partition_order, count, order) in [
        (2, 0, 16, 0),
        (3, 0, 16, 0),
        (0, 1, 17, 0),
        (0, 4, 16, 1),
        (0, 15, 16, 0),
    ] {
        let mut writer = BitWriter::default();
        writer.write((8 + order) * 2, 8);
        if order == 1 {
            writer.write(0, 16);
        }
        writer.write(method, 2);
        writer.write(partition_order, 4);
        writer.write(0, 32);
        writer.align();

        let expected = if method >= 2 {
            Error::Unsupported
        } else {
            Error::Subframe
        };
        assert_eq!(
            decode(&stream_with_body(writer, 16, count)).unwrap_err(),
            expected
        );
    }
}

/// Reject the forbidden minimum residual without a long unary fixture.
#[test]
fn rejects_forbidden_residual_and_sample_overflow() {
    let mut writer = BitWriter::default();
    writer.write(16, 8);
    writer.write(1, 2);
    writer.write(0, 4);
    writer.write(30, 5);
    writer.unary(3);
    writer.write((1 << 30) - 1, 30);
    writer.align();

    assert_eq!(
        decode(&stream_with_body(writer, 32, 16)).unwrap_err(),
        Error::SampleRange
    );

    let mut writer = BitWriter::default();
    writer.write(18, 8);
    writer.write(7, 4);
    writer.write(0, 2);
    writer.write(0, 4);
    writer.write(0, 4);
    writer.unary(2);
    writer.align();

    assert_eq!(
        decode(&stream_with_body(writer, 4, 16)).unwrap_err(),
        Error::SampleRange
    );
}

/// Reject nonzero padding after a subframe.
#[test]
fn rejects_nonzero_frame_padding() {
    let mut writer = BitWriter::default();
    writer.write(0, 8);
    writer.write(0, 4);
    writer.write(1, 4);

    assert_eq!(
        decode(&stream_with_body(writer, 4, 16)).unwrap_err(),
        Error::Subframe
    );
}

/// Reject inconsistent block sequences and declared sample counts.
#[test]
fn rejects_invalid_frame_sequences() {
    let first = Frame::mono(Subframe::constant(1, 32), 16);
    let mut second = Frame::mono(Subframe::constant(2, 16), 16);
    second.number = 1;
    let mut stream = Stream::for_frame(&first);
    stream.total = 0;

    assert!(decode(&stream.encode(&[first.encode(), second.encode()])).is_ok());
    assert_eq!(
        decode(&stream.encode(&[first.encode(), second.encode(), second.encode()])).unwrap_err(),
        Error::Frame
    );

    second.number = 2;
    assert_eq!(
        decode(&stream.encode(&[first.encode(), second.encode()])).unwrap_err(),
        Error::Frame
    );

    second.number = 32;
    second.variable = true;
    assert_eq!(
        decode(&stream.encode(&[first.encode(), second.encode()])).unwrap_err(),
        Error::Frame
    );

    stream.total = 33;
    assert_eq!(
        decode(&stream.encode(&[first.encode()])).unwrap_err(),
        Error::SampleCount
    );
    stream.total = 31;
    assert_eq!(
        decode(&stream.encode(&[first.encode()])).unwrap_err(),
        Error::SampleCount
    );
}

/// Resume a long unary code once per byte without buffering the encoded frame.
#[test]
fn resumes_long_unary_codes_and_enforces_frame_limits() {
    let frame = Frame::mono(
        Subframe {
            samples: vec![262143],
            wasted: 0,
            coding: Coding::Fixed(
                0,
                Residual {
                    method: 0,
                    partition_order: 0,
                    parameters: vec![Parameter::Rice(0)],
                },
            ),
        },
        32,
    );
    let bytes = Stream::for_frame(&frame).encode(&[frame.encode()]);
    let result = decode_chunks(&bytes, &(0..bytes.len()).collect::<Vec<_>>()).unwrap();
    assert_eq!(result.frames[0].1, vec![vec![262143]]);

    let mut decoder = FlacDecoder::with_limits(DecoderLimits {
        max_metadata_bytes: 34,
        max_frame_bytes: Some(256),
    });
    let step = decoder.decode(&bytes, false).unwrap();
    let consumed = step.consumed;
    assert_eq!(
        decoder.decode(&bytes[consumed..], false).unwrap_err(),
        Error::ResourceLimit
    );
}

/// Compare complete-input and fragmented errors for modified subframes.
#[test]
fn mutated_subframes_never_panic_and_have_stable_errors() {
    let original = include_bytes!("fixtures/rfc-example-3.flac");
    let mut random = 0x1298_ABEFu32;

    for _ in 0..3000 {
        let mut bytes = original.to_vec();
        for _ in 0..3 {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            let position = 49 + random as usize % (bytes.len() - 51);
            bytes[position] ^= (random >> 16) as u8;
        }

        let end = bytes.len() - 2;
        let crc = checksum(&bytes[42..end], 16, 0x8005).to_be_bytes();
        bytes[end..].copy_from_slice(&crc);
        let complete = decode(&bytes);
        let fragmented = decode_chunks(&bytes, &[1, 7, 42, 49, 50, 53, 60]);
        assert_eq!(complete, fragmented);
    }
}

/// Feed arbitrary byte strings with explicit allocation and frame limits.
#[test]
fn arbitrary_input_never_panics_or_stalls() {
    let mut random = 0x1487_9513u32;

    for length in 0..512 {
        let mut bytes = Vec::new();
        for _ in 0..length {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push((random >> 24) as u8);
        }
        if length >= 4 {
            bytes[..4].copy_from_slice(b"fLaC");
        }

        let mut decoder = FlacDecoder::with_limits(DecoderLimits {
            max_metadata_bytes: 1024,
            max_frame_bytes: Some(4096),
        });
        let mut offset = 0;
        for iteration in 0..length + 10 {
            assert!(iteration < length + 9, "no parser progress");
            match decoder.decode(&bytes[offset..], true) {
                Err(_) => break,
                Ok(step) => {
                    offset += step.consumed;
                    if matches!(step.event, DecodeEvent::End(_)) {
                        break;
                    }
                    assert!(!matches!(step.event, DecodeEvent::NeedInput));
                }
            }
        }
    }
}
