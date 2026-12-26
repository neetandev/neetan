//! Clocked Intel 8088 and 8086 core: execution unit, instruction loader, ALU and BIU.
//!
//! The runtime is ported from `GeneratedCpu.h` of the microcoded 808X core by Daniel Balsom.
//! The microcode words are generated from the Intel microcode ROM (see
//! `microcode_generated.rs`). This module holds the operand access, the instruction loader,
//! the execution unit and the per-clock state machine of the bus interface unit.

mod alu;
mod microcode_generated;
mod redirect;
mod register_access;
mod run_control;
mod state;
#[cfg(test)]
mod test_support;

use microcode_generated::{
    INTERRUPT_GROUP, MC_COLUMNS, MC_EA_TABLE, MC_IMAGES, MC_INSTRUCTION_TABLE,
};
pub use state::Intel808xState;

use crate::{
    BusStatus, Host, PrefetchQueue, QueueReadState, Register, TState, bus_bridge::BusBridge,
};

save_state::runtime_state_enum! {
    /// CPU model selected at construction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum Intel808xModel {
        /// Intel 8086 with a 16-bit data bus and a 6-byte queue.
        I8086 = 0,
        /// Intel 8088 with an 8-bit data bus and a 4-byte queue.
        I8088 = 1,
    }
}

impl Intel808xModel {
    /// Returns the prefetch queue size of the model in bytes.
    const fn queue_size(self) -> usize {
        match self {
            Self::I8086 => 6,
            Self::I8088 => 4,
        }
    }
}

save_state::runtime_state! {
    /// ALU operation selected by the microcode. The value is the raw 5-bit operation code,
    /// codes without a named constant leave the flags untouched and yield zero.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(transparent)]
    struct AluOp(u8);
}

impl AluOp {
    /// Addition.
    const ADD: Self = Self(0x00);
    /// Bitwise or.
    const OR: Self = Self(0x01);
    /// Addition with carry.
    const ADC: Self = Self(0x02);
    /// Subtraction with borrow.
    const SBB: Self = Self(0x03);
    /// Bitwise and.
    const AND: Self = Self(0x04);
    /// Subtraction.
    const SUBT: Self = Self(0x05);
    /// Bitwise exclusive or.
    const XOR: Self = Self(0x06);
    /// Compare (subtraction without write back).
    const CMP: Self = Self(0x07);
    /// Rotate left.
    const ROL: Self = Self(0x08);
    /// Rotate right.
    const ROR: Self = Self(0x09);
    /// Rotate left through carry.
    const LRCY: Self = Self(0x0A);
    /// Rotate right through carry.
    const RRCY: Self = Self(0x0B);
    /// Shift left.
    const SHL: Self = Self(0x0C);
    /// Shift right.
    const SHR: Self = Self(0x0D);
    /// Set to minus one.
    const SETMO: Self = Self(0x0E);
    /// Arithmetic shift right.
    const SAR: Self = Self(0x0F);
    /// Pass operand through.
    const PASS: Self = Self(0x10);
    /// Operation selected from the opcode, resolved by the microcode before use.
    const XI: Self = Self(0x11);
    /// Decimal adjust after addition.
    const DAA: Self = Self(0x14);
    /// Decimal adjust after subtraction.
    const DAS: Self = Self(0x15);
    /// ASCII adjust after addition.
    const AAA: Self = Self(0x16);
    /// ASCII adjust after subtraction.
    const AAS: Self = Self(0x17);
    /// Increment.
    const INC: Self = Self(0x18);
    /// Decrement.
    const DEC: Self = Self(0x19);
    /// Ones complement.
    const COM1: Self = Self(0x1A);
    /// Twos complement.
    const NEG: Self = Self(0x1B);
    /// Increment by two without flags.
    const INC2: Self = Self(0x1C);
    /// Decrement by two without flags.
    const DEC2: Self = Self(0x1D);

    /// Converts a computed operation code. The value keeps its low eight bits.
    const fn from_bits(value: u32) -> Self {
        Self(value as u8)
    }
}

save_state::runtime_state_enum! {
    /// ALU input register, as an offset from the TMPA slot of the register file.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum AluInput {
        /// Temporary register A.
        TmpA = 0,
        /// Temporary register B.
        TmpB = 1,
        /// Temporary register C.
        TmpC = 2,
    }
}

save_state::runtime_state_enum! {
    /// Segment register selector.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum Segment {
        ES = 0,
        CS = 1,
        SS = 2,
        DS = 3,
    }
}

impl Segment {
    /// Converts the two low bits of `value`.
    const fn from_bits(value: u8) -> Self {
        match value & 3 {
            0 => Self::ES,
            1 => Self::CS,
            2 => Self::SS,
            _ => Self::DS,
        }
    }
}

save_state::runtime_state_enum! {
    /// Run state of the microcode sequencer.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum MicrocodeState {
        /// The sequencer runs one microcode word per clock.
        Running = 0,
        /// The pending microcode word waits for a byte in the queue.
        WaitingForQueueData = 1,
        /// The sequencer skips one clock.
        SingleCycleWait = 2,
    }
}

save_state::runtime_state_enum! {
    /// State of the execution unit with respect to bus transfers and halt.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum ExecutionUnitState {
        /// The execution unit runs microcode.
        Running = 0,
        /// A transfer request waits for READY of the bus cycle in progress.
        IoDelay2 = 1,
        /// A transfer request waits until the bus leaves T4.
        IoDelay1 = 2,
        /// The first bus cycle of the transfer waits for an idle bus to start.
        FirstStart = 3,
        /// The first bus cycle of the transfer runs.
        FirstDone = 4,
        /// The second bus cycle of an unaligned word transfer runs.
        SecondDone = 5,
        /// PC waits for an idle bus to rewind by the queued bytes.
        CorrectPc = 6,
        /// The execution unit waits for the next T4 clock.
        Suspend = 7,
        /// The loader decoded HLT. The halt bus cycle waits for an idle bus.
        HaltingStart = 8,
        /// The halt bus cycle has run. The CPU is halted and waits for an interrupt.
        Halted = 9,
    }
}

/// Instruction decode entry of one opcode.
#[derive(Debug, Clone, Copy)]
struct InstructionEntry {
    /// Group decode flags.
    group: u32,
    /// Word operation.
    word: bool,
    /// One extra clock before the first microcode word.
    extension_delay: bool,
    /// Microcode entry address for each ModR/M reg field value.
    entry: [u16; 8],
}

/// Effective address routine and default segment of one ModR/M byte.
#[derive(Debug, Clone, Copy)]
struct EffectiveAddressEntry {
    /// Microcode address of the EA routine.
    start_address: u16,
    /// Default segment of the operand.
    segment: Segment,
}

/// Model specific microcode image.
#[derive(Debug, Clone, Copy)]
struct Image {
    /// Dispatch id of every ROM slot.
    methods: &'static [u16; 512],
    /// Microcode address of the INTR subroutine.
    interrupt_entry: u16,
}

save_state::runtime_state! {
    /// Pending EU bus request.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    struct BusRequest {
        /// The transfer writes.
        write: bool,
        /// The transfer is an interrupt acknowledge cycle.
        acknowledge: bool,
        /// The transfer ends the instruction (RNI).
        complete: bool,
        /// Segment selector of the transfer: 0 ES, 1 no segment, 2 SS, 3 the operand segment.
        segment: u8,
        /// Update of IND after the transfer.
        index_update: u8,
    }
}

/// Dispatch id of an empty ROM slot.
const INVALID_METHOD: u16 = 0xFFFF;

/// Number of addressable microcode words.
const MICROCODE_ADDRESS_LIMIT: u16 = 8192;

/// Base slot of the general purpose registers in the register file.
const GENERAL_REGISTER_BASE: usize = 24;

/// Slot of the all-ones constant in the register file.
const ONES_REGISTER: usize = 21;

/// Group flag: memory transfer (clear for I/O).
const GROUP_MEMORY: u32 = 0x01;
/// Group flag: the EA routine reads the operand.
const GROUP_INITIAL_EA_READ: u32 = 0x02;
/// Group flag: microcode pointer taken from the opcode.
const GROUP_MICROCODE_POINTER_FROM_OPCODE: u32 = 0x04;
/// Group flag: the opcode ends a prefix sequence and starts an instruction.
const GROUP_CLEARS_PREFIXES: u32 = 0x08;
/// Group flag: the instruction has a ModR/M effective address.
const GROUP_EFFECTIVE_ADDRESS: u32 = 0x10;
/// Group flag: ALU operation from the add, sub, boolean and rotate set.
const GROUP_ADD_SUB_BOOLEAN_ROTATE: u32 = 0x20;
/// Group flag: the M operand is not the accumulator.
const GROUP_M_NOT_ACCUMULATOR: u32 = 0x80;
/// Group flag: the ModR/M reg field selects a general register.
const GROUP_NON_SEGREG_EA: u32 = 0x100;
/// Group flag: the opcode has no direction bit.
const GROUP_NO_DIRECTION_BIT: u32 = 0x200;
/// Group flag: the instruction runs microcode.
const GROUP_MICROCODED: u32 = 0x400;
/// Group flag: F1 and ZZ come from the REP prefix.
const GROUP_F1_ZZ_FROM_PREFIX: u32 = 0x2000;
/// Group flag: INC or DEC, which keep the carry flag.
const GROUP_INC_DEC: u32 = 0x4000;
/// Group flag: register load from an immediate.
const GROUP_LOAD_REGISTER_IMMEDIATE: u32 = 0x10000;
/// Group flag: operand width in opcode bit 3.
const GROUP_WIDTH_IN_OPCODE_BIT3: u32 = 0x20000;
/// Group flag: REP prefix.
const GROUP_REP_PREFIX: u32 = 0x100000;
/// Group flag: segment override prefix.
const GROUP_SEGMENT_PREFIX: u32 = 0x200000;
/// Group flag: LOCK prefix.
const GROUP_LOCK_PREFIX: u32 = 0x400000;
/// Group flag: CLI, which blocks INTR from its decode on.
const GROUP_CLI: u32 = 0x800000;
/// Group flag: MOV or POP to a segment register.
const GROUP_LOAD_SEGMENT_REGISTER: u32 = 0x1000000;

