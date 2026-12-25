//! INT 1Bh disk service (FDD + SASI HDD + IDE HDD).

use common::{Cpu, MachineModel, SegmentRegister};
use device::{
    floppy::{
        FloppyImage,
        d88::{D88Sector, SectorDefect},
    },
    floppy_drive::{
        TrackEncoding,
        disk_access::{recorded_access_mode, recorded_density},
    },
    upd765a_fdc::{
        CMD_READ_DATA, CMD_READ_DIAGNOSTIC,
        sequencer::{MAX_SIZE_CODE, data_field_read_bytes},
    },
};

use super::super::{
    Pc9801Bus,
    fdc_execution::{BIOS_FLAG, bios_media_density},
};
use crate::{
    TraceSink,
    memory::{FORMAT_TABLE_2DD, FORMAT_TABLE_2HD, FORMAT_TABLE_1440K},
};

/// INT 1Bh floppy result of a sector whose ID field has a CRC error.
const FDD_RESULT_ID_CRC_ERROR: u8 = 0xA0;

/// INT 1Bh floppy result of a sector whose data field has a CRC error.
const FDD_RESULT_DATA_CRC_ERROR: u8 = 0xB0;

/// INT 1Bh floppy result of a track with readable ID fields that has no sector
/// of the requested C/H/R/N.
const FDD_RESULT_NO_DATA: u8 = 0xC0;

/// INT 1Bh floppy result of a track without a readable ID address mark.
const FDD_RESULT_MISSING_ADDRESS_MARK: u8 = 0xE0;

/// INT 1Bh floppy result of a sector without a data address mark.
const FDD_RESULT_NO_DATA_ADDRESS_MARK: u8 = 0xF0;

/// INT 1Bh floppy result of a read that met a deleted data address mark.
const FDD_RESULT_CONTROL_MARK: u8 = 0x10;

/// INT 1Bh floppy result of a transfer that runs past the last sector of the
/// track.
const FDD_RESULT_END_OF_CYLINDER: u8 = 0x30;

/// INT 1Bh floppy result of a buffer that crosses a 64 KB boundary of the
/// address space.
const FDD_RESULT_DMA_BOUNDARY: u8 = 0x20;

/// INT 1Bh floppy result of a call that the BIOS rejects before any disk
/// access.
const FDD_RESULT_EQUIPMENT_CHECK: u8 = 0x40;

/// Attempts of an INT 1Bh floppy read ID with retries.
const FDD_READ_ID_ATTEMPTS: usize = 8;

/// Slave PIC mask bit of IRQ 10, the interrupt of the 640 KB FDC.
pub(super) const SLAVE_PIC_MASK_FDC_640K: u8 = 0x04;

/// Slave PIC mask bit of IRQ 11, the interrupt of the 1 MB FDC.
pub(super) const SLAVE_PIC_MASK_FDC_1MB: u8 = 0x08;

/// Work area address of the far pointer to the 640 KB format tables.
const F2DD_POINTER: usize = 0x05CC;

/// Work area address of the far pointer to the 1 MB format tables.
const F2HD_POINTER: usize = 0x05F8;

/// Work area address of the 640 KB drive modes in the 1 MB interface mode.
const F2HD_MODE: usize = 0x0493;

/// Work area address of the 640 KB drive modes in the 640 KB interface mode.
const F2DD_MODE: usize = 0x05CA;

/// BIOS flag of the attention interrupts in the 640 KB interface mode.
const BIOS_FLAG_ATTENTION_INTERRUPT: u8 = 0x04;

/// INT 1Bh sense bit of a drive in the mode for two sides.
const SENSE_TWO_SIDES: u8 = 0x01;

/// INT 1Bh sense bit of device type 70h without attention interrupts.
const SENSE_NO_ATTENTION: u8 = 0x02;

/// INT 1Bh sense bit of a 640 KB drive in the mode for 80 cylinders.
const SENSE_80_CYLINDERS: u8 = 0x04;

/// Bytes of the format table entries of one size code.
const FORMAT_TABLE_SIZE_CODE_STRIDE: u16 = 8;

/// Offset of the FM entry in the format table entries of a size code.
const FORMAT_TABLE_FM_ENTRY: u16 = 4;

/// Offset of the last sector of a read or write in a format table entry.
const FORMAT_TABLE_END_OF_TRACK: u16 = 0;

/// Offset of the sector count of a format in a format table entry.
const FORMAT_TABLE_FORMAT_SECTORS: u16 = 2;

/// Registers of an INT 1Bh floppy call.
pub(in crate::bus) struct FddCall {
    /// Command and its MT, MF, retry and seek bits in AH.
    pub(in crate::bus) command: u8,
    /// Device type and unit number in AL.
    pub(in crate::bus) device: u8,
    /// Transfer size in BX.
    pub(in crate::bus) transfer_bytes: u16,
    /// Cylinder number in CL.
    pub(in crate::bus) cylinder: u8,
    /// Head number in DH.
    pub(in crate::bus) head: u8,
    /// Record number, or the fill byte of a format, in DL.
    pub(in crate::bus) record: u8,
    /// Size code in CH.
    pub(in crate::bus) size_code: u8,
    /// Linear address of the buffer ES:BP.
    pub(in crate::bus) buffer_address: u32,
}

/// Sector that an INT 1Bh floppy read or write transfers next.
struct FddSectorPosition {
    /// Track under the selected head.
    track_index: usize,
    /// Cylinder number of the wanted ID field.
    cylinder: u8,
    /// Head number of the wanted ID field.
    head: u8,
    /// Record number of the wanted ID field.
    record: u8,
    /// Size code of the wanted ID field.
    size_code: u8,
    /// Record number of the last sector of a track, the EOT of the FDC.
    end_of_track: u8,
    /// Whether the transfer continues on head 1 after head 0.
    multi_track: bool,
}

