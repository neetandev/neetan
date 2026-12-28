use std::{
    fmt,
    ops::{Deref, DerefMut},
};

use common::MachineModel;

/// Main RAM start address (00000h). 640 KB on the PC-9801VM.
const RAM_START: u32 = 0x00000;
/// Main RAM end address, inclusive (9FFFFh).
const RAM_END: u32 = 0x9FFFF;
/// Main RAM size in bytes (640 KB).
const RAM_SIZE: usize = 0xA0000;

/// Extended RAM start address (1 MB).
pub(crate) const EXTENDED_RAM_START: u32 = 0x100000;

/// Text VRAM start address (A0000h). 16 KB (characters + attributes).
const TEXT_VRAM_START: u32 = 0xA0000;
/// Text VRAM end address, inclusive (A3FFFh).
const TEXT_VRAM_END: u32 = 0xA3FFF;
/// Text VRAM size in bytes (16 KB).
const TEXT_VRAM_SIZE: usize = 0x4000;

/// Unmapped gap between text VRAM and graphics VRAM (A4000h-A7FFFh).
/// Reads return 0xFF, writes are ignored.
const TEXT_VRAM_GAP_START: u32 = 0xA4000;
/// End of unmapped text/graphics gap, inclusive.
const TEXT_VRAM_GAP_END: u32 = 0xA7FFF;

/// Graphics VRAM B-plane start (A8000h). Each plane is 32 KB.
/// The three base planes (B, R, G) are contiguous: A8000-BFFFF (96 KB total).
const GRAPHICS_VRAM_START: u32 = 0xA8000;
/// Graphics VRAM G-plane end, inclusive (BFFFFh).
const GRAPHICS_VRAM_END: u32 = 0xBFFFF;
/// Graphics VRAM size per page for B/R/G planes (96 KB = 3 * 32 KB).
const GRAPHICS_VRAM_PAGE_SIZE: usize = 0x18000;
/// Total B/R/G backing size for two graphics pages.
const GRAPHICS_VRAM_SIZE: usize = GRAPHICS_VRAM_PAGE_SIZE * 2;

/// Unmapped gap between graphics VRAM and E-plane (C0000h-DFFFFh).
/// Reads return 0xFF, writes are ignored.
const GRAPHICS_GAP_START: u32 = 0xC0000;
/// End of unmapped gap, inclusive.
const GRAPHICS_GAP_END: u32 = 0xDFFFF;

/// E-plane (extended) graphics VRAM start (E0000h). 32 KB.
/// Only mapped when the 16-color graphics extension board is installed and
/// mode2 bit 0 selects 16-color analog mode. Otherwise reads 0xFF and writes are ignored.
const E_PLANE_VRAM_START: u32 = 0xE0000;
/// E-plane VRAM end, inclusive (E7FFFh).
const E_PLANE_VRAM_END: u32 = 0xE7FFF;
/// E-plane VRAM size per page in bytes (32 KB).
const E_PLANE_VRAM_PAGE_SIZE: usize = 0x8000;
/// Total E-plane backing size for two graphics pages.
const E_PLANE_VRAM_SIZE: usize = E_PLANE_VRAM_PAGE_SIZE * 2;

/// BIOS ROM start address (E8000h). Up to 96 KB (E8000-FFFFF).
const BIOS_ROM_START: u32 = 0xE8000;
/// BIOS ROM end, inclusive (FFFFFh).
const BIOS_ROM_END: u32 = 0xFFFFF;
/// BIOS ROM size in bytes (96 KB, covering E8000-FFFFF).
const BIOS_ROM_SIZE: usize = 0x18000;
/// Start of the BIOS ROM image below the top of the 24-bit address space.
const HIGH_BIOS_ROM_IMAGE_START: u32 = 0xFE8000;
/// End of the BIOS ROM image below the top of the 24-bit address space.
const HIGH_BIOS_ROM_IMAGE_END: u32 = 0xFFFFFF;
/// Start of the BIOS ROM image that the CPU reaches with A20 masked.
const A20_MASKED_BIOS_ROM_IMAGE_START: u32 = 0xEE8000;
/// End of the BIOS ROM image that the CPU reaches with A20 masked.
const A20_MASKED_BIOS_ROM_IMAGE_END: u32 = 0xEFFFFF;
/// Start of the ITF/BIOS bank-switched region (F8000h).
///
/// Port 0x043D controls which ROM bank is visible at F8000-FFFFF (32 KB).
/// The lower region E8000-F7FFF always shows the BIOS bank in dual-bank
/// configurations.
///
/// Ref: undoc98 `io_mem.txt` - "F8000h-FFFFFh switches to ITF ROM."
const ITF_BANK_SWITCH_START: u32 = 0xF8000;
/// Dual-bank BIOS image size (192 KB total).
///
/// Required binary layout for `load_rom`:
/// - `0x00000..0x18000` (bank 0 / ITF window): the upper 32 KB
///   (`0x10000..0x18000`) is mapped to F8000-FFFFF when port `0x43D`
///   selects ITF (`0x00`, `0x10`, `0x18`).
/// - `0x18000..0x30000` (bank 1 / BIOS window): mapped to E8000-FFFFF
///   when port `0x43D` selects BIOS (`0x12`). The lower 64 KB
///   (`0x18000..0x28000`) is always visible at E8000-F7FFF.
///
/// Recreating from separate dumps:
/// - If you have full 96 KB ITF-window and 96 KB BIOS-window images:
///   `dual = itf_96k || bios_96k`
/// - If only an ITF top 32 KB ROM and a 96 KB BIOS ROM are available:
///   fill bank 0 with `0xFF`, copy ITF ROM to bank0 offset `0x10000`,
///   then copy BIOS ROM to bank1 offset `0x18000`.
const BIOS_ROM_DUAL_BANK_IMAGE_SIZE: usize = BIOS_ROM_SIZE * 2;

/// Size of the flash ROM of the PC-9821 (512 KB).
const FLASH_ROM_SIZE: usize = common::BIOS_ROM_SIZE_FLASH;
/// Size of a flash ROM bank in the F8000-FFFFF window (32 KB).
const FLASH_BANK_SIZE: usize = 0x8000;
/// Flash ROM offset of the ITF bank.
const FLASH_ITF_OFFSET: usize = 0x20000;
/// Flash ROM offset of the BIOS mapped at E8000-FFFFF (96 KB).
const FLASH_BIOS_OFFSET: usize = 0x28000;
/// Flash ROM offset of the sound BIOS mapped at CC000-CFFFF (16 KB).
const FLASH_SOUND_BIOS_OFFSET: usize = 0x0C000;
/// Flash ROM offset of the IDE BIOS mapped at D8000-D9FFF (8 KB).
const FLASH_IDE_BIOS_OFFSET: usize = 0x18000;

/// IDE BIOS ROM start address (D8000h).
const IDE_BIOS_START: u32 = 0xD8000;
/// IDE BIOS ROM end address, inclusive (D9FFFh).
const IDE_BIOS_END: u32 = 0xD9FFF;
/// IDE BIOS work RAM start address (DA000h).
const IDE_WORK_RAM_START: u32 = 0xDA000;
/// IDE BIOS work RAM end address, inclusive (DBFFFh).
const IDE_WORK_RAM_END: u32 = 0xDBFFF;
/// Size of the IDE BIOS work RAM (8 KB).
const IDE_WORK_RAM_SIZE: usize = 0x2000;

/// Port 053Dh: BIOS RAM selected for E8000-FFFFF.
const SHADOW_CONTROL_BIOS_RAM: u8 = 0x02;
/// Port 053Dh: IDE BIOS ROM enabled.
const SHADOW_CONTROL_IDE_BIOS: u8 = 0x10;
/// Port 053Dh: sound BIOS ROM of the main board enabled.
const SHADOW_CONTROL_SOUND_BIOS: u8 = 0x80;

/// PEGC extended VRAM size (512 KB). Only allocated for PC-9821 machines.
const PEGC_VRAM_SIZE: usize = 0x80000;

/// Character generator ROM size (528 KB).
const FONT_ROM_SIZE: usize = software_renderer::PC98_CGROM_SIZE;

/// EMS page frame start address (C0000h). 64 KB, 4 x 16 KB physical pages.
const EMS_PAGE_FRAME_START: u32 = 0xC0000;
/// EMS page frame end address, inclusive (CFFFFh).
const EMS_PAGE_FRAME_END: u32 = 0xCFFFF;
/// EMS page frame size in bytes (64 KB).
const EMS_PAGE_FRAME_SIZE: usize = 0x10000;
/// EMS physical page count (4 x 16 KB).
const EMS_PHYSICAL_PAGE_COUNT: usize = 4;
/// EMS physical page size in bytes.
const EMS_PHYSICAL_PAGE_SIZE: u32 = 0x4000;

/// UMB (Upper Memory Block) region start address (C0000h).
const UMB_START: u32 = 0xC0000;
/// UMB region size in bytes (128 KB at C0000h-DFFFFh).
const UMB_REGION_SIZE: usize = 0x20000;

