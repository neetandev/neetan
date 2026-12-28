//! Bus, T-state, microcode field and register state types shared by the core and its host.

save_state::runtime_state_enum! {
    /// Kind of a bus cycle, encoded as the COD/INTA, M/IO, S1 and S0 pins from bit 3 to bit 0.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum BusStatus {
        /// Interrupt acknowledge cycle.
        InterruptAcknowledge = 0x0,
        /// Halt cycle (A1 high) or shutdown cycle (A1 low).
        HaltOrShutdown = 0x4,
        /// Memory data read cycle.
        MemoryRead = 0x5,
        /// Memory data write cycle.
        MemoryWrite = 0x6,
        /// I/O read cycle.
        IoRead = 0x9,
        /// I/O write cycle.
        IoWrite = 0xA,
        /// Code fetch cycle.
        CodeRead = 0xD,
    }
}

impl BusStatus {
    /// Returns the level of the COD/INTA, M/IO, S1 and S0 pins in bits 3 to 0.
    pub const fn pins(self) -> u8 {
        self as u8
    }

    /// Returns true for a cycle that writes data.
    pub const fn is_write(self) -> bool {
        matches!(self, Self::MemoryWrite | Self::IoWrite)
    }

    /// Returns true for a cycle that reads data.
    pub const fn is_read(self) -> bool {
        matches!(
            self,
            Self::MemoryRead | Self::IoRead | Self::CodeRead | Self::InterruptAcknowledge
        )
    }
}

save_state::runtime_state_enum! {
    /// Bus state of the processor in one clock.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum TState {
        /// Idle clock without a bus cycle.
        Ti = 0,
        /// Status clock, the first clock of a bus cycle.
        Ts = 1,
        /// Command clock. The Tc that samples READY# active transfers the data, an earlier Tc
        /// is a wait state.
        Tc = 2,
        /// Hold clock: the bus is released to another master and HLDA is high.
        Th = 3,
    }
}

save_state::runtime_state_enum! {
    /// One of the six fields of a microword.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
    #[repr(u8)]
    pub enum Field {
        /// M-bus destination selector, 6 bits.
        MDestination = 0,
        /// M-bus source selector, 6 bits.
        MSource = 1,
        /// R-bus selector, 6 bits.
        RSelect = 2,
        /// Control field, 5 bits.
        Control = 3,
        /// ALU or jump function, 7 bits.
        AluJump = 4,
        /// Bus control field, 5 bits.
        BusControl = 5,
    }
}

impl Field {
    /// All fields in microword order.
    pub const ALL: [Field; 6] = [
        Field::MDestination,
        Field::MSource,
        Field::RSelect,
        Field::Control,
        Field::AluJump,
        Field::BusControl,
    ];

    /// Returns the short name of the field.
    pub const fn name(self) -> &'static str {
        match self {
            Field::MDestination => "MD",
            Field::MSource => "MS",
            Field::RSelect => "RS",
            Field::Control => "CT",
            Field::AluJump => "AJ",
            Field::BusControl => "BC",
        }
    }
}

/// Number of fields of a microword.
const FIELD_COUNT: usize = 6;

save_state::runtime_state! {
    /// Microword with field values that have no semantic in the generator tables.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct UnknownWord {
        /// Microcode address of the word.
        pub address: u16,
        /// Unknown field values, the first `count` entries are valid.
        values: [(Field, u8); FIELD_COUNT],
        /// Number of valid entries in `values`.
        count: u8,
    }
}

impl UnknownWord {
    /// Creates the record of a word from up to six unknown field values.
    pub(crate) fn new(address: u16, unknown: &[(Field, u8)]) -> Self {
        let mut values = [(Field::MDestination, 0); 6];
        let count = unknown.len().min(values.len());
        values[..count].copy_from_slice(&unknown[..count]);
        Self {
            address,
            values,
            count: count as u8,
        }
    }

    /// Returns the unknown field values of the word.
    pub fn values(&self) -> &[(Field, u8)] {
        &self.values[..usize::from(self.count)]
    }

    /// Returns true when the count of valid entries fits the entries.
    pub(crate) fn is_valid(&self) -> bool {
        usize::from(self.count) <= FIELD_COUNT
    }
}