impl FddSectorPosition {
    /// Advances to the next sector after a transferred one. The sector with
    /// the EOT record number ends the track. A multi-track transfer on head 0
    /// continues with record 1 of head 1. Returns `false` at the end of the
    /// cylinder.
    fn advance(&mut self) -> bool {
        if self.record != self.end_of_track {
            self.record = self.record.wrapping_add(1);
            return true;
        }
        if !self.multi_track || self.track_index & 1 != 0 {
            return false;
        }
        self.track_index |= 1;
        self.head ^= 1;
        self.record = 1;
        true
    }
}

impl<T: TraceSink> Pc9801Bus<T> {
    pub(super) fn hle_int1bh(&mut self, cpu: &mut impl Cpu) {
        let function = cpu.ah() & 0x0F;
        let da = cpu.al();
        let devtype = da & 0xF0;

        match devtype {
            // SASI/IDE: DA high nibble 0x80 or 0x00.
            0x80 | 0x00 => self.int1bh_hdd(cpu, function),
            // FDD: all known DA high nibbles for 1MB, 640KB, and 320KB FDCs.
            0x90 | 0x10 | 0x30 | 0xB0 | 0x70 | 0xF0 | 0x50 => self.int1bh_fdd(cpu, function),
            _ => self.write_result_ah_cf(cpu, 0x40),
        }
    }

    /// Runs an INT 1Bh floppy command. The HLE commands access the disk image
    /// without the FDC. The FDC interrupt handler of the real BIOS takes every
    /// pending drive status of the interface after each command. The HLE path
    /// takes them before the command, so the ready line polling of the FDC
    /// reports the next disk swap.
    fn int1bh_fdd(&mut self, cpu: &mut impl Cpu, function: u8) {
        if self.fdd_call_rejected(cpu.al()) {
            self.write_result_ah_cf(cpu, FDD_RESULT_EQUIPMENT_CHECK);
            return;
        }
        if matches!(cpu.al() & 0xF0, 0x90 | 0x30 | 0xB0 | 0x10) {
            self.drain_fdc_1mb_statuses();
        } else {
            self.drain_fdc_640k_statuses();
        }
        self.select_bios_access_mode(cpu.al(), usize::from(cpu.al() & 0x03));
        let result_ah = self.int1bh_fdd_dispatch(cpu, function);
        self.write_result_ah_cf(cpu, result_ah);
    }

    /// Returns whether the BIOS rejects every call for a device type. A masked
    /// interrupt of the 640 KB FDC rejects device type 70h. The models with
    /// 1.44 MB drives accept only the device types of the active interface.
    fn fdd_call_rejected(&self, device: u8) -> bool {
        let device_type = device & 0xF0;
        if device_type == 0x70 && self.fdc_640k_calls_rejected() {
            return true;
        }
        if !self.machine_model.has_1440k_floppy_drives() {
            return false;
        }
        let interface_is_1mb = self.floppy.port_exc_is_1mb();
        match device_type {
            0x10 | 0x30 | 0x90 | 0xB0 => !interface_is_1mb,
            0x70 | 0xF0 => interface_is_1mb,
            _ => true,
        }
    }

    /// Returns whether the BIOS rejects the calls for the 640 KB FDC. The
    /// PC-9801F has no such check.
    fn fdc_640k_calls_rejected(&self) -> bool {
        match self.machine_model {
            MachineModel::PC9801F => false,
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => self.pic.state.chips[1].imr & SLAVE_PIC_MASK_FDC_640K != 0,
        }
    }

    fn int1bh_fdd_dispatch(&mut self, cpu: &mut impl Cpu, function: u8) -> u8 {
        let drive = (cpu.al() & 0x03) as usize;
        let ah = cpu.ah();

        let devtype = cpu.al() & 0xF0;
        if self.machine_model == MachineModel::PC9801F && !matches!(devtype, 0x50 | 0x70 | 0x90) {
            return FDD_RESULT_EQUIPMENT_CHECK;
        }

        let mut call = FddCall {
            command: ah,
            device: cpu.al(),
            transfer_bytes: cpu.bx(),
            cylinder: cpu.cl(),
            head: cpu.dh(),
            record: cpu.dl(),
            size_code: cpu.ch(),
            buffer_address: self.hle_linear_address(cpu, SegmentRegister::ES, u32::from(cpu.bp())),
        };
        match function {
            0x00 => {
                if ah & 0x10 != 0 {
                    self.fdd_seek_cylinder[drive] = cpu.cl();
                }
                0x00
            }
            0x03 => {
                // Initialize FDD: update DISK_EQUIP.
                let da = cpu.al();
                let devtype = da & 0xF0;
                let is_1mb = matches!(devtype, 0x90 | 0x30 | 0xB0 | 0x10);
                let equip = if is_1mb {
                    u16::from(self.floppy.fdc_1mb().state.drive_equipped & 0x0F)
                } else {
                    u16::from(self.floppy.fdc_640k().state.drive_equipped & 0x0F)
                };
                let mut disk_equip = self.ram_read_u16(0x055C);
                if is_1mb {
                    disk_equip = (disk_equip & 0xFFF0) | equip;
                } else {
                    disk_equip = (disk_equip & 0x0FFF) | (equip << 12);
                }
                self.ram_write_u16(0x055C, disk_equip);
                self.initialize_fdd_modes(ah, da);

                0x00
            }
            0x04 => {
                // Sense: return drive status.
                let capabilities = self.fdd_sense_capabilities(cpu.ax(), drive);
                if !self.floppy.has_drive(drive) {
                    0x60 | capabilities
                } else {
                    let mut result = self.fdd_sense_mode(cpu.al(), drive) | capabilities;
                    if self.floppy.is_write_protected(drive) {
                        result |= 0x10;
                    }
                    result
                }
            }
            0x05 => self.int1bh_fdd_write(&call, drive),
            0x02 => self.int1bh_fdd_read_diagnostic(&call, drive),
            0x06 => self.int1bh_fdd_read(&call, drive),
            0x07 => {
                // Recalibrate: seek to cylinder 0 (always succeeds).
                self.fdd_seek_cylinder[drive] = 0;
                0x00
            }
            0x0A => {
                let result = self.int1bh_fdd_read_id(&mut call, drive);
                cpu.set_cl(call.cylinder);
                cpu.set_dh(call.head);
                cpu.set_dl(call.record);
                cpu.set_ch(call.size_code);
                result
            }
            0x01 => self.int1bh_fdd_verify(&call, drive),
            0x0D => self.int1bh_fdd_format(&call, drive),
            0x0E => {
                self.set_fdd_operation_mode(ah, cpu.al());
                0x00
            }
            _ => FDD_RESULT_EQUIPMENT_CHECK,
        }
    }

