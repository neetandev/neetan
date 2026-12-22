//! Stereo mixer with one common delay.

use save_state::StateValidationError;

use crate::{
    Clock, Delay, OutputTime, Rate,
    accumulate::ClockInBlock,
    selection::KernelSelection,
    table::prepare_table,
    timeline::{CHANNELS, Timeline},
};

save_state::runtime_state! {
    /// State of a [`StereoMixer`] between two blocks.
    #[derive(Clone, Debug, PartialEq)]
    pub struct StereoMixerState {
        next_frame: u64,
        block: u64,
        unread_frames: usize,
        /// Unread frames and tail of every channel.
        samples: [Vec<f32>; CHANNELS],
    }
}

impl StereoMixerState {
    /// Number of complete frames that were not read.
    pub fn unread_frames(&self) -> usize {
        self.unread_frames
    }
}

/// Sums band limited sources into stereo output frames.
///
/// Output frame `n` shows the input at the time `n` minus the delay.
pub struct StereoMixer {
    delay: Delay,
    timeline: Timeline,
    kernels: KernelSelection,
    /// First frame of the open block, or of the next block while no block is open.
    block_start: u64,
    block_end: OutputTime,
    /// Number of the last opened block.
    block: u64,
    is_open: bool,
}

impl StereoMixer {
    /// Creates a silent mixer. The first block starts at the output time 0.
    pub fn new(delay: Delay) -> Self {
        prepare_table(delay);
        Self {
            delay,
            timeline: Timeline::new(delay.taps()),
            kernels: KernelSelection::new(delay),
            block_start: 0,
            block_end: OutputTime::from_frame(0),
            block: 0,
            is_open: false,
        }
    }

    /// Prepares the kernels for sample streams with these `rates`.
    ///
    /// A stream below 44100 Hz has a kernel for its rate in steps of 100 Hz. Without the preparation,
    /// the first write of such a stream designs the kernel. This takes up to about 1 ms, allocates
    /// memory and logs a warning. The kernels exist until the end of the process and are common to all
    /// mixers. All kernels for a delay of 47 frames together have a size of about 43 MB.
    ///
    /// Rates from 44100 Hz need no preparation and are ignored.
    pub fn prepare_rates(&mut self, rates: &[Rate]) {
        for rate in rates {
            self.kernels.prepare(*rate);
        }
    }

    /// Opens the block between the last block and `end`.
    ///
    /// The block has all frames that are complete at `end`. An incomplete last frame belongs to the
    /// next block. Sources write its part before `end` in this block.
    pub fn open_block(&mut self, end: OutputTime) {
        debug_assert!(!self.is_open, "the last block is still open");
        self.close_block();
        debug_assert!(
            end.frame() >= self.block_start,
            "a block ends before its start"
        );
        let end = if end.frame() < self.block_start {
            OutputTime::from_frame(self.block_start)
        } else {
            end
        };
        self.timeline
            .open((end.frame() - self.block_start) as usize);
        self.block_end = end;
        self.block = self.block.wrapping_add(1);
        self.is_open = true;
    }

    /// End of the open block. The value is valid only while a block is open.
    pub fn block_end(&self) -> OutputTime {
        self.block_end
    }

    /// Start of the next block. It is the first frame after the open block or after the last block.
    pub fn next_block_start(&self) -> OutputTime {
        if self.is_open {
            OutputTime::from_frame(self.block_end.frame())
        } else {
            OutputTime::from_frame(self.block_start)
        }
    }

    /// Closes the open block and reads interleaved stereo frames.
    ///
    /// Returns the number of written values. Frames that do not fit remain for the next call. An
    /// empty `output` discards all complete frames, also those of earlier blocks. `volume` applies
    /// to the read frames.
    pub fn read(&mut self, volume: f32, output: &mut [f32]) -> usize {
        self.close_block();
        if output.is_empty() {
            self.timeline.discard(self.timeline.unread_frames());
            return 0;
        }
        self.timeline.read(volume, output) * CHANNELS
    }

    /// Captures the state between two blocks.
    pub fn capture_state(&self) -> StereoMixerState {
        debug_assert!(!self.is_open, "the state was captured in an open block");
        StereoMixerState {
            next_frame: self.block_start,
            block: self.block,
            unread_frames: self.timeline.unread_frames(),
            samples: self.timeline.unread_and_tail(),
        }
    }

    /// Checks if `state` belongs to a mixer with the same delay.
    pub fn validate_state(&self, state: &StereoMixerState) -> Result<(), StateValidationError> {
        let expected_length = state.unread_frames.checked_add(self.delay.taps());
        if state
            .samples
            .iter()
            .any(|samples| Some(samples.len()) != expected_length)
        {
            return Err(StateValidationError::new("mixer history length differs"));
        }
        Ok(())
    }

