//! Core library for commonly used functionality and traits.
//!
//! Defines the fundamental [`Bus`] and [`Cpu`] traits that all machine model
//! implementations must satisfy, across every emulated family. The traits are designed for static
//! dispatch: each concrete machine model wires its specific CPU and bus types
//! together at compile time.

#![warn(missing_docs)]
#![deny(unsafe_code)]
#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;

#[cfg(feature = "std")]
use alloc::string::ToString;
use alloc::{boxed::Box, format, string::String};

#[cfg(test)]
use test_support::allocation::CountingAllocator;

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[cfg(feature = "std")]
pub mod atomic_file;
mod automation;
pub mod cd_sector;
pub mod display;
mod dos;
mod drive_activity;
pub mod error;
pub mod input;
pub mod inspect;
mod jis;
#[cfg(feature = "std")]
pub mod log;
#[cfg(any(test, feature = "std"))]
pub mod mailbox;
mod scheduler;
#[cfg(any(test, feature = "std"))]
pub mod temporary;
mod text_extractor;
mod trace;
#[cfg(feature = "std")]
pub mod tracing;

pub use automation::{
    AutomatedMachine, AutomationDescriptor, AutomationDriver, AutomationTimebase,
    AutomationTimeline, InputCapabilities, RunOutcome, RunRequest, RunTarget, StopReason,
    TraceActionCatalog, TraceCatalog, TraceDeviceCatalog, TraceFieldDescriptor, TraceFieldType,
    TraceProviderCatalog, drive_automation, trace_action, trace_field, trace_field_range,
};
pub use display::{FramebufferVa, HighResCursor, LineCount, LineDoubling, TownsLayer};
pub use dos::{
    AudioChannelInfo, CdAudioState, CdAudioStatus, CdromIo, CdromTrackInfo, CdromTrackType,
    ConsoleIo, CpuAccess, CpuRegisterAccess, CursorAccess, DiskIo, DriveIo, HardwareCursorState,
    MemoryAccess,
};
pub use drive_activity::{DriveAccessFlag, DriveActivity};
pub use error::{Context, ContextError, Error, OptionContext, Result, StringError};
pub use input::HostKey;
pub use inspect::{
    AddressSpaceClass, AddressSpaceDescriptor, AddressSpaceList, ByteOrder, DescriptorTableReading,
    InspectError, MachineInspector, ProcessorDescriptor, ProcessorList, ProtectedModeState,
    RegisterDescriptor, RegisterReading, SegmentReading, TextCell, TextSurfaceInfo,
    TextSurfaceInspector, TextSurfaceList,
};
pub use jis::{
    JisChar, char_to_jis, is_shift_jis_lead_byte, is_shift_jis_trail_byte, jis_slice_to_string,
    jis_to_char, jis_to_shift_jis, shift_jis_pair_to_jis, shift_jis_to_string, str_to_jis,
};
pub use save_state::{MachineStateBlob, SaveStateError};
pub use scheduler::{ScheduledEventIndex, SchedulerState};
pub use text_extractor::TextExtractor;
pub use trace::{
    NoTrace, OwnedTraceCall, OwnedTraceDeviceEvent, OwnedTraceEvent, OwnedTraceField,
    OwnedTraceValue, ProcessorSnapshot, TRACE_SCHEMA_VERSION, TraceAccess, TraceAccessKind,
    TraceAccessWidth, TraceAddressSpace, TraceAddressSpaceClass, TraceCall, TraceCallInterface,
    TraceCallPhase, TraceContext, TraceDeviceEvent, TraceEvent, TraceEventClass, TraceEventKey,
    TraceField, TraceInterest, TraceInterrupt, TraceInterruptAction, TraceInterruptKind,
    TracePresentation, TraceRate, TraceSink, TraceValue, trace_clock, trace_id, trace_source,
};

/// Host wall-clock date and time supplied to emulated real-time clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostDateTime {
    /// Full Gregorian year.
    pub year: u16,
    /// Month number, from 1 through 12.
    pub month: u8,
    /// Day of month, from 1 through 31.
    pub day: u8,
    /// Day of week, where Sunday is zero.
    pub day_of_week: u8,
    /// Hour, from 0 through 23.
    pub hour: u8,
    /// Minute, from 0 through 59.
    pub minute: u8,
    /// Second, from 0 through 59.
    pub second: u8,
}

impl HostDateTime {
    /// Returns the PC-style BCD representation used by several machine RTCs.
    pub const fn to_bcd_bytes(self) -> [u8; 6] {
        [
            to_bcd((self.year % 100) as u8),
            (self.month << 4) | self.day_of_week,
            to_bcd(self.day),
            to_bcd(self.hour),
            to_bcd(self.minute),
            to_bcd(self.second),
        ]
    }
}

/// Source of the current host date and time for emulated real-time clocks.
///
/// Replaces the former bare function pointer so a fixed, cloneable source can
/// be shared across executor threads by the automation frontend.
pub trait HostDateTimeSource {
    /// Returns the current host date and time.
    fn now(&self) -> HostDateTime;
}

/// Cloneable host date-time source shared across threads.
pub type SharedHostDateTimeSource = alloc::sync::Arc<dyn HostDateTimeSource + Send + Sync>;

/// Host date-time source backed by the system wall clock.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemHostDateTime;

#[cfg(feature = "std")]
impl HostDateTimeSource for SystemHostDateTime {
    fn now(&self) -> HostDateTime {
        default_host_date_time()
    }
}

/// Returns a shared host date-time source backed by the system wall clock.
#[cfg(feature = "std")]
pub fn default_host_date_time_source() -> SharedHostDateTimeSource {
    alloc::sync::Arc::new(SystemHostDateTime)
}

/// Host date-time source that always returns a fixed value.
///
/// Used by the automation frontend for deterministic guest RTC time and by
/// tests that need a stable clock.
#[derive(Debug, Clone, Copy)]
pub struct FixedHostDateTime(pub HostDateTime);

impl HostDateTimeSource for FixedHostDateTime {
    fn now(&self) -> HostDateTime {
        self.0
    }
}

/// Converts a decimal value below one hundred to packed BCD.
pub const fn to_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

/// Returns the current UTC date and time for machine RTC defaults.
#[cfg(feature = "std")]
pub fn default_host_date_time() -> HostDateTime {
    use std::time::SystemTime;

    let seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    HostDateTime::from_unix_seconds(seconds)
}

/// Returns whether `year` is a Gregorian leap year.
const fn is_leap_year(year: u16) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

/// Returns the number of days in `month` (1 through 12) of `year`.
pub const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl HostDateTime {
    /// Converts seconds since 1970-01-01 00:00:00 into a date and time.
    pub const fn from_unix_seconds(seconds: u64) -> Self {
        let days = seconds / 86_400;
        let time_of_day = seconds % 86_400;
        let mut year = 1970u16;
        let mut remaining = days;
        loop {
            let year_days = if is_leap_year(year) { 366 } else { 365 };
            if remaining < year_days {
                break;
            }
            remaining -= year_days;
            year += 1;
        }
        let mut month = 1u8;
        loop {
            let month_days = days_in_month(year, month) as u64;
            if remaining < month_days {
                break;
            }
            remaining -= month_days;
            month += 1;
        }
        Self {
            year,
            month,
            day: remaining as u8 + 1,
            day_of_week: ((days + 4) % 7) as u8,
            hour: (time_of_day / 3_600) as u8,
            minute: ((time_of_day % 3_600) / 60) as u8,
            second: (time_of_day % 60) as u8,
        }
    }

    /// Converts the date and time into seconds since 1970-01-01 00:00:00. A year
    /// before 1970 counts as 1970.
    pub const fn to_unix_seconds(self) -> u64 {
        let mut days = 0u64;
        let mut year = 1970u16;
        while year < self.year {
            days += if is_leap_year(year) { 366 } else { 365 };
            year += 1;
        }
        let mut month = 1u8;
        while month < self.month {
            days += days_in_month(self.year, month) as u64;
            month += 1;
        }
        days += self.day.saturating_sub(1) as u64;
        days * 86_400 + self.hour as u64 * 3_600 + self.minute as u64 * 60 + self.second as u64
    }
}

/// CPU generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CpuType {
    /// Intel 8086.
    I8086,
    /// NEC V30 (µPD70116).
    V30,
    /// Intel 80286.
    I286,
    /// Intel 80386.
    I386,
    /// Intel 80486DX.
    I486DX,
}

/// Single-bank BIOS ROM file size in bytes (96 KB).
///
/// Layout: a flat 96 KB image mapped at E8000-FFFFF.
pub const BIOS_ROM_SIZE_SINGLE_BANK: usize = 0x18000;

/// Dual-bank BIOS ROM file size in bytes (192 KB).
///
/// Layout: two 96 KB banks concatenated. Bank 0 is the ITF window
/// (upper 32 KB visible at F8000-FFFFF when ITF is selected); bank 1 is the
/// BIOS window (lower 64 KB always visible at E8000-F7FFF, full 96 KB
/// visible at E8000-FFFFF when BIOS is selected).
pub const BIOS_ROM_SIZE_DUAL_BANK: usize = 0x30000;
/// Size of the flash ROM of the PC-9821 (512 KB).
pub const BIOS_ROM_SIZE_FLASH: usize = 0x80000;

/// CPU operating mode.
///
/// Selects between low and high CPU clock speeds for machines that support
/// software-selectable CPU speeds. Machines with a fixed CPU clock ignore
/// this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CpuMode {
    /// Low-speed mode.
    Low,
    /// High-speed mode.
    #[default]
    High,
}

impl core::fmt::Display for CpuMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Low => f.write_str("low"),
            Self::High => f.write_str("high"),
        }
    }
}

impl core::str::FromStr for CpuMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "high" => Ok(Self::High),
            _ => Err(format!("unknown CPU mode '{s}', expected 'low' or 'high'")),
        }
    }
}

/// Boot device selection for the HLE bootstrap.
///
/// Shared across every machine family: each family maps the value onto the boot
/// order its own firmware exposes.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum BootDevice {
    /// Try all devices in standard order: FDD 0-1, CD-ROM, SASI HDD, IDE HDD, HLE DOS.
    #[default]
    Auto,
    /// Boot from FDD drive 0 only.
    Fdd1,
    /// Boot from FDD drive 1 only.
    Fdd2,
    /// Boot from HDD drive 0 (SASI or IDE depending on machine model).
    Hdd1,
    /// Boot from HDD drive 1 (SASI or IDE depending on machine model).
    Hdd2,
    /// Skip all disk boot attempts, go straight to HLE Neetan DOS.
    Dos,
}

impl core::fmt::Display for BootDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Fdd1 => f.write_str("fdd1"),
            Self::Fdd2 => f.write_str("fdd2"),
            Self::Hdd1 => f.write_str("hdd1"),
            Self::Hdd2 => f.write_str("hdd2"),
            Self::Dos => f.write_str("dos"),
        }
    }
}

impl core::str::FromStr for BootDevice {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "fdd1" => Ok(Self::Fdd1),
            "fdd2" => Ok(Self::Fdd2),
            "hdd1" => Ok(Self::Hdd1),
            "hdd2" => Ok(Self::Hdd2),
            "dos" => Ok(Self::Dos),
            _ => Err(format!(
                "unknown boot device '{s}', expected auto, fdd1, fdd2, hdd1, hdd2 or dos"
            )),
        }
    }
}

/// DOS version that the HLE DOS of the PC-98 emulates.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum HleDosVersion {
    /// NEC MS-DOS 3.1 (PS98-011).
    Dos310,
    /// NEC MS-DOS 6.20.
    #[default]
    Dos620,
}

impl core::fmt::Display for HleDosVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Dos310 => f.write_str("3.10"),
            Self::Dos620 => f.write_str("6.20"),
        }
    }
}

impl core::str::FromStr for HleDosVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "3.10" => Ok(Self::Dos310),
            "6.20" => Ok(Self::Dos620),
            _ => Err(format!("unknown DOS version '{s}', expected 3.10 or 6.20")),
        }
    }
}

