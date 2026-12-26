//! Clocked NEC V20 and V30 core: instruction loader, operand access, execution unit and the
//! per-clock state machine of the bus interface unit.
//!
//! The runtime is ported from `GeneratedCpu.h` of the microcoded VX0 core by Daniel Balsom.
//! The microcode words are generated from the NEC microcode ROM (see
//! `microcode_generated.rs`). One microcode image serves both models and the 8080 emulation
//! mode.

mod alu;
mod microcode_generated;
mod redirect;
mod register_access;
mod run_control;
mod state;
#[cfg(test)]
mod test_support;

use microcode_generated::{OPCODE_DECODE_TABLE, XI_BANKS};
pub use state::NecVx0State;

use crate::{BusStatus, Host, QueueReadState, Register, TState, bus_bridge::BusBridge};

/// Register file slot of ES.
const ES: usize = 0;
/// Register file slot of CS.
const CS: usize = 1;
/// Register file slot of SS.
const SS: usize = 2;
/// Register file slot of DS.
const DS: usize = 3;
/// Register file slot of the instruction pointer.
const IP: usize = 4;
/// Register file slot of the indirect address register.
const IND: usize = 5;
/// Register file slot of the operand register.
const OPR: usize = 6;
/// Register file slot of temporary register A.
const TA: usize = 12;
/// Register file slot of temporary register B.
const TB: usize = 13;
/// Register file slot of temporary register C.
const TC: usize = 14;
/// Register file slot of the flags.
const FLAGS: usize = 15;
/// Register file slot of the microcode loop counter.
const LC: usize = 17;
/// Register file slot of AX.
const AX: usize = 24;
/// Register file slot of CX.
const CX: usize = 25;
/// Register file slot of DX.
const DX: usize = 26;
/// Register file slot of BX.
const BX: usize = 27;
/// Register file slot of SP.
const SP: usize = 28;
/// Register file slot of BP.
const BP: usize = 29;
/// Register file slot of SI.
const SI: usize = 30;
/// Register file slot of DI.
const DI: usize = 31;

/// Carry flag.
const CF: u16 = 0x0001;
/// Parity flag.
const PF: u16 = 0x0004;
/// Auxiliary carry flag.
const AF: u16 = 0x0010;
/// Zero flag.
const ZF: u16 = 0x0040;
/// Sign flag.
const SF: u16 = 0x0080;
/// Trap flag.
const TF: u16 = 0x0100;
/// Interrupt enable flag.
const IF: u16 = 0x0200;
/// Direction flag.
const DF: u16 = 0x0400;
/// Overflow flag.
const OF: u16 = 0x0800;
/// Mode flag, set in native mode and clear in 8080 emulation mode.
const MF: u16 = 0x8000;

/// Flags the ALU produces.
const ALU_FLAGS: u16 = CF | PF | AF | ZF | SF | OF;
/// Flags the control instructions set.
const CONTROL_FLAGS: u16 = TF | IF | DF;
/// Reserved flag bits that read as one.
const FIXED_FLAGS: u16 = 0x7002;

/// Segment override value without an override.
const NO_SEGMENT_OVERRIDE: u8 = 0xFF;

/// Clocks from the end of a fetch in T4 until the queue holds its bytes.
const PREFETCH_PUBLISH_CLOCKS: u8 = 2;

/// Clocks after which a write of CS or a read of IP has no effect on the BIU.
const EVENT_EXPIRY_CLOCKS: u64 = 3;

/// Clock value that lies `EVENT_EXPIRY_CLOCKS` before the first clock.
const EVENT_CLOCK_RESET: u64 = 0u64.wrapping_sub(EVENT_EXPIRY_CLOCKS);

/// Storage size of the prefetch queue in bytes.
const PREFETCH_QUEUE_STORAGE: usize = 6;

/// Length of the EA setup and the part of it that reserves the bus for the operand transfer.
#[derive(Clone, Copy)]
struct EaSetup {
    /// Clocks of the setup.
    clocks: u8,
    /// Last clocks of the setup that reserve the bus.
    reserved_clocks: u8,
}

impl EaSetup {
    /// Creates a setup of `clocks` clocks that reserves the bus in its last `reserved_clocks`.
    const fn new(clocks: u8, reserved_clocks: u8) -> Self {
        Self {
            clocks,
            reserved_clocks,
        }
    }
}

/// EA setup without a displacement.
const EA_SETUP_WITHOUT_DISPLACEMENT: EaSetup = EaSetup::new(4, 2);

/// EA setup when a fetch is about to fill the queue.
const EA_SETUP_DURING_FETCH: EaSetup = EaSetup::new(3, 1);

/// EA setup after a byte displacement.
const EA_SETUP_AFTER_BYTE_DISPLACEMENT: EaSetup = EaSetup::new(2, 1);

/// EA setup after a word displacement.
const EA_SETUP_AFTER_WORD_DISPLACEMENT: EaSetup = EaSetup::new(2, 2);

/// EA setup after a displacement when the loader waited for a displacement byte.
const EA_SETUP_AFTER_STALLED_DISPLACEMENT: EaSetup = EaSetup::new(3, 2);

/// Number of read results the BIU holds for the execution unit.
const READ_RESULT_CAPACITY: usize = 4;

/// S4:S3 segment status of each BIU segment register number.
const SEGMENT_STATUS: [u8; 4] = [0, 2, 1, 3];

/// 8080 register of each operand field value: B, C, D, E, H, L, M and A.
const EMULATION_REGISTERS: [u8; 8] = [5, 1, 6, 2, 7, 3, 0, 0];
/// Native word register of each 8080 register pair: BC, DE, HL and SP.
const EMULATION_PAIRS: [u8; 4] = [1, 2, 3, 5];
/// ALU operation of each 8080 arithmetic operation field value: ADD, ADC, SUB, SBB, ANA, XRA, ORA
/// and CMP.
const EMULATION_ARITHMETIC: [Alu; 8] = [
    Alu::Add,
    Alu::Adc,
    Alu::Sub,
    Alu::Sbb,
    Alu::And,
    Alu::Xor,
    Alu::Or,
    Alu::Cmp,
];
/// ALU operation of each 8080 rotate operation field value: RLC, RRC, RAL and RAR.
const EMULATION_ROTATIONS: [Alu; 4] = [Alu::Rol, Alu::Ror, Alu::Rcl, Alu::Rcr];

save_state::runtime_state_enum! {
    /// CPU model selected at construction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum NecVx0Model {
        /// NEC V20 with an 8-bit data bus and a 4-byte queue.
        V20 = 0,
        /// NEC V30 with a 16-bit data bus and a 6-byte queue.
        V30 = 1,
    }
}

impl NecVx0Model {
    /// Returns the prefetch queue size of the model in bytes.
    const fn queue_capacity(self) -> usize {
        match self {
            NecVx0Model::V20 => 4,
            NecVx0Model::V30 => 6,
        }
    }
}

/// Bus segment selector of an execution unit transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Segment {
    /// Extra segment.
    ES,
    /// Unsegmented I/O or vector access.
    Io,
    /// Stack segment.
    SS,
    /// Segment override or the default segment of the instruction.
    Default,
}

save_state::runtime_state_enum! {
    /// ALU operation selected by the microcode or the instruction decoder.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum Alu {
        /// Addition.
        Add = 0,
        /// Bitwise or.
        Or = 1,
        /// Addition with carry.
        Adc = 2,
        /// Subtraction with borrow.
        Sbb = 3,
        /// Bitwise and.
        And = 4,
        /// Subtraction.
        Sub = 5,
        /// Bitwise exclusive or.
        Xor = 6,
        /// Compare (subtraction without write back).
        Cmp = 7,
        /// Rotate left.
        Rol = 8,
        /// Rotate right.
        Ror = 9,
        /// Rotate left through carry.
        Rcl = 10,
        /// Rotate right through carry.
        Rcr = 11,
        /// Shift left.
        Shl = 12,
        /// Shift right.
        Shr = 13,
        /// Arithmetic shift right.
        Sar = 14,
        /// Rotate left within twelve bits.
        Rol12 = 15,
        /// One division step.
        Div = 16,
        /// One multiplication step.
        Mul = 17,
        /// Decimal adjust.
        AdjustDecimal = 18,
        /// ASCII adjust.
        AdjustAscii = 19,
        /// Single bit mask of the operand bit number.
        BitMask = 20,
        /// Increment.
        Inc = 21,
        /// Decrement.
        Dec = 22,
        /// Ones complement.
        Not = 23,
        /// Twos complement.
        Neg = 24,
        /// Increment by two.
        Inc2 = 25,
        /// Decrement by two.
        Dec2 = 26,
        /// Absolute value of a signed multiply or divide operand.
        MulDiv = 27,
        /// Pass the operand through.
        Pass = 28,
    }
}

/// Instruction family of the group decode ROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum InstructionGroup {
    /// POP of a segment register and MOV to or from a segment register.
    SegmentTransfer = 0x1,
    /// Bit field instructions INS and EXT.
    Bitfield = 0x3,
    /// Instructions whose ModR/M byte selects the microcode entry.
    ModrmEntry = 0xB,
    /// INC and DEC.
    IncDec = 0xC,
    /// 8080 DAD.
    Dad = 0xD,
}

/// Decode entry of one opcode.
#[derive(Debug, Clone, Copy)]
struct InstructionInfo {
    /// Microcode entry address.
    entry: u16,
    /// Word operation.
    word: bool,
    /// The instruction has a ModR/M byte.
    modrm: bool,
    /// The EA routine reads the operand.
    read_ea: bool,
    /// The EA routine reserves the operand write.
    write_ea: bool,
    /// Direction bit: OP1 and OP2 swap.
    direction: bool,
    /// OP1 is the accumulator.
    accumulator: bool,
    /// The ModR/M reg field selects a segment register.
    segment: bool,
    /// The loader handles the opcode without microcode.
    miscellaneous: bool,
    /// Miscellaneous operation or instruction family, selected by `miscellaneous`.
    group_operation: u8,
    /// Row of the XI operation table.
    xi_bank: u8,
}

impl InstructionInfo {
    /// Returns true when the entry belongs to instruction family `group`.
    const fn is_group(&self, group: InstructionGroup) -> bool {
        !self.miscellaneous && self.group_operation == group as u8
    }
}

/// Decode entry used when no opcode is decoded.
const EMPTY_INSTRUCTION_INFO: InstructionInfo = InstructionInfo {
    entry: 0,
    word: false,
    modrm: false,
    read_ea: false,
    write_ea: false,
    direction: false,
    accumulator: false,
    segment: false,
    miscellaneous: false,
    group_operation: 0,
    xi_bank: 0,
};

save_state::runtime_state_enum! {
    /// Storage of an instruction operand.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum OperandKind {
        /// General purpose word register.
        Word = 0,
        /// General purpose byte register.
        Byte = 1,
        /// Segment register.
        Segment = 2,
        /// Memory operand in OPR.
        Memory = 3,
    }
}

save_state::runtime_state! {
    /// Instruction operand OP1 or OP2.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Operand {
        /// Storage of the operand.
        kind: OperandKind,
        /// Register number within the storage kind.
        index: u8,
    }
}

impl Operand {
    /// Word register AX.
    const ACCUMULATOR: Self = Self {
        kind: OperandKind::Word,
        index: 0,
    };
}

save_state::runtime_state_enum! {
    /// Step of the instruction loader.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum Loader {
        /// Takes the opcode or a prefix.
        Opcode = 0,
        /// Idle clock after a prefix.
        PrefixDelay = 1,
        /// Takes the ModR/M byte.
        Modrm = 2,
        /// Idle clock before a displacement byte.
        DisplacementDelay = 3,
        /// Takes a displacement byte.
        Displacement = 4,
        /// Counts down the effective address setup.
        EaDelay = 5,
        /// Waits for the initial operand read.
        EaRead = 6,
        /// Runs the microcode.
        Execute = 7,
        /// Retires the instruction.
        Finish = 8,
        /// Takes the first byte of the next instruction in a single instruction run.
        NextOpcode = 9,
    }
}

save_state::runtime_state_enum! {
    /// State of the execution unit with respect to a pending write.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum ExecutionUnitState {
        /// No pending write needs data.
        Running = 0,
        /// A pending write waits for its data in OPR.
        SupplyingWriteData = 1,
    }
}

save_state::runtime_state_enum! {
    /// Run state of the microcode sequencer.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum MicroState {
        /// Executes microcode words.
        Running = 0,
        /// Waits for queue bytes.
        WaitingForQueueData = 1,
        /// Waits for the operand of an F word.
        WaitingForOperand = 2,
        /// Waits for a free BIU request slot.
        WaitingForRequestSlot = 3,
        /// Waits for the BIU to suspend prefetching before a flush.
        WaitingForPrefetch = 4,
    }
}

save_state::runtime_state_enum! {
    /// Event that the CPU selected for an instruction boundary.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum InterruptEntry {
        /// The next instruction.
        None = 0,
        /// Single step trap.
        Trap = 1,
        /// Non-maskable interrupt.
        Nmi = 2,
        /// Maskable interrupt.
        Intr = 3,
    }
}

impl InterruptEntry {
    /// Returns the microcode address of the interrupt sequence.
    const fn micro_address(self) -> u16 {
        match self {
            InterruptEntry::None => 0,
            InterruptEntry::Trap => 0x7000,
            InterruptEntry::Nmi => 0x7002,
            InterruptEntry::Intr => 0x7020,
        }
    }
}

save_state::runtime_state_enum! {
    /// Condition that completes a pending queue flush.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(u8)]
    enum FlushWait {
        /// No flush is pending.
        None = 0,
        /// The flush and the target fetch wait for the bus arbitration.
        Arbitration = 1,
        /// The queue resets as soon as no fetch occupies the bus. The target fetch waits for the
        /// bus arbitration.
        EarlyReset = 2,
        /// The flush waits for the BIU to suspend prefetching.
        Suspend = 3,
    }
}

save_state::runtime_state! {
    /// Bus transfer that the execution unit requested from the BIU.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    struct BiuRequest {
        /// Segment base address.
        base: u32,
        /// Offset of the first byte.
        offset: u16,
        /// Number of bytes.
        bytes: u8,
        /// BIU segment register number for the segment status.
        segment: u8,
        /// Write transfer.
        write: bool,
        /// I/O transfer.
        io: bool,
        /// Interrupt acknowledge transfer.
        inta: bool,
    }
}

save_state::runtime_state! {
    /// Pins and internal markers of one clock.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CycleSnapshot {
        /// Latched address of the bus cycle.
        pub address: u32,
        /// Multiplexed address and data bus at the end of the clock.
        pub multiplexed: u32,
        /// Data transferred in this clock.
        pub data: u16,
        /// T-state of this clock.
        pub t_state: TState,
        /// Bus status S2:S0.
        pub status: BusStatus,
        /// Asserted MRDC, AMWC and MWTC in bits 2, 1 and 0.
        pub memory: u8,
        /// Asserted IORC, AIOWC and IOWC in bits 2, 1 and 0.
        pub io: u8,
        /// Segment status S4:S3, or 4 without a segment status.
        pub segment: u8,
        /// Byte taken from the queue that the queue status reports.
        pub queue_byte: u8,
        /// READY input of this clock.
        pub ready: bool,
        /// `data` holds the data of a transfer that completes in this clock.
        pub data_valid: bool,
        /// Microcode address executed in this clock.
        pub microcode_pointer: Option<u16>,
        /// ALE pin.
        pub ale: bool,
        /// BHE pin level. The pin is active low, true is the high level.
        pub bhe: bool,
        /// LOCK pin.
        pub lock: bool,
        /// QS0 pin.
        pub qs0: bool,
        /// QS1 pin.
        pub qs1: bool,
    }
}

