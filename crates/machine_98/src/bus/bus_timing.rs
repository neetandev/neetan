//! Bus timing of the PC-98: the wait states of each bus cycle class, from a timing data set in
//! nanoseconds per machine model and CPU mode, precomputed for the CPU and its clock.

use common::{CpuMode, CpuType, MachineModel};
use device::{
    egc::EGC_READ_TIMING_INDEXES,
    grcg::{GRCG_PLANE_COUNTS, GRCG_TIMING_INDEXES, grcg_timing_index},
};
use save_state::StateValidationError;

use super::{Pc9801Bus, Pc9801BusState, TraceSink};
use crate::memory::{
    MEMORY_CLASS_DISPLAY_MEMORY, MEMORY_CLASS_INDEX_MASK, MEMORY_CLASS_MAIN_MEMORY,
    MEMORY_CLASS_TABLE_SIZE, MemoryClass,
};

/// Bus clocks from the T1 clock of a bus cycle of the 8086 and the V30 to the clock of its
/// device access, the first T3 clock.
const ACCESS_CLOCKS_AFTER_T1_8086: u64 = 2;

/// Bus clocks from the Ts or T1 clock of a bus cycle of the 80286 and later CPUs to the clock of
/// its device access, the first Tc or T2 clock.
const ACCESS_CLOCKS_AFTER_T1_286: u64 = 1;

/// Bus clocks of a bus cycle of the 8086 and the V30 without wait states: T1 to T4.
const BUS_CYCLE_CLOCKS_8086: u64 = 4;

/// Bus clocks of a bus cycle of the 80286 and later CPUs without wait states: Ts or T1, and Tc
/// or T2.
const BUS_CYCLE_CLOCKS_286: u64 = 2;

/// Bus clocks from the clock in which the refresh logic samples a bus cycle to the T1 clock of
/// the cycle.
const REFRESH_SAMPLE_CLOCKS_BEFORE_T1: u64 = 1;

/// Bus clocks from the last T3 or TWait clock of a bus cycle of the 8086 and the V30 to the
/// first clock of the I/O recovery after the cycle: the recovery starts with the T4 clock.
const RECOVERY_START_CLOCKS_AFTER_LAST_WAIT_8086: u64 = 1;

/// Bus clocks from the last Tc or T2 clock of a bus cycle of the 80286 and later CPUs to the
/// first clock of the I/O recovery after the cycle: the recovery starts with the clock after the
/// cycle, an estimate.
const RECOVERY_START_CLOCKS_AFTER_LAST_WAIT_286: u64 = 1;

/// Largest number of wait states of one bus cycle. The CPU bus bridge counts the wait states of
/// a cycle in 32 bits.
const MAX_BUS_CYCLE_WAIT_CYCLES: u64 = u32::MAX as u64;

/// Nanoseconds in one second.
const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;

/// I/O port of the GRCG mode register.
const GRCG_MODE_PORT: u16 = 0x007C;

/// I/O port of the GRCG tile register.
const GRCG_TILE_PORT: u16 = 0x007E;

/// Start of graphics VRAM at A8000h.
const VRAM_START: u32 = 0xA8000;

/// End of graphics VRAM at BFFFFh, inclusive.
const VRAM_END: u32 = 0xBFFFF;

/// Start of the E-plane VRAM area at E0000h.
const E_PLANE_AREA_START: u32 = 0xE0000;

/// End of the E-plane VRAM area at E7FFFh, inclusive.
const E_PLANE_AREA_END: u32 = 0xE7FFF;

/// Number of display memory regions outside the GRCG.
const DISPLAY_MEMORY_COUNT: usize = 3;

/// Number of bus directions.
const BUS_DIRECTION_COUNT: usize = 2;

/// Number of I/O port classes.
const IO_PORT_CLASS_COUNT: usize = 2;

/// Number of kanji access modes: the code access and the dot access.
const KANJI_ACCESS_MODE_COUNT: usize = 2;

/// Refresh marks of a cycle to each memory class: main memory and open bus cycles wait for a
/// DRAM refresh, and uncached ROM cycles follow them. A display memory cycle clears the refresh
/// marks of its bus cycle.
const MEMORY_CLASS_WAITS_FOR_REFRESH: [bool; MEMORY_CLASS_TABLE_SIZE] = [true, true, false, true];

/// Display memory region of a bus cycle outside the GRCG: a const parameter of the bus
/// functions that indexes the precomputed timing tables.
pub(super) type DisplayMemory = u8;

/// Text or attribute RAM.
pub(super) const DISPLAY_TEXT_RAM: DisplayMemory = 0;

/// Graphics VRAM, and the reads of the GRCG in RMW mode.
pub(super) const DISPLAY_VRAM: DisplayMemory = 1;

/// CG window at A4000h-A4FFFh and the rest of the text board area up to A7FFFh.
pub(super) const DISPLAY_CG_WINDOW: DisplayMemory = 2;

/// Direction of a bus cycle: a const parameter of the bus functions that indexes the
/// precomputed timing tables.
pub(super) type BusDirection = u8;

/// Direction of a cycle in which the CPU reads or fetches.
pub(super) const BUS_READ: BusDirection = 0;

/// Direction of a cycle in which the CPU writes.
pub(super) const BUS_WRITE: BusDirection = 1;

/// Durations of the display memory accesses of one direction outside the GRCG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DisplayMemoryDurations {
    /// Duration of a text or attribute RAM access.
    pub(super) text_ram_nanoseconds: u64,
    /// Duration of a graphics VRAM access.
    pub(super) vram_nanoseconds: u64,
    /// Duration of a CG window access.
    pub(super) cg_window_nanoseconds: u64,
}

impl DisplayMemoryDurations {
    /// Returns the duration of an access to each display memory region, indexed by region.
    const fn by_region(self) -> [u64; DISPLAY_MEMORY_COUNT] {
        let mut durations = [0; DISPLAY_MEMORY_COUNT];
        durations[DISPLAY_TEXT_RAM as usize] = self.text_ram_nanoseconds;
        durations[DISPLAY_VRAM as usize] = self.vram_nanoseconds;
        durations[DISPLAY_CG_WINDOW as usize] = self.cg_window_nanoseconds;
        durations
    }
}

/// Durations of the GRCG and EGC accesses, indexed by the number of planes that the GRCG mode
/// register enables, from zero to four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GrcgDurations {
    /// Duration of a TCR read.
    pub(super) tcr_read_nanoseconds: [u64; GRCG_PLANE_COUNTS],
    /// Duration of a TDW or an RMW write.
    pub(super) write_nanoseconds: u64,
    /// Time from the start of a TDW write to the earliest start of the next display memory
    /// cycle.
    pub(super) tdw_write_floor_nanoseconds: [u64; GRCG_PLANE_COUNTS],
    /// Time from the start of an RMW write to the earliest start of the next display memory
    /// cycle.
    pub(super) rmw_write_floor_nanoseconds: [u64; GRCG_PLANE_COUNTS],
}

/// Timing of the display memory cycles. A bus cycle takes the wait states of its duration once.
/// The refresh of main memory runs during a display memory cycle, and the cycle clears its
/// refresh marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DisplayMemoryTiming {
    /// Durations of the reads outside the GRCG.
    pub(super) reads: DisplayMemoryDurations,
    /// Durations of the writes outside the GRCG.
    pub(super) writes: DisplayMemoryDurations,
    /// Durations of the GRCG and EGC accesses.
    pub(super) grcg: GrcgDurations,
    /// Time from the start of a text RAM, VRAM, CG window or GRCG write to the earliest start of
    /// the next display memory cycle. A GRCG write keeps the longer of this floor and its plane
    /// floor.
    pub(super) write_floor_nanoseconds: u64,
}

/// Class of an I/O port by its write timing. The value indexes the precomputed timing tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IoPortClass {
    /// Port that takes the I/O wait states only.
    Standard = 0,
    /// Mode register and tile register of the GRCG at ports 7Ch and 7Eh.
    GrcgRegisters = 1,
}

/// Every I/O port class in the order of its value.
const IO_PORT_CLASSES: [IoPortClass; IO_PORT_CLASS_COUNT] =
    [IoPortClass::Standard, IoPortClass::GrcgRegisters];

impl IoPortClass {
    /// Returns the class of `port`.
    pub(super) const fn of_port(port: u16) -> Self {
        match port {
            GRCG_MODE_PORT | GRCG_TILE_PORT => Self::GrcgRegisters,
            _ => Self::Standard,
        }
    }
}

/// Timing of the writes to one I/O port class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IoWriteTiming {
    /// Duration of a write. A duration within the I/O wait states adds no wait states.
    pub(super) write_nanoseconds: u64,
    /// Time after the end of a write cycle during which the bus stays busy. The next bus cycle
    /// of any kind, interrupt acknowledge cycles included, waits from its first clock until the
    /// recovery ends.
    pub(super) recovery_nanoseconds: u64,
}

/// Timing of the writes to each I/O port class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IoPortWriteTimings {
    /// Timing of a write to a port of the standard class.
    pub(super) standard: IoWriteTiming,
    /// Timing of a write to the GRCG mode or tile register.
    pub(super) grcg_registers: IoWriteTiming,
}

impl IoPortWriteTimings {
    /// Returns the timing of a write to a port of `class`.
    pub(super) const fn of(self, class: IoPortClass) -> IoWriteTiming {
        match class {
            IoPortClass::Standard => self.standard,
            IoPortClass::GrcgRegisters => self.grcg_registers,
        }
    }
}

/// DRAM refresh of main memory. The refresh logic requests a refresh on a fixed grid of CPU
/// clocks, locked to the CPU clock. A refresh starts at its request when no memory or I/O cycle
/// runs, and after the end of the running cycle otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DramRefresh {
    /// Period of the refresh requests.
    pub(super) period_nanoseconds: u64,
    /// Time that one refresh keeps the memory busy.
    pub(super) busy_nanoseconds: u64,
    /// Bus clocks from the last T3, TWait or Tc clock of a bus cycle to the first clock of a
    /// refresh that waited for the cycle. The count is a position in the bus cycle.
    pub(super) deferred_start_clocks: u64,
}

/// DRAM refresh resolved to CPU clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DramRefreshClocks {
    /// Period of the refresh requests in CPU clocks.
    pub(super) period_clocks: u64,
    /// CPU clocks that one refresh keeps the memory busy.
    pub(super) busy_clocks: u64,
    /// CPU clocks from the last data clock of a bus cycle to the first clock of a refresh that
    /// waited for the cycle.
    pub(super) deferred_start_clocks: u64,
}

/// Bus timing of a machine model in one CPU mode. A duration of a cycle runs from the start of
/// the T1 clock to the start of the last T3, TWait or Tc clock, the clock in which the CPU takes
/// the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BusTiming {
    /// Duration of a cycle to main RAM, a ROM or memory on an expansion board.
    pub(super) main_memory_nanoseconds: u64,
    /// Duration of a cycle to a page without memory, a ROM or a device.
    pub(super) open_bus_nanoseconds: u64,
    /// Duration of a cycle to the ITF ROM of a 486 machine. The other machines have no uncached
    /// ROM and hold the open bus duration.
    pub(super) uncached_rom_nanoseconds: u64,
    /// Timing of the display memory cycles.
    pub(super) display_memory: DisplayMemoryTiming,
    /// Duration of an I/O cycle. A word I/O access is one cycle.
    pub(super) io_nanoseconds: u64,
    /// Timing of the writes to each I/O port class.
    pub(super) io_port_writes: IoPortWriteTimings,
    /// Duration of a read of the kanji data port A9h in the dot access mode. A duration within
    /// the I/O wait states adds no wait states.
    pub(super) kanji_dot_read_nanoseconds: u64,
    /// Duration of the interrupt acknowledge cycle that reads the vector.
    pub(super) interrupt_acknowledge_nanoseconds: u64,
    /// Duration of a write to the wait port 5Fh. A duration within the I/O wait states adds no
    /// wait states.
    pub(super) wait_port_write_nanoseconds: u64,
    /// Delay of the VSYNC interrupt request IRQ 2 after the rise of the VSYNC status bit.
    pub(super) vsync_interrupt_delay_nanoseconds: u64,
    /// Delay of the timer interrupt request IRQ 0 after the terminal count of PIT counter 0.
    pub(super) timer_interrupt_delay_nanoseconds: u64,
    /// DRAM refresh of main memory.
    pub(super) refresh: DramRefresh,
    /// The CPU cache serves the reads and code fetches of main memory, and the write buffer of
    /// the CPU takes its writes. These cycles neither wait for nor defer a DRAM refresh.
    pub(super) cache_serves_main_memory: bool,
    /// CPU clocks in one bus clock. The positions in a bus cycle count bus clocks.
    pub(super) cpu_clocks_per_bus_clock: u64,
}

/// Durations of the GRCG accesses of the PC-9801VM with zero to four enabled planes in both CPU
/// modes, measured on a PC-9801VM2. The TCR read durations apply to the accesses outside a REP
/// string. Zero enabled planes take the time of one plane. A write takes the VRAM write
/// duration. A TDW write with up to two planes adds no floor past its own duration.
const PC9801VM_GRCG_DURATIONS: GrcgDurations = GrcgDurations {
    tcr_read_nanoseconds: [2_245, 2_245, 3_150, 3_925, 4_780],
    write_nanoseconds: PC9801VM_DISPLAY_WRITE_NANOSECONDS,
    tdw_write_floor_nanoseconds: [1_150, 1_150, 1_150, 2_400, 3_050],
    rmw_write_floor_nanoseconds: [2_400, 2_400, 3_800, 5_300, 6_800],
};

/// Duration of a text RAM, graphics VRAM or CG window write of the PC-9801VM, measured on a
/// PC-9801VM2.
const PC9801VM_DISPLAY_WRITE_NANOSECONDS: u64 = 1_150;

/// Display memory timing of the PC-9801VM, measured on a PC-9801VM2. The CG window writes take
/// the time of the text RAM writes.
const PC9801VM_DISPLAY_MEMORY_TIMING: DisplayMemoryTiming = DisplayMemoryTiming {
    reads: DisplayMemoryDurations {
        text_ram_nanoseconds: 1_400,
        vram_nanoseconds: 1_400,
        cg_window_nanoseconds: 1_400,
    },
    writes: DisplayMemoryDurations {
        text_ram_nanoseconds: PC9801VM_DISPLAY_WRITE_NANOSECONDS,
        vram_nanoseconds: PC9801VM_DISPLAY_WRITE_NANOSECONDS,
        cg_window_nanoseconds: PC9801VM_DISPLAY_WRITE_NANOSECONDS,
    },
    grcg: PC9801VM_GRCG_DURATIONS,
    write_floor_nanoseconds: 1_600,
};

/// Display memory timing of the PC-9801VX: the timing of the PC-9801VM with a write floor of
/// 1100 ns. The floor is an estimate after blitting benchmarks on the 80386SX model
/// PC-9801DS/U2. The plane floors of the PC-9801VM apply.
const PC9801VX_DISPLAY_MEMORY_TIMING: DisplayMemoryTiming = DisplayMemoryTiming {
    write_floor_nanoseconds: 1_100,
    ..PC9801VM_DISPLAY_MEMORY_TIMING
};

/// Plane floors of a graphics chip that writes the four planes at the same time: the number of
/// enabled planes adds no time to a GRCG or EGC write.
const PARALLEL_PLANE_FLOOR_NANOSECONDS: [u64; GRCG_PLANE_COUNTS] = [0; GRCG_PLANE_COUNTS];

/// Display memory timing of the PC-9801RS and RA: the timing of the PC-9801VX with parallel
/// plane writes. The parallel writes are an estimate after benchmarks on the 80386SX model
/// PC-9801DS/U2: a 16-bit GRCG write takes about 1.0 to 1.2 us, and four VRAM writes, an EGC
/// read and a 4-plane EGC write take about 8.1 us. A display write cycle takes longer than the
/// write floor. A sequence of writes runs at the write cycle, about 1.25 us at 16 MHz.
const PC9801RS_RA_DISPLAY_MEMORY_TIMING: DisplayMemoryTiming = DisplayMemoryTiming {
    grcg: GrcgDurations {
        tdw_write_floor_nanoseconds: PARALLEL_PLANE_FLOOR_NANOSECONDS,
        rmw_write_floor_nanoseconds: PARALLEL_PLANE_FLOOR_NANOSECONDS,
        ..PC9801VX_DISPLAY_MEMORY_TIMING.grcg
    },
    ..PC9801VX_DISPLAY_MEMORY_TIMING
};

/// Duration of a graphics VRAM read or write of the PC-9821AS and AP, an estimate after blitting
/// benchmarks on a PC-9821Ap3 with a 486DX4-100 and a PC-9821Cb with a 486SX-33. Both run a VRAM
/// bound read-modify-write test in the same time, about 0.5 us per 16-bit access, and take at
/// most about 0.55 us for a GRCG write.
const PC9821_VRAM_NANOSECONDS: u64 = 400;

/// Returns `nanoseconds`, a duration measured on a PC-9801VM2, scaled by the ratio of the
/// PC-9821 VRAM write to the PC-9801VM2 VRAM write, 400 ns to 1150 ns, and rounded to the
/// nearest nanosecond.
const fn scaled_to_pc9821(nanoseconds: u64) -> u64 {
    (nanoseconds * PC9821_VRAM_NANOSECONDS + PC9801VM_DISPLAY_WRITE_NANOSECONDS / 2)
        / PC9801VM_DISPLAY_WRITE_NANOSECONDS
}

/// Returns every duration of `durations` scaled with [`scaled_to_pc9821`].
const fn scaled_plane_durations_to_pc9821(
    durations: [u64; GRCG_PLANE_COUNTS],
) -> [u64; GRCG_PLANE_COUNTS] {
    let mut scaled = [0; GRCG_PLANE_COUNTS];
    let mut plane_count = 0;
    while plane_count < GRCG_PLANE_COUNTS {
        scaled[plane_count] = scaled_to_pc9821(durations[plane_count]);
        plane_count += 1;
    }
    scaled
}

/// Durations of the GRCG and EGC accesses of the PC-9821AS and AP, an estimate: the TCR read and
/// write durations of the PC-9801VM scaled with [`scaled_to_pc9821`], and parallel plane writes.
/// A 4-plane GRCG write takes at most about 0.55 us on average on a PC-9821Ap3.
const PC9821_GRCG_DURATIONS: GrcgDurations = GrcgDurations {
    tcr_read_nanoseconds: scaled_plane_durations_to_pc9821(
        PC9801VM_GRCG_DURATIONS.tcr_read_nanoseconds,
    ),
    write_nanoseconds: scaled_to_pc9821(PC9801VM_GRCG_DURATIONS.write_nanoseconds),
    tdw_write_floor_nanoseconds: PARALLEL_PLANE_FLOOR_NANOSECONDS,
    rmw_write_floor_nanoseconds: PARALLEL_PLANE_FLOOR_NANOSECONDS,
};

/// Display memory timing of the PC-9821AS and AP, an estimate. Graphics VRAM and the PEGC
/// windows take [`PC9821_VRAM_NANOSECONDS`] for a read and a write, and a write starts no floor
/// past its own duration. Text RAM and the CG window take the read and write durations of the
/// PC-9801VM. Every region takes the write floor of [`PC9821_VRAM_NANOSECONDS`].
const PC9821_DISPLAY_MEMORY_TIMING: DisplayMemoryTiming = DisplayMemoryTiming {
    reads: DisplayMemoryDurations {
        vram_nanoseconds: PC9821_VRAM_NANOSECONDS,
        ..PC9801VM_DISPLAY_MEMORY_TIMING.reads
    },
    writes: DisplayMemoryDurations {
        vram_nanoseconds: PC9821_VRAM_NANOSECONDS,
        ..PC9801VM_DISPLAY_MEMORY_TIMING.writes
    },
    grcg: PC9821_GRCG_DURATIONS,
    write_floor_nanoseconds: PC9821_VRAM_NANOSECONDS,
};

/// Duration of a main memory cycle of the PC-9801VM: one wait state at both CPU clocks, as
/// measured on a PC-9801VM2.
const PC9801VM_MAIN_MEMORY_NANOSECONDS: u64 = 300;

/// Duration of an open bus cycle of the PC-9801VM, measured on a PC-9801VM2.
const PC9801VM_OPEN_BUS_NANOSECONDS: u64 = 375;

/// Duration of an I/O cycle of the PC-9801VM: three wait states at 9.8304 MHz and two at
/// 7.991992 MHz, as measured on a PC-9801VM2.
const PC9801VM_IO_NANOSECONDS: u64 = 450;

/// Write timing of an I/O port without extra wait states and recovery.
const NO_EXTRA_IO_WRITE_TIMING: IoWriteTiming = IoWriteTiming {
    write_nanoseconds: 0,
    recovery_nanoseconds: 0,
};

