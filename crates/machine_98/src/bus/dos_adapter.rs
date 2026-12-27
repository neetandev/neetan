//! Adapter structs bridging shared OS traits to emulator internals.
//!
//! These adapters wrap the concrete emulator types (`Pc9801Memory`, the GDC
//! and the disk controllers) to implement the shared HLE DOS bridge traits.

use common::{
    AudioChannelInfo, CdAudioState, CdAudioStatus, CdromIo, CdromTrackInfo, CdromTrackType,
    CursorAccess, DiskIo, HardwareCursorState, MachineModel, MemoryAccess,
};
use device::{
    cd_audio::CdAudioState as DeviceCdAudioState,
    cdrom::TrackType,
    floppy_drive::{MediaDensity, disk_access::recorded_density},
    ide::IdeController,
    sasi::SasiController,
    upd765a_fdc::FloppyController,
    upd7220_gdc::GdcState,
};

use super::pc98_drives::{FLOPPY_2DD_CLASS, FLOPPY_2HD_CLASS, UNIT_MASK, device_class};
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
    /// Model of the machine, which names the disks its floppy drives take.
    pub machine_model: MachineModel,
    /// CPU cycle of the access.
    pub current_cycle: u64,
}

/// Status of a drive without a disk or with a disk that it cannot read.
const STATUS_NOT_READY: u8 = 0x02;

/// Status of a write to a write protected disk.
const STATUS_WRITE_PROTECTED: u8 = 0x03;

/// Status of a sector that is missing on the disk.
const STATUS_SECTOR_ERROR: u8 = 0x10;

/// Number of sides of a floppy disk.
const FLOPPY_HEADS: u8 = 2;

/// Size code of a sector of 512 bytes.
const SIZE_CODE_512: u8 = 2;

/// Size code of a sector of 1024 bytes.
const SIZE_CODE_1024: u8 = 3;

/// Physical layout of the floppy disk in a drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FloppyLayout {
    /// Size code of the sectors.
    size_code: u8,
    /// Sectors per track.
    sectors_per_track: u8,
    /// Number of cylinders.
    cylinders: u16,
}

impl FloppyLayout {
    /// Returns the number of bytes per sector.
    fn sector_size(&self) -> u16 {
        128 << self.size_code
    }

    /// Returns the number of sectors of the disk.
    fn total_sectors(&self) -> u32 {
        u32::from(self.cylinders) * u32::from(FLOPPY_HEADS) * u32::from(self.sectors_per_track)
    }
}

/// Which HDD controller owns a given unit.
enum HddSource {
    Sasi,
    Ide,
}

