//! Kernels for sample streams below 44100 Hz.
//!
//! # Purpose
//!
//! A sample stream of the rate `r` has images of its tones. A tone of `f` Hz has images at `k r - f` and
//! `k r + f` for every whole number `k` from 1 on. The shared kernel passes the images below 20 kHz. A
//! low rate kernel has its stop band at the images.
//!
//! # Rates of the kernels
//!
//! The kernels have rates in steps of 100 Hz. The rate of a stream is rounded down to the rate of its
//! kernel. The stop band therefore starts at or below the first image of the stream. The pass band edge is
//! less than 50 Hz lower than the edge for the exact rate.
//!
//! # Kernel
//!
//! The kernels are minimax low pass filters with linear phase, written as the cosine series of `kernel.rs`.
//! `design.rs` optimizes their coefficients with Lawson's iteratively reweighted least squares method.
//! With `T` as the kernel length in output frames, `r` as the rate of the kernel and all frequencies in
//! cycles per output frame:
//!
//! | band       | frequencies                 | target | tolerance |
//! | ---------- | --------------------------- | ------ | --------- |
//! | pass band  | 0 to `p`                    | 1      | 0.1 dB    |
//! | transition | `p` to `r - p`              | free   | none      |
//! | stop band  | `r - p` to `r - p + 16 / T` | 0      | -96 dB    |
//!
//! The pass band edge is `p = (r - 4.5 / T) / 2`, but at least `r / 20`. The transition is centered at half
//! of the rate. It has a width of `4.5 / T`, or `0.9 r` where the minimum applies. The minimum applies to
//! rates up to 7500, 3750 or 2500 Hz for a delay of 15, 31 or 47 frames. A tone up to `p` has all its images
//! in the stop band. The gain above the listed end of the stop band exceeds the highest ripple inside by
//! less than 1 dB.
//!
//! # Fixed and designed coefficients
//!
//! A cosine term more than 2 steps of `1 / T` below the transition has the fixed coefficient `2 / T`, which
//! is the gain 1 at its frequency. The series ends 2 steps above the transition, and all higher terms are 0.
//! A free optimization of all terms gives nearly the same values there. The design has at most 10 unknown
//! coefficients and takes less than 1 ms.
//!
//! # Limits
//!
//! [`Delay`] lists the usable rates and the levels of the images. The first image and the pass band need a
//! transition between them. A kernel of `T` frames cannot make this transition narrow enough for rates
//! below about `4 / T`. The pass band edge for some rates:
//!
//! | rate in Hz | delay 15 | delay 31 | delay 47 |
//! | ---------- | -------- | -------- | -------- |
//! | 3900       | 195 Hz   | 262 Hz   | 825 Hz   |
//! | 8000       | 625 Hz   | 2312 Hz  | 2875 Hz  |
//! | 11000      | 2125 Hz  | 3812 Hz  | 4375 Hz  |
//! | 22000      | 7625 Hz  | 9312 Hz  | 9875 Hz  |
//! | 32000      | 12625 Hz | 14312 Hz | 14875 Hz |
//!
//! Higher tones lose level towards half of the rate, and their images rise. Images of one tone at the same
//! output frequency add up. This happens at rates such as 4000 or 24000 Hz, which divide the output rate.