    /// Returns whether the drives of the 1 MB interface take 640 KB disks. The
    /// PC-9801F has separate drives for 1 MB and 640 KB.
    fn has_dual_mode_floppy_drives(&self) -> bool {
        match self.machine_model {
            MachineModel::PC9801F => false,
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => true,
        }
    }

    /// Returns the work area address of the 640 KB drive modes of the interface
    /// that a device type uses. The PC-9801F has no such modes. Device types
    /// 30h and B0h need 1.44 MB drives.
    fn fdd_mode_address(&self, device: u8) -> Option<usize> {
        if !self.has_dual_mode_floppy_drives() {
            return None;
        }
        match device & 0xF0 {
            0x10 | 0x90 => Some(F2HD_MODE),
            0x30 | 0xB0 if self.machine_model.has_1440k_floppy_drives() => Some(F2HD_MODE),
            0x70 | 0xF0 => Some(F2DD_MODE),
            _ => None,
        }
    }

    /// Updates the drive modes for the INT 1Bh functions 03h and 83h. 03h
    /// selects two sides and 80 cylinders for all units of the interface. 83h
    /// enables the attention interrupts of the active 640 KB interface.
    fn initialize_fdd_modes(&mut self, ah: u8, device: u8) {
        let Some(address) = self.fdd_mode_address(device) else {
            return;
        };
        if ah & 0x80 == 0 {
            self.memory.state.ram[address] = 0xFF;
        } else if address == F2DD_MODE && self.fdc_640k_active() {
            self.memory.state.ram[BIOS_FLAG] |= BIOS_FLAG_ATTENTION_INTERRUPT;
        }
    }

    /// Returns whether the 640 KB interface is active and its FDC interrupt is
    /// unmasked.
    fn fdc_640k_active(&self) -> bool {
        !self.floppy.port_exc_is_1mb() && !self.fdc_640k_calls_rejected()
    }

    /// Stores the drive modes of the INT 1Bh functions 0Eh and 8Eh. The low
    /// nibble of `al` holds one bit per unit. 0Eh sets the modes for two sides
    /// and 8Eh sets the modes for 80 cylinders.
    fn set_fdd_operation_mode(&mut self, ah: u8, al: u8) {
        let Some(address) = self.fdd_mode_address(al) else {
            return;
        };
        let mode = &mut self.memory.state.ram[address];
        *mode = if ah & 0x80 != 0 {
            *mode & 0x0F | al << 4
        } else {
            *mode & 0xF0 | al & 0x0F
        };
    }

    /// Returns the mode bits of the INT 1Bh sense of a drive with a disk. Bit 0
    /// reports two sides. The 640 KB device types of the dual mode drives take
    /// it from the work area, together with the mode for 80 cylinders in bit 2.
    /// Device type 70h reports disabled attention interrupts in bit 1.
    fn fdd_sense_mode(&self, device: u8, drive: usize) -> u8 {
        let mode_address = match (device & 0xF0, self.fdd_mode_address(device)) {
            (0x10 | 0x70, Some(address)) => address,
            _ => return SENSE_TWO_SIDES,
        };
        let ram = &self.memory.state.ram;
        let attention_enabled = ram[BIOS_FLAG] & BIOS_FLAG_ATTENTION_INTERRUPT != 0;
        let attention = if mode_address == F2DD_MODE && !attention_enabled {
            SENSE_NO_ATTENTION
        } else {
            0
        };
        let mode = ram[mode_address] >> drive;
        let sides = if mode & 0x01 != 0 { SENSE_TWO_SIDES } else { 0 };
        let cylinders = if mode & 0x10 != 0 {
            SENSE_80_CYLINDERS
        } else {
            0
        };
        sides | cylinders | attention
    }

