//! ATAPI (ATA Packet Interface) protocol and SCSI command handling.
//!
//! Implements the ATAPI packet protocol used by CD-ROM drives on the PC-98
//! IDE interface. ATAPI wraps SCSI commands inside ATA by using the PACKET
//! command (0xA0): the host writes a 12-byte SCSI Command Descriptor Block
//! (CDB) to the data register, and the device executes it.
//!
//! The SCSI command set implemented here covers the MMC (Multi-Media Commands)
//! subset needed for CD-ROM data access, TOC reading, and media change.

use std::ops::Range;

use common::{
    DriveAccessFlag,
    cd_sector::{EDC_OFFSET, FRAME_SIZE, HEADER_END, HEADER_OFFSET},
};

use super::lle::{self, IdeAction, IdePhase};
use crate::{
    cd_audio::CdAudioPlayer,
    cdrom::{CdImage, TrackType, mode1_header},
    scsi::cdrom::{
        CDROM_SECTOR_SIZE, ScsiCdrom, audio_status_byte, decode_msf_byte, medium_type, msf_to_lba,
        read_capacity_payload, read_data_sectors, sub_channel_position_payload,
        toc_format_0_payload, toc_format_1_payload, toc_format_2_payload, write_mode_page_0d,
        write_mode_page_0e, write_mode_page_01, write_mode_page_2a,
    },
};

/// Maximum data buffer size (64 KB).
const MAX_BUFFER_SIZE: usize = 65536;

// ATAPI signature registers (identifies device as ATAPI, not ATA).
pub(super) const ATAPI_SIGNATURE_CYLINDER_LOW: u8 = 0x14;
pub(super) const ATAPI_SIGNATURE_CYLINDER_HIGH: u8 = 0xEB;

// ATAPI interrupt reason register bits (overloaded on sector_count register).
// Used by the LLE controller directly (values 0x01, 0x02, 0x03).

// SCSI sense keys.
const SENSE_NO_SENSE: u8 = 0x00;
const SENSE_NOT_READY: u8 = 0x02;
const SENSE_ILLEGAL_REQUEST: u8 = 0x05;
const SENSE_UNIT_ATTENTION: u8 = 0x06;

// SCSI Additional Sense Codes (ASC).
const ASC_NO_ADDITIONAL_SENSE: u8 = 0x00;
const ASC_INVALID_COMMAND_OPERATION_CODE: u8 = 0x20;
const ASC_LOGICAL_BLOCK_OUT_OF_RANGE: u8 = 0x21;
const ASC_INVALID_FIELD_IN_CDB: u8 = 0x24;
const ASC_NOT_READY_TO_READY_TRANSITION: u8 = 0x28;
const ASC_SAVING_PARAMETERS_NOT_SUPPORTED: u8 = 0x39;
const ASC_MEDIUM_NOT_PRESENT: u8 = 0x3A;
const ASC_ILLEGAL_MODE_FOR_THIS_TRACK: u8 = 0x64;

// SCSI Additional Sense Code Qualifiers (ASCQ).
const ASCQ_NO_QUALIFIER: u8 = 0x00;

// ATA status bits used by ATAPI (defined in lle.rs, referenced here for documentation).
// STATUS_DRDY = 0x40, STATUS_DSC = 0x10, STATUS_DRQ = 0x08, STATUS_ERR/CHK = 0x01

save_state::runtime_state! {
/// Authoritative ATAPI packet and transfer state.
#[derive(Debug, Clone)]
pub(super) struct AtapiState {
    // Sense data (persistent until cleared by REQUEST SENSE).
    sense_key: u8,
    asc: u8,
    ascq: u8,

    // Media state.
    pub(super) media_loaded: bool,
    pub(super) media_changed: bool,
    prevent_removal: bool,

    // Packet command buffer.
    packet: [u8; 12],
    packet_position: usize,

    // NEC BCD address mode: when true, MSF addresses are BCD-encoded on output
    // and BCD-decoded on input. Set by MODE SENSE page 0x0F (neccdd.sys).
    pub(super) bcd_msf_mode: bool,

    // Data transfer buffer.
    data_buffer: Vec<u8>,
    data_position: usize,
    data_size: usize,
    byte_count_limit: u16,

    // Chunk tracking for per-sector interrupts during multi-sector reads.
    // Tracks how many bytes have been read within the current chunk (bounded
    // by byte_count_limit). When a chunk boundary is reached, the caller
    // fires another interrupt before the host reads the next chunk.
    pub(super) chunk_position: usize,
}}

impl AtapiState {
    pub(super) fn new() -> Self {
        Self {
            sense_key: SENSE_NO_SENSE,
            asc: ASC_NO_ADDITIONAL_SENSE,
            ascq: ASCQ_NO_QUALIFIER,
            media_loaded: false,
            media_changed: false,
            prevent_removal: false,
            bcd_msf_mode: false,
            packet: [0u8; 12],
            packet_position: 0,
            data_buffer: Vec::with_capacity(MAX_BUFFER_SIZE),
            data_position: 0,
            data_size: 0,
            byte_count_limit: 0xFFFE,
            chunk_position: 0,
        }
    }

    pub(super) fn validate_state(&self) -> Result<(), save_state::StateValidationError> {
        if self.packet_position > self.packet.len()
            || self.data_position > self.data_size
            || self.data_size > self.data_buffer.len()
            || self.data_buffer.len() > MAX_BUFFER_SIZE
            || self.chunk_position > self.data_size
        {
            return Err(save_state::StateValidationError::new(
                "ATAPI packet or data buffer position is invalid",
            ));
        }
        Ok(())
    }

    /// Resets ATAPI state (called on DEVICE RESET command).
    pub(super) fn reset(&mut self) {
        self.bcd_msf_mode = false;
        self.sense_key = SENSE_NO_SENSE;
        self.asc = ASC_NO_ADDITIONAL_SENSE;
        self.ascq = ASCQ_NO_QUALIFIER;
        self.prevent_removal = false;
    }

    /// Sets the ATAPI signature in the drive registers.
    pub(super) fn set_signature(
        sector_count: &mut u8,
        sector_number: &mut u8,
        cylinder_low: &mut u8,
        cylinder_high: &mut u8,
    ) {
        *sector_count = 0x01;
        *sector_number = 0x01;
        *cylinder_low = ATAPI_SIGNATURE_CYLINDER_LOW;
        *cylinder_high = ATAPI_SIGNATURE_CYLINDER_HIGH;
    }

    /// Notifies that media has been inserted.
    pub(super) fn media_inserted(&mut self) {
        self.media_loaded = true;
        self.media_changed = true;
        self.sense_key = SENSE_UNIT_ATTENTION;
        self.asc = ASC_NOT_READY_TO_READY_TRANSITION;
        self.ascq = ASCQ_NO_QUALIFIER;
    }

    /// Notifies that media has been ejected.
    pub(super) fn media_ejected(&mut self) {
        self.media_loaded = false;
        self.media_changed = true;
        self.bcd_msf_mode = false;
        self.sense_key = SENSE_NOT_READY;
        self.asc = ASC_MEDIUM_NOT_PRESENT;
        self.ascq = ASCQ_NO_QUALIFIER;
    }

    /// Begins the PACKET command: saves byte_count_limit from cylinder registers,
    /// resets packet buffer, returns register values to set.
    pub(super) fn start_packet_command(&mut self, cylinder_low: u8, cylinder_high: u8) {
        self.byte_count_limit = u16::from(cylinder_low) | (u16::from(cylinder_high) << 8);
        if self.byte_count_limit == 0 {
            self.byte_count_limit = 0xFFFE;
        }
        self.packet_position = 0;
        self.chunk_position = 0;
    }

    /// Receives a word of packet data. Returns true when all 12 bytes have been received.
    pub(super) fn receive_packet_word(&mut self, value: u16) -> bool {
        if self.packet_position < 12 {
            self.packet[self.packet_position] = value as u8;
            if self.packet_position + 1 < 12 {
                self.packet[self.packet_position + 1] = (value >> 8) as u8;
            }
            self.packet_position += 2;
        }
        self.packet_position >= 12
    }

    /// Executes the received SCSI packet command.
    /// Returns (has_data, is_error): has_data means data_buffer is filled for transfer.
    pub(super) fn execute_packet(
        &mut self,
        cdrom: Option<&CdImage>,
        cd_audio: &mut CdAudioPlayer,
        current_cycle: u64,
    ) -> (bool, bool) {
        let opcode = self.packet[0];
        match opcode {
            0x00 => self.cmd_test_unit_ready(),
            0x03 => self.cmd_request_sense(),
            0x12 => self.cmd_inquiry(),
            0x1B => self.cmd_start_stop_unit(),
            0x1E => self.cmd_prevent_allow_medium_removal(),
            0x25 => self.cmd_read_capacity(cdrom),
            0x28 => self.cmd_read_10(cdrom),
            0x2B => self.cmd_seek(cdrom),
            0x42 => self.cmd_read_sub_channel(cdrom, cd_audio, current_cycle),
            0x43 => self.cmd_read_toc(cdrom),
            0x45 => self.cmd_play_audio(cdrom, cd_audio, current_cycle),
            0x46 => self.cmd_get_configuration(),
            0x47 => self.cmd_play_audio_msf(cdrom, cd_audio, current_cycle),
            0x4B => self.cmd_pause_resume(cdrom, cd_audio, current_cycle),
            0x55 => self.cmd_mode_select_10(),
            0x5A => self.cmd_mode_sense_10(cdrom),
            0xB9 => self.cmd_read_cd_msf(cdrom),
            0xBD => self.cmd_mechanism_status(),
            0xBE => self.cmd_read_cd(cdrom),
            _ => self.cmd_unsupported(),
        }
    }

    /// Returns whether the received packet reads sectors of the disc:
    /// READ(10), READ CD MSF or READ CD.
    fn packet_reads_disc_data(&self) -> bool {
        matches!(self.packet[0], 0x28 | 0xB9 | 0xBE)
    }

    /// Returns a word from the data buffer at the current position and advances.
    pub(super) fn read_data_word(&mut self) -> u16 {
        if self.data_position + 1 >= self.data_size {
            let low = if self.data_position < self.data_size {
                self.data_buffer[self.data_position] as u16
            } else {
                0
            };
            self.data_position = self.data_size;
            return low;
        }
        let low = self.data_buffer[self.data_position] as u16;
        let high = self.data_buffer[self.data_position + 1] as u16;
        self.data_position += 2;
        low | (high << 8)
    }

    /// Returns true if all data has been transferred.
    pub(super) fn transfer_complete(&self) -> bool {
        self.data_position >= self.data_size
    }

    /// Returns the current transfer size per DRQ assertion.
    ///
    /// For multi-sector reads (data aligned to CD sector boundaries), real
    /// ATAPI CD-ROM drives deliver one sector (2048 bytes) per DRQ assertion.
    /// For other responses the full data is delivered up to byte_count_limit.
    pub(super) fn current_transfer_size(&self) -> u16 {
        let remaining = (self.data_size - self.data_position) as u16;
        remaining.min(self.effective_chunk_size())
    }

    /// Returns true if the current DRQ chunk has been fully read by the host.
    pub(super) fn chunk_complete(&self) -> bool {
        self.chunk_position >= self.effective_chunk_size() as usize
    }

    /// Computes the effective chunk size for the current transfer.
    ///
    /// Multi-sector CD reads (data_size is a multiple of 2048 and spans more
    /// than one sector) use per-sector DRQ delivery. All other transfers use
    /// the host's byte_count_limit.
    fn effective_chunk_size(&self) -> u16 {
        let is_multi_sector_read =
            self.data_size > CDROM_SECTOR_SIZE && self.data_size.is_multiple_of(CDROM_SECTOR_SIZE);
        if is_multi_sector_read {
            (CDROM_SECTOR_SIZE as u16).min(self.byte_count_limit)
        } else {
            self.byte_count_limit
        }
    }

    /// Resets the chunk position for the next chunk transfer.
    pub(super) fn start_next_chunk(&mut self) {
        self.chunk_position = 0;
    }

    /// Returns the sense key for the error register (upper nibble).
    pub(super) fn error_register(&self) -> u8 {
        self.sense_key << 4
    }

