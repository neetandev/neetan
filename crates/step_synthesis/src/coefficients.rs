//! Coefficients of the shared kernel for every selectable delay.
//!
//! The constants are the coefficients `c[j]` of the cosine series in `kernel.rs`. They are the result of
//! the minimax design in `design.rs`, a low pass filter with linear phase and equal weighted ripples.
//!
//! | band          | frequencies in kHz                     | target | tolerance |
//! | ------------- | -------------------------------------- | ------ | --------- |
//! | pass band     | 0 to 20                                | 1      | 0.1 dB    |
//! | stop band `k` | `48 k - 20` to `48 k + 20`, `k` 1 to 6 | 0      | -96 dB    |
//!
//! The stop bands hold the frequencies that fold into the pass band at the output rate of 48 kHz. The
//! frequencies between the bands are free. The design has no fixed coefficients and runs 30 rounds of
//! Lawson's method. The results are better than both tolerances:
//!
//! | delay in frames | kernel length in frames | pass band deviation | stop band level |
//! | --------------- | ----------------------- | ------------------- | --------------- |
//! | 15              | 32                      | 1.9e-3              | -117.5 dB       |
//! | 31              | 64                      | 3.2e-7              | -193 dB         |
//! | 47              | 96                      | 1e-10               | -260 dB         |

use crate::{Delay, kernel::Kernel};

/// Cosine coefficients of the kernel for a delay of 15 frames.
const COEFFICIENTS_FOR_DELAY_15: [f64; 31] = [
    6.255109182419295e-2,
    6.257524133384336e-2,
    6.252755156711559e-2,
    6.25956108600889e-2,
    6.251072196626278e-2,
    6.260967029669019e-2,
    6.250060969074285e-2,
    6.26148959518331e-2,
    6.250007172354012e-2,
    6.261149506969454e-2,
    6.25031735942717e-2,
    6.261313909983687e-2,
    6.250132560085013e-2,
    6.221783108529077e-2,
    5.238300538450493e-2,
    2.733796245338173e-2,
    6.7150160317095715e-3,
    5.129719205399043e-4,
    1.7681768125156891e-6,
    -7.127759194338509e-8,
    1.1211253847461511e-8,
    6.239418811920241e-8,
    -7.778912565582481e-8,
    6.709185304706185e-8,
    -4.974130748764073e-8,
    3.103227152972225e-8,
    -1.6170410657286963e-8,
    2.5601272667350304e-9,
    6.603587660794128e-9,
    -1.0984896558953871e-8,
    9.019774032266471e-9,
];

/// Cosine coefficients of the kernel for a delay of 31 frames.
const COEFFICIENTS_FOR_DELAY_31: [f64; 56] = [
    3.125000455869392e-2,
    3.125000495654045e-2,
    3.125000408111929e-2,
    3.125000538632645e-2,
    3.125000364256451e-2,
    3.1250005868801e-2,
    3.1250003257795464e-2,
    3.1250006136651215e-2,
    3.1250002816141056e-2,
    3.1250006440337416e-2,
    3.1250002546685265e-2,
    3.125000679656885e-2,
    3.125000247763954e-2,
    3.125000676850088e-2,
    3.1250002538820626e-2,
    3.1250006654041824e-2,
    3.125000268125645e-2,
    3.125000642624801e-2,
    3.1250003336693366e-2,
    3.1250005370690455e-2,
    3.125000474738847e-2,
    3.125000346039416e-2,
    3.125000730624223e-2,
    3.125000045773657e-2,
    3.1250009050499884e-2,
    3.125000550077606e-2,
    3.125000802062292e-2,
    3.124032768377343e-2,
    3.096313189097735e-2,
    2.904576092902851e-2,
    2.3293084718261033e-2,
    1.4159581212512684e-2,
    5.865186669034873e-3,
    1.4921149127266953e-3,
    2.0242492032943485e-4,
    1.123218354376557e-5,
    1.2396088930009115e-7,
    1.1996057491591747e-12,
    4.254742679382231e-12,
    6.388122165013499e-12,
    -4.767744234790455e-13,
    -5.407070419157757e-12,
    6.187476116060121e-12,
    -3.820608433468671e-12,
    4.682590230962761e-13,
    2.3843807016109096e-12,
    -4.473713515330138e-12,
    5.787015094887701e-12,
    -6.389592141976499e-12,
    6.249818915681603e-12,
    -5.983352734734756e-12,
    5.3949531143215676e-12,
    -4.854682159503439e-12,
    4.013649606091367e-12,
    -3.5168636098186214e-12,
    3.70216191195905e-12,
];

