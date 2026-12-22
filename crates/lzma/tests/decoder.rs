//! Reference, streaming, and invalid-input tests.
#![forbid(unsafe_code)]

mod common;
use common::{fixtures, stress_data};
use lzma::{DecodeStatus, EndMarker, ErrorKind, LzmaDecoder, LzmaEncoder, StreamEnd};

/// Check the decoder against all stored test vectors.
#[test]
fn reference_vectors() {
    for fixture in fixtures() {
        let mut decoder = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker).unwrap();
        let mut output = vec![0; fixture.original.len()];
        let progress = decoder
            .decode(&fixture.compressed, &mut output, true)
            .unwrap_or_else(|error| panic!("{}: {error:?}", fixture.name));
        assert_eq!(progress.status, DecodeStatus::Finished, "{}", fixture.name);
        assert_eq!(
            progress.input_consumed,
            fixture.compressed.len(),
            "{}",
            fixture.name
        );
        assert_eq!(progress.output_written, output.len());
        assert_eq!(output, fixture.original, "{}", fixture.name);
    }
}

/// Decode a stream with a chosen first input boundary and chunk sizes.
fn decode_chunks(
    compressed: &[u8],
    dictionary: u32,
    first: usize,
    input_chunk: usize,
    output_chunk: usize,
) -> Vec<u8> {
    let mut decoder = LzmaDecoder::new(dictionary, StreamEnd::Marker).unwrap();
    let mut input_position = 0;
    let mut input_end = first.min(compressed.len());
    let mut result = Vec::new();
    for _ in 0..compressed.len() * 1000 + 1000 {
        let mut output = vec![0; output_chunk];
        let progress = decoder
            .decode(
                &compressed[input_position..input_end],
                &mut output,
                input_end == compressed.len(),
            )
            .unwrap();
        input_position += progress.input_consumed;
        result.extend_from_slice(&output[..progress.output_written]);
        match progress.status {
            DecodeStatus::Finished => {
                assert_eq!(input_position, compressed.len());
                return result;
            }
            DecodeStatus::NeedsInput => {
                assert_eq!(input_position, input_end);
                assert!(input_end < compressed.len());
                input_end = (input_end + input_chunk).min(compressed.len());
            }
            DecodeStatus::NeedsOutput => assert!(progress.output_written > 0),
        }
    }
    panic!("decoder did not finish");
}

/// Check every split of short fixtures and small chunks of larger fixtures.
#[test]
fn streaming_boundaries() {
    for fixture in fixtures() {
        if fixture.compressed.len() < 50 {
            for split in 0..=fixture.compressed.len() {
                assert_eq!(
                    decode_chunks(&fixture.compressed, fixture.dictionary, split, 7, 3),
                    fixture.original,
                    "{} split {split}",
                    fixture.name
                );
            }
        }
        for (input_chunk, output_chunk) in [(1, 1), (7, 19), (31, 273)] {
            assert_eq!(
                decode_chunks(
                    &fixture.compressed,
                    fixture.dictionary,
                    input_chunk,
                    input_chunk,
                    output_chunk
                ),
                fixture.original,
                "{}",
                fixture.name
            );
        }
    }
}

/// Reject every incomplete prefix of small reference streams.
#[test]
fn truncation_and_reset() {
    let mut decoder = LzmaDecoder::new(4096, StreamEnd::Marker).unwrap();
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.original.len() <= 274)
    {
        for length in 0..fixture.compressed.len() {
            decoder.reset(StreamEnd::Marker);
            let mut output = vec![0; fixture.original.len() + 1];
            let error = decoder
                .decode(&fixture.compressed[..length], &mut output, true)
                .unwrap_err();
            assert!(
                matches!(
                    error.kind,
                    ErrorKind::TruncatedInput | ErrorKind::InvalidData
                ),
                "{} {length}",
                fixture.name
            );
            assert_eq!(
                decoder.decode(&[], &mut [], false).unwrap_err().kind,
                ErrorKind::InvalidState
            );
        }
        decoder.reset(StreamEnd::Marker);
        let mut output = vec![0; fixture.original.len()];
        assert_eq!(
            decoder
                .decode(&fixture.compressed, &mut output, true)
                .unwrap()
                .status,
            DecodeStatus::Finished
        );
    }
}

