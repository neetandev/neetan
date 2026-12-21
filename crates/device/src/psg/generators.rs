//! Tone, noise and envelope generators of the PSG.
//!
//! All generators count ticks of one clock, the input clock divided by 8. The level of a channel
//! changes only at a tick or with a register write.

/// Number of tone channels.
pub(super) const CHANNELS: usize = 3;

/// Level of one channel at maximum amplitude.
pub(super) const CHANNEL_PEAK: i32 = 16_382;

/// AY-3-8910 levels for the 32 steps of the envelope. Two steps share one of the 16 levels of the
/// chip.
pub(super) const AY_3_8910_LEVELS: [i16; 32] = [
    0, 0, 128, 128, 181, 181, 256, 256, 362, 362, 512, 512, 724, 724, 1024, 1024, 1448, 1448, 2048,
    2048, 2896, 2896, 4096, 4096, 5793, 5793, 8192, 8192, 11584, 11584, 16382, 16382,
];

/// YM2149 levels for the 32 steps of the envelope.
pub(super) const YM2149_LEVELS: [i16; 32] = [
    0, 32, 78, 141, 178, 222, 262, 306, 369, 441, 509, 585, 701, 836, 965, 1112, 1334, 1595, 1853,
    2146, 2576, 3081, 3576, 4135, 5000, 6006, 7023, 8155, 9963, 11976, 14132, 16382,
];

/// Register of the noise period.
const REGISTER_NOISE_PERIOD: usize = 0x06;
/// Register of the tone and noise enables and of the port directions.
const REGISTER_MIXER: u8 = 0x07;
/// Amplitude register of the first channel.
const REGISTER_AMPLITUDE_A: u8 = 0x08;
/// Amplitude register of the last channel.
const REGISTER_AMPLITUDE_C: u8 = 0x0A;
/// Register of the low byte of the envelope period.
const REGISTER_ENVELOPE_FINE: usize = 0x0B;
/// Register of the high byte of the envelope period.
const REGISTER_ENVELOPE_COARSE: usize = 0x0C;
/// Register of the envelope shape. A write starts the envelope.
pub(super) const REGISTER_ENVELOPE_SHAPE: u8 = 0x0D;
/// Number of registers of the generators. The ports have the registers after them.
pub(super) const GENERATOR_REGISTERS: usize = 0x0E;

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
/// Generators at the end of the written sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Generators {
    registers: [u8; GENERATOR_REGISTERS],
    tone_counters: [PeriodCounter; CHANNELS],
    tone_outputs: [bool; CHANNELS],
    noise_counter: PeriodCounter,
    /// Shift register with 17 bits. Bit 0 is the output.
    noise_shift: u32,
    envelope_counter: PeriodCounter,
    /// Steps since the start of the envelope. A repeating envelope counts two ramps.
    envelope_step: u64,
    /// Number of counted ticks.
    elapsed_ticks: u64,
}}

impl Generators {
    /// Creates the generators in the power-on state.
    pub(super) fn new() -> Self {
        Self {
            registers: [0; GENERATOR_REGISTERS],
            tone_counters: [PeriodCounter::default(); CHANNELS],
            tone_outputs: [false; CHANNELS],
            noise_counter: PeriodCounter::default(),
            noise_shift: 1,
            envelope_counter: PeriodCounter::default(),
            envelope_step: 0,
            elapsed_ticks: 0,
        }
    }

    /// Writes a register. Returns whether the write can change a level before the next tick.
    pub(super) fn write(&mut self, register: u8, value: u8) -> bool {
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
    pub(super) fn advance_to_event(&mut self, end_tick: u64) -> Option<u64> {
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

    /// Levels of the channels from 0 to [`CHANNEL_PEAK`].
    pub(super) fn channel_levels(&self, levels: &[i16; 32]) -> [i32; CHANNELS] {
        let mixer = self.registers[usize::from(REGISTER_MIXER)];
        let noise_output = self.noise_shift & 1 != 0;
        std::array::from_fn(|channel| {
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
            i32::from(levels[step])
        })
    }

    /// Ticks until the next event that can change the level of a channel.
    fn ticks_to_audible_event(&self) -> Option<u64> {
        let mixer = self.registers[usize::from(REGISTER_MIXER)];
        let mut next = u64::MAX;
        let mut has_noise = false;
        let mut has_envelope = false;
        for channel in 0..CHANNELS {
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
        for channel in 0..CHANNELS {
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

    /// Returns generators with the amplitude `amplitude` and the mixer value `mixer` on channel A.
    fn generators(mixer: u8, amplitude: u8) -> Generators {
        let mut generators = Generators::new();
        generators.write(REGISTER_MIXER, mixer);
        generators.write(REGISTER_AMPLITUDE_A, amplitude);
        generators
    }

    #[test]
    fn noise_has_the_sequence_of_a_17_bit_shift_register() {
        const SEQUENCE_LENGTH: usize = (1 << 17) - 1;
        let mut generators = generators(0x37, 0x0F);
        let mut high_outputs = 0;
        for shift in 1..=SEQUENCE_LENGTH {
            let tick = generators.advance_to_event(u64::MAX);
            assert_eq!(tick, Some(2 * shift as u64 - 1));
            high_outputs += usize::from(generators.channel_levels(&AY_3_8910_LEVELS)[0] > 0);
            assert_eq!(generators.noise_shift == 1, shift == SEQUENCE_LENGTH);
        }
        assert_eq!(high_outputs, SEQUENCE_LENGTH.div_ceil(2));
    }

    #[test]
    fn periods_0_and_1_are_equal() {
        for registers in [[0, 1], [6, 6], [11, 11]] {
            let play = |period| {
                let mut generators = generators(0x00, 0x1F);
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
            let mut generators = generators(0x3F, 0x10);
            generators.write(REGISTER_ENVELOPE_FINE as u8, 3);
            generators.write(REGISTER_ENVELOPE_SHAPE, shape as u8);
            for (ramp, steps) in ramps.into_iter().enumerate() {
                for (step, level_step) in [0, 15, 31].into_iter().zip(steps) {
                    let end_tick = 3 * (32 * ramp as u64 + step);
                    while generators.advance_to_event(end_tick).is_some() {}
                    let levels = generators.channel_levels(&YM2149_LEVELS);
                    let expected = i32::from(YM2149_LEVELS[level_step]);
                    assert_eq!(levels[0], expected, "shape {shape:X} ramp {ramp}");
                }
            }
        }
    }

    #[test]
    fn held_envelope_and_silent_channels_have_no_events() {
        let mut held = generators(0x3F, 0x10);
        held.write(REGISTER_ENVELOPE_SHAPE, 0x0D);
        assert_eq!(
            std::iter::from_fn(|| held.advance_to_event(1_000)).count(),
            32
        );
        assert_eq!(generators(0x00, 0x00).advance_to_event(1_000), None);
    }
}
