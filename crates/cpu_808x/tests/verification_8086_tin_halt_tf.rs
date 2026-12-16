#![cfg(feature = "verification")]
//! SingleStepTests 8086 v2 TIN HLT TF suite in cycle mode: HLT after POPF, POP SS, MOV SS,AX
//! and NOP with the trap flag set and INTR or NMI asserted around the HALT bus cycle, compared
//! in registers, the full FLAGS word, final RAM, the ordered operand and I/O transfers and the
//! pins and queue status of every clock.

#[macro_use]
mod common;

suite_files! {
    I8086, "8086", "8086/v2/full/tin_halt_tf";
    op_f4 => "F4",
}
