//! Clock that counts the machine cycles of the controller.

use crate::floppy_drive::{
    MAX_STATE_TIME_OR_POSITION,
    disk_access::{clock_cycles_to_nanoseconds, nanoseconds_to_clock_cycle},
};

save_state::runtime_state! {
/// Clock of the machine cycles and the drive time of its cycles. The drive time
/// continues without a step when the clock changes its rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineClock {
    /// Rate of the clock in Hz.
    clock_hz: u32,
    /// Machine cycle of the last rate change.
    start_cycle: u64,
    /// Drive time of the last rate change in nanoseconds.
    start_nanoseconds: u64,
}}

impl MachineClock {
    /// Creates a clock whose cycle 0 is at drive time 0.
    pub(super) const fn new(clock_hz: u32) -> Self {
        Self {
            clock_hz,
            start_cycle: 0,
            start_nanoseconds: 0,
        }
    }

    /// Returns the rate in Hz.
    pub(super) const fn clock_hz(&self) -> u32 {
        self.clock_hz
    }

    /// Returns the drive time of a machine cycle.
    pub(super) const fn time_at(&self, cycle: u64) -> u64 {
        let cycles = cycle.saturating_sub(self.start_cycle);
        self.start_nanoseconds
            .saturating_add(clock_cycles_to_nanoseconds(cycles, self.clock_hz))
    }

    /// Returns the first machine cycle at or after a drive time. A time ahead of
    /// the last rate change gives the cycle of this change.
    pub(super) fn cycle_at(&self, time: u64) -> u64 {
        let nanoseconds = time.saturating_sub(self.start_nanoseconds);
        self.start_cycle
            .saturating_add(nanoseconds_to_clock_cycle(nanoseconds, self.clock_hz))
    }

    /// Changes the rate at machine cycle `now`.
    pub(super) const fn change_rate(&mut self, clock_hz: u32, now: u64) {
        self.start_nanoseconds = self.time_at(now);
        self.start_cycle = now;
        self.clock_hz = clock_hz;
    }

    /// Returns whether a restored clock is valid at machine cycle `now`.
    pub(super) const fn is_valid_at(&self, now: u64) -> bool {
        self.clock_hz != 0
            && self.start_cycle <= now
            && self.start_nanoseconds <= MAX_STATE_TIME_OR_POSITION
    }
}

#[cfg(test)]
mod tests {
    use super::MachineClock;

    #[test]
    fn a_time_keeps_its_distance_over_rate_changes() {
        let mut clock = MachineClock::new(2_000_000);
        assert_eq!(clock.cycle_at(5_000_000), 10_000);
        clock.change_rate(1_000_000, 4_000);
        assert_eq!(clock.time_at(4_000), 2_000_000);
        assert_eq!(clock.cycle_at(5_000_000), 7_000);
        clock.change_rate(2_000_000, 5_000);
        assert_eq!(clock.time_at(5_000), 3_000_000);
        assert_eq!(clock.cycle_at(5_000_000), 9_000);
        assert_eq!(clock.cycle_at(1_000_000), 5_000);
    }

    #[test]
    fn a_cycle_survives_the_conversion_to_drive_time() {
        for clock_hz in [1_095_000, 1_565_000, 1_798_000, 3_579_545, 66_666_667] {
            let mut clock = MachineClock::new(1_798_000);
            clock.change_rate(clock_hz, 12_345);
            for cycle in (12_345..5_000_000).step_by(9_973) {
                assert_eq!(clock.cycle_at(clock.time_at(cycle)), cycle);
            }
        }
    }
}
