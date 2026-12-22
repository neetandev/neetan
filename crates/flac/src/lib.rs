//! A safe, portable, dependency-free encoder and decoder for FLAC (RFC 9639).
//!
//! [`FlacDecoder`] and [`FlacEncoder`] process native streams. A native stream holds the `fLaC`
//! marker, a STREAMINFO block with an MD5 of the PCM, optional metadata, and the frames. Both
//! types accept incremental input and return borrowed output from reusable storage.
//!
//! [`FrameDecoder`] and [`FrameEncoder`] process bare frames. These streams hold neither the audio
//! properties nor their length. The caller declares both. The CRCs of each frame protect the data.
//!
//! # Decoding
//!
//! Feed arbitrary byte chunks to [`FlacDecoder::decode`], retaining the unconsumed
//! suffix after each event.
//!
//! ```
//! use flac::{DecodeEvent, Error, FlacDecoder};
//!
//! fn decode_file(bytes: &[u8]) -> Result<u64, Error> {
//!     let mut decoder = FlacDecoder::new();
//!     let mut remaining = bytes;
//!     let mut samples = 0;
//!     loop {
//!         // This slice ends at EOF, even when an event consumes only a prefix.
//!         let step = decoder.decode(remaining, true)?;
//!         remaining = &remaining[step.consumed..];
//!         match step.event {
//!             DecodeEvent::Frame(frame) => {
//!                 samples += u64::from(frame.information.block_size);
//!                 let left = frame.channel(0).unwrap();
//!                 // Process or copy `left` before calling decode again.
//!                 assert_eq!(left.len(), usize::from(frame.information.block_size));
//!             }
//!             DecodeEvent::End(_) => return Ok(samples),
//!             DecodeEvent::Metadata(_) => {}
//!             DecodeEvent::NeedInput => unreachable!("EOF was supplied"),
//!         }
//!     }
//! }
//! ```
//!
//! # Encoding
//!
//! Supply planar PCM to [`FlacEncoder::encode`]. Advance each channel by the
//! returned sample count. Consume each output chunk before the next call.
//! Call [`FlacEncoder::finish`] until it returns [`EncodeEvent::End`].
//!
//! ```
//! use flac::{EncodeEvent, EncoderConfig, EncoderError, FlacEncoder};
//!
//! fn encode_mono(samples: &[i32]) -> Result<Vec<u8>, EncoderError> {
//!     let mut encoder = FlacEncoder::new(EncoderConfig::new(48000, 1, 16))?;
//!     let mut remaining = samples;
//!     let mut output = Vec::new();
//!
//!     while !remaining.is_empty() {
//!         let step = encoder.encode(&[remaining])?;
//!         remaining = &remaining[step.consumed..];
//!         if let EncodeEvent::Output(bytes) = step.event {
//!             output.extend_from_slice(bytes);
//!         }
//!     }
//!
//!     loop {
//!         match encoder.finish()? {
//!             EncodeEvent::Output(bytes) => output.extend_from_slice(bytes),
//!             EncodeEvent::End(finished) => {
//!                 output[8..42].copy_from_slice(&finished.streaminfo_payload);
//!                 return Ok(output);
//!             }
//!             EncodeEvent::NeedInput => unreachable!(),
//!         }
//!     }
//! }
//!
//! assert!(encode_mono(&[0; 19]).is_ok());
//! ```
//!
//! # Bare frames
//!
//! One value processes any number of independent streams. Each call takes one complete stream. The
//! decoder returns the exact length of the frames, and other data can follow them.
//!
//! ```
//! use flac::{FrameDecoder, FrameEncoder, FrameProperties, Level};
//!
//! let properties = FrameProperties {
//!     sample_rate: 44100,
//!     channels: 2,
//!     bits_per_sample: 16,
//!     block_size: 2352,
//! };
//! let pcm = [0x12; 18816];
//! let mut stream = [0xFF; 18816];
//!
//! let mut encoder = FrameEncoder::new(properties, Level::Balanced).unwrap();
//! let length = encoder.encode_big_endian(&pcm, &mut stream).unwrap();
//!
//! let mut decoder = FrameDecoder::new(properties).unwrap();
//! let mut output = [0; 18816];
//! assert_eq!(decoder.decode_big_endian(&stream, &mut output), Ok(length));
//! assert_eq!(output, pcm);
//! ```
//!
//! # License
//!
//! This crate is available under the 0BSD license.

