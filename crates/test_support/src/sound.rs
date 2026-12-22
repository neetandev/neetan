//! Test tones and measurements of output samples.
//!
//! All measurements take one channel at 48000 Hz. Components of a spectrum have a distance of 48000 Hz
//! divided by the number of samples. [`sine`] and the measurements of foreign components use a Kaiser
//! window. The other measurements weight all samples equally. Every measurement panics at a sample that
//! is NaN or infinite.

use std::f64::consts::{PI, TAU};

/// Rate of the output samples in Hz.
const OUTPUT_HERTZ: f64 = 48_000.0;

/// Highest audible frequency in Hz.
const AUDIBLE_EDGE_HERTZ: f64 = 20_000.0;

/// Shape of the Kaiser window. The side lobes are below -160 dB.
const WINDOW_SHAPE: f64 = 20.0;

/// Components on each side of a tone that belong to its main lobe in the Kaiser window.
const MAIN_LOBE_COMPONENTS: f64 = 8.0;

/// Lowest measured level in relation to the full scale. It is -240 dB.
const LOWEST_RATIO: f64 = 1e-12;

/// Highest difference between the last sample of a rise and its level in relation to the level.
const RISE_TOLERANCE: f64 = 1e-3;

/// Highest distance of a sine from a whole number of periods.
const PERIOD_TOLERANCE: f64 = 1e-6;

/// Highest frequency in Hz of the distortion of a sine wave.
const DISTORTION_EDGE_HERTZ: f64 = 5_000.0;

/// Counts of a counter in one second of a stream of counts.
const COUNTS_PER_SECOND: f64 = 16_000.0;

/// Number of counts in a stream of counts. They last 0.4 seconds.
const STREAM_COUNTS: u32 = 6_400;

/// Smallest step that a step measurement accepts in relation to the full scale.
const SMALLEST_STEP: f64 = 1e-3;

/// Frames of a step measurement before the edge and after the response of the step.
const STEP_MARGIN_FRAMES: usize = 16;

/// Highest difference in frames between the measured delay of a source and the common delay, and
/// between the delays of two sources of one machine.
///
/// One frame lasts 20.8 microseconds, and the tolerance is 21 nanoseconds. The edges of all sources
/// have exact times, and the kernels of the mixer have linear phase. The rest of a measurement comes
/// from the rounding of the samples to `f32` and from the ripple of the kernels below -96 dB. The
/// tolerance catches an error of one output frame, of one sample of any stream and of one cycle of
/// a CPU clock up to 48 MHz. One cycle of a CPU clock from 50 MHz to 66 MHz lasts 0.00073 to
/// 0.00096 frames and lies below the tolerance.
pub const DELAY_TOLERANCE: f64 = 1e-3;

/// Number of samples at the end of the output that [`measure_tone`] and [`measure_aliasing`] analyze.
pub const ANALYSIS_FRAMES: usize = 1 << 14;

/// Frames after which the output of a start at time 0 is settled.
pub const SETTLED_FRAMES: usize = 200;

/// Encoding of a PCM sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    /// 8 bits with a sign.
    Signed8,
    /// 8 bits with the zero level at 128.
    Unsigned8,
    /// 16 bits with a sign and the low byte first.
    Signed16Little,
    /// 16 bits with a sign and the high byte first.
    Signed16Big,
}

impl SampleFormat {
    /// Encodes `frames` frames of a sine wave with full level and the same sample on all `channels`.
    pub fn tone(self, channels: usize, frames: usize, frequency: f64, sample_rate: f64) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in 0..frames {
            let sample = (TAU * frequency * (frame as f64 / sample_rate)).sin();
            for _ in 0..channels {
                self.append(&mut bytes, sample);
            }
        }
        bytes
    }

    /// Appends a sample between -1 and 1.
    fn append(self, bytes: &mut Vec<u8>, sample: f64) {
        let byte_level = sample * f64::from(i8::MAX);
        let word = (sample * f64::from(i16::MAX)) as i16;
        match self {
            Self::Signed8 => bytes.push(byte_level as i8 as u8),
            Self::Unsigned8 => bytes.push((byte_level + 128.0) as u8),
            Self::Signed16Little => bytes.extend(word.to_le_bytes()),
            Self::Signed16Big => bytes.extend(word.to_be_bytes()),
        }
    }
}

/// Cycles and counts of a sine wave for 0.4 seconds at 16000 counts a second.
pub fn sine_counts(
    frequency: f64,
    cycle_hertz: u32,
    middle: f64,
    amplitude: f64,
) -> Vec<(u64, u8)> {
    (0..STREAM_COUNTS)
        .map(|index| {
            let seconds = f64::from(index) / COUNTS_PER_SECOND;
            let sine = (TAU * frequency * seconds).sin();
            let cycle = (seconds * f64::from(cycle_hertz)).round() as u64;
            (cycle, (middle + amplitude * sine).round() as u8)
        })
        .collect()
}

