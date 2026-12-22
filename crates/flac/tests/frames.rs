//! Tests of bare frames without a stream marker and metadata.
//!
//! libFLAC 1.4.3 wrote the stored streams with level 8 and without the streamable subset. The file
//! names hold the signal, the number of samples for each channel, and the block size.

mod common;

use std::path::Path;

use common::{Frame, Subframe, checksum};
use flac::{EncoderError, Error, FrameDecoder, FrameEncoder, FrameProperties, Level};

/// The names of the stored streams.
const STREAM_NAMES: [&str; 13] = [
    "silence-4704-2352",
    "music-588-588",
    "music-2353-2352",
    "music-4704-2352",
    "music-5880-2352",
    "noise-588-588",
    "impulse-4704-2352",
    "equal-4704-2352",
    "inverted-4704-2352",
    "sector-4704-2352",
    "extreme-4704-2352",
    "shifted-4704-2352",
    "shifted-1000-16",
];
/// The signals of the synthetic input.
const SIGNALS: [&str; 9] = [
    "silence", "music", "noise", "impulse", "equal", "inverted", "sector", "extreme", "shifted",
];
/// Both compression levels.
const LEVELS: [Level; 2] = [Level::Balanced, Level::Slow];

/// Return the properties of 16-bit stereo audio from a CD with a block size.
fn properties(block_size: u16) -> FrameProperties {
    FrameProperties {
        sample_rate: 44100,
        channels: 2,
        bits_per_sample: 16,
        block_size,
    }
}

/// Return the next value of a deterministic sequence.
fn random(state: &mut u32) -> u32 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state
}

/// Return one sample of a triangle wave.
fn triangle(index: i32, period: i32, height: i32) -> i32 {
    ((index % period) * 4 - 2 * period).abs() * height / period - height
}

/// Create interleaved big-endian stereo PCM.
fn synthetic(signal: &str, samples: usize) -> Vec<u8> {
    let mut state = 0x1234_5678;
    let mut bytes = Vec::with_capacity(4 * samples);
    for index in 0..samples as i32 {
        let value = random(&mut state);
        let hiss = (value & 0x1F) as i32 - 16;
        let left = triangle(index, 337, 9000) + triangle(index, 91, 2500) + hiss;
        let [left, right] = match signal {
            "silence" => [0, 0],
            "music" => [left, left / 2 + triangle(index, 149, 4000)],
            "noise" => [value as i32, (value >> 16) as i32],
            "impulse" if index % 701 == 13 => [32767, -20000],
            "impulse" => [0, 1],
            "equal" => [left, left],
            "inverted" => [left, -left],
            "sector" => [index % 521 * 1911, index * 7 % 256 * 257],
            "extreme" if index % 3 == 0 => [-32768, 32767],
            "extreme" => [32767, -32768],
            "shifted" => [(left / 64) << 6, (hiss / 8) << 11],
            _ => panic!("unknown signal {signal}"),
        };
        bytes.extend_from_slice(&(left as i16).to_be_bytes());
        bytes.extend_from_slice(&(right as i16).to_be_bytes());
    }
    bytes
}

/// Convert interleaved big-endian stereo PCM to planar samples.
fn planar(bytes: &[u8]) -> [Vec<i32>; 2] {
    [0, 2].map(|offset| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| i32::from(i16::from_be_bytes([sample[offset], sample[offset + 1]])))
            .collect()
    })
}

/// A stored stream with its input and its block size.
struct Stream {
    name: &'static str,
    block_size: u16,
    original: Vec<u8>,
    frames: Vec<u8>,
}

/// Load the stored streams and create their input.
fn streams() -> Vec<Stream> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frames");
    STREAM_NAMES
        .into_iter()
        .map(|name| {
            let mut fields = name.split('-');
            let signal = fields.next().unwrap();
            let samples = fields.next().unwrap().parse().unwrap();
            Stream {
                name,
                block_size: fields.next().unwrap().parse().unwrap(),
                original: synthetic(signal, samples),
                frames: std::fs::read(directory.join(format!("{name}.frames"))).unwrap(),
            }
        })
        .collect()
}