impl Default for CycleSnapshot {
    /// Returns a snapshot with all pins inactive and READY high.
    fn default() -> Self {
        Self {
            address: 0,
            multiplexed: 0,
            data: 0,
            t_state: TState::TIdle,
            status: BusStatus::Passive,
            memory: 0,
            io: 0,
            segment: 4,
            queue_byte: 0,
            ready: true,
            data_valid: false,
            microcode_pointer: None,
            ale: false,
            bhe: false,
            lock: false,
            qs0: false,
            qs1: false,
        }
    }
}

impl CycleSnapshot {
    /// Returns the queue status QS1:QS0.
    pub fn queue_status(&self) -> QueueReadState {
        queue_read_state_from_bits(u8::from(self.qs0) | (u8::from(self.qs1) << 1))
    }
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

/// Clocked, microcode based NEC V20 and V30 CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NecVx0 {
    /// Register file, indexed by `Register`.
    registers: [u16; 32],
    /// Instruction operand OP1.
    op1: Operand,
    /// Instruction operand OP2.
    op2: Operand,
    /// ALU operation selected by the instruction decoder (XI).
    decoded_alu_operation: Alu,
    /// Current opcode.
    opcode: u8,
    /// Current ModR/M byte.
    modrm: u8,
    /// Number of prefix classes of the instruction: LOCK, repeat and segment override.
    prefix_count: u8,
    /// Word operand width.
    word_size: bool,
    /// The microcode requested the end of the instruction (E).
    end_requested: bool,
    /// BUSY input.
    busy_pin: bool,
    /// Constant source K of the microcode.
    k: u16,
    /// Address of the next microcode word.
    micro_address: u16,
    /// Clocks since reset.
    clocks: u64,
    /// Microcode words completed since reset.
    micro_steps: u64,
    /// The loader took the first byte of the current instruction.
    instruction_started: bool,
    /// A single instruction CPU retired its instruction.
    instruction_done: bool,
    /// Pins and markers of the last captured clock.
    pins: CycleSnapshot,

    /// CPU model.
    model: NecVx0Model,
    /// The CPU runs a single instruction.
    single_instruction: bool,
    /// The CPU is halted.
    halted: bool,
    /// A FLAGS write may set or clear the mode flag.
    mode_flag_writable: bool,
    /// Instructions retired since reset.
    instruction_count: u64,
    /// IP of the current instruction.
    instruction_start_ip: u16,
    /// CS of the current instruction.
    instruction_start_cs: u16,
    /// First clock of the HALT bus status, while the BIU has yet to announce the halt.
    halt_bus_earliest: Option<u64>,
    /// Clock at which the halted CPU wakes up.
    halt_wake_clock: Option<u64>,
    /// T-state of the HALT bus status.
    halt_phase: TState,
    /// Clocks until a halted CPU suspends prefetching.
    halt_fetch_clocks: u8,
    /// Clocks from the wake up by INTR to the next prefetch, zero without such a wake up.
    halt_refill_delay: u8,
    /// A new NMI arrived together with a masked INTR in the halted CPU.
    halt_nmi_wait: bool,
    /// A segment transfer holds off interrupts until the next instruction starts.
    segment_shadow: bool,
    /// The current sequence is an interrupt entry.
    interrupt_entry: bool,
    /// The current instruction runs in native mode.
    instruction_native: bool,
    /// INTR input of the current clock.
    intr_line: bool,
    /// NMI input level.
    nmi_line: bool,
    /// Latched NMI request.
    nmi_pending: bool,
    /// NMI request latched at the end of the last clock.
    nmi_sampled: bool,
    /// NMI request latched one clock before `nmi_sampled`.
    nmi_at_retirement: bool,
    /// INTR input of the last clock.
    intr_sampled: bool,
    /// FLAGS value that the next clock writes to the register.
    flags_writeback: Option<u16>,
    /// FLAGS register at the start of the clock, before the write back. The decoder reads IF and
    /// TF from it.
    decode_flags: u16,
    /// Event selected for the next instruction boundary, or `None` before the selection.
    boundary_interrupt: Option<InterruptEntry>,
    /// TF at the selection of the boundary event.
    boundary_trap_flag: bool,
    /// The instruction boundary accepts INTR.
    boundary_irq_enabled: bool,
    /// Clock of the selection of the boundary event.
    boundary_sample_clock: u64,
    /// A single step trap is due at the next boundary.
    trap_pending: bool,
    /// The current instruction started with TF set.
    instruction_trap: bool,

    /// Step of the instruction loader.
    loader: Loader,
    /// Write data state of the execution unit.
    execution_unit: ExecutionUnitState,
    /// The execution unit waits for a BIU event.
    execution_unit_suspended: bool,
    /// Run state of the microcode sequencer.
    micro_state: MicroState,
    /// A microcode jump inserts an idle clock.
    micro_branch_delay: bool,
    /// The operand bus was busy when the microcode requested the end.
    operand_busy_at_e: bool,
    /// A finished repeated ALU operation inserts an idle clock.
    alu_repeat_delay: bool,
    /// Queue bytes the microcode waits for.
    waiting_queue_bytes: u32,
    /// Index of the decode entry of the current opcode.
    decode_index: Option<u16>,
    /// A 0F or ED prefix selects the extended opcode table.
    extended_opcode: bool,
    /// Prefetching is suspended.
    prefetch_suspended: bool,
    /// LOCK prefix active.
    locked: bool,
    /// LOCK output of the prefix, held until the next first byte or interrupt.
    prefix_lock_held: bool,
    /// LOCK output of the interrupt acknowledge cycles.
    interrupt_lock: bool,
    /// OPR holds data that the execution unit or the BIU has yet to take.
    opr_valid: bool,
    /// The BIU holds the data of the active write.
    write_data_ready: bool,
    /// An F word requested OPR before the read completed.
    opr_latch_pending: bool,
    /// Data of the active write.
    write_data: u16,
    /// An execution unit transfer is active in the BIU.
    request_pending: bool,
    /// The bus accepted the last bytes of the active write.
    request_write_accepted: bool,
    /// Clocks until the active request may win arbitration.
    request_delay: u32,
    /// Remaining request delay at or below which the active request reserves the bus.
    request_reserve_delay: u32,
    /// Active execution unit transfer.
    active_request: BiuRequest,
    /// Transfer waiting behind the active one.
    queued_request: BiuRequest,
    /// A transfer waits behind the active one.
    request_queued: bool,
    /// Setup delay of the queued transfer.
    queued_request_delay: u32,
    /// Data of the queued write.
    queued_write_data: u16,
    /// The data of the queued write is ready.
    queued_write_data_ready: bool,
    /// The queued write takes its data from the active read.
    queued_forward_read: bool,
    /// Every unsegmented transfer until the instruction state is cleared reads the interrupt
    /// vector table.
    vector_access: bool,
    /// The bus cycle is an interrupt acknowledge.
    bus_inta: bool,

    /// The bus cycle is an instruction fetch.
    bus_prefetch: bool,
    /// The bus cycle writes.
    bus_write: bool,
    /// The bus cycle accesses I/O.
    bus_io: bool,
    /// BHE pin level.
    bhe_pin: bool,
    /// Opcode of the repeat prefix, or zero.
    repeat_prefix: u8,
    /// Segment register of the override prefix, or `NO_SEGMENT_OVERRIDE`.
    segment_override: u8,
    /// Default segment register of the effective address.
    default_segment: u8,
    /// Number of displacement bytes.
    displacement_bytes: u8,
    /// Displacement bytes taken so far.
    displacement_read: u8,
    /// Remaining clocks of the effective address setup.
    ea_delay: u8,
    /// Last clocks of the effective address setup that reserve the bus.
    ea_reserved_clocks: u8,
    /// The loader waited for a displacement byte.
    displacement_stalled: bool,
    /// The effective address setup already requested the operand write.
    ea_write_prepared: bool,
    /// Displacement of the effective address.
    displacement: u16,
    /// Effective address of the memory operand.
    effective_address: u16,
    /// Prefetch pointer.
    pfp: u16,
    /// Clocks until a prefetch may start.
    prefetch_start_delay: u32,
    /// Counter of queue flushes.
    fetch_generation: u32,
    /// Flush counter value at the start of the fetch on the bus.
    bus_generation: u32,
    /// Clocks until a SUSP request reaches the BIU.
    suspend_delay: u32,
    /// The bus cycle ran a wait state in this clock.
    wait_clock: bool,
    /// The last bus cycle ran a wait state.
    bus_cycle_waited: bool,
    /// The end of the fetch on the bus starts the refill of the queue.
    refill_after_fetch: bool,
    /// The microcode waited for a write before this word.
    write_waited: bool,
    /// The microcode waited for a write before the last word and continued in sequence.
    write_lookahead: bool,
    /// The ModR/M entry decode inserts an idle clock.
    group_decode_delay: bool,
    /// Data of the completed fetch before it enters the queue.
    pending_prefetch_data: u16,
    /// Bytes of the completed fetch before they enter the queue.
    pending_prefetch_bytes: u8,
    /// Clocks until the completed fetch enters the queue.
    prefetch_publish_delay: u8,
    /// Address of the microcode word after the current one.
    next_micro_address: u16,

    /// Latched ALU operation.
    alu_operation: Alu,
    /// Decimal or ASCII adjust in progress, else `Alu::Pass`.
    adjust_kind: Alu,
    /// Carry result of the adjust.
    adjust_carry: bool,
    /// Auxiliary carry result of the adjust.
    adjust_auxiliary: bool,
    /// Register file slot of the ALU temporary operand.
    alu_temporary: usize,
    /// Each SIGMA evaluation writes the flags.
    alu_commit_flags_on_sigma: bool,
    /// Zero condition of the last ALU result.
    alu_zero: bool,
    /// The partial remainder of the division is negative.
    division_negative: bool,
    /// High part of the partial remainder.
    division_high: i32,
    /// Flags of the last ALU result.
    alu_flags: u16,
    /// Flags the last ALU operation writes.
    alu_flag_mask: u16,
    /// TMPB of the last ALU evaluation.
    alu_old_tmp_b: u16,
    /// The operand of the absolute value was negative.
    absolute_negative: bool,
    /// Condition latch JPOS/NZ4S: a signed multiply or divide has a positive result, or a BCD
    /// string has a byte that is not zero.
    positive_or_nonzero: bool,

    /// Storage of the prefetch queue.
    prefetch_queue: [u8; PREFETCH_QUEUE_STORAGE],
    /// Queue status QS1:QS0 of the current clock.
    queue_status: u8,
    /// Byte reported with the queue status.
    queue_byte: u8,
    /// Queue status of the next clock.
    next_queue_status: u8,
    /// Byte reported with the queue status of the next clock.
    next_queue_byte: u8,
    /// Storage slot of the front byte.
    prefetch_head: usize,
    /// Number of queued bytes.
    prefetch_count: usize,

    /// T-state of the bus.
    t_state: TState,
    /// Width of the bus cycle in bytes.
    bus_bytes: u8,
    /// Bytes of the active request already transferred.
    request_bytes_completed: u8,
    /// Segment register number of the bus cycle.
    bus_segment: u8,
    /// Idle bus clocks, saturated at 2.
    bus_idle_clocks: u8,
    /// Clock of the last IND write.
    index_write_clock: u64,
    /// Clock of the last OPR write.
    opr_clock: u64,
    /// CS before the last CS write.
    previous_cs: u16,
    /// Clock of the last CS write.
    cs_clock: u64,
    /// Clock of the last IP read.
    pc_read_clock: u64,
    /// The last CS write came from OPR.
    cs_transfer_pending: bool,
    /// Condition that completes the pending queue flush.
    flush_wait: FlushWait,
    /// The interrupt entry runs while the flush is pending.
    flush_overlaps_interrupt: bool,
    /// A SUSP request follows the pending flush.
    suspend_after_flush: bool,
    /// The pending flush takes its target from OPR.
    flush_from_operand: bool,
    /// The pending flush takes its target from SIGMA.
    flush_from_alu: bool,
    /// Clocks until the pending flush may complete.
    flush_delay: u8,
    /// Target IP of the pending flush.
    flush_ip: u16,

    /// IND holds an address no request has used.
    index_pending: bool,
    /// Address of the bus cycle.
    bus_address: u32,
    /// Multiplexed address and data bus.
    multiplexed: u32,
    /// Data of the bus cycle.
    bus_value: u16,
    /// Data the active read has collected.
    request_read_data: u16,

    /// Completed read results.
    read_results: [u16; READ_RESULT_CAPACITY],
    /// Slot of the oldest read result.
    read_head: usize,
    /// Number of read results.
    read_count: usize,

    /// Bus cycle state and latched requests of the `common::Bus` bridge.
    bus_bridge: BusBridge,
}

impl NecVx0 {
    /// Creates a CPU of `model` in the reset state: CS=FFFF, IP=0000, FLAGS=F002.
    pub fn new(model: NecVx0Model) -> Self {
        Self::with_mode(model, false)
    }

    /// Creates a CPU of `model` in the reset state that runs a single instruction. The CPU
    /// ignores interrupts and stops after it retires the instruction and has taken the first
    /// byte of the next one.
    pub fn new_single_instruction(model: NecVx0Model) -> Self {
        Self::with_mode(model, true)
    }

