//! Register file of the execution unit and the M-bus and R-bus selectors that address it.

use super::{
    Intel286,
    instruction_unit::Operand,
    microcode_generated::{INDEXED_DESTINATIONS, INDEXED_SOURCES},
};
use crate::{CACHE_BANK_COUNT, DescriptorCache, UnimplementedPath};

/// Carry flag bit of the flags register.
pub(super) const CARRY_FLAG: u16 = 1 << 0;

/// Bit 1 of the flags register. It reads as 1.
const FLAGS_FIXED_ONE: u16 = 1 << 1;

/// Parity flag bit of the flags register.
pub(super) const PARITY_FLAG: u16 = 1 << 2;

/// Auxiliary carry flag bit of the flags register.
pub(super) const AUXILIARY_FLAG: u16 = 1 << 4;

/// Zero flag bit of the flags register.
pub(super) const ZERO_FLAG: u16 = 1 << 6;

/// Sign flag bit of the flags register.
pub(super) const SIGN_FLAG: u16 = 1 << 7;

/// Trap flag bit of the flags register.
pub(super) const TRAP_FLAG: u16 = 1 << 8;

/// Interrupt enable flag bit of the flags register.
pub(super) const INTERRUPT_FLAG: u16 = 1 << 9;

/// Direction flag bit of the flags register.
pub(super) const DIRECTION_FLAG: u16 = 1 << 10;

/// Overflow flag bit of the flags register.
pub(super) const OVERFLOW_FLAG: u16 = 1 << 11;

/// Flags that the arithmetic operations set.
pub(super) const ARITHMETIC_FLAGS: u16 =
    CARRY_FLAG | PARITY_FLAG | AUXILIARY_FLAG | ZERO_FLAG | SIGN_FLAG | OVERFLOW_FLAG;

/// Flags that a write of the flags register changes in real mode.
const REAL_MODE_WRITABLE_FLAGS: u16 =
    ARITHMETIC_FLAGS | TRAP_FLAG | INTERRUPT_FLAG | DIRECTION_FLAG;

/// I/O privilege level field of the flags.
const IO_PRIVILEGE_FIELD: u16 = 3 << 12;
/// Bit position of the I/O privilege level field.
const IO_PRIVILEGE_SHIFT: u16 = 12;
/// Nested task flag.
pub(super) const NESTED_TASK_FLAG: u16 = 1 << 14;

/// Flags of the low byte that a write of FLAGS_LOW changes.
const LOW_BYTE_FLAGS: u16 = CARRY_FLAG | PARITY_FLAG | AUXILIARY_FLAG | ZERO_FLAG | SIGN_FLAG;

save_state::runtime_state_enum! {
    /// Segment register in the order of the instruction encoding and of the selector array.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) enum SegmentRegister {
        /// Extra segment.
        #[default]
        Es = 0,
        /// Code segment.
        Cs = 1,
        /// Stack segment.
        Ss = 2,
        /// Data segment.
        Ds = 3,
    }
}

impl SegmentRegister {
    /// Returns the segment register of the low two bits of an encoding field.
    pub fn from_number(number: u8) -> Self {
        match number & 3 {
            0 => SegmentRegister::Es,
            1 => SegmentRegister::Cs,
            2 => SegmentRegister::Ss,
            _ => SegmentRegister::Ds,
        }
    }

    /// Returns the index of the segment in the selector array.
    pub fn index(self) -> usize {
        match self {
            SegmentRegister::Es => 0,
            SegmentRegister::Cs => 1,
            SegmentRegister::Ss => 2,
            SegmentRegister::Ds => 3,
        }
    }
}

/// Protection enable bit of the machine status word.
pub(super) const PROTECTION_ENABLE: u16 = 1 << 0;

/// Bits of the machine status word that LMSW writes: PE, MP, EM and TS.
const MACHINE_STATUS_WRITABLE: u16 = 0x000F;