/// Encode a complete stream with a new encoder.
fn encode(block_size: u16, level: Level, input: &[u8]) -> Vec<u8> {
    let mut output = vec![0; 2 * input.len() + 1000];
    let length = FrameEncoder::new(properties(block_size), level)
        .unwrap()
        .encode_big_endian(input, &mut output)
        .unwrap();
    output.truncate(length);
    output
}

/// Decode a stream of 16-bit stereo audio with a new decoder.
fn decode(block_size: u16, input: &[u8], samples: usize) -> Result<(usize, Vec<u8>), Error> {
    let mut output = vec![0xAA; 4 * samples];
    let length = FrameDecoder::new(properties(block_size))
        .unwrap()
        .decode_big_endian(input, &mut output)?;
    Ok((length, output))
}

/// Check the PCM and the exact length with different bytes after the last frame.
fn check_trailing_bytes(name: &str, block_size: u16, frames: &[u8], original: &[u8]) {
    let mut state = 0x8765_4321;
    let noise: Vec<u8> = (0..300).map(|_| random(&mut state) as u8).collect();
    for tail in [
        &[][..],
        &[0; 40],
        &[0xFF; 40],
        &[0xFF, 0xF8],
        &[0xFF, 0xF8, 0x79, 0x18, 0x02, 0x09, 0x2F],
        &noise,
        frames,
    ] {
        let input = [frames, tail].concat();
        let (length, output) = decode(block_size, &input, original.len() / 4).unwrap();
        assert_eq!(length, frames.len(), "{name}");
        assert_eq!(output, original, "{name}");
    }
}

/// Decode the streams of libFLAC to both output formats.
#[test]
fn decodes_libflac_streams_with_trailing_bytes() {
    for stream in streams() {
        check_trailing_bytes(
            stream.name,
            stream.block_size,
            &stream.frames,
            &stream.original,
        );

        let samples = stream.original.len() / 4;
        let mut left = vec![0; samples];
        let mut right = vec![0; samples];
        let length = FrameDecoder::new(properties(stream.block_size))
            .unwrap()
            .decode(&stream.frames, &mut [&mut left, &mut right]);
        assert_eq!(length, Ok(stream.frames.len()));
        assert_eq!([left, right], planar(&stream.original));
    }
}

/// Encode and decode full and shorter last frames, and compare both input formats.
#[test]
fn round_trips_every_signal_and_last_frame_length() {
    for signal in SIGNALS {
        for level in LEVELS {
            for (samples, block_size) in [
                (4704, 2352),
                (5880, 2352),
                (4705, 2352),
                (4703, 2352),
                (588, 588),
                (1, 2352),
                (15, 16),
                (333, 16),
            ] {
                let original = synthetic(signal, samples);
                let frames = encode(block_size, level, &original);
                check_trailing_bytes(signal, block_size, &frames, &original);

                let [left, right] = planar(&original);
                let mut output = vec![0; frames.len()];
                let length = FrameEncoder::new(properties(block_size), level)
                    .unwrap()
                    .encode(&[&left, &right], &mut output);
                assert_eq!(length, Ok(frames.len()));
                assert_eq!(output, frames);
            }
        }
    }
}

/// Check planar PCM at every depth and channel count.
#[test]
fn round_trips_every_depth_and_channel_count() {
    for bits_per_sample in 4..=32 {
        let bound = 1i64 << (bits_per_sample - 1);
        for channels in 1..=8 {
            let properties = FrameProperties {
                sample_rate: 1_048_575,
                channels,
                bits_per_sample,
                block_size: 16,
            };
            let original: Vec<Vec<i32>> = (0..i64::from(channels))
                .map(|channel| {
                    (0..37)
                        .map(|index| match index % 5 {
                            0 => -bound as i32,
                            1 => (bound - 1) as i32,
                            _ => (index * (channel + 1) % (2 * bound) - bound) as i32,
                        })
                        .collect()
                })
                .collect();
            let input: Vec<&[i32]> = original.iter().map(Vec::as_slice).collect();
            let mut frames = vec![0xFF; 10000];
            let length = FrameEncoder::new(properties, Level::Balanced)
                .unwrap()
                .encode(&input, &mut frames)
                .unwrap();

            let mut output = vec![vec![0; 37]; usize::from(channels)];
            let mut slices: Vec<&mut [i32]> = output.iter_mut().map(Vec::as_mut_slice).collect();
            let mut decoder = FrameDecoder::new(properties).unwrap();
            assert_eq!(decoder.decode(&frames, &mut slices), Ok(length));
            assert_eq!(output, original);
        }
    }
}