/// Write timing of the GRCG registers of the PC-9801VM at 9.8304 MHz: five wait states, measured
/// on a PC-9801VM2.
const PC9801VM_HIGH_SPEED_GRCG_REGISTER_WRITES: IoWriteTiming = IoWriteTiming {
    write_nanoseconds: 700,
    recovery_nanoseconds: PC9801VM_GRCG_REGISTER_RECOVERY_NANOSECONDS,
};

/// Write timing of the GRCG registers of the PC-9801VM at 7.991992 MHz: five wait states,
/// measured on a PC-9801VM2.
const PC9801VM_LOW_SPEED_GRCG_REGISTER_WRITES: IoWriteTiming = IoWriteTiming {
    write_nanoseconds: 850,
    recovery_nanoseconds: PC9801VM_GRCG_REGISTER_RECOVERY_NANOSECONDS,
};

/// I/O recovery of a write to a GRCG register of the PC-9801VM, measured on a PC-9801VM2.
const PC9801VM_GRCG_REGISTER_RECOVERY_NANOSECONDS: u64 = 200;

/// Time that a write to a GRCG register of the PC-9801VM at 7.991992 MHz takes past the I/O
/// cycle, measured on a PC-9801VM2.
const PC9801VM_LOW_SPEED_GRCG_REGISTER_EXTRA_NANOSECONDS: u64 =
    PC9801VM_LOW_SPEED_GRCG_REGISTER_WRITES.write_nanoseconds - PC9801VM_IO_NANOSECONDS;

/// Write timing of the GRCG registers of the PC-9821AS and AP, an estimate. A write takes the
/// I/O cycle and the extra time of a GRCG register write of the PC-9801VM at 7.991992 MHz
/// scaled with [`scaled_to_pc9821`]. The recovery of the PC-9801VM is scaled the same way.
const PC9821_GRCG_REGISTER_WRITES: IoWriteTiming = IoWriteTiming {
    write_nanoseconds: PC9801VM_IO_NANOSECONDS
        + scaled_to_pc9821(PC9801VM_LOW_SPEED_GRCG_REGISTER_EXTRA_NANOSECONDS),
    recovery_nanoseconds: scaled_to_pc9821(
        PC9801VM_LOW_SPEED_GRCG_REGISTER_WRITES.recovery_nanoseconds,
    ),
};

/// Duration of a read of the kanji data port A9h in the dot access mode on the PC-9801VM,
/// measured on a PC-9801VM2.
const PC9801VM_KANJI_DOT_READ_NANOSECONDS: u64 = 900;

/// Duration of the interrupt acknowledge cycle of the PC-9801VM that reads the vector, fitted to
/// the interrupt entry time of a PC-9801VM2 in both CPU modes.
const PC9801VM_INTERRUPT_ACKNOWLEDGE_NANOSECONDS: u64 = 550;

/// Duration of a write to port 5Fh on the PC-9801VM: the standard I/O cycle, as measured on a
/// PC-9801VM2.
const PC9801VM_WAIT_PORT_WRITE_NANOSECONDS: u64 = 0;

/// Delay of the VSYNC interrupt of the PC-9801VM after the VSYNC status rise, fitted to the time
/// from the status edge to the INT 0Ah entry of a PC-9801VM2 in both CPU modes.
const PC9801VM_VSYNC_INTERRUPT_DELAY_NANOSECONDS: u64 = 750;

/// Delay of the timer interrupt of the PC-9801VM after the terminal count, fitted to the HLT
/// wake-up time of a PC-9801VM2 in both CPU modes.
const PC9801VM_TIMER_INTERRUPT_DELAY_NANOSECONDS: u64 = 350;

/// Duration of a cycle to the ITF ROM of a 486 machine: the access time of a flash ROM, an
/// estimate.
const UNCACHED_ROM_NANOSECONDS: u64 = 150;

/// Timing of the PC-9801VM at 9.8304 MHz, measured on a PC-9801VM2: a refresh every 160 clocks
/// that keeps the memory busy for 16 clocks. A refresh that waited for a bus cycle starts in the
/// T4 clock.
const PC9801VM_HIGH_SPEED_TIMING: BusTiming = BusTiming {
    main_memory_nanoseconds: PC9801VM_MAIN_MEMORY_NANOSECONDS,
    open_bus_nanoseconds: PC9801VM_OPEN_BUS_NANOSECONDS,
    uncached_rom_nanoseconds: PC9801VM_OPEN_BUS_NANOSECONDS,
    display_memory: PC9801VM_DISPLAY_MEMORY_TIMING,
    io_nanoseconds: PC9801VM_IO_NANOSECONDS,
    io_port_writes: IoPortWriteTimings {
        standard: NO_EXTRA_IO_WRITE_TIMING,
        grcg_registers: PC9801VM_HIGH_SPEED_GRCG_REGISTER_WRITES,
    },
    kanji_dot_read_nanoseconds: PC9801VM_KANJI_DOT_READ_NANOSECONDS,
    interrupt_acknowledge_nanoseconds: PC9801VM_INTERRUPT_ACKNOWLEDGE_NANOSECONDS,
    wait_port_write_nanoseconds: PC9801VM_WAIT_PORT_WRITE_NANOSECONDS,
    vsync_interrupt_delay_nanoseconds: PC9801VM_VSYNC_INTERRUPT_DELAY_NANOSECONDS,
    timer_interrupt_delay_nanoseconds: PC9801VM_TIMER_INTERRUPT_DELAY_NANOSECONDS,
    refresh: DramRefresh {
        period_nanoseconds: 16_275,
        busy_nanoseconds: 1_625,
        deferred_start_clocks: 1,
    },
    cache_serves_main_memory: false,
    cpu_clocks_per_bus_clock: 1,
};

/// Timing of the PC-9801VM at 7.991992 MHz, measured on a PC-9801VM2: a refresh every 128
/// clocks that keeps the memory busy for 16 clocks. A refresh that waited for a bus cycle starts
/// in the clock after the T4 clock.
const PC9801VM_LOW_SPEED_TIMING: BusTiming = BusTiming {
    io_port_writes: IoPortWriteTimings {
        standard: NO_EXTRA_IO_WRITE_TIMING,
        grcg_registers: PC9801VM_LOW_SPEED_GRCG_REGISTER_WRITES,
    },
    refresh: DramRefresh {
        period_nanoseconds: 16_016,
        busy_nanoseconds: 2_000,
        deferred_start_clocks: 2,
    },
    ..PC9801VM_HIGH_SPEED_TIMING
};

/// I/O port write timings of a model without a GRCG: port 7Ch and 7Eh take the standard
/// timing.
const NO_GRCG_IO_PORT_WRITES: IoPortWriteTimings = IoPortWriteTimings {
    standard: NO_EXTRA_IO_WRITE_TIMING,
    grcg_registers: NO_EXTRA_IO_WRITE_TIMING,
};

/// Timing of the PC-9801F at 4.9152 MHz in the 5/10 MHz clock lineage: the timing of the
/// PC-9801VM at 9.8304 MHz without a GRCG. Every value measured on a PC-9801VM2 is an estimate
/// on this model.
const PC9801F_LOW_SPEED_TIMING: BusTiming = BusTiming {
    io_port_writes: NO_GRCG_IO_PORT_WRITES,
    ..PC9801VM_HIGH_SPEED_TIMING
};

/// Timing of the PC-9801F at 7.9872 MHz in the 8 MHz clock lineage: the timing of the
/// PC-9801VM at 7.991992 MHz without a GRCG. Every value measured on a PC-9801VM2 is an
/// estimate on this model.
const PC9801F_HIGH_SPEED_TIMING: BusTiming = BusTiming {
    io_port_writes: NO_GRCG_IO_PORT_WRITES,
    ..PC9801VM_LOW_SPEED_TIMING
};

/// Main memory of the 80286 and later models without wait states. NEC documents main memory
/// without wait states for the PC-9801RA21 and the 80386SX models PC-9801ES and RS, and ASCII
/// reports it for the 80286 of the PC-9801RX2. The PC-9801VX value is an estimate.
const NO_WAIT_MAIN_MEMORY_NANOSECONDS: u64 = 0;

/// DRAM refresh of the 80286 and later models, which drive a separate refresh strobe. The
/// period of 15 us is an estimate. The busy time of 600 ns is an estimate of about 6 bus
/// clocks, after the refresh cycles of 5 to 8 clocks of the IBM PC/AT. A refresh that waited
/// for a bus cycle starts in the clock after the cycle, an estimate.
const STROBE_REFRESH: DramRefresh = DramRefresh {
    period_nanoseconds: 15_000,
    busy_nanoseconds: 600,
    deferred_start_clocks: 1,
};

/// Timing of the PC-9801VX at 9.8304 MHz in the 5/10 MHz clock lineage: the timing of the
/// PC-9801VM at 9.8304 MHz with main memory without wait states, the refresh strobe and the
/// display memory write floor of the PC-9801VX, RS and RA. The I/O, display memory, open bus,
/// kanji dot read, interrupt acknowledge and interrupt request timing measured on or fitted to a
/// PC-9801VM2 is an estimate on this model. The EGC takes the GRCG timing, also an estimate.
const PC9801VX_HIGH_SPEED_TIMING: BusTiming = BusTiming {
    main_memory_nanoseconds: NO_WAIT_MAIN_MEMORY_NANOSECONDS,
    display_memory: PC9801VX_DISPLAY_MEMORY_TIMING,
    refresh: STROBE_REFRESH,
    ..PC9801VM_HIGH_SPEED_TIMING
};

/// Timing of the PC-9801VX at 7.9872 MHz in the 8 MHz clock lineage: the timing of the
/// PC-9801VM at 7.991992 MHz with main memory without wait states, the refresh strobe and the
/// display memory write floor of the PC-9801VX, RS and RA. The I/O, display memory, open bus,
/// kanji dot read, interrupt acknowledge and interrupt request timing measured on or fitted to a
/// PC-9801VM2 is an estimate on this model. The EGC takes the GRCG timing, also an estimate.
const PC9801VX_LOW_SPEED_TIMING: BusTiming = BusTiming {
    main_memory_nanoseconds: NO_WAIT_MAIN_MEMORY_NANOSECONDS,
    display_memory: PC9801VX_DISPLAY_MEMORY_TIMING,
    refresh: STROBE_REFRESH,
    ..PC9801VM_LOW_SPEED_TIMING
};

/// Duration of a write to the wait port 5Fh on the models that support it: the minimum of
/// 0.6 us that undoc98 io_tstmp.txt documents. The set of supporting models is an estimate.
const WAIT_PORT_WRITE_NANOSECONDS: u64 = 600;

/// Timing of the PC-9801RS and RA in the 8 MHz clock lineage: the timing of the PC-9801VM at
/// 7.991992 MHz with main memory without wait states, the refresh strobe, the wait port 5Fh, the
/// display memory write floor of the PC-9801VX, RS and RA, and parallel plane writes. The I/O,
/// display memory, open bus, kanji dot read, interrupt acknowledge and interrupt request timing
/// measured on or fitted to a PC-9801VM2 is an estimate on these models. The EGC takes the GRCG
/// timing, also an estimate.
const PC9801RS_RA_TIMING: BusTiming = BusTiming {
    main_memory_nanoseconds: NO_WAIT_MAIN_MEMORY_NANOSECONDS,
    display_memory: PC9801RS_RA_DISPLAY_MEMORY_TIMING,
    wait_port_write_nanoseconds: WAIT_PORT_WRITE_NANOSECONDS,
    refresh: STROBE_REFRESH,
    ..PC9801VM_LOW_SPEED_TIMING
};

/// Timing of the PC-9821AS: the timing of the PC-9801RS and RA with the display memory and GRCG
/// register timing of the PC-9821. The internal cache of the 486 serves the reads and code
/// fetches of main memory, and its write buffer takes the writes. The model lacks a second
/// level cache: the PC-9821Ap2 is the first PC-98 486 desktop with one. Main memory without
/// wait states and the hidden cycles are an estimate.
const PC9821AS_TIMING: BusTiming = BusTiming {
    uncached_rom_nanoseconds: UNCACHED_ROM_NANOSECONDS,
    display_memory: PC9821_DISPLAY_MEMORY_TIMING,
    io_port_writes: IoPortWriteTimings {
        standard: NO_EXTRA_IO_WRITE_TIMING,
        grcg_registers: PC9821_GRCG_REGISTER_WRITES,
    },
    cache_serves_main_memory: true,
    ..PC9801RS_RA_TIMING
};

/// Timing of the PC-9821AP: the timing of the PC-9821AS. Its 486DX2 runs at twice the clock of
/// the bus.
const PC9821AP_TIMING: BusTiming = BusTiming {
    cpu_clocks_per_bus_clock: 2,
    ..PC9821AS_TIMING
};

impl BusTiming {
    /// Returns the bus timing of `machine_model` in `cpu_mode`.
    pub(super) const fn of_model(machine_model: MachineModel, cpu_mode: CpuMode) -> Self {
        match (machine_model, cpu_mode) {
            (MachineModel::PC9801F, CpuMode::High) => PC9801F_HIGH_SPEED_TIMING,
            (MachineModel::PC9801F, CpuMode::Low) => PC9801F_LOW_SPEED_TIMING,
            (MachineModel::PC9801VM, CpuMode::High) => PC9801VM_HIGH_SPEED_TIMING,
            (MachineModel::PC9801VM, CpuMode::Low) => PC9801VM_LOW_SPEED_TIMING,
            (MachineModel::PC9801VX, CpuMode::High) => PC9801VX_HIGH_SPEED_TIMING,
            (MachineModel::PC9801VX, CpuMode::Low) => PC9801VX_LOW_SPEED_TIMING,
            (MachineModel::PC9801RS | MachineModel::PC9801RA, _) => PC9801RS_RA_TIMING,
            (MachineModel::PC9821AS, _) => PC9821AS_TIMING,
            (MachineModel::PC9821AP, _) => PC9821AP_TIMING,
        }
    }
}

/// Bus timing of one machine model in one CPU mode resolved to CPU clocks at the CPU clock of
/// the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BusTimingTable {
    /// CPU clocks from the T1 clock of a bus cycle to the clock of its device access.
    access_clocks_after_t1: u64,
    /// CPU clocks from the clock in which the refresh logic samples a bus cycle to the clock of
    /// its device access.
    refresh_sample_clocks_before_access: u64,
    /// CPU clocks from the last data clock of a bus cycle to the first clock of the I/O
    /// recovery after the cycle.
    recovery_start_clocks_after_last_wait: u64,
    /// CPU clocks of a bus cycle without wait states.
    bus_cycle_clocks: u64,
    /// Wait states of a cycle by memory class. A display memory cycle takes its wait states
    /// from the display memory tables.
    memory_wait_cycles: [i64; MEMORY_CLASS_TABLE_SIZE],
    /// A cycle defers a DRAM refresh request during the cycle until its end, by direction and
    /// memory class.
    memory_defers_refresh: [[bool; MEMORY_CLASS_TABLE_SIZE]; BUS_DIRECTION_COUNT],
    /// A cycle waits for a DRAM refresh in progress, by direction and memory class.
    memory_waits_for_refresh: [[bool; MEMORY_CLASS_TABLE_SIZE]; BUS_DIRECTION_COUNT],
    /// A cycle takes no wait states and neither defers nor waits for a DRAM refresh, by
    /// direction and memory class.
    memory_cycle_is_empty: [[bool; MEMORY_CLASS_TABLE_SIZE]; BUS_DIRECTION_COUNT],
    /// Wait states of a display memory cycle outside the GRCG, by direction and region.
    display_cycle_wait_cycles: [[i64; DISPLAY_MEMORY_COUNT]; BUS_DIRECTION_COUNT],
    /// Clocks from the start of a display memory cycle outside the GRCG to the earliest start
    /// of the next display memory cycle, by direction and region.
    display_floor_clocks: [[u64; DISPLAY_MEMORY_COUNT]; BUS_DIRECTION_COUNT],
    /// Wait states of a GRCG or EGC cycle, by direction and GRCG timing index.
    grcg_cycle_wait_cycles: [[i64; GRCG_TIMING_INDEXES]; BUS_DIRECTION_COUNT],
    /// Clocks from the start of a GRCG or EGC cycle to the earliest start of the next display
    /// memory cycle, by direction and GRCG timing index.
    grcg_floor_clocks: [[u64; GRCG_TIMING_INDEXES]; BUS_DIRECTION_COUNT],
    /// Wait states of an EGC read, by EGC read timing index and GRCG timing index: the VRAM
    /// read time for a plain read and the TCR read time for a compare read.
    egc_read_wait_cycles: [[i64; GRCG_TIMING_INDEXES]; EGC_READ_TIMING_INDEXES],
    /// Wait states of an I/O cycle.
    io_cycle_wait_cycles: i64,
    /// Extra wait states of a write by I/O port class.
    io_port_write_extra_wait_cycles: [i64; IO_PORT_CLASS_COUNT],
    /// Recovery of a write by I/O port class in CPU clocks.
    io_port_write_recovery_clocks: [u64; IO_PORT_CLASS_COUNT],
    /// Extra wait states of a read of the kanji data port A9h, by kanji access mode: the code
    /// access and the dot access.
    kanji_read_extra_wait_cycles: [i64; KANJI_ACCESS_MODE_COUNT],
    /// Wait states of the interrupt acknowledge cycles of an interrupt.
    interrupt_acknowledge_wait_cycles: i64,
    /// Extra wait states of a write to the wait port 5Fh.
    wait_port_wait_cycles: i64,
    /// CPU clocks from the VSYNC status rise to the VSYNC interrupt request.
    vsync_interrupt_delay_clocks: u64,
    /// CPU clocks from the terminal count of PIT counter 0 to the timer interrupt request.
    timer_interrupt_delay_clocks: u64,
    /// DRAM refresh in CPU clocks.
    refresh: DramRefreshClocks,
}

