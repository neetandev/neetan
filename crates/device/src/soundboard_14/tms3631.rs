//! TMS3631-RI104 synthesizer LSI (Texas Instruments).
//!
//! Used on the PC-9801-14 Music Generator Board. Produces 8 channels of
//! top-octave-synthesizer (TOS) based square-wave tones. Seven of the eight
//! channels combine four octave-doubled square waves (16', 8', 4', 2' feet)
//! with fixed weights. CH1 exposes only the 2' output.
//!
//! Reference: Transistor Gijutsu June 1983, pp. 261-273
//! https://electro-music.com/forum/topic-31625.html
//!
//! Frequency generation uses the exact TOS divisors from Table 2 (p. 263). This
//! captures the chip's real deviation from the ideal scale of about 0.1 %
//! (p. 262). The largest one is 0.11 % for the note D. [`oscillators`] describes
//! the divider chain from the TOS to the feet.
//!
//! # Channels
//!
//! The feet come from the pin table in Figure 9(b) (p. 266). The article gives no
//! sides. The sides belong to the model of the PC-9801-14 board.
//!
//! | Channel    | Feet            | Side   |
//! |------------|-----------------|--------|
//! | CH1        | 2'              | center |
//! | CH2        | 16', 8', 4', 2' | center |
//! | CH3 to CH5 | 16', 8', 4', 2' | left   |
//! | CH6 to CH8 | 16', 8', 4', 2' | right  |
//!
//! The outputs of the chip are digital square waves with a duty of 50 % (p. 267).
//! External resistors mix the feet (Figure 13(b), p. 267).
//!
//! # Time
//!
//! The edges of all square waves lie at half cycles of the input clock. A key or
//! an enable mask changes the level at the CPU cycle of its write. A channel
//! without a key or without its enable bit is silent and holds its phase. The
//! oscillators get the writes from a log when the sound of a block is written.

mod oscillators;

use std::{iter, mem};

use oscillators::{CHANNELS, KEY_MASK, OUTPUT_SCALE, Oscillators, TICK_HERTZ};
use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, LevelSource, Rate, StereoMixer};

/// Clock of the oscillators.
const TICK_CLOCK: Clock = Clock::new(Rate::from_hertz(TICK_HERTZ));

/// Changes that fit into the log without an allocation.
///
/// Every new enable mask is a change. The fastest program is `REP OUTSD` to port
/// 0x0188 on the PC-9821AP. Each double word writes the ports 0x0188 and 0x018A.
/// One mask takes 35.7 cycles at 66 MHz with the wait states of the bus. A block
/// of 5 ms has 330000 cycles and about 9240 masks. The other models reach less
/// than 7900.
const RESERVED_EVENTS: usize = 12_288;

/// Mask of a channel number.
const CHANNEL_MASK: u8 = 0x07;

save_state::runtime_state_enum! {
/// Target of a [`Tms3631Event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tms3631EventKind {
    Key = 0,
    EnableMask = 1,
}}

save_state::runtime_state! {
/// Write of a key or of the enable mask at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tms3631Event {
    cycle: u64,
    kind: Tms3631EventKind,
    /// Number of the channel with the new key.
    channel: u8,
    value: u8,
}}

save_state::runtime_state! {
/// Complete mutable TMS3631 synthesis state.
#[derive(Debug, Clone, PartialEq)]
pub struct Tms3631State {
    keys: [u8; CHANNELS],
    enable_mask: u8,
    /// Changes after the last written block in time order.
    events: Vec<Tms3631Event>,
    oscillators: Oscillators,
    source: LevelSource,
}}

/// TMS3631-RI104 synthesizer.
#[derive(Debug, Clone)]
pub struct Tms3631 {
    state: Tms3631State,
    cycle_clock: Clock,
}

impl Tms3631 {
    /// Creates a chip without keys and with all channels disabled. `cycle_clock`
    /// is the clock of all cycle parameters.
    pub fn new(cycle_clock: Clock) -> Self {
        Self {
            state: Tms3631State {
                keys: [0; CHANNELS],
                enable_mask: 0,
                events: Vec::with_capacity(RESERVED_EVENTS),
                oscillators: Oscillators::new(),
                source: LevelSource::new(cycle_clock),
            },
            cycle_clock,
        }
    }

