//! Address unit: the offset and segment of the next execution unit bus cycle, the effective
//! address of the instruction, the segment base addition, the limit check and the access rights
//! check of protected mode.

use alloc::vec::Vec;

use save_state::{StateDecode, StateDecodeError, StateDecoder, StateEncode};

use super::{
    Intel286,
    bus_unit::{ADDRESS_MASK, CyclePart},
    descriptor_cache::{
        ACCESS_EXECUTABLE, ACCESS_EXPAND_DOWN, ACCESS_PRESENT, ACCESS_READ_WRITE, ACCESS_SEGMENT,
        DescriptorBank,
    },
    instruction_unit::{
        MODE_NO_DISPLACEMENT, MODE_REGISTER, REGISTER_MEMORY_DIRECT, modrm_mode,
        modrm_register_memory,
    },
    register_file::{Register, SegmentRegister},
};

/// Table indicator bit of a selector: set for the LDT.
const TABLE_INDICATOR: u16 = 0x0004;

/// Highest offset of a segment.
const LAST_OFFSET: u32 = 0xFFFF;

/// Highest r/m value whose effective address adds a base and an index register.
const LAST_BASE_INDEX_FORM: u8 = 3;
/// r/m value of BX plus SI.
const FORM_BX_SI: u8 = 0;
/// r/m value of BX plus DI.
const FORM_BX_DI: u8 = 1;
/// r/m value of BP plus SI.
const FORM_BP_SI: u8 = 2;
/// r/m value of BP plus DI.
const FORM_BP_DI: u8 = 3;
/// r/m value of SI.
const FORM_SI: u8 = 4;
/// r/m value of DI.
const FORM_DI: u8 = 5;
/// r/m value of BP, or of the direct address without a displacement.
const FORM_BP: u8 = REGISTER_MEMORY_DIRECT;
/// r/m value of BX.
const FORM_BX: u8 = 7;

/// Segment override prefix of ES.
const PREFIX_ES: u8 = 0x26;
/// Segment override prefix of CS.
const PREFIX_CS: u8 = 0x2E;
/// Segment override prefix of SS.
const PREFIX_SS: u8 = 0x36;
/// Segment override prefix of DS.
const PREFIX_DS: u8 = 0x3E;

save_state::runtime_state_enum! {
    /// Class of an address unit fault, the input of the fault class test of the fault dispatch.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(super) enum FaultClass {
        /// Limit or access rights violation of ES, CS or DS: #GP(0).
        #[default]
        Segment = 0,
        /// Limit or access rights violation of SS: #SS(0).
        Stack = 1,
        /// Descriptor offset beyond the limit of the GDT or LDT: #GP(selector).
        DescriptorTable = 2,
        /// Vector beyond the limit of the interrupt table.
        InterruptTable = 3,
    }
}

/// Direction of a transfer for the access rights check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    /// A read.
    Read,
    /// A write.
    Write,
}

/// Base that a microword selects for the address it forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AddressBase {
    /// No segment: the offset is the physical address.
    Absolute,
    /// Segment of the instruction: the override prefix, else the default of the ModR/M byte.
    Operand,
    /// Stack segment.
    Stack,
    /// Extra segment ES. A segment override prefix has no effect on it.
    Extra,
    /// Interrupt table.
    InterruptTable,
    /// Descriptor table of the selector latch (ADDR_DESC): the GDT, or the LDT for a selector
    /// with TI set.
    DescriptorTable,
    /// Task state segment of the TR cache as a descriptor table (ADDR_TSS, assumed).
    TaskState,
    /// Code pointer of the prefetcher: the offset of the next code fetch restart. A transfer
    /// uses the segment of the SELECT latch bank, the new stack of a transfer to an inner level
    /// (assumed).
    CodePointer,
    /// Segment of the previous address.
    Unchanged,
}

/// Segment that the address unit adds to the offset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum AddressSegment {
    /// No segment.
    #[default]
    Absolute,
    /// A segment register.
    Segment(SegmentRegister),
    /// The interrupt table.
    InterruptTable,
    /// A descriptor table, the GDT or the LDT bank.
    DescriptorTable(DescriptorBank),
    /// The code pointer with the bank of the SELECT latch.
    CodePointer(DescriptorBank),
}