/// Register of the register file that a microword names directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Register {
    /// Accumulator.
    Ax,
    /// Count register.
    Cx,
    /// Data register.
    Dx,
    /// Base register.
    Bx,
    /// Stack pointer.
    Sp,
    /// Base pointer.
    Bp,
    /// Source index.
    Si,
    /// Destination index.
    Di,
    /// Low byte of the accumulator.
    Al,
    /// High byte of the accumulator.
    Ah,
    /// Internal register X0.
    X0,
    /// Internal register X1.
    X1,
    /// Internal register X2.
    X2,
    /// Internal register X3.
    X3,
    /// Internal register X4.
    X4,
    /// Internal register X5.
    X5,
    /// Internal register X6.
    X6,
    /// Internal register X7.
    X7,
    /// Internal register X8.
    X8,
    /// Internal register X9.
    X9,
    /// Temporary register of the decimal and ASCII adjusts (TMP1C).
    AdjustTemporary,
}

/// Source of the M-bus in one microword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MBusSource {
    /// A register named by the microword.
    Register(Register),
    /// Constant 0000.
    Zero,
    /// Constant FFFF.
    Ones,
    /// Result of the last ALU operation.
    Sigma,
    /// Immediate operand of the current instruction.
    InstructionData,
    /// Count register (COUNT_TMP).
    CountTemporary,
    /// First register operand of the current instruction.
    RegisterOperand0,
    /// Second register operand of the current instruction.
    RegisterOperand1,
    /// General register that the count register numbers (INDEXED_REG).
    IndexedRegister,
    /// Selector of a segment register.
    Selector(SegmentRegister),
    /// Selector of the local descriptor table register (LDTR).
    LocalTableSelector,
    /// Selector of the task register (TR).
    TaskRegisterSelector,
    /// X0 with RPL and TI cleared (SELECTOR): the offset of the descriptor in its table, or of
    /// the gate in the interrupt table.
    SelectorIndex,
    /// Offset of the current instruction.
    InstructionPointer,
    /// Offset of the instruction after the current one.
    NextInstructionPointer,
    /// Flags register.
    Flags,
    /// Data of the last completed read of the bus unit (OPR_R).
    OperandRead,
    /// Field of the last internal read (BIU_DATA).
    BusUnitData,
    /// Sum of the base and the index register of the memory operand (EA_INPUT).
    BaseIndexSum,
    /// Selector of the segment register the instruction names (SEG_OP).
    SegmentOperand,
    /// Sign of the last ALU result on all 16 bits (SIGN_RESULT).
    SignResult,
    /// Machine status word (MSW).
    MachineStatus,
    /// Selector of the segment of the memory operand (EA_SEG): the override prefix, else the
    /// default of the ModR/M byte.
    OperandSegmentSelector,
}

/// Destination of the M-bus in one microword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MBusDestination {
    /// A register named by the microword.
    Register(Register),
    /// Count register (COUNT_TMP).
    CountTemporary,
    /// First register operand of the current instruction.
    RegisterOperand0,
    /// Second register operand of the current instruction.
    RegisterOperand1,
    /// General register that the count register numbers (INDEXED_REG).
    IndexedRegister,
    /// Selector of a segment register.
    Selector(SegmentRegister),
    /// Selector of the local descriptor table register (LDTR).
    LocalTableSelector,
    /// Selector of the task register (TR).
    TaskRegisterSelector,
    /// Selector latch of the protection test unit and X0 (SELECTOR).
    SelectorLatch,
    /// Machine status word (MSW).
    MachineStatus,
    /// Offset of the current instruction.
    InstructionPointer,
    /// Write data of the bus unit (OPR_W).
    OperandWrite,
    /// Selector of the segment register the instruction names (SEG_OP).
    SegmentOperand,
    /// Flags register.
    Flags,
    /// Sign, zero, auxiliary carry, parity and carry flag of the low flags byte (FLAGS_LOW).
    FlagsLow,
    /// Count register with the low 5 bits of the value (COUNT_LOAD).
    ShiftCount,
}

