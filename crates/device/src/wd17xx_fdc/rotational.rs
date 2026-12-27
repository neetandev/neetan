//! Commands on drives whose disk turns under the head.
//!
//! Each command runs as a chain of steps. A step is due at a drive time or at a
//! spindle position. A stopped spindle and an empty drive give no index pulse,
//! and a search waits in them. A transfer command starts only on a drive that
//! reports ready. The bytes of a data transfer are due at the
//! positions of their cells on the track.
//!
//! A drive with a signal hold gives no index and no read data for a time after
//! a motor start and after a speed change. It also gives none while its motor
//! is off. A search and a wait for the index of a whole track start at the end
//! of the hold. They start again when the signals of the drive change. A data
//! field whose ID field was found and a track that already started continue
//! during a hold. Their bytes keep their spindle positions. The counts of the
//! index pulses include only the pulses that the drive gives.
//!
//! A drive select during a command connects the signals of the new drive. A
//! search starts again when the signals of the two drives start at different
//! times. A wait for the index of a whole track starts again on a drive with a
//! signal hold. A field in progress continues on the new drive. Its next byte
//! keeps its distance to the head.
//!
//! The page numbers refer to the Western Digital FD179X-02 data sheet. The head
//! loads with the first command that needs it. The HLT input is true once the
//! drive settled after the head load and after the last step.

use std::cmp::Ordering;

use super::{
    CMD_MULTI_SECTOR, CMD_VERIFY, CommandType, DRIVE_COUNT, DriveMode, STATUS_CRC_ERROR,
    STATUS_LOST_DATA, STATUS_NOT_READY, STATUS_RECORD_NOT_FOUND, STATUS_SEEK_ERROR,
    STATUS_WRITE_PROTECT, Wd17xxFdc, Wd17xxLatencies, Wd17xxOutcome,
    byte_transfer::WRITE_TRACK_START_WINDOW_BYTES, timing::RotationalTiming,
};
use crate::{
    floppy::d88::{D88Sector, SectorDefect},
    floppy_drive::{
        DriveModel, FloppyDrive, FloppyDriveState, MAX_STATE_TIME_OR_POSITION, MediaDensity,
        POSITION_UNITS_PER_REVOLUTION, Spindle, StepDirection, TrackEncoding,
        disk_access::{
            DiskTrack, DriveWait, PassingId, index_position, recorded_access_mode, recorded_density,
        },
    },
};

/// Duration of the index pulse in nanoseconds.
const INDEX_HOLE_NS: u128 = 2_000_000;

/// Index pulses after which a search ends (pages 1-61 and 1-64).
const SEARCH_INDEX_PULSES: u64 = 5;

/// Index pulses after which Read Address ends its search (page 1-69).
const READ_ADDRESS_INDEX_PULSES: u64 = 6;

/// Index pulses in idle after which the head unloads (page 1-61).
const IDLE_INDEX_PULSES: u64 = 15;

/// Gap bytes between the ID field and the first data request of Write Sector
/// (page 1-65).
const WRITE_REQUEST_GAP_BYTES: u64 = 2;

/// Bytes between the CRC of a written data field and the end of the command
/// (page 1-65).
const WRITE_END_BYTES: u64 = 1;

/// Bytes of the longest field: the largest data size of a D88 sector.
const MAX_FIELD_BYTES: u64 = u16::MAX as u64;

/// Track register at the start of Restore (page 1-62).
const RESTORE_TRACK: u8 = 0xFF;

/// Bytes of an ID field with its CRC.
const ID_FIELD_BYTES: u64 = 6;

/// Type I flag h that loads the head at the start of the command.
const CMD_HEAD_LOAD: u8 = 0x08;
/// Type II and III flag E that delays the head load check.
const CMD_SETTLE_DELAY: u8 = 0x04;
/// Type I flag u of the step commands that updates the track register.
const CMD_UPDATE_TRACK: u8 = CMD_MULTI_SECTOR;

/// Returns the index pulses that pass between two spindle positions.
const fn pulses_between(from: u64, to: u64) -> u64 {
    (to / POSITION_UNITS_PER_REVOLUTION).saturating_sub(from / POSITION_UNITS_PER_REVOLUTION)
}

/// Converts `position` from a spindle at the position `from` to a spindle at the
/// position `to`. The distance to the head stays the same.
const fn position_on_spindle(position: u64, from: u64, to: u64) -> u64 {
    position.saturating_add(to).saturating_sub(from)
}

/// Returns whether a drive has a mode of its own for the 1.44 MB format.
const fn has_high_capacity_mode(model: &DriveModel) -> bool {
    model.high_capacity_revolution_nanoseconds != model.high_density_revolution_nanoseconds
}

/// Returns whether a drive withholds its signals after a motor start and after a
/// speed change.
const fn has_signal_hold(model: &DriveModel) -> bool {
    model.signal_hold_nanoseconds > 0
}

save_state::runtime_state_enum! {
/// Step of the running command that is due next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStep {
    /// No command waits for the drive.
    Idle = 0,
    /// The controller compares the track and sends the next step pulse.
    StepPulse = 1,
    /// The step period after the last pulse ends.
    StepsDone = 2,
    /// The controller checks the head load.
    HeadSettled = 3,
    /// The searched ID field passes the head.
    IdFound = 4,
    /// The last index pulse of an unsuccessful search arrives. A disk access
    /// that waits for a disk or for the motor also holds this step.
    SearchFailed = 5,
    /// The data transfer of the field starts.
    TransferStart = 6,
    /// The field and its CRC passed the head.
    FieldEnd = 7,
    /// The command ends on a drive that was not ready at its start.
    NotReady = 8,
}}

impl CommandStep {
    /// Returns whether a search for an ID field runs.
    fn searches(self) -> bool {
        matches!(self, Self::IdFound | Self::SearchFailed)
    }

    /// Returns whether the step needs a disk in the drive.
    fn needs_disk(self) -> bool {
        self.searches() || self == Self::TransferStart
    }

    /// Returns whether the step needs a field on the track.
    fn needs_field(self) -> bool {
        matches!(self, Self::IdFound | Self::TransferStart | Self::FieldEnd)
    }
}

save_state::runtime_state! {
/// Field of the track that the running command transfers, as spindle positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferField {
    /// Position of the first data request of a write.
    request: u64,
    /// Position of the first byte.
    start: u64,
    /// Position after the last byte.
    end: u64,
    /// Bytes between the start and the end.
    length: u64,
    /// Position at which the record ends.
    record_end: u64,
}}

impl TransferField {
    /// Returns the spindle travel of a number of bytes.
    fn travel(&self, bytes: u64) -> u64 {
        (u128::from(self.end - self.start) * u128::from(bytes) / u128::from(self.length)) as u64
    }

    /// Returns whether the field is in the range of a restored state. It spans
    /// at most one revolution.
    fn within_state_limits(&self) -> bool {
        (1..=MAX_FIELD_BYTES).contains(&self.length)
            && self.start <= self.end
            && self.end - self.start <= POSITION_UNITS_PER_REVOLUTION
            && [self.request, self.end, self.record_end]
                .iter()
                .all(|&position| position <= MAX_STATE_TIME_OR_POSITION)
    }

    /// Converts the positions from a spindle at the position `from` to a spindle
    /// at the position `to`.
    fn change_spindle(&mut self, from: u64, to: u64) {
        for position in [
            &mut self.request,
            &mut self.start,
            &mut self.end,
            &mut self.record_end,
        ] {
            *position = position_on_spindle(*position, from, to);
        }
    }
}

save_state::runtime_state! {
/// Authoritative state of the running command step and of the head load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandAccessState {
    /// Step that runs next.
    step: CommandStep,
    /// Wait that ends when the step is due.
    wait: DriveWait,
    /// Position of the index pulse that ends the running search.
    search_end: u64,
    /// Index of the track with the found ID field.
    found_track: usize,
    /// Slot of the found ID field on its track.
    found_slot: usize,
    /// Whether the last ID field that answered the search has a CRC error.
    id_crc_error: bool,
    /// Index of the nearby track that holds the records of the command, or
    /// `None` while they are on the track under the head.
    nearby_track: Option<usize>,
    /// Whether the command searches a record after its first one.
    follows_record: bool,
    /// Field of the running data transfer.
    field: Option<TransferField>,
    /// Drive whose head the controller loads.
    head_loaded_drive: Option<usize>,
    /// Spindle position up to which the index pulses in idle are counted, or
    /// `None` while a command runs.
    idle_position: Option<u64>,
    /// Counted index pulses in idle, at most [`IDLE_INDEX_PULSES`].
    idle_index_pulses: u64,
}}

impl CommandAccessState {
    /// Returns whether a search for an ID field counts index pulses.
    fn counts_search_pulses(&self) -> bool {
        self.step.searches() && !self.wait.awaits_drive_change()
    }
}

save_state::runtime_state! {
/// Authoritative state of the drives and of the running command step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationalState {
    drives: [FloppyDriveState; DRIVE_COUNT],
    access: CommandAccessState,
}}

/// Physical drives of the controller and the command step that waits for them.
pub(super) struct RotationalEngine {
    timing: RotationalTiming,
    drives: [FloppyDrive; DRIVE_COUNT],
    access: CommandAccessState,
}

impl RotationalEngine {
    /// Creates the drives with stopped spindles.
    pub(super) fn new(timing: RotationalTiming) -> Self {
        Self {
            timing,
            drives: std::array::from_fn(|_| FloppyDrive::stopped(timing.drive)),
            access: CommandAccessState {
                step: CommandStep::Idle,
                wait: DriveWait::at_time(0),
                search_end: 0,
                found_track: 0,
                found_slot: 0,
                id_crc_error: false,
                nearby_track: None,
                follows_record: false,
                field: None,
                head_loaded_drive: None,
                idle_position: None,
                idle_index_pulses: 0,
            },
        }
    }

    /// Captures the runtime state.
    pub(super) fn capture_state(&self) -> RotationalState {
        RotationalState {
            drives: std::array::from_fn(|drive| self.drives[drive].capture_state()),
            access: self.access.clone(),
        }
    }

    /// Validates a runtime state at drive time `now`. `transfers_bytes` tells
    /// whether the controller transfers single bytes from `selected_drive`.
    pub(super) fn validate_state(
        &self,
        state: &RotationalState,
        selected_drive: usize,
        now: u64,
        transfers_bytes: bool,
    ) -> Result<(), save_state::StateValidationError> {
        for (drive, drive_state) in self.drives.iter().zip(&state.drives) {
            drive.validate_state(drive_state)?;
        }
        let access = &state.access;
        let mut drive = self.drives[selected_drive].clone();
        drive.restore_state(state.drives[selected_drive].clone());
        let position = drive.index_count_position(now.min(MAX_STATE_TIME_OR_POSITION));
        let last_search_end = if access.counts_search_pulses() {
            index_position(position, READ_ADDRESS_INDEX_PULSES)
        } else {
            MAX_STATE_TIME_OR_POSITION
        };
        let needs_field = access.step.needs_field() || transfers_bytes;
        if !access.wait.within_state_limits()
            || access.search_end > last_search_end
            || (needs_field && access.field.is_none())
            || access
                .head_loaded_drive
                .is_some_and(|drive| drive >= DRIVE_COUNT)
            || access
                .idle_position
                .is_some_and(|position| position > MAX_STATE_TIME_OR_POSITION)
            || access.idle_index_pulses > IDLE_INDEX_PULSES
            || access
                .field
                .as_ref()
                .is_some_and(|field| !field.within_state_limits())
        {
            return Err(save_state::StateValidationError::new(
                "WD17xx command step is invalid",
            ));
        }
        Ok(())
    }

    /// Restores a validated runtime state.
    pub(super) fn restore_state(&mut self, state: RotationalState) {
        for (drive, drive_state) in self.drives.iter_mut().zip(state.drives) {
            drive.restore_state(drive_state);
        }
        self.access = state.access;
    }

    /// Returns a drive.
    pub(super) fn drive(&self, drive: usize) -> &FloppyDrive {
        &self.drives[drive]
    }

    /// Returns the track index and the slot of the ID field the last search
    /// found.
    pub(super) fn found_sector(&self) -> (usize, usize) {
        (self.access.found_track, self.access.found_slot)
    }

    /// Keeps the track of the found record for the next records of the command.
    pub(super) fn follow_record(&mut self) {
        self.access.follows_record = true;
    }

    /// Ends the running command and the head load at `now`. The Restore after a
    /// reset has a clear h flag (page 1-61).
    pub(super) fn reset(&mut self, now: u64) {
        self.cancel_command();
        self.unload_head(now);
        self.access.idle_position = None;
        self.access.idle_index_pulses = 0;
    }

    /// Ends the wait and the data transfer of the running command.
    pub(super) fn cancel_command(&mut self) {
        self.access.step = CommandStep::Idle;
        self.access.field = None;
        self.access.id_crc_error = false;
        self.access.nearby_track = None;
        self.access.follows_record = false;
    }

    /// Schedules a step at a drive time.
    fn schedule(&mut self, step: CommandStep, time: u64) {
        self.access.step = step;
        self.access.wait = DriveWait::at_time(time);
    }

    /// Schedules a step at the time the spindle of `drive` reaches `position`.
    fn schedule_at_position(&mut self, drive: usize, step: CommandStep, position: u64) {
        self.access.step = step;
        self.access.wait = DriveWait::at_position(self.drives[drive].spindle(), position);
    }

