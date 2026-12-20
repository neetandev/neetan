//! Bus cycle bridge between the pins of the clocked core and a `common::Bus`.
//!
//! The bridge performs the device access of a bus cycle in the first T3 clock. The wait cycles
//! that the access reports become clocks with READY low. The bridge also latches the yield and
//! reset requests that a device access raises.

use save_state::{StateValidationError, ValidateState};

use crate::BusStatus;

/// Address mask of the 20-bit memory address space.
const MEMORY_ADDRESS_MASK: u32 = 0xF_FFFF;

/// Data of the first interrupt acknowledge cycle of a pair. The data bus floats in that cycle.
const FLOATING_DATA: u16 = 0xFF;

/// Clocks from the T1 clock of a bus cycle to its first T3 clock.
const CLOCKS_TO_T3: u8 = 2;

save_state::runtime_state! {
    /// State of the bus cycle in progress and the requests latched from device accesses.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct BusBridge {
        /// Address of the bus cycle in progress, 16-bit for I/O.
        address: u32,
        /// Bus status of the bus cycle in progress.
        status: BusStatus,
        /// Width of the bus cycle in bytes.
        width: u8,
        /// A bus cycle started and READY has not completed it yet.
        cycle_active: bool,
        /// The device access of the bus cycle in progress is done.
        access_done: bool,
        /// Clocks since the T1 clock of the bus cycle, saturated at `CLOCKS_TO_T3`.
        clocks_since_start: u8,
        /// Clocks with READY low that the bus cycle still has to insert.
        wait_states: u32,
        /// Data the core drives for a write cycle.
        write_data: u16,
        /// Data of the last completed read, fetch or interrupt acknowledge cycle.
        read_data: u16,
        /// The last interrupt acknowledge cycle was the first of its pair.
        first_acknowledge_done: bool,
        /// A yield request waits for the next instruction boundary.
        yield_latched: bool,
        /// A reset request ends the run.
        reset_latched: bool,
        /// Bus cycle at which the last run returned with the CPU halted and the bus idle.
        halted_return_cycle: Option<u64>,
        /// The last run ended at a yield stop.
        yield_stop: bool,
    }
}

