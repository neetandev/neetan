//! Run control of the `common::Cpu` interface: the host that connects the core pins to a
//! `common::Bus`, the clock loop of `run_for`, the halt handling and the yield stop.
//!
//! `run_for` clocks the core one CPU clock at a time. Before each clock the bus cycle counter
//! is set to the cycle of that clock. A device access happens in the first T3 clock of its bus
//! cycle, and the wait cycles it reports become clocks with READY low. A yield request that a
//! device access raises holds the next instruction start and ends the run at the next
//! instruction boundary.

use super::NecVx0;
use crate::{BusStatus, Host, TState, bus_bridge::BusBridge};

/// Clocks that a run may continue past its budget while a yield request waits for an
/// instruction boundary.
///
/// The longest instructions that end are ADD4S with CL = 0 and REPE CMPSW with CX = FFFFh on
/// the V20 with 1,441,820 and 1,441,804 clocks without wait states. The bound is 2^24 =
/// 16,777,216 clocks, more than eight times that. When the bound expires, the run returns at
/// that clock inside the instruction and drops the yield request: the caller sees a run that
/// ended without reaching an instruction boundary.
pub(super) const YIELD_OVERRUN_LIMIT: u64 = 1 << 24;

/// Number of real clocks that a halted fast forward runs at most. A halted core with an idle bus
/// settles within a few clocks. The bound ends the search for every state, and the clocks past
/// it only add to the clock counter.
const FAST_FORWARD_CLOCK_LIMIT: u64 = 1024;

/// Host that connects the pins of the core to a `common::Bus` through a bus bridge.
struct SystemBusHost<'a, B: common::Bus> {
    /// System bus of the machine.
    bus: &'a mut B,
    /// Bus cycle state and latched requests.
    bridge: &'a mut BusBridge,
}

impl<B: common::Bus> Host for SystemBusHost<'_, B> {
    #[inline(always)]
    fn tick(&mut self) {
        self.bridge.tick();
    }

    #[inline(always)]
    fn set_lock(&mut self, _locked: bool) {}

    #[inline(always)]
    fn set_passive_or_halt(&mut self, _passive: bool) {}

    #[inline(always)]
    fn interrupt_pending(&mut self) -> bool {
        self.bus.has_irq()
    }

    #[inline(always)]
    fn ready(&mut self) -> bool {
        self.bridge.ready(self.bus)
    }

    #[inline(always)]
    fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        self.bridge.start_access(address, status, width);
    }

    #[inline(always)]
    fn drive_write_data(&mut self, value: u16) {
        self.bridge.drive_write_data(value);
    }

    #[inline(always)]
    fn read(&mut self, _address: u32, _status: BusStatus, _width: u8) -> u16 {
        self.bridge.read_data()
    }

    #[inline(always)]
    fn write(&mut self, _address: u32, _value: u16, _status: BusStatus, _width: u8) {}

    #[inline(always)]
    fn acknowledge(&mut self) -> u16 {
        self.bridge.read_data()
    }

    #[inline(always)]
    fn hold_instruction_start(&mut self) -> bool {
        self.bridge.yield_latched()
    }
}

/// Host of the clocks of a halted CPU with an idle bus: READY high, INTR low, no hold.
struct IdleHost;

impl Host for IdleHost {
    fn tick(&mut self) {}

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        false
    }

    fn ready(&mut self) -> bool {
        true
    }

    fn start_access(&mut self, _address: u32, _status: BusStatus, _width: u8) {
        debug_assert!(false, "a halted CPU with an idle bus starts no bus cycle");
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self, _address: u32, _status: BusStatus, _width: u8) -> u16 {
        0xFFFF
    }

    fn write(&mut self, _address: u32, _value: u16, _status: BusStatus, _width: u8) {}

    fn acknowledge(&mut self) -> u16 {
        0xFFFF
    }
}

