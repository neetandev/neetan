#![cfg(feature = "verification")]
//! SingleStepTests V30 supplemental suites in cycle mode: registers, the full FLAGS word,
//! final RAM, the ordered operand and I/O transfers and the pins and queue status of every
//! clock.

#[macro_use]
mod common;

/// Files of the directory supplemental/ea.
mod ea {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/ea";
        op_01 => "01",
        op_89 => "89",
        op_8a => "8A",
        op_8b => "8B",
        op_8c => "8C",
    }
}

/// Files of the directory supplemental/handler.
mod handler {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/handler";
        op_0f20 => "0F20",
    }
}

/// Files of the directory supplemental/hlt.
mod hlt {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/hlt";
        op_f4 => "F4",
    }
}

/// Files of the directory supplemental/k_selection.
mod k_selection {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/k_selection";
        op_0f10 => "0F10",
        op_0f11 => "0F11",
        op_0f12 => "0F12",
        op_0f13 => "0F13",
        op_0f14 => "0F14",
        op_0f15 => "0F15",
        op_0f16 => "0F16",
        op_0f17 => "0F17",
        op_0f18 => "0F18",
        op_0f19 => "0F19",
        op_0f1a => "0F1A",
        op_0f1b => "0F1B",
        op_0f1c => "0F1C",
        op_0f1d => "0F1D",
        op_0f1e => "0F1E",
        op_0f1f => "0F1F",
        op_0f20 => "0F20",
        op_0f22 => "0F22",
        op_0f26 => "0F26",
        op_27 => "27",
        op_2f => "2F",
        op_37 => "37",
        op_3f => "3F",
        op_99 => "99",
    }
}

/// Files of the directory supplemental/large_counts.
mod large_counts {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/large_counts";
        op_c0_0 => "C0.0",
        op_c0_1 => "C0.1",
        op_c0_2 => "C0.2",
        op_c0_3 => "C0.3",
        op_c0_4 => "C0.4",
        op_c0_5 => "C0.5",
        op_c0_6 => "C0.6",
        op_c0_7 => "C0.7",
        op_c1_0 => "C1.0",
        op_c1_1 => "C1.1",
        op_c1_2 => "C1.2",
        op_c1_3 => "C1.3",
        op_c1_4 => "C1.4",
        op_c1_5 => "C1.5",
        op_c1_6 => "C1.6",
        op_c1_7 => "C1.7",
        op_c8 => "C8",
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
}

/// Files of the directory supplemental/sequences.
mod sequences {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/sequences";
        op_01 => "01",
        op_04 => "04",
        op_0f18 => "0F18",
        op_0f1a => "0F1A",
        op_0f1c => "0F1C",
        op_0f1e => "0F1E",
        op_0f20 => "0F20",
        op_0f22 => "0F22",
        op_0f26 => "0F26",
        op_27 => "27",
        op_2f => "2F",
        op_37 => "37",
        op_3c => "3C",
        op_3f => "3F",
        op_50 => "50",
        op_58 => "58",
        op_5b => "5B",
        op_6c => "6C",
        op_6d => "6D",
        op_6e => "6E",
        op_6f => "6F",
        op_72 => "72",
        op_74 => "74",
        op_75 => "75",
        op_8b => "8B",
        op_99 => "99",
        op_9d => "9D",
        op_a4 => "A4",
        op_a6 => "A6",
        op_a8 => "A8",
        op_ae => "AE",
        op_ce => "CE",
        op_cf => "CF",
        op_d4 => "D4",
        op_d7 => "D7",
        op_ec => "EC",
        op_f5 => "F5",
        op_f6_7 => "F6.7",
        op_f7_5 => "F7.5",
        op_f8 => "F8",
        op_ff_0 => "FF.0",
    }
}

/// Files of the directory supplemental/tin.
mod tin {
    suite_files! {
        V30, "V30", "v30/v1/full/supplemental/tin";
        op_07 => "07",
        op_17 => "17",
        op_1f => "1F",
        op_8c => "8C",
        op_8e => "8E",
        op_9b => "9B",
        op_9d => "9D",
        op_a4 => "A4",
        op_a6 => "A6",
        op_cf => "CF",
        op_fb => "FB",
    }
}
