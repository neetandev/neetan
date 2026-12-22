//! Check encoder streams through the public decoder API.

use flac::{
    Comment, DecodeEvent, EncodeEvent, EncoderConfig, EncoderError, FinishedStream, FlacDecoder,
    FlacEncoder, Level, Md5Status,
};

/// Encode with arbitrary input chunks and replace STREAMINFO when requested.
fn encode(
    config: EncoderConfig,
    samples: &[Vec<i32>],
    chunk: usize,
    patch: bool,
) -> (Vec<u8>, FinishedStream) {
    let mut encoder = FlacEncoder::new(config).unwrap();
    let mut bytes = Vec::new();
    let mut start = 0;

    while start < samples[0].len() {
        let end = (start + chunk).min(samples[0].len());
        let channels: Vec<_> = samples.iter().map(|channel| &channel[start..end]).collect();
        let step = encoder.encode(&channels).unwrap();
        start += step.consumed;
        if let EncodeEvent::Output(output) = step.event {
            bytes.extend_from_slice(output);
        }
    }

    let finished = loop {
        match encoder.finish().unwrap() {
            EncodeEvent::Output(output) => bytes.extend_from_slice(output),
            EncodeEvent::End(finished) => break finished,
            EncodeEvent::NeedInput => panic!("finish requested PCM"),
        }
    };
    assert!(
        matches!(encoder.finish().unwrap(), EncodeEvent::End(repeated) if repeated == finished)
    );
    assert!(matches!(
        encoder.encode(&[]),
        Err(EncoderError::InvalidState)
    ));

    if patch {
        bytes[8..42].copy_from_slice(&finished.streaminfo_payload);
    }

    (bytes, finished)
}

/// Decode a complete stream and return its planar PCM.
fn decode(bytes: &[u8], verified: bool) -> Vec<Vec<i32>> {
    let mut decoder = FlacDecoder::new();
    let mut remaining = bytes;
    let mut samples = Vec::<Vec<i32>>::new();

    loop {
        let step = decoder.decode(remaining, true).unwrap();
        remaining = &remaining[step.consumed..];

        match step.event {
            DecodeEvent::Frame(frame) => {
                samples.resize_with(usize::from(frame.information.channels), Vec::new);
                for (index, channel) in samples.iter_mut().enumerate() {
                    channel.extend_from_slice(frame.channel(index).unwrap());
                }
            }
            DecodeEvent::End(integrity) => {
                assert_eq!(
                    integrity.md5,
                    if verified {
                        Md5Status::Verified
                    } else {
                        Md5Status::Unavailable
                    }
                );

                assert!(remaining.is_empty());

                return samples;
            }
            DecodeEvent::Metadata(_) => {}
            DecodeEvent::NeedInput => panic!("decoder requested bytes after EOF"),
        }
    }
}

/// Check all supported depths and channel counts with signed extrema.
#[test]
fn round_trips_every_depth_and_channel_count() {
    for depth in 4..=32 {
        let bound = 1i64 << (depth - 1);

        for channels in 1..=8 {
            let samples: Vec<_> = (0..channels)
                .map(|channel| {
                    vec![
                        -bound as i32,
                        (bound - 1) as i32,
                        -1,
                        0,
                        1,
                        i32::from(channel) - 4,
                        0,
                    ]
                })
                .collect();

            let mut config = EncoderConfig::new(1_048_575, channels, depth);

            config.block_size = 16;

            for level in [Level::Balanced, Level::Slow] {
                config.level = level;
                let (bytes, finished) = encode(config, &samples, 3, true);

                assert_eq!(decode(&bytes, true), samples);
                assert_eq!(finished.information.min_block_size, 16);
                assert_eq!(finished.information.max_block_size, 16);
            }
        }
    }
}

/// Check fixed and explicit header fields with legal short final frames.
#[test]
fn round_trips_rates_and_block_boundaries() {
    for rate in [
        1, 8000, 12345, 44100, 48000, 96000, 192000, 250000, 655350, 1_048_575,
    ] {
        for block in [16, 192, 256, 576, 4096, 65535] {
            for length in [1, 15, usize::from(block), usize::from(block) + 1] {
                let samples = vec![vec![-12; length]];
                let mut config = EncoderConfig::new(rate, 1, 16);
                config.block_size = block;
                config.total_samples = Some(length as u64);
                let (bytes, finished) = encode(config, &samples, 997, true);

                assert_eq!(decode(&bytes, true), samples);
                assert_eq!(finished.frames, (length as u64).div_ceil(u64::from(block)));
                assert_eq!(finished.audio_bytes, bytes.len() as u64 - 42);
            }
        }
    }
}

