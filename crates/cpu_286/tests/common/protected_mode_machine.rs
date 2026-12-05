//! Flat 16 MiB host, descriptor and gate builders and the machine runner of the protected mode
//! functional tests.
//!
//! A protected mode machine holds an interrupt table whose exception gates lead to a conforming
//! ring 0 code segment. A fault at CPL 0 or CPL 3 then runs its handler at the same privilege
//! level, [PRM] INT. A run to a fault ends with the last word of the interrupt delivery and
//! reads the frame of the delivery from the stack.

#![allow(dead_code)]

use core::ops::Range;

use cpu_286::{
    BusStatus, CACHE_BANK_COUNT, CS_CACHE, CpuState, CycleSnapshot, DS_CACHE, DescriptorCache,
    ES_CACHE, GDTR_CACHE, Host, IDTR_CACHE, Intel286, LDTR_CACHE, SS_CACHE, TR_CACHE, TState,
};

/// Size of the 24-bit physical address space.
pub const MEMORY_SIZE: usize = 0x0100_0000;
/// Mask of the 24 physical address lines.
pub const ADDRESS_MASK: u32 = 0x00FF_FFFF;
/// Clock budget of a test program.
pub const CLOCK_BUDGET: usize = 20_000;
/// Clocks of a RESET pulse, the minimum of [HRM87] p.3-67.
pub const RESET_PULSE_CLOCKS: u64 = 16;
/// Size of the code queue in bytes.
pub const CODE_QUEUE_SIZE: u8 = 6;

/// Base of the global descriptor table.
pub const GDT_BASE: u32 = 0x8_0000;
/// Number of entries of the global descriptor table.
pub const GDT_ENTRIES: u16 = 16;
/// Base of the interrupt descriptor table.
pub const IDT_BASE: u32 = 0x9_0000;
/// Number of entries of the interrupt descriptor table.
pub const IDT_ENTRIES: u16 = 256;
/// Base of the ring 0 code segment.
pub const CODE_BASE: u32 = 0x5_0000;
/// Base of the data segments.
pub const DATA_BASE: u32 = 0x1_0000;
/// Base of the ring 0 stack segment.
pub const STACK_BASE: u32 = 0x2_0000;
/// Base of the ring 3 code segment.
pub const RING3_CODE_BASE: u32 = 0x6_0000;
/// Base of the ring 3 stack segment.
pub const RING3_STACK_BASE: u32 = 0x3_0000;
/// Base of the task state segment.
pub const TSS_BASE: u32 = 0x7_0000;
/// Base of the conforming code segment of the exception handlers.
pub const HANDLER_BASE: u32 = 0xA_0000;

/// Ring 0 code selector, GDT index 1.
pub const CODE_SELECTOR: u16 = 0x0008;
/// Ring 0 data selector, GDT index 2.
pub const DATA_SELECTOR: u16 = 0x0010;
/// Ring 0 stack selector, GDT index 3.
pub const STACK_SELECTOR: u16 = 0x0018;
/// Free selector for the descriptor under test, GDT index 4.
pub const TEST_SELECTOR: u16 = 0x0020;
/// Ring 3 code selector with RPL 3, GDT index 5.
pub const RING3_CODE_SELECTOR: u16 = 0x002B;
/// Ring 3 data selector with RPL 3, GDT index 6.
pub const RING3_DATA_SELECTOR: u16 = 0x0033;
/// Ring 3 stack selector with RPL 3, GDT index 7.
pub const RING3_STACK_SELECTOR: u16 = 0x003B;
/// Second free selector, GDT index 8.
pub const SECOND_TEST_SELECTOR: u16 = 0x0040;
/// Selector of the conforming code segment of the exception handlers, GDT index 9.
pub const HANDLER_SELECTOR: u16 = 0x0048;
/// Selector beyond the GDT limit.
pub const OUTSIDE_SELECTOR: u16 = GDT_ENTRIES * 8;

/// Access rights of a present ring 0 code segment, readable and accessed.
pub const CODE_RIGHTS: u8 = 0x9B;
/// Access rights of a present ring 0 data segment, writable and accessed.
pub const DATA_RIGHTS: u8 = 0x93;
/// Access rights of a present ring 3 code segment, readable and accessed.
pub const RING3_CODE_RIGHTS: u8 = 0xFB;
/// Access rights of a present ring 3 data segment, writable and accessed.
pub const RING3_DATA_RIGHTS: u8 = 0xF3;
/// Access rights of a present ring 0 conforming code segment, readable and accessed.
pub const CONFORMING_CODE_RIGHTS: u8 = 0x9F;