/// Microcode entry of the trap (single step) sequence.
const TRAP_ENTRY: u16 = 0x1000;
/// Microcode entry of the NMI sequence.
const NMI_ENTRY: u16 = 0x1001;
/// Microcode entry of the maskable interrupt sequence.
const INTR_PIN_ENTRY: u16 = 0x1002;

/// AD15:AD0 lines of the address pins.
const HALT_ADDRESS_LOW_MASK: u32 = 0x0FFFF;
/// S5 on A18 of the address pins: the interrupt flag.
const STATUS_INTERRUPT_ENABLE: u32 = 0x40000;
/// S4:S3 on A17:A16 of the address pins for a bus cycle without a segment.
const STATUS_NO_SEGMENT: u32 = 0x20000;

/// Opcode of HLT.
const OPCODE_HLT: u8 = 0xF4;
/// Opcode of CMC.
const OPCODE_CMC: u8 = 0xF5;
/// Opcode of CLC.
const OPCODE_CLC: u8 = 0xF8;
/// Opcode of STC.
const OPCODE_STC: u8 = 0xF9;
/// Opcode of CLI.
const OPCODE_CLI: u8 = 0xFA;
/// Opcode of STI.
const OPCODE_STI: u8 = 0xFB;
/// Opcode of CLD.
const OPCODE_CLD: u8 = 0xFC;
/// Opcode of STD.
const OPCODE_STD: u8 = 0xFD;

/// Carry flag.
const FLAG_CARRY: u16 = 0x001;
/// Trap flag.
const FLAG_TRAP: u16 = 0x100;
/// Interrupt enable flag.
const FLAG_INTERRUPT: u16 = 0x200;
/// Direction flag.
const FLAG_DIRECTION: u16 = 0x400;

/// Consecutive clocks with a high NMI input that latch an NMI request.
const NMI_SAMPLE_COUNT: u8 = 2;

/// Pins and internal markers of one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CycleSnapshot {
    /// Multiplexed address and data bus. The CPU drives no address in the T1 of an interrupt
    /// acknowledge cycle. The core reports address zero there.
    pub address: u32,
    /// Segment status S4:S3, or 4 outside T2 to T4.
    pub segment: u8,
    /// Asserted MRDC, AMWC and MWTC in bits 2, 1 and 0.
    pub memory: u8,
    /// Asserted IORC, AIOWC and IOWC in bits 2, 1 and 0.
    pub io: u8,
    /// Data read in this clock.
    pub data: u16,
    /// Bus status S2:S0.
    pub status: BusStatus,
    /// Byte taken from the queue in the previous clock.
    pub queue_byte: u8,
    /// T-state of this clock.
    pub t_state: TState,
    /// ALE pin.
    pub ale: bool,
    /// LOCK pin.
    pub lock: bool,
    /// QS0 pin.
    pub qs0: bool,
    /// QS1 pin.
    pub qs1: bool,
    /// BHE pin level. The pin is active low, true is the high level. The 8088 holds the pin high
    /// in maximum mode.
    pub bhe: bool,
    /// Microcode address fetched in this clock.
    pub microcode_pointer: Option<u16>,
    /// T-state of the next clock.
    pub next_bus: TState,
    /// Bus status scheduled for the next bus cycle.
    pub next_io_type: BusStatus,
    /// READY input of this clock.
    pub ready: bool,
    /// Interrupt enable flag at the end of this clock.
    pub interrupt_flag: bool,
}

impl Default for CycleSnapshot {
    /// Returns a snapshot with all pins inactive and READY high.
    fn default() -> Self {
        Self {
            address: 0,
            segment: 0,
            memory: 0,
            io: 0,
            data: 0,
            status: BusStatus::Passive,
            queue_byte: 0,
            t_state: TState::TIdle,
            ale: false,
            lock: false,
            qs0: false,
            qs1: false,
            bhe: false,
            microcode_pointer: None,
            next_bus: TState::TIdle,
            next_io_type: BusStatus::Passive,
            ready: true,
            interrupt_flag: false,
        }
    }
}

impl CycleSnapshot {
    /// Returns the queue status QS1:QS0.
    pub fn queue_status(&self) -> QueueReadState {
        queue_read_state_from_bits(u8::from(self.qs0) | (u8::from(self.qs1) << 1))
    }

    /// Returns true when `data` holds the data of a completed transfer.
    pub fn data_valid(&self) -> bool {
        matches!(self.t_state, TState::T3 | TState::TWait) && self.ready
    }
}

/// Returns the 20-bit physical address of `offset` in the segment with the value `segment`.
const fn segment_address(segment: u16, offset: u16) -> u32 {
    ((segment as u32) << 4).wrapping_add(offset as u32) & 0xFFFFF
}

/// Converts a QS1:QS0 value.
const fn queue_read_state_from_bits(value: u8) -> QueueReadState {
    match value & 3 {
        0 => QueueReadState::NoOperation,
        1 => QueueReadState::FirstByte,
        2 => QueueReadState::Flush,
        _ => QueueReadState::SubsequentByte,
    }
}

/// Clocked, microcode based Intel 8088 and 8086 CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intel808x {
    registers: [u16; 32],
    group: u32,
    opcode: u8,
    mod_rm: u8,
    alu: AluOp,
    alu_input: AluInput,
    carry_latch: bool,
    nx: bool,
    f1: bool,
    repne: bool,
    super_zero: bool,
    test_pin: bool,
    interrupt_pending: bool,
    counter: i32,
    rni: bool,
    in_instruction: bool,
    word_size: bool,
    m_is_m: bool,
    use_memory: bool,
    skip_rni: bool,
    segment: Segment,
    segment_override: Option<Segment>,
    microcode_pointer: u16,
    microcode_return: u16,
    state: MicrocodeState,
    queue_bytes: usize,
    model: Intel808xModel,
    intr_entry: u16,

    carry: bool,
    overflow: bool,
    sign: bool,
    zero: bool,
    auxiliary: bool,
    parity: u16,

    queue: PrefetchQueue,
    bus_t_state: TState,
    execution_unit: ExecutionUnitState,
    bus_status: BusStatus,
    last_bus_status: BusStatus,
    io_segment: u8,
    io_address: u32,
    address_bus: u32,
    io_index: u16,
    io_read: u16,
    io_write: u16,
    committed_write: u16,
    bus_word: bool,
    last_bus_word: bool,
    bhe_pin: bool,
    /// S2:S0 went passive in the T3 or TWait of the current bus cycle.
    status_released: bool,
    aborted_prefetch: bool,
    request: BusRequest,
    io_requested: bool,
    prefetching: bool,
    flushing: bool,
    t4: bool,
    t5: bool,
    t6: bool,
    halt_blocks_prefetch: bool,
    queue_filled: bool,
    dequeueing: bool,
    lock: bool,
    locking: bool,
    read_prefix: bool,
    interrupt_lock: bool,
    next_instruction: bool,
    ready: bool,
    intr_line: bool,
    nmi_line: bool,
    nmi_samples: u8,
    nmi_pending: bool,
    flags_writeback: Option<u16>,
    flag_control_opcode: Option<u8>,
    boundary_checked: bool,
    boundary_interrupt_enabled: bool,
    trap: bool,
    all_shadow: bool,
    inhibit_all: bool,
    interrupt_entry: u16,
    cycle_count: u64,
    instruction_count: u64,
    instruction_ip: u16,
    instruction_cs: u16,
    next_ip: u16,
    next_cs: u16,
    next_queue_status: QueueReadState,
    qs0_pin: bool,
    qs1_pin: bool,
    next_queue_byte: u8,
    last_queue_byte: u8,
    queue_byte_pin: u8,
    loader: u8,
    next_opcode: u8,
    next_group: u32,
    pending: u16,
    /// Bus cycle state and latched requests of the `common::Bus` bridge.
    bus_bridge: BusBridge,
    /// IP that the interrupt sequence in progress returns to.
    interrupt_return_ip: u16,
}

