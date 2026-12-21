//! Measurements of the output for the quality tests.

use std::f64::consts::PI;

use crate::{Clock, Delay, LevelSource, OUTPUT_SAMPLE_RATE, Rate, SampleSource, StereoMixer};

/// Common rates below 44100 Hz.
///
/// The first 17 rates are fixed rates of ADPCM, PCM, FM and MIDI devices. The others are common selections
/// for a device with free rates.
pub(crate) const LOW_RATES: [Rate; 34] = [
    Rate::new(62_500, 16),
    Rate::new(62_500, 12),
    Rate::new(62_500, 8),
    Rate::new(62_500, 6),
    Rate::new(62_500, 4),
    Rate::new(44_100 * 36, 384),
    Rate::new(44_100 * 36, 288),
    Rate::new(44_100 * 36, 192),
    Rate::new(44_100 * 36, 144),
    Rate::new(44_100 * 36, 96),
    Rate::new(44_100 * 36, 72),
    Rate::new(44_100 * 36, 48),
    Rate::from_hertz(20_833),
    Rate::from_hertz(10_000),
    Rate::new(51_200, 3),
    Rate::new(102_400, 3),
    Rate::from_hertz(32_000),
    Rate::from_hertz(8_000),
    Rate::from_hertz(10_989),
    Rate::from_hertz(11_000),
    Rate::from_hertz(11_111),
    Rate::from_hertz(12_000),
    Rate::from_hertz(15_873),
    Rate::from_hertz(16_000),
    Rate::from_hertz(16_129),
    Rate::from_hertz(20_000),
    Rate::from_hertz(21_739),
    Rate::from_hertz(22_000),
    Rate::from_hertz(22_222),
    Rate::from_hertz(24_000),
    Rate::from_hertz(31_250),
    Rate::from_hertz(32_258),
    Rate::from_hertz(43_478),
    Rate::from_hertz(44_000),
];

/// Highest level in dB of the images of a tone in the pass band for a stream from 1000 Hz.
///
/// The limits come from a measurement of all low rate kernels with tones at several stream rates.
pub(crate) fn image_limit(delay: Delay, hertz: u32) -> f64 {
    let [limit_15, limit_31, limit_47] = match hertz {
        ..2_000 => [-6.0, -22.0, -40.0],
        2_000..3_000 => [-22.0, -58.0, -92.0],
        3_000..3_900 => [-39.0, -92.0, -98.0],
        3_900..5_200 => [-56.0, -95.0, -99.0],
        5_200..6_000 => [-78.0, -97.0, -99.0],
        6_000..8_000 => [-88.0, -97.0, -99.0],
        8_000.. => [-90.0, -97.0, -99.0],
    };
    match delay {
        Delay::_15 => limit_15,
        Delay::_31 => limit_31,
        Delay::_47 => limit_47,
    }
}

/// Number of analyzed output frames.
const ANALYSIS_FRAMES: usize = 1 << 14;
/// Shape of the Kaiser window. The side lobes are below -160 dB.
const WINDOW_SHAPE: f64 = 20.0;
/// Number of bins on each side of an expected tone that belong to its main lobe.
const MAIN_LOBE_BINS: f64 = 9.0;
/// Highest audible frequency in Hz.
const AUDIBLE_EDGE_HERTZ: f64 = 20_000.0;
/// Clock of the block ends.
const CYCLE_RATE: Rate = Rate::from_hertz(3_993_600);
/// Uneven block lengths in cycles. One frame has 83.2 cycles.
const BLOCK_CYCLES: [u64; 5] = [20_000, 19_937, 20_011, 41, 19_968];

/// Properties of one tone in the output.
pub(crate) struct Tone {
    /// Gain relative to the expected amplitude in dB.
    pub(crate) gain: f64,
    /// Measured delay in output frames.
    pub(crate) delay: f64,
}

/// Renders the left channel of a sample stream long enough for the analysis.
pub(crate) fn render_samples(delay: Delay, rate: Rate, input: impl Fn(u64) -> f64) -> Vec<f32> {
    let mut source = SampleSource::new(rate, Clock::new(CYCLE_RATE).time(0));
    let mut sample = 0;
    render(delay, |mixer| {
        let count = source.samples_before(mixer.block_end()) as u64;
        let samples: Vec<f32> = (sample..sample + count)
            .map(|index| input(index) as f32)
            .collect();
        source.write_mono(mixer, [1.0; 2], &samples);
        sample += count;
    })
}

