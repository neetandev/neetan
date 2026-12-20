//! Test buses, the direct host and the program setup shared by the tests of the bus bridge
//! modules.

use std::cell::Cell;

use common::Cpu as _;

use super::NecVx0;
use crate::{BusStatus, Host, NecVx0Model, TState, bus_bridge::BusBridge};

/// Core under test.
pub(super) type Core = NecVx0;

/// Models under test.
pub(super) const MODELS: [NecVx0Model; 2] = [NecVx0Model::V30, NecVx0Model::V20];
/// Size of the address space.
pub(super) const MEMORY_SIZE: usize = 1 << 20;
/// Code segment of the test programs.
pub(super) const CODE_SEGMENT: u16 = 0x0100;
/// Stack segment of the test programs.
pub(super) const STACK_SEGMENT: u16 = 0x2000;
/// Initial stack pointer of the test programs.
pub(super) const STACK_POINTER: u16 = 0x0100;
/// Segment of the interrupt handler that loads 1234h into AX and halts.
pub(super) const HANDLER_SEGMENT: u16 = 0x3000;
/// Segment of the interrupt handler that returns at once.
pub(super) const RETURN_HANDLER_SEGMENT: u16 = 0x3100;
/// Segment of the interrupt handler that loads 5678h into AX and halts.
pub(super) const SECOND_HANDLER_SEGMENT: u16 = 0x3200;
/// Segment of the redirect target that loads 1234h into AX, writes the marker and halts.
pub(super) const TARGET_SEGMENT: u16 = 0x4000;
/// Offset of the HLT that ends the redirect target.
pub(super) const TARGET_END: u16 = 10;
/// Segment of the redirect target that increments AX twice and halts.
pub(super) const INCREMENT_TARGET_SEGMENT: u16 = 0x4100;
/// Segment of the redirect target that adds zero to AL and halts.
pub(super) const ADD_TARGET_SEGMENT: u16 = 0x4200;
/// Segment of the far routine that writes AL to the port in DX and returns.
pub(super) const ROUTINE_SEGMENT: u16 = 0x5000;
/// Port whose write raises a yield request.
pub(super) const TRAP_PORT: u16 = 0x07F0;
/// Port whose write raises a reset request.
pub(super) const RESET_PORT: u16 = 0x00F0;
/// Address of the marker byte.
pub(super) const MARKER: usize = 0x0700;
/// Vector of the maskable interrupt.
pub(super) const IRQ_VECTOR: u8 = 0x20;
/// Vector of the second maskable interrupt.
pub(super) const SECOND_IRQ_VECTOR: u8 = 0x21;
/// Code of the handler at `HANDLER_SEGMENT`.
const HANDLER_CODE: [u8; 4] = [0xB8, 0x34, 0x12, 0xF4];
/// Code of the redirect target at `TARGET_SEGMENT`. An interrupt after the HLT returns to a
/// jump back to the HLT.
const TARGET_CODE: [u8; 12] = [
    0xFB, 0xB8, 0x34, 0x12, 0xC6, 0x06, 0x00, 0x07, 0xA5, 0xF4, 0xEB, 0xFD,
];
/// Clocks of a run that ends with a halt.
pub(super) const LONG_RUN: u64 = 1_000_000;
/// Carry and auxiliary carry flags.
pub(super) const CARRY_FLAGS: u16 = 0x0011;
/// Capacity of an access or acknowledge log. A test that exceeds it fails.
pub(super) const LOG_CAPACITY: usize = 1_000_000;

/// Kind of a logged device access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccessKind {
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
    /// Interrupt acknowledge that returns the vector.
    Acknowledge,
}

/// One device access with the cycle in which it happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Access {
    /// Cycle of the access.
    pub(super) cycle: u64,
    /// Kind of the access.
    pub(super) kind: AccessKind,
    /// Memory address or I/O port.
    pub(super) address: u32,
    /// Data of the access.
    pub(super) value: u16,
}

/// Wait cycles of the device accesses, shared by both paths.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct WaitTable {
    /// Wait cycles of a memory read or write in the slow memory pages.
    pub(super) memory: u32,
    /// Wait cycles of a code fetch in the slow memory pages.
    pub(super) fetch: u32,
    /// Wait cycles of an access to an odd I/O port.
    pub(super) io: u32,
}