    /// Captures keys, oscillators and waiting changes.
    pub fn capture_state(&self) -> Tms3631State {
        self.state.clone()
    }

    /// Checks if `state` belongs to a chip with the same clocks.
    pub fn validate_state(&self, state: &Tms3631State) -> Result<(), StateValidationError> {
        state.source.validate_state(&())?;
        let source_clock = state.source.clock();
        if *source_clock != self.cycle_clock && *source_clock != TICK_CLOCK {
            return Err(StateValidationError::new("TMS3631 clock differs"));
        }
        if !state.events.is_sorted_by_key(|event| event.cycle) {
            return Err(StateValidationError::new(
                "TMS3631 changes are not in time order",
            ));
        }
        state.oscillators.validate_state()
    }

    /// Replaces the state after its validation.
    pub fn restore_state(&mut self, state: Tms3631State) -> Result<(), StateValidationError> {
        self.validate_state(&state)?;
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
        Ok(())
    }

    /// Loads a 6-bit key value into the given channel at `cycle`.
    ///
    /// Key format (datasheet Figure 4, p. 264):
    /// - bits 5:4 = octave (00 = lowest, 11 = highest)
    /// - bits 3:0 = note (0 = silent, 1 = C, 2 = C#, ..., 12 = B)
    ///
    /// Key 0 silences the channel. Entries with note = 0 or an invalid note are
    /// silent. Bits above the low six are ignored. The hardware only latches
    /// `key & 0x3F`.
    pub fn set_key(&mut self, channel: u8, key: u8, cycle: u64) {
        let channel = channel & CHANNEL_MASK;
        let key = key & KEY_MASK;
        let previous = mem::replace(&mut self.state.keys[usize::from(channel)], key);
        if key != previous {
            self.state.events.push(Tms3631Event {
                cycle,
                kind: Tms3631EventKind::Key,
                channel,
                value: key,
            });
        }
    }

    /// Sets the 8-bit channel-enable mask at `cycle` (port 0x0188 write). Bit `n`
    /// enables channel `n` (hardware CH`n+1`).
    pub fn set_enable(&mut self, mask: u8, cycle: u64) {
        let previous = mem::replace(&mut self.state.enable_mask, mask);
        if mask != previous {
            self.state.events.push(Tms3631Event {
                cycle,
                kind: Tms3631EventKind::EnableMask,
                channel: 0,
                value: mask,
            });
        }
    }

    /// Returns the current 8-bit enable mask.
    pub fn enable_mask(&self) -> u8 {
        self.state.enable_mask
    }

    /// Writes the sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let tick = TICK_CLOCK.ticks_before(self.cycle_clock.time(event.cycle));
            self.write_ticks(mixer, tick);
            let Tms3631State {
                oscillators,
                source,
                ..
            } = &mut self.state;
            match event.kind {
                Tms3631EventKind::Key => oscillators.set_key(event.channel, event.value),
                Tms3631EventKind::EnableMask => oscillators.set_enable_mask(event.value),
            }
            source.set_clock(self.cycle_clock);
            let change = (event.cycle, output_levels(oscillators));
            source.write_stereo(mixer, [OUTPUT_SCALE; 2], iter::once(change));
        }
        self.state.events = events;
        let end_tick = TICK_CLOCK.ticks_before(mixer.block_end());
        self.write_ticks(mixer, end_tick);
    }

    /// Writes the edges of the oscillators before `end_tick`.
    fn write_ticks(&mut self, mixer: &mut StereoMixer, end_tick: u64) {
        let Tms3631State {
            oscillators,
            source,
            ..
        } = &mut self.state;
        let changes = iter::from_fn(|| {
            let tick = oscillators.advance_to_edge(end_tick)?;
            Some((tick, output_levels(oscillators)))
        });
        source.set_clock(TICK_CLOCK);
        source.write_stereo(mixer, [OUTPUT_SCALE; 2], changes);
    }
}

