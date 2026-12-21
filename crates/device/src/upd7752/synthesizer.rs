//! Vocal tract synthesis of the uPD7752.
//!
//! A fifth-order lattice IIR filter gets a pitched impulse train and noise. The
//! coefficients change linearly over a parameter frame.

use save_state::StateValidationError;

/// Bytes per uploaded parameter frame.
pub(super) const FRAME_PARAM_COUNT: usize = 7;

/// Number of samples in the longest parameter frame.
pub(super) const LONGEST_FRAME: u32 = 240;

/// Number of filter stages.
const STAGES: usize = 5;

/// Pitch period for a period register up to 0.
const FALLBACK_PITCH_PERIOD: i32 = 128;

/// Highest number of samples between two excitation impulses.
const LONGEST_PITCH_COUNT: i32 = 32_768;

/// Per-sample amplitude curve (16 steps).
const AMP_TABLE: [i32; 16] = [0, 1, 1, 2, 3, 4, 5, 7, 9, 13, 17, 23, 31, 42, 56, 75];

// Polynomial coefficients (ascending power) for the IIR1 and IIR2 tap curves, one polynomial
// per index region: IIR1 spans three regions of the 7-bit frequency index, IIR2 two regions of
// the 6-bit bandwidth index (mirrored across index bit 4). Each polynomial takes the
// region-local index and yields the coefficient for that index.
const IIR1_POLY_REGION_A: [f64; 7] = [
    1.1427853896e4,
    -3.0088657295e1,
    6.9599400365e-1,
    -4.4758410897e-1,
    2.8002578942e-2,
    -1.1634122946e-3,
    1.6075801604e-5,
];
const IIR1_POLY_REGION_B: [f64; 6] = [
    -1.1238937699e4,
    3.3723713072e1,
    8.5831859088e0,
    -6.0085389177e-1,
    4.3365348085e-2,
    -7.7064321401e-4,
];
const IIR1_POLY_REGION_C: [f64; 9] = [
    1.1586802863e4,
    -2.5230190730e1,
    7.1928542621e0,
    -1.0654315388e0,
    7.5635833804e-2,
    -3.0481641418e-3,
    6.8972854733e-5,
    -8.3499775402e-7,
    4.1387532205e-9,
];
const IIR2_POLY_REGION_LOW: [f64; 6] = [
    8.1911798246e3,
    -6.5544308166e1,
    -2.1230342543e1,
    2.7102261454e0,
    -4.6743272210e-1,
    1.8054397873e-2,
];
const IIR2_POLY_REGION_HIGH: [f64; 7] = [
    -6.7393184985e3,
    2.4094539284e2,
    1.9035031920e1,
    5.7453634973e0,
    -7.4321432576e-1,
    7.7670774918e-2,
    -2.9691262498e-3,
];

/// Evaluates a polynomial (ascending-power coefficients) at `x` via Horner's method.
const fn evaluate_polynomial(coefficients: &[f64], x: f64) -> f64 {
    let mut accumulator = 0.0;
    let mut index = coefficients.len();
    while index > 0 {
        index -= 1;
        accumulator = accumulator * x + coefficients[index];
    }
    accumulator
}

/// Rounds to the nearest integer (ties away from zero).
const fn round_to_i32(value: f64) -> i32 {
    if value >= 0.0 {
        (value + 0.5) as i32
    } else {
        (value - 0.5) as i32
    }
}

/// Builds the IIR1 tap curve over the full frequency index.
const fn iir1_table() -> [i32; 128] {
    let mut table = [0i32; 128];
    let mut index = 0;
    while index < 128 {
        let value = if index < 32 {
            evaluate_polynomial(&IIR1_POLY_REGION_A, index as f64)
        } else if index < 64 {
            evaluate_polynomial(&IIR1_POLY_REGION_B, (index - 32) as f64)
        } else {
            evaluate_polynomial(&IIR1_POLY_REGION_C, (index - 64) as f64)
        };
        table[index] = round_to_i32(value);
        index += 1;
    }
    table
}