    /// Returns the drive capability bits of the INT 1Bh sense (04h) with `ax`.
    /// The bits are independent of the disk. 84h and C4h report a drive for
    /// 1 MB and 640 KB disks in bit 3. C4h reports a drive with 1.44 MB access
    /// in bit 2 for the device types of the 1 MB interface. The device types of
    /// the 640 KB interface have capability bits while it is active.
    pub(in crate::bus) fn fdd_sense_capabilities(&self, ax: u16, drive: usize) -> u8 {
        let equipped = self.floppy.fdc_1mb().state.drive_equipped & (1 << drive) != 0;
        let device_uses_1mb_interface = matches!(ax & 0xF0, 0x10 | 0x30 | 0x90 | 0xB0);
        let device_uses_640k_interface = matches!(ax & 0xF0, 0x70 | 0xF0);
        if !self.has_dual_mode_floppy_drives()
            || !equipped
            || ax & 0x8F00 != 0x8400
            || !(device_uses_1mb_interface || device_uses_640k_interface && self.fdc_640k_active())
        {
            return 0x00;
        }
        if ax & 0x4000 != 0
            && device_uses_1mb_interface
            && self.machine_model.has_1440k_floppy_drives()
        {
            0x0C
        } else {
            0x08
        }
    }

    /// Runs the INT 1Bh write (05h). The terminal count ends a transfer inside
    /// its last sector. The FDC writes 00h to the rest of that sector.
    pub(in crate::bus) fn int1bh_fdd_write(&mut self, call: &FddCall, drive: usize) -> u8 {
        if !self.floppy.has_drive(drive) {
            return 0x60;
        }
        if self.floppy.is_write_protected(drive) {
            return 0x70;
        }
        let sector_size = Self::fdd_sector_size(call);
        let Some(size) = Self::fdd_dma_length(call) else {
            return FDD_RESULT_DMA_BOUNDARY;
        };
        let buffer_address = call.buffer_address;
        let mut position = self.fdd_first_sector(call, drive);

        let mut offset = 0usize;
        for sector_index in 0..size.div_ceil(sector_size) {
            if sector_index > 0 && !position.advance() {
                return FDD_RESULT_END_OF_CYLINDER;
            }
            let Some((track_index, slot)) = self.fdd_find_sector(call, drive, &position) else {
                return self.fdd_missing_sector_result(call, drive, &position);
            };
            let id_mark_missing = self
                .floppy
                .sector_at_index(drive, track_index, slot)
                .is_some_and(|sector| sector.defect() == SectorDefect::NoIdAddressMark);
            if id_mark_missing {
                return FDD_RESULT_MISSING_ADDRESS_MARK;
            }
            let transfer = (size - offset).min(sector_size);
            let mut data = vec![0u8; sector_size];
            for (index, byte) in data.iter_mut().take(transfer).enumerate() {
                *byte = self.read_mem_byte(buffer_address + (offset + index) as u32);
            }
            self.floppy
                .write_sector_at(drive, track_index, slot, &data, false);
            offset += transfer;
        }
        0x00
    }

    /// Runs the INT 1Bh read (06h).
    pub(in crate::bus) fn int1bh_fdd_read(&mut self, call: &FddCall, drive: usize) -> u8 {
        self.fdd_read_sectors(call, drive, true)
    }

    /// Runs the INT 1Bh verify (01h). It reads the sectors without a transfer
    /// to memory.
    pub(in crate::bus) fn int1bh_fdd_verify(&mut self, call: &FddCall, drive: usize) -> u8 {
        self.fdd_read_sectors(call, drive, false)
    }

    /// Reads the sectors of a read or a verify. `transfer_to_memory` selects
    /// whether their data goes to the buffer of the call.
    fn fdd_read_sectors(&mut self, call: &FddCall, drive: usize, transfer_to_memory: bool) -> u8 {
        if !self.floppy.has_drive(drive) {
            return 0x60;
        }
        let sector_size = Self::fdd_sector_size(call);
        let Some(size) = Self::fdd_dma_length(call) else {
            return FDD_RESULT_DMA_BOUNDARY;
        };
        let buffer_address = call.buffer_address;
        let mut position = self.fdd_first_sector(call, drive);

        let mut offset = 0usize;
        for sector_index in 0..size.div_ceil(sector_size) {
            if sector_index > 0 && !position.advance() {
                return FDD_RESULT_END_OF_CYLINDER;
            }
            let Some((defect, data)) = self.fdd_read_sector(call, drive, &position) else {
                return self.fdd_missing_sector_result(call, drive, &position);
            };
            match defect {
                SectorDefect::NoIdAddressMark => return FDD_RESULT_MISSING_ADDRESS_MARK,
                SectorDefect::IdCrcError => return FDD_RESULT_ID_CRC_ERROR,
                SectorDefect::NoDataAddressMark => return FDD_RESULT_NO_DATA_ADDRESS_MARK,
                SectorDefect::None | SectorDefect::DataCrcError => {}
            }
            let transfer = (size - offset).min(data.len());
            if transfer_to_memory {
                for (index, &byte) in data.iter().take(transfer).enumerate() {
                    self.write_mem_byte(buffer_address + (offset + index) as u32, byte);
                }
            }
            if defect == SectorDefect::DataCrcError {
                return FDD_RESULT_DATA_CRC_ERROR;
            }
            offset += transfer;
        }
        0x00
    }

