//! Execution phase sequencer of a uPD765A and the drives it controls.
//!
//! Time is drive time in nanoseconds. The machine schedules one event at
//! [`FdcSequencer::next_due`], calls [`FdcSequencer::advance`] until nothing
//! is due, and performs each returned [`SequencerAction`]. Three kinds of
//! work can be due: the ready polling after a reset, the seek slots of the
//! four drives, and the step of the data command. The latencies scale with
//! the controller clock: 8 MHz for 2HD and 4.8 MHz for 2DD.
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
//! drive is off, the search and the wait last until the motor starts. The
//! fixed-delay profile ignores the hold.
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
//! 0, then sends a step pulse or ends. The step period is 16 - SRT units. The
//! Seek End interrupt follows the seek end latency after the last compare.
//! RECALIBRATE gives up with Equipment Check after 77 pulses. Seeks on
//! different drives overlap. The controller holds one status per drive, and
//! a Seek End replaces an untaken ready line change. A Seek End that comes
//! while the controller is busy with a command waits until it is idle.
//!
//! The head load time (HLT) delays the first data command on a drive whose
//! head is unloaded. The head stays loaded for the head unload time (HUT)
//! after a data command. A step pulse unloads the head.
//!
//! A reset ends every operation and holds the ready polling. After the
//! release the controller polls the ready lines once, reports every drive
//! with RDY active and restarts the timer.
//!
//! The fixed-delay profile ignores the disk rotation and the stepping. Each
//! step completes after a fixed delay and a seek places the head at once.

use std::borrow::Cow;

use super::{
    FdcCommand, FdcPhase, MSR_DIO, MSR_RQM, ST0_ABNORMAL_TERMINATION, ST0_EQUIPMENT_CHECK,
    ST0_NOT_READY, ST0_READY_LINE_CHANGED, ST0_SEEK_END, ST1_DATA_ERROR, ST1_END_OF_CYLINDER,
    ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST1_NOT_WRITABLE, ST1_OVERRUN, ST2_CONTROL_MARK,
    ST2_DATA_ERROR, ST2_MISSING_DATA_ADDRESS_MARK, SeekTarget, Upd765aFdc,
    missing_sector::{identifier_readable, search_status, sector_identifier},
    sector_outcome::find_search_track,
};
use crate::{
    floppy::{
        FloppyImage,
        d88::{D88Sector, SectorDefect},
    },
    floppy_drive::{
        CRC_BYTES, DriveModel, FloppyDrive, MAX_STATE_TIME_OR_POSITION, MediaDensity,
        POSITION_UNITS_PER_REVOLUTION, RecordedSector, StepDirection, TrackEncoding, TrackLayout,
        disk_access::{
            AccessMode, DiskTrack, DriveWait, HeadLoad, index_position, recorded_access_mode,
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

/// Nanoseconds per second.
const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;

/// uPD765A clock cycles per MFM bit cell: an 8 MHz clock records 500 kbit/s.
const UPD765A_CLOCKS_PER_MFM_BIT: u64 = 16;

/// uPD765A clock cycles from the opcode byte to RQM, and from the last byte
/// of a data command to the start of the execution phase: 19.5 us at 8 MHz,
/// measured on a PC-9801VM2.
const UPD765A_COMMAND_DECODE_CYCLES: u64 = 156;

/// uPD765A clock cycles from the last byte of SENSE DRIVE STATUS or SENSE
/// INTERRUPT STATUS to the result phase: 27 us at 8 MHz, fitted to a
/// PC-9801VM2. Software on its CPU reads 19.53 us from the last byte to the
/// result, and this latency gives the same reading.
const UPD765A_SENSE_RESULT_CYCLES: u64 = 216;

/// uPD765A clock cycles from an invalid opcode byte to the result phase:
/// 50.5 us at 8 MHz on a PC-9801VM2.
const UPD765A_INVALID_COMMAND_RESULT_CYCLES: u64 = 404;

/// uPD765A clock cycles from the end of the last field a read passes (ID CRC,
/// data CRC or index pulse) to the result phase and the interrupt: 24 us at
/// 8 MHz. Measured on a PC-9801VM2: 92 us from the last DMA byte of READ DATA
/// to the interrupt, of which about 73 us are the DMA count polling of the
/// measurement.
const UPD765A_READ_COMPLETION_CYCLES: u64 = 192;

/// uPD765A clock cycles from the end of the data CRC of a write, or the index
/// pulse that ends FORMAT TRACK, to the result phase and the interrupt: 35 us
/// at 8 MHz. A PC-9801VM2 completes WRITE DATA 11 us after READ DATA of the
/// same sector, counted from the interrupt of the preceding READ ID.
const UPD765A_WRITE_COMPLETION_CYCLES: u64 = 280;

/// Byte cells by which a uPD765A requests a write data byte ahead of its
/// cell. A read byte follows one cell after its cell. The first byte of WRITE
/// DATA thus transfers 64 us before the first byte of READ DATA. Measured on a
/// PC-9801VM2: 73 us, with a resolution of about 73 us.
const UPD765A_WRITE_REQUEST_LEAD_BYTES: u32 = 3;

/// uPD765A clock cycles of one step rate unit, one tick of the internal timer
/// that issues the step pulses: 1023.25 us at 8 MHz. Measured on a
/// PC-9801VM2: 5116 us per cylinder at SRT=Bh (5 units) and 10232 us at
/// SRT=6h (10 units).
const UPD765A_STEP_UNIT_CYCLES: u64 = 8186;

/// Step rate units of one SRT step: the step period is 16 - SRT units.
const UPD765A_STEP_RATE_BASE: u64 = 16;

/// Step rate units of one HLT unit: HLT counts 2 ms at 8 MHz.
const UPD765A_HEAD_LOAD_UNIT_STEPS: u64 = 2;

/// HLT units of the HLT value 0.
const UPD765A_HEAD_LOAD_ZERO_UNITS: u64 = 128;

/// Step rate units of one HUT unit: HUT counts 16 ms at 8 MHz.
const UPD765A_HEAD_UNLOAD_UNIT_STEPS: u64 = 16;

/// HUT units of the HUT value 0.
const UPD765A_HEAD_UNLOAD_ZERO_UNITS: u64 = 16;

/// uPD765A clock cycles from the seek decision (no step needed, Track 0
/// found, or the target cylinder reached on a tick) to the Seek End
/// interrupt: 25.75 us at 8 MHz. A PC-9801VM2 raises the interrupt of SEEK
/// to the present cylinder 51 us after the last command byte, as timed by
/// software on the CPU. The command decode and this latency give 45 us. The
/// remaining 6 us are the time the CPU takes from the port write and to the
/// interrupt handler.
const UPD765A_SEEK_END_CYCLES: u64 = 206;

/// Step pulses RECALIBRATE issues before it gives up on Track 0.
const UPD765A_RECALIBRATE_PULSE_LIMIT: u8 = 77;

/// uPD765A clock cycles from the release of a reset to the ready polling and
/// its interrupt: 1083 us at 8 MHz. A PC-9801VM2 shows the interrupt 1108 us
/// after the release, as timed by software on the CPU, which adds the time
/// from the port write and to the interrupt handler.
const UPD765A_RESET_POLL_CYCLES: u64 = 8664;

/// Whether a step pulse to the drive with the loaded head unloads the head.
/// The next data command on that drive then waits the head load time again.
/// Measured on a PC-9801VM2: after a seek with steps the first READ ID waits
/// the HLT, with HLT=01h as with HLT=19h.
const STEP_PULSE_UNLOADS_HEAD: bool = true;

/// Drive time that represents "never" in the runtime state.
const NEVER: u64 = MAX_STATE_TIME_OR_POSITION;

/// Timing model of the execution phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProfile {
    /// The disk turns under the head. A search waits for the ID fields, and
    /// each data byte waits for its cell.
    Rotational,
    /// Every step completes after the fixed latencies of the timing. A search
    /// finds its sector at once, and READ ID returns the IDs of a track in
    /// recording order, one per command. A seek places the head on the
    /// target cylinder at once.
    FixedDelay,
}

/// Latencies of a controller at one clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencerLatencies {
    /// Last command byte of a data command to the start of the execution phase.
    pub execution_start_nanoseconds: u64,
    /// Opcode byte to RQM.
    pub command_decode_nanoseconds: u64,
    /// Last byte of SENSE DRIVE STATUS or SENSE INTERRUPT STATUS to the result.
    pub sense_result_nanoseconds: u64,
    /// Invalid opcode byte to the result.
    pub invalid_command_result_nanoseconds: u64,
    /// End of the last field a read passes to the result phase.
    pub read_completion_nanoseconds: u64,
    /// End of the data CRC of a write to the result phase.
    pub write_completion_nanoseconds: u64,
    /// Result phase to the interrupt.
    pub interrupt_delay_nanoseconds: u64,
    /// Byte cells by which a write requests a data byte ahead of its cell.
    pub write_request_lead_bytes: u32,
    /// One step rate unit, the tick of the internal timer.
    pub step_unit_nanoseconds: u64,
    /// Seek decision to the Seek End interrupt.
    pub seek_end_nanoseconds: u64,
    /// One HLT unit.
    pub head_load_unit_nanoseconds: u64,
    /// One HUT unit.
    pub head_unload_unit_nanoseconds: u64,
    /// Release of a reset to the ready polling.
    pub reset_poll_nanoseconds: u64,
}

impl SequencerLatencies {
    /// Returns the latencies of a uPD765A that runs at `controller_clock_hz`.
    /// They scale with the clock period.
    fn upd765a(controller_clock_hz: u64) -> Self {
        let clock_hz = controller_clock_hz.max(1);
        let duration = |cycles: u64| cycles * NANOSECONDS_PER_SECOND / clock_hz;
        Self {
            execution_start_nanoseconds: duration(UPD765A_COMMAND_DECODE_CYCLES),
            command_decode_nanoseconds: duration(UPD765A_COMMAND_DECODE_CYCLES),
            sense_result_nanoseconds: duration(UPD765A_SENSE_RESULT_CYCLES),
            invalid_command_result_nanoseconds: duration(UPD765A_INVALID_COMMAND_RESULT_CYCLES),
            read_completion_nanoseconds: duration(UPD765A_READ_COMPLETION_CYCLES),
            write_completion_nanoseconds: duration(UPD765A_WRITE_COMPLETION_CYCLES),
            interrupt_delay_nanoseconds: 0,
            write_request_lead_bytes: UPD765A_WRITE_REQUEST_LEAD_BYTES,
            step_unit_nanoseconds: duration(UPD765A_STEP_UNIT_CYCLES),
            seek_end_nanoseconds: duration(UPD765A_SEEK_END_CYCLES),
            head_load_unit_nanoseconds: duration(
                UPD765A_STEP_UNIT_CYCLES * UPD765A_HEAD_LOAD_UNIT_STEPS,
            ),
            head_unload_unit_nanoseconds: duration(
                UPD765A_STEP_UNIT_CYCLES * UPD765A_HEAD_UNLOAD_UNIT_STEPS,
            ),
            reset_poll_nanoseconds: duration(UPD765A_RESET_POLL_CYCLES),
        }
    }
}

/// Timing model of a controller and its drives, with the latencies of the
/// controller clock of each media density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequencerTiming {
    /// Timing model of the execution phase.
    pub profile: ExecutionProfile,
    /// Latencies while the controller runs at the high density data rate.
    pub high_density: SequencerLatencies,
    /// Latencies while the controller runs at the double density data rate.
    pub double_density: SequencerLatencies,
}