    /// Replaces the state after its validation.
    pub fn restore_state(&mut self, state: StereoMixerState) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.timeline =
            Timeline::from_samples(state.samples, state.unread_frames, self.delay.taps());
        self.block_start = state.next_frame;
        self.block_end = OutputTime::from_frame(state.next_frame);
        self.block = state.block;
        self.is_open = false;
        Ok(())
    }

    fn close_block(&mut self) {
        if self.is_open {
            self.timeline.close();
            self.block_start = self.block_end.frame();
            self.is_open = false;
        }
    }

    pub(crate) fn delay(&self) -> Delay {
        self.delay
    }

    pub(crate) fn is_open(&self) -> bool {
        self.is_open
    }

    pub(crate) fn block(&self) -> u64 {
        self.block
    }

    /// Start of the open block.
    pub(crate) fn block_start(&self) -> OutputTime {
        OutputTime::from_frame(self.block_start)
    }

    /// Impulse table of the kernel for a stream of `rate`.
    pub(crate) fn impulse_table(&mut self, rate: Rate) -> &'static [f32] {
        self.kernels.impulse_table(rate)
    }

    pub(crate) fn timeline_mut(&mut self) -> &mut Timeline {
        &mut self.timeline
    }

    /// Relates `clock` to the open block.
    pub(crate) fn clock_in_block(&self, clock: Clock) -> ClockInBlock {
        ClockInBlock {
            clock,
            start_frame: self.block_start,
            end: self.block_end.frames_since(self.block_start),
        }
    }
}

impl Default for StereoMixer {
    fn default() -> Self {
        Self::new(Delay::default())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use test_support::{
        allocation::count_allocations,
        sound::{ANALYSIS_FRAMES, assert_close, rise_frame},
    };

    use super::*;
    use crate::{LevelSource, SampleSource, low_rate::tests::LOW_RATES};

    const CYCLE_HERTZ: u32 = 7_987_200;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    const PULSE_RATE: Rate = Rate::from_hertz(3_579_545);
    const STREAM_RATE: Rate = Rate::new(3_993_600, 72);
    const FRAME_CLOCK: Clock = Clock::new(Rate::from_hertz(48_000));
    const UNITY: [f32; 2] = [1.0; 2];

    /// Clock of the block ends.
    pub(crate) const BLOCK_CLOCK_RATE: Rate = Rate::from_hertz(3_993_600);
    /// Uneven block lengths in cycles. One frame has 83.2 cycles.
    const BLOCK_CYCLES: [u64; 5] = [20_000, 19_937, 20_011, 41, 19_968];

    /// Renders uneven blocks and returns enough frames of the left channel for the analysis of a tone.
    pub(crate) fn render_uneven_blocks(
        delay: Delay,
        mut write: impl FnMut(&mut StereoMixer),
    ) -> Vec<f32> {
        let start = 2 * delay.taps();
        let cycle_clock = Clock::new(BLOCK_CLOCK_RATE);
        let mut mixer = StereoMixer::new(delay);
        let mut frames = Vec::new();
        let mut cycle = 0;
        let mut output = [0.0; 1_024];
        for length in BLOCK_CYCLES.iter().cycle() {
            cycle += length;
            mixer.open_block(cycle_clock.time(cycle));
            write(&mut mixer);
            let count = mixer.read(1.0, &mut output);
            frames.extend(output[..count].iter().step_by(2));
            if frames.len() >= start + ANALYSIS_FRAMES {
                break;
            }
        }
        frames
    }

    /// One source of every kind with a reproducible input.
    #[derive(Clone)]
    struct Scene {
        converter: LevelSource,
        pulses: LevelSource,
        stream: SampleSource,
        written_cycle: u64,
        written_tick: u64,
        written_sample: u64,
    }

    impl Scene {
        fn new() -> Self {
            Self {
                converter: LevelSource::new(CYCLE_CLOCK),
                pulses: LevelSource::new(Clock::new(PULSE_RATE)),
                stream: SampleSource::new(STREAM_RATE, CYCLE_CLOCK.time(0)),
                written_cycle: 0,
                written_tick: 0,
                written_sample: 0,
            }
        }

        /// Writes the input before the cycle `end` in a block that ends there.
        fn write(&mut self, mixer: &mut StereoMixer, end: u64) {
            const CYCLES_PER_CHANGE: u64 = 1_237;
            const TICKS_PER_CHANGE: u64 = 61;
            let level = |index: u64| ((index * 7_919) % 201) as f32 / 100.0 - 1.0;

            mixer.open_block(CYCLE_CLOCK.time(end));
            let changes =
                self.written_cycle.div_ceil(CYCLES_PER_CHANGE)..end.div_ceil(CYCLES_PER_CHANGE);
            self.converter.write_stereo(
                mixer,
                [0.3, 0.1],
                changes.map(|index| (index * CYCLES_PER_CHANGE, [level(index), level(index + 1)])),
            );
            self.written_cycle = end;

            let end_tick = self.pulses.clock().ticks_before(mixer.block_end());
            let changes =
                self.written_tick.div_ceil(TICKS_PER_CHANGE)..end_tick.div_ceil(TICKS_PER_CHANGE);
            self.pulses.write_mono(
                mixer,
                [0.2; 2],
                changes.map(|index| (index * TICKS_PER_CHANGE, level(index))),
            );
            self.written_tick = end_tick;

            let count = self.stream.samples_before(mixer.block_end()) as u64;
            let samples: Vec<f32> = (self.written_sample..self.written_sample + count)
                .map(level)
                .collect();
            self.stream.write_mono(mixer, [0.4, 0.2], &samples);
            self.written_sample += count;
        }
    }

    /// Renders blocks with the given lengths in cycles until `end` and reads after every block.
    fn render(delay: Delay, lengths: &[u64], end: u64) -> Vec<f32> {
        let mut mixer = StereoMixer::new(delay);
        let mut scene = Scene::new();
        let mut frames = Vec::new();
        let mut output = vec![0.0; 100_000];
        let mut cycle = 0;
        for length in lengths.iter().cycle() {
            cycle = end.min(cycle + length);
            scene.write(&mut mixer, cycle);
            let count = mixer.read(1.0, &mut output);
            frames.extend_from_slice(&output[..count]);
            if cycle == end {
                return frames;
            }
        }
        frames
    }

    /// Opens a block up to `end_cycle`, writes `changes` and reads the left channel.
    fn read_changes(
        mixer: &mut StereoMixer,
        source: &mut LevelSource,
        end_cycle: u64,
        changes: &[(u64, f32)],
    ) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        source.write_mono(mixer, UNITY, changes.iter().copied());
        let mut output = vec![0.0; 4_096];
        let count = mixer.read(1.0, &mut output);
        output[..count].iter().copied().step_by(2).collect()
    }