/// Properties of one tone in the output.
#[derive(Clone, Copy, Debug)]
pub struct Tone {
    /// Gain relative to the expected amplitude in dB.
    pub gain: f64,
    /// Measured delay in output frames.
    pub delay: f64,
}

/// Measures a tone that starts as a sine at time 0 with `amplitude`.
///
/// The delay is `expected_delay` plus the error from the phase.
pub fn measure_tone(output: &[f32], frequency: f64, amplitude: f64, expected_delay: usize) -> Tone {
    let analyzed = analyzed_part(output);
    let start = output.len() - analyzed.len();
    let start_time = start as f64 - expected_delay as f64;
    let (measured, phase) = sine(analyzed, frequency, start_time);
    Tone {
        gain: decibels(measured / amplitude),
        delay: expected_delay as f64 - phase / angular_step(frequency),
    }
}

/// Amplitude and phase of a sine with `frequency`. The first sample has the time `start` in frames.
///
/// Other tones and the mean level need a distance of at least eight components. Panics when
/// `frequency` is below four components. There the sine overlaps its own mirror image.
pub fn sine(output: &[f32], frequency: f64, start: f64) -> (f64, f64) {
    let component = frequency * output.len() as f64 / OUTPUT_HERTZ;
    assert!(
        2.0 * component >= MAIN_LOBE_COMPONENTS,
        "{} samples are too short for {frequency} Hz",
        output.len()
    );
    let (samples, weight_sum) = windowed(output);
    let [in_phase, quadrature] = project(samples.into_iter(), frequency, start);
    (
        2.0 * in_phase.hypot(quadrature) / weight_sum,
        quadrature.atan2(in_phase),
    )
}

/// Level of a sine with `frequency` and the level of all other tones below 5 kHz in relation to it.
///
/// The first sample has the time `start` in frames. The level is negative for an inverted sine. The
/// mean level does not count as a tone. The distortion of an output without the sine is not finite.
/// Panics when the output does not hold a whole number of periods.
pub fn sine_level_and_distortion(output: &[f32], frequency: f64, start: f64) -> (f64, f64) {
    let samples: Vec<f64> = finite_samples(output).collect();
    let length = samples.len() as f64;
    let periods = frequency * length / OUTPUT_HERTZ;
    let sine_component = periods.round();
    assert!(
        sine_component > 0.0 && (periods - sine_component).abs() < PERIOD_TOLERANCE,
        "the output holds {periods} periods"
    );
    let measure = |frequency: f64| {
        project(samples.iter().copied(), frequency, start).map(|sum| 2.0 * sum / length)
    };
    let [level, _] = measure(frequency);
    let distance = OUTPUT_HERTZ / length;
    let other_power: f64 = (1..)
        .map(f64::from)
        .take_while(|component| component * distance < DISTORTION_EDGE_HERTZ)
        .filter(|component| *component != sine_component)
        .map(|component| measure(component * distance))
        .map(|parts| parts.iter().map(|part| part * part).sum::<f64>())
        .sum();
    (level, other_power.sqrt() / level.abs())
}

/// Highest component up to 20 kHz in dB of a full scale sine that belongs neither to the mean level
/// nor to the sound. `nearest_tone` gives the frequency in Hz of the tone nearest to a component.
///
/// The number of samples is a power of two. Panics when the sound covers all components.
pub fn highest_foreign_component(output: &[f32], nearest_tone: impl Fn(f64) -> f64) -> f64 {
    highest_component(output, |hertz, lobe| {
        hertz > lobe && (hertz - nearest_tone(hertz)).abs() > lobe
    })
}

/// Highest component up to 20 kHz in dB that belongs to none of the `expected` frequencies. The mean
/// level counts as a component. Panics when the frequencies cover all components.
pub fn measure_aliasing(output: &[f32], expected: &[f64]) -> f64 {
    highest_component(analyzed_part(output), |hertz, lobe| {
        expected.iter().all(|tone| (hertz - tone).abs() > lobe)
    })
}

/// Frequency in Hz and amplitude of the highest component above the mean level.
///
/// The number of samples is a power of two.
pub fn find_peak_frequency(output: &[f32]) -> (f64, f64) {
    let samples = finite_samples(output).collect();
    let length = output.len() as f64;
    let (component, amplitude) = amplitudes(samples, length)
        .into_iter()
        .enumerate()
        .skip(1)
        .fold((1, 0.0), |highest, component| {
            if component.1 > highest.1 {
                component
            } else {
                highest
            }
        });
    (component as f64 * OUTPUT_HERTZ / length, amplitude)
}

