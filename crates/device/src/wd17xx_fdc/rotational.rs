//! Commands on drives whose disk turns under the head.
//!
//! Each command runs as a chain of steps. A step is due at a drive time or at a
//! spindle position. A stopped spindle and an empty drive give no index pulse,
//! and a search waits in them. A transfer command starts only on a drive that
//! reports ready. The bytes of a data transfer are due at the
//! positions of their cells on the track.
//!
//! The page numbers refer to the Western Digital FD179X-02 data sheet. The head
//! loads with the first command that needs it. The HLT input is true once the
//! drive settled after the head load and after the last step.

use std::cmp::Ordering;

use super::{
    CMD_MULTI_SECTOR, CMD_VERIFY, CommandType, DRIVE_COUNT, INDEX_HOLE_NS, STATUS_CRC_ERROR,
    STATUS_LOST_DATA, STATUS_NOT_READY, STATUS_RECORD_NOT_FOUND, STATUS_SEEK_ERROR,
    WRITE_TRACK_START_WINDOW_BYTES, Wd17xxFdc, Wd17xxLatencies, Wd17xxOutcome,
    timing::RotationalTiming,
};
use crate::{
    floppy::d88::{D88Sector, SectorDefect},
    floppy_drive::{
        FloppyDrive, FloppyDriveState, MAX_STATE_TIME_OR_POSITION, MediaDensity,
        POSITION_UNITS_PER_REVOLUTION, Spindle, StepDirection, TrackEncoding,
        disk_access::{
            AccessMode, DiskTrack, DriveWait, HeadLoad, PassingId, clock_cycles_to_nanoseconds,
            index_position, nanoseconds_to_clock_cycle, recorded_density,
        },
    },
};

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
    /// The last index pulse of an unsuccessful search arrives.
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
    /// Loaded head and its settle time.
    head: HeadLoad,
    /// Spindle position at which the controller turned idle.
    idle_position: Option<u64>,
}}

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
                head: HeadLoad::unloaded(),
                idle_position: None,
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
        let head = &access.head;
        let mut drive = self.drives[selected_drive].clone();
        drive.restore_state(state.drives[selected_drive].clone());
        let position = drive
            .spindle()
            .position_at(now.min(MAX_STATE_TIME_OR_POSITION));
        let needs_field = access.step.needs_field() || transfers_bytes;
        if !access.wait.within_state_limits()
            || access.search_end > index_position(position, READ_ADDRESS_INDEX_PULSES)
            || (needs_field && access.field.is_none())
            || head.settle_until_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || head.loaded_drive.is_some_and(|drive| drive >= DRIVE_COUNT)
            || access
                .idle_position
                .is_some_and(|position| position > MAX_STATE_TIME_OR_POSITION)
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

    /// Places the head of a drive on a cylinder.
    pub(super) fn place_head(&mut self, drive: usize, cylinder: u8) {
        self.drives[drive].place_head(cylinder);
    }

    /// Ends the running command and unloads the head. The Restore after a reset
    /// has a clear h flag (page 1-61).
    pub(super) fn reset(&mut self) {
        self.cancel_command();
        self.access.head.unload();
        self.access.idle_position = None;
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
        if !self.access.head.loaded_on(drive) {
            self.access.head.load(drive, now, &self.drives[drive]);
        }
    }

    /// Unloads a head that stayed loaded for [`IDLE_INDEX_PULSES`] in idle.
    fn release_idle_head(&mut self, position: u64) {
        if let Some(idle_position) = self.access.idle_position.take()
            && index_position(idle_position, IDLE_INDEX_PULSES) <= position
        {
            self.access.head.unload();
        }
    }

    /// Switches the common motor line of the drives at `now`. The wait of
    /// `drive` follows its spindle.
    fn switch_motor(&mut self, on: bool, drive: usize, now: u64) {
        for floppy_drive in &mut self.drives {
            if on {
                floppy_drive.start_motor(now);
            } else {
                floppy_drive.stop_motor(now);
            }
        }
        self.access.wait.follow(self.drives[drive].spindle());
    }

    /// Selects the speed of `density` for the drives from `now` on. `disks`
    /// holds the density of the disk in each drive. The wait of `drive` follows
    /// its spindle.
    fn change_speed(
        &mut self,
        density: MediaDensity,
        disks: [Option<MediaDensity>; DRIVE_COUNT],
        drive: usize,
        now: u64,
    ) {
        for (floppy_drive, disk) in self.drives.iter_mut().zip(disks) {
            floppy_drive.select_speed(density, AccessMode::Standard, disk, now);
        }
        self.access.wait.follow(self.drives[drive].spindle());
    }
}

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// Returns the engine of the physical drives.
    fn engine(&self) -> &RotationalEngine {
        self.rotational.as_ref().expect("the timing is rotational")
    }

    /// Returns the writable engine of the physical drives.
    fn engine_mut(&mut self) -> &mut RotationalEngine {
        self.rotational.as_mut().expect("the timing is rotational")
    }

    /// Converts a machine cycle to drive time.
    pub(super) fn drive_time(&self, cycle: u64) -> u64 {
        clock_cycles_to_nanoseconds(cycle, self.cpu_clock_hz)
    }

    /// Returns the selected drive.
    fn selected_drive(&self) -> &FloppyDrive {
        self.engine().drive(self.drive_select)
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

    /// Returns the controller latencies at the selected density.
    fn latencies(&self) -> &Wd17xxLatencies {
        self.engine().timing.latencies(self.media_density)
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

    /// Returns whether the index hole of the selected drive is open.
    pub(super) fn index_sensor(&self, now: u64) -> bool {
        let angle = u128::from(self.spindle_position(now) % POSITION_UNITS_PER_REVOLUTION);
        angle * u128::from(self.spindle().revolution_nanoseconds())
            < INDEX_HOLE_NS * u128::from(POSITION_UNITS_PER_REVOLUTION)
    }

    /// Cycle at which the next index hole of the selected drive opens after
    /// `now`, or `None` when its spindle stops ahead of it.
    pub(super) fn next_spindle_index_cycle(&self, now: u64) -> Option<u64> {
        let position = index_position(self.spindle_position(now), 1);
        self.spindle()
            .time_at_position(position)
            .map(|time| nanoseconds_to_clock_cycle(time, self.cpu_clock_hz))
    }

    /// Switches the spindles of the physical drives at cycle `now`.
    pub(super) fn switch_spindles(&mut self, on: bool, now: u64) {
        let time = self.drive_time(now);
        let drive = self.drive_select;
        if let Some(engine) = &mut self.rotational {
            engine.switch_motor(on, drive, time);
            self.follow_index_pulses(now);
        }
    }

    /// Turns the physical drives at the speed of the selected media density
    /// from cycle `now` on.
    pub(super) fn follow_media_density(&mut self, now: u64) {
        let time = self.drive_time(now);
        let drive = self.drive_select;
        let density = self.media_density;
        let disks = std::array::from_fn(|drive| {
            self.reachable(drive)
                .map(|mounted| recorded_density(mounted.image()))
        });
        if let Some(engine) = &mut self.rotational {
            engine.change_speed(density, disks, drive, time);
            self.follow_index_pulses(now);
        }
    }

    /// Cycle at which the waiting step of the running command is due.
    pub(super) fn step_cycle(&self) -> Option<u64> {
        let access = &self.rotational.as_ref()?.access;
        if access.step == CommandStep::Idle {
            return None;
        }
        access
            .wait
            .due()
            .map(|time| nanoseconds_to_clock_cycle(time, self.cpu_clock_hz))
    }

    /// Cycle that lies `bytes` byte times after the data request of the current
    /// byte, or `None` when the spindle stops ahead of it.
    pub(super) fn data_request_cycle(&self, bytes: u64) -> Option<u64> {
        let field = self.rotational.as_ref()?.access.field.as_ref()?;
        let position = if self.pio_read_active() {
            field.start + field.travel(self.pio_read_index as u64 + 1 + bytes)
        } else if self.pio_write_accum.is_empty() {
            field.request + field.travel(bytes)
        } else {
            field.start + field.travel(self.pio_write_accum.len() as u64 - 1 + bytes)
        };
        self.spindle()
            .time_at_position(position)
            .map(|time| nanoseconds_to_clock_cycle(time, self.cpu_clock_hz))
    }

    /// Returns the bytes of the field under transfer.
    pub(super) fn field_length(&self) -> Option<usize> {
        let field = self.rotational.as_ref()?.access.field.as_ref()?;
        Some(field.length as usize)
    }

    /// Records the spindle position at which the controller turned idle. An idle
    /// controller keeps its position.
    pub(super) fn note_idle(&mut self, now: u64) {
        if self.rotational.is_none() {
            return;
        }
        let position = self.spindle_position(now);
        let idle_position = &mut self.engine_mut().access.idle_position;
        *idle_position = idle_position.or(Some(position));
    }

    /// Starts the command in the command register at cycle `now`.
    pub(super) fn start_command(&mut self, now: u64) {
        let time = self.drive_time(now);
        let position = self.spindle_position(now);
        let drive = self.drive_select;
        let command = self.command;
        let latencies = *self.latencies();
        let status_delay = latencies.status_nanoseconds(self.encoding());
        self.engine_mut().release_idle_head(position);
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
            let engine = self.engine_mut();
            if command & CMD_HEAD_LOAD != 0 {
                engine.load_head(drive, time);
            } else if command & CMD_VERIFY == 0 {
                engine.access.head.unload();
            }
            engine.schedule(CommandStep::StepPulse, time + delay);
            return;
        }
        let ready = self.drive_ready(now);
        let engine = self.engine_mut();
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
        let access = &mut self.engine_mut().access;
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
        u8::from(self.engine().access.id_crc_error) * STATUS_CRC_ERROR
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
        self.engine_mut().drives[drive].step_pulse(time, direction);
        let step = if seeks {
            CommandStep::StepPulse
        } else {
            CommandStep::StepsDone
        };
        let period = self.latencies().step_period_nanoseconds[usize::from(self.command & 0x03)];
        self.engine_mut().schedule(step, time + period);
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
        let engine = self.engine_mut();
        engine.load_head(drive, time);
        engine.schedule(CommandStep::HeadSettled, time + settle);
    }

    /// Waits for the HLT input and starts the disk access.
    fn check_head(&mut self, now: u64) {
        let readable = self.engine().access.head.readable_at(self.selected_drive());
        if readable > self.drive_time(now) {
            self.engine_mut()
                .schedule(CommandStep::HeadSettled, readable);
        } else {
            self.begin_access(now);
        }
    }

    /// Starts the disk access of the running command with the head on the disk.
    pub(super) fn begin_access(&mut self, now: u64) {
        let writes = matches!(
            self.command_type,
            CommandType::WriteSector | CommandType::WriteTrack
        );
        if writes && let Some(error) = self.write_protect_error() {
            self.fail_command(error, now);
            return;
        }
        match self.command_type {
            CommandType::ReadTrack | CommandType::WriteTrack => self.begin_track(now),
            _ => self.begin_search(now),
        }
    }

    /// Schedules the transfer of a whole track from index pulse to index pulse.
    fn begin_track(&mut self, now: u64) {
        if !self.disk_present() {
            self.await_disk();
            return;
        }
        let position = self.spindle_position(now);
        let drive = self.selected_drive();
        let bytes_per_second = drive.bytes_per_second(self.media_density, self.encoding());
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
            length: u64::from(spindle.cells_per_revolution(bytes_per_second)),
            record_end: end,
        };
        self.engine_mut().access.field = Some(field);
        self.schedule_transfer();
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
        let engine = self.engine_mut();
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
        let engine = self.engine_mut();
        if let Some(field) = &engine.access.field {
            let record_end = field.record_end;
            engine.schedule_at_position(drive, CommandStep::FieldEnd, record_end);
        }
    }

    /// Starts a search at cycle `now` that ends after [`SEARCH_INDEX_PULSES`] or
    /// [`READ_ADDRESS_INDEX_PULSES`].
    fn begin_search(&mut self, now: u64) {
        let position = self.spindle_position(now);
        let pulses = if self.command_type == CommandType::ReadAddress {
            READ_ADDRESS_INDEX_PULSES
        } else {
            SEARCH_INDEX_PULSES
        };
        self.engine_mut().access.search_end = index_position(position, pulses);
        self.search_track(position);
    }

    /// Continues a waiting disk access at cycle `now` with the present
    /// registers, drive, side, density and disk. The count of the index pulses
    /// goes on. A disk that arrives starts the access again.
    pub(super) fn continue_access(&mut self, now: u64) {
        let Some(engine) = &self.rotational else {
            return;
        };
        let step = engine.access.step;
        if !step.needs_disk() {
            return;
        }
        if !self.disk_present() {
            self.await_disk();
        } else if engine.access.wait.awaits_drive_change() {
            self.begin_access(now);
        } else if step.searches() {
            self.search_track(self.spindle_position(now));
        }
    }

    /// Makes a waiting disk access wait for a disk while the selected drive is
    /// empty.
    pub(super) fn hold_without_disk(&mut self) {
        let waits = self
            .rotational
            .as_ref()
            .is_some_and(|engine| engine.access.step.needs_disk());
        if waits && !self.disk_present() {
            self.await_disk();
        }
    }

    /// Makes the disk access wait for a disk. The index sensor of an empty drive
    /// gives no pulses.
    fn await_disk(&mut self) {
        let access = &mut self.engine_mut().access;
        access.step = CommandStep::SearchFailed;
        access.wait = DriveWait::for_drive_change();
    }

    /// Tests the ID fields that pass after `position` and schedules the first one
    /// that the command accepts, or the end of the search. A dump can store a
    /// logical track at another track index. The search of the first record then
    /// selects this track for the whole command. An ID field on it also needs the
    /// selected side as the head number.
    fn search_track(&mut self, position: u64) {
        let drive_select = self.drive_select;
        let Some(image) = self.reachable(drive_select).map(|mounted| mounted.image()) else {
            self.await_disk();
            return;
        };
        let sector_command = matches!(
            self.command_type,
            CommandType::ReadSector | CommandType::WriteSector
        );
        let track_under_head = self.track_index();
        let nearby_track = if self.engine().access.follows_record {
            self.engine().access.nearby_track
        } else if sector_command {
            self.find_command_sector()
                .map(|(track, _)| track)
                .filter(|&track| track != track_under_head)
        } else {
            None
        };
        let track_index = nearby_track.unwrap_or(track_under_head);
        let drive = self.selected_drive();
        let end = self.engine().access.search_end;
        let track = if recorded_density(image) == self.media_density {
            DiskTrack::new(image, track_index, None, drive, self.media_density)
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
            let engine = self.engine_mut();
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
        let engine = self.engine_mut();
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
            STATUS_BUSY, WD17XX_PLATFORM_FM_TOWNS, WD17XX_PLATFORM_X1, Wd17xxFdc, Wd17xxTiming,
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
        floppy_drive::{FD1155D, FD1155D_DUAL_SPEED},
    };

    /// Controller that transfers single bytes.
    type ByteFdc = Wd17xxFdc<WD17XX_PLATFORM_X1>;
    /// Controller that transfers blocks.
    type BlockFdc = Wd17xxFdc<WD17XX_PLATFORM_FM_TOWNS>;

    /// Clock at which one machine cycle lasts one microsecond.
    const CLOCK_HZ: u32 = 1_000_000;
    /// Machine cycles of one revolution at 300 rpm.
    const REVOLUTION: u64 = 200_000;
    /// Cycle of an index pulse at 300 rpm after the spin-up. The spin-up of
    /// 500 ms turns the disk by 1.25 revolutions.
    const INDEX_PULSE: u64 = 650_000;
    /// Machine cycles of one revolution at 360 rpm.
    const HIGH_DENSITY_REVOLUTION: u64 = 166_666;
    /// Cycle of an index pulse at 360 rpm after the spin-up. The spin-up of
    /// 500 ms turns the disk as far as 250 ms at full speed.
    const HIGH_DENSITY_INDEX_PULSE: u64 = 250_000 + 2 * HIGH_DENSITY_REVOLUTION;
    /// Machine cycles of one byte at 250 kbit/s.
    const BYTE: u64 = 32;
    /// Cell after the ID field of the first record: gap 4a, sync, index mark
    /// and gap 1, then sync, mark, ID and CRC.
    const ID_END_CELL: u64 = 80 + 12 + 4 + 50 + 12 + 4 + 4 + 2;
    /// First cell of the data field of the first record, after gap 2, sync and
    /// the data mark.
    const DATA_FIELD_CELL: u64 = ID_END_CELL + 22 + 12 + 4;

    /// Builds one MFM sector on side 0.
    fn sector(cylinder: u8, record: u8, length: usize) -> D88Sector {
        D88Sector {
            cylinder,
            head: 0,
            record,
            size_code: 1,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![record; length],
            source_offset: None,
        }
    }

    /// Builds a disk whose cylinders hold the given sectors on side 0.
    fn disk(media_type: D88MediaType, cylinders: Vec<Vec<D88Sector>>) -> MountedFloppy {
        let tracks = cylinders
            .into_iter()
            .flat_map(|sectors| [Some(sectors), None])
            .collect();
        let disk = D88Disk::from_tracks(String::new(), false, media_type, tracks);
        MountedFloppy::new(FloppyImage::from_d88(disk), None)
    }

    /// Builds a controller with a running motor and a 2D disk in drive 0.
    fn controller(cylinders: Vec<Vec<D88Sector>>) -> ByteFdc {
        let timing = Wd17xxTiming::Rotational(RotationalTiming::fd179x(FD1155D_DUAL_SPEED));
        let mut fdc = Wd17xxFdc::new(CLOCK_HZ, timing);
        fdc.insert(0, disk(D88MediaType::Disk2D, cylinders), 0, 0);
        fdc.set_motor(true, 0);
        fdc
    }

    /// Builds the controller of [`controller`] with one 256-byte sector.
    fn controller_with_sector() -> ByteFdc {
        controller(vec![vec![sector(0, 1, 256)]])
    }

    /// Runs the tasks that are due up to cycle `end`.
    fn run_until(fdc: &mut ByteFdc, end: u64) {
        while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= end) {
            fdc.run_task(cycle);
        }
    }

    /// Runs the tasks until a transfer starts or the command ends. Returns the
    /// cycle reached.
    fn run_to_transfer(fdc: &mut ByteFdc) -> u64 {
        let mut cycle = 0;
        while fdc.busy && fdc.next_drq_cycle().is_none() {
            cycle = fdc.next_task_cycle().expect("the command is scheduled");
            fdc.run_task(cycle);
        }
        cycle
    }

    /// Runs the tasks until the command ends. Returns the cycle reached.
    fn run_to_end(fdc: &mut ByteFdc) -> u64 {
        let mut cycle = 0;
        while fdc.busy {
            cycle = fdc.next_task_cycle().expect("the command is scheduled");
            fdc.run_task(cycle);
        }
        cycle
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
            let mut fdc = controller_with_sector();
            fdc.set_motor(false, INDEX_PULSE);
            let coasting = INDEX_PULSE + 999_000;
            assert_eq!(fdc.read_status(coasting) & STATUS_NOT_READY, 0);
            let stopped = INDEX_PULSE + 1_000_000;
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
            while fdc.engine().access.step != CommandStep::TransferStart {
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
        /// Runs a Type I command and returns the track register and the cylinder.
        fn step(fdc: &mut ByteFdc, command: u8) -> (u8, u8) {
            fdc.write_command(command, INDEX_PULSE);
            run_to_end(fdc);
            (fdc.track_reg, fdc.selected_drive().resting_cylinder())
        }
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
            let next_command = INDEX_PULSE + pulses * REVOLUTION + 1;
            fdc.write_command(0x80, next_command);
            run_until(&mut fdc, next_command + 28);
            let waits_for_head = fdc.next_task_cycle() == Some(next_command + 12_000);
            assert_eq!(waits_for_head, !loaded);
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

        let timing = Wd17xxTiming::Rotational(RotationalTiming::fd179x(FD1155D));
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

    /// Runs the tasks that are due up to cycle `end` and returns the cycles at
    /// which the interrupt line rises. A status read clears the line each time.
    fn interrupt_cycles(fdc: &mut ByteFdc, end: u64) -> Vec<u64> {
        let mut cycles = Vec::new();
        while let Some(cycle) = fdc.next_task_cycle().filter(|&cycle| cycle <= end) {
            fdc.run_task(cycle);
            if fdc.irq_line() {
                cycles.push(cycle);
                fdc.read_status(cycle);
            }
        }
        cycles
    }

    #[test]
    fn the_index_condition_follows_the_spindle() {
        let mut fdc = controller_with_sector();
        fdc.set_irq_enable(true);
        fdc.write_command(0xD4, INDEX_PULSE);
        assert_eq!(
            interrupt_cycles(&mut fdc, INDEX_PULSE + 2 * REVOLUTION),
            [INDEX_PULSE + REVOLUTION, INDEX_PULSE + 2 * REVOLUTION]
        );

        let power_off = INDEX_PULSE + 2 * REVOLUTION + 1;
        fdc.set_motor(false, power_off);
        let stopped = power_off + 1_000_000;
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

        let timing = Wd17xxTiming::Rotational(RotationalTiming::fd179x(FD1155D_DUAL_SPEED));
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
        let mut fdc = controller_with_sector();
        fdc.write_sector_register(9, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let change = INDEX_PULSE + REVOLUTION / 2;
        run_until(&mut fdc, change);
        fdc.set_media_density(MediaDensity::High, change);
        let expected = change + HIGH_DENSITY_REVOLUTION * 9 / 2;
        assert!(run_to_end(&mut fdc).abs_diff(expected) <= 2);
        assert_eq!(fdc.status, STATUS_RECORD_NOT_FOUND);

        let mut fdc = controller_with_sector();
        fdc.write_sector_register(1, 0);
        fdc.write_command(0x80, INDEX_PULSE);
        let change = run_to_transfer(&mut fdc) + 10 * BYTE;
        fdc.set_media_density(MediaDensity::High, change);
        run_to_end(&mut fdc);
        assert_eq!(fdc.status, STATUS_LOST_DATA);
    }

    #[test]
    fn the_index_condition_follows_a_density_change() {
        let mut fdc = controller_with_sector();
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
}
