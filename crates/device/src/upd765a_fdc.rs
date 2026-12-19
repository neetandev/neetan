//! uPD765-compatible floppy disk controllers.
//!
//! The shared command engine is specialized at compile time for a standard
//! uPD765A, the X68000 uPD72065, or the IBM PC/AT front end. Platform-specific
//! registers and behavior live in the same type.
//!
//! The FDC communicates with the bus via [`FdcAction`] return values
//! from [`Upd765aFdc::write_data`]. The bus is responsible for disk
//! image lookups, DMA transfers, and scheduling interrupts.

mod at;
mod missing_sector;
mod sector_outcome;
pub mod sequencer;
mod x68k;

use std::{
    ops::{Deref, DerefMut},
    path::PathBuf,
};

use at::{AT_DRIVE_COUNT, AT_DRIVES_READY_MASK};
pub use at::{DorEffect, FdcDataRate};
use common::{DriveAccessFlag, warn};
pub use missing_sector::missing_sector_status;
pub use sector_outcome::{SectorCommand, SectorOutcome, find_sector_outcome, sector_outcome};

use crate::{
    floppy::{
        FloppyImage, MountedFloppy,
        d88::{D88MediaType, D88Sector},
    },
    floppy_drive::FloppyDrive,
    floppy_presence::{FloppyPresence, PresenceEdges},
};

/// Standard uPD765A platform selector for [`Upd765aFdc`].
pub const UPD765_PLATFORM_STANDARD: u8 = 0;
/// Sharp X68000 uPD72065 platform selector for [`Upd765aFdc`].
pub const UPD765_PLATFORM_X68K: u8 = 1;
/// IBM PC/AT ISA platform selector for [`Upd765aFdc`].
pub const UPD765_PLATFORM_ISA_AT: u8 = 2;

save_state::runtime_state! {
/// Authoritative state of a platform-specialized uPD765 controller.
#[derive(Clone)]
pub struct Upd765aMountedState {
    electronics: Upd765aFdcState,
    dor: u8,
    rate: u8,
    disk_change: [bool; AT_DRIVE_COUNT],
    reset_held: bool,
    standby: bool,
    presence: FloppyPresence,
    media: save_state::MediaManifest,
}}

type StandardUpd765aFdc = Upd765aFdc<UPD765_PLATFORM_STANDARD>;
#[cfg(test)]
type X68kUpd765aFdc = Upd765aFdc<UPD765_PLATFORM_X68K>;

save_state::runtime_state_enum! {
/// FDC command processing phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdcPhase {
    /// Waiting for a command byte.
    Idle = 0,
    /// Collecting parameter bytes for the current command.
    Command = 1,
    /// Executing a data transfer command (bus handles the transfer).
    Execution = 2,
    /// Returning result bytes to the host.
    Result = 3,
}}

/// Target of a head positioning command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekTarget {
    /// SEEK to a cylinder.
    Cylinder(u8),
    /// RECALIBRATE to the cylinder of the Track 0 signal.
    TrackZero,
}

/// Actions the bus must take after an FDC write_data call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdcAction {
    /// No bus action needed.
    None,
    /// Start SEEK or RECALIBRATE on a drive. The drive shows busy in the main
    /// status register until SENSE INTERRUPT STATUS takes its Seek End status.
    StartSeek {
        /// Drive of the command.
        drive: usize,
        /// Target of the command.
        target: SeekTarget,
    },
    /// Start a READ DATA transfer: bus should look up sector and DMA.
    StartReadData,
    /// Start a READ ID: bus should provide sector ID at current rotation.
    StartReadId,
    /// Start a WRITE DATA transfer: bus should DMA from memory and write to disk.
    StartWriteData,
    /// Start a FORMAT TRACK (WRITE ID) transfer: bus should read CHRN from DMA and format.
    StartFormatTrack,
    /// Start a SCAN transfer: bus should arm sectors and compare host data.
    StartScan,
    /// Raise the interrupt for a ready line change that the ready polling
    /// reported.
    ReadyChangeInterrupt,
}

save_state::runtime_state_enum! {
/// The active FDC command during execution phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdcCommand {
    /// No active command.
    None = 0,
    /// READ DATA (0x06) or READ DELETED DATA (0x0C).
    ReadData = 1,
    /// READ ID (0x0A).
    ReadId = 2,
    /// WRITE DATA (0x05) or WRITE DELETED DATA (0x09).
    WriteData = 3,
    /// FORMAT TRACK / WRITE ID (0x0D).
    FormatTrack = 4,
    /// SCAN EQUAL (0x11), SCAN LOW OR EQUAL (0x19), or SCAN HIGH OR EQUAL (0x1D).
    Scan = 5,
}}

save_state::runtime_state! {
/// Authoritative uPD765A FDC state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upd765aFdcState {
    /// Current command processing phase.
    pub phase: FdcPhase,
    /// Main status register (MSR).
    pub status: u8,
    /// External circuit control register.
    pub control: u8,
    /// Previous control register value (for edge detection).
    pub prev_control: u8,
    /// Current command byte (full byte, including flags).
    pub command_byte: u8,
    /// Current command index (low 5 bits).
    pub command: u8,
    /// Active command type during execution.
    pub active_command: FdcCommand,
    /// Parameter buffer.
    pub params: [u8; 9],
    /// Number of parameter bytes expected for current command.
    pub params_expected: u8,
    /// Number of parameter bytes received so far.
    pub params_received: u8,
    /// Result buffer.
    pub result: [u8; 7],
    /// Number of valid result bytes.
    pub result_count: u8,
    /// Current read index into result buffer.
    pub result_index: u8,
    /// Pending ST0 per drive (set by Recalibrate/Seek, consumed by Sense Interrupt Status).
    pub drive_st0: [u8; 4],
    /// Seek statuses completed while another command was busy.
    pub drive_st0_waiting: [u8; 4],
    /// Current cylinder (track) per drive.
    pub drive_cylinder: [u8; 4],
    /// Interrupt pending - set when a command completes and needs to notify the CPU.
    pub interrupt_pending: bool,
    /// Whether a SENSE INTERRUPT STATUS result is being drained.
    pub sense_interrupt_result: bool,
    /// MT (Multi-Track) flag from command byte.
    pub mt: bool,
    /// MF (MFM Mode) flag from command byte.
    pub mf: bool,
    /// SK (Skip Deleted) flag from command byte.
    pub sk: bool,
    /// Cylinder from command parameters.
    pub c: u8,
    /// Head from command parameters.
    pub h: u8,
    /// Record (sector number) from command parameters.
    pub r: u8,
    /// Size code from command parameters (sector size = 128 << n).
    pub n: u8,
    /// End of track (last sector number to process).
    pub eot: u8,
    /// Gap length.
    pub gpl: u8,
    /// Data length (used when N=0).
    pub dtl: u8,
    /// Head/drive select byte. A data command sets it from params[0], and a
    /// multi-track transfer sets the head bit when it goes on with side 1.
    pub hd_us: u8,
    /// Head/drive select byte of the last processed sector, which ST0 reports
    /// after a normal termination.
    pub sector_hd_us: u8,
    /// Current rotational sector counter for READ ID.
    pub crcn: u8,
    /// Specify SRT (Step Rate Time).
    pub srt: u8,
    /// Specify HUT (Head Unload Time).
    pub hut: u8,
    /// Specify HLT (Head Load Time).
    pub hlt: u8,
    /// Specify ND (Non-DMA mode).
    pub nd: bool,
    /// Terminal count - set by the bus when DMA TC fires during a data transfer.
    pub tc: bool,
    /// Bitmask of equipped drives (bit per drive 0-3).
    pub drive_equipped: u8,
    /// Bitmask of drives that have a disk inserted (bit per drive 0-3).
    pub drive_has_disk: u8,
    /// Bitmask of drives that have a write-protected disk (bit per drive 0-3).
    pub drive_write_protected: u8,
    /// Drive ready lines watched by the ready polling (bit per drive 0-3).
    pub drive_ready_line: u8,
    /// Track 0 signals of the drives (bit per drive 0-3), which SENSE DRIVE
    /// STATUS reports.
    pub track_zero_lines: u8,
    /// Ready level of each drive as the ready polling last reported it (bit per
    /// drive 0-3).
    pub drive_ready_reported: u8,
    /// Whether the ready polling waits for the first polling after a reset.
    pub ready_polling_held: bool,
    /// Non-DMA (PIO) execution-phase data FIFO (one sector at a time). Unused on
    /// the DMA path; only touched while `exec_pio` is set.
    pub exec_buf: Vec<u8>,
    /// Next byte to serve (read) or accept (write) in `exec_buf`.
    pub exec_index: usize,
    /// Valid byte count in `exec_buf` for the current sector.
    pub exec_len: usize,
    /// PIO transfer direction: true = FDC->host (read), false = host->FDC (write).
    pub exec_reading: bool,
    /// True while a non-DMA (PIO) byte transfer is armed.
    pub exec_pio: bool,
    /// True while a DMA-paced execution-phase byte transfer is armed.
    pub exec_dma: bool,
    /// Whether the current SCAN sector still satisfies its condition.
    pub scan_condition_held: bool,
    /// Whether all compared bytes of the current SCAN sector are equal.
    pub scan_bytes_equal: bool,
    /// Handling of the current sector by the active data command.
    pub sector_outcome: SectorOutcome,
    /// Whether the active command skipped a sector because of its data address
    /// mark. ST2 reports it as Control Mark.
    pub mark_skipped: bool,
    /// Last byte that passed through the data register in either direction.
    pub data_latch: u8,
}}

impl Upd765aFdcState {
    /// Validates command, result, and execution buffer positions.
    pub fn validate_runtime_state(&self) -> Result<(), save_state::StateValidationError> {
        if self.params_received > self.params_expected
            || self.params_expected > self.params.len() as u8
            || self.result_index > self.result_count
            || self.result_count > self.result.len() as u8
            || self.exec_index > self.exec_len
            || self.exec_len > self.exec_buf.len()
        {
            return Err(save_state::StateValidationError::new(
                "floppy controller buffer position is invalid",
            ));
        }
        Ok(())
    }
}

/// uPD765-compatible FDC specialized for a host platform.
pub struct Upd765aFdc<const PLATFORM: u8> {
    /// Embedded state for save/restore.
    pub state: Upd765aFdcState,
    drives: [Option<MountedFloppy>; AT_DRIVE_COUNT],
    dor: u8,
    rate: FdcDataRate,
    disk_change: [bool; AT_DRIVE_COUNT],
    reset_held: bool,
    warned_non_dma: bool,
    standby: bool,
    /// Presence of the disks in the AT drives.
    presence: FloppyPresence,
    /// Sticky flag of a sector data transfer on any drive, recorded by the AT
    /// sector read, write and format accessors.
    access: DriveAccessFlag,
}

impl<const PLATFORM: u8> Deref for Upd765aFdc<PLATFORM> {
    type Target = Upd765aFdcState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl<const PLATFORM: u8> DerefMut for Upd765aFdc<PLATFORM> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl<const PLATFORM: u8> Default for Upd765aFdc<PLATFORM> {
    fn default() -> Self {
        Self::new()
    }
}

/// MSR bit 7: RQM (Request for Master) - host may transfer data.
pub const MSR_RQM: u8 = 0x80;

/// MSR bit 6: DIO (Data Input/Output) - 1 = FDC->host (result), 0 = host->FDC (command/params).
pub const MSR_DIO: u8 = 0x40;

/// MSR bit 5: EXM/NDM (Execution Mode) - set during a non-DMA data transfer so
/// the host polls this bit to know a data byte is due.
const MSR_EXM: u8 = 0x20;

/// MSR bit 4: CB (Controller Busy) - command in progress.
const MSR_CB: u8 = 0x10;

/// MSR bits 3-0: D3B-D0B (Drive Busy) - per-drive seek-in-progress flags.
const MSR_DB: u8 = 0x0F;

/// ST0 bits 7-6: IC (Interrupt Code) - 01 = abnormal termination.
pub const ST0_ABNORMAL_TERMINATION: u8 = 0x40;

/// ST0 bits 7-6: IC (Interrupt Code) - 10 = invalid command.
pub const ST0_INVALID_COMMAND: u8 = 0x80;

/// ST0 bit 5: SE (Seek End) - seek or recalibrate completed.
pub const ST0_SEEK_END: u8 = 0x20;

/// ST0 bit 4: EC (Equipment Check) - track 0 was not reached within the
/// recalibrate step limit, or a fault signal was received from the drive.
pub const ST0_EQUIPMENT_CHECK: u8 = 0x10;

/// ST0 bit 3: NR (Not Ready) - drive not ready.
pub const ST0_NOT_READY: u8 = 0x08;

/// ST0 bit 2: HD (head address) - the head selected at the interrupt.
pub const ST0_HEAD_ADDRESS: u8 = 0x04;

/// ST0 bits 7-6: IC (Interrupt Code) - 11 = abnormal termination caused by the
/// drive ready line changing state (the uPD765A polls each drive's ready line
/// while idle and raises an interrupt on any transition).
pub const ST0_READY_LINE_CHANGED: u8 = 0xC0;

/// ST1 bit 0: MA (Missing Address Mark) - address mark not found.
pub const ST1_MISSING_ADDRESS_MARK: u8 = 0x01;

/// ST1 bit 1: NW (Not Writable) - write-protected disk.
pub const ST1_NOT_WRITABLE: u8 = 0x02;

/// ST1 bit 2: ND (No Data) - the requested sector could not be found.
pub const ST1_NO_DATA: u8 = 0x04;

/// ST1 bit 7: EN (End of Cylinder) - the transfer reached EOT without a
/// terminal count.
pub const ST1_END_OF_CYLINDER: u8 = 0x80;

/// ST1 bit 4: OR (Overrun) - the host did not service a data byte before the
/// next byte cell.
pub const ST1_OVERRUN: u8 = 0x10;

/// ST1 bit 5: DE (Data Error) - CRC error in the ID or data field.
pub const ST1_DATA_ERROR: u8 = 0x20;

/// Bytes of an MFM track from the end of a data field to the end of the next
/// ID field: the data CRC, the gap 3 of a 256-byte format, the sync bytes, the
/// ID address mark, the ID and its CRC.
pub const SECTOR_ID_DISTANCE_BYTES: u64 = 2 + 54 + 12 + 4 + 4 + 2;

/// ST2 bit 0: MD (Missing Address Mark in Data Field).
pub const ST2_MISSING_DATA_ADDRESS_MARK: u8 = 0x01;

/// ST2 bit 1: BC (Bad Cylinder) - an ID read during the search holds cylinder
/// FFh.
pub const ST2_BAD_CYLINDER: u8 = 0x02;

/// ST2 bit 4: WC (Wrong Cylinder) - an ID read during the search holds another
/// cylinder.
pub const ST2_WRONG_CYLINDER: u8 = 0x10;

/// ST2 bit 2: SN (Scan Not Satisfied) - no sector satisfied the SCAN condition.
pub const ST2_SCAN_NOT_SATISFIED: u8 = 0x04;

/// ST2 bit 3: SH (Scan Equal Hit) - a SCAN EQUAL condition was satisfied.
pub const ST2_SCAN_EQUAL_HIT: u8 = 0x08;

/// ST2 bit 5: DD (Data Error in Data Field) - CRC error in the data field.
pub const ST2_DATA_ERROR: u8 = 0x20;

/// ST2 bit 6: CM (Control Mark) - a deleted-data address mark was encountered
/// while the command expected a normal one (or vice versa).
pub const ST2_CONTROL_MARK: u8 = 0x40;

/// ST3 bit 5: RY (Ready) - drive is ready.
const ST3_READY: u8 = 0x20;

/// ST3 bit 4: T0 (Track 0) - head is at track 0.
const ST3_TRACK_0: u8 = 0x10;

/// ST3 bit 6: WP (Write Protected) - disk is write-protected.
const ST3_WRITE_PROTECT: u8 = 0x40;

/// ST3 bit 3: TS (Two Side) - drive is double-sided.
const ST3_TWO_SIDE: u8 = 0x08;

/// Command byte bit 7: MT (Multi-Track) flag.
const CMD_FLAG_MT: u8 = 0x80;

/// Command byte bit 6: MF (MFM Mode) flag.
const CMD_FLAG_MF: u8 = 0x40;

/// Command byte bit 5: SK (Skip Deleted Data) flag.
const CMD_FLAG_SK: u8 = 0x20;

/// Mask for command index (low 5 bits of command byte).
const CMD_INDEX_MASK: u8 = 0x1F;

/// READ DIAGNOSTIC command index.
pub const CMD_READ_DIAGNOSTIC: u8 = 0x02;

/// SPECIFY command index.
const CMD_SPECIFY: u8 = 0x03;

/// SENSE DRIVE STATUS command index.
const CMD_SENSE_DRIVE_STATUS: u8 = 0x04;

/// WRITE DATA command index.
const CMD_WRITE_DATA: u8 = 0x05;

/// READ DATA command index.
pub const CMD_READ_DATA: u8 = 0x06;

/// RECALIBRATE command index.
const CMD_RECALIBRATE: u8 = 0x07;

/// SENSE INTERRUPT STATUS command index.
const CMD_SENSE_INTERRUPT_STATUS: u8 = 0x08;

/// WRITE DELETED DATA command index.
const CMD_WRITE_DELETED_DATA: u8 = 0x09;

/// READ ID command index.
const CMD_READ_ID: u8 = 0x0A;

/// READ DELETED DATA command index.
const CMD_READ_DELETED_DATA: u8 = 0x0C;

/// WRITE ID (FORMAT TRACK) command index.
const CMD_WRITE_ID: u8 = 0x0D;

/// SEEK command index.
const CMD_SEEK: u8 = 0x0F;

/// SCAN EQUAL command index.
const CMD_SCAN_EQUAL: u8 = 0x11;

/// SCAN LOW OR EQUAL command index.
const CMD_SCAN_LOW_OR_EQUAL: u8 = 0x19;

/// SCAN HIGH OR EQUAL command index.
const CMD_SCAN_HIGH_OR_EQUAL: u8 = 0x1D;

/// Mask for drive number (US bits 1-0) from HD/US parameter byte.
const HD_US_DRIVE_MASK: u8 = 0x03;

/// Head select bit (HD) of the HD/US parameter byte.
const HD_US_HEAD_BIT: u8 = 0x04;

/// Mask for the head and the drive number from HD/US parameter byte.
const HD_US_MASK: u8 = HD_US_HEAD_BIT | HD_US_DRIVE_MASK;

/// Mask for head select (HD bit 2) from HD/US parameter byte.
const HD_US_HEAD_SHIFT: u8 = 2;

/// Mask of the head select bit after the shift.
const HD_US_HEAD_MASK: u8 = 0x01;

/// Control register bit 7: RST (Reset) - triggers FDC reset on rising edge.
/// Ref: undoc98 `io_fdd.txt`
const CTRL_RESET: u8 = 0x80;

/// Control register bit 6: FRY (Forced Ready) - force drive ready signal active.
/// Ref: undoc98 `io_fdd.txt`
const CTRL_FORCED_READY: u8 = 0x40;

/// Default drive equipment bitmask: 2 built-in drives equipped (bits 0-1).
const DEFAULT_DRIVE_EQUIPPED: u8 = 0x03;

/// Parameter count per command index (low 5 bits of command byte).
const CMD_PARAMS: [u8; 32] = [
    0, 0, 8, 2, 1, 8, 8, 1, 0, 8, 1, 0, 8, 5, 0, 2, 0, 8, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 8, 0, 0,
];

impl<const PLATFORM: u8> Upd765aFdc<PLATFORM> {
    /// Creates a new FDC in idle state with RQM set.
    /// 2 built-in drives (0 and 1) are equipped by default.
    pub fn new() -> Self {
        assert!(
            matches!(
                PLATFORM,
                UPD765_PLATFORM_STANDARD | UPD765_PLATFORM_X68K | UPD765_PLATFORM_ISA_AT
            ),
            "unsupported uPD765 platform"
        );
        Self {
            state: Upd765aFdcState {
                phase: FdcPhase::Idle,
                status: MSR_RQM,
                control: 0,
                prev_control: 0,
                command_byte: 0,
                command: 0,
                active_command: FdcCommand::None,
                params: [0; 9],
                params_expected: 0,
                params_received: 0,
                result: [0; 7],
                result_count: 0,
                result_index: 0,
                drive_st0: [0; 4],
                drive_st0_waiting: [0; 4],
                drive_cylinder: [0; 4],
                interrupt_pending: false,
                sense_interrupt_result: false,
                mt: false,
                mf: false,
                sk: false,
                c: 0,
                h: 0,
                r: 0,
                n: 0,
                eot: 0,
                gpl: 0,
                dtl: 0,
                hd_us: 0,
                sector_hd_us: 0,
                crcn: 0,
                srt: 0,
                hut: 0,
                hlt: 0,
                nd: false,
                tc: false,
                drive_equipped: DEFAULT_DRIVE_EQUIPPED,
                drive_has_disk: if PLATFORM == UPD765_PLATFORM_ISA_AT {
                    AT_DRIVES_READY_MASK
                } else {
                    0
                },
                drive_write_protected: 0,
                drive_ready_line: 0,
                track_zero_lines: 0x0F,
                drive_ready_reported: 0,
                ready_polling_held: false,
                exec_buf: Vec::new(),
                exec_index: 0,
                exec_len: 0,
                exec_reading: false,
                exec_pio: false,
                exec_dma: false,
                scan_condition_held: false,
                sector_outcome: SectorOutcome::default(),
                mark_skipped: false,
                scan_bytes_equal: false,
                data_latch: 0,
            },
            drives: [None, None],
            dor: 0,
            rate: FdcDataRate::Rate250Kbps,
            disk_change: [false; AT_DRIVE_COUNT],
            reset_held: PLATFORM == UPD765_PLATFORM_ISA_AT,
            warned_non_dma: false,
            standby: false,
            presence: FloppyPresence::new(),
            access: DriveAccessFlag::new(),
        }
    }

