//! Kernel requests for the sound tests.

use step_synthesis::{Clock, Rate, SampleSource, StereoMixer};

/// Creates a mixer at the start of the output whose selection holds the kernels of `rates`.
pub(crate) fn mixer_with_kernels(rates: &[Rate]) -> StereoMixer {
    let mut mixer = StereoMixer::default();
    let start = mixer.capture_state();
    mixer.open_block(Clock::new(Rate::from_hertz(1_000)).time(1));
    for &rate in rates {
        SampleSource::new(rate, Clock::new(rate).time(0)).write_mono(&mut mixer, [1.0; 2], &[0.0]);
    }
    mixer
        .restore_state(start)
        .expect("the start state of the mixer is valid");
    mixer
}