impl WaitTable {
    /// Returns the wait cycles of one bus call.
    pub(super) fn of(self, kind: AccessKind, address: u32) -> u32 {
        let slow_memory = (address >> 8) & 3 == 3;
        match kind {
            AccessKind::Fetch if slow_memory => self.fetch,
            AccessKind::Read | AccessKind::Write if slow_memory => self.memory,
            AccessKind::IoRead | AccessKind::IoWrite if address & 1 != 0 => self.io,
            _ => 0,
        }
    }

    /// Returns the wait cycles of one bus cycle, the sum over its bus calls.
    fn of_cycle(self, status: BusStatus, address: u32, width: u8) -> u32 {
        match status {
            BusStatus::InstructionFetch => self.of(AccessKind::Fetch, address),
            BusStatus::MemoryRead | BusStatus::MemoryWrite => {
                let kind = if status == BusStatus::MemoryRead {
                    AccessKind::Read
                } else {
                    AccessKind::Write
                };
                let mut waits = self.of(kind, address);
                if width == 2 {
                    waits += self.of(kind, address + 1);
                }
                waits
            }
            BusStatus::IoRead => self.of(AccessKind::IoRead, address),
            BusStatus::IoWrite => self.of(AccessKind::IoWrite, address),
            _ => 0,
        }
    }
}

/// Maskable and non-maskable interrupt sources, shared by both paths.
#[derive(Debug, Clone, Default)]
pub(super) struct InterruptSource {
    /// Cycles from which INTR is high, one per maskable interrupt, in rising order.
    pub(super) irq_cycles: Vec<u64>,
    /// Index of the maskable interrupt that has not been acknowledged yet.
    pub(super) next_irq: usize,
    /// Vector of the maskable interrupts.
    pub(super) vector: u8,
    /// Cycles of the acknowledges.
    pub(super) acknowledge_cycles: Vec<u64>,
    /// Cycle from which the NMI is pending.
    pub(super) nmi_at: Option<u64>,
    /// The CPU took the NMI.
    pub(super) nmi_taken: bool,
    /// Number of NMI acknowledges.
    pub(super) nmi_acknowledges: u32,
}

impl InterruptSource {
    /// Returns the INTR level in `cycle`.
    pub(super) fn irq(&self, cycle: u64) -> bool {
        self.irq_cycles
            .get(self.next_irq)
            .is_some_and(|&at| cycle >= at)
    }

    /// Acknowledges the interrupt in `cycle` and returns its vector.
    pub(super) fn acknowledge(&mut self, cycle: u64) -> u8 {
        assert!(
            self.acknowledge_cycles.len() < LOG_CAPACITY,
            "more than {LOG_CAPACITY} acknowledges"
        );
        self.next_irq += 1;
        self.acknowledge_cycles.push(cycle);
        self.vector
    }

    /// Raises one maskable interrupt with `vector` from `cycle` on.
    pub(super) fn raise(&mut self, cycle: u64, vector: u8) {
        self.irq_cycles = vec![cycle];
        self.next_irq = 0;
        self.vector = vector;
    }

    /// Withdraws the maskable interrupts that are not acknowledged yet.
    pub(super) fn withdraw(&mut self) {
        self.next_irq = self.irq_cycles.len();
    }

    /// Returns true when the NMI is pending in `cycle`.
    pub(super) fn nmi(&self, cycle: u64) -> bool {
        self.nmi_at.is_some_and(|at| cycle >= at) && !self.nmi_taken
    }

    /// Returns the first cycle after `cycle` in which an interrupt input rises.
    pub(super) fn next_event(&self, cycle: u64) -> Option<u64> {
        let irq = self
            .irq_cycles
            .get(self.next_irq)
            .copied()
            .filter(|&at| at > cycle);
        let nmi = self.nmi_at.filter(|&at| at > cycle && !self.nmi_taken);
        irq.into_iter().chain(nmi).min()
    }
}

/// Returns the data of an I/O read of `port`.
pub(super) fn io_value(port: u16) -> u8 {
    (port as u8) ^ 0x5A
}

