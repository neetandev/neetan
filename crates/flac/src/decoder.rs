//! Resumable decoding of native streams and bare frames. No encoded audio frame is buffered.

mod frames;

use alloc::vec::Vec;

pub use frames::FrameDecoder;

use crate::{
    Error, Metadata, StreamInfo,
    checksum::{Md5, crc8, crc16, crc16_bytes},
    metadata,
};

/// Optional per-structure resource bounds. Defaults admit the entire format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecoderLimits {
    /// Largest metadata payload accepted, in bytes (default: 16,777,215).
    pub max_metadata_bytes: u32,
    /// Largest encoded frame accepted, including header and footer, or no limit.
    ///
    /// Very long but legal Rice codes can exceed typical compressed frame sizes.
    pub max_frame_bytes: Option<u64>,
}

impl Default for DecoderLimits {
    /// Create a value with the default settings.
    fn default() -> Self {
        Self {
            max_metadata_bytes: 0xFFFFFF,
            max_frame_bytes: None,
        }
    }
}

/// Properties of this frame, which can differ from preceding frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameInfo {
    /// Sample rate in Hz, or zero for non-audio data.
    pub sample_rate: u32,
    /// Channel count, 1 through 8.
    pub channels: u8,
    /// Original precision, 4 through 32 bits.
    pub bits_per_sample: u8,
    /// Samples per channel in this frame.
    pub block_size: u16,
    /// Absolute sample position of the first sample, per channel.
    pub sample_number: u64,
}

/// A CRC-validated frame borrowing reusable planar PCM storage.
#[derive(Debug)]
pub struct DecodedFrame<'a> {
    /// Properties of the current frame.
    pub information: FrameInfo,
    samples: &'a [i32],
}

impl<'a> DecodedFrame<'a> {
    /// Return one channel's samples, or `None` for an invalid index.
    pub fn channel(&self, index: usize) -> Option<&'a [i32]> {
        if index >= usize::from(self.information.channels) {
            return None;
        }

        let count = usize::from(self.information.block_size);
        self.samples.get(index * count..(index + 1) * count)
    }

    /// Iterate over channels in FLAC's encoded channel order.
    pub fn channels(&self) -> impl ExactSizeIterator<Item = &'a [i32]> + use<'a> {
        self.samples
            .chunks_exact(usize::from(self.information.block_size))
    }
}

/// Whether the complete PCM was checked against a supplied STREAMINFO MD5.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Md5Status {
    /// A nonzero STREAMINFO digest matched the decoded PCM.
    Verified,
    /// STREAMINFO contained no digest.
    Unavailable,
}

/// Successful whole-stream verification, returned only at EOF.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Integrity {
    /// Total samples per channel decoded.
    pub samples: u64,
    /// Total audio frames decoded.
    pub frames: u64,
    /// Result of optional STREAMINFO MD5 verification.
    pub md5: Md5Status,
}

/// One decoder event. Consume borrowed values before mutating the decoder again.
#[derive(Debug)]
pub enum DecodeEvent<'a> {
    /// The decoder consumed all input bytes. Provide another chunk or signal EOF.
    NeedInput,
    /// One complete, validated metadata block.
    Metadata(Metadata<'a>),
    /// One complete, CRC-validated PCM frame.
    Frame(DecodedFrame<'a>),
    /// EOF and all available whole-stream integrity checks passed.
    End(Integrity),
}

/// The input progress and event from one call to [`FlacDecoder::decode`].
#[derive(Debug)]
pub struct DecodeStep<'a> {
    /// Number of bytes consumed from this call's input, including partial fields.
    pub consumed: usize,
    /// The next event produced by the decoder.
    pub event: DecodeEvent<'a>,
}

/// The next field that the parser reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Magic,
    MetadataHeader,
    MetadataBody,
    SkippedMetadata,
    FrameStart,
    Header,
    SubHeader,
    Wasted,
    Constant,
    Verbatim,
    Warmup,
    Precision,
    Shift,
    Coefficients,
    ResidualMethod,
    PartitionOrder,
    Parameter,
    EscapeWidth,
    Residual,
    Padding,
    Footer,
    End,
    Failed,
}

/// A parser result without borrowed values.
#[derive(Clone, Copy, Debug)]
enum Event {
    NeedInput,
    Metadata,
    Frame,
    End,
}

/// A bit reader with the CRC and the length of the active frame.
#[derive(Debug, Default)]
struct Bits {
    value: u64,
    count: u8,
    frame: bool,
    checksum: u16,
    bytes: u64,
    limit: Option<u64>,
}

impl Bits {
    /// Read one byte and update the active frame CRC.
    fn byte(&mut self, input: &[u8], offset: &mut usize) -> Result<Option<u8>, Error> {
        let Some(&byte) = input.get(*offset) else {
            return Ok(None);
        };
        if self.frame {
            if self.limit.is_some_and(|limit| self.bytes >= limit) {
                return Err(Error::ResourceLimit);
            }

            self.bytes = self.bytes.checked_add(1).ok_or(Error::ResourceLimit)?;
            self.checksum = crc16(self.checksum, byte);
        }
        *offset += 1;
        Ok(Some(byte))
    }

    /// Read up to 36 bits and retain partial input.
    fn read(&mut self, width: u8, input: &[u8], offset: &mut usize) -> Result<Option<u64>, Error> {
        debug_assert!(width <= 36);
        while self.count < width {
            let Some(byte) = self.byte(input, offset)? else {
                return Ok(None);
            };
            self.value = (self.value << 8) | u64::from(byte);
            self.count += 8;
        }

        self.count -= width;
        let result = self.value >> self.count;
        self.value &= (1u64 << self.count) - 1;
        Ok(Some(result))
    }