impl Intel808x {
    /// Creates a CPU of `model` in the reset state: CS=FFFF, IP=0000, FLAGS=F002.
    pub fn new(model: Intel808xModel) -> Self {
        let mut cpu = Self {
            registers: [0; 32],
            group: 0,
            opcode: 0,
            mod_rm: 0,
            alu: AluOp::ADD,
            alu_input: AluInput::TmpA,
            carry_latch: false,
            nx: false,
            f1: false,
            repne: false,
            super_zero: false,
            test_pin: true,
            interrupt_pending: false,
            counter: 0,
            rni: false,
            in_instruction: false,
            word_size: true,
            m_is_m: true,
            use_memory: false,
            skip_rni: false,
            segment: Segment::DS,
            segment_override: None,
            microcode_pointer: 0,
            microcode_return: 0,
            state: MicrocodeState::Running,
            queue_bytes: 0,
            model,
            intr_entry: MC_IMAGES[model as usize].interrupt_entry,
            carry: false,
            overflow: false,
            sign: false,
            zero: false,
            auxiliary: false,
            parity: 0,
            queue: PrefetchQueue::default(),
            bus_t_state: TState::TIdle,
            execution_unit: ExecutionUnitState::Running,
            bus_status: BusStatus::Passive,
            last_bus_status: BusStatus::Passive,
            io_segment: 1,
            io_address: 0,
            address_bus: 0,
            io_index: 0,
            io_read: 0,
            io_write: 0,
            committed_write: 0,
            bus_word: false,
            last_bus_word: false,
            bhe_pin: matches!(model, Intel808xModel::I8088),
            status_released: false,
            aborted_prefetch: false,
            request: BusRequest::default(),
            io_requested: false,
            prefetching: true,
            flushing: false,
            t4: false,
            t5: false,
            t6: false,
            halt_blocks_prefetch: false,
            queue_filled: false,
            dequeueing: false,
            lock: false,
            locking: false,
            read_prefix: false,
            interrupt_lock: false,
            next_instruction: false,
            ready: true,
            intr_line: false,
            nmi_line: false,
            nmi_samples: 0,
            nmi_pending: false,
            flags_writeback: None,
            flag_control_opcode: None,
            boundary_checked: false,
            boundary_interrupt_enabled: false,
            trap: false,
            all_shadow: false,
            inhibit_all: false,
            interrupt_entry: 0,
            cycle_count: 0,
            instruction_count: 0,
            instruction_ip: 0,
            instruction_cs: 0xFFFF,
            next_ip: 0,
            next_cs: 0xFFFF,
            next_queue_status: QueueReadState::NoOperation,
            qs0_pin: false,
            qs1_pin: false,
            next_queue_byte: 0,
            last_queue_byte: 0,
            queue_byte_pin: 0,
            loader: 0,
            next_opcode: 0,
            next_group: 0,
            pending: INVALID_METHOD,
            bus_bridge: BusBridge::new(),
            interrupt_return_ip: 0,
        };
        cpu.set_sr(1, 0xFFFF);
        cpu.registers[ONES_REGISTER] = 0xFFFF;
        cpu.set_flags(0xF002);
        cpu.group = GROUP_CLEARS_PREFIXES;
        cpu
    }

    /// Returns the CPU to the reset state of its model. The levels of the TEST and NMI inputs
    /// keep their values. An NMI input that is high during the reset requests an NMI only after
    /// it went low.
    pub fn reset(&mut self) {
        let test_pin = self.test_pin;
        let nmi_line = self.nmi_line;
        *self = Self::new(self.model);
        self.test_pin = test_pin;
        self.nmi_line = nmi_line;
        if nmi_line {
            self.nmi_samples = NMI_SAMPLE_COUNT;
        }
    }

    /// Returns the model of the CPU.
    pub const fn model(&self) -> Intel808xModel {
        self.model
    }

    /// Returns the value of a register file slot. FLAGS includes the writes that take effect at
    /// the start of the next clock.
    pub fn register(&self, register: Register) -> u16 {
        if register == Register::Flags {
            let flags = self.forwarded_flags();
            return match self.flag_control_opcode {
                Some(opcode) => Self::apply_flag_control(opcode, flags),
                None => flags,
            };
        }
        self.registers[register as usize]
    }

    /// Sets the value of a register file slot. A write to FLAGS takes effect after the pending
    /// FLAGS writes. A change of the interrupt flag applies to the current instruction boundary.
    /// Without a change the boundary keeps the interrupt delay of STI.
    pub fn set_register(&mut self, register: Register, value: u16) {
        if register == Register::Flags {
            let interrupt_flag_changed =
                ((self.register(Register::Flags) ^ value) & FLAG_INTERRUPT) != 0;
            if self.flag_control_opcode.is_some() {
                let interrupts_enabled = self.clock_flags();
                self.latch_boundary(interrupts_enabled);
            }
            self.flags_writeback = None;
            if interrupt_flag_changed {
                self.boundary_interrupt_enabled = (value & FLAG_INTERRUPT) != 0;
            }
        }
        self.registers[register as usize] = value;
    }

    /// Returns the IP of the next byte the EU takes from the queue (PC minus the queued bytes).
    pub fn real_ip(&self) -> u16 {
        self.pc().wrapping_sub(self.queue_bytes as u16)
    }

    /// Returns the IP of the instruction that just started at a boundary, else that of the
    /// executing instruction.
    pub const fn current_instruction_pointer(&self) -> u16 {
        if self.next_instruction {
            self.next_ip
        } else {
            self.instruction_ip
        }
    }

    /// Fills the prefetch queue of a freshly reset CPU with `bytes` fetched from CS:PC.
    ///
    /// # Panics
    ///
    /// Panics when the CPU has already run a clock or when `bytes` exceeds the queue size of
    /// the model (4 bytes on the 8088, 6 bytes on the 8086).
    pub fn set_prefetch_queue(&mut self, bytes: &[u8]) {
        assert!(
            self.cycle_count == 0,
            "prefetch initialization requires a reset CPU"
        );
        assert!(
            bytes.len() <= self.model.queue_size(),
            "prefetch queue exceeds model capacity"
        );
        self.queue.assign(bytes, self.pc());
        self.queue_bytes = self.queue.len();
        self.set_pc(self.pc().wrapping_add(self.queue.len() as u16));
        self.queue_filled = self.queue.len() >= self.queue_fill_limit();
    }

    /// Sets the level of the BHE latch. The core writes the latch at T1 of every bus cycle and
    /// on the idle clock that follows a prefetch aborted for an EU transfer. The pin is active
    /// low, `true` is the high level, the same polarity as `CycleSnapshot::bhe`.
    pub const fn set_bhe_pin(&mut self, level: bool) {
        self.bhe_pin = level;
    }

    /// Returns the prefetch queue.
    pub const fn prefetch_queue(&self) -> &PrefetchQueue {
        &self.queue
    }

    /// Returns the QS0 pin of the last clock.
    pub const fn qs0(&self) -> bool {
        self.qs0_pin
    }

    /// Returns the QS1 pin of the last clock.
    pub const fn qs1(&self) -> bool {
        self.qs1_pin
    }

    /// Returns the queue status QS1:QS0 of the last clock.
    pub const fn queue_status(&self) -> QueueReadState {
        queue_read_state_from_bits((self.qs0_pin as u8) | ((self.qs1_pin as u8) << 1))
    }

    /// Returns the byte taken from the queue that the queue status of the last clock reports.
    pub const fn queue_byte(&self) -> u8 {
        self.queue_byte_pin
    }

    /// Returns the number of clocks run since reset.
    pub const fn cycle_count(&self) -> u64 {
        self.cycle_count
    }

    /// Returns the number of instructions started since reset.
    pub const fn instruction_count(&self) -> u64 {
        self.instruction_count
    }

    /// Returns the IP of the executing instruction.
    pub const fn instruction_pointer(&self) -> u16 {
        self.instruction_ip
    }

    /// Returns the CS of the executing instruction.
    pub const fn instruction_segment(&self) -> u16 {
        self.instruction_cs
    }

    /// Returns the IP of the instruction whose first byte the loader took last.
    pub const fn next_instruction_pointer(&self) -> u16 {
        self.next_ip
    }

    /// Returns the CS of the instruction whose first byte the loader took last.
    pub const fn next_instruction_segment(&self) -> u16 {
        self.next_cs
    }

    /// Returns true when the last clock took the first byte of an instruction.
    pub const fn instruction_boundary(&self) -> bool {
        self.next_instruction
    }

    /// Returns true when the loader overlaps the next instruction with the current one.
    pub const fn overlapping_instruction(&self) -> bool {
        self.loader == 3
    }

    /// Returns true when the CPU is halted.
    pub fn halted(&self) -> bool {
        self.execution_unit == ExecutionUnitState::Halted
    }

    /// Sets the NMI input. A level that stays high for two clocks latches one NMI request. The
    /// next request needs a clock with a low level first.
    pub const fn set_nmi_line(&mut self, level: bool) {
        self.nmi_line = level;
    }

    /// Sets the TEST input. WAIT loops while the input is high.
    pub const fn set_test_pin(&mut self, level: bool) {
        self.test_pin = level;
    }

    /// Returns true between instructions: the last instruction or interrupt sequence has run all
    /// its microcode and no microcode of the next one has run.
    pub const fn at_instruction_boundary(&self) -> bool {
        !self.read_prefix && self.loader <= 1
    }

    /// Returns true when the execution unit is in one of its halt states.
    const fn halting(&self) -> bool {
        matches!(
            self.execution_unit,
            ExecutionUnitState::HaltingStart | ExecutionUnitState::Halted
        )
    }

