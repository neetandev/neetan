//! Square wave sound part of the PSG and FM chips.
//!
//! # Chips
//!
//! The AY-3-8910, the YM2149 and the SSG part of the OPN chips are different chips with the same
//! counting logic: three tone counters, a noise generator with a 17 bit shift register and an
//! envelope with 32 steps for one ramp. [`Ssg`] holds this shared logic. The chips differ here:
//!
//! | Chip           | Levels                                 | Clocks of one tick           |
//! |----------------|----------------------------------------|------------------------------|
//! | AY-3-8910      | 16 levels, each one for two steps      | 8                            |
//! | YM2149         | 32 levels                              | 8                            |
//! | YM2203         | 32 levels                              | 16, 8 or 4 by the prescaler  |
//! | YM2608         | 32 levels                              | 32, 16 or 8 by the prescaler |
//! | YM2610, YMF288 | 32 levels                              | 32                           |
//!
//! They also differ in the I/O ports. The AY-3-8910, the YM2149 and the YM2203 return the external
//! value of a port that is an input. The YM2608 returns the written value. The YM2610 and the
//! YMF288 have no ports and return 0xFF.
//!
//! # Registers
//!
//! | Register   | Bits     | Function                                              |
//! |------------|----------|-------------------------------------------------------|
//! | 00, 02, 04 | xxxxxxxx | Tone period of channel A, B, C, low byte              |
//! | 01, 03, 05 | ----xxxx | Tone period of channel A, B, C, high bits             |
//! | 06         | ---xxxxx | Noise period                                          |
//! | 07         | x------- | Port B, input (0) or output (1)                       |
//! |            | -x------ | Port A, input (0) or output (1)                       |
//! |            | --xxx--- | Noise of channel C, B, A, enabled (0) or disabled (1) |
//! |            | -----xxx | Tone of channel C, B, A, enabled (0) or disabled (1)  |
//! | 08, 09, 0A | ---x---- | Level of channel A, B, C, fixed (0) or envelope (1)   |
//! |            | ----xxxx | Fixed level of channel A, B, C                        |
//! | 0B, 0C     | xxxxxxxx | Envelope period, low and high byte                    |
//! | 0D         | ----x--- | Envelope shape: continue                              |
//! |            | -----x-- | Envelope shape: attack                                |
//! |            | ------x- | Envelope shape: alternate                             |
//! |            | -------x | Envelope shape: hold                                  |
//! | 0E, 0F     | xxxxxxxx | Parallel I/O ports A and B                            |
//!
//! # Ticks
//!
//! All generators count ticks of one clock. The level of a channel changes only at a tick or with a
//! register write. A tone has its edges after each period of ticks. The noise generator shifts after
//! twice its period and the envelope steps after its period. A period of 0 equals a period of 1.

mod registers;

pub use registers::{SSG_REGISTERS, SsgRegisters};

use crate::tables::{AY_3_8910_LEVELS, YM2149_LEVELS};

/// AY-3-8910 specialization selector for [`Ssg`].
pub const SSG_VARIANT_AY_3_8910: u8 = 0;
/// YM2149 specialization selector for [`Ssg`].
pub const SSG_VARIANT_YM2149: u8 = 1;
/// Specialization selector for the [`Ssg`] of the FM chips YM2203, YM2608, YM2610 and YMF288.
pub const SSG_VARIANT_OPN: u8 = 2;

/// Number of tone channels.
pub const SSG_CHANNELS: usize = 3;

/// Level of one channel at maximum amplitude.
pub const SSG_CHANNEL_PEAK: i32 = 16_382;

/// Input clocks of one tick of the AY-3-8910 and the YM2149.
pub const PSG_TICK_CLOCKS: u32 = 8;

/// Register of the noise period.
const REGISTER_NOISE_PERIOD: usize = 0x06;
/// Register of the tone and noise enables and of the port directions.
pub(crate) const REGISTER_MIXER: u8 = 0x07;
/// Amplitude register of the first channel.
const REGISTER_AMPLITUDE_A: u8 = 0x08;
/// Amplitude register of the last channel.
const REGISTER_AMPLITUDE_C: u8 = 0x0A;
/// Register of the low byte of the envelope period.
const REGISTER_ENVELOPE_FINE: usize = 0x0B;
/// Register of the high byte of the envelope period.
const REGISTER_ENVELOPE_COARSE: usize = 0x0C;
/// Register of the envelope shape. A write starts the envelope.
pub(crate) const REGISTER_ENVELOPE_SHAPE: u8 = 0x0D;
/// Number of registers of the generators. The ports have the registers after them.
pub const SSG_GENERATOR_REGISTERS: usize = 0x0E;

