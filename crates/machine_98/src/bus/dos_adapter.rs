//! Adapter structs bridging shared OS traits to emulator internals.
//!
//! These adapters wrap the concrete emulator types (`Pc9801Memory`, the GDC
//! and the disk controllers) to implement the shared HLE DOS bridge traits.

use common::{
    AudioChannelInfo, CdAudioState, CdAudioStatus, CdromIo, CdromTrackInfo, CdromTrackType,
    CursorAccess, DiskIo, HardwareCursorState, MemoryAccess,
};
use device::{
    cd_audio::CdAudioState as DeviceCdAudioState, cdrom::TrackType, ide::IdeController,
    sasi::SasiController, upd765a_fdc::FloppyController, upd7220_gdc::GdcState,
};

use crate::memory::Pc9801Memory;

pub(super) struct DosMemoryAccess<'a> {
    memory: &'a mut Pc9801Memory,
    access_page: usize,
    b_bank_ems: bool,
    vram_ems_bank: u8,
    hle_cr0: u32,
    hle_cr3: u32,
}

impl<'a> DosMemoryAccess<'a> {
    pub(super) fn new(
        memory: &'a mut Pc9801Memory,
        access_page: usize,
        b_bank_ems: bool,
        vram_ems_bank: u8,
    ) -> Self {
        Self {
            memory,
            access_page,
            b_bank_ems,
            vram_ems_bank,
            hle_cr0: 0,
            hle_cr3: 0,
        }
    }

    pub(super) fn with_paging(
        memory: &'a mut Pc9801Memory,
        access_page: usize,
        b_bank_ems: bool,
        vram_ems_bank: u8,
        hle_cr0: u32,
        hle_cr3: u32,
    ) -> Self {
        Self {
            memory,
            access_page,
            b_bank_ems,
            vram_ems_bank,
            hle_cr0,
            hle_cr3,
        }
    }

    fn translate_read(&self, address: u32) -> u32 {
        super::bios::hle_page_translate_read_only(self.hle_cr0, self.hle_cr3, address, self.memory)
    }

    fn translate_write(&mut self, address: u32) -> u32 {
        super::bios::hle_page_translate_write(self.hle_cr0, self.hle_cr3, address, self.memory)
    }
}

impl MemoryAccess for DosMemoryAccess<'_> {
    fn read_byte(&self, address: u32) -> u8 {
        let physical = self.translate_read(address);
        self.memory.read_byte_with_access_page(
            physical,
            self.access_page,
            self.b_bank_ems,
            self.vram_ems_bank,
        )
    }

    fn write_byte(&mut self, address: u32, value: u8) {
        let physical = self.translate_write(address);
        self.memory.write_byte_with_access_page(
            physical,
            self.access_page,
            self.b_bank_ems,
            self.vram_ems_bank,
            value,
        );
    }

    fn read_word(&self, address: u32) -> u16 {
        let lo = self.read_byte(address) as u16;
        let hi = self.read_byte(address + 1) as u16;
        lo | (hi << 8)
    }

    fn write_word(&mut self, address: u32, value: u16) {
        self.write_byte(address, value as u8);
        self.write_byte(address + 1, (value >> 8) as u8);
    }

    fn read_block(&self, address: u32, buf: &mut [u8]) {
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = self.read_byte(address + i as u32);
        }
    }

    fn write_block(&mut self, address: u32, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            self.write_byte(address + i as u32, byte);
        }
    }

    fn extended_memory_size(&self) -> u32 {
        self.memory.extended_memory_size()
    }

    fn enable_ems_page_frame(&mut self) {
        self.memory.enable_ems_page_frame();
    }

    fn map_ems_page_frame_slot(&mut self, physical_page: u8, backing_linear_addr: Option<u32>) {
        self.memory
            .map_ems_page_frame_slot(physical_page, backing_linear_addr);
    }

    fn enable_umb_region(&mut self, backing_linear_addr: Option<u32>) {
        self.memory.enable_umb_region(backing_linear_addr);
    }
}