/// Cosine coefficients of the kernel for a delay of 47 frames.
const COEFFICIENTS_FOR_DELAY_47: [f64; 81] = [
    2.0833333332819677e-2,
    2.0833333332546004e-2,
    2.0833333333176426e-2,
    2.0833333332295728e-2,
    2.083333333334763e-2,
    2.0833333332191506e-2,
    2.0833333333409105e-2,
    2.0833333332169163e-2,
    2.0833333333389326e-2,
    2.083333333219529e-2,
    2.0833333333365633e-2,
    2.0833333332233406e-2,
    2.0833333333341184e-2,
    2.083333333226217e-2,
    2.0833333333326976e-2,
    2.083333333228731e-2,
    2.083333333328553e-2,
    2.0833333332287048e-2,
    2.0833333333300685e-2,
    2.0833333332268878e-2,
    2.0833333333318473e-2,
    2.0833333332249196e-2,
    2.0833333333338103e-2,
    2.0833333332227474e-2,
    2.083333333335913e-2,
    2.083333333220599e-2,
    2.0833333333386946e-2,
    2.0833333332173343e-2,
    2.0833333333421515e-2,
    2.083333333220136e-2,
    2.0833333333336382e-2,
    2.0833333332364413e-2,
    2.0833333333053424e-2,
    2.0833333332767552e-2,
    2.083333333250254e-2,
    2.0833333333350135e-2,
    2.083333333223829e-2,
    2.0833333332711954e-2,
    2.083333333335363e-2,
    2.0833333333191584e-2,
    2.083333208812103e-2,
    2.0832994500506942e-2,
    2.082291946311925e-2,
    2.071592514557334e-2,
    2.0142624973885623e-2,
    1.8327597946776325e-2,
    1.4638181653720399e-2,
    9.600176901386752e-3,
    4.876142955755454e-3,
    1.820638104291801e-3,
    4.730470000744243e-4,
    7.971283340399798e-5,
    7.829849279114783e-6,
    3.7158788003468763e-7,
    5.68473370787696e-9,
    7.149453518487469e-12,
    -7.10254865591713e-16,
    3.847083801377389e-16,
    -1.0393715365539147e-16,
    -8.51821853522103e-16,
    1.3881199284599798e-16,
    6.479939428864302e-16,
    -8.135380502139194e-16,
    4.56734704212392e-16,
    3.67223514031435e-17,
    -4.778110047574365e-16,
    7.399023710734716e-16,
    -8.588835116293846e-16,
    7.780022438031354e-16,
    -6.44938365404684e-16,
    4.670506185092006e-16,
    -2.585095522493078e-16,
    5.917824274215739e-17,
    1.19121174757887e-16,
    -2.921109548554086e-16,
    4.53492008827986e-16,
    -5.188173809980603e-16,
    6.081021131147909e-16,
    -6.523684750748022e-16,
    6.473937355249338e-16,
    -5.805946969663721e-16,
];

/// Cosine coefficients of the shared kernel for `delay`.
pub(crate) fn coefficients_for_delay(delay: Delay) -> &'static [f64] {
    match delay {
        Delay::_15 => &COEFFICIENTS_FOR_DELAY_15,
        Delay::_31 => &COEFFICIENTS_FOR_DELAY_31,
        Delay::_47 => &COEFFICIENTS_FOR_DELAY_47,
    }
}

