//! MSCDEX state and CD-ROM device driver request handling.
//!
//! MSCDEX availability is determined at dispatch time by checking
//! `CdromIo::cdrom_present()` - there is no stored `active` flag.
//! On PC-9821 targets, the CD-ROM drive is always present.

use common::warn;

use crate::{CdAudioState, CdromIo, FarPointer, MemoryAccess};

/// Default CD-ROM device name on PC-9821.
const DEFAULT_DEVICE_NAME: &[u8] = b"CD_101  ";

/// MSCDEX drive letter: Q: = drive index 16 (0-based).
const CDROM_DRIVE_INDEX: u8 = 16;

/// Status word: done flag.
const STATUS_DONE: u16 = 0x0100;
/// Status word: busy flag.
const STATUS_BUSY: u16 = 0x0200;
/// Status word: error flag.
const STATUS_ERROR: u16 = 0x8000;
/// Status word of a request with an unknown command or control code.
pub(crate) const STATUS_UNKNOWN_COMMAND: u16 = STATUS_DONE | STATUS_ERROR | 0x03;

fn status_to_result(status: u16) -> Result<(), u16> {
    if status & STATUS_ERROR != 0 {
        let error = status & 0x00FF;
        Err(if error == 0 { 0x0001 } else { error })
    } else {
        Ok(())
    }
}

#[derive(Clone)]
/// Authoritative MSCDEX installation and request state.
pub(crate) struct MscdexState {
    /// Device driver name (8 bytes, space-padded).
    pub device_name: Vec<u8>,
    /// 0-based drive letter index (16 = Q:).
    pub drive_letter: u8,
    /// Device open reference count.
    pub open_count: u16,
    /// Drives of an MSCDEX that a command tail installed. Empty without such
    /// an installation.
    pub installed_drives: Vec<crate::mscdex::MscdexDrive>,
}

state_struct_codec!(MscdexState {
    device_name,
    drive_letter,
    open_count,
    installed_drives,
});

impl MscdexState {
    pub(crate) fn new() -> Self {
        Self {
            device_name: DEFAULT_DEVICE_NAME.to_vec(),
            drive_letter: CDROM_DRIVE_INDEX,
            open_count: 0,
            installed_drives: Vec::new(),
        }
    }
}

/// Converts an LBA to Red Book MSF address bytes.
/// Returns (minute, second, frame). Adds the 150-frame (2-second) lead-in.
fn lba_to_redbook(lba: u32) -> (u8, u8, u8) {
    frames_to_msf(lba + 150)
}

/// Converts a number of frames to (minute, second, frame).
fn frames_to_msf(frames: u32) -> (u8, u8, u8) {
    let frame = (frames % 75) as u8;
    let second = ((frames / 75) % 60) as u8;
    let minute = (frames / 4500) as u8;
    (minute, second, frame)
}

/// Converts Red Book MSF address bytes to LBA.
/// Subtracts the 150-frame (2-second) lead-in.
fn redbook_to_lba(minute: u8, second: u8, frame: u8) -> u32 {
    let raw = u32::from(minute) * 4500 + u32::from(second) * 75 + u32::from(frame);
    raw.saturating_sub(150)
}

/// Reads an address field from the transfer buffer, interpreting either
/// HSG (raw LBA) or Red Book (MSF) based on the addressing mode byte.
fn read_address(memory: &dyn MemoryAccess, address: u32, mode: u8) -> u32 {
    if mode == 0 {
        // HSG: 32-bit LBA.
        memory.read_word(address) as u32 | ((memory.read_word(address + 2) as u32) << 16)
    } else {
        // Red Book: frame, second, minute, unused.
        let frame = memory.read_byte(address);
        let second = memory.read_byte(address + 1);
        let minute = memory.read_byte(address + 2);
        redbook_to_lba(minute, second, frame)
    }
}

/// Writes an address field to the transfer buffer in either HSG or Red Book format.
fn write_address(memory: &mut dyn MemoryAccess, address: u32, lba: u32, mode: u8) {
    if mode == 0 {
        // HSG: 32-bit LBA.
        memory.write_word(address, lba as u16);
        memory.write_word(address + 2, (lba >> 16) as u16);
    } else {
        // Red Book: frame, second, minute, unused.
        let (minute, second, frame) = lba_to_redbook(lba);
        memory.write_byte(address, frame);
        memory.write_byte(address + 1, second);
        memory.write_byte(address + 2, minute);
        memory.write_byte(address + 3, 0);
    }
}