/// Gate type of a call gate.
pub const CALL_GATE: u8 = 0x04;
/// Gate type of a task gate.
pub const TASK_GATE: u8 = 0x05;
/// Gate type of an interrupt gate.
pub const INTERRUPT_GATE: u8 = 0x06;
/// Gate type of a trap gate.
pub const TRAP_GATE: u8 = 0x07;

/// Offset of the SP of level 0 in the task state segment. The SS of the level follows it.
pub const TSS_STACK_OFFSET: u32 = 2;

/// Offset of the first instruction in the code segment.
pub const PROGRAM_OFFSET: u16 = 0x0100;
/// Stack pointer of a test state.
pub const STACK_POINTER: u16 = 0xFFF0;
/// Flags of a test state: bit 1 set.
pub const INITIAL_FLAGS: u16 = 0x0002;
/// Machine status word in protected mode: the reserved bits read as ones and PE set.
pub const PROTECTED_MACHINE_STATUS: u16 = 0xFFF1;
/// Machine status word in real mode.
pub const REAL_MACHINE_STATUS: u16 = 0xFFF0;

/// Zero flag.
pub const ZERO_FLAG: u16 = 1 << 6;
/// Trap flag.
pub const TRAP_FLAG: u16 = 1 << 8;
/// Interrupt flag.
pub const INTERRUPT_FLAG: u16 = 1 << 9;
/// I/O privilege level field of the flags.
pub const IOPL_FIELD: u16 = 3 << 12;
/// Nested task flag.
pub const NESTED_TASK_FLAG: u16 = 1 << 14;

/// HLT.
pub const HALT: u8 = 0xF4;
/// Microcode entry of HLT.
pub const HALT_ENTRY: u16 = 0x26D;
/// Microcode words that enter the protected mode interrupt delivery: the exceptions, INT n and
/// INT 3 with INTO.
pub const DELIVERY_ENTRY_WORDS: [u16; 3] = [0x53C, 0x53D, 0x53E];
/// Microcode words with the RNI of the protected mode interrupt delivery through an interrupt
/// or trap gate: the exception path and the path of INT n, INT 3 and INTO.
pub const DELIVERY_END_WORDS: [u16; 2] = [0x55E, 0x566];
/// A1 of a halt cycle: high for HLT, low for the shutdown, [PRM] p.11-7.
pub const HALT_ADDRESS_A1: u32 = 1 << 1;

/// Divide error exception.
pub const DIVIDE_ERROR: u16 = 0;
/// Single step trap.
pub const SINGLE_STEP: u16 = 1;
/// Non-maskable interrupt.
pub const NMI_VECTOR: u16 = 2;
/// Breakpoint exception, INT 3.
pub const BREAKPOINT: u16 = 3;
/// Overflow exception, INTO.
pub const OVERFLOW: u16 = 4;
/// Invalid opcode exception.
pub const INVALID_OPCODE: u16 = 6;
/// Processor extension not available exception.
pub const EXTENSION_NOT_AVAILABLE: u16 = 7;
/// Double fault exception.
pub const DOUBLE_FAULT: u16 = 8;
/// Invalid task state segment exception.
pub const INVALID_TSS: u16 = 10;
/// Segment not present exception.
pub const NOT_PRESENT: u16 = 11;
/// Stack exception.
pub const STACK_FAULT: u16 = 12;
/// General protection exception.
pub const GENERAL_PROTECTION: u16 = 13;
/// Number of the exception vectors that a protected mode machine installs gates for.
pub const EXCEPTION_VECTORS: u16 = 17;

/// IDT bit of an error code: the selector names an interrupt table entry, [PRM] p.9-13.
pub const ERROR_CODE_IDT: u16 = 1 << 1;
/// EXT bit of an error code: an event outside the program caused the exception, [PRM] p.9-13.
pub const ERROR_CODE_EXT: u16 = 1 << 0;

/// Returns the offset of the handler of an exception vector in the handler code segment.
pub fn handler_offset(vector: u16) -> u16 {
    0x1000 + vector * 0x10
}

