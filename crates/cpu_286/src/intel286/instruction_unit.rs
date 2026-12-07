//! Instruction unit: the byte serial decoder of the control PLA, the two passes of the entry
//! point PLA and the instruction queue.

use alloc::vec::Vec;

use save_state::{StateDecode, StateDecodeError, StateDecoder, StateEncode};

use super::{
    microcode_generated::{DECODE_PLA_TABLE, ENTRY_PLA_TABLE},
    prefetcher::Prefetcher,
    register_file::SegmentRegister,
};
use crate::UnimplementedPath;

/// Capacity of the instruction queue.
pub(super) const INSTRUCTION_QUEUE_CAPACITY: usize = 3;

/// Clocks from the last decode step of an instruction to its write into the instruction queue.
///
/// The value is fitted to the traces. The split of these clocks into the stages of the entry
/// point PLA and the queue write is open.
const DECODE_TO_QUEUE_CLOCKS: u64 = 3;

/// Clocks from the entry address of an instruction to its first microword. The CROM is dynamic
/// and delays its output by one clock.
const CROM_DELAY_CLOCKS: u64 = 1;

/// Clocks from the last decode step of an instruction to its first microword.
pub const IU_TO_EU_CLOCKS: u64 = DECODE_TO_QUEUE_CLOCKS + CROM_DELAY_CLOCKS;

/// Output bit of the control PLA: the opcode and ModR/M decode is complete.
const OUTPUT_DONE: u16 = 1 << 0;
/// Output bit of the control PLA: the opcode has a width bit.
const OUTPUT_WIDTH_CLASS: u16 = 1 << 1;
/// Output bit of the control PLA: the opcode holds a register number.
const OUTPUT_REGISTER: u16 = 1 << 2;
/// Output bit of the control PLA: the opcode names a segment register in bits 4 and 3.
const OUTPUT_SEGMENT: u16 = 1 << 3;
/// Output bit of the control PLA: ALU or register operation class.
const OUTPUT_ALU: u16 = 1 << 4;
/// Output bit of the control PLA: control transfer or special sequencing class.
const OUTPUT_SEQUENCING: u16 = 1 << 5;

/// State of the opcode byte.
const STATE_OPCODE: u8 = 0x00;
/// State of the opcode byte after a prefix or the 0F escape.
const STATE_OPCODE_AFTER_PREFIX: u8 = 0x01;
/// State of the ModR/M byte of the opcodes with a register and a register or memory operand.
const STATE_MODRM: u8 = 0x10;
/// Highest decode state number.
const STATE_LIMIT: u8 = 0x1F;

/// Opcode bits that select the direction of a ModR/M opcode.
const DIRECTION_MASK: u8 = 0x06;
/// Value of the direction bits when the register field names the destination.
const DIRECTION_TO_REGISTER: u8 = 0x02;

/// Length limit of an instruction in bytes, prefixes included. The decode step of the next byte
/// ends the instruction with the protection trap marker.
const MAXIMUM_INSTRUCTION_LENGTH: u16 = 10;

/// Selector of the protection trap marker in the ModR/M pass of the entry point PLA: all six
/// bits set, a selector that no opcode produces.
const PROTECTION_TRAP_SELECTOR: u16 = 0x3F;

/// Clocks that the protection trap marker takes to the instruction queue beyond
/// `DECODE_TO_QUEUE_CLOCKS`. The value is fitted to the traces of the instructions longer than 10
/// bytes.
const PROTECTION_TRAP_EXTRA_CLOCKS: u64 = 1;

/// Bit position of the mode field in a ModR/M byte.
const MODRM_MODE_SHIFT: u8 = 6;
/// Bit position of the reg field in a ModR/M byte.
const MODRM_REGISTER_SHIFT: u8 = 3;
/// Mask of a three-bit field of a ModR/M byte.
const MODRM_FIELD_MASK: u8 = 7;
/// Bit position of the operation field in an opcode byte.
const OPCODE_OPERATION_SHIFT: u8 = 3;
/// Mode of a ModR/M byte with a register operand.
pub(super) const MODE_REGISTER: u8 = 3;
/// Mode of a ModR/M byte with a memory operand and no displacement.
pub(super) const MODE_NO_DISPLACEMENT: u8 = 0;
/// Value of the r/m field that selects a direct address in the mode without a displacement.
pub(super) const REGISTER_MEMORY_DIRECT: u8 = 6;

/// Returns the mode field of a ModR/M byte.
pub(super) fn modrm_mode(modrm: u8) -> u8 {
    modrm >> MODRM_MODE_SHIFT
}

/// Returns the reg field of a ModR/M byte.
pub(super) fn modrm_register(modrm: u8) -> u8 {
    (modrm >> MODRM_REGISTER_SHIFT) & MODRM_FIELD_MASK
}

/// Returns the r/m field of a ModR/M byte.
pub(super) fn modrm_register_memory(modrm: u8) -> u8 {
    modrm & MODRM_FIELD_MASK
}

/// Escape byte of the extended opcodes.
const ESCAPE_BYTE: u8 = 0x0F;
/// LOCK prefix.
const LOCK_PREFIX: u8 = 0xF0;
/// Undocumented prefix byte that the control PLA decodes like LOCK. Its latch is assumed to be
/// the lock latch.
const LOCK_PREFIX_ALIAS: u8 = 0xF1;
/// REPNE prefix.
const REPEAT_NOT_EQUAL_PREFIX: u8 = 0xF2;
/// REPE prefix.
const REPEAT_EQUAL_PREFIX: u8 = 0xF3;

