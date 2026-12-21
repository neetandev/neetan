//! Source with a uniform sample rate.

use save_state::{StateValidationError, ValidateState};

use crate::{
    Clock, OutputTime, Rate, StereoMixer,
    accumulate::{add_samples, join_streams},
};

save_state::runtime_state! {
    /// Source with a uniform sample rate.
    ///
    /// The source writes all samples before the end of a block while that block is open. Silent
    /// samples can be skipped.
    ///
    /// The mixer selects the kernel from the rate. A stream from 44100 Hz is flat up to 20 kHz. A
    /// slower stream passes its tones up to nearly half of the rate and suppresses their images.
    /// [`Delay`](crate::Delay) lists the usable rates and the levels of the images.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SampleSource {
        clock: Clock,
        /// Number of the next sample. The clock gives its time.
        next_sample: u64,
        /// Clock of the stream before a change of the rate, until the first sample after the change.
        /// Tick 0 is the first sample that the stream did not write.
        previous_clock: Option<Clock>,
    }
}

impl SampleSource {
    /// Creates a source with its first sample at `start`.
    pub fn new(rate: Rate, start: OutputTime) -> Self {
        Self {
            clock: Clock::starting_at(rate, start),
            next_sample: 0,
            previous_clock: None,
        }
    }

    /// Rate of the samples. After [`Self::set_rate`] it is the new rate.
    pub const fn rate(&self) -> Rate {
        self.clock.rate()
    }

    /// Sets the time of the next sample. The stream is silent until then.
    pub fn restart(&mut self, start: OutputTime) {
        *self = Self::new(self.clock.rate(), start);
    }

    /// Time of the next sample.
    pub fn next_sample_time(&self) -> OutputTime {
        self.clock.time(self.next_sample)
    }

    /// Changes the rate of the running stream. `start` is the time of the next sample.
    ///
    /// A constant level continues without a disturbance if `start` is at or slightly before the
    /// [`Self::next_sample_time`] from before the change. A later start leaves a gap that disturbs the
    /// level. The disturbance grows with the gap and with the old sample period. Its highest value for
    /// old rates from 8000 Hz is -28, -43 or -52 dB for a delay of 15, 31 or 47 frames.
    ///
    /// A tone gets a transient with about the length of the kernel. The transient grows with the
    /// frequency of the tone, with the longer sample period and with the distance of `start` to the
    /// next sample time.
    ///
    /// The first sample after the change also replaces the samples that the old rate would have until
    /// `start`. This applies to a gap shorter than one old sample period. The stream is silent during a
    /// longer gap. The start is rounded up to the time grid of the new rate, and a gap just below one
    /// period can count as a full period. A stream that holds its level for a longer time writes
    /// repeated samples at the old rate.
    pub fn set_rate(&mut self, rate: Rate, start: OutputTime) {
        let previous_clock = if self.next_sample == 0 {
            self.previous_clock
        } else {
            Some(Clock::starting_at(
                self.clock.rate(),
                self.next_sample_time(),
            ))
        };
        *self = Self {
            previous_clock,
            ..Self::new(rate, start)
        };
    }

    /// Number of samples before `time` that were neither written nor skipped.
    pub fn samples_before(&self, time: OutputTime) -> usize {
        let samples = self
            .clock
            .ticks_before(time)
            .saturating_sub(self.next_sample);
        usize::try_from(samples).unwrap_or(usize::MAX)
    }

    /// Adds samples with one value for both channels.
    ///
    /// `gain` holds the gain of the left and the right channel. The samples are the next
    /// ones of the source and lie before the end of the open block. Samples after the end are
    /// ignored.
    pub fn write_mono(&mut self, mixer: &mut StereoMixer, gain: [f32; 2], samples: &[f32]) {
        self.write(mixer, gain, samples.as_chunks::<1>().0);
    }

