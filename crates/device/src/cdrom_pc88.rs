//! PC-8801-31 CD-ROM interface driving the PC-8801-30 SCSI CD-ROM drive.
//!
//! The PC-8801MC's built-in CD-ROM is a SCSI-1 drive (the PC-8801-30) behind the
//! PC-8801-31 interface board, decoded at I/O ports 0x90-0x9F. The CD-System BIOS
//! bit-bangs the SCSI bus through the status (0x90) and data (0x91) registers, so
//! this module emulates a SCSI *target*: the selection, command, data, status and
//! message phases, plus the small command subset the drive supports (the standard
//! SCSI-1 commands and the NEC vendor audio commands 0xD8-0xDE).
//!
//! This is PC-88 specific and is not shared with the PC-98, whose CD-ROM is ATAPI
//! over the IDE interface (see [`crate::ide`]).

use common::DriveAccessFlag;
use step_synthesis::{Clock, StereoMixer};

use crate::{
    cd_audio::{CdAudioPlayer, CdAudioState},
    cdrom::{CdImage, TrackType},
};

/// Cooked CD-ROM data sector size in bytes.
const DATA_SECTOR_SIZE: usize = 2048;
/// Redbook lead-in offset: absolute MSF frame 150 maps to LBA 0.
const LEAD_IN_FRAMES: u32 = 150;

// Port 0x90 status register bits.
const STATUS_BSY: u8 = 0x80;
const STATUS_REQ: u8 = 0x40;
const STATUS_MSG: u8 = 0x20;
const STATUS_CD: u8 = 0x10;
const STATUS_IO: u8 = 0x08;
const STATUS_DRIVE_ENABLE: u8 = 0x01;
/// Signals masked off the status register while SEL is asserted.
const STATUS_SELECTION_MASK: u8 = STATUS_BSY | STATUS_MSG | STATUS_CD | STATUS_IO;

/// Identifier returned at port 0x99, marking the board as a PC-8801MC CD-ROM.
const BOARD_ID: u8 = 0xCD;
/// Port 0x99 bit 4 selects the CD-ROM BIOS ROM bank.
const ROM_BANK_SELECT: u8 = 0x10;
/// Port 0x9F bit 0 enables the CD-ROM drive.
const CONTROL_DRIVE_ENABLE: u8 = 0x01;
/// Port 0x9F bit 6 enables DMA transfers.
const CONTROL_DMA_ENABLE: u8 = 0x40;
/// Port 0x94 bit 7 asserts SCSI bus reset.
const RESET_ASSERT: u8 = 0x80;

// SCSI status codes.
const SCSI_GOOD: u8 = 0x00;
const SCSI_CHECK_CONDITION: u8 = 0x02;

// SCSI sense keys.
const SENSE_NO_SENSE: u8 = 0x00;
const SENSE_NOT_READY: u8 = 0x02;
const SENSE_ILLEGAL_REQUEST: u8 = 0x05;
const SENSE_UNIT_ATTENTION: u8 = 0x06;

// Additional sense codes.
const ASC_INVALID_COMMAND: u8 = 0x20;
const ASC_INVALID_FIELD_IN_CDB: u8 = 0x24;
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3A;

// Standard SCSI-1 opcodes.
const CMD_TEST_UNIT_READY: u8 = 0x00;
const CMD_REQUEST_SENSE: u8 = 0x03;
const CMD_READ_6: u8 = 0x08;
const CMD_INQUIRY: u8 = 0x12;
const CMD_MODE_SELECT_6: u8 = 0x15;
const CMD_START_STOP_UNIT: u8 = 0x1B;
const CMD_PREVENT_ALLOW_REMOVAL: u8 = 0x1E;
const CMD_READ_CAPACITY: u8 = 0x25;
const CMD_READ_10: u8 = 0x28;
const CMD_READ_TOC: u8 = 0x43;

// NEC vendor opcodes (all 10-byte CDBs).
const CMD_NEC_AUDIO_START: u8 = 0xD8;
const CMD_NEC_AUDIO_END: u8 = 0xD9;
const CMD_NEC_PAUSE: u8 = 0xDA;
const CMD_NEC_GET_SUBQ: u8 = 0xDD;
const CMD_NEC_GET_DIR_INFO: u8 = 0xDE;

/// NEC play mode that stops the playback or only sets a position.
const PLAY_MODE_STOP: u8 = 0;
/// NEC play mode that repeats the range.
const PLAY_MODE_REPEAT: u8 = 1;
/// NEC play mode that plays the range once.
const PLAY_MODE_ONCE: u8 = 3;

/// SCSI bus phase from the target's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No active nexus; BSY deasserted.
    BusFree,
    /// Receiving the command descriptor block from the initiator.
    Command,
    /// Sending command response data to the initiator.
    DataIn,
    /// Receiving parameter data from the initiator (MODE SELECT).
    DataOut,
    /// Sending the one-byte status code.
    Status,
    /// Sending the COMMAND COMPLETE message byte.
    MessageIn,
}

/// CD-DA playback status reported through the NEC SUBQ command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStatus {
    Off,
    Playing,
    Paused,
}

save_state::runtime_state! {
/// Mutable PC-88 CD-ROM electronics and audio state.
#[derive(Clone)]
pub struct Pc88CdromState {
    media_identity: Option<save_state::ResourceIdentity>,
    audio: CdAudioPlayer,
    phase: u8,
    request: bool,
    select_line: bool,
    command: [u8; 16],
    command_length: usize,
    command_position: usize,
    data: Vec<u8>,
    data_position: usize,
    data_out_remaining: usize,
    status_code: u8,
    sense_key: u8,
    sense_asc: u8,
    sense_ascq: u8,
    drive_enable: bool,
    dma_enable: bool,
    clock_heartbeat: bool,
    audio_status: u8,
    audio_play_mode: u8,
    start_frame: u32,
    current_frame: u32,
    end_frame: u32,
    last_frame: u32,
}}

/// PC-8801-31 CD-ROM interface and PC-8801-30 SCSI CD-ROM drive.
pub struct Pc88Cdrom {
    image: Option<CdImage>,
    audio: CdAudioPlayer,

    phase: Phase,
    request: bool,
    select_line: bool,

    command: [u8; 16],
    command_length: usize,
    command_position: usize,

    data: Vec<u8>,
    data_position: usize,
    data_out_remaining: usize,
    status_code: u8,

    sense_key: u8,
    sense_asc: u8,
    sense_ascq: u8,

    drive_enable: bool,
    dma_enable: bool,
    clock_heartbeat: bool,

    audio_status: AudioStatus,
    audio_play_mode: u8,
    start_frame: u32,
    current_frame: u32,
    end_frame: u32,
    last_frame: u32,
    /// Sticky flag of a data sector read from the disc.
    access: DriveAccessFlag,
}