impl crate::DosState {
    /// Returns the header of the built-in CD-ROM device in the device chain,
    /// or `None` for a data area without self boot regions.
    pub(crate) fn builtin_cdrom_device_header(&self) -> Option<FarPointer> {
        self.data_area()
            .self_boot
            .map(|self_boot| FarPointer::new(self.dos_data_segment(), self_boot.cdrom_device))
    }

    /// Returns the paragraph aligned mirror header of the built-in CD-ROM
    /// device, or `None` for a data area without self boot regions.
    pub(crate) fn builtin_cdrom_mirror_header(&self) -> Option<FarPointer> {
        self.data_area().self_boot.map(|self_boot| {
            FarPointer::new(
                self.dos_data_segment() + self_boot.cdrom_stubs.mirror_header_paragraphs(),
                0,
            )
        })
    }

    /// Returns true when the SFT entry at `sft_addr` points at the header of
    /// the built-in CD-ROM device.
    pub(crate) fn sft_is_builtin_cdrom_device(
        &self,
        memory: &dyn MemoryAccess,
        sft_addr: u32,
    ) -> bool {
        self.builtin_cdrom_device_header().is_some_and(|device| {
            memory.read_word(sft_addr + crate::tables::SFT_ENT_DEV_PTR) == device.offset
                && memory.read_word(sft_addr + crate::tables::SFT_ENT_DEV_PTR + 2) == device.segment
        })
    }
}

impl crate::NeetanDos {
    /// Returns true when the built-in CD-ROM device driver exists. The
    /// platform serves the machine CD-ROM drive without an MSCDEX
    /// installation, and the machine has a CD-ROM drive.
    pub(crate) fn has_builtin_cdrom_device(&self, cdrom: &(impl CdromIo + ?Sized)) -> bool {
        self.state.platform.machine.has_implicit_mscdex() && cdrom.cdrom_present()
    }

    /// Handles the request header that the strategy stub of the built-in
    /// CD-ROM device stored.
    pub(crate) fn cdrom_device_request(
        &mut self,
        memory: &mut dyn MemoryAccess,
        cdrom: &mut dyn CdromIo,
    ) {
        let (Some(self_boot), Some(mirror_header)) = (
            self.state.data_area().self_boot,
            self.state.builtin_cdrom_mirror_header(),
        ) else {
            warn!("MSCDEX: CD-ROM device interrupt without the built-in CD-ROM device");
            return;
        };
        let request_pointer = self
            .state
            .dos_data_address(self_boot.cdrom_stubs.request_pointer);
        let request_offset = memory.read_word(request_pointer) as u32;
        let request_segment = memory.read_word(request_pointer + 2) as u32;
        let request_addr = (request_segment << 4) + request_offset;
        self.handle_device_request(memory, cdrom, request_addr, mirror_header);
    }

    /// Handles a device driver request from INT 2Fh AX=1510h.
    ///
    /// The request header is at `es_bx` (ES:BX linear address).
    /// Format: +0 length, +1 subunit, +2 command, +3..4 status (written back).
    /// `device` is the header of the device that serves the request.
    pub(crate) fn handle_device_request(
        &mut self,
        memory: &mut dyn MemoryAccess,
        cdrom: &mut dyn CdromIo,
        request_addr: u32,
        device: FarPointer,
    ) {
        let command = memory.read_byte(request_addr + 2);
        let transfer_offset = memory.read_word(request_addr + 14) as u32;
        let transfer_segment = memory.read_word(request_addr + 16) as u32;
        let transfer_addr = (transfer_segment << 4) + transfer_offset;

        let mut status = match command {
            0 => STATUS_DONE, // INIT: no-op for HLE driver.
            3 => self.ioctl_input(memory, cdrom, transfer_addr, device),
            7 => STATUS_DONE,
            12 => self.ioctl_output(memory, cdrom, transfer_addr),
            13 => {
                self.state.mscdex.open_count = self.state.mscdex.open_count.saturating_add(1);
                STATUS_DONE
            }
            14 => {
                self.state.mscdex.open_count = self.state.mscdex.open_count.saturating_sub(1);
                STATUS_DONE
            }
            128 => self.read_long(memory, cdrom, request_addr, transfer_addr),
            130 => STATUS_DONE,
            131 => STATUS_DONE,
            132 => self.play_audio(memory, cdrom, request_addr),
            133 => self.stop_audio(cdrom),
            136 => {
                cdrom.audio_resume();
                STATUS_DONE
            }
            _ => {
                warn!("MSCDEX: unknown device command {command}");
                STATUS_UNKNOWN_COMMAND
            }
        };

        if cdrom.audio_state().state == CdAudioState::Playing {
            status |= STATUS_BUSY;
        }

        memory.write_word(request_addr + 3, status);
    }