    /// Adds samples with a value for each channel.
    ///
    /// The rules of [`Self::write_mono`] apply.
    pub fn write_stereo(&mut self, mixer: &mut StereoMixer, gain: [f32; 2], samples: &[[f32; 2]]) {
        self.write(mixer, gain, samples);
    }

    /// Replaces the next `count` samples by silence.
    pub fn skip(&mut self, count: usize) {
        if count > 0 {
            let next_sample = self.next_sample.saturating_add(count as u64);
            self.restart(self.clock.time(next_sample));
        }
    }

    fn write<const INPUT_CHANNELS: usize>(
        &mut self,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        samples: &[[f32; INPUT_CHANNELS]],
    ) {
        if samples.is_empty() {
            return;
        }
        if !mixer.is_open() {
            debug_assert!(false, "a sample source wrote without an open block");
            return;
        }
        let missed = self.samples_before(mixer.block_start());
        debug_assert!(missed == 0, "a sample source missed samples");
        self.skip(missed);
        let count = self.samples_before(mixer.block_end()).min(samples.len());
        debug_assert!(
            count == samples.len(),
            "a sample source wrote samples after the open block"
        );
        let samples = &samples[..count];
        let Some(first) = samples.first() else {
            return;
        };
        let delay = mixer.delay();
        let clock = mixer.clock_in_block(self.clock);
        let impulse_table = mixer.impulse_table(self.clock.rate());
        if let Some(previous_clock) = self.previous_clock.take() {
            let previous_table = mixer.impulse_table(previous_clock.rate());
            let previous_clock = mixer.clock_in_block(previous_clock);
            let level = [
                gain[0] * first[0],
                gain[1] * first[1.min(INPUT_CHANNELS - 1)],
            ];
            join_streams(
                delay,
                mixer.timeline_mut(),
                (&previous_clock, previous_table),
                (&clock, impulse_table),
                level,
            );
        }
        add_samples(
            delay,
            mixer.timeline_mut(),
            impulse_table,
            &clock,
            self.next_sample,
            gain,
            samples,
        );
        self.next_sample = self.next_sample.saturating_add(count as u64);
    }
}

