//! Source with a level that changes at arbitrary ticks.

use save_state::{StateValidationError, ValidateState};

use crate::{
    Clock, StereoMixer,
    accumulate::{CHANGES_PER_STEP, ClockInBlock, LevelChange, add_level_changes},
    timeline::CHANNELS,
};

save_state::runtime_state! {
    /// Source with a level that changes at ticks of its clock.
    ///
    /// The source writes in every block, also without a change. The first write adds the held
    /// level from the start of the block on.
    ///
    /// The level is held after the gain. A new gain takes effect with the next change, also if the
    /// change repeats the level.
    ///
    /// A source that stops writing with a level other than 0 ends with a hard step at a frame
    /// border. A change to 0 in its last block gives a band limited end.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct LevelSource {
        clock: Clock,
        level: [f32; CHANNELS],
        /// Number of the last block with a write.
        block: u64,
    }
}

impl LevelSource {
    /// Creates a silent source.
    pub const fn new(clock: Clock) -> Self {
        Self {
            clock,
            level: [0.0; CHANNELS],
            block: 0,
        }
    }

    /// Clock of the changes.
    pub const fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Replaces the clock of the following changes. The level is held.
    ///
    /// The changes of one block stay in time order across all clocks.
    pub const fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    /// Adds changes with one level for both channels. Every item is a tick and the new level.
    ///
    /// `gain` holds the gain of the left and the right channel. The changes are in time order. Their
    /// times are between the start and the end of the open block, both included. A change that is
    /// outside of the block by up to one tick takes effect at the nearest time inside.
    pub fn write_mono(
        &mut self,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        changes: impl IntoIterator<Item = (u64, f32)>,
    ) {
        let equal_channels = gain[0] == gain[1] && self.level[0] == self.level[1];
        let changes = changes.into_iter().map(|(tick, level)| LevelChange {
            tick,
            level: gain.map(|gain| gain * level),
        });
        self.write(mixer, equal_channels, changes);
    }

    /// Adds changes with a level for each channel. Every item is a tick and the new levels.
    ///
    /// The rules of [`Self::write_mono`] apply.
    pub fn write_stereo(
        &mut self,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        changes: impl IntoIterator<Item = (u64, [f32; 2])>,
    ) {
        let changes = changes.into_iter().map(|(tick, level)| LevelChange {
            tick,
            level: [gain[0] * level[0], gain[1] * level[1]],
        });
        self.write(mixer, false, changes);
    }

    /// Collects the changes in a local buffer and adds them step by step.
    fn write(
        &mut self,
        mixer: &mut StereoMixer,
        equal_channels: bool,
        mut changes: impl Iterator<Item = LevelChange>,
    ) {
        self.start_block(mixer);
        let mut step = [LevelChange {
            tick: 0,
            level: [0.0; CHANNELS],
        }; CHANGES_PER_STEP];
        loop {
            let mut count = 0;
            for (slot, change) in step.iter_mut().zip(&mut changes) {
                *slot = change;
                count += 1;
            }
            self.write_step(mixer, equal_channels, &step[..count]);
            if count < CHANGES_PER_STEP {
                return;
            }
        }
    }

    /// Adds the held level with the first write of a block.
    fn start_block(&mut self, mixer: &mut StereoMixer) {
        if !mixer.is_open() || self.block == mixer.block() {
            return;
        }
        debug_assert!(
            self.level == [0.0; CHANNELS] || self.block.wrapping_add(1) == mixer.block(),
            "a level source with a level other than 0 skipped a block"
        );
        self.block = mixer.block();
        for (channel, level) in self.level.iter().enumerate() {
            mixer
                .timeline_mut()
                .add_level_change(channel, 0, f64::from(*level));
        }
    }

    fn write_step(
        &mut self,
        mixer: &mut StereoMixer,
        equal_channels: bool,
        changes: &[LevelChange],
    ) {
        let Some(last) = changes.last() else {
            return;
        };
        if !mixer.is_open() {
            debug_assert!(false, "a level source wrote without an open block");
            self.level = last.level;
            return;
        }
        let clock = mixer.clock_in_block(self.clock);
        if cfg!(debug_assertions) {
            assert_changes_in_block(&clock, changes);
        }
        let delay = mixer.delay();
        add_level_changes(
            delay,
            mixer.timeline_mut(),
            &clock,
            &mut self.level,
            changes,
            equal_channels,
        );
    }
}

/// Checks the order of the changes and their distance to the block.
fn assert_changes_in_block(clock: &ClockInBlock, changes: &[LevelChange]) {
    /// Rounding error of a time in frames.
    const TOLERANCE: f64 = 1e-6;
    assert!(
        changes.is_sorted_by_key(|change| change.tick),
        "level changes are not in time order"
    );
    let limit = clock.clock.period() + TOLERANCE;
    if let [first, .., last] | [first @ last] = changes {
        assert!(
            clock.frames_at(first.tick) >= -limit,
            "a level change is before the open block"
        );
        assert!(
            clock.frames_at(last.tick) <= clock.end + limit,
            "a level change is after the open block"
        );
    }
}