/// Generate deterministic periodic, impulsive, and changing stereo signals.
fn signals(length: usize, pattern: usize) -> Vec<Vec<i32>> {
    let mut state = 0x1234_5678u32;
    let left: Vec<i32> = (0..length)
        .map(|index| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;

            match pattern {
                0 => 0,
                1 => 320,
                2 => index as i32 % 2000 - 1000,
                3 => {
                    if index.is_multiple_of(53) {
                        32000
                    } else {
                        0
                    }
                }
                4 => [1000, -2000, 3000, -4000, 5000, -6000, 7000][index % 7],
                5 => state as i16 as i32,
                _ => (index as f64 * 0.037)
                    .sin()
                    .mul_add(10000.0, (index as f64 * 0.11).sin() * 8000.0)
                    as i32,
            }
        })
        .collect();

    let right = left
        .iter()
        .enumerate()
        .map(|(index, &sample)| {
            if index < length / 2 {
                sample / 2 + 3
            } else {
                -sample / 2 - 1
            }
        })
        .collect();

    vec![left, right]
}

/// Check candidate containment and chunk-independent output on varied PCM.
#[test]
fn slow_never_grows_and_chunk_boundaries_do_not_change_output() {
    for pattern in 0..7 {
        let samples = signals(1051, pattern);
        let mut config = EncoderConfig::new(48000, 2, 16);
        config.block_size = 256;

        let (balanced, _) = encode(config, &samples, 4096, true);
        assert_eq!(decode(&balanced, true), samples);
        assert_eq!(balanced, encode(config, &samples, 1, true).0);

        config.level = Level::Slow;
        let (slow, _) = encode(config, &samples, 4096, true);
        assert_eq!(decode(&slow, true), samples);
        assert!(
            slow.len() <= balanced.len(),
            "pattern {pattern}: {} > {}",
            slow.len(),
            balanced.len()
        );
        assert_eq!(slow, encode(config, &samples, 17, true).0);
    }
}

/// Check unpatched metadata and the required input/output handoff.
#[test]
fn drains_metadata_before_accepting_pcm() {
    let mut encoder = FlacEncoder::new(EncoderConfig::new(44100, 1, 16)).unwrap();
    let samples = [3; 10];

    let step = encoder.encode(&[&samples]).unwrap();
    assert_eq!(step.consumed, 0);
    assert!(matches!(step.event, EncodeEvent::Output(bytes) if bytes.len() == 42));

    let step = encoder.encode(&[&samples]).unwrap();
    assert_eq!(step.consumed, 10);
    assert!(matches!(step.event, EncodeEvent::NeedInput));

    let samples = vec![vec![3; 10]];
    let (bytes, _) = encode(EncoderConfig::new(44100, 1, 16), &samples, 2, false);
    assert_eq!(decode(&bytes, false), samples);
}

/// Check comment encoding and metadata order without automatic fields.
#[test]
fn preserves_comments_and_rejects_invalid_metadata() {
    let config = EncoderConfig::new(48000, 1, 16);
    let fields = [
        Comment {
            name: "TITLE",
            value: "one=two",
        },
        Comment {
            name: "TITLE",
            value: "three",
        },
    ];

    let mut encoder = FlacEncoder::with_comments(config, "test", &fields).unwrap();
    let step = encoder.encode(&[]).unwrap();
    let EncodeEvent::Output(bytes) = step.event else {
        panic!()
    };

    assert_eq!(bytes[4], 0);
    assert_eq!(bytes[42], 0x84);

    let mut decoder = FlacDecoder::new();
    let first = decoder.decode(bytes, false).unwrap();
    let consumed = first.consumed;
    let second = decoder.decode(&bytes[consumed..], false).unwrap();
    let DecodeEvent::Metadata(flac::Metadata::VorbisComment(comments)) = second.event else {
        panic!()
    };

    assert_eq!(comments.vendor, "test");
    assert_eq!(comments.fields().collect::<Vec<_>>(), fields);

    for name in ["", "A=B", "\n", "~", "\u{FC}"] {
        assert!(matches!(
            FlacEncoder::with_comments(
                config,
                "test",
                &[Comment {
                    name,
                    value: "valid"
                }]
            ),
            Err(EncoderError::Metadata)
        ));
    }
}