pub(super) struct DosCursorAccess<'a>(pub &'a mut GdcState);

impl CursorAccess for DosCursorAccess<'_> {
    fn read(&self) -> HardwareCursorState {
        let ead = self.0.ead;
        HardwareCursorState {
            visible: self.0.cursor_display,
            row: (ead / 80) as u8,
            col: (ead % 80) as u8,
        }
    }

    fn write(&mut self, state: HardwareCursorState) {
        self.0.cursor_display = state.visible;
        self.0.ead = u32::from(state.row) * 80 + u32::from(state.col);
    }
}

pub(super) struct DosDiskIo<'a> {
    pub floppy: &'a mut FloppyController,
    pub sasi: &'a mut SasiController,
    pub ide: &'a mut IdeController,
    /// Whether the machine has a CD-ROM drive on its IDE channel.
    pub cdrom_drive: bool,
    /// CPU cycle of the access.
    pub current_cycle: u64,
}

/// Floppy geometry parameters derived from the device address.
struct FloppyParams {
    sectors_per_track: u8,
    heads: u8,
    size_code: u8,
    sector_size: u16,
}

fn floppy_params(drive_da: u8) -> Option<FloppyParams> {
    match drive_da & 0xF0 {
        0x90 => Some(FloppyParams {
            sectors_per_track: 8,
            heads: 2,
            size_code: 3,
            sector_size: 1024,
        }),
        0x70 => Some(FloppyParams {
            sectors_per_track: 8,
            heads: 2,
            size_code: 2,
            sector_size: 512,
        }),
        _ => None,
    }
}

/// Which HDD controller owns a given unit.
enum HddSource {
    Sasi,
    Ide,
}

impl DosDiskIo<'_> {
    /// Determines which HDD controller has the given unit.
    /// Tries SASI first (PC-9801), then IDE (PC-9821).
    fn hdd_source(&self, unit: usize) -> Option<HddSource> {
        if self.sasi.sector_size_for_drive(unit).is_some() {
            Some(HddSource::Sasi)
        } else if self.ide.sector_size_for_drive(unit).is_some() {
            Some(HddSource::Ide)
        } else {
            None
        }
    }

    fn hdd_read_sector(&mut self, unit: usize, lba: u32) -> Option<Vec<u8>> {
        match self.hdd_source(unit)? {
            HddSource::Sasi => self.sasi.read_sector_raw(unit, lba),
            HddSource::Ide => self.ide.read_sector_raw(unit, lba),
        }
    }

    fn hdd_write_sector(&mut self, unit: usize, lba: u32, data: &[u8]) -> bool {
        match self.hdd_source(unit) {
            Some(HddSource::Sasi) => self.sasi.write_sector_raw(unit, lba, data),
            Some(HddSource::Ide) => self.ide.write_sector_raw(unit, lba, data),
            None => false,
        }
    }

    fn hdd_sector_size(&self, unit: usize) -> Option<u16> {
        match self.hdd_source(unit)? {
            HddSource::Sasi => self.sasi.sector_size_for_drive(unit),
            HddSource::Ide => self.ide.sector_size_for_drive(unit),
        }
    }

    fn hdd_total_sectors(&self, unit: usize) -> Option<u32> {
        match self.hdd_source(unit)? {
            HddSource::Sasi => self.sasi.total_sectors_for_drive(unit),
            HddSource::Ide => self.ide.total_sectors_for_drive(unit),
        }
    }

    fn hdd_geometry(&self, unit: usize) -> Option<(u16, u8, u8)> {
        let geom = match self.hdd_source(unit)? {
            HddSource::Sasi => self.sasi.drive_geometry(unit)?,
            HddSource::Ide => self.ide.bios_geometry(unit)?,
        };
        Some((geom.cylinders, geom.heads, geom.sectors_per_track))
    }
}

