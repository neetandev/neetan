//! INT 1Bh disk service (FDD + SASI HDD + IDE HDD).

use common::{Cpu, SegmentRegister};
use device::{
    floppy_drive::TrackEncoding,
    upd765a_fdc::{ST3_READY, ST3_TWO_SIDE, ST3_WRITE_PROTECT},
};

use super::{
    super::{Pc9801Bus, fdc_execution::BIOS_FLAG},
    FLAGS_CARRY,
    floppy_transfer::FDD_RESULT_NOT_READY,
};
use crate::{TraceSink, memory::FORMAT_TABLE_1440K};

/// INT 1Bh floppy result of a sector whose ID field has a CRC error.
pub(super) const FDD_RESULT_ID_CRC_ERROR: u8 = 0xA0;

/// INT 1Bh floppy result of a sector whose data field has a CRC error.
pub(super) const FDD_RESULT_DATA_CRC_ERROR: u8 = 0xB0;

/// INT 1Bh floppy result of a track with readable ID fields that has no sector
/// of the requested C/H/R/N.
pub(super) const FDD_RESULT_NO_DATA: u8 = 0xC0;

/// INT 1Bh floppy result of a track without a readable ID address mark.
pub(super) const FDD_RESULT_MISSING_ADDRESS_MARK: u8 = 0xE0;

/// INT 1Bh floppy result of a sector without a data address mark.
pub(super) const FDD_RESULT_NO_DATA_ADDRESS_MARK: u8 = 0xF0;

/// INT 1Bh floppy result of a read that met a deleted data address mark.
pub(super) const FDD_RESULT_CONTROL_MARK: u8 = 0x10;

/// INT 1Bh floppy result of a transfer that runs past the last sector of the
/// track.
pub(super) const FDD_RESULT_END_OF_CYLINDER: u8 = 0x30;

/// INT 1Bh floppy result of a buffer that crosses a 64 KB boundary of the
/// address space.
pub(super) const FDD_RESULT_DMA_BOUNDARY: u8 = 0x20;

/// INT 1Bh floppy result of a call that the BIOS rejects before any disk
/// access.
pub(super) const FDD_RESULT_EQUIPMENT_CHECK: u8 = 0x40;

/// Slave PIC mask bit of IRQ 10, the interrupt of the 640 KB FDC.
pub(super) const SLAVE_PIC_MASK_FDC_640K: u8 = 0x04;

/// Slave PIC mask bit of IRQ 11, the interrupt of the 1 MB FDC.
pub(super) const SLAVE_PIC_MASK_FDC_1MB: u8 = 0x08;

/// Work area address of the far pointer to the 640 KB format tables.
pub(in crate::bus) const F2DD_POINTER: usize = 0x05CC;

/// Work area address of the far pointer to the 1 MB format tables.
pub(in crate::bus) const F2HD_POINTER: usize = 0x05F8;

/// Work area address of the 640 KB drive modes in the 1 MB interface mode.
pub(in crate::bus) const F2HD_MODE: usize = 0x0493;

/// Work area address of the 640 KB drive modes in the 640 KB interface mode.
pub(in crate::bus) const F2DD_MODE: usize = 0x05CA;

/// BIOS flag of the attention interrupts in the 640 KB interface mode.
pub(super) const BIOS_FLAG_ATTENTION_INTERRUPT: u8 = 0x04;

/// INT 1Bh sense bit of a drive in the mode for two sides.
const SENSE_TWO_SIDES: u8 = 0x01;

/// INT 1Bh sense bit of a disk with write protection.
const SENSE_WRITE_PROTECTED: u8 = 0x10;

/// INT 1Bh sense bit of device type 70h without attention interrupts.
const SENSE_NO_ATTENTION: u8 = 0x02;

/// INT 1Bh sense bit of a 640 KB drive in the mode for 80 cylinders.
const SENSE_80_CYLINDERS: u8 = 0x04;

/// Bytes of the format table entries of one size code.
const FORMAT_TABLE_SIZE_CODE_STRIDE: u16 = 8;

/// Offset of the FM entry in the format table entries of a size code.
const FORMAT_TABLE_FM_ENTRY: u16 = 4;

/// Offset of the last sector of a read or write in a format table entry.
pub(super) const FORMAT_TABLE_END_OF_TRACK: u16 = 0;

/// Offset of the gap 3 of a read or write in a format table entry.
pub(super) const FORMAT_TABLE_GAP3: u16 = 1;