/// Sound ROM start address (CC000h). 16 KB.
const SOUND_ROM_START: u32 = 0xCC000;
/// Sound ROM end address, inclusive (CFFFFh).
const SOUND_ROM_END: u32 = 0xCFFFF;
/// Sound ROM size in bytes (16 KB).
const SOUND_ROM_SIZE: usize = 0x4000;
/// Offset within sound ROM for the BIOS stub (INT D2h handler).
const SOUND_ROM_STUB_OFFSET: usize = 0x2E00;
/// Minimal BIOS stub installed when no full sound ROM is present: the vector
/// header (one entry, vector D2h, entry offset 0008h) and an IRET at the
/// INT D2h entry point.
const SOUND_ROM_STUB: [u8; 9] = [0x01, 0x00, 0x00, 0x00, 0xD2, 0x00, 0x08, 0x00, 0xCF];

/// Stub BIOS ROM (96 KB) embedded at compile time.
static STUB_BIOS_ROM: &[u8; BIOS_ROM_SIZE] = include_bytes!("../../../utils/bios/bios.rom");

const NEC_COPYRIGHT: &[u8] = b"Copyright (C) 1983 by NEC Corporation";
const NEC_COPYRIGHT_OFFSET_F: usize = 0x0DE2;
const NEC_COPYRIGHT_OFFSET_VM: usize = 0x0DD8;

/// ROM offset of the PC-9821 function flag area at F8E8:0000h (F8E80h - E8000h).
const PC9821_FUNCTION_FLAGS_OFFSET: usize = 0x10E80;
/// Size of the PC-9821 function flag area F8E8:0000h-003Fh.
const PC9821_FUNCTION_FLAGS_SIZE: usize = 0x40;
/// PC-9821 identification bytes at F8E8:0000h ("98H,21H").
/// Ref: PC-9800 Technical Data Book BIOS edition, RS-232C BIOS, 19200bps.
const PC9821_IDENTIFICATION: [u8; 2] = [0x98, 0x21];

save_state::runtime_state! {
/// Snapshot of mutable memory, bank selection, and character generator data.
#[derive(Clone, PartialEq, Eq)]
pub struct Pc9801MemoryState {
    /// Main RAM (640 KB).
    pub ram: Box<[u8; RAM_SIZE]>,
    /// Extended RAM above 1 MB.
    pub extended_ram: Box<[u8]>,
    /// Text VRAM (16 KB).
    pub text_vram: Box<[u8; TEXT_VRAM_SIZE]>,
    /// Base graphics VRAM (B/R/G planes, 96 KB per page, two pages total).
    pub graphics_vram: Box<[u8; GRAPHICS_VRAM_SIZE]>,
    /// Extended graphics VRAM E-plane (32 KB per page, two pages total).
    pub e_plane_vram: Box<[u8; E_PLANE_VRAM_SIZE]>,
    /// PEGC extended VRAM (512 KB). Only present on PC-9821 machines.
    pub pegc_vram: Option<Box<[u8; PEGC_VRAM_SIZE]>>,
    /// Whether E-plane VRAM is currently mapped at E0000-E7FFF.
    pub e_plane_enabled: bool,
    /// CPU address mask.
    pub address_mask: u32,
    /// Shadow RAM backing store (96 KB, E8000-FFFFF). Only allocated for i386+ machines.
    pub shadow_ram: Option<Box<[u8; BIOS_ROM_SIZE]>>,
    /// Shadow RAM control register (port 0x053D). See struct-level doc.
    pub shadow_control: u8,
    /// EMS page frame backing (64 KB at C0000-CFFFF). Enabled by the HLE memory manager.
    pub ems_page_frame: Option<Box<[u8; EMS_PAGE_FRAME_SIZE]>>,
    /// Live slot mappings for the EMS page frame. Unmapped slots use `ems_page_frame`.
    pub ems_page_frame_slot_mappings: [Option<u32>; EMS_PHYSICAL_PAGE_COUNT],
    /// UMB region backing (128 KB at C0000-DFFFF). Enabled by the HLE memory manager.
    pub umb_region: Option<Box<[u8; UMB_REGION_SIZE]>>,
    /// Optional extended-RAM backing address for the UMB window.
    pub umb_region_backing_linear_addr: Option<u32>,
    /// Active ROM bank selector for the banked BIOS window.
    pub bios_bank_is_bank1: bool,
    /// Flash ROM bank shown at F8000-FFFFF in place of the ITF and the BIOS.
    pub flash_window_bank: Option<u8>,
    /// IDE BIOS work RAM (8 KB at DA000-DBFFF).
    pub ide_work_ram: Box<[u8; IDE_WORK_RAM_SIZE]>,
    /// Whether the IDE BIOS work RAM is mapped.
    pub ide_work_ram_mapped: bool,
    /// Character generator ROM and writable gaiji data (528 KB).
    ///
    /// Layout:
    /// - `0x00000-0x7FFFF`: Double-byte kanji glyphs, with 16x16 left and right halves interleaved.
    /// - `0x80000-0x80FFF`: ANK16 half-width 8x16 font, with 256 characters by 16 bytes.
    /// - `0x81000-0x81FFF`: Chargraph16 semigraphics 2x4 block patterns.
    /// - `0x82000-0x82FFF`: ANK8 and Chargraph8 interleaved, with 256 characters by 16 bytes.
    pub font_rom: Box<[u8; FONT_ROM_SIZE]>,
    /// Whether character generator data needs a host upload.
    pub font_rom_dirty: bool,
}}

impl fmt::Debug for Pc9801MemoryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pc9801MemoryState")
            .field("ram", &format_args!("[u8; {:#X}]", self.ram.len()))
            .field(
                "extended_ram",
                &format_args!("[u8; {:#X}]", self.extended_ram.len()),
            )
            .field(
                "text_vram",
                &format_args!("[u8; {:#X}]", self.text_vram.len()),
            )
            .field(
                "graphics_vram",
                &format_args!("[u8; {:#X}]", self.graphics_vram.len()),
            )
            .field(
                "e_plane_vram",
                &format_args!("[u8; {:#X}]", self.e_plane_vram.len()),
            )
            .field(
                "pegc_vram",
                &self
                    .pegc_vram
                    .as_ref()
                    .map(|v| format!("[u8; {:#X}]", v.len())),
            )
            .field("e_plane_enabled", &self.e_plane_enabled)
            .field("address_mask", &format_args!("{:#010X}", self.address_mask))
            .field(
                "shadow_ram",
                &self
                    .shadow_ram
                    .as_ref()
                    .map(|v| format!("[u8; {:#X}]", v.len())),
            )
            .field(
                "shadow_control",
                &format_args!("{:#04X}", self.shadow_control),
            )
            .field("ems_page_frame", &self.ems_page_frame.is_some())
            .field(
                "ems_page_frame_slot_mappings",
                &self.ems_page_frame_slot_mappings,
            )
            .field("umb_region", &self.umb_region.is_some())
            .field(
                "umb_region_backing_linear_addr",
                &self.umb_region_backing_linear_addr,
            )
            .finish()
    }
}

/// Shift of an address to its page in the memory class table: 4 KB pages.
const MEMORY_PAGE_SHIFT: u32 = 12;

/// Number of pages of the memory class table over the first megabyte.
const MEMORY_PAGE_COUNT: usize = 0x100000 >> MEMORY_PAGE_SHIFT;

/// Pages of the first megabyte, one bit per page.
pub(crate) type MemoryPageSet = [u64; MEMORY_PAGE_COUNT / u64::BITS as usize];

/// Returns `pages` with the pages from the page of `first_address` to the page of
/// `last_address` added. Addresses above the first megabyte add nothing.
pub(crate) fn add_memory_pages(
    mut pages: MemoryPageSet,
    first_address: u32,
    last_address: u32,
) -> MemoryPageSet {
    let last_page = ((last_address >> MEMORY_PAGE_SHIFT) as usize).min(MEMORY_PAGE_COUNT - 1);
    for page in (first_address >> MEMORY_PAGE_SHIFT) as usize..=last_page {
        pages[page / u64::BITS as usize] |= 1 << (page % u64::BITS as usize);
    }
    pages
}

/// Returns true when `pages` holds `page`.
const fn holds_memory_page(pages: &MemoryPageSet, page: usize) -> bool {
    pages[page / u64::BITS as usize] & (1 << (page % u64::BITS as usize)) != 0
}

/// Class value of a memory page: the kind of memory that answers the page. The value indexes
/// the precomputed bus timing tables.
pub(crate) type MemoryClass = u8;

/// Main RAM, a ROM or memory on an expansion board.
pub(crate) const MEMORY_CLASS_MAIN_MEMORY: MemoryClass = 0;

/// No memory, ROM or device answers the page.
pub(crate) const MEMORY_CLASS_OPEN_BUS: MemoryClass = 1;

/// Text RAM, the CG window or graphics VRAM.
pub(crate) const MEMORY_CLASS_DISPLAY_MEMORY: MemoryClass = 2;

/// The ITF ROM or a flash ROM bank at F8000h-FFFFFh of a 486 machine. The CPU cache holds no
/// line of it.
pub(crate) const MEMORY_CLASS_UNCACHED_ROM: MemoryClass = 3;

/// Number of entries of a table indexed by memory class: a power of two above the largest
/// class value.
pub(crate) const MEMORY_CLASS_TABLE_SIZE: usize = 4;

