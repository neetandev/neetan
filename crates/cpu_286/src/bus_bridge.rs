//! Bus cycle bridge between the pins of the clocked core and a `common::Bus`.
//!
//! The bridge performs the device access of a bus cycle in its first Tc clock, before the core
//! samples READY#. The wait cycles that the access reports become Tc clocks with READY#
//! inactive. The bridge pairs the interrupt acknowledge cycles, turns a pending NMI of the bus
//! into one edge of the NMI input and latches the yield and reset requests of a device access.

use save_state::{StateValidationError, ValidateState};

use crate::BusStatus;

/// Level of a data bus byte lane that no device drives.
const FLOATING_BYTE: u16 = 0xFF;

/// Highest address of a bus cycle: 24 address lines.
const ADDRESS_LIMIT: u32 = 0xFF_FFFF;

/// Level of the data bus in the first interrupt acknowledge cycle of a pair.
const FLOATING_WORD: u16 = 0xFFFF;

save_state::runtime_state! {
    /// State of the bus cycle in progress, the NMI input and the requests latched from device
    /// accesses. A run through the bridge holds HOLD, BUSY# and ERROR# inactive. A shutdown
    /// runs like a halt: its bus cycle makes no device access, and `halted()` returns true.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct BusBridge {
        /// 24-bit address of the bus cycle in progress, 16-bit for I/O.
        address: u32,
        /// Status of the bus cycle in progress.
        status: BusStatus,
        /// BHE output of the bus cycle in progress, true when active.
        bhe_active: bool,
        /// Data the core drives for a write cycle.
        write_data: u16,
        /// A bus cycle started and READY# has not ended it yet.
        cycle_active: bool,
        /// The bus cycle in progress passed its Ts clock.
        in_command: bool,
        /// The device access of the bus cycle in progress is done.
        access_done: bool,
        /// Clocks with READY# inactive that the bus cycle still inserts.
        wait_states: u32,
        /// Data of the last read, code fetch or interrupt acknowledge cycle.
        read_data: u16,
        /// The last interrupt acknowledge cycle was the first of its pair.
        first_acknowledge_done: bool,
        /// Level of the NMI input.
        nmi_line: bool,
        /// A yield request waits for the next instruction start.
        yield_latched: bool,
        /// A reset request ends the run.
        reset_latched: bool,
        /// Bus cycle at which the last run returned with the CPU halted and the bus idle.
        halted_return_cycle: Option<u64>,
    }
}

impl ValidateState for BusBridge {
    fn validate_state(&self, _context: &()) -> Result<(), StateValidationError> {
        if !self.cycle_active && self.wait_states != 0 {
            return Err(StateValidationError::new(
                "80286 bridge wait states without a bus cycle",
            ));
        }
        if self.access_done && !self.in_command {
            return Err(StateValidationError::new(
                "80286 bridge access before the command clock",
            ));
        }
        if self.address > ADDRESS_LIMIT {
            return Err(StateValidationError::new(
                "80286 bridge address beyond 24 bits",
            ));
        }
        Ok(())
    }
}

impl Default for BusBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl BusBridge {
    /// Creates a bridge without a bus cycle in progress, with NMI low and no latched requests.
    pub(crate) const fn new() -> Self {
        Self {
            address: 0,
            status: BusStatus::CodeRead,
            bhe_active: false,
            write_data: 0,
            cycle_active: false,
            in_command: false,
            access_done: false,
            wait_states: 0,
            read_data: FLOATING_WORD,
            first_acknowledge_done: false,
            nmi_line: false,
            yield_latched: false,
            reset_latched: false,
            halted_return_cycle: None,
        }
    }

    /// Starts a bus cycle in its Ts clock.
    #[inline(always)]
    pub(crate) fn start_cycle(&mut self, address: u32, status: BusStatus, bhe_active: bool) {
        self.address = address;
        self.status = status;
        self.bhe_active = bhe_active;
        self.cycle_active = true;
        self.in_command = false;
        self.access_done = false;
        self.wait_states = 0;
    }

    /// Records the data the core drives for the write cycle in progress.
    #[inline(always)]
    pub(crate) fn drive_write_data(&mut self, value: u16) {
        self.write_data = value;
    }