    /// Captures controller electronics, AT glue, and mounted media bindings.
    pub fn capture_mounted_state(
        &self,
    ) -> Result<Upd765aMountedState, save_state::StateValidationError> {
        Ok(Upd765aMountedState {
            electronics: self.state.clone(),
            dor: self.dor,
            rate: match self.rate {
                FdcDataRate::Rate500Kbps => 0,
                FdcDataRate::Rate300Kbps => 1,
                FdcDataRate::Rate250Kbps => 2,
                FdcDataRate::Rate1Mbps => 3,
            },
            disk_change: self.disk_change,
            reset_held: self.reset_held,
            standby: self.standby,
            presence: self.presence.clone(),
            media: self.mounted_media_manifest()?,
        })
    }

    /// Restores controller electronics and AT glue while retaining media
    /// contents. The presence state must match the mounted media.
    pub fn restore_mounted_state(
        &mut self,
        state: Upd765aMountedState,
    ) -> Result<(), save_state::StateValidationError> {
        state.electronics.validate_runtime_state()?;
        state
            .media
            .verify_current(&self.mounted_media_manifest()?)?;
        let mounted_mask = self
            .drives
            .iter()
            .enumerate()
            .filter(|(_, mounted)| mounted.is_some())
            .fold(0u8, |mask, (drive, _)| mask | (1u8 << drive));
        state.presence.validate(mounted_mask)?;
        let rate = match state.rate {
            0 => FdcDataRate::Rate500Kbps,
            1 => FdcDataRate::Rate300Kbps,
            2 => FdcDataRate::Rate250Kbps,
            3 => FdcDataRate::Rate1Mbps,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "floppy data rate is invalid",
                ));
            }
        };
        self.state = state.electronics;
        self.dor = state.dor;
        self.rate = rate;
        self.disk_change = state.disk_change;
        self.reset_held = state.reset_held;
        self.standby = state.standby;
        self.presence = state.presence;
        Ok(())
    }

    /// Returns stable identities for mounted floppy slots.
    pub fn mounted_media_manifest(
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

    /// Returns and clears the interrupt pending flag.
    pub fn take_interrupt_pending(&mut self) -> bool {
        std::mem::replace(&mut self.state.interrupt_pending, false)
    }

    /// Sets the ready line of a drive (media inserted or removed). The ready
    /// polling reports a new level with an ST0 of IC = 11, and NR when the
    /// drive is not ready. System software uses this to detect a disk swap.
    /// Returns whether the polling reported a change at once.
    pub fn signal_ready_line_change(&mut self, drive: usize, ready: bool) -> bool {
        if drive >= 4 {
            return false;
        }
        self.set_ready_line(drive, ready);
        self.poll_ready_lines()
    }

    /// Sets the ready line of a drive and takes its level as reported, without
    /// an interrupt. This is the state of a disk mounted before power-on.
    pub fn latch_ready_line(&mut self, drive: usize, ready: bool) {
        if drive >= 4 {
            return;
        }
        self.set_ready_line(drive, ready);
        let mask = 1u8 << drive;
        self.state.drive_ready_reported =
            (self.state.drive_ready_reported & !mask) | (self.state.drive_ready_line & mask);
    }

    fn set_ready_line(&mut self, drive: usize, ready: bool) {
        let mask = 1u8 << drive;
        if ready {
            self.state.drive_ready_line |= mask;
        } else {
            self.state.drive_ready_line &= !mask;
        }
    }

    /// Reports the ready lines whose level differs from the last reported level
    /// while the controller is idle. A drive gets a new status only after Sense
    /// Interrupt Status took its previous one. A removal followed by an
    /// insertion thus reports a not ready status first and a ready status after
    /// it. The forced ready signal (FRY) holds the RDY input of the controller
    /// active, so nothing is reported while it is set. Returns whether a change
    /// was reported.
    fn poll_ready_lines(&mut self) -> bool {
        if self.state.phase != FdcPhase::Idle
            || self.state.control & CTRL_FORCED_READY != 0
            || self.state.ready_polling_held
        {
            return false;
        }
        let mut reported = false;
        for drive in 0..self.state.drive_st0.len() {
            let mask = 1u8 << drive;
            let changed = (self.state.drive_ready_line ^ self.state.drive_ready_reported) & mask;
            if changed == 0
                || self.state.drive_equipped & mask == 0
                || self.state.drive_st0[drive] != 0
            {
                continue;
            }
            let not_ready = if self.state.drive_ready_line & mask != 0 {
                0
            } else {
                ST0_NOT_READY
            };
            self.state.drive_st0[drive] = ST0_READY_LINE_CHANGED | not_ready | (drive as u8);
            self.state.drive_ready_reported ^= mask;
            self.state.interrupt_pending = true;
            reported = true;
        }
        reported
    }

    /// Moves a drive's seek status into the busy-command waiting latch.
    pub fn defer_drive_status(&mut self, drive: usize) {
        self.state.drive_st0_waiting[drive] = self.state.drive_st0[drive];
        self.state.drive_st0[drive] = 0;
    }

    /// Reports whether a seek status is waiting for later delivery.
    pub fn has_waiting_drive_status(&self) -> bool {
        self.state
            .drive_st0_waiting
            .iter()
            .any(|&status| status != 0)
    }

    /// Promotes waiting seek statuses into SENSE INTERRUPT STATUS requests. A
    /// drive whose previous status is still pending keeps its waiting status.
    /// Returns whether a status was promoted.
    pub fn release_waiting_drive_statuses(&mut self) -> bool {
        let mut promoted = false;
        for drive in 0..self.state.drive_st0.len() {
            let waiting_status = self.state.drive_st0_waiting[drive];
            if waiting_status != 0 && self.state.drive_st0[drive] == 0 {
                self.state.drive_st0[drive] = waiting_status;
                self.state.drive_st0_waiting[drive] = 0;
                promoted = true;
            }
        }
        self.state.interrupt_pending = self.state.drive_st0.iter().any(|&status| status != 0);
        promoted
    }

    /// Sets the track 0 signal of a drive.
    pub fn set_track_zero_line(&mut self, drive: usize, at_track_zero: bool) {
        let mask = 1u8 << (drive & usize::from(HD_US_DRIVE_MASK));
        if at_track_zero {
            self.state.track_zero_lines |= mask;
        } else {
            self.state.track_zero_lines &= !mask;
        }
    }

    /// Sets the phase bits of the main status register. The drive busy bits
    /// of the seeks in progress keep their state.
    fn set_phase_status(&mut self, bits: u8) {
        self.state.status = (self.state.status & MSR_DB) | bits;
    }

    /// Reads the main status register (MSR).
    pub fn read_status(&self) -> u8 {
        self.state.status
    }

    /// Whether the forced-ready (FRY) control bit is asserted. When set, the
    /// drive presents as ready regardless of disk presence, so a data command
    /// on an empty drive fails on missing address marks rather than "not ready".
    pub fn forced_ready(&self) -> bool {
        self.state.control & CTRL_FORCED_READY != 0
    }

    /// Reads the data register (FIFO).
    pub fn read_data(&mut self) -> u8 {
        self.read_data_reporting().0
    }

    /// Reads the data register (FIFO). Also returns whether draining the result
    /// phase let the ready polling report a ready line change.
    pub fn read_data_reporting(&mut self) -> (u8, bool) {
        if PLATFORM == UPD765_PLATFORM_ISA_AT && self.reset_held {
            return (0xFF, false);
        }

        // DMA-paced execution-phase read: serve the next sector byte without
        // RQM gating; the external DMA controller paces the transfer.
        if self.state.phase == FdcPhase::Execution && self.state.exec_dma && self.state.exec_reading
        {
            self.note_sector_transfer();
            let value = self
                .state
                .exec_buf
                .get(self.state.exec_index)
                .copied()
                .unwrap_or(0xFF);
            if self.state.exec_index < self.state.exec_len {
                self.state.exec_index += 1;
            }
            self.state.data_latch = value;
            return (value, false);
        }

        // Non-DMA (PIO) execution-phase read: serve the next sector byte. RQM is
        // cleared until the bus releases the next byte via `pio_release_byte`.
        if self.state.phase == FdcPhase::Execution && self.state.exec_pio && self.state.exec_reading
        {
            if self.state.status & MSR_RQM == 0 {
                return (0xFF, false);
            }
            self.note_sector_transfer();
            let value = self
                .state
                .exec_buf
                .get(self.state.exec_index)
                .copied()
                .unwrap_or(0xFF);
            if self.state.exec_index < self.state.exec_len {
                self.state.exec_index += 1;
            }
            self.set_phase_status(MSR_DIO | MSR_EXM | MSR_CB);
            self.state.data_latch = value;
            return (value, false);
        }

        if self.state.phase != FdcPhase::Result {
            return (0xFF, false);
        }

        let index = self.state.result_index as usize;
        let value = self.state.result[index];
        self.state.result_index += 1;
        self.state.data_latch = value;

        if self.state.result_index >= self.state.result_count {
            self.state.phase = FdcPhase::Idle;
            self.set_phase_status(MSR_RQM);
            self.state.sense_interrupt_result = false;
            self.state.interrupt_pending = self.state.drive_st0.iter().any(|&status| status != 0);
            return (value, self.poll_ready_lines());
        }

        (value, false)
    }

    /// Writes the data register (command/parameter bytes).
    /// Returns an [`FdcAction`] indicating what the bus should do.
    pub fn write_data(&mut self, value: u8) -> FdcAction {
        if (PLATFORM == UPD765_PLATFORM_ISA_AT && self.reset_held)
            || (PLATFORM == UPD765_PLATFORM_X68K && self.standby)
        {
            return FdcAction::None;
        }

        self.state.data_latch = value;
        let action = match self.state.phase {
            FdcPhase::Idle => {
                self.state.interrupt_pending = false;
                let cmd_index = (value & CMD_INDEX_MASK) as usize;
                self.state.command_byte = value;
                self.state.command = value & CMD_INDEX_MASK;
                self.state.params_received = 0;
                self.state.params_expected = CMD_PARAMS[cmd_index];

                // Extract flags from high bits.
                self.state.mt = value & CMD_FLAG_MT != 0;
                self.state.mf = value & CMD_FLAG_MF != 0;
                self.state.sk = value & CMD_FLAG_SK != 0;

                if self.state.params_expected == 0 {
                    self.execute_command()
                } else {
                    self.state.phase = FdcPhase::Command;
                    self.set_phase_status(MSR_RQM | MSR_CB);
                    FdcAction::None
                }
            }
            FdcPhase::Command => {
                let index = self.state.params_received as usize;
                self.state.params[index] = value;
                self.state.params_received += 1;

                if self.state.params_received >= self.state.params_expected {
                    self.execute_command()
                } else {
                    FdcAction::None
                }
            }
            FdcPhase::Execution => {
                // Execution-phase write: accept (or, for SCAN, compare) the next
                // sector byte on either the PIO or the DMA-paced path.
                if (self.state.exec_pio || self.state.exec_dma) && !self.state.exec_reading {
                    if self.state.exec_index < self.state.exec_len {
                        self.note_sector_transfer();
                        if self.state.active_command == FdcCommand::Scan {
                            let disk_byte = self.state.exec_buf[self.state.exec_index];
                            self.compare_scan_byte(disk_byte, value);
                        } else {
                            self.state.exec_buf[self.state.exec_index] = value;
                        }
                        self.state.exec_index += 1;
                    }
                    if self.state.exec_pio {
                        self.set_phase_status(MSR_EXM | MSR_CB);
                    }
                }
                FdcAction::None
            }
            FdcPhase::Result => FdcAction::None,
        };
        if PLATFORM == UPD765_PLATFORM_ISA_AT
            && action != FdcAction::None
            && self.state.nd
            && !self.warned_non_dma
        {
            warn!("AT FDC: non-DMA mode requested; only the DMA path is implemented");
            self.warned_non_dma = true;
        }
        action
    }

    /// Returns whether the last control register write raised the reset
    /// signal.
    pub fn reset_asserted_by_control(&self) -> bool {
        self.state.control & CTRL_RESET != 0 && self.state.prev_control & CTRL_RESET == 0
    }

    /// Returns whether the last control register write released the reset
    /// signal.
    pub fn reset_released_by_control(&self) -> bool {
        self.state.control & CTRL_RESET == 0 && self.state.prev_control & CTRL_RESET != 0
    }

    /// Writes the external circuit control register.
    pub fn write_control(&mut self, value: u8) {
        self.state.prev_control = self.state.control;
        self.state.control = value;

        // Rising edge of RST bit triggers reset.
        if value & CTRL_RESET != 0 && self.state.prev_control & CTRL_RESET == 0 {
            self.reset();
        }
    }

    /// Called by the bus with READ ID result. Sets up result bytes.
    pub fn provide_read_id(&mut self, c: u8, h: u8, r: u8, n: u8) {
        self.state.c = c;
        self.state.h = h;
        self.state.r = r;
        self.state.n = n;
    }

    /// Called by the bus when DMA terminal count fires.
    pub fn signal_terminal_count(&mut self) {
        self.state.tc = true;
    }

    /// Begins a non-DMA (PIO) READ execution: loads one sector's bytes into the
    /// FIFO. RQM stays clear until the bus releases the first byte via
    /// [`Upd765aFdc::pio_release_byte`] (data-rate pacing).
    pub fn begin_pio_read(&mut self, sector: &[u8]) {
        self.state.exec_buf.clear();
        self.state.exec_buf.extend_from_slice(sector);
        self.state.exec_index = 0;
        self.state.exec_len = sector.len();
        self.state.exec_reading = true;
        self.state.exec_pio = true;
        self.state.phase = FdcPhase::Execution;
        self.set_phase_status(MSR_DIO | MSR_EXM | MSR_CB);
    }

    /// Begins a non-DMA (PIO) WRITE execution: arms the FIFO to accept `len`
    /// bytes. RQM stays clear until the bus releases the first byte slot.
    pub fn begin_pio_write(&mut self, len: usize) {
        self.state.exec_buf.clear();
        self.state.exec_buf.resize(len, 0);
        self.state.exec_index = 0;
        self.state.exec_len = len;
        self.state.exec_reading = false;
        self.state.exec_pio = true;
        self.state.phase = FdcPhase::Execution;
        self.set_phase_status(MSR_EXM | MSR_CB);
    }

    /// Releases the next PIO byte slot (sets RQM) when a data-rate DRQ tick fires.
    pub fn pio_release_byte(&mut self) {
        if self.state.phase != FdcPhase::Execution || !self.state.exec_pio {
            return;
        }
        if self.state.exec_index < self.state.exec_len {
            self.state.status |= MSR_RQM;
        }
    }

    /// Returns whether a non-DMA (PIO) byte transfer is currently armed.
    pub fn pio_active(&self) -> bool {
        self.state.exec_pio && self.state.phase == FdcPhase::Execution
    }

    /// Returns whether a non-DMA PIO byte is ready and asserting the FDC
    /// interrupt line.
    pub fn pio_byte_ready(&self) -> bool {
        self.pio_active() && self.state.status & MSR_RQM != 0
    }

    /// Returns whether the current PIO sector's FIFO is exhausted.
    pub fn pio_sector_done(&self) -> bool {
        self.state.exec_index >= self.state.exec_len
    }

    /// Returns the accumulated PIO write bytes for the current sector.
    pub fn take_pio_write_buf(&self) -> &[u8] {
        &self.state.exec_buf[..self.state.exec_len]
    }

    /// Begins a DMA-paced READ execution: loads one sector's bytes into the
    /// FIFO. The external DMA controller pulls them through the data register;
    /// the MSR keeps only CB set, without the non-DMA NDM/EXM semantics.
    pub fn begin_execution_read(&mut self, sector: &[u8]) {
        self.state.exec_buf.clear();
        self.state.exec_buf.extend_from_slice(sector);
        self.state.exec_index = 0;
        self.state.exec_len = sector.len();
        self.state.exec_reading = true;
        self.state.exec_dma = true;
        self.state.exec_pio = false;
        self.state.phase = FdcPhase::Execution;
        self.set_phase_status(MSR_CB);
    }

    /// Begins a DMA-paced WRITE execution: arms the FIFO to accept `len` bytes
    /// pushed through the data register by the external DMA controller.
    pub fn begin_execution_write(&mut self, len: usize) {
        self.state.exec_buf.clear();
        self.state.exec_buf.resize(len, 0);
        self.state.exec_index = 0;
        self.state.exec_len = len;
        self.state.exec_reading = false;
        self.state.exec_dma = true;
        self.state.exec_pio = false;
        self.state.phase = FdcPhase::Execution;
        self.set_phase_status(MSR_CB);
    }

    /// Begins a SCAN comparison for one sector: loads the recorded disk bytes
    /// and arms the FIFO so host bytes written to the data register are
    /// compared against them under the active SCAN condition. The comparison
    /// ends at the sector size N names. An empty sector never meets the
    /// condition.
    pub fn begin_scan_sector(&mut self, sector: &[u8]) {
        let sector_size = 128usize << self.state.n.min(7);
        let sector = &sector[..sector.len().min(sector_size)];
        self.state.exec_buf.clear();
        self.state.exec_buf.extend_from_slice(sector);
        self.state.exec_index = 0;
        self.state.exec_len = sector.len();
        self.state.exec_reading = false;
        self.state.exec_dma = true;
        self.state.exec_pio = false;
        self.state.scan_condition_held = !sector.is_empty();
        self.state.scan_bytes_equal = !sector.is_empty();
        self.state.phase = FdcPhase::Execution;
        self.set_phase_status(MSR_CB);
    }

    /// Returns whether a DMA-paced execution-phase byte transfer is armed.
    pub fn execution_active(&self) -> bool {
        self.state.exec_dma && self.state.phase == FdcPhase::Execution
    }

    /// Returns whether the current execution-phase sector FIFO is exhausted.
    pub fn execution_sector_done(&self) -> bool {
        self.state.exec_index >= self.state.exec_len
    }

    /// Returns the accumulated execution-phase write bytes for the current sector.
    pub fn execution_write_buf(&self) -> &[u8] {
        &self.state.exec_buf[..self.state.exec_len]
    }

    /// Returns whether the current SCAN sector satisfied its condition.
    pub fn scan_sector_satisfied(&self) -> bool {
        self.state.scan_condition_held
    }

    /// Returns the SCAN record step (1 = every sector, 2 = alternate sectors).
    pub fn scan_step(&self) -> u8 {
        if self.state.dtl & 0x03 == 2 { 2 } else { 1 }
    }

    /// Advances C/H/R past a compared SCAN sector without a hit. R advances by
    /// the scan step, also past EOT. The sector at EOT advances like a sector of
    /// the other data commands. Returns `true` when it ends the command.
    pub fn advance_scan_sector(&mut self) -> bool {
        if self.state.r == self.state.eot {
            return self.advance_sector();
        }
        self.note_sector_transfer();
        self.state.r = self.state.r.wrapping_add(self.scan_step());
        false
    }

    /// Returns whether a SCAN ends at the current sector: the sector meets the
    /// condition, its mark or its defect ends the command, or it is the last
    /// one.
    pub fn scan_ends_at_sector(&self) -> bool {
        (self.execution_sector_done() && self.scan_sector_satisfied())
            || self.state.sector_outcome.ends_command
            || self.at_last_sector()
    }

    /// Completes a SCAN with the verdict of the current sector. C/H/R keep the
    /// sector of a hit, of a partial comparison and of a mark or a defect that
    /// ends the command. They advance past any other completely compared sector.
    /// An error of the sector replaces the verdict.
    pub fn complete_scan(&mut self) {
        let outcome = self.state.sector_outcome;
        if outcome.abnormal {
            self.end_command_at_sector();
            return;
        }
        let sector_done = self.execution_sector_done();
        let verdict = if !sector_done || !self.scan_sector_satisfied() {
            ST2_SCAN_NOT_SATISFIED
        } else if self.state.scan_bytes_equal {
            ST2_SCAN_EQUAL_HIT
        } else {
            0
        };
        if outcome.ends_command {
            self.note_sector_transfer();
        } else if sector_done && !self.scan_sector_satisfied() {
            self.advance_scan_sector();
        }
        self.complete_success_with_status(outcome.st1, outcome.st2 | verdict);
    }

    /// Compares one SCAN byte pair under the active condition. A byte of 0xFF
    /// on either side masks the comparison and counts as equal.
    fn compare_scan_byte(&mut self, disk_byte: u8, host_byte: u8) {
        if disk_byte == 0xFF || host_byte == 0xFF {
            return;
        }
        let holds = match self.state.command {
            CMD_SCAN_EQUAL => disk_byte == host_byte,
            CMD_SCAN_LOW_OR_EQUAL => disk_byte <= host_byte,
            CMD_SCAN_HIGH_OR_EQUAL => disk_byte >= host_byte,
            _ => false,
        };
        self.state.scan_condition_held &= holds;
        self.state.scan_bytes_equal &= disk_byte == host_byte;
    }

    /// Completes a data command successfully, filling the 7-byte result buffer.
    pub fn complete_success(&mut self) {
        self.complete_success_with_status(0x00, 0x00);
    }

    /// Completes a data command with normal termination (IC=00) but with the
    /// given ST1/ST2 status bits set. Used for conditions the host inspects
    /// without the command failing, such as a deleted-data control mark.
    pub fn complete_success_with_status(&mut self, st1: u8, st2: u8) {
        // ST0: normal termination (IC=00), head, drive.
        self.state.result[0] = self.state.sector_hd_us & HD_US_MASK;
        self.state.result[1] = st1;
        self.state.result[2] = st2 | self.skipped_mark_status();
        self.state.result[3] = self.state.c;
        self.state.result[4] = self.state.h;
        self.state.result[5] = self.state.r;
        self.state.result[6] = self.state.n;
        self.state.interrupt_pending = true;
        self.enter_result(7);
    }

    /// Completes a data command with error, filling the 7-byte result buffer.
    /// `st0_extra`, `st1`, `st2` are OR'd into the corresponding status bytes.
    /// ST0 reports the selected head, the side on which the error occurred.
    pub fn complete_error(&mut self, st0_extra: u8, st1: u8, st2: u8) {
        // ST0: abnormal termination (IC=01) | extra flags | head/drive.
        self.state.result[0] =
            ST0_ABNORMAL_TERMINATION | st0_extra | (self.state.hd_us & HD_US_MASK);
        self.state.result[1] = st1;
        self.state.result[2] = st2 | self.skipped_mark_status();
        self.state.result[3] = self.state.c;
        self.state.result[4] = self.state.h;
        self.state.result[5] = self.state.r;
        self.state.result[6] = self.state.n;
        self.state.interrupt_pending = true;
        self.enter_result(7);
    }

    /// Returns the ST2 bits of the sectors the active command skipped.
    fn skipped_mark_status(&self) -> u8 {
        if self.state.mark_skipped {
            ST2_CONTROL_MARK
        } else {
            0
        }
    }

    /// Returns whether the current sector is the last one this command will
    /// transfer: the sector at EOT, on side 1 for a multi-track command. Lets
    /// the PIO read path terminate into the result phase the moment the final
    /// byte is consumed, mirroring the hardware.
    pub fn at_last_sector(&self) -> bool {
        if self.state.r != self.state.eot {
            return false;
        }
        !self.state.mt || self.selected_head() == 1
    }

    /// Records the selected head as the head of the last processed sector.
    pub fn note_sector_transfer(&mut self) {
        self.state.sector_hd_us = self.state.hd_us;
    }

    /// Ends a sector and advances C/H/R. At EOT a multi-track command on head 0
    /// goes on with head 1, and H gets its lowest bit complemented. C advances
    /// when EOT ends the command. Returns `true` in that case.
    pub fn advance_sector(&mut self) -> bool {
        self.note_sector_transfer();
        if self.state.r == self.state.eot {
            let command_ends = self.at_last_sector();
            self.state.r = 1;
            if self.state.mt {
                self.state.h ^= 1;
            }
            if command_ends {
                self.state.c = self.state.c.wrapping_add(1);
            } else {
                self.state.hd_us |= HD_US_HEAD_BIT;
            }
            return command_ends;
        }
        self.state.r = self.state.r.wrapping_add(1);
        false
    }

    /// Returns whether the head and C/H/R still name the first sector of the
    /// data command.
    pub fn at_first_sector(&self) -> bool {
        let state = &self.state;
        (state.hd_us ^ state.params[0]) & HD_US_MASK == 0
            && [state.c, state.h, state.r] == state.params[1..4]
    }

    /// Returns whether the current command is SPECIFY.
    pub fn is_specify(&self) -> bool {
        self.state.command == CMD_SPECIFY
    }

    /// Returns whether the current command is SENSE DRIVE STATUS or SENSE
    /// INTERRUPT STATUS.
    pub fn is_sense_command(&self) -> bool {
        self.state.command == CMD_SENSE_DRIVE_STATUS
            || self.state.command == CMD_SENSE_INTERRUPT_STATUS
    }

    /// Returns the drive number from the current command parameters.
    pub fn current_drive(&self) -> usize {
        (self.state.hd_us & HD_US_DRIVE_MASK) as usize
    }

    /// Whether the active read command is READ DIAGNOSTIC (READ TRACK), which
    /// transfers every sector of the track in physical order rather than the
    /// single sector named by C/H/R.
    pub fn is_read_track(&self) -> bool {
        self.state.command == CMD_READ_DIAGNOSTIC
    }

    /// Whether the active read command is READ DELETED DATA (it targets sectors
    /// recorded with a deleted-data address mark).
    pub fn is_read_deleted(&self) -> bool {
        self.state.command == CMD_READ_DELETED_DATA
    }

    /// Whether the active write command is WRITE DELETED DATA, which records
    /// a deleted data address mark.
    pub fn is_write_deleted(&self) -> bool {
        self.state.command == CMD_WRITE_DELETED_DATA
    }

    /// Returns the physical head the controller selects.
    pub fn selected_head(&self) -> u8 {
        (self.state.hd_us >> HD_US_HEAD_SHIFT) & HD_US_HEAD_MASK
    }

    /// Returns whether the RDY input of the controller is active for a drive:
    /// the drive is equipped and either holds a disk or the forced ready
    /// signal (FRY) is set.
    pub fn drive_ready(&self, drive: usize) -> bool {
        let mask = 1u8 << (drive & usize::from(HD_US_DRIVE_MASK));
        let equipped = self.state.drive_equipped & mask != 0;
        let has_disk = self.state.drive_has_disk & mask != 0;
        equipped && (self.state.control & CTRL_FORCED_READY != 0 || has_disk)
    }

    /// Returns the track index under the selected head (cylinder*2 + head).
    pub fn current_track_index(&self) -> usize {
        let cylinder = self.state.drive_cylinder[self.current_drive()] as usize;
        cylinder * 2 + usize::from(self.selected_head())
    }

    /// Resets the FDC to idle state.
    fn reset(&mut self) {
        self.state.phase = FdcPhase::Idle;
        self.state.status = MSR_RQM;
        self.state.command = 0;
        self.state.command_byte = 0;
        self.state.active_command = FdcCommand::None;
        self.state.params_received = 0;
        self.state.params_expected = 0;
        self.state.result_count = 0;
        self.state.result_index = 0;
        self.state.drive_st0 = [0; 4];
        self.state.drive_st0_waiting = [0; 4];
        self.state.drive_ready_reported = self.state.drive_ready_line;
        self.state.interrupt_pending = false;
        self.state.sense_interrupt_result = false;
        self.state.exec_pio = false;
        self.state.exec_dma = false;
        self.state.exec_index = 0;
        self.state.exec_len = 0;
        // Keep drive_cylinder - track positions survive reset.
    }

    fn execute_command(&mut self) -> FdcAction {
        match self.state.command {
            // Specify: store timing params, no result phase.
            CMD_SPECIFY => {
                self.state.srt = (self.state.params[0] >> 4) & 0x0F;
                self.state.hut = self.state.params[0] & 0x0F;
                self.state.hlt = (self.state.params[1] >> 1) & 0x7F;
                self.state.nd = self.state.params[1] & 0x01 != 0;
                self.state.phase = FdcPhase::Idle;
                self.set_phase_status(MSR_RQM);
                if self.poll_ready_lines() {
                    FdcAction::ReadyChangeInterrupt
                } else {
                    FdcAction::None
                }
            }

            // Sense Drive Status: return ST3.
            CMD_SENSE_DRIVE_STATUS => {
                let drive = (self.state.params[0] & HD_US_DRIVE_MASK) as usize;
                let track0 = if self.state.track_zero_lines & (1 << drive) != 0 {
                    ST3_TRACK_0
                } else {
                    0
                };
                let equipped = self.state.drive_equipped & (1 << drive) != 0;
                let ready = if self.drive_ready(drive) {
                    ST3_READY
                } else {
                    0x00
                };
                let two_side = if equipped && PLATFORM != UPD765_PLATFORM_X68K {
                    ST3_TWO_SIDE
                } else {
                    0
                };
                let write_protect = if self.state.drive_write_protected & (1 << drive) != 0 {
                    ST3_WRITE_PROTECT
                } else {
                    0
                };
                self.state.result[0] =
                    (self.state.params[0] & HD_US_MASK) | track0 | ready | two_side | write_protect;
                self.enter_result(1);
                FdcAction::None
            }

            // READ DATA / READ DELETED DATA / READ DIAGNOSTIC (READ TRACK).
            CMD_READ_DATA | CMD_READ_DELETED_DATA | CMD_READ_DIAGNOSTIC => {
                self.extract_data_params();
                self.state.active_command = FdcCommand::ReadData;
                self.state.tc = false;
                self.state.phase = FdcPhase::Execution;
                // MSR: CB set, RQM cleared during execution.
                self.set_phase_status(MSR_CB);
                FdcAction::StartReadData
            }

            CMD_RECALIBRATE => {
                let drive = (self.state.params[0] & HD_US_DRIVE_MASK) as usize;
                self.begin_seek(drive, SeekTarget::TrackZero)
            }

            // Sense Interrupt Status: return pending ST0 + PCN.
            CMD_SENSE_INTERRUPT_STATUS => {
                self.state.sense_interrupt_result = true;
                if let Some(drive) = self.pending_interrupt_drive() {
                    let status = self.state.drive_st0[drive];
                    self.state.result[0] = status;
                    self.state.result[1] = self.state.drive_cylinder[drive];
                    self.state.drive_st0[drive] = 0;
                    if status & ST0_SEEK_END != 0 {
                        self.state.status &= !(1u8 << drive);
                    }
                    self.state.interrupt_pending =
                        self.state.drive_st0.iter().any(|&status| status != 0);
                    self.enter_result(2);
                } else {
                    self.state.interrupt_pending = false;
                    // No pending interrupt - return invalid command status.
                    self.state.result[0] = ST0_INVALID_COMMAND;
                    self.enter_result(1);
                }
                FdcAction::None
            }

            // READ ID.
            CMD_READ_ID => {
                self.select_head_and_drive(self.state.params[0]);
                self.state.active_command = FdcCommand::ReadId;
                self.state.phase = FdcPhase::Execution;
                self.set_phase_status(MSR_CB);
                FdcAction::StartReadId
            }

            CMD_SEEK => {
                let drive = (self.state.params[0] & HD_US_DRIVE_MASK) as usize;
                self.begin_seek(drive, SeekTarget::Cylinder(self.state.params[1]))
            }

            // WRITE DATA / WRITE DELETED DATA.
            CMD_WRITE_DATA | CMD_WRITE_DELETED_DATA => {
                self.extract_data_params();
                self.state.active_command = FdcCommand::WriteData;
                self.state.tc = false;
                self.state.phase = FdcPhase::Execution;
                self.set_phase_status(MSR_CB);
                FdcAction::StartWriteData
            }

            // FORMAT TRACK (WRITE ID).
            CMD_WRITE_ID => {
                self.select_head_and_drive(self.state.params[0]);
                self.state.n = self.state.params[1];
                self.state.eot = self.state.params[2]; // SC (sector count)
                self.state.gpl = self.state.params[3];
                self.state.dtl = self.state.params[4]; // D (fill byte)
                self.state.active_command = FdcCommand::FormatTrack;
                self.state.tc = false;
                self.state.phase = FdcPhase::Execution;
                self.set_phase_status(MSR_CB);
                FdcAction::StartFormatTrack
            }

            // SCAN EQUAL / SCAN LOW OR EQUAL / SCAN HIGH OR EQUAL. Executed
            // only when scan support is enabled (uPD72065); the PC-98 path
            // keeps failing them with "not ready".
            CMD_SCAN_EQUAL | CMD_SCAN_LOW_OR_EQUAL | CMD_SCAN_HIGH_OR_EQUAL => {
                self.select_head_and_drive(self.state.params[0]);
                self.extract_data_params();
                if PLATFORM == UPD765_PLATFORM_STANDARD {
                    self.complete_error(ST0_NOT_READY, 0x00, 0x00);
                    return FdcAction::None;
                }
                self.state.active_command = FdcCommand::Scan;
                self.state.tc = false;
                self.state.scan_condition_held = true;
                self.state.scan_bytes_equal = true;
                self.state.phase = FdcPhase::Execution;
                self.set_phase_status(MSR_CB);
                FdcAction::StartScan
            }

            // Unknown/unimplemented command: return invalid command status.
            _ => {
                self.state.result[0] = ST0_INVALID_COMMAND;
                self.enter_result(1);
                FdcAction::None
            }
        }
    }

    /// Ends the command phase of SEEK or RECALIBRATE: the controller turns
    /// idle and shows the drive busy until its Seek End status is taken.
    fn begin_seek(&mut self, drive: usize, target: SeekTarget) -> FdcAction {
        self.state.phase = FdcPhase::Idle;
        self.set_phase_status(MSR_RQM);
        self.state.status |= (1u8 << drive) & MSR_DB;
        FdcAction::StartSeek { drive, target }
    }

    /// Completes SEEK or RECALIBRATE at once: the cylinder and the head move
    /// to the target, the track 0 signal follows the new cylinder, and the
    /// Seek End status is pending. RECALIBRATE issues at most 77 step pulses
    /// (255 on the uPD72065). A head beyond that ends short of track 0 with
    /// Equipment Check. A unit without a drive never raises the track 0
    /// signal and ends RECALIBRATE with Equipment Check as well.
    pub fn complete_seek_at_once(&mut self, drive: usize, target: SeekTarget) {
        let drive = drive & usize::from(HD_US_DRIVE_MASK);
        let equipped = self.state.drive_equipped & (1u8 << drive) != 0;
        match target {
            SeekTarget::Cylinder(cylinder) => {
                self.state.drive_cylinder[drive] = cylinder;
                self.state.drive_st0[drive] = ST0_SEEK_END | (drive as u8);
            }
            SeekTarget::TrackZero => {
                let position = self.state.drive_cylinder[drive];
                let limit = if PLATFORM == UPD765_PLATFORM_X68K {
                    u8::MAX
                } else {
                    77
                };
                if !equipped {
                    self.state.drive_cylinder[drive] = 0;
                    self.state.drive_st0[drive] = ST0_ABNORMAL_TERMINATION
                        | ST0_SEEK_END
                        | ST0_EQUIPMENT_CHECK
                        | (drive as u8);
                } else if position > limit {
                    self.state.drive_cylinder[drive] = position - limit;
                    self.state.drive_st0[drive] = ST0_ABNORMAL_TERMINATION
                        | ST0_SEEK_END
                        | ST0_EQUIPMENT_CHECK
                        | (drive as u8);
                } else {
                    self.state.drive_cylinder[drive] = 0;
                    self.state.drive_st0[drive] = ST0_SEEK_END | (drive as u8);
                }
            }
        }
        self.set_track_zero_line(drive, equipped && self.state.drive_cylinder[drive] == 0);
        self.state.interrupt_pending = true;
        self.poll_ready_lines();
    }

    /// Selects the head and the drive of a data command, which has not met a
    /// sector yet.
    fn select_head_and_drive(&mut self, hd_us: u8) {
        self.state.hd_us = hd_us;
        self.state.sector_hd_us = hd_us;
        self.state.sector_outcome = SectorOutcome::default();
        self.state.mark_skipped = false;
    }

    /// Extracts C/H/R/N/EOT/GPL/DTL from data command parameters.
    fn extract_data_params(&mut self) {
        self.select_head_and_drive(self.state.params[0]);
        self.state.c = self.state.params[1];
        self.state.h = self.state.params[2];
        self.state.r = self.state.params[3];
        self.state.n = self.state.params[4];
        self.state.eot = self.state.params[5];
        self.state.gpl = self.state.params[6];
        self.state.dtl = self.state.params[7];
    }

    fn enter_result(&mut self, count: u8) {
        self.state.phase = FdcPhase::Result;
        self.state.result_count = count;
        self.state.result_index = 0;
        self.set_phase_status(MSR_RQM | MSR_DIO | MSR_CB);
        self.state.exec_pio = false;
        self.state.exec_dma = false;
    }

    fn pending_interrupt_drive(&self) -> Option<usize> {
        self.state.drive_st0.iter().position(|&st0| st0 != 0)
    }
}

