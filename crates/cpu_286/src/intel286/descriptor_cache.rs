//! Descriptor caches of the segment registers and the table registers: the bank layout, the
//! SELECT latch and the cache field writes and reads of the microcode.

use super::{Intel286, microcode_generated::SELECT_LATCH_BANKS, register_file::SegmentRegister};
use crate::{DescriptorCache, UnimplementedPath};

/// Present bit of the access rights byte.
pub(super) const ACCESS_PRESENT: u8 = 1 << 7;
/// Segment bit of the access rights byte: set for code and data, clear for system descriptors.
pub(super) const ACCESS_SEGMENT: u8 = 1 << 4;
/// Executable bit of the access rights byte of a segment.
pub(super) const ACCESS_EXECUTABLE: u8 = 1 << 3;
/// Expand down bit of a data segment and conforming bit of a code segment.
pub(super) const ACCESS_EXPAND_DOWN: u8 = 1 << 2;
/// Writable bit of a data segment and readable bit of a code segment.
pub(super) const ACCESS_READ_WRITE: u8 = 1 << 1;
/// Position of the descriptor privilege level in the access rights byte.
const PRIVILEGE_SHIFT: u8 = 5;
/// Mask of a privilege level.
const PRIVILEGE_MASK: u8 = 3;

/// High byte of UPPER that a read of the GDTR or IDTR bank returns. These banks hold a base
/// and a limit only, [P484] col. 17, l. 22-23. The value is `assumed`: the 80386 programmer's
/// reference manual (SGDT/SIDT compatibility note, PDF page 391) states that the 80286 stores
/// ones in the sixth byte of SGDT and SIDT.
const TABLE_REGISTER_UPPER_HIGH_BYTE: u16 = 0xFF00;

/// Mask of the base bits 15 to 0 that a LOWER write replaces.
const BASE_LOW_MASK: u32 = 0x00_FFFF;
/// Position of the base bits 23 to 16 in the base and in the low byte of UPPER.
const BASE_HIGH_SHIFT: u32 = 16;
/// Shift of a real mode segment base: the selector times 16.
const REAL_MODE_BASE_SHIFT: u32 = 4;

save_state::runtime_state_enum! {
    /// Descriptor cache bank in cache order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum DescriptorBank {
        /// Extra segment.
        Es = 0,
        /// Code segment.
        Cs = 1,
        /// Stack segment.
        Ss = 2,
        /// Data segment.
        Ds = 3,
        /// Global descriptor table register.
        GlobalTable = 4,
        /// Local descriptor table register.
        LocalTable = 5,
        /// Interrupt descriptor table register.
        InterruptTable = 6,
        /// Task register.
        TaskState = 7,
        /// New stack of a transfer to an inner level, outside the cache order. SELECT 0E selects
        /// it, and CT 03 copies it into SS (assumed).
        NewStack = 8,
    }
}

impl DescriptorBank {
    /// Returns the index of the bank in cache order. The new stack bank follows the last bank.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Returns the bank of a segment register.
    pub fn of_segment(segment: SegmentRegister) -> Self {
        match segment {
            SegmentRegister::Es => DescriptorBank::Es,
            SegmentRegister::Cs => DescriptorBank::Cs,
            SegmentRegister::Ss => DescriptorBank::Ss,
            SegmentRegister::Ds => DescriptorBank::Ds,
        }
    }

    /// Returns true for the GDTR and IDTR banks, which have no access rights byte.
    fn without_access_rights(self) -> bool {
        matches!(
            self,
            DescriptorBank::GlobalTable | DescriptorBank::InterruptTable
        )
    }

    /// Returns true for the banks of the segment registers.
    fn is_segment(self) -> bool {
        matches!(
            self,
            DescriptorBank::Es | DescriptorBank::Cs | DescriptorBank::Ss | DescriptorBank::Ds
        )
    }
}

/// Field of a cache bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CachePart {
    /// Base bits 15 to 0.
    Lower,
    /// Base bits 23 to 16 in the low byte and the access rights in the high byte (assumed).
    Upper,
    /// Limit.
    Limit,
}

/// Cache field that a descriptor write addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DescriptorField {
    /// A field of a bank.
    Bank(DescriptorBank, CachePart),
    /// A field of the bank of the SELECT latch.
    Selected(CachePart),
    /// LOWER of the bank of the segment register the instruction names (SEG_OP).
    SegmentOperand,
    /// Field of the bank layout that the count register names (INDEXED_CACHE), written with
    /// the raw value in both modes (assumed).
    IndexedCache,
    /// Field without an effect: the math and prefetcher latches {23}, {27} and {2B}, and {37}.
    Inert,
}

