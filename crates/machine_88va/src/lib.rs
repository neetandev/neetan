//! PC-88VA2 emulation: a NEC V30 machine with a custom graphics chipset.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

extern crate alloc;

mod bus;
mod config;
mod machine;
mod memory;
mod memory_switch;
mod rom;
mod scheduler;

pub use bus::Pc88VaBus;
pub use config::{ClockConfig, Pc88VaModel};
pub use machine::{Pc88VaMachine, build_automated_machine, build_untraced_machine, reset_cpu};
pub use rom::{LoadedRoms, load_rom_set};
pub use rom_loader::RomError;