    fn set_sense(&mut self, key: u8, asc: u8, ascq: u8) {
        self.sense_key = key;
        self.asc = asc;
        self.ascq = ascq;
    }

    fn cmd_complete_no_data(&mut self) -> (bool, bool) {
        self.data_size = 0;
        self.data_position = 0;
        (false, false)
    }

    fn cmd_complete_with_data(&mut self, size: usize) -> (bool, bool) {
        self.data_size = size;
        self.data_position = 0;
        self.set_sense(SENSE_NO_SENSE, ASC_NO_ADDITIONAL_SENSE, ASCQ_NO_QUALIFIER);
        (true, false)
    }

    fn cmd_error(&mut self, key: u8, asc: u8, ascq: u8) -> (bool, bool) {
        self.set_sense(key, asc, ascq);
        self.data_size = 0;
        self.data_position = 0;
        (false, true)
    }

    fn check_media_with_sense(&mut self) -> Result<(), (bool, bool)> {
        self.check_media_impl(false)
    }

    fn check_media_and_clear_attention(&mut self) -> Result<(), (bool, bool)> {
        self.check_media_impl(true)
    }

    fn check_media_impl(&mut self, clear_attention: bool) -> Result<(), (bool, bool)> {
        if self.media_changed {
            if clear_attention {
                self.media_changed = false;
            }
            if self.media_loaded {
                self.set_sense(
                    SENSE_UNIT_ATTENTION,
                    ASC_NOT_READY_TO_READY_TRANSITION,
                    ASCQ_NO_QUALIFIER,
                );
            } else {
                self.set_sense(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
            }
            return Err((false, true));
        }
        if !self.media_loaded {
            self.set_sense(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
            return Err((false, true));
        }
        Ok(())
    }

    // 0x00: TEST UNIT READY
    fn cmd_test_unit_ready(&mut self) -> (bool, bool) {
        if let Err(result) = self.check_media_and_clear_attention() {
            return result;
        }
        self.cmd_complete_no_data()
    }

    // 0x03: REQUEST SENSE
    fn cmd_request_sense(&mut self) -> (bool, bool) {
        let allocation_length = self.packet[4] as usize;
        let length = allocation_length.min(18);

        self.data_buffer.clear();
        self.data_buffer.resize(18, 0);
        self.data_buffer[0] = 0x70; // Response code: current errors, fixed format.
        self.data_buffer[2] = self.sense_key;
        self.data_buffer[7] = 10; // Additional sense length.
        self.data_buffer[12] = self.asc;
        self.data_buffer[13] = self.ascq;

        // Clear sense data after returning it.
        self.sense_key = SENSE_NO_SENSE;
        self.asc = ASC_NO_ADDITIONAL_SENSE;
        self.ascq = ASCQ_NO_QUALIFIER;
        self.media_changed = false;

        self.cmd_complete_with_data(length)
    }

    // 0x12: INQUIRY
    fn cmd_inquiry(&mut self) -> (bool, bool) {
        self.media_changed = false;

        let allocation_length = self.packet[4] as usize;
        let length = allocation_length.min(36);

        self.data_buffer.clear();
        self.data_buffer.resize(36, 0);
        self.data_buffer[0] = 0x05; // Device type: CD-ROM.
        self.data_buffer[1] = 0x80; // RMB: removable.
        self.data_buffer[2] = 0x00; // Version: no conformance.
        self.data_buffer[3] = 0x21; // Response data format: SPC-2.
        self.data_buffer[4] = 31; // Additional length.

        // Vendor identification (bytes 8-15).
        let vendor = b"NEC     ";
        self.data_buffer[8..16].copy_from_slice(vendor);

        // Product identification (bytes 16-31).
        let product = b"CD-ROM DRIVE:98 ";
        self.data_buffer[16..32].copy_from_slice(product);

        // Product revision (bytes 32-35).
        let revision = b"1.0 ";
        self.data_buffer[32..36].copy_from_slice(revision);

        self.cmd_complete_with_data(length)
    }

    // 0x1B: START/STOP UNIT
    fn cmd_start_stop_unit(&mut self) -> (bool, bool) {
        let loej = self.packet[4] & 0x02 != 0;
        let start = self.packet[4] & 0x01 != 0;

        if loej && !start {
            // Eject request.
            if self.prevent_removal {
                return self.cmd_error(
                    SENSE_ILLEGAL_REQUEST,
                    ASC_INVALID_FIELD_IN_CDB,
                    ASCQ_NO_QUALIFIER,
                );
            }
            self.media_loaded = false;
            self.media_changed = true;
        } else if loej && start {
            // Load request: re-load media if available (handled by media_inserted).
            // If no image is available, this is a no-op.
        }
        // start without loej: spin up/down, no-op for emulation.
        self.cmd_complete_no_data()
    }

    // 0x1E: PREVENT ALLOW MEDIUM REMOVAL
    fn cmd_prevent_allow_medium_removal(&mut self) -> (bool, bool) {
        self.prevent_removal = self.packet[4] & 0x01 != 0;
        self.cmd_complete_no_data()
    }

    // 0x25: READ CAPACITY
    fn cmd_read_capacity(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        self.data_buffer.clear();
        self.data_buffer
            .extend_from_slice(&read_capacity_payload(cdrom));

        self.cmd_complete_with_data(8)
    }

    // 0x28: READ(10)
    fn cmd_read_10(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        let lba = u32::from(self.packet[2]) << 24
            | u32::from(self.packet[3]) << 16
            | u32::from(self.packet[4]) << 8
            | u32::from(self.packet[5]);
        let count = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);

        if count == 0 {
            return self.cmd_complete_no_data();
        }

        match read_data_sectors(cdrom, lba, u32::from(count)) {
            Some(data) => {
                let total_bytes = data.len();
                self.data_buffer = data;
                self.cmd_complete_with_data(total_bytes)
            }
            None => self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_LOGICAL_BLOCK_OUT_OF_RANGE,
                ASCQ_NO_QUALIFIER,
            ),
        }
    }

    // 0x2B: SEEK(10)
    fn cmd_seek(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        let lba = u32::from(self.packet[2]) << 24
            | u32::from(self.packet[3]) << 16
            | u32::from(self.packet[4]) << 8
            | u32::from(self.packet[5]);

        if lba >= cdrom.total_sectors() {
            return self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_LOGICAL_BLOCK_OUT_OF_RANGE,
                ASCQ_NO_QUALIFIER,
            );
        }

