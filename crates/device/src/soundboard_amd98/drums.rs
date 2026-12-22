//! Drum resonators of the AMD-98.
//!
//! The drum voices were derived as educated guesses from photos of the board:
//! - The frequencies and decay times were calculated from the resistor and
//!   capacitor values that were readable in the photos. The circuit itself was
//!   inferred, since the traces could not be followed.
//! - The high tom was the least certain. The marking of its capacitor C1 was
//!   unreadable and its value of 18 nF was assumed.
//! - The assignment of the trigger bits to the drums and the relative loudness
//!   were taken from NP21W. No measurement of a real board confirmed them.
//!
//! Each drum is a two-pole recursion with one step for each output frame. Each
//! drum has its own sample stream at the output rate. A trigger restarts the
//! stream of its drum at the exact time of the trigger. A volume change applies
//! to the samples at or after its time.

use std::{f64::consts::TAU, mem};

use step_synthesis::{Clock, OUTPUT_SAMPLE_RATE, OutputTime, Rate, SampleSource, StereoMixer};

use super::CHANNEL_OUTPUT_PEAK;
use crate::psg::FULL_VOLUME;

/// Number of drum resonators.
pub(super) const DRUM_COUNT: usize = 4;
/// Sounding time of a drum, in decay time constants (104 dB of decay).
const DRUM_LENGTH_TIME_CONSTANTS: f64 = 12.0;
/// Rounding margin for the energy of a restored drum.
const DRUM_ENERGY_TOLERANCE: f64 = 1.0E-6;

/// Peak of a square wave channel in the units of the drum amplitudes.
const DRUM_REFERENCE_PEAK: f64 = 3072.0;
/// Factor from a drum amplitude to the output. A PSG channel swings by half of
/// its peak level around its center.
const DRUM_SCALE: f64 = CHANNEL_OUTPUT_PEAK as f64 / 2.0 / DRUM_REFERENCE_PEAK;

/// Changes that fit into the log without an allocation.
const RESERVED_EVENTS: usize = 2_048;
/// Highest number of samples in one step.
const SAMPLES_PER_STEP: usize = 64;

/// Sound of one drum resonator: a decaying sine wave.
struct DrumVoice {
    frequency_hz: f64,
    time_constant_seconds: f64,
    amplitude: f64,
}

/// The drums in the order of their trigger bits: bass drum, low tom, high tom and
/// snare drum. All values were derived as educated guesses from photos of the
/// board, see the module documentation.
const DRUM_VOICES: [DrumVoice; DRUM_COUNT] = [
    DrumVoice {
        frequency_hz: 50.3,
        time_constant_seconds: 0.1,
        amplitude: 24_000.0,
    },
    DrumVoice {
        frequency_hz: 172.5,
        time_constant_seconds: 0.0385,
        amplitude: 6_400.0,
    },
    DrumVoice {
        frequency_hz: 206.0,
        time_constant_seconds: 0.039,
        amplitude: 9_600.0,
    },
    DrumVoice {
        frequency_hz: 172.5,
        time_constant_seconds: 0.0385,
        amplitude: 12_000.0,
    },
];

save_state::runtime_state! {
/// Oscillation of one drum resonator.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct DrumState {
    current: f64,
    next: f64,
    remaining_samples: u32,
}}

save_state::runtime_state! {
/// Volume and rising trigger lines at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrumEvent {
    cycle: u64,
    /// Volume after the event.
    volume: u8,
    /// One bit for each drum that starts.
    triggers: u8,
}}

save_state::runtime_state! {
/// State of the drum resonators.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DrumsState {
    /// Changes after the last written block in time order.
    events: Vec<DrumEvent>,
    volume: u8,
    /// Oscillations at the next sample.
    drums: [DrumState; DRUM_COUNT],
    /// Volume at the next sample.
    written_volume: u8,
    /// Sample stream of each drum. It starts at the last trigger of its drum.
    sources: [SampleSource; DRUM_COUNT],
}}

/// Coefficients of the two-pole recursion that generates one drum.
#[derive(Debug, Clone, Copy)]
struct DrumRecursion {
    current_factor: f64,
    previous_factor: f64,
    first_sample: f64,
    length_samples: u32,
}

