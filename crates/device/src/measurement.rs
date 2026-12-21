//! Measurements of output frames for tests.

use std::f64::consts::TAU;

/// Output rate of the mixer in Hz.
const OUTPUT_HERTZ: f64 = 48_000.0;

/// Highest measured frequency in Hz.
const HIGHEST_HERTZ: f64 = 20_000.0;

/// Coefficients of the seven term Blackman-Harris window. Its side lobes are below -160 dB.
const WINDOW_COEFFICIENTS: [f64; 7] = [
    0.271_051_400_693_42,
    -0.433_297_939_234_48,
    0.218_122_999_543_11,
    -0.065_925_446_388_03,
    0.010_811_742_098_37,
    -0.000_776_584_825_22,
    0.000_013_887_217_35,
];

/// Components on each side of a tone that its main lobe covers.
const LOBE_COMPONENTS: f64 = 8.0;

/// Delay of the mixer in frames.
pub(crate) const MIXER_DELAY: f64 = 47.0;

/// Frames after which the output of a start at cycle 0 is settled.
pub(crate) const SETTLED_FRAMES: usize = 200;

/// Amplitudes of the components up to 20 kHz with their distance in Hz.
fn spectrum(output: &[f32]) -> (Vec<f64>, f64) {
    let length = output.len() as f64;
    let mut weight_sum = 0.0;
    let weighted: Vec<f64> = output
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let angle = TAU * index as f64 / length;
            let weight = WINDOW_COEFFICIENTS
                .into_iter()
                .zip(0..)
                .map(|(coefficient, term)| coefficient * (f64::from(term) * angle).cos())
                .sum::<f64>();
            weight_sum += weight;
            f64::from(*sample) * weight
        })
        .collect();
    let distance = OUTPUT_HERTZ / length;
    let components = (0..(HIGHEST_HERTZ / distance) as usize)
        .map(|component| {
            let (sine, cosine) = (TAU * component as f64 / length).sin_cos();
            let (mut real, mut imaginary) = (1.0, 0.0);
            let (mut real_sum, mut imaginary_sum) = (0.0, 0.0);
            for sample in &weighted {
                real_sum += sample * real;
                imaginary_sum += sample * imaginary;
                (real, imaginary) = (
                    real * cosine - imaginary * sine,
                    real * sine + imaginary * cosine,
                );
            }
            2.0 * f64::hypot(real_sum, imaginary_sum) / weight_sum
        })
        .collect();
    (components, distance)
}

/// Highest component below 20 kHz in dB of a full scale sine that belongs neither to the mean level
/// nor to the sound. `nearest_tone` gives the frequency in Hz of the tone nearest to a component.
pub(crate) fn highest_foreign_component(output: &[f32], nearest_tone: impl Fn(f64) -> f64) -> f64 {
    let (components, distance) = spectrum(output);
    let highest = components
        .iter()
        .enumerate()
        .filter(|(component, _)| {
            let hertz = *component as f64 * distance;
            let lobe = LOBE_COMPONENTS * distance;
            hertz > lobe && (hertz - nearest_tone(hertz)).abs() > lobe
        })
        .fold(0.0, |highest: f64, (_, component)| highest.max(*component));
    20.0 * highest.log10()
}

/// Amplitude and phase of a sine with `frequency` from the frame `start` on.
pub(crate) fn sine(output: &[f32], frequency: f64, start: f64) -> (f64, f64) {
    let mean = output.iter().map(|sample| f64::from(*sample)).sum::<f64>();
    let mean = mean / output.len() as f64;
    let (mut in_phase, mut quadrature, mut weight_sum) = (0.0, 0.0, 0.0);
    for (index, sample) in output.iter().enumerate() {
        let weight = 1.0 - (TAU * index as f64 / output.len() as f64).cos();
        let angle = TAU * frequency / OUTPUT_HERTZ * (start + index as f64);
        in_phase += weight * (f64::from(*sample) - mean) * angle.sin();
        quadrature += weight * (f64::from(*sample) - mean) * angle.cos();
        weight_sum += weight;
    }
    (
        2.0 * f64::hypot(in_phase, quadrature) / weight_sum,
        quadrature.atan2(in_phase),
    )
}

/// Time in frames of a rise from the level 0 to the last level of `output`, without the delay of the
/// mixer.
pub(crate) fn rise_frame(output: &[f32]) -> f64 {
    let level = f64::from(output[output.len() - 1]);
    let missing: f64 = output
        .iter()
        .map(|sample| 1.0 - f64::from(*sample) / level)
        .sum();
    missing - 0.5 - MIXER_DELAY
}

/// Compares two outputs frame by frame.
pub(crate) fn assert_close(output: &[f32], expected: &[f32]) {
    assert_eq!(output.len(), expected.len());
    for (frame, (output, expected)) in output.iter().zip(expected).enumerate() {
        let error = (output - expected).abs();
        assert!(error < 1e-5, "frame {frame}: {error}");
    }
}