use std::{
    fmt,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use crate::{
    Delay, OUTPUT_SAMPLE_RATE, Rate,
    design::{Specification, design},
    kernel::Kernel,
    table::{KernelTable, TAPS_FOR_DELAY_15, TAPS_FOR_DELAY_31, TAPS_FOR_DELAY_47},
};

/// Distance between the rates of two kernels in Hz.
const RATE_STEP: u32 = 100;
/// Width of the transition between the pass band and the stop band in steps of `1 / T`.
const TRANSITION_WIDTH: f64 = 4.5;
/// Lowest pass band edge as a part of the rate.
const MINIMUM_PASS_BAND: f64 = 0.05;
/// Width of the designed stop band in steps of `1 / T`.
const STOP_BAND_WIDTH: f64 = 16.0;
/// Distance of the designed cosine terms to the transition in steps of `1 / T`.
const DESIGN_MARGIN: f64 = 2.0;
/// Number of reweighted least squares solutions.
const DESIGN_ROUNDS: usize = 10;

/// Impulse table of the kernel for one low rate.
struct LowRateTable {
    delay: Delay,
    /// Rate of the kernel in Hz.
    hertz: u32,
    /// All rows of the table in one slice.
    impulse: &'static [f32],
}

/// All low rate tables of the process.
static TABLES: Mutex<Vec<LowRateTable>> = Mutex::new(Vec::new());

/// Rate in Hz of the kernel for a stream of `rate`.
///
/// It is the rate of the stream rounded down to a multiple of [`RATE_STEP`], but at least [`RATE_STEP`].
pub(crate) fn kernel_hertz(rate: Rate) -> u32 {
    (rate.whole_hertz() / RATE_STEP * RATE_STEP).max(RATE_STEP)
}

/// Finds or creates the impulse table of the kernel for `hertz`.
///
/// The tables exist until the end of the process. The search takes a lock. A creation allocates and
/// logs one information message.
pub(crate) fn low_rate_table(delay: Delay, hertz: u32) -> &'static [f32] {
    let (impulse, creation) = find_or_create(delay, hertz);
    if let Some(creation) = creation {
        common::info!("{creation}");
    }
    impulse
}

/// Creation of a low rate kernel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct KernelCreation {
    delay: Delay,
    /// Rate of the kernel in Hz.
    hertz: u32,
    /// Time of the design and of the table.
    creation_time: Duration,
}

/// Finds the impulse table of the kernel for `hertz` or creates it. A created table comes with its creation.
fn find_or_create(delay: Delay, hertz: u32) -> (&'static [f32], Option<KernelCreation>) {
    let mut tables = TABLES.lock().unwrap_or_else(PoisonError::into_inner);
    let found = tables
        .iter()
        .find(|table| table.delay == delay && table.hertz == hertz);
    if let Some(table) = found {
        return (table.impulse, None);
    }
    let start = Instant::now();
    let kernel = low_rate_kernel(delay.taps(), hertz);
    let impulse = match delay {
        Delay::_15 => leak_impulse_table::<TAPS_FOR_DELAY_15>(&kernel),
        Delay::_31 => leak_impulse_table::<TAPS_FOR_DELAY_31>(&kernel),
        Delay::_47 => leak_impulse_table::<TAPS_FOR_DELAY_47>(&kernel),
    };
    tables.push(LowRateTable {
        delay,
        hertz,
        impulse,
    });
    let creation = KernelCreation {
        delay,
        hertz,
        creation_time: start.elapsed(),
    };
    (impulse, Some(creation))
}

impl fmt::Display for KernelCreation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let edge = pass_band_edge(self.delay.taps(), self.hertz);
        write!(
            formatter,
            "created the low rate kernel for {} Hz with a pass band up to {edge:.0} Hz and a delay of \
             {} frames in {} us",
            self.hertz,
            self.delay.frames(),
            self.creation_time.as_micros()
        )
    }
}

/// Builds the impulse table of `kernel` for the rest of the process.
fn leak_impulse_table<const TAPS: usize>(kernel: &Kernel) -> &'static [f32] {
    Box::leak(KernelTable::<TAPS>::new(kernel).impulse).as_flattened()
}

/// Upper edge of the pass band in Hz of the kernel with `width` output frames for `hertz`.
pub(crate) fn pass_band_edge(width: usize, hertz: u32) -> f64 {
    let transition = TRANSITION_WIDTH * f64::from(OUTPUT_SAMPLE_RATE) / width as f64;
    let rate = f64::from(hertz);
    (0.5 * (rate - transition)).max(MINIMUM_PASS_BAND * rate)
}

