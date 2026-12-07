//! Bus unit: the Ts and Tc states of a bus cycle, the wait states of READY#, the hold states of
//! HOLD and HLDA, the latch of the next bus cycle, the pipelined address, BHE, M/IO and COD/INTA
//! outputs and the LOCK output.

use crate::{BusStatus, TState};

/// Address bus level without a driven address.
pub(super) const IDLE_ADDRESS: u32 = 0xFF_FFFF;

/// Mask of the 24 address lines.
pub(super) const ADDRESS_MASK: u32 = 0xFF_FFFF;

/// Status pins of a clock without a bus cycle start: S1 and S0 high.
const PASSIVE_STATUS_LINES: u8 = 0b0011;

/// Mask of the COD/INTA and M/IO pins in the status nibble.
const CYCLE_KIND_LINES: u8 = 0b1100;

save_state::runtime_state_enum! {
    /// Requester of a bus cycle.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Requester {
        /// The prefetcher.
        Prefetcher = 0,
        /// The prefetcher before a fetch restart. The fetched bytes are dropped.
        DiscardedFetch = 1,
        /// The execution unit.
        ExecutionUnit = 2,
    }
}

save_state::runtime_state_enum! {
    /// Part of an execution unit transfer that a bus cycle carries.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum CyclePart {
        /// The whole transfer.
        Whole = 0,
        /// Low byte of a word at an odd address, on D15-D8.
        FirstHalf = 1,
        /// High byte of a word at an odd address, on D7-D0.
        SecondHalf = 2,
    }
}

save_state::runtime_state! {
    /// One bus cycle.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct BusCycle {
        /// 24-bit address.
        pub address: u32,
        /// Kind of the cycle.
        pub status: BusStatus,
        /// BHE output, true when active.
        pub bhe_active: bool,
        /// Data of a write cycle.
        pub write_data: u16,
        /// Unit that requested the cycle.
        pub requester: Requester,
        /// Part of the transfer.
        pub part: CyclePart,
        /// True when the LOCK output is active in Ts and Tc.
        pub locked: bool,
        /// True for a cycle of a locked sequence, its last cycle included. HOLD waits for it.
        pub sequence_member: bool,
        /// True for a transfer that failed the limit check. Its Ts drives the address and BHE but
        /// no status, and no Tc follows.
        pub aborted: bool,
        /// True for a write of read data (M_WR_FWD). The data is taken at the end of the Ts clock
        /// of the cycle.
        pub forwards_read: bool,
        /// True for a forwarded write requested while its read cycle had not completed.
        pub forwards_incomplete_read: bool,
    }
}

impl BusCycle {
    /// Returns the number of code bytes that the cycle writes into the code queue: the bytes on
    /// the active lanes of a prefetch that runs a Tc, else 0.
    pub fn prefetch_bytes(&self) -> usize {
        if self.requester != Requester::Prefetcher || self.aborted {
            return 0;
        }
        usize::from(self.address & 1 == 0) + usize::from(self.bhe_active)
    }

    /// Returns a cycle of a unit with the whole transfer, unlocked.
    pub fn new(address: u32, status: BusStatus, bhe_active: bool, requester: Requester) -> Self {
        Self {
            address,
            status,
            bhe_active,
            write_data: 0,
            requester,
            part: CyclePart::Whole,
            locked: false,
            sequence_member: false,
            aborted: false,
            forwards_read: false,
            forwards_incomplete_read: false,
        }
    }
}

save_state::runtime_state! {
    /// State of the bus unit.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct BusUnit {
        /// Bus state of the current clock.
        pub t_state: TState,
        /// Cycle in Ts or Tc in the current clock.
        pub cycle: Option<BusCycle>,
        /// Cycle that starts with Ts in the next clock.
        pub request: Option<BusCycle>,
        /// Level of the COD/INTA and M/IO pins, bits 3 and 2.
        cycle_kind_lines: u8,
        /// Level of the data bus.
        pub data: u16,
        /// True when the Tc of the current clock ends the cycle. READY# is sampled once a clock,
        /// [P849] col. 11, l. 1-10.
        cycle_ends: bool,
        /// True in the first Tc of a cycle.
        first_command: bool,
        /// HOLD level of the clock before the last sample.
        hold_previous: bool,
        /// HOLD level of the last sample.
        hold_current: bool,
        /// HLDA output.
        pub hold_acknowledge: bool,
    }
}