    /// Loads the head of `drive` at `now` unless it is loaded.
    fn load_head(&mut self, drive: usize, now: u64) {
        if self.access.head_loaded_drive != Some(drive) {
            self.unload_head(now);
            self.access.head_loaded_drive = Some(drive);
            self.drives[drive].load_head(now);
        }
    }

    /// Ends the head load at `now`.
    fn unload_head(&mut self, now: u64) {
        if let Some(drive) = self.access.head_loaded_drive.take() {
            self.drives[drive].unload_head(now);
        }
    }

    /// Counts the index pulses that `drive` gave up to `now` since the last
    /// count in idle. The head unloads at pulse [`IDLE_INDEX_PULSES`].
    fn count_idle_pulses(&mut self, drive: usize, now: u64) {
        let Some(counted) = self.access.idle_position else {
            return;
        };
        let floppy_drive = &self.drives[drive];
        let spindle = floppy_drive.spindle();
        let position = spindle.position_at(now);
        let first = match floppy_drive.index_start() {
            Some(start) if start <= now => counted.max(spindle.position_at(start)),
            Some(_) | None => position,
        };
        let missing_pulses = IDLE_INDEX_PULSES - self.access.idle_index_pulses;
        let pulses = pulses_between(first, position);
        if pulses >= missing_pulses {
            let unload_position = index_position(first, missing_pulses);
            let unloaded = spindle.time_at_position(unload_position).unwrap_or(now);
            self.unload_head(unloaded.min(now));
        }
        self.access.idle_index_pulses += pulses.min(missing_pulses);
        self.access.idle_position = Some(position);
    }

    /// Ends the idle time of `drive` at `now`.
    fn release_idle_head(&mut self, drive: usize, now: u64) {
        self.count_idle_pulses(drive, now);
        self.access.idle_position = None;
        self.access.idle_index_pulses = 0;
    }

    /// Converts every position of the access from the drive `from` to the drive
    /// `to` at `now`. The counts of the index pulses continue.
    fn switch_drive(&mut self, from: usize, to: usize, now: u64) {
        self.count_idle_pulses(from, now);
        let [from_position, to_position] =
            [from, to].map(|drive| self.drives[drive].spindle().position_at(now));
        self.access.idle_position = self.access.idle_position.map(|_| to_position);
        if let Some(field) = &mut self.access.field {
            field.change_spindle(from_position, to_position);
        }
        if let Some(position) = &mut self.access.wait.position {
            *position = position_on_spindle(*position, from_position, to_position);
        }
        self.access.wait.follow(self.drives[to].spindle());
        if self.access.counts_search_pulses() {
            let pulses = pulses_between(
                self.drives[from].index_count_position(now),
                self.access.search_end,
            );
            self.access.search_end =
                index_position(self.drives[to].index_count_position(now), pulses);
        }
    }

    /// Switches the common motor line of the drives at `now`. The wait of
    /// `drive` follows its spindle. Returns whether `drive` began a signal hold
    /// or lost its signals.
    fn switch_motor(&mut self, on: bool, drive: usize, now: u64) -> bool {
        self.count_idle_pulses(drive, now);
        let signal_start = self.drives[drive].signal_start();
        for floppy_drive in &mut self.drives {
            if on {
                floppy_drive.start_motor(now);
            } else {
                floppy_drive.stop_motor(now);
            }
        }
        self.access.wait.follow(self.drives[drive].spindle());
        self.drives[drive].signal_start() != signal_start
    }