/// Time in frames of a rise from 0 to `level`, without the `delay` of the output in frames.
///
/// Panics when `level` is 0 or the output does not end at `level`.
pub fn rise_frame(output: &[f32], level: f64, delay: usize) -> f64 {
    let ratios: Vec<f64> = finite_samples(output)
        .map(|sample| sample / level)
        .collect();
    let last = ratios.last().copied().unwrap_or(0.0);
    assert!(
        (last - 1.0).abs() < RISE_TOLERANCE,
        "the output ends at {last} times the level {level}"
    );
    let missing: f64 = ratios.iter().map(|ratio| 1.0 - ratio).sum();
    missing - 0.5 - delay as f64
}

/// Delay in frames of a step of the output. The sound changes its level at the frame `edge`.
///
/// The measurement covers 16 frames before `edge` up to 16 frames after the response of the step.
/// The response lasts `2 * (expected_delay + 1)` frames. In this window the output holds the step of
/// one source and otherwise a constant level. Panics when the window has no step or does not fit into
/// the output.
pub fn step_delay(output: &[f32], edge: f64, expected_delay: usize) -> f64 {
    let window = step_window(edge, expected_delay);
    let start = window.start;
    let samples: Vec<f64> = finite_samples(&output[window]).collect();
    window_delay(&samples, start, edge)
}

/// Delay in frames of a tone that a gate opens at the frame `edge`.
///
/// `reference` holds the same tone without the gate. The tone changes slowly in the window of
/// [`step_delay`] and has no zero crossing there. Both outputs hold no other sound in this window.
pub fn gated_tone_delay(
    output: &[f32],
    reference: &[f32],
    edge: f64,
    expected_delay: usize,
) -> f64 {
    let window = step_window(edge, expected_delay);
    let start = window.start;
    let ratios: Vec<f64> = finite_samples(&output[window.clone()])
        .zip(finite_samples(&reference[window]))
        .map(|(sample, reference)| sample / reference)
        .collect();
    window_delay(&ratios, start, edge)
}

/// Frames of the measurement of a step at the frame `edge`.
fn step_window(edge: f64, expected_delay: usize) -> std::ops::Range<usize> {
    assert!(
        edge >= STEP_MARGIN_FRAMES as f64,
        "the edge {edge} is too early"
    );
    let start = edge.floor() as usize - STEP_MARGIN_FRAMES;
    let end = edge.ceil() as usize + 2 * (expected_delay + 1) + STEP_MARGIN_FRAMES;
    start..end
}

/// Delay of a step from the first to the last sample of a window that starts at the frame `start`.
fn window_delay(samples: &[f64], start: usize, edge: f64) -> f64 {
    let (first, last) = (samples[0], samples[samples.len() - 1]);
    let step = last - first;
    assert!(
        step.abs() > SMALLEST_STEP,
        "the output has no step at frame {edge}"
    );
    let missing: f64 = samples.iter().map(|sample| (last - sample) / step).sum();
    start as f64 + missing - 0.5 - edge
}

/// Delay in frames of a square wave at the end of the output.
///
/// The wave has a period of `period_ticks` ticks of a clock with `tick_hertz`. Its high part starts
/// at tick 0 and lasts `high_ticks`. The fundamental of the wave gives the delay. Other tones keep a
/// distance of at least eight components from it.
pub fn square_wave_delay(
    output: &[f32],
    tick_hertz: f64,
    period_ticks: u64,
    high_ticks: u64,
    expected_delay: usize,
) -> f64 {
    let frequency = tick_hertz / period_ticks as f64;
    // The fundamental is a cosine with its peak in the middle of the high part.
    let origin_ticks = 0.5 * high_ticks as f64 - 0.25 * period_ticks as f64;
    let origin = origin_ticks * OUTPUT_HERTZ / tick_hertz;
    let analyzed = analyzed_part(output);
    let start = (output.len() - analyzed.len()) as f64 - expected_delay as f64 - origin;
    let (_, phase) = sine(analyzed, frequency, start);
    expected_delay as f64 - phase / angular_step(frequency)
}

/// Square wave with a level of `level` in its high part and `-level` in its low part.
///
/// The wave has a period of `period_ticks` ticks of a clock with `tick_hertz`. Its high part starts
/// at tick 0 and lasts `high_ticks`.
#[derive(Clone, Copy, Debug)]
pub struct SquareWave {
    /// Rate of the ticks in Hz.
    pub tick_hertz: f64,
    /// Ticks of one period.
    pub period_ticks: u64,
    /// Ticks of the high part of a period.
    pub high_ticks: u64,
    /// Level of the high part.
    pub level: f64,
}

impl SquareWave {
    /// Level of the wave at `tick`.
    pub fn level_at(&self, tick: u64) -> f64 {
        if tick % self.period_ticks < self.high_ticks {
            self.level
        } else {
            -self.level
        }
    }

    /// Area of the wave from tick 0 up to `tick` in frames times the level.
    fn area_before(&self, tick: u64) -> f64 {
        let periods = tick / self.period_ticks;
        let position = tick % self.period_ticks;
        let low_ticks = self.period_ticks - self.high_ticks;
        let part = if position < self.high_ticks {
            position as f64
        } else {
            self.high_ticks as f64 - (position - self.high_ticks) as f64
        };
        let ticks = periods as f64 * (self.high_ticks as f64 - low_ticks as f64) + part;
        ticks * self.level * OUTPUT_HERTZ / self.tick_hertz
    }
}