    /// Runs the INT 1Bh format (0Dh). The buffer holds the C/H/R/N of each
    /// sector. The format table gives the number of sectors. The terminal count
    /// ends the transfer after BX bytes. The FDC records 00h for the ID bytes
    /// after the terminal count.
    pub(in crate::bus) fn int1bh_fdd_format(&mut self, call: &FddCall, drive: usize) -> u8 {
        if !self.floppy.has_drive(drive) {
            return 0x60;
        }
        if self.floppy.is_write_protected(drive) {
            return 0x70;
        }
        let Some(transfer_bytes) = Self::fdd_dma_length(call) else {
            return FDD_RESULT_DMA_BOUNDARY;
        };
        if call.command & 0x10 != 0 {
            self.fdd_seek_cylinder[drive] = call.cylinder;
        }
        let physical_head = (call.head ^ (call.device >> 2)) & 1;
        let track_index =
            usize::from(self.fdd_seek_cylinder[drive]) * 2 + usize::from(physical_head);
        let sector_count =
            u32::from(self.fdd_format_table_byte(call, drive, FORMAT_TABLE_FORMAT_SECTORS));
        let mut identifier_byte = |index: u32| {
            if index < transfer_bytes as u32 {
                self.read_mem_byte(call.buffer_address + index)
            } else {
                0x00
            }
        };
        let identifiers: Vec<(u8, u8, u8, u8)> = (0..sector_count)
            .map(|sector| {
                let base = sector * 4;
                (
                    identifier_byte(base),
                    identifier_byte(base + 1),
                    identifier_byte(base + 2),
                    identifier_byte(base + 3),
                )
            })
            .collect();
        self.floppy.format_track(
            drive,
            track_index,
            &identifiers,
            call.size_code,
            call.record,
            Self::fdd_command_encoding(call) == TrackEncoding::Mfm,
        );
        0x00
    }

    /// Runs the INT 1Bh read ID (0Ah). Each call returns the next readable ID of
    /// the track in recording order. The disk must have the density of the
    /// device type in AL and the ID the recording mode of the call. An ID with
    /// a CRC error starts a retry with the next ID. Bit 5 of AH turns the
    /// retries off. The last ID is returned with the error.
    pub(in crate::bus) fn int1bh_fdd_read_id(&mut self, call: &mut FddCall, drive: usize) -> u8 {
        if !self.floppy.has_drive(drive) {
            return 0x60;
        }
        if call.command & 0x10 != 0 {
            self.fdd_seek_cylinder[drive] = call.cylinder;
        }
        let head = (call.head ^ (call.device >> 2)) & 1;
        let track_index = usize::from(self.fdd_seek_cylinder[drive]) * 2 + usize::from(head);
        let slots = self.fdd_readable_slots(call, drive, track_index);
        if slots.is_empty() {
            return FDD_RESULT_MISSING_ADDRESS_MARK;
        }
        let attempts = if call.command & 0x20 != 0 {
            1
        } else {
            FDD_READ_ID_ATTEMPTS
        };
        for _ in 0..attempts {
            let index = self.fdd_read_id_index[drive] % slots.len();
            self.fdd_read_id_index[drive] = (index + 1) % slots.len();
            let Some(sector) = self
                .floppy
                .sector_at_index(drive, track_index, slots[index])
            else {
                return FDD_RESULT_MISSING_ADDRESS_MARK;
            };
            call.cylinder = sector.cylinder;
            call.head = sector.head;
            call.record = sector.record;
            call.size_code = sector.size_code;
            if sector.defect() != SectorDefect::IdCrcError {
                return 0x00;
            }
        }
        FDD_RESULT_ID_CRC_ERROR
    }

    /// Returns the first sector of a read or write. A call with the seek bit
    /// selects the cylinder in CL.
    fn fdd_first_sector(&mut self, call: &FddCall, drive: usize) -> FddSectorPosition {
        if call.command & 0x10 != 0 {
            self.fdd_seek_cylinder[drive] = call.cylinder;
        }
        let physical_head = (call.head ^ (call.device >> 2)) & 1;
        FddSectorPosition {
            track_index: usize::from(self.fdd_seek_cylinder[drive]) * 2
                + usize::from(physical_head),
            cylinder: call.cylinder,
            head: call.head,
            record: call.record,
            size_code: call.size_code,
            end_of_track: self.fdd_format_table_byte(call, drive, FORMAT_TABLE_END_OF_TRACK),
            multi_track: call.command & 0x80 != 0,
        }
    }

    /// Returns the byte at `field` of a format table entry. The device type in
    /// AL, the drive, the size code in CH and the recording mode select the
    /// entry. Far pointers in the work area locate the tables of 1 MB and
    /// 640 KB. The work area of the PC-9801F holds no pointers. The 1.44 MB
    /// table has no pointer on any model. The 320 KB drive has the sector
    /// counts of the 640 KB table.
    fn fdd_format_table_byte(&mut self, call: &FddCall, drive: usize, field: u16) -> u8 {
        let mode_entry = match Self::fdd_command_encoding(call) {
            TrackEncoding::Mfm => 0,
            TrackEncoding::Fm => FORMAT_TABLE_FM_ENTRY,
        };
        let entry = u16::from(call.size_code) * FORMAT_TABLE_SIZE_CODE_STRIDE + mode_entry + field;
        let constant_entry = |table: &[u8; 32]| table.get(usize::from(entry)).copied().unwrap_or(0);
        let (pointer, constant_table) = match call.device & 0xF0 {
            0x30 | 0xB0 => return constant_entry(&FORMAT_TABLE_1440K),
            0x10 | 0x50 | 0x70 => (F2DD_POINTER, &FORMAT_TABLE_2DD),
            _ => (F2HD_POINTER, &FORMAT_TABLE_2HD),
        };
        match self.machine_model {
            MachineModel::PC9801F => constant_entry(constant_table),
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => {
                let offset = self.ram_read_u16(pointer).wrapping_add(drive as u16 * 2);
                let base = u32::from(self.ram_read_u16(pointer + 2)) << 4;
                let table = self.read_mem_word(base + u32::from(offset));
                self.read_mem_byte(base + u32::from(table.wrapping_add(entry)))
            }
        }
    }

