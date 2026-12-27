//! Execution phase sequencer of a uPD765A and the drives it controls.
//!
//! Time is drive time in nanoseconds. The machine schedules one event at
//! [`FdcSequencer::next_due`], calls [`FdcSequencer::advance`] until nothing
//! is due, and performs each returned [`SequencerAction`]. Three kinds of
//! work can be due: the ready polling after a reset, the seek slots of the
//! four drives, and the step of the data command. The latencies scale with
//! the controller clock: 8 MHz for 2HD and 4.8 MHz for 2DD. The controller
//! also runs at a data rate at which the drive reads no disk. A search then
//! finds no ID. FORMAT TRACK takes its time and leaves the image unchanged, as
//! the image keeps no data rate of a track.
//!
//! A data command runs as a chain of [`SequencerStep`]s. It checks ready and
//! write protect, loads the head when it is unloaded on the drive, then
//! searches the ID fields that pass under the head on the cylinder where the
//! carriage comes to rest. The pitch of the disk selects the image track of
//! that cylinder for every command. The command offers the data field byte by
//! byte at the cells of the track and decides at each sector end between the
//! next sector, the end at a terminal count and End of Cylinder at EOT. The
//! result phase and the interrupt follow the completion latency. A step due at
//! a spindle position keeps that position. When the spindle speed changes, the
//! step takes the new time at which the spindle reaches it. Without a disk, or
//! with a stopped spindle, no index pulse comes and the command waits until a
//! disk arrives, the motor starts or a reset ends it. A drive that loses its
//! ready signal ends the command with Not Ready. Under the forced ready signal
//! a disk that leaves the drive ends the data field of a read with Data Error.
//! It ends the data field of a write and a FORMAT TRACK with Equipment Check.
//! An ID search and a wait for the index start again on the next disk. READ
//! DIAGNOSTIC then waits for the index first. The model assumes that a read or
//! a SCAN that already transferred a sector ends with Data Error when the disk
//! leaves during a later search or at a sector that SK skips.
//!
//! A drive with a signal hold gives no index and no read data for a time after
//! a motor start and after a speed change. A search reads its first ID and
//! counts its index pulses from the end of the hold. The wait of FORMAT TRACK
//! and READ DIAGNOSTIC for the index takes the first index pulse after the
//! hold. When a hold begins during a search or during this wait, the search or
//! the wait starts again at the end of the hold. A READ DIAGNOSTIC that still
//! searches its first ID waits for the index again. While the motor of such a
//! drive is off, the search and the wait last until the motor starts.
//!
//! A changed data rate starts a search or a wait for the index again in the same
//! way, at the time of the change. The count of the index pulses begins again
//! with each restart.
//!
//! The model assumes that a data field or a format track in progress continues
//! during a hold. After a speed change its bytes follow the data rate at the
//! new speed. The end of the field keeps its spindle position. A transfer
//! without DMA can then end with Overrun.
//!
//! The search sees only the ID fields in the recording mode of the command. The
//! fields in the other mode pass the head and take their time. A sector of 128
//! bytes marked as MFM fits both modes, as image formats do not keep the mode
//! of such sectors reliably. The search compares C, H, R and N of each ID with
//! the command and takes the first match that passes the head, so of two equal
//! IDs the nearer one answers. The data field holds 128 bytes shifted left by
//! the N of the command. Its bytes follow the data rate from the first cell of
//! the field, also past the end of the revolution when the field is longer than
//! the track. Bytes past the recorded data read as the CRC of the field and
//! then as gap bytes.
//!
//! Each sector of the image carries its data address mark and the defect its
//! D88 status records. A data address mark of the other type than the
//! command expects sets Control Mark. With SK the command skips the sector
//! after the mark. Without SK the sector transfers and the command ends after
//! it. A CRC error in the ID ends READ DATA and WRITE DATA after the ID field
//! with Data Error. A CRC error in the data field lets the whole field pass
//! and ends the command after the data CRC with Data Error in ST1 and ST2.
//! Without a data address mark the controller searches for it for 62 bytes
//! after the ID field in MFM and 23 bytes in FM, the window of MAME, and ends
//! with Missing Address Mark in ST1 and ST2. An ID without a
//! readable address mark never matches, and the search for its sector ends
//! with Missing Address Mark, the result the D88 status records.
//!
//! SCAN takes the marks and the defects of READ DATA. It requests the host
//! bytes like WRITE DATA, three byte cells ahead of the disk byte they compare
//! with, and completes with the latency of READ DATA. The verdict falls after
//! the data CRC. Bytes past the recorded data compare like they read, and a
//! sector without recorded data never meets the condition.
//!
//! READ DIAGNOSTIC waits for the index pulse and then reads every readable
//! ID that passes, one sector after the other. An ID other than the C, H, R
//! and N of the command sets No Data, a CRC error sets Data Error, and the
//! command goes on. R advances after each sector, as in Common Source Code
//! Project. The command ends after EOT
//! sectors with End of Cylinder or at a terminal count.
//!
//! The internal timer ticks once per step rate unit. SEEK and RECALIBRATE
//! decide after the command decode and then act on the ticks. On each tick
//! the seek compares the cylinder with the target, or RECALIBRATE tests Track
//! 0, then steps or ends. The step period is 16 - SRT units. The Seek End
//! interrupt follows the seek end latency after the last compare. RECALIBRATE
//! gives up with Equipment Check after the step limit of the controller: 77
//! steps on a uPD765A and 255 on a uPD72065. Seeks on different drives
//! overlap. The controller holds one status per drive, and
//! a Seek End replaces an untaken ready line change. A Seek End that comes
//! while the controller is busy with a command waits until it is idle.
//!
//! The head load time (HLT) delays the first data command on a drive whose
//! head is unloaded. The head stays loaded for the head unload time (HUT)
//! after a data command. A step pulse unloads the head.
//!
//! A reset ends every operation and holds the ready polling. After the
//! release the controller polls the ready lines once, reports every drive
//! with RDY active and restarts the timer. A standby stops the controller
//! clock and pauses its operations.

mod reset;
mod seek;
mod terminal_count;
mod timing;

use std::borrow::Cow;

pub use seek::{SecondPulse, SeekSlotState, SeekStep, StepWidth};
pub use timing::{ControllerDataRate, SequencerLatencies, SequencerTiming};

use super::{
    FdcCommand, FdcPhase, MSR_DIO, MSR_RQM, ST0_EQUIPMENT_CHECK, ST0_NOT_READY, ST1_DATA_ERROR,
    ST1_END_OF_CYLINDER, ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST1_NOT_WRITABLE, ST1_OVERRUN,
    ST2_CONTROL_MARK, ST2_DATA_ERROR, ST2_MISSING_DATA_ADDRESS_MARK, Upd765aFdc,
    missing_sector::{identifier_readable, search_status, sector_identifier},
};
use crate::{
    floppy::{
        FloppyImage,
        d88::{D88Sector, SectorDefect},
    },
    floppy_drive::{
        CRC_BYTES, FloppyDrive, MAX_STATE_TIME_OR_POSITION, MediaDensity,
        POSITION_UNITS_PER_REVOLUTION, RecordedSector, TrackEncoding, TrackLayout,
        disk_access::{
            AccessMode, DiskTrack, DriveWait, index_position, recorded_access_mode,
            recorded_density,
        },
    },
};

/// Drives a uPD765A addresses through its unit select lines.
pub const DRIVE_COUNT: usize = 4;

/// Index pulses an ID search waits for before it gives up.
const ID_SEARCH_INDEX_PULSES: u64 = 2;

/// Index pulses the first ID search of READ DIAGNOSTIC waits for after the
/// index pulse that starts it: the datasheet ends it at the second index
/// pulse it encounters.
const DIAGNOSTIC_SEARCH_INDEX_PULSES: u64 = 1;

/// Byte cells after an MFM ID field in which the controller searches for the
/// data address mark. MAME upd765.cpp gives up after 62 bytes in MFM and
/// after 23 bytes in FM.
const MFM_DATA_MARK_SEARCH_BYTES: u32 = 62;

/// Byte cells after an FM ID field in which the controller searches for the
/// data address mark.
const FM_DATA_MARK_SEARCH_BYTES: u32 = 23;

/// Generator polynomial of the CRC of the ID and data fields, x^16 + x^12 +
/// x^5 + 1 from the preset FFFFh (uPD765A datasheet).
const CRC_POLYNOMIAL: u16 = 0x1021;

/// Sync byte an MFM address mark follows three times. The CRC covers them.
const MFM_SYNC_BYTE: u8 = 0xA1;

/// Data address mark.
const DATA_ADDRESS_MARK: u8 = 0xFB;

/// Deleted data address mark.
const DELETED_DATA_ADDRESS_MARK: u8 = 0xF8;

/// Byte a read returns past the recorded data of an MFM sector: the gap 3
/// fill byte.
const MFM_GAP_BYTE: u8 = 0x4E;

/// Byte a read returns past the recorded data of an FM sector: the gap 3
/// fill byte.
const FM_GAP_BYTE: u8 = 0xFF;

/// Size code limit of the sector length computation.
pub const MAX_SIZE_CODE: u8 = 7;

/// Bytes of a sector with size code 0. Size code N holds this unit shifted
/// left by N.
const SECTOR_LENGTH_UNIT: usize = 128;

/// Bytes of one sector ID in the FORMAT TRACK transfer: C, H, R and N.
pub const FORMAT_ID_BYTES: usize = 4;

/// Largest sector count parameter of FORMAT TRACK.
const MAX_FORMAT_SECTORS: usize = 255;

/// Highest slot of a sector on a track. The image formats count the sectors
/// of a track in 16 bits.
const MAX_SECTOR_SLOT: usize = u16::MAX as usize;

/// HLT units of the HLT value 0.
const UPD765A_HEAD_LOAD_ZERO_UNITS: u64 = 128;

/// HUT units of the HUT value 0.
const UPD765A_HEAD_UNLOAD_ZERO_UNITS: u64 = 16;

/// Drive time that represents "never" in the runtime state.
const NEVER: u64 = MAX_STATE_TIME_OR_POSITION;

save_state::runtime_state_enum! {
/// Step of the sequencer that runs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerStep {
    /// No execution phase runs.
    Idle = 0,
    /// The command is decoded: checks and the first ID search.
    Start = 1,
    /// The CRC of the searched ID field passed the head.
    IdFound = 2,
    /// A data byte is due.
    DataByte = 3,
    /// The CRC of the data field passed the head.
    SectorEnd = 4,
    /// The machine stored the written sector.
    SectorStored = 5,
    /// The index pulse that starts a FORMAT TRACK arrives.
    FormatIndex = 6,
    /// An ID byte of FORMAT TRACK is due.
    FormatIdByte = 7,
    /// The index pulse that ends a FORMAT TRACK arrives.
    FormatEnd = 8,
    /// The result phase begins.
    Complete = 9,
    /// The interrupt rises.
    Interrupt = 10,
    /// The head load time of a data command ends, or the disk a command waits
    /// for arrives.
    HeadLoad = 11,
    /// The index pulse that ends an ID search without the searched ID
    /// arrives, or the ID that ends the search for a missing data address
    /// mark.
    SearchEnd = 13,
    /// The data address mark of a sector that SK skips passed the head.
    SectorSkipped = 14,
    /// The index pulse that starts READ DIAGNOSTIC arrives.
    DiagnosticIndex = 15,
}}

save_state::runtime_state! {
/// Authoritative state of an execution phase sequencer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdcSequencerState {
    /// Step that runs next.
    pub step: SequencerStep,
    /// Wait that ends when the step is due.
    pub wait: DriveWait,
    /// Drive time from which the drive gives the index, as it was at the start of
    /// the last ID search or index wait, in nanoseconds. It is `None` when the
    /// drive gave no signals.
    pub index_start_nanoseconds: Option<u64>,
    /// Data rate at the start of the last ID search or index wait, or `None`
    /// before the first one of a command.
    pub search_data_rate: Option<ControllerDataRate>,
    /// Number of the drive at the start of the last ID search or index wait.
    pub search_drive: usize,
    /// Track whose sectors the search and the transfer use.
    pub track_index: usize,
    /// Slot of the found sector on that track.
    pub sector_slot: usize,
    /// Recorded bytes per second of the track.
    pub bytes_per_second: u32,
    /// Spindle position of the first cell of the data field, or of the index
    /// pulse that starts a FORMAT TRACK.
    pub data_start_position: u64,
    /// Spindle position after the last data byte.
    pub data_end_position: u64,
    /// Spindle position after the data CRC.
    pub crc_end_position: u64,
    /// Bytes offered in the current field.
    pub byte_index: usize,
    /// Bytes of the current field.
    pub byte_count: usize,
    /// Whether the command completes with abnormal termination.
    pub abnormal: bool,
    /// ST0 bits of the completion.
    pub completion_st0: u8,
    /// ST1 bits of the completion.
    pub completion_st1: u8,
    /// ST2 bits of the completion.
    pub completion_st2: u8,
    /// ST1 bits that the sectors before the current one set: No Data and Data
    /// Error of READ DIAGNOSTIC.
    pub accumulated_st1: u8,
    /// ST2 bits that the sectors before the current one set: Control Mark, and
    /// Data Error in Data Field of READ DIAGNOSTIC.
    pub accumulated_st2: u8,
    /// ST1 bits of the current sector that do not end the command.
    pub sector_st1: u8,
    /// ST2 bits of the current sector that do not end the command.
    pub sector_st2: u8,
    /// Sectors READ DIAGNOSTIC has read, counted modulo 256.
    pub diagnostic_sectors: u8,
    /// Drive time until which the main status register shows the controller
    /// busy with a command or result byte, in nanoseconds.
    pub status_busy_until_nanoseconds: u64,
    /// Whether the active command runs at the double density data rate and
    /// its controller clock.
    pub double_density: bool,
    /// MFM bits per second of an active command that runs at a data rate at
    /// which the drive reads no disk.
    pub unmatched_bits_per_second: Option<u32>,
    /// Seek of each drive.
    pub seek_slots: [SeekSlotState; DRIVE_COUNT],
    /// Second step pulse that the drive interface owes each drive.
    pub second_pulses: [Option<SecondPulse>; DRIVE_COUNT],
    /// Drive whose head the controller loads.
    pub head_loaded_drive: Option<usize>,
    /// Drive time at which the head unloads in nanoseconds.
    pub head_unload_nanoseconds: u64,
    /// Whether the ready polling after a reset release is due.
    pub reset_poll_pending: bool,
    /// Drive time of the ready polling after a reset release in nanoseconds.
    pub reset_poll_nanoseconds: u64,
    /// Drive time of a tick of the internal timer in nanoseconds. The ticks
    /// follow every step rate unit from it.
    pub tick_origin_nanoseconds: u64,
    /// Drive time at which a standby stopped the controller clock in
    /// nanoseconds.
    pub standby_since_nanoseconds: Option<u64>,
}}

/// Origin of the drive select lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveSelect {
    /// The unit select lines of the controller select the drive.
    UnitSelect,
    /// A register of the machine selects the drive for every unit select.
    Register {
        /// Number of the drive whose spindle and head serve a data command.
        drive: usize,
        /// Whether the drive takes step pulses, reads, writes and gives its Track
        /// 0 signal.
        selected: bool,
    },
}

/// Drives of the controller and the medium of the active command.
pub struct SequencerMedium<'a> {
    /// Disk in the drive of the active command, or `None` without a disk.
    pub image: Option<&'a FloppyImage>,
    /// Drives of the machine.
    pub drives: &'a mut [FloppyDrive; DRIVE_COUNT],
    /// Origin of the drive select lines.
    pub drive_select: DriveSelect,
    /// Data rate the controller runs at.
    pub data_rate: ControllerDataRate,
    /// Access mode of a drive with 1.44 MB access, or `None` for a drive that
    /// reads every track of the data rate.
    pub access_mode: Option<AccessMode>,
}

impl SequencerMedium<'_> {
    /// Returns the number of the drive that serves a data command on a unit
    /// select.
    fn drive_number(&self, unit: usize) -> usize {
        match self.drive_select {
            DriveSelect::UnitSelect => unit,
            DriveSelect::Register { drive, .. } => drive % DRIVE_COUNT,
        }
    }

    /// Returns the drive that takes the step pulses of a unit select, or `None`
    /// when no drive is selected.
    fn stepped_drive(&mut self, unit: usize) -> Option<&mut FloppyDrive> {
        match self.drive_select {
            DriveSelect::UnitSelect => Some(&mut self.drives[unit]),
            DriveSelect::Register { drive, selected } => {
                selected.then(|| &mut self.drives[drive % DRIVE_COUNT])
            }
        }
    }

    /// Returns the drive and the medium of the active data command.
    fn active(&mut self, fdc: &Upd765aFdc) -> ActiveMedium<'_> {
        let unit = fdc.current_drive();
        let drive_number = self.drive_number(unit);
        ActiveMedium {
            image: self.image,
            drive_number,
            selected: match self.drive_select {
                DriveSelect::UnitSelect => true,
                DriveSelect::Register { selected, .. } => selected,
            },
            drive: &mut self.drives[drive_number],
            data_rate: self.data_rate,
            access_mode: self.access_mode,
            ready: FdcSequencer::ready_input(fdc, unit),
        }
    }
}

/// Drive and medium of the active data command.
struct ActiveMedium<'a> {
    image: Option<&'a FloppyImage>,
    drive_number: usize,
    /// Whether the machine selects the drive.
    selected: bool,
    drive: &'a mut FloppyDrive,
    data_rate: ControllerDataRate,
    access_mode: Option<AccessMode>,
    ready: bool,
}

/// Item of the sequencer that is due next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DueItem {
    SecondPulse(usize),
    ResetPoll,
    Seek(usize),
    Data,
}

/// What the machine does after a sequencer step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerAction {
    /// Nothing.
    None,
    /// A data byte is due in the data register. In DMA mode the machine moves
    /// it at once and signals a terminal count to the controller. In non-DMA
    /// mode the byte waits with RQM set until the host services it.
    TransferByte,
    /// The written sector in the controller FIFO is complete: store it in
    /// the slot of the sector the controller found.
    StoreSector {
        /// Track that holds the sector.
        track_index: usize,
        /// Slot of the sector on that track.
        slot: usize,
        /// Whether the data field carries a deleted data address mark.
        deleted_mark: bool,
    },
    /// FORMAT TRACK reached the index: the IDs in the controller FIFO replace
    /// the sectors of the track under the head.
    FormatTrack {
        /// Drive cylinder on which the carriage rests.
        cylinder: u8,
        /// Selected head.
        head: u8,
    },
    /// The controller sent a step pulse to the drives. The second pulse of a step
    /// over two cylinders has no action.
    StepPulse,
    /// The controller raises its interrupt.
    Interrupt,
}

/// Execution phase sequencer of one controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdcSequencer {
    timing: SequencerTiming,
    state: FdcSequencerState,
}

impl FdcSequencer {
    /// Creates an idle sequencer with the given timing. The head is unloaded,
    /// and the internal timer ticks from drive time zero.
    pub fn new(timing: SequencerTiming) -> Self {
        Self {
            timing,
            state: FdcSequencerState {
                step: SequencerStep::Idle,
                wait: DriveWait::at_time(0),
                index_start_nanoseconds: None,
                search_data_rate: None,
                search_drive: 0,
                track_index: 0,
                sector_slot: 0,
                bytes_per_second: 0,
                data_start_position: 0,
                data_end_position: 0,
                crc_end_position: 0,
                byte_index: 0,
                byte_count: 0,
                abnormal: false,
                completion_st0: 0,
                completion_st1: 0,
                completion_st2: 0,
                accumulated_st1: 0,
                accumulated_st2: 0,
                sector_st1: 0,
                sector_st2: 0,
                diagnostic_sectors: 0,
                status_busy_until_nanoseconds: 0,
                double_density: false,
                unmatched_bits_per_second: None,
                seek_slots: std::array::from_fn(|_| SeekSlotState::idle()),
                second_pulses: std::array::from_fn(|_| None),
                head_loaded_drive: None,
                head_unload_nanoseconds: 0,
                reset_poll_pending: false,
                reset_poll_nanoseconds: 0,
                tick_origin_nanoseconds: 0,
                standby_since_nanoseconds: None,
            },
        }
    }

    /// Captures the runtime state.
    pub fn capture_state(&self) -> FdcSequencerState {
        self.state.clone()
    }

    /// Validates a runtime state for the controller the sequencer drives.
    pub fn validate_state(
        state: &FdcSequencerState,
        fdc: &Upd765aFdc,
    ) -> Result<(), save_state::StateValidationError> {
        let uses_byte_cells = matches!(
            state.step,
            SequencerStep::IdFound
                | SequencerStep::DataByte
                | SequencerStep::SectorEnd
                | SequencerStep::FormatIdByte
        );
        let formatting = state.step == SequencerStep::FormatIdByte;
        let searching = matches!(
            state.step,
            SequencerStep::IdFound
                | SequencerStep::SearchEnd
                | SequencerStep::FormatIndex
                | SequencerStep::DiagnosticIndex
        );
        if state.byte_index > state.byte_count
            || (uses_byte_cells && state.bytes_per_second == 0)
            || (formatting
                && (!state.byte_count.is_multiple_of(FORMAT_ID_BYTES)
                    || state.byte_count > MAX_FORMAT_SECTORS * FORMAT_ID_BYTES))
            || !state.wait.within_state_limits()
            || state
                .index_start_nanoseconds
                .is_some_and(|start| start > MAX_STATE_TIME_OR_POSITION)
            || state.status_busy_until_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.crc_end_position > MAX_STATE_TIME_OR_POSITION
            || state.data_start_position > state.data_end_position
            || state.data_end_position > state.crc_end_position
        {
            return Err(save_state::StateValidationError::new(
                "floppy sequencer position is invalid",
            ));
        }
        if state
            .seek_slots
            .iter()
            .any(|slot| slot.is_invalid(fdc.recalibrate_step_limit))
            || state
                .second_pulses
                .iter()
                .flatten()
                .any(|pulse| pulse.due_nanoseconds > MAX_STATE_TIME_OR_POSITION)
            || state
                .head_loaded_drive
                .is_some_and(|drive| drive >= DRIVE_COUNT)
            || state.head_unload_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.reset_poll_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.unmatched_bits_per_second == Some(0)
            || state.search_data_rate == Some(ControllerDataRate::Unmatched(0))
            || state.search_drive >= DRIVE_COUNT
            || (searching && state.search_data_rate.is_none())
            || state.tick_origin_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state
                .standby_since_nanoseconds
                .is_some_and(|since| since > MAX_STATE_TIME_OR_POSITION)
        {
            return Err(save_state::StateValidationError::new(
                "floppy sequencer seek or head state is invalid",
            ));
        }
        if state.sector_slot > MAX_SECTOR_SLOT {
            return Err(save_state::StateValidationError::new(
                "floppy sequencer sector slot is invalid",
            ));
        }
        Ok(())
    }

    /// Restores the runtime state.
    pub fn restore_state(&mut self, state: FdcSequencerState) {
        self.state = state;
    }

    /// Starts the execution phase of a data command whose last byte arrived
    /// at `now`. The command keeps the latencies of the controller clock of
    /// `data_rate`, the data rate selected at this time.
    pub fn start(&mut self, now: u64, data_rate: ControllerDataRate) {
        self.reset_data_state();
        match data_rate {
            ControllerDataRate::Density(density) => {
                self.state.double_density = density == MediaDensity::Double;
            }
            ControllerDataRate::Unmatched(bits_per_second) => {
                self.state.unmatched_bits_per_second = Some(bits_per_second);
            }
        }
        self.state.step = SequencerStep::Start;
        self.state.wait =
            DriveWait::at_time(now.saturating_add(self.latencies().execution_start_nanoseconds));
    }

    /// Clears the state of the data command and keeps the seeks, the head,
    /// the reset polling, the timer and the busy time.
    fn reset_data_state(&mut self) {
        let mut fresh = Self::new(self.timing).state;
        fresh.status_busy_until_nanoseconds = self.state.status_busy_until_nanoseconds;
        fresh.seek_slots = self.state.seek_slots.clone();
        fresh.second_pulses = self.state.second_pulses.clone();
        fresh.head_loaded_drive = self.state.head_loaded_drive;
        fresh.head_unload_nanoseconds = self.state.head_unload_nanoseconds;
        fresh.reset_poll_pending = self.state.reset_poll_pending;
        fresh.reset_poll_nanoseconds = self.state.reset_poll_nanoseconds;
        fresh.tick_origin_nanoseconds = self.state.tick_origin_nanoseconds;
        self.state = fresh;
    }

    /// Returns the latencies of the active command.
    fn latencies(&self) -> SequencerLatencies {
        let data_rate = match self.state.unmatched_bits_per_second {
            Some(bits_per_second) => ControllerDataRate::Unmatched(bits_per_second),
            None if self.state.double_density => ControllerDataRate::Density(MediaDensity::Double),
            None => ControllerDataRate::Density(MediaDensity::High),
        };
        self.timing.latencies(data_rate)
    }

    /// Returns the drive time of the next step, or `None` while nothing is
    /// due.
    pub fn next_due(&self) -> Option<u64> {
        self.next_item().map(|(due, _)| due)
    }