/// FDC 1MB interface IRQ line number (IRQ 11).
const FDC_IRQ_1MB: u8 = 11;

/// FDC 640KB interface IRQ line number (IRQ 10).
const FDC_IRQ_640K: u8 = 10;

/// Default port 0xBE value: PORT EXC = 1 (1MB), FDD EXC = 1 (500 kbps).
const FDC_MEDIA_DEFAULT: u8 = 0x03;

save_state::runtime_state! {
/// Authoritative PC-98 floppy controller electronics state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloppyControllerState {
    /// State of the 1 MB interface.
    pub fdc_1mb: Upd765aFdcState,
    /// State of the 640 KB interface.
    pub fdc_640k: Upd765aFdcState,
    /// Interface currently executing a command.
    pub active_interface: u8,
    /// Dual-mode interface control register.
    pub fdc_media: u8,
    /// Presence of the disks in the drives.
    pub presence: FloppyPresence,
    /// Mounted media identities required by this state.
    pub media: save_state::MediaManifest,
}}

/// PC-98 floppy controller with two interfaces and four retained drives.
pub struct FloppyController {
    /// 1MB FDC (ports 0x90/0x92/0x94).
    fdc_1mb: StandardUpd765aFdc,
    /// 640KB FDC (ports 0xC8/0xCA/0xCC).
    fdc_640k: StandardUpd765aFdc,
    /// Which FDC (0=1MB, 1=640K) is currently executing a command.
    active_interface: u8,
    /// Mounted floppy disks (up to 4 drives, shared between both FDCs).
    /// Each `MountedFloppy` pairs the parsed image with its open file
    /// handle for synchronous write-through.
    drives: [Option<MountedFloppy>; 4],
    /// Dual-mode FDC interface control register (port 0xBE).
    fdc_media: u8,
    /// Presence of the disks in the drives. A disk on its way stays out of
    /// reach of every guest-facing accessor.
    presence: FloppyPresence,
    /// Sticky flag of a sector data transfer on any drive.
    access: DriveAccessFlag,
}

