//! Selection of the kernel for a sample stream.
//!
//! A stream from 44100 Hz uses the shared kernel. A slower stream uses the low rate kernel for its rate
//! rounded down to a multiple of 100 Hz. Each selection keeps the low rate kernels of its requests.

use crate::{
    Delay, Rate,
    low_rate::{kernel_hertz, low_rate_table},
    table::shared_impulse_table,
};

/// Lowest rate in Hz of a stream with the shared kernel.
pub(crate) const LOWEST_SHARED_HERTZ: u32 = 44_100;

/// Kernels for the sample streams with one common delay.
pub(crate) struct KernelSelection {
    delay: Delay,
    low_rate_kernels: Vec<LowRateKernel>,
}

/// Low rate kernel of a selection.
struct LowRateKernel {
    /// Rate of the kernel in Hz.
    hertz: u32,
    /// All rows of the impulse table in one slice.
    impulse_table: &'static [f32],
}

impl KernelSelection {
    /// Creates a selection with the shared kernel.
    pub(crate) fn new(delay: Delay) -> Self {
        Self {
            delay,
            low_rate_kernels: Vec::new(),
        }
    }

    /// Impulse table for a stream of `rate`. The first request of a low rate kernel adds it.
    pub(crate) fn impulse_table(&mut self, rate: Rate) -> &'static [f32] {
        if uses_shared_kernel(rate) {
            return shared_impulse_table(self.delay);
        }
        let hertz = kernel_hertz(rate);
        let found = self
            .low_rate_kernels
            .iter()
            .find(|kernel| kernel.hertz == hertz);
        if let Some(kernel) = found {
            return kernel.impulse_table;
        }
        let impulse_table = low_rate_table(self.delay, hertz);
        self.low_rate_kernels.push(LowRateKernel {
            hertz,
            impulse_table,
        });
        impulse_table
    }
}

/// Whether a stream of `rate` uses the shared kernel.
pub(crate) fn uses_shared_kernel(rate: Rate) -> bool {
    rate.whole_hertz() >= LOWEST_SHARED_HERTZ
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_request_finds_the_kernel_of_the_selection() {
        const RATE: Rate = Rate::new(51_200, 3);
        let mut selection = KernelSelection::new(Delay::_47);
        let impulse_table = selection.impulse_table(RATE);
        let same_table = selection.impulse_table(Rate::from_hertz(17_000));
        assert!(std::ptr::eq(impulse_table, same_table));
        assert_eq!(selection.low_rate_kernels.len(), 1);

        let mut other_selection = KernelSelection::new(Delay::_47);
        assert!(std::ptr::eq(
            other_selection.impulse_table(RATE),
            impulse_table
        ));
    }

    #[test]
    fn rates_from_44100_hertz_use_the_shared_kernel() {
        let shared_table = shared_impulse_table(Delay::_15);
        let mut selection = KernelSelection::new(Delay::_15);
        for rate in [44_100, 62_500, u32::MAX].map(Rate::from_hertz) {
            assert!(std::ptr::eq(selection.impulse_table(rate), shared_table));
        }
        assert!(selection.low_rate_kernels.is_empty());
        let impulse_table = selection.impulse_table(Rate::new(440_999, 10));
        assert!(!std::ptr::eq(impulse_table, shared_table));
    }

    #[test]
    fn number_of_low_rate_kernels_is_bounded() {
        let mut hertz: Vec<u32> = (0..LOWEST_SHARED_HERTZ)
            .map(|hertz| kernel_hertz(Rate::new(2 * hertz + 1, 2)))
            .collect();
        hertz.dedup();
        assert_eq!(hertz.len(), 440);
        assert_eq!((hertz[0], hertz[439]), (100, 44_000));
    }
}