    /// Reads the IOCTL input control block at `transfer_addr` from the
    /// CD-ROM device with the header `device`.
    pub(crate) fn read_cdrom_control_channel(
        &self,
        memory: &mut dyn MemoryAccess,
        cdrom: &dyn CdromIo,
        transfer_addr: u32,
        device: FarPointer,
    ) -> Result<(), u16> {
        status_to_result(self.ioctl_input(memory, cdrom, transfer_addr, device))
    }

    pub(crate) fn write_cdrom_control_channel(
        &self,
        memory: &dyn MemoryAccess,
        cdrom: &mut dyn CdromIo,
        transfer_addr: u32,
    ) -> Result<(), u16> {
        status_to_result(self.ioctl_output(memory, cdrom, transfer_addr))
    }

    /// IOCTL Input (command 3): dispatches by control block code. Code 0
    /// returns `device`, the header of the device that serves the request.
    fn ioctl_input(
        &self,
        memory: &mut dyn MemoryAccess,
        cdrom: &dyn CdromIo,
        transfer_addr: u32,
        device: FarPointer,
    ) -> u16 {
        let code = memory.read_byte(transfer_addr);
        match code {
            0 => {
                // Device header address.
                memory.write_word(transfer_addr + 1, device.offset);
                memory.write_word(transfer_addr + 3, device.segment);
                STATUS_DONE
            }
            1 => {
                // Head location.
                let mode = memory.read_byte(transfer_addr + 1);
                let status = cdrom.audio_state();
                write_address(memory, transfer_addr + 2, status.current_lba, mode);
                STATUS_DONE
            }
            4 => {
                // Audio channel info.
                let info = cdrom.audio_channel_info();
                for i in 0..4 {
                    memory.write_byte(transfer_addr + 1 + (i * 2) as u32, info.input_channel[i]);
                    memory.write_byte(transfer_addr + 2 + (i * 2) as u32, info.volume[i]);
                }
                STATUS_DONE
            }
            6 => {
                // Device status.
                // Bit 0: door open (0=closed)
                // Bit 1: door unlocked (1=unlocked)
                // Bit 2: supports cooked and raw (1=yes)
                // Bit 3: read/write (0=read only)
                // Bit 4: supports audio (1=yes)
                // Bit 5: supports interleaving (0=no)
                // Bit 7: supports prefetch (1=yes)
                // Bit 8: supports audio channel manipulation (1=yes)
                // Bit 9: supports Red Book addressing (1=yes)
                let mut flags: u32 = 0;
                flags |= 0x02; // door unlocked
                flags |= 0x04; // cooked + raw
                flags |= 0x10; // audio playback
                flags |= 0x80; // prefetch
                flags |= 0x100; // audio channel manipulation
                flags |= 0x200; // Red Book
                memory.write_word(transfer_addr + 1, flags as u16);
                memory.write_word(transfer_addr + 3, (flags >> 16) as u16);
                STATUS_DONE
            }
            7 => {
                // Sector size.
                let mode = memory.read_byte(transfer_addr + 1);
                let size: u16 = if mode == 0 { 2048 } else { 2352 };
                memory.write_word(transfer_addr + 2, size);
                STATUS_DONE
            }
            8 => {
                // Volume size (total sectors).
                let total = cdrom.total_sectors();
                memory.write_word(transfer_addr + 1, total as u16);
                memory.write_word(transfer_addr + 3, (total >> 16) as u16);
                STATUS_DONE
            }
            9 => {
                // Media changed: 1 = not changed.
                memory.write_byte(transfer_addr + 1, 1);
                STATUS_DONE
            }
            10 => {
                // Audio disk info: first track, last track, lead-out MSF.
                let count = cdrom.track_count();
                let first = if count > 0 { 1 } else { 0 };
                memory.write_byte(transfer_addr + 1, first);
                memory.write_byte(transfer_addr + 2, count);
                let leadout = cdrom.leadout_lba();
                let (m, s, f) = lba_to_redbook(leadout);
                memory.write_byte(transfer_addr + 3, f);
                memory.write_byte(transfer_addr + 4, s);
                memory.write_byte(transfer_addr + 5, m);
                memory.write_byte(transfer_addr + 6, 0);
                STATUS_DONE
            }
            11 => {
                // Audio track info.
                let track_number = memory.read_byte(transfer_addr + 1);
                if let Some(info) = cdrom.track_info(track_number) {
                    let (m, s, f) = lba_to_redbook(info.start_lba);
                    memory.write_byte(transfer_addr + 2, f);
                    memory.write_byte(transfer_addr + 3, s);
                    memory.write_byte(transfer_addr + 4, m);
                    memory.write_byte(transfer_addr + 5, 0);
                    memory.write_byte(transfer_addr + 6, info.control);
                } else {
                    memory.write_byte(transfer_addr + 2, 0);
                    memory.write_byte(transfer_addr + 3, 0);
                    memory.write_byte(transfer_addr + 4, 0);
                    memory.write_byte(transfer_addr + 5, 0);
                    memory.write_byte(transfer_addr + 6, 0);
                }
                STATUS_DONE
            }
            12 => {
                // Audio Q-channel info.
                let status = cdrom.audio_state();
                let control = memory.read_byte(transfer_addr + 1);
                let _ = control;

                // Track and index for current position.
                let mut track_number = 0u8;
                let mut index = 1u8;
                let mut track_frames = 0u32;
                let count = cdrom.track_count();
                for t in 1..=count {
                    if let Some(info) = cdrom.track_info(t) {
                        let next_start = if t < count {
                            cdrom
                                .track_info(t + 1)
                                .map_or(cdrom.leadout_lba(), |i| i.pregap_lba)
                        } else {
                            cdrom.leadout_lba()
                        };
                        if status.current_lba >= info.pregap_lba && status.current_lba < next_start
                        {
                            track_number = t;
                            // The track time counts down to zero in a pregap.
                            index = u8::from(status.current_lba >= info.start_lba);
                            track_frames = status.current_lba.abs_diff(info.start_lba);
                            break;
                        }
                    }
                }

                memory.write_byte(transfer_addr + 1, control);
                memory.write_byte(transfer_addr + 2, track_number);
                memory.write_byte(transfer_addr + 3, index);

                // Running time within track.
                let (rm, rs, rf) = frames_to_msf(track_frames);
                memory.write_byte(transfer_addr + 4, rm);
                memory.write_byte(transfer_addr + 5, rs);
                memory.write_byte(transfer_addr + 6, rf);
                memory.write_byte(transfer_addr + 7, 0);

                // Running time on disc (Red Book).
                let (am, as_, af) = lba_to_redbook(status.current_lba);
                memory.write_byte(transfer_addr + 8, am);
                memory.write_byte(transfer_addr + 9, as_);
                memory.write_byte(transfer_addr + 10, af);
                memory.write_byte(transfer_addr + 11, 0);

                STATUS_DONE
            }
            15 => {
                // Audio status.
                let status = cdrom.audio_state();
                let paused: u16 = match status.state {
                    CdAudioState::Paused => 0x0001,
                    _ => 0x0000,
                };
                memory.write_word(transfer_addr + 1, paused);
                write_address(memory, transfer_addr + 3, status.start_lba, 0);
                write_address(memory, transfer_addr + 7, status.end_lba, 0);
                STATUS_DONE
            }
            _ => {
                warn!("MSCDEX: unknown IOCTL Input code {code}");
                STATUS_UNKNOWN_COMMAND
            }
        }
    }