    /// Runs one CPU clock.
    pub fn clock<H: Host>(&mut self, host: &mut H) {
        let mut snapshot = CycleSnapshot::default();
        self.clock_impl::<H, false>(host, &mut snapshot);
    }

    /// Runs one CPU clock and returns the pins and markers of that clock.
    pub fn clock_with_cycles<H: Host>(&mut self, host: &mut H) -> CycleSnapshot {
        let mut snapshot = CycleSnapshot::default();
        self.clock_impl::<H, true>(host, &mut snapshot);
        snapshot
    }

    /// Returns true for the 8086 model.
    fn is_8086(&self) -> bool {
        self.model == Intel808xModel::I8086
    }

    /// Returns the queue level at which the BIU stops prefetching.
    fn queue_fill_limit(&self) -> usize {
        if self.is_8086() { 5 } else { 4 }
    }

    /// Returns the dispatch id table of the model.
    fn dispatch_ids(&self) -> &'static [u16; 512] {
        MC_IMAGES[self.model as usize].methods
    }

    /// Returns general register `index` (AX, CX, DX, BX, SP, BP, SI, DI).
    fn rw(&self, index: usize) -> u16 {
        self.registers[GENERAL_REGISTER_BASE + index]
    }

    /// Sets general register `index`.
    fn set_rw(&mut self, index: usize, value: u16) {
        self.registers[GENERAL_REGISTER_BASE + index] = value;
    }

    /// Returns the general register selected by the low three opcode bits.
    fn rw_from_opcode(&self) -> u16 {
        self.rw(usize::from(self.opcode & 7))
    }

    /// Sets the general register selected by the low three opcode bits.
    fn set_rw_from_opcode(&mut self, value: u16) {
        self.set_rw(usize::from(self.opcode & 7), value);
    }

    /// Returns the accumulator.
    fn ax(&self) -> u16 {
        self.rw(0)
    }

    /// Returns byte register `index` (AL, CL, DL, BL, AH, CH, DH, BH).
    fn rb(&self, index: usize) -> u8 {
        let word = self.rw(index & 3);
        if (index >> 2) == 0 {
            word as u8
        } else {
            (word >> 8) as u8
        }
    }

    /// Sets byte register `index`.
    fn set_rb(&mut self, index: usize, value: u8) {
        let word = self.rw(index & 3);
        let updated = if (index >> 2) == 0 {
            (word & 0xFF00) | u16::from(value)
        } else {
            (word & 0x00FF) | (u16::from(value) << 8)
        };
        self.set_rw(index & 3, updated);
    }

    /// Returns the low byte of the accumulator.
    fn al(&self) -> u8 {
        self.rb(0)
    }

    /// Returns segment register `index` (ES, CS, SS, DS).
    fn sr(&self, index: usize) -> u16 {
        self.registers[index & 3]
    }

    /// Sets segment register `index`.
    fn set_sr(&mut self, index: usize, value: u16) {
        self.registers[index & 3] = value;
    }

    /// Returns the prefetch pointer.
    fn pc(&self) -> u16 {
        self.registers[Register::Pc as usize]
    }

    /// Sets the prefetch pointer.
    fn set_pc(&mut self, value: u16) {
        self.registers[Register::Pc as usize] = value;
    }

    /// Returns the indirect address register.
    fn ind(&self) -> u16 {
        self.registers[Register::Ind as usize]
    }

    /// Sets the indirect address register.
    fn set_ind(&mut self, value: u16) {
        self.registers[Register::Ind as usize] = value;
    }

    /// Returns the operand register.
    fn opr(&self) -> u16 {
        self.registers[Register::Opr as usize]
    }

    /// Sets the operand register.
    fn set_opr(&mut self, value: u16) {
        self.registers[Register::Opr as usize] = value;
    }

    /// Returns temporary register A.
    fn tmpa(&self) -> u16 {
        self.registers[Register::Tmpa as usize]
    }

    /// Sets temporary register A.
    fn set_tmpa(&mut self, value: u16) {
        self.registers[Register::Tmpa as usize] = value;
    }

    /// Returns temporary register B.
    fn tmpb(&self) -> u16 {
        self.registers[Register::Tmpb as usize]
    }

    /// Sets temporary register B.
    fn set_tmpb(&mut self, value: u16) {
        self.registers[Register::Tmpb as usize] = value;
    }

    /// Returns the flags register of the current clock, without the pending writes.
    fn flags(&self) -> u16 {
        self.registers[Register::Flags as usize]
    }

    /// Returns the FLAGS value that the execution unit writes at the start of the next clock, or
    /// the flags register without a pending write.
    fn forwarded_flags(&self) -> u16 {
        self.flags_writeback.unwrap_or_else(|| self.flags())
    }

    /// Writes FLAGS from the execution unit at the start of the next clock.
    fn write_flags(&mut self, value: u16) {
        self.flags_writeback = Some(value);
    }

    /// Returns `flags` after the flag control instruction `opcode`.
    fn apply_flag_control(opcode: u8, flags: u16) -> u16 {
        match opcode {
            OPCODE_CMC => flags ^ FLAG_CARRY,
            OPCODE_CLC => flags & !FLAG_CARRY,
            OPCODE_STC => flags | FLAG_CARRY,
            OPCODE_CLI => flags & !FLAG_INTERRUPT,
            OPCODE_STI => flags | FLAG_INTERRUPT,
            OPCODE_CLD => flags & !FLAG_DIRECTION,
            OPCODE_STD => flags | FLAG_DIRECTION,
            _ => {
                debug_assert!(false, "invalid flag control opcode {opcode:02X}");
                flags
            }
        }
    }

    /// Writes the pending FLAGS value of the execution unit to the register.
    fn finish_flags_writeback(&mut self) {
        if let Some(flags) = self.flags_writeback.take() {
            self.set_flags(flags);
        }
    }

    /// Writes the pending flag control instruction to the register.
    fn finish_flag_control(&mut self) {
        if let Some(opcode) = self.flag_control_opcode.take() {
            self.set_flags(Self::apply_flag_control(opcode, self.flags()));
        }
    }

    /// Writes the pending FLAGS values at the start of a clock. Returns true when the interrupt
    /// logic accepts INTR in this clock. The logic sees the interrupt flag ahead of a flag
    /// control instruction, and CLI blocks INTR from its decode on.
    fn clock_flags(&mut self) -> bool {
        self.finish_flags_writeback();
        let interrupts_enabled =
            (self.flags() & FLAG_INTERRUPT) != 0 && (self.group & GROUP_CLI) == 0;
        self.finish_flag_control();
        interrupts_enabled
    }

    /// Sets the flags register.
    fn set_flags(&mut self, value: u16) {
        self.registers[Register::Flags as usize] = value;
    }

    /// Decrements the microcode loop counter and returns the new value.
    fn decrement_counter(&mut self) -> i32 {
        self.counter = self.counter.wrapping_sub(1);
        self.counter
    }

    /// Returns the reg field of the ModR/M byte.
    fn mod_rm_reg_field(&self) -> usize {
        usize::from((self.mod_rm >> 3) & 7)
    }

    /// Returns the r/m field of the ModR/M byte.
    fn mod_rm_rm_field(&self) -> usize {
        usize::from(self.mod_rm & 7)
    }

    /// Reads the ModR/M operand: the r/m operand when `mem` is true, else the reg operand.
    fn get_mem_or_reg(&self, mem: bool) -> u16 {
        if mem {
            if self.use_memory {
                return self.opr();
            }
            if !self.word_size {
                return self.byte_register_word(self.mod_rm_rm_field());
            }
            return self.rw(self.mod_rm_rm_field());
        }

        if (self.group & GROUP_NON_SEGREG_EA) == 0 {
            return self.sr(self.mod_rm_reg_field());
        }

        if !self.word_size {
            return self.byte_register_word(self.mod_rm_reg_field());
        }

        self.rw(self.mod_rm_reg_field())
    }

    /// Returns the 16-bit value of a read of byte register `index`. The low byte holds the
    /// byte register and the high byte holds the other half of its word register.
    fn byte_register_word(&self, index: usize) -> u16 {
        let value = self.rw(index & 3);
        if (index & 4) != 0 {
            value.swap_bytes()
        } else {
            value
        }
    }

    /// Writes the ModR/M operand: the r/m operand when `mem` is true, else the reg operand.
    fn set_mem_or_reg(&mut self, mem: bool, value: u16) {
        if mem {
            if self.use_memory {
                self.set_opr(value);
            } else if !self.word_size {
                self.set_rb(self.mod_rm_rm_field(), value as u8);
            } else {
                self.set_rw(self.mod_rm_rm_field(), value);
            }
        } else if (self.group & GROUP_NON_SEGREG_EA) == 0 {
            self.set_sr(self.mod_rm_reg_field(), value);
        } else if !self.word_size {
            self.set_rb(self.mod_rm_reg_field(), value as u8);
        } else {
            self.set_rw(self.mod_rm_reg_field(), value);
        }
    }

    /// Reads the M operand of the microcode.
    fn mc_read_m(&self) -> u16 {
        if (self.group & GROUP_M_NOT_ACCUMULATOR) == 0 {
            return if self.word_size || self.is_8086() {
                self.ax()
            } else {
                u16::from(self.al())
            };
        }

        if (self.group & GROUP_EFFECTIVE_ADDRESS) == 0 {
            return self.rw_from_opcode();
        }

        self.get_mem_or_reg(self.m_is_m)
    }

    /// Reads the R operand of the microcode.
    fn mc_read_r(&self) -> u16 {
        if (self.group & GROUP_EFFECTIVE_ADDRESS) == 0 {
            return self.sr(usize::from((self.opcode >> 3) & 7));
        }

        self.get_mem_or_reg(!self.m_is_m)
    }

    /// Writes the M operand of the microcode. CMP leaves it unchanged.
    fn mc_write_m(&mut self, value: u32) {
        if self.alu == AluOp::CMP {
            return;
        }

        if (self.group & GROUP_M_NOT_ACCUMULATOR) == 0 {
            if self.word_size {
                self.set_rw(0, value as u16);
            } else {
                self.set_rb(0, value as u8);
            }
            return;
        }

        if (self.group & GROUP_EFFECTIVE_ADDRESS) == 0 {
            if ((self.group & GROUP_LOAD_REGISTER_IMMEDIATE) != 0 && (self.opcode & 8) == 0)
                || ((self.group & GROUP_WIDTH_IN_OPCODE_BIT3) != 0 && (self.opcode & 8) != 0)
            {
                self.set_rb(usize::from(self.opcode & 7), value as u8);
            } else {
                self.set_rw_from_opcode(value as u16);
            }
        } else {
            self.set_mem_or_reg(self.m_is_m, value as u16);
            self.skip_rni = self.m_is_m && self.use_memory;
        }
    }

    /// Writes the R operand of the microcode.
    fn mc_write_r(&mut self, value: u32) {
        if (self.group & GROUP_EFFECTIVE_ADDRESS) == 0 {
            self.set_sr(usize::from((self.opcode >> 3) & 7), value as u16);
        } else {
            self.set_mem_or_reg(!self.m_is_m, value as u16);
        }
    }

    /// Latches the decode state of an instruction and loads the flag latches with the FLAGS
    /// value of the clock in which the instruction runs its first microcode word.
    fn configure_instruction(&mut self, opcode: u8, mod_rm: u8, group: u32, word_size: bool) {
        self.opcode = opcode;
        self.mod_rm = mod_rm;
        self.group = group;
        self.word_size = word_size;
        self.m_is_m = (group & GROUP_NO_DIRECTION_BIT) != 0 || (opcode & 2) == 0;
        self.use_memory = (group & GROUP_EFFECTIVE_ADDRESS) != 0 && (mod_rm & 0xC0) != 0xC0;
        self.skip_rni = false;
        self.alu = AluOp::ADD;
        self.alu_input = AluInput::TmpA;
        self.carry_latch = false;
        self.nx = false;
        self.load_flag_latches(self.forwarded_flags());
    }

    /// Resolves a microcode address to its dispatch id and the address of the next word.
    fn resolve_dispatch(address: u16, methods: &[u16; 512]) -> (u16, u16) {
        if address >= MICROCODE_ADDRESS_LIMIT {
            return (INVALID_METHOD, 0);
        }

        let column = MC_COLUMNS[usize::from(address >> 2)];
        let next = (address & 0x1FF0) | (address.wrapping_add(1) & 15);

        if column == 0xFF {
            return (INVALID_METHOD, next);
        }

        (
            methods[usize::from(column) * 4 + usize::from(address & 3)],
            next,
        )
    }

    /// Returns the 20-bit physical address of `offset` in segment register `segment`.
    fn physical(&self, segment: usize, offset: u16) -> u32 {
        segment_address(self.sr(segment), offset)
    }

    /// Returns true when the BIU may start an instruction fetch.
    fn can_prefetch(&self) -> bool {
        self.prefetching
            && !self.halt_blocks_prefetch
            && !self.io_requested
            && self.bus_status == BusStatus::Passive
            && !self.t4
            && !self.queue_filled
    }

    /// Takes the front byte of the queue and schedules the queue status `kind`.
    fn queue_read(&mut self, kind: QueueReadState) -> u8 {
        debug_assert!(!self.queue.is_empty());

        let value = self.queue.front();
        self.queue.pop_front();
        self.dequeueing = true;
        self.next_queue_status = kind;
        self.next_queue_byte = value;
        self.last_queue_byte = value;

        value
    }

    /// Requests the final write of an instruction through DS with index post-decrement by two.
    fn start_write_rni_ddp0(&mut self) {
        self.mc_bus(true, false, true, 3, 3);
    }

    /// Requests an EU bus transfer.
    fn mc_bus(
        &mut self,
        write: bool,
        interrupt_acknowledge: bool,
        rni: bool,
        segment: u8,
        factor: u8,
    ) {
        self.aborted_prefetch =
            self.is_8086() && self.bus_t_state == TState::TIdle && self.can_prefetch();
        self.request = BusRequest {
            write,
            acknowledge: interrupt_acknowledge,
            complete: rni,
            segment,
            index_update: factor,
        };
        self.execution_unit = ExecutionUnitState::IoDelay1;

        if self.bus_t_state == TState::T3
            || self.bus_t_state == TState::TWait
            || self.can_prefetch()
        {
            self.execution_unit = ExecutionUnitState::IoDelay2;
        }

        if self.bus_t_state == TState::T4 || self.bus_t_state == TState::TIdle {
            self.bus_status = BusStatus::Passive;
        }

        self.io_requested = true;
    }

    /// Empties the prefetch queue.
    fn flush_queue(&mut self) {
        self.queue.clear();
        self.queue_bytes = 0;
        self.next_queue_status = QueueReadState::Flush;
        self.next_queue_byte = self.last_queue_byte;
        self.flushing = true;
    }

    /// Rewinds the prefetch pointer to the EU instruction pointer when the bus is idle.
    fn correct_pc(&mut self) {
        self.execution_unit = ExecutionUnitState::CorrectPc;
    }

    /// Stops prefetching until the next queue flush.
    fn suspend_prefetch(&mut self) {
        self.prefetching = false;

        if self.bus_t_state != TState::T4 && self.bus_t_state != TState::TIdle {
            self.execution_unit = ExecutionUnitState::Suspend;
        } else {
            self.bus_status = BusStatus::Passive;
        }
    }

    /// Latches `interrupts_enabled` and the interrupt shadow of a segment register load for the
    /// whole instruction boundary. A latched boundary keeps its values.
    fn latch_boundary(&mut self, interrupts_enabled: bool) {
        if !self.boundary_checked {
            self.boundary_interrupt_enabled = interrupts_enabled;
            self.inhibit_all = self.all_shadow;
            self.all_shadow = false;
            self.boundary_checked = true;
        }
    }

    /// Takes a pending interrupt at an instruction boundary or in a halt state and returns true
    /// when the loader takes no opcode in this clock. The first clock of a boundary latches its
    /// interrupt enable. A hold of the host leaves the interrupt and the opcode for a later
    /// clock. The entry of an NMI or INTR sequence traps when the trap flag is set.
    fn accept_interrupt<H: Host>(
        &mut self,
        next_loader: u8,
        interrupts_enabled: bool,
        host: &mut H,
    ) -> bool {
        self.latch_boundary(interrupts_enabled);
        if host.hold_instruction_start() {
            if !self.halting() {
                self.loader = next_loader & 2;
            }
            return true;
        }
        if self.inhibit_all {
            return false;
        }
        let entry = if self.nmi_pending {
            self.nmi_pending = false;
            NMI_ENTRY
        } else if self.boundary_interrupt_enabled && self.intr_line {
            INTR_PIN_ENTRY
        } else if self.trap {
            TRAP_ENTRY
        } else {
            return false;
        };
        self.trap = entry != TRAP_ENTRY && (self.flags() & FLAG_TRAP) != 0;
        self.interrupt_entry = entry;
        self.loader = next_loader | 1;
        true
    }

    /// Takes the next opcode or a pending interrupt. The single step latch loads the trap flag
    /// when the loader takes the first byte of an instruction.
    fn read_opcode<H: Host>(&mut self, next_loader: u8, interrupts_enabled: bool, host: &mut H) {
        if !self.read_prefix && self.accept_interrupt(next_loader, interrupts_enabled, host) {
            return;
        }
        if self.queue_bytes != 0 {
            self.next_ip = self.pc().wrapping_sub(self.queue_bytes as u16);
            self.next_cs = self.sr(1);
            if !self.read_prefix {
                self.next_instruction = true;
                self.trap = (self.flags() & FLAG_TRAP) != 0;
            }
            self.next_opcode = self.queue_read(QueueReadState::FirstByte);
            self.next_group = MC_INSTRUCTION_TABLE[usize::from(self.next_opcode)].group;
            self.loader = next_loader | 1;
        } else {
            self.loader = next_loader & 2;
        }
    }

    /// Starts the instruction of the loaded opcode.
    fn start_instruction(&mut self) {
        if !self.read_prefix {
            self.instruction_ip = self.next_ip;
            self.instruction_cs = self.next_cs;
        }
        self.opcode = self.next_opcode;
        self.group = self.next_group;
        if (self.group & GROUP_CLEARS_PREFIXES) != 0 {
            self.instruction_count = self.instruction_count.wrapping_add(1);
            self.boundary_checked = false;
        }
    }

    /// Starts the microcode sequence of a pending NMI, INTR or trap.
    fn start_interrupt(&mut self) {
        self.boundary_checked = false;
        self.interrupt_return_ip = self.pc().wrapping_sub(self.queue.len() as u16);
        self.segment_override = None;
        self.f1 = false;
        self.repne = false;
        self.lock = false;
        self.read_prefix = false;
        self.configure_instruction(0, 0, INTERRUPT_GROUP, true);
        self.microcode_pointer = self.interrupt_entry;
        self.interrupt_entry = 0;
        self.rni = false;
        self.nx = false;
        self.in_instruction = true;
        self.state = MicrocodeState::Running;
        self.pending = INVALID_METHOD;
        self.execution_unit = ExecutionUnitState::Running;
        self.loader = 2;
    }

    /// Starts the microcode of the loaded opcode with ModR/M byte `mod_rm`.
    fn start_microcode(&mut self, mod_rm: u8) {
        self.loader = 2;
        self.start_instruction();
        self.read_prefix = false;
        let instruction = MC_INSTRUCTION_TABLE[usize::from(self.opcode)];
        self.configure_instruction(self.opcode, mod_rm, self.group, instruction.word);
        if (self.group & GROUP_LOAD_SEGMENT_REGISTER) != 0 {
            self.all_shadow = true;
        }
        self.microcode_pointer = instruction.entry[self.mod_rm_reg_field()];
        self.state = if instruction.extension_delay {
            MicrocodeState::SingleCycleWait
        } else {
            MicrocodeState::Running
        };
        self.rni = false;
        self.in_instruction = true;

        if self.use_memory {
            let effective_address = MC_EA_TABLE[usize::from(mod_rm)];
            self.segment = effective_address.segment;
            self.microcode_return = self.microcode_pointer;
            self.microcode_pointer = effective_address.start_address;
            self.state = MicrocodeState::SingleCycleWait;
        }

        self.pending = INVALID_METHOD;
        self.execution_unit = ExecutionUnitState::Running;
    }

    /// Runs a prefix or an instruction that the loader handles without microcode.
    fn start_discrete(&mut self) {
        self.loader = 0;
        self.start_instruction();
        self.read_prefix = false;

        if (self.group & GROUP_LOCK_PREFIX) != 0 {
            self.locking = true;
            self.read_prefix = true;
            return;
        }

        if (self.group & GROUP_REP_PREFIX) != 0 {
            self.f1 = true;
            self.repne = (self.opcode & 1) == 0;
            self.read_prefix = true;
            return;
        }

        if (self.group & GROUP_SEGMENT_PREFIX) != 0 {
            self.segment_override = Some(Segment::from_bits(self.opcode >> 3));
            self.read_prefix = true;
            return;
        }

        if self.opcode == OPCODE_HLT {
            self.loader = 2;
            self.rni = false;
            self.nx = false;
            self.execution_unit = ExecutionUnitState::HaltingStart;
        } else {
            self.flag_control_opcode = Some(self.opcode);
        }
    }

    /// Sets the bus status of the requested EU transfer.
    fn start_bus(&mut self) {
        let memory = (self.group & GROUP_MEMORY) != 0;

        self.bus_status = if self.request.acknowledge {
            BusStatus::InterruptAcknowledge
        } else if self.request.write {
            if memory {
                BusStatus::MemoryWrite
            } else {
                BusStatus::IoWrite
            }
        } else if memory {
            BusStatus::MemoryRead
        } else {
            BusStatus::IoRead
        };
    }

    /// Returns the address of an EU transfer at `offset` in the requested segment.
    fn bus_address(&self, offset: u16) -> u32 {
        if self.io_segment == 9 {
            u32::from(offset)
        } else {
            self.physical(usize::from(self.io_segment), offset)
        }
    }

    /// Completes an EU transfer with the high byte `high` and updates IND.
    fn access_done(&mut self, high: u8) {
        self.set_opr(self.opr() | (u16::from(high) << 8));

        if self.request.complete {
            self.rni = true;
            self.in_instruction = false;
        }

        match self.request.index_update {
            0 => self.set_ind(self.ind().wrapping_add(2)),
            1 => {
                let size: i32 = if self.word_size { 2 } else { 1 };
                let direction: i32 = if self.df() { -1 } else { 1 };
                self.set_ind(self.ind().wrapping_add((size * direction) as u16));
            }
            2 => self.set_ind(self.ind().wrapping_sub(2)),
            _ => {}
        }

        self.execution_unit = ExecutionUnitState::Running;
    }

    /// Returns the level of the address pins in the T1 of the halt bus cycle. AD15:AD0 carry
    /// the last level that the CPU drove on them: the write data after a write cycle, else the
    /// address of the last bus cycle. A19:A16 carry the status with the interrupt flag in S5
    /// and no segment in S4:S3.
    fn halt_address(&self) -> u32 {
        let low = if matches!(
            self.last_bus_status,
            BusStatus::MemoryWrite | BusStatus::IoWrite
        ) {
            self.address_bus
        } else {
            self.io_address
        } & HALT_ADDRESS_LOW_MASK;
        let interrupt_status = if (self.flags() & FLAG_INTERRUPT) != 0 {
            STATUS_INTERRUPT_ENABLE
        } else {
            0
        };
        low | interrupt_status | STATUS_NO_SEGMENT
    }

    /// Samples the NMI input. The second consecutive high sample latches a request.
    fn sample_nmi(&mut self) {
        if !self.nmi_line {
            self.nmi_samples = 0;
        } else if self.nmi_samples < NMI_SAMPLE_COUNT {
            self.nmi_samples += 1;
            self.nmi_pending |= self.nmi_samples == NMI_SAMPLE_COUNT;
        }
    }

    /// Runs one clock of the execution unit.
    #[inline(always)]
    fn execute_eu<const CAPTURE: bool>(&mut self, snapshot: &mut CycleSnapshot) {
        match self.execution_unit {
            ExecutionUnitState::Suspend => {
                if self.bus_t_state == TState::T4 {
                    self.execution_unit = ExecutionUnitState::Running;
                }
                return;
            }
            ExecutionUnitState::CorrectPc => {
                if self.bus_status == BusStatus::Passive
                    && self.bus_t_state != TState::T4
                    && !self.t4
                {
                    self.set_pc(self.pc().wrapping_sub(self.queue_bytes as u16));
                    self.queue_bytes = 0;
                    self.execution_unit = ExecutionUnitState::Running;
                }
                return;
            }
            ExecutionUnitState::IoDelay2 => {
                if !self.ready
                    && (self.bus_t_state == TState::T3 || self.bus_t_state == TState::TWait)
                {
                    return;
                }
                self.execution_unit = ExecutionUnitState::IoDelay1;
                return;
            }
            ExecutionUnitState::IoDelay1 => {
                if self.bus_t_state != TState::T4 {
                    self.execution_unit = ExecutionUnitState::FirstStart;
                }
                return;
            }
            ExecutionUnitState::FirstStart => {
                if self.bus_status != BusStatus::Passive {
                    return;
                }

                self.io_write = if self.is_8086() {
                    self.opr()
                } else {
                    u16::from(self.opr() as u8)
                };
                self.io_segment = self.request.segment;

                if self.io_segment == 3 {
                    let default_segment = if (self.group & GROUP_EFFECTIVE_ADDRESS) != 0 {
                        self.segment
                    } else {
                        Segment::DS
                    };
                    self.io_segment = self.segment_override.unwrap_or(default_segment) as u8;
                } else if self.io_segment == 1 {
                    self.io_segment = 9;
                }

                self.io_index = self.ind();
                self.io_address = self.bus_address(self.io_index);
                self.bus_word = self.is_8086() && self.word_size && (self.io_address & 1) == 0;
                self.execution_unit = ExecutionUnitState::FirstDone;
                self.start_bus();
                return;
            }
            ExecutionUnitState::FirstDone => {
                if !self.word_size || self.bus_word {
                    self.io_requested = false;
                }

                if self.bus_status != BusStatus::Passive {
                    return;
                }

                self.io_write = if self.is_8086() {
                    self.opr().swap_bytes()
                } else {
                    u16::from((self.opr() >> 8) as u8)
                };
                self.set_opr(self.io_read);

                if !self.word_size || self.bus_word {
                    // The 8088 fills the high byte of the operand with ones on a byte read of
                    // the memory.
                    let fills_high_byte =
                        !self.is_8086() && self.last_bus_status == BusStatus::MemoryRead;
                    self.access_done(if fills_high_byte { 0xFF } else { 0 });
                } else {
                    self.set_opr(self.opr() & 0xFF);
                    self.io_index = self.ind().wrapping_add(1);
                    self.io_address = self.bus_address(self.io_index);
                    self.execution_unit = ExecutionUnitState::SecondDone;
                    self.start_bus();
                }
                return;
            }
            ExecutionUnitState::SecondDone => {
                self.io_requested = false;

                if self.bus_status == BusStatus::Passive {
                    self.access_done(self.io_read as u8);
                }
                return;
            }
            ExecutionUnitState::HaltingStart | ExecutionUnitState::Halted => return,
            ExecutionUnitState::Running => {}
        }

        if self.state == MicrocodeState::SingleCycleWait {
            self.state = MicrocodeState::Running;
            return;
        }

        if self.state == MicrocodeState::WaitingForQueueData && self.queue_bytes == 0 {
            return;
        }

        if self.pending == INVALID_METHOD {
            debug_assert!(
                self.microcode_pointer < MICROCODE_ADDRESS_LIMIT,
                "invalid generated entry address"
            );

            if CAPTURE {
                snapshot.microcode_pointer = Some(self.microcode_pointer);
            }
            let (method, next) =
                Self::resolve_dispatch(self.microcode_pointer, self.dispatch_ids());

            debug_assert!(method != INVALID_METHOD, "unmapped generated entry");

            self.pending = method;
            self.microcode_pointer = next;
        }

        self.state = MicrocodeState::Running;
        self.execute_microcode(self.pending);

        if self.state != MicrocodeState::WaitingForQueueData {
            self.pending = INVALID_METHOD;
        }
    }

    /// Runs one CPU clock and fills `snapshot` when `CAPTURE` is true.
    #[inline(always)]
    fn clock_impl<H: Host, const CAPTURE: bool>(
        &mut self,
        host: &mut H,
        snapshot: &mut CycleSnapshot,
    ) {
        self.next_instruction = false;
        self.intr_line = host.interrupt_pending();
        let previous_ready = self.ready;
        self.ready = host.ready();
        self.sample_nmi();
        let interrupts_enabled = self.clock_flags();
        self.interrupt_pending = self.nmi_pending
            || self.trap
            || (self.intr_line && (self.flags() & FLAG_INTERRUPT) != 0 && !self.all_shadow);
        let mut next_bus_t_state = self.bus_t_state;
        let writing =
            self.bus_status == BusStatus::MemoryWrite || self.bus_status == BusStatus::IoWrite;
        let mut prefetch_complete = false;
        let completing_word = self.last_bus_word;

        let queue_status = self.next_queue_status as u8;
        self.qs0_pin = (queue_status & 1) != 0;
        self.qs1_pin = (queue_status & 2) != 0;
        self.queue_byte_pin = self.next_queue_byte;
        if CAPTURE {
            snapshot.qs0 = self.qs0_pin;
            snapshot.qs1 = self.qs1_pin;
            snapshot.queue_byte = self.queue_byte_pin;
            snapshot.t_state = self.bus_t_state;
            snapshot.ready = self.ready;
        }
        self.next_queue_status = QueueReadState::NoOperation;
        self.next_queue_byte = 0;
        self.t6 = self.t5;
        self.t5 = self.t4;
        self.t4 = false;
        let cycle_bus_status = self.bus_status;
        // The BIU generates the fetch address from CS before the execution unit writes it.
        let code_segment = self.sr(1);
        // The bus controller ends the command one clock after S2:S0 went passive.
        let command_active = !self.status_released;

        match self.bus_t_state {
            TState::T1 if self.bus_status == BusStatus::Halt => {
                self.address_bus = self.halt_address();
                self.bhe_pin = true;
                if CAPTURE {
                    snapshot.ale = true;
                }
                if self.execution_unit == ExecutionUnitState::HaltingStart {
                    self.execution_unit = ExecutionUnitState::Halted;
                }
                self.last_bus_status = BusStatus::Halt;
                self.bus_status = BusStatus::Passive;
                next_bus_t_state = TState::TIdle;
            }
            TState::T1 => {
                host.start_access(
                    self.io_address,
                    self.bus_status,
                    if self.bus_word { 2 } else { 1 },
                );
                self.address_bus = self.io_address;
                self.bhe_pin = !self.is_8086() || (!self.bus_word && (self.io_address & 1) == 0);
                self.status_released = false;
                if CAPTURE {
                    snapshot.ale = true;
                }
                next_bus_t_state = TState::T2;
            }
            TState::T2 => {
                let segment_status: u32 = match self.io_segment {
                    0 => 0,
                    2 => 1,
                    3 => 3,
                    _ => 2,
                };
                self.address_bus = (self.address_bus & 0x0FFFF)
                    | (segment_status << 16)
                    | if (self.flags() & FLAG_INTERRUPT) != 0 {
                        0x40000
                    } else {
                        0
                    };

                if writing {
                    host.drive_write_data(self.io_write);
                    let pins = if self.is_8086() && (self.io_address & 1) != 0 {
                        self.io_write.swap_bytes()
                    } else {
                        self.io_write
                    };
                    self.address_bus = (self.address_bus
                        & if self.is_8086() { 0xF0000 } else { 0xFFF00 })
                        | u32::from(pins);
                }

                if self.bus_status == BusStatus::InterruptAcknowledge {
                    self.interrupt_lock = !self.interrupt_lock;
                    host.set_lock(self.interrupt_lock);
                }
                next_bus_t_state = TState::T3;
            }
            TState::T3 | TState::TWait => 'transfer: {
                self.status_released |= previous_ready;
                if self.bus_status == BusStatus::InstructionFetch
                    && self
                        .queue_bytes
                        .wrapping_sub(usize::from(self.dequeueing))
                        .wrapping_add(if self.bus_word { 2 } else { 1 })
                        >= self.queue_fill_limit()
                {
                    self.queue_filled = true;
                }
                if !self.ready {
                    next_bus_t_state = TState::TWait;
                    break 'transfer;
                }
                self.last_bus_word = self.bus_word;
                if writing {
                    self.io_read = self.io_write;
                    self.committed_write = self.io_write;
                } else {
                    self.io_read = host.read();
                }
                host.set_passive_or_halt(true);

                if self.is_8086() {
                    if self.bus_word {
                        if CAPTURE {
                            snapshot.data = self.io_read;
                        }
                        self.address_bus = (self.address_bus & 0xF0000) | u32::from(self.io_read);
                    } else if (self.io_address & 1) != 0 {
                        let data = self.io_read << 8;
                        if CAPTURE {
                            snapshot.data = data;
                        }
                        self.address_bus = (self.address_bus & 0xF00FF) | u32::from(data);
                    } else {
                        let data = self.io_read & 0xFF;
                        if CAPTURE {
                            snapshot.data = data;
                        }
                        self.address_bus = (self.address_bus & 0xFFF00) | u32::from(data);
                    }

                    self.io_read = self.address_bus as u16;

                    if (self.io_address & 1) != 0 {
                        self.io_read = self.io_read.swap_bytes();
                    }
                } else {
                    if CAPTURE {
                        snapshot.data = self.io_read;
                    }
                    self.address_bus = (self.address_bus & 0xFFF00) | u32::from(self.io_read);
                }

                self.last_bus_status = self.bus_status;
                self.bus_status = BusStatus::Passive;
                next_bus_t_state = TState::T4;
            }
            TState::T4 => {
                if self.last_bus_status == BusStatus::MemoryWrite
                    || self.last_bus_status == BusStatus::IoWrite
                {
                    host.write(self.committed_write);
                }
                if self.last_bus_status == BusStatus::InstructionFetch {
                    prefetch_complete = true;
                }

                next_bus_t_state = TState::TIdle;
                self.t4 = true;
            }
            TState::TIdle => {
                if self.aborted_prefetch && self.execution_unit == ExecutionUnitState::IoDelay1 {
                    self.bhe_pin = !self.word_size;
                    self.aborted_prefetch = false;
                }
            }
        }

        if CAPTURE {
            snapshot.address = self.address_bus;
            snapshot.bhe = self.bhe_pin;
            snapshot.status = if self.bus_t_state == TState::T1
                || self.bus_t_state == TState::T2
                || ((self.bus_t_state == TState::T3 || self.bus_t_state == TState::TWait)
                    && !self.status_released)
            {
                cycle_bus_status
            } else {
                BusStatus::Passive
            };

            if matches!(
                self.bus_t_state,
                TState::T2 | TState::T3 | TState::TWait | TState::T4
            ) {
                snapshot.segment = ((self.address_bus >> 16) & 3) as u8;

                if self.bus_t_state != TState::T4 && command_active {
                    if cycle_bus_status == BusStatus::InstructionFetch
                        || cycle_bus_status == BusStatus::MemoryRead
                    {
                        snapshot.memory = 4;
                    }

                    if cycle_bus_status == BusStatus::MemoryWrite {
                        snapshot.memory = if self.bus_t_state == TState::T2 { 2 } else { 3 };
                    }

                    if cycle_bus_status == BusStatus::IoRead {
                        snapshot.io = 4;
                    }

                    if cycle_bus_status == BusStatus::IoWrite {
                        snapshot.io = if self.bus_t_state == TState::T2 { 2 } else { 3 };
                    }
                }
            } else {
                snapshot.segment = 4;
            }
        }

        if self.dequeueing {
            self.dequeueing = false;
            self.queue_bytes = self.queue_bytes.wrapping_sub(1);
        }

        // The BIU sees free space in the queue one clock after the T4 of a fetch, with three or
        // more queued bytes two clocks after it.
        let refill_delay = self.t4 || (self.t5 && self.queue_bytes >= 3);
        if self.bus_t_state == TState::TIdle
            && self.queue_bytes < self.queue_fill_limit()
            && (self.last_bus_status != BusStatus::InstructionFetch || !refill_delay)
        {
            self.queue_filled = false;
        }

        let halt_decoded = self.opcode == OPCODE_HLT;
        let start_halt_cycle = self.execution_unit == ExecutionUnitState::HaltingStart
            && self.bus_t_state == TState::TIdle
            && self.bus_status == BusStatus::Passive;
        // After the halt a completed bus cycle delays the next fetch by the refill delay. In the
        // T1 of the halt bus cycle the delay is one clock longer.
        self.halt_blocks_prefetch = halt_decoded
            || (self.halt_blocks_prefetch
                && (refill_delay || (self.t6 && cycle_bus_status == BusStatus::Halt)));
        if (self.loader & 2) != 0 && !halt_decoded {
            self.execute_eu::<CAPTURE>(snapshot);
        }

        if self.locking {
            self.locking = false;
            self.lock = true;
            host.set_lock(true);
        }

        let previous_lock = self.lock;
        match self.loader {
            0 => self.read_opcode(0, interrupts_enabled, host),
            1 | 3 => {
                // The first byte of an instruction ends the prefixes of the last one, also when
                // the ModR/M byte is not in the queue yet.
                if (self.group & GROUP_CLEARS_PREFIXES) != 0 {
                    self.segment_override = None;
                    self.f1 = false;
                    self.repne = false;
                    self.lock = false;
                }

                if self.interrupt_entry != 0 {
                    self.start_interrupt();
                } else if (self.next_group & GROUP_MICROCODED) == 0 {
                    self.start_discrete();
                } else if (self.next_group & GROUP_EFFECTIVE_ADDRESS) == 0 {
                    self.start_microcode(0);
                } else {
                    self.loader = 1;

                    if self.queue_bytes != 0 {
                        let mod_rm = self.queue_read(QueueReadState::SubsequentByte);
                        self.start_microcode(mod_rm);
                    }
                }
            }
            2 => {
                if halt_decoded {
                    self.accept_interrupt(0, interrupts_enabled, host);
                } else if self.rni {
                    self.read_opcode(0, interrupts_enabled, host);
                } else if self.nx {
                    self.read_opcode(2, interrupts_enabled, host);
                }
            }
            _ => {}
        }

        if previous_lock && !self.lock {
            host.set_lock(false);
        }

        if prefetch_complete {
            self.queue.push_back(self.io_read as u8, self.pc());
            self.queue_bytes = self.queue_bytes.wrapping_add(1);
            self.set_pc(self.pc().wrapping_add(1));

            if completing_word {
                self.queue.push_back((self.io_read >> 8) as u8, self.pc());
                self.queue_bytes = self.queue_bytes.wrapping_add(1);
                self.set_pc(self.pc().wrapping_add(1));
            }
        }

        if start_halt_cycle {
            self.bus_status = BusStatus::Halt;
        }

        if next_bus_t_state == TState::TIdle && self.bus_status != BusStatus::Passive {
            next_bus_t_state = TState::T1;
            host.set_passive_or_halt(self.bus_status == BusStatus::Halt);

            if self.bus_status == BusStatus::InstructionFetch {
                self.io_index = self.pc();
                self.io_address = segment_address(code_segment, self.pc());
                self.bus_word = self.is_8086() && (self.io_address & 1) == 0;
            }
        }

        if self.can_prefetch() {
            self.bus_status = BusStatus::InstructionFetch;
            self.io_segment = 1;
        }

        if self.flushing {
            self.flushing = false;
            self.prefetching = true;
        }

        if CAPTURE {
            snapshot.lock = self.lock || self.interrupt_lock;
            snapshot.next_bus = next_bus_t_state;
            snapshot.next_io_type = self.bus_status;
            snapshot.interrupt_flag = (self.flags() & FLAG_INTERRUPT) != 0;
        }

        self.bus_t_state = next_bus_t_state;
        self.cycle_count = self.cycle_count.wrapping_add(1);
        host.tick();
    }
}