/// Error in frames of the time at which a gate opens a square wave.
///
/// A gate passes `wave` from its opening on. `opened` is the output with a gate that opens at the
/// tick `gate` in a high part. `early` is the same output with a gate that opens at the tick
/// `early_gate` in a low part before. The outputs differ by the wave between both gates. A late
/// gate adds the difference of the levels at both gates to the area of this part for each frame.
pub fn gate_error(
    opened: &[f32],
    early: &[f32],
    wave: SquareWave,
    early_gate: u64,
    gate: u64,
) -> f64 {
    assert_eq!(opened.len(), early.len());
    assert!(early_gate < gate);
    let swing = wave.level_at(gate) - wave.level_at(early_gate);
    assert!(swing > 0.0, "the gates lie in parts with the same level");
    let measured: f64 = early
        .iter()
        .zip(opened)
        .map(|(early, opened)| f64::from(*early) - f64::from(*opened))
        .sum();
    let expected = wave.area_before(gate) - wave.area_before(early_gate);
    (measured - expected) / swing
}

/// Frame of a level change in a stream of samples.
///
/// The samples have the ticks `first_tick + k * period_ticks` of a clock with `tick_hertz`. The new
/// level starts with the first sample after the cycle `cycle` of a clock with `cycle_hertz`. The level
/// changes in the middle between this sample and the one before.
pub fn stream_edge(
    cycle: u64,
    cycle_hertz: u64,
    first_tick: u64,
    period_ticks: u64,
    tick_hertz: u64,
) -> f64 {
    let elapsed = u128::from(cycle) * u128::from(tick_hertz);
    let mut tick = u128::from(first_tick);
    if tick * u128::from(cycle_hertz) <= elapsed {
        let periods = (elapsed / u128::from(cycle_hertz) - tick) / u128::from(period_ticks) + 1;
        tick += periods * u128::from(period_ticks);
    }
    let ticks = tick as f64 - 0.5 * period_ticks as f64;
    ticks * OUTPUT_HERTZ / tick_hertz as f64
}

/// Time in frames by which `output` lags behind `reference`.
///
/// The outputs differ by a shift far below one frame. The slope of the reference comes from the
/// difference of its neighbor samples. Panics when the reference is constant.
pub fn time_shift(output: &[f32], reference: &[f32]) -> f64 {
    assert_eq!(output.len(), reference.len());
    let output: Vec<f64> = finite_samples(output).collect();
    let reference: Vec<f64> = finite_samples(reference).collect();
    let (mut product, mut power) = (0.0, 0.0);
    for index in 1..reference.len() - 1 {
        let slope = 0.5 * (reference[index + 1] - reference[index - 1]);
        product += (reference[index] - output[index]) * slope;
        power += slope * slope;
    }
    assert!(power > 0.0, "the reference is constant");
    product / power
}

/// Checks the measured delays of the sources of a machine. Every delay differs from `expected` and
/// from every other delay by less than [`DELAY_TOLERANCE`]. A source has a name and a delay in frames.
pub fn assert_common_delay(delays: &[(&str, f64)], expected: usize) {
    for (source, delay) in delays {
        let error = delay - expected as f64;
        assert!(
            error.abs() < DELAY_TOLERANCE,
            "{source} has a delay of {delay} frames: {delays:?}"
        );
    }
    let lowest = delays
        .iter()
        .map(|(_, delay)| *delay)
        .fold(f64::MAX, f64::min);
    let highest = delays
        .iter()
        .map(|(_, delay)| *delay)
        .fold(f64::MIN, f64::max);
    assert!(
        highest - lowest < DELAY_TOLERANCE,
        "the delays differ by {} frames: {delays:?}",
        highest - lowest
    );
}

/// Compares two outputs sample by sample. Every difference is zero or below `tolerance`.
///
/// Panics when the outputs are empty.
pub fn assert_close(output: &[f32], expected: &[f32], tolerance: f32) {
    assert_eq!(output.len(), expected.len());
    assert!(!output.is_empty(), "the outputs are empty");
    for (index, (output, expected)) in output.iter().zip(expected).enumerate() {
        let error = (output - expected).abs();
        assert!(error == 0.0 || error < tolerance, "sample {index}: {error}");
    }
}

/// Samples of an output. Panics at a sample that is NaN or infinite.
fn finite_samples(output: &[f32]) -> impl Iterator<Item = f64> {
    output.iter().enumerate().map(|(index, sample)| {
        assert!(sample.is_finite(), "sample {index} is {sample}");
        f64::from(*sample)
    })
}

/// The last [`ANALYSIS_FRAMES`] samples of an output.
fn analyzed_part(output: &[f32]) -> &[f32] {
    output
        .last_chunk::<ANALYSIS_FRAMES>()
        .expect("the output is too short for the analysis")
}

