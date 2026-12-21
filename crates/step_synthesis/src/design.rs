//! Minimax design of the kernel coefficients.
//!
//! # Problem
//!
//! The design finds the coefficients of the cosine series in `kernel.rs`. It minimizes the highest
//! weighted deviation of the gain `G(f)` from the target gain:
//!
//! ```text
//! minimize over c:  max over f of |G(f) - target(f)| / tolerance(f)
//! ```
//!
//! The result is a minimax low pass filter with linear phase, also known as an equiripple filter. The
//! highest ripples of all bands have the same weighted height before the last scale to gain 1 at 0 Hz.
//!
//! # Bands
//!
//! | band                  | target | tolerance                 |
//! | --------------------- | ------ | ------------------------- |
//! | pass band             | 1      | 0.0116, equal to 0.1 dB   |
//! | stop bands            | 0      | 1.585e-5, equal to -96 dB |
//! | all other frequencies | free   | none                      |
//!
//! The pass band starts at 0 Hz. The free bands are the transition from the pass band to the first stop
//! band and the gaps between the stop bands. The coefficients determine the gain there. The tolerances
//! are weights. The design reduces both errors below them by the same factor when the kernel is long
//! enough.
//!
//! # Method
//!
//! The method is Lawson's algorithm, an iteratively reweighted least squares method. The gain is linear in
//! the coefficients. Every point of a frequency grid gives one linear equation, and every round solves the
//! weighted least squares problem with Householder reflections. The next round multiplies the weight of each
//! point by its error. The weights gather at the highest ripples, and the solution approaches the minimax
//! solution. The design keeps the best round.
//!
//! # Fixed coefficients
//!
//! A specification can fix the first coefficients at `2 / width`. At the frequency of a cosine term only
//! this term contributes to the gain, and the gain there is `c[j] * width / 2`. The fixed value is
//! therefore the gain 1 at the frequencies of the fixed terms.

use std::f64::consts::PI;

#[cfg(test)]
use crate::kernel::Kernel;
use crate::kernel::cosine_term_spectrum;

/// Allowed deviation in the pass band, equal to 0.1 dB.
const PASS_BAND_TOLERANCE: f64 = 0.0116;
/// Allowed level in the stop bands, equal to -96 dB.
const STOP_BAND_TOLERANCE: f64 = 1.585e-5;
/// Grid points for each frequency step of `1 / width`.
const GRID_DENSITY: f64 = 8.0;
/// Lowest relative weight of a grid point.
const MINIMUM_WEIGHT: f64 = 1e-14;

/// Bands and size of a minimax low pass kernel. Frequencies are in cycles per output frame.
pub(crate) struct Specification {
    /// Kernel length in output frames.
    pub(crate) width: usize,
    /// Upper edge of the pass band. The pass band starts at 0.
    pub(crate) pass_band_edge: f64,
    /// Lower and upper edge of every stop band.
    pub(crate) stop_bands: Vec<(f64, f64)>,
    /// Number of first cosine terms with the fixed coefficient `2 / width`.
    pub(crate) fixed_terms: usize,
    /// Number of following cosine terms with a designed coefficient.
    pub(crate) designed_terms: usize,
    /// Number of reweighted least squares solutions.
    pub(crate) rounds: usize,
}

/// One frequency of the design grid.
struct GridPoint {
    frequency: f64,
    target: f64,
    scale: f64,
}