    /// IOCTL Output (command 12): dispatches by control block code.
    fn ioctl_output(
        &self,
        memory: &dyn MemoryAccess,
        cdrom: &mut dyn CdromIo,
        transfer_addr: u32,
    ) -> u16 {
        let code = memory.read_byte(transfer_addr);
        match code {
            0 => STATUS_DONE, // Eject: no-op.
            1 => STATUS_DONE, // Lock/unlock: no-op.
            2 => {
                // Reset audio.
                cdrom.audio_stop();
                STATUS_DONE
            }
            3 => {
                // Audio channel control.
                let mut info = crate::AudioChannelInfo {
                    input_channel: [0; 4],
                    volume: [0; 4],
                };
                for i in 0..4 {
                    info.input_channel[i] = memory.read_byte(transfer_addr + 1 + (i * 2) as u32);
                    info.volume[i] = memory.read_byte(transfer_addr + 2 + (i * 2) as u32);
                }
                cdrom.set_audio_channel_info(&info);
                STATUS_DONE
            }
            5 => STATUS_DONE, // Close tray: no-op.
            _ => {
                warn!("MSCDEX: unknown IOCTL Output code {code}");
                STATUS_UNKNOWN_COMMAND
            }
        }
    }

    /// Command 128: Read Long. The request holds the addressing mode at +13, the
    /// transfer far pointer at +14, the sector count at +18, the start sector at +20
    /// and the data read mode (0 cooked, 1 raw) at +24. `transfer_addr` is the linear
    /// address that the far pointer at +14 points to. A data read mode above 1 fails as an
    /// unknown command.
    fn read_long(
        &self,
        memory: &mut dyn MemoryAccess,
        cdrom: &dyn CdromIo,
        request_addr: u32,
        transfer_addr: u32,
    ) -> u16 {
        let addressing_mode = memory.read_byte(request_addr + 13);
        let sector_count = memory.read_word(request_addr + 18) as u32;
        let start_lba = read_address(memory, request_addr + 20, addressing_mode);

        let raw = match memory.read_byte(request_addr + 24) {
            0 => false,
            1 => true,
            _ => return STATUS_UNKNOWN_COMMAND,
        };
        let sector_size: u32 = if raw { 2352 } else { 2048 };

        let mut buf = vec![0u8; sector_size as usize];
        for i in 0..sector_count {
            let lba = start_lba + i;
            let result = if raw {
                cdrom.read_sector_raw(lba, &mut buf)
            } else {
                cdrom.read_sector_cooked(lba, &mut buf)
            };
            match result {
                Some(n) => {
                    let offset = transfer_addr + i * sector_size;
                    memory.write_block(offset, &buf[..n]);
                }
                None => {
                    return STATUS_DONE | STATUS_ERROR | 0x0F;
                }
            }
        }
        STATUS_DONE
    }