impl Default for FloppyController {
    fn default() -> Self {
        Self::new()
    }
}

impl FloppyController {
    /// Creates a new floppy controller with both FDCs in idle state.
    pub fn new() -> Self {
        Self {
            fdc_1mb: StandardUpd765aFdc::new(),
            fdc_640k: StandardUpd765aFdc::new(),
            active_interface: 0,
            drives: [None, None, None, None],
            fdc_media: FDC_MEDIA_DEFAULT,
            presence: FloppyPresence::new(),
            access: DriveAccessFlag::new(),
        }
    }

    /// Records a sector data transfer that bypasses the sector accessors.
    pub fn record_drive_access(&self) {
        self.access.record();
    }

    /// Returns whether a sector data transfer happened since the last call
    /// and clears the record.
    pub fn take_drive_access(&self) -> bool {
        self.access.take()
    }

    /// Captures the electronics state and mounted media identities.
    pub fn capture_state(&self) -> Result<FloppyControllerState, save_state::StateValidationError> {
        Ok(FloppyControllerState {
            fdc_1mb: self.fdc_1mb.state.clone(),
            fdc_640k: self.fdc_640k.state.clone(),
            active_interface: self.active_interface,
            fdc_media: self.fdc_media,
            presence: self.presence.clone(),
            media: self.media_manifest()?,
        })
    }

    /// Restores electronics while retaining the mounted images.
    pub fn restore_state(
        &mut self,
        state: FloppyControllerState,
    ) -> Result<(), save_state::StateValidationError> {
        let current_media = self.media_manifest()?;
        save_state::restore_root(self, state, &current_media)
    }

    /// Returns the machine cycle at which the disks on their way arrive.
    pub fn arrival_cycle(&self) -> Option<u64> {
        self.presence.arrival_cycle()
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

    /// Updates the disk and write protect lines of both FDCs for the presence
    /// changes of an operation.
    fn apply_presence_edges(&mut self, edges: PresenceEdges) {
        for drive in 0..self.drives.len() {
            let mask = 1u8 << drive;
            if edges.removed(drive) {
                for fdc in [&mut self.fdc_1mb, &mut self.fdc_640k] {
                    fdc.state.drive_has_disk &= !mask;
                    fdc.state.drive_write_protected &= !mask;
                }
            }
            if edges.arrived(drive) {
                let write_protected = self.drives[drive].as_ref().is_some_and(|mounted| {
                    mounted.image().write_protected || mounted.is_read_only()
                });
                for fdc in [&mut self.fdc_1mb, &mut self.fdc_640k] {
                    fdc.state.drive_has_disk |= mask;
                    if write_protected {
                        fdc.state.drive_write_protected |= mask;
                    } else {
                        fdc.state.drive_write_protected &= !mask;
                    }
                }
            }
        }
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

    /// Inserts a floppy disk image into the specified drive (0-3) at machine
    /// cycle `now`. Returns the presence changes, see
    /// [`Self::insert_drive_backed`].
    pub fn insert_drive(
        &mut self,
        drive: usize,
        image: FloppyImage,
        path: Option<PathBuf>,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_drive_backed(drive, image, path.into(), now, delay_cycles)
    }

    /// Inserts a floppy disk image with the requested backing at machine cycle
    /// `now`. The disk in the drive leaves first. The new disk is present at
    /// once at power-on or with a zero `delay_cycles`, and arrives after
    /// `delay_cycles` otherwise. Returns the presence changes.
    pub fn insert_drive_backed(
        &mut self,
        drive: usize,
        image: FloppyImage,
        backing: common::MediaBacking,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        self.insert_mounted(
            drive,
            crate::floppy::mounted_from_backing(image, backing),
            now,
            delay_cycles,
        )
    }

    /// Inserts a mounted floppy into the specified drive (0-3) at machine
    /// cycle `now`. The disk in the drive leaves first. The new disk is
    /// present at once at power-on or with a zero `delay_cycles`, and arrives
    /// after `delay_cycles` otherwise. Returns the presence changes.
    pub fn insert_mounted(
        &mut self,
        drive: usize,
        mounted: MountedFloppy,
        now: u64,
        delay_cycles: u64,
    ) -> PresenceEdges {
        if drive >= self.drives.len() {
            return PresenceEdges::default();
        }
        if let Some(previous) = self.drives[drive].take() {
            previous.eject();
        }
        self.drives[drive] = Some(mounted);
        let edges = self.presence.insert(drive, now, delay_cycles);
        self.apply_presence_edges(edges);
        edges
    }

    /// Makes the disks on their way present once machine cycle `now` reached
    /// their arrival cycle. Returns the presence changes.
    pub fn complete_arrivals(&mut self, now: u64) -> PresenceEdges {
        let edges = self.presence.complete_arrivals(now);
        self.apply_presence_edges(edges);
        edges
    }

    /// Returns the current in-memory bytes of the floppy in `drive`, if mounted.
    pub fn drive_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(MountedFloppy::image_bytes)
    }

    /// Ejects the floppy disk from the specified drive, flushing if dirty. A
    /// disk on its way never arrives. Returns the presence changes.
    pub fn eject_drive(&mut self, drive: usize) -> PresenceEdges {
        let (mounted, edges) = self.take_drive(drive);
        if let Some(mounted) = mounted {
            mounted.eject();
        }
        edges
    }

    /// Takes the mounted floppy out of the specified drive without a flush.
    /// The drive becomes empty and a disk on its way never arrives. Returns
    /// the mount and the presence changes.
    pub fn take_drive(&mut self, drive: usize) -> (Option<MountedFloppy>, PresenceEdges) {
        if drive >= self.drives.len() {
            return (None, PresenceEdges::default());
        }
        let mounted = self.drives[drive].take();
        let edges = self.presence.eject(drive);
        self.apply_presence_edges(edges);
        (mounted, edges)
    }

    /// Flushes the floppy image to its source file. Returns the error of a
    /// failed write.
    pub fn flush_drive(&mut self, drive: usize) -> Result<(), common::FlushError> {
        match self.drives[drive].as_mut() {
            Some(mounted) => mounted.flush(),
            None => Ok(()),
        }
    }

    /// Flushes all dirty floppy images to disk. Returns the errors of the
    /// failed writes.
    pub fn flush_all_drives(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine((0..4).map(|drive| self.flush_drive(drive)))
    }

    /// Returns a reference to the disk image in the given drive, if present.
    pub fn drive(&self, index: usize) -> Option<&FloppyImage> {
        self.reachable(index).map(MountedFloppy::image)
    }

    /// Returns the mounted disk image of a drive, present or on its way.
    pub fn mounted_image(&self, index: usize) -> Option<&FloppyImage> {
        self.drives.get(index)?.as_ref().map(MountedFloppy::image)
    }

    /// Returns whether the disk in the given drive has been modified
    /// since the last successful flush.
    pub fn is_drive_dirty(&self, index: usize) -> bool {
        self.drives[index]
            .as_ref()
            .is_some_and(MountedFloppy::is_dirty)
    }

    /// Returns a reference to the 1MB FDC.
    pub fn fdc_1mb(&self) -> &Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        &self.fdc_1mb
    }