    /// Returns the recording mode in the MF bit of AH. The calls of the 320 KB
    /// drive have no MF bit. The drive records in MFM.
    fn fdd_command_encoding(call: &FddCall) -> TrackEncoding {
        if call.command & 0x40 != 0 || call.device & 0xF0 == 0x50 {
            TrackEncoding::Mfm
        } else {
            TrackEncoding::Fm
        }
    }

    /// Runs the INT 1Bh diagnostic read (02h), the READ DIAGNOSTIC of the
    /// FDC. A read that the image records as a special read returns the
    /// recorded data and result. Any other read starts at the first sector
    /// after the index mark, whatever DL holds, and transfers the data field of
    /// each sector with a readable ID in recording order until BX bytes. Each
    /// field gives 128 bytes shifted left by the N of CH. ID and data CRC
    /// errors and deleted data marks do not end the read. The result reports
    /// them. The read ends at the last sector of the track, the EOT of the
    /// command.
    pub(in crate::bus) fn int1bh_fdd_read_diagnostic(
        &mut self,
        call: &FddCall,
        drive: usize,
    ) -> u8 {
        if !self.floppy.has_drive(drive) {
            return 0x60;
        }
        let ah = call.command;
        let head = (call.head ^ (call.device >> 2)) & 1;
        let field_length = Self::fdd_sector_size(call);
        let buffer_address = call.buffer_address;
        let Some(size) = Self::fdd_dma_length(call) else {
            return FDD_RESULT_DMA_BOUNDARY;
        };
        if ah & 0x10 != 0 {
            self.fdd_seek_cylinder[drive] = call.cylinder;
        }
        let encoding = Self::fdd_command_encoding(call);
        let track_index = usize::from(self.fdd_seek_cylinder[drive]) * 2 + usize::from(head);
        let special_slot = self.floppy.find_special_read_slot(
            drive,
            track_index,
            CMD_READ_DIAGNOSTIC,
            call.cylinder,
            call.head,
            call.record,
            call.size_code,
        );
        let slots = match special_slot {
            Some(slot) => vec![slot],
            None => self.fdd_readable_slots(call, drive, track_index),
        };
        if slots.is_empty() {
            return FDD_RESULT_MISSING_ADDRESS_MARK;
        }

        let mut id_crc_error = false;
        let mut data_crc_error = false;
        let mut control_mark = false;
        let mut offset = 0usize;
        for slot in slots {
            if offset == size {
                break;
            }
            let Some(defect) = self
                .floppy
                .sector_or_special_read(drive, track_index, slot)
                .map(D88Sector::defect)
            else {
                break;
            };
            if defect == SectorDefect::NoIdAddressMark {
                return FDD_RESULT_MISSING_ADDRESS_MARK;
            }
            if defect == SectorDefect::NoDataAddressMark {
                return FDD_RESULT_NO_DATA_ADDRESS_MARK;
            }
            let Some((sector, data)) = self.floppy.read_sector_at_index(
                drive,
                track_index,
                slot,
                &mut self.floppy_drives[drive],
            ) else {
                break;
            };
            let deleted_mark = sector.has_deleted_mark();
            id_crc_error |= defect == SectorDefect::IdCrcError;
            data_crc_error |= defect == SectorDefect::DataCrcError;
            control_mark |= deleted_mark;
            let length = field_length.min(size - offset);
            let field = data_field_read_bytes(data, deleted_mark, encoding, length).into_owned();
            for (index, &byte) in field.iter().enumerate() {
                self.write_mem_byte(buffer_address + (offset + index) as u32, byte);
            }
            offset += length;
        }
        if data_crc_error {
            FDD_RESULT_DATA_CRC_ERROR
        } else if id_crc_error {
            FDD_RESULT_ID_CRC_ERROR
        } else if offset < size {
            FDD_RESULT_END_OF_CYLINDER
        } else if control_mark {
            FDD_RESULT_CONTROL_MARK
        } else {
            0x00
        }
    }

    /// Returns the disk in a drive when it was recorded with the density of the
    /// device type in AL. A drive with 1.44 MB access also needs the access mode
    /// of the track.
    fn fdd_image(&self, call: &FddCall, drive: usize, track_index: usize) -> Option<&FloppyImage> {
        self.floppy.drive(drive).filter(|image| {
            recorded_density(image) == bios_media_density(call.device)
                && self
                    .floppy_access_mode(drive)
                    .is_none_or(|mode| mode == recorded_access_mode(image, track_index))
        })
    }

    /// Returns whether a sector has the recording mode of the call. Image
    /// formats do not keep the mode of 128-byte sectors reliably. Such a sector
    /// marked as MFM counts for both modes.
    fn fdd_mode_matches(call: &FddCall, sector: &D88Sector) -> bool {
        match Self::fdd_command_encoding(call) {
            TrackEncoding::Mfm => sector.recorded_in_mfm(),
            TrackEncoding::Fm => !sector.recorded_in_mfm() || sector.size_code == 0,
        }
    }

    /// Returns the slots of the sectors on a track whose ID field the call can
    /// read: the density, the recording mode and the ID address mark fit.
    fn fdd_readable_slots(&self, call: &FddCall, drive: usize, track_index: usize) -> Vec<usize> {
        let Some(image) = self.fdd_image(call, drive, track_index) else {
            return Vec::new();
        };
        (0..image.sector_count(track_index))
            .filter(|&slot| {
                image
                    .sector_at_index(track_index, slot)
                    .is_some_and(|sector| {
                        sector.defect() != SectorDefect::NoIdAddressMark
                            && Self::fdd_mode_matches(call, sector)
                    })
            })
            .collect()
    }