    /// Creates a CPU of `model` in the reset state.
    fn with_mode(model: NecVx0Model, single_instruction: bool) -> Self {
        let mut registers = [0; 32];
        registers[CS] = 0xFFFF;
        registers[FLAGS] = MF | FIXED_FLAGS;
        Self {
            registers,
            op1: Operand::ACCUMULATOR,
            op2: Operand::ACCUMULATOR,
            decoded_alu_operation: Alu::Pass,
            opcode: 0,
            modrm: 0,
            prefix_count: 0,
            word_size: true,
            end_requested: false,
            busy_pin: false,
            k: 0xFFFF,
            micro_address: 0,
            clocks: 0,
            micro_steps: 0,
            instruction_started: false,
            instruction_done: false,
            pins: CycleSnapshot::default(),
            model,
            single_instruction,
            halted: false,
            mode_flag_writable: false,
            instruction_count: 0,
            instruction_start_ip: 0,
            instruction_start_cs: 0xFFFF,
            halt_bus_earliest: None,
            halt_wake_clock: None,
            halt_phase: TState::TIdle,
            halt_fetch_clocks: 0,
            halt_refill_delay: 0,
            halt_nmi_wait: false,
            segment_shadow: false,
            interrupt_entry: false,
            instruction_native: true,
            intr_line: false,
            nmi_line: false,
            nmi_pending: false,
            nmi_sampled: false,
            nmi_at_retirement: false,
            intr_sampled: false,
            flags_writeback: None,
            decode_flags: 0,
            boundary_interrupt: None,
            boundary_trap_flag: false,
            boundary_irq_enabled: true,
            boundary_sample_clock: 0,
            trap_pending: false,
            instruction_trap: false,
            loader: Loader::Opcode,
            execution_unit: ExecutionUnitState::Running,
            execution_unit_suspended: false,
            micro_state: MicroState::Running,
            micro_branch_delay: false,
            operand_busy_at_e: false,
            alu_repeat_delay: false,
            waiting_queue_bytes: 0,
            decode_index: None,
            extended_opcode: false,
            prefetch_suspended: false,
            locked: false,
            prefix_lock_held: false,
            interrupt_lock: false,
            opr_valid: false,
            write_data_ready: false,
            opr_latch_pending: false,
            write_data: 0,
            request_pending: false,
            request_write_accepted: false,
            request_delay: 0,
            request_reserve_delay: 0,
            active_request: BiuRequest::default(),
            queued_request: BiuRequest::default(),
            request_queued: false,
            queued_request_delay: 0,
            queued_write_data: 0,
            queued_write_data_ready: false,
            queued_forward_read: false,
            vector_access: false,
            bus_inta: false,
            bus_prefetch: false,
            bus_write: false,
            bus_io: false,
            bhe_pin: false,
            repeat_prefix: 0,
            segment_override: NO_SEGMENT_OVERRIDE,
            default_segment: DS as u8,
            displacement_bytes: 0,
            displacement_read: 0,
            ea_delay: 0,
            ea_reserved_clocks: 0,
            displacement_stalled: false,
            ea_write_prepared: false,
            displacement: 0,
            effective_address: 0,
            pfp: 0,
            prefetch_start_delay: 0,
            fetch_generation: 0,
            bus_generation: 0,
            suspend_delay: 0,
            wait_clock: false,
            bus_cycle_waited: false,
            refill_after_fetch: false,
            write_waited: false,
            write_lookahead: false,
            group_decode_delay: false,
            pending_prefetch_data: 0,
            pending_prefetch_bytes: 0,
            prefetch_publish_delay: 0,
            next_micro_address: 0,
            alu_operation: Alu::Add,
            adjust_kind: Alu::Pass,
            adjust_carry: false,
            adjust_auxiliary: false,
            alu_temporary: TA,
            alu_commit_flags_on_sigma: false,
            alu_zero: false,
            division_negative: false,
            division_high: 0,
            alu_flags: 0,
            alu_flag_mask: 0,
            alu_old_tmp_b: 0,
            absolute_negative: false,
            positive_or_nonzero: false,
            prefetch_queue: [0; PREFETCH_QUEUE_STORAGE],
            queue_status: 0,
            queue_byte: 0,
            next_queue_status: 0,
            next_queue_byte: 0,
            prefetch_head: 0,
            prefetch_count: 0,
            t_state: TState::TIdle,
            bus_bytes: 0,
            request_bytes_completed: 0,
            bus_segment: ES as u8,
            bus_idle_clocks: 0,
            index_write_clock: 0,
            opr_clock: 0,
            previous_cs: 0,
            cs_clock: EVENT_CLOCK_RESET,
            pc_read_clock: EVENT_CLOCK_RESET,
            cs_transfer_pending: false,
            flush_wait: FlushWait::None,
            flush_overlaps_interrupt: false,
            suspend_after_flush: false,
            flush_from_operand: false,
            flush_from_alu: false,
            flush_delay: 0,
            flush_ip: 0,
            index_pending: false,
            bus_address: 0,
            multiplexed: 0,
            bus_value: 0,
            request_read_data: 0,
            read_results: [0; READ_RESULT_CAPACITY],
            read_head: 0,
            read_count: 0,
            bus_bridge: BusBridge::new(),
        }
    }

    /// Returns the CPU to the reset state of its model and run mode. The levels of the BUSY and
    /// NMI inputs stay as they are.
    pub fn reset(&mut self) {
        let busy_pin = self.busy_pin;
        let nmi_line = self.nmi_line;
        *self = Self::with_mode(self.model, self.single_instruction);
        self.busy_pin = busy_pin;
        self.nmi_line = nmi_line;
    }

    /// Returns the model of the CPU.
    pub const fn model(&self) -> NecVx0Model {
        self.model
    }

    /// Returns true on the V30.
    const fn is_v30(&self) -> bool {
        matches!(self.model, NecVx0Model::V30)
    }

    /// Returns the value of a register file slot. FLAGS includes a pending write back.
    pub const fn register(&self, register: Register) -> u16 {
        match (register, self.flags_writeback) {
            (Register::Flags, Some(flags)) => flags,
            _ => self.registers[register as usize],
        }
    }

    /// Sets the value of a register file slot. A FLAGS value replaces a pending write back.
    pub const fn set_register(&mut self, register: Register, value: u16) {
        if matches!(register, Register::Flags) {
            self.flags_writeback = None;
        }
        self.registers[register as usize] = value;
    }

    /// Returns the whole register file. FLAGS leaves out a pending write back.
    pub const fn registers(&self) -> &[u16; 32] {
        &self.registers
    }

    /// Returns the IP of the next byte the execution unit takes from the queue.
    pub const fn real_ip(&self) -> u16 {
        self.registers[IP]
    }

    /// Returns the IP of the next instruction at an instruction boundary or after a single
    /// instruction run, else that of the executing instruction.
    pub const fn current_instruction_pointer(&self) -> u16 {
        if self.instruction_boundary() || self.instruction_done {
            self.next_instruction_pointer()
        } else {
            self.instruction_pointer()
        }
    }

    /// Fills the prefetch queue with `bytes` fetched from CS:IP. Load the registers first.
    ///
    /// # Panics
    ///
    /// Panics when `bytes` exceeds the queue size of the model (4 bytes on the V20, 6 bytes on
    /// the V30).
    pub fn set_prefetch_queue(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= self.queue_capacity(),
            "initial queue exceeds model capacity"
        );

        self.prefetch_head = 0;
        self.prefetch_count = 0;
        self.pending_prefetch_bytes = 0;
        self.prefetch_publish_delay = 0;
        self.refill_after_fetch = false;
        self.pfp = self.registers[IP];

        for &byte in bytes {
            self.enqueue(byte);
            self.pfp = self.pfp.wrapping_add(1);
        }

        self.prefetch_start_delay = if bytes.is_empty() { 0 } else { 2 };