impl DosDiskIo<'_> {
    /// Returns whether the floppy drives of a device class take disks of a
    /// density. The drives of a dual mode model take every disk in both
    /// classes.
    fn floppy_class_takes(&self, class: u8, density: MediaDensity) -> bool {
        match class {
            FLOPPY_2HD_CLASS => {
                self.machine_model.has_dual_mode_floppy_drives() || density == MediaDensity::High
            }
            FLOPPY_2DD_CLASS => {
                self.machine_model.has_dual_mode_floppy_drives() || density == MediaDensity::Double
            }
            _ => false,
        }
    }

    /// Returns the layout of the disk in a floppy drive. The sector numbers of
    /// the first track name it. Returns `None` for an empty drive and for a
    /// disk that the drive cannot read.
    fn floppy_layout(&self, drive_da: u8) -> Option<FloppyLayout> {
        let unit = usize::from(drive_da & UNIT_MASK);
        let image = self.floppy.drive(unit)?;
        let density = recorded_density(image);
        if !self.floppy_class_takes(device_class(drive_da), density) {
            return None;
        }

        let has_sector = |record: u8, size_code: u8| {
            self.floppy
                .find_readable_sector_slot(unit, 0, 0, 0, record, size_code)
                .is_some()
        };
        let (size_code, sectors_per_track) = match density {
            MediaDensity::High if has_sector(1, SIZE_CODE_1024) => (SIZE_CODE_1024, 8),
            MediaDensity::High if has_sector(18, SIZE_CODE_512) => {
                if !self.machine_model.has_1440k_floppy_drives() {
                    return None;
                }
                (SIZE_CODE_512, 18)
            }
            MediaDensity::High if has_sector(15, SIZE_CODE_512) => (SIZE_CODE_512, 15),
            MediaDensity::Double if has_sector(9, SIZE_CODE_512) => (SIZE_CODE_512, 9),
            MediaDensity::Double if has_sector(8, SIZE_CODE_512) => (SIZE_CODE_512, 8),
            MediaDensity::High | MediaDensity::Double => return None,
        };
        let cylinders = image.track_slot_count().div_ceil(usize::from(FLOPPY_HEADS));
        Some(FloppyLayout {
            size_code,
            sectors_per_track,
            cylinders: u16::try_from(cylinders).ok()?,
        })
    }

    /// Reads `count` floppy sectors from `lba` on.
    fn read_floppy(&self, drive_da: u8, lba: u32, count: u32) -> Result<Vec<u8>, u8> {
        let layout = self.floppy_layout(drive_da).ok_or(STATUS_NOT_READY)?;
        if lba.saturating_add(count) > layout.total_sectors() {
            return Err(STATUS_SECTOR_ERROR);
        }
        let mut data = Vec::with_capacity(usize::from(layout.sector_size()) * count as usize);
        for sector in lba..lba + count {
            let bytes = self
                .floppy
                .read_sector_by_lba(
                    usize::from(drive_da & UNIT_MASK),
                    sector,
                    layout.sectors_per_track,
                    FLOPPY_HEADS,
                    layout.size_code,
                )
                .filter(|bytes| bytes.len() == usize::from(layout.sector_size()))
                .ok_or(STATUS_SECTOR_ERROR)?;
            data.extend_from_slice(&bytes);
        }
        Ok(data)
    }

    /// Writes floppy sectors from `lba` on.
    fn write_floppy(&mut self, drive_da: u8, lba: u32, data: &[u8]) -> Result<(), u8> {
        let layout = self.floppy_layout(drive_da).ok_or(STATUS_NOT_READY)?;
        let unit = usize::from(drive_da & UNIT_MASK);
        if self.floppy.is_write_protected(unit) {
            return Err(STATUS_WRITE_PROTECTED);
        }
        let sectors = data.chunks_exact(usize::from(layout.sector_size()));
        if lba.saturating_add(sectors.len() as u32) > layout.total_sectors() {
            return Err(STATUS_SECTOR_ERROR);
        }
        for (sector, bytes) in (lba..).zip(sectors) {
            if !self.floppy.write_sector_by_lba(
                unit,
                sector,
                layout.sectors_per_track,
                FLOPPY_HEADS,
                layout.size_code,
                bytes,
            ) {
                return Err(STATUS_SECTOR_ERROR);
            }
        }
        Ok(())
    }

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
        } else {
            self.read_floppy(drive_da, lba, count)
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
        } else {
            self.write_floppy(drive_da, lba, data)
        }
    }

    fn sector_size(&self, drive_da: u8) -> Option<u16> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_sector_size(unit)
        } else {
            self.floppy_layout(drive_da)
                .map(|layout| layout.sector_size())
        }
    }

    fn total_sectors(&self, drive_da: u8) -> Option<u32> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_total_sectors(unit)
        } else {
            // A disk without a readable layout has no sectors.
            self.floppy.drive(unit)?;
            let layout = self.floppy_layout(drive_da);
            Some(layout.map_or(0, |layout| layout.total_sectors()))
        }
    }

    fn drive_geometry(&self, drive_da: u8) -> Option<(u16, u8, u8)> {
        let dev_type = drive_da & 0xF0;
        let unit = (drive_da & 0x0F) as usize;

        if dev_type == 0x80 {
            self.hdd_geometry(unit)
        } else {
            self.floppy_layout(drive_da)
                .map(|layout| (layout.cylinders, FLOPPY_HEADS, layout.sectors_per_track))
        }
    }
}

