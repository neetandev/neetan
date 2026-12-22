//! Log of samples and rate changes between two blocks.

use alloc::vec::Vec;

use save_state::{StateValidationError, ValidateState};

use crate::{Clock, OutputTime, Rate, SampleFrame, SampleSource, StereoMixer};

save_state::runtime_state! {
/// Change of the clock between two waiting samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClockChange {
    /// Number of waiting samples before the change.
    samples_before: u64,
    /// Clock after the change. Its first tick is the first sample after the change.
    clock: Clock,
}}

save_state::runtime_state! {
/// A [`SampleSource`] with a log of the samples and the rate changes after the last written block.
///
/// The log takes samples and rate changes at any time, also without an open block. Its clock gives
/// the time of the next sample. A rate change acts on the samples after it. Changes without a sample
/// between them act as one change.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleStream<Frame> {
    /// Clock of the samples since its last change.
    clock: Clock,
    /// Samples since the last change of the clock.
    made_samples: u64,
    /// Samples that wait for the end of the block.
    samples: Vec<Frame>,
    /// Changes of the clock between the waiting samples.
    changes: Vec<ClockChange>,
    source: SampleSource,
}}

impl<Frame: SampleFrame> SampleStream<Frame> {
    /// Creates a stream with its first sample at `first_sample`.
    ///
    /// The log has capacity for `reserved_samples` samples and as many rate changes. More of them in
    /// one block allocate memory.
    pub fn new(rate: Rate, first_sample: OutputTime, reserved_samples: usize) -> Self {
        Self {
            clock: Clock::starting_at(rate, first_sample),
            made_samples: 0,
            samples: Vec::with_capacity(reserved_samples),
            changes: Vec::with_capacity(reserved_samples),
            source: SampleSource::new(rate, first_sample),
        }
    }

    /// Rate of the next samples.
    pub const fn rate(&self) -> Rate {
        self.clock.rate()
    }

    /// Time of the next sample.
    pub fn next_sample_time(&self) -> OutputTime {
        self.clock.time(self.made_samples)
    }

    /// Time of the sample that follows the next `samples` samples.
    pub fn time_after(&self, samples: u64) -> OutputTime {
        self.clock.time(self.made_samples.saturating_add(samples))
    }

    /// Number of missing samples up to `time`, with a sample at this instant included.
    pub fn due_samples(&self, time: OutputTime) -> usize {
        let samples = self.clock.ticks_until(time);
        usize::try_from(samples.saturating_sub(self.made_samples)).unwrap_or(usize::MAX)
    }

    /// Adds the next samples.
    pub fn extend(&mut self, samples: impl IntoIterator<Item = Frame>) {
        let waiting_samples = self.samples.len();
        self.samples.extend(samples);
        self.made_samples += (self.samples.len() - waiting_samples) as u64;
    }

    /// Repeats `sample` for all missing samples up to `time`, with a sample at this instant included.
    pub fn hold_until(&mut self, time: OutputTime, sample: Frame) {
        self.extend(core::iter::repeat_n(sample, self.due_samples(time)));
    }

    /// Changes the distance of the samples. The next sample keeps its time.
    pub fn set_rate(&mut self, rate: Rate) {
        self.restart(rate, self.next_sample_time());
    }

    /// Changes the distance of the samples at `time`.
    ///
    /// The rest of the present period scales with the distance of the samples. A next sample at `time`
    /// or before it keeps its time.
    pub fn set_rate_at(&mut self, rate: Rate, time: OutputTime) {
        let clock =
            Clock::after_rate_change(rate, self.clock.rate(), self.next_sample_time(), time);
        self.restart(rate, clock.time(0));
    }

    /// Changes the rate and the time of the next sample.
    ///
    /// The stream is silent before `next_sample`. A gap shorter than one sample continues the level.
    pub fn restart(&mut self, rate: Rate, next_sample: OutputTime) {
        self.clock = Clock::starting_at(rate, next_sample);
        self.made_samples = 0;
        let change = ClockChange {
            samples_before: self.samples.len() as u64,
            clock: self.clock,
        };
        match self.changes.last_mut() {
            Some(last) if last.samples_before == change.samples_before => *last = change,
            _ => self.changes.push(change),
        }
    }

