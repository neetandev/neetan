#![cfg(feature = "verification")]
//! SingleStepTests V30 WAIT suite in cycle mode: WAIT with the TEST input driven by the capture
//! board, compared in registers, the full FLAGS word,
//! final RAM, the ordered operand and I/O transfers and the pins and queue status of every
//! clock.

#[macro_use]
mod common;

suite_files! {
    V30, "V30", "v30/v1/full/wait";
    op_9b => "9B",
}
