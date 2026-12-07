//! Run control of the `common::Cpu` interface: the host that connects the core pins to a
//! `common::Bus`, the clock loop of `run_for`, the halt handling, the yield stop and the reset
//! without a bus.
//!
//! `run_for` clocks the core one processor clock at a time. Before each clock the bus cycle
//! counter is set to the cycle of that clock. A device access happens in the first Tc clock of
//! its bus cycle, and the wait cycles it reports become clocks with READY# inactive. A yield
//! request that a device access raises holds the next instruction start and ends the run when
//! the execution unit waits at that hold and no execution unit cycle waits for its device
//! access. An I/O write of the execution unit to a port whose write raises a yield holds the
//! next instruction start from its request until its device access. The RESET pin stays low on
//! the bus. A reset request of a device access ends the run instead, and the caller then resets
//! the core with `reset` or `warm_reset`.

use super::{
    Intel286,
    bus_unit::{BusCycle, Requester},
    microsequencer::NEXT_INSTRUCTION,
};
use crate::{BusStatus, Host, TState, bus_bridge::BusBridge};

/// Clocks that a run may continue past its budget while a yield request waits for an
/// instruction start.
///
/// The longest instruction is a repeated string instruction with CX = FFFFh, about 2^18
/// clocks without wait states. The bound is 2^24 = 16,777,216 clocks. When the bound expires,
/// the run returns at that clock inside the instruction and drops the yield request.
pub(super) const YIELD_OVERRUN_LIMIT: u64 = 1 << 24;

/// Number of real clocks that a halted fast forward runs at most. A halted core with an idle
/// bus settles within a few clocks. The clocks past the bound only add to the clock counter.
const FAST_FORWARD_CLOCK_LIMIT: u64 = 1024;

/// Clocks of the RESET pulse of `reset`, the minimum of [HRM87] p.3-67.
const RESET_PULSE_CLOCKS: u32 = 16;

/// Clocks after the RESET pulse within which the reset routine latches its first code fetch.
const RESET_ROUTINE_CLOCK_LIMIT: u32 = 64;

/// Returns the ports of the bytes that an I/O write cycle transfers: the even port on D7-D0
/// and, with BHE active, the odd port on D15-D8.
fn written_ports(cycle: BusCycle) -> [Option<u16>; 2] {
    let port = cycle.address as u16;
    if port & 1 == 0 {
        [Some(port), cycle.bhe_active.then(|| port.wrapping_add(1))]
    } else {
        [cycle.bhe_active.then_some(port), None]
    }
}

/// Returns true when a cycle of the execution unit waits for its device access. An aborted
/// cycle has no access.
#[inline(always)]
fn waits_for_access(cycle: &BusCycle) -> bool {
    cycle.requester == Requester::ExecutionUnit && !cycle.aborted
}

/// Returns true when a cycle is an I/O write that waits for its device access and the host
/// reports a yield for the write of one of its ports.
#[inline(always)]
fn write_raises_yield<H: Host>(cycle: Option<&BusCycle>, host: &mut H) -> bool {
    match cycle {
        Some(cycle) if cycle.status == BusStatus::IoWrite && waits_for_access(cycle) => {
            written_ports(*cycle)
                .into_iter()
                .flatten()
                .any(|port| host.io_write_raises_yield(port))
        }
        Some(_) | None => false,
    }
}

/// Host that connects the pins of the core to a `common::Bus` through a bus bridge.
struct SystemBusHost<'a, B: common::Bus> {
    /// System bus of the machine.
    bus: &'a mut B,
    /// Bus cycle state and latched requests.
    bridge: &'a mut BusBridge,
    /// The NMI edge detector of the core takes a new edge in this clock.
    nmi_edge_accepted: bool,
}