/// Save state tag of `AddressSegment::Absolute`.
const ABSOLUTE_TAG: u32 = 0;
/// Save state tag of `AddressSegment::Segment`.
const SEGMENT_TAG: u32 = 1;
/// Save state tag of `AddressSegment::InterruptTable`.
const INTERRUPT_TABLE_TAG: u32 = 2;
/// Save state tag of `AddressSegment::DescriptorTable`.
const DESCRIPTOR_TABLE_TAG: u32 = 3;
/// Save state tag of `AddressSegment::CodePointer`.
const CODE_POINTER_TAG: u32 = 4;

impl StateEncode for AddressSegment {
    /// Writes the tag of the variant and its register or bank.
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::Absolute => ABSOLUTE_TAG.encode_state(output),
            Self::Segment(segment) => {
                SEGMENT_TAG.encode_state(output);
                segment.encode_state(output);
            }
            Self::InterruptTable => INTERRUPT_TABLE_TAG.encode_state(output),
            Self::DescriptorTable(bank) => {
                DESCRIPTOR_TABLE_TAG.encode_state(output);
                bank.encode_state(output);
            }
            Self::CodePointer(bank) => {
                CODE_POINTER_TAG.encode_state(output);
                bank.encode_state(output);
            }
        }
    }
}

impl StateDecode for AddressSegment {
    /// Reads the tag of the variant and its register or bank.
    fn decode_state(decoder: &mut StateDecoder<'_>) -> Result<Self, StateDecodeError> {
        match u32::decode_state(decoder)? {
            ABSOLUTE_TAG => Ok(Self::Absolute),
            SEGMENT_TAG => Ok(Self::Segment(SegmentRegister::decode_state(decoder)?)),
            INTERRUPT_TABLE_TAG => Ok(Self::InterruptTable),
            DESCRIPTOR_TABLE_TAG => Ok(Self::DescriptorTable(DescriptorBank::decode_state(
                decoder,
            )?)),
            CODE_POINTER_TAG => Ok(Self::CodePointer(DescriptorBank::decode_state(decoder)?)),
            _ => Err(StateDecodeError::InvalidTag),
        }
    }
}

/// Physical address of a transfer and the result of its limit check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CheckedAddress {
    /// 24-bit physical address of the first byte.
    pub address: u32,
    /// Class of the violation of the limit or the access rights, None for a valid transfer.
    pub violation: Option<FaultClass>,
}

save_state::runtime_state! {
    /// Latches of the address unit.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct AddressUnit {
        /// Segment of the address.
        pub segment: AddressSegment,
        /// Offset of the address.
        pub offset: u16,
        /// True when a byte register formed the offset. The transfer is then a byte.
        pub byte_transfer: bool,
        /// Second input buffer of the address adder: the R bus value or the displacement field of
        /// the last ADDR_ADD or ADDR_STEP.
        pub second_input: u16,
        /// True when the effective address of the current clock needs a second clock.
        pub second_clock_requested: bool,
        /// True in the second clock of an effective address. The address unit takes no other
        /// work in this clock.
        pub busy: bool,
        /// Class of the last violation.
        pub fault_class: FaultClass,
    }
}

impl Intel286 {
    /// Latches an offset and the segment of a base.
    pub(super) fn load_address(&mut self, base: AddressBase, offset: u16) {
        let segment = match base {
            AddressBase::Absolute => AddressSegment::Absolute,
            AddressBase::Operand => AddressSegment::Segment(self.operand_segment()),
            AddressBase::Stack => AddressSegment::Segment(SegmentRegister::Ss),
            AddressBase::Extra => AddressSegment::Segment(SegmentRegister::Es),
            AddressBase::InterruptTable => AddressSegment::InterruptTable,
            AddressBase::DescriptorTable => {
                if self.protection.selector & TABLE_INDICATOR == 0 {
                    AddressSegment::DescriptorTable(DescriptorBank::GlobalTable)
                } else {
                    AddressSegment::DescriptorTable(DescriptorBank::LocalTable)
                }
            }
            AddressBase::TaskState => AddressSegment::DescriptorTable(DescriptorBank::TaskState),
            AddressBase::CodePointer => match self.selected_bank() {
                Some(bank) => AddressSegment::CodePointer(bank),
                None => return,
            },
            AddressBase::Unchanged => self.address_unit.segment,
        };
        self.address_unit.segment = segment;
        self.address_unit.offset = offset;
        self.address_unit.byte_transfer = false;
    }