    #[test]
    fn default_mixer_has_the_default_delay() {
        assert_eq!(StereoMixer::default().delay(), Delay::default());
    }

    #[test]
    fn impulse_and_step_have_the_selected_delay() {
        const FRAMES: u64 = 400;
        for delay in Delay::ALL {
            for start_cycle in [0, 1, 83, 12_345, 16_640] {
                let start = CYCLE_CLOCK.time(start_cycle);
                let time = start.frames_since(0);
                let mut output = [0.0; 2 * FRAMES as usize];

                let mut mixer = StereoMixer::new(delay);
                mixer.open_block(OutputTime::from_frame(FRAMES));
                SampleSource::new(Rate::from_hertz(48_000), start).write_mono(
                    &mut mixer,
                    UNITY,
                    &[1.0],
                );
                mixer.read(1.0, &mut output);
                let (mut sum, mut center) = (0.0, 0.0);
                for (frame, sample) in output.iter().step_by(2).enumerate() {
                    sum += f64::from(*sample);
                    center += frame as f64 * f64::from(*sample);
                }
                let error = center / sum - time - delay.frames() as f64;
                assert!(error.abs() < 1e-3, "{delay:?} impulse: {error}");

                let mut mixer = StereoMixer::new(delay);
                mixer.open_block(OutputTime::from_frame(FRAMES));
                LevelSource::new(CYCLE_CLOCK).write_mono(&mut mixer, UNITY, [(start_cycle, 1.0)]);
                mixer.read(1.0, &mut output);
                let left: Vec<f32> = output.iter().copied().step_by(2).collect();
                let error = rise_frame(&left, 1.0, delay.frames()) - time;
                assert!(error.abs() < 1e-3, "{delay:?} step: {error}");
            }
        }
    }

    #[test]
    fn output_is_equal_for_every_block_split() {
        const END: u64 = 800_123;
        let splits: [&[u64]; 6] = [
            &[39_936],
            &[1, 83, 166, 167, 0, 0, 500],
            &[166, 167, 166],
            &[17, 40_000, 3],
            &[7_919],
            &[166],
        ];
        for delay in Delay::ALL {
            let expected = render(delay, &[END], END);
            assert_eq!(
                expected.len() as u64,
                2 * END * 48_000 / u64::from(CYCLE_HERTZ)
            );
            for split in splits {
                assert_close(&render(delay, split, END), &expected, 2e-6);
            }
        }
    }

    #[test]
    fn output_after_a_stop_is_exact_silence() {
        for delay in Delay::ALL {
            let mut mixer = StereoMixer::new(delay);
            let mut scene = Scene::new();
            let mut output = vec![0.0; 4_096];
            let stop = 399_983;
            for end in (0..stop).step_by(39_936) {
                scene.write(&mut mixer, end);
                mixer.read(1.0, &mut output);
            }
            scene.write(&mut mixer, stop);
            let stop_tick = scene.pulses.clock().ticks_before(mixer.block_end()) - 1;
            scene.converter.write_mono(&mut mixer, UNITY, [(stop, 0.0)]);
            scene
                .pulses
                .write_mono(&mut mixer, UNITY, [(stop_tick, 0.0)]);
            mixer.read(1.0, &mut output);
            mixer.open_block(CYCLE_CLOCK.time(2 * stop));
            scene.converter.write_mono(&mut mixer, UNITY, []);
            scene.pulses.write_mono(&mut mixer, UNITY, []);
            let count = mixer.read(1.0, &mut output);
            let (ringing, silence) = output[..count].split_at(2 * delay.taps());
            assert!(ringing.iter().any(|sample| *sample != 0.0));
            assert!(silence.iter().all(|sample| *sample == 0.0));
        }
    }