/// Builds the IIR2 tap curve over the bandwidth index; index bit 4 mirrors the magnitude, so
/// the low four bits select the coefficient.
const fn iir2_table() -> [i32; 64] {
    let mut table = [0i32; 64];
    let mut index = 0;
    while index < 64 {
        let local = (index & 0x0F) as f64;
        let value = if index < 32 {
            evaluate_polynomial(&IIR2_POLY_REGION_LOW, local)
        } else {
            evaluate_polynomial(&IIR2_POLY_REGION_HIGH, local)
        };
        table[index] = round_to_i32(value);
        index += 1;
    }
    table
}

/// `y[n-1]` feedback tap of each formant resonator. Indexed by the frequency parameter it sets
/// the formant centre frequency (the cosine of the pole angle); indexed by `2*bandwidth+1` it
/// supplies the bandwidth-dependent gain.
const IIR1: [i32; 128] = iir1_table();
/// `y[n-2]` feedback tap of each formant resonator: the squared pole radius that sets the
/// resonance bandwidth, indexed by the bandwidth parameter.
const IIR2: [i32; 64] = iir2_table();

/// Default filter frequency coefficients at the start of an utterance.
const DEFAULT_F: [i32; STAGES] = [126, 64, 121, 111, 96];
/// Default filter bandwidth coefficients at the start of an utterance.
const DEFAULT_B: [i32; STAGES] = [9, 4, 9, 9, 11];
/// Default pitch period at the start of an utterance.
const DEFAULT_PITCH: i32 = 30;

/// Per-stage output clamp applied inside the filter cascade.
pub(super) const STAGE_CLAMP: i32 = 8192;

/// Converts an integer to 16.16 fixed point.
fn to_fixed(value: i32) -> i32 {
    value << 16
}

/// Start value of the noise generator.
const NOISE_SEED: u32 = 0x1357_9BDF;

/// Converts a 16.16 fixed-point value back to an integer (sign-preserving).
fn from_fixed(value: i32) -> i32 {
    value >> 16
}

save_state::runtime_state! {
/// Filter and excitation parameters in 16.16 fixed point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Coefficients {
    /// Filter frequencies.
    frequency: [i32; STAGES],
    /// Filter bandwidths.
    bandwidth: [i32; STAGES],
    amplitude: i32,
    /// Pitch period.
    pitch: i32,
}}

impl Coefficients {
    /// Values at the start of an utterance.
    fn initial() -> Self {
        Self {
            frequency: DEFAULT_F.map(to_fixed),
            bandwidth: DEFAULT_B.map(to_fixed),
            amplitude: 0,
            pitch: to_fixed(DEFAULT_PITCH),
        }
    }

    /// Values without a change.
    const fn zero() -> Self {
        Self {
            frequency: [0; STAGES],
            bandwidth: [0; STAGES],
            amplitude: 0,
            pitch: 0,
        }
    }

    /// Combines all values of two sets.
    fn combine(&self, other: &Self, combine: impl Fn(i32, i32) -> i32) -> Self {
        let combine_stages = |first: &[i32; STAGES], second: &[i32; STAGES]| {
            std::array::from_fn(|stage| combine(first[stage], second[stage]))
        };
        Self {
            frequency: combine_stages(&self.frequency, &other.frequency),
            bandwidth: combine_stages(&self.bandwidth, &other.bandwidth),
            amplitude: combine(self.amplitude, other.amplitude),
            pitch: combine(self.pitch, other.pitch),
        }
    }

    /// Values at the end of a frame with `parameters`.
    fn after_frame(&self, parameters: &[u8; FRAME_PARAM_COUNT]) -> Self {
        let quantize_shift = u32::from(parameters[0] & 4 != 0);
        let mut deltas = Self::zero();
        for stage in 0..STAGES {
            let value = parameters[stage + 1];
            deltas.frequency[stage] = to_fixed(sign_extend(value >> 3, 5) << quantize_shift);
            deltas.bandwidth[stage] = to_fixed(sign_extend(value, 3) << quantize_shift);
        }
        deltas.pitch = to_fixed(sign_extend(parameters[6], 3));
        Self {
            amplitude: to_fixed(i32::from(parameters[6] >> 4)),
            ..self.combine(&deltas, i32::wrapping_add)
        }
    }

