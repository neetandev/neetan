//! Incremental encoding of native streams, and encoding of bare frames.

mod bits;
mod frames;
mod search;

use alloc::vec::Vec;

use bits::Writer;
pub use frames::FrameEncoder;
use search::{Candidate, Search};

use crate::{
    Comment, FrameProperties, StreamInfo,
    checksum::{Md5, crc8, crc16_bytes},
};

/// The largest total sample count that STREAMINFO can store.
const MAX_SAMPLES: u64 = (1 << 36) - 1;

/// The largest fixed-block frame number.
const MAX_FRAME_NUMBER: u64 = (1 << 31) - 1;

/// The compression and encoding effort level.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Level {
    /// Balance compression with encoding speed.
    #[default]
    Balanced,
    /// Use more encoding effort to produce output no larger than Balanced. Trades decoding speed for compression ratio.
    Slow,
}

/// Audio properties and encoding options.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncoderConfig {
    /// Samples per second, from 1 through 1,048,575.
    pub sample_rate: u32,
    /// Planar channel count, from 1 through 8.
    pub channels: u8,
    /// Signed PCM depth, from 4 through 32.
    pub bits_per_sample: u8,
    /// Compression level. The default is Balanced.
    pub level: Level,
    /// Nominal samples per channel per frame, from 16 through 65,535.
    pub block_size: u16,
    /// Expected samples per channel. Zero cannot describe a valid stream.
    pub total_samples: Option<u64>,
}

impl EncoderConfig {
    /// Set required audio properties with the default encoding policy.
    pub const fn new(sample_rate: u32, channels: u8, bits_per_sample: u8) -> Self {
        Self {
            sample_rate,
            channels,
            bits_per_sample,
            level: Level::Balanced,
            block_size: 4096,
            total_samples: None,
        }
    }

    /// Check all fields before allocation.
    fn validate(self) -> Result<Self, EncoderError> {
        let properties = FrameProperties {
            sample_rate: self.sample_rate,
            channels: self.channels,
            bits_per_sample: self.bits_per_sample,
            block_size: self.block_size,
        };
        if !properties.are_valid() {
            return Err(EncoderError::Configuration);
        }

        if let Some(total) = self.total_samples
            && (total == 0
                || total > MAX_SAMPLES
                || (total - 1) / u64::from(self.block_size) > MAX_FRAME_NUMBER)
        {
            return Err(EncoderError::StreamLength);
        }

        Ok(self)
    }
}

/// An encoding failure. Stream errors terminate a [`FlacEncoder`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EncoderError {
    /// An audio property or block size is invalid, or the depth does not fit the input format.
    Configuration,
    /// Channel counts or slice lengths do not match.
    InputShape,
    /// A sample does not fit the declared signed depth.
    SampleRange,
    /// Storage allocation failed.
    Allocation,
    /// A comment or metadata length is invalid.
    Metadata,
    /// The stream failed or no longer accepts PCM.
    InvalidState,
    /// A sample count or frame number exceeds a format limit.
    StreamLength,
    /// Accepted samples differ from the declared total.
    SampleCount,
    /// The stream contains no samples.
    EmptyStream,
    /// The output slice is too small for the encoded frames.
    OutputTooSmall,
}

impl core::fmt::Display for EncoderError {
    /// Write a short error description.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Configuration => "invalid FLAC encoder configuration",
            Self::InputShape => "invalid planar PCM shape",
            Self::SampleRange => "PCM sample outside declared depth",
            Self::Allocation => "FLAC encoder allocation failed",
            Self::Metadata => "invalid FLAC encoder metadata",
            Self::InvalidState => "FLAC encoder no longer accepts this operation",
            Self::StreamLength => "FLAC stream length exceeds format limits",
            Self::SampleCount => "PCM count differs from declared total",
            Self::EmptyStream => "FLAC stream contains no samples",
            Self::OutputTooSmall => "output slice too small for the FLAC frames",
        })
    }
}

impl core::error::Error for EncoderError {}

/// Final statistics and the optional STREAMINFO replacement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FinishedStream {
    /// Final stream properties, including the PCM MD5.
    pub information: StreamInfo,
    /// The 34-byte STREAMINFO payload, without its metadata header.
    pub streaminfo_payload: [u8; 34],
    /// Payload offset from the native stream marker. This value is always 8.
    pub streaminfo_offset: u64,
    /// Total audio-frame bytes, excluding metadata.
    pub audio_bytes: u64,
    /// Number of encoded audio frames.
    pub frames: u64,
}

