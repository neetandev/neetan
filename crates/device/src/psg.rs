//! AY-3-8910 and YM2149 programmable sound generators.
//!
//! Three square-wave tone channels, one noise generator, one envelope
//! generator and two 8-bit parallel I/O ports. The amplitude table uses the
//! AY-3-8910 logarithmic volume law (16 levels) or the YM2149 law (32 envelope
//! levels).
//!
//! Port and register reads see a write at once. The sound follows at the cycle of the write.

use step_synthesis::{Clock, StereoMixer};
use ymfm_oxide::{
    PSG_TICK_CLOCKS, SSG_CHANNEL_PEAK, SSG_CHANNELS, SSG_REGISTERS, SSG_VARIANT_AY_3_8910,
    SSG_VARIANT_YM2149, SsgRegisters,
};

pub use crate::ssg_sound::FULL_VOLUME;
use crate::ssg_sound::{InputClock, Routing, SsgSound, SsgSoundState};

/// Sum of the three channel peaks, used to normalize the mixed output.
const MIX_PEAK: f32 = (SSG_CHANNELS as i32 * SSG_CHANNEL_PEAK) as f32;

/// Mask of the register address. The chip decodes four bits.
const ADDRESS_MASK: u8 = SSG_REGISTERS as u8 - 1;

/// Number of parallel port A.
const PORT_A: u8 = 0;
/// Number of parallel port B.
const PORT_B: u8 = 1;
/// Level of a port input without a connected device. The chip has pull-up resistors.
const OPEN_PORT: u8 = 0xFF;

save_state::runtime_state! {
/// Authoritative PSG device state.
#[derive(Debug, Clone, PartialEq)]
pub struct PsgState<const VARIANT: u8> {
    registers: SsgRegisters,
    address: u8,
    volume: u8,
    sound: SsgSoundState<VARIANT>,
}}

/// Authoritative state of an AY-3-8910.
pub type Ay38910State = PsgState<SSG_VARIANT_AY_3_8910>;

/// Authoritative state of a YM2149.
pub type Ym2149State = PsgState<SSG_VARIANT_YM2149>;

/// Programmable sound generator specialized for one chip variant.
#[derive(Debug, Clone)]
pub struct Psg<const VARIANT: u8> {
    registers: SsgRegisters,
    address: u8,
    volume: u8,
    sound: SsgSound<VARIANT>,
}

/// General Instrument AY-3-8910 programmable sound generator.
pub type Ay38910 = Psg<SSG_VARIANT_AY_3_8910>;

/// Yamaha YM2149 programmable sound generator.
pub type Ym2149 = Psg<SSG_VARIANT_YM2149>;

impl<const VARIANT: u8> Psg<VARIANT> {
    /// Creates a PSG in the power-on state.
    ///
    /// The input clock is `clock_hz / clock_divisor`. `cycle_clock` is the clock
    /// of all cycle parameters.
    pub fn new(clock_hz: u32, clock_divisor: u32, cycle_clock: Clock) -> Self {
        let input_clock = InputClock {
            hertz: clock_hz,
            divisor: clock_divisor,
        };
        let mut registers = SsgRegisters::new();
        for port in [PORT_A, PORT_B] {
            registers.set_port_input(port, OPEN_PORT);
        }
        Self {
            registers,
            address: 0,
            volume: FULL_VOLUME,
            sound: SsgSound::new(
                input_clock,
                PSG_TICK_CLOCKS,
                cycle_clock,
                cycle_clock.time(0),
            ),
        }
    }

    /// Captures registers, generators and waiting changes.
    pub fn capture_state(&self) -> PsgState<VARIANT> {
        PsgState {
            registers: self.registers.clone(),
            address: self.address,
            volume: self.volume,
            sound: self.sound.capture_state(),
        }
    }