/// Source of the R-bus in one microword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RBusSource {
    /// A register named by the microword.
    Register(Register),
    /// Displacement field of the current instruction: the displacement, the target offset or
    /// the frame size.
    DisplacementField,
    /// First register operand of the current instruction.
    RegisterOperand0,
    /// Second register operand of the current instruction.
    RegisterOperand1,
    /// Constant 0000.
    Zero,
    /// Value of the constant ROM.
    Constant(u16),
}

/// Bits of X0 that SELECTOR reads as the descriptor offset: RPL and TI cleared.
const SELECTOR_INDEX_MASK: u16 = 0xFFF8;

save_state::runtime_state! {
    /// Registers of the execution unit.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct RegisterFile {
        /// AX, CX, DX, BX, SP, BP, SI and DI.
        pub general: [u16; 8],
        /// Selectors of ES, CS, SS and DS.
        pub selectors: [u16; 4],
        /// Selector of the local descriptor table register.
        pub local_table_selector: u16,
        /// Selector of the task register.
        pub task_register_selector: u16,
        /// Descriptor caches in the order ES, CS, SS, DS, GDTR, LDTR, IDTR and TR.
        pub caches: [DescriptorCache; CACHE_BANK_COUNT],
        /// Cache of the new stack of a transfer to an inner level until COMMIT_STACK (assumed).
        pub new_stack: DescriptorCache,
        /// Current privilege level.
        pub current_privilege_level: u8,
        /// Offset of the current instruction.
        pub instruction_pointer: u16,
        /// Flags register.
        pub flags: u16,
        /// Machine status word.
        pub machine_status: u16,
        /// Internal registers X0 to X9.
        pub internal: [u16; 10],
        /// Temporary register of the decimal and ASCII adjusts (TMP1C).
        pub adjust_temporary: u16,
        /// Count register (COUNT_TMP): the loop count of the shifts, the iterative ALU operations
        /// and the register sequences, and a temporary of the transfers.
        pub count_temporary: u16,
        /// Result of the last ALU operation.
        pub sigma: u16,
        /// Arithmetic flags of the last ALU operation in the layout of the flags register.
        pub sigma_flags: u16,
        /// Bit 16 of SIGMA: the bit that the last divide pass shifted out of SIGMA. Every other
        /// ALU function clears it.
        pub sigma_extension: bool,
        /// Data of the last completed read of the bus unit (OPR_R).
        pub operand_read: u16,
        /// Write data of the bus unit (OPR_W).
        pub operand_write: u16,
        /// Field of the last internal read (BIU_DATA).
        pub bus_unit_data: u16,
    }
}

impl RegisterFile {
    /// Returns the value of a directly named register. Byte registers are zero extended.
    pub fn read(&self, register: Register) -> u16 {
        match register {
            Register::Ax => self.general[0],
            Register::Cx => self.general[1],
            Register::Dx => self.general[2],
            Register::Bx => self.general[3],
            Register::Sp => self.general[4],
            Register::Bp => self.general[5],
            Register::Si => self.general[6],
            Register::Di => self.general[7],
            Register::Al => self.general[0] & 0xFF,
            Register::Ah => self.general[0] >> 8,
            Register::X0 => self.internal[0],
            Register::X1 => self.internal[1],
            Register::X2 => self.internal[2],
            Register::X3 => self.internal[3],
            Register::X4 => self.internal[4],
            Register::X5 => self.internal[5],
            Register::X6 => self.internal[6],
            Register::X7 => self.internal[7],
            Register::X8 => self.internal[8],
            Register::X9 => self.internal[9],
            Register::AdjustTemporary => self.adjust_temporary,
        }
    }