impl SequencerTiming {
    /// Returns the rotational timing of a uPD765A in front of drives of a
    /// drive model. The controller clock of each density is the MFM bit rate
    /// of the drive at that density times the clock cycles of one MFM bit.
    pub fn upd765a(drive: &DriveModel) -> Self {
        let clock_hz =
            |bits_per_second: u32| u64::from(bits_per_second) * UPD765A_CLOCKS_PER_MFM_BIT;
        Self {
            profile: ExecutionProfile::Rotational,
            high_density: SequencerLatencies::upd765a(clock_hz(drive.high_density_bits_per_second)),
            double_density: SequencerLatencies::upd765a(clock_hz(
                drive.double_density_bits_per_second,
            )),
        }
    }

    /// Returns the fixed-delay timing: the execution phase starts `delay`
    /// nanoseconds after the last command byte, its steps complete at once,
    /// and the interrupt follows the result phase after `delay` nanoseconds.
    /// A seek and the ready polling after a reset raise their interrupt
    /// `seek_delay` and `delay` nanoseconds after their start. The head loads
    /// at once, and the main status register shows no busy time.
    pub fn fixed_delay(delay: u64, seek_delay: u64) -> Self {
        let latencies = SequencerLatencies {
            execution_start_nanoseconds: delay,
            command_decode_nanoseconds: 0,
            sense_result_nanoseconds: 0,
            invalid_command_result_nanoseconds: 0,
            read_completion_nanoseconds: 0,
            write_completion_nanoseconds: 0,
            interrupt_delay_nanoseconds: delay,
            write_request_lead_bytes: 0,
            step_unit_nanoseconds: 0,
            seek_end_nanoseconds: seek_delay,
            head_load_unit_nanoseconds: 0,
            head_unload_unit_nanoseconds: 0,
            reset_poll_nanoseconds: delay,
        };
        Self {
            profile: ExecutionProfile::FixedDelay,
            high_density: latencies,
            double_density: latencies,
        }
    }

    /// Returns the latencies at a media density.
    pub fn latencies(&self, density: MediaDensity) -> &SequencerLatencies {
        match density {
            MediaDensity::High => &self.high_density,
            MediaDensity::Double => &self.double_density,
        }
    }
}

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

save_state::runtime_state_enum! {
/// Step of a seek slot that runs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekStep {
    /// No seek runs on the drive.
    Idle = 0,
    /// A tick of the internal timer: compare, then step or end.
    Tick = 1,
    /// The seek ends with its Seek End status and the interrupt.
    End = 2,
}}

save_state::runtime_state! {
/// Authoritative state of the seek of one drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeekSlotState {
    /// Step that runs next.
    pub step: SeekStep,
    /// Drive time at which the step is due in nanoseconds.
    pub due_nanoseconds: u64,
    /// Whether the seek is a RECALIBRATE.
    pub recalibrate: bool,
    /// Target cylinder of a SEEK.
    pub target: u8,
    /// Step pulses a RECALIBRATE issued so far.
    pub pulses: u8,
    /// Time between two step pulses in nanoseconds.
    pub step_period_nanoseconds: u64,
    /// ST0 bits of the end, without the unit select bits.
    pub end_st0: u8,
    /// Seek decision to the Seek End interrupt in nanoseconds.
    pub end_delay_nanoseconds: u64,
}}

save_state::runtime_state! {
/// Authoritative state of an execution phase sequencer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdcSequencerState {
    /// Step that runs next.
    pub step: SequencerStep,
    /// Wait that ends when the step is due.
    pub wait: DriveWait,
    /// Signal start of the drive at the start of the last ID search or index
    /// wait, in nanoseconds. It is `None` when the drive gave no signals.
    pub signal_start_nanoseconds: Option<u64>,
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
    /// ST1 bits that sectors before the completion set: No Data and Data
    /// Error of READ DIAGNOSTIC.
    pub accumulated_st1: u8,
    /// ST2 bits that sectors before the completion set: Control Mark, and
    /// Data Error in Data Field of READ DIAGNOSTIC.
    pub accumulated_st2: u8,
    /// Sectors READ DIAGNOSTIC has read, counted modulo 256.
    pub diagnostic_sectors: u8,
    /// Place after the found sector in the order from the index. READ
    /// DIAGNOSTIC continues there in the fixed-delay profile.
    pub diagnostic_ordinal: usize,
    /// Drive time until which the main status register shows the controller
    /// busy with a command or result byte, in nanoseconds.
    pub status_busy_until_nanoseconds: u64,
    /// Whether the active command runs at the double density data rate and
    /// its controller clock.
    pub double_density: bool,
    /// Seek of each drive.
    pub seek_slots: [SeekSlotState; DRIVE_COUNT],
    /// Loaded head and its settle time.
    pub head: HeadLoad,
    /// Drive time at which the head unloads in nanoseconds.
    pub head_unload_nanoseconds: u64,
    /// Whether the ready polling after a reset release is due.
    pub reset_poll_pending: bool,
    /// Drive time of the ready polling after a reset release in nanoseconds.
    pub reset_poll_nanoseconds: u64,
    /// Drive time of a tick of the internal timer in nanoseconds. The ticks
    /// follow every step rate unit from it.
    pub tick_origin_nanoseconds: u64,
}}

/// Drives of the controller and the medium of the active command.
pub struct SequencerMedium<'a> {
    /// Disk in the drive of the active command, or `None` without a disk.
    pub image: Option<&'a FloppyImage>,
    /// Drives on the four unit selects.
    pub drives: &'a mut [FloppyDrive; DRIVE_COUNT],
    /// Media density of the data rate the controller runs at.
    pub density: MediaDensity,
    /// Access mode of a drive with 1.44 MB access, or `None` for a drive that
    /// reads every track of the data rate.
    pub access_mode: Option<AccessMode>,
}

/// Drive and medium of the active data command.
struct ActiveMedium<'a> {
    image: Option<&'a FloppyImage>,
    drive: &'a mut FloppyDrive,
    density: MediaDensity,
    access_mode: Option<AccessMode>,
    ready: bool,
}