/// Highest component up to 20 kHz in dB that `is_foreign` selects by its frequency and the width of a
/// main lobe in Hz.
fn highest_component(output: &[f32], is_foreign: impl Fn(f64, f64) -> bool) -> f64 {
    let (samples, weight_sum) = windowed(output);
    let distance = OUTPUT_HERTZ / output.len() as f64;
    let lobe = MAIN_LOBE_COMPONENTS * distance;
    let highest = amplitudes(samples, weight_sum)
        .into_iter()
        .enumerate()
        .map(|(component, amplitude)| (component as f64 * distance, amplitude))
        .take_while(|(hertz, _)| *hertz <= AUDIBLE_EDGE_HERTZ)
        .filter(|(hertz, _)| is_foreign(*hertz, lobe))
        .map(|(_, amplitude)| amplitude)
        .reduce(f64::max)
        .expect("the main lobes of the tones cover all components");
    decibels(highest)
}

/// Amplitudes of all components up to half of the output rate.
fn amplitudes(mut samples: Vec<f64>, weight_sum: f64) -> Vec<f64> {
    let mut imaginary = vec![0.0; samples.len()];
    transform(&mut samples, &mut imaginary);
    samples
        .iter()
        .zip(&imaginary)
        .take(samples.len() / 2 + 1)
        .map(|(real, imaginary)| 2.0 * real.hypot(*imaginary) / weight_sum)
        .collect()
}

/// Sums of the samples times the sine and times the cosine of `frequency`.
fn project(samples: impl Iterator<Item = f64>, frequency: f64, start: f64) -> [f64; 2] {
    let angular_step = angular_step(frequency);
    let [mut in_phase, mut quadrature] = [0.0; 2];
    for (index, sample) in samples.enumerate() {
        let (sine, cosine) = (angular_step * (start + index as f64)).sin_cos();
        in_phase += sample * sine;
        quadrature += sample * cosine;
    }
    [in_phase, quadrature]
}

/// Phase step of a tone in one output frame.
fn angular_step(frequency: f64) -> f64 {
    TAU * frequency / OUTPUT_HERTZ
}

/// Level of a ratio in dB.
fn decibels(ratio: f64) -> f64 {
    20.0 * ratio.max(LOWEST_RATIO).log10()
}

/// Samples times the Kaiser window, and the sum of the window.
fn windowed(output: &[f32]) -> (Vec<f64>, f64) {
    let center = bessel_i0(WINDOW_SHAPE);
    let mut weight_sum = 0.0;
    let samples = finite_samples(output)
        .enumerate()
        .map(|(index, sample)| {
            let position = 2.0 * (index as f64 + 0.5) / output.len() as f64 - 1.0;
            let weight = bessel_i0(WINDOW_SHAPE * (1.0 - position * position).sqrt()) / center;
            weight_sum += weight;
            weight * sample
        })
        .collect();
    (samples, weight_sum)
}

/// Modified Bessel function of the first kind and order 0.
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut index) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= (0.5 * x / index) * (0.5 * x / index);
        sum += term;
        index += 1.0;
    }
    sum
}

