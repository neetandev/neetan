//! Cycle-exact, microcode based Intel 8088 and 8086 CPU core ported from the microcoded 808X core
//! by Daniel Balsom.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus_bridge;
mod host;
mod intel808x;
mod prefetch_queue;
mod types;

pub use host::Host;
pub use intel808x::{CycleSnapshot, Intel808x, Intel808xModel, Intel808xState};
pub use prefetch_queue::{PREFETCH_QUEUE_CAPACITY, PrefetchEntry, PrefetchQueue};
pub use types::{BusStatus, QueueReadState, Register, TState};