/// Amplitude bit that selects the envelope.
const AMPLITUDE_ENVELOPE: u8 = 0x10;

/// Ticks of the noise generator for one unit of its period.
const NOISE_TICKS_PER_PERIOD: u32 = 2;

/// Steps of one envelope ramp.
const ENVELOPE_STEPS: u64 = 32;
/// Steps after which a repeating envelope is at its start again.
const ENVELOPE_CYCLE_STEPS: u64 = 2 * ENVELOPE_STEPS;

save_state::runtime_state! {
/// Counter with an event after each period.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PeriodCounter {
    count: u32,
}}

impl PeriodCounter {
    /// Ticks until the next event. A count above a new period gives the event at the next tick.
    fn ticks_to_event(self, period: u32) -> u64 {
        u64::from(period.saturating_sub(self.count).max(1))
    }

    /// Counts `ticks` and returns the number of events. `period` is not 0.
    fn advance(&mut self, ticks: u64, period: u32) -> u64 {
        let first_event = self.ticks_to_event(period);
        if ticks < first_event {
            self.count += ticks as u32;
            return 0;
        }
        let rest = ticks - first_event;
        if rest < u64::from(period) {
            self.count = rest as u32;
            return 1;
        }
        self.count = (rest % u64::from(period)) as u32;
        1 + rest / u64::from(period)
    }
}

save_state::runtime_state! {
/// Tone, noise and envelope generators of an SSG.
///
/// The generators skip the ticks without a level change. [`advance_to_event`](Self::advance_to_event)
/// gives the ticks with a possible change and [`channel_levels`](Self::channel_levels) the levels
/// after it. [`clock`](Self::clock) counts a single tick.
///
/// `VARIANT` selects the chip and with it the table of levels. The module documentation lists the
/// other differences between the chips. They belong to the chip types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ssg<const VARIANT: u8> {
    registers: [u8; SSG_GENERATOR_REGISTERS],
    tone_counters: [PeriodCounter; SSG_CHANNELS],
    tone_outputs: [bool; SSG_CHANNELS],
    noise_counter: PeriodCounter,
    /// Shift register with 17 bits. Bit 0 is the output.
    noise_shift: u32,
    envelope_counter: PeriodCounter,
    /// Steps since the start of the envelope. A repeating envelope counts two ramps.
    envelope_step: u64,
    /// Number of counted ticks since the last restart of the count.
    elapsed_ticks: u64,
}}

