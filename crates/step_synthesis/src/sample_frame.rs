//! Sample types of the logs.

use crate::{LevelSource, SampleSource, StereoMixer};

/// Sample with one level for both output channels or with a level for each channel.
pub trait SampleFrame: Copy + save_state::RuntimeState {
    /// Gain that keeps the levels.
    const FULL_GAIN: Self;

    /// Returns the levels times the gain of their channels.
    fn scaled(self, gain: Self) -> Self;

    /// Returns whether all levels are finite.
    fn is_finite(self) -> bool;

    /// Writes the next samples of `source` into the open block of `mixer`.
    fn write_samples(
        source: &mut SampleSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        samples: &[Self],
    );

    /// Writes level changes of `source` into the open block of `mixer`.
    fn write_changes(
        source: &mut LevelSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        changes: impl IntoIterator<Item = (u64, Self)>,
    );
}

impl SampleFrame for f32 {
    const FULL_GAIN: Self = 1.0;

    fn scaled(self, gain: Self) -> Self {
        self * gain
    }

    fn is_finite(self) -> bool {
        self.is_finite()
    }

    fn write_samples(
        source: &mut SampleSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        samples: &[Self],
    ) {
        source.write_mono(mixer, gain, samples);
    }

    fn write_changes(
        source: &mut LevelSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        changes: impl IntoIterator<Item = (u64, Self)>,
    ) {
        source.write_mono(mixer, gain, changes);
    }
}

impl SampleFrame for [f32; 2] {
    const FULL_GAIN: Self = [1.0; 2];

    fn scaled(self, gain: Self) -> Self {
        [self[0] * gain[0], self[1] * gain[1]]
    }

    fn is_finite(self) -> bool {
        self.into_iter().all(f32::is_finite)
    }

    fn write_samples(
        source: &mut SampleSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        samples: &[Self],
    ) {
        source.write_stereo(mixer, gain, samples);
    }

    fn write_changes(
        source: &mut LevelSource,
        mixer: &mut StereoMixer,
        gain: [f32; 2],
        changes: impl IntoIterator<Item = (u64, Self)>,
    ) {
        source.write_stereo(mixer, gain, changes);
    }
}