#[cfg(test)]
mod tests {
    use super::{microcode_generated::MC_8086_DISPATCH_IDS, *};

    #[test]
    fn reset_state_matches_the_reference() {
        for model in [Intel808xModel::I8086, Intel808xModel::I8088] {
            let cpu = Intel808x::new(model);
            assert_eq!(cpu.register(Register::Cs), 0xFFFF);
            assert_eq!(cpu.register(Register::Pc), 0x0000);
            assert_eq!(cpu.register(Register::Ones), 0xFFFF);
            assert_eq!(cpu.register(Register::Flags), 0xF002);
            assert_eq!(cpu.group, GROUP_CLEARS_PREFIXES);
            assert_eq!(cpu.instruction_segment(), 0xFFFF);
        }
        assert_eq!(Intel808x::new(Intel808xModel::I8086).intr_entry, 0x1005);
        assert_eq!(Intel808x::new(Intel808xModel::I8088).intr_entry, 0x1006);
    }

    #[test]
    fn byte_registers_map_to_the_word_halves() {
        let mut cpu = Intel808x::new(Intel808xModel::I8088);
        cpu.set_register(Register::Bx, 0x1234);
        assert_eq!(cpu.rb(3), 0x34);
        assert_eq!(cpu.rb(7), 0x12);
        cpu.set_rb(7, 0xAB);
        cpu.set_rb(1, 0xCD);
        assert_eq!(cpu.register(Register::Bx), 0xAB34);
        assert_eq!(cpu.register(Register::Cx), 0x00CD);
    }