    /// Command 132: Play Audio.
    fn play_audio(
        &self,
        memory: &dyn MemoryAccess,
        cdrom: &mut dyn CdromIo,
        request_addr: u32,
    ) -> u16 {
        let mode = memory.read_byte(request_addr + 13);
        let start_lba = read_address(memory, request_addr + 14, mode);
        let sector_count = memory.read_word(request_addr + 18) as u32
            | ((memory.read_word(request_addr + 20) as u32) << 16);
        cdrom.audio_play(start_lba, sector_count);
        STATUS_DONE
    }

    /// Command 133: Stop Audio.
    fn stop_audio(&self, cdrom: &mut dyn CdromIo) -> u16 {
        cdrom.audio_stop();
        STATUS_DONE
    }
}

#[cfg(test)]
mod tests {
    use common::HleDosVersion;

    use super::*;

    #[test]
    fn lba_to_redbook_conversion() {
        // LBA 0 -> 0:02:00 (150 frames = 2 seconds).
        assert_eq!(lba_to_redbook(0), (0, 2, 0));
        // LBA 1 -> 0:02:01.
        assert_eq!(lba_to_redbook(1), (0, 2, 1));
        // LBA 150 -> 0:04:00.
        assert_eq!(lba_to_redbook(150), (0, 4, 0));
        // LBA 4350 -> 1:00:00 (4500 frames).
        assert_eq!(lba_to_redbook(4350), (1, 0, 0));
    }

    #[test]
    fn redbook_to_lba_conversion() {
        assert_eq!(redbook_to_lba(0, 2, 0), 0);
        assert_eq!(redbook_to_lba(0, 2, 1), 1);
        assert_eq!(redbook_to_lba(0, 4, 0), 150);
        assert_eq!(redbook_to_lba(1, 0, 0), 4350);
    }

    #[test]
    fn redbook_lba_roundtrip() {
        for lba in [0, 1, 74, 75, 149, 150, 4349, 4350, 4500, 337499] {
            let (m, s, f) = lba_to_redbook(lba);
            assert_eq!(
                redbook_to_lba(m, s, f),
                lba,
                "roundtrip failed for LBA {lba}"
            );
        }
    }

    #[test]
    fn redbook_to_lba_saturates_at_zero() {
        // MSF 0:00:00 = frame 0, which is before the 150-frame lead-in.
        assert_eq!(redbook_to_lba(0, 0, 0), 0);
    }

    /// A CD-ROM drive that reads a loaded disc image.
    struct DiscCdrom {
        image: device::cdrom::CdImage,
        /// Position of the audio playback.
        audio_lba: u32,
    }