    /// Makes the next transfer a byte transfer. The offset came from a byte register.
    ///
    /// This rule is fitted. It applies to word 060 of XLAT, which forms its offset from AL and
    /// reads a byte although its opcode has the width bit set.
    pub(super) fn select_byte_transfer(&mut self) {
        self.address_unit.byte_transfer = true;
    }

    /// Occupies the address unit for a second clock when the effective address adds a base
    /// register, an index register and a displacement.
    ///
    /// The address unit needs two clocks for the sum of three components. A microword that
    /// uses the address unit in the second clock stalls.
    pub(super) fn occupy_for_effective_address(&mut self) {
        let Some(modrm) = self.current.modrm else {
            return;
        };
        let mode = modrm_mode(modrm);
        let has_displacement = mode != MODE_NO_DISPLACEMENT && mode != MODE_REGISTER;
        if has_displacement && modrm_register_memory(modrm) <= LAST_BASE_INDEX_FORM {
            self.address_unit.second_clock_requested = true;
        }
    }

    /// Stalls the microword while the address unit forms the second clock of an effective
    /// address.
    pub(super) fn stall_while_address_unit_busy(&mut self) -> bool {
        let busy = self.address_unit.busy;
        self.stall_if(busy)
    }

    /// Stalls an address computation or a request other than a read while the second half of
    /// a forwarded write at an odd address runs its Ts or Tc, when the write was requested
    /// while its read cycle had not completed.
    ///
    /// The rule is fitted to ENTER, MOVSW, INSW and OUTSW. The second half of a write of OPR_W
    /// or of completed read data stalls no word.
    pub(super) fn stall_while_forwarded_second_half(&mut self) -> bool {
        let running = self.bus.cycle.is_some_and(|cycle| {
            cycle.forwards_incomplete_read && cycle.part == CyclePart::SecondHalf
        });
        self.stall_if(running)
    }

    /// Copies the offset of the address unit into BIU_DATA.
    pub(super) fn read_address_offset(&mut self) {
        self.registers.bus_unit_data = self.address_unit.offset;
    }

    /// Returns the segment of the instruction: the override prefix, else SS for a memory
    /// operand based on BP and DS for all others.
    pub(super) fn operand_segment(&self) -> SegmentRegister {
        match self.current.segment_prefix {
            Some(PREFIX_ES) => return SegmentRegister::Es,
            Some(PREFIX_CS) => return SegmentRegister::Cs,
            Some(PREFIX_SS) => return SegmentRegister::Ss,
            Some(PREFIX_DS) => return SegmentRegister::Ds,
            _ => {}
        }
        match self.current.modrm {
            Some(modrm) if modrm_mode(modrm) != MODE_REGISTER => {
                match modrm_register_memory(modrm) {
                    FORM_BP_SI | FORM_BP_DI => SegmentRegister::Ss,
                    FORM_BP if modrm_mode(modrm) != MODE_NO_DISPLACEMENT => SegmentRegister::Ss,
                    _ => SegmentRegister::Ds,
                }
            }
            _ => SegmentRegister::Ds,
        }
    }

    /// Returns the sum of the base and the index register of a memory ModR/M byte (EA_INPUT).
    /// The direct address, a register operand and an instruction without a ModR/M byte give 0.
    pub(super) fn base_index_sum(&self) -> u16 {
        let Some(modrm) = self.current.modrm else {
            return 0;
        };
        let mode = modrm_mode(modrm);
        if mode == MODE_REGISTER {
            return 0;
        }
        let registers = &self.registers;
        let read = |register| registers.read(register);
        match modrm_register_memory(modrm) {
            FORM_BX_SI => read(Register::Bx).wrapping_add(read(Register::Si)),
            FORM_BX_DI => read(Register::Bx).wrapping_add(read(Register::Di)),
            FORM_BP_SI => read(Register::Bp).wrapping_add(read(Register::Si)),
            FORM_BP_DI => read(Register::Bp).wrapping_add(read(Register::Di)),
            FORM_SI => read(Register::Si),
            FORM_DI => read(Register::Di),
            FORM_BP if mode == MODE_NO_DISPLACEMENT => 0,
            FORM_BP => read(Register::Bp),
            FORM_BX => read(Register::Bx),
            _ => unreachable!("r/m field wider than three bits"),
        }
    }

    /// Returns the displacement field of the instruction. The instruction unit leaves it 0 when
    /// the instruction has none.
    pub(super) fn displacement_field(&self) -> u16 {
        self.current.displacement_field
    }