impl DiskIo for DosDiskIo<'_> {
    fn read_sectors(&mut self, drive_da: u8, lba: u32, count: u32) -> Result<Vec<u8>, u8> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            let sector_size = self.hdd_sector_size(unit).ok_or(0x02u8)? as usize;
            let mut result = Vec::with_capacity(sector_size * count as usize);
            for i in 0..count {
                let data = self.hdd_read_sector(unit, lba + i).ok_or(0x10u8)?;
                result.extend_from_slice(&data);
            }
            Ok(result)
        } else if let Some(params) = floppy_params(drive_da) {
            let mut result = Vec::with_capacity(params.sector_size as usize * count as usize);
            for i in 0..count {
                let data = self
                    .floppy
                    .read_sector_by_lba(
                        unit,
                        lba + i,
                        params.sectors_per_track,
                        params.heads,
                        params.size_code,
                    )
                    .ok_or(0x10u8)?;
                result.extend_from_slice(&data);
            }
            Ok(result)
        } else {
            Err(0x02)
        }
    }

    fn write_sectors(&mut self, drive_da: u8, lba: u32, data: &[u8]) -> Result<(), u8> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            let sector_size = self.hdd_sector_size(unit).ok_or(0x02u8)? as usize;
            let sector_count = data.len() / sector_size;
            for i in 0..sector_count {
                let offset = i * sector_size;
                if !self.hdd_write_sector(unit, lba + i as u32, &data[offset..offset + sector_size])
                {
                    return Err(0x10);
                }
            }
            Ok(())
        } else if let Some(params) = floppy_params(drive_da) {
            let sector_size = params.sector_size as usize;
            let sector_count = data.len() / sector_size;
            for i in 0..sector_count {
                let offset = i * sector_size;
                if !self.floppy.write_sector_by_lba(
                    unit,
                    lba + i as u32,
                    params.sectors_per_track,
                    params.heads,
                    params.size_code,
                    &data[offset..offset + sector_size],
                ) {
                    return Err(0x10);
                }
            }
            Ok(())
        } else {
            Err(0x02)
        }
    }

    fn sector_size(&self, drive_da: u8) -> Option<u16> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_sector_size(unit)
        } else {
            floppy_params(drive_da).map(|p| p.sector_size)
        }
    }

    fn total_sectors(&self, drive_da: u8) -> Option<u32> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_total_sectors(unit)
        } else if let Some(params) = floppy_params(drive_da) {
            let track_slots = self.floppy.track_slot_count(unit)?;
            Some(track_slots as u32 * params.sectors_per_track as u32 / params.heads as u32)
        } else {
            None
        }
    }

    fn drive_geometry(&self, drive_da: u8) -> Option<(u16, u8, u8)> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_geometry(unit)
        } else if let Some(params) = floppy_params(drive_da) {
            let track_slots = self.floppy.track_slot_count(unit)?;
            let cylinders = track_slots as u16 / params.heads as u16;
            Some((cylinders, params.heads, params.sectors_per_track))
        } else {
            None
        }
    }
}

