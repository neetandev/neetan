//! Selection of the kernel for a sample stream.
//!
//! A stream from 44100 Hz uses the shared kernel. A slower stream uses the low rate kernel for its rate
//! rounded down to a multiple of 100 Hz. The first use of every kernel is logged once for each selection.
//! The message is a warning if the use had to create the kernel, and information otherwise.

use std::{fmt, time::Duration};

use crate::{
    Delay, Rate,
    low_rate::{kernel_hertz, low_rate_table, pass_band_edge},
    table::shared_impulse_table,
};

/// Lowest rate in Hz of a stream with the shared kernel.
pub(crate) const LOWEST_SHARED_HERTZ: u32 = 44_100;

/// Kernels for the sample streams with one common delay.
pub(crate) struct KernelSelection {
    delay: Delay,
    shared_kernel_is_used: bool,
    low_rate_kernels: Vec<LowRateKernel>,
}

/// Low rate kernel of a selection.
struct LowRateKernel {
    /// Rate of the kernel in Hz.
    hertz: u32,
    /// All rows of the impulse table in one slice.
    impulse_table: &'static [f32],
    is_used: bool,
}

/// First use of a kernel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FirstUse {
    delay: Delay,
    /// Exact rate of the first stream with the kernel.
    rate: Rate,
    /// Creation time of a kernel that was created for this use.
    creation_time: Option<Duration>,
}

impl KernelSelection {
    /// Creates a selection with the shared kernel.
    pub(crate) fn new(delay: Delay) -> Self {
        Self {
            delay,
            shared_kernel_is_used: false,
            low_rate_kernels: Vec::new(),
        }
    }

    /// Prepares the kernel for streams of `rate`. The shared kernel needs no preparation.
    pub(crate) fn prepare(&mut self, rate: Rate) {
        if !uses_shared_kernel(rate) {
            self.find_or_add(kernel_hertz(rate));
        }
    }

    /// Impulse table for a stream of `rate`. The first use of a kernel is logged.
    pub(crate) fn impulse_table(&mut self, rate: Rate) -> &'static [f32] {
        let (impulse_table, first_use) = self.select(rate);
        if let Some(first_use) = first_use {
            first_use.log();
        }
        impulse_table
    }

    /// Selects the impulse table for a stream of `rate` and reports the first use of its kernel.
    fn select(&mut self, rate: Rate) -> (&'static [f32], Option<FirstUse>) {
        let mut first_use = FirstUse {
            delay: self.delay,
            rate,
            creation_time: None,
        };
        let (impulse_table, is_used) = if uses_shared_kernel(rate) {
            let impulse_table = shared_impulse_table(self.delay);
            (impulse_table, &mut self.shared_kernel_is_used)
        } else {
            let (kernel, creation_time) = self.find_or_add(kernel_hertz(rate));
            first_use.creation_time = creation_time;
            (kernel.impulse_table, &mut kernel.is_used)
        };
        let was_used = std::mem::replace(is_used, true);
        (impulse_table, (!was_used).then_some(first_use))
    }

    /// Finds the low rate kernel for `hertz` or adds it. A created kernel comes with its creation time.
    fn find_or_add(&mut self, hertz: u32) -> (&mut LowRateKernel, Option<Duration>) {
        let mut kernels = self.low_rate_kernels.iter();
        let mut creation_time = None;
        let position = kernels.position(|kernel| kernel.hertz == hertz);
        let index = position.unwrap_or_else(|| {
            let impulse_table;
            (impulse_table, creation_time) = low_rate_table(self.delay, hertz);
            self.low_rate_kernels.push(LowRateKernel {
                hertz,
                impulse_table,
                is_used: false,
            });
            self.low_rate_kernels.len() - 1
        });
        (&mut self.low_rate_kernels[index], creation_time)
    }
}

/// Whether a stream of `rate` uses the shared kernel.
pub(crate) fn uses_shared_kernel(rate: Rate) -> bool {
    rate.whole_hertz() >= LOWEST_SHARED_HERTZ
}