impl<const VARIANT: u8> Ssg<VARIANT> {
    /// Levels of the envelope steps.
    const LEVELS: &'static [i16; 32] = match VARIANT {
        SSG_VARIANT_AY_3_8910 => &AY_3_8910_LEVELS,
        SSG_VARIANT_YM2149 | SSG_VARIANT_OPN => &YM2149_LEVELS,
        _ => panic!("unknown SSG variant"),
    };

    /// Creates the generators in the power-on state.
    pub fn new() -> Self {
        Self {
            registers: [0; SSG_GENERATOR_REGISTERS],
            tone_counters: [PeriodCounter::default(); SSG_CHANNELS],
            tone_outputs: [false; SSG_CHANNELS],
            noise_counter: PeriodCounter::default(),
            noise_shift: 1,
            envelope_counter: PeriodCounter::default(),
            envelope_step: 0,
            elapsed_ticks: 0,
        }
    }

    /// Restarts the count of the ticks at 0. The generators keep their state.
    pub fn restart_ticks(&mut self) {
        self.elapsed_ticks = 0;
    }

    /// Writes one of the [`SSG_GENERATOR_REGISTERS`]. Returns whether the write can change a level
    /// before the next tick.
    pub fn write(&mut self, register: u8, value: u8) -> bool {
        self.registers[usize::from(register)] = value;
        match register {
            REGISTER_ENVELOPE_SHAPE => {
                self.envelope_step = 0;
                true
            }
            REGISTER_MIXER | REGISTER_AMPLITUDE_A..=REGISTER_AMPLITUDE_C => true,
            _ => false,
        }
    }

    /// Counts up to the next tick with an audible event and returns this tick. Without an event
    /// before `end_tick` it counts up to `end_tick`.
    pub fn advance_to_event(&mut self, end_tick: u64) -> Option<u64> {
        let remaining = end_tick.saturating_sub(self.elapsed_ticks);
        match self.ticks_to_audible_event() {
            Some(ticks) if ticks <= remaining => {
                self.advance(ticks);
                Some(self.elapsed_ticks - 1)
            }
            _ => {
                self.advance(remaining);
                None
            }
        }
    }

    /// Counts one tick and returns the levels after it.
    pub fn clock(&mut self) -> [i32; SSG_CHANNELS] {
        self.advance(1);
        self.channel_levels()
    }

    /// Levels of the channels from 0 to [`SSG_CHANNEL_PEAK`].
    pub fn channel_levels(&self) -> [i32; SSG_CHANNELS] {
        let mixer = self.registers[usize::from(REGISTER_MIXER)];
        let noise_output = self.noise_shift & 1 != 0;
        core::array::from_fn(|channel| {
            let tone_is_high = !is_tone_enabled(mixer, channel) || self.tone_outputs[channel];
            let noise_is_high = !is_noise_enabled(mixer, channel) || noise_output;
            if !tone_is_high || !noise_is_high {
                return 0;
            }
            let amplitude = self.amplitude(channel);
            let step = if amplitude & AMPLITUDE_ENVELOPE != 0 {
                self.envelope_level_step()
            } else {
                // A fixed amplitude has the level of the upper one of its two envelope steps.
                match amplitude & 0x0F {
                    0 => 0,
                    amplitude => 2 * usize::from(amplitude) + 1,
                }
            };
            i32::from(Self::LEVELS[step])
        })
    }

    /// Ticks until the next event that can change the level of a channel.
    fn ticks_to_audible_event(&self) -> Option<u64> {
        let mixer = self.registers[usize::from(REGISTER_MIXER)];
        let mut next = u64::MAX;
        let mut has_noise = false;
        let mut has_envelope = false;
        for channel in 0..SSG_CHANNELS {
            let amplitude = self.amplitude(channel);
            if amplitude == 0 {
                continue;
            }
            if is_tone_enabled(mixer, channel) {
                let counter = self.tone_counters[channel];
                next = next.min(counter.ticks_to_event(self.tone_period(channel)));
            }
            has_noise |= is_noise_enabled(mixer, channel);
            has_envelope |= amplitude & AMPLITUDE_ENVELOPE != 0;
        }
        if has_noise {
            next = next.min(self.noise_counter.ticks_to_event(self.noise_period()));
        }
        if has_envelope && !self.envelope_is_held() {
            let period = self.envelope_period();
            next = next.min(self.envelope_counter.ticks_to_event(period));
        }
        (next != u64::MAX).then_some(next)
    }

    /// Counts `ticks` in all generators.
    fn advance(&mut self, ticks: u64) {
        self.elapsed_ticks += ticks;
        for channel in 0..SSG_CHANNELS {
            let period = self.tone_period(channel);
            let edges = self.tone_counters[channel].advance(ticks, period);
            self.tone_outputs[channel] ^= edges & 1 != 0;
        }
        for _ in 0..self.noise_counter.advance(ticks, self.noise_period()) {
            let feedback = (self.noise_shift ^ (self.noise_shift >> 3)) & 1;
            self.noise_shift = (self.noise_shift >> 1) | (feedback << 16);
        }
        let steps = self.envelope_counter.advance(ticks, self.envelope_period());
        self.envelope_step += steps;
        if self.envelope_step >= ENVELOPE_STEPS && self.envelope_has_one_ramp() {
            self.envelope_step = ENVELOPE_STEPS;
        } else {
            self.envelope_step %= ENVELOPE_CYCLE_STEPS;
        }
    }

    /// Bits of the amplitude register of `channel`. The value 0 is a silent channel.
    fn amplitude(&self, channel: usize) -> u8 {
        self.registers[usize::from(REGISTER_AMPLITUDE_A) + channel] & 0x1F
    }

    /// Ticks of half a period of a tone.
    fn tone_period(&self, channel: usize) -> u32 {
        let [fine, coarse] = [self.registers[2 * channel], self.registers[2 * channel + 1]];
        u32::from(u16::from_le_bytes([fine, coarse & 0x0F])).max(1)
    }

    /// Ticks between two shifts of the noise generator.
    fn noise_period(&self) -> u32 {
        let period = u32::from(self.registers[REGISTER_NOISE_PERIOD] & 0x1F);
        NOISE_TICKS_PER_PERIOD * period.max(1)
    }

    /// Ticks of one envelope step.
    fn envelope_period(&self) -> u32 {
        let fine = self.registers[REGISTER_ENVELOPE_FINE];
        let coarse = self.registers[REGISTER_ENVELOPE_COARSE];
        u32::from(u16::from_le_bytes([fine, coarse])).max(1)
    }

    /// Continue, attack, alternate and hold bits of the envelope shape.
    fn envelope_shape(&self) -> [bool; 4] {
        let shape = self.registers[usize::from(REGISTER_ENVELOPE_SHAPE)];
        [0x08, 0x04, 0x02, 0x01].map(|bit| shape & bit != 0)
    }

    /// Whether the envelope holds its level after the first ramp.
    fn envelope_has_one_ramp(&self) -> bool {
        let [continues, _, _, holds] = self.envelope_shape();
        holds || !continues
    }

    /// Whether the level of the envelope is constant until the next write of its shape.
    fn envelope_is_held(&self) -> bool {
        self.envelope_step >= ENVELOPE_STEPS && self.envelope_has_one_ramp()
    }

    /// Index of the present envelope level in the table of levels.
    fn envelope_level_step(&self) -> usize {
        let [continues, attack, alternates, _] = self.envelope_shape();
        const LAST_STEP: u64 = ENVELOPE_STEPS - 1;
        if self.envelope_is_held() {
            return if continues && attack != alternates {
                LAST_STEP as usize
            } else {
                0
            };
        }
        let step = self.envelope_step % ENVELOPE_STEPS;
        let is_second_ramp = self.envelope_step >= ENVELOPE_STEPS;
        let rises = attack != (alternates && is_second_ramp);
        (if rises { step } else { LAST_STEP - step }) as usize
    }
}