/// Flat memory `common::Bus` with an access log, wait cycles, interrupts and request ports.
pub(super) struct TestBus {
    /// Memory of the address space.
    pub(super) memory: Vec<u8>,
    /// Current CPU cycle.
    pub(super) cycle: u64,
    /// Wait cycles that the next drain returns.
    pub(super) pending_waits: i64,
    /// Wait cycles of the accesses.
    pub(super) waits: WaitTable,
    /// Log of the accesses.
    pub(super) accesses: Vec<Access>,
    /// Interrupt sources.
    pub(super) interrupts: InterruptSource,
    /// Port whose write raises a yield request.
    pub(super) yield_port: Option<u16>,
    /// Vector of a maskable interrupt that a write to the yield port raises.
    pub(super) irq_on_yield: Option<u8>,
    /// Port whose write raises a reset request.
    pub(super) reset_port: Option<u16>,
    /// A yield request waits for the CPU.
    pub(super) yield_request: Cell<bool>,
    /// Number of yield requests raised.
    pub(super) yields: u32,
    /// A reset request is pending.
    pub(super) reset: bool,
    /// The bus logs its accesses.
    pub(super) logging: bool,
}

impl TestBus {
    /// Creates a bus with zeroed memory.
    pub(super) fn new() -> Self {
        Self::with_memory(vec![0; MEMORY_SIZE])
    }

    /// Creates a bus with `memory`.
    pub(super) fn with_memory(memory: Vec<u8>) -> Self {
        Self {
            memory,
            cycle: 0,
            pending_waits: 0,
            waits: WaitTable::default(),
            accesses: Vec::new(),
            interrupts: InterruptSource::default(),
            yield_port: None,
            irq_on_yield: None,
            reset_port: None,
            yield_request: Cell::new(false),
            yields: 0,
            reset: false,
            logging: true,
        }
    }

    /// Writes `bytes` at `address`.
    pub(super) fn put(&mut self, address: usize, bytes: &[u8]) {
        self.memory[address..address + bytes.len()].copy_from_slice(bytes);
    }

    /// Points interrupt vector `vector` at `segment:0000`.
    pub(super) fn set_vector(&mut self, vector: u8, segment: u16) {
        let entry = usize::from(vector) * 4;
        self.put(entry, &[0, 0, segment as u8, (segment >> 8) as u8]);
    }

    /// Logs one bus call when logging is on and adds its wait cycles.
    fn log(&mut self, kind: AccessKind, address: u32, value: u16) {
        self.pending_waits += i64::from(self.waits.of(kind, address));
        if !self.logging {
            return;
        }
        assert!(
            self.accesses.len() < LOG_CAPACITY,
            "more than {LOG_CAPACITY} bus accesses"
        );
        self.accesses.push(Access {
            cycle: self.cycle,
            kind,
            address,
            value,
        });
    }

    /// Raises the yield, interrupt and reset requests of a write to `port`.
    fn port_requests(&mut self, port: u16) {
        if self.yield_port == Some(port) {
            self.yield_request.set(true);
            self.yields += 1;
            if let Some(vector) = self.irq_on_yield {
                self.interrupts.raise(self.cycle, vector);
            }
        }
        if self.reset_port == Some(port) {
            self.reset = true;
        }
    }
}

