//! Fujitsu FM-7 / FM-77AV emulation.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

extern crate alloc;

mod bus;
mod config;
mod interrupt;
mod machine;
mod memory;
mod rom;
mod scheduler;

pub use bus::{Fm7Bus, MainBusView, SubBusView};
pub use config::{BootMode, ClockConfig, Fm7Model, JoystickPortDevice};
pub use machine::{Fm7Machine, build_automated_machine, build_untraced_machine};
pub use rom::{LoadedRoms, load_rom_set, load_rom_set_from_index, scan_rom_directory};
pub use rom_loader::RomError;