/// Levels of both sides as values of a level source.
fn output_levels(oscillators: &Oscillators) -> [f32; 2] {
    oscillators.levels().map(|level| level as f32)
}

#[cfg(test)]
mod tests {
    use std::{
        f64::consts::{PI, TAU},
        ops::Range,
    };

    use allocation_counter::count_allocations;

    use super::*;
    use crate::measurement::{
        MIXER_DELAY, SETTLED_FRAMES, assert_close, highest_foreign_component, sine,
    };

    const CYCLE_HERTZ: u32 = 7_987_200;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    /// Pseudo channel for the enable mask.
    const ENABLE_MASK: u8 = 8;
    /// Highest A of the keyboard (octave 3, note A).
    const HIGHEST_A: u8 = 0x3A;
    /// Peak of a side channel.
    const SIDE_PEAK: f32 = 0.878_906_25;

    /// Cycle, channel and value of a write.
    type Write = (u64, u8, u8);

    fn write_value(chip: &mut Tms3631, (cycle, channel, value): Write) {
        if channel == ENABLE_MASK {
            chip.set_enable(value, cycle);
        } else {
            chip.set_key(channel, value, cycle);
        }
    }

    /// Plays `writes` in blocks that end at multiples of `block_cycles` and at the end of `cycles`.
    /// Returns the frames of both sides.
    fn play(
        chip: &mut Tms3631,
        mixer: &mut StereoMixer,
        writes: &[Write],
        block_cycles: u64,
        cycles: Range<u64>,
    ) -> [Vec<f32>; 2] {
        let mut sides = [Vec::new(), Vec::new()];
        let mut output = vec![0.0; 200_000];
        let mut start = cycles.start;
        let mut writes = writes.iter().copied().peekable();
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            while let Some(write) = writes.next_if(|(cycle, ..)| *cycle < end) {
                write_value(chip, write);
            }
            mixer.open_block(CYCLE_CLOCK.time(end));
            chip.write(mixer);
            let count = mixer.read(1.0, &mut output);
            for frame in output[..count].as_chunks::<2>().0 {
                sides[0].push(frame[0]);
                sides[1].push(frame[1]);
            }
            start = end;
        }
        sides
    }

    /// Plays one channel with a key from cycle 0 on.
    fn play_key(channel: u8, key: u8, end: u64) -> [Vec<f32>; 2] {
        let writes = [(0, channel, key), (0, ENABLE_MASK, 1 << channel)];
        let mut mixer = StereoMixer::default();
        play(
            &mut Tms3631::new(CYCLE_CLOCK),
            &mut mixer,
            &writes,
            40_000,
            0..end,
        )
    }

    /// Steps a chip at every CPU cycle and writes its levels at every cycle of a change.
    fn play_reference(writes: &[Write], end: u64) -> [Vec<f32>; 2] {
        const DIVISORS: [u32; 12] = [478, 451, 426, 402, 379, 358, 338, 319, 301, 284, 268, 253];
        /// CPU cycles of one half cycle of the input clock.
        const CYCLES_PER_TICK: u64 = 2;
        let mut keys = [0u8; 8];
        let mut half_periods = [478u32; 8];
        let mut counts = [0u32; 8];
        let mut dividers = [0u32; 8];
        let mut enable_mask = 0u8;
        let mut last_levels = [0.0; 2];
        let mut changes = Vec::new();
        let mut writes = writes.iter().copied().peekable();
        let has_note = |key: u8| (1..=12).contains(&(key % 16));
        for cycle in 0..end {
            while let Some((_, channel, value)) = writes.next_if(|(at, ..)| *at == cycle) {
                if channel == ENABLE_MASK {
                    enable_mask = value;
                    continue;
                }
                let index = usize::from(channel);
                keys[index] = value;
                if has_note(value) {
                    let octave = u32::from(value / 16 % 4);
                    let half_period = DIVISORS[usize::from(value % 16) - 1] * 8 / (1 << octave);
                    counts[index] = counts[index] * half_period / half_periods[index];
                    half_periods[index] = half_period;
                }
            }
            let mut levels = [0.0; 2];
            for channel in 0..8 {
                if enable_mask >> channel & 1 == 0 || !has_note(keys[channel]) {
                    continue;
                }
                if cycle % CYCLES_PER_TICK == 0 {
                    counts[channel] += 1;
                    if counts[channel] == half_periods[channel] {
                        counts[channel] = 0;
                        dividers[channel] += 1;
                    }
                }
                let foot = |divider: u32| {
                    let is_high = dividers[channel] / divider % 2 == 1;
                    if is_high { 1.0 } else { -1.0 }
                };
                let feet = foot(1) + 2.0 * foot(2) + 4.0 * foot(4) + 8.0 * foot(8);
                let [left, right] = match channel {
                    0 => [32.0 * foot(1); 2],
                    1 => [32.0 * feet; 2],
                    2..=4 => [feet, 0.0],
                    _ => [0.0, feet],
                };
                levels[0] += left;
                levels[1] += right;
            }
            if levels != last_levels {
                changes.push((cycle, levels));
                last_levels = levels;
            }
        }
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(end));
        // The product of the levels 480 and 15 for 4 samples of a frame and 32768 values.
        let scale = 4.0 * 480.0 / 32_768.0;
        LevelSource::new(CYCLE_CLOCK).write_stereo(&mut mixer, [scale; 2], changes);
        let mut output = vec![0.0; 200_000];
        let count = mixer.read(1.0, &mut output);
        [0, 1].map(|side| output[side..count].iter().copied().step_by(2).collect())
    }

    /// Reproducible keys and enable masks at uneven cycles.
    fn random_writes(seed: u32, cycles: Range<u64>) -> Vec<Write> {
        let mut state = seed;
        let mut random = |limit: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) % limit
        };
        let mut writes = Vec::new();
        let mut cycle = cycles.start;
        while cycle < cycles.end {
            // CH2 has a level far above the other channels and plays rarely.
            let (channel, value) = match random(10) {
                0..=1 => (ENABLE_MASK, random(256)),
                2 if random(4) != 0 => (1, 0),
                channel => (channel as u8 - 2, random(64)),
            };
            writes.push((cycle, channel, value as u8));
            let longest_pause = if random(3) == 0 { 40_000 } else { 60 };
            cycle += u64::from(random(longest_pause));
        }
        writes
    }

    #[test]
    fn every_level_matches_a_stepped_chip_for_every_block_split() {
        const END: u64 = 1_000_000;
        for seed in 0..8 {
            let writes = random_writes(seed, 0..END);
            let expected = play_reference(&writes, END);
            for block_cycles in [END, 40_000, 1_237, 16] {
                let mut mixer = StereoMixer::default();
                let mut chip = Tms3631::new(CYCLE_CLOCK);
                let output = play(&mut chip, &mut mixer, &writes, block_cycles, 0..END);
                for (output, expected) in output.iter().zip(&expected) {
                    assert!(expected.iter().any(|sample| *sample > 0.3));
                    // The levels of CH2 are 32 times higher.
                    let [output, expected] = [output, expected].map(|side| {
                        side.iter()
                            .map(|sample| sample / 32.0)
                            .collect::<Vec<f32>>()
                    });
                    assert_close(&output, &expected);
                }
            }
        }
    }

    #[test]
    fn feet_have_the_frequency_level_and_delay_of_a_square_wave() {
        for octave in 0..4u8 {
            for (note, divisor) in [(1, 478), (10, 284), (12, 253)] {
                let key = octave << 4 | note;
                let [side, _] = play_key(2, key, 8_000_000);
                let half_period = f64::from(divisor << (3 - octave));
                for foot in [1.0, 2.0, 4.0, 8.0] {
                    let frequency = f64::from(TICK_HERTZ) / 2.0 / half_period / foot;
                    // The first tick is at time 0. An edge is one tick before the end of its period.
                    let first_edge = (foot * half_period - 1.0) * 48_000.0 / f64::from(TICK_HERTZ);
                    let start = SETTLED_FRAMES as f64 - MIXER_DELAY - first_edge;
                    let (amplitude, phase) = sine(&side[SETTLED_FRAMES..], frequency, start);
                    let expected = foot * f64::from(OUTPUT_SCALE) * 4.0 / PI;
                    let error = 20.0 * (amplitude / expected).log10();
                    assert!(error.abs() < 0.02, "key {key:02X}, 1/{foot}: {error} dB");
                    let frames = phase / TAU * 48_000.0 / frequency;
                    assert!(
                        frames.abs() < 0.01,
                        "key {key:02X}, 1/{foot}: {frames} frames"
                    );
                }
            }
        }
    }

    #[test]
    fn highest_a_has_a_fundamental_of_879_hertz() {
        let [side, _] = play_key(2, HIGHEST_A, 8_000_000);
        let amplitude = |hertz| sine(&side[SETTLED_FRAMES..], hertz, 0.0).0;
        // The TOS gives FCLK / 284. The 16' foot is three stages below it.
        let lowest_foot = 1_996_800.0 / 284.0 / 8.0;
        assert!((lowest_foot - 878.87_f64).abs() < 0.01);
        assert!(amplitude(lowest_foot) > 0.5);
        assert!(amplitude(lowest_foot / 2.0) < 1e-4);
    }

    #[test]
    fn channels_have_their_side_and_level() {
        for channel in 0..8 {
            let sides = play_key(channel, 1, 2_000_000);
            let peaks = sides.map(|side| {
                side.iter()
                    .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
            });
            let expected = match channel {
                0 => [1.875; 2],
                1 => [28.125; 2],
                2..=4 => [SIDE_PEAK, 0.0],
                _ => [0.0, SIDE_PEAK],
            };
            for (peak, expected) in peaks.into_iter().zip(expected) {
                // The band limited edges have an overshoot.
                let range = expected - 1e-5..=1.2 * expected;
                assert!(range.contains(&peak), "channel {channel}: {peak}");
            }
        }
    }

    #[test]
    fn tones_have_no_foreign_components() {
        for key in [0x3C, HIGHEST_A, 0x35, 0x31, 0x2C, 0x11] {
            for channel in [0, 2] {
                let [side, _] = play_key(channel, key, 4_000_000);
                let side: Vec<f32> = side[SETTLED_FRAMES..][..16_384].to_vec();
                let fundamental = f64::from(TICK_HERTZ)
                    / f64::from(
                        [478, 451, 426, 402, 379, 358, 338, 319, 301, 284, 268, 253]
                            [usize::from(key % 16) - 1],
                    )
                    / f64::from(16u32 << (3 - key / 16));
                let highest = highest_foreign_component(&side, |hertz| {
                    (hertz / fundamental).round() * fundamental
                });
                assert!(highest < -110.0, "key {key:02X}: {highest} dB");
            }
        }
    }

    #[test]
    fn writes_have_the_exact_time_of_their_cycle() {
        /// CPU cycles after a write without an edge of the lowest key.
        const HELD_CYCLES: u64 = 7_600;
        for cycle in [377, 5_003, 12_345] {
            for writes in [
                [(0, ENABLE_MASK, 0x04), (cycle, 2, 0x01)],
                [(0, 2, 0x01), (cycle, ENABLE_MASK, 0x04)],
            ] {
                let end = cycle + HELD_CYCLES;
                let mut chip = Tms3631::new(CYCLE_CLOCK);
                let mut mixer = StereoMixer::default();
                let [side, _] = play(&mut chip, &mut mixer, &writes, end, 0..end);

                // All feet of a new tone are low.
                let mut mixer = StereoMixer::default();
                mixer.open_block(CYCLE_CLOCK.time(end));
                let step = [(cycle, -SIDE_PEAK)];
                LevelSource::new(CYCLE_CLOCK).write_mono(&mut mixer, [1.0; 2], step);
                let mut output = vec![0.0; 2 * side.len()];
                mixer.read(1.0, &mut output);
                let expected: Vec<f32> = output.into_iter().step_by(2).collect();
                assert!(expected.iter().any(|sample| *sample != 0.0));
                assert_close(&side, &expected);
            }
        }
    }

    #[test]
    fn key_change_continues_the_phase_and_silent_channels_hold_it() {
        let mut oscillators = Oscillators::new();
        oscillators.set_enable_mask(1);
        oscillators.set_key(0, 0x01);
        assert_eq!(oscillators.advance_to_edge(1_912), None);
        oscillators.set_key(0, 0x00);
        assert_eq!(oscillators.advance_to_edge(100_000), None);
        // Half of the half period is over. The rest of the new one has 239 ticks.
        oscillators.set_key(0, 0x31);
        assert_eq!(oscillators.advance_to_edge(200_000), Some(100_238));
        assert_eq!(oscillators.advance_to_edge(200_000), Some(100_716));
    }

    #[test]
    fn restored_chip_continues_bit_identically() {
        const SPLIT: u64 = 300_003;
        const WAITING: u64 = SPLIT + 700;
        const END: u64 = 1_000_000;
        for seed in 0..4 {
            let mut mixer = StereoMixer::default();
            let mut original = Tms3631::new(CYCLE_CLOCK);
            let start = random_writes(seed, 0..SPLIT);
            play(&mut original, &mut mixer, &start, 40_000, 0..SPLIT);
            for write in random_writes(seed + 100, SPLIT..WAITING) {
                write_value(&mut original, write);
            }

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
            let mut restored = Tms3631::new(CYCLE_CLOCK);
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored.state, original.state);
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();

            let rest = random_writes(seed + 200, WAITING..END);
            let expected = play(&mut original, &mut mixer, &rest, 40_000, SPLIT..END);
            let output = play(
                &mut restored,
                &mut restored_mixer,
                &rest,
                40_000,
                SPLIT..END,
            );
            assert!(output[0].iter().any(|sample| *sample > 0.3));
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = Tms3631::new(CYCLE_CLOCK);
        let mut disordered = Tms3631::new(CYCLE_CLOCK);
        disordered.set_enable(1, 20);
        disordered.set_enable(2, 10);
        assert!(target.restore_state(disordered.capture_state()).is_err());
        let other_clock = Tms3631::new(Clock::new(Rate::from_hertz(5_000_000)));
        assert!(target.restore_state(other_clock.capture_state()).is_err());
        assert!(target.restore_state(target.capture_state()).is_ok());
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 40_000;
        let mut mixer = StereoMixer::default();
        let mut chip = Tms3631::new(CYCLE_CLOCK);
        let mut output = [0.0; 480];
        let mut play_blocks = |chip: &mut Tms3631, blocks: Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * BLOCK_CYCLES;
                    for write in 0..2_048 {
                        let value = (write * 7 + block) as u8;
                        write_value(chip, (start + write * 19, write as u8 % 9, value));
                    }
                    mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                    chip.write(&mut mixer);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut chip, 0..20), 0);
        let state = chip.capture_state();
        chip.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut chip, 20..40), 0);
    }
    #[test]
    fn fastest_register_program_makes_no_allocation() {
        const BLOCK_CYCLES: u64 = 40_000;
        /// Changed enable masks of the fastest program in 5 ms.
        const MASKS: u64 = 9_240;
        let mut mixer = StereoMixer::default();
        let mut chip = Tms3631::new(CYCLE_CLOCK);
        for channel in 0..CHANNELS as u8 {
            chip.set_key(channel, 0x3C, 0);
        }
        let mut output = [0.0; 480];
        let mut most_events = 0;
        let (allocations, ()) = count_allocations(|| {
            for block in 0..20 {
                let start = block * BLOCK_CYCLES;
                for write in 0..MASKS {
                    let mask = (block + write) as u8;
                    chip.set_enable(mask, start + write * BLOCK_CYCLES / MASKS);
                }
                most_events = most_events.max(chip.state.events.len());
                mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                chip.write(&mut mixer);
                mixer.read(1.0, &mut output);
            }
        });
        assert!(most_events >= MASKS as usize);
        assert_eq!(allocations, 0);
    }
}