    #[test]
    fn change_at_a_block_border_counts_once() {
        // 166.4 cycles are one frame. The ends 832 and 1664 are on a frame border.
        for delay in Delay::ALL {
            for change_cycle in [832, 833, 900, 915, 1_664] {
                let changes = [(100, 0.25), (change_cycle, 1.0)];
                let mut expected_mixer = StereoMixer::new(delay);
                let mut expected_source = LevelSource::new(CYCLE_CLOCK);
                let expected =
                    read_changes(&mut expected_mixer, &mut expected_source, 100_000, &changes);

                let mut mixer = StereoMixer::new(delay);
                let mut source = LevelSource::new(CYCLE_CLOCK);
                let mut output = read_changes(&mut mixer, &mut source, 700, &changes[..1]);
                output.extend(read_changes(
                    &mut mixer,
                    &mut source,
                    change_cycle,
                    &changes[1..],
                ));
                output.extend(read_changes(&mut mixer, &mut source, 100_000, &[]));
                assert_close(&output, &expected, 5e-7);
                assert_eq!(output.last(), Some(&1.0));
            }
        }
    }

    #[test]
    fn changes_in_blocks_without_a_complete_frame_count_once() {
        for delay in Delay::ALL {
            let changes = [(10, 0.5), (20, -0.25), (20, 0.75), (150, 1.0)];
            let expected = read_changes(
                &mut StereoMixer::new(delay),
                &mut LevelSource::new(CYCLE_CLOCK),
                50_000,
                &changes,
            );
            let mut mixer = StereoMixer::new(delay);
            let mut source = LevelSource::new(CYCLE_CLOCK);
            for (end, changes) in [
                (0, &changes[..0]),
                (10, &changes[..1]),
                (20, &changes[1..3]),
                (20, &changes[..0]),
                (150, &changes[3..]),
            ] {
                assert!(read_changes(&mut mixer, &mut source, end, changes).is_empty());
            }
            let output = read_changes(&mut mixer, &mut source, 50_000, &[]);
            assert_close(&output, &expected, 5e-7);
            assert_eq!(output.last(), Some(&1.0));
        }
    }

    #[test]
    fn long_run_loses_and_doubles_nothing() {
        const SECONDS: u64 = 60;
        let mut mixer = StereoMixer::default();
        let mut source = SampleSource::new(Rate::from_hertz(44_100), CYCLE_CLOCK.time(0));
        let ones = [1.0; 1_024];
        let mut output = [0.0; 2_048];
        let (mut frames, mut samples, mut cycle, mut length) = (0, 0, 0, 0);
        let end = SECONDS * u64::from(CYCLE_HERTZ);
        while cycle < end {
            length = (length * 31 + 17) % 80_000;
            cycle = end.min(cycle + length);
            mixer.open_block(CYCLE_CLOCK.time(cycle));
            let count = source.samples_before(mixer.block_end());
            source.write_mono(&mut mixer, UNITY, &ones[..count]);
            samples += count as u64;
            let start = if frames < 200 { 400 } else { 0 };
            let count = mixer.read(1.0, &mut output);
            frames += count as u64 / 2;
            for sample in output[..count].iter().skip(start) {
                assert!((sample - 1.0).abs() < 1e-4, "{sample} near frame {frames}");
            }
        }
        assert_eq!(frames, SECONDS * 48_000);
        assert_eq!(samples, SECONDS * 44_100);
    }