/// Designs the cosine coefficients of the minimax low pass kernel for `specification`.
///
/// The design uses Lawson's iteratively reweighted least squares method. A last scale gives the gain 1 at
/// 0 Hz. The deviation in the pass band is therefore up to twice the optimized deviation.
pub(crate) fn design(specification: &Specification) -> Vec<f64> {
    let width = specification.width as f64;
    let fixed_terms = specification.fixed_terms;
    let designed_terms = specification.designed_terms;
    let fixed_coefficient = 2.0 / width;
    let equations: Vec<Vec<f64>> = design_grid(specification)
        .iter()
        .map(|point| {
            let term = |index| cosine_term_spectrum(width, index, point.frequency);
            let fixed_gain = fixed_coefficient * (0..fixed_terms).map(term).sum::<f64>();
            (fixed_terms..fixed_terms + designed_terms)
                .map(term)
                .chain([point.target - fixed_gain])
                .map(|value| value * point.scale)
                .collect()
        })
        .collect();

    let mut weights = vec![1.0 / equations.len() as f64; equations.len()];
    let mut best_error = f64::MAX;
    let mut best_coefficients = Vec::new();
    for _ in 0..specification.rounds {
        let mut weighted: Vec<Vec<f64>> = equations
            .iter()
            .zip(&weights)
            .map(|(equation, weight)| {
                let root = weight.sqrt();
                equation.iter().map(|value| value * root).collect()
            })
            .collect();
        let coefficients = solve_least_squares(&mut weighted, designed_terms);
        let errors: Vec<f64> = equations
            .iter()
            .map(|equation| {
                let result: f64 = equation
                    .iter()
                    .zip(&coefficients)
                    .map(|(factor, coefficient)| factor * coefficient)
                    .sum();
                (result - equation[designed_terms]).abs()
            })
            .collect();
        let worst_error = errors.iter().copied().fold(0.0, f64::max);
        if worst_error < best_error {
            best_error = worst_error;
            best_coefficients = coefficients;
        }
        for (weight, error) in weights.iter_mut().zip(&errors) {
            *weight = (*weight * error / worst_error).max(MINIMUM_WEIGHT);
        }
        let total: f64 = weights.iter().sum();
        weights.iter_mut().for_each(|weight| *weight /= total);
    }

    let mut coefficients = vec![fixed_coefficient; fixed_terms];
    coefficients.append(&mut best_coefficients);
    let gain: f64 = coefficients
        .iter()
        .enumerate()
        .map(|(index, coefficient)| coefficient * cosine_term_spectrum(width, index, 0.0))
        .sum();
    coefficients
        .iter_mut()
        .for_each(|coefficient| *coefficient /= gain);
    coefficients
}

/// Frequencies of the pass band and of all stop bands. The points are denser at the band edges.
fn design_grid(specification: &Specification) -> Vec<GridPoint> {
    let mut grid = Vec::new();
    let mut add_band = |start: f64, end: f64, target: f64, scale: f64| {
        let intervals = ((end - start) * specification.width as f64 * GRID_DENSITY).ceil() as usize;
        grid.extend((0..=intervals).map(|index| {
            let position = 0.5 - 0.5 * (PI * index as f64 / intervals as f64).cos();
            GridPoint {
                frequency: start + (end - start) * position,
                target,
                scale,
            }
        }));
    };
    let pass_band_scale = STOP_BAND_TOLERANCE / PASS_BAND_TOLERANCE;
    add_band(0.0, specification.pass_band_edge, 1.0, pass_band_scale);
    for (start, end) in &specification.stop_bands {
        add_band(*start, *end, 0.0, 1.0);
    }
    grid
}

/// Solves an overdetermined system with Householder reflections.
///
/// Every row holds `unknowns` factors and the right hand side.
pub(crate) fn solve_least_squares(rows: &mut [Vec<f64>], unknowns: usize) -> Vec<f64> {
    for column in 0..unknowns {
        let norm = rows[column..]
            .iter()
            .map(|row| row[column] * row[column])
            .sum::<f64>()
            .sqrt();
        let diagonal = if rows[column][column] > 0.0 {
            -norm
        } else {
            norm
        };
        let mut reflection: Vec<f64> = rows[column..].iter().map(|row| row[column]).collect();
        reflection[0] -= diagonal;
        let reflection_norm: f64 = reflection.iter().map(|value| value * value).sum();
        if reflection_norm == 0.0 {
            continue;
        }
        let mut products = vec![0.0; unknowns + 1 - column];
        for (row, factor) in rows[column..].iter().zip(&reflection) {
            for (product, value) in products.iter_mut().zip(&row[column..]) {
                *product += factor * value;
            }
        }
        for (row, factor) in rows[column..].iter_mut().zip(&reflection) {
            let scale = 2.0 * factor / reflection_norm;
            for (value, product) in row[column..].iter_mut().zip(&products) {
                *value -= scale * product;
            }
        }
    }
    let mut solution = vec![0.0; unknowns];
    for index in (0..unknowns).rev() {
        let known: f64 = (index + 1..unknowns)
            .map(|other| rows[index][other] * solution[other])
            .sum();
        solution[index] = (rows[index][unknowns] - known) / rows[index][index];
    }
    solution
}