/// Item of the sequencer that is due next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DueItem {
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
                signal_start_nanoseconds: None,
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
                diagnostic_sectors: 0,
                diagnostic_ordinal: 0,
                status_busy_until_nanoseconds: 0,
                double_density: false,
                seek_slots: std::array::from_fn(|_| Self::idle_seek_slot()),
                head: HeadLoad::unloaded(),
                head_unload_nanoseconds: 0,
                reset_poll_pending: false,
                reset_poll_nanoseconds: 0,
                tick_origin_nanoseconds: 0,
            },
        }
    }

    /// Returns the state of a seek slot without a seek.
    fn idle_seek_slot() -> SeekSlotState {
        SeekSlotState {
            step: SeekStep::Idle,
            due_nanoseconds: 0,
            recalibrate: false,
            target: 0,
            pulses: 0,
            step_period_nanoseconds: 0,
            end_st0: 0,
            end_delay_nanoseconds: 0,
        }
    }

    /// Captures the runtime state.
    pub fn capture_state(&self) -> FdcSequencerState {
        self.state.clone()
    }

    /// Validates a runtime state.
    pub fn validate_state(
        state: &FdcSequencerState,
    ) -> Result<(), save_state::StateValidationError> {
        let uses_byte_cells = matches!(
            state.step,
            SequencerStep::IdFound
                | SequencerStep::DataByte
                | SequencerStep::SectorEnd
                | SequencerStep::FormatIdByte
        );
        let formatting = state.step == SequencerStep::FormatIdByte;
        if state.byte_index > state.byte_count
            || (uses_byte_cells && state.bytes_per_second == 0)
            || (formatting
                && (!state.byte_count.is_multiple_of(FORMAT_ID_BYTES)
                    || state.byte_count > MAX_FORMAT_SECTORS * FORMAT_ID_BYTES))
            || !state.wait.within_state_limits()
            || state
                .signal_start_nanoseconds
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
        let slot_invalid = |slot: &SeekSlotState| {
            slot.due_nanoseconds > MAX_STATE_TIME_OR_POSITION
                || slot.step_period_nanoseconds > MAX_STATE_TIME_OR_POSITION
                || slot.end_delay_nanoseconds > MAX_STATE_TIME_OR_POSITION
                || slot.pulses > UPD765A_RECALIBRATE_PULSE_LIMIT
                || (slot.step == SeekStep::Tick && slot.step_period_nanoseconds == 0)
        };
        if state.seek_slots.iter().any(slot_invalid)
            || state
                .head
                .loaded_drive
                .is_some_and(|drive| drive >= DRIVE_COUNT)
            || state.head_unload_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.head.settle_until_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.reset_poll_nanoseconds > MAX_STATE_TIME_OR_POSITION
            || state.tick_origin_nanoseconds > MAX_STATE_TIME_OR_POSITION
        {
            return Err(save_state::StateValidationError::new(
                "floppy sequencer seek or head state is invalid",
            ));
        }
        if state.sector_slot > MAX_SECTOR_SLOT || state.diagnostic_ordinal > MAX_SECTOR_SLOT + 1 {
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
    /// `density`, the data rate selected at this time.
    pub fn start(&mut self, now: u64, density: MediaDensity) {
        self.reset_data_state();
        self.state.double_density = density == MediaDensity::Double;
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
        fresh.head = self.state.head.clone();
        fresh.head_unload_nanoseconds = self.state.head_unload_nanoseconds;
        fresh.reset_poll_pending = self.state.reset_poll_pending;
        fresh.reset_poll_nanoseconds = self.state.reset_poll_nanoseconds;
        fresh.tick_origin_nanoseconds = self.state.tick_origin_nanoseconds;
        self.state = fresh;
    }

    /// Returns the latencies of the active command.
    fn latencies(&self) -> &SequencerLatencies {
        if self.state.double_density {
            &self.timing.double_density
        } else {
            &self.timing.high_density
        }
    }

    /// Returns the drive time of the next step, or `None` while nothing is
    /// due.
    pub fn next_due(&self) -> Option<u64> {
        self.next_item().map(|(due, _)| due)
    }

    /// Returns the item that is due next with its drive time. The reset
    /// polling goes first, then the seeks in drive order, then the data
    /// command.
    fn next_item(&self) -> Option<(u64, DueItem)> {
        let mut next: Option<(u64, DueItem)> = None;
        let mut consider = |due: u64, item: DueItem| {
            if next.is_none_or(|(earliest, _)| due < earliest) {
                next = Some((due, item));
            }
        };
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
            DueItem::ResetPoll => self.poll_after_reset(fdc),
            DueItem::Seek(drive) => self.advance_seek(drive, fdc, medium.drives),
            DueItem::Data => {
                let drive = fdc.current_drive();
                let mut active = ActiveMedium {
                    image: medium.image,
                    drive: &mut medium.drives[drive],
                    density: medium.density,
                    access_mode: medium.access_mode,
                    ready: Self::ready_input(fdc, drive),
                };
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

    /// Follows a change of the spindle speed or of the disk at `now`: a motor
    /// start or stop, or a disk insertion. A step due at a spindle position
    /// takes the time at which the spindle now reaches it, and waits for the
    /// rotation when the spindle stops before it. A search or a wait for the
    /// index starts again when a signal hold began. A command that waits for a
    /// disk starts its search. A command whose drive lost the ready signal ends
    /// with Not Ready. The interrupt code of abnormal termination in this
    /// status is an assumption. [`Self::follow_removal`] handles a disk that
    /// left the drive under the forced ready signal.
    pub fn follow_spindle(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &mut SequencerMedium<'_>,
    ) {
        if fdc.state.phase != FdcPhase::Execution {
            return;
        }
        if self.lost_ready_signal(fdc) {
            self.schedule_completion(fdc, now, true, ST0_NOT_READY, 0, 0);
            return;
        }
        if medium.image.is_none() && self.follow_removal(now, fdc) {
            return;
        }
        if self.fixed_delay() && !self.state.wait.held {
            return;
        }
        let drive = fdc.current_drive();
        let active = ActiveMedium {
            image: medium.image,
            drive: &mut medium.drives[drive],
            density: medium.density,
            access_mode: medium.access_mode,
            ready: Self::ready_input(fdc, drive),
        };
        if self.state.step == SequencerStep::HeadLoad && self.state.wait.awaits_drive_change() {
            self.state.wait = DriveWait::at_time(now);
            self.begin_first_step(fdc, &active);
        } else if !self.restart_after_signal_change(now, fdc, &active) {
            self.state.wait.follow(active.drive.spindle());
        }
    }

    /// Starts an ID search or a wait for the index again when the drive began a
    /// signal hold or lost its signals since the start of the step. READ
    /// DIAGNOSTIC reads its first sector after an index pulse. Its search for
    /// the first ID returns to the wait for the index. Returns `false` when the
    /// step keeps its position.
    fn restart_after_signal_change(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> bool {
        if self.state.signal_start_nanoseconds == medium.drive.signal_start() {
            return false;
        }
        match self.state.step {
            SequencerStep::IdFound | SequencerStep::SearchEnd => {
                if Self::reads_diagnostic(fdc) && self.state.diagnostic_sectors == 0 {
                    self.await_next_index(medium, now, SequencerStep::DiagnosticIndex);
                } else {
                    self.search(now, fdc, medium, ID_SEARCH_INDEX_PULSES);
                }
                true
            }
            SequencerStep::FormatIndex | SequencerStep::DiagnosticIndex => {
                self.await_next_index(medium, now, self.state.step);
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

    /// Starts SEEK or RECALIBRATE on a drive whose last command byte arrived
    /// at `now`. The seek keeps the step rate of the controller clock of
    /// `density`. A drive that is not ready ends the seek with Not Ready. The
    /// controller turns idle and polls the ready lines. Returns
    /// [`SequencerAction::Interrupt`] when the polling reported a change.
    pub fn start_seek(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drive: usize,
        target: SeekTarget,
        density: MediaDensity,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
    ) -> SequencerAction {
        let reported = fdc.poll_ready_lines();
        self.schedule_seek(now, fdc, drive, target, density, drives);
        if reported {
            SequencerAction::Interrupt
        } else {
            SequencerAction::None
        }
    }

    /// Fills the seek slot of a drive for SEEK or RECALIBRATE.
    fn schedule_seek(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        drive: usize,
        target: SeekTarget,
        density: MediaDensity,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
    ) {
        let drive = drive % DRIVE_COUNT;
        let latencies = *self.timing.latencies(density);
        let recalibrate = target == SeekTarget::TrackZero;
        let target_cylinder = match target {
            SeekTarget::Cylinder(cylinder) => cylinder,
            SeekTarget::TrackZero => 0,
        };
        let step_rate = UPD765A_STEP_RATE_BASE - u64::from(fdc.state.srt & 0x0F);
        let mut slot = SeekSlotState {
            step: SeekStep::End,
            due_nanoseconds: 0,
            recalibrate,
            target: target_cylinder,
            pulses: 0,
            step_period_nanoseconds: step_rate * latencies.step_unit_nanoseconds,
            end_st0: ST0_SEEK_END,
            end_delay_nanoseconds: latencies.seek_end_nanoseconds,
        };
        if !Self::ready_input(fdc, drive) {
            slot.end_st0 = ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_NOT_READY;
            slot.due_nanoseconds = now
                .saturating_add(latencies.execution_start_nanoseconds)
                .saturating_add(latencies.seek_end_nanoseconds);
            self.state.seek_slots[drive] = slot;
            return;
        }
        if self.fixed_delay() {
            let equipped = fdc.state.drive_equipped & (1u8 << drive) != 0;
            let carriage = drives[drive].resting_cylinder();
            if recalibrate && carriage > UPD765A_RECALIBRATE_PULSE_LIMIT {
                drives[drive].place_head(carriage - UPD765A_RECALIBRATE_PULSE_LIMIT);
            } else {
                drives[drive].place_head(target_cylinder);
            }
            let track_zero = equipped && drives[drive].at_track_zero(now);
            fdc.set_track_zero_line(drive, track_zero);
            if recalibrate && !track_zero {
                slot.end_st0 = ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK;
            }
            fdc.state.drive_cylinder[drive] = target_cylinder;
            slot.due_nanoseconds = now.saturating_add(latencies.seek_end_nanoseconds);
            self.state.seek_slots[drive] = slot;
            return;
        }
        let decision = now.saturating_add(latencies.execution_start_nanoseconds);
        if recalibrate {
            fdc.state.drive_cylinder[drive] = 0;
        } else if fdc.state.drive_cylinder[drive] == target_cylinder {
            slot.due_nanoseconds = decision.saturating_add(latencies.seek_end_nanoseconds);
            self.state.seek_slots[drive] = slot;
            return;
        }
        slot.step = SeekStep::Tick;
        slot.due_nanoseconds = self.next_tick(decision, latencies.step_unit_nanoseconds);
        self.state.seek_slots[drive] = slot;
    }

    /// Returns whether the RDY input of the controller is active for a drive.
    /// The forced ready signal and a pull-up hold it active on all four unit
    /// selects.
    fn ready_input(fdc: &Upd765aFdc, drive: usize) -> bool {
        fdc.ready_input_held() || fdc.drive_ready(drive)
    }

    /// Returns the first tick of the internal timer at or after `at`.
    fn next_tick(&self, at: u64, step_unit: u64) -> u64 {
        let origin = self.state.tick_origin_nanoseconds;
        if at <= origin || step_unit == 0 {
            return at.max(origin);
        }
        origin + (at - origin).div_ceil(step_unit) * step_unit
    }

    /// Runs the due step of the seek of a drive. The controller holds one
    /// status per drive: the Seek End status replaces an untaken ready line
    /// change of the drive. It waits while the controller is busy with a
    /// command and follows when the controller turns idle.
    fn advance_seek(
        &mut self,
        drive: usize,
        fdc: &mut Upd765aFdc,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
    ) -> SequencerAction {
        let slot = self.state.seek_slots[drive].clone();
        let now = slot.due_nanoseconds;
        match slot.step {
            SeekStep::Idle => SequencerAction::None,
            SeekStep::Tick => {
                self.seek_tick(drive, now, fdc, drives);
                SequencerAction::None
            }
            SeekStep::End => {
                self.state.seek_slots[drive] = Self::idle_seek_slot();
                let status = slot.end_st0 | drive as u8;
                if fdc.state.phase == FdcPhase::Idle {
                    fdc.state.drive_st0[drive] = status;
                    fdc.state.interrupt_pending = true;
                    SequencerAction::Interrupt
                } else {
                    fdc.state.drive_st0_waiting[drive] = status;
                    SequencerAction::None
                }
            }
        }
    }

    /// Runs one tick of a seek: it compares the head position with the
    /// target, then sends a step pulse or ends the seek.
    fn seek_tick(
        &mut self,
        drive: usize,
        now: u64,
        fdc: &mut Upd765aFdc,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
    ) {
        let slot = &mut self.state.seek_slots[drive];
        let track_zero =
            fdc.state.drive_equipped & (1u8 << drive) != 0 && drives[drive].at_track_zero(now);
        let direction = if slot.recalibrate {
            if track_zero {
                None
            } else if slot.pulses >= UPD765A_RECALIBRATE_PULSE_LIMIT {
                slot.end_st0 = ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK;
                None
            } else {
                slot.pulses += 1;
                Some(StepDirection::Outward)
            }
        } else {
            let cylinder = &mut fdc.state.drive_cylinder[drive];
            match slot.target.cmp(cylinder) {
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => {
                    *cylinder += 1;
                    Some(StepDirection::Inward)
                }
                std::cmp::Ordering::Less => {
                    *cylinder -= 1;
                    Some(StepDirection::Outward)
                }
            }
        };
        match direction {
            Some(direction) => {
                drives[drive].step_pulse(now, direction);
                slot.due_nanoseconds = now.saturating_add(slot.step_period_nanoseconds);
                if STEP_PULSE_UNLOADS_HEAD && self.state.head.loaded_on(drive) {
                    self.state.head.unload();
                }
            }
            None => {
                slot.step = SeekStep::End;
                slot.due_nanoseconds = now.saturating_add(slot.end_delay_nanoseconds);
            }
        }
    }

    /// Holds the controller in reset: every operation ends, the head unloads,
    /// and the ready polling stops with every drive reported as not ready.
    pub fn assert_reset(&mut self, fdc: &mut Upd765aFdc) {
        let busy = self.state.status_busy_until_nanoseconds;
        let origin = self.state.tick_origin_nanoseconds;
        self.state = Self::new(self.timing).state;
        self.state.status_busy_until_nanoseconds = busy;
        self.state.tick_origin_nanoseconds = origin;
        fdc.state.drive_ready_reported = 0;
        fdc.state.ready_polling_held = true;
    }

    /// Releases the reset at `now`. The ready polling follows after the reset
    /// polling latency of the controller clock of `density`, and the internal
    /// timer restarts with it.
    pub fn release_reset(&mut self, now: u64, density: MediaDensity) {
        let latencies = *self.timing.latencies(density);
        self.state.reset_poll_pending = true;
        self.state.reset_poll_nanoseconds = now.saturating_add(latencies.reset_poll_nanoseconds);
        self.state.tick_origin_nanoseconds = self.state.reset_poll_nanoseconds;
    }

    /// Polls the ready lines after a reset release. Every drive whose RDY
    /// input is active reports a ready line change. The forced ready signal and
    /// a pull-up hold RDY active on all four unit selects.
    fn poll_after_reset(&mut self, fdc: &mut Upd765aFdc) -> SequencerAction {
        self.state.reset_poll_pending = false;
        fdc.state.ready_polling_held = false;
        let ready_held = fdc.ready_input_held();
        let mut reported = false;
        for drive in 0..DRIVE_COUNT {
            let mask = 1u8 << drive;
            let ready =
                ready_held || fdc.state.drive_equipped & fdc.state.drive_ready_line & mask != 0;
            if ready && fdc.state.drive_st0[drive] == 0 {
                fdc.state.drive_st0[drive] = ST0_READY_LINE_CHANGED | drive as u8;
                reported = true;
            }
        }
        fdc.state.drive_ready_reported = fdc.state.drive_ready_line;
        if reported && fdc.state.phase == FdcPhase::Idle {
            fdc.state.interrupt_pending = true;
            SequencerAction::Interrupt
        } else {
            SequencerAction::None
        }
    }

    /// Returns whether the head is loaded on `drive` at `now`.
    fn head_loaded_on(&self, drive: usize, now: u64) -> bool {
        self.state.head.loaded_on(drive) && now < self.state.head_unload_nanoseconds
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
    /// latency follows the controller clock of `density`, the data rate
    /// selected at this time.
    pub fn note_data_write(
        &mut self,
        now: u64,
        phase_before: FdcPhase,
        fdc: &Upd765aFdc,
        density: MediaDensity,
    ) {
        let latencies = self.timing.latencies(density);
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
    /// clear.
    pub fn filter_status(&self, now: u64, status: u8) -> u8 {
        if now < self.state.status_busy_until_nanoseconds {
            status & !(MSR_RQM | MSR_DIO)
        } else {
            status
        }
    }

    /// Returns whether the timing completes every step after fixed delays.
    fn fixed_delay(&self) -> bool {
        self.timing.profile == ExecutionProfile::FixedDelay
    }

    /// Returns the spindle position at `now`. The fixed-delay profile keeps
    /// the spindle at the index.
    fn position_at(&self, drive: &FloppyDrive, now: u64) -> u64 {
        if self.fixed_delay() {
            return 0;
        }
        drive.spindle().position_at(now)
    }

    /// Returns the angle of a byte cell of the current track.
    fn cell_position(&self, drive: &FloppyDrive, cell: u32) -> u64 {
        drive
            .spindle()
            .cell_position(cell, self.state.bytes_per_second)
    }

    /// Schedules a step at the time the spindle reaches `position`. The
    /// fixed-delay profile reaches every position at the current step.
    fn schedule_at_position(&mut self, drive: &FloppyDrive, step: SequencerStep, position: u64) {
        self.state.wait = if self.fixed_delay() {
            DriveWait::reached(position, self.state.wait.time_nanoseconds)
        } else {
            DriveWait::at_position(drive.spindle(), position)
        };
        self.state.step = step;
    }

    /// Makes the command wait for a disk: the index sensor gives no pulses.
    fn await_disk(&mut self) {
        self.state.wait = DriveWait::for_drive_change();
        self.state.step = SequencerStep::HeadLoad;
    }

    /// Starts `step`, an ID search or a wait for the index, at `now` or at the
    /// end of the signal hold of the drive. Returns the drive time from which
    /// the drive gives its signals. While the motor is off and the drive gives
    /// none, the step waits for the motor and the function returns `None`.
    fn await_signals(&mut self, drive: &FloppyDrive, now: u64, step: SequencerStep) -> Option<u64> {
        let signal_start = drive.signal_start();
        self.state.signal_start_nanoseconds = signal_start;
        if self.fixed_delay() {
            return Some(now);
        }
        if signal_start.is_none() {
            self.state.wait = DriveWait::for_drive_change();
            self.state.step = step;
        }
        signal_start.map(|start| start.max(now))
    }

    /// Returns the image track under the selected head of the drive, on the
    /// cylinder where its carriage comes to rest. The head reads no ID before
    /// it rests there.
    fn track_index_under_head(fdc: &Upd765aFdc, medium: &ActiveMedium<'_>) -> usize {
        let cylinder = medium.drive.resting_cylinder();
        let head = fdc.selected_head();
        medium.image.map_or_else(
            || usize::from(cylinder) * 2 + usize::from(head),
            |image| image.track_index_under_head(cylinder, head),
        )
    }

    /// Returns the disk when its density fits the data rate of the controller
    /// and the track fits the access mode of the drive.
    fn readable_image<'a>(
        medium: &ActiveMedium<'a>,
        track_index: usize,
    ) -> Option<&'a FloppyImage> {
        medium.image.filter(|image| {
            medium.density == recorded_density(image)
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
    fn begin_command(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if !medium.ready {
            self.schedule_completion(fdc, now, true, ST0_NOT_READY, 0, 0);
            return;
        }
        if self.end_protected_write(now, fdc, medium) {
            return;
        }
        let drive = fdc.current_drive();
        let head_load = if self.head_loaded_on(drive, now) {
            0
        } else {
            self.state.head.load(drive, now, medium.drive);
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
    /// The fixed-delay profile reaches the index at once. Without a disk the
    /// command waits for one.
    fn await_next_index(&mut self, medium: &ActiveMedium<'_>, now: u64, step: SequencerStep) {
        if medium.image.is_none() {
            self.await_disk();
            return;
        }
        let Some(now) = self.await_signals(medium.drive, now, step) else {
            return;
        };
        let next_index = if self.fixed_delay() {
            0
        } else {
            index_position(self.position_at(medium.drive, now), 1)
        };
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
    /// after a step. A search during a signal hold starts at the end of the
    /// hold. Without a disk the index sensor gives no pulses. The search then
    /// starts when a disk arrives. On a drive that gives no signals with a
    /// stopped motor, it starts after the motor start. A reset ends both waits.
    fn search(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
        index_pulses: u64,
    ) {
        if medium.image.is_none() {
            self.await_disk();
            return;
        }
        let Some(now) = self.await_signals(medium.drive, now, SequencerStep::SearchEnd) else {
            return;
        };
        let physical_track = Self::track_index_under_head(fdc, medium);
        let read_id = fdc.state.active_command == FdcCommand::ReadId;
        if read_id && self.fixed_delay() {
            self.read_id_in_sequence(now, fdc, medium, physical_track);
            return;
        }
        let diagnostic = Self::reads_diagnostic(fdc);
        let any_id = read_id || diagnostic;

        let target = (fdc.state.c, fdc.state.h, fdc.state.r, fdc.state.n);
        let target_track = medium
            .image
            .filter(|_| !any_id)
            .and_then(|image| find_search_track(image, physical_track, target, fdc.state.mf));
        let track_index = target_track.unwrap_or(physical_track);
        let special_slot = medium
            .image
            .filter(|_| {
                fdc.state.active_command == FdcCommand::ReadData
                    && target_track.is_none()
                    && self.state.diagnostic_sectors == 0
            })
            .and_then(|image| {
                image.find_special_read_slot(
                    physical_track,
                    fdc.state.command,
                    target.0,
                    target.1,
                    target.2,
                    target.3,
                )
            });

        let start_position = self.position_at(medium.drive, now);
        let settled = now.max(self.state.head.readable_at(medium.drive));
        let readable_position = self.position_at(medium.drive, settled);
        let deadline = index_position(start_position, index_pulses);
        // The fixed-delay profile searches from position 0. Its first revolution
        // lies below POSITION_UNITS_PER_REVOLUTION.
        let first_ordinal = if self.fixed_delay() && diagnostic {
            self.state.diagnostic_ordinal
        } else {
            0
        };

        let mut passed_identifiers = Vec::new();
        let track = Self::readable_image(medium, track_index).and_then(|image| {
            DiskTrack::new(
                image,
                track_index,
                special_slot,
                medium.drive,
                medium.density,
            )
        });
        let found = track.and_then(|track| {
            let from = start_position.max(readable_position);
            track.find_id(medium.drive.spindle(), from, deadline, |passing| {
                if !passing.sector.readable_in_mode(fdc.state.mf) {
                    return false;
                }
                if passing.id_address_mark < POSITION_UNITS_PER_REVOLUTION
                    && passing.ordinal < first_ordinal
                {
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
            .drive
            .bytes_per_second(medium.density, Self::command_encoding(fdc));
        let field_cells = Self::field_length(fdc) as u32;
        self.state.track_index = track_index;
        self.state.sector_slot = passing.slot;
        self.state.diagnostic_ordinal = passing.ordinal + 1;
        self.state.data_start_position = passing.data_start;
        self.state.data_end_position =
            self.state.data_start_position + self.cell_position(medium.drive, field_cells);
        self.state.crc_end_position =
            self.state.data_end_position + self.cell_position(medium.drive, CRC_BYTES);
        self.schedule_at_position(medium.drive, SequencerStep::IdFound, passing.id_end);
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

    /// Serves READ ID in the fixed-delay profile: the readable IDs of a track in
    /// the recording mode of the command follow one another in recording order,
    /// one per command.
    fn read_id_in_sequence(
        &mut self,
        now: u64,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
        track_index: usize,
    ) {
        let readable = Self::readable_image(medium, track_index);
        let count = readable.map_or(0, |image| image.sector_count(track_index));
        let first = usize::from(fdc.state.crcn);
        let found = readable.and_then(|image| {
            (0..count)
                .map(|offset| (first + offset) % count)
                .filter_map(|slot| {
                    image
                        .sector_at_index(track_index, slot)
                        .map(|sector| (slot, sector))
                })
                .find(|(_, sector)| {
                    sector.readable_in_mode(fdc.state.mf) && identifier_readable(sector)
                })
        });
        let Some((slot, sector)) = found else {
            self.schedule_completion(fdc, now, true, 0, ST1_MISSING_ADDRESS_MARK, 0);
            return;
        };
        let (cylinder, head, record, size_code) = sector_identifier(sector);
        fdc.provide_read_id(cylinder, head, record, size_code);
        fdc.state.crcn = ((slot + 1) % count) as u8;
        self.complete_read_id(fdc, now, sector.defect());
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
                self.state.accumulated_st1 |= ST1_NO_DATA;
            }
            if defect == SectorDefect::IdCrcError {
                self.state.accumulated_st1 |= ST1_DATA_ERROR;
            }
        } else if defect == SectorDefect::IdCrcError {
            self.schedule_completion(fdc, now, true, 0, ST1_DATA_ERROR, 0);
            return;
        }

        let non_dma = fdc.state.nd;
        if command == FdcCommand::WriteData {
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
                .unwrap_or_else(|| self.position_at(medium.drive, now));
            let search_end = id_end + self.cell_position(medium.drive, window);
            self.schedule_at_position(medium.drive, SequencerStep::SearchEnd, search_end);
            return;
        }
        if sector.is_some_and(|sector| Self::control_mark(fdc, sector)) {
            self.state.accumulated_st2 |= ST2_CONTROL_MARK;
            if fdc.state.sk && !diagnostic {
                if command == FdcCommand::Scan {
                    Self::begin_scan_comparison(fdc, &[]);
                }
                let data_start = self.state.data_start_position;
                self.schedule_at_position(medium.drive, SequencerStep::SectorSkipped, data_start);
                return;
            }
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
                self.state.accumulated_st1 |= ST1_DATA_ERROR;
                self.state.accumulated_st2 |= ST2_DATA_ERROR;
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
    /// sector. In the fixed-delay profile a skipped sector takes no time. A step
    /// of R past 255 ends the command there with the error of a missing sector.
    fn decide_after_scan_sector(&mut self, fdc: &mut Upd765aFdc, medium: &ActiveMedium<'_>) {
        let now = self.state.wait.time_nanoseconds;
        if fdc.state.tc || fdc.scan_ends_at_sector() {
            let verdict = fdc.end_scan_at_sector(false);
            self.schedule_completion(fdc, now, false, 0, 0, verdict);
            return;
        }
        let record = fdc.state.r;
        fdc.advance_scan_sector();
        if self.fixed_delay() && record != fdc.state.eot && fdc.state.r < record {
            self.schedule_completion(fdc, now, true, 0, ST1_NO_DATA, 0);
            return;
        }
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
            .drive
            .bytes_per_second(medium.density, Self::command_encoding(fdc));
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
            let next_index = if self.fixed_delay() {
                index_position
            } else {
                index_position.saturating_add(POSITION_UNITS_PER_REVOLUTION)
            };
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
    /// terminal count or an overrun.
    fn offer_format_byte(
        &mut self,
        fdc: &mut Upd765aFdc,
        medium: &ActiveMedium<'_>,
    ) -> SequencerAction {
        let now = self.state.wait.time_nanoseconds;
        if !self.bytes_serviced(fdc) {
            self.schedule_completion(fdc, now, true, 0, ST1_OVERRUN, 0);
            return SequencerAction::None;
        }
        if fdc.state.tc {
            self.state.byte_index = self.state.byte_count;
            self.schedule_format_byte(fdc, medium);
            return SequencerAction::None;
        }
        if fdc.state.nd {
            fdc.pio_release_byte();
        }
        self.state.byte_index += 1;
        self.schedule_format_byte(fdc, medium);
        SequencerAction::TransferByte
    }

    /// Enters the result phase.
    fn complete(&mut self, fdc: &mut Upd765aFdc) {
        let st1 = self.state.completion_st1 | self.state.accumulated_st1;
        let st2 = self.state.completion_st2 | self.state.accumulated_st2;
        if self.state.abnormal {
            fdc.complete_error(self.state.completion_st0, st1, st2);
        } else {
            fdc.complete_success_with_status(st1, st2);
        }
        let now = self.state.wait.time_nanoseconds;
        if self.state.head.loaded_drive.is_some() && self.state.head_unload_nanoseconds == NEVER {
            self.state.head_unload_nanoseconds =
                now.saturating_add(self.head_unload_nanoseconds(fdc));
        }
        self.state.step = SequencerStep::Interrupt;
        self.state.wait =
            DriveWait::at_time(now.saturating_add(self.latencies().interrupt_delay_nanoseconds));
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
        floppy_drive::{FD235HG, FD1155D},
        upd765a_fdc::{
            CTRL_FORCED_READY, CTRL_RESET, FdcAction, ST0_HEAD_ADDRESS, ST2_BAD_CYLINDER,
            ST2_WRONG_CYLINDER,
        },
    };

    /// Bytes of an HDM image: 77 cylinders, 2 heads, 8 sectors of 1024 bytes.
    const HDM_IMAGE_BYTES: usize = 77 * 2 * 8 * 1024;

    /// Bytes of a sector with size code 3.
    const SECTOR_BYTES: usize = 1024;

    /// Bytes of one track of the HDM image.
    const TRACK_BYTES: usize = 8 * SECTOR_BYTES;

    /// Duration of one byte cell at 500 kbit/s in MFM.
    const CELL_NANOSECONDS: u64 = 16_000;

    /// Cell of the first ID address mark after the index.
    const FIRST_ID_MARK_CELL: u64 = 158;

    /// Cells from one ID address mark to the next.
    const SECTOR_PITCH_CELLS: u64 = 1202;

    /// Cells from an ID address mark to the end of its data CRC.
    const ID_MARK_TO_CRC_END_CELLS: u64 = 1074;

    /// A 5.25-inch drive at 360 rpm whose head reads at once after a step or
    /// a head load.
    const DRIVE: DriveModel = DriveModel {
        spin_up_nanoseconds: 0,
        coast_down_nanoseconds: 0,
        step_settle_nanoseconds: 0,
        head_load_settle_nanoseconds: 0,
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
    const LATENCIES: SequencerLatencies = SequencerLatencies {
        execution_start_nanoseconds: 10_000,
        command_decode_nanoseconds: 10_000,
        sense_result_nanoseconds: 20_000,
        invalid_command_result_nanoseconds: 40_000,
        read_completion_nanoseconds: 60_000,
        write_completion_nanoseconds: 50_000,
        interrupt_delay_nanoseconds: 0,
        write_request_lead_bytes: 4,
        step_unit_nanoseconds: 1_000_000,
        seek_end_nanoseconds: 30_000,
        head_load_unit_nanoseconds: 0,
        head_unload_unit_nanoseconds: 16_000_000,
        reset_poll_nanoseconds: 1_000_000,
    };

    /// Timing of a rotating drive with the same latencies at both densities.
    const TIMING: SequencerTiming = SequencerTiming {
        profile: ExecutionProfile::Rotational,
        high_density: LATENCIES,
        double_density: LATENCIES,
    };

    /// SPECIFY parameter byte with HLT = 1 and ND = 0 (DMA mode).
    const SPECIFY_DMA: u8 = 0x02;

    /// SPECIFY parameter byte with HLT = 1 and ND = 1 (non-DMA mode).
    const SPECIFY_NON_DMA: u8 = 0x03;

    fn patterned_disk() -> FloppyImage {
        let bytes: Vec<u8> = (0..HDM_IMAGE_BYTES).map(pattern_byte).collect();
        FloppyImage::from_hdm_bytes(&bytes).expect("HDM image parse failed")
    }

    fn pattern_byte(offset: usize) -> u8 {
        (offset % 251) as u8
    }

    fn drives() -> [FloppyDrive; DRIVE_COUNT] {
        std::array::from_fn(|_| FloppyDrive::spinning(DRIVE))
    }

    fn medium<'a>(
        image: Option<&'a FloppyImage>,
        drives: &'a mut [FloppyDrive; DRIVE_COUNT],
    ) -> SequencerMedium<'a> {
        SequencerMedium {
            image,
            drives,
            density: MediaDensity::High,
            access_mode: None,
        }
    }

    /// Returns the drive time of a cell of the first revolution.
    fn cell_time(cell: u64) -> u64 {
        cell * CELL_NANOSECONDS
    }

    /// Returns a controller in DMA or non-DMA mode after SPECIFY, with disks
    /// in drives 0 and 1.
    fn specified_controller(specify: u8) -> Upd765aFdc {
        let mut fdc = Upd765aFdc::new();
        fdc.state.drive_has_disk = 0x03;
        for byte in [0x03, 0xAF, specify] {
            fdc.write_data(byte);
        }
        fdc
    }

    /// Returns a controller in DMA or non-DMA mode after SPECIFY and the given
    /// data command bytes.
    fn controller_with_command(specify: u8, command: &[u8]) -> Upd765aFdc {
        let mut fdc = specified_controller(specify);
        for &byte in command {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        fdc
    }

    fn result_bytes(fdc: &mut Upd765aFdc) -> Vec<u8> {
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
    struct DmaRun {
        fdc: Upd765aFdc,
        bytes_read: Vec<u8>,
        byte_times: Vec<u64>,
        stored: Vec<StoredSector>,
        formatted: Vec<((u8, u8), Vec<u8>, u64)>,
        interrupt: u64,
    }

    /// Runs the sequencer from `start` to its interrupt and moves each byte
    /// at once like a DMA controller. A write takes its bytes from `source`.
    /// The terminal count follows the byte `terminal_count_after` names.
    fn run_dma(
        mut fdc: Upd765aFdc,
        timing: SequencerTiming,
        medium: &mut SequencerMedium<'_>,
        start: u64,
        terminal_count_after: Option<usize>,
        mut source: impl FnMut(usize) -> u8,
    ) -> DmaRun {
        let mut sequencer = FdcSequencer::new(timing);
        sequencer.start(start, medium.density);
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
                SequencerAction::None => {}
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
        sequencer.start(0, MediaDensity::High);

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
        sequencer.note_data_write(1_000, phase_before, &fdc, MediaDensity::High);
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
        for (density, clock_hz) in [
            (MediaDensity::High, 8_000_000),
            (MediaDensity::Double, 4_800_000),
        ] {
            let mut not_ready = SequencerMedium {
                density,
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
            sequencer.note_data_write(0, FdcPhase::Idle, &fdc, density);
            let decode = UPD765A_COMMAND_DECODE_CYCLES * NANOSECONDS_PER_SECOND / clock_hz;
            assert_eq!(sequencer.filter_status(decode - 1, MSR_RQM), 0);
            assert_eq!(sequencer.filter_status(decode, MSR_RQM), MSR_RQM);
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
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 500_000)] {
            let mut drives = drives();
            let mut ready = medium(None, &mut drives);
            let mut fdc = controller_with_command(SPECIFY_DMA, &[0x4A, 0x00]);
            fdc.state.drive_has_disk = 0;
            fdc.state.control = CTRL_FORCED_READY;
            let mut sequencer = FdcSequencer::new(timing);
            sequencer.start(0, MediaDensity::High);
            while let Some(now) = sequencer.next_due() {
                assert_eq!(
                    sequencer.advance(now, &mut fdc, &mut ready),
                    SequencerAction::None
                );
            }
            assert!(sequencer.state.wait.held);
            assert_eq!(fdc.state.phase, FdcPhase::Execution);
            sequencer.assert_reset(&mut fdc);
            fdc.write_control(0x80);
            assert_eq!(fdc.state.phase, FdcPhase::Idle);
        }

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

    #[test]
    fn fixed_delay_read_id_returns_the_ids_in_recording_order() {
        const DELAY: u64 = 64_000;
        let image = patterned_disk();
        let mut drives = drives();
        let mut medium = medium(Some(&image), &mut drives);
        let mut fdc = specified_controller(SPECIFY_DMA);
        let mut start = 1_000_000;
        for record in 1..=3 {
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            let run = run_dma(
                fdc,
                SequencerTiming::fixed_delay(DELAY, DELAY),
                &mut medium,
                start,
                None,
                |_| 0,
            );
            assert_eq!(run.interrupt, start + 2 * DELAY);
            fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 0, 0, record, 3]);
            start = run.interrupt;
        }
    }

    /// Returns a controller after SPECIFY with a step rate, HLT = 1 and DMA
    /// mode, with disks in drives 0 and 1.
    fn controller_with_step_rate(step_rate: u8) -> Upd765aFdc {
        let mut fdc = Upd765aFdc::new();
        fdc.state.drive_has_disk = 0x03;
        for byte in [0x03, (step_rate << 4) | 0x0F, SPECIFY_DMA] {
            fdc.write_data(byte);
        }
        fdc
    }

    /// Writes SEEK, or RECALIBRATE when `cylinder` is `None`, for a drive at
    /// `now` and starts it in the sequencer.
    fn write_seek(
        fdc: &mut Upd765aFdc,
        sequencer: &mut FdcSequencer,
        drives: &mut [FloppyDrive; DRIVE_COUNT],
        now: u64,
        drive: u8,
        cylinder: Option<u8>,
        density: MediaDensity,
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
        sequencer.start_seek(now, fdc, drive, target, density, drives);
    }

    /// Runs the due items of the sequencer up to its first interrupt and
    /// returns the time of the interrupt.
    fn run_to_interrupt(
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
    fn sense_interrupt(fdc: &mut Upd765aFdc) -> (u8, u8) {
        fdc.write_data(0x08);
        let status = fdc.read_data();
        let cylinder = if status == 0x80 { 0 } else { fdc.read_data() };
        (status, cylinder)
    }

    #[test]
    fn seek_steps_on_the_ticks_of_the_internal_timer() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for density in [MediaDensity::High, MediaDensity::Double] {
            let latencies = *timing.latencies(density);
            let unit = latencies.step_unit_nanoseconds;
            for step_rate in [0x0B, 0x06] {
                for cylinders in [1u8, 10, 76] {
                    let mut drives = drives();
                    let mut fdc = controller_with_step_rate(step_rate);
                    let mut sequencer = FdcSequencer::new(timing);
                    write_seek(
                        &mut fdc,
                        &mut sequencer,
                        &mut drives,
                        0,
                        0,
                        Some(cylinders),
                        density,
                    );
                    let interrupt =
                        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
                    let period = u64::from(16 - step_rate) * unit;
                    assert_eq!(
                        interrupt,
                        unit + u64::from(cylinders) * period + latencies.seek_end_nanoseconds,
                        "{density:?} SRT={step_rate:X} n={cylinders}"
                    );
                    assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, cylinders));
                    assert_eq!(drives[0].resting_cylinder(), cylinders);
                }
            }
        }
        assert_eq!(timing.high_density.step_unit_nanoseconds, 1_023_250);
    }

    #[test]
    fn seek_to_the_same_cylinder_ends_after_the_decode() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        let start = 700_000;
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            start,
            0,
            Some(0),
            MediaDensity::High,
        );
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt - start,
            latencies.execution_start_nanoseconds + latencies.seek_end_nanoseconds
        );
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
    }

    #[test]
    fn recalibrate_steps_out_until_track_0() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        for cylinders in [76u8, 0] {
            let mut drives = drives();
            drives[0].place_head(cylinders);
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_cylinder[0] = cylinders;
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(
                &mut fdc,
                &mut sequencer,
                &mut drives,
                0,
                0,
                None,
                MediaDensity::High,
            );
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(
                interrupt,
                unit + u64::from(cylinders) * 5 * unit + latencies.seek_end_nanoseconds,
                "from {cylinders}"
            );
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
            assert!(drives[0].at_track_zero(interrupt));
        }
    }

    #[test]
    fn recalibrate_without_track_0_after_77_pulses_ends_with_equipment_check() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        let mut drives = drives();
        drives[0].place_head(DRIVE.last_cylinder);
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            0,
            None,
            MediaDensity::High,
        );
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt,
            unit + 77 * 5 * unit + latencies.seek_end_nanoseconds
        );
        assert_eq!(
            sense_interrupt(&mut fdc),
            (
                ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK,
                0
            )
        );
        assert_eq!(drives[0].resting_cylinder(), DRIVE.last_cylinder - 77);
    }

    #[test]
    fn seek_on_a_drive_without_ready_ends_with_not_ready() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            2,
            Some(5),
            MediaDensity::High,
        );
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(
            interrupt,
            latencies.execution_start_nanoseconds + latencies.seek_end_nanoseconds
        );
        assert_eq!(
            sense_interrupt(&mut fdc),
            (
                ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_NOT_READY | 2,
                0
            )
        );
        assert_eq!(drives[2].resting_cylinder(), 0);
    }

    #[test]
    fn recalibrate_of_a_unit_without_a_drive_ends_with_equipment_check() {
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_equipped = 0x03;
            fdc.write_control(CTRL_FORCED_READY);
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(
                &mut fdc,
                &mut sequencer,
                &mut drives,
                0,
                2,
                None,
                MediaDensity::High,
            );
            run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(
                sense_interrupt(&mut fdc),
                (
                    ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK | 2,
                    0
                )
            );
        }
    }

    #[test]
    fn seek_to_cylinder_0_from_a_cylinder_above_the_head_ends_on_cylinder_0() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for present_cylinder in 3..=14 {
            let mut drives = drives();
            drives[0].place_head(2);
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_cylinder[0] = present_cylinder;
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(
                &mut fdc,
                &mut sequencer,
                &mut drives,
                0,
                0,
                Some(0),
                MediaDensity::High,
            );
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 0));
            assert_eq!(drives[0].resting_cylinder(), 0, "PCN {present_cylinder}");
            assert!(drives[0].at_track_zero(interrupt));
        }
    }

    #[test]
    fn steps_faster_than_the_drive_follows_end_on_a_wrong_cylinder() {
        let image = patterned_disk();
        let timing = SequencerTiming::upd765a(&DRIVE);
        for (step_rate, arrives) in [(0x0F, false), (0x0E, false), (0x0D, true)] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(step_rate);
            let mut sequencer = FdcSequencer::new(timing);
            write_seek(
                &mut fdc,
                &mut sequencer,
                &mut drives,
                0,
                0,
                Some(40),
                MediaDensity::High,
            );
            let interrupt = run_to_interrupt(
                &mut sequencer,
                &mut fdc,
                &mut medium(Some(&image), &mut drives),
            );
            assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 40));
            let reached = drives[0].resting_cylinder();
            assert_eq!(
                reached == 40,
                arrives,
                "SRT={step_rate:X} ends on {reached}"
            );
            fdc.write_data(0x4A);
            fdc.write_data(0x00);
            let run = run_dma(
                fdc,
                timing,
                &mut medium(Some(&image), &mut drives),
                interrupt,
                None,
                |_| 0,
            );
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[3], reached, "SRT={step_rate:X}");
        }
    }

    #[test]
    fn seeks_on_two_drives_run_in_parallel() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let latencies = timing.high_density;
        let unit = latencies.step_unit_nanoseconds;
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            0,
            Some(10),
            MediaDensity::High,
        );
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            200_000,
            1,
            Some(5),
            MediaDensity::High,
        );
        let mut medium = medium(None, &mut drives);
        let first = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(first, unit + 5 * 5 * unit + latencies.seek_end_nanoseconds);
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END | 1, 5));
        let second = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(
            second,
            unit + 10 * 5 * unit + latencies.seek_end_nanoseconds
        );
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 10));
        assert_eq!(drives[0].resting_cylinder(), 10);
        assert_eq!(drives[1].resting_cylinder(), 5);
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
            profile: ExecutionProfile::Rotational,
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
            sequencer.start(start, MediaDensity::High);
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

        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            now,
            0,
            Some(0),
            MediaDensity::High,
        );
        now = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        sense_interrupt(&mut fdc);
        let (loading, _, interrupt) = read_id(&mut fdc, &mut sequencer, &mut drives, now);
        assert!(!loading, "a seek without a step keeps the head loaded");
        now = interrupt;

        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            now,
            0,
            Some(1),
            MediaDensity::High,
        );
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
    fn seek_end_during_a_command_waits_until_the_controller_is_idle() {
        let image = patterned_disk();
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            1,
            Some(1),
            MediaDensity::High,
        );
        fdc.write_data(0x4A);
        fdc.write_data(0x00);
        sequencer.start(5_000_000, MediaDensity::High);
        let mut medium = medium(Some(&image), &mut drives);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert!(interrupt > 7_000_000, "READ ID ends after the seek");
        assert_eq!(fdc.state.drive_st0[1], 0);
        assert_eq!(fdc.state.drive_st0_waiting[1], ST0_SEEK_END | 1);
        assert_eq!(fdc.read_status() & 0x0F, 0x02, "drive 1 stays busy");
        result_bytes(&mut fdc);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
        assert!(fdc.has_waiting_drive_status());
        assert!(fdc.release_waiting_drive_statuses());
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END | 1, 1));
        assert_eq!(fdc.read_status() & 0x0F, 0);
    }

    #[test]
    fn seek_end_replaces_a_ready_change_of_the_same_drive() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            0,
            Some(2),
            MediaDensity::High,
        );
        fdc.state.drive_st0[0] = ST0_READY_LINE_CHANGED;
        run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
        assert_eq!(sense_interrupt(&mut fdc), (ST0_SEEK_END, 2));
        assert_eq!(sense_interrupt(&mut fdc).0, 0x80);
    }

    #[test]
    fn seek_start_reports_a_pending_ready_line_change() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        fdc.state.drive_ready_line = 0x01;
        fdc.state.drive_ready_reported = 0x00;
        let mut sequencer = FdcSequencer::new(timing);
        for byte in [0x0F, 0x01, 3] {
            fdc.write_data(byte);
        }
        let action = sequencer.start_seek(
            0,
            &mut fdc,
            1,
            SeekTarget::Cylinder(3),
            MediaDensity::High,
            &mut drives,
        );
        assert_eq!(action, SequencerAction::Interrupt);
        assert_eq!(sense_interrupt(&mut fdc), (ST0_READY_LINE_CHANGED, 0));
    }

    #[test]
    fn reset_ends_a_running_seek() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        let mut drives = drives();
        let mut fdc = controller_with_step_rate(0x0B);
        fdc.latch_ready_line(0, true);
        let mut sequencer = FdcSequencer::new(timing);
        write_seek(
            &mut fdc,
            &mut sequencer,
            &mut drives,
            0,
            0,
            Some(10),
            MediaDensity::High,
        );
        let mut medium = medium(None, &mut drives);
        while let Some(now) = sequencer.next_due() {
            if now > 12_000_000 {
                break;
            }
            sequencer.advance(now, &mut fdc, &mut medium);
        }
        fdc.write_control(CTRL_RESET);
        sequencer.assert_reset(&mut fdc);
        assert_eq!(sequencer.next_due(), None);
        fdc.write_control(0);
        sequencer.release_reset(13_000_000, MediaDensity::High);
        let interrupt = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium);
        assert_eq!(
            interrupt,
            13_000_000 + timing.high_density.reset_poll_nanoseconds
        );
        let (status, _) = sense_interrupt(&mut fdc);
        assert_eq!(status, ST0_READY_LINE_CHANGED);
        assert_eq!(sense_interrupt(&mut fdc).0, 0x80);
        assert_eq!(sequencer.next_due(), None);
        let cylinder = medium.drives[0].resting_cylinder();
        assert!(
            (1..10).contains(&cylinder),
            "the head stopped at {cylinder}"
        );
    }

    #[test]
    fn state_captured_during_a_seek_or_the_reset_poll_resumes_it() {
        let timing = SequencerTiming::upd765a(&DRIVE);
        for reset in [false, true] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.latch_ready_line(0, true);
            let mut sequencer = FdcSequencer::new(timing);
            if reset {
                fdc.write_control(CTRL_RESET);
                sequencer.assert_reset(&mut fdc);
                fdc.write_control(0);
                sequencer.release_reset(0, MediaDensity::High);
            } else {
                write_seek(
                    &mut fdc,
                    &mut sequencer,
                    &mut drives,
                    0,
                    0,
                    Some(10),
                    MediaDensity::High,
                );
            }
            {
                let mut medium = medium(None, &mut drives);
                while let Some(now) = sequencer.next_due() {
                    if now > 500_000 && !reset || now > 0 && reset {
                        break;
                    }
                    sequencer.advance(now, &mut fdc, &mut medium);
                }
            }
            let sequencer_state = sequencer.capture_state();
            let drive_states: Vec<_> = drives.iter().map(FloppyDrive::capture_state).collect();
            let fdc_state = fdc.state.clone();
            let first = run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            let first_cylinder = drives[0].resting_cylinder();

            assert!(FdcSequencer::validate_state(&sequencer_state).is_ok());
            let mut restored = FdcSequencer::new(timing);
            restored.restore_state(sequencer_state);
            let mut restored_drives = self::drives();
            for (drive, state) in restored_drives.iter_mut().zip(drive_states) {
                assert!(drive.validate_state(&state).is_ok());
                drive.restore_state(state);
            }
            fdc.state = fdc_state;
            let second = run_to_interrupt(
                &mut restored,
                &mut fdc,
                &mut medium(None, &mut restored_drives),
            );
            assert_eq!(second, first, "reset {reset}");
            assert_eq!(restored_drives[0].resting_cylinder(), first_cylinder);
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
        sequencer.start(0, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
                sequencer.start(stop - 1_000_000, MediaDensity::High);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
                assert!(sequencer.next_due().is_some());
                medium.drives[0].stop_motor(stop);
                sequencer.follow_spindle(stop, &mut fdc, &mut medium);
            } else {
                medium.drives[0].stop_motor(stop);
                sequencer.start(stop + 1_000_000, MediaDensity::High);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
            }
            assert_eq!(sequencer.next_due(), None);
            assert!(FdcSequencer::validate_state(&sequencer.capture_state()).is_ok());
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
            sequencer.start(0, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
        sequencer.start(start, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
    fn round_trip<State: save_state::RuntimeState>(state: &State) -> State {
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
                sequencer.start(start, MediaDensity::High);
                let mut medium = self::medium(Some(&image), &mut drives);
                sequencer.advance(sequencer.next_due().unwrap(), &mut fdc, &mut medium);
                assert_eq!(sequencer.next_due().is_some(), motor_runs);

                let mut restored_fdc = Upd765aFdc::new();
                restored_fdc.state = fdc.state.clone();
                let sequencer_state = round_trip(&sequencer.capture_state());
                assert!(FdcSequencer::validate_state(&sequencer_state).is_ok());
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
    fn the_fixed_delay_profile_ignores_the_signal_hold() {
        const DELAY: u64 = 64_000;
        let image = patterned_disk();
        let mut drives = holding_drives(AccessMode::Standard);
        drives[0].stop_motor(1_000);
        let run = run_dma(
            controller_with_command(SPECIFY_DMA, READ_ID),
            SequencerTiming::fixed_delay(DELAY, DELAY),
            &mut medium(Some(&image), &mut drives),
            2_000,
            None,
            |_| 0,
        );
        assert_eq!(run.interrupt, 2_000 + 2 * DELAY);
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
        sequencer.start(0, MediaDensity::High);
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
        sequencer.start(0, MediaDensity::High);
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
                SequencerAction::None => {}
            }
        }
        (stored, time)
    }

    #[test]
    fn a_disk_that_leaves_during_a_write_or_a_format_stores_nothing_more() {
        let image = patterned_disk();
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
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
                    let mut sequencer = FdcSequencer::new(timing);
                    sequencer.start(0, MediaDensity::High);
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
            sequencer.start(0, MediaDensity::High);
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
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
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
                    let mut sequencer = FdcSequencer::new(timing);
                    sequencer.start(0, MediaDensity::High);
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
                    let (stored, _) =
                        advance_write(&mut fdc, &mut sequencer, &mut next, usize::MAX);
                    assert_eq!(stored, 0, "{name}");
                    assert_eq!(
                        result_bytes(&mut fdc)[..3],
                        [0x40, ST1_NOT_WRITABLE, 0x00],
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn sectors_of_128_bytes_marked_as_mfm_answer_commands_in_both_modes() {
        let image = build_mode_track(&[(true, 1, 0, 0x31), (true, 2, 1, 0x32)]);
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            for mode in [0x00, 0x40] {
                let read = [mode | 0x06, 0, 0, 0, 1, 0, 1, 0x1B, 0x80];
                let run = run_command(&image, timing, &read, Some(128));
                assert_eq!(run.bytes_read, [0x31; 128]);
                let run = run_command(&image, timing, &[mode | 0x0A, 0], None);
                let mut fdc = run.fdc;
                assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, 1, 0]);
            }
            let read = [0x06, 0, 0, 0, 2, 1, 2, 0x1B, 0xFF];
            let run = run_command(&image, timing, &read, Some(256));
            assert!(run.bytes_read.is_empty(), "only 128 bytes fit both modes");
        }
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
            medium.density = MediaDensity::Double;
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
            sequencer.start(0, MediaDensity::Double);
            let mut position = None;
            let mut medium = medium(Some(&image), &mut drives);
            medium.density = MediaDensity::Double;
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
            let track_index = image.prepare_format_under_head(cylinder, 0);
            assert_eq!(track_index, formatted, "{media_type:?} {cylinder}");
            image.format_track(track_index, &[(10, 0, 1, 1)], 1, 0xE5, true);

            let mut medium = self::medium(Some(&image), &mut drives);
            medium.density = MediaDensity::Double;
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

    #[test]
    fn reset_release_polls_the_ready_lines() {
        for (control, has_disk, expected) in [
            (0x00, 0x01, vec![0xC0]),
            (CTRL_FORCED_READY, 0x01, vec![0xC0, 0xC1, 0xC2, 0xC3]),
        ] {
            let mut drives = drives();
            let mut fdc = controller_with_step_rate(0x0B);
            fdc.state.drive_has_disk = has_disk;
            fdc.latch_ready_line(0, true);
            let mut sequencer = FdcSequencer::new(TIMING);
            fdc.write_control(control | CTRL_RESET);
            assert!(fdc.reset_asserted_by_control());
            sequencer.assert_reset(&mut fdc);
            let release = 2_000_000;
            fdc.write_control(control);
            assert!(fdc.reset_released_by_control());
            sequencer.release_reset(release, MediaDensity::High);
            let interrupt =
                run_to_interrupt(&mut sequencer, &mut fdc, &mut medium(None, &mut drives));
            assert_eq!(interrupt, release + LATENCIES.reset_poll_nanoseconds);
            let mut statuses = Vec::new();
            loop {
                let (status, _) = sense_interrupt(&mut fdc);
                if status == 0x80 {
                    break;
                }
                statuses.push(status);
            }
            assert_eq!(statuses, expected, "control {control:02X}");
        }
    }

    #[test]
    fn corrupt_states_fail_validation() {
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
        let far_signal_start = FdcSequencerState {
            signal_start_nanoseconds: Some(MAX_STATE_TIME_OR_POSITION + 1),
            ..valid.clone()
        };
        let diagnostic_sector_end_in_a_far_slot = FdcSequencerState {
            step: SequencerStep::SectorEnd,
            bytes_per_second: 62_500,
            sector_slot: usize::MAX,
            ..valid.clone()
        };
        let far_diagnostic_ordinal = FdcSequencerState {
            diagnostic_ordinal: usize::MAX,
            ..valid.clone()
        };
        let slot_with = |slot: SeekSlotState| {
            let mut state = valid.clone();
            state.seek_slots[2] = slot;
            state
        };
        let idle_slot = FdcSequencer::idle_seek_slot();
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
            pulses: UPD765A_RECALIBRATE_PULSE_LIMIT + 1,
            ..idle_slot.clone()
        });
        let head_on_drive_4 = FdcSequencerState {
            head: HeadLoad {
                loaded_drive: Some(4),
                settle_until_nanoseconds: 0,
            },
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
            far_signal_start,
            diagnostic_sector_end_in_a_far_slot,
            far_diagnostic_ordinal,
        ] {
            assert!(FdcSequencer::validate_state(&state).is_err(), "{state:?}");
        }
        assert!(FdcSequencer::validate_state(&valid).is_ok());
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
        timing: SequencerTiming,
        command: &[u8],
        terminal_count_after: Option<usize>,
    ) -> DmaRun {
        run_command_at(image, timing, command, terminal_count_after, 0)
    }

    /// Runs a data command on track 0 of an image from a drive time.
    fn run_command_at(
        image: &FloppyImage,
        timing: SequencerTiming,
        command: &[u8],
        terminal_count_after: Option<usize>,
        start: u64,
    ) -> DmaRun {
        let mut drives = drives();
        let fdc = controller_with_command(SPECIFY_DMA, command);
        run_dma(
            fdc,
            timing,
            &mut medium(Some(image), &mut drives),
            start,
            terminal_count_after,
            |_| 0x5A,
        )
    }

    /// Returns the patterned disk with the deleted flag and the status byte
    /// of one slot of track 0 replaced.
    fn disk_with_sector(slot: usize, deleted: u8, status: u8) -> FloppyImage {
        let mut image = patterned_disk();
        let sector = image.sector_at_index_mut(0, slot).unwrap();
        sector.deleted = deleted;
        sector.status = status;
        image
    }

    /// Returns a 2HD disk with the given sectors on track 0, recorded in MFM.
    fn track_disk(sectors: &[(u8, u8, Vec<u8>)]) -> FloppyImage {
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
            let run = run_command(&image, TIMING, &command, Some(256));
            let case = format!("opcode {opcode:#04X} record {record:#04X}");
            let expected = byte.map_or(Vec::new(), |byte| vec![byte; 256]);
            assert_eq!(run.bytes_read, expected, "{case}");
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], status, "{case}");
        }

        // The second sector of READ DIAGNOSTIC is the listed one, also when a
        // special read matches the incremented R.
        let command = [READ_DIAGNOSTIC, 0x00, 0, 0, 0xF6, 3, 2, 0x35, 0xFF];
        let run = run_command(&image, TIMING, &command, None);
        assert_eq!(run.bytes_read.len(), 2 * 1024);
        assert_eq!(run.bytes_read[0], 0xC6);
        assert_eq!(run.bytes_read[1024], 0xA5);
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
                TIMING,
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
        let run = run_command(
            &image,
            TIMING,
            &[0x46, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            None,
        );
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
        let run = run_command(
            &image,
            TIMING,
            &[0x66, 0x00, 0, 0, 1, 3, 1, 0x35, 0xFF],
            None,
        );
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
                TIMING,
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
        let run = run_command(
            &image,
            TIMING,
            &[0x46, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            Some(100),
        );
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
            sequencer.start(0, MediaDensity::High);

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

    /// The track has the deleted records 0 to 255. A step of 2 from record 2
    /// never reaches the odd EOT.
    #[test]
    fn fixed_delay_scan_of_only_skipped_sectors_ends_with_an_error() {
        let sectors: Vec<(u8, u8, Vec<u8>)> =
            (0..=u8::MAX).map(|record| (record, 3, vec![0])).collect();
        let mut image = track_disk(&sectors);
        for slot in 0..sectors.len() {
            image.sector_at_index_mut(0, slot).unwrap().deleted = D88_DELETED_MARK;
        }
        let run = run_command(
            &image,
            SequencerTiming::fixed_delay(10, 20),
            &[0x71, 0x00, 0, 0, 2, 3, 5, 0x35, 2],
            None,
        );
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
            TIMING,
            &[0x46, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read, slot_bytes(1));

        let run = run_command(&image, TIMING, &[0x4A, 0x00], None);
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
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            let run = run_command(&image, timing, &[0x4A, 0x00], None);
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0x40, ST1_DATA_ERROR, 0x00, 0, 0, 1, 3]
            );
        }
    }

    #[test]
    fn write_deleted_data_stores_a_deleted_mark() {
        let image = patterned_disk();
        for (opcode, deleted_mark) in [(0x45, false), (0x49, true)] {
            let run = run_command(
                &image,
                TIMING,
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
            TIMING,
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
            TIMING,
            &[0x4C, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        let mut fdc = run.fdc;
        assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 1, 0, 1, 3]);
    }

    #[test]
    fn write_to_an_id_with_a_crc_error_ends_with_data_error() {
        let image = disk_with_sector(1, 0x00, D88_STATUS_ID_CRC_ERROR);
        let run = run_command(
            &image,
            TIMING,
            &[0x45, 0x00, 0, 0, 2, 3, 2, 0x35, 0xFF],
            None,
        );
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
            TIMING,
            &[0x46, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
            after_slot_1,
        );
        assert_eq!(run.bytes_read, slot_bytes(4));

        let run = run_command_at(
            &image,
            TIMING,
            &[0x45, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
            after_slot_1,
        );
        assert_eq!(run.stored[0].slot, 4);

        let run = run_command(
            &image,
            TIMING,
            &[0x46, 0x00, 0, 0, 2, 3, 8, 0x35, 0xFF],
            Some(SECTOR_BYTES),
        );
        assert_eq!(run.bytes_read, slot_bytes(1));
    }

    #[test]
    fn size_code_other_than_the_id_finds_no_sector() {
        let image = patterned_disk();
        let run = run_command(
            &image,
            TIMING,
            &[0x46, 0x00, 0, 0, 1, 2, 8, 0x35, 0xFF],
            None,
        );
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
            TIMING,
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
            TIMING,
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
        let run = run_command(
            &image,
            TIMING,
            &[0x46, 0x00, 0, 0, 1, 0, 1, 0x35, 0x40],
            None,
        );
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
            TIMING,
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
        let run = run_command(
            &image,
            TIMING,
            &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            None,
        );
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
        let run = run_command(
            &image,
            TIMING,
            &[0x42, 0x00, 0, 0, 1, 2, 3, 0x35, 0xFF],
            None,
        );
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

    #[test]
    fn read_diagnostic_ends_at_a_terminal_count() {
        let image = patterned_disk();
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            let run = run_command(
                &image,
                timing,
                &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
                Some(2 * SECTOR_BYTES),
            );
            assert_eq!(run.bytes_read, [slot_bytes(0), slot_bytes(1)].concat());
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc), [0x00, 0x00, 0x00, 0, 0, 3, 3]);
        }
    }

    #[test]
    fn fixed_delay_read_diagnostic_reads_the_sectors_in_recording_order() {
        let image = patterned_disk();
        let run = run_command(
            &image,
            SequencerTiming::fixed_delay(64_000, 64_000),
            &[0x42, 0x00, 0, 0, 1, 3, 10, 0x35, 0xFF],
            None,
        );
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
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            let run = run_command(
                &image,
                timing,
                &[0x42, 0x00, 0, 0, 1, 1, 5, 0x1B, 0xFF],
                None,
            );
            let expected: Vec<u8> = (1..=5).flat_map(|record| [record; 256]).collect();
            assert_eq!(run.bytes_read, expected);
            let mut fdc = run.fdc;
            assert_eq!(
                result_bytes(&mut fdc),
                [0x40, ST1_END_OF_CYLINDER, 0x00, 0, 0, 5, 1]
            );
        }
    }

    #[test]
    fn read_diagnostic_without_a_readable_id_ends_at_the_second_index() {
        let mut image = patterned_disk();
        for slot in 0..8 {
            image.sector_at_index_mut(0, slot).unwrap().status = D88_STATUS_NO_ID_ADDRESS_MARK;
        }
        let run = run_command(
            &image,
            TIMING,
            &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            None,
        );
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
        let run = run_command(
            &image,
            TIMING,
            &[0x42, 0x00, 0, 0, 1, 3, 8, 0x35, 0xFF],
            None,
        );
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
            for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
                let mut drives = drives();
                let mut medium = medium(Some(&image), &mut drives);
                let mut fdc = specified_controller(SPECIFY_DMA);
                let mut start = 0;
                for &record in &records {
                    fdc.write_data(opcode);
                    fdc.write_data(0x00);
                    let run = run_dma(fdc, timing, &mut medium, start, None, |_| 0);
                    start = run.interrupt;
                    fdc = run.fdc;
                    assert_eq!(result_bytes(&mut fdc), [0, 0, 0, 0, 0, record, size_code]);
                }
                if timing == TIMING {
                    assert!(start > DRIVE.high_density_revolution_nanoseconds);
                    assert!(start < 3 * DRIVE.high_density_revolution_nanoseconds);
                }
            }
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
                TIMING,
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
            let run = run_command(image, TIMING, &command, None);
            assert!(run.bytes_read.is_empty());
            let mut fdc = run.fdc;
            assert_eq!(result_bytes(&mut fdc)[..3], [0x40, expected_st1, 0x00]);
        }
    }

    #[test]
    fn equal_ids_in_both_modes_answer_the_command_of_their_mode() {
        let image = build_mode_track(&[(false, 1, 1, 0xF1), (true, 1, 1, 0x31), (true, 2, 1, 0)]);
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            for (mode, slot, fill) in [(0x00, 0, 0xF1), (0x40, 1, 0x31)] {
                let read = [mode | 0x06, 0, 0, 0, 1, 1, 2, 0x1B, 0xFF];
                let run = run_command(&image, timing, &read, Some(256));
                assert_eq!(run.bytes_read, [fill; 256]);

                let write = [mode | 0x05, 0, 0, 0, 1, 1, 2, 0x1B, 0xFF];
                let run = run_command(&image, timing, &write, Some(256));
                assert_eq!(run.stored.len(), 1);
                assert_eq!(run.stored[0].slot, slot);

                let scan = [mode | 0x11, 0, 0, 0, 1, 1, 1, 0x1B, 1];
                let mut drives = drives();
                let run = run_dma(
                    controller_with_command(SPECIFY_DMA, &scan),
                    timing,
                    &mut medium(Some(&image), &mut drives),
                    0,
                    None,
                    |_| fill,
                );
                let mut fdc = run.fdc;
                assert_eq!(result_bytes(&mut fdc)[..3], [0x00, 0x00, 0x08]);
            }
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
        let run = run_command(&image, TIMING, &command, None);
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
        for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
            for (opcode, first_record, size_code) in [(0x42, 2, 3), (0x02, 0x21, 0)] {
                let length = SECTOR_LENGTH_UNIT << size_code;
                let command = [opcode, 0, 0, 0, first_record, size_code, 2, 0x1B, 0x80];
                let run = run_command(&image, timing, &command, None);
                let expected = [vec![first_record; length], vec![first_record + 1; length]];
                assert_eq!(run.bytes_read, expected.concat());
                let mut fdc = run.fdc;
                assert_eq!(result_bytes(&mut fdc)[..3], [0x40, ST1_END_OF_CYLINDER, 0]);
            }
        }
    }

    #[test]
    fn neighbor_track_is_searched_only_for_an_id_missing_in_both_modes() {
        let neighbor: &[ModeSector] = &[(true, 1, 1, 0x32)];
        let cases: [(&[ModeSector], Option<u8>); 3] = [
            (&[(false, 1, 1, 0xF1)], Some(ST1_MISSING_ADDRESS_MARK)),
            (
                &[(false, 1, 1, 0xF1), (true, 5, 1, 0x35)],
                Some(ST1_NO_DATA),
            ),
            (&[(false, 2, 1, 0xF2), (true, 5, 1, 0x35)], None),
        ];
        for (under_the_head, expected_st1) in cases {
            let image = build_mode_tracks(&[under_the_head, &[], neighbor]);
            for timing in [TIMING, SequencerTiming::fixed_delay(64_000, 64_000)] {
                for opcode in [0x46, 0x45] {
                    let command = [opcode, 0, 0, 0, 1, 1, 1, 0x1B, 0xFF];
                    let run = run_command(&image, timing, &command, Some(256));
                    let found = expected_st1.is_none();
                    let read = if found && opcode == 0x46 { 256 } else { 0 };
                    assert_eq!(run.bytes_read, vec![0x32; read]);
                    let stored = usize::from(found && opcode == 0x45);
                    assert_eq!(run.stored.len(), stored);
                    let mut fdc = run.fdc;
                    let result = result_bytes(&mut fdc);
                    match expected_st1 {
                        Some(st1) => assert_eq!(result[..3], [0x40, st1, 0x00]),
                        None => assert_eq!(result[..3], [0x00, 0x00, 0x00]),
                    }
                }
            }
        }
    }
}
