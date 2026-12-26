#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 8088 MPH suite in cycle mode: the CPU test of the demo with the READY
//! levels of the DRAM refresh of an IBM XT and without wait states, compared in registers, the
//! full FLAGS word, final RAM, the ordered operand and I/O transfers and the pins and queue
//! status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/8088mph";
    refresh => "8088mph",
    without_wait_states => "8088mph_raw",
}