    impl CdromIo for DiscCdrom {
        fn cdrom_present(&self) -> bool {
            true
        }

        fn cdrom_media_loaded(&self) -> bool {
            true
        }

        fn read_sector_cooked(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
            self.image.read_sector(lba, buf)
        }

        fn read_sector_raw(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
            self.image.read_sector_raw(lba, buf)
        }

        fn track_count(&self) -> u8 {
            self.image.track_count()
        }

        fn track_info(&self, track_number: u8) -> Option<crate::CdromTrackInfo> {
            let track = self.image.track(track_number)?;
            Some(crate::CdromTrackInfo {
                start_lba: track.start_lba,
                pregap_lba: track.pregap_lba,
                track_type: crate::CdromTrackType::Audio,
                control: 0x10,
            })
        }

        fn leadout_lba(&self) -> u32 {
            self.image.total_sectors()
        }

        fn total_sectors(&self) -> u32 {
            self.image.total_sectors()
        }

        fn audio_play(&mut self, _start_lba: u32, _sector_count: u32) {}

        fn audio_stop(&mut self) {}

        fn audio_resume(&mut self) {}

        fn audio_state(&self) -> crate::CdAudioStatus {
            crate::CdAudioStatus {
                current_lba: self.audio_lba,
                ..crate::test_support::NoDrives.audio_state()
            }
        }

        fn audio_channel_info(&self) -> crate::AudioChannelInfo {
            crate::test_support::NoDrives.audio_channel_info()
        }

        fn set_audio_channel_info(&mut self, _info: &crate::AudioChannelInfo) {}
    }

    /// Builds a cooked disc whose LBA 4 holds the user data byte 0x44 and LBA 5 the byte 0x55.
    fn marked_cooked_disc() -> DiscCdrom {
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        let mut data = vec![0u8; 10 * 2048];
        data[4 * 2048..5 * 2048].fill(0x44);
        data[5 * 2048..6 * 2048].fill(0x55);
        DiscCdrom {
            image: device::cdrom::CdImage::from_cue(cue, data).unwrap(),
            audio_lba: 0,
        }
    }

    /// Request header address of the READ LONG tests.
    const REQUEST_ADDRESS: u32 = 0x0100;

    /// Transfer buffer segment of the READ LONG tests.
    const TRANSFER_SEGMENT: u16 = 0x0200;

    /// Transfer buffer offset of the READ LONG tests.
    const TRANSFER_OFFSET: u16 = 0x0010;

    /// Linear address of the transfer buffer of the READ LONG tests.
    const TRANSFER_ADDRESS: u32 = 0x2010;

    /// Sends a raw READ LONG of two sectors with the given addressing mode and start sector
    /// bytes and returns the request status and the transfer buffer.
    fn read_long_raw(addressing_mode: u8, start_sector: [u8; 4]) -> (u16, Vec<u8>) {
        send_read_long(addressing_mode, start_sector, 1)
    }

    /// Sends a READ LONG of two sectors with the given addressing mode, start sector bytes
    /// and data read mode and returns the request status and the transfer buffer.
    fn send_read_long(
        addressing_mode: u8,
        start_sector: [u8; 4],
        data_read_mode: u8,
    ) -> (u16, Vec<u8>) {
        let mut cdrom = marked_cooked_disc();
        let mut memory = crate::test_support::MockMemory::with_extended_memory(0x10000, 0);
        let mut dos = crate::NeetanDos::new(crate::DosPlatform::pc98(HleDosVersion::Dos620));

        memory.write_byte(REQUEST_ADDRESS + 2, 128);
        memory.write_byte(REQUEST_ADDRESS + 13, addressing_mode);
        memory.write_word(REQUEST_ADDRESS + 14, TRANSFER_OFFSET);
        memory.write_word(REQUEST_ADDRESS + 16, TRANSFER_SEGMENT);
        memory.write_word(REQUEST_ADDRESS + 18, 2);
        memory.write_block(REQUEST_ADDRESS + 20, &start_sector);
        memory.write_byte(REQUEST_ADDRESS + 24, data_read_mode);
        let mirror_header = dos
            .state
            .builtin_cdrom_mirror_header()
            .expect("the PC-98 has the built-in CD-ROM device");
        dos.handle_device_request(&mut memory, &mut cdrom, REQUEST_ADDRESS, mirror_header);

        let mut transfer = vec![0u8; 2 * 2352 + 1];
        memory.read_block(TRANSFER_ADDRESS, &mut transfer);
        (memory.read_word(REQUEST_ADDRESS + 3), transfer)
    }

