//! Independent bitstream builders for RFC boundary tests.

#![allow(dead_code)]

use flac::{DecodeEvent, Error, FlacDecoder, FrameInfo, Integrity};

/// Write test bits in network order.
#[derive(Default)]
pub struct BitWriter {
    pub bytes: Vec<u8>,
    count: usize,
}

impl BitWriter {
    /// Append the low bits of a value.
    pub fn write(&mut self, value: u64, width: u8) {
        for shift in (0..width).rev() {
            if self.count.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let index = self.bytes.len() - 1;
            self.bytes[index] |= (((value >> shift) & 1) as u8) << (7 - self.count % 8);
            self.count += 1;
        }
    }
    /// Append a signed value in two's complement form.
    pub fn signed(&mut self, value: i64, width: u8) {
        self.write(value as u64, width);
    }
    /// Append a unary value.
    pub fn unary(&mut self, value: u64) {
        for _ in 0..value {
            self.write(0, 1);
        }
        self.write(1, 1);
    }
    /// Add zero padding to the next byte boundary.
    pub fn align(&mut self) {
        while !self.count.is_multiple_of(8) {
            self.write(0, 1);
        }
    }
}

/// Calculate a test CRC directly from its polynomial.
pub fn checksum(bytes: &[u8], width: u8, polynomial: u16) -> u16 {
    let mut register = 0u32;
    for &byte in bytes {
        register ^= u32::from(byte) << (width - 8);
        for _ in 0..8 {
            register <<= 1;
            if register & (1 << width) != 0 {
                register ^= u32::from(polynomial);
            }
        }
    }
    (register & ((1 << width) - 1)) as u16
}

/// Encode a FLAC frame or sample number.
pub fn coded_number(number: u64) -> Vec<u8> {
    if number < 128 {
        return vec![number as u8];
    }
    let length = [11, 16, 21, 26, 31, 36]
        .iter()
        .position(|bits| number < 1u64 << bits)
        .unwrap()
        + 2;
    let mut bytes = vec![0; length];
    bytes[0] = (0xFFu16 << (8 - length)) as u8 | (number >> (6 * (length - 1))) as u8;
    for (index, byte) in bytes.iter_mut().enumerate().skip(1) {
        *byte = 0x80 | ((number >> (6 * (length - index - 1))) & 63) as u8;
    }
    bytes
}

/// A residual partition encoding.
#[derive(Clone, Copy, Debug)]
pub enum Parameter {
    Rice(u8),
    Escape(u8),
}
/// Residual coding settings.
#[derive(Clone, Debug)]
pub struct Residual {
    pub method: u8,
    pub partition_order: u8,
    pub parameters: Vec<Parameter>,
}

impl Default for Residual {
    /// Select Rice coding with a small parameter.
    fn default() -> Self {
        Self {
            method: 0,
            partition_order: 0,
            parameters: vec![Parameter::Rice(4)],
        }
    }
}

/// A test subframe encoding.
#[derive(Clone, Debug)]
pub enum Coding {
    Constant,
    Verbatim,
    Fixed(usize, Residual),
    Lpc {
        coefficients: Vec<i64>,
        precision: u8,
        shift: u8,
        residual: Residual,
    },
}

/// A subframe with known source samples.
#[derive(Clone, Debug)]
pub struct Subframe {
    pub samples: Vec<i64>,
    pub wasted: u8,
    pub coding: Coding,
}

