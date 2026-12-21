//! Log of level changes between two blocks.

use alloc::vec::Vec;

use save_state::{StateValidationError, ValidateState};

use crate::{Clock, LevelSource, SampleFrame, StereoMixer};

/// Changes that fit into the log without an allocation.
const RESERVED_CHANGES: usize = 2_048;

save_state::runtime_state! {
    /// New level at a tick.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct LoggedChange<Frame> {
        tick: u64,
        level: Frame,
    }
}

save_state::runtime_state! {
    /// A [`LevelSource`] with a log of the changes after the last written block.
    ///
    /// The log takes changes at any time, also without an open block. It has capacity for 2048
    /// changes. More changes in one block allocate memory.
    #[derive(Clone, Debug, PartialEq)]
    pub struct LevelLog<Frame> {
        changes: Vec<LoggedChange<Frame>>,
        source: LevelSource,
    }
}

impl<Frame: SampleFrame> LevelLog<Frame> {
    /// Creates an empty log with the level 0. The changes are at ticks of `clock`.
    pub fn new(clock: Clock) -> Self {
        Self {
            changes: Vec::with_capacity(RESERVED_CHANGES),
            source: LevelSource::new(clock),
        }
    }

    /// Changes the level at `tick`. The changes are in time order.
    pub fn push(&mut self, tick: u64, level: Frame) {
        self.changes.push(LoggedChange { tick, level });
    }

