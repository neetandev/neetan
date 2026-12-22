//! Exact positions of clock ticks on the output time axis.

use save_state::{StateValidationError, ValidateState};

use crate::OUTPUT_SAMPLE_RATE;

save_state::runtime_state! {
    /// Exact rate in Hz as a reduced fraction.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Rate {
        numerator: u32,
        denominator: u32,
    }
}

impl Rate {
    /// Creates the rate `numerator / denominator` in Hz.
    ///
    /// # Panics
    ///
    /// Panics if one part is 0.
    pub const fn new(numerator: u32, denominator: u32) -> Self {
        assert!(
            numerator != 0 && denominator != 0,
            "both parts of a rate must be greater than 0"
        );
        let divisor = greatest_common_divisor(numerator, denominator);
        Self {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        }
    }

    /// Creates a rate of whole Hz.
    ///
    /// # Panics
    ///
    /// Panics if `hertz` is 0.
    pub const fn from_hertz(hertz: u32) -> Self {
        Self::new(hertz, 1)
    }

    /// Rate in Hz.
    #[cfg(test)]
    pub(crate) fn hertz(self) -> f64 {
        f64::from(self.numerator) / f64::from(self.denominator)
    }

    /// Rate in whole Hz, rounded down.
    pub(crate) fn whole_hertz(self) -> u32 {
        self.numerator / self.denominator
    }
}

impl ValidateState for Rate {
    fn validate_state(&self, _context: &()) -> Result<(), StateValidationError> {
        if self.numerator == 0 || self.denominator == 0 {
            return Err(StateValidationError::new("rate has a part of 0"));
        }
        if greatest_common_divisor(self.numerator, self.denominator) != 1 {
            return Err(StateValidationError::new("rate is not a reduced fraction"));
        }
        Ok(())
    }
}

/// Greatest common divisor of two numbers.
const fn greatest_common_divisor(first: u32, second: u32) -> u32 {
    let (mut first, mut second) = (first, second);
    while second != 0 {
        (first, second) = (second, first % second);
    }
    first
}

/// Exact instant on the output time axis.
#[derive(Clone, Copy, Debug)]
pub struct OutputTime {
    frame: u64,
    /// Position inside of the frame in units of `1 / denominator`.
    remainder: u32,
    denominator: u32,
}

impl OutputTime {
    /// Creates the time at the start of `frame`.
    pub(crate) const fn from_frame(frame: u64) -> Self {
        Self {
            frame,
            remainder: 0,
            denominator: 1,
        }
    }

    /// Number of complete output frames before this time.
    pub const fn frame(self) -> u64 {
        self.frame
    }

    /// Signed distance from the start of `frame` in output frames.
    pub(crate) fn frames_since(self, frame: u64) -> f64 {
        let whole = self.frame.wrapping_sub(frame) as i64;
        whole as f64 + f64::from(self.remainder) / f64::from(self.denominator)
    }

    /// Position inside of the frame in units of the denominator.
    pub(crate) const fn remainder(self) -> u32 {
        self.remainder
    }
}

save_state::runtime_state! {
    /// Exact map from the integer ticks of a clock to output time.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Clock {
        rate: Rate,
        start_frame: u64,
        /// Position of tick 0 inside of its frame in units of `1 / rate.numerator`.
        start_remainder: u32,
    }
}

impl Clock {
    /// Creates a clock with tick 0 at the start of the output.
    pub const fn new(rate: Rate) -> Self {
        Self {
            rate,
            start_frame: 0,
            start_remainder: 0,
        }
    }

    /// Creates a clock with tick 0 at `start`.
    ///
    /// The time of tick 0 is rounded up to the grid of the clock. The grid divides an output frame
    /// into as many parts as the numerator of the reduced rate.
    pub fn starting_at(rate: Rate, start: OutputTime) -> Self {
        let remainder = scale_remainder_up(start, rate.numerator);
        let carry = remainder / u64::from(rate.numerator);
        Self {
            rate,
            start_frame: start.frame.saturating_add(carry),
            start_remainder: (remainder % u64::from(rate.numerator)) as u32,
        }
    }