    /// ADDR_ADD: returns the sum of the two input buffers of the address adder, the M bus value
    /// and `second`, and keeps `second` in the second input buffer.
    pub(super) fn add_address(&mut self, m_bus: u16, second: u16) -> u16 {
        self.address_unit.second_input = second;
        m_bus.wrapping_add(second)
    }

    /// ADDR_STEP: returns the previous offset plus the R bus value and keeps the R bus value in
    /// the second input buffer.
    pub(super) fn step_address(&mut self, r_bus: u16) -> u16 {
        self.address_unit.second_input = r_bus;
        self.address_unit.offset.wrapping_add(r_bus)
    }

    /// ADDR_ADD_STEP: returns the M bus value plus the second input buffer (assumed).
    pub(super) fn add_address_step(&self, m_bus: u16) -> u16 {
        m_bus.wrapping_add(self.address_unit.second_input)
    }

    /// ADDR_ADVANCE: returns the previous offset plus the second input buffer, the step of the
    /// last ADDR_ADD or ADDR_STEP.
    pub(super) fn advance_address(&self) -> u16 {
        self.address_unit
            .offset
            .wrapping_add(self.address_unit.second_input)
    }

    /// Returns true when the latched segment is a descriptor table. Its transfers are words.
    pub(super) fn descriptor_table_transfer(&self) -> bool {
        matches!(
            self.address_unit.segment,
            AddressSegment::DescriptorTable(_)
        )
    }

    /// Returns the physical address of a transfer of `size` bytes at the latched offset and
    /// the result of the checks. Every segment and table checks the limit. In protected mode a
    /// segment register and the code pointer bank also check the access rights: the descriptor
    /// must be a present code or data segment, a write needs a writable data segment and a read
    /// of a code segment needs a readable one. An expand down data segment holds the offsets
    /// above its limit, [PRM] p.7-7 and p.7-8. A code pointer violation is a stack fault
    /// (assumed).
    pub(super) fn checked_address(&self, size: u32, access: Access) -> CheckedAddress {
        let offset = u32::from(self.address_unit.offset);
        let last = offset + size - 1;
        let (bank, class) = match self.address_unit.segment {
            AddressSegment::Absolute => {
                return CheckedAddress {
                    address: offset & ADDRESS_MASK,
                    violation: None,
                };
            }
            AddressSegment::CodePointer(bank) => (bank, FaultClass::Stack),
            AddressSegment::Segment(SegmentRegister::Ss) => (DescriptorBank::Ss, FaultClass::Stack),
            AddressSegment::Segment(segment) => {
                (DescriptorBank::of_segment(segment), FaultClass::Segment)
            }
            AddressSegment::InterruptTable => {
                (DescriptorBank::InterruptTable, FaultClass::InterruptTable)
            }
            AddressSegment::DescriptorTable(bank) => (bank, FaultClass::DescriptorTable),
        };
        let cache = *self.cache(bank);
        let limit = u32::from(cache.limit);
        let checks_rights = self.protected_mode()
            && matches!(
                self.address_unit.segment,
                AddressSegment::Segment(_) | AddressSegment::CodePointer(_)
            );
        let access_rights = cache.access_rights;
        let absent_local_table = self.protected_mode()
            && bank == DescriptorBank::LocalTable
            && access_rights & ACCESS_PRESENT == 0;
        let valid = if absent_local_table {
            false
        } else if !checks_rights {
            last <= limit
        } else if access_rights & (ACCESS_PRESENT | ACCESS_SEGMENT)
            != ACCESS_PRESENT | ACCESS_SEGMENT
        {
            false
        } else if access_rights & ACCESS_EXECUTABLE != 0 {
            let readable = access_rights & ACCESS_READ_WRITE != 0;
            access == Access::Read && readable && last <= limit
        } else {
            let writable = access_rights & ACCESS_READ_WRITE != 0;
            let in_limit = if access_rights & ACCESS_EXPAND_DOWN != 0 {
                offset > limit && last <= LAST_OFFSET
            } else {
                last <= limit
            };
            (access == Access::Read || writable) && in_limit
        };
        CheckedAddress {
            address: (cache.base + offset) & ADDRESS_MASK,
            violation: (!valid).then_some(class),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BusStatus, CpuState,
        intel286::{
            execution_transfer::TransferData,
            tests::{EXCEPTION_ENTRY, RamHost, protected_mode_state, run_state_to_word},
        },
    };

    fn core_with_modrm(modrm: u8, displacement: u16) -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.registers.general = [0, 0, 0, 0x1000, 0, 0x2000, 0x0010, 0x0020];
        cpu.current.modrm = Some(modrm);
        cpu.current.displacement_field = displacement;
        cpu
    }