/// Opcodes that need CPL at most IOPL in protected mode: IN, OUT, INS, OUTS, CLI and STI,
/// [HAR] p.29 Table 16.
const IO_PRIVILEGE_OPCODES: [u8; 14] = [
    0xE4, 0xE5, 0xEC, 0xED, 0xE6, 0xE7, 0xEE, 0xEF, 0x6C, 0x6D, 0x6E, 0x6F, 0xFA, 0xFB,
];

/// True for every opcode of `IO_PRIVILEGE_OPCODES`, indexed by the opcode byte.
const IO_PRIVILEGE_TABLE: [bool; 256] = {
    let mut table = [false; 256];
    let mut index = 0;
    while index < IO_PRIVILEGE_OPCODES.len() {
        table[IO_PRIVILEGE_OPCODES[index] as usize] = true;
        index += 1;
    }
    table
};

/// Processor state that the decode of an instruction depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DecodeMode {
    /// True in protected mode.
    pub protected_mode: bool,
}

/// Decode mode of real mode.
#[cfg(test)]
const REAL_MODE: DecodeMode = DecodeMode {
    protected_mode: false,
};

/// Bit position of the escape latch in the index of `DECODE_PLA_TABLE`.
const DECODE_TABLE_ESCAPE_SHIFT: u32 = 13;
/// Bit position of the state code F in the index of `DECODE_PLA_TABLE`.
const DECODE_TABLE_STATE_SHIFT: u32 = 8;

/// One term of a PLA: the inputs match when `inputs & mask == value`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlaTerm {
    /// Inputs the term tests.
    pub mask: u16,
    /// Required values of the tested inputs.
    pub value: u16,
    /// Outputs the term drives.
    pub output: u16,
}

/// Returns the output of the control PLA for the escape latch, the state code F and the byte.
/// The state code is a five-bit value.
fn decode_pla_output(escape: bool, state: u8, byte: u8) -> u16 {
    let index = (usize::from(escape) << DECODE_TABLE_ESCAPE_SHIFT)
        | (usize::from(state & STATE_LIMIT) << DECODE_TABLE_STATE_SHIFT)
        | usize::from(byte);
    DECODE_PLA_TABLE[index]
}

/// Returns the output of the entry point PLA for its 12-bit input.
fn entry_pla_output(inputs: u16) -> u16 {
    ENTRY_PLA_TABLE[usize::from(inputs)]
}

/// Register operand of a decoded instruction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Operand {
    /// Register number 0 to 7 with the operand width.
    Register {
        /// Register number in the encoding of the instruction.
        number: u8,
        /// True for a 16-bit operand.
        word: bool,
    },
    /// Operand of an instruction class outside the implemented decode rules. Reading it stops
    /// the core.
    #[default]
    Unresolved,
}

/// Save state tag of `Operand::Register`.
const REGISTER_OPERAND_TAG: u32 = 0;
/// Save state tag of `Operand::Unresolved`.
const UNRESOLVED_OPERAND_TAG: u32 = 1;

impl StateEncode for Operand {
    /// Writes the tag of the variant and the register number and width.
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Register { number, word } => {
                REGISTER_OPERAND_TAG.encode_state(output);
                number.encode_state(output);
                word.encode_state(output);
            }
            Self::Unresolved => UNRESOLVED_OPERAND_TAG.encode_state(output),
        }
    }
}

impl StateDecode for Operand {
    /// Reads the tag of the variant and the register number and width.
    fn decode_state(decoder: &mut StateDecoder<'_>) -> Result<Self, StateDecodeError> {
        match u32::decode_state(decoder)? {
            REGISTER_OPERAND_TAG => Ok(Self::Register {
                number: u8::decode_state(decoder)?,
                word: bool::decode_state(decoder)?,
            }),
            UNRESOLVED_OPERAND_TAG => Ok(Self::Unresolved),
            _ => Err(StateDecodeError::InvalidTag),
        }
    }
}

save_state::runtime_state_enum! {
    /// Repeat prefix of an instruction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum RepeatPrefix {
        /// REPNE (F2).
        NotEqual = 0,
        /// REPE (F3).
        Equal = 1,
    }
}

save_state::runtime_state! {
    /// Instruction in the instruction queue.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) struct DecodedInstruction {
        /// Microcode entry address.
        pub entry: u16,
        /// Code segment offset of the first byte, prefixes included.
        pub offset: u16,
        /// Length in bytes, prefixes included.
        pub length: u16,
        /// Opcode byte.
        pub opcode: u8,
        /// ModR/M byte.
        pub modrm: Option<u8>,
        /// True for an opcode after the 0F escape.
        pub escape: bool,
        /// Segment override prefix byte.
        pub segment_prefix: Option<u8>,
        /// True with a LOCK prefix.
        pub lock: bool,
        /// Repeat prefix.
        pub repeat: Option<RepeatPrefix>,
        /// Displacement field: the displacement, the target offset or the frame size.
        pub displacement_field: u16,
        /// Data field: the immediate operand. The ModR/M byte loads the opcode byte into its low
        /// half and the ModR/M byte into its high half, and an immediate overwrites both. The
        /// layout is fitted to the ESC write of the data field to port 00F8.
        pub immediate: u16,
        /// True for a 16-bit operand.
        pub word: bool,
        /// Operation field of the ALU: opcode bits 5 to 3, or the reg field of a ModR/M byte that
        /// extends the opcode.
        pub operation: u8,
        /// Register field of the opcode: opcode bits 2 to 0.
        pub opcode_register: u8,
        /// Segment register that the instruction names (SEG_OP).
        pub segment_operand: SegmentRegister,
        /// First register operand.
        pub operand0: Operand,
        /// Second register operand.
        pub operand1: Operand,
        /// Clock of the write into the instruction queue.
        pub queued_at: u64,
        /// True when a decode step of the instruction drove the sequencing output.
        pub sequencing: bool,
        /// True when the instruction needs CPL at most IOPL in protected mode.
        pub io_privileged: bool,
    }
}