/// PC-8801 memory wait compatibility switch. `Compatible` inserts the
/// additional real-hardware memory wait states; `Fast` omits them where the
/// hardware switch would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryWaitSwitch {
    /// Omit the optional memory wait states.
    Fast,
    /// Insert the real-hardware memory wait states.
    Compatible,
}

impl core::fmt::Display for MemoryWaitSwitch {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MemoryWaitSwitch::Fast => formatter.write_str("fast"),
            MemoryWaitSwitch::Compatible => formatter.write_str("compatible"),
        }
    }
}

impl core::str::FromStr for MemoryWaitSwitch {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.to_ascii_lowercase().as_str() {
            "fast" => Ok(MemoryWaitSwitch::Fast),
            "compatible" => Ok(MemoryWaitSwitch::Compatible),
            _ => Err(format!(
                "unknown PC-88 memory wait '{text}', expected fast or compatible"
            )),
        }
    }
}

/// PC-8801 8 MHz wait-state mode. `Fast` is the high-speed mode that omits the
/// extra 8 MHz wait state; `Compatible` keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EightMhzWaitMode {
    /// High-speed: omit the extra 8 MHz wait state.
    Fast,
    /// Keep the extra 8 MHz wait state.
    Compatible,
}

impl core::fmt::Display for EightMhzWaitMode {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EightMhzWaitMode::Fast => formatter.write_str("fast"),
            EightMhzWaitMode::Compatible => formatter.write_str("compatible"),
        }
    }
}

impl core::str::FromStr for EightMhzWaitMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.to_ascii_lowercase().as_str() {
            "fast" => Ok(EightMhzWaitMode::Fast),
            "compatible" => Ok(EightMhzWaitMode::Compatible),
            _ => Err(format!(
                "unknown PC-88 8 MHz wait '{text}', expected fast or compatible"
            )),
        }
    }
}

/// Display monitor timing.
///
/// Both the PC-8801 and the Sharp X1 turbo can drive a 15 kHz (200-line) monitor
/// or a 24 kHz (400-line) monitor. On the PC-88 this selects the horizontal scan
/// period; on the X1 it is reported through the turbo DIP switch so software knows
/// which monitor is attached and programs the CRTC accordingly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitorTiming {
    /// Follow the machine's default: on the PC-88 the software-selected line mode,
    /// on the X1 the 24 kHz (400-line) monitor so hi-res software works unaided.
    #[default]
    Auto,
    /// Force the 15 kHz (200-line) monitor.
    Fixed15kHz,
    /// Force the 24 kHz (400-line) monitor.
    Fixed24kHz,
}

impl core::fmt::Display for MonitorTiming {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Fixed15kHz => f.write_str("15k"),
            Self::Fixed24kHz => f.write_str("24k"),
        }
    }
}

impl core::str::FromStr for MonitorTiming {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "15k" | "15khz" => Ok(Self::Fixed15kHz),
            "24k" | "24khz" => Ok(Self::Fixed24kHz),
            _ => Err(format!(
                "unknown monitor timing '{s}', expected auto, 15k or 24k"
            )),
        }
    }
}

/// Beeper hardware architecture.
///
/// PC-98 models split into two families with very different beeper hardware,
/// per undoc98 `io_tcu.txt`:
///
/// * The PC-9801 first generation, E, F, and M use a fixed-frequency hardware
///   beeper gated by PPI Port C bit 3. PIT channel 1 on these machines is the
///   memory-refresh generator and writes to it must not change the audible
///   tone.
/// * PC-9801U, VM, and later use PIT channel 1 to drive a 1-bit DAC speaker,
///   so the beep frequency follows the PIT ch1 reload value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeeperKind {
    /// Fixed-frequency hardware beeper at `hz` Hz, gated by PPI Port C bit 3.
    Fixed {
        /// Beeper output frequency in Hz.
        hz: u32,
    },
    /// PIT channel 1 drives a 1-bit DAC speaker. Frequency follows PIT ch1.
    PitDriven,
}

/// PC-98 machine model.
///
/// Encodes the full hardware profile of a specific PC-98 variant:
/// CPU, clock rates, address space, graphics capabilities, and peripheral set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MachineModel {
    /// PC-9801F (8086, 5/8 MHz, basic µPD7220 only, 20-bit address space).
    PC9801F,
    /// PC-9801VM (V30, 8/10 MHz, GRCG v1, 20-bit address space, SASI built-in).
    PC9801VM,
    /// PC-9801VX (80286, 8/10 MHz, EGC, 24-bit address space, SASI built-in).
    PC9801VX,
    /// PC-9801RS (80386SX, 16 MHz, EGC, 32-bit address space, SASI built-in).
    PC9801RS,
    /// PC-9801RA (80386DX, 20 MHz, EGC, 32-bit address space, SASI built-in).
    PC9801RA,
    /// PC-9821AS (486DX, 33 MHz, PEGC, 32-bit address space, IDE built-in).
    PC9821AS,
    /// PC-9821AP (486DX2, 66 MHz, PEGC, 32-bit address space, IDE built-in).
    PC9821AP,
}

/// PIT clock of the 8 MHz lineage of the PC-9801VM in Hz: the nominal 1.9968 MHz plus the
/// 600 ppm against the RTC measured on a PC-9801VM2. The 5/10 MHz lineage runs at its nominal
/// clock.
const PC9801VM_8MHZ_LINEAGE_PIT_CLOCK_HZ: u32 = 1_997_998;

/// Nominal PIT clock of the 8 MHz lineage in Hz.
const PIT_CLOCK_8MHZ_LINEAGE_HZ: u32 = 1_996_800;

/// Nominal PIT clock of the 5/10 MHz lineage in Hz.
const PIT_CLOCK_5_10MHZ_LINEAGE_HZ: u32 = 2_457_600;

impl MachineModel {
    /// V30 (20-bit) address mask: 0xF_FFFF (1 MB).
    pub const ADDRESS_MASK_V30: u32 = 0xF_FFFF;
    /// i286 (24-bit) address mask: 0xFF_FFFF (16 MB).
    pub const ADDRESS_MASK_I286: u32 = 0xFF_FFFF;
    /// i386+ (32-bit) address mask: 0xFFFF_FFFF (4 GB).
    pub const ADDRESS_MASK_I386: u32 = 0xFFFF_FFFF;

    /// GRCG chip version 1 (PC-9801VM).
    pub const GRCG_CHIP_V1: u8 = 1;
    /// GRCG with EGC support (PC-9801VX and later).
    pub const GRCG_CHIP_EGC: u8 = 3;

    /// Returns the CPU generation for this machine model.
    pub const fn cpu_type(self) -> CpuType {
        match self {
            Self::PC9801F => CpuType::I8086,
            Self::PC9801VM => CpuType::V30,
            Self::PC9801VX => CpuType::I286,
            Self::PC9801RS | Self::PC9801RA => CpuType::I386,
            Self::PC9821AS | Self::PC9821AP => CpuType::I486DX,
        }
    }

    /// Returns the CPU clock frequency in Hz for the given CPU mode.
    ///
    /// The PC-9801F, VM and VX switch the clock lineage with the CPU mode. Their CPU runs at four
    /// PIT clocks of the lineage, and the PC-9801F at 5 MHz at two. Models with a single clock
    /// ignore `mode`.
    pub const fn cpu_clock_hz(self, mode: CpuMode) -> u32 {
        match self {
            Self::PC9801F => match mode {
                CpuMode::Low => PIT_CLOCK_5_10MHZ_LINEAGE_HZ * 2,
                CpuMode::High => PIT_CLOCK_8MHZ_LINEAGE_HZ * 4,
            },
            Self::PC9801VM => match mode {
                CpuMode::Low => PC9801VM_8MHZ_LINEAGE_PIT_CLOCK_HZ * 4,
                CpuMode::High => PIT_CLOCK_5_10MHZ_LINEAGE_HZ * 4,
            },
            Self::PC9801VX => match mode {
                CpuMode::Low => PIT_CLOCK_8MHZ_LINEAGE_HZ * 4,
                CpuMode::High => PIT_CLOCK_5_10MHZ_LINEAGE_HZ * 4,
            },
            Self::PC9801RS => 16_000_000,
            Self::PC9801RA => 20_000_000,
            Self::PC9821AS => 33_000_000,
            Self::PC9821AP => 66_000_000,
        }
    }

    /// Returns the nominal CPU clock in Hz for the given CPU mode, as the machine
    /// is sold and as the user sees it.
    ///
    /// Models with a single clock ignore `mode`.
    pub const fn nominal_cpu_clock_hz(self, mode: CpuMode) -> u32 {
        match self {
            Self::PC9801F => match mode {
                CpuMode::Low => 5_000_000,
                CpuMode::High => 8_000_000,
            },
            Self::PC9801VM | Self::PC9801VX => match mode {
                CpuMode::Low => 8_000_000,
                CpuMode::High => 10_000_000,
            },
            Self::PC9801RS => 16_000_000,
            Self::PC9801RA => 20_000_000,
            Self::PC9821AS => 33_000_000,
            Self::PC9821AP => 66_000_000,
        }
    }

    /// Returns the PIT clock frequency in Hz for the given CPU mode.
    ///
    /// The PIT clock follows the clock lineage of the CPU mode: 1.9968 MHz in the 8 MHz lineage
    /// and 2.4576 MHz in the 5/10 MHz lineage.
    pub const fn pit_clock_hz(self, mode: CpuMode) -> u32 {
        if !self.is_8mhz_pit_lineage(mode) {
            return PIT_CLOCK_5_10MHZ_LINEAGE_HZ;
        }
        match self {
            Self::PC9801VM => PC9801VM_8MHZ_LINEAGE_PIT_CLOCK_HZ,
            Self::PC9801F
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => PIT_CLOCK_8MHZ_LINEAGE_HZ,
        }
    }

    /// Returns whether this machine uses the 8 MHz PIT clock lineage in the given CPU mode.
    /// The PC-9801F runs at 5 MHz in Low mode and at 8 MHz in High mode, the PC-9801VM and VX
    /// at 8 MHz in Low mode and at 10 MHz in High mode.
    pub const fn is_8mhz_pit_lineage(self, mode: CpuMode) -> bool {
        match (self, mode) {
            (Self::PC9801F, CpuMode::Low) => false,
            (Self::PC9801F, CpuMode::High) => true,
            (Self::PC9801VM | Self::PC9801VX, CpuMode::Low) => true,
            (Self::PC9801VM | Self::PC9801VX, CpuMode::High) => false,
            (Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP, _) => true,
        }
    }

    /// Returns the beeper hardware architecture for this machine.
    ///
    /// See [`BeeperKind`] for the full split.
    pub const fn beeper_kind(self) -> BeeperKind {
        match self {
            Self::PC9801F => BeeperKind::Fixed { hz: 2400 },
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => BeeperKind::PitDriven,
        }
    }

    /// Returns whether this machine belongs to the PC-9821 family.
    pub fn is_pc9821(self) -> bool {
        self == Self::PC9821AS || self == Self::PC9821AP
    }

