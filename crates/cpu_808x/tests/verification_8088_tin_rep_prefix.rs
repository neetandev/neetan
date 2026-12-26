#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 TIN REP prefix suite in cycle mode: interrupted and resumed string
//! instructions with several prefixes, compared in registers, the full FLAGS word, final RAM, the
//! ordered operand and I/O transfers and the pins and queue status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/full/tin_rep_prefix";
    op_a4 => "A4",
    op_a5 => "A5",
    op_a6 => "A6",
    op_a7 => "A7",
    op_aa => "AA",
    op_ab => "AB",
    op_ac => "AC",
    op_ad => "AD",
    op_ae => "AE",
    op_af => "AF",
}