    /// Checks that the transfer holds the frames of LBA 4 and 5 and nothing after them.
    fn assert_frames_of_lba_4_and_5(transfer: &[u8]) {
        let cdrom = marked_cooked_disc();
        let sync = [
            0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
        ];
        for (index, (frame, user_byte)) in transfer
            .as_chunks::<2352>()
            .0
            .iter()
            .zip([0x44u8, 0x55])
            .enumerate()
        {
            assert_eq!(frame[..12], sync, "frame {index}");
            assert_eq!(frame[12..16], [0x00, 0x02, 0x04 + index as u8, 0x01]);
            assert!(frame[16..2064].iter().all(|&byte| byte == user_byte));
            let mut expected = [0u8; 2352];
            assert_eq!(
                cdrom.read_sector_raw(4 + index as u32, &mut expected),
                Some(2352)
            );
            assert_eq!(frame, &expected, "frame {index}");
        }
        assert_eq!(transfer[2 * 2352], 0);
    }

    /// Verifies that a raw READ LONG of a cooked disc writes a 2352-byte frame per sector to
    /// the far pointer of the request.
    #[test]
    fn read_long_raw_of_a_cooked_disc() {
        let (status, transfer) = read_long_raw(0, [4, 0, 0, 0]);
        assert_eq!(status, STATUS_DONE);
        assert_frames_of_lba_4_and_5(&transfer);
    }

    /// Verifies that a raw READ LONG takes a Red Book start address.
    #[test]
    fn read_long_raw_with_red_book_address() {
        let (status, transfer) = read_long_raw(1, [4, 2, 0, 0]);
        assert_eq!(status, STATUS_DONE);
        assert_frames_of_lba_4_and_5(&transfer);
    }

    /// Verifies that a READ LONG with an unknown data read mode fails as an unknown command
    /// and transfers nothing.
    #[test]
    fn read_long_rejects_unknown_data_read_mode() {
        let (status, transfer) = send_read_long(0, [4, 0, 0, 0], 2);
        assert_eq!(status, STATUS_UNKNOWN_COMMAND);
        assert!(transfer.iter().all(|&byte| byte == 0));
    }

    /// Placement of an FM Towns kernel in the tests.
    const TOWNS_PLACEMENT: crate::DosPlacement = crate::DosPlacement {
        dos_data_segment: 0x1076,
        first_mcb_segment: 0x1800,
        memory_top_segment: 0xC000,
    };

    /// Size of the mock memory of the FM Towns tests.
    const TOWNS_MEMORY_SIZE: usize = 0x2_0000;

    /// Offset of the CD-ROM device header of the PC-98 self boot.
    const PC98_CDROM_DEVICE_OFFSET: u16 = 0x007E;

    /// IOCTL input command code of a device request.
    const COMMAND_IOCTL_INPUT: u8 = 3;

    /// Returns a NeetanDos instance of the FM Towns kernel.
    fn towns_dos() -> crate::NeetanDos {
        crate::NeetanDos::new(crate::DosPlatform::fm_towns(TOWNS_PLACEMENT))
    }

    /// Verifies that IOCTL input code 0 returns the header of the device
    /// that serves the request.
    #[test]
    fn ioctl_device_header_address_returns_the_driver_header() {
        let mut cdrom = marked_cooked_disc();
        let mut memory = crate::test_support::MockMemory::with_extended_memory(0x10000, 0);
        let mut dos = towns_dos();
        let driver_header = FarPointer::new(0x0F00, 0x0048);
        memory.write_byte(REQUEST_ADDRESS + 2, COMMAND_IOCTL_INPUT);
        memory.write_word(REQUEST_ADDRESS + 14, TRANSFER_OFFSET);
        memory.write_word(REQUEST_ADDRESS + 16, TRANSFER_SEGMENT);
        memory.write_block(TRANSFER_ADDRESS, &[0x00, 0xAA, 0xAA, 0xAA, 0xAA]);
        dos.handle_device_request(&mut memory, &mut cdrom, REQUEST_ADDRESS, driver_header);
        assert_eq!(memory.read_word(REQUEST_ADDRESS + 3), STATUS_DONE);
        assert_eq!(memory.read_word(TRANSFER_ADDRESS + 1), 0x0048);
        assert_eq!(memory.read_word(TRANSFER_ADDRESS + 3), 0x0F00);
    }

