#![cfg(feature = "verification")]
//! SingleStepTests 8088 v3 supplemental suite in cycle mode: ADD AX,AX followed by DAS and the
//! shifts and rotates with a CL count of 64, 128 or 255, compared in registers, the full FLAGS
//! word, final RAM, the ordered operand and I/O transfers and the pins and queue status of every
//! clock.

#[macro_use]
mod common;

suite_files! {
    I8088, "8088", "8088/v3/full/supplemental";
    op_2f => "2F",
    op_d2_0 => "D2.0",
    op_d2_1 => "D2.1",
    op_d2_2 => "D2.2",
    op_d2_3 => "D2.3",
    op_d2_4 => "D2.4",
    op_d2_5 => "D2.5",
    op_d2_6 => "D2.6",
    op_d2_7 => "D2.7",
    op_d3_0 => "D3.0",
    op_d3_1 => "D3.1",
    op_d3_2 => "D3.2",
    op_d3_3 => "D3.3",
    op_d3_4 => "D3.4",
    op_d3_5 => "D3.5",
    op_d3_6 => "D3.6",
    op_d3_7 => "D3.7",
}
