//! WD17xx-family floppy disk controller.
//!
//! The controller is transport-agnostic: the machine layer owns the I/O port
//! decode and calls the register accessors ([`Wd17xxFdc::write_command`],
//! [`Wd17xxFdc::read_status`], the track/sector/data registers) directly. It is
//! a passive device: the bus polls [`Wd17xxFdc::irq_line`] /
//! [`Wd17xxFdc::next_task_cycle`] and runs the scheduled task via
//! [`Wd17xxFdc::run_task`]. Sector data moves either over DMA (the bus performs
//! the block transfer requested by [`Wd17xxOutcome`]) or over a CPU-polled PIO
//! path ([`Wd17xxFdc::read_data_pio`] / [`Wd17xxFdc::write_data_pio`] with the
//! DRQ handshake), selected by the `PLATFORM` const generic.
//!
//! Command decode and status assembly follow the WD1793 model. Machine-specific
//! transfer behavior and composite drive-status register are selected at compile
//! time so host quirks do not leak into one another. The [`Wd17xxTiming`] holds
//! the timing of the controller and its drives.
//!
//! The controller owns the presence of the disks in its drives. A disk on its
//! way is out of reach of the commands and the direct sector accessors. The
//! drive reads not ready until the disk arrives. A removal and a runtime
//! arrival latch the media change of the drive.
//!
//! The controller converts the machine cycles of its callers to drive time. The
//! due times of its tasks and of the disk arrival are drive times. They keep
//! their distance when [`Wd17xxFdc::set_cpu_clock`] changes the clock.

mod clock;
mod rotational;
mod timing;

use clock::MachineClock;
use common::DriveAccessFlag;
use rotational::{RotationalEngine, RotationalState};
pub use timing::{FixedDelayTiming, FixedSeek, RotationalTiming, Wd17xxLatencies, Wd17xxTiming};

use crate::{
    floppy::{
        FormatDataField, MountedFloppy,
        d88::{D88Sector, SectorDefect},
    },
    floppy_drive::{
        MediaDensity,
        disk_access::{AccessMode, recorded_density},
    },
    floppy_presence::{FloppyPresence, PresenceEdges},
};

/// Number of physical drives the controller tracks.
const DRIVE_COUNT: usize = 4;

/// Status busy bit.
const STATUS_BUSY: u8 = 0x01;
/// Type I status index-hole bit.
const STATUS_INDEX: u8 = 0x02;
/// Data-request line, mirrored into the status register during a PIO transfer.
const STATUS_DRQ: u8 = 0x02;
/// Type I status track-zero bit.
const STATUS_TRACK00: u8 = 0x04;
/// Type II and III status lost-data bit.
const STATUS_LOST_DATA: u8 = 0x04;
/// Type II and III status CRC-error bit.
const STATUS_CRC_ERROR: u8 = 0x08;
/// Type II and III status record-not-found bit.
const STATUS_RECORD_NOT_FOUND: u8 = 0x10;
/// Type I status seek-error bit.
const STATUS_SEEK_ERROR: u8 = 0x10;
/// Write-command status write-fault bit.
const STATUS_WRITE_FAULT: u8 = 0x20;
/// Write-command status write-protect bit.
const STATUS_WRITE_PROTECT: u8 = 0x40;
/// Status drive-not-ready bit.
const STATUS_NOT_READY: u8 = 0x80;

/// Composite drive-status disk-changed bit.
const DRIVE_STATUS_DISK_CHANGED: u8 = 0x01;
/// Composite drive-status ready bit.
const DRIVE_STATUS_READY: u8 = 0x02;

/// Composite drive-control IRQ-enable bit.
const CONTROL_IRQ_ENABLE: u8 = 0x01;
/// Composite drive-control double-density bit.
const CONTROL_DOUBLE_DENSITY: u8 = 0x02;
/// Composite drive-control side-one bit.
const CONTROL_SIDE_ONE: u8 = 0x04;
/// Composite drive-control motor bit.
const CONTROL_MOTOR: u8 = 0x10;
/// Composite drive-control clock bit: 0 selects 2 MHz for high density, 1
/// selects 1 MHz for double density.
const CONTROL_CLOCK_1_MHZ: u8 = 0x20;

/// Composite drive-select drive mask.
const SELECT_DRIVE_MASK: u8 = 0x0F;
/// Composite drive-select high-speed bit.
const SELECT_HISPD: u8 = 0x40;
/// Composite drive-select mode-B bit.
const SELECT_MODEB: u8 = 0x80;

/// Command byte flag selecting multi-sector transfer (read/write sector).
const CMD_MULTI_SECTOR: u8 = 0x10;
/// Read and write sector flag that compares the head number of the ID field
/// with [`CMD_SIDE_NUMBER`].
const CMD_SIDE_COMPARE: u8 = 0x02;
/// Read and write sector flag that holds the expected side number.
const CMD_SIDE_NUMBER: u8 = 0x08;
/// Type I flag that verifies the track number after the steps.
const CMD_VERIFY: u8 = 0x04;
/// Force-interrupt flag requesting an immediate interrupt.
const CMD_FORCE_IRQ: u8 = 0x08;
/// Force-interrupt condition bit of an interrupt at every index pulse.
const CMD_INDEX_IRQ: u8 = 0x04;
/// Write sector flag a0 selecting the deleted data address mark.
const CMD_DELETED_DATA_MARK: u8 = 0x01;

/// The undocumented command the SYSROM issues at startup; treated as a no-op.
const CMD_UNKNOWN_FE: u8 = 0xFE;

/// Write Track byte that writes an MFM 0xA1 sync byte with a missing clock.
const WRITE_TRACK_SYNC: u8 = 0xF5;
/// Write Track byte that writes the ID address mark.
const WRITE_TRACK_ID_MARK: u8 = 0xFE;
/// Write Track byte that writes the data address mark.
const WRITE_TRACK_DATA_MARK: u8 = 0xFB;
/// Write Track byte that writes the deleted data address mark. The bytes up
/// to [`WRITE_TRACK_DATA_MARK`] write data address marks too; 0xF8 and 0xF9
/// mark deleted data.
const WRITE_TRACK_DELETED_DATA_MARK: u8 = 0xF8;
/// Write Track byte that writes the two CRC bytes.
const WRITE_TRACK_CRC: u8 = 0xF7;

/// The highest track the head can step to.
const MAX_TRACK: i32 = 82;

/// Force-interrupt acknowledge delay in nanoseconds.
const FORCE_IRQ_DELAY_NS: u64 = 20_000;

/// Synthesized index-hole duration in nanoseconds.
const INDEX_HOLE_NS: u128 = 2_000_000;

/// The high-nibble decode of a WD1793 command byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandType {
    Restore,
    Seek,
    Step,
    StepIn,
    StepOut,
    ReadSector,
    WriteSector,
    ReadAddress,
    ForceInterrupt,
    ReadTrack,
    WriteTrack,
}

impl CommandType {
    fn decode(command: u8) -> Self {
        match command & 0xF0 {
            0x00 => CommandType::Restore,
            0x10 => CommandType::Seek,
            0x20 | 0x30 => CommandType::Step,
            0x40 | 0x50 => CommandType::StepIn,
            0x60 | 0x70 => CommandType::StepOut,
            0x80 | 0x90 => CommandType::ReadSector,
            0xA0 | 0xB0 => CommandType::WriteSector,
            0xC0 => CommandType::ReadAddress,
            0xD0 => CommandType::ForceInterrupt,
            0xE0 => CommandType::ReadTrack,
            _ => CommandType::WriteTrack,
        }
    }

    fn is_type1(self) -> bool {
        matches!(
            self,
            CommandType::Restore
                | CommandType::Seek
                | CommandType::Step
                | CommandType::StepIn
                | CommandType::StepOut
        )
    }
}

/// A DMA transfer the bus must perform on the controller's behalf. Only produced
/// by the FM Towns specialization; the PIO platforms stage bytes internally.
#[derive(Debug, Default)]
pub struct Wd17xxOutcome {
    /// Bytes to push to memory over DMA (read sector/address/track).
    pub dma_read: Option<Vec<u8>>,
    /// Byte count to pull from memory over DMA (write sector/track).
    pub dma_write_len: Option<usize>,
}

/// FM Towns host platform selector for [`Wd17xxFdc`].
pub const WD17XX_PLATFORM_FM_TOWNS: u8 = 0;
/// Sharp X1 host platform selector for [`Wd17xxFdc`].
pub const WD17XX_PLATFORM_X1: u8 = 1;
/// Fujitsu FM-7 host platform selector for [`Wd17xxFdc`].
pub const WD17XX_PLATFORM_FM7: u8 = 2;
/// Sony MSX host platform selector for [`Wd17xxFdc`].
pub const WD17XX_PLATFORM_MSX: u8 = 3;

/// Byte periods the host has to service the first data request of Write Sector.
const WRITE_SECTOR_START_WINDOW_BYTES: u64 = 8;
/// Byte periods the host has to service the first data request of Write Track.
const WRITE_TRACK_START_WINDOW_BYTES: u64 = 3;
/// Byte periods between the first and the second data request of Write Sector in
/// double density: the gap, the sync bytes and the data mark.
const WRITE_SECTOR_LEAD_IN_BYTES_DOUBLE_DENSITY: u64 = 36;
/// Byte periods between the first and the second data request of Write Sector in
/// single density: the gap, the sync bytes and the data mark.
const WRITE_SECTOR_LEAD_IN_BYTES_SINGLE_DENSITY: u64 = 16;

/// The command currently awaiting its DMA transfer to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTransfer {
    None,
    ReadSector { length: usize },
    WriteSector,
    ReadAddress,
    ReadTrack,
    WriteTrack,
}

save_state::runtime_state! {
/// Authoritative WD17xx electronics state without mounted floppy resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wd17xxFdcState {
    command: u8,
    track_register: u8,
    sector_register: u8,
    data_register: u8,
    status: u8,
    command_type: u8,
    busy: bool,
    pending_type: u8,
    pending_length: usize,
    drive_select: usize,
    side: u8,
    motor_on: bool,
    double_density: bool,
    irq_enable: bool,
    high_speed: [bool; DRIVE_COUNT],
    high_capacity: [bool; DRIVE_COUNT],
    high_data_rate: bool,
    select_bits: u8,
    track_position: [i32; DRIVE_COUNT],
    last_step_direction: i32,
    disk_changed: [bool; DRIVE_COUNT],
    irq_pending: bool,
    command_task_time: Option<u64>,
    motor_off_time: Option<u64>,
    data_request: bool,
    pio_read_buffer: Vec<u8>,
    pio_read_index: usize,
    pio_write_accumulator: Vec<u8>,
    pio_write_expected: usize,
    pio_next_byte_cycle: u64,
    pio_cycle_remainder: u64,
    transfer_result_status: u8,
    clock: MachineClock,
    presence: FloppyPresence,
    rotational: Option<RotationalState>,
    media: save_state::MediaManifest,
}}

/// Density and access mode that select the spindle speed of a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DriveMode {
    media_density: MediaDensity,
    access_mode: AccessMode,
}

/// WD17xx floppy disk controller specialized for a host platform.
pub struct Wd17xxFdc<const PLATFORM: u8> {
    drives: [Option<MountedFloppy>; DRIVE_COUNT],

    // Registers.
    command: u8,
    track_reg: u8,
    sector_reg: u8,
    data_reg: u8,
    status: u8,

    // Decoded command state.
    command_type: CommandType,
    busy: bool,
    pending: PendingTransfer,

    // Drive / mechanism state.
    drive_select: usize,
    side: u8,
    motor_on: bool,
    double_density: bool,
    irq_enable: bool,
    /// Selected mode of each drive.
    drive_modes: [DriveMode; DRIVE_COUNT],
    /// Density whose data rate and step rate the controller clock gives.
    clock_density: MediaDensity,
    select_bits: u8,
    track_pos: [i32; DRIVE_COUNT],
    last_step_dir: i32,
    disk_changed: [bool; DRIVE_COUNT],
    /// Presence of the disks in the drives. A disk on its way stays out of
    /// reach of the commands and the direct sector accessors. The cycles of
    /// the presence are nanoseconds of drive time.
    presence: FloppyPresence,
    /// Physical drives, which exist with [`Wd17xxTiming::Rotational`].
    rotational: Option<RotationalEngine>,

    irq_pending: bool,
    /// Drive time at which the scheduled command task is due.
    command_task_time: Option<u64>,
    /// Drive time at which the motor switches off.
    motor_off_time: Option<u64>,

    // PIO transfer state (unused in DMA mode).
    drq: bool,
    pio_read_buffer: Vec<u8>,
    pio_read_index: usize,
    pio_write_accum: Vec<u8>,
    pio_write_expected: usize,
    pio_next_byte_cycle: u64,
    pio_cycle_remainder: u64,
    transfer_result_status: u8,

    clock: MachineClock,
    timing: Wd17xxTiming,

    /// Sticky flag of a sector or track data transfer on any drive.
    access: DriveAccessFlag,
}