impl CdromIo for DosDiskIo<'_> {
    fn cdrom_present(&self) -> bool {
        self.machine_model.has_ide()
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
    use common::MediaBacking;
    use device::{
        disk::{HddSizeType, blank_hdd_image},
        floppy::{
            D88MediaType, FddType, FloppyContainer, FloppyImage, blank_floppy_image_bytes,
            d88::D88Disk, mounted_from_backing,
        },
    };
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
            machine_model: MachineModel::PC9821AP,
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
            machine_model: MachineModel::PC9821AP,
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

    /// Calls `check` with the disk access of `machine_model` with `image` in
    /// floppy drive 1.
    fn with_floppy(
        machine_model: MachineModel,
        image: FloppyImage,
        check: impl FnOnce(&mut DosDiskIo),
    ) {
        let mut floppy = FloppyController::new();
        floppy.insert_mounted(1, mounted_from_backing(image, MediaBacking::Ram), 0, 0);
        let mut sasi = SasiController::new();
        let mut ide = IdeController::new(CYCLE_CLOCK);
        check(&mut DosDiskIo {
            floppy: &mut floppy,
            sasi: &mut sasi,
            ide: &mut ide,
            machine_model,
            current_cycle: 0,
        });
    }

    /// Returns a blank disk of `fdd_type`.
    fn blank_floppy(fdd_type: FddType) -> FloppyImage {
        let bytes = blank_floppy_image_bytes(fdd_type, FloppyContainer::D88).unwrap();
        FloppyImage::from_d88_bytes(&bytes).unwrap()
    }

    #[test]
    fn floppy_layout_follows_the_disk_and_the_drives_of_the_model() {
        use MachineModel::{PC9801F, PC9801RA, PC9821AP};
        let both = &[0x91u8, 0x71][..];
        for (fdd_type, sector_size, geometry, readable) in [
            (
                FddType::Hd2,
                1024,
                (77, 2, 8),
                [(PC9801F, &[0x91][..]), (PC9801RA, both), (PC9821AP, both)],
            ),
            (
                FddType::Hc2,
                512,
                (80, 2, 15),
                [(PC9801F, &[0x91]), (PC9801RA, both), (PC9821AP, both)],
            ),
            (
                FddType::Hd2Fmt144,
                512,
                (80, 2, 18),
                [(PC9801F, &[]), (PC9801RA, &[]), (PC9821AP, both)],
            ),
            (
                FddType::Dd2Fmt512,
                512,
                (80, 2, 8),
                [(PC9801F, &[0x71]), (PC9801RA, both), (PC9821AP, both)],
            ),
            (
                FddType::Dd2Fmt720,
                512,
                (80, 2, 9),
                [(PC9801F, &[0x71]), (PC9801RA, both), (PC9821AP, both)],
            ),
            (
                FddType::Hd2Fmt256,
                256,
                (77, 2, 26),
                [(PC9801F, &[]), (PC9801RA, &[]), (PC9821AP, &[])],
            ),
        ] {
            for (machine_model, devices) in readable {
                with_floppy(machine_model, blank_floppy(fdd_type), |disk_io| {
                    for device in both {
                        let name = format!("{fdd_type:?} {machine_model:?} {device:02X}h");
                        let expected = devices.contains(device);
                        assert_eq!(
                            disk_io.sector_size(*device),
                            expected.then_some(sector_size),
                            "{name}"
                        );
                        assert_eq!(
                            disk_io.drive_geometry(*device),
                            expected.then_some(geometry),
                            "{name}"
                        );
                        assert_eq!(disk_io.read_sectors(*device, 0, 1).is_ok(), expected);
                    }
                    assert_eq!(disk_io.sector_size(0x90), None, "the empty drive");
                    assert_eq!(DiskIo::total_sectors(disk_io, 0x90), None);
                });
            }
        }
    }

    #[test]
    fn floppy_sectors_end_with_the_disk() {
        with_floppy(
            MachineModel::PC9801RA,
            blank_floppy(FddType::Dd2Fmt720),
            |disk_io| {
                let sector = [0x5A; 512];
                assert_eq!(disk_io.write_sectors(0x91, 1439, &sector), Ok(()));
                assert_eq!(disk_io.read_sectors(0x91, 1439, 1), Ok(sector.to_vec()));
                for lba in [1440, 256 * 2 * 9, u32::MAX] {
                    assert_eq!(disk_io.read_sectors(0x91, lba, 1), Err(STATUS_SECTOR_ERROR));
                    assert_eq!(
                        disk_io.write_sectors(0x91, lba, &sector),
                        Err(STATUS_SECTOR_ERROR)
                    );
                }
                assert_eq!(disk_io.read_sectors(0x91, 0, 1), Ok(vec![0; 512]));
            },
        );
    }

    #[test]
    fn floppy_sectors_come_only_from_the_track_of_their_number() {
        const SECTORS_PER_CYLINDER: u32 = 16;
        let identifiers =
            |cylinder: u8| -> Vec<_> { (1..=8).map(|record| (cylinder, 0, record, 2)).collect() };
        let mut image = blank_floppy(FddType::Dd2Fmt512);
        image.format_track(2, &identifiers(2), 2, 0x22, true);
        image.format_track(4, &identifiers(1), 2, 0x11, true);
        image.format_track(6, &identifiers(3), 2, 0x33, true);
        let before = image.to_bytes();
        with_floppy(MachineModel::PC9801RA, image, |disk_io| {
            for cylinder in [1, 2] {
                let lba = cylinder * SECTORS_PER_CYLINDER;
                assert_eq!(disk_io.read_sectors(0x91, lba, 1), Err(STATUS_SECTOR_ERROR));
                assert_eq!(
                    disk_io.write_sectors(0x91, lba, &[0x5A; 512]),
                    Err(STATUS_SECTOR_ERROR)
                );
            }
            assert_eq!(disk_io.floppy.drive(1).unwrap().to_bytes(), before);
            let lba = 3 * SECTORS_PER_CYLINDER;
            assert_eq!(disk_io.read_sectors(0x91, lba, 1), Ok(vec![0x33; 512]));
        });
    }

    #[test]
    fn unreadable_and_write_protected_floppies_report_their_status() {
        let unformatted = FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2DD,
            vec![None; 160],
        ));
        with_floppy(MachineModel::PC9801RA, unformatted, |disk_io| {
            assert_eq!(disk_io.sector_size(0x91), None);
            assert_eq!(DiskIo::total_sectors(disk_io, 0x91), Some(0));
            assert_eq!(disk_io.read_sectors(0x91, 0, 1), Err(STATUS_NOT_READY));
            assert_eq!(
                disk_io.write_sectors(0x91, 0, &[0; 512]),
                Err(STATUS_NOT_READY)
            );
        });

        let mut bytes = blank_floppy_image_bytes(FddType::Hd2, FloppyContainer::D88).unwrap();
        bytes[0x1A] = 0x10;
        let protected = FloppyImage::from_d88_bytes(&bytes).unwrap();
        with_floppy(MachineModel::PC9801RA, protected, |disk_io| {
            assert_eq!(
                disk_io.write_sectors(0x91, 0, &[0x5A; 1024]),
                Err(STATUS_WRITE_PROTECTED)
            );
            assert_eq!(disk_io.read_sectors(0x91, 0, 1), Ok(vec![0; 1024]));
        });
    }
}