/// Designs the minimax low pass kernel with `width` output frames for the rate `hertz`.
fn low_rate_kernel(width: usize, hertz: u32) -> Kernel {
    let frames_per_second = f64::from(OUTPUT_SAMPLE_RATE);
    let steps = width as f64;
    let pass_band_edge = pass_band_edge(width, hertz) / frames_per_second;
    let stop_band_edge = f64::from(hertz) / frames_per_second - pass_band_edge;
    let fixed_terms = (pass_band_edge * steps - DESIGN_MARGIN).max(0.0) as usize;
    let last_term = (stop_band_edge * steps + DESIGN_MARGIN) as usize;
    let coefficients = design(&Specification {
        width,
        pass_band_edge,
        stop_bands: vec![(stop_band_edge, stop_band_edge + STOP_BAND_WIDTH / steps)],
        fixed_terms,
        designed_terms: last_term + 1 - fixed_terms,
        rounds: DESIGN_ROUNDS,
    });
    Kernel::new(width, coefficients)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        design::measure_bands,
        selection::{KernelSelection, LOWEST_SHARED_HERTZ},
    };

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
        Rate::new(62_500, 3),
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

    /// Highest measured frequency in cycles per output frame.
    const HIGHEST_FREQUENCY: f64 = 4.2;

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

    #[test]
    fn all_kernels_meet_the_band_limits() {
        const LOWEST_HERTZ: u32 = 1_000;
        for delay in Delay::ALL {
            let width = delay.taps();
            for hertz in (LOWEST_HERTZ..LOWEST_SHARED_HERTZ).step_by(RATE_STEP as usize) {
                let kernel = low_rate_kernel(width, hertz);
                let frames_per_second = f64::from(OUTPUT_SAMPLE_RATE);
                let edge = pass_band_edge(width, hertz) / frames_per_second;
                let stop_band_edge = f64::from(hertz) / frames_per_second - edge;
                let stop_bands = [(stop_band_edge, HIGHEST_FREQUENCY)];
                let (pass_band, stop_band) = measure_bands(&kernel, width, edge, &stop_bands);
                let pass_band = 20.0 * (1.0 + pass_band).log10();
                let stop_band = 20.0 * stop_band.log10();
                assert!(
                    pass_band < 0.17 && stop_band < image_limit(delay, hertz),
                    "{delay:?} {hertz} Hz: {pass_band} dB, {stop_band} dB"
                );
            }
        }
    }

    #[test]
    fn every_rate_has_a_finite_kernel() {
        for delay in Delay::ALL {
            for hertz in [100, 200, 500, 1_000, 3_000, 44_000] {
                let kernel = low_rate_kernel(delay.taps(), hertz);
                assert!((kernel.spectrum(0.0) - 1.0).abs() < 1e-9);
                let (impulse, _) = kernel.impulse_and_step([-3.3, 0.0, 0.7]);
                assert!(impulse.iter().all(|value| value.abs() < 1.0));
            }
        }
    }

    #[test]
    fn kernel_rate_is_a_multiple_of_the_step() {
        for (rate, hertz) in [
            (Rate::new(1, u32::MAX), 100),
            (Rate::from_hertz(8_000), 8_000),
            (Rate::from_hertz(8_099), 8_000),
            (Rate::new(102_400, 3), 34_100),
            (Rate::new(440_999, 10), 44_000),
        ] {
            assert_eq!(kernel_hertz(rate), hertz);
        }
    }

    #[test]
    fn second_request_of_a_selection_needs_no_lock() {
        const RATE: Rate = Rate::from_hertz(8_000);
        let mut selection = KernelSelection::new(Delay::_47);
        let impulse_table = selection.impulse_table(RATE);
        let _other_thread = TABLES.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(std::ptr::eq(selection.impulse_table(RATE), impulse_table));
    }

    #[test]
    fn table_is_created_once() {
        const UNIQUE_HERTZ: u32 = 7_100;
        let (created, creation) = find_or_create(Delay::_31, UNIQUE_HERTZ);
        assert!(creation.is_some());
        let (found, creation) = find_or_create(Delay::_31, UNIQUE_HERTZ);
        assert_eq!(creation, None);
        assert!(std::ptr::eq(created, found));
        let (other_delay, creation) = find_or_create(Delay::_15, UNIQUE_HERTZ);
        assert!(creation.is_some());
        assert_eq!(other_delay.len(), 257 * TAPS_FOR_DELAY_15);
    }

    #[test]
    fn message_names_the_created_kernel() {
        let creation = KernelCreation {
            delay: Delay::_47,
            hertz: 22_200,
            creation_time: Duration::from_micros(530),
        };
        assert_eq!(
            creation.to_string(),
            "created the low rate kernel for 22200 Hz with a pass band up to 9975 Hz and a delay of \
             47 frames in 530 us"
        );
    }
}