impl common::Bus for TestBus {
    fn read_byte(&mut self, address: u32) -> u8 {
        let value = self.memory[address as usize];
        self.log(AccessKind::Read, address, u16::from(value));
        value
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        self.memory[address as usize] = value;
        self.log(AccessKind::Write, address, u16::from(value));
    }

    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        let value = self.memory[address as usize];
        self.log(AccessKind::Fetch, address, u16::from(value));
        value
    }

    fn fetch_opcode_word(&mut self, address: u32) -> u16 {
        let value = u16::from_le_bytes([
            self.memory[address as usize],
            self.memory[address as usize + 1],
        ]);
        self.log(AccessKind::Fetch, address, value);
        value
    }

    fn io_read_byte(&mut self, port: u16) -> u8 {
        let value = io_value(port);
        self.log(AccessKind::IoRead, u32::from(port), u16::from(value));
        value
    }

    fn io_read_word(&mut self, port: u16) -> u16 {
        let value = u16::from_le_bytes([io_value(port), io_value(port.wrapping_add(1))]);
        self.log(AccessKind::IoRead, u32::from(port), value);
        value
    }

    fn io_write_byte(&mut self, port: u16, value: u8) {
        self.log(AccessKind::IoWrite, u32::from(port), u16::from(value));
        self.port_requests(port);
    }

    fn io_write_word(&mut self, port: u16, value: u16) {
        self.log(AccessKind::IoWrite, u32::from(port), value);
        self.port_requests(port);
    }

    fn has_irq(&self) -> bool {
        self.interrupts.irq(self.cycle)
    }

    fn acknowledge_irq(&mut self) -> u8 {
        let vector = self.interrupts.acknowledge(self.cycle);
        self.log(AccessKind::Acknowledge, 0, u16::from(vector));
        vector
    }

    fn has_nmi(&self) -> bool {
        self.interrupts.nmi(self.cycle)
    }

    fn acknowledge_nmi(&mut self) {
        self.interrupts.nmi_taken = true;
        self.interrupts.nmi_acknowledges += 1;
    }

    fn current_cycle(&self) -> u64 {
        self.cycle
    }

    fn set_current_cycle(&mut self, cycle: u64) {
        self.cycle = cycle;
    }

    fn drain_wait_cycles(&mut self) -> i64 {
        core::mem::take(&mut self.pending_waits)
    }

    fn reset_pending(&self) -> bool {
        self.reset
    }

    fn cpu_should_yield(&self) -> bool {
        self.yield_request.replace(false)
    }
}

/// Host with flat memory that the test drives clock by clock. It derives READY from the same
/// wait table and logs each access with the cycle of its first T3 clock.
pub(super) struct DirectHost {
    /// Memory of the address space.
    pub(super) memory: Vec<u8>,
    /// Index of the current clock.
    pub(super) clock: u64,
    /// Wait cycles of the accesses.
    waits: WaitTable,
    /// Log of the accesses.
    pub(super) accesses: Vec<Access>,
    /// Interrupt sources.
    pub(super) interrupts: InterruptSource,
    /// Address of the bus cycle in progress.
    address: u32,
    /// Bus status of the bus cycle in progress.
    status: BusStatus,
    /// Width of the bus cycle in bytes.
    width: u8,
    /// Clock of the T1 of the bus cycle.
    start_clock: u64,
    /// A bus cycle waits for READY.
    pub(super) active: bool,
    /// Clock of the first T3 of the bus cycle.
    pub(super) first_t3: Option<u64>,
    /// Clocks with READY low that the bus cycle still has to insert.
    remaining_waits: u32,
    /// The last interrupt acknowledge cycle was the first of its pair.
    first_acknowledge_done: bool,
}

impl DirectHost {
    /// Creates a host with the memory, the wait table and the interrupts of `bus`.
    pub(super) fn from_bus(bus: &TestBus) -> Self {
        Self {
            memory: bus.memory.clone(),
            clock: 0,
            waits: bus.waits,
            accesses: Vec::new(),
            interrupts: bus.interrupts.clone(),
            address: 0,
            status: BusStatus::Passive,
            width: 1,
            start_clock: 0,
            active: false,
            first_t3: None,
            remaining_waits: 0,
            first_acknowledge_done: false,
        }
    }

    /// Logs one access in the first T3 clock of the bus cycle.
    fn log(&mut self, kind: AccessKind, address: u32, value: u16) {
        assert!(
            self.accesses.len() < LOG_CAPACITY,
            "more than {LOG_CAPACITY} direct host accesses"
        );
        self.accesses.push(Access {
            cycle: self.first_t3.unwrap_or(self.clock),
            kind,
            address,
            value,
        });
    }

    /// Returns the READY input of the current clock.
    fn ready_level(&mut self) -> bool {
        if !self.active || self.clock < self.start_clock + 2 {
            return true;
        }
        if self.first_t3.is_none() {
            self.first_t3 = Some(self.clock);
            self.remaining_waits = self.waits.of_cycle(self.status, self.address, self.width);
        }
        if self.remaining_waits != 0 {
            self.remaining_waits -= 1;
            return false;
        }
        self.active = false;
        true
    }

    /// Starts a bus cycle in its T1 clock.
    fn start(&mut self, address: u32, status: BusStatus, width: u8) {
        if !matches!(
            status,
            BusStatus::InterruptAcknowledge | BusStatus::InstructionFetch
        ) {
            self.first_acknowledge_done = false;
        }
        self.address = address;
        self.status = status;
        self.width = width;
        self.start_clock = self.clock;
        self.active = true;
        self.first_t3 = None;
    }

