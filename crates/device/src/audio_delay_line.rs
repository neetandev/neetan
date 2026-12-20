//! Fixed delay line for interleaved stereo audio.
//!
//! The line aligns a source rendered at the output rate with a source that
//! passes through a resampler.

/// Number of interleaved output channels.
const CHANNELS: usize = 2;

save_state::runtime_state! {
/// Stereo delay line with a constant length.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioDelayLine {
    samples: Vec<f32>,
    position: usize,
}}

impl AudioDelayLine {
    /// Creates a silent line that delays its input by `frames` output frames.
    pub fn new(frames: usize) -> Self {
        Self {
            samples: vec![0.0; frames * CHANNELS],
            position: 0,
        }
    }

    /// Delays the interleaved stereo `samples` in place.
    pub fn process(&mut self, samples: &mut [f32]) {
        if self.samples.is_empty() {
            return;
        }
        for sample in samples {
            core::mem::swap(sample, &mut self.samples[self.position]);
            self.position += 1;
            if self.position == self.samples.len() {
                self.position = 0;
            }
        }
    }

    /// Captures the delayed samples.
    pub fn capture_state(&self) -> Self {
        self.clone()
    }

    /// Restores the delayed samples of a line with the same length.
    pub fn restore_state(&mut self, state: Self) -> Result<(), save_state::StateValidationError> {
        if state.samples.len() != self.samples.len() || state.position >= state.samples.len().max(1)
        {
            return Err(save_state::StateValidationError::new(
                "audio delay line state is invalid",
            ));
        }
        *self = state;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_of_any_size_keep_the_same_delay() {
        let mut line = AudioDelayLine::new(3);
        let mut output: Vec<f32> = (1..=20).map(|value| value as f32).collect();
        let (first, rest) = output.split_at_mut(2);
        let (second, third) = rest.split_at_mut(10);
        line.process(first);
        line.process(second);
        line.process(&mut []);
        line.process(third);
        let expected: Vec<f32> = core::iter::repeat_n(0.0, 6)
            .chain((1..=14).map(|value| value as f32))
            .collect();
        assert_eq!(output, expected);
    }

    #[test]
    fn empty_line_passes_the_input() {
        let mut line = AudioDelayLine::new(0);
        let mut output = [1.0, 2.0];
        line.process(&mut output);
        assert_eq!(output, [1.0, 2.0]);
    }

    #[test]
    fn restore_rejects_another_length() {
        let mut line = AudioDelayLine::new(2);
        assert!(line.restore_state(AudioDelayLine::new(3)).is_err());
        assert!(line.restore_state(AudioDelayLine::new(2)).is_ok());
    }
}