/// Mask that limits a memory class to the entries of a table indexed by memory class.
pub(crate) const MEMORY_CLASS_INDEX_MASK: usize = 3;

/// Format table of the 1 MB floppy density. Each size code has eight bytes:
/// the EOT and the gap length of a read or write, then the EOT and the gap
/// length of a format, first for MFM and then for FM.
#[rustfmt::skip]
const FORMAT_TABLE_2HD: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, 0x1A, 0x07, 0x1A, 0x1B,
    0x1A, 0x0E, 0x1A, 0x36, 0x0F, 0x0E, 0x0F, 0x2A,
    0x0F, 0x1B, 0x0F, 0x54, 0x08, 0x1B, 0x08, 0x3A,
    0x08, 0x35, 0x08, 0x74, 0x00, 0x00, 0x00, 0x00,
];

/// Format table of the 640 KB floppy density. Each size code has eight bytes:
/// the EOT and the gap length of a read or write, then the EOT and the gap
/// length of a format, first for MFM and then for FM.
#[rustfmt::skip]
const FORMAT_TABLE_2DD: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10, 0x1B,
    0x10, 0x0E, 0x10, 0x36, 0x09, 0x0E, 0x09, 0x2A,
    0x09, 0x2A, 0x09, 0x50, 0x05, 0x1B, 0x05, 0x3A,
    0x05, 0x35, 0x05, 0x74, 0x00, 0x00, 0x00, 0x00,
];

/// Format table of the 1.44 MB floppy density in the layout of the other
/// format tables. It has only the MFM entry of 512-byte sectors.
#[rustfmt::skip]
pub(crate) const FORMAT_TABLE_1440K: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x12, 0x1B, 0x12, 0x54, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Returns true when the graphics board of `machine_model` decodes E0000h-E7FFFh while the E
/// plane is disabled. On the other models the board decodes the area only while the E plane is
/// enabled.
const fn decodes_e_plane_area_while_the_plane_is_disabled(machine_model: MachineModel) -> bool {
    match machine_model {
        MachineModel::PC9801F | MachineModel::PC9801VM => false,
        MachineModel::PC9801VX
        | MachineModel::PC9801RS
        | MachineModel::PC9801RA
        | MachineModel::PC9821AS
        | MachineModel::PC9821AP => true,
    }
}

/// PC-9801 series memory subsystem: RAM, VRAM, ROM, and address decoding.
///
/// # Memory map (V30 / 20-bit address space)
///
/// | Address range   | Read                              | Write                             |
/// |-----------------|-----------------------------------|-----------------------------------|
/// | 00000-9FFFF     | Main RAM (640 KB)                 | Main RAM                          |
/// | A0000-A3FFF     | Text VRAM (16 KB)                 | Text VRAM                         |
/// | A4000-A4FFF     | CG window (bus) / 0xFF (F)        | CG window (bus) / Ignored (F)     |
/// | A5000-A7FFF     | 0xFF (unmapped)                   | Ignored                           |
/// | A8000-BFFFF     | Graphics VRAM (96 KB, B/R/G)      | Graphics VRAM                     |
/// | C0000-CBFFF     | 0xFF (unmapped)                   | Ignored                           |
/// | CC000-CFFFF     | Sound ROM (16 KB, if loaded)      | Ignored                           |
/// | D0000-DFFFF     | 0xFF (unmapped)                   | Ignored                           |
/// | E0000-E7FFF     | E-plane VRAM (if enabled) / 0xFF  | E-plane VRAM (if enabled)         |
/// | E8000-FFFFF     | BIOS ROM (96 KB)                  | Shadow RAM (i386+) / Ignored (VM) |
///
/// # Extended memory (i286+ / 24-bit or 32-bit address space)
///
/// | Address range   | Read                              | Write                             |
/// |-----------------|-----------------------------------|-----------------------------------|
/// | 100000+         | Extended RAM (if backed) / 0xFF   | Extended RAM (if backed)          |
/// | EE8000-EFFFFF   | BIOS ROM image (VX)               | Ignored                           |
/// | FE8000-FFFFFF   | BIOS ROM image (VX)               | Ignored                           |
///
/// # Shadow RAM / BIOS RAM (I/O 053Dh) - 386+ machines only
///
/// On i386+ machines (RA, RA21, etc.), port 053Dh bit 1 selects whether
/// E8000-FFFFF reads come from ROM or a writable shadow RAM copy. The BIOS
/// copies ROM contents into shadow RAM at boot, then switches to RAM mode.
/// This feature does NOT exist on V30/V33 machines (VM, VX).
/// See `undoc98/io_mem.txt` lines 449-496.
///
/// Port 053Dh bit fields (write-only):
/// - bit 7: Enable of a sound BIOS ROM on the main board
/// - bit 6: SASI HD-BIOS enable (D7000-D7FFF)
/// - bit 5: SCSI HD-BIOS enable
/// - bit 4: IDE HD-BIOS enable
/// - bit 2: BIOS RAM access enable (0=enabled, 1=disabled)
///   - RA2: controls E0000-FFFFF, RA21: controls C0000-FFFFF
/// - bit 1: BIOS RAM/ROM select (0=ROM, 1=RAM) for E8000-FFFFF
pub(crate) struct Pc9801Memory {
    /// Embedded state for save/restore.
    pub(crate) state: Pc9801MemoryState,
    rom: Box<[u8; BIOS_ROM_SIZE]>,
    /// Optional alternate 96 KB ROM bank selected via port 0x43D.
    bios_bank1: Option<Box<[u8; BIOS_ROM_SIZE]>>,
    /// Flash ROM of the PC-9821 (512 KB).
    flash_rom: Option<Box<[u8]>>,
    /// Optional 16 KB sound ROM (CC000-CFFFF).
    sound_rom: Option<Box<[u8; SOUND_ROM_SIZE]>>,
    /// True when the BIOS ROM window also answers at FE8000-FFFFFF and EE8000-EFFFFF.
    high_bios_rom_image: bool,
    /// True when the graphics board decodes E0000h-E7FFFh while the E plane is disabled.
    decodes_e_plane_area_while_the_plane_is_disabled: bool,
    /// The CPU cache holds no line of the ITF ROM: the chipset of a 486 machine disables the
    /// cache for it.
    itf_rom_is_uncached: bool,
    /// Pages that a ROM or a window of a bus device answers.
    device_pages: MemoryPageSet,
    /// Memory class of each page of the first megabyte, rebuilt at every mapping change.
    page_classes: [MemoryClass; MEMORY_PAGE_COUNT],
}

impl Deref for Pc9801Memory {
    type Target = Pc9801MemoryState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for Pc9801Memory {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Pc9801Memory {
    /// Returns identities for immutable PC-98 memory resources.
    pub(crate) fn resource_manifest(
        &self,
    ) -> Result<save_state::ResourceManifest, save_state::StateValidationError> {
        let mut bindings = vec![save_state::ResourceBinding {
            identifier: save_state::ResourceBindingId::new("pc98-bios-bank-0")?,
            identity: save_state::ResourceIdentity::from_bytes(self.rom.as_slice()),
        }];
        if let Some(bios_bank) = self.bios_bank1.as_ref() {
            bindings.push(save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("pc98-bios-bank-1")?,
                identity: save_state::ResourceIdentity::from_bytes(bios_bank.as_slice()),
            });
        }
        if let Some(flash_rom) = self.flash_rom.as_ref() {
            bindings.push(save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("pc98-flash-rom")?,
                identity: save_state::ResourceIdentity::from_bytes(flash_rom),
            });
        }
        if let Some(sound_rom) = self.sound_rom.as_ref() {
            bindings.push(save_state::ResourceBinding {
                identifier: save_state::ResourceBindingId::new("pc98-sound-rom")?,
                identity: save_state::ResourceIdentity::from_bytes(sound_rom.as_slice()),
            });
        }
        save_state::ResourceManifest::new(bindings)
    }