impl<B: common::Bus> Host for SystemBusHost<'_, B> {
    #[inline(always)]
    fn reset_active(&mut self) -> bool {
        false
    }

    #[inline(always)]
    fn start_cycle(&mut self, address: u32, status: BusStatus, bhe_active: bool) {
        self.bridge.start_cycle(address, status, bhe_active);
    }

    #[inline(always)]
    fn drive_write_data(&mut self, value: u16) {
        self.bridge.drive_write_data(value);
    }

    #[inline(always)]
    fn read(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) -> u16 {
        self.bridge.read_data()
    }

    #[inline(always)]
    fn ready_active(&mut self) -> bool {
        self.bridge.ready(self.bus)
    }

    #[inline(always)]
    fn write(&mut self, _address: u32, _value: u16, _status: BusStatus, _bhe_active: bool) {}

    #[inline(always)]
    fn busy_active(&mut self) -> bool {
        false
    }

    #[inline(always)]
    fn error_active(&mut self) -> bool {
        false
    }

    #[inline(always)]
    fn interrupt_request(&mut self) -> bool {
        self.bus.has_irq()
    }

    #[inline(always)]
    fn nmi_active(&mut self) -> bool {
        self.bridge.nmi_active(self.bus, self.nmi_edge_accepted)
    }

    #[inline(always)]
    fn hold_request(&mut self) -> bool {
        false
    }

    #[inline(always)]
    fn hold_instruction_start(&mut self) -> bool {
        self.bridge.yield_latched()
    }

    #[inline(always)]
    fn io_write_raises_yield(&mut self, port: u16) -> bool {
        self.bus.io_write_raises_yield(port)
    }

    #[inline(always)]
    fn tick(&mut self) {
        self.bridge.tick();
    }
}

/// Host of the clocks of a halted CPU with an idle bus: READY# active, every other input
/// inactive.
struct IdleHost;

impl Host for IdleHost {
    fn reset_active(&mut self) -> bool {
        false
    }

    fn start_cycle(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) {
        debug_assert!(false, "a halted CPU with an idle bus starts no bus cycle");
    }

    fn read(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) -> u16 {
        0xFFFF
    }

    fn ready_active(&mut self) -> bool {
        true
    }

    fn write(&mut self, _address: u32, _value: u16, _status: BusStatus, _bhe_active: bool) {}

    fn busy_active(&mut self) -> bool {
        false
    }

    fn error_active(&mut self) -> bool {
        false
    }

    fn interrupt_request(&mut self) -> bool {
        false
    }

    fn nmi_active(&mut self) -> bool {
        false
    }

    fn hold_request(&mut self) -> bool {
        false
    }

    fn tick(&mut self) {}
}

/// Host of `reset`: RESET high for the pulse, then every input inactive and READY# active.
struct ResetHost {
    /// Clocks of the pulse still to run.
    reset_clocks: u32,
    /// Number of bus cycles that started.
    cycles_started: u32,
}

impl Host for ResetHost {
    fn reset_active(&mut self) -> bool {
        self.reset_clocks > 0
    }

    fn start_cycle(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) {
        self.cycles_started += 1;
    }

    fn read(&mut self, _address: u32, _status: BusStatus, _bhe_active: bool) -> u16 {
        0xFFFF
    }

    fn ready_active(&mut self) -> bool {
        true
    }

    fn write(&mut self, _address: u32, _value: u16, _status: BusStatus, _bhe_active: bool) {}

    fn busy_active(&mut self) -> bool {
        false
    }

    fn error_active(&mut self) -> bool {
        false
    }

    fn interrupt_request(&mut self) -> bool {
        false
    }

    fn nmi_active(&mut self) -> bool {
        false
    }

    fn hold_request(&mut self) -> bool {
        false
    }

    fn tick(&mut self) {
        self.reset_clocks = self.reset_clocks.saturating_sub(1);
    }
}

impl Intel286 {
    /// Runs the RESET pulse and the reset routine without a bus. The clocks stop at the clock
    /// that latches the first code fetch, at FFFFF0, for a Ts in the next clock. The words of
    /// the reset routine behind the latch need no bus and run at once without a clock: the
    /// write of IP FFF0, the RNI and its delay word. The core then waits for its first
    /// instruction at the latched fetch. The bus bridge clears and the GP registers keep their
    /// values.
    pub(super) fn reset_without_bus(&mut self) {
        let cycles_started = self.run_reset_routine();
        debug_assert_eq!(cycles_started, 0);
        self.finish_reset_routine();
        self.bus_bridge = BusBridge::new();
    }

    /// Runs the words of the reset routine behind the latch of the first code fetch on the
    /// execution unit alone, up to the wait for the next instruction. The latched fetch keeps
    /// its place, and the clock counter keeps its value.
    fn finish_reset_routine(&mut self) {
        for _ in 0..RESET_ROUTINE_CLOCK_LIMIT {
            if self.sequencer.next_address == NEXT_INSTRUCTION {
                break;
            }
            self.step_execution_unit();
        }
        debug_assert_eq!(self.sequencer.next_address, NEXT_INSTRUCTION);
        debug_assert!(self.instruction_finished && !self.events.reset_routine);
        debug_assert!(self.first_code_fetch_latched());
    }