impl Subframe {
    /// Create a verbatim subframe.
    pub fn verbatim(samples: Vec<i64>) -> Self {
        Self {
            samples,
            wasted: 0,
            coding: Coding::Verbatim,
        }
    }
    /// Create a constant subframe.
    pub fn constant(value: i64, count: usize) -> Self {
        Self {
            samples: vec![value; count],
            wasted: 0,
            coding: Coding::Constant,
        }
    }
    /// Write this subframe with the specified channel depth.
    fn write(&self, writer: &mut BitWriter, depth: u8) {
        let kind = match &self.coding {
            Coding::Constant => 0,
            Coding::Verbatim => 1,
            Coding::Fixed(order, _) => 8 + *order as u8,
            Coding::Lpc { coefficients, .. } => 31 + coefficients.len() as u8,
        };
        writer.write(u64::from(kind * 2 + u8::from(self.wasted != 0)), 8);
        if self.wasted != 0 {
            writer.unary(u64::from(self.wasted - 1));
        }
        let depth = depth - self.wasted;
        let samples: Vec<_> = self
            .samples
            .iter()
            .map(|sample| sample >> self.wasted)
            .collect();
        let (coefficients, shift, residual) = match &self.coding {
            Coding::Constant => {
                writer.signed(samples[0], depth);
                return;
            }
            Coding::Verbatim => {
                for sample in samples {
                    writer.signed(sample, depth);
                }
                return;
            }
            Coding::Fixed(order, residual) => {
                let coefficients = [
                    vec![],
                    vec![1],
                    vec![2, -1],
                    vec![3, -3, 1],
                    vec![4, -6, 4, -1],
                ][*order]
                    .clone();
                for &sample in &samples[..*order] {
                    writer.signed(sample, depth);
                }
                (coefficients, 0, residual)
            }
            Coding::Lpc {
                coefficients,
                precision,
                shift,
                residual,
            } => {
                for &sample in &samples[..coefficients.len()] {
                    writer.signed(sample, depth);
                }
                writer.write(u64::from(precision - 1), 4);
                writer.write(u64::from(*shift), 5);
                for &coefficient in coefficients {
                    writer.signed(coefficient, *precision);
                }
                (coefficients.clone(), *shift, residual)
            }
        };
        writer.write(u64::from(residual.method), 2);
        writer.write(u64::from(residual.partition_order), 4);
        let size = samples.len() >> residual.partition_order;
        for partition in 0..1usize << residual.partition_order {
            let parameter = residual.parameters[partition % residual.parameters.len()];
            let parameter_width = 4 + residual.method;
            match parameter {
                Parameter::Rice(value) => writer.write(u64::from(value), parameter_width),
                Parameter::Escape(width) => {
                    writer.write((1 << parameter_width) - 1, parameter_width);
                    writer.write(u64::from(width), 5);
                }
            }

            let start = if partition == 0 {
                coefficients.len()
            } else {
                partition * size
            };
            for index in start..(partition + 1) * size {
                let prediction: i64 = coefficients
                    .iter()
                    .enumerate()
                    .map(|(offset, coefficient)| coefficient * samples[index - offset - 1])
                    .sum();
                let value = samples[index] - (prediction >> shift);
                match parameter {
                    Parameter::Rice(parameter) => {
                        let folded = if value < 0 {
                            (-value * 2 - 1) as u64
                        } else {
                            (value * 2) as u64
                        };
                        assert!(
                            folded >> parameter < 1_000_000,
                            "test would produce an excessive unary code"
                        );
                        writer.unary(folded >> parameter);
                        writer.write(folded, parameter);
                    }
                    Parameter::Escape(width) => {
                        assert!(width != 0 || value == 0);
                        writer.signed(value, width);
                    }
                }
            }
        }
    }
}

/// A frame with configurable header fields and subframes.
#[derive(Clone, Debug)]
pub struct Frame {
    pub subframes: Vec<Subframe>,
    pub assignment: u8,
    pub depth: u8,
    pub depth_code: u8,
    pub rate_code: u8,
    pub rate_value: u16,
    pub block_code: u8,
    pub variable: bool,
    pub number: u64,
}

impl Frame {
    /// Create a mono frame with inherited audio properties.
    pub fn mono(subframe: Subframe, depth: u8) -> Self {
        Self {
            subframes: vec![subframe],
            assignment: 0,
            depth,
            depth_code: 0,
            rate_code: 0,
            rate_value: 0,
            block_code: 7,
            variable: false,
            number: 0,
        }
    }
    /// Write the header and its CRC.
    pub fn header(&self) -> Vec<u8> {
        let mut bytes = vec![
            0xFF,
            0xF8 | u8::from(self.variable),
            self.block_code << 4 | self.rate_code,
            self.assignment << 4 | self.depth_code << 1,
        ];
        bytes.extend(coded_number(self.number));
        let count = self.subframes[0].samples.len() - 1;
        match self.block_code {
            6 => bytes.push(count as u8),
            7 => bytes.extend_from_slice(&(count as u16).to_be_bytes()),
            _ => {}
        }
        match self.rate_code {
            12 => bytes.push(self.rate_value as u8),
            13 | 14 => bytes.extend_from_slice(&self.rate_value.to_be_bytes()),
            _ => {}
        }
        bytes.push(checksum(&bytes, 8, 7) as u8);
        bytes
    }
    /// Write a complete frame.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = self.header();
        let mut writer = BitWriter::default();
        for (channel, subframe) in self.subframes.iter().enumerate() {
            let side = match self.assignment {
                8 | 10 => channel == 1,
                9 => channel == 0,
                _ => false,
            };
            subframe.write(&mut writer, self.depth + u8::from(side));
        }
        writer.align();
        bytes.extend(writer.bytes);
        bytes.extend_from_slice(&checksum(&bytes, 16, 0x8005).to_be_bytes());
        bytes
    }
}