    /// Finds the sector at `position` near its track and returns its track
    /// index and slot, or `None` when the disk holds no such sector in the
    /// density and the recording mode of the call. A copy with a readable ID
    /// address mark wins over a copy without one.
    fn fdd_find_sector(
        &self,
        call: &FddCall,
        drive: usize,
        position: &FddSectorPosition,
    ) -> Option<(usize, usize)> {
        let image = self.fdd_image(call, drive, position.track_index)?;
        let (track_index, _) = image.find_readable_sector_slot_near_track_index(
            position.track_index,
            position.cylinder,
            position.head,
            position.record,
            position.size_code,
        )?;
        let copies = (0..image.sector_count(track_index)).filter_map(|slot| {
            let sector = image.sector_at_index(track_index, slot)?;
            let wanted = sector.cylinder == position.cylinder
                && sector.head == position.head
                && sector.record == position.record
                && sector.size_code == position.size_code
                && Self::fdd_mode_matches(call, sector);
            wanted.then_some((slot, sector.defect() == SectorDefect::NoIdAddressMark))
        });
        let (slot, _) = copies.min_by_key(|&(_, id_mark_missing)| id_mark_missing)?;
        Some((track_index, slot))
    }

    /// Reads the floppy sector at `position` and returns its defect and the
    /// data the read returns, or `None` when the call finds no such sector and
    /// the disk records no such special read. A sector with a defect that ends
    /// the read before its data field gives no data.
    fn fdd_read_sector(
        &mut self,
        call: &FddCall,
        drive: usize,
        position: &FddSectorPosition,
    ) -> Option<(SectorDefect, Vec<u8>)> {
        let (target, slot) = self.fdd_find_sector(call, drive, position).or_else(|| {
            self.floppy
                .find_special_read_slot(
                    drive,
                    position.track_index,
                    CMD_READ_DATA,
                    position.cylinder,
                    position.head,
                    position.record,
                    position.size_code,
                )
                .map(|slot| (position.track_index, slot))
        })?;
        let defect = self
            .floppy
            .sector_or_special_read(drive, target, slot)?
            .defect();
        if matches!(
            defect,
            SectorDefect::NoIdAddressMark
                | SectorDefect::IdCrcError
                | SectorDefect::NoDataAddressMark
        ) {
            return Some((defect, Vec::new()));
        }
        let (_, data) = self.floppy.read_sector_at_index(
            drive,
            target,
            slot,
            &mut self.floppy_drives[drive],
        )?;
        Some((defect, data.to_vec()))
    }

    /// Returns the INT 1Bh result of a read or write whose sector at
    /// `position` the call does not find.
    fn fdd_missing_sector_result(
        &self,
        call: &FddCall,
        drive: usize,
        position: &FddSectorPosition,
    ) -> u8 {
        if self
            .fdd_readable_slots(call, drive, position.track_index)
            .is_empty()
        {
            FDD_RESULT_MISSING_ADDRESS_MARK
        } else {
            FDD_RESULT_NO_DATA
        }
    }

    /// Returns the number of bytes in a sector of the size code in CH. The FDC
    /// counts the bytes of the size code 7 for each larger size code.
    fn fdd_sector_size(call: &FddCall) -> usize {
        128 << call.size_code.min(MAX_SIZE_CODE)
    }

    /// Returns the number of bytes of the DMA transfer of a call. A BX of zero
    /// transfers 64 KB. Returns `None` for a buffer that crosses a 64 KB
    /// boundary of the address space. The DMA controller cannot cross it.
    fn fdd_dma_length(call: &FddCall) -> Option<usize> {
        let last_byte = call.transfer_bytes.wrapping_sub(1);
        (call.buffer_address as u16)
            .checked_add(last_byte)
            .map(|_| usize::from(last_byte) + 1)
    }

    fn int1bh_hdd(&mut self, cpu: &mut impl Cpu, function: u8) {
        if self.machine_model.has_ide() {
            self.int1bh_ide(cpu, function);
        } else {
            self.int1bh_sasi(cpu, function);
        }
    }