    /// Decode complete Rice codes from word lookahead without consuming future fields.
    fn rice_run(
        &mut self,
        parameter: u8,
        output: &mut [i64],
        input: &[u8],
        offset: &mut usize,
    ) -> Result<usize, Error> {
        debug_assert!(self.count < 8);
        let available = (input.len() - *offset) as u64;
        let available = available.min(self.limit.unwrap_or(u64::MAX).saturating_sub(self.bytes));
        let input = &input[..*offset + available as usize];
        let start = *offset;
        let mut position = start;
        let mut count = u32::from(self.count);
        let mut window = if count == 0 {
            0
        } else {
            self.value << (64 - count)
        };
        let mut decoded = 0;
        let mask = (1u64 << parameter) - 1;

        for residual in output {
            if count < 32 {
                let Some(bytes) = input.get(position..position + 8) else {
                    break;
                };
                let next = u64::from_be_bytes(bytes.try_into().unwrap());
                let bytes = (64 - count) / 8;
                window |= (next & (u64::MAX << (64 - bytes * 8))) >> count;
                count += bytes * 8;
                position += bytes as usize;
            }

            let zeros = window.leading_zeros();
            let width = zeros + 1 + u32::from(parameter);
            if width > count {
                break;
            }

            let folded = (u64::from(zeros) << parameter) | ((window >> (64 - width)) & mask);
            if folded > 0xFFFFFFFE {
                return Err(Error::SampleRange);
            }

            window = if width == 64 { 0 } else { window << width };
            count -= width;
            *residual = ((folded >> 1) as i64) ^ -((folded & 1) as i64);
            decoded += 1;
        }

        position -= (count / 8) as usize;
        count %= 8;
        let value = if count == 0 {
            0
        } else {
            window >> (64 - count)
        };

        self.checksum = crc16_bytes(self.checksum, &input[start..position]);
        self.bytes += (position - start) as u64;
        self.value = value;
        self.count = count as u8;
        *offset = position;
        Ok(decoded)
    }

    /// Count unary zero bits across input chunks.
    fn unary(
        &mut self,
        value: &mut u64,
        maximum: u64,
        input: &[u8],
        offset: &mut usize,
    ) -> Result<bool, Error> {
        loop {
            if self.count == 0 {
                let Some(byte) = self.byte(input, offset)? else {
                    return Ok(false);
                };
                self.value = u64::from(byte);
                self.count = 8;
            }

            let zeros = self.value.leading_zeros() - (64 - u32::from(self.count));
            *value += u64::from(zeros);
            if *value > maximum {
                return Err(Error::SampleRange);
            }

            self.count -= zeros as u8;
            if self.count != 0 {
                self.count -= 1;
                self.value &= (1u64 << self.count) - 1;
                return Ok(true);
            }

            self.value = 0;
        }
    }
}

/// Coding parameters and progress of the active subframe.
#[derive(Debug, Default)]
struct Subframe {
    kind: u8,
    depth: u8,
    wasted: u8,
    order: usize,
    index: usize,
    precision: u8,
    shift: u8,
    coefficients: [i64; 32],
    coefficient: usize,
    parameter_bits: u8,
    partition_size: usize,
    partition_end: usize,
    parameter: u8,
    raw_width: Option<u8>,
    unary: u64,
    remainder: bool,
}

/// Fields of a parsed frame header.
#[derive(Clone, Copy, Debug)]
struct Header {
    information: FrameInfo,
    assignment: u8,
    variable: bool,
    number: u64,
}

/// Incrementally decodes one native FLAC stream using safe portable Rust.
///
/// Owns all persistent parsing state and working buffers. Construct a new
/// instance for another stream or after an error. The decoder performs no I/O.
#[derive(Debug)]
pub struct FlacDecoder {
    limits: DecoderLimits,
    skips_metadata: bool,
    stage: Stage,
    bits: Bits,
    header_bytes: [u8; 16],
    header_length: usize,
    metadata: Vec<u8>,
    metadata_length: usize,
    metadata_kind: u8,
    metadata_last: bool,
    seen: u8,
    pictures: u8,
    information: Option<StreamInfo>,
    header: Header,
    strategy: Option<bool>,
    fixed_size: Option<u16>,
    final_only: bool,
    declared_frames: bool,
    channel: usize,
    subframe: Subframe,
    working_samples: Vec<i64>,
    output_samples: Vec<i32>,
    samples: u64,
    frames: u64,
    md5: Md5,
    integrity: Option<Integrity>,
}

impl Default for FlacDecoder {
    /// Create a value with the default settings.
    fn default() -> Self {
        Self::new()
    }
}

impl FlacDecoder {
    /// Create a decoder with format-wide resource limits.
    pub fn new() -> Self {
        Self::with_limits(DecoderLimits::default())
    }

    /// Create a decoder that parses only the STREAMINFO block. The content of all other metadata
    /// blocks is skipped without a check and without an event.
    pub fn without_metadata() -> Self {
        Self {
            skips_metadata: true,
            ..Self::new()
        }
    }

    /// Create a decoder with explicit per-block resource limits.
    pub fn with_limits(limits: DecoderLimits) -> Self {
        Self {
            limits,
            skips_metadata: false,
            stage: Stage::Magic,
            bits: Bits {
                limit: limits.max_frame_bytes,
                ..Bits::default()
            },
            header_bytes: [0; 16],
            header_length: 0,
            metadata: Vec::new(),
            metadata_length: 0,
            metadata_kind: 0,
            metadata_last: false,
            seen: 0,
            pictures: 0,
            information: None,
            header: Header {
                information: FrameInfo {
                    sample_rate: 0,
                    channels: 1,
                    bits_per_sample: 4,
                    block_size: 16,
                    sample_number: 0,
                },
                assignment: 0,
                variable: false,
                number: 0,
            },
            strategy: None,
            fixed_size: None,
            final_only: false,
            declared_frames: false,
            channel: 0,
            subframe: Subframe::default(),
            working_samples: Vec::new(),
            output_samples: Vec::new(),
            samples: 0,
            frames: 0,
            md5: Md5::new(),
            integrity: None,
        }
    }

    /// STREAMINFO, available after the first metadata event.
    pub fn stream_info(&self) -> Option<&StreamInfo> {
        self.information.as_ref()
    }

    /// Decode until a metadata block, frame, input boundary, or verified EOF.
    ///
    /// Advance the input slice by `consumed` on every successful call. Pass
    /// `end_of_input = true` only when this slice ends at EOF, and keep it true
    /// when resubmitting an unconsumed suffix of that slice. Do not append bytes
    /// after an EOF indication. `NeedInput` consumes the entire supplied slice.
    /// Returned views are valid until the next mutable borrow of the decoder.
    /// After an error this instance is terminal. After `End`, empty input returns
    /// the same integrity result, and nonempty input is an error.
    pub fn decode(&mut self, input: &[u8], end_of_input: bool) -> Result<DecodeStep<'_>, Error> {
        let mut consumed = 0;

        let event = match self.advance(input, &mut consumed, end_of_input) {
            Ok(event) => event,
            Err(error) => {
                self.stage = Stage::Failed;
                return Err(error);
            }
        };

