//! PC-98 IDE (ATA) controller with ATAPI CD-ROM support.
//!
//! Consolidates the IDE BIOS helpers and the LLE (Low-Level Emulation) into a
//! single controller module. The expansion ROM stub at 0xD8000 holds the IDE
//! IRQ handler and marks the IDE BIOS as present. The LLE handles direct
//! hardware register access at ports 0x0640-0x064E and 0x074C-0x074E.
//!
//! The controller supports two channels via bank switching (port 0x0432):
//! - Channel 0: Up to 2 ATA hard drives (master/slave)
//! - Channel 1: ATAPI CD-ROM drive

mod at;
mod at_atapi;
pub(crate) mod atapi;
mod hle;
mod lle;

use std::path::PathBuf;

pub use at::{AtIdeController, AtIdeControllerState};
pub use at_atapi::{AtAtapiController, AtAtapiControllerState};
use common::DriveAccessFlag;
pub use lle::{IdeAction, IdePhase};
use step_synthesis::{Clock, StereoMixer};

pub use crate::disk_hle::{buffer_address, drive_index, sector_position, transfer_size};
use crate::{
    cd_audio::{AudioChannelControl, CdAudioPlayer},
    cdrom::CdImage,
    disk::{HddGeometry, HddImage, MountedHdd, pc98_ide, pc98_sasi},
    scsi::cdrom::{ScsiCdrom, ScsiCdromState},
};

/// Size of the expansion ROM window mapped at 0xD8000.
pub const ROM_SIZE: usize = 8192;

/// ROM offset of the parameter table of IDE HD #0 (DISK_PRM0).
pub const PARAMETER_TABLE_OFFSET: usize = 0x0100;

/// Size of one drive parameter table in the ROM.
pub const PARAMETER_TABLE_SIZE: usize = 8;

/// Number of drive parameter tables in the ROM.
const PARAMETER_TABLE_COUNT: usize = 2;

/// 8192-byte expansion ROM image.
static ROM_IMAGE: &[u8; ROM_SIZE] = include_bytes!("../../../utils/ide/ide.rom");

save_state::runtime_state! {
/// Authoritative PC-98 IDE and ATAPI electronics state.
#[derive(Clone)]
pub struct IdeControllerState {
    lle: lle::Controller,
    rom_installed: bool,
    optical: ScsiCdromState,
    atapi: atapi::AtapiState,
    work_area_mapped: bool,
    media: save_state::MediaManifest,
}}

/// PC-98 IDE (ATA) controller with ATAPI CD-ROM support.
#[derive(Debug)]
pub struct IdeController {
    lle_controller: lle::Controller,
    rom: Option<Box<[u8; ROM_SIZE]>>,
    /// The machine maps its own IDE BIOS ROM. The controller installs no expansion ROM.
    has_machine_rom: bool,
    // Channel 0: HDD drives (master/slave).
    drives: [Option<MountedHdd>; 2],
    // Channel 1: ATAPI CD-ROM. The optical target owns the disc image and
    // audio playback; the ATAPI state machine owns the packet transport.
    optical: ScsiCdrom,
    atapi_state: atapi::AtapiState,
    work_area_mapped: bool,
    hard_disk_access: DriveAccessFlag,
    cdrom_access: DriveAccessFlag,
}

