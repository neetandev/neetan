//! D/A converter of the DSP.
//!
//! # Time of the samples
//!
//! The first transfer after a reset starts the converter clock. The first sample follows one period
//! later. The clock then runs until the next reset, also while no transfer is active. A later
//! transfer continues on the same clock. Each tick takes one sample frame. A tick without new data
//! repeats the last frame. A new rate applies after the present period.
//!
//! # Direct output
//!
//! A program can write single levels without a transfer. The level changes at the CPU cycle of the
//! write and holds until the next frame of a transfer or the next write.

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, LevelLog, OutputTime, Rate, SampleFrame, SampleStream, StereoMixer};

use super::{
    LARGEST_FRAME_BYTES, dma_format_bytes_per_sample, dma_format_is_16bit, dma_format_is_signed,
    dma_format_is_stereo,
};

/// Sample frames that wait for the end of a block without an allocation.
const RESERVED_FRAMES: usize = 8192;

save_state::runtime_state! {
/// D/A converter of the DSP with its waiting sound.
#[derive(Debug, Clone)]
pub(super) struct DspConverter {
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
    stream: SampleStream<[f32; 2]>,
    /// Whether the converter clock runs.
    is_running: bool,
    /// Last sample frame.
    frame: [f32; 2],
    /// First bytes of the next sample frame.
    frame_data: [u8; LARGEST_FRAME_BYTES],
    /// Number of bytes in `frame_data`.
    frame_data_length: u8,
    /// Level of the direct output.
    direct_level: f32,
    /// Changes of the direct output.
    direct_log: LevelLog<[f32; 2]>,
    /// Gain of the left and the right side.
    gain: [f32; 2],
}}

impl DspConverter {
    /// Creates a stopped converter.
    pub(super) fn new(cycle_clock: Clock, rate: Rate) -> Self {
        Self {
            cycle_clock,
            stream: SampleStream::new(rate, cycle_clock.time(0), RESERVED_FRAMES),
            is_running: false,
            frame: [0.0; 2],
            frame_data: [0; LARGEST_FRAME_BYTES],
            frame_data_length: 0,
            direct_level: 0.0,
            direct_log: LevelLog::new(cycle_clock),
            gain: [0.0; 2],
        }
    }

    /// Checks the clocks, the levels and the incomplete frame of a saved converter.
    ///
    /// `rate` is the sample rate and `format` the DMA format of the saved DSP. A transfer takes
    /// `transfer_bytes` bytes at once.
    pub(super) fn validate_state(
        &self,
        state: &Self,
        rate: Rate,
        format: u8,
        transfer_bytes: usize,
    ) -> Result<(), StateValidationError> {
        state.stream.validate_state(&())?;
        self.direct_log.validate_state(&state.direct_log)?;
        if state.cycle_clock != self.cycle_clock
            || state.stream.rate() != rate
            || state.missing_bytes(format) == 0
            || !usize::from(state.frame_data_length).is_multiple_of(transfer_bytes)
            || !state.frame.is_finite()
            || !state.direct_level.is_finite()
            || !state.gain.is_finite()
        {
            return Err(StateValidationError::new("DSP converter is invalid"));
        }
        Ok(())
    }

    /// Replaces the state after its validation.
    pub(super) fn replace_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        self.stream.restore_state(state.stream)?;
        self.direct_log.restore_state(state.direct_log)?;
        self.is_running = state.is_running;
        self.frame = state.frame;
        self.frame_data = state.frame_data;
        self.frame_data_length = state.frame_data_length;
        self.direct_level = state.direct_level;
        self.gain = state.gain;
        Ok(())
    }

    /// Discards the first bytes of an incomplete sample frame.
    pub(super) fn discard_incomplete_frame(&mut self) {
        self.frame_data_length = 0;
    }

    /// Starts a stopped converter clock.
    pub(super) fn start(&mut self, current_cycle: u64) {
        if !self.is_running {
            let rate = self.stream.rate();
            let start = self.cycle_clock.time(current_cycle);
            self.stream
                .restart(rate, Clock::starting_at(rate, start).time(1));
            self.is_running = true;
        }
    }

    /// Stops the converter clock and sets the level 0.
    pub(super) fn reset(&mut self, current_cycle: u64) {
        self.is_running = false;
        self.frame = [0.0; 2];
        self.frame_data_length = 0;
        self.set_direct_level(0.0, current_cycle);
    }

    /// Changes the sample rate after the present period.
    pub(super) fn set_rate(&mut self, rate: Rate) {
        self.stream.set_rate(rate);
    }

    /// Changes the gain of the left and the right side.
    pub(super) fn set_gain(&mut self, gain: [f32; 2], current_cycle: u64) {
        if gain != self.gain {
            self.gain = gain;
            self.log_direct_level(current_cycle);
        }
    }

    /// Replaces the sound of the transfers by a direct level.
    pub(super) fn write_direct(&mut self, level: f32, current_cycle: u64) {
        self.frame = [0.0; 2];
        self.set_direct_level(level, current_cycle);
    }

    fn set_direct_level(&mut self, level: f32, current_cycle: u64) {
        if level != self.direct_level {
            self.direct_level = level;
            self.log_direct_level(current_cycle);
        }
    }

    fn log_direct_level(&mut self, current_cycle: u64) {
        self.direct_log
            .push(current_cycle, [self.direct_level; 2].scaled(self.gain));
    }

    /// Returns whether the clock has a tick without a sample up to `current_cycle`.
    pub(super) fn is_sample_due(&self, current_cycle: u64) -> bool {
        self.is_running
            && self
                .stream
                .due_samples(self.cycle_clock.time(current_cycle))
                > 0
    }

    /// First CPU cycle at or after the next tick.
    pub(super) fn next_sample_cycle(&self) -> u64 {
        self.cycle_clock
            .ticks_before(self.stream.next_sample_time())
    }

    /// Bytes that the next sample frame of `format` still needs.
    pub(super) fn missing_bytes(&self, format: u8) -> usize {
        let frame_bytes = dma_format_bytes_per_sample(format) as usize;
        frame_bytes.saturating_sub(usize::from(self.frame_data_length))
    }

    /// Makes the sample of the next tick from the next bytes of a transfer.
    ///
    /// An incomplete frame waits for its other bytes. The tick repeats the last frame then.
    pub(super) fn play(&mut self, format: u8, data: &[u8], current_cycle: u64) {
        for byte in data {
            self.frame_data[usize::from(self.frame_data_length)] = *byte;
            self.frame_data_length += 1;
        }
        if self.missing_bytes(format) == 0 {
            self.frame_data_length = 0;
            self.frame = decode_frame(format, self.frame_data);
            self.set_direct_level(0.0, current_cycle);
        }
        self.hold();
    }

    /// Makes the sample of the next tick from the last frame.
    pub(super) fn hold(&mut self) {
        self.stream.extend([self.frame.scaled(self.gain)]);
    }

    /// Makes the samples of all ticks up to `time` from the last frame.
    pub(super) fn hold_until(&mut self, time: OutputTime) {
        if self.is_running {
            self.stream.hold_until(time, self.frame.scaled(self.gain));
        }
    }

    /// Writes the sound before the end of the open block of `mixer`.
    pub(super) fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.stream.write(mixer, [gain; 2]);
        self.direct_log.write(mixer, [gain; 2]);
    }
}