    /// Returns the CPU address mask for this machine.
    pub const fn address_mask(self) -> u32 {
        match self {
            Self::PC9801F | Self::PC9801VM => Self::ADDRESS_MASK_V30,
            Self::PC9801VX => Self::ADDRESS_MASK_I286,
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                Self::ADDRESS_MASK_I386
            }
        }
    }

    /// Returns whether this machine has the EGC graphics controller.
    pub const fn has_egc(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether this machine has the GRCG (Graphics Charger). The PC-9801F has none.
    pub const fn has_grcg(self) -> bool {
        match self {
            Self::PC9801F => false,
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => true,
        }
    }

    /// Returns the GRCG chip version for this machine.
    ///
    /// Returns 0 for machines without a GRCG.
    pub const fn grcg_chip_version(self) -> u8 {
        match self {
            Self::PC9801F => 0,
            Self::PC9801VM => Self::GRCG_CHIP_V1,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                Self::GRCG_CHIP_EGC
            }
        }
    }

    /// Returns whether this machine maps the CG window, the font pattern window at
    /// A4000h-A4FFFh. The PC-9801F decodes no memory there. The PC-9801VM has the window, as
    /// measured on a PC-9801VM2.
    pub const fn has_cg_window(self) -> bool {
        match self {
            Self::PC9801F => false,
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has 188 user-defined characters. The PC-9801F has 63.
    pub const fn has_188_user_defined_characters(self) -> bool {
        match self {
            Self::PC9801F => false,
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => true,
        }
    }

    /// Returns whether the BIOS of this machine reads DIP SW 2-8 to allow the graphics GDC at
    /// 5 MHz in 640x400. The PC-9801F and the PC-9801VM2 run the graphics GDC at 2.5 MHz only.
    pub const fn has_5mhz_graphics_gdc_switch(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether the whole character generator is RAM, from the PC-9801VX on. Every
    /// pattern of it is then writable through port A9h.
    pub const fn has_cg_ram(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether this machine supports NEC B-bank EMS.
    pub const fn has_b_bank_ems(self) -> bool {
        match self {
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
        }
    }

    /// Returns whether this machine has shadow RAM (E8000-FFFFF).
    pub const fn has_shadow_ram(self) -> bool {
        match self {
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
        }
    }

    /// Returns true for a machine whose emulated memory map shows the BIOS ROM window
    /// E8000-FFFFF also at FE8000-FFFFFF and at EE8000-EFFFFF. The PC-9801VX selects it: its
    /// 80286 fetches the first instruction after RESET at FFFFF0, and at EFFFF0 while A20 is
    /// masked.
    // TODO: The 386 and 486 cores reset with CS=FFFF and a base of FFFF0 on the 24-bit bus. The
    // hardware fetches the first instruction at the top of the address space. The reset of the
    // 386/486 core needs a cleanup to the hardware behavior, and then the RS, RA, AS and AP need
    // the ROM images at the top of their address space as well.
    pub const fn has_high_bios_rom_image(self) -> bool {
        match self {
            Self::PC9801VX => true,
            Self::PC9801F
            | Self::PC9801VM
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => false,
        }
    }

    /// Returns the default extended RAM size in bytes.
    pub const fn extended_ram_default_size(self) -> usize {
        match self {
            Self::PC9801F | Self::PC9801VM => 0,
            Self::PC9801VX => 0x400000,
            Self::PC9801RS | Self::PC9801RA => 0xC00000,
            Self::PC9821AS | Self::PC9821AP => 0xE00000,
        }
    }

    /// Returns whether this machine has a SASI hard disk controller.
    pub const fn has_sasi(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                true
            }
            Self::PC9821AS | Self::PC9821AP => false,
        }
    }

    /// Returns whether this machine has an IDE hard disk controller.
    pub const fn has_ide(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether the built-in floppy drives of this machine take 1.44 MB disks.
    pub const fn has_1440k_floppy_drives(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether the built-in floppy drives of this machine take 1 MB and 640 KB disks.
    /// The PC-9801F has separate drives for 1 MB and 640 KB.
    pub const fn has_dual_mode_floppy_drives(self) -> bool {
        match self {
            Self::PC9801F => false,
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine uses dual-bank BIOS ROM.
    pub const fn is_dual_bank_bios(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether the given BIOS ROM file size is valid for this machine.
    pub const fn is_valid_bios_rom_size(self, size: usize) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => {
                size == BIOS_ROM_SIZE_SINGLE_BANK || size == BIOS_ROM_SIZE_DUAL_BANK
            }
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => size == BIOS_ROM_SIZE_DUAL_BANK,
            Self::PC9821AS | Self::PC9821AP => {
                size == BIOS_ROM_SIZE_DUAL_BANK || size == BIOS_ROM_SIZE_FLASH
            }
        }
    }

    /// Returns the mask of the valid bits of the DMA bank registers (ports 21h, 23h, 25h and
    /// 27h). The 8086 and V30 machines decode A19-A16 (bits 3-0). The 80286 and later machines
    /// decode A23-A16 (bits 7-0).
    pub const fn dma_bank_mask(self) -> u8 {
        match self {
            Self::PC9801F | Self::PC9801VM => 0x0F,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                0xFF
            }
        }
    }

    /// Returns whether this machine has DMA extended page registers (A24-A31).
    pub const fn has_extended_dma(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has the protected memory registration port (0x0567).
    pub const fn has_protected_memory_register(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether this machine has the system status register (port 0xF0 read). The
    /// 80286 and later machines have it.
    pub const fn has_system_status_port(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Returns whether port 043Dh returns the cache hit status of the 486.
    pub const fn has_cache_status_port(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has the 386+ A20/NMI control port (0xF6).
    pub const fn has_a20_nmi_port(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has the keyboard that answers commands of the system.
    pub const fn has_command_keyboard(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine switches its display to 31.47 kHz with port 09A8h and the
    /// INT 18h AH=30h and AH=31h BIOS functions.
    pub const fn has_31khz_display(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has the PEGC 256-color packed pixel graphics controller.
    pub const fn has_pegc(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine supports the 16 MB system space (F00000-FFFFFF).
    pub const fn has_16mb_system_space(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX | Self::PC9801RS | Self::PC9801RA => {
                false
            }
            Self::PC9821AS | Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has a Software DIP Switch (SDIP).
    ///
    /// PC-9821 and late PC-9801 models (BA, BX, US, FA, FX, FS) replace
    /// physical DIP switches with battery-backed SDIP accessed via
    /// I/O ports 841Eh-8F1Eh. The PC-9821As holds its settings in the extended SDIP.
    pub const fn has_sdip(self) -> bool {
        match self {
            Self::PC9801F
            | Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS => false,
            Self::PC9821AP => true,
        }
    }

    /// Returns whether this machine has the extended SDIP at I/O ports 0468h-046Ch.
    pub const fn has_extended_sdip(self) -> bool {
        match self {
            Self::PC9801F
            | Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AP => false,
            Self::PC9821AS => true,
        }
    }

    /// Returns whether this machine has the 320KB FDD PPI host interface.
    pub const fn has_fdd320_ppi(self) -> bool {
        match self {
            Self::PC9801F => true,
            Self::PC9801VM
            | Self::PC9801VX
            | Self::PC9801RS
            | Self::PC9801RA
            | Self::PC9821AS
            | Self::PC9821AP => false,
        }
    }

    /// Whether this machine supports EMS expanded memory.
    pub const fn ems_compatible(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Whether this machine supports XMS extended memory.
    pub const fn xms_compatible(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM => false,
            Self::PC9801VX | Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => {
                true
            }
        }
    }

    /// Whether this machine supports 32-bit XMS super functions (0x88-0x8F).
    pub const fn xms_32_compatible(self) -> bool {
        match self {
            Self::PC9801F | Self::PC9801VM | Self::PC9801VX => false,
            Self::PC9801RS | Self::PC9801RA | Self::PC9821AS | Self::PC9821AP => true,
        }
    }
}

impl core::fmt::Display for MachineModel {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::PC9801F => f.write_str("PC9801F"),
            Self::PC9801VM => f.write_str("PC9801VM"),
            Self::PC9801VX => f.write_str("PC9801VX"),
            Self::PC9801RS => f.write_str("PC9801RS"),
            Self::PC9801RA => f.write_str("PC9801RA"),
            Self::PC9821AS => f.write_str("PC9821AS"),
            Self::PC9821AP => f.write_str("PC9821AP"),
        }
    }
}

impl core::str::FromStr for MachineModel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_uppercase().as_str() {
            "PC9801F" => Ok(Self::PC9801F),
            "PC9801VM" => Ok(Self::PC9801VM),
            "PC9801VX" => Ok(Self::PC9801VX),
            "PC9801RS" => Ok(Self::PC9801RS),
            "PC9801RA" => Ok(Self::PC9801RA),
            "PC9821AS" => Ok(Self::PC9821AS),
            "PC9821AP" => Ok(Self::PC9821AP),
            _ => Err(format!(
                "unknown machine model '{s}', expected PC9801F, PC9801VM, PC9801VX, PC9801RS, PC9801RA, PC9821AS, or PC9821AP"
            )),
        }
    }
}

/// Transfer width of a Motorola 68000 bus cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M68000AccessSize {
    /// 8-bit transfer on a single byte lane.
    Byte,
    /// 16-bit transfer on both byte lanes.
    Word,
}

/// Motorola 68000 function code identifying the accessed address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M68000FunctionCode {
    /// User-mode data access (FC 1).
    UserData,
    /// User-mode program access (FC 2).
    UserProgram,
    /// Supervisor-mode data access (FC 5).
    SupervisorData,
    /// Supervisor-mode program access (FC 6).
    SupervisorProgram,
    /// CPU space access such as an interrupt acknowledge cycle (FC 7).
    CpuSpace,
}

impl M68000FunctionCode {
    /// Returns the three-bit value driven on the FC2-FC0 pins.
    pub const fn bits(self) -> u8 {
        match self {
            Self::UserData => 1,
            Self::UserProgram => 2,
            Self::SupervisorData => 5,
            Self::SupervisorProgram => 6,
            Self::CpuSpace => 7,
        }
    }
}

/// Distinguishes normal bus cycles from the initial reset-vector fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M68000CycleKind {
    /// Any bus cycle outside the reset vector sequence.
    Normal,
    /// One of the four word reads of SSP and PC at addresses 0, 2, 4, and 6.
    ResetVector,
}

/// One Motorola 68000 bus access as presented to the machine bus.
///
/// Word accesses always carry an even address; `address` holds data bits
/// 15-8 and `address + 1` holds bits 7-0. Byte accesses carry the true byte
/// address: an even address selects the upper byte lane (UDS) and an odd
/// address the lower byte lane (LDS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M68000BusAccess {
    /// 24-bit address; for byte accesses this is the true byte address.
    pub address: u32,
    /// Transfer width.
    pub size: M68000AccessSize,
    /// Function code describing the accessed address space.
    pub function_code: M68000FunctionCode,
    /// Normal cycle or reset-vector fetch.
    pub cycle_kind: M68000CycleKind,
}

/// Synchronous bus fault (BERR) terminating a Motorola 68000 access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct M68000BusError;

/// Trait representing the system bus of an emulated machine.
///
/// The bus is the single point of contact between the CPU and every other
/// subsystem: RAM, VRAM, ROM, and I/O peripherals. All memory and port
/// accesses flow through this trait, allowing the concrete bus implementation
/// to dispatch reads and writes to the appropriate backing store or device
/// handler.
///
/// # Address widths
///
/// Memory addresses are 32 bits wide. Concrete implementations apply the
/// appropriate mask for the emulated CPU generation:
///
/// - Z80: 16-bit (64 Kib address space)
/// - i8086: 20-bit (1 MB address space)
/// - V30: 20-bit (1 MB address space)
/// - i286: 24-bit (16 MB address space)
/// - i386+: full 32-bit (4 GB address space)
///
/// I/O port addresses are 16 bits wide across all generations.
///
/// # Word access
///
/// The default implementations of multibyte reads and writes compose of
/// individual byte operations in little-endian order. This is correct for
/// memory-mapped I/O and VRAM, where each byte access may trigger distinct
/// side effects. Concrete implementations should override these methods with
/// fast paths for contiguous RAM regions where no per-byte dispatch is needed.
///
/// # Interrupt polling
///
/// The bus exposes interrupt readiness through [`has_irq`](Bus::has_irq) and
/// [`has_nmi`](Bus::has_nmi). The CPU polls these after each instruction and
/// initiates an acknowledgment cycle when appropriate. This models the real
/// hardware flow (CPU checks INTR/NMI pins, then performs an INTA bus cycle)
/// and avoids circular ownership between the CPU and bus.
///
/// # Cycle tracking
///
/// The bus maintains a CPU cycle counter. The CPU updates it via
/// [`set_current_cycle`](Bus::set_current_cycle) at least after each
/// instruction, and a cycle-exact core before each bus access. Peripheral
/// handlers use [`current_cycle`](Bus::current_cycle) for lazy state
/// evaluation - computing elapsed time on access rather than updating on
/// every cycle.
pub trait Bus {
    /// Reads a single byte from the given memory address.
    fn read_byte(&mut self, address: u32) -> u8;

    /// Writes a single byte to the given memory address.
    fn write_byte(&mut self, address: u32, value: u8);

    /// Reads a 16-bit little-endian word from the given memory address.
    ///
    /// The default implementation composes two byte reads. Override this for
    /// fast-path RAM access where the address is known to fall within a
    /// contiguous region.
    fn read_word(&mut self, address: u32) -> u16 {
        let low = self.read_byte(address) as u16;
        let high = self.read_byte(address.wrapping_add(1)) as u16;
        low | (high << 8)
    }

    /// Writes a 16-bit little-endian word to the given memory address.
    ///
    /// The default implementation composes two byte writes. Override this for
    /// fast-path RAM access where the address is known to fall within a
    /// contiguous region.
    fn write_word(&mut self, address: u32, value: u16) {
        self.write_byte(address, value as u8);
        self.write_byte(address.wrapping_add(1), (value >> 8) as u8);
    }

    /// Reads a 32-bit little-endian dword from the given memory address.
    ///
    /// The default implementation composes two word reads. Override this for
    /// fast-path RAM access where the address is known to fall within a
    /// contiguous region.
    fn read_dword(&mut self, address: u32) -> u32 {
        let low = self.read_word(address) as u32;
        let high = self.read_word(address.wrapping_add(2)) as u32;
        low | (high << 16)
    }

    /// Writes a 32-bit little-endian dword to the given memory address.
    ///
    /// The default implementation composes two word writes. Override this for
    /// fast-path RAM access where the address is known to fall within a
    /// contiguous region.
    fn write_dword(&mut self, address: u32, value: u32) {
        self.write_word(address, value as u16);
        self.write_word(address.wrapping_add(2), (value >> 16) as u16);
    }

    /// Reads a single byte from the given I/O port.
    fn io_read_byte(&mut self, port: u16) -> u8;

    /// Writes a single byte to the given I/O port.
    fn io_write_byte(&mut self, port: u16, value: u8);

    /// Reads a 16-bit little-endian word from the given I/O port.
    ///
    /// The default implementation composes two byte reads from consecutive
    /// port addresses. Some peripherals treat word-wide port access differently
    /// from two byte accesses; override this method for those cases.
    fn io_read_word(&mut self, port: u16) -> u16 {
        let low = self.io_read_byte(port) as u16;
        let high = self.io_read_byte(port.wrapping_add(1)) as u16;
        low | (high << 8)
    }

    /// Writes a 16-bit little-endian word to the given I/O port.
    ///
    /// The default implementation composes two byte writes to consecutive
    /// port addresses.
    fn io_write_word(&mut self, port: u16, value: u16) {
        self.io_write_byte(port, value as u8);
        self.io_write_byte(port.wrapping_add(1), (value >> 8) as u8);
    }

    /// Returns `true` if the given I/O port should bypass privilege checks.
    ///
    /// The CPU calls this during I/O privilege validation. Ports that return
    /// `true` are always accessible regardless of IOPL or the I/O Permission
    /// Bitmap. The default returns `false` (all ports follow normal rules).
    fn is_io_port_unrestricted(&self, _port: u16) -> bool {
        false
    }

    /// Returns `true` if a maskable hardware interrupt is pending.
    ///
    /// The CPU calls this after each instruction when the interrupt flag (IF)
    /// is set. If this returns `true`, the CPU will call
    /// [`acknowledge_irq`](Bus::acknowledge_irq) to obtain the interrupt
    /// vector, modeling the real INTA bus cycle.
    fn has_irq(&self) -> bool;

    /// Acknowledges a pending maskable interrupt and returns its vector number.
    ///
    /// This models the INTA bus cycle: the PIC resolves the highest-priority
    /// unmasked interrupt, marks it in-service, and returns its programmed
    /// vector number. The CPU then uses this vector to index the interrupt
    /// vector table.
    ///
    /// Must only be called when [`has_irq`](Bus::has_irq) returns `true`.
    fn acknowledge_irq(&mut self) -> u8;

    /// Acknowledges an accepted MC6809 fast interrupt.
    ///
    /// Other processor families do not use this hook. The default is a no-op.
    fn acknowledge_firq(&mut self) {}

    /// Returns `true` if a non-maskable interrupt is pending.
    ///
    /// NMIs are edge-triggered and cannot be masked by the CPU's IF flag.
    /// The CPU checks this after each instruction unconditionally.
    fn has_nmi(&self) -> bool;

    /// Acknowledges a pending non-maskable interrupt.
    ///
    /// Clears the non-maskable interrupt (NMI) pending state.
    /// The CPU vectors through interrupt vector 2 after calling this.
    fn acknowledge_nmi(&mut self);

    /// Notifies the interrupt daisy chain that the CPU executed a `RETI`.
    ///
    /// On the Z80, peripherals such as the CTC and SIO watch for the `RETI`
    /// opcode fetch to clear their "interrupt under service" latch, re-enabling
    /// lower-priority interrupts in the chain. Machines that model the daisy
    /// chain override this; the default is a no-op.
    fn notify_reti(&mut self) {}

    /// Returns the currently asserted Motorola 68000 interrupt level, 0-7.
    fn m68000_interrupt_level(&self) -> u8 {
        0
    }

    /// Acknowledges a Motorola 68000 interrupt and returns the vector number.
    fn m68000_acknowledge_interrupt(&mut self, level: u8) -> u8 {
        0x18 + level
    }

    /// Receives RESET instruction line changes.
    fn m68000_reset_line(&mut self, _asserted: bool) {}

    /// Performs a Motorola 68000 read cycle described by `access`.
    ///
    /// The default implementation bridges to [`Bus::read_byte`] with 68000
    /// big-endian byte lanes and never faults. CPU-space reads bridge to
    /// [`Bus::m68000_acknowledge_interrupt`], deriving the interrupt level
    /// from the acknowledge address. Byte reads issue exactly one byte read
    /// at the true byte address and return the byte in the low 8 bits.
    fn m68000_read(&mut self, access: M68000BusAccess) -> Result<u16, M68000BusError> {
        if matches!(access.function_code, M68000FunctionCode::CpuSpace) {
            let level = ((access.address >> 1) & 7) as u8;
            return Ok(u16::from(self.m68000_acknowledge_interrupt(level)));
        }
        match access.size {
            M68000AccessSize::Byte => Ok(u16::from(self.read_byte(access.address))),
            M68000AccessSize::Word => {
                let high = self.read_byte(access.address);
                let low = self.read_byte(access.address.wrapping_add(1));
                Ok((u16::from(high) << 8) | u16::from(low))
            }
        }
    }

    /// Performs a Motorola 68000 write cycle described by `access`.
    ///
    /// The default implementation bridges to [`Bus::write_byte`] with 68000
    /// big-endian byte lanes and never faults. Word writes store the high
    /// byte first. Byte writes issue exactly one byte write at the true byte
    /// address, taking the value from the low 8 bits.
    fn m68000_write(&mut self, access: M68000BusAccess, value: u16) -> Result<(), M68000BusError> {
        match access.size {
            M68000AccessSize::Byte => self.write_byte(access.address, value as u8),
            M68000AccessSize::Word => {
                self.write_byte(access.address, (value >> 8) as u8);
                self.write_byte(access.address.wrapping_add(1), value as u8);
            }
        }
        Ok(())
    }

    /// Returns the current CPU cycle count.
    ///
    /// The value represents the number of CPU cycles elapsed since the
    /// start of emulation. The CPU updates it via
    /// [`set_current_cycle`](Bus::set_current_cycle) at least after each
    /// instruction, and a cycle-exact core before each bus access.
    ///
    /// Peripherals use this for lazy state evaluation: rather than
    /// updating internal state on every cycle, a peripheral records
    /// the cycle count at its last access and, when next accessed,
    /// fast-forwards its state by the elapsed delta.
    fn current_cycle(&self) -> u64;

    /// Sets the current CPU cycle count.
    ///
    /// The CPU calls this at least after each instruction to keep the
    /// counter in step with its own cycle accounting. A cycle-exact core
    /// also calls it before each bus access, and a peripheral then sees
    /// the cycle of that access.
    fn set_current_cycle(&mut self, cycle: u64);

    /// Drains accumulated memory wait-state cycles.
    ///
    /// Some memory accesses (e.g. GRCG VRAM operations) impose additional
    /// wait-state penalties beyond the instruction's base cycle count.
    /// The bus accumulates these penalties during memory reads and writes.
    /// The CPU drains them at least after each instruction, and a
    /// cycle-exact core after each bus access, to include the penalty in
    /// the cycle accounting.
    ///
    /// Returns the number of accumulated wait cycles and resets the
    /// internal counter to zero.
    fn drain_wait_cycles(&mut self) -> i64 {
        0
    }

    /// Called by the CPU after each executed instruction, before interrupts
    /// are sampled. Buses that host a bus-mastering device (e.g. the X1 turbo
    /// Z80 DMA in single mode) run it here; stolen bus clocks are reported
    /// through [`Bus::drain_wait_cycles`].
    fn on_instruction_end(&mut self) {}

    /// Fetches an opcode byte for a Z80 M1 (instruction-fetch) cycle. The
    /// default delegates to [`Bus::read_byte`]; buses that model M1-specific
    /// memory wait states (e.g. the PC-8801 main CPU) override this.
    fn fetch_opcode_byte(&mut self, address: u32) -> u8 {
        self.read_byte(address)
    }

    /// Fetches a 16-bit instruction-stream access.
    ///
    /// The default composes two byte fetches. Buses that perform a wider
    /// emulated access may override this method.
    fn fetch_opcode_word(&mut self, address: u32) -> u16 {
        let low = self.fetch_opcode_byte(address) as u16;
        let high = self.fetch_opcode_byte(address.wrapping_add(1)) as u16;
        low | (high << 8)
    }

    /// Fetches a 32-bit instruction-stream access.
    ///
    /// The default composes two word fetches. Buses that perform a wider
    /// emulated access may override this method.
    fn fetch_opcode_dword(&mut self, address: u32) -> u32 {
        let low = self.fetch_opcode_word(address) as u32;
        let high = self.fetch_opcode_word(address.wrapping_add(2)) as u32;
        low | (high << 16)
    }

    /// Returns `true` if a CPU reset has been requested by hardware.
    fn reset_pending(&self) -> bool {
        false
    }

    /// Signals an FPU error (FERR#) for DOS-compatible exception delivery.
    ///
    /// When CR0.NE=0 and an unmasked x87 exception is pending, the CPU calls
    /// this instead of raising #MF. The bus implementation routes this to the
    /// appropriate IRQ (typically IRQ 13 on PC-98).
    fn signal_fpu_error(&mut self) {}

    /// Returns `true` if the bus requests the CPU to yield execution.
    ///
    /// HLE traps, automation targets, and trace matches may require control at
    /// an instruction boundary. When this returns `true`, the CPU breaks out of
    /// its execution loop so the machine loop can service the request.
    fn cpu_should_yield(&self) -> bool {
        false
    }

    /// Returns `true` for an I/O port whose write raises a yield request.
    ///
    /// A CPU that ends an instruction before its write reaches the bus holds
    /// the start of the next instruction until a write to such a port has
    /// reached the device. The yield then ends the run behind the instruction
    /// that made the write. The default returns `false` for every port.
    fn io_write_raises_yield(&self, _port: u16) -> bool {
        false
    }
}

/// Segment register identifiers for cross-CPU-generation HLE operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentRegister {
    /// Extra segment.
    ES,
    /// Code segment.
    CS,
    /// Stack segment.
    SS,
    /// Data segment.
    DS,
}

/// Trait representing an emulated CPU.
///
/// Each CPU generation (V30, i286, i386, i486) provides its own implementation
/// of this trait. The CPU is parameterized over a concrete [`Bus`] type through
/// the `run_for` method's generic parameter, enabling static dispatch without
/// requiring the trait itself to carry a type parameter.
///
/// # Execution model
///
/// The CPU executes one instruction at a time inside [`run_for`](Cpu::run_for).
/// After each instruction, the CPU checks the bus for pending interrupts
/// (NMI unconditionally, IRQ when IF is set) and services them before
/// continuing. The method returns when the cycle budget is exhausted or a
/// halt condition is reached.
///
/// # Halt state
///
/// When the CPU executes a HLT instruction, it enters a halted state where
/// no further instructions execute until an interrupt arrives. The
/// [`run_for`](Cpu::run_for) method returns early when halted, reporting the
/// cycles consumed up to and including the HLT. The scheduler can then
/// advance time directly to the next event rather than spinning.
/// [`halted`](Cpu::halted) lets the scheduler query this state.
pub trait Cpu {
    /// Executes instructions until approximately `cycles_to_run` CPU cycles
    /// have been consumed, then returns the actual number of cycles consumed.
    ///
    /// The returned cycle count may exceed `cycles_to_run` because the CPU
    /// finishes the current instruction before checking the budget. It may
    /// also be less than `cycles_to_run` if the CPU enters a halted state.
    ///
    /// The bus is passed by mutable reference for the duration of execution.
    /// All memory reads, I/O port accesses, and interrupt polling flow
    /// through the bus.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl Bus) -> u64;

    /// Resets the CPU to its initial power-on state.
    ///
    /// After reset, the CPU begins execution at the architecture-defined
    /// reset vector (FFFF:0000 for real-mode x86 processors). All registers
    /// are set to their documented power-on values. Any pending interrupt
    /// or halt state is cleared.
    fn reset(&mut self);

    /// Returns `true` if the CPU is in a halted state.
    ///
    /// The CPU enters this state when it executes a HLT instruction and
    /// leaves it when an interrupt (NMI or unmasked IRQ) is received. The
    /// scheduler uses this to skip ahead to the next scheduled event
    /// instead of calling [`run_for`](Cpu::run_for) in a tight loop.
    fn halted(&self) -> bool;

    /// Performs a warm reset for returning from protected mode to real mode.
    ///
    /// On 286+ CPUs, this clears protected mode and sets the CPU to resume
    /// execution at `cs:ip` with `ss:sp`, emulating the ITF ROM's warm reset
    /// sequence (`SS ← [0:406], SP ← [0:404], RETF`).
    ///
    /// The default implementation falls back to a cold reset.
    fn warm_reset(&mut self, _ss: u16, _sp: u16, _cs: u16, _ip: u16) {
        self.reset();
    }

    /// Returns the AX register.
    fn ax(&self) -> u16;

    /// Sets the AX register.
    fn set_ax(&mut self, v: u16);

    /// Returns the BX register.
    fn bx(&self) -> u16;

    /// Sets the BX register.
    fn set_bx(&mut self, v: u16);

    /// Returns the CX register.
    fn cx(&self) -> u16;

    /// Sets the CX register.
    fn set_cx(&mut self, v: u16);

    /// Returns the DX register.
    fn dx(&self) -> u16;

    /// Sets the DX register.
    fn set_dx(&mut self, v: u16);

    /// Returns the current stack pointer (low 16 bits).
    fn sp(&self) -> u16;

    /// Sets the stack pointer (low 16 bits).
    fn set_sp(&mut self, v: u16);

    /// Returns the BP register.
    fn bp(&self) -> u16;

    /// Sets the BP register.
    fn set_bp(&mut self, v: u16);

    /// Returns the SI register.
    fn si(&self) -> u16;

    /// Sets the SI register.
    fn set_si(&mut self, v: u16);

    /// Returns the DI register.
    fn di(&self) -> u16;

    /// Sets the DI register.
    fn set_di(&mut self, v: u16);

    /// Returns the ES segment register.
    fn es(&self) -> u16;

    /// Sets the ES segment register.
    fn set_es(&mut self, v: u16);

    /// Returns the CS segment register.
    fn cs(&self) -> u16;

    /// Sets the CS segment register.
    fn set_cs(&mut self, v: u16);

    /// Returns the current stack segment register.
    fn ss(&self) -> u16;

    /// Sets the SS segment register.
    fn set_ss(&mut self, v: u16);

    /// Returns the DS segment register.
    fn ds(&self) -> u16;

    /// Sets the DS segment register.
    fn set_ds(&mut self, v: u16);

    /// Returns the instruction pointer.
    fn ip(&self) -> u16;

    /// Sets the instruction pointer.
    fn set_ip(&mut self, v: u16);

    /// Returns the FLAGS register (16-bit).
    fn flags(&self) -> u16;

    /// Sets the FLAGS register (16-bit).
    fn set_flags(&mut self, v: u16);

    /// Returns the CPU generation.
    fn cpu_type(&self) -> CpuType;

    /// Loads a segment register with real-mode descriptor cache update.
    ///
    /// Unlike `set_ss`/`set_ds`/`set_es` which only set the selector value,
    /// this method also updates the segment descriptor cache (base = selector << 4,
    /// limit = 0xFFFF). Use this when HLE code changes segment registers at runtime
    /// and the CPU must use the new base for subsequent memory accesses.
    fn load_segment_real_mode(&mut self, seg: SegmentRegister, selector: u16);

    /// Returns the cached linear base for the given segment register.
    ///
    /// In real mode this is `selector << 4`. In protected mode it is the
    /// descriptor base cached by the CPU core.
    fn segment_base(&self, seg: SegmentRegister) -> u32;

    /// Returns CR0 (control register 0). Only meaningful for 386+.
    fn cr0(&self) -> u32 {
        0
    }

    /// Returns CR3 (page directory base register). Only meaningful for 386+.
    fn cr3(&self) -> u32 {
        0
    }

    /// Returns the full protected-mode state snapshot, when the model provides
    /// one (i386+)
    fn protected_mode_state(&self) -> Option<ProtectedModeState> {
        None
    }

    /// Returns the high byte of AX.
    #[inline]
    fn ah(&self) -> u8 {
        (self.ax() >> 8) as u8
    }

    /// Sets the high byte of AX, preserving the low byte.
    #[inline]
    fn set_ah(&mut self, v: u8) {
        self.set_ax((self.ax() & 0x00FF) | (u16::from(v) << 8));
    }

    /// Returns the low byte of AX.
    #[inline]
    fn al(&self) -> u8 {
        self.ax() as u8
    }

    /// Sets the low byte of AX, preserving the high byte.
    #[inline]
    fn set_al(&mut self, v: u8) {
        self.set_ax((self.ax() & 0xFF00) | u16::from(v));
    }

    /// Returns the high byte of BX.
    #[inline]
    fn bh(&self) -> u8 {
        (self.bx() >> 8) as u8
    }

    /// Sets the high byte of BX, preserving the low byte.
    #[inline]
    fn set_bh(&mut self, v: u8) {
        self.set_bx((self.bx() & 0x00FF) | (u16::from(v) << 8));
    }

    /// Returns the low byte of BX.
    #[inline]
    fn bl(&self) -> u8 {
        self.bx() as u8
    }

    /// Sets the low byte of BX, preserving the high byte.
    #[inline]
    fn set_bl(&mut self, v: u8) {
        self.set_bx((self.bx() & 0xFF00) | u16::from(v));
    }

    /// Returns the high byte of CX.
    #[inline]
    fn ch(&self) -> u8 {
        (self.cx() >> 8) as u8
    }

    /// Sets the high byte of CX, preserving the low byte.
    #[inline]
    fn set_ch(&mut self, v: u8) {
        self.set_cx((self.cx() & 0x00FF) | (u16::from(v) << 8));
    }

    /// Returns the low byte of CX.
    #[inline]
    fn cl(&self) -> u8 {
        self.cx() as u8
    }

    /// Sets the low byte of CX, preserving the high byte.
    #[inline]
    fn set_cl(&mut self, v: u8) {
        self.set_cx((self.cx() & 0xFF00) | u16::from(v));
    }

    /// Returns the high byte of DX.
    #[inline]
    fn dh(&self) -> u8 {
        (self.dx() >> 8) as u8
    }

    /// Sets the high byte of DX, preserving the low byte.
    #[inline]
    fn set_dh(&mut self, v: u8) {
        self.set_dx((self.dx() & 0x00FF) | (u16::from(v) << 8));
    }

    /// Returns the low byte of DX.
    #[inline]
    fn dl(&self) -> u8 {
        self.dx() as u8
    }

    /// Sets the low byte of DX, preserving the high byte.
    #[inline]
    fn set_dl(&mut self, v: u8) {
        self.set_dx((self.dx() & 0xFF00) | u16::from(v));
    }

    /// Returns the EAX register (32-bit). Defaults to zero-extending AX.
    fn eax(&self) -> u32 {
        self.ax() as u32
    }

    /// Sets the EAX register (32-bit). Defaults to setting the low 16 bits.
    fn set_eax(&mut self, v: u32) {
        self.set_ax(v as u16);
    }

    /// Returns the EBX register (32-bit). Defaults to zero-extending BX.
    fn ebx(&self) -> u32 {
        self.bx() as u32
    }

    /// Sets the EBX register (32-bit). Defaults to setting the low 16 bits.
    fn set_ebx(&mut self, v: u32) {
        self.set_bx(v as u16);
    }

    /// Returns the ECX register (32-bit). Defaults to zero-extending CX.
    fn ecx(&self) -> u32 {
        self.cx() as u32
    }

    /// Sets the ECX register (32-bit). Defaults to setting the low 16 bits.
    fn set_ecx(&mut self, v: u32) {
        self.set_cx(v as u16);
    }

    /// Returns the EDX register (32-bit). Defaults to zero-extending DX.
    fn edx(&self) -> u32 {
        self.dx() as u32
    }

    /// Sets the EDX register (32-bit). Defaults to setting the low 16 bits.
    fn set_edx(&mut self, v: u32) {
        self.set_dx(v as u16);
    }
}

/// Trait representing a Z80-compatible CPU core.
///
/// This is intentionally separate from [`Cpu`], which models the x86 CPUs
/// used by the existing PC-98 machines and exposes segment-oriented state for
/// the BIOS and HLE layers. Z80-family machines need a different surface area
/// while still sharing the same [`Bus`] abstraction for memory, I/O, interrupt
/// polling, and cycle accounting.
pub trait CpuZ80 {
    /// Executes instructions until approximately `cycles_to_run` T-states have
    /// been consumed, then returns the actual number of consumed T-states.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl Bus) -> u64;

    /// Resets the CPU to its power-on state.
    fn reset(&mut self);

    /// Returns `true` if the CPU is in the HALT state.
    fn halted(&self) -> bool;

    /// Returns the configured input clock frequency in Hz.
    fn clock_hz(&self) -> u32;

    /// Updates the configured input clock frequency in Hz.
    fn set_clock_hz(&mut self, clock_hz: u32);

    /// Returns the program counter.
    fn pc(&self) -> u16;

    /// Sets the program counter.
    fn set_pc(&mut self, value: u16);

    /// Returns the stack pointer.
    fn sp(&self) -> u16;

    /// Sets the stack pointer.
    fn set_sp(&mut self, value: u16);

    /// Returns the AF register pair.
    fn af(&self) -> u16;

    /// Sets the AF register pair.
    fn set_af(&mut self, value: u16);

    /// Returns the BC register pair.
    fn bc(&self) -> u16;

    /// Sets the BC register pair.
    fn set_bc(&mut self, value: u16);

    /// Returns the DE register pair.
    fn de(&self) -> u16;

    /// Sets the DE register pair.
    fn set_de(&mut self, value: u16);

    /// Returns the HL register pair.
    fn hl(&self) -> u16;

    /// Sets the HL register pair.
    fn set_hl(&mut self, value: u16);

    /// Returns the IX register.
    fn ix(&self) -> u16;

    /// Sets the IX register.
    fn set_ix(&mut self, value: u16);

    /// Returns the IY register.
    fn iy(&self) -> u16;

    /// Sets the IY register.
    fn set_iy(&mut self, value: u16);

    /// Returns the interrupt vector register.
    fn i(&self) -> u8;

    /// Sets the interrupt vector register.
    fn set_i(&mut self, value: u8);

    /// Returns the refresh register as software observes it.
    fn r(&self) -> u8;

    /// Sets the refresh register as software observes it.
    fn set_r(&mut self, value: u8);

    /// Returns IFF1.
    fn iff1(&self) -> bool;

    /// Sets IFF1.
    fn set_iff1(&mut self, value: bool);

    /// Returns IFF2.
    fn iff2(&self) -> bool;

    /// Sets IFF2.
    fn set_iff2(&mut self, value: bool);

    /// Returns the interrupt mode.
    fn im(&self) -> u8;

    /// Sets the interrupt mode.
    fn set_im(&mut self, value: u8);
}

/// Trait representing a Motorola 68000-compatible CPU core.
pub trait CpuM68000 {
    /// Runs until `cycles_to_run` cycles have been consumed and returns the
    /// consumed cycles. The call can end inside an instruction, right after the
    /// bus cycle that reaches the budget, and the next call resumes there.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl Bus) -> u64;

    /// Runs to the next instruction boundary and returns the consumed cycles.
    /// From a boundary it executes one instruction.
    fn step(&mut self, bus: &mut impl Bus) -> u64;

    /// Resets the CPU to its reset-entry microstate.
    fn reset(&mut self);

    /// Returns `true` if the CPU is stopped waiting for an interrupt.
    fn halted(&self) -> bool;

    /// Returns the configured input clock frequency in Hz.
    fn clock_hz(&self) -> u32;

    /// Updates the configured input clock frequency in Hz.
    fn set_clock_hz(&mut self, clock_hz: u32);

    /// Returns the instruction program counter.
    fn pc(&self) -> u32;

    /// Sets the instruction program counter.
    fn set_pc(&mut self, value: u32);

    /// Returns data register `index`.
    fn d(&self, index: usize) -> u32;

    /// Sets data register `index`.
    fn set_d(&mut self, index: usize, value: u32);

    /// Returns address register `index`.
    fn a(&self, index: usize) -> u32;

    /// Sets address register `index`.
    fn set_a(&mut self, index: usize, value: u32);

    /// Returns the user stack pointer.
    fn usp(&self) -> u32;

    /// Sets the user stack pointer.
    fn set_usp(&mut self, value: u32);

    /// Returns the supervisor stack pointer.
    fn ssp(&self) -> u32;

    /// Sets the supervisor stack pointer.
    fn set_ssp(&mut self, value: u32);

    /// Returns the packed status register.
    fn sr(&self) -> u16;

    /// Sets the packed status register.
    fn set_sr(&mut self, value: u16);
}

/// Trait representing a Motorola 6809-compatible CPU core.
///
/// This is separate from [`Cpu`], which models the x86 CPUs used by the
/// PC-98 machines and exposes segment-oriented state. The 6809 has a flat
/// 16-bit address space and shares the same [`Bus`] abstraction for memory,
/// interrupt polling, and cycle accounting.
pub trait Cpu6809 {
    /// Executes instructions until approximately `cycles_to_run` cycles have
    /// been consumed, then returns the actual number of consumed cycles.
    fn run_for(&mut self, cycles_to_run: u64, bus: &mut impl Bus) -> u64;

    /// Resets the CPU to its power-on state.
    fn reset(&mut self);

    /// Returns `true` if the CPU is waiting for an interrupt.
    fn halted(&self) -> bool;

    /// Returns the configured input clock frequency in Hz.
    fn clock_hz(&self) -> u32;

    /// Updates the configured input clock frequency in Hz.
    fn set_clock_hz(&mut self, clock_hz: u32);

    /// Returns the program counter.
    fn pc(&self) -> u16;

    /// Sets the program counter.
    fn set_pc(&mut self, value: u16);

    /// Returns the hardware stack pointer.
    fn s(&self) -> u16;

    /// Sets the hardware stack pointer.
    fn set_s(&mut self, value: u16);

    /// Returns the user stack pointer.
    fn u(&self) -> u16;

    /// Sets the user stack pointer.
    fn set_u(&mut self, value: u16);

    /// Returns the X index register.
    fn x(&self) -> u16;

    /// Sets the X index register.
    fn set_x(&mut self, value: u16);

    /// Returns the Y index register.
    fn y(&self) -> u16;

    /// Sets the Y index register.
    fn set_y(&mut self, value: u16);

    /// Returns accumulator A.
    fn a(&self) -> u8;

    /// Sets accumulator A.
    fn set_a(&mut self, value: u8);

    /// Returns accumulator B.
    fn b(&self) -> u8;

    /// Sets accumulator B.
    fn set_b(&mut self, value: u8);

    /// Returns the combined D accumulator.
    fn d(&self) -> u16;

    /// Sets the combined D accumulator.
    fn set_d(&mut self, value: u16);

    /// Returns the direct page register.
    fn dp(&self) -> u8;

    /// Sets the direct page register.
    fn set_dp(&mut self, value: u8);

    /// Returns the packed condition code register.
    fn cc(&self) -> u8;

    /// Sets the packed condition code register.
    fn set_cc(&mut self, value: u8);
}

/// Digital joystick state for a single controller.
///
/// Each field is `true` while the corresponding direction or trigger is held.
/// The concrete machine maps these onto its joystick port encoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JoystickState {
    /// Up direction held.
    pub up: bool,
    /// Down direction held.
    pub down: bool,
    /// Left direction held.
    pub left: bool,
    /// Right direction held.
    pub right: bool,
    /// Primary trigger (button 1 / A) held.
    pub trigger1: bool,
    /// Secondary trigger (button 2 / B) held.
    pub trigger2: bool,
    /// Button C held (6-button pad).
    pub button_c: bool,
    /// Button X held (6-button pad).
    pub button_x: bool,
    /// Button Y held (6-button pad).
    pub button_y: bool,
    /// Button Z held (6-button pad).
    pub button_z: bool,
    /// Run / Start button held (FM Towns pads).
    pub run: bool,
    /// Select button held (FM Towns pads).
    pub select: bool,
}

/// Where guest writes to a mounted disk image are directed.
///
/// This abstracts a mounted floppy or hard disk away from a filesystem path so
/// a caller can mount an image whose writes are dropped, kept only in memory,
/// or written through to a host file.
#[cfg(feature = "std")]
#[derive(Debug, Clone)]
pub enum MediaBacking {
    /// Guest writes are dropped. The image stays pristine in memory.
    ReadOnly,
    /// Guest writes are kept in the in-memory image only and discarded on eject.
    Ram,
    /// Guest writes are written through to the host file at this path.
    WriteThrough(std::path::PathBuf),
}

#[cfg(feature = "std")]
impl From<Option<std::path::PathBuf>> for MediaBacking {
    /// `None` becomes [`MediaBacking::Ram`]; `Some(path)` write-through.
    fn from(path: Option<std::path::PathBuf>) -> Self {
        match path {
            None => Self::Ram,
            Some(path) => Self::WriteThrough(path),
        }
    }
}

#[cfg(feature = "std")]
impl From<std::path::PathBuf> for MediaBacking {
    /// An empty path becomes [`MediaBacking::Ram`]; otherwise write-through.
    fn from(path: std::path::PathBuf) -> Self {
        if path.as_os_str().is_empty() {
            Self::Ram
        } else {
            Self::WriteThrough(path)
        }
    }
}

/// A disk image handed to a machine for mounting.
///
/// `name` carries the original file name including its extension, which the
/// machine uses to detect the image format and to build a description.
#[derive(Debug, Clone, Copy)]
pub struct MediaImage<'a> {
    /// The image file name, used for format detection and descriptions.
    pub name: &'a str,
    /// The raw image bytes.
    pub bytes: &'a [u8],
}

/// Startup peripherals supported by a machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartupCapabilities {
    /// Whether the machine supports cartridge media.
    pub cartridge: bool,
    /// Whether the machine supports cassette media.
    pub cassette: bool,
    /// Whether the machine supports hard disks.
    pub hard_disk: bool,
    /// Whether the machine supports a printer output path.
    pub printer: bool,
    /// Whether the machine supports an MT-32 module.
    pub mt32: bool,
    /// Whether the machine supports an SC-55 module.
    pub sc55: bool,
    /// The number of floppy drives of the machine.
    pub floppy_drives: u8,
    /// Whether the machine has a CD-ROM drive.
    pub cdrom: bool,
    /// Whether the machine has a mouse.
    pub mouse: bool,
    /// The number of joystick ports of the machine.
    pub joystick_ports: u8,
    /// Whether the mouse and joystick 2 use the same port.
    pub mouse_shares_joystick_2: bool,
}