    /// Creates a new memory subsystem for the given machine model and extended RAM size.
    ///
    /// The BIOS probes extended RAM by writing test patterns in protected mode;
    /// addresses backed by RAM return the pattern, unmapped addresses read 0xFF.
    /// The detected size is stored at 0x0401 (EXPMMSZ) in 128 KB units.
    pub(crate) fn new(machine_model: MachineModel, extended_ram_size: usize) -> Self {
        let extended_ram_size = if matches!(
            machine_model,
            MachineModel::PC9801F | MachineModel::PC9801VM
        ) {
            0
        } else {
            extended_ram_size
        };
        let shadow_ram = if machine_model.has_shadow_ram() {
            Some(
                vec![0u8; BIOS_ROM_SIZE]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),
            )
        } else {
            None
        };
        let mut memory = Self {
            state: Pc9801MemoryState {
                ram: vec![0u8; RAM_SIZE].into_boxed_slice().try_into().unwrap(),
                extended_ram: vec![0u8; extended_ram_size].into_boxed_slice(),
                text_vram: Box::new([0u8; TEXT_VRAM_SIZE]),
                graphics_vram: vec![0u8; GRAPHICS_VRAM_SIZE]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),
                e_plane_vram: Box::new([0u8; E_PLANE_VRAM_SIZE]),
                pegc_vram: if machine_model.has_pegc() {
                    Some(
                        vec![0u8; PEGC_VRAM_SIZE]
                            .into_boxed_slice()
                            .try_into()
                            .unwrap(),
                    )
                } else {
                    None
                },
                e_plane_enabled: false,
                address_mask: machine_model.address_mask(),
                shadow_ram,
                shadow_control: 0x00,
                ems_page_frame: None,
                ems_page_frame_slot_mappings: [None; EMS_PHYSICAL_PAGE_COUNT],
                umb_region: None,
                umb_region_backing_linear_addr: None,
                bios_bank_is_bank1: false,
                flash_window_bank: None,
                ide_work_ram: Box::new([0u8; IDE_WORK_RAM_SIZE]),
                ide_work_ram_mapped: false,
                font_rom: vec![0u8; FONT_ROM_SIZE]
                    .into_boxed_slice()
                    .try_into()
                    .unwrap(),
                font_rom_dirty: false,
            },
            rom: vec![0u8; BIOS_ROM_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap(),
            bios_bank1: None,
            flash_rom: None,
            sound_rom: None,
            high_bios_rom_image: machine_model.has_high_bios_rom_image(),
            decodes_e_plane_area_while_the_plane_is_disabled:
                decodes_e_plane_area_while_the_plane_is_disabled(machine_model),
            itf_rom_is_uncached: machine_model.has_cache_status_port(),
            device_pages: MemoryPageSet::default(),
            page_classes: [MEMORY_CLASS_MAIN_MEMORY; MEMORY_PAGE_COUNT],
        };
        memory.rebuild_page_classes();
        memory
    }

    /// Replaces the memory state with `state` and rebuilds the memory class table.
    pub(crate) fn restore_state(&mut self, state: Pc9801MemoryState) {
        self.state = state;
        self.rebuild_page_classes();
    }

    /// Returns the memory class of the page of `address`. An address above the first megabyte
    /// is main memory.
    #[inline(always)]
    pub(crate) const fn page_class(&self, address: u32) -> MemoryClass {
        let page = (address >> MEMORY_PAGE_SHIFT) as usize;
        if page < MEMORY_PAGE_COUNT {
            self.page_classes[page]
        } else {
            MEMORY_CLASS_MAIN_MEMORY
        }
    }

    /// Sets the pages that a ROM or a window of a bus device answers and rebuilds the memory
    /// class table when they change.
    pub(crate) fn set_device_pages(&mut self, pages: MemoryPageSet) {
        if self.device_pages != pages {
            self.device_pages = pages;
            self.rebuild_page_classes();
        }
    }

    /// Returns true when a ROM or a window of a bus device answers a page from the page of
    /// `first_address` to the page of `last_address`.
    pub(crate) fn holds_device_page_between(&self, first_address: u32, last_address: u32) -> bool {
        (first_address >> MEMORY_PAGE_SHIFT..=last_address >> MEMORY_PAGE_SHIFT)
            .any(|page| holds_memory_page(&self.device_pages, page as usize))
    }

    /// Rebuilds the memory class of every page from the current memory map. Text RAM, the CG
    /// window, graphics VRAM, and E0000h-E7FFFh while the E plane is enabled are display memory
    /// before any other mapping. Another page that a bus device answers is main memory. While
    /// the E plane is disabled, a bus device window in E0000h-E7FFFh answers before the graphics
    /// board: the 8-color mode frees the area for an expansion board. A page of C0000h-DFFFFh is
    /// main memory when EMS memory, UMB memory or the sound ROM answers it, and open bus
    /// otherwise. E0000h-E7FFFh without a device is display memory while the graphics board
    /// decodes it and open bus otherwise. F8000h-FFFFFh of a 486 machine is uncached ROM while
    /// it shows the ITF ROM or a flash ROM bank.
    fn rebuild_page_classes(&mut self) {
        let shows_uncached_rom = self.itf_rom_is_uncached
            && (self.itf_rom_selected() || self.state.flash_window_bank.is_some());
        let decodes_e_plane_area =
            self.decodes_e_plane_area_while_the_plane_is_disabled || self.state.e_plane_enabled;
        for page in 0..MEMORY_PAGE_COUNT {
            let address = (page as u32) << MEMORY_PAGE_SHIFT;
            self.page_classes[page] = match address {
                TEXT_VRAM_START..=GRAPHICS_VRAM_END => MEMORY_CLASS_DISPLAY_MEMORY,
                E_PLANE_VRAM_START..=E_PLANE_VRAM_END if self.state.e_plane_enabled => {
                    MEMORY_CLASS_DISPLAY_MEMORY
                }
                _ if holds_memory_page(&self.device_pages, page) => MEMORY_CLASS_MAIN_MEMORY,
                E_PLANE_VRAM_START..=E_PLANE_VRAM_END if decodes_e_plane_area => {
                    MEMORY_CLASS_DISPLAY_MEMORY
                }
                GRAPHICS_GAP_START..=GRAPHICS_GAP_END => {
                    if self.maps_expansion_area(address) {
                        MEMORY_CLASS_MAIN_MEMORY
                    } else {
                        MEMORY_CLASS_OPEN_BUS
                    }
                }
                E_PLANE_VRAM_START..=E_PLANE_VRAM_END => MEMORY_CLASS_OPEN_BUS,
                ITF_BANK_SWITCH_START..=BIOS_ROM_END if shows_uncached_rom => {
                    MEMORY_CLASS_UNCACHED_ROM
                }
                _ => MEMORY_CLASS_MAIN_MEMORY,
            };
        }
    }

    /// Loads the compiled stub BIOS ROM into the ROM buffer.
    pub(crate) fn load_stub_bios_rom(&mut self) {
        self.rom.copy_from_slice(STUB_BIOS_ROM);
        self.bios_bank1 = None;
        self.state.bios_bank_is_bank1 = false;
    }

    /// Installs the NEC copyright marker at the model-specific BIOS offset.
    pub(crate) fn install_nec_copyright(&mut self, machine_model: MachineModel) {
        let offset = match machine_model {
            MachineModel::PC9801F => NEC_COPYRIGHT_OFFSET_F,
            MachineModel::PC9801VM
            | MachineModel::PC9801VX
            | MachineModel::PC9801RS
            | MachineModel::PC9801RA
            | MachineModel::PC9821AS
            | MachineModel::PC9821AP => NEC_COPYRIGHT_OFFSET_VM,
        };
        self.rom[offset..offset + NEC_COPYRIGHT.len()].copy_from_slice(NEC_COPYRIGHT);
    }

    /// Installs the PC-9821 function flag area at F8E8:0000h on PC-9821 models.
    /// The area starts with the identification bytes 98h,21h. All flag bytes
    /// after them are zero. The boot later writes the IDE bitmap to 0010h.
    /// Ref: PC-9800 Technical Data Book BIOS edition, undoc98 `int19bio.txt`.
    pub(crate) fn install_pc9821_function_flags(&mut self, machine_model: MachineModel) {
        if !machine_model.is_pc9821() {
            return;
        }
        let area = &mut self.rom[PC9821_FUNCTION_FLAGS_OFFSET
            ..PC9821_FUNCTION_FLAGS_OFFSET + PC9821_FUNCTION_FLAGS_SIZE];
        area.fill(0x00);
        area[..PC9821_IDENTIFICATION.len()].copy_from_slice(&PC9821_IDENTIFICATION);
    }

    /// Reads a byte directly from the ROM buffer at the given ROM-relative offset.
    pub(crate) fn rom_byte(&self, offset: usize) -> u8 {
        self.rom[offset]
    }

    /// Writes a byte directly into the ROM buffer at the given ROM-relative offset.
    pub(crate) fn set_rom_byte(&mut self, offset: usize, value: u8) {
        self.rom[offset] = value;
    }

    /// Writes keyboard translation tables into the ROM at the BIOS code segment.
    pub(crate) fn install_keyboard_tables(
        &mut self,
        tables: &[[u8; 0x60]; 8],
        offset: usize,
        machine_model: MachineModel,
    ) {
        let rom_offset = 0xFD800 + offset - 0xE8000;
        for (i, table) in tables.iter().enumerate() {
            let dest = rom_offset + i * 0x60;
            self.rom[dest..dest + 0x60].copy_from_slice(table);
        }
        if machine_model == MachineModel::PC9801F {
            self.rom[rom_offset + 0x51] = 0xFF;
            self.rom[rom_offset + 0x60 + 0x51] = 0xFF;
        }
    }

    /// Installs FDD format parameter tables in the HLE BIOS ROM.
    ///
    /// Games and boot loaders follow the F2HD_POINTER / F2DD_POINTER BDA
    /// entries to read sectors-per-track and gap-length parameters from ROM.
    /// Without these tables the pointer chain dereferences into 0xFF-filled
    /// ROM, producing garbage disk parameters.
    ///
    /// VM/VX indirection at 0x1AB4/0x1ADC, data at 0x1ABC/0x1AE4.
    /// RA indirection at 0x1AAF/0x1AD7, data at 0x1AB7/0x1ADF.
    /// Each machine type gets only its own indirection to avoid overlap.
    pub(crate) fn install_disk_format_tables(&mut self, machine_model: MachineModel) {
        const BIOS_SEG_PHYS: usize = 0xFD800;
        const ROM_BASE: usize = 0xE8000;

        let write_ind = |rom: &mut [u8], ind_off: usize, data_off: u16| {
            for i in (0..8).step_by(2) {
                let dest = BIOS_SEG_PHYS + ind_off + i - ROM_BASE;
                rom[dest] = data_off as u8;
                rom[dest + 1] = (data_off >> 8) as u8;
            }
        };

        // Format table offsets differ between BIOS generations (RA vs others).
        if machine_model == MachineModel::PC9801F {
            #[rustfmt::skip]
            const F_BIOS_BYTES_1AB4: [u8; 8] = [
                0x00, 0xB1, 0x05, 0xD2, 0xE4, 0xE8, 0x7D, 0x02,
            ];
            #[rustfmt::skip]
            const F_BIOS_BYTES_1ABC: [u8; 32] = [
                0xB4, 0x00, 0xB2, 0x04, 0xE8, 0x76, 0x02, 0xFE,
                0xCA, 0x75, 0xF9, 0xE8, 0x9A, 0x02, 0xF6, 0xC4,
                0xF0, 0x75, 0x08, 0xE8, 0xF6, 0x01, 0x2E, 0x0A,
                0xA7, 0x14, 0x00, 0xC3, 0xB8, 0x40, 0x08, 0xE8,
            ];
            #[rustfmt::skip]
            const F_BIOS_BYTES_1ADC: [u8; 8] = [
                0x6D, 0x00, 0x80, 0xFC, 0x08, 0x75, 0x09, 0xF6,
            ];
            #[rustfmt::skip]
            const F_BIOS_BYTES_1AE4: [u8; 32] = [
                0x46, 0x01, 0x20, 0x74, 0x19, 0x80, 0xCC, 0xB0,
                0xC3, 0xB8, 0x44, 0x08, 0xE8, 0x58, 0x00, 0x80,
                0xFC, 0x08, 0x75, 0x09, 0xF6, 0x46, 0x01, 0x20,
                0x74, 0x04, 0x80, 0xCC, 0xB0, 0xC3, 0xB4, 0x40,
            ];

            let dest = BIOS_SEG_PHYS + 0x1AB4 - ROM_BASE;
            self.rom[dest..dest + F_BIOS_BYTES_1AB4.len()].copy_from_slice(&F_BIOS_BYTES_1AB4);
            let dest = BIOS_SEG_PHYS + 0x1ABC - ROM_BASE;
            self.rom[dest..dest + F_BIOS_BYTES_1ABC.len()].copy_from_slice(&F_BIOS_BYTES_1ABC);
            let dest = BIOS_SEG_PHYS + 0x1ADC - ROM_BASE;
            self.rom[dest..dest + F_BIOS_BYTES_1ADC.len()].copy_from_slice(&F_BIOS_BYTES_1ADC);
            let dest = BIOS_SEG_PHYS + 0x1AE4 - ROM_BASE;
            self.rom[dest..dest + F_BIOS_BYTES_1AE4.len()].copy_from_slice(&F_BIOS_BYTES_1AE4);
            return;
        }

        let (f2hd_ind, f2hd_data, f2dd_ind, f2dd_data): (usize, usize, usize, usize) =
            match machine_model {
                MachineModel::PC9801RS
                | MachineModel::PC9801RA
                | MachineModel::PC9821AS
                | MachineModel::PC9821AP => (0x1AAF, 0x1AB7, 0x1AD7, 0x1ADF),
                MachineModel::PC9801VM | MachineModel::PC9801VX => (0x1AB4, 0x1ABC, 0x1ADC, 0x1AE4),
                MachineModel::PC9801F => unreachable!(),
            };

        let dest = BIOS_SEG_PHYS + f2hd_data - ROM_BASE;
        self.rom[dest..dest + 32].copy_from_slice(&FORMAT_TABLE_2HD);
        write_ind(&mut *self.rom, f2hd_ind, f2hd_data as u16);

        let dest = BIOS_SEG_PHYS + f2dd_data - ROM_BASE;
        self.rom[dest..dest + 32].copy_from_slice(&FORMAT_TABLE_2DD);
        write_ind(&mut *self.rom, f2dd_ind, f2dd_data as u16);
    }

    /// Loads BIOS ROM data mapped at E8000-FFFFF.
    ///
    /// Accepted layouts:
    /// - 96 KB (`0x18000`): single-bank image (VM-style BIOS)
    /// - 192 KB (`0x30000`): dual-bank image (ITF bank + BIOS bank), used by
    ///   VX-class and newer machines that switch banks via port `0x43D`
    /// - 512 KB (`0x80000`): flash ROM of the PC-9821 with the ITF, the BIOS, the IDE BIOS, the
    ///   sound BIOS and the setup menu
    pub(crate) fn load_rom(&mut self, data: &[u8]) {
        if data.len() == FLASH_ROM_SIZE {
            let mut image = vec![0xFFu8; BIOS_ROM_DUAL_BANK_IMAGE_SIZE];
            image[BIOS_ROM_SIZE - FLASH_BANK_SIZE..BIOS_ROM_SIZE]
                .copy_from_slice(&data[FLASH_ITF_OFFSET..FLASH_ITF_OFFSET + FLASH_BANK_SIZE]);
            image[BIOS_ROM_SIZE..]
                .copy_from_slice(&data[FLASH_BIOS_OFFSET..FLASH_BIOS_OFFSET + BIOS_ROM_SIZE]);
            self.load_rom(&image);
            self.flash_rom = Some(data.into());
            self.rebuild_page_classes();
            return;
        }
        self.flash_rom = None;
        self.state.flash_window_bank = None;
        self.bios_bank1 = None;
        self.bios_bank_is_bank1 = false;
        self.rom.fill(0xFF);
        if data.len() >= BIOS_ROM_DUAL_BANK_IMAGE_SIZE {
            self.rom.copy_from_slice(&data[..BIOS_ROM_SIZE]);
            let mut bank1: Box<[u8; BIOS_ROM_SIZE]> = vec![0u8; BIOS_ROM_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap();
            bank1.copy_from_slice(&data[BIOS_ROM_SIZE..BIOS_ROM_DUAL_BANK_IMAGE_SIZE]);
            self.bios_bank1 = Some(bank1);
        } else {
            let length = data.len().min(self.rom.len());
            self.rom[..length].copy_from_slice(&data[..length]);
        }
    }

    /// Returns whether F8000h-FFFFFh shows the ITF ROM of a dual-bank image.
    pub(crate) fn itf_rom_selected(&self) -> bool {
        self.bios_bank1.is_some() && !self.state.bios_bank_is_bank1
    }

    /// Reads a byte through the RAM window (port 0461h). The window shows the BIOS RAM at
    /// E8000h-FFFFFh independent of the ROM selection.
    pub(crate) fn read_ram_window_byte(&self, address: u32) -> u8 {
        match self.state.shadow_ram.as_ref() {
            Some(shadow) if (BIOS_ROM_START..=BIOS_ROM_END).contains(&address) => {
                shadow[(address - BIOS_ROM_START) as usize]
            }
            _ => self.read_byte(address),
        }
    }

    /// Returns whether the machine runs from the flash ROM of the PC-9821.
    pub(crate) fn has_flash_rom(&self) -> bool {
        self.flash_rom.is_some()
    }

    /// Shows a 32 KB bank of the flash ROM at F8000-FFFFF.
    pub(crate) fn select_flash_window_bank(&mut self, bank: u8) {
        if self.flash_rom.is_some() {
            self.state.flash_window_bank = Some(bank);
            self.rebuild_page_classes();
        }
    }

    /// Maps or unmaps the IDE BIOS work RAM at DA000-DBFFF.
    pub(crate) fn set_ide_work_ram_mapped(&mut self, mapped: bool) {
        self.state.ide_work_ram_mapped = mapped && self.flash_rom.is_some();
        self.rebuild_page_classes();
    }

    /// Returns the byte that a ROM of the flash or the IDE BIOS work RAM holds at `address` in
    /// C0000h-DFFFFh, or `None` when neither answers.
    fn read_on_board_expansion_byte(&self, address: u32) -> Option<u8> {
        let flash_rom = self.flash_rom.as_ref()?;
        let control = self.state.shadow_control;
        match address {
            SOUND_ROM_START..=SOUND_ROM_END if control & SHADOW_CONTROL_SOUND_BIOS != 0 => {
                Some(flash_rom[FLASH_SOUND_BIOS_OFFSET + (address - SOUND_ROM_START) as usize])
            }
            IDE_BIOS_START..=IDE_BIOS_END if control & SHADOW_CONTROL_IDE_BIOS != 0 => {
                Some(flash_rom[FLASH_IDE_BIOS_OFFSET + (address - IDE_BIOS_START) as usize])
            }
            IDE_WORK_RAM_START..=IDE_WORK_RAM_END if self.state.ide_work_ram_mapped => {
                Some(self.state.ide_work_ram[(address - IDE_WORK_RAM_START) as usize])
            }
            _ => None,
        }
    }

    /// Selects the active BIOS/ITF bank for the F8000-FFFFF window.
    pub(crate) fn select_banked_rom_window(&mut self, bank1: bool) {
        self.state.flash_window_bank = None;
        if self.bios_bank1.is_some() {
            self.bios_bank_is_bank1 = bank1;
        } else {
            self.bios_bank_is_bank1 = false;
        }
        self.rebuild_page_classes();
    }

    /// Enables or disables E-plane VRAM mapping at E0000-E7FFF.
    pub(crate) fn set_e_plane_enabled(&mut self, enabled: bool) {
        self.state.e_plane_enabled = enabled;
        self.rebuild_page_classes();
    }

    /// Sets the shadow RAM control register (port 0x053D). Only effective on i386+ machines.
    pub(crate) fn set_shadow_control(&mut self, value: u8) {
        if self.state.shadow_ram.is_some() {
            self.state.shadow_control = value;
            self.rebuild_page_classes();
        }
    }

    /// Copies the current ROM contents into shadow RAM (E8000-FFFFF).
    ///
    /// The real BIOS performs this copy before switching to shadow RAM read mode.
    /// Without it, shadow RAM reads return zeros instead of the expected ROM data.
    pub(crate) fn copy_rom_to_shadow_ram(&mut self) {
        if let Some(ref mut shadow) = self.state.shadow_ram {
            shadow.copy_from_slice(&*self.rom);
        }
    }

    /// Returns true when shadow RAM is selected for E8000-FFFFF reads/writes (bit 1 set).
    pub(crate) fn shadow_ram_selected(&self) -> bool {
        self.state.shadow_ram.is_some()
            && (self.state.shadow_control & SHADOW_CONTROL_BIOS_RAM) != 0
    }

    /// Loads the PC-9801-26K sound ROM (mapped at CC000-CFFFF, 16 KB).
    ///
    /// The ROM sits on a C-Bus board and decodes its own address. Port 053Dh
    /// bit 7 enables only a sound BIOS ROM on the main board.
    ///
    /// If `data` is `Some`, the full ROM is loaded. If `None`, a minimal
    /// stub is installed at offset 0x2E00 that provides a no-op INT D2h
    /// handler so that software probing the sound BIOS does not crash.
    pub(crate) fn load_sound_rom(&mut self, data: Option<&[u8]>) {
        let mut rom: Box<[u8; SOUND_ROM_SIZE]> = vec![0xFFu8; SOUND_ROM_SIZE]
            .into_boxed_slice()
            .try_into()
            .unwrap();
        match data {
            Some(bytes) => {
                let length = bytes.len().min(SOUND_ROM_SIZE);
                rom[..length].copy_from_slice(&bytes[..length]);
            }
            None => {
                rom[SOUND_ROM_STUB_OFFSET..SOUND_ROM_STUB_OFFSET + SOUND_ROM_STUB.len()]
                    .copy_from_slice(&SOUND_ROM_STUB);
            }
        }
        self.sound_rom = Some(rom);
        self.rebuild_page_classes();
    }

    /// Returns whether a sound ROM has been loaded.
    pub(crate) fn has_sound_rom(&self) -> bool {
        self.sound_rom.is_some()
    }

    /// Enables the EMS page frame backing at C0000-CFFFF (64 KB).
    pub(crate) fn enable_ems_page_frame(&mut self) {
        if self.state.ems_page_frame.is_none() {
            self.state.ems_page_frame = Some(Box::new([0u8; EMS_PAGE_FRAME_SIZE]));
        }
        self.rebuild_page_classes();
    }

    /// Maps or unmaps one 16 KB EMS page-frame slot.
    pub(crate) fn map_ems_page_frame_slot(
        &mut self,
        physical_page: u8,
        backing_linear_addr: Option<u32>,
    ) {
        let physical_page = usize::from(physical_page);
        if physical_page >= EMS_PHYSICAL_PAGE_COUNT {
            return;
        }
        self.state.ems_page_frame_slot_mappings[physical_page] = backing_linear_addr;
        self.rebuild_page_classes();
    }

    /// Enables the UMB region backing at C0000-DFFFF (128 KB).
    pub(crate) fn enable_umb_region(&mut self, backing_linear_addr: Option<u32>) {
        self.state.umb_region_backing_linear_addr = backing_linear_addr;
        if backing_linear_addr.is_none() && self.state.umb_region.is_none() {
            self.state.umb_region = Some(Box::new([0u8; UMB_REGION_SIZE]));
        }
        self.rebuild_page_classes();
    }

    /// Returns true when EMS memory, UMB memory or the sound ROM answers a cycle to `address`
    /// in C0000h-DFFFFh.
    pub(crate) fn maps_expansion_area(&self, address: u32) -> bool {
        let in_page_frame = (EMS_PAGE_FRAME_START..=EMS_PAGE_FRAME_END).contains(&address);
        let ems_mapped = in_page_frame
            && (self.ems_page_frame_linear_address(address).is_some()
                || self.state.ems_page_frame.is_some());
        let sound_rom_mapped =
            self.sound_rom.is_some() && (SOUND_ROM_START..=SOUND_ROM_END).contains(&address);
        ems_mapped
            || self.umb_region_enabled()
            || sound_rom_mapped
            || self.read_on_board_expansion_byte(address).is_some()
    }

    pub(crate) fn umb_region_enabled(&self) -> bool {
        self.state.umb_region.is_some() || self.state.umb_region_backing_linear_addr.is_some()
    }

    /// Returns the size of extended RAM in bytes (0 for V30 machines).
    pub(crate) fn extended_memory_size(&self) -> u32 {
        self.state.extended_ram.len() as u32
    }

    fn ems_page_frame_linear_address(&self, address: u32) -> Option<u32> {
        if !(EMS_PAGE_FRAME_START..=EMS_PAGE_FRAME_END).contains(&address) {
            return None;
        }
        let slot = ((address - EMS_PAGE_FRAME_START) / EMS_PHYSICAL_PAGE_SIZE) as usize;
        let slot_offset = (address - EMS_PAGE_FRAME_START) % EMS_PHYSICAL_PAGE_SIZE;
        self.state.ems_page_frame_slot_mappings[slot].map(|base| base + slot_offset)
    }

    /// Returns the address in the BIOS ROM window E8000-FFFFF that a high ROM image address
    /// reads, or `None` outside the images.
    fn high_bios_rom_image_address(&self, address: u32) -> Option<u32> {
        if !self.high_bios_rom_image {
            return None;
        }
        match address {
            HIGH_BIOS_ROM_IMAGE_START..=HIGH_BIOS_ROM_IMAGE_END => {
                Some(BIOS_ROM_START + (address - HIGH_BIOS_ROM_IMAGE_START))
            }
            A20_MASKED_BIOS_ROM_IMAGE_START..=A20_MASKED_BIOS_ROM_IMAGE_END => {
                Some(BIOS_ROM_START + (address - A20_MASKED_BIOS_ROM_IMAGE_START))
            }
            _ => None,
        }
    }

    pub(crate) fn read_byte(&self, address: u32) -> u8 {
        let address = address & self.address_mask;
        if address >= EXTENDED_RAM_START {
            let offset = (address - EXTENDED_RAM_START) as usize;
            if offset < self.extended_ram.len() {
                return self.extended_ram[offset];
            }
            if let Some(rom_address) = self.high_bios_rom_image_address(address) {
                return self.read_byte(rom_address);
            }
            return 0xFF;
        }
        match address {
            RAM_START..=RAM_END => self.ram[address as usize],
            TEXT_VRAM_START..=TEXT_VRAM_END => self.text_vram[(address - TEXT_VRAM_START) as usize],
            TEXT_VRAM_GAP_START..=TEXT_VRAM_GAP_END => 0xFF,
            GRAPHICS_VRAM_START..=GRAPHICS_VRAM_END => {
                // Raw memory reads target page 0. Access/display page routing is applied by the bus.
                self.graphics_vram[(address - GRAPHICS_VRAM_START) as usize]
            }
            GRAPHICS_GAP_START..=GRAPHICS_GAP_END => {
                if let Some(linear_address) = self.ems_page_frame_linear_address(address) {
                    return self.read_byte(linear_address);
                }
                if let Some(ref pf) = self.state.ems_page_frame
                    && address <= EMS_PAGE_FRAME_END
                {
                    return pf[(address - EMS_PAGE_FRAME_START) as usize];
                }
                if address >= UMB_START {
                    let offset = address - UMB_START;
                    if let Some(backing) = self.state.umb_region_backing_linear_addr {
                        return self.read_byte(backing + offset);
                    }
                    if let Some(ref umb) = self.state.umb_region {
                        return umb[offset as usize];
                    }
                }
                if let Some(ref rom) = self.sound_rom
                    && (SOUND_ROM_START..=SOUND_ROM_END).contains(&address)
                {
                    rom[(address - SOUND_ROM_START) as usize]
                } else {
                    self.read_on_board_expansion_byte(address).unwrap_or(0xFF)
                }
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END if self.e_plane_enabled => {
                // Raw memory reads target page 0. Access/display page routing is applied by the bus.
                self.e_plane_vram[(address - E_PLANE_VRAM_START) as usize]
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END => 0xFF,
            BIOS_ROM_START..=BIOS_ROM_END => {
                let offset = (address - BIOS_ROM_START) as usize;
                if address >= ITF_BANK_SWITCH_START
                    && let Some(bank) = self.state.flash_window_bank
                    && let Some(flash_rom) = self.flash_rom.as_ref()
                {
                    let window_offset = (address - ITF_BANK_SWITCH_START) as usize;
                    return flash_rom[usize::from(bank) * FLASH_BANK_SIZE + window_offset];
                }
                if let Some(ref shadow) = self.state.shadow_ram
                    && self.shadow_ram_selected()
                {
                    // Shadow RAM only covers E8000-F7FFF. The bank-switched
                    // region F8000-FFFFF continues to read from ROM so that
                    // ITF/BIOS bank switching via port 043D still works after
                    // the shadow copy.
                    if address < ITF_BANK_SWITCH_START {
                        return shadow[offset];
                    }
                }
                if let Some(ref bank1) = self.bios_bank1 {
                    // Dual-bank ROM: E8000-F7FFF always from BIOS bank,
                    // F8000-FFFFF bank-switched via port 0x043D.
                    if address < ITF_BANK_SWITCH_START || self.bios_bank_is_bank1 {
                        return bank1[offset];
                    }
                }
                self.rom[offset]
            }
            _ => 0xFF,
        }
    }

    pub(crate) fn write_byte(&mut self, address: u32, value: u8) {
        let address = address & self.address_mask;
        if address >= EXTENDED_RAM_START {
            let offset = (address - EXTENDED_RAM_START) as usize;
            if offset < self.extended_ram.len() {
                self.extended_ram[offset] = value;
            }
            return;
        }
        match address {
            RAM_START..=RAM_END => self.ram[address as usize] = value,
            TEXT_VRAM_START..=TEXT_VRAM_END => {
                self.text_vram[(address - TEXT_VRAM_START) as usize] = value;
            }
            TEXT_VRAM_GAP_START..=TEXT_VRAM_GAP_END => {}
            GRAPHICS_VRAM_START..=GRAPHICS_VRAM_END => {
                // Raw memory writes target page 0. Access/display page routing is applied by the bus.
                self.graphics_vram[(address - GRAPHICS_VRAM_START) as usize] = value;
            }
            GRAPHICS_GAP_START..=GRAPHICS_GAP_END => {
                if let Some(linear_address) = self.ems_page_frame_linear_address(address) {
                    self.write_byte(linear_address, value);
                    return;
                }
                if let Some(ref mut pf) = self.state.ems_page_frame
                    && address <= EMS_PAGE_FRAME_END
                {
                    pf[(address - EMS_PAGE_FRAME_START) as usize] = value;
                    return;
                }
                if address >= UMB_START {
                    let offset = address - UMB_START;
                    if let Some(backing) = self.state.umb_region_backing_linear_addr {
                        self.write_byte(backing + offset, value);
                        return;
                    }
                    if let Some(ref mut umb) = self.state.umb_region {
                        umb[offset as usize] = value;
                        return;
                    }
                }
                if self.state.ide_work_ram_mapped
                    && (IDE_WORK_RAM_START..=IDE_WORK_RAM_END).contains(&address)
                {
                    self.state.ide_work_ram[(address - IDE_WORK_RAM_START) as usize] = value;
                }
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END if self.e_plane_enabled => {
                // Raw memory writes target page 0. Access/display page routing is applied by the bus.
                self.e_plane_vram[(address - E_PLANE_VRAM_START) as usize] = value;
            }
            BIOS_ROM_START..=BIOS_ROM_END => {
                if let Some(ref mut shadow) = self.state.shadow_ram {
                    shadow[(address - BIOS_ROM_START) as usize] = value;
                }
            }
            _ => {}
        }
    }

    pub(crate) fn read_byte_with_access_page(
        &self,
        address: u32,
        access_page: usize,
        b_bank_ems: bool,
        vram_ems_bank: u8,
    ) -> u8 {
        let address = address & self.address_mask;
        match address {
            GRAPHICS_VRAM_START..=GRAPHICS_VRAM_END => {
                if (0xB0000..=0xBFFFF).contains(&address) && b_bank_ems && vram_ems_bank & 0x02 != 0
                {
                    self.read_byte(EXTENDED_RAM_START + (address - 0xB0000))
                } else {
                    let page_base = access_page * GRAPHICS_VRAM_PAGE_SIZE;
                    self.graphics_vram[page_base + (address - GRAPHICS_VRAM_START) as usize]
                }
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END if self.e_plane_enabled => {
                let page_base = access_page * E_PLANE_VRAM_PAGE_SIZE;
                self.e_plane_vram[page_base + (address - E_PLANE_VRAM_START) as usize]
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END => 0xFF,
            _ => self.read_byte(address),
        }
    }

    pub(crate) fn write_byte_with_access_page(
        &mut self,
        address: u32,
        access_page: usize,
        b_bank_ems: bool,
        vram_ems_bank: u8,
        value: u8,
    ) {
        let address = address & self.address_mask;
        match address {
            GRAPHICS_VRAM_START..=GRAPHICS_VRAM_END => {
                if (0xB0000..=0xBFFFF).contains(&address) && b_bank_ems && vram_ems_bank & 0x02 != 0
                {
                    self.write_byte(EXTENDED_RAM_START + (address - 0xB0000), value);
                } else {
                    let page_base = access_page * GRAPHICS_VRAM_PAGE_SIZE;
                    self.graphics_vram[page_base + (address - GRAPHICS_VRAM_START) as usize] =
                        value;
                }
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END if self.e_plane_enabled => {
                let page_base = access_page * E_PLANE_VRAM_PAGE_SIZE;
                self.e_plane_vram[page_base + (address - E_PLANE_VRAM_START) as usize] = value;
            }
            E_PLANE_VRAM_START..=E_PLANE_VRAM_END => {}
            _ => self.write_byte(address, value),
        }
    }

    /// Loads a V98-format font ROM (0x46800 bytes) into the internal font buffer.
    ///
    /// Converts from V98 file layout to the interleaved fontrom format used by
    /// the CGROM I/O ports.
    pub(crate) fn load_font_rom(&mut self, data: &[u8]) {
        if !software_renderer::expand_v98_font_rom(&mut self.font_rom, data) {
            common::warn!(
                "Font ROM too small ({} bytes, expected {})",
                data.len(),
                software_renderer::V98_FONT_ROM_SIZE
            );
        }
    }

    pub(crate) fn font_rom_data(&self) -> &[u8] {
        &self.font_rom[0x00000..0x83000]
    }

    pub(crate) fn font_read(&self, address: usize) -> u8 {
        if address < self.font_rom.len() {
            self.font_rom[address]
        } else {
            0
        }
    }

    pub(crate) fn font_write(&mut self, address: usize, value: u8) {
        if address < self.font_rom.len() {
            self.font_rom[address] = value;
            self.font_rom_dirty = true;
        }
    }

    pub(crate) fn take_font_rom_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.font_rom_dirty, false)
    }
}

#[cfg(test)]
mod tests {
    use common::MachineModel;
    use software_renderer::V98_FONT_ROM_SIZE;

    use super::{
        A20_MASKED_BIOS_ROM_IMAGE_END, A20_MASKED_BIOS_ROM_IMAGE_START, BIOS_ROM_SIZE,
        BIOS_ROM_START, HIGH_BIOS_ROM_IMAGE_END, HIGH_BIOS_ROM_IMAGE_START, Pc9801Memory,
    };

    fn expected_chargraph16_bytes(char_code: u8) -> [u8; 16] {
        let mut output = [0u8; 16];
        let char_value = u32::from(char_code);
        for row in 0..4u32 {
            let mut dot_pattern = 0u32;
            if char_value & (0x01 << row) != 0 {
                dot_pattern |= 0xF0F0_F0F0;
            }
            if char_value & (0x10 << row) != 0 {
                dot_pattern |= 0x0F0F_0F0F;
            }
            let bytes = dot_pattern.to_le_bytes();
            let output_offset = row as usize * 4;
            output[output_offset..output_offset + 4].copy_from_slice(&bytes);
        }
        output
    }

    fn expected_chargraph8_bytes(char_code: u8) -> [u8; 8] {
        let chargraph16 = expected_chargraph16_bytes(char_code);
        let mut output = [0u8; 8];
        for row in 0..4usize {
            let source_offset = row * 4;
            let output_offset = row * 2;
            output[output_offset..output_offset + 2]
                .copy_from_slice(&chargraph16[source_offset..source_offset + 2]);
        }
        output
    }

    fn test_v98_font_rom_data() -> Vec<u8> {
        let mut data = vec![0u8; V98_FONT_ROM_SIZE];
        for char_index in 0..256usize {
            let source_offset = char_index * 8;
            for line in 0..8usize {
                data[source_offset + line] =
                    (char_index as u8).wrapping_mul(3).wrapping_add(line as u8);
            }
        }
        data
    }

    #[test]
    fn load_font_rom_populates_chargraph16_and_chargraph8_banks() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801VM, 0);
        let data = test_v98_font_rom_data();
        memory.load_font_rom(&data);

        for &char_code in &[0x01u8, 0x10, 0x5A] {
            let expected_chargraph16 = expected_chargraph16_bytes(char_code);
            let chargraph16_base = 0x81000 + usize::from(char_code) * 16;
            assert_eq!(
                &memory.font_rom[chargraph16_base..chargraph16_base + 16],
                expected_chargraph16.as_slice(),
                "chargraph16 mismatch for char 0x{char_code:02X}",
            );

            let expected_chargraph8 = expected_chargraph8_bytes(char_code);
            let chargraph8_base = 0x82000 + usize::from(char_code) * 16 + 8;
            assert_eq!(
                &memory.font_rom[chargraph8_base..chargraph8_base + 8],
                expected_chargraph8.as_slice(),
                "chargraph8 mismatch for char 0x{char_code:02X}",
            );
        }
    }

    #[test]
    fn load_font_rom_keeps_ank8_bytes_separate_from_chargraph8_bytes() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801VM, 0);
        let data = test_v98_font_rom_data();
        memory.load_font_rom(&data);

        for &char_code in &[0x00u8, 0x34, 0xA5, 0xF2] {
            let ank8_base = 0x82000 + usize::from(char_code) * 16;
            let source_offset = usize::from(char_code) * 8;
            assert_eq!(
                &memory.font_rom[ank8_base..ank8_base + 8],
                &data[source_offset..source_offset + 8],
                "ANK8 bytes changed by chargraph generation for char 0x{char_code:02X}",
            );
        }
    }

    #[test]
    fn load_font_rom_applies_f2_nec_patch_to_chargraph_banks() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801VM, 0);
        let data = test_v98_font_rom_data();
        memory.load_font_rom(&data);

        let char_code = 0xF2u8;
        let chargraph16_base = 0x81000 + usize::from(char_code) * 16;
        assert_eq!(memory.font_rom[chargraph16_base], 0);
        assert_eq!(memory.font_rom[chargraph16_base + 1], 0);
        let expected_chargraph16 = expected_chargraph16_bytes(char_code);
        assert_eq!(
            memory.font_rom[chargraph16_base + 2],
            expected_chargraph16[2]
        );

        let chargraph8_base = 0x82000 + usize::from(char_code) * 16 + 8;
        assert_eq!(memory.font_rom[chargraph8_base], 0);
        let expected_chargraph8 = expected_chargraph8_bytes(char_code);
        assert_eq!(memory.font_rom[chargraph8_base + 1], expected_chargraph8[1]);
    }

    #[test]
    fn shadow_ram_not_allocated_for_v30() {
        let memory = Pc9801Memory::new(MachineModel::PC9801VM, 0);
        assert!(memory.state.shadow_ram.is_none());
    }

    #[test]
    fn shadow_ram_not_allocated_for_i286() {
        let memory = Pc9801Memory::new(MachineModel::PC9801VX, 0x100000);
        assert!(memory.state.shadow_ram.is_none());
    }

    /// Returns a 96 KB ROM image with a distinct byte at its first and last offset.
    fn marked_rom() -> Vec<u8> {
        let mut rom = vec![0x00u8; BIOS_ROM_SIZE];
        rom[0] = 0x5A;
        rom[BIOS_ROM_SIZE - 1] = 0xA5;
        rom
    }

    #[test]
    fn vx_reads_the_bios_rom_at_both_high_images() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801VX, 0x400000);
        memory.load_rom(&marked_rom());
        for start in [HIGH_BIOS_ROM_IMAGE_START, A20_MASKED_BIOS_ROM_IMAGE_START] {
            assert_eq!(memory.read_byte(start), 0x5A, "{start:06X}");
            assert_eq!(memory.read_byte(start - 1), 0xFF, "{start:06X}");
        }
        assert_eq!(memory.read_byte(HIGH_BIOS_ROM_IMAGE_END), 0xA5);
        assert_eq!(memory.read_byte(A20_MASKED_BIOS_ROM_IMAGE_END), 0xA5);
    }

    #[test]
    fn vx_ignores_writes_to_the_high_bios_rom_images() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801VX, 0x400000);
        memory.load_rom(&marked_rom());
        memory.write_byte(HIGH_BIOS_ROM_IMAGE_START, 0x11);
        memory.write_byte(A20_MASKED_BIOS_ROM_IMAGE_END, 0x22);
        assert_eq!(memory.read_byte(HIGH_BIOS_ROM_IMAGE_START), 0x5A);
        assert_eq!(memory.read_byte(BIOS_ROM_START), 0x5A);
        assert_eq!(memory.read_byte(A20_MASKED_BIOS_ROM_IMAGE_END), 0xA5);
    }

    #[test]
    fn ra_has_no_high_bios_rom_image() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0xC00000);
        memory.load_rom(&marked_rom());
        assert_eq!(memory.read_byte(HIGH_BIOS_ROM_IMAGE_START), 0xFF);
        assert_eq!(memory.read_byte(A20_MASKED_BIOS_ROM_IMAGE_START), 0xFF);
    }

    #[test]
    fn shadow_ram_allocated_for_i386() {
        let memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        assert!(memory.state.shadow_ram.is_some());
        assert_eq!(BIOS_ROM_SIZE, 0x18000);
    }

    #[test]
    fn shadow_ram_reads_rom_by_default() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        let mut rom = vec![0xFFu8; 0x18000];
        rom[0] = 0xAB;
        memory.load_rom(&rom);
        assert_eq!(memory.read_byte(0xE8000), 0xAB);
    }

    #[test]
    fn shadow_ram_reads_ram_when_selected() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        let mut rom = vec![0xFFu8; 0x18000];
        rom[0] = 0xAB;
        memory.load_rom(&rom);
        memory.state.shadow_ram.as_mut().unwrap()[0] = 0xCD;
        memory.set_shadow_control(0x02);
        assert_eq!(memory.read_byte(0xE8000), 0xCD);
    }

    #[test]
    fn shadow_ram_write_goes_to_ram_when_selected() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        memory.load_rom(&vec![0xFFu8; 0x18000]);
        memory.set_shadow_control(0x02);
        memory.write_byte(0xE8000, 0x42);
        assert_eq!(memory.state.shadow_ram.as_ref().unwrap()[0], 0x42);
        assert_eq!(memory.rom[0], 0xFF);
    }

    #[test]
    fn shadow_ram_write_works_regardless_of_read_select() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        memory.load_rom(&vec![0xFFu8; 0x18000]);
        // shadow_control=0x00 (bit 1=0, ROM reads) - writes should still go to shadow RAM.
        memory.write_byte(0xE8000, 0x42);
        assert_eq!(memory.state.shadow_ram.as_ref().unwrap()[0], 0x42);
        // Reads still return ROM data (bit 1 not set).
        assert_eq!(memory.read_byte(0xE8000), 0xFF);
    }

    #[test]
    fn shadow_ram_rom_to_ram_copy_sequence() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        let mut rom = vec![0xFFu8; 0x18000];
        rom[0] = 0xAA;
        rom[0x17FFF] = 0xBB;
        memory.load_rom(&rom);

        // Step 1: Read ROM byte while in ROM-read mode (bit 1=0).
        let val_start = memory.read_byte(0xE8000);
        let val_end = memory.read_byte(0xFFFFF);
        assert_eq!(val_start, 0xAA);
        assert_eq!(val_end, 0xBB);

        // Step 2: Write to same address - goes to shadow RAM (bit 1 still 0).
        memory.write_byte(0xE8000, val_start);
        memory.write_byte(0xFFFFF, val_end);

        // Step 3: Switch to RAM-read mode (set bit 1).
        memory.set_shadow_control(0x02);

        // Step 4: Reads now return shadow RAM contents (the copied values).
        assert_eq!(memory.read_byte(0xE8000), 0xAA);
        assert_eq!(memory.read_byte(0xFFFFF), 0xBB);
    }

    #[test]
    fn shadow_ram_covers_full_bios_range() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        memory.set_shadow_control(0x02);
        memory.write_byte(0xE8000, 0x11);
        memory.write_byte(0xFFFFF, 0x22);
        // Writes always go to shadow RAM for the full E8000-FFFFF range.
        assert_eq!(memory.state.shadow_ram.as_ref().unwrap()[0], 0x11);
        assert_eq!(memory.state.shadow_ram.as_ref().unwrap()[0x17FFF], 0x22);
        // Reads from E8000-F7FFF come from shadow RAM.
        assert_eq!(memory.read_byte(0xE8000), 0x11);
        // Reads from F8000-FFFFF come from ROM (bank-switched region),
        // not shadow RAM, so bank switching via port 043D still works.
        assert_eq!(memory.read_byte(0xFFFFF), 0x00);
    }

    #[test]
    fn the_sound_rom_of_a_c_bus_board_ignores_the_memory_enable_register() {
        let mut memory = Pc9801Memory::new(MachineModel::PC9801RA, 0x100000);
        memory.load_sound_rom(None);
        for shadow_control in [0x00, 0x46, 0x80] {
            memory.set_shadow_control(shadow_control);
            assert_eq!(memory.read_byte(0xCEE00), 0x01, "{shadow_control:#04X}");
            assert_eq!(memory.read_byte(0xCEE04), 0xD2, "{shadow_control:#04X}");
            assert!(memory.maps_expansion_area(0xCC000), "{shadow_control:#04X}");
        }
    }
}