    /// Index of the amplitude curve.
    fn amplitude_index(&self) -> usize {
        from_fixed(self.amplitude).clamp(0, 15) as usize
    }
}

/// Reads the low `bits` of a value as a signed number.
const fn sign_extend(value: u8, bits: u32) -> i32 {
    let unused = u8::BITS - bits;
    ((value << unused) as i8 >> unused) as i32
}

save_state::runtime_state! {
/// Synthesizer that makes one sample after the other.
///
/// Speech continues with the parameters of the last frame until the next one
/// starts. This continuation has at most the length of the last frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Synthesizer {
    coefficients: Coefficients,
    /// Change of the coefficients for each sample.
    increments: Coefficients,
    /// Coefficients at the end of the frame.
    targets: Coefficients,
    /// Last two outputs of every filter stage.
    history: [[i32; 2]; STAGES],
    /// Samples since the last excitation impulse.
    pitch_count: i32,
    has_impulses: bool,
    has_noise: bool,
    /// State of the noise generator.
    noise: u32,
    /// Samples until the end of the frame.
    frame_samples: u32,
    /// Samples that can follow the end of the frame.
    continuation_samples: u32,
    /// Whether the utterance continues after the frame.
    is_speaking: bool,
    /// Whether the next frame starts with the initial coefficients and an empty filter.
    is_reset_pending: bool,
}}

impl Synthesizer {
    /// Creates a silent synthesizer.
    pub(super) fn new() -> Self {
        Self {
            coefficients: Coefficients::initial(),
            increments: Coefficients::zero(),
            targets: Coefficients::initial(),
            history: [[0; 2]; STAGES],
            pitch_count: 0,
            has_impulses: false,
            has_noise: false,
            noise: NOISE_SEED,
            frame_samples: 0,
            continuation_samples: 0,
            is_speaking: false,
            is_reset_pending: false,
        }
    }

    /// Checks if the synthesizer can reach this state.
    pub(super) fn validate_state(&self) -> Result<(), StateValidationError> {
        let is_history_valid = self
            .history
            .iter()
            .flatten()
            .all(|value| (-STAGE_CLAMP..STAGE_CLAMP).contains(value));
        if is_history_valid
            && (0..=LONGEST_PITCH_COUNT).contains(&self.pitch_count)
            && self.frame_samples <= LONGEST_FRAME
            && self.continuation_samples <= LONGEST_FRAME
        {
            Ok(())
        } else {
            Err(StateValidationError::new(
                "uPD7752 synthesizer state is invalid",
            ))
        }
    }

    /// Gives the filter an output that it cannot reach.
    #[cfg(test)]
    pub(super) fn set_invalid(&mut self) {
        self.history[0][0] = STAGE_CLAMP;
    }

    /// Starts a frame with `sample_count` samples. It replaces the rest of the present one.
    pub(super) fn start_frame(&mut self, parameters: &[u8; FRAME_PARAM_COUNT], sample_count: u32) {
        self.coefficients = self.targets;
        if self.is_reset_pending {
            self.is_reset_pending = false;
            self.coefficients = Coefficients::initial();
            self.history = [[0; 2]; STAGES];
            self.pitch_count = 0;
        }
        self.targets = self.coefficients.after_frame(parameters);
        self.increments = self.targets.combine(&self.coefficients, |target, start| {
            target.wrapping_sub(start) / sample_count as i32
        });
        let is_mixed = parameters[6] & 4 != 0;
        let is_voiced = parameters[0] & 1 != 0;
        self.has_impulses = is_voiced || is_mixed;
        self.has_noise = !is_voiced || is_mixed;
        self.frame_samples = sample_count;
        self.continuation_samples = sample_count;
        self.is_speaking = true;
    }

    /// Ends the utterance. The present frame plays to its end.
    pub(super) fn stop(&mut self) {
        self.is_speaking = false;
    }

    /// Ends the utterance. The next frame starts with the initial coefficients.
    pub(super) fn reset(&mut self) {
        self.stop();
        self.is_reset_pending = true;
    }

