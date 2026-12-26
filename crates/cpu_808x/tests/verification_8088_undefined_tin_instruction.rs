#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 undefined TIN instruction suite in cycle mode: reserved ModR/M
//! encodings with the trap flag, INTR and NMI asserted one clock before the first byte of the
//! instruction, compared in registers, the full FLAGS word, final RAM, the ordered operand and
//! I/O transfers and the pins and queue status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/full/undefined/tin_instruction";
    op_8c => "8C",
    op_8e => "8E",
    op_8f => "8F",
    op_c6 => "C6",
    op_c7 => "C7",
}
