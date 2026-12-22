//! Test RFC 9639 audio encodings through the public streaming API.

mod common;

use common::{
    Coding, Frame, Parameter, Residual, Stream, Subframe, decode, decode_chunks, roundtrip,
};
use flac::{DecodeEvent, DecoderLimits, Error, FlacDecoder, Md5Status};

/// Check all sample depths and channel counts with signed extrema.
#[test]
fn decodes_all_depths_and_independent_channels() {
    for depth in 4..=32 {
        let bound = 1i64 << (depth - 1);
        let samples = vec![-bound, bound - 1, -1, 0, 1, -bound + 1, bound - 2];

        for channels in 1..=8 {
            let mut frame = Frame::mono(Subframe::verbatim(samples.clone()), depth);
            frame.subframes = vec![frame.subframes[0].clone(); channels];
            frame.assignment = channels as u8 - 1;

            let expected: Vec<_> = samples.iter().map(|sample| *sample as i32).collect();
            assert_eq!(roundtrip(&frame), vec![expected; channels]);
        }
    }
}

/// Check wide stereo arithmetic and odd negative side values.
#[test]
fn restores_every_stereo_assignment_at_every_depth() {
    for depth in 4..=32 {
        let bound = 1i64 << (depth - 1);
        let left = [-bound, bound - 1, -1, 0, 1, -bound + 1, bound - 2];
        let right = [bound - 1, -bound, 0, -1, -2, -bound, bound - 1];

        for assignment in 8..=10 {
            let (first, second): (Vec<_>, Vec<_>) = left
                .iter()
                .zip(right)
                .map(|(&left, right)| match assignment {
                    8 => (left, left - right),
                    9 => (left - right, right),
                    _ => ((left + right) >> 1, left - right),
                })
                .unzip();

            let mut frame = Frame::mono(Subframe::verbatim(first), depth);
            frame.subframes.push(Subframe::verbatim(second));
            frame.assignment = assignment;

            assert_eq!(
                roundtrip(&frame),
                vec![
                    left.iter().map(|sample| *sample as i32).collect::<Vec<_>>(),
                    right
                        .iter()
                        .map(|sample| *sample as i32)
                        .collect::<Vec<_>>(),
                ]
            );
        }
    }
}

/// Check all permitted wasted-bit counts and restore bits before stereo mixing.
#[test]
fn restores_wasted_bits() {
    for depth in 4..=32 {
        for wasted in 1..depth {
            let samples = vec![-(1i64 << wasted), 0, -(1i64 << wasted), 0];
            let mut subframe = Subframe::verbatim(samples.clone());
            subframe.wasted = wasted;
            let frame = Frame::mono(subframe, depth);

            assert_eq!(
                roundtrip(&frame)[0],
                samples
                    .iter()
                    .map(|sample| *sample as i32)
                    .collect::<Vec<_>>()
            );
        }
    }

    let mut frame = Frame::mono(Subframe::constant(12, 16), 16);
    frame.assignment = 10;
    frame.subframes[0].wasted = 2;
    frame.subframes.push(Subframe {
        samples: vec![8; 16],
        wasted: 3,
        coding: Coding::Constant,
    });

    assert_eq!(roundtrip(&frame), vec![vec![16; 16], vec![8; 16]]);
}