        if let Some(&last) = bytes.last() {
            let last_address =
                (u32::from(self.registers[CS]) << 4) + u32::from(self.pfp.wrapping_sub(1));
            self.multiplexed = 0x20000
                | if (self.registers[FLAGS] & IF) != 0 {
                    0x40000
                } else {
                    0
                }
                | (last_address & 0xFF00)
                | u32::from(last);
        }
    }

    /// Returns the number of bytes in the prefetch queue.
    pub const fn queue_length(&self) -> usize {
        self.prefetch_count
    }

    /// Returns the queued byte at `index` from the front without taking it.
    pub const fn queued_byte(&self, index: usize) -> u8 {
        self.prefetch_queue[(self.prefetch_head + index) % PREFETCH_QUEUE_STORAGE]
    }

    /// Returns the number of bytes of the completed fetch that have yet to enter the prefetch
    /// queue.
    pub const fn pending_fetch_length(&self) -> usize {
        self.pending_prefetch_bytes as usize
    }

    /// Returns byte `index` of the completed fetch that has yet to enter the prefetch queue, or
    /// zero for an index at or past `pending_fetch_length`.
    pub const fn pending_fetch_byte(&self, index: usize) -> u8 {
        if index < self.pending_fetch_length() {
            (self.pending_prefetch_data >> (index * 8)) as u8
        } else {
            0
        }
    }

    /// Returns the prefetch queue size of the model in bytes.
    pub const fn queue_capacity(&self) -> usize {
        self.model.queue_capacity()
    }

    /// Returns the queue status QS1:QS0 of the last clock.
    pub const fn queue_status(&self) -> QueueReadState {
        queue_read_state_from_bits(self.queue_status)
    }

    /// Returns the byte taken from the queue that the queue status of the last clock reports.
    pub const fn queue_byte(&self) -> u8 {
        self.queue_byte
    }

    /// Returns the number of clocks run since reset.
    pub const fn cycle_count(&self) -> u64 {
        self.clocks
    }

    /// Returns the number of microcode words completed since reset.
    pub const fn micro_steps(&self) -> u64 {
        self.micro_steps
    }

    /// Returns the number of instructions retired since reset.
    pub const fn instruction_count(&self) -> u64 {
        self.instruction_count
    }

    /// Returns the IP of the executing instruction.
    pub const fn instruction_pointer(&self) -> u16 {
        self.instruction_start_ip
    }

    /// Returns the CS of the executing instruction.
    pub const fn instruction_segment(&self) -> u16 {
        self.instruction_start_cs
    }

    /// Returns the IP of the next instruction.
    pub const fn next_instruction_pointer(&self) -> u16 {
        self.registers[IP]
    }

    /// Returns true between instructions, before the loader takes the next first byte.
    pub const fn instruction_boundary(&self) -> bool {
        !self.instruction_started
    }

    /// Returns true when a single instruction CPU has retired its instruction.
    pub const fn single_instruction_done(&self) -> bool {
        self.instruction_done
    }

    /// Returns true when the CPU is halted.
    pub const fn halted(&self) -> bool {
        self.halted
    }

    /// Returns true in native mode and false in 8080 emulation mode.
    pub const fn native_mode(&self) -> bool {
        (self.registers[FLAGS] & MF) != 0
    }

    /// Sets the NMI input. A rising edge latches an NMI request.
    pub const fn set_nmi_line(&mut self, level: bool) {
        self.nmi_pending = self.nmi_pending || (level && !self.nmi_line);
        self.nmi_line = level;
    }

    /// Sets the BUSY input of the coprocessor interface. POLL loops while the input is high.
    pub const fn set_busy_pin(&mut self, level: bool) {
        self.busy_pin = level;
    }

    /// Runs one CPU clock.
    pub fn clock<H: Host>(&mut self, host: &mut H) {
        self.clock_impl::<false, H>(host);
    }

    /// Runs one CPU clock and returns the pins and markers of that clock.
    pub fn clock_with_cycles<H: Host>(&mut self, host: &mut H) -> CycleSnapshot {
        self.clock_impl::<true, H>(host);
        self.pins
    }

    /// Clears the mode flag and enters 8080 emulation mode.
    fn enter_emulation(&mut self) {
        self.mode_flag_writable = true;
        self.registers[FLAGS] &= !MF;
    }

    /// Sets the mode flag and returns to native mode.
    fn leave_emulation(&mut self) {
        self.mode_flag_writable = false;
        self.registers[FLAGS] |= MF;
    }

    /// Requests an interrupt acknowledge transfer.
    fn request_interrupt_acknowledge(&mut self) {
        self.word_size = true;
        let request = BiuRequest {
            base: 0,
            offset: 0,
            bytes: 2,
            segment: CS as u8,
            write: false,
            io: false,
            inta: true,
        };
        self.begin_request(request, 2);
    }

    /// Sign-extends the low byte of `value` to a word.
    fn extend_byte(value: u16) -> u16 {
        if (value & 0x80) != 0 {
            value | 0xFF00
        } else {
            value & 0xFF
        }
    }

    /// Sets byte register `index`. A CMP in emulation mode leaves the accumulator unchanged.
    fn write_byte_reg(&mut self, index: u32, value: u16) {
        if !self.instruction_native && self.decoded_alu_operation == Alu::Cmp && index == 0 {
            return;
        }
        let shift = if (index & 4) != 0 { 8 } else { 0 };
        let register = &mut self.registers[AX + (index & 3) as usize];
        *register = ((u32::from(*register) & !(0xFFu32 << shift))
            | ((u32::from(value) & 0xFF) << shift)) as u16;
    }

    /// Sets segment register `index`. A CS load records its clock, its source and the last
    /// value.
    fn write_segment(&mut self, index: usize, value: u16, from_operand: bool) {
        if index == CS {
            self.previous_cs = self.registers[CS];
            self.cs_clock = self.clocks;
            self.cs_transfer_pending = from_operand;
        }
        self.registers[index & 3] = value;
    }

    /// Returns AX with its bytes swapped.
    fn swapped_accumulator(&self) -> u16 {
        let accumulator = u32::from(self.registers[AX]);
        ((accumulator << 8) | (accumulator >> 8)) as u16
    }

    /// Reads OPR and marks it consumed.
    fn read_opr(&mut self) -> u16 {
        self.opr_valid = false;
        self.registers[OPR]
    }

    /// Writes OPR, marks it valid and supplies the data of a pending write.
    fn write_opr(&mut self, value: u16) {
        self.registers[OPR] = value;
        self.opr_valid = true;
        self.opr_clock = self.clocks;

        if self.request_pending && self.active_request.write && !self.write_data_ready {
            self.supply_write_data();
        }
    }

    /// Returns the word register that holds byte register `index` (AL, CL, DL, BL, AH, CH, DH, BH),
    /// with the byte in the low half. The halves of the word swap for AH, CH, DH and BH.
    fn read_byte_operand(&self, index: u32) -> u16 {
        let word = self.registers[AX + (index & 3) as usize];
        if (index & 4) != 0 {
            word.swap_bytes()
        } else {
            word
        }
    }

    /// Reads instruction operand `operand`. A memory operand takes a completed read that OPR has
    /// yet to latch.
    fn read_operand(&mut self, operand: Operand) -> u16 {
        match operand.kind {
            OperandKind::Word => self.registers[AX + usize::from(operand.index)],
            OperandKind::Byte => self.read_byte_operand(u32::from(operand.index)),
            OperandKind::Segment => self.registers[usize::from(operand.index & 3)],
            OperandKind::Memory => {
                let operand = self.read_opr();
                if self.read_count != 0 {
                    self.read_results[self.read_head]
                } else {
                    operand
                }
            }
        }
    }

    /// Writes instruction operand `operand`. CMP leaves it unchanged.
    fn write_operand(&mut self, operand: Operand, value: u16) {
        if self.decoded_alu_operation == Alu::Cmp {
            return;
        }

        match operand.kind {
            OperandKind::Word => self.registers[AX + usize::from(operand.index)] = value,
            OperandKind::Byte => self.write_byte_reg(u32::from(operand.index), value),
            OperandKind::Segment => self.write_segment(usize::from(operand.index), value, false),
            OperandKind::Memory => self.write_opr(value),
        }
    }

    /// Writes IND and records the clock of the write.
    fn write_index(&mut self, value: u16) {
        self.registers[IND] = value;
        self.index_write_clock = self.clocks;
        self.index_pending = true;
    }

    /// Reads IP and records the clock of the read.
    fn read_pc(&mut self) -> u16 {
        self.pc_read_clock = self.clocks;
        self.registers[IP]
    }

    /// Writes FLAGS at the start of the next clock, with the reserved bits set and the mode flag
    /// protected.
    fn write_flags(&mut self, value: u16) {
        self.flags_writeback = Some(
            (value & (ALU_FLAGS | CONTROL_FLAGS))
                | FIXED_FLAGS
                | if self.mode_flag_writable {
                    value & MF
                } else {
                    MF
                },
        );
    }

    /// Writes the pending FLAGS value to the register.
    fn finish_flags_writeback(&mut self) {
        if let Some(flags) = self.flags_writeback.take() {
            self.registers[FLAGS] = flags;
        }
    }

    /// Returns the pending FLAGS value, or the register without a pending write back.
    fn forwarded_flags(&mut self) -> &mut u16 {
        match &mut self.flags_writeback {
            Some(flags) => flags,
            None => &mut self.registers[FLAGS],
        }
    }

    /// Returns the string index step of the direction flag and the operand width.
    fn direction_step(&self) -> u16 {
        let size: u16 = if self.word_size { 2 } else { 1 };
        if (self.registers[FLAGS] & DF) != 0 {
            size.wrapping_neg()
        } else {
            size
        }
    }

    /// Returns the number of queued bytes visible to the microcode.
    fn microcode_prefetch_bytes(&self) -> usize {
        self.prefetch_count
            + if self.prefetch_publish_delay == 1 {
                usize::from(self.pending_prefetch_bytes)
            } else {
                0
            }
    }

    /// Takes a queue byte for the microcode and reports it in the next clock.
    fn read_prefetch_for_microcode(&mut self) -> u8 {
        if self.prefetch_count == 0 && self.prefetch_publish_delay == 1 {
            self.publish_prefetch();
        }
        let status = self.queue_status;
        let byte = self.queue_byte;
        let value = self.read_queue(false, true);
        self.next_queue_status = self.queue_status;
        self.next_queue_byte = self.queue_byte;
        self.queue_status = status;
        self.queue_byte = byte;

        value
    }

    /// Takes the front byte of the queue and advances IP. `first` marks a first byte,
    /// `delayed_status` a read that the queue status reports in the next clock. The read that
    /// makes room for the next transfer restarts prefetching.
    fn read_queue(&mut self, first: bool, delayed_status: bool) -> u8 {
        debug_assert!(self.prefetch_count != 0, "queue underflow");

        let value = self.prefetch_queue[self.prefetch_head];

        self.prefetch_head = (self.prefetch_head + 1) % PREFETCH_QUEUE_STORAGE;
        self.prefetch_count = self.prefetch_count.wrapping_sub(1);

        let reserved = if self.t_state != TState::TIdle
            && self.bus_prefetch
            && self.bus_generation == self.fetch_generation
        {
            self.bus_bytes
        } else {
            0
        };
        if self.prefetch_count + usize::from(self.pending_prefetch_bytes) + usize::from(reserved)
            == self.prefetch_limit(self.pfp.wrapping_add(u16::from(reserved)))
        {
            if reserved != 0 && self.misses_fetch_arbitration(first, delayed_status) {
                self.refill_after_fetch = true;
            } else {
                let refill_delay =
                    u32::from(self.prefetch_publish_delay.max(u8::from(delayed_status))) + 1;
                self.prefetch_start_delay = self.prefetch_start_delay.max(refill_delay);
            }
        }

        self.registers[IP] = self.registers[IP].wrapping_add(1);
        self.queue_status = if first { 1 } else { 3 };
        self.queue_byte = value;
        value
    }

    /// Returns true when a queue read of this clock comes too late for the BIU to chain the next
    /// fetch to the fetch on the bus. The BIU arbitrates in T3. A fetch with wait states takes
    /// a first byte read up to T3 and any other read up to T2. The limits are fitted to
    /// measurements of a PC-9801VM2 with one wait state.
    const fn misses_fetch_arbitration(&self, first: bool, delayed_status: bool) -> bool {
        if delayed_status {
            return matches!(self.t_state, TState::T4 | TState::TWait);
        }
        self.wait_clock || (!first && matches!(self.t_state, TState::TWait))
    }

    /// Returns the width of the bus transfer at `address` for `bytes` remaining bytes.
    const fn transfer_width(&self, address: u32, bytes: u8) -> u8 {
        if self.is_v30() && (address & 1) == 0 && bytes >= 2 {
            2
        } else {
            1
        }
    }

    /// Returns the highest number of queued bytes that leaves room for a fetch at `offset`.
    const fn prefetch_limit(&self, offset: u16) -> usize {
        self.queue_capacity() - self.transfer_width(offset as u32, 2) as usize
    }

    /// Suspends the microcode until `bytes` queue bytes are visible.
    fn wait_for_queue(&mut self, bytes: u32) {
        self.waiting_queue_bytes = bytes;
        self.micro_state = MicroState::WaitingForQueueData;
        self.execution_unit_suspended = true;
    }

    /// Moves the oldest read result into OPR.
    fn latch_opr_from_read(&mut self) {
        if self.read_count != 0 {
            self.opr_latch_pending = false;
            self.registers[OPR] = self.read_results[self.read_head];
            self.opr_valid = true;
            self.opr_clock = self.clocks;
            self.read_head = (self.read_head + 1) % READ_RESULT_CAPACITY;
            self.read_count -= 1;
        }
    }

    /// Requests the operand latch (F) without using OPR in this word.
    fn request_opr_latch(&mut self) {
        if self.read_count != 0 {
            self.latch_opr_from_read();
        } else if (self.request_pending && !self.active_request.write)
            || (self.request_queued && !self.queued_request.write)
        {
            self.opr_latch_pending = true;
        }
    }

    /// Returns true when the instruction takes a byte immediate.
    fn short_immediate(&self) -> bool {
        !self.word_size
            || (!self.extended_opcode
                && (self.opcode == 0x83 || self.opcode == 0x6A || self.opcode == 0x6B))
    }

    /// Requests suspension of prefetching (SUSP). During an interrupt entry that overlaps a
    /// flush, the request follows the flush.
    fn suspend_prefetch(&mut self) {
        self.halt_bus_earliest = None;
        if self.flush_wait != FlushWait::None && self.flush_overlaps_interrupt {
            self.suspend_after_flush = true;
        } else {
            self.suspend_delay = 3;
        }
    }

    /// Selects an interrupt for the boundary after a control transfer while its flush waits for
    /// the BIU. `end` is the end request of the microcode. A pending transfer blocks the
    /// selection.
    fn sample_flush_interrupt(&mut self, end: bool) {
        if end && !self.request_pending && !self.vector_access {
            self.sample_boundary(false);
        }
    }

    /// Returns true when a queue flush may proceed, else suspends the microcode. `end` marks a
    /// word that ends the instruction, `operand_sync` an F word. A word without F continues
    /// while the flush is pending when more microcode or an interrupt entry follows. A conditional
    /// jump reads IP together with SUSP. An idle BIU resets the queue two clocks later, one clock
    /// before SUSP takes effect.
    fn prefetch_flush_ready(&mut self, end: bool, operand_sync: bool) -> bool {
        self.sample_flush_interrupt(end);
        if self.flush_wait == FlushWait::None {
            if !operand_sync && (!end || self.boundary_has_interrupt()) {
                return true;
            }
            if end
                && !operand_sync
                && self.suspend_delay == 1
                && self.bus_idle_clocks >= 2
                && self.clocks.wrapping_sub(self.pc_read_clock) == 2
            {
                return true;
            }
            if self.suspend_delay == 0 && (!self.prefetch_suspended || !self.fetch_on_bus()) {
                return true;
            }
        }
        self.micro_state = MicroState::WaitingForPrefetch;
        false
    }

    /// Returns true while a fetch occupies the bus.
    const fn fetch_on_bus(&self) -> bool {
        !matches!(self.t_state, TState::TIdle) && self.bus_prefetch
    }

    /// Flushes the prefetch queue (FLUSH) and restarts prefetching at IP. The flush stays
    /// pending while the BIU completes the fetch on the bus. An interrupt that is already
    /// selected enters its microcode in this time. The queue resets early on an idle bus, or when
    /// the word that ends the instruction takes the target from SIGMA and no fetched bytes are
    /// left to enter the queue.
    fn flush_prefetch(&mut self, from_operand: bool, from_alu: bool, end_asserted: bool) {
        let needs_suspend = self.suspend_delay == 0 && !self.prefetch_suspended;
        let posted = !end_asserted && !from_operand;
        let fetching = self.fetch_on_bus();
        let overlap_interrupt = end_asserted
            && !from_operand
            && self.boundary_has_interrupt()
            && (!needs_suspend
                || fetching
                || self.boundary_interrupt != Some(InterruptEntry::Intr));
        let wait_for_suspend =
            !needs_suspend && overlap_interrupt && (self.suspend_delay != 0 || fetching);
        if needs_suspend || posted || wait_for_suspend {
            if needs_suspend {
                self.suspend_prefetch();
            }
            self.flush_overlaps_interrupt = overlap_interrupt;
            if wait_for_suspend {
                self.flush_wait = FlushWait::Suspend;
                self.flush_delay = self.suspend_delay as u8;
            } else {
                let early_reset = (!from_operand && self.bus_idle_clocks != 0)
                    || (end_asserted && from_alu && !fetching && self.pending_prefetch_bytes == 0);
                self.flush_wait = if early_reset {
                    FlushWait::EarlyReset
                } else {
                    FlushWait::Arbitration
                };
                self.flush_delay = if end_asserted { 2 } else { 3 };
            }
            self.flush_ip = self.registers[IP];
            self.flush_from_operand = from_operand;
            self.flush_from_alu = from_alu;
            return;
        }
        self.complete_prefetch_flush(self.registers[IP], from_operand, from_alu);
    }

    /// Advances the pending flush by one clock and completes it once the BIU is ready. An
    /// interrupt entry can overlap a last fetch that starts after the end of the instruction. The
    /// first acknowledge cycle follows the last fetch directly when its request is ready in T4,
    /// else the flush waits for two idle clocks.
    fn tick_flush(&mut self) {
        let acknowledging = self.request_pending && self.active_request.inta;
        if self.flush_wait != FlushWait::None {
            self.sample_flush_interrupt(self.end_requested);
            let arbitrate = self.flush_wait != FlushWait::Suspend;
            let fetching = self.fetch_on_bus();
            let overlap_window = match self.t_state {
                TState::T2 => true,
                TState::T3 => self.boundary_interrupt == Some(InterruptEntry::Nmi),
                TState::T1 | TState::TWait | TState::T4 | TState::TIdle => false,
            };
            if arbitrate
                && self.end_requested
                && !self.flush_from_operand
                && fetching
                && overlap_window
                && self.boundary_has_interrupt()
            {
                self.flush_overlaps_interrupt = true;
                if self.loader == Loader::Finish {
                    self.execution_unit_suspended = false;
                }
            }
            if self.flush_delay != 0 {
                self.flush_delay -= 1;
            }
            let adjacent_acknowledge =
                self.bus_prefetch && self.bus_idle_clocks == 0 && self.request_delay == 0;
            let wait_for_bus = if acknowledging {
                !adjacent_acknowledge && self.bus_idle_clocks < 2
            } else {
                arbitrate && self.request_pending && self.bus_idle_clocks == 1
            };
            if (self.flush_delay == 0 || self.flush_wait == FlushWait::EarlyReset)
                && !fetching
                && !wait_for_bus
            {
                self.flush_wait = FlushWait::None;
                self.complete_prefetch_flush(
                    self.flush_ip,
                    self.flush_from_operand,
                    self.flush_from_alu,
                );
                if arbitrate {
                    self.prefetch_start_delay =
                        self.prefetch_start_delay.max(u32::from(self.flush_delay));
                }
            }
        }
        if self.suspend_after_flush && self.flush_wait == FlushWait::None && !acknowledging {
            self.suspend_prefetch();
            self.suspend_after_flush = false;
        }
    }

    /// Empties the queue and restarts prefetching at `target`.
    fn complete_prefetch_flush(&mut self, target: u16, from_operand: bool, from_alu: bool) {
        self.execution_unit_suspended = false;
        let from_operand = from_operand
            || (self.cs_transfer_pending
                && self.clocks.wrapping_sub(self.cs_clock) < EVENT_EXPIRY_CLOCKS);
        self.cs_transfer_pending = false;
        self.prefetch_head = 0;
        self.prefetch_count = 0;
        self.pending_prefetch_bytes = 0;
        self.prefetch_publish_delay = 0;
        self.refill_after_fetch = false;
        self.pfp = target;
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        self.prefetch_suspended = false;
        self.suspend_delay = 0;

        let late_pc =
            from_alu && self.clocks.wrapping_sub(self.pc_read_clock) < EVENT_EXPIRY_CLOCKS;
        self.prefetch_start_delay = if from_operand {
            2
        } else if late_pc {
            1
        } else {
            0
        };

        if from_operand || (late_pc && self.bus_idle_clocks <= 1) {
            self.next_queue_status = 2;
        } else {
            self.queue_status = 2;
        }
    }

    /// Marks the next transfer as an interrupt vector access.
    fn select_interrupt_vector(&mut self) {
        self.vector_access = true;
        self.word_size = true;
    }

    /// Jumps to word `target` of the current 16-word block.
    fn jump_local(&mut self, target: u32) {
        self.next_micro_address = ((u32::from(self.micro_address) & 0x7FF0) | (target & 15)) as u16;
        self.micro_branch_delay = true;
    }

    /// Jumps to microcode address `target`.
    fn jump_far(&mut self, target: u16) {
        self.next_micro_address = target & 0x7FFF;
        self.micro_branch_delay = !self.write_waited;
    }

    /// Decrements the loop counter and returns true while it is not zero.
    fn decrement_loop_counter(&mut self) -> bool {
        self.registers[LC] = self.registers[LC].wrapping_sub(1);
        self.registers[LC] != 0
    }

    /// Returns true when an interrupt or, with `trap` set, the single step trap ends a repeat or
    /// a wait.
    fn interrupt_pending(&self, trap: bool) -> bool {
        !self.segment_shadow
            && (trap || self.nmi_sampled || (self.intr_line && (self.registers[FLAGS] & IF) != 0))
    }

    /// Decrements the loop counter and returns true when a string or loop instruction repeats.
    fn repeat_condition(&mut self, interrupt_pending: bool) -> bool {
        if !self.decrement_loop_counter() {
            return false;
        }

        if self.opcode == 0xE0 || self.opcode == 0xE1 {
            return ((self.registers[FLAGS] & ZF) != 0) == ((self.opcode & 1) != 0);
        }

        !interrupt_pending && self.repeat_flags_match()
    }

    /// Returns true when the flags let a string instruction repeat. Only the compare and scan
    /// instructions test flags.
    fn repeat_flags_match(&self) -> bool {
        if (self.opcode & 0xFE) == 0xA6 || (self.opcode & 0xFE) == 0xAE {
            if self.repeat_prefix == 0x64 || self.repeat_prefix == 0x65 {
                return ((self.registers[FLAGS] & CF) != 0) == (self.repeat_prefix == 0x65);
            }

            return ((self.registers[FLAGS] & ZF) != 0) == (self.repeat_prefix == 0xF3);
        }

        true
    }

    /// Requests a read through `segment`.
    fn request_read(&mut self, segment: Segment) {
        self.request_transfer(segment, false, 2);
    }

    /// Requests a write through `segment` with the request setup delay `delay`.
    fn request_write(&mut self, segment: Segment, delay: u32) {
        let forwarding_read = self.read_count != 0;
        self.latch_opr_from_read();
        self.opr_valid |= forwarding_read;
        self.request_transfer(segment, true, delay);
    }

    /// Writes the instruction result to memory when the destination is a memory operand.
    fn commit_operand(&mut self) {
        if !self.instruction_native {
            if self.op2.kind == OperandKind::Memory {
                self.request_write(Segment::Default, 2);
            }
            return;
        }
        let writes_memory = self.op1.kind == OperandKind::Memory
            || (!self.decode_info().direction && self.op2.kind == OperandKind::Memory);

        if writes_memory && self.decoded_alu_operation != Alu::Cmp {
            if self.ea_write_prepared {
                self.ea_write_prepared = false;
                return;
            }
            self.write_index(self.effective_address);
            self.request_write(Segment::Default, 2);
        }
    }

    /// Returns true when an F-marked operand access can proceed, else suspends the microcode.
    fn operand_access_ready(&mut self) -> bool {
        if self.read_count != 0
            || (!self.request_queued && (!self.request_pending || self.request_write_accepted))
            || self.execution_unit == ExecutionUnitState::SupplyingWriteData
        {
            return true;
        }
        self.micro_state = MicroState::WaitingForOperand;
        self.execution_unit_suspended = true;
        false
    }

    /// Returns true when the BIU has room for another request, else suspends the microcode.
    fn request_slot_ready(&mut self) -> bool {
        if !self.request_queued {
            return true;
        }
        self.micro_state = MicroState::WaitingForRequestSlot;
        self.execution_unit_suspended = true;
        false
    }

    /// Returns the decode entry of the current opcode.
    fn decode_info(&self) -> &'static InstructionInfo {
        match self.decode_index {
            Some(index) => &OPCODE_DECODE_TABLE[usize::from(index)],
            None => {
                debug_assert!(false, "no decoded instruction");
                &EMPTY_INSTRUCTION_INFO
            }
        }
    }

    /// Runs one CPU clock and fills the snapshot when `CAPTURE` is true.
    #[inline(always)]
    fn clock_impl<const CAPTURE: bool, H: Host>(&mut self, host: &mut H) {
        self.decode_flags = self.registers[FLAGS];
        self.finish_flags_writeback();
        host.tick();
        self.prefix_lock_held = (self.prefix_lock_held
            || (self.locked && self.loader == Loader::PrefixDelay))
            && !self.boundary_has_interrupt();
        host.set_passive_or_halt(self.t_state == TState::TIdle);
        self.intr_line = host.interrupt_pending();
        let mut defer_entry_microcode = false;
        if self.halt_fetch_clocks != 0 {
            self.halt_fetch_clocks -= 1;
            if self.halt_fetch_clocks == 0 {
                self.prefetch_suspended = true;
            }
        }
        if !self.single_instruction
            && !self.instruction_started
            && !host.hold_instruction_start()
            && (!self.halted || self.halt_wake_ready())
        {
            if !self.segment_shadow {
                let entry = self.boundary_interrupt(self.trap_pending);
                if entry != InterruptEntry::None {
                    defer_entry_microcode = self.boundary_interrupt.is_none()
                        || self.clocks.wrapping_sub(self.boundary_sample_clock) == 1;
                    self.begin_interrupt(entry);
                }
            }
            if self.halted && self.halt_refill_delay != 0 {
                self.halted = false;
                self.prefetch_suspended = false;
            }
        }
        self.queue_status = self.next_queue_status;
        self.queue_byte = self.next_queue_byte;
        self.next_queue_status = 0;
        self.next_queue_byte = 0;

        if self.prefetch_publish_delay != 0 {
            self.prefetch_publish_delay -= 1;
            self.execution_unit_suspended = false;
            if self.prefetch_publish_delay == 0 {
                self.publish_prefetch();
            }
        }

        if CAPTURE {
            self.pins = CycleSnapshot::default();
            self.pins.bhe = self.bhe_pin;
        }
        self.tick_biu::<CAPTURE, H>(host);

        if self.opr_latch_pending && self.read_count != 0 {
            self.latch_opr_from_read();
        }

        self.tick_flush();

        if !self.instruction_done && !self.halted && !defer_entry_microcode {
            let hold = host.hold_instruction_start();
            self.tick_eu::<CAPTURE>(hold);
        }

        let lock = self.prefix_lock_held || self.interrupt_lock;
        host.set_lock(lock);
        if CAPTURE {
            self.pins.lock = lock;
            self.pins.multiplexed = self.multiplexed;
            self.pins.qs0 = (self.queue_status & 1) != 0;
            self.pins.qs1 = (self.queue_status & 2) != 0;
            self.pins.queue_byte = self.queue_byte;
        }

        if !self.request_pending {
            self.request_write_accepted = false;
        }
        self.nmi_at_retirement = self.nmi_sampled;
        self.nmi_sampled = self.nmi_pending;
        self.intr_sampled = self.intr_line;
        self.clocks = self.clocks.wrapping_add(1);
    }

    /// Moves the completed fetch into the queue.
    fn publish_prefetch(&mut self) {
        for lane in 0..u32::from(self.pending_prefetch_bytes) {
            self.enqueue((u32::from(self.pending_prefetch_data) >> (lane * 8)) as u8);
        }
        self.pending_prefetch_bytes = 0;
        self.prefetch_publish_delay = 0;
    }

    /// Appends a byte to the queue.
    fn enqueue(&mut self, value: u8) {
        self.execution_unit_suspended = false;
        debug_assert!(
            self.prefetch_count < self.queue_capacity(),
            "queue overflow"
        );

        self.prefetch_queue[(self.prefetch_head + self.prefetch_count) % PREFETCH_QUEUE_STORAGE] =
            value;
        self.prefetch_count += 1;
    }

    /// Returns the register operand `index` at the operand width.
    fn reg_operand(&self, index: u32) -> Operand {
        let byte_register = self.decode_info().is_group(InstructionGroup::Bitfield);
        Operand {
            kind: if self.word_size && !byte_register {
                OperandKind::Word
            } else {
                OperandKind::Byte
            },
            index: index as u8,
        }
    }

    /// Configures the operands, the XI operation and the entry of a native instruction. A
    /// segment transfer holds off interrupts until the next instruction starts. The CALL, JMP and
    /// PUSH forms of opcode FE read the whole word register that contains the byte register.
    fn configure_operands(&mut self) {
        self.word_size = self.decode_info().word;
        if !self.instruction_native {
            self.configure_emulation_operands();
            return;
        }
        let info = self.decode_info();
        if info.is_group(InstructionGroup::SegmentTransfer) {
            self.segment_shadow = true;
        }
        self.op1 = self.reg_operand(if info.accumulator {
            0
        } else {
            u32::from(self.opcode & 7)
        });
        self.op2 = Operand {
            kind: OperandKind::Segment,
            index: (self.opcode >> 3) & 3,
        };

        if info.modrm {
            self.op1 = if (self.modrm & 0xC0) == 0xC0 {
                self.reg_operand(u32::from(self.modrm & 7))
            } else {
                Operand {
                    kind: OperandKind::Memory,
                    index: 0,
                }
            };
            self.op2 = if info.segment {
                Operand {
                    kind: OperandKind::Segment,
                    index: (self.modrm >> 3) & 3,
                }
            } else {
                self.reg_operand(u32::from((self.modrm >> 3) & 7))
            };

            if info.direction {
                core::mem::swap(&mut self.op1, &mut self.op2);
            }
        }

        let operation = (if (self.opcode & 0x80) != 0 {
            self.modrm
        } else {
            self.opcode
        } >> 3)
            & 7;
        self.decoded_alu_operation = XI_BANKS[usize::from(info.xi_bank)][usize::from(operation)];

        self.micro_address = info.entry;

        if info.is_group(InstructionGroup::ModrmEntry) {
            if self.opcode == 0xFE && operation >= 2 && self.op1.kind == OperandKind::Byte {
                self.op1 = Operand {
                    kind: OperandKind::Word,
                    index: self.modrm & 3,
                };
            }
            self.micro_address = (if (self.opcode & 8) != 0 {
                0x3000
            } else {
                0x2000
            }) | (u16::from(self.modrm) << 4);
            self.group_decode_delay = true;
        } else if !self.extended_opcode && self.repeat_prefix != 0 {
            self.micro_address |= 0x1000;
        }
    }

    /// Starts the execution unit on the current instruction.
    fn start_instruction(&mut self) {
        self.configure_operands();
        self.loader = Loader::Execute;
        if !self.instruction_native && !self.extended_opcode {
            let memory_source = self.opcode >= 0x40 && self.opcode < 0xC0 && (self.opcode & 7) == 6;
            let memory_increment = self.decode_info().is_group(InstructionGroup::IncDec)
                && self.op2.kind == OperandKind::Memory;
            if memory_source || memory_increment {
                self.write_index(self.registers[BX]);
                self.request_read(Segment::Default);
                self.loader = Loader::EaRead;
            }
        }
    }

    /// Returns the 8080 operand of operand field value `index`.
    fn emulation_operand(index: u32) -> Operand {
        Operand {
            kind: if index == 6 {
                OperandKind::Memory
            } else {
                OperandKind::Byte
            },
            index: EMULATION_REGISTERS[(index & 7) as usize],
        }
    }

    /// Configures the operands, the ALU operation and the entry of an 8080 instruction.
    fn configure_emulation_operands(&mut self) {
        self.micro_address = self.decode_info().entry;
        if self.extended_opcode {
            return;
        }
        self.op1 = Self::emulation_operand(u32::from(self.opcode & 7));
        self.op2 = Self::emulation_operand(u32::from((self.opcode >> 3) & 7));
        let opcode = self.opcode;
        let pair = (opcode < 0x40
            && ((opcode & 7) == 1 || (opcode & 7) == 3 || (opcode & 0xE7) == 2))
            || (opcode & 0xCF) == 0xC1
            || (opcode & 0xCF) == 0xC5;

        if pair {
            self.op2 = Operand {
                kind: OperandKind::Word,
                index: EMULATION_PAIRS[usize::from((opcode >> 4) & 3)],
            };
        }

        self.decoded_alu_operation = EMULATION_ARITHMETIC[usize::from((opcode >> 3) & 7)];

        if opcode < 0x20 && (opcode & 7) == 7 {
            self.decoded_alu_operation = EMULATION_ROTATIONS[usize::from((opcode >> 3) & 3)];
        } else if opcode < 0x80 || ((opcode & 0xC7) != 0xC6 && opcode >= 0xC0) {
            self.decoded_alu_operation = Alu::Pass;
        }
    }

    /// Computes the effective address and starts the initial operand transfer.
    fn prepare_ea(&mut self) {
        let rm = self.modrm & 7;
        let mode = self.modrm >> 6;
        self.default_segment = if (rm == 2 || rm == 3 || rm == 6) && !(mode == 0 && rm == 6) {
            SS as u8
        } else {
            DS as u8
        };
        let registers = &self.registers;
        let bases: [u16; 8] = [
            registers[BX].wrapping_add(registers[SI]),
            registers[BX].wrapping_add(registers[DI]),
            registers[BP].wrapping_add(registers[SI]),
            registers[BP].wrapping_add(registers[DI]),
            registers[SI],
            registers[DI],
            registers[BP],
            registers[BX],
        ];

        self.effective_address = if mode == 0 && rm == 6 {
            self.displacement
        } else {
            bases[usize::from(rm)].wrapping_add(self.displacement)
        };
        self.write_index(self.effective_address);

        self.registers[TA] = self.effective_address;
        self.alu_operation = Alu::Pass;
        self.alu_temporary = TA;
        self.configure_operands();

        if self.decode_info().read_ea {
            self.request_transfer(Segment::Default, false, 0);
            self.loader = Loader::EaRead;
        } else {
            if self.decode_info().write_ea {
                self.request_transfer(Segment::Default, true, 0);
                self.ea_write_prepared = true;
            }
            self.loader = Loader::Execute;
        }
    }

    /// Runs a prefix or an instruction of the miscellaneous logic. Returns true for a prefix.
    fn miscellaneous(&mut self) -> bool {
        match self.decode_info().group_operation {
            0 => self.segment_override = (self.opcode >> 3) & 3,
            1 => self.extended_opcode = true,
            2 => {
                *self.forwarded_flags() |= DF;
                return false;
            }
            3 => {
                *self.forwarded_flags() &= !DF;
                return false;
            }
            4 => {
                self.flags_writeback = Some(*self.forwarded_flags() | IF);
                return false;
            }
            5 => {
                *self.forwarded_flags() &= !IF;
                return false;
            }
            6 => {
                *self.forwarded_flags() |= CF;
                return false;
            }
            7 => {
                *self.forwarded_flags() &= !CF;
                return false;
            }
            8 | 9 | 12 | 13 => self.repeat_prefix = self.opcode,
            10 => {
                *self.forwarded_flags() ^= CF;
                return false;
            }
            11 => {
                self.enter_halt();
                return false;
            }
            14 | 15 => self.locked = true,
            _ => {}
        }

        self.prefix_count = u8::from(self.locked)
            + u8::from(self.repeat_prefix != 0)
            + u8::from(self.segment_override != NO_SEGMENT_OVERRIDE);

        true
    }

    /// Halts the CPU. A fetch that the BIU already selected still starts.
    fn enter_halt(&mut self) {
        self.halted = true;
        if !self.instruction_trap {
            self.halt_bus_earliest = Some(self.clocks.wrapping_add(2));
        }
        let publishing = self.pending_prefetch_bytes != 0 && self.t_state == TState::TIdle;
        let back_to_back = self.bus_idle_clocks == 0 && self.prefetch_start_delay == 0;
        self.halt_fetch_clocks = if publishing && !back_to_back { 1 } else { 3 };
        self.halt_refill_delay = 0;
        self.halt_wake_clock = None;
        self.retire_instruction();
        self.sample_halt_wake(self.nmi_sampled);
    }

    /// Schedules the wake up of the halted CPU from its interrupt inputs. INTR restarts
    /// prefetching also with interrupts disabled or an NMI pending. A new NMI alone takes one
    /// clock more to wake the CPU up. A new NMI together with a masked INTR is recorded.
    fn sample_halt_wake(&mut self, nmi_at_decode: bool) {
        if self.intr_line && self.halt_refill_delay == 0 {
            self.halt_nmi_wait = self.nmi_pending
                && !self.nmi_sampled
                && (self.registers[FLAGS] & IF) == 0
                && !self.trap_pending;
            self.halt_refill_delay = match self.t_state {
                TState::T3 | TState::TWait => 3,
                TState::T4 => 2,
                TState::TIdle if self.bus_idle_clocks == 0 => 2,
                TState::TIdle | TState::T1 | TState::T2 => 1,
            };
        }
        let early_wake = self.halt_refill_delay != 0 || self.trap_pending;
        if early_wake || self.nmi_pending {
            let delay = if early_wake || nmi_at_decode { 2 } else { 3 };
            let wake = self.clocks.wrapping_add(delay);
            self.halt_wake_clock = Some(self.halt_wake_clock.map_or(wake, |clock| clock.min(wake)));
        }
    }

    /// Returns true when the halted CPU wakes up in this clock. A wake up by INTR restarts
    /// prefetching, one clock earlier when the bytes of the last fetch leave the queue below
    /// three bytes. A new NMI together with a masked INTR waits one clock more when no opcode byte
    /// is ready.
    fn halt_wake_ready(&mut self) -> bool {
        if !self.trap_pending {
            self.sample_halt_wake(false);
        }
        if self.halt_wake_clock.is_none_or(|clock| self.clocks < clock) {
            return false;
        }
        if self.halt_refill_delay != 0 {
            self.halt_bus_earliest = None;
            self.halt_fetch_clocks = 0;
            if self.prefetch_suspended {
                self.prefetch_suspended = false;
                let mut delay = u32::from(self.halt_refill_delay);
                if delay > 1
                    && self.pending_prefetch_bytes != 0
                    && self.prefetch_count + usize::from(self.pending_prefetch_bytes) < 3
                {
                    delay -= 1;
                }
                self.prefetch_start_delay = self.prefetch_start_delay.max(delay);
            }
            if self.halt_nmi_wait && self.microcode_prefetch_bytes() == 0 {
                self.halt_nmi_wait = false;
                return false;
            }
        }
        true
    }

    /// Clears the instruction state for the next instruction.
    fn clear_instruction_state(&mut self) {
        self.execution_unit_suspended = false;
        self.loader = Loader::Opcode;
        self.execution_unit = ExecutionUnitState::Running;
        self.micro_state = MicroState::Running;
        self.decode_index = None;
        self.extended_opcode = false;
        self.locked = false;
        self.vector_access = false;
        self.repeat_prefix = 0;
        self.prefix_count = 0;
        self.segment_override = NO_SEGMENT_OVERRIDE;
        self.default_segment = DS as u8;
        self.end_requested = false;
        self.instruction_started = false;
        self.operand_busy_at_e = false;
        self.ea_write_prepared = false;
        self.opr_valid = false;
        self.write_data_ready = false;
        self.opr_latch_pending = false;
        self.index_pending = false;
        self.read_count = 0;
        self.read_head = 0;
        self.decoded_alu_operation = Alu::Pass;
        self.positive_or_nonzero = false;
        self.alu_operation = Alu::Add;
        self.alu_temporary = TA;
        self.alu_commit_flags_on_sigma = false;
    }

    /// Retires the current instruction.
    fn retire_instruction(&mut self) {
        if !self.interrupt_entry {
            self.instruction_count = self.instruction_count.wrapping_add(1);
        }
        self.trap_pending = self.instruction_trap;
        if self.segment_shadow {
            self.boundary_interrupt = None;
        }
        if self.single_instruction {
            self.instruction_done = true;
            return;
        }
        self.clear_instruction_state();
    }

    /// Returns true when an interrupt or a trap is selected for the next boundary.
    const fn boundary_has_interrupt(&self) -> bool {
        matches!(
            self.boundary_interrupt,
            Some(InterruptEntry::Trap | InterruptEntry::Nmi | InterruptEntry::Intr)
        )
    }

    /// Selects `entry` for the next instruction boundary.
    fn latch_boundary(&mut self, entry: InterruptEntry) {
        self.boundary_interrupt = Some(entry);
        self.boundary_trap_flag = (self.decode_flags & TF) != 0;
        self.boundary_sample_clock = self.clocks;
    }

    /// Selects the event of the next instruction boundary. The selection of the next
    /// instruction needs its first byte in the queue, which `opcode_ready` reports.
    fn sample_boundary(&mut self, opcode_ready: bool) {
        if self.boundary_interrupt.is_some() || self.segment_shadow || self.single_instruction {
            return;
        }
        let entry = self.select_interrupt(self.nmi_sampled, self.intr_line, self.instruction_trap);
        if entry != InterruptEntry::None || opcode_ready {
            self.latch_boundary(entry);
        }
    }

    /// Drops the selected boundary event and takes the current interrupt inputs as the samples
    /// of the boundary.
    fn resample_boundary(&mut self, intr: bool, nmi: bool) {
        self.boundary_interrupt = None;
        self.intr_sampled = intr;
        self.nmi_sampled = self.nmi_pending || nmi;
        self.nmi_at_retirement = self.nmi_sampled;
    }

    /// Returns true when the instruction or interrupt entry that starts in this clock traps.
    fn decode_trap(&self) -> bool {
        self.native_mode()
            && if self.boundary_interrupt.is_some() {
                self.boundary_trap_flag
            } else {
                (self.decode_flags & TF) != 0
            }
    }

    /// Returns the event with the highest priority.
    fn select_interrupt(&self, nmi: bool, intr: bool, trap: bool) -> InterruptEntry {
        if nmi {
            InterruptEntry::Nmi
        } else if intr && self.boundary_irq_enabled && (self.decode_flags & IF) != 0 {
            InterruptEntry::Intr
        } else if trap {
            InterruptEntry::Trap
        } else {
            InterruptEntry::None
        }
    }

    /// Returns the event of the current instruction boundary. A halted CPU samples the live
    /// inputs unless the HLT traps.
    fn boundary_interrupt(&self, trap: bool) -> InterruptEntry {
        if self.halted && !trap {
            return self.select_interrupt(self.nmi_pending, self.intr_line, false);
        }
        self.boundary_interrupt.unwrap_or_else(|| {
            self.select_interrupt(self.nmi_at_retirement, self.intr_sampled, trap)
        })
    }

    /// Starts the interrupt microcode of `entry`. With TF set, the trap follows the entry of an
    /// interrupt.
    fn begin_interrupt(&mut self, entry: InterruptEntry) {
        self.prefix_lock_held = false;
        self.clear_instruction_state();
        self.instruction_start_ip = self.registers[IP];
        self.instruction_start_cs = self.registers[CS];
        self.instruction_started = true;
        self.interrupt_entry = true;
        self.boundary_irq_enabled = true;
        self.instruction_native = true;
        self.instruction_trap = entry != InterruptEntry::Trap && self.decode_trap();
        self.trap_pending = false;
        self.boundary_interrupt = None;
        if entry == InterruptEntry::Nmi {
            self.nmi_pending = false;
            self.nmi_sampled = false;
            self.nmi_at_retirement = false;
        }
        self.instruction_done = false;
        self.halted = false;
        self.word_size = true;
        self.micro_address = entry.micro_address();
        self.loader = Loader::Execute;
    }

    /// Retires the instruction when no transfer is pending and the flush is complete. An interrupt
    /// entry may overlap the flush.
    fn finish_instruction(&mut self) {
        if self.request_pending
            || (self.flush_wait != FlushWait::None && !self.flush_overlaps_interrupt)
        {
            self.execution_unit_suspended = true;
            return;
        }
        if self.single_instruction {
            self.loader = Loader::NextOpcode;
            return;
        }
        self.retire_instruction();
    }

    /// Returns true when the microcode may continue after a wait.
    fn resume_microcode(&mut self) -> bool {
        if self.micro_state == MicroState::WaitingForQueueData
            && self.microcode_prefetch_bytes() < self.waiting_queue_bytes as usize
        {
            return false;
        }
        if self.micro_state == MicroState::WaitingForOperand
            && self.request_pending
            && self.read_count == 0
            && !self.request_write_accepted
            && self.execution_unit != ExecutionUnitState::SupplyingWriteData
        {
            return false;
        }
        if self.micro_state == MicroState::WaitingForRequestSlot && self.request_queued {
            return false;
        }

        self.write_waited =
            self.micro_state == MicroState::WaitingForOperand && self.request_write_accepted;
        self.micro_state = MicroState::Running;

        true
    }

    /// Runs one clock of the loader and the execution unit. With `hold` set the loader takes no
    /// first byte of an instruction.
    fn tick_eu<const CAPTURE: bool>(&mut self, hold: bool) {
        if self.execution_unit_suspended {
            return;
        }
        if self.request_queued
            && (self.bus_prefetch
                || matches!(self.t_state, TState::TIdle | TState::T1 | TState::T2)
                || self.request_bytes_completed + self.bus_bytes < self.active_request.bytes)
        {
            return;
        }
        if self.alu_repeat_delay {
            self.alu_repeat_delay = false;
            return;
        }
        if self.micro_branch_delay {
            self.micro_branch_delay = false;
            return;
        }
        if self.micro_state == MicroState::Running {
            self.write_waited = false;
        } else if !self.resume_microcode() {
            self.execution_unit_suspended = true;
            return;
        }

        match self.loader {
            Loader::Opcode => {
                if hold && !self.instruction_started {
                    return;
                }
                if self.flush_wait != FlushWait::None
                    || self.prefetch_count == 0
                    || self.queue_status != 0
                {
                    self.execution_unit_suspended = self.prefetch_count == 0;
                    return;
                }

                if !self.instruction_started {
                    self.prefix_lock_held = false;
                    self.instruction_start_ip = self.registers[IP];
                    self.instruction_start_cs = self.registers[CS];
                    self.instruction_started = true;
                    self.segment_shadow = false;
                    self.boundary_irq_enabled = true;
                    self.instruction_native = self.native_mode();
                    self.instruction_trap = self.decode_trap();
                    self.boundary_interrupt = None;
                    self.interrupt_entry = false;
                }
                self.opcode = self.read_queue(!self.extended_opcode, false);
                self.decode_index = Some(
                    u16::from(self.opcode)
                        + if self.extended_opcode { 256 } else { 0 }
                        + if self.instruction_native { 0 } else { 512 },
                );

                if self.decode_info().miscellaneous {
                    if self.miscellaneous() {
                        self.loader = Loader::PrefixDelay;
                    } else if !self.halted {
                        self.loader = Loader::Finish;
                    }
                } else if self.decode_info().modrm {
                    self.loader = Loader::Modrm;
                } else {
                    self.start_instruction();
                }
                return;
            }
            Loader::PrefixDelay => {
                self.loader = Loader::Opcode;
                return;
            }
            Loader::Modrm => {
                if self.prefetch_count == 0 {
                    self.execution_unit_suspended = true;
                    return;
                }

                self.modrm = self.read_queue(false, false);

                if (self.modrm & 0xC0) == 0xC0 {
                    self.start_instruction();
                } else {
                    self.displacement_bytes = if (self.modrm >> 6) == 1 {
                        1
                    } else if (self.modrm >> 6) == 2 || (self.modrm & 7) == 6 {
                        2
                    } else {
                        0
                    };
                    self.displacement = 0;
                    self.displacement_read = 0;
                    self.displacement_stalled = false;
                    self.loader = if self.displacement_bytes == 1 {
                        Loader::DisplacementDelay
                    } else {
                        Loader::Displacement
                    };

                    if self.displacement_bytes == 0 {
                        if self.decode_info().read_ea || self.decode_info().write_ea {
                            self.begin_ea_setup();
                        } else {
                            self.prepare_ea();
                        }
                    }
                    return;
                }
            }
            Loader::DisplacementDelay => {
                if self.prefetch_count == 0 {
                    self.execution_unit_suspended = true;
                    self.displacement_stalled = true;
                    return;
                }
                self.loader = Loader::Displacement;
                return;
            }
            Loader::Displacement => {
                if self.prefetch_count == 0 {
                    self.execution_unit_suspended = true;
                    self.displacement_stalled = true;
                    return;
                }

                let byte = u32::from(self.read_queue(false, false));
                self.displacement |= (byte << (8 * u32::from(self.displacement_read))) as u16;
                self.displacement_read += 1;

                if self.displacement_read == self.displacement_bytes {
                    if self.displacement_bytes == 1 {
                        self.displacement = Self::extend_byte(self.displacement);
                    }

                    if self.decode_info().read_ea || self.decode_info().write_ea {
                        self.begin_ea_setup();
                        return;
                    }
                    self.prepare_ea();
                } else {
                    self.loader = Loader::DisplacementDelay;
                    return;
                }
            }
            Loader::EaDelay => {
                self.ea_delay = self.ea_delay.wrapping_sub(1);
                if self.ea_delay == 0 {
                    self.prepare_ea();
                }
                return;
            }
            Loader::EaRead => {
                if !self.request_pending {
                    self.latch_opr_from_read();
                    self.loader = Loader::Execute;
                } else {
                    self.execution_unit_suspended = true;
                }
                return;
            }
            Loader::Finish => {
                if self.decode_index.is_some() && self.decode_info().miscellaneous && !self.halted {
                    self.boundary_irq_enabled = (self.decode_flags & IF) != 0;
                    self.sample_boundary(self.prefetch_count != 0);
                }
                self.finish_instruction();
                return;
            }
            Loader::NextOpcode => {
                if self.prefetch_count == 0 || self.queue_status != 0 {
                    self.execution_unit_suspended = self.prefetch_count == 0;
                    return;
                }
                self.prefix_lock_held = false;
                self.read_queue(true, false);
                self.registers[IP] = self.registers[IP].wrapping_sub(1);
                self.retire_instruction();
                return;
            }
            Loader::Execute => {}
        }

        if self.group_decode_delay {
            self.group_decode_delay = false;
            return;
        }

        self.next_micro_address = self.micro_address.wrapping_add(1) & 0x7FFF;
        let retiring = self.end_requested;

        if CAPTURE {
            self.pins.microcode_pointer = Some(self.micro_address);
        }
        self.execute_microcode(self.micro_address);

        if self.micro_state != MicroState::Running {
            return;
        }

        self.write_lookahead =
            self.write_waited && self.next_micro_address == self.micro_address.wrapping_add(1);
        self.micro_steps = self.micro_steps.wrapping_add(1);
        self.micro_address = self.next_micro_address & 0x7FFF;

        if !retiring && self.end_requested {
            self.operand_busy_at_e =
                self.request_pending || (!self.is_v30() && self.request_write_accepted);
            if !self.operand_busy_at_e && self.flush_wait == FlushWait::None {
                self.sample_boundary(self.prefetch_count != 0);
            }
        }

        if retiring {
            let overlap_decode = !self.operand_busy_at_e
                && !self.request_pending
                && !self.request_write_accepted
                && self.queue_status == 0
                && self.next_queue_status == 0;

            if overlap_decode
                && self.prefetch_count != 0
                && self.flush_wait == FlushWait::None
                && self.boundary_interrupt.is_none()
                && !self.single_instruction
                && !self.segment_shadow
            {
                self.latch_boundary(self.boundary_interrupt(self.instruction_trap));
            }
            self.loader = Loader::Finish;
            if !self.request_write_accepted {
                self.finish_instruction();
            }
            if overlap_decode
                && (self.single_instruction
                    || self.segment_shadow
                    || self.boundary_interrupt(self.trap_pending) == InterruptEntry::None)
            {
                self.tick_eu::<CAPTURE>(hold);
            }
        }
    }

    /// Hands a transfer request to the BIU, or queues it behind the pending one.
    fn request_transfer(&mut self, segment: Segment, write: bool, delay: u32) {
        let mut delay = delay;
        if delay == 2
            && write
            && self.index_pending
            && self.clocks.wrapping_sub(self.index_write_clock) >= 2
            && self.opr_valid
            && self.clocks.wrapping_sub(self.opr_clock) >= 2
        {
            delay -= 1;
        }
        self.index_pending = false;
        let segment_register = match segment {
            Segment::ES => ES as u8,
            Segment::SS => SS as u8,
            _ if self.segment_override != NO_SEGMENT_OVERRIDE => self.segment_override,
            _ => self.default_segment,
        };
        let unsegmented = segment == Segment::Io;
        let request = BiuRequest {
            base: if unsegmented {
                0
            } else {
                u32::from(self.registers[usize::from(segment_register)]) << 4
            },
            offset: self.registers[IND],
            bytes: if self.word_size { 2 } else { 1 },
            segment: if unsegmented { 1 } else { segment_register },
            write,
            io: unsegmented && !self.vector_access,
            inta: false,
        };

        if self.request_pending {
            debug_assert!(!self.request_queued, "memory request queue overflow");

            self.queued_request = request;
            self.queued_request_delay = delay;
            self.queued_write_data = self.registers[OPR];
            self.queued_write_data_ready = request.write && self.opr_valid;
            self.queued_forward_read =
                request.write && !self.active_request.write && !self.opr_valid;
            if request.write {
                self.opr_valid = false;
            }
            self.request_queued = true;
            self.execution_unit = ExecutionUnitState::Running;
            return;
        }

        self.begin_request(request, delay);
    }

    /// Makes `request` the active BIU request. It may win arbitration after `delay` clocks. A
    /// prefetch that the BIU already selected still starts, unless the BIU saw the write during
    /// T3 of the preceding write.
    fn begin_request(&mut self, request: BiuRequest, delay: u32) {
        self.active_request = request;
        let reserve_early = request.write && self.request_write_accepted && self.write_lookahead;
        self.request_delay = delay;
        self.request_reserve_delay = if reserve_early {
            delay
        } else {
            delay.saturating_sub(1)
        };
        self.request_write_accepted = false;
        self.request_bytes_completed = 0;
        self.request_read_data = 0;
        self.write_data_ready = false;

        self.request_pending = true;

        if !request.write {
            self.execution_unit = ExecutionUnitState::Running;
        } else if self.opr_valid {
            self.supply_write_data();
        } else {
            self.execution_unit = ExecutionUnitState::SupplyingWriteData;
        }
    }

    /// Hands OPR to the BIU as the write data.
    fn supply_write_data(&mut self) {
        self.execution_unit_suspended = false;
        self.write_data = self.registers[OPR];
        self.write_data_ready = true;
        self.opr_valid = false;
        self.execution_unit = ExecutionUnitState::Running;
    }

    /// Starts the EA setup in the clock that reads the last ModR/M or displacement byte. The rules
    /// for fetches with wait states are fitted to measurements of a PC-9801VM2.
    fn begin_ea_setup(&mut self) {
        let waited_fetch_ends =
            self.prefetch_publish_delay == PREFETCH_PUBLISH_CLOCKS && self.bus_cycle_waited;
        let setup = if self.displacement_bytes == 0 {
            let fetch_ends = self.bus_prefetch
                && matches!(self.t_state, TState::T3 | TState::TWait | TState::T4);
            if fetch_ends || waited_fetch_ends || self.prefetch_publish_delay == 1 {
                EA_SETUP_DURING_FETCH
            } else {
                EA_SETUP_WITHOUT_DISPLACEMENT
            }
        } else if self.displacement_stalled && self.t_state != TState::TWait {
            EA_SETUP_AFTER_STALLED_DISPLACEMENT
        } else if waited_fetch_ends {
            EA_SETUP_DURING_FETCH
        } else if self.displacement_bytes == 1 {
            EA_SETUP_AFTER_BYTE_DISPLACEMENT
        } else {
            EA_SETUP_AFTER_WORD_DISPLACEMENT
        };
        self.ea_delay = setup.clocks;
        self.ea_reserved_clocks = setup.reserved_clocks;
        self.loader = Loader::EaDelay;
    }

    /// Returns true when the EA setup reserves the bus for the initial operand transfer.
    fn ea_reserves_bus(&self) -> bool {
        self.loader == Loader::EaDelay
            && (self.decode_info().read_ea || self.decode_info().write_ea)
            && self.ea_delay <= self.ea_reserved_clocks
    }

    /// Runs one clock of the bus interface unit.
    #[inline(always)]
    fn tick_biu<const CAPTURE: bool, H: Host>(&mut self, host: &mut H) {
        if self.suspend_delay != 0 {
            self.suspend_delay -= 1;
            if self.suspend_delay <= 1 {
                self.prefetch_suspended = true;
            }
        }
        let fetch_ready = self.prefetch_start_delay == 0;
        if self.prefetch_start_delay != 0 {
            self.prefetch_start_delay -= 1;
        }
        if self.request_queued && self.queued_request_delay != 0 {
            self.queued_request_delay -= 1;
        }
        let request_delay = self.request_delay;
        if self.request_delay != 0 {
            self.request_delay -= 1;
        }
        if self.t_state == TState::TIdle {
            self.start_bus_cycle(fetch_ready, request_delay);
            if self.t_state == TState::TIdle {
                self.tick_halt_bus::<CAPTURE, H>(host);
                if self.bus_idle_clocks < 2 {
                    self.bus_idle_clocks += 1;
                }
                return;
            }
            self.halt_phase = TState::TIdle;
            self.bhe_pin = self.is_v30() && self.bus_bytes == 1 && (self.bus_address & 1) == 0;
        }
        self.bus_idle_clocks = 0;
        self.wait_clock = self.t_state == TState::TWait;

        match self.t_state {
            TState::T1 => {
                if CAPTURE {
                    let ready = host.ready();
                    self.capture_bus(ready);
                }
                host.start_access(self.bus_address, self.bus_status(), self.bus_bytes);
                self.multiplexed = self.bus_address;
                self.bus_cycle_waited = false;
                self.t_state = TState::T2;
            }
            TState::T2 => {
                if CAPTURE {
                    let ready = host.ready();
                    self.capture_bus(ready);
                }
                if self.bus_inta {
                    self.interrupt_lock = !self.interrupt_lock;
                }
                self.multiplexed = (self.bus_address & 0xFFFF)
                    | (u32::from(SEGMENT_STATUS[usize::from(self.bus_segment)]) << 16)
                    | if (self.registers[FLAGS] & IF) != 0 {
                        0x40000
                    } else {
                        0
                    };

                if self.bus_write {
                    let shift = u32::from(self.request_bytes_completed) * 8;
                    let data = if self.write_data_ready {
                        self.write_data
                    } else {
                        self.registers[OPR]
                    };
                    self.drive_data_pins((u32::from(data) >> shift) as u16);
                    if self.write_data_ready {
                        host.drive_write_data((u32::from(self.write_data) >> shift) as u16);
                    }
                }
                self.t_state = TState::T3;
            }
            TState::T3 | TState::TWait => {
                if self.bus_write {
                    if !self.write_data_ready {
                        self.supply_write_data();
                    }
                    self.bus_value = (u32::from(self.write_data)
                        >> (u32::from(self.request_bytes_completed) * 8))
                        as u16;
                    host.drive_write_data(self.bus_value);
                }
                let ready = host.ready();
                if CAPTURE {
                    self.capture_bus(ready);
                }
                if self.bus_write {
                    self.drive_data_pins(self.bus_value);
                    if self.t_state == TState::T3 {
                        self.request_write_accepted = self.request_bytes_completed + self.bus_bytes
                            == self.active_request.bytes;
                        self.execution_unit_suspended = false;
                    }
                }
                if !ready {
                    self.bus_cycle_waited = true;
                    self.t_state = TState::TWait;
                    return;
                }
                if self.bus_write {
                    let status = if self.bus_io {
                        BusStatus::IoWrite
                    } else {
                        BusStatus::MemoryWrite
                    };
                    host.write(self.bus_address, self.bus_value, status, self.bus_bytes);
                } else if self.bus_inta {
                    self.bus_value = host.acknowledge();
                } else {
                    let status = if self.bus_prefetch {
                        BusStatus::InstructionFetch
                    } else if self.bus_io {
                        BusStatus::IoRead
                    } else {
                        BusStatus::MemoryRead
                    };
                    self.bus_value = host.read(self.bus_address, status, self.bus_bytes);
                }

                let driven = self.drive_data_pins(self.bus_value);
                if CAPTURE {
                    self.pins.data = driven;
                    self.pins.data_valid = true;
                }
                self.t_state = TState::T4;
            }
            TState::T4 => {
                if CAPTURE {
                    let ready = host.ready();
                    self.capture_bus(ready);
                }
                self.complete_bus_cycle();
            }
            TState::TIdle => {}
        }
    }

    /// Runs one clock of the HALT bus status on the idle bus. The BIU announces the halt once,
    /// after an idle clock, and a bus cycle ends the status.
    fn tick_halt_bus<const CAPTURE: bool, H: Host>(&mut self, host: &mut H) {
        if self.bus_idle_clocks != 0
            && self
                .halt_bus_earliest
                .is_some_and(|clock| self.clocks >= clock)
        {
            self.halt_bus_earliest = None;
            self.halt_phase = TState::T1;
            self.bhe_pin = self.is_v30();
            if !self.bus_write && self.bus_bytes != 0 {
                self.multiplexed = (self.multiplexed & 0xF0000) | (self.bus_address & 0xFFFF);
            }
        }
        if CAPTURE && self.halt_phase != TState::TIdle {
            self.pins.t_state = self.halt_phase;
            self.pins.ale = self.halt_phase == TState::T1;
            self.pins.status = if self.pins.ale {
                BusStatus::Halt
            } else {
                BusStatus::Passive
            };
            self.pins.address = self.multiplexed;
            self.pins.segment = ((self.multiplexed >> 16) & 3) as u8;
            self.pins.bhe = self.bhe_pin;
            self.pins.ready = host.ready();
        }
        self.halt_phase = match self.halt_phase {
            TState::T1 => TState::T2,
            TState::T2 => TState::T3,
            TState::T3 => TState::T4,
            TState::TIdle | TState::T4 | TState::TWait => TState::TIdle,
        };
    }

    /// Returns the bus status of the current bus cycle.
    fn bus_status(&self) -> BusStatus {
        if self.bus_inta {
            BusStatus::InterruptAcknowledge
        } else if self.bus_prefetch {
            BusStatus::InstructionFetch
        } else if self.bus_io {
            if self.bus_write {
                BusStatus::IoWrite
            } else {
                BusStatus::IoRead
            }
        } else if self.bus_write {
            BusStatus::MemoryWrite
        } else {
            BusStatus::MemoryRead
        }
    }

    /// Starts the pending EU transfer or a prefetch when the bus is idle. A prefetch that starts
    /// one clock after a CS write uses the last CS value. A transfer that becomes ready in the
    /// first idle clock waits for the second one, except after a write with wait states.
    fn start_bus_cycle(&mut self, fetch_ready: bool, request_delay: u32) {
        let request_ready = request_delay == 0;
        let request_reserved = self.request_pending && request_delay <= self.request_reserve_delay;

        let follows_waited_write = self.bus_write && self.bus_cycle_waited;
        if self.request_pending
            && request_ready
            && (self.bus_idle_clocks != 1 || follows_waited_write)
        {
            self.bus_prefetch = false;
            self.bus_write = self.active_request.write;
            self.bus_io = self.active_request.io;
            self.bus_address = self.active_request.base.wrapping_add(u32::from(
                self.active_request
                    .offset
                    .wrapping_add(u16::from(self.request_bytes_completed)),
            )) & if self.bus_io { 0xFFFF } else { 0xFFFFF };
            self.bus_bytes = self.transfer_width(
                self.bus_address,
                self.active_request
                    .bytes
                    .wrapping_sub(self.request_bytes_completed),
            );
            self.bus_segment = self.active_request.segment;

            self.bus_inta = self.active_request.inta;
            self.t_state = TState::T1;
        } else if fetch_ready
            && !self.prefetch_suspended
            && !request_reserved
            && self.prefetch_count + usize::from(self.pending_prefetch_bytes)
                <= self.prefetch_limit(self.pfp)
            && !self.ea_reserves_bus()
        {
            self.bus_prefetch = true;
            self.bus_write = false;
            self.bus_io = false;
            self.bus_inta = false;
            let segment = if self.clocks.wrapping_sub(self.cs_clock) == 1 {
                self.previous_cs
            } else {
                self.registers[CS]
            };
            self.bus_address = ((u32::from(segment) << 4) + u32::from(self.pfp)) & 0xFFFFF;
            self.bus_bytes = self.transfer_width(u32::from(self.pfp), 2);
            self.bus_segment = CS as u8;
            self.bus_generation = self.fetch_generation;
            self.t_state = TState::T1;
        }
    }

    /// Records the pins of the current bus cycle in the snapshot.
    fn capture_bus(&mut self, ready: bool) {
        self.pins.t_state = self.t_state;
        self.pins.ready = ready;
        self.pins.ale = self.t_state == TState::T1;
        self.pins.bhe = self.bhe_pin;
        self.pins.address = self.bus_address;
        self.pins.status = if self.t_state as u8 <= TState::T2 as u8 {
            self.bus_status()
        } else {
            BusStatus::Passive
        };
        self.pins.segment = if self.t_state == TState::T1 {
            4
        } else {
            SEGMENT_STATUS[usize::from(self.bus_segment)]
        };
        let strobe = if self.t_state == TState::T2 {
            if self.bus_write { 2 } else { 4 }
        } else if self.t_state == TState::T3 || self.t_state == TState::TWait {
            if self.bus_write { 3 } else { 4 }
        } else {
            0
        };
        self.pins.memory = if self.bus_io || self.bus_inta {
            0
        } else {
            strobe
        };
        self.pins.io = if self.bus_io { strobe } else { 0 };
    }

    /// Returns the OPR value of a completed byte read from memory. The V20 reads ones in the high
    /// byte. On the V30 the lane without data keeps its address bits, and an odd address swaps
    /// both lanes.
    fn byte_memory_operand(&self) -> u16 {
        if !self.is_v30() {
            return 0xFF00 | self.bus_value;
        }
        let lanes = self.multiplexed as u16;
        if (self.bus_address & 1) != 0 {
            lanes.swap_bytes()
        } else {
            lanes
        }
    }

    /// Completes the bus cycle in T4: publishes fetched bytes or collects the transfer data.
    fn complete_bus_cycle(&mut self) {
        self.execution_unit_suspended = false;
        if self.bus_prefetch {
            let refill_after_fetch = core::mem::replace(&mut self.refill_after_fetch, false);
            if self.bus_generation == self.fetch_generation {
                self.pending_prefetch_data = self.bus_value;
                self.pending_prefetch_bytes = self.bus_bytes;
                self.prefetch_publish_delay = PREFETCH_PUBLISH_CLOCKS;
                self.pfp = self.pfp.wrapping_add(u16::from(self.bus_bytes));
                if refill_after_fetch {
                    self.prefetch_start_delay = self
                        .prefetch_start_delay
                        .max(u32::from(PREFETCH_PUBLISH_CLOCKS) + 1);
                }
            }
        } else {
            if !self.bus_write {
                if self.active_request.bytes == 1 && !self.bus_io && !self.bus_inta {
                    self.request_read_data = self.byte_memory_operand();
                } else {
                    self.request_read_data |= (u32::from(self.bus_value)
                        << (u32::from(self.request_bytes_completed) * 8))
                        as u16;
                }
            }

            self.request_bytes_completed =
                self.request_bytes_completed.wrapping_add(self.bus_bytes);

            if self.request_bytes_completed == self.active_request.bytes {
                if !self.bus_write {
                    // A guest program can overflow the result queue. The reference core raises an
                    // error here, the port wraps the index into the four entries.
                    self.read_results
                        [self.read_head.wrapping_add(self.read_count) % READ_RESULT_CAPACITY] =
                        self.request_read_data;
                    self.read_count = self.read_count.wrapping_add(1);
                }

                self.request_pending = false;

                if self.request_queued {
                    self.request_queued = false;
                    if self.queued_forward_read {
                        self.latch_opr_from_read();
                        self.queued_write_data = self.registers[OPR];
                        self.queued_write_data_ready = true;
                    }
                    self.begin_request(self.queued_request, self.queued_request_delay);
                    self.request_reserve_delay = 1;

                    if self.active_request.write && self.queued_write_data_ready {
                        self.write_data = self.queued_write_data;
                        self.write_data_ready = true;
                        self.opr_valid = false;
                        self.execution_unit = ExecutionUnitState::Running;
                    }
                }
            }
        }

        self.t_state = TState::TIdle;
    }

    /// Drives the data pins with `value` at the bus width and alignment and returns the lanes.
    /// A V30 byte write drives the whole write data word. The word is swapped for an odd address and
    /// for both halves of a split word write.
    fn drive_data_pins(&mut self, value: u16) -> u16 {
        let shift = if self.is_v30() && (self.bus_address & 1) != 0 {
            8
        } else {
            0
        };
        let mask: u32 = if self.bus_bytes == 2 {
            0xFFFF
        } else {
            0xFFu32 << shift
        };
        let driven = ((u32::from(value) << shift) & mask) as u16;

        if self.bus_write && self.is_v30() && self.bus_bytes == 1 {
            let word = if self.write_data_ready {
                self.write_data
            } else {
                self.registers[OPR]
            };
            let swapped = self.active_request.bytes == 2 || (self.bus_address & 1) != 0;
            let lanes = if swapped { word.swap_bytes() } else { word };
            self.multiplexed = (self.multiplexed & 0xF0000) | u32::from(lanes);
        } else {
            self.multiplexed = (self.multiplexed & !mask) | u32::from(driven);
        }
        driven
    }
}