    #[test]
    fn resolve_dispatch_advances_within_the_row() {
        let (_, next) = Intel808x::resolve_dispatch(0x000F, &MC_8086_DISPATCH_IDS);
        assert_eq!(next, 0x0000);
        let (_, next) = Intel808x::resolve_dispatch(0x1234, &MC_8086_DISPATCH_IDS);
        assert_eq!(next, 0x1235);
        assert_eq!(
            Intel808x::resolve_dispatch(MICROCODE_ADDRESS_LIMIT, &MC_8086_DISPATCH_IDS),
            (INVALID_METHOD, 0)
        );
    }

    /// Host that reads 90h and holds READY low in a range of clocks.
    struct ReadyHost {
        /// Index of the current clock.
        clock: u64,
        /// Clocks with READY low.
        not_ready: std::ops::RangeInclusive<u64>,
    }

    impl Host for ReadyHost {
        fn ready(&mut self) -> bool {
            !self.not_ready.contains(&self.clock)
        }

        fn start_access(&mut self, _address: u32, _status: BusStatus, _width: u8) {}

        fn drive_write_data(&mut self, _value: u16) {}

        fn read(&mut self) -> u16 {
            0x90
        }

        fn write(&mut self, _value: u16) {}

        fn set_lock(&mut self, _locked: bool) {}