/// Banks in cache order, the order of the INDEXED_CACHE fields.
const CACHE_ORDER: [DescriptorBank; 8] = [
    DescriptorBank::Es,
    DescriptorBank::Cs,
    DescriptorBank::Ss,
    DescriptorBank::Ds,
    DescriptorBank::GlobalTable,
    DescriptorBank::LocalTable,
    DescriptorBank::InterruptTable,
    DescriptorBank::TaskState,
];
/// Fields of a bank in INDEXED_CACHE order.
const CACHE_PARTS: [CachePart; 3] = [CachePart::Lower, CachePart::Upper, CachePart::Limit];
/// Count register value of the first INDEXED_CACHE field, ES.LOWER. The field number is this
/// value minus the count.
const FIRST_INDEXED_CACHE_COUNT: u16 = 0x17;

/// Returns the descriptor privilege level of an access rights byte.
pub(super) fn descriptor_privilege(access_rights: u8) -> u8 {
    (access_rights >> PRIVILEGE_SHIFT) & PRIVILEGE_MASK
}

impl Intel286 {
    /// SELECT: latches a bank value.
    pub(super) fn select_bank(&mut self, value: u8) {
        self.protection.selected_bank = value;
    }

    /// SELECT SEGMENT: latches the number of the segment register the instruction names.
    pub(super) fn select_segment_operand_bank(&mut self) {
        self.protection.selected_bank = self.current.segment_operand.index() as u8;
    }

    /// Returns the cache of a bank.
    pub(super) fn cache(&self, bank: DescriptorBank) -> &DescriptorCache {
        match bank {
            DescriptorBank::NewStack => &self.registers.new_stack,
            _ => &self.registers.caches[bank.index()],
        }
    }

    /// Returns the cache of a bank for a write.
    fn cache_mut(&mut self, bank: DescriptorBank) -> &mut DescriptorCache {
        match bank {
            DescriptorBank::NewStack => &mut self.registers.new_stack,
            _ => &mut self.registers.caches[bank.index()],
        }
    }

    /// COMMIT_STACK: copies the new stack cache into the SS cache (assumed).
    pub(super) fn commit_new_stack(&mut self) {
        self.registers.caches[DescriptorBank::Ss.index()] = self.registers.new_stack;
    }

    /// Returns the bank of the SELECT latch. A latch without a known bank stops the core.
    pub(super) fn selected_bank(&mut self) -> Option<DescriptorBank> {
        let bank = SELECT_LATCH_BANKS
            .get(usize::from(self.protection.selected_bank))
            .copied()
            .flatten();
        if bank.is_none() {
            self.unimplemented(UnimplementedPath::SelectedBank);
        }
        bank
    }

    /// Writes a descriptor cache field. In real mode the LOWER write of a segment register bank
    /// sets the base to the value times 16. Every other LOWER write replaces the base bits 15
    /// to 0. PE gates the base byte of an UPPER write of a segment register bank, and the access
    /// rights are written in both modes (assumed). The CS base of RESET then keeps FF0000 of
    /// [HRM87] Table 3-6 p.3-66. INDEXED_CACHE writes take the raw value in both modes.
    pub(super) fn write_descriptor(&mut self, field: DescriptorField, value: u16) {
        let (bank, part, raw) = match field {
            DescriptorField::Bank(bank, part) => (bank, part, false),
            DescriptorField::Selected(part) => match self.selected_bank() {
                Some(bank) => (bank, part, false),
                None => return,
            },
            DescriptorField::SegmentOperand => (
                DescriptorBank::of_segment(self.current.segment_operand),
                CachePart::Lower,
                false,
            ),
            DescriptorField::IndexedCache => match self.indexed_cache_field() {
                Some((bank, part)) => (bank, part, true),
                None => return,
            },
            DescriptorField::Inert => return,
        };
        let real_mode_segment = bank.is_segment() && !self.protected_mode() && !raw;
        let cache = self.cache_mut(bank);
        match part {
            CachePart::Lower if real_mode_segment => {
                cache.base = u32::from(value) << REAL_MODE_BASE_SHIFT;
            }
            CachePart::Lower => cache.base = (cache.base & !BASE_LOW_MASK) | u32::from(value),
            CachePart::Upper => {
                if !real_mode_segment {
                    cache.base =
                        (cache.base & BASE_LOW_MASK) | (u32::from(value & 0xFF) << BASE_HIGH_SHIFT);
                }
                if !bank.without_access_rights() {
                    cache.access_rights = (value >> 8) as u8;
                }
            }
            CachePart::Limit => cache.limit = value,
        }
    }

