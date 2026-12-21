//! Linear phase low pass kernels as a cosine series.
//!
//! # Formula
//!
//! A kernel of `width` output frames is the finite sum
//!
//! ```text
//! h(t) = sum over j of c[j] * cos(pi * (2 j + 1) * t / width)     for -width / 2 < t < width / 2
//! h(t) = 0                                                        outside
//! ```
//!
//! Time `t` is in output frames. Term `j` has the frequency `(j + 1/2) / width` in cycles per frame and
//! is zero at both ends of the kernel. The kernel is symmetric around `t = 0`. Its phase is therefore
//! linear, and it delays all frequencies by the same time.
//!
//! # Filter class
//!
//! The kernels are minimax low pass filters. Such a filter is also known as an equiripple filter or a
//! Chebyshev approximation. The coefficients `c[j]` come from the numeric optimization in `design.rs`,
//! which minimizes the highest weighted error of the frequency response. A windowed sinc, for example
//! with a Kaiser window, would follow from a closed window formula. It has a wider transition at the same
//! stop band level and kernel length.
//!
//! # Integral
//!
//! The integral from the start of the kernel is the band limited step:
//!
//! ```text
//! H(t) = 1/2 + sum over j of c[j] * width / (pi * (2 j + 1)) * sin(pi * (2 j + 1) * t / width)
//! ```
//!
//! # Spectrum
//!
//! The gain at the frequency `f` in cycles per frame, with `sinc(x) = sin(pi x) / (pi x)`:
//!
//! ```text
//! G(f) = sum over j of c[j] * width / 2 * (sinc(j + 1/2 - f * width) + sinc(j + 1/2 + f * width))
//! ```
//!
//! At the frequency of term `k` only this term contributes, and the gain is `c[k] * width / 2`.

use std::f64::consts::PI;

/// Symmetric low pass kernel, given as a sum of cosines that are zero at both ends.
#[derive(Clone, Debug)]
pub(crate) struct Kernel {
    width: f64,
    coefficients: Vec<f64>,
}

impl Kernel {
    /// Creates the kernel of `width` output frames from its cosine coefficients.
    pub(crate) fn new(width: usize, coefficients: Vec<f64>) -> Self {
        Self {
            width: width as f64,
            coefficients,
        }
    }

    /// Values of the kernel and of its integral at `times`.
    ///
    /// The integral starts at 0 and ends at 1.
    pub(crate) fn impulse_and_step<const COUNT: usize>(
        &self,
        times: [f64; COUNT],
    ) -> ([f64; COUNT], [f64; COUNT]) {
        let base_frequency = PI / self.width;
        // Both series follow the recurrence x[j + 1] = 2 cos(2 angle) x[j] - x[j - 1].
        let factor = times.map(|time| 2.0 * (2.0 * base_frequency * time).cos());
        let mut cosine = times.map(|time| (base_frequency * time).cos());
        let mut sine = times.map(|time| (base_frequency * time).sin());
        let mut previous_cosine = cosine;
        let mut previous_sine = sine.map(|sine| -sine);
        let mut impulse = [0.0; COUNT];
        let mut step = [0.0; COUNT];
        for (index, coefficient) in self.coefficients.iter().enumerate() {
            let step_coefficient = coefficient / ((2 * index + 1) as f64 * base_frequency);
            for lane in 0..COUNT {
                impulse[lane] += coefficient * cosine[lane];
                step[lane] += step_coefficient * sine[lane];
                let next_cosine = factor[lane] * cosine[lane] - previous_cosine[lane];
                let next_sine = factor[lane] * sine[lane] - previous_sine[lane];
                (previous_cosine[lane], cosine[lane]) = (cosine[lane], next_cosine);
                (previous_sine[lane], sine[lane]) = (sine[lane], next_sine);
            }
        }
        let half_width = 0.5 * self.width;
        for (lane, time) in times.into_iter().enumerate() {
            (impulse[lane], step[lane]) = if time <= -half_width {
                (0.0, 0.0)
            } else if time >= half_width {
                (0.0, 1.0)
            } else {
                (impulse[lane], 0.5 + step[lane])
            };
        }
        (impulse, step)
    }
}