impl NecVx0 {
    /// Runs the CPU on `bus` for `cycles_to_run` clocks and returns the clocks run.
    ///
    /// The run ends early when the CPU halts without a pending wake up and when a device access
    /// requests a reset. A yield request ends the run at the next instruction boundary or halt,
    /// also past the budget up to `YIELD_OVERRUN_LIMIT` clocks. Time that passes on the bus
    /// between two runs counts as halted clocks when the first run ends with the CPU halted
    /// and no wake up pending. After a yield stop the CPU samples the interrupt inputs of the
    /// boundary again. The handler of the yield may change them together with the flags.
    pub(super) fn run_on_bus<B: common::Bus>(&mut self, cycles_to_run: u64, bus: &mut B) -> u64 {
        let start_cycle = bus.current_cycle();
        bus.drain_wait_cycles();
        let mut bridge = self.bus_bridge;
        if let Some(return_cycle) = bridge.take_halted_return_cycle()
            && start_cycle > return_cycle
            && self.halted_with_idle_bus()
        {
            self.fast_forward_halted(start_cycle - return_cycle);
        }
        if bridge.take_yield_stop() {
            self.resample_boundary(bus.has_irq(), bus.has_nmi());
        }
        let mut consumed = 0;
        loop {
            if self.halted_with_idle_bus() && !self.halt_wake_pending(bus) {
                break;
            }
            if consumed >= cycles_to_run
                && (!bridge.yield_latched() || consumed - cycles_to_run >= YIELD_OVERRUN_LIMIT)
            {
                break;
            }
            bus.set_current_cycle(start_cycle + consumed);
            if bus.has_nmi() {
                bus.acknowledge_nmi();
                self.set_nmi_line(true);
                self.set_nmi_line(false);
            }
            self.clock(&mut SystemBusHost {
                bus,
                bridge: &mut bridge,
            });
            consumed += 1;
            if bridge.reset_latched() {
                break;
            }
            if bridge.yield_latched() && self.instruction_boundary() {
                bridge.set_yield_stop();
                break;
            }
        }
        bridge.clear_latches();
        bus.set_current_cycle(start_cycle + consumed);
        if self.halted_with_idle_bus() && !self.halt_wake_pending(bus) {
            bridge.set_halted_return_cycle(start_cycle + consumed);
        }
        self.bus_bridge = bridge;
        consumed
    }

    /// Returns true when the CPU is halted with an idle bus, has announced the halt on the bus
    /// and can start neither a transfer nor a prefetch.
    const fn halted_with_idle_bus(&self) -> bool {
        self.halted
            && matches!(self.t_state, TState::TIdle)
            && matches!(self.halt_phase, TState::TIdle)
            && self.halt_bus_earliest.is_none()
            && !self.request_pending
            && self.prefetch_suspended
    }

    /// Returns true when an interrupt input or a latched request asks a halted CPU to wake up or
    /// a wake up is scheduled.
    /// A pending INTR counts also with interrupts disabled.
    fn halt_wake_pending<B: common::Bus>(&self, bus: &B) -> bool {
        self.halt_wake_clock.is_some()
            || self.nmi_pending
            || self.trap_pending
            || bus.has_nmi()
            || bus.has_irq()
    }

    /// Runs `clocks` clocks of a halted CPU with an idle bus, INTR low and no hold. Once a clock
    /// changes nothing but the clock counter, every further clock does the same and only adds
    /// to the counter. The core reads the clock counter only against a stored clock of an event,
    /// which an idle clock never records without a wake up. Every clock runs while a wake up is
    /// scheduled. A clock that leaves the halted state with an idle bus ends the fast forward.
    /// At most `FAST_FORWARD_CLOCK_LIMIT` clocks run, the rest only add to the counter.
    fn fast_forward_halted(&mut self, clocks: u64) {
        let mut remaining = clocks;
        for _ in 0..clocks.min(FAST_FORWARD_CLOCK_LIMIT) {
            let before = self.clone();
            self.clock(&mut IdleHost);
            remaining -= 1;
            if !self.halted_with_idle_bus() {
                return;
            }
            let mut settled = before;
            settled.clocks = self.clocks;
            if settled == *self && self.halt_wake_clock.is_none() {
                break;
            }
        }
        self.clocks = self.clocks.wrapping_add(remaining);
    }
}

#[cfg(test)]
mod tests {
    use common::Cpu as _;

    use super::{SystemBusHost, YIELD_OVERRUN_LIMIT};
    use crate::{
        TState,
        necvx0::{FlushWait, test_support::*},
    };

    /// Cycles of periodic maskable interrupts up to `total`.
    fn periodic_interrupts(first: u64, period: u64, total: u64) -> Vec<u64> {
        (first..total).step_by(period as usize).collect()
    }

    /// Adapter slicings of the differential runs.
    const SLICINGS: [u64; 3] = [1, 7, u64::MAX];