    /// Creates the clock that follows a change of the rate from `old_rate` at `change`.
    ///
    /// Tick 0 is the next tick of the old clock at `next_tick`. The distance from `change` to this
    /// tick scales with the period. A tick at `change` or before it keeps its time.
    pub(crate) fn after_rate_change(
        rate: Rate,
        old_rate: Rate,
        next_tick: OutputTime,
        change: OutputTime,
    ) -> Self {
        let next_tick = Self::starting_at(old_rate, next_tick);
        let numerator = u128::from(rate.numerator);
        let old_numerator = u128::from(old_rate.numerator);
        let old_denominator = u128::from(old_rate.denominator);
        let change_denominator = u128::from(change.denominator);
        // All distances have the unit 1 / (old_numerator * change_denominator) frames.
        let end = u128::from(next_tick.start_remainder) * change_denominator;
        let start = u128::from(change.remainder) * old_numerator;
        let distance = next_tick
            .start_frame
            .checked_sub(change.frame)
            .and_then(|frames| {
                (u128::from(frames) * old_numerator)
                    .saturating_mul(change_denominator)
                    .saturating_add(end)
                    .checked_sub(start)
            });
        let Some(distance) = distance else {
            return Self::starting_at(rate, next_tick.time(0));
        };
        // The new distance in units of 1 / numerator frames is a fraction with this denominator.
        let units = change_denominator * old_denominator;
        let position = u128::from(change.remainder) * numerator * old_denominator;
        let remainder = distance
            .saturating_mul(u128::from(rate.denominator))
            .saturating_add(position)
            .div_ceil(units);
        let frames = u64::try_from(remainder / numerator).unwrap_or(u64::MAX);
        Self {
            rate,
            start_frame: change.frame.saturating_add(frames),
            start_remainder: (remainder % numerator) as u32,
        }
    }

    /// Rate of the ticks.
    pub const fn rate(&self) -> Rate {
        self.rate
    }

    /// Exact time of `tick`.
    pub fn time(&self, tick: u64) -> OutputTime {
        let numerator = u128::from(self.rate.numerator);
        let position =
            u128::from(self.start_remainder) + u128::from(tick) * u128::from(self.step());
        let frames = u64::try_from(position / numerator).unwrap_or(u64::MAX);
        OutputTime {
            frame: self.start_frame.saturating_add(frames),
            remainder: (position % numerator) as u32,
            denominator: self.rate.numerator,
        }
    }

    /// Number of ticks with a time before `time`.
    pub fn ticks_before(&self, time: OutputTime) -> u64 {
        let Some(frames) = time.frame.checked_sub(self.start_frame) else {
            return 0;
        };
        let end = u128::from(frames) * u128::from(self.rate.numerator)
            + u128::from(scale_remainder_up(time, self.rate.numerator));
        let distance = end.saturating_sub(u128::from(self.start_remainder));
        u64::try_from(distance.div_ceil(u128::from(self.step()))).unwrap_or(u64::MAX)
    }

    /// Number of ticks with a time before `time` or at `time`.
    pub fn ticks_until(&self, time: OutputTime) -> u64 {
        let Some(frames) = time.frame.checked_sub(self.start_frame) else {
            return 0;
        };
        let end = u128::from(frames) * u128::from(self.rate.numerator)
            + u128::from(scale_remainder_down(time, self.rate.numerator));
        let Some(distance) = end.checked_sub(u128::from(self.start_remainder)) else {
            return 0;
        };
        u64::try_from(distance / u128::from(self.step()) + 1).unwrap_or(u64::MAX)
    }

    /// Number of output frames that are complete at `end_tick` and not at `start_tick`.
    ///
    /// The counts of consecutive spans sum up to the count of the whole span.
    pub fn frames_between(&self, start_tick: u64, end_tick: u64) -> usize {
        let frames = self
            .time(end_tick)
            .frame
            .saturating_sub(self.time(start_tick).frame);
        usize::try_from(frames).unwrap_or(usize::MAX)
    }

    /// Distance of two ticks in units of `1 / rate.numerator` output frames.
    const fn step(&self) -> u64 {
        self.rate.denominator as u64 * OUTPUT_SAMPLE_RATE as u64
    }

    /// Distance of two ticks as whole frames and the rest in units of `1 / rate.numerator`.
    pub(crate) const fn split_step(&self) -> (u64, u32) {
        let numerator = self.rate.numerator as u64;
        (self.step() / numerator, (self.step() % numerator) as u32)
    }

