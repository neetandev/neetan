//! # Zilog Z80 CPU emulation
//!
//! The core is verified with the Z80 [SingleStepTests](https://github.com/SingleStepTests/)
//! and is cycle-count accurate per instruction: registers, the internal Q, P and WZ latches,
//! flags, memory, I/O and the total cycle count of every instruction match the test files.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(clippy::unnecessary_wraps)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod z80;

pub use z80::{Z80, Z80Flags, Z80Model, Z80State};

pub(crate) const PENDING_IRQ: u8 = 0x01;
pub(crate) const PENDING_NMI: u8 = 0x02;