impl Pc88Cdrom {
    /// Creates the controller without a disc. `cycle_clock` is the clock of all cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            image: None,
            audio: CdAudioPlayer::new(cycle_clock),
            phase: Phase::BusFree,
            request: false,
            select_line: false,
            command: [0; 16],
            command_length: 0,
            command_position: 0,
            data: Vec::new(),
            data_position: 0,
            data_out_remaining: 0,
            status_code: SCSI_GOOD,
            sense_key: SENSE_NO_SENSE,
            sense_asc: 0,
            sense_ascq: 0,
            drive_enable: false,
            dma_enable: false,
            clock_heartbeat: false,
            audio_status: AudioStatus::Off,
            audio_play_mode: PLAY_MODE_STOP,
            start_frame: 0,
            current_frame: 0,
            end_frame: 0,
            last_frame: 0,
            access: DriveAccessFlag::new(),
        }
    }

    /// Returns whether a data sector was read from the disc since the last
    /// call and clears the record.
    pub fn take_drive_access(&self) -> bool {
        self.access.take()
    }

    /// Inserts a disc image.
    pub fn insert(&mut self, image: CdImage, current_cycle: u64) {
        self.audio.reset(self.image.as_ref(), current_cycle);
        self.last_frame = image.total_sectors();
        self.image = Some(image);
        self.sense_key = SENSE_UNIT_ATTENTION;
        self.audio_status = AudioStatus::Off;
    }

    /// Removes the current disc image, if any.
    pub fn eject(&mut self, current_cycle: u64) {
        self.audio.reset(self.image.as_ref(), current_cycle);
        self.image = None;
        self.audio_status = AudioStatus::Off;
        self.sense_key = SENSE_UNIT_ATTENTION;
    }

    /// Whether a disc image is loaded.
    pub fn has_disc(&self) -> bool {
        self.image.is_some()
    }

    /// Returns the identity of the mounted disc.
    pub fn media_identity(&self) -> Option<save_state::ResourceIdentity> {
        self.image.as_ref().map(CdImage::identity)
    }

    /// Returns the normalized configured path of the mounted disc.
    pub fn media_source_path(&self) -> Option<&save_state::MediaSourcePath> {
        self.image.as_ref().and_then(CdImage::source_path)
    }

    /// Captures the controller without copying mounted disc data.
    pub fn capture_state(&self) -> Pc88CdromState {
        Pc88CdromState {
            media_identity: self.media_identity(),
            audio: self.audio.clone(),
            phase: self.phase as u8,
            request: self.request,
            select_line: self.select_line,
            command: self.command,
            command_length: self.command_length,
            command_position: self.command_position,
            data: self.data.clone(),
            data_position: self.data_position,
            data_out_remaining: self.data_out_remaining,
            status_code: self.status_code,
            sense_key: self.sense_key,
            sense_asc: self.sense_asc,
            sense_ascq: self.sense_ascq,
            drive_enable: self.drive_enable,
            dma_enable: self.dma_enable,
            clock_heartbeat: self.clock_heartbeat,
            audio_status: self.audio_status as u8,
            audio_play_mode: self.audio_play_mode,
            start_frame: self.start_frame,
            current_frame: self.current_frame,
            end_frame: self.end_frame,
            last_frame: self.last_frame,
        }
    }

    /// Restores controller electronics while retaining the mounted disc.
    pub fn restore_state(
        &mut self,
        state: Pc88CdromState,
    ) -> Result<(), save_state::StateValidationError> {
        if state.media_identity != self.media_identity()
            || state.command_length > state.command.len()
            || state.command_position > state.command_length
            || state.data_position > state.data.len()
            || state.audio_play_mode > PLAY_MODE_ONCE
        {
            return Err(save_state::StateValidationError::new(
                "PC-88 CD-ROM state is invalid",
            ));
        }
        let phase = match state.phase {
            0 => Phase::BusFree,
            1 => Phase::Command,
            2 => Phase::DataIn,
            3 => Phase::DataOut,
            4 => Phase::Status,
            5 => Phase::MessageIn,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "PC-88 CD-ROM phase is invalid",
                ));
            }
        };
        let audio_status = match state.audio_status {
            0 => AudioStatus::Off,
            1 => AudioStatus::Playing,
            2 => AudioStatus::Paused,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "PC-88 CD-ROM audio status is invalid",
                ));
            }
        };
        self.audio.restore_state(state.audio)?;
        self.phase = phase;
        self.request = state.request;
        self.select_line = state.select_line;
        self.command = state.command;
        self.command_length = state.command_length;
        self.command_position = state.command_position;
        self.data = state.data;
        self.data_position = state.data_position;
        self.data_out_remaining = state.data_out_remaining;
        self.status_code = state.status_code;
        self.sense_key = state.sense_key;
        self.sense_asc = state.sense_asc;
        self.sense_ascq = state.sense_ascq;
        self.drive_enable = state.drive_enable;
        self.dma_enable = state.dma_enable;
        self.clock_heartbeat = state.clock_heartbeat;
        self.audio_status = audio_status;
        self.audio_play_mode = state.audio_play_mode;
        self.start_frame = state.start_frame;
        self.current_frame = state.current_frame;
        self.end_frame = state.end_frame;
        self.last_frame = state.last_frame;
        Ok(())
    }

    /// Writes the CD audio before the end of the open block of `mixer`.
    pub fn write_audio(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.audio.write(self.image.as_ref(), mixer, gain);
    }

    /// Returns the audio status at `current_cycle`.
    fn audio_status(&self, current_cycle: u64) -> AudioStatus {
        match self.audio.state(current_cycle) {
            CdAudioState::Stopped => AudioStatus::Off,
            CdAudioState::Playing | CdAudioState::Paused => self.audio_status,
        }
    }

    /// Port 0x90 read: SCSI bus status.
    pub fn read_status(&self) -> u8 {
        let mut value = if self.drive_enable {
            STATUS_DRIVE_ENABLE
        } else {
            0
        };
        if self.phase != Phase::BusFree {
            value |= STATUS_BSY;
        }
        if self.request {
            value |= STATUS_REQ;
        }
        value |= match self.phase {
            Phase::BusFree => 0,
            Phase::Command => STATUS_CD,
            Phase::DataIn => STATUS_IO,
            Phase::DataOut => 0,
            Phase::Status => STATUS_CD | STATUS_IO,
            Phase::MessageIn => STATUS_MSG | STATUS_CD | STATUS_IO,
        };
        if self.select_line {
            value &= !STATUS_SELECTION_MASK;
        }
        value
    }

    /// Port 0x90 write: SCSI SELECT control (bit 0).
    pub fn write_select(&mut self, value: u8) {
        if value & 0x01 != 0 {
            if self.drive_enable {
                self.select_line = true;
                self.begin_selection();
            }
        } else {
            self.select_line = false;
        }
    }

    /// Port 0x91 read: one byte from the SCSI data bus, advancing the phase.
    pub fn read_data(&mut self) -> u8 {
        match self.phase {
            Phase::DataIn => {
                let byte = self.data.get(self.data_position).copied().unwrap_or(0);
                self.data_position += 1;
                if self.data_position >= self.data.len() {
                    self.enter_status();
                }
                byte
            }
            Phase::Status => {
                let byte = self.status_code;
                self.phase = Phase::MessageIn;
                self.request = true;
                byte
            }
            Phase::MessageIn => {
                self.phase = Phase::BusFree;
                self.request = false;
                0x00
            }
            _ => 0xFF,
        }
    }

    /// Port 0x91 write: one byte to the SCSI data bus, advancing the phase.
    pub fn write_data(&mut self, value: u8, current_cycle: u64) {
        match self.phase {
            Phase::Command => {
                if self.command_position < self.command.len() {
                    self.command[self.command_position] = value;
                }
                if self.command_position == 0 {
                    self.command_length = command_length(value);
                }
                self.command_position += 1;
                if self.command_position >= self.command_length {
                    self.execute_command(current_cycle);
                }
            }
            Phase::DataOut => {
                if self.data_out_remaining > 0 {
                    self.data_out_remaining -= 1;
                }
                if self.data_out_remaining == 0 {
                    self.enter_status();
                }
            }
            _ => {}
        }
    }

    /// Port 0x94 write: SCSI bus reset (bit 7).
    pub fn write_reset(&mut self, value: u8, current_cycle: u64) {
        if value & RESET_ASSERT != 0 {
            self.phase = Phase::BusFree;
            self.request = false;
            self.select_line = false;
            self.command_position = 0;
            self.data.clear();
            self.data_position = 0;
            self.data_out_remaining = 0;
            self.audio.reset(self.image.as_ref(), current_cycle);
            self.audio_status = AudioStatus::Off;
        }
    }

    /// Port 0x98 read: motor/board clock heartbeat. Toggles bit 7 while a disc is
    /// present (the motor runs); reads 0 otherwise.
    pub fn read_clock(&mut self) -> u8 {
        if !self.has_disc() {
            return 0;
        }
        self.clock_heartbeat = !self.clock_heartbeat;
        if self.clock_heartbeat { 0x80 } else { 0x00 }
    }

    /// Port 0x98 write: CD-DA fader control (bits 0-2).
    pub fn write_fader(&mut self, value: u8, current_cycle: u64) {
        // Bits 1-2 select the action; the ramp duration in bit 0 is approximated
        // by jumping straight to the target gain.
        let gain = match (value >> 1) & 0x03 {
            0 => 1.0, // enable
            1 => 0.0, // disable
            2 => 1.0, // fade-in (target full)
            _ => 0.0, // fade-out (target silent)
        };
        self.audio
            .set_gain(self.image.as_ref(), [gain; 2], current_cycle);
    }

    /// Port 0x99 read: board identifier.
    pub fn read_id(&self) -> u8 {
        BOARD_ID
    }

    /// Port 0x99 write: CD-ROM BIOS ROM bank select. Returns the new bank-enable
    /// state (bit 4) so the bus can update the memory mapping.
    pub fn write_rom_bank(&mut self, value: u8) -> bool {
        value & ROM_BANK_SELECT != 0
    }

    /// Port 0x9B / 0x9D read: CD-DA channel volume meter (cosmetic).
    pub fn read_volume_meter(&self, _channel: usize) -> u8 {
        0x00
    }

    /// Port 0x9F write: drive enable (bit 0) and DMA enable (bit 6).
    pub fn write_control(&mut self, value: u8) {
        self.dma_enable = value & CONTROL_DMA_ENABLE != 0;
        self.drive_enable = value & CONTROL_DRIVE_ENABLE != 0;
    }

    /// Whether a DMA byte is available for transfer on channel 1. True only when
    /// DMA is enabled and the target is presenting read data.
    pub fn dma_request(&self) -> bool {
        self.dma_enable && self.phase == Phase::DataIn && self.request
    }

    /// Reads one DMA byte (mirrors the data port read used by DMA channel 1).
    pub fn dma_read_byte(&mut self) -> u8 {
        self.read_data()
    }

    fn begin_selection(&mut self) {
        self.phase = Phase::Command;
        self.command_position = 0;
        self.command_length = self.command.len();
        self.request = true;
    }

    fn enter_status(&mut self) {
        self.phase = Phase::Status;
        self.request = true;
    }

    fn set_sense(&mut self, key: u8, asc: u8, ascq: u8) {
        self.sense_key = key;
        self.sense_asc = asc;
        self.sense_ascq = ascq;
    }

    fn complete_good(&mut self) {
        self.status_code = SCSI_GOOD;
        self.enter_status();
    }

    fn complete_check(&mut self, key: u8, asc: u8, ascq: u8) {
        self.set_sense(key, asc, ascq);
        self.status_code = SCSI_CHECK_CONDITION;
        self.enter_status();
    }

    fn return_no_disc(&mut self) {
        self.complete_check(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, 0x00);
    }

    /// Sets up the DATA IN phase from the bytes currently in `self.data`.
    fn send_data(&mut self, length: usize) {
        self.data.truncate(length);
        self.data_position = 0;
        self.status_code = SCSI_GOOD;
        if self.data.is_empty() {
            self.enter_status();
        } else {
            self.phase = Phase::DataIn;
            self.request = true;
        }
    }

    fn execute_command(&mut self, current_cycle: u64) {
        let opcode = self.command[0];
        self.data.clear();
        self.data_position = 0;
        match opcode {
            CMD_TEST_UNIT_READY => {
                if self.has_disc() {
                    self.complete_good();
                } else {
                    self.return_no_disc();
                }
            }
            CMD_REQUEST_SENSE => self.cmd_request_sense(),
            CMD_INQUIRY => self.cmd_inquiry(),
            CMD_MODE_SELECT_6 => self.cmd_mode_select_6(),
            CMD_START_STOP_UNIT => self.complete_good(),
            CMD_PREVENT_ALLOW_REMOVAL => self.complete_good(),
            CMD_READ_CAPACITY => self.cmd_read_capacity(),
            CMD_READ_6 | CMD_READ_10 => self.cmd_read(),
            CMD_READ_TOC => self.cmd_read_toc(),
            CMD_NEC_AUDIO_START => self.cmd_nec_audio_start(current_cycle),
            CMD_NEC_AUDIO_END => self.cmd_nec_audio_end(current_cycle),
            CMD_NEC_PAUSE => self.cmd_nec_pause(current_cycle),
            CMD_NEC_GET_SUBQ => self.cmd_nec_get_subq(current_cycle),
            CMD_NEC_GET_DIR_INFO => self.cmd_nec_get_dir_info(),
            _ => self.complete_check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_COMMAND, 0x00),
        }
    }

    fn cmd_request_sense(&mut self) {
        let allocation = self.command[4] as usize;
        let mut sense = vec![0u8; 18];
        sense[0] = 0x70; // Current error, fixed format.
        sense[2] = self.sense_key;
        sense[7] = 10; // Additional sense length.
        sense[12] = self.sense_asc;
        sense[13] = self.sense_ascq;
        self.data = sense;
        self.sense_key = SENSE_NO_SENSE;
        self.sense_asc = 0;
        self.sense_ascq = 0;
        let length = if allocation == 0 {
            self.data.len()
        } else {
            allocation.min(self.data.len())
        };
        self.send_data(length);
    }

    fn cmd_inquiry(&mut self) {
        let allocation = self.command[4] as usize;
        let mut inquiry = vec![0u8; 36];
        inquiry[0] = 0x05; // CD-ROM device.
        inquiry[1] = 0x80; // Removable medium.
        inquiry[2] = 0x01; // SCSI-1 compliance.
        inquiry[3] = 0x01;
        inquiry[4] = 0x1F; // Additional length.
        inquiry[8..16].copy_from_slice(b"NEC     ");
        inquiry[16..32].copy_from_slice(b"CD-ROM DRIVE    ");
        inquiry[32..36].copy_from_slice(b"1.0 ");
        self.data = inquiry;
        let length = if allocation == 0 {
            self.data.len()
        } else {
            allocation.min(self.data.len())
        };
        self.send_data(length);
    }

    fn cmd_mode_select_6(&mut self) {
        // The PC-8801-30 expects one parameter byte more than the CDB declares.
        let length = self.command[4] as usize + 1;
        if length == 0 {
            self.complete_good();
        } else {
            self.data_out_remaining = length;
            self.status_code = SCSI_GOOD;
            self.phase = Phase::DataOut;
            self.request = true;
        }
    }

    fn cmd_read_capacity(&mut self) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let last_block = self.total_sectors().saturating_sub(1);
        let mut buffer = vec![0u8; 8];
        buffer[0..4].copy_from_slice(&last_block.to_be_bytes());
        buffer[4..8].copy_from_slice(&(DATA_SECTOR_SIZE as u32).to_be_bytes());
        self.data = buffer;
        self.send_data(8);
    }

    fn cmd_read(&mut self) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let (lba, blocks) = if self.command[0] == CMD_READ_6 {
            let lba = (u32::from(self.command[1] & 0x1F) << 16)
                | (u32::from(self.command[2]) << 8)
                | u32::from(self.command[3]);
            let blocks = if self.command[4] == 0 {
                256
            } else {
                u32::from(self.command[4])
            };
            (lba, blocks)
        } else {
            let lba = u32::from_be_bytes([
                self.command[2],
                self.command[3],
                self.command[4],
                self.command[5],
            ]);
            let blocks = u32::from(u16::from_be_bytes([self.command[7], self.command[8]]));
            (lba, blocks)
        };

        let image = self.image.as_ref().unwrap();
        let readable_sectors = image.readable_sectors(lba, blocks);
        let mut buffer = Vec::with_capacity(readable_sectors as usize * DATA_SECTOR_SIZE);
        for index in 0..blocks {
            let offset = buffer.len();
            buffer.resize(offset + DATA_SECTOR_SIZE, 0);
            let sector = lba.saturating_add(index);
            if image.read_sector(sector, &mut buffer[offset..]).is_none() {
                self.complete_check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00);
                return;
            }
            self.access.record();
        }
        let length = buffer.len();
        self.data = buffer;
        self.send_data(length);
    }

    fn cmd_read_toc(&mut self) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let msf = self.command[1] & 0x02 != 0;
        let allocation = u16::from_be_bytes([self.command[7], self.command[8]]) as usize;
        let start_track = self.command[6];

        let image = self.image.as_ref().unwrap();
        let last_track = image.track_count();

        let mut buffer = vec![0u8; 4];
        buffer[2] = 1; // First track.
        buffer[3] = last_track; // Last track.

        let begin = if start_track == 0 { 1 } else { start_track };
        for number in begin..=last_track {
            if let Some(track) = image.track(number) {
                let control = track_control(track.track_type);
                let position = self.encode_lba(track.start_lba, msf);
                buffer.extend_from_slice(&[0x00, control, number, 0x00]);
                buffer.extend_from_slice(&position.to_be_bytes());
            }
        }
        // Lead-out entry (track 0xAA).
        let lead_out = self.encode_lba(self.total_sectors(), msf);
        buffer.extend_from_slice(&[0x00, 0x14, 0xAA, 0x00]);
        buffer.extend_from_slice(&lead_out.to_be_bytes());

        let total_length = buffer.len();
        let data_length = (total_length - 2) as u16;
        buffer[0..2].copy_from_slice(&data_length.to_be_bytes());

        self.data = buffer;
        let length = if allocation == 0 {
            total_length
        } else {
            allocation.min(total_length)
        };
        self.send_data(length);
    }

    fn cmd_nec_audio_start(&mut self, current_cycle: u64) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let Some(frame) = self.nec_position(&self.command.clone()) else {
            self.complete_check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00);
            return;
        };
        self.start_frame = frame;
        self.current_frame = frame;
        self.audio_status = AudioStatus::Paused;

        let play_mode = self.command[1] & 0x03;
        if play_mode != PLAY_MODE_STOP {
            // Play once to the end of the disc until an end position arrives.
            self.end_frame = self.last_frame;
            self.audio_play_mode = if play_mode == PLAY_MODE_REPEAT {
                PLAY_MODE_ONCE
            } else {
                play_mode
            };
            self.start_audio(current_cycle);
        } else {
            // Position only; the end-position command will start playback.
            self.audio.pause(self.image.as_ref(), current_cycle);
            self.audio_play_mode = PLAY_MODE_ONCE;
        }
        self.complete_good();
    }

    fn cmd_nec_audio_end(&mut self, current_cycle: u64) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let Some(frame) = self.nec_position(&self.command.clone()) else {
            self.complete_check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00);
            return;
        };
        self.end_frame = self.audio_end_frame(frame);
        self.audio_play_mode = self.command[1] & 0x03;

        if self.audio_play_mode != PLAY_MODE_STOP {
            self.start_audio(current_cycle);
        } else {
            self.audio.reset(self.image.as_ref(), current_cycle);
            self.audio_status = AudioStatus::Off;
            self.end_frame = self.last_frame;
        }
        self.complete_good();
    }

    fn cmd_nec_pause(&mut self, current_cycle: u64) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        if self.audio_status(current_cycle) != AudioStatus::Off {
            self.current_frame = self.audio.next_lba(current_cycle);
            self.audio.pause(self.image.as_ref(), current_cycle);
            self.audio_status = AudioStatus::Paused;
        }
        self.complete_good();
    }

    fn cmd_nec_get_subq(&mut self, current_cycle: u64) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let audio_status = self.audio_status(current_cycle);
        let frame = match audio_status {
            AudioStatus::Off => self.current_frame,
            _ => self.audio.current_position(current_cycle).0,
        };
        let status = match audio_status {
            AudioStatus::Playing => 0x00,
            AudioStatus::Paused => 0x02,
            AudioStatus::Off => 0x03,
        };

        let image = self.image.as_ref().unwrap();
        let track = image.track_with_pregap_for_lba(frame);
        let track_number = track.map_or(1, |track| track.number);
        let track_start = track.map_or(0, |track| track.start_lba);
        let control = track.map_or(0x14, |track| track_control(track.track_type));
        // The relative time counts down to zero in a pregap.
        let (rel_m, rel_s, rel_f) = lba_to_msf(frame.abs_diff(track_start));
        let (abs_m, abs_s, abs_f) = lba_to_msf(frame + LEAD_IN_FRAMES);

        let mut buffer = vec![0u8; 10];
        buffer[0] = status;
        buffer[1] = (control << 4) | 0x01;
        buffer[2] = dec_to_bcd(track_number);
        buffer[3] = u8::from(frame >= track_start); // Index.
        buffer[4] = dec_to_bcd(rel_m);
        buffer[5] = dec_to_bcd(rel_s);
        buffer[6] = dec_to_bcd(rel_f);
        buffer[7] = dec_to_bcd(abs_m);
        buffer[8] = dec_to_bcd(abs_s);
        buffer[9] = dec_to_bcd(abs_f);
        self.data = buffer;
        self.send_data(10);
    }

    fn cmd_nec_get_dir_info(&mut self) {
        if !self.has_disc() {
            self.return_no_disc();
            return;
        }
        let image = self.image.as_ref().unwrap();
        let last_track = image.track_count();
        let mut buffer = vec![0u8; 4];
        match self.command[1] {
            0x00 => {
                buffer[0] = dec_to_bcd(1);
                buffer[1] = dec_to_bcd(last_track);
            }
            0x01 => {
                let (m, s, f) = lba_to_msf(self.total_sectors());
                buffer[0] = dec_to_bcd(m);
                buffer[1] = dec_to_bcd(s);
                buffer[2] = dec_to_bcd(f);
            }
            0x02 => {
                let (frame, track_type) = if self.command[2] == 0xAA {
                    (self.total_sectors(), TrackType::Data)
                } else {
                    let number = bcd_to_dec(self.command[2]).max(1);
                    match image.track(number) {
                        Some(track) => (track.start_lba, track.track_type),
                        None => (0, TrackType::Data),
                    }
                };
                let (m, s, f) = lba_to_msf(frame + LEAD_IN_FRAMES);
                buffer[0] = dec_to_bcd(m);
                buffer[1] = dec_to_bcd(s);
                buffer[2] = dec_to_bcd(f);
                buffer[3] = match track_type {
                    TrackType::Data => 0x04,
                    TrackType::Audio => 0x00,
                };
            }
            _ => {
                self.complete_check(SENSE_ILLEGAL_REQUEST, ASC_INVALID_FIELD_IN_CDB, 0x00);
                return;
            }
        }
        self.data = buffer;
        self.send_data(4);
    }

    /// Starts CD-DA playback from the current position to the end position. In
    /// repeat mode the playback continues at the start position without a gap each
    /// time it reaches the end position. An empty range ends the playback.
    fn start_audio(&mut self, current_cycle: u64) {
        let image = self.image.as_ref();
        let end_frame = self.end_frame.min(self.last_frame);
        if self.audio_play_mode == PLAY_MODE_REPEAT {
            let first_frame = if self.current_frame < end_frame {
                self.current_frame
            } else {
                self.start_frame
            };
            self.audio.play_repeating(
                image,
                first_frame,
                end_frame,
                self.start_frame,
                current_cycle,
            );
        } else {
            self.audio.play(
                image,
                self.current_frame,
                end_frame.saturating_sub(self.current_frame),
                current_cycle,
            );
        }
        self.audio_status = AudioStatus::Playing;
    }

    /// Decodes a NEC audio start/stop position CDB into an absolute LBA.
    fn nec_position(&self, command: &[u8; 16]) -> Option<u32> {
        match command[9] & 0xC0 {
            0x00 => Some(
                (u32::from(command[3]) << 16)
                    | (u32::from(command[4]) << 8)
                    | u32::from(command[5]),
            ),
            0x40 => {
                let minutes = u32::from(bcd_to_dec(command[2]));
                let seconds = u32::from(bcd_to_dec(command[3]));
                let frames = u32::from(bcd_to_dec(command[4]));
                let total = frames + 75 * (seconds + minutes * 60);
                Some(total.saturating_sub(LEAD_IN_FRAMES))
            }
            0x80 => {
                let number = bcd_to_dec(command[2]).max(1);
                self.image
                    .as_ref()
                    .and_then(|image| image.track(number))
                    .map(|track| track.start_lba)
            }
            _ => None,
        }
    }

    /// Returns the end of the audio range for an end position. A position in
    /// the pregap or at the start of a track ends the range at the pregap start.
    fn audio_end_frame(&self, frame: u32) -> u32 {
        self.image
            .as_ref()
            .and_then(|image| {
                image
                    .tracks()
                    .iter()
                    .find(|track| track.pregap_lba < frame && frame <= track.start_lba)
            })
            .map_or(frame, |track| track.pregap_lba)
    }

    fn total_sectors(&self) -> u32 {
        self.image.as_ref().map_or(0, |image| image.total_sectors())
    }

    /// Encodes an LBA for a TOC entry: as packed MSF (absolute) or raw LBA.
    fn encode_lba(&self, lba: u32, msf: bool) -> u32 {
        if msf {
            let (m, s, f) = lba_to_msf(lba + LEAD_IN_FRAMES);
            (u32::from(m) << 16) | (u32::from(s) << 8) | u32::from(f)
        } else {
            lba
        }
    }
}

