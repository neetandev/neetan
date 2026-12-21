//! Tables of kernel values between the output frames.

use std::sync::LazyLock;

use crate::{
    Delay, coefficients::kernel_for_delay, kernel::Kernel, stream_start::prepare_shift_weights,
};

/// Kernel length for a delay of 15 frames.
pub(crate) const TAPS_FOR_DELAY_15: usize = 32;
/// Kernel length for a delay of 31 frames.
pub(crate) const TAPS_FOR_DELAY_31: usize = 64;
/// Kernel length for a delay of 47 frames.
pub(crate) const TAPS_FOR_DELAY_47: usize = 96;

/// Number of table rows for one output frame. Values between two rows are interpolated.
pub(crate) const PHASES: usize = 256;
/// Number of rows with the row for the end of the frame.
const ROWS: usize = PHASES + 1;

/// Table of the shared kernel for a delay of 15 frames.
pub(crate) static TABLE_FOR_DELAY_15: LazyLock<KernelTable<TAPS_FOR_DELAY_15>> =
    LazyLock::new(|| KernelTable::new(&kernel_for_delay(Delay::_15)));
/// Table of the shared kernel for a delay of 31 frames.
pub(crate) static TABLE_FOR_DELAY_31: LazyLock<KernelTable<TAPS_FOR_DELAY_31>> =
    LazyLock::new(|| KernelTable::new(&kernel_for_delay(Delay::_31)));
/// Table of the shared kernel for a delay of 47 frames.
pub(crate) static TABLE_FOR_DELAY_47: LazyLock<KernelTable<TAPS_FOR_DELAY_47>> =
    LazyLock::new(|| KernelTable::new(&kernel_for_delay(Delay::_47)));

/// Kernel values for all output frames that one input time changes.
///
/// Row `p` belongs to an input time `p / PHASES` frames after the start of a frame.
pub(crate) struct KernelTable<const TAPS: usize> {
    /// Rows of the kernel.
    pub(crate) impulse: Box<[[f32; TAPS]]>,
    /// Rows of the kernel integral minus 1.
    pub(crate) step_residue: Box<[[f32; TAPS]]>,
}

impl<const TAPS: usize> KernelTable<TAPS> {
    /// Builds the table of a kernel with a length of `TAPS` output frames.
    ///
    /// The kernel is symmetric. Half of the rows give the values of all rows.
    pub(crate) fn new(kernel: &Kernel) -> Self {
        let mut impulse = vec![[0.0; TAPS]; ROWS];
        let mut step_residue = vec![[0.0; TAPS]; ROWS];
        for phase in 0..=PHASES / 2 {
            let input_time = (TAPS / 2 - 1) as f64 + phase as f64 / PHASES as f64;
            let times: [f64; TAPS] = std::array::from_fn(|tap| tap as f64 - input_time);
            let (values, integrals) = kernel.impulse_and_step(times);
            // The mirrored row holds the same times with the opposite sign.
            let mirrored_phase = PHASES - phase;
            for tap in 0..TAPS {
                let mirrored_tap = TAPS - 1 - tap;
                impulse[phase][tap] = values[tap] as f32;
                impulse[mirrored_phase][mirrored_tap] = values[tap] as f32;
                step_residue[phase][tap] = (integrals[tap] - 1.0) as f32;
                step_residue[mirrored_phase][mirrored_tap] = -integrals[tap] as f32;
            }
        }
        Self {
            impulse: impulse.into_boxed_slice(),
            step_residue: step_residue.into_boxed_slice(),
        }
    }
}

/// Builds the shared table for `delay` and the weights for the start of a stream if they do not exist.
pub(crate) fn prepare_table(delay: Delay) {
    prepare_shift_weights();
    match delay {
        Delay::_15 => {
            LazyLock::force(&TABLE_FOR_DELAY_15);
        }
        Delay::_31 => {
            LazyLock::force(&TABLE_FOR_DELAY_31);
        }
        Delay::_47 => {
            LazyLock::force(&TABLE_FOR_DELAY_47);
        }
    }
}

/// All rows of the impulse table of the shared kernel in one slice.
pub(crate) fn shared_impulse_table(delay: Delay) -> &'static [f32] {
    match delay {
        Delay::_15 => TABLE_FOR_DELAY_15.impulse.as_flattened(),
        Delay::_31 => TABLE_FOR_DELAY_31.impulse.as_flattened(),
        Delay::_47 => TABLE_FOR_DELAY_47.impulse.as_flattened(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_table_borders<const TAPS: usize>(table: &KernelTable<TAPS>) {
        assert_eq!(table.impulse.len(), ROWS);
        assert_eq!(table.step_residue.len(), ROWS);
        let (first, last) = (table.impulse[0], table.impulse[PHASES]);
        assert_eq!(first[..TAPS - 1], last[1..]);
        assert_eq!(last[0], 0.0);
        assert_eq!(table.step_residue[PHASES][0], -1.0);
        for row in table.impulse.iter() {
            let sum: f64 = row.iter().copied().map(f64::from).sum();
            assert!((sum - 1.0).abs() < 1e-5, "{sum}");
        }
    }

    #[test]
    fn rows_hold_the_kernel_values() {
        let kernel = kernel_for_delay(Delay::_31);
        for phase in [0, 1, 100, 128, 129, 200, PHASES] {
            let input_time = 31.0 + phase as f64 / PHASES as f64;
            for tap in 0..TAPS_FOR_DELAY_31 {
                let ([value], [integral]) = kernel.impulse_and_step([tap as f64 - input_time]);
                let table = &TABLE_FOR_DELAY_31;
                assert_eq!(table.impulse[phase][tap], value as f32);
                let residue = f64::from(table.step_residue[phase][tap]);
                assert!((residue - (integral - 1.0)).abs() < 1e-7);
            }
        }
    }

    #[test]
    fn neighboring_frames_share_their_border_row() {
        assert_table_borders(&TABLE_FOR_DELAY_15);
        assert_table_borders(&TABLE_FOR_DELAY_31);
        assert_table_borders(&TABLE_FOR_DELAY_47);
    }
}
