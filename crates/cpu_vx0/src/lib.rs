//! Cycle-exact, microcode based NEC V20 and V30 CPU core ported from the microcoded VX0 core
//! by Daniel Balsom.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus_bridge;
mod host;
mod necvx0;
mod types;

pub use host::Host;
pub use necvx0::{CycleSnapshot, NecVx0, NecVx0Model, NecVx0State};
pub use types::{BusStatus, QueueReadState, Register, TState};