    /// Returns the data of the completed read, fetch or interrupt acknowledge cycle.
    fn read_data(&mut self) -> u16 {
        let address = self.address;
        let byte = |memory: &[u8], offset: u32| u16::from(memory[(offset & 0xF_FFFF) as usize]);
        match self.status {
            BusStatus::InstructionFetch => {
                let mut value = byte(&self.memory, address);
                if self.width == 2 {
                    value |= byte(&self.memory, address + 1) << 8;
                }
                self.log(AccessKind::Fetch, address, value);
                value
            }
            BusStatus::MemoryRead => {
                let low = byte(&self.memory, address);
                self.log(AccessKind::Read, address, low);
                if self.width == 2 {
                    let high = byte(&self.memory, address + 1);
                    self.log(AccessKind::Read, address + 1, high);
                    low | (high << 8)
                } else {
                    low
                }
            }
            BusStatus::IoRead => {
                let port = address as u16;
                let value = if self.width == 2 {
                    u16::from_le_bytes([io_value(port), io_value(port.wrapping_add(1))])
                } else {
                    u16::from(io_value(port))
                };
                self.log(AccessKind::IoRead, address, value);
                value
            }
            BusStatus::InterruptAcknowledge => {
                let second = self.first_acknowledge_done;
                self.first_acknowledge_done = !second;
                if second {
                    let cycle = self.first_t3.unwrap_or(self.clock);
                    let vector = self.interrupts.acknowledge(cycle);
                    self.log(AccessKind::Acknowledge, 0, u16::from(vector));
                    u16::from(vector)
                } else {
                    0xFF
                }
            }
            _ => 0xFF,
        }
    }

    /// Commits the data of a memory or I/O write cycle.
    fn write_data(&mut self, value: u16) {
        let address = self.address;
        match self.status {
            BusStatus::MemoryWrite => {
                self.memory[(address & 0xF_FFFF) as usize] = value as u8;
                self.log(AccessKind::Write, address, value & 0xFF);
                if self.width == 2 {
                    self.memory[((address + 1) & 0xF_FFFF) as usize] = (value >> 8) as u8;
                    self.log(AccessKind::Write, address + 1, value >> 8);
                }
            }
            BusStatus::IoWrite => {
                let logged = if self.width == 2 { value } else { value & 0xFF };
                self.log(AccessKind::IoWrite, address, logged);
            }
            _ => {}
        }
    }
}

impl Host for DirectHost {
    fn tick(&mut self) {}

    fn set_lock(&mut self, _locked: bool) {}

    fn set_passive_or_halt(&mut self, _passive: bool) {}

    fn interrupt_pending(&mut self) -> bool {
        self.interrupts.irq(self.clock)
    }

    fn ready(&mut self) -> bool {
        self.ready_level()
    }

    fn start_access(&mut self, address: u32, status: BusStatus, width: u8) {
        self.start(address, status, width);
    }

    fn drive_write_data(&mut self, _value: u16) {}

    fn read(&mut self, _address: u32, _status: BusStatus, _width: u8) -> u16 {
        self.read_data()
    }

    fn write(&mut self, _address: u32, value: u16, _status: BusStatus, _width: u8) {
        self.write_data(value);
    }

    fn acknowledge(&mut self) -> u16 {
        self.read_data()
    }
}

/// Returns the core state without the bus bridge, for a comparison of two runs.
pub(super) fn core_state(cpu: &NecVx0) -> NecVx0 {
    let mut copy = cpu.clone();
    copy.bus_bridge = BusBridge::new();
    copy
}

/// Runs `clocks` clocks through the direct host.
pub(super) fn run_direct(cpu: &mut NecVx0, host: &mut DirectHost, clocks: u64) {
    for clock in 0..clocks {
        host.clock = clock;
        if host.interrupts.nmi(clock) {
            host.interrupts.nmi_taken = true;
            host.interrupts.nmi_acknowledges += 1;
            cpu.set_nmi_line(true);
            cpu.set_nmi_line(false);
        }
        cpu.clock(host);
    }
}