    /// Ends the clock: a bus cycle in its Ts clock enters its Tc clocks.
    #[inline(always)]
    pub(crate) fn tick(&mut self) {
        self.in_command |= self.cycle_active;
    }

    /// Returns the READY# input of the current clock, true when active. The first call in a Tc
    /// clock performs the device access. READY# then stays inactive for the wait cycles that
    /// the access reports.
    #[inline(always)]
    pub(crate) fn ready<B: common::Bus>(&mut self, bus: &mut B) -> bool {
        if !self.cycle_active || !self.in_command {
            return true;
        }
        if !self.access_done {
            self.perform_access(bus);
        }
        if self.wait_states != 0 {
            self.wait_states -= 1;
            return false;
        }
        self.cycle_active = false;
        true
    }

    /// Returns the data of the last read, code fetch or interrupt acknowledge cycle.
    #[inline(always)]
    pub(crate) const fn read_data(&self) -> u16 {
        self.read_data
    }

    /// Returns the NMI input of the current clock. A pending NMI of the bus raises the input for
    /// one clock when `accepts_edge` holds and the input is low, and the bridge acknowledges the
    /// NMI on the bus at that edge. The input falls in the next clock.
    #[inline(always)]
    pub(crate) fn nmi_active<B: common::Bus>(&mut self, bus: &mut B, accepts_edge: bool) -> bool {
        if self.nmi_line {
            self.nmi_line = false;
        } else if accepts_edge && bus.has_nmi() {
            bus.acknowledge_nmi();
            self.nmi_line = true;
        }
        self.nmi_line
    }

    /// Returns the level of the NMI input of the last clock.
    pub(crate) const fn nmi_line(&self) -> bool {
        self.nmi_line
    }

    /// Returns true when a yield request waits for the next instruction start.
    #[inline(always)]
    pub(crate) const fn yield_latched(&self) -> bool {
        self.yield_latched
    }

    /// Returns true when a reset request ends the run.
    #[inline(always)]
    pub(crate) const fn reset_latched(&self) -> bool {
        self.reset_latched
    }

    /// Latches a yield request.
    #[cfg(test)]
    pub(crate) const fn latch_yield(&mut self) {
        self.yield_latched = true;
    }

    /// Clears the yield and reset latches.
    pub(crate) const fn clear_latches(&mut self) {
        self.yield_latched = false;
        self.reset_latched = false;
    }

    /// Records the bus cycle at which a run returns with the CPU halted and the bus idle.
    pub(crate) const fn set_halted_return_cycle(&mut self, cycle: u64) {
        self.halted_return_cycle = Some(cycle);
    }

    /// Returns and clears the bus cycle at which the last run returned with the CPU halted and
    /// the bus idle.
    pub(crate) const fn take_halted_return_cycle(&mut self) -> Option<u64> {
        self.halted_return_cycle.take()
    }

    /// Performs the device access of the bus cycle in progress, takes its wait cycles and
    /// latches the yield and reset requests. A byte at an even address travels on D7-D0, a byte
    /// at an odd address on D15-D8. The second interrupt acknowledge cycle of a pair calls
    /// `acknowledge_irq` once, also when `has_irq` is false by then. The interrupt controller
    /// counts only the acknowledge cycles: a code fetch between the two cycles of a pair leaves
    /// the pair open.
    fn perform_access<B: common::Bus>(&mut self, bus: &mut B) {
        let address = self.address;
        let port = address as u16;
        let odd = address & 1 != 0;
        let word = !odd && self.bhe_active;
        let transfers = !odd || self.bhe_active;
        match self.status {
            BusStatus::CodeRead => {
                self.read_data = if word {
                    bus.fetch_opcode_word(address)
                } else {
                    Self::byte_on_lane(bus.fetch_opcode_byte(address), odd)
                };
            }
            BusStatus::MemoryRead => {
                self.read_data = if word {
                    bus.read_word(address)
                } else {
                    Self::byte_on_lane(bus.read_byte(address), odd)
                };
            }
            BusStatus::IoRead => {
                self.read_data = if word {
                    bus.io_read_word(port)
                } else {
                    Self::byte_on_lane(bus.io_read_byte(port), odd)
                };
            }
            BusStatus::MemoryWrite if transfers => {
                if word {
                    bus.write_word(address, self.write_data);
                } else {
                    bus.write_byte(address, self.lane_byte(odd));
                }
            }
            BusStatus::IoWrite if transfers => {
                if word {
                    bus.io_write_word(port, self.write_data);
                } else {
                    bus.io_write_byte(port, self.lane_byte(odd));
                }
            }
            BusStatus::InterruptAcknowledge => {
                self.read_data = if self.first_acknowledge_done {
                    (FLOATING_BYTE << 8) | u16::from(bus.acknowledge_irq())
                } else {
                    FLOATING_WORD
                };
                self.first_acknowledge_done = !self.first_acknowledge_done;
            }
            BusStatus::MemoryWrite | BusStatus::IoWrite | BusStatus::HaltOrShutdown => {}
        }
        self.access_done = true;
        self.wait_states = u32::try_from(bus.drain_wait_cycles().max(0)).unwrap_or(u32::MAX);
        if bus.reset_pending() {
            self.reset_latched = true;
        }
        if bus.cpu_should_yield() {
            self.yield_latched = true;
        }
    }