/// Instruction under decode at the start of an opcode: the default value of every field.
const CLEARED_INSTRUCTION: DecodedInstruction = DecodedInstruction {
    entry: 0,
    offset: 0,
    length: 0,
    opcode: 0,
    modrm: None,
    escape: false,
    segment_prefix: None,
    lock: false,
    repeat: None,
    displacement_field: 0,
    immediate: 0,
    word: false,
    operation: 0,
    opcode_register: 0,
    segment_operand: SegmentRegister::Es,
    operand0: Operand::Unresolved,
    operand1: Operand::Unresolved,
    queued_at: 0,
    sequencing: false,
    io_privileged: false,
};

impl DecodedInstruction {
    /// Returns true when the operation field, the register field and the register numbers of
    /// the operands fit their three bits.
    pub fn is_valid(&self) -> bool {
        let register_fits = |operand: Operand| match operand {
            Operand::Register { number, .. } => number <= MODRM_FIELD_MASK,
            Operand::Unresolved => true,
        };
        self.operation <= MODRM_FIELD_MASK
            && self.opcode_register <= MODRM_FIELD_MASK
            && register_fits(self.operand0)
            && register_fits(self.operand1)
    }
}

save_state::runtime_state! {
    /// Decoder state and the instruction queue.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct InstructionUnit {
        /// State code F of the control PLA.
        state: u8,
        /// True when a step of the instruction under decode drove the sequencing output.
        sequencing: bool,
        /// Instruction under decode.
        partial: DecodedInstruction,
        /// Selector of the ModR/M pass from the opcode pass of the entry point PLA.
        selector: u16,
        /// True when the register field of the ModR/M byte names the first operand.
        register_first: bool,
        /// True from the start of an instruction of the sequencing class until the next flush or
        /// the prefetch resume of a not taken exit.
        executing_sequencing: bool,
        /// Code segment offset of the next byte to decode.
        decode_offset: u16,
        /// Decoded instructions, `length` of them starting at `head`.
        queue: [DecodedInstruction; INSTRUCTION_QUEUE_CAPACITY],
        /// Index of the oldest decoded instruction.
        head: usize,
        /// Number of decoded instructions.
        length: usize,
    }
}

impl InstructionUnit {
    /// Discards all decoded and partly decoded instructions and starts decoding at `offset`.
    pub fn flush(&mut self, offset: u16) {
        self.state = STATE_OPCODE;
        self.sequencing = false;
        self.partial = DecodedInstruction::default();
        self.selector = 0;
        self.register_first = false;
        self.executing_sequencing = false;
        self.decode_offset = offset;
        self.head = 0;
        self.length = 0;
    }

    /// Returns true when the queue indices fit the queue capacity, the decode state is a state
    /// number and the instruction under decode and the queued instructions are valid.
    pub fn is_valid(&self) -> bool {
        self.head < INSTRUCTION_QUEUE_CAPACITY
            && self.length <= INSTRUCTION_QUEUE_CAPACITY
            && self.state <= STATE_LIMIT
            && self.partial.is_valid()
            && (0..self.length).all(|position| {
                self.queue[(self.head + position) % INSTRUCTION_QUEUE_CAPACITY].is_valid()
            })
    }

    /// Returns the offset of the next instruction that the execution unit takes.
    pub fn next_instruction_offset(&self) -> u16 {
        if self.length > 0 {
            self.queue[self.head].offset
        } else if self.state != STATE_OPCODE {
            self.partial.offset
        } else {
            self.decode_offset
        }
    }

    /// Returns true when the prefetch halt blocks the prefetch request of a clock. The halt
    /// holds from the queue write of an instruction of the sequencing class while it waits in
    /// the instruction queue and while it executes, until a flush or a prefetch resume.
    pub fn blocks_prefetch(&self, clock_count: u64) -> bool {
        self.executing_sequencing
            || (self.head..self.head + self.length).any(|index| {
                let instruction = &self.queue[if index < INSTRUCTION_QUEUE_CAPACITY {
                    index
                } else {
                    index - INSTRUCTION_QUEUE_CAPACITY
                }];
                instruction.sequencing && instruction.queued_at <= clock_count
            })
    }

    /// Releases the prefetch halt of the executing instruction (BC {01}). An instruction of the
    /// sequencing class in the instruction queue keeps the halt. The release is fitted to the
    /// place of BC {01} in the not taken exits 202 and 20D.
    pub fn resume_prefetch(&mut self) {
        self.executing_sequencing = false;
    }