impl FirstUse {
    /// Writes the log message.
    fn log(&self) {
        if self.creation_time.is_some() {
            common::warn!("{self}");
        } else {
            common::info!("{self}");
        }
    }
}

impl fmt::Display for FirstUse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "stream of {:.3} Hz uses ", self.rate.hertz())?;
        if uses_shared_kernel(self.rate) {
            write!(formatter, "the shared kernel")?;
        } else {
            let hertz = kernel_hertz(self.rate);
            let edge = pass_band_edge(self.delay.taps(), hertz);
            write!(
                formatter,
                "the low rate kernel for {hertz} Hz with a pass band up to {edge:.0} Hz"
            )?;
        }
        write!(formatter, ", delay {} frames", self.delay.frames())?;
        if let Some(creation_time) = self.creation_time {
            let microseconds = creation_time.as_micros();
            write!(formatter, ", created at run time in {microseconds} us")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_kernel_is_reported_once_without_a_creation() {
        const RATE: Rate = Rate::new(51_200, 3);
        let mut selection = KernelSelection::new(Delay::_47);
        selection.prepare(RATE);
        let (impulse_table, first_use) = selection.select(RATE);
        let expected = FirstUse {
            delay: Delay::_47,
            rate: RATE,
            creation_time: None,
        };
        assert_eq!(first_use, Some(expected));
        selection.prepare(RATE);
        let (same_table, second_use) = selection.select(Rate::from_hertz(17_000));
        assert_eq!(second_use, None);
        assert!(std::ptr::eq(impulse_table, same_table));
    }

    #[test]
    fn missing_kernel_is_reported_once_with_its_creation() {
        const UNIQUE_RATE: Rate = Rate::from_hertz(7_300);
        let mut selection = KernelSelection::new(Delay::_31);
        let (impulse_table, first_use) = selection.select(UNIQUE_RATE);
        assert!(first_use.unwrap().creation_time.is_some());
        assert_eq!(selection.select(UNIQUE_RATE).1, None);

        let mut other_selection = KernelSelection::new(Delay::_31);
        let (same_table, first_use) = other_selection.select(UNIQUE_RATE);
        assert_eq!(first_use.unwrap().creation_time, None);
        assert!(std::ptr::eq(impulse_table, same_table));
    }

    #[test]
    fn rates_from_44100_hertz_use_the_shared_kernel() {
        let shared_table = shared_impulse_table(Delay::_15);
        let mut selection = KernelSelection::new(Delay::_15);
        let rates = [44_100, 62_500, u32::MAX].map(Rate::from_hertz);
        let first_uses = rates.map(|rate| {
            selection.prepare(rate);
            let (impulse_table, first_use) = selection.select(rate);
            assert!(std::ptr::eq(impulse_table, shared_table));
            first_use
        });
        let expected = FirstUse {
            delay: Delay::_15,
            rate: rates[0],
            creation_time: None,
        };
        assert_eq!(first_uses, [Some(expected), None, None]);
        assert!(selection.low_rate_kernels.is_empty());
        let (impulse_table, _) = selection.select(Rate::new(440_999, 10));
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

    #[test]
    fn message_names_the_complete_variant() {
        let low_rate = FirstUse {
            delay: Delay::_47,
            rate: Rate::new(1_000_000, 45),
            creation_time: Some(Duration::from_micros(530)),
        };
        assert_eq!(
            low_rate.to_string(),
            "stream of 22222.222 Hz uses the low rate kernel for 22200 Hz with a pass band up to \
             9975 Hz, delay 47 frames, created at run time in 530 us"
        );
        let shared = FirstUse {
            delay: Delay::_15,
            rate: Rate::new(166_400, 3),
            creation_time: None,
        };
        assert_eq!(
            shared.to_string(),
            "stream of 55466.667 Hz uses the shared kernel, delay 15 frames"
        );
    }
}