/// Fourier transform in place. The length is a power of two.
fn transform(real: &mut [f64], imaginary: &mut [f64]) {
    let length = real.len();
    assert!(
        length > 1 && length.is_power_of_two(),
        "{length} samples are no power of two"
    );
    let shift = usize::BITS - length.trailing_zeros();
    for index in 0..length {
        let reversed = index.reverse_bits() >> shift;
        if index < reversed {
            real.swap(index, reversed);
            imaginary.swap(index, reversed);
        }
    }
    let mut half = 1;
    while half < length {
        for offset in 0..half {
            let (sine, cosine) = (-PI * offset as f64 / half as f64).sin_cos();
            for lower in (offset..length).step_by(2 * half) {
                let upper = lower + half;
                let rotated_real = real[upper] * cosine - imaginary[upper] * sine;
                let rotated_imaginary = real[upper] * sine + imaginary[upper] * cosine;
                real[upper] = real[lower] - rotated_real;
                imaginary[upper] = imaginary[lower] - rotated_imaginary;
                real[lower] += rotated_real;
                imaginary[lower] += rotated_imaginary;
            }
        }
        half *= 2;
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    /// Sum of sines with an amplitude, a frequency in Hz and a delay in frames.
    fn tones(frames: usize, tones: &[(f64, f64, f64)]) -> Vec<f32> {
        (0..frames)
            .map(|frame| {
                tones
                    .iter()
                    .map(|(amplitude, frequency, delay)| {
                        amplitude * (TAU * frequency * (frame as f64 - delay) / OUTPUT_HERTZ).sin()
                    })
                    .sum::<f64>() as f32
            })
            .collect()
    }

    #[test]
    fn tones_of_known_level_are_measured() {
        let output = tones(
            ANALYSIS_FRAMES + 100,
            &[(0.5, 1_000.0, 3.25), (1e-5, 5_000.0, 3.25)],
        );
        let tone = measure_tone(&output, 1_000.0, 0.5, 3);
        assert!(tone.gain.abs() < 1e-4, "{}", tone.gain);
        assert!((tone.delay - 3.25).abs() < 1e-4, "{}", tone.delay);
        let aliasing = measure_aliasing(&output, &[1_000.0]);
        assert!((aliasing + 100.0).abs() < 0.5, "{aliasing}");
        assert!(measure_aliasing(&output, &[1_000.0, 5_000.0]) < -130.0);
    }

    #[test]
    fn sine_is_measured_beside_a_mean_level() {
        for frames in [8_192, 47_800] {
            let mut output = tones(frames, &[(0.25, 440.0, 10.5)]);
            for sample in &mut output {
                *sample += 0.5;
            }
            let (amplitude, phase) = sine(&output, 440.0, -10.0);
            assert!((amplitude - 0.25).abs() < 1e-7, "{amplitude}");
            let delay = -phase / angular_step(440.0);
            assert!((delay - 0.5).abs() < 1e-5, "{delay}");
        }
    }

    #[test]
    fn highest_foreign_component_ignores_the_mean_level_and_the_sound() {
        // The foreign tone is on a component.
        const FOREIGN_HERTZ: f64 = 1_024.0 * OUTPUT_HERTZ / 8_192.0;
        let mut output = tones(8_192, &[(0.5, 1_000.0, 0.0), (1e-4, FOREIGN_HERTZ, 0.0)]);
        for sample in &mut output {
            *sample += 0.25;
        }
        let highest = highest_foreign_component(&output, |_| 1_000.0);
        assert!((highest + 80.0).abs() < 0.01, "{highest}");
        let nearest_tone = |hertz: f64| if hertz < 3_000.0 { 1_000.0 } else { 6_000.0 };
        let highest = highest_foreign_component(&output, nearest_tone);
        assert!(highest < -130.0, "{highest}");
        let mean_level = measure_aliasing(&output.repeat(2), &[1_000.0]);
        assert!(mean_level > -12.0, "{mean_level}");
    }

    #[test]
    fn peak_has_the_frequency_and_amplitude_of_the_loudest_tone() {
        const COMPONENT_HERTZ: f64 = OUTPUT_HERTZ / 4_096.0;
        let loud = 85.0 * COMPONENT_HERTZ;
        let mut output = tones(
            4_096,
            &[(0.5, loud, 1.0), (0.25, 300.0 * COMPONENT_HERTZ, 0.0)],
        );
        for sample in &mut output {
            *sample += 0.75;
        }
        let (frequency, amplitude) = find_peak_frequency(&output);
        assert_eq!(frequency, loud);
        assert!((amplitude - 0.5).abs() < 1e-6, "{amplitude}");
    }

    #[test]
    #[should_panic(expected = "100 samples are no power of two")]
    fn spectrum_of_an_uneven_length_panics() {
        find_peak_frequency(&[0.0; 100]);
    }

    #[test]
    fn inverted_sine_has_a_negative_level_and_its_distortion() {
        let output = tones(
            4_800,
            &[
                (-0.5, 440.0, 47.0),
                (0.03, 10.0, 0.0),
                (0.04, 4_990.0, 0.0),
                (0.3, 5_000.0, 0.0),
            ],
        );
        let (level, distortion) = sine_level_and_distortion(&output, 440.0, -47.0);
        assert!((level + 0.5).abs() < 1e-6, "{level}");
        assert!((distortion - 0.1).abs() < 1e-6, "{distortion}");
    }

    #[test]
    fn rise_has_its_time_without_the_delay() {
        let mut output = [0.8; 100];
        output[..60].fill(0.0);
        output[60] = 0.6;
        // Three quarters of frame 60 have the full level.
        let frame = rise_frame(&output, f64::from(0.8_f32), 47);
        assert!((frame - 12.75).abs() < 1e-6, "{frame}");
    }

    /// Band limited step of `level` with its center at `center` in a constant level of 0.25.
    fn smooth_step(frames: usize, center: f64, level: f64) -> Vec<f32> {
        (0..frames)
            .map(|frame| {
                let distance = (frame as f64 - center) / 6.0;
                0.25 + level * 0.5 * (1.0 + (distance * 0.5 * PI).tanh())
            })
            .map(|sample| sample as f32)
            .collect()
    }

    #[test]
    fn step_has_its_delay_from_the_edge() {
        let output = smooth_step(400, 147.0 + 20.3, -0.5);
        let delay = step_delay(&output, 120.3, 47);
        assert!((delay - 47.0).abs() < 1e-5, "{delay}");
    }

    #[test]
    fn gated_tone_has_its_delay_from_the_edge() {
        let reference = tones(400, &[(0.5, 30.0, -200.0)]);
        let gate = smooth_step(400, 147.0 + 20.3, 1.0);
        let output: Vec<f32> = reference
            .iter()
            .zip(&gate)
            .map(|(sample, gate)| sample * (gate - 0.25))
            .collect();
        let delay = gated_tone_delay(&output, &reference, 120.3, 47);
        assert!((delay - 47.0).abs() < 1e-5, "{delay}");
    }

    #[test]
    #[should_panic(expected = "the output has no step at frame 100.5")]
    fn constant_output_has_no_step() {
        step_delay(&[0.5; 300], 100.5, 47);
    }

    #[test]
    fn square_wave_has_the_delay_of_its_fundamental() {
        // 1000 ticks of 1 MHz with a high part of 501 ticks and a delay of 47.25 frames. The
        // harmonics up to 20 kHz have the amplitudes of a pulse wave with a swing of 1.
        let output: Vec<f32> = (0..ANALYSIS_FRAMES + 3_000)
            .map(|frame| {
                let ticks = (frame as f64 - 47.25) * 1e6 / OUTPUT_HERTZ - 250.5;
                (1..20)
                    .map(|harmonic| {
                        let harmonic = f64::from(harmonic);
                        let amplitude = 2.0 / (harmonic * PI) * (harmonic * PI * 0.501).sin();
                        amplitude * (harmonic * TAU * ticks / 1_000.0).cos()
                    })
                    .sum::<f64>() as f32
            })
            .collect();
        let delay = square_wave_delay(&output, 1e6, 1_000, 501, 47);
        assert!((delay - 47.25).abs() < 1e-6, "{delay}");
    }

    /// Band limited output of `wave` from the tick `gate` on with a delay of `delay` frames.
    fn gated_wave(wave: SquareWave, gate: f64, delay: f64, frames: usize) -> Vec<f32> {
        let tick_frames = OUTPUT_HERTZ / wave.tick_hertz;
        let mut changes = vec![(gate, wave.level_at(gate.ceil() as u64))];
        for period in 0..frames as u64 {
            let rise = period * wave.period_ticks;
            for (tick, step) in [(rise, 2.0), (rise + wave.high_ticks, -2.0)] {
                if tick as f64 > gate {
                    changes.push((tick as f64, step * wave.level));
                }
            }
        }
        (0..frames)
            .map(|frame| {
                changes
                    .iter()
                    .map(|(tick, step)| {
                        let distance = frame as f64 - delay - tick * tick_frames;
                        step * 0.5 * (1.0 + (distance * 0.5).tanh())
                    })
                    .sum::<f64>() as f32
            })
            .collect()
    }

    #[test]
    fn gate_error_is_the_delay_of_the_gate() {
        // 300 ticks of 48 kHz times 100 with a high part of 150 ticks.
        let wave = SquareWave {
            tick_hertz: 4_800_000.0,
            period_ticks: 300,
            high_ticks: 150,
            level: 0.5,
        };
        for late_ticks in [0.0, 0.48, 1.0] {
            let opened = gated_wave(wave, 3_075.0 + late_ticks, 47.0, 400);
            let early = gated_wave(wave, 2_925.0 + late_ticks, 47.0, 400);
            let error = gate_error(&opened, &early, wave, 2_925, 3_075);
            assert!(
                (error - late_ticks / 100.0).abs() < 1e-5,
                "{late_ticks}: {error}"
            );
        }
    }

    #[test]
    fn stream_edge_lies_before_the_first_sample_after_the_cycle() {
        // Samples at the ticks 4, 76, 148 and so on of a clock with 3 cycles a tick.
        for (cycle, sample_tick) in [(0, 4), (11, 4), (12, 76), (227, 76), (228, 148)] {
            let edge = stream_edge(cycle, 4_800_000, 4, 72, 1_600_000);
            let expected = (f64::from(sample_tick) - 36.0) * 0.03;
            assert!((edge - expected).abs() < 1e-9, "{cycle}: {edge}");
        }
    }

    #[test]
    fn time_shift_is_the_lag_of_the_output() {
        let reference = tones(2_000, &[(0.5, 440.0, 0.0), (0.2, 1_000.0, 0.0)]);
        let output = tones(2_000, &[(0.5, 440.0, 0.01), (0.2, 1_000.0, 0.01)]);
        let shift = time_shift(&output, &reference);
        assert!((shift - 0.01).abs() < 1e-4, "{shift}");
        assert_eq!(time_shift(&reference, &reference), 0.0);
    }

    #[test]
    #[should_panic(expected = "the output ends at 0 times the level 0.5")]
    fn rise_that_does_not_reach_its_level_panics() {
        rise_frame(&[0.0; 100], 0.5, 47);
    }

    /// Checks that a call panics with `message`.
    fn assert_panics(message: &str, call: impl Fn()) {
        let panic = catch_unwind(AssertUnwindSafe(call)).expect_err(message);
        let text = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied());
        assert_eq!(text, Some(message));
    }

    #[test]
    fn samples_that_are_not_finite_panic_in_every_measurement() {
        for (value, message) in [
            (f32::NAN, "sample 1200 is NaN"),
            (f32::INFINITY, "sample 1200 is inf"),
            (f32::NEG_INFINITY, "sample 1200 is -inf"),
        ] {
            let mut output = vec![0.5; ANALYSIS_FRAMES];
            output[1_200] = value;
            let output = &output[..];
            assert_panics(message, || {
                sine(output, 1_000.0, 0.0);
            });
            assert_panics(message, || {
                measure_tone(output, 1_000.0, 1.0, 47);
            });
            assert_panics(message, || {
                sine_level_and_distortion(&output[..4_800], 440.0, 0.0);
            });
            assert_panics(message, || {
                highest_foreign_component(output, |_| 1_000.0);
            });
            assert_panics(message, || {
                measure_aliasing(output, &[1_000.0]);
            });
            assert_panics(message, || {
                find_peak_frequency(output);
            });
            assert_panics(message, || {
                rise_frame(output, 0.5, 47);
            });
            assert!(catch_unwind(|| assert_close(output, output, 1.0)).is_err());
        }
    }

    #[test]
    fn silence_has_the_lowest_level() {
        let output = [0.0; ANALYSIS_FRAMES];
        assert_eq!(highest_foreign_component(&output, |_| 1_000.0), -240.0);
        assert_eq!(measure_aliasing(&output, &[1_000.0]), -240.0);
        assert_eq!(measure_tone(&output, 1_000.0, 1.0, 47).gain, -240.0);
        assert_eq!(sine(&output, 1_000.0, 0.0).0, 0.0);
        assert_eq!(find_peak_frequency(&output).1, 0.0);
        let (level, distortion) = sine_level_and_distortion(&output[..4_800], 440.0, 0.0);
        assert_eq!(level, 0.0);
        assert!(!distortion.is_finite());
    }

    #[test]
    fn tones_that_cover_all_components_panic() {
        let message = "the main lobes of the tones cover all components";
        let output = [0.0; ANALYSIS_FRAMES];
        assert_panics(message, || {
            highest_foreign_component(&output, |hertz| hertz);
        });
        let tones: Vec<f64> = (0..2_000).map(|tone| f64::from(tone) * 10.0).collect();
        assert_panics(message, || {
            measure_aliasing(&output, &tones);
        });
    }

    #[test]
    fn outputs_with_an_unsuitable_length_panic() {
        assert_panics("the output is too short for the analysis", || {
            measure_aliasing(&[0.0; 100], &[]);
        });
        assert_panics("100 samples are too short for 440 Hz", || {
            sine(&[0.0; 100], 440.0, 0.0);
        });
        assert_panics("the output holds 0.5 periods", || {
            sine_level_and_distortion(&[0.0; 24], 1_000.0, 0.0);
        });
        assert_panics("the outputs are empty", || assert_close(&[], &[], 1.0));
    }

    #[test]
    fn close_outputs_differ_by_less_than_the_tolerance() {
        assert_close(&[0.5, 0.25], &[0.5, 0.25], 0.0);
        assert_close(&[0.5, 0.25], &[0.5, 0.375], 0.126);
    }

    #[test]
    #[should_panic(expected = "sample 1: 0.125")]
    fn a_difference_of_the_tolerance_panics() {
        assert_close(&[0.5, 0.25], &[0.5, 0.375], 0.125);
    }

    #[test]
    fn encoded_tone_has_the_bytes_of_its_format() {
        // The four samples of a period are 0, 1, 0 and -1.
        for (format, channels, expected) in [
            (SampleFormat::Signed8, 1, &[0, 127, 0, 129][..]),
            (SampleFormat::Unsigned8, 1, &[128, 255, 128, 1]),
            (
                SampleFormat::Unsigned8,
                2,
                &[128, 128, 255, 255, 128, 128, 1, 1],
            ),
            (
                SampleFormat::Signed16Little,
                1,
                &[0, 0, 0xFF, 0x7F, 0, 0, 0x01, 0x80],
            ),
            (
                SampleFormat::Signed16Big,
                1,
                &[0, 0, 0x7F, 0xFF, 0, 0, 0x80, 0x01],
            ),
        ] {
            let bytes = format.tone(channels, 4, 1_000.0, 4_000.0);
            assert_eq!(bytes, expected, "{format:?}");
        }
    }

    #[test]
    fn sine_counts_have_the_cycles_and_counts_of_the_wave() {
        let counts = sine_counts(1_000.0, 8_000_000, 77.0, 60.0);
        assert_eq!(counts.len(), 6_400);
        assert_eq!(counts[0], (0, 77));
        assert_eq!(counts[4], (2_000, 137));
        assert_eq!(counts[12], (6_000, 17));
        assert_eq!(counts[6_399].0, 3_199_500);
    }
}