    /// Writes a directly named register. Byte registers take the low byte of the value.
    pub fn write(&mut self, register: Register, value: u16) {
        match register {
            Register::Ax => self.general[0] = value,
            Register::Cx => self.general[1] = value,
            Register::Dx => self.general[2] = value,
            Register::Bx => self.general[3] = value,
            Register::Sp => self.general[4] = value,
            Register::Bp => self.general[5] = value,
            Register::Si => self.general[6] = value,
            Register::Di => self.general[7] = value,
            Register::Al => self.general[0] = (self.general[0] & 0xFF00) | (value & 0xFF),
            Register::Ah => self.general[0] = (self.general[0] & 0x00FF) | (value << 8),
            Register::X0 => self.internal[0] = value,
            Register::X1 => self.internal[1] = value,
            Register::X2 => self.internal[2] = value,
            Register::X3 => self.internal[3] = value,
            Register::X4 => self.internal[4] = value,
            Register::X5 => self.internal[5] = value,
            Register::X6 => self.internal[6] = value,
            Register::X7 => self.internal[7] = value,
            Register::X8 => self.internal[8] = value,
            Register::X9 => self.internal[9] = value,
            Register::AdjustTemporary => self.adjust_temporary = value,
        }
    }

    /// Returns a register operand. A byte operand reads AL, CL, DL, BL, AH, CH, DH or BH.
    pub fn read_operand(&self, number: u8, word: bool) -> u16 {
        let number = usize::from(number & 7);
        if word {
            self.general[number]
        } else if number < 4 {
            self.general[number] & 0xFF
        } else {
            self.general[number - 4] >> 8
        }
    }

    /// Writes a register operand. A byte operand takes the low byte of the value.
    pub fn write_operand(&mut self, number: u8, word: bool, value: u16) {
        let number = usize::from(number & 7);
        if word {
            self.general[number] = value;
        } else if number < 4 {
            self.general[number] = (self.general[number] & 0xFF00) | (value & 0xFF);
        } else {
            let register = &mut self.general[number - 4];
            *register = (*register & 0x00FF) | (value << 8);
        }
    }
}

impl Intel286 {
    /// Returns the value of an M-bus source.
    pub(super) fn read_m_bus(&mut self, source: MBusSource) -> u16 {
        match source {
            MBusSource::Register(register) => self.registers.read(register),
            MBusSource::Zero => 0x0000,
            MBusSource::Ones => 0xFFFF,
            MBusSource::Sigma => self.registers.sigma,
            MBusSource::InstructionData => self.current.immediate,
            MBusSource::CountTemporary => self.registers.count_temporary,
            MBusSource::RegisterOperand0 => self.read_operand(self.current.operand0),
            MBusSource::RegisterOperand1 => self.read_operand(self.current.operand1),
            MBusSource::IndexedRegister => match self.indexed_register_number() {
                Some(number) => self.read_m_bus(INDEXED_SOURCES[number]),
                None => 0,
            },
            MBusSource::Selector(segment) => self.registers.selectors[segment.index()],
            MBusSource::LocalTableSelector => self.registers.local_table_selector,
            MBusSource::TaskRegisterSelector => self.registers.task_register_selector,
            MBusSource::SelectorIndex => self.registers.read(Register::X0) & SELECTOR_INDEX_MASK,
            MBusSource::InstructionPointer => self.registers.instruction_pointer,
            MBusSource::NextInstructionPointer => {
                self.current.offset.wrapping_add(self.current.length)
            }
            MBusSource::Flags => self.registers.flags,
            MBusSource::OperandRead => self.registers.operand_read,
            MBusSource::BusUnitData => self.registers.bus_unit_data,
            MBusSource::BaseIndexSum => self.base_index_sum(),
            MBusSource::SegmentOperand => {
                self.registers.selectors[self.current.segment_operand.index()]
            }
            MBusSource::SignResult => self.sign_result(),
            MBusSource::MachineStatus => self.registers.machine_status,
            MBusSource::OperandSegmentSelector => {
                self.registers.selectors[self.operand_segment().index()]
            }
        }
    }