/// Renders the left channel of a square wave with an amplitude of 1.
///
/// The level changes every `half_period` ticks.
pub(crate) fn render_square(delay: Delay, rate: Rate, half_period: u64) -> Vec<f32> {
    let mut source = LevelSource::new(Clock::new(rate));
    let mut edge = 0;
    render(delay, |mixer| {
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

/// Renders uneven blocks and removes the start of the output.
fn render(delay: Delay, mut write: impl FnMut(&mut StereoMixer)) -> Vec<f32> {
    let start = 2 * delay.taps();
    let cycle_clock = Clock::new(CYCLE_RATE);
    let mut mixer = StereoMixer::new(delay);
    let mut frames = Vec::new();
    let mut cycle = 0;
    let mut output = [0.0; 1_024];
    for length in BLOCK_CYCLES.iter().cycle() {
        cycle += length;
        mixer.open_block(cycle_clock.time(cycle));
        write(&mut mixer);
        let count = mixer.read(1.0, &mut output);
        frames.extend(output[..count].iter().step_by(2));
        if frames.len() >= start + ANALYSIS_FRAMES {
            break;
        }
    }
    frames
}

/// Measures a tone that starts as a sine at time 0 with `amplitude`.
///
/// The delay is `expected_delay` plus the error from the phase.
pub(crate) fn measure_tone(
    output: &[f32],
    frequency: f64,
    amplitude: f64,
    expected_delay: usize,
) -> Tone {
    let window = kaiser_window();
    let start = output.len() - ANALYSIS_FRAMES;
    let angular_step = 2.0 * PI * frequency / f64::from(OUTPUT_SAMPLE_RATE);
    let (mut in_phase, mut quadrature) = (0.0, 0.0);
    for (index, (sample, weight)) in output[start..].iter().zip(&window).enumerate() {
        let time = (start + index) as f64 - expected_delay as f64;
        let (sine, cosine) = (angular_step * time).sin_cos();
        in_phase += weight * f64::from(*sample) * sine;
        quadrature += weight * f64::from(*sample) * cosine;
    }
    let scale = 2.0 / window.iter().sum::<f64>();
    let gain = scale * in_phase.hypot(quadrature) / amplitude;
    Tone {
        gain: decibels(gain),
        delay: expected_delay as f64 - quadrature.atan2(in_phase) / angular_step,
    }
}

/// Highest component up to 20 kHz in dB that belongs to none of the `expected` frequencies.
pub(crate) fn measure_aliasing(output: &[f32], expected: &[f64]) -> f64 {
    let window = kaiser_window();
    let start = output.len() - ANALYSIS_FRAMES;
    let mut real: Vec<f64> = output[start..]
        .iter()
        .zip(&window)
        .map(|(sample, weight)| f64::from(*sample) * weight)
        .collect();
    let mut imaginary = vec![0.0; ANALYSIS_FRAMES];
    transform(&mut real, &mut imaginary);
    let scale = 2.0 / window.iter().sum::<f64>();
    let bin_width = f64::from(OUTPUT_SAMPLE_RATE) / ANALYSIS_FRAMES as f64;
    let last_bin = (AUDIBLE_EDGE_HERTZ / bin_width) as usize;
    let highest = (0..=last_bin)
        .filter(|bin| {
            let bin = *bin as f64;
            expected
                .iter()
                .all(|frequency| (bin - frequency / bin_width).abs() > MAIN_LOBE_BINS)
        })
        .map(|bin| scale * real[bin].hypot(imaginary[bin]))
        .fold(0.0, f64::max);
    decibels(highest)
}

fn decibels(ratio: f64) -> f64 {
    20.0 * ratio.max(1e-12).log10()
}

fn kaiser_window() -> Vec<f64> {
    (0..ANALYSIS_FRAMES)
        .map(|index| {
            let position = 2.0 * (index as f64 + 0.5) / ANALYSIS_FRAMES as f64 - 1.0;
            bessel_i0(WINDOW_SHAPE * (1.0 - position * position).sqrt()) / bessel_i0(WINDOW_SHAPE)
        })
        .collect()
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
    use super::*;

    #[test]
    fn tones_of_known_level_are_measured() {
        let output: Vec<f32> = (0..ANALYSIS_FRAMES + 100)
            .map(|frame| {
                let time = (frame as f64 - 3.25) / f64::from(OUTPUT_SAMPLE_RATE);
                let tone = 0.5 * (2.0 * PI * 1_000.0 * time).sin();
                let residue = 1e-5 * (2.0 * PI * 5_000.0 * time).sin();
                (tone + residue) as f32
            })
            .collect();
        let tone = measure_tone(&output, 1_000.0, 0.5, 3);
        assert!(tone.gain.abs() < 1e-4, "{}", tone.gain);
        assert!((tone.delay - 3.25).abs() < 1e-4, "{}", tone.delay);
        let aliasing = measure_aliasing(&output, &[1_000.0]);
        assert!((aliasing + 100.0).abs() < 0.5, "{aliasing}");
        assert!(measure_aliasing(&output, &[1_000.0, 5_000.0]) < -130.0);
    }
}