    /// Returns a cache field.
    fn read_cache_field(&self, bank: DescriptorBank, part: CachePart) -> u16 {
        let cache = self.cache(bank);
        match part {
            CachePart::Lower => cache.base as u16,
            CachePart::Upper if bank.without_access_rights() => {
                ((cache.base >> BASE_HIGH_SHIFT) as u16 & 0xFF) | TABLE_REGISTER_UPPER_HIGH_BYTE
            }
            CachePart::Upper => {
                ((cache.base >> BASE_HIGH_SHIFT) as u16 & 0xFF)
                    | (u16::from(cache.access_rights) << 8)
            }
            CachePart::Limit => cache.limit,
        }
    }

    /// BIU_READ of a cache field: copies it into BIU_DATA.
    pub(super) fn read_bank_field(&mut self, bank: DescriptorBank, part: CachePart) {
        self.registers.bus_unit_data = self.read_cache_field(bank, part);
    }

    /// BIU_READ INDEXED_CACHE: copies the cache field that the count register names into
    /// BIU_DATA.
    pub(super) fn read_indexed_cache_field(&mut self) {
        if let Some((bank, part)) = self.indexed_cache_field() {
            self.registers.bus_unit_data = self.read_cache_field(bank, part);
        }
    }

    /// Returns the bank and the field that the count register names for INDEXED_CACHE. A count
    /// beyond the first field stops the core and gives None.
    fn indexed_cache_field(&mut self) -> Option<(DescriptorBank, CachePart)> {
        let count = self.registers.count_temporary;
        if count > FIRST_INDEXED_CACHE_COUNT {
            self.unimplemented(UnimplementedPath::IndexedCacheCount);
            return None;
        }
        let field = usize::from(FIRST_INDEXED_CACHE_COUNT - count);
        Some((
            CACHE_ORDER[field / CACHE_PARTS.len()],
            CACHE_PARTS[field % CACHE_PARTS.len()],
        ))
    }