impl Default for BusUnit {
    /// Returns an idle bus unit.
    fn default() -> Self {
        Self {
            t_state: TState::Ti,
            cycle: None,
            request: None,
            cycle_kind_lines: CYCLE_KIND_LINES,
            data: 0xFFFF,
            cycle_ends: true,
            first_command: false,
            hold_previous: false,
            hold_current: false,
            hold_acknowledge: false,
        }
    }
}

/// Levels of the bus pins in one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BusPins {
    /// Address lines A23-A0.
    pub address: u32,
    /// COD/INTA, M/IO, S1 and S0 in bits 3 to 0.
    pub status: u8,
    /// BHE output, true when active.
    pub bhe_active: bool,
    /// ALE output of the bus controller.
    pub ale: bool,
    /// LOCK output, true when active.
    pub lock_active: bool,
    /// HLDA output.
    pub hold_acknowledge: bool,
}

impl BusUnit {
    /// Returns an idle bus unit with the pin levels of RESET: M/IO and COD/INTA low, [HRM87]
    /// Table 3-7 p.3-68.
    pub fn in_reset() -> Self {
        Self {
            cycle_kind_lines: 0,
            ..Self::default()
        }
    }

    /// Enters the bus state of a new clock: another Tc after a Tc that did not end, Tc after
    /// Ts, Th while the bus is released, Ts for a latched request, else Ti.
    ///
    /// The bus is released after an idle clock when the two last samples of HOLD are high and
    /// `hold_allowed` holds. This gives HLDA two clocks after HOLD on an idle bus and one Ti
    /// after a Tc, [P849] col. 13, l. 1-11, [HRM87] p.3-64. After HOLD falls, HLDA falls one
    /// clock later and the next Ts follows one clock after that.
    pub fn begin_clock(&mut self, hold_allowed: bool) {
        match (self.t_state, &self.cycle) {
            (TState::Tc, Some(_)) if !self.cycle_ends => self.first_command = false,
            (TState::Ts, Some(cycle)) if !cycle.aborted => {
                self.t_state = TState::Tc;
                self.first_command = true;
            }
            (TState::Th, _) if self.hold_acknowledge => {
                self.hold_acknowledge = self.hold_current;
            }
            (TState::Ts | TState::Tc | TState::Ti | TState::Th, _) => {
                let grant = self.visible_t_state() == TState::Ti
                    && self.request.is_none()
                    && self.hold_previous
                    && self.hold_current
                    && hold_allowed;
                if grant {
                    self.cycle = None;
                    self.t_state = TState::Th;
                    self.hold_acknowledge = true;
                    return;
                }
                self.cycle = self.request.take();
                self.t_state = if self.cycle.is_some() {
                    TState::Ts
                } else {
                    TState::Ti
                };
            }
        }
    }

    /// Returns true when the two last samples of HOLD are high.
    pub fn hold_sampled_twice(&self) -> bool {
        self.hold_previous && self.hold_current
    }

    /// Takes the HOLD level of the clock.
    pub fn sample_hold(&mut self, hold: bool) {
        self.hold_previous = self.hold_current;
        self.hold_current = hold;
    }

    /// Returns true when the HOLD sample of the clock blocks the latch of a new cycle.
    pub fn hold_requested(&self) -> bool {
        self.hold_current
    }

    /// Takes the READY# level of the clock. A Tc with READY# inactive repeats in the next clock.
    /// A halt or shutdown cycle ends without READY#, [HAR] p.36.
    pub fn sample_ready(&mut self, ready: bool) {
        self.cycle_ends = ready
            || self
                .cycle
                .as_ref()
                .is_some_and(|cycle| cycle.status == BusStatus::HaltOrShutdown);
    }