        fn set_passive_or_halt(&mut self, _passive: bool) {}

        fn interrupt_pending(&mut self) -> bool {
            false
        }

        fn tick(&mut self) {
            self.clock += 1;
        }
    }

    /// Runs the first code fetch after a reset with READY low in the clocks `not_ready` and
    /// returns the T-state, the bus status, the memory command and the data valid level from its
    /// T1, which is clock 2, to its T4.
    fn first_fetch(not_ready: std::ops::RangeInclusive<u64>) -> Vec<(TState, BusStatus, u8, bool)> {
        let mut cpu = Intel808x::new(Intel808xModel::I8088);
        let mut host = ReadyHost {
            clock: 0,
            not_ready,
        };
        let mut clocks = Vec::new();
        loop {
            let pins = cpu.clock_with_cycles(&mut host);
            if pins.t_state != TState::TIdle {
                clocks.push((pins.t_state, pins.status, pins.memory, pins.data_valid()));
            }
            if pins.t_state == TState::T4 {
                return clocks;
            }
        }
    }

    #[test]
    fn ready_low_from_t2_holds_the_status_to_the_last_wait_state() {
        assert_eq!(
            first_fetch(3..=5),
            [
                (TState::T1, BusStatus::InstructionFetch, 0, false),
                (TState::T2, BusStatus::InstructionFetch, 4, false),
                (TState::T3, BusStatus::InstructionFetch, 4, false),
                (TState::TWait, BusStatus::InstructionFetch, 4, false),
                (TState::TWait, BusStatus::InstructionFetch, 4, true),
                (TState::T4, BusStatus::Passive, 0, false),
            ]
        );
    }

    #[test]
    fn ready_low_from_t3_releases_the_status_in_t3() {
        assert_eq!(
            first_fetch(4..=5),
            [
                (TState::T1, BusStatus::InstructionFetch, 0, false),
                (TState::T2, BusStatus::InstructionFetch, 4, false),
                (TState::T3, BusStatus::Passive, 4, false),
                (TState::TWait, BusStatus::Passive, 0, false),
                (TState::TWait, BusStatus::Passive, 0, true),
                (TState::T4, BusStatus::Passive, 0, false),
            ]
        );
    }

    #[test]
    fn set_prefetch_queue_advances_pc() {
        let mut cpu = Intel808x::new(Intel808xModel::I8088);
        cpu.set_prefetch_queue(&[0x90, 0x90, 0x90, 0x90]);
        assert_eq!(cpu.register(Register::Pc), 4);
        assert_eq!(cpu.real_ip(), 0);
        assert!(cpu.queue_filled);
    }
}