impl BusTimingTable {
    /// Resolves `bus_timing` to CPU clocks of `cpu_type` at `cpu_clock_hz`.
    pub(super) fn new(bus_timing: &BusTiming, cpu_type: CpuType, cpu_clock_hz: u32) -> Self {
        let (access_bus_clocks, recovery_start_bus_clocks, cycle_bus_clocks) = match cpu_type {
            CpuType::I8086 | CpuType::V30 => (
                ACCESS_CLOCKS_AFTER_T1_8086,
                RECOVERY_START_CLOCKS_AFTER_LAST_WAIT_8086,
                BUS_CYCLE_CLOCKS_8086,
            ),
            CpuType::I286 | CpuType::I386 | CpuType::I486DX => (
                ACCESS_CLOCKS_AFTER_T1_286,
                RECOVERY_START_CLOCKS_AFTER_LAST_WAIT_286,
                BUS_CYCLE_CLOCKS_286,
            ),
        };
        let bus_clocks = |count: u64| count * bus_timing.cpu_clocks_per_bus_clock;
        let access_clocks_after_t1 = bus_clocks(access_bus_clocks);
        let access_wait =
            |nanoseconds| access_wait_cycles(cpu_clock_hz, access_clocks_after_t1, nanoseconds);
        let display = &bus_timing.display_memory;
        let mut display_cycle_wait_cycles = [[0; DISPLAY_MEMORY_COUNT]; BUS_DIRECTION_COUNT];
        let mut display_floor_clocks = [[0; DISPLAY_MEMORY_COUNT]; BUS_DIRECTION_COUNT];
        let mut grcg_cycle_wait_cycles = [[0; GRCG_TIMING_INDEXES]; BUS_DIRECTION_COUNT];
        let mut grcg_floor_clocks = [[0; GRCG_TIMING_INDEXES]; BUS_DIRECTION_COUNT];
        for (direction_waits, durations) in display_cycle_wait_cycles
            .iter_mut()
            .zip([display.reads, display.writes])
        {
            for (wait, nanoseconds) in direction_waits.iter_mut().zip(durations.by_region()) {
                *wait = access_wait(nanoseconds);
            }
        }
        let write_floor = nanoseconds_to_clocks(cpu_clock_hz, display.write_floor_nanoseconds);
        display_floor_clocks[BUS_WRITE as usize].fill(write_floor);
        let [read_waits, write_waits] = &mut grcg_cycle_wait_cycles;
        write_waits.fill(access_wait(display.grcg.write_nanoseconds));
        let write_floors = &mut grcg_floor_clocks[BUS_WRITE as usize];
        for plane_count in 0..GRCG_PLANE_COUNTS {
            let tcr_read_wait = access_wait(display.grcg.tcr_read_nanoseconds[plane_count]);
            for (rmw, plane_floors) in [
                (false, display.grcg.tdw_write_floor_nanoseconds),
                (true, display.grcg.rmw_write_floor_nanoseconds),
            ] {
                let index = grcg_timing_index(rmw, plane_count);
                read_waits[index] = tcr_read_wait;
                write_floors[index] =
                    nanoseconds_to_clocks(cpu_clock_hz, plane_floors[plane_count]).max(write_floor);
            }
        }
        let io_wait_cycles = access_wait(bus_timing.io_nanoseconds);
        let extra_wait = |nanoseconds| (access_wait(nanoseconds) - io_wait_cycles).max(0);
        let io_port_writes = IO_PORT_CLASSES.map(|class| bus_timing.io_port_writes.of(class));
        let mut memory_defers_refresh = [[true; MEMORY_CLASS_TABLE_SIZE]; BUS_DIRECTION_COUNT];
        let mut memory_waits_for_refresh = [MEMORY_CLASS_WAITS_FOR_REFRESH; BUS_DIRECTION_COUNT];
        if bus_timing.cache_serves_main_memory {
            let main_memory = MEMORY_CLASS_MAIN_MEMORY as usize;
            for direction in [BUS_READ, BUS_WRITE] {
                memory_defers_refresh[direction as usize][main_memory] = false;
                memory_waits_for_refresh[direction as usize][main_memory] = false;
            }
        }
        let memory_wait_cycles = [
            access_wait(bus_timing.main_memory_nanoseconds),
            access_wait(bus_timing.open_bus_nanoseconds),
            0,
            access_wait(bus_timing.uncached_rom_nanoseconds),
        ];
        let mut memory_cycle_is_empty = [[false; MEMORY_CLASS_TABLE_SIZE]; BUS_DIRECTION_COUNT];
        for (direction, empty_classes) in memory_cycle_is_empty.iter_mut().enumerate() {
            for (class, empty) in empty_classes.iter_mut().enumerate() {
                *empty = memory_wait_cycles[class] == 0
                    && !memory_defers_refresh[direction][class]
                    && !memory_waits_for_refresh[direction][class];
            }
        }
        let refresh = bus_timing.refresh;
        Self {
            access_clocks_after_t1,
            refresh_sample_clocks_before_access: bus_clocks(
                access_bus_clocks + REFRESH_SAMPLE_CLOCKS_BEFORE_T1,
            ),
            recovery_start_clocks_after_last_wait: bus_clocks(recovery_start_bus_clocks),
            bus_cycle_clocks: bus_clocks(cycle_bus_clocks),
            memory_wait_cycles,
            memory_defers_refresh,
            memory_waits_for_refresh,
            memory_cycle_is_empty,
            display_cycle_wait_cycles,
            display_floor_clocks,
            egc_read_wait_cycles: [
                [display_cycle_wait_cycles[BUS_READ as usize][DISPLAY_VRAM as usize];
                    GRCG_TIMING_INDEXES],
                grcg_cycle_wait_cycles[BUS_READ as usize],
            ],
            grcg_cycle_wait_cycles,
            grcg_floor_clocks,
            io_cycle_wait_cycles: io_wait_cycles,
            io_port_write_extra_wait_cycles: io_port_writes
                .map(|timing| extra_wait(timing.write_nanoseconds)),
            io_port_write_recovery_clocks: io_port_writes
                .map(|timing| nanoseconds_to_clocks(cpu_clock_hz, timing.recovery_nanoseconds)),
            kanji_read_extra_wait_cycles: [0, extra_wait(bus_timing.kanji_dot_read_nanoseconds)],
            interrupt_acknowledge_wait_cycles: access_wait(
                bus_timing.interrupt_acknowledge_nanoseconds,
            ),
            wait_port_wait_cycles: extra_wait(bus_timing.wait_port_write_nanoseconds),
            vsync_interrupt_delay_clocks: nanoseconds_to_clocks(
                cpu_clock_hz,
                bus_timing.vsync_interrupt_delay_nanoseconds,
            ),
            timer_interrupt_delay_clocks: nanoseconds_to_clocks(
                cpu_clock_hz,
                bus_timing.timer_interrupt_delay_nanoseconds,
            ),
            refresh: DramRefreshClocks {
                period_clocks: nanoseconds_to_clocks(cpu_clock_hz, refresh.period_nanoseconds),
                busy_clocks: nanoseconds_to_clocks(cpu_clock_hz, refresh.busy_nanoseconds),
                deferred_start_clocks: bus_clocks(refresh.deferred_start_clocks),
            },
        }
    }

    /// Returns the period of the DRAM refresh requests in CPU clocks.
    pub(super) const fn refresh_period_clocks(&self) -> u64 {
        self.refresh.period_clocks
    }

    /// Returns the largest floor of a display memory cycle in CPU clocks.
    fn max_display_floor_clocks(&self) -> u64 {
        self.display_floor_clocks
            .as_flattened()
            .iter()
            .chain(self.grcg_floor_clocks.as_flattened())
            .copied()
            .max()
            .unwrap_or(0)
    }
}

/// Returns the CPU clocks that cover `nanoseconds` at `cpu_clock_hz`, rounded up.
const fn nanoseconds_to_clocks(cpu_clock_hz: u32, nanoseconds: u64) -> u64 {
    (cpu_clock_hz as u64 * nanoseconds).div_ceil(NANOSECONDS_PER_SECOND)
}

/// Returns the wait states of a cycle whose last data clock starts `nanoseconds` after the
/// start of its T1 clock at `cpu_clock_hz`: the duration in CPU clocks, rounded up, minus the
/// `access_clocks_after_t1` clocks before the first data clock. A shorter duration takes no wait
/// states.
const fn access_wait_cycles(
    cpu_clock_hz: u32,
    access_clocks_after_t1: u64,
    nanoseconds: u64,
) -> i64 {
    nanoseconds_to_clocks(cpu_clock_hz, nanoseconds).saturating_sub(access_clocks_after_t1) as i64
}

/// Returns the larger of the clock counts `left` and `right`.
#[inline(always)]
const fn max_clocks(left: u64, right: u64) -> u64 {
    if left > right { left } else { right }
}

/// Returns the larger of the wait states `left` and `right`.
#[inline(always)]
const fn max_wait_cycles(left: i64, right: i64) -> i64 {
    if left > right { left } else { right }
}