    /// Writes the samples before the end of the open block of `mixer` and removes them from the log.
    ///
    /// `gain` holds the gain of the left and the right channel.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: [f32; 2]) {
        let mut written = 0;
        let mut applied_changes = 0;
        loop {
            let change = self.changes.get(applied_changes).copied();
            let end = change.map_or(self.samples.len(), |change| change.samples_before as usize);
            let waiting = &self.samples[written..end];
            let count = self
                .source
                .samples_before(mixer.block_end())
                .min(waiting.len());
            Frame::write_samples(&mut self.source, mixer, gain, &waiting[..count]);
            written += count;
            let Some(change) = change.filter(|_| written == end) else {
                break;
            };
            self.source
                .set_rate(change.clock.rate(), change.clock.time(0));
            applied_changes += 1;
        }
        self.samples.drain(..written);
        self.changes.drain(..applied_changes);
        for change in &mut self.changes {
            change.samples_before -= written as u64;
        }
    }

    /// Replaces the state after its validation. The capacity for samples and changes stays the same.
    pub fn restore_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        state.validate_state(&())?;
        let capacity = [self.samples.capacity(), self.changes.capacity()];
        *self = state;
        self.samples
            .reserve(capacity[0].saturating_sub(self.samples.len()));
        self.changes
            .reserve(capacity[1].saturating_sub(self.changes.len()));
        Ok(())
    }
}