#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

mod checksum;
mod decoder;
mod encoder;
mod metadata;

pub use decoder::{
    DecodeEvent, DecodeStep, DecodedFrame, DecoderLimits, FlacDecoder, FrameDecoder, FrameInfo,
    Integrity, Md5Status,
};
pub use encoder::{
    EncodeEvent, EncodeStep, EncoderConfig, EncoderError, FinishedStream, FlacEncoder,
    FrameEncoder, Level,
};
pub use metadata::{
    Application, Comment, Comments, CueIndex, CueSheet, CueTrack, Metadata, Picture, SeekPoint,
    SeekTable, StreamInfo,
};

/// The declared audio properties of a stream of bare frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameProperties {
    /// Samples per second, from 1 through 1,048,575.
    pub sample_rate: u32,
    /// Channel count, from 1 through 8.
    pub channels: u8,
    /// Signed PCM depth, from 4 through 32.
    pub bits_per_sample: u8,
    /// Samples per channel in every frame except the last, from 16 through 65,535.
    pub block_size: u16,
}

impl FrameProperties {
    /// Check all fields against the limits of the format.
    fn are_valid(self) -> bool {
        (1..=1_048_575).contains(&self.sample_rate)
            && (1..=8).contains(&self.channels)
            && (4..=32).contains(&self.bits_per_sample)
            && self.block_size >= 16
    }
}

/// A decoding failure. An error terminates a [`FlacDecoder`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Error {
    /// The native FLAC signature is absent.
    NotFlac,
    /// Input ended inside a required structure, or contained no audio frames.
    Truncated,
    /// A metadata block violates RFC 9639.
    Metadata,
    /// A frame header, sequence, or declared stream bound is invalid.
    Frame,
    /// The stream uses a reserved encoding method.
    Unsupported,
    /// A subframe's coding parameters are invalid.
    Subframe,
    /// A reconstructed sample or residual is outside the allowed range.
    SampleRange,
    /// The frame header CRC-8 does not match.
    HeaderCrc,
    /// The frame CRC-16 does not match.
    FrameCrc,
    /// The STREAMINFO MD5 does not match the decoded PCM.
    Md5Mismatch,
    /// The decoded sample count differs from the declared count.
    SampleCount,
    /// A caller-configured resource limit was exceeded.
    ResourceLimit,
    /// A buffer allocation could not be satisfied.
    Allocation,
    /// The decoder previously failed, or more input was supplied after EOF.
    InvalidState,
    /// A declared audio property is invalid, or its depth does not fit the output format.
    Configuration,
    /// The output has no samples, or its channel count or slice lengths do not match.
    OutputShape,
}

impl core::fmt::Display for Error {
    /// Write a short description of the error.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::NotFlac => "missing native FLAC signature",
            Self::Truncated => "incomplete FLAC stream",
            Self::Metadata => "invalid FLAC metadata",
            Self::Frame => "invalid FLAC frame or stream bounds",
            Self::Unsupported => "reserved FLAC encoding is unsupported",
            Self::Subframe => "invalid FLAC subframe",
            Self::SampleRange => "FLAC sample or residual out of range",
            Self::HeaderCrc => "FLAC header CRC mismatch",
            Self::FrameCrc => "FLAC frame CRC mismatch",
            Self::Md5Mismatch => "FLAC PCM MD5 mismatch",
            Self::SampleCount => "FLAC sample count mismatch",
            Self::ResourceLimit => "FLAC decoding resource limit exceeded",
            Self::Allocation => "FLAC buffer allocation failed",
            Self::InvalidState => "FLAC decoder is no longer accepting input",
            Self::Configuration => "invalid FLAC decoder configuration",
            Self::OutputShape => "invalid PCM output shape",
        })
    }
}

impl core::error::Error for Error {}
