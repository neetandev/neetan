mod common;

mod golden {
    include!("golden/ym2203_fidelity.rs");
}

use common::harness::*;

#[test]
fn fm_samples_match_at_every_rate_of_the_golden_data() {
    for (rate, expected) in [
        (GoldenRate::Max, golden::FIDELITY_MAX),
        (GoldenRate::Med, golden::FIDELITY_MED),
        (GoldenRate::Min, golden::FIDELITY_MIN),
    ] {
        let mut chip = setup_ym2203(rate);
        setup_ym2203_simple_tone(&mut chip, 0, 7, 0);
        key_on_2203(&mut chip, 0);
        let samples = generate_4(&mut chip, expected.len());
        assert_samples_4(&samples, expected);
    }
}
