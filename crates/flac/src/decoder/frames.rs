//! Decoding of bare frames without a stream marker and metadata.

use super::{DecodeEvent, DecodedFrame, FlacDecoder, resize};
use crate::{Error, FrameProperties, StreamInfo};

/// Decodes FLAC frames that have no stream marker, no metadata, and no MD5.
///
/// Each call decodes one complete stream. The length of the output slices gives the number of
/// samples in the stream. A call depends only on its arguments, also after an error. The decoder
/// allocates its storage at creation.
///
/// Every frame must have a fixed block size, the declared properties, and the next frame number,
/// starting at zero. Every frame except the last must have the declared block size. A frame header
/// can omit the sample rate or the depth. The declared value then applies.
#[derive(Debug)]
pub struct FrameDecoder {
    decoder: FlacDecoder,
    properties: FrameProperties,
}

impl FrameDecoder {
    /// Create a decoder for streams with these properties.
    pub fn new(properties: FrameProperties) -> Result<Self, Error> {
        if !properties.are_valid() {
            return Err(Error::Configuration);
        }

        let mut decoder = FlacDecoder::new();
        let length = usize::from(properties.block_size) * usize::from(properties.channels);
        resize(&mut decoder.working_samples, length)?;
        resize(&mut decoder.output_samples, length)?;

        Ok(Self {
            decoder,
            properties,
        })
    }

    /// Decode one stream into planar PCM and return the exact number of bytes of its frames.
    ///
    /// All slices must have the same nonzero length. The input can hold any bytes after the last
    /// frame. The decoder ignores them. After an error the contents of the output are unspecified.
    pub fn decode(&mut self, input: &[u8], channels: &mut [&mut [i32]]) -> Result<usize, Error> {
        let samples = channels.first().map_or(0, |channel| channel.len());
        if channels.len() != usize::from(self.properties.channels)
            || channels.iter().any(|channel| channel.len() != samples)
        {
            return Err(Error::OutputShape);
        }

        self.decode_frames(input, samples, |start, frame| {
            for (output, channel) in channels.iter_mut().zip(frame.channels()) {
                output[start..start + channel.len()].copy_from_slice(channel);
            }
        })
    }

    /// Decode one stream into interleaved big-endian PCM and return the exact number of bytes of
    /// its frames.
    ///
    /// The declared depth must be 16 bits. The output must hold at least one sample for each
    /// channel, and only complete samples. The input can hold any bytes after the last frame. The
    /// decoder ignores them. After an error the contents of the output are unspecified.
    pub fn decode_big_endian(&mut self, input: &[u8], output: &mut [u8]) -> Result<usize, Error> {
        if self.properties.bits_per_sample != 16 {
            return Err(Error::Configuration);
        }

        let width = 2 * usize::from(self.properties.channels);
        if !output.len().is_multiple_of(width) {
            return Err(Error::OutputShape);
        }

        self.decode_frames(input, output.len() / width, |start, frame| {
            let length = usize::from(frame.information.block_size);
            store_big_endian(&frame, &mut output[start * width..(start + length) * width]);
        })
    }

    /// Decode a number of samples and pass each checked frame with its first sample to a function.
    fn decode_frames(
        &mut self,
        input: &[u8],
        samples: usize,
        mut store: impl FnMut(usize, DecodedFrame<'_>),
    ) -> Result<usize, Error> {
        if samples == 0 {
            return Err(Error::OutputShape);
        }

        self.decoder.restart_frames(StreamInfo {
            min_block_size: self.properties.block_size,
            max_block_size: self.properties.block_size,
            min_frame_size: 0,
            max_frame_size: 0,
            sample_rate: self.properties.sample_rate,
            channels: self.properties.channels,
            bits_per_sample: self.properties.bits_per_sample,
            total_samples: samples as u64,
            md5: [0; 16],
        });

        let mut consumed = 0;
        let mut decoded = 0;
        while decoded < samples {
            if consumed == input.len() {
                return Err(Error::Truncated);
            }

            let step = self.decoder.decode(&input[consumed..], true)?;
            consumed += step.consumed;
            match step.event {
                DecodeEvent::Frame(frame) => {
                    let start = decoded;
                    decoded += usize::from(frame.information.block_size);
                    store(start, frame);
                }
                DecodeEvent::NeedInput | DecodeEvent::Metadata(_) | DecodeEvent::End(_) => {
                    return Err(Error::InvalidState);
                }
            }
        }

        Ok(consumed)
    }
}

/// Write the samples of a 16-bit frame as interleaved big-endian bytes.
fn store_big_endian(frame: &DecodedFrame<'_>, output: &mut [u8]) {
    let channels = usize::from(frame.information.channels);
    if channels == 2 {
        let (left, right) = frame
            .samples
            .split_at(usize::from(frame.information.block_size));
        for ((bytes, &left), &right) in output
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(left)
            .zip(right)
        {
            let [left_high, left_low] = (left as i16).to_be_bytes();
            let [right_high, right_low] = (right as i16).to_be_bytes();
            *bytes = [left_high, left_low, right_high, right_low];
        }
    } else {
        for (index, channel) in frame.channels().enumerate() {
            for (bytes, &sample) in output.as_chunks_mut::<2>().0[index..]
                .iter_mut()
                .step_by(channels)
                .zip(channel)
            {
                *bytes = (sample as i16).to_be_bytes();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    /// Check that valid and damaged streams keep the storage of the decoder.
    #[test]
    fn streams_reuse_the_sample_buffers() {
        let properties = FrameProperties {
            sample_rate: 44100,
            channels: 2,
            bits_per_sample: 16,
            block_size: 2352,
        };
        let mut frames = vec![0; 20000];
        let pcm = [0x5A; 4 * 3000];
        let length = crate::FrameEncoder::new(properties, crate::Level::Balanced)
            .unwrap()
            .encode_big_endian(&pcm, &mut frames)
            .unwrap();

        let mut decoder = FrameDecoder::new(properties).unwrap();
        let storage = |decoder: &FrameDecoder| {
            let decoder = &decoder.decoder;
            (
                decoder.working_samples.as_ptr(),
                decoder.working_samples.capacity(),
                decoder.output_samples.as_ptr(),
                decoder.output_samples.capacity(),
                decoder.metadata.capacity(),
            )
        };
        let initial = storage(&decoder);
        assert_eq!(initial.4, 0);

        let mut output = [0; 4 * 3000];
        for end in [length, 0, length / 2, length, length - 1, length] {
            let result = decoder.decode_big_endian(&frames[..end], &mut output);
            assert_eq!(result.is_ok(), end == length);
            assert_eq!(storage(&decoder), initial);
        }
    }

    /// Reject a frame with a larger block before a change of the storage.
    #[test]
    fn oversized_blocks_allocate_nothing() {
        let mut properties = FrameProperties {
            sample_rate: 44100,
            channels: 1,
            bits_per_sample: 16,
            block_size: 65535,
        };
        let mut frames = vec![0; 1000];
        crate::FrameEncoder::new(properties, crate::Level::Balanced)
            .unwrap()
            .encode_big_endian(&vec![0; 2 * 65535], &mut frames)
            .unwrap();

        properties.block_size = 16;
        let mut decoder = FrameDecoder::new(properties).unwrap();
        let capacity = decoder.decoder.working_samples.capacity();
        assert_eq!(
            decoder.decode_big_endian(&frames, &mut vec![0; 2 * 65535]),
            Err(Error::Frame)
        );
        assert_eq!(decoder.decoder.working_samples.capacity(), capacity);
    }
}