/// Returns the error code of an interrupt table entry: the entry offset with the IDT bit.
pub fn interrupt_table_error_code(vector: u16) -> u16 {
    vector * 8 + ERROR_CODE_IDT
}

/// One bus write: address, data, status and BHE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Write {
    /// Address of the write.
    pub address: u32,
    /// Data of the write.
    pub value: u16,
    /// Status of the write cycle.
    pub status: BusStatus,
    /// BHE of the write cycle.
    pub bhe_active: bool,
}

/// Input pin levels by clock number. Clock 0 is the first clock that the bus sees.
#[derive(Debug, Clone, Default)]
pub struct PinSchedule {
    /// Clocks with RESET high.
    pub reset: Vec<Range<u64>>,
    /// Clocks with READY# inactive.
    pub not_ready: Vec<Range<u64>>,
    /// Clock from which INTR is high until an interrupt acknowledge cycle starts.
    pub interrupt_request_from: Option<u64>,
    /// Clocks with NMI high.
    pub nmi: Vec<Range<u64>>,
    /// Clocks with HOLD high.
    pub hold: Vec<Range<u64>>,
}

/// Returns true when a clock lies in one of the ranges.
fn in_ranges(ranges: &[Range<u64>], clock: u64) -> bool {
    ranges.iter().any(|range| range.contains(&clock))
}

/// Host with 16 MiB of RAM, I/O reads of FF, the input pins of a schedule and a record of every
/// write, memory read, halt cycle and interrupt acknowledge cycle.
pub struct FlatBus {
    /// Memory bytes.
    pub memory: Vec<u8>,
    /// Every write cycle in order.
    pub writes: Vec<Write>,
    /// Address of every memory read cycle in order.
    pub memory_reads: Vec<u32>,
    /// Address of every halt and shutdown cycle in order.
    pub halt_cycles: Vec<u32>,
    /// True after a halt cycle started.
    pub halted: bool,
    /// Input pin levels.
    pub pins: PinSchedule,
    /// Number of the current clock.
    pub clock: u64,
    /// Vector that the second interrupt acknowledge cycle reads on D7-D0.
    pub interrupt_vector: u8,
    /// Clock of the Ts of every interrupt acknowledge cycle in order.
    pub interrupt_acknowledges: Vec<u64>,
}

impl FlatBus {
    /// Returns a bus with cleared memory.
    pub fn new() -> Self {
        Self {
            memory: vec![0; MEMORY_SIZE],
            writes: Vec::new(),
            memory_reads: Vec::new(),
            halt_cycles: Vec::new(),
            halted: false,
            pins: PinSchedule::default(),
            clock: 0,
            interrupt_vector: 0,
            interrupt_acknowledges: Vec::new(),
        }
    }

    /// Copies bytes to a physical address.
    pub fn place(&mut self, address: u32, bytes: &[u8]) {
        let start = address as usize;
        self.memory[start..start + bytes.len()].copy_from_slice(bytes);
    }

    /// Writes a word to a physical address.
    pub fn place_word(&mut self, address: u32, value: u16) {
        self.place(address, &value.to_le_bytes());
    }

    /// Returns the word at a physical address.
    pub fn word(&self, address: u32) -> u16 {
        let start = address as usize;
        u16::from_le_bytes([self.memory[start], self.memory[start + 1]])
    }

    /// Writes a segment descriptor into the GDT.
    pub fn descriptor(&mut self, selector: u16, base: u32, limit: u16, rights: u8) {
        let address = GDT_BASE + u32::from(selector & !7);
        let [limit_low, limit_high] = limit.to_le_bytes();
        let [base_low, base_middle, base_high, _] = base.to_le_bytes();
        self.place(
            address,
            &[
                limit_low,
                limit_high,
                base_low,
                base_middle,
                base_high,
                rights,
                0,
                0,
            ],
        );
    }

    /// Writes a present gate of a type and a DPL into the IDT entry of a vector.
    pub fn gate(&mut self, vector: u16, gate_type: u8, privilege: u8, selector: u16, offset: u16) {
        self.gate_rights(
            vector,
            0x80 | (privilege << 5) | gate_type,
            selector,
            offset,
        );
    }

    /// Writes a gate with an access rights byte into the IDT entry of a vector.
    pub fn gate_rights(&mut self, vector: u16, rights: u8, selector: u16, offset: u16) {
        let [offset_low, offset_high] = offset.to_le_bytes();
        let [selector_low, selector_high] = selector.to_le_bytes();
        self.place(
            IDT_BASE + u32::from(vector) * 8,
            &[
                offset_low,
                offset_high,
                selector_low,
                selector_high,
                0,
                rights,
                0,
                0,
            ],
        );
    }