/// Creates the shared kernel for `delay`.
pub(crate) fn kernel_for_delay(delay: Delay) -> Kernel {
    Kernel::new(delay.taps(), coefficients_for_delay(delay).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        OUTPUT_SAMPLE_RATE,
        design::{Specification, design, measure_bands},
    };

    /// Upper edge of the pass band in cycles per output frame, equal to 20 kHz.
    const PASS_BAND_EDGE: f64 = 20_000.0 / OUTPUT_SAMPLE_RATE as f64;
    /// Number of stop bands of the design.
    const STOP_BAND_COUNT: usize = 6;
    /// Number of reweighted least squares solutions.
    const DESIGN_ROUNDS: usize = 30;
    /// Highest cosine frequency relative to the lower edge of the first stop band.
    const TERM_FREQUENCY_FACTOR: f64 = 1.35;
    /// Additional cosine terms for the transition between the bands.
    const TRANSITION_TERMS: f64 = 6.0;

    /// Limits for the constants of one delay.
    struct Limits {
        delay: Delay,
        /// Deviation from the gain 1 in the pass band.
        pass_band: f64,
        /// Level in the stop bands in dB.
        stop_band_decibels: f64,
        /// Difference of one coefficient to the design.
        ///
        /// The last digits of `sin` change the coefficients of the transition band. The effect
        /// grows with the kernel length.
        coefficient_tolerance: f64,
    }

    const LIMITS: [Limits; 3] = [
        Limits {
            delay: Delay::_15,
            pass_band: 1.9e-3,
            stop_band_decibels: -117.5,
            coefficient_tolerance: 1e-12,
        },
        Limits {
            delay: Delay::_31,
            pass_band: 3.2e-7,
            stop_band_decibels: -193.0,
            coefficient_tolerance: 1e-9,
        },
        Limits {
            delay: Delay::_47,
            pass_band: 1e-10,
            stop_band_decibels: -260.0,
            coefficient_tolerance: 1e-5,
        },
    ];

    /// The first `count` bands that fold into the pass band at the output rate.
    fn stop_bands(count: usize) -> Vec<(f64, f64)> {
        (1..=count)
            .map(|image| image as f64)
            .map(|center| (center - PASS_BAND_EDGE, center + PASS_BAND_EDGE))
            .collect()
    }

    #[test]
    fn constants_meet_the_band_limits() {
        const MEASURED_STOP_BANDS: usize = 16;
        for limits in LIMITS {
            let delay = limits.delay;
            let kernel = kernel_for_delay(delay);
            let (pass_band, stop_band) = measure_bands(
                &kernel,
                delay.taps(),
                PASS_BAND_EDGE,
                &stop_bands(MEASURED_STOP_BANDS),
            );
            let stop_band = 20.0 * stop_band.log10();
            assert!(pass_band < limits.pass_band, "{delay:?} {pass_band:e}");
            assert!(
                stop_band < limits.stop_band_decibels,
                "{delay:?} {stop_band}"
            );
        }
    }

    #[test]
    fn design_reproduces_the_constants() {
        for limits in LIMITS {
            let delay = limits.delay;
            let width = delay.taps();
            let highest_frequency = (1.0 - PASS_BAND_EDGE) * TERM_FREQUENCY_FACTOR;
            let constants = coefficients_for_delay(delay);
            let designed = design(&Specification {
                width,
                pass_band_edge: PASS_BAND_EDGE,
                stop_bands: stop_bands(STOP_BAND_COUNT),
                fixed_terms: 0,
                designed_terms: (highest_frequency * width as f64 + TRANSITION_TERMS) as usize,
                rounds: DESIGN_ROUNDS,
            });
            assert_eq!(constants.len(), designed.len());
            for (index, (constant, designed)) in constants.iter().zip(&designed).enumerate() {
                let difference = (constant - designed).abs();
                assert!(
                    difference < limits.coefficient_tolerance,
                    "{delay:?} coefficient {index}: {difference:e}"
                );
            }
        }
    }
}