#[cfg(test)]
mod tests {
    use common::Cpu as _;

    use super::{
        test_support::{
            DirectHost, HANDLER_SEGMENT, IRQ_VECTOR, MODELS, STACK_POINTER, STACK_SEGMENT,
            opcode_in_progress, run_to_halt, run_until, setup, word_at,
        },
        *,
    };

    #[test]
    fn reset_state_matches_the_reference() {
        for model in [NecVx0Model::V20, NecVx0Model::V30] {
            let cpu = NecVx0::new(model);
            assert_eq!(cpu.register(Register::Cs), 0xFFFF);
            assert_eq!(cpu.register(Register::Pc), 0x0000);
            assert_eq!(cpu.register(Register::Flags), 0xF002);
            assert_eq!(cpu.instruction_segment(), 0xFFFF);
            assert_eq!(cpu.k, 0xFFFF);
            assert!(cpu.native_mode());
            assert!(cpu.instruction_boundary());
            assert_eq!(cpu.clocks.wrapping_sub(cpu.pc_read_clock), 3);
            assert_eq!(cpu.clocks.wrapping_sub(cpu.cs_clock), 3);
        }
        assert_eq!(NecVx0::new(NecVx0Model::V20).queue_capacity(), 4);
        assert_eq!(NecVx0::new(NecVx0Model::V30).queue_capacity(), 6);
    }