/// Offset of the sector count of a format in a format table entry.
pub(super) const FORMAT_TABLE_FORMAT_SECTORS: u16 = 2;

/// Offset of the gap 3 of a format in a format table entry.
pub(super) const FORMAT_TABLE_FORMAT_GAP3: u16 = 3;

impl<T: TraceSink> Pc9801Bus<T> {
    /// Runs INT 1Bh. The carry flag of the CPU tells the ROM stub whether the
    /// call continues in steps.
    pub(super) fn hle_int1bh(&mut self, cpu: &mut impl Cpu) {
        cpu.set_flags(cpu.flags() & !FLAGS_CARRY);
        let function = cpu.ah() & 0x0F;
        let da = cpu.al();
        let devtype = da & 0xF0;

        match devtype {
            // SASI/IDE: DA high nibble 0x80 or 0x00.
            0x80 | 0x00 => self.int1bh_hdd(cpu, function),
            // FDD: all known DA high nibbles for 1MB, 640KB, and 320KB FDCs.
            0x90 | 0x10 | 0x30 | 0xB0 | 0x70 | 0xF0 | 0x50 => self.int1bh_fdd(cpu),
            _ => self.write_result_ah_cf(cpu, 0x40),
        }
    }

    /// Starts an INT 1Bh floppy call. The call runs in steps on the FDC unless
    /// the BIOS rejects it.
    fn int1bh_fdd(&mut self, cpu: &mut impl Cpu) {
        if self.fdd_call_rejected(cpu.al()) {
            self.write_result_ah_cf(cpu, FDD_RESULT_EQUIPMENT_CHECK);
        } else {
            Self::request_floppy_steps(cpu);
        }
    }

    /// Returns whether the BIOS rejects every call for a device type. The BIOS
    /// of the models with dual mode drives accepts only the device types of the
    /// active interface. A masked interrupt of the FDC rejects the call where
    /// the BIOS of the model checks it. The PC-9801F has drives for the device
    /// types 50h, 70h and 90h.
    pub(super) fn fdd_call_rejected(&self, device: u8) -> bool {
        if !self.machine_model.has_dual_mode_floppy_drives() {
            return !matches!(device & 0xF0, 0x50 | 0x70 | 0x90);
        }
        let interface_is_1mb = self.floppy.port_exc_is_1mb();
        let interface_is_active = match device & 0xF0 {
            0x10 | 0x30 | 0x90 | 0xB0 => interface_is_1mb,
            0x70 | 0xF0 => !interface_is_1mb,
            _ => return true,
        };
        !interface_is_active
            || self.floppy_interrupt_is_required(device) && self.floppy_interrupt_is_masked(device)
    }

    /// Returns the work area address of the 640 KB drive modes of the interface
    /// that a device type uses. Device types 30h and B0h need 1.44 MB drives.
    pub(super) fn fdd_mode_address(&self, device: u8) -> Option<usize> {
        match device & 0xF0 {
            0x10 | 0x90 => Some(F2HD_MODE),
            0x30 | 0xB0 if self.machine_model.has_1440k_floppy_drives() => Some(F2HD_MODE),
            0x50 | 0x70 | 0xF0 => Some(F2DD_MODE),
            _ => None,
        }
    }

    /// Stores the drive modes of the INT 1Bh functions 0Eh and 8Eh. The low
    /// nibble of `al` holds one bit per unit. 0Eh sets the modes for two sides
    /// and 8Eh sets the modes for 80 cylinders. The next call of each unit
    /// starts with a recalibration. The separate 640 KB drives of the PC-9801F
    /// need none.
    pub(super) fn set_fdd_operation_mode(&mut self, ah: u8, al: u8) {
        let Some(address) = self.fdd_mode_address(al) else {
            return;
        };
        if self.machine_model.has_dual_mode_floppy_drives() || address == F2HD_MODE {
            self.request_floppy_recalibration(al);
        }
        let mode = &mut self.memory.state.ram[address];
        *mode = if ah & 0x80 != 0 {
            *mode & 0x0F | al << 4
        } else {
            *mode & 0xF0 | al & 0x0F
        };
    }

    /// Returns the INT 1Bh result of a sense with the command and the device
    /// type of the call. `status` is the ST3 of the drive.
    pub(super) fn fdd_sense_result(&self, command: u8, device: u8, status: u8) -> u8 {
        let capabilities = self.fdd_sense_capabilities(command, device);
        if status & ST3_READY == 0 {
            return FDD_RESULT_NOT_READY | capabilities;
        }
        let protection = if status & ST3_WRITE_PROTECT != 0 {
            SENSE_WRITE_PROTECTED
        } else {
            0x00
        };
        protection | self.fdd_sense_mode(device, status) | capabilities
    }

