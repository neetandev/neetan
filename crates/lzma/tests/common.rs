//! Deterministic data shared by the codec tests.
#![forbid(unsafe_code)]

use std::{path::Path, prelude::v1::*};

/// Return bytes from the fixture generator.
pub fn synthetic(kind: &str, length: usize) -> Vec<u8> {
    let mut state = 0x1234_5678_u32;
    (0..length)
        .map(|position| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            match kind {
                "zero" => 0,
                "ramp" => position as u8,
                "alternate" => {
                    if position % 2 == 0 {
                        0x55
                    } else {
                        0xAA
                    }
                }
                "blocks" => ((position % 521) * 17 + (position % 521) / 7) as u8,
                "mixed" if position % 2048 >= 1024 => (position & 7) as u8,
                _ => state as u8,
            }
        })
        .collect()
}

/// A compressed fixture and its expected output.
pub struct Fixture {
    pub name: String,
    pub dictionary: u32,
    pub original: Vec<u8>,
    pub compressed: Vec<u8>,
}

/// Load the stored fixtures and create their expected output.
pub fn fixtures() -> Vec<Fixture> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut fixtures = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "lzma") {
            continue;
        }
        let name = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let (dictionary, original) = match name.as_str() {
            "empty" => (4096, Vec::new()),
            "blocks-6144" => (6144, synthetic("blocks", 30000)),
            "mixed-65536" => (65536, synthetic("mixed", 150000)),
            _ => {
                let (kind, length) = name.split_once('-').unwrap();
                let data = if kind == "single" {
                    vec![u8::from_str_radix(length, 16).unwrap()]
                } else {
                    synthetic(kind, length.parse().unwrap())
                };
                (4096, data)
            }
        };
        fixtures.push(Fixture {
            name,
            dictionary,
            original,
            compressed: std::fs::read(path).unwrap(),
        });
    }
    fixtures.sort_by(|left, right| left.name.cmp(&right.name));
    assert_eq!(fixtures.len(), 355);
    fixtures
}

/// Create varied literals and overlapping copies from a fixed seed.
pub fn stress_data(mut state: u32, length: usize, alphabet_mask: u8) -> Vec<u8> {
    let mut data = Vec::with_capacity(length);
    while data.len() < length {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        if state & 3 == 0 && data.len() > 32 {
            let distance =
                [1, 2, 7, 31, 64, 257, 521, 4096][(state as usize >> 3) & 7].min(data.len());
            let count = (2 + ((state >> 8) as usize % 300)).min(length - data.len());
            for _ in 0..count {
                data.push(data[data.len() - distance]);
            }
        } else {
            data.push(state as u8 & alphabet_mask);
        }
    }
    data
}