    #[test]
    fn byte_registers_map_to_the_word_halves() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.set_register(Register::Bx, 0x1234);
        assert_eq!(cpu.read_byte_operand(3), 0x1234);
        assert_eq!(cpu.read_byte_operand(7), 0x3412);
        cpu.write_byte_reg(7, 0x1AB);
        cpu.write_byte_reg(1, 0xCD);
        assert_eq!(cpu.register(Register::Bx), 0xAB34);
        assert_eq!(cpu.register(Register::Cx), 0x00CD);
    }

    #[test]
    fn v30_byte_write_drives_the_whole_word() {
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        cpu.bus_write = true;
        cpu.bus_bytes = 1;
        cpu.active_request.bytes = 1;
        cpu.write_data = 0xA404;
        cpu.write_data_ready = true;
        cpu.bus_address = 0x6FA5A;
        cpu.multiplexed = 0x1FA5A;
        assert_eq!(cpu.drive_data_pins(0xA404), 0x0004);
        assert_eq!(cpu.multiplexed, 0x1A404);
        cpu.bus_address = 0x6FA5B;
        assert_eq!(cpu.drive_data_pins(0xA404), 0x0400);
        assert_eq!(cpu.multiplexed, 0x104A4);
    }

    #[test]
    fn emulated_compare_keeps_the_accumulator() {
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        cpu.set_register(Register::Ax, 0x1234);
        cpu.instruction_native = false;
        cpu.decoded_alu_operation = Alu::Cmp;
        cpu.write_byte_reg(0, 0x99);
        assert_eq!(cpu.register(Register::Ax), 0x1234);
        cpu.write_byte_reg(4, 0x99);
        assert_eq!(cpu.register(Register::Ax), 0x9934);
    }

    #[test]
    fn write_flags_protects_the_mode_flag() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.write_flags(0x0000);
        assert_eq!(cpu.register(Register::Flags), 0xF002);
        cpu.finish_flags_writeback();
        assert_eq!(cpu.register(Register::Flags), 0xF002);
        cpu.enter_emulation();
        assert_eq!(cpu.register(Register::Flags), 0x7002);
        cpu.write_flags(0x0FD5);
        assert_eq!(cpu.register(Register::Flags), 0x7FD7);
        cpu.leave_emulation();
        assert!(cpu.native_mode());
    }

    #[test]
    fn direction_step_follows_df_and_width() {
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        assert_eq!(cpu.direction_step(), 2);
        cpu.word_size = false;
        assert_eq!(cpu.direction_step(), 1);
        cpu.set_register(Register::Flags, 0xF402);
        assert_eq!(cpu.direction_step(), 0xFFFF);
        cpu.word_size = true;
        assert_eq!(cpu.direction_step(), 0xFFFE);
    }

    #[test]
    fn extend_byte_copies_bit_7() {
        assert_eq!(NecVx0::extend_byte(0x1280), 0xFF80);
        assert_eq!(NecVx0::extend_byte(0x127F), 0x007F);
    }

    #[test]
    fn set_prefetch_queue_fills_the_queue_and_the_bus_latch() {
        let mut cpu = NecVx0::new(NecVx0Model::V30);
        cpu.set_register(Register::Cs, 0x1000);
        cpu.set_register(Register::Pc, 0x01FF);
        cpu.set_register(Register::Flags, 0xF202);
        cpu.set_prefetch_queue(&[0x90, 0xEB, 0xFE]);
        assert_eq!(cpu.queue_length(), 3);
        assert_eq!(cpu.queued_byte(1), 0xEB);
        assert_eq!(cpu.pfp, 0x0202);
        assert_eq!(cpu.prefetch_start_delay, 2);
        assert_eq!(cpu.multiplexed, 0x60200 | 0xFE);
        assert_eq!(cpu.real_ip(), 0x01FF);
    }

    #[test]
    #[should_panic(expected = "initial queue exceeds model capacity")]
    fn set_prefetch_queue_rejects_an_oversized_queue() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.set_prefetch_queue(&[0x90; 5]);
    }

    /// Runs `program` with a maskable interrupt pending from the first clock and returns the
    /// offset that the interrupt pushes as its return address.
    fn interrupt_return_offset(model: NecVx0Model, program: &[u8]) -> u16 {
        let (mut cpu, mut bus) = setup(model, program);
        bus.interrupts.raise(0, IRQ_VECTOR);
        run_to_halt(&mut cpu, &mut bus);
        assert_eq!(bus.interrupts.acknowledge_cycles.len(), 1, "{model:?}");
        assert_eq!(cpu.cs(), HANDLER_SEGMENT, "{model:?}");
        word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6)
    }

    #[test]
    fn segment_transfers_defer_the_interrupt_through_the_next_instruction() {
        let programs: [(&str, &[u8], u16); 6] = [
            ("POP ES", &[0x06, 0xFB, 0x07, 0x40, 0x40, 0xF4], 4),
            ("POP SS", &[0x16, 0xFB, 0x17, 0x40, 0x40, 0xF4], 4),
            ("POP DS", &[0x1E, 0xFB, 0x1F, 0x40, 0x40, 0xF4], 4),
            ("MOV ES, AX", &[0xFB, 0x8E, 0xC0, 0x40, 0x40, 0xF4], 4),
            (
                "MOV ES, [0600h]",
                &[0xFB, 0x8E, 0x06, 0x00, 0x06, 0x40, 0x40, 0xF4],
                6,
            ),
            ("MOV AX, ES", &[0xFB, 0x8C, 0xC0, 0x40, 0x40, 0xF4], 4),
        ];
        for model in MODELS {
            for (name, program, expected) in programs {
                assert_eq!(
                    interrupt_return_offset(model, program),
                    expected,
                    "{model:?} {name}"
                );
            }
        }
    }

    #[test]
    fn plain_instruction_takes_the_interrupt_at_its_end() {
        for model in MODELS {
            assert_eq!(
                interrupt_return_offset(model, &[0xFB, 0x90, 0x40, 0x40, 0xF4]),
                2,
                "{model:?}"
            );
        }
    }

    #[test]
    fn popf_that_sets_if_defers_the_interrupt_through_the_next_instruction() {
        for model in MODELS {
            assert_eq!(
                interrupt_return_offset(model, &[0x68, 0x00, 0x02, 0x9D, 0x40, 0x40, 0xF4]),
                5,
                "{model:?}"
            );
        }
    }

    #[test]
    fn interrupted_string_instruction_returns_past_the_repeated_prefixes() {
        let prefixes: [(&[u8], u16); 5] = [
            (&[0xF3, 0xF3], 1),
            (&[0xF3, 0xF3, 0xF3, 0xF3], 1),
            (&[0x26, 0x26, 0xF3], 2),
            (&[0xF3, 0x26, 0xF0], 3),
            (&[0xF0, 0xF0, 0xF3, 0x26, 0x26], 3),
        ];
        for model in MODELS {
            for (prefix, classes) in prefixes {
                let mut program = vec![0xFB, 0xB9, 0x64, 0x00, 0xBF, 0x00, 0x08, 0xB0, 0xAA];
                program.extend_from_slice(prefix);
                program.extend_from_slice(&[0xAA, 0xF4]);
                let string_offset = (program.len() - 2) as u16;
                let (mut cpu, mut bus) = setup(model, &program);
                run_until(&mut cpu, &mut bus, 1, |_, bus| bus.memory[0x800] == 0xAA);
                bus.interrupts.raise(bus.cycle, IRQ_VECTOR);
                run_to_halt(&mut cpu, &mut bus);
                let context = format!("{model:?} {prefix:02X?}");
                assert!((1..100).contains(&cpu.cx()), "{context}");
                assert_eq!(
                    word_at(&bus, STACK_SEGMENT, STACK_POINTER - 6),
                    string_offset - classes,
                    "{context}"
                );
            }
        }
    }

    #[test]
    fn prefix_count_holds_the_prefix_classes() {
        let programs: [(&[u8], u8, bool, u8); 4] = [
            (&[0x26, 0x26, 0x8B, 0x06, 0x00, 0x06, 0xF4], 0x8B, false, 1),
            (
                &[0xF3, 0x26, 0xF0, 0x8B, 0x06, 0x00, 0x06, 0xF4],
                0x8B,
                false,
                3,
            ),
            (&[0x0F, 0x28, 0xC0, 0xF4], 0x28, true, 0),
            (&[0xF3, 0x0F, 0x28, 0xC0, 0xF4], 0x28, true, 1),
        ];
        for model in MODELS {
            for (program, opcode, extended, classes) in programs {
                let (mut cpu, mut bus) = setup(model, program);
                run_until(&mut cpu, &mut bus, 1, |cpu, _| {
                    opcode_in_progress(cpu) == Some(opcode) && cpu.extended_opcode == extended
                });
                assert_eq!(cpu.prefix_count, classes, "{model:?} {program:02X?}");
            }
        }
    }

    #[test]
    fn jump_through_a_byte_register_reads_the_whole_word_register() {
        // MOV BX, 0010h; JMP BH (FE /4); HLT
        let mut program = [0xF4; 0x14];
        program[..5].copy_from_slice(&[0xBB, 0x10, 0x00, 0xFE, 0xE7]);
        for model in MODELS {
            let (mut cpu, mut bus) = setup(model, &program);
            run_to_halt(&mut cpu, &mut bus);
            assert_eq!(cpu.ip(), 0x0011, "{model:?}");
        }
    }

    #[test]
    fn byte_read_exposes_both_bytes_of_the_operand_register() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.bus_value = 0x34;
        assert_eq!(cpu.byte_memory_operand(), 0xFF34);

        let mut cpu = NecVx0::new(NecVx0Model::V30);
        cpu.multiplexed = 0x2_1234;
        cpu.bus_address = 0x1200;
        assert_eq!(cpu.byte_memory_operand(), 0x1234);
        cpu.bus_address = 0x1201;
        assert_eq!(cpu.byte_memory_operand(), 0x3412);
    }

    /// Returns the address of a prefetch that starts `clocks` clocks after a CS write.
    fn fetch_address_after_cs_write(model: NecVx0Model, clocks: u64, redirect: bool) -> u32 {
        let mut cpu = NecVx0::new(model);
        cpu.write_segment(CS, 0x1000, false);
        cpu.clocks += 10;
        cpu.write_segment(CS, 0x2000, false);
        cpu.clocks += clocks;
        if redirect {
            cpu.redirect(0x3000, 0);
        }
        cpu.start_bus_cycle(true, 0);
        assert!(cpu.bus_prefetch, "{model:?}");
        cpu.bus_address
    }

    #[test]
    fn prefetch_one_clock_after_a_cs_write_uses_the_last_segment() {
        for model in MODELS {
            assert_eq!(fetch_address_after_cs_write(model, 0, false), 0x20000);
            assert_eq!(fetch_address_after_cs_write(model, 1, false), 0x10000);
            assert_eq!(fetch_address_after_cs_write(model, 2, false), 0x20000);
        }
    }

    #[test]
    fn redirect_one_clock_after_a_cs_write_fetches_from_the_new_segment() {
        for model in MODELS {
            assert_eq!(fetch_address_after_cs_write(model, 1, true), 0x30000);
        }
    }

    /// Returns the clocks from an NMI together with a masked INTR to the interrupt entry of a
    /// halted CPU with `queue` in the prefetch queue.
    fn halt_wake_clocks(model: NecVx0Model, queue: &[u8]) -> u64 {
        let (mut cpu, mut bus) = setup(model, &[0xF4, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90, 0x90]);
        cpu.run_for(100, &mut bus);
        assert!(cpu.halted(), "{model:?}");
        cpu.set_prefetch_queue(queue);
        let mut host = DirectHost::from_bus(&bus);
        host.interrupts.raise(0, IRQ_VECTOR);
        cpu.set_nmi_line(true);
        let start = cpu.clocks;
        while cpu.halted() {
            cpu.clock(&mut host);
        }
        cpu.clocks - start
    }

    #[test]
    fn nmi_with_a_masked_interrupt_waits_one_clock_for_an_empty_queue() {
        for model in MODELS {
            assert_eq!(
                halt_wake_clocks(model, &[]),
                halt_wake_clocks(model, &[0x90]) + 1,
                "{model:?}"
            );
        }
    }
}
