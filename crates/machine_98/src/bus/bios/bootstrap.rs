//! Bootstrap entry point invoked from the master HLE dispatcher.

use common::{Cpu, MachineModel};
use device::floppy::D88MediaType;

use super::{
    super::{
        BootDevice, Pc9801Bus,
        dos_adapter::{DosDiskIo, DosMemoryAccess},
    },
    boot_sector_has_signature,
    disk::{SLAVE_PIC_MASK_FDC_1MB, SLAVE_PIC_MASK_FDC_640K},
    iret_stack_base,
};
use crate::TraceSink;

/// Segment of the BIOS code in the HLE ROM.
const BIOS_CODE_SEGMENT: u16 = 0xFD80;

/// ROM offset of the BIOS code region and its metadata header.
const BIOS_CODE_OFFSET: usize = 0x15800;

/// Sectors per track of a 1.44 MB disk.
const SECTORS_PER_TRACK_1440K: usize = 18;

/// Size code of the 512-byte sectors of a 1.44 MB disk.
const SECTOR_SIZE_CODE_1440K: u8 = 2;

/// Metadata header slot with the offset of the ROM entry that far-calls the
/// IPL at 1FC0:0000. When the IPL returns, the entry shows the system disk
/// message and halts.
const IPL_CALL_HEADER_SLOT: usize = 8;

/// FLAGS of the IPL call entry: IF and the reserved bit 1.
const IPL_CALL_FLAGS: u16 = 0x0202;

impl<T: TraceSink> Pc9801Bus<T> {
    /// Boots the disk in a floppy drive and returns whether it boots. The
    /// models with dual mode drives return to the 1 MB interface after a disk
    /// that does not boot.
    fn try_boot_fdd(&mut self, cpu: &mut impl Cpu, drive: usize) -> bool {
        if !self.floppy.has_drive(drive) {
            return false;
        }
        let boots = self.try_boot_floppy_disk(cpu, drive);
        if !boots {
            self.select_default_floppy_interface();
        }
        boots
    }

    /// Selects the 1 MB interface and the 1 MB access mode of dual mode drives.
    fn select_default_floppy_interface(&mut self) {
        if !self.machine_model.has_dual_mode_floppy_drives() {
            return;
        }
        self.select_floppy_interface(true);
        for drive in 0..2 {
            self.select_bios_access_mode(0x90, drive);
        }
    }

    /// Selects the interface of the disk in a floppy drive and starts its boot
    /// sector. Returns whether the disk boots.
    fn try_boot_floppy_disk(&mut self, cpu: &mut impl Cpu, drive: usize) -> bool {
        let is_2hd = self
            .floppy
            .drive(drive)
            .is_some_and(|d| d.media_type == D88MediaType::Disk2HD);
        self.select_floppy_interface(is_2hd);
        let Some(n) = self.floppy.boot_sector_size_code(drive) else {
            return false;
        };

        // Load the entire IPL block, not a single sector.
        let total_bytes: usize = if is_2hd { 0x400 } else { 0x200 };
        let sector_size: usize = 128usize << usize::from(n);
        let mut boot_data: Vec<u8> = Vec::with_capacity(total_bytes);
        let mut sector_record: u8 = 1;
        while boot_data.len() < total_bytes {
            let Some(sector) = self
                .floppy
                .read_sector_data(drive, 0, 0, 0, sector_record, n)
            else {
                break;
            };
            let take = (total_bytes - boot_data.len()).min(sector.len());
            boot_data.extend_from_slice(&sector[..take]);
            if take < sector.len() || sector_record == u8::MAX {
                break;
            }
            sector_record += 1;
        }

        if boot_data.len() < sector_size {
            return false;
        }

        let device_type = if !is_2hd {
            0x70
        } else if self.boots_as_1440k(drive) {
            0x30
        } else {
            0x90
        };
        self.select_bios_access_mode(device_type, drive);
        self.try_boot_from_data(cpu, &boot_data, device_type | drive as u8)
    }

    /// Returns whether the BIOS boots the 2HD disk in a drive as a 1.44 MB
    /// disk. The PC-9801F has no 1.44 MB access.
    fn boots_as_1440k(&self, drive: usize) -> bool {
        match self.machine_model {
            MachineModel::PC9801F => false,
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => self.floppy.drive(drive).is_some_and(|image| {
                image.sector_count(0) == SECTORS_PER_TRACK_1440K
                    && (0..SECTORS_PER_TRACK_1440K).all(|slot| {
                        image
                            .sector_at_index(0, slot)
                            .is_some_and(|sector| sector.size_code == SECTOR_SIZE_CODE_1440K)
                    })
            }),
        }
    }

