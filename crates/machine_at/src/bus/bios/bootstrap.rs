//! HLE bootstrap: loads and enters the boot sector.
//!
//! Reached through pseudo-vector 0xF2 and through INT 19h. The boot order
//! comes from the CMOS boot sequence bit. The stub ROM reads the boot sector of
//! a floppy through INT 13h and traps with the result. The sector of a hard
//! disk comes through direct device access. On success the IRET frame of the
//! trapping stub is rewritten so its IRET enters the boot sector at 0000:7C00.

use common::{Cpu, TraceSink, warn};

use super::{AtBus, iret_stack_base};

/// Physical load address of the boot sector.
const BOOT_SECTOR_ADDRESS: u32 = 0x7C00;
/// Boot sector size in bytes.
const BOOT_SECTOR_SIZE: usize = 512;
/// DL value handed to the boot sector for the first floppy drive.
const BOOT_DRIVE_FLOPPY: u8 = 0x00;
/// DL value handed to the boot sector for the first hard disk.
const BOOT_DRIVE_HDD: u8 = 0x80;
/// CMOS register holding the AMI miscellaneous flags.
const CMOS_AMI_MISC_FLAGS: usize = 0x2D;
/// AMI miscellaneous flag bit 5: boot A: then C: when set.
const CMOS_BOOT_FLOPPY_FIRST: u8 = 0x20;
/// FLAGS word for the boot sector entry: IF set plus the reserved bit.
const BOOT_ENTRY_FLAGS: u16 = 0x0202;
/// FLAGS word for the halt loop entry: interrupts stay disabled.
const HALT_ENTRY_FLAGS: u16 = 0x0002;
/// MBR boot signature offset within the boot sector.
const BOOT_SIGNATURE_OFFSET: usize = 510;
/// Text VRAM base of the mode 03h screen.
const TEXT_VRAM_BASE: u32 = 0xB8000;
/// Attribute byte for the boot failure message: light gray on black.
const FAILURE_ATTRIBUTE: u8 = 0x07;

impl<T: TraceSink> AtBus<T> {
    /// Boots the first hard disk or asks the stub ROM for the boot sector of the
    /// first floppy drive. The CMOS boot sequence selects the device that comes
    /// first.
    pub(super) fn hle_bootstrap(&mut self, cpu: &mut impl Cpu) {
        if !self.floppy_boots_first() && self.try_boot_hdd(cpu, 0) {
            return;
        }
        Self::request_guest_steps(cpu);
    }

    /// Enters the floppy boot sector after its read by the stub ROM. AH holds the
    /// status of the read. Like the real AMI BIOS, floppy boot sectors need no
    /// 0x55AA signature, and an all-zero sector is rejected. The hard disk follows
    /// when the floppy comes first.
    pub(super) fn hle_boot_sector(&mut self, cpu: &mut impl Cpu) {
        let sector_is_bootable = cpu.ah() == 0
            && (0..BOOT_SECTOR_SIZE as u32)
                .any(|offset| self.read_mem_byte(BOOT_SECTOR_ADDRESS + offset) != 0);
        if sector_is_bootable {
            self.enter_boot_sector(cpu, BOOT_DRIVE_FLOPPY);
        } else if !(self.floppy_boots_first() && self.try_boot_hdd(cpu, 0)) {
            self.boot_failure(cpu);
        }
    }

    /// Returns whether the CMOS boot sequence starts with the floppy drive.
    fn floppy_boots_first(&self) -> bool {
        self.rtc.cmos[CMOS_AMI_MISC_FLAGS] & CMOS_BOOT_FLOPPY_FIRST != 0
    }

    /// Reads the MBR of a hard disk and enters it when the 0x55AA signature
    /// is present. IDE transfers are PIO, so the sector is stored through
    /// plain CPU-style writes.
    fn try_boot_hdd(&mut self, cpu: &mut impl Cpu, drive: usize) -> bool {
        if !self.ide.has_drive(drive) {
            return false;
        }
        let mut sector = [0u8; BOOT_SECTOR_SIZE];
        {
            let Some(data) = self.ide.read_sector(drive, 0) else {
                return false;
            };
            if data.len() < BOOT_SECTOR_SIZE {
                return false;
            }
            sector.copy_from_slice(&data[..BOOT_SECTOR_SIZE]);
        }
        if sector[BOOT_SIGNATURE_OFFSET] != 0x55 || sector[BOOT_SIGNATURE_OFFSET + 1] != 0xAA {
            return false;
        }
        for (index, &byte) in sector.iter().enumerate() {
            self.write_mem_byte(BOOT_SECTOR_ADDRESS + index as u32, byte);
        }
        self.enter_boot_sector(cpu, BOOT_DRIVE_HDD);
        true
    }

    /// Sets DL to the boot drive and rewrites the IRET frame so the stub's
    /// IRET enters the boot sector already stored at 0000:7C00.
    fn enter_boot_sector(&mut self, cpu: &mut impl Cpu, boot_drive: u8) {
        cpu.set_dx((cpu.dx() & 0xFF00) | u16::from(boot_drive));

        let iret_base = iret_stack_base(cpu);
        self.write_mem_word(iret_base, BOOT_SECTOR_ADDRESS as u16);
        self.write_mem_word(iret_base + 2, 0x0000);
        self.write_mem_word(iret_base + 4, BOOT_ENTRY_FLAGS);
    }

    /// Prints the failure message to the text screen and retargets the IRET
    /// frame at the stub ROM halt loop.
    fn boot_failure(&mut self, cpu: &mut impl Cpu) {
        warn!("machine_at: no bootable media found; halting");

        const FAILURE_MESSAGE: &[u8] = b"No bootable media. System halted.";
        for (index, &character) in FAILURE_MESSAGE.iter().enumerate() {
            let address = TEXT_VRAM_BASE + (index as u32) * 2;
            self.write_mem_byte(address, character);
            self.write_mem_byte(address + 1, FAILURE_ATTRIBUTE);
        }

        let halt_offset = u16::from(self.memory.bios_byte(super::METADATA_HALT_LOOP))
            | (u16::from(self.memory.bios_byte(super::METADATA_HALT_LOOP + 1)) << 8);
        let iret_base = iret_stack_base(cpu);
        self.write_mem_word(iret_base, halt_offset);
        self.write_mem_word(iret_base + 2, super::BIOS_CODE_SEGMENT);
        self.write_mem_word(iret_base + 4, HALT_ENTRY_FLAGS);
    }
}