    /// Returns a byte on its data bus lane with the other lane floating.
    fn byte_on_lane(value: u8, odd: bool) -> u16 {
        if odd {
            (u16::from(value) << 8) | FLOATING_BYTE
        } else {
            (FLOATING_BYTE << 8) | u16::from(value)
        }
    }

    /// Returns the write data byte on the lane of the address.
    fn lane_byte(&self, odd: bool) -> u8 {
        if odd {
            (self.write_data >> 8) as u8
        } else {
            self.write_data as u8
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bus that records every call and reports a fixed number of wait cycles.
    #[derive(Default)]
    struct RecordingBus {
        /// Log of the bus calls.
        calls: Vec<String>,
        /// Wait cycles that the next drain returns.
        wait_cycles: i64,
        /// A reset request is pending.
        reset: bool,
        /// Number of yield requests still to report.
        yield_requests: core::cell::Cell<u32>,
        /// Vector of the interrupt acknowledge.
        vector: u8,
        /// An NMI is pending.
        nmi: bool,
    }

    impl common::Bus for RecordingBus {
        fn read_byte(&mut self, address: u32) -> u8 {
            self.calls.push(format!("read_byte {address:06X}"));
            address as u8
        }

        fn write_byte(&mut self, address: u32, value: u8) {
            self.calls
                .push(format!("write_byte {address:06X} {value:02X}"));
        }

        fn read_word(&mut self, address: u32) -> u16 {
            self.calls.push(format!("read_word {address:06X}"));
            0x1234
        }

        fn write_word(&mut self, address: u32, value: u16) {
            self.calls
                .push(format!("write_word {address:06X} {value:04X}"));
        }

        fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
            self.calls.push(format!("fetch_opcode_byte {address:06X}"));
            0x90
        }

        fn fetch_opcode_word(&mut self, address: u32) -> u16 {
            self.calls.push(format!("fetch_opcode_word {address:06X}"));
            0x4321
        }

        fn io_read_byte(&mut self, port: u16) -> u8 {
            self.calls.push(format!("io_read_byte {port:04X}"));
            0x5A
        }

        fn io_write_byte(&mut self, port: u16, value: u8) {
            self.calls
                .push(format!("io_write_byte {port:04X} {value:02X}"));
        }

        fn io_read_word(&mut self, port: u16) -> u16 {
            self.calls.push(format!("io_read_word {port:04X}"));
            0xA55A
        }

        fn io_write_word(&mut self, port: u16, value: u16) {
            self.calls
                .push(format!("io_write_word {port:04X} {value:04X}"));
        }

        fn has_irq(&self) -> bool {
            false
        }

        fn acknowledge_irq(&mut self) -> u8 {
            self.calls.push("acknowledge_irq".to_owned());
            self.vector
        }

        fn has_nmi(&self) -> bool {
            self.nmi
        }

        fn acknowledge_nmi(&mut self) {
            self.calls.push("acknowledge_nmi".to_owned());
            self.nmi = false;
        }

        fn current_cycle(&self) -> u64 {
            0
        }

        fn set_current_cycle(&mut self, _cycle: u64) {}

        fn drain_wait_cycles(&mut self) -> i64 {
            core::mem::take(&mut self.wait_cycles)
        }

        fn reset_pending(&self) -> bool {
            self.reset
        }

        fn cpu_should_yield(&self) -> bool {
            let requests = self.yield_requests.get();
            self.yield_requests.set(requests.saturating_sub(1));
            requests != 0
        }
    }

    /// Runs one bus cycle through Ts and its Tc clocks and returns the READY# levels of the Tc
    /// clocks.
    fn run_cycle(
        bridge: &mut BusBridge,
        bus: &mut RecordingBus,
        address: u32,
        status: BusStatus,
        bhe_active: bool,
        write_data: u16,
    ) -> Vec<bool> {
        bridge.start_cycle(address, status, bhe_active);
        assert!(bridge.ready(bus), "READY# is active in Ts");
        bridge.tick();
        bridge.drive_write_data(write_data);
        let mut levels = Vec::new();
        loop {
            let ready = bridge.ready(bus);
            levels.push(ready);
            bridge.tick();
            if ready {
                return levels;
            }
        }
    }

    /// One bus cycle and the bus calls it makes.
    struct MappingCase {
        /// Address of the bus cycle.
        address: u32,
        /// Status of the bus cycle.
        status: BusStatus,
        /// BHE output of the bus cycle.
        bhe_active: bool,
        /// Data of a write cycle.
        write_data: u16,
        /// Expected bus calls.
        calls: &'static [&'static str],
        /// Expected data of a read cycle.
        read_data: u16,
    }