    /// Next sample between -[`STAGE_CLAMP`] and [`STAGE_CLAMP`]. Silence gives `None`.
    pub(super) fn next_sample(&mut self) -> Option<i32> {
        if self.frame_samples > 0 {
            let sample = self.synthesize();
            self.frame_samples -= 1;
            self.coefficients = if self.frame_samples > 0 {
                self.coefficients
                    .combine(&self.increments, i32::wrapping_add)
            } else {
                self.targets
            };
            Some(sample)
        } else if self.is_speaking && self.continuation_samples > 0 {
            self.continuation_samples -= 1;
            Some(self.synthesize())
        } else {
            None
        }
    }

    /// Runs the excitation and the filter for one sample.
    fn synthesize(&mut self) -> i32 {
        let coefficients = &self.coefficients;
        let amplitude = AMP_TABLE[coefficients.amplitude_index()];
        let mut output = 0;

        let period = from_fixed(coefficients.pitch);
        let period = if period > 0 {
            period
        } else {
            FALLBACK_PITCH_PERIOD
        };
        if self.pitch_count > period {
            if self.has_impulses {
                output = amplitude * 16 - 1;
            }
            self.pitch_count = 0;
        }
        self.pitch_count += 1;

        if self.has_noise && next_noise_bit(&mut self.noise) {
            output += amplitude * 4 - 1;
        }

        for (stage, history) in self.history.iter_mut().enumerate() {
            let frequency = from_fixed(coefficients.frequency[stage]);
            let bandwidth = from_fixed(coefficients.bandwidth[stage]);
            let frequency_index = (frequency & 0x7F) as usize;
            let bandwidth_index = (bandwidth & 0x3F) as usize;
            let bandwidth_gain_index = ((bandwidth * 2 + 1) & 0x7F) as usize;

            let term = history[0] * IIR1[frequency_index] / STAGE_CLAMP;
            output += term * IIR1[bandwidth_gain_index] / STAGE_CLAMP;
            output -= history[1] * IIR2[bandwidth_index] / STAGE_CLAMP;
            output = output.clamp(-STAGE_CLAMP, STAGE_CLAMP - 1);
            *history = [output, history[0]];
        }
        output
    }
}