        let event = match event {
            Event::NeedInput => DecodeEvent::NeedInput,
            Event::Metadata => {
                DecodeEvent::Metadata(metadata::parse(self.metadata_kind, &self.metadata)?)
            }
            Event::Frame => DecodeEvent::Frame(DecodedFrame {
                information: self.header.information,
                samples: &self.output_samples,
            }),
            Event::End => DecodeEvent::End(self.integrity.ok_or(Error::InvalidState)?),
        };
        Ok(DecodeStep { consumed, event })
    }

    /// Advance the parser until it produces an event or an error.
    fn advance(
        &mut self,
        input: &[u8],
        offset: &mut usize,
        end_of_input: bool,
    ) -> Result<Event, Error> {
        macro_rules! read {
            ($width:expr) => {
                match self.bits.read($width, input, offset)? {
                    Some(value) => value,
                    None => {
                        return if end_of_input {
                            Err(Error::Truncated)
                        } else {
                            Ok(Event::NeedInput)
                        }
                    }
                }
            };
        }
        loop {
            match self.stage {
                Stage::Failed => return Err(Error::InvalidState),
                Stage::End => {
                    return if input.is_empty() {
                        Ok(Event::End)
                    } else {
                        Err(Error::InvalidState)
                    };
                }

                Stage::Magic => {
                    let byte = read!(8) as u8;
                    if byte != b"fLaC"[self.header_length] {
                        return Err(Error::NotFlac);
                    }

                    self.header_length += 1;
                    if self.header_length == 4 {
                        self.header_length = 0;
                        self.stage = Stage::MetadataHeader;
                    }
                }

                Stage::MetadataHeader => {
                    self.header_bytes[self.header_length] = read!(8) as u8;
                    self.header_length += 1;
                    if self.header_length != 4 {
                        continue;
                    }

                    self.header_length = 0;
                    self.metadata_kind = self.header_bytes[0] & 0x7F;
                    self.metadata_last = self.header_bytes[0] & 0x80 != 0;
                    self.metadata_length =
                        usize::try_from(metadata::read_big_endian(&self.header_bytes[1..4]))
                            .map_err(|_| Error::ResourceLimit)?;
                    if self.skips_metadata && self.metadata_kind != 0 {
                        if self.information.is_none() {
                            return Err(Error::Metadata);
                        }

                        self.stage = Stage::SkippedMetadata;
                        continue;
                    }
                    if self.metadata_length as u64 > u64::from(self.limits.max_metadata_bytes) {
                        return Err(Error::ResourceLimit);
                    }
                    if self.metadata_kind == 127
                        || (self.information.is_none() && self.metadata_kind != 0)
                        || (matches!(self.metadata_kind, 0 | 3 | 4)
                            && self.seen & (1 << self.metadata_kind) != 0)
                    {
                        return Err(Error::Metadata);
                    }
                    if self.metadata_kind == 0 && self.metadata_length != 34 {
                        return Err(Error::Metadata);
                    }

                    self.metadata.clear();
                    self.metadata
                        .try_reserve(self.metadata_length)
                        .map_err(|_| Error::Allocation)?;
                    self.stage = Stage::MetadataBody;
                }

                Stage::SkippedMetadata => {
                    let count = self.metadata_length.min(input.len() - *offset);
                    self.metadata_length -= count;
                    *offset += count;
                    if self.metadata_length != 0 {
                        return if end_of_input {
                            Err(Error::Truncated)
                        } else {
                            Ok(Event::NeedInput)
                        };
                    }

                    self.stage = self.stage_after_metadata();
                }

                Stage::MetadataBody => {
                    let count =
                        (self.metadata_length - self.metadata.len()).min(input.len() - *offset);
                    self.metadata
                        .extend_from_slice(&input[*offset..*offset + count]);
                    *offset += count;
                    if self.metadata.len() != self.metadata_length {
                        return if end_of_input {
                            Err(Error::Truncated)
                        } else {
                            Ok(Event::NeedInput)
                        };
                    }
                    match metadata::parse(self.metadata_kind, &self.metadata)? {
                        Metadata::StreamInfo(information) => self.information = Some(information),
                        Metadata::SeekTable(table) => {
                            let information = self.information.ok_or(Error::Metadata)?;
                            for point in table.points() {
                                if point.sample_number != u64::MAX
                                    && (point.frame_samples == 0
                                        || point.frame_samples > information.max_block_size
                                        || (information.total_samples != 0
                                            && point.sample_number >= information.total_samples))
                                {
                                    return Err(Error::Metadata);
                                }
                            }
                        }

                        Metadata::Picture(picture) if matches!(picture.picture_type, 1 | 2) => {
                            let flag = 1 << picture.picture_type;
                            if self.pictures & flag != 0 {
                                return Err(Error::Metadata);
                            }

                            self.pictures |= flag;
                        }
                        Metadata::Padding(_)
                        | Metadata::Application(_)
                        | Metadata::VorbisComment(_)
                        | Metadata::CueSheet(_)
                        | Metadata::Picture(_)
                        | Metadata::Unknown { .. } => {}
                    }
                    if self.metadata_kind < 7 {
                        self.seen |= 1 << self.metadata_kind;
                    }

                    self.stage = self.stage_after_metadata();
                    return Ok(Event::Metadata);
                }

                Stage::FrameStart => {
                    if *offset == input.len() {
                        if !end_of_input {
                            return Ok(Event::NeedInput);
                        }

                        self.finish()?;
                        self.stage = Stage::End;
                        return Ok(Event::End);
                    }
                    if self.final_only {
                        return Err(Error::Frame);
                    }

                    let information = self.information.ok_or(Error::Metadata)?;
                    if information.total_samples != 0 && self.samples == information.total_samples {
                        return Err(Error::SampleCount);
                    }

                    self.bits.frame = true;
                    self.bits.bytes = 0;
                    self.bits.checksum = 0;
                    self.header_length = 0;
                    self.stage = Stage::Header;
                }

                Stage::Header => {
                    if self.header_length == self.header_bytes.len() {
                        return Err(Error::Frame);
                    }

                    self.header_bytes[self.header_length] = read!(8) as u8;
                    self.header_length += 1;
                    if let Some(header) = parse_header(
                        &self.header_bytes[..self.header_length],
                        self.information.ok_or(Error::Metadata)?,
                    )? {
                        self.start_frame(header)?;
                        self.stage = Stage::SubHeader;
                    }
                }

                Stage::SubHeader => {
                    let header = read!(8) as u8;
                    if header & 0x80 != 0 {
                        return Err(Error::Subframe);
                    }

                    let kind = (header >> 1) & 0x3F;
                    if matches!(kind, 2..=7 | 13..=31) {
                        return Err(Error::Unsupported);
                    }

                    let side = match self.header.assignment {
                        8 | 10 => self.channel == 1,
                        9 => self.channel == 0,
                        _ => false,
                    };
                    self.subframe = Subframe {
                        kind,
                        depth: self.header.information.bits_per_sample + u8::from(side),
                        order: match kind {
                            8..=12 => usize::from(kind - 8),
                            32..=63 => usize::from(kind - 31),
                            _ => 0,
                        },
                        ..Subframe::default()
                    };
                    if header & 1 != 0 {
                        self.stage = Stage::Wasted;
                    } else {
                        self.begin_samples()?;
                    }
                }

                Stage::Wasted => {
                    let bit = read!(1);
                    self.subframe.wasted += 1;
                    if self.subframe.wasted >= self.subframe.depth {
                        return Err(Error::Subframe);
                    }
                    if bit != 0 {
                        self.subframe.depth -= self.subframe.wasted;
                        self.begin_samples()?;
                    }
                }

                Stage::Constant => {
                    let value = signed(read!(self.subframe.depth), self.subframe.depth);
                    let base = self.channel * usize::from(self.header.information.block_size);
                    self.working_samples
                        [base..base + usize::from(self.header.information.block_size)]
                        .fill(value);
                    self.end_subframe();
                }

                Stage::Verbatim | Stage::Warmup => {
                    let value = signed(read!(self.subframe.depth), self.subframe.depth);
                    self.store_sample(value)?;
                    if self.stage == Stage::Verbatim {
                        if self.subframe.index == usize::from(self.header.information.block_size) {
                            self.end_subframe();
                        }
                    } else if self.subframe.index == self.subframe.order {
                        self.stage = if self.subframe.kind >= 32 {
                            Stage::Precision
                        } else {
                            Stage::ResidualMethod
                        };
                    }
                }

                Stage::Precision => {
                    self.subframe.precision = read!(4) as u8 + 1;
                    if self.subframe.precision == 16 {
                        return Err(Error::Subframe);
                    }

                    self.stage = Stage::Shift;
                }

                Stage::Shift => {
                    self.subframe.shift = read!(5) as u8;
                    if self.subframe.shift > 15 {
                        return Err(Error::Subframe);
                    }

                    self.stage = Stage::Coefficients;
                }

                Stage::Coefficients => {
                    self.subframe.coefficients[self.subframe.coefficient] =
                        signed(read!(self.subframe.precision), self.subframe.precision);
                    self.subframe.coefficient += 1;
                    if self.subframe.coefficient == self.subframe.order {
                        self.stage = Stage::ResidualMethod;
                    }
                }

                Stage::ResidualMethod => {
                    self.subframe.parameter_bits = match read!(2) {
                        0 => 4,
                        1 => 5,
                        _ => return Err(Error::Unsupported),
                    };
                    self.stage = Stage::PartitionOrder;
                }

                Stage::PartitionOrder => {
                    let order = read!(4) as u32;
                    let block = usize::from(self.header.information.block_size);
                    let partitions = 1usize << order;
                    self.subframe.partition_size = block >> order;
                    if !block.is_multiple_of(partitions)
                        || self.subframe.partition_size <= self.subframe.order
                    {
                        return Err(Error::Subframe);
                    }

                    self.subframe.partition_end = self.subframe.partition_size;
                    self.stage = Stage::Parameter;
                }

                Stage::Parameter => {
                    self.subframe.parameter = read!(self.subframe.parameter_bits) as u8;
                    self.subframe.raw_width = None;
                    self.stage =
                        if self.subframe.parameter == (1 << self.subframe.parameter_bits) - 1 {
                            Stage::EscapeWidth
                        } else {
                            Stage::Residual
                        };
                }

                Stage::EscapeWidth => {
                    self.subframe.raw_width = Some(read!(5) as u8);
                    self.stage = Stage::Residual;
                }

                Stage::Residual => {
                    if self.subframe.raw_width.is_none()
                        && !self.subframe.remainder
                        && self.subframe.unary == 0
                        && self.bits.count < 8
                    {
                        let base = self.channel * usize::from(self.header.information.block_size);
                        let start = self.subframe.index;
                        let decoded = self.bits.rice_run(
                            self.subframe.parameter,
                            &mut self.working_samples
                                [base + start..base + self.subframe.partition_end],
                            input,
                            offset,
                        )?;

                        self.restore_run(start + decoded)?;

                        if decoded != 0 {
                            self.advance_partition();
                            continue;
                        }
                    }

                    let residual = if let Some(width) = self.subframe.raw_width {
                        signed(read!(width), width)
                    } else {
                        if !self.subframe.remainder {
                            if !self.bits.unary(
                                &mut self.subframe.unary,
                                0xFFFFFFFE >> self.subframe.parameter,
                                input,
                                offset,
                            )? {
                                return if end_of_input {
                                    Err(Error::Truncated)
                                } else {
                                    Ok(Event::NeedInput)
                                };
                            }

                            self.subframe.remainder = true;
                        }

                        let low = read!(self.subframe.parameter);
                        let folded = (self.subframe.unary << self.subframe.parameter) | low;
                        if folded > 0xFFFFFFFE {
                            return Err(Error::SampleRange);
                        }

                        self.subframe.unary = 0;
                        self.subframe.remainder = false;
                        ((folded >> 1) as i64) ^ -((folded & 1) as i64)
                    };
                    // Previous samples fit in at most 33 bits.
                    // The sum of 32 products with 15-bit coefficients fits in i64.
                    let base = self.channel * usize::from(self.header.information.block_size);
                    let mut prediction = 0i64;
                    for coefficient_index in 0..self.subframe.order {
                        prediction += self.subframe.coefficients[coefficient_index]
                            * self.working_samples
                                [base + self.subframe.index - coefficient_index - 1];
                    }

                    self.store_sample((prediction >> self.subframe.shift) + residual)?;
                    self.advance_partition();
                }

                Stage::Padding => {
                    let count = self.bits.count;
                    if read!(count) != 0 {
                        return Err(Error::Subframe);
                    }

                    self.stage = Stage::Footer;
                }

                Stage::Footer => {
                    let _ = read!(16);
                    if self.bits.checksum != 0 {
                        return Err(Error::FrameCrc);
                    }

                    self.bits.frame = false;
                    self.end_frame()?;
                    self.stage = Stage::FrameStart;
                    return Ok(Event::Frame);
                }
            }
        }
    }

    /// Start a stream of bare frames with declared properties and keep the sample buffers.
    fn restart_frames(&mut self, information: StreamInfo) {
        self.stage = Stage::FrameStart;
        self.bits = Bits {
            limit: self.limits.max_frame_bytes,
            ..Bits::default()
        };
        self.information = Some(information);
        self.declared_frames = true;
        self.strategy = None;
        self.fixed_size = None;
        self.final_only = false;
        self.samples = 0;
        self.frames = 0;
        self.integrity = None;
    }

    /// Check frame properties and prepare the sample buffers.
    fn start_frame(&mut self, mut header: Header) -> Result<(), Error> {
        let information = self.information.ok_or(Error::Metadata)?;
        if self
            .strategy
            .is_some_and(|strategy| strategy != header.variable)
            || header.number
                != if header.variable {
                    self.samples
                } else {
                    self.frames
                }
            || header.information.block_size > information.max_block_size
        {
            return Err(Error::Frame);
        }

        if self.declared_frames {
            let remaining = information.total_samples - self.samples;
            if header.variable
                || header.information.sample_rate != information.sample_rate
                || header.information.channels != information.channels
                || header.information.bits_per_sample != information.bits_per_sample
                || u64::from(header.information.block_size)
                    < remaining.min(u64::from(information.max_block_size))
            {
                return Err(Error::Frame);
            }
        }

        self.strategy = Some(header.variable);

        if !header.variable {
            let size = *self.fixed_size.get_or_insert(
                if information.min_block_size == information.max_block_size {
                    information.max_block_size
                } else {
                    header.information.block_size
                },
            );
            if header.information.block_size > size {
                return Err(Error::Frame);
            }

            self.final_only = header.information.block_size < size;
        }

        self.final_only |= header.information.block_size < information.min_block_size;

        let end = self
            .samples
            .checked_add(u64::from(header.information.block_size))
            .ok_or(Error::SampleCount)?;

        if information.total_samples != 0 && end > information.total_samples {
            return Err(Error::SampleCount);
        }

        header.information.sample_number = self.samples;
        self.header = header;

        let length = usize::from(header.information.block_size)
            .checked_mul(usize::from(header.information.channels))
            .ok_or(Error::ResourceLimit)?;

        resize(&mut self.working_samples, length)?;
        resize(&mut self.output_samples, length)?;

        self.channel = 0;

        Ok(())
    }

    /// Return the stage behind a complete metadata block.
    fn stage_after_metadata(&self) -> Stage {
        if self.metadata_last {
            Stage::FrameStart
        } else {
            Stage::MetadataHeader
        }
    }

    /// Select the sample parser and initialize fixed coefficients.
    fn begin_samples(&mut self) -> Result<(), Error> {
        if self.subframe.kind >= 8
            && self.subframe.order >= usize::from(self.header.information.block_size)
        {
            return Err(Error::Subframe);
        }

        self.stage = match self.subframe.kind {
            0 => Stage::Constant,
            1 => Stage::Verbatim,
            8 => Stage::ResidualMethod,
            _ => Stage::Warmup,
        };

        if self.subframe.kind < 32 {
            let coefficients: &[i64] = match self.subframe.order {
                0 => &[],
                1 => &[1],
                2 => &[2, -1],
                3 => &[3, -3, 1],
                4 => &[4, -6, 4, -1],
                _ => return Err(Error::Subframe),
            };
            self.subframe.coefficients[..coefficients.len()].copy_from_slice(coefficients);
        }

        Ok(())
    }

    /// Reconstruct a residual run with an order-specific predictor.
    fn restore_run(&mut self, end: usize) -> Result<(), Error> {
        let count = usize::from(self.header.information.block_size);
        let base = self.channel * count;
        let samples = &mut self.working_samples[base..base + count];
        let subframe = &self.subframe;

        macro_rules! restore {
            ($order:expr, $fixed:expr) => {
                restore_samples::<$order, $fixed>(samples, subframe.index, end, subframe)
            };
        }

        if subframe.kind < 32 {
            match subframe.order {
                0 => restore!(0, true),
                1 => restore!(1, true),
                2 => restore!(2, true),
                3 => restore!(3, true),
                4 => restore!(4, true),
                _ => unreachable!(),
            }
        } else {
            match subframe.order {
                1 => restore!(1, false),
                2 => restore!(2, false),
                3 => restore!(3, false),
                4 => restore!(4, false),
                5 => restore!(5, false),
                6 => restore!(6, false),
                7 => restore!(7, false),
                8 => restore!(8, false),
                9 => restore!(9, false),
                10 => restore!(10, false),
                11 => restore!(11, false),
                12 => restore!(12, false),
                13 => restore!(13, false),
                14 => restore!(14, false),
                15 => restore!(15, false),
                16 => restore!(16, false),
                17 => restore!(17, false),
                18 => restore!(18, false),
                19 => restore!(19, false),
                20 => restore!(20, false),
                21 => restore!(21, false),
                22 => restore!(22, false),
                23 => restore!(23, false),
                24 => restore!(24, false),
                25 => restore!(25, false),
                26 => restore!(26, false),
                27 => restore!(27, false),
                28 => restore!(28, false),
                29 => restore!(29, false),
                30 => restore!(30, false),
                31 => restore!(31, false),
                32 => restore!(32, false),
                _ => unreachable!(),
            }
        }?;

        self.subframe.index = end;
        Ok(())
    }

    /// Select the next partition after all its residuals are reconstructed.
    fn advance_partition(&mut self) {
        if self.subframe.index == self.subframe.partition_end {
            if self.subframe.index == usize::from(self.header.information.block_size) {
                self.end_subframe();
            } else {
                self.subframe.partition_end += self.subframe.partition_size;
                self.stage = Stage::Parameter;
            }
        }
    }

    /// Check and store one sample before the wasted-bit shift.
    fn store_sample(&mut self, value: i64) -> Result<(), Error> {
        if !fits(value, self.subframe.depth) {
            return Err(Error::SampleRange);
        }

        let base = self.channel * usize::from(self.header.information.block_size);
        self.working_samples[base + self.subframe.index] = value;
        self.subframe.index += 1;
        Ok(())
    }

    /// Restore wasted bits and select the next subframe.
    fn end_subframe(&mut self) {
        let count = usize::from(self.header.information.block_size);
        let base = self.channel * count;
        if self.subframe.wasted != 0 {
            for value in &mut self.working_samples[base..base + count] {
                *value <<= self.subframe.wasted;
            }
        }

        self.channel += 1;
        self.stage = if self.channel == usize::from(self.header.information.channels) {
            Stage::Padding
        } else {
            Stage::SubHeader
        };
    }

    /// Restore stereo channels and add the checked PCM to MD5.
    fn end_frame(&mut self) -> Result<(), Error> {
        let information = self.information.ok_or(Error::Metadata)?;
        if (information.min_frame_size != 0
            && self.bits.bytes < u64::from(information.min_frame_size))
            || (information.max_frame_size != 0
                && self.bits.bytes > u64::from(information.max_frame_size))
        {
            return Err(Error::Frame);
        }

        let count = usize::from(self.header.information.block_size);

        if self.header.assignment >= 8 {
            for sample_index in 0..count {
                let left_or_mid = self.working_samples[sample_index];
                let side_or_right = self.working_samples[count + sample_index];
                let (left, right) = match self.header.assignment {
                    8 => (left_or_mid, left_or_mid - side_or_right),
                    9 => (left_or_mid + side_or_right, side_or_right),
                    _ => {
                        let mid = (left_or_mid << 1) | (side_or_right & 1);
                        ((mid + side_or_right) >> 1, (mid - side_or_right) >> 1)
                    }
                };
                self.working_samples[sample_index] = left;
                self.working_samples[count + sample_index] = right;
            }
        }

        for (output, &sample) in self.output_samples.iter_mut().zip(&self.working_samples) {
            if !fits(sample, self.header.information.bits_per_sample) {
                return Err(Error::SampleRange);
            }
            *output = sample as i32;
        }

        if information.md5 != [0; 16] {
            match self.header.information.bits_per_sample.div_ceil(8) {
                1 => self.hash_samples::<1>(),
                2 => self.hash_samples::<2>(),
                3 => self.hash_samples::<3>(),
                4 => self.hash_samples::<4>(),
                _ => unreachable!(),
            }
        }

        self.samples += u64::from(self.header.information.block_size);
        self.frames += 1;
        Ok(())
    }

    /// Hash interleaved sample bytes with a fixed storage width.
    fn hash_samples<const WIDTH: usize>(&mut self) {
        let count = usize::from(self.header.information.block_size);
        let channels = usize::from(self.header.information.channels);
        let mut bytes = [0u8; 4096];
        let frames_per_chunk = bytes.len() / (channels * WIDTH);

        for start in (0..count).step_by(frames_per_chunk) {
            let end = (start + frames_per_chunk).min(count);
            let output = &mut bytes[..(end - start) * channels * WIDTH];

            if channels == 2 {
                let (left, right) = self.output_samples.split_at(count);
                for ((&left, &right), target) in
                    left[start..end].iter().zip(&right[start..end]).zip(
                        output
                            .as_chunks_mut::<WIDTH>()
                            .0
                            .as_chunks_mut::<2>()
                            .0
                            .iter_mut(),
                    )
                {
                    target[0].copy_from_slice(&left.to_le_bytes()[..WIDTH]);
                    target[1].copy_from_slice(&right.to_le_bytes()[..WIDTH]);
                }
            } else {
                for (sample_index, target) in
                    (start..end).zip(output.chunks_exact_mut(channels * WIDTH))
                {
                    for (channel, target) in
                        target.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate()
                    {
                        let sample = self.output_samples[channel * count + sample_index];
                        target.copy_from_slice(&sample.to_le_bytes()[..WIDTH]);
                    }
                }
            }

            self.md5.update(output);
        }
    }

    /// Check the final sample count and the optional PCM digest.
    fn finish(&mut self) -> Result<(), Error> {
        let information = self.information.ok_or(Error::Truncated)?;

        if self.frames == 0 {
            return Err(Error::Truncated);
        }

        if information.total_samples != 0 && self.samples != information.total_samples {
            return Err(Error::SampleCount);
        }

        let md5 = if information.md5 == [0; 16] {
            Md5Status::Unavailable
        } else {
            if self.md5.clone().finish() != information.md5 {
                return Err(Error::Md5Mismatch);
            }
            Md5Status::Verified
        };

        self.integrity = Some(Integrity {
            samples: self.samples,
            frames: self.frames,
            md5,
        });
        Ok(())
    }
}