    /// Returns true in the Tc that ends the cycle and transfers its data.
    pub fn ending_transfer(&self) -> bool {
        self.t_state == TState::Tc && self.cycle_ends
    }

    /// Returns the data of a write cycle in its first Tc clock.
    pub fn write_data_in_first_command(&self) -> Option<u16> {
        match &self.cycle {
            Some(cycle) if self.first_command && self.t_state == TState::Tc => {
                cycle.status.is_write().then_some(cycle.write_data)
            }
            Some(_) | None => None,
        }
    }

    /// Returns true when a cycle requested now starts in the next clock.
    pub fn free_next_clock(&self) -> bool {
        !self.in_start_state() && self.request.is_none()
    }

    /// Returns the number of code bytes of a prefetch in its Ts or in a Tc that does not end
    /// the cycle. The transfer has not yet written them to the code queue.
    pub fn prefetch_bytes_in_flight(&self) -> usize {
        match &self.cycle {
            Some(cycle)
                if self.t_state == TState::Ts
                    || (self.t_state == TState::Tc && !self.cycle_ends) =>
            {
                cycle.prefetch_bytes()
            }
            Some(_) | None => 0,
        }
    }

    /// Returns true in the Ts of a cycle that runs a Tc.
    fn in_start_state(&self) -> bool {
        self.t_state == TState::Ts && self.cycle.as_ref().is_some_and(|cycle| !cycle.aborted)
    }

    /// Returns the bus state that the pins show. The Ts of an aborted cycle shows as Ti.
    pub fn visible_t_state(&self) -> TState {
        if self.t_state == TState::Ts && !self.in_start_state() {
            TState::Ti
        } else {
            self.t_state
        }
    }

    /// Marks the code fetches in the bus and in the latch of the next bus cycle as discarded.
    pub fn discard_fetches(&mut self) {
        for cycle in [&mut self.cycle, &mut self.request].into_iter().flatten() {
            if cycle.requester == Requester::Prefetcher {
                cycle.requester = Requester::DiscardedFetch;
            }
        }
    }

    /// Latches a cycle for a Ts in the next clock.
    pub fn latch(&mut self, cycle: BusCycle) {
        debug_assert!(self.free_next_clock());
        self.request = Some(cycle);
    }

    /// Updates the M/IO and COD/INTA levels. In the Ts of a cycle that runs, they take the kind
    /// of that cycle, else the kind of the latched request. They keep their levels while HLDA is
    /// high, in the Ts of an aborted cycle and without a latched request.
    pub fn update_cycle_kind_lines(&mut self) {
        if self.hold_acknowledge {
            return;
        }
        let cycle_kind = match (self.t_state, &self.cycle) {
            (TState::Ts, Some(cycle)) if cycle.aborted => return,
            (TState::Ts, Some(cycle)) => cycle.status,
            (TState::Ts | TState::Tc | TState::Ti | TState::Th, _) => match &self.request {
                Some(request) => request.status,
                None => return,
            },
        };
        self.cycle_kind_lines = cycle_kind.pins() & CYCLE_KIND_LINES;
    }

