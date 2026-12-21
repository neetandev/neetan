//! Levels of an SCC in single clocks.

use device::scc::Scc;
use step_synthesis::{Clock, Rate, StereoMixer};

/// Clock of a chip that holds every level until the output is settled.
pub const SLOW_CLOCK: Clock = Clock::new(Rate::from_hertz(240));
/// Output frames of one chip clock.
const FRAMES_PER_CLOCK: usize = 200;
/// Sum of the channel levels that has the output level 1.
const FULL_LEVEL: f32 = 1_024.0;

/// Plays `count` clocks and returns the sum of the channel levels in each of them.
pub fn collect<const VARIANT: u8>(scc: &mut Scc<VARIANT>, count: usize) -> Vec<i16> {
    let mut mixer = StereoMixer::default();
    mixer.open_block(SLOW_CLOCK.time(count as u64));
    scc.write_sound(&mut mixer, FULL_LEVEL);
    let mut output = vec![0.0; 2 * FRAMES_PER_CLOCK * count];
    assert_eq!(mixer.read(1.0, &mut output), output.len());
    output
        .chunks(2 * FRAMES_PER_CLOCK)
        .map(|frames| {
            let settled = frames[frames.len() - 1];
            assert!((settled - settled.round()).abs() < 0.01, "{settled}");
            settled.round() as i16
        })
        .collect()
}