impl DrumRecursion {
    /// Derives the recursion of a drum at the output rate.
    fn new(voice: &DrumVoice) -> Self {
        let sample_rate = f64::from(OUTPUT_SAMPLE_RATE);
        let angle = TAU * voice.frequency_hz / sample_rate;
        let decay = (-1.0 / (voice.time_constant_seconds * sample_rate)).exp();
        Self {
            current_factor: 2.0 * decay * angle.cos(),
            previous_factor: -decay * decay,
            first_sample: voice.amplitude * DRUM_SCALE * decay * angle.sin(),
            length_samples: (DRUM_LENGTH_TIME_CONSTANTS * voice.time_constant_seconds * sample_rate)
                as u32,
        }
    }

    /// Returns the state of a resonator at the start of its oscillation.
    fn trigger(&self) -> DrumState {
        DrumState {
            current: 0.0,
            next: self.first_sample,
            remaining_samples: self.length_samples,
        }
    }

    /// Returns whether a triggered resonator can have the given state. The energy of
    /// the oscillation is highest at the trigger and only falls afterward.
    fn can_reach(&self, state: &DrumState) -> bool {
        let energy = state.next * state.next
            - self.current_factor * state.next * state.current
            - self.previous_factor * state.current * state.current;
        let trigger_energy = self.first_sample * self.first_sample;
        state.remaining_samples <= self.length_samples
            && energy <= trigger_energy * (1.0 + DRUM_ENERGY_TOLERANCE)
    }

    /// Returns the current sample and advances the oscillation.
    fn advance(&self, state: &mut DrumState) -> f32 {
        let sample = state.current;
        let following = self.current_factor * state.next + self.previous_factor * state.current;
        state.current = state.next;
        state.next = following;
        state.remaining_samples -= 1;
        sample as f32
    }
}

/// The four drum resonators with their volume.
pub(super) struct Drums {
    state: DrumsState,
    recursions: [DrumRecursion; DRUM_COUNT],
    cycle_clock: Clock,
}

impl Drums {
    /// Creates silent drums. `cycle_clock` is the clock of all cycle parameters.
    pub(super) fn new(cycle_clock: Clock) -> Self {
        Self {
            state: DrumsState {
                events: Vec::with_capacity(RESERVED_EVENTS),
                volume: FULL_VOLUME,
                drums: [DrumState::default(); DRUM_COUNT],
                written_volume: FULL_VOLUME,
                sources: [SampleSource::new(
                    Rate::from_hertz(OUTPUT_SAMPLE_RATE),
                    cycle_clock.time(0),
                ); DRUM_COUNT],
            },
            recursions: DRUM_VOICES.each_ref().map(DrumRecursion::new),
            cycle_clock,
        }
    }

    /// Captures the oscillations and the waiting changes.
    pub(super) fn capture_state(&self) -> DrumsState {
        self.state.clone()
    }

    /// Checks if resonators can have the given state.
    pub(super) fn validate_state(
        &self,
        state: &DrumsState,
    ) -> Result<(), save_state::StateValidationError> {
        let are_reachable = state
            .drums
            .iter()
            .zip(&self.recursions)
            .all(|(drum, recursion)| recursion.can_reach(drum));
        if !are_reachable || !state.events.is_sorted_by_key(|event| event.cycle) {
            return Err(save_state::StateValidationError::new(
                "AMD-98 drum state is invalid",
            ));
        }
        for source in &state.sources {
            save_state::ValidateState::validate_state(source, &())?;
        }
        Ok(())
    }

    /// Restores a valid state.
    pub(super) fn restore_state(&mut self, state: DrumsState) {
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
    }

    /// Starts the drums with a set bit in `triggers` at `cycle`.
    pub(super) fn trigger(&mut self, triggers: u8, cycle: u64) {
        if triggers != 0 {
            self.log(triggers, cycle);
        }
    }

    /// Changes the linear volume at `cycle`.
    pub(super) fn set_volume(&mut self, volume: u8, cycle: u64) {
        if volume != self.state.volume {
            self.state.volume = volume;
            self.log(0, cycle);
        }
    }

    fn log(&mut self, triggers: u8, cycle: u64) {
        self.state.events.push(DrumEvent {
            cycle,
            volume: self.state.volume,
            triggers,
        });
    }

