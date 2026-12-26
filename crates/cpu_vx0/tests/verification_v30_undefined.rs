#![cfg(feature = "verification")]
//! SingleStepTests V30 suites of the undefined opcodes and operand forms in cycle mode:
//! registers, the full FLAGS word,
//! final RAM, the ordered operand and I/O transfers and the pins and queue status of every
//! clock.

#[macro_use]
mod common;

/// Files of the directory undefined/core.
mod core {
    suite_files! {
        V30, "V30", "v30/v1/full/undefined/core";
        op_0f21 => "0F21",
        op_0f23 => "0F23",
        op_0f24 => "0F24",
        op_0f25 => "0F25",
        op_0f27 => "0F27",
        op_0f30 => "0F30",
        op_0f31 => "0F31",
        op_0f32 => "0F32",
        op_0f34 => "0F34",
        op_0f35 => "0F35",
        op_0f36 => "0F36",
        op_0f37 => "0F37",
        op_0f38 => "0F38",
        op_0f39 => "0F39",
        op_0f3b => "0F3B",
        op_0f3c => "0F3C",
        op_63 => "63",
        op_8c => "8C",
        op_8d => "8D",
        op_8e => "8E",
        op_8f => "8F",
        op_d6 => "D6",
        op_f6_1 => "F6.1",
        op_f7_1 => "F7.1",
        op_fe_2 => "FE.2",
        op_fe_3 => "FE.3",
        op_fe_4 => "FE.4",
        op_fe_5 => "FE.5",
        op_fe_6 => "FE.6",
        op_fe_7 => "FE.7",
        op_ff_0 => "FF.0",
        op_ff_7 => "FF.7",
    }
}

/// Files of the directory undefined/long.
mod long {
    suite_files! {
        V30, "V30", "v30/v1/full/undefined/long";
        op_0f20 => "0F20",
        op_0f22 => "0F22",
        op_0f26 => "0F26",
        op_0f33 => "0F33",
        op_0f3a => "0F3A",
    }
}

/// Files of the directory undefined/tin.
mod tin {
    suite_files! {
        V30, "V30", "v30/v1/full/undefined/tin";
        op_a4 => "A4",
    }
}
