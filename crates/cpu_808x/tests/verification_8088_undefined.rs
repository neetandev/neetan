#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 undefined core suite in cycle mode: reserved ModR/M encodings and
//! undefined register forms, compared in registers, the full FLAGS word, final RAM, the
//! ordered operand and I/O transfers and the pins and queue status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/full/undefined/core";
    op_8c => "8C",
    op_8d => "8D",
    op_8e => "8E",
    op_8f => "8F",
    op_c4 => "C4",
    op_c5 => "C5",
    op_c6 => "C6",
    op_c7 => "C7",
    op_fe_2 => "FE.2",
    op_fe_3 => "FE.3",
    op_fe_4 => "FE.4",
    op_fe_5 => "FE.5",
    op_fe_6 => "FE.6",
    op_fe_7 => "FE.7",
    op_ff_3 => "FF.3",
    op_ff_5 => "FF.5",
}
