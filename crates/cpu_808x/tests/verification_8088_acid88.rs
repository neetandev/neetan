#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 Acid88 suite in cycle mode: prefetch and bus timing of instruction
//! sequences with READY, INTR and TEST driven as on an IBM XT with DRAM refresh, compared in
//! registers, the full FLAGS word, final RAM, the ordered operand and I/O transfers and the pins
//! and queue status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/acid88";
    acid88 => "acid88",
}