/// The failed write back of one or more media to their host files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushError {
    /// One message for each medium whose write failed for good.
    pub messages: alloc::vec::Vec<String>,
    /// One message for each medium whose changes stay in memory. A later flush
    /// writes them again.
    pub pending: alloc::vec::Vec<String>,
}

impl FlushError {
    /// The error of one medium with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            messages: alloc::vec![message.into()],
            pending: alloc::vec::Vec::new(),
        }
    }

    /// The error with `message` of one medium whose changes stay in memory.
    pub fn pending(message: impl Into<String>) -> Self {
        Self {
            messages: alloc::vec::Vec::new(),
            pending: alloc::vec![message.into()],
        }
    }

    /// Combines `results` into one result that holds the messages of every
    /// failed flush in order. A repeated message keeps its first place only.
    pub fn combine(
        results: impl IntoIterator<Item = Result<(), FlushError>>,
    ) -> Result<(), FlushError> {
        let mut combined = Self {
            messages: alloc::vec::Vec::new(),
            pending: alloc::vec::Vec::new(),
        };
        for error in results.into_iter().filter_map(Result::err) {
            for (target, messages) in [
                (&mut combined.messages, error.messages),
                (&mut combined.pending, error.pending),
            ] {
                for message in messages {
                    if !target.contains(&message) {
                        target.push(message);
                    }
                }
            }
        }
        if combined.messages.is_empty() && combined.pending.is_empty() {
            Ok(())
        } else {
            Err(combined)
        }
    }
}