    /// Restores complete PSG state.
    pub fn restore_state(
        &mut self,
        state: PsgState<VARIANT>,
    ) -> Result<(), save_state::StateValidationError> {
        if state.address > ADDRESS_MASK {
            return Err(save_state::StateValidationError::new(
                "PSG address is invalid",
            ));
        }
        self.sound.validate_state(&state.sound)?;
        self.sound.replace_state(state.sound);
        self.registers = state.registers;
        self.address = state.address;
        self.volume = state.volume;
        Ok(())
    }

    /// Latches the register address (port 0xA0).
    pub fn address_w(&mut self, value: u8) {
        self.address = value & ADDRESS_MASK;
    }

    /// Writes the latched register at `cycle` (port 0xA1).
    pub fn data_w(&mut self, value: u8, cycle: u64) {
        if self.registers.write(self.address, value) {
            self.sound.write_register(self.address, value, cycle);
        }
    }

    /// Changes the linear volume of the chip output at `cycle`. [`FULL_VOLUME`]
    /// is the volume at power-on.
    pub fn set_volume(&mut self, volume: u8, cycle: u64) {
        if volume != self.volume {
            self.volume = volume;
            self.sound.set_volume(volume, cycle);
        }
    }

    /// Reads the latched register (port 0xA2). The two parallel I/O ports
    /// return their external input when configured as inputs.
    pub fn data_r(&self) -> u8 {
        self.registers.read(self.address)
    }

    /// Returns the currently selected register.
    pub const fn selected_register(&self) -> u8 {
        self.address
    }

    /// Drives the external input of parallel port A (joystick state plus the
    /// sync flags on the PC-6001).
    pub fn set_port_a_input(&mut self, value: u8) {
        self.registers.set_port_input(PORT_A, value);
    }

    /// Drives the external input of parallel port B.
    pub fn set_port_b_input(&mut self, value: u8) {
        self.registers.set_port_input(PORT_B, value);
    }

    /// Whether parallel port A is configured as an output.
    pub fn port_a_is_output(&self) -> bool {
        self.registers.port_is_output(PORT_A)
    }

    /// Whether parallel port B is configured as an output.
    pub fn port_b_is_output(&self) -> bool {
        self.registers.port_is_output(PORT_B)
    }

    /// Returns the parallel port A output latch.
    pub fn port_a_output(&self) -> u8 {
        self.registers.port_output(PORT_A)
    }

    /// Returns the parallel port B output latch (the joystick multiplexer
    /// control on the PC-6001).
    pub fn port_b_output(&self) -> u8 {
        self.registers.port_output(PORT_B)
    }