fn ns_to_cycles(ns: u64, cpu_clock_hz: u32) -> u64 {
    ns.saturating_mul(u64::from(cpu_clock_hz)) / 1_000_000_000
}

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// Whether the machine transfers the data of a record as one block.
    const TRANSFERS_BLOCKS: bool = PLATFORM == WD17XX_PLATFORM_FM_TOWNS;

    /// Whether the ready line of a drive waits for the end of its signal hold.
    const READY_AFTER_SIGNAL_HOLD: bool = PLATFORM == WD17XX_PLATFORM_FM_TOWNS;

    /// Creates a controller with all drives empty.
    pub fn new(cpu_clock_hz: u32, timing: Wd17xxTiming) -> Self {
        Self {
            drives: [None, None, None, None],
            command: 0,
            track_reg: 0,
            sector_reg: 1,
            data_reg: 0,
            status: 0,
            command_type: CommandType::ForceInterrupt,
            busy: false,
            pending: PendingTransfer::None,
            drive_select: 0,
            side: 0,
            motor_on: false,
            double_density: true,
            irq_enable: false,
            drive_modes: [DriveMode {
                media_density: MediaDensity::Double,
                access_mode: AccessMode::Standard,
            }; DRIVE_COUNT],
            clock_density: MediaDensity::Double,
            select_bits: 0,
            track_pos: [0; DRIVE_COUNT],
            last_step_dir: 1,
            disk_changed: [false; DRIVE_COUNT],
            presence: FloppyPresence::new(),
            rotational: match timing {
                Wd17xxTiming::FixedDelay(_) => None,
                Wd17xxTiming::Rotational(timing) => Some(RotationalEngine::new(timing)),
            },
            irq_pending: false,
            command_task_time: None,
            motor_off_time: None,
            drq: false,
            pio_read_buffer: Vec::new(),
            pio_read_index: 0,
            pio_write_accum: Vec::new(),
            pio_write_expected: 0,
            pio_next_byte_cycle: 0,
            pio_cycle_remainder: 0,
            transfer_result_status: 0,
            clock: MachineClock::new(cpu_clock_hz),
            timing,
            access: DriveAccessFlag::new(),
        }
    }

    /// Changes the clock that counts the machine cycles at machine cycle `now`.
    /// The drives keep their speed. The due cycles of the tasks and of the disk
    /// arrival change with the clock. Fixed delays need a constant clock.
    pub fn set_cpu_clock(&mut self, cpu_clock_hz: u32, now: u64) {
        debug_assert!(self.rotational.is_some());
        if self.clock.clock_hz() != cpu_clock_hz {
            self.clock.change_rate(cpu_clock_hz, now);
        }
    }

    /// Schedules the command task at a machine cycle.
    fn schedule_command_task(&mut self, cycle: u64) {
        self.command_task_time = Some(self.drive_time(cycle));
    }

    /// Returns whether the command task is scheduled and due at `now`.
    fn command_task_due(&self, now: u64) -> bool {
        self.command_task_time
            .is_some_and(|time| time <= self.drive_time(now))
    }

    /// Returns the delay of the immediate interrupt of a force interrupt.
    fn force_irq_delay_cycles(&self) -> u64 {
        ns_to_cycles(FORCE_IRQ_DELAY_NS, self.clock.clock_hz()).max(1)
    }

    /// Returns the delays of [`Wd17xxTiming::FixedDelay`].
    fn fixed_delay(&self) -> &FixedDelayTiming {
        match &self.timing {
            Wd17xxTiming::FixedDelay(timing) => timing,
            Wd17xxTiming::Rotational(_) => unreachable!("the timing has no fixed delays"),
        }
    }

    /// Returns whether a Type I command passes the cylinders one by one.
    fn steps_each_cylinder(&self) -> bool {
        matches!(self.fixed_delay().seek, FixedSeek::EachStep(_))
    }

    /// Delay of the running Type I command up to its next head movement.
    fn seek_delay_cycles(&self) -> u64 {
        let delay = match self.fixed_delay().seek {
            FixedSeek::WholeSeek(delay) => delay,
            FixedSeek::EachStep(periods) => periods[usize::from(self.command & 0x03)],
        };
        ns_to_cycles(delay, self.clock.clock_hz()).max(1)
    }

    /// Delay up to the start of a transfer.
    fn sector_delay_cycles(&self) -> u64 {
        ns_to_cycles(
            self.fixed_delay().sector_delay_nanoseconds,
            self.clock.clock_hz(),
        )
        .max(1)
    }

    /// Time between two index pulses.
    fn revolution_ns(&self) -> u128 {
        u128::from(self.fixed_delay().revolution_nanoseconds)
    }

    /// Returns whether a sector or track data transfer happened since the
    /// last call and clears the record.
    pub fn take_drive_access(&self) -> bool {
        self.access.take()
    }

    /// Captures controller electronics and mounted-media identities.
    pub fn capture_state(&self) -> Result<Wd17xxFdcState, save_state::StateValidationError> {
        let (pending_type, pending_length) = match self.pending {
            PendingTransfer::None => (0, 0),
            PendingTransfer::ReadSector { length } => (1, length),
            PendingTransfer::WriteSector => (2, 0),
            PendingTransfer::ReadAddress => (3, 0),
            PendingTransfer::ReadTrack => (4, 0),
            PendingTransfer::WriteTrack => (5, 0),
        };
        Ok(Wd17xxFdcState {
            command: self.command,
            track_register: self.track_reg,
            sector_register: self.sector_reg,
            data_register: self.data_reg,
            status: self.status,
            command_type: self.command_type as u8,
            busy: self.busy,
            pending_type,
            pending_length,
            drive_select: self.drive_select,
            side: self.side,
            motor_on: self.motor_on,
            double_density: self.double_density,
            irq_enable: self.irq_enable,
            high_speed: self
                .drive_modes
                .map(|mode| mode.media_density == MediaDensity::High),
            high_capacity: self
                .drive_modes
                .map(|mode| mode.access_mode == AccessMode::HighCapacity),
            high_data_rate: self.clock_density == MediaDensity::High,
            select_bits: self.select_bits,
            track_position: self.track_pos,
            last_step_direction: self.last_step_dir,
            disk_changed: self.disk_changed,
            irq_pending: self.irq_pending,
            command_task_time: self.command_task_time,
            motor_off_time: self.motor_off_time,
            data_request: self.drq,
            pio_read_buffer: self.pio_read_buffer.clone(),
            pio_read_index: self.pio_read_index,
            pio_write_accumulator: self.pio_write_accum.clone(),
            pio_write_expected: self.pio_write_expected,
            pio_next_byte_cycle: self.pio_next_byte_cycle,
            pio_cycle_remainder: self.pio_cycle_remainder,
            transfer_result_status: self.transfer_result_status,
            clock: self.clock.clone(),
            presence: self.presence.clone(),
            rotational: self
                .rotational
                .as_ref()
                .map(RotationalEngine::capture_state),
            media: self.media_manifest()?,
        })
    }

    /// Restores the controller electronics at machine cycle `now` while retaining
    /// mounted floppy resources.
    pub fn restore_state(
        &mut self,
        state: Wd17xxFdcState,
        now: u64,
    ) -> Result<(), save_state::StateValidationError> {
        state.media.verify_current(&self.media_manifest()?)?;
        state.presence.validate(self.mounted_mask())?;
        if state.drive_select >= DRIVE_COUNT
            || state.rotational.is_some() != self.rotational.is_some()
            || state.side > 1
            || !state.clock.is_valid_at(now)
            || state.pio_read_index > state.pio_read_buffer.len()
            || state.pio_write_accumulator.len() > state.pio_write_expected
        {
            return Err(save_state::StateValidationError::new(
                "WD17xx state invariant is invalid",
            ));
        }
        let density = |high| {
            if high {
                MediaDensity::High
            } else {
                MediaDensity::Double
            }
        };
        let drive_modes = std::array::from_fn(|drive| DriveMode {
            media_density: density(state.high_speed[drive]),
            access_mode: if state.high_capacity[drive] {
                AccessMode::HighCapacity
            } else {
                AccessMode::Standard
            },
        });
        let clock_density = density(state.high_data_rate);
        if let (Some(engine), Some(rotational)) = (&self.rotational, &state.rotational) {
            let transfers_bytes = state.pio_read_index < state.pio_read_buffer.len()
                || state.pio_write_accumulator.len() < state.pio_write_expected;
            engine.validate_state(
                rotational,
                state.drive_select,
                state.clock.time_at(now),
                transfers_bytes,
            )?;
        }
        let command_type = match state.command_type {
            0 => CommandType::Restore,
            1 => CommandType::Seek,
            2 => CommandType::Step,
            3 => CommandType::StepIn,
            4 => CommandType::StepOut,
            5 => CommandType::ReadSector,
            6 => CommandType::WriteSector,
            7 => CommandType::ReadAddress,
            8 => CommandType::ForceInterrupt,
            9 => CommandType::ReadTrack,
            10 => CommandType::WriteTrack,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "WD17xx command type is invalid",
                ));
            }
        };
        let pending = match state.pending_type {
            0 => PendingTransfer::None,
            1 => PendingTransfer::ReadSector {
                length: state.pending_length,
            },
            2 => PendingTransfer::WriteSector,
            3 => PendingTransfer::ReadAddress,
            4 => PendingTransfer::ReadTrack,
            5 => PendingTransfer::WriteTrack,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "WD17xx pending transfer is invalid",
                ));
            }
        };
        self.command = state.command;
        self.track_reg = state.track_register;
        self.sector_reg = state.sector_register;
        self.data_reg = state.data_register;
        self.status = state.status;
        self.command_type = command_type;
        self.busy = state.busy;
        self.pending = pending;
        self.drive_select = state.drive_select;
        self.side = state.side;
        self.motor_on = state.motor_on;
        self.double_density = state.double_density;
        self.irq_enable = state.irq_enable;
        self.drive_modes = drive_modes;
        self.clock_density = clock_density;
        self.select_bits = state.select_bits;
        self.track_pos = state.track_position;
        self.last_step_dir = state.last_step_direction;
        self.disk_changed = state.disk_changed;
        self.irq_pending = state.irq_pending;
        self.command_task_time = state.command_task_time;
        self.motor_off_time = state.motor_off_time;
        self.drq = state.data_request;
        self.pio_read_buffer = state.pio_read_buffer;
        self.pio_read_index = state.pio_read_index;
        self.pio_write_accum = state.pio_write_accumulator;
        self.pio_write_expected = state.pio_write_expected;
        self.pio_next_byte_cycle = state.pio_next_byte_cycle;
        self.pio_cycle_remainder = state.pio_cycle_remainder;
        self.transfer_result_status = state.transfer_result_status;
        self.clock = state.clock;
        self.presence = state.presence;
        if let (Some(engine), Some(rotational)) = (&mut self.rotational, state.rotational) {
            engine.restore_state(rotational);
        }
        Ok(())
    }

    /// Returns stable identities for all mounted floppy slots.
    pub fn media_manifest(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        for (drive_index, mounted) in self.drives.iter().enumerate() {
            let Some(mounted) = mounted else {
                continue;
            };
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new(format!("floppy-{drive_index}"))?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::Floppy, drive_index as u32),
                source_path: mounted.source_path().cloned(),
                media_type: mounted.image().format_name().to_owned(),
                identity: mounted.identity(),
                geometry: None,
                write_protected: mounted.image().write_protected,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    /// Resets the controller to its power-on register state.
    pub fn reset(&mut self) {
        self.command = 0;
        self.track_reg = 0;
        self.sector_reg = 1;
        self.data_reg = 0;
        self.status = 0;
        self.busy = false;
        self.pending = PendingTransfer::None;
        self.irq_pending = false;
        self.command_task_time = None;
        self.motor_off_time = None;
        self.drq = false;
        self.pio_read_buffer.clear();
        self.pio_read_index = 0;
        self.pio_write_accum.clear();
        self.pio_write_expected = 0;
        self.pio_next_byte_cycle = 0;
        self.pio_cycle_remainder = 0;
        self.transfer_result_status = 0;
        if let Some(engine) = &mut self.rotational {
            engine.reset();
        }
    }

    /// Inserts a mounted floppy into a drive at machine cycle `now`. The disk
    /// in the drive leaves first. The new disk is present at once at power-on
    /// or with a zero `delay_cycles`, and arrives after `delay_cycles`
    /// otherwise. Returns the presence changes.
    pub fn insert(
        &mut self,
        drive: usize,
        mounted: MountedFloppy,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        if drive >= DRIVE_COUNT {
            return PresenceEdges::default();
        }
        if let Some(previous) = self.drives[drive].take() {
            previous.eject();
        }
        self.drives[drive] = Some(mounted);
        let time = self.drive_time(now);
        let arrival = self.drive_time(now.saturating_add(delay_cycles));
        let edges = self.presence.insert(drive, time, arrival - time);
        self.apply_presence_edges(edges, FloppyPresence::is_power_on(now));
        self.follow_speed_selection(now);
        if drive == self.drive_select {
            self.continue_access(now);
        }
        edges
    }

    /// Inserts a floppy disk image with the requested backing at machine cycle
    /// `now`. Returns the presence changes, see [`Self::insert`].
    pub fn insert_backed(
        &mut self,
        drive: usize,
        image: crate::floppy::FloppyImage,
        backing: common::MediaBacking,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert(
            drive,
            crate::floppy::mounted_from_backing(image, backing),
            now,
            delay_cycles,
        )
    }

    /// Returns the floppy image mounted in `drive`, present or on its way.
    pub fn mounted_image(&self, drive: usize) -> Option<&crate::floppy::FloppyImage> {
        self.drives.get(drive)?.as_ref().map(MountedFloppy::image)
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, present
    /// or on its way.
    pub fn drive_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects a drive's floppy and flushes it. A disk on its way never
    /// arrives. Returns the presence changes.
    pub fn eject(&mut self, drive: usize) -> PresenceEdges {
        let (mounted, edges) = self.take(drive);
        if let Some(mounted) = mounted {
            mounted.eject();
        }
        edges
    }

    /// Takes the mounted floppy out of a drive without a flush. The drive
    /// becomes empty and a disk on its way never arrives. Returns the mount
    /// and the presence changes.
    pub fn take(&mut self, drive: usize) -> (Option<MountedFloppy>, PresenceEdges) {
        if drive >= DRIVE_COUNT {
            return (None, PresenceEdges::default());
        }
        let mounted = self.drives[drive].take();
        let edges = self.presence.eject(drive);
        self.apply_presence_edges(edges, false);
        self.hold_without_disk();
        (mounted, edges)
    }

    /// Makes the disks on their way present once machine cycle `now` reached
    /// their arrival cycle. Returns the presence changes.
    pub fn complete_arrivals(&mut self, now: u64) -> PresenceEdges {
        let edges = self.presence.complete_arrivals(self.drive_time(now));
        self.apply_presence_edges(edges, false);
        if !edges.is_empty() {
            self.follow_speed_selection(now);
        }
        if edges.arrived(self.drive_select) {
            self.continue_access(now);
        }
        edges
    }

    /// Returns the machine cycle at which the disks on their way arrive.
    pub fn arrival_cycle(&self) -> Option<u64> {
        self.presence
            .arrival_cycle()
            .map(|time| self.clock.cycle_at(time))
    }

    /// Updates the disk change latches for the presence changes of an
    /// operation. A removal and a runtime arrival latch a change. A disk
    /// present from power-on (`power_on`) latches none.
    fn apply_presence_edges(&mut self, edges: PresenceEdges, power_on: bool) {
        for (drive, disk_changed) in self.disk_changed.iter_mut().enumerate() {
            if edges.removed(drive) {
                *disk_changed = true;
            }
            if edges.arrived(drive) {
                *disk_changed = !power_on;
            }
        }
    }

    /// Returns the mounted disk of a drive when it is present. A disk on its
    /// way stays hidden.
    fn reachable(&self, drive: usize) -> Option<&MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.drives.get(drive)?.as_ref()
    }

    /// Returns the writable mounted disk of a drive when it is present.
    fn reachable_mut(&mut self, drive: usize) -> Option<&mut MountedFloppy> {
        if !self.presence.present(drive) {
            return None;
        }
        self.drives.get_mut(drive)?.as_mut()
    }

    /// Returns the drives that hold a mounted image (bit per drive).
    fn mounted_mask(&self) -> u8 {
        self.drives
            .iter()
            .enumerate()
            .filter(|(_, mounted)| mounted.is_some())
            .fold(0, |mask, (drive, _)| mask | 1 << drive)
    }

    /// Flushes every mounted floppy to its backing file. Returns the errors
    /// of the failed writes.
    pub fn flush_all(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine(self.drives.iter_mut().flatten().map(|drive| drive.flush()))
    }

    /// Whether any drive holds a floppy, present or on its way.
    pub fn has_floppy(&self) -> bool {
        self.drives.iter().any(Option::is_some)
    }

    /// Whether `drive` holds a present floppy.
    pub fn drive_has_media(&self, drive: usize) -> bool {
        self.reachable(drive).is_some()
    }

    /// Whether the present floppy in `drive` is write protected.
    pub fn drive_write_protected(&self, drive: usize) -> bool {
        self.reachable(drive)
            .is_some_and(|mounted| mounted.image().write_protected)
    }

    /// Number of track slots (cylinder * 2 + head) of the present floppy in
    /// `drive`.
    pub fn drive_track_slot_count(&self, drive: usize) -> usize {
        self.reachable(drive)
            .map_or(0, |mounted| mounted.image().track_slot_count())
    }

    /// Number of sectors on the physical track `cylinder`/`head` of the
    /// present floppy in `drive`.
    pub fn drive_sector_count(&self, drive: usize, cylinder: u8, head: u8) -> usize {
        self.reachable(drive).map_or(0, |mounted| {
            mounted
                .image()
                .sector_count(usize::from(cylinder) * 2 + usize::from(head))
        })
    }

    /// Reads the sector with the ID `cylinder`/`head`/`record` of `drive`
    /// directly from the medium. Returns the data and whether the sector
    /// carries a CRC error status.
    pub fn read_sector_direct(
        &self,
        drive: usize,
        cylinder: u8,
        head: u8,
        record: u8,
    ) -> Option<(Vec<u8>, bool)> {
        let mounted = self.reachable(drive)?;
        let track_index = usize::from(cylinder) * 2 + usize::from(head);
        let sector =
            mounted
                .image()
                .find_sector_id_near_track_index(track_index, cylinder, head, record)?;
        self.access.record();
        Some((sector.data.clone(), sector.status != 0))
    }

    /// Returns the size code of the sector with the ID `cylinder`/`head`/`record`
    /// of `drive`.
    pub fn sector_size_code_direct(
        &self,
        drive: usize,
        cylinder: u8,
        head: u8,
        record: u8,
    ) -> Option<u8> {
        let mounted = self.reachable(drive)?;
        let track_index = usize::from(cylinder) * 2 + usize::from(head);
        mounted
            .image()
            .find_sector_id_near_track_index(track_index, cylinder, head, record)
            .map(|sector| sector.size_code)
    }

    /// Writes the sector with the ID `cylinder`/`head`/`record` of `drive`
    /// directly to the medium. Returns whether the sector was found.
    pub fn write_sector_direct(
        &mut self,
        drive: usize,
        cylinder: u8,
        head: u8,
        record: u8,
        data: &[u8],
    ) -> bool {
        let Some(size_code) = self.sector_size_code_direct(drive, cylinder, head, record) else {
            return false;
        };
        let Some(mounted) = self.reachable_mut(drive) else {
            return false;
        };
        let track_index = usize::from(cylinder) * 2 + usize::from(head);
        let written =
            mounted.write_sector_data(track_index, cylinder, head, record, size_code, data, false);
        if written {
            self.access.record();
        }
        written
    }

    /// Positions the head of `drive` on `cylinder` and selects the drive and
    /// `head`, as a seek of the firmware leaves the controller. The track
    /// register follows the head. The media-change latch clears when the drive
    /// holds a present disk.
    pub fn position_head_direct(&mut self, drive: usize, cylinder: u8, head: u8) {
        if drive >= DRIVE_COUNT {
            return;
        }
        self.drive_select = drive;
        self.side = head & 1;
        match &mut self.rotational {
            Some(engine) => engine.place_head(drive, cylinder),
            None => self.track_pos[drive] = i32::from(cylinder),
        }
        self.track_reg = cylinder;
        if self.presence.present(drive) {
            self.disk_changed[drive] = false;
        }
    }

    /// The interrupt line level into PIC IRQ 6.
    pub fn irq_line(&self) -> bool {
        self.irq_pending
    }

    /// The cycle of the controller's next scheduled task, if any. Outside the
    /// MSX the lost-data deadline of a running transfer counts as a task.
    pub fn next_task_cycle(&self) -> Option<u64> {
        let lost_data_cycle = if PLATFORM == WD17XX_PLATFORM_MSX {
            None
        } else {
            self.lost_data_cycle()
        };
        let [command_task_cycle, motor_off_cycle] = [self.command_task_time, self.motor_off_time]
            .map(|time| time.map(|time| self.clock.cycle_at(time)));
        [
            command_task_cycle,
            motor_off_cycle,
            lost_data_cycle,
            self.step_cycle(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Returns whether the selected drive holds a present disk.
    fn disk_present(&self) -> bool {
        self.reachable(self.drive_select).is_some()
    }

    /// Returns whether the selected drive reports ready: it holds a present
    /// disk, and the spindle of a physical drive is powered or still turns. The
    /// ready line of an FM Towns drive also waits for the end of the signal
    /// hold.
    fn drive_ready(&self, now: u64) -> bool {
        self.disk_present()
            && (self.rotational.is_none()
                || (self.spindle_turns(now)
                    && (!Self::READY_AFTER_SIGNAL_HOLD || self.gives_signals(now))))
    }

    /// Physical track slot (cylinder*2 + head) for the selected drive.
    fn track_index(&self) -> usize {
        let track = match &self.rotational {
            Some(engine) => usize::from(engine.drive(self.drive_select).resting_cylinder()),
            None => self.track_pos[self.drive_select].max(0) as usize,
        };
        track * 2 + self.side as usize
    }

    /// Returns whether the selected drive reports its head on track 0.
    fn head_at_track_zero(&self, now: u64) -> bool {
        if self.rotational.is_some() {
            self.track_zero_sensor(now)
        } else {
            self.track_pos[self.drive_select] == 0
        }
    }

    fn index_hole(&self, now: u64) -> bool {
        if self.clock.clock_hz() == 0 {
            return false;
        }
        if self.rotational.is_some() {
            return self.index_sensor(now);
        }
        self.elapsed_ns(now) % self.revolution_ns() < INDEX_HOLE_NS
    }

    /// Cycle at which the next index hole after `now` opens, or `None` when the
    /// spindle stops ahead of it.
    fn next_index_pulse_cycle(&self, now: u64) -> Option<u64> {
        if self.clock.clock_hz() == 0 {
            return None;
        }
        if self.rotational.is_some() {
            return self.next_spindle_index_cycle(now);
        }
        let revolution = self.revolution_ns();
        let pulse_ns = (self.elapsed_ns(now) / revolution + 1) * revolution;
        let cycle = (pulse_ns * u128::from(self.clock.clock_hz())).div_ceil(1_000_000_000);
        u64::try_from(cycle).ok()
    }

    /// Returns whether the command register holds a force interrupt with the
    /// index condition. The condition stays armed until the next command.
    fn index_interrupt_armed(&self) -> bool {
        CommandType::decode(self.command) == CommandType::ForceInterrupt
            && self.command & CMD_INDEX_IRQ != 0
    }

    /// Returns whether the index sensor of the selected drive gives the pulse
    /// that is due: the drive holds a present disk, and its spindle turns. The
    /// pulses of a physical drive are due only while its spindle turns.
    fn index_pulse_arrives(&self) -> bool {
        self.disk_present() && (self.rotational.is_some() || self.motor_on)
    }

    /// Schedules the task of an idle controller at the next index pulse after
    /// `now` while the index condition is armed.
    fn schedule_index_interrupt(&mut self, now: u64) {
        let pulse_cycle = if self.index_interrupt_armed() {
            self.next_index_pulse_cycle(now)
        } else {
            None
        };
        self.command_task_time = pulse_cycle.map(|cycle| self.drive_time(cycle));
    }

    /// Adapts the armed index condition to a change of the spindle speed at
    /// cycle `now`. A pending immediate interrupt and a pulse that is already
    /// due keep their cycle.
    fn follow_index_pulses(&mut self, now: u64) {
        let task_due = self.command_task_due(now);
        if self.index_interrupt_armed() && self.command & CMD_FORCE_IRQ == 0 && !task_due {
            self.schedule_index_interrupt(now);
        }
    }

    /// Converts a CPU cycle to nanoseconds.
    fn elapsed_ns(&self, now: u64) -> u128 {
        u128::from(now) * 1_000_000_000 / u128::from(self.clock.clock_hz())
    }

    /// Number of ID fields on the track under the head.
    fn id_field_count(&self) -> usize {
        let track_index = self.track_index();
        self.reachable(self.drive_select)
            .map_or(0, |mounted| mounted.image().sector_count(track_index))
    }

    /// Angular position of an ID field as the time after the start of the index
    /// hole. `ordinal` counts the fields in the order from the index. The fields
    /// divide the revolution after the index hole evenly.
    fn id_field_position_ns(&self, ordinal: usize, count: usize) -> u128 {
        INDEX_HOLE_NS
            + (self.revolution_ns() - INDEX_HOLE_NS) * ordinal as u128 / count.max(1) as u128
    }

    /// Cycle at which the next ID field after `now` reaches the head, or `None`
    /// on a track without ID fields.
    fn next_id_field_cycle(&self, now: u64) -> Option<u64> {
        let count = self.id_field_count();
        if count == 0 || self.clock.clock_hz() == 0 {
            return None;
        }
        let revolution = self.revolution_ns();
        let now_ns = self.elapsed_ns(now);
        let position = now_ns % revolution;
        let next_position = (0..count)
            .map(|ordinal| self.id_field_position_ns(ordinal, count))
            .find(|&field_position| field_position > position)
            .unwrap_or(revolution + self.id_field_position_ns(0, count));
        let field_ns = now_ns - position + next_position;
        let cycle = (field_ns * u128::from(self.clock.clock_hz())).div_ceil(1_000_000_000);
        u64::try_from(cycle).ok()
    }

    /// Slot of the ID field that reached the head last.
    fn id_field_under_head(&self, now: u64) -> usize {
        let count = self.id_field_count();
        if count == 0 || self.clock.clock_hz() == 0 {
            return 0;
        }
        let position = self.elapsed_ns(now) % self.revolution_ns();
        let ordinal = (0..count)
            .rev()
            .find(|&ordinal| self.id_field_position_ns(ordinal, count) <= position)
            .unwrap_or(count - 1);
        let track_index = self.track_index();
        self.reachable(self.drive_select)
            .and_then(|mounted| mounted.image().slots_from_index(track_index).nth(ordinal))
            .unwrap_or(0)
    }

    /// Writes the command register, decoding and starting the command.
    pub fn write_command(&mut self, value: u8, now: u64) {
        self.send_command(value, now);
    }

    /// Reads the track register.
    pub fn read_track_register(&self) -> u8 {
        self.track_reg
    }

    /// Writes the track register at machine cycle `now`.
    pub fn write_track_register(&mut self, value: u8, now: u64) {
        let changed = self.track_reg != value;
        self.track_reg = value;
        if changed {
            self.continue_access(now);
        }
    }

    /// Reads the sector register.
    pub fn read_sector_register(&self) -> u8 {
        self.sector_reg
    }

    /// Writes the sector register at machine cycle `now`.
    pub fn write_sector_register(&mut self, value: u8, now: u64) {
        let changed = self.sector_reg != value;
        self.sector_reg = value;
        if changed {
            self.continue_access(now);
        }
    }

    /// Reads the data register latch. For the CPU-polled PIO transfer path use
    /// [`Wd17xxFdc::read_data_pio`] instead.
    pub fn read_data_register(&self) -> u8 {
        self.data_reg
    }

    /// Writes the data register latch. For the CPU-polled PIO transfer path use
    /// [`Wd17xxFdc::write_data_pio`] instead.
    pub fn write_data_register(&mut self, value: u8) {
        self.data_reg = value;
    }

    /// The current DRQ (data-request) line level for the PIO transfer path.
    pub fn drq(&self) -> bool {
        self.drq
    }

    /// Samples the DRQ line at `now`, re-asserting it when the current
    /// data-rate slot has arrived. This is the wired line the X1 turbo feeds
    /// into the Z80 DMA ready input.
    pub fn drq_line(&mut self, now: u64) -> bool {
        self.assert_due_drq(now);
        self.drq
    }

    /// Whether a read transfer still holds bytes for the host.
    fn pio_read_active(&self) -> bool {
        self.pio_read_index < self.pio_read_buffer.len()
    }

    /// Whether a write transfer still expects bytes from the host.
    fn pio_write_active(&self) -> bool {
        self.pio_write_accum.len() < self.pio_write_expected
    }

    /// The cycle of the next data-request slot while a transfer is staged.
    pub fn next_drq_cycle(&self) -> Option<u64> {
        if !self.pio_read_active() && !self.pio_write_active() {
            None
        } else if self.rotational.is_some() {
            self.data_request_cycle(0)
        } else {
            Some(self.pio_next_byte_cycle)
        }
    }

    /// The cycle at which the current byte is lost unless the host services its
    /// data request.
    fn lost_data_cycle(&self) -> Option<u64> {
        let slot = self.next_drq_cycle()?;
        let window_bytes = if self.pio_write_active() && self.pio_write_accum.is_empty() {
            match self.pending {
                PendingTransfer::WriteTrack => WRITE_TRACK_START_WINDOW_BYTES,
                _ => WRITE_SECTOR_START_WINDOW_BYTES,
            }
        } else {
            1
        };
        if self.rotational.is_some() {
            return self.data_request_cycle(window_bytes);
        }
        Some(slot.saturating_add(window_bytes * self.pio_byte_period_cycles()))
    }

    /// Cycle of the next PIO assertion or lost-data deadline on the MSX.
    pub fn next_pio_event_cycle(&self) -> Option<u64> {
        if PLATFORM != WD17XX_PLATFORM_MSX {
            return None;
        }
        if self.drq {
            self.lost_data_cycle()
        } else {
            self.next_drq_cycle()
        }
    }

    /// Advances an MSX PIO request or expires an unserviced request.
    pub fn run_pio_event(&mut self, now: u64) {
        self.advance_pio(now);
    }

    /// Number of CPU cycles between successive PIO data bytes, from the WD1793
    /// data rate: 250 kbit/s MFM (double density) transfers one byte per ~32 us,
    /// single density FM half that.
    fn pio_byte_period_cycles(&self) -> u64 {
        let bytes_per_second = if self.double_density { 31_250 } else { 15_625 };
        (u64::from(self.clock.clock_hz()) / bytes_per_second).max(1)
    }

    /// Advances the byte clock of the fixed delay timing without accumulating
    /// integer division drift.
    fn advance_pio_byte_cycle(&mut self) {
        if self.rotational.is_some() {
            return;
        }
        let bytes_per_second = if self.double_density { 31_250 } else { 15_625 };
        let numerator = u64::from(self.clock.clock_hz()).saturating_add(self.pio_cycle_remainder);
        let cycles = (numerator / bytes_per_second).max(1);
        self.pio_cycle_remainder = numerator % bytes_per_second;
        self.pio_next_byte_cycle = self.pio_next_byte_cycle.saturating_add(cycles);
    }

    /// Brings a PIO transfer up to `now`: unserviced bytes are lost and DRQ
    /// asserts for the byte of the current data-rate slot.
    fn advance_pio(&mut self, now: u64) {
        self.expire_unserviced_drq(now);
        self.assert_due_drq(now);
    }

    /// Asserts DRQ once the data-rate slot of the current byte has arrived. Until
    /// then DRQ stays clear and status polls observe the gap.
    fn assert_due_drq(&mut self, now: u64) {
        if self.next_drq_cycle().is_some_and(|slot| now >= slot) {
            self.drq = true;
        }
    }

    /// Drops every byte whose service window ended by `now` and flags LOST DATA.
    /// The disk keeps rotating: a read delivers the following bytes, a write
    /// records a zero byte, and the command ends with the last byte of the data
    /// field. A write whose first byte is missing ends at once and leaves the
    /// disk unchanged.
    fn expire_unserviced_drq(&mut self, now: u64) {
        while let Some(deadline) = self.lost_data_cycle() {
            if now < deadline {
                break;
            }
            if self.pio_read_active() {
                self.status |= STATUS_LOST_DATA;
                self.take_read_byte(deadline);
            } else if self.pio_write_accum.is_empty() {
                self.complete_error(STATUS_LOST_DATA, deadline);
            } else {
                self.status |= STATUS_LOST_DATA;
                self.accept_write_byte(0, deadline);
            }
        }
    }

    /// Transfers the current byte of a read into the data register and drops DRQ
    /// until the next slot. The last byte completes the sector.
    fn take_read_byte(&mut self, now: u64) -> u8 {
        let byte = self.pio_read_buffer[self.pio_read_index];
        self.pio_read_index += 1;
        self.data_reg = byte;
        self.drq = false;

        // Bytes arrive off the rotating disk at a fixed rate: the next DRQ is one
        // data-rate period after the previous byte's scheduled slot, not after the
        // host happened to read it.
        self.advance_pio_byte_cycle();

        if !self.pio_read_active() {
            let length = self.pio_read_buffer.len();
            self.pio_read_buffer.clear();
            self.pio_read_index = 0;
            self.on_read_dma_complete(now, length);
        }
        byte
    }

    /// Byte periods between the first and the second data request of a write. The
    /// first byte is requested ahead of the field that records it.
    fn write_lead_in_bytes(&self) -> u64 {
        if self.pending == PendingTransfer::WriteTrack {
            WRITE_TRACK_START_WINDOW_BYTES
        } else if self.double_density {
            WRITE_SECTOR_LEAD_IN_BYTES_DOUBLE_DENSITY
        } else {
            WRITE_SECTOR_LEAD_IN_BYTES_SINGLE_DENSITY
        }
    }

    /// Appends a byte to a write transfer and drops DRQ until the next slot. The
    /// last byte commits the buffered data.
    fn accept_write_byte(&mut self, value: u8, now: u64) {
        let slots = if self.pio_write_accum.is_empty() {
            self.write_lead_in_bytes()
        } else {
            1
        };
        self.pio_write_accum.push(value);
        self.drq = false;
        for _ in 0..slots {
            self.advance_pio_byte_cycle();
        }
        if !self.pio_write_active() {
            let data = core::mem::take(&mut self.pio_write_accum);
            self.pio_write_expected = 0;
            self.on_write_dma_complete(now, &data);
        }
    }

    /// Reads the data register over the PIO path. A byte of a running read
    /// transfer is delivered once DRQ has asserted for its data-rate slot.
    pub fn read_data_pio(&mut self, now: u64) -> u8 {
        self.advance_pio(now);
        if self.drq && self.pio_read_active() {
            self.take_read_byte(now)
        } else {
            self.data_reg
        }
    }

    /// Writes the data register over the PIO path. The byte is always latched
    /// into the data register (a Type I SEEK reads its target track from here).
    /// A write transfer accepts it once DRQ has asserted for its data-rate slot.
    pub fn write_data_pio(&mut self, value: u8, now: u64) {
        self.data_reg = value;
        self.advance_pio(now);
        if self.drq && self.pio_write_active() {
            self.accept_write_byte(value, now);
        }
    }

    /// Selects the head of the drives at machine cycle `now`.
    pub fn set_side(&mut self, side: u8, now: u64) {
        let side = side & 0x01;
        if self.side != side {
            self.side = side;
            self.continue_access(now);
        }
    }

    /// Returns the selected head.
    pub const fn side(&self) -> u8 {
        self.side
    }

    /// Switches the motor of the drives on or off at machine cycle `now`.
    pub fn set_motor(&mut self, on: bool, now: u64) {
        self.motor_on = on;
        self.motor_off_time = None;
        self.switch_spindles(on, now);
    }

    /// Switches a running motor off at a delay after machine cycle `now`. A
    /// second call while the delay runs starts the delay again. The next
    /// [`Self::set_motor`] cancels the delay.
    pub fn stop_motor_after(&mut self, delay_nanoseconds: u64, now: u64) {
        if self.motor_on {
            let delay = ns_to_cycles(delay_nanoseconds, self.clock.clock_hz());
            self.motor_off_time = Some(self.drive_time(now.saturating_add(delay)));
        }
    }

    /// Selects MFM (double density) or FM recording at machine cycle `now`.
    pub fn set_double_density(&mut self, double_density: bool, now: u64) {
        if self.double_density != double_density {
            self.double_density = double_density;
            self.continue_access(now);
        }
    }

    /// Selects the media density of all drives at machine cycle `now`. Physical
    /// drives turn at the speed of the density, and the controller takes its data
    /// rate.
    pub fn set_media_density(&mut self, media_density: MediaDensity, now: u64) {
        let previous_clock = std::mem::replace(&mut self.clock_density, media_density);
        self.select_drive_modes(
            self.drive_modes.map(|mode| DriveMode {
                media_density,
                ..mode
            }),
            now,
        );
        if previous_clock != media_density {
            self.continue_access(now);
        }
    }

    /// Selects the density whose clock the controller takes at machine cycle
    /// `now`. The clock gives the data rate and the step rate. The drives keep
    /// their speed.
    fn set_clock_density(&mut self, clock_density: MediaDensity, now: u64) {
        if self.clock_density != clock_density {
            self.clock_density = clock_density;
            self.continue_access(now);
        }
    }

    /// Selects the mode of each drive at machine cycle `now`. The controller
    /// keeps its clock.
    fn select_drive_modes(&mut self, drive_modes: [DriveMode; DRIVE_COUNT], now: u64) {
        let previous = std::mem::replace(&mut self.drive_modes, drive_modes);
        if previous != drive_modes {
            self.follow_speed_selection(now);
        }
        if previous[self.drive_select] != self.drive_mode() {
            self.continue_access(now);
        }
    }

    /// Returns the mode of the selected drive.
    const fn drive_mode(&self) -> DriveMode {
        self.drive_modes[self.drive_select]
    }

    /// Selects the access mode of all drives at machine cycle `now`. A 1.44 MB
    /// disk needs [`AccessMode::HighCapacity`]. Physical drives turn at the speed
    /// of the mode.
    pub fn set_access_mode(&mut self, access_mode: AccessMode, now: u64) {
        self.select_drive_modes(
            self.drive_modes.map(|mode| DriveMode {
                access_mode,
                ..mode
            }),
            now,
        );
    }

    /// Enables or disables the completion interrupt.
    pub fn set_irq_enable(&mut self, enable: bool) {
        self.irq_enable = enable;
    }

    /// Selects the active drive at machine cycle `now`.
    pub fn select_drive(&mut self, drive: usize, now: u64) {
        if drive < DRIVE_COUNT && self.drive_select != drive {
            self.switch_selected_drive(drive, now);
            self.continue_access(now);
        }
    }

    /// Returns the number of the selected drive.
    pub const fn drive_number(&self) -> usize {
        self.drive_select
    }

    /// Reads the status register.
    pub fn read_status(&mut self, now: u64) -> u8 {
        self.advance_pio(now);
        let mut value = self.status;

        if self.drive_ready(now) {
            value &= !STATUS_NOT_READY;
        } else {
            value |= STATUS_NOT_READY;
        }

        if self.command_type.is_type1() || self.command_type == CommandType::ForceInterrupt {
            if self.head_at_track_zero(now) && self.command_type.is_type1() {
                value |= STATUS_TRACK00;
            } else if self.command_type.is_type1() {
                value &= !STATUS_TRACK00;
            }
            if self.disk_present() && self.index_hole(now) {
                value |= STATUS_INDEX;
            } else {
                value &= !STATUS_INDEX;
            }
        } else if self.drq {
            // Type II/III commands mirror DRQ into status bit 1 for PIO polling.
            value |= STATUS_DRQ;
        } else {
            value &= !STATUS_DRQ;
        }

        // Reading the status register clears the pending interrupt.
        self.irq_pending = false;
        value
    }

    /// Returns the media-change latch of the selected drive and clears it, as
    /// a guest read of a read-to-clear change port does.
    pub fn take_disk_changed(&mut self) -> bool {
        core::mem::take(&mut self.disk_changed[self.drive_select])
    }

    /// Reads the ready bit and the media-change bit of the composite drive-status
    /// register at machine cycle `now`.
    pub fn read_drive_status(&self, now: u64) -> u8 {
        let mut value = 0;
        if self.disk_changed[self.drive_select] {
            value |= DRIVE_STATUS_DISK_CHANGED;
        }
        if self.motor_on && self.drive_ready(now) {
            value |= DRIVE_STATUS_READY;
        }
        value
    }

    /// Writes the composite drive-control register (IRQ mask, density, side, motor
    /// and controller clock) at machine cycle `now`, applying the host's IRQ-mask
    /// and side-select polarities.
    pub fn write_drive_control(&mut self, value: u8, now: u64) {
        self.set_irq_enable(value & CONTROL_IRQ_ENABLE != 0);
        let clock_density = if value & CONTROL_CLOCK_1_MHZ != 0 {
            MediaDensity::Double
        } else {
            MediaDensity::High
        };
        self.set_clock_density(clock_density, now);
        self.set_double_density(value & CONTROL_DOUBLE_DENSITY != 0, now);
        self.set_side(u8::from(value & CONTROL_SIDE_ONE != 0), now);
        self.set_motor(value & CONTROL_MOTOR != 0, now);
    }

    /// Writes the drive-select register at machine cycle `now`: the drive bits and
    /// the MODEB and HISPD bits that select the spindle speed. A drive latches the
    /// mode bits when its own drive bit changes from zero to one. The other drives
    /// keep their modes.
    pub fn write_drive_select(&mut self, value: u8, now: u64) {
        let select = value & SELECT_DRIVE_MASK;
        let rising = select & !self.select_bits;
        if rising != 0 {
            let media_density = if value & SELECT_HISPD != 0 {
                MediaDensity::High
            } else {
                MediaDensity::Double
            };
            let access_mode = if value & SELECT_MODEB != 0 {
                AccessMode::HighCapacity
            } else {
                AccessMode::Standard
            };
            let mut drive_modes = self.drive_modes;
            for (drive, mode) in drive_modes.iter_mut().enumerate() {
                if rising & (1 << drive) != 0 {
                    *mode = DriveMode {
                        media_density,
                        access_mode,
                    };
                }
            }
            self.select_drive_modes(drive_modes, now);
        }
        self.select_bits = select;
        if select != 0 {
            self.select_drive(select.trailing_zeros() as usize, now);
        }
    }

    /// Starts `command`. The write clears the pending interrupt. Outside the
    /// MSX it also clears the media-change latch of a selected drive with a
    /// present disk.
    fn send_command(&mut self, command: u8, now: u64) {
        self.irq_pending = false;
        if PLATFORM != WD17XX_PLATFORM_MSX && self.presence.present(self.drive_select) {
            self.disk_changed[self.drive_select] = false;
        }
        self.command = command;
        self.command_type = CommandType::decode(command);
        self.clear_pio();
        if let Some(engine) = &mut self.rotational {
            engine.cancel_command();
        }

        if command == CMD_UNKNOWN_FE {
            // Undocumented; the SYSROM issues it at startup. Behave like a
            // no-op force-interrupt.
            self.command_type = CommandType::ForceInterrupt;
            self.clear_busy(now);
            self.status &= !STATUS_BUSY;
            self.command_task_time = None;
            self.pending = PendingTransfer::None;
            return;
        }

        if self.command_type == CommandType::ForceInterrupt {
            // Abort any running command immediately. An idle controller switches
            // to the Type I status, which holds no result bits of a transfer.
            if !self.busy {
                self.status = 0;
            }
            self.clear_busy(now);
            self.status &= !STATUS_BUSY;
            self.pending = PendingTransfer::None;
            if command & CMD_FORCE_IRQ != 0 && PLATFORM != WD17XX_PLATFORM_MSX {
                self.schedule_command_task(now.saturating_add(self.force_irq_delay_cycles()));
                return;
            }
            if command & CMD_FORCE_IRQ != 0 {
                self.raise_immediate_interrupt();
            }
            self.schedule_index_interrupt(now);
            return;
        }

        // Begin the command: mark busy, clear the transient error/result bits, and
        // schedule the completion task.
        self.busy = true;
        self.status = STATUS_BUSY;
        self.pending = PendingTransfer::None;
        self.transfer_result_status = 0;
        if self.rotational.is_some() {
            self.command_task_time = None;
            self.start_command(now);
            return;
        }
        let delay = if self.command_type.is_type1() {
            self.seek_delay_cycles()
        } else {
            self.sector_delay_cycles()
        };
        let id_field_cycle = if self.command_type == CommandType::ReadAddress {
            self.next_id_field_cycle(now)
        } else {
            None
        };
        self.schedule_command_task(id_field_cycle.unwrap_or_else(|| now.saturating_add(delay)));
    }

    /// Runs the scheduled command task. For transfer commands the returned
    /// [`Wd17xxOutcome`] tells the bus which DMA transfer to perform; the bus then
    /// calls [`Wd17xxFdc::on_read_dma_complete`] or
    /// [`Wd17xxFdc::on_write_dma_complete`].
    pub fn run_task(&mut self, now: u64) -> Wd17xxOutcome {
        let time = self.drive_time(now);
        if self.motor_off_time.is_some_and(|due| due <= time) {
            self.motor_off_time = None;
            self.motor_on = false;
            self.switch_spindles(false, now);
            if !self.command_task_due(now) {
                return Wd17xxOutcome::default();
            }
        }
        if self.rotational.is_some() && self.command_task_time.is_none() {
            if self.step_cycle().is_some_and(|cycle| cycle <= now) {
                return self.run_step(now);
            }
            self.expire_unserviced_drq(now);
            return Wd17xxOutcome::default();
        }
        if self.command_task_time.is_none() {
            self.expire_unserviced_drq(now);
            return Wd17xxOutcome::default();
        }
        self.command_task_time = None;

        if !self.command_type.is_type1()
            && self.command_type != CommandType::ForceInterrupt
            && !self.drive_ready(now)
        {
            self.complete_error(STATUS_NOT_READY, now);
            return Wd17xxOutcome::default();
        }
        if PLATFORM == WD17XX_PLATFORM_MSX
            && !self.command_type.is_type1()
            && self.command_type != CommandType::ForceInterrupt
            && !self.motor_on
        {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        }
        if PLATFORM == WD17XX_PLATFORM_MSX
            && matches!(
                self.command_type,
                CommandType::ReadSector
                    | CommandType::WriteSector
                    | CommandType::ReadAddress
                    | CommandType::ReadTrack
                    | CommandType::WriteTrack
            )
            && !self.density_matches()
        {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        }
        if PLATFORM == WD17XX_PLATFORM_FM_TOWNS
            && matches!(
                self.command_type,
                CommandType::ReadSector | CommandType::WriteSector | CommandType::ReadAddress
            )
            && !self.media_density_matches()
        {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        }

        match self.command_type {
            CommandType::Restore => {
                if self.steps_each_cylinder() && self.track_pos[self.drive_select] > 0 {
                    self.apply_step(-1);
                    self.track_reg = self.track_pos[self.drive_select] as u8;
                    if self.track_pos[self.drive_select] > 0 {
                        self.schedule_next_type1_step(now);
                    } else {
                        self.finish_type1(now);
                    }
                } else {
                    self.track_pos[self.drive_select] = 0;
                    self.track_reg = 0;
                    self.finish_type1(now);
                }
                Wd17xxOutcome::default()
            }
            CommandType::Seek => {
                let target = i32::from(self.data_reg);
                if self.steps_each_cylinder() {
                    let target = target.clamp(0, MAX_TRACK);
                    if self.track_pos[self.drive_select] != target {
                        self.step_towards(target);
                        self.track_reg = self.track_pos[self.drive_select] as u8;
                    }
                    if self.track_pos[self.drive_select] != target {
                        self.schedule_next_type1_step(now);
                    } else {
                        self.finish_type1(now);
                    }
                } else {
                    self.step_towards(target);
                    self.track_reg = self.data_reg;
                    self.finish_type1(now);
                }
                Wd17xxOutcome::default()
            }
            CommandType::Step => {
                self.apply_step(self.last_step_dir);
                self.finish_type1(now);
                Wd17xxOutcome::default()
            }
            CommandType::StepIn => {
                self.apply_step(1);
                self.last_step_dir = 1;
                self.finish_type1(now);
                Wd17xxOutcome::default()
            }
            CommandType::StepOut => {
                self.apply_step(-1);
                self.last_step_dir = -1;
                self.finish_type1(now);
                Wd17xxOutcome::default()
            }
            CommandType::ReadSector => self.start_read_sector(now),
            CommandType::WriteSector => self.start_write_sector(now),
            CommandType::ReadAddress => self.start_read_address(now),
            CommandType::ReadTrack => self.start_read_track(now),
            CommandType::WriteTrack => self.start_write_track(now),
            CommandType::ForceInterrupt => {
                self.clear_busy(now);
                self.status &= !STATUS_BUSY;
                if self.command & CMD_FORCE_IRQ != 0 {
                    self.raise_immediate_interrupt();
                } else if self.index_pulse_arrives() {
                    self.raise_irq();
                }
                self.schedule_index_interrupt(now);
                Wd17xxOutcome::default()
            }
        }
    }

    fn step_towards(&mut self, target: i32) {
        let current = self.track_pos[self.drive_select];
        self.last_step_dir = if target >= current { 1 } else { -1 };
        if self.steps_each_cylinder() {
            self.track_pos[self.drive_select] = (current + self.last_step_dir).clamp(0, MAX_TRACK);
        } else {
            self.track_pos[self.drive_select] = target.clamp(0, MAX_TRACK);
        }
    }

    /// Schedules another head step of a Type I command at the selected rate.
    fn schedule_next_type1_step(&mut self, now: u64) {
        self.schedule_command_task(now.saturating_add(self.seek_delay_cycles()));
    }

    /// Starts the access to the next record of a multi-sector transfer.
    fn schedule_next_record(&mut self, now: u64) {
        if self.rotational.is_some() {
            self.begin_access(now);
        } else {
            self.schedule_command_task(now.saturating_add(self.sector_delay_cycles()));
        }
    }

    fn apply_step(&mut self, direction: i32) {
        let current = self.track_pos[self.drive_select];
        self.track_pos[self.drive_select] = (current + direction).clamp(0, MAX_TRACK);
        // Type II/III step commands update the track register only when the
        // update-track flag (bit 4) is set.
        if self.command & CMD_MULTI_SECTOR != 0 {
            self.track_reg = self.track_pos[self.drive_select].max(0) as u8;
        }
    }

    fn finish_type1(&mut self, now: u64) {
        self.end_command(0, now);
    }

    /// Ends the running command with the given status.
    fn end_command(&mut self, status: u8, now: u64) {
        self.clear_busy(now);
        self.pending = PendingTransfer::None;
        self.status = status;
        self.raise_irq();
    }

    /// Turns the controller idle at cycle `now`.
    fn clear_busy(&mut self, now: u64) {
        self.busy = false;
        self.note_idle(now);
    }

    /// Raises the immediate interrupt of a force interrupt. The condition bit
    /// clears with it and leaves the index condition.
    fn raise_immediate_interrupt(&mut self) {
        self.command &= !CMD_FORCE_IRQ;
        self.raise_irq();
    }

    fn raise_irq(&mut self) {
        if self.irq_enable {
            self.irq_pending = true;
        }
    }

    /// Begins a device-to-host read transfer of `bytes`, either as a DMA block
    /// request or by staging the bytes for the CPU-polled PIO path. The PIO path
    /// holds DRQ clear until the first data-rate slot so the host sees the initial
    /// data latency.
    fn begin_read_transfer(
        &mut self,
        bytes: Vec<u8>,
        pending: PendingTransfer,
        now: u64,
    ) -> Wd17xxOutcome {
        self.pending = pending;
        if Self::TRANSFERS_BLOCKS {
            Wd17xxOutcome {
                dma_read: Some(bytes),
                dma_write_len: None,
            }
        } else {
            self.pio_read_buffer = bytes;
            self.pio_read_index = 0;
            self.drq = false;
            self.pio_cycle_remainder = 0;
            self.pio_next_byte_cycle = now;
            self.advance_pio_byte_cycle();
            Wd17xxOutcome::default()
        }
    }

    /// Begins a host-to-device write transfer of `length` bytes, either as a DMA
    /// block request or by opening the CPU-polled PIO accumulator. The PIO path
    /// holds DRQ clear until the first data-rate slot.
    fn begin_write_transfer(
        &mut self,
        length: usize,
        pending: PendingTransfer,
        now: u64,
    ) -> Wd17xxOutcome {
        self.pending = pending;
        if Self::TRANSFERS_BLOCKS {
            Wd17xxOutcome {
                dma_read: None,
                dma_write_len: Some(length),
            }
        } else {
            self.pio_write_accum = Vec::with_capacity(length);
            self.pio_write_expected = length;
            self.drq = false;
            self.pio_cycle_remainder = 0;
            self.pio_next_byte_cycle = now;
            self.advance_pio_byte_cycle();
            Wd17xxOutcome::default()
        }
    }

    /// Returns whether the ID field of a sector matches the track register,
    /// the sector register and, with the side compare flag of the command, the
    /// side number. The size code is never compared. A sector without data
    /// never matches.
    fn id_matches(&self, sector: &D88Sector) -> bool {
        let side = u8::from(self.command & CMD_SIDE_NUMBER != 0);
        !sector.data.is_empty()
            && sector.cylinder == self.track_reg
            && sector.record == self.sector_reg
            && (self.command & CMD_SIDE_COMPARE == 0 || sector.head & 1 == side)
    }

    /// Finds the sector of a read or write sector command and returns its track
    /// index and its slot. A sector with a readable ID address mark wins over a
    /// sector without one. A dump can store a logical track at another track
    /// index. The search then continues on the nearby tracks and also requires
    /// the selected side as the head number.
    fn find_command_sector(&self) -> Option<(usize, usize)> {
        let image = self.reachable(self.drive_select)?.image();
        let track_index = self.track_index();
        let matching_slot = |accepts: fn(&D88Sector) -> bool| {
            (0..image.sector_count(track_index)).find(|&slot| {
                image
                    .sector_at_index(track_index, slot)
                    .is_some_and(|sector| self.id_matches(sector) && accepts(sector))
            })
        };
        matching_slot(|sector| sector.defect() != SectorDefect::NoIdAddressMark)
            .or_else(|| matching_slot(|_| true))
            .map(|slot| (track_index, slot))
            .or_else(|| {
                image.find_slot_near_track_index(track_index, |sector| {
                    self.id_matches(sector) && sector.head == self.side
                })
            })
    }

    /// Returns the track index and the slot of the sector that a read or write
    /// sector command transfers.
    fn transferred_sector(&self) -> Option<(usize, usize)> {
        match &self.rotational {
            Some(engine) => Some(engine.found_sector()),
            None => self.find_command_sector(),
        }
    }

    /// Returns the status bits of a write to a protected disk, or `None` when
    /// the selected drive writes.
    fn write_protect_error(&self) -> Option<u8> {
        let mounted = self.reachable(self.drive_select)?;
        mounted
            .image()
            .write_protected
            .then_some(match &self.rotational {
                Some(_) => STATUS_WRITE_PROTECT,
                None => STATUS_WRITE_PROTECT | STATUS_WRITE_FAULT,
            })
    }

    /// Returns whether the selected track uses the configured recording density.
    fn density_matches(&self) -> bool {
        self.reachable(self.drive_select)
            .and_then(|mounted| mounted.image().sector_at_index(self.track_index(), 0))
            .is_some_and(|sector| {
                let medium_is_double_density = sector.mfm_flag & 0x40 == 0;
                medium_is_double_density == self.double_density
            })
    }

    /// Returns whether the disk in the selected drive has the selected media
    /// density.
    fn media_density_matches(&self) -> bool {
        self.reachable(self.drive_select).is_some_and(|mounted| {
            recorded_density(mounted.image()) == self.drive_mode().media_density
        })
    }

    fn start_read_sector(&mut self, now: u64) -> Wd17xxOutcome {
        // A track that mixes sector sizes delivers the byte count of each record.
        let sector = self.transferred_sector().and_then(|(track_index, slot)| {
            self.reachable(self.drive_select)?
                .image()
                .sector_at_index(track_index, slot)
                .map(|sector| (sector.data.clone(), sector.status))
        });
        match sector {
            Some((bytes, sector_status)) => {
                let length = bytes.len();
                self.transfer_result_status = u8::from(sector_status != 0) * STATUS_CRC_ERROR;
                self.access.record();
                self.begin_read_transfer(bytes, PendingTransfer::ReadSector { length }, now)
            }
            None => {
                self.complete_error(STATUS_RECORD_NOT_FOUND, now);
                Wd17xxOutcome::default()
            }
        }
    }

    fn start_write_sector(&mut self, now: u64) -> Wd17xxOutcome {
        if let Some(error) = self.write_protect_error() {
            self.complete_error(error, now);
            return Wd17xxOutcome::default();
        }
        // The size code of the target record sets the byte count.
        let target_size_code = self.transferred_sector().and_then(|(track_index, slot)| {
            self.reachable(self.drive_select)?
                .image()
                .sector_at_index(track_index, slot)
                .map(|sector| sector.size_code)
        });
        let Some(size_code) = target_size_code else {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        };
        let length = 128usize << (size_code as usize).min(7);
        self.begin_write_transfer(length, PendingTransfer::WriteSector, now)
    }

    /// Transfers the ID field under the head.
    fn start_read_address(&mut self, now: u64) -> Wd17xxOutcome {
        let (track_index, slot) = match &self.rotational {
            Some(engine) => engine.found_sector(),
            None => (self.track_index(), self.id_field_under_head(now)),
        };
        let id = self.reachable(self.drive_select).and_then(|mounted| {
            mounted
                .image()
                .sector_at_index(track_index, slot)
                .map(|sector| {
                    (
                        sector.cylinder,
                        sector.head,
                        sector.record,
                        sector.size_code,
                    )
                })
        });
        match id {
            Some((c, h, r, n)) => {
                // The Read Address command copies the track number into the
                // sector register.
                self.sector_reg = c;
                self.begin_read_transfer(vec![c, h, r, n, 0, 0], PendingTransfer::ReadAddress, now)
            }
            None => {
                self.complete_error(STATUS_RECORD_NOT_FOUND, now);
                Wd17xxOutcome::default()
            }
        }
    }

    /// Transfers the data of every sector on the track, from the index on.
    fn start_read_track(&mut self, now: u64) -> Wd17xxOutcome {
        let track_index = self.track_index();
        let bytes = self.reachable(self.drive_select).map(|mounted| {
            let image = mounted.image();
            let mut track = Vec::new();
            for slot in image.slots_from_index(track_index) {
                if let Some(sector) = image.sector_at_index(track_index, slot) {
                    track.extend_from_slice(&sector.data);
                }
            }
            track
        });
        match bytes {
            Some(track) if !track.is_empty() => {
                self.access.record();
                self.begin_read_transfer(track, PendingTransfer::ReadTrack, now)
            }
            _ => {
                self.complete_error(STATUS_LOST_DATA, now);
                Wd17xxOutcome::default()
            }
        }
    }

    fn start_write_track(&mut self, now: u64) -> Wd17xxOutcome {
        if !self.disk_present() {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        }
        if let Some(error) = self.write_protect_error() {
            self.complete_error(error, now);
            return Wd17xxOutcome::default();
        }
        // The whole raw track buffer is pulled in; the layout is parsed once the
        // bytes arrive in `on_write_dma_complete`.
        let length = self.write_track_buffer_len();
        self.begin_write_transfer(length, PendingTransfer::WriteTrack, now)
    }

    /// Raw byte count for a Write Track buffer: the bytes of one revolution of a
    /// physical drive, or a size for the selected 3-mode media.
    fn write_track_buffer_len(&self) -> usize {
        if let Some(length) = self.field_length() {
            return length;
        }
        // 2HD 1.44 MB streams the largest track; smaller media transfers fewer
        // bytes but the DMA count bounds the actual transfer.
        let mode = self.drive_mode();
        match (mode.media_density, mode.access_mode) {
            (MediaDensity::High, AccessMode::HighCapacity) => 12_934,
            (MediaDensity::High, AccessMode::Standard) => 10_416,
            (MediaDensity::Double, _) => 6_198,
        }
    }

    /// Completes a command with status error bits.
    fn complete_error(&mut self, error_bits: u8, now: u64) {
        self.clear_pio();
        self.end_command(error_bits, now);
    }

    /// Clears staged PIO data and the DRQ line.
    fn clear_pio(&mut self) {
        self.drq = false;
        self.pio_read_buffer.clear();
        self.pio_read_index = 0;
        self.pio_write_accum.clear();
        self.pio_write_expected = 0;
    }

    /// Called by the bus after a device-to-memory DMA transfer. `bytes_transferred`
    /// is the number of bytes the DMA channel actually accepted.
    pub fn on_read_dma_complete(&mut self, now: u64, bytes_transferred: usize) {
        match self.pending {
            PendingTransfer::ReadSector { length } if bytes_transferred < length => {
                // The DMA count was exhausted mid-sector.
                self.end_command(STATUS_LOST_DATA, now);
            }
            PendingTransfer::ReadSector { .. }
            | PendingTransfer::ReadAddress
            | PendingTransfer::ReadTrack => self.end_record(now),
            PendingTransfer::None | PendingTransfer::WriteSector | PendingTransfer::WriteTrack => {}
        }
    }

    /// Called by the bus after a memory-to-device DMA transfer, delivering the
    /// bytes read from memory.
    pub fn on_write_dma_complete(&mut self, now: u64, data: &[u8]) {
        match self.pending {
            PendingTransfer::WriteSector => {
                let target = self.transferred_sector();
                let deleted_mark = self.command & CMD_DELETED_DATA_MARK != 0;
                if self.presence.present(self.drive_select) {
                    self.access.record();
                }
                if let Some((track_index, slot)) = target
                    && let Some(mounted) = self.reachable_mut(self.drive_select)
                {
                    mounted.write_sector_at(track_index, slot, data, deleted_mark);
                }
                self.end_record(now);
            }
            PendingTransfer::WriteTrack => {
                self.write_track(data);
                self.end_record(now);
            }
            PendingTransfer::None
            | PendingTransfer::ReadSector { .. }
            | PendingTransfer::ReadAddress
            | PendingTransfer::ReadTrack => {}
        }
    }

    /// Ends the record after its last byte was transferred. The record on a
    /// physical drive ends once its CRC passed the head.
    fn end_record(&mut self, now: u64) {
        if self.rotational.is_some() {
            self.await_record_end();
        } else {
            self.complete_record(now);
        }
    }

    /// Continues a multi-sector transfer with the next record or ends the
    /// command.
    fn complete_record(&mut self, now: u64) {
        let sector_transfer = matches!(
            self.pending,
            PendingTransfer::ReadSector { .. } | PendingTransfer::WriteSector
        );
        if sector_transfer
            && self.transfer_result_status == 0
            && self.command & CMD_MULTI_SECTOR != 0
            && self.advance_multi_sector()
        {
            self.pending = PendingTransfer::None;
            self.schedule_next_record(now);
            return;
        }
        self.finish_transfer(self.transfer_result_status, now);
    }

    /// Advances to the next record for a multi-sector transfer. Returns true when
    /// the track holds a record with a higher number. A physical drive always
    /// searches the next record.
    fn advance_multi_sector(&mut self) -> bool {
        if let Some(engine) = &mut self.rotational {
            engine.follow_record();
            self.sector_reg = self.sector_reg.wrapping_add(1);
            return true;
        }
        let track_index = self.track_index();
        let higher_record = self.reachable(self.drive_select).is_some_and(|mounted| {
            let image = mounted.image();
            (0..image.sector_count(track_index))
                .filter_map(|slot| image.sector_at_index(track_index, slot))
                .any(|sector| sector.record > self.sector_reg)
        });
        if higher_record {
            self.sector_reg = self.sector_reg.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Ends a transfer command. LOST DATA of a dropped byte stays set.
    fn finish_transfer(&mut self, extra_status: u8, now: u64) {
        self.drq = false;
        self.end_command(extra_status | (self.status & STATUS_LOST_DATA), now);
    }

    /// Reformats the physical track from a Write Track byte stream and stores
    /// the data field written after each ID.
    fn write_track(&mut self, data: &[u8]) {
        if self.presence.present(self.drive_select) {
            self.access.record();
        }
        let sectors = parse_write_track(data, self.double_density);
        if sectors.is_empty() {
            return;
        }
        let chrn: Vec<(u8, u8, u8, u8)> = sectors.iter().map(|sector| sector.chrn).collect();
        let data_fields: Vec<FormatDataField<'_>> = sectors
            .iter()
            .enumerate()
            .filter_map(|(slot, sector)| {
                sector.data.as_deref().map(|field| FormatDataField {
                    slot,
                    data: field,
                    deleted_mark: sector.deleted,
                })
            })
            .collect();
        let data_n = chrn[0].3;
        let double_density = self.double_density;
        let track_index = self.track_index();
        if let Some(mounted) = self.reachable_mut(self.drive_select) {
            mounted.format_track(
                track_index,
                &chrn,
                data_n,
                0xE5,
                double_density,
                &data_fields,
            );
        }
    }
}

/// One sector laid out by a Write Track byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteTrackSector {
    /// Cylinder, head, record and size code of the ID field.
    chrn: (u8, u8, u8, u8),
    /// The data field written after the ID, if the stream holds one.
    data: Option<Vec<u8>>,
    /// Whether the data field carries a deleted data address mark.
    deleted: bool,
}

/// Parses a Write Track byte stream into its sectors. An address mark counts
/// only outside a data field, and in MFM only after a 0xF5 sync byte. A data
/// field ends at the 0xF7 CRC byte or after `128 << N` bytes of the N in the
/// ID before it.
fn parse_write_track(data: &[u8], double_density: bool) -> Vec<WriteTrackSector> {
    let mut sectors: Vec<WriteTrackSector> = Vec::new();
    let mut awaiting_data = false;
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        let marked = !double_density || (index > 0 && data[index - 1] == WRITE_TRACK_SYNC);
        if marked && byte == WRITE_TRACK_ID_MARK && index + 4 < data.len() {
            sectors.push(WriteTrackSector {
                chrn: (
                    data[index + 1],
                    data[index + 2],
                    data[index + 3],
                    data[index + 4],
                ),
                data: None,
                deleted: false,
            });
            awaiting_data = true;
            index += 5;
        } else if marked
            && awaiting_data
            && (WRITE_TRACK_DELETED_DATA_MARK..=WRITE_TRACK_DATA_MARK).contains(&byte)
            && let Some(sector) = sectors.last_mut()
        {
            awaiting_data = false;
            let size = 128usize << usize::from(sector.chrn.3.min(7));
            let start = index + 1;
            let limit = (start + size).min(data.len());
            let end = data[start..limit]
                .iter()
                .position(|&value| value == WRITE_TRACK_CRC)
                .map_or(limit, |offset| start + offset);
            sector.data = Some(data[start..end].to_vec());
            sector.deleted = byte & 0xFE == WRITE_TRACK_DELETED_DATA_MARK;
            index = end;
        } else {
            index += 1;
        }
    }
    sectors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::floppy::{
        FloppyImage,
        d88::{D88Disk, D88MediaType, D88Sector},
        test_support::build_mode_track,
    };

    /// Controller clock used by the PIO timing tests.
    const CPU_CLOCK_HZ: u32 = 4_000_000;

    /// Fixed delay timing with one delay for a whole seek.
    const TIMING: Wd17xxTiming = Wd17xxTiming::FixedDelay(FixedDelayTiming {
        seek: FixedSeek::WholeSeek(6_000_000),
        sector_delay_nanoseconds: 15_000_000,
        revolution_nanoseconds: 200_000_000,
    });

    /// Fixed delay timing with a delay for each step.
    const STEPPED_TIMING: Wd17xxTiming = Wd17xxTiming::FixedDelay(FixedDelayTiming {
        seek: FixedSeek::EachStep([6_000_000, 12_000_000, 20_000_000, 30_000_000]),
        sector_delay_nanoseconds: 15_000_000,
        revolution_nanoseconds: 200_000_000,
    });

    /// Machine cycle of the power-on.
    const POWER_ON_CYCLE: u64 = 0;

    /// Machine cycle of the runtime disk swaps.
    const SWAP_CYCLE: u64 = 1_000;

    /// Insert delay of the presence tests in machine cycles.
    const DELAY_CYCLES: u64 = 500;

    /// Machine cycle at which a disk swapped at [`SWAP_CYCLE`] arrives.
    const ARRIVAL_CYCLE: u64 = SWAP_CYCLE + DELAY_CYCLES;

    /// WD17xx command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// WD17xx command byte of FORCE INTERRUPT without an interrupt condition.
    const COMMAND_FORCE_INTERRUPT: u8 = 0xD0;

    /// WD17xx command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// WD17xx command byte of RESTORE.
    const COMMAND_RESTORE: u8 = 0x00;

    fn x1_read_fdc() -> Wd17xxFdc<WD17XX_PLATFORM_X1> {
        let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
        // Put the controller in the state a Read Sector command leaves it in so
        // the status register mirrors DRQ for the PIO poll loop.
        fdc.command_type = CommandType::ReadSector;
        fdc
    }

    #[test]
    fn pio_byte_period_matches_the_double_density_data_rate() {
        let fdc = x1_read_fdc();
        // 250 kbit/s MFM = one byte per 32 us = 128 CPU cycles at 4 MHz.
        assert_eq!(fdc.pio_byte_period_cycles(), 128);
    }

    #[test]
    fn pio_read_paces_drq_on_a_fixed_disk_rate_schedule() {
        let mut fdc = x1_read_fdc();
        let period = fdc.pio_byte_period_cycles();
        let start = 1_000;

        // Stage a two-byte PIO read the way a Read Sector command does.
        let outcome = fdc.begin_read_transfer(
            vec![0xAB, 0xCD],
            PendingTransfer::ReadSector { length: 2 },
            start,
        );
        assert!(outcome.dma_read.is_none());

        // DRQ stays clear until the first data-rate slot: the poll loop must see
        // the initial latency instead of the whole sector at once.
        assert_eq!(fdc.read_status(start) & STATUS_DRQ, 0);
        assert_eq!(fdc.read_status(start + period - 1) & STATUS_DRQ, 0);
        assert_ne!(fdc.read_status(start + period) & STATUS_DRQ, 0);

        // Read the first byte late. The next slot must advance from the previous
        // slot, not from this read time, so host latency does not stretch the rate.
        let late = start + period + 50;
        assert_eq!(fdc.read_data_pio(late), 0xAB);
        assert_eq!(fdc.read_status(late) & STATUS_DRQ, 0);

        // Second byte's slot is start + 2*period regardless of the late read.
        assert_eq!(fdc.read_status(start + 2 * period - 1) & STATUS_DRQ, 0);
        assert_ne!(fdc.read_status(start + 2 * period) & STATUS_DRQ, 0);
        assert_eq!(fdc.read_data_pio(start + 2 * period), 0xCD);
    }

    #[test]
    fn msx_seek_moves_one_track_per_selected_step_period() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_MSX>::new(CPU_CLOCK_HZ, STEPPED_TIMING);
        fdc.write_data_register(3);
        fdc.write_command(0x13, 0);
        assert_eq!(fdc.next_task_cycle(), Some(120_000));

        fdc.run_task(120_000);
        assert_eq!(fdc.track_pos[0], 1);
        assert_eq!(fdc.next_task_cycle(), Some(240_000));
        fdc.run_task(240_000);
        assert_eq!(fdc.track_pos[0], 2);
        fdc.run_task(360_000);
        assert_eq!(fdc.track_pos[0], 3);
        assert!(!fdc.busy);
    }

    #[test]
    fn msx_immediate_force_interrupt_has_no_synthetic_delay() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_MSX>::new(CPU_CLOCK_HZ, STEPPED_TIMING);
        fdc.set_irq_enable(true);
        fdc.write_command(0xD8, 123);
        assert!(fdc.irq_line());
        assert_eq!(fdc.next_task_cycle(), None);
    }

    #[test]
    fn a_delayed_motor_stop_keeps_the_motor_on_until_the_delay_ends() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_MSX>::new(CPU_CLOCK_HZ, STEPPED_TIMING);
        fdc.set_motor(true, 0);
        fdc.stop_motor_after(4_000_000_000, 10);
        assert_eq!(fdc.next_task_cycle(), Some(16_000_010));
        fdc.run_task(16_000_009);
        assert!(fdc.motor_on);
        fdc.run_task(16_000_010);
        assert!(!fdc.motor_on);
    }

    #[test]
    fn pio_fractional_cycles_do_not_accumulate_transfer_drift() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_MSX>::new(3_579_545, STEPPED_TIMING);
        fdc.pio_next_byte_cycle = 0;
        for _ in 0..31_250 {
            fdc.advance_pio_byte_cycle();
        }
        assert_eq!(fdc.pio_next_byte_cycle, 3_579_545);
    }

    /// Builds a one-track disk with two 256-byte sectors.
    fn two_sector_image() -> FloppyImage {
        let sectors = (1..=2)
            .map(|record| D88Sector {
                cylinder: 0,
                head: 0,
                record,
                size_code: 1,
                sector_count: 2,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data: vec![record; 256],
                source_offset: None,
            })
            .collect();
        let disk = D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(sectors)],
        );
        FloppyImage::from_d88(disk)
    }

    /// Builds a disk whose image file records the sectors 2, 3 and 1 of track 0.
    /// The data bytes of each sector hold its record number.
    fn rotated_image() -> FloppyImage {
        build_mode_track(&[2, 3, 1].map(|record| (true, record, 1, record)))
    }

    #[test]
    fn a_taken_floppy_keeps_its_writes_in_another_drive() {
        let mut fdc = towns_fdc_with_disk();
        fdc.write_sector_register(2, 0);
        let outcome = run_command(&mut fdc, 0xA0);
        assert_eq!(outcome.dma_write_len, Some(256));
        fdc.on_write_dma_complete(0, &[0x5A; 256]);

        let (mounted, _) = fdc.take(0);
        let mounted = mounted.expect("drive 0 holds the disk");
        assert!(fdc.mounted_image(0).is_none());
        fdc.insert(1, mounted, SWAP_CYCLE, DELAY_CYCLES);

        let image = fdc.mounted_image(1).expect("drive 1 holds the disk");
        let sector = image.find_sector(0, 0, 2, 1).expect("sector 2");
        assert!(sector.data.iter().all(|byte| *byte == 0x5A));
    }

    /// Builds an X1 controller with the two-sector disk in drive 0 and runs
    /// `command` on sector 1 up to the start of its data transfer at cycle 0.
    fn x1_transfer(command: u8) -> Wd17xxFdc<WD17XX_PLATFORM_X1> {
        let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc.write_sector_register(1, 0);
        fdc.write_command(command, 0);
        fdc.run_task(0);
        fdc
    }

    /// Runs the scheduled tasks of `fdc` until none is left and returns the
    /// cycle of the last one.
    fn run_scheduled_tasks(fdc: &mut Wd17xxFdc<WD17XX_PLATFORM_X1>) -> u64 {
        let mut last = 0;
        while let Some(cycle) = fdc.next_task_cycle() {
            fdc.run_task(cycle);
            last = cycle;
        }
        last
    }

    #[test]
    fn an_unserviced_read_ends_with_lost_data_after_the_sector() {
        let mut fdc = x1_transfer(COMMAND_READ_SECTOR);
        fdc.set_irq_enable(true);
        let period = fdc.pio_byte_period_cycles();

        assert_eq!(fdc.next_task_cycle(), Some(2 * period));
        assert_eq!(run_scheduled_tasks(&mut fdc), 257 * period);
        assert!(fdc.irq_line());
        assert_eq!(
            fdc.read_status(257 * period) & (STATUS_BUSY | STATUS_DRQ | STATUS_LOST_DATA),
            STATUS_LOST_DATA
        );
    }

    #[test]
    fn a_force_interrupt_on_an_idle_controller_clears_lost_data() {
        let mut fdc = x1_transfer(COMMAND_READ_SECTOR);
        let end = run_scheduled_tasks(&mut fdc);
        assert_ne!(fdc.read_status(end) & STATUS_LOST_DATA, 0);

        fdc.track_pos[0] = 5;
        fdc.write_command(COMMAND_FORCE_INTERRUPT, end);
        assert_eq!(fdc.read_status(end) & STATUS_TRACK00, 0);
    }

    #[test]
    fn a_late_read_loses_only_the_bytes_that_passed() {
        let mut fdc = x1_transfer(COMMAND_READ_SECTOR);
        let period = fdc.pio_byte_period_cycles();

        fdc.read_data_pio(5 * period);
        assert_eq!(fdc.pio_read_index, 5);
        assert_eq!(
            fdc.read_status(5 * period) & (STATUS_BUSY | STATUS_DRQ | STATUS_LOST_DATA),
            STATUS_BUSY | STATUS_LOST_DATA
        );
    }

    #[test]
    fn an_unserviced_multi_sector_read_continues_with_the_next_record() {
        let mut fdc = x1_transfer(COMMAND_READ_SECTOR | CMD_MULTI_SECTOR);
        run_scheduled_tasks(&mut fdc);
        assert_eq!(fdc.read_sector_register(), 2);
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
    }

    /// Builds an X1 controller with a disk whose ID fields hold the head
    /// number A6h and the records F2h to F5h.
    fn x1_fdc_with_unusual_ids() -> Wd17xxFdc<WD17XX_PLATFORM_X1> {
        let sectors = (0xF2..=0xF5)
            .map(|record| D88Sector {
                cylinder: 0xE2,
                head: 0xA6,
                record,
                size_code: 1,
                sector_count: 4,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: 0x00,
                reserved: [0; 5],
                data: vec![record; 256],
                source_offset: None,
            })
            .collect();
        let disk = D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2D,
            vec![None, Some(sectors)],
        );
        let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(FloppyImage::from_d88(disk), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc.set_side(1, POWER_ON_CYCLE);
        fdc.write_track_register(0xE2, 0);
        fdc.write_sector_register(0xF2, 0);
        fdc
    }

    #[test]
    fn only_the_side_compare_flag_checks_the_head_number() {
        let mut fdc = x1_fdc_with_unusual_ids();
        fdc.write_command(COMMAND_READ_SECTOR, 0);
        fdc.run_task(0);
        assert_eq!(fdc.pio_read_buffer, [0xF2; 256]);
        run_scheduled_tasks(&mut fdc);

        fdc.write_command(COMMAND_READ_SECTOR | CMD_SIDE_COMPARE, 0);
        fdc.run_task(0);
        assert_eq!(fdc.pio_read_buffer, [0xF2; 256]);
        run_scheduled_tasks(&mut fdc);

        fdc.write_command(COMMAND_READ_SECTOR | CMD_SIDE_COMPARE | CMD_SIDE_NUMBER, 0);
        fdc.run_task(0);
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
    }

    #[test]
    fn a_command_skips_sectors_without_data() {
        let mut sectors: Vec<D88Sector> = (0..2)
            .map(|slot| two_sector_image().sector_at_index(0, slot).unwrap().clone())
            .collect();
        sectors[0].head = 1;
        sectors[0].data.clear();
        sectors[1].record = 1;
        let mut empty = sectors[0].clone();
        empty.record = 3;
        sectors.push(empty.clone());
        empty.head = 0;
        empty.record = 4;
        let disk = D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(sectors), None, Some(vec![empty])],
        );
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_X1>::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(FloppyImage::from_d88(disk), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc.write_sector_register(1, 0);
        fdc.write_command(COMMAND_READ_SECTOR, 0);
        fdc.run_task(0);
        assert_eq!(fdc.pio_read_buffer, [2; 256]);
        run_scheduled_tasks(&mut fdc);

        for record in [3, 4] {
            for command in [COMMAND_READ_SECTOR, COMMAND_WRITE_SECTOR] {
                fdc.write_sector_register(record, 0);
                fdc.write_command(command, 0);
                fdc.run_task(0);
                assert!(!fdc.busy);
                assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
            }
        }
    }

    #[test]
    fn the_nearby_track_search_respects_the_side_compare_flag() {
        let compare_side_one = CMD_SIDE_COMPARE | CMD_SIDE_NUMBER;
        let fdc = x1_transfer(COMMAND_READ_SECTOR | compare_side_one);
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
        let fdc = x1_transfer(COMMAND_READ_SECTOR | CMD_SIDE_COMPARE);
        assert_eq!(fdc.pio_read_buffer, [1; 256]);
    }

    #[test]
    fn a_multi_sector_read_reaches_records_above_the_sector_count() {
        let mut fdc = x1_fdc_with_unusual_ids();
        fdc.write_command(COMMAND_READ_SECTOR | CMD_MULTI_SECTOR, 0);
        run_scheduled_tasks(&mut fdc);
        assert!(!fdc.busy);
        assert_eq!(fdc.read_sector_register(), 0xF5);
    }

    #[test]
    fn a_write_reaches_a_sector_with_an_unusual_head_number() {
        let mut fdc = x1_fdc_with_unusual_ids();
        fdc.write_command(COMMAND_WRITE_SECTOR, 0);
        fdc.run_task(0);
        fdc.on_write_dma_complete(0, &[0x5A; 256]);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let sector = image.sector_at_index(1, 0).expect("record F2h");
        assert_eq!(sector.data, [0x5A; 256]);
    }

    #[test]
    fn a_write_without_its_first_byte_leaves_the_sector_unchanged() {
        let mut fdc = x1_transfer(COMMAND_WRITE_SECTOR);
        let period = fdc.pio_byte_period_cycles();

        assert_eq!(
            run_scheduled_tasks(&mut fdc),
            (1 + WRITE_SECTOR_START_WINDOW_BYTES) * period
        );
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let sector = image.find_sector(0, 0, 1, 1).expect("sector 1");
        assert!(sector.data.iter().all(|byte| *byte == 1));
    }

    #[test]
    fn a_write_records_zeros_for_the_bytes_the_host_misses() {
        let mut fdc = x1_transfer(COMMAND_WRITE_SECTOR);
        let period = fdc.pio_byte_period_cycles();

        fdc.write_data_pio(0xAA, 3 * period);
        fdc.write_data_pio(
            0xBB,
            (1 + WRITE_SECTOR_LEAD_IN_BYTES_DOUBLE_DENSITY) * period,
        );
        run_scheduled_tasks(&mut fdc);

        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let sector = image.find_sector(0, 0, 1, 1).expect("sector 1");
        assert_eq!(sector.data[..2], [0xAA, 0xBB]);
        assert!(sector.data[2..].iter().all(|byte| *byte == 0));
    }

    /// Builds a controller with the two-sector 2HD disk in drive 0.
    fn towns_fdc_with_disk() -> Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS> {
        let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc.set_media_density(MediaDensity::High, POWER_ON_CYCLE);
        fdc
    }

    /// Issues `command` and runs its scheduled task.
    fn run_command(fdc: &mut Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS>, command: u8) -> Wd17xxOutcome {
        fdc.write_command(command, 0);
        fdc.run_task(0)
    }

    #[test]
    fn a_towns_disk_is_readable_only_at_its_density() {
        for media_type in [D88MediaType::Disk2HD, D88MediaType::Disk2DD] {
            let mut image = two_sector_image();
            image.media_type = media_type;
            let recorded = recorded_density(&image);
            let mut fdc: Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS> = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
            let mounted = MountedFloppy::new(image, None);
            fdc.insert(0, mounted, POWER_ON_CYCLE, DELAY_CYCLES);
            fdc.write_sector_register(1, 0);
            for density in [MediaDensity::High, MediaDensity::Double] {
                fdc.set_media_density(density, 0);
                for command in [0x80, 0xA0, 0xC0] {
                    let outcome = run_command(&mut fdc, command);
                    let transfers = outcome.dma_read.is_some() || outcome.dma_write_len.is_some();
                    assert_eq!(transfers, density == recorded, "{command:02X}");
                    if density != recorded {
                        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
                    }
                    fdc.write_command(0xD0, 0);
                }
            }
        }
    }

    #[test]
    fn a_drive_latches_the_mode_when_its_own_select_bit_rises() {
        const STANDARD_DOUBLE: DriveMode = DriveMode {
            media_density: MediaDensity::Double,
            access_mode: AccessMode::Standard,
        };
        const STANDARD_HIGH: DriveMode = DriveMode {
            media_density: MediaDensity::High,
            access_mode: AccessMode::Standard,
        };
        const HIGH_CAPACITY: DriveMode = DriveMode {
            media_density: MediaDensity::High,
            access_mode: AccessMode::HighCapacity,
        };
        let mut fdc = towns_fdc_with_disk();
        fdc.set_media_density(MediaDensity::Double, 0);
        for (value, drive, modes) in [
            (0x41, 0, [STANDARD_HIGH, STANDARD_DOUBLE]),
            (0xC2, 1, [STANDARD_HIGH, HIGH_CAPACITY]),
            (0x02, 1, [STANDARD_HIGH, HIGH_CAPACITY]),
            (0x01, 0, [STANDARD_DOUBLE, HIGH_CAPACITY]),
        ] {
            fdc.write_drive_select(value, 0);
            assert_eq!(fdc.drive_number(), drive, "{value:02X}");
            assert_eq!(fdc.drive_modes[..2], modes, "{value:02X}");
        }
    }

    #[test]
    fn read_sector_and_read_track_record_drive_access_until_taken() {
        let mut fdc = towns_fdc_with_disk();
        assert!(!fdc.take_drive_access());

        fdc.write_sector_register(1, 0);
        let outcome = run_command(&mut fdc, 0x80);
        let bytes = outcome.dma_read.expect("read sector transfers data");
        fdc.on_read_dma_complete(0, bytes.len());
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());

        let outcome = run_command(&mut fdc, 0xE0);
        assert_eq!(outcome.dma_read.map(|bytes| bytes.len()), Some(512));
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn read_track_of_a_rotated_track_begins_at_the_index() {
        let mut fdc = towns_fdc_with_disk();
        fdc.insert(
            0,
            MountedFloppy::new(rotated_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        let outcome = run_command(&mut fdc, 0xE0);
        let track: Vec<u8> = (1..=3).flat_map(|record| [record; 256]).collect();
        assert_eq!(outcome.dma_read, Some(track));
    }

    #[test]
    fn write_sector_and_write_track_record_drive_access() {
        let mut fdc = towns_fdc_with_disk();

        fdc.write_sector_register(2, 0);
        let outcome = run_command(&mut fdc, 0xA0);
        assert_eq!(outcome.dma_write_len, Some(256));
        assert!(!fdc.take_drive_access());
        fdc.on_write_dma_complete(0, &[0x5A; 256]);
        assert!(fdc.take_drive_access());

        let outcome = run_command(&mut fdc, 0xF0);
        assert!(outcome.dma_write_len.is_some());
        fdc.on_write_dma_complete(0, &[0x4E, 0xF5, 0xFE, 0x00, 0x00, 0x01, 0x01, 0xF7]);
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    /// Appends one MFM ID field and data field to a Write Track stream.
    fn push_mfm_sector(stream: &mut Vec<u8>, record: u8, data_mark: u8, data: &[u8]) {
        stream.extend_from_slice(&[0x00; 12]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, record, 0x01, 0xF7]);
        stream.extend_from_slice(&[0x4E; 22]);
        stream.extend_from_slice(&[0x00; 12]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(data_mark);
        stream.extend_from_slice(data);
        stream.push(0xF7);
        stream.extend_from_slice(&[0x4E; 54]);
    }

    #[test]
    fn write_track_parser_skips_id_mark_bytes_inside_data_fields() {
        let mut first = vec![0x00; 256];
        first[0x66] = WRITE_TRACK_ID_MARK;
        first[0x67] = 0x00;
        let mut stream = vec![0x4E; 32];
        push_mfm_sector(&mut stream, 0xA0, WRITE_TRACK_DATA_MARK, &first);
        push_mfm_sector(
            &mut stream,
            0x01,
            WRITE_TRACK_DELETED_DATA_MARK,
            &[0x5A; 256],
        );
        stream.extend_from_slice(&[0x18, WRITE_TRACK_ID_MARK, 0x00, 0x34, 0x00, 0x7F]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].chrn, (0x00, 0x00, 0xA0, 0x01));
        assert_eq!(sectors[0].data.as_deref(), Some(&first[..]));
        assert!(!sectors[0].deleted);
        assert_eq!(sectors[1].chrn, (0x00, 0x00, 0x01, 0x01));
        assert_eq!(sectors[1].data.as_deref(), Some(&[0x5A; 256][..]));
        assert!(sectors[1].deleted);
    }

    #[test]
    fn write_track_parser_reads_fm_marks_without_sync_bytes() {
        let mut stream = vec![0xFF; 16];
        stream.extend_from_slice(&[0x00; 6]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x02, 0x01, 0x03, 0x00, 0xF7]);
        stream.extend_from_slice(&[0xFF; 11]);
        stream.extend_from_slice(&[0x00; 6]);
        stream.push(WRITE_TRACK_DATA_MARK);
        stream.extend_from_slice(&[0xE5; 128]);
        stream.push(0xF7);

        let sectors = parse_write_track(&stream, false);

        assert_eq!(sectors.len(), 1);
        assert_eq!(sectors[0].chrn, (0x02, 0x01, 0x03, 0x00));
        assert_eq!(sectors[0].data.as_deref(), Some(&[0xE5; 128][..]));
    }

    #[test]
    fn write_track_parser_ends_a_short_data_field_at_the_crc_byte() {
        let mut stream = vec![0x4E; 8];
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x01, 0x04, 0xF7]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(0xF9);
        stream.extend_from_slice(&[0x11; 100]);
        stream.push(WRITE_TRACK_CRC);
        stream.extend_from_slice(&[0x4E; 8]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x02, 0x01, 0xF7]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(0xFA);
        stream.extend_from_slice(&[0x22; 40]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].data.as_deref(), Some(&[0x11; 100][..]));
        assert!(sectors[0].deleted);
        assert_eq!(sectors[1].chrn, (0x00, 0x00, 0x02, 0x01));
        assert_eq!(sectors[1].data.as_deref(), Some(&[0x22; 40][..]));
        assert!(!sectors[1].deleted);
    }

    #[test]
    fn write_track_parser_keeps_an_id_without_a_data_field() {
        let mut stream = vec![0x4E; 8];
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x01, 0x01, 0xF7]);
        stream.extend_from_slice(&[0x4E; 22]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x02, 0x01, 0xF7]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].data, None);
        assert_eq!(sectors[1].data, None);
    }

    #[test]
    fn write_track_stores_the_written_data_fields() {
        let mut fdc = towns_fdc_with_disk();
        let mut stream = vec![0x4E; 32];
        push_mfm_sector(&mut stream, 0x01, WRITE_TRACK_DATA_MARK, &[0x12; 256]);
        push_mfm_sector(&mut stream, 0x02, WRITE_TRACK_DATA_MARK, &[0x34; 256]);
        stream.resize(6_198, 0x4E);

        run_command(&mut fdc, 0xF0);
        fdc.on_write_dma_complete(0, &stream);

        assert_eq!(fdc.drive_sector_count(0, 0, 0), 2);
        assert_eq!(
            fdc.read_sector_direct(0, 0, 0, 1),
            Some((vec![0x12; 256], false))
        );
        assert_eq!(
            fdc.read_sector_direct(0, 0, 0, 2),
            Some((vec![0x34; 256], false))
        );
    }

    #[test]
    fn direct_sector_access_records_drive_access() {
        let mut fdc = towns_fdc_with_disk();

        assert!(fdc.read_sector_direct(0, 0, 0, 9).is_none());
        assert!(!fdc.write_sector_direct(0, 0, 0, 9, &[0; 256]));
        assert_eq!(fdc.sector_size_code_direct(0, 0, 0, 1), Some(1));
        assert!(!fdc.take_drive_access());

        assert!(fdc.read_sector_direct(0, 0, 0, 1).is_some());
        assert!(fdc.take_drive_access());
        assert!(fdc.write_sector_direct(0, 0, 0, 1, &[0x33; 256]));
        assert!(fdc.take_drive_access());
    }

    #[test]
    fn read_address_head_movement_media_handling_and_state_record_no_drive_access() {
        let mut fdc = towns_fdc_with_disk();

        let outcome = run_command(&mut fdc, 0xC0);
        let id = outcome.dma_read.expect("read address transfers the ID");
        fdc.on_read_dma_complete(0, id.len());
        fdc.write_data_register(5);
        run_command(&mut fdc, 0x10);
        run_command(&mut fdc, 0x40);
        run_command(&mut fdc, 0x00);
        run_command(&mut fdc, 0xD8);
        fdc.read_status(0);
        let state = fdc.capture_state().expect("capture of the state");
        fdc.restore_state(state, POWER_ON_CYCLE)
            .expect("restore of the state");
        fdc.flush_all().expect("flush succeeds");
        fdc.eject(0);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );

        assert!(!fdc.take_drive_access());
    }

    /// WD17xx command byte of READ ADDRESS.
    const COMMAND_READ_ADDRESS: u8 = 0xC0;

    /// WD17xx command byte of WRITE TRACK.
    const COMMAND_WRITE_TRACK: u8 = 0xF0;

    /// Runs READ ADDRESS at `now` through the data register. Returns the ID
    /// field and the cycle at which it reached the head.
    fn read_address(fdc: &mut Wd17xxFdc<WD17XX_PLATFORM_X1>, now: u64) -> (Vec<u8>, u64) {
        fdc.write_command(COMMAND_READ_ADDRESS, now);
        let field_cycle = fdc.next_task_cycle().expect("the command is scheduled");
        fdc.run_task(field_cycle);
        let mut id = Vec::new();
        while let Some(cycle) = fdc.next_drq_cycle() {
            id.push(fdc.read_data_pio(cycle));
        }
        (id, field_cycle)
    }

    #[test]
    fn read_address_returns_the_next_id_field_of_the_rotating_disk() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_X1>::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );

        // At 4 MHz the index hole lasts 8000 cycles and a revolution 800000.
        let expected = [(1, 8_000), (2, 404_000), (1, 808_000), (2, 1_204_000)];
        let mut now = POWER_ON_CYCLE;
        for (record, cycle) in expected {
            let (id, field_cycle) = read_address(&mut fdc, now);
            assert_eq!(id[..4], [0, 0, record, 1]);
            assert_eq!(field_cycle, cycle);
            assert!(!fdc.busy);
            now = field_cycle + 10_000;
        }
    }

    #[test]
    fn read_address_of_a_rotated_track_follows_the_order_from_the_index() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_X1>::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(rotated_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        let mut now = POWER_ON_CYCLE;
        for (record, cycle) in [(1, 8_000), (2, 272_000), (3, 536_000), (1, 808_000)] {
            let (id, field_cycle) = read_address(&mut fdc, now);
            assert_eq!(id[..4], [0, 0, record, 1]);
            assert_eq!(field_cycle, cycle);
            now = field_cycle + 10_000;
        }
    }

    #[test]
    fn read_address_finds_every_record_of_a_formatted_track_in_one_revolution() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_X1>::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        let mut stream = vec![0x4E; 32];
        for record in 1..=16 {
            push_mfm_sector(&mut stream, record, WRITE_TRACK_DATA_MARK, &[0xFF; 256]);
        }
        stream.resize(fdc.write_track_buffer_len(), 0x4E);
        fdc.write_command(COMMAND_WRITE_TRACK, POWER_ON_CYCLE);
        let write_cycle = fdc.next_task_cycle().expect("the command is scheduled");
        fdc.run_task(write_cycle);
        fdc.on_write_dma_complete(write_cycle, &stream);

        let mut now = 799_999;
        for record in 1..=16 {
            let (id, field_cycle) = read_address(&mut fdc, now);
            assert_eq!(id[2], record);
            assert!(field_cycle < 2 * 800_000);
            now = field_cycle + 1_000;
        }
    }

    #[test]
    fn read_address_on_a_track_without_id_fields_reports_record_not_found() {
        let mut fdc = Wd17xxFdc::<WD17XX_PLATFORM_X1>::new(CPU_CLOCK_HZ, TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc.position_head_direct(0, 5, 0);

        let (id, cycle) = read_address(&mut fdc, POWER_ON_CYCLE);
        assert!(id.is_empty());
        assert_ne!(fdc.read_status(cycle) & STATUS_RECORD_NOT_FOUND, 0);
    }

    /// Builds an MSX controller with the two-sector disk in drive 0 from
    /// power-on.
    fn msx_fdc_with_disk() -> Wd17xxFdc<WD17XX_PLATFORM_MSX> {
        let mut fdc = Wd17xxFdc::new(CPU_CLOCK_HZ, STEPPED_TIMING);
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            POWER_ON_CYCLE,
            DELAY_CYCLES,
        );
        fdc
    }

    #[test]
    fn power_on_disk_is_ready_without_a_disk_change() {
        let mut fdc = towns_fdc_with_disk();
        fdc.write_drive_control(CONTROL_MOTOR, POWER_ON_CYCLE);

        assert_eq!(fdc.read_status(POWER_ON_CYCLE) & STATUS_NOT_READY, 0);
        let drive_status = fdc.read_drive_status(POWER_ON_CYCLE);
        assert_ne!(drive_status & DRIVE_STATUS_READY, 0);
        assert_eq!(drive_status & DRIVE_STATUS_DISK_CHANGED, 0);
        assert_eq!(fdc.arrival_cycle(), None);
    }

    #[test]
    fn runtime_swap_empties_the_drive_until_the_arrival() {
        let mut fdc = towns_fdc_with_disk();
        fdc.write_drive_control(CONTROL_MOTOR, POWER_ON_CYCLE);

        let edges = fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        assert!(edges.removed(0));
        assert!(!edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert_ne!(fdc.read_status(SWAP_CYCLE) & STATUS_NOT_READY, 0);
        let drive_status = fdc.read_drive_status(SWAP_CYCLE);
        assert_eq!(drive_status & DRIVE_STATUS_READY, 0);
        assert_ne!(drive_status & DRIVE_STATUS_DISK_CHANGED, 0);
        assert!(!fdc.drive_has_media(0));
        assert!(fdc.read_sector_direct(0, 0, 0, 1).is_none());
        assert!(fdc.drive_image_bytes(0).is_some());
        assert_eq!(
            fdc.media_manifest()
                .expect("manifest of the mounted disk")
                .bindings()
                .len(),
            1
        );

        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE - 1).is_empty());
        let edges = fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(edges.arrived(0));
        assert_eq!(fdc.arrival_cycle(), None);
        assert_eq!(fdc.read_status(ARRIVAL_CYCLE) & STATUS_NOT_READY, 0);
        assert_ne!(fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_READY, 0);
        assert!(fdc.read_sector_direct(0, 0, 0, 1).is_some());
    }

    #[test]
    fn read_sector_on_a_disk_on_its_way_reports_not_ready() {
        let mut fdc = towns_fdc_with_disk();
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        fdc.write_sector_register(1, 0);
        fdc.write_command(COMMAND_READ_SECTOR, SWAP_CYCLE);
        let task_cycle = fdc.next_task_cycle().expect("the read task is scheduled");
        let outcome = fdc.run_task(task_cycle);
        assert!(outcome.dma_read.is_none());
        assert_ne!(fdc.read_status(task_cycle) & STATUS_NOT_READY, 0);
    }

    #[test]
    fn command_clears_the_disk_change_only_with_a_present_disk() {
        let mut fdc = towns_fdc_with_disk();
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        fdc.write_command(COMMAND_RESTORE, SWAP_CYCLE);
        assert_ne!(
            fdc.read_drive_status(SWAP_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );

        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert_ne!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
        fdc.write_command(COMMAND_RESTORE, ARRIVAL_CYCLE);
        assert_eq!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
    }

    #[test]
    fn runtime_insert_into_an_empty_drive_latches_the_change_at_the_arrival() {
        let mut fdc: Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS> = Wd17xxFdc::new(CPU_CLOCK_HZ, TIMING);
        let edges = fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        assert!(edges.is_empty());
        assert_eq!(
            fdc.read_drive_status(SWAP_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );

        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert_ne!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
    }

    #[test]
    fn eject_during_the_arrival_cancels_it() {
        let mut fdc = towns_fdc_with_disk();
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        let edges = fdc.eject(0);
        assert!(edges.is_empty());
        assert_eq!(fdc.arrival_cycle(), None);
        assert!(fdc.complete_arrivals(ARRIVAL_CYCLE).is_empty());
        assert!(!fdc.drive_has_media(0));
        assert!(fdc.drive_image_bytes(0).is_none());
        assert_ne!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );
    }

    #[test]
    fn state_restore_keeps_a_disk_on_its_way() {
        let mut fdc = towns_fdc_with_disk();
        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        let state = fdc.capture_state().expect("capture of the state");
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        fdc.restore_state(state, POWER_ON_CYCLE)
            .expect("restore of the state");

        assert_eq!(fdc.arrival_cycle(), Some(ARRIVAL_CYCLE));
        assert!(!fdc.drive_has_media(0));
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        assert!(fdc.drive_has_media(0));
    }

    #[test]
    fn msx_disk_change_clears_on_a_read_and_survives_commands() {
        let mut fdc = msx_fdc_with_disk();
        assert!(!fdc.take_disk_changed());

        fdc.insert(
            0,
            MountedFloppy::new(two_sector_image(), None),
            SWAP_CYCLE,
            DELAY_CYCLES,
        );
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        fdc.write_command(COMMAND_RESTORE, ARRIVAL_CYCLE);
        assert_ne!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );

        assert!(fdc.take_disk_changed());
        assert!(!fdc.take_disk_changed());
    }

    /// WD17xx command byte of FORCE INTERRUPT with the index condition.
    const COMMAND_INDEX_INTERRUPT: u8 = 0xD4;

    /// WD17xx command byte of FORCE INTERRUPT with the immediate and the index
    /// condition.
    const COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT: u8 = 0xDC;

    /// Machine cycles of one revolution.
    const REVOLUTION_CYCLES: u64 = CPU_CLOCK_HZ as u64 / 5;

    /// Runs the tasks that are due up to cycle `end` and returns the cycles at
    /// which the interrupt line rises. A status read clears the line each time.
    fn interrupt_cycles<const PLATFORM: u8>(fdc: &mut Wd17xxFdc<PLATFORM>, end: u64) -> Vec<u64> {
        let mut cycles = Vec::new();
        while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= end) {
            fdc.run_task(cycle);
            if fdc.irq_line() {
                cycles.push(cycle);
                fdc.read_status(cycle);
                assert!(!fdc.irq_line());
            }
        }
        cycles
    }

    /// Builds an MSX controller with a disk, a running motor and an enabled
    /// interrupt.
    fn index_interrupt_fdc() -> Wd17xxFdc<WD17XX_PLATFORM_MSX> {
        let mut fdc = msx_fdc_with_disk();
        fdc.set_motor(true, POWER_ON_CYCLE);
        fdc.set_irq_enable(true);
        fdc
    }

    #[test]
    fn the_index_condition_interrupts_at_every_start_of_the_index_hole() {
        let mut fdc = index_interrupt_fdc();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
        assert_ne!(fdc.read_status(100) & STATUS_INDEX, 0);
        assert_eq!(fdc.next_task_cycle(), Some(REVOLUTION_CYCLES));
        assert_eq!(fdc.read_status(REVOLUTION_CYCLES - 1) & STATUS_INDEX, 0);
        assert_ne!(fdc.read_status(REVOLUTION_CYCLES) & STATUS_INDEX, 0);
        assert_eq!(
            interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES),
            [REVOLUTION_CYCLES, 2 * REVOLUTION_CYCLES]
        );
    }

    #[test]
    fn the_next_command_or_a_reset_ends_the_index_condition() {
        for command in [COMMAND_FORCE_INTERRUPT, CMD_UNKNOWN_FE] {
            let mut fdc = index_interrupt_fdc();
            fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
            fdc.write_command(command, 200);
            assert_eq!(fdc.next_task_cycle(), None);
        }

        let mut fdc = index_interrupt_fdc();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
        fdc.write_command(COMMAND_RESTORE, 200);
        assert_eq!(interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES).len(), 1);
        assert_eq!(fdc.next_task_cycle(), None);

        fdc.write_command(COMMAND_INDEX_INTERRUPT, 2 * REVOLUTION_CYCLES);
        fdc.reset();
        assert_eq!(fdc.next_task_cycle(), None);
    }

    #[test]
    fn the_index_condition_needs_a_present_disk() {
        let mut fdc = index_interrupt_fdc();
        fdc.eject(0);
        fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
        assert!(interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES).is_empty());

        let mounted = MountedFloppy::new(two_sector_image(), None);
        fdc.insert(0, mounted, 2 * REVOLUTION_CYCLES, DELAY_CYCLES);
        fdc.complete_arrivals(2 * REVOLUTION_CYCLES + DELAY_CYCLES);
        assert_eq!(
            interrupt_cycles(&mut fdc, 3 * REVOLUTION_CYCLES),
            [3 * REVOLUTION_CYCLES]
        );
    }

    #[test]
    fn the_index_condition_needs_a_running_motor() {
        let mut fdc = index_interrupt_fdc();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
        fdc.set_motor(false, 200);
        assert!(interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES).is_empty());
        fdc.set_motor(true, 2 * REVOLUTION_CYCLES + 1);
        assert_eq!(
            interrupt_cycles(&mut fdc, 3 * REVOLUTION_CYCLES),
            [3 * REVOLUTION_CYCLES]
        );
    }

    #[test]
    fn the_immediate_interrupt_leaves_the_index_condition_armed() {
        let mut fdc = index_interrupt_fdc();
        fdc.write_command(COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT, 100);
        assert!(fdc.irq_line());
        fdc.read_status(100);
        assert_eq!(
            interrupt_cycles(&mut fdc, REVOLUTION_CYCLES),
            [REVOLUTION_CYCLES]
        );

        let mut fdc = towns_fdc_with_disk();
        fdc.set_motor(true, POWER_ON_CYCLE);
        fdc.set_irq_enable(true);
        fdc.write_command(COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT, 100);
        fdc.select_drive(1, 110);
        let immediate = 100 + fdc.force_irq_delay_cycles();
        assert_eq!(
            interrupt_cycles(&mut fdc, REVOLUTION_CYCLES),
            [immediate],
            "the empty drive gives no index pulse"
        );
        fdc.select_drive(0, REVOLUTION_CYCLES + 1);
        assert_eq!(
            interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES),
            [2 * REVOLUTION_CYCLES]
        );
    }

    #[test]
    fn a_restored_state_keeps_the_index_condition_armed() {
        let mut fdc = index_interrupt_fdc();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, 100);
        let state = fdc.capture_state().expect("capture of the state");

        fdc.write_command(COMMAND_FORCE_INTERRUPT, 200);
        assert_eq!(fdc.next_task_cycle(), None);
        fdc.restore_state(state, 100).expect("restore of the state");
        assert_eq!(
            interrupt_cycles(&mut fdc, 2 * REVOLUTION_CYCLES),
            [REVOLUTION_CYCLES, 2 * REVOLUTION_CYCLES]
        );
    }
}