    /// Returns the pin levels of the current clock after `update_cycle_kind_lines`. The released
    /// bus shows the idle levels. The LOCK output of a locked cycle ends with its first Tc
    /// whatever the number of wait states, [HAR] p.30.
    pub fn pins(&self) -> BusPins {
        if self.hold_acknowledge {
            return BusPins {
                address: IDLE_ADDRESS,
                status: self.cycle_kind_lines | PASSIVE_STATUS_LINES,
                bhe_active: false,
                ale: false,
                lock_active: false,
                hold_acknowledge: true,
            };
        }
        if let (TState::Ts, Some(cycle)) = (self.t_state, self.cycle) {
            if cycle.aborted {
                return BusPins {
                    address: cycle.address,
                    status: self.cycle_kind_lines | PASSIVE_STATUS_LINES,
                    bhe_active: cycle.bhe_active,
                    ale: false,
                    lock_active: false,
                    hold_acknowledge: false,
                };
            }
            return BusPins {
                address: cycle.address,
                status: cycle.status.pins(),
                bhe_active: cycle.bhe_active,
                ale: true,
                lock_active: cycle.locked,
                hold_acknowledge: false,
            };
        }
        let address = self.request.map_or(IDLE_ADDRESS, |request| request.address);
        let in_transfer = self.t_state == TState::Tc;
        let bhe_active = in_transfer && self.cycle.is_some_and(|cycle| cycle.bhe_active);
        let lock_active =
            in_transfer && self.first_command && self.cycle.is_some_and(|cycle| cycle.locked);
        BusPins {
            address,
            status: self.cycle_kind_lines | PASSIVE_STATUS_LINES,
            bhe_active,
            ale: false,
            lock_active,
            hold_acknowledge: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fetch(address: u32) -> BusCycle {
        BusCycle::new(address, BusStatus::CodeRead, true, Requester::Prefetcher)
    }

    #[test]
    fn a_latched_request_runs_ts_then_tc() {
        let mut bus = BusUnit::default();
        bus.latch(fetch(0x1000));
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Ts);
        assert!(!bus.free_next_clock());
        let pins = bus.pins();
        assert_eq!(pins.status, 0xD);
        assert!(pins.ale);
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Tc);
        assert!(bus.free_next_clock());
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Ti);
    }

    #[test]
    fn an_aborted_cycle_shows_ti_and_frees_the_bus() {
        let mut bus = BusUnit::default();
        bus.latch(BusCycle {
            aborted: true,
            bhe_active: true,
            ..BusCycle::new(
                0x1FFFF,
                BusStatus::MemoryRead,
                true,
                Requester::ExecutionUnit,
            )
        });
        bus.begin_clock(true);
        assert_eq!(bus.visible_t_state(), TState::Ti);
        assert!(bus.free_next_clock());
        let pins = bus.pins();
        assert_eq!(pins.address, 0x1FFFF);
        assert!(pins.bhe_active);
        assert!(!pins.ale);
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Ti);
    }

    #[test]
    fn a_tc_without_ready_repeats_and_keeps_the_next_request() {
        let mut bus = BusUnit::default();
        bus.latch(fetch(0x1000));
        bus.begin_clock(true);
        bus.begin_clock(true);
        bus.sample_ready(false);
        assert_eq!(bus.t_state, TState::Tc);
        assert!(!bus.ending_transfer());
        bus.latch(fetch(0x1002));
        bus.begin_clock(true);
        bus.sample_ready(true);
        assert!(bus.ending_transfer());
        assert_eq!(bus.cycle.map(|cycle| cycle.address), Some(0x1000));
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Ts);
        assert_eq!(bus.cycle.map(|cycle| cycle.address), Some(0x1002));
    }

    #[test]
    fn hold_releases_an_idle_bus_after_two_samples() {
        let mut bus = BusUnit::default();
        for expected in [TState::Ti, TState::Ti, TState::Th, TState::Th] {
            bus.begin_clock(true);
            bus.sample_hold(true);
            assert_eq!(bus.t_state, expected);
        }
        assert!(bus.pins().hold_acknowledge);
        bus.begin_clock(true);
        bus.sample_hold(false);
        assert!(bus.hold_acknowledge);
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Th);
        assert!(!bus.hold_acknowledge);
        bus.latch(fetch(0x1000));
        bus.begin_clock(true);
        assert_eq!(bus.t_state, TState::Ts);
    }

    #[test]
    fn cycle_kind_lines_switch_with_the_request() {
        let mut bus = BusUnit::default();
        bus.latch(BusCycle {
            status: BusStatus::HaltOrShutdown,
            ..fetch(2)
        });
        bus.update_cycle_kind_lines();
        let pins = bus.pins();
        assert_eq!(pins.address, 2);
        assert_eq!(pins.status, 0x7);
        bus.begin_clock(true);
        bus.update_cycle_kind_lines();
        assert_eq!(bus.pins().status, 0x4);
        bus.begin_clock(true);
        bus.update_cycle_kind_lines();
        let pins = bus.pins();
        assert_eq!(pins.status, 0x7);
        assert_eq!(pins.address, IDLE_ADDRESS);
    }
}