    #[test]
    fn output_is_equal_after_a_thousand_hours() {
        const SECONDS: u64 = 1_000 * 60 * 60;
        const START_CYCLE: u64 = SECONDS * CYCLE_HERTZ as u64;
        let mut mixer = StereoMixer::default();
        let mut late_mixer = StereoMixer::default();
        let mut state = late_mixer.capture_state();
        state.next_frame = SECONDS * 48_000;
        late_mixer.restore_state(state).unwrap();
        let clock = Clock::new(PULSE_RATE);
        let start_tick = SECONDS * 3_579_545;
        let mut source = LevelSource::new(clock);
        let mut late_source = LevelSource::new(clock);
        let mut stream = SampleSource::new(STREAM_RATE, CYCLE_CLOCK.time(0));
        let mut late_stream = SampleSource::new(STREAM_RATE, CYCLE_CLOCK.time(START_CYCLE));
        for block in 0..20 {
            let end = (block + 1) * 39_901;
            let changes = (0..10).map(|index| (block * 17_882 + index * 1_700, index as f32));
            let samples: Vec<f32> = (0..400).map(|index| (index as f32).sin()).collect();
            let mut output = [0.0; 1_024];
            mixer.open_block(CYCLE_CLOCK.time(end));
            source.write_mono(&mut mixer, UNITY, changes.clone());
            let count = stream.samples_before(mixer.block_end());
            stream.write_mono(&mut mixer, UNITY, &samples[..count]);
            mixer.read(1.0, &mut output);

            let mut late_output = [0.0; 1_024];
            late_mixer.open_block(CYCLE_CLOCK.time(START_CYCLE + end));
            let changes = changes.map(|(tick, level)| (start_tick + tick, level));
            late_source.write_mono(&mut late_mixer, UNITY, changes);
            assert_eq!(late_stream.samples_before(late_mixer.block_end()), count);
            late_stream.write_mono(&mut late_mixer, UNITY, &samples[..count]);
            late_mixer.read(1.0, &mut late_output);
            assert_eq!(output, late_output);
        }
    }

    #[test]
    fn short_and_long_outputs_keep_all_frames() {
        const END: u64 = 800_000;
        let expected = render(Delay::_47, &[39_936], END);
        let mut mixer = StereoMixer::new(Delay::_47);
        let mut scene = Scene::new();
        let mut frames = Vec::new();
        let mut cycle = 0;
        // The last two outputs hold one frame and a half and no complete frame.
        let lengths = [100, 2_048, 480, 3, 1];
        for length in lengths.iter().cycle() {
            cycle = END.min(cycle + 39_936);
            scene.write(&mut mixer, cycle);
            let mut output = vec![9.0; *length];
            let count = mixer.read(1.0, &mut output);
            assert!(output[count..].iter().all(|sample| *sample == 9.0));
            frames.extend_from_slice(&output[..count]);
            if cycle == END {
                break;
            }
        }
        let mut output = vec![0.0; 10_000];
        let count = mixer.read(1.0, &mut output);
        frames.extend_from_slice(&output[..count]);
        assert_eq!(mixer.read(1.0, &mut output), 0);
        assert_close(&frames, &expected, 0.0);
    }

    #[test]
    fn empty_output_discards_all_complete_frames() {
        const LENGTH: u64 = 39_937;
        let expected = render(Delay::_47, &[LENGTH], 4 * LENGTH);
        let mut mixer = StereoMixer::new(Delay::_47);
        let mut scene = Scene::new();
        scene.write(&mut mixer, LENGTH);
        assert_eq!(mixer.read(1.0, &mut [0.0; 10]), 10);
        scene.write(&mut mixer, 2 * LENGTH);
        assert_eq!(mixer.read(1.0, &mut []), 0);
        let discarded = CYCLE_CLOCK.time(2 * LENGTH).frame() as usize;
        let mut frames = Vec::new();
        for block in 3..=4 {
            scene.write(&mut mixer, block * LENGTH);
            let mut output = [0.0; 1_024];
            let count = mixer.read(1.0, &mut output);
            frames.extend_from_slice(&output[..count]);
        }
        assert_close(&frames, &expected[2 * discarded..], 0.0);
    }

