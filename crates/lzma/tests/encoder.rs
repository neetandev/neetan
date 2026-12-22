//! Encoder checks against stored test vectors.
#![forbid(unsafe_code)]

mod common;
use common::{fixtures, stress_data};
use lzma::{DecodeStatus, EndMarker, ErrorKind, LzmaDecoder, LzmaEncoder, StreamEnd};

/// Require exact fixture output and successful decoding.
#[test]
fn exact_reference_output() {
    let mut encoder = LzmaEncoder::new(4096, EndMarker::Written).unwrap();
    for fixture in fixtures() {
        if fixture.dictionary != 4096 {
            encoder = LzmaEncoder::new(fixture.dictionary, EndMarker::Written).unwrap();
        }
        let mut output = vec![0; fixture.original.len() * 2 + 1024];
        let length = encoder.encode(&fixture.original, &mut output).unwrap();
        output.truncate(length);
        assert_eq!(output, fixture.compressed, "{}", fixture.name);
        let mut decoded = vec![0; fixture.original.len()];
        let progress = LzmaDecoder::new(fixture.dictionary, StreamEnd::Marker)
            .unwrap()
            .decode(&output, &mut decoded, true)
            .unwrap();
        assert_eq!(progress.status, DecodeStatus::Finished);
        assert_eq!(decoded, fixture.original);
        if fixture.dictionary != 4096 {
            encoder = LzmaEncoder::new(4096, EndMarker::Written).unwrap();
        }
    }
}

/// Check exact output capacity and retries after output exhaustion.
#[test]
fn output_capacity_and_reuse() {
    let mut encoder = LzmaEncoder::new(4096, EndMarker::Written).unwrap();
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.original.len() <= 33)
    {
        for capacity in 0..fixture.compressed.len() {
            let mut output = vec![0xAA; capacity + 1];
            let error = encoder
                .encode(&fixture.original, &mut output[..capacity])
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::OutputTooSmall);
            assert!(error.input_consumed <= fixture.original.len());
            assert_eq!(error.output_written, capacity);
            assert_eq!(output[capacity], 0xAA);
        }
        let mut output = vec![0; fixture.compressed.len()];
        assert_eq!(
            encoder.encode(&fixture.original, &mut output).unwrap(),
            output.len()
        );
        assert_eq!(output, fixture.compressed);
    }
}

/// Check encoder and decoder agreement for varied parser inputs.
#[test]
fn varied_parser_inputs() {
    let mut encoder = LzmaEncoder::new(4096, EndMarker::Written).unwrap();
    for seed in 1..=64 {
        let original = stress_data(seed, 12000, [3, 15, 255][seed as usize % 3]);
        let mut compressed = vec![0; original.len() * 2 + 1024];
        let length = encoder.encode(&original, &mut compressed).unwrap();
        compressed.truncate(length);
        let mut decoded = vec![0; original.len()];
        let progress = LzmaDecoder::new(4096, StreamEnd::Marker)
            .unwrap()
            .decode(&compressed, &mut decoded, true)
            .unwrap();
        assert_eq!(progress.status, DecodeStatus::Finished);
        assert_eq!(progress.input_consumed, compressed.len());
        assert_eq!(progress.output_written, original.len());
        assert_eq!(decoded, original);
    }
}