    /// Returns a mutable reference to the 1MB FDC.
    pub fn fdc_1mb_mut(&mut self) -> &mut Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        &mut self.fdc_1mb
    }

    /// Returns a reference to the 640KB FDC.
    pub fn fdc_640k(&self) -> &Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        &self.fdc_640k
    }

    /// Returns a mutable reference to the 640KB FDC.
    pub fn fdc_640k_mut(&mut self) -> &mut Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        &mut self.fdc_640k
    }

    /// Returns the FDC of an interface (0=1MB, 1=640K).
    pub fn interface_fdc_mut(
        &mut self,
        interface: u8,
    ) -> &mut Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        if interface == 0 {
            &mut self.fdc_1mb
        } else {
            &mut self.fdc_640k
        }
    }

    /// Returns the FDC of an interface together with the disk in a drive.
    pub fn interface_fdc_with_image_mut(
        &mut self,
        interface: u8,
        drive: usize,
    ) -> (
        &mut Upd765aFdc<UPD765_PLATFORM_STANDARD>,
        Option<&FloppyImage>,
    ) {
        let image = if self.presence.present(drive) {
            self.drives[drive].as_ref().map(MountedFloppy::image)
        } else {
            None
        };
        let fdc = if interface == 0 {
            &mut self.fdc_1mb
        } else {
            &mut self.fdc_640k
        };
        (fdc, image)
    }

    /// Returns the interface (0=1MB, 1=640K) that PORT EXC maps to the I/O
    /// ports.
    pub fn port_interface(&self) -> u8 {
        if self.port_exc_is_1mb() { 0 } else { 1 }
    }

    /// Returns a reference to the FDC for the currently active interface.
    pub fn active_fdc(&self) -> &Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        if self.active_interface == 0 {
            &self.fdc_1mb
        } else {
            &self.fdc_640k
        }
    }

    /// Returns a mutable reference to the FDC for the currently active interface.
    pub fn active_fdc_mut(&mut self) -> &mut Upd765aFdc<UPD765_PLATFORM_STANDARD> {
        if self.active_interface == 0 {
            &mut self.fdc_1mb
        } else {
            &mut self.fdc_640k
        }
    }

    /// Sets which FDC interface (0=1MB, 1=640K) is active for the current command.
    pub fn set_active_interface(&mut self, interface: u8) {
        self.active_interface = interface;
    }

    /// Returns the IRQ line for the currently active FDC interface.
    pub fn irq_line(&self) -> u8 {
        Self::interface_irq_line(self.active_interface)
    }

    /// Returns the IRQ line of an interface (0=1MB, 1=640K).
    pub fn interface_irq_line(interface: u8) -> u8 {
        if interface == 0 {
            FDC_IRQ_1MB
        } else {
            FDC_IRQ_640K
        }
    }

    /// Returns the DMA channel for the currently active FDC interface.
    pub fn dma_channel(&self) -> usize {
        if self.active_interface == 0 { 2 } else { 3 }
    }

    /// Returns the current port 0xBE register value.
    pub fn fdc_media(&self) -> u8 {
        self.fdc_media
    }

    /// Writes the port 0xBE register.
    pub fn set_fdc_media(&mut self, value: u8) {
        self.fdc_media = value;
    }

    /// Returns the effective port 0xBE value with bits 0-1 adjusted for the
    /// media type of the disk in drive 0. On real hardware, the floppy drive's
    /// density detection mechanism overrides the software-set data rate when
    /// the inserted disk doesn't match. A 2DD disk forces both PORT EXC (bit 0)
    /// and FDD EXC (bit 1) low, routing accesses to the 640KB FDC at 250 kbps.
    /// The drive senses the density of a disk on its way as well.
    pub fn effective_fdc_media(&self) -> u8 {
        let mut value = self.fdc_media;
        if let Some(image) = self.mounted_image(0)
            && image.media_type != D88MediaType::Disk2HD
        {
            value &= !0x03;
        }
        value
    }

    /// Returns whether PORT EXC is set (1MB interface active).
    pub fn port_exc_is_1mb(&self) -> bool {
        self.effective_fdc_media() & 0x01 != 0
    }

    /// Checks whether the FDC interface data rate and recording density match
    /// the disk in the specified drive.
    pub fn density_matches(&self, drive: usize) -> bool {
        let track_index = self.active_fdc().current_track_index();
        let Some(mounted) = self.reachable(drive) else {
            return true;
        };
        let image = mounted.image();
        let Some(sector) = image.sector_at_index(track_index, 0) else {
            return true;
        };

        let fdc_expects_2hd = self.effective_fdc_media() & 0x02 != 0;
        let disk_is_2hd = image.media_type == D88MediaType::Disk2HD;
        if fdc_expects_2hd != disk_is_2hd {
            return false;
        }

        let fdc_mf = self.active_fdc().state.mf;
        let sector_is_mfm = sector.mfm_flag & 0x40 == 0;
        fdc_mf == sector_is_mfm
    }

    /// Returns whether a drive has a disk present.
    pub fn has_drive(&self, drive: usize) -> bool {
        self.reachable(drive).is_some()
    }

    /// Returns whether the disk in the specified drive is write-protected.
    pub fn is_write_protected(&self, drive: usize) -> bool {
        self.reachable(drive)
            .is_some_and(|m| m.image().write_protected)
    }

    /// Returns the size code (N) of the first sector on track 0 of the specified drive.
    pub fn boot_sector_size_code(&self, drive: usize) -> Option<u8> {
        self.reachable(drive)
            .and_then(|mounted| mounted.image().sector_at_index(0, 0))
            .map(|s| s.size_code)
    }

    /// Reads sector data from the specified drive by C/H/R/N near the given track index.
    /// A found sector records a drive access.
    pub fn read_sector_data(
        &self,
        drive: usize,
        track_index: usize,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
    ) -> Option<&[u8]> {
        let data = self
            .reachable(drive)
            .and_then(|mounted| {
                mounted
                    .image()
                    .find_sector_near_track_index(track_index, c, h, r, n)
            })
            .map(|s| s.data.as_slice());
        if data.is_some() {
            self.access.record();
        }
        data
    }

    /// Finds the sector matching C/H/R/N near the given track index and
    /// returns its track index and its rotational slot. A copy with a
    /// readable ID address mark wins over a copy without one.
    pub fn find_readable_sector_slot(
        &self,
        drive: usize,
        track_index: usize,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
    ) -> Option<(usize, usize)> {
        self.reachable(drive)?
            .image()
            .find_readable_sector_slot_near_track_index(track_index, c, h, r, n)
    }

    /// Finds the recorded special read of a track with the given FDC command
    /// index and C/H/R/N and returns its slot.
    #[allow(clippy::too_many_arguments)]
    pub fn find_special_read_slot(
        &self,
        drive: usize,
        track_index: usize,
        command: u8,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
    ) -> Option<usize> {
        self.reachable(drive)?
            .image()
            .find_special_read_slot(track_index, command, c, h, r, n)
    }

    /// Returns the full sector record matching C/H/R/N near the given track
    /// index, exposing the deleted-data flag and FDC status byte alongside the
    /// data so a programmed-I/O read path can reproduce copy-protection results.
    pub fn find_sector(
        &self,
        drive: usize,
        track_index: usize,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
    ) -> Option<&D88Sector> {
        self.reachable(drive).and_then(|mounted| {
            mounted
                .image()
                .find_sector_near_track_index(track_index, c, h, r, n)
        })
    }

    /// Reads the sector at the given slot of a track, or the special read at
    /// that slot, and returns its record and the data the read returns. A weak
    /// sector returns its recorded copies in turn, counted by `floppy_drive`. A
    /// found sector records a drive access.
    pub fn read_sector_at_index(
        &self,
        drive: usize,
        track_index: usize,
        sector_index: usize,
        floppy_drive: &mut FloppyDrive,
    ) -> Option<(&D88Sector, &[u8])> {
        let image = self.reachable(drive)?.image();
        let sector = image.sector_or_special_read(track_index, sector_index)?;
        let data = image.read_sector_copy(track_index, sector_index, floppy_drive)?;
        self.access.record();
        Some((sector, data))
    }

    /// Returns the full sector record at the given slot of a track, or of the
    /// special read at that slot.
    pub fn sector_or_special_read(
        &self,
        drive: usize,
        track_index: usize,
        slot: usize,
    ) -> Option<&D88Sector> {
        self.reachable(drive)?
            .image()
            .sector_or_special_read(track_index, slot)
    }

    /// Returns the full sector record at the given rotational index on a track.
    pub fn sector_at_index(
        &self,
        drive: usize,
        track_index: usize,
        sector_index: usize,
    ) -> Option<&D88Sector> {
        self.reachable(drive)
            .and_then(|mounted| mounted.image().sector_at_index(track_index, sector_index))
    }

    /// Writes sector data and its data address mark, deleted or normal, to
    /// the specified drive by C/H/R/N near the given track index. A
    /// read-only disk keeps its data. Returns `false` if the drive is empty
    /// or the sector does not exist on a writable disk. A successful write
    /// records a drive access.
    #[allow(clippy::too_many_arguments)]
    pub fn write_sector_data(
        &mut self,
        drive: usize,
        track_index: usize,
        c: u8,
        h: u8,
        r: u8,
        n: u8,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        let written = match self.reachable_mut(drive) {
            Some(mounted) => mounted.write_sector_data(track_index, c, h, r, n, data, deleted_mark),
            None => false,
        };
        if written {
            self.access.record();
        }
        written
    }

    /// Writes sector data and its data address mark, deleted or normal, to
    /// the sector in a slot of a track of the specified drive. A read-only
    /// disk keeps its data. Returns `false` if the drive is empty or the slot
    /// holds no sector on a writable disk. A successful write records a drive
    /// access.
    pub fn write_sector_at(
        &mut self,
        drive: usize,
        track_index: usize,
        slot: usize,
        data: &[u8],
        deleted_mark: bool,
    ) -> bool {
        let written = match self.reachable_mut(drive) {
            Some(mounted) => mounted.write_sector_at(track_index, slot, data, deleted_mark),
            None => false,
        };
        if written {
            self.access.record();
        }
        written
    }

    /// Formats a track on the specified drive. Replaces the track's sectors
    /// with new ones described by `chrn` entries, filled with `fill_byte`.
    /// Formatting a mounted disk records a drive access.
    pub fn format_track(
        &mut self,
        drive: usize,
        track_index: usize,
        chrn: &[(u8, u8, u8, u8)],
        data_n: u8,
        fill_byte: u8,
    ) {
        if let Some(mounted) = self.reachable_mut(drive) {
            mounted.format_track(track_index, chrn, data_n, fill_byte, &[]);
            self.access.record();
        }
    }

    /// Returns the sector ID (C, H, R, N) at the given rotational index on a track.
    pub fn read_id_at_index(
        &self,
        drive: usize,
        track_index: usize,
        sector_index: usize,
    ) -> Option<(u8, u8, u8, u8)> {
        self.reachable(drive).and_then(|mounted| {
            mounted
                .image()
                .sector_at_index(track_index, sector_index)
                .map(|s| (s.cylinder, s.head, s.record, s.size_code))
        })
    }

    /// Returns the number of sectors on a track for the specified drive.
    pub fn sector_count(&self, drive: usize, track_index: usize) -> usize {
        self.reachable(drive)
            .map(|mounted| mounted.image().sector_count(track_index))
            .unwrap_or(0)
    }

    /// Reads a single sector by LBA, given the floppy geometry parameters.
    /// Returns a copy of the sector data.
    pub fn read_sector_by_lba(
        &self,
        drive: usize,
        lba: u32,
        sectors_per_track: u8,
        heads: u8,
        size_code: u8,
    ) -> Option<Vec<u8>> {
        let spt = sectors_per_track as u32;
        let h = heads as u32;
        let track = lba / spt;
        let cylinder = (track / h) as u8;
        let head = (track % h) as u8;
        let record = ((lba % spt) + 1) as u8;
        let track_index = cylinder as usize * heads as usize + head as usize;
        self.read_sector_data(drive, track_index, cylinder, head, record, size_code)
            .map(|data| data.to_vec())
    }

    /// Writes a single sector by LBA, given the floppy geometry parameters.
    /// Returns true on success.
    pub fn write_sector_by_lba(
        &mut self,
        drive: usize,
        lba: u32,
        sectors_per_track: u8,
        heads: u8,
        size_code: u8,
        data: &[u8],
    ) -> bool {
        let spt = sectors_per_track as u32;
        let h = heads as u32;
        let track = lba / spt;
        let cylinder = (track / h) as u8;
        let head = (track % h) as u8;
        let record = ((lba % spt) + 1) as u8;
        let track_index = cylinder as usize * heads as usize + head as usize;
        self.write_sector_data(
            drive,
            track_index,
            cylinder,
            head,
            record,
            size_code,
            data,
            false,
        )
    }

    /// Returns the sector size for the given drive (from track 0, sector 0).
    pub fn sector_size_for_drive(&self, drive: usize) -> Option<u16> {
        let size_code = self
            .reachable(drive)?
            .image()
            .sector_at_index(0, 0)?
            .size_code;
        Some(128u16 << size_code)
    }

    /// Returns the total number of track slots in the floppy image for a drive.
    /// Each slot represents one side of one cylinder (track_index = cylinder * 2 + head).
    pub fn track_slot_count(&self, drive: usize) -> Option<usize> {
        Some(self.reachable(drive)?.image().track_slot_count())
    }

    /// Sets all FDC state to match the PC-98 post-ITF boot state of the 8 MHz clock lineage
    /// when `is_8mhz_lineage` is set and of the 5/10 MHz lineage otherwise.
    pub fn initialize_boot_state(&mut self, is_8mhz_lineage: bool) {
        self.fdc_1mb.state.status = 0x80;
        self.fdc_1mb.state.control = 0x18;
        self.fdc_1mb.state.prev_control = 0xC8;
        self.fdc_1mb.state.command = 0x07;
        self.fdc_1mb.state.params[0] = 0x03;
        self.fdc_1mb.state.drive_st0 = [0x20, 0x21, 0x22, 0x23];
        if is_8mhz_lineage {
            self.fdc_1mb.state.srt = 12;
            self.fdc_1mb.state.hut = 15;
            self.fdc_1mb.state.hlt = 18;
        } else {
            self.fdc_1mb.state.srt = 11;
            self.fdc_1mb.state.hut = 10;
            self.fdc_1mb.state.hlt = 25;
        }
        self.fdc_1mb.state.tc = true;

        self.fdc_640k.state.status = 0x80;
        self.fdc_640k.state.control = 0x48;
        self.fdc_640k.state.prev_control = 0xC8;
        self.fdc_640k.state.command = 0x07;
        self.fdc_640k.state.params[0] = 0x03;
        self.fdc_640k.state.drive_st0 = [0x20, 0x21, 0x22, 0x23];
    }
}