/// Properties and metadata for a test stream.
pub struct Stream {
    pub rate: u32,
    pub depth: u8,
    pub channels: u8,
    pub minimum: u16,
    pub maximum: u16,
    pub total: u64,
    pub digest: [u8; 16],
    pub metadata: Vec<(u8, Vec<u8>)>,
}

impl Stream {
    /// Create properties for a single frame.
    pub fn for_frame(frame: &Frame) -> Self {
        let count = frame.subframes[0].samples.len() as u16;
        Self {
            rate: 48000,
            depth: frame.depth,
            channels: frame.subframes.len() as u8,
            minimum: count.max(16),
            maximum: count.max(16),
            total: u64::from(count),
            digest: [0; 16],
            metadata: vec![],
        }
    }
    /// Write the native stream prefix and all frame bytes.
    pub fn encode(&self, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut information = Vec::new();
        information.extend_from_slice(&self.minimum.to_be_bytes());
        information.extend_from_slice(&self.maximum.to_be_bytes());
        information.extend_from_slice(&[0; 6]);
        let properties = u64::from(self.rate) << 44
            | u64::from(self.channels - 1) << 41
            | u64::from(self.depth - 1) << 36
            | self.total;
        information.extend_from_slice(&properties.to_be_bytes());
        information.extend_from_slice(&self.digest);
        let mut bytes = b"fLaC".to_vec();
        for (index, (kind, body)) in core::iter::once(&(0, information))
            .chain(self.metadata.iter())
            .enumerate()
        {
            bytes.push(
                kind | if index == self.metadata.len() {
                    0x80
                } else {
                    0
                },
            );
            bytes.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            bytes.extend_from_slice(body);
        }
        for frame in frames {
            bytes.extend_from_slice(frame);
        }
        bytes
    }
}

/// Collected public decoder events.
#[derive(Debug, PartialEq)]
pub struct Decoded {
    pub frames: Vec<(FrameInfo, Vec<Vec<i32>>)>,
    pub metadata: Vec<String>,
    pub integrity: Integrity,
}

/// Decode with explicit chunk boundaries and collect the public events.
pub fn decode_chunks(bytes: &[u8], boundaries: &[usize]) -> Result<Decoded, Error> {
    let mut decoder = FlacDecoder::new();
    let mut offset = 0;
    let mut boundary = 0;
    let mut frames = Vec::new();
    let mut metadata = Vec::new();
    for _ in 0..bytes.len() * 3 + 20 {
        let end = boundaries.get(boundary).copied().unwrap_or(bytes.len());
        assert!(end >= offset && end <= bytes.len());
        let step = decoder.decode(&bytes[offset..end], end == bytes.len())?;
        offset += step.consumed;
        match step.event {
            DecodeEvent::NeedInput => {
                assert_eq!(offset, end);
                boundary += 1;
            }
            DecodeEvent::Metadata(block) => metadata.push(format!("{block:?}")),
            DecodeEvent::Frame(frame) => {
                assert!(frame.channel(usize::MAX).is_none());
                frames.push((
                    frame.information,
                    frame.channels().map(<[i32]>::to_vec).collect(),
                ));
            }
            DecodeEvent::End(integrity) => {
                assert_eq!(offset, bytes.len());
                return Ok(Decoded {
                    frames,
                    metadata,
                    integrity,
                });
            }
        }
    }
    panic!("decoder made no progress");
}

/// Decode one complete input slice.
pub fn decode(bytes: &[u8]) -> Result<Decoded, Error> {
    decode_chunks(bytes, &[])
}
/// Return the decoded channels of one test frame.
pub fn roundtrip(frame: &Frame) -> Vec<Vec<i32>> {
    let bytes = Stream::for_frame(frame).encode(&[frame.encode()]);
    decode(&bytes).unwrap().frames.remove(0).1
}