    /// Writes the sound of the open block of `mixer` with all channels on both
    /// sides. Three channels at their peak have the level 1.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        let routing = Routing::Mono {
            full_scale: MIX_PEAK,
            gain: 1.0,
        };
        self.sound.write(mixer, routing);
    }

    /// Writes the sound of the open block of `mixer`. `gains` holds the levels of
    /// each channel on the left and the right side at its peak.
    pub fn write_stereo(&mut self, mixer: &mut StereoMixer, gains: [[f32; 2]; SSG_CHANNELS]) {
        self.sound.write(mixer, Routing::Stereo(gains));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        array,
        f64::consts::{PI, TAU},
        ops::Range,
    };

    use allocation_counter::count_allocations;
    use step_synthesis::{LevelSource, Rate};
    use ymfm_oxide::Ssg;

    use super::*;
    use crate::{
        measurement::{MIXER_DELAY, SETTLED_FRAMES, assert_close, highest_foreign_component, sine},
        ssg_sound::RESERVED_EVENTS,
    };

    const INPUT_CLOCK_HZ: u32 = 2_000_000;
    const CYCLES_PER_TICK: u64 = 16;
    const CYCLE_HERTZ: u32 = 4_000_000;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    /// Level of one channel at its peak in the mono output.
    const CHANNEL_LEVEL: f64 = 1.0 / 3.0;

    /// Pseudo register for the volume behind the chip.
    const VOLUME: u8 = 0x10;

    /// Cycle, register and value of a write.
    type Write = (u64, u8, u8);

    fn psg<const VARIANT: u8>() -> Psg<VARIANT> {
        Psg::new(INPUT_CLOCK_HZ, 1, CYCLE_CLOCK)
    }

    /// Levels of the 32 envelope steps of a chip.
    fn chip_levels<const VARIANT: u8>() -> [i16; 32] {
        let mut generators = Ssg::<VARIANT>::new();
        for (register, value) in [(7, 0x3F), (8, 0x10), (0x0B, 1), (0x0D, 0x0D)] {
            generators.write(register, value);
        }
        array::from_fn(|step| {
            while generators.advance_to_event(step as u64).is_some() {}
            generators.channel_levels()[0] as i16
        })
    }

    fn write_register<const VARIANT: u8>(psg: &mut Psg<VARIANT>, (cycle, register, value): Write) {
        if register == VOLUME {
            psg.set_volume(value, cycle);
        } else {
            psg.address_w(register);
            psg.data_w(value, cycle);
        }
    }

    /// Plays `writes` in blocks that end at multiples of `block_cycles` and at the end of `cycles`.
    fn play<const VARIANT: u8>(
        psg: &mut Psg<VARIANT>,
        mixer: &mut StereoMixer,
        writes: &[Write],
        block_cycles: u64,
        cycles: Range<u64>,
    ) -> Vec<f32> {
        let mut frames = Vec::new();
        let mut output = vec![0.0; 100_000];
        let mut start = cycles.start;
        let mut writes = writes.iter().copied().peekable();
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            while let Some(write) = writes.next_if(|(cycle, ..)| *cycle < end) {
                write_register(psg, write);
            }
            mixer.open_block(CYCLE_CLOCK.time(end));
            psg.write(mixer);
            let count = mixer.read(1.0, &mut output);
            frames.extend(output[..count].iter().step_by(2));
            start = end;
        }
        frames
    }

    /// Plays registers that are written at cycle 0.
    fn play_registers(registers: &[(u8, u8)], end: u64) -> Vec<f32> {
        let writes: Vec<Write> = registers
            .iter()
            .map(|(register, value)| (0, *register, *value))
            .collect();
        let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
        play(
            &mut psg,
            &mut StereoMixer::default(),
            &writes,
            20_000,
            0..end,
        )
    }

    /// Steps a chip tick by tick and writes its level at every cycle of a change.
    fn play_reference(writes: &[Write], table: &[i16; 32], end: u64) -> Vec<f32> {
        let mut registers = [0u8; 17];
        registers[usize::from(VOLUME)] = 255;
        let mut tone_counts = [0u32; 3];
        let mut tones = [false; 3];
        let (mut noise_count, mut noise) = (0, 1u32);
        let (mut envelope_count, mut envelope_step, mut envelope_ramp) = (0, 0usize, 0);
        let mut changes = Vec::new();
        let mut writes = writes.iter().copied().peekable();
        for cycle in 0..end {
            while let Some((_, register, value)) = writes.next_if(|(at, ..)| *at == cycle) {
                registers[usize::from(register)] = value;
                if register == 13 {
                    (envelope_step, envelope_ramp) = (0, 0);
                }
            }
            if cycle % CYCLES_PER_TICK == 0 {
                for channel in 0..3 {
                    let period = u32::from(registers[2 * channel])
                        + 256 * u32::from(registers[2 * channel + 1] % 16);
                    tone_counts[channel] += 1;
                    if tone_counts[channel] >= period {
                        tone_counts[channel] = 0;
                        tones[channel] = !tones[channel];
                    }
                }
                noise_count += 1;
                if noise_count >= 2 && noise_count >= 2 * u32::from(registers[6] % 32) {
                    noise_count = 0;
                    noise = noise >> 1 | ((noise ^ noise >> 3) & 1) << 16;
                }
                envelope_count += 1;
                if envelope_count >= u32::from(registers[11]) + 256 * u32::from(registers[12]) {
                    envelope_count = 0;
                    envelope_step += 1;
                    if envelope_step == 32 {
                        envelope_step = 0;
                        envelope_ramp += 1;
                    }
                }
            }
            let envelope = match (registers[13] % 16, envelope_ramp) {
                (0..=3 | 8..=11, 0) => 31 - envelope_step,
                (4..=7 | 12..=15, 0) => envelope_step,
                (0..=7 | 9 | 15, _) => 0,
                (11 | 13, _) => 31,
                (8, _) => 31 - envelope_step,
                (12, _) => envelope_step,
                (10, ramp) if ramp % 2 == 0 => 31 - envelope_step,
                (10, _) => envelope_step,
                (_, ramp) if ramp % 2 == 0 => envelope_step,
                _ => 31 - envelope_step,
            };
            let mut sum = 0.0;
            for channel in 0..3 {
                let tone = tones[channel] || registers[7] >> channel & 1 != 0;
                let noise = noise & 1 != 0 || registers[7] >> (channel + 3) & 1 != 0;
                let step = match registers[8 + channel] {
                    value if value & 16 != 0 => envelope,
                    value if value % 16 == 0 => 0,
                    value => 2 * usize::from(value % 16) + 1,
                };
                if tone && noise {
                    sum += f32::from(table[step]);
                }
            }
            let level = sum / 49_146.0 * f32::from(registers[usize::from(VOLUME)]) / 255.0;
            if changes.last().is_none_or(|(_, last)| *last != level) {
                changes.push((cycle, level));
            }
        }
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(end));
        LevelSource::new(CYCLE_CLOCK).write_mono(&mut mixer, [1.0; 2], changes);
        let mut output = vec![0.0; 100_000];
        let count = mixer.read(1.0, &mut output);
        output[..count].iter().copied().step_by(2).collect()
    }

    /// Reproducible writes to all generator registers and to the volume at uneven cycles.
    fn random_writes(seed: u32, cycles: Range<u64>) -> Vec<Write> {
        let mut state = seed;
        let mut random = |limit: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) % limit
        };
        let mut writes = Vec::new();
        let mut cycle = cycles.start;
        while cycle < cycles.end {
            let register = random(17) as u8;
            let value = match register {
                // Short tones, one tone register in four has a random value.
                0 | 2 | 4 => {
                    let limit = if random(4) == 0 { 256 } else { 6 };
                    random(limit)
                }
                1 | 3 | 5 => random(6) / 5,
                6 => random(5),
                11 => random(40),
                12 => random(20) / 19,
                14 | 15 => 0,
                _ => random(256),
            };
            writes.push((cycle, register, value as u8));
            let longest_pause = if random(3) == 0 { 6_000 } else { 60 };
            cycle += u64::from(random(longest_pause));
        }
        writes
    }

    #[test]
    fn every_level_matches_a_stepped_chip_for_every_block_split() {
        const END: u64 = 400_000;
        fn check<const VARIANT: u8>(seed: u32, table: &[i16; 32]) {
            let writes = random_writes(seed, 0..END);
            let expected = play_reference(&writes, table, END);
            assert!(expected.iter().any(|sample| *sample > 0.3));
            for block_cycles in [END, 20_000, 1_237, 16, 7] {
                let mut mixer = StereoMixer::default();
                let output = play(
                    &mut psg::<VARIANT>(),
                    &mut mixer,
                    &writes,
                    block_cycles,
                    0..END,
                );
                assert_close(&output, &expected);
            }
        }
        for seed in 0..8 {
            check::<SSG_VARIANT_AY_3_8910>(seed, &chip_levels::<SSG_VARIANT_AY_3_8910>());
            check::<SSG_VARIANT_YM2149>(seed, &chip_levels::<SSG_VARIANT_YM2149>());
        }
    }

    /// Highest component in dB of a full scale sine that belongs to neither the mean level nor the
    /// odd harmonics of `frequency`.
    fn aliasing(output: &[f32], frequency: f64) -> f64 {
        highest_foreign_component(output, |hertz| {
            let harmonic = 2.0 * ((hertz / frequency - 1.0) / 2.0).round().max(0.0) + 1.0;
            harmonic * frequency
        })
    }

    #[test]
    fn tones_have_the_frequency_level_and_delay_of_a_square_wave() {
        for period in [7u16, 8, 13, 29, 125, 1_000, 4_095] {
            let [fine, coarse] = period.to_le_bytes();
            let output = play_registers(&[(0, fine), (1, coarse), (7, 0x3E), (8, 15)], 4_000_000);
            let frequency = f64::from(INPUT_CLOCK_HZ) / 16.0 / f64::from(period);
            // The first tick is at time 0. The first edge is one tick before the end of the period.
            let first_edge = f64::from(period - 1) * 48_000.0 / 250_000.0;
            let start = SETTLED_FRAMES as f64 - MIXER_DELAY - first_edge;
            let (amplitude, phase) = sine(&output[SETTLED_FRAMES..], frequency, start);
            let expected = CHANNEL_LEVEL * 2.0 / PI;
            let error = 20.0 * (amplitude / expected).log10();
            assert!(error.abs() < 0.02, "period {period}: {error} dB");
            let frames = phase / TAU * 48_000.0 / frequency;
            assert!(frames.abs() < 0.01, "period {period}: {frames} frames");
        }
    }

    #[test]
    fn high_tones_have_no_aliasing() {
        for period in 1..=31 {
            let output = play_registers(&[(0, period), (7, 0x3E), (8, 15)], 1_000_000);
            let frequency = f64::from(INPUT_CLOCK_HZ) / 16.0 / f64::from(period);
            let highest = aliasing(&output[SETTLED_FRAMES..][..8_192], frequency);
            assert!(highest < -96.0, "period {period}: {highest} dB");
        }
    }

    #[test]
    fn ultrasonic_tones_have_half_of_the_amplitude() {
        for period in [0, 1, 2, 3, 4] {
            let output = play_registers(&[(0, period), (7, 0x3E), (8, 15)], 1_000_000);
            for sample in &output[SETTLED_FRAMES..] {
                let error = f64::from(*sample) - CHANNEL_LEVEL / 2.0;
                assert!(error.abs() < 1e-5, "period {period}: {error}");
            }
        }
    }

    /// Writes of a sine wave with `frequency` to the amplitude register of channel A at 16 kHz.
    fn sample_writes(frequency: f64, end: u64) -> Vec<Write> {
        const SAMPLE_CYCLES: u64 = 251;
        let levels = chip_levels::<SSG_VARIANT_AY_3_8910>();
        (0..end / SAMPLE_CYCLES)
            .map(|sample| {
                let cycle = sample * SAMPLE_CYCLES;
                let phase = TAU * frequency * cycle as f64 / f64::from(CYCLE_HERTZ);
                let level = 0.5 + 0.45 * phase.sin();
                let nearest = (0..16u8)
                    .min_by_key(|amplitude| {
                        let level_of = f64::from(levels[2 * usize::from(*amplitude)]);
                        ((level_of / f64::from(SSG_CHANNEL_PEAK) - level).abs() * 1e6) as u64
                    })
                    .unwrap();
                (cycle, 8, nearest)
            })
            .collect()
    }

    #[test]
    fn samples_through_an_ultrasonic_tone_have_half_of_their_level() {
        const END: u64 = 2_000_000;
        const FREQUENCY: f64 = 440.0;
        let samples = sample_writes(FREQUENCY, END);
        let play_with = |mixer_value| {
            let mut writes = vec![(0, 7, mixer_value)];
            writes.extend_from_slice(&samples);
            let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
            play(
                &mut psg,
                &mut StereoMixer::default(),
                &writes,
                20_000,
                0..END,
            )
        };
        let direct = play_with(0x3F);
        let through_tone = play_with(0x3E);
        let [direct, through_tone] =
            [&direct, &through_tone].map(|output| sine(&output[SETTLED_FRAMES..], FREQUENCY, 0.0));
        let ratio = 20.0 * (through_tone.0 / direct.0).log10();
        assert!((ratio + 6.02).abs() < 0.05, "{ratio} dB");
        assert!((through_tone.1 - direct.1).abs() < 0.01);
    }

    #[test]
    fn noise_through_an_ultrasonic_tone_has_half_of_its_level() {
        let play_with = |mixer_value| {
            let registers = [(6, 31), (7, mixer_value), (8, 15)];
            play_registers(&registers, 4_000_000)[SETTLED_FRAMES..].to_vec()
        };
        let noise = play_with(0x37);
        let through_tone = play_with(0x36);
        let mean = |output: &[f32]| output.iter().sum::<f32>() / output.len() as f32;
        assert!((mean(&noise) - 1.0 / 6.0).abs() < 0.01);
        assert!((mean(&through_tone) - 0.5 * mean(&noise)).abs() < 1e-4);
        let deviation = |output: &[f32]| {
            let center = mean(output);
            let squares: Vec<f32> = output
                .iter()
                .map(|sample| (sample - center).powi(2))
                .collect();
            mean(&squares).sqrt()
        };
        let ratio = deviation(&through_tone) / deviation(&noise);
        assert!((ratio - 0.5).abs() < 1e-3, "{ratio}");
    }

    /// Writes the peak amplitude at `write_cycle` and returns the time of the edge in frames.
    fn edge_frame<const VARIANT: u8>(clock: (u32, u32), cycle_hertz: u32, write_cycle: u64) -> f64 {
        const END_FRAME: u64 = 400;
        let cycle_clock = Clock::new(Rate::from_hertz(cycle_hertz));
        let mut psg = Psg::<VARIANT>::new(clock.0, clock.1, cycle_clock);
        write_register(&mut psg, (0, 7, 0x3F));
        write_register(&mut psg, (write_cycle, 8, 15));
        let end = cycle_clock.ticks_before(Clock::new(Rate::from_hertz(48_000)).time(END_FRAME));
        let mut mixer = StereoMixer::default();
        mixer.open_block(cycle_clock.time(end));
        psg.write(&mut mixer);
        let mut output = [0.0; 2 * END_FRAME as usize];
        let count = mixer.read(1.0, &mut output);
        let missing: f64 = output[..count]
            .iter()
            .step_by(2)
            .map(|sample| 1.0 - f64::from(*sample) / CHANNEL_LEVEL)
            .sum();
        missing - 0.5 - MIXER_DELAY
    }

    #[test]
    fn register_writes_have_the_exact_time_of_their_cycle() {
        for (clock, cycle_hertz) in [
            ((2_000_000, 1), 4_000_000),
            ((1_228_800, 1), 1_798_000),
            ((21_477_270, 12), 3_579_545),
        ] {
            for write_cycle in [377, 1_001, 5_003] {
                let expected = write_cycle as f64 * 48_000.0 / f64::from(cycle_hertz);
                for edge in [
                    edge_frame::<SSG_VARIANT_AY_3_8910>(clock, cycle_hertz, write_cycle),
                    edge_frame::<SSG_VARIANT_YM2149>(clock, cycle_hertz, write_cycle),
                ] {
                    let error = edge - expected;
                    assert!(error.abs() < 1e-3, "{cycle_hertz} Hz: {error} frames");
                }
            }
        }
    }

    #[test]
    fn channels_have_their_gains_on_both_sides() {
        const GAINS: [[f32; 2]; 3] = [[0.5, 0.0], [0.25, 0.125], [0.0, 1.0]];
        for (channel, gains) in GAINS.into_iter().enumerate() {
            let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
            write_register(&mut psg, (0, 7, 0x3F));
            write_register(&mut psg, (0, 8 + channel as u8, 15));
            write_register(&mut psg, (0, VOLUME, 51));
            let mut mixer = StereoMixer::default();
            mixer.open_block(CYCLE_CLOCK.time(50_000));
            psg.write_stereo(&mut mixer, GAINS);
            let mut output = [0.0; 1_200];
            let count = mixer.read(1.0, &mut output);
            let last = [output[count - 2], output[count - 1]];
            for (sample, gain) in last.into_iter().zip(gains) {
                assert!((sample - 0.2 * gain).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn register_write_and_read_round_trips() {
        let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
        write_register(&mut psg, (0, 0x08, 0x0F));
        assert_eq!(psg.selected_register(), 0x08);
        assert_eq!(psg.data_r(), 0x0F);
    }

    #[test]
    fn ports_read_the_external_state_as_inputs_and_the_latch_as_outputs() {
        let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
        psg.set_port_a_input(0xA5);
        psg.set_port_b_input(0x5A);
        for (register, input) in [(0x0E, 0xA5), (0x0F, 0x5A)] {
            write_register(&mut psg, (0, 7, 0x00));
            write_register(&mut psg, (0, register, 0x33));
            assert_eq!(psg.data_r(), input);
            write_register(&mut psg, (0, 7, 0xC0));
            psg.address_w(register);
            assert_eq!(psg.data_r(), 0x33);
        }
        assert!(psg.port_a_is_output() && psg.port_b_is_output());
        assert_eq!([psg.port_a_output(), psg.port_b_output()], [0x33; 2]);
    }

    #[test]
    fn restored_psg_continues_bit_identically() {
        const SPLIT: u64 = 100_003;
        const WAITING: u64 = SPLIT + 700;
        const END: u64 = 400_000;
        for seed in 0..4 {
            let mut mixer = StereoMixer::default();
            let mut original = psg::<SSG_VARIANT_YM2149>();
            let start = random_writes(seed, 0..SPLIT);
            play(&mut original, &mut mixer, &start, 20_000, 0..SPLIT);
            for write in random_writes(seed + 100, SPLIT..WAITING) {
                write_register(&mut original, write);
            }

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
            let mut restored = psg::<SSG_VARIANT_YM2149>();
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored.capture_state(), original.capture_state());
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();

            let rest = random_writes(seed + 200, WAITING..END);
            let expected = play(&mut original, &mut mixer, &rest, 20_000, SPLIT..END);
            let output = play(
                &mut restored,
                &mut restored_mixer,
                &rest,
                20_000,
                SPLIT..END,
            );
            assert!(output.iter().any(|sample| *sample > 0.1));
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = psg::<SSG_VARIANT_AY_3_8910>();
        let mut disordered = psg::<SSG_VARIANT_AY_3_8910>();
        write_register(&mut disordered, (20, 8, 1));
        write_register(&mut disordered, (10, 8, 2));
        assert!(target.restore_state(disordered.capture_state()).is_err());
        let other_clock = Ay38910::new(INPUT_CLOCK_HZ, 1, Clock::new(Rate::from_hertz(5_000_000)));
        assert!(target.restore_state(other_clock.capture_state()).is_err());
        let mut state = target.capture_state();
        state.address = 16;
        assert!(target.restore_state(state).is_err());
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 20_000;
        let mut mixer = StereoMixer::default();
        let mut psg = psg::<SSG_VARIANT_AY_3_8910>();
        let mut output = [0.0; 480];
        let mut play_blocks = |psg: &mut Ay38910, blocks: Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * BLOCK_CYCLES;
                    for write in 0..RESERVED_EVENTS as u64 {
                        psg.address_w(write as u8 % 14);
                        psg.data_w((write * 7 + block) as u8, start + write * 9);
                    }
                    mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                    psg.write(&mut mixer);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut psg, 0..20), 0);
        let state = psg.capture_state();
        psg.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut psg, 20..40), 0);
    }
}
