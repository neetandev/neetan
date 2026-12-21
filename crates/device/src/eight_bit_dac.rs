//! Eight-bit audio output with exact level changes.

use step_synthesis::{Clock, LevelLog, StereoMixer};

/// Silent midpoint of an unsigned eight-bit sample.
const SILENT_LEVEL: u8 = 0x80;
/// Scale that converts an unsigned sample to the normalized range.
const SAMPLE_SCALE: f32 = 1.0 / SILENT_LEVEL as f32;

save_state::runtime_state! {
/// Complete eight-bit DAC state.
#[derive(Debug, Clone)]
pub struct EightBitDacState {
    level: u8,
    log: LevelLog<f32>,
}}

/// Eight-bit DAC with unsigned samples.
#[derive(Debug, Clone)]
pub struct EightBitDac {
    level: u8,
    log: LevelLog<f32>,
}

impl EightBitDac {
    /// Creates an eight-bit output at its silent midpoint. `cycle_clock` is the clock of
    /// the level changes.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            level: SILENT_LEVEL,
            log: LevelLog::new(cycle_clock),
        }
    }

    /// Current output level.
    pub const fn level(&self) -> u8 {
        self.level
    }

    /// Changes the output level at `cycle`.
    pub fn set_level(&mut self, level: u8, cycle: u64) {
        if level != self.level {
            self.level = level;
            let sample = f32::from(level) - f32::from(SILENT_LEVEL);
            self.log.push(cycle, sample * SAMPLE_SCALE);
        }
    }

    /// Writes the sound of the open block of `mixer` with `gain`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.log.write(mixer, [gain; 2]);
    }

    /// Captures the output level and the waiting changes.
    pub fn capture_state(&self) -> EightBitDacState {
        EightBitDacState {
            level: self.level,
            log: self.log.clone(),
        }
    }

    /// Restores the output level and the waiting changes.
    pub fn restore_state(
        &mut self,
        state: EightBitDacState,
    ) -> Result<(), save_state::StateValidationError> {
        self.log.restore_state(state.log)?;
        self.level = state.level;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use step_synthesis::Rate;

    use super::*;

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(3_579_545));

    fn read_block(dac: &mut EightBitDac, mixer: &mut StereoMixer, end_cycle: u64) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        dac.write(mixer, 0.5);
        let mut output = vec![0.0; 4_096];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    #[test]
    fn levels_are_relative_to_the_silent_midpoint() {
        let mut mixer = StereoMixer::default();
        let mut dac = EightBitDac::new(CYCLE_CLOCK);
        let mut end_cycle = 0;
        for (level, expected) in [
            (0x80, 0.0),
            (0xFF, 0.5 * 127.0 / 128.0),
            (0x00, -0.5),
            (0x40, -0.25),
            (0x80, 0.0),
        ] {
            dac.set_level(level, end_cycle);
            assert_eq!(dac.level(), level);
            end_cycle += 40_000;
            let output = read_block(&mut dac, &mut mixer, end_cycle);
            assert_eq!(output[output.len() - 1], expected);
        }
    }

    #[test]
    fn save_state_keeps_the_waiting_changes() {
        let mut mixer = StereoMixer::default();
        let mut dac = EightBitDac::new(CYCLE_CLOCK);
        dac.set_level(0xFF, 5_000);
        read_block(&mut dac, &mut mixer, 5_100);
        dac.set_level(0x20, 9_000);
        dac.set_level(0xA0, 12_345);

        let encoded = save_state::encode_runtime_state(&dac.capture_state());
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = EightBitDac::new(CYCLE_CLOCK);
        restored.restore_state(decoded).unwrap();
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();

        assert_eq!(restored.level(), 0xA0);
        assert_eq!(
            read_block(&mut restored, &mut restored_mixer, 40_000),
            read_block(&mut dac, &mut mixer, 40_000)
        );
    }
}
