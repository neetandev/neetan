//! Sound of the AY-3-8910.
//!
//! The C++ library has no AY-3-8910 and there is no golden data for it. The chip counts like the
//! YM2149, whose golden tests check the counters. These tests play the same programs on both chips
//! and compare the steps of the levels. They also compare the AY-3-8910 with a model that steps
//! every counter tick by tick.

mod common;

use common::harness::*;
use ymfm_oxide::{PsgFamily, SSG_CHANNELS, SSG_VARIANT_AY_3_8910, SSG_VARIANT_YM2149};

/// Levels of the 16 amplitudes of the AY-3-8910. Each one is 3 dB above the one before it.
const AMPLITUDE_LEVELS: [i32; 16] = [
    0, 128, 181, 256, 362, 512, 724, 1024, 1448, 2048, 2896, 4096, 5793, 8192, 11584, 16382,
];

/// Returns the levels of the 32 envelope steps of a chip.
fn envelope_levels<const VARIANT: u8>() -> Vec<i32> {
    let mut chip = setup_psg::<VARIANT>();
    for (register, value) in [(0x07, 0x3F), (0x08, 0x10), (0x0B, 0x02), (0x0D, 0x0D)] {
        write_reg_psg(&mut chip, register, value);
    }
    let samples = generate_3_psg(&mut chip, 64);
    samples.chunks(2).map(|step| step[0][0]).collect()
}

#[test]
fn envelope_holds_each_of_the_16_levels_for_two_steps() {
    let levels = envelope_levels::<SSG_VARIANT_AY_3_8910>();
    for (step, level) in levels.into_iter().enumerate() {
        assert_eq!(level, AMPLITUDE_LEVELS[step / 2], "step {step}");
    }
}

#[test]
fn fixed_amplitudes_have_the_16_levels() {
    let mut chip = setup_psg::<SSG_VARIANT_AY_3_8910>();
    write_reg_psg(&mut chip, 0x07, 0x3F);
    for amplitude in 0..16u8 {
        write_reg_psg(&mut chip, 0x09, amplitude);
        let level = AMPLITUDE_LEVELS[usize::from(amplitude)];
        assert_eq!(generate_3_psg(&mut chip, 1), [[0, level, 0]]);
    }
}

#[test]
fn scenarios_have_the_steps_of_the_ym2149() {
    let ym2149_levels = envelope_levels::<SSG_VARIANT_YM2149>();
    for name in PSG_SCENARIOS {
        let samples = psg_scenario::<SSG_VARIANT_AY_3_8910>(name);
        let ym2149_samples = psg_scenario::<SSG_VARIANT_YM2149>(name);
        assert_eq!(samples.len(), ym2149_samples.len());
        for (sample, ym2149_sample) in samples.into_iter().zip(ym2149_samples) {
            let expected = ym2149_sample.map(|level| {
                let step = ym2149_levels.binary_search(&level).unwrap();
                AMPLITUDE_LEVELS[step / 2]
            });
            assert_eq!(sample, expected, "{name}");
        }
    }
}

/// Model of the AY-3-8910 that steps every counter at every tick.
#[derive(Default)]
struct SteppedChip {
    registers: [u8; 14],
    tone_counts: [u32; SSG_CHANNELS],
    tones: [bool; SSG_CHANNELS],
    noise_count: u32,
    noise: u32,
    envelope_count: u32,
    /// Steps with 16 levels since the start of the envelope.
    envelope_half_steps: u32,
}

impl SteppedChip {
    fn write(&mut self, register: u8, value: u8) {
        self.registers[usize::from(register)] = value;
        if register == 13 {
            self.envelope_half_steps = 0;
        }
    }

    fn period(&self, fine: usize, coarse_mask: u8) -> u32 {
        let coarse = self.registers[fine + 1] & coarse_mask;
        u32::from(self.registers[fine]) + 256 * u32::from(coarse)
    }

    fn envelope_amplitude(&self) -> u32 {
        let step = self.envelope_half_steps / 2 % 16;
        let ramp = self.envelope_half_steps / 32;
        let [falls, rises] = [15 - step, step];
        match (self.registers[13] % 16, ramp) {
            (0..=3 | 8..=11, 0) => falls,
            (4..=7 | 12..=15, 0) => rises,
            (0..=7 | 9 | 15, _) => 0,
            (11 | 13, _) => 15,
            (8, _) => falls,
            (12, _) => rises,
            (10, ramp) => [falls, rises][ramp as usize % 2],
            (_, ramp) => [rises, falls][ramp as usize % 2],
        }
    }

    fn clock(&mut self) -> [i32; SSG_CHANNELS] {
        for channel in 0..SSG_CHANNELS {
            self.tone_counts[channel] += 1;
            if self.tone_counts[channel] >= self.period(2 * channel, 0x0F) {
                self.tone_counts[channel] = 0;
                self.tones[channel] = !self.tones[channel];
            }
        }
        self.noise_count += 1;
        if self.noise_count >= 2 && self.noise_count >= 2 * u32::from(self.registers[6] % 32) {
            self.noise_count = 0;
            let feedback = (self.noise ^ self.noise >> 3) & 1;
            self.noise = self.noise >> 1 | feedback << 16;
        }
        self.envelope_count += 1;
        if self.envelope_count >= self.period(11, 0xFF) {
            self.envelope_count = 0;
            self.envelope_half_steps += 1;
        }
        std::array::from_fn(|channel| {
            let mixer = self.registers[7] >> channel;
            let tone = self.tones[channel] || mixer & 0x01 != 0;
            let noise = self.noise & 1 != 0 || mixer & 0x08 != 0;
            let amplitude = match self.registers[8 + channel] {
                value if value & 0x10 != 0 => self.envelope_amplitude(),
                value => u32::from(value % 16),
            };
            i32::from(tone && noise) * AMPLITUDE_LEVELS[amplitude as usize]
        })
    }
}

#[test]
fn random_programs_match_a_chip_that_steps_tick_by_tick() {
    let mut state = 1u32;
    let mut random = |limit: u32| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) % limit
    };
    let mut highest = 0;
    for _ in 0..50 {
        let mut chip: PsgFamily<SSG_VARIANT_AY_3_8910> = setup_psg();
        let mut model = SteppedChip {
            noise: 1,
            ..SteppedChip::default()
        };
        for _ in 0..300 {
            let register = random(14) as u8;
            let value = match register {
                0 | 2 | 4 | 11 => random(20),
                1 | 3 | 5 | 12 => random(20) / 19,
                6 => random(6),
                _ => random(256),
            } as u8;
            write_reg_psg(&mut chip, register, value);
            model.write(register, value);
            for sample in generate_3_psg(&mut chip, random(200) as usize) {
                assert_eq!(sample, model.clock());
                highest = highest.max(sample[0]);
            }
        }
    }
    assert_eq!(highest, AMPLITUDE_LEVELS[15]);
}