/// Restore samples after checking each predictor result before reuse.
fn restore_samples<const ORDER: usize, const FIXED: bool>(
    samples: &mut [i64],
    start: usize,
    end: usize,
    subframe: &Subframe,
) -> Result<(), Error> {
    for index in start..end {
        let history: &[i64; ORDER] = samples[index - ORDER..index].try_into().unwrap();
        let prediction = if FIXED {
            match ORDER {
                0 => 0,
                1 => history[0],
                2 => 2 * history[1] - history[0],
                3 => 3 * (history[2] - history[1]) + history[0],
                4 => 4 * (history[3] + history[1]) - 6 * history[2] - history[0],
                _ => unreachable!(),
            }
        } else {
            history
                .iter()
                .rev()
                .zip(&subframe.coefficients[..ORDER])
                .map(|(&sample, &coefficient)| sample * coefficient)
                .sum::<i64>()
                >> subframe.shift
        };
        let value = prediction + samples[index];
        if !fits(value, subframe.depth) {
            return Err(Error::SampleRange);
        }
        samples[index] = value;
    }

    Ok(())
}

/// Resize a buffer and return allocation failures.
fn resize<T: Clone + Default>(buffer: &mut Vec<T>, length: usize) -> Result<(), Error> {
    if length > buffer.len() {
        buffer
            .try_reserve(length - buffer.len())
            .map_err(|_| Error::Allocation)?;
    }
    buffer.resize(length, T::default());
    Ok(())
}

