//! One-bit audio output with exact level changes.

use step_synthesis::{Clock, LevelLog, StereoMixer};

/// Level of the high output.
const FULL_SCALE_LEVEL: f32 = 1.0;

save_state::runtime_state! {
/// Complete one-bit DAC state.
#[derive(Debug, Clone)]
pub struct OneBitDacState {
    high: bool,
    log: LevelLog<f32>,
}}

/// One-bit DAC. The low output is silent.
#[derive(Debug, Clone)]
pub struct OneBitDac {
    high: bool,
    log: LevelLog<f32>,
}

impl OneBitDac {
    /// Creates a low one-bit output. `cycle_clock` is the clock of the level changes.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            high: false,
            log: LevelLog::new(cycle_clock),
        }
    }

    /// Current output level.
    pub const fn high(&self) -> bool {
        self.high
    }

    /// Changes the output level at `cycle`.
    pub fn set_high(&mut self, high: bool, cycle: u64) {
        if high != self.high {
            self.high = high;
            self.log
                .push(cycle, if high { FULL_SCALE_LEVEL } else { 0.0 });
        }
    }

    /// Writes the sound of the open block of `mixer` with `gain`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.log.write(mixer, [gain; 2]);
    }

    /// Captures the output level and the waiting changes.
    pub fn capture_state(&self) -> OneBitDacState {
        OneBitDacState {
            high: self.high,
            log: self.log.clone(),
        }
    }

    /// Restores the output level and the waiting changes.
    pub fn restore_state(
        &mut self,
        state: OneBitDacState,
    ) -> Result<(), save_state::StateValidationError> {
        self.log.restore_state(state.log)?;
        self.high = state.high;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use step_synthesis::Rate;

    use super::*;

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(3_579_545));

    fn read_block(dac: &mut OneBitDac, mixer: &mut StereoMixer, end_cycle: u64) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        dac.write(mixer, 0.5);
        let mut output = vec![0.0; 4_096];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    #[test]
    fn high_output_has_the_gain_and_low_output_is_silent() {
        let mut mixer = StereoMixer::default();
        let mut dac = OneBitDac::new(CYCLE_CLOCK);
        dac.set_high(true, 10_000);
        assert!(dac.high());
        let high = read_block(&mut dac, &mut mixer, 40_000);
        assert_eq!(high[..100], [0.0; 100]);
        assert_eq!(high[high.len() - 1], 0.5);
        dac.set_high(false, 40_000);
        let low = read_block(&mut dac, &mut mixer, 80_000);
        assert_eq!(low[low.len() - 1], 0.0);
    }

    #[test]
    fn save_state_keeps_the_waiting_changes() {
        let mut mixer = StereoMixer::default();
        let mut dac = OneBitDac::new(CYCLE_CLOCK);
        dac.set_high(true, 5_000);
        read_block(&mut dac, &mut mixer, 5_100);
        dac.set_high(false, 9_000);
        dac.set_high(true, 12_345);

        let encoded = save_state::encode_runtime_state(&dac.capture_state());
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = OneBitDac::new(CYCLE_CLOCK);
        restored.restore_state(decoded).unwrap();
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();

        assert!(restored.high());
        assert_eq!(
            read_block(&mut restored, &mut restored_mixer, 40_000),
            read_block(&mut dac, &mut mixer, 40_000)
        );
    }
}