    #[test]
    fn base_index_sum_forms() {
        assert_eq!(core_with_modrm(0x00, 0).base_index_sum(), 0x1010);
        assert_eq!(core_with_modrm(0x06, 0x1234).base_index_sum(), 0);
        assert_eq!(core_with_modrm(0x46, 0xFFFE).base_index_sum(), 0x2000);
        assert_eq!(core_with_modrm(0x83, 0x0100).base_index_sum(), 0x2020);
    }

    #[test]
    fn address_advance_repeats_the_last_step() {
        let mut cpu = Intel286::new();
        let offset = cpu.add_address(0x1000, 0xFFFE);
        cpu.load_address(AddressBase::Stack, offset);
        let offset = cpu.advance_address();
        assert_eq!(offset, 0x0FFC);
        cpu.load_address(AddressBase::Unchanged, offset);
        let offset = cpu.step_address(0x0002);
        cpu.load_address(AddressBase::Unchanged, offset);
        assert_eq!(cpu.advance_address(), 0x1000);
    }

    #[test]
    fn default_segment_follows_the_base_register() {
        assert_eq!(
            core_with_modrm(0x02, 0).operand_segment(),
            SegmentRegister::Ss
        );
        assert_eq!(
            core_with_modrm(0x06, 0).operand_segment(),
            SegmentRegister::Ds
        );
        assert_eq!(
            core_with_modrm(0x46, 0).operand_segment(),
            SegmentRegister::Ss
        );
        let mut cpu = core_with_modrm(0x46, 0);
        cpu.current.segment_prefix = Some(PREFIX_ES);
        assert_eq!(cpu.operand_segment(), SegmentRegister::Es);
    }