/// Runs `run_for` up to cycle `total` like the machine loop in budget slices of `slice`
/// clocks: a halted CPU skips the time to the next interrupt event. Returns the number of
/// skipped halted slices.
pub(super) fn run_like_machine(cpu: &mut NecVx0, bus: &mut TestBus, total: u64, slice: u64) -> u64 {
    let mut halted_slices = 0;
    while bus.cycle < total {
        let current = bus.cycle;
        let slice_end = if cpu.halted() {
            bus.interrupts
                .next_event(current)
                .unwrap_or(total)
                .clamp(current + 1, total)
        } else {
            current.saturating_add(slice).min(total)
        };
        let ran = cpu.run_for(slice_end - current, bus);
        assert!(ran <= slice_end - current, "budget overrun without a yield");
        assert_eq!(bus.cycle, current + ran);
        if ran == 0 && bus.cycle < slice_end {
            halted_slices += 1;
            bus.cycle = slice_end;
        }
    }
    cpu.run_for(0, bus);
    halted_slices
}

/// Runs slices of `slice` clocks until `done` holds. Fails when `LONG_RUN` clocks or
/// `LONG_RUN` slices pass first.
pub(super) fn run_until(
    cpu: &mut NecVx0,
    bus: &mut TestBus,
    slice: u64,
    mut done: impl FnMut(&NecVx0, &TestBus) -> bool,
) {
    let limit = bus.cycle + LONG_RUN;
    for _ in 0..LONG_RUN {
        if done(cpu, bus) {
            return;
        }
        assert!(bus.cycle < limit, "no end within {LONG_RUN} clocks");
        cpu.run_for(slice, bus);
    }
    panic!("no end within {LONG_RUN} runs");
}

/// Runs until the CPU halts without a wake up and returns the clocks run.
pub(super) fn run_to_halt(cpu: &mut NecVx0, bus: &mut TestBus) -> u64 {
    let ran = cpu.run_for(LONG_RUN, bus);
    assert!(cpu.halted(), "the program halts");
    ran
}

/// Creates a CPU with the test stack and a bus with `program` at `CODE_SEGMENT:0000`, the
/// handlers, the redirect targets, the far routine and the interrupt vectors.
pub(super) fn setup(model: NecVx0Model, program: &[u8]) -> (NecVx0, TestBus) {
    let mut bus = TestBus::new();
    bus.put(usize::from(CODE_SEGMENT) << 4, program);
    bus.put(usize::from(HANDLER_SEGMENT) << 4, &HANDLER_CODE);
    bus.put(usize::from(RETURN_HANDLER_SEGMENT) << 4, &[0xCF]);
    bus.put(
        usize::from(SECOND_HANDLER_SEGMENT) << 4,
        &[0xB8, 0x78, 0x56, 0xF4],
    );
    bus.put(usize::from(TARGET_SEGMENT) << 4, &TARGET_CODE);
    bus.put(
        usize::from(INCREMENT_TARGET_SEGMENT) << 4,
        &[0x40, 0x40, 0xF4],
    );
    bus.put(usize::from(ADD_TARGET_SEGMENT) << 4, &[0x04, 0x00, 0xF4]);
    bus.put(usize::from(ROUTINE_SEGMENT) << 4, &[0xEE, 0xCB]);
    for vector in [1, 2, IRQ_VECTOR] {
        bus.set_vector(vector, HANDLER_SEGMENT);
    }
    bus.set_vector(SECOND_IRQ_VECTOR, SECOND_HANDLER_SEGMENT);
    let mut cpu = NecVx0::new(model);
    cpu.set_ss(STACK_SEGMENT);
    cpu.set_sp(STACK_POINTER);
    cpu.set_ds(0);
    cpu.set_es(0);
    common::Cpu::set_flags(&mut cpu, 0);
    cpu.set_cs(CODE_SEGMENT);
    cpu.set_ip(0);
    (cpu, bus)
}

/// Returns the word at `segment:offset`.
pub(super) fn word_at(bus: &TestBus, segment: u16, offset: u16) -> u16 {
    let address = (usize::from(segment) << 4) + usize::from(offset);
    u16::from_le_bytes([bus.memory[address], bus.memory[address + 1]])
}

/// Returns the word at the top of the stack.
pub(super) fn stack_top(cpu: &NecVx0, bus: &TestBus) -> u16 {
    word_at(bus, cpu.ss(), cpu.sp())
}