/// Returns `wait_cycles` as the wait clocks of one bus cycle: zero for no or negative wait
/// states, and at most the largest number of wait states of one bus cycle.
#[inline(always)]
const fn bus_cycle_wait_clocks(wait_cycles: i64) -> u64 {
    let clocks = max_wait_cycles(wait_cycles, 0) as u64;
    if clocks > MAX_BUS_CYCLE_WAIT_CYCLES {
        MAX_BUS_CYCLE_WAIT_CYCLES
    } else {
        clocks
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    /// Marks the bus cycle in progress as a main memory cycle in `DIRECTION` and sets its wait
    /// states.
    #[inline(always)]
    pub(super) const fn latch_main_memory_cycle<const DIRECTION: BusDirection>(&mut self) {
        self.latch_memory_class_cycle::<DIRECTION, MEMORY_CLASS_MAIN_MEMORY>();
    }

    /// Marks the bus cycle in progress as a cycle in `DIRECTION` to the memory class of the
    /// page of `address` and sets its wait states.
    #[inline(always)]
    pub(super) const fn latch_main_memory_wait<const DIRECTION: BusDirection>(
        &mut self,
        address: u32,
    ) {
        self.latch_page_class_cycle::<DIRECTION>(self.memory.page_class(address));
    }

    /// Marks the bus cycle in progress as a cycle of the memory class `CLASS` in `DIRECTION`
    /// and sets its wait states.
    #[inline(always)]
    const fn latch_memory_class_cycle<const DIRECTION: BusDirection, const CLASS: MemoryClass>(
        &mut self,
    ) {
        self.latch_page_class_cycle::<DIRECTION>(CLASS);
    }

    /// Marks the bus cycle in progress as a cycle of the memory class `class` of a page in
    /// `DIRECTION` and sets its wait states. The masked class indexes the timing tables without
    /// a bounds check. A cycle without wait states and refresh marks after an empty bus cycle
    /// leaves the latches unchanged.
    #[inline(always)]
    const fn latch_page_class_cycle<const DIRECTION: BusDirection>(&mut self, class: MemoryClass) {
        let (class, direction) = (class as usize & MEMORY_CLASS_INDEX_MASK, DIRECTION as usize);
        if self.timing_table.memory_cycle_is_empty[direction][class] && self.bus_cycle_is_empty() {
            return;
        }
        self.begin_bus_cycle();
        let table = &self.timing_table;
        self.memory_cycle_wait_cycles = table.memory_wait_cycles[class];
        self.bus_cycle_defers_refresh |= table.memory_defers_refresh[direction][class];
        self.bus_cycle_waits_for_refresh = table.memory_waits_for_refresh[direction][class];
    }

    /// Returns true when graphics VRAM answers `address`: A8000h-BFFFFh, and E0000h-E7FFFh
    /// while the graphics board decodes it.
    #[inline(always)]
    pub(super) const fn is_vram_area(&self, address: u32) -> bool {
        matches!(address, VRAM_START..=VRAM_END | E_PLANE_AREA_START..=E_PLANE_AREA_END)
            && self.memory.page_class(address) == MEMORY_CLASS_DISPLAY_MEMORY
    }

    /// Takes the wait states of an access to `MEMORY` outside the GRCG in `DIRECTION`.
    #[inline(always)]
    pub(super) const fn add_display_memory_wait<
        const DIRECTION: BusDirection,
        const MEMORY: DisplayMemory,
    >(
        &mut self,
    ) {
        let table = &self.timing_table;
        let (direction, memory) = (DIRECTION as usize, MEMORY as usize);
        self.latch_display_cycle(
            table.display_cycle_wait_cycles[direction][memory],
            table.display_floor_clocks[direction][memory],
        );
    }

    /// Takes the wait states of an EGC read with the timing of the current EGC read mode and
    /// GRCG mode. A read starts no display memory floor.
    #[inline(always)]
    pub(super) const fn add_egc_read_wait(&mut self) {
        let wait_cycles = self.timing_table.egc_read_wait_cycles[self.egc.read_timing_index()]
            [self.grcg.timing_index()];
        self.latch_display_cycle(wait_cycles, 0);
    }

    /// Takes the wait states of a doubleword access to `MEMORY` outside the GRCG in
    /// `DIRECTION`: two 16-bit bus cycles.
    #[inline(always)]
    pub(super) const fn add_display_memory_dword_wait<
        const DIRECTION: BusDirection,
        const MEMORY: DisplayMemory,
    >(
        &mut self,
    ) {
        self.add_display_memory_wait::<DIRECTION, MEMORY>();
        self.begin_bus_cycle();
        self.add_display_memory_wait::<DIRECTION, MEMORY>();
    }

    /// Takes the wait states of a GRCG or EGC access in `DIRECTION` with the timing of the
    /// current GRCG mode.
    #[inline(always)]
    pub(super) const fn add_grcg_wait<const DIRECTION: BusDirection>(&mut self) {
        let index = self.grcg.timing_index();
        let table = &self.timing_table;
        let direction = DIRECTION as usize;
        self.latch_display_cycle(
            table.grcg_cycle_wait_cycles[direction][index],
            table.grcg_floor_clocks[direction][index],
        );
    }

    /// Takes the wait states of a display memory access: sets `cycle_wait_cycles` for the bus
    /// cycle in progress, marks the cycle to wait for the display memory floor and to start a
    /// floor of `floor_clocks`, and clears its refresh marks. The cycle waits for the floor of
    /// the last earlier display memory cycle of the instruction.
    #[inline(always)]
    const fn latch_display_cycle(&mut self, cycle_wait_cycles: i64, floor_clocks: u64) {
        let floor_wait_clocks = self
            .earlier_cycles_display_floor_end_clocks
            .saturating_sub(self.earlier_cycles_clocks);
        self.pending_wait_cycles += floor_wait_clocks as i64;
        self.display_cycle_wait_cycles = cycle_wait_cycles;
        self.bus_cycle_waits_for_display_floor = true;
        self.bus_cycle_display_start_clocks = self.earlier_cycles_clocks + floor_wait_clocks;
        self.bus_cycle_display_floor_clocks = floor_clocks;
        self.bus_cycle_defers_refresh = false;
        self.bus_cycle_waits_for_refresh = false;
    }

    /// Returns true when the bus cycle in progress holds no wait states, no refresh marks and
    /// no display memory floor. Its start leaves the bus state unchanged then.
    #[inline(always)]
    const fn bus_cycle_is_empty(&self) -> bool {
        (self.memory_cycle_wait_cycles | self.display_cycle_wait_cycles | self.io_cycle_wait_cycles)
            == 0
            && !(self.bus_cycle_defers_refresh
                | self.bus_cycle_waits_for_refresh
                | self.bus_cycle_waits_for_display_floor)
            && (self.bus_cycle_display_start_clocks | self.bus_cycle_display_floor_clocks) == 0
    }

    /// Returns true when the bus cycle in progress and the earlier bus cycles of the
    /// instruction hold no wait states, no refresh marks, no I/O recovery and no display
    /// memory floor.
    #[inline(always)]
    pub(super) const fn bus_cycles_are_empty(&self) -> bool {
        self.bus_cycle_is_empty()
            && self.bus_cycle_io_recovery_clocks == 0
            && !(self.earlier_cycles_defer_refresh
                | self.earlier_cycles_wait_for_refresh
                | self.earlier_cycles_wait_for_display_floor)
            && (self.earlier_cycles_clocks | self.earlier_cycles_display_floor_end_clocks) == 0
    }

    /// Returns the wait states of a bus cycle without wait states, refresh marks, I/O recovery
    /// and display memory floor, whose device access runs in the current cycle: the wait
    /// states until the I/O recovery ends.
    #[inline(always)]
    pub(super) const fn empty_bus_cycle_wait_cycles(&self) -> i64 {
        let t1_cycle = self
            .current_cycle
            .saturating_sub(self.timing_table.access_clocks_after_t1);
        self.io_recovery_until.saturating_sub(t1_cycle) as i64
    }

    /// Starts the next bus cycle of an instruction: adds the wait states of the cycle in
    /// progress to the pending wait states, advances the clocks of the earlier cycles and keeps
    /// the refresh and floor marks of the cycle for the drain. The 386 and the 486 drain their
    /// wait states once per instruction or per iteration of a repeated string instruction. The
    /// other CPUs drain every bus cycle and start each cycle with empty latches.
    #[inline(always)]
    pub(super) const fn begin_bus_cycle(&mut self) {
        let cycle_wait_cycles = self.memory_cycle_wait_cycles
            + self.display_cycle_wait_cycles
            + self.io_cycle_wait_cycles;
        self.pending_wait_cycles += cycle_wait_cycles;
        self.memory_cycle_wait_cycles = 0;
        self.display_cycle_wait_cycles = 0;
        self.io_cycle_wait_cycles = 0;
        let display = self.bus_cycle_waits_for_display_floor as u64;
        let cycle_wait_clocks = cycle_wait_cycles as u64;
        self.earlier_cycles_clocks = max_clocks(
            self.earlier_cycles_clocks + cycle_wait_clocks,
            (self.bus_cycle_display_start_clocks
                + self.timing_table.bus_cycle_clocks
                + cycle_wait_clocks)
                * display,
        );
        self.earlier_cycles_display_floor_end_clocks = max_clocks(
            self.earlier_cycles_display_floor_end_clocks,
            self.bus_cycle_display_start_clocks + self.bus_cycle_display_floor_clocks,
        );
        self.earlier_cycles_defer_refresh |= self.bus_cycle_defers_refresh;
        self.earlier_cycles_wait_for_refresh |= self.bus_cycle_waits_for_refresh;
        self.earlier_cycles_wait_for_display_floor |= self.bus_cycle_waits_for_display_floor;
        self.bus_cycle_defers_refresh = false;
        self.bus_cycle_waits_for_refresh = false;
        self.bus_cycle_waits_for_display_floor = false;
        self.bus_cycle_display_start_clocks = 0;
        self.bus_cycle_display_floor_clocks = 0;
    }

    /// Drops the main memory wait states and the refresh marks of the bus cycle in progress,
    /// before an access splits into bus cycles of its own.
    #[inline(always)]
    pub(super) const fn discard_bus_cycle_latch(&mut self) {
        self.memory_cycle_wait_cycles = 0;
        self.bus_cycle_defers_refresh = false;
        self.bus_cycle_waits_for_refresh = false;
    }

    /// Takes the extra wait states of a read of the kanji data port A9h in the current kanji
    /// access mode.
    #[inline(always)]
    pub(super) const fn add_kanji_read_wait(&mut self) {
        let dot_access = self.display_control.is_kac_dot_access_mode() as usize;
        self.pending_wait_cycles += self.timing_table.kanji_read_extra_wait_cycles[dot_access];
    }

    /// Takes the wait states of the interrupt acknowledge cycles of an interrupt.
    #[inline(always)]
    pub(super) const fn add_interrupt_acknowledge_wait(&mut self) {
        self.pending_wait_cycles += self.timing_table.interrupt_acknowledge_wait_cycles;
    }

    /// Marks the bus cycle in progress as an I/O cycle.
    #[inline(always)]
    pub(super) const fn latch_io_cycle(&mut self) {
        self.begin_bus_cycle();
        self.bus_cycle_defers_refresh = true;
        self.bus_cycle_waits_for_refresh = true;
    }

    /// Sets the I/O wait states of the bus cycle in progress. A word access is one cycle.
    #[inline(always)]
    pub(super) const fn add_io_wait(&mut self) {
        self.io_cycle_wait_cycles = self.timing_table.io_cycle_wait_cycles;
    }

    /// Returns the extra wait states of a write to the wait port 5Fh.
    #[inline(always)]
    pub(super) const fn wait_port_wait_cycles(&self) -> i64 {
        self.timing_table.wait_port_wait_cycles
    }

    /// Returns the CPU clocks from the VSYNC status rise to the VSYNC interrupt request.
    pub(super) const fn vsync_interrupt_delay_clocks(&self) -> u64 {
        self.timing_table.vsync_interrupt_delay_clocks
    }

    /// Returns the CPU clocks from the terminal count of PIT counter 0 to the timer interrupt
    /// request.
    pub(super) const fn timer_interrupt_delay_clocks(&self) -> u64 {
        self.timing_table.timer_interrupt_delay_clocks
    }

    /// Returns the cycle in which the write pulse of the I/O write in progress ends. The I/O
    /// recovery starts in the same cycle.
    pub(super) fn io_write_end_cycle(&self) -> u64 {
        let wait_cycles = self.io_cycle_wait_cycles + self.pending_wait_cycles;
        self.current_cycle
            + wait_cycles.max(0).unsigned_abs()
            + self.timing_table.recovery_start_clocks_after_last_wait
    }

    /// Takes the extra wait states of a write to `port` and marks the recovery of its port
    /// class for the end of the bus cycle in progress. The byte writes of a word cycle mark the
    /// longest recovery of their ports.
    #[inline(always)]
    pub(super) const fn latch_io_port_write(&mut self, port: u16) {
        let class = IoPortClass::of_port(port) as usize;
        self.pending_wait_cycles += self.timing_table.io_port_write_extra_wait_cycles[class];
        self.bus_cycle_io_recovery_clocks = max_clocks(
            self.bus_cycle_io_recovery_clocks,
            self.timing_table.io_port_write_recovery_clocks[class],
        );
    }

    /// Returns the pending wait states, the wait states of the bus cycle in progress and the
    /// wait states that the DRAM refresh, the I/O recovery and the display memory floor add to
    /// it, and clears them.
    #[inline(never)]
    pub(super) const fn drain_latched_wait_cycles(&mut self) -> i64 {
        let cycles = self.pending_wait_cycles
            + self.memory_cycle_wait_cycles
            + self.display_cycle_wait_cycles
            + self.io_cycle_wait_cycles;
        self.pending_wait_cycles = 0;
        self.memory_cycle_wait_cycles = 0;
        self.display_cycle_wait_cycles = 0;
        self.io_cycle_wait_cycles = 0;
        cycles + self.take_bus_busy_wait_cycles(cycles)
    }

    /// Returns the wait states that the DRAM refresh, the I/O recovery and the display memory
    /// floor add to the bus cycle whose device access runs in the current cycle with
    /// `wait_cycles` other wait states, starts the recovery and the floor of the cycle, and
    /// clears the marks of the cycle.
    ///
    /// The bus evaluates the refresh, the recovery and the floor at the device access of each
    /// bus cycle. The time between two cycles needs no events, and a halted CPU sees no
    /// refresh. Every bus cycle waits from its T1 clock until the I/O recovery ends. A display
    /// memory cycle also waits from its T1 clock until the display memory floor ends, and its
    /// own floor counts from its delayed start. A cycle that waits for more than one of them
    /// waits until the last one ends.
    pub(super) const fn take_bus_busy_wait_cycles(&mut self, wait_cycles: i64) -> i64 {
        let defers = self.bus_cycle_defers_refresh | self.earlier_cycles_defer_refresh;
        let waits = self.bus_cycle_waits_for_refresh | self.earlier_cycles_wait_for_refresh;
        let recovery_clocks = self.bus_cycle_io_recovery_clocks;
        let waits_for_display_floor = (self.bus_cycle_waits_for_display_floor
            | self.earlier_cycles_wait_for_display_floor)
            as u64;
        let display_floor_end_clocks = max_clocks(
            self.bus_cycle_display_start_clocks + self.bus_cycle_display_floor_clocks,
            self.earlier_cycles_display_floor_end_clocks,
        );
        self.bus_cycle_defers_refresh = false;
        self.bus_cycle_waits_for_refresh = false;
        self.bus_cycle_io_recovery_clocks = 0;
        self.bus_cycle_waits_for_display_floor = false;
        self.bus_cycle_display_start_clocks = 0;
        self.bus_cycle_display_floor_clocks = 0;
        self.earlier_cycles_clocks = 0;
        self.earlier_cycles_defer_refresh = false;
        self.earlier_cycles_wait_for_refresh = false;
        self.earlier_cycles_wait_for_display_floor = false;
        self.earlier_cycles_display_floor_end_clocks = 0;
        let t1_cycle = self
            .current_cycle
            .saturating_sub(self.timing_table.access_clocks_after_t1);
        let display_floor_wait_cycles =
            self.display_floor_until.saturating_sub(t1_cycle) * waits_for_display_floor;
        let busy_end_wait_cycles = max_clocks(
            self.io_recovery_until.saturating_sub(t1_cycle),
            display_floor_wait_cycles,
        ) as i64;
        let busy_wait_cycles = if defers {
            self.take_dram_refresh_wait_cycles(waits, wait_cycles, busy_end_wait_cycles)
        } else {
            busy_end_wait_cycles
        };
        let start_cycle = t1_cycle + max_wait_cycles(busy_wait_cycles, 0) as u64;
        self.display_floor_until = max_clocks(
            self.display_floor_until,
            (start_cycle + display_floor_end_clocks) * waits_for_display_floor,
        );
        if recovery_clocks != 0 {
            let cycle_wait_cycles = bus_cycle_wait_clocks(wait_cycles + busy_wait_cycles);
            self.io_recovery_until = self.current_cycle
                + cycle_wait_cycles
                + self.timing_table.recovery_start_clocks_after_last_wait
                + recovery_clocks;
        }
        busy_wait_cycles
    }

    /// Returns the wait states of the bus cycle in progress until the refresh in progress, the
    /// I/O recovery and the display memory floor end, and starts the refreshes that the cycle
    /// defers. `waits` marks a cycle that waits for a refresh, `wait_cycles` are the other wait
    /// states of the cycle and `busy_end_wait_cycles` the wait states until the I/O recovery
    /// and the display memory floor end.
    ///
    /// The refresh logic samples a memory or I/O cycle in the bus clock before its T1 clock.
    /// The requests up to the sample clock start their refresh at the request or after the
    /// refresh before them. A cycle that waits for a refresh waits from the sample clock until
    /// the refresh in progress ends. All requests after the sample clock up to the last data
    /// clock of the cycle merge into one refresh after the cycle, and the next request is the
    /// first grid cycle after the cycle.
    const fn take_dram_refresh_wait_cycles(
        &mut self,
        waits: bool,
        wait_cycles: i64,
        busy_end_wait_cycles: i64,
    ) -> i64 {
        let refresh = self.timing_table.refresh;
        let sample_cycle = self
            .current_cycle
            .saturating_sub(self.timing_table.refresh_sample_clocks_before_access);
        while self.dram_refresh_request_cycle <= sample_cycle {
            if self.dram_refresh_busy_until <= self.dram_refresh_request_cycle {
                let skipped =
                    (sample_cycle - self.dram_refresh_request_cycle) / refresh.period_clocks;
                self.dram_refresh_request_cycle += skipped * refresh.period_clocks;
            }
            let refresh_start = max_clocks(
                self.dram_refresh_request_cycle,
                self.dram_refresh_busy_until,
            );
            self.dram_refresh_busy_until = refresh_start + refresh.busy_clocks;
            self.dram_refresh_request_cycle += refresh.period_clocks;
        }
        let refresh_wait_cycles =
            self.dram_refresh_busy_until.saturating_sub(sample_cycle) as i64 * waits as i64;
        let busy_wait_cycles = max_wait_cycles(refresh_wait_cycles, busy_end_wait_cycles);
        let cycle_wait_cycles = bus_cycle_wait_clocks(wait_cycles + busy_wait_cycles);
        let last_cycle = self.current_cycle + cycle_wait_cycles;
        if self.dram_refresh_request_cycle <= last_cycle {
            let refresh_start = max_clocks(
                last_cycle + refresh.deferred_start_clocks,
                self.dram_refresh_busy_until,
            );
            self.dram_refresh_busy_until = refresh_start + refresh.busy_clocks;
            let merged_requests =
                (last_cycle - self.dram_refresh_request_cycle) / refresh.period_clocks + 1;
            self.dram_refresh_request_cycle += merged_requests * refresh.period_clocks;
        }
        busy_wait_cycles
    }

    /// Validates the bus timing fields of `state` against the timing of the machine
    /// model of this bus.
    pub(super) fn validate_bus_timing_state(
        &self,
        state: &Pc9801BusState,
    ) -> Result<(), StateValidationError> {
        let table = &self.timing_table;
        if state.memory_cycle_wait_cycles != 0
            && !table
                .memory_wait_cycles
                .contains(&state.memory_cycle_wait_cycles)
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid main memory wait latch",
            ));
        }
        if state.display_cycle_wait_cycles != 0
            && !table
                .display_cycle_wait_cycles
                .as_flattened()
                .iter()
                .chain(table.grcg_cycle_wait_cycles.as_flattened())
                .any(|&wait_cycles| wait_cycles == state.display_cycle_wait_cycles)
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid display memory wait latch",
            ));
        }
        if state.bus_cycle_display_floor_clocks != 0
            && !table
                .display_floor_clocks
                .as_flattened()
                .iter()
                .chain(table.grcg_floor_clocks.as_flattened())
                .any(|&floor_clocks| floor_clocks == state.bus_cycle_display_floor_clocks)
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid display memory floor latch",
            ));
        }
        let earlier_floor_limit = state
            .earlier_cycles_clocks
            .checked_add(table.max_display_floor_clocks());
        if state.earlier_cycles_clocks > MAX_BUS_CYCLE_WAIT_CYCLES
            || !earlier_floor_limit.is_some_and(|limit| {
                state.earlier_cycles_display_floor_end_clocks <= limit
                    && state.bus_cycle_display_start_clocks <= limit
            })
        {
            return Err(StateValidationError::new(
                "PC-98 state has display memory cycles of an instruction out of range",
            ));
        }
        if state.io_cycle_wait_cycles != 0
            && state.io_cycle_wait_cycles != self.timing_table.io_cycle_wait_cycles
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid I/O wait latch",
            ));
        }
        let class_recovery_clocks = self.timing_table.io_port_write_recovery_clocks;
        let recovery_clocks = class_recovery_clocks.into_iter().max().unwrap_or(0);
        if state.bus_cycle_io_recovery_clocks != 0
            && !class_recovery_clocks.contains(&state.bus_cycle_io_recovery_clocks)
        {
            return Err(StateValidationError::new(
                "PC-98 state has an invalid I/O recovery latch",
            ));
        }
        let recovery_limit = state.current_cycle.checked_add(
            MAX_BUS_CYCLE_WAIT_CYCLES
                + self.timing_table.recovery_start_clocks_after_last_wait
                + recovery_clocks,
        );
        let recovery_in_range = if recovery_clocks == 0 {
            state.io_recovery_until == 0
        } else {
            recovery_limit.is_some_and(|limit| state.io_recovery_until <= limit)
        };
        if !recovery_in_range {
            return Err(StateValidationError::new(
                "PC-98 state has an I/O recovery out of range",
            ));
        }
        let floor_limit = recovery_limit
            .and_then(|limit| limit.checked_add(self.timing_table.max_display_floor_clocks()));
        if !floor_limit.is_some_and(|limit| state.display_floor_until <= limit) {
            return Err(StateValidationError::new(
                "PC-98 state has a display memory floor out of range",
            ));
        }
        let refresh = self.timing_table.refresh;
        if state.dram_refresh_request_cycle == 0
            || !state
                .dram_refresh_request_cycle
                .is_multiple_of(refresh.period_clocks)
        {
            return Err(StateValidationError::new(
                "PC-98 state has a DRAM refresh request off the refresh grid",
            ));
        }
        let request_limit = state
            .current_cycle
            .checked_add(MAX_BUS_CYCLE_WAIT_CYCLES + refresh.period_clocks);
        let busy_limit = state
            .dram_refresh_request_cycle
            .checked_add(refresh.busy_clocks + refresh.deferred_start_clocks);
        let evaluation_limit = state.current_cycle.checked_add(
            MAX_BUS_CYCLE_WAIT_CYCLES
                + 2 * refresh.period_clocks
                + refresh.busy_clocks
                + refresh.deferred_start_clocks,
        );
        let in_range = match (request_limit, busy_limit, evaluation_limit) {
            (Some(request_limit), Some(busy_limit), Some(_)) => {
                state.dram_refresh_request_cycle <= request_limit
                    && state.dram_refresh_busy_until <= busy_limit
            }
            _ => false,
        };
        if !in_range {
            return Err(StateValidationError::new(
                "PC-98 state has DRAM refresh cycles out of range",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use common::{Bus, CpuMode, MachineModel};
    use device::disk::{HddFormat, HddGeometry, HddImage};

    use super::*;
    use crate::{NoTrace, memory::MEMORY_CLASS_OPEN_BUS};

    /// Audio sample rate of the test buses.
    const SAMPLE_RATE: u32 = 48_000;
    /// Address in main RAM.
    const RAM_ADDRESS: u32 = 0x30000;
    /// Address in text RAM.
    const TEXT_RAM_ADDRESS: u32 = 0xA1000;
    /// Address in graphics VRAM.
    const VRAM_ADDRESS: u32 = 0xA8000;
    /// I/O port of the system PPI.
    const IO_PORT: u16 = 0x0042;
    /// Address in the CG window.
    const CG_WINDOW_ADDRESS: u32 = 0xA4000;

    /// Creates a bus of `machine_model` in `cpu_mode`.
    fn bus(machine_model: MachineModel, cpu_mode: CpuMode) -> Pc9801Bus<NoTrace> {
        Pc9801Bus::new(machine_model, cpu_mode, SAMPLE_RATE)
    }

    /// Runs the device access of a bus cycle with its T1 clock at `start_cycle` and returns
    /// the wait states of the cycle.
    fn cycle(
        bus: &mut Pc9801Bus<NoTrace>,
        start_cycle: u64,
        access: impl FnOnce(&mut Pc9801Bus<NoTrace>),
    ) -> i64 {
        bus.set_current_cycle(start_cycle + bus.timing_table.access_clocks_after_t1);
        access(bus);
        bus.drain_wait_cycles()
    }

    /// Returns the deferred refresh start of the PC-9801VM in `cpu_mode`.
    fn deferred_refresh_start_clocks(cpu_mode: CpuMode) -> u64 {
        BusTiming::of_model(MachineModel::PC9801VM, cpu_mode)
            .refresh
            .deferred_start_clocks
    }

    /// Runs a main RAM read cycle with its T1 clock at `start_cycle`.
    fn ram_read(bus: &mut Pc9801Bus<NoTrace>, start_cycle: u64) -> i64 {
        cycle(bus, start_cycle, |bus| {
            bus.read_byte(RAM_ADDRESS);
        })
    }

    /// Every machine model.
    const MACHINE_MODELS: [MachineModel; 7] = [
        MachineModel::PC9801F,
        MachineModel::PC9801VM,
        MachineModel::PC9801VX,
        MachineModel::PC9801RS,
        MachineModel::PC9801RA,
        MachineModel::PC9821AS,
        MachineModel::PC9821AP,
    ];

    /// Every CPU mode.
    const CPU_MODES: [CpuMode; 2] = [CpuMode::High, CpuMode::Low];

    #[test]
    fn timing_of_the_pc9801vm_follows_the_cpu_mode() {
        for (cpu_mode, grcg_register_write_nanoseconds, refresh) in [
            (
                CpuMode::High,
                700,
                DramRefresh {
                    period_nanoseconds: 16_275,
                    busy_nanoseconds: 1_625,
                    deferred_start_clocks: 1,
                },
            ),
            (
                CpuMode::Low,
                850,
                DramRefresh {
                    period_nanoseconds: 16_016,
                    busy_nanoseconds: 2_000,
                    deferred_start_clocks: 2,
                },
            ),
        ] {
            let expected = BusTiming {
                main_memory_nanoseconds: 300,
                open_bus_nanoseconds: 375,
                uncached_rom_nanoseconds: 375,
                display_memory: DisplayMemoryTiming {
                    reads: DisplayMemoryDurations {
                        text_ram_nanoseconds: 1_400,
                        vram_nanoseconds: 1_400,
                        cg_window_nanoseconds: 1_400,
                    },
                    writes: DisplayMemoryDurations {
                        text_ram_nanoseconds: 1_150,
                        vram_nanoseconds: 1_150,
                        cg_window_nanoseconds: 1_150,
                    },
                    grcg: GrcgDurations {
                        tcr_read_nanoseconds: [2_245, 2_245, 3_150, 3_925, 4_780],
                        write_nanoseconds: 1_150,
                        tdw_write_floor_nanoseconds: [1_150, 1_150, 1_150, 2_400, 3_050],
                        rmw_write_floor_nanoseconds: [2_400, 2_400, 3_800, 5_300, 6_800],
                    },
                    write_floor_nanoseconds: 1_600,
                },
                io_nanoseconds: 450,
                io_port_writes: IoPortWriteTimings {
                    standard: IoWriteTiming {
                        write_nanoseconds: 0,
                        recovery_nanoseconds: 0,
                    },
                    grcg_registers: IoWriteTiming {
                        write_nanoseconds: grcg_register_write_nanoseconds,
                        recovery_nanoseconds: 200,
                    },
                },
                kanji_dot_read_nanoseconds: 900,
                interrupt_acknowledge_nanoseconds: PC9801VM_INTERRUPT_ACKNOWLEDGE_NANOSECONDS,
                wait_port_write_nanoseconds: 0,
                vsync_interrupt_delay_nanoseconds: PC9801VM_VSYNC_INTERRUPT_DELAY_NANOSECONDS,
                timer_interrupt_delay_nanoseconds: PC9801VM_TIMER_INTERRUPT_DELAY_NANOSECONDS,
                refresh,
                cache_serves_main_memory: false,
                cpu_clocks_per_bus_clock: 1,
            };
            assert_eq!(
                BusTiming::of_model(MachineModel::PC9801VM, cpu_mode),
                expected,
                "{cpu_mode:?}"
            );
        }
    }

    #[test]
    fn other_models_take_the_pc9801vm_timing_of_their_clock_lineage() {
        let vm_high = BusTiming::of_model(MachineModel::PC9801VM, CpuMode::High);
        let vm_low = BusTiming::of_model(MachineModel::PC9801VM, CpuMode::Low);
        let without_grcg = |timing: BusTiming| BusTiming {
            io_port_writes: IoPortWriteTimings {
                standard: timing.io_port_writes.standard,
                grcg_registers: timing.io_port_writes.standard,
            },
            ..timing
        };
        let strobe_refresh = DramRefresh {
            period_nanoseconds: 15_000,
            busy_nanoseconds: 600,
            deferred_start_clocks: 1,
        };
        let vx_display_memory = DisplayMemoryTiming {
            write_floor_nanoseconds: PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS,
            ..vm_high.display_memory
        };
        let vx_high = BusTiming {
            main_memory_nanoseconds: 0,
            display_memory: vx_display_memory,
            refresh: strobe_refresh,
            ..vm_high
        };
        let vx_low = BusTiming {
            main_memory_nanoseconds: 0,
            display_memory: vx_display_memory,
            refresh: strobe_refresh,
            ..vm_low
        };
        let rs_ra = BusTiming {
            display_memory: DisplayMemoryTiming {
                grcg: GrcgDurations {
                    tdw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
                    rmw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
                    ..vx_display_memory.grcg
                },
                ..vx_display_memory
            },
            wait_port_write_nanoseconds: 600,
            ..vx_low
        };
        let pc9821as = BusTiming {
            uncached_rom_nanoseconds: 150,
            display_memory: EXPECTED_PC9821_DISPLAY_MEMORY_TIMING,
            io_port_writes: IoPortWriteTimings {
                standard: rs_ra.io_port_writes.standard,
                grcg_registers: EXPECTED_PC9821_GRCG_REGISTER_WRITES,
            },
            cache_serves_main_memory: true,
            ..rs_ra
        };
        let pc9821ap = BusTiming {
            cpu_clocks_per_bus_clock: 2,
            ..pc9821as
        };
        for (machine_model, cpu_mode, expected) in [
            (MachineModel::PC9801F, CpuMode::Low, without_grcg(vm_high)),
            (MachineModel::PC9801F, CpuMode::High, without_grcg(vm_low)),
            (MachineModel::PC9801VX, CpuMode::High, vx_high),
            (MachineModel::PC9801VX, CpuMode::Low, vx_low),
            (MachineModel::PC9801RS, CpuMode::High, rs_ra),
            (MachineModel::PC9801RA, CpuMode::Low, rs_ra),
            (MachineModel::PC9821AS, CpuMode::High, pc9821as),
            (MachineModel::PC9821AP, CpuMode::Low, pc9821ap),
        ] {
            assert_eq!(
                BusTiming::of_model(machine_model, cpu_mode),
                expected,
                "{machine_model:?} {cpu_mode:?}"
            );
        }
    }

    /// Display memory write floor of the PC-9801VX, RS and RA.
    const PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS: u64 = 1_100;

    /// Expected duration of a graphics VRAM access of the PC-9821AS and AP.
    const EXPECTED_PC9821_VRAM_NANOSECONDS: u64 = 400;

    /// Expected display memory timing of the PC-9821AS and AP: the TCR read and GRCG write
    /// durations of the PC-9801VM scaled by 400/1150 and rounded to the nearest nanosecond, and
    /// no plane floors.
    const EXPECTED_PC9821_DISPLAY_MEMORY_TIMING: DisplayMemoryTiming = DisplayMemoryTiming {
        reads: DisplayMemoryDurations {
            text_ram_nanoseconds: 1_400,
            vram_nanoseconds: EXPECTED_PC9821_VRAM_NANOSECONDS,
            cg_window_nanoseconds: 1_400,
        },
        writes: DisplayMemoryDurations {
            text_ram_nanoseconds: 1_150,
            vram_nanoseconds: EXPECTED_PC9821_VRAM_NANOSECONDS,
            cg_window_nanoseconds: 1_150,
        },
        grcg: GrcgDurations {
            tcr_read_nanoseconds: [781, 781, 1_096, 1_365, 1_663],
            write_nanoseconds: EXPECTED_PC9821_VRAM_NANOSECONDS,
            tdw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
            rmw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
        },
        write_floor_nanoseconds: EXPECTED_PC9821_VRAM_NANOSECONDS,
    };

    /// Expected write timing of the GRCG registers of the PC-9821AS and AP: the I/O cycle of
    /// 450 ns and the 400 ns past it of the PC-9801VM at 7.991992 MHz scaled by 400/1150, and the
    /// recovery of 200 ns scaled the same way.
    const EXPECTED_PC9821_GRCG_REGISTER_WRITES: IoWriteTiming = IoWriteTiming {
        write_nanoseconds: 589,
        recovery_nanoseconds: 70,
    };

    #[test]
    fn every_model_resolves_its_waits_for_its_cpu_and_clock() {
        // Model, mode, memory waits by class, I/O, display read and display write waits of text
        // RAM, VRAM and the CG window, refresh period and busy clocks.
        for (machine_model, cpu_mode, memory, io, read, write, refresh) in [
            (
                MachineModel::PC9801F,
                CpuMode::Low,
                [0, 0, 0, 0],
                1,
                [5; 3],
                [4; 3],
                (80, 8),
            ),
            (
                MachineModel::PC9801F,
                CpuMode::High,
                [1, 1, 0, 1],
                2,
                [10; 3],
                [8; 3],
                (128, 16),
            ),
            (
                MachineModel::PC9801VM,
                CpuMode::High,
                [1, 2, 0, 2],
                3,
                [12; 3],
                [10; 3],
                (160, 16),
            ),
            (
                MachineModel::PC9801VM,
                CpuMode::Low,
                [1, 1, 0, 1],
                2,
                [10; 3],
                [8; 3],
                (128, 16),
            ),
            (
                MachineModel::PC9801VX,
                CpuMode::High,
                [0, 3, 0, 3],
                4,
                [13; 3],
                [11; 3],
                (148, 6),
            ),
            (
                MachineModel::PC9801VX,
                CpuMode::Low,
                [0, 2, 0, 2],
                3,
                [11; 3],
                [9; 3],
                (120, 5),
            ),
            (
                MachineModel::PC9801RS,
                CpuMode::High,
                [0, 5, 0, 5],
                7,
                [22; 3],
                [18; 3],
                (240, 10),
            ),
            (
                MachineModel::PC9801RA,
                CpuMode::High,
                [0, 7, 0, 7],
                8,
                [27; 3],
                [22; 3],
                (300, 12),
            ),
            (
                MachineModel::PC9821AS,
                CpuMode::High,
                [0, 12, 0, 4],
                14,
                [46, 13, 46],
                [37, 13, 37],
                (495, 20),
            ),
            (
                MachineModel::PC9821AP,
                CpuMode::High,
                [0, 23, 0, 8],
                28,
                [91, 25, 91],
                [74, 25, 74],
                (990, 40),
            ),
        ] {
            let context = format!("{machine_model:?} {cpu_mode:?}");
            let table = bus(machine_model, cpu_mode).timing_table;
            assert_eq!(table.memory_wait_cycles, memory, "{context}");
            assert_eq!(table.io_cycle_wait_cycles, io, "{context}");
            assert_eq!(table.display_cycle_wait_cycles[0], read, "{context}");
            assert_eq!(table.display_cycle_wait_cycles[1], write, "{context}");
            assert_eq!(
                (table.refresh.period_clocks, table.refresh.busy_clocks),
                refresh,
                "{context}"
            );
        }
    }

    #[test]
    fn the_386_and_the_486_pay_every_bus_cycle_of_an_instruction() {
        for machine_model in [MachineModel::PC9801RA, MachineModel::PC9821AP] {
            let mut bus = bus(machine_model, CpuMode::High);
            let table = &bus.timing_table;
            let vram = DISPLAY_VRAM as usize;
            let vram_read = table.display_cycle_wait_cycles[BUS_READ as usize][vram];
            let vram_write = table.display_cycle_wait_cycles[BUS_WRITE as usize][vram];
            let io = table.io_cycle_wait_cycles;
            let movsw = cycle(&mut bus, 20, |bus| {
                bus.read_word(VRAM_ADDRESS);
                bus.write_word(VRAM_ADDRESS + 2, 0);
            });
            assert_eq!(movsw, vram_read + vram_write, "MOVSW {machine_model:?}");
            let dword_read = cycle(&mut bus, 300, |bus| {
                bus.read_dword(TEXT_RAM_ADDRESS);
            });
            let text_read = bus.timing_table.display_cycle_wait_cycles[BUS_READ as usize]
                [DISPLAY_TEXT_RAM as usize];
            assert_eq!(dword_read, 2 * text_read, "dword read {machine_model:?}");
            let in_eax = cycle(&mut bus, 350, |bus| {
                bus.io_read_word(IO_PORT);
                bus.io_read_word(IO_PORT + 2);
            });
            assert_eq!(in_eax, 2 * io, "IN EAX,DX {machine_model:?}");
        }
    }

    #[test]
    fn pc9821ap_counts_the_positions_in_a_bus_cycle_in_bus_clocks() {
        for (machine_model, cpu_clocks_per_bus_clock) in
            [(MachineModel::PC9821AS, 1), (MachineModel::PC9821AP, 2)]
        {
            let table = bus(machine_model, CpuMode::High).timing_table;
            assert_eq!(
                (
                    table.access_clocks_after_t1,
                    table.refresh_sample_clocks_before_access,
                    table.recovery_start_clocks_after_last_wait,
                    table.refresh.deferred_start_clocks,
                ),
                (
                    cpu_clocks_per_bus_clock,
                    2 * cpu_clocks_per_bus_clock,
                    cpu_clocks_per_bus_clock,
                    cpu_clocks_per_bus_clock,
                ),
                "{machine_model:?}"
            );
        }
    }

    /// CPU clock of the PC-9821AS.
    const PC9821AS_CPU_CLOCK_HZ: u32 = 33_000_000;
    /// CPU clock of the PC-9821AP.
    const PC9821AP_CPU_CLOCK_HZ: u32 = 66_000_000;
    /// Wait states of a graphics VRAM read or write of the PC-9821AS at 33 MHz: 400 ns are 14
    /// clocks, less the clock before the data clock.
    const PC9821AS_VRAM_WAIT_CYCLES: i64 = 13;
    /// Wait states of a graphics VRAM read or write of the PC-9821AP at 66 MHz: 400 ns are 27
    /// clocks, less the two CPU clocks of the bus clock before the data clock.
    const PC9821AP_VRAM_WAIT_CYCLES: i64 = 25;
    /// Display memory write floor of the PC-9821AS at 33 MHz in CPU clocks: 400 ns.
    const PC9821AS_WRITE_FLOOR_CLOCKS: u64 = 14;
    /// Display memory write floor of the PC-9821AP at 66 MHz in CPU clocks: 400 ns.
    const PC9821AP_WRITE_FLOOR_CLOCKS: u64 = 27;

    #[test]
    fn pc9821_vram_cycles_take_the_pc9821_vram_duration() {
        for (machine_model, cpu_clock_hz, vram_wait, floor) in [
            (
                MachineModel::PC9821AS,
                PC9821AS_CPU_CLOCK_HZ,
                PC9821AS_VRAM_WAIT_CYCLES,
                PC9821AS_WRITE_FLOOR_CLOCKS,
            ),
            (
                MachineModel::PC9821AP,
                PC9821AP_CPU_CLOCK_HZ,
                PC9821AP_VRAM_WAIT_CYCLES,
                PC9821AP_WRITE_FLOOR_CLOCKS,
            ),
        ] {
            let bus = bus(machine_model, CpuMode::High);
            assert_eq!(bus.clocks.cpu_clock_hz, cpu_clock_hz, "{machine_model:?}");
            let table = &bus.timing_table;
            let vram = DISPLAY_VRAM as usize;
            assert_eq!(
                table.display_cycle_wait_cycles[BUS_READ as usize][vram], vram_wait,
                "VRAM read {machine_model:?}"
            );
            assert_eq!(
                table.display_cycle_wait_cycles[BUS_WRITE as usize][vram], vram_wait,
                "VRAM write {machine_model:?}"
            );
            assert_eq!(
                table.display_floor_clocks[BUS_WRITE as usize], [floor; DISPLAY_MEMORY_COUNT],
                "write floor {machine_model:?}"
            );
            assert_eq!(
                table.grcg_cycle_wait_cycles[BUS_WRITE as usize], [vram_wait; GRCG_TIMING_INDEXES],
                "GRCG write {machine_model:?}"
            );
            let one_plane_tdw = grcg_timing_index(false, 1);
            assert_eq!(
                table.grcg_floor_clocks[BUS_WRITE as usize][one_plane_tdw], floor,
                "GRCG TDW write floor with one plane {machine_model:?}"
            );
        }
    }

    /// Extra wait states of a GRCG register write of the PC-9821AS at 33 MHz: 589 ns are 20
    /// clocks and the I/O cycle of 450 ns 15 clocks.
    const PC9821AS_GRCG_REGISTER_EXTRA_WAIT_CYCLES: i64 = 5;
    /// Extra wait states of a GRCG register write of the PC-9821AP at 66 MHz: 589 ns are 39
    /// clocks and the I/O cycle of 450 ns 30 clocks.
    const PC9821AP_GRCG_REGISTER_EXTRA_WAIT_CYCLES: i64 = 9;
    /// Recovery of a GRCG register write of the PC-9821AS at 33 MHz in CPU clocks: 70 ns.
    const PC9821AS_GRCG_REGISTER_RECOVERY_CLOCKS: u64 = 3;
    /// Recovery of a GRCG register write of the PC-9821AP at 66 MHz in CPU clocks: 70 ns.
    const PC9821AP_GRCG_REGISTER_RECOVERY_CLOCKS: u64 = 5;

    #[test]
    fn pc9821_grcg_register_writes_wait_past_the_io_cycle() {
        for (machine_model, extra_wait, recovery) in [
            (
                MachineModel::PC9821AS,
                PC9821AS_GRCG_REGISTER_EXTRA_WAIT_CYCLES,
                PC9821AS_GRCG_REGISTER_RECOVERY_CLOCKS,
            ),
            (
                MachineModel::PC9821AP,
                PC9821AP_GRCG_REGISTER_EXTRA_WAIT_CYCLES,
                PC9821AP_GRCG_REGISTER_RECOVERY_CLOCKS,
            ),
        ] {
            let table = bus(machine_model, CpuMode::High).timing_table;
            let grcg_registers = IoPortClass::GrcgRegisters as usize;
            let standard = IoPortClass::Standard as usize;
            assert_eq!(
                table.io_port_write_extra_wait_cycles[grcg_registers], extra_wait,
                "extra wait {machine_model:?}"
            );
            assert_eq!(
                table.io_port_write_recovery_clocks[grcg_registers], recovery,
                "recovery {machine_model:?}"
            );
            assert_eq!(
                (
                    table.io_port_write_extra_wait_cycles[standard],
                    table.io_port_write_recovery_clocks[standard],
                ),
                (0, 0),
                "standard port {machine_model:?}"
            );
        }
    }

    /// Display memory write floor of the PC-9801VM, measured on a PC-9801VM2.
    const PC9801VM_WRITE_FLOOR_NANOSECONDS: u64 = 1_600;

    #[test]
    fn pc9801vx_rs_and_ra_take_their_display_write_floor() {
        for (machine_model, cpu_mode, floor_nanoseconds) in [
            (
                MachineModel::PC9801VM,
                CpuMode::High,
                PC9801VM_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801VM,
                CpuMode::Low,
                PC9801VM_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801F,
                CpuMode::High,
                PC9801VM_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801VX,
                CpuMode::High,
                PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801VX,
                CpuMode::Low,
                PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801RS,
                CpuMode::High,
                PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS,
            ),
            (
                MachineModel::PC9801RA,
                CpuMode::High,
                PC9801VX_RS_RA_WRITE_FLOOR_NANOSECONDS,
            ),
        ] {
            let bus = bus(machine_model, cpu_mode);
            let floor_clocks = nanoseconds_to_clocks(bus.clocks.cpu_clock_hz, floor_nanoseconds);
            assert_eq!(
                bus.timing_table.display_floor_clocks[BUS_WRITE as usize],
                [floor_clocks; DISPLAY_MEMORY_COUNT],
                "{machine_model:?} {cpu_mode:?}"
            );
        }
    }

    #[test]
    fn the_plane_count_adds_no_write_floor_from_the_pc9801rs_on() {
        for machine_model in [
            MachineModel::PC9801RS,
            MachineModel::PC9801RA,
            MachineModel::PC9821AS,
            MachineModel::PC9821AP,
        ] {
            let bus = bus(machine_model, CpuMode::High);
            let write = BUS_WRITE as usize;
            let vram_floor = bus.timing_table.display_floor_clocks[write][DISPLAY_VRAM as usize];
            assert_eq!(
                bus.timing_table.grcg_floor_clocks[write], [vram_floor; GRCG_TIMING_INDEXES],
                "{machine_model:?}"
            );
        }
    }

    /// Display memory write floor that outlasts the write cycle of every model.
    const LONG_WRITE_FLOOR_NANOSECONDS: u64 = 3_000;

    #[test]
    fn each_display_cycle_of_an_instruction_waits_for_the_floor_before_it() {
        for machine_model in [MachineModel::PC9801RA, MachineModel::PC9821AP] {
            let mut bus = bus(machine_model, CpuMode::High);
            let timing = BusTiming::of_model(machine_model, CpuMode::High);
            set_bus_timing(
                &mut bus,
                BusTiming {
                    display_memory: DisplayMemoryTiming {
                        write_floor_nanoseconds: LONG_WRITE_FLOOR_NANOSECONDS,
                        ..timing.display_memory
                    },
                    ..timing
                },
            );
            write_grcg_mode(
                &mut bus,
                grcg_mode_with_planes(GRCG_MODE_RMW, GRCG_FOUR_PLANES),
            );
            let table = &bus.timing_table;
            let write = BUS_WRITE as usize;
            let rmw_four_planes = grcg_timing_index(true, GRCG_FOUR_PLANES);
            let write_wait = table.grcg_cycle_wait_cycles[write][rmw_four_planes];
            let floor = table.grcg_floor_clocks[write][rmw_four_planes];
            let cycle_clocks = table.bus_cycle_clocks;
            let iteration_clocks = 2 * cycle_clocks;
            assert!(
                floor > cycle_clocks + write_wait as u64,
                "the floor outlasts the write cycle {machine_model:?}"
            );
            let floor_wait = floor - (cycle_clocks + write_wait as u64);
            let mut start = bus.current_cycle;
            let mut waits = cycle(&mut bus, start, |bus| {
                bus.write_dword(VRAM_ADDRESS, 0);
            });
            assert_eq!(
                waits,
                2 * write_wait + floor_wait as i64,
                "doubleword write {machine_model:?}"
            );
            for _ in 0..3 {
                start += iteration_clocks + waits as u64;
                waits = cycle(&mut bus, start, |bus| {
                    bus.write_dword(VRAM_ADDRESS, 0);
                });
            }
            assert!(
                iteration_clocks + waits as u64 >= 2 * floor,
                "a repeated doubleword write takes two floors {machine_model:?}"
            );
        }
    }

    #[test]
    fn a_main_memory_write_keeps_the_refresh_wait_of_an_earlier_io_read() {
        let mut io_only = bus(MachineModel::PC9821AP, CpuMode::High);
        let io_read = cycle(&mut io_only, 1000, |bus| {
            bus.io_read_byte(IO_PORT);
        });
        assert!(
            io_read > io_only.timing_table.io_cycle_wait_cycles,
            "the I/O read waits for the refresh"
        );
        let mut insb = bus(MachineModel::PC9821AP, CpuMode::High);
        let insb_waits = cycle(&mut insb, 1000, |bus| {
            bus.io_read_byte(IO_PORT);
            bus.write_byte(RAM_ADDRESS, 0);
        });
        assert_eq!(insb_waits, io_read);
    }

    #[test]
    fn the_486_cache_and_write_buffer_hide_main_memory_from_the_refresh() {
        for (machine_model, marks) in [
            (MachineModel::PC9801RA, [true, true, false, true]),
            (MachineModel::PC9821AS, [false, true, false, true]),
            (MachineModel::PC9821AP, [false, true, false, true]),
        ] {
            let table = bus(machine_model, CpuMode::High).timing_table;
            let read = BUS_READ as usize;
            let write = BUS_WRITE as usize;
            for direction in [read, write] {
                assert_eq!(
                    table.memory_waits_for_refresh[direction], marks,
                    "{machine_model:?}"
                );
                assert_eq!(
                    table.memory_defers_refresh[direction],
                    [marks[0], true, true, true],
                    "{machine_model:?}"
                );
            }
        }
    }

    /// Expected wait states of the display memory accesses of one direction.
    #[derive(Debug, Clone, Copy)]
    struct DisplayWaits {
        /// Wait states of a text or attribute RAM access.
        text_ram: i64,
        /// Wait states of a graphics VRAM access.
        vram: i64,
        /// Wait states of a GRCG or EGC access.
        grcg: i64,
        /// Wait states of a CG window access.
        cg_window: i64,
    }

    /// Expected wait states of the display memory reads and writes.
    #[derive(Debug, Clone, Copy)]
    struct ExpectedDisplayWaits {
        /// Wait states of the reads.
        reads: DisplayWaits,
        /// Wait states of the writes.
        writes: DisplayWaits,
    }

    /// Bus timing with a distinct duration in every field, without floors and refresh waits.
    const DISTINCT_TIMING: BusTiming = BusTiming {
        main_memory_nanoseconds: 500,
        open_bus_nanoseconds: 0,
        uncached_rom_nanoseconds: 0,
        display_memory: DisplayMemoryTiming {
            reads: DisplayMemoryDurations {
                text_ram_nanoseconds: 1_000,
                vram_nanoseconds: 1_200,
                cg_window_nanoseconds: 1_400,
            },
            writes: DisplayMemoryDurations {
                text_ram_nanoseconds: 1_100,
                vram_nanoseconds: 1_300,
                cg_window_nanoseconds: 1_500,
            },
            grcg: GrcgDurations {
                tcr_read_nanoseconds: [1_700; GRCG_PLANE_COUNTS],
                write_nanoseconds: 1_600,
                tdw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
                rmw_write_floor_nanoseconds: [0; GRCG_PLANE_COUNTS],
            },
            write_floor_nanoseconds: 0,
        },
        io_nanoseconds: 900,
        io_port_writes: NO_GRCG_IO_PORT_WRITES,
        kanji_dot_read_nanoseconds: 0,
        interrupt_acknowledge_nanoseconds: 0,
        wait_port_write_nanoseconds: 2_300,
        vsync_interrupt_delay_nanoseconds: 3_100,
        timer_interrupt_delay_nanoseconds: 1_200,
        refresh: DramRefresh {
            period_nanoseconds: 1_000_000,
            busy_nanoseconds: 0,
            deferred_start_clocks: 0,
        },
        cache_serves_main_memory: false,
        cpu_clocks_per_bus_clock: 1,
    };

    /// I/O port of the status register of a PC-9801-26K sound board.
    const SOUNDBOARD_STATUS_PORT: u16 = 0x0188;
    /// I/O port of the wait port.
    const WAIT_PORT: u16 = 0x005F;
    /// I/O port of the EGC active plane register.
    const EGC_ACTIVE_PLANE_PORT: u16 = 0x04A0;
    /// I/O port of the EGC read and write mode register.
    const EGC_READ_WRITE_MODE_PORT: u16 = 0x04A4;
    /// EGC read and write mode: compare read.
    const EGC_COMPARE_READ: u16 = 0x2000;
    /// I/O port of the mode flip-flop 2.
    const MODE_FLIP_FLOP_2_PORT: u16 = 0x006A;
    /// Mode flip-flop 2 command: permit the change of the EGC mode.
    const PERMIT_EGC_MODE_CHANGE: u8 = 0x07;
    /// Mode flip-flop 2 command: EGC extended mode.
    const EGC_EXTENDED_MODE: u8 = 0x05;
    /// Mode flip-flop 2 command: GRCG compatible mode.
    const GRCG_COMPATIBLE_MODE: u8 = 0x04;
    /// GRCG mode: active, TDW writes and TCR reads.
    const GRCG_MODE_TDW: u8 = 0x80;
    /// GRCG mode: active, RMW writes and plain reads.
    const GRCG_MODE_RMW: u8 = 0xC0;
    /// Number of GRCG planes when every plane is enabled.
    const GRCG_FOUR_PLANES: usize = 4;

    /// Runs the bus to the next scheduled `event`.
    fn run_to_event(bus: &mut Pc9801Bus<NoTrace>, event: crate::scheduler::Event98) {
        let fire_cycle =
            bus.scheduler.state.fire_cycles[event as usize].expect("the event is scheduled");
        bus.set_current_cycle(fire_cycle);
        bus.drain_wait_cycles();
    }

    /// Runs the bus to the end of the I/O recovery and the display memory floor.
    fn settle(bus: &mut Pc9801Bus<NoTrace>) {
        let free_cycle = bus.io_recovery_until.max(bus.display_floor_until)
            + bus.timing_table.access_clocks_after_t1;
        if free_cycle > bus.current_cycle {
            bus.set_current_cycle(free_cycle);
        }
    }

    /// Runs `access` after the end of the I/O recovery and the display memory floor and returns
    /// the wait states it takes.
    fn waits_of(bus: &mut Pc9801Bus<NoTrace>, access: impl FnOnce(&mut Pc9801Bus<NoTrace>)) -> i64 {
        bus.drain_wait_cycles();
        settle(bus);
        access(bus);
        bus.drain_wait_cycles()
    }

    /// Replaces the bus timing of `bus` with `bus_timing` and resolves its timing table.
    fn set_bus_timing(bus: &mut Pc9801Bus<NoTrace>, bus_timing: BusTiming) {
        bus.timing_table = BusTimingTable::new(
            &bus_timing,
            bus.machine_model.cpu_type(),
            bus.clocks.cpu_clock_hz,
        );
    }

    /// Writes `value` to the GRCG mode register and runs the bus to the end of the I/O recovery
    /// of the write.
    fn write_grcg_mode(bus: &mut Pc9801Bus<NoTrace>, value: u8) {
        bus.io_write_byte(GRCG_MODE_PORT, value);
        bus.drain_wait_cycles();
        settle(bus);
    }

    /// Checks the display memory paths of `bus` against `waits`.
    fn check_display_memory_waits(
        bus: &mut Pc9801Bus<NoTrace>,
        machine_model: MachineModel,
        waits: ExpectedDisplayWaits,
        context: &str,
    ) {
        let text_ram_read = waits_of(bus, |bus| {
            bus.read_byte(TEXT_RAM_ADDRESS);
        });
        assert_eq!(
            text_ram_read, waits.reads.text_ram,
            "text RAM read {context}"
        );
        let text_ram_write = waits_of(bus, |bus| bus.write_byte(TEXT_RAM_ADDRESS, 0));
        assert_eq!(
            text_ram_write, waits.writes.text_ram,
            "text RAM write {context}"
        );
        let vram_read = waits_of(bus, |bus| {
            bus.read_byte(VRAM_ADDRESS);
        });
        assert_eq!(vram_read, waits.reads.vram, "VRAM read {context}");
        let vram_write = waits_of(bus, |bus| bus.write_byte(VRAM_ADDRESS, 0));
        assert_eq!(vram_write, waits.writes.vram, "VRAM write {context}");
        let cg_window_read = waits_of(bus, |bus| {
            bus.read_byte(CG_WINDOW_ADDRESS);
        });
        assert_eq!(
            cg_window_read, waits.reads.cg_window,
            "CG window read {context}"
        );
        let cg_window_write = waits_of(bus, |bus| bus.write_byte(CG_WINDOW_ADDRESS, 0));
        assert_eq!(
            cg_window_write, waits.writes.cg_window,
            "CG window write {context}"
        );
        if !machine_model.has_grcg() {
            return;
        }
        write_grcg_mode(bus, GRCG_MODE_TDW);
        let tdw_write = waits_of(bus, |bus| bus.write_byte(VRAM_ADDRESS, 0));
        assert_eq!(tdw_write, waits.writes.grcg, "GRCG TDW write {context}");
        let tcr_read = waits_of(bus, |bus| {
            bus.read_byte(VRAM_ADDRESS);
        });
        assert_eq!(tcr_read, waits.reads.grcg, "GRCG TCR read {context}");
        write_grcg_mode(bus, GRCG_MODE_RMW);
        let rmw_write = waits_of(bus, |bus| bus.write_byte(VRAM_ADDRESS, 0));
        assert_eq!(rmw_write, waits.writes.grcg, "GRCG RMW write {context}");
        let rmw_read = waits_of(bus, |bus| {
            bus.read_byte(VRAM_ADDRESS);
        });
        assert_eq!(rmw_read, waits.reads.vram, "GRCG RMW read {context}");
        if machine_model.has_egc() {
            write_grcg_mode(bus, GRCG_MODE_TDW);
            bus.io_write_byte(MODE_FLIP_FLOP_2_PORT, PERMIT_EGC_MODE_CHANGE);
            bus.io_write_byte(MODE_FLIP_FLOP_2_PORT, EGC_EXTENDED_MODE);
            let egc_write = waits_of(bus, |bus| bus.write_word(VRAM_ADDRESS, 0));
            assert_eq!(egc_write, waits.writes.grcg, "EGC word write {context}");
            let egc_read = waits_of(bus, |bus| {
                bus.read_word(VRAM_ADDRESS);
            });
            assert_eq!(egc_read, waits.reads.vram, "EGC word read {context}");
            bus.io_write_word(EGC_READ_WRITE_MODE_PORT, EGC_COMPARE_READ);
            let compare_read = waits_of(bus, |bus| {
                bus.read_word(VRAM_ADDRESS);
            });
            assert_eq!(compare_read, waits.reads.grcg, "EGC compare read {context}");
            bus.io_write_word(EGC_READ_WRITE_MODE_PORT, 0);
            bus.io_write_byte(MODE_FLIP_FLOP_2_PORT, GRCG_COMPATIBLE_MODE);
        }
        write_grcg_mode(bus, 0);
    }

    #[test]
    fn bus_of_every_model_applies_its_timing() {
        for machine_model in MACHINE_MODELS {
            for cpu_mode in CPU_MODES {
                let context = format!("{machine_model:?} {cpu_mode:?}");
                let mut bus = bus(machine_model, cpu_mode);
                bus.install_soundboard_26k(false);
                set_bus_timing(&mut bus, DISTINCT_TIMING);
                let cpu_clock_hz = bus.clocks.cpu_clock_hz;
                let access_clocks = bus.timing_table.access_clocks_after_t1;
                let waits =
                    |nanoseconds| access_wait_cycles(cpu_clock_hz, access_clocks, nanoseconds);
                let io = waits(900);
                let ram_read = waits_of(&mut bus, |bus| {
                    bus.read_byte(RAM_ADDRESS);
                });
                assert_eq!(ram_read, waits(500), "RAM read {context}");
                let io_byte_read = waits_of(&mut bus, |bus| {
                    bus.io_read_byte(IO_PORT);
                });
                assert_eq!(io_byte_read, io, "I/O byte read {context}");
                let io_byte_write = waits_of(&mut bus, |bus| bus.io_write_byte(IO_PORT, 0));
                assert_eq!(io_byte_write, io, "I/O byte write {context}");
                let io_word_read = waits_of(&mut bus, |bus| {
                    bus.io_read_word(IO_PORT);
                });
                assert_eq!(io_word_read, io, "I/O word read {context}");
                let io_word_write =
                    waits_of(&mut bus, |bus| bus.io_write_word(EGC_ACTIVE_PLANE_PORT, 0));
                assert_eq!(io_word_write, io, "I/O word write {context}");
                let board_read = waits_of(&mut bus, |bus| {
                    bus.io_read_byte(SOUNDBOARD_STATUS_PORT);
                });
                assert_eq!(board_read, io, "C-bus board read {context}");
                let wait_port_write = waits_of(&mut bus, |bus| bus.io_write_byte(WAIT_PORT, 0));
                assert_eq!(wait_port_write, waits(2_300), "wait port write {context}");
                let expected = ExpectedDisplayWaits {
                    reads: DisplayWaits {
                        text_ram: waits(1_000),
                        vram: waits(1_200),
                        grcg: waits(1_700),
                        cg_window: waits(1_400),
                    },
                    writes: DisplayWaits {
                        text_ram: waits(1_100),
                        vram: waits(1_300),
                        grcg: waits(1_600),
                        cg_window: waits(1_500),
                    },
                };
                let display_context = format!("in the display period {context}");
                check_display_memory_waits(&mut bus, machine_model, expected, &display_context);
                run_to_event(&mut bus, crate::scheduler::Event98::GdcVsync);
                let blanking_context = format!("in the blanking period {context}");
                check_display_memory_waits(&mut bus, machine_model, expected, &blanking_context);
            }
        }
    }

    #[test]
    fn word_cycle_to_main_memory_counts_its_wait_state_once() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        bus.read_word(0x30000);
        assert_eq!(bus.drain_wait_cycles(), 1, "word read");
        bus.write_word(0x80000, 0x3412);
        assert_eq!(bus.drain_wait_cycles(), 1, "word write to the RAM board");
        bus.fetch_opcode_word(0xF8000);
        assert_eq!(bus.drain_wait_cycles(), 1, "word fetch from ROM");
        assert_eq!(bus.drain_wait_cycles(), 0, "the drain clears the latch");
    }

    #[test]
    fn text_ram_and_vram_cycles_take_no_main_memory_wait() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        for address in [0xA0000, 0xA1000, 0xA8000, 0xBFFFF] {
            bus.read_byte(address);
            assert_eq!(bus.memory_cycle_wait_cycles, 0, "read {address:05X}");
            bus.write_byte(address, 0);
            assert_eq!(bus.memory_cycle_wait_cycles, 0, "write {address:05X}");
            bus.drain_wait_cycles();
        }
        for address in [0x9FFFF, 0xE8000, 0xFFFFF] {
            bus.read_byte(address);
            assert_eq!(bus.memory_cycle_wait_cycles, 1, "read {address:05X}");
            bus.drain_wait_cycles();
        }
    }

    #[test]
    fn pc9801vx_main_memory_waits_only_for_the_refresh_strobe() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::High);
        assert_eq!(bus.dram_refresh_request_cycle, 148);
        assert_eq!(ram_read(&mut bus, 20), 0);
        assert_eq!(ram_read(&mut bus, 149), 6);
    }

    #[test]
    fn cycle_sampled_at_a_request_waits_for_the_whole_refresh() {
        for (cpu_mode, period) in [(CpuMode::High, 160), (CpuMode::Low, 128)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            assert_eq!(ram_read(&mut bus, period - 1), 1, "{cpu_mode:?} before");
            assert_eq!(
                ram_read(&mut bus, 2 * period + REFRESH_SAMPLE_CLOCKS_BEFORE_T1),
                1 + 16,
                "{cpu_mode:?} sampled at the second request"
            );
        }
    }

    #[test]
    fn cycle_inside_a_refresh_waits_for_the_rest() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        assert_eq!(ram_read(&mut bus, 165), 1 + 12);
        assert_eq!(ram_read(&mut bus, 176), 1 + 1);
        assert_eq!(ram_read(&mut bus, 177), 1);
    }

    #[test]
    fn request_during_a_cycle_starts_the_refresh_after_the_cycle() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        assert_eq!(
            ram_read(&mut bus, 158),
            1,
            "the running cycle keeps its timing"
        );
        // The last T3 or TWait clock of the cycle is 161, the refresh runs from the T4 clock 162
        // to 177.
        assert_eq!(bus.dram_refresh_busy_until, 178);
        assert_eq!(ram_read(&mut bus, 165), 1 + 14);
    }

    #[test]
    fn cycle_with_its_t1_at_a_request_defers_the_refresh() {
        for (cpu_mode, period) in [(CpuMode::High, 160), (CpuMode::Low, 128)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            assert_eq!(ram_read(&mut bus, period), 1, "{cpu_mode:?}");
            let last_cycle = period + ACCESS_CLOCKS_AFTER_T1_8086 + 1;
            assert_eq!(
                bus.dram_refresh_busy_until,
                last_cycle + deferred_refresh_start_clocks(cpu_mode) + 16,
                "{cpu_mode:?}"
            );
        }
    }

    #[test]
    fn back_to_back_cycle_waits_for_the_deferred_refresh() {
        for (cpu_mode, refresh_wait) in [(CpuMode::High, 16), (CpuMode::Low, 17)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            let period = bus.dram_refresh_request_cycle;
            ram_read(&mut bus, period);
            let last_cycle = period + ACCESS_CLOCKS_AFTER_T1_8086 + 1;
            assert_eq!(
                ram_read(&mut bus, last_cycle + 2),
                1 + refresh_wait,
                "{cpu_mode:?}"
            );
        }
    }

    #[test]
    fn display_memory_cycle_neither_defers_nor_waits_for_the_refresh() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let vram_read = |bus: &mut Pc9801Bus<NoTrace>, start_cycle| {
            cycle(bus, start_cycle, |bus| {
                bus.read_byte(VRAM_ADDRESS);
            })
        };
        assert_eq!(
            vram_read(&mut bus, 165),
            12,
            "a cycle sampled inside the refresh from 160 takes no refresh wait"
        );
        vram_read(&mut bus, 320 - 1);
        assert_eq!(bus.dram_refresh_request_cycle, 160, "no evaluated request");
        assert_eq!(
            ram_read(&mut bus, 340),
            1,
            "the refresh from 320 runs during the display cycle up to 333 and ends at 336"
        );
    }

    #[test]
    fn interrupt_acknowledge_cycle_waits_for_the_recovery() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        grcg_mode_write(&mut bus, 20, 0);
        let recovery_end = bus.io_recovery_until;
        assert_eq!(cycle(&mut bus, recovery_end - 1, |_| {}), 1);
    }

    #[test]
    fn io_cycle_waits_for_the_refresh() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let io_read = |bus: &mut Pc9801Bus<NoTrace>, start_cycle| {
            cycle(bus, start_cycle, |bus| {
                bus.io_read_byte(IO_PORT);
            })
        };
        let io_wait = io_read(&mut bus, 100);
        assert_eq!(io_read(&mut bus, 170), io_wait + 7);
    }

    #[test]
    fn interrupt_acknowledge_cycle_ignores_the_refresh() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        assert_eq!(cycle(&mut bus, 170, |_| {}), 0);
        assert_eq!(ram_read(&mut bus, 172), 1 + 5);
    }

    #[test]
    fn long_idle_time_keeps_the_request_grid() {
        /// Requests that pass without a bus cycle.
        const IDLE_REQUESTS: u64 = 100_000;
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::Low);
        let request = IDLE_REQUESTS * 128;
        assert_eq!(ram_read(&mut bus, request + 3), 1 + 14);
        assert_eq!(bus.dram_refresh_request_cycle, request + 128);
    }

    #[test]
    fn long_cycle_merges_its_requests_into_one_refresh() {
        /// Wait states of the long cycle, more than six refresh periods.
        const LONG_CYCLE_WAIT_CYCLES: i64 = 1_000;
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let io_wait = cycle(&mut bus, 100, |bus| {
            bus.io_read_byte(IO_PORT);
        });
        let wait_cycles = cycle(&mut bus, 120, |bus| {
            bus.pending_wait_cycles += LONG_CYCLE_WAIT_CYCLES;
            bus.io_read_byte(IO_PORT);
        });
        assert_eq!(wait_cycles, io_wait + LONG_CYCLE_WAIT_CYCLES);
        let last_cycle = 120 + ACCESS_CLOCKS_AFTER_T1_8086 + wait_cycles as u64;
        let refresh_end = last_cycle + deferred_refresh_start_clocks(CpuMode::High) + 16;
        assert_eq!(bus.dram_refresh_busy_until, refresh_end);
        let next_request = last_cycle.div_ceil(160) * 160;
        assert_eq!(bus.dram_refresh_request_cycle, next_request);

        let state = bus
            .capture_runtime_state()
            .expect("capture inside the long cycle");
        let mut restored = self::bus(MachineModel::PC9801VM, CpuMode::High);
        restored
            .restore_runtime_state(state)
            .expect("restore inside the long cycle");

        assert_eq!(ram_read(&mut bus, refresh_end - 4), 1 + 5);
        assert_eq!(
            ram_read(&mut bus, refresh_end + REFRESH_SAMPLE_CLOCKS_BEFORE_T1),
            1,
            "no backlog of refreshes"
        );
        assert_eq!(
            ram_read(&mut bus, next_request + REFRESH_SAMPLE_CLOCKS_BEFORE_T1),
            1 + 16
        );
        assert_eq!(bus.dram_refresh_request_cycle, next_request + 160);
    }

    /// Returns true when `bus` rejects `state` after `corrupt` changes it.
    fn rejects(
        bus: &mut Pc9801Bus<NoTrace>,
        state: &Pc9801BusState,
        corrupt: impl FnOnce(&mut Pc9801BusState),
    ) -> bool {
        let mut corrupted = state.clone();
        corrupt(&mut corrupted);
        bus.restore_runtime_state(corrupted).is_err()
    }

    #[test]
    fn restore_rejects_refresh_state_off_the_pc9801vx_grid() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::Low);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle = 160;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle = 0;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.memory_cycle_wait_cycles = 1;
        }));
        bus.restore_runtime_state(state)
            .expect("restore of the valid state");
    }

    #[test]
    fn restore_rejects_inconsistent_refresh_state() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        ram_read(&mut bus, 165);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle = 0;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle = 330;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle =
                (state.current_cycle + MAX_BUS_CYCLE_WAIT_CYCLES).div_ceil(160) * 160 + 160;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_busy_until = state.dram_refresh_request_cycle
                + 16
                + deferred_refresh_start_clocks(CpuMode::High)
                + 1;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_request_cycle = u64::MAX / 160 * 160;
            state.dram_refresh_busy_until = 0;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.dram_refresh_busy_until = u64::MAX;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.current_cycle = u64::MAX - 160;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.memory_cycle_wait_cycles = 3;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.memory_cycle_wait_cycles = -1;
        }));
        bus.restore_runtime_state(state)
            .expect("restore of the valid state");
    }

    #[test]
    fn save_state_round_trip_inside_a_refresh_keeps_the_refresh() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::Low);
        ram_read(&mut bus, 126);
        bus.read_byte(RAM_ADDRESS);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");

        let mut restored = self::bus(MachineModel::PC9801VM, CpuMode::Low);
        restored
            .restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(
            restored.dram_refresh_busy_until,
            bus.dram_refresh_busy_until
        );
        assert_eq!(
            restored.dram_refresh_request_cycle,
            bus.dram_refresh_request_cycle
        );
        restored.set_current_cycle(bus.current_cycle);
        assert_eq!(restored.drain_wait_cycles(), bus.drain_wait_cycles());
        assert_eq!(ram_read(&mut restored, 135), ram_read(&mut bus, 135));
    }

    /// Address of the next instruction fetch in main RAM.
    const FETCH_ADDRESS: u32 = 0x30100;

    /// Runs an instruction word fetch from main RAM with its T1 clock at `start_cycle`.
    fn ram_fetch(bus: &mut Pc9801Bus<NoTrace>, start_cycle: u64) -> i64 {
        cycle(bus, start_cycle, |bus| {
            bus.fetch_opcode_word(FETCH_ADDRESS);
        })
    }

    /// Runs a write of `value` to the GRCG mode register with its T1 clock at `start_cycle`.
    fn grcg_mode_write(bus: &mut Pc9801Bus<NoTrace>, start_cycle: u64, value: u8) -> i64 {
        cycle(bus, start_cycle, |bus| {
            bus.io_write_byte(GRCG_MODE_PORT, value)
        })
    }

    #[test]
    fn timing_table_resolves_the_pc9801vm_durations() {
        let vm = bus(MachineModel::PC9801VM, CpuMode::High).timing_table;
        assert_eq!(vm.access_clocks_after_t1, 2);
        assert_eq!(vm.memory_wait_cycles, [1, 2, 0, 2]);
        assert_eq!(vm.display_cycle_wait_cycles, [[12, 12, 12], [10, 10, 10]]);
        assert_eq!(
            vm.grcg_cycle_wait_cycles,
            [[21, 21, 29, 37, 45, 21, 21, 29, 37, 45], [10; 10]]
        );
        assert_eq!(vm.display_floor_clocks, [[0; 3], [16, 16, 16]]);
        assert_eq!(
            vm.grcg_floor_clocks,
            [[0; 10], [16, 16, 16, 24, 30, 24, 24, 38, 53, 67]]
        );
        assert_eq!(vm.io_cycle_wait_cycles, 3);
        assert_eq!(vm.io_port_write_extra_wait_cycles, [0, 2]);
        assert_eq!(vm.io_port_write_recovery_clocks, [0, 2]);
        assert_eq!(vm.kanji_read_extra_wait_cycles, [0, 4]);
        assert_eq!(vm.wait_port_wait_cycles, 0);
        assert_eq!(
            vm.refresh,
            DramRefreshClocks {
                period_clocks: 160,
                busy_clocks: 16,
                deferred_start_clocks: 1,
            }
        );

        let vm_low = bus(MachineModel::PC9801VM, CpuMode::Low).timing_table;
        assert_eq!(vm_low.memory_wait_cycles, [1, 1, 0, 1]);
        assert_eq!(
            vm_low.grcg_cycle_wait_cycles,
            [[16, 16, 24, 30, 37, 16, 16, 24, 30, 37], [8; 10]]
        );
        assert_eq!(vm_low.display_floor_clocks, [[0; 3], [13, 13, 13]]);
        assert_eq!(
            vm_low.grcg_floor_clocks,
            [[0; 10], [13, 13, 13, 20, 25, 20, 20, 31, 43, 55]]
        );
        assert_eq!(vm_low.io_cycle_wait_cycles, 2);
        assert_eq!(vm_low.io_port_write_extra_wait_cycles, [0, 3]);
        assert_eq!(vm_low.kanji_read_extra_wait_cycles, [0, 4]);
        assert_eq!(
            vm_low.refresh,
            DramRefreshClocks {
                period_clocks: 128,
                busy_clocks: 16,
                deferred_start_clocks: 2,
            }
        );

        let ra = bus(MachineModel::PC9801RA, CpuMode::High).timing_table;
        assert_eq!(ra.access_clocks_after_t1, 1);
        assert_eq!(ra.io_cycle_wait_cycles, 8);
        assert_eq!(ra.wait_port_wait_cycles, 11 - 8);
        assert_eq!(ra.io_port_write_extra_wait_cycles, [0, 16 - 8]);
    }

    #[test]
    fn pc9801vm_display_durations_give_their_waits() {
        for (cpu_mode, read_wait_cycles, write_wait_cycles, tcr_read_wait_cycles) in
            [(CpuMode::High, 12, 10, 45), (CpuMode::Low, 10, 8, 37)]
        {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            let waits = ExpectedDisplayWaits {
                reads: DisplayWaits {
                    text_ram: read_wait_cycles,
                    vram: read_wait_cycles,
                    grcg: tcr_read_wait_cycles,
                    cg_window: read_wait_cycles,
                },
                writes: DisplayWaits {
                    text_ram: write_wait_cycles,
                    vram: write_wait_cycles,
                    grcg: write_wait_cycles,
                    cg_window: write_wait_cycles,
                },
            };
            let display_context = format!("in the display period {cpu_mode:?}");
            check_display_memory_waits(&mut bus, MachineModel::PC9801VM, waits, &display_context);
            run_to_event(&mut bus, crate::scheduler::Event98::GdcVsync);
            let blanking_context = format!("in the blanking period {cpu_mode:?}");
            check_display_memory_waits(&mut bus, MachineModel::PC9801VM, waits, &blanking_context);
        }
    }

    #[test]
    fn display_duration_rounds_up_to_whole_clocks_after_the_first_data_clock() {
        let v30 = ACCESS_CLOCKS_AFTER_T1_8086;
        let i286 = ACCESS_CLOCKS_AFTER_T1_286;
        assert_eq!(access_wait_cycles(9_830_400, v30, 1_400), 12);
        assert_eq!(access_wait_cycles(7_987_200, v30, 1_400), 10);
        assert_eq!(access_wait_cycles(9_830_400, v30, 1_150), 10);
        assert_eq!(access_wait_cycles(7_987_200, v30, 1_150), 8);
        assert_eq!(access_wait_cycles(10_000_000, v30, 300), 1);
        assert_eq!(access_wait_cycles(10_000_000, v30, 200), 0);
        assert_eq!(access_wait_cycles(10_000_000, v30, 100), 0);
        assert_eq!(access_wait_cycles(9_830_400, i286, 1_400), 13);
        assert_eq!(access_wait_cycles(10_000_000, i286, 300), 2);
        assert_eq!(access_wait_cycles(10_000_000, i286, 100), 0);
    }

    #[test]
    fn pc9801vm_display_word_cycle_takes_its_wait_once() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        for address in [TEXT_RAM_ADDRESS, VRAM_ADDRESS, CG_WINDOW_ADDRESS] {
            settle(&mut bus);
            bus.read_word(address);
            assert_eq!(bus.drain_wait_cycles(), 12, "word read {address:05X}");
            bus.write_word(address, 0);
            assert_eq!(bus.drain_wait_cycles(), 10, "word write {address:05X}");
            assert_eq!(bus.drain_wait_cycles(), 0, "the drain clears the latch");
        }
    }

    #[test]
    fn pc9801vx_display_word_cycle_takes_its_wait_once() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::High);
        bus.read_word(VRAM_ADDRESS);
        assert_eq!(bus.drain_wait_cycles(), 13);
    }

    #[test]
    fn pc9801vm_word_io_is_one_cycle() {
        for (cpu_mode, io_wait_cycles) in [(CpuMode::High, 3), (CpuMode::Low, 2)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            let byte_read = waits_of(&mut bus, |bus| {
                bus.io_read_byte(IO_PORT);
            });
            assert_eq!(byte_read, io_wait_cycles, "byte read {cpu_mode:?}");
            let word_read = waits_of(&mut bus, |bus| {
                bus.io_read_word(IO_PORT);
            });
            assert_eq!(word_read, io_wait_cycles, "word read {cpu_mode:?}");
            let word_write = waits_of(&mut bus, |bus| bus.io_write_word(IO_PORT, 0));
            assert_eq!(word_write, io_wait_cycles, "word write {cpu_mode:?}");
        }
    }

    #[test]
    fn grcg_mode_write_takes_its_extra_waits_once_in_a_word_cycle() {
        for (cpu_mode, write_wait_cycles) in [(CpuMode::High, 3 + 2), (CpuMode::Low, 2 + 3)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            assert_eq!(
                grcg_mode_write(&mut bus, 20, 0),
                write_wait_cycles,
                "byte write {cpu_mode:?}"
            );
            let word_write = cycle(&mut bus, 60, |bus| bus.io_write_word(GRCG_MODE_PORT, 0));
            assert_eq!(word_write, write_wait_cycles, "word write {cpu_mode:?}");
            let last_cycle = 60 + ACCESS_CLOCKS_AFTER_T1_8086 + write_wait_cycles as u64;
            assert_eq!(
                bus.io_recovery_until,
                last_cycle + 1 + 2,
                "recovery of the word write {cpu_mode:?}"
            );
        }
    }

    #[test]
    fn io_port_classes_follow_the_port() {
        for port in [0x007C, 0x007E] {
            assert_eq!(
                IoPortClass::of_port(port),
                IoPortClass::GrcgRegisters,
                "{port:04X}"
            );
        }
        for port in [0x007D, 0x007F, 0x00A6, 0x0042, 0x017C, 0x017E] {
            assert_eq!(
                IoPortClass::of_port(port),
                IoPortClass::Standard,
                "{port:04X}"
            );
        }
    }

    #[test]
    fn grcg_mode_write_delays_the_next_fetch() {
        for cpu_mode in CPU_MODES {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            let write_wait_cycles = grcg_mode_write(&mut bus, 20, 0) as u64;
            let last_cycle = 20 + ACCESS_CLOCKS_AFTER_T1_8086 + write_wait_cycles;
            // The T4 clock follows the last wait state, and 200 ns cover two clocks in both
            // modes.
            let recovery_end = last_cycle + 1 + 2;
            assert_eq!(bus.io_recovery_until, recovery_end, "{cpu_mode:?}");
            assert_eq!(
                ram_fetch(&mut bus, last_cycle + 2),
                1 + 1,
                "fetch in the recovery {cpu_mode:?}"
            );
            assert_eq!(
                ram_fetch(&mut bus, recovery_end),
                1,
                "fetch after the recovery {cpu_mode:?}"
            );
        }
    }

    #[test]
    fn standard_port_write_has_no_recovery() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let write_wait_cycles = cycle(&mut bus, 20, |bus| bus.io_write_byte(0x00A6, 0));
        assert_eq!(write_wait_cycles, 3);
        assert_eq!(bus.io_recovery_until, 0);
        assert_eq!(
            ram_fetch(&mut bus, 20 + ACCESS_CLOCKS_AFTER_T1_8086 + 3 + 2),
            1
        );
    }

    #[test]
    fn grcg_mode_recovery_also_delays_io_and_display_cycles() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let write_wait_cycles = grcg_mode_write(&mut bus, 20, 0) as u64;
        let first_t1 = 20 + ACCESS_CLOCKS_AFTER_T1_8086 + write_wait_cycles + 2;
        let io_read = cycle(&mut bus, first_t1, |bus| {
            bus.io_read_byte(IO_PORT);
        });
        // The recovery covers the T4 clock and the clock after it, so a cycle with its T1 in
        // the first clock after the T4 clock waits one clock.
        assert_eq!(io_read, 3 + 1, "I/O read");
        let write_wait_cycles = grcg_mode_write(&mut bus, 60, 0) as u64;
        let first_t1 = 60 + ACCESS_CLOCKS_AFTER_T1_8086 + write_wait_cycles + 2;
        let text_ram_read = cycle(&mut bus, first_t1, |bus| {
            bus.read_byte(TEXT_RAM_ADDRESS);
        });
        assert_eq!(text_ram_read, 12 + 1, "text RAM read");
    }

    #[test]
    fn cycle_in_a_refresh_and_a_recovery_waits_for_the_later_end() {
        /// Recovery that covers the refresh at cycle 160.
        const LONG_RECOVERY_NANOSECONDS: u64 = 3_000;
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let mut bus_timing = BusTiming::of_model(MachineModel::PC9801VM, CpuMode::High);
        bus_timing
            .io_port_writes
            .grcg_registers
            .recovery_nanoseconds = LONG_RECOVERY_NANOSECONDS;
        set_bus_timing(&mut bus, bus_timing);
        grcg_mode_write(&mut bus, 150, 0);
        // The write ends in clock 157 and 3000 ns cover 30 clocks.
        assert_eq!(bus.io_recovery_until, 157 + 1 + 30);
        // The sample clock 164 lies in the refresh from 160 to 175, the T1 clock 165 lies in
        // the recovery up to 187.
        assert_eq!(ram_fetch(&mut bus, 165), 1 + (188 - 165));
        assert_eq!(bus.dram_refresh_busy_until, 176);
    }

    #[test]
    fn cycle_in_a_short_recovery_and_a_refresh_waits_for_the_refresh_end() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        grcg_mode_write(&mut bus, 152, 0);
        // The write ends in clock 159, its recovery up to 161 does not defer the refresh at 160.
        assert_eq!(bus.io_recovery_until, 162);
        // T1 161 waits one clock for the recovery, its sample clock 160 waits 16 clocks for
        // the refresh.
        assert_eq!(ram_fetch(&mut bus, 161), 1 + 16);
        assert_eq!(bus.dram_refresh_busy_until, 176);
    }

    #[test]
    fn recovery_does_not_hide_a_later_refresh() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        grcg_mode_write(&mut bus, 150, 0);
        assert_eq!(bus.io_recovery_until, 160);
        assert_eq!(
            ram_fetch(&mut bus, 161),
            1 + 16,
            "the refresh starts at 160"
        );
    }

    #[test]
    fn save_state_round_trip_inside_a_recovery_keeps_the_recovery() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::Low);
        grcg_mode_write(&mut bus, 20, 0);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let mut restored = self::bus(MachineModel::PC9801VM, CpuMode::Low);
        restored
            .restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(restored.io_recovery_until, bus.io_recovery_until);
        let next_cycle = bus.io_recovery_until - 1;
        assert_eq!(
            ram_fetch(&mut restored, next_cycle),
            ram_fetch(&mut bus, next_cycle)
        );
    }

    #[test]
    fn restore_rejects_invalid_latches_and_recovery() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        grcg_mode_write(&mut bus, 20, 0);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut bus, &state, |state| {
            state.display_cycle_wait_cycles = 11;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.display_cycle_wait_cycles = -1;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.io_cycle_wait_cycles = 2;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.bus_cycle_io_recovery_clocks = 3;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.io_recovery_until = state.current_cycle + MAX_BUS_CYCLE_WAIT_CYCLES + 1 + 2 + 1;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.current_cycle = u64::MAX - 1;
            state.io_recovery_until = u64::MAX;
        }));
        for (display_cycle_wait_cycles, io_cycle_wait_cycles, recovery_clocks) in
            [(12, 0, 0), (10, 0, 0), (0, 3, 2)]
        {
            let mut valid = state.clone();
            valid.display_cycle_wait_cycles = display_cycle_wait_cycles;
            valid.io_cycle_wait_cycles = io_cycle_wait_cycles;
            valid.bus_cycle_io_recovery_clocks = recovery_clocks;
            bus.restore_runtime_state(valid)
                .expect("restore of a valid latch");
        }
        bus.restore_runtime_state(state)
            .expect("restore of the valid state");
    }

    #[test]
    fn restore_rejects_latches_and_recovery_off_the_pc9801vx_tables() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::High);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut bus, &state, |state| {
            state.display_cycle_wait_cycles = 6;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.io_cycle_wait_cycles = 1;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.bus_cycle_io_recovery_clocks = 3;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.io_recovery_until = u64::MAX;
        }));
        bus.restore_runtime_state(state)
            .expect("restore of the valid state");
    }

    /// Geometry of a hard disk image with one sector.
    const ONE_SECTOR_GEOMETRY: HddGeometry = HddGeometry {
        cylinders: 1,
        heads: 1,
        sectors_per_track: 1,
        sector_size: 512,
    };
    /// I/O port of the GA-1280A window base register WBA1.
    const GA1280A_WBA1_PORT: u16 = 0x16D8;
    /// GA-1280A WBA1 value: a 16 KB window at C0000h.
    const GA1280A_WINDOW_C0000_16K: u16 = 0x20C1;

    /// Mode register 1 command: kanji dot access mode.
    const KANJI_DOT_ACCESS_MODE: u8 = 0x0B;
    /// Mode register 1 command: kanji code access mode.
    const KANJI_CODE_ACCESS_MODE: u8 = 0x0A;
    /// I/O port of the mode register 1.
    const MODE_REGISTER_1_PORT: u16 = 0x0068;
    /// I/O port of the kanji data.
    const KANJI_DATA_PORT: u16 = 0x00A9;

    /// Returns the GRCG mode value of `mode` with the first `plane_count` planes enabled.
    const fn grcg_mode_with_planes(mode: u8, plane_count: usize) -> u8 {
        mode | (0x0F & !((1u8 << plane_count) - 1))
    }

    #[test]
    fn grcg_waits_follow_the_enabled_plane_count() {
        for (cpu_mode, tcr_read_wait_cycles, write_wait_cycles) in [
            (CpuMode::High, [21, 21, 29, 37, 45], 10),
            (CpuMode::Low, [16, 16, 24, 30, 37], 8),
        ] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            for (plane_count, tcr_read_wait) in tcr_read_wait_cycles.into_iter().enumerate() {
                let context = format!("{plane_count} planes {cpu_mode:?}");
                write_grcg_mode(&mut bus, grcg_mode_with_planes(GRCG_MODE_TDW, plane_count));
                assert_eq!(bus.grcg.enabled_plane_count(), plane_count, "{context}");
                let tcr_read = waits_of(&mut bus, |bus| {
                    bus.read_byte(VRAM_ADDRESS);
                });
                assert_eq!(tcr_read, tcr_read_wait, "TCR read {context}");
                let tdw_write = waits_of(&mut bus, |bus| bus.write_byte(VRAM_ADDRESS, 0));
                assert_eq!(tdw_write, write_wait_cycles, "TDW write {context}");
                write_grcg_mode(&mut bus, grcg_mode_with_planes(GRCG_MODE_RMW, plane_count));
                let rmw_write = waits_of(&mut bus, |bus| bus.write_byte(VRAM_ADDRESS, 0));
                assert_eq!(rmw_write, write_wait_cycles, "RMW write {context}");
            }
        }
    }

    /// Runs a write of `value` to `address` with its T1 clock at `start_cycle` and returns the
    /// end of the display memory floor of the write.
    fn display_write_floor_end(
        bus: &mut Pc9801Bus<NoTrace>,
        start_cycle: u64,
        address: u32,
    ) -> u64 {
        cycle(bus, start_cycle, |bus| bus.write_byte(address, 0));
        bus.display_floor_until
    }

    #[test]
    fn display_write_floor_delays_the_next_display_cycle_of_every_region() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let read_of = |address: u32| {
            move |bus: &mut Pc9801Bus<NoTrace>| {
                bus.read_byte(address);
            }
        };
        assert_eq!(display_write_floor_end(&mut bus, 20, VRAM_ADDRESS), 20 + 16);
        assert_eq!(cycle(&mut bus, 35, read_of(TEXT_RAM_ADDRESS)), 12 + 1);
        assert_eq!(
            display_write_floor_end(&mut bus, 60, TEXT_RAM_ADDRESS),
            60 + 16
        );
        assert_eq!(cycle(&mut bus, 66, read_of(CG_WINDOW_ADDRESS)), 12 + 10);
        assert_eq!(
            display_write_floor_end(&mut bus, 100, CG_WINDOW_ADDRESS),
            100 + 16
        );
        assert_eq!(cycle(&mut bus, 116, read_of(VRAM_ADDRESS)), 12);
        assert_eq!(
            cycle(&mut bus, 120, |bus| bus.write_byte(VRAM_ADDRESS, 0)),
            10,
            "a read sets no floor"
        );
        assert_eq!(
            cycle(&mut bus, 121, |bus| bus.write_byte(TEXT_RAM_ADDRESS, 0)),
            10 + 15,
            "a write in the floor waits and starts its own floor at its delayed start"
        );
        assert_eq!(bus.display_floor_until, 136 + 16);
        assert_eq!(
            cycle(&mut bus, 140, read_of(RAM_ADDRESS)),
            1,
            "main memory ignores the floor"
        );

        write_grcg_mode(&mut bus, grcg_mode_with_planes(GRCG_MODE_TDW, 4));
        let tdw_start = bus.current_cycle;
        assert_eq!(
            display_write_floor_end(&mut bus, tdw_start, VRAM_ADDRESS),
            tdw_start + 30
        );
        assert_eq!(
            cycle(&mut bus, tdw_start + 29, read_of(TEXT_RAM_ADDRESS)),
            12 + 1
        );
        write_grcg_mode(&mut bus, grcg_mode_with_planes(GRCG_MODE_RMW, 1));
        let rmw_start = bus.current_cycle;
        assert_eq!(
            display_write_floor_end(&mut bus, rmw_start, VRAM_ADDRESS),
            rmw_start + 24
        );
        assert_eq!(
            cycle(&mut bus, rmw_start + 20, read_of(VRAM_ADDRESS)),
            12 + 4,
            "an RMW read takes the VRAM timing after the floor"
        );
    }

    #[test]
    fn text_board_area_up_to_a7fffh_takes_the_cg_window_timing() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let mut start_cycle = 100;
        for address in [CG_WINDOW_ADDRESS, 0xA5000, 0xA6001, 0xA7FFF] {
            let read = cycle(&mut bus, start_cycle, |bus| {
                bus.read_byte(address);
            });
            assert_eq!(read, 12, "read {address:05X}");
            let write = cycle(&mut bus, start_cycle + 100, |bus| {
                bus.write_byte(address, 0)
            });
            assert_eq!(write, 10, "write {address:05X}");
            start_cycle += 200;
        }
    }

    /// Display memory write floor of the PC-9801VX at 9.8304 MHz in CPU clocks: 1100 ns.
    const PC9801VX_HIGH_SPEED_WRITE_FLOOR_CLOCKS: u64 = 11;

    #[test]
    fn pc9801vx_display_write_starts_its_floor() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::High);
        assert_eq!(
            cycle(&mut bus, 20, |bus| bus.write_byte(VRAM_ADDRESS, 0)),
            11
        );
        assert_eq!(
            bus.display_floor_until,
            20 + PC9801VX_HIGH_SPEED_WRITE_FLOOR_CLOCKS
        );
    }

    #[test]
    fn pc9801vm_unmapped_areas_are_open_bus() {
        for (cpu_mode, open_bus_wait_cycles) in [(CpuMode::High, 2), (CpuMode::Low, 1)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            for address in [
                0xC0000, 0xD0000, 0xD7000, 0xDFFFF, 0xE0000, 0xE7D00, 0xE7FFF,
            ] {
                let read = waits_of(&mut bus, |bus| {
                    bus.read_byte(address);
                });
                assert_eq!(
                    read, open_bus_wait_cycles,
                    "read {address:05X} {cpu_mode:?}"
                );
                let write = waits_of(&mut bus, |bus| bus.write_byte(address, 0));
                assert_eq!(
                    write, open_bus_wait_cycles,
                    "write {address:05X} {cpu_mode:?}"
                );
            }
            for (address, memory_wait_cycles) in [(0xBFFFF, 0), (0xE8000, 1)] {
                bus.read_byte(address);
                assert_eq!(
                    bus.memory_cycle_wait_cycles, memory_wait_cycles,
                    "{address:05X} {cpu_mode:?}"
                );
                bus.drain_wait_cycles();
            }
        }
    }

    #[test]
    fn expansion_rom_answers_its_area() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        bus.insert_hdd(
            0,
            HddImage::from_raw(ONE_SECTOR_GEOMETRY, HddFormat::Hdi, vec![0; 512]),
            None,
        );
        assert!(bus.sasi.rom_installed());
        bus.read_byte(0xD7000);
        assert_eq!(bus.memory_cycle_wait_cycles, 1, "SASI ROM");
        bus.drain_wait_cycles();
        bus.read_byte(0xD8000);
        assert_eq!(
            bus.memory_cycle_wait_cycles, 2,
            "open bus after the SASI ROM"
        );
        bus.drain_wait_cycles();

        bus.install_soundboard_26k(false);
        bus.read_byte(0xCC000);
        assert_eq!(bus.memory_cycle_wait_cycles, 1, "sound ROM");
        bus.drain_wait_cycles();
    }

    /// I/O port of the mode register 2.
    const MODE_REGISTER_2_PORT: u16 = 0x006A;
    /// Mode register 2 command: analog palette, 16-color mode.
    const ANALOG_PALETTE_MODE: u8 = 0x01;
    /// Mode register 2 command: digital palette, 8-color mode.
    const DIGITAL_PALETTE_MODE: u8 = 0x00;
    /// Address in the E-plane VRAM area.
    const E_PLANE_ADDRESS: u32 = 0xE0000;

    #[test]
    fn e_plane_switch_at_runtime_updates_the_memory_class() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let e_plane_read = |bus: &mut Pc9801Bus<NoTrace>| {
            waits_of(bus, |bus| {
                bus.read_byte(E_PLANE_ADDRESS);
            })
        };
        assert_eq!(
            e_plane_read(&mut bus),
            2,
            "open bus while the E plane is disabled"
        );
        bus.set_graphics_extension_enabled(true);
        assert_eq!(e_plane_read(&mut bus), 2, "open bus in the digital mode");
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        assert_eq!(
            bus.memory.page_class(E_PLANE_ADDRESS),
            MEMORY_CLASS_DISPLAY_MEMORY
        );
        assert_eq!(e_plane_read(&mut bus), 12, "VRAM in the analog mode");
        assert_eq!(bus.memory_cycle_wait_cycles, 0);
        bus.io_write_byte(MODE_REGISTER_1_PORT, KANJI_DOT_ACCESS_MODE);
        assert_eq!(
            e_plane_read(&mut bus),
            12,
            "a mode register 1 write keeps the map"
        );
        bus.io_write_byte(MODE_REGISTER_2_PORT, DIGITAL_PALETTE_MODE);
        assert_eq!(e_plane_read(&mut bus), 2, "open bus after the digital mode");
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        bus.set_graphics_extension_enabled(false);
        assert_eq!(
            e_plane_read(&mut bus),
            2,
            "open bus while the graphics extension is disabled"
        );
    }

    #[test]
    fn grcg_access_to_the_e_plane_area_hits_nothing_while_the_plane_is_disabled() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        write_grcg_mode(&mut bus, GRCG_MODE_TDW);
        bus.write_byte(TEXT_RAM_ADDRESS, 0);
        let write = waits_of(&mut bus, |bus| bus.write_byte(E_PLANE_ADDRESS, 0xFF));
        assert_eq!(write, 2, "TDW write");
        write_grcg_mode(&mut bus, GRCG_MODE_RMW);
        let write = waits_of(&mut bus, |bus| bus.write_byte(E_PLANE_ADDRESS, 0xFF));
        assert_eq!(write, 2, "RMW write");
        assert!(bus.memory.graphics_vram.iter().all(|&byte| byte == 0));
        assert!(bus.memory.e_plane_vram.iter().all(|&byte| byte == 0));
        write_grcg_mode(&mut bus, GRCG_MODE_TDW);
        let mut value = 0;
        let read = waits_of(&mut bus, |bus| value = bus.read_byte(E_PLANE_ADDRESS));
        assert_eq!((read, value), (2, 0xFF), "TCR read");
    }

    /// Writes the four GRCG tile registers with `tiles`.
    fn write_grcg_tiles(bus: &mut Pc9801Bus<NoTrace>, tiles: [u8; 4]) {
        for tile in tiles {
            bus.io_write_byte(GRCG_TILE_PORT, tile);
        }
        bus.drain_wait_cycles();
        settle(bus);
    }

    #[test]
    fn grcg_reaches_the_e_plane_in_the_16_color_mode() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        write_grcg_mode(&mut bus, GRCG_MODE_TDW);
        write_grcg_tiles(&mut bus, [0x11, 0x22, 0x33, 0x5A]);
        let write = waits_of(&mut bus, |bus| bus.write_byte(E_PLANE_ADDRESS, 0));
        assert_eq!(write, 10, "TDW write");
        assert_eq!(
            bus.memory.e_plane_vram[0], 0x5A,
            "TDW write to the fourth plane"
        );
        let mut value = 0;
        let read = waits_of(&mut bus, |bus| value = bus.read_byte(E_PLANE_ADDRESS));
        assert_eq!((read, value), (45, 0xFF), "TCR read of four planes");
        write_grcg_mode(&mut bus, GRCG_MODE_RMW);
        write_grcg_tiles(&mut bus, [0x00; 4]);
        let write = waits_of(&mut bus, |bus| bus.write_byte(E_PLANE_ADDRESS, 0x0F));
        assert_eq!(write, 10, "RMW write");
        assert_eq!(
            bus.memory.e_plane_vram[0], 0x50,
            "RMW write to the fourth plane"
        );
    }

    #[test]
    fn pc9801vx_keeps_the_vram_timing_while_the_e_plane_is_disabled() {
        let mut bus = bus(MachineModel::PC9801VX, CpuMode::High);
        assert_eq!(
            bus.memory.page_class(E_PLANE_ADDRESS),
            MEMORY_CLASS_DISPLAY_MEMORY
        );
        let read = waits_of(&mut bus, |bus| {
            bus.read_byte(E_PLANE_ADDRESS);
        });
        assert_eq!(read, 13);
        let read = waits_of(&mut bus, |bus| {
            bus.read_byte(0xC0000);
        });
        assert_eq!(read, 3, "open bus");
    }

    /// Returns the memory wait states of a read of `address`.
    fn memory_wait_of_read(bus: &mut Pc9801Bus<NoTrace>, address: u32) -> i64 {
        bus.read_byte(address);
        let wait_cycles = bus.memory_cycle_wait_cycles;
        bus.drain_wait_cycles();
        wait_cycles
    }

    #[test]
    fn the_floppy_rom_of_the_pc9801f_keeps_the_main_memory_timing() {
        let mut bus = bus(MachineModel::PC9801F, CpuMode::High);
        let main_memory = bus.memory.page_class(0x00000);
        for (address, is_mapped) in [
            (0xD5FFF, false),
            (0xD6000, true),
            (0xD6FFF, true),
            (0xD7000, false),
        ] {
            let class = bus.memory.page_class(address);
            assert_eq!(class == main_memory, is_mapped, "{address:05X}");
        }
        assert_eq!(memory_wait_of_read(&mut bus, 0xD6000), 1);
        assert_eq!(memory_wait_of_read(&mut bus, 0xD6FFF), 1);
    }

    #[test]
    fn mapped_expansion_area_keeps_the_main_memory_timing() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        for address in [0xC0000, 0xC4000, 0xD0000, 0xD6000, 0xD8000, 0xD9FFF] {
            assert_eq!(memory_wait_of_read(&mut bus, address), 2, "{address:05X}");
        }
        bus.install_ga1280a();
        bus.io_write_word(GA1280A_WBA1_PORT, GA1280A_WINDOW_C0000_16K);
        assert_eq!(memory_wait_of_read(&mut bus, 0xC0000), 1, "GA-1280A window");
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xC3FFF),
            1,
            "GA-1280A window end"
        );
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xC4000),
            2,
            "after the window"
        );

        bus.ide.insert_drive(
            0,
            HddImage::from_raw(ONE_SECTOR_GEOMETRY, HddFormat::Hdi, vec![0; 512]),
            None,
        );
        bus.update_device_pages();
        assert_eq!(memory_wait_of_read(&mut bus, 0xD8000), 1, "IDE ROM");
        assert_eq!(memory_wait_of_read(&mut bus, 0xD9FFF), 1, "IDE ROM end");
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xDA000),
            2,
            "after the IDE ROM"
        );

        bus.memory.enable_ems_page_frame();
        assert_eq!(memory_wait_of_read(&mut bus, 0xC4000), 1, "EMS page frame");
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xD0000),
            2,
            "after the page frame"
        );
        bus.memory.enable_umb_region(None);
        for address in [0xD0000, 0xDA000, 0xDFFFF] {
            assert_eq!(
                memory_wait_of_read(&mut bus, address),
                1,
                "UMB {address:05X}"
            );
        }
    }

    /// GA-1280A WBA1 value: a 16 KB window at E0000h.
    const GA1280A_WINDOW_E0000_16K: u16 = 0x2E00;

    #[test]
    fn ga1280a_window_answers_wherever_the_wba_places_it() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        bus.install_ga1280a();
        bus.io_write_word(GA1280A_WBA1_PORT, GA1280A_WINDOW_E0000_16K);
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xE0000),
            1,
            "window at E0000h"
        );
        assert_eq!(memory_wait_of_read(&mut bus, 0xE3FFF), 1, "window end");
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xE4000),
            2,
            "after the window"
        );
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xC0000),
            2,
            "C0000h without the window"
        );
        bus.io_write_word(GA1280A_WBA1_PORT, GA1280A_WINDOW_C0000_16K);
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xE0000),
            2,
            "E0000h after the window"
        );
        assert_eq!(
            memory_wait_of_read(&mut bus, 0xC0000),
            1,
            "window at C0000h"
        );
    }

    #[test]
    fn pc9801f_has_no_16_color_mode() {
        let mut bus = bus(MachineModel::PC9801F, CpuMode::High);
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        assert!(!bus.memory.e_plane_enabled);
        assert_eq!(
            bus.memory.page_class(E_PLANE_ADDRESS),
            MEMORY_CLASS_OPEN_BUS
        );
        assert_ne!(
            bus.io_read_byte(SYSTEM_PPI_PORT_B) & GRAPHICS_EXTENSION_ABSENT,
            0,
            "port 42h reports no graphics extension"
        );
        let mut vm = self::bus(MachineModel::PC9801VM, CpuMode::High);
        assert_eq!(
            vm.io_read_byte(SYSTEM_PPI_PORT_B) & GRAPHICS_EXTENSION_ABSENT,
            0,
            "port 42h of the PC-9801VM reports the graphics extension"
        );
    }

    /// I/O port of the port B of the system PPI.
    const SYSTEM_PPI_PORT_B: u16 = 0x0042;
    /// Port B bit of the system PPI that reports no graphics extension.
    const GRAPHICS_EXTENSION_ABSENT: u8 = 0x08;
    /// Address in E0000h-E7FFFh inside a page of a closed GA-1280A register aperture.
    const E_PLANE_APERTURE_ADDRESS: u32 = 0xE1000;

    /// Returns a PC-9801RA with a GA-1280A whose closed WBA1 window leaves a register aperture
    /// in the page of [`E_PLANE_APERTURE_ADDRESS`].
    fn pc9801ra_with_a_ga1280a_aperture_in_the_e_plane_area() -> Pc9801Bus<NoTrace> {
        let mut bus = bus(MachineModel::PC9801RA, CpuMode::High);
        bus.install_ga1280a();
        bus.io_write_word(GA1280A_WBA1_PORT, GA1280A_WINDOW_C0000_16K);
        bus.io_write_word(GA1280A_WBA1_PORT, 0);
        let mut covers_e1000 = false;
        bus.ga1280a
            .as_ref()
            .expect("the GA-1280A is installed")
            .for_each_answered_range(|first_address, last_address| {
                covers_e1000 |= first_address >> 12 <= E_PLANE_APERTURE_ADDRESS >> 12
                    && last_address >> 12 >= E_PLANE_APERTURE_ADDRESS >> 12;
            });
        assert!(covers_e1000, "an aperture lies in the page of E1000h");
        bus
    }

    #[test]
    fn enabled_e_plane_wins_over_ga1280a_apertures() {
        let mut bus = pc9801ra_with_a_ga1280a_aperture_in_the_e_plane_area();
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        assert!(bus.memory.e_plane_enabled);
        assert_eq!(
            bus.memory.page_class(E_PLANE_APERTURE_ADDRESS),
            MEMORY_CLASS_DISPLAY_MEMORY
        );
        assert_eq!(bus.memory.page_class(0xC1000), MEMORY_CLASS_MAIN_MEMORY);

        write_grcg_mode(&mut bus, GRCG_MODE_TDW);
        write_grcg_tiles(&mut bus, [0x5A, 0x00, 0x00, 0x00]);
        let write = waits_of(&mut bus, |bus| bus.write_byte(E_PLANE_APERTURE_ADDRESS, 0));
        assert_eq!(write, 22, "GRCG TDW write with the VRAM waits");
        assert_eq!(bus.graphics_plane_read_byte(0, 0x1000), 0x5A);
    }

    #[test]
    fn ga1280a_apertures_win_over_the_disabled_e_plane() {
        let mut bus = pc9801ra_with_a_ga1280a_aperture_in_the_e_plane_area();
        assert!(!bus.memory.e_plane_enabled);
        assert_eq!(
            bus.memory.page_class(E_PLANE_APERTURE_ADDRESS),
            MEMORY_CLASS_MAIN_MEMORY
        );
        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        assert_eq!(
            bus.memory.page_class(E_PLANE_APERTURE_ADDRESS),
            MEMORY_CLASS_DISPLAY_MEMORY
        );
        bus.io_write_byte(MODE_REGISTER_2_PORT, DIGITAL_PALETTE_MODE);
        assert_eq!(
            bus.memory.page_class(E_PLANE_APERTURE_ADDRESS),
            MEMORY_CLASS_MAIN_MEMORY
        );
    }

    /// I/O port of the GA-1280A WBA2 register.
    const GA1280A_WBA2_PORT: u16 = 0x17D8;
    /// GA-1280A WBA2 value: a 32 KB window at E0000h.
    const GA1280A_WINDOW_E0000_32K: u16 = 0x30E1;
    /// Address of main memory on the PC-9821AP: the first byte of extended memory.
    const EXTENDED_MEMORY_ADDRESS: u32 = 0x100000;

    #[test]
    fn pc9821ap_ga1280a_window_in_the_disabled_e_plane_area_takes_the_device_timing() {
        let mut bus = bus(MachineModel::PC9821AP, CpuMode::High);
        bus.install_ga1280a();
        bus.io_write_byte(MODE_REGISTER_2_PORT, DIGITAL_PALETTE_MODE);
        bus.io_write_word(GA1280A_WBA2_PORT, GA1280A_WINDOW_E0000_32K);
        for address in (E_PLANE_AREA_START..=E_PLANE_AREA_END).step_by(0x1000) {
            assert_eq!(
                bus.memory.page_class(address),
                MEMORY_CLASS_MAIN_MEMORY,
                "page {address:05X}"
            );
        }
        let main_memory_write = waits_of(&mut bus, |bus| {
            bus.write_word(EXTENDED_MEMORY_ADDRESS, 0x1234);
        });
        let window_write = waits_of(&mut bus, |bus| bus.write_word(E_PLANE_AREA_START, 0x1234));
        assert_eq!(window_write, main_memory_write);

        bus.io_write_byte(MODE_REGISTER_2_PORT, ANALOG_PALETTE_MODE);
        assert_eq!(
            bus.memory.page_class(E_PLANE_AREA_START),
            MEMORY_CLASS_DISPLAY_MEMORY
        );
        let e_plane_write = waits_of(&mut bus, |bus| bus.write_word(E_PLANE_AREA_START, 0x1234));
        assert!(
            e_plane_write > window_write,
            "the enabled E plane takes the VRAM waits"
        );
    }

    #[test]
    fn restore_rebuilds_the_memory_classes() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        bus.memory.enable_umb_region(None);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let mut restored = self::bus(MachineModel::PC9801VM, CpuMode::High);
        assert_eq!(restored.memory.page_class(0xD0000), MEMORY_CLASS_OPEN_BUS);
        restored
            .restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(
            restored.memory.page_class(0xD0000),
            MEMORY_CLASS_MAIN_MEMORY
        );
    }

    #[test]
    fn kanji_dot_read_takes_its_duration() {
        for (cpu_mode, io_wait_cycles) in [(CpuMode::High, 3), (CpuMode::Low, 2)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            bus.io_write_byte(MODE_REGISTER_1_PORT, KANJI_DOT_ACCESS_MODE);
            let dot_read = waits_of(&mut bus, |bus| {
                bus.io_read_byte(KANJI_DATA_PORT);
            });
            assert_eq!(dot_read, io_wait_cycles + 4, "dot access {cpu_mode:?}");
            bus.io_write_byte(MODE_REGISTER_1_PORT, KANJI_CODE_ACCESS_MODE);
            let code_read = waits_of(&mut bus, |bus| {
                bus.io_read_byte(KANJI_DATA_PORT);
            });
            assert_eq!(code_read, io_wait_cycles, "code access {cpu_mode:?}");
        }
        let mut vx = bus(MachineModel::PC9801VX, CpuMode::High);
        vx.io_write_byte(MODE_REGISTER_1_PORT, KANJI_DOT_ACCESS_MODE);
        let vx_read = waits_of(&mut vx, |bus| {
            bus.io_read_byte(KANJI_DATA_PORT);
        });
        assert_eq!(vx_read, 4 + 4, "dot access on the 80286 bus");
    }

    #[test]
    fn grcg_tile_write_takes_the_grcg_register_timing() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        let tile_write = cycle(&mut bus, 20, |bus| bus.io_write_byte(GRCG_TILE_PORT, 0));
        assert_eq!(tile_write, 3 + 2);
        assert_eq!(
            bus.io_recovery_until,
            20 + ACCESS_CLOCKS_AFTER_T1_8086 + 5 + 1 + 2
        );
    }

    #[test]
    fn pc9801vm_board_and_wait_port_take_no_extra_wait() {
        for (cpu_mode, io_wait_cycles) in [(CpuMode::High, 3), (CpuMode::Low, 2)] {
            let mut bus = bus(MachineModel::PC9801VM, cpu_mode);
            bus.install_soundboard_26k(false);
            let board_read = waits_of(&mut bus, |bus| {
                bus.io_read_byte(SOUNDBOARD_STATUS_PORT);
            });
            assert_eq!(board_read, io_wait_cycles, "C-bus board read {cpu_mode:?}");
            let wait_port_write = waits_of(&mut bus, |bus| bus.io_write_byte(WAIT_PORT, 0));
            assert_eq!(
                wait_port_write, io_wait_cycles,
                "wait port write {cpu_mode:?}"
            );
        }
    }

    #[test]
    fn save_state_round_trip_inside_a_floor_keeps_the_floor() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        display_write_floor_end(&mut bus, 20, VRAM_ADDRESS);
        bus.write_byte(TEXT_RAM_ADDRESS, 0);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        let mut restored = self::bus(MachineModel::PC9801VM, CpuMode::High);
        restored
            .restore_runtime_state(state)
            .expect("restore of the bus state");
        assert_eq!(restored.display_floor_until, bus.display_floor_until);
        assert!(restored.bus_cycle_waits_for_display_floor);
        assert_eq!(restored.bus_cycle_display_floor_clocks, 16);
        assert_eq!(restored.drain_wait_cycles(), bus.drain_wait_cycles());
        assert_eq!(
            restored.memory.page_class(E_PLANE_ADDRESS),
            MEMORY_CLASS_OPEN_BUS
        );
    }

    #[test]
    fn restore_rejects_invalid_floor_state() {
        let mut bus = bus(MachineModel::PC9801VM, CpuMode::High);
        display_write_floor_end(&mut bus, 20, VRAM_ADDRESS);
        let state = bus
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut bus, &state, |state| {
            state.bus_cycle_display_floor_clocks = 17;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.display_cycle_wait_cycles = 46;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.display_floor_until =
                state.current_cycle + MAX_BUS_CYCLE_WAIT_CYCLES + 1 + 2 + 67 + 1;
        }));
        assert!(rejects(&mut bus, &state, |state| {
            state.current_cycle = u64::MAX - 1;
            state.display_floor_until = u64::MAX;
        }));
        for (floor_clocks, display_cycle_wait_cycles, memory_cycle_wait_cycles) in
            [(67, 45, 2), (30, 21, 1), (0, 10, 0)]
        {
            let mut valid = state.clone();
            valid.bus_cycle_display_floor_clocks = floor_clocks;
            valid.display_cycle_wait_cycles = display_cycle_wait_cycles;
            valid.memory_cycle_wait_cycles = memory_cycle_wait_cycles;
            valid.display_floor_until =
                valid.current_cycle + MAX_BUS_CYCLE_WAIT_CYCLES + 1 + 2 + 67;
            bus.restore_runtime_state(valid)
                .expect("restore of a valid floor");
        }
        bus.restore_runtime_state(state)
            .expect("restore of the valid state");

        let mut vx = self::bus(MachineModel::PC9801VX, CpuMode::High);
        let vx_state = vx
            .capture_runtime_state()
            .expect("capture of the bus state");
        assert!(rejects(&mut vx, &vx_state, |state| {
            state.bus_cycle_display_floor_clocks = 17;
        }));
        assert!(rejects(&mut vx, &vx_state, |state| {
            state.display_floor_until =
                state.current_cycle + MAX_BUS_CYCLE_WAIT_CYCLES + 1 + 2 + 68;
        }));
    }
}