    /// Runs `core` on `bus` through the direct host and through every slicing like a machine
    /// loop and compares the runs. Returns the skipped halted slices and the acknowledges.
    fn compare_with_direct_path(
        core: &Core,
        bus: &TestBus,
        total: u64,
        context: &str,
    ) -> (u64, u64) {
        let mut direct = core.clone();
        let mut host = DirectHost::from_bus(bus);
        run_direct(&mut direct, &mut host, total);
        let mut halted_slices = 0;
        for slicing in SLICINGS {
            let mut cpu = core.clone();
            let mut sliced_bus = TestBus::with_memory(bus.memory.clone());
            sliced_bus.waits = bus.waits;
            sliced_bus.interrupts = bus.interrupts.clone();
            halted_slices += run_like_machine(&mut cpu, &mut sliced_bus, total, slicing);
            let context = format!("{context} slice {slicing}");
            assert_eq!(sliced_bus.cycle, total, "{context}");
            assert_same_runs(&cpu, &sliced_bus, &direct, &host, &context);
        }
        (
            halted_slices,
            host.interrupts.acknowledge_cycles.len() as u64,
        )
    }

    #[test]
    fn halting_program_matches_the_direct_host_path() {
        /// Clocks of each run.
        const CLOCKS: u64 = 200_000;
        let mut halted_slices = 0;
        let mut acknowledges = 0;
        for model in MODELS {
            for waits in 0..=2 {
                let (core, mut bus) = setup(model, &[0xFB, 0xF4, 0xEB, 0xFC]);
                bus.put(
                    usize::from(COUNTER_HANDLER_SEGMENT) << 4,
                    &[0xFF, 0x06, 0x00, 0x06, 0xCF],
                );
                bus.set_vector(IRQ_VECTOR, COUNTER_HANDLER_SEGMENT);
                bus.set_vector(2, COUNTER_HANDLER_SEGMENT);
                bus.waits = WaitTable {
                    memory: waits,
                    fetch: waits,
                    io: waits,
                };
                bus.interrupts.irq_cycles = periodic_interrupts(300, 997, CLOCKS);
                bus.interrupts.vector = IRQ_VECTOR;
                bus.interrupts.nmi_at = Some(CLOCKS / 2 + 13);
                let context = format!("{model:?} waits {waits}");
                let (halted, acknowledged) =
                    compare_with_direct_path(&core, &bus, CLOCKS, &context);
                halted_slices += halted;
                acknowledges += acknowledged;
            }
        }
        assert!(halted_slices > 3_000, "{halted_slices} halted slices");
        assert!(acknowledges > 1_000, "{acknowledges} acknowledges");
    }