/// Check all fatal input errors and repeated stream operations.
#[test]
fn rejects_configuration_shape_samples_and_state_errors() {
    for config in [
        EncoderConfig::new(0, 1, 16),
        EncoderConfig::new(1_048_576, 1, 16),
        EncoderConfig::new(48000, 0, 16),
        EncoderConfig::new(48000, 9, 16),
        EncoderConfig::new(48000, 1, 3),
        EncoderConfig::new(48000, 1, 33),
    ] {
        assert!(matches!(
            FlacEncoder::new(config),
            Err(EncoderError::Configuration)
        ));
    }

    let mut config = EncoderConfig::new(48000, 2, 4);
    config.block_size = 15;
    assert!(matches!(
        FlacEncoder::new(config),
        Err(EncoderError::Configuration)
    ));

    config.block_size = 16;
    for input in [
        vec![],
        vec![&[0][..]],
        vec![&[0][..], &[][..]],
        vec![&[8][..], &[0][..]],
    ] {
        let mut encoder = FlacEncoder::new(config).unwrap();
        encoder.encode(&[]).unwrap();
        assert!(encoder.encode(&input).is_err());
        assert!(matches!(encoder.finish(), Err(EncoderError::InvalidState)));
        assert!(matches!(
            encoder.encode(&[&[0], &[0]]),
            Err(EncoderError::InvalidState)
        ));
    }

    let mut encoder = FlacEncoder::new(config).unwrap();
    assert!(matches!(encoder.finish().unwrap(), EncodeEvent::Output(_)));
    assert!(matches!(encoder.finish(), Err(EncoderError::EmptyStream)));

    for total in [0, 1 << 36, (1u64 << 31) * 16 + 1] {
        config.total_samples = Some(total);
        assert!(matches!(
            FlacEncoder::new(config),
            Err(EncoderError::StreamLength)
        ));
    }

    config.total_samples = Some(2);

    let mut encoder = FlacEncoder::new(config).unwrap();
    encoder.encode(&[]).unwrap();
    encoder.encode(&[&[1], &[1]]).unwrap();
    assert!(matches!(encoder.finish(), Err(EncoderError::SampleCount)));

    let mut encoder = FlacEncoder::new(config).unwrap();
    encoder.encode(&[]).unwrap();
    assert!(matches!(
        encoder.encode(&[&[1; 3], &[1; 3]]),
        Err(EncoderError::SampleCount)
    ));
}

/// Preserve PCM and the level size relationship across changing stereo correlations.
#[test]
fn stereo_pruning_preserves_pcm_and_level_order() {
    for depth in [4, 16, 24, 32] {
        let bound = 1i64 << (depth - 1);
        let mut channels = vec![Vec::new(), Vec::new()];
        for index in 0..(257 * 6 + 17) {
            let left = (index as i64 * 7919 % (2 * bound - 1)) - bound + 1;
            let right = match index / 257 % 6 {
                0 => left,
                1 => -left,
                2 => 0,
                3 => (index as i64 * 15427 % (2 * bound - 1)) - bound + 1,
                4 => left / 2,
                _ => {
                    if index % 2 == 0 {
                        -bound
                    } else {
                        bound - 1
                    }
                }
            };
            channels[0].push(left as i32);
            channels[1].push(right as i32);
        }
        let mut config = EncoderConfig::new(48000, 2, depth);
        config.block_size = 257;
        let (balanced, _) = encode(config, &channels, 31, true);
        config.level = Level::Slow;
        let (slow, _) = encode(config, &channels, 71, true);
        assert_eq!(decode(&balanced, true), channels);
        assert_eq!(decode(&slow, true), channels);
        assert!(slow.len() <= balanced.len());
        let (whole, _) = encode(config, &channels, channels[0].len(), true);
        assert_eq!(whole, slow);
    }
}