    /// Selects the 1 MB or the 640 KB interface of the floppy drives for the
    /// disk in a drive. Port BEh of the models with dual mode drives takes the
    /// mode. The equipment word lists the drives of the selected interface, and
    /// the slave PIC takes only the interrupt of its FDC. The PC-9801F keeps its
    /// interrupt mask.
    fn select_floppy_interface(&mut self, is_2hd: bool) {
        self.select_floppy_interface_mode(is_2hd);
        let equipped = self.floppy.fdc_1mb().state.drive_equipped & 0x0F;
        let (unmasked, masked) = if is_2hd {
            self.memory.state.ram[0x055C] |= equipped;
            self.memory.state.ram[0x055D] &= !(equipped << 4);
            (SLAVE_PIC_MASK_FDC_1MB, SLAVE_PIC_MASK_FDC_640K)
        } else {
            self.memory.state.ram[0x055C] &= !equipped;
            self.memory.state.ram[0x055D] |= equipped << 4;
            (SLAVE_PIC_MASK_FDC_640K, SLAVE_PIC_MASK_FDC_1MB)
        };
        match self.machine_model {
            MachineModel::PC9801F => {}
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => {
                let mask = &mut self.pic.state.chips[1].imr;
                *mask = (*mask & !unmasked) | masked;
                self.pic.invalidate_irq_cache();
            }
        }
    }

    /// Starts the boot sector of a device and returns whether it holds data.
    fn try_boot_from_data(
        &mut self,
        cpu: &mut impl Cpu,
        boot_data: &[u8],
        boot_device: u8,
    ) -> bool {
        if !boot_data.iter().any(|&b| b != 0) {
            return false;
        }
        for (i, &byte) in boot_data.iter().enumerate() {
            self.memory.write_byte(0x1FC00 + i as u32, byte);
        }
        self.memory.state.ram[0x0584] = boot_device;
        let ipl_call_offset = u16::from_le_bytes([
            self.memory
                .rom_byte(BIOS_CODE_OFFSET + IPL_CALL_HEADER_SLOT),
            self.memory
                .rom_byte(BIOS_CODE_OFFSET + IPL_CALL_HEADER_SLOT + 1),
        ]);
        let iret_base = iret_stack_base(cpu);
        self.write_mem_word(iret_base, ipl_call_offset);
        self.write_mem_word(iret_base + 2, BIOS_CODE_SEGMENT);
        self.write_mem_word(iret_base + 4, IPL_CALL_FLAGS);
        true
    }