    /// Writes a present call gate of a DPL with a target and a parameter word count into the
    /// GDT entry of a selector.
    pub fn call_gate(&mut self, selector: u16, privilege: u8, target: (u16, u16), word_count: u8) {
        self.call_gate_rights(
            selector,
            0x80 | (privilege << 5) | CALL_GATE,
            target,
            word_count,
        );
    }

    /// Writes a call gate with an access rights byte, a target selector and offset and a
    /// parameter word count into the GDT entry of a selector.
    pub fn call_gate_rights(
        &mut self,
        selector: u16,
        rights: u8,
        (target_selector, target_offset): (u16, u16),
        word_count: u8,
    ) {
        let [offset_low, offset_high] = target_offset.to_le_bytes();
        let [selector_low, selector_high] = target_selector.to_le_bytes();
        self.place(
            GDT_BASE + u32::from(selector & !7),
            &[
                offset_low,
                offset_high,
                selector_low,
                selector_high,
                word_count,
                rights,
                0,
                0,
            ],
        );
    }

    /// Writes the stack selector and the stack pointer of a privilege level into the task
    /// state segment, [PRM] p.8-3.
    pub fn task_stack(&mut self, privilege: u8, selector: u16, stack_pointer: u16) {
        let slot = TSS_BASE + TSS_STACK_OFFSET + 4 * u32::from(privilege);
        self.place_word(slot, stack_pointer);
        self.place_word(slot + 2, selector);
    }

    /// Returns the access rights byte of a GDT descriptor.
    pub fn rights(&self, selector: u16) -> u8 {
        self.memory[(GDT_BASE + u32::from(selector & !7) + 5) as usize]
    }

    /// Returns the memory writes.
    pub fn memory_writes(&self) -> Vec<Write> {
        self.writes
            .iter()
            .copied()
            .filter(|write| write.status == BusStatus::MemoryWrite)
            .collect()
    }

    /// Returns the I/O writes.
    pub fn io_writes(&self) -> Vec<Write> {
        self.writes
            .iter()
            .copied()
            .filter(|write| write.status == BusStatus::IoWrite)
            .collect()
    }

    /// Returns true after a shutdown cycle: a halt cycle with A1 low.
    pub fn shut_down(&self) -> bool {
        self.halt_cycles
            .iter()
            .any(|address| address & HALT_ADDRESS_A1 == 0)
    }
}

impl Host for FlatBus {
    fn reset_active(&mut self) -> bool {
        in_ranges(&self.pins.reset, self.clock)
    }

    fn start_cycle(&mut self, address: u32, status: BusStatus, _bhe_active: bool) {
        if status == BusStatus::HaltOrShutdown {
            self.halted = true;
            self.halt_cycles.push(address);
        }
        if status == BusStatus::InterruptAcknowledge {
            self.interrupt_acknowledges.push(self.clock);
            self.pins.interrupt_request_from = None;
        }
    }

    fn ready_active(&mut self) -> bool {
        !in_ranges(&self.pins.not_ready, self.clock)
    }

    /// Returns the vector with a high byte of FF in an interrupt acknowledge cycle.
    fn read(&mut self, address: u32, status: BusStatus, _bhe_active: bool) -> u16 {
        if matches!(status, BusStatus::IoRead) {
            return 0xFFFF;
        }
        if matches!(status, BusStatus::InterruptAcknowledge) {
            return 0xFF00 | u16::from(self.interrupt_vector);
        }
        if matches!(status, BusStatus::MemoryRead) {
            self.memory_reads.push(address);
        }
        let even = (address & ADDRESS_MASK & !1) as usize;
        u16::from_le_bytes([self.memory[even], self.memory[even + 1]])
    }

    fn write(&mut self, address: u32, value: u16, status: BusStatus, bhe_active: bool) {
        self.writes.push(Write {
            address,
            value,
            status,
            bhe_active,
        });
        if matches!(status, BusStatus::IoWrite) {
            return;
        }
        let address = (address & ADDRESS_MASK) as usize;
        let [low, high] = value.to_le_bytes();
        if address & 1 == 0 {
            self.memory[address] = low;
            if bhe_active {
                self.memory[address + 1] = high;
            }
        } else {
            self.memory[address] = high;
        }
    }