/// Check fixed predictors and both residual methods across their parameter ranges.
#[test]
fn decodes_fixed_predictors_and_all_rice_parameters() {
    for order in 0..=4 {
        for method in 0..=1 {
            for parameter in 0..if method == 0 { 15 } else { 31 } {
                let samples: Vec<_> = (0..64).map(|index| (index * 7 % 15) - 7).collect();
                let subframe = Subframe {
                    samples: samples.clone(),
                    wasted: 0,
                    coding: Coding::Fixed(
                        order,
                        Residual {
                            method,
                            partition_order: 2,
                            parameters: vec![Parameter::Rice(parameter)],
                        },
                    ),
                };

                assert_eq!(
                    roundtrip(&Frame::mono(subframe, 16))[0],
                    samples
                        .iter()
                        .map(|sample| *sample as i32)
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}

/// Check all LPC orders, coefficient precisions, and permitted shifts.
#[test]
fn decodes_all_lpc_orders_precisions_and_shifts() {
    for order in 1..=32 {
        for precision in 1..=15 {
            for shift in 0..=15 {
                let samples: Vec<_> = (0..65).map(|index| (index * 11 % 31) - 15).collect();
                let coefficients: Vec<_> = (0..order)
                    .map(|index| {
                        if index % 2 == 0 {
                            -(1i64 << (precision - 1))
                        } else {
                            (1i64 << (precision - 1)) - 1
                        }
                    })
                    .collect();

                let subframe = Subframe {
                    samples: samples.clone(),
                    wasted: 0,
                    coding: Coding::Lpc {
                        coefficients,
                        precision,
                        shift,
                        residual: Residual {
                            method: 1,
                            partition_order: 0,
                            parameters: vec![Parameter::Rice(20)],
                        },
                    },
                };

                assert_eq!(
                    roundtrip(&Frame::mono(subframe, 32))[0],
                    samples
                        .iter()
                        .map(|sample| *sample as i32)
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}

/// Check zero-width escapes, signed escapes, and the highest partition order.
#[test]
fn decodes_escaped_partitions_and_partition_boundaries() {
    for method in 0..=1 {
        for width in 0..=31 {
            let bound = if width == 0 { 0 } else { 1i64 << (width - 1) };
            let samples: Vec<_> = (0..16)
                .map(|index| {
                    if index % 2 == 0 {
                        -bound
                    } else {
                        (bound - 1).max(0)
                    }
                })
                .collect();
            let subframe = Subframe {
                samples: samples.clone(),
                wasted: 0,
                coding: Coding::Fixed(
                    0,
                    Residual {
                        method,
                        partition_order: 4,
                        parameters: vec![Parameter::Escape(width)],
                    },
                ),
            };

            assert_eq!(
                roundtrip(&Frame::mono(subframe, 32))[0],
                samples
                    .iter()
                    .map(|sample| *sample as i32)
                    .collect::<Vec<_>>()
            );
        }
    }

    for partition_order in 0..=15 {
        let subframe = Subframe {
            samples: vec![0; 32768],
            wasted: 0,
            coding: Coding::Fixed(
                0,
                Residual {
                    method: 0,
                    partition_order,
                    parameters: vec![Parameter::Escape(0)],
                },
            ),
        };

        assert_eq!(roundtrip(&Frame::mono(subframe, 4))[0], vec![0; 32768]);
    }
}

/// Check all block codes and the maximum decoded frame allocation.
#[test]
fn decodes_block_size_encodings_and_boundaries() {
    for block_code in 1..=15 {
        let count = match block_code {
            1 => 192,
            2..=5 => 576 << (block_code - 2),
            6 => 256,
            7 => 65535,
            _ => 256 << (block_code - 8),
        };
        let mut frame = Frame::mono(Subframe::constant(-3, count), 4);
        frame.block_code = block_code;

        assert_eq!(roundtrip(&frame)[0], vec![-3; count]);
    }

    let mut frame = Frame::mono(Subframe::constant(i64::from(i32::MIN), 65535), 32);
    frame.assignment = 7;
    frame.subframes = vec![frame.subframes[0].clone(); 8];
    assert_eq!(roundtrip(&frame), vec![vec![i32::MIN; 65535]; 8]);
}

/// Check each rate encoding and the complete STREAMINFO rate range.
#[test]
fn decodes_rate_encodings_and_extreme_rates() {
    for (code, value, expected) in [
        (0, 0, 48000),
        (1, 0, 88200),
        (2, 0, 176400),
        (3, 0, 192000),
        (4, 0, 8000),
        (5, 0, 16000),
        (6, 0, 22050),
        (7, 0, 24000),
        (8, 0, 32000),
        (9, 0, 44100),
        (10, 0, 48000),
        (11, 0, 96000),
        (12, 255, 255000),
        (13, 1, 1),
        (13, 65535, 65535),
        (14, 65535, 655350),
    ] {
        let mut frame = Frame::mono(Subframe::constant(0, 16), 16);
        frame.rate_code = code;
        frame.rate_value = value;
        let bytes = Stream::for_frame(&frame).encode(&[frame.encode()]);

        assert_eq!(decode(&bytes).unwrap().frames[0].0.sample_rate, expected);
    }

    for rate in [0, 1, 65536, 655351, 1_048_575] {
        let frame = Frame::mono(Subframe::constant(0, 16), 16);
        let mut stream = Stream::for_frame(&frame);
        stream.rate = rate;
        let bytes = stream.encode(&[frame.encode()]);

        assert_eq!(decode(&bytes).unwrap().frames[0].0.sample_rate, rate);
    }
}

/// Check explicit bit-depth codes against the frame output properties.
#[test]
fn decodes_explicit_bit_depths() {
    for (code, depth) in [(1, 8), (2, 12), (4, 16), (5, 20), (6, 24), (7, 32)] {
        let mut frame = Frame::mono(Subframe::constant(-1, 16), depth);
        frame.depth_code = code;
        let mut stream = Stream::for_frame(&frame);
        stream.depth = 4;
        let result = decode(&stream.encode(&[frame.encode()])).unwrap();

        assert_eq!(result.frames[0].0.bits_per_sample, depth);
        assert_eq!(result.frames[0].1, vec![vec![-1; 16]]);
    }
}

/// Check varying frame sizes, properties, and sample positions.
#[test]
fn decodes_variable_blocks_and_property_changes() {
    let mut first = Frame::mono(Subframe::constant(7, 33), 16);
    first.variable = true;

    let mut second = Frame::mono(Subframe::constant(-1, 48), 32);
    second.variable = true;
    second.number = 33;
    second.assignment = 1;
    second.subframes.push(Subframe::constant(1, 48));
    second.depth_code = 7;
    second.rate_code = 3;

    let mut last = Frame::mono(Subframe::constant(-2, 3), 16);
    last.variable = true;
    last.number = 81;

    let mut stream = Stream::for_frame(&first);
    stream.minimum = 16;
    stream.maximum = 48;
    stream.total = 84;
    let result = decode(&stream.encode(&[first.encode(), second.encode(), last.encode()])).unwrap();

    assert_eq!(
        result
            .frames
            .iter()
            .map(|frame| frame.0.sample_number)
            .collect::<Vec<_>>(),
        [0, 33, 81]
    );
    assert_eq!(result.frames[1].0.channels, 2);
    assert_eq!(result.frames[1].0.sample_rate, 192000);
    assert_eq!(result.integrity.samples, 84);
}

/// Check every small-fixture split and one-byte feeds through residual codes.
#[test]
fn arbitrary_chunks_produce_identical_events_and_pcm() {
    let samples: Vec<_> = (0..67).map(|index| index * 19 % 251 - 125).collect();
    let frame = Frame::mono(
        Subframe {
            samples,
            wasted: 0,
            coding: Coding::Lpc {
                coefficients: vec![3, -3, 1],
                precision: 3,
                shift: 0,
                residual: Residual::default(),
            },
        },
        16,
    );
    let bytes = Stream::for_frame(&frame).encode(&[frame.encode()]);
    let expected = decode(&bytes).unwrap();

    for split in 0..bytes.len() {
        assert_eq!(
            decode_chunks(&bytes, &[split]).unwrap(),
            expected,
            "split {split}"
        );
    }

    assert_eq!(
        decode_chunks(&bytes, &(0..bytes.len()).collect::<Vec<_>>()).unwrap(),
        expected
    );

    let mut boundaries = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        boundaries.push(offset);
        offset += 1 + (offset * 17 % 37);
    }
    assert_eq!(decode_chunks(&bytes, &boundaries).unwrap(), expected);
}

/// Check EOF after a complete frame and terminal decoder behavior.
#[test]
fn explicit_eof_checks_integrity_and_terminal_state() {
    let frame = Frame::mono(Subframe::constant(0, 16), 16);
    let bytes = Stream::for_frame(&frame).encode(&[frame.encode()]);
    let mut decoder = FlacDecoder::new();
    let mut offset = 0;

    loop {
        let step = decoder.decode(&bytes[offset..], false).unwrap();
        offset += step.consumed;
        if matches!(step.event, DecodeEvent::NeedInput) {
            break;
        }
    }

    let DecodeEvent::End(integrity) = decoder.decode(&[], true).unwrap().event else {
        panic!("expected EOF");
    };
    assert_eq!(integrity.samples, 16);
    assert_eq!(integrity.md5, Md5Status::Unavailable);
    assert!(matches!(
        decoder.decode(&[], true).unwrap().event,
        DecodeEvent::End(_)
    ));
    assert_eq!(decoder.decode(&[0], true).unwrap_err(), Error::InvalidState);
}

/// Check configured limits before metadata allocation or excess frame input.
#[test]
fn resource_limits_return_distinct_errors() {
    let frame = Frame::mono(Subframe::constant(0, 16), 16);
    let bytes = Stream::for_frame(&frame).encode(&[frame.encode()]);
    let mut decoder = FlacDecoder::with_limits(DecoderLimits {
        max_metadata_bytes: 33,
        max_frame_bytes: None,
    });
    assert_eq!(
        decoder.decode(&bytes, true).unwrap_err(),
        Error::ResourceLimit
    );
    assert_eq!(
        decoder.decode(&bytes, true).unwrap_err(),
        Error::InvalidState
    );

    let mut decoder = FlacDecoder::with_limits(DecoderLimits {
        max_metadata_bytes: 34,
        max_frame_bytes: Some(8),
    });
    let step = decoder.decode(&bytes, true).unwrap();
    let consumed = step.consumed;
    assert_eq!(
        decoder.decode(&bytes[consumed..], true).unwrap_err(),
        Error::ResourceLimit
    );
}

/// Check LPC arithmetic on a 33-bit side channel.
#[test]
fn reconstructs_wide_lpc_predictions_before_stereo_mixing() {
    let side = Subframe {
        samples: vec![u32::MAX.into(); 65],
        wasted: 0,
        coding: Coding::Lpc {
            coefficients: vec![1024; 32],
            precision: 12,
            shift: 15,
            residual: Residual::default(),
        },
    };

    for assignment in 8..=10 {
        let mut frame = Frame::mono(Subframe::constant(i32::MAX.into(), 65), 32);
        frame.assignment = assignment;
        frame.subframes = match assignment {
            8 => vec![Subframe::constant(i32::MAX.into(), 65), side.clone()],
            9 => vec![side.clone(), Subframe::constant(i32::MIN.into(), 65)],
            _ => vec![Subframe::constant(-1, 65), side.clone()],
        };

        assert_eq!(
            roundtrip(&frame),
            vec![vec![i32::MAX; 65], vec![i32::MIN; 65]]
        );
    }
}