impl core::fmt::Display for FlushError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (index, message) in self.messages.iter().chain(&self.pending).enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            formatter.write_str(message)?;
        }
        Ok(())
    }
}

/// Abstract machine that can be stepped by a host loop.
pub trait Machine {
    /// Captures a bounded canonical machine-state payload at a safe point.
    fn capture_state(&mut self) -> Result<MachineStateBlob, SaveStateError> {
        Err(SaveStateError::Unsupported)
    }

    /// Validates and transactionally restores a canonical machine-state payload.
    fn restore_state(&mut self, _blob: &MachineStateBlob) -> Result<(), SaveStateError> {
        Err(SaveStateError::Unsupported)
    }

    /// Returns the CPU clock frequency in Hz.
    fn cpu_clock_hz(&self) -> f64;

    /// Runs the machine for up to `budget` CPU cycles, returning cycles consumed.
    fn run_for(&mut self, budget: u64) -> u64;

    /// Returns `true` if the guest triggered a system shutdown.
    fn shutdown_requested(&self) -> bool;

    /// Returns the composed framebuffer rendered at the last VSYNC,
    /// as packed `R, G, B, A` bytes (little-endian per pixel).
    ///
    /// The buffer holds tightly packed rows of `width` pixels for at
    /// least `height` rows, where `(width, height)` is the value
    /// returned by [`display_dimensions`](Self::display_dimensions).
    fn display_framebuffer(&self) -> &[u8];