    fn busy_active(&mut self) -> bool {
        false
    }

    fn error_active(&mut self) -> bool {
        false
    }

    fn interrupt_request(&mut self) -> bool {
        self.pins
            .interrupt_request_from
            .is_some_and(|clock| self.clock >= clock)
    }

    fn nmi_active(&mut self) -> bool {
        in_ranges(&self.pins.nmi, self.clock)
    }

    fn hold_request(&mut self) -> bool {
        in_ranges(&self.pins.hold, self.clock)
    }

    fn tick(&mut self) {
        self.clock += 1;
    }
}

/// Returns the cache of a descriptor.
pub fn cache(base: u32, limit: u16, rights: u8) -> DescriptorCache {
    DescriptorCache {
        base,
        limit,
        access_rights: rights,
    }
}

/// Frame of an interrupt delivery on the stack of the handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    /// State at the end of the delivery.
    pub state: CpuState,
    /// Pushed IP.
    pub ip: u16,
    /// Pushed CS.
    pub cs: u16,
    /// Pushed FLAGS.
    pub flags: u16,
    /// Stack pointer before the pushes of the delivery.
    pub stack_pointer: u16,
}

/// Core, host and the result of a run.
pub struct Machine {
    /// The core.
    pub cpu: Intel286,
    /// The host.
    pub bus: FlatBus,
    /// Start state of the run.
    pub state: CpuState,
    /// Microcode addresses of the run without repeats.
    pub trace: Vec<u16>,
    /// Number of writes before the first word of an interrupt delivery.
    pub writes_before_delivery: Option<usize>,
    /// Pins of every clock of the run.
    pub snapshots: Vec<CycleSnapshot>,
}

impl Machine {
    /// Returns a protected mode machine at CPL 0 with the GDT of the tests: null, ring 0 code,
    /// data and stack, a free entry, ring 3 code, data and stack, a free entry and the
    /// conforming handler code. The IDT holds interrupt gates of DPL 0 for the exception
    /// vectors to the handlers. The TSS cache names TSS_BASE. The program is placed at the
    /// program offset of the code segment.
    pub fn protected(program: &[u8]) -> Self {
        let mut bus = FlatBus::new();
        bus.descriptor(CODE_SELECTOR, CODE_BASE, 0xFFFF, CODE_RIGHTS);
        bus.descriptor(DATA_SELECTOR, DATA_BASE, 0xFFFF, DATA_RIGHTS);
        bus.descriptor(STACK_SELECTOR, STACK_BASE, 0xFFFF, DATA_RIGHTS);
        bus.descriptor(
            RING3_CODE_SELECTOR,
            RING3_CODE_BASE,
            0xFFFF,
            RING3_CODE_RIGHTS,
        );
        bus.descriptor(RING3_DATA_SELECTOR, DATA_BASE, 0xFFFF, RING3_DATA_RIGHTS);
        bus.descriptor(
            RING3_STACK_SELECTOR,
            RING3_STACK_BASE,
            0xFFFF,
            RING3_DATA_RIGHTS,
        );
        bus.descriptor(
            HANDLER_SELECTOR,
            HANDLER_BASE,
            0xFFFF,
            CONFORMING_CODE_RIGHTS,
        );
        for vector in 0..EXCEPTION_VECTORS {
            bus.gate(
                vector,
                INTERRUPT_GATE,
                0,
                HANDLER_SELECTOR,
                handler_offset(vector),
            );
        }
        bus.place(CODE_BASE + u32::from(PROGRAM_OFFSET), program);
        let mut caches = [DescriptorCache::default(); CACHE_BANK_COUNT];
        caches[ES_CACHE] = cache(DATA_BASE, 0xFFFF, DATA_RIGHTS);
        caches[CS_CACHE] = cache(CODE_BASE, 0xFFFF, CODE_RIGHTS);
        caches[SS_CACHE] = cache(STACK_BASE, 0xFFFF, DATA_RIGHTS);
        caches[DS_CACHE] = cache(DATA_BASE, 0xFFFF, DATA_RIGHTS);
        caches[GDTR_CACHE] = cache(GDT_BASE, GDT_ENTRIES * 8 - 1, 0);
        caches[IDTR_CACHE] = cache(IDT_BASE, IDT_ENTRIES * 8 - 1, 0);
        caches[LDTR_CACHE] = cache(0, 0, 0);
        caches[TR_CACHE] = cache(TSS_BASE, 43, 0x83);
        let state = CpuState {
            es: DATA_SELECTOR,
            cs: CODE_SELECTOR,
            ss: STACK_SELECTOR,
            ds: DATA_SELECTOR,
            sp: STACK_POINTER,
            ip: PROGRAM_OFFSET,
            flags: INITIAL_FLAGS,
            msw: PROTECTED_MACHINE_STATUS,
            caches,
            ..CpuState::default()
        };
        Self {
            cpu: Intel286::new(),
            bus,
            state,
            trace: Vec::new(),
            writes_before_delivery: None,
            snapshots: Vec::new(),
        }
    }

