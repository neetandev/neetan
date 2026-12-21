//! Start of a constant sample stream in closed form.
//!
//! # Problem
//!
//! A stream with the level 1 and the sample period `P` in output frames starts at the time 0. Its output is
//! the sum of one kernel for every sample:
//!
//! ```text
//! S(t) = P * (h(t) + h(t - P) + h(t - 2 P) + ...)
//! ```
//!
//! The sum has as many terms as samples lie within the kernel length. A stream of 166400 Hz has 333 of them
//! for a delay of 47 frames.
//!
//! # Euler-Maclaurin formula
//!
//! The formula replaces the sum by the integral `H` of the kernel and by terms at the start of the stream.
//! `B[2 k]` are the Bernoulli numbers, and `h^(n)` is the derivative of order `n`:
//!
//! ```text
//! S(t) = H(t) + P / 2 * h(t) + sum over k from 1 of B[2 k] / (2 k)! * P^(2 k) * h^(2 k - 1)(t)
//! ```
//!
//! The frequency response of the derivative terms at the angular frequency `w` in radians per frame is
//! `-i g(w)` with
//!
//! ```text
//! g(w) = P / 2 * cot(w P / 2) - 1 / w = -(sum over k from 1 of |B[2 k]| / (2 k)! * w^(2 k - 1) * P^(2 k))
//! ```
//!
//! The series converges below the sample rate. The kernel has no content there or above, and its content
//! above half of the output rate is part of its transition.
//!
//! # Differences of kernels
//!
//! The kernel tables hold no derivatives. Differences of shifted kernels replace them:
//!
//! ```text
//! sum over j from 1 to 5 of a[j] * (h(t - j d) - h(t + j d))    with d = 3 / 8 frame
//! ```
//!
//! This sum has the frequency response `-i * (sum over j of a[j] * 2 sin(j d w))`. The shifts are whole
//! table rows. The interpolation between two rows therefore has the same relative error as for one kernel.
//!
//! The weights `a[j]` depend on the period only. The series splits them into the powers of the period:
//!
//! ```text
//! a[j] = sum over k from 1 to 8 of m[k][j] * P^(2 k)
//! ```
//!
//! The matrix `m` is the least squares solution of `sum over j of m[k][j] * 2 sin(j d w) = -|B[2 k]| / (2 k)! *
//! w^(2 k - 1)` for every `k` on a uniform grid up to half of the output rate.
//!
//! # Error
//!
//! The highest deviation from the sum is below 4e-6, or -107 dB, at 44100 Hz and below 1.1e-6 from 55000 Hz
//! on. This holds for the shared kernels of all delays.

use std::{array, f64::consts::PI, sync::LazyLock};

use crate::design::solve_least_squares;

/// Number of kernel pairs in the difference sum.
pub(crate) const SHIFTS: usize = 5;
/// Distance `d` between two shifted kernels in output frames.
pub(crate) const SHIFT: f64 = 0.375;

/// Number of terms of the Euler-Maclaurin formula.
const TERMS: usize = 8;
/// Bernoulli numbers `|B[2 k]|` for `k` from 1 on.
const BERNOULLI_NUMBERS: [f64; TERMS] = [
    1.0 / 6.0,
    1.0 / 30.0,
    1.0 / 42.0,
    1.0 / 30.0,
    5.0 / 66.0,
    691.0 / 2_730.0,
    7.0 / 6.0,
    3_617.0 / 510.0,
];
/// Half of the output rate in radians per output frame. It ends the grid of the least squares solution.
const HIGHEST_FREQUENCY: f64 = PI;
/// Number of frequencies on the grid.
const GRID_POINTS: usize = 60;

/// The matrix `m`. Every row holds the factors of one power of the period.
static WEIGHT_FACTORS: LazyLock<[[f64; SHIFTS]; TERMS]> = LazyLock::new(design_weight_factors);

/// Builds the factors of the weights if they do not exist.
pub(crate) fn prepare_shift_weights() {
    LazyLock::force(&WEIGHT_FACTORS);
}

/// Weights `a[j]` of the shifted kernels for a stream with `period` in output frames.
pub(crate) fn shift_weights(period: f64) -> [f64; SHIFTS] {
    let squared_period = period * period;
    let mut weights = [0.0; SHIFTS];
    for factors in WEIGHT_FACTORS.iter().rev() {
        for (weight, factor) in weights.iter_mut().zip(factors) {
            *weight = (*weight + factor) * squared_period;
        }
    }
    weights
}

/// Solves the least squares problem of every power of the period.
fn design_weight_factors() -> [[f64; SHIFTS]; TERMS] {
    let mut factorial = 1.0;
    array::from_fn(|term| {
        let order = 2 * term + 2;
        factorial *= ((order - 1) * order) as f64;
        let coefficient = -BERNOULLI_NUMBERS[term] / factorial;
        let mut equations: Vec<Vec<f64>> = (1..=GRID_POINTS)
            .map(|point| {
                let frequency = HIGHEST_FREQUENCY * point as f64 / GRID_POINTS as f64;
                (1..=SHIFTS)
                    .map(|shift| 2.0 * (shift as f64 * SHIFT * frequency).sin())
                    .chain([coefficient * frequency.powi(order as i32 - 1)])
                    .collect()
            })
            .collect();
        let solution = solve_least_squares(&mut equations, SHIFTS);
        array::from_fn(|shift| solution[shift])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Delay, coefficients::kernel_for_delay, table::PHASES};

    #[test]
    fn shift_is_a_whole_number_of_table_rows() {
        assert_eq!((SHIFT * PHASES as f64).fract(), 0.0);
    }

    #[test]
    fn closed_form_equals_the_sum_of_all_samples() {
        for delay in Delay::ALL {
            let kernel = kernel_for_delay(delay);
            let half_width = delay.taps() as f64 / 2.0;
            let impulse = |time: f64| kernel.impulse_and_step([time]).0[0];
            for (hertz, limit) in [
                (44_100.0, 4e-6),
                (48_000.0, 2.5e-6),
                (55_466.7, 1.1e-6),
                (166_400.0, 1.1e-6),
                (4_000_000.0, 1.1e-6),
            ] {
                let period = 48_000.0 / hertz;
                let weights = shift_weights(period);
                for index in 0..200 {
                    let time = (index as f64 / 199.0 * 2.0 - 1.0) * (half_width - 0.5);
                    let samples = ((time + half_width) / period) as usize + 1;
                    let expected: f64 = (0..samples)
                        .map(|sample| period * impulse(time - sample as f64 * period))
                        .sum();
                    let ([value], [integral]) = kernel.impulse_and_step([time]);
                    let mut sum = integral + 0.5 * period * value;
                    for (index, weight) in weights.into_iter().enumerate() {
                        let shift = (index + 1) as f64 * SHIFT;
                        sum += weight * (impulse(time - shift) - impulse(time + shift));
                    }
                    let error = (sum - expected).abs();
                    assert!(error < limit, "{delay:?} {hertz} Hz at {time}: {error}");
                }
            }
        }
    }
}