    /// Returns the `(width, height)` of the valid region in the framebuffer
    /// returned by [`display_framebuffer`](Self::display_framebuffer).
    fn display_dimensions(&self) -> (u32, u32);

    /// Injects a keyboard scan code.
    ///
    /// The encoding of the scan code byte is defined by the concrete
    /// machine. PC-98 machines use PC-98 scan codes (bit 7 set for key
    /// release). The host-side mapping from physical keys to scan codes
    /// lives in the application and is selected per machine family.
    fn push_keyboard_scancode(&mut self, code: u8);

    /// Translates a host-side key into this machine's native scan code.
    ///
    /// Returns `None` for a key the machine has no scan code for. The default is
    /// `None` so that a default implementation never implies support. Machines
    /// with a keyboard override this with their own key table. Shift and Control
    /// are keys with their own scan codes.
    fn translate_host_key(&self, _key: HostKey) -> Option<u8> {
        None
    }

    /// Returns whether this machine can translate `key`.
    fn supports_host_key(&self, key: HostKey) -> bool {
        self.translate_host_key(key).is_some()
    }

    /// Injects a host-side key press or release.
    ///
    /// The key is translated to a native scan code and injected through
    /// [`push_keyboard_scancode`](Self::push_keyboard_scancode); a release sets
    /// bit 7, matching the shared host-side make/break convention. Keys the
    /// machine cannot translate are ignored.
    fn push_host_key(&mut self, key: HostKey, pressed: bool) {
        if let Some(code) = self.translate_host_key(key) {
            self.push_keyboard_scancode(if pressed { code } else { code | 0x80 });
        }
    }