    /// Runs the RESET pulse and the reset routine up to the latch of the first code fetch and
    /// returns the number of bus cycles that started.
    fn run_reset_routine(&mut self) -> u32 {
        let mut host = ResetHost {
            reset_clocks: RESET_PULSE_CLOCKS,
            cycles_started: 0,
        };
        for _ in 0..RESET_PULSE_CLOCKS {
            self.clock(&mut host);
        }
        for _ in 0..RESET_ROUTINE_CLOCK_LIMIT {
            self.clock(&mut host);
            if self.first_code_fetch_latched() {
                break;
            }
        }
        debug_assert!(self.first_code_fetch_latched());
        host.cycles_started
    }

    /// Returns true when the latch of the next bus cycle holds a code fetch with the bus idle.
    pub(super) fn first_code_fetch_latched(&self) -> bool {
        self.bus.t_state == TState::Ti
            && self.bus.request.is_some_and(|cycle| {
                cycle.status == BusStatus::CodeRead && cycle.requester == Requester::Prefetcher
            })
    }

    /// Runs the CPU on `bus` for `cycles_to_run` clocks and returns the clocks run.
    ///
    /// The run ends early when the CPU halts with an idle bus and no pending wake up, and when
    /// a device access requests a reset. A yield request ends the run when the execution unit
    /// waits at the held instruction start or halts, also past the budget up to
    /// `YIELD_OVERRUN_LIMIT` clocks. Time that passes on the bus between two runs counts as
    /// halted clocks when the first run ends with the CPU halted and no wake up pending.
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
        let mut consumed = 0;
        loop {
            if self.halted_with_idle_bus() && !self.halt_wake_pending(bus, &bridge) {
                break;
            }
            if consumed >= cycles_to_run
                && (!bridge.yield_latched() || consumed - cycles_to_run >= YIELD_OVERRUN_LIMIT)
            {
                break;
            }
            bus.set_current_cycle(start_cycle + consumed);
            let nmi_edge_accepted = self.nmi_edge_accepted();
            self.clock(&mut SystemBusHost {
                bus,
                bridge: &mut bridge,
                nmi_edge_accepted,
            });
            consumed += 1;
            if bridge.reset_latched() {
                break;
            }
            if bridge.yield_latched() && (self.halted() || self.held_behind_its_accesses()) {
                break;
            }
        }
        bridge.clear_latches();
        bus.set_current_cycle(start_cycle + consumed);
        if self.halted_with_idle_bus() && !self.halt_wake_pending(bus, &bridge) {
            bridge.set_halted_return_cycle(start_cycle + consumed);
        }
        self.bus_bridge = bridge;
        consumed
    }

    /// Returns true when the CPU is halted with an idle bus and an empty latch of the next bus
    /// cycle.
    fn halted_with_idle_bus(&self) -> bool {
        self.halted()
            && self.bus.t_state == TState::Ti
            && self.bus.request.is_none()
            && self.execution_request.is_none()
    }

    /// Returns true when the next clock of a halted CPU changes more than its clock counter: a
    /// latched NMI that is not masked, a high NMI input, an NMI of the bus that the edge detector
    /// takes, or INTR after HLT with IF set. The shutdown and a halt with IF clear ignore INTR,
    /// [HAR] p.36.
    fn halt_wake_pending<B: common::Bus>(&self, bus: &B, bridge: &BusBridge) -> bool {
        self.nmi_wake_latched()
            || bridge.nmi_line()
            || (bus.has_nmi() && self.nmi_edge_accepted())
            || (self.interrupt_request_wakes_halt() && bus.has_irq())
    }

    /// Returns true when the execution unit waits at the held instruction start and no cycle of
    /// the execution unit waits for its device access.
    fn held_behind_its_accesses(&self) -> bool {
        self.held_at_instruction_start && self.execution_cycles_before_access().next().is_none()
    }

    /// Returns the cycles that may wait for their device access, in this order: the cycle in the
    /// request latch, the second half of a transfer, the cycle in the latch of the next bus cycle
    /// and the cycle in a Ts. The access of a cycle happens in its first Tc.
    #[inline(always)]
    fn cycles_before_access(&self) -> [Option<&BusCycle>; 4] {
        let starting = if self.bus.t_state == TState::Ts {
            self.bus.cycle.as_ref()
        } else {
            None
        };
        [
            self.execution_request.as_ref(),
            self.second_half.as_ref(),
            self.bus.request.as_ref(),
            starting,
        ]
    }

    /// Returns the cycles of the execution unit whose device access has not happened yet.
    fn execution_cycles_before_access(&self) -> impl Iterator<Item = &BusCycle> {
        self.cycles_before_access()
            .into_iter()
            .flatten()
            .filter(|cycle| waits_for_access(cycle))
    }

    /// Returns true when an I/O write of the execution unit waits for its device access and the
    /// host reports a yield for the write of one of its ports.
    #[inline(always)]
    pub(super) fn yield_write_waits<H: Host>(&self, host: &mut H) -> bool {
        let [request, second_half, latched, starting] = self.cycles_before_access();
        write_raises_yield(request, host)
            || write_raises_yield(second_half, host)
            || write_raises_yield(latched, host)
            || write_raises_yield(starting, host)
    }

    /// Runs `clocks` clocks of a halted CPU with an idle bus and inactive inputs. Once a clock
    /// changes nothing but the clock counter, every further clock does the same and only adds
    /// to the counter. A clock that leaves the halted state with an idle bus ends the fast
    /// forward. At most `FAST_FORWARD_CLOCK_LIMIT` clocks run.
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
            settled.clock_count = self.clock_count;
            if settled == *self {
                break;
            }
        }
        self.clock_count = self.clock_count.saturating_add(remaining);
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use common::Cpu as _;
    use save_state::{decode_runtime_state, encode_runtime_state};

    use super::*;
    use crate::{
        CpuState,
        intel286::{
            descriptor_cache::DescriptorBank,
            microsequencer::NEXT_INSTRUCTION,
            register_file::{Register, SegmentRegister},
        },
    };

    /// Size of the RAM of the test bus.
    const RAM_SIZE: usize = 0x10_0000;
    /// Mask of the RAM address lines.
    const RAM_MASK: u32 = 0x0F_FFFF;
    /// Port whose write raises a yield.
    const TRAP_PORT: u16 = 0x07F0;
    /// Offset of the first instruction of a program in segment 0.
    const PROGRAM_OFFSET: u16 = 0x0100;
    /// Stack pointer of the programs.
    const STACK_POINTER: u16 = 0x9000;
    /// Address of the word that a program writes behind the yield.
    const MARKER: u32 = 0x0700;
    /// Flags with bit 1 set.
    const INITIAL_FLAGS: u16 = 0x0002;
    /// Machine status word in real mode.
    const REAL_MACHINE_STATUS: u16 = 0xFFF0;
    /// Budget of a run that ends at a yield or a HLT.
    const LONG_RUN: u64 = 100_000;
    /// Slicings of the runs.
    const SLICES: [u64; 3] = [1, 3, LONG_RUN];
    /// Highest number of wait cycles of an access kind.
    const WAIT_LIMIT: i64 = 4;
    /// HLT.
    const HALT: u8 = 0xF4;
    /// IRET.
    const IRET: u8 = 0xCF;

    /// Kind of a recorded access.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AccessKind {
        /// Code fetch.
        Fetch,
        /// Memory read.
        Read,
        /// Memory write.
        Write,
        /// I/O read.
        IoRead,
        /// I/O write.
        IoWrite,
    }

    /// One recorded byte or word access.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Access {
        /// Kind of the access.
        kind: AccessKind,
        /// Address or port.
        address: u32,
        /// Data of the access.
        value: u16,
    }

    /// Wait cycles of a code fetch, a memory access and an I/O access.
    #[derive(Debug, Clone, Copy)]
    struct Waits {
        /// Wait cycles of a code fetch.
        code: i64,
        /// Wait cycles of a memory read or write.
        memory: i64,
        /// Wait cycles of an I/O access.
        io: i64,
    }

    /// Returns every combination of 0 to `WAIT_LIMIT` wait cycles for code, memory and I/O.
    fn every_wait_pattern() -> impl Iterator<Item = Waits> {
        (0..=WAIT_LIMIT).flat_map(|code| {
            (0..=WAIT_LIMIT)
                .flat_map(move |memory| (0..=WAIT_LIMIT).map(move |io| Waits { code, memory, io }))
        })
    }

    /// Bus with RAM in segment 0 and up, wait cycles per access kind, a trap port and a record
    /// of every access.
    #[derive(Debug, Clone)]
    struct TestBus {
        /// RAM bytes.
        memory: Vec<u8>,
        /// Wait cycles per access kind.
        waits: Waits,
        /// Wait cycles not drained yet.
        pending_waits: i64,
        /// Bus cycle counter.
        cycle: u64,
        /// Byte value whose write to the trap port raises the yield. Every value raises it when
        /// unset.
        yield_value: Option<u8>,
        /// A yield request waits for the CPU.
        yield_requested: Cell<bool>,
        /// Number of yields the trap port raised.
        yields: u32,
        /// Every access in order.
        accesses: Vec<Access>,
    }

    impl TestBus {
        /// Returns a bus with `program` at `PROGRAM_OFFSET` and the wait cycles `waits`.
        fn new(program: &[u8], waits: Waits) -> Self {
            let mut bus = Self {
                memory: vec![0; RAM_SIZE],
                waits,
                pending_waits: 0,
                cycle: 0,
                yield_value: None,
                yield_requested: Cell::new(false),
                yields: 0,
                accesses: Vec::new(),
            };
            bus.place(u32::from(PROGRAM_OFFSET), program);
            bus
        }

        /// Copies bytes to a physical address.
        fn place(&mut self, address: u32, bytes: &[u8]) {
            for (index, byte) in bytes.iter().enumerate() {
                self.memory[((address + index as u32) & RAM_MASK) as usize] = *byte;
            }
        }

        /// Returns the word at a physical address.
        fn word(&self, address: u32) -> u16 {
            let low = self.memory[(address & RAM_MASK) as usize];
            let high = self.memory[((address + 1) & RAM_MASK) as usize];
            u16::from_le_bytes([low, high])
        }

        /// Records an access and adds its wait cycles.
        fn record(&mut self, kind: AccessKind, address: u32, value: u16) {
            self.pending_waits += match kind {
                AccessKind::Fetch => self.waits.code,
                AccessKind::Read | AccessKind::Write => self.waits.memory,
                AccessKind::IoRead | AccessKind::IoWrite => self.waits.io,
            };
            self.accesses.push(Access {
                kind,
                address,
                value,
            });
        }

        /// Writes one I/O byte and raises the yield of the trap port.
        fn write_port(&mut self, port: u16, value: u8) {
            if port == TRAP_PORT && self.yield_value.is_none_or(|expected| expected == value) {
                self.yields += 1;
                self.yield_requested.set(true);
            }
        }

        /// Returns the accesses behind the last I/O write.
        fn accesses_behind_the_last_port_write(&self) -> &[Access] {
            let last = self
                .accesses
                .iter()
                .rposition(|access| access.kind == AccessKind::IoWrite)
                .expect("an I/O write");
            &self.accesses[last + 1..]
        }

        /// Returns the I/O writes.
        fn port_writes(&self) -> Vec<Access> {
            self.accesses
                .iter()
                .copied()
                .filter(|access| access.kind == AccessKind::IoWrite)
                .collect()
        }
    }

    impl common::Bus for TestBus {
        fn read_byte(&mut self, address: u32) -> u8 {
            let value = self.memory[(address & RAM_MASK) as usize];
            self.record(AccessKind::Read, address, u16::from(value));
            value
        }

        fn write_byte(&mut self, address: u32, value: u8) {
            self.record(AccessKind::Write, address, u16::from(value));
            self.memory[(address & RAM_MASK) as usize] = value;
        }

        fn read_word(&mut self, address: u32) -> u16 {
            let value = self.word(address);
            self.record(AccessKind::Read, address, value);
            value
        }

        fn write_word(&mut self, address: u32, value: u16) {
            self.record(AccessKind::Write, address, value);
            self.place(address, &value.to_le_bytes());
        }

        fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
            let value = self.memory[(address & RAM_MASK) as usize];
            self.record(AccessKind::Fetch, address, u16::from(value));
            value
        }

        fn fetch_opcode_word(&mut self, address: u32) -> u16 {
            let value = self.word(address);
            self.record(AccessKind::Fetch, address, value);
            value
        }

        fn io_read_byte(&mut self, port: u16) -> u8 {
            self.record(AccessKind::IoRead, u32::from(port), 0xFF);
            0xFF
        }

        fn io_write_byte(&mut self, port: u16, value: u8) {
            self.record(AccessKind::IoWrite, u32::from(port), u16::from(value));
            self.write_port(port, value);
        }

        fn io_read_word(&mut self, port: u16) -> u16 {
            self.record(AccessKind::IoRead, u32::from(port), 0xFFFF);
            0xFFFF
        }

        fn io_write_word(&mut self, port: u16, value: u16) {
            self.record(AccessKind::IoWrite, u32::from(port), value);
            let [low, high] = value.to_le_bytes();
            self.write_port(port, low);
            self.write_port(port.wrapping_add(1), high);
        }

        fn has_irq(&self) -> bool {
            false
        }

        fn acknowledge_irq(&mut self) -> u8 {
            0
        }

        fn has_nmi(&self) -> bool {
            false
        }

        fn acknowledge_nmi(&mut self) {}

        fn current_cycle(&self) -> u64 {
            self.cycle
        }

        fn set_current_cycle(&mut self, cycle: u64) {
            self.cycle = cycle;
        }

        fn drain_wait_cycles(&mut self) -> i64 {
            core::mem::take(&mut self.pending_waits)
        }

        fn cpu_should_yield(&self) -> bool {
            self.yield_requested.replace(false)
        }

        fn io_write_raises_yield(&self, port: u16) -> bool {
            port == TRAP_PORT
        }
    }

    /// Returns a core in real mode with every segment at 0, IP at `PROGRAM_OFFSET` and the
    /// stack pointer of the programs, and a bus with `program`.
    fn setup(program: &[u8], waits: Waits) -> (Intel286, TestBus) {
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                ip: PROGRAM_OFFSET,
                sp: STACK_POINTER,
                flags: INITIAL_FLAGS,
                msw: REAL_MACHINE_STATUS,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        (cpu, TestBus::new(program, waits))
    }

    /// Runs slices of `slice` clocks until `done` holds after a slice.
    fn run_until(
        cpu: &mut Intel286,
        bus: &mut TestBus,
        slice: u64,
        mut done: impl FnMut(&Intel286, &TestBus) -> bool,
    ) {
        for _ in 0..LONG_RUN {
            cpu.run_for(slice, bus);
            if done(cpu, bus) {
                return;
            }
        }
        panic!("the condition does not hold within {LONG_RUN} slices");
    }

    /// Runs slices of `slice` clocks until the CPU halts with an idle bus.
    fn run_to_halt(cpu: &mut Intel286, bus: &mut TestBus, slice: u64) {
        run_until(cpu, bus, slice, |cpu, _| cpu.halted_with_idle_bus());
    }

    /// Asserts that the execution unit waits at the held start of the next instruction, that
    /// no cycle of the execution unit waits for its device access and that only code fetches
    /// followed the last I/O write.
    fn assert_nothing_started(cpu: &Intel286, bus: &TestBus, context: &str) {
        assert!(cpu.held_at_instruction_start, "{context}");
        assert!(cpu.instruction_finished, "{context}");
        assert_eq!(cpu.sequencer.next_address, NEXT_INSTRUCTION, "{context}");
        assert!(
            cpu.execution_cycles_before_access().next().is_none(),
            "{context}"
        );
        assert!(
            bus.accesses_behind_the_last_port_write()
                .iter()
                .all(|access| access.kind == AccessKind::Fetch),
            "{context}: {:?}",
            bus.accesses_behind_the_last_port_write()
        );
        assert!(!cpu.bus_bridge.yield_latched(), "{context}");
    }

    /// Copies the complete state of a core through its encoding into a fresh core.
    fn restored_copy(cpu: &Intel286) -> Intel286 {
        let bytes = encode_runtime_state(&cpu.capture_state());
        let mut restored = Intel286::new();
        restored
            .restore_state(decode_runtime_state(&bytes, 0).unwrap())
            .unwrap();
        restored
    }

    /// A yield of the trap port write of OUT ends the run behind the OUT with nothing of the
    /// next instruction started, under every wait pattern and slicing. A register written then
    /// applies to the rest of the program.
    #[test]
    fn trap_port_yield_stops_after_the_out_instruction() {
        let program = [0xBA, 0xF0, 0x07, 0xB0, 0x05, 0xEE, 0xA3, 0x00, 0x07, HALT];
        for waits in every_wait_pattern() {
            for slice in SLICES {
                let context = format!("{waits:?} slice {slice}");
                let (mut cpu, mut bus) = setup(&program, waits);
                run_until(&mut cpu, &mut bus, slice, |_, bus| bus.yields != 0);
                assert_nothing_started(&cpu, &bus, &context);
                assert_eq!(cpu.ip(), PROGRAM_OFFSET + 6, "{context}");
                assert_eq!(cpu.al(), 5, "{context}");
                cpu.set_ax(0xBEEF);
                run_to_halt(&mut cpu, &mut bus, slice);
                assert_eq!(bus.word(MARKER), 0xBEEF, "{context}");
            }
        }
    }

    /// Interrupt vector of the BIOS stub.
    const STUB_VECTOR: u8 = 0x20;
    /// Main program of the BIOS stub tests: INT 20h and a HLT.
    const STUB_CALLER: [u8; 3] = [0xCD, STUB_VECTOR, HALT];
    /// Offset of the BIOS stub in segment 0.
    const STUB_OFFSET: u16 = 0x0200;
    /// BIOS stub: MOV DX, 07F0, MOV AL, 05, OUT DX, AL and IRET.
    const STUB: [u8; 7] = [0xBA, 0xF0, 0x07, 0xB0, 0x05, 0xEE, IRET];
    /// Offset of the code that a rewritten return frame enters.
    const RETURN_TARGET: u16 = 0x0300;
    /// Code at the rewritten return address: MOV AX, 1234 and HLT.
    const RETURN_CODE: [u8; 4] = [0xB8, 0x34, 0x12, HALT];

    /// Returns a core and a bus that run the BIOS stub through INT 20h.
    fn stub_setup(waits: Waits) -> (Intel286, TestBus) {
        let (cpu, mut bus) = setup(&STUB_CALLER, waits);
        bus.place(u32::from(STUB_VECTOR) * 4, &STUB_OFFSET.to_le_bytes());
        bus.place(u32::from(STUB_OFFSET), &STUB);
        bus.place(u32::from(RETURN_TARGET), &RETURN_CODE);
        (cpu, bus)
    }

    /// The trap port write of a BIOS stub ends the run before the IRET reads its frame, under
    /// every wait pattern. A handler that rewrites the return address on the stack then sends
    /// the IRET to the new address.
    #[test]
    fn bios_stub_yield_leaves_the_return_frame_to_the_handler() {
        for waits in every_wait_pattern() {
            for slice in SLICES {
                let context = format!("{waits:?} slice {slice}");
                let (mut cpu, mut bus) = stub_setup(waits);
                run_until(&mut cpu, &mut bus, slice, |_, bus| bus.yields != 0);
                assert_nothing_started(&cpu, &bus, &context);
                assert_eq!(cpu.ip(), STUB_OFFSET + 6, "{context}");
                assert_eq!(cpu.sp(), STACK_POINTER - 6, "{context}");
                let frame = u32::from(STACK_POINTER - 6);
                assert_eq!(bus.word(frame), PROGRAM_OFFSET + 2, "{context}");
                bus.place(frame, &RETURN_TARGET.to_le_bytes());
                run_to_halt(&mut cpu, &mut bus, slice);
                assert_eq!(
                    (cpu.ax(), cpu.ip()),
                    (0x1234, RETURN_TARGET + 4),
                    "{context}"
                );
            }
        }
    }

    /// A word OUT to the odd port below the trap port writes the trap port with its second
    /// byte. The run ends behind the OUT after both byte cycles.
    #[test]
    fn word_write_with_the_trap_port_in_its_second_byte_stops_after_the_out() {
        let program = [
            0xBA, 0xEF, 0x07, 0xB8, 0x05, 0x06, 0xEF, 0xA3, 0x00, 0x07, HALT,
        ];
        for waits in every_wait_pattern() {
            let context = format!("{waits:?}");
            let (mut cpu, mut bus) = setup(&program, waits);
            run_until(&mut cpu, &mut bus, LONG_RUN, |_, bus| bus.yields != 0);
            assert_nothing_started(&cpu, &bus, &context);
            let ports: Vec<(u32, u16)> = bus
                .port_writes()
                .iter()
                .map(|access| (access.address, access.value))
                .collect();
            assert_eq!(ports, [(0x07EF, 0x05), (0x07F0, 0x06)], "{context}");
            assert_eq!(cpu.ip(), PROGRAM_OFFSET + 7, "{context}");
            run_to_halt(&mut cpu, &mut bus, LONG_RUN);
            assert_eq!(bus.word(MARKER), 0x0605, "{context}");
        }
    }

    /// A repeated OUTSB whose last byte raises the yield of the trap port ends the run behind
    /// the string with nothing of the next instruction started.
    #[test]
    fn trap_port_write_as_the_last_write_of_a_string_stops_after_the_string() {
        let program = [
            0xBA, 0xF0, 0x07, 0xB9, 0x03, 0x00, 0xBE, 0x00, 0x02, 0xF3, 0x6E, 0xA3, 0x00, 0x07,
            HALT,
        ];
        for waits in every_wait_pattern() {
            let context = format!("{waits:?}");
            let (mut cpu, mut bus) = setup(&program, waits);
            bus.place(0x0200, &[0x01, 0x02, 0x05]);
            bus.yield_value = Some(0x05);
            run_until(&mut cpu, &mut bus, LONG_RUN, |_, bus| bus.yields != 0);
            assert_nothing_started(&cpu, &bus, &context);
            assert_eq!(bus.port_writes().len(), 3, "{context}");
            assert_eq!((cpu.ip(), cpu.cx()), (PROGRAM_OFFSET + 11, 0), "{context}");
            run_to_halt(&mut cpu, &mut bus, LONG_RUN);
            assert_eq!(bus.yields, 1, "{context}");
        }
    }

    /// A yield request inside a repeated STOSB with two prefixes ends the run behind the whole
    /// string with its last byte written and nothing of the next instruction started.
    #[test]
    fn prefix_chain_completes_before_a_yield_stop() {
        let program = [
            0xB9, 0x05, 0x00, 0xBF, 0x00, 0x08, 0xB0, 0xAA, 0x26, 0xF3, 0xAA, 0xA3, 0x00, 0x07,
            HALT,
        ];
        for waits in every_wait_pattern() {
            let context = format!("{waits:?}");
            let (mut cpu, mut bus) = setup(&program, waits);
            run_until(&mut cpu, &mut bus, 1, |_, bus| bus.memory[0x800] == 0xAA);
            cpu.bus_bridge.latch_yield();
            cpu.run_for(LONG_RUN, &mut bus);
            assert!(cpu.held_at_instruction_start, "{context}");
            assert!(cpu.instruction_finished, "{context}");
            assert!(
                cpu.execution_cycles_before_access().next().is_none(),
                "{context}"
            );
            assert_eq!((cpu.ip(), cpu.cx()), (PROGRAM_OFFSET + 11, 0), "{context}");
            assert_eq!(
                &bus.memory[0x800..0x806],
                &[0xAA, 0xAA, 0xAA, 0xAA, 0xAA, 0],
                "{context}"
            );
            assert_eq!(bus.word(MARKER), 0, "{context}");
        }
    }

    /// A save at every clock of a run across the held start of a BIOS stub restores into a
    /// fresh core that stops at the same clock and ends like the core without the restore.
    #[test]
    fn every_clock_across_a_held_start_restores_into_a_fresh_core() {
        let waits = Waits {
            code: 3,
            memory: 2,
            io: 1,
        };
        let finish = |cpu: &mut Intel286, bus: &mut TestBus| {
            run_until(cpu, bus, 1, |_, bus| bus.yields != 0);
            let stop = (bus.cycle, cpu.state());
            run_to_halt(cpu, bus, 1);
            stop
        };
        let (mut reference, mut reference_bus) = stub_setup(waits);
        let reference_stop = finish(&mut reference, &mut reference_bus);
        let final_state = encode_runtime_state(&reference.capture_state());

        let (mut cpu, mut bus) = stub_setup(waits);
        let mut held_saves = 0;
        while bus.yields == 0 {
            let mut restored = restored_copy(&cpu);
            let mut restored_bus = bus.clone();
            let clock = bus.cycle;
            assert_eq!(
                finish(&mut restored, &mut restored_bus),
                reference_stop,
                "saved at clock {clock}"
            );
            assert!(
                encode_runtime_state(&restored.capture_state()) == final_state,
                "saved at clock {clock}"
            );
            assert_eq!(
                restored_bus.accesses, reference_bus.accesses,
                "clock {clock}"
            );
            held_saves += u32::from(cpu.held_at_instruction_start);
            cpu.run_for(1, &mut bus);
        }
        assert!(held_saves > 0, "a save falls into the held start");
    }

    #[test]
    fn the_reset_routine_starts_no_bus_cycle_before_the_first_fetch() {
        let mut cpu = Intel286::new();
        cpu.registers.write(Register::Sp, 0x1234);
        assert_eq!(cpu.run_reset_routine(), 0);
        assert!(cpu.first_code_fetch_latched());
        assert_eq!(cpu.bus.request.map(|cycle| cycle.address), Some(0xFF_FFF0));
        assert_eq!(cpu.architectural_ip(), 0xFFF0);
        assert_eq!(cpu.state().ip, cpu.registers.instruction_pointer);
        assert_eq!(cpu.registers.selectors[SegmentRegister::Cs.index()], 0xF000);
        assert_eq!(cpu.registers.read(Register::Sp), 0x1234);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::Cs.index()].base,
            0xFF_0000
        );
    }
}
