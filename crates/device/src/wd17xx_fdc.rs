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
//! time so host quirks do not leak into one another. The [`RotationalTiming`]
//! holds the timing of the controller and its drives.
//!
//! The controller owns the presence of the disks in its drives. A disk on its
//! way is out of reach of the commands and the direct sector accessors. The
//! drive reads not ready until the disk arrives. A removal and a runtime
//! arrival latch the media change of the drive.
//!
//! The controller converts the machine cycles of its callers to drive time. The
//! due times of its tasks and of the disk arrival are drive times. They keep
//! their distance when [`Wd17xxFdc::set_cpu_clock`] changes the clock.

mod byte_transfer;
mod clock;
mod rotational;
#[cfg(test)]
mod test_support;
mod timing;
mod write_track;

use clock::MachineClock;
use common::DriveAccessFlag;
use rotational::{RotationalEngine, RotationalState};
pub use timing::{RotationalTiming, Wd17xxLatencies};

use crate::{
    floppy::{
        MountedFloppy,
        d88::{D88Sector, SectorDefect},
    },
    floppy_drive::{MediaDensity, disk_access::AccessMode},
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

/// Force-interrupt acknowledge delay in nanoseconds.
const FORCE_IRQ_DELAY_NS: u64 = 20_000;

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
    last_step_direction: i32,
    disk_changed: [bool; DRIVE_COUNT],
    irq_pending: bool,
    interrupt_time: Option<u64>,
    motor_off_time: Option<u64>,
    data_request: bool,
    pio_read_buffer: Vec<u8>,
    pio_read_index: usize,
    pio_write_accumulator: Vec<u8>,
    pio_write_expected: usize,
    transfer_result_status: u8,
    clock: MachineClock,
    presence: FloppyPresence,
    engine: RotationalState,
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
    last_step_dir: i32,
    disk_changed: [bool; DRIVE_COUNT],
    /// Presence of the disks in the drives. A disk on its way stays out of
    /// reach of the commands and the direct sector accessors. The cycles of
    /// the presence are nanoseconds of drive time.
    presence: FloppyPresence,
    /// Physical drives and the command step that waits for them.
    engine: RotationalEngine,

    irq_pending: bool,
    /// Drive time at which the immediate interrupt or the next index pulse of a
    /// force interrupt is due.
    interrupt_time: Option<u64>,
    /// Drive time at which the motor switches off.
    motor_off_time: Option<u64>,

    // PIO transfer state (unused in DMA mode).
    drq: bool,
    pio_read_buffer: Vec<u8>,
    pio_read_index: usize,
    pio_write_accum: Vec<u8>,
    pio_write_expected: usize,
    transfer_result_status: u8,

    clock: MachineClock,

    /// Sticky flag of a sector or track data transfer on any drive.
    access: DriveAccessFlag,
}