    /// Returns a protected mode machine at CPL 3 with the ring 3 code, data and stack
    /// segments. The program is placed at the program offset of the ring 3 code segment.
    pub fn ring3(program: &[u8]) -> Self {
        let mut machine = Self::protected(&[]);
        machine
            .bus
            .place(RING3_CODE_BASE + u32::from(PROGRAM_OFFSET), program);
        let state = &mut machine.state;
        state.cs = RING3_CODE_SELECTOR;
        state.ss = RING3_STACK_SELECTOR;
        state.ds = RING3_DATA_SELECTOR;
        state.es = RING3_DATA_SELECTOR;
        state.cpl = 3;
        state.caches[CS_CACHE] = cache(RING3_CODE_BASE, 0xFFFF, RING3_CODE_RIGHTS);
        state.caches[SS_CACHE] = cache(RING3_STACK_BASE, 0xFFFF, RING3_DATA_RIGHTS);
        state.caches[DS_CACHE] = cache(DATA_BASE, 0xFFFF, RING3_DATA_RIGHTS);
        state.caches[ES_CACHE] = cache(DATA_BASE, 0xFFFF, RING3_DATA_RIGHTS);
        machine
    }

    /// Returns a real mode machine with CS 1000, SS 3000, SP 1000 and the program at CS:0050.
    pub fn real(program: &[u8]) -> Self {
        let mut bus = FlatBus::new();
        bus.place(0x1_0050, program);
        let state = CpuState {
            cs: 0x1000,
            ip: 0x0050,
            ss: 0x3000,
            sp: 0x1000,
            flags: INITIAL_FLAGS,
            msw: REAL_MACHINE_STATUS,
            ..CpuState::default()
        }
        .with_real_mode_caches();
        Self {
            cpu: Intel286::new(),
            bus,
            state,
            trace: Vec::new(),
            writes_before_delivery: None,
            snapshots: Vec::new(),
        }
    }

    /// Loads the state and runs until the core halts, stops or uses the clock budget. Returns
    /// the final state.
    pub fn run(&mut self) -> CpuState {
        self.run_until(&[])
    }

    /// Loads the state and runs until the core halts, stops, runs one of the microcode words
    /// `end_words` or uses the clock budget. Returns the final state.
    pub fn run_until(&mut self, end_words: &[u16]) -> CpuState {
        self.cpu.load_state(&self.state);
        for _ in 0..CLOCK_BUDGET {
            let snapshot = self.clock();
            if let Some(address) = snapshot.microcode_address {
                if self.trace.last() != Some(&address) {
                    self.trace.push(address);
                }
                if self.writes_before_delivery.is_none() && DELIVERY_ENTRY_WORDS.contains(&address)
                {
                    self.writes_before_delivery = Some(self.bus.writes.len());
                }
                if end_words.contains(&address) {
                    break;
                }
            }
            if self.cpu.stop_reason().is_some() || self.bus.halted {
                break;
            }
        }
        self.cpu.state()
    }

    /// Loads the state and runs a number of clocks without a stop at a halt cycle. Returns the
    /// final state.
    pub fn run_for(&mut self, clocks: usize) -> CpuState {
        self.cpu.load_state(&self.state);
        for _ in 0..clocks {
            let snapshot = self.clock();
            if let Some(address) = snapshot.microcode_address
                && self.trace.last() != Some(&address)
            {
                self.trace.push(address);
            }
            if self.cpu.stop_reason().is_some() {
                break;
            }
        }
        self.cpu.state()
    }

