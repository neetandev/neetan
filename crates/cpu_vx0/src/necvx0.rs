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

/// Native opcode of POPF.
const POPF_OPCODE: u8 = 0x9D;

/// Microcode entry of the NMI sequence.
const NMI_ENTRY: u16 = 0x7002;
/// Microcode entry of the maskable interrupt sequence.
const INTR_ENTRY: u16 = 0x7020;
/// Microcode entry of the trap (single step) sequence.
const TRAP_ENTRY: u16 = 0x7000;

/// Clock value that lies three clocks before the first clock.
const PC_READ_CLOCK_RESET: u64 = 0u64.wrapping_sub(3);

/// Storage size of the prefetch queue in bytes.
const PREFETCH_QUEUE_STORAGE: usize = 6;

/// Free queue bytes the V20 BIU needs before it starts a prefetch.
const V20_PREFETCH_FREE_BYTES: usize = 1;

/// Free queue bytes the V30 BIU needs before it starts a prefetch: room for a whole word.
const V30_PREFETCH_FREE_BYTES: usize = 2;

/// Clocks from the operand read of the EA setup without a displacement to the first clock in
/// which the V20 may start the operand transfer.
const V20_EA_DELAY_WITHOUT_DISPLACEMENT: u8 = 4;

/// Clocks from the operand read of the EA setup without a displacement to the first clock in
/// which the V30 may start the operand transfer, one clock earlier than on the V20.
const V30_EA_DELAY_WITHOUT_DISPLACEMENT: u8 = 3;

/// Clocks of the EA setup after the last displacement byte for a one-byte displacement that the
/// queue delivered without a stall.
const EA_DELAY_AFTER_SHORT_DISPLACEMENT: u8 = 2;

/// Clocks of the EA setup after the last displacement byte for a two-byte displacement or a
/// displacement fetch that stalled.
const EA_DELAY_AFTER_LONG_DISPLACEMENT: u8 = 3;

/// Clocks of the EA setup after the last displacement byte of a V30 instruction that transfers
/// a memory operand. One-byte and two-byte displacements take the same delay, with or without
/// a stall in the displacement fetch.
const V30_EA_DELAY_AFTER_DISPLACEMENT: u8 = 2;

/// Decode indexes of the native MOV and POP forms that store their ModR/M memory operand
/// without a read: MOV r/m,reg (88, 89), POP r/m (8F) and MOV r/m,imm (C6, C7).
const NATIVE_STORE_DECODE_INDEXES: [u16; 5] = [0x88, 0x89, 0x8F, 0xC6, 0xC7];