impl<Frame: SampleFrame> ValidateState for SampleStream<Frame> {
    fn validate_state(&self, context: &()) -> Result<(), StateValidationError> {
        self.source.validate_state(context)?;
        self.clock.validate_state(context)?;
        for change in &self.changes {
            change.clock.validate_state(context)?;
        }
        let is_current = match self.changes.last() {
            Some(change) => change.clock == self.clock,
            None => self.source.rate() == self.clock.rate(),
        };
        if !is_current {
            return Err(StateValidationError::new(
                "sample stream and its last rate change differ",
            ));
        }
        let waiting_samples = self.samples.len() as u64;
        let positions = self.changes.iter().map(|change| change.samples_before);
        if !positions.is_sorted()
            || self
                .changes
                .last()
                .is_some_and(|change| change.samples_before > waiting_samples)
        {
            return Err(StateValidationError::new(
                "rate changes are not in time order",
            ));
        }
        if !self.samples.iter().all(|sample| sample.is_finite()) {
            return Err(StateValidationError::new("sample is not finite"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use test_support::allocation::count_allocations;

    use super::*;

    const CYCLE_HERTZ: u32 = 7_987_200;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    const RATES: [Rate; 3] = [
        Rate::new(CYCLE_HERTZ, 144),
        Rate::new(CYCLE_HERTZ, 72),
        Rate::new(CYCLE_HERTZ, 48),
    ];
    const PERIODS: [u64; 3] = [144, 72, 48];
    const RESERVED_SAMPLES: usize = 512;

    fn new_stream() -> SampleStream<f32> {
        SampleStream::new(RATES[0], CYCLE_CLOCK.time(144), RESERVED_SAMPLES)
    }

    /// Adds the samples of a sawtooth up to `cycle`.
    fn play_until(stream: &mut SampleStream<f32>, cycle: u64) {
        let count = stream.due_samples(CYCLE_CLOCK.time(cycle));
        let first = stream.made_samples;
        stream.extend((first..first + count as u64).map(|sample| (sample % 16) as f32 / 16.0));
    }

    fn read_block(
        stream: &mut SampleStream<f32>,
        mixer: &mut StereoMixer,
        end_cycle: u64,
    ) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        stream.write(mixer, [0.5, 0.25]);
        let mut output = vec![0.0; 4_096];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Plays all rates with a change every 5000 cycles and blocks of `block_cycles`.
    fn play_rates(
        stream: &mut SampleStream<f32>,
        mixer: &mut StereoMixer,
        [start, end]: [u64; 2],
        block_cycles: u64,
    ) -> Vec<f32> {
        const STEP_CYCLES: u64 = 1_000;
        let mut output = Vec::new();
        let mut block_start = start;
        for cycle in (start + STEP_CYCLES..=end).step_by(STEP_CYCLES as usize) {
            while cycle - block_start > block_cycles {
                block_start += block_cycles;
                play_until(stream, block_start);
                output.extend(read_block(stream, mixer, block_start));
            }
            play_until(stream, cycle);
            if cycle % 5_000 == 0 {
                stream.set_rate(RATES[(cycle / 5_000 % 3) as usize]);
            }
        }
        play_until(stream, end);
        output.extend(read_block(stream, mixer, end));
        output
    }

    #[test]
    fn samples_keep_exact_times_over_random_rate_changes() {
        let mut mixer = StereoMixer::default();
        let mut stream = new_stream();
        let mut random = 1u64;
        let (mut cycle, mut next_sample, mut period) = (0, 144, 144);
        for _ in 0..20_000 {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            cycle += random >> 56;
            let due = stream.due_samples(CYCLE_CLOCK.time(cycle));
            let mut expected = 0;
            while next_sample <= cycle {
                next_sample += period;
                expected += 1;
            }
            assert_eq!(due, expected);
            play_until(&mut stream, cycle);
            let selection = (random >> 40) as usize % 3;
            stream.set_rate(RATES[selection]);
            period = PERIODS[selection];
            let time = stream.next_sample_time();
            assert_eq!(CYCLE_CLOCK.ticks_before(time), next_sample);
            assert_eq!(CYCLE_CLOCK.ticks_until(time), next_sample + 1);
            if random >> 32 & 31 == 0 {
                read_block(&mut stream, &mut mixer, cycle);
                assert!(stream.samples.len() <= 1);
                let written = CYCLE_CLOCK.ticks_before(stream.source.next_sample_time());
                assert_eq!(stream.samples.is_empty(), written == next_sample);
            }
        }
    }

    #[test]
    fn rate_change_at_a_time_scales_the_rest_of_the_period() {
        let mut stream = new_stream();
        play_until(&mut stream, 1_000);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 1_008);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.time_after(2)), 1_296);
        stream.set_rate_at(RATES[1], CYCLE_CLOCK.time(1_000));
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 1_004);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.time_after(1)), 1_076);
        stream.set_rate_at(RATES[0], CYCLE_CLOCK.time(1_001));
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 1_007);
        stream.set_rate_at(RATES[2], CYCLE_CLOCK.time(1_007));
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 1_007);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.time_after(1)), 1_055);
        assert_eq!(stream.changes.len(), 1);
        assert_eq!(stream.samples.len(), 6);
    }

    #[test]
    fn logged_samples_equal_the_samples_of_a_sample_source() {
        const CHANGE: u64 = 20_160;
        const END: u64 = 60_000;
        let mut logged = StereoMixer::default();
        let mut stream = new_stream();
        let samples: [Vec<f32>; 2] =
            [139, 829].map(|count| (0..count).map(|sample| (sample % 7) as f32 * 0.1).collect());
        stream.extend(samples[0].iter().copied());
        stream.set_rate(RATES[2]);
        stream.extend(samples[1].iter().copied());
        let output = read_block(&mut stream, &mut logged, END);

        let mut direct = StereoMixer::default();
        let mut source = SampleSource::new(RATES[0], CYCLE_CLOCK.time(144));
        direct.open_block(CYCLE_CLOCK.time(END));
        source.write_mono(&mut direct, [0.5, 0.25], &samples[0]);
        source.set_rate(RATES[2], CYCLE_CLOCK.time(CHANGE));
        source.write_mono(&mut direct, [0.5, 0.25], &samples[1]);
        let mut expected = vec![0.0; 4_096];
        let count = direct.read(1.0, &mut expected);
        assert_eq!(output, expected[..count]);
    }

    #[test]
    fn held_sample_fills_the_missing_ticks_with_the_last_instant_included() {
        let mut stream = new_stream();
        stream.hold_until(CYCLE_CLOCK.time(1_440 - 1), 0.5);
        assert_eq!(stream.samples, [0.5; 9]);
        stream.hold_until(CYCLE_CLOCK.time(1_440), 0.25);
        assert_eq!(stream.samples[9..], [0.25]);
        stream.hold_until(CYCLE_CLOCK.time(1_440), 0.25);
        assert_eq!(stream.samples.len(), 10);
    }

    #[test]
    fn changes_without_a_sample_between_them_act_as_one_change() {
        let mut stream = new_stream();
        play_until(&mut stream, 1_000);
        for rate in RATES.into_iter().cycle().take(5_000) {
            stream.set_rate(rate);
        }
        assert_eq!(stream.changes.len(), 1);
        assert_eq!(stream.rate(), RATES[1]);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 1_008);
        stream.restart(RATES[2], CYCLE_CLOCK.time(3_000));
        assert_eq!(stream.changes.len(), 1);
        assert_eq!(CYCLE_CLOCK.ticks_before(stream.next_sample_time()), 3_000);
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        const END: u64 = 200_000;
        let play = |block_cycles| {
            let mut mixer = StereoMixer::default();
            play_rates(&mut new_stream(), &mut mixer, [0, END], block_cycles)
        };
        let expected = play(END);
        for block_cycles in [66_560, 1_237, 163, 41] {
            let output = play(block_cycles);
            assert_eq!(output.len(), expected.len());
            for (left, right) in output.iter().zip(&expected) {
                assert!((left - right).abs() < 1e-6, "{left} {right}");
            }
        }
    }

    #[test]
    fn encoded_state_continues_bit_identically() {
        const SPLIT: u64 = 100_000;
        const WAITING: u64 = 112_000;
        const END: u64 = 200_000;
        let mut mixer = StereoMixer::default();
        let mut stream = new_stream();
        play_rates(&mut stream, &mut mixer, [0, SPLIT], 20_000);
        for cycle in [105_000, 110_000] {
            play_until(&mut stream, cycle);
            stream.set_rate(RATES[(cycle / 5_000 % 3) as usize]);
        }
        play_until(&mut stream, WAITING);
        assert!(!stream.samples.is_empty() && stream.changes.len() > 1);

        let encoded = save_state::encode_runtime_state(&stream);
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
        let mut restored = new_stream();
        restored.restore_state(decoded).unwrap();
        assert_eq!(restored, stream);
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();
        let expected = play_rates(&mut stream, &mut mixer, [WAITING, END], 20_000);
        let output = play_rates(&mut restored, &mut restored_mixer, [WAITING, END], 20_000);
        assert!(expected.iter().any(|sample| *sample > 0.1));
        assert_eq!(output, expected);
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut valid = new_stream();
        play_until(&mut valid, 1_000);
        valid.set_rate(RATES[1]);
        play_until(&mut valid, 2_000);
        valid.set_rate(RATES[2]);
        let mut target = new_stream();
        assert!(target.restore_state(valid.clone()).is_ok());

        let mut disordered = valid.clone();
        disordered.changes[0].samples_before = disordered.changes[1].samples_before + 1;
        let mut after_the_samples = valid.clone();
        after_the_samples.changes[1].samples_before = after_the_samples.samples.len() as u64 + 1;
        let mut other_clock = valid.clone();
        other_clock.clock = CYCLE_CLOCK;
        let mut other_source = new_stream();
        other_source.source = SampleSource::new(RATES[1], CYCLE_CLOCK.time(144));
        let mut infinite = valid.clone();
        infinite.samples[0] = f32::INFINITY;
        for invalid in [
            disordered,
            after_the_samples,
            other_clock,
            other_source,
            infinite,
        ] {
            assert!(target.restore_state(invalid).is_err());
            assert_eq!(target, valid);
        }
    }

    #[test]
    fn blocks_make_no_allocation() {
        let mut mixer = StereoMixer::default();
        for rate in RATES {
            mixer.impulse_table(rate);
        }
        let mut stream = new_stream();
        let mut output = [0.0; 4_096];
        let mut play = |stream: &mut SampleStream<f32>, blocks: core::ops::Range<u64>| {
            for block in blocks {
                for part in 1..=4 {
                    play_until(stream, block * 20_000 + part * 5_000);
                    stream.set_rate(RATES[(part % 3) as usize]);
                }
                mixer.open_block(CYCLE_CLOCK.time((block + 1) * 20_000));
                stream.write(&mut mixer, [1.0; 2]);
                mixer.read(1.0, &mut output);
            }
        };
        let (allocations, ()) = count_allocations(|| play(&mut stream, 0..20));
        assert_eq!(allocations, 0);

        let mut restored = new_stream();
        restored.restore_state(stream.clone()).unwrap();
        let (allocations, ()) = count_allocations(|| play(&mut restored, 20..40));
        assert_eq!(allocations, 0);
    }
}