    /// Removes the oldest decoded instruction into `target` when the CROM delay after its queue
    /// write has passed and returns true, else leaves `target` unchanged and returns false.
    /// Without `io_privilege` an instruction that needs CPL at most IOPL becomes the protection
    /// trap marker. The CPL and IOPL of the clock of the take decide, since the outer RETF and
    /// IRET fetch the new code before word 59A loads CPL. The marker takes the extra clock of
    /// the length fault marker and halts prefetching from the take (assumed).
    pub fn take_ready(
        &mut self,
        clock_count: u64,
        io_privilege: bool,
        target: &mut DecodedInstruction,
    ) -> bool {
        if self.length == 0 {
            return false;
        }
        let oldest = &self.queue[self.head];
        let trapped = oldest.io_privileged && !io_privilege;
        let extra_clocks = if trapped {
            PROTECTION_TRAP_EXTRA_CLOCKS
        } else {
            0
        };
        if clock_count
            < oldest
                .queued_at
                .saturating_add(CROM_DELAY_CLOCKS + extra_clocks)
        {
            return false;
        }
        *target = *oldest;
        if trapped {
            target.entry = protection_trap_entry();
            target.word = true;
            target.sequencing = true;
        }
        self.head = (self.head + 1) % INSTRUCTION_QUEUE_CAPACITY;
        self.length -= 1;
        self.executing_sequencing |= target.sequencing;
        true
    }

    /// Runs one decode step on the oldest code queue byte. Returns an error for a path without
    /// an implementation.
    ///
    /// An instruction of the sequencing class (control transfers and HLT) halts prefetching from
    /// its queue write. Decoding continues behind it.
    #[inline(always)]
    pub fn step(
        &mut self,
        prefetcher: &mut Prefetcher,
        clock_count: u64,
        mode: DecodeMode,
    ) -> Result<(), UnimplementedPath> {
        if self.length == INSTRUCTION_QUEUE_CAPACITY {
            return Ok(());
        }
        let state = self.state;
        let consumes_byte = !matches!(state, 0x18..=0x1B | 0x1F);
        if state == STATE_OPCODE {
            self.partial = CLEARED_INSTRUCTION;
            self.partial.offset = self.decode_offset;
            self.sequencing = false;
        }
        let byte = if consumes_byte {
            let Some(byte) = prefetcher.peek() else {
                if prefetcher.take_limit_marker() {
                    self.queue_protection_trap(clock_count);
                }
                return Ok(());
            };
            byte
        } else {
            0
        };
        let output = decode_pla_output(self.partial.escape, state, byte);
        let next = next_state(output);
        self.sequencing |= output & OUTPUT_SEQUENCING != 0;
        if consumes_byte {
            prefetcher.remove_oldest();
            self.decode_offset = self.decode_offset.wrapping_add(1);
            if self.decode_offset.wrapping_sub(self.partial.offset) > MAXIMUM_INSTRUCTION_LENGTH {
                self.queue_protection_trap(clock_count);
                return Ok(());
            }
        }

        match state {
            STATE_OPCODE | STATE_OPCODE_AFTER_PREFIX => {
                if next == STATE_OPCODE_AFTER_PREFIX {
                    self.latch_prefix(byte)?;
                } else {
                    self.decode_opcode(byte, output, next, mode.protected_mode);
                }
            }
            0x02 | 0x03 | 0x10..=0x13 | 0x1C | 0x1D => self.decode_modrm(byte, state),
            0x04..=0x07 => self.partial.displacement_field = u16::from(byte),
            0x08..=0x0B => {
                self.partial.displacement_field =
                    (self.partial.displacement_field & 0x00FF) | (u16::from(byte) << 8);
            }
            0x0C..=0x0F => self.partial.displacement_field = u16::from(byte),
            0x18..=0x1B => {
                self.partial.displacement_field = sign_extend(self.partial.displacement_field);
            }
            0x15..=0x17 => self.partial.immediate = u16::from(byte),
            0x1E => {
                self.partial.immediate = (self.partial.immediate & 0x00FF) | (u16::from(byte) << 8);
            }
            0x1F => {
                self.partial.immediate = sign_extend(self.partial.immediate);
            }
            _ => return Err(UnimplementedPath::InstructionUnitState),
        }

        self.state = next;
        if next == STATE_OPCODE {
            self.partial.io_privileged = self.needs_io_privilege();
            self.queue_partial(clock_count);
        }
        Ok(())
    }

    /// Returns true when the decoded instruction needs CPL at most IOPL (IN, OUT, INS, OUTS, CLI,
    /// STI and every instruction with the LOCK prefix), [HAR] p.29, [PRM] p.8-68, [P484] col. 21.
    fn needs_io_privilege(&self) -> bool {
        self.partial.lock
            || (!self.partial.escape && IO_PRIVILEGE_TABLE[usize::from(self.partial.opcode)])
    }

    /// Ends the instruction under decode with the protection trap marker in clock
    /// `clock_count`. The marker runs with word width and halts prefetching from its queue
    /// write.
    fn queue_protection_trap(&mut self, clock_count: u64) {
        self.partial.entry = protection_trap_entry();
        self.partial.word = true;
        self.sequencing = true;
        self.queue_partial(clock_count.saturating_add(PROTECTION_TRAP_EXTRA_CLOCKS));
        self.state = STATE_OPCODE;
    }

    /// Writes the instruction under decode into the instruction queue after its last decode
    /// step in clock `clock_count`.
    fn queue_partial(&mut self, clock_count: u64) {
        self.partial.length = self.decode_offset.wrapping_sub(self.partial.offset);
        self.partial.queued_at = clock_count.saturating_add(DECODE_TO_QUEUE_CLOCKS);
        self.partial.sequencing = self.sequencing;
        let index = (self.head + self.length) % INSTRUCTION_QUEUE_CAPACITY;
        self.queue[index] = self.partial;
        self.length += 1;
    }