/// Clocks until the V30 BIU starts the next prefetch after the execution unit takes a byte from
/// a full queue.
const V30_PREFETCH_RESTART_CLOCKS: u32 = 1;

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

    /// Returns the free queue bytes the BIU needs before it starts a prefetch.
    const fn prefetch_free_bytes(self) -> usize {
        match self {
            NecVx0Model::V20 => V20_PREFETCH_FREE_BYTES,
            NecVx0Model::V30 => V30_PREFETCH_FREE_BYTES,
        }
    }

    /// Returns the clocks of the EA setup without a displacement before the operand transfer.
    const fn ea_delay_without_displacement(self) -> u8 {
        match self {
            NecVx0Model::V20 => V20_EA_DELAY_WITHOUT_DISPLACEMENT,
            NecVx0Model::V30 => V30_EA_DELAY_WITHOUT_DISPLACEMENT,
        }
    }

    /// Returns the clocks of the EA setup after the last displacement byte before the operand
    /// transfer.
    const fn ea_delay_after_displacement(
        self,
        displacement_bytes: u8,
        stalled: bool,
        transfers_memory_operand: bool,
    ) -> u8 {
        match self {
            NecVx0Model::V30 if transfers_memory_operand => V30_EA_DELAY_AFTER_DISPLACEMENT,
            NecVx0Model::V20 | NecVx0Model::V30 if displacement_bytes == 2 || stalled => {
                EA_DELAY_AFTER_LONG_DISPLACEMENT
            }
            NecVx0Model::V20 | NecVx0Model::V30 => EA_DELAY_AFTER_SHORT_DISPLACEMENT,
        }
    }

    /// Returns true when the last two clocks of the EA setup reserve the bus for the operand
    /// transfer. The V30 reserves the bus only after a displacement. Without a displacement, a
    /// prefetch may start during the EA setup.
    const fn ea_setup_reserves_bus(self, displacement_bytes: u8, stalled: bool) -> bool {
        match self {
            NecVx0Model::V20 => displacement_bytes != 1 || stalled,
            NecVx0Model::V30 => displacement_bytes != 0,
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

    /// Returns true when `data` holds the data of a completed transfer.
    pub fn data_valid(&self) -> bool {
        matches!(self.t_state, TState::T3 | TState::TWait) && self.ready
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
    /// Instruction boundaries that still hold off interrupts.
    interrupt_delay: u32,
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
    /// The queue was full when a fetch could start.
    fetch_blocked: bool,
    /// Prefetching restarts after the fetch on the bus.
    fetch_restart_pending: bool,
    /// The microcode waited for a write before this word.
    write_waited: bool,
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
    /// Recorded result sign of a signed multiply or divide, or the BCD string zero accumulator.
    result_negative: bool,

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
    /// Clock of the last CS write.
    cs_clock: u64,
    /// Clock of the last IP read.
    pc_read_clock: u64,
    /// The last CS write came from OPR.
    cs_transfer_pending: bool,
    /// A queue flush waits for the BIU.
    flush_pending: bool,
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
            interrupt_delay: 0,
            interrupt_entry: false,
            instruction_native: true,
            intr_line: false,
            nmi_line: false,
            nmi_pending: false,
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
            displacement_stalled: false,
            ea_write_prepared: false,
            displacement: 0,
            effective_address: 0,
            pfp: 0,
            prefetch_start_delay: 0,
            fetch_generation: 0,
            bus_generation: 0,
            suspend_delay: 0,
            fetch_blocked: false,
            fetch_restart_pending: false,
            write_waited: false,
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
            result_negative: false,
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
            cs_clock: 0,
            pc_read_clock: PC_READ_CLOCK_RESET,
            cs_transfer_pending: false,
            flush_pending: false,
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

    /// Returns the value of a register file slot.
    pub const fn register(&self, register: Register) -> u16 {
        self.registers[register as usize]
    }

    /// Sets the value of a register file slot.
    pub const fn set_register(&mut self, register: Register, value: u16) {
        self.registers[register as usize] = value;
    }

    /// Returns the whole register file.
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
        self.fetch_blocked = false;
        self.fetch_restart_pending = false;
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

    /// Holds off interrupts for the next two instruction boundaries.
    fn defer_interrupt(&mut self) {
        self.interrupt_delay = 2;
    }

    /// Requests an interrupt acknowledge transfer.
    fn request_interrupt_acknowledge(&mut self) {
        self.word_size = true;
        let request = BiuRequest {
            base: 0,
            offset: 0,
            bytes: 2,
            segment: 0,
            write: false,
            io: false,
            inta: true,
        };
        self.begin_request(request);
    }

    /// Sign-extends the low byte of `value` to a word.
    fn extend_byte(value: u16) -> u16 {
        if (value & 0x80) != 0 {
            value | 0xFF00
        } else {
            value & 0xFF
        }
    }

    /// Returns byte register `index` (AL, CL, DL, BL, AH, CH, DH, BH).
    fn read_byte_reg(&self, index: u32) -> u8 {
        let shift = if (index & 4) != 0 { 8 } else { 0 };
        (self.registers[AX + (index & 3) as usize] >> shift) as u8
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

    /// Sets segment register `index`. A CS load records its clock and source.
    fn write_segment(&mut self, index: usize, value: u16, from_operand: bool) {
        self.registers[index & 3] = value;
        if index == CS {
            self.cs_clock = self.clocks;
            self.cs_transfer_pending = from_operand;
        }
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

    /// Reads instruction operand `operand`.
    fn read_operand(&mut self, operand: Operand) -> u16 {
        match operand.kind {
            OperandKind::Word => self.registers[AX + usize::from(operand.index)],
            OperandKind::Byte => u16::from(self.read_byte_reg(u32::from(operand.index))),
            OperandKind::Segment => self.registers[usize::from(operand.index & 3)],
            OperandKind::Memory => self.read_opr(),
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

    /// Writes FLAGS with the reserved bits set and the mode flag protected. A native POPF that
    /// sets IF defers interrupts through the next instruction.
    fn write_flags(&mut self, value: u16) {
        self.registers[FLAGS] = (value & (ALU_FLAGS | CONTROL_FLAGS))
            | FIXED_FLAGS
            | if self.mode_flag_writable {
                value & MF
            } else {
                MF
            };
        if self.instruction_native
            && !self.extended_opcode
            && self.opcode == POPF_OPCODE
            && (value & IF) != 0
        {
            self.defer_interrupt();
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
        let value = self.read_queue(false);
        self.next_queue_status = self.queue_status;
        self.next_queue_byte = self.queue_byte;
        self.queue_status = status;
        self.queue_byte = byte;

        value
    }

    /// Takes the front byte of the queue and advances IP. `first` marks a first byte.
    fn read_queue(&mut self, first: bool) -> u8 {
        debug_assert!(self.prefetch_count != 0, "queue underflow");

        let value = self.prefetch_queue[self.prefetch_head];

        self.prefetch_head = (self.prefetch_head + 1) % PREFETCH_QUEUE_STORAGE;
        self.prefetch_count = self.prefetch_count.wrapping_sub(1);

        if self.fetch_blocked && self.prefetch_room() {
            self.fetch_blocked = false;
            self.fetch_restart_pending = self.t_state != TState::TIdle && self.bus_prefetch;
            self.prefetch_start_delay = match self.model {
                NecVx0Model::V20 => {
                    if self.prefetch_publish_delay != 0 {
                        u32::from(self.prefetch_publish_delay) + 1
                    } else {
                        2
                    }
                }
                NecVx0Model::V30 => V30_PREFETCH_RESTART_CLOCKS,
            };
        }

        self.registers[IP] = self.registers[IP].wrapping_add(1);
        self.queue_status = if first { 1 } else { 3 };
        self.queue_byte = value;
        value
    }

    /// Returns true when the queue has room for the next prefetch. The count holds the queue
    /// bytes and the bytes of a completed prefetch that the BIU has not yet published to the
    /// queue. The count leaves out the bytes of a prefetch cycle in T1 to T4.
    const fn prefetch_room(&self) -> bool {
        self.prefetch_count
            + self.pending_prefetch_bytes as usize
            + self.model.prefetch_free_bytes()
            <= self.model.queue_capacity()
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

    /// Requests suspension of prefetching (SUSP).
    fn suspend_prefetch(&mut self) {
        self.suspend_delay = 3;
    }

    /// Returns true when a queue flush may proceed. `wait_for_biu` waits for the suspension.
    fn prefetch_flush_ready(&mut self, wait_for_biu: bool) -> bool {
        if !wait_for_biu && !self.flush_pending {
            return true;
        }
        if !self.flush_pending && self.suspend_delay == 0 && !self.prefetch_suspended {
            return true;
        }
        if !self.flush_pending
            && self.suspend_delay == 0
            && !(self.t_state != TState::TIdle && self.bus_prefetch)
        {
            return true;
        }
        self.micro_state = MicroState::WaitingForPrefetch;
        false
    }

    /// Flushes the prefetch queue (FLUSH) and restarts prefetching at IP.
    fn flush_prefetch(&mut self, from_operand: bool, from_alu: bool, end_asserted: bool) {
        if (!end_asserted && !from_operand) || (self.suspend_delay == 0 && !self.prefetch_suspended)
        {
            self.flush_pending = true;
            self.flush_delay = if end_asserted { 2 } else { 3 };
            self.flush_ip = self.registers[IP];
            self.flush_from_operand = from_operand;
            self.flush_from_alu = from_alu;
            if self.suspend_delay == 0 && !self.prefetch_suspended {
                self.suspend_prefetch();
            }
            return;
        }
        self.complete_prefetch_flush(self.registers[IP], from_operand, from_alu);
    }

    /// Empties the queue and restarts prefetching at `target`.
    fn complete_prefetch_flush(&mut self, target: u16, from_operand: bool, from_alu: bool) {
        self.execution_unit_suspended = false;
        let from_operand = from_operand
            || (self.cs_transfer_pending && self.clocks.wrapping_sub(self.cs_clock) < 3);
        self.cs_transfer_pending = false;
        self.prefetch_head = 0;
        self.prefetch_count = 0;
        self.pending_prefetch_bytes = 0;
        self.prefetch_publish_delay = 0;
        self.fetch_blocked = false;
        self.fetch_restart_pending = false;
        self.pfp = target;
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        self.prefetch_suspended = false;
        self.suspend_delay = 0;

        let late_pc = from_alu && self.clocks.wrapping_sub(self.pc_read_clock) < 3;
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

    /// Returns true when an interrupt is pending and not deferred.
    fn interrupt_pending(&self) -> bool {
        self.interrupt_delay == 0
            && (self.nmi_pending || (self.intr_line && (self.registers[FLAGS] & IF) != 0))
    }

    /// Decrements the loop counter and returns true when a string or loop instruction repeats.
    fn repeat_condition(&mut self, interrupt_pending: bool) -> bool {
        if !self.decrement_loop_counter() {
            return false;
        }

        if self.opcode == 0xE0 || self.opcode == 0xE1 {
            return ((self.registers[FLAGS] & ZF) != 0) == ((self.opcode & 1) != 0);
        }

        if interrupt_pending {
            return false;
        }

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
        host.tick();
        host.set_lock(self.locked || self.interrupt_lock);
        host.set_passive_or_halt(self.t_state == TState::TIdle || self.halted);
        let intr = host.interrupt_pending();
        self.intr_line = intr;
        if !self.single_instruction && !self.instruction_started && !host.hold_instruction_start() {
            if self.interrupt_delay == 0 {
                if self.nmi_pending {
                    self.nmi_pending = false;
                    self.begin_interrupt(NMI_ENTRY);
                } else if intr && (self.registers[FLAGS] & IF) != 0 {
                    self.begin_interrupt(INTR_ENTRY);
                } else if self.trap_pending {
                    self.begin_interrupt(TRAP_ENTRY);
                }
            }
            if self.halted && intr {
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
            self.pins.lock = self.locked || self.interrupt_lock;
            self.pins.bhe = self.bhe_pin;
        }
        self.tick_biu::<CAPTURE, H>(host);

        if self.opr_latch_pending && self.read_count != 0 {
            self.latch_opr_from_read();
        }

        if self.flush_pending {
            if self.flush_delay != 0 {
                self.flush_delay -= 1;
            }
            if self.flush_delay == 0
                && !(self.t_state != TState::TIdle && self.bus_prefetch)
                && !(self.request_pending && self.bus_idle_clocks == 1)
            {
                self.flush_pending = false;
                self.complete_prefetch_flush(
                    self.flush_ip,
                    self.flush_from_operand,
                    self.flush_from_alu,
                );
            }
        }

        if !self.instruction_done && !self.halted {
            let hold = host.hold_instruction_start();
            self.tick_eu::<CAPTURE>(hold);
        }

        if CAPTURE {
            self.pins.multiplexed = self.multiplexed;
            self.pins.qs0 = (self.queue_status & 1) != 0;
            self.pins.qs1 = (self.queue_status & 2) != 0;
            self.pins.queue_byte = self.queue_byte;
        }

        if !self.request_pending {
            self.request_write_accepted = false;
        }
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
    /// segment transfer defers interrupts through the next instruction for every segment.
    fn configure_operands(&mut self) {
        self.word_size = self.decode_info().word;
        if !self.instruction_native {
            self.configure_emulation_operands();
            return;
        }
        let info = self.decode_info();
        if info.is_group(InstructionGroup::SegmentTransfer) {
            self.defer_interrupt();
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
                self.registers[FLAGS] |= DF;
                return false;
            }
            3 => {
                self.registers[FLAGS] &= !DF;
                return false;
            }
            4 => {
                self.registers[FLAGS] |= IF;
                self.interrupt_delay = 2;
                return false;
            }
            5 => {
                self.registers[FLAGS] &= !IF;
                return false;
            }
            6 => {
                self.registers[FLAGS] |= CF;
                return false;
            }
            7 => {
                self.registers[FLAGS] &= !CF;
                return false;
            }
            8 | 9 | 12 | 13 => self.repeat_prefix = self.opcode,
            10 => {
                self.registers[FLAGS] ^= CF;
                return false;
            }
            11 => {
                self.halted = true;
                self.prefetch_suspended = true;
                self.retire_instruction();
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
        self.alu_operation = Alu::Add;
        self.alu_temporary = TA;
        self.alu_commit_flags_on_sigma = false;
    }

    /// Retires the current instruction.
    fn retire_instruction(&mut self) {
        if !self.interrupt_entry {
            self.instruction_count = self.instruction_count.wrapping_add(1);
            self.trap_pending = self.instruction_trap;
        }
        if self.interrupt_delay != 0 {
            self.interrupt_delay -= 1;
        }
        if self.single_instruction {
            self.instruction_done = true;
            return;
        }
        self.clear_instruction_state();
    }

    /// Starts the interrupt microcode at `entry`.
    fn begin_interrupt(&mut self, entry: u16) {
        self.clear_instruction_state();
        self.instruction_start_ip = self.registers[IP];
        self.instruction_start_cs = self.registers[CS];
        self.instruction_started = true;
        self.interrupt_entry = true;
        self.instruction_native = true;
        self.instruction_trap = false;
        self.trap_pending = false;
        self.instruction_done = false;
        self.halted = false;
        self.prefetch_suspended = true;
        self.word_size = true;
        self.micro_address = entry;
        self.loader = Loader::Execute;
    }

    /// Retires the instruction when no transfer or flush is pending.
    fn finish_instruction(&mut self) {
        if self.request_pending || self.flush_pending {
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
                if self.prefetch_count == 0 || self.queue_status != 0 {
                    self.execution_unit_suspended = self.prefetch_count == 0;
                    return;
                }

                if !self.instruction_started {
                    self.instruction_start_ip = self.registers[IP];
                    self.instruction_start_cs = self.registers[CS];
                    self.instruction_started = true;
                    self.instruction_native = self.native_mode();
                    self.instruction_trap =
                        self.instruction_native && (self.registers[FLAGS] & TF) != 0;
                    self.interrupt_entry = false;
                }
                self.opcode = self.read_queue(!self.extended_opcode);
                self.decode_index = Some(
                    u16::from(self.opcode)
                        + if self.extended_opcode { 256 } else { 0 }
                        + if self.instruction_native { 0 } else { 512 },
                );

                if self.decode_info().miscellaneous {
                    if !self.miscellaneous() {
                        self.loader = Loader::Finish;
                    } else {
                        self.loader = Loader::PrefixDelay;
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

                self.modrm = self.read_queue(false);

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
                            self.ea_delay = self.model.ea_delay_without_displacement();
                            self.loader = Loader::EaDelay;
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
                    return;
                }

                let byte = u32::from(self.read_queue(false));
                self.displacement |= (byte << (8 * u32::from(self.displacement_read))) as u16;
                self.displacement_read += 1;

                if self.displacement_read == self.displacement_bytes {
                    if self.displacement_bytes == 1 {
                        self.displacement = Self::extend_byte(self.displacement);
                    }

                    self.ea_delay = self.model.ea_delay_after_displacement(
                        self.displacement_bytes,
                        self.displacement_stalled,
                        self.transfers_memory_operand(),
                    );
                    if !self.decode_info().read_ea && !self.decode_info().write_ea {
                        self.ea_delay -= 2;
                    }
                    if self.ea_delay != 0 {
                        self.loader = Loader::EaDelay;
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
                self.finish_instruction();
                return;
            }
            Loader::NextOpcode => {
                if self.prefetch_count == 0 || self.queue_status != 0 {
                    self.execution_unit_suspended = self.prefetch_count == 0;
                    return;
                }
                self.read_queue(true);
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

        self.micro_steps = self.micro_steps.wrapping_add(1);
        self.micro_address = self.next_micro_address & 0x7FFF;

        if !retiring && self.end_requested {
            self.operand_busy_at_e = self.request_pending || self.request_write_accepted;
        }

        if retiring {
            let overlap_decode = !self.operand_busy_at_e
                && !self.request_pending
                && !self.request_write_accepted
                && self.queue_status == 0
                && self.next_queue_status == 0;

            self.loader = Loader::Finish;
            if !self.request_write_accepted {
                self.finish_instruction();
            }
            let interrupt_boundary = !self.single_instruction
                && self.interrupt_delay == 0
                && (self.nmi_pending
                    || self.trap_pending
                    || (self.intr_line && (self.registers[FLAGS] & IF) != 0));

            if overlap_decode && !interrupt_boundary {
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

        self.begin_request(request);

        self.request_delay = delay;
        self.request_reserve_delay = if self.request_delay != 0 {
            self.request_delay - 1
        } else {
            0
        };
    }

    /// Makes `request` the active BIU request.
    fn begin_request(&mut self, request: BiuRequest) {
        self.active_request = request;
        self.request_delay = 0;
        self.request_reserve_delay = 0;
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

    /// Returns true when the decoded instruction reads, writes or stores its ModR/M memory
    /// operand.
    fn transfers_memory_operand(&self) -> bool {
        let info = self.decode_info();
        info.read_ea
            || info.write_ea
            || self
                .decode_index
                .is_some_and(|index| NATIVE_STORE_DECODE_INDEXES.contains(&index))
    }

    /// Returns true when the EA setup reserves the bus for the initial operand transfer.
    fn ea_reserves_bus(&self) -> bool {
        if self.loader != Loader::EaDelay || self.ea_delay > 2 {
            return false;
        }
        if !self.decode_info().read_ea && !self.decode_info().write_ea {
            return false;
        }

        self.model
            .ea_setup_reserves_bus(self.displacement_bytes, self.displacement_stalled)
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
        let fetch_reserved = if self.t_state as u8 >= TState::T3 as u8 && self.bus_prefetch {
            usize::from(self.bus_bytes)
        } else {
            0
        };
        if fetch_ready
            && self.prefetch_count
                + usize::from(self.pending_prefetch_bytes)
                + fetch_reserved
                + self.model.prefetch_free_bytes()
                > self.queue_capacity()
        {
            self.fetch_blocked = true;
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
                if self.bus_idle_clocks < 2 {
                    self.bus_idle_clocks += 1;
                }
                return;
            }
            self.bhe_pin = self.model == NecVx0Model::V30
                && self.bus_bytes == 1
                && (self.bus_address & 1) == 0;
        }
        self.bus_idle_clocks = 0;

        match self.t_state {
            TState::T1 => {
                if CAPTURE {
                    let ready = host.ready();
                    self.capture_bus(ready);
                }
                host.start_access(self.bus_address, self.bus_status(), self.bus_bytes);
                self.multiplexed = self.bus_address;
                self.t_state = TState::T2;
            }
            TState::T2 => {
                if CAPTURE {
                    let ready = host.ready();
                    self.capture_bus(ready);
                }
                if self.bus_inta {
                    self.interrupt_lock = !self.interrupt_lock;
                    host.set_lock(self.locked || self.interrupt_lock);
                    if CAPTURE {
                        self.pins.lock = self.locked || self.interrupt_lock;
                    }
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
                }
                if !ready {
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
                    self.request_write_accepted =
                        self.request_bytes_completed + self.bus_bytes == self.active_request.bytes;
                    self.execution_unit_suspended = false;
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

    /// Starts the pending EU transfer or a prefetch when the bus is idle.
    fn start_bus_cycle(&mut self, fetch_ready: bool, request_delay: u32) {
        let request_ready = request_delay == 0;
        let request_reserved = self.request_pending
            && (request_delay <= self.request_reserve_delay
                || (self.active_request.write
                    && self.bus_write
                    && !self.bus_prefetch
                    && self.prefetch_count + usize::from(self.pending_prefetch_bytes)
                        >= self.queue_capacity() - 1));

        if self.request_pending && request_ready && self.bus_idle_clocks != 1 {
            self.bus_prefetch = false;
            self.bus_write = self.active_request.write;
            self.bus_io = self.active_request.io;
            self.bus_address = self.active_request.base.wrapping_add(u32::from(
                self.active_request
                    .offset
                    .wrapping_add(u16::from(self.request_bytes_completed)),
            )) & if self.bus_io { 0xFFFF } else { 0xFFFFF };
            self.bus_bytes = if self.model == NecVx0Model::V30
                && (self.bus_address & 1) == 0
                && i32::from(self.active_request.bytes) - i32::from(self.request_bytes_completed)
                    >= 2
            {
                2
            } else {
                1
            };
            self.bus_segment = self.active_request.segment;

            self.bus_inta = self.active_request.inta;
            self.t_state = TState::T1;
        } else if fetch_ready
            && !self.prefetch_suspended
            && !request_reserved
            && self.prefetch_room()
            && !self.ea_reserves_bus()
        {
            self.bus_prefetch = true;
            self.bus_write = false;
            self.bus_io = false;
            self.bus_inta = false;
            self.bus_address =
                ((u32::from(self.registers[CS]) << 4) + u32::from(self.pfp)) & 0xFFFFF;
            self.bus_bytes = if self.model == NecVx0Model::V30
                && (self.pfp & 1) == 0
                && self.prefetch_count + usize::from(self.pending_prefetch_bytes) + 2
                    <= self.queue_capacity()
            {
                2
            } else {
                1
            };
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
        self.pins.io = if self.bus_io || self.bus_inta {
            strobe
        } else {
            0
        };
    }

    /// Completes the bus cycle in T4: publishes fetched bytes or collects the transfer data.
    fn complete_bus_cycle(&mut self) {
        self.execution_unit_suspended = false;
        if self.bus_prefetch {
            if self.bus_generation == self.fetch_generation {
                self.pending_prefetch_data = self.bus_value;
                self.pending_prefetch_bytes = self.bus_bytes;
                self.prefetch_publish_delay = 2;
                self.pfp = self.pfp.wrapping_add(u16::from(self.bus_bytes));
                if self.fetch_restart_pending {
                    self.fetch_restart_pending = false;
                    self.prefetch_start_delay = 3;
                }
            }
        } else {
            if !self.bus_write {
                self.request_read_data |= (u32::from(self.bus_value)
                    << (u32::from(self.request_bytes_completed) * 8))
                    as u16;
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
                    self.begin_request(self.queued_request);
                    self.request_delay = self.queued_request_delay;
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
    fn drive_data_pins(&mut self, value: u16) -> u16 {
        let shift = if self.model == NecVx0Model::V30 && (self.bus_address & 1) != 0 {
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

        self.multiplexed = (self.multiplexed & !mask) | u32::from(driven);
        driven
    }
}

#[cfg(test)]
mod tests {
    use common::Cpu as _;

    use super::{
        test_support::{
            HANDLER_SEGMENT, IRQ_VECTOR, MODELS, STACK_POINTER, STACK_SEGMENT, opcode_in_progress,
            run_to_halt, run_until, setup, word_at,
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
        }
        assert_eq!(NecVx0::new(NecVx0Model::V20).queue_capacity(), 4);
        assert_eq!(NecVx0::new(NecVx0Model::V30).queue_capacity(), 6);
    }

    #[test]
    fn byte_registers_map_to_the_word_halves() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.set_register(Register::Bx, 0x1234);
        assert_eq!(cpu.read_byte_reg(3), 0x34);
        assert_eq!(cpu.read_byte_reg(7), 0x12);
        cpu.write_byte_reg(7, 0x1AB);
        cpu.write_byte_reg(1, 0xCD);
        assert_eq!(cpu.register(Register::Bx), 0xAB34);
        assert_eq!(cpu.register(Register::Cx), 0x00CD);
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
    fn only_a_native_popf_that_sets_if_defers_the_interrupt() {
        let mut cpu = NecVx0::new(NecVx0Model::V20);
        cpu.opcode = POPF_OPCODE;
        cpu.write_flags(0);
        assert_eq!(cpu.interrupt_delay, 0, "POPF with IF clear");
        cpu.write_flags(IF);
        assert_eq!(cpu.interrupt_delay, 2, "POPF with IF set");

        cpu.interrupt_delay = 0;
        cpu.extended_opcode = true;
        cpu.write_flags(IF);
        assert_eq!(cpu.interrupt_delay, 0, "extended opcode");

        cpu.extended_opcode = false;
        cpu.instruction_native = false;
        cpu.write_flags(IF);
        assert_eq!(cpu.interrupt_delay, 0, "8080 opcode");

        cpu.instruction_native = true;
        cpu.opcode = 0x9E;
        cpu.write_flags(IF);
        assert_eq!(cpu.interrupt_delay, 0, "SAHF");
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
}