/// Advances the xorshift32 noise generator and returns its lowest bit.
fn next_noise_bit(noise: &mut u32) -> bool {
    *noise ^= *noise << 13;
    *noise ^= *noise >> 17;
    *noise ^= *noise << 5;
    *noise & 1 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_SIZE: u32 = 120;
    /// Frame with impulses and wide steps of the filter.
    const VOICED: [u8; FRAME_PARAM_COUNT] = [0x19, 0x55, 0x8A, 0x13, 0x28, 0x1F, 0xF1];

    fn take_samples(synthesizer: &mut Synthesizer, count: u32) -> Vec<i32> {
        (0..count)
            .map(|_| synthesizer.next_sample().expect("the speech continues"))
            .collect()
    }

    #[test]
    fn samples_match_the_reference_values() {
        const FRAMES: [[u8; FRAME_PARAM_COUNT]; 8] = [
            VOICED,
            [0x19, 0, 0, 0, 0, 0, 0xD3],
            [0x19, 0, 0, 0, 0, 0, 0x7E],
            [0x0C, 0xF8, 0x4B, 0x9C, 0x07, 0xE2, 0xA5],
            [0x08, 0x21, 0x33, 0xC4, 0x5D, 0x10, 0xF0],
            [0x0D, 0x7F, 0xD2, 0x38, 0xA1, 0x46, 0x92],
            [0x09, 0x88, 0x10, 0x20, 0x41, 0x05, 0xF3],
            [0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04],
        ];
        /// Every 32nd sample.
        const EXPECTED: [i32; 30] = [
            31, 202, 324, 436, 500, 668, 17, -115, -58, 42, 1, 2, 188, 1074, 8191, 8191, 8191,
            6196, 8191, -8192, 8191, 8191, 747, -947, 5483, 3981, -8192, -8192, 5286, 8191,
        ];
        let mut synthesizer = Synthesizer::new();
        let mut samples = Vec::new();
        for parameters in FRAMES {
            synthesizer.start_frame(&parameters, FRAME_SIZE);
            samples.extend(take_samples(&mut synthesizer, FRAME_SIZE));
        }
        let selected: Vec<i32> = samples.iter().copied().skip(31).step_by(32).collect();
        assert_eq!(selected, EXPECTED);
        assert_eq!(samples.iter().sum::<i32>(), 819_749);
        assert_eq!(
            samples.iter().map(|sample| sample.abs()).sum::<i32>(),
            3_262_991
        );
    }

    #[test]
    fn speech_continues_for_at_most_one_frame() {
        let mut synthesizer = Synthesizer::new();
        synthesizer.start_frame(&VOICED, FRAME_SIZE);
        let speech = take_samples(&mut synthesizer, 2 * FRAME_SIZE);
        assert!(
            speech[FRAME_SIZE as usize..]
                .iter()
                .any(|sample| *sample != 0)
        );
        assert_eq!(synthesizer.next_sample(), None);
        assert_eq!(synthesizer.coefficients, synthesizer.targets);
    }

    #[test]
    fn continuation_keeps_the_parameters_of_the_next_frame() {
        let mut direct = Synthesizer::new();
        direct.start_frame(&VOICED, FRAME_SIZE);
        take_samples(&mut direct, FRAME_SIZE);
        let mut continued = direct.clone();
        take_samples(&mut continued, 50);
        for synthesizer in [&mut direct, &mut continued] {
            synthesizer.start_frame(&VOICED, FRAME_SIZE);
        }
        assert_eq!(direct.coefficients, continued.coefficients);
        assert_eq!(direct.targets, continued.targets);
    }

    #[test]
    fn stop_and_reset_play_the_present_frame_to_its_end() {
        for change in [Synthesizer::stop, Synthesizer::reset] {
            let mut speaking = Synthesizer::new();
            speaking.start_frame(&VOICED, FRAME_SIZE);
            take_samples(&mut speaking, 30);
            let mut ended = speaking.clone();
            change(&mut ended);
            let rest = FRAME_SIZE - 30;
            assert_eq!(
                take_samples(&mut ended, rest),
                take_samples(&mut speaking, rest)
            );
            assert_eq!(ended.next_sample(), None);
        }
    }

    #[test]
    fn frame_after_a_reset_equals_the_first_frame() {
        // Impulses alone do not depend on the noise generator.
        let mut synthesizer = Synthesizer::new();
        synthesizer.start_frame(&VOICED, FRAME_SIZE);
        let expected = take_samples(&mut synthesizer, FRAME_SIZE);
        synthesizer.reset();
        synthesizer.start_frame(&VOICED, FRAME_SIZE);
        assert_eq!(take_samples(&mut synthesizer, FRAME_SIZE), expected);
    }

    #[test]
    fn every_parameter_sequence_stays_in_range() {
        let mut state = 1u32;
        // Constant steps of the filter overflow the fixed point values after about 1000 frames.
        for is_random in [false, true] {
            let mut synthesizer = Synthesizer::new();
            for _ in 0..5_000 {
                let mut parameters = [0x7B; FRAME_PARAM_COUNT];
                if is_random {
                    parameters = parameters.map(|_| {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (state >> 16) as u8
                    });
                }
                parameters[0] |= 4;
                synthesizer.start_frame(&parameters, 80);
                take_samples(&mut synthesizer, 81);
                synthesizer.validate_state().unwrap();
            }
        }
    }

    #[test]
    fn unreachable_states_are_rejected() {
        let valid = Synthesizer::new();
        assert!(valid.validate_state().is_ok());
        let changes: [fn(&mut Synthesizer); 4] = [
            |state| state.history[2][1] = i32::MAX,
            |state| state.pitch_count = -1,
            |state| state.frame_samples = LONGEST_FRAME + 1,
            |state| state.continuation_samples = u32::MAX,
        ];
        for change in changes {
            let mut state = valid.clone();
            change(&mut state);
            assert!(state.validate_state().is_err());
        }
    }
}