impl save_state::ValidateState<save_state::MediaManifest> for FloppyControllerState {
    fn validate_state(
        &self,
        current_media: &save_state::MediaManifest,
    ) -> Result<(), save_state::StateValidationError> {
        if self.active_interface > 1 {
            return Err(save_state::StateValidationError::new(
                "floppy active interface is out of range",
            ));
        }
        for controller in [&self.fdc_1mb, &self.fdc_640k] {
            controller.validate_runtime_state()?;
        }
        self.media.verify_current(current_media)?;
        let mounted_mask = current_media
            .bindings()
            .iter()
            .filter(|binding| binding.slot.kind == save_state::MediaKind::Floppy)
            .fold(0u8, |mask, binding| {
                mask | 1u8.checked_shl(binding.slot.index).unwrap_or(0)
            });
        self.presence.validate(mounted_mask)
    }
}

impl save_state::AfterRestore for FloppyController {
    fn after_restore(&mut self) {}
}

impl save_state::RestoreTarget for FloppyController {
    type State = FloppyControllerState;
    type ValidationContext = save_state::MediaManifest;

    fn replace_state(&mut self, state: Self::State) {
        self.fdc_1mb.state = state.fdc_1mb;
        self.fdc_640k.state = state.fdc_640k;
        self.active_interface = state.active_interface;
        self.fdc_media = state.fdc_media;
        self.presence = state.presence;
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFile;

    use super::*;

    fn single_sector_floppy_image(fill: u8) -> FloppyImage {
        let sector = crate::floppy::D88Sector {
            cylinder: 0,
            head: 0,
            record: 1,
            size_code: 0,
            sector_count: 1,
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0; 5],
            data: vec![fill; 128],
            source_offset: None,
        };
        let disk = crate::floppy::D88Disk::from_tracks(
            String::from("TEST"),
            false,
            D88MediaType::Disk2DD,
            vec![Some(vec![sector])],
        );
        FloppyImage::from_d88(disk)
    }

    #[test]
    fn initial_state() {
        let fdc = StandardUpd765aFdc::new();
        assert_eq!(fdc.read_status(), MSR_RQM);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
    }

    fn assert_result_position_advances_past_eot<const PLATFORM: u8>() {
        for (mt, hd_us, expected, command_ends) in [
            (false, 0x00, (5, 0, 1), true),
            (true, 0x00, (4, 1, 1), false),
            (true, HD_US_HEAD_BIT, (5, 1, 1), true),
        ] {
            let mut fdc = Upd765aFdc::<PLATFORM>::new();
            fdc.state.mt = mt;
            fdc.state.hd_us = hd_us;
            fdc.state.c = 4;
            fdc.state.h = 0;
            fdc.state.r = 8;
            fdc.state.eot = 8;

            assert_eq!(fdc.advance_sector(), command_ends);
            assert_eq!((fdc.state.c, fdc.state.h, fdc.state.r), expected);
        }
    }

    #[test]
    fn every_platform_advances_the_result_position_past_eot() {
        assert_result_position_advances_past_eot::<UPD765_PLATFORM_STANDARD>();
        assert_result_position_advances_past_eot::<UPD765_PLATFORM_X68K>();
        assert_result_position_advances_past_eot::<UPD765_PLATFORM_ISA_AT>();
    }

    /// The selected head decides whether a multi-track transfer goes on.
    #[test]
    fn multi_track_continues_from_head_0_to_head_1_for_any_h() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[0] = 4;
        for byte in [0xC6, 0x00, 4, 2, 8, 3, 8, 0x1B, 0xFF] {
            fdc.write_data(byte);
        }

        assert!(!fdc.advance_sector());
        assert_eq!((fdc.state.c, fdc.state.h, fdc.state.r), (4, 3, 1));
        assert_eq!(fdc.current_track_index(), 4 * 2 + 1);