/// Returns the CDB length in bytes for a SCSI opcode.
fn command_length(opcode: u8) -> usize {
    match opcode {
        CMD_NEC_AUDIO_START..=CMD_NEC_GET_DIR_INFO => 10,
        _ => match (opcode >> 5) & 0x07 {
            0 => 6,
            1 | 2 => 10,
            4 => 16,
            5 => 12,
            _ => 6,
        },
    }
}

/// TOC ADR/control byte for a track type (data = 0x14, audio = 0x10).
fn track_control(track_type: TrackType) -> u8 {
    match track_type {
        TrackType::Data => 0x14,
        TrackType::Audio => 0x10,
    }
}

/// Converts an LBA to minute/second/frame components (75 frames per second).
fn lba_to_msf(lba: u32) -> (u8, u8, u8) {
    let minutes = lba / (75 * 60);
    let seconds = (lba / 75) % 60;
    let frames = lba % 75;
    (minutes as u8, seconds as u8, frames as u8)
}

fn dec_to_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

fn bcd_to_dec(value: u8) -> u8 {
    (value >> 4) * 10 + (value & 0x0F)
}

#[cfg(test)]
mod tests {
    use step_synthesis::{Rate, StereoMixerState};
    use test_support::allocation::count_allocated_bytes;

    use super::*;