/// Interpret a bit field as a signed integer.
fn signed(value: u64, width: u8) -> i64 {
    if width == 0 {
        0
    } else {
        ((value << (64 - width)) as i64) >> (64 - width)
    }
}

/// Check whether a sample fits the signed bit depth.
fn fits(value: i64, width: u8) -> bool {
    let bound = 1i64 << (width - 1);
    (-bound..bound).contains(&value)
}

/// Parse a complete header or request more bytes.
fn parse_header(bytes: &[u8], stream: StreamInfo) -> Result<Option<Header>, Error> {
    if bytes.is_empty() {
        return Ok(None);
    }

    if bytes[0] != 0xFF || (bytes.len() > 1 && bytes[1] & 0xFE != 0xF8) {
        return Err(Error::Frame);
    }

    if bytes.len() < 5 {
        return Ok(None);
    }

    let block_code = bytes[2] >> 4;
    let rate_code = bytes[2] & 15;
    let assignment = bytes[3] >> 4;
    let depth_code = (bytes[3] >> 1) & 7;

    if block_code == 0 || rate_code == 15 || bytes[3] & 1 != 0 {
        return Err(Error::Frame);
    }

    if assignment > 10 || depth_code == 3 {
        return Err(Error::Unsupported);
    }

    let variable = bytes[1] & 1 != 0;
    let length = if bytes[4] < 0x80 {
        1
    } else {
        bytes[4].leading_ones() as usize
    };

    if length == 0 || length == 1 && bytes[4] >= 0x80 || length > if variable { 7 } else { 6 } {
        return Err(Error::Frame);
    }

    let extra_block = match block_code {
        6 => 1,
        7 => 2,
        _ => 0,
    };
    let extra_rate = match rate_code {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };

    let needed = 4 + length + extra_block + extra_rate + 1;
    if bytes.len() < needed {
        return Ok(None);
    }

    let mask = match length {
        1 => 0x7F,
        7 => 0,
        _ => 0xFF >> (length + 1),
    };

    let mut number = u64::from(bytes[4] & mask);
    for &byte in &bytes[5..4 + length] {
        if byte & 0xC0 != 0x80 {
            return Err(Error::Frame);
        }
        number = (number << 6) | u64::from(byte & 0x3F);
    }

    let minimum = [0, 0, 0x80, 0x800, 0x10000, 0x200000, 0x4000000, 0x80000000][length];
    if number < minimum {
        return Err(Error::Frame);
    }

    let mut offset = 4 + length;
    let block = match block_code {
        1 => 192,
        2..=5 => 576 << (block_code - 2),
        6 | 7 => {
            let value = metadata::read_big_endian(&bytes[offset..offset + extra_block]) as u32 + 1;
            offset += extra_block;
            value
        }
        _ => 256 << (block_code - 8),
    };

    if block > 65535 {
        return Err(Error::Frame);
    }

    let rate = match rate_code {
        0 => stream.sample_rate,
        1..=11 => [
            0, 88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
        ][usize::from(rate_code)],
        _ => {
            metadata::read_big_endian(&bytes[offset..offset + extra_rate]) as u32
                * match rate_code {
                    12 => 1000,
                    14 => 10,
                    _ => 1,
                }
        }
    };

    if bytes.iter().fold(0, |checksum, &byte| crc8(checksum, byte)) != 0 {
        return Err(Error::HeaderCrc);
    }

    let depth = [stream.bits_per_sample, 8, 12, 0, 16, 20, 24, 32][usize::from(depth_code)];

    Ok(Some(Header {
        information: FrameInfo {
            sample_rate: rate,
            channels: if assignment <= 7 { assignment + 1 } else { 2 },
            bits_per_sample: depth,
            block_size: block as u16,
            sample_number: 0,
        },
        assignment,
        variable,
        number,
    }))
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::*;

    /// Create valid properties for header tests.
    fn stream_information() -> StreamInfo {
        StreamInfo {
            min_block_size: 16,
            max_block_size: 65535,
            min_frame_size: 0,
            max_frame_size: 0,
            sample_rate: 48000,
            channels: 1,
            bits_per_sample: 16,
            total_samples: 0,
            md5: [0; 16],
        }
    }

    /// Append a header CRC to test bytes.
    fn finish_header(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes.push(bytes.iter().fold(0, |checksum, &byte| crc8(checksum, byte)));
        bytes
    }

    /// Check extended numbers without decoding the preceding audio.
    #[test]
    fn parses_extended_numbers_and_rejects_overlong_encodings() {
        for (encoded, expected) in [
            (&[0x00][..], 0),
            (&[0x7F][..], 0x7F),
            (&[0xC2, 0x80][..], 0x80),
            (&[0xDF, 0xBF][..], 0x7FF),
            (&[0xE0, 0xA0, 0x80][..], 0x800),
            (&[0xEF, 0xBF, 0xBF][..], 0xFFFF),
            (&[0xF0, 0x90, 0x80, 0x80][..], 0x10000),
            (&[0xF7, 0xBF, 0xBF, 0xBF][..], 0x1FFFFF),
            (&[0xF8, 0x88, 0x80, 0x80, 0x80][..], 0x200000),
            (&[0xFB, 0xBF, 0xBF, 0xBF, 0xBF][..], 0x3FFFFFF),
            (&[0xFC, 0x84, 0x80, 0x80, 0x80, 0x80][..], 0x4000000),
            (&[0xFD, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF][..], 0x7FFFFFFF),
            (&[0xFE, 0x82, 0x80, 0x80, 0x80, 0x80, 0x80][..], 0x80000000),
            (&[0xFE, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF][..], 0xFFFFFFFFF),
        ] {
            let mut bytes = vec![0xFF, 0xF9, 0x10, 0];
            bytes.extend_from_slice(encoded);
            let bytes = finish_header(bytes);
            let header = parse_header(&bytes, stream_information()).unwrap().unwrap();
            assert_eq!(header.number, expected);

            for length in 0..bytes.len() {
                assert!(
                    parse_header(&bytes[..length], stream_information())
                        .unwrap()
                        .is_none()
                );
            }

            if encoded.len() == 7 {
                let mut fixed = bytes.clone();
                fixed[1] = 0xF8;
                assert_eq!(
                    parse_header(&fixed, stream_information()).unwrap_err(),
                    Error::Frame
                );
            }
        }

        for encoded in [
            &[0x80][..],
            &[0xC0, 0x80],
            &[0xC1, 0xBF],
            &[0xC2, 0x7F],
            &[0xE0, 0x9F, 0xBF],
            &[0xF0, 0x8F, 0xBF, 0xBF],
            &[0xF8, 0x87, 0xBF, 0xBF, 0xBF],
            &[0xFC, 0x83, 0xBF, 0xBF, 0xBF, 0xBF],
            &[0xFE, 0x81, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF],
            &[0xFF],
        ] {
            let mut bytes = vec![0xFF, 0xF9, 0x10, 0];
            bytes.extend_from_slice(encoded);
            assert_eq!(
                parse_header(&finish_header(bytes), stream_information()).unwrap_err(),
                Error::Frame
            );
        }
    }

    /// Reject reserved and forbidden header fields.
    #[test]
    fn rejects_invalid_header_fields() {
        for prefix in [
            [0xFE, 0xF8, 0x10, 0],
            [0xFF, 0xFA, 0x10, 0],
            [0xFF, 0xF8, 0x00, 0],
            [0xFF, 0xF8, 0x1F, 0],
            [0xFF, 0xF8, 0x10, 1],
            [0xFF, 0xF8, 0x10, 6],
            [0xFF, 0xF8, 0x10, 0xB0],
        ] {
            let mut bytes = prefix.to_vec();
            bytes.push(0);
            assert!(parse_header(&finish_header(bytes), stream_information()).is_err());
        }

        let bytes = finish_header(vec![0xFF, 0xF8, 0x70, 0, 0, 0xFF, 0xFF]);
        assert_eq!(
            parse_header(&bytes, stream_information()).unwrap_err(),
            Error::Frame
        );
    }

    /// Reuse buffers when the next frame has the same dimensions.
    #[test]
    fn reuses_sample_buffers() {
        let mut decoder = FlacDecoder::new();
        decoder.information = Some(stream_information());
        let header = Header {
            information: FrameInfo {
                sample_rate: 48000,
                channels: 8,
                bits_per_sample: 32,
                block_size: 65535,
                sample_number: 0,
            },
            assignment: 7,
            variable: true,
            number: 0,
        };
        decoder.start_frame(header).unwrap();
        let work_pointer = decoder.working_samples.as_ptr();
        let output_pointer = decoder.output_samples.as_ptr();
        decoder.start_frame(header).unwrap();

        assert_eq!(work_pointer, decoder.working_samples.as_ptr());
        assert_eq!(output_pointer, decoder.output_samples.as_ptr());
    }

    /// Compare word lookahead with the byte reader and exact committed state.
    #[test]
    fn rice_runs_preserve_bit_crc_and_limit_boundaries() {
        let input: [u8; 257] = core::array::from_fn(|index| (index * 179 + 53) as u8);
        for parameter in 0..=30 {
            for count in 0..8 {
                for available in [0, 1, 7, 8, 9, 15, 16, 31, 64, 128, 257] {
                    for requested in [0, 1, 2, 7, 32, 65] {
                        let initial = || Bits {
                            value: 0x55 & ((1 << count) - 1),
                            count,
                            frame: true,
                            checksum: 0x1234,
                            bytes: 1,
                            limit: Some(available as u64 + 1),
                        };
                        let mut fast = initial();
                        let mut slow = initial();
                        let mut fast_offset = 0;
                        let mut slow_offset = 0;
                        let mut output = [0; 65];
                        let result = fast.rice_run(
                            parameter,
                            &mut output[..requested],
                            &input,
                            &mut fast_offset,
                        );
                        let mut failed = false;
                        let decoded = match result {
                            Ok(decoded) => decoded,
                            Err(Error::SampleRange) => requested,
                            other => panic!("unexpected result: {other:?}"),
                        };

                        for actual in &output[..decoded] {
                            let mut quotient = 0;
                            match slow.unary(
                                &mut quotient,
                                0xFFFFFFFE >> parameter,
                                &input,
                                &mut slow_offset,
                            ) {
                                Ok(true) => {}
                                Err(Error::SampleRange) => {
                                    failed = true;
                                    break;
                                }
                                other => panic!("unexpected unary result: {other:?}"),
                            }
                            let remainder = slow
                                .read(parameter, &input, &mut slow_offset)
                                .unwrap()
                                .unwrap();
                            let folded = (quotient << parameter) | remainder;
                            if folded > 0xFFFFFFFE {
                                failed = true;
                                break;
                            }
                            if result.is_ok() {
                                assert_eq!(
                                    *actual,
                                    ((folded >> 1) as i64) ^ -((folded & 1) as i64)
                                );
                            }
                        }

                        assert_eq!(failed, result.is_err());
                        if result.is_ok() {
                            assert_eq!(fast_offset, slow_offset);
                            assert_eq!(fast.value, slow.value);
                            assert_eq!(fast.count, slow.count);
                            assert_eq!(fast.bytes, slow.bytes);
                            assert_eq!(fast.checksum, slow.checksum);
                        }
                    }
                }
            }
        }
    }

    /// Check full-word codes and rollback when a unary code exceeds lookahead.
    #[test]
    fn rice_runs_handle_word_boundaries_and_long_codes() {
        for prefix in 0..8 {
            for parameter in 0..=30 {
                for quotient in [0, 1, 31, 32, 63, 64, 65, 100] {
                    let mut input = [0; 32];
                    let terminator = usize::from(prefix) + quotient;
                    input[terminator / 8] = 1 << (7 - terminator % 8);
                    let initial = || Bits {
                        frame: true,
                        ..Bits::default()
                    };
                    let mut fast = initial();
                    let mut slow = initial();
                    let mut fast_offset = 0;
                    let mut slow_offset = 0;
                    fast.read(prefix, &input, &mut fast_offset).unwrap();
                    slow.read(prefix, &input, &mut slow_offset).unwrap();
                    let mut output = [0];
                    let result = fast.rice_run(parameter, &mut output, &input, &mut fast_offset);

                    if result != Ok(0) {
                        let mut actual_quotient = 0;
                        let unary = slow.unary(
                            &mut actual_quotient,
                            0xFFFFFFFE >> parameter,
                            &input,
                            &mut slow_offset,
                        );
                        if unary == Err(Error::SampleRange) {
                            assert_eq!(result, Err(Error::SampleRange));
                            continue;
                        }
                        assert_eq!(unary, Ok(true));
                        let remainder = slow
                            .read(parameter, &input, &mut slow_offset)
                            .unwrap()
                            .unwrap();
                        let folded = (actual_quotient << parameter) | remainder;
                        assert_eq!(result, Ok(1));
                        assert_eq!(output[0], ((folded >> 1) as i64) ^ -((folded & 1) as i64));
                    }

                    assert_eq!(fast_offset, slow_offset);
                    assert_eq!(fast.value, slow.value);
                    assert_eq!(fast.count, slow.count);
                    assert_eq!(fast.bytes, slow.bytes);
                    assert_eq!(fast.checksum, slow.checksum);
                }
            }
        }
    }
}