        fdc.state.r = 8;
        assert!(fdc.advance_sector());
        assert_eq!((fdc.state.c, fdc.state.h, fdc.state.r), (5, 2, 1));
        assert_eq!(fdc.current_track_index(), 4 * 2 + 1);
    }

    /// Returns a controller in the execution phase of a multi-track READ DATA
    /// on cylinder 4 that starts at R = EOT = 8 of side 0.
    fn multi_track_read_at_end_of_side_0() -> StandardUpd765aFdc {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[1] = 4;
        for byte in [0xC6, 0x01, 4, 0, 8, 3, 8, 0x1B, 0xFF] {
            fdc.write_data(byte);
        }
        fdc.begin_execution_read(&[0x00]);
        fdc.read_data();
        fdc
    }

    fn result_bytes(fdc: &mut StandardUpd765aFdc) -> [u8; 7] {
        std::array::from_fn(|_| fdc.read_data())
    }

    #[test]
    fn multi_track_read_that_ends_on_side_1_reports_side_1() {
        let mut fdc = multi_track_read_at_end_of_side_0();
        assert!(!fdc.at_last_sector());
        assert!(!fdc.advance_sector());
        assert_eq!(fdc.current_track_index(), 4 * 2 + 1);
        for _ in 1..8 {
            fdc.begin_execution_read(&[0x00]);
            fdc.read_data();
            assert!(!fdc.advance_sector());
        }
        fdc.begin_execution_read(&[0x00]);
        fdc.read_data();
        assert!(fdc.at_last_sector());
        assert!(fdc.advance_sector());
        fdc.complete_success();
        assert_eq!(
            result_bytes(&mut fdc),
            [ST0_HEAD_ADDRESS | 0x01, 0, 0, 5, 0, 1, 3]
        );
    }

    #[test]
    fn sector_number_wraps_after_255() {
        let mut fdc = multi_track_read_at_end_of_side_0();
        fdc.state.r = 0xFF;
        assert!(!fdc.advance_sector());
        assert_eq!(fdc.state.r, 0);
    }

    /// The terminal count arrives after the last byte of side 0, with the
    /// first sector of side 1 loaded and no byte of it transferred.
    #[test]
    fn multi_track_read_that_ends_on_side_0_reports_side_0() {
        let mut fdc = multi_track_read_at_end_of_side_0();
        assert!(!fdc.advance_sector());
        fdc.begin_execution_read(&[0x00]);
        fdc.complete_success();
        assert_eq!(result_bytes(&mut fdc), [0x01, 0, 0, 4, 1, 1, 3]);
    }

    #[test]
    fn multi_track_read_error_on_side_1_reports_side_1() {
        let mut fdc = multi_track_read_at_end_of_side_0();
        assert!(!fdc.advance_sector());
        fdc.complete_error(0, ST1_MISSING_ADDRESS_MARK, 0);
        assert_eq!(
            result_bytes(&mut fdc),
            [
                ST0_ABNORMAL_TERMINATION | ST0_HEAD_ADDRESS | 0x01,
                ST1_MISSING_ADDRESS_MARK,
                0,
                4,
                1,
                1,
                3
            ]
        );
    }

    #[test]
    fn specify_stores_params() {
        let mut fdc = StandardUpd765aFdc::new();
        // Specify: command 0x03, params: SRT/HUT=0xCF, HLT/ND=0x02
        let action = fdc.write_data(0x03);
        assert_eq!(action, FdcAction::None);
        let action = fdc.write_data(0xCF);
        assert_eq!(action, FdcAction::None);
        let action = fdc.write_data(0x02);
        assert_eq!(action, FdcAction::None);

        assert_eq!(fdc.state.srt, 0x0C);
        assert_eq!(fdc.state.hut, 0x0F);
        assert_eq!(fdc.state.hlt, 0x01);
        assert!(!fdc.state.nd);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
    }

    #[test]
    fn recalibrate_starts_a_seek_and_completes_at_once() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[0] = 10;

        let action = fdc.write_data(0x07); // Recalibrate
        assert_eq!(action, FdcAction::None);
        let action = fdc.write_data(0x00); // Drive 0
        assert_eq!(
            action,
            FdcAction::StartSeek {
                drive: 0,
                target: SeekTarget::TrackZero
            }
        );
        assert_eq!(
            fdc.state.drive_cylinder[0], 10,
            "the cylinder is 10 until the seek steps"
        );
        assert_eq!(fdc.state.drive_st0[0], 0);
        fdc.complete_seek_at_once(0, SeekTarget::TrackZero);

        assert_eq!(fdc.state.drive_cylinder[0], 0);
        assert_eq!(fdc.state.drive_st0[0], 0x20);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
        assert_eq!(fdc.read_status() & MSR_DB, 0x01);
    }

    #[test]
    fn recalibrate_default_limit_is_unchanged_for_normal_positions() {
        // PC-98 regression pin: recalibrating from any cylinder within the
        // default 77-step limit reaches track 0 with the unchanged ST0.
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[1] = 77;

        fdc.write_data(0x07);
        fdc.write_data(0x01);
        fdc.complete_seek_at_once(1, SeekTarget::TrackZero);
        assert_eq!(fdc.state.drive_cylinder[1], 0);
        assert_eq!(fdc.state.drive_st0[1], ST0_SEEK_END | 0x01);
    }

    #[test]
    fn recalibrate_over_limit_sets_equipment_check() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[0] = 100;

        fdc.write_data(0x07);
        fdc.write_data(0x00);
        fdc.complete_seek_at_once(0, SeekTarget::TrackZero);
        assert_eq!(fdc.state.drive_cylinder[0], 23);
        assert_eq!(
            fdc.state.drive_st0[0],
            ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK
        );
    }

    #[test]
    fn recalibrate_of_a_unit_without_a_drive_sets_equipment_check() {
        let mut fdc = X68kUpd765aFdc::new();
        fdc.state.drive_equipped = 0x03;

        fdc.write_data(0x07);
        fdc.write_data(0x02);
        fdc.complete_seek_at_once(2, SeekTarget::TrackZero);
        assert_eq!(fdc.state.drive_cylinder[2], 0);
        assert_eq!(
            fdc.state.drive_st0[2],
            ST0_ABNORMAL_TERMINATION | ST0_SEEK_END | ST0_EQUIPMENT_CHECK | 0x02
        );
        assert_eq!(fdc.state.track_zero_lines & 0x04, 0);
    }

    #[test]
    fn scan_disabled_keeps_not_ready_error() {
        // PC-98 regression pin: with scan support disabled the SCAN commands
        // keep failing with abnormal termination and Not Ready.
        let mut fdc = StandardUpd765aFdc::new();
        fdc.write_data(0x11);
        for parameter in [0x00u8, 0, 0, 1, 3, 8, 0x74, 1] {
            fdc.write_data(parameter);
        }
        assert_eq!(fdc.state.phase, FdcPhase::Result);
        assert_eq!(fdc.read_data(), ST0_ABNORMAL_TERMINATION | ST0_NOT_READY);
    }

    #[test]
    fn scan_enabled_starts_execution() {
        let mut fdc = X68kUpd765aFdc::new();

        fdc.write_data(0x11);
        let mut action = FdcAction::None;
        for parameter in [0x00u8, 0, 0, 1, 3, 8, 0x74, 1] {
            action = fdc.write_data(parameter);
        }
        assert_eq!(action, FdcAction::StartScan);
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        assert_eq!(fdc.state.active_command, FdcCommand::Scan);
        assert_eq!(fdc.scan_step(), 1);
    }

    #[test]
    fn scan_step_advances_the_position_past_a_sector_without_a_hit() {
        const SIDE_0: u8 = 0x00;
        const SIDE_1: u8 = HD_US_HEAD_BIT;

        for (mt, side, step, record, command_ends, position, next_side) in [
            (false, SIDE_0, 1, 5, false, (4, 0, 6), SIDE_0),
            (false, SIDE_0, 2, 5, false, (4, 0, 7), SIDE_0),
            (false, SIDE_0, 2, 7, false, (4, 0, 9), SIDE_0),
            (true, SIDE_0, 2, 7, false, (4, 0, 9), SIDE_0),
            (false, SIDE_0, 1, 8, true, (5, 0, 1), SIDE_0),
            (false, SIDE_0, 2, 8, true, (5, 0, 1), SIDE_0),
            (true, SIDE_0, 1, 8, false, (4, 1, 1), SIDE_1),
            (true, SIDE_0, 2, 8, false, (4, 1, 1), SIDE_1),
            (true, SIDE_1, 2, 8, true, (5, 1, 1), SIDE_1),
        ] {
            let mut fdc = X68kUpd765aFdc::new();
            fdc.state.mt = mt;
            fdc.state.hd_us = side;
            (fdc.state.c, fdc.state.h, fdc.state.r) = (4, 0, record);
            fdc.state.eot = 8;
            fdc.state.dtl = step;

            assert_eq!(fdc.advance_scan_sector(), command_ends);
            assert_eq!((fdc.state.c, fdc.state.h, fdc.state.r), position);
            assert_eq!(fdc.state.hd_us, next_side);
            assert_eq!(fdc.state.sector_hd_us, side);
        }
    }

    #[test]
    fn scan_comparison_tracks_condition_per_sector() {
        let mut fdc = X68kUpd765aFdc::new();

        fdc.write_data(0x11);
        for parameter in [0x00u8, 0, 0, 1, 0, 8, 0x74, 1] {
            fdc.write_data(parameter);
        }

        // Equal comparison with a 0xFF wildcard in the host data.
        fdc.begin_scan_sector(&[0x10, 0x20, 0x30]);
        fdc.write_data(0x10);
        fdc.write_data(0xFF);
        fdc.write_data(0x30);
        assert!(fdc.execution_sector_done());
        assert!(fdc.scan_sector_satisfied());

        // A mismatching byte clears the verdict for the next sector.
        fdc.begin_scan_sector(&[0x10, 0x20, 0x30]);
        fdc.write_data(0x10);
        fdc.write_data(0x21);
        fdc.write_data(0x30);
        assert!(!fdc.scan_sector_satisfied());
    }

    /// The rows name the two disk bytes, the two host bytes and ST2. A byte of
    /// 0xFF on either side masks the comparison and counts as equal.
    #[test]
    fn scan_status_reports_an_equal_sector_and_a_missed_condition() {
        const HIT: u8 = ST2_SCAN_EQUAL_HIT;
        const MISSED: u8 = ST2_SCAN_NOT_SATISFIED;

        for (command, disk, host, expected_st2) in [
            (CMD_SCAN_EQUAL, [0x10, 0x20], [0x10, 0x20], HIT),
            (CMD_SCAN_EQUAL, [0x10, 0x20], [0x10, 0x21], MISSED),
            (CMD_SCAN_LOW_OR_EQUAL, [0x10, 0x20], [0x10, 0x20], HIT),
            (CMD_SCAN_LOW_OR_EQUAL, [0x10, 0x20], [0x11, 0x20], 0),
            (CMD_SCAN_LOW_OR_EQUAL, [0x10, 0x20], [0x0F, 0x20], MISSED),
            (CMD_SCAN_HIGH_OR_EQUAL, [0x10, 0x20], [0x10, 0x20], HIT),
            (CMD_SCAN_HIGH_OR_EQUAL, [0x10, 0x20], [0x0F, 0x20], 0),
            (CMD_SCAN_HIGH_OR_EQUAL, [0x10, 0x20], [0x11, 0x20], MISSED),
            (CMD_SCAN_EQUAL, [0x10, 0xFF], [0xFF, 0x20], HIT),
            (CMD_SCAN_LOW_OR_EQUAL, [0x10, 0xFF], [0xFF, 0x20], HIT),
            (CMD_SCAN_HIGH_OR_EQUAL, [0x10, 0xFF], [0xFF, 0x20], HIT),
        ] {
            let mut fdc = X68kUpd765aFdc::new();
            fdc.write_data(command);
            for parameter in [0, 0, 0, 1, 0, 8, 0x74, 1] {
                fdc.write_data(parameter);
            }
            fdc.begin_scan_sector(&disk);
            for value in host {
                fdc.write_data(value);
            }
            fdc.complete_scan();
            assert_eq!(
                fdc.state.result[2], expected_st2,
                "{command:#04X} {disk:02X?} {host:02X?}"
            );
        }
    }

    #[test]
    fn dma_execution_read_serves_bytes_without_ndm() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.write_data(0x06);
        for parameter in [0x00u8, 0, 0, 1, 0, 8, 0x74, 0xFF] {
            fdc.write_data(parameter);
        }
        fdc.begin_execution_read(&[0xAA, 0xBB]);
        assert_eq!(fdc.read_status() & MSR_EXM, 0);
        assert_eq!(fdc.read_status() & MSR_RQM, 0);
        assert_eq!(fdc.read_data(), 0xAA);
        assert_eq!(fdc.read_data(), 0xBB);
        assert!(fdc.execution_sector_done());
    }

    #[test]
    fn dma_execution_write_accumulates_bytes() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.write_data(0x05);
        for parameter in [0x00u8, 0, 0, 1, 0, 8, 0x74, 0xFF] {
            fdc.write_data(parameter);
        }
        fdc.begin_execution_write(2);
        fdc.write_data(0x12);
        fdc.write_data(0x34);
        assert!(fdc.execution_sector_done());
        assert_eq!(fdc.execution_write_buf(), &[0x12, 0x34]);
        assert_eq!(fdc.read_status() & MSR_EXM, 0);
    }

    #[test]
    fn seek_starts_a_seek_and_completes_at_once() {
        let mut fdc = StandardUpd765aFdc::new();
        let action = fdc.write_data(0x0F); // Seek
        assert_eq!(action, FdcAction::None);
        fdc.write_data(0x01); // Drive 1
        let action = fdc.write_data(42); // Track 42
        assert_eq!(
            action,
            FdcAction::StartSeek {
                drive: 1,
                target: SeekTarget::Cylinder(42)
            }
        );
        fdc.complete_seek_at_once(1, SeekTarget::Cylinder(42));

        assert_eq!(fdc.state.drive_cylinder[1], 42);
        assert_eq!(fdc.state.drive_st0[1], 0x21);
        assert_eq!(fdc.read_status() & MSR_DB, 0x02);
    }

    #[test]
    fn sense_interrupt_after_recalibrate() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x0F;
        fdc.write_data(0x07);
        fdc.write_data(0x02); // Drive 2
        fdc.complete_seek_at_once(2, SeekTarget::TrackZero);
        assert_eq!(fdc.read_status() & MSR_DB, 0x04);

        // Now Sense Interrupt Status.
        let action = fdc.write_data(0x08);
        assert_eq!(action, FdcAction::None);
        assert_eq!(fdc.read_status() & MSR_DB, 0);
        assert_eq!(fdc.state.phase, FdcPhase::Result);

        let st0 = fdc.read_data();
        assert_eq!(st0, 0x22); // Seek End | drive 2
        let pcn = fdc.read_data();
        assert_eq!(pcn, 0); // Track 0 after recalibrate
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
    }

    #[test]
    fn deferred_seek_keeps_drive_busy_until_sense_interrupt_status_takes_it() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.write_data(CMD_SEEK);
        fdc.write_data(0x01);
        fdc.write_data(42);
        fdc.complete_seek_at_once(1, SeekTarget::Cylinder(42));
        fdc.defer_drive_status(1);

        assert_eq!(fdc.state.drive_st0[1], 0);
        assert_eq!(fdc.state.drive_st0_waiting[1], ST0_SEEK_END | 0x01);
        assert_eq!(fdc.read_status() & MSR_DB, 0x02);

        assert!(fdc.release_waiting_drive_statuses());
        assert_eq!(fdc.state.drive_st0[1], ST0_SEEK_END | 0x01);
        assert_eq!(fdc.state.drive_st0_waiting[1], 0);
        assert_eq!(fdc.read_status() & MSR_DB, 0x02);
        assert!(fdc.state.interrupt_pending);

        fdc.write_data(CMD_SENSE_INTERRUPT_STATUS);
        assert_eq!(fdc.read_status() & MSR_DB, 0);
        assert_eq!(fdc.read_data(), ST0_SEEK_END | 0x01);
    }

    #[test]
    fn drive_busy_bits_of_running_seeks_stay_set_through_other_commands() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x0F;
        for byte in [CMD_SEEK, 0x00, 76] {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.read_status(), MSR_RQM | 0x01);
        for byte in [CMD_SEEK, 0x01, 10] {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.read_status(), MSR_RQM | 0x03);
        fdc.write_data(CMD_SENSE_DRIVE_STATUS);
        assert_eq!(fdc.read_status() & MSR_DB, 0x03);
        fdc.write_data(0x00);
        assert_eq!(fdc.read_status(), MSR_RQM | MSR_DIO | MSR_CB | 0x03);
        fdc.read_data();
        assert_eq!(fdc.read_status(), MSR_RQM | 0x03);
        for byte in [CMD_SPECIFY, 0xBF, 0x02] {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.read_status(), MSR_RQM | 0x03);

        fdc.state.drive_st0[1] = ST0_READY_LINE_CHANGED | 0x01;
        fdc.write_data(CMD_SENSE_INTERRUPT_STATUS);
        fdc.read_data();
        fdc.read_data();
        assert_eq!(
            fdc.read_status(),
            MSR_RQM | 0x03,
            "a ready change keeps the drive busy"
        );
        fdc.state.drive_st0[1] = ST0_SEEK_END | 0x01;
        fdc.write_data(CMD_SENSE_INTERRUPT_STATUS);
        fdc.read_data();
        fdc.read_data();
        assert_eq!(fdc.read_status(), MSR_RQM | 0x01);
    }

    #[test]
    fn sense_drive_status_reports_the_track_zero_signal() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[0] = 0;
        fdc.set_track_zero_line(0, false);
        fdc.write_data(CMD_SENSE_DRIVE_STATUS);
        fdc.write_data(0x00);
        assert_eq!(fdc.read_data() & ST3_TRACK_0, 0);
        fdc.complete_seek_at_once(0, SeekTarget::Cylinder(0));
        fdc.write_data(CMD_SENSE_DRIVE_STATUS);
        fdc.write_data(0x00);
        assert_eq!(fdc.read_data() & ST3_TRACK_0, ST3_TRACK_0);
        fdc.complete_seek_at_once(0, SeekTarget::Cylinder(5));
        fdc.write_data(CMD_SENSE_DRIVE_STATUS);
        fdc.write_data(0x00);
        assert_eq!(fdc.read_data() & ST3_TRACK_0, 0);
    }

    #[test]
    fn sense_interrupt_consumes_one_drive_status_and_retains_the_others() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_st0[0] = ST0_SEEK_END;
        fdc.state.drive_st0[1] = ST0_READY_LINE_CHANGED | 0x01;
        fdc.state.interrupt_pending = true;

        fdc.write_data(CMD_SENSE_INTERRUPT_STATUS);
        assert_eq!(fdc.read_data(), ST0_SEEK_END);
        assert_eq!(fdc.read_data(), 0);
        assert_eq!(fdc.state.drive_st0[0], 0);
        assert_eq!(fdc.state.drive_st0[1], ST0_READY_LINE_CHANGED | 0x01);
        assert!(fdc.state.interrupt_pending);

        fdc.write_data(CMD_SENSE_INTERRUPT_STATUS);
        assert_eq!(fdc.read_data(), ST0_READY_LINE_CHANGED | 0x01);
        assert_eq!(fdc.read_data(), 0);
        assert_eq!(fdc.state.drive_st0, [0; 4]);
        assert!(!fdc.state.interrupt_pending);
    }

    #[test]
    fn sense_interrupt_without_pending_irq_returns_invalid_st0() {
        let mut fdc = StandardUpd765aFdc::new();

        let action = fdc.write_data(0x08);
        assert_eq!(action, FdcAction::None);
        assert_eq!(fdc.state.phase, FdcPhase::Result);

        assert_eq!(fdc.read_data(), ST0_INVALID_COMMAND);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
    }

    /// Issues SENSE INTERRUPT STATUS and returns ST0, draining the PCN byte.
    fn sense_interrupt_st0(fdc: &mut StandardUpd765aFdc) -> u8 {
        fdc.write_data(0x08);
        let st0 = fdc.read_data();
        if st0 != ST0_INVALID_COMMAND {
            let _pcn = fdc.read_data();
        }
        st0
    }

    #[test]
    fn ready_line_change_raises_interrupt_reported_by_sense() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x03;

        assert!(fdc.signal_ready_line_change(1, true));
        assert!(fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_READY_LINE_CHANGED | 0x01);
        assert!(!fdc.state.interrupt_pending);

        assert!(fdc.signal_ready_line_change(1, false));
        assert_eq!(
            sense_interrupt_st0(&mut fdc),
            ST0_READY_LINE_CHANGED | ST0_NOT_READY | 0x01
        );
    }

    #[test]
    fn disk_swap_reports_not_ready_before_ready() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x03;
        fdc.latch_ready_line(0, true);

        assert!(fdc.signal_ready_line_change(0, false));
        assert!(!fdc.signal_ready_line_change(0, true));

        fdc.write_data(0x08);
        assert_eq!(fdc.read_data(), ST0_READY_LINE_CHANGED | ST0_NOT_READY);
        assert!(fdc.read_data_reporting().1);
        assert!(fdc.state.interrupt_pending);

        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_READY_LINE_CHANGED);
        assert!(!fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_INVALID_COMMAND);
    }

    #[test]
    fn swap_back_before_sense_reports_one_not_ready() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;
        fdc.latch_ready_line(0, true);

        fdc.signal_ready_line_change(0, false);
        fdc.signal_ready_line_change(0, true);
        fdc.signal_ready_line_change(0, false);

        assert_eq!(
            sense_interrupt_st0(&mut fdc),
            ST0_READY_LINE_CHANGED | ST0_NOT_READY
        );
        assert!(!fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_INVALID_COMMAND);
    }

    #[test]
    fn latched_ready_line_reports_nothing() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;
        fdc.latch_ready_line(0, true);
        assert!(!fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_INVALID_COMMAND);
    }

    #[test]
    fn ready_line_change_waits_for_idle_and_ignores_unequipped() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;

        assert!(!fdc.signal_ready_line_change(1, true));
        assert!(!fdc.state.interrupt_pending);

        // Mid-command: the in-flight command is not disturbed.
        fdc.write_data(0x04);
        assert_eq!(fdc.state.phase, FdcPhase::Command);
        assert!(!fdc.signal_ready_line_change(0, true));
        assert!(!fdc.state.interrupt_pending);

        // The change is reported once the command result is drained.
        fdc.write_data(0x00);
        assert!(fdc.read_data_reporting().1);
        assert!(fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_READY_LINE_CHANGED);
    }

    #[test]
    fn specify_reports_pending_ready_line_change() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;
        fdc.write_data(0x03);
        fdc.signal_ready_line_change(0, true);
        fdc.write_data(0xC1);
        assert_eq!(fdc.write_data(0x0A), FdcAction::ReadyChangeInterrupt);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_READY_LINE_CHANGED);
    }

    #[test]
    fn forced_ready_holds_ready_line_change() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;
        fdc.latch_ready_line(0, true);
        fdc.write_control(CTRL_FORCED_READY);

        assert!(!fdc.signal_ready_line_change(0, false));
        assert!(!fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_INVALID_COMMAND);
    }

    #[test]
    fn reset_drops_unreported_ready_line_change() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01;
        fdc.write_data(0x04);
        fdc.signal_ready_line_change(0, true);

        fdc.write_control(CTRL_RESET);
        assert_eq!(fdc.state.drive_ready_reported, 0x01);
        assert!(!fdc.state.interrupt_pending);
        assert_eq!(sense_interrupt_st0(&mut fdc), ST0_INVALID_COMMAND);
    }

    #[test]
    fn read_data_returns_start_read_data() {
        let mut fdc = StandardUpd765aFdc::new();
        // READ DATA: 0x46 = MT=0, MF=1, SK=0, cmd=0x06
        let action = fdc.write_data(0x46);
        assert_eq!(action, FdcAction::None);
        // Params: HD/US, C, H, R, N, EOT, GPL, DTL
        for &byte in &[0x00, 0x00, 0x00, 0x01, 0x03, 0x08, 0x1B, 0xFF] {
            fdc.write_data(byte);
        }
        // Last param should trigger execution.
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        assert_eq!(fdc.state.active_command, FdcCommand::ReadData);
        assert_eq!(fdc.state.c, 0x00);
        assert_eq!(fdc.state.r, 0x01);
        assert_eq!(fdc.state.n, 0x03);
        assert_eq!(fdc.state.eot, 0x08);
        assert!(fdc.state.mf);
        assert!(!fdc.state.mt);
    }

    #[test]
    fn read_id_returns_start_read_id() {
        let mut fdc = StandardUpd765aFdc::new();
        // READ ID: 0x4A = MF=1, cmd=0x0A
        let action = fdc.write_data(0x4A);
        assert_eq!(action, FdcAction::None);
        let action = fdc.write_data(0x00); // HD/US
        assert_eq!(action, FdcAction::StartReadId);
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        assert_eq!(fdc.state.active_command, FdcCommand::ReadId);
    }

    #[test]
    fn write_data_returns_start_write_data() {
        let mut fdc = StandardUpd765aFdc::new();
        // WRITE DATA: 0x45 = MT=0, MF=1, SK=0, cmd=0x05
        let action = fdc.write_data(0x45);
        assert_eq!(action, FdcAction::None);
        // Params: HD/US, C, H, R, N, EOT, GPL, DTL
        for &byte in &[0x00, 0x00, 0x00, 0x01, 0x03, 0x08, 0x1B, 0xFF] {
            fdc.write_data(byte);
        }
        assert_eq!(fdc.state.phase, FdcPhase::Execution);
        assert_eq!(fdc.state.active_command, FdcCommand::WriteData);
        assert_eq!(fdc.state.c, 0x00);
        assert_eq!(fdc.state.r, 0x01);
        assert_eq!(fdc.state.n, 0x03);
        assert_eq!(fdc.state.eot, 0x08);
        assert!(fdc.state.mf);
        assert!(!fdc.state.mt);
    }

    #[test]
    fn complete_success_fills_result() {
        let mut fdc = StandardUpd765aFdc::new();
        // Simulate a READ DATA that entered execution.
        fdc.state.phase = FdcPhase::Execution;
        fdc.state.hd_us = 0x00;
        fdc.state.c = 0;
        fdc.state.h = 0;
        fdc.state.r = 1;
        fdc.state.n = 3;

        fdc.complete_success();

        assert_eq!(fdc.state.phase, FdcPhase::Result);
        assert!(fdc.state.interrupt_pending);
        // Read 7 result bytes.
        let st0 = fdc.read_data();
        assert_eq!(st0, 0x00); // Normal termination, head 0, drive 0
        let st1 = fdc.read_data();
        assert_eq!(st1, 0x00);
        let st2 = fdc.read_data();
        assert_eq!(st2, 0x00);
        let c = fdc.read_data();
        assert_eq!(c, 0);
        let h = fdc.read_data();
        assert_eq!(h, 0);
        let r = fdc.read_data();
        assert_eq!(r, 1);
        let n = fdc.read_data();
        assert_eq!(n, 3);
    }

    #[test]
    fn complete_success_with_status_keeps_normal_termination() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.phase = FdcPhase::Execution;
        fdc.state.hd_us = 0x00;
        fdc.state.r = 1;

        fdc.complete_success_with_status(0x00, ST2_CONTROL_MARK);

        let st0 = fdc.read_data();
        assert_eq!(st0 & 0xC0, 0x00, "normal termination");
        let _st1 = fdc.read_data();
        let st2 = fdc.read_data();
        assert_eq!(st2 & ST2_CONTROL_MARK, ST2_CONTROL_MARK);
    }

    #[test]
    fn read_diagnostic_is_recognised_as_read_track() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.write_data(0x42); // READ DIAGNOSTIC (READ TRACK), MFM
        for byte in [0x00, 0x00, 0x00, 0x01, 0x01, 0x02, 0x1B, 0xFF] {
            fdc.write_data(byte);
        }
        assert!(fdc.is_read_track());
        assert!(!fdc.is_read_deleted());
        assert_eq!(fdc.state.active_command, FdcCommand::ReadData);
    }

    #[test]
    fn complete_error_sets_abnormal() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.phase = FdcPhase::Execution;
        fdc.state.hd_us = 0x01; // Drive 1
        fdc.state.c = 5;
        fdc.state.h = 0;
        fdc.state.r = 3;
        fdc.state.n = 2;

        fdc.complete_error(0x08, 0x01, 0x00); // NR, MA

        assert_eq!(fdc.state.phase, FdcPhase::Result);
        let st0 = fdc.read_data();
        assert_eq!(st0, 0x49); // 0x40 (IC=01) | 0x08 (NR) | 0x01 (drive 1)
    }

    #[test]
    fn sense_drive_status_equipped() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x03; // Drives 0 and 1 equipped.
        fdc.state.control = 0x40; // Forced ready.
        fdc.write_data(0x04); // Sense Drive Status
        fdc.write_data(0x00); // Drive 0

        let st3 = fdc.read_data();
        assert_eq!(st3 & 0x20, 0x20, "Drive 0 should be ready");
        assert_eq!(st3 & 0x10, 0x10, "Drive 0 should be at track 0");
        assert_eq!(st3 & 0x08, 0x08, "Drive 0 should report two-side");
    }

    #[test]
    fn sense_drive_status_equipped_no_disk_not_ready() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01; // Drive 0 equipped.
        // drive_has_disk = 0 (no disk), control = 0 (no FRY).
        fdc.write_data(0x04); // Sense Drive Status
        fdc.write_data(0x00); // Drive 0

        let st3 = fdc.read_data();
        assert_eq!(
            st3 & 0x20,
            0x00,
            "equipped but no disk and no FRY should NOT be ready"
        );
        assert_eq!(st3 & 0x10, 0x10, "should be at track 0");
        assert_eq!(st3 & 0x08, 0x08, "should report two-side even without disk");
    }

    #[test]
    fn sense_drive_status_equipped_with_disk_ready() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01; // Drive 0 equipped.
        fdc.state.drive_has_disk = 0x01; // Disk inserted in drive 0.
        // control = 0 (no FRY).
        fdc.write_data(0x04); // Sense Drive Status
        fdc.write_data(0x00); // Drive 0

        let st3 = fdc.read_data();
        assert_eq!(st3 & 0x20, 0x20, "equipped with disk should be ready");
        assert_eq!(st3 & 0x08, 0x08, "should report two-side");
    }

    #[test]
    fn sense_drive_status_forced_ready_no_disk() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x01; // Drive 0 equipped.
        // drive_has_disk = 0 (no disk).
        fdc.state.control = CTRL_FORCED_READY; // FRY set.
        fdc.write_data(0x04); // Sense Drive Status
        fdc.write_data(0x00); // Drive 0

        let st3 = fdc.read_data();
        assert_eq!(st3 & 0x20, 0x20, "FRY should override missing disk");
        assert_eq!(st3 & 0x08, 0x08, "should report two-side");
    }

    #[test]
    fn sense_drive_status_not_equipped() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_equipped = 0x00; // No drives equipped.
        fdc.write_data(0x04); // Sense Drive Status
        fdc.write_data(0x00); // Drive 0

        let st3 = fdc.read_data();
        assert_eq!(
            st3 & 0x08,
            0x00,
            "unequipped drive should not report two-side"
        );
        assert_eq!(st3 & 0x20, 0x00, "unequipped drive should not be ready");
    }

    #[test]
    fn write_control_reset() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_st0[0] = 0x20;

        // Rising edge of bit 7 triggers reset.
        fdc.write_control(0x80);
        assert_eq!(fdc.state.drive_st0[0], 0);
        assert_eq!(fdc.state.phase, FdcPhase::Idle);
    }

    #[test]
    fn current_track_index() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.drive_cylinder[2] = 10;
        fdc.state.hd_us = 0x06; // head=1, drive=2
        assert_eq!(fdc.current_track_index(), 10 * 2 + 1);
    }

    #[test]
    fn flush_all_drives_persists_successful_write_before_drop() {
        let first_image = single_sector_floppy_image(0x00);
        let first_bytes = first_image.to_bytes();
        let file = TemporaryFile::new("fdc_test", "image.d88", &first_bytes);
        let path = file.path().to_path_buf();
        let parsed = FloppyImage::from_d88_bytes(&first_bytes).unwrap();

        let mut controller = FloppyController::new();
        controller.insert_drive(0, parsed, Some(path.clone()), 0, 0);

        let pattern = [0x7Au8; 128];
        assert!(controller.write_sector_data(0, 0, 0, 0, 1, 0, &pattern, false));
        controller.flush_all_drives().expect("flush succeeds");

        let raw = std::fs::read(&path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 0).unwrap();
        assert_eq!(sector.data.as_slice(), &pattern);
    }

    #[test]
    fn inserting_drive_flushes_dirty_previous_mount() {
        let first_image = single_sector_floppy_image(0x00);
        let first_path_file = TemporaryFile::new("fdc_test", "image.d88", &first_image.to_bytes());
        let first_path = first_path_file.path().to_path_buf();

        let mut controller = FloppyController::new();
        controller.insert_drive(0, first_image, Some(first_path.clone()), 0, 0);

        let pattern = [0x55u8; 128];
        assert!(controller.write_sector_data(0, 0, 0, 0, 1, 0, &pattern, false));

        let second_image = single_sector_floppy_image(0xAA);
        let second_path_file =
            TemporaryFile::new("fdc_test", "image.d88", &second_image.to_bytes());
        let second_path = second_path_file.path().to_path_buf();
        controller.insert_drive(0, second_image, Some(second_path.clone()), 0, 0);

        let raw = std::fs::read(&first_path).unwrap();
        let reparsed = FloppyImage::from_d88_bytes(&raw).unwrap();
        let sector = reparsed.find_sector(0, 0, 1, 0).unwrap();
        assert_eq!(sector.data.as_slice(), &pattern);
    }

    #[test]
    fn pio_read_streams_sector_bytes_with_drq_pacing() {
        let mut fdc = StandardUpd765aFdc::new();
        let sector = [0x11u8, 0x22, 0x33];
        fdc.begin_pio_read(&sector);

        // After arming, RQM is clear (no byte released yet) but EXM|DIO|CB are set.
        assert!(fdc.pio_active());
        assert_eq!(fdc.read_status(), MSR_DIO | MSR_EXM | MSR_CB);

        for &expected in &sector {
            fdc.pio_release_byte();
            assert_eq!(fdc.read_status() & MSR_RQM, MSR_RQM, "byte released");
            assert_eq!(fdc.read_data(), expected);
            assert_eq!(fdc.read_status() & MSR_RQM, 0, "RQM clears after the byte");
        }
        assert!(fdc.pio_sector_done());
        // No byte to release past the end.
        fdc.pio_release_byte();
        assert_eq!(fdc.read_status() & MSR_RQM, 0);
    }

    #[test]
    fn pio_read_before_drq_does_not_consume_byte() {
        let mut fdc = StandardUpd765aFdc::new();
        let sector = [0x11u8, 0x22];
        fdc.begin_pio_read(&sector);

        assert_eq!(fdc.read_status() & MSR_RQM, 0);
        assert_eq!(fdc.read_data(), 0xFF);
        assert_eq!(fdc.state.exec_index, 0);

        fdc.pio_release_byte();
        assert_eq!(fdc.read_data(), 0x11);
        assert_eq!(fdc.state.exec_index, 1);
    }

    #[test]
    fn pio_write_accepts_sector_bytes() {
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.nd = true;
        fdc.begin_pio_write(3);
        assert_eq!(fdc.read_status(), MSR_EXM | MSR_CB);

        for &byte in &[0xAAu8, 0xBB, 0xCC] {
            fdc.pio_release_byte();
            assert_eq!(fdc.read_status() & MSR_RQM, MSR_RQM);
            assert_eq!(fdc.write_data(byte), FdcAction::None);
            assert_eq!(fdc.read_status() & MSR_RQM, 0);
        }
        assert!(fdc.pio_sector_done());
        assert_eq!(fdc.take_pio_write_buf(), &[0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn pio_fields_do_not_affect_dma_read_data_path() {
        // With exec_pio false (the DMA path), read_data behaves exactly as before:
        // 0xFF outside the result phase, result bytes inside it.
        let mut fdc = StandardUpd765aFdc::new();
        fdc.state.phase = FdcPhase::Execution;
        assert_eq!(fdc.read_data(), 0xFF, "DMA execution serves no data bytes");

        fdc.state.hd_us = 0;
        fdc.state.c = 0;
        fdc.state.h = 0;
        fdc.state.r = 1;
        fdc.state.n = 3;
        fdc.complete_success();
        assert!(!fdc.pio_active(), "completion clears the PIO arm");
        assert_eq!(fdc.read_data(), 0x00, "result ST0");
    }

    #[test]
    fn controller_state_restores_electronics_and_retains_media_writes() {
        let mut controller = FloppyController::new();
        controller.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);
        controller.set_active_interface(1);
        controller.fdc_640k_mut().state.command_byte = 0x46;
        controller.fdc_640k_mut().state.phase = FdcPhase::Execution;
        let encoded = save_state::encode_runtime_state(&controller.capture_state().unwrap());
        let state =
            save_state::decode_runtime_state::<FloppyControllerState>(&encoded, 1 << 20).unwrap();

        let replacement = [0x7Cu8; 128];
        assert!(controller.write_sector_data(0, 0, 0, 0, 1, 0, &replacement, false));
        controller.set_active_interface(0);
        controller.fdc_640k_mut().state.command_byte = 0;
        controller.restore_state(state).unwrap();

        assert_eq!(controller.active_interface, 1);
        assert_eq!(controller.fdc_640k().state.command_byte, 0x46);
        assert_eq!(
            controller.read_sector_data(0, 0, 0, 0, 1, 0).unwrap(),
            replacement
        );
    }

    #[test]
    fn controller_state_rejects_different_mounted_media() {
        let mut source = FloppyController::new();
        source.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);
        let state = source.capture_state().unwrap();

        let mut target = FloppyController::new();
        target.insert_drive(0, single_sector_floppy_image(0x22), None, 0, 0);
        assert!(target.restore_state(state).is_err());
    }

    #[test]
    fn controller_state_accepts_updated_floppy_at_same_source_path() {
        let original = single_sector_floppy_image(0x11);
        let file = TemporaryFile::new("floppy_state_identity", "image.d88", &original.to_bytes());
        let path = file.path().to_path_buf();

        let mut controller = FloppyController::new();
        controller.insert_drive(0, original, Some(path.clone()), 0, 0);
        let state = controller.capture_state().unwrap();
        controller.insert_drive(
            0,
            single_sector_floppy_image(0x7C),
            Some(path.clone()),
            0,
            0,
        );

        controller.restore_state(state).unwrap();
        assert!(
            controller
                .read_sector_data(0, 0, 0, 0, 1, 0)
                .unwrap()
                .iter()
                .all(|byte| *byte == 0x7C)
        );

        controller.eject_drive(0);
    }

    #[test]
    fn a_taken_floppy_keeps_its_writes_in_another_drive() {
        let mut controller = FloppyController::new();
        controller.insert_drive(1, single_sector_floppy_image(0x11), None, 0, 0);
        assert!(controller.write_sector_data(1, 0, 0, 0, 1, 0, &[0x22; 128], false));

        let (mounted, _) = controller.take_drive(1);
        let mounted = mounted.expect("drive 1 holds the disk");
        assert!(controller.mounted_image(1).is_none());
        controller.insert_mounted(0, mounted, 0, 0);

        assert!(controller.is_drive_dirty(0));
        assert!(
            controller
                .read_sector_data(0, 0, 0, 0, 1, 0)
                .unwrap()
                .iter()
                .all(|byte| *byte == 0x22)
        );
    }

    #[test]
    fn sector_read_records_drive_access_until_taken() {
        let mut controller = FloppyController::new();
        controller.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);
        assert!(!controller.take_drive_access());

        assert!(controller.read_sector_data(0, 0, 0, 0, 1, 0).is_some());
        assert!(controller.take_drive_access());
        assert!(!controller.take_drive_access());
    }

    #[test]
    fn sector_write_and_format_record_drive_access() {
        let mut controller = FloppyController::new();
        controller.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);

        assert!(controller.write_sector_data(0, 0, 0, 0, 1, 0, &[0x22; 128], false));
        assert!(controller.take_drive_access());
        assert!(controller.write_sector_at(0, 0, 0, &[0x33; 128], false));
        assert!(controller.take_drive_access());
        controller.format_track(0, 0, &[(0, 0, 1, 0)], 0, 0xE5);
        assert!(controller.take_drive_access());
    }

    #[test]
    fn sector_lookups_and_missing_sectors_record_no_drive_access() {
        let mut controller = FloppyController::new();
        controller.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);

        assert!(controller.find_sector(0, 0, 0, 0, 1, 0).is_some());
        assert!(controller.sector_at_index(0, 0, 0).is_some());
        assert!(controller.read_id_at_index(0, 0, 0).is_some());
        assert_eq!(controller.boot_sector_size_code(0), Some(0));
        assert!(controller.read_sector_data(0, 0, 0, 0, 9, 0).is_none());
        assert!(!controller.write_sector_data(1, 0, 0, 0, 1, 0, &[0; 128], false));
        assert!(!controller.take_drive_access());
    }

    #[test]
    fn media_handling_and_state_records_no_drive_access() {
        let image = single_sector_floppy_image(0x11);
        let file = TemporaryFile::new("fdc_access", "image.d88", &image.to_bytes());
        let mut controller = FloppyController::new();
        controller.insert_drive(0, image, Some(file.path().to_path_buf()), 0, 0);
        assert!(controller.write_sector_data(0, 0, 0, 0, 1, 0, &[0x22; 128], false));
        assert!(controller.take_drive_access());
        controller.flush_all_drives().expect("flush succeeds");
        let state = controller.capture_state().unwrap();
        controller.restore_state(state).unwrap();
        controller.eject_drive(0);

        assert!(!controller.take_drive_access());
    }

    /// Machine cycle of the runtime inserts of the presence tests.
    const RUNTIME_CYCLE: u64 = 1_000;

    /// Insert delay of the presence tests in machine cycles.
    const DELAY_CYCLES: u64 = 500;

    #[test]
    fn disk_on_its_way_stays_out_of_reach_until_it_arrives() {
        let mut controller = FloppyController::new();
        controller.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);
        let edges = controller.insert_drive(
            0,
            single_sector_floppy_image(0x22),
            None,
            RUNTIME_CYCLE,
            DELAY_CYCLES,
        );
        assert!(edges.removed(0));
        assert!(!edges.arrived(0));
        assert!(!controller.has_drive(0));
        assert!(controller.drive(0).is_none());
        assert!(controller.read_sector_data(0, 0, 0, 0, 1, 0).is_none());
        assert!(!controller.write_sector_data(0, 0, 0, 0, 1, 0, &[0x33; 128], false));
        assert_eq!(controller.fdc_1mb().state.drive_has_disk & 0x01, 0);
        assert_eq!(controller.fdc_640k().state.drive_has_disk & 0x01, 0);
        assert!(
            controller.mounted_image(0).is_some(),
            "the host sees the disk"
        );
        assert_eq!(
            controller.arrival_cycle(),
            Some(RUNTIME_CYCLE + DELAY_CYCLES)
        );

        let edges = controller.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        assert!(edges.arrived(0));
        assert!(controller.has_drive(0));
        assert_eq!(
            controller.read_sector_data(0, 0, 0, 0, 1, 0).unwrap()[0],
            0x22
        );
        assert_eq!(controller.fdc_1mb().state.drive_has_disk & 0x01, 0x01);
        assert_eq!(controller.fdc_640k().state.drive_has_disk & 0x01, 0x01);
    }

    #[test]
    fn arrival_raises_the_write_protect_line_of_a_read_only_disk() {
        let mut controller = FloppyController::new();
        controller.insert_drive_backed(
            1,
            single_sector_floppy_image(0x11),
            common::MediaBacking::ReadOnly,
            RUNTIME_CYCLE,
            DELAY_CYCLES,
        );
        assert_eq!(controller.fdc_1mb().state.drive_write_protected & 0x02, 0);
        controller.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        assert_eq!(
            controller.fdc_1mb().state.drive_write_protected & 0x02,
            0x02
        );
        assert_eq!(
            controller.fdc_640k().state.drive_write_protected & 0x02,
            0x02
        );

        let edges = controller.eject_drive(1);
        assert!(edges.removed(1));
        assert_eq!(controller.fdc_1mb().state.drive_write_protected & 0x02, 0);
    }

    #[test]
    fn controller_state_keeps_a_disk_on_its_way() {
        let mut controller = FloppyController::new();
        controller.insert_drive(
            0,
            single_sector_floppy_image(0x11),
            None,
            RUNTIME_CYCLE,
            DELAY_CYCLES,
        );
        let state = controller.capture_state().unwrap();
        controller.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        controller.restore_state(state).unwrap();

        assert!(!controller.has_drive(0));
        assert_eq!(
            controller.arrival_cycle(),
            Some(RUNTIME_CYCLE + DELAY_CYCLES)
        );
        controller.complete_arrivals(RUNTIME_CYCLE + DELAY_CYCLES);
        assert!(controller.has_drive(0));
    }

    #[test]
    fn controller_state_rejects_presence_without_mounted_media() {
        let mut source = FloppyController::new();
        source.insert_drive(0, single_sector_floppy_image(0x11), None, 0, 0);
        let mut state = source.capture_state().unwrap();
        let empty = FloppyController::new();
        state.media = empty.media_manifest().unwrap();
        let mut target = FloppyController::new();
        assert!(target.restore_state(state).is_err());
    }
}