        self.cmd_complete_no_data()
    }

    // 0x42: READ SUB-CHANNEL
    fn cmd_read_sub_channel(
        &mut self,
        cdrom: Option<&CdImage>,
        cd_audio: &CdAudioPlayer,
        current_cycle: u64,
    ) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }

        let audio_status = audio_status_byte(cd_audio.state(current_cycle));

        let sub_q = self.packet[2] & 0x40 != 0;
        let format = self.packet[3];
        let msf = self.packet[1] & 0x02 != 0;
        let allocation_length = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);

        if sub_q && format == 0x01 {
            // Format 0x01: Current Position - return 16-byte response.
            let (current_lba, _, _) = cd_audio.current_position(current_cycle);
            let payload = sub_channel_position_payload(
                cdrom,
                current_lba,
                audio_status,
                msf,
                self.bcd_msf_mode,
            );
            self.data_buffer.clear();
            self.data_buffer.extend_from_slice(&payload);

            let size = 16.min(allocation_length as usize);
            return self.cmd_complete_with_data(size);
        }

        // Default: return minimal 4-byte header with audio status.
        self.data_buffer.clear();
        self.data_buffer
            .resize(4.min(allocation_length as usize), 0);
        if !self.data_buffer.is_empty() {
            self.data_buffer[0] = 0x00; // Reserved.
        }
        if self.data_buffer.len() > 1 {
            self.data_buffer[1] = audio_status;
        }
        // Bytes 2-3: sub-channel data length = 0.

        let size = self.data_buffer.len();
        self.cmd_complete_with_data(size)
    }

    // 0x43: READ TOC
    fn cmd_read_toc(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        // Clear media_changed after successful media check.
        self.media_changed = false;

        let msf = self.packet[1] & 0x02 != 0;
        let format = self.packet[2] & 0x0F;
        if self.packet[9] & 0xC0 != 0 {
            // Format field in byte 9 bits 6-7 (SFF-8020i).
            let fmt2 = (self.packet[9] >> 6) & 0x03;
            if fmt2 != 0 {
                return self.read_toc_format(fmt2, msf, cdrom);
            }
        }
        self.read_toc_format(format, msf, cdrom)
    }

    fn read_toc_format(&mut self, format: u8, msf: bool, cdrom: &CdImage) -> (bool, bool) {
        let allocation_length = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);
        let starting_track = self.packet[6];

        match format {
            0 => self.read_toc_format_0(cdrom, starting_track, allocation_length, msf),
            1 => self.read_toc_format_1(cdrom, allocation_length, msf),
            2 => self.read_toc_format_2(cdrom, allocation_length),
            _ => self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_INVALID_FIELD_IN_CDB,
                ASCQ_NO_QUALIFIER,
            ),
        }
    }

    // Format 0: TOC (track list + lead-out).
    fn read_toc_format_0(
        &mut self,
        cdrom: &CdImage,
        starting_track: u8,
        allocation_length: u16,
        msf: bool,
    ) -> (bool, bool) {
        self.data_buffer = toc_format_0_payload(cdrom, starting_track, msf, self.bcd_msf_mode);
        let size = self.data_buffer.len().min(allocation_length as usize);
        self.cmd_complete_with_data(size)
    }

    // Format 1: Session info.
    fn read_toc_format_1(
        &mut self,
        cdrom: &CdImage,
        allocation_length: u16,
        msf: bool,
    ) -> (bool, bool) {
        self.data_buffer = toc_format_1_payload(cdrom, msf, self.bcd_msf_mode);
        let size = self.data_buffer.len().min(allocation_length as usize);
        self.cmd_complete_with_data(size)
    }

    // Format 2: Full TOC (raw Q sub-channel).
    fn read_toc_format_2(&mut self, cdrom: &CdImage, allocation_length: u16) -> (bool, bool) {
        self.data_buffer = toc_format_2_payload(cdrom, self.bcd_msf_mode);
        let size = self.data_buffer.len().min(allocation_length as usize);
        self.cmd_complete_with_data(size)
    }

    // 0x45: PLAY AUDIO(10)
    fn cmd_play_audio(
        &mut self,
        cdrom: Option<&CdImage>,
        cd_audio: &mut CdAudioPlayer,
        current_cycle: u64,
    ) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        if cdrom.is_none() {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        }
        let start_lba = u32::from(self.packet[2]) << 24
            | u32::from(self.packet[3]) << 16
            | u32::from(self.packet[4]) << 8
            | u32::from(self.packet[5]);
        let transfer_length = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);
        cd_audio.play(cdrom, start_lba, u32::from(transfer_length), current_cycle);
        self.cmd_complete_no_data()
    }

    // 0x46: GET CONFIGURATION
    fn cmd_get_configuration(&mut self) -> (bool, bool) {
        let allocation_length = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);

        self.data_buffer.clear();
        self.data_buffer.resize(8, 0);

        // Feature header: data length (excluding first 4 bytes).
        let data_length: u32 = 4;
        self.data_buffer[0] = (data_length >> 24) as u8;
        self.data_buffer[1] = (data_length >> 16) as u8;
        self.data_buffer[2] = (data_length >> 8) as u8;
        self.data_buffer[3] = data_length as u8;
        // Current profile: 0x0008 (CD-ROM).
        self.data_buffer[6] = 0x00;
        self.data_buffer[7] = 0x08;

        let size = 8.min(allocation_length as usize);
        self.cmd_complete_with_data(size)
    }

    // 0x47: PLAY AUDIO MSF
    fn cmd_play_audio_msf(
        &mut self,
        cdrom: Option<&CdImage>,
        cd_audio: &mut CdAudioPlayer,
        current_cycle: u64,
    ) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        if cdrom.is_none() {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        }
        let start_m = decode_msf_byte(self.packet[3], self.bcd_msf_mode);
        let start_s = decode_msf_byte(self.packet[4], self.bcd_msf_mode);
        let start_f = decode_msf_byte(self.packet[5], self.bcd_msf_mode);
        let end_m = decode_msf_byte(self.packet[6], self.bcd_msf_mode);
        let end_s = decode_msf_byte(self.packet[7], self.bcd_msf_mode);
        let end_f = decode_msf_byte(self.packet[8], self.bcd_msf_mode);
        let start_lba = msf_to_lba(start_m, start_s, start_f);
        let end_lba = msf_to_lba(end_m, end_s, end_f);
        let sector_count = end_lba.saturating_sub(start_lba);
        cd_audio.play(cdrom, start_lba, sector_count, current_cycle);
        self.cmd_complete_no_data()
    }

    // 0x4B: PAUSE/RESUME
    fn cmd_pause_resume(
        &mut self,
        cdrom: Option<&CdImage>,
        cd_audio: &mut CdAudioPlayer,
        current_cycle: u64,
    ) -> (bool, bool) {
        let resume = self.packet[8] & 0x01 != 0;
        if resume {
            cd_audio.resume(current_cycle);
        } else {
            cd_audio.pause(cdrom, current_cycle);
        }
        self.cmd_complete_no_data()
    }

    // 0x55: MODE SELECT(10)
    fn cmd_mode_select_10(&mut self) -> (bool, bool) {
        let save_pages = self.packet[1] & 0x01 != 0;
        if save_pages {
            return self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_SAVING_PARAMETERS_NOT_SUPPORTED,
                ASCQ_NO_QUALIFIER,
            );
        }
        self.cmd_complete_no_data()
    }

    // 0x5A: MODE SENSE(10)
    fn cmd_mode_sense_10(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        let page_code = self.packet[2] & 0x3F;
        let allocation_length = u16::from(self.packet[7]) << 8 | u16::from(self.packet[8]);

        self.data_buffer.clear();
        self.data_buffer
            .resize(MAX_BUFFER_SIZE.min(allocation_length as usize), 0);

        // Mode parameter header (8 bytes for MODE SENSE(10)).
        let mut offset = 8;

        match page_code {
            0x01 => offset = self.mode_page_01(offset),
            0x0D => offset = self.mode_page_0d(offset),
            0x0E => offset = self.mode_page_0e(offset),
            0x0F => {
                offset = self.mode_page_0f(offset);
                self.bcd_msf_mode = true;
            }
            0x2A => offset = self.mode_page_2a(offset),
            0x3F => {
                offset = self.mode_page_01(offset);
                offset = self.mode_page_0d(offset);
                offset = self.mode_page_0e(offset);
                offset = self.mode_page_0f(offset);
                self.bcd_msf_mode = true;
                offset = self.mode_page_2a(offset);
            }
            _ => {
                return self.cmd_error(
                    SENSE_ILLEGAL_REQUEST,
                    ASC_INVALID_FIELD_IN_CDB,
                    ASCQ_NO_QUALIFIER,
                );
            }
        }

        // The header must describe the truncated payload that will actually be
        // transferred, not the full unbounded page set. Real-mode CD drivers
        // issue short MODE SENSE requests and reject replies whose length field
        // advertises more bytes than the command returns.
        let size = offset.min(allocation_length as usize);
        let data_length = size.saturating_sub(2) as u16;
        self.data_buffer[0] = (data_length >> 8) as u8;
        self.data_buffer[1] = data_length as u8;
        // Byte 2: medium type.
        self.data_buffer[2] = medium_type(cdrom);

        self.cmd_complete_with_data(size)
    }

    // Page 0x01: Read Error Recovery Parameters.
    fn mode_page_01(&mut self, offset: usize) -> usize {
        write_mode_page_01(&mut self.data_buffer, offset)
    }

    // Page 0x0D: CD-ROM Device Parameters.
    fn mode_page_0d(&mut self, offset: usize) -> usize {
        write_mode_page_0d(&mut self.data_buffer, offset)
    }

    // Page 0x0E: CD-ROM Audio Control Parameters.
    fn mode_page_0e(&mut self, offset: usize) -> usize {
        write_mode_page_0e(&mut self.data_buffer, offset)
    }

    // Page 0x0F: NEC vendor-specific CD-ROM parameters.
    //
    // The page-length byte says 0x10, but the total structure exposed to the
    // guest is 16 bytes including the page code and length bytes. Old DOS
    // drivers expect this exact compact layout.
    fn mode_page_0f(&mut self, offset: usize) -> usize {
        let end = offset + 16;
        if end > self.data_buffer.len() {
            self.data_buffer.resize(end, 0);
        }
        self.data_buffer[offset] = 0x0F; // Page code (vendor specific).
        self.data_buffer[offset + 1] = 0x10; // Page length.
        // Byte 4: NEC drive capability flags for neccdd.sys.
        //   bit 0 = audio play supported  (from page 0x2A byte 4, bit 0)
        //   bit 7 = lock state            (from page 0x2A byte 6, bit 1)
        // Bit 7 is required for CD-audio playback under MS-DOS.
        self.data_buffer[offset + 4] = 0x81;
        // Byte 5 carries the related audio capability bits expected by the
        // same vendor-specific interface.
        self.data_buffer[offset + 5] = 0x18;
        end
    }

    // Page 0x2A: CD-ROM Capabilities & Mechanical Status. Page 0x0F above
    // mirrors a subset of these flags through the vendor-specific interface.
    fn mode_page_2a(&mut self, offset: usize) -> usize {
        write_mode_page_2a(&mut self.data_buffer, offset)
    }

    // 0xB9: READ CD MSF
    fn cmd_read_cd_msf(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        let start_m = decode_msf_byte(self.packet[3], self.bcd_msf_mode);
        let start_s = decode_msf_byte(self.packet[4], self.bcd_msf_mode);
        let start_f = decode_msf_byte(self.packet[5], self.bcd_msf_mode);
        let end_m = decode_msf_byte(self.packet[6], self.bcd_msf_mode);
        let end_s = decode_msf_byte(self.packet[7], self.bcd_msf_mode);
        let end_f = decode_msf_byte(self.packet[8], self.bcd_msf_mode);
        let flags = self.packet[9];

        let start_lba = msf_to_lba(start_m, start_s, start_f);
        let end_lba = msf_to_lba(end_m, end_s, end_f);

        if end_lba <= start_lba {
            return self.cmd_complete_no_data();
        }

        self.transfer_read_cd(cdrom, start_lba, end_lba - start_lba, flags)
    }

    // 0xBD: MECHANISM STATUS
    fn cmd_mechanism_status(&mut self) -> (bool, bool) {
        let allocation_length = u16::from(self.packet[8]) << 8 | u16::from(self.packet[9]);

        self.data_buffer.clear();
        self.data_buffer.resize(8, 0);

        // Mechanism status header.
        self.data_buffer[0] = 0x00; // Fault = 0, changer state = ready.
        if self.media_loaded {
            self.data_buffer[1] = 0x20; // Door closed, disc present.
        } else {
            self.data_buffer[1] = 0x00; // Door closed, no disc.
        }
        // Bytes 2-4: current LBA (0).
        // Bytes 5: number of slots available.
        self.data_buffer[5] = 1;
        // Bytes 6-7: slot table length = 0.

        let size = 8.min(allocation_length as usize);
        self.cmd_complete_with_data(size)
    }

    // 0xBE: READ CD
    fn cmd_read_cd(&mut self, cdrom: Option<&CdImage>) -> (bool, bool) {
        if let Err(result) = self.check_media_with_sense() {
            return result;
        }
        let Some(cdrom) = cdrom else {
            return self.cmd_error(SENSE_NOT_READY, ASC_MEDIUM_NOT_PRESENT, ASCQ_NO_QUALIFIER);
        };

        let lba = u32::from(self.packet[2]) << 24
            | u32::from(self.packet[3]) << 16
            | u32::from(self.packet[4]) << 8
            | u32::from(self.packet[5]);
        let count = u32::from(self.packet[6]) << 16
            | u32::from(self.packet[7]) << 8
            | u32::from(self.packet[8]);
        let flags = self.packet[9];

        if count == 0 {
            return self.cmd_complete_no_data();
        }

        self.transfer_read_cd(cdrom, lba, count, flags)
    }

    /// Transfers the fields that the READ CD field selection `flags` selects of `count`
    /// sectors from `start_lba`. The sector type of the first sector sizes the transfer. A
    /// selection of 0 bytes completes without data. A later sector of another type ends the
    /// command with ILLEGAL MODE FOR THIS TRACK.
    fn transfer_read_cd(
        &mut self,
        cdrom: &CdImage,
        start_lba: u32,
        count: u32,
        flags: u8,
    ) -> (bool, bool) {
        let fields = ReadCdFields::from_flags(flags);
        let mut frame = [0u8; FRAME_SIZE];
        let Some(first_type) = read_cd_frame(cdrom, start_lba, fields, &mut frame) else {
            return self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_LOGICAL_BLOCK_OUT_OF_RANGE,
                ASCQ_NO_QUALIFIER,
            );
        };

        let last_lba = start_lba.checked_add(count - 1);
        if last_lba.is_none_or(|last_lba| last_lba >= cdrom.total_sectors()) {
            return self.cmd_error(
                SENSE_ILLEGAL_REQUEST,
                ASC_LOGICAL_BLOCK_OUT_OF_RANGE,
                ASCQ_NO_QUALIFIER,
            );
        }

        let ranges = first_type.selected_ranges(fields);
        let sector_transfer_size: usize = ranges.iter().map(|range| range.len()).sum();
        if sector_transfer_size == 0 {
            return self.cmd_complete_no_data();
        }
        let readable_sectors = cdrom.readable_sectors(start_lba, count);
        self.data_buffer.clear();
        self.data_buffer
            .reserve_exact(readable_sectors as usize * sector_transfer_size);

        for index in 0..count {
            if index > 0 {
                match read_cd_frame(cdrom, start_lba + index, fields, &mut frame) {
                    None => {
                        return self.cmd_error(
                            SENSE_ILLEGAL_REQUEST,
                            ASC_LOGICAL_BLOCK_OUT_OF_RANGE,
                            ASCQ_NO_QUALIFIER,
                        );
                    }
                    Some(sector_type) if sector_type != first_type => {
                        return self.cmd_error(
                            SENSE_ILLEGAL_REQUEST,
                            ASC_ILLEGAL_MODE_FOR_THIS_TRACK,
                            ASCQ_NO_QUALIFIER,
                        );
                    }
                    Some(_) => {}
                }
            }
            for range in ranges.iter().cloned() {
                self.data_buffer.extend_from_slice(&frame[range]);
            }
        }

        self.cmd_complete_with_data(self.data_buffer.len())
    }

    fn cmd_unsupported(&mut self) -> (bool, bool) {
        self.cmd_error(
            SENSE_ILLEGAL_REQUEST,
            ASC_INVALID_COMMAND_OPERATION_CODE,
            ASCQ_NO_QUALIFIER,
        )
    }
}

/// End of the Mode 2 sub-header and start of the Mode 2 user data in a frame.
const MODE2_SUB_HEADER_END: usize = 24;

/// End of the Mode 2 Form 1 user data and start of its EDC and ECC in a frame.
const MODE2_FORM1_USER_DATA_END: usize = 2072;

/// End of the Mode 2 Form 2 user data and start of its EDC in a frame.
const MODE2_FORM2_USER_DATA_END: usize = 2348;

/// Offset of the mode byte in a frame.
const FRAME_MODE_OFFSET: usize = 15;

/// Offset of the submode byte of the Mode 2 sub-header in a frame.
const MODE2_SUBMODE_OFFSET: usize = 18;

/// Submode bit of a Mode 2 Form 2 sector.
const SUBMODE_FORM2: u8 = 0x20;

/// Frame fields that the field selection byte of READ CD and READ CD MSF selects.
#[derive(Debug, Clone, Copy)]
struct ReadCdFields {
    /// The 12-byte sync pattern.
    sync: bool,
    /// The 4-byte header with the address and the mode.
    header: bool,
    /// The 8-byte sub-header of a Mode 2 sector.
    sub_header: bool,
    /// The user data.
    user_data: bool,
    /// The EDC and ECC bytes after the user data.
    edc_ecc: bool,
}