    /// Writes a value to an M-bus destination.
    pub(super) fn write_m_bus(&mut self, destination: MBusDestination, value: u16) {
        match destination {
            MBusDestination::Register(register) => self.registers.write(register, value),
            MBusDestination::CountTemporary => self.registers.count_temporary = value,
            MBusDestination::RegisterOperand0 => self.write_operand(self.current.operand0, value),
            MBusDestination::RegisterOperand1 => self.write_operand(self.current.operand1, value),
            MBusDestination::IndexedRegister => {
                if let Some(number) = self.indexed_register_number() {
                    self.write_m_bus(INDEXED_DESTINATIONS[number], value);
                }
            }
            MBusDestination::Selector(segment) => {
                self.registers.selectors[segment.index()] = value;
            }
            MBusDestination::LocalTableSelector => self.registers.local_table_selector = value,
            MBusDestination::TaskRegisterSelector => self.registers.task_register_selector = value,
            MBusDestination::SelectorLatch => {
                self.protection.selector = value;
                self.registers.write(Register::X0, value);
            }
            MBusDestination::MachineStatus => self.write_machine_status(value),
            MBusDestination::InstructionPointer => {
                self.registers.instruction_pointer = value;
                self.record_instruction_pointer_write();
            }
            MBusDestination::OperandWrite => self.registers.operand_write = value,
            MBusDestination::SegmentOperand => {
                self.registers.selectors[self.current.segment_operand.index()] = value;
            }
            MBusDestination::Flags => self.write_flags(self.writable_flags(), value),
            MBusDestination::FlagsLow => self.write_flags(LOW_BYTE_FLAGS, value),
            MBusDestination::ShiftCount => self.load_shift_count(value),
        }
    }

    /// Returns the value of an R-bus source.
    pub(super) fn read_r_bus(&mut self, source: RBusSource) -> u16 {
        match source {
            RBusSource::Register(register) => self.registers.read(register),
            RBusSource::DisplacementField => self.current.displacement_field,
            RBusSource::RegisterOperand0 => self.read_operand(self.current.operand0),
            RBusSource::RegisterOperand1 => self.read_operand(self.current.operand1),
            RBusSource::Zero => 0x0000,
            RBusSource::Constant(value) => value,
        }
    }

    /// Writes the flags in `writable` from a value. Bit 1 reads as 1 and the other flags
    /// keep their values.
    fn write_flags(&mut self, writable: u16, value: u16) {
        self.registers.flags =
            (self.registers.flags & !writable) | (value & writable) | FLAGS_FIXED_ONE;
    }

    /// Writes the machine status word (LMSW): PE, MP, EM and TS take the value, and PE stays
    /// set once set, [PRM] LMSW.
    fn write_machine_status(&mut self, value: u16) {
        let old = self.registers.machine_status;
        self.registers.machine_status = (old & !MACHINE_STATUS_WRITABLE)
            | (value & MACHINE_STATUS_WRITABLE)
            | (old & PROTECTION_ENABLE);
    }

    /// Returns the flags that a write of the flags register changes. A write with condition
    /// latch 0 set changes every flag (assumed). Other writes in protected mode follow the IRET
    /// and POPF rule of [HAR] p.29: IF needs CPL at most IOPL and IOPL needs CPL 0. NT changes at
    /// every level, [PRM] p.10-1.
    fn writable_flags(&self) -> u16 {
        if !self.protected_mode() {
            return REAL_MODE_WRITABLE_FLAGS;
        }
        let mut writable = ARITHMETIC_FLAGS | TRAP_FLAG | DIRECTION_FLAG | NESTED_TASK_FLAG;
        if self.condition_latch(0) {
            return writable | INTERRUPT_FLAG | IO_PRIVILEGE_FIELD;
        }
        if self.io_privilege_allowed() {
            writable |= INTERRUPT_FLAG;
        }
        if self.current_privilege_level() == 0 {
            writable |= IO_PRIVILEGE_FIELD;
        }
        writable
    }