/// Returns the levels of a sample frame in the DMA format `format`.
fn decode_frame(format: u8, data: [u8; LARGEST_FRAME_BYTES]) -> [f32; 2] {
    // The highest bit of a sample is the only difference between the signed and the unsigned code.
    let sign_flip = if dma_format_is_signed(format) {
        0x80
    } else {
        0x00
    };
    let samples = if dma_format_is_16bit(format) {
        let sample = |low, high| {
            let value = u16::from_le_bytes([low, high ^ sign_flip]);
            (f32::from(value) - 32_768.0) / 32_768.0
        };
        [sample(data[0], data[1]), sample(data[2], data[3])]
    } else {
        [data[0], data[1]].map(|byte| unsigned_level(byte ^ sign_flip))
    };
    if dma_format_is_stereo(format) {
        samples
    } else {
        [samples[0]; 2]
    }
}

/// Returns the level of an unsigned 8-bit sample.
pub(super) fn unsigned_level(sample: u8) -> f32 {
    (f32::from(sample) - 128.0) / 128.0
}

#[cfg(test)]
mod tests {
    use super::{
        super::{SB16_PLATFORM_ISA_AT, SB16_PLATFORM_PC98, SoundBlaster16},
        *,
    };

    const CPU_CLOCK_HZ: u32 = 8_000_000;

    /// Transfers all due sample frames up to `end`.
    fn transfer<const PLATFORM: u8>(sb16: &mut SoundBlaster16<PLATFORM>, end: u64) {
        while let Some(request) = sb16.dma_request(end) {
            sb16.complete_dma_request(&[0x40; 4][..request.byte_count], end);
        }
    }

    /// Checks which lengths of an incomplete frame a restore accepts and plays the accepted ones on
    /// in the same format and in all other formats.
    fn check_incomplete_frames<const PLATFORM: u8>(valid_lengths: [&[u8]; 4]) {
        for (format, valid_lengths) in (0..).zip(valid_lengths) {
            let frame_bytes = dma_format_bytes_per_sample(format) as usize;
            for length in 0..=5 {
                let mut target = SoundBlaster16::<PLATFORM>::new(CPU_CLOCK_HZ);
                let mut playing = SoundBlaster16::<PLATFORM>::new(CPU_CLOCK_HZ);
                playing.start_dma(format, 1_000, false, false, 0);
                let mut state = playing.capture_state();
                state.converter.frame_data_length = length;
                let is_valid = valid_lengths.contains(&length);
                let result = target.restore_state(state.clone());
                assert_eq!(result.is_ok(), is_valid, "format {format}, {length} bytes");
                if !is_valid {
                    continue;
                }
                let request = target.dma_request(100_000).unwrap();
                assert_eq!(request.byte_count, frame_bytes - usize::from(length));
                transfer(&mut target, 100_000);

                for new_format in 0..4 {
                    target.restore_state(state.clone()).unwrap();
                    target.start_dma(new_format, 1_000, false, false, 100_000);
                    let request = target.dma_request(200_000).unwrap();
                    let new_frame_bytes = dma_format_bytes_per_sample(new_format) as usize;
                    assert_eq!(request.byte_count, new_frame_bytes);
                    transfer(&mut target, 200_000);
                }
            }
        }
    }

    #[test]
    fn restore_accepts_only_incomplete_frames_of_the_format() {
        check_incomplete_frames::<SB16_PLATFORM_PC98>([&[0], &[0, 1], &[0, 1], &[0, 1, 2, 3]]);
        check_incomplete_frames::<SB16_PLATFORM_ISA_AT>([&[0], &[0, 1], &[0], &[0, 2]]);
    }
}