/// Check the order of the interleaved bytes at every channel count.
#[test]
fn interleaves_every_channel_count() {
    for channels in 1..=8 {
        let properties = FrameProperties {
            channels,
            ..properties(16)
        };
        let original: Vec<u8> = (0..37 * 2 * usize::from(channels))
            .map(|index| (index * 37) as u8)
            .collect();
        let mut frames = vec![0; 10000];
        let length = FrameEncoder::new(properties, Level::Balanced)
            .unwrap()
            .encode_big_endian(&original, &mut frames)
            .unwrap();

        let mut decoder = FrameDecoder::new(properties).unwrap();
        let mut output = vec![0; original.len()];
        assert_eq!(decoder.decode_big_endian(&frames, &mut output), Ok(length));
        assert_eq!(output, original);

        let mut planes = vec![vec![0; 37]; usize::from(channels)];
        let mut slices: Vec<&mut [i32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        assert_eq!(decoder.decode(&frames, &mut slices), Ok(length));
        for (index, bytes) in original.as_chunks::<2>().0.iter().enumerate() {
            let plane = &planes[index % usize::from(channels)];
            assert_eq!(
                plane[index / usize::from(channels)],
                i32::from(i16::from_be_bytes(*bytes))
            );
        }
    }
}

/// Reject every incomplete prefix.
#[test]
fn rejects_a_cut_at_every_byte() {
    let original = synthetic("music", 700);
    let frames = encode(588, Level::Balanced, &original);
    for length in 0..frames.len() {
        assert_eq!(
            decode(588, &frames[..length], 700),
            Err(Error::Truncated),
            "length {length}"
        );
    }
}

/// Reject a change of any single byte.
#[test]
fn rejects_damage_at_every_byte() {
    let original = synthetic("music", 700);
    let frames = encode(588, Level::Balanced, &original);
    let mut decoder = FrameDecoder::new(properties(588)).unwrap();
    let mut output = vec![0; original.len()];
    for position in 0..frames.len() {
        for change in [0x01, 0x10, 0x80, 0xFF] {
            let mut damaged = frames.clone();
            damaged[position] ^= change;
            assert!(
                decoder.decode_big_endian(&damaged, &mut output).is_err(),
                "position {position}, change {change}"
            );
        }
    }
}

/// Reject frames that differ from the declared block size.
#[test]
fn rejects_a_wrong_block_size() {
    let frames = encode(2352, Level::Balanced, &synthetic("music", 5880));
    for block_size in [16, 1176, 2351, 2353, 4704, 65535] {
        assert_eq!(
            decode(block_size, &frames, 5880),
            Err(Error::Frame),
            "block size {block_size}"
        );
    }
}

/// Reject frames that differ from the declared sample rate, channel count, or depth.
#[test]
fn rejects_wrong_properties() {
    let frames = encode(588, Level::Balanced, &synthetic("music", 588));
    for wrong in [
        FrameProperties {
            sample_rate: 48000,
            ..properties(588)
        },
        FrameProperties {
            channels: 1,
            ..properties(588)
        },
        FrameProperties {
            channels: 3,
            ..properties(588)
        },
        FrameProperties {
            bits_per_sample: 15,
            ..properties(588)
        },
        FrameProperties {
            bits_per_sample: 24,
            ..properties(588)
        },
    ] {
        let mut output = vec![vec![0; 588]; usize::from(wrong.channels)];
        let mut slices: Vec<&mut [i32]> = output.iter_mut().map(Vec::as_mut_slice).collect();
        assert_eq!(
            FrameDecoder::new(wrong)
                .unwrap()
                .decode(&frames, &mut slices),
            Err(Error::Frame),
            "{wrong:?}"
        );
    }
}

/// Create a mono frame with one value, a frame number, and omitted properties.
fn numbered_frame(number: u64, samples: usize) -> Frame {
    let mut frame = Frame::mono(Subframe::constant(number as i64, samples), 16);
    frame.number = number;
    frame
}

/// Decode mono frames with a block size of 32 samples.
fn decode_mono(frames: &[Frame], samples: usize) -> Result<(usize, Vec<i32>), Error> {
    let input: Vec<u8> = frames.iter().flat_map(Frame::encode).collect();
    let mut output = vec![0; samples];
    let length = FrameDecoder::new(FrameProperties {
        channels: 1,
        ..properties(32)
    })
    .unwrap()
    .decode(&input, &mut [&mut output])?;
    Ok((length, output))
}

/// Accept the numbers from zero, and reject missing, repeated, and sample-based numbers.
#[test]
fn rejects_wrong_frame_numbers() {
    let frame = numbered_frame;
    let (_, output) = decode_mono(&[frame(0, 32), frame(1, 32), frame(2, 7)], 71).unwrap();
    assert_eq!(output, [vec![0; 32], vec![1; 32], vec![2; 7]].concat());

    for frames in [
        [frame(1, 32), frame(2, 32)],
        [frame(0, 32), frame(0, 32)],
        [frame(0, 32), frame(2, 32)],
        [frame(0, 32), frame(32, 32)],
    ] {
        assert_eq!(decode_mono(&frames, 64), Err(Error::Frame));
    }

    let mut variable = [frame(0, 32), frame(32, 32)];
    for frame in &mut variable {
        frame.variable = true;
    }
    assert_eq!(decode_mono(&variable, 64), Err(Error::Frame));
    assert_eq!(decode_mono(&variable[..1], 32), Err(Error::Frame));
}

/// Reject a short frame before the end and a frame that exceeds the number of samples.
#[test]
fn rejects_too_few_and_too_many_samples() {
    let original = synthetic("music", 5880);
    let frames = encode(2352, Level::Balanced, &original);

    assert_eq!(decode(2352, &frames, 5881), Err(Error::Frame));
    assert_eq!(decode(2352, &frames, 7056), Err(Error::Frame));
    assert_eq!(decode(2352, &frames, 5879), Err(Error::SampleCount));
    assert_eq!(decode(2352, &frames, 2353), Err(Error::SampleCount));
    assert_eq!(decode(2352, &frames, 1), Err(Error::SampleCount));

    let (first, output) = decode(2352, &frames, 2352).unwrap();
    assert!(first < frames.len());
    assert_eq!(output, original[..4 * 2352]);

    let (second, output) = decode(2352, &frames, 4704).unwrap();
    assert!(second > first && second < frames.len());
    assert_eq!(output, original[..4 * 4704]);

    assert_eq!(decode(2352, &frames[..second], 7056), Err(Error::Truncated));
    let followed = [&frames[..second], &[0x63; 50]].concat();
    assert_eq!(decode(2352, &followed, 7056), Err(Error::Frame));
}

/// Reject invalid properties and shapes before the decoder reads input.
#[test]
fn rejects_invalid_configurations_and_shapes() {
    for wrong in [
        FrameProperties {
            sample_rate: 0,
            ..properties(16)
        },
        FrameProperties {
            sample_rate: 1_048_576,
            ..properties(16)
        },
        FrameProperties {
            channels: 0,
            ..properties(16)
        },
        FrameProperties {
            channels: 9,
            ..properties(16)
        },
        FrameProperties {
            bits_per_sample: 3,
            ..properties(16)
        },
        FrameProperties {
            bits_per_sample: 33,
            ..properties(16)
        },
        properties(15),
    ] {
        assert!(matches!(
            FrameDecoder::new(wrong),
            Err(Error::Configuration)
        ));
        assert!(matches!(
            FrameEncoder::new(wrong, Level::Balanced),
            Err(EncoderError::Configuration)
        ));
    }

    let mut decoder = FrameDecoder::new(properties(16)).unwrap();
    for length in [0, 1, 2, 3, 63] {
        assert_eq!(
            decoder.decode_big_endian(&[0; 100], &mut vec![0; length]),
            Err(Error::OutputShape)
        );
    }
    for lengths in [&[][..], &[16], &[16, 15], &[0, 0], &[16, 16, 16]] {
        let mut channels: Vec<Vec<i32>> = lengths.iter().map(|&length| vec![0; length]).collect();
        let mut slices: Vec<&mut [i32]> = channels.iter_mut().map(Vec::as_mut_slice).collect();
        assert_eq!(
            decoder.decode(&[0; 100], &mut slices),
            Err(Error::OutputShape)
        );
    }

    let silence = [0; 16];
    let mut output = [0; 1000];
    let mut encoder = FrameEncoder::new(properties(16), Level::Balanced).unwrap();
    for (input, error) in [
        (&[][..], EncoderError::EmptyStream),
        (&[0; 3], EncoderError::InputShape),
        (&[0; 66], EncoderError::InputShape),
    ] {
        assert_eq!(encoder.encode_big_endian(input, &mut output), Err(error));
    }
    for (channels, error) in [
        (&[][..], EncoderError::InputShape),
        (&[&silence[..]], EncoderError::InputShape),
        (&[&silence[..], &silence[..15]], EncoderError::InputShape),
        (&[&silence[..0], &silence[..0]], EncoderError::EmptyStream),
        (&[&[0][..], &[32768]], EncoderError::SampleRange),
        (&[&[-32769][..], &[0]], EncoderError::SampleRange),
    ] {
        assert_eq!(encoder.encode(channels, &mut output), Err(error));
    }

    let deep = FrameProperties {
        bits_per_sample: 24,
        ..properties(16)
    };
    assert_eq!(
        FrameDecoder::new(deep)
            .unwrap()
            .decode_big_endian(&[0; 100], &mut [0; 64]),
        Err(Error::Configuration)
    );
    assert_eq!(
        FrameEncoder::new(deep, Level::Balanced)
            .unwrap()
            .encode_big_endian(&[0; 64], &mut output),
        Err(EncoderError::Configuration)
    );
}

/// Compare one encoder with new encoders for each stream, also after errors.
#[test]
fn reused_encoder_matches_new_encoders() {
    for level in LEVELS {
        let mut encoder = FrameEncoder::new(properties(2352), level).unwrap();
        for signal in SIGNALS {
            for samples in [4704, 1000, 5880, 1] {
                let original = synthetic(signal, samples);
                let expected = encode(2352, level, &original);

                let mut output = vec![0; expected.len()];
                for short in [0, 1, expected.len() / 2, expected.len() - 1] {
                    assert_eq!(
                        encoder.encode_big_endian(&original, &mut output[..short]),
                        Err(EncoderError::OutputTooSmall)
                    );
                }
                assert_eq!(
                    encoder.encode_big_endian(&original, &mut output),
                    Ok(expected.len())
                );
                assert_eq!(output, expected);
            }
        }
    }
}

/// Decode each stream after a failure at another place.
#[test]
fn decoder_is_usable_after_every_error() {
    let original = synthetic("music", 700);
    let frames = encode(588, Level::Balanced, &original);
    let mut decoder = FrameDecoder::new(properties(588)).unwrap();
    let mut output = vec![0; original.len()];
    for position in 0..frames.len() {
        assert!(
            decoder
                .decode_big_endian(&frames[..position], &mut output)
                .is_err()
        );
        output.fill(0);
        assert_eq!(
            decoder.decode_big_endian(&frames, &mut output),
            Ok(frames.len())
        );
        assert_eq!(output, original);
    }
}

/// Damage frames, repair their CRC, and compare a reused decoder with new decoders.
#[test]
fn random_damage_never_panics() {
    let mut state = 0x2BAD_CAFE;
    let mut decoder = FrameDecoder::new(properties(588)).unwrap();
    for signal in SIGNALS {
        let original = synthetic(signal, 588);
        let frames = encode(588, Level::Slow, &original);
        for round in 0..1500 {
            let mut damaged = frames.clone();
            for _ in 0..1 + random(&mut state) % 4 {
                let position = random(&mut state) as usize % damaged.len();
                damaged[position] ^= random(&mut state) as u8;
            }
            match round % 3 {
                0 => {
                    let end = damaged.len() - 2;
                    let footer = checksum(&damaged[..end], 16, 0x8005).to_be_bytes();
                    damaged[end..].copy_from_slice(&footer);
                }
                1 => {
                    let start = random(&mut state) as usize % damaged.len();
                    damaged[start..].fill(0);
                }
                _ => damaged.truncate(random(&mut state) as usize % damaged.len()),
            }

            let mut output = vec![0xAA; original.len()];
            let result = decoder
                .decode_big_endian(&damaged, &mut output)
                .map(|length| (length, output));
            assert_eq!(result, decode(588, &damaged, 588));
            if let Ok((length, _)) = result {
                assert!(length <= damaged.len());
            }
        }
    }
}