    fn int1bh_sasi(&mut self, cpu: &mut impl Cpu, function: u8) {
        let ax = cpu.ax();
        let bx = cpu.bx();
        let cx = cpu.cx();
        let dx = cpu.dx();
        let bp = cpu.bp();

        let function_code = (ax >> 8) as u8;
        let drive_select = ax as u8;
        let drive_idx = device::sasi::drive_index(drive_select);

        let result_ah = match function {
            0x03 => {
                let current_lo = self.read_byte_direct(0x055C);
                let current_hi = self.read_byte_direct(0x055D);
                let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                let disk_equip = self.sasi.execute_init(current_equip);
                self.memory.write_byte(0x055C, disk_equip as u8);
                self.memory.write_byte(0x055D, (disk_equip >> 8) as u8);
                0x00
            }
            0x04 => match function_code {
                0x84 => {
                    let sense_result = self.sasi.execute_sense(drive_idx);
                    if sense_result >= 0x20 {
                        sense_result
                    } else {
                        if let Some(geometry) = self.sasi.drive_geometry(drive_idx) {
                            cpu.set_bx(geometry.sector_size);
                            cpu.set_cx(geometry.cylinders.saturating_sub(1));
                            let dx_value = ((u16::from(geometry.heads)) << 8)
                                | u16::from(geometry.sectors_per_track);
                            cpu.set_dx(dx_value);
                        }
                        sense_result
                    }
                }
                _ => self.sasi.execute_sense(drive_idx),
            },
            0x05 => {
                let xfer = device::sasi::transfer_size(bx);
                let geometry = self.sasi.drive_geometry(drive_idx);
                let pos = geometry
                    .map(|g| device::sasi::sector_position(drive_select, cx, dx, &g))
                    .unwrap_or(0);
                let addr = self.hle_linear_address(cpu, SegmentRegister::ES, u32::from(bp));
                self.hle_sasi_write_from_memory(drive_idx, xfer, pos, addr)
            }
            0x06 => {
                let xfer = device::sasi::transfer_size(bx);
                let geometry = self.sasi.drive_geometry(drive_idx);
                let pos = geometry
                    .map(|g| device::sasi::sector_position(drive_select, cx, dx, &g))
                    .unwrap_or(0);
                let addr = self.hle_linear_address(cpu, SegmentRegister::ES, u32::from(bp));
                self.hle_sasi_read_to_memory(drive_idx, xfer, pos, addr)
            }
            0x07 | 0x0F => 0x00,
            0x0D => {
                let geometry = self.sasi.drive_geometry(drive_idx);
                let pos = geometry
                    .map(|g| device::sasi::sector_position(drive_select, cx, dx, &g))
                    .unwrap_or(0);
                self.sasi.execute_format(drive_idx, pos)
            }
            0x0E => {
                let mode_set_result = self.sasi.execute_mode_set(drive_idx);
                if mode_set_result == 0x00 {
                    self.apply_sasi_mode_set(drive_idx, function_code);
                }
                mode_set_result
            }
            0x01 => 0x00,
            _ => 0x40,
        };

        self.write_result_ah_cf(cpu, result_ah);
    }

    fn int1bh_ide(&mut self, cpu: &mut impl Cpu, function: u8) {
        let ax = cpu.ax();
        let bx = cpu.bx();
        let cx = cpu.cx();
        let dx = cpu.dx();
        let bp = cpu.bp();

        let function_code = (ax >> 8) as u8;
        let drive_select = ax as u8;
        let drive_idx = device::ide::drive_index(drive_select);
        // In compatibility mode the CD-ROM is always at unit 1 (DA/UA=0x81).
        // If unit 1 has no HDD but a CD-ROM is present, treat it as the CD-ROM unit.
        let is_cdrom_unit = drive_idx == 1 && self.ide.has_cdrom() && !self.ide.has_hdd(1);

        // IDE-specific extensions use the full unmasked function code.
        let result_ah = match function_code {
            0xD0 => self.ide.execute_check_power_mode(drive_idx),
            0xE0 => self.ide.execute_motor_on(drive_idx),
            0xF0 => self.ide.execute_motor_off(drive_idx),
            _ => match function {
                0x03 => {
                    let current_lo = self.read_byte_direct(0x055C);
                    let current_hi = self.read_byte_direct(0x055D);
                    let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                    let disk_equip = self.ide.execute_init(current_equip);
                    self.memory.write_byte(0x055C, disk_equip as u8);
                    self.memory.write_byte(0x055D, (disk_equip >> 8) as u8);
                    0x00
                }
                0x04 => match function_code {
                    0x84 => {
                        if is_cdrom_unit {
                            self.ide.execute_cdrom_sense()
                        } else {
                            let sense_result = self.ide.execute_sense(drive_idx);
                            if sense_result >= 0x20 {
                                sense_result
                            } else {
                                if let Some(geometry) = self.ide.bios_geometry(drive_idx) {
                                    cpu.set_bx(geometry.sector_size);
                                    cpu.set_cx(geometry.cylinders.saturating_sub(1));
                                    let dx_value = ((u16::from(geometry.heads)) << 8)
                                        | u16::from(geometry.sectors_per_track);
                                    cpu.set_dx(dx_value);
                                }
                                sense_result
                            }
                        }
                    }
                    _ => {
                        if is_cdrom_unit {
                            self.ide.execute_cdrom_sense()
                        } else {
                            self.ide.execute_sense(drive_idx)
                        }
                    }
                },
                0x05 => {
                    let xfer = device::ide::transfer_size(bx);
                    let geometry = self.ide.bios_geometry(drive_idx);
                    let pos = geometry
                        .map(|g| device::ide::sector_position(drive_select, cx, dx, &g))
                        .unwrap_or(0);
                    let addr = self.hle_linear_address(cpu, SegmentRegister::ES, u32::from(bp));
                    self.hle_ide_write_from_memory(drive_idx, xfer, pos, addr)
                }
                0x06 => {
                    let xfer = device::ide::transfer_size(bx);
                    let geometry = self.ide.bios_geometry(drive_idx);
                    let pos = geometry
                        .map(|g| device::ide::sector_position(drive_select, cx, dx, &g))
                        .unwrap_or(0);
                    let addr = self.hle_linear_address(cpu, SegmentRegister::ES, u32::from(bp));
                    self.hle_ide_read_to_memory(drive_idx, xfer, pos, addr)
                }
                0x07 | 0x0F => 0x00,
                0x0D => {
                    let geometry = self.ide.bios_geometry(drive_idx);
                    let pos = geometry
                        .map(|g| device::ide::sector_position(drive_select, cx, dx, &g))
                        .unwrap_or(0);
                    self.ide.execute_format(drive_idx, pos)
                }
                0x0E => self.ide.execute_mode_set(drive_idx),
                0x01 => 0x00,
                _ => 0x40,
            },
        };

        self.write_result_ah_cf(cpu, result_ah);
    }
}
