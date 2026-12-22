//! Encoding of bare frames without a stream marker and metadata.

use super::{EncoderConfig, EncoderError, FlacEncoder, Level, MAX_FRAME_NUMBER};
use crate::FrameProperties;

/// Encodes FLAC frames without a stream marker, metadata, and MD5.
///
/// Each call encodes one complete stream with frame numbers that start at zero. Every frame except
/// the last has the declared block size. The output depends only on the arguments, also after an
/// error. The encoder allocates its storage at creation.
pub struct FrameEncoder {
    encoder: FlacEncoder,
}

impl FrameEncoder {
    /// Create an encoder for streams with these properties.
    pub fn new(properties: FrameProperties, level: Level) -> Result<Self, EncoderError> {
        FlacEncoder::new(EncoderConfig {
            sample_rate: properties.sample_rate,
            channels: properties.channels,
            bits_per_sample: properties.bits_per_sample,
            level,
            block_size: properties.block_size,
            total_samples: None,
        })
        .map(|encoder| Self { encoder })
    }

    /// Encode planar PCM as one stream at the start of the output and return its length.
    ///
    /// All channels must have the same nonzero length. After an error the contents of the output
    /// are unspecified.
    pub fn encode(
        &mut self,
        channels: &[&[i32]],
        output: &mut [u8],
    ) -> Result<usize, EncoderError> {
        let samples = channels.first().map_or(0, |channel| channel.len());
        if channels.len() != usize::from(self.encoder.config.channels)
            || channels.iter().any(|channel| channel.len() != samples)
        {
            return Err(EncoderError::InputShape);
        }

        let bound = 1i64 << (self.encoder.config.bits_per_sample - 1);
        if channels.iter().any(|channel| {
            channel
                .iter()
                .any(|&sample| !(-bound..bound).contains(&i64::from(sample)))
        }) {
            return Err(EncoderError::SampleRange);
        }

        self.encode_frames(samples, output, |start, index, block| {
            for (destination, &sample) in block.iter_mut().zip(&channels[index][start..]) {
                *destination = i64::from(sample);
            }
        })
    }

    /// Encode interleaved big-endian PCM as one stream at the start of the output and return its
    /// length.
    ///
    /// The declared depth must be 16 bits. The input must hold at least one sample for each
    /// channel, and only complete samples. After an error the contents of the output are
    /// unspecified.
    pub fn encode_big_endian(
        &mut self,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, EncoderError> {
        if self.encoder.config.bits_per_sample != 16 {
            return Err(EncoderError::Configuration);
        }

        let channels = usize::from(self.encoder.config.channels);
        if !input.len().is_multiple_of(2 * channels) {
            return Err(EncoderError::InputShape);
        }

        let input = input.as_chunks::<2>().0;
        self.encode_frames(input.len() / channels, output, |start, index, block| {
            for (destination, &bytes) in block
                .iter_mut()
                .zip(input[start * channels + index..].iter().step_by(channels))
            {
                *destination = i64::from(i16::from_be_bytes(bytes));
            }
        })
    }

    /// Encode a number of samples that a function loads by first sample and channel index.
    fn encode_frames(
        &mut self,
        samples: usize,
        output: &mut [u8],
        load: impl Fn(usize, usize, &mut [i64]),
    ) -> Result<usize, EncoderError> {
        if samples == 0 {
            return Err(EncoderError::EmptyStream);
        }

        let block_size = usize::from(self.encoder.config.block_size);
        if (samples as u64 - 1) / block_size as u64 > MAX_FRAME_NUMBER {
            return Err(EncoderError::StreamLength);
        }

        let mut written = 0;
        self.encoder.statistics.frames = 0;
        for start in (0..samples).step_by(block_size) {
            let length = block_size.min(samples - start);
            for (index, block) in self
                .encoder
                .workspace
                .samples
                .chunks_exact_mut(block_size)
                .take(usize::from(self.encoder.config.channels))
                .enumerate()
            {
                load(start, index, &mut block[..length]);
            }
            self.encoder.workspace.buffered = length;
            self.encoder.frame();

            let frame = &self.encoder.output;
            output
                .get_mut(written..written + frame.len())
                .ok_or(EncoderError::OutputTooSmall)?
                .copy_from_slice(frame);
            written += frame.len();
        }

        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    /// Check that streams and errors keep the storage of the encoder.
    #[test]
    fn streams_reuse_the_workspace() {
        let mut encoder = FrameEncoder::new(
            FrameProperties {
                sample_rate: 44100,
                channels: 2,
                bits_per_sample: 16,
                block_size: 2352,
            },
            Level::Slow,
        )
        .unwrap();
        let storage = |encoder: &FrameEncoder| {
            let encoder = &encoder.encoder;
            (
                encoder.workspace.search.capacities(),
                encoder.workspace.samples.capacity(),
                encoder.output.capacity(),
            )
        };
        let initial = storage(&encoder);

        let pcm = vec![0x5A; 4 * 3000];
        let mut output = vec![0; 20000];
        let length = encoder.encode_big_endian(&pcm, &mut output).unwrap();
        for end in [length, 0, length - 1, length] {
            let result = encoder.encode_big_endian(&pcm, &mut output[..end]);
            assert_eq!(result.is_ok(), end == length);
            assert_eq!(storage(&encoder), initial);
        }
    }
}