impl IdeController {
    /// Creates a new idle IDE controller. `cycle_clock` is the clock of all cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            lle_controller: lle::Controller::new(),
            rom: None,
            has_machine_rom: false,
            drives: [None, None],
            optical: ScsiCdrom::new(cycle_clock),
            atapi_state: atapi::AtapiState::new(),
            work_area_mapped: false,
            hard_disk_access: DriveAccessFlag::new(),
            cdrom_access: DriveAccessFlag::new(),
        }
    }

    /// Returns whether a hard disk sector transfer happened since the last
    /// call and clears the record.
    pub fn take_hard_disk_access(&self) -> bool {
        self.hard_disk_access.take()
    }

    /// Returns whether a CD-ROM sector transfer happened since the last call
    /// and clears the record.
    pub fn take_cdrom_access(&self) -> bool {
        self.cdrom_access.take()
    }

    /// Records a hard disk access when a BIOS operation ended with success.
    fn record_bios_status(&self, status: u8) -> u8 {
        if status == 0x00 {
            self.hard_disk_access.record();
        }
        status
    }

    /// Captures IDE, ATAPI, CD audio, and mounted media bindings.
    pub fn capture_state(&self) -> Result<IdeControllerState, save_state::StateValidationError> {
        Ok(IdeControllerState {
            lle: self.lle_controller.clone(),
            rom_installed: self.rom.is_some(),
            optical: self.optical.capture_state(),
            atapi: self.atapi_state.clone(),
            work_area_mapped: self.work_area_mapped,
            media: self.media_manifest()?,
        })
    }

    /// Restores controller electronics while retaining HDD and CD contents.
    pub fn restore_state(
        &mut self,
        state: IdeControllerState,
    ) -> Result<(), save_state::StateValidationError> {
        state.lle.validate_state()?;
        state.atapi.validate_state()?;
        self.optical.validate_state(&state.optical)?;
        state.media.verify_current(&self.media_manifest()?)?;
        if state.rom_installed != self.rom.is_some() {
            return Err(save_state::StateValidationError::new(
                "IDE expansion ROM installation differs",
            ));
        }
        self.optical.restore_state(state.optical)?;
        self.lle_controller = state.lle;
        self.atapi_state = state.atapi;
        self.work_area_mapped = state.work_area_mapped;
        Ok(())
    }

    /// Returns stable bindings for all mounted IDE media.
    pub fn media_manifest(
        &self,
    ) -> Result<save_state::MediaManifest, save_state::StateValidationError> {
        let mut bindings = Vec::new();
        for (drive_index, mounted) in self.drives.iter().enumerate() {
            let Some(mounted) = mounted else {
                continue;
            };
            let geometry = mounted.geometry();
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new(format!("ide-{drive_index}"))?,
                slot: save_state::MediaSlot::new(
                    save_state::MediaKind::HardDisk,
                    drive_index as u32,
                ),
                source_path: mounted.source_path().cloned(),
                media_type: mounted.image().format_name().to_owned(),
                identity: mounted.identity(),
                geometry: Some(save_state::MediaGeometry::new(
                    u32::from(geometry.cylinders),
                    u32::from(geometry.heads),
                    u32::from(geometry.sectors_per_track),
                    u32::from(geometry.sector_size),
                )?),
                write_protected: false,
                backend_generation: None,
            });
        }
        if let Some(media) = self.optical.media() {
            bindings.push(save_state::MediaBinding {
                identifier: save_state::MediaBindingId::new("ide-cdrom")?,
                slot: save_state::MediaSlot::new(save_state::MediaKind::CdRom, 0),
                source_path: media.source_path().cloned(),
                media_type: "CD-ROM".to_owned(),
                identity: media.identity(),
                geometry: None,
                write_protected: true,
                backend_generation: None,
            });
        }
        save_state::MediaManifest::new(bindings)
    }

    /// Inserts a hard disk image into the specified drive (0-1) on channel 0.
    /// Installs the expansion ROM on the first insertion.
    pub fn insert_drive(&mut self, drive: usize, image: HddImage, path: Option<PathBuf>) {
        self.insert_drive_backed(drive, image, path.into());
    }

    /// Inserts a hard disk image with the requested backing on channel 0.
    /// An image laid out in its image geometry is migrated to the BIOS
    /// geometry. The volume of a SASI image that neetan formatted with its
    /// partition in cylinder 0 is migrated to a partition on cylinder 1. A
    /// file-backed mount writes the migrated image to its file at once. When
    /// that write fails, the mount keeps its changes in memory only. The
    /// drive takes the CHS translation of the BIOS geometry.
    /// Installs the expansion ROM on the first insertion.
    pub fn insert_drive_backed(
        &mut self,
        drive: usize,
        image: HddImage,
        backing: common::MediaBacking,
    ) {
        if let Some(mounted) = self.drives[drive].take() {
            mounted.eject();
        }
        self.drives[drive] = Some(crate::disk::mounted_hdd_with_migration(
            image,
            backing,
            |image| {
                pc98_ide::migrate_to_bios_geometry(image)
                    || pc98_sasi::relocate_volume_to_cylinder_1(image)
            },
        ));
        self.set_bios_translation(drive);
        self.install_rom();
    }

    /// Returns the current in-memory bytes of the disk in `drive`, if mounted.
    pub fn drive_image_bytes(&self, drive: usize) -> Option<Vec<u8>> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(MountedHdd::image_bytes)
    }

    /// Inserts a CD-ROM image on channel 1.
    /// Installs the expansion ROM on the first insertion.
    pub fn insert_cdrom(&mut self, image: CdImage, current_cycle: u64) {
        self.optical.insert_media(image, current_cycle);
        self.atapi_state.media_inserted();
        self.lle_controller.initialize_atapi_drive();
        self.install_rom();
    }

    /// Ejects the CD-ROM image from channel 1.
    pub fn eject_cdrom(&mut self, current_cycle: u64) {
        self.optical.eject_media(current_cycle);
        self.atapi_state.media_ejected();
    }

    /// Returns true if a CD-ROM image is loaded.
    pub fn has_cdrom(&self) -> bool {
        self.optical.has_media()
    }

    /// Returns a reference to the loaded CD-ROM image, if any.
    pub fn cdrom_image(&self) -> Option<&CdImage> {
        self.optical.media()
    }

    /// Reads the user data of a CD-ROM sector into `buffer` and returns its
    /// length. A read sector records a CD-ROM access.
    pub fn read_cdrom_sector(&self, lba: u32, buffer: &mut [u8]) -> Option<usize> {
        let length = self.optical.media()?.read_sector(lba, buffer)?;
        self.cdrom_access.record();
        Some(length)
    }

    /// Reads a raw 2352-byte CD-ROM sector into `buffer` and returns its
    /// length. A read sector records a CD-ROM access.
    pub fn read_cdrom_sector_raw(&self, lba: u32, buffer: &mut [u8]) -> Option<usize> {
        let length = self.optical.media()?.read_sector_raw(lba, buffer)?;
        self.cdrom_access.record();
        Some(length)
    }

    /// Returns a reference to the CD audio player.
    pub fn cd_audio_player(&self) -> &CdAudioPlayer {
        self.optical.audio()
    }

    /// Writes the CD audio before the end of the open block of `mixer`.
    pub fn write_cd_audio(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.optical.write_audio(mixer, gain);
    }

    /// Starts CD audio playback.
    pub fn play_cd_audio(&mut self, start_lba: u32, sector_count: u32, current_cycle: u64) {
        self.optical
            .play_audio(start_lba, sector_count, current_cycle);
    }

    /// Pauses CD audio playback.
    pub fn pause_cd_audio(&mut self, current_cycle: u64) {
        self.optical.pause_audio(current_cycle);
    }

    /// Resumes CD audio playback.
    pub fn resume_cd_audio(&mut self, current_cycle: u64) {
        self.optical.resume_audio(current_cycle);
    }

    /// Sets the channel mapping and volume of the CD audio.
    pub fn set_cd_audio_channels(&mut self, control: AudioChannelControl, current_cycle: u64) {
        self.optical.set_audio_channels(control, current_cycle);
    }

    /// Returns true if the specified HDD slot (0 or 1) has a drive image loaded.
    pub fn has_hdd(&self, slot: usize) -> bool {
        self.drives.get(slot).is_some_and(Option::is_some)
    }

    /// Returns true if any HDD image is loaded on channel 0.
    pub fn has_any_hdd(&self) -> bool {
        self.drives[0].is_some() || self.drives[1].is_some()
    }

    /// Returns the BIOS IDE geometry flags stored at memory address `0x0457`.
    pub fn bios_capacity_byte(&self) -> u8 {
        let primary_drive = if self.drives[0].is_some() { 0x90 } else { 0x38 };
        let secondary_drive = if self.drives[1].is_some() { 0x42 } else { 0x07 };

        primary_drive | secondary_drive
    }

    fn install_rom(&mut self) {
        if self.rom.is_none() && !self.has_machine_rom {
            self.rom = Some(Box::new(*ROM_IMAGE));
        }
    }

    /// Flushes the HDD image to its source file. Returns the error of a
    /// failed write.
    pub fn flush_drive(&mut self, drive: usize) -> Result<(), common::FlushError> {
        match self.drives[drive].as_mut() {
            Some(mounted) => mounted.flush(),
            None => Ok(()),
        }
    }

    /// Flushes all dirty HDD images to disk. Returns the errors of the
    /// failed writes.
    pub fn flush_all_drives(&mut self) -> Result<(), common::FlushError> {
        common::FlushError::combine((0..2).map(|drive| self.flush_drive(drive)))
    }

    /// Executes a BIOS read: reads sectors and writes to memory via closure.
    /// Success records a drive access.
    pub fn execute_read(
        &self,
        drive_index: usize,
        xfer_size: u32,
        sector_pos: u32,
        buf_addr: u32,
        write_byte: impl FnMut(u32, u8),
    ) -> u8 {
        self.record_bios_status(crate::disk_hle::execute_read(
            drive_index,
            xfer_size,
            sector_pos,
            buf_addr,
            &self.drives,
            write_byte,
        ))
    }

    /// Reads the boot sector from the specified HDD drive into a local buffer.
    /// For 256-byte sector (SASI-compat) images, reads 1024 bytes (4 sectors).
    /// For 512-byte sector images, reads 512 bytes (1 sector).
    pub fn read_boot_sector(&self, drive_index: usize) -> Option<Vec<u8>> {
        let geometry = self.drive_geometry(drive_index)?;
        let pos = crate::disk_hle::sector_position(0x80 | drive_index as u8, 0, 0, &geometry);
        let boot_size: usize = if geometry.sector_size == 256 {
            0x0400
        } else {
            0x0200
        };
        let mut buf = vec![0u8; boot_size];
        let mut offset = 0usize;
        let result = self.execute_read(drive_index, boot_size as u32, pos, 0, |_addr, byte| {
            buf[offset] = byte;
            offset += 1;
        });
        if result < 0x20 { Some(buf) } else { None }
    }

    /// Executes a BIOS write: reads from memory via closure and writes sectors.
    /// Success records a drive access.
    pub fn execute_write(
        &mut self,
        drive_index: usize,
        xfer_size: u32,
        sector_pos: u32,
        buf_addr: u32,
        read_byte: impl FnMut(u32) -> u8,
    ) -> u8 {
        let sector_size = crate::disk_hle::mounted_drive(&self.drives, drive_index)
            .map(|d| d.geometry().sector_size)
            .unwrap_or(512);
        let status = match sector_size {
            256 => crate::disk_hle::execute_write::<256>(
                drive_index,
                xfer_size,
                sector_pos,
                buf_addr,
                &mut self.drives,
                read_byte,
            ),
            _ => crate::disk_hle::execute_write::<512>(
                drive_index,
                xfer_size,
                sector_pos,
                buf_addr,
                &mut self.drives,
                read_byte,
            ),
        };
        self.record_bios_status(status)
    }

    /// Executes a BIOS sense: returns the IDE media type.
    pub fn execute_sense(&self, drive_index: usize) -> u8 {
        hle::execute_sense(drive_index, &self.drives)
    }

    /// Executes a BIOS sense for the CD-ROM unit.
    /// Returns 0x0F (present) if a CD-ROM image is loaded, 0x60 otherwise.
    pub fn execute_cdrom_sense(&self) -> u8 {
        if self.optical.has_media() { 0x0F } else { 0x60 }
    }

    /// Reads the boot sector from the CD-ROM (LBA 0, first 1024 bytes).
    /// Returns the 1024-byte buffer if a CD-ROM is loaded and sector 0 is readable.
    pub fn read_cdrom_boot_sector(&self) -> Option<[u8; 1024]> {
        let mut sector_buf = [0u8; 2048];
        self.read_cdrom_sector(0, &mut sector_buf)?;
        let mut boot_buf = [0u8; 1024];
        boot_buf.copy_from_slice(&sector_buf[..1024]);
        Some(boot_buf)
    }

    /// Executes a BIOS init: returns the disk equipment word.
    /// Preserves non-IDE bits from `current_equip`.
    pub fn execute_init(&self, current_equip: u16) -> u16 {
        crate::disk_hle::execute_init(&self.drives, current_equip)
    }

    /// Executes a BIOS format on a track. Success records a drive access.
    pub fn execute_format(&mut self, drive_index: usize, sector_pos: u32) -> u8 {
        let sectors_per_track = self
            .bios_geometry(drive_index)
            .map_or(0, |geometry| geometry.sectors_per_track);
        let status = crate::disk_hle::execute_format(
            drive_index,
            sector_pos,
            sectors_per_track,
            &mut self.drives,
        );
        self.record_bios_status(status)
    }

    /// Executes a BIOS mode set (function 0x0E): returns 0x00 if the drive
    /// exists, 0x60 otherwise.
    pub fn execute_mode_set(&self, drive_index: usize) -> u8 {
        if crate::disk_hle::mounted_drive(&self.drives, drive_index).is_some() {
            0x00
        } else {
            crate::disk_hle::STATUS_NOT_READY
        }
    }

    /// Executes IDE Check Power Mode (function D0h).
    pub fn execute_check_power_mode(&self, drive_index: usize) -> u8 {
        hle::execute_check_power_mode(drive_index, &self.drives)
    }

    /// Executes IDE Motor ON (function E0h).
    pub fn execute_motor_on(&self, drive_index: usize) -> u8 {
        hle::execute_motor_on(drive_index, &self.drives)
    }

    /// Executes IDE Motor OFF (function F0h).
    pub fn execute_motor_off(&self, drive_index: usize) -> u8 {
        hle::execute_motor_off(drive_index, &self.drives)
    }

    /// Computes the IDE device connection flags for BIOS memory 0x05BA.
    /// Each bit represents one IDE slot: bit 0 = slot 0 (ch0 master),
    /// bit 1 = slot 1 (ch0 slave), bit 2 = slot 2 (ch1 master / CD-ROM),
    /// bit 3 = slot 3 (ch1 slave).
    ///
    /// In compatibility mode (CD-ROM only on channel 1 master), only HDD
    /// slots set their bits. Otherwise all connected devices set bits.
    pub fn compute_connection_flags(&self) -> u8 {
        // In compatibility mode (CD-ROM only on channel 1 master), only HDD
        // slots set their bits. In neetan, CD-ROM is always on channel 1, so
        // compmode is always true when a CD-ROM is present. When no CD-ROM is
        // present, non-compmode applies but there's no CD-ROM to set bit 2.
        // Either way, only HDD slots contribute to the flags.
        let mut flags = 0u8;
        if self.drives[0].is_some() {
            flags |= 0x01;
        }
        if self.drives[1].is_some() {
            flags |= 0x02;
        }
        flags
    }

    /// Removes the expansion ROM for good. The machine maps its own IDE BIOS ROM.
    pub fn use_machine_rom(&mut self) {
        self.has_machine_rom = true;
        self.rom = None;
    }

    /// Returns true if the expansion ROM is installed.
    pub fn rom_installed(&self) -> bool {
        self.rom.is_some()
    }

    /// Returns the geometry of the selected drive, if present.
    pub fn drive_geometry(&self, drive: usize) -> Option<HddGeometry> {
        self.drives.get(drive)?.as_ref().map(MountedHdd::geometry)
    }

    /// Returns the geometry the IDE BIOS uses for the selected drive, if
    /// present.
    pub fn bios_geometry(&self, drive: usize) -> Option<HddGeometry> {
        self.drive_geometry(drive).map(pc98_ide::bios_geometry)
    }

    /// Sets the CHS translation of every mounted drive to the BIOS geometry,
    /// the effect of the INITIALIZE DEVICE PARAMETERS command the IDE BIOS
    /// issues.
    pub fn apply_bios_translation(&mut self) {
        for drive in 0..self.drives.len() {
            self.set_bios_translation(drive);
        }
    }

    /// Sets the CHS translation of a mounted drive to the ATA form of the BIOS geometry.
    fn set_bios_translation(&mut self, drive: usize) {
        if let Some(geometry) = self
            .bios_geometry(drive)
            .map(|geometry| geometry.ata_geometry())
        {
            self.lle_controller.set_drive_translation(
                0,
                drive,
                geometry.heads,
                geometry.sectors_per_track,
            );
        }
    }

    /// Reads a single sector by LBA, returning a copy of the data. A read
    /// sector records a hard disk access.
    pub fn read_sector_raw(&self, drive: usize, lba: u32) -> Option<Vec<u8>> {
        self.read_sector(drive, lba).map(<[u8]>::to_vec)
    }

    /// Reads a single sector by LBA as a borrowed slice. A read sector
    /// records a hard disk access.
    pub fn read_sector(&self, drive: usize, lba: u32) -> Option<&[u8]> {
        let data = self.drives.get(drive)?.as_ref()?.read_sector(lba)?;
        self.hard_disk_access.record();
        Some(data)
    }

    /// Writes a single sector by LBA. A successful write records a hard disk
    /// access.
    pub fn write_sector_raw(&mut self, drive: usize, lba: u32, data: &[u8]) -> bool {
        let written = match self.drives.get_mut(drive).and_then(Option::as_mut) {
            Some(mounted) => mounted.write_sector(lba, data),
            None => false,
        };
        if written {
            self.hard_disk_access.record();
        }
        written
    }

    /// Returns the sector size for the given drive.
    pub fn sector_size_for_drive(&self, drive: usize) -> Option<u16> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(|m| m.geometry().sector_size)
    }

    /// Returns the total sector count for the given drive.
    pub fn total_sectors_for_drive(&self, drive: usize) -> Option<u32> {
        self.drives
            .get(drive)?
            .as_ref()
            .map(|m| m.geometry().total_sectors())
    }

    /// Reads a byte from the expansion ROM at the given offset. The drive
    /// parameter tables reflect the mounted drives.
    pub fn read_rom_byte(&self, offset: usize) -> u8 {
        let Some(rom) = self.rom.as_ref() else {
            return 0xFF;
        };
        let table_range = PARAMETER_TABLE_OFFSET
            ..PARAMETER_TABLE_OFFSET + PARAMETER_TABLE_COUNT * PARAMETER_TABLE_SIZE;
        if table_range.contains(&offset) {
            let relative = offset - PARAMETER_TABLE_OFFSET;
            return self.parameter_table_byte(
                relative / PARAMETER_TABLE_SIZE,
                relative % PARAMETER_TABLE_SIZE,
            );
        }
        rom[offset]
    }

    /// Returns a byte of the drive parameter table that DISK_PRM0 and
    /// DISK_PRM1 (0000:05E8h, 0000:05ECh) point at, in the BIOS geometry:
    /// +00h cylinders - 1 (word), +02h heads, +03h drive heads, +04h sense
    /// result, +05h new sense result.
    fn parameter_table_byte(&self, drive_index: usize, offset: usize) -> u8 {
        let Some(geometry) = self.bios_geometry(drive_index) else {
            return 0x00;
        };
        match offset {
            0 => geometry.cylinders.saturating_sub(1) as u8,
            1 => (geometry.cylinders.saturating_sub(1) >> 8) as u8,
            2 | 3 => geometry.heads,
            4 | 5 => self.execute_sense(drive_index),
            _ => 0x00,
        }
    }

    /// Reads the 16-bit data register (port 0x0640).
    /// Returns `(word, action)` where action indicates if an interrupt should be scheduled
    /// (e.g. at chunk boundaries during multi-sector ATAPI reads).
    pub fn read_data_word(&mut self) -> (u16, IdeAction) {
        if self.lle_controller.is_atapi_channel_active() {
            let phase = self.lle_controller.atapi_phase();
            if phase == IdePhase::PacketDataIn {
                return self.atapi_read_data_word();
            }
            // DataIn phase (IDENTIFY PACKET DEVICE) uses the drive's buffer.
            // Fall through to standard read_data_word handling.
        }
        self.lle_controller
            .read_data_word(&self.drives, &self.hard_disk_access)
    }

    /// Writes the 16-bit data register (port 0x0640).
    pub fn write_data_word(&mut self, value: u16, current_cycle: u64) -> IdeAction {
        if self.lle_controller.is_atapi_channel_active() {
            return self.atapi_write_data_word(value, current_cycle);
        }
        self.lle_controller
            .write_data_word(value, &mut self.drives, &self.hard_disk_access)
    }

    /// Reads the error register (port 0x0642). Clears ERR bit in status.
    pub fn read_error(&mut self) -> u8 {
        self.lle_controller.read_error()
    }

    /// Reads the sector count register (port 0x0644).
    pub fn read_sector_count(&self) -> u8 {
        self.lle_controller.read_sector_count()
    }

    /// Reads the sector number register (port 0x0646).
    pub fn read_sector_number(&self) -> u8 {
        self.lle_controller.read_sector_number()
    }

    /// Reads the cylinder low register (port 0x0648).
    pub fn read_cylinder_low(&self) -> u8 {
        self.lle_controller.read_cylinder_low()
    }

    /// Reads the cylinder high register (port 0x064A).
    pub fn read_cylinder_high(&self) -> u8 {
        self.lle_controller.read_cylinder_high()
    }

    /// Reads the device/head register (port 0x064C).
    pub fn read_device_head(&self) -> u8 {
        self.lle_controller.read_device_head()
    }

    /// Reads the status register (port 0x064E). Clears pending interrupt.
    /// Returns (status, clear_irq) where clear_irq signals PIC IRQ deassertion.
    pub fn read_status(&mut self) -> (u8, bool) {
        self.lle_controller.read_status()
    }

    /// Reads the alternate status register (port 0x074C). Does NOT clear interrupt.
    pub fn read_alt_status(&self) -> u8 {
        self.lle_controller.read_alt_status()
    }

    /// Writes the features register (port 0x0642).
    pub fn write_features(&mut self, value: u8) {
        self.lle_controller.write_features(value);
    }

    /// Writes the sector count register (port 0x0644).
    pub fn write_sector_count(&mut self, value: u8) {
        self.lle_controller.write_sector_count(value);
    }

    /// Writes the sector number register (port 0x0646).
    pub fn write_sector_number(&mut self, value: u8) {
        self.lle_controller.write_sector_number(value);
    }

    /// Writes the cylinder low register (port 0x0648).
    pub fn write_cylinder_low(&mut self, value: u8) {
        self.lle_controller.write_cylinder_low(value);
    }

    /// Writes the cylinder high register (port 0x064A).
    pub fn write_cylinder_high(&mut self, value: u8) {
        self.lle_controller.write_cylinder_high(value);
    }

    /// Writes the device/head register (port 0x064C).
    pub fn write_device_head(&mut self, value: u8) {
        self.lle_controller.write_device_head(value);
    }

    /// Writes the command register (port 0x064E).
    pub fn write_command(&mut self, value: u8) -> IdeAction {
        if self.lle_controller.is_atapi_channel_active() {
            return self.atapi_write_command(value);
        }
        self.lle_controller
            .write_command(value, &self.drives, &self.hard_disk_access)
    }

    /// Writes the device control register (port 0x074C).
    pub fn write_device_control(&mut self, value: u8) {
        self.lle_controller.write_device_control(value);
    }

    /// Reads the bank 1 select register (port 0x0432).
    /// Clears the interrupt pending flag (bit 7) after reading.
    pub fn read_bank(&mut self, index: usize) -> u8 {
        self.lle_controller.read_bank(index)
    }

    /// Reads the bank 0 status register (port 0x0430).
    /// Returns computed status instead of raw bank value.
    pub fn read_bank0_status(&mut self) -> u8 {
        self.lle_controller
            .read_bank0_status(&self.drives, self.optical.has_media())
    }

    /// Writes the bank select register.
    pub fn write_bank(&mut self, index: usize, value: u8) {
        self.lle_controller.write_bank(index, value);
    }

    /// Reads the IDE presence detection register (port 0x0433).
    pub fn read_presence(&self) -> u8 {
        self.lle_controller.read_presence(self.optical.has_media())
    }

    /// Reads the additional status register (port 0x0435).
    pub fn read_additional_status(&self) -> u8 {
        self.lle_controller.read_additional_status(&self.drives)
    }

    /// Reads the digital input register (port 0x074E).
    pub fn read_digital_input(&self) -> u8 {
        self.lle_controller.read_digital_input()
    }

    /// Called when the scheduled completion event fires.
    /// Returns true if an interrupt should be raised.
    pub fn complete_operation(&mut self) -> bool {
        self.lle_controller.complete_operation()
    }

    /// Reads the work area mapping port (0x1E8E).
    /// Returns 0x81 if DA000-DBFFF is mapped, 0x80 otherwise.
    pub fn read_work_area_port(&self) -> u8 {
        if self.work_area_mapped { 0x81 } else { 0x80 }
    }

    /// Returns whether the work area RAM is mapped at DA000-DBFFF.
    pub fn work_area_mapped(&self) -> bool {
        self.work_area_mapped
    }

    /// Writes the work area mapping port (0x1E8E).
    /// 0x81 maps RAM at DA000-DBFFF, 0x00/0x80 unmaps it.
    pub fn write_work_area_port(&mut self, value: u8) {
        self.work_area_mapped = value == 0x81;
    }

    // --- ATAPI command routing ---

    fn atapi_write_command(&mut self, command: u8) -> IdeAction {
        atapi::route_command(&mut self.lle_controller, &mut self.atapi_state, command)
    }

    fn atapi_write_data_word(&mut self, value: u16, current_cycle: u64) -> IdeAction {
        atapi::route_write_data_word(
            &mut self.lle_controller,
            &mut self.atapi_state,
            &mut self.optical,
            value,
            current_cycle,
            &self.cdrom_access,
        )
    }

    fn atapi_read_data_word(&mut self) -> (u16, IdeAction) {
        atapi::route_read_data_word(&mut self.lle_controller, &mut self.atapi_state)
    }
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFile;
    use step_synthesis::Rate;

    use super::*;
    use crate::{
        cdrom::CdImage,
        disk::{
            HddFormat, HddGeometry, HddSizeType, blank_hdd_image,
            test_support::{image_in_image_geometry, neetan_formatted_sasi_in_cylinder_0},
        },
    };

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(8_000_000));

    fn make_test_drive() -> HddImage {
        let geometry = HddGeometry {
            cylinders: 20,
            heads: 4,
            sectors_per_track: 17,
            sector_size: 512,
        };
        let data = vec![0u8; geometry.total_bytes() as usize];
        HddImage::from_raw(geometry, HddFormat::Hdi, data)
    }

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

    #[test]
    fn bios_functions_on_units_two_to_fifteen_report_absent_drive() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        ide.insert_drive(1, make_test_drive(), None);
        for drive_select in (0x82u8..=0x8F).chain(0x02..=0x0F) {
            let unit = drive_index(drive_select);
            assert_eq!(ide.execute_sense(unit), 0x60);
            assert_eq!(ide.execute_mode_set(unit), 0x60);
            assert_eq!(ide.execute_read(unit, 512, 0, 0, |_, _| {}), 0x60);
            assert_eq!(ide.execute_write(unit, 512, 0, 0, |_| 0), 0x60);
            assert_eq!(ide.execute_format(unit, 0), 0x60);
            assert_eq!(ide.execute_check_power_mode(unit), 0x40);
            assert_eq!(ide.execute_motor_on(unit), 0x40);
            assert_eq!(ide.execute_motor_off(unit), 0x40);
            assert!(ide.drive_geometry(unit).is_none());
            assert!(ide.read_boot_sector(unit).is_none());
        }
    }

    #[test]
    fn rom_parameter_tables_describe_the_bios_geometry() {
        let expected_last_cylinders = [
            (HddSizeType::IdeMb40, 609u16),
            (HddSizeType::IdeMb80, 1220),
            (HddSizeType::IdeMb120, 1830),
            (HddSizeType::IdeMb200, 3016),
            (HddSizeType::IdeMb500, 7521),
        ];
        for (size, last_cylinder) in expected_last_cylinders {
            let mut ide = IdeController::new(CYCLE_CLOCK);
            ide.insert_drive(0, blank_hdd_image(size), None);

            let drive0: Vec<u8> = (0..PARAMETER_TABLE_SIZE)
                .map(|offset| ide.read_rom_byte(PARAMETER_TABLE_OFFSET + offset))
                .collect();
            let [cylinder_low, cylinder_high] = last_cylinder.to_le_bytes();
            assert_eq!(
                drive0,
                [cylinder_low, cylinder_high, 8, 8, 0x0F, 0x0F, 0, 0],
                "{}",
                size.as_token()
            );

            let drive1: Vec<u8> = (0..PARAMETER_TABLE_SIZE)
                .map(|offset| {
                    ide.read_rom_byte(PARAMETER_TABLE_OFFSET + PARAMETER_TABLE_SIZE + offset)
                })
                .collect();
            assert_eq!(drive1, [0; PARAMETER_TABLE_SIZE]);
        }
    }

    #[test]
    fn format_fills_a_track_of_17_sectors() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, blank_hdd_image(HddSizeType::IdeMb500), None);

        assert_eq!(ide.execute_format(0, 17), 0x00);
        for lba in 17..34 {
            assert!(
                ide.read_sector(0, lba)
                    .unwrap()
                    .iter()
                    .all(|&byte| byte == 0xE5)
            );
        }
        assert!(
            ide.read_sector(0, 34)
                .unwrap()
                .iter()
                .all(|&byte| byte == 0x00)
        );
    }

    #[test]
    fn file_backed_mount_writes_the_migrated_image_before_a_guest_write() {
        let original = image_in_image_geometry(977, 10, 17);
        let file = TemporaryFile::new("ide_test", "migrate.hdi", &original.to_bytes());

        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, original.clone(), Some(file.path().to_path_buf()));
        assert_eq!(
            std::fs::read(file.path()).unwrap(),
            ide.drive_image_bytes(0).unwrap()
        );

        let guest_sector = vec![0xA5u8; 512];
        assert!(ide.write_sector_raw(0, 5000, &guest_sector));
        drop(ide);

        let written = HddImage::from_hdi(&std::fs::read(file.path()).unwrap()).unwrap();
        assert_eq!(written.read_sector(136).unwrap()[24..28], [17, 0, 8, 0]);
        assert_eq!(written.read_sector(5000).unwrap(), &guest_sector[..]);
    }

    #[cfg(unix)]
    #[test]
    fn failed_migration_write_keeps_guest_writes_in_memory() {
        use std::os::unix::fs::PermissionsExt;

        let original = image_in_image_geometry(977, 10, 17);
        let folder = common::temporary::TemporaryFolder::new("ide_read_only_folder");
        let path = folder.path().join("disk.hdi");
        std::fs::write(&path, original.to_bytes()).unwrap();
        std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, original.clone(), Some(path.clone()));
        let guest_sector = vec![0xA5u8; 512];
        assert!(ide.write_sector_raw(0, 5000, &guest_sector));
        assert_eq!(ide.read_sector(0, 5000).unwrap(), &guest_sector[..]);
        drop(ide);

        let on_disk = std::fs::read(&path).unwrap();
        std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(on_disk, original.to_bytes());
    }

    #[test]
    fn mount_of_a_256_byte_sector_image_migrates_it_to_the_nec_layout() {
        let original = neetan_formatted_sasi_in_cylinder_0(HddSizeType::Mb40.geometry().0);
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive_backed(0, original, common::MediaBacking::Ram);

        assert_eq!(
            &ide.read_sector(0, 1).unwrap()[4..12],
            &[0, 0, 1, 0, 0, 0, 1, 0]
        );
        assert_eq!(
            &ide.read_sector(0, 264).unwrap()[28..32],
            &264u32.to_le_bytes()
        );
    }

    #[test]
    fn ram_backed_mount_migrates_the_image_in_memory() {
        let original = image_in_image_geometry(977, 10, 17);
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive_backed(0, original.clone(), common::MediaBacking::Ram);

        assert_ne!(ide.drive_image_bytes(0).unwrap(), original.to_bytes());
        assert_eq!(ide.read_sector(0, 136).unwrap()[24..28], [17, 0, 8, 0]);
    }

    #[test]
    fn mount_of_an_unwritable_file_has_no_unwritten_changes() {
        let folder = common::temporary::TemporaryFolder::new("ide_unwritable");
        let path = folder.path().join("missing").join("disk.hdi");

        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, image_in_image_geometry(977, 10, 17), Some(path));

        assert!(ide.flush_all_drives().is_ok());
    }

    #[test]
    fn inserted_drive_maps_chs_commands_through_8_heads_and_17_sectors() {
        let geometry = HddGeometry {
            cylinders: 20,
            heads: 4,
            sectors_per_track: 17,
            sector_size: 512,
        };
        let mut data = vec![0u8; geometry.total_bytes() as usize];
        for (lba, sector) in data.as_chunks_mut::<512>().0.iter_mut().enumerate() {
            sector[..4].copy_from_slice(&(lba as u32).to_le_bytes());
        }
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, HddImage::from_raw(geometry, HddFormat::Hdi, data), None);

        ide.write_device_head(0xA2);
        ide.write_sector_count(1);
        ide.write_sector_number(1);
        ide.write_cylinder_low(1);
        ide.write_cylinder_high(0);
        ide.write_command(0x20);
        let (first_word, _) = ide.read_data_word();
        assert_eq!(first_word, 170);
    }

    #[test]
    fn inserted_256_byte_sector_drive_transfers_sectors_of_512_bytes() {
        let geometry = HddGeometry {
            cylinders: 153,
            heads: 4,
            sectors_per_track: 33,
            sector_size: 256,
        };
        let mut data = vec![0u8; geometry.total_bytes() as usize];
        for (lba, sector) in data.as_chunks_mut::<256>().0.iter_mut().enumerate() {
            sector[..4].copy_from_slice(&(lba as u32).to_le_bytes());
        }
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, blank_hdd_image(HddSizeType::IdeMb80), None);
        ide.insert_drive(0, HddImage::from_raw(geometry, HddFormat::Thd, data), None);

        ide.write_device_head(0xA2);
        ide.write_sector_count(1);
        ide.write_sector_number(1);
        ide.write_cylinder_low(1);
        ide.write_cylinder_high(0);
        ide.write_command(0x20);
        let (first_word, _) = ide.read_data_word();
        let ata_sector = (8 + 2) * 17;
        assert_eq!(first_word, ata_sector * 2);
    }

    #[test]
    fn rom_image_has_correct_signature() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        assert!(!ide.rom_installed());

        ide.insert_drive(0, make_test_drive(), None);

        assert!(ide.rom_installed());
        assert_eq!(ide.read_rom_byte(9), 0x55);
        assert_eq!(ide.read_rom_byte(10), 0xAA);
        assert_eq!(ide.read_rom_byte(11), 0x10);
    }

    #[test]
    fn work_area_port_read_write() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        assert_eq!(ide.read_work_area_port(), 0x80);

        ide.write_work_area_port(0x81);
        assert_eq!(ide.read_work_area_port(), 0x81);

        ide.write_work_area_port(0x80);
        assert_eq!(ide.read_work_area_port(), 0x80);

        ide.write_work_area_port(0x00);
        assert_eq!(ide.read_work_area_port(), 0x80);
    }

    #[test]
    fn cdrom_insert_installs_rom() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        assert!(!ide.rom_installed());

        ide.insert_cdrom(make_test_cdimage(), 0);
        assert!(ide.rom_installed());
        assert!(ide.has_cdrom());
    }

    #[test]
    fn cdrom_eject() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        assert!(ide.has_cdrom());

        ide.eject_cdrom(0);
        assert!(!ide.has_cdrom());
    }

    #[test]
    fn atapi_identify_device_returns_signature() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        // Switch to channel 1.
        ide.write_bank(1, 0x01);

        // IDENTIFY DEVICE (0xEC) should abort with ATAPI signature.
        let action = ide.write_command(0xEC);
        assert_eq!(action, IdeAction::ScheduleCompletion);

        // Check ATAPI signature in registers.
        assert_eq!(ide.read_cylinder_low(), 0x14);
        assert_eq!(ide.read_cylinder_high(), 0xEB);

        // Status should show error.
        assert_ne!(ide.read_alt_status() & 0x01, 0);
    }

    #[test]
    fn atapi_identify_packet_device() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        // Switch to channel 1.
        ide.write_bank(1, 0x01);

        // IDENTIFY PACKET DEVICE (0xA1).
        let action = ide.write_command(0xA1);
        assert_eq!(action, IdeAction::ScheduleCompletion);

        // Read 256 words.
        let mut data = vec![0u16; 256];
        let mut final_action = IdeAction::None;
        for word in data.iter_mut() {
            let (value, action) = ide.read_data_word();
            *word = value;
            final_action = action;
        }

        // Word 0: 0x8580 (ATAPI CD-ROM).
        assert_eq!(data[0], 0x8580);
        assert_eq!(final_action, IdeAction::None);
        assert_eq!(ide.read_alt_status() & 0x18, 0x10);
    }

    #[test]
    fn atapi_packet_inquiry() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        // Switch to channel 1.
        ide.write_bank(1, 0x01);

        // Set byte count limit in cylinder registers.
        ide.write_cylinder_low(0xFE);
        ide.write_cylinder_high(0xFF);

        // Send PACKET command (sets DRQ synchronously, no completion needed).
        let action = ide.write_command(0xA0);
        assert_eq!(action, IdeAction::None);

        // Write INQUIRY CDB (12 bytes = 6 words).
        // INQUIRY: opcode=0x12, allocation_length=36 in byte 4.
        ide.write_data_word(0x0012, 0); // byte[0]=0x12, byte[1]=0x00
        ide.write_data_word(0x0000, 0); // byte[2]=0x00, byte[3]=0x00
        ide.write_data_word(0x0024, 0); // byte[4]=0x24 (36), byte[5]=0x00
        ide.write_data_word(0x0000, 0);
        ide.write_data_word(0x0000, 0);
        ide.write_data_word(0x0000, 0);

        // Read INQUIRY response data.
        let (first_word, _) = ide.read_data_word();
        // Byte 0 = device type 0x05 (CD-ROM), Byte 1 = 0x80 (removable).
        assert_eq!(first_word & 0xFF, 0x05);
        assert_eq!(first_word >> 8, 0x80);
    }

    #[test]
    fn atapi_packet_read_sector() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        // Directly clear the media change state so we can test READ without
        // the UNIT_ATTENTION handshake.
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        // Switch to channel 1.
        ide.write_bank(1, 0x01);

        // Send PACKET command with READ(10) for LBA 42, count 1.
        ide.write_cylinder_low(0xFE);
        ide.write_cylinder_high(0xFF);
        ide.write_command(0xA0);

        // READ(10) CDB: opcode=0x28, LBA=42 (bytes 2-5 BE), count=1 (bytes 7-8 BE).
        // receive_packet_word(v): packet[pos]=v as u8, packet[pos+1]=(v>>8) as u8.
        ide.write_data_word(0x0028, 0); // byte[0]=0x28 (opcode), byte[1]=0x00
        ide.write_data_word(0x0000, 0); // byte[2]=0x00, byte[3]=0x00
        ide.write_data_word(0x2A00, 0); // byte[4]=0x00, byte[5]=0x2A (LBA low = 42)
        ide.write_data_word(0x0000, 0); // byte[6]=0x00, byte[7]=0x00
        ide.write_data_word(0x0001, 0); // byte[8]=0x01, byte[9]=0x00 (count = 1)
        ide.write_data_word(0x0000, 0); // byte[10]=0x00, byte[11]=0x00 (control)

        // Read first word of sector data.
        let (first_word, _) = ide.read_data_word();
        // Sector 42 marker: byte[0]=0, byte[1]=42.
        assert_eq!(first_word & 0xFF, 0);
        assert_eq!(first_word >> 8, 42);
    }

    #[test]
    fn hdd_still_works_with_cdrom() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        ide.insert_cdrom(make_test_cdimage(), 0);

        // Channel 0 (HDD): IDENTIFY DEVICE should work.
        let action = ide.write_command(0xEC);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        let mut data = vec![0u16; 256];
        for word in data.iter_mut() {
            *word = ide.read_data_word().0;
        }
        assert_eq!(data[0], 0x0040); // HDD general config.

        // Switch to channel 1, verify ATAPI.
        ide.write_bank(1, 0x01);
        ide.write_command(0xEC); // Should abort with ATAPI signature.
        assert_eq!(ide.read_cylinder_low(), 0x14);
        assert_eq!(ide.read_cylinder_high(), 0xEB);

        // Switch back to channel 0, still HDD.
        ide.write_bank(1, 0x00);
        let action = ide.write_command(0xEC);
        assert_eq!(action, IdeAction::ScheduleCompletion);
    }

    #[test]
    fn presence_returns_0x02_when_channel1_selected_and_cdrom() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        // Channel 1 not yet selected: returns 0x00.
        assert_eq!(ide.read_presence(), 0x00);
        // Select channel 1, CD-ROM present: returns 0x02.
        ide.write_bank(1, 0x01);
        assert_eq!(ide.read_presence(), 0x02);
    }

    #[test]
    fn connection_flags_hdd_and_cdrom() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        ide.insert_cdrom(make_test_cdimage(), 0);
        // Compatibility mode: only HDD bits set.
        assert_eq!(ide.compute_connection_flags(), 0x01);
    }

    #[test]
    fn connection_flags_hdd_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        // No CD-ROM, non-compmode: HDD on slot 0.
        assert_eq!(ide.compute_connection_flags(), 0x01);
    }

    #[test]
    fn connection_flags_two_hdds_and_cdrom() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        ide.insert_drive(1, make_test_drive(), None);
        ide.insert_cdrom(make_test_cdimage(), 0);
        // Compatibility mode: both HDD bits set.
        assert_eq!(ide.compute_connection_flags(), 0x03);
    }

    #[test]
    fn connection_flags_cdrom_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        // Compatibility mode, no HDDs: 0x00.
        assert_eq!(ide.compute_connection_flags(), 0x00);
    }

    #[test]
    fn connection_flags_nothing() {
        let ide = IdeController::new(CYCLE_CLOCK);
        assert_eq!(ide.compute_connection_flags(), 0x00);
    }

    #[test]
    fn cdrom_insert_sets_atapi_signature_on_channel1() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        ide.write_bank(1, 0x01);
        assert_eq!(ide.read_cylinder_low(), 0x14);
        assert_eq!(ide.read_cylinder_high(), 0xEB);
        assert_eq!(ide.read_sector_count(), 0x01);
        assert_eq!(ide.read_sector_number(), 0x01);
        // Power-on status: 0x00 (not DRDY|DSC).
        assert_eq!(ide.read_alt_status(), 0x00);
    }

    #[test]
    fn execute_diagnostic_on_atapi_sets_signature() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        // Clobber registers.
        ide.write_cylinder_low(0x00);
        ide.write_cylinder_high(0x00);

        let action = ide.write_command(0x90);
        assert_eq!(action, IdeAction::ScheduleCompletion);

        assert_eq!(ide.read_cylinder_low(), 0x14);
        assert_eq!(ide.read_cylinder_high(), 0xEB);
    }

    #[test]
    fn set_features_write_cache_succeeds_on_atapi() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        // SET FEATURES with subcommand 0x02 (enable write cache).
        ide.write_features(0x02);
        let action = ide.write_command(0xEF);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        assert_ne!(ide.read_alt_status() & 0x40, 0); // DRDY set.
        assert_eq!(ide.read_alt_status() & 0x01, 0); // No error.
    }

    #[test]
    fn set_features_transfer_mode_succeeds_on_atapi() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        ide.write_features(0x03);
        let action = ide.write_command(0xEF);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        assert_eq!(ide.read_alt_status() & 0x01, 0);
    }

    #[test]
    fn set_features_invalid_aborts_on_atapi() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        ide.write_features(0xFF);
        let action = ide.write_command(0xEF);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        assert_ne!(ide.read_alt_status() & 0x01, 0); // Error set.
    }

    #[test]
    fn media_lock_succeeds_on_atapi() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        let action = ide.write_command(0xDE);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        assert_ne!(ide.read_alt_status() & 0x40, 0); // DRDY set.
        assert_eq!(ide.read_alt_status() & 0x01, 0); // No error.
    }

    #[test]
    fn media_unlock_succeeds_on_atapi() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        let action = ide.write_command(0xDF);
        assert_eq!(action, IdeAction::ScheduleCompletion);
        assert_ne!(ide.read_alt_status() & 0x40, 0);
        assert_eq!(ide.read_alt_status() & 0x01, 0);
    }

    #[test]
    fn atapi_packet_command_returns_none_action() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);
        ide.write_cylinder_low(0xFE);
        ide.write_cylinder_high(0xFF);

        let action = ide.write_command(0xA0);
        assert_eq!(action, IdeAction::None);

        // DRQ should be set (ready for CDB).
        assert_ne!(ide.read_alt_status() & 0x08, 0);
    }

    #[test]
    fn atapi_read_status_signals_irq_deassertion() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        // IDENTIFY PACKET DEVICE sets interrupt_pending.
        let action = ide.write_command(0xA1);
        assert_eq!(action, IdeAction::ScheduleCompletion);

        // NIEN=0 (default): read_status should signal clear_irq.
        let (status, clear_irq) = ide.read_status();
        assert_ne!(status & 0x08, 0); // DRQ set
        assert!(clear_irq);
    }

    #[test]
    fn srst_on_atapi_channel_preserves_signature() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);

        // Software reset.
        ide.write_device_control(0x04); // SRST
        ide.write_device_control(0x00); // Clear SRST

        // ATAPI signature must be present after reset.
        assert_eq!(ide.read_cylinder_low(), 0x14);
        assert_eq!(ide.read_cylinder_high(), 0xEB);
        // Post-SRST status: DRDY|DSC|ERR.
        assert_ne!(ide.read_alt_status() & 0x51, 0);
    }

    #[test]
    fn packet_command_status_has_drdy_dsc_drq() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.write_bank(1, 0x01);
        ide.write_cylinder_low(0xFE);
        ide.write_cylinder_high(0xFF);

        ide.write_command(0xA0);

        let status = ide.read_alt_status();
        // DRDY (0x40), DSC (0x10), DRQ (0x08) must all be set.
        assert_ne!(status & 0x40, 0, "DRDY not set");
        assert_ne!(status & 0x10, 0, "DSC not set");
        assert_ne!(status & 0x08, 0, "DRQ not set");
    }

    #[test]
    fn additional_status_no_drives() {
        let ide = IdeController::new(CYCLE_CLOCK);
        assert_eq!(ide.read_additional_status(), 0x02);
    }

    #[test]
    fn additional_status_with_hdd() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        assert_eq!(ide.read_additional_status(), 0x00);
    }

    #[test]
    fn additional_status_cdrom_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        assert_eq!(ide.read_additional_status(), 0x02);
    }

    #[test]
    fn has_any_hdd_empty() {
        let ide = IdeController::new(CYCLE_CLOCK);
        assert!(!ide.has_any_hdd());
    }

    #[test]
    fn has_any_hdd_with_drive() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        assert!(ide.has_any_hdd());
    }

    #[test]
    fn has_any_hdd_cdrom_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        assert!(!ide.has_any_hdd());
    }

    #[test]
    fn data_in_phase_has_dsc_drq() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);

        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        ide.write_bank(1, 0x01);
        ide.write_cylinder_low(0xFE);
        ide.write_cylinder_high(0xFF);
        ide.write_command(0xA0);

        // Send INQUIRY CDB.
        ide.write_data_word(0x0012, 0);
        ide.write_data_word(0x0000, 0);
        ide.write_data_word(0x0024, 0);
        ide.write_data_word(0x0000, 0);
        ide.write_data_word(0x0000, 0);
        ide.write_data_word(0x0000, 0);

        let status = ide.read_alt_status();
        // DSC (0x10) and DRQ (0x08) must be set during data-in.
        assert_ne!(status & 0x10, 0, "DSC not set during data-in");
        assert_ne!(status & 0x08, 0, "DRQ not set during data-in");
    }

    fn setup_atapi_for_packet(ide: &mut IdeController, byte_count_limit: u16) {
        ide.write_bank(1, 0x01);
        ide.write_cylinder_low(byte_count_limit as u8);
        ide.write_cylinder_high((byte_count_limit >> 8) as u8);
        ide.write_command(0xA0);
    }

    fn send_read10_cdb(ide: &mut IdeController, lba: u32, count: u16) {
        // READ(10): opcode=0x28, LBA in bytes 2-5 BE, count in bytes 7-8 BE.
        ide.write_data_word(0x0028, 0);
        ide.write_data_word(
            ((lba >> 8) & 0xFF) as u16 | (((lba >> 24) & 0xFF) as u16) << 8,
            0,
        );
        ide.write_data_word((lba & 0xFF) as u16 | (((lba >> 16) & 0xFF) as u16) << 8, 0);
        ide.write_data_word((count >> 8) & 0xFF, 0);
        ide.write_data_word(count & 0xFF, 0);
        ide.write_data_word(0x0000, 0);
    }

    #[test]
    fn multi_sector_read_fires_interrupt_per_chunk() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        // Set byte_count_limit to 2048 (one sector per chunk).
        setup_atapi_for_packet(&mut ide, 2048);
        send_read10_cdb(&mut ide, 0, 3);

        // Read sector 0 (1024 words = 2048 bytes).
        for i in 0..1024u32 {
            let (_, action) = ide.read_data_word();
            if i < 1023 {
                assert_eq!(action, IdeAction::None);
            } else {
                // Last word of chunk: fires interrupt for next chunk.
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }

        // Read sector 1.
        for i in 0..1024u32 {
            let (_, action) = ide.read_data_word();
            if i < 1023 {
                assert_eq!(action, IdeAction::None);
            } else {
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }

        // Read sector 2 (last sector - fires completion).
        for i in 0..1024u32 {
            let (_, action) = ide.read_data_word();
            if i < 1023 {
                assert_eq!(action, IdeAction::None);
            } else {
                // Last word of last sector: transfer complete.
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }
    }

    #[test]
    fn single_sector_read_fires_completion_at_end() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_read10_cdb(&mut ide, 0, 1);

        for i in 0..1024u32 {
            let (_, action) = ide.read_data_word();
            if i < 1023 {
                assert_eq!(action, IdeAction::None);
            } else {
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }
    }

    #[test]
    fn large_byte_count_limit_delivers_per_sector_chunks() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        // Even with byte_count_limit=0xFFFE, multi-sector reads deliver one
        // CD sector (2048 bytes = 1024 words) per DRQ assertion - matching
        // real ATAPI CD-ROM drive behavior.
        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_read10_cdb(&mut ide, 0, 3);

        let words_per_sector = 1024;
        for sector in 0..3u32 {
            for word in 0..words_per_sector {
                let (_, action) = ide.read_data_word();
                let is_last_word = word == words_per_sector - 1;
                if is_last_word {
                    assert_eq!(
                        action,
                        IdeAction::ScheduleCompletion,
                        "sector {sector} last word should trigger completion"
                    );
                } else {
                    assert_eq!(
                        action,
                        IdeAction::None,
                        "sector {sector} word {word} should be None"
                    );
                }
            }
        }
    }

    /// Encodes two CDB bytes into one word for write_data_word().
    /// receive_packet_word(v) stores v as little-endian: packet[pos]=v as u8, packet[pos+1]=(v>>8).
    fn cdb_word(even_byte: u8, odd_byte: u8) -> u16 {
        u16::from(even_byte) | (u16::from(odd_byte) << 8)
    }

    fn send_sub_channel_cdb(
        ide: &mut IdeController,
        sub_q: bool,
        format: u8,
        alloc_len: u16,
        msf: bool,
    ) {
        let sub_q_byte = if sub_q { 0x40u8 } else { 0x00u8 };
        let byte1 = if msf { 0x02u8 } else { 0x00u8 };
        ide.write_data_word(cdb_word(0x42, byte1), 0);
        ide.write_data_word(cdb_word(sub_q_byte, format), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, (alloc_len >> 8) as u8), 0);
        ide.write_data_word(cdb_word(alloc_len as u8, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
    }

    fn send_read_cd_cdb(ide: &mut IdeController, lba: u32, count: u32, flags: u8) {
        ide.write_data_word(cdb_word(0xBE, 0x00), 0);
        ide.write_data_word(cdb_word((lba >> 24) as u8, (lba >> 16) as u8), 0);
        ide.write_data_word(cdb_word((lba >> 8) as u8, lba as u8), 0);
        ide.write_data_word(cdb_word((count >> 16) as u8, (count >> 8) as u8), 0);
        ide.write_data_word(cdb_word(count as u8, flags), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
    }

    #[test]
    fn read_sub_channel_no_subq_returns_header_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_sub_channel_cdb(&mut ide, false, 0x00, 16, false);

        // Should return 4-byte minimal response.
        let (word0, _) = ide.read_data_word();
        // byte[0]=0x00 (reserved), byte[1]=0x15 (no audio status).
        assert_eq!(word0, 0x1500);
        let (word1, _) = ide.read_data_word();
        // bytes[2-3]: sub-channel data length = 0.
        assert_eq!(word1, 0x0000);
    }

    #[test]
    fn read_sub_channel_format_01_returns_16_bytes() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_sub_channel_cdb(&mut ide, true, 0x01, 16, false);

        // Read 8 words (16 bytes).
        let mut data = [0u16; 8];
        for word in data.iter_mut() {
            *word = ide.read_data_word().0;
        }

        // byte[0]=0x00, byte[1]=0x15.
        assert_eq!(data[0], 0x1500);
        // byte[2..3]: data length = 0x000C.
        assert_eq!(data[1], 0x0C00);
        // byte[4]=0x01 (format), byte[5]=ADR/CTL (0x14 for data track).
        assert_eq!(data[2] & 0xFF, 0x01);
        assert_eq!(data[2] >> 8, 0x14);
        // byte[6]=track number (1), byte[7]=index (1).
        assert_eq!(data[3], 0x0101);
    }

    #[test]
    fn read_sub_channel_format_01_bcd_mode() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;
        ide.atapi_state.bcd_msf_mode = true;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_sub_channel_cdb(&mut ide, true, 0x01, 16, true);

        let mut data = [0u16; 8];
        for word in data.iter_mut() {
            *word = ide.read_data_word().0;
        }

        // Absolute position at LBA 0 = MSF 0:02:00 with BCD encoding:
        // store_address writes: buf[0]=0x00, buf[1]=BCD(0)=0x00, buf[2]=BCD(2)=0x02, buf[3]=BCD(0)=0x00.
        // data_buffer[8..12] = [0x00, 0x00, 0x02, 0x00].
        // word[4] = byte[8] | (byte[9] << 8) = 0x0000.
        // word[5] = byte[10] | (byte[11] << 8) = 0x0002.
        assert_eq!(data[4], 0x0000);
        assert_eq!(data[5], 0x0002);
    }

    #[test]
    fn read_toc_clears_media_changed() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        // READ TOC CDB: format 0, MSF=0, alloc_length=0x00FF.
        ide.write_data_word(cdb_word(0x43, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
        ide.write_data_word(cdb_word(0xFF, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);

        // Drain response.
        for _ in 0..64 {
            let (_, action) = ide.read_data_word();
            if action == IdeAction::ScheduleCompletion {
                break;
            }
        }

        assert!(!ide.atapi_state.media_changed);
    }

    #[test]
    fn read_cd_header_only_flag() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        // flags=0x20: header_code=01 (header only). Transfer = 4 bytes.
        send_read_cd_cdb(&mut ide, 0, 1, 0x20);

        let (_, _) = ide.read_data_word();
        let (_, action) = ide.read_data_word();
        assert_eq!(action, IdeAction::ScheduleCompletion);
    }

    #[test]
    fn read_cd_sync_without_header_not_returned() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        // flags=0x90: sync=1, header_code=00, user_data=1.
        // Quirk: sync suppressed without header. Only user data (2048 bytes).
        send_read_cd_cdb(&mut ide, 0, 1, 0x90);

        for i in 0..1024u32 {
            let (_, action) = ide.read_data_word();
            if i < 1023 {
                assert_eq!(action, IdeAction::None);
            } else {
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }
    }

    #[test]
    fn read_cd_sync_with_header_both_returned() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        // flags=0xB0: sync=1, header_code=01 (header), user_data=1.
        // Transfer = 12 (sync) + 4 (header) + 2048 (user data) = 2064 bytes = 1032 words.
        send_read_cd_cdb(&mut ide, 0, 1, 0xB0);

        let total_words = (12 + 4 + 2048) / 2;
        for i in 0..total_words {
            let (_, action) = ide.read_data_word();
            if i < total_words - 1 {
                assert_eq!(action, IdeAction::None);
            } else {
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }
    }

    /// Builds a raw Mode 2 Form 1 image of 4 sectors.
    fn make_mode2_cdimage() -> CdImage {
        let cue = "FILE \"test.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n";
        let mut bin_data = vec![0u8; 4 * 2352];
        for sector in bin_data.as_chunks_mut::<2352>().0 {
            sector[1..11].fill(0xFF);
            sector[15] = 2;
            sector[18] = 0x08;
            sector[22] = 0x08;
        }
        CdImage::from_cue(cue, bin_data).unwrap()
    }

    #[test]
    fn read_cd_sub_header_only() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_mode2_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        // flags=0x40: header_code=10 (sub-header only). Transfer = 8 bytes = 4 words.
        send_read_cd_cdb(&mut ide, 0, 1, 0x40);

        for i in 0..4u32 {
            let (_, action) = ide.read_data_word();
            if i < 3 {
                assert_eq!(action, IdeAction::None);
            } else {
                assert_eq!(action, IdeAction::ScheduleCompletion);
            }
        }
    }

    #[test]
    fn state_restores_electronics_and_retains_ide_media_writes() {
        let mut controller = IdeController::new(CYCLE_CLOCK);
        controller.insert_drive(0, make_test_drive(), None);
        controller.insert_cdrom(make_test_cdimage(), 0);
        controller.write_bank(1, 0x01);
        controller.write_work_area_port(0x81);
        controller.play_cd_audio(4, 12, 1_000);
        let encoded = save_state::encode_runtime_state(&controller.capture_state().unwrap());
        let state =
            save_state::decode_runtime_state::<IdeControllerState>(&encoded, 1 << 20).unwrap();

        let replacement = [0x3Eu8; 512];
        assert!(controller.write_sector_raw(0, 3, &replacement));
        controller.write_bank(1, 0x00);
        controller.write_work_area_port(0x80);
        controller.play_cd_audio(7, 0, 2_000);
        controller.restore_state(state).unwrap();

        assert_eq!(
            controller.cd_audio_player().current_position(1_000),
            (4, 4, 16)
        );
        assert_eq!(controller.read_bank(1), 0x01);
        assert_eq!(controller.read_work_area_port(), 0x81);
        assert_eq!(controller.read_sector(0, 3).unwrap(), replacement);
        assert_eq!(
            controller.cd_audio_player().state(0),
            crate::cd_audio::CdAudioState::Playing
        );
    }

    #[test]
    fn state_rejects_missing_cdrom_resource() {
        let mut source = IdeController::new(CYCLE_CLOCK);
        source.insert_cdrom(make_test_cdimage(), 0);
        let state = source.capture_state().unwrap();

        source.eject_cdrom(0);
        assert!(source.restore_state(state).is_err());
    }

    /// Sets up a one-sector transfer at LBA `lba` of drive 0 and writes
    /// `command`.
    fn issue_lba_sector_command(ide: &mut IdeController, command: u8, lba: u8) {
        ide.write_device_head(0xE0);
        ide.write_sector_count(1);
        ide.write_sector_number(lba);
        ide.write_cylinder_low(0);
        ide.write_cylinder_high(0);
        ide.write_command(command);
    }

    fn send_play_audio_cdb(ide: &mut IdeController, lba: u32, length: u16) {
        ide.write_data_word(cdb_word(0x45, 0x00), 0);
        ide.write_data_word(cdb_word((lba >> 24) as u8, (lba >> 16) as u8), 0);
        ide.write_data_word(cdb_word((lba >> 8) as u8, lba as u8), 0);
        ide.write_data_word(cdb_word(0x00, (length >> 8) as u8), 0);
        ide.write_data_word(cdb_word(length as u8, 0x00), 0);
        ide.write_data_word(cdb_word(0x00, 0x00), 0);
    }

    #[test]
    fn hard_disk_sector_read_and_write_record_hard_disk_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        assert!(!ide.take_hard_disk_access());

        issue_lba_sector_command(&mut ide, 0x20, 7);
        for _ in 0..256 {
            ide.read_data_word();
        }
        assert!(ide.take_hard_disk_access());
        assert!(!ide.take_hard_disk_access());

        issue_lba_sector_command(&mut ide, 0x30, 7);
        assert!(!ide.take_hard_disk_access());
        for _ in 0..256 {
            ide.write_data_word(0xA55A, 0);
        }
        assert!(ide.take_hard_disk_access());
        assert_eq!(ide.read_sector(0, 7).unwrap()[..2], [0x5A, 0xA5]);
        assert!(!ide.take_cdrom_access());
    }

    #[test]
    fn hard_disk_commands_without_data_record_no_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        ide.write_command(0xEC);
        for _ in 0..256 {
            ide.read_data_word();
        }
        issue_lba_sector_command(&mut ide, 0x70, 3);
        assert!(!ide.take_hard_disk_access());
    }

    #[test]
    fn hard_disk_read_verify_records_hard_disk_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);
        issue_lba_sector_command(&mut ide, 0x40, 3);
        assert!(ide.take_hard_disk_access());
        assert!(!ide.take_cdrom_access());
    }

    #[test]
    fn bios_transfers_record_hard_disk_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, make_test_drive(), None);

        assert_eq!(ide.execute_read(0, 512, 0, 0, |_, _| {}), 0x00);
        assert!(ide.take_hard_disk_access());
        assert_eq!(ide.execute_write(0, 512, 0, 0, |_| 0x11), 0x00);
        assert!(ide.take_hard_disk_access());
        assert_eq!(ide.execute_format(0, 0), 0x00);
        assert!(ide.take_hard_disk_access());
        assert!(ide.read_boot_sector(0).is_some());
        assert!(ide.take_hard_disk_access());
        assert!(ide.write_sector_raw(0, 1, &[0x22; 512]));
        assert!(ide.take_hard_disk_access());
        assert!(ide.read_sector_raw(0, 1).is_some());
        assert!(ide.take_hard_disk_access());
        assert!(!ide.take_cdrom_access());
    }

    #[test]
    fn atapi_data_reads_record_cdrom_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;
        assert!(!ide.take_cdrom_access());

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_read10_cdb(&mut ide, 0, 1);
        assert!(ide.take_cdrom_access());
        for _ in 0..1024 {
            ide.read_data_word();
        }

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_read_cd_cdb(&mut ide, 5, 1, 0x10);
        assert!(ide.take_cdrom_access());
        assert!(!ide.take_cdrom_access());
        assert!(!ide.take_hard_disk_access());
    }

    #[test]
    fn bios_and_dos_cdrom_reads_record_cdrom_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        let mut buffer = [0u8; 2352];

        assert!(ide.read_cdrom_boot_sector().is_some());
        assert!(ide.take_cdrom_access());
        assert_eq!(ide.read_cdrom_sector(3, &mut buffer), Some(2048));
        assert!(ide.take_cdrom_access());
        assert!(ide.read_cdrom_sector_raw(3, &mut buffer).is_some());
        assert!(ide.take_cdrom_access());
        assert!(!ide.take_hard_disk_access());
    }

    #[test]
    fn cd_audio_playback_and_disc_queries_record_no_cdrom_access() {
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_cdrom(make_test_cdimage(), 0);
        ide.atapi_state.media_loaded = true;
        ide.atapi_state.media_changed = false;

        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_play_audio_cdb(&mut ide, 4, 12);
        assert_eq!(
            ide.cd_audio_player().state(0),
            crate::cd_audio::CdAudioState::Playing
        );
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(100_000));
        ide.write_cd_audio(&mut mixer, 1.0);
        ide.play_cd_audio(4, 12, 100_000);
        setup_atapi_for_packet(&mut ide, 0xFFFE);
        send_sub_channel_cdb(&mut ide, true, 0x01, 16, false);
        assert_eq!(ide.execute_cdrom_sense(), 0x0F);

        assert!(!ide.take_cdrom_access());
    }

    #[test]
    fn media_handling_and_state_record_no_drive_access() {
        let image = make_test_drive();
        let file = TemporaryFile::new("ide_access", "image.hdi", &image.to_bytes());
        let mut ide = IdeController::new(CYCLE_CLOCK);
        ide.insert_drive(0, image, Some(file.path().to_path_buf()));
        ide.insert_cdrom(make_test_cdimage(), 0);
        assert!(ide.write_sector_raw(0, 2, &[0x44; 512]));
        assert!(ide.take_hard_disk_access());
        ide.flush_all_drives().expect("flush succeeds");
        let state = ide.capture_state().unwrap();
        ide.restore_state(state).unwrap();
        ide.eject_cdrom(0);

        assert!(!ide.take_hard_disk_access());
        assert!(!ide.take_cdrom_access());
    }
}