    const CYCLE_HERTZ: u64 = 4_000_000;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ as u32));
    /// Cycles of a CD sector, rounded up.
    const SECTOR_CYCLES: u64 = CYCLE_HERTZ.div_ceil(75);
    /// CD samples of a sector.
    const SAMPLES_PER_SECTOR: u64 = 588;
    /// Output frames of a sector.
    const FRAMES_PER_SECTOR: usize = 640;
    /// Highest number of output frames between a sound and its end in the output.
    const MAXIMUM_DELAY_FRAMES: usize = 96;

    /// Builds a disc with a data track of 16 sectors and an audio track of 75
    /// sectors.
    fn mixed_image() -> CdImage {
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:00:16\n";
        let mut bin = vec![0u8; 16 * 2048 + 75 * 2352];
        for (index, byte) in bin[16 * 2048..].iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        CdImage::from_cue_files(cue, vec![bin]).unwrap()
    }

    fn ready_cdrom() -> Drive {
        let mut cdrom = Drive::new(CYCLE_HERTZ);
        cdrom.insert(mixed_image(), 0);
        cdrom.write_control(CONTROL_DRIVE_ENABLE);
        cdrom
    }

    /// A drive with the cycle of its commands and a mixer for its sound.
    struct Drive {
        cdrom: Pc88Cdrom,
        cycle_hertz: u64,
        /// Cycle of the commands and end of the collected sound.
        cycle: u64,
        mixer: StereoMixer,
        /// Sectors of sound since cycle 0.
        sectors: u64,
    }

    /// Captured drive with its time and its mixer.
    type DriveState = (Pc88CdromState, u64, StereoMixerState, u64);

    impl Drive {
        /// Creates a drive without a disc and with a cycle clock of `cycle_hertz`.
        fn new(cycle_hertz: u64) -> Self {
            Self {
                cdrom: Pc88Cdrom::new(Clock::new(Rate::from_hertz(cycle_hertz as u32))),
                cycle_hertz,
                cycle: 0,
                mixer: StereoMixer::default(),
                sectors: 0,
            }
        }

        fn capture(&self) -> DriveState {
            let mixer = self.mixer.capture_state();
            (self.cdrom.capture_state(), self.cycle, mixer, self.sectors)
        }

        fn restore(&mut self, (cdrom, cycle, mixer, sectors): DriveState) {
            self.cdrom.restore_state(cdrom).unwrap();
            self.mixer.restore_state(mixer).unwrap();
            self.cycle = cycle;
            self.sectors = sectors;
        }
    }

    impl std::ops::Deref for Drive {
        type Target = Pc88Cdrom;

        fn deref(&self) -> &Pc88Cdrom {
            &self.cdrom
        }
    }

    impl std::ops::DerefMut for Drive {
        fn deref_mut(&mut self) -> &mut Pc88Cdrom {
            &mut self.cdrom
        }
    }

    /// Runs `command` at `cycle` and returns the status byte and the data.
    fn run_command_at(cdrom: &mut Pc88Cdrom, command: &[u8], cycle: u64) -> (u8, Vec<u8>) {
        cdrom.write_select(0x01);
        cdrom.write_select(0x00);
        for &byte in command {
            cdrom.write_data(byte, cycle);
        }
        let mut data = Vec::new();
        while cdrom.phase == Phase::DataIn {
            data.push(cdrom.read_data());
        }
        let status = cdrom.read_data();
        cdrom.read_data();
        (status, data)
    }

    /// Selects the target, sends `command` at the cycle of the drive and returns the bytes of the
    /// data phase and the status byte.
    fn run_data_command(cdrom: &mut Drive, command: &[u8]) -> (Vec<u8>, u8) {
        let cycle = cdrom.cycle;
        let (status, data) = run_command_at(cdrom, command, cycle);
        (data, status)
    }

    /// Runs `command` and returns the status byte.
    fn run_command(cdrom: &mut Drive, command: &[u8]) -> u8 {
        run_data_command(cdrom, command).1
    }

    /// Sends a NEC audio position command with a frame number.
    fn audio_command(cdrom: &mut Drive, opcode: u8, play_mode: u8, frame: u8) {
        let command = [opcode, play_mode, 0, 0, 0, frame, 0, 0, 0, 0];
        assert_eq!(run_command(cdrom, &command), SCSI_GOOD);
    }

    /// Plays the frames from `start` up to `end` in `play_mode`.
    fn play_range(cdrom: &mut Drive, start: u8, end: u8, play_mode: u8) {
        audio_command(cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_STOP, start);
        audio_command(cdrom, CMD_NEC_AUDIO_END, play_mode, end);
    }

    /// Sends the NEC pause command.
    fn pause(cdrom: &mut Drive) {
        let command = [CMD_NEC_PAUSE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(run_command(cdrom, &command), SCSI_GOOD);
    }

    /// Returns the audio status byte and the absolute frame of the SUBQ data.
    fn audio_position(cdrom: &mut Drive) -> (u8, u32) {
        let command = [CMD_NEC_GET_SUBQ, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0];
        let (data, status) = run_data_command(cdrom, &command);
        assert_eq!(status, SCSI_GOOD);
        let [minutes, seconds, frames] = [data[7], data[8], data[9]].map(bcd_to_dec);
        let total = u32::from(frames) + 75 * (u32::from(seconds) + 60 * u32::from(minutes));
        (data[0], total - LEAD_IN_FRAMES)
    }

    /// Advances the drive by `sectors` CD sectors of sound and returns the output of this time in
    /// one buffer.
    fn samples(cdrom: &mut Drive, sectors: usize) -> Vec<f32> {
        cdrom.sectors += sectors as u64;
        let samples = cdrom.sectors * SAMPLES_PER_SECTOR;
        cdrom.cycle = (samples * cdrom.cycle_hertz).div_ceil(44_100) - 1;
        let Drive {
            cdrom: drive,
            cycle,
            mixer,
            cycle_hertz,
            ..
        } = cdrom;
        mixer.open_block(Clock::new(Rate::from_hertz(*cycle_hertz as u32)).time(*cycle));
        drive.write_audio(mixer, 1.0);
        let mut output = vec![0.0; (sectors + 1) * FRAMES_PER_SECTOR * 2];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    /// Whether `output` is silent after the sound before its start.
    fn is_silent(output: &[f32]) -> bool {
        output[2 * MAXIMUM_DELAY_FRAMES..]
            .iter()
            .all(|&sample| sample == 0.0)
    }

    /// Checks that the playback fills `sectors` CD sectors and then stops.
    fn assert_plays_sectors(cdrom: &mut Drive, sectors: usize) {
        let output = samples(cdrom, sectors + 2);
        let (played, silent) = output.split_at(sectors * FRAMES_PER_SECTOR * 2);
        let last_sector = &played[(sectors - 1) * FRAMES_PER_SECTOR * 2..];
        assert!(last_sector.iter().any(|&sample| sample != 0.0));
        assert!(is_silent(silent));
        assert_eq!(audio_position(cdrom).0, 0x03);
    }

    /// Returns a drive with a disc of the layout `cue` that holds the sectors
    /// `frames` of `mixed_image`.
    fn cdrom_with_sectors(cue: &str, frames: impl IntoIterator<Item = u32>) -> Drive {
        cdrom_with_sectors_at(cue, frames, CYCLE_HERTZ)
    }

    /// Returns a drive of `cdrom_with_sectors` with a cycle clock of `cycle_hertz`.
    fn cdrom_with_sectors_at(
        cue: &str,
        frames: impl IntoIterator<Item = u32>,
        cycle_hertz: u64,
    ) -> Drive {
        let image = mixed_image();
        let mut bin = Vec::new();
        for frame in frames {
            let mut sector = [0; 2352];
            image.read_sector_raw(frame, &mut sector).unwrap();
            bin.extend_from_slice(&sector);
        }
        let mut cdrom = Drive::new(cycle_hertz);
        cdrom.insert(CdImage::from_cue_files(cue, vec![bin]).unwrap(), 0);
        cdrom.write_control(CONTROL_DRIVE_ENABLE);
        cdrom
    }

    /// Returns a drive with a disc whose track 1 holds the frames 0 to 9 and
    /// whose track 2 has a pregap at frame 10 and its start at frame 14.
    fn pregap_cdrom() -> Drive {
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 00 00:00:10\n    INDEX 01 00:00:14\n";
        cdrom_with_sectors(cue, 20..40)
    }

    /// Returns the end commands for the start of track 2 of `pregap_cdrom` in
    /// the track, MSF and LBA form.
    fn track_2_end_commands(play_mode: u8) -> [[u8; 10]; 3] {
        [
            [CMD_NEC_AUDIO_END, play_mode, 2, 0, 0, 0, 0, 0, 0, 0x80],
            [CMD_NEC_AUDIO_END, play_mode, 0, 2, 0x14, 0, 0, 0, 0, 0x40],
            [CMD_NEC_AUDIO_END, play_mode, 0, 0, 0, 14, 0, 0, 0, 0],
        ]
    }

    /// Returns a drive with a disc that holds the sectors `frames` of
    /// `mixed_image` in sequence.
    fn sequence_cdrom(frames: impl IntoIterator<Item = u32>) -> Drive {
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
        cdrom_with_sectors(cue, frames)
    }

    /// Returns the samples of one pass over the sectors `frames` of
    /// `mixed_image`.
    fn sequence_samples(frames: impl IntoIterator<Item = u32>, sectors: usize) -> Vec<f32> {
        let mut cdrom = sequence_cdrom(frames);
        let end = cdrom.last_frame as u8;
        play_range(&mut cdrom, 0, end, PLAY_MODE_ONCE);
        let output = samples(&mut cdrom, sectors);
        assert_eq!(cdrom.audio_status, AudioStatus::Playing);
        output
    }

    /// Runs an audio start or end command with the absolute sector `lba`.
    fn run_position_command(cdrom: &mut Pc88Cdrom, opcode: u8, mode: u8, lba: u8, cycle: u64) {
        let command = [opcode, mode, 0, 0, 0, lba, 0, 0, 0, 0x00];
        assert_eq!(run_command_at(cdrom, &command, cycle).0, SCSI_GOOD);
    }

    /// Returns the audio status byte and the sector of a SUBQ command.
    fn read_subq(cdrom: &mut Pc88Cdrom, cycle: u64) -> (u8, u32) {
        let command = [CMD_NEC_GET_SUBQ, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0];
        let (status, data) = run_command_at(cdrom, &command, cycle);
        assert_eq!(status, SCSI_GOOD);
        let [minutes, seconds, frames] =
            [data[7], data[8], data[9]].map(|byte| u32::from(bcd_to_dec(byte)));
        (
            data[0],
            (minutes * 60 + seconds) * 75 + frames - LEAD_IN_FRAMES,
        )
    }

    #[test]
    fn subq_reports_position_and_end_without_a_collection_of_the_sound() {
        let mut cdrom = ready_cdrom();
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_START, 0, 20, 1_000);
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_ONCE, 30, 2_000);
        assert_eq!(read_subq(&mut cdrom, 2_000), (0x00, 20));
        assert_eq!(read_subq(&mut cdrom, 2_000 + 4 * SECTOR_CYCLES), (0x00, 24));
        assert_eq!(
            read_subq(&mut cdrom, 1_990 + 10 * SECTOR_CYCLES - 10),
            (0x00, 29)
        );
        let end = 2_000 + 10 * SECTOR_CYCLES;
        assert_eq!(read_subq(&mut cdrom, end), (0x03, 20));
        let pause = [CMD_NEC_PAUSE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(run_command_at(&mut cdrom, &pause, end).0, SCSI_GOOD);
        assert_eq!(read_subq(&mut cdrom, end), (0x03, 20));
    }

    #[test]
    fn playback_continues_with_the_sector_of_the_pause() {
        let mut cdrom = ready_cdrom();
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_START, 1, 20, 0);
        let pause = [CMD_NEC_PAUSE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let cycle = 5 * SECTOR_CYCLES + 1_000;
        assert_eq!(run_command_at(&mut cdrom, &pause, cycle).0, SCSI_GOOD);
        assert_eq!(read_subq(&mut cdrom, 3 * cycle), (0x02, 25));
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_ONCE, 40, 3 * cycle);
        assert_eq!(read_subq(&mut cdrom, 3 * cycle), (0x00, 25));
        assert_eq!(read_subq(&mut cdrom, 4 * cycle), (0x00, 30));
    }

    #[test]
    fn empty_window_ends_a_running_playback() {
        let mut cdrom = ready_cdrom();
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_START, 1, 20, 0);
        run_position_command(&mut cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_ONCE, 20, 100_000);
        assert_eq!(read_subq(&mut cdrom, 100_000), (0x03, 20));
    }

    #[test]
    fn data_read_records_cdrom_access_until_taken() {
        let mut cdrom = ready_cdrom();
        assert!(!cdrom.take_drive_access());

        let read_10 = [CMD_READ_10, 0, 0, 0, 0, 0, 0, 0, 2, 0];
        assert_eq!(run_command(&mut cdrom, &read_10), SCSI_GOOD);
        assert!(cdrom.take_drive_access());
        assert!(!cdrom.take_drive_access());
    }

    #[test]
    fn capture_state_after_a_command_restores_without_stale_data_position() {
        let mut cdrom = ready_cdrom();
        let read_10 = [CMD_READ_10, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        assert_eq!(run_command(&mut cdrom, &read_10), SCSI_GOOD);
        let test_unit_ready = [CMD_TEST_UNIT_READY, 0, 0, 0, 0, 0];
        assert_eq!(run_command(&mut cdrom, &test_unit_ready), SCSI_GOOD);
        let state = cdrom.capture_state();
        assert_eq!(state.data_position, 0);
        cdrom.restore_state(state).unwrap();
    }

    #[test]
    fn nec_pause_without_audio_playback_completes_good() {
        let mut cdrom = ready_cdrom();
        let pause = [CMD_NEC_PAUSE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(run_command(&mut cdrom, &pause), SCSI_GOOD);
        assert_eq!(cdrom.audio_status, AudioStatus::Off);
    }

    #[test]
    fn queries_playback_media_and_state_record_no_cdrom_access() {
        let mut cdrom = ready_cdrom();
        for command in [
            &[CMD_TEST_UNIT_READY, 0, 0, 0, 0, 0][..],
            &[CMD_REQUEST_SENSE, 0, 0, 0, 18, 0],
            &[CMD_INQUIRY, 0, 0, 0, 36, 0],
            &[CMD_READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[CMD_READ_TOC, 0, 0, 0, 0, 0, 0, 0x03, 0x24, 0],
            &[CMD_NEC_GET_DIR_INFO, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &[CMD_NEC_AUDIO_START, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0x80],
            &[CMD_NEC_GET_SUBQ, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            assert_eq!(run_command(&mut cdrom, command), SCSI_GOOD);
        }
        assert_eq!(cdrom.audio_status, AudioStatus::Playing);
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(100_000));
        cdrom.write_audio(&mut mixer, 1.0);
        let state = cdrom.capture_state();
        cdrom.restore_state(state).unwrap();
        cdrom.eject(0);
        cdrom.insert(mixed_image(), 0);

        assert!(!cdrom.take_drive_access());
    }

    #[test]
    fn play_mode_1_repeats_without_a_gap_inside_one_buffer() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 30, PLAY_MODE_REPEAT);
        let output = samples(&mut cdrom, 25);
        assert!(output == sequence_samples((20..30).cycle().take(30), 25));
        assert_eq!(audio_position(&mut cdrom).0, 0x00);
    }

    #[test]
    fn play_mode_1_repeats_a_range_shorter_than_the_buffer() {
        for length in 1..=3 {
            let mut cdrom = ready_cdrom();
            play_range(&mut cdrom, 20, 20 + length, PLAY_MODE_REPEAT);
            let output = samples(&mut cdrom, 12);
            let frames = (20..20 + u32::from(length)).cycle().take(16);
            assert!(output == sequence_samples(frames, 12));
        }
    }

    #[test]
    fn play_mode_1_reports_playing_with_a_position_inside_the_range() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
        for _ in 0..40 {
            samples(&mut cdrom, 1);
            let (status, frame) = audio_position(&mut cdrom);
            assert_eq!(status, 0x00);
            assert!((20..23).contains(&frame));
        }
    }

    #[test]
    fn play_modes_2_and_3_stop_at_the_end_position() {
        for play_mode in [2, PLAY_MODE_ONCE] {
            let mut cdrom = ready_cdrom();
            play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
            samples(&mut cdrom, 5);
            play_range(&mut cdrom, 20, 23, play_mode);
            assert_plays_sectors(&mut cdrom, 3);
            assert_eq!(audio_position(&mut cdrom).0, 0x03);
        }
    }

    #[test]
    fn start_command_with_play_mode_1_plays_once_to_the_end_of_the_disc() {
        let mut cdrom = ready_cdrom();
        audio_command(&mut cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_REPEAT, 88);
        assert_eq!(audio_position(&mut cdrom).0, 0x00);
        samples(&mut cdrom, 5);
        assert_eq!(audio_position(&mut cdrom).0, 0x03);
    }

    #[test]
    fn resumed_repeat_continues_at_the_pause_and_repeats_from_the_start() {
        let mut repeating = ready_cdrom();
        play_range(&mut repeating, 20, 30, PLAY_MODE_REPEAT);
        let mut sequence = sequence_cdrom((0..30).chain((20..30).cycle().take(30)));
        play_range(&mut sequence, 20, 60, PLAY_MODE_ONCE);
        for cdrom in [&mut repeating, &mut sequence] {
            samples(cdrom, 5);
            pause(cdrom);
            assert!(is_silent(&samples(cdrom, 1)));
        }
        let paused = audio_position(&mut repeating);
        assert_eq!(paused, audio_position(&mut sequence));
        assert_eq!(paused.0, 0x02);
        assert!((21..30).contains(&paused.1));

        audio_command(&mut repeating, CMD_NEC_AUDIO_END, PLAY_MODE_REPEAT, 30);
        audio_command(&mut sequence, CMD_NEC_AUDIO_END, PLAY_MODE_ONCE, 60);
        let output = samples(&mut repeating, 25);
        assert!(output == samples(&mut sequence, 25));
        assert!(
            output[24 * FRAMES_PER_SECTOR * 2..]
                .iter()
                .any(|&sample| sample != 0.0)
        );
        assert_eq!(audio_position(&mut repeating).0, 0x00);
    }

    #[test]
    fn repeat_paused_in_its_last_sector_resumes_at_the_start() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 21, PLAY_MODE_REPEAT);
        samples(&mut cdrom, 1);
        pause(&mut cdrom);
        audio_command(&mut cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_REPEAT, 21);
        samples(&mut cdrom, 5);
        assert_eq!(audio_position(&mut cdrom), (0x00, 20));
    }

    #[test]
    fn stop_reset_and_media_change_end_a_repeat() {
        let endings: [fn(&mut Drive); 4] = [
            |cdrom| audio_command(cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_STOP, 23),
            |cdrom| {
                let cycle = cdrom.cycle;
                cdrom.write_reset(RESET_ASSERT, cycle);
            },
            |cdrom| {
                let cycle = cdrom.cycle;
                cdrom.eject(cycle);
                cdrom.insert(mixed_image(), cycle);
            },
            |cdrom| {
                let cycle = cdrom.cycle;
                cdrom.insert(mixed_image(), cycle);
            },
        ];
        for end_repeat in endings {
            let mut cdrom = ready_cdrom();
            play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
            samples(&mut cdrom, 5);
            end_repeat(&mut cdrom);
            assert!(is_silent(&samples(&mut cdrom, 2)));
            assert_eq!(audio_position(&mut cdrom).0, 0x03);

            play_range(&mut cdrom, 20, 23, PLAY_MODE_ONCE);
            samples(&mut cdrom, 5);
            assert_eq!(audio_position(&mut cdrom).0, 0x03);
        }
    }

    #[test]
    fn start_position_alone_pauses_a_repeat() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
        samples(&mut cdrom, 5);
        audio_command(&mut cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_STOP, 40);
        assert!(is_silent(&samples(&mut cdrom, 2)));
        assert_eq!(audio_position(&mut cdrom).0, 0x02);
    }

    #[test]
    fn repeat_of_an_empty_range_ends_the_playback() {
        for (start, end) in [(23, 23), (24, 23), (100, 120)] {
            let mut cdrom = ready_cdrom();
            play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
            samples(&mut cdrom, 5);
            play_range(&mut cdrom, start, end, PLAY_MODE_REPEAT);
            assert_eq!(audio_position(&mut cdrom).0, 0x03);
            assert!(is_silent(&samples(&mut cdrom, 2)));
        }
    }

    #[test]
    fn repeat_with_an_end_position_after_the_disc_wraps_at_the_disc_end() {
        let mut cdrom = ready_cdrom();
        assert_eq!(cdrom.last_frame, 91);
        play_range(&mut cdrom, 88, 200, PLAY_MODE_REPEAT);
        let output = samples(&mut cdrom, 12);
        assert!(output == sequence_samples((88..91).cycle().take(16), 12));
    }

    #[test]
    fn restored_repeat_continues_with_identical_samples() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
        samples(&mut cdrom, 2);
        let state = cdrom.capture();
        let continue_and_resume = |cdrom: &mut Drive| {
            let mut output = samples(cdrom, 10);
            pause(cdrom);
            audio_command(cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_REPEAT, 23);
            output.extend(samples(cdrom, 10));
            output
        };
        let expected = continue_and_resume(&mut cdrom);

        play_range(&mut cdrom, 40, 45, PLAY_MODE_ONCE);
        samples(&mut cdrom, 10);
        cdrom.restore(state);
        assert!(expected == continue_and_resume(&mut cdrom));
        assert_eq!(audio_position(&mut cdrom).0, 0x00);
    }

    #[test]
    fn restore_rejects_an_unknown_play_mode() {
        let mut cdrom = ready_cdrom();
        let mut state = cdrom.capture_state();
        state.audio_play_mode = 4;
        assert!(cdrom.restore_state(state).is_err());
    }

    #[test]
    fn repeat_up_to_a_track_with_a_pregap_wraps_at_the_pregap_start() {
        for command in track_2_end_commands(PLAY_MODE_REPEAT) {
            let mut cdrom = pregap_cdrom();
            audio_command(&mut cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_STOP, 0);
            assert_eq!(run_command(&mut cdrom, &command), SCSI_GOOD);
            let output = samples(&mut cdrom, 25);
            assert!(output == sequence_samples((20..30).cycle().take(30), 25));
            assert_eq!(audio_position(&mut cdrom).0, 0x00);
        }
    }

    #[test]
    fn single_play_up_to_a_track_with_a_pregap_stops_at_the_pregap_start() {
        for command in track_2_end_commands(PLAY_MODE_ONCE) {
            let mut cdrom = pregap_cdrom();
            audio_command(&mut cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_STOP, 0);
            assert_eq!(run_command(&mut cdrom, &command), SCSI_GOOD);
            let cycle = cdrom.cycle;
            assert_eq!(cdrom.audio.current_position(cycle).2, 10);
            assert_plays_sectors(&mut cdrom, 10);
        }
    }

    #[test]
    fn sub_q_in_a_pregap_reports_the_next_track_with_index_0() {
        let mut cdrom = pregap_cdrom();
        for (frame, expected) in [
            (9, [0x01, 0x01, 0x00, 0x00, 0x09]),
            (10, [0x02, 0x00, 0x00, 0x00, 0x04]),
            (13, [0x02, 0x00, 0x00, 0x00, 0x01]),
            (14, [0x02, 0x01, 0x00, 0x00, 0x00]),
        ] {
            play_range(&mut cdrom, frame, 20, PLAY_MODE_ONCE);
            let command = [CMD_NEC_GET_SUBQ, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0];
            let (data, status) = run_data_command(&mut cdrom, &command);
            assert_eq!(status, SCSI_GOOD);
            assert_eq!(data[2..7], expected, "frame {frame}");
        }
    }

    #[test]
    fn play_without_an_end_position_runs_silently_through_a_data_track() {
        // Track 1 holds the frames 0 to 9, the data track 10 to 16 and track 3 the frames 17 to 19.
        let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 MODE1/2352\n    INDEX 00 00:00:10\n    INDEX 01 00:00:14\n  TRACK 03 AUDIO\n    INDEX 01 00:00:17\n";
        let mut cdrom = cdrom_with_sectors(cue, 20..40);
        audio_command(&mut cdrom, CMD_NEC_AUDIO_START, PLAY_MODE_ONCE, 0);
        let track_1 = samples(&mut cdrom, 10);
        assert!(!is_silent(&track_1));
        assert!(is_silent(&samples(&mut cdrom, 7)));
        assert_eq!(audio_position(&mut cdrom), (0x00, 16));
        assert_plays_sectors(&mut cdrom, 3);
    }

    #[test]
    fn play_runs_through_a_pregap() {
        let mut cdrom = pregap_cdrom();
        play_range(&mut cdrom, 8, 18, PLAY_MODE_ONCE);
        let mut sequence = sequence_cdrom(20..40);
        play_range(&mut sequence, 8, 18, PLAY_MODE_ONCE);
        assert!(samples(&mut cdrom, 12) == samples(&mut sequence, 12));
        assert_eq!(audio_position(&mut cdrom), audio_position(&mut sequence));
    }

    #[test]
    fn end_positions_outside_a_pregap_stay_unchanged() {
        let cdrom = pregap_cdrom();
        for (frame, end_frame) in [(9, 9), (10, 10), (11, 10), (14, 10), (15, 15), (20, 20)] {
            assert_eq!(cdrom.audio_end_frame(frame), end_frame);
        }
        let cdrom = ready_cdrom();
        for frame in [0, 15, 16, 17, 91, 200] {
            assert_eq!(cdrom.audio_end_frame(frame), frame);
        }
    }

    #[test]
    fn single_play_paused_at_its_end_resumes_as_a_repeat_from_the_start() {
        let mut cdrom = ready_cdrom();
        play_range(&mut cdrom, 20, 23, PLAY_MODE_ONCE);
        let mut sequence = sequence_cdrom((0..23).chain((20..23).cycle().take(16)));
        play_range(&mut sequence, 20, 39, PLAY_MODE_ONCE);
        // The pause comes after the last sample of the range.
        for cdrom in [&mut cdrom, &mut sequence] {
            samples(cdrom, 3);
            pause(cdrom);
            assert_eq!(audio_position(cdrom), (0x02, 22));
        }
        audio_command(&mut cdrom, CMD_NEC_AUDIO_END, PLAY_MODE_REPEAT, 23);
        audio_command(&mut sequence, CMD_NEC_AUDIO_END, PLAY_MODE_ONCE, 39);
        assert!(samples(&mut cdrom, 12) == samples(&mut sequence, 12));
        assert_eq!(audio_position(&mut cdrom).0, 0x00);
    }

    #[test]
    fn play_mode_1_repeats_without_a_gap_at_other_cycle_clocks() {
        for cycle_hertz in [3_993_600, 7_987_200] {
            let mut cdrom = Drive::new(cycle_hertz);
            cdrom.insert(mixed_image(), 0);
            cdrom.write_control(CONTROL_DRIVE_ENABLE);
            play_range(&mut cdrom, 20, 23, PLAY_MODE_REPEAT);
            let cue = "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";
            let mut sequence = cdrom_with_sectors_at(cue, (20..23).cycle().take(40), cycle_hertz);
            play_range(&mut sequence, 0, 40, PLAY_MODE_ONCE);
            let output = samples(&mut cdrom, 12);
            assert!(output == samples(&mut sequence, 12));
            assert!(
                output[11 * FRAMES_PER_SECTOR * 2..]
                    .iter()
                    .any(|&sample| sample != 0.0)
            );
            assert_eq!(audio_position(&mut cdrom).0, 0x00);
        }
    }

    /// Verifies that the size of a transfer follows the sectors that the image holds.
    #[test]
    fn reads_of_missing_sectors_allocate_little_memory() {
        let cue = "FILE \"disc.bin\" BINARY\nTRACK 01 MODE1/2048\nINDEX 01 00:00:00\n\
            TRACK 02 MODE1/2048\nINDEX 01 99:00:00\n";
        let mut cdrom = Drive::new(CYCLE_HERTZ);
        cdrom.insert(CdImage::from_cue(cue, vec![0x11; 3 * 2048]).unwrap(), 0);
        cdrom.write_control(CONTROL_DRIVE_ENABLE);
        let command = [CMD_READ_10, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0];
        let (allocated, (data, status)) =
            count_allocated_bytes(|| run_data_command(&mut cdrom, &command));
        assert!(data.is_empty());
        assert_eq!(status, SCSI_CHECK_CONDITION);
        assert!(allocated < 1 << 16, "{allocated} bytes");
    }
}