impl ValidateState for SampleSource {
    fn validate_state(&self, context: &()) -> Result<(), StateValidationError> {
        self.clock.validate_state(context)?;
        if let Some(previous_clock) = &self.previous_clock {
            previous_clock.validate_state(context)?;
            if self.next_sample != 0 {
                return Err(StateValidationError::new(
                    "rate change is pending after its first sample",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use test_support::sound::{measure_aliasing, measure_tone};

    use super::*;
    use crate::{
        Delay,
        low_rate::{
            kernel_hertz, pass_band_edge,
            tests::{LOW_RATES, image_limit},
        },
        mixer::tests::{BLOCK_CLOCK_RATE, render_uneven_blocks},
    };

    const RATES: [Rate; 5] = [
        Rate::from_hertz(44_100),
        Rate::from_hertz(48_000),
        Rate::new(3_993_600, 72),
        Rate::from_hertz(62_500),
        Rate::from_hertz(124_800),
    ];

    /// Renders the left channel of a sample stream long enough for the analysis.
    fn render_samples(delay: Delay, rate: Rate, input: impl Fn(u64) -> f64) -> Vec<f32> {
        let mut source = SampleSource::new(rate, Clock::new(BLOCK_CLOCK_RATE).time(0));
        let mut sample = 0;
        render_uneven_blocks(delay, |mixer| {
            let count = source.samples_before(mixer.block_end()) as u64;
            let samples: Vec<f32> = (sample..sample + count)
                .map(|index| input(index) as f32)
                .collect();
            source.write_mono(mixer, [1.0; 2], &samples);
            sample += count;
        })
    }

    fn render_tone(delay: Delay, rate: Rate, frequency: f64) -> Vec<f32> {
        let phase_step = 2.0 * PI * frequency / rate.hertz();
        render_samples(delay, rate, |sample| (phase_step * sample as f64).sin())
    }

    #[test]
    fn tones_keep_their_level_and_delay() {
        for delay in Delay::ALL {
            for rate in RATES {
                for frequency in [100.0, 1_000.0, 10_000.0, 17_000.0, 20_000.0] {
                    let output = render_tone(delay, rate, frequency);
                    let tone = measure_tone(&output, frequency, 1.0, delay.frames());
                    let case = format!("{delay:?} {rate:?} {frequency} Hz");
                    assert!(tone.gain.abs() < 0.02, "{case}: {} dB", tone.gain);
                    let error = tone.delay - delay.frames() as f64;
                    assert!(error.abs() < 1e-3, "{case}: {error} frames");
                }
            }
        }
    }

    #[test]
    fn tones_have_no_audible_aliasing() {
        for delay in Delay::ALL {
            for rate in RATES {
                let highest = 0.5 * rate.hertz();
                let ultrasonic = [28_010.0, 30_500.0, 47_100.0, 51_000.0, 61_900.0];
                let tones = [997.0, 9_973.0, 19_001.0].into_iter();
                for frequency in tones.chain(ultrasonic).filter(|tone| *tone < highest) {
                    let output = render_tone(delay, rate, frequency);
                    let aliasing = measure_aliasing(&output, &[frequency]);
                    assert!(
                        aliasing <= -96.0,
                        "{delay:?} {rate:?} {frequency} Hz: {aliasing} dB"
                    );
                }
            }
        }
    }

    /// Pass band edge of a stream with a low rate in Hz.
    fn low_rate_edge(delay: Delay, rate: Rate) -> f64 {
        pass_band_edge(delay.taps(), kernel_hertz(rate))
    }

    /// Rates at the upper end of a kernel step.
    const UPPER_END_RATES: [Rate; 3] = [
        Rate::from_hertz(8_099),
        Rate::new(37_799, 4),
        Rate::from_hertz(44_099),
    ];

    #[test]
    fn low_rate_tones_keep_their_level_and_delay() {
        for delay in Delay::ALL {
            for rate in LOW_RATES.into_iter().chain(UPPER_END_RATES) {
                for part in [0.1, 0.5, 0.9, 1.0] {
                    let frequency = part * low_rate_edge(delay, rate);
                    let output = render_tone(delay, rate, frequency);
                    let tone = measure_tone(&output, frequency, 1.0, delay.frames());
                    let case = format!("{delay:?} {rate:?} {frequency} Hz");
                    assert!(tone.gain.abs() < 0.17, "{case}: {} dB", tone.gain);
                    let error = tone.delay - delay.frames() as f64;
                    assert!(error.abs() < 1e-3, "{case}: {error} frames");
                }
            }
        }
    }

    #[test]
    fn low_rate_tones_have_no_audible_images() {
        /// A ninth of the output rate. Several images of a tone have the same output frequency.
        const COINCIDING_IMAGES_RATE: Rate = Rate::new(16_000, 3);
        for delay in Delay::ALL {
            let slow_rates = [1_000, 1_099, 2_000, 2_099, 3_000, 3_099, 4_000];
            let rates = LOW_RATES.into_iter().chain(UPPER_END_RATES);
            let rates = rates.chain(slow_rates.map(Rate::from_hertz));
            for rate in rates.chain([COINCIDING_IMAGES_RATE]) {
                let highest_image = image_limit(delay, kernel_hertz(rate));
                for part in 1..=10 {
                    let frequency = f64::from(part) / 10.0 * low_rate_edge(delay, rate);
                    let output = render_tone(delay, rate, frequency);
                    let image = measure_aliasing(&output, &[frequency]);
                    assert!(
                        image < highest_image,
                        "{delay:?} {rate:?} {frequency} Hz: {image} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn low_rate_tones_near_half_of_the_rate_lose_level() {
        for (hertz, gain, image) in [
            (3_906, -8.1, -18.0),
            (8_000, -5.1, -26.0),
            (11_025, -3.3, -34.0),
            (15_625, -1.2, -49.0),
            (22_050, -0.2, -92.0),
        ] {
            let frequency = 0.45 * f64::from(hertz);
            let output = render_tone(Delay::_47, Rate::from_hertz(hertz), frequency);
            let tone = measure_tone(&output, frequency, 1.0, Delay::_47.frames());
            assert!((gain..0.05).contains(&tone.gain), "{hertz}: {}", tone.gain);
            let measured_image = measure_aliasing(&output, &[frequency]);
            assert!(measured_image <= image, "{hertz}: {measured_image}");
        }
    }

    fn open_mixer(frames: u64) -> StereoMixer {
        let mut mixer = StereoMixer::default();
        mixer.open_block(OutputTime::from_frame(frames));
        mixer
    }

    fn read_frames(mixer: &mut StereoMixer) -> Vec<[f32; 2]> {
        let mut output = vec![0.0; 1_024];
        let count = mixer.read(1.0, &mut output);
        output[..count].as_chunks::<2>().0.to_vec()
    }

    #[test]
    fn mono_and_stereo_samples_give_the_same_output() {
        let samples: Vec<f32> = (0..500).map(|index| (index as f32 * 0.7).sin()).collect();
        let stereo: Vec<[f32; 2]> = samples.iter().map(|sample| [*sample; 2]).collect();
        let start = OutputTime::from_frame(0);
        for gain in [[0.5, 0.5], [0.25, -0.75]] {
            let mut mono_mixer = open_mixer(400);
            let mut stereo_mixer = open_mixer(400);
            SampleSource::new(RATES[3], start).write_mono(&mut mono_mixer, gain, &samples);
            SampleSource::new(RATES[3], start).write_stereo(&mut stereo_mixer, gain, &stereo);
            let mono = read_frames(&mut mono_mixer);
            for (mono, stereo) in mono.iter().zip(read_frames(&mut stereo_mixer)) {
                assert!((mono[0] - stereo[0]).abs() < 1e-6);
                assert!((mono[1] - stereo[1]).abs() < 1e-6);
                assert!((mono[0] * gain[1] - mono[1] * gain[0]).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn stereo_channels_are_independent() {
        let mut mixer = open_mixer(400);
        let mut source = SampleSource::new(RATES[1], OutputTime::from_frame(0));
        source.write_stereo(&mut mixer, [1.0, 0.5], &[[1.0, 0.0]; 400]);
        for frame in &read_frames(&mut mixer)[200..] {
            assert!((frame[0] - 1.0).abs() < 1e-5);
            assert_eq!(frame[1], 0.0);
        }
    }

    #[test]
    fn skipped_samples_equal_silent_samples() {
        let samples: Vec<f32> = (0..100).map(|index| (index as f32 * 0.9).cos()).collect();
        let mut silent = samples.clone();
        silent[30..60].fill(0.0);
        let mut mixer = open_mixer(200);
        let mut source = SampleSource::new(RATES[0], OutputTime::from_frame(0));
        source.write_mono(&mut mixer, [1.0; 2], &samples[..30]);
        source.skip(30);
        source.write_mono(&mut mixer, [1.0; 2], &samples[60..]);
        let mut expected_mixer = open_mixer(200);
        SampleSource::new(RATES[0], OutputTime::from_frame(0)).write_mono(
            &mut expected_mixer,
            [1.0; 2],
            &silent,
        );
        let output = read_frames(&mut mixer);
        for (frame, expected) in output.iter().zip(read_frames(&mut expected_mixer)) {
            assert!((frame[0] - expected[0]).abs() < 1e-6);
        }
    }

    #[test]
    fn restart_sets_the_time_of_the_next_sample() {
        let mut source = SampleSource::new(RATES[0], OutputTime::from_frame(0));
        source.skip(1_000);
        let start = Clock::new(RATES[2]).time(123_457);
        source.restart(start);
        assert_eq!(source.samples_before(start), 0);
        assert_eq!(source.samples_before(Clock::new(RATES[2]).time(123_458)), 1);
    }

    /// Clock of the block ends and rate changes.
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(7_987_200));

    /// Stream with one change of the rate.
    struct RateChange {
        delay: Delay,
        old_rate: Rate,
        new_rate: Rate,
        /// Cycle of the first sample after the change.
        start_cycle: u64,
        /// Number of samples at the old rate.
        old_samples: u64,
        block_cycles: u64,
    }

    impl RateChange {
        /// The old rate runs for about 1000 frames. The new rate starts `offset` old periods after the
        /// next old sample.
        fn new(delay: Delay, [old_rate, new_rate]: [Rate; 2], offset: f64) -> Self {
            let old_samples = (1_000.3 / Clock::new(old_rate).period()) as u64;
            let period = Clock::new(old_rate).period() * 166.4;
            Self {
                delay,
                old_rate,
                new_rate,
                start_cycle: ((old_samples as f64 + offset) * period).ceil() as u64,
                old_samples,
                block_cycles: 39_936,
            }
        }

        /// Renders 2000 frames of the left channel. `input` maps the time in frames to a sample.
        fn render(&self, input: impl Fn(f64) -> f64) -> Vec<f32> {
            let mut mixer = StereoMixer::new(self.delay);
            let mut source = SampleSource::new(self.old_rate, CYCLE_CLOCK.time(0));
            let mut old_samples = self.old_samples;
            let mut cycle = 0;
            let mut frames = Vec::new();
            let write = |mixer: &mut StereoMixer, source: &mut SampleSource, count: usize| {
                for _ in 0..count {
                    let sample = input(source.next_sample_time().frames_since(0)) as f32;
                    source.write_mono(mixer, [1.0; 2], &[sample]);
                }
            };
            while frames.len() < 2_000 {
                cycle += self.block_cycles;
                mixer.open_block(CYCLE_CLOCK.time(cycle));
                let count = source.samples_before(mixer.block_end());
                if old_samples > 0 {
                    let count = count.min(old_samples as usize);
                    write(&mut mixer, &mut source, count);
                    old_samples -= count as u64;
                    if old_samples == 0 {
                        source.set_rate(self.new_rate, CYCLE_CLOCK.time(self.start_cycle));
                        let count = source.samples_before(mixer.block_end());
                        write(&mut mixer, &mut source, count);
                    }
                } else {
                    write(&mut mixer, &mut source, count);
                }
                frames.extend(read_frames(&mut mixer).iter().map(|frame| frame[0]));
            }
            frames
        }

        /// Highest deviation of the output from `input` in dB near the change.
        fn deviation(&self, input: impl Fn(f64) -> f64) -> f64 {
            let output = self.render(&input);
            let highest = (900..1_250)
                .map(|frame| {
                    let time = (frame - self.delay.frames()) as f64;
                    (f64::from(output[frame]) - input(time)).abs()
                })
                .fold(0.0, f64::max);
            20.0 * highest.log10()
        }

        /// Highest deviation in dB from a tone with 16 different phases.
        fn tone_deviation(&self, frequency: f64) -> f64 {
            let step = 2.0 * PI * frequency / f64::from(crate::OUTPUT_SAMPLE_RATE);
            (0..16)
                .map(|phase| {
                    self.deviation(|time| (step * time + PI * f64::from(phase) / 8.0).cos())
                })
                .fold(f64::MIN, f64::max)
        }
    }

    const RATE_CHANGES: [[Rate; 2]; 5] = [
        [Rate::from_hertz(8_000), Rate::from_hertz(22_050)],
        [Rate::from_hertz(11_025), Rate::from_hertz(44_100)],
        [Rate::from_hertz(22_050), Rate::from_hertz(11_025)],
        [Rate::new(102_400, 3), Rate::new(51_200, 3)],
        [Rate::from_hertz(44_100), Rate::from_hertz(48_000)],
    ];

    #[test]
    fn constant_level_continues_over_a_rate_change() {
        for delay in Delay::ALL {
            for rates in RATE_CHANGES {
                for offset in [0.0, -0.4] {
                    for block_cycles in [39_936, 4_001, 167] {
                        let change = RateChange {
                            block_cycles,
                            ..RateChange::new(delay, rates, offset)
                        };
                        let deviation = change.deviation(|_| 1.0);
                        assert!(
                            deviation < -82.0,
                            "{delay:?} {rates:?} {offset} {block_cycles}: {deviation} dB"
                        );
                    }
                }
            }
        }
    }

    /// Highest deviation from a constant level of 1 while a stream changes its rate after every 1 to
    /// `longest_stretch` samples, and highest deviation after the last change.
    fn quick_change_deviation(delay: Delay, rates: &[Rate], longest_stretch: u64) -> [f64; 2] {
        const CHANGING_FRAMES: u64 = 10_000;
        const FRAMES: u64 = 12_000;
        const FRAMES_PER_BLOCK: usize = 400;
        let mut mixer = StereoMixer::new(delay);
        let mut source = SampleSource::new(rates[0], OutputTime::from_frame(0));
        let changes_end = OutputTime::from_frame(CHANGING_FRAMES);
        let mut random = 1_u32;
        let mut remaining = 1;
        let mut output = Vec::new();
        for block_end in (0..=FRAMES).step_by(FRAMES_PER_BLOCK).skip(1) {
            mixer.open_block(OutputTime::from_frame(block_end));
            while source.samples_before(mixer.block_end()) > 0 {
                source.write_mono(&mut mixer, [1.0; 2], &[1.0]);
                remaining -= 1;
                if remaining == 0 {
                    random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    remaining = u64::from(random >> 16) % longest_stretch + 1;
                    let rate = rates[(random >> 8) as usize % rates.len()];
                    let start = source.next_sample_time();
                    if source.samples_before(changes_end) > 0 {
                        source.set_rate(rate, start);
                    } else {
                        remaining = u64::MAX;
                    }
                }
            }
            output.extend(read_frames(&mut mixer).iter().map(|frame| frame[0]));
        }
        let settled = CHANGING_FRAMES as usize + 2 * delay.taps();
        [2 * delay.taps()..settled, settled..output.len()].map(|frames| {
            let errors = output[frames].iter().map(|sample| (sample - 1.0).abs());
            f64::from(errors.fold(0.0, f32::max))
        })
    }

    #[test]
    fn quick_rate_changes_keep_a_constant_level() {
        const CHIP_RATES: [Rate; 3] = [
            Rate::new(166_400, 3),
            Rate::new(332_800, 3),
            Rate::from_hertz(166_400),
        ];
        const MIXED_RATES: [Rate; 4] = [
            Rate::from_hertz(8_000),
            Rate::from_hertz(44_100),
            Rate::from_hertz(48_000),
            Rate::from_hertz(3_000_000),
        ];
        for delay in Delay::ALL {
            for longest_stretch in [1, 3, 200] {
                for (rates, limit) in [(&CHIP_RATES[..], 8e-6), (&MIXED_RATES[..], 7e-5)] {
                    let [changing, settled] = quick_change_deviation(delay, rates, longest_stretch);
                    let case = format!("{delay:?} {rates:?} {longest_stretch}");
                    assert!(changing < limit, "{case}: {changing} during the changes");
                    assert!(settled < limit, "{case}: {settled} after the changes");
                }
            }
        }
    }

    #[test]
    fn gap_before_a_rate_change_has_a_limited_disturbance() {
        const WORST_OLD_RATES: [Rate; 3] = [
            Rate::from_hertz(8_000),
            Rate::new(24_143, 3),
            Rate::new(25_529, 3),
        ];
        let worst_changes = WORST_OLD_RATES.map(|rate| [rate, Rate::from_hertz(8_000)]);
        for (delay, limit) in Delay::ALL.into_iter().zip([-28.0, -43.0, -52.0]) {
            let mut highest = f64::MIN;
            for rates in RATE_CHANGES.into_iter().chain(worst_changes) {
                for offset in [0.1, 0.3, 0.5, 0.7, 0.8, 0.85, 0.9, 0.95, 0.99, 0.995] {
                    let change = RateChange::new(delay, rates, offset);
                    highest = highest.max(change.deviation(|_| 1.0));
                }
            }
            assert!(
                (limit - 1.0..limit).contains(&highest),
                "{delay:?}: {highest}"
            );
        }
    }

    #[test]
    fn constant_level_has_a_small_ripple_at_usable_rates() {
        for (delay, hertz) in Delay::ALL.into_iter().zip([6_000, 3_000, 2_000]) {
            for rate in [hertz, hertz + 99, 2 * hertz].map(Rate::from_hertz) {
                for sample in &render_samples(delay, rate, |_| 1.0)[2 * delay.taps()..] {
                    let error = (sample - 1.0).abs();
                    assert!(error < 3.1e-4, "{delay:?} {rate:?}: {error}");
                }
            }
        }
    }

    #[test]
    fn tone_has_a_limited_transient_at_a_rate_change() {
        const LIMITS: [[f64; 2]; 5] = [
            [-28.0, -21.0],
            [-31.5, -24.0],
            [-31.5, -24.5],
            [-35.0, -28.5],
            [-55.0, -49.5],
        ];
        for delay in Delay::ALL {
            for (rates, limits) in RATE_CHANGES.into_iter().zip(LIMITS) {
                for (frequency, limit) in [440.0, 1_000.0].into_iter().zip(limits) {
                    let deviation = RateChange::new(delay, rates, 0.0).tone_deviation(frequency);
                    assert!(
                        deviation < limit,
                        "{delay:?} {rates:?} {frequency} Hz: {deviation} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn rate_change_is_equal_for_every_block_split() {
        for delay in Delay::ALL {
            for rates in RATE_CHANGES {
                for offset in [0.0, 0.6] {
                    let render = |block_cycles| {
                        let change = RateChange::new(delay, rates, offset);
                        let input = |time: f64| (0.1 * time).sin();
                        RateChange {
                            block_cycles,
                            ..change
                        }
                        .render(input)
                    };
                    let expected = render(400_000);
                    for block_cycles in [39_936, 4_001, 167] {
                        for (sample, expected) in render(block_cycles).iter().zip(&expected) {
                            assert!((sample - expected).abs() < 2e-6);
                        }
                    }
                }
            }
        }
    }

    /// Output of a stream with the level 1 that ends after 100 samples and starts again at `start`.
    fn render_restart(start_again: impl Fn(&mut SampleSource, OutputTime)) -> Vec<[f32; 2]> {
        let mut mixer = open_mixer(510);
        let mut source = SampleSource::new(Rate::from_hertz(22_050), OutputTime::from_frame(0));
        source.write_mono(&mut mixer, [1.0; 2], &[1.0; 100]);
        start_again(&mut source, OutputTime::from_frame(400));
        let count = source.samples_before(mixer.block_end());
        source.write_mono(&mut mixer, [1.0; 2], &vec![1.0; count]);
        read_frames(&mut mixer)
    }

    #[test]
    fn rate_change_after_a_pause_starts_from_silence() {
        let new_rate = Rate::from_hertz(8_000);
        let output = render_restart(|source, start| source.set_rate(new_rate, start));
        let expected = render_restart(|source, start| *source = SampleSource::new(new_rate, start));
        assert_eq!(output, expected);
        assert!(output[350][0].abs() < 1e-3);
        assert!((output[500][0] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn skipped_samples_end_the_stream_before_a_rate_change() {
        let new_rate = Rate::from_hertz(8_000);
        let output = render_restart(|source, _| {
            source.skip(1);
            source.set_rate(new_rate, source.next_sample_time());
        });
        let expected = render_restart(|source, _| {
            source.skip(1);
            *source = SampleSource::new(new_rate, source.next_sample_time());
        });
        assert_eq!(output, expected);
    }

    #[test]
    fn second_rate_change_before_a_sample_replaces_the_first() {
        let render = |rates: &[Rate]| {
            render_restart(|source, _| {
                let start = source.next_sample_time();
                rates.iter().for_each(|rate| source.set_rate(*rate, start));
            })
        };
        let [first, second] = [Rate::from_hertz(16_000), Rate::from_hertz(11_025)];
        assert_eq!(render(&[first, second]), render(&[second]));
    }

    #[test]
    fn rate_change_before_the_first_sample_equals_a_new_source() {
        let start = OutputTime::from_frame(7);
        let mut source = SampleSource::new(RATES[0], OutputTime::from_frame(0));
        assert_eq!(source.rate(), RATES[0]);
        source.set_rate(RATES[2], start);
        assert_eq!(source.rate(), RATES[2]);
        assert_eq!(source, SampleSource::new(RATES[2], start));
    }

    #[test]
    fn stereo_levels_continue_separately() {
        let mut mixer = open_mixer(600);
        let mut source = SampleSource::new(Rate::from_hertz(8_000), OutputTime::from_frame(0));
        source.write_stereo(&mut mixer, [1.0, 0.5], &[[1.0, -1.0]; 50]);
        source.set_rate(Rate::from_hertz(22_050), source.next_sample_time());
        let count = source.samples_before(mixer.block_end());
        source.write_stereo(&mut mixer, [1.0, 0.5], &vec![[1.0, -1.0]; count]);
        for frame in &read_frames(&mut mixer)[100..] {
            assert!((frame[0] - 1.0).abs() < 1e-4, "{frame:?}");
            assert!((frame[1] + 0.5).abs() < 1e-4, "{frame:?}");
        }
    }

    #[test]
    fn extreme_rates_and_rate_changes_stay_finite() {
        let extreme_rates = [
            Rate::new(1, u32::MAX),
            Rate::from_hertz(1),
            Rate::from_hertz(999),
            Rate::from_hertz(2_000_000),
            Rate::from_hertz(u32::MAX),
        ];
        for old_rate in extreme_rates {
            for new_rate in extreme_rates {
                let mut mixer = open_mixer(200);
                let mut source = SampleSource::new(old_rate, OutputTime::from_frame(0));
                source.write_mono(&mut mixer, [1.0; 2], &[1.0]);
                source.set_rate(new_rate, OutputTime::from_frame(1));
                source.write_mono(&mut mixer, [1.0; 2], &[1.0]);
                let output = read_frames(&mut mixer);
                assert!(output.iter().all(|frame| frame[0].is_finite()));
            }
        }
    }

    #[test]
    fn invalid_state_is_rejected() {
        let source = SampleSource::new(RATES[0], OutputTime::from_frame(5));
        assert!(source.validate_state(&()).is_ok());
        let mut encoded = save_state::encode_runtime_state(&source);
        encoded[..4].fill(0);
        let decoded: SampleSource = save_state::decode_runtime_state(&encoded, 0).unwrap();
        assert!(decoded.validate_state(&()).is_err());

        let mut changed = source;
        changed.next_sample = 3;
        changed.set_rate(RATES[1], OutputTime::from_frame(9));
        assert!(changed.previous_clock.is_some());
        assert!(changed.validate_state(&()).is_ok());
        changed.next_sample = 1;
        assert!(changed.validate_state(&()).is_err());
    }
}