    /// Latches a prefix or the escape byte.
    fn latch_prefix(&mut self, byte: u8) -> Result<(), UnimplementedPath> {
        match byte {
            ESCAPE_BYTE => self.partial.escape = true,
            0x26 | 0x2E | 0x36 | 0x3E => self.partial.segment_prefix = Some(byte),
            LOCK_PREFIX | LOCK_PREFIX_ALIAS => self.partial.lock = true,
            REPEAT_NOT_EQUAL_PREFIX => self.partial.repeat = Some(RepeatPrefix::NotEqual),
            REPEAT_EQUAL_PREFIX => self.partial.repeat = Some(RepeatPrefix::Equal),
            _ => return Err(UnimplementedPath::PrefixByte),
        }
        Ok(())
    }

    /// Decodes the opcode byte: the opcode pass of the entry point PLA, the width and the
    /// operands.
    ///
    /// The operand rules are assumed. An opcode without a ModR/M byte gets AL or AX as the
    /// second operand. An opcode of the register class (control PLA output O2) gets the
    /// register in its low three bits as the first operand. An opcode of the segment class
    /// (output O3) names the segment register in bits 4 and 3. With the width class (output O1)
    /// the width is bit 3 for the register class and bit 0 for all others. Without it the width
    /// is a byte for the ALU class (output O4) with DONE (output O0) outside the register class
    /// and without a short displacement, else a word. The short displacement of Jcc becomes a
    /// word with its sign extension, and the add of the target to IP runs at word width.
    fn decode_opcode(&mut self, opcode: u8, output: u16, next: u8, protected_mode: bool) {
        self.partial.opcode = opcode;
        self.partial.operation = (opcode >> OPCODE_OPERATION_SHIFT) & MODRM_FIELD_MASK;
        self.partial.opcode_register = opcode & MODRM_FIELD_MASK;
        let inputs = (u16::from(self.partial.escape) << 10)
            | (u16::from(self.partial.repeat.is_none()) << 9)
            | (u16::from(protected_mode) << 8)
            | u16::from(opcode);
        let entry_output = entry_pla_output(inputs);
        if is_modrm_state(next) {
            self.selector = entry_output & 0x3F;
        } else {
            self.partial.entry = entry_output;
        }
        let byte_class = output & (OUTPUT_DONE | OUTPUT_ALU | OUTPUT_REGISTER)
            == OUTPUT_DONE | OUTPUT_ALU
            && !is_short_displacement_state(next);
        let word = if output & OUTPUT_WIDTH_CLASS == 0 {
            !byte_class
        } else if output & OUTPUT_REGISTER != 0 {
            opcode & 0x08 != 0
        } else {
            opcode & 0x01 != 0
        };
        self.partial.word = word;
        if output & OUTPUT_SEGMENT != 0 {
            self.partial.segment_operand = SegmentRegister::from_number(opcode >> 3);
        }
        if is_modrm_state(next) {
            self.register_first = next == STATE_MODRM
                && output & OUTPUT_WIDTH_CLASS != 0
                && opcode & DIRECTION_MASK == DIRECTION_TO_REGISTER;
            return;
        }
        self.partial.operand1 = Operand::Register { number: 0, word };
        if output & OUTPUT_REGISTER != 0 {
            self.partial.operand0 = Operand::Register {
                number: self.partial.opcode_register,
                word,
            };
        }
    }

    /// Decodes the ModR/M byte of the ModR/M state `state`: the ModR/M pass of the entry point
    /// PLA, the operands and the operation field.
    ///
    /// The operand rules are assumed. The first operand is the register of the r/m field and
    /// the second operand the register of the reg field. In the ModR/M state 10 an opcode with
    /// bit 2 clear and bit 1 set swaps the two when it has the width class (output O1). The reg
    /// field names the segment register. In every ModR/M state except 10 the reg field extends
    /// the opcode and becomes the operation field.
    fn decode_modrm(&mut self, modrm: u8, state: u8) {
        self.partial.modrm = Some(modrm);
        self.partial.immediate = u16::from(self.partial.opcode) | (u16::from(modrm) << 8);
        if state != STATE_MODRM {
            self.partial.operation = modrm_register(modrm);
        }
        let word = self.partial.word;
        let register_operand = Operand::Register {
            number: modrm_register(modrm),
            word,
        };
        let register_memory_operand = Operand::Register {
            number: modrm_register_memory(modrm),
            word,
        };
        if self.register_first {
            self.partial.operand0 = register_operand;
            self.partial.operand1 = register_memory_operand;
        } else {
            self.partial.operand0 = register_memory_operand;
            self.partial.operand1 = register_operand;
        }
        self.partial.segment_operand = SegmentRegister::from_number(modrm_register(modrm));
        let inputs = modrm_pass_inputs(
            self.selector,
            self.partial.escape,
            modrm_mode(modrm) != MODE_REGISTER,
            modrm_register(modrm),
        );
        self.partial.entry = entry_pla_output(inputs);
    }
}

/// Returns the inputs of the ModR/M pass of the entry point PLA for the selector of the opcode
/// pass, the escape latch, a memory operand and the reg field.
fn modrm_pass_inputs(selector: u16, escape: bool, memory: bool, register: u8) -> u16 {
    (1 << 11)
        | (u16::from(escape) << 10)
        | ((!selector & 1) << 9)
        | (u16::from(memory) << 8)
        | (((selector >> 5) & 1) << 7)
        | (((selector >> 4) & 1) << 6)
        | (u16::from(register) << 3)
        | (((selector >> 3) & 1) << 2)
        | (((selector >> 2) & 1) << 1)
        | ((selector >> 1) & 1)
}