impl ValidateState for BusBridge {
    fn validate_state(&self, _context: &()) -> Result<(), StateValidationError> {
        if self.width != 1 && self.width != 2 {
            return Err(StateValidationError::new("bus cycle width is invalid"));
        }
        if self.clocks_since_start > CLOCKS_TO_T3 {
            return Err(StateValidationError::new(
                "bus cycle clock count is invalid",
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
    /// Creates a bridge without a bus cycle in progress and without latched requests.
    pub(crate) const fn new() -> Self {
        Self {
            address: 0,
            status: BusStatus::Passive,
            width: 1,
            cycle_active: false,
            access_done: false,
            clocks_since_start: 0,
            wait_states: 0,
            write_data: 0,
            read_data: 0,
            first_acknowledge_done: false,
            yield_latched: false,
            reset_latched: false,
            halted_return_cycle: None,
            yield_stop: false,
        }
    }

    /// Starts a bus cycle in its T1 clock. A data cycle ends an unfinished acknowledge pair. A
    /// prefetch may run between the two cycles of a pair.
    #[inline(always)]
    pub(crate) fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        if !matches!(
            status,
            BusStatus::InterruptAcknowledge | BusStatus::InstructionFetch
        ) {
            self.first_acknowledge_done = false;
        }
        self.address = address;
        self.status = status;
        self.width = width;
        self.cycle_active = true;
        self.access_done = false;
        self.clocks_since_start = 0;
        self.wait_states = 0;
    }

    /// Records the data the core drives for the write cycle in progress.
    #[inline(always)]
    pub(crate) fn drive_write_data(&mut self, value: u16) {
        self.write_data = value;
    }

    /// Counts one clock of the bus cycle in progress.
    #[inline(always)]
    pub(crate) fn tick(&mut self) {
        if self.cycle_active && self.clocks_since_start < CLOCKS_TO_T3 {
            self.clocks_since_start += 1;
        }
    }

    /// Returns the READY input of the current clock. The first call in T3 performs the device
    /// access. READY then stays low for the wait cycles the access reports.
    #[inline(always)]
    pub(crate) fn ready<B: common::Bus>(&mut self, bus: &mut B) -> bool {
        if !self.cycle_active || self.clocks_since_start < CLOCKS_TO_T3 {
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

    /// Returns the data of the last completed read, fetch or interrupt acknowledge cycle.
    #[inline(always)]
    pub(crate) const fn read_data(&self) -> u16 {
        self.read_data
    }

    /// Returns true when a yield request waits for the next instruction boundary.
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

    /// Records that a run ends at a yield stop.
    pub(crate) const fn set_yield_stop(&mut self) {
        self.yield_stop = true;
    }

    /// Returns and clears the record of a yield stop of the last run.
    pub(crate) const fn take_yield_stop(&mut self) -> bool {
        core::mem::replace(&mut self.yield_stop, false)
    }

    /// Drops the bus cycle in progress.
    pub(crate) const fn abandon_cycle(&mut self) {
        self.cycle_active = false;
        self.access_done = false;
        self.wait_states = 0;
    }

    /// Ends an unfinished interrupt acknowledge pair. The next acknowledge cycle is the first
    /// of a new pair.
    pub(crate) const fn end_acknowledge_pair(&mut self) {
        self.first_acknowledge_done = false;
    }

    /// Performs the device access of the bus cycle in progress, takes its wait cycles and
    /// latches the yield and reset requests.
    fn perform_access<B: common::Bus>(&mut self, bus: &mut B) {
        let memory_address = self.address & MEMORY_ADDRESS_MASK;
        let port = self.address as u16;
        let word = self.width == 2;
        match self.status {
            BusStatus::InstructionFetch => {
                self.read_data = if word {
                    bus.fetch_opcode_word(memory_address)
                } else {
                    u16::from(bus.fetch_opcode_byte(memory_address))
                };
            }
            BusStatus::MemoryRead => {
                self.read_data = if word {
                    bus.read_word(memory_address)
                } else {
                    u16::from(bus.read_byte(memory_address))
                };
            }
            BusStatus::MemoryWrite => {
                if word {
                    bus.write_word(memory_address, self.write_data);
                } else {
                    bus.write_byte(memory_address, self.write_data as u8);
                }
            }
            BusStatus::IoRead => {
                self.read_data = if word {
                    bus.io_read_word(port)
                } else {
                    u16::from(bus.io_read_byte(port))
                };
            }
            BusStatus::IoWrite => {
                if word {
                    bus.io_write_word(port, self.write_data);
                } else {
                    bus.io_write_byte(port, self.write_data as u8);
                }
            }
            BusStatus::InterruptAcknowledge => {
                self.read_data = if self.first_acknowledge_done {
                    u16::from(bus.acknowledge_irq())
                } else {
                    FLOATING_DATA
                };
                self.first_acknowledge_done = !self.first_acknowledge_done;
            }
            BusStatus::Halt | BusStatus::Passive => {
                self.read_data = FLOATING_DATA;
            }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Capacity of the call log of a `RecordingBus`. A test that exceeds it fails.
    const CALL_LOG_CAPACITY: usize = 4_096;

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
    }

    impl RecordingBus {
        /// Appends a call to the log. Fails the test when the log is full.
        fn record(&mut self, call: String) {
            assert!(
                self.calls.len() < CALL_LOG_CAPACITY,
                "more than {CALL_LOG_CAPACITY} bus calls"
            );
            self.calls.push(call);
        }
    }

    impl common::Bus for RecordingBus {
        fn read_byte(&mut self, address: u32) -> u8 {
            self.record(format!("read_byte {address:05X}"));
            address as u8
        }

        fn write_byte(&mut self, address: u32, value: u8) {
            self.record(format!("write_byte {address:05X} {value:02X}"));
        }

        fn read_word(&mut self, address: u32) -> u16 {
            self.record(format!("read_word {address:05X}"));
            0x1110
        }

        fn write_word(&mut self, address: u32, value: u16) {
            self.record(format!("write_word {address:05X} {value:04X}"));
        }

        fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
            self.record(format!("fetch_opcode_byte {address:05X}"));
            0x90
        }

        fn fetch_opcode_word(&mut self, address: u32) -> u16 {
            self.record(format!("fetch_opcode_word {address:05X}"));
            0x4321
        }

        fn io_read_byte(&mut self, port: u16) -> u8 {
            self.record(format!("io_read_byte {port:04X}"));
            0x5A
        }

        fn io_write_byte(&mut self, port: u16, value: u8) {
            self.record(format!("io_write_byte {port:04X} {value:02X}"));
        }

        fn io_read_word(&mut self, port: u16) -> u16 {
            self.record(format!("io_read_word {port:04X}"));
            0xA55A
        }

        fn io_write_word(&mut self, port: u16, value: u16) {
            self.record(format!("io_write_word {port:04X} {value:04X}"));
        }

        fn has_irq(&self) -> bool {
            true
        }

        fn acknowledge_irq(&mut self) -> u8 {
            self.record("acknowledge_irq".to_owned());
            self.vector
        }

        fn has_nmi(&self) -> bool {
            false
        }

        fn acknowledge_nmi(&mut self) {}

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

    /// Runs one bus cycle through T1, T2 and the READY clocks and returns the READY levels from
    /// the first T3 on.
    fn run_cycle(
        bridge: &mut BusBridge,
        bus: &mut RecordingBus,
        address: u32,
        status: BusStatus,
        width: u8,
        write_data: u16,
    ) -> Vec<bool> {
        bridge.start_access(address, status, width);
        assert!(bridge.ready(bus), "READY is high in T1");
        bridge.tick();
        bridge.drive_write_data(write_data);
        assert!(bridge.ready(bus), "READY is high in T2");
        bridge.tick();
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
        /// Bus status of the bus cycle.
        status: BusStatus,
        /// Width of the bus cycle in bytes.
        width: u8,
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
        width: u8,
        write_data: u16,
        calls: &'static [&'static str],
        read_data: u16,
    ) -> MappingCase {
        MappingCase {
            address,
            status,
            width,
            write_data,
            calls,
            read_data,
        }
    }

    #[test]
    fn every_status_maps_to_its_bus_calls() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        let cases = [
            case(
                0x1_2345,
                BusStatus::InstructionFetch,
                1,
                0,
                &["fetch_opcode_byte 12345"],
                0x90,
            ),
            case(
                0x1_2344,
                BusStatus::InstructionFetch,
                2,
                0,
                &["fetch_opcode_word 12344"],
                0x4321,
            ),
            case(
                0xF_FFFF,
                BusStatus::MemoryRead,
                1,
                0,
                &["read_byte FFFFF"],
                0xFF,
            ),
            case(
                0x0_0010,
                BusStatus::MemoryRead,
                2,
                0,
                &["read_word 00010"],
                0x1110,
            ),
            case(
                0x0_0021,
                BusStatus::MemoryWrite,
                1,
                0x00AB,
                &["write_byte 00021 AB"],
                0,
            ),
            case(
                0x0_0020,
                BusStatus::MemoryWrite,
                2,
                0xCDAB,
                &["write_word 00020 CDAB"],
                0,
            ),
            case(
                0x07F0,
                BusStatus::IoRead,
                1,
                0,
                &["io_read_byte 07F0"],
                0x5A,
            ),
            case(
                0x07F0,
                BusStatus::IoRead,
                2,
                0,
                &["io_read_word 07F0"],
                0xA55A,
            ),
            case(
                0x07F1,
                BusStatus::IoWrite,
                1,
                0x0012,
                &["io_write_byte 07F1 12"],
                0,
            ),
            case(
                0x07F0,
                BusStatus::IoWrite,
                2,
                0x3412,
                &["io_write_word 07F0 3412"],
                0,
            ),
        ];
        for case in cases {
            bus.calls.clear();
            let levels = run_cycle(
                &mut bridge,
                &mut bus,
                case.address,
                case.status,
                case.width,
                case.write_data,
            );
            let context = format!("{:?} width {}", case.status, case.width);
            assert_eq!(levels, [true], "{context} without waits");
            assert_eq!(bus.calls, case.calls, "{context}");
            if matches!(
                case.status,
                BusStatus::InstructionFetch | BusStatus::MemoryRead | BusStatus::IoRead
            ) {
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
                1,
                0,
            );
            assert_eq!(bridge.read_data(), FLOATING_DATA);
            run_cycle(
                &mut bridge,
                &mut bus,
                0,
                BusStatus::InterruptAcknowledge,
                1,
                0,
            );
            assert_eq!(bridge.read_data(), 0x0A);
        }
        assert_eq!(bus.calls, ["acknowledge_irq"; 3]);
    }

    #[test]
    fn an_ended_pair_restarts_the_acknowledge_pairing() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        run_cycle(
            &mut bridge,
            &mut bus,
            0,
            BusStatus::InterruptAcknowledge,
            1,
            0,
        );
        bridge.end_acknowledge_pair();
        run_cycle(
            &mut bridge,
            &mut bus,
            0,
            BusStatus::InterruptAcknowledge,
            1,
            0,
        );
        assert!(bus.calls.is_empty());
        assert_eq!(bridge.read_data(), FLOATING_DATA);
    }

    #[test]
    fn an_abandoned_cycle_skips_its_access() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        bridge.start_access(0x100, BusStatus::MemoryWrite, 1);
        bridge.tick();
        bridge.tick();
        bridge.abandon_cycle();
        assert!(bridge.ready(&mut bus));
        assert!(bus.calls.is_empty());
    }

    #[test]
    fn only_a_data_cycle_ends_an_unfinished_acknowledge_pair() {
        for (status, acknowledged) in [
            (BusStatus::InstructionFetch, true),
            (BusStatus::MemoryRead, false),
            (BusStatus::MemoryWrite, false),
        ] {
            let mut bridge = BusBridge::new();
            let mut bus = RecordingBus::default();
            let acknowledge = BusStatus::InterruptAcknowledge;
            run_cycle(&mut bridge, &mut bus, 0, acknowledge, 1, 0);
            run_cycle(&mut bridge, &mut bus, 0x100, status, 1, 0);
            bus.calls.clear();
            run_cycle(&mut bridge, &mut bus, 0, acknowledge, 1, 0);
            assert_eq!(!bus.calls.is_empty(), acknowledged, "{status:?}");
        }
    }

    #[test]
    fn wait_cycles_hold_ready_low() {
        let mut bridge = BusBridge::new();
        for (wait_cycles, expected_low) in [(0, 0), (1, 1), (3, 3), (-2, 0)] {
            let mut bus = RecordingBus {
                wait_cycles,
                ..RecordingBus::default()
            };
            let levels = run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, 1, 0);
            assert_eq!(levels.len(), expected_low + 1, "{wait_cycles} wait cycles");
            assert_eq!(
                bus.calls.len(),
                1,
                "one access for {wait_cycles} wait cycles"
            );
        }
    }

    #[test]
    fn yield_and_reset_requests_latch_until_cleared() {
        let mut bridge = BusBridge::new();
        let mut bus = RecordingBus::default();
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, 1, 0);
        assert!(!bridge.yield_latched() && !bridge.reset_latched());
        bus.yield_requests.set(1);
        bus.reset = true;
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::IoWrite, 1, 0);
        bus.reset = false;
        run_cycle(&mut bridge, &mut bus, 0x100, BusStatus::MemoryRead, 1, 0);
        assert!(bridge.yield_latched() && bridge.reset_latched());
        bridge.clear_latches();
        assert!(!bridge.yield_latched() && !bridge.reset_latched());
        bridge.latch_yield();
        assert!(bridge.yield_latched());
    }
}