save_state::runtime_state_enum! {
    /// Path of the core without an implementation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum UnimplementedPath {
        /// A register operand of an instruction class outside the decode rules.
        RegisterOperand = 0,
        /// More completed reads than the read queue holds.
        ReadQueueOverflow = 1,
        /// INDEXED_REG with a count beyond X0.
        IndexedRegisterCount = 2,
        /// A protection test redirect while a redirect waits.
        RedirectWhileRedirectWaits = 3,
        /// An instruction unit state without a decode rule.
        InstructionUnitState = 4,
        /// A prefix byte without a decode rule.
        PrefixByte = 5,
        /// A protection test term on an input without a meaning.
        ProtectionTestInput = 6,
        /// A cache access through a SELECT bank without a known cache.
        SelectedBank = 7,
        /// INDEXED_CACHE with a count beyond the first field.
        IndexedCacheCount = 8,
        /// A microcode address outside the ROM.
        MicrocodeAddress = 9,
    }
}

impl UnimplementedPath {
    /// Returns the description of the path.
    pub const fn description(self) -> &'static str {
        match self {
            Self::RegisterOperand => "register operand without a decode rule",
            Self::ReadQueueOverflow => "more completed reads than the read queue holds",
            Self::IndexedRegisterCount => "INDEXED_REG with a count beyond X0",
            Self::RedirectWhileRedirectWaits => "protection test redirect while a redirect waits",
            Self::InstructionUnitState => "instruction unit state without a decode rule",
            Self::PrefixByte => "prefix byte without a decode rule",
            Self::ProtectionTestInput => "protection test term on an input without a meaning",
            Self::SelectedBank => "cache access through a SELECT bank without a known cache",
            Self::IndexedCacheCount => "INDEXED_CACHE with a count beyond the first field",
            Self::MicrocodeAddress => "microcode address outside the ROM",
        }
    }
}

impl core::fmt::Display for UnimplementedPath {
    /// Writes the description of the path.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(self.description())
    }
}

/// Reason why the core stopped executing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The execution unit reached a microword with unknown field values.
    UnknownFieldValues(UnknownWord),
    /// The core reached a path that it does not implement.
    Unimplemented(UnimplementedPath),
}

/// Save state tag of `StopReason::UnknownFieldValues`.
const UNKNOWN_FIELD_VALUES_TAG: u32 = 0;
/// Save state tag of `StopReason::Unimplemented`.
const UNIMPLEMENTED_TAG: u32 = 1;

impl save_state::StateEncode for StopReason {
    /// Writes the tag of the variant and its value.
    fn encode_state(&self, output: &mut alloc::vec::Vec<u8>) {
        match self {
            Self::UnknownFieldValues(word) => {
                UNKNOWN_FIELD_VALUES_TAG.encode_state(output);
                word.encode_state(output);
            }
            Self::Unimplemented(path) => {
                UNIMPLEMENTED_TAG.encode_state(output);
                path.encode_state(output);
            }
        }
    }
}