    /// Verifies that IOCTL input code 12 reports the distance from the track start as the track
    /// time, and the next track with index 0 in a pregap.
    #[test]
    fn ioctl_q_channel_follows_the_track_layout() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:20
";
        let mut cdrom = DiscCdrom {
            image: device::cdrom::CdImage::from_cue(sheet, vec![0; 40 * 2352]).unwrap(),
            audio_lba: 0,
        };
        // Track, index, the track time and the disc time.
        for (audio_lba, expected) in [
            (0, [1, 1, 0, 0, 0, 0, 0, 2, 0]),
            (19, [1, 1, 0, 0, 19, 0, 0, 2, 19]),
            (20, [2, 0, 0, 2, 0, 0, 0, 2, 20]),
            (169, [2, 0, 0, 0, 1, 0, 0, 4, 19]),
            (170, [2, 1, 0, 0, 0, 0, 0, 4, 20]),
            (171, [2, 1, 0, 0, 1, 0, 0, 4, 21]),
        ] {
            cdrom.audio_lba = audio_lba;
            let mut memory = crate::test_support::MockMemory::with_extended_memory(0x10000, 0);
            let mut dos = towns_dos();
            memory.write_byte(REQUEST_ADDRESS + 2, COMMAND_IOCTL_INPUT);
            memory.write_word(REQUEST_ADDRESS + 14, TRANSFER_OFFSET);
            memory.write_word(REQUEST_ADDRESS + 16, TRANSFER_SEGMENT);
            memory.write_byte(TRANSFER_ADDRESS, 12);
            let driver_header = FarPointer::new(0x0F00, 0x0048);
            dos.handle_device_request(&mut memory, &mut cdrom, REQUEST_ADDRESS, driver_header);
            assert_eq!(memory.read_word(REQUEST_ADDRESS + 3), STATUS_DONE);
            let mut position = [0; 9];
            memory.read_block(TRANSFER_ADDRESS + 2, &mut position);
            assert_eq!(position, expected, "LBA {audio_lba}");
        }
    }

    /// Verifies that the trap of the built-in CD-ROM device on a data area
    /// without self boot regions handles no request.
    #[test]
    fn cdrom_device_interrupt_without_the_builtin_device_handles_no_request() {
        let mut cdrom = marked_cooked_disc();
        let mut memory =
            crate::test_support::MockMemory::with_extended_memory(TOWNS_MEMORY_SIZE, 0);
        let mut dos = towns_dos();
        let pc98_request_pointer = crate::DataArea::Pc98Dos620
            .layout()
            .self_boot
            .expect("the PC-98 6.20 data area has self boot regions")
            .cdrom_stubs
            .request_pointer;
        crate::tables::write_far_ptr(
            &mut memory,
            TOWNS_PLACEMENT.dos_data_address(pc98_request_pointer),
            0x0000,
            REQUEST_ADDRESS as u16,
        );
        memory.write_byte(REQUEST_ADDRESS + 2, COMMAND_IOCTL_INPUT);
        memory.write_word(REQUEST_ADDRESS + 14, TRANSFER_OFFSET);
        memory.write_word(REQUEST_ADDRESS + 16, TRANSFER_SEGMENT);
        dos.cdrom_device_request(&mut memory, &mut cdrom);
        assert_eq!(memory.read_word(REQUEST_ADDRESS + 3), 0x0000);
    }

    /// Verifies that only a data area with self boot regions treats an SFT
    /// entry at the built-in CD-ROM device header as the CD-ROM device.
    #[test]
    fn builtin_cdrom_handle_check_needs_the_self_boot_regions() {
        let sft_address = 0x0100;
        for (dos, expected) in [
            (towns_dos(), false),
            (
                crate::NeetanDos::new(crate::DosPlatform::pc98(HleDosVersion::Dos620)),
                true,
            ),
        ] {
            let mut memory =
                crate::test_support::MockMemory::with_extended_memory(TOWNS_MEMORY_SIZE, 0);
            crate::tables::write_far_ptr(
                &mut memory,
                sft_address + crate::tables::SFT_ENT_DEV_PTR,
                dos.state.dos_data_segment(),
                PC98_CDROM_DEVICE_OFFSET,
            );
            assert_eq!(
                dos.state.sft_is_builtin_cdrom_device(&memory, sft_address),
                expected
            );
        }
    }
}