    #[test]
    fn volume_applies_to_the_read_frames() {
        let mut mixer = StereoMixer::default();
        let mut source = LevelSource::new(FRAME_CLOCK);
        mixer.open_block(OutputTime::from_frame(400));
        source.write_stereo(&mut mixer, UNITY, [(0, [1.0, -0.5])]);
        mixer.read(1.0, &mut [0.0; 400]);
        let mut output = [0.0; 200];
        mixer.read(0.5, &mut output);
        assert!(
            output
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| *frame == [0.5, -0.25])
        );
        mixer.read(2.0, &mut output);
        assert!(
            output
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| *frame == [2.0, -1.0])
        );
    }

    #[test]
    fn restored_state_continues_bit_identical() {
        for delay in Delay::ALL {
            let mut mixer = StereoMixer::new(delay);
            let mut scene = Scene::new();
            for block in 1..=5 {
                scene.write(&mut mixer, block * 40_001);
                mixer.read(1.0, &mut [0.0; 470]);
            }
            let state = mixer.capture_state();
            assert!(state.unread_frames > 0);
            let encoded = save_state::encode_runtime_state(&state);
            let encoded_converter = save_state::encode_runtime_state(&scene.converter);
            let encoded_pulses = save_state::encode_runtime_state(&scene.pulses);
            let encoded_stream = save_state::encode_runtime_state(&scene.stream);

            let mut restored_mixer = StereoMixer::new(delay);
            restored_mixer.open_block(CYCLE_CLOCK.time(12_345));
            let limit = 10_000;
            let decoded = save_state::decode_runtime_state(&encoded, limit).unwrap();
            restored_mixer.restore_state(decoded).unwrap();
            let mut restored_scene = Scene {
                converter: save_state::decode_runtime_state(&encoded_converter, limit).unwrap(),
                pulses: save_state::decode_runtime_state(&encoded_pulses, limit).unwrap(),
                stream: save_state::decode_runtime_state(&encoded_stream, limit).unwrap(),
                ..scene.clone()
            };
            for block in 6..=10 {
                let mut output = [0.0; 600];
                let mut restored_output = [0.0; 600];
                scene.write(&mut mixer, block * 40_001);
                restored_scene.write(&mut restored_mixer, block * 40_001);
                let count = mixer.read(1.0, &mut output);
                assert_eq!(restored_mixer.read(1.0, &mut restored_output), count);
                assert_eq!(output.map(f32::to_bits), restored_output.map(f32::to_bits));
            }
            assert_eq!(mixer.capture_state(), restored_mixer.capture_state());
        }
    }

    #[test]
    fn restored_rate_change_continues_bit_identical() {
        const RATES: [Rate; 2] = [Rate::from_hertz(12_500), Rate::from_hertz(9_600)];
        let samples = [0.75; 200];
        let mut mixer = StereoMixer::default();
        let mut source = SampleSource::new(RATES[0], OutputTime::from_frame(0));
        mixer.open_block(OutputTime::from_frame(240));
        let count = source.samples_before(mixer.block_end());
        source.write_mono(&mut mixer, UNITY, &samples[..count]);
        source.set_rate(RATES[1], source.next_sample_time());
        mixer.read(1.0, &mut [0.0; 100]);

        let encoded = save_state::encode_runtime_state(&source);
        let mut restored_source: SampleSource =
            save_state::decode_runtime_state(&encoded, 10).unwrap();
        assert_eq!(restored_source, source);
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();
        let mut outputs = [[0.0; 1_000]; 2];
        let streams = [
            (&mut mixer, &mut source),
            (&mut restored_mixer, &mut restored_source),
        ];
        for ((mixer, source), output) in streams.into_iter().zip(&mut outputs) {
            mixer.open_block(OutputTime::from_frame(480));
            let count = source.samples_before(mixer.block_end());
            source.write_mono(mixer, UNITY, &samples[..count]);
            assert_eq!(mixer.read(1.0, output), 860);
        }
        assert_eq!(outputs[0].map(f32::to_bits), outputs[1].map(f32::to_bits));
        assert!((outputs[0][859] - 0.75).abs() < 1e-4);
    }

    /// Sources and prepared input for blocks without an allocation.
    struct DenseScene {
        converter: LevelSource,
        pulses: LevelSource,
        panned_pulses: LevelSource,
        stream: SampleSource,
        stereo_stream: SampleSource,
        changing_stream: SampleSource,
        samples: [f32; 1_024],
        stereo_samples: [[f32; 2]; 1_024],
        output: [f32; 2_048],
        cycle: u64,
        tick: u64,
    }

    impl DenseScene {
        fn new() -> Self {
            let level = |index: usize| (index % 7) as f32 - 3.0;
            Self {
                converter: LevelSource::new(CYCLE_CLOCK),
                pulses: LevelSource::new(Clock::new(PULSE_RATE)),
                panned_pulses: LevelSource::new(Clock::new(PULSE_RATE)),
                stream: SampleSource::new(STREAM_RATE, CYCLE_CLOCK.time(0)),
                stereo_stream: SampleSource::new(Rate::from_hertz(44_100), CYCLE_CLOCK.time(0)),
                changing_stream: SampleSource::new(LOW_RATES[0], CYCLE_CLOCK.time(0)),
                samples: std::array::from_fn(level),
                stereo_samples: std::array::from_fn(|index| [level(index), level(index + 3)]),
                output: [0.0; 2_048],
                cycle: 0,
                tick: 0,
            }
        }

        /// Rate of the changing stream after the change in `block`.
        fn changed_rate(block: usize) -> Rate {
            [LOW_RATES[block / 2 % LOW_RATES.len()], STREAM_RATE][block % 2]
        }

        /// Renders blocks of 239 to 241 frames. The pulses have about 3000 changes in a block. One
        /// stream changes its rate in every block.
        fn render(&mut self, mixer: &mut StereoMixer, blocks: usize) {
            const BLOCK_CYCLES: [u64; 4] = [39_936, 39_771, 40_101, 39_936];
            const OUTPUT_LENGTHS: [usize; 5] = [480, 100, 2_048, 0, 482];
            const TICKS_PER_CHANGE: u64 = 6;
            let level = |index: u64| (index % 5) as f32 * 0.1;
            for block in 0..blocks {
                let start = self.cycle;
                self.cycle += BLOCK_CYCLES[block % BLOCK_CYCLES.len()];
                mixer.open_block(CYCLE_CLOCK.time(self.cycle));
                let end = mixer.block_end();
                self.converter.write_stereo(
                    mixer,
                    [0.5, 0.25],
                    (start..self.cycle)
                        .step_by(997)
                        .map(|cycle| (cycle, [level(cycle), level(cycle + 1)])),
                );
                let end_tick = self.pulses.clock().ticks_before(end);
                let changes = (self.tick.div_ceil(TICKS_PER_CHANGE)
                    ..end_tick.div_ceil(TICKS_PER_CHANGE))
                    .map(|index| (index * TICKS_PER_CHANGE, level(index)));
                self.tick = end_tick;
                self.pulses.write_mono(mixer, UNITY, changes.clone());
                self.panned_pulses.write_mono(mixer, [0.5, 0.25], changes);
                let count = self.stream.samples_before(end);
                self.stream.write_mono(mixer, UNITY, &self.samples[..count]);
                let count = self.stereo_stream.samples_before(end);
                self.stereo_stream
                    .write_stereo(mixer, UNITY, &self.stereo_samples[..count]);
                let count = self.changing_stream.samples_before(end);
                let (samples, later_samples) = self.samples[..count].split_at(count / 2);
                self.changing_stream.write_mono(mixer, UNITY, samples);
                let start = self.changing_stream.next_sample_time();
                let rate = Self::changed_rate(block);
                self.changing_stream.set_rate(rate, start);
                let count = self.changing_stream.samples_before(end);
                let count = count.min(later_samples.len());
                self.changing_stream
                    .write_mono(mixer, UNITY, &later_samples[..count]);
                self.changing_stream.restart(end);
                if block % 3 == 2 {
                    self.stream.restart(end);
                }
                let length = OUTPUT_LENGTHS[block % OUTPUT_LENGTHS.len()];
                mixer.read(1.0, &mut self.output[..length]);
            }
        }
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCKS: usize = 80;
        let prepared_mixer = |delay| {
            let mut mixer = StereoMixer::new(delay);
            mixer.prepare_rates(&LOW_RATES);
            mixer
        };
        for delay in Delay::ALL {
            let mut mixer = prepared_mixer(delay);
            let mut scene = DenseScene::new();
            let (allocations, ()) = count_allocations(|| scene.render(&mut mixer, 1));
            assert_eq!(allocations, 0, "{delay:?}: first block");
            // The last block has a short output and leaves unread frames.
            let (allocations, ()) = count_allocations(|| scene.render(&mut mixer, BLOCKS + 2));
            assert_eq!(allocations, 0, "{delay:?}: later blocks");

            let encoded = save_state::encode_runtime_state(&mixer.capture_state());
            let state: StereoMixerState =
                save_state::decode_runtime_state(&encoded, 10_000).unwrap();
            assert!(state.unread_frames > 0);
            let mut restored_mixer = prepared_mixer(delay);
            restored_mixer.restore_state(state).unwrap();
            let (allocations, ()) = count_allocations(|| scene.render(&mut restored_mixer, BLOCKS));
            assert_eq!(allocations, 0, "{delay:?}: blocks after a restore");
        }
    }

    #[test]
    fn next_block_start_and_unread_frames_follow_the_blocks() {
        let mut mixer = StereoMixer::default();
        assert_eq!(mixer.next_block_start().frame(), 0);
        let end = CYCLE_CLOCK.time(20_000);
        mixer.open_block(end);
        assert_eq!(mixer.next_block_start().frame(), end.frame());
        assert_eq!(mixer.read(1.0, &mut [0.0; 100]), 100);
        assert_eq!(mixer.next_block_start().frame(), end.frame());
        let state = mixer.capture_state();
        assert_eq!(state.unread_frames(), end.frame() as usize - 50);

        let mut restored = StereoMixer::default();
        restored.restore_state(state).unwrap();
        assert_eq!(restored.next_block_start().frame(), end.frame());
        restored.read(1.0, &mut []);
        assert_eq!(restored.capture_state().unread_frames(), 0);
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut mixer = StereoMixer::new(Delay::_31);
        for delay in [Delay::_15, Delay::_47] {
            let state = StereoMixer::new(delay).capture_state();
            assert!(mixer.restore_state(state).is_err());
        }
        let valid = mixer.capture_state();
        for unread_frames in [1, usize::MAX] {
            let state = StereoMixerState {
                unread_frames,
                ..valid.clone()
            };
            assert!(mixer.validate_state(&state).is_err());
        }
        let mut state = valid.clone();
        state.samples[1].pop();
        assert!(mixer.validate_state(&state).is_err());
        assert!(mixer.restore_state(valid).is_ok());
    }

    #[cfg(debug_assertions)]
    mod contract_errors {
        use super::*;

        #[test]
        #[should_panic(expected = "skipped a block")]
        fn level_source_that_skips_a_block() {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(CYCLE_CLOCK);
            read_changes(&mut mixer, &mut source, 1_000, &[(0, 1.0)]);
            mixer.open_block(CYCLE_CLOCK.time(2_000));
            mixer.read(1.0, &mut []);
            read_changes(&mut mixer, &mut source, 3_000, &[]);
        }

        #[test]
        #[should_panic(expected = "after the open block")]
        fn change_after_the_block() {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(CYCLE_CLOCK);
            read_changes(&mut mixer, &mut source, 1_000, &[(1_002, 1.0)]);
        }

        #[test]
        #[should_panic(expected = "samples after the open block")]
        fn sample_after_the_block() {
            let mut mixer = StereoMixer::default();
            mixer.open_block(OutputTime::from_frame(4));
            SampleSource::new(STREAM_RATE, OutputTime::from_frame(0)).write_mono(
                &mut mixer,
                UNITY,
                &[0.0; 100],
            );
        }

        #[test]
        #[should_panic(expected = "missed samples")]
        fn sample_before_the_block() {
            let mut mixer = StereoMixer::default();
            mixer.open_block(OutputTime::from_frame(4));
            mixer.read(1.0, &mut []);
            mixer.open_block(OutputTime::from_frame(8));
            SampleSource::new(STREAM_RATE, OutputTime::from_frame(0)).write_mono(
                &mut mixer,
                UNITY,
                &[0.0],
            );
        }
    }

    #[cfg(not(debug_assertions))]
    mod contract_errors {
        use super::*;

        #[test]
        fn changes_outside_of_the_block_take_effect_inside() {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(CYCLE_CLOCK);
            read_changes(&mut mixer, &mut source, 50_000, &[]);
            let changes = [
                (u64::MAX, 1.0),
                (0, -1.0),
                (99_000, 3.0),
                (51_000, f32::NAN),
                (1 << 63, 2.0),
                (60_000, 0.5),
            ];
            read_changes(&mut mixer, &mut source, 100_000, &changes);
            let output = read_changes(&mut mixer, &mut source, 150_000, &[]);
            assert!(output[96..].iter().all(|sample| *sample == 0.5));
        }

        #[test]
        fn surplus_samples_are_ignored() {
            let mut mixer = StereoMixer::default();
            let mut source = SampleSource::new(STREAM_RATE, OutputTime::from_frame(0));
            let mut output = [0.0; 1_024];
            for end in [200, 400] {
                mixer.open_block(OutputTime::from_frame(end));
                source.write_mono(&mut mixer, UNITY, &[1.0; 1_000]);
                assert_eq!(source.samples_before(mixer.block_end()), 0);
                assert_eq!(mixer.read(1.0, &mut output), 400);
            }
            let settled = &output[..400];
            assert!(settled.iter().all(|sample| (sample - 1.0).abs() < 1e-4));
        }

        #[test]
        fn missed_samples_are_silent() {
            let mut mixer = StereoMixer::default();
            let mut source = SampleSource::new(STREAM_RATE, OutputTime::from_frame(0));
            mixer.open_block(OutputTime::from_frame(1_000));
            mixer.read(1.0, &mut []);
            mixer.open_block(OutputTime::from_frame(1_200));
            source.write_mono(&mut mixer, UNITY, &[1.0; 400]);
            let mut output = [0.0; 400];
            mixer.read(1.0, &mut output);
            assert!(output[0].abs() < 0.1);
            assert!((output[300] - 1.0).abs() < 1e-3);
        }

        #[test]
        fn writes_without_an_open_block_are_ignored() {
            let mut mixer = StereoMixer::default();
            let mut level_source = LevelSource::new(CYCLE_CLOCK);
            level_source.write_mono(&mut mixer, UNITY, [(0, 1.0)]);
            SampleSource::new(STREAM_RATE, OutputTime::from_frame(0)).write_mono(
                &mut mixer,
                UNITY,
                &[1.0],
            );
            let mut output = [1.0; 16];
            assert_eq!(mixer.read(1.0, &mut output), 0);
            let output = read_changes(&mut mixer, &mut level_source, 50_000, &[]);
            assert!(output.iter().all(|sample| *sample == 1.0));
        }

        #[test]
        fn block_that_ends_before_its_start_is_empty() {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(CYCLE_CLOCK);
            read_changes(&mut mixer, &mut source, 50_000, &[(0, 1.0)]);
            assert!(read_changes(&mut mixer, &mut source, 1_000, &[(900, 0.5)]).is_empty());
            let output = read_changes(&mut mixer, &mut source, 100_000, &[]);
            assert_eq!(output.last(), Some(&0.5));
        }

        #[test]
        fn second_open_block_keeps_the_frames_of_the_first() {
            let mut mixer = StereoMixer::default();
            let mut source = LevelSource::new(FRAME_CLOCK);
            mixer.open_block(OutputTime::from_frame(200));
            source.write_mono(&mut mixer, UNITY, [(0, 1.0)]);
            mixer.open_block(OutputTime::from_frame(400));
            source.write_mono(&mut mixer, UNITY, []);
            let mut output = [0.0; 1_024];
            assert_eq!(mixer.read(1.0, &mut output), 800);
            assert!(output[200..800].iter().all(|sample| *sample == 1.0));
        }
    }
}