impl<const VARIANT: u8> Default for Ssg<VARIANT> {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the mixer register connects the tone of `channel`.
fn is_tone_enabled(mixer: u8, channel: usize) -> bool {
    mixer & (0x01 << channel) == 0
}

/// Whether the mixer register connects the noise to `channel`.
fn is_noise_enabled(mixer: u8, channel: usize) -> bool {
    mixer & (0x08 << channel) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_gives_the_same_events_for_every_step_length() {
        for period in [1, 2, 3, 7, 31] {
            for start_count in [0, 1, 6, 40] {
                for ticks in 0..100 {
                    let start = PeriodCounter { count: start_count };
                    let mut single = start;
                    let events: u64 = (0..ticks).map(|_| single.advance(1, period)).sum();
                    let mut whole = start;
                    assert_eq!(whole.advance(ticks, period), events);
                    assert_eq!(whole, single);
                    if ticks == start.ticks_to_event(period) {
                        assert_eq!(events, 1);
                    }
                }
            }
        }
    }

    /// Returns an SSG with the amplitude `amplitude` and the mixer value `mixer` on channel A.
    fn ssg<const VARIANT: u8>(mixer: u8, amplitude: u8) -> Ssg<VARIANT> {
        let mut generators = Ssg::new();
        generators.write(REGISTER_MIXER, mixer);
        generators.write(REGISTER_AMPLITUDE_A, amplitude);
        generators
    }

    #[test]
    fn noise_has_the_sequence_of_a_17_bit_shift_register() {
        const SEQUENCE_LENGTH: usize = (1 << 17) - 1;
        let mut generators: Ssg<SSG_VARIANT_YM2149> = ssg(0x37, 0x0F);
        let mut high_outputs = 0;
        for shift in 1..=SEQUENCE_LENGTH {
            let tick = generators.advance_to_event(u64::MAX);
            assert_eq!(tick, Some(2 * shift as u64 - 1));
            high_outputs += usize::from(generators.channel_levels()[0] > 0);
            assert_eq!(generators.noise_shift == 1, shift == SEQUENCE_LENGTH);
        }
        assert_eq!(high_outputs, SEQUENCE_LENGTH.div_ceil(2));
    }

    #[test]
    fn periods_0_and_1_are_equal() {
        for registers in [[0, 1], [6, 6], [11, 11]] {
            let play = |period| {
                let mut generators: Ssg<SSG_VARIANT_YM2149> = ssg(0x00, 0x1F);
                generators.write(REGISTER_ENVELOPE_SHAPE, 0x0E);
                generators.write(registers[0], period);
                let events = std::iter::from_fn(|| generators.advance_to_event(500));
                events.collect::<Vec<u64>>()
            };
            assert_eq!(play(0), play(1));
        }
    }

    #[test]
    fn envelope_shapes_have_their_ramps() {
        const FALL: [usize; 3] = [31, 16, 0];
        const RISE: [usize; 3] = [0, 15, 31];
        const LOW: [usize; 3] = [0; 3];
        const HIGH: [usize; 3] = [31; 3];
        let shapes = [
            [FALL, LOW, LOW],
            [FALL, LOW, LOW],
            [FALL, LOW, LOW],
            [FALL, LOW, LOW],
            [RISE, LOW, LOW],
            [RISE, LOW, LOW],
            [RISE, LOW, LOW],
            [RISE, LOW, LOW],
            [FALL, FALL, FALL],
            [FALL, LOW, LOW],
            [FALL, RISE, FALL],
            [FALL, HIGH, HIGH],
            [RISE, RISE, RISE],
            [RISE, HIGH, HIGH],
            [RISE, FALL, RISE],
            [RISE, LOW, LOW],
        ];
        for (shape, ramps) in shapes.into_iter().enumerate() {
            let mut generators: Ssg<SSG_VARIANT_YM2149> = ssg(0x3F, 0x10);
            generators.write(REGISTER_ENVELOPE_FINE as u8, 3);
            generators.write(REGISTER_ENVELOPE_SHAPE, shape as u8);
            for (ramp, steps) in ramps.into_iter().enumerate() {
                for (step, level_step) in [0, 15, 31].into_iter().zip(steps) {
                    let end_tick = 3 * (32 * ramp as u64 + step);
                    while generators.advance_to_event(end_tick).is_some() {}
                    let levels = generators.channel_levels();
                    let expected = i32::from(YM2149_LEVELS[level_step]);
                    assert_eq!(levels[0], expected, "shape {shape:X} ramp {ramp}");
                }
            }
        }
    }

    #[test]
    fn held_envelope_and_silent_channels_have_no_events() {
        let mut held: Ssg<SSG_VARIANT_YM2149> = ssg(0x3F, 0x10);
        held.write(REGISTER_ENVELOPE_SHAPE, 0x0D);
        assert_eq!(
            std::iter::from_fn(|| held.advance_to_event(1_000)).count(),
            32
        );
        let mut silent: Ssg<SSG_VARIANT_YM2149> = ssg(0x00, 0x00);
        assert_eq!(silent.advance_to_event(1_000), None);
    }

    /// Returns the levels of the 16 fixed amplitudes and of the 32 steps of a rising envelope.
    fn played_levels<const VARIANT: u8>() -> ([i32; 16], [i32; 32]) {
        let fixed = std::array::from_fn(|amplitude| {
            ssg::<VARIANT>(0x3F, amplitude as u8).channel_levels()[0]
        });
        let mut generators = ssg::<VARIANT>(0x3F, 0x10);
        generators.write(REGISTER_ENVELOPE_SHAPE, 0x0D);
        let mut levels = generators.channel_levels();
        let envelope = std::array::from_fn(|_| {
            let level = levels[0];
            levels = generators.clock();
            level
        });
        (fixed, envelope)
    }

    #[test]
    fn every_chip_has_its_own_levels() {
        let (ay_fixed, ay_envelope) = played_levels::<SSG_VARIANT_AY_3_8910>();
        let (ym_fixed, ym_envelope) = played_levels::<SSG_VARIANT_YM2149>();
        for step in 0..32 {
            assert_eq!(ay_envelope[step], ay_fixed[step / 2], "step {step}");
        }
        assert!(ym_envelope.is_sorted_by(|low, high| low < high));
        assert_eq!(ym_fixed[0], 0);
        for amplitude in 1..16 {
            assert_eq!(ym_fixed[amplitude], ym_envelope[2 * amplitude + 1]);
        }
        assert_eq!(ay_fixed[15], SSG_CHANNEL_PEAK);
        assert_eq!(ym_fixed[15], SSG_CHANNEL_PEAK);
        assert_ne!(ay_fixed[1..15], ym_fixed[1..15]);
        assert_eq!(
            played_levels::<SSG_VARIANT_OPN>(),
            played_levels::<SSG_VARIANT_YM2149>()
        );
    }

    #[test]
    fn a_restarted_count_keeps_the_generators() {
        let mut continued: Ssg<SSG_VARIANT_OPN> = ssg(0x00, 0x1F);
        continued.write(REGISTER_ENVELOPE_SHAPE, 0x0E);
        for (register, value) in [(0, 7), (6, 3), (11, 5)] {
            continued.write(register, value);
        }
        while continued.advance_to_event(1_000).is_some() {}
        let mut restarted = continued.clone();
        restarted.restart_ticks();
        for _ in 0..500 {
            let tick = continued.advance_to_event(u64::MAX).unwrap();
            assert_eq!(restarted.advance_to_event(u64::MAX), Some(tick - 1_000));
            assert_eq!(restarted.channel_levels(), continued.channel_levels());
        }
    }
}