impl ReadCdFields {
    /// Decodes byte 9 of a READ CD or READ CD MSF packet. The sync pattern only returns
    /// together with the header.
    fn from_flags(flags: u8) -> Self {
        let header_code = (flags >> 5) & 0x03;
        let header = header_code & 0x01 != 0;
        Self {
            sync: flags & 0x80 != 0 && header,
            header,
            sub_header: header_code & 0x02 != 0,
            user_data: flags & 0x10 != 0,
            edc_ecc: flags & 0x08 != 0,
        }
    }
}

/// Sector type of a frame read by READ CD (MMC-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadCdSectorType {
    /// A CD-DA sector of 2352 audio bytes.
    Audio,
    /// A Mode 1 sector with 2048 bytes of user data.
    Mode1,
    /// A Mode 2 Form 1 sector with 2048 bytes of user data.
    Mode2Form1,
    /// A Mode 2 Form 2 sector with 2324 bytes of user data.
    Mode2Form2,
}

impl ReadCdSectorType {
    /// Returns the sector type of a data frame. A Mode 2 sector takes its form from bit 0x20
    /// of the submode byte of its sub-header. A mode byte other than 2 counts as Mode 1.
    fn of_data_frame(frame: &[u8; FRAME_SIZE]) -> Self {
        match frame[FRAME_MODE_OFFSET] {
            2 if frame[MODE2_SUBMODE_OFFSET] & SUBMODE_FORM2 != 0 => Self::Mode2Form2,
            2 => Self::Mode2Form1,
            _ => Self::Mode1,
        }
    }

    /// Returns the frame ranges of the sync pattern, header, sub-header, user data and EDC/ECC
    /// of this sector type. An absent field has an empty range.
    fn field_ranges(self) -> [Range<usize>; 5] {
        let sync = 0..HEADER_OFFSET;
        let header = HEADER_OFFSET..HEADER_END;
        match self {
            Self::Audio => [0..0, 0..0, 0..0, 0..FRAME_SIZE, 0..0],
            Self::Mode1 => [
                sync,
                header,
                HEADER_END..HEADER_END,
                HEADER_END..EDC_OFFSET,
                EDC_OFFSET..FRAME_SIZE,
            ],
            Self::Mode2Form1 => [
                sync,
                header,
                HEADER_END..MODE2_SUB_HEADER_END,
                MODE2_SUB_HEADER_END..MODE2_FORM1_USER_DATA_END,
                MODE2_FORM1_USER_DATA_END..FRAME_SIZE,
            ],
            Self::Mode2Form2 => [
                sync,
                header,
                HEADER_END..MODE2_SUB_HEADER_END,
                MODE2_SUB_HEADER_END..MODE2_FORM2_USER_DATA_END,
                MODE2_FORM2_USER_DATA_END..FRAME_SIZE,
            ],
        }
    }

    /// Returns the frame ranges of the selected fields in transfer order. An unselected field
    /// has an empty range.
    fn selected_ranges(self, fields: ReadCdFields) -> [Range<usize>; 5] {
        let selection = [
            fields.sync,
            fields.header,
            fields.sub_header,
            fields.user_data,
            fields.edc_ecc,
        ];
        let mut ranges = self.field_ranges();
        for (range, selected) in ranges.iter_mut().zip(selection) {
            if !selected {
                *range = 0..0;
            }
        }
        ranges
    }
}

/// Reads the sector at `lba` into `frame` and returns its sector type. The frame holds at
/// least the selected fields. A cooked sector without selected sync and EDC/ECC gets its
/// header and user data only. A gap of a data track that is not stored has the type of the
/// first sector of its track.
fn read_cd_frame(
    cdrom: &CdImage,
    lba: u32,
    fields: ReadCdFields,
    frame: &mut [u8; FRAME_SIZE],
) -> Option<ReadCdSectorType> {
    let track = cdrom.track_with_pregap_for_lba(lba)?;
    if track.track_type == TrackType::Audio {
        cdrom.read_sector_raw(lba, frame)?;
        return Some(ReadCdSectorType::Audio);
    }
    if !track.is_stored(lba) {
        cdrom.read_sector_raw(track.start_lba, frame)?;
        let sector_type = ReadCdSectorType::of_data_frame(frame);
        frame.fill(0);
        return Some(sector_type);
    }
    if usize::from(track.sector_size) == CDROM_SECTOR_SIZE && !fields.sync && !fields.edc_ecc {
        frame[HEADER_OFFSET..HEADER_END].copy_from_slice(&mode1_header(lba));
        cdrom.read_sector(lba, &mut frame[HEADER_END..EDC_OFFSET])?;
        return Some(ReadCdSectorType::Mode1);
    }
    cdrom.read_sector_raw(lba, frame)?;
    Some(ReadCdSectorType::of_data_frame(frame))
}

/// Builds the 512-byte IDENTIFY PACKET DEVICE response for an ATAPI CD-ROM.
pub(super) fn build_identify_packet_device(buffer: &mut [u8]) {
    buffer.fill(0);

    let set_word = |buf: &mut [u8], word_index: usize, value: u16| {
        let byte_index = word_index * 2;
        buf[byte_index] = value as u8;
        buf[byte_index + 1] = (value >> 8) as u8;
    };

    // Word 0: General configuration.
    // Bit 15-14: 10 = ATAPI device.
    // Bit 12-8: 00101 = CD-ROM device type.
    // Bit 7: 1 = removable media.
    // Bit 6-5: 00 = 12-byte command packet.
    // Bit 1-0: 00 = microprocessor DRQ (fast DRQ after PACKET).
    set_word(buffer, 0, 0x8580);

    // Words 10-19: Serial number (20 ASCII chars).
    let serial = b"RPC98CDROM000000    ";
    for (i, chunk) in serial.chunks(2).enumerate() {
        set_word(
            buffer,
            10 + i,
            u16::from(chunk[0]) << 8 | u16::from(chunk[1]),
        );
    }

    // Words 23-26: Firmware revision (8 ASCII chars).
    let firmware = b"1.0     ";
    for (i, chunk) in firmware.chunks(2).enumerate() {
        set_word(
            buffer,
            23 + i,
            u16::from(chunk[0]) << 8 | u16::from(chunk[1]),
        );
    }

    // Words 27-46: Model number (40 ASCII chars).
    let model = b"NEC CD-ROM DRIVE:98                     ";
    for (i, chunk) in model.chunks(2).enumerate() {
        set_word(
            buffer,
            27 + i,
            u16::from(chunk[0]) << 8 | u16::from(chunk[1]),
        );
    }

    // Word 49: Capabilities (LBA supported).
    set_word(buffer, 49, 0x0200);

    // Word 51: PIO cycle timing mode.
    set_word(buffer, 51, 0x0278);

    // Word 53: validity flags (words 54-58 and 64-70 valid).
    set_word(buffer, 53, 0x0003);

    // Word 64: PIO modes supported (mode 3 and 4).
    set_word(buffer, 64, 0x0003);

    // Word 80: Major version (ATA/ATAPI-5).
    set_word(buffer, 80, 0x003E);

    // Word 82: Command set supported (PACKET, Device Reset).
    set_word(buffer, 82, 0x0214);
}

/// Routes an ATA command written while the ATAPI channel is active.
pub(super) fn route_command(
    lle: &mut lle::Controller,
    state: &mut AtapiState,
    command: u8,
) -> IdeAction {
    match command {
        // DEVICE RESET
        0x08 => {
            state.reset();
            lle.atapi_device_reset();
            IdeAction::ScheduleCompletion
        }
        // EXECUTE DEVICE DIAGNOSTIC (0x90)
        0x90 => {
            state.reset();
            lle.atapi_device_reset();
            IdeAction::ScheduleCompletion
        }
        // PACKET (0xA0)
        0xA0 => {
            let cyl_lo = lle.read_cylinder_low();
            let cyl_hi = lle.read_cylinder_high();
            state.start_packet_command(cyl_lo, cyl_hi);
            lle.atapi_start_packet();
            IdeAction::None
        }
        // IDENTIFY PACKET DEVICE (0xA1)
        0xA1 => {
            lle.atapi_identify_packet_device(state);
            IdeAction::ScheduleCompletion
        }
        // MEDIA LOCK (0xDE)
        0xDE => {
            lle.atapi_set_ready();
            IdeAction::ScheduleCompletion
        }
        // MEDIA UNLOCK (0xDF)
        0xDF => {
            lle.atapi_set_ready();
            IdeAction::ScheduleCompletion
        }
        // IDENTIFY DEVICE (0xEC) - abort with ATAPI signature
        0xEC => {
            lle.atapi_identify_device_abort();
            IdeAction::ScheduleCompletion
        }
        // SET FEATURES (0xEF)
        0xEF => {
            let features = lle.read_atapi_features();
            match features {
                0x02 | 0x82 | 0x03 => {
                    lle.atapi_set_ready();
                    IdeAction::ScheduleCompletion
                }
                _ => {
                    lle.atapi_abort();
                    IdeAction::ScheduleCompletion
                }
            }
        }
        // All other ATA commands abort on ATAPI
        _ => {
            lle.atapi_abort();
            IdeAction::ScheduleCompletion
        }
    }
}

/// Routes a data-register word write while the ATAPI channel is active. A
/// packet that reads sectors of the disc records an access in `access`.
pub(super) fn route_write_data_word(
    lle: &mut lle::Controller,
    state: &mut AtapiState,
    optical: &mut ScsiCdrom,
    value: u16,
    current_cycle: u64,
    access: &DriveAccessFlag,
) -> IdeAction {
    let phase = lle.atapi_phase();
    match phase {
        IdePhase::PacketCommand => {
            let complete = state.receive_packet_word(value);
            if complete {
                let (media, audio) = optical.media_and_audio_mut();
                let (has_data, is_error) = state.execute_packet(media, audio, current_cycle);
                if is_error {
                    lle.atapi_command_error(state);
                } else if has_data {
                    if state.packet_reads_disc_data() {
                        access.record();
                    }
                    let transfer_size = state.current_transfer_size();
                    lle.atapi_start_data_in(transfer_size);
                } else {
                    lle.atapi_command_done();
                }
                IdeAction::ScheduleCompletion
            } else {
                IdeAction::None
            }
        }
        _ => IdeAction::None,
    }
}

/// Routes a data-register word read while the ATAPI channel is active.
pub(super) fn route_read_data_word(
    lle: &mut lle::Controller,
    state: &mut AtapiState,
) -> (u16, IdeAction) {
    let phase = lle.atapi_phase();
    if phase != IdePhase::PacketDataIn {
        return (0xFFFF, IdeAction::None);
    }

    let word = state.read_data_word();
    state.chunk_position += 2;

    if state.transfer_complete() {
        lle.atapi_command_done();
        (word, IdeAction::ScheduleCompletion)
    } else if state.chunk_complete() {
        state.start_next_chunk();
        let transfer_size = state.current_transfer_size();
        lle.atapi_start_data_in(transfer_size);
        (word, IdeAction::ScheduleCompletion)
    } else {
        (word, IdeAction::None)
    }
}

#[cfg(test)]
mod tests {
    use step_synthesis::{Clock, Rate};
    use test_support::allocation::count_allocated_bytes;