    /// Requests a forwarded word write to port 0101 and runs its first cycle. Returns the
    /// core with the second cycle in Ts.
    fn core_in_forwarded_second_half(read_outstanding: bool) -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.current.word = true;
        if read_outstanding {
            cpu.load_address(AddressBase::Absolute, 0x0200);
            cpu.request_transfer(BusStatus::MemoryRead, TransferData::None);
            cpu.execution_request = None;
        }
        cpu.load_address(AddressBase::Absolute, 0x0101);
        cpu.request_transfer(BusStatus::IoWrite, TransferData::OperandRead);
        cpu.bus.latch(cpu.execution_request.take().unwrap());
        cpu.bus.begin_clock(true);
        cpu.bus.begin_clock(true);
        cpu.bus.latch(cpu.second_half.take().unwrap());
        cpu.bus.begin_clock(true);
        cpu
    }

    #[test]
    fn forwarded_second_half_stalls_only_while_its_read_is_incomplete() {
        let mut cpu = core_in_forwarded_second_half(true);
        assert!(cpu.stall_while_forwarded_second_half());
        cpu.bus.begin_clock(true);
        assert!(cpu.stall_while_forwarded_second_half());
        cpu.bus.begin_clock(true);
        assert!(!cpu.stall_while_forwarded_second_half());
        let mut cpu = core_in_forwarded_second_half(false);
        assert!(!cpu.stall_while_forwarded_second_half());
    }

    #[test]
    fn base_index_displacement_occupies_a_second_clock() {
        let mut cpu = core_with_modrm(0x40, 0x0010);
        cpu.occupy_for_effective_address();
        assert!(cpu.address_unit.second_clock_requested);
        let mut cpu = core_with_modrm(0x00, 0);
        cpu.occupy_for_effective_address();
        assert!(!cpu.address_unit.second_clock_requested);
        let mut cpu = core_with_modrm(0x46, 0x0010);
        cpu.occupy_for_effective_address();
        assert!(!cpu.address_unit.second_clock_requested);
    }

    #[test]
    fn busy_address_unit_stalls_the_microword() {
        let mut cpu = Intel286::new();
        assert!(!cpu.stall_while_address_unit_busy());
        cpu.address_unit.busy = true;
        assert!(cpu.stall_while_address_unit_busy());
        assert!(cpu.stalled);
    }

    #[test]
    fn word_at_offset_ffff_violates_the_real_mode_limit() {
        let mut cpu = Intel286::new();
        cpu.load_state(
            &CpuState {
                ss: 0x1000,
                ..CpuState::default()
            }
            .with_real_mode_caches(),
        );
        cpu.load_address(AddressBase::Stack, 0xFFFF);
        assert_eq!(
            cpu.checked_address(2, Access::Read).violation,
            Some(FaultClass::Stack)
        );
        assert_eq!(cpu.checked_address(1, Access::Read).violation, None);
        cpu.load_address(AddressBase::Absolute, 0xFFFF);
        assert_eq!(cpu.checked_address(2, Access::Read).violation, None);
    }

    /// Returns a protected mode core whose DS cache holds a limit and access rights.
    fn protected_core_with_data_segment(limit: u16, access_rights: u8) -> Intel286 {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.registers.caches[DescriptorBank::Ds.index()] = crate::DescriptorCache {
            base: 0x1_0000,
            limit,
            access_rights,
        };
        cpu
    }

    #[test]
    fn protected_mode_checks_the_access_rights_of_data() {
        let mut cpu = protected_core_with_data_segment(0x00FF, 0x91);
        cpu.load_address(AddressBase::Absolute, 0);
        cpu.load_address(AddressBase::Extra, 0);
        cpu.address_unit.segment = AddressSegment::Segment(SegmentRegister::Ds);
        assert_eq!(cpu.checked_address(2, Access::Read).violation, None);
        assert_eq!(
            cpu.checked_address(2, Access::Write).violation,
            Some(FaultClass::Segment)
        );
        assert_eq!(cpu.checked_address(2, Access::Read).address, 0x1_0000);
        cpu.registers.caches[DescriptorBank::Ds.index()].access_rights = 0x13;
        assert_eq!(
            cpu.checked_address(2, Access::Read).violation,
            Some(FaultClass::Segment)
        );
    }

    #[test]
    fn expand_down_segment_holds_the_offsets_above_its_limit() {
        let mut cpu = protected_core_with_data_segment(0x0FFF, 0x97);
        cpu.address_unit.segment = AddressSegment::Segment(SegmentRegister::Ds);
        cpu.address_unit.offset = 0x0FFF;
        assert!(cpu.checked_address(1, Access::Write).violation.is_some());
        cpu.address_unit.offset = 0x1000;
        assert_eq!(cpu.checked_address(2, Access::Write).violation, None);
        cpu.address_unit.offset = 0xFFFF;
        assert!(cpu.checked_address(2, Access::Write).violation.is_some());
    }

    #[test]
    fn descriptor_table_follows_the_table_indicator() {
        let mut cpu = Intel286::new();
        cpu.protection.selector = 0x000C;
        cpu.load_address(AddressBase::DescriptorTable, 0x000C);
        assert_eq!(
            cpu.address_unit.segment,
            AddressSegment::DescriptorTable(DescriptorBank::LocalTable)
        );
        assert_eq!(
            cpu.checked_address(2, Access::Read).violation,
            Some(FaultClass::DescriptorTable)
        );
    }

    /// SIGMA at the protected mode exception entry of the general protection exception: the
    /// vector 13 times 2.
    const GENERAL_PROTECTION_SIGMA: u16 = 13 * 2;

    /// Asserts the entry of the general protection exception with the error code 0.
    fn assert_general_protection(cpu: &Intel286) {
        let state = cpu.state();
        assert_eq!(state.sigma, GENERAL_PROTECTION_SIGMA);
        assert!(state.error_code_flag);
        assert_eq!(state.internal[4], 0);
    }

    #[test]
    fn data_read_beyond_the_limit_raises_general_protection() {
        let mut state = protected_mode_state(0);
        state.caches[DescriptorBank::Ds.index()].limit = 0x0FFF;
        let mut host = RamHost::new(&[0xA1, 0x00, 0x10]);
        let cpu = run_state_to_word(&mut host, &state, EXCEPTION_ENTRY);
        assert_general_protection(&cpu);
    }

    #[test]
    fn write_to_a_read_only_data_segment_raises_general_protection() {
        let mut state = protected_mode_state(0);
        state.caches[DescriptorBank::Ds.index()].access_rights = 0x91;
        let mut host = RamHost::new(&[0xA3, 0x00, 0x04]);
        let cpu = run_state_to_word(&mut host, &state, EXCEPTION_ENTRY);
        assert_general_protection(&cpu);
        assert!(host.writes.is_empty(), "{:X?}", host.writes);
    }
}