/// One encoder event. Output borrows reusable storage.
#[derive(Debug)]
pub enum EncodeEvent<'a> {
    /// Supply more PCM or call finish.
    NeedInput,
    /// Consume these bytes before the next mutable encoder operation.
    Output(&'a [u8]),
    /// All stream bytes were delivered.
    End(FinishedStream),
}

/// Input consumption and one encoder event.
#[derive(Debug)]
pub struct EncodeStep<'a> {
    /// Consumed samples of each channel.
    pub consumed: usize,
    /// The next output chunk or input request.
    pub event: EncodeEvent<'a>,
}

/// Stream lifecycle states.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Encoding,
    Finishing,
    Finished,
    Failed,
}

/// Counts and integrity state independent of search storage.
struct Statistics {
    accepted: u64,
    frames: u64,
    audio_bytes: u64,
    minimum_frame: u32,
    maximum_frame: u32,
    digest: Md5,
}

/// Reusable storage for one frame and its candidate searches.
struct Workspace {
    samples: Vec<i64>,
    candidates: Vec<Candidate>,
    search: Search,
    buffered: usize,
    digest_bytes: Vec<u8>,
}

/// A safe, incremental native FLAC encoder with bounded storage.
///
/// Drain each output event before the next call. Retry unconsumed PCM after an
/// output event with zero consumption. Call `finish` until it returns `End`.
pub struct FlacEncoder {
    config: EncoderConfig,
    statistics: Statistics,
    workspace: Workspace,
    output: Vec<u8>,
    initial_pending: bool,
    state: State,
    finished: Option<FinishedStream>,
}

impl FlacEncoder {
    /// Create an encoder with STREAMINFO as its only metadata block.
    pub fn new(config: EncoderConfig) -> Result<Self, EncoderError> {
        Self::construct(config, None)
    }

