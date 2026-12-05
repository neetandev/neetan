//! Clock-exact Harris 80C286 CPU core that executes the extracted microcode of the chip.
//!
//! The microcode ROM (CROM) and the PLAs are generated into Rust by `codegen/generate_286.py`
//! from the raw bit extractions of the x86_microcode project by Daniel Balsom.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bus_bridge;
mod host;
mod intel286;
mod types;

pub use host::Host;
pub use intel286::{CycleSnapshot, IU_TO_EU_CLOCKS, Intel286, Intel286State};
pub use types::{
    BusStatus, CACHE_BANK_COUNT, CS_CACHE, CpuState, DS_CACHE, DescriptorCache, ES_CACHE, Field,
    GDTR_CACHE, IDTR_CACHE, LDTR_CACHE, SS_CACHE, StopReason, TR_CACHE, TState, UnimplementedPath,
    UnknownWord,
};
