//! FM Towns machine family.
//!
//! # Acknowledgement
//!
//! This crate relied heavily on the hardware information and errata provided by the Tsugaru project
//! for its implementation.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
use test_support::allocation::CountingAllocator;

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

mod bus;
mod config;
mod machine;
mod memory;
mod rom;
mod scheduler;
mod serial_rom;

pub use bus::TownsBus;
pub use config::{ClockConfig, TownsBootDevice, TownsModel, TownsPadType};
pub use machine::{TownsMachine, build_automated_machine, build_untraced_machine};
pub use rom::{
    LoadedRoms, TownsFirmware, load_rom_set, load_rom_set_from_index, scan_rom_directory,
};
pub use rom_loader::RomError;