/// Returns the entry address of the protection trap marker: the ModR/M pass of the entry point
/// PLA with the selector `PROTECTION_TRAP_SELECTOR`.
fn protection_trap_entry() -> u16 {
    entry_pla_output(modrm_pass_inputs(PROTECTION_TRAP_SELECTOR, false, false, 0))
}

/// Returns true for the states that read a short displacement, which the sign extension states
/// 18 to 1B extend to a word.
fn is_short_displacement_state(state: u8) -> bool {
    matches!(state, 0x0C..=0x0F)
}

/// Returns true for the states that decode a ModR/M byte.
fn is_modrm_state(state: u8) -> bool {
    matches!(state, 0x02 | 0x03 | 0x10..=0x13 | 0x1C | 0x1D)
}

/// Bit position of the output O6 of the control PLA.
const NEXT_STATE_SHIFT: u32 = 6;
/// Mask of the five outputs O6..O10 after the shift.
const NEXT_STATE_MASK: u16 = 0x1F;

/// State codes F of the outputs O6..O10 in their bit order: the five bits reversed.
const NEXT_STATE_TABLE: [u8; 32] = {
    let mut table = [0; 32];
    let mut outputs = 0;
    while outputs < 32 {
        let mut state = 0;
        let mut bit = 0;
        while bit < 5 {
            state = (state << 1) | ((outputs >> bit) & 1) as u8;
            bit += 1;
        }
        table[outputs] = state;
        outputs += 1;
    }
    table
};

/// Returns the next state code F of the outputs O6..O10. O6 is the most significant bit.
fn next_state(output: u16) -> u8 {
    NEXT_STATE_TABLE[usize::from((output >> NEXT_STATE_SHIFT) & NEXT_STATE_MASK)]
}