    /// Selects the speed of each drive for its mode from `now` on. `disks` holds
    /// the density of the disk in each drive. The wait of `drive` follows its
    /// spindle. Returns whether `drive` began a signal hold. Two holds that begin
    /// at the same time also end at the same time. The revolution time tells them
    /// apart.
    fn change_speed(
        &mut self,
        modes: [DriveMode; DRIVE_COUNT],
        disks: [Option<MediaDensity>; DRIVE_COUNT],
        drive: usize,
        now: u64,
    ) -> bool {
        self.count_idle_pulses(drive, now);
        let revolution = self.drives[drive].spindle().revolution_nanoseconds();
        for ((floppy_drive, mode), disk) in self.drives.iter_mut().zip(modes).zip(disks) {
            floppy_drive.select_speed(mode.media_density, mode.access_mode, disk, now);
        }
        let floppy_drive = &self.drives[drive];
        let spindle = floppy_drive.spindle();
        self.access.wait.follow(spindle);
        has_signal_hold(floppy_drive.model())
            && spindle.motor_on()
            && spindle.revolution_nanoseconds() != revolution
    }
}

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// Converts a machine cycle to drive time.
    pub(super) fn drive_time(&self, cycle: u64) -> u64 {
        self.clock.time_at(cycle)
    }

    /// Returns the selected drive.
    fn selected_drive(&self) -> &FloppyDrive {
        self.engine.drive(self.drive_select)
    }

    /// Returns the spindle of the selected drive.
    fn spindle(&self) -> &Spindle {
        self.selected_drive().spindle()
    }

    /// Returns the spindle position of the selected drive.
    fn spindle_position(&self, now: u64) -> u64 {
        self.spindle().position_at(self.drive_time(now))
    }

    /// Returns whether the spindle of the selected drive is powered or still
    /// turns.
    pub(super) fn spindle_turns(&self, now: u64) -> bool {
        self.spindle().turns_at(self.drive_time(now))
    }

    /// Returns the controller latencies at the selected clock.
    fn latencies(&self) -> &Wd17xxLatencies {
        self.engine.timing.latencies(self.clock_density)
    }

    /// Returns the selected recording mode.
    fn encoding(&self) -> TrackEncoding {
        if self.double_density {
            TrackEncoding::Mfm
        } else {
            TrackEncoding::Fm
        }
    }

    /// Returns whether the track 0 sensor of the selected drive is active.
    pub(super) fn track_zero_sensor(&self, now: u64) -> bool {
        self.selected_drive().at_track_zero(self.drive_time(now))
    }

    /// Returns whether the selected drive gives the ready signal, the index and the
    /// read data.
    pub(super) fn gives_signals(&self, now: u64) -> bool {
        self.selected_drive()
            .signal_start()
            .is_some_and(|start| start <= self.drive_time(now))
    }

    /// Returns whether the index sensor of the selected drive sees the open
    /// index hole. It sees none while the drive withholds the index.
    pub(super) fn index_sensor(&self, now: u64) -> bool {
        let angle = u128::from(self.spindle_position(now) % POSITION_UNITS_PER_REVOLUTION);
        let gives_index = self
            .selected_drive()
            .index_start()
            .is_some_and(|start| start <= self.drive_time(now));
        gives_index
            && angle * u128::from(self.spindle().revolution_nanoseconds())
                < INDEX_HOLE_NS * u128::from(POSITION_UNITS_PER_REVOLUTION)
    }

    /// Cycle of the next index pulse that the selected drive gives after `now`,
    /// or `None` when its spindle stops ahead of it or its stopped motor
    /// withholds the signals.
    pub(super) fn next_spindle_index_cycle(&self, now: u64) -> Option<u64> {
        let drive = self.selected_drive();
        drive.signal_start()?;
        let position = index_position(drive.index_count_position(self.drive_time(now)), 1);
        self.spindle()
            .time_at_position(position)
            .map(|time| self.clock.cycle_at(time))
    }

    /// Switches the spindles of the physical drives at cycle `now`.
    pub(super) fn switch_spindles(&mut self, on: bool, now: u64) {
        let time = self.drive_time(now);
        let drive = self.drive_select;
        if self.engine.switch_motor(on, drive, time) {
            self.restart_waiting_access(now);
            self.fail_lost_read(now);
        }
        self.follow_index_pulses(now);
    }

    /// Turns the physical drives from cycle `now` on at the speed of their modes
    /// and their disks.
    pub(super) fn follow_speed_selection(&mut self, now: u64) {
        let time = self.drive_time(now);
        let drive = self.drive_select;
        let modes = self.drive_modes;
        let disks = std::array::from_fn(|drive| {
            self.reachable(drive)
                .map(|mounted| recorded_density(mounted.image()))
        });
        if self.engine.change_speed(modes, disks, drive, time) {
            self.restart_waiting_access(now);
        }
        self.follow_index_pulses(now);
    }

    /// Selects a physical drive at cycle `now`. The running command and the
    /// armed index condition take the signals of this drive. The spindles of
    /// drives without a signal hold turn alike, and a wait for the start of a
    /// track continues on them.
    pub(super) fn switch_selected_drive(&mut self, drive: usize, now: u64) {
        let time = self.drive_time(now);
        let awaits_track_start = self.awaits_track_start(now);
        let previous = std::mem::replace(&mut self.drive_select, drive);
        let engine = &mut self.engine;
        engine.switch_drive(previous, drive, time);
        let signals_differ =
            engine.drive(previous).signal_start() != engine.drive(drive).signal_start();
        if (engine.access.step.searches() && signals_differ)
            || (awaits_track_start && has_signal_hold(engine.drive(drive).model()))
        {
            self.begin_access(now);
        }
        self.follow_index_pulses(now);
    }

    /// Starts a search or a wait for the index of a whole track again after the
    /// selected drive began a signal hold or lost its signals.
    fn restart_waiting_access(&mut self, now: u64) {
        if self.engine.access.step.searches() || self.awaits_track_start(now) {
            self.begin_access(now);
        }
    }

    /// Ends a read whose field is under transfer at cycle `now` when the selected
    /// drive gives no more read data. The model assumes that the CRC of a data or
    /// ID field then fails. READ TRACK checks no CRC and ends with LOST DATA, the
    /// only transfer error in its status.
    fn fail_lost_read(&mut self, now: u64) {
        let transfers_field = matches!(
            self.engine.access.step,
            CommandStep::Idle | CommandStep::TransferStart | CommandStep::FieldEnd
        );
        if !self.busy || !transfers_field || self.selected_drive().signal_start().is_some() {
            return;
        }
        match self.command_type {
            CommandType::ReadSector | CommandType::ReadAddress => {
                self.fail_command(STATUS_CRC_ERROR, now);
            }
            CommandType::ReadTrack => self.fail_command(STATUS_LOST_DATA, now),
            CommandType::Restore
            | CommandType::Seek
            | CommandType::Step
            | CommandType::StepIn
            | CommandType::StepOut
            | CommandType::WriteSector
            | CommandType::WriteTrack
            | CommandType::ForceInterrupt => {}
        }
    }

    /// Returns whether a whole-track command waits for the index pulse that
    /// starts its track.
    fn awaits_track_start(&self, now: u64) -> bool {
        let transfers_track = matches!(
            self.command_type,
            CommandType::ReadTrack | CommandType::WriteTrack
        );
        self.busy
            && transfers_track
            && self
                .engine
                .access
                .field
                .as_ref()
                .is_some_and(|field| field.start > self.spindle_position(now))
    }

    /// Cycle at which the waiting step of the running command is due.
    pub(super) fn step_cycle(&self) -> Option<u64> {
        let access = &self.engine.access;
        if access.step == CommandStep::Idle {
            return None;
        }
        access.wait.due().map(|time| self.clock.cycle_at(time))
    }

    /// Cycle that lies `bytes` byte times after the data request of the current
    /// byte, or `None` when the spindle stops ahead of it or the disk access
    /// waits for the drive.
    pub(super) fn data_request_cycle(&self, bytes: u64) -> Option<u64> {
        let access = &self.engine.access;
        if access.step.searches() {
            return None;
        }
        let field = access.field.as_ref()?;
        let position = if self.pio_read_active() {
            field.start + field.travel(self.pio_read_index as u64 + 1 + bytes)
        } else if self.pio_write_accum.is_empty() {
            field.request + field.travel(bytes)
        } else {
            field.start + field.travel(self.pio_write_accum.len() as u64 - 1 + bytes)
        };
        self.spindle()
            .time_at_position(position)
            .map(|time| self.clock.cycle_at(time))
    }

    /// Returns the bytes of the field under transfer.
    pub(super) fn field_length(&self) -> Option<usize> {
        let field = self.engine.access.field.as_ref()?;
        Some(field.length as usize)
    }

    /// Ends the wait of the command and records the spindle position at which the
    /// controller turned idle. An idle controller keeps its position.
    pub(super) fn note_idle(&mut self, now: u64) {
        let position = self.spindle_position(now);
        let access = &mut self.engine.access;
        access.step = CommandStep::Idle;
        access.idle_position = access.idle_position.or(Some(position));
    }

    /// Starts the command in the command register at cycle `now`.
    pub(super) fn start_command(&mut self, now: u64) {
        let time = self.drive_time(now);
        let drive = self.drive_select;
        let command = self.command;
        let latencies = *self.latencies();
        let status_delay = latencies.status_nanoseconds(self.encoding());
        self.engine.release_idle_head(drive, time);
        if self.command_type.is_type1() {
            if self.command_type == CommandType::Restore {
                self.track_reg = RESTORE_TRACK;
                self.data_reg = 0;
            }
            let pulses = self
                .step_direction()
                .is_some_and(|direction| !self.stops_at_track_zero(direction, now));
            let delay = if pulses {
                latencies.direction_setup_nanoseconds
            } else {
                status_delay
            };
            let engine = &mut self.engine;
            if command & CMD_HEAD_LOAD != 0 {
                engine.load_head(drive, time);
            } else if command & CMD_VERIFY == 0 {
                engine.unload_head(time);
            }
            engine.schedule(CommandStep::StepPulse, time + delay);
            return;
        }
        let ready = self.drive_ready(now);
        let engine = &mut self.engine;
        if !ready {
            engine.schedule(CommandStep::NotReady, time + status_delay);
            return;
        }
        engine.load_head(drive, time);
        let delay = if command & CMD_SETTLE_DELAY != 0 {
            latencies.settle_nanoseconds
        } else {
            status_delay
        };
        engine.schedule(CommandStep::HeadSettled, time + delay);
    }

    /// Returns the direction of the next step of the running Type I command, or
    /// `None` when the track register holds the target track.
    fn step_direction(&self) -> Option<StepDirection> {
        match self.command_type {
            CommandType::StepIn => Some(StepDirection::Inward),
            CommandType::StepOut => Some(StepDirection::Outward),
            CommandType::Step if self.last_step_dir > 0 => Some(StepDirection::Inward),
            CommandType::Step => Some(StepDirection::Outward),
            _ => match self.data_reg.cmp(&self.track_reg) {
                Ordering::Greater => Some(StepDirection::Inward),
                Ordering::Equal => None,
                Ordering::Less => Some(StepDirection::Outward),
            },
        }
    }

    /// Returns whether the track 0 sensor ends a Type I command that steps in
    /// `direction`.
    fn stops_at_track_zero(&self, direction: StepDirection, now: u64) -> bool {
        direction == StepDirection::Outward && self.track_zero_sensor(now)
    }

    /// Runs the step that is due at cycle `now`. The returned outcome holds the
    /// block transfer of a machine that transfers blocks.
    pub(super) fn run_step(&mut self, now: u64) -> Wd17xxOutcome {
        let access = &mut self.engine.access;
        let step = access.step;
        access.step = CommandStep::Idle;
        match step {
            CommandStep::Idle => {}
            CommandStep::NotReady => self.fail_command(STATUS_NOT_READY, now),
            CommandStep::StepPulse => self.send_step_pulse(now),
            CommandStep::StepsDone => self.finish_steps(now),
            CommandStep::HeadSettled => self.check_head(now),
            CommandStep::IdFound => self.accept_id(now),
            CommandStep::SearchFailed => self.fail_search(now),
            CommandStep::TransferStart => return self.start_transfer(now),
            CommandStep::FieldEnd => self.complete_record(now),
        }
        Wd17xxOutcome::default()
    }

    /// Ends the command with error bits. LOST DATA of an earlier record stays
    /// set.
    fn fail_command(&mut self, error_bits: u8, now: u64) {
        self.complete_error(error_bits | (self.status & STATUS_LOST_DATA), now);
    }

    /// Ends the command after a search without a matching ID field. The CRC error
    /// of an ID field that answered the search is reported (pages 1-63 and 1-64).
    fn fail_search(&mut self, now: u64) {
        let not_found = if self.command_type.is_type1() {
            STATUS_SEEK_ERROR
        } else {
            STATUS_RECORD_NOT_FOUND
        };
        self.fail_command(not_found | self.id_crc_status(), now);
    }

    /// Returns the CRC error bit of the last ID field that answered the search.
    fn id_crc_status(&self) -> u8 {
        u8::from(self.engine.access.id_crc_error) * STATUS_CRC_ERROR
    }

    /// Runs one turn of the step loop (page 1-62): it compares the track register
    /// with the data register, counts the track register and sends a step pulse.
    fn send_step_pulse(&mut self, now: u64) {
        let Some(direction) = self.step_direction() else {
            self.finish_steps(now);
            return;
        };
        self.last_step_dir = match direction {
            StepDirection::Inward => 1,
            StepDirection::Outward => -1,
        };
        let seeks = matches!(self.command_type, CommandType::Restore | CommandType::Seek);
        if seeks || self.command & CMD_UPDATE_TRACK != 0 {
            self.track_reg = match direction {
                StepDirection::Inward => self.track_reg.wrapping_add(1),
                StepDirection::Outward => self.track_reg.wrapping_sub(1),
            };
        }
        if self.stops_at_track_zero(direction, now) {
            self.track_reg = 0;
            self.finish_steps(now);
            return;
        }
        let time = self.drive_time(now);
        let drive = self.drive_select;
        self.engine.drives[drive].step_pulse(time, direction);
        let step = if seeks {
            CommandStep::StepPulse
        } else {
            CommandStep::StepsDone
        };
        let period = self.latencies().step_period_nanoseconds[usize::from(self.command & 0x03)];
        self.engine.schedule(step, time + period);
    }

    /// Ends the stepping of a Type I command and starts the verify.
    fn finish_steps(&mut self, now: u64) {
        if self.command & CMD_VERIFY == 0 {
            self.finish_type1(now);
            return;
        }
        let time = self.drive_time(now);
        let settle = self.latencies().settle_nanoseconds;
        let drive = self.drive_select;
        let engine = &mut self.engine;
        engine.load_head(drive, time);
        engine.schedule(CommandStep::HeadSettled, time + settle);
    }

    /// Waits for the HLT input and starts the disk access.
    fn check_head(&mut self, now: u64) {
        let readable = self.selected_drive().readable_at();
        if readable > self.drive_time(now) {
            self.engine.schedule(CommandStep::HeadSettled, readable);
        } else {
            self.begin_access(now);
        }
    }

    /// Starts the disk access of the running command with the head on the disk.
    /// The access starts at the end of a signal hold. It waits while the drive
    /// is empty or its stopped motor withholds the signals.
    pub(super) fn begin_access(&mut self, now: u64) {
        let writes = matches!(
            self.command_type,
            CommandType::WriteSector | CommandType::WriteTrack
        );
        if writes && self.drive_write_protected(self.drive_select) {
            self.fail_command(STATUS_WRITE_PROTECT, now);
            return;
        }
        let signal_start = self.selected_drive().signal_start();
        if !self.disk_present() || signal_start.is_none() {
            self.await_drive_change();
            return;
        }
        let position = self
            .selected_drive()
            .index_count_position(self.drive_time(now));
        match self.command_type {
            CommandType::ReadTrack | CommandType::WriteTrack => self.begin_track(position),
            CommandType::Restore
            | CommandType::Seek
            | CommandType::Step
            | CommandType::StepIn
            | CommandType::StepOut
            | CommandType::ReadSector
            | CommandType::WriteSector
            | CommandType::ReadAddress
            | CommandType::ForceInterrupt => self.begin_search(position),
        }
    }

    /// Schedules the transfer of a whole track from index pulse to index pulse
    /// after `position`. A write that already requested its data keeps the
    /// received data and takes the new place of the track.
    fn begin_track(&mut self, position: u64) {
        let drive = self.selected_drive();
        let bytes_per_second = drive.bytes_per_second(self.clock_density, self.encoding());
        let spindle = drive.spindle();
        let first_byte = if self.command_type == CommandType::WriteTrack {
            let window = WRITE_TRACK_START_WINDOW_BYTES as u32;
            position + spindle.cell_position(window, bytes_per_second)
        } else {
            position
        };
        let start = index_position(first_byte, 1);
        let end = start + POSITION_UNITS_PER_REVOLUTION;
        let field = TransferField {
            request: position,
            start,
            end,
            length: self.track_length(),
            record_end: end,
        };
        let length = field.length as usize;
        self.engine.access.field = Some(field);
        if self.pio_write_active() {
            self.engine.access.step = CommandStep::Idle;
            self.pio_write_expected = length;
        } else {
            self.schedule_transfer();
        }
    }

    /// Returns the bytes of one revolution at the selected data rate.
    fn track_length(&self) -> u64 {
        let drive = self.selected_drive();
        let bytes_per_second = drive.bytes_per_second(self.clock_density, self.encoding());
        u64::from(drive.spindle().cells_per_revolution(bytes_per_second))
    }

    /// Gives a whole track that waits for its index at cycle `now` the length of
    /// the selected data rate. The track keeps its place on the disk.
    fn follow_data_rate(&mut self, now: u64) {
        if !self.awaits_track_start(now) {
            return;
        }
        let length = self.track_length();
        if let Some(field) = &mut self.engine.access.field {
            field.length = length;
        }
        if self.pio_write_active() {
            self.pio_write_expected = length as usize;
        }
    }

    /// Schedules the start of the data transfer of the field. A machine that
    /// transfers blocks gets the block of a read at the end of the field and
    /// writes its block at the start.
    fn schedule_transfer(&mut self) {
        let writes = matches!(
            self.command_type,
            CommandType::WriteSector | CommandType::WriteTrack
        );
        let drive = self.drive_select;
        let engine = &mut self.engine;
        let Some(field) = &engine.access.field else {
            return;
        };
        let position = match (Self::TRANSFERS_BLOCKS, writes) {
            (true, false) => field.end,
            (false, true) => field.request,
            (true, true) | (false, false) => field.start,
        };
        engine.schedule_at_position(drive, CommandStep::TransferStart, position);
    }

    /// Starts the data transfer of the running command.
    fn start_transfer(&mut self, now: u64) -> Wd17xxOutcome {
        match self.command_type {
            CommandType::ReadSector => self.start_read_sector(now),
            CommandType::WriteSector => self.start_write_sector(now),
            CommandType::ReadAddress => {
                self.transfer_result_status = self.id_crc_status();
                self.start_read_address(now)
            }
            CommandType::ReadTrack => self.start_read_track(now),
            CommandType::WriteTrack => self.start_write_track(now),
            CommandType::Restore
            | CommandType::Seek
            | CommandType::Step
            | CommandType::StepIn
            | CommandType::StepOut
            | CommandType::ForceInterrupt => Wd17xxOutcome::default(),
        }
    }

    /// Schedules the end of the record after its last byte was transferred.
    pub(super) fn await_record_end(&mut self) {
        let drive = self.drive_select;
        let engine = &mut self.engine;
        if let Some(field) = &engine.access.field {
            let record_end = field.record_end;
            engine.schedule_at_position(drive, CommandStep::FieldEnd, record_end);
        }
    }

    /// Starts a search at `position` that ends after [`SEARCH_INDEX_PULSES`] or
    /// [`READ_ADDRESS_INDEX_PULSES`].
    fn begin_search(&mut self, position: u64) {
        let pulses = if self.command_type == CommandType::ReadAddress {
            READ_ADDRESS_INDEX_PULSES
        } else {
            SEARCH_INDEX_PULSES
        };
        self.engine.access.search_end = index_position(position, pulses);
        self.search_track(position);
    }

    /// Continues a waiting disk access at cycle `now` with the present
    /// registers, drive, side, density and disk. The count of the index pulses
    /// goes on. A disk that arrives starts the access again.
    pub(super) fn continue_access(&mut self, now: u64) {
        self.follow_data_rate(now);
        let step = self.engine.access.step;
        if !step.needs_disk() {
            return;
        }
        if !self.disk_present() {
            self.await_drive_change();
        } else if self.engine.access.wait.awaits_drive_change() {
            self.begin_access(now);
        } else if step.searches() {
            let time = self.drive_time(now);
            self.search_track(self.selected_drive().index_count_position(time));
        }
    }

    /// Makes a waiting disk access wait for a disk while the selected drive is
    /// empty.
    pub(super) fn hold_without_disk(&mut self) {
        if self.engine.access.step.needs_disk() && !self.disk_present() {
            self.await_drive_change();
        }
    }

    /// Makes the disk access wait for a disk or for a motor start. The index
    /// sensor gives no pulses until then.
    fn await_drive_change(&mut self) {
        let access = &mut self.engine.access;
        access.step = CommandStep::SearchFailed;
        access.wait = DriveWait::for_drive_change();
    }

    /// Tests the ID fields that pass after `position` and schedules the first one
    /// that the command accepts, or the end of the search. A dump can store a
    /// logical track at another track index. The search of the first record then
    /// selects this track for the whole command. An ID field on it also needs the
    /// selected side as the head number. The head reads no ID field of a track
    /// with another density or another access mode than the selected one. The
    /// density of the drives and of the controller clock both count. The access
    /// mode counts only for a drive with a mode for the 1.44 MB format.
    fn search_track(&mut self, position: u64) {
        let drive_select = self.drive_select;
        let Some(image) = self.reachable(drive_select).map(|mounted| mounted.image()) else {
            self.await_drive_change();
            return;
        };
        let sector_command = matches!(
            self.command_type,
            CommandType::ReadSector | CommandType::WriteSector
        );
        let track_under_head = self.track_index();
        let nearby_track = if self.engine.access.follows_record {
            self.engine.access.nearby_track
        } else if sector_command {
            self.find_command_sector()
                .map(|(track, _)| track)
                .filter(|&track| track != track_under_head)
        } else {
            None
        };
        let track_index = nearby_track.unwrap_or(track_under_head);
        let drive = self.selected_drive();
        let end = self.engine.access.search_end;
        let mode = self.drive_mode();
        let fits_access_mode = !has_high_capacity_mode(drive.model())
            || recorded_access_mode(image, track_index) == mode.access_mode;
        let recorded = recorded_density(image);
        let fits_density = recorded == mode.media_density && recorded == self.clock_density;
        let track = if fits_density && fits_access_mode {
            DiskTrack::new(image, track_index, None, drive, recorded)
        } else {
            None
        };
        let mut id_crc_error = false;
        let found = track.as_ref().and_then(|track| {
            track.find_id(drive.spindle(), position, end, |passing| {
                (nearby_track.is_none() || passing.sector.head == self.side)
                    && self.accepts_id(passing.sector, &mut id_crc_error)
            })
        });
        let Some(found) = found else {
            let engine = &mut self.engine;
            engine.access.id_crc_error = id_crc_error;
            engine.schedule_at_position(drive_select, CommandStep::SearchFailed, end);
            return;
        };
        let found_slot = found.slot;
        let id_position = if self.command_type == CommandType::ReadAddress {
            found.id_field
        } else {
            found.id_end
        };
        let field = self.found_field(&found);
        let engine = &mut self.engine;
        engine.access.found_track = track_index;
        engine.access.found_slot = found_slot;
        engine.access.nearby_track = nearby_track;
        engine.access.id_crc_error = id_crc_error;
        engine.access.field = Some(field);
        engine.schedule_at_position(drive_select, CommandStep::IdFound, id_position);
    }

    /// Returns the field that the running command transfers after the ID field
    /// `found`.
    fn found_field(&self, found: &PassingId<'_>) -> TransferField {
        if self.command_type == CommandType::ReadAddress {
            return TransferField {
                request: found.id_field,
                start: found.id_field,
                end: found.id_end,
                length: ID_FIELD_BYTES,
                record_end: found.id_end,
            };
        }
        let mut field = TransferField {
            request: found.id_end,
            start: found.data_start,
            end: found.data_end,
            length: found.sector.data.len().max(1) as u64,
            record_end: found.crc_end,
        };
        if self.command_type == CommandType::WriteSector {
            field.request += field.travel(WRITE_REQUEST_GAP_BYTES);
            field.record_end += field.travel(WRITE_END_BYTES);
        }
        field
    }

    /// Returns whether the command accepts the ID field of a sector that passes
    /// the head (pages 1-63, 1-64 and 1-69). An ID field that answers the search
    /// sets or clears `crc_error`. A read continues the search after an ID field
    /// without a data address mark.
    fn accepts_id(&self, sector: &D88Sector, crc_error: &mut bool) -> bool {
        let defect = sector.defect();
        if sector.recorded_in_mfm() != self.double_density
            || defect == SectorDefect::NoIdAddressMark
        {
            return false;
        }
        let answers = match self.command_type {
            CommandType::ReadAddress => true,
            CommandType::ReadSector | CommandType::WriteSector => self.id_matches(sector),
            _ => sector.cylinder == self.track_reg,
        };
        if !answers {
            return false;
        }
        *crc_error = defect == SectorDefect::IdCrcError;
        match self.command_type {
            CommandType::ReadAddress => true,
            CommandType::ReadSector => !*crc_error && defect != SectorDefect::NoDataAddressMark,
            _ => !*crc_error,
        }
    }

    /// Acts on the found ID field: it ends the verify or schedules the data
    /// transfer.
    fn accept_id(&mut self, now: u64) {
        if self.command_type.is_type1() {
            self.finish_type1(now);
        } else {
            self.schedule_transfer();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            STATUS_BUSY, STATUS_INDEX,
            test_support::{
                self, BYTE, BlockFdc, ByteFdc, CLOCK_HZ, INDEX_PULSE, REVOLUTION, disk,
                interrupt_cycles, run_to_end, run_to_transfer, sector,
            },
        },
        *,
    };
    use crate::{
        floppy::{
            FloppyImage, MountedFloppy,
            d88::{
                D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
                D88_STATUS_NO_ID_ADDRESS_MARK, D88Disk, D88MediaType,
            },
        },
        floppy_drive::{FD235HG, FD1155D, FD1155D_DUAL_SPEED, disk_access::AccessMode},
    };

    /// Machine cycles of one revolution at 360 rpm.
    const HIGH_DENSITY_REVOLUTION: u64 = 166_666;
    /// Cycle of an index pulse at 360 rpm after the signal hold. The spin-up of
    /// 10 ms turns the disk as far as 5 ms at full speed.
    const HIGH_DENSITY_INDEX_PULSE: u64 = 5_000 + 3 * HIGH_DENSITY_REVOLUTION;
    /// FD1155D with two speeds that gives its signals at all times.
    const DRIVE_WITHOUT_HOLD: DriveModel = DriveModel {
        signal_hold_nanoseconds: 0,
        ..FD1155D_DUAL_SPEED
    };
    /// Cell after the ID field of the first record: gap 4a, sync, index mark
    /// and gap 1, then sync, mark, ID and CRC.
    const ID_END_CELL: u64 = 80 + 12 + 4 + 50 + 12 + 4 + 4 + 2;
    /// First cell of the data field of the first record, after gap 2, sync and
    /// the data mark.
    const DATA_FIELD_CELL: u64 = ID_END_CELL + 22 + 12 + 4;

    /// Builds a controller with a running motor and a 2D disk in drive 0.
    fn controller(cylinders: Vec<Vec<D88Sector>>) -> ByteFdc {
        test_support::controller(disk(D88MediaType::Disk2D, cylinders))
    }

    /// Builds the controller of [`controller`] with one 256-byte sector.
    fn controller_with_sector() -> ByteFdc {
        controller(vec![vec![sector(0, 1, 256)]])
    }

    /// Builds the controller of [`controller_with_sector`] with drives that give
    /// their signals at all times.
    fn controller_without_hold() -> ByteFdc {
        let mounted = disk(D88MediaType::Disk2D, vec![vec![sector(0, 1, 256)]]);
        test_support::controller_with_drive(DRIVE_WITHOUT_HOLD, mounted)
    }

    /// Runs the tasks that are due up to cycle `end`.
    fn run_until(fdc: &mut ByteFdc, end: u64) {
        while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= end) {
            fdc.run_task(cycle);
        }
    }

    #[test]
    fn a_seek_steps_at_the_rate_of_the_command() {
        for (rate, period) in [(0, 6_000), (1, 12_000), (2, 20_000), (3, 30_000)] {
            let mut fdc = controller_with_sector();
            fdc.write_data_register(3);
            fdc.write_command(0x10 | rate, INDEX_PULSE);
            assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + 24 + 3 * period);
            assert_eq!(fdc.track_reg, 3);
            assert_eq!(fdc.selected_drive().resting_cylinder(), 3);
        }
    }

    #[test]
    fn a_seek_reads_its_target_before_each_step_pulse() {
        let mut fdc = controller_with_sector();
        fdc.write_data_register(5);
        fdc.write_command(0x10, INDEX_PULSE);
        run_until(&mut fdc, INDEX_PULSE + 24);
        fdc.write_data_register(2);
        assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + 24 + 2 * 6_000);
        assert_eq!(fdc.selected_drive().resting_cylinder(), 2);
    }

    #[test]
    fn a_verify_settles_the_head_and_finds_the_id_field() {
        let mut fdc = controller(vec![vec![sector(0, 1, 256)], vec![sector(1, 1, 256)]]);
        fdc.write_data_register(1);
        fdc.write_command(0x14, INDEX_PULSE);
        let stepped = INDEX_PULSE + 24 + 6_000;
        run_until(&mut fdc, stepped);
        assert_eq!(fdc.next_task_cycle(), Some(stepped + 30_000));
        let id_end = INDEX_PULSE + REVOLUTION + ID_END_CELL * BYTE;
        assert_eq!(run_to_end(&mut fdc), id_end);
        assert_eq!(fdc.status, 0);
    }

    #[test]
    fn a_read_follows_the_sector_under_the_head() {
        let mut fdc = controller_with_sector();
        fdc.write_sector_register(1, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let data_start = INDEX_PULSE + REVOLUTION + DATA_FIELD_CELL * BYTE;
        assert_eq!(run_to_transfer(&mut fdc), data_start);
        for byte in 1..=256 {
            let request = data_start + byte * BYTE;
            assert_eq!(fdc.next_drq_cycle(), Some(request));
            assert_eq!(fdc.read_data_pio(request), 1);
        }
        assert!(fdc.busy);
        assert_eq!(run_to_end(&mut fdc), data_start + 258 * BYTE);
        assert_eq!(fdc.status, 0);
    }

    #[test]
    fn a_write_requests_its_first_byte_in_the_gap_ahead_of_the_data_field() {
        let mut fdc = controller_with_sector();
        fdc.write_sector_register(1, 0);
        fdc.write_command(0xA0, INDEX_PULSE);
        let track_start = INDEX_PULSE + REVOLUTION;
        let request = track_start + (ID_END_CELL + 2) * BYTE;
        assert_eq!(run_to_transfer(&mut fdc), request);
        assert_eq!(fdc.next_drq_cycle(), Some(request));
        assert_eq!(fdc.next_task_cycle(), Some(request + 8 * BYTE));

        fdc.write_data_pio(0xAA, request);
        let data_start = track_start + DATA_FIELD_CELL * BYTE;
        assert_eq!(fdc.next_drq_cycle(), Some(data_start));
        assert_eq!(run_to_end(&mut fdc), data_start + 259 * BYTE);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let written = image.sector_at_index(0, 0).expect("the sector exists");
        assert_eq!(written.data[0], 0xAA);
        assert!(written.data[1..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn write_track_records_one_revolution_from_the_index_pulse() {
        let mut fdc = controller_with_sector();
        fdc.write_command(0xF0, INDEX_PULSE);
        let request = run_to_transfer(&mut fdc);
        assert!(request < INDEX_PULSE + REVOLUTION);
        fdc.write_data_pio(0x4E, request);
        assert_eq!(fdc.next_drq_cycle(), Some(INDEX_PULSE + REVOLUTION));
        assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + 2 * REVOLUTION);
    }

    #[test]
    fn a_failed_search_ends_after_the_index_pulses_of_the_command() {
        let cases = [
            (0x80, 5, STATUS_RECORD_NOT_FOUND),
            (0xC0, 6, STATUS_RECORD_NOT_FOUND),
            (0x04, 5, STATUS_SEEK_ERROR),
        ];
        for (command, pulses, error) in cases {
            let mut fdc = controller(vec![Vec::new()]);
            fdc.write_sector_register(1, 0);
            fdc.write_command(command, INDEX_PULSE + 1);
            assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + pulses * REVOLUTION);
            assert_eq!(fdc.status, error);
        }
    }

    #[test]
    fn a_wrong_recording_mode_or_density_hides_the_id_fields() {
        let selections = [
            (false, MediaDensity::Double, INDEX_PULSE + 6 * REVOLUTION),
            (
                true,
                MediaDensity::High,
                HIGH_DENSITY_INDEX_PULSE + 6 * HIGH_DENSITY_REVOLUTION,
            ),
        ];
        for (double_density, media_density, search_end) in selections {
            let mut fdc = controller_with_sector();
            fdc.set_double_density(double_density, 0);
            fdc.set_media_density(media_density, 0);
            fdc.write_command(0xC0, INDEX_PULSE + 1);
            assert_eq!(run_to_end(&mut fdc), search_end);
            assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
        }
    }

    #[test]
    fn a_register_write_changes_the_running_search() {
        let mut fdc = controller_with_sector();
        fdc.write_sector_register(9, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let searching = INDEX_PULSE + 20_000;
        run_until(&mut fdc, searching);
        fdc.write_sector_register(1, searching);
        assert_eq!(
            run_to_transfer(&mut fdc),
            INDEX_PULSE + REVOLUTION + DATA_FIELD_CELL * BYTE
        );
    }

    #[test]
    fn a_command_on_a_stopped_disk_ends_with_not_ready() {
        for command in [0x80, 0xA0, 0xC0, 0xE0, 0xF0] {
            let mut fdc = controller_without_hold();
            fdc.set_motor(false, INDEX_PULSE);
            let coasting = INDEX_PULSE + 1_003_000;
            assert_eq!(fdc.read_status(coasting) & STATUS_NOT_READY, 0);
            let stopped = INDEX_PULSE + 1_004_000;
            fdc.write_command(command, stopped);
            assert_eq!(run_to_end(&mut fdc), stopped + 28);
            assert_eq!(fdc.read_status(stopped + 28), STATUS_NOT_READY);
        }
    }

    #[test]
    fn a_running_search_waits_while_the_spindle_stops() {
        let mut fdc = controller_with_sector();
        fdc.write_sector_register(9, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        run_until(&mut fdc, INDEX_PULSE + 20_000);
        fdc.set_motor(false, INDEX_PULSE + 20_000);
        let stopped = INDEX_PULSE + 2_000_000;
        run_until(&mut fdc, stopped);
        assert_eq!(fdc.next_task_cycle(), None);
        assert_eq!(fdc.read_status(stopped), STATUS_BUSY | STATUS_NOT_READY);

        fdc.set_motor(true, stopped);
        assert!(run_to_end(&mut fdc) > stopped);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);
    }

    #[test]
    fn the_search_takes_the_next_of_two_equal_id_fields() {
        let mut single_density = sector(0, 1, 256);
        single_density.mfm_flag = 0x40;
        single_density.data = vec![0xFD; 256];
        let mut second = sector(0, 1, 256);
        second.data = vec![0xAA; 256];
        let sectors = vec![sector(0, 1, 256), single_density, second, sector(0, 2, 256)];
        let cases = [(INDEX_PULSE, 0xAA), (INDEX_PULSE + REVOLUTION / 2, 1)];
        for (start, expected) in cases {
            let mut fdc = controller(vec![sectors.clone()]);
            fdc.write_sector_register(1, 0);
            fdc.write_command(0x80, start);
            while fdc.engine.access.step != CommandStep::TransferStart {
                let cycle = fdc.next_task_cycle().expect("the search is scheduled");
                fdc.run_task(cycle);
            }
            fdc.write_sector_register(2, start);
            fdc.set_side(1, start);
            run_to_transfer(&mut fdc);
            let request = fdc.next_drq_cycle().expect("the transfer runs");
            assert_eq!(fdc.read_data_pio(request), expected);
        }
    }

    #[test]
    fn a_multi_sector_read_searches_past_the_last_record() {
        let mut fdc = controller(vec![vec![sector(0, 1, 256), sector(0, 2, 256)]]);
        fdc.write_sector_register(1, 0);
        fdc.write_command(0x90, INDEX_PULSE);
        let mut bytes = 0;
        while fdc.busy {
            let cycle = fdc.next_task_cycle().expect("the command is scheduled");
            let state = fdc.capture_state().expect("capture of the state");
            fdc.restore_state(state, cycle).expect("the state is valid");
            match fdc.next_drq_cycle().filter(|&request| request < cycle) {
                Some(request) if bytes > 0 => {
                    fdc.read_data_pio(request);
                    bytes += 1;
                }
                _ => {
                    bytes += usize::from(fdc.next_drq_cycle().is_some());
                    fdc.run_task(cycle);
                }
            }
            if !fdc.busy {
                assert_eq!(cycle, INDEX_PULSE + 6 * REVOLUTION);
            }
        }
        assert_eq!(bytes, 512);
        assert_eq!(fdc.sector_reg, 3);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND | STATUS_LOST_DATA);
    }

    #[test]
    fn a_multi_sector_read_stays_on_the_track_of_its_first_record() {
        let first = sector(0, 1, 256);
        let second = sector(0, 2, 256);
        let third = sector(0, 3, 256);
        let cases = [
            (vec![vec![first.clone()], vec![second.clone()]], 2),
            (vec![Vec::new(), vec![first, second], vec![third]], 3),
        ];
        for (cylinders, missing_record) in cases {
            let mut fdc = controller(cylinders);
            fdc.write_sector_register(1, 0);
            fdc.write_command(0x90, INDEX_PULSE);
            assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + 6 * REVOLUTION);
            assert_eq!(fdc.sector_reg, missing_record);
            assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND | STATUS_LOST_DATA);
        }
    }

    #[test]
    fn a_defective_id_or_data_mark_ends_as_the_flow_charts_show() {
        let cases = [
            (
                0x80,
                D88_STATUS_ID_CRC_ERROR,
                STATUS_RECORD_NOT_FOUND | STATUS_CRC_ERROR,
            ),
            (
                0xA0,
                D88_STATUS_ID_CRC_ERROR,
                STATUS_RECORD_NOT_FOUND | STATUS_CRC_ERROR,
            ),
            (
                0x04,
                D88_STATUS_ID_CRC_ERROR,
                STATUS_SEEK_ERROR | STATUS_CRC_ERROR,
            ),
            (
                0x80,
                D88_STATUS_NO_DATA_ADDRESS_MARK,
                STATUS_RECORD_NOT_FOUND,
            ),
            (0xC0, D88_STATUS_NO_ID_ADDRESS_MARK, STATUS_RECORD_NOT_FOUND),
        ];
        for (command, defect, expected) in cases {
            let mut defective = sector(0, 1, 256);
            defective.status = defect;
            let mut fdc = controller(vec![vec![defective]]);
            fdc.write_sector_register(1, 0);
            fdc.write_command(command, INDEX_PULSE + 1);
            let pulses = if command == 0xC0 { 6 } else { 5 };
            assert_eq!(run_to_end(&mut fdc), INDEX_PULSE + pulses * REVOLUTION);
            assert_eq!(fdc.status, expected);
        }

        let mut defective = sector(0, 1, 256);
        defective.status = D88_STATUS_ID_CRC_ERROR;
        let mut fdc = controller(vec![vec![defective]]);
        fdc.write_command(0xC0, INDEX_PULSE);
        run_to_transfer(&mut fdc);
        while let Some(request) = fdc.next_drq_cycle() {
            fdc.read_data_pio(request);
        }
        run_to_end(&mut fdc);
        assert_eq!(fdc.status, STATUS_CRC_ERROR);
    }

    #[test]
    fn the_step_loop_counts_the_track_register() {
        let mut now = INDEX_PULSE;
        // Runs a Type I command and returns the track register and the cylinder.
        let mut step = |fdc: &mut ByteFdc, command: u8| -> (u8, u8) {
            fdc.write_command(command, now);
            now = run_to_end(fdc);
            (fdc.track_reg, fdc.selected_drive().resting_cylinder())
        };
        let mut fdc = controller_with_sector();
        assert_eq!(step(&mut fdc, 0x00), (0, 0));
        assert_eq!(step(&mut fdc, 0x20), (0, 0));
        assert_eq!(step(&mut fdc, 0x50), (1, 1));
        assert_eq!(step(&mut fdc, 0x40), (1, 2));
        assert_eq!(step(&mut fdc, 0x30), (2, 3));
        assert_eq!(step(&mut fdc, 0x70), (1, 2));

        fdc.write_track_register(10, INDEX_PULSE);
        fdc.write_data_register(12);
        assert_eq!(step(&mut fdc, 0x10), (12, 4));
        fdc.write_data_register(200);
        assert_eq!(
            step(&mut fdc, 0x10),
            (200, FD1155D_DUAL_SPEED.last_cylinder)
        );

        assert_eq!(step(&mut fdc, 0x00), (0, 0));
        fdc.write_track_register(7, INDEX_PULSE);
        assert_eq!(step(&mut fdc, 0x60), (0, 0));
    }

    #[test]
    fn a_search_in_an_empty_drive_waits_for_a_disk() {
        let mut fdc = controller_with_sector();
        fdc.take(0);
        fdc.write_command(0x04, INDEX_PULSE);
        run_until(&mut fdc, INDEX_PULSE + 10 * REVOLUTION);
        assert_eq!(fdc.next_task_cycle(), None);
        assert!(fdc.busy);

        let inserted = INDEX_PULSE + 20 * REVOLUTION;
        let mounted = disk(D88MediaType::Disk2D, vec![vec![sector(0, 1, 256)]]);
        fdc.insert(0, mounted, inserted, 1_000);
        fdc.complete_arrivals(inserted + 1_000);
        let id_end = inserted + ID_END_CELL * BYTE;
        assert_eq!(run_to_end(&mut fdc), id_end);
        assert_eq!(fdc.status, 0);
    }

    #[test]
    fn an_overfull_track_passes_the_head_in_one_revolution() {
        let sectors = (1..=19).map(|record| sector(0, record, 400)).collect();
        let mut fdc = controller(vec![sectors]);
        let recorded_bytes = 146 + 19 * (62 + 400);
        fdc.write_sector_register(19, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let start = run_to_transfer(&mut fdc);
        let data_start_byte = recorded_bytes - 2 - 400;
        let expected = INDEX_PULSE + data_start_byte * REVOLUTION / recorded_bytes;
        assert!(start.abs_diff(expected) <= 2 * BYTE);
        assert!(run_to_end(&mut fdc) <= INDEX_PULSE + REVOLUTION);
    }

    #[test]
    fn the_head_unloads_after_fifteen_index_pulses_in_idle() {
        for (pulses, loaded) in [(14, true), (15, false)] {
            let mut fdc = controller_with_sector();
            fdc.write_command(0x08, INDEX_PULSE);
            run_until(&mut fdc, INDEX_PULSE + 28);
            assert!(!fdc.busy);
            let next_command = INDEX_PULSE + pulses * REVOLUTION + 30_000;
            fdc.write_command(0x80, next_command);
            run_until(&mut fdc, next_command + 28);
            let waits_for_head = fdc.next_task_cycle() == Some(next_command + 7_100);
            assert_eq!(waits_for_head, !loaded);
        }
    }

    #[test]
    fn the_head_of_each_drive_lifts_after_its_own_head_load() {
        const LOAD: u64 = 1_000_000_000;
        const UNLOAD: u64 = LOAD + 100_000_000;
        let settled = LOAD + FD1155D.head_load_settle_nanoseconds;
        let lift = FD1155D.head_lift_nanoseconds;
        for reset in [false, true] {
            for (load, readable) in [
                (UNLOAD + lift - 1, settled),
                (
                    UNLOAD + lift,
                    UNLOAD + lift + FD1155D.head_load_settle_nanoseconds,
                ),
            ] {
                let mut engine = RotationalEngine::new(RotationalTiming::fd179x(FD1155D));
                engine.load_head(0, LOAD);
                if reset {
                    engine.reset(UNLOAD);
                } else {
                    engine.load_head(1, UNLOAD);
                }
                engine.load_head(0, load);
                assert_eq!(engine.drives[0].readable_at(), readable, "reset: {reset}");
            }
        }
    }

    #[test]
    fn a_high_density_block_transfer_follows_the_disk() {
        /// Machine cycles of one revolution at 360 rpm.
        const REVOLUTION: u64 = HIGH_DENSITY_REVOLUTION;
        /// Cycle of the second index pulse.
        const INDEX_PULSE: u64 = HIGH_DENSITY_INDEX_PULSE;
        /// Machine cycles of one byte at 500 kbit/s.
        const BYTE: u64 = 16;

        let timing = RotationalTiming::fd179x(FD1155D);
        let mut fdc = BlockFdc::new(CLOCK_HZ, timing);
        let cylinders = vec![vec![sector(0, 1, 256)], vec![sector(1, 1, 256)]];
        fdc.insert(0, disk(D88MediaType::Disk2HD, cylinders), 0, 0);
        fdc.set_irq_enable(true);
        fdc.set_media_density(MediaDensity::High, 0);
        fdc.set_motor(true, 0);

        fdc.write_data_register(1);
        fdc.write_command(0x14, INDEX_PULSE);
        let stepped = INDEX_PULSE + 12 + 3_000;
        let id_end = INDEX_PULSE + REVOLUTION + ID_END_CELL * BYTE;
        for expected in [INDEX_PULSE + 12, stepped, stepped + 15_000, id_end] {
            assert_eq!(fdc.next_task_cycle(), Some(expected));
            assert!(!fdc.irq_line());
            fdc.run_task(expected);
        }
        assert!(fdc.irq_line());

        fdc.write_sector_register(1, id_end);
        fdc.write_command(0x80, id_end);
        let data_end = INDEX_PULSE + 2 * REVOLUTION + (DATA_FIELD_CELL + 256) * BYTE;
        let (cycle, block) = loop {
            let cycle = fdc.next_task_cycle().expect("the command is scheduled");
            if let Some(block) = fdc.run_task(cycle).dma_read {
                break (cycle, block);
            }
        };
        assert_eq!(cycle, data_end);
        assert_eq!(block, [1; 256]);
        fdc.on_read_dma_complete(data_end, block.len());
        assert!(!fdc.irq_line());
        let crc_end = data_end + 2 * BYTE;
        assert_eq!(fdc.next_task_cycle(), Some(crc_end));
        fdc.run_task(crc_end);
        assert!(fdc.irq_line());
        assert_eq!(fdc.read_status(crc_end), 0);
    }

    #[test]
    fn the_index_condition_follows_the_spindle() {
        let mut fdc = controller_without_hold();
        fdc.set_irq_enable(true);
        fdc.write_command(0xD4, INDEX_PULSE);
        assert_eq!(
            interrupt_cycles(&mut fdc, INDEX_PULSE + 2 * REVOLUTION),
            [INDEX_PULSE + REVOLUTION, INDEX_PULSE + 2 * REVOLUTION]
        );

        let power_off = INDEX_PULSE + 2 * REVOLUTION + 1;
        fdc.set_motor(false, power_off);
        let stopped = power_off + 1_100_000;
        let coasting = interrupt_cycles(&mut fdc, stopped);
        assert!(coasting.len() >= 2);
        assert!(coasting[0] > INDEX_PULSE + 3 * REVOLUTION);
        assert_eq!(fdc.next_task_cycle(), None);

        fdc.set_motor(true, stopped);
        let restarted = interrupt_cycles(&mut fdc, stopped + 5 * REVOLUTION);
        assert!(restarted.len() >= 2);
        for pulse in restarted {
            assert!(!fdc.index_sensor(pulse - 1));
            assert!(fdc.index_sensor(pulse));
        }
    }

    #[test]
    fn the_index_condition_needs_a_turning_spindle_with_a_disk() {
        let mut fdc = controller_with_sector();
        fdc.set_irq_enable(true);
        fdc.select_drive(1, INDEX_PULSE);
        fdc.write_command(0xD4, INDEX_PULSE);
        assert!(interrupt_cycles(&mut fdc, INDEX_PULSE + 2 * REVOLUTION).is_empty());
        fdc.select_drive(0, INDEX_PULSE + 2 * REVOLUTION + 1);
        assert_eq!(
            interrupt_cycles(&mut fdc, INDEX_PULSE + 3 * REVOLUTION),
            [INDEX_PULSE + 3 * REVOLUTION]
        );

        let timing = RotationalTiming::fd179x(FD1155D_DUAL_SPEED);
        let mut resting = ByteFdc::new(CLOCK_HZ, timing);
        let mounted = disk(D88MediaType::Disk2D, vec![vec![sector(0, 1, 256)]]);
        resting.insert(0, mounted, 0, 0);
        resting.set_irq_enable(true);
        resting.write_command(0xD4, INDEX_PULSE);
        assert_eq!(resting.next_task_cycle(), None);
    }

    /// Builds the controller of [`controller`] with a 2HD disk and the high
    /// density selected from cycle 0 on.
    fn high_density_controller() -> ByteFdc {
        let mut fdc = controller(Vec::new());
        fdc.take(0);
        let cylinders = vec![vec![sector(0, 1, 256)]];
        fdc.insert(0, disk(D88MediaType::Disk2HD, cylinders), 0, 0);
        fdc.set_media_density(MediaDensity::High, 0);
        fdc
    }

    #[test]
    fn write_track_takes_the_bytes_of_one_revolution_at_each_density() {
        let mut double_density = controller_with_sector();
        let mut high_density = high_density_controller();
        let cases = [
            (&mut double_density, 6_250, REVOLUTION),
            (&mut high_density, 10_416, HIGH_DENSITY_REVOLUTION),
        ];
        for (fdc, track_bytes, revolution) in cases {
            fdc.write_command(0xF0, INDEX_PULSE);
            let request = run_to_transfer(fdc);
            assert_eq!(fdc.field_length(), Some(track_bytes));
            fdc.write_data_pio(0x4E, request);
            let index_pulse = fdc.next_drq_cycle().expect("the track starts");
            assert_eq!(run_to_end(fdc), index_pulse + revolution);
        }
    }

    #[test]
    fn a_density_change_reschedules_the_running_command() {
        let mut fdc = controller_without_hold();
        fdc.write_sector_register(9, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let change = INDEX_PULSE + REVOLUTION / 2;
        run_until(&mut fdc, change);
        fdc.set_media_density(MediaDensity::High, change);
        let expected = change + HIGH_DENSITY_REVOLUTION * 9 / 2;
        assert!(run_to_end(&mut fdc).abs_diff(expected) <= 2);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);

        let mut fdc = controller_without_hold();
        fdc.write_sector_register(1, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let change = run_to_transfer(&mut fdc) + 10 * BYTE;
        fdc.set_media_density(MediaDensity::High, change);
        run_to_end(&mut fdc);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
    }

    #[test]
    fn the_index_condition_follows_a_density_change() {
        let mut fdc = controller_without_hold();
        fdc.set_irq_enable(true);
        fdc.write_command(0xD4, INDEX_PULSE);
        let change = INDEX_PULSE + REVOLUTION / 2;
        fdc.set_media_density(MediaDensity::High, change);
        let pulse = change + HIGH_DENSITY_REVOLUTION / 2;
        let cycles = interrupt_cycles(&mut fdc, pulse + HIGH_DENSITY_REVOLUTION + 2);
        assert_eq!(cycles.len(), 2);
        assert!(cycles[0].abs_diff(pulse) <= 1);
        assert!(cycles[1].abs_diff(pulse + HIGH_DENSITY_REVOLUTION) <= 1);
    }

    #[test]
    fn a_restored_state_keeps_the_speed_and_the_position_of_high_density() {
        let mut fdc = high_density_controller();
        fdc.write_sector_register(1, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let captured = INDEX_PULSE + 1_000;
        run_until(&mut fdc, captured);
        let state = fdc.capture_state().expect("capture of the state");
        let later = captured + REVOLUTION;
        let positions = [captured, later].map(|cycle| fdc.spindle_position(cycle));
        let end = run_to_end(&mut fdc);

        fdc.set_media_density(MediaDensity::Double, end);
        fdc.restore_state(state, captured)
            .expect("the state is valid");
        assert_eq!(
            [captured, later].map(|cycle| fdc.spindle_position(cycle)),
            positions
        );
        assert_eq!(run_to_end(&mut fdc), end);
    }

    /// FD-235HG that starts, stops and changes its speed at once. The signal
    /// hold has its measured length.
    const HOLDING_DRIVE: DriveModel = DriveModel {
        spin_up_nanoseconds: 0,
        coast_down_nanoseconds: 0,
        ..FD235HG
    };
    /// Machine cycles of the signal hold.
    const HOLD: u64 = 484_200;
    /// Cycle of the motor start of [`holding_controller`]. An index pulse passes
    /// at this time.
    const MOTOR_START: u64 = 1_000;
    /// Cycle at which the drive is ready after the motor start.
    const READY: u64 = MOTOR_START + HOLD + 1;
    /// Cycle of the first index pulse after the hold of the motor start.
    const FIRST_PULSE: u64 = MOTOR_START + 3 * HIGH_DENSITY_REVOLUTION;
    /// Machine cycles of one byte at 500 kbit/s.
    const HIGH_DENSITY_BYTE: u64 = 16;

    /// Builds a stopped controller with a disk in drive 0 of the given model and
    /// the high density selected.
    fn stopped_controller(model: DriveModel, mounted: MountedFloppy) -> ByteFdc {
        let timing = RotationalTiming::fd179x(model);
        let mut fdc = Wd17xxFdc::new(CLOCK_HZ, timing);
        fdc.insert(0, mounted, 0, 0);
        fdc.set_media_density(MediaDensity::High, 0);
        fdc.set_irq_enable(true);
        fdc
    }

    /// Builds a controller with a 2HD disk in a drive with a signal hold whose
    /// motor starts at [`MOTOR_START`].
    fn holding_controller(sectors: Vec<D88Sector>) -> ByteFdc {
        let mounted = disk(D88MediaType::Disk2HD, vec![sectors]);
        let mut fdc = stopped_controller(HOLDING_DRIVE, mounted);
        fdc.set_motor(true, MOTOR_START);
        fdc
    }

    /// Asserts that two cycles differ by rounding only.
    fn assert_cycle(actual: u64, expected: u64, what: &str) {
        assert!(
            actual.abs_diff(expected) <= 2,
            "{what}: {actual} is not {expected}"
        );
    }

    /// Commands that wait for the disk with the cell after the index at which
    /// each one gets its first byte or ends.
    const WAITING_COMMANDS: [(u8, u64); 5] = [
        (0x80, DATA_FIELD_CELL),
        (0xC0, ID_END_CELL - 6),
        (0xE0, 0),
        (0xF0, 0),
        (0x04, ID_END_CELL),
    ];

    /// Runs a waiting command until its first byte passes the head or the
    /// command ends. Write Track gets its first byte ahead of the index pulse.
    fn run_to_disk_access(fdc: &mut ByteFdc) -> u64 {
        let cycle = run_to_transfer(fdc);
        if !fdc.pio_write_active() {
            return cycle;
        }
        if fdc.pio_write_accum.is_empty() {
            let request = fdc.next_drq_cycle().expect("the write requests data");
            fdc.write_data_pio(0x4E, request);
        }
        fdc.next_drq_cycle().expect("the track starts")
    }

    #[test]
    fn a_command_during_the_hold_ends_with_not_ready_and_a_verify_waits() {
        for (command, cell) in WAITING_COMMANDS {
            let name = format!("{command:02X}");
            let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
            let held = READY - 2;
            fdc.write_command(command, held);
            assert_ne!(fdc.read_status(held) & STATUS_NOT_READY, 0, "{name}");
            if command == 0x04 {
                let expected = FIRST_PULSE + cell * HIGH_DENSITY_BYTE;
                assert_cycle(run_to_disk_access(&mut fdc), expected, &name);
            } else {
                assert!(run_to_end(&mut fdc) < READY + 50, "{name}");
                assert_eq!(fdc.status, STATUS_NOT_READY, "{name}");
            }
        }
    }

    #[test]
    fn a_command_after_the_hold_follows_the_disk() {
        for (command, cell) in WAITING_COMMANDS {
            let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
            fdc.write_command(command, READY);
            assert_eq!(fdc.read_status(READY) & STATUS_NOT_READY, 0);
            let access = run_to_disk_access(&mut fdc);
            let expected = FIRST_PULSE + cell * HIGH_DENSITY_BYTE;
            assert_cycle(access, expected, &format!("{command:02X}"));
        }
    }

    #[test]
    fn a_failed_search_counts_its_index_pulses_from_the_end_of_the_hold() {
        for (command, start, pulses, error) in [
            (0x80, READY, 5, STATUS_RECORD_NOT_FOUND),
            (0xC0, READY, 6, STATUS_RECORD_NOT_FOUND),
            (0x04, MOTOR_START + 1, 5, STATUS_SEEK_ERROR),
        ] {
            let mut fdc = holding_controller(Vec::new());
            fdc.write_command(command, start);
            let write = start + 100;
            run_until(&mut fdc, write);
            fdc.write_sector_register(7, write);
            let expected = FIRST_PULSE + (pulses - 1) * HIGH_DENSITY_REVOLUTION;
            assert_cycle(run_to_end(&mut fdc), expected, "end");
            assert_eq!(fdc.status, error);
        }
    }

    #[test]
    fn a_speed_change_during_a_search_starts_it_again_after_a_new_hold() {
        /// Selects the density and the access mode.
        fn select(fdc: &mut ByteFdc, (density, mode): (MediaDensity, AccessMode), now: u64) {
            fdc.set_media_density(density, now);
            fdc.set_access_mode(mode, now);
        }
        let slow_selections = [
            (MediaDensity::High, AccessMode::HighCapacity),
            (MediaDensity::Double, AccessMode::Standard),
        ];
        for selection in slow_selections {
            for (record, distance) in [
                (
                    1,
                    HIGH_DENSITY_REVOLUTION * 7 / 2 + DATA_FIELD_CELL * HIGH_DENSITY_BYTE,
                ),
                (9, HIGH_DENSITY_REVOLUTION * 15 / 2),
            ] {
                let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
                let mut fdc = stopped_controller(HOLDING_DRIVE, mounted);
                select(&mut fdc, selection, 0);
                fdc.set_motor(true, MOTOR_START);
                fdc.write_sector_register(record, MOTOR_START);
                fdc.write_command(0x80, READY);
                let change = MOTOR_START + REVOLUTION * 9 / 2;
                run_until(&mut fdc, change);
                assert!(fdc.busy);
                select(&mut fdc, (MediaDensity::High, AccessMode::Standard), change);
                assert_cycle(run_to_transfer(&mut fdc), change + distance, "access");
            }
        }
    }

    #[test]
    fn a_motor_stop_during_the_wait_for_the_disk_waits_for_the_restart() {
        for (command, cell) in WAITING_COMMANDS {
            for write_ahead in [false, true] {
                let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
                let start = if command == 0x04 {
                    MOTOR_START + 1
                } else {
                    READY
                };
                fdc.write_command(command, start);
                let stop = READY + 30;
                if write_ahead && command == 0xF0 {
                    run_to_disk_access(&mut fdc);
                } else {
                    run_until(&mut fdc, stop);
                }
                fdc.set_motor(false, stop);
                assert_eq!(fdc.next_task_cycle(), None, "{command:02X}");
                assert_eq!(fdc.next_drq_cycle(), None, "{command:02X}");
                fdc.write_track_register(0, stop + 10);

                let restart = 3_000_000;
                fdc.set_motor(true, restart);
                let access = run_to_disk_access(&mut fdc);
                let index_pulse = restart + 6 * HIGH_DENSITY_REVOLUTION - (stop - MOTOR_START);
                let expected = index_pulse + cell * HIGH_DENSITY_BYTE;
                assert_cycle(access, expected, &format!("{command:02X}"));
            }
        }
    }

    #[test]
    fn a_track_that_waits_for_its_index_follows_a_speed_change() {
        let change = MOTOR_START + 490_000;
        // The change comes 6 * 166,666 - 490,000 us ahead of the index pulse.
        let start = change + (6 * HIGH_DENSITY_REVOLUTION - 490_000) * 6 / 5;
        let timing = RotationalTiming::fd179x(HOLDING_DRIVE);
        let mut fdc = BlockFdc::new(CLOCK_HZ, timing);
        let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
        fdc.insert(0, mounted, 0, 0);
        fdc.set_media_density(MediaDensity::High, 0);
        fdc.set_motor(true, MOTOR_START);
        fdc.write_command(0xF0, MOTOR_START + 485_000);
        while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= change) {
            assert_eq!(fdc.run_task(cycle).dma_write_len, None);
        }
        fdc.set_access_mode(AccessMode::HighCapacity, change);
        let request = fdc.next_task_cycle().expect("the block is scheduled");
        assert_cycle(request / 10, start / 10, "block request");
        assert_eq!(fdc.run_task(request).dma_write_len, Some(12_500));
        fdc.on_write_dma_complete(&[0x4E; 12_500]);
        let end = fdc.next_task_cycle().expect("the track ends");
        assert_cycle(end, request + REVOLUTION, "end of the block");

        let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
        fdc.write_command(0xF0, READY);
        run_to_disk_access(&mut fdc);
        fdc.set_access_mode(AccessMode::HighCapacity, change);
        let first_byte = fdc.next_drq_cycle().expect("the track starts");
        assert_cycle(first_byte / 10, start / 10, "first byte");
        assert_eq!(fdc.pio_write_expected, 12_500);
        assert_eq!(fdc.pio_write_accum, [0x4E]);
    }

    #[test]
    fn a_write_that_ends_on_a_protected_disk_leaves_no_step() {
        let protected = || {
            let tracks = vec![Some(vec![sector(0, 1, 256)]), None];
            let disk = D88Disk::from_tracks(String::new(), true, D88MediaType::Disk2HD, tracks);
            MountedFloppy::new(FloppyImage::from_d88(disk), None)
        };
        let assert_ended = |fdc: &mut ByteFdc, now: u64| {
            assert!(!fdc.busy);
            assert!(fdc.irq_line());
            assert_ne!(fdc.read_status(now) & STATUS_WRITE_PROTECT, 0);
            assert_eq!(fdc.next_task_cycle(), None);
        };

        let mut fdc = holding_controller(Vec::new());
        fdc.write_command(0xA0, READY);
        let stop = MOTOR_START + 2 * HOLD;
        run_until(&mut fdc, stop);
        fdc.set_motor(false, stop);
        fdc.insert(0, protected(), stop + 10, 0);
        assert_ended(&mut fdc, stop + 10);
        fdc.set_motor(true, stop + 20);
        assert_eq!(fdc.next_task_cycle(), None);
        assert!(!fdc.irq_line());

        let mut fdc = holding_controller(Vec::new());
        fdc.write_command(0xA0, READY);
        run_until(&mut fdc, stop);
        fdc.insert(1, protected(), stop, 0);
        fdc.select_drive(1, stop + 10);
        assert_ended(&mut fdc, stop + 10);
    }

    #[test]
    fn two_signal_changes_in_the_same_cycle_start_the_access_at_the_last_speed() {
        let change = MOTOR_START + REVOLUTION * 11 / 2;
        let restart = change + 1_000_000;
        for motor_starts in [false, true] {
            for command in [0x80, 0xF0] {
                let mounted = disk(D88MediaType::Disk2HD, vec![Vec::new()]);
                let mut fdc = stopped_controller(HOLDING_DRIVE, mounted);
                fdc.set_media_density(MediaDensity::Double, 0);
                fdc.set_motor(true, MOTOR_START);
                fdc.write_command(command, change - 100);
                if command == 0xF0 {
                    run_to_disk_access(&mut fdc);
                }
                run_until(&mut fdc, change - 1);
                assert!(fdc.busy);
                fdc.set_media_density(MediaDensity::High, change);
                let selected = if motor_starts {
                    fdc.set_motor(false, change);
                    fdc.set_motor(true, restart);
                    restart
                } else {
                    change
                };
                fdc.set_access_mode(AccessMode::HighCapacity, selected);

                let state = fdc.capture_state().expect("capture of the state");
                fdc.restore_state(state, selected)
                    .expect("the state is valid");
                let position = fdc.spindle_position(selected + HOLD);
                let first_pulse = index_position(position, 1);
                let first_pulse = fdc.spindle().time_at_position(first_pulse).unwrap() / 1_000;
                if command == 0xF0 {
                    assert_eq!(fdc.pio_write_expected, 12_500);
                    let start = fdc.next_drq_cycle().expect("the track starts");
                    assert_cycle(start, first_pulse, "start of the track");
                } else {
                    let end = first_pulse + 4 * REVOLUTION;
                    assert_cycle(run_to_end(&mut fdc), end, "end of the search");
                }
            }
        }
    }

    /// Builds the controller of [`holding_controller`] whose drive 1 holds a 2D
    /// disk. The two spindles turn at different speeds from the motor start on.
    fn diverging_controller() -> ByteFdc {
        let mut fdc = holding_controller(Vec::new());
        fdc.set_motor(false, MOTOR_START);
        let mounted = disk(D88MediaType::Disk2D, vec![Vec::new()]);
        fdc.insert(1, mounted, MOTOR_START, 0);
        fdc.set_motor(true, MOTOR_START);
        fdc
    }

    #[test]
    fn a_track_that_waits_for_its_index_starts_again_on_a_newly_selected_drive() {
        for (from, to) in [(0, 1), (1, 0)] {
            for revolutions in 5..30 {
                let mut fdc = diverging_controller();
                fdc.select_drive(from, MOTOR_START);
                let command_cycle = MOTOR_START + revolutions * 199_000;
                fdc.write_command(0xF0, command_cycle);
                run_to_disk_access(&mut fdc);
                let switch = command_cycle + 200;
                assert!(fdc.awaits_track_start(switch));
                fdc.select_drive(to, switch);

                let pulse = fdc.next_spindle_index_cycle(switch);
                assert_eq!(fdc.next_drq_cycle(), pulse);
                assert_eq!(fdc.pio_write_accum, [0x4E]);
                let bytes = fdc.spindle().revolution_nanoseconds() / 16_000;
                assert_eq!(fdc.pio_write_expected as u64, bytes);
                assert_eq!(fdc.read_status(switch) & STATUS_LOST_DATA, 0);
                assert!(fdc.busy);
            }
        }
    }

    #[test]
    fn a_track_that_waits_for_its_index_takes_the_length_of_the_new_data_rate() {
        let command_cycle = MOTOR_START + 485_000;
        let change = command_cycle + 200;
        let start = |fdc: &mut BlockFdc, command| {
            let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
            fdc.insert(0, mounted, 0, 0);
            fdc.set_media_density(MediaDensity::High, 0);
            fdc.set_access_mode(AccessMode::HighCapacity, 0);
            fdc.set_motor(true, MOTOR_START);
            fdc.set_clock_density(MediaDensity::Double, command_cycle);
            fdc.write_command(command, command_cycle);
            while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= change) {
                fdc.run_task(cycle);
            }
            assert_eq!(fdc.field_length(), Some(6_250));
            fdc.next_task_cycle().expect("the track is scheduled")
        };
        let timing = RotationalTiming::fd179x(HOLDING_DRIVE);

        let mut fdc = BlockFdc::new(CLOCK_HZ, timing);
        let request = start(&mut fdc, 0xF0);
        fdc.set_clock_density(MediaDensity::High, change);
        assert_eq!(fdc.next_task_cycle(), Some(request));
        assert_eq!(fdc.run_task(request).dma_write_len, Some(12_500));

        let mut fdc = BlockFdc::new(CLOCK_HZ, timing);
        let end = start(&mut fdc, 0xE0);
        fdc.set_clock_density(MediaDensity::High, change);
        assert_eq!(fdc.next_task_cycle(), Some(end));
        assert_eq!(fdc.field_length(), Some(12_500));

        let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
        fdc.set_clock_density(MediaDensity::Double, MOTOR_START);
        fdc.write_command(0xF0, command_cycle);
        let track_start = run_to_disk_access(&mut fdc);
        assert_eq!(fdc.pio_write_expected, 5_208);
        fdc.set_clock_density(MediaDensity::High, change);
        assert_eq!(fdc.pio_write_expected, 10_416);
        assert_eq!(fdc.pio_write_accum, [0x4E]);
        assert_eq!(fdc.next_drq_cycle(), Some(track_start));
        fdc.write_data_pio(0x4E, track_start);
        let second_byte = track_start + HIGH_DENSITY_BYTE;
        assert_cycle(
            fdc.next_drq_cycle().expect("the track runs"),
            second_byte,
            "second byte",
        );
        assert_eq!(fdc.read_status(track_start) & STATUS_LOST_DATA, 0);
    }

    #[test]
    fn a_field_in_progress_keeps_its_distance_to_the_head_of_a_newly_selected_drive() {
        for (from, to) in [(0, 1), (1, 0)] {
            for revolutions in 5..30 {
                let mut fdc = diverging_controller();
                fdc.select_drive(from, MOTOR_START);
                fdc.write_command(0xF0, MOTOR_START + revolutions * 199_000);
                run_to_disk_access(&mut fdc);
                for _ in 0..100 {
                    let request = fdc.next_drq_cycle().expect("the track runs");
                    fdc.write_data_pio(0x4E, request);
                }
                let request = fdc.next_drq_cycle().expect("the track runs");
                let switch = request - 5;
                assert!(!fdc.awaits_track_start(switch));
                fdc.select_drive(to, switch);

                let next = fdc.next_drq_cycle().expect("the track runs");
                assert_cycle(next, request, "next byte");
                assert_eq!(fdc.read_status(switch) & STATUS_LOST_DATA, 0);
                assert_eq!(fdc.pio_write_accum.len(), 101);
                assert!(fdc.busy);
            }
        }
    }

    #[test]
    fn a_data_field_in_progress_continues_during_a_hold() {
        let mut fdc = holding_controller(vec![sector(0, 1, 256), sector(0, 2, 256)]);
        fdc.write_command(0x90, READY);
        let change = run_to_transfer(&mut fdc) + 10 * HIGH_DENSITY_BYTE;
        fdc.set_access_mode(AccessMode::HighCapacity, change);
        fdc.set_access_mode(AccessMode::Standard, change + 1);
        let mut field_end = change;
        while let Some(request) = fdc.next_drq_cycle() {
            fdc.read_data_pio(request);
            field_end = request;
        }
        assert!(field_end < change + 260 * HIGH_DENSITY_BYTE);
        assert!(run_to_transfer(&mut fdc) > change + HOLD);
        assert_eq!(fdc.sector_reg, 2);
    }

    /// Read commands with the status of a field that loses the drive signals.
    const LOST_READS: [(u8, u8); 4] = [
        (0x80, STATUS_CRC_ERROR),
        (0x90, STATUS_CRC_ERROR),
        (0xC0, STATUS_CRC_ERROR),
        (0xE0, STATUS_LOST_DATA),
    ];

    /// Reads `count` bytes at their data requests and returns the cycle of the
    /// last one.
    fn read_bytes(fdc: &mut ByteFdc, count: usize) -> u64 {
        let mut cycle = 0;
        for _ in 0..count {
            cycle = fdc.next_drq_cycle().expect("the read requests data");
            fdc.read_data_pio(cycle);
        }
        cycle
    }

    #[test]
    fn a_motor_stop_during_a_read_ends_the_command_on_a_drive_with_a_signal_hold() {
        for model in [HOLDING_DRIVE, FD235HG] {
            for (command, status) in LOST_READS {
                let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
                let mut fdc = stopped_controller(model, mounted);
                fdc.set_motor(true, MOTOR_START);
                fdc.write_command(command, READY);
                run_to_transfer(&mut fdc);
                let stop = read_bytes(&mut fdc, 2) + 1;
                fdc.set_motor(false, stop);
                assert!(!fdc.busy, "{command:02X}");
                assert!(fdc.irq_line(), "{command:02X}");
                assert_eq!(fdc.status, status, "{command:02X}");
                assert_eq!(fdc.next_drq_cycle(), None, "{command:02X}");
                assert_eq!(fdc.next_task_cycle(), None, "{command:02X}");
            }
        }
    }

    #[test]
    fn a_motor_stop_before_the_crc_of_a_read_ends_the_command_with_a_crc_error() {
        let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
        fdc.write_command(0x80, READY);
        run_to_transfer(&mut fdc);
        let stop = read_bytes(&mut fdc, 256) + 1;
        assert!(fdc.busy);
        fdc.set_motor(false, stop);
        assert!(!fdc.busy);
        assert_eq!(fdc.status, STATUS_CRC_ERROR);
    }

    #[test]
    fn a_motor_stop_during_a_block_read_ends_the_command_without_a_block() {
        for (command, status) in LOST_READS {
            let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
            let mut fdc = BlockFdc::new(CLOCK_HZ, RotationalTiming::fd179x(FD235HG));
            fdc.insert(0, mounted, 0, 0);
            fdc.set_media_density(MediaDensity::High, 0);
            fdc.set_irq_enable(true);
            fdc.set_motor(true, 0);
            let ready = 1_000_000;
            fdc.write_command(command, ready);
            let in_field = |fdc: &BlockFdc, now: u64| {
                let access = &fdc.engine.access;
                access.step == CommandStep::TransferStart && !fdc.awaits_track_start(now)
            };
            let mut now = ready;
            while !in_field(&fdc, now) {
                now += HIGH_DENSITY_BYTE;
                if fdc.next_task_cycle().is_some_and(|cycle| cycle <= now) {
                    assert_eq!(fdc.run_task(now).dma_read, None, "{command:02X}");
                }
            }
            fdc.set_motor(false, now);
            assert!(!fdc.busy, "{command:02X}");
            assert!(fdc.irq_line(), "{command:02X}");
            assert_eq!(fdc.status, status, "{command:02X}");
            assert_eq!(fdc.next_task_cycle(), None, "{command:02X}");
        }
    }

    #[test]
    fn a_motor_stop_during_a_write_records_the_sector_on_the_coasting_disk() {
        let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
        let mut fdc = stopped_controller(FD235HG, mounted);
        fdc.set_motor(true, MOTOR_START);
        fdc.write_command(0xA0, READY);
        run_to_transfer(&mut fdc);
        for byte in 0..256 {
            let request = fdc.next_drq_cycle().expect("the write requests data");
            fdc.write_data_pio(0xAA, request);
            if byte == 1 {
                fdc.set_motor(false, request + 1);
                assert!(fdc.busy);
            }
        }
        run_to_end(&mut fdc);
        assert_eq!(fdc.status, 0);
        let image = fdc.mounted_image(0).expect("drive 0 holds the disk");
        let written = image.sector_at_index(0, 0).expect("the sector exists");
        assert_eq!(written.data, [0xAA; 256]);
    }

    #[test]
    fn a_motor_stop_during_a_read_keeps_the_transfer_on_a_drive_without_a_signal_hold() {
        for (command, length) in [(0x80, 256), (0xC0, 6), (0xE0, 256)] {
            let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
            let mut fdc = stopped_controller(DRIVE_WITHOUT_HOLD, mounted);
            fdc.set_motor(true, MOTOR_START);
            fdc.write_command(command, MOTOR_START + 1);
            run_to_transfer(&mut fdc);
            let stop = read_bytes(&mut fdc, 2) + 1;
            fdc.set_motor(false, stop);
            assert!(fdc.busy, "{command:02X}");
            read_bytes(&mut fdc, length - 2);
            assert_eq!(fdc.next_drq_cycle(), None, "{command:02X}");
            assert!(fdc.busy, "{command:02X}");
        }
    }

    #[test]
    fn the_index_sensor_and_the_index_condition_wait_for_the_end_of_the_hold() {
        let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
        fdc.write_command(0xD4, MOTOR_START + 1);
        let withheld = MOTOR_START + HIGH_DENSITY_REVOLUTION;
        assert_eq!(fdc.read_status(withheld) & STATUS_INDEX, 0);
        let second_pulse = FIRST_PULSE + HIGH_DENSITY_REVOLUTION;
        assert_eq!(
            interrupt_cycles(&mut fdc, second_pulse),
            [FIRST_PULSE, second_pulse]
        );
        assert_ne!(fdc.read_status(second_pulse) & STATUS_INDEX, 0);

        let change = second_pulse + HIGH_DENSITY_REVOLUTION / 2;
        fdc.set_access_mode(AccessMode::HighCapacity, change);
        let pulses = interrupt_cycles(&mut fdc, change + REVOLUTION * 5 / 2);
        assert_eq!(pulses.len(), 1);
        assert_cycle(pulses[0], change + REVOLUTION * 5 / 2, "after the change");

        let stop = change + REVOLUTION * 5 / 2 + 1;
        fdc.set_motor(false, stop);
        assert_eq!(fdc.next_task_cycle(), None);
        assert_eq!(fdc.read_status(stop) & STATUS_INDEX, 0);
        let restart = stop + 1_000_000;
        fdc.set_motor(true, restart);
        let pulse = fdc.next_task_cycle().expect("the condition is armed");
        assert_cycle(pulse, restart + 3 * REVOLUTION - 1, "after the restart");
    }

    #[test]
    fn the_index_sensor_and_the_index_condition_wait_for_the_settled_head_after_a_step() {
        /// Cycle of the index pulse that passes while the head settles.
        const PULSE: u64 = 4 * HIGH_DENSITY_REVOLUTION;
        let gateless = DriveModel {
            index_waits_for_step_settle: false,
            ..HOLDING_DRIVE
        };
        let next_pulse = PULSE + HIGH_DENSITY_REVOLUTION;
        for (model, pulses) in [
            (HOLDING_DRIVE, vec![next_pulse]),
            (gateless, vec![PULSE, next_pulse]),
        ] {
            let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
            let mut fdc = stopped_controller(model, mounted);
            fdc.set_motor(true, 0);
            fdc.write_command(0x40, PULSE - 5_000);
            let idle = run_to_end(&mut fdc);
            assert!(idle < PULSE);
            assert_eq!(fdc.read_status(idle) & STATUS_NOT_READY, 0);
            fdc.write_command(0xD4, idle);
            let withheld = pulses[0] != PULSE;
            assert_eq!(fdc.read_status(PULSE + 1) & STATUS_INDEX == 0, withheld);
            assert_eq!(interrupt_cycles(&mut fdc, next_pulse + 1), pulses);
            assert_ne!(fdc.read_status(next_pulse + 1) & STATUS_INDEX, 0);
        }
    }

    #[test]
    fn the_idle_head_counts_only_the_index_pulses_that_the_drive_gives() {
        let stop = FIRST_PULSE + 7 * HIGH_DENSITY_REVOLUTION + 1;
        let restart = stop + 1_000_000;
        let last_pulses = [
            (false, FIRST_PULSE + 14 * HIGH_DENSITY_REVOLUTION),
            (true, restart + 9 * HIGH_DENSITY_REVOLUTION),
        ];
        for (motor_stops, last_pulse) in last_pulses {
            for (command_cycle, loaded) in [(last_pulse - 10, true), (last_pulse + 10, false)] {
                let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
                fdc.write_command(0x08, MOTOR_START + 1);
                run_to_end(&mut fdc);
                if motor_stops {
                    fdc.set_motor(false, stop);
                    fdc.set_motor(true, restart);
                }
                fdc.write_command(0x04, command_cycle);
                assert_eq!(fdc.engine.access.head_loaded_drive == Some(0), loaded);
            }
        }
    }

    #[test]
    fn a_disk_reads_only_in_the_access_mode_of_its_format() {
        let high_capacity_sectors: Vec<D88Sector> = (1..=18)
            .map(|record| D88Sector {
                size_code: 2,
                ..sector(0, record, 512)
            })
            .collect();
        let standard_sectors = vec![sector(0, 1, 256)];
        let cases = [
            (FD235HG, &high_capacity_sectors, AccessMode::Standard, false),
            (
                FD235HG,
                &high_capacity_sectors,
                AccessMode::HighCapacity,
                true,
            ),
            (FD235HG, &standard_sectors, AccessMode::Standard, true),
            (FD235HG, &standard_sectors, AccessMode::HighCapacity, false),
            (FD1155D, &high_capacity_sectors, AccessMode::Standard, true),
        ];
        for (model, sectors, access_mode, found) in cases {
            let mounted = disk(D88MediaType::Disk2HD, vec![sectors.clone()]);
            let mut fdc = stopped_controller(model, mounted);
            fdc.set_access_mode(access_mode, 0);
            fdc.set_motor(true, MOTOR_START);
            fdc.write_command(0x80, MOTOR_START + HOLD);
            run_to_transfer(&mut fdc);
            let request = fdc.next_drq_cycle();
            assert_eq!(request.is_some(), found, "{access_mode:?}");
            match request {
                Some(request) => assert_eq!(fdc.read_data_pio(request), 1),
                None => assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND),
            }
        }
    }

    #[test]
    fn a_search_follows_the_signals_of_a_newly_selected_drive() {
        let mut fdc = holding_controller(Vec::new());
        fdc.write_command(0x80, READY);
        let inserted = MOTOR_START + 5 * REVOLUTION / 2;
        run_until(&mut fdc, inserted);
        let mounted = disk(D88MediaType::Disk2HD, vec![vec![sector(0, 1, 256)]]);
        fdc.insert(1, mounted, inserted, 0);
        fdc.select_drive(1, inserted + 10);
        let expected =
            inserted + HIGH_DENSITY_REVOLUTION * 7 / 2 + DATA_FIELD_CELL * HIGH_DENSITY_BYTE;
        assert_cycle(run_to_transfer(&mut fdc), expected, "access");
    }

    /// Runs the command to its end. The host takes every byte of a read and
    /// writes only the first byte. Returns the end cycle, the status and the
    /// first bytes of the transfer with their cycles.
    fn finish_command(fdc: &mut ByteFdc) -> (u64, u8, Vec<(u64, u8)>) {
        let access = run_to_disk_access(fdc);
        let mut bytes = vec![(access, fdc.data_reg)];
        while fdc.pio_read_active() {
            let request = fdc.next_drq_cycle().expect("the disk turns");
            bytes.push((request, fdc.read_data_pio(request)));
        }
        (run_to_end(fdc).max(access), fdc.status, bytes)
    }

    #[test]
    fn a_state_captured_during_a_hold_or_a_motor_stop_resumes_the_command() {
        for (command, _) in WAITING_COMMANDS {
            for motor_stops in [false, true] {
                let mut fdc = holding_controller(vec![sector(0, 1, 256)]);
                fdc.write_command(command, READY);
                let restart = READY + 30;
                run_until(&mut fdc, restart);
                fdc.set_motor(false, restart);
                fdc.set_motor(true, restart);
                let captured = restart + HOLD / 2;
                run_until(&mut fdc, captured);
                if motor_stops {
                    fdc.set_motor(false, captured);
                }
                let state = fdc.capture_state().expect("capture of the state");
                let encoded = save_state::encode_runtime_state(&state);
                let decoded =
                    save_state::decode_runtime_state(&encoded, 1 << 16).expect("the state decodes");
                let finish = |fdc: &mut ByteFdc| {
                    fdc.set_motor(true, captured + 1_000);
                    finish_command(fdc)
                };
                let expected = finish(&mut fdc);
                assert!(expected.0 > restart + HOLD);
                fdc.restore_state(decoded, captured)
                    .expect("the state is valid");
                assert_eq!(fdc.capture_state().expect("capture"), state);
                assert_eq!(finish(&mut fdc), expected, "{command:02X}");
            }
        }
    }

    /// Clock rates of the tests with a changing clock.
    const CHANGING_CLOCK_HZ: [u32; 3] = [CLOCK_HZ, 2 * CLOCK_HZ, 700_000];

    /// Runs the tasks and reads the bytes up to the drive time `end`. The clock
    /// changes to the next one of `clocks` after each `period` cycles. Returns the
    /// drive times of the read bytes, of the interrupts and of the disk arrivals.
    fn run_with_clocks(fdc: &mut ByteFdc, clocks: &[u32], period: u64, end: u64) -> Vec<u64> {
        let mut events = Vec::new();
        let mut now = 0;
        for &clock_hz in clocks.iter().cycle() {
            let time = fdc.drive_time(now);
            if time > end {
                break;
            }
            fdc.set_cpu_clock(clock_hz, now);
            assert_eq!(fdc.drive_time(now), time);
            let change = now + period;
            loop {
                let request = fdc.next_drq_cycle().filter(|_| fdc.pio_read_active());
                let cycles = [fdc.next_task_cycle(), fdc.arrival_cycle(), request];
                let Some(cycle) = cycles.into_iter().flatten().min() else {
                    break;
                };
                if cycle >= change {
                    break;
                }
                let cycle = cycle.max(now);
                if fdc.arrival_cycle().is_some_and(|arrival| arrival <= cycle) {
                    fdc.complete_arrivals(cycle);
                    events.push(fdc.drive_time(cycle));
                } else if request.is_some_and(|request| request <= cycle) {
                    fdc.read_data_pio(cycle);
                    events.push(fdc.drive_time(cycle));
                } else {
                    fdc.run_task(cycle);
                }
                if std::mem::take(&mut fdc.irq_pending) {
                    events.push(fdc.drive_time(cycle));
                }
            }
            now = change;
        }
        events
    }

    #[test]
    fn the_drive_keeps_its_time_while_the_clock_changes() {
        let sectors = || vec![vec![sector(0, 1, 256), sector(0, 2, 256)]; 3];
        for command in [0x90, 0x14, 0xC0, 0xE0, 0xD4, 0xD8] {
            let run = |clocks: &[u32], period: u64| {
                let mut fdc = controller(sectors());
                fdc.set_irq_enable(true);
                fdc.write_data_register(2);
                fdc.write_command(command, 1);
                let events = run_with_clocks(&mut fdc, clocks, period, 2_500_000_000);
                (events, fdc.status, fdc.selected_drive().resting_cylinder())
            };
            let constant = run(&[CLOCK_HZ], 1_000);
            assert!(!constant.0.is_empty());
            for period in [50, 997, 123_457] {
                let changing = run(&CHANGING_CLOCK_HZ, period);
                assert_eq!((changing.1, changing.2), (constant.1, constant.2));
                assert_eq!(changing.0.len(), constant.0.len(), "{command:02X}");
                for (&changing, &constant) in changing.0.iter().zip(&constant.0) {
                    // Each clock change rounds the time by one nanosecond. The
                    // fastest clock counts a period in 500 ns a cycle.
                    let clock_changes = constant / (period * 500);
                    assert!(
                        changing.abs_diff(constant) <= 3_000 + clock_changes,
                        "{command:02X}: {changing} is not {constant}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_disk_arrives_at_its_time_while_the_clock_changes() {
        let arrival = |clocks: &[u32]| {
            let mut fdc = controller_with_sector();
            let mounted = disk(D88MediaType::Disk2D, vec![vec![sector(0, 1, 256)]]);
            fdc.insert(0, mounted, 1, 3 * REVOLUTION);
            run_with_clocks(&mut fdc, clocks, 100, 700_000_000)
        };
        let constant = arrival(&[CLOCK_HZ]);
        let changing = arrival(&CHANGING_CLOCK_HZ);
        assert_eq!([constant.len(), changing.len()], [1, 1]);
        assert!(changing[0].abs_diff(constant[0]) <= 10_000);
    }

    #[test]
    fn a_state_holds_the_changed_clock() {
        let mut fdc = controller_with_sector();
        fdc.write_command(0x80, 1);
        fdc.set_cpu_clock(700_000, 300_000);
        let state = fdc.capture_state().expect("capture of the state");
        let request = run_to_transfer(&mut fdc);
        fdc.set_cpu_clock(CLOCK_HZ, request);

        fdc.restore_state(state.clone(), 300_000)
            .expect("the state is valid");
        assert_eq!(run_to_transfer(&mut fdc), request);
        assert!(fdc.restore_state(state, 299_999).is_err());
    }

    #[test]
    fn the_access_mode_is_part_of_the_state() {
        let mut fdc = holding_controller(Vec::new());
        fdc.set_access_mode(AccessMode::HighCapacity, MOTOR_START);
        let state = fdc.capture_state().expect("capture of the state");
        fdc.set_access_mode(AccessMode::Standard, MOTOR_START);
        fdc.restore_state(state, MOTOR_START)
            .expect("the state is valid");
        assert_eq!(fdc.drive_mode().access_mode, AccessMode::HighCapacity);
    }

    #[test]
    fn a_state_with_values_out_of_range_is_invalid() {
        let corruptions: [fn(&mut CommandAccessState); 3] = [
            |access| access.wait.time_nanoseconds = MAX_STATE_TIME_OR_POSITION + 1,
            |access| access.idle_index_pulses = IDLE_INDEX_PULSES + 1,
            |access| access.search_end += POSITION_UNITS_PER_REVOLUTION * 2,
        ];
        for corrupt in corruptions {
            let mut fdc = holding_controller(Vec::new());
            fdc.write_command(0x80, READY);
            let captured = READY + 100;
            run_until(&mut fdc, captured);
            let mut state = fdc.capture_state().expect("capture of the state");
            assert!(fdc.restore_state(state.clone(), captured).is_ok());
            corrupt(&mut state.engine.access);
            assert!(fdc.restore_state(state, captured).is_err());
        }
    }
}