    /// Injects mouse movement deltas for the current frame.
    ///
    /// `dx`/`dy` are relative pixel deltas from the host.
    /// Called once per frame before [`run_for`](Machine::run_for).
    /// The default is a no-op for machines without mouse hardware.
    fn push_mouse_delta(&mut self, _dx: i16, _dy: i16) {}

    /// Updates mouse button state.
    ///
    /// Each parameter: `true` = pressed, `false` = released.
    /// The default is a no-op for machines without mouse hardware.
    fn set_mouse_buttons(&mut self, _left: bool, _right: bool, _middle: bool) {}

    /// Updates the digital joystick state for the controller at `index`.
    ///
    /// `index` is 0-based; machines with a single joystick port use index 0
    /// and ignore the rest. The default is a no-op for machines without a
    /// joystick port.
    fn set_joystick(&mut self, _index: usize, _state: JoystickState) {}

    /// Disconnects the controller at `index` and releases its controls. A port
    /// that the mouse shares with the controller connects the mouse again.
    fn disconnect_joystick(&mut self, index: usize) {
        self.set_joystick(index, JoystickState::default());
    }

    /// Updates the analog joystick axes for the controller at `index`.
    ///
    /// The tuple contains raw stick magnitudes in the range -32768..32767.
    /// `None` disconnects the analog controller. The default is a no-op.
    fn set_joystick_axes(&mut self, _index: usize, _axes: Option<(i16, i16)>) {}

    /// Fills `output` with interleaved stereo audio samples (`[L, R, L, R, …]`)
    /// for the current frame, returning the number of `f32` values written
    /// (i.e. `frames × 2`).
    ///
    /// Called once per display frame after [`run_for`](Machine::run_for).
    /// The machine generates samples covering the cycles executed since the
    /// last call, at the given `volume` (0.0–1.0).
    fn generate_audio_samples(&mut self, volume: f32, output: &mut [f32]) -> usize;

    /// Returns current CD audio playback state and positions, if available.
    fn cd_audio_status(&self) -> Option<CdAudioStatus> {
        None
    }

    /// Returns the drive types with a guest data transfer since the last call
    /// and clears them. The default reports no activity.
    fn take_drive_activity(&mut self) -> DriveActivity {
        DriveActivity::default()
    }

    /// Sets the host date and time source used by this machine's RTC.
    fn set_host_date_time_source(&mut self, _source: SharedHostDateTimeSource) {}

    /// Sets the treatment of the gap rasters between the picture lines of a
    /// 200-line graphics mode on a 400-line monitor. The default is a no-op
    /// for machines without such gap rasters.
    fn set_line_doubling(&mut self, _line_doubling: LineDoubling) {}

    /// Returns the startup peripherals supported by this machine.
    fn startup_capabilities(&self) -> StartupCapabilities {
        StartupCapabilities::default()
    }

    /// Inserts a cartridge image into the host-visible connector.
    #[cfg(feature = "std")]
    fn insert_cartridge(&mut self, _path: &std::path::Path) -> Result<String, String> {
        Err("cartridges are not supported on this machine".to_string())
    }

    /// Ejects the cartridge in the host-visible connector.
    fn eject_cartridge(&mut self) {}

    /// Inserts a floppy disk image into the specified drive (0-based).
    ///
    /// Detects the format from the image name, parses it, and mounts it with the
    /// requested backing. Returns a description string on success.
    #[cfg(feature = "std")]
    fn insert_floppy(
        &mut self,
        drive: usize,
        image: MediaImage<'_>,
        backing: MediaBacking,
    ) -> Result<String, String>;

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    ///
    /// Used to capture written contents so a caller can re-inject them after a
    /// machine reconstruction. The default is `None` for machines without a
    /// floppy drive or one that cannot serialize its image.
    #[cfg(feature = "std")]
    fn floppy_image_bytes(&self, _drive: usize) -> Option<Vec<u8>> {
        None
    }

    /// Ejects the floppy disk from the specified drive, flushing any dirty data first.
    fn eject_floppy(&mut self, drive: usize);

    /// Returns whether `drive` holds a floppy disk, present or on its way.
    /// A drive the machine lacks holds none. The guest of some machines
    /// ejects a disk by command, so the answer changes while the machine runs.
    fn floppy_inserted(&self, drive: usize) -> bool;

    /// Moves the mounted floppy of drive `from` into the empty drive `to`.
    ///
    /// The disk keeps its in-memory image with all guest writes and its
    /// backing. The source drive sees an eject and the target drive an
    /// insert with the arrival delay of the drive. Returns the description
    /// of the moved image. An empty source, an occupied target, equal drives
    /// and a drive the machine lacks are errors that change nothing. The
    /// default returns an error for machines without floppy drives.
    #[cfg(feature = "std")]
    fn move_floppy(&mut self, _from: usize, _to: usize) -> Result<String, String> {
        Err("floppy disks are not supported on this machine".to_string())
    }

    /// Inserts a cassette tape image into the machine's cassette deck.
    /// Reads the file, parses it by format, and loads it. Returns a description
    /// string on success.
    ///
    /// The default returns an error for machines without a cassette interface.
    #[cfg(feature = "std")]
    fn insert_cassette(&mut self, _path: &std::path::Path) -> Result<String, String> {
        Err("cassette is not supported on this machine".to_string())
    }

    /// Ejects the cassette tape, if any.
    ///
    /// The default is a no-op for machines without a cassette interface.
    fn eject_cassette(&mut self) {}

    /// Loads and mounts a hard disk image into the specified drive.
    ///
    /// Detects the format from the image name, parses it, and mounts it with the
    /// requested backing. The default returns an error for machines without hard
    /// disk support.
    #[cfg(feature = "std")]
    fn insert_hdd(
        &mut self,
        _drive: usize,
        _image: MediaImage<'_>,
        _backing: MediaBacking,
    ) -> Result<String, String> {
        Err("hard disks are not supported on this machine".to_string())
    }

    /// Inserts a hard disk image from a host path with write-through backing.
    ///
    /// Reads the file, then delegates to [`insert_hdd`](Self::insert_hdd). This
    /// is the path-based convenience used by the interactive frontend.
    #[cfg(feature = "std")]
    fn insert_hdd_from_path(
        &mut self,
        drive: usize,
        path: &std::path::Path,
    ) -> Result<String, String> {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("harddisk");
        self.insert_hdd(
            drive,
            MediaImage {
                name,
                bytes: &bytes,
            },
            MediaBacking::WriteThrough(path.to_path_buf()),
        )
    }

    /// Returns the current in-memory bytes of the hard disk in `drive`, if mounted.
    ///
    /// Used to capture written contents so a caller can re-inject them after a
    /// machine reconstruction. The default is `None` for machines without a hard
    /// disk or one that cannot serialize its image.
    #[cfg(feature = "std")]
    fn hdd_image_bytes(&self, _drive: usize) -> Option<Vec<u8>> {
        None
    }

    /// Returns the bytes of the battery-backed memory that outlive a hard reset.
    ///
    /// The default is `None` for machines that start every time from their
    /// initial contents.
    fn battery_memory(&self) -> Option<&[u8]> {
        None
    }

    /// Replaces the battery-backed memory with `bytes`. Ignores bytes of another
    /// length.
    ///
    /// The default is a no-op for machines without `battery_memory`.
    fn restore_battery_memory(&mut self, _bytes: &[u8]) {}

    /// Attaches a printer output file.
    #[cfg(feature = "std")]
    fn attach_printer(&mut self, _path: &std::path::Path) -> Result<(), String> {
        Err("printer output is not supported on this machine".to_string())
    }

    /// Installs an MT-32 module from the specified ROM directory.
    #[cfg(feature = "std")]
    fn install_mt32(&mut self, _rom_directory: &std::path::Path) -> Result<(), String> {
        Err("MT-32 is not supported on this machine".to_string())
    }

    /// Installs an SC-55 module from the specified ROM directory.
    #[cfg(feature = "std")]
    fn install_sc55(&mut self, _rom_directory: &std::path::Path) -> Result<(), String> {
        Err("SC-55 is not supported on this machine".to_string())
    }

    /// Inserts a CD-ROM disc image into the machine's CD-ROM drive.
    /// Reads the image description file, resolves the referenced data
    /// files, and inserts. Returns a description string on success.
    ///
    /// The default returns an error for machines without a CD-ROM drive.
    #[cfg(feature = "std")]
    fn insert_cdrom(&mut self, _path: &std::path::Path) -> Result<String, String> {
        Err("CD-ROM is not supported on this machine".to_string())
    }

    /// Ejects the CD-ROM disc from the machine's CD-ROM drive.
    ///
    /// The default is a no-op for machines without a CD-ROM drive.
    fn eject_cdrom(&mut self) {}

    /// Flushes any dirty floppy disk images to their backing files.
    /// Returns the error of every image that could not be written.
    fn flush_floppies(&mut self) -> Result<(), FlushError>;

    /// Flushes any dirty hard disk images to their backing files.
    /// Returns the error of every image that could not be written.
    ///
    /// The default is a no-op for machines without hard disk support.
    fn flush_hdds(&mut self) -> Result<(), FlushError> {
        Ok(())
    }

    /// Flushes battery-backed cartridge data. Returns the error of a
    /// cartridge that could not be written.
    fn flush_cartridges(&mut self) -> Result<(), FlushError> {
        Ok(())
    }

    /// Flushes the printer output file, if attached. Returns the error of a
    /// failed write.
    ///
    /// The default is a no-op for machines without printer support.
    fn flush_printer(&mut self) -> Result<(), FlushError> {
        Ok(())
    }

    /// Installs a text extractor sink that receives glyphs fetched from
    /// the CGROM. Default implementation is a no-op for machines that
    /// have no text extractor support wired up.
    fn install_text_extractor(&mut self, _extractor: Box<dyn TextExtractor>) {}

    /// Drives the installed text extractor's idle-flush check.
    ///
    /// Called once per host frame from the main loop. Default implementation
    /// is a no-op.
    fn tick_text_extractor(&mut self) {}
}

/// Likely condition.
#[inline(always)]
pub const fn likely(b: bool) -> bool {
    if !b {
        core::hint::cold_path();
    }
    b
}

/// Unlikely condition.
#[inline(always)]
pub const fn unlikely(b: bool) -> bool {
    if b {
        core::hint::cold_path();
    }
    b
}

#[cfg(test)]
mod tests {
    use super::{
        Bus, CpuMode, FlushError, HleDosVersion, HostDateTime, M68000AccessSize, M68000BusAccess,
        M68000CycleKind, M68000FunctionCode, Machine, MachineModel, SaveStateError,
    };
    #[cfg(feature = "std")]
    use super::{MediaBacking, MediaImage};

    /// Verifies the Unix-second conversion across a leap day and a year end.
    #[test]
    fn host_date_time_converts_unix_seconds() {
        let leap_day = HostDateTime {
            year: 2000,
            month: 2,
            day: 29,
            day_of_week: 2,
            hour: 23,
            minute: 59,
            second: 59,
        };
        assert_eq!(leap_day.to_unix_seconds(), 951_868_799);
        assert_eq!(HostDateTime::from_unix_seconds(951_868_799), leap_day);
        assert_eq!(
            HostDateTime::from_unix_seconds(leap_day.to_unix_seconds() + 1),
            HostDateTime {
                year: 2000,
                month: 3,
                day: 1,
                day_of_week: 3,
                hour: 0,
                minute: 0,
                second: 0,
            }
        );
        let year_end = HostDateTime {
            year: 1999,
            month: 12,
            day: 31,
            day_of_week: 5,
            hour: 23,
            minute: 59,
            second: 59,
        };
        assert_eq!(
            HostDateTime::from_unix_seconds(year_end.to_unix_seconds() + 1),
            HostDateTime {
                year: 2000,
                month: 1,
                day: 1,
                day_of_week: 6,
                hour: 0,
                minute: 0,
                second: 0,
            }
        );
    }