/// Sign extends the low byte of a value.
fn sign_extend(value: u16) -> u16 {
    value as u8 as i8 as i16 as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel286::microcode_generated::{DECODE_PLA_TERMS, ENTRY_PLA_TERMS};

    /// Number of inputs of the entry point PLA.
    const ENTRY_PLA_INPUT_BITS: u32 = 12;

    /// Returns the OR of the outputs of all matching terms.
    fn evaluate(terms: &[PlaTerm], inputs: u16) -> u16 {
        terms
            .iter()
            .filter(|term| inputs & term.mask == term.value)
            .fold(0, |output, term| output | term.output)
    }

    /// Returns the inputs Q4..Q0 of a state code F. F holds Q0 in its most significant bit.
    fn state_input_bits(state: u8) -> u8 {
        (0..5).fold(0, |bits, index| {
            if state & (1 << (4 - index)) != 0 {
                bits | (1 << index)
            } else {
                bits
            }
        })
    }

    /// Returns the 15-bit input `E Q4 Q3 Q2 Q1 Q0 D B7..B0` of the control PLA terms for the
    /// escape latch, the state code F and the byte.
    fn decode_pla_inputs(escape: bool, state: u8, byte: u8) -> u16 {
        let direct_displacement = modrm_mode(byte) == MODE_NO_DISPLACEMENT
            && modrm_register_memory(byte) == REGISTER_MEMORY_DIRECT;
        (u16::from(escape) << 14)
            | (u16::from(state_input_bits(state)) << 9)
            | (u16::from(direct_displacement) << 8)
            | u16::from(byte)
    }

    #[test]
    fn decode_table_matches_the_control_pla_terms_for_every_input() {
        for escape in [false, true] {
            for state in 0..=STATE_LIMIT {
                for byte in 0..=u8::MAX {
                    let inputs = decode_pla_inputs(escape, state, byte);
                    assert_eq!(
                        decode_pla_output(escape, state, byte),
                        evaluate(&DECODE_PLA_TERMS, inputs),
                        "escape {escape}, state {state:02X}, byte {byte:02X}"
                    );
                }
            }
        }
        assert_eq!(DECODE_PLA_TABLE.len(), 1 << (DECODE_TABLE_ESCAPE_SHIFT + 1));
    }

    #[test]
    fn entry_table_matches_the_entry_point_pla_terms_for_every_input() {
        assert_eq!(ENTRY_PLA_TABLE.len(), 1 << ENTRY_PLA_INPUT_BITS);
        for inputs in 0..1u16 << ENTRY_PLA_INPUT_BITS {
            assert_eq!(
                entry_pla_output(inputs),
                evaluate(&ENTRY_PLA_TERMS, inputs),
                "input {inputs:03X}"
            );
        }
    }

    /// Decodes a byte sequence and returns the decoded instructions.
    fn decode(bytes: &[u8]) -> Vec<DecodedInstruction> {
        decode_in_mode(bytes, REAL_MODE, true)
    }

    /// Decodes a byte sequence in a decode mode and takes the decoded instructions with or
    /// without the I/O privilege.
    fn decode_in_mode(
        bytes: &[u8],
        mode: DecodeMode,
        io_privilege: bool,
    ) -> Vec<DecodedInstruction> {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x0100);
        let mut unit = InstructionUnit::default();
        unit.flush(0x0100);
        let mut decoded = Vec::new();
        let mut remaining = bytes.iter();
        for clock in 0..64 {
            while prefetcher.free() > 0 {
                match remaining.next() {
                    Some(&byte) => prefetcher.push(byte),
                    None => break,
                }
            }
            unit.step(&mut prefetcher, clock, mode).unwrap();
            let mut instruction = DecodedInstruction::default();
            if unit.take_ready(clock + IU_TO_EU_CLOCKS, io_privilege, &mut instruction) {
                decoded.push(instruction);
            }
        }
        decoded
    }

    #[test]
    fn short_displacement_selects_word_width_outside_the_width_class() {
        for opcode in 0x70..=0x7F_u8 {
            assert!(decode(&[opcode, 0xA0])[0].word, "Jcc {opcode:02X}");
        }
        for bytes in [
            &[0xE0, 0xA0][..],
            &[0xE2, 0xA0],
            &[0xE3, 0xA0],
            &[0xEB, 0xA0],
        ] {
            assert!(decode(bytes)[0].word, "{bytes:02X?}");
        }
        for bytes in [&[0x27][..], &[0x37], &[0xD4, 0x0A], &[0xD5, 0x0A]] {
            assert!(!decode(bytes)[0].word, "{bytes:02X?}");
        }
    }

    #[test]
    fn io_instructions_taken_without_the_io_privilege_become_the_protection_trap_marker() {
        let protected = DecodeMode {
            protected_mode: true,
        };
        for bytes in [&[0xFA][..], &[0xEE], &[0xF3, 0x6F], &[0xF0, 0x90]] {
            let trapped = decode_in_mode(bytes, protected, false);
            assert_eq!(trapped[0].entry, protection_trap_entry(), "{bytes:02X?}");
            assert!(trapped[0].sequencing, "{bytes:02X?}");
            let decoded = decode_in_mode(bytes, protected, true);
            assert_ne!(decoded[0].entry, protection_trap_entry(), "{bytes:02X?}");
        }
        for bytes in [&[0xD9, 0xC0][..], &[0xDB, 0xE3], &[0x90]] {
            let decoded = decode_in_mode(bytes, protected, false);
            assert_ne!(decoded[0].entry, protection_trap_entry(), "{bytes:02X?}");
        }
    }

    #[test]
    fn first_sequencing_instruction_starts_the_prefetch_halt() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x0100);
        let mut unit = InstructionUnit::default();
        unit.flush(0x0100);
        for byte in [0x90, 0xF4, 0xF4] {
            prefetcher.push(byte);
        }
        for clock in 0..3 {
            unit.step(&mut prefetcher, clock, REAL_MODE).unwrap();
        }
        let halt_queued_at = 1 + DECODE_TO_QUEUE_CLOCKS;
        assert!(!unit.blocks_prefetch(halt_queued_at - 1));
        assert!(unit.blocks_prefetch(halt_queued_at));
    }

    #[test]
    fn prefetch_resume_keeps_the_halt_of_a_decoded_sequencing_instruction() {
        let mut prefetcher = Prefetcher::default();
        prefetcher.flush(0x0100);
        let mut unit = InstructionUnit::default();
        unit.flush(0x0100);
        for byte in [0xCE, 0xCE, 0x90] {
            prefetcher.push(byte);
        }
        for clock in 0..3 {
            unit.step(&mut prefetcher, clock, REAL_MODE).unwrap();
        }
        let clock = 2 + IU_TO_EU_CLOCKS;
        let mut first = DecodedInstruction::default();
        assert!(unit.take_ready(clock, true, &mut first) && first.sequencing);
        unit.resume_prefetch();
        assert!(unit.blocks_prefetch(clock));
        let mut second = DecodedInstruction::default();
        assert!(unit.take_ready(clock, true, &mut second) && second.sequencing);
        unit.resume_prefetch();
        assert!(!unit.blocks_prefetch(clock));
    }

    #[test]
    fn cleared_instruction_is_the_default_instruction() {
        assert_eq!(CLEARED_INSTRUCTION, DecodedInstruction::default());
    }

    #[test]
    fn next_state_table_reverses_the_outputs_o6_to_o10() {
        for output in 0..=u16::MAX {
            let expected = (6..11).fold(0, |state, bit| (state << 1) | ((output >> bit) & 1) as u8);
            assert_eq!(next_state(output), expected, "output {output:04X}");
        }
    }

    #[test]
    fn state_codes_map_to_reversed_input_bits() {
        assert_eq!(state_input_bits(0x10), 0b00001);
        assert_eq!(state_input_bits(0x16), 0b01101);
        assert_eq!(next_state((1 << 6) | (1 << 8) | (1 << 9)), 0x16);
    }

    #[test]
    fn decoding_continues_after_halt() {
        let decoded = decode(&[0x93, 0xF4, 0x90]);
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[2].offset, 0x0102);
        assert_eq!(decoded[0].entry, 0x052);
        assert_eq!(decoded[1].entry, 0x26F);
        assert_eq!(decoded[1].offset, 0x0101);
        assert_eq!(decoded[1].length, 1);
        assert_eq!(
            decoded[0].operand0,
            Operand::Register {
                number: 3,
                word: true
            }
        );
    }

    #[test]
    fn move_immediate_collects_the_immediate_and_width() {
        let decoded = decode(&[0xB4, 0x12, 0xBB, 0x34, 0x56]);
        assert_eq!(decoded[0].entry, 0x025);
        assert_eq!(decoded[0].immediate, 0x12);
        assert_eq!(
            decoded[0].operand0,
            Operand::Register {
                number: 4,
                word: false
            }
        );
        assert_eq!(decoded[1].immediate, 0x5634);
        assert_eq!(decoded[1].length, 3);
        assert_eq!(
            decoded[1].operand0,
            Operand::Register {
                number: 3,
                word: true
            }
        );
    }

    #[test]
    fn modrm_byte_loads_the_opcode_and_modrm_into_the_data_field() {
        let decoded = decode(&[0xD8, 0xF8, 0x8B, 0xC3]);
        assert_eq!(decoded[0].immediate, 0xF8D8);
        assert_eq!(decoded[1].immediate, 0xC38B);
    }

    #[test]
    fn instruction_longer_than_ten_bytes_becomes_the_protection_trap_marker() {
        let decoded = decode(&[
            0x2E, 0x2E, 0x3E, 0x26, 0x26, 0xC7, 0x84, 0xE3, 0xCC, 0xFE, 0x5B, 0xF4,
        ]);
        assert_eq!(protection_trap_entry(), 0x25A);
        assert_eq!(decoded[0].entry, 0x25A);
        assert_eq!(decoded[0].offset, 0x0100);
        assert_eq!(decoded[0].length, 11);
        assert!(decoded[0].sequencing);
        assert!(decoded[0].word);
        assert_eq!(decoded[1].entry, 0x26F);
        assert_eq!(decoded[1].offset, 0x010B);
    }

    #[test]
    fn byte_and_prefix_streams_longer_than_ten_bytes_become_word_markers() {
        let byte_opcode = decode(&[
            0x2E, 0x2E, 0x3E, 0x26, 0x26, 0x26, 0xC6, 0x84, 0xE3, 0xCC, 0x5B, 0xF4,
        ]);
        let prefixes = decode(&[0x26; 12]);
        for decoded in [byte_opcode[0], prefixes[0]] {
            assert_eq!(decoded.entry, 0x25A);
            assert_eq!(decoded.length, 11);
            assert!(decoded.word);
        }
    }

    #[test]
    fn ten_byte_instruction_decodes_normally() {
        let decoded = decode(&[0x2E, 0x2E, 0x3E, 0x26, 0xC7, 0x84, 0xE3, 0xCC, 0xFE, 0x5B]);
        assert_ne!(decoded[0].entry, 0x25A);
        assert_eq!(decoded[0].length, 10);
        assert_eq!(decoded[0].immediate, 0x5BFE);
    }

    #[test]
    fn register_modrm_uses_the_second_pass() {
        let decoded = decode(&[0x8B, 0xC3]);
        assert_eq!(decoded[0].entry, 0x018);
        assert_eq!(decoded[0].modrm, Some(0xC3));
    }

    #[test]
    fn direction_bit_swaps_the_modrm_operands() {
        let decoded = decode(&[0x8B, 0xC3, 0x89, 0xC3, 0x8C, 0xD8]);
        let register = |number| Operand::Register { number, word: true };
        assert_eq!(decoded[0].operand0, register(0));
        assert_eq!(decoded[0].operand1, register(3));
        assert_eq!(decoded[1].operand0, register(3));
        assert_eq!(decoded[1].operand1, register(0));
        assert_eq!(decoded[2].segment_operand, SegmentRegister::Ds);
    }

    #[test]
    fn displacement_of_eight_bits_is_sign_extended() {
        let decoded = decode(&[0x8A, 0x47, 0xFE]);
        assert_eq!(decoded[0].displacement_field, 0xFFFE);
        assert!(!decoded[0].word);
        assert_eq!(decoded[0].length, 3);
    }

    #[test]
    fn segment_class_names_the_segment_in_the_opcode() {
        let decoded = decode(&[0x16, 0x1F]);
        assert_eq!(decoded[0].segment_operand, SegmentRegister::Ss);
        assert_eq!(decoded[1].segment_operand, SegmentRegister::Ds);
    }

    #[test]
    fn operation_comes_from_the_opcode_or_the_reg_field() {
        let decoded = decode(&[0x28, 0xD8, 0x83, 0xC8, 0x01, 0xD1, 0xE3]);
        assert_eq!(decoded[0].operation, 5);
        assert_eq!(decoded[1].operation, 1);
        assert_eq!(decoded[2].operation, 4);
        assert_eq!(decode(&[0xFA])[0].opcode_register, 2);
    }

    #[test]
    fn alu_class_without_width_class_decodes_as_byte() {
        let decoded = decode(&[0xD4, 0x0A, 0xD5, 0x0A, 0x40, 0x6B, 0xC0, 0x01]);
        assert!(!decoded[0].word);
        assert!(!decoded[1].word);
        assert!(decoded[2].word);
        assert!(decoded[3].word);
    }

    #[test]
    fn segment_prefix_is_latched() {
        let decoded = decode(&[0x2E, 0x90]);
        assert_eq!(decoded[0].segment_prefix, Some(0x2E));
        assert_eq!(decoded[0].length, 2);
        assert_eq!(decoded[0].entry, 0x052);
    }

    #[test]
    fn a_field_wider_than_three_bits_makes_the_unit_invalid() {
        let wide_fields: [fn(&mut DecodedInstruction); 3] = [
            |instruction| instruction.operation = 8,
            |instruction| instruction.opcode_register = 8,
            |instruction| {
                instruction.operand1 = Operand::Register {
                    number: 8,
                    word: true,
                }
            },
        ];
        for (index, widen) in wide_fields.into_iter().enumerate() {
            let mut partial = InstructionUnit::default();
            widen(&mut partial.partial);
            assert!(!partial.is_valid(), "partial, field {index}");

            let mut queued = InstructionUnit::default();
            widen(&mut queued.queue[1]);
            assert!(queued.is_valid(), "free slot, field {index}");
            queued.head = 1;
            queued.length = 1;
            assert!(!queued.is_valid(), "queued, field {index}");
        }
    }
}