    /// Create an encoder with ordered Vorbis comments and a caller-supplied vendor.
    pub fn with_comments(
        config: EncoderConfig,
        vendor: &str,
        comments: &[Comment<'_>],
    ) -> Result<Self, EncoderError> {
        Self::construct(config, Some((vendor, comments)))
    }

    /// Validate metadata and allocate bounded frame storage.
    fn construct(
        config: EncoderConfig,
        comments: Option<(&str, &[Comment<'_>])>,
    ) -> Result<Self, EncoderError> {
        let config = config.validate()?;
        let mut output = Vec::new();

        let metadata_size = match comments {
            None => 0,
            Some((vendor, fields)) => {
                let mut length = 8usize
                    .checked_add(vendor.len())
                    .ok_or(EncoderError::Metadata)?;
                if fields.len() > u32::MAX as usize {
                    return Err(EncoderError::Metadata);
                }

                for field in fields {
                    if field.name.is_empty()
                        || !field
                            .name
                            .bytes()
                            .all(|byte| (0x20..=0x7D).contains(&byte) && byte != b'=')
                    {
                        return Err(EncoderError::Metadata);
                    }

                    length = length
                        .checked_add(5)
                        .and_then(|value| value.checked_add(field.name.len()))
                        .and_then(|value| value.checked_add(field.value.len()))
                        .ok_or(EncoderError::Metadata)?;
                }

                if length > 0xFF_FFFF {
                    return Err(EncoderError::Metadata);
                }

                length + 4
            }
        };

        let block_size = usize::from(config.block_size);
        let signals = if config.channels == 2 {
            4
        } else {
            usize::from(config.channels)
        };
        let maximum_frame = (block_size * 33 + 64) * usize::from(config.channels) / 8 + 64;
        reserve(&mut output, maximum_frame.max(42 + metadata_size))?;

        output.extend_from_slice(b"fLaC");
        output.extend_from_slice(&[if comments.is_none() { 0x80 } else { 0 }, 0, 0, 34]);
        output.extend_from_slice(&streaminfo_payload(information(config)));

        if let Some((vendor, fields)) = comments {
            output.push(0x84);
            output.extend_from_slice(&((metadata_size - 4) as u32).to_be_bytes()[1..]);
            output.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
            output.extend_from_slice(vendor.as_bytes());
            output.extend_from_slice(&(fields.len() as u32).to_le_bytes());

            for field in fields {
                output.extend_from_slice(
                    &((field.name.len() + field.value.len() + 1) as u32).to_le_bytes(),
                );
                output.extend_from_slice(field.name.as_bytes());
                output.push(b'=');
                output.extend_from_slice(field.value.as_bytes());
            }
        }

        let samples = buffer(block_size * signals)?;
        let mut candidates = Vec::new();
        reserve(&mut candidates, signals)?;
        for _ in 0..signals {
            candidates.push(Candidate::new(block_size)?);
        }

        Ok(Self {
            config,
            output,
            initial_pending: true,
            state: State::Encoding,
            finished: None,
            statistics: Statistics {
                accepted: 0,
                frames: 0,
                audio_bytes: 0,
                minimum_frame: u32::MAX,
                maximum_frame: 0,
                digest: Md5::new(),
            },
            workspace: Workspace {
                samples,
                candidates,
                search: Search::new(block_size)?,
                buffered: 0,
                digest_bytes: buffer(4096)?,
            },
        })
    }

    /// Accept planar PCM, or deliver pending metadata without consuming PCM.
    ///
    /// Validate only the accepted prefix's sample values. Any error terminates encoding.
    pub fn encode(&mut self, channels: &[&[i32]]) -> Result<EncodeStep<'_>, EncoderError> {
        if self.state != State::Encoding {
            return Err(EncoderError::InvalidState);
        }

        if self.initial_pending {
            self.initial_pending = false;
            return Ok(EncodeStep {
                consumed: 0,
                event: EncodeEvent::Output(&self.output),
            });
        }

        match self.accept(channels) {
            Ok((consumed, produced)) => Ok(EncodeStep {
                consumed,
                event: if produced {
                    EncodeEvent::Output(&self.output)
                } else {
                    EncodeEvent::NeedInput
                },
            }),
            Err(error) => {
                self.state = State::Failed;
                Err(error)
            }
        }
    }

    /// Validate an input prefix before changing PCM storage or integrity state.
    fn accept(&mut self, channels: &[&[i32]]) -> Result<(usize, bool), EncoderError> {
        if channels.len() != usize::from(self.config.channels)
            || channels
                .iter()
                .any(|channel| channel.len() != channels[0].len())
        {
            return Err(EncoderError::InputShape);
        }

        let block_size = usize::from(self.config.block_size);
        let consumed = channels[0].len().min(block_size - self.workspace.buffered);
        let total = self.statistics.accepted + consumed as u64;
        if total > MAX_SAMPLES || (consumed != 0 && self.statistics.frames > MAX_FRAME_NUMBER) {
            return Err(EncoderError::StreamLength);
        }
        if self
            .config
            .total_samples
            .is_some_and(|expected| total > expected)
        {
            return Err(EncoderError::SampleCount);
        }

        let bound = 1i64 << (self.config.bits_per_sample - 1);
        if channels.iter().any(|channel| {
            channel[..consumed]
                .iter()
                .any(|&sample| !(-bound..bound).contains(&i64::from(sample)))
        }) {
            return Err(EncoderError::SampleRange);
        }

        for (channel_index, channel) in channels.iter().enumerate() {
            let start = channel_index * block_size + self.workspace.buffered;
            for (destination, &sample) in self.workspace.samples[start..start + consumed]
                .iter_mut()
                .zip(&channel[..consumed])
            {
                *destination = i64::from(sample);
            }
        }

        let sample_bytes = usize::from(self.config.bits_per_sample.div_ceil(8));
        let batch_frames = self.workspace.digest_bytes.len() / (channels.len() * sample_bytes);
        for start in (0..consumed).step_by(batch_frames) {
            let end = (start + batch_frames).min(consumed);
            let mut used = 0;
            for index in start..end {
                for channel in channels {
                    self.workspace.digest_bytes[used..used + sample_bytes]
                        .copy_from_slice(&channel[index].to_le_bytes()[..sample_bytes]);
                    used += sample_bytes;
                }
            }
            self.statistics
                .digest
                .update(&self.workspace.digest_bytes[..used]);
        }

        self.statistics.accepted = total;
        self.workspace.buffered += consumed;

        if self.workspace.buffered == block_size {
            self.frame();
            Ok((consumed, true))
        } else {
            Ok((consumed, false))
        }
    }

    /// Drain final bytes and return statistics. Repeated completion emits no bytes.
    pub fn finish(&mut self) -> Result<EncodeEvent<'_>, EncoderError> {
        if self.state == State::Failed {
            return Err(EncoderError::InvalidState);
        }

        if let Some(finished) = self.finished {
            return Ok(EncodeEvent::End(finished));
        }

        self.state = State::Finishing;

        if self.initial_pending {
            self.initial_pending = false;
            return Ok(EncodeEvent::Output(&self.output));
        }

        let error = if self.statistics.accepted == 0 {
            Some(EncoderError::EmptyStream)
        } else if self
            .config
            .total_samples
            .is_some_and(|total| total != self.statistics.accepted)
        {
            Some(EncoderError::SampleCount)
        } else {
            None
        };
        if let Some(error) = error {
            self.state = State::Failed;
            return Err(error);
        }

        if self.workspace.buffered != 0 {
            self.frame();
            return Ok(EncodeEvent::Output(&self.output));
        }

        let mut information = information(self.config);
        information.total_samples = self.statistics.accepted;
        information.min_frame_size = self.statistics.minimum_frame;
        information.max_frame_size = self.statistics.maximum_frame;
        information.md5 = self.statistics.digest.clone().finish();

        let finished = FinishedStream {
            information,
            streaminfo_payload: streaminfo_payload(information),
            streaminfo_offset: 8,
            audio_bytes: self.statistics.audio_bytes,
            frames: self.statistics.frames,
        };

        self.finished = Some(finished);
        self.state = State::Finished;

        Ok(EncodeEvent::End(finished))
    }

    /// Search one block and serialize its cheapest complete frame.
    fn frame(&mut self) {
        let block_size = usize::from(self.config.block_size);
        let length = self.workspace.buffered;
        let workspace = &mut self.workspace;

        if self.config.channels == 2 {
            for index in 0..length {
                let left = workspace.samples[index];
                let right = workspace.samples[block_size + index];
                workspace.samples[2 * block_size + index] = (left + right) >> 1;
                workspace.samples[3 * block_size + index] = left - right;
            }
        }

        let mut analyses = [search::SignalAnalysis::default(); 8];
        for (index, analysis) in analyses[..workspace.candidates.len()]
            .iter_mut()
            .enumerate()
        {
            *analysis = search::SignalAnalysis::new(
                &workspace.samples[index * block_size..index * block_size + length],
            );
        }
        let mut searched = [true; 8];
        let mut assignments = [true; 4];
        if self.config.channels == 2 {
            let mut estimates = [0; 4];
            for (index, estimate) in estimates.iter_mut().enumerate() {
                *estimate = analyses[index]
                    .estimate(length, self.config.bits_per_sample + u8::from(index == 3));
            }
            let costs = [
                estimates[0] + estimates[1],
                estimates[0] + estimates[3],
                estimates[3] + estimates[1],
                estimates[2] + estimates[3],
            ];
            let minimum = *costs.iter().min().unwrap();
            searched.fill(false);
            for (index, (first, second)) in [(0, 1), (0, 3), (3, 1), (2, 3)].into_iter().enumerate()
            {
                assignments[index] = costs[index] <= minimum + minimum / 16 + 64;
                if assignments[index] {
                    searched[first] = true;
                    searched[second] = true;
                }
            }
        }
        workspace.search.windows(length);
        for index in 0..workspace.candidates.len() {
            if !searched[index] {
                continue;
            }
            let depth =
                self.config.bits_per_sample + u8::from(self.config.channels == 2 && index == 3);
            let samples = &workspace.samples[index * block_size..index * block_size + length];
            let duplicate = (0..index).find(|&previous| {
                searched[previous]
                    && !(self.config.channels == 2 && index == 3)
                    && workspace.samples[previous * block_size..previous * block_size + length]
                        == *samples
            });
            let (previous, current) = workspace.candidates.split_at_mut(index);
            if let Some(duplicate) = duplicate {
                current[0].copy_from(&previous[duplicate], length);
            } else {
                workspace.search.signal_prepared(
                    samples,
                    depth,
                    self.config.level,
                    &analyses[index],
                    &mut current[0],
                );
            }
        }

        let mut indices = [0usize, 1, 2, 3, 4, 5, 6, 7];
        let mut assignment = self.config.channels - 1;

        if self.config.channels == 2 {
            let mut best = (u64::MAX, u32::MAX);
            for (index, (code, first, second)) in [(1, 0, 1), (8, 0, 3), (9, 3, 1), (10, 2, 3)]
                .into_iter()
                .enumerate()
            {
                if !assignments[index] {
                    continue;
                }
                let candidates = &workspace.candidates;
                let cost = (candidates[first].cost + candidates[second].cost).div_ceil(8);
                let complexity = candidates[first].complexity() + candidates[second].complexity();

                if (cost, complexity) < best {
                    best = (cost, complexity);
                    assignment = code;
                    indices[0] = first;
                    indices[1] = second;
                }
            }
        }

        self.output.clear();
        header(
            &mut self.output,
            self.config,
            length,
            self.statistics.frames,
            assignment,
        );

        let header_bytes = self.output.len();
        let mut predicted_bits = 0;
        let mut writer = Writer::new(&mut self.output);

        for &index in &indices[..usize::from(self.config.channels)] {
            let candidate = &workspace.candidates[index];
            predicted_bits += candidate.cost;
            workspace.search.write(
                candidate,
                &workspace.samples[index * block_size..index * block_size + length],
                &mut writer,
            );
        }

        writer.align();
        let checksum = crc16_bytes(0, &self.output);
        self.output.extend_from_slice(&checksum.to_be_bytes());

        debug_assert_eq!(
            self.output.len() as u64,
            header_bytes as u64 + predicted_bits.div_ceil(8) + 2
        );

        let bytes = self.output.len() as u32;
        self.statistics.minimum_frame = self.statistics.minimum_frame.min(bytes);
        self.statistics.maximum_frame = self.statistics.maximum_frame.max(bytes);
        self.statistics.audio_bytes += u64::from(bytes);
        self.statistics.frames += 1;
        workspace.buffered = 0;
    }
}

/// Reserve storage without an infallible allocator call.
fn reserve<T>(values: &mut Vec<T>, additional: usize) -> Result<(), EncoderError> {
    values
        .try_reserve_exact(additional)
        .map_err(|_| EncoderError::Allocation)
}

/// Allocate initialized heap storage through a fallible reservation.
fn buffer<T: Default + Clone>(length: usize) -> Result<Vec<T>, EncoderError> {
    let mut values = Vec::new();
    reserve(&mut values, length)?;
    values.resize(length, T::default());

    Ok(values)
}

/// Construct the initial stream properties.
fn information(config: EncoderConfig) -> StreamInfo {
    StreamInfo {
        min_block_size: config.block_size,
        max_block_size: config.block_size,
        min_frame_size: 0,
        max_frame_size: 0,
        sample_rate: config.sample_rate,
        channels: config.channels,
        bits_per_sample: config.bits_per_sample,
        total_samples: config.total_samples.unwrap_or(0),
        md5: [0; 16],
    }
}

/// Serialize the fixed-length STREAMINFO payload.
fn streaminfo_payload(information: StreamInfo) -> [u8; 34] {
    let mut bytes = [0; 34];
    bytes[..2].copy_from_slice(&information.min_block_size.to_be_bytes());
    bytes[2..4].copy_from_slice(&information.max_block_size.to_be_bytes());
    bytes[4..7].copy_from_slice(&information.min_frame_size.to_be_bytes()[1..]);
    bytes[7..10].copy_from_slice(&information.max_frame_size.to_be_bytes()[1..]);

    let properties = (u64::from(information.sample_rate) << 44)
        | (u64::from(information.channels - 1) << 41)
        | (u64::from(information.bits_per_sample - 1) << 36)
        | information.total_samples;

    bytes[10..18].copy_from_slice(&properties.to_be_bytes());
    bytes[18..].copy_from_slice(&information.md5);

    bytes
}

/// Write a fixed-block header with compact fields and its CRC-8.
fn header(bytes: &mut Vec<u8>, config: EncoderConfig, length: usize, number: u64, assignment: u8) {
    let block_code = match length {
        192 => 1,
        576 => 2,
        1152 => 3,
        2304 => 4,
        4608 => 5,
        256 => 8,
        512 => 9,
        1024 => 10,
        2048 => 11,
        4096 => 12,
        8192 => 13,
        16384 => 14,
        32768 => 15,
        1..=256 => 6,
        _ => 7,
    };

    let rate_code = match config.sample_rate {
        88200 => 1,
        176400 => 2,
        192000 => 3,
        8000 => 4,
        16000 => 5,
        22050 => 6,
        24000 => 7,
        32000 => 8,
        44100 => 9,
        48000 => 10,
        96000 => 11,
        rate if rate.is_multiple_of(1000) && rate / 1000 <= 255 => 12,
        rate if rate <= 65535 => 13,
        rate if rate.is_multiple_of(10) && rate / 10 <= 65535 => 14,
        _ => 0,
    };

    let depth_code = match config.bits_per_sample {
        8 => 1,
        12 => 2,
        16 => 4,
        20 => 5,
        24 => 6,
        32 => 7,
        _ => 0,
    };

    bytes.extend_from_slice(&[
        0xFF,
        0xF8,
        (block_code << 4) | rate_code,
        (assignment << 4) | (depth_code << 1),
    ]);

    if number < 128 {
        bytes.push(number as u8);
    } else {
        let count = [11, 16, 21, 26, 31]
            .iter()
            .position(|&bits| number < 1 << bits)
            .unwrap_or(4)
            + 2;
        bytes.push((0xFFu16 << (8 - count)) as u8 | (number >> (6 * (count - 1))) as u8);
        for index in (0..count - 1).rev() {
            bytes.push(0x80 | ((number >> (6 * index)) & 63) as u8);
        }
    }

    match block_code {
        6 => bytes.push((length - 1) as u8),
        7 => bytes.extend_from_slice(&((length - 1) as u16).to_be_bytes()),
        _ => {}
    }

    match rate_code {
        12 => bytes.push((config.sample_rate / 1000) as u8),
        13 => bytes.extend_from_slice(&(config.sample_rate as u16).to_be_bytes()),
        14 => bytes.extend_from_slice(&((config.sample_rate / 10) as u16).to_be_bytes()),
        _ => {}
    }

    bytes.push(bytes.iter().fold(0, |checksum, &byte| crc8(checksum, byte)));
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// Check stable capacities through full frames and a final partial frame.
    #[test]
    fn encoding_reuses_initialized_storage() {
        for channels in [1, 2, 8] {
            for block_size in [16, 4096, 65535] {
                let mut config = EncoderConfig::new(48000, channels, 32);
                config.block_size = block_size;
                config.level = Level::Slow;
                let mut encoder = FlacEncoder::new(config).unwrap();
                let capacities = encoder.workspace.search.capacities();
                let output_capacity = encoder.output.capacity();
                let heap_bytes = encoder.workspace.search.storage_bytes()
                    + encoder.workspace.samples.capacity() * 8
                    + encoder.workspace.candidates.capacity() * core::mem::size_of::<Candidate>()
                    + encoder
                        .workspace
                        .candidates
                        .iter()
                        .map(Candidate::storage_bytes)
                        .sum::<usize>()
                    + encoder.workspace.digest_bytes.capacity()
                    + output_capacity;
                std::println!(
                    "workspace: channels={channels}, block={block_size}, heap_bytes={heap_bytes}"
                );
                let samples: Vec<_> = (0..usize::from(block_size) + 3)
                    .map(|index| if index % 2 == 0 { i32::MIN } else { i32::MAX })
                    .collect();
                let mut consumed = 0;
                while consumed < samples.len() {
                    let planar = [&samples[consumed..]; 8];
                    consumed += encoder
                        .encode(&planar[..usize::from(channels)])
                        .unwrap()
                        .consumed;
                }
                loop {
                    if matches!(encoder.finish().unwrap(), EncodeEvent::End(_)) {
                        break;
                    }
                }
                assert_eq!(encoder.workspace.search.capacities(), capacities);
                assert_eq!(encoder.output.capacity(), output_capacity);
            }
        }
    }

    /// Check fallible capacity handling without allocating an impossible buffer.
    #[test]
    fn allocation_failure_is_explicit() {
        assert!(matches!(
            buffer::<u64>(usize::MAX),
            Err(EncoderError::Allocation)
        ));
    }

    /// Check frame and sample limits without encoding a stream of that length.
    #[test]
    fn checks_stream_limits_before_accepting_samples() {
        let config = EncoderConfig::new(48000, 1, 16);
        let mut encoder = FlacEncoder::new(config).unwrap();
        encoder.encode(&[]).unwrap();
        encoder.statistics.accepted = MAX_SAMPLES;
        assert!(matches!(
            encoder.encode(&[&[0]]),
            Err(EncoderError::StreamLength)
        ));
        assert_eq!(encoder.statistics.accepted, MAX_SAMPLES);

        let mut encoder = FlacEncoder::new(config).unwrap();
        encoder.encode(&[]).unwrap();
        encoder.statistics.frames = MAX_FRAME_NUMBER + 1;
        assert!(matches!(
            encoder.encode(&[&[0]]),
            Err(EncoderError::StreamLength)
        ));
        assert_eq!(encoder.statistics.accepted, 0);
    }
}