impl save_state::StateDecode for StopReason {
    /// Reads the tag of the variant and its value.
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match u32::decode_state(decoder)? {
            UNKNOWN_FIELD_VALUES_TAG => Ok(Self::UnknownFieldValues(UnknownWord::decode_state(
                decoder,
            )?)),
            UNIMPLEMENTED_TAG => Ok(Self::Unimplemented(UnimplementedPath::decode_state(
                decoder,
            )?)),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

/// Number of descriptor cache banks.
pub const CACHE_BANK_COUNT: usize = 8;

/// Index of the ES cache in `CpuState::caches`.
pub const ES_CACHE: usize = 0;
/// Index of the CS cache in `CpuState::caches`.
pub const CS_CACHE: usize = 1;
/// Index of the SS cache in `CpuState::caches`.
pub const SS_CACHE: usize = 2;
/// Index of the DS cache in `CpuState::caches`.
pub const DS_CACHE: usize = 3;
/// Index of the global descriptor table register in `CpuState::caches`.
pub const GDTR_CACHE: usize = 4;
/// Index of the local descriptor table register in `CpuState::caches`.
pub const LDTR_CACHE: usize = 5;
/// Index of the interrupt descriptor table register in `CpuState::caches`.
pub const IDTR_CACHE: usize = 6;
/// Index of the task register in `CpuState::caches`.
pub const TR_CACHE: usize = 7;

/// Limit of a real mode segment and of the interrupt table in the reset state. Reset word 00E
/// and [HRM87] Table 3-6 p.3-66 give this value, and [HAR] p.16 gives 03FF for the interrupt
/// table.
const REAL_MODE_LIMIT: u16 = 0xFFFF;

/// Access rights of a real mode segment: present, privilege level 0, writable data, accessed.
/// [HRM87] p.3-65 gives valid segments with privilege level 0 after reset, the type is assumed.
pub(crate) const REAL_MODE_ACCESS_RIGHTS: u8 = 0x93;

save_state::runtime_state! {
    /// Descriptor cache of a segment register or a table register.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct DescriptorCache {
        /// 24-bit base address.
        pub base: u32,
        /// Limit.
        pub limit: u16,
        /// Access rights byte of the descriptor.
        pub access_rights: u8,
    }
}

/// Register state of the processor at an instruction boundary: the architectural registers,
/// the descriptor caches, the internal registers and the latches of the protection test unit.
/// `Intel286::load_state` restarts at an instruction start and rebuilds the SIGMA flags from the
/// SIGMA value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuState {
    /// Accumulator.
    pub ax: u16,
    /// Count register.
    pub cx: u16,
    /// Data register.
    pub dx: u16,
    /// Base register.
    pub bx: u16,
    /// Stack pointer.
    pub sp: u16,
    /// Base pointer.
    pub bp: u16,
    /// Source index.
    pub si: u16,
    /// Destination index.
    pub di: u16,
    /// Extra segment selector.
    pub es: u16,
    /// Code segment selector.
    pub cs: u16,
    /// Stack segment selector.
    pub ss: u16,
    /// Data segment selector.
    pub ds: u16,
    /// Offset of the next instruction to execute.
    pub ip: u16,
    /// Flags register.
    pub flags: u16,
    /// Machine status word.
    pub msw: u16,
    /// Local descriptor table selector.
    pub ldtr: u16,
    /// Task register selector.
    pub tr: u16,
    /// Descriptor caches in the order ES, CS, SS, DS, GDTR, LDTR, IDTR and TR.
    pub caches: [DescriptorCache; CACHE_BANK_COUNT],
    /// Current privilege level.
    pub cpl: u8,
    /// Internal registers X0 to X9.
    pub internal: [u16; 10],
    /// Result of the last ALU operation (SIGMA).
    pub sigma: u16,
    /// Selector latch of the protection test unit.
    pub selector_latch: u16,
    /// Test class of the last PTSAV word.
    pub test_class: u8,
    /// Value of the SELECT latch: a bank index of `caches` or the RS value of a bank without a
    /// known cache.
    pub selected_bank: u8,
    /// True when the exception entry pushes the error code in X4.
    pub error_code_flag: bool,
}

impl CpuState {
    /// Returns the state with the descriptor caches of real mode. A segment register cache
    /// holds the selector times 16 as its base, the limit FFFF and the access rights 93. The
    /// interrupt table has the base 0 and the limit FFFF.
    pub fn with_real_mode_caches(mut self) -> Self {
        for (index, selector) in [self.es, self.cs, self.ss, self.ds].into_iter().enumerate() {
            self.caches[index] = DescriptorCache {
                base: u32::from(selector) << 4,
                limit: REAL_MODE_LIMIT,
                access_rights: REAL_MODE_ACCESS_RIGHTS,
            };
        }
        self.caches[IDTR_CACHE] = DescriptorCache {
            base: 0,
            limit: REAL_MODE_LIMIT,
            access_rights: 0,
        };
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_mode_caches_follow_the_selectors() {
        let state = CpuState {
            cs: 0xF000,
            ds: 0x1234,
            ..CpuState::default()
        }
        .with_real_mode_caches();
        assert_eq!(state.caches[CS_CACHE].base, 0xF0000);
        assert_eq!(state.caches[DS_CACHE].base, 0x12340);
        assert_eq!(state.caches[ES_CACHE].limit, 0xFFFF);
        assert_eq!(state.caches[IDTR_CACHE].limit, 0xFFFF);
        assert_eq!(state.caches[GDTR_CACHE], DescriptorCache::default());
    }
}