    /// Verifies that combined flush results keep every failed flush message once, in order.
    #[test]
    fn flush_errors_combine_in_order() {
        assert_eq!(FlushError::combine([Ok(()), Ok(())]), Ok(()));
        let combined = FlushError::combine([
            Err(FlushError::new("first")),
            Ok(()),
            Err(FlushError {
                messages: vec!["second".into(), "first".into()],
                pending: vec!["third".into()],
            }),
            Err(FlushError::new("second")),
            Err(FlushError::pending("third")),
        ])
        .expect_err("two flushes failed");
        assert_eq!(combined.messages, ["first", "second"]);
        assert_eq!(combined.pending, ["third"]);
        assert_eq!(combined.to_string(), "first\nsecond\nthird");
    }

    /// A machine that implements only the required [`Machine`] methods,
    /// verifying that machines without CD-ROM, hard disk, printer, or
    /// mouse hardware compile against the trait defaults.
    struct MinimalMachine {
        framebuffer: Vec<u8>,
    }

    impl Machine for MinimalMachine {
        fn cpu_clock_hz(&self) -> f64 {
            4_000_000.0
        }

        fn run_for(&mut self, budget: u64) -> u64 {
            budget
        }

        fn shutdown_requested(&self) -> bool {
            false
        }

        fn display_framebuffer(&self) -> &[u8] {
            &self.framebuffer
        }

        fn display_dimensions(&self) -> (u32, u32) {
            (640, 400)
        }

        fn push_keyboard_scancode(&mut self, _code: u8) {}

        fn generate_audio_samples(&mut self, _volume: f32, _output: &mut [f32]) -> usize {
            0
        }

        #[cfg(feature = "std")]
        fn insert_floppy(
            &mut self,
            _drive: usize,
            _image: MediaImage<'_>,
            _backing: MediaBacking,
        ) -> Result<String, String> {
            Err("no floppy drive".to_string())
        }

        fn eject_floppy(&mut self, _drive: usize) {}

        fn floppy_inserted(&self, _drive: usize) -> bool {
            false
        }

        fn flush_floppies(&mut self) -> Result<(), FlushError> {
            Ok(())
        }
    }

    #[test]
    fn machine_trait_defaults_cover_optional_hardware() {
        let mut machine = MinimalMachine {
            framebuffer: Vec::new(),
        };

        #[cfg(feature = "std")]
        assert!(
            machine
                .insert_cdrom(std::path::Path::new("image.cue"))
                .is_err()
        );
        machine.eject_cdrom();
        assert_eq!(machine.flush_hdds(), Ok(()));
        assert_eq!(machine.flush_printer(), Ok(()));
        assert_eq!(machine.flush_cartridges(), Ok(()));
        machine.push_mouse_delta(1, -1);
        machine.set_mouse_buttons(true, false, false);
        assert!(machine.cd_audio_status().is_none());
        let machine_object: &mut dyn Machine = &mut machine;
        assert_eq!(
            machine_object.capture_state(),
            Err(SaveStateError::Unsupported)
        );
    }

    /// A byte-oriented bus that logs every byte access and interrupt
    /// acknowledge, verifying the default Motorola 68000 bridge methods.
    struct BridgeBus {
        memory: [u8; 64],
        read_log: Vec<u32>,
        write_log: Vec<(u32, u8)>,
        acknowledged_level: Option<u8>,
    }

    impl BridgeBus {
        fn new() -> Self {
            let mut memory = [0; 64];
            for (index, byte) in memory.iter_mut().enumerate() {
                *byte = index as u8;
            }
            Self {
                memory,
                read_log: Vec::new(),
                write_log: Vec::new(),
                acknowledged_level: None,
            }
        }
    }

    impl Bus for BridgeBus {
        fn read_byte(&mut self, address: u32) -> u8 {
            self.read_log.push(address);
            self.memory[address as usize]
        }

        fn write_byte(&mut self, address: u32, value: u8) {
            self.write_log.push((address, value));
            self.memory[address as usize] = value;
        }

        fn io_read_byte(&mut self, _port: u16) -> u8 {
            0
        }

        fn io_write_byte(&mut self, _port: u16, _value: u8) {}

        fn has_irq(&self) -> bool {
            false
        }

        fn acknowledge_irq(&mut self) -> u8 {
            0
        }

        fn has_nmi(&self) -> bool {
            false
        }

        fn acknowledge_nmi(&mut self) {}

        fn m68000_acknowledge_interrupt(&mut self, level: u8) -> u8 {
            self.acknowledged_level = Some(level);
            0x18 + level
        }

        fn current_cycle(&self) -> u64 {
            0
        }

        fn set_current_cycle(&mut self, _cycle: u64) {}
    }

    fn data_access(address: u32, size: M68000AccessSize) -> M68000BusAccess {
        M68000BusAccess {
            address,
            size,
            function_code: M68000FunctionCode::SupervisorData,
            cycle_kind: M68000CycleKind::Normal,
        }
    }

    #[test]
    fn m68000_read_word_is_big_endian() {
        let mut bus = BridgeBus::new();
        let value = bus
            .m68000_read(data_access(0x10, M68000AccessSize::Word))
            .unwrap();
        assert_eq!(value, 0x1011);
        assert_eq!(bus.read_log, [0x10, 0x11]);
    }

    #[test]
    fn m68000_read_byte_issues_single_read() {
        let mut bus = BridgeBus::new();
        let even = bus
            .m68000_read(data_access(0x10, M68000AccessSize::Byte))
            .unwrap();
        assert_eq!(even, 0x10);
        assert_eq!(bus.read_log, [0x10]);

        let odd = bus
            .m68000_read(data_access(0x11, M68000AccessSize::Byte))
            .unwrap();
        assert_eq!(odd, 0x11);
        assert_eq!(bus.read_log, [0x10, 0x11]);
    }

    #[test]
    fn m68000_write_word_is_big_endian() {
        let mut bus = BridgeBus::new();
        bus.m68000_write(data_access(0x20, M68000AccessSize::Word), 0xABCD)
            .unwrap();
        assert_eq!(bus.write_log, [(0x20, 0xAB), (0x21, 0xCD)]);
    }

    #[test]
    fn m68000_write_byte_issues_single_write() {
        let mut bus = BridgeBus::new();
        bus.m68000_write(data_access(0x20, M68000AccessSize::Byte), 0x00AB)
            .unwrap();
        bus.m68000_write(data_access(0x21, M68000AccessSize::Byte), 0x00CD)
            .unwrap();
        assert_eq!(bus.write_log, [(0x20, 0xAB), (0x21, 0xCD)]);
    }

    #[test]
    fn m68000_read_cpu_space_acknowledges_interrupt() {
        let mut bus = BridgeBus::new();
        let access = M68000BusAccess {
            address: 0xFF_FFF0 | (3 << 1),
            size: M68000AccessSize::Byte,
            function_code: M68000FunctionCode::CpuSpace,
            cycle_kind: M68000CycleKind::Normal,
        };
        let vector = bus.m68000_read(access).unwrap();
        assert_eq!(vector, 0x18 + 3);
        assert_eq!(bus.acknowledged_level, Some(3));
        assert!(bus.read_log.is_empty());
    }

    #[test]
    fn m68000_function_code_bits_match_pins() {
        assert_eq!(M68000FunctionCode::UserData.bits(), 1);
        assert_eq!(M68000FunctionCode::UserProgram.bits(), 2);
        assert_eq!(M68000FunctionCode::SupervisorData.bits(), 5);
        assert_eq!(M68000FunctionCode::SupervisorProgram.bits(), 6);
        assert_eq!(M68000FunctionCode::CpuSpace.bits(), 7);
    }

    #[test]
    fn machine_cpu_clock_hz_uses_cpu_mode_for_pc9801_models() {
        let cases = [
            (MachineModel::PC9801F, 4_915_200, 7_987_200),
            (MachineModel::PC9801VM, 7_991_992, 9_830_400),
            (MachineModel::PC9801VX, 7_987_200, 9_830_400),
            (MachineModel::PC9801RS, 16_000_000, 16_000_000),
            (MachineModel::PC9801RA, 20_000_000, 20_000_000),
            (MachineModel::PC9821AS, 33_000_000, 33_000_000),
            (MachineModel::PC9821AP, 66_000_000, 66_000_000),
        ];

        for (model, low_clock_hz, high_clock_hz) in cases {
            assert_eq!(model.cpu_clock_hz(CpuMode::Low), low_clock_hz);
            assert_eq!(model.cpu_clock_hz(CpuMode::High), high_clock_hz);
        }
    }

    #[test]
    fn machine_nominal_cpu_clock_hz_gives_the_sold_clocks() {
        let cases = [
            (MachineModel::PC9801F, 5_000_000, 8_000_000),
            (MachineModel::PC9801VM, 8_000_000, 10_000_000),
            (MachineModel::PC9801VX, 8_000_000, 10_000_000),
            (MachineModel::PC9801RS, 16_000_000, 16_000_000),
            (MachineModel::PC9801RA, 20_000_000, 20_000_000),
            (MachineModel::PC9821AS, 33_000_000, 33_000_000),
            (MachineModel::PC9821AP, 66_000_000, 66_000_000),
        ];

        for (model, low_clock_hz, high_clock_hz) in cases {
            assert_eq!(model.nominal_cpu_clock_hz(CpuMode::Low), low_clock_hz);
            assert_eq!(model.nominal_cpu_clock_hz(CpuMode::High), high_clock_hz);
        }
    }

    #[test]
    fn machine_pit_clock_and_lineage_follow_cpu_mode() {
        let cases = [
            (MachineModel::PC9801F, 2_457_600, 1_996_800),
            (MachineModel::PC9801VM, 1_997_998, 2_457_600),
            (MachineModel::PC9801VX, 1_996_800, 2_457_600),
            (MachineModel::PC9801RS, 1_996_800, 1_996_800),
            (MachineModel::PC9801RA, 1_996_800, 1_996_800),
            (MachineModel::PC9821AS, 1_996_800, 1_996_800),
            (MachineModel::PC9821AP, 1_996_800, 1_996_800),
        ];

        for (model, low_pit_clock_hz, high_pit_clock_hz) in cases {
            for (mode, pit_clock_hz) in [
                (CpuMode::Low, low_pit_clock_hz),
                (CpuMode::High, high_pit_clock_hz),
            ] {
                assert_eq!(model.pit_clock_hz(mode), pit_clock_hz, "{model} {mode:?}");
                assert_eq!(
                    model.is_8mhz_pit_lineage(mode),
                    pit_clock_hz < 2_000_000,
                    "{model} {mode:?} lineage"
                );
            }
        }
    }

    #[test]
    fn cpu_clock_is_a_multiple_of_the_pit_clock_of_its_lineage() {
        for (model, mode, pit_clocks) in [
            (MachineModel::PC9801F, CpuMode::Low, 2),
            (MachineModel::PC9801F, CpuMode::High, 4),
            (MachineModel::PC9801VM, CpuMode::Low, 4),
            (MachineModel::PC9801VM, CpuMode::High, 4),
            (MachineModel::PC9801VX, CpuMode::Low, 4),
            (MachineModel::PC9801VX, CpuMode::High, 4),
        ] {
            assert_eq!(
                model.cpu_clock_hz(mode),
                pit_clocks * model.pit_clock_hz(mode),
                "{model} {mode:?}"
            );
        }
    }

    #[test]
    fn hle_dos_version_round_trips_both_values() {
        for version in [HleDosVersion::Dos310, HleDosVersion::Dos620] {
            let text = version.to_string();
            assert_eq!(text.parse::<HleDosVersion>(), Ok(version));
        }
        assert_eq!(HleDosVersion::Dos310.to_string(), "3.10");
        assert_eq!(HleDosVersion::Dos620.to_string(), "6.20");
        assert_eq!(HleDosVersion::default(), HleDosVersion::Dos620);
    }

    #[test]
    fn hle_dos_version_rejects_an_unknown_value() {
        for text in ["5.00", "3.1", "6", "", "dos"] {
            assert!(text.parse::<HleDosVersion>().is_err(), "{text}");
        }
    }
}