    /// Runs one clock, records its snapshot and asserts that the code queue holds at most its
    /// size. Returns the snapshot.
    fn clock(&mut self) -> CycleSnapshot {
        let snapshot = self.cpu.clock_with_snapshot(&mut self.bus);
        assert!(
            snapshot.queue_length <= CODE_QUEUE_SIZE,
            "code queue overrun at clock {}",
            self.snapshots.len()
        );
        self.snapshots.push(snapshot);
        snapshot
    }

    /// Returns the clocks of the Ts of the bus cycles with a status.
    pub fn cycle_starts(&self, status: BusStatus) -> Vec<usize> {
        self.snapshots
            .iter()
            .enumerate()
            .filter(|(_, snapshot)| {
                snapshot.t_state == TState::Ts && snapshot.bus_status == status.pins()
            })
            .map(|(clock, _)| clock)
            .collect()
    }

    /// Returns the last microcode addresses of the run.
    pub fn tail(&self) -> String {
        let start = self.trace.len().saturating_sub(48);
        self.trace[start..]
            .iter()
            .map(|address| format!("{address:03X}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Runs and asserts that the program reaches its HLT without a stop. Returns the state.
    pub fn run_to_halt(&mut self) -> CpuState {
        let state = self.run();
        assert_eq!(self.cpu.stop_reason(), None, "trace {}", self.tail());
        assert!(
            self.bus.halted,
            "the program does not reach its HLT, trace {}",
            self.tail()
        );
        assert!(!self.bus.shut_down(), "shutdown, trace {}", self.tail());
        state
    }

    /// Runs a ring 3 program to its final HLT, which raises #GP(0) at CPL 3, [PRM] HLT.
    /// Returns the delivery of the fault.
    pub fn run_to_ring3_halt(&mut self) -> Fault {
        let fault = self.run_to_fault(GENERAL_PROTECTION, Some(0));
        assert!(self.trace.contains(&HALT_ENTRY), "trace {}", self.tail());
        fault
    }

    /// Runs until the end of an interrupt delivery to the handler of an exception vector in the
    /// handler code segment and asserts the error code on top of its frame. Returns the
    /// delivery.
    pub fn run_to_fault(&mut self, vector: u16, error_code: Option<u16>) -> Fault {
        let fault = self.run_to_delivery(HANDLER_SELECTOR, handler_offset(vector), error_code);
        assert_eq!(
            fault.state.cs & 3,
            fault.cs & 3,
            "the handler runs at the privilege level of the fault, trace {}",
            self.tail()
        );
        fault
    }

    /// Runs until the end of an interrupt delivery and asserts the handler CS index, the
    /// handler IP and the error code on top of the frame. Returns the delivery.
    pub fn run_to_delivery(
        &mut self,
        handler_selector: u16,
        handler_offset: u16,
        error_code: Option<u16>,
    ) -> Fault {
        let state = self.run_until(&DELIVERY_END_WORDS);
        assert_eq!(self.cpu.stop_reason(), None, "trace {}", self.tail());
        assert!(!self.bus.halted, "halt cycle, trace {}", self.tail());
        assert_eq!(
            (state.cs & !3, state.ip),
            (handler_selector, handler_offset),
            "handler, trace {}",
            self.tail()
        );
        let mut top = state.caches[SS_CACHE].base + u32::from(state.sp);
        let mut frame_size = 6;
        if let Some(code) = error_code {
            assert_eq!(
                self.bus.word(top),
                code,
                "error code, trace {}",
                self.tail()
            );
            top += 2;
            frame_size += 2;
        }
        Fault {
            state,
            ip: self.bus.word(top),
            cs: self.bus.word(top + 2),
            flags: self.bus.word(top + 4),
            stack_pointer: state.sp.wrapping_add(frame_size),
        }
    }

    /// Returns the writes of the run before the first word of an interrupt delivery.
    pub fn writes_before_delivery(&self) -> Vec<Write> {
        let count = self.writes_before_delivery.unwrap_or(self.bus.writes.len());
        self.bus.writes[..count].to_vec()
    }

    /// Returns the memory writes of the run before the first word of an interrupt delivery.
    pub fn memory_writes_before_delivery(&self) -> Vec<Write> {
        self.writes_before_delivery()
            .into_iter()
            .filter(|write| write.status == BusStatus::MemoryWrite)
            .collect()
    }

    /// Returns the I/O writes of the run before the first word of an interrupt delivery.
    pub fn io_writes_before_delivery(&self) -> Vec<Write> {
        self.writes_before_delivery()
            .into_iter()
            .filter(|write| write.status == BusStatus::IoWrite)
            .collect()
    }

    /// Asserts that the segment register of a cache index and its cache keep the values of the
    /// start state.
    pub fn assert_segment_kept(&self, state: &CpuState, cache_index: usize) {
        assert_eq!(
            selector_of(state, cache_index),
            selector_of(&self.state, cache_index),
            "selector, trace {}",
            self.tail()
        );
        assert_eq!(
            state.caches[cache_index],
            self.state.caches[cache_index],
            "cache, trace {}",
            self.tail()
        );
    }
}

/// Returns the selector of the segment register of a cache index.
fn selector_of(state: &CpuState, cache_index: usize) -> u16 {
    match cache_index {
        ES_CACHE => state.es,
        CS_CACHE => state.cs,
        SS_CACHE => state.ss,
        _ => state.ds,
    }
}

/// Returns the bytes of a sequence of instruction parts.
pub fn program(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// MOV AX, imm16.
pub fn move_ax(value: u16) -> [u8; 3] {
    let [low, high] = value.to_le_bytes();
    [0xB8, low, high]
}

/// Far pointer bytes of an offset and a selector.
pub fn far_pointer(offset: u16, selector: u16) -> [u8; 4] {
    let [offset_low, offset_high] = offset.to_le_bytes();
    let [selector_low, selector_high] = selector.to_le_bytes();
    [offset_low, offset_high, selector_low, selector_high]
}

/// MOV DS, AX.
pub const MOVE_DS_AX: [u8; 2] = [0x8E, 0xD8];
/// MOV ES, AX.
pub const MOVE_ES_AX: [u8; 2] = [0x8E, 0xC0];
/// MOV SS, AX.
pub const MOVE_SS_AX: [u8; 2] = [0x8E, 0xD0];

/// Runs the machine of `build` from its state for `clocks` clocks. Then, for every clock of
/// that run, runs a new machine of `build` up to the clock, copies the complete state of its
/// core through the encoding into a fresh core and continues to `clocks`. Asserts that the
/// pins of every later clock, the writes and the final complete state equal the run without
/// the restore.
pub fn assert_restore_at_every_clock(build: impl Fn() -> Machine, clocks: usize) {
    let mut reference = build();
    reference.cpu.load_state(&reference.state);
    let snapshots: Vec<CycleSnapshot> = (0..clocks)
        .map(|_| reference.cpu.clock_with_snapshot(&mut reference.bus))
        .collect();
    assert_eq!(reference.cpu.stop_reason(), None);
    let final_state = save_state::encode_runtime_state(&reference.cpu.capture_state());
    for save_clock in 0..=clocks {
        let mut machine = build();
        machine.cpu.load_state(&machine.state);
        for _ in 0..save_clock {
            machine.cpu.clock(&mut machine.bus);
        }
        let bytes = save_state::encode_runtime_state(&machine.cpu.capture_state());
        let mut restored = Intel286::new();
        restored
            .restore_state(save_state::decode_runtime_state(&bytes, 0).unwrap())
            .unwrap();
        assert_eq!(restored, machine.cpu, "saved at clock {save_clock}");
        for (clock, expected) in snapshots.iter().enumerate().skip(save_clock) {
            let snapshot = restored.clock_with_snapshot(&mut machine.bus);
            assert_eq!(
                snapshot, *expected,
                "saved at clock {save_clock}, clock {clock}"
            );
        }
        assert!(
            save_state::encode_runtime_state(&restored.capture_state()) == final_state,
            "saved at clock {save_clock}: final state"
        );
        assert_eq!(
            machine.bus.writes, reference.bus.writes,
            "saved at clock {save_clock}: writes"
        );
    }
}

/// Returns the number of clocks of a run of the machine of `build` to its halt cycle or to
/// one of the microcode words `end_words`, plus `extra` clocks.
pub fn clocks_to_end(build: impl Fn() -> Machine, end_words: &[u16], extra: usize) -> usize {
    let mut machine = build();
    machine.run_until(end_words);
    assert_eq!(machine.cpu.stop_reason(), None, "trace {}", machine.tail());
    assert!(
        machine.snapshots.len() < CLOCK_BUDGET,
        "trace {}",
        machine.tail()
    );
    machine.snapshots.len() + extra
}