    /// Writes all logged changes into the open block of `mixer` and empties the log.
    ///
    /// The log writes in every block, also without a change. `gain` holds the gain of the left and
    /// the right channel. The rules of [`LevelSource::write_mono`] apply.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: [f32; 2]) {
        let changes = self
            .changes
            .drain(..)
            .map(|change| (change.tick, change.level));
        Frame::write_changes(&mut self.source, mixer, gain, changes);
    }

    /// Checks if `state` belongs to a log with the same clock.
    pub fn validate_state(&self, state: &Self) -> Result<(), StateValidationError> {
        if state.source.clock() != self.source.clock() {
            return Err(StateValidationError::new("level log clock differs"));
        }
        if !state.changes.is_sorted_by_key(|change| change.tick) {
            return Err(StateValidationError::new(
                "level changes are not in time order",
            ));
        }
        if !state.changes.iter().all(|change| change.level.is_finite()) {
            return Err(StateValidationError::new("level is not finite"));
        }
        state.source.validate_state(&())
    }

    /// Replaces the state after its validation. The capacity for changes stays the same.
    pub fn restore_state(&mut self, state: Self) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        *self = state;
        self.changes
            .reserve(RESERVED_CHANGES.saturating_sub(self.changes.len()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use test_support::allocation::count_allocations;

    use super::*;
    use crate::Rate;

    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(3_579_545));
    const BLOCK_CYCLES: u64 = 17_898;
    /// Cycles between two stores of the fastest program loop.
    const STORE_CYCLES: u64 = 14;

    /// Writes one block of the fastest store loop and reads it.
    fn play_block(
        log: &mut LevelLog<f32>,
        mixer: &mut StereoMixer,
        block: u64,
        output: &mut [f32],
    ) {
        let start_cycle = block * BLOCK_CYCLES;
        for store in 0..BLOCK_CYCLES / STORE_CYCLES {
            log.push(
                start_cycle + store * STORE_CYCLES,
                ((block + store) % 5) as f32,
            );
        }
        mixer.open_block(CYCLE_CLOCK.time(start_cycle + BLOCK_CYCLES));
        log.write(mixer, [0.1; 2]);
        mixer.read(1.0, output);
    }

    #[test]
    fn dense_changes_make_no_allocation() {
        let mut mixer = StereoMixer::default();
        let mut log = LevelLog::new(CYCLE_CLOCK);
        let mut output = [0.0; 480];
        let (allocations, ()) = count_allocations(|| {
            for block in 0..20 {
                play_block(&mut log, &mut mixer, block, &mut output);
            }
        });
        assert_eq!(allocations, 0);

        let mut restored = LevelLog::new(CYCLE_CLOCK);
        restored.restore_state(log.clone()).unwrap();
        let (allocations, ()) = count_allocations(|| {
            for block in 20..40 {
                play_block(&mut restored, &mut mixer, block, &mut output);
            }
        });
        assert_eq!(allocations, 0);
    }

    #[test]
    fn logged_changes_equal_the_changes_of_a_level_source() {
        let changes = [(100, 0.5), (5_000, -0.25), (5_001, 1.0), (17_000, 0.0)];
        let mut logged = StereoMixer::default();
        let mut log = LevelLog::new(CYCLE_CLOCK);
        let mut direct = StereoMixer::default();
        let mut source = LevelSource::new(CYCLE_CLOCK);
        for (tick, level) in changes {
            log.push(tick, level);
        }
        for block in 1..=3 {
            let end = CYCLE_CLOCK.time(block * BLOCK_CYCLES);
            logged.open_block(end);
            log.write(&mut logged, [0.5, 0.75]);
            direct.open_block(end);
            let changes = if block == 1 { &changes[..] } else { &[] };
            source.write_mono(&mut direct, [0.5, 0.75], changes.iter().copied());
            let (mut output, mut expected) = ([0.0; 480], [0.0; 480]);
            logged.read(1.0, &mut output);
            direct.read(1.0, &mut expected);
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn stereo_log_equals_one_log_for_each_channel() {
        let changes = [(100, [0.5, -0.5]), (5_000, [0.5, 0.25]), (17_000, [0.0; 2])];
        let mut mixer = StereoMixer::default();
        let mut log = LevelLog::new(CYCLE_CLOCK);
        let mut mono_mixer = StereoMixer::default();
        let mut channel_logs = [(); 2].map(|()| LevelLog::new(CYCLE_CLOCK));
        for (tick, level) in changes {
            log.push(tick, level);
            for (channel_log, level) in channel_logs.iter_mut().zip(level) {
                channel_log.push(tick, level);
            }
        }
        let end = CYCLE_CLOCK.time(BLOCK_CYCLES);
        mixer.open_block(end);
        log.write(&mut mixer, [0.5, 0.75]);
        mono_mixer.open_block(end);
        channel_logs[0].write(&mut mono_mixer, [0.5, 0.0]);
        channel_logs[1].write(&mut mono_mixer, [0.0, 0.75]);
        let (mut output, mut expected) = ([0.0; 480], [0.0; 480]);
        mixer.read(1.0, &mut output);
        mono_mixer.read(1.0, &mut expected);
        for (left, right) in output.iter().zip(&expected) {
            assert!((left - right).abs() < 1e-6, "{left} {right}");
        }
    }

    #[test]
    fn restored_log_keeps_the_waiting_changes() {
        let mut log = LevelLog::new(CYCLE_CLOCK);
        log.push(300, 1.0);
        let encoded = save_state::encode_runtime_state(&log);
        let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
        let mut restored = LevelLog::new(CYCLE_CLOCK);
        restored.restore_state(decoded).unwrap();
        assert_eq!(restored, log);
        assert!(restored.changes.capacity() >= RESERVED_CHANGES);
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut log = LevelLog::new(CYCLE_CLOCK);
        let other_clock = LevelLog::new(Clock::new(Rate::from_hertz(4_000_000)));
        assert!(log.restore_state(other_clock).is_err());
        let mut disordered = LevelLog::new(CYCLE_CLOCK);
        disordered.push(20, 1.0);
        disordered.push(10, 0.0);
        assert!(log.restore_state(disordered).is_err());
        let mut infinite = LevelLog::new(CYCLE_CLOCK);
        infinite.push(10, f32::INFINITY);
        assert!(log.restore_state(infinite).is_err());
    }
}