#[cfg(test)]
impl Kernel {
    /// Gain at `frequency` in cycles per output frame.
    pub(crate) fn spectrum(&self, frequency: f64) -> f64 {
        self.coefficients
            .iter()
            .enumerate()
            .map(|(index, coefficient)| {
                coefficient * cosine_term_spectrum(self.width, index, frequency)
            })
            .sum()
    }
}

/// Spectrum of the cosine term `index` of a kernel with unit coefficient.
pub(crate) fn cosine_term_spectrum(width: f64, index: usize, frequency: f64) -> f64 {
    let half_periods = index as f64 + 0.5;
    let offset = frequency * width;
    0.5 * width * (normalized_sinc(half_periods - offset) + normalized_sinc(half_periods + offset))
}

/// `sin(pi x) / (pi x)`.
fn normalized_sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Delay,
        coefficients::{coefficients_for_delay, kernel_for_delay},
    };

    #[test]
    fn recurrence_matches_the_series() {
        for delay in Delay::ALL {
            let width = delay.taps();
            let coefficients = coefficients_for_delay(delay);
            let times: [f64; 100] = std::array::from_fn(|index| (index as f64 / 99.0 - 0.5) * 31.9);
            let (impulse, _) = kernel_for_delay(delay).impulse_and_step(times);
            for (time, impulse) in times.into_iter().zip(impulse) {
                let sum: f64 = coefficients
                    .iter()
                    .enumerate()
                    .map(|(index, coefficient)| {
                        coefficient * (PI * (2 * index + 1) as f64 * time / width as f64).cos()
                    })
                    .sum();
                assert!((impulse - sum).abs() < 1e-12, "{delay:?} at {time}");
            }
        }
    }

    #[test]
    fn step_is_the_integral_of_the_impulse() {
        const STEPS_PER_FRAME: usize = 64;
        for delay in Delay::ALL {
            let kernel = kernel_for_delay(delay);
            let half_width = delay.taps() as f64 / 2.0;
            let step_width = 1.0 / STEPS_PER_FRAME as f64;
            let mut integral = 0.0;
            for index in 0..delay.taps() * STEPS_PER_FRAME {
                let start = -half_width + index as f64 * step_width;
                let times = [start, start + 0.5 * step_width, start + step_width];
                let (impulse, step) = kernel.impulse_and_step(times);
                integral += step_width / 6.0 * (impulse[0] + 4.0 * impulse[1] + impulse[2]);
                assert!((integral - step[2]).abs() < 1e-8, "{delay:?} at {index}");
            }
        }
    }

    #[test]
    fn kernel_ends_are_silent() {
        for delay in Delay::ALL {
            let kernel = kernel_for_delay(delay);
            let half_width = delay.taps() as f64 / 2.0;
            let values = kernel.impulse_and_step([-half_width - 1.0, -half_width, half_width]);
            assert_eq!(values, ([0.0; 3], [0.0, 0.0, 1.0]));
        }
    }

    #[test]
    fn spectrum_matches_a_numeric_transform() {
        const STEPS_PER_FRAME: usize = 32;
        let kernel = kernel_for_delay(Delay::_15);
        for frequency in [0.0, 0.1, 0.4, 0.5, 0.7] {
            let numeric: f64 = (0..32 * STEPS_PER_FRAME)
                .map(|index| {
                    let time = (index as f64 + 0.5) / STEPS_PER_FRAME as f64 - 16.0;
                    kernel.impulse_and_step([time]).0[0] * (2.0 * PI * frequency * time).cos()
                        / STEPS_PER_FRAME as f64
                })
                .sum();
            assert!((numeric - kernel.spectrum(frequency)).abs() < 1e-6);
        }
    }
}