    #[test]
    fn memory_and_io_program_matches_the_direct_host_path() {
        /// Clocks of each run.
        const CLOCKS: u64 = 6_000;
        let program = [
            0xFB, 0xB9, 0x20, 0x00, 0xA1, 0x00, 0x03, 0xA3, 0x02, 0x03, 0xE5, 0x31, 0xE7, 0x33,
            0xE2, 0xF4, 0xF4, 0xEB, 0xFD,
        ];
        for model in MODELS {
            for waits in 0..=2 {
                let (mut core, mut bus) = setup(model, &[]);
                bus.put((usize::from(CODE_SEGMENT) << 4) + 0x300, &program);
                core.set_ip(0x300);
                bus.put(0x300, &[0x34, 0x12]);
                bus.put(
                    usize::from(COUNTER_HANDLER_SEGMENT) << 4,
                    &[0xFF, 0x06, 0x00, 0x06, 0xCF],
                );
                bus.set_vector(IRQ_VECTOR, COUNTER_HANDLER_SEGMENT);
                bus.set_vector(2, COUNTER_HANDLER_SEGMENT);
                bus.waits = WaitTable {
                    memory: waits,
                    fetch: waits,
                    io: waits + 1,
                };
                bus.interrupts.irq_cycles = periodic_interrupts(400, 1_301, CLOCKS);
                bus.interrupts.vector = IRQ_VECTOR;
                bus.interrupts.nmi_at = Some(2_017);
                let context = format!("{model:?} waits {waits}");
                let (halted, acknowledged) =
                    compare_with_direct_path(&core, &bus, CLOCKS, &context);
                let mut direct = core.clone();
                let mut host = DirectHost::from_bus(&bus);
                run_direct(&mut direct, &mut host, CLOCKS);
                assert!(direct.halted(), "{context}: the program ends with HLT");
                assert_eq!(direct.cx(), 0, "{context}");
                assert_eq!(
                    u16::from_le_bytes([host.memory[0x302], host.memory[0x303]]),
                    0x1234,
                    "{context}"
                );
                assert!(halted > 0, "{context}: halted slices");
                assert!(acknowledged > 1, "{context}: acknowledges");
                assert_eq!(host.interrupts.nmi_acknowledges, 1, "{context}");
                for kind in [AccessKind::IoRead, AccessKind::IoWrite, AccessKind::Write] {
                    assert!(
                        host.accesses.iter().any(|access| access.kind == kind),
                        "{context}: no {kind:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn halted_time_between_runs_counts_as_halted_clocks() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0xF4, 0xEB, 0xFE]);
            let ran = cpu.run_for(1_000, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            bus.cycle += 5_000;
            assert_eq!(cpu.run_for(0, &mut bus), 0, "{model:?}");
            assert_eq!(cpu.cycle_count(), ran + 5_000, "{model:?}");
            bus.cycle += 77;
            bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.cycle_count(), bus.cycle, "{model:?}");
        }
    }

    #[test]
    fn programs_run_to_completion_on_every_model() {
        let program = [
            0xB8, 0x11, 0x11, 0xBB, 0x22, 0x22, 0x01, 0xD8, 0xA3, 0x00, 0x07, 0xF4,
        ];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.ax(), 0x3333, "{model:?}");
            assert_eq!(word_at(&bus, 0, MARKER as u16), 0x3333, "{model:?}");
            assert_eq!(cpu.ip(), program.len() as u16, "{model:?}");
            assert_eq!(cpu.cpu_type(), CPU_TYPE);
        }
    }

    #[test]
    fn run_for_returns_the_exact_budget() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xEB, 0xFE]);
            assert_eq!(cpu.run_for(0, &mut bus), 0);
            assert_eq!(cpu.run_for(1, &mut bus), 1);
            assert_eq!(cpu.run_for(37, &mut bus), 37);
            assert_eq!(cpu.run_for(1_000, &mut bus), 1_000);
            assert_eq!(bus.cycle, 1_038, "{model:?}");
        }
    }

    #[test]
    fn wait_cycles_insert_ready_low_clocks() {
        let program = [
            0xB8, 0x11, 0x11, 0xA3, 0x01, 0x03, 0xA1, 0x00, 0x03, 0xE5, 0x31, 0xF4,
        ];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            bus.waits = WaitTable {
                memory: 2,
                fetch: 1,
                io: 3,
            };
            let mut bridge = cpu.bus_bridge;
            let mut wait_clocks = 0;
            let mut total_waits = 0;
            for clock in 0..2_000 {
                bus.cycle = clock;
                let snapshot = cpu.clock_with_cycles(&mut SystemBusHost {
                    bus: &mut bus,
                    bridge: &mut bridge,
                });
                wait_clocks += u32::from(snapshot.t_state == TState::TWait);
                total_waits += bus
                    .accesses
                    .iter()
                    .filter(|access| access.cycle == clock)
                    .map(|access| bus.waits.of(access.kind, access.address))
                    .sum::<u32>();
            }
            assert!(cpu.halted(), "{model:?}");
            assert!(total_waits > 6, "{model:?}");
            assert_eq!(wait_clocks, total_waits, "{model:?}");
        }
    }

    #[test]
    fn leftover_wait_cycles_are_dropped() {
        let program = [0xB8, 0x11, 0x11, 0xA3, 0x00, 0x07, 0xF4];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            let expected = run_to_halt(&mut cpu, &mut bus);
            let (mut cpu, mut bus) = setup(model, &program);
            bus.pending_waits = 7;
            assert_eq!(run_to_halt(&mut cpu, &mut bus), expected, "{model:?}");
        }
    }

    #[test]
    fn interrupt_acknowledges_once_and_enters_the_handler() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0xEB, 0xFE]);
            bus.interrupts.raise(50, IRQ_VECTOR);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(bus.interrupts.acknowledge_cycles.len(), 1, "{model:?}");
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(cpu.ax(), 0x1234, "{model:?}");
            assert_eq!(cpu.sp(), STACK_POINTER - 6, "{model:?}");
            assert_eq!(word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6), 1);
            assert_eq!(
                word_at(&bus, STACK_SEGMENT, STACK_POINTER - 4),
                CODE_SEGMENT
            );
        }
    }

    #[test]
    fn sti_holds_off_the_interrupt_for_one_instruction() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0x40, 0x40, 0xF4]);
            bus.interrupts.raise(0, IRQ_VECTOR);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(bus.interrupts.acknowledge_cycles.len(), 1, "{model:?}");
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6), 2);
        }
    }

    #[test]
    fn nmi_enters_vector_two_with_interrupts_disabled() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xEB, 0xFE]);
            bus.interrupts.nmi_at = Some(30);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(bus.interrupts.nmi_acknowledges, 1, "{model:?}");
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(cpu.ax(), 0x1234, "{model:?}");
        }
    }

    #[test]
    fn fast_forward_ends_when_a_pending_nmi_wakes_the_cpu() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xF4]);
            cpu.run_for(1_000, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            cpu.bus_bridge.set_halted_return_cycle(0);
            cpu.nmi_pending = true;
            bus.cycle = 10_000_000_000;
            let before = cpu.cycle_count();
            cpu.run_for(10, &mut bus);
            assert!(cpu.cycle_count() - before < 100, "{model:?}");
            assert!(!cpu.halted(), "{model:?}");
        }
    }

    #[test]
    fn fast_forward_ends_with_an_unsettled_delay_counter() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xF4]);
            cpu.run_for(1_000, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            cpu.bus_bridge.set_halted_return_cycle(0);
            cpu.request_delay = u32::MAX;
            bus.cycle = 10_000_000_000;
            let before = cpu.cycle_count();
            cpu.run_for(10, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            assert!(cpu.cycle_count() - before >= 10_000_000_000, "{model:?}");
        }
    }

    #[test]
    fn halted_cpu_returns_early_and_wakes_on_an_interrupt() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0xF4, 0xEB, 0xFE]);
            assert!(cpu.run_for(5_000, &mut bus) < 5_000, "{model:?}");
            assert!(cpu.halted(), "{model:?}");
            assert_eq!(cpu.ip(), 2, "{model:?}");
            assert_eq!(cpu.run_for(100, &mut bus), 0, "{model:?}");
            bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(cpu.ax(), 0x1234, "{model:?}");
            assert_eq!(word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6), 2);
        }
    }

    #[test]
    fn trap_port_yield_stops_after_the_out_instruction() {
        let program = [0xBA, 0xF0, 0x07, 0xB0, 0x05, 0xEE, 0xA3, 0x00, 0x07, 0xF4];
        for model in MODELS {
            for slice in [1, 3, LONG_RUN] {
                let (mut cpu, mut bus) = setup(model, &program);
                bus.yield_port = Some(TRAP_PORT);
                run_until(&mut cpu, &mut bus, slice, |_, bus| bus.yields != 0);
                let context = format!("{model:?} slice {slice}");
                assert_nothing_started(&cpu, &context);
                assert_eq!(cpu.ip(), 6, "{context}");
                assert!(!cpu.bus_bridge.yield_latched(), "{context}");
                assert_eq!(cpu.al(), 5, "{context}");
                cpu.set_ax(0xBEEF);
                run_until(&mut cpu, &mut bus, slice, |cpu, _| cpu.halted());
                assert_eq!(word_at(&bus, 0, MARKER as u16), 0xBEEF, "{context}");
            }
        }
    }

    #[test]
    fn reset_request_stops_at_the_end_of_its_clock() {
        let program = [0xB0, 0x01, 0xE6, 0xF0, 0x40, 0x40, 0x40, 0x40, 0xF4];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            bus.reset_port = Some(RESET_PORT);
            let ran = cpu.run_for(LONG_RUN, &mut bus);
            let last = *bus.accesses.last().unwrap();
            assert_eq!(last.kind, AccessKind::IoWrite, "{model:?}");
            assert_eq!(last.cycle, ran - 1, "{model:?}");
            assert!(bus.reset, "{model:?}");
            assert!(!cpu.bus_bridge.reset_latched(), "{model:?}");
            assert!(!cpu.bus_bridge.yield_latched(), "{model:?}");
            assert!(!cpu.halted(), "{model:?}");
        }
    }

    #[test]
    fn prefix_chain_completes_before_a_yield_stop() {
        let program = [
            0xB9, 0x05, 0x00, 0xBF, 0x00, 0x08, 0xB0, 0xAA, 0x26, 0xF3, 0xAA, 0xA3, 0x00, 0x07,
            0xF4,
        ];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            run_until(&mut cpu, &mut bus, 1, |cpu, _| inside_prefix_chain(cpu));
            cpu.bus_bridge.latch_yield();
            cpu.run_for(LONG_RUN, &mut bus);
            assert_nothing_started(&cpu, &format!("{model:?}"));
            assert_eq!(cpu.ip(), 11, "{model:?}");
            assert_eq!(cpu.cx(), 0, "{model:?}");
            assert_eq!(
                &bus.memory[0x800..0x806],
                &[0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0]
            );
        }
    }

    #[test]
    fn repeat_interrupt_exit_is_held() {
        let program = [
            0xFB, 0xB9, 0x64, 0x00, 0xBF, 0x00, 0x08, 0xB0, 0xAA, 0xF3, 0xAA, 0xF4,
        ];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            run_until(&mut cpu, &mut bus, 1, |_, bus| bus.memory[0x800] == 0xAA);
            bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
            cpu.bus_bridge.latch_yield();
            cpu.run_for(LONG_RUN, &mut bus);
            assert_nothing_started(&cpu, &format!("{model:?}"));
            assert!(bus.interrupts.acknowledge_cycles.is_empty(), "{model:?}");
            assert_eq!(cpu.sp(), STACK_POINTER, "{model:?}");
            assert_eq!(cpu.ip(), 9, "{model:?}");
            assert!((1..100).contains(&cpu.cx()), "{model:?}");
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(bus.interrupts.acknowledge_cycles.len(), 1, "{model:?}");
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6), 9);
        }
    }

    #[test]
    fn trap_flag_interrupt_is_held() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0x40, 0x40, 0xF4]);
            common::Cpu::set_flags(&mut cpu, 0x0100);
            run_until(&mut cpu, &mut bus, 1, |cpu, _| instruction_in_progress(cpu));
            cpu.bus_bridge.latch_yield();
            cpu.run_for(LONG_RUN, &mut bus);
            assert_nothing_started(&cpu, &format!("{model:?}"));
            assert_eq!(cpu.ip(), 1, "{model:?}");
            assert_eq!(cpu.ax(), 1, "{model:?}");
            assert_eq!(cpu.sp(), STACK_POINTER, "{model:?}");
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
            assert_eq!(word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6), 1);
        }
    }

    #[test]
    fn overlapping_instruction_start_is_held() {
        let program = [0xF7, 0xE3, 0x40, 0x40, 0x40, 0xF4];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            let mut overlapped = false;
            let mut retired = 0;
            run_until(&mut cpu, &mut bus, 1, |cpu, _| {
                overlapped |= cpu.instruction_count() != retired && !cpu.instruction_boundary();
                retired = cpu.instruction_count();
                cpu.halted()
            });
            assert!(overlapped, "{model:?}: the program takes the overlap path");

            let (mut cpu, mut bus) = setup(model, &program);
            run_until(&mut cpu, &mut bus, 1, |cpu, _| instruction_in_progress(cpu));
            cpu.bus_bridge.latch_yield();
            cpu.run_for(LONG_RUN, &mut bus);
            assert_nothing_started(&cpu, &format!("{model:?}"));
            assert_eq!((cpu.ip(), cpu.ax(), cpu.dx()), (2, 0, 0), "{model:?}");
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.ax(), 3, "{model:?}");
        }
    }

    #[test]
    fn halted_cpu_stays_halted_while_held() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0xF4, 0xEB, 0xFE]);
            cpu.run_for(5_000, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
            cpu.bus_bridge.latch_yield();
            assert!(cpu.run_for(1_000, &mut bus) < 1_000, "{model:?}");
            assert!(cpu.halted(), "{model:?}");
            assert!(bus.interrupts.acknowledge_cycles.is_empty(), "{model:?}");
            assert_eq!((cpu.ip(), cpu.sp()), (2, STACK_POINTER), "{model:?}");
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(bus.interrupts.acknowledge_cycles.len(), 1, "{model:?}");
            assert_eq!(cpu.ax(), 0x1234, "{model:?}");
            assert_eq!(stack_top(&cpu, &bus), 2, "{model:?}");
        }
    }

    #[test]
    fn halted_cpu_with_interrupts_disabled_wakes_on_intr() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &[0xFB, 0xF4, 0x40, 0xEB, 0xFE]);
            cpu.run_for(5_000, &mut bus);
            assert!(cpu.halted(), "{model:?}");
            bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
            cpu.bus_bridge.latch_yield();
            assert!(cpu.run_for(1_000, &mut bus) < 1_000, "{model:?}");
            assert!(cpu.halted(), "{model:?}");
            common::Cpu::set_flags(&mut cpu, 0);
            assert_eq!(cpu.run_for(1_000, &mut bus), 1_000, "{model:?}");
            assert!(!cpu.halted(), "{model:?}");
            assert!(bus.interrupts.acknowledge_cycles.is_empty(), "{model:?}");
            assert_eq!((cpu.ax(), cpu.ip()), (1, 3), "{model:?}");
            assert_eq!(cpu.sp(), STACK_POINTER, "{model:?}");
        }
    }

    #[test]
    fn time_skip_after_a_held_halt_keeps_the_pending_wake() {
        for model in MODELS {
            for nmi in [false, true] {
                let (mut cpu, mut bus) = setup(model, &[0xFB, 0xF4, 0xEB, 0xFE]);
                cpu.run_for(5_000, &mut bus);
                assert!(cpu.halted(), "{model:?}");
                if nmi {
                    bus.interrupts.nmi_at = Some(bus.cycle);
                } else {
                    bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
                }
                cpu.bus_bridge.latch_yield();
                cpu.run_for(1_000, &mut bus);
                let context = format!("{model:?} nmi {nmi}");
                assert!(cpu.halted(), "{context}");
                bus.cycle += 5_000;
                run_to_halt(&mut cpu, &mut bus);
                assert_eq!(
                    bus.interrupts.nmi_acknowledges
                        + bus.interrupts.acknowledge_cycles.len() as u32,
                    1,
                    "{context}"
                );
                assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{context}");
                assert_eq!(cpu.ax(), 0x1234, "{context}");
                assert_eq!(stack_top(&cpu, &bus), 2, "{context}");
            }
        }
    }

    #[test]
    fn yield_stop_refreshes_the_interrupt_request() {
        let program = [0xFB, 0xBA, 0xF0, 0x07, 0x9A, 0x00, 0x00, 0x00, 0x50, 0xF4];
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            bus.yield_port = Some(TRAP_PORT);
            bus.irq_on_yield = Some(IRQ_VECTOR);
            cpu.run_for(LONG_RUN, &mut bus);
            assert_eq!(bus.yields, 1, "{model:?}");
            assert_eq!((cpu.cs(), cpu.ip()), (ROUTINE_SEGMENT, 1), "{model:?}");
            bus.interrupts.withdraw();
            run_to_halt(&mut cpu, &mut bus);
            assert!(
                bus.accesses
                    .iter()
                    .all(|access| access.kind != AccessKind::Acknowledge),
                "{model:?}: no acknowledge after the request is withdrawn"
            );
            assert_eq!((cpu.cs(), cpu.ip()), (CODE_SEGMENT, 10), "{model:?}");
        }
    }

    #[test]
    fn interrupt_at_every_clock_of_a_jump_chain_takes_its_vector() {
        // STI; 20 JMP NEAR to the next instruction; HLT
        let mut program = vec![0xFB];
        program.extend_from_slice(&[0xE9, 0x00, 0x00].repeat(20));
        program.push(0xF4);
        for model in MODELS {
            for waits in 0..=2 {
                for clock in 1..=100 {
                    let (mut cpu, mut bus) = setup(model, &program);
                    bus.set_vector(0xFF, SECOND_HANDLER_SEGMENT);
                    bus.waits.fetch = waits;
                    bus.interrupts.raise(clock, IRQ_VECTOR);
                    run_to_halt(&mut cpu, &mut bus);
                    let context = format!("{model:?} waits {waits} clock {clock}");
                    assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{context}");
                    assert_eq!(cpu.sp(), STACK_POINTER - 6, "{context}");
                }
            }
        }
    }

    #[test]
    fn interrupt_withdrawn_at_a_yield_stop_leaves_the_jump_target() {
        // JMP NEAR +3 and LOOP +3, each before 3 INC BX and HLT
        let jumps: [&[u8]; 2] = [&[0xE9, 0x03, 0x00], &[0xE2, 0x03]];
        for model in MODELS {
            let mut pending_flushes = 0;
            for jump in jumps {
                for (lead, waits) in (0..4).flat_map(|lead| (0..3).map(move |waits| (lead, waits)))
                {
                    let mut program = vec![0x90; lead];
                    program.extend_from_slice(jump);
                    program.extend_from_slice(&[0x43, 0x43, 0x43, 0xF4]);
                    for clock in 1..40 {
                        let (mut cpu, mut bus) = setup(model, &program);
                        bus.waits.fetch = waits;
                        cpu.set_flags(cpu.flags() | 0x0200);
                        cpu.set_cx(5);
                        let counter = cpu.bx();
                        bus.interrupts.raise(clock, IRQ_VECTOR);
                        cpu.run_for(clock, &mut bus);
                        if cpu.halted() {
                            continue;
                        }
                        cpu.bus_bridge.latch_yield();
                        cpu.run_for(LONG_RUN, &mut bus);
                        if !bus.interrupts.acknowledge_cycles.is_empty() {
                            continue;
                        }
                        pending_flushes += u32::from(cpu.flush_wait != FlushWait::None);
                        bus.interrupts.withdraw();
                        run_to_halt(&mut cpu, &mut bus);
                        let context = format!(
                            "{model:?} jump {jump:02X?} lead {lead} waits {waits} clock {clock}"
                        );
                        assert_eq!(cpu.bx(), counter, "{context}");
                        assert_eq!(usize::from(cpu.ip()), program.len(), "{context}");
                    }
                }
            }
            assert!(
                pending_flushes != 0,
                "{model:?}: a stop with a pending flush"
            );
        }
    }

    #[test]
    fn interrupt_flag_set_at_a_yield_stop_decides_the_pending_interrupt() {
        // MOV DX,TRAP_PORT; OUT DX,AL; INC BX; HLT
        let program = [0xBA, 0xF0, 0x07, 0xEE, 0x43, 0xF4];
        for model in MODELS {
            for enabled in [false, true] {
                let (mut cpu, mut bus) = setup(model, &program);
                bus.yield_port = Some(TRAP_PORT);
                bus.irq_on_yield = Some(IRQ_VECTOR);
                let before = cpu.flags() & !0x0200;
                cpu.set_flags(before | if enabled { 0 } else { 0x0200 });
                let counter = cpu.bx();
                cpu.run_for(LONG_RUN, &mut bus);
                assert_eq!(bus.yields, 1, "{model:?}");
                cpu.set_flags(before | if enabled { 0x0200 } else { 0 });
                cpu.run_for(40, &mut bus);
                let context = format!("{model:?} enabled {enabled}");
                let acknowledges = bus.interrupts.acknowledge_cycles.len();
                assert_eq!(acknowledges, usize::from(enabled), "{context}");
                let increments = cpu.bx().wrapping_sub(counter);
                assert_eq!(increments, u16::from(!enabled), "{context}");
            }
        }
    }

    #[test]
    fn yield_overrun_is_bounded() {
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, NEVER_ENDING_INSTRUCTION);
            bus.logging = false;
            set_test_input(&mut cpu, true);
            cpu.run_for(20, &mut bus);
            assert!(instruction_in_progress(&cpu), "{model:?}");
            cpu.bus_bridge.latch_yield();
            assert_eq!(
                cpu.run_for(10, &mut bus),
                10 + YIELD_OVERRUN_LIMIT,
                "{model:?}"
            );
            assert!(!cpu.bus_bridge.yield_latched(), "{model:?}");
            assert!(instruction_in_progress(&cpu), "{model:?}");
        }
    }

    #[test]
    fn overrun_bound_exceeds_the_longest_instruction() {
        for model in MODELS {
            for program in LONGEST_INSTRUCTIONS {
                let (mut cpu, mut bus) = setup(model, program);
                bus.logging = false;
                let clocks = cpu.run_for(YIELD_OVERRUN_LIMIT, &mut bus);
                assert!(cpu.halted(), "{model:?} {program:02X?}");
                assert!(
                    clocks * 8 < YIELD_OVERRUN_LIMIT,
                    "{model:?} {program:02X?}: {clocks}"
                );
            }
        }
    }
}