    /// Returns the mode bits of the INT 1Bh sense of a ready drive. Bit 0
    /// reports the two side signal of ST3. The 640 KB device types take it from
    /// the work area, together with the mode for 80 cylinders in bit 2. Bit 1
    /// reports disabled attention interrupts of the 640 KB interface.
    fn fdd_sense_mode(&self, device: u8, status: u8) -> u8 {
        let mode_address = match (device & 0xF0, self.fdd_mode_address(device)) {
            (0x10 | 0x50 | 0x70, Some(address)) => address,
            _ if status & ST3_TWO_SIDE != 0 => return SENSE_TWO_SIDES,
            _ => return 0x00,
        };
        let ram = &self.memory.state.ram;
        let attention_enabled = self.machine_model.has_dual_mode_floppy_drives()
            && ram[BIOS_FLAG] & BIOS_FLAG_ATTENTION_INTERRUPT != 0;
        let attention = if mode_address == F2DD_MODE && !attention_enabled {
            SENSE_NO_ATTENTION
        } else {
            0
        };
        let mode = ram[mode_address] >> (device & 0x03);
        let sides = if mode & 0x01 != 0 { SENSE_TWO_SIDES } else { 0 };
        let cylinders = if mode & 0x10 != 0 && device & 0xF0 != 0x50 {
            SENSE_80_CYLINDERS
        } else {
            0
        };
        sides | cylinders | attention
    }

    /// Returns the drive capability bits of the INT 1Bh sense (04h).
    /// The bits are independent of the disk. 84h and C4h report a drive for
    /// 1 MB and 640 KB disks in bit 3. C4h reports a drive with 1.44 MB access
    /// in bit 2 for the device types of the 1 MB interface.
    pub(super) fn fdd_sense_capabilities(&self, command: u8, device: u8) -> u8 {
        let equipped = self.floppy.fdc_1mb().state.drive_equipped & (1 << (device & 0x03)) != 0;
        let device_uses_1mb_interface = matches!(device & 0xF0, 0x10 | 0x30 | 0x90 | 0xB0);
        if !self.machine_model.has_dual_mode_floppy_drives() || !equipped || command & 0x8F != 0x84
        {
            return 0x00;
        }
        if command & 0x40 != 0
            && device_uses_1mb_interface
            && self.machine_model.has_1440k_floppy_drives()
        {
            0x0C
        } else {
            0x08
        }
    }

    /// Returns the byte at `field` of a format table entry. The device type and
    /// the drive in AL, the size code in CH and the recording mode in AH select
    /// the entry. Far pointers in the work area locate the tables of 1 MB and
    /// 640 KB. The 1.44 MB table has no pointer. The 320 KB drive has the sector
    /// counts of the 640 KB table.
    pub(super) fn fdd_format_table_byte(
        &mut self,
        command: u8,
        device: u8,
        size_code: u8,
        field: u16,
    ) -> u8 {
        let mode_entry = match Self::fdd_command_encoding(command, device) {
            TrackEncoding::Mfm => 0,
            TrackEncoding::Fm => FORMAT_TABLE_FM_ENTRY,
        };
        let entry = u16::from(size_code) * FORMAT_TABLE_SIZE_CODE_STRIDE + mode_entry + field;
        let pointer = match device & 0xF0 {
            0x30 | 0xB0 => {
                return FORMAT_TABLE_1440K
                    .get(usize::from(entry))
                    .copied()
                    .unwrap_or(0);
            }
            0x10 | 0x50 | 0x70 => F2DD_POINTER,
            _ => F2HD_POINTER,
        };
        let offset = self
            .ram_read_u16(pointer)
            .wrapping_add(u16::from(device & 0x03) * 2);
        let base = u32::from(self.ram_read_u16(pointer + 2)) << 4;
        let table = self.read_mem_word(base + u32::from(offset));
        self.read_mem_byte(base + u32::from(table.wrapping_add(entry)))
    }

    /// Returns the recording mode in the MF bit of AH. The calls of the 320 KB
    /// drive have no MF bit. The drive records in MFM.
    fn fdd_command_encoding(command: u8, device: u8) -> TrackEncoding {
        if command & 0x40 != 0 || device & 0xF0 == 0x50 {
            TrackEncoding::Mfm
        } else {
            TrackEncoding::Fm
        }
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