    pub(super) fn hle_bootstrap(&mut self, cpu: &mut impl Cpu) {
        // The HLE dispatch uses IRET to transfer control to the ROM entry
        // that far-calls the boot sector. We rewrite the IRET frame (6 bytes:
        // IP, CS, FLAGS) at the current SP to redirect execution. SP is left
        // at its current value (set to 0x7C00 by the ITF entry stub). After
        // IRET, SP becomes SP+6.
        //
        // The stack must NOT be placed near 0x0600 because boot sectors
        // commonly load program data to segment 0060:0000 (linear 0x0600),
        // which would overwrite return addresses on the stack.

        self.receive_power_on_scan_codes();

        // Initialize SASI drives before boot attempt (equivalent of INT 1Bh AH=03).
        for hdd in 0..2usize {
            if self.sasi.drive_geometry(hdd).is_some() {
                let current_lo = self.memory.state.ram[0x055C];
                let current_hi = self.memory.state.ram[0x055D];
                let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                let disk_equip = self.sasi.execute_init(current_equip);
                self.memory.state.ram[0x055C] = disk_equip as u8;
                self.memory.state.ram[0x055D] = (disk_equip >> 8) as u8;
                break;
            }
        }

        // Initialize IDE drives before boot attempt (equivalent of INT 1Bh AH=03).
        for hdd in 0..2usize {
            if self.ide.drive_geometry(hdd).is_some() {
                let current_lo = self.memory.state.ram[0x055C];
                let current_hi = self.memory.state.ram[0x055D];
                let current_equip = u16::from(current_lo) | (u16::from(current_hi) << 8);
                let disk_equip = self.ide.execute_init(current_equip);
                self.memory.state.ram[0x055C] = disk_equip as u8;
                self.memory.state.ram[0x055D] = (disk_equip >> 8) as u8;
                break;
            }
        }
        self.ide.apply_bios_translation();

        // Set IDE device connection flags and BIOS work area.
        if self.machine_model.has_ide() {
            let hdd_flags = self.ide.compute_connection_flags();
            // 0x05BA: HDD-only connection flags (compatibility mode - no CD-ROM bit).
            self.memory.state.ram[0x05BA] = hdd_flags;
            // 0x05BB: same HDD-only backup used by the WinNT4.0 workaround.
            self.memory.state.ram[0x05BB] = hdd_flags;
            // 0x0457: IDE drive capacity (1).
            // Ref: undoc98 `memsys.txt`
            self.memory.state.ram[0x0457] = self.ide.bios_capacity_byte();
            // 0x05B0: IDE HDD capacity type ("IDE drive capacity (2)").
            // Ref: undoc98 `memsys.txt`
            self.memory.state.ram[0x05B0] = 0xFF;
            // ROM 0xF8E80+0x10 (offset 0x10E90): all connected device bits including CD-ROM.
            // Bit 2 set when CD-ROM present on channel 1 master - read by NECCD.SYS to detect the drive.
            let all_device_flags = hdd_flags | if self.ide.has_cdrom() { 0x04 } else { 0x00 };
            self.memory.set_rom_byte(0x10E90, all_device_flags);
            // ROM 0xF8E80+0x11 (offset 0x10E91): clear bit 7 for 17KB NECCDD.SYS compatibility.
            let flags_byte = self.memory.rom_byte(0x10E91);
            self.memory.set_rom_byte(0x10E91, flags_byte & !0x80);
        }

        // Install IDE expansion ROM's IRQ 9 handler and presence markers.
        // The real BIOS scans expansion ROMs and calls their init code.
        // Our ide.rom's init entry installs the IRQ handler at D800:007F
        // and sets ROM presence markers at 0x04B0/0x04B8.
        if self.ide.rom_installed() {
            // IVT[0x11] = D800:007F (IDE IRQ 9 handler in expansion ROM)
            self.memory.state.ram[0x0044] = 0x7F; // offset low
            self.memory.state.ram[0x0045] = 0x00; // offset high
            self.memory.state.ram[0x0046] = 0x00; // segment low (D800)
            self.memory.state.ram[0x0047] = 0xD8; // segment high
            // ROM presence markers (segment >> 8)
            self.memory.state.ram[0x04B0] = 0xD8;
            self.memory.state.ram[0x04B8] = 0xD8;
            // DISK_PRM0/DISK_PRM1 = D800:0100/D800:0108 (drive parameter tables).
            // Ref: undoc98 `memsys.txt`
            for (drive, pointer) in [0x05E8usize, 0x05EC].into_iter().enumerate() {
                let offset =
                    device::ide::PARAMETER_TABLE_OFFSET + drive * device::ide::PARAMETER_TABLE_SIZE;
                self.memory.state.ram[pointer] = offset as u8;
                self.memory.state.ram[pointer + 1] = (offset >> 8) as u8;
                self.memory.state.ram[pointer + 2] = 0x00;
                self.memory.state.ram[pointer + 3] = 0xD8;
            }
            // Unmask IRQ 9 (slave PIC IR1) so IDE/ATAPI interrupts can fire.
            self.pic.state.chips[1].imr &= !0x02;
            self.pic.invalidate_irq_cache();
        }

        // Boot device selection.
        self.select_default_floppy_interface();
        match self.boot_device {
            BootDevice::Auto => {
                // FDD 0-1 -> CD-ROM (IDE only) -> SASI HDD 0-1 -> IDE HDD 0-1.
                for drive in 0..4usize {
                    if self.try_boot_fdd(cpu, drive) {
                        return;
                    }
                }
                if self.machine_model.has_ide()
                    && let Some(boot_data) = self.ide.read_cdrom_boot_sector()
                    && boot_sector_has_signature(&boot_data)
                    && self.try_boot_from_data(cpu, &boot_data, 0x82)
                {
                    let lo = self.memory.state.ram[0x055C];
                    let hi = self.memory.state.ram[0x055D];
                    let disk_equip = u16::from(lo) | (u16::from(hi) << 8) | 0x0400;
                    self.memory.state.ram[0x055C] = disk_equip as u8;
                    self.memory.state.ram[0x055D] = (disk_equip >> 8) as u8;
                    return;
                }
                for hdd in 0..2usize {
                    if let Some(data) = self.sasi.read_boot_sector(hdd)
                        && self.try_boot_from_data(cpu, &data, 0x80 | hdd as u8)
                    {
                        return;
                    }
                }
                for hdd in 0..2usize {
                    if let Some(data) = self.ide.read_boot_sector(hdd)
                        && self.try_boot_from_data(cpu, &data, 0x80 | hdd as u8)
                    {
                        return;
                    }
                }
            }
            BootDevice::Fdd1 => {
                if self.try_boot_fdd(cpu, 0) {
                    return;
                }
            }
            BootDevice::Fdd2 => {
                if self.try_boot_fdd(cpu, 1) {
                    return;
                }
            }
            BootDevice::Hdd1 => {
                if let Some(data) = self.sasi.read_boot_sector(0)
                    && self.try_boot_from_data(cpu, &data, 0x80)
                {
                    return;
                }
                if let Some(data) = self.ide.read_boot_sector(0)
                    && self.try_boot_from_data(cpu, &data, 0x80)
                {
                    return;
                }
            }
            BootDevice::Hdd2 => {
                if let Some(data) = self.sasi.read_boot_sector(1)
                    && self.try_boot_from_data(cpu, &data, 0x81)
                {
                    return;
                }
                if let Some(data) = self.ide.read_boot_sector(1)
                    && self.try_boot_from_data(cpu, &data, 0x81)
                {
                    return;
                }
            }
            BootDevice::Dos => {}
        }

        // No bootable device found (or Dos selected): activate NEETAN DOS HLE.
        let floppy_equipment =
            self.memory.state.ram[0x055C] & 0x0F | self.memory.state.ram[0x055D] & 0xF0;
        if self.machine_model == MachineModel::PC9801F && floppy_equipment == 0 {
            self.select_floppy_interface(true);
        }
        let mut neetan_dos = dos::NeetanDos::new(dos::DosPlatform::pc98(self.dos_version));
        neetan_dos.set_host_date_time_source(self.host_date_time_source.clone());
        neetan_dos.set_ems_enabled(self.ems_enabled);
        neetan_dos.set_xms_enabled(self.xms_enabled);
        neetan_dos.set_xms_32_enabled(self.xms_32_enabled);
        neetan_dos.set_xms_hmamin_kb(self.xms_hmamin_kb);

        self.trace_call(
            common::trace_id::provider::NEETAN_DOS,
            common::TraceCallInterface::Named(common::trace_id::interface::BOOT),
            None,
            None,
            common::TraceCallPhase::Enter,
            None,
        );
        {
            let access_page = self.access_page_index();
            let mut mem_access = DosMemoryAccess::new(
                &mut self.memory,
                access_page,
                self.b_bank_ems,
                self.vram_ems_bank,
            );
            let mut disk_io = DosDiskIo {
                floppy: &mut self.floppy,
                sasi: &mut self.sasi,
                ide: &mut self.ide,
                machine_model: self.machine_model,
                current_cycle: self.current_cycle,
            };
            neetan_dos.boot(&mut mem_access, &mut disk_io);
        }
        self.trace_call(
            common::trace_id::provider::NEETAN_DOS,
            common::TraceCallInterface::Named(common::trace_id::interface::BOOT),
            None,
            None,
            common::TraceCallPhase::Exit,
            None,
        );

        // Enable GDC hardware cursor for HLE DOS.
        self.gdc_master.state.cursor_display = true;

        // Redirect IRET to the DOS boot entry. This is normally COMMAND.COM at
        // PSP:0100h, but CONFIG.SYS native drivers may install an init
        // trampoline that transfers to COMMAND.COM after driver INIT completes.
        let entry = neetan_dos.boot_entry_point();
        self.dos = Some(neetan_dos);
        let iret_base = iret_stack_base(cpu);
        self.write_mem_word(iret_base, entry.offset);
        self.write_mem_word(iret_base + 2, entry.segment);
        self.write_mem_word(iret_base + 4, entry.flags);
    }
}