fn ns_to_cycles(ns: u64, cpu_clock_hz: u32) -> u64 {
    ns.saturating_mul(u64::from(cpu_clock_hz)) / 1_000_000_000
}

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// Whether the machine transfers the data of a record as one block.
    const TRANSFERS_BLOCKS: bool = PLATFORM == WD17XX_PLATFORM_FM_TOWNS;

    /// Creates a controller with all drives empty.
    pub fn new(cpu_clock_hz: u32, timing: RotationalTiming) -> Self {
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
            last_step_dir: 1,
            disk_changed: [false; DRIVE_COUNT],
            presence: FloppyPresence::new(),
            engine: RotationalEngine::new(timing),
            irq_pending: false,
            interrupt_time: None,
            motor_off_time: None,
            drq: false,
            pio_read_buffer: Vec::new(),
            pio_read_index: 0,
            pio_write_accum: Vec::new(),
            pio_write_expected: 0,
            transfer_result_status: 0,
            clock: MachineClock::new(cpu_clock_hz),
            access: DriveAccessFlag::new(),
        }
    }

    /// Changes the clock that counts the machine cycles at machine cycle `now`.
    /// The drives keep their speed. The due cycles of the tasks and of the disk
    /// arrival change with the clock.
    pub fn set_cpu_clock(&mut self, cpu_clock_hz: u32, now: u64) {
        if self.clock.clock_hz() != cpu_clock_hz {
            self.clock.change_rate(cpu_clock_hz, now);
        }
    }

    /// Returns whether an interrupt is scheduled and due at `now`.
    fn interrupt_due(&self, now: u64) -> bool {
        self.interrupt_time
            .is_some_and(|time| time <= self.drive_time(now))
    }

    /// Returns the delay of the immediate interrupt of a force interrupt.
    fn force_irq_delay_cycles(&self) -> u64 {
        ns_to_cycles(FORCE_IRQ_DELAY_NS, self.clock.clock_hz()).max(1)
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
            last_step_direction: self.last_step_dir,
            disk_changed: self.disk_changed,
            irq_pending: self.irq_pending,
            interrupt_time: self.interrupt_time,
            motor_off_time: self.motor_off_time,
            data_request: self.drq,
            pio_read_buffer: self.pio_read_buffer.clone(),
            pio_read_index: self.pio_read_index,
            pio_write_accumulator: self.pio_write_accum.clone(),
            pio_write_expected: self.pio_write_expected,
            transfer_result_status: self.transfer_result_status,
            clock: self.clock.clone(),
            presence: self.presence.clone(),
            engine: self.engine.capture_state(),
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
        let transfers_bytes = state.pio_read_index < state.pio_read_buffer.len()
            || state.pio_write_accumulator.len() < state.pio_write_expected;
        self.engine.validate_state(
            &state.engine,
            state.drive_select,
            state.clock.time_at(now),
            transfers_bytes,
        )?;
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
        self.last_step_dir = state.last_step_direction;
        self.disk_changed = state.disk_changed;
        self.irq_pending = state.irq_pending;
        self.interrupt_time = state.interrupt_time;
        self.motor_off_time = state.motor_off_time;
        self.drq = state.data_request;
        self.pio_read_buffer = state.pio_read_buffer;
        self.pio_read_index = state.pio_read_index;
        self.pio_write_accum = state.pio_write_accumulator;
        self.pio_write_expected = state.pio_write_expected;
        self.transfer_result_status = state.transfer_result_status;
        self.clock = state.clock;
        self.presence = state.presence;
        self.engine.restore_state(state.engine);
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

    /// Resets the controller at machine cycle `now` to its power-on register state.
    pub fn reset(&mut self, now: u64) {
        self.command = 0;
        self.track_reg = 0;
        self.sector_reg = 1;
        self.data_reg = 0;
        self.status = 0;
        self.busy = false;
        self.pending = PendingTransfer::None;
        self.irq_pending = false;
        self.interrupt_time = None;
        self.motor_off_time = None;
        self.clear_pio();
        self.transfer_result_status = 0;
        self.engine.reset(self.clock.time_at(now));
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
        let [interrupt_cycle, motor_off_cycle] = [self.interrupt_time, self.motor_off_time]
            .map(|time| time.map(|time| self.clock.cycle_at(time)));
        [
            interrupt_cycle,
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
    /// disk, its spindle is powered or still turns, and the drive gives its
    /// signals.
    fn drive_ready(&self, now: u64) -> bool {
        self.disk_present() && self.spindle_turns(now) && self.gives_signals(now)
    }

    /// Physical track slot (cylinder*2 + head) for the selected drive.
    fn track_index(&self) -> usize {
        let cylinder = self.engine.drive(self.drive_select).resting_cylinder();
        usize::from(cylinder) * 2 + usize::from(self.side)
    }

    /// Returns whether the command register holds a force interrupt with the
    /// index condition. The condition stays armed until the next command.
    fn index_interrupt_armed(&self) -> bool {
        CommandType::decode(self.command) == CommandType::ForceInterrupt
            && self.command & CMD_INDEX_IRQ != 0
    }

    /// Schedules the interrupt of an idle controller at the next index pulse
    /// after `now` while the index condition is armed.
    fn schedule_index_interrupt(&mut self, now: u64) {
        let pulse_cycle = if self.index_interrupt_armed() {
            self.next_spindle_index_cycle(now)
        } else {
            None
        };
        self.interrupt_time = pulse_cycle.map(|cycle| self.drive_time(cycle));
    }

    /// Adapts the armed index condition to a change of the spindle speed at
    /// cycle `now`. A pending immediate interrupt and a pulse that is already
    /// due keep their cycle.
    fn follow_index_pulses(&mut self, now: u64) {
        let interrupt_due = self.interrupt_due(now);
        if self.index_interrupt_armed() && self.command & CMD_FORCE_IRQ == 0 && !interrupt_due {
            self.schedule_index_interrupt(now);
        }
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

    /// Returns whether the motor runs on until the end of a stop delay.
    pub fn motor_stop_pending(&self) -> bool {
        self.motor_off_time.is_some()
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
            if self.track_zero_sensor(now) && self.command_type.is_type1() {
                value |= STATUS_TRACK00;
            } else if self.command_type.is_type1() {
                value &= !STATUS_TRACK00;
            }
            if self.disk_present() && self.index_sensor(now) {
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
        self.engine.cancel_command();

        if command == CMD_UNKNOWN_FE {
            // Undocumented; the SYSROM issues it at startup. Behave like a
            // no-op force-interrupt.
            self.command_type = CommandType::ForceInterrupt;
            self.clear_busy(now);
            self.status &= !STATUS_BUSY;
            self.interrupt_time = None;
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
                let cycle = now.saturating_add(self.force_irq_delay_cycles());
                self.interrupt_time = Some(self.drive_time(cycle));
                return;
            }
            if command & CMD_FORCE_IRQ != 0 {
                self.raise_immediate_interrupt();
            }
            self.schedule_index_interrupt(now);
            return;
        }

        // Begin the command: mark busy and clear the transient error/result bits.
        self.busy = true;
        self.status = STATUS_BUSY;
        self.pending = PendingTransfer::None;
        self.transfer_result_status = 0;
        self.interrupt_time = None;
        self.start_command(now);
    }

    /// Runs the task that is due at machine cycle `now`. For transfer commands
    /// the returned [`Wd17xxOutcome`] tells the bus which DMA transfer to perform;
    /// the bus then calls [`Wd17xxFdc::on_read_dma_complete`] or
    /// [`Wd17xxFdc::on_write_dma_complete`].
    pub fn run_task(&mut self, now: u64) -> Wd17xxOutcome {
        let time = self.drive_time(now);
        if self.motor_off_time.is_some_and(|due| due <= time) {
            self.motor_off_time = None;
            self.motor_on = false;
            self.switch_spindles(false, now);
            if !self.interrupt_due(now) {
                return Wd17xxOutcome::default();
            }
        }
        if self.interrupt_time.is_none() {
            if self.step_cycle().is_some_and(|cycle| cycle <= now) {
                return self.run_step(now);
            }
            self.expire_unserviced_drq(now);
            return Wd17xxOutcome::default();
        }
        self.interrupt_time = None;
        if self.command & CMD_FORCE_IRQ != 0 {
            self.raise_immediate_interrupt();
        } else if self.disk_present() {
            self.raise_irq();
        }
        self.schedule_index_interrupt(now);
        Wd17xxOutcome::default()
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
    /// holds DRQ clear until the first byte passed the head.
    fn begin_read_transfer(&mut self, bytes: Vec<u8>, pending: PendingTransfer) -> Wd17xxOutcome {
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
            Wd17xxOutcome::default()
        }
    }

    /// Begins a host-to-device write transfer of `length` bytes, either as a DMA
    /// block request or by opening the CPU-polled PIO accumulator. The PIO path
    /// holds DRQ clear until the disk reaches the first data request.
    fn begin_write_transfer(&mut self, length: usize, pending: PendingTransfer) -> Wd17xxOutcome {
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

    fn start_read_sector(&mut self, now: u64) -> Wd17xxOutcome {
        // A track that mixes sector sizes delivers the byte count of each record.
        let (track_index, slot) = self.engine.found_sector();
        let sector = self.reachable(self.drive_select).and_then(|mounted| {
            mounted
                .image()
                .sector_at_index(track_index, slot)
                .map(|sector| (sector.data.clone(), sector.status))
        });
        match sector {
            Some((bytes, sector_status)) => {
                let length = bytes.len();
                self.transfer_result_status = u8::from(sector_status != 0) * STATUS_CRC_ERROR;
                self.access.record();
                self.begin_read_transfer(bytes, PendingTransfer::ReadSector { length })
            }
            None => {
                self.complete_error(STATUS_RECORD_NOT_FOUND, now);
                Wd17xxOutcome::default()
            }
        }
    }

    fn start_write_sector(&mut self, now: u64) -> Wd17xxOutcome {
        if self.drive_write_protected(self.drive_select) {
            self.complete_error(STATUS_WRITE_PROTECT, now);
            return Wd17xxOutcome::default();
        }
        // The size code of the target record sets the byte count.
        let (track_index, slot) = self.engine.found_sector();
        let target_size_code = self.reachable(self.drive_select).and_then(|mounted| {
            mounted
                .image()
                .sector_at_index(track_index, slot)
                .map(|sector| sector.size_code)
        });
        let Some(size_code) = target_size_code else {
            self.complete_error(STATUS_RECORD_NOT_FOUND, now);
            return Wd17xxOutcome::default();
        };
        let length = 128usize << (size_code as usize).min(7);
        self.begin_write_transfer(length, PendingTransfer::WriteSector)
    }

    /// Transfers the ID field under the head.
    fn start_read_address(&mut self, now: u64) -> Wd17xxOutcome {
        let (track_index, slot) = self.engine.found_sector();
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
                self.begin_read_transfer(vec![c, h, r, n, 0, 0], PendingTransfer::ReadAddress)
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
                self.begin_read_transfer(track, PendingTransfer::ReadTrack)
            }
            _ => {
                self.complete_error(STATUS_LOST_DATA, now);
                Wd17xxOutcome::default()
            }
        }
    }

    fn start_write_track(&mut self, now: u64) -> Wd17xxOutcome {
        if self.drive_write_protected(self.drive_select) {
            self.complete_error(STATUS_WRITE_PROTECT, now);
            return Wd17xxOutcome::default();
        }
        // The bytes of one revolution are pulled in; the layout is parsed once they
        // arrive in `on_write_dma_complete`.
        let Some(length) = self.field_length() else {
            return Wd17xxOutcome::default();
        };
        self.begin_write_transfer(length, PendingTransfer::WriteTrack)
    }

    /// Completes a command with status error bits.
    fn complete_error(&mut self, error_bits: u8, now: u64) {
        self.clear_pio();
        self.end_command(error_bits, now);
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
            | PendingTransfer::ReadTrack => self.await_record_end(),
            PendingTransfer::None | PendingTransfer::WriteSector | PendingTransfer::WriteTrack => {}
        }
    }

    /// Called by the bus after a memory-to-device DMA transfer, delivering the
    /// bytes read from memory.
    pub fn on_write_dma_complete(&mut self, data: &[u8]) {
        match self.pending {
            PendingTransfer::WriteSector => {
                let (track_index, slot) = self.engine.found_sector();
                let deleted_mark = self.command & CMD_DELETED_DATA_MARK != 0;
                if self.presence.present(self.drive_select) {
                    self.access.record();
                }
                if let Some(mounted) = self.reachable_mut(self.drive_select) {
                    mounted.write_sector_at(track_index, slot, data, deleted_mark);
                }
                self.await_record_end();
            }
            PendingTransfer::WriteTrack => {
                self.write_track(data);
                self.await_record_end();
            }
            PendingTransfer::None
            | PendingTransfer::ReadSector { .. }
            | PendingTransfer::ReadAddress
            | PendingTransfer::ReadTrack => {}
        }
    }

    /// Continues a multi-sector transfer with the search of the next record or
    /// ends the command.
    fn complete_record(&mut self, now: u64) {
        let sector_transfer = matches!(
            self.pending,
            PendingTransfer::ReadSector { .. } | PendingTransfer::WriteSector
        );
        if sector_transfer
            && self.transfer_result_status == 0
            && self.command & CMD_MULTI_SECTOR != 0
        {
            self.engine.follow_record();
            self.sector_reg = self.sector_reg.wrapping_add(1);
            self.pending = PendingTransfer::None;
            self.begin_access(now);
            return;
        }
        self.finish_transfer(self.transfer_result_status, now);
    }

    /// Ends a transfer command. LOST DATA of a dropped byte stays set.
    fn finish_transfer(&mut self, extra_status: u8, now: u64) {
        self.drq = false;
        self.end_command(extra_status | (self.status & STATUS_LOST_DATA), now);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        test_support::{
            BlockFdc, ByteFdc, CLOCK_HZ, INDEX_PULSE, REVOLUTION, controller, disk,
            interrupt_cycles, run_command, run_to_end, run_to_transfer, sector, two_sector_disk,
        },
        *,
    };
    use crate::{
        floppy::{
            FloppyImage,
            d88::{D88Disk, D88MediaType},
        },
        floppy_drive::{FD1155D_DUAL_SPEED, disk_access::recorded_density},
    };

    /// Machine cycle of the power-on.
    const POWER_ON_CYCLE: u64 = 0;

    /// Machine cycle after the signal hold of a motor start at power-on.
    const READY_CYCLE: u64 = 500_000;

    /// Machine cycle of the runtime disk swaps.
    const SWAP_CYCLE: u64 = READY_CYCLE + 1_000;

    /// Insert delay of the presence tests in machine cycles.
    const DELAY_CYCLES: u64 = 500;

    /// Machine cycle at which a disk swapped at [`SWAP_CYCLE`] arrives.
    const ARRIVAL_CYCLE: u64 = SWAP_CYCLE + DELAY_CYCLES;

    /// WD17xx command byte of RESTORE.
    const COMMAND_RESTORE: u8 = 0x00;

    /// WD17xx command byte of READ SECTOR.
    const COMMAND_READ_SECTOR: u8 = 0x80;

    /// WD17xx command byte of WRITE SECTOR.
    const COMMAND_WRITE_SECTOR: u8 = 0xA0;

    /// WD17xx command byte of READ ADDRESS.
    const COMMAND_READ_ADDRESS: u8 = 0xC0;

    /// WD17xx command byte of FORCE INTERRUPT without an interrupt condition.
    const COMMAND_FORCE_INTERRUPT: u8 = 0xD0;

    /// WD17xx command byte of FORCE INTERRUPT with the index condition.
    const COMMAND_INDEX_INTERRUPT: u8 = 0xD4;

    /// WD17xx command byte of FORCE INTERRUPT with the immediate and the index
    /// condition.
    const COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT: u8 = 0xDC;

    /// WD17xx command byte of READ TRACK.
    const COMMAND_READ_TRACK: u8 = 0xE0;

    /// WD17xx command byte of WRITE TRACK.
    const COMMAND_WRITE_TRACK: u8 = 0xF0;

    /// Builds a controller that transfers blocks with the two-sector disk in
    /// drive 0.
    fn block_controller() -> BlockFdc {
        controller(two_sector_disk())
    }

    /// Builds an MSX controller with the two-sector disk in drive 0.
    fn msx_controller() -> Wd17xxFdc<WD17XX_PLATFORM_MSX> {
        controller(two_sector_disk())
    }

    /// Runs `command` at cycle `now` to its end. The host takes the block of a
    /// read and writes the block `data`. Returns the end cycle and the block that
    /// was read.
    fn complete_command(
        fdc: &mut BlockFdc,
        command: u8,
        data: &[u8],
        now: u64,
    ) -> (u64, Option<Vec<u8>>) {
        let (cycle, outcome) = run_command(fdc, command, now);
        if let Some(block) = &outcome.dma_read {
            fdc.on_read_dma_complete(cycle, block.len());
        } else if outcome.dma_write_len.is_some() {
            fdc.on_write_dma_complete(data);
        }
        (run_to_end(fdc).max(cycle), outcome.dma_read)
    }

    #[test]
    fn msx_immediate_force_interrupt_has_no_synthetic_delay() {
        let mut fdc = msx_controller();
        fdc.set_irq_enable(true);
        fdc.write_command(0xD8, 123);
        assert!(fdc.irq_line());
        assert_eq!(fdc.next_task_cycle(), None);
    }

    #[test]
    fn a_delayed_motor_stop_keeps_the_motor_on_until_the_delay_ends() {
        let mut fdc = msx_controller();
        fdc.stop_motor_after(4_000_000_000, 10);
        assert_eq!(fdc.next_task_cycle(), Some(4_000_010));
        fdc.run_task(4_000_009);
        assert!(fdc.motor_on);
        fdc.run_task(4_000_010);
        assert!(!fdc.motor_on);
    }

    #[test]
    fn a_taken_floppy_keeps_its_writes_in_another_drive() {
        let mut fdc = block_controller();
        fdc.write_sector_register(2, INDEX_PULSE);
        let (end, _) = complete_command(&mut fdc, COMMAND_WRITE_SECTOR, &[0x5A; 256], INDEX_PULSE);

        let (mounted, _) = fdc.take(0);
        let mounted = mounted.expect("drive 0 holds the disk");
        assert!(fdc.mounted_image(0).is_none());
        fdc.insert(1, mounted, end, DELAY_CYCLES);

        let image = fdc.mounted_image(1).expect("drive 1 holds the disk");
        let sector = image.find_sector(0, 0, 2, 1).expect("sector 2");
        assert!(sector.data.iter().all(|byte| *byte == 0x5A));
    }

    #[test]
    fn a_force_interrupt_on_an_idle_controller_clears_lost_data() {
        let mut fdc: ByteFdc = controller(two_sector_disk());
        fdc.write_command(COMMAND_READ_SECTOR, INDEX_PULSE);
        let end = run_to_end(&mut fdc);
        assert_ne!(fdc.read_status(end) & STATUS_LOST_DATA, 0);

        fdc.write_command(COMMAND_FORCE_INTERRUPT, end);
        assert_eq!(fdc.read_status(end) & STATUS_LOST_DATA, 0);
    }

    /// Builds a controller with a disk whose ID fields on side 1 hold the head
    /// number A6h and the records F2h to F5h. The registers select the record F2h.
    fn controller_with_unusual_ids() -> ByteFdc {
        let sectors = (0xF2..=0xF5)
            .map(|record| D88Sector {
                head: 0xA6,
                ..sector(0xE2, record, 256)
            })
            .collect();
        let tracks = vec![None, Some(sectors)];
        let disk = D88Disk::from_tracks(String::new(), false, D88MediaType::Disk2D, tracks);
        let mut fdc: ByteFdc = controller(MountedFloppy::new(FloppyImage::from_d88(disk), None));
        fdc.set_side(1, POWER_ON_CYCLE);
        fdc.write_track_register(0xE2, POWER_ON_CYCLE);
        fdc.write_sector_register(0xF2, POWER_ON_CYCLE);
        fdc
    }

    /// Runs a read or write sector command until its transfer starts or the
    /// command ends. Returns whether the transfer started.
    fn finds_sector(fdc: &mut ByteFdc, command: u8) -> bool {
        fdc.write_command(command, INDEX_PULSE);
        run_to_transfer(fdc);
        if !fdc.busy {
            assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
        }
        fdc.busy
    }

    #[test]
    fn only_the_side_compare_flag_checks_the_head_number() {
        for (flags, found) in [
            (0, true),
            (CMD_SIDE_COMPARE, true),
            (CMD_SIDE_COMPARE | CMD_SIDE_NUMBER, false),
        ] {
            let mut fdc = controller_with_unusual_ids();
            let command = COMMAND_READ_SECTOR | flags;
            assert_eq!(finds_sector(&mut fdc, command), found, "{command:02X}");
            if found {
                assert_eq!(fdc.pio_read_buffer, [0xF2; 256]);
            }
        }
    }

    #[test]
    fn a_command_skips_sectors_without_data() {
        let empty = |head, record| D88Sector {
            head,
            ..sector(0, record, 0)
        };
        let mut readable = sector(0, 1, 256);
        readable.data = vec![2; 256];
        let cylinders = vec![vec![empty(1, 1), readable, empty(1, 3)], vec![empty(0, 4)]];
        let controller =
            || -> ByteFdc { controller(disk(D88MediaType::Disk2D, cylinders.clone())) };
        let mut fdc = controller();
        assert!(finds_sector(&mut fdc, COMMAND_READ_SECTOR));
        assert_eq!(fdc.pio_read_buffer, [2; 256]);

        for record in [3, 4] {
            for command in [COMMAND_READ_SECTOR, COMMAND_WRITE_SECTOR] {
                let mut fdc = controller();
                fdc.write_sector_register(record, POWER_ON_CYCLE);
                assert!(!finds_sector(&mut fdc, command));
            }
        }
    }

    #[test]
    fn the_nearby_track_search_respects_the_side_compare_flag() {
        for (flags, found) in [
            (CMD_SIDE_COMPARE | CMD_SIDE_NUMBER, false),
            (CMD_SIDE_COMPARE, true),
        ] {
            let cylinders = vec![Vec::new(), vec![sector(0, 1, 256)]];
            let mut fdc: ByteFdc = controller(disk(D88MediaType::Disk2D, cylinders));
            assert_eq!(finds_sector(&mut fdc, COMMAND_READ_SECTOR | flags), found);
        }
    }

    #[test]
    fn a_write_reaches_a_sector_with_an_unusual_head_number() {
        let mut fdc = controller_with_unusual_ids();
        fdc.write_command(COMMAND_WRITE_SECTOR, INDEX_PULSE);
        run_to_transfer(&mut fdc);
        fdc.on_write_dma_complete(&[0x5A; 256]);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let sector = image.sector_at_index(1, 0).expect("record F2h");
        assert_eq!(sector.data, [0x5A; 256]);
    }

    #[test]
    fn a_disk_is_readable_only_at_its_density() {
        for media_type in [D88MediaType::Disk2HD, D88MediaType::Disk2DD] {
            for density in [MediaDensity::High, MediaDensity::Double] {
                for command in [
                    COMMAND_READ_SECTOR,
                    COMMAND_WRITE_SECTOR,
                    COMMAND_READ_ADDRESS,
                ] {
                    let mounted = disk(media_type, vec![vec![sector(0, 1, 256)]]);
                    let recorded = recorded_density(mounted.image());
                    let mut fdc: BlockFdc = controller(mounted);
                    fdc.set_media_density(density, POWER_ON_CYCLE);
                    let (_, outcome) = run_command(&mut fdc, command, INDEX_PULSE);
                    let transfers = outcome.dma_read.is_some() || outcome.dma_write_len.is_some();
                    assert_eq!(transfers, density == recorded, "{command:02X}");
                    if !transfers {
                        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
                    }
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
        let mut fdc = block_controller();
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
        let mut fdc = block_controller();
        assert!(!fdc.take_drive_access());

        let (end, _) = complete_command(&mut fdc, COMMAND_READ_SECTOR, &[], INDEX_PULSE);
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());

        let (_, track) = complete_command(&mut fdc, COMMAND_READ_TRACK, &[], end);
        assert_eq!(track.map(|bytes| bytes.len()), Some(512));
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    /// Builds a disk whose image file records the sectors 2, 3 and 1 of track 0.
    fn rotated_disk() -> MountedFloppy {
        let sectors = [2, 3, 1].map(|record| sector(0, record, 256)).to_vec();
        disk(D88MediaType::Disk2D, vec![sectors])
    }

    #[test]
    fn read_track_of_a_rotated_track_begins_at_the_index() {
        let mut fdc: BlockFdc = controller(rotated_disk());
        let (_, track) = complete_command(&mut fdc, COMMAND_READ_TRACK, &[], INDEX_PULSE);
        let expected: Vec<u8> = (1..=3).flat_map(|record| [record; 256]).collect();
        assert_eq!(track, Some(expected));
    }

    #[test]
    fn write_sector_and_write_track_record_drive_access() {
        let mut fdc = block_controller();
        let (_, outcome) = run_command(&mut fdc, COMMAND_WRITE_SECTOR, INDEX_PULSE);
        assert_eq!(outcome.dma_write_len, Some(256));
        assert!(!fdc.take_drive_access());
        fdc.on_write_dma_complete(&[0x5A; 256]);
        assert!(fdc.take_drive_access());

        let end = run_to_end(&mut fdc);
        let track = [0x4E, 0xF5, 0xFE, 0x00, 0x00, 0x01, 0x01, 0xF7];
        complete_command(&mut fdc, COMMAND_WRITE_TRACK, &track, end);
        assert!(fdc.take_drive_access());
        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn direct_sector_access_records_drive_access() {
        let mut fdc = block_controller();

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
        let mut fdc = block_controller();
        let (mut now, id) = complete_command(&mut fdc, COMMAND_READ_ADDRESS, &[], INDEX_PULSE);
        assert!(id.is_some());
        fdc.write_data_register(5);
        for command in [0x10, 0x40, COMMAND_RESTORE, 0xD8] {
            (now, _) = complete_command(&mut fdc, command, &[], now);
        }
        fdc.read_status(now);
        let state = fdc.capture_state().expect("capture of the state");
        fdc.restore_state(state, now).expect("restore of the state");
        fdc.flush_all().expect("flush succeeds");
        fdc.eject(0);
        fdc.insert(0, two_sector_disk(), now, DELAY_CYCLES);

        assert!(!fdc.take_drive_access());
    }

    #[test]
    fn read_address_returns_the_next_id_field_of_the_rotating_disk() {
        let cases = [
            (two_sector_disk(), vec![1, 2, 1, 2]),
            (rotated_disk(), vec![1, 2, 3, 1, 2, 3]),
        ];
        for (mounted, records) in cases {
            let mut fdc: BlockFdc = controller(mounted);
            // The head loads and settles ahead of the index pulse.
            let mut now = INDEX_PULSE - 20_000;
            let mut ends = Vec::new();
            for &record in &records {
                let (end, id) = complete_command(&mut fdc, COMMAND_READ_ADDRESS, &[], now);
                let id = id.expect("the track holds ID fields");
                assert_eq!(id[..4], [0, 0, record, 1]);
                ends.push(end);
                now = end;
            }
            let sectors = records.len() / 2;
            for (first, second) in ends.iter().zip(&ends[sectors..]) {
                assert_eq!(second - first, REVOLUTION);
            }
        }
    }

    #[test]
    fn power_on_disk_is_ready_without_a_disk_change() {
        let mut fdc = block_controller();
        fdc.write_drive_control(CONTROL_MOTOR, POWER_ON_CYCLE);

        assert_eq!(fdc.read_status(READY_CYCLE) & STATUS_NOT_READY, 0);
        let drive_status = fdc.read_drive_status(READY_CYCLE);
        assert_ne!(drive_status & DRIVE_STATUS_READY, 0);
        assert_eq!(drive_status & DRIVE_STATUS_DISK_CHANGED, 0);
        assert_eq!(fdc.arrival_cycle(), None);
    }

    #[test]
    fn runtime_swap_empties_the_drive_until_the_arrival() {
        let mut fdc = block_controller();
        fdc.write_drive_control(CONTROL_MOTOR, POWER_ON_CYCLE);

        let edges = fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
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
        let mut fdc = block_controller();
        fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
        let (end, outcome) = run_command(&mut fdc, COMMAND_READ_SECTOR, SWAP_CYCLE);
        assert!(end < ARRIVAL_CYCLE);
        assert!(outcome.dma_read.is_none());
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_NOT_READY);
        assert_eq!(fdc.read_status(end), STATUS_NOT_READY);
    }

    #[test]
    fn command_clears_the_disk_change_only_with_a_present_disk() {
        let mut fdc = block_controller();
        fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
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
        let timing = RotationalTiming::fd179x(FD1155D_DUAL_SPEED);
        let mut fdc = BlockFdc::new(CLOCK_HZ, timing);
        let edges = fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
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
        let mut fdc = block_controller();
        fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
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
        let mut fdc = block_controller();
        fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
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
        let mut fdc = msx_controller();
        assert!(!fdc.take_disk_changed());

        fdc.insert(0, two_sector_disk(), SWAP_CYCLE, DELAY_CYCLES);
        fdc.complete_arrivals(ARRIVAL_CYCLE);
        fdc.write_command(COMMAND_RESTORE, ARRIVAL_CYCLE);
        assert_ne!(
            fdc.read_drive_status(ARRIVAL_CYCLE) & DRIVE_STATUS_DISK_CHANGED,
            0
        );

        assert!(fdc.take_disk_changed());
        assert!(!fdc.take_disk_changed());
    }

    /// Builds the controller of [`msx_controller`] with an enabled interrupt.
    fn index_interrupt_controller() -> Wd17xxFdc<WD17XX_PLATFORM_MSX> {
        let mut fdc = msx_controller();
        fdc.set_irq_enable(true);
        fdc
    }

    #[test]
    fn the_next_command_or_a_reset_ends_the_index_condition() {
        for command in [COMMAND_FORCE_INTERRUPT, CMD_UNKNOWN_FE] {
            let mut fdc = index_interrupt_controller();
            fdc.write_command(COMMAND_INDEX_INTERRUPT, INDEX_PULSE);
            assert!(fdc.next_task_cycle().is_some());
            fdc.write_command(command, INDEX_PULSE + 100);
            assert_eq!(fdc.next_task_cycle(), None);
        }

        let mut fdc = index_interrupt_controller();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, INDEX_PULSE);
        fdc.write_command(COMMAND_RESTORE, INDEX_PULSE + 100);
        let end = INDEX_PULSE + 2 * REVOLUTION;
        assert_eq!(interrupt_cycles(&mut fdc, end).len(), 1);
        assert_eq!(fdc.next_task_cycle(), None);

        fdc.write_command(COMMAND_INDEX_INTERRUPT, end);
        fdc.reset(end);
        assert_eq!(fdc.next_task_cycle(), None);
    }

    #[test]
    fn the_index_condition_needs_a_present_disk() {
        let mut fdc = index_interrupt_controller();
        fdc.eject(0);
        fdc.write_command(COMMAND_INDEX_INTERRUPT, INDEX_PULSE);
        let inserted = INDEX_PULSE + 2 * REVOLUTION;
        assert!(interrupt_cycles(&mut fdc, inserted).is_empty());

        fdc.insert(0, two_sector_disk(), inserted, DELAY_CYCLES);
        fdc.complete_arrivals(inserted + DELAY_CYCLES);
        let pulse = inserted + REVOLUTION;
        assert_eq!(interrupt_cycles(&mut fdc, pulse), [pulse]);
    }

    #[test]
    fn the_immediate_interrupt_leaves_the_index_condition_armed() {
        let first_pulse = INDEX_PULSE + REVOLUTION;
        let mut fdc = index_interrupt_controller();
        fdc.write_command(COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT, INDEX_PULSE);
        assert!(fdc.irq_line());
        fdc.read_status(INDEX_PULSE);
        assert_eq!(interrupt_cycles(&mut fdc, first_pulse), [first_pulse]);

        let mut fdc = block_controller();
        fdc.set_irq_enable(true);
        fdc.write_command(COMMAND_IMMEDIATE_AND_INDEX_INTERRUPT, INDEX_PULSE);
        fdc.select_drive(1, INDEX_PULSE + 10);
        let immediate = INDEX_PULSE + fdc.force_irq_delay_cycles();
        assert_eq!(
            interrupt_cycles(&mut fdc, first_pulse),
            [immediate],
            "the empty drive gives no index pulse"
        );
        fdc.select_drive(0, first_pulse + 1);
        let second_pulse = first_pulse + REVOLUTION;
        assert_eq!(interrupt_cycles(&mut fdc, second_pulse), [second_pulse]);
    }

    #[test]
    fn a_restored_state_keeps_the_index_condition_armed() {
        let mut fdc = index_interrupt_controller();
        fdc.write_command(COMMAND_INDEX_INTERRUPT, INDEX_PULSE);
        let state = fdc.capture_state().expect("capture of the state");

        fdc.write_command(COMMAND_FORCE_INTERRUPT, INDEX_PULSE + 100);
        assert_eq!(fdc.next_task_cycle(), None);
        fdc.restore_state(state, INDEX_PULSE)
            .expect("restore of the state");
        let pulses = [INDEX_PULSE + REVOLUTION, INDEX_PULSE + 2 * REVOLUTION];
        assert_eq!(interrupt_cycles(&mut fdc, pulses[1]), pulses);
    }
}
