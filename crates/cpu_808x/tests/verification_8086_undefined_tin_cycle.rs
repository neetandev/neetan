#![cfg(feature = "verification")]
//! SingleStepTests 8086 v2 undefined TIN cycle suite in cycle mode: reserved ModR/M encodings
//! with the trap flag, INTR and NMI asserted at any clock, compared in registers, the full FLAGS
//! word, final RAM, the ordered operand and I/O transfers and the pins and queue status of every
//! clock.

#[macro_use]
mod common;

suite_files! {
    I8086, "8086", "8086/v2/full/undefined/tin_cycle";
    op_8c => "8C",
    op_8e => "8E",
    op_8f => "8F",
    op_c6 => "C6",
    op_c7 => "C7",
}