    /// Distance of two ticks in output frames.
    pub(crate) fn period(&self) -> f64 {
        self.step() as f64 / f64::from(self.rate.numerator)
    }

    /// Number of position units in one output frame.
    pub(crate) const fn units_per_frame(&self) -> u32 {
        self.rate.numerator
    }
}

impl ValidateState for Clock {
    fn validate_state(&self, context: &()) -> Result<(), StateValidationError> {
        self.rate.validate_state(context)?;
        if self.start_remainder >= self.rate.numerator {
            return Err(StateValidationError::new(
                "clock start is outside of its frame",
            ));
        }
        Ok(())
    }
}

/// Position of `time` inside of its frame in units of `1 / units`, rounded up.
fn scale_remainder_up(time: OutputTime, units: u32) -> u64 {
    (u64::from(time.remainder) * u64::from(units)).div_ceil(u64::from(time.denominator))
}

/// Position of `time` inside of its frame in units of `1 / units`, rounded down.
fn scale_remainder_down(time: OutputTime, units: u32) -> u64 {
    u64::from(time.remainder) * u64::from(units) / u64::from(time.denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

    #[test]
    fn equal_rates_are_equal_after_the_reduction() {
        assert_eq!(Rate::new(44_100, 2), Rate::from_hertz(22_050));
        assert_eq!(Rate::new(3_993_600, 72), Rate::new(166_400, 3));
    }

    #[test]
    #[should_panic(expected = "both parts of a rate must be greater than 0")]
    fn rate_with_a_part_of_zero_panics() {
        let _ = Rate::new(1, 0);
    }

    #[test]
    fn clock_is_exact_after_a_thousand_days() {
        let seconds = 1_000 * SECONDS_PER_DAY;
        for (numerator, denominator) in [(3_579_545, 1), (166_400, 3), (21_477_270, 48)] {
            let clock = Clock::new(Rate::new(numerator, denominator));
            let tick = seconds * u64::from(numerator);
            let time = clock.time(tick);
            let frame = seconds * u64::from(denominator) * u64::from(OUTPUT_SAMPLE_RATE);
            assert_eq!((time.frame, time.remainder), (frame, 0));
            assert_eq!(clock.ticks_before(time), tick);
        }
    }

    #[test]
    fn frame_counts_of_uneven_spans_sum_up_over_an_hour() {
        for hertz in [1_798_000, 3_579_545, 7_987_200, 16_666_667, 66_000_000] {
            let clock = Clock::new(Rate::from_hertz(hertz));
            let mut tick = 0;
            let mut frames = 0;
            for step in 0..720_000 {
                let start_tick = tick;
                tick += u64::from(hertz / 200) + step % 7;
                frames += clock.frames_between(start_tick, tick) as u64;
            }
            let expected = u128::from(tick) * u128::from(OUTPUT_SAMPLE_RATE) / u128::from(hertz);
            assert_eq!(u128::from(frames), expected);
        }
    }

    #[test]
    fn empty_and_reversed_spans_have_no_frames() {
        let clock = Clock::new(Rate::from_hertz(1_000));
        assert_eq!(clock.frames_between(500, 500), 0);
        assert_eq!(clock.frames_between(500, 400), 0);
    }

    #[test]
    fn rate_change_scales_the_distance_to_the_next_tick() {
        const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(10_000_000));
        let rates =
            [640, 960, 1_280, 1_920, 2_560].map(|cycles| (cycles, Rate::new(10_000_000, cycles)));
        for (old_period, old_rate) in rates {
            for (period, rate) in rates {
                for distance in [0, 1, 7, 320, 639] {
                    let next_tick = CYCLE_CLOCK.time(1_000_000 + distance);
                    let change = CYCLE_CLOCK.time(1_000_000);
                    let clock = Clock::after_rate_change(rate, old_rate, next_tick, change);
                    let scaled = distance * u64::from(period);
                    let cycle = 1_000_000 + scaled.div_ceil(u64::from(old_period));
                    assert_eq!(CYCLE_CLOCK.ticks_before(clock.time(0)), cycle);
                    if scaled.is_multiple_of(u64::from(old_period)) {
                        assert_eq!(CYCLE_CLOCK.ticks_until(clock.time(0)), cycle + 1);
                    }
                    assert_eq!(clock.rate(), rate);
                }
                let late = CYCLE_CLOCK.time(999_000);
                let clock =
                    Clock::after_rate_change(rate, old_rate, late, CYCLE_CLOCK.time(1_000_000));
                assert_eq!(CYCLE_CLOCK.ticks_before(clock.time(0)), 999_000);
            }
        }
    }

    #[test]
    fn rate_change_after_many_years_does_not_overflow() {
        let cycles = Clock::new(Rate::from_hertz(u32::MAX));
        let rate = Rate::new(u32::MAX - 1, u32::MAX);
        let old_rate = Rate::new(u32::MAX - 2, u32::MAX - 3);
        let change = cycles.time(u64::MAX);
        let next_tick = Clock::starting_at(old_rate, change).time(1);
        let clock = Clock::after_rate_change(rate, old_rate, next_tick, change);
        assert!(clock.time(0).frame >= change.frame);
        let distant = OutputTime::from_frame(u64::MAX);
        let clock = Clock::after_rate_change(rate, old_rate, distant, cycles.time(1));
        assert!(clock.start_remainder < rate.numerator);
    }

    #[test]
    fn tick_count_is_the_inverse_of_the_time() {
        let cycles = Clock::new(Rate::from_hertz(7_987_200));
        let clock = Clock::starting_at(Rate::new(1_789_772, 8), cycles.time(12_345));
        for tick in (0..100_000).step_by(37) {
            let time = clock.time(tick);
            assert_eq!(clock.ticks_before(time), tick);
            assert_eq!(clock.ticks_until(time), tick + 1);
            let near = |remainder| OutputTime {
                frame: time.frame,
                remainder,
                denominator: time.denominator * 2,
            };
            let later = near(time.remainder * 2 + 1);
            assert_eq!(clock.ticks_before(later), tick + 1);
            assert_eq!(clock.ticks_until(later), tick + 1);
            if let Some(remainder) = (time.remainder * 2).checked_sub(1) {
                assert_eq!(clock.ticks_before(near(remainder)), tick);
                assert_eq!(clock.ticks_until(near(remainder)), tick);
            }
        }
    }

    #[test]
    fn started_clock_has_no_tick_before_its_start() {
        let cycles = Clock::new(Rate::from_hertz(33_333_333));
        for cycle in (0..1_000_000).step_by(991) {
            let start = cycles.time(cycle);
            let clock = Clock::starting_at(Rate::from_hertz(44_100), start);
            assert_eq!(clock.ticks_before(start), 0);
            assert!(clock.ticks_until(start) <= 1);
            assert_eq!(clock.ticks_until(clock.time(0)), 1);
            if cycle > 0 {
                assert_eq!(clock.ticks_until(cycles.time(cycle - 1)), 0);
            }
            let error = clock.time(0).frames_since(start.frame) - start.frames_since(start.frame);
            assert!((0.0..1.0 / 44_100.0 + 1e-12).contains(&error), "{error}");
        }
    }

    #[test]
    fn extreme_ticks_and_times_do_not_panic() {
        let slow = Clock::new(Rate::new(1, u32::MAX));
        let fast = Clock::new(Rate::new(u32::MAX, 1));
        let end = slow.time(u64::MAX);
        assert_eq!(end.frame, u64::MAX);
        assert_eq!(fast.ticks_before(end), u64::MAX);
        assert_eq!(fast.ticks_until(end), u64::MAX);
        let late = Clock::starting_at(Rate::from_hertz(1), end);
        assert_eq!(late.ticks_before(OutputTime::from_frame(0)), 0);
        assert_eq!(late.ticks_until(OutputTime::from_frame(0)), 0);
        assert_eq!(late.time(u64::MAX).frame, u64::MAX);
    }

    #[test]
    fn invalid_rate_and_clock_states_are_rejected() {
        let rate = Rate::from_hertz(48_000);
        assert!(rate.validate_state(&()).is_ok());
        for (numerator, denominator) in [(0, 1), (1, 0), (0, 0), (44_100, 2)] {
            let rate = Rate {
                numerator,
                denominator,
            };
            assert!(rate.validate_state(&()).is_err());
            assert!(Clock::new(rate).validate_state(&()).is_err());
        }
        let mut clock = Clock::new(rate);
        clock.start_remainder = 47_999;
        assert!(clock.validate_state(&()).is_ok());
        clock.start_remainder = 48_000;
        assert!(clock.validate_state(&()).is_err());
    }
}