impl CdromIo for DosDiskIo<'_> {
    fn cdrom_present(&self) -> bool {
        self.cdrom_drive
    }

    fn cdrom_media_loaded(&self) -> bool {
        self.ide.cdrom_image().is_some()
    }

    fn read_sector_cooked(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
        self.ide.read_cdrom_sector(lba, buf)
    }

    fn read_sector_raw(&self, lba: u32, buf: &mut [u8]) -> Option<usize> {
        self.ide.read_cdrom_sector_raw(lba, buf)
    }

    fn track_count(&self) -> u8 {
        self.ide
            .cdrom_image()
            .map_or(0, |cdrom| cdrom.track_count())
    }

    fn track_info(&self, track_number: u8) -> Option<CdromTrackInfo> {
        let cdrom = self.ide.cdrom_image()?;
        let track = cdrom.track(track_number)?;
        let (track_type, control) = match track.track_type {
            TrackType::Data => (CdromTrackType::Data, 0x14),
            TrackType::Audio => (CdromTrackType::Audio, 0x10),
        };
        Some(CdromTrackInfo {
            start_lba: track.start_lba,
            pregap_lba: track.pregap_lba,
            track_type,
            control,
        })
    }

    fn leadout_lba(&self) -> u32 {
        self.ide
            .cdrom_image()
            .map_or(0, |cdrom| cdrom.total_sectors())
    }

    fn total_sectors(&self) -> u32 {
        self.ide
            .cdrom_image()
            .map_or(0, |cdrom| cdrom.total_sectors())
    }

    fn audio_play(&mut self, start_lba: u32, sector_count: u32) {
        self.ide
            .play_cd_audio(start_lba, sector_count, self.current_cycle);
    }

    fn audio_stop(&mut self) {
        self.ide.pause_cd_audio(self.current_cycle);
    }

    fn audio_resume(&mut self) {
        self.ide.resume_cd_audio(self.current_cycle);
    }

    fn audio_state(&self) -> CdAudioStatus {
        let player = self.ide.cd_audio_player();
        let (current_lba, start_lba, end_lba) = player.current_position(self.current_cycle);
        let state = match player.state(self.current_cycle) {
            DeviceCdAudioState::Stopped => CdAudioState::Stopped,
            DeviceCdAudioState::Playing => CdAudioState::Playing,
            DeviceCdAudioState::Paused => CdAudioState::Paused,
        };
        CdAudioStatus {
            state,
            current_lba,
            start_lba,
            end_lba,
        }
    }

    fn audio_channel_info(&self) -> AudioChannelInfo {
        let channels = self.ide.cd_audio_player().channels();
        AudioChannelInfo {
            input_channel: channels.input_channel,
            volume: channels.volume,
        }
    }

    fn set_audio_channel_info(&mut self, info: &AudioChannelInfo) {
        use device::cd_audio::AudioChannelControl;
        let control = AudioChannelControl {
            input_channel: info.input_channel,
            volume: info.volume,
        };
        self.ide.set_cd_audio_channels(control, self.current_cycle);
    }
}

#[cfg(test)]
mod tests {
    use device::disk::{HddSizeType, blank_hdd_image};
    use step_synthesis::{Clock, Rate};

    use super::*;

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(66_000_000));

    #[test]
    fn ide_drive_geometry_is_the_bios_geometry() {
        let mut floppy = FloppyController::new();
        let mut sasi = SasiController::new();
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, blank_hdd_image(HddSizeType::IdeMb500), None);
        let disk_io = DosDiskIo {
            floppy: &mut floppy,
            sasi: &mut sasi,
            ide: &mut ide,
            cdrom_drive: true,
            current_cycle: 0,
        };

        assert_eq!(disk_io.drive_geometry(0x80), Some((7522, 8, 17)));
    }

    #[test]
    fn dos_sector_reads_record_the_access_of_their_drive_type() {
        let mut floppy = FloppyController::new();
        let mut sasi = SasiController::new();
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, blank_hdd_image(HddSizeType::IdeMb40), None);
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE1/2048\n    INDEX 01 00:00:00\n";
        ide.insert_cdrom(
            device::cdrom::CdImage::from_cue(cue, vec![0; 2048 * 20]).unwrap(),
            0,
        );
        let mut disk_io = DosDiskIo {
            floppy: &mut floppy,
            sasi: &mut sasi,
            ide: &mut ide,
            cdrom_drive: true,
            current_cycle: 0,
        };

        assert!(disk_io.read_sectors(0x80, 0, 1).is_ok());
        let mut buffer = [0u8; 2352];
        assert_eq!(disk_io.read_sector_cooked(16, &mut buffer), Some(2048));
        assert!(disk_io.ide.take_hard_disk_access());
        assert!(disk_io.ide.take_cdrom_access());

        assert!(disk_io.track_info(1).is_some());
        assert_eq!(CdromIo::total_sectors(&disk_io), 20);
        assert!(!disk_io.ide.take_cdrom_access());
        assert!(!sasi.take_drive_access());
        assert!(!floppy.take_drive_access());
    }
}