    /// Returns a mapping case.
    const fn case(
        address: u32,
        status: BusStatus,
        bhe_active: bool,
        write_data: u16,
        calls: &'static [&'static str],
        read_data: u16,
    ) -> MappingCase {
        MappingCase {
            address,
            status,
            bhe_active,
            write_data,
            calls,
            read_data,
        }
    }

    #[test]
    fn every_status_and_lane_maps_to_its_bus_calls() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        let cases = [
            case(
                0xFF_FFF0,
                BusStatus::CodeRead,
                true,
                0,
                &["fetch_opcode_word FFFFF0"],
                0x4321,
            ),
            case(
                0x01_2345,
                BusStatus::CodeRead,
                true,
                0,
                &["fetch_opcode_byte 012345"],
                0x90FF,
            ),
            case(
                0x00_0010,
                BusStatus::MemoryRead,
                true,
                0,
                &["read_word 000010"],
                0x1234,
            ),
            case(
                0x00_0010,
                BusStatus::MemoryRead,
                false,
                0,
                &["read_byte 000010"],
                0xFF10,
            ),
            case(
                0x00_0011,
                BusStatus::MemoryRead,
                true,
                0,
                &["read_byte 000011"],
                0x11FF,
            ),
            case(
                0x00_0020,
                BusStatus::MemoryWrite,
                true,
                0xCDAB,
                &["write_word 000020 CDAB"],
                0,
            ),
            case(
                0x00_0020,
                BusStatus::MemoryWrite,
                false,
                0xCDAB,
                &["write_byte 000020 AB"],
                0,
            ),
            case(
                0x00_0021,
                BusStatus::MemoryWrite,
                true,
                0xCDAB,
                &["write_byte 000021 CD"],
                0,
            ),
            case(
                0x07F0,
                BusStatus::IoRead,
                true,
                0,
                &["io_read_word 07F0"],
                0xA55A,
            ),
            case(
                0x07F1,
                BusStatus::IoRead,
                true,
                0,
                &["io_read_byte 07F1"],
                0x5AFF,
            ),
            case(
                0x07F0,
                BusStatus::IoWrite,
                true,
                0x3412,
                &["io_write_word 07F0 3412"],
                0,
            ),
            case(
                0x07F0,
                BusStatus::IoWrite,
                false,
                0x3412,
                &["io_write_byte 07F0 12"],
                0,
            ),
            case(
                0x07F1,
                BusStatus::IoWrite,
                true,
                0x3412,
                &["io_write_byte 07F1 34"],
                0,
            ),
            case(0x0002, BusStatus::HaltOrShutdown, false, 0, &[], 0),
        ];
        for case in cases {
            bus.calls.clear();
            let levels = run_cycle(
                &mut bridge,
                &mut bus,
                case.address,
                case.status,
                case.bhe_active,
                case.write_data,
            );
            let context = format!(
                "{:?} {:06X} BHE {}",
                case.status, case.address, case.bhe_active
            );
            assert_eq!(levels, [true], "{context} without waits");
            assert_eq!(bus.calls, case.calls, "{context}");
            if case.status.is_read() {
                assert_eq!(bridge.read_data(), case.read_data, "{context}");
            }
        }
    }

    #[test]
    fn interrupt_acknowledge_pairs_call_the_bus_once() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus {
            vector: 0x0A,
            ..RecordingBus::default()
        };
        for _ in 0..3 {
            run_cycle(
                &mut bridge,
                &mut bus,
                0,
                BusStatus::InterruptAcknowledge,
                false,
                0,
            );
            assert_eq!(bridge.read_data(), FLOATING_WORD);
            run_cycle(
                &mut bridge,
                &mut bus,
                0,
                BusStatus::InterruptAcknowledge,
                false,
                0,
            );
            assert_eq!(bridge.read_data(), 0xFF0A);
        }
        assert_eq!(bus.calls, ["acknowledge_irq"; 3]);
    }

    #[test]
    fn a_code_fetch_between_the_cycles_keeps_the_acknowledge_pair() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus {
            vector: 0x14,
            ..RecordingBus::default()
        };
        run_cycle(
            &mut bridge,
            &mut bus,
            0,
            BusStatus::InterruptAcknowledge,
            false,
            0,
        );
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::CodeRead, true, 0);
        bus.calls.clear();
        run_cycle(
            &mut bridge,
            &mut bus,
            0,
            BusStatus::InterruptAcknowledge,
            false,
            0,
        );
        assert_eq!(bus.calls, ["acknowledge_irq"]);
        assert_eq!(bridge.read_data(), 0xFF14);
    }

    #[test]
    fn wait_cycles_hold_ready_inactive() {
        let mut bridge = BusBridge::new();
        for (wait_cycles, expected_inactive) in [(0, 0), (1, 1), (3, 3), (-2, 0)] {
            let mut bus = RecordingBus {
                wait_cycles,
                ..RecordingBus::default()
            };
            let levels = run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, true, 0);
            assert_eq!(
                levels.len(),
                expected_inactive + 1,
                "{wait_cycles} wait cycles"
            );
            assert_eq!(bus.calls.len(), 1, "one access for {wait_cycles} waits");
        }
    }

    #[test]
    fn a_pending_nmi_gives_one_edge_and_one_acknowledge() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus {
            nmi: true,
            ..RecordingBus::default()
        };
        assert!(!bridge.nmi_active(&mut bus, false));
        assert!(bus.calls.is_empty());
        let levels: Vec<bool> = (0..4).map(|_| bridge.nmi_active(&mut bus, true)).collect();
        assert_eq!(levels, [true, false, false, false]);
        assert_eq!(bus.calls, ["acknowledge_nmi"]);
        bus.nmi = true;
        let levels: Vec<bool> = (0..2).map(|_| bridge.nmi_active(&mut bus, true)).collect();
        assert_eq!(levels, [true, false]);
    }

    #[test]
    fn yield_and_reset_requests_latch_until_cleared() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, true, 0);
        assert!(!bridge.yield_latched() && !bridge.reset_latched());
        bus.yield_requests.set(1);
        bus.reset = true;
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::IoWrite, false, 0);
        bus.reset = false;
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, true, 0);
        assert!(bridge.yield_latched() && bridge.reset_latched());
        bridge.clear_latches();
        assert!(!bridge.yield_latched() && !bridge.reset_latched());
        bridge.latch_yield();
        assert!(bridge.yield_latched());
    }

    #[test]
    fn validation_rejects_inconsistent_cycle_states() {
        let bridge = BusBridge {
            wait_states: 2,
            ..BusBridge::new()
        };
        assert!(bridge.validate_state(&()).is_err());
        let bridge = BusBridge {
            access_done: true,
            ..BusBridge::new()
        };
        assert!(bridge.validate_state(&()).is_err());
        let bridge = BusBridge {
            address: 0x100_0000,
            ..BusBridge::new()
        };
        assert!(bridge.validate_state(&()).is_err());
        assert!(BusBridge::new().validate_state(&()).is_ok());
    }
}