/// Asserts equal access logs and reports the first difference.
pub(super) fn assert_same_accesses(actual: &[Access], expected: &[Access], context: &str) {
    let first_difference = actual
        .iter()
        .zip(expected)
        .position(|(left, right)| left != right)
        .unwrap_or(actual.len().min(expected.len()));
    assert!(
        actual.len() == expected.len() && first_difference == actual.len(),
        "{context}: accesses differ at {first_difference}: {:?} and {:?}",
        &actual[first_difference.saturating_sub(2)..(first_difference + 2).min(actual.len())],
        &expected[first_difference.saturating_sub(2)..(first_difference + 2).min(expected.len())],
    );
}

/// Asserts that the run through `run_for` and the direct run end in the same state. The access
/// log of the run through `run_for` may end with the access of a bus cycle that the direct
/// host completes only after its wait states.
pub(super) fn assert_same_runs(
    cpu: &NecVx0,
    bus: &TestBus,
    direct: &NecVx0,
    host: &DirectHost,
    context: &str,
) {
    assert_eq!(cpu.cycle_count(), bus.cycle, "{context}: clock count");
    assert_eq!(core_state(cpu), core_state(direct), "{context}");
    assert!(bus.memory == host.memory, "{context}: memory");
    let completed = host.accesses.len().min(bus.accesses.len());
    assert_same_accesses(&bus.accesses[..completed], &host.accesses, context);
    for access in &bus.accesses[completed..] {
        assert!(
            host.active && host.first_t3 == Some(access.cycle),
            "{context}: {access:?} belongs to no bus cycle in its wait states"
        );
    }
    assert_eq!(
        bus.interrupts.acknowledge_cycles, host.interrupts.acknowledge_cycles,
        "{context}"
    );
}

/// Asserts that no byte of the next instruction is taken and no interrupt has started.
pub(super) fn assert_nothing_started(cpu: &NecVx0, context: &str) {
    assert!(cpu.instruction_boundary(), "{context}");
    assert!(!cpu.interrupt_entry, "{context}: no interrupt entry");
}

/// Returns true when an instruction or interrupt sequence is in progress.
pub(super) fn instruction_in_progress(cpu: &NecVx0) -> bool {
    !cpu.instruction_boundary()
}

/// Returns true while the hardware interrupt sequence runs.
pub(super) fn interrupt_sequence_in_progress(cpu: &NecVx0) -> bool {
    instruction_in_progress(cpu) && cpu.interrupt_entry
}

/// Returns the opcode of the instruction in progress.
pub(super) fn opcode_in_progress(cpu: &NecVx0) -> Option<u8> {
    (instruction_in_progress(cpu) && !cpu.interrupt_entry).then_some(cpu.opcode)
}

/// Returns true inside a chain of prefixes.
pub(super) fn inside_prefix_chain(cpu: &NecVx0) -> bool {
    cpu.prefix_count > 0
}

/// Returns the T-state of the next clock of the bus.
pub(super) fn bus_state(cpu: &NecVx0) -> TState {
    cpu.t_state
}

/// T-states that a run can end in. A bus cycle leaves T1 in the clock that starts it.
pub(super) const STOP_STATES: [TState; 5] = [
    TState::TIdle,
    TState::T2,
    TState::T3,
    TState::TWait,
    TState::T4,
];

/// CPU generation that the core reports.
pub(super) const CPU_TYPE: common::CpuType = common::CpuType::V30;

/// Segment of the interrupt handler that increments the word at 0600h and returns.
pub(super) const COUNTER_HANDLER_SEGMENT: u16 = 0x3300;

/// Program whose first instruction never ends with a high BUSY input: POLL.
pub(super) const NEVER_ENDING_INSTRUCTION: &[u8] = &[0x9B, 0xF4];

/// Programs with the longest instructions that end: REPE CMPSW with CX = FFFFh and ADD4S with
/// CL = 0.
pub(super) const LONGEST_INSTRUCTIONS: [&[u8]; 2] = [
    &[0xB9, 0xFF, 0xFF, 0xF3, 0xA7, 0xF4],
    &[0xB1, 0x00, 0x0F, 0x20, 0xF4],
];

/// Sets the BUSY input, which POLL polls.
pub(super) fn set_test_input(cpu: &mut NecVx0, high: bool) {
    cpu.set_busy_pin(high);
}
