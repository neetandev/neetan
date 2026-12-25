//! PC-9801-09-style 640KB FDD BIOS extension of the PC-9801F.
//!
//! The controller exposes a generated expansion ROM at 0xD6000 and latches the
//! trap writes of that ROM. The ROM runs the floppy calls in steps on the FDC.
//! The machine bus decides the steps, because they need access to guest memory
//! and the FDC.

use std::cell::Cell;

save_state::runtime_state! {
/// Complete 640 KB floppy BIOS HLE trap state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fdd640kHleState {
    rom_installed: bool,
    pending_trap: Option<u8>,
    yield_requested: bool,
}}

/// Size of the 640KB FDD expansion ROM window mapped at 0xD6000.
pub const ROM_SIZE: usize = 4096;

/// Segment of the expansion ROM window.
pub const ROM_SEGMENT: u16 = 0xD600;

/// I/O port used by the generated ROM to request Rust-side HLE dispatch.
pub const TRAP_PORT: u16 = 0x07ED;

/// Trap value of the next step of a floppy call.
pub const TRAP_FLOPPY_STEP: u8 = 0x01;

/// Trap value of the 640 KB FDC interrupt.
pub const TRAP_INTERRUPT_640K: u8 = 0x12;

/// Trap value of the 1 MB FDC interrupt.
pub const TRAP_INTERRUPT_1MB: u8 = 0x13;

/// Offset of the near pointers to the 640 KB format tables in the ROM.
pub const FORMAT_TABLES_640K_OFFSET: u16 = 0x0030;

/// Offset of the near pointers to the 1 MB format tables in the ROM.
pub const FORMAT_TABLES_1MB_OFFSET: u16 = 0x0058;

/// Offset of the word with the offset of the 640 KB FDC interrupt handler.
const INTERRUPT_HANDLER_640K_WORD: usize = 0x0080;

/// Offset of the word with the offset of the 1 MB FDC interrupt handler.
const INTERRUPT_HANDLER_1MB_WORD: usize = 0x0082;

/// 4096-byte PC-9801-09-style expansion ROM image.
static ROM_IMAGE: &[u8; ROM_SIZE] = include_bytes!("../../../utils/fdd_640k/fdd_640k.rom");

/// PC-9801-09-style 640KB FDD BIOS HLE controller.
#[derive(Debug)]
pub struct Fdd640kHle {
    rom_installed: bool,
    pending_trap: Option<u8>,
    yield_requested: Cell<bool>,
}

impl Default for Fdd640kHle {
    fn default() -> Self {
        Self::new()
    }
}

impl Fdd640kHle {
    /// Creates an idle controller with no expansion ROM installed.
    pub fn new() -> Self {
        Self {
            rom_installed: false,
            pending_trap: None,
            yield_requested: Cell::new(false),
        }
    }

    /// Captures the complete floppy HLE trap state.
    pub fn capture_state(&self) -> Fdd640kHleState {
        Fdd640kHleState {
            rom_installed: self.rom_installed,
            pending_trap: self.pending_trap,
            yield_requested: self.yield_requested.get(),
        }
    }

    /// Restores the complete floppy HLE trap state.
    pub fn restore_state(&mut self, state: Fdd640kHleState) {
        self.rom_installed = state.rom_installed;
        self.pending_trap = state.pending_trap;
        self.yield_requested.set(state.yield_requested);
    }

    /// Installs the generated expansion ROM.
    pub fn install_rom(&mut self) {
        self.rom_installed = true;
    }

    /// Returns whether the expansion ROM is installed.
    pub fn rom_installed(&self) -> bool {
        self.rom_installed
    }

    /// Reads a byte from the generated expansion ROM at the given offset.
    pub fn read_rom_byte(&self, offset: usize) -> u8 {
        if self.rom_installed {
            ROM_IMAGE[offset]
        } else {
            0xFF
        }
    }

    /// Returns the offset of the ROM handler for the interrupt of the 1 MB or the
    /// 640 KB FDC.
    pub fn interrupt_handler_offset(is_1mb: bool) -> u16 {
        let word = if is_1mb {
            INTERRUPT_HANDLER_1MB_WORD
        } else {
            INTERRUPT_HANDLER_640K_WORD
        };
        u16::from_le_bytes([ROM_IMAGE[word], ROM_IMAGE[word + 1]])
    }

    /// Writes a trap value to the trap port and requests HLE dispatch.
    pub fn write_trap_port(&mut self, value: u8) {
        self.pending_trap = Some(value);
        self.yield_requested.set(true);
    }

    /// Returns true if an HLE trap is pending.
    pub fn hle_pending(&self) -> bool {
        self.pending_trap.is_some()
    }

    /// Returns and clears the value of the pending HLE trap.
    pub fn take_pending_trap(&mut self) -> Option<u8> {
        self.pending_trap.take()
    }

    /// Returns and clears the yield-requested flag.
    pub fn take_yield_requested(&self) -> bool {
        self.yield_requested.replace(false)
    }
}