    /// BIU_READ of a field of the bank of the SELECT latch: copies it into BIU_DATA.
    pub(super) fn read_selected_field(&mut self, part: CachePart) {
        if let Some(bank) = self.selected_bank() {
            self.registers.bus_unit_data = self.read_cache_field(bank, part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intel286::tests::{HALT, RamHost, program, real_mode_state, run_state};

    /// LGDT [0200].
    const LOAD_GLOBAL_TABLE: [u8; 5] = [0x0F, 0x01, 0x16, 0x00, 0x02];
    /// LIDT [0210].
    const LOAD_INTERRUPT_TABLE: [u8; 5] = [0x0F, 0x01, 0x1E, 0x10, 0x02];
    /// SGDT [0220].
    const STORE_GLOBAL_TABLE: [u8; 5] = [0x0F, 0x01, 0x06, 0x20, 0x02];
    /// SIDT [0230].
    const STORE_INTERRUPT_TABLE: [u8; 5] = [0x0F, 0x01, 0x0E, 0x30, 0x02];
    /// Table operand of LGDT: limit 0017, base 123456 and the unused byte 5A.
    const GLOBAL_TABLE_OPERAND: [u8; 6] = [0x17, 0x00, 0x56, 0x34, 0x12, 0x5A];
    /// Table operand of LIDT: limit 07FF, base 0A1000 and the unused byte 5A.
    const INTERRUPT_TABLE_OPERAND: [u8; 6] = [0xFF, 0x07, 0x00, 0x10, 0x0A, 0x5A];

    #[test]
    fn table_registers_load_from_and_store_to_memory() {
        let code = program(&[
            &LOAD_GLOBAL_TABLE,
            &LOAD_INTERRUPT_TABLE,
            &STORE_GLOBAL_TABLE,
            &STORE_INTERRUPT_TABLE,
            &[HALT],
        ]);
        let mut host = RamHost::new(&code);
        host.memory[0x200..0x206].copy_from_slice(&GLOBAL_TABLE_OPERAND);
        host.memory[0x210..0x216].copy_from_slice(&INTERRUPT_TABLE_OPERAND);
        let cpu = run_state(&mut host, &real_mode_state());
        assert_eq!(cpu.stop_reason(), None);
        assert!(cpu.halted());
        let global = cpu.registers.caches[DescriptorBank::GlobalTable.index()];
        assert_eq!((global.base, global.limit), (0x12_3456, 0x0017));
        let interrupt = cpu.registers.caches[DescriptorBank::InterruptTable.index()];
        assert_eq!((interrupt.base, interrupt.limit), (0x0A_1000, 0x07FF));
        assert_eq!(
            host.memory[0x220..0x226],
            [0x17, 0x00, 0x56, 0x34, 0x12, 0xFF]
        );
        assert_eq!(
            host.memory[0x230..0x236],
            [0xFF, 0x07, 0x00, 0x10, 0x0A, 0xFF]
        );
    }

    #[test]
    fn upper_holds_the_high_base_byte_and_the_access_rights() {
        let mut cpu = Intel286::new();
        cpu.write_descriptor(
            DescriptorField::Bank(DescriptorBank::TaskState, CachePart::Lower),
            0x5678,
        );
        cpu.write_descriptor(
            DescriptorField::Bank(DescriptorBank::TaskState, CachePart::Upper),
            0x8134,
        );
        let cache = cpu.registers.caches[DescriptorBank::TaskState.index()];
        assert_eq!(cache.base, 0x34_5678);
        assert_eq!(cache.access_rights, 0x81);
        assert_eq!(
            cpu.read_cache_field(DescriptorBank::TaskState, CachePart::Upper),
            0x8134
        );
    }

    #[test]
    fn table_register_upper_has_no_access_rights_byte() {
        let mut cpu = Intel286::new();
        for bank in [DescriptorBank::GlobalTable, DescriptorBank::InterruptTable] {
            cpu.write_descriptor(DescriptorField::Bank(bank, CachePart::Upper), 0x5A12);
            let cache = cpu.registers.caches[bank.index()];
            assert_eq!(cache.base, 0x12_0000);
            assert_eq!(cache.access_rights, 0);
            assert_eq!(cpu.read_cache_field(bank, CachePart::Upper), 0xFF12);
        }
    }

    #[test]
    fn lower_of_a_segment_bank_follows_the_mode() {
        let mut cpu = Intel286::new();
        let field = DescriptorField::Bank(DescriptorBank::Ds, CachePart::Lower);
        cpu.write_descriptor(field, 0x1234);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::Ds.index()].base,
            0x1_2340
        );
        cpu.registers.machine_status = 1;
        cpu.write_descriptor(
            DescriptorField::Bank(DescriptorBank::Ds, CachePart::Upper),
            0x0012,
        );
        cpu.write_descriptor(field, 0x3456);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::Ds.index()].base,
            0x12_3456
        );
    }

    #[test]
    fn real_mode_upper_of_a_segment_bank_keeps_the_base() {
        let mut cpu = Intel286::new();
        cpu.registers.caches[DescriptorBank::Cs.index()].base = 0xFF_0000;
        cpu.write_descriptor(
            DescriptorField::Bank(DescriptorBank::Cs, CachePart::Upper),
            0xF000,
        );
        let cache = cpu.registers.caches[DescriptorBank::Cs.index()];
        assert_eq!((cache.base, cache.access_rights), (0xFF_0000, 0xF0));
    }

    #[test]
    fn selected_field_uses_the_select_latch() {
        let mut cpu = Intel286::new();
        cpu.select_bank(0x06);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Limit), 0x03FF);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::InterruptTable.index()].limit,
            0x03FF
        );
        cpu.select_bank(0x0C);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Limit), 0x1FFF);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::Cs.index()].limit,
            0x1FFF
        );
        cpu.read_selected_field(CachePart::Limit);
        assert_eq!(cpu.registers.bus_unit_data, 0x1FFF);
        assert_eq!(cpu.stop_reason(), None);
    }

    #[test]
    fn new_stack_bank_commits_to_ss() {
        let mut cpu = Intel286::new();
        cpu.registers.machine_status = 1;
        cpu.select_bank(0x0E);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Upper), 0x9312);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Lower), 0x3400);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Limit), 0x0FFF);
        let stack = DescriptorCache {
            base: 0x12_3400,
            limit: 0x0FFF,
            access_rights: 0x93,
        };
        assert_eq!(cpu.registers.new_stack, stack);
        assert_ne!(cpu.registers.caches[DescriptorBank::Ss.index()], stack);
        cpu.commit_new_stack();
        assert_eq!(cpu.registers.caches[DescriptorBank::Ss.index()], stack);
    }

    #[test]
    fn task_link_select_writes_the_tr_cache() {
        let mut cpu = Intel286::new();
        cpu.select_bank(0x08);
        cpu.write_descriptor(DescriptorField::Selected(CachePart::Limit), 0x002B);
        assert_eq!(
            cpu.registers.caches[DescriptorBank::TaskState.index()].limit,
            0x002B
        );
        assert_eq!(cpu.stop_reason(), None);
    }

    #[test]
    fn select_latch_without_a_known_cache_stops_the_core() {
        let mut cpu = Intel286::new();
        cpu.select_bank(0x0B);
        cpu.read_selected_field(CachePart::Lower);
        assert!(cpu.stop_reason().is_some());
    }
}