    /// Returns the item that is due next with its drive time. The second
    /// pulses go first, then the reset polling, then the seeks in drive order,
    /// then the data command. Only the second pulses are due during a standby.
    fn next_item(&self) -> Option<(u64, DueItem)> {
        let mut next: Option<(u64, DueItem)> = None;
        let mut consider = |due: u64, item: DueItem| {
            if next.is_none_or(|(earliest, _)| due < earliest) {
                next = Some((due, item));
            }
        };
        for (drive, pulse) in self.state.second_pulses.iter().enumerate() {
            if let Some(pulse) = pulse {
                consider(pulse.due_nanoseconds, DueItem::SecondPulse(drive));
            }
        }
        if self.state.standby_since_nanoseconds.is_some() {
            return next;
        }
        if self.state.reset_poll_pending {
            consider(self.state.reset_poll_nanoseconds, DueItem::ResetPoll);
        }
        for (drive, slot) in self.state.seek_slots.iter().enumerate() {
            if slot.step != SeekStep::Idle {
                consider(slot.due_nanoseconds, DueItem::Seek(drive));
            }
        }
        if self.state.step != SequencerStep::Idle
            && let Some(due) = self.state.wait.due()
        {
            consider(due, DueItem::Data);
        }
        next
    }

    /// Runs the item that is due at `now`, if any, and returns the action of
    /// the machine. A data command step stops when the controller left the
    /// execution phase, for example after a reset.
    pub fn advance(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> SequencerAction {
        let Some((due, item)) = self.next_item() else {
            return SequencerAction::None;
        };
        if due > now {
            return SequencerAction::None;
        }
        match item {
            DueItem::SecondPulse(drive) => {
                self.send_second_pulse(drive, due, fdc, medium);
                SequencerAction::None
            }
            DueItem::ResetPoll => self.poll_after_reset(fdc),
            DueItem::Seek(drive) => self.advance_seek(drive, fdc, medium),
            DueItem::Data => {
                if self.state.step == SequencerStep::Start {
                    self.leave_other_head(due, fdc, medium);
                }
                let mut active = medium.active(fdc);
                self.advance_data(fdc, &mut active)
            }
        }
    }

    /// Runs the due step of the data command.
    fn advance_data(
        &mut self,
        fdc: &mut Upd765aFdc,
        medium: &mut ActiveMedium<'_>,
    ) -> SequencerAction {
        if self.state.step != SequencerStep::Interrupt && fdc.state.phase != FdcPhase::Execution {
            self.state.step = SequencerStep::Idle;
            return SequencerAction::None;
        }
        match self.state.step {
            SequencerStep::Idle => SequencerAction::None,
            SequencerStep::Start => {
                self.begin_command(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::HeadLoad => {
                self.begin_first_step(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::IdFound => {
                self.on_id_found(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::DataByte => self.offer_data_byte(fdc, medium),
            SequencerStep::SectorEnd => self.end_sector(fdc, medium),
            SequencerStep::SectorStored => {
                self.decide_after_sector(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::FormatIndex => {
                self.begin_format(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::FormatIdByte => self.offer_format_byte(fdc, medium),
            SequencerStep::FormatEnd => {
                let at = self.state.wait.time_nanoseconds;
                self.schedule_completion(fdc, at, false, 0, 0, 0);
                if medium.data_rate.readable_density().is_none() {
                    return SequencerAction::None;
                }
                SequencerAction::FormatTrack {
                    cylinder: medium.drive.resting_cylinder(),
                    head: fdc.selected_head(),
                }
            }
            SequencerStep::SearchEnd => {
                let at = self.state.wait.time_nanoseconds;
                let (st1, st2) = (self.state.completion_st1, self.state.completion_st2);
                self.schedule_completion(fdc, at, true, 0, st1, st2);
                SequencerAction::None
            }
            SequencerStep::SectorSkipped => {
                self.decide_after_sector(fdc, medium);
                SequencerAction::None
            }
            SequencerStep::DiagnosticIndex => {
                let now = self.state.wait.time_nanoseconds;
                self.search(now, fdc, medium, DIAGNOSTIC_SEARCH_INDEX_PULSES);
                SequencerAction::None
            }
            SequencerStep::Complete => {
                self.complete(fdc);
                SequencerAction::None
            }
            SequencerStep::Interrupt => {
                self.state.step = SequencerStep::Idle;
                SequencerAction::Interrupt
            }
        }
    }

    /// Follows a change of the spindle speed, the data rate or the disk at
    /// `now`: a motor start or stop, or a disk insertion. A step due at a
    /// spindle position takes the time at which the spindle now reaches it, and
    /// waits for the rotation when the spindle stops before it. A search or a
    /// wait for the index starts again when a signal hold began or the data rate
    /// changed. The model assumes that a new data rate has no effect on a data
    /// field in progress: the sector keeps its rate up to its end. A command that
    /// waits for a disk starts its search. A command whose drive lost the ready
    /// signal ends with Not Ready. The interrupt code of abnormal termination in
    /// this status is an assumption. [`Self::follow_removal`] handles a disk that
    /// left the drive under the forced ready signal. During a standby the command
    /// keeps its state.
    pub fn follow_spindle(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        if fdc.state.phase != FdcPhase::Execution || self.state.standby_since_nanoseconds.is_some()
        {
            return;
        }
        if self.lost_ready_signal(fdc) {
            self.schedule_completion(fdc, now, true, ST0_NOT_READY, 0, 0);
            return;
        }
        if medium.image.is_none() && self.follow_removal(now, fdc) {
            return;
        }
        let active = medium.active(fdc);
        if self.follow_lost_drive(now, fdc, &active) {
            return;
        }
        if self.state.step == SequencerStep::HeadLoad && self.state.wait.awaits_drive_change() {
            self.state.wait = DriveWait::at_time(now);
            self.begin_first_step(fdc, &active);
        } else if !self.restart_after_drive_change(now, fdc, &active) {
            self.state.wait.follow(active.drive.spindle());
        }
    }

    /// Follows the loss of the drive at `now` during a data field or a format track
    /// in progress. The drive is lost when the machine selects another drive or
    /// none. A drive with a signal hold also gives no read data once its motor is
    /// off. The model assumes that a read or a SCAN then ends with Data Error, and
    /// that a write or a format on a drive without a select ends with Equipment
    /// Check. Returns `false` when the step keeps its time.
    fn follow_lost_drive(&mut self, now: u64, fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) -> bool {
        let writes = matches!(
            fdc.state.active_command,
            FdcCommand::WriteData | FdcCommand::FormatTrack
        );
        let deselected = self.state.search_drive != medium.drive_number || !medium.selected;
        let lost_read_data = !writes && medium.drive.signal_start().is_none();
        if !deselected && !lost_read_data {
            return false;
        }
        match self.state.step {
            SequencerStep::DataByte
            | SequencerStep::SectorEnd
            | SequencerStep::SectorSkipped
            | SequencerStep::FormatIdByte
            | SequencerStep::FormatEnd => {
                let (st0, st1, st2) = if writes {
                    (ST0_EQUIPMENT_CHECK, 0, 0)
                } else {
                    (0, ST1_DATA_ERROR, ST2_DATA_ERROR)
                };
                self.schedule_completion(fdc, now, true, st0, st1, st2);
                true
            }
            SequencerStep::Idle
            | SequencerStep::Start
            | SequencerStep::IdFound
            | SequencerStep::SectorStored
            | SequencerStep::FormatIndex
            | SequencerStep::Complete
            | SequencerStep::Interrupt
            | SequencerStep::HeadLoad
            | SequencerStep::SearchEnd
            | SequencerStep::DiagnosticIndex => false,
        }
    }

    /// Starts an ID search or a wait for the index again when the drive began to
    /// withhold the index or lost its signals since the start of the step, or when
    /// the data rate or the selected drive differs from the one at that time. READ
    /// DIAGNOSTIC reads its first sector after an index pulse. Its search for the
    /// first ID returns to the wait for the index. Returns `false` when the step
    /// keeps its position.
    fn restart_after_drive_change(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> bool {
        if self.state.index_start_nanoseconds == medium.drive.index_start()
            && self.state.search_data_rate == Some(medium.data_rate)
            && self.state.search_drive == medium.drive_number
        {
            return false;
        }
        self.restart_waiting_step(now, fdc, medium)
    }

    /// Follows a step pulse at `now`. An ID search or a wait for the index of the
    /// data command starts again when the pulse made its drive withhold the index.
    /// During a standby the command keeps its state.
    fn follow_step_pulse(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        if fdc.state.phase != FdcPhase::Execution || self.state.standby_since_nanoseconds.is_some()
        {
            return;
        }
        let active = medium.active(fdc);
        if self.state.index_start_nanoseconds != active.drive.index_start() {
            self.restart_waiting_step(now, fdc, &active);
        }
    }

    /// Starts an ID search or a wait for the index again at `now`. Returns `false`
    /// for any other step.
    fn restart_waiting_step(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> bool {
        match self.state.step {
            SequencerStep::IdFound
            | SequencerStep::SearchEnd
            | SequencerStep::FormatIndex
            | SequencerStep::DiagnosticIndex => {
                self.restart_search(now, fdc, medium);
                true
            }
            SequencerStep::Idle
            | SequencerStep::Start
            | SequencerStep::HeadLoad
            | SequencerStep::DataByte
            | SequencerStep::SectorEnd
            | SequencerStep::SectorStored
            | SequencerStep::SectorSkipped
            | SequencerStep::FormatIdByte
            | SequencerStep::FormatEnd
            | SequencerStep::Complete
            | SequencerStep::Interrupt => false,
        }
    }

    /// Starts the ID search or the wait for the index of the command again at
    /// `now`. READ DIAGNOSTIC reads its first sector after an index pulse.
    fn restart_search(&mut self, now: u64, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        if fdc.state.active_command == FdcCommand::FormatTrack {
            self.await_next_index(medium, now, SequencerStep::FormatIndex);
        } else if Self::reads_diagnostic(fdc) && self.state.diagnostic_sectors == 0 {
            self.await_next_index(medium, now, SequencerStep::DiagnosticIndex);
        } else {
            self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
        }
    }

    /// Follows a disk that left the drive at `now`. The search and the wait for
    /// the index get no more index pulses and wait for the next disk. The data
    /// field of a write or a format track in progress ends with Equipment
    /// Check, as the drive reports a fault. The fault signal is an assumption.
    /// A read or a SCAN that already transferred a sector ends with Data Error.
    /// Returns `false` for a step that keeps its time.
    fn follow_removal(&mut self, now: u64, fdc: &Upd765aFdc) -> bool {
        let writes = matches!(
            fdc.state.active_command,
            FdcCommand::WriteData | FdcCommand::FormatTrack
        );
        let transferred = self.state.byte_count > 0;
        match self.state.step {
            SequencerStep::IdFound | SequencerStep::SearchEnd | SequencerStep::SectorSkipped
                if transferred && !writes =>
            {
                self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, ST2_DATA_ERROR);
                true
            }
            SequencerStep::IdFound
            | SequencerStep::SearchEnd
            | SequencerStep::FormatIndex
            | SequencerStep::DiagnosticIndex => {
                self.await_disk();
                true
            }
            SequencerStep::DataByte
            | SequencerStep::SectorEnd
            | SequencerStep::FormatIdByte
            | SequencerStep::FormatEnd => match fdc.state.active_command {
                FdcCommand::WriteData | FdcCommand::FormatTrack => {
                    self.schedule_completion(fdc, now, true, ST0_EQUIPMENT_CHECK, 0, 0);
                    true
                }
                FdcCommand::ReadData | FdcCommand::ReadId | FdcCommand::Scan | FdcCommand::None => {
                    false
                }
            },
            SequencerStep::Idle
            | SequencerStep::Start
            | SequencerStep::HeadLoad
            | SequencerStep::SectorStored
            | SequencerStep::SectorSkipped
            | SequencerStep::Complete
            | SequencerStep::Interrupt => false,
        }
    }

    /// Returns whether the drive of a running data command is no longer ready.
    fn lost_ready_signal(&self, fdc: &Upd765aFdc) -> bool {
        !matches!(
            self.state.step,
            SequencerStep::Idle | SequencerStep::Complete | SequencerStep::Interrupt
        ) && !Self::ready_input(fdc, fdc.current_drive())
    }

    /// Returns whether the RDY input of the controller is active for a drive.
    /// The forced ready signal and a pull-up hold it active on all four unit
    /// selects.
    fn ready_input(fdc: &Upd765aFdc, drive: usize) -> bool {
        fdc.ready_input_held() || fdc.drive_ready(drive)
    }

    /// Ends the head load at the end of the head unload time, at `now` at the
    /// latest. The head unload time does not run during a standby.
    fn unload_head(&mut self, now: u64, drives: &mut [FloppyDrive; DRIVE_COUNT]) {
        let Some(drive) = self.state.head_loaded_drive.take() else {
            return;
        };
        let counted_until = self.state.standby_since_nanoseconds.unwrap_or(now);
        let unload = self.state.head_unload_nanoseconds;
        drives[drive].unload_head(if unload <= counted_until { unload } else { now });
    }

    /// Ends the head load at the start of a data command at `now` when the head
    /// unload time is over or when the command selects another drive.
    fn leave_other_head(&mut self, now: u64, fdc: &Upd765aFdc, medium: &mut SequencerMedium<'_>) {
        let drive = medium.drive_number(fdc.current_drive());
        if self.state.head_loaded_drive != Some(drive) || now >= self.state.head_unload_nanoseconds
        {
            self.unload_head(now, medium.drives);
        }
    }

    /// Returns the head load time of the active command.
    fn head_load_nanoseconds(&self, fdc: &Upd765aFdc) -> u64 {
        let units = match fdc.state.hlt & 0x7F {
            0 => UPD765A_HEAD_LOAD_ZERO_UNITS,
            value => u64::from(value),
        };
        units * self.latencies().head_load_unit_nanoseconds
    }

    /// Returns the head unload time of the active command.
    fn head_unload_nanoseconds(&self, fdc: &Upd765aFdc) -> u64 {
        let units = match fdc.state.hut & 0x0F {
            0 => UPD765A_HEAD_UNLOAD_ZERO_UNITS,
            value => u64::from(value),
        };
        units * self.latencies().head_unload_unit_nanoseconds
    }

    /// Sets the busy time of the main status register after a data register
    /// write at `now` that started a command or produced a result. The
    /// latency follows the controller clock of `data_rate`, the data rate
    /// selected at this time.
    pub fn note_data_write(
        &mut self,
        now: u64,
        phase_before: FdcPhase,
        fdc: &Upd765aFdc,
        data_rate: ControllerDataRate,
    ) {
        let latencies = self.timing.latencies(data_rate);
        let latency = match (phase_before, fdc.state.phase) {
            (FdcPhase::Idle, FdcPhase::Command) if !fdc.is_specify() => {
                latencies.command_decode_nanoseconds
            }
            (FdcPhase::Idle | FdcPhase::Command, FdcPhase::Result) => {
                if fdc.is_sense_command() {
                    latencies.sense_result_nanoseconds
                } else {
                    latencies.invalid_command_result_nanoseconds
                }
            }
            _ => return,
        };
        self.state.status_busy_until_nanoseconds = now.saturating_add(latency);
    }

    /// Returns the main status register as the host reads it at `now`. While
    /// the controller is busy with a command or result byte, RQM and DIO read
    /// clear. A standby holds the busy time.
    pub fn filter_status(&self, now: u64, status: u8) -> u8 {
        let now = self.state.standby_since_nanoseconds.unwrap_or(now);
        if now < self.state.status_busy_until_nanoseconds {
            status & !(MSR_RQM | MSR_DIO)
        } else {
            status
        }
    }

    /// Returns the angle of a byte cell of the current track.
    fn cell_position(&self, drive: &FloppyDrive, cell: u32) -> u64 {
        drive
            .spindle()
            .cell_position(cell, self.state.bytes_per_second)
    }

    /// Schedules a step at the time the spindle reaches `position`.
    fn schedule_at_position(&mut self, drive: &FloppyDrive, step: SequencerStep, position: u64) {
        self.state.wait = DriveWait::at_position(drive.spindle(), position);
        self.state.step = step;
    }

    /// Makes the command wait for a disk: the index sensor gives no pulses.
    fn await_disk(&mut self) {
        self.state.wait = DriveWait::for_drive_change();
        self.state.step = SequencerStep::HeadLoad;
    }

    /// Starts `step`, an ID search or a wait for the index, at `now` or at the
    /// time from which the drive gives the index, and keeps its data rate.
    /// Returns the drive time of this start. While the motor is off and the drive
    /// gives none, the step waits for the motor and the function returns `None`.
    fn await_signals(
        &mut self,
        medium: &ActiveMedium<'_>,
        now: u64,
        step: SequencerStep,
    ) -> Option<u64> {
        let index_start = medium.drive.index_start();
        self.state.index_start_nanoseconds = index_start;
        self.state.search_data_rate = Some(medium.data_rate);
        self.state.search_drive = medium.drive_number;
        if index_start.is_none() {
            self.state.wait = DriveWait::for_drive_change();
            self.state.step = step;
        }
        index_start.map(|start| start.max(now))
    }

    /// Returns the image track under the selected head of the drive, on the
    /// cylinder where its carriage comes to rest. The head reads no ID before
    /// it rests there.
    fn track_index_under_head(fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) -> usize {
        let cylinder = medium.drive.resting_cylinder();
        let head = fdc.selected_head();
        medium.image.map_or_else(
            || usize::from(cylinder) * 2 + usize::from(head),
            |image| {
                let drive_pitch = medium.drive.model().track_pitch;
                image.track_index_under_head(cylinder, head, drive_pitch)
            },
        )
    }

    /// Returns the disk when its density fits the data rate of the controller
    /// and the track fits the access mode of the drive.
    fn readable_image<'a>(
        medium: &ActiveMedium<'a>,
        track_index: usize,
    ) -> Option<&'a FloppyImage> {
        medium.image.filter(|image| {
            medium.data_rate.readable_density() == Some(recorded_density(image))
                && medium
                    .access_mode
                    .is_none_or(|mode| mode == recorded_access_mode(image, track_index))
        })
    }

    /// Returns the completion latency of the active command.
    fn completion_latency(&self, fdc: &Upd765aFdc) -> u64 {
        match fdc.state.active_command {
            FdcCommand::WriteData | FdcCommand::FormatTrack => {
                self.latencies().write_completion_nanoseconds
            }
            FdcCommand::ReadData | FdcCommand::ReadId | FdcCommand::Scan | FdcCommand::None => {
                self.latencies().read_completion_nanoseconds
            }
        }
    }

    /// Schedules the result phase `at` plus the completion latency with the
    /// given status bits.
    fn schedule_completion(
        &mut self,
        fdc: &Upd765aFdc,
        at: u64,
        abnormal: bool,
        st0: u8,
        st1: u8,
        st2: u8,
    ) {
        self.state.step = SequencerStep::Complete;
        self.state.wait = DriveWait::at_time(at.saturating_add(self.completion_latency(fdc)));
        self.state.abnormal = abnormal;
        self.state.completion_st0 = st0;
        self.state.completion_st1 = st1;
        self.state.completion_st2 = st2;
    }

    /// Ends a command the sequencer does not run with abnormal termination.
    fn end_unsupported_command(&mut self, fdc: &Upd765aFdc, now: u64) {
        self.schedule_completion(fdc, now, true, 0, 0, 0);
    }

    /// Checks the drive of a decoded command, loads the head when it is not
    /// loaded on the drive, and starts the first step of the command. A head
    /// that loads waits the head load time of the controller, and the drive
    /// reads after its settle time from the start of the load.
    fn begin_command(&mut self, fdc: &mut Upd765aFdc, medium: &mut ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if !medium.ready {
            self.schedule_completion(fdc, now, true, ST0_NOT_READY, 0, 0);
            return;
        }
        if self.end_protected_write(now, fdc, medium) {
            return;
        }
        let head_load = if self.state.head_loaded_drive.is_some() {
            0
        } else {
            self.state.head_loaded_drive = Some(medium.drive_number);
            medium.drive.load_head(now);
            self.head_load_nanoseconds(fdc)
        };
        self.state.head_unload_nanoseconds = NEVER;
        if head_load > 0 {
            self.state.step = SequencerStep::HeadLoad;
            self.state.wait = DriveWait::at_time(now.saturating_add(head_load));
            return;
        }
        self.begin_first_step(fdc, medium);
    }

    /// Ends a write or a format with Not Writable when the disk in the drive
    /// has write protection. Returns whether the command ended.
    fn end_protected_write(
        &mut self,
        now: u64,
        fdc: &Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> bool {
        let writes = matches!(
            fdc.state.active_command,
            FdcCommand::WriteData | FdcCommand::FormatTrack
        );
        let write_protected = medium.image.is_some_and(|image| image.write_protected);
        let ends = writes && write_protected;
        if ends {
            self.schedule_completion(fdc, now, true, 0, ST1_NOT_WRITABLE, 0);
        }
        ends
    }

    /// Starts the first step of a command with the head loaded: the ID
    /// search, or the wait for the index of FORMAT TRACK and READ DIAGNOSTIC.
    /// The disk can arrive after the start of the command. A write or a format
    /// checks its write protection here.
    fn begin_first_step(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if self.end_protected_write(now, fdc, medium) {
            return;
        }
        match fdc.state.active_command {
            FdcCommand::ReadData if fdc.is_read_track() => {
                self.await_next_index(medium, now, SequencerStep::DiagnosticIndex);
            }
            FdcCommand::ReadData
            | FdcCommand::ReadId
            | FdcCommand::WriteData
            | FdcCommand::Scan => {
                self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
            }
            FdcCommand::FormatTrack => {
                self.await_next_index(medium, now, SequencerStep::FormatIndex);
            }
            FdcCommand::None => self.end_unsupported_command(fdc, now),
        }
    }

    /// Schedules a step at the next index pulse the drive gives after `now`.
    /// Without a disk the command waits for one.
    fn await_next_index(&mut self, medium: &ActiveMedium<'_>, now: u64, step: SequencerStep) {
        if medium.image.is_none() {
            self.await_disk();
            return;
        }
        let Some(now) = self.await_signals(medium, now, step) else {
            return;
        };
        let next_index = index_position(medium.drive.spindle().position_at(now), 1);
        self.state.data_start_position = next_index;
        self.state.data_end_position = next_index;
        self.state.crc_end_position = next_index;
        self.schedule_at_position(medium.drive, step, next_index);
    }

    /// Searches the ID fields that pass under the head from `now` for the
    /// sector of the active command. READ ID and READ DIAGNOSTIC take the
    /// first readable ID. A read the image records as a special read takes the
    /// sector of that read, placed after the sectors of the track. READ
    /// DIAGNOSTIC takes it as its first sector only. The search ends with No
    /// Data, or Missing Address Mark when no readable ID passed at all, after
    /// `index_pulses` index pulses. The head reads no ID before it settles
    /// after a step. A search starts when the drive gives the index. Without a
    /// disk the index sensor gives no pulses. The search then starts when a disk
    /// arrives. On a drive that gives no signals with a stopped motor, it starts
    /// after the motor start. A reset ends both waits.
    fn search(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
        index_pulses: u64,
    ) {
        self.accept_sector_status();
        if medium.image.is_none() {
            self.await_disk();
            return;
        }
        let Some(now) = self.await_signals(medium, now, SequencerStep::SearchEnd) else {
            return;
        };
        let track_index = Self::track_index_under_head(fdc, medium);
        let any_id = fdc.state.active_command == FdcCommand::ReadId || Self::reads_diagnostic(fdc);

        let target = (fdc.state.c, fdc.state.h, fdc.state.r, fdc.state.n);
        let special_slot = medium
            .image
            .filter(|_| {
                fdc.state.active_command == FdcCommand::ReadData
                    && self.state.diagnostic_sectors == 0
            })
            .and_then(|image| {
                image.find_special_read_slot(
                    track_index,
                    fdc.state.command,
                    target.0,
                    target.1,
                    target.2,
                    target.3,
                )
            });

        let start_position = medium.drive.spindle().position_at(now);
        let settled = now.max(medium.drive.readable_at());
        let readable_position = medium.drive.spindle().position_at(settled);
        let deadline = index_position(start_position, index_pulses);

        let mut passed_identifiers = Vec::new();
        let track = Self::readable_image(medium, track_index).and_then(|image| {
            let density = medium.data_rate.readable_density()?;
            DiskTrack::new(image, track_index, special_slot, medium.drive, density)
        });
        let found = track.and_then(|track| {
            let from = start_position.max(readable_position);
            track.find_id(medium.drive.spindle(), from, deadline, |passing| {
                if !passing.sector.readable_in_mode(fdc.state.mf) {
                    return false;
                }
                let identifier = sector_identifier(passing.sector);
                let readable = identifier_readable(passing.sector);
                passed_identifiers.push((identifier, readable));
                readable
                    && match special_slot {
                        Some(special_slot) => passing.slot == special_slot,
                        None => any_id || identifier == target,
                    }
            })
        });

        let Some(passing) = found else {
            (self.state.completion_st1, self.state.completion_st2) =
                search_status(passed_identifiers, target);
            self.schedule_at_position(medium.drive, SequencerStep::SearchEnd, deadline);
            return;
        };

        self.state.bytes_per_second = medium
            .data_rate
            .bytes_per_second(medium.drive, Self::command_encoding(fdc));
        let field_cells = Self::field_length(fdc) as u32;
        self.state.track_index = track_index;
        self.state.sector_slot = passing.slot;
        self.state.data_start_position = passing.data_start;
        self.state.data_end_position =
            self.state.data_start_position + self.cell_position(medium.drive, field_cells);
        self.state.crc_end_position =
            self.state.data_end_position + self.cell_position(medium.drive, CRC_BYTES);
        self.schedule_at_position(medium.drive, SequencerStep::IdFound, passing.id_end);
    }

    /// Adds the status of the current sector to the result.
    fn accept_sector_status(&mut self) {
        self.state.accumulated_st1 |= std::mem::take(&mut self.state.sector_st1);
        self.state.accumulated_st2 |= std::mem::take(&mut self.state.sector_st2);
    }

    /// Drops the status of the current sector from the result.
    fn discard_sector_status(&mut self) {
        self.state.sector_st1 = 0;
        self.state.sector_st2 = 0;
    }

    /// Returns whether the active command is READ DIAGNOSTIC.
    fn reads_diagnostic(fdc: &Upd765aFdc) -> bool {
        fdc.state.active_command == FdcCommand::ReadData && fdc.is_read_track()
    }

    /// Returns the bytes of the data field the size code of the command
    /// names. The datasheet reads and writes 128 bytes shifted left by N,
    /// with N limited to 7.
    fn field_length(fdc: &Upd765aFdc) -> usize {
        SECTOR_LENGTH_UNIT << fdc.state.n.min(MAX_SIZE_CODE)
    }

    /// Returns the bytes a read transfers to the host. With N = 0 the
    /// datasheet transfers DTL bytes of the 128-byte field.
    fn read_transfer_length(fdc: &Upd765aFdc) -> usize {
        if fdc.state.n == 0 {
            usize::from(fdc.state.dtl).min(SECTOR_LENGTH_UNIT)
        } else {
            Self::field_length(fdc)
        }
    }

    /// Schedules the completion of READ ID. An ID with a CRC error ends with
    /// Data Error.
    fn complete_read_id(&mut self, fdc: &Upd765aFdc, now: u64, defect: SectorDefect) {
        if defect == SectorDefect::IdCrcError {
            self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, 0);
        } else {
            self.schedule_completion(fdc, now, false, 0, 0, 0);
        }
    }

    /// Returns the found sector of the active command.
    fn found_sector<'a>(&self, medium: &ActiveMedium<'a>) -> Option<&'a D88Sector> {
        medium.image.and_then(|image| {
            image.sector_or_special_read(self.state.track_index, self.state.sector_slot)
        })
    }

    /// Returns whether the data address mark of a sector differs from the
    /// mark the active read command expects: READ DELETED DATA expects a
    /// deleted mark, READ DATA and READ DIAGNOSTIC a normal one.
    fn control_mark(fdc: &Upd765aFdc, sector: &D88Sector) -> bool {
        sector.has_deleted_mark() != fdc.is_read_deleted()
    }

    /// Acts on the ID field of the found sector after its CRC and starts the
    /// transfer of its data field.
    fn on_id_found(&mut self, fdc: &mut Upd765aFdc, medium: &mut ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        let sector = self.found_sector(medium);
        let defect = sector.map_or(SectorDefect::None, D88Sector::defect);
        let command = fdc.state.active_command;
        if command == FdcCommand::ReadId {
            let Some(sector) = sector else {
                self.await_disk();
                return;
            };
            let (cylinder, head, record, size_code) = sector_identifier(sector);
            fdc.provide_read_id(cylinder, head, record, size_code);
            self.complete_read_id(fdc, now, defect);
            return;
        }
        if command == FdcCommand::None {
            self.end_unsupported_command(fdc, now);
            return;
        }

        let diagnostic = Self::reads_diagnostic(fdc);
        if diagnostic {
            let identifier = sector.map(sector_identifier);
            if identifier != Some((fdc.state.c, fdc.state.h, fdc.state.r, fdc.state.n)) {
                self.state.sector_st1 |= ST1_NO_DATA;
            }
            if defect == SectorDefect::IdCrcError {
                self.state.sector_st1 |= ST1_DATA_ERROR;
            }
        } else if defect == SectorDefect::IdCrcError {
            self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, 0);
            return;
        }

        let non_dma = fdc.state.nd;
        if command == FdcCommand::WriteData {
            if fdc.state.tc {
                self.end_before_data(fdc, now);
                return;
            }
            let length = Self::field_length(fdc);
            self.state.byte_count = length;
            self.state.byte_index = 0;
            if non_dma {
                fdc.begin_pio_write(length);
            } else {
                fdc.begin_execution_write(length);
            }
            self.schedule_data_byte(fdc, medium);
            return;
        }

        if defect == SectorDefect::NoDataAddressMark {
            self.state.completion_st1 = ST1_MISSING_ADDRESS_MARK;
            self.state.completion_st2 = ST2_MISSING_DATA_ADDRESS_MARK;
            let window = match Self::command_encoding(fdc) {
                TrackEncoding::Mfm => MFM_DATA_MARK_SEARCH_BYTES,
                TrackEncoding::Fm => FM_DATA_MARK_SEARCH_BYTES,
            };
            let id_end = self
                .state
                .wait
                .position
                .unwrap_or_else(|| medium.drive.spindle().position_at(now));
            let search_end = id_end + self.cell_position(medium.drive, window);
            self.schedule_at_position(medium.drive, SequencerStep::SearchEnd, search_end);
            return;
        }
        if sector.is_some_and(|sector| Self::control_mark(fdc, sector)) {
            self.state.sector_st2 |= ST2_CONTROL_MARK;
            if fdc.state.sk && !diagnostic {
                if command == FdcCommand::Scan {
                    Self::begin_scan_comparison(fdc, &[]);
                }
                let data_start = self.state.data_start_position;
                self.schedule_at_position(medium.drive, SequencerStep::SectorSkipped, data_start);
                return;
            }
        }

        if fdc.state.tc {
            self.end_before_data(fdc, now);
            return;
        }

        let scanning = command == FdcCommand::Scan;
        let length = if scanning {
            Self::field_length(fdc)
        } else {
            Self::read_transfer_length(fdc)
        };
        let recorded = medium
            .image
            .and_then(|image| {
                image.read_sector_copy(self.state.track_index, self.state.sector_slot, medium.drive)
            })
            .unwrap_or_default();
        let deleted_mark = sector.is_some_and(D88Sector::has_deleted_mark);
        let data =
            data_field_read_bytes(recorded, deleted_mark, Self::command_encoding(fdc), length);
        self.state.byte_count = length;
        self.state.byte_index = 0;
        if scanning {
            Self::begin_scan_comparison(fdc, &data);
            if recorded.is_empty() {
                fdc.state.scan_condition_held = false;
            }
        } else if non_dma {
            fdc.begin_pio_read(&data);
        } else {
            fdc.begin_execution_read(&data);
        }
        self.schedule_data_byte(fdc, medium);
    }

    /// Arms the comparison of a SCAN sector in the transfer mode of the
    /// controller.
    fn begin_scan_comparison(fdc: &mut Upd765aFdc, data: &[u8]) {
        if fdc.state.nd {
            fdc.begin_pio_scan_sector(data);
        } else {
            fdc.begin_scan_sector(data);
        }
    }

    /// Schedules the cell of the next data byte, or the end of the data field
    /// after the last byte. The bytes follow the data rate from the first
    /// cell of the data field, also past the end of a revolution.
    fn schedule_data_byte(&mut self, fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) {
        if self.state.byte_index >= self.state.byte_count {
            let crc_end = self.state.crc_end_position;
            self.schedule_at_position(medium.drive, SequencerStep::SectorEnd, crc_end);
            return;
        }
        let reading = fdc.state.active_command == FdcCommand::ReadData;
        let cell = if reading {
            self.state.byte_index + 1
        } else {
            self.state.byte_index
        };
        let mut position =
            self.state.data_start_position + self.cell_position(medium.drive, cell as u32);
        if !reading {
            let lead = self.cell_position(medium.drive, self.latencies().write_request_lead_bytes);
            position = position.saturating_sub(lead);
        }
        self.schedule_at_position(medium.drive, SequencerStep::DataByte, position);
    }

    /// Returns whether the host serviced every byte offered so far.
    fn bytes_serviced(&self, fdc: &Upd765aFdc) -> bool {
        fdc.state.exec_index >= self.state.byte_index
    }

    /// Offers the due data byte, or ends the data field at a terminal count or
    /// an overrun.
    fn offer_data_byte(
        &mut self,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> SequencerAction {
        let now = self.state.wait.time_nanoseconds;
        if fdc.state.tc {
            let crc_end = self.state.crc_end_position;
            self.schedule_at_position(medium.drive, SequencerStep::SectorEnd, crc_end);
            return SequencerAction::None;
        }
        if !self.bytes_serviced(fdc) {
            self.schedule_completion(fdc, now, true, 0, ST1_OVERRUN, 0);
            return SequencerAction::None;
        }
        if fdc.state.nd {
            fdc.pio_release_byte();
        }
        self.state.byte_index += 1;
        self.schedule_data_byte(fdc, medium);
        SequencerAction::TransferByte
    }

    /// Ends the data field after its CRC. The controller checks the CRC of a
    /// read also after a terminal count. A Data Error or a Control Mark ends
    /// READ DATA and SCAN with R at the sector. A Data Error replaces the
    /// verdict of SCAN. A disk that left the drive gives a Data Error.
    fn end_sector(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) -> SequencerAction {
        let now = self.state.wait.time_nanoseconds;
        if !fdc.state.tc && !self.bytes_serviced(fdc) {
            self.schedule_completion(fdc, now, true, 0, ST1_OVERRUN, 0);
            return SequencerAction::None;
        }
        if fdc.state.active_command == FdcCommand::WriteData {
            self.state.step = SequencerStep::SectorStored;
            self.state.wait = DriveWait::at_time(now);
            return SequencerAction::StoreSector {
                track_index: self.state.track_index,
                slot: self.state.sector_slot,
                deleted_mark: fdc.is_write_deleted(),
            };
        }
        let Some(sector) = self.found_sector(medium) else {
            self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, ST2_DATA_ERROR);
            return SequencerAction::None;
        };
        let crc_error = sector.defect() == SectorDefect::DataCrcError;
        if Self::reads_diagnostic(fdc) {
            if crc_error {
                self.state.sector_st1 |= ST1_DATA_ERROR;
                self.state.sector_st2 |= ST2_DATA_ERROR;
            }
            self.decide_after_diagnostic_sector(fdc, medium);
            return SequencerAction::None;
        }
        if crc_error {
            self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, ST2_DATA_ERROR);
        } else if Self::control_mark(fdc, sector) {
            let verdict = if fdc.state.active_command == FdcCommand::Scan {
                fdc.end_scan_at_sector(true)
            } else {
                0
            };
            self.schedule_completion(fdc, now, false, 0, 0, verdict);
        } else {
            self.decide_after_sector(fdc, medium);
        }
        SequencerAction::None
    }

    /// Ends the command at a terminal count or at EOT, or searches the next
    /// sector.
    fn decide_after_sector(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if fdc.state.active_command == FdcCommand::Scan {
            self.decide_after_scan_sector(fdc, medium);
        } else if fdc.state.tc {
            fdc.advance_sector();
            self.schedule_completion(fdc, now, false, 0, 0, 0);
        } else if fdc.at_last_sector() {
            if fdc.state.mt {
                fdc.state.h ^= 1;
                fdc.state.r = 1;
            }
            self.schedule_completion(fdc, now, true, 0, ST1_END_OF_CYLINDER, 0);
        } else {
            fdc.advance_sector();
            self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
        }
    }

    /// Ends SCAN at a terminal count, at a hit or at EOT, or searches the next
    /// sector.
    fn decide_after_scan_sector(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if fdc.state.tc || fdc.scan_ends_at_sector() {
            let verdict = fdc.end_scan_at_sector(false);
            self.schedule_completion(fdc, now, false, 0, 0, verdict);
            return;
        }
        fdc.advance_scan_sector();
        self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
    }

    /// Ends READ DIAGNOSTIC at a terminal count or after EOT sectors, or
    /// reads the next ID that passes the head with R advanced by one. The
    /// datasheet counts the sectors against EOT and ignores MT and SK.
    fn decide_after_diagnostic_sector(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        self.state.diagnostic_sectors = self.state.diagnostic_sectors.wrapping_add(1);
        if fdc.state.tc {
            fdc.advance_sector();
            self.schedule_completion(fdc, now, false, 0, 0, 0);
        } else if self.state.diagnostic_sectors == fdc.state.eot {
            self.schedule_completion(fdc, now, true, 0, ST1_END_OF_CYLINDER, 0);
        } else {
            fdc.state.r = fdc.state.r.wrapping_add(1);
            self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
        }
    }

    /// Returns the layout FORMAT TRACK records: one sector per ID of the
    /// transfer with the size code and the gap 3 of the command.
    fn format_layout(&self, fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) -> TrackLayout {
        let size_code = fdc.state.n.min(MAX_SIZE_CODE);
        let recorded = vec![
            RecordedSector {
                encoding: Self::command_encoding(fdc),
                size_code,
                data_length: SECTOR_LENGTH_UNIT << size_code,
            };
            self.state.byte_count / FORMAT_ID_BYTES
        ];
        let cells_per_revolution = medium
            .drive
            .spindle()
            .cells_per_revolution(self.state.bytes_per_second);
        TrackLayout::with_gap3(&recorded, u32::from(fdc.state.gpl), cells_per_revolution)
    }

    /// Returns the recording mode the MF bit of the command selects.
    fn command_encoding(fdc: &Upd765aFdc) -> TrackEncoding {
        if fdc.state.mf {
            TrackEncoding::Mfm
        } else {
            TrackEncoding::Fm
        }
    }

    /// Starts the ID transfer of FORMAT TRACK at the index pulse.
    fn begin_format(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        self.state.bytes_per_second = medium
            .data_rate
            .bytes_per_second(medium.drive, Self::command_encoding(fdc));
        let byte_count = usize::from(fdc.state.eot) * FORMAT_ID_BYTES;
        self.state.byte_count = byte_count;
        self.state.byte_index = 0;
        if fdc.state.nd {
            fdc.begin_pio_write(byte_count);
        } else {
            fdc.begin_execution_write(byte_count);
        }
        self.schedule_format_byte(fdc, medium);
    }

    /// Schedules the cell of the next ID byte of FORMAT TRACK, or the index
    /// pulse that ends it after the last one.
    fn schedule_format_byte(&mut self, fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) {
        let index_position = self.state.data_start_position;
        if self.state.byte_index >= self.state.byte_count {
            let next_index = index_position.saturating_add(POSITION_UNITS_PER_REVOLUTION);
            self.schedule_at_position(medium.drive, SequencerStep::FormatEnd, next_index);
            return;
        }
        let layout = self.format_layout(fdc, medium);
        let byte_index = self.state.byte_index;
        let placement = layout.sectors()[byte_index / FORMAT_ID_BYTES];
        let cell = placement.id_field + (byte_index % FORMAT_ID_BYTES) as u32;
        let position = index_position.saturating_add(self.cell_position(medium.drive, cell));
        self.schedule_at_position(medium.drive, SequencerStep::FormatIdByte, position);
    }

    /// Offers the due ID byte of FORMAT TRACK, or ends the transfer at a
    /// terminal count or an overrun. The ID bytes after a terminal count are
    /// zero.
    fn offer_format_byte(
        &mut self,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> SequencerAction {
        let now = self.state.wait.time_nanoseconds;
        if fdc.state.tc {
            self.state.byte_index = self.state.byte_count;
            self.schedule_format_byte(fdc, medium);
            return SequencerAction::None;
        }
        if !self.bytes_serviced(fdc) {
            self.schedule_completion(fdc, now, true, 0, ST1_OVERRUN, 0);
            return SequencerAction::None;
        }
        if fdc.state.nd {
            fdc.pio_release_byte();
        }
        self.state.byte_index += 1;
        self.schedule_format_byte(fdc, medium);
        SequencerAction::TransferByte
    }

    /// Enters the result phase. The interrupt rises at the same time.
    fn complete(&mut self, fdc: &mut Upd765aFdc) {
        self.accept_sector_status();
        let st1 = self.state.completion_st1 | self.state.accumulated_st1;
        let st2 = self.state.completion_st2 | self.state.accumulated_st2;
        if self.state.abnormal {
            fdc.complete_error(self.state.completion_st0, st1, st2);
        } else {
            fdc.complete_success_with_status(st1, st2);
        }
        let now = self.state.wait.time_nanoseconds;
        if self.state.head_loaded_drive.is_some() && self.state.head_unload_nanoseconds == NEVER {
            self.state.head_unload_nanoseconds =
                now.saturating_add(self.head_unload_nanoseconds(fdc));
        }
        self.state.step = SequencerStep::Interrupt;
    }
}

/// Returns the `length` bytes a read of a data field transfers: the recorded
/// data, then the CRC of the field and the gap 3 fill bytes of the encoding.
pub fn data_field_read_bytes(
    recorded: &[u8],
    deleted_mark: bool,
    encoding: TrackEncoding,
    length: usize,
) -> Cow<'_, [u8]> {
    if recorded.len() >= length {
        return Cow::Borrowed(&recorded[..length]);
    }
    let gap_byte = match encoding {
        TrackEncoding::Mfm => MFM_GAP_BYTE,
        TrackEncoding::Fm => FM_GAP_BYTE,
    };
    let mut field = recorded.to_vec();
    field.extend_from_slice(&data_field_crc(encoding, deleted_mark, recorded));
    field.resize(length, gap_byte);
    Cow::Owned(field)
}

/// Returns the CRC bytes that follow a data field on the track: the CRC of
/// the MFM sync bytes, the data address mark and the data.
fn data_field_crc(encoding: TrackEncoding, deleted_mark: bool, data: &[u8]) -> [u8; 2] {
    let address_mark = if deleted_mark {
        DELETED_DATA_ADDRESS_MARK
    } else {
        DATA_ADDRESS_MARK
    };
    let sync_bytes: &[u8] = match encoding {
        TrackEncoding::Mfm => &[MFM_SYNC_BYTE; 3],
        TrackEncoding::Fm => &[],
    };
    let mut crc = 0xFFFF_u16;
    for &byte in sync_bytes.iter().chain([address_mark].iter()).chain(data) {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ CRC_POLYNOMIAL
            } else {
                crc << 1
            };
        }
    }
    crc.to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        floppy::{
            d88::{
                D88_DELETED_MARK, D88_STATUS_DATA_CRC_ERROR, D88_STATUS_DELETED,
                D88_STATUS_ID_CRC_ERROR, D88_STATUS_NO_DATA_ADDRESS_MARK,
                D88_STATUS_NO_ID_ADDRESS_MARK, D88_STATUS_NORMAL, D88Disk, D88MediaType,
            },
            test_support::{
                ModeSector, NFD_R1_SECTOR_BYTES, build_mixed_track, build_mode_track,
                build_mode_tracks, build_nfd_r1, build_nfd_r1_special_reads,
            },
        },
        floppy_drive::{DriveModel, FD235HG, FD1155D, StepDirection, YD580, YD625},
        upd765a_fdc::{
            CTRL_FORCED_READY, FdcAction, ST0_HEAD_ADDRESS, ST2_BAD_CYLINDER, ST2_WRONG_CYLINDER,
            UPD765A_RECALIBRATE_STEP_LIMIT,
            sequencer::{
                seek::STEP_PULSE_UNLOADS_HEAD,
                timing::{
                    NANOSECONDS_PER_SECOND, UPD765A_COMMAND_DECODE_CYCLES,
                    UPD765A_READ_COMPLETION_CYCLES, UPD765A_WRITE_COMPLETION_CYCLES,
                },
            },
        },
    };

    /// Bytes of an HDM image: 77 cylinders, 2 heads, 8 sectors of 1024 bytes.
    const HDM_IMAGE_BYTES: usize = 77 * 2 * 8 * 1024;

    /// Bytes of a sector with size code 3.
    pub(super) const SECTOR_BYTES: usize = 1024;

    /// Bytes of one track of the HDM image.
    const TRACK_BYTES: usize = 8 * SECTOR_BYTES;

    /// Duration of one byte cell at 500 kbit/s in MFM.
    pub(super) const CELL_NANOSECONDS: u64 = 16_000;

    /// Cell of the first ID address mark after the index.
    const FIRST_ID_MARK_CELL: u64 = 158;

    /// Cells from one ID address mark to the next.
    const SECTOR_PITCH_CELLS: u64 = 1202;

    /// Cells from an ID address mark to the end of its data CRC.
    const ID_MARK_TO_CRC_END_CELLS: u64 = 1074;

    /// A 5.25-inch drive at 360 rpm whose head reads at once after a step or
    /// a head load.
    pub(super) const DRIVE: DriveModel = DriveModel {
        spin_up_nanoseconds: 0,
        coast_down_nanoseconds: 0,
        signal_hold_nanoseconds: 0,
        step_settle_nanoseconds: 0,
        head_load_settle_nanoseconds: 0,
        head_lift_nanoseconds: 0,
        ..FD1155D
    };

    /// Settle time of the head of [`SETTLING_DRIVE`].
    const SETTLE_NANOSECONDS: u64 = 15_000_000;

    /// The drive of [`DRIVE`] with a head that settles after a step or a head
    /// load.
    const SETTLING_DRIVE: DriveModel = DriveModel {
        head_load_settle_nanoseconds: SETTLE_NANOSECONDS,
        ..DRIVE
    };

    /// Latencies of the test controller.
    pub(super) const LATENCIES: SequencerLatencies = SequencerLatencies {
        execution_start_nanoseconds: 10_000,
        command_decode_nanoseconds: 10_000,
        sense_result_nanoseconds: 20_000,
        invalid_command_result_nanoseconds: 40_000,
        read_completion_nanoseconds: 60_000,
        write_completion_nanoseconds: 50_000,
        write_request_lead_bytes: 4,
        step_unit_nanoseconds: 1_000_000,
        seek_end_nanoseconds: 30_000,
        head_load_unit_nanoseconds: 0,
        head_unload_unit_nanoseconds: 16_000_000,
        reset_poll_nanoseconds: 1_000_000,
    };

    /// Timing of a rotating drive with the same latencies at both densities.
    pub(super) const TIMING: SequencerTiming = SequencerTiming {
        high_density: LATENCIES,
        double_density: LATENCIES,
    };

    /// Data rate of high density media.
    pub(super) const HIGH_DENSITY: ControllerDataRate =
        ControllerDataRate::Density(MediaDensity::High);

    /// Data rate of double density media.
    pub(super) const DOUBLE_DENSITY: ControllerDataRate =
        ControllerDataRate::Density(MediaDensity::Double);

    /// SPECIFY parameter byte with HLT = 1 and ND = 0 (DMA mode).
    pub(super) const SPECIFY_DMA: u8 = 0x02;

    /// SPECIFY parameter byte with HLT = 1 and ND = 1 (non-DMA mode).
    pub(super) const SPECIFY_NON_DMA: u8 = 0x03;

    pub(super) fn patterned_disk() -> FloppyImage {
        let bytes: Vec<u8> = (0..HDM_IMAGE_BYTES).map(pattern_byte).collect();
        FloppyImage::from_hdm_bytes(&bytes).expect("HDM image parse failed")
    }

    fn pattern_byte(offset: usize) -> u8 {
        (offset % 251) as u8
    }

    pub(super) fn drives() -> [FloppyDrive; DRIVE_COUNT] {
        std::array::from_fn(|_| FloppyDrive::spinning(DRIVE))
    }

    pub(super) fn medium<'a>(
        image: Option<&'a FloppyImage>,
        drives: &'a mut [FloppyDrive; DRIVE_COUNT],
    ) -> SequencerMedium<'a> {
        SequencerMedium {
            image,
            drives,
            data_rate: HIGH_DENSITY,
            access_mode: None,
            drive_select: DriveSelect::UnitSelect,
        }
    }

    /// Returns the drive time of a cell of the first revolution.
    fn cell_time(cell: u64) -> u64 {
        cell * CELL_NANOSECONDS
    }

    /// Returns a controller in DMA or non-DMA mode after SPECIFY, with disks
    /// in drives 0 and 1.
    pub(super) fn specified_controller(specify: u8) -> Upd765aFdc {
        let mut fdc = Upd765aFdc::new();
        fdc.state.drive_has_disk = 0x03;
        for byte in [0x03, 0xAF, specify] {
            fdc.write_data(byte);
        }
        fdc
    }

    /// Returns a controller in DMA or non-DMA mode after SPECIFY and the given
    /// data command bytes.
    pub(super) fn controller_with_command(specify: u8, command: &[u8]) -> Upd765aFdc {
        let mut fdc = specified_controller(specify);
        for &byte in command {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        fdc
    }

    pub(super) fn result_bytes(fdc: &mut Upd765aFdc) -> Vec<u8> {
        (0..7).map(|_| fdc.read_data()).collect()
    }

    /// A sector the sequencer handed to the machine for storage.
    struct StoredSector {
        track_index: usize,
        slot: usize,
        deleted_mark: bool,
        data: Vec<u8>,
        at: u64,
    }

    /// Everything a DMA run of the sequencer produced.
    pub(super) struct DmaRun {
        pub(super) fdc: Upd765aFdc,
        bytes_read: Vec<u8>,
        byte_times: Vec<u64>,
        stored: Vec<StoredSector>,
        formatted: Vec<((u8, u8), Vec<u8>, u64)>,
        interrupt: u64,
    }

    /// Runs the sequencer from `start` to its interrupt and moves each byte
    /// at once like a DMA controller. A write takes its bytes from `source`.
    /// The terminal count follows the byte `terminal_count_after` names.
    pub(super) fn run_dma(
        mut fdc: Upd765aFdc,
        timing: SequencerTiming,
        medium: &mut SequencerMedium<'_>,
        start: u64,
        terminal_count_after: Option<usize>,
        mut source: impl FnMut(usize) -> u8,
    ) -> DmaRun {
        let mut sequencer = FdcSequencer::new(timing);
        sequencer.start(start, medium.data_rate);
        let mut bytes_read = Vec::new();
        let mut byte_times = Vec::new();
        let mut stored = Vec::new();
        let mut formatted = Vec::new();
        while let Some(now) = sequencer.next_due() {
            match sequencer.advance(now, &mut fdc, medium) {
                SequencerAction::TransferByte => {
                    if fdc.state.exec_reading {
                        bytes_read.push(fdc.read_data());
                    } else {
                        fdc.write_data(source(byte_times.len()));
                    }
                    byte_times.push(now);
                    if terminal_count_after == Some(byte_times.len()) {
                        fdc.signal_terminal_count();
                    }
                }
                SequencerAction::StoreSector {
                    track_index,
                    slot,
                    deleted_mark,
                } => {
                    stored.push(StoredSector {
                        track_index,
                        slot,
                        deleted_mark,
                        data: fdc.execution_write_buf().to_vec(),
                        at: now,
                    });
                }
                SequencerAction::FormatTrack { cylinder, head } => {
                    formatted.push(((cylinder, head), fdc.execution_write_buf().to_vec(), now));
                }
                SequencerAction::Interrupt => {
                    return DmaRun {
                        fdc,
                        bytes_read,
                        byte_times,
                        stored,
                        formatted,
                        interrupt: now,
                    };
                }
                SequencerAction::None | SequencerAction::StepPulse => {}
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    /// Runs a non-DMA READ DATA of sector 1 on cylinder 0 head 0 with EOT 1 to
    /// its interrupt. The host reads each offered byte unless `skipped_byte`
    /// names it, and asserts the terminal count after the last byte. Returns
    /// the bytes read and the time of the interrupt.
    fn run_non_dma_read(skipped_byte: Option<usize>) -> (Upd765aFdc, Vec<u8>, u64) {
        let image = patterned_disk();
        let mut drives = drives();
        let mut medium = medium(Some(&image), &mut drives);
        let mut fdc =
            controller_with_command(SPECIFY_NON_DMA, &[0x46, 0x00, 0, 0, 1, 3, 1, 0x35, 0xFF]);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);

        let mut bytes = Vec::new();
        let mut offered = 0;
        while let Some(now) = sequencer.next_due() {
            match sequencer.advance(now, &mut fdc, &mut medium) {
                SequencerAction::TransferByte => {
                    assert_eq!(fdc.read_status() & MSR_RQM, MSR_RQM, "RQM marks the byte");
                    if skipped_byte != Some(offered) {
                        bytes.push(fdc.read_data());
                        assert_eq!(fdc.read_status() & MSR_RQM, 0, "RQM clears after the read");
                    }
                    offered += 1;
                    if offered == SECTOR_BYTES {
                        fdc.signal_terminal_count();
                    }
                }
                SequencerAction::Interrupt => return (fdc, bytes, now),
                SequencerAction::None
                | SequencerAction::StepPulse
                | SequencerAction::StoreSector { .. }
                | SequencerAction::FormatTrack { .. } => {}
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    #[test]
    fn non_dma_read_offers_each_byte_in_the_data_register() {
        let (mut fdc, bytes, interrupt) = run_non_dma_read(None);
        assert_eq!(bytes.len(), SECTOR_BYTES);
        assert!(
            bytes
                .iter()
                .enumerate()
                .all(|(offset, &byte)| byte == pattern_byte(offset))
        );
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 1, 0, 1, 3]);
        let expected = cell_time(FIRST_ID_MARK_CELL + ID_MARK_TO_CRC_END_CELLS)
            + LATENCIES.read_completion_nanoseconds;
        assert!(
            interrupt.abs_diff(expected) <= 1,
            "interrupt at {interrupt} ns"
        );
    }

    #[test]
    fn non_dma_byte_left_in_the_data_register_overruns() {
        let (mut fdc, bytes, _) = run_non_dma_read(Some(100));
        assert_eq!(bytes.len(), 100);
        let result = result_bytes(&mut fdc);
        assert_eq!(result[0] & 0xC0, 0x40, "abnormal termination");
        assert_eq!(result[1], ST1_OVERRUN);
    }

    #[test]
    fn status_reads_busy_until_the_decode_passed() {
        let mut fdc = Upd765aFdc::new();
        let mut sequencer = FdcSequencer::new(TIMING);
        let phase_before = fdc.state.phase;
        fdc.write_data(0x04);
        sequencer.note_data_write(1_000, phase_before, &fdc, HIGH_DENSITY);
        assert_eq!(
            sequencer.filter_status(1_000, fdc.read_status()) & MSR_RQM,
            0
        );
        assert_eq!(
            sequencer.filter_status(11_000, fdc.read_status()) & MSR_RQM,
            MSR_RQM
        );
    }

    #[test]
    fn format_track_writes_the_ids_between_two_index_pulses() {
        let image = patterned_disk();
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, &[0x4D, 0x00, 3, 8, 0x74, 0xE5]);
        let identifiers: Vec<u8> = (1..=8).flat_map(|record| [0, 0, record, 3]).collect();
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            None,
            |index| identifiers[index],
        );

        let revolution = DRIVE.high_density_revolution_nanoseconds;
        assert_eq!(run.byte_times.len(), 8 * FORMAT_ID_BYTES);
        let first_id_field_cell = FIRST_ID_MARK_CELL + 4;
        assert!(
            run.byte_times[0].abs_diff(revolution + cell_time(first_id_field_cell)) <= 1,
            "first ID byte at {} ns",
            run.byte_times[0]
        );
        let last_id_byte_cell = first_id_field_cell + 7 * SECTOR_PITCH_CELLS + 3;
        assert!(run.byte_times[31].abs_diff(revolution + cell_time(last_id_byte_cell)) <= 1);

        assert_eq!(run.formatted.len(), 1);
        let (position, written, at) = &run.formatted[0];
        assert_eq!(*position, (0, 0));
        assert_eq!(written, &identifiers);
        assert_eq!(*at, 2 * revolution);
        assert_eq!(
            run.interrupt,
            2 * revolution + LATENCIES.write_completion_nanoseconds
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..3], [0x00, 0x00, 0x00]);
    }

    #[test]
    fn multi_track_read_switches_heads_and_reports_the_new_head() {
        let image = patterned_disk();
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, &[0xC6, 0x00, 0, 0, 8, 3, 8, 0x35, 0xFF]);
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            Some(2 * SECTOR_BYTES),
            |_| 0,
        );
        assert_eq!(run.bytes_read.len(), 2 * SECTOR_BYTES);
        assert_eq!(run.bytes_read[0], pattern_byte(7 * SECTOR_BYTES));
        assert_eq!(run.bytes_read[SECTOR_BYTES], pattern_byte(TRACK_BYTES));
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [ST0_HEAD_ADDRESS, 0x00, 0x00, 0, 1, 2, 3]
        );
    }

    #[test]
    fn multi_track_read_of_head_1_with_h_0_ends_on_head_1() {
        let mut image = patterned_disk();
        for slot in 0..8 {
            image.sector_at_index_mut(0, slot).unwrap().head = 1;
            image.sector_at_index_mut(1, slot).unwrap().head = 0;
        }
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, &[0xC6, 0x04, 0, 0, 8, 3, 8, 0x35, 0xFF]);
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            None,
            |_| 0,
        );
        assert_eq!(run.bytes_read.len(), SECTOR_BYTES);
        assert_eq!(
            run.bytes_read[0],
            pattern_byte(TRACK_BYTES + 7 * SECTOR_BYTES)
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [
                0x40 | ST0_HEAD_ADDRESS,
                ST1_END_OF_CYLINDER,
                0x00,
                0,
                1,
                1,
                3
            ]
        );
    }

    #[test]
    fn double_density_command_takes_the_latencies_of_the_slower_clock() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let decode_and_completion_cycles =
            UPD765A_COMMAND_DECODE_CYCLES + UPD765A_READ_COMPLETION_CYCLES;
        for (data_rate, clock_hz) in [(HIGH_DENSITY, 8_000_000), (DOUBLE_DENSITY, 4_800_000)] {
            let mut not_ready = SequencerMedium {
                data_rate,
                ..medium(None, &mut drives)
            };
            let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
            fdc.state.drive_has_disk = 0;
            let run = run_dma(fdc, timing, &mut not_ready, 0, None, |_| 0);
            assert_eq!(
                run.interrupt,
                decode_and_completion_cycles * NANOSECONDS_PER_SECOND / clock_hz
            );

            let mut fdc = Upd765aFdc::new();
            let mut sequencer = FdcSequencer::new(timing);
            fdc.write_data(0x04);
            sequencer.note_data_write(0, FdcPhase::Idle, &fdc, data_rate);
            let decode = UPD765A_COMMAND_DECODE_CYCLES * NANOSECONDS_PER_SECOND / clock_hz;
            assert_eq!(sequencer.filter_status(decode - 1, MSR_RQM), 0);
            assert_eq!(sequencer.filter_status(decode, MSR_RQM), MSR_RQM);
        }
    }

    /// The data rate changes during the search of READ DATA for sector 5, while
    /// the spindle keeps its speed. The command keeps its first latencies. The
    /// state is captured and restored after the change.
    #[test]
    fn a_search_starts_again_when_the_data_rate_changes() {
        const RATE_CHANGE: u64 = 5_000_000;
        const UNMATCHED: ControllerDataRate = ControllerDataRate::Unmatched(300_000);
        let revolution = DRIVE.high_density_revolution_nanoseconds;
        let image = patterned_disk();
        let read = [0x46, 0, 0, 0, 5, 3, 5, 0x35, 0xFF];
        let missing = (ST1_MISSING_ADDRESS_MARK, 2 * revolution);
        let found = (
            ST1_END_OF_CYLINDER,
            cell_time(id_mark_cell(4) + ID_MARK_TO_CRC_END_CELLS),
        );
        for (old_rate, new_rate, (st1, search_end)) in [
            (HIGH_DENSITY, UNMATCHED, missing),
            (UNMATCHED, HIGH_DENSITY, found),
            (HIGH_DENSITY, DOUBLE_DENSITY, missing),
            (DOUBLE_DENSITY, HIGH_DENSITY, found),
        ] {
            let mut drives = drives();
            let mut medium = SequencerMedium {
                data_rate: old_rate,
                ..medium(Some(&image), &mut drives)
            };
            let mut fdc = controller_with_command(SPECIFY_DMA, &read);
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, old_rate);
            while let Some(due) = sequencer.next_due().filter(|&due| due <= RATE_CHANGE) {
                sequencer.advance(due, &mut fdc, &mut medium);
            }
            let before = sequencer.capture_state();
            assert!(matches!(
                before.step,
                SequencerStep::IdFound | SequencerStep::SearchEnd
            ));
            sequencer.follow_spindle(RATE_CHANGE, &mut fdc, &mut medium);
            assert_eq!(sequencer.capture_state(), before, "the rate is the same");

            medium.data_rate = new_rate;
            sequencer.follow_spindle(RATE_CHANGE, &mut fdc, &mut medium);
            let state = sequencer.capture_state();
            assert_ne!(state, before);
            FdcSequencer::validate_state(&state, &fdc).unwrap();
            let mut sequencer = FdcSequencer::new(TIMING);
            let encoded = save_state::encode_runtime_state(&state);
            sequencer.restore_state(save_state::decode_runtime_state(&encoded, 0).unwrap());
            sequencer.follow_spindle(2 * RATE_CHANGE, &mut fdc, &mut medium);
            assert_eq!(sequencer.capture_state(), state, "the search goes on");

            let (_, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
            assert_time(
                interrupt,
                search_end + TIMING.latencies(old_rate).read_completion_nanoseconds,
                "interrupt",
            );
            assert_eq!(result_bytes(&mut fdc)[1], st1, "{new_rate:?}");
        }
    }

    #[test]
    fn a_data_rate_the_drive_reads_no_disk_at_finds_no_id_and_formats_nothing() {
        const CLOCK_HZ: u64 = 4_800_000;
        let timing = SequencerTiming::upd765a(&FD235HG);
        let revolution = DRIVE.high_density_revolution_nanoseconds;
        let image = patterned_disk();
        let commands: [(&[u8], u8, u64); 3] = [
            (
                &[0x4A, 0x00],
                ST1_MISSING_ADDRESS_MARK,
                UPD765A_READ_COMPLETION_CYCLES,
            ),
            (
                &[0x46, 0x00, 0, 0, 1, 3, 1, 0x35, 0xFF],
                ST1_MISSING_ADDRESS_MARK,
                UPD765A_READ_COMPLETION_CYCLES,
            ),
            (
                &[0x4D, 0x00, 3, 4, 0x74, 0xE5],
                0,
                UPD765A_WRITE_COMPLETION_CYCLES,
            ),
        ];
        for (command, st1, completion_cycles) in commands {
            let mut drives = drives();
            let mut unmatched = SequencerMedium {
                data_rate: ControllerDataRate::Unmatched(300_000),
                ..medium(Some(&image), &mut drives)
            };
            let mut fdc = controller_with_command(SPECIFY_DMA, command);
            fdc.state.hlt = 1;
            let run = run_dma(fdc, timing, &mut unmatched, 0, None, |_| 0);
            assert_time(
                run.interrupt,
                2 * revolution + completion_cycles * NANOSECONDS_PER_SECOND / CLOCK_HZ,
                "the interrupt",
            );
            assert!(run.formatted.is_empty());
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[1], st1, "{command:02X?}");
        }
    }

    #[test]
    fn multi_track_read_past_eot_of_head_1_ends_with_end_of_cylinder() {
        let image = patterned_disk();
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, &[0xC6, 0x00, 0, 0, 8, 3, 8, 0x35, 0xFF]);
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            None,
            |_| 0,
        );
        assert_eq!(run.bytes_read.len(), 9 * SECTOR_BYTES);
        assert_eq!(
            run.bytes_read[8 * SECTOR_BYTES..],
            (0..SECTOR_BYTES)
                .map(|offset| pattern_byte(TRACK_BYTES + 7 * SECTOR_BYTES + offset))
                .collect::<Vec<u8>>()[..]
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [
                0x40 | ST0_HEAD_ADDRESS,
                ST1_END_OF_CYLINDER,
                0x00,
                0,
                0,
                1,
                3
            ]
        );
    }

    #[test]
    fn terminal_count_mid_write_sector_fills_the_rest_with_zeros() {
        let image = patterned_disk();
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, &[0x45, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF]);
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            Some(100),
            |_| 0xA5,
        );
        assert_eq!(run.byte_times.len(), 100);
        assert_eq!(run.stored.len(), 1);
        let stored = &run.stored[0];
        assert_eq!((stored.track_index, stored.slot), (0, 0));
        assert!(!stored.deleted_mark);
        assert!(stored.data[..100].iter().all(|&byte| byte == 0xA5));
        assert!(stored.data[100..].iter().all(|&byte| byte == 0x00));
        assert_eq!(stored.data.len(), SECTOR_BYTES);
        let crc_end = cell_time(FIRST_ID_MARK_CELL + ID_MARK_TO_CRC_END_CELLS);
        assert!(
            stored.at.abs_diff(crc_end) <= 1,
            "sector stored at {} ns",
            stored.at
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 0, 0, 2, 3]);
    }

    #[test]
    fn cylinder_mismatch_sets_wrong_and_bad_cylinder() {
        for (recorded_cylinder, expected_st2) in [
            (5, ST2_WRONG_CYLINDER),
            (0xFF, ST2_WRONG_CYLINDER | ST2_BAD_CYLINDER),
        ] {
            let mut image = patterned_disk();
            for slot in 0..8 {
                image.sector_at_index_mut(0, slot).unwrap().cylinder = recorded_cylinder;
            }
            let mut drives = drives();
            let fdc =
                controller_with_command(SPECIFY_DMA, &[0x46, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF]);
            let run = run_dma(
                fdc,
                TIMING,
                &mut medium(Some(&image), &mut drives),
                0,
                None,
                |_| 0,
            );
            let mut fdc = run.fdc;
            let result = result_bytes(&mut fdc);
            assert_eq!(result[..3], [0x40, ST1_NO_DATA, expected_st2]);
            assert_eq!(
                run.interrupt,
                2 * DRIVE.high_density_revolution_nanoseconds
                    + LATENCIES.read_completion_nanoseconds
            );
        }
    }

    #[test]
    fn read_id_without_a_disk_waits_until_a_reset_or_follows_the_ready_line() {
        let mut ready_drives = drives();
        let mut ready = medium(None, &mut ready_drives);
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        fdc.state.drive_has_disk = 0;
        fdc.state.control = CTRL_FORCED_READY;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        while let Some(now) = sequencer.next_due() {
            assert_eq!(
                sequencer.advance(now, &mut fdc, &mut ready),
                SequencerAction::None
            );
        }
        assert!(sequencer.state.wait.held);
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        sequencer.assert_reset(0, &mut fdc, ready.drives);
        fdc.write_control(0x80);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);

        let mut drives = drives();
        let mut not_ready = medium(None, &mut drives);
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        fdc.state.drive_has_disk = 0;
        let run = run_dma(fdc, TIMING, &mut not_ready, 0, None, |_| 0);
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..2], [0x40 | ST0_NOT_READY, 0x00]);
        assert_eq!(
            run.interrupt,
            LATENCIES.execution_start_nanoseconds + LATENCIES.read_completion_nanoseconds
        );
    }

    /// Returns a controller after SPECIFY with a step rate, HLT = 1 and DMA
    /// mode, with disks in drives 0 and 1.
    pub(super) fn controller_with_step_rate(step_rate: u8) -> Upd765aFdc {
        let mut fdc = Upd765aFdc::new();
        fdc.state.drive_has_disk = 0x03;
        for byte in [0x03, (step_rate << 4) | 0x0F, SPECIFY_DMA] {
            fdc.write_data(byte);
        }
        fdc
    }

    /// Writes SEEK, or RECALIBRATE when `cylinder` is `None`, for a drive at
    /// `now` and starts it in the sequencer.
    pub(super) fn write_seek(
        fdc: &mut Upd765aFdc,
        sequencer: &mut FdcSequencer,
        now: u64,
        drive: u8,
        cylinder: Option<u8>,
        data_rate: ControllerDataRate,
    ) {
        let bytes = match cylinder {
            Some(cylinder) => vec![0x0F, drive, cylinder],
            None => vec![0x07, drive],
        };
        let mut action = FdcAction::None;
        for byte in bytes {
            action = fdc.write_data(byte);
        }
        let FdcAction::StartSeek { drive, target } = action else {
            panic!("the command started no seek: {action:?}");
        };
        sequencer.start_seek(now, fdc, drive, target, data_rate, StepWidth::OneCylinder);
    }

    /// Runs the due items of the sequencer up to its first interrupt and
    /// returns the time of the interrupt.
    pub(super) fn run_to_interrupt(
        sequencer: &mut FdcSequencer,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> u64 {
        while let Some(now) = sequencer.next_due() {
            if sequencer.advance(now, fdc, medium) == SequencerAction::Interrupt {
                return now;
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    /// Takes the ST0 and PCN of SENSE INTERRUPT STATUS.
    pub(super) fn sense_interrupt(fdc: &mut Upd765aFdc) -> (u8, u8) {
        fdc.write_data(0x08);
        let status = fdc.read_data();
        let cylinder = if status == 0x80 { 0 } else { fdc.read_data() };
        (status, cylinder)
    }

    #[test]
    fn head_loads_when_it_is_unloaded_on_the_drive() {
        /// Head load time of HLT = 1: longer than the time to the first ID.
        const HEAD_LOAD_UNIT: u64 = 3_000_000;
        let latencies = SequencerLatencies {
            head_load_unit_nanoseconds: HEAD_LOAD_UNIT,
            ..LATENCIES
        };
        let timing = SequencerTiming {
            high_density: latencies,
            double_density: latencies,
        };
        let image = patterned_disk();
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        let mut now = 0;
        let read_id = |fdc: &mut Upd765aFdc,
                       sequencer: &mut FdcSequencer,
                       drives: &mut [FloppyDrive; DRIVE_COUNT],
                       start: u64|
         -> (bool, u8, u64) {
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            sequencer.start(start, HIGH_DENSITY);
            let mut medium = medium(Some(&image), drives);
            let first_step = sequencer.next_due().expect("the command has a first step");
            sequencer.advance(first_step, fdc, &mut medium);
            let loading = sequencer.state.step == SequencerStep::HeadLoad;
            let interrupt = run_to_interrupt(sequencer, fdc, &mut medium);
            let result = result_bytes(fdc);
            (loading, result[5], interrupt)
        };

        let (loading, record, interrupt) = read_id(&mut fdc, &mut sequencer, &mut drives, now);
        assert!(loading, "the head loads at power-on");
        assert_eq!(record, 2, "the load of 3 ms passes the ID of sector 1");
        now = interrupt;
        let (loading, _, interrupt) = read_id(&mut fdc, &mut sequencer, &mut drives, now);
        assert!(!loading, "the head stays loaded");
        now = interrupt;

        write_seek(&mut fdc, &mut sequencer, now, 0, Some(0), HIGH_DENSITY);
        now = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        sense_interrupt(&mut fdc);
        let (loading, _, interrupt) = read_id(&mut fdc, &mut sequencer, &mut drives, now);
        assert!(!loading, "a seek without a step keeps the head loaded");
        now = interrupt;

        write_seek(&mut fdc, &mut sequencer, now, 0, Some(1), HIGH_DENSITY);
        now = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        sense_interrupt(&mut fdc);
        let (loading, _, interrupt) = read_id(&mut fdc, &mut sequencer, &mut drives, now);
        assert_eq!(
            loading, STEP_PULSE_UNLOADS_HEAD,
            "a step pulse unloads the head"
        );
        now = interrupt;

        let head_unload_time = 15 * LATENCIES.head_unload_unit_nanoseconds;
        let (loading, _, _) = read_id(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            now + head_unload_time,
        );
        assert!(loading, "the head unloads after the head unload time");
    }

    #[test]
    fn hlt_0_and_hut_0_take_the_longest_times() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let unit = timing.high_density.step_unit_nanoseconds;
        let sequencer = FdcSequencer::new(timing);
        let mut fdc = controller_with_step_rate(0x0B);
        for (hlt, units) in [(0, 128), (1, 1), (0x7F, 127)] {
            fdc.state.hlt = hlt;
            assert_eq!(sequencer.head_load_nanoseconds(&fdc), units * 2 * unit);
        }
        for (hut, units) in [(0, 16), (1, 1), (0x0F, 15)] {
            fdc.state.hut = hut;
            assert_eq!(sequencer.head_unload_nanoseconds(&fdc), units * 16 * unit);
        }
    }

    #[test]
    fn command_follows_the_spindle_through_a_motor_stop_and_start() {
        const COASTING_DRIVE: DriveModel = DriveModel {
            spin_up_nanoseconds: 500_000_000,
            coast_down_nanoseconds: 1_000_000_000,
            ..DRIVE
        };
        let image = patterned_disk();
        let mut drives: [FloppyDrive; DRIVE_COUNT] =
            std::array::from_fn(|_| FloppyDrive::spinning(COASTING_DRIVE));
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut coasting = medium(Some(&image), &mut drives);
        while sequencer.state.step != SequencerStep::IdFound {
            let now = sequencer.next_due().expect("the search runs");
            sequencer.advance(now, &mut fdc, &mut coasting);
        }
        let at_full_speed = sequencer.state.wait.time_nanoseconds;
        coasting.drives[0].stop_motor(1_000_000);
        sequencer.follow_spindle(1_000_000, &mut fdc, &mut coasting);
        let coasting = sequencer.state.wait.time_nanoseconds;
        assert!(
            coasting > at_full_speed,
            "the coasting disk brings the ID later"
        );
        assert!(coasting < at_full_speed + 10_000);

        let mut drives: [FloppyDrive; DRIVE_COUNT] =
            std::array::from_fn(|_| FloppyDrive::spinning(DRIVE));
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut stopping = medium(Some(&image), &mut drives);
        sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut stopping);
        stopping.drives[0].stop_motor(1_000_000);
        sequencer.follow_spindle(1_000_000, &mut fdc, &mut stopping);
        assert!(sequencer.state.wait.held);
        assert_eq!(sequencer.next_due(), None);
        stopping.drives[0].start_motor(50_000_000);
        sequencer.follow_spindle(50_000_000, &mut fdc, &mut stopping);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut stopping);
        assert!((50_000_000..70_000_000).contains(&interrupt));
        assert_eq!(result_bytes(&mut fdc)[5], 1);
    }

    /// FD-235HG that starts, stops and changes its speed at once. The signal
    /// hold has its measured length.
    const HOLDING_DRIVE: DriveModel = DriveModel {
        spin_up_nanoseconds: 0,
        coast_down_nanoseconds: 0,
        ..FD235HG
    };

    /// Signal hold of [`HOLDING_DRIVE`].
    const HOLD: u64 = HOLDING_DRIVE.signal_hold_nanoseconds;

    /// Revolution time of a 2HD disk in the 1.23 MB mode.
    const REVOLUTION: u64 = HOLDING_DRIVE.high_density_revolution_nanoseconds;

    /// Revolution time of a 2HD disk in the 1.44 MB mode.
    const HIGH_CAPACITY_REVOLUTION: u64 = HOLDING_DRIVE.high_capacity_revolution_nanoseconds;

    /// Drive time at which [`restarted_drives`] start their motors.
    const RESTART: u64 = 2_050_000_000;

    /// Drive time at which [`change_to_360_rpm`] changes the speed: a quarter of
    /// a revolution at 300 rpm.
    const SPEED_CHANGE: u64 = HIGH_CAPACITY_REVOLUTION / 4;

    /// READ ID on drive 0.
    const READ_ID: &[u8] = &[0x4A, 0x00];

    /// Returns drives with a 2HD disk at the speed of an access mode from drive
    /// time 0.
    fn holding_drives(access_mode: AccessMode) -> [FloppyDrive; DRIVE_COUNT] {
        std::array::from_fn(|_| {
            let mut drive = FloppyDrive::spinning(HOLDING_DRIVE);
            let disk = Some(MediaDensity::High);
            drive.run_at_selected_speed(MediaDensity::High, access_mode, disk, 0);
            drive
        })
    }

    /// Returns drives with a 2HD disk whose motors stopped at an index pulse
    /// and start at [`RESTART`]. An index pulse passes at that time.
    fn restarted_drives(access_mode: AccessMode) -> [FloppyDrive; DRIVE_COUNT] {
        let mut drives = holding_drives(access_mode);
        for drive in &mut drives {
            drive.stop_motor(10 * drive.spindle().revolution_nanoseconds());
            drive.start_motor(RESTART);
        }
        drives
    }

    /// Selects 360 rpm for the 2HD disk in drive 0 at `now` and lets the
    /// sequencer follow twice.
    fn select_360_rpm(
        now: u64,
        fdc: &mut Upd765aFdc,
        sequencer: &mut FdcSequencer,
        medium: &mut SequencerMedium<'_>,
    ) {
        let disk = Some(MediaDensity::High);
        medium.drives[0].select_speed(MediaDensity::High, AccessMode::Standard, disk, now);
        sequencer.follow_spindle(now, fdc, medium);
        let state = sequencer.capture_state();
        sequencer.follow_spindle(now + 1_000_000, fdc, medium);
        assert_eq!(sequencer.capture_state(), state, "no new hold began");
    }

    /// Host byte of a SCAN in [`finish_read`].
    const SCAN_BYTE: u8 = 0x01;

    /// Runs a read or a SCAN to its interrupt. Returns its bytes with their
    /// times and the time of the interrupt.
    fn finish_read(
        sequencer: &mut FdcSequencer,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) -> (Vec<(u8, u64)>, u64) {
        let mut bytes = Vec::new();
        while let Some(now) = sequencer.next_due() {
            match sequencer.advance(now, fdc, medium) {
                SequencerAction::TransferByte if fdc.state.exec_reading => {
                    bytes.push((fdc.read_data(), now));
                }
                SequencerAction::TransferByte => {
                    fdc.write_data(SCAN_BYTE);
                    bytes.push((SCAN_BYTE, now));
                }
                SequencerAction::Interrupt => return (bytes, now),
                SequencerAction::None
                | SequencerAction::StepPulse
                | SequencerAction::StoreSector { .. }
                | SequencerAction::FormatTrack { .. } => {}
            }
        }
        panic!("the sequencer stopped without an interrupt");
    }

    /// Starts a command at drive time 0 on a disk at 300 rpm and changes the
    /// speed to 360 rpm at [`SPEED_CHANGE`].
    fn change_to_360_rpm(
        command: &[u8],
        medium: &mut SequencerMedium<'_>,
    ) -> (Upd765aFdc, FdcSequencer) {
        let mut fdc = controller_with_command(SPECIFY_DMA, command);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, medium);
        assert!(sequencer.next_due().unwrap() > SPEED_CHANGE);
        select_360_rpm(SPEED_CHANGE, &mut fdc, &mut sequencer, medium);
        (fdc, sequencer)
    }

    #[test]
    fn a_read_during_a_signal_hold_takes_the_first_ids_after_the_hold() {
        let image = patterned_disk();
        // The hold ends in the third revolution behind its last ID field.
        let hold_end_angle = HOLD - 2 * REVOLUTION;
        assert!((cell_time(id_mark_cell(7))..REVOLUTION).contains(&hold_end_angle));
        let third_index = RESTART + 3 * REVOLUTION;
        for (command, record, bytes, end_cell) in [
            (READ_ID, 1, 0, id_mark_cell(0) + ID_MARK_TO_ID_END_CELLS),
            (
                &[0x46, 0, 0, 0, 5, 3, 8, 0x35, 0xFF],
                6,
                SECTOR_BYTES,
                id_mark_cell(4) + ID_MARK_TO_CRC_END_CELLS,
            ),
        ] {
            let mut drives = restarted_drives(AccessMode::Standard);
            let run = run_dma(
                controller_with_command(SPECIFY_DMA, command),
                TIMING,
                &mut medium(Some(&image), &mut drives),
                RESTART + 1_000_000,
                Some(SECTOR_BYTES),
                |_| 0,
            );
            assert_eq!(run.bytes_read.len(), bytes);
            assert_time(
                run.interrupt,
                third_index + cell_time(end_cell) + LATENCIES.read_completion_nanoseconds,
                "interrupt",
            );
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, record, 3]);
        }
    }

    #[test]
    fn a_command_on_a_drive_with_a_signal_hold_waits_for_the_motor() {
        let image = patterned_disk();
        for running in [false, true] {
            let mut drives = holding_drives(AccessMode::Standard);
            let stop = 10 * REVOLUTION;
            let mut fdc = controller_with_command(SPECIFY_DMA, READ_ID);
            let mut sequencer = FdcSequencer::new(TIMING);
            let mut medium = medium(Some(&image), &mut drives);
            if running {
                sequencer.start(stop - 1_000_000, HIGH_DENSITY);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
                assert!(sequencer.next_due().is_some());
                medium.drives[0].stop_motor(stop);
                sequencer.follow_spindle(stop, &mut fdc, &mut medium);
            } else {
                medium.drives[0].stop_motor(stop);
                sequencer.start(stop + 1_000_000, HIGH_DENSITY);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
            }
            assert_eq!(sequencer.next_due(), None);
            assert!(FdcSequencer::validate_state(&sequencer.capture_state(), &fdc).is_ok());
            sequencer.follow_spindle(RESTART - 1_000_000, &mut fdc, &mut medium);
            assert_eq!(sequencer.next_due(), None);

            medium.drives[0].start_motor(RESTART);
            sequencer.follow_spindle(RESTART, &mut fdc, &mut medium);
            let (_, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
            assert_time(
                interrupt,
                RESTART
                    + 3 * REVOLUTION
                    + cell_time(id_mark_cell(0) + ID_MARK_TO_ID_END_CELLS)
                    + LATENCIES.read_completion_nanoseconds,
                "interrupt",
            );
            assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, 1, 3]);
        }
    }

    #[test]
    fn a_search_that_runs_when_the_speed_changes_starts_again_after_the_hold() {
        let image = patterned_disk();
        let mut drives = holding_drives(AccessMode::HighCapacity);
        let mut medium = medium(Some(&image), &mut drives);
        let read = [0x46, 0, 0, 0, 5, 3, 5, 0x35, 0xFF];
        let (mut fdc, mut sequencer) = change_to_360_rpm(&read, &mut medium);
        let (bytes, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
        let third_index = SPEED_CHANGE + REVOLUTION * 11 / 4;
        assert!(bytes.iter().map(|&(byte, _)| byte).eq(slot_bytes(4)));
        assert_time(
            bytes[0].1,
            third_index + cell_time(id_mark_cell(4) + ID_MARK_TO_DATA_CELLS + 1),
            "first byte",
        );
        assert_time(
            interrupt,
            third_index
                + cell_time(id_mark_cell(4) + ID_MARK_TO_CRC_END_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "interrupt",
        );
    }

    #[test]
    fn a_failing_search_counts_two_index_pulses_from_the_end_of_the_hold() {
        let image = patterned_disk();
        let read = [0x46, 0, 0, 0, 9, 3, 9, 0x35, 0xFF];
        let mut drives = restarted_drives(AccessMode::Standard);
        let run = run_dma(
            controller_with_command(SPECIFY_DMA, &read),
            TIMING,
            &mut medium(Some(&image), &mut drives),
            RESTART + 1_000_000,
            None,
            |_| 0,
        );
        assert_time(
            run.interrupt,
            RESTART + 4 * REVOLUTION + LATENCIES.read_completion_nanoseconds,
            "interrupt after a motor start",
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_NO_DATA, 0x00]);

        let mut drives = holding_drives(AccessMode::HighCapacity);
        let mut medium = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer) = change_to_360_rpm(&read, &mut medium);
        let (_, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
        assert_time(
            interrupt,
            SPEED_CHANGE + REVOLUTION * 19 / 4 + LATENCIES.read_completion_nanoseconds,
            "interrupt after a speed change",
        );
        assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_NO_DATA, 0x00]);
    }

    /// FD-235HG without the gate that withholds the index after a step.
    const GATELESS_DRIVE: DriveModel = DriveModel {
        index_waits_for_step_settle: false,
        ..FD235HG
    };

    /// Runs a command that starts 2.8 ms ahead of the first index pulse. The
    /// last step onto cylinder 1 lies 5 ms ahead of this pulse.
    fn run_after_step(model: DriveModel, command: &[u8]) -> DmaRun {
        let image = patterned_disk();
        let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(model));
        drives[0].run_at_selected_speed(
            MediaDensity::High,
            AccessMode::Standard,
            Some(MediaDensity::High),
            0,
        );
        drives[0].step_pulse(REVOLUTION - 5_000_000, StepDirection::Inward);
        run_dma(
            controller_with_command(SPECIFY_DMA, command),
            TIMING,
            &mut medium(Some(&image), &mut drives),
            REVOLUTION - 2_800_000,
            Some(SECTOR_BYTES),
            |_| 0x03,
        )
    }

    /// The ID of sector 1 passes while the head settles.
    #[test]
    fn a_search_after_a_step_counts_only_the_index_pulses_that_the_drive_gives() {
        let read = [0x46, 0, 1, 0, 1, 3, 8, 0x35, 0xFF];
        let run = run_after_step(FD235HG, &read);
        assert_eq!(run.bytes_read.len(), SECTOR_BYTES);
        assert_eq!(run.bytes_read[0], pattern_byte(2 * TRACK_BYTES));
        assert_time(
            run.interrupt,
            2 * REVOLUTION
                + cell_time(FIRST_ID_MARK_CELL + ID_MARK_TO_CRC_END_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "interrupt of the read",
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..3], [0x00, 0x00, 0x00]);

        let run = run_after_step(GATELESS_DRIVE, &read);
        assert!(run.bytes_read.is_empty());
        assert_time(
            run.interrupt,
            2 * REVOLUTION + LATENCIES.read_completion_nanoseconds,
            "interrupt of the search",
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_NO_DATA, 0x00]);
    }

    #[test]
    fn a_format_and_read_diagnostic_after_a_step_wait_for_an_index_that_the_drive_gives() {
        for (model, index) in [(FD235HG, 2 * REVOLUTION), (GATELESS_DRIVE, REVOLUTION)] {
            let run = run_after_step(model, FORMAT_TRACK);
            assert_time(
                run.byte_times[0],
                index + cell_time(FIRST_ID_MARK_CELL + 4),
                "first ID byte",
            );
            assert_time(run.formatted[0].2, index + REVOLUTION, "track end");
        }
        // Without the gate the first ID after the index passes the settling head.
        for (model, sector) in [(FD235HG, 0), (GATELESS_DRIVE, 1)] {
            let run = run_after_step(model, &[0x42, 0, 1, 0, 1, 3, 8, 0x35, 0xFF]);
            assert_eq!(
                run.bytes_read[0],
                pattern_byte(2 * TRACK_BYTES + sector * SECTOR_BYTES)
            );
        }
    }

    #[test]
    fn a_format_and_read_diagnostic_wait_for_the_first_index_after_the_hold() {
        let image = patterned_disk();
        let mut drives = restarted_drives(AccessMode::Standard);
        let run = run_dma(
            controller_with_command(SPECIFY_DMA, FORMAT_TRACK),
            TIMING,
            &mut medium(Some(&image), &mut drives),
            RESTART + 1_000_000,
            None,
            |_| 0x03,
        );
        assert_time(
            run.byte_times[0],
            RESTART + 3 * REVOLUTION + cell_time(FIRST_ID_MARK_CELL + 4),
            "first ID byte",
        );
        assert_time(run.formatted[0].2, RESTART + 4 * REVOLUTION, "track end");

        let mut drives = holding_drives(AccessMode::HighCapacity);
        let mut changing = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer) = change_to_360_rpm(FORMAT_TRACK, &mut changing);
        let (_, first_byte) = advance_write(&mut fdc, &mut sequencer, &mut changing, 1);
        assert_time(
            first_byte,
            SPEED_CHANGE + REVOLUTION * 15 / 4 + cell_time(FIRST_ID_MARK_CELL + 4),
            "first ID byte after a speed change",
        );

        let mut drives = restarted_drives(AccessMode::Standard);
        let run = run_dma(
            controller_with_command(SPECIFY_DMA, &[0x42, 0, 0, 0, 1, 3, 8, 0x35, 0xFF]),
            TIMING,
            &mut medium(Some(&image), &mut drives),
            RESTART + 1_000_000,
            None,
            |_| 0,
        );
        assert_eq!(run.bytes_read.len(), TRACK_BYTES);
        assert_time(
            run.byte_times[0],
            RESTART + 3 * REVOLUTION + cell_time(id_mark_cell(0) + ID_MARK_TO_DATA_CELLS + 1),
            "first byte of READ DIAGNOSTIC",
        );
    }

    #[test]
    fn read_diagnostic_continues_with_the_next_id_after_a_hold() {
        let image = patterned_disk();
        for pause in [false, true] {
            let mut drives = holding_drives(AccessMode::Standard);
            let mut medium = medium(Some(&image), &mut drives);
            let command = [0x42, 0, 0, 0, 1, 3, 2, 0x35, 0xFF];
            let mut fdc = controller_with_command(SPECIFY_DMA, &command);
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, HIGH_DENSITY);
            let mut now = 0;
            while sequencer.state.diagnostic_sectors == 0 {
                now = sequencer.next_due().expect("the first sector passes");
                if sequencer.advance(now, &mut fdc, &mut medium) == SequencerAction::TransferByte {
                    fdc.read_data();
                }
            }
            medium.drives[0].stop_motor(now);
            let mut start = now;
            if pause {
                sequencer.follow_spindle(now, &mut fdc, &mut medium);
                assert_eq!(sequencer.next_due(), None);
                start += 50_000_000;
            }
            medium.drives[0].start_motor(start);
            sequencer.follow_spindle(start, &mut fdc, &mut medium);
            let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut medium);
            assert!(bytes[0].1 > start + HOLD);
            assert!(bytes[0].1 < start + HOLD + REVOLUTION / 4);
            assert!(bytes.iter().map(|&(byte, _)| byte).eq(slot_bytes(1)));
        }
    }

    #[test]
    fn read_diagnostic_waits_for_the_index_again_when_a_hold_begins_before_its_first_id() {
        let image = patterned_disk();
        let mut drives = holding_drives(AccessMode::Standard);
        let mut medium = medium(Some(&image), &mut drives);
        let command = [0x42, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];
        let mut fdc = controller_with_command(SPECIFY_DMA, &command);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        while sequencer.state.step != SequencerStep::IdFound {
            let now = sequencer.next_due().expect("the index passes");
            sequencer.advance(now, &mut fdc, &mut medium);
        }
        let restart = REVOLUTION + 1_000_000;
        assert!(sequencer.next_due().unwrap() > restart);
        medium.drives[0].stop_motor(restart);
        medium.drives[0].start_motor(restart);
        sequencer.follow_spindle(restart, &mut fdc, &mut medium);
        let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut medium);
        assert_time(
            bytes[0].1,
            4 * REVOLUTION + cell_time(id_mark_cell(0) + ID_MARK_TO_DATA_CELLS + 1),
            "first byte",
        );
        assert!(
            bytes
                .iter()
                .map(|&(byte, _)| byte)
                .eq((0..TRACK_BYTES).map(pattern_byte))
        );
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER, 0x00, 0, 0, 8, 3]
        );
    }

    /// Returns a disk with the sectors of the patterned disk in reversed order.
    /// Sector 9 replaces sector 8. The data bytes of a sector hold its number.
    fn reversed_disk() -> FloppyImage {
        let sectors = [9, 7, 6, 5, 4, 3, 2, 1].map(|record| (record, 3, vec![record; 1024]));
        track_disk(&sectors)
    }

    /// Returns a disk behind a register that selects a drive.
    fn register_medium<'a>(
        image: &'a FloppyImage,
        drives: &'a mut [FloppyDrive; DRIVE_COUNT],
        drive: usize,
    ) -> SequencerMedium<'a> {
        SequencerMedium {
            drive_select: DriveSelect::Register {
                drive,
                selected: true,
            },
            ..medium(Some(image), drives)
        }
    }

    #[test]
    fn a_search_starts_again_on_another_selected_drive() {
        let (first, second) = (patterned_disk(), reversed_disk());
        let mut drives = drives();
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x46, 0, 0, 0, 1, 3, 1, 0x35, 0xFF]);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        while sequencer.state.step != SequencerStep::IdFound {
            let now = sequencer.next_due().expect("the search runs");
            let mut medium = register_medium(&first, &mut drives, 0);
            sequencer.advance(now, &mut fdc, &mut medium);
        }
        let mut medium = register_medium(&second, &mut drives, 1);
        sequencer.follow_spindle(1_000_000, &mut fdc, &mut medium);
        let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut medium);
        assert!(bytes.iter().map(|&(byte, _)| byte).eq([1; SECTOR_BYTES]));
    }

    /// Starts a command at drive time 0 and serves its first ten bytes. Returns
    /// the time of the last one.
    fn serve_ten_bytes(
        command: &[u8],
        medium: &mut SequencerMedium<'_>,
    ) -> (Upd765aFdc, FdcSequencer, u64) {
        let mut fdc = controller_with_command(SPECIFY_DMA, command);
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut served = 0;
        loop {
            let now = sequencer.next_due().expect("the command runs");
            if sequencer.advance(now, &mut fdc, medium) != SequencerAction::TransferByte {
                continue;
            }
            if fdc.state.exec_reading {
                fdc.read_data();
            } else {
                fdc.write_data(1);
            }
            served += 1;
            if served == 10 {
                return (fdc, sequencer, now);
            }
        }
    }

    #[test]
    fn a_drive_without_a_select_ends_a_transfer_in_progress() {
        let image = patterned_disk();
        for (command, expected) in [
            (SEARCHES[0], [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR]),
            (SEARCHES[2], [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR]),
            (WRITE_TRACK, [0x40 | ST0_EQUIPMENT_CHECK, 0, 0]),
            (FORMAT_TRACK, [0x40 | ST0_EQUIPMENT_CHECK, 0, 0]),
        ] {
            for (drive, selected) in [(1, true), (0, false)] {
                let mut drives = drives();
                let mut medium = register_medium(&image, &mut drives, 0);
                let (mut fdc, mut sequencer, now) = serve_ten_bytes(command, &mut medium);
                medium.drive_select = DriveSelect::Register { drive, selected };
                sequencer.follow_spindle(now, &mut fdc, &mut medium);
                let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut medium);
                assert!(bytes.is_empty(), "{command:X?}");
                assert_eq!(result_bytes(&mut fdc)[..3], expected, "{command:X?}");
            }
        }
    }

    #[test]
    fn a_motor_stop_ends_a_read_in_progress_on_a_drive_with_a_signal_hold() {
        let image = patterned_disk();
        for command in [SEARCHES[0], SEARCHES[2]] {
            let mut drives = holding_drives(AccessMode::Standard);
            let mut medium = medium(Some(&image), &mut drives);
            let (mut fdc, mut sequencer, now) = serve_ten_bytes(command, &mut medium);
            medium.drives[0].stop_motor(now);
            sequencer.follow_spindle(now, &mut fdc, &mut medium);
            let (bytes, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
            assert!(bytes.is_empty(), "{command:X?}");
            assert_eq!(interrupt, now + LATENCIES.read_completion_nanoseconds);
            assert_eq!(
                result_bytes(&mut fdc)[..3],
                [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR],
                "{command:X?}"
            );
        }
    }

    #[test]
    fn a_transfer_without_a_signal_hold_and_a_write_wait_for_the_motor() {
        let image = patterned_disk();
        for (drives, command) in [
            (drives(), SEARCHES[0]),
            (drives(), SEARCHES[2]),
            (drives(), WRITE_TRACK),
            (holding_drives(AccessMode::Standard), WRITE_TRACK),
        ] {
            let mut drives = drives;
            let mut medium = medium(Some(&image), &mut drives);
            let (mut fdc, mut sequencer, now) = serve_ten_bytes(command, &mut medium);
            let step = sequencer.state.step;
            medium.drives[0].stop_motor(now);
            sequencer.follow_spindle(now, &mut fdc, &mut medium);
            assert_eq!(sequencer.next_due(), None, "{command:X?}");
            medium.drives[0].start_motor(RESTART);
            sequencer.follow_spindle(RESTART, &mut fdc, &mut medium);
            assert_eq!(sequencer.state.step, step, "{command:X?}");
            assert!(sequencer.next_due().is_some(), "{command:X?}");
        }
    }

    /// A register sends the pulse of a seek on unit select 1 to the drive on
    /// which READ ID waits for the first ID.
    #[test]
    fn a_step_pulse_restarts_a_search_only_on_a_drive_that_gates_the_index() {
        for (model, cylinder, record) in [(FD235HG, 1, 2), (GATELESS_DRIVE, 0, 1)] {
            let image = patterned_disk();
            let mut drives = std::array::from_fn(|_| {
                let mut drive = FloppyDrive::spinning(model);
                let disk = Some(MediaDensity::High);
                drive.run_at_selected_speed(MediaDensity::High, AccessMode::Standard, disk, 0);
                drive
            });
            let mut fdc = specified_controller(SPECIFY_DMA);
            let mut sequencer = FdcSequencer::new(TIMING);
            write_seek(&mut fdc, &mut sequencer, 0, 1, Some(1), HIGH_DENSITY);
            for &byte in READ_ID {
                fdc.write_data(byte);
            }
            sequencer.start(20_000, HIGH_DENSITY);
            let mut medium = register_medium(&image, &mut drives, 0);
            let (_, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut medium);
            assert_time(
                interrupt,
                cell_time(id_mark_cell(u64::from(record - 1)) + ID_MARK_TO_ID_END_CELLS)
                    + LATENCIES.read_completion_nanoseconds,
                "interrupt",
            );
            assert_eq!(medium.drives[0].resting_cylinder(), 1);
            assert_eq!(result_bytes(&mut fdc), [0, 0, 0, cylinder, 0, record, 3]);
        }
    }

    /// Commands that search an ID or wait for the index and transfer no data
    /// to the disk. The last READ DATA finds no sector on the patterned disk.
    const SEARCHES: [&[u8]; 5] = [
        &[0x46, 0, 0, 0, 1, 3, 1, 0x35, 0xFF],
        READ_ID,
        &[0x51, 0, 0, 0, 1, 3, 1, 0x35, 0x01],
        &[0x42, 0, 0, 0, 9, 3, 1, 0x35, 0xFF],
        &[0x46, 0, 0, 0, 9, 3, 9, 0x35, 0xFF],
    ];

    /// Slot of [`reversed_disk`] on which each of the [`SEARCHES`] ends when
    /// the search starts between the index and the first ID.
    const FOUND_SLOTS: [u64; 5] = [7, 0, 7, 0, 0];

    /// Starts a command at `start` under the forced ready signal. The patterned
    /// disk leaves the drive one millisecond later and [`reversed_disk`] arrives
    /// at `arrival`. Returns the bytes and the time of the interrupt.
    fn swap_disk_during_a_search(
        command: &[u8],
        drives: &mut [FloppyDrive; DRIVE_COUNT],
        start: u64,
        arrival: u64,
    ) -> (Vec<(u8, u64)>, u64) {
        let first = patterned_disk();
        let next = reversed_disk();
        let mut fdc = controller_with_command(SPECIFY_DMA, command);
        fdc.state.control = CTRL_FORCED_READY;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(start, HIGH_DENSITY);
        let mut loaded = medium(Some(&first), drives);
        sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut loaded);
        let removal = start + 1_000_000;
        assert!(sequencer.next_due().unwrap() > removal);
        fdc.state.drive_has_disk = 0;
        sequencer.follow_spindle(removal, &mut fdc, &mut medium(None, drives));
        assert_eq!(sequencer.next_due(), None, "{command:02X?}");
        let mut arrived = medium(Some(&next), drives);
        sequencer.follow_spindle(arrival, &mut fdc, &mut arrived);
        let transfer = finish_read(&mut sequencer, &mut fdc, &mut arrived);
        let result = result_bytes(&mut fdc);
        assert_eq!(result[1] & !ST1_END_OF_CYLINDER, 0, "{command:02X?}");
        transfer
    }

    #[test]
    fn a_disk_that_leaves_during_a_search_lets_a_read_wait_for_the_next_disk() {
        let index = 4 * REVOLUTION;
        for (command, slot) in SEARCHES.into_iter().zip(FOUND_SLOTS) {
            let record = reversed_disk()
                .sector_at_index(0, slot as usize)
                .unwrap()
                .record;
            let read_id = command == READ_ID;
            let end_cell = if read_id {
                ID_MARK_TO_ID_END_CELLS
            } else {
                ID_MARK_TO_CRC_END_CELLS
            };
            let interrupt_after = |index: u64| {
                index
                    + cell_time(id_mark_cell(slot) + end_cell)
                    + LATENCIES.read_completion_nanoseconds
            };
            let bytes = if read_id { 0 } else { SECTOR_BYTES };
            let diagnostic = command[0] == 0x42;

            // The disk arrives 1 ms before the fourth index pulse.
            let mut drives = drives();
            let (data, interrupt) =
                swap_disk_during_a_search(command, &mut drives, 0, index - 1_000_000);
            assert_time(interrupt, interrupt_after(index), "normal search");
            assert_eq!(data.len(), bytes);
            assert!(data.iter().all(|&(byte, _)| byte == record));

            // The disk arrives behind the end of the hold and 2 ms after the
            // third index pulse.
            let mut drives = restarted_drives(AccessMode::Standard);
            let third_index = RESTART + 3 * REVOLUTION;
            let (data, interrupt) = swap_disk_during_a_search(
                command,
                &mut drives,
                RESTART + 1_000_000,
                third_index + 2_000_000,
            );
            let search_index = if diagnostic {
                third_index + REVOLUTION
            } else {
                third_index
            };
            assert_time(interrupt, interrupt_after(search_index), "hold");
            assert_eq!(data.len(), bytes);
            assert!(data.iter().all(|&(byte, _)| byte == record));
        }
    }

    /// Starts a multi sector command under the forced ready signal and runs it
    /// until `step` is due after its first sector. The host sends
    /// [`SCAN_BYTE`]. Returns the time of the last step.
    fn run_past_the_first_sector(
        command: &[u8],
        step: SequencerStep,
        medium: &mut SequencerMedium<'_>,
    ) -> (Upd765aFdc, FdcSequencer, u64) {
        let mut fdc = controller_with_command(SPECIFY_DMA, command);
        fdc.state.control = CTRL_FORCED_READY;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut bytes = 0;
        let mut now = 0;
        while bytes < SECTOR_BYTES || sequencer.state.step != step {
            now = sequencer.next_due().expect("the command continues");
            if sequencer.advance(now, &mut fdc, medium) == SequencerAction::TransferByte {
                if fdc.state.exec_reading {
                    fdc.read_data();
                } else {
                    fdc.write_data(SCAN_BYTE);
                }
                bytes += 1;
            }
        }
        assert_eq!(bytes, SECTOR_BYTES);
        (fdc, sequencer, now)
    }

    #[test]
    fn a_disk_that_leaves_between_two_sectors_ends_a_read_or_a_scan_with_data_error() {
        let normal = patterned_disk();
        let deleted = disk_with_sector(1, D88_DELETED_MARK, D88_STATUS_DELETED);
        let next = reversed_disk();
        let search = SequencerStep::IdFound;
        let skip = SequencerStep::SectorSkipped;
        for (opcode, step_of_scan, image, step) in [
            (0x46, 0xFF, &normal, search),
            (0x51, 0x01, &normal, search),
            (0x42, 0xFF, &normal, search),
            (0x66, 0xFF, &deleted, skip),
            (0x71, 0x01, &deleted, skip),
        ] {
            let command = [opcode, 0, 0, 0, 1, 3, 8, 0x35, step_of_scan];
            for swapped in [false, true] {
                let mut drives = drives();
                let mut loaded = medium(Some(image), &mut drives);
                let (mut fdc, mut sequencer, now) =
                    run_past_the_first_sector(&command, step, &mut loaded);
                fdc.state.drive_has_disk = 0;
                sequencer.follow_spindle(now, &mut fdc, &mut medium(None, &mut drives));
                let mut present = medium(swapped.then_some(&next), &mut drives);
                sequencer.follow_spindle(now, &mut fdc, &mut present);
                let (bytes, interrupt) = finish_read(&mut sequencer, &mut fdc, &mut present);
                let name = format!("{opcode:02X}h swapped {swapped}");
                assert!(bytes.is_empty(), "{name}");
                assert_eq!(interrupt, now + LATENCIES.read_completion_nanoseconds);
                let control_mark = if step == skip { ST2_CONTROL_MARK } else { 0 };
                let st2 = ST2_DATA_ERROR | control_mark;
                assert_eq!(
                    result_bytes(&mut fdc),
                    [0x40, ST1_DATA_ERROR, st2, 0, 0, 2, 3],
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn a_disk_that_leaves_at_a_skipped_first_sector_lets_a_read_wait_for_the_next_disk() {
        let image = disk_with_sector(0, D88_DELETED_MARK, D88_STATUS_DELETED);
        let mut drives = drives();
        let mut loaded = medium(Some(&image), &mut drives);
        let read = [0x66, 0, 0, 0, 1, 3, 2, 0x35, 0xFF];
        let mut fdc = controller_with_command(SPECIFY_DMA, &read);
        fdc.state.control = CTRL_FORCED_READY;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut now = 0;
        while sequencer.state.step != SequencerStep::SectorSkipped {
            now = sequencer.next_due().expect("the search runs");
            sequencer.advance(now, &mut fdc, &mut loaded);
        }
        fdc.state.drive_has_disk = 0;
        let mut empty = medium(None, &mut drives);
        sequencer.follow_spindle(now, &mut fdc, &mut empty);
        while let Some(now) = sequencer.next_due() {
            assert_eq!(
                sequencer.advance(now, &mut fdc, &mut empty),
                SequencerAction::None
            );
        }
        let next = reversed_disk();
        let mut arrived = medium(Some(&next), &mut drives);
        sequencer.follow_spindle(500_000_000, &mut fdc, &mut arrived);
        let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut arrived);
        assert!(bytes.iter().map(|&(byte, _)| byte).eq([2; SECTOR_BYTES]));
        assert_eq!(
            result_bytes(&mut fdc)[..3],
            [0x40, ST1_END_OF_CYLINDER, ST2_CONTROL_MARK]
        );
    }

    #[test]
    fn a_disk_that_leaves_between_two_sectors_lets_a_write_wait_for_the_next_disk() {
        let image = patterned_disk();
        let mut drives = drives();
        let mut loaded = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer, now) =
            run_past_the_first_sector(WRITE_TRACK, SequencerStep::IdFound, &mut loaded);
        fdc.state.drive_has_disk = 0;
        sequencer.follow_spindle(now, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(sequencer.next_due(), None);
        let mut next = medium(Some(&image), &mut drives);
        sequencer.follow_spindle(500_000_000, &mut fdc, &mut next);
        let (stored, _) = advance_write(&mut fdc, &mut sequencer, &mut next, usize::MAX);
        assert_eq!(stored, 7, "sectors 2 to 8");
        assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_END_OF_CYLINDER, 0]);
    }

    /// Encodes and decodes a runtime state.
    pub(super) fn round_trip<State: save_state::RuntimeState>(state: &State) -> State {
        let encoded = save_state::encode_runtime_state(state);
        save_state::decode_runtime_state(&encoded, 1 << 16).expect("the state decodes")
    }

    #[test]
    fn a_state_captured_during_a_hold_or_a_wait_for_the_motor_resumes_the_command() {
        let image = patterned_disk();
        for motor_runs in [true, false] {
            for command in [SEARCHES[0], READ_ID, SEARCHES[3]] {
                let mut drives = if motor_runs {
                    restarted_drives(AccessMode::Standard)
                } else {
                    let mut drives = holding_drives(AccessMode::Standard);
                    drives[0].stop_motor(10 * REVOLUTION);
                    drives
                };
                let mut fdc = controller_with_command(SPECIFY_DMA, command);
                let mut sequencer = FdcSequencer::new(TIMING);
                let start = RESTART + 1_000_000;
                sequencer.start(start, HIGH_DENSITY);
                let mut medium = self::medium(Some(&image), &mut drives);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
                assert_eq!(sequencer.next_due().is_some(), motor_runs);

                let mut restored_fdc = Upd765aFdc::new();
                restored_fdc.state = fdc.state.clone();
                let sequencer_state = round_trip(&sequencer.capture_state());
                assert!(FdcSequencer::validate_state(&sequencer_state, &fdc).is_ok());
                let mut restored_sequencer = FdcSequencer::new(TIMING);
                restored_sequencer.restore_state(sequencer_state);
                let mut restored_drives = std::array::from_fn(|index| {
                    let state = round_trip(&medium.drives[index].capture_state());
                    let mut drive = FloppyDrive::stopped(HOLDING_DRIVE);
                    assert!(drive.validate_state(&state).is_ok());
                    drive.restore_state(state);
                    drive
                });

                let finish = |sequencer: &mut FdcSequencer,
                              fdc: &mut Upd765aFdc,
                              medium: &mut SequencerMedium<'_>| {
                    let resume = start + 2_000_000;
                    medium.drives[0].start_motor(resume);
                    sequencer.follow_spindle(resume, fdc, medium);
                    let transfer = finish_read(sequencer, fdc, medium);
                    (transfer, result_bytes(fdc))
                };
                let expected = finish(&mut sequencer, &mut fdc, &mut medium);
                let resumed = finish(
                    &mut restored_sequencer,
                    &mut restored_fdc,
                    &mut self::medium(Some(&image), &mut restored_drives),
                );
                assert_eq!(resumed, expected, "{command:02X?} motor {motor_runs}");
                assert!(expected.0.1 > start + HOLD - 1_000_000);
            }
        }
    }

    #[test]
    fn a_data_field_in_progress_continues_during_a_hold() {
        let image = patterned_disk();
        let mut drives = holding_drives(AccessMode::HighCapacity);
        let mut medium = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer, change) = start_read_and_pass_a_sector(0, &mut medium);
        select_360_rpm(change, &mut fdc, &mut sequencer, &mut medium);
        let (bytes, _) = finish_read(&mut sequencer, &mut fdc, &mut medium);
        let rest = SECTOR_BYTES - 100;
        assert!(bytes[rest - 1].1 < change + REVOLUTION, "the field ends");
        assert!(bytes[rest].1 > change + HOLD, "the next sector follows");
        assert_eq!(bytes.len(), rest + 6 * SECTOR_BYTES);
    }

    #[test]
    fn a_sector_of_a_1440k_disk_passes_at_500_kbit_per_second_and_300_rpm() {
        const PITCH_CELLS: u64 = 658;
        const ID_MARK_TO_CRC_END: u64 = ID_MARK_TO_DATA_CELLS + 512 + 2;
        let sectors: Vec<_> = (1..=18)
            .map(|record| (record, 2, vec![record; 512]))
            .collect();
        let image = track_disk(&sectors);
        for (record, mut drives, start, index) in [
            (
                3,
                holding_drives(AccessMode::HighCapacity),
                HIGH_CAPACITY_REVOLUTION - 1_000_000,
                HIGH_CAPACITY_REVOLUTION,
            ),
            (
                18,
                restarted_drives(AccessMode::HighCapacity),
                RESTART,
                RESTART + 2 * HIGH_CAPACITY_REVOLUTION,
            ),
        ] {
            let command = [0x46, 0, 0, 0, record, 2, 18, 0x1B, 0xFF];
            let mut medium = medium(Some(&image), &mut drives);
            medium.access_mode = Some(AccessMode::HighCapacity);
            let run = run_dma(
                controller_with_command(SPECIFY_DMA, &command),
                TIMING,
                &mut medium,
                start,
                Some(512),
                |_| 0,
            );
            assert_eq!(run.bytes_read, [record; 512]);
            let id_mark = FIRST_ID_MARK_CELL + (u64::from(record) - 1) * PITCH_CELLS;
            let first_byte = id_mark + ID_MARK_TO_DATA_CELLS + 1;
            assert_time(run.byte_times[0], index + cell_time(first_byte), "first");
            assert_time(
                run.byte_times[511],
                index + cell_time(first_byte + 511),
                "last byte",
            );
            assert_time(
                run.interrupt,
                index
                    + cell_time(id_mark + ID_MARK_TO_CRC_END)
                    + LATENCIES.read_completion_nanoseconds,
                "interrupt",
            );
        }
    }

    #[test]
    fn command_on_an_empty_drive_starts_when_a_disk_arrives() {
        let image = patterned_disk();
        let mut drives = drives();
        let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        fdc.state.drive_has_disk = 0;
        fdc.state.control = CTRL_FORCED_READY;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut empty = medium(None, &mut drives);
        while let Some(now) = sequencer.next_due() {
            sequencer.advance(now, &mut fdc, &mut empty);
        }
        assert!(sequencer.state.wait.held);
        let mut loaded = medium(Some(&image), &mut drives);
        sequencer.follow_spindle(200_000_000, &mut fdc, &mut loaded);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut loaded);
        assert!(interrupt > 200_000_000);
        assert_eq!(result_bytes(&mut fdc)[0] & 0xC0, 0x00);
    }

    /// Starts a multi sector READ DATA on drive 0 and runs it until some bytes
    /// of the second sector passed.
    fn start_read_and_pass_a_sector(
        control: u8,
        medium: &mut SequencerMedium<'_>,
    ) -> (Upd765aFdc, FdcSequencer, u64) {
        let command = [0x46, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];
        let mut fdc = controller_with_command(SPECIFY_DMA, &command);
        fdc.state.control = control;
        let mut sequencer = FdcSequencer::new(TIMING);
        sequencer.start(0, HIGH_DENSITY);
        let mut bytes = 0;
        let mut now = 0;
        while bytes < SECTOR_BYTES + 100 {
            now = sequencer.next_due().expect("the read continues");
            if sequencer.advance(now, &mut fdc, medium) == SequencerAction::TransferByte {
                fdc.read_data();
                bytes += 1;
            }
        }
        (fdc, sequencer, now)
    }

    #[test]
    fn a_lost_ready_signal_ends_a_read_with_not_ready() {
        let image = patterned_disk();
        let mut drives = drives();
        let mut loaded = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer, now) = start_read_and_pass_a_sector(0x00, &mut loaded);
        fdc.state.drive_has_disk = 0;
        let mut empty = medium(None, &mut drives);
        sequencer.follow_spindle(now, &mut fdc, &mut empty);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut empty);
        assert_eq!(interrupt, now + LATENCIES.read_completion_nanoseconds);
        assert_eq!(result_bytes(&mut fdc)[..3], [0x48, 0x00, 0x00]);
    }

    #[test]
    fn a_disk_that_leaves_under_the_forced_ready_signal_ends_a_read_with_data_error() {
        let image = patterned_disk();
        let mut drives = drives();
        let mut loaded = medium(Some(&image), &mut drives);
        let (mut fdc, mut sequencer, now) =
            start_read_and_pass_a_sector(CTRL_FORCED_READY, &mut loaded);
        fdc.state.drive_has_disk = 0;
        let mut empty = medium(None, &mut drives);
        sequencer.follow_spindle(now, &mut fdc, &mut empty);
        while let Some(now) = sequencer.next_due() {
            if sequencer.advance(now, &mut fdc, &mut empty) == SequencerAction::TransferByte {
                fdc.read_data();
            }
        }
        assert_eq!(
            result_bytes(&mut fdc)[..3],
            [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR]
        );
    }

    /// WRITE DATA of all sectors of cylinder 0 head 0.
    const WRITE_TRACK: &[u8] = &[0x45, 0, 0, 0, 1, 3, 8, 0x35, 0xFF];

    /// FORMAT TRACK with 8 sectors of 1024 bytes.
    const FORMAT_TRACK: &[u8] = &[0x4D, 0, 3, 8, 0x74, 0xE5];

    /// Runs a write or a format until its interrupt, a held wait or `bytes`
    /// more bytes. Returns the number of the sectors and tracks that the
    /// machine stores and the time of the last step.
    fn advance_write(
        fdc: &mut Upd765aFdc,
        sequencer: &mut FdcSequencer,
        medium: &mut SequencerMedium<'_>,
        bytes: usize,
    ) -> (usize, u64) {
        let mut transferred = 0;
        let mut stored = 0;
        let mut time = 0;
        while let Some(now) = sequencer.next_due() {
            time = now;
            match sequencer.advance(now, fdc, medium) {
                SequencerAction::TransferByte => {
                    fdc.write_data(0x03);
                    transferred += 1;
                    if transferred == bytes {
                        break;
                    }
                }
                SequencerAction::StoreSector { .. } | SequencerAction::FormatTrack { .. } => {
                    stored += 1;
                }
                SequencerAction::Interrupt => break,
                SequencerAction::None | SequencerAction::StepPulse => {}
            }
        }
        (stored, time)
    }

    #[test]
    fn a_disk_that_leaves_during_a_write_or_a_format_stores_nothing_more() {
        let image = patterned_disk();
        for (command, bytes, sectors) in
            [(WRITE_TRACK, SECTOR_BYTES + 100, 1), (FORMAT_TRACK, 10, 0)]
        {
            for (control, result) in [
                (0x00, 0x48),
                (CTRL_FORCED_READY, 0x40 | ST0_EQUIPMENT_CHECK),
            ] {
                let mut drives = drives();
                let mut fdc = controller_with_command(SPECIFY_DMA, command);
                fdc.state.control = control;
                let mut sequencer = FdcSequencer::new(TIMING);
                sequencer.start(0, HIGH_DENSITY);
                let mut loaded = medium(Some(&image), &mut drives);
                let (stored, now) = advance_write(&mut fdc, &mut sequencer, &mut loaded, bytes);
                assert_eq!(stored, sectors, "{:02X}h", command[0]);

                fdc.state.drive_has_disk = 0;
                let mut empty = medium(None, &mut drives);
                sequencer.follow_spindle(now, &mut fdc, &mut empty);
                let mut next = medium(Some(&image), &mut drives);
                sequencer.follow_spindle(now, &mut fdc, &mut next);
                let (stored, _) = advance_write(&mut fdc, &mut sequencer, &mut next, 0);
                assert_eq!(stored, 0, "{:02X}h", command[0]);
                assert_eq!(
                    result_bytes(&mut fdc)[..3],
                    [result, 0x00, 0x00],
                    "{:02X}h control {control:02X}h",
                    command[0]
                );
            }
        }
    }

    #[test]
    fn a_disk_that_leaves_before_the_data_lets_a_write_or_a_format_wait_for_the_next_disk() {
        let image = patterned_disk();
        for (command, step, stores) in [
            (WRITE_TRACK, SequencerStep::IdFound, 8),
            (FORMAT_TRACK, SequencerStep::FormatIndex, 1),
        ] {
            let mut drives = drives();
            let mut fdc = controller_with_command(SPECIFY_DMA, command);
            fdc.state.control = CTRL_FORCED_READY;
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, HIGH_DENSITY);
            let mut loaded = medium(Some(&image), &mut drives);
            while sequencer.state.step != step {
                let now = sequencer.next_due().expect("the command starts");
                sequencer.advance(now, &mut fdc, &mut loaded);
            }
            fdc.state.drive_has_disk = 0;
            let mut empty = medium(None, &mut drives);
            sequencer.follow_spindle(1_000_000, &mut fdc, &mut empty);
            assert_eq!(sequencer.next_due(), None, "{:02X}h", command[0]);

            let mut next = medium(Some(&image), &mut drives);
            sequencer.follow_spindle(500_000_000, &mut fdc, &mut next);
            let (stored, end) = advance_write(&mut fdc, &mut sequencer, &mut next, usize::MAX);
            assert_eq!(stored, stores, "{:02X}h", command[0]);
            assert!(end > 500_000_000, "{:02X}h", command[0]);
        }
    }

    /// The protected disk arrives after a swap in the search, on a drive that
    /// was empty from the start, or during the head load on an empty drive.
    #[test]
    fn a_protected_disk_that_arrives_during_a_write_or_a_format_keeps_its_content() {
        const HEAD_LOAD_ARRIVAL: u64 = 1_000_000;
        const LATE_ARRIVAL: u64 = 500_000_000;
        let image = patterned_disk();
        let mut protected = patterned_disk();
        protected.write_protected = true;
        for command in [WRITE_TRACK, FORMAT_TRACK] {
            for (first, arrival) in [
                (Some(&image), LATE_ARRIVAL),
                (None, LATE_ARRIVAL),
                (None, HEAD_LOAD_ARRIVAL),
            ] {
                let name = format!(
                    "{:02X}h, first disk {}, arrival {arrival}",
                    command[0],
                    first.is_some()
                );
                let mut drives = drives();
                let mut fdc = controller_with_command(SPECIFY_DMA, command);
                fdc.state.control = CTRL_FORCED_READY;
                let mut sequencer = FdcSequencer::new(TIMING);
                sequencer.start(0, HIGH_DENSITY);
                let mut before = medium(first, &mut drives);
                let searches =
                    |step| matches!(step, SequencerStep::IdFound | SequencerStep::FormatIndex);
                while !searches(sequencer.state.step)
                    && let Some(now) = sequencer.next_due().filter(|&now| now <= arrival)
                {
                    sequencer.advance(now, &mut fdc, &mut before);
                }
                let mut empty = medium(None, &mut drives);
                sequencer.follow_spindle(arrival, &mut fdc, &mut empty);

                let mut next = medium(Some(&protected), &mut drives);
                sequencer.follow_spindle(arrival, &mut fdc, &mut next);
                let (stored, _) = advance_write(&mut fdc, &mut sequencer, &mut next, usize::MAX);
                assert_eq!(stored, 0, "{name}");
                assert_eq!(
                    result_bytes(&mut fdc)[..3],
                    [0x40, ST1_NOT_WRITABLE, 0x00],
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn sectors_of_128_bytes_marked_as_mfm_answer_commands_in_both_modes() {
        let image = build_mode_track(&[(true, 1, 0, 0x31), (true, 2, 1, 0x32)]);
        for mode in [0x00, 0x40] {
            let read = [mode | 0x06, 0, 0, 0, 1, 0, 1, 0x1B, 0x80];
            let run = run_command(&image, &read, Some(128));
            assert_eq!(run.bytes_read, [0x31; 128]);
            let run = run_command(&image, &[mode | 0x0A, 0], None);
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, 1, 0]);
        }
        let read = [0x06, 0, 0, 0, 2, 1, 2, 0x1B, 0xFF];
        let run = run_command(&image, &read, Some(256));
        assert!(run.bytes_read.is_empty(), "only 128 bytes fit both modes");
    }

    #[test]
    fn read_id_finds_the_track_of_a_40_cylinder_disk_on_two_drive_cylinders() {
        let tracks: Vec<Vec<ModeSector>> = (0..80).map(|track| vec![(true, track, 1, 0)]).collect();
        let tracks: Vec<&[ModeSector]> = tracks.iter().map(Vec::as_slice).collect();
        let mut bytes = build_mode_tracks(&tracks).to_bytes();
        for (media_byte, cylinder, record) in [(0x00, 24, 24), (0x00, 25, 24), (0x10, 24, 48)] {
            // The media byte of the header.
            bytes[0x1B] = media_byte;
            let image = FloppyImage::from_d88_bytes(&bytes).unwrap();
            let mut drives = drives();
            drives[0].place_head(cylinder);
            let mut medium = medium(Some(&image), &mut drives);
            medium.data_rate = DOUBLE_DENSITY;
            let fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
            let run = run_dma(fdc, TIMING, &mut medium, 0, None, |_| 0);
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc)[5],
                record,
                "{media_byte:02X}h {cylinder}"
            );
        }
    }

    #[test]
    fn read_id_of_a_40_cylinder_drive_finds_the_track_for_the_pitch_of_the_disk() {
        for (media_byte, track_count, cylinder, record) in [
            (0x00, 80, 21, 42),
            (0x00, 80, 24, 48),
            (0x10, 160, 21, 84),
            (0x10, 160, 24, 96),
        ] {
            let tracks: Vec<_> = (0..track_count)
                .map(|track| [(true, track, 1, 0)])
                .collect();
            let tracks: Vec<&[ModeSector]> = tracks.iter().map(|track| track.as_slice()).collect();
            let mut bytes = build_mode_tracks(&tracks).to_bytes();
            // The media byte of the header.
            bytes[0x1B] = media_byte;
            let image = FloppyImage::from_d88_bytes(&bytes).unwrap();
            for model in [YD580, YD625] {
                let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(model));
                drives[0].place_head(cylinder);
                let mut medium = medium(Some(&image), &mut drives);
                medium.data_rate = DOUBLE_DENSITY;
                let fdc = controller_with_command(SPECIFY_DMA, READ_ID);
                let mut fdc = run_dma(fdc, TIMING, &mut medium, 0, None, |_| 0).fdc;
                assert_eq!(
                    result_bytes(&mut fdc)[5],
                    record,
                    "{media_byte:02X}h {cylinder}"
                );
            }
        }
    }

    #[test]
    fn format_track_stores_on_the_track_that_a_read_finds() {
        for (media_type, cylinder, formatted) in [
            (D88MediaType::Disk2D, 20, 20),
            (D88MediaType::Disk2D, 21, 42),
            (D88MediaType::Disk2DD, 20, 40),
        ] {
            let disk = D88Disk::from_tracks(String::new(), false, media_type, Vec::new());
            let mut image = FloppyImage::from_d88(disk);
            let mut drives = drives();
            drives[0].place_head(cylinder);
            let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4D, 0, 1, 9, 0x54, 0xE5]);
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, DOUBLE_DENSITY);
            let mut position = None;
            let mut medium = medium(Some(&image), &mut drives);
            medium.data_rate = DOUBLE_DENSITY;
            while let Some(now) = sequencer.next_due() {
                match sequencer.advance(now, &mut fdc, &mut medium) {
                    SequencerAction::TransferByte => {
                        fdc.write_data(0x01);
                    }
                    SequencerAction::FormatTrack { cylinder, head } => {
                        position = Some((cylinder, head));
                    }
                    _ => {}
                }
            }
            assert_eq!(position, Some((cylinder, 0)), "{media_type:?} {cylinder}");
            let track_index = image.prepare_format_under_head(cylinder, 0, DRIVE.track_pitch);
            assert_eq!(track_index, formatted, "{media_type:?} {cylinder}");
            image.format_track(track_index, &[(10, 0, 1, 1)], 1, 0xE5, true);

            let mut medium = self::medium(Some(&image), &mut drives);
            medium.data_rate = DOUBLE_DENSITY;
            let fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
            let mut fdc = run_dma(fdc, TIMING, &mut medium, 0, None, |_| 0).fdc;
            assert_eq!(result_bytes(&mut fdc)[3..], [10, 0, 1, 1], "{media_type:?}");
        }
    }

    #[test]
    fn head_reads_after_it_settles() {
        let image = patterned_disk();
        let mut drives: [FloppyDrive; DRIVE_COUNT] =
            std::array::from_fn(|_| FloppyDrive::spinning(SETTLING_DRIVE));
        let fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
        let run = run_dma(
            fdc,
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            None,
            |_| 0,
        );
        let mut fdc = run.fdc;
        assert!(cell_time(FIRST_ID_MARK_CELL) < SETTLE_NANOSECONDS);
        assert_eq!(
            result_bytes(&mut fdc)[5],
            2,
            "the settle after the head load passes the ID of sector 1"
        );
    }

    /// Drive of [`SETTLING_DRIVE`] whose head stays on the disk for a while after a
    /// head load.
    const LIFTING_DRIVE: DriveModel = DriveModel {
        head_lift_nanoseconds: LIFT_NANOSECONDS,
        ..SETTLING_DRIVE
    };

    /// Head lift time of [`LIFTING_DRIVE`].
    const LIFT_NANOSECONDS: u64 = 24_000_000;

    /// Runs a READ ID on a unit select at `start` and returns the drive time of its
    /// interrupt.
    fn read_id_at(
        sequencer: &mut FdcSequencer,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
        unit: u8,
        start: u64,
    ) -> u64 {
        for byte in [0x4A, unit] {
            fdc.write_data(byte);
        }
        sequencer.start(start, HIGH_DENSITY);
        let interrupt = run_to_interrupt(sequencer, fdc, medium);
        result_bytes(fdc);
        interrupt
    }

    #[test]
    fn the_head_of_each_drive_lifts_after_its_own_head_load() {
        /// Event between two commands on drive 0.
        #[derive(Debug, Clone, Copy)]
        enum Event {
            UnloadTime,
            OtherDrive,
            Reset,
        }
        let image = patterned_disk();
        for event in [Event::UnloadTime, Event::OtherDrive, Event::Reset] {
            for (pause, settles) in [(LIFT_NANOSECONDS - 1, false), (LIFT_NANOSECONDS, true)] {
                let mut drives = std::array::from_fn(|_| FloppyDrive::spinning(LIFTING_DRIVE));
                let mut medium = medium(Some(&image), &mut drives);
                let mut fdc = specified_controller(SPECIFY_DMA);
                fdc.state.control = CTRL_FORCED_READY;
                fdc.state.hut = 1;
                let mut sequencer = FdcSequencer::new(TIMING);
                let end = read_id_at(&mut sequencer, &mut fdc, &mut medium, 0, 0);
                let unloaded = match event {
                    Event::UnloadTime => sequencer.state.head_unload_nanoseconds,
                    Event::OtherDrive => {
                        let start = end + 1_000_000;
                        read_id_at(&mut sequencer, &mut fdc, &mut medium, 1, start);
                        start + LATENCIES.execution_start_nanoseconds
                    }
                    Event::Reset => {
                        let reset = end + 1_000_000;
                        sequencer.assert_reset(reset, &mut fdc, medium.drives);
                        reset
                    }
                };
                let load = unloaded + pause;
                let settle = medium.drives[0].readable_at();
                let start = load - LATENCIES.execution_start_nanoseconds;
                read_id_at(&mut sequencer, &mut fdc, &mut medium, 0, start);
                assert_eq!(
                    medium.drives[0].readable_at(),
                    if settles {
                        load + SETTLE_NANOSECONDS
                    } else {
                        settle
                    },
                    "{event:?} {pause}"
                );
            }
        }
    }

    #[test]
    fn corrupt_states_fail_validation() {
        let fdc = Upd765aFdc::new();
        let valid = FdcSequencer::new(TIMING).capture_state();
        let format_overflow = FdcSequencerState {
            step: SequencerStep::FormatIdByte,
            bytes_per_second: 62_500,
            byte_count: 4 * 256,
            ..valid.clone()
        };
        let format_unaligned = FdcSequencerState {
            byte_count: 6,
            ..format_overflow.clone()
        };
        let no_rate_at_id = FdcSequencerState {
            step: SequencerStep::IdFound,
            search_data_rate: Some(HIGH_DENSITY),
            ..valid.clone()
        };
        let no_rate_at_sector_end = FdcSequencerState {
            step: SequencerStep::SectorEnd,
            ..valid.clone()
        };
        let awaiting_a_byte_without_rate = FdcSequencerState {
            step: SequencerStep::DataByte,
            wait: DriveWait {
                time_nanoseconds: 0,
                position: Some(0),
                held: true,
            },
            bytes_per_second: 0,
            ..valid.clone()
        };
        let far_step = FdcSequencerState {
            step: SequencerStep::Complete,
            wait: DriveWait::at_time(MAX_STATE_TIME_OR_POSITION + 1),
            ..valid.clone()
        };
        let far_position = FdcSequencerState {
            crc_end_position: u64::MAX - 1,
            ..valid.clone()
        };
        let far_index_start = FdcSequencerState {
            index_start_nanoseconds: Some(MAX_STATE_TIME_OR_POSITION + 1),
            ..valid.clone()
        };
        let search_at_rate_zero = FdcSequencerState {
            search_data_rate: Some(ControllerDataRate::Unmatched(0)),
            ..valid.clone()
        };
        let search_without_rate = FdcSequencerState {
            step: SequencerStep::SearchEnd,
            ..valid.clone()
        };
        let diagnostic_sector_end_in_a_far_slot = FdcSequencerState {
            step: SequencerStep::SectorEnd,
            bytes_per_second: 62_500,
            sector_slot: usize::MAX,
            ..valid.clone()
        };
        let slot_with = |slot: SeekSlotState| {
            let mut state = valid.clone();
            state.seek_slots[2] = slot;
            state
        };
        let idle_slot = SeekSlotState::idle();
        let far_seek = slot_with(SeekSlotState {
            step: SeekStep::Tick,
            due_nanoseconds: MAX_STATE_TIME_OR_POSITION + 1,
            step_period_nanoseconds: 1,
            ..idle_slot.clone()
        });
        let ticking_without_period = slot_with(SeekSlotState {
            step: SeekStep::Tick,
            ..idle_slot.clone()
        });
        let too_many_pulses = slot_with(SeekSlotState {
            pulses: UPD765A_RECALIBRATE_STEP_LIMIT + 1,
            ..idle_slot.clone()
        });
        let head_on_drive_4 = FdcSequencerState {
            head_loaded_drive: Some(4),
            ..valid.clone()
        };
        let far_reset_poll = FdcSequencerState {
            reset_poll_nanoseconds: u64::MAX,
            ..valid.clone()
        };
        for state in [
            far_seek,
            ticking_without_period,
            too_many_pulses,
            head_on_drive_4,
            far_reset_poll,
            format_overflow,
            format_unaligned,
            no_rate_at_id,
            no_rate_at_sector_end,
            awaiting_a_byte_without_rate,
            far_step,
            far_position,
            far_index_start,
            search_at_rate_zero,
            search_without_rate,
            diagnostic_sector_end_in_a_far_slot,
        ] {
            assert!(
                FdcSequencer::validate_state(&state, &fdc).is_err(),
                "{state:?}"
            );
        }
        assert!(FdcSequencer::validate_state(&valid, &fdc).is_ok());
    }

    /// Cells from an ID address mark to the end of the CRC of its ID field.
    const ID_MARK_TO_ID_END_CELLS: u64 = 10;

    /// Cells from an ID address mark to the first cell of its data field.
    const ID_MARK_TO_DATA_CELLS: u64 = 48;

    /// Returns the cell of the ID address mark of a slot of the patterned disk.
    fn id_mark_cell(slot: u64) -> u64 {
        FIRST_ID_MARK_CELL + slot * SECTOR_PITCH_CELLS
    }

    /// Returns the bytes of a slot of track 0 of the patterned disk.
    fn slot_bytes(slot: usize) -> Vec<u8> {
        (0..SECTOR_BYTES)
            .map(|offset| pattern_byte(slot * SECTOR_BYTES + offset))
            .collect()
    }

    /// Asserts that a drive time lies within 2 ns of the expected time.
    fn assert_time(actual: u64, expected: u64, what: &str) {
        assert!(
            actual.abs_diff(expected) <= 2,
            "{what} at {actual} ns, expected {expected} ns"
        );
    }

    /// Runs a data command on track 0 of an image from drive time 0. The
    /// terminal count follows the byte `terminal_count_after` names.
    fn run_command(
        image: &FloppyImage,
        command: &[u8],
        terminal_count_after: Option<usize>,
    ) -> DmaRun {
        run_command_at(image, command, terminal_count_after, 0)
    }

    /// Runs a data command on track 0 of an image from a drive time.
    fn run_command_at(
        image: &FloppyImage,
        command: &[u8],
        terminal_count_after: Option<usize>,
        start: u64,
    ) -> DmaRun {
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, command);
        run_dma(
            fdc,
            TIMING,
            &mut medium(Some(image), &mut drives),
            start,
            terminal_count_after,
            |_| 0x5A,
        )
    }

    /// Returns the patterned disk with the deleted flag and the status byte
    /// of one slot of track 0 replaced.
    pub(super) fn disk_with_sector(slot: usize, deleted: u8, status: u8) -> FloppyImage {
        let mut image = patterned_disk();
        let sector = image.sector_at_index_mut(0, slot).unwrap();
        sector.deleted = deleted;
        sector.status = status;
        image
    }

    /// Returns a 2HD disk with the given sectors on track 0, recorded in MFM.
    pub(super) fn track_disk(sectors: &[(u8, u8, Vec<u8>)]) -> FloppyImage {
        let count = sectors.len() as u16;
        let track = sectors
            .iter()
            .map(|(record, size_code, data)| D88Sector {
                cylinder: 0,
                head: 0,
                record: *record,
                size_code: *size_code,
                sector_count: count,
                mfm_flag: 0x00,
                deleted: 0x00,
                status: D88_STATUS_NORMAL,
                reserved: [0; 5],
                data: data.clone(),
                source_offset: None,
            })
            .collect();
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2HD,
            vec![Some(track)],
        ))
    }

    #[test]
    fn read_data_of_a_weak_sector_returns_its_recorded_copies_in_turn() {
        let copies: Vec<Vec<u8>> = (0..3u8)
            .map(|copy| vec![0xA0 + copy; NFD_R1_SECTOR_BYTES])
            .collect();
        let image = FloppyImage::from_nfd_bytes(&build_nfd_r1(&copies, 0)).unwrap();
        let mut drives = drives();
        let mut medium = medium(Some(&image), &mut drives);
        let first_bytes: Vec<u8> = (0..4)
            .map(|_| {
                let fdc =
                    controller_with_command(SPECIFY_DMA, &[0x46, 0x00, 0, 0, 1, 1, 1, 0x1B, 0xFF]);
                let run = run_dma(fdc, TIMING, &mut medium, 0, None, |_| 0x5A);
                assert_eq!(run.bytes_read.len(), NFD_R1_SECTOR_BYTES);
                run.bytes_read[0]
            })
            .collect();
        assert_eq!(first_bytes, [0xA0, 0xA1, 0xA2, 0xA0]);
    }

    #[test]
    fn special_reads_of_unlisted_ids_return_their_recorded_data_and_result() {
        const READ_DATA: u8 = 0x46;
        const READ_DIAGNOSTIC: u8 = 0x42;
        let image = FloppyImage::from_nfd_bytes(&build_nfd_r1_special_reads(&[
            (0x06, [0, 0, 0xF5, 3], 0xB0, vec![0xC5; 256]),
            (0x02, [0, 0, 0xF6, 3], 0x00, vec![0xC6; 256]),
            (0x02, [0, 0, 0xF7, 3], 0x00, vec![0xC7; 256]),
            (0x06, [0, 0, 0xF8, 3], 0xC0, vec![0xC8; 256]),
            (0x06, [0, 0, 0xF9, 3], 0x00, vec![0xC9; 2 * 1024]),
        ]))
        .unwrap();
        // Opcode, R, data byte, ST0 to ST2 of the result.
        let cases = [
            (
                READ_DATA,
                0xF5,
                Some(0xC5),
                [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR],
            ),
            (READ_DIAGNOSTIC, 0xF6, Some(0xC6), [0x00, 0x00, 0x00]),
            (READ_DATA, 0xF6, None, [0x40, ST1_NO_DATA, 0x00]),
            (READ_DATA, 0xF8, None, [0x40, ST1_NO_DATA, 0x00]),
            (READ_DATA, 0xF9, None, [0x40, ST1_NO_DATA, 0x00]),
        ];
        for (opcode, record, byte, status) in cases {
            let command = [opcode, 0x00, 0, 0, record, 3, 8, 0x35, 0xFF];
            let run = run_command(&image, &command, Some(256));
            let case = format!("opcode {opcode:#04X} record {record:#04X}");
            let expected = byte.map_or(Vec::new(), |byte| vec![byte; 256]);
            assert_eq!(run.bytes_read, expected, "{case}");
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], status, "{case}");
        }

        // The second sector of READ DIAGNOSTIC is the listed one, also when a
        // special read matches the incremented R.
        let command = [READ_DIAGNOSTIC, 0x00, 0, 0, 0xF6, 3, 2, 0x35, 0xFF];
        let run = run_command(&image, &command, None);
        assert_eq!(run.bytes_read.len(), 2 * 1024);
        assert_eq!(run.bytes_read[0], 0xC6);
        assert_eq!(run.bytes_read[1024], 0xA5);
    }

    #[test]
    fn a_special_read_depends_only_on_the_ids_of_its_track() {
        let special_reads = [(0x06, [0, 0, 0xF5, 3], 0x00, vec![0xC5; 256])];
        let bytes = build_nfd_r1_special_reads(&special_reads);
        let mut image = FloppyImage::from_nfd_bytes(&bytes).unwrap();
        image.format_track(2, &[(0, 0, 0xF5, 3)], 3, 0xEE, true);
        let command = [0x46, 0x00, 0, 0, 0xF5, 3, 0xF5, 0x35, 0xFF];
        let run = run_command(&image, &command, Some(256));
        assert_eq!(run.bytes_read, [0xC5; 256]);
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc)[..3], [0x00, 0x00, 0x00]);
    }

    #[test]
    fn data_mark_type_and_sk_follow_the_datasheet() {
        const READ_DATA: u8 = 0x46;
        const READ_DELETED_DATA: u8 = 0x4C;
        const SKIP: u8 = 0x20;
        let deleted = D88_DELETED_MARK;
        // Opcode, deleted flag of slot 0, slot read, ST2, R of the result.
        let cases = [
            (READ_DATA, 0x00, 0, 0x00, 2),
            (READ_DATA, deleted, 0, ST2_CONTROL_MARK, 1),
            (READ_DATA | SKIP, 0x00, 0, 0x00, 2),
            (READ_DATA | SKIP, deleted, 1, ST2_CONTROL_MARK, 3),
            (READ_DELETED_DATA, deleted, 0, 0x00, 2),
            (READ_DELETED_DATA, 0x00, 0, ST2_CONTROL_MARK, 1),
            (READ_DELETED_DATA | SKIP, deleted, 0, 0x00, 2),
            (READ_DELETED_DATA | SKIP, 0x00, 1, ST2_CONTROL_MARK, 3),
        ];
        for (opcode, slot_0_deleted, slot_read, st2, record) in cases {
            let mut image = disk_with_sector(0, slot_0_deleted, 0x00);
            let expected_mark = if opcode & !SKIP == READ_DELETED_DATA {
                deleted
            } else {
                0x00
            };
            image.sector_at_index_mut(0, 1).unwrap().deleted = expected_mark;
            let run = run_command(
                &image,
                &[opcode, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
                Some(SECTOR_BYTES),
            );
            let case = format!("opcode {opcode:#04X} deleted {slot_0_deleted:#04X}");
            assert_eq!(run.bytes_read, slot_bytes(slot_read), "{case}");
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0x00, 0x00, st2, 0, 0, record, 3],
                "{case}"
            );
            let crc_end = id_mark_cell(slot_read as u64) + ID_MARK_TO_CRC_END_CELLS;
            assert_time(
                run.interrupt,
                cell_time(crc_end) + LATENCIES.read_completion_nanoseconds,
                &case,
            );
        }
    }

    #[test]
    fn control_mark_without_sk_ends_after_the_sector_before_eot() {
        let image = disk_with_sector(0, D88_DELETED_MARK, D88_STATUS_DELETED);
        let run = run_command(&image, &[0x46, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF], None);
        assert_eq!(run.bytes_read, slot_bytes(0));
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x00, 0x00, ST2_CONTROL_MARK, 0, 0, 1, 3]
        );
    }

    #[test]
    fn sk_skips_the_sector_at_eot_after_its_data_mark() {
        let image = disk_with_sector(0, D88_DELETED_MARK, D88_STATUS_DELETED);
        let run = run_command(&image, &[0x66, 0x00, 0, 0, 1, 3, 1, 0x35, 0xFF], None);
        assert!(run.bytes_read.is_empty());
        assert_time(
            run.interrupt,
            cell_time(id_mark_cell(0) + ID_MARK_TO_DATA_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "skip at EOT",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER, ST2_CONTROL_MARK, 0, 0, 1, 3]
        );
    }

    #[test]
    fn d88_status_codes_give_the_status_of_a_upd765a() {
        let completion = LATENCIES.read_completion_nanoseconds;
        // Status byte, bytes read, ST0, ST1, ST2, completion time.
        let cases = [
            (D88_STATUS_NORMAL, SECTOR_BYTES, 0x00, 0x00, 0x00, None),
            (D88_STATUS_DELETED, SECTOR_BYTES, 0x00, 0x00, 0x00, None),
            (
                D88_STATUS_ID_CRC_ERROR,
                0,
                0x40,
                ST1_DATA_ERROR,
                0x00,
                Some(cell_time(id_mark_cell(0) + ID_MARK_TO_ID_END_CELLS)),
            ),
            (
                D88_STATUS_DATA_CRC_ERROR,
                SECTOR_BYTES,
                0x40,
                ST1_DATA_ERROR,
                ST2_DATA_ERROR,
                Some(cell_time(id_mark_cell(0) + ID_MARK_TO_CRC_END_CELLS)),
            ),
            (
                D88_STATUS_NO_ID_ADDRESS_MARK,
                0,
                0x40,
                ST1_MISSING_ADDRESS_MARK,
                0x00,
                Some(2 * DRIVE.high_density_revolution_nanoseconds),
            ),
            (
                D88_STATUS_NO_DATA_ADDRESS_MARK,
                0,
                0x40,
                ST1_MISSING_ADDRESS_MARK,
                ST2_MISSING_DATA_ADDRESS_MARK,
                Some(cell_time(
                    id_mark_cell(0)
                        + ID_MARK_TO_ID_END_CELLS
                        + u64::from(MFM_DATA_MARK_SEARCH_BYTES),
                )),
            ),
        ];
        for (status, bytes, st0, st1, st2, end) in cases {
            let image = disk_with_sector(0, 0x00, status);
            let run = run_command(
                &image,
                &[0x46, 0x00, 0, 0, 1, 3, 1, 0x35, 0xFF],
                Some(SECTOR_BYTES),
            );
            let case = format!("status {status:#04X}");
            assert_eq!(run.bytes_read.len(), bytes, "{case}");
            if bytes > 0 {
                assert_eq!(run.bytes_read, slot_bytes(0), "{case}");
            }
            let mut fdc = run.fdc;
            let cylinder = u8::from(st0 == 0x00);
            assert_eq!(
                result_bytes(&mut fdc),
                [st0, st1, st2, cylinder, 0, 1, 3],
                "{case}"
            );
            if let Some(end) = end {
                assert_time(run.interrupt, end + completion, &case);
            }
        }
    }

    #[test]
    fn data_crc_error_is_checked_after_a_terminal_count() {
        let image = disk_with_sector(0, 0x00, D88_STATUS_DATA_CRC_ERROR);
        let run = run_command(&image, &[0x46, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF], Some(100));
        assert_eq!(run.bytes_read.len(), 100);
        assert_time(
            run.interrupt,
            cell_time(id_mark_cell(0) + ID_MARK_TO_CRC_END_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "data CRC error",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_DATA_ERROR, ST2_DATA_ERROR, 0, 0, 1, 3]
        );
    }

    /// The rows name the deleted flag and the D88 status of sector 2, the
    /// command, R, STP, the number of host bytes that fit no sector, the
    /// terminal count, the number of transferred bytes and the result. All
    /// further host bytes fit every sector. EOT is 8.
    #[test]
    fn scan_result_names_the_verdict_and_the_position() {
        const NORMAL: (u8, u8) = (0x00, D88_STATUS_NORMAL);
        const DELETED: (u8, u8) = (D88_DELETED_MARK, D88_STATUS_DELETED);
        const DATA_CRC: (u8, u8) = (0x00, D88_STATUS_DATA_CRC_ERROR);
        const ONE: usize = SECTOR_BYTES;
        const ALL: usize = usize::MAX;

        for (mark, command, record, step, misses, terminal_count, bytes, expected) in [
            (
                NORMAL,
                0x51,
                1,
                1,
                ONE,
                None,
                2 * ONE,
                [0, 0, 0x08, 0, 0, 2, 3],
            ),
            (NORMAL, 0x51, 8, 1, ALL, None, ONE, [0, 0, 0x04, 1, 0, 1, 3]),
            (
                NORMAL,
                0x51,
                1,
                1,
                ALL,
                Some(ONE),
                ONE,
                [0, 0, 0x04, 0, 0, 2, 3],
            ),
            (
                NORMAL,
                0x51,
                1,
                1,
                0,
                Some(ONE),
                ONE,
                [0, 0, 0x08, 0, 0, 1, 3],
            ),
            (
                NORMAL,
                0x51,
                1,
                1,
                0,
                Some(100),
                100,
                [0, 0, 0x04, 0, 0, 1, 3],
            ),
            (
                NORMAL,
                0x51,
                7,
                2,
                ALL,
                None,
                ONE,
                [0x40, 0x04, 0, 0, 0, 9, 3],
            ),
            (
                NORMAL,
                0xD1,
                8,
                2,
                ONE,
                None,
                2 * ONE,
                [0x04, 0, 0x08, 0, 1, 1, 3],
            ),
            (
                DELETED,
                0x51,
                1,
                1,
                ALL,
                None,
                2 * ONE,
                [0, 0, 0x44, 0, 0, 2, 3],
            ),
            (DELETED, 0x51, 2, 1, 0, None, ONE, [0, 0, 0x48, 0, 0, 2, 3]),
            (
                DELETED,
                0x71,
                1,
                1,
                ONE,
                None,
                2 * ONE,
                [0, 0, 0x48, 0, 0, 3, 3],
            ),
            (
                DATA_CRC,
                0x51,
                2,
                1,
                0,
                None,
                ONE,
                [0x40, 0x20, 0x20, 0, 0, 2, 3],
            ),
        ] {
            let image = disk_with_sector(1, mark.0, mark.1);
            let mut drives = drives();
            let command = [command, 0x00, 0, 0, record, 3, 8, 0x35, step];
            let run = run_dma(
                controller_with_command(SPECIFY_DMA, &command),
                TIMING,
                &mut medium(Some(&image), &mut drives),
                0,
                terminal_count,
                |index| if index < misses { 0x5A } else { 0xFF },
            );
            let case = format!("{mark:X?} {command:X?} {misses}");
            assert_eq!(run.byte_times.len(), bytes, "{case}");
            assert!(run.stored.is_empty(), "{case}");
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc), expected, "{case}");
        }
    }

    #[test]
    fn scan_of_a_sector_without_recorded_data_never_hits() {
        let image = track_disk(&[(1, 3, Vec::new())]);
        let mut drives = drives();
        let run = run_dma(
            controller_with_command(SPECIFY_DMA, &[0x51, 0x00, 0, 0, 1, 3, 1, 0x35, 1]),
            TIMING,
            &mut medium(Some(&image), &mut drives),
            0,
            None,
            |_| 0xFF,
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0, 0, 0x04, 1, 0, 1, 3]);
    }

    /// Runs a non-DMA SCAN of sector 1 that hits. The host writes each requested
    /// byte or leaves one of them out.
    #[test]
    fn non_dma_scan_completes_like_a_read_or_overruns() {
        for skipped_byte in [None, Some(100)] {
            let image = patterned_disk();
            let mut drives = drives();
            let mut medium = medium(Some(&image), &mut drives);
            let mut fdc =
                controller_with_command(SPECIFY_NON_DMA, &[0x51, 0x00, 0, 0, 1, 3, 8, 0x35, 1]);
            let mut sequencer = FdcSequencer::new(TIMING);
            sequencer.start(0, HIGH_DENSITY);

            let mut request_times = Vec::new();
            let mut interrupt = None;
            while let Some(now) = sequencer.next_due() {
                match sequencer.advance(now, &mut fdc, &mut medium) {
                    SequencerAction::TransferByte => {
                        assert_eq!(fdc.read_status() & (MSR_RQM | MSR_DIO), MSR_RQM);
                        if skipped_byte != Some(request_times.len()) {
                            fdc.write_data(pattern_byte(request_times.len()));
                        }
                        request_times.push(now);
                    }
                    SequencerAction::Interrupt => interrupt = Some(now),
                    _ => {}
                }
            }
            let interrupt = interrupt.expect("an interrupt");
            let lead = u64::from(LATENCIES.write_request_lead_bytes);
            let first_request = id_mark_cell(0) + ID_MARK_TO_DATA_CELLS - lead;
            assert_time(request_times[0], cell_time(first_request), "first request");
            let completion = LATENCIES.read_completion_nanoseconds;
            if let Some(skipped_byte) = skipped_byte {
                assert_eq!(request_times.len(), skipped_byte + 1);
                let overrun = first_request + skipped_byte as u64 + 1;
                assert_time(interrupt, cell_time(overrun) + completion, "overrun");
                assert_eq!(
                    result_bytes(&mut fdc),
                    [0x40, ST1_OVERRUN, 0x00, 0, 0, 1, 3]
                );
            } else {
                assert_eq!(request_times.len(), SECTOR_BYTES);
                let crc_end = id_mark_cell(0) + ID_MARK_TO_CRC_END_CELLS;
                assert_time(interrupt, cell_time(crc_end) + completion, "hit");
                assert_eq!(result_bytes(&mut fdc), [0, 0, 0x08, 0, 0, 1, 3]);
            }
        }
    }

    /// The track has the deleted records 250, 252 and 254. A step of 2 after
    /// record 254 reaches the missing record 0.
    #[test]
    fn scan_of_only_skipped_sectors_ends_with_an_error() {
        let sectors = [250, 252, 254].map(|record| (record, 3, vec![0; SECTOR_BYTES]));
        let mut image = track_disk(&sectors);
        for slot in 0..sectors.len() {
            image.sector_at_index_mut(0, slot).unwrap().deleted = D88_DELETED_MARK;
        }
        let run = run_command(&image, &[0x71, 0x00, 0, 0, 250, 3, 5, 0x35, 2], None);
        assert!(run.byte_times.is_empty());
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_NO_DATA, ST2_CONTROL_MARK, 0, 0, 0, 3]
        );
    }

    #[test]
    fn unreadable_id_hides_only_its_own_sector() {
        let image = disk_with_sector(0, 0x00, D88_STATUS_NO_ID_ADDRESS_MARK);
        let run = run_command(
            &image,
            &[0x46, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read, slot_bytes(1));

        let run = run_command(&image, &[0x4A, 0x00], None);
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 0, 0, 2, 3]);
        assert_time(
            run.interrupt,
            cell_time(id_mark_cell(1) + ID_MARK_TO_ID_END_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "READ ID",
        );
    }

    #[test]
    fn read_id_of_an_id_with_a_crc_error_ends_with_data_error() {
        let image = disk_with_sector(0, 0x00, D88_STATUS_ID_CRC_ERROR);
        let run = run_command(&image, &[0x4A, 0x00], None);
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_DATA_ERROR, 0x00, 0, 0, 1, 3]
        );
    }

    #[test]
    fn write_deleted_data_stores_a_deleted_mark() {
        let image = patterned_disk();
        for (opcode, deleted_mark) in [(0x45, false), (0x49, true)] {
            let run = run_command(
                &image,
                &[opcode, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
                Some(SECTOR_BYTES),
            );
            assert_eq!(run.stored.len(), 1);
            let stored = &run.stored[0];
            assert_eq!((stored.track_index, stored.slot), (0, 1));
            assert_eq!(stored.deleted_mark, deleted_mark);
            assert!(stored.data.iter().all(|&byte| byte == 0x5A));
        }

        let mut image = disk_with_sector(1, 0x00, D88_STATUS_DATA_CRC_ERROR);
        let stored = run_command(
            &image,
            &[0x49, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        )
        .stored
        .remove(0);
        let sector = image.sector_at_index_mut(0, stored.slot).unwrap();
        sector.record_data_field(if stored.deleted_mark {
            D88_DELETED_MARK
        } else {
            0x00
        });
        let run = run_command(
            &image,
            &[0x4C, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 1, 0, 1, 3]);
    }

    /// Sector 2 is not on the track. WRITE DATA of the sectors 1 to 3 stores
    /// sector 1 and ends at the second index pulse of the search for sector 2.
    #[test]
    fn write_ends_at_a_later_missing_sector() {
        const OTHER_RECORD: u8 = 9;
        let mut image = patterned_disk();
        image.sector_at_index_mut(0, 1).unwrap().record = OTHER_RECORD;
        for opcode in [0x45, 0x49] {
            let run = run_command(&image, &[opcode, 0x00, 0, 0, 1, 3, 3, 0x35, 0xFF], None);
            assert_eq!(run.byte_times.len(), SECTOR_BYTES);
            assert_eq!(run.stored.len(), 1);
            let stored = &run.stored[0];
            assert_eq!((stored.track_index, stored.slot), (0, 0));
            assert_eq!(stored.data, [0x5A; SECTOR_BYTES]);
            assert_time(
                run.interrupt,
                2 * DRIVE.high_density_revolution_nanoseconds
                    + LATENCIES.write_completion_nanoseconds,
                "No Data",
            );
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0x40, ST1_NO_DATA, 0x00, 0, 0, 2, 3]
            );
        }
    }

    #[test]
    fn write_to_an_id_with_a_crc_error_ends_with_data_error() {
        let image = disk_with_sector(1, 0x00, D88_STATUS_ID_CRC_ERROR);
        let run = run_command(&image, &[0x45, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF], None);
        assert!(run.stored.is_empty());
        assert!(run.byte_times.is_empty());
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_DATA_ERROR, 0x00, 0, 0, 2, 3]
        );
    }

    #[test]
    fn of_two_equal_ids_the_nearer_one_answers() {
        let mut image = patterned_disk();
        image.sector_at_index_mut(0, 4).unwrap().record = 2;
        let after_slot_1 = cell_time(id_mark_cell(2));
        let run = run_command_at(
            &image,
            &[0x46, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
            after_slot_1,
        );
        assert_eq!(run.bytes_read, slot_bytes(4));

        let run = run_command_at(
            &image,
            &[0x45, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
            after_slot_1,
        );
        assert_eq!(run.stored[0].slot, 4);

        let run = run_command(
            &image,
            &[0x46, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read, slot_bytes(1));
    }

    #[test]
    fn size_code_other_than_the_id_finds_no_sector() {
        let image = patterned_disk();
        let run = run_command(&image, &[0x46, 0x00, 0, 0, 1, 2, 8, 0x35, 0xFF], None);
        assert!(run.bytes_read.is_empty());
        assert_time(
            run.interrupt,
            2 * DRIVE.high_density_revolution_nanoseconds + LATENCIES.read_completion_nanoseconds,
            "No Data",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_NO_DATA, 0x00, 0, 0, 1, 2]
        );
    }

    #[test]
    fn sector_longer_than_the_track_reads_at_the_data_rate() {
        const FIELD_BYTES: usize = 16_384;
        let data: Vec<u8> = (0..FIELD_BYTES).map(pattern_byte).collect();
        let image = track_disk(&[(1, 7, data.clone())]);
        let run = run_command(
            &image,
            &[0x46, 0x00, 0, 0, 1, 7, 1, 0x35, 0xFF],
            Some(FIELD_BYTES),
        );
        assert_eq!(run.bytes_read, data);
        let first = run.byte_times[0];
        let last = run.byte_times[FIELD_BYTES - 1];
        assert_time(
            last - first,
            (FIELD_BYTES as u64 - 1) * CELL_NANOSECONDS,
            "last byte",
        );
        assert!(last - first > DRIVE.high_density_revolution_nanoseconds);
        assert_time(
            run.interrupt,
            last + u64::from(CRC_BYTES) * CELL_NANOSECONDS + LATENCIES.read_completion_nanoseconds,
            "interrupt",
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 1, 0, 1, 7]);
    }

    #[test]
    fn bytes_past_the_recorded_data_read_as_its_crc_and_gap_bytes() {
        let image = track_disk(&[(1, 4, vec![0x11; SECTOR_BYTES])]);
        let run = run_command(
            &image,
            &[0x46, 0x00, 0, 0, 1, 4, 1, 0x35, 0xFF],
            Some(2 * SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read.len(), 2 * SECTOR_BYTES);
        assert!(
            run.bytes_read[..SECTOR_BYTES]
                .iter()
                .all(|&byte| byte == 0x11)
        );
        let crc = data_field_crc(TrackEncoding::Mfm, false, &[0x11; SECTOR_BYTES]);
        assert_eq!(run.bytes_read[SECTOR_BYTES..SECTOR_BYTES + 2], crc);
        assert!(
            run.bytes_read[SECTOR_BYTES + 2..]
                .iter()
                .all(|&byte| byte == MFM_GAP_BYTE)
        );
    }

    #[test]
    fn data_field_crc_checks_to_zero_over_the_field() {
        let data: Vec<u8> = (0..SECTOR_BYTES).map(pattern_byte).collect();
        for encoding in [TrackEncoding::Mfm, TrackEncoding::Fm] {
            for deleted_mark in [false, true] {
                let crc = data_field_crc(encoding, deleted_mark, &data);
                let field = [data.as_slice(), &crc].concat();
                assert_eq!(data_field_crc(encoding, deleted_mark, &field), [0, 0]);
            }
        }
        assert_ne!(
            data_field_crc(TrackEncoding::Mfm, false, &data),
            data_field_crc(TrackEncoding::Mfm, true, &data)
        );
        assert_ne!(
            data_field_crc(TrackEncoding::Mfm, false, &data),
            data_field_crc(TrackEncoding::Fm, false, &data)
        );
    }

    #[test]
    fn size_code_0_transfers_dtl_bytes_of_the_128_byte_field() {
        const DATA_START_CELL: u64 = FIRST_ID_MARK_CELL + ID_MARK_TO_DATA_CELLS;
        let image = track_disk(&[(1, 0, vec![0x22; 128])]);
        let run = run_command(&image, &[0x46, 0x00, 0, 0, 1, 0, 1, 0x35, 0x40], None);
        assert_eq!(run.bytes_read, vec![0x22; 0x40]);
        assert_time(
            run.interrupt,
            cell_time(DATA_START_CELL + 128 + u64::from(CRC_BYTES))
                + LATENCIES.read_completion_nanoseconds,
            "interrupt",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER, 0x00, 0, 0, 1, 0]
        );
    }

    #[test]
    fn read_diagnostic_reads_the_track_from_the_index() {
        let image = patterned_disk();
        let revolution = DRIVE.high_density_revolution_nanoseconds;
        let run = run_command_at(
            &image,
            &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            None,
            cell_time(id_mark_cell(2)),
        );
        let track: Vec<u8> = (0..TRACK_BYTES).map(pattern_byte).collect();
        assert_eq!(run.bytes_read, track);
        assert_time(
            run.byte_times[0],
            revolution + cell_time(id_mark_cell(0) + ID_MARK_TO_DATA_CELLS + 1),
            "first byte",
        );
        assert_time(
            run.interrupt,
            revolution
                + cell_time(id_mark_cell(7) + ID_MARK_TO_CRC_END_CELLS)
                + LATENCIES.read_completion_nanoseconds,
            "interrupt",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER, 0x00, 0, 0, 8, 3]
        );
    }

    #[test]
    fn read_diagnostic_marks_defects_and_goes_on() {
        let mut image = patterned_disk();
        image.sector_at_index_mut(0, 2).unwrap().record = 9;
        image.sector_at_index_mut(0, 4).unwrap().status = D88_STATUS_DATA_CRC_ERROR;
        image.sector_at_index_mut(0, 5).unwrap().deleted = D88_DELETED_MARK;
        image.sector_at_index_mut(0, 6).unwrap().status = D88_STATUS_ID_CRC_ERROR;
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF], None);
        assert_eq!(run.bytes_read.len(), TRACK_BYTES);
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [
                0x40,
                ST1_END_OF_CYLINDER | ST1_NO_DATA | ST1_DATA_ERROR,
                ST2_DATA_ERROR | ST2_CONTROL_MARK,
                0,
                0,
                8,
                3
            ]
        );
    }

    #[test]
    fn read_diagnostic_transfers_the_field_of_the_command_size_code() {
        let image = patterned_disk();
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 2, 3, 0x35, 0xFF], None);
        let expected: Vec<u8> = (0..3)
            .flat_map(|slot| slot_bytes(slot)[..SECTOR_BYTES / 2].to_vec())
            .collect();
        assert_eq!(run.bytes_read, expected);
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER | ST1_NO_DATA, 0x00, 0, 0, 3, 2]
        );
    }

    /// A sector with an empty data field counts as a sector. READ DIAGNOSTIC takes
    /// the CRC and the gap in place of its data. The next ID passes the head during
    /// this field, and the read goes on with the ID after it. The rows name the
    /// values of the sectors, EOT, the slots in reading order and ST1.
    #[test]
    fn read_diagnostic_passes_sectors_with_an_empty_data_field() {
        const CRC_BYTES: usize = 2;
        const FIELD_BYTES: usize = 256;
        const COMPLETE: u8 = ST1_END_OF_CYLINDER;
        const PASSED_ID: u8 = ST1_END_OF_CYLINDER | ST1_NO_DATA;
        for (values, end_of_track, slots, expected_st1) in [
            ([Some(0x11), None, Some(0x33)], 2, vec![0, 1], COMPLETE),
            ([Some(0x11), Some(0x22), None], 3, vec![0, 1, 2], COMPLETE),
            ([Some(0x11), None, Some(0x33)], 3, vec![0, 1, 0], PASSED_ID),
            ([None, Some(0x22), Some(0x33)], 3, vec![0, 2, 0], PASSED_ID),
        ] {
            let sectors: Vec<(u8, u8, Vec<u8>)> = (1..)
                .zip(values)
                .map(|(record, value)| {
                    let data = value.map_or_else(Vec::new, |value| vec![value; FIELD_BYTES]);
                    (record, 1, data)
                })
                .collect();
            let image = track_disk(&sectors);
            let command = [0x42, 0x00, 0, 0, 1, 1, end_of_track, 0x1B, 0xFF];
            let run = run_command(&image, &command, None);
            let fields: Vec<&[u8]> = run.bytes_read.chunks(FIELD_BYTES).collect();
            assert_eq!(fields.len(), slots.len());
            for (field, slot) in fields.into_iter().zip(slots) {
                match values[slot] {
                    Some(value) => assert_eq!(field, [value; FIELD_BYTES]),
                    None => assert!(field[CRC_BYTES..].iter().all(|&byte| byte == MFM_GAP_BYTE)),
                }
            }
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0x40, expected_st1, 0x00, 0, 0, end_of_track, 1]
            );
        }
    }

    #[test]
    fn read_diagnostic_ends_at_a_terminal_count() {
        let image = patterned_disk();
        let run = run_command(
            &image,
            &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            Some(2 * SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read, [slot_bytes(0), slot_bytes(1)].concat());
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 0, 0, 3, 3]);
    }

    #[test]
    fn read_diagnostic_past_the_last_sector_goes_on_from_the_index() {
        let image = patterned_disk();
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 3, 10, 0x35, 0xFF], None);
        let track: Vec<u8> = (0..TRACK_BYTES).map(pattern_byte).collect();
        assert_eq!(
            run.bytes_read,
            [track, slot_bytes(0), slot_bytes(1)].concat()
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc)[..3],
            [0x40, ST1_END_OF_CYLINDER | ST1_NO_DATA, 0x00]
        );
    }

    #[test]
    fn read_diagnostic_of_a_rotated_track_reads_each_sector_once_from_the_index() {
        let sectors = [4, 5, 1, 2, 3].map(|record| (true, record, 1, record));
        let image = build_mode_track(&sectors);
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 1, 5, 0x1B, 0xFF], None);
        let expected: Vec<u8> = (1..=5).flat_map(|record| [record; 256]).collect();
        assert_eq!(run.bytes_read, expected);
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_END_OF_CYLINDER, 0x00, 0, 0, 5, 1]
        );
    }

    #[test]
    fn read_diagnostic_without_a_readable_id_ends_at_the_second_index() {
        let mut image = patterned_disk();
        for slot in 0..8 {
            image.sector_at_index_mut(0, slot).unwrap().status = D88_STATUS_NO_ID_ADDRESS_MARK;
        }
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF], None);
        assert!(run.bytes_read.is_empty());
        assert_time(
            run.interrupt,
            2 * DRIVE.high_density_revolution_nanoseconds + LATENCIES.read_completion_nanoseconds,
            "Missing Address Mark",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc)[..3],
            [0x40, ST1_MISSING_ADDRESS_MARK, 0x00]
        );
    }

    #[test]
    fn read_diagnostic_without_a_data_mark_ends_after_the_search_window() {
        let image = disk_with_sector(3, 0x00, D88_STATUS_NO_DATA_ADDRESS_MARK);
        let run = run_command(&image, &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF], None);
        assert_eq!(run.bytes_read.len(), 3 * SECTOR_BYTES);
        assert_time(
            run.interrupt,
            DRIVE.high_density_revolution_nanoseconds
                + cell_time(
                    id_mark_cell(3)
                        + ID_MARK_TO_ID_END_CELLS
                        + u64::from(MFM_DATA_MARK_SEARCH_BYTES),
                )
                + LATENCIES.read_completion_nanoseconds,
            "Missing Data Address Mark",
        );
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [
                0x40,
                ST1_MISSING_ADDRESS_MARK,
                ST2_MISSING_DATA_ADDRESS_MARK,
                0,
                0,
                4,
                3
            ]
        );
    }

    #[test]
    fn read_id_of_a_mixed_track_returns_only_the_ids_of_its_mode() {
        let image = build_mixed_track();
        for (opcode, size_code, records) in [
            (0x0A, 0, vec![0x21, 0x22, 0x23, 0x21, 0x22, 0x23, 0x21]),
            (0x4A, 3, vec![2, 3, 4, 5, 6, 7, 8, 2, 3]),
        ] {
            let mut drives = drives();
            let mut medium = medium(Some(&image), &mut drives);
            let mut fdc = specified_controller(SPECIFY_DMA);
            let mut start = 0;
            for &record in &records {
                fdc.write_data(opcode);
                fdc.write_data(0x00);
                let run = run_dma(fdc, TIMING, &mut medium, start, None, |_| 0);
                start = run.interrupt;
                fdc = run.fdc;
                assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, record, size_code]);
            }
            assert!(start > DRIVE.high_density_revolution_nanoseconds);
            assert!(start < 3 * DRIVE.high_density_revolution_nanoseconds);
        }
    }

    #[test]
    fn read_data_of_a_mixed_track_transfers_the_sector_at_the_rate_of_its_mode() {
        let image = build_mixed_track();
        for (opcode, record, size_code, first_byte_cell, cells_per_byte) in [
            (0x46, 5, 3, 1286 + 3 * SECTOR_PITCH_CELLS + 48 + 1, 1),
            (0x06, 0x22, 0, 534 + 50 + 2, 2),
        ] {
            let length = SECTOR_LENGTH_UNIT << size_code;
            let run = run_command(
                &image,
                &[
                    opcode,
                    0x00,
                    0,
                    0,
                    record,
                    size_code,
                    record + 1,
                    0x1B,
                    0x80,
                ],
                Some(length),
            );
            assert_eq!(run.bytes_read, vec![record; length]);
            assert_time(run.byte_times[0], cell_time(first_byte_cell), "first byte");
            assert_time(
                run.byte_times[1],
                cell_time(first_byte_cell + cells_per_byte),
                "second byte",
            );
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0, 0, 0, 0, 0, record + 1, size_code]
            );
        }
    }

    #[test]
    fn missing_sector_status_follows_the_ids_of_the_mode() {
        let mixed = build_mixed_track();
        let mfm_only = build_mode_track(&[(true, 5, 3, 5)]);
        for (image, opcode, record, size_code, expected_st1) in [
            (&mixed, 0x46, 0x22, 0, ST1_NO_DATA),
            (&mixed, 0x06, 5, 3, ST1_NO_DATA),
            (&mfm_only, 0x06, 5, 3, ST1_MISSING_ADDRESS_MARK),
        ] {
            let command = [opcode, 0, 0, 0, record, size_code, record, 0x1B, 0x80];
            let run = run_command(image, &command, None);
            assert!(run.bytes_read.is_empty());
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], [0x40, expected_st1, 0x00]);
        }
    }

    #[test]
    fn equal_ids_in_both_modes_answer_the_command_of_their_mode() {
        let image = build_mode_track(&[(false, 1, 1, 0xF1), (true, 1, 1, 0x31), (true, 2, 1, 0)]);
        for (mode, slot, fill) in [(0x00, 0, 0xF1), (0x40, 1, 0x31)] {
            let read = [mode | 0x06, 0, 0, 0, 1, 1, 2, 0x1B, 0xFF];
            let run = run_command(&image, &read, Some(256));
            assert_eq!(run.bytes_read, [fill; 256]);

            let write = [mode | 0x05, 0, 0, 0, 1, 1, 2, 0x1B, 0xFF];
            let run = run_command(&image, &write, Some(256));
            assert_eq!(run.stored.len(), 1);
            assert_eq!(run.stored[0].slot, slot);

            let scan = [mode | 0x11, 0, 0, 0, 1, 1, 1, 0x1B, 1];
            let mut drives = drives();
            let run = run_dma(
                controller_with_command(SPECIFY_DMA, &scan),
                TIMING,
                &mut medium(Some(&image), &mut drives),
                0,
                None,
                |_| fill,
            );
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], [0x00, 0x00, 0x08]);
        }
    }

    #[test]
    fn multi_sector_read_of_a_mixed_track_passes_the_sectors_of_the_other_mode() {
        let image = build_mode_track(&[
            (true, 1, 1, 0x31),
            (false, 2, 1, 0xF2),
            (true, 2, 1, 0x32),
            (false, 3, 1, 0xF3),
        ]);
        let command = [0x46, 0, 0, 0, 1, 1, 3, 0x1B, 0xFF];
        let run = run_command(&image, &command, None);
        assert_eq!(run.bytes_read, [[0x31; 256], [0x32; 256]].concat());
        let mut fdc = run.fdc;
        assert_eq!(
            result_bytes(&mut fdc),
            [0x40, ST1_NO_DATA, 0x00, 0, 0, 3, 1]
        );
    }

    #[test]
    fn read_diagnostic_of_a_mixed_track_starts_with_the_first_sector_of_the_mode() {
        let image = build_mixed_track();
        for (opcode, first_record, size_code) in [(0x42, 2, 3), (0x02, 0x21, 0)] {
            let length = SECTOR_LENGTH_UNIT << size_code;
            let command = [opcode, 0, 0, 0, first_record, size_code, 2, 0x1B, 0x80];
            let run = run_command(&image, &command, None);
            let expected = [vec![first_record; length], vec![first_record + 1; length]];
            assert_eq!(run.bytes_read, expected.concat());
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_END_OF_CYLINDER, 0]);
        }
    }

    #[test]
    fn a_sector_on_another_track_is_missing_for_read_and_write() {
        let other_track: &[ModeSector] = &[(true, 1, 1, 0x32)];
        let cases: [(&[ModeSector], u8); 4] = [
            (&[], ST1_MISSING_ADDRESS_MARK),
            (&[(false, 1, 1, 0xF1)], ST1_MISSING_ADDRESS_MARK),
            (&[(false, 1, 1, 0xF1), (true, 5, 1, 0x35)], ST1_NO_DATA),
            (&[(true, 5, 1, 0x35)], ST1_NO_DATA),
        ];
        for (under_the_head, expected_st1) in cases {
            let image = build_mode_tracks(&[under_the_head, other_track, other_track]);
            for opcode in [0x46, 0x45] {
                let command = [opcode, 0, 0, 0, 1, 1, 1, 0x1B, 0xFF];
                let run = run_command(&image, &command, Some(256));
                assert!(run.bytes_read.is_empty());
                assert!(run.stored.is_empty());
                let mut fdc = run.fdc;
                let result = result_bytes(&mut fdc);
                assert_eq!(
                    result[..3],
                    [0x40, expected_st1, 0x00],
                    "{opcode:02X} {under_the_head:?}"
                );
            }
        }
    }
}