/// Preserve bytes after the marker and support empty output calls.
#[test]
fn empty_output_and_trailing_input() {
    for fixture in fixtures() {
        let mut decoder = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker).unwrap();
        assert_eq!(
            decoder.decode(&[], &mut [], false).unwrap().status,
            DecodeStatus::NeedsInput
        );
        let mut compressed = fixture.compressed.clone();
        compressed.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let initial = decoder.decode(&compressed, &mut [], true).unwrap();
        let mut output = vec![0; fixture.original.len()];
        let progress = decoder
            .decode(&compressed[initial.input_consumed..], &mut output, true)
            .unwrap();
        assert_eq!(progress.status, DecodeStatus::Finished);
        assert_eq!(
            initial.input_consumed + progress.input_consumed,
            fixture.compressed.len()
        );
        assert_eq!(output, fixture.original);
        let finished = decoder.decode(&[1, 2], &mut [], true).unwrap();
        assert_eq!(finished.input_consumed, 0);
        assert_eq!(finished.status, DecodeStatus::Finished);
    }
}

/// Bound mutated-stream processing and check error byte counts.
#[test]
fn mutations_do_not_panic() {
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.compressed.len() < 100)
    {
        for position in 0..fixture.compressed.len() {
            for mask in [1, 0x80, 0xFF] {
                let mut compressed = fixture.compressed.clone();
                compressed[position] ^= mask;
                let mut decoder = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker).unwrap();
                let mut output = vec![0; fixture.original.len() + 1024];
                match decoder.decode(&compressed, &mut output, true) {
                    Ok(progress) => {
                        assert!(progress.input_consumed <= compressed.len());
                        assert!(progress.output_written <= output.len());
                    }
                    Err(error) => {
                        assert!(error.input_consumed <= compressed.len());
                        assert!(error.output_written <= output.len());
                    }
                }
            }
        }
    }
}

/// Decode generated streams with varied input and chunk sizes.
#[test]
fn generated_encoder_streams() {
    for seed in 1..=32 {
        let original = stress_data(
            seed,
            8000 + seed as usize * 113,
            if seed % 2 == 0 { 15 } else { 255 },
        );
        let mut encoder = LzmaEncoder::new(4096, EndMarker::Written).unwrap();
        let mut compressed = vec![0; original.len() * 2 + 1024];
        let length = encoder.encode(&original, &mut compressed).unwrap();
        compressed.truncate(length);
        assert_eq!(
            decode_chunks(
                &compressed,
                4096,
                0,
                seed as usize % 23 + 1,
                seed as usize % 31 + 1
            ),
            original
        );
    }
}

/// Change input and output boundaries with a deterministic random schedule.
#[test]
fn random_streaming_schedule() {
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.original.len() > 273)
    {
        let mut decoder = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker).unwrap();
        let mut state = 79_u32;
        let mut input_position = 0;
        let mut input_end = 0;
        let mut output = Vec::new();
        loop {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let capacity = (state as usize >> 8) % 97;
            let mut buffer = vec![0; capacity];
            let progress = decoder
                .decode(
                    &fixture.compressed[input_position..input_end],
                    &mut buffer,
                    input_end == fixture.compressed.len(),
                )
                .unwrap();
            input_position += progress.input_consumed;
            output.extend_from_slice(&buffer[..progress.output_written]);
            match progress.status {
                DecodeStatus::Finished => break,
                DecodeStatus::NeedsInput => {
                    assert_eq!(input_position, input_end);
                    assert!(input_end < fixture.compressed.len());
                    input_end = (input_end + state as usize % 47 + 1).min(fixture.compressed.len());
                }
                DecodeStatus::NeedsOutput => assert_eq!(progress.output_written, capacity),
            }
        }
        assert_eq!(input_position, fixture.compressed.len());
        assert_eq!(output, fixture.original, "{}", fixture.name);
    }
}