    /// Returns true when CPL is at most IOPL or the core runs in real mode.
    pub(super) fn io_privilege_allowed(&self) -> bool {
        !self.protected_mode()
            || u16::from(self.current_privilege_level())
                <= (self.registers.flags & IO_PRIVILEGE_FIELD) >> IO_PRIVILEGE_SHIFT
    }

    /// Returns true when the nested task flag is set.
    pub(super) fn nested_task_flag(&self) -> bool {
        self.registers.flags & NESTED_TASK_FLAG != 0
    }

    /// Clears flag bits.
    pub(super) fn clear_flags(&mut self, mask: u16) {
        self.registers.flags &= !mask;
    }

    /// Sets flag bits.
    pub(super) fn set_flags(&mut self, mask: u16) {
        self.registers.flags |= mask;
    }

    /// Returns the value of a decoded register operand.
    fn read_operand(&mut self, operand: Operand) -> u16 {
        match operand {
            Operand::Register { number, word } => self.registers.read_operand(number, word),
            Operand::Unresolved => {
                self.unimplemented(UnimplementedPath::RegisterOperand);
                0
            }
        }
    }

    /// Writes a decoded register operand.
    fn write_operand(&mut self, operand: Operand, value: u16) {
        match operand {
            Operand::Register { number, word } => {
                self.registers.write_operand(number, word, value);
            }
            Operand::Unresolved => self.unimplemented(UnimplementedPath::RegisterOperand),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel286::tests::{HALT, RamHost, program, real_mode_state, run_state};

    #[test]
    fn byte_operands_address_the_low_and_high_halves() {
        let mut registers = RegisterFile {
            general: [0x1122, 0x3344, 0x5566, 0x7788, 0, 0, 0, 0],
            ..RegisterFile::default()
        };
        assert_eq!(registers.read_operand(0, false), 0x22);
        assert_eq!(registers.read_operand(4, false), 0x11);
        assert_eq!(registers.read_operand(7, false), 0x77);
        registers.write_operand(5, false, 0xAB);
        assert_eq!(registers.general[1], 0xAB44);
        registers.write_operand(2, false, 0x1CD);
        assert_eq!(registers.general[2], 0x55CD);
    }

    #[test]
    fn machine_status_write_keeps_protection_enable() {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 0xFFF0;
        cpu.write_m_bus(MBusDestination::MachineStatus, 0x000F);
        assert_eq!(cpu.registers.machine_status, 0xFFFF);
        cpu.write_m_bus(MBusDestination::MachineStatus, 0x0000);
        assert_eq!(cpu.registers.machine_status, 0xFFF1);
    }

    #[test]
    fn selector_write_fills_the_latch_and_x0() {
        let mut cpu = Intel286::new();
        cpu.write_m_bus(MBusDestination::SelectorLatch, 0x002F);
        assert_eq!(cpu.registers.read(Register::X0), 0x002F);
        assert_eq!(cpu.read_m_bus(MBusSource::SelectorIndex), 0x0028);
    }

    #[test]
    fn load_machine_status_sets_protection_enable_and_keeps_it_set() {
        let code = program(&[
            &[0xB8, 0x03, 0x00],
            &[0x0F, 0x01, 0xF0],
            &[0xB8, 0x00, 0x00],
            &[0x0F, 0x01, 0xF0],
            &[0x0F, 0x01, 0xE3],
            &[HALT],
        ]);
        let cpu = run_state(&mut RamHost::new(&code), &real_mode_state());
        assert_eq!(cpu.stop_reason(), None);
        let state = cpu.state();
        assert_eq!(state.msw, 0xFFF1);
        assert_eq!(state.bx, 0xFFF1);
    }
}