impl ValidateState for LevelSource {
    fn validate_state(&self, context: &()) -> Result<(), StateValidationError> {
        self.clock.validate_state(context)
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use test_support::sound::{measure_aliasing, measure_tone};

    use super::*;
    use crate::{Delay, OutputTime, Rate, mixer::tests::render_uneven_blocks};

    /// Tick rates with half periods of audible and ultrasonic square waves.
    const SQUARE_WAVES: [(Rate, [u64; 4]); 5] = [
        (Rate::new(1_996_800, 16), [4, 7, 23, 127]),
        (Rate::new(1_996_800, 8), [3, 7, 23, 211]),
        (Rate::from_hertz(998_400), [13, 33, 91, 997]),
        (Rate::from_hertz(2_457_600), [31, 67, 173, 2_003]),
        (Rate::from_hertz(3_579_545), [47, 101, 257, 3_331]),
    ];

    fn frequency(rate: Rate, half_period: u64) -> f64 {
        24_000.0 / (Clock::new(rate).period() * half_period as f64)
    }

    /// Renders the left channel of a square wave with an amplitude of 1.
    ///
    /// The level changes every `half_period` ticks.
    fn render_square(delay: Delay, rate: Rate, half_period: u64) -> Vec<f32> {
        let mut source = LevelSource::new(Clock::new(rate));
        let mut edge = 0;
        render_uneven_blocks(delay, |mixer| {
            let end = source
                .clock()
                .ticks_before(mixer.block_end())
                .div_ceil(half_period);
            let changes = (edge..end).map(|edge| {
                let level = if edge % 2 == 0 { 1.0 } else { -1.0 };
                (edge * half_period, level)
            });
            source.write_mono(mixer, [1.0; 2], changes);
            edge = end;
        })
    }

    #[test]
    fn square_waves_keep_their_level_and_delay() {
        for delay in Delay::ALL {
            for (rate, half_periods) in SQUARE_WAVES {
                for half_period in half_periods {
                    let frequency = frequency(rate, half_period);
                    if frequency > 20_000.0 {
                        continue;
                    }
                    let output = render_square(delay, rate, half_period);
                    let tone = measure_tone(&output, frequency, 4.0 / PI, delay.frames());
                    let case = format!("{delay:?} {rate:?} {frequency} Hz");
                    assert!(tone.gain.abs() < 0.02, "{case}: {} dB", tone.gain);
                    let error = tone.delay - delay.frames() as f64;
                    assert!(error.abs() < 1e-3, "{case}: {error} frames");
                }
            }
        }
    }

    #[test]
    fn square_waves_have_no_audible_aliasing() {
        for delay in Delay::ALL {
            for (rate, half_periods) in SQUARE_WAVES {
                for half_period in half_periods {
                    let frequency = frequency(rate, half_period);
                    let harmonics: Vec<f64> = (0..)
                        .map(|index| f64::from(2 * index + 1) * frequency)
                        .take_while(|harmonic| *harmonic < 24_000.0)
                        .collect();
                    let output = render_square(delay, rate, half_period);
                    let aliasing = measure_aliasing(&output, &harmonics);
                    assert!(
                        aliasing <= -96.0,
                        "{delay:?} {rate:?} {frequency} Hz: {aliasing} dB"
                    );
                }
            }
        }
    }

    const FRAME_CLOCK: Clock = Clock::new(Rate::from_hertz(48_000));

    fn write_block(
        mixer: &mut StereoMixer,
        source: &mut LevelSource,
        end: u64,
        gain: [f32; 2],
        changes: &[(u64, f32)],
    ) -> Vec<[f32; 2]> {
        mixer.open_block(OutputTime::from_frame(end));
        source.write_mono(mixer, gain, changes.iter().copied());
        let mut output = vec![0.0; 1_024];
        let count = mixer.read(1.0, &mut output);
        output[..count].as_chunks::<2>().0.to_vec()
    }

    #[test]
    fn new_gain_takes_effect_with_the_next_change() {
        let mut mixer = StereoMixer::default();
        let mut source = LevelSource::new(FRAME_CLOCK);
        write_block(&mut mixer, &mut source, 200, [0.5; 2], &[(0, 1.0)]);
        let held = write_block(&mut mixer, &mut source, 400, [0.25, 1.0], &[]);
        assert!(held[100..].iter().all(|frame| *frame == [0.5; 2]));
        let changed = write_block(&mut mixer, &mut source, 600, [0.25, 1.0], &[(400, 1.0)]);
        assert!(changed[100..].iter().all(|frame| *frame == [0.25, 1.0]));
        assert!(changed[47][0] < 0.45 && changed[47][0] > 0.3);
    }

    #[test]
    fn mono_and_stereo_changes_give_the_same_output() {
        let changes: Vec<(u64, f32)> = (0..300)
            .map(|index| (index * 5, (index as f32 * 0.7).sin()))
            .collect();
        for gain in [[0.5, 0.5], [0.25, -0.75]] {
            let clock = Clock::new(Rate::from_hertz(200_000));
            let mut mono_mixer = StereoMixer::default();
            let mono = write_block(
                &mut mono_mixer,
                &mut LevelSource::new(clock),
                400,
                gain,
                &changes,
            );
            let mut stereo_mixer = StereoMixer::default();
            stereo_mixer.open_block(OutputTime::from_frame(400));
            LevelSource::new(clock).write_stereo(
                &mut stereo_mixer,
                gain,
                changes.iter().map(|(tick, level)| (*tick, [*level; 2])),
            );
            let mut stereo = [0.0; 800];
            stereo_mixer.read(1.0, &mut stereo);
            for (mono, stereo) in mono.iter().zip(stereo.as_chunks::<2>().0) {
                assert!((mono[0] - stereo[0]).abs() < 1e-6);
                assert!((mono[1] - stereo[1]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn second_write_of_a_block_adds_only_its_changes() {
        let mut mixer = StereoMixer::default();
        let mut source = LevelSource::new(FRAME_CLOCK);
        write_block(&mut mixer, &mut source, 200, [1.0; 2], &[(0, 1.0)]);
        mixer.open_block(OutputTime::from_frame(500));
        source.write_mono(&mut mixer, [1.0; 2], [(210, 0.5)]);
        source.write_mono(&mut mixer, [1.0; 2], []);
        source.write_mono(&mut mixer, [1.0; 2], [(300, 0.25)]);
        let mut output = [0.0; 600];
        mixer.read(1.0, &mut output);
        assert!((output[2 * 90] - 0.5).abs() < 1e-3);
        assert_eq!(output[2 * 250], 0.25);
    }

    #[test]
    fn alternating_clocks_place_every_change_at_its_exact_time() {
        const FAST_CLOCK: Clock = Clock::new(Rate::from_hertz(66_000_000));
        const SLOW_CLOCK: Clock = Clock::new(Rate::from_hertz(1_193_182));
        const CHANGES: [(Clock, u64, f32); 4] = [
            (SLOW_CLOCK, 2_000, 0.5),
            (FAST_CLOCK, 200_001, -0.25),
            (SLOW_CLOCK, 5_003, 1.0),
            (FAST_CLOCK, 300_007, 0.125),
        ];
        const BLOCK_END: u64 = 400;
        let mut mixer = StereoMixer::default();
        mixer.open_block(OutputTime::from_frame(BLOCK_END));
        let mut alternating = LevelSource::new(FAST_CLOCK);
        for (clock, tick, level) in CHANGES {
            alternating.set_clock(clock);
            assert_eq!(alternating.clock(), &clock);
            alternating.write_mono(&mut mixer, [1.0; 2], [(tick, level)]);
        }
        let mut output = [0.0; 2 * BLOCK_END as usize];
        mixer.read(1.0, &mut output);

        let mut expected_mixer = StereoMixer::default();
        expected_mixer.open_block(OutputTime::from_frame(BLOCK_END));
        let mut level = 0.0;
        for (clock, tick, next_level) in CHANGES {
            LevelSource::new(clock).write_mono(
                &mut expected_mixer,
                [1.0; 2],
                [(tick, next_level - level)],
            );
            level = next_level;
        }
        let mut expected = [0.0; 2 * BLOCK_END as usize];
        expected_mixer.read(1.0, &mut expected);
        for (output, expected) in output.iter().zip(expected) {
            assert!((output - expected).abs() < 1e-6);
        }
        assert_eq!(output[output.len() - 1], 0.125);

        let encoded = save_state::encode_runtime_state(&alternating);
        let mut restored: LevelSource = save_state::decode_runtime_state(&encoded, 0).unwrap();
        assert_eq!(restored, alternating);
        restored.set_clock(SLOW_CLOCK);
        let held = write_block(&mut mixer, &mut restored, 2 * BLOCK_END, [1.0; 2], &[]);
        assert!(held.iter().all(|frame| *frame == [0.125; 2]));
    }

    #[test]
    fn invalid_level_ends_by_itself() {
        for invalid in [f32::NAN, f32::INFINITY] {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(FRAME_CLOCK);
            write_block(&mut mixer, &mut source, 100, [1.0; 2], &[(10, invalid)]);
            write_block(&mut mixer, &mut source, 200, [1.0; 2], &[(110, 0.5)]);
            let output = write_block(&mut mixer, &mut source, 400, [1.0; 2], &[]);
            assert!(output[100..].iter().all(|frame| *frame == [0.5; 2]));
        }
    }

    #[test]
    fn invalid_state_is_rejected() {
        let source = LevelSource::new(FRAME_CLOCK);
        assert!(source.validate_state(&()).is_ok());
        let mut encoded = save_state::encode_runtime_state(&source);
        encoded[4..8].fill(0);
        let decoded: LevelSource = save_state::decode_runtime_state(&encoded, 0).unwrap();
        assert!(decoded.validate_state(&()).is_err());
    }
}
