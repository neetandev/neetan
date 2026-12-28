//! Hardware device emulations for the emulated machines' peripherals.

#![warn(missing_docs)]
#![deny(unsafe_code)]

extern crate alloc;

#[cfg(test)]
use test_support::allocation::CountingAllocator;

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[cfg(test)]
mod test_kernels;

/// Adds direct capture and restore accessors to a state-backed device.
///
/// Use this only when the device's `state` field is its complete authoritative
/// state and replacement needs no validation, resource rebinding, or derived
/// data rebuild.
macro_rules! impl_simple_state_accessors {
    ($device:ty, $state:ty) => {
        impl $device {
            /// Captures the complete device state.
            pub fn capture_state(&self) -> $state {
                self.state.clone()
            }

            /// Restores the complete device state.
            pub fn restore_state(&mut self, state: $state) {
                self.state = state;
            }
        }
    };
}

pub mod at_dma;
pub mod beeper;
pub mod bios;
pub mod cassette;
pub mod cd_audio;
pub mod cdrom;
pub mod cdrom_pc88;
pub mod cdrom_towns;
pub mod cgrom;
pub mod cgrom_pc88va;
pub mod crtc_x68k;
pub mod cs4031;
pub mod disk;
pub mod disk_backend;
pub mod disk_hle;
pub mod display_control;
pub mod egc;
pub mod eight_bit_dac;
pub mod electronic_volume_towns;
pub mod extended_sdip;
pub mod fdd320_ppi;
pub mod fdd640k_hle;
pub mod fdd_x68k;
pub mod floppy;
pub mod floppy_drive;
pub mod floppy_presence;
pub mod ga1280a;
pub mod gameport;
pub mod gameport_towns;
pub mod graphics_access_pc88va;
pub mod grcg;
pub mod hd63450_dmac;
pub mod hd6845_crtc;
pub mod i8042_kbc;
pub mod i8214_pic;
pub mod i8237_dma;
pub mod i8251_keyboard;
pub mod i8251_serial;
pub mod i8253_pit;
pub mod i8255;
pub mod i8255_mouse_ppi;
pub mod i8255_system_ppi;
pub mod i8257_dma;
pub mod i8259a_pic;
pub mod ide;
pub mod ins8250_uart;
mod joystick_ports;
pub mod kanji_rom_fm7;
pub mod keyboard_fm7;
pub mod keyboard_pc88va;
pub mod keyboard_towns;
pub mod keyboard_x68k;
pub mod mb61vh010_alu;
pub mod mc146818_rtc;
pub mod mc68901_mfp;
mod media_identity;
pub mod mouse_fm7;
pub mod mouse_pc88va;
pub mod mouse_serial;
pub mod mouse_x1;
pub mod mouse_x68k;
pub mod mpu401;
pub mod msm58321_rtc;
pub mod msm6258;
pub mod msx_audio;
#[cfg(feature = "mt32")]
pub mod mt32;
pub mod one_bit_dac;
pub mod opn_fm;
pub mod palette;
pub mod palette_pc88;
pub mod pc80s31k;
pub mod pegc;
pub mod printer;
pub mod psg;
pub mod rf5c68;
pub mod rp5c01;
pub mod rp5c15_rtc;
pub mod sasi;
#[cfg(feature = "sc55")]
pub mod sc55;
pub mod scc;
pub mod scsi;
pub mod sdip;
pub mod setup_settings;
pub mod sgp_pc88va;
pub mod sound_blaster_16;
pub mod soundboard_14;
pub mod soundboard_26k;
pub mod soundboard_86;
pub mod soundboard_amd98;
pub mod soundboard_fm7;
pub mod soundboard_ii;
pub mod soundboard_opm;
pub mod sprite_towns;
pub mod sprite_x68k;
mod ssg_sound;
pub mod subcontroller_pc6000;
pub mod subcontroller_x1;
pub mod system_port_pc88va;
pub mod timer_towns;
pub mod tsp_pc88va;
pub mod upd3301_crtc;
pub mod upd4990a_rtc;
pub mod upd52611_crtc;
pub mod upd71071_dma;
pub mod upd7220_gdc;
pub mod upd765a_fdc;
pub mod upd7752;
pub mod vga;
pub mod video_controller_x68k;
pub mod video_fm7;
pub mod video_msx;
pub mod video_pc88va;
pub mod video_towns;
pub mod video_x1;
pub mod wd17xx_fdc;
pub mod ym3802;
pub mod z80_ctc;
pub mod z80_dma;
pub mod z80_sio;
pub mod z8530;