    /// Writes the sound of the open block of `mixer`.
    pub(super) fn write(&mut self, mixer: &mut StereoMixer) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let time = self.cycle_clock.time(event.cycle);
            self.write_samples(mixer, time);
            self.state.written_volume = event.volume;
            for (bit, recursion) in self.recursions.iter().enumerate() {
                if event.triggers & (1 << bit) != 0 {
                    self.state.drums[bit] = recursion.trigger();
                    self.state.sources[bit].restart(time);
                }
            }
        }
        self.state.events = events;
        self.write_samples(mixer, mixer.block_end());
    }

    /// Writes the samples of all drums before `end`.
    fn write_samples(&mut self, mixer: &mut StereoMixer, end: OutputTime) {
        let state = &mut self.state;
        let gain = f32::from(state.written_volume) / f32::from(FULL_VOLUME);
        let drums = state.drums.iter_mut().zip(&mut state.sources);
        for ((drum, source), recursion) in drums.zip(&self.recursions) {
            let mut remaining = source.samples_before(end);
            while remaining > 0 {
                if drum.remaining_samples == 0 {
                    source.skip(remaining);
                    break;
                }
                let count = remaining
                    .min(SAMPLES_PER_STEP)
                    .min(drum.remaining_samples as usize);
                let mut samples = [0.0; SAMPLES_PER_STEP];
                for sample in &mut samples[..count] {
                    *sample = recursion.advance(drum);
                }
                source.write_mono(mixer, [gain; 2], &samples[..count]);
                remaining -= count;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use test_support::{
        allocation::count_allocations,
        sound::{DELAY_TOLERANCE, assert_close, time_shift},
    };

    use super::*;

    /// 500 cycles are 3 output frames.
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(8_000_000));
    const FRAME_CLOCK: Clock = Clock::new(Rate::from_hertz(OUTPUT_SAMPLE_RATE));
    /// Delay of the mixer in frames.
    const MIXER_DELAY: usize = 47;

    /// Change of the inputs of the drums.
    #[derive(Clone, Copy)]
    enum Action {
        Trigger(u8),
        Volume(u8),
    }

    /// Plays `actions` in blocks of `block_cycles` and returns the left channel.
    fn play(
        drums: &mut Drums,
        mixer: &mut StereoMixer,
        actions: &[(u64, Action)],
        block_cycles: u64,
        cycles: std::ops::Range<u64>,
    ) -> Vec<f32> {
        let mut frames = Vec::new();
        let mut output = vec![0.0; 200_000];
        let mut start = cycles.start;
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            for &(cycle, action) in actions {
                if (start..end).contains(&cycle) {
                    match action {
                        Action::Trigger(triggers) => drums.trigger(triggers, cycle),
                        Action::Volume(volume) => drums.set_volume(volume, cycle),
                    }
                }
            }
            mixer.open_block(CYCLE_CLOCK.time(end));
            drums.write(mixer);
            let count = mixer.read(1.0, &mut output);
            for frame in output[..count].as_chunks::<2>().0 {
                assert_eq!(frame[0], frame[1]);
                frames.push(frame[0]);
            }
            start = end;
        }
        frames
    }

    /// Output of samples from a function of the output frame.
    fn play_samples(frames: u64, sample: impl Fn(u64) -> f64) -> Vec<f32> {
        play_samples_from(FRAME_CLOCK.time(0), frames, sample)
    }

    /// Output of `frames` frames of samples at the output rate from `start` on. The function gets
    /// the number of the sample.
    fn play_samples_from(start: OutputTime, frames: u64, sample: impl Fn(u64) -> f64) -> Vec<f32> {
        let mut mixer = StereoMixer::default();
        mixer.open_block(FRAME_CLOCK.time(frames));
        let mut source = SampleSource::new(Rate::from_hertz(OUTPUT_SAMPLE_RATE), start);
        let count = source.samples_before(FRAME_CLOCK.time(frames)) as u64;
        let samples: Vec<f32> = (0..count).map(|index| sample(index) as f32).collect();
        source.write_mono(&mut mixer, [1.0; 2], &samples);
        let mut output = vec![0.0; 2 * frames as usize];
        mixer.read(1.0, &mut output);
        output.into_iter().step_by(2).collect()
    }

    /// Exact oscillation of a drum at `samples` after its start.
    fn oscillation(drum: usize, samples: u64) -> f64 {
        let voice = &DRUM_VOICES[drum];
        let time = samples as f64 / f64::from(OUTPUT_SAMPLE_RATE);
        voice.amplitude
            * DRUM_SCALE
            * (-time / voice.time_constant_seconds).exp()
            * (TAU * voice.frequency_hz * time).sin()
    }

    #[test]
    fn drums_start_at_the_time_of_their_trigger() {
        for cycle in [0, 50_000, 50_001, 50_166, 50_167] {
            for drum in 0..DRUM_COUNT {
                let expected = play_samples_from(CYCLE_CLOCK.time(cycle), 3_000, |sample| {
                    oscillation(drum, sample)
                });
                let actions = [(cycle, Action::Trigger(1 << drum))];
                for block_cycles in [500_000, 40_000, 7_919, 83] {
                    let output = play(
                        &mut Drums::new(CYCLE_CLOCK),
                        &mut StereoMixer::default(),
                        &actions,
                        block_cycles,
                        0..500_000,
                    );
                    assert_close(&output, &expected, 2e-6);
                }
            }
        }
    }

    #[test]
    fn drums_have_the_common_delay_from_their_trigger() {
        /// Clock with 1000 cycles in one output frame.
        const FINE_CLOCK: Clock = Clock::new(Rate::from_hertz(48_000_000));
        /// Number of output frames.
        const FRAMES: u64 = 3_000;
        for trigger_cycle in [300_001, 300_500, 300_999] {
            let trigger_frame = trigger_cycle as f64 / 1_000.0;
            for (drum, voice) in DRUM_VOICES.iter().enumerate() {
                let mut drums = Drums::new(FINE_CLOCK);
                let mut mixer = StereoMixer::default();
                drums.trigger(1 << drum, trigger_cycle);
                mixer.open_block(FRAME_CLOCK.time(FRAMES));
                drums.write(&mut mixer);
                let mut stereo = vec![0.0; 2 * FRAMES as usize];
                assert_eq!(mixer.read(1.0, &mut stereo), stereo.len());
                let output: Vec<f32> = stereo.into_iter().step_by(2).collect();
                let reference: Vec<f32> = (0..output.len())
                    .map(|frame| {
                        let elapsed = frame as f64 - MIXER_DELAY as f64 - trigger_frame;
                        let time = elapsed.max(0.0) / f64::from(OUTPUT_SAMPLE_RATE);
                        let level = voice.amplitude
                            * DRUM_SCALE
                            * (-time / voice.time_constant_seconds).exp()
                            * (TAU * voice.frequency_hz * time).sin();
                        level as f32
                    })
                    .collect();
                let error = time_shift(&output, &reference);
                assert!(
                    error.abs() < DELAY_TOLERANCE,
                    "drum {drum} at frame {trigger_frame}: {error} frames"
                );
            }
        }
    }

    #[test]
    fn trigger_restarts_its_drum_and_keeps_the_others() {
        let actions = [(0, Action::Trigger(0x03)), (100_000, Action::Trigger(0x02))];
        let output = play(
            &mut Drums::new(CYCLE_CLOCK),
            &mut StereoMixer::default(),
            &actions,
            40_000,
            0..500_000,
        );
        let expected = play_samples(3_000, |frame| {
            let restarted = if frame < 600 { frame } else { frame - 600 };
            oscillation(0, frame) + oscillation(1, restarted)
        });
        assert_close(&output, &expected, 2e-6);
    }

    #[test]
    fn volume_applies_at_the_time_of_each_sample() {
        let actions = [
            (0, Action::Trigger(0x04)),
            (50_001, Action::Volume(51)),
            (100_000, Action::Volume(0)),
            (150_000, Action::Volume(255)),
        ];
        let output = play(
            &mut Drums::new(CYCLE_CLOCK),
            &mut StereoMixer::default(),
            &actions,
            40_000,
            0..500_000,
        );
        let expected = play_samples(3_000, |frame| {
            let gain = match frame {
                0..=300 => 1.0,
                301..=599 => 0.2,
                600..=899 => 0.0,
                _ => 1.0,
            };
            gain * oscillation(2, frame)
        });
        assert_close(&output, &expected, 2e-6);
    }

    #[test]
    fn drums_ring_with_their_frequency_decay_and_level() {
        let expected = [
            (50.3, 0.1, 24_000.0),
            (172.5, 0.0385, 6_400.0),
            (206.0, 0.039, 9_600.0),
            (172.5, 0.0385, 12_000.0),
        ];
        let sample_rate = f64::from(OUTPUT_SAMPLE_RATE);
        for (bit, (frequency, time_constant, amplitude)) in expected.into_iter().enumerate() {
            let output = play(
                &mut Drums::new(CYCLE_CLOCK),
                &mut StereoMixer::default(),
                &[(0, Action::Trigger(1 << bit))],
                40_000,
                0..2_000_000,
            );
            let sound: Vec<f64> = output[MIXER_DELAY..]
                .iter()
                .map(|sample| f64::from(*sample))
                .collect();

            let crossings: Vec<f64> = sound
                .windows(2)
                .enumerate()
                .skip(1)
                .filter(|(_, pair)| pair[0] < 0.0 && pair[1] >= 0.0)
                .map(|(index, pair)| index as f64 + pair[0] / (pair[0] - pair[1]))
                .collect();
            let periods = (crossings.len() - 1) as f64;
            let measured_frequency =
                periods * sample_rate / (crossings[crossings.len() - 1] - crossings[0]);
            assert!((measured_frequency / frequency - 1.0).abs() < 0.001);

            let period_samples = (sample_rate / frequency).round() as usize;
            let energy = |start: usize| -> f64 {
                sound[start..start + period_samples]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum()
            };
            let distance = 4 * period_samples;
            let measured_time_constant =
                2.0 * distance as f64 / sample_rate / (energy(0) / energy(distance)).ln();
            assert!((measured_time_constant / time_constant - 1.0).abs() < 0.01);

            let quarter_period = 0.25 / frequency;
            let peak = sound[(quarter_period * sample_rate).round() as usize];
            let expected_peak = amplitude * DRUM_SCALE * (-quarter_period / time_constant).exp();
            assert!((peak / expected_peak - 1.0).abs() < 0.01);
        }
    }

    #[test]
    fn drum_ends_in_silence() {
        let output = play(
            &mut Drums::new(CYCLE_CLOCK),
            &mut StereoMixer::default(),
            &[(0, Action::Trigger(0x02))],
            40_000,
            0..8_000_000,
        );
        assert!(output[1_000..2_000].iter().any(|sample| *sample != 0.0));
        assert!(output[24_000..].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn unreachable_states_are_rejected() {
        let mut drums = Drums::new(CYCLE_CLOCK);
        let actions = [(0, Action::Trigger(0x01))];
        play(&mut drums, &mut StereoMixer::default(), &actions, 1, 0..1);
        let valid = drums.capture_state();
        assert!(drums.validate_state(&valid).is_ok());
        let length = drums.recursions[0].length_samples;
        let peak = drums.recursions[0].first_sample;
        for (current, next, remaining_samples) in [
            (0.0, f64::NAN, length),
            (f64::MAX, -f64::MAX, length),
            (peak * 10.0, -peak * 10.0, length),
            (0.0, peak, length + 1),
        ] {
            let mut state = valid.clone();
            state.drums[0] = DrumState {
                current,
                next,
                remaining_samples,
            };
            assert!(drums.validate_state(&state).is_err());
        }
        drums.trigger(0x01, 20);
        drums.trigger(0x01, 10);
        assert!(drums.validate_state(&drums.capture_state()).is_err());
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 40_000;
        let mut mixer = StereoMixer::default();
        let mut drums = Drums::new(CYCLE_CLOCK);
        let mut output = [0.0; 480];
        let (allocations, ()) = count_allocations(|| {
            for block in 0..20 {
                let start = block * BLOCK_CYCLES;
                for event in 0..RESERVED_EVENTS as u64 / 2 {
                    drums.trigger(event as u8 % 16, start + event * 39);
                    drums.set_volume(event as u8, start + event * 39);
                }
                mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                drums.write(&mut mixer);
                mixer.read(1.0, &mut output);
            }
        });
        assert_eq!(allocations, 0);
    }
}