/// Highest deviation from the gain 1 up to `pass_band_edge` and highest gain in `stop_bands`.
#[cfg(test)]
pub(crate) fn measure_bands(
    kernel: &Kernel,
    width: usize,
    pass_band_edge: f64,
    stop_bands: &[(f64, f64)],
) -> (f64, f64) {
    /// Measured points for each frequency step of `1 / width`.
    const DENSITY: f64 = 24.0;
    let highest = |start: f64, end: f64, target: f64| {
        let intervals = ((end - start) * width as f64 * DENSITY).ceil() as usize;
        (0..=intervals)
            .map(|index| start + (end - start) * index as f64 / intervals as f64)
            .map(|frequency| (kernel.spectrum(frequency) - target).abs())
            .fold(0.0, f64::max)
    };
    let stop_band = stop_bands
        .iter()
        .map(|(start, end)| highest(*start, *end, 0.0))
        .fold(0.0, f64::max);
    (highest(0.0, pass_band_edge, 1.0), stop_band)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kernel of 16 frames with 11 designed terms after `fixed_terms`.
    fn specification(fixed_terms: usize) -> Specification {
        Specification {
            width: 16,
            pass_band_edge: 0.2,
            stop_bands: vec![(0.5, 1.5)],
            fixed_terms,
            designed_terms: 11 - fixed_terms,
            rounds: 200,
        }
    }

    /// Local maxima of the weighted error in one band, its edges included.
    fn ripples(kernel: &Kernel, start: f64, end: f64, target: f64, tolerance: f64) -> Vec<f64> {
        const POINTS: usize = 4_000;
        let inside = (0..=POINTS)
            .map(|index| start + (end - start) * index as f64 / POINTS as f64)
            .map(|frequency| (kernel.spectrum(frequency) - target).abs() / tolerance);
        let errors: Vec<f64> = [0.0].into_iter().chain(inside).chain([0.0]).collect();
        errors
            .windows(3)
            .filter(|errors| errors[0] < errors[1] && errors[1] >= errors[2])
            .map(|errors| errors[1])
            .collect()
    }

    #[test]
    fn highest_ripples_of_a_band_have_equal_height() {
        let kernel = Kernel::new(16, design(&specification(0)));
        let pass_band = ripples(&kernel, 0.0, 0.2, 1.0, PASS_BAND_TOLERANCE);
        let stop_band = ripples(&kernel, 0.5, 1.5, 0.0, STOP_BAND_TOLERANCE);
        for (mut heights, equal_heights) in [(pass_band, 2), (stop_band, 5)] {
            heights.sort_by(|first, second| second.total_cmp(first));
            let lowest = heights[equal_heights - 1];
            assert!(lowest > 0.95 * heights[0], "{heights:?}");
        }
    }

    #[test]
    fn fixed_terms_have_the_gain_of_the_pass_band() {
        let coefficients = design(&specification(2));
        assert_eq!(coefficients.len(), 11);
        let kernel = Kernel::new(16, coefficients.clone());
        assert!((kernel.spectrum(0.0) - 1.0).abs() < 1e-12);
        assert_eq!(coefficients[0], coefficients[1]);
        for (index, coefficient) in coefficients[..2].iter().enumerate() {
            let gain = kernel.spectrum((index as f64 + 0.5) / 16.0);
            assert!((gain - 8.0 * coefficient).abs() < 1e-12);
            assert!((gain - 1.0).abs() < 0.01, "{gain}");
        }
    }
}