    use super::*;
    use crate::{
        cd_audio::{CdAudioPlayer, CdAudioState},
        cdrom::CdImage,
        scsi::cdrom::{bcd_to_hex, hex_to_bcd, lba_to_msf, store_address},
    };

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(8_000_000));

    fn make_test_cdimage() -> CdImage {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        let mut bin_data = vec![0u8; 2048 * 100];
        for i in 0..100u32 {
            let offset = i as usize * 2048;
            bin_data[offset] = (i >> 8) as u8;
            bin_data[offset + 1] = i as u8;
        }
        CdImage::from_cue(cue, bin_data).unwrap()
    }

    fn make_multi_track_cdimage() -> CdImage {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 00:02:00
"#;
        let mut bin_data = vec![0x11u8; 2048 * 150]; // 150 data sectors.
        bin_data.extend_from_slice(&vec![0xAAu8; 2352 * 50]); // 50 audio sectors.
        CdImage::from_cue(cue, bin_data).unwrap()
    }

    #[test]
    fn lba_to_msf_conversion() {
        assert_eq!(lba_to_msf(0), (0, 0, 0));
        assert_eq!(lba_to_msf(75), (0, 1, 0));
        assert_eq!(lba_to_msf(4500), (1, 0, 0));
        assert_eq!(lba_to_msf(4653), (1, 2, 3));
    }

    #[test]
    fn test_unit_ready_no_media() {
        let mut state = AtapiState::new();
        let (has_data, is_error) = state.cmd_test_unit_ready();
        assert!(!has_data);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_NOT_READY);
        assert_eq!(state.asc, ASC_MEDIUM_NOT_PRESENT);
    }

    #[test]
    fn test_unit_ready_media_changed() {
        let mut state = AtapiState::new();
        state.media_inserted();
        let (has_data, is_error) = state.cmd_test_unit_ready();
        assert!(!has_data);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_UNIT_ATTENTION);
        assert_eq!(state.asc, ASC_NOT_READY_TO_READY_TRANSITION);
    }

    #[test]
    fn test_unit_ready_after_acknowledgment() {
        let mut state = AtapiState::new();
        state.media_inserted();

        // First TEST UNIT READY: returns UNIT_ATTENTION.
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(is_error);

        // Second TEST UNIT READY: media_changed was cleared, should succeed.
        let (has_data, is_error) = state.cmd_test_unit_ready();
        assert!(!has_data);
        assert!(!is_error);
    }

    #[test]
    fn request_sense_returns_and_clears() {
        let mut state = AtapiState::new();
        state.set_sense(SENSE_UNIT_ATTENTION, ASC_NOT_READY_TO_READY_TRANSITION, 0);
        state.packet[4] = 18;

        let (has_data, is_error) = state.cmd_request_sense();
        assert!(has_data);
        assert!(!is_error);

        assert_eq!(state.data_buffer[0], 0x70);
        assert_eq!(state.data_buffer[2], SENSE_UNIT_ATTENTION);
        assert_eq!(state.data_buffer[12], ASC_NOT_READY_TO_READY_TRANSITION);

        // Sense should be cleared.
        assert_eq!(state.sense_key, SENSE_NO_SENSE);
    }

    #[test]
    fn inquiry_returns_cdrom_device() {
        let mut state = AtapiState::new();
        state.packet[4] = 36;

        let (has_data, _) = state.cmd_inquiry();
        assert!(has_data);
        assert_eq!(state.data_buffer[0], 0x05); // CD-ROM
        assert_eq!(state.data_buffer[1], 0x80); // Removable
    }

    #[test]
    fn read_capacity_returns_correct_values() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        let (has_data, is_error) = state.cmd_read_capacity(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Last LBA = 99 (100 sectors - 1).
        let last_lba = u32::from(state.data_buffer[0]) << 24
            | u32::from(state.data_buffer[1]) << 16
            | u32::from(state.data_buffer[2]) << 8
            | u32::from(state.data_buffer[3]);
        assert_eq!(last_lba, 99);

        // Block size = 2048.
        let block_size = u32::from(state.data_buffer[4]) << 24
            | u32::from(state.data_buffer[5]) << 16
            | u32::from(state.data_buffer[6]) << 8
            | u32::from(state.data_buffer[7]);
        assert_eq!(block_size, 2048);
    }

    #[test]
    fn read_10_reads_correct_sector() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // READ(10): LBA 42, count 1.
        state.packet = [0x28, 0, 0, 0, 0, 42, 0, 0, 1, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_10(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2048);

        // First two bytes should be sector 42 marker.
        assert_eq!(state.data_buffer[0], 0);
        assert_eq!(state.data_buffer[1], 42);
    }

    #[test]
    fn read_10_multi_sector() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // READ(10): LBA 0, count 3.
        state.packet = [0x28, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_10(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2048 * 3);

        // Sector 0.
        assert_eq!(state.data_buffer[0], 0);
        assert_eq!(state.data_buffer[1], 0);
        // Sector 1.
        assert_eq!(state.data_buffer[2048], 0);
        assert_eq!(state.data_buffer[2049], 1);
        // Sector 2.
        assert_eq!(state.data_buffer[4096], 0);
        assert_eq!(state.data_buffer[4097], 2);
    }

    #[test]
    fn read_10_out_of_range() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // LBA 200, count 1 (out of range: only 100 sectors).
        state.packet = [0x28, 0, 0, 0, 0, 200, 0, 0, 1, 0, 0, 0];

        let (_, is_error) = state.cmd_read_10(Some(&cdrom));
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
        assert_eq!(state.asc, ASC_LOGICAL_BLOCK_OUT_OF_RANGE);
    }

    #[test]
    fn read_toc_format_0() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        // READ TOC: format 0, starting track 0, allocation 1024.
        state.packet = [0x43, 0, 0, 0, 0, 0, 0, 0x04, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Header: first track 1, last track 2.
        assert_eq!(state.data_buffer[2], 1);
        assert_eq!(state.data_buffer[3], 2);

        // Track 1 descriptor at offset 4.
        assert_eq!(state.data_buffer[5], 0x14); // Data track.
        assert_eq!(state.data_buffer[6], 1); // Track number.
        // Track 1 LBA = 0.
        let t1_lba = u32::from(state.data_buffer[8]) << 24
            | u32::from(state.data_buffer[9]) << 16
            | u32::from(state.data_buffer[10]) << 8
            | u32::from(state.data_buffer[11]);
        assert_eq!(t1_lba, 0);

        // Track 2 descriptor at offset 12.
        assert_eq!(state.data_buffer[13], 0x10); // Audio track.
        assert_eq!(state.data_buffer[14], 2); // Track number.
        let t2_lba = u32::from(state.data_buffer[16]) << 24
            | u32::from(state.data_buffer[17]) << 16
            | u32::from(state.data_buffer[18]) << 8
            | u32::from(state.data_buffer[19]);
        assert_eq!(t2_lba, 150);

        // Lead-out at offset 20.
        assert_eq!(state.data_buffer[22], 0xAA);
    }

    #[test]
    fn mode_sense_page_0f_nec_compat() {
        let mut state = AtapiState::new();
        assert!(!state.bcd_msf_mode);

        // MODE SENSE(10): page 0x0F with a short 24-byte allocation. This is
        // the form used by the real-mode DOS CD-ROM stack.
        state.packet = [0x5A, 0, 0x0F, 0, 0, 0, 0, 0x00, 0x18, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Mode parameter header is 8 bytes.
        // Mode page 0x0F should be at offset 8.
        assert_eq!(state.data_buffer[8], 0x0F); // Page code.
        assert_eq!(state.data_buffer[9], 0x10); // Page length = 16 bytes.
        // A 24-byte request should return 24 bytes and advertise 22 bytes
        // after the length field, not the larger untruncated page set.
        assert_eq!(state.data_size, 24);
        assert_eq!(state.data_buffer[0], 0x00);
        assert_eq!(state.data_buffer[1], 0x16);

        // Byte 4: bit 0 (audio play) | bit 7 (lock state).
        // Byte 5: audio manipulation bits.
        assert_eq!(state.data_buffer[12], 0x81);
        assert_eq!(state.data_buffer[13], 0x18);

        // Requesting page 0x0F activates BCD MSF mode (NEC neccdd.sys quirk).
        assert!(state.bcd_msf_mode);
    }

    #[test]
    fn start_stop_unit_eject() {
        let mut state = AtapiState::new();
        state.media_loaded = true;

        // START/STOP: LoEj=1, Start=0 -> eject.
        state.packet = [0x1B, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0];

        let (_, is_error) = state.cmd_start_stop_unit();
        assert!(!is_error);
        assert!(!state.media_loaded);
        assert!(state.media_changed);
    }

    #[test]
    fn start_stop_unit_eject_prevented() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        state.prevent_removal = true;

        // START/STOP: LoEj=1, Start=0 -> eject (should fail).
        state.packet = [0x1B, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0];

        let (_, is_error) = state.cmd_start_stop_unit();
        assert!(is_error);
        assert!(state.media_loaded); // Still loaded.
    }

    #[test]
    fn prevent_allow_medium_removal() {
        let mut state = AtapiState::new();

        // Prevent removal.
        state.packet = [0x1E, 0, 0, 0, 0x01, 0, 0, 0, 0, 0, 0, 0];
        state.cmd_prevent_allow_medium_removal();
        assert!(state.prevent_removal);

        // Allow removal.
        state.packet = [0x1E, 0, 0, 0, 0x00, 0, 0, 0, 0, 0, 0, 0];
        state.cmd_prevent_allow_medium_removal();
        assert!(!state.prevent_removal);
    }

    #[test]
    fn media_change_state_machine() {
        let mut state = AtapiState::new();

        // No media: TEST UNIT READY fails with NOT_READY / MEDIUM_NOT_PRESENT.
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_NOT_READY);
        assert_eq!(state.asc, ASC_MEDIUM_NOT_PRESENT);

        // REQUEST SENSE returns the NOT_READY sense data.
        state.packet[4] = 18;
        let (has_data, _) = state.cmd_request_sense();
        assert!(has_data);
        assert_eq!(state.data_buffer[2], SENSE_NOT_READY);
        assert_eq!(state.data_buffer[12], ASC_MEDIUM_NOT_PRESENT);
        // After REQUEST SENSE, sense is cleared.
        assert_eq!(state.sense_key, SENSE_NO_SENSE);

        // Insert media.
        state.media_inserted();

        // TEST UNIT READY: UNIT_ATTENTION / NOT_READY_TO_READY_TRANSITION.
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_UNIT_ATTENTION);
        assert_eq!(state.asc, ASC_NOT_READY_TO_READY_TRANSITION);

        // REQUEST SENSE returns the UNIT_ATTENTION sense data and clears it.
        state.packet[4] = 18;
        let (has_data, _) = state.cmd_request_sense();
        assert!(has_data);
        assert_eq!(state.data_buffer[2], SENSE_UNIT_ATTENTION);
        assert_eq!(state.data_buffer[12], ASC_NOT_READY_TO_READY_TRANSITION);

        // TEST UNIT READY: now succeeds (media_changed was cleared by REQUEST SENSE).
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(!is_error);

        // Eject media.
        state.media_ejected();

        // TEST UNIT READY: NOT_READY / MEDIUM_NOT_PRESENT.
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_NOT_READY);
        assert_eq!(state.asc, ASC_MEDIUM_NOT_PRESENT);
    }

    #[test]
    fn unsupported_command() {
        let mut state = AtapiState::new();
        state.packet[0] = 0xFF;

        let (_, is_error) = state.cmd_unsupported();
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
        assert_eq!(state.asc, ASC_INVALID_COMMAND_OPERATION_CODE);
    }

    #[test]
    fn identify_packet_device_data() {
        let mut buffer = [0u8; 512];
        build_identify_packet_device(&mut buffer);

        let word0 = u16::from(buffer[0]) | (u16::from(buffer[1]) << 8);
        assert_eq!(word0, 0x8580);

        // Word 49: LBA.
        let word49 = u16::from(buffer[98]) | (u16::from(buffer[99]) << 8);
        assert_eq!(word49, 0x0200);
    }

    #[test]
    fn packet_receive_flow() {
        let mut state = AtapiState::new();
        state.start_packet_command(0xFE, 0xFF);

        // Write 6 words (12 bytes). Bytes are stored in little-endian:
        // word low byte -> packet[pos], word high byte -> packet[pos+1].
        // Packet for READ(10) LBA=0 count=1:
        // Byte 0: 0x28, Byte 1: 0x00, ... Byte 7: 0x00, Byte 8: 0x01
        assert!(!state.receive_packet_word(0x0028)); // byte[0]=0x28, byte[1]=0x00
        assert!(!state.receive_packet_word(0x0000)); // byte[2]=0x00, byte[3]=0x00
        assert!(!state.receive_packet_word(0x0000)); // byte[4]=0x00, byte[5]=0x00
        assert!(!state.receive_packet_word(0x0000)); // byte[6]=0x00, byte[7]=0x00
        assert!(!state.receive_packet_word(0x0001)); // byte[8]=0x01, byte[9]=0x00
        assert!(state.receive_packet_word(0x0000)); // byte[10]=0x00, byte[11]=0x00

        assert_eq!(state.packet[0], 0x28); // READ(10)
        assert_eq!(state.packet[7], 0x00);
        assert_eq!(state.packet[8], 0x01);
    }

    #[test]
    fn seek_in_range() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0x2B, 0, 0, 0, 0, 50, 0, 0, 0, 0, 0, 0];
        let (_, is_error) = state.cmd_seek(Some(&cdrom));
        assert!(!is_error);
    }

    #[test]
    fn seek_out_of_range() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0x2B, 0, 0, 0, 0, 200, 0, 0, 0, 0, 0, 0];
        let (_, is_error) = state.cmd_seek(Some(&cdrom));
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
    }

    #[test]
    fn mechanism_status_with_media() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        state.packet = [0xBD, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0];

        let (has_data, _) = state.cmd_mechanism_status();
        assert!(has_data);
        assert_eq!(state.data_buffer[1] & 0x20, 0x20); // Disc present.
    }

    #[test]
    fn mechanism_status_without_media() {
        let mut state = AtapiState::new();
        state.packet = [0xBD, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0];

        let (has_data, _) = state.cmd_mechanism_status();
        assert!(has_data);
        assert_eq!(state.data_buffer[1] & 0x20, 0x00); // No disc.
    }

    #[test]
    fn read_toc_session_info() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // READ TOC format 1 (session info).
        state.packet = [0x43, 0, 0, 0, 0, 0, 0, 0x00, 0x0C, 0x40, 0, 0];

        let (has_data, _) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert_eq!(state.data_buffer[2], 1); // First session.
        assert_eq!(state.data_buffer[3], 1); // Last session.
    }

    #[test]
    fn mode_sense_all_pages() {
        let mut state = AtapiState::new();
        assert!(!state.bcd_msf_mode);

        // MODE SENSE(10): page 0x3F (all pages), large allocation.
        state.packet = [0x5A, 0, 0x3F, 0, 0, 0, 0, 0x04, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Verify all four pages are present by scanning for page codes after
        // the 8-byte mode parameter header.
        let mut found_pages = Vec::new();
        let mut offset = 8;
        while offset + 1 < state.data_size {
            let page_code = state.data_buffer[offset] & 0x3F;
            let page_length = state.data_buffer[offset + 1] as usize;
            found_pages.push(page_code);
            offset += if page_code == 0x0F {
                16
            } else {
                2 + page_length
            };
        }
        assert!(
            found_pages.contains(&0x01),
            "missing page 0x01 (error recovery)"
        );
        assert!(
            found_pages.contains(&0x0E),
            "missing page 0x0E (audio control)"
        );
        assert!(
            found_pages.contains(&0x0F),
            "missing page 0x0F (NEC vendor)"
        );
        assert!(
            found_pages.contains(&0x2A),
            "missing page 0x2A (capabilities)"
        );

        // All-pages includes 0x0F, so BCD mode should be activated.
        assert!(state.bcd_msf_mode);
    }

    #[test]
    fn mode_sense_invalid_page() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x05, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];

        let (_, is_error) = state.cmd_mode_sense_10(None);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
    }

    #[test]
    fn read_sub_channel_minimal() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0x42, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0];

        let cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);
        let (has_data, is_error) = state.cmd_read_sub_channel(Some(&cdrom), &cd_audio, 0);
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_buffer[1], 0x15); // No audio status.
    }

    /// Builds the subchannel block of a sector with the given Q channel and
    /// ones in all other channels.
    fn subchannel_block(sub_q: &[u8; 12]) -> [u8; 96] {
        let mut block = [0xFFu8; 96];
        block[12..24].copy_from_slice(sub_q);
        block
    }

    fn make_raw_data_sector_atapi(byte: u8) -> Vec<u8> {
        let mut sector = vec![0u8; 2352];
        sector[0] = 0x00;
        for value in &mut sector[1..11] {
            *value = 0xFF;
        }
        sector[11] = 0x00;
        sector[15] = 0x01;
        for value in &mut sector[16..16 + 2048] {
            *value = byte;
        }
        sector
    }

    #[test]
    fn read_sub_channel_uses_disc_subq_when_present() {
        let ccd = "[TRACK 1]\nMODE=1\nINDEX 1=0\n";
        let img: Vec<u8> = (0..2)
            .flat_map(|_| make_raw_data_sector_atapi(0x00))
            .collect();
        // Control=4 (data), ADR=1, track 1, index 1, relative MSF 03:58:01
        // (BCD), absolute MSF 04:00:01 (BCD).
        let sub_q = [
            0x41u8, 0x01, 0x01, 0x03, 0x58, 0x01, 0x00, 0x04, 0x00, 0x01, 0x8D, 0xB4,
        ];
        let mut sub_data = Vec::new();
        sub_data.extend_from_slice(&subchannel_block(&sub_q));
        sub_data.extend_from_slice(&[0u8; 96]);

        let cdrom = CdImage::from_ccd(ccd, img, Some(sub_data)).unwrap();

        let mut state = AtapiState::new();
        state.media_loaded = true;
        // packet[1] bit 1 = MSF, packet[2] bit 6 = Sub-Q, packet[3] = format 0x01.
        state.packet = [0x42, 0x02, 0x40, 0x01, 0, 0, 0, 0, 16, 0, 0, 0];

        let cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);
        let (has_data, is_error) = state.cmd_read_sub_channel(Some(&cdrom), &cd_audio, 0);
        assert!(has_data);
        assert!(!is_error);

        // ADR/Control: nibble-swap of Sub-Q byte 0.
        assert_eq!(state.data_buffer[5], 0x14);
        assert_eq!(state.data_buffer[6], 1); // Track.
        assert_eq!(state.data_buffer[7], 1); // Index.
        // Absolute MSF.
        assert_eq!(&state.data_buffer[8..12], &[0u8, 4, 0, 1]);
        // Relative MSF.
        assert_eq!(&state.data_buffer[12..16], &[0u8, 3, 58, 1]);
    }

    #[test]
    fn read_toc_multi_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        state.packet = [0x43, 0, 0, 0, 0, 0, 0, 0x04, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Should have 2 track entries + lead-out.
        assert_eq!(state.data_buffer[2], 1); // First track.
        assert_eq!(state.data_buffer[3], 2); // Last track.

        // Track 1: data at LBA 0.
        assert_eq!(state.data_buffer[5], 0x14); // Data.
        assert_eq!(state.data_buffer[6], 1);

        // Track 2: audio at LBA 150.
        assert_eq!(state.data_buffer[13], 0x10); // Audio.
        assert_eq!(state.data_buffer[14], 2);
        let t2_lba = u32::from(state.data_buffer[16]) << 24
            | u32::from(state.data_buffer[17]) << 16
            | u32::from(state.data_buffer[18]) << 8
            | u32::from(state.data_buffer[19]);
        assert_eq!(t2_lba, 150);
    }

    #[test]
    fn read_toc_format_0_msf() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        // TIME bit set (byte 1 bit 1), format 0, allocation_length=1024.
        state.packet = [0x43, 0x02, 0, 0, 0, 0, 0, 0x04, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Track 1 at LBA 0 => MSF = (0+150) = 0:02:00 => bytes: [0, 0, 2, 0].
        assert_eq!(state.data_buffer[4 + 4], 0); // Reserved.
        assert_eq!(state.data_buffer[4 + 5], 0); // M=0.
        assert_eq!(state.data_buffer[4 + 6], 2); // S=2.
        assert_eq!(state.data_buffer[4 + 7], 0); // F=0.

        // Track 2 at LBA 150 => MSF = (150+150)=300 = 0:04:00 => bytes: [0, 0, 4, 0].
        assert_eq!(state.data_buffer[12 + 4], 0);
        assert_eq!(state.data_buffer[12 + 5], 0);
        assert_eq!(state.data_buffer[12 + 6], 4);
        assert_eq!(state.data_buffer[12 + 7], 0);
    }

    #[test]
    fn read_toc_format_0_lba() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        // TIME bit NOT set, format 0.
        state.packet = [0x43, 0x00, 0, 0, 0, 0, 0, 0x04, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Track 1 at LBA 0 => big-endian [0, 0, 0, 0].
        let t1_lba = u32::from(state.data_buffer[8]) << 24
            | u32::from(state.data_buffer[9]) << 16
            | u32::from(state.data_buffer[10]) << 8
            | u32::from(state.data_buffer[11]);
        assert_eq!(t1_lba, 0);

        // Track 2 at LBA 150 => big-endian.
        let t2_lba = u32::from(state.data_buffer[16]) << 24
            | u32::from(state.data_buffer[17]) << 16
            | u32::from(state.data_buffer[18]) << 8
            | u32::from(state.data_buffer[19]);
        assert_eq!(t2_lba, 150);
    }

    #[test]
    fn read_toc_format_1_msf() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // TIME bit set, format 1 (via byte 9 bits 6-7 = 01).
        state.packet = [0x43, 0x02, 0, 0, 0, 0, 0, 0x00, 0x0C, 0x40, 0, 0];

        let (has_data, is_error) = state.cmd_read_toc(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);

        // Session descriptor: track 1 at LBA 0 => MSF = 0:02:00.
        assert_eq!(state.data_buffer[8], 0);
        assert_eq!(state.data_buffer[9], 0);
        assert_eq!(state.data_buffer[10], 2);
        assert_eq!(state.data_buffer[11], 0);
    }

    #[test]
    fn identify_packet_device_word_82() {
        let mut buffer = vec![0u8; 512];
        build_identify_packet_device(&mut buffer);

        // Word 82 should be 0x0214 (PACKET + Device Reset).
        let word_82 = u16::from(buffer[164]) | (u16::from(buffer[165]) << 8);
        assert_eq!(word_82, 0x0214);
    }

    #[test]
    fn store_address_lba() {
        let mut buf = [0u8; 4];
        store_address(&mut buf, 0x12345678, false, false);
        assert_eq!(buf, [0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn store_address_msf() {
        let mut buf = [0u8; 4];
        // LBA 0 + 150 = 150 frames = 0:02:00.
        store_address(&mut buf, 0, true, false);
        assert_eq!(buf, [0, 0, 2, 0]);

        // LBA 150 + 150 = 300 frames = 0:04:00.
        store_address(&mut buf, 150, true, false);
        assert_eq!(buf, [0, 0, 4, 0]);

        // LBA 4350 + 150 = 4500 = 1:00:00.
        store_address(&mut buf, 4350, true, false);
        assert_eq!(buf, [0, 1, 0, 0]);
    }

    #[test]
    fn store_address_msf_bcd() {
        let mut buf = [0u8; 4];
        // LBA 0 + 150 = 0:02:00 => BCD: 0x00, 0x02, 0x00.
        store_address(&mut buf, 0, true, true);
        assert_eq!(buf, [0, 0x00, 0x02, 0x00]);

        // LBA 4350 + 150 = 1:00:00 => BCD: 0x01, 0x00, 0x00.
        store_address(&mut buf, 4350, true, true);
        assert_eq!(buf, [0, 0x01, 0x00, 0x00]);

        // LBA 329925 + 150 = 330075 = 73:21:00 => BCD: 0x73, 0x21, 0x00.
        store_address(&mut buf, 329925, true, true);
        assert_eq!(buf, [0, 0x73, 0x21, 0x00]);

        // LBA 337424 + 150 = 337574 = 75:00:74 => BCD: 0x75, 0x00, 0x74.
        store_address(&mut buf, 337424, true, true);
        assert_eq!(buf, [0, 0x75, 0x00, 0x74]);
    }

    #[test]
    fn store_address_msf_bcd_overflow_clamped() {
        let mut buf = [0u8; 4];
        // 100 min = 100*60*75 = 450000 frames. LBA = 450000 - 150 = 449850.
        // store_address adds 150: lba_to_msf(449850 + 150) = lba_to_msf(450000)
        //   frame = 450000 % 75 = 0, seconds = (450000/75) % 60 = 0, minutes = (450000/75/60) = 100
        // Minutes > 99 in BCD mode => clamp to [0, 0xFF, 0x59, 0x74].
        store_address(&mut buf, 449850, true, true);
        assert_eq!(buf, [0, 0xFF, 0x59, 0x74]);
    }

    #[test]
    fn store_address_msf_bcd_boundary_99_minutes() {
        let mut buf = [0u8; 4];
        // 99 min exactly: 99*60*75 = 445500 frames. LBA = 445500 - 150 = 445350.
        // store_address adds 150: lba_to_msf(445350 + 150) = lba_to_msf(445500)
        //   = 99:00:00 => BCD [0, 0x99, 0x00, 0x00]. Should NOT be clamped.
        store_address(&mut buf, 445350, true, true);
        assert_eq!(buf, [0, 0x99, 0x00, 0x00]);
    }

    #[test]
    fn identify_packet_device_model_string() {
        let mut buffer = [0u8; 512];
        build_identify_packet_device(&mut buffer);
        // Words 27-46 = model string (40 bytes, ATA byte-swapped).
        let mut model = [0u8; 40];
        for i in 0..20 {
            let word_offset = (27 + i) * 2;
            model[i * 2] = buffer[word_offset + 1]; // High byte first (ATA swap).
            model[i * 2 + 1] = buffer[word_offset]; // Low byte second.
        }
        let model_str = core::str::from_utf8(&model).unwrap();
        assert!(model_str.starts_with("NEC CD-ROM DRIVE:98"));
    }

    #[test]
    fn inquiry_product_id_nec98() {
        let mut state = AtapiState::new();
        state.packet[4] = 36;
        let (has_data, _) = state.cmd_inquiry();
        assert!(has_data);
        // Product ID at bytes 16-31.
        let product = &state.data_buffer[16..32];
        assert_eq!(product, b"CD-ROM DRIVE:98 ");
    }

    #[test]
    fn hex_to_bcd_roundtrip() {
        for val in 0..100u8 {
            assert_eq!(bcd_to_hex(hex_to_bcd(val)), val);
        }
    }

    #[test]
    fn hex_to_bcd_specific_values() {
        assert_eq!(hex_to_bcd(0), 0x00);
        assert_eq!(hex_to_bcd(9), 0x09);
        assert_eq!(hex_to_bcd(10), 0x10);
        assert_eq!(hex_to_bcd(59), 0x59);
        assert_eq!(hex_to_bcd(74), 0x74);
        assert_eq!(hex_to_bcd(99), 0x99);
    }

    #[test]
    fn bcd_to_hex_specific_values() {
        assert_eq!(bcd_to_hex(0x00), 0);
        assert_eq!(bcd_to_hex(0x09), 9);
        assert_eq!(bcd_to_hex(0x10), 10);
        assert_eq!(bcd_to_hex(0x59), 59);
        assert_eq!(bcd_to_hex(0x74), 74);
        assert_eq!(bcd_to_hex(0x99), 99);
    }

    #[test]
    fn media_change_not_cleared_by_read_10() {
        let mut state = AtapiState::new();
        state.media_inserted();
        let cdrom = make_test_cdimage();

        // READ(10) with media_changed: should return UNIT_ATTENTION.
        state.packet = [0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
        let (_, is_error) = state.cmd_read_10(Some(&cdrom));
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_UNIT_ATTENTION);

        // media_changed should NOT have been cleared by READ(10).
        assert!(state.media_changed);

        // TEST UNIT READY should also see the UNIT_ATTENTION and clear it.
        let (_, is_error) = state.cmd_test_unit_ready();
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_UNIT_ATTENTION);
        assert!(!state.media_changed);
    }

    #[test]
    fn inquiry_clears_media_changed() {
        let mut state = AtapiState::new();
        state.media_inserted();
        assert!(state.media_changed);

        state.packet = [0x12, 0, 0, 0, 36, 0, 0, 0, 0, 0, 0, 0];
        let (has_data, is_error) = state.cmd_inquiry();
        assert!(has_data);
        assert!(!is_error);
        assert!(!state.media_changed);
    }

    #[test]
    fn mode_sense_page_0d_present() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x0D, 0, 0, 0, 0, 0x00, 0xFF, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Page 0x0D should start at offset 8.
        assert_eq!(state.data_buffer[8], 0x0D);
        assert_eq!(state.data_buffer[9], 0x06);
        assert_eq!(state.data_buffer[13], 0x3C);
        assert_eq!(state.data_buffer[15], 0x4B);
    }

    #[test]
    fn mode_sense_all_pages_includes_0d() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x3F, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Find page 0x0D in the all-pages response (after page 0x01).
        // Page 0x01: 8 bytes. So 0x0D starts at offset 8+8=16.
        assert_eq!(state.data_buffer[16], 0x0D);
    }

    #[test]
    fn mode_sense_medium_type_no_disc() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x01, 0, 0, 0, 0, 0x00, 0xFF, 0, 0, 0];

        let (has_data, _) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert_eq!(state.data_buffer[2], 0x70);
    }

    #[test]
    fn mode_sense_medium_type_data_disc() {
        let mut state = AtapiState::new();
        let cdrom = make_test_cdimage();
        state.packet = [0x5A, 0, 0x01, 0, 0, 0, 0, 0x00, 0xFF, 0, 0, 0];

        let (has_data, _) = state.cmd_mode_sense_10(Some(&cdrom));
        assert!(has_data);
        assert_eq!(state.data_buffer[2], 0x01);
    }

    #[test]
    fn mode_sense_medium_type_mixed_disc() {
        let mut state = AtapiState::new();
        let cdrom = make_multi_track_cdimage();
        state.packet = [0x5A, 0, 0x01, 0, 0, 0, 0, 0x00, 0xFF, 0, 0, 0];

        let (has_data, _) = state.cmd_mode_sense_10(Some(&cdrom));
        assert!(has_data);
        assert_eq!(state.data_buffer[2], 0x03);
    }

    #[test]
    fn medium_type_helper() {
        assert_eq!(medium_type(None), 0x70);

        let data_disc = make_test_cdimage();
        assert_eq!(medium_type(Some(&data_disc)), 0x01);

        let mixed_disc = make_multi_track_cdimage();
        assert_eq!(medium_type(Some(&mixed_disc)), 0x03);
    }

    #[test]
    fn msf_to_lba_conversion() {
        // MSF 0:02:00 (150 frames) = LBA 0.
        assert_eq!(msf_to_lba(0, 2, 0), 0);
        // MSF 0:02:01 = LBA 1.
        assert_eq!(msf_to_lba(0, 2, 1), 1);
        // MSF 0:00:00 saturates to LBA 0 (pre-gap).
        assert_eq!(msf_to_lba(0, 0, 0), 0);
    }

    #[test]
    fn mode_select_10_without_save_pages() {
        let mut state = AtapiState::new();
        // MODE SELECT(10): no save pages bit.
        state.packet = [0x55, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (has_data, is_error) = state.cmd_mode_select_10();
        assert!(!has_data);
        assert!(!is_error);
    }

    #[test]
    fn mode_select_10_with_save_pages() {
        let mut state = AtapiState::new();
        // MODE SELECT(10): save pages bit set.
        state.packet = [0x55, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (has_data, is_error) = state.cmd_mode_select_10();
        assert!(!has_data);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
        assert_eq!(state.asc, ASC_SAVING_PARAMETERS_NOT_SUPPORTED);
    }

    #[test]
    fn get_configuration_returns_cdrom_profile() {
        let mut state = AtapiState::new();
        // GET CONFIGURATION: allocation length = 256.
        state.packet = [0x46, 0, 0, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];
        let (has_data, is_error) = state.cmd_get_configuration();
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 8);
        // Current profile: CD-ROM (0x0008).
        assert_eq!(state.data_buffer[6], 0x00);
        assert_eq!(state.data_buffer[7], 0x08);
    }

    #[test]
    fn play_audio_succeeds() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();
        let mut cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);
        // PLAY AUDIO(10): start LBA 150, length 50 sectors.
        state.packet = [0x45, 0, 0, 0, 0, 150, 0, 0, 50, 0, 0, 0];
        let (has_data, is_error) = state.cmd_play_audio(Some(&cdrom), &mut cd_audio, 0);
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(cd_audio.state(0), CdAudioState::Playing);
    }

    #[test]
    fn play_audio_msf_succeeds() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();
        let mut cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);
        // PLAY AUDIO MSF: start 0:04:00 (LBA 150), end 0:04:50 (LBA 200).
        state.packet = [0x47, 0, 0, 0, 4, 0, 0, 4, 50, 0, 0, 0];
        let (has_data, is_error) = state.cmd_play_audio_msf(Some(&cdrom), &mut cd_audio, 0);
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(cd_audio.state(0), CdAudioState::Playing);
    }

    #[test]
    fn play_audio_msf_bcd_mode_decodes_packet_addresses() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        state.bcd_msf_mode = true;
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0xAAu8; 2352 * 1400];
        let cdrom = CdImage::from_cue(cue, bin_data).unwrap();
        let mut cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);

        // PLAY AUDIO MSF in NEC BCD mode:
        // start 0:12:34 (LBA 784), end 0:12:35 (LBA 785).
        state.packet = [0x47, 0, 0, 0x00, 0x12, 0x34, 0x00, 0x12, 0x35, 0, 0, 0];
        let (has_data, is_error) = state.cmd_play_audio_msf(Some(&cdrom), &mut cd_audio, 0);
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(cd_audio.state(0), CdAudioState::Playing);

        let (_, start_lba, end_lba) = cd_audio.current_position(0);
        assert_eq!(start_lba, 784);
        assert_eq!(end_lba, 785);
    }

    #[test]
    fn pause_resume_succeeds() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();
        let mut cd_audio = CdAudioPlayer::new(CYCLE_CLOCK);
        // Start playback first.
        state.packet = [0x45, 0, 0, 0, 0, 150, 0, 0, 50, 0, 0, 0];
        state.cmd_play_audio(Some(&cdrom), &mut cd_audio, 0);
        // Pause.
        state.packet = [0x4B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (has_data, is_error) = state.cmd_pause_resume(Some(&cdrom), &mut cd_audio, 0);
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(cd_audio.state(0), CdAudioState::Paused);
        // Resume.
        state.packet = [0x4B, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
        let (has_data, is_error) = state.cmd_pause_resume(Some(&cdrom), &mut cd_audio, 0);
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(cd_audio.state(0), CdAudioState::Playing);
    }

    #[test]
    fn read_cd_msf_reads_correct_sector() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        // READ CD MSF: start MSF 0:02:42 (LBA 42), end MSF 0:02:43 (LBA 43), user data only.
        state.packet = [0xB9, 0, 0, 0, 2, 42, 0, 2, 43, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd_msf(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2048);
        // Sector 42 marker.
        assert_eq!(state.data_buffer[0], 0);
        assert_eq!(state.data_buffer[1], 42);
    }

    /// Verifies that READ CD of a cooked sector returns the sync, the header, the user data
    /// and the built EDC and ECC.
    #[test]
    fn read_cd_with_sync_and_header_on_cooked_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 16, 0, 0, 1, 0xF8, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2352);

        let mut frame = [0u8; 2352];
        assert_eq!(cdrom.read_sector_raw(16, &mut frame), Some(2352));
        assert_eq!(state.data_buffer.as_slice(), frame.as_slice());
        assert_eq!(
            state.data_buffer[..12],
            [
                0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00
            ]
        );
        assert_eq!(state.data_buffer[12..16], [0x00, 0x02, 0x16, 0x01]);
        assert_eq!(state.data_buffer[16], 0);
        assert_eq!(state.data_buffer[17], 16);
        assert!(state.data_buffer[2068..2076].iter().all(|&byte| byte == 0));
        assert!(state.data_buffer[2076..2352].iter().any(|&byte| byte != 0));
    }

    /// Builds a raw Mode 2 frame at the given LBA with the given submode and user data byte.
    fn make_mode2_frame(lba: u32, submode: u8, user_byte: u8) -> [u8; 2352] {
        let mut frame = [0u8; 2352];
        frame[1..11].fill(0xFF);
        frame[12..16].copy_from_slice(&mode1_header(lba));
        frame[15] = 2;
        frame[16..24].copy_from_slice(&[0, 0, submode, 0, 0, 0, submode, 0]);
        frame[24..].fill(user_byte);
        frame
    }

    /// Builds a raw Mode 2 image whose sectors 0 to 19 are Form 1 and sector 20 is Form 2.
    fn make_mode2_cdimage() -> CdImage {
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n";
        let mut bin_data = Vec::new();
        for lba in 0..20 {
            bin_data.extend_from_slice(&make_mode2_frame(lba, 0x08, 0x21));
        }
        bin_data.extend_from_slice(&make_mode2_frame(20, 0x20, 0x22));
        CdImage::from_cue(cue, bin_data).unwrap()
    }

    /// Verifies that READ CD MSF of a cooked sector returns the sync, the header and the EDC
    /// and ECC of the built frame.
    #[test]
    fn read_cd_msf_with_sync_header_and_edc_ecc_on_cooked_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0xB9, 0, 0, 0, 2, 16, 0, 2, 17, 0xA8, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd_msf(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 304);

        let mut frame = [0u8; 2352];
        assert_eq!(cdrom.read_sector_raw(16, &mut frame), Some(2352));
        assert_eq!(state.data_buffer[..16], frame[..16]);
        assert_eq!(state.data_buffer[16..], frame[2064..]);
    }

    /// Verifies that READ CD with all fields of a raw Mode 2 Form 1 sector returns its frame.
    #[test]
    fn read_cd_all_fields_on_mode2_form1_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_mode2_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 5, 0, 0, 1, 0xF8, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2352);
        assert_eq!(
            state.data_buffer.as_slice(),
            make_mode2_frame(5, 0x08, 0x21)
        );
    }

    /// Verifies that READ CD with the user data of a Mode 2 Form 2 sector returns 2324 bytes.
    #[test]
    fn read_cd_user_data_on_mode2_form2_sector() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_mode2_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 20, 0, 0, 1, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2324);
        assert!(state.data_buffer.iter().all(|&byte| byte == 0x22));
    }

    /// Verifies that READ CD with the user data of an audio sector returns 2352 bytes.
    #[test]
    fn read_cd_user_data_on_audio_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 160, 0, 0, 1, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2352);
        assert!(state.data_buffer.iter().all(|&byte| byte == 0xAA));
    }

    /// Verifies that READ CD of the header and user data of a cooked sector equals the
    /// matching part of the built frame.
    #[test]
    fn read_cd_header_and_user_data_on_cooked_track() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 16, 0, 0, 1, 0x30, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2052);

        let mut frame = [0u8; 2352];
        assert_eq!(cdrom.read_sector_raw(16, &mut frame), Some(2352));
        assert_eq!(state.data_buffer.as_slice(), &frame[12..2064]);
    }

    /// Verifies that READ CD of the sub-header of a Mode 1 sector completes without data.
    #[test]
    fn read_cd_sub_header_of_mode1_sector_has_no_data() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 16, 0, 0, 1, 0x40, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(!has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 0);
    }

    /// Verifies that READ CD returns zeros for a pregap that the data file lacks, with and
    /// without a selected header, and continues from an audio pregap with its track.
    #[test]
    fn read_cd_of_missing_pregaps_returns_zeros() {
        let cue = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 MODE1/2048
    PREGAP 00:00:02
    INDEX 01 00:00:00
FILE \"3.bin\" BINARY
  TRACK 03 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:00
";
        let files = vec![vec![0x33; 2352], vec![0x11; 3 * 2048], vec![0x22; 3 * 2352]];
        let cdrom = CdImage::from_cue_files(cue, files).unwrap();
        let mut state = AtapiState::new();
        state.media_loaded = true;

        for (flags, size) in [(0x10, 2048), (0x30, 2052), (0xF8, 2352)] {
            state.packet = [0xBE, 0, 0, 0, 0, 1, 0, 0, 2, flags, 0, 0];
            assert_eq!(state.cmd_read_cd(Some(&cdrom)), (true, false));
            assert_eq!(state.data_size, 2 * size);
            assert!(state.data_buffer.iter().all(|&byte| byte == 0));
        }

        state.packet = [0xBE, 0, 0, 0, 0, 6, 0, 0, 3, 0x10, 0, 0];
        assert_eq!(state.cmd_read_cd(Some(&cdrom)), (true, false));
        assert_eq!(state.data_size, 3 * 2352);
        assert!(state.data_buffer[..2 * 2352].iter().all(|&byte| byte == 0));
        assert!(
            state.data_buffer[2 * 2352..]
                .iter()
                .all(|&byte| byte == 0x22)
        );
    }

    /// Verifies that READ CD runs from a data track into its postgap with the field sizes of the
    /// track.
    #[test]
    fn read_cd_runs_from_the_track_into_its_postgap() {
        let cue = "FILE \"1.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
    POSTGAP 00:00:02
";
        let cdrom = CdImage::from_cue(cue, vec![0x11; 3 * 2048]).unwrap();
        let mut state = AtapiState::new();
        state.media_loaded = true;
        for (flags, size) in [(0x10, 2048), (0xF8, 2352)] {
            state.packet = [0xBE, 0, 0, 0, 0, 2, 0, 0, 3, flags, 0, 0];
            assert_eq!(state.cmd_read_cd(Some(&cdrom)), (true, false));
            assert_eq!(state.data_size, 3 * size);
            let (track, postgap) = state.data_buffer.split_at(size);
            assert!(track.contains(&0x11));
            assert!(postgap.iter().all(|&byte| byte == 0));
        }
    }

    /// Verifies that READ CD runs from a missing Mode 2 pregap into its track with the field
    /// sizes of the track, for both forms.
    #[test]
    fn read_cd_runs_from_a_missing_mode2_pregap_into_the_track() {
        let cue = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 MODE2/2352
    PREGAP 00:00:02
    INDEX 01 00:00:00
";
        for (submode, user_data_size) in [(0x08, 2048), (SUBMODE_FORM2, 2324)] {
            let mut sector = vec![0x55; FRAME_SIZE];
            sector[FRAME_MODE_OFFSET] = 2;
            sector[MODE2_SUBMODE_OFFSET] = submode;
            let files = vec![vec![0x33; FRAME_SIZE], sector.repeat(2)];
            let cdrom = CdImage::from_cue_files(cue, files).unwrap();
            let mut state = AtapiState::new();
            state.media_loaded = true;

            // Sub-header and user data of LBA 1 to 4. The track starts at LBA 3.
            state.packet = [0xBE, 0, 0, 0, 0, 1, 0, 0, 4, 0x50, 0, 0];
            assert_eq!(state.cmd_read_cd(Some(&cdrom)), (true, false));
            let sector_size = 8 + user_data_size;
            assert_eq!(state.data_size, 4 * sector_size);
            let (pregap, track) = state.data_buffer.split_at(2 * sector_size);
            assert!(pregap.iter().all(|&byte| byte == 0));
            for data in track.chunks(sector_size) {
                assert_eq!(data, &sector[HEADER_END..HEADER_END + sector_size]);
            }
        }
    }

    /// Verifies that READ CD of a range past the end of the disc fails before it allocates
    /// the transfer.
    #[test]
    fn read_cd_range_past_the_disc_fails() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_test_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(!has_data);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
        assert_eq!(state.asc, ASC_LOGICAL_BLOCK_OUT_OF_RANGE);
        assert!(state.data_buffer.len() < 2352);
    }

    /// Verifies that READ CD across a data and an audio sector ends with ILLEGAL MODE FOR
    /// THIS TRACK.
    #[test]
    fn read_cd_across_sector_types_fails() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        let cdrom = make_multi_track_cdimage();

        state.packet = [0xBE, 0, 0, 0, 0, 149, 0, 0, 2, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd(Some(&cdrom));
        assert!(!has_data);
        assert!(is_error);
        assert_eq!(state.sense_key, SENSE_ILLEGAL_REQUEST);
        assert_eq!(state.asc, ASC_ILLEGAL_MODE_FOR_THIS_TRACK);
    }

    #[test]
    fn read_cd_msf_bcd_mode() {
        let mut state = AtapiState::new();
        state.media_loaded = true;
        state.bcd_msf_mode = true;
        let cdrom = make_test_cdimage();

        // READ CD MSF with BCD-encoded addresses:
        // Start: 0:02:42 in BCD = 0x00, 0x02, 0x42. End: 0:02:43 in BCD = 0x00, 0x02, 0x43.
        state.packet = [0xB9, 0, 0, 0x00, 0x02, 0x42, 0x00, 0x02, 0x43, 0x10, 0, 0];
        let (has_data, is_error) = state.cmd_read_cd_msf(Some(&cdrom));
        assert!(has_data);
        assert!(!is_error);
        assert_eq!(state.data_size, 2048);
        // Sector 42 marker.
        assert_eq!(state.data_buffer[0], 0);
        assert_eq!(state.data_buffer[1], 42);
    }

    #[test]
    fn bcd_mode_reset_on_media_eject() {
        let mut state = AtapiState::new();
        state.bcd_msf_mode = true;
        state.media_ejected();
        assert!(!state.bcd_msf_mode);
    }

    #[test]
    fn bcd_mode_reset_on_device_reset() {
        let mut state = AtapiState::new();
        state.bcd_msf_mode = true;
        state.reset();
        assert!(!state.bcd_msf_mode);
    }

    #[test]
    fn mode_sense_other_page_does_not_set_bcd() {
        let mut state = AtapiState::new();
        // MODE SENSE(10): page 0x2A, should NOT set bcd_msf_mode.
        state.packet = [0x5A, 0, 0x2A, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];
        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);
        assert!(!state.bcd_msf_mode);
    }

    #[test]
    fn mode_sense_page_01_correct_length() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x01, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Page 0x01 starts at offset 8 (after the 8-byte mode parameter header).
        assert_eq!(state.data_buffer[8], 0x01);
        assert_eq!(state.data_buffer[9], 0x06);
        // Total: 8 header + 2 page header + 6 page data = 16.
        assert_eq!(state.data_size, 16);
    }

    #[test]
    fn mode_sense_page_2a_correct_length() {
        let mut state = AtapiState::new();
        state.packet = [0x5A, 0, 0x2A, 0, 0, 0, 0, 0x01, 0x00, 0, 0, 0];

        let (has_data, is_error) = state.cmd_mode_sense_10(None);
        assert!(has_data);
        assert!(!is_error);

        // Page 0x2A starts at offset 8 (after the 8-byte mode parameter header).
        assert_eq!(state.data_buffer[8], 0x2A);
        assert_eq!(state.data_buffer[9], 0x12);
        // Total: 8 header + 2 page header + 18 page data = 28.
        assert_eq!(state.data_size, 28);
    }

    #[test]
    fn identify_packet_device_words_51_53_80() {
        let mut buffer = [0u8; 512];
        build_identify_packet_device(&mut buffer);

        let word = |n: usize| u16::from(buffer[n * 2]) | (u16::from(buffer[n * 2 + 1]) << 8);
        assert_eq!(word(51), 0x0278);
        assert_eq!(word(53), 0x0003);
        assert_eq!(word(80), 0x003E);
    }

    /// Verifies that the size of a transfer follows the sectors that the image holds.
    #[test]
    fn reads_of_missing_sectors_allocate_little_memory() {
        let cue = "FILE \"disc.bin\" BINARY\nTRACK 01 MODE1/2048\nINDEX 01 00:00:00\n\
            TRACK 02 MODE1/2048\nINDEX 01 99:00:00\n";
        let cdrom = CdImage::from_cue(cue, vec![0x11; 3 * 2048]).unwrap();
        assert_eq!(cdrom.total_sectors(), 445_500);
        let mut state = AtapiState::new();
        state.media_loaded = true;
        for packet in [
            [0x28, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0],
            [0xBE, 0, 0, 0, 0, 0, 0x06, 0, 0, 0x10, 0, 0],
        ] {
            state.packet = packet;
            let (allocated, (has_data, is_error)) = count_allocated_bytes(|| {
                if packet[0] == 0x28 {
                    state.cmd_read_10(Some(&cdrom))
                } else {
                    state.cmd_read_cd(Some(&cdrom))
                }
            });
            assert!(!has_data && is_error);
            assert_eq!(state.asc, ASC_LOGICAL_BLOCK_OUT_OF_RANGE);
            assert!(allocated < 1 << 16, "{allocated} bytes");
        }
    }
}
