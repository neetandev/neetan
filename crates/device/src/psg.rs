//! AY-3-8910 and YM2149 programmable sound generators.
//!
//! Three square-wave tone channels, one noise generator, one envelope
//! generator and two 8-bit parallel I/O ports. The amplitude table uses the
//! AY-3-8910 logarithmic volume law (16 levels) or the YM2149 law (32 envelope
//! levels).
//!
//! # Time
//!
//! Tones, noise and the envelope change the level at ticks of the input clock
//! divided by 8. A register write changes the level at its CPU cycle. Port and
//! register reads see a write at once. The generators get the writes from a log
//! when the sound of a block is written.
//!
//! # Ultrasonic tones
//!
//! Every edge of a tone is written, also far above the output band. The mixer
//! removes the edges and keeps the mean level, half of the amplitude. Software
//! plays samples with such a tone and a changing amplitude. A tone period of 0
//! equals a period of 1.

mod generators;

use std::{iter, mem};

use generators::{
    AY_3_8910_LEVELS, CHANNEL_PEAK, CHANNELS, GENERATOR_REGISTERS, Generators,
    REGISTER_ENVELOPE_SHAPE, YM2149_LEVELS,
};
use step_synthesis::{Clock, LevelSource, Rate, StereoMixer};

/// Internal divider between the input clock and the generator tick rate.
const CLOCK_DIVIDER: u32 = 8;

/// Sum of the three channel peaks, used to normalize the mixed output.
const MIX_PEAK: f32 = (CHANNELS as i32 * CHANNEL_PEAK) as f32;

/// Volume without an attenuation.
pub const FULL_VOLUME: u8 = u8::MAX;

/// Changes that fit into the log without an allocation.
const RESERVED_EVENTS: usize = 2_048;

/// Number of registers.
const REGISTERS: usize = 0x10;
/// Register of the tone and noise enables and of the port directions.
const REGISTER_MIXER: usize = 0x07;
/// Register of parallel port A.
const REGISTER_PORT_A: u8 = 0x0E;
/// Register of parallel port B.
const REGISTER_PORT_B: u8 = 0x0F;
/// Direction bit of parallel port A. A set bit selects the output.
const MIXER_PORT_A_OUTPUT: u8 = 0x40;
/// Direction bit of parallel port B. A set bit selects the output.
const MIXER_PORT_B_OUTPUT: u8 = 0x80;

/// AY-3-8910 specialization selector for [`Psg`].
pub const PSG_VARIANT_AY_3_8910: u8 = 0;
/// YM2149 specialization selector for [`Psg`].
pub const PSG_VARIANT_YM2149: u8 = 1;

save_state::runtime_state_enum! {
/// Target of a [`PsgEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PsgEventKind {
    Register = 0,
    Volume = 1,
}}

save_state::runtime_state! {
/// Write of a register or of the volume at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PsgEvent {
    cycle: u64,
    kind: PsgEventKind,
    /// Number of the written register.
    register: u8,
    value: u8,
}}

save_state::runtime_state! {
/// Authoritative PSG device state.
#[derive(Debug, Clone, PartialEq)]
pub struct PsgState {
    registers: [u8; REGISTERS],
    address: u8,
    port_a_input: u8,
    port_b_input: u8,
    volume: u8,
    /// Changes after the last written block in time order.
    events: Vec<PsgEvent>,
    generators: Generators,
    /// Volume at the end of the written sound.
    written_volume: u8,
    source: LevelSource,
}}

/// Channel routing to the stereo output.
#[derive(Clone, Copy)]
enum Routing {
    /// The sum of all channels on both sides.
    Mono,
    /// Left and right gain of each channel.
    Stereo([[f32; 2]; CHANNELS]),
}

impl Routing {
    /// Adds changes of the channel levels to the open block of `mixer`.
    fn write(
        self,
        mixer: &mut StereoMixer,
        source: &mut LevelSource,
        volume: u8,
        changes: impl Iterator<Item = (u64, [i32; CHANNELS])>,
    ) {
        let volume = f32::from(volume) / f32::from(FULL_VOLUME);
        match self {
            Self::Mono => {
                let sums = changes.map(|(tick, levels)| (tick, levels.iter().sum::<i32>() as f32));
                source.write_mono(mixer, [volume / MIX_PEAK; 2], sums);
            }
            Self::Stereo(gains) => {
                let sides = changes.map(|(tick, levels)| {
                    let mut sides = [0.0; 2];
                    for (level, gains) in levels.into_iter().zip(gains) {
                        sides[0] += level as f32 * gains[0];
                        sides[1] += level as f32 * gains[1];
                    }
                    (tick, sides)
                });
                source.write_stereo(mixer, [volume / CHANNEL_PEAK as f32; 2], sides);
            }
        }
    }
}

/// Programmable sound generator specialized for one chip variant.
#[derive(Debug, Clone)]
pub struct Psg<const VARIANT: u8> {
    state: PsgState,
    cycle_clock: Clock,
    tick_clock: Clock,
}

/// General Instrument AY-3-8910 programmable sound generator.
pub type Ay38910 = Psg<PSG_VARIANT_AY_3_8910>;

/// Yamaha YM2149 programmable sound generator.
pub type Ym2149 = Psg<PSG_VARIANT_YM2149>;

impl<const VARIANT: u8> Psg<VARIANT> {
    /// Levels of the envelope steps.
    const LEVELS: &'static [i16; 32] = if VARIANT == PSG_VARIANT_YM2149 {
        &YM2149_LEVELS
    } else {
        &AY_3_8910_LEVELS
    };

    /// Creates a PSG in the power-on state.
    ///
    /// The input clock is `clock_hz / clock_divisor`. `cycle_clock` is the clock
    /// of all cycle parameters.
    pub fn new(clock_hz: u32, clock_divisor: u32, cycle_clock: Clock) -> Self {
        let tick_rate = Rate::new(clock_hz, clock_divisor * CLOCK_DIVIDER);
        Self {
            state: PsgState {
                registers: [0; REGISTERS],
                address: 0,
                port_a_input: 0xFF,
                port_b_input: 0xFF,
                volume: FULL_VOLUME,
                events: Vec::with_capacity(RESERVED_EVENTS),
                generators: Generators::new(),
                written_volume: FULL_VOLUME,
                source: LevelSource::new(cycle_clock),
            },
            cycle_clock,
            tick_clock: Clock::new(tick_rate),
        }
    }

    /// Captures registers, generators and waiting changes.
    pub fn capture_state(&self) -> PsgState {
        self.state.clone()
    }

    /// Restores complete PSG state.
    pub fn restore_state(
        &mut self,
        state: PsgState,
    ) -> Result<(), save_state::StateValidationError> {
        let source_clock = state.source.clock();
        if usize::from(state.address) >= REGISTERS
            || (*source_clock != self.cycle_clock && *source_clock != self.tick_clock)
        {
            return Err(save_state::StateValidationError::new(
                "PSG address or clock is invalid",
            ));
        }
        if !state.events.is_sorted_by_key(|event| event.cycle)
            || state
                .events
                .iter()
                .any(|event| usize::from(event.register) >= GENERATOR_REGISTERS)
        {
            return Err(save_state::StateValidationError::new(
                "PSG events are invalid",
            ));
        }
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
        Ok(())
    }

    /// Latches the register address (port 0xA0).
    pub fn address_w(&mut self, value: u8) {
        self.state.address = value & 0x0F;
    }

    /// Writes the latched register at `cycle` (port 0xA1).
    pub fn data_w(&mut self, value: u8, cycle: u64) {
        let register = self.state.address;
        let previous = mem::replace(&mut self.state.registers[usize::from(register)], value);
        let has_effect = value != previous || register == REGISTER_ENVELOPE_SHAPE;
        if usize::from(register) < GENERATOR_REGISTERS && has_effect {
            self.state.events.push(PsgEvent {
                cycle,
                kind: PsgEventKind::Register,
                register,
                value,
            });
        }
    }

    /// Changes the linear volume of the chip output at `cycle`. [`FULL_VOLUME`]
    /// is the volume at power-on.
    pub fn set_volume(&mut self, volume: u8, cycle: u64) {
        if volume != self.state.volume {
            self.state.volume = volume;
            self.state.events.push(PsgEvent {
                cycle,
                kind: PsgEventKind::Volume,
                register: 0,
                value: volume,
            });
        }
    }

    /// Reads the latched register (port 0xA2). The two parallel I/O ports
    /// return their external input when configured as inputs.
    pub fn data_r(&self) -> u8 {
        match self.state.address {
            REGISTER_PORT_A if !self.port_a_is_output() => self.state.port_a_input,
            REGISTER_PORT_B if !self.port_b_is_output() => self.state.port_b_input,
            address => self.state.registers[usize::from(address)],
        }
    }

    /// Returns the currently selected register.
    pub const fn selected_register(&self) -> u8 {
        self.state.address
    }

    /// Drives the external input of parallel port A (joystick state plus the
    /// sync flags on the PC-6001).
    pub fn set_port_a_input(&mut self, value: u8) {
        self.state.port_a_input = value;
    }

    /// Drives the external input of parallel port B.
    pub fn set_port_b_input(&mut self, value: u8) {
        self.state.port_b_input = value;
    }

    /// Whether parallel port A is configured as an output.
    pub fn port_a_is_output(&self) -> bool {
        self.state.registers[REGISTER_MIXER] & MIXER_PORT_A_OUTPUT != 0
    }

    /// Whether parallel port B is configured as an output.
    pub fn port_b_is_output(&self) -> bool {
        self.state.registers[REGISTER_MIXER] & MIXER_PORT_B_OUTPUT != 0
    }

    /// Returns the parallel port A output latch.
    pub fn port_a_output(&self) -> u8 {
        self.state.registers[usize::from(REGISTER_PORT_A)]
    }

    /// Returns the parallel port B output latch (the joystick multiplexer
    /// control on the PC-6001).
    pub fn port_b_output(&self) -> u8 {
        self.state.registers[usize::from(REGISTER_PORT_B)]
    }

    /// Writes the sound of the open block of `mixer` with all channels on both
    /// sides. Three channels at their peak have the level 1.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        self.write_block(mixer, Routing::Mono);
    }

    /// Writes the sound of the open block of `mixer`. `gains` holds the levels of
    /// each channel on the left and the right side at its peak.
    pub fn write_stereo(&mut self, mixer: &mut StereoMixer, gains: [[f32; 2]; CHANNELS]) {
        self.write_block(mixer, Routing::Stereo(gains));
    }

    /// Replays the logged changes and writes the levels up to the end of the block.
    fn write_block(&mut self, mixer: &mut StereoMixer, routing: Routing) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let tick = self
                .tick_clock
                .ticks_before(self.cycle_clock.time(event.cycle));
            self.write_ticks(mixer, routing, tick);
            let changes_level = match event.kind {
                PsgEventKind::Register => self.state.generators.write(event.register, event.value),
                PsgEventKind::Volume => {
                    self.state.written_volume = event.value;
                    true
                }
            };
            if changes_level {
                let state = &mut self.state;
                let levels = state.generators.channel_levels(Self::LEVELS);
                state.source.set_clock(self.cycle_clock);
                routing.write(
                    mixer,
                    &mut state.source,
                    state.written_volume,
                    iter::once((event.cycle, levels)),
                );
            }
        }
        self.state.events = events;
        let end_tick = self.tick_clock.ticks_before(mixer.block_end());
        self.write_ticks(mixer, routing, end_tick);
    }

    /// Writes the level changes of the generators before `end_tick`.
    fn write_ticks(&mut self, mixer: &mut StereoMixer, routing: Routing, end_tick: u64) {
        let state = &mut self.state;
        let generators = &mut state.generators;
        let changes = iter::from_fn(|| {
            let tick = generators.advance_to_event(end_tick)?;
            Some((tick, generators.channel_levels(Self::LEVELS)))
        });
        state.source.set_clock(self.tick_clock);
        routing.write(mixer, &mut state.source, state.written_volume, changes);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        f64::consts::{PI, TAU},
        ops::Range,
    };

    use allocation_counter::count_allocations;

    use super::*;

    const INPUT_CLOCK_HZ: u32 = 2_000_000;
    const CYCLES_PER_TICK: u64 = 16;
    const CYCLE_HERTZ: u32 = 4_000_000;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    /// Delay of the mixer in frames.
    const MIXER_DELAY: f64 = 47.0;
    /// Frames after which the output of a start at cycle 0 is settled.
    const SETTLED_FRAMES: usize = 200;
    /// Level of one channel at its peak in the mono output.
    const CHANNEL_LEVEL: f64 = 1.0 / 3.0;

    /// Pseudo register for the volume behind the chip.
    const VOLUME: u8 = 0x10;

    /// Cycle, register and value of a write.
    type Write = (u64, u8, u8);

    fn psg<const VARIANT: u8>() -> Psg<VARIANT> {
        Psg::new(INPUT_CLOCK_HZ, 1, CYCLE_CLOCK)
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
        let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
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

    fn assert_close(output: &[f32], expected: &[f32]) {
        assert_eq!(output.len(), expected.len());
        for (frame, (output, expected)) in output.iter().zip(expected).enumerate() {
            let error = (output - expected).abs();
            assert!(error < 1e-5, "frame {frame}: {error}");
        }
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
            check::<PSG_VARIANT_AY_3_8910>(seed, &AY_3_8910_LEVELS);
            check::<PSG_VARIANT_YM2149>(seed, &YM2149_LEVELS);
        }
    }

    /// Amplitudes of the components up to 20 kHz with their distance in Hz. The window is a
    /// Blackman-Harris window with a main lobe of 4 components on each side.
    fn spectrum(output: &[f32]) -> (Vec<f64>, f64) {
        let length = output.len() as f64;
        let mut weight_sum = 0.0;
        let weighted: Vec<f64> = output
            .iter()
            .enumerate()
            .map(|(index, sample)| {
                let angle = TAU * index as f64 / length;
                let weight = 0.358_75 - 0.488_29 * angle.cos() + 0.141_28 * (2.0 * angle).cos()
                    - 0.011_68 * (3.0 * angle).cos();
                weight_sum += weight;
                f64::from(*sample) * weight
            })
            .collect();
        let distance = 48_000.0 / length;
        let components = (0..(20_000.0 / distance) as usize)
            .map(|component| {
                let (sine, cosine) = (TAU * component as f64 / length).sin_cos();
                let (mut real, mut imaginary) = (1.0, 0.0);
                let (mut real_sum, mut imaginary_sum) = (0.0, 0.0);
                for sample in &weighted {
                    real_sum += sample * real;
                    imaginary_sum += sample * imaginary;
                    (real, imaginary) = (
                        real * cosine - imaginary * sine,
                        real * sine + imaginary * cosine,
                    );
                }
                2.0 * f64::hypot(real_sum, imaginary_sum) / weight_sum
            })
            .collect();
        (components, distance)
    }

    /// Highest component in dB of a full scale sine that belongs to neither the mean level nor the
    /// odd harmonics of `frequency`.
    fn aliasing(output: &[f32], frequency: f64) -> f64 {
        let (components, distance) = spectrum(output);
        let highest = components
            .iter()
            .enumerate()
            .filter(|(component, _)| {
                let hertz = *component as f64 * distance;
                let harmonic = 2.0 * ((hertz / frequency - 1.0) / 2.0).round().max(0.0) + 1.0;
                hertz > 5.0 * distance && (hertz - harmonic * frequency).abs() > 5.0 * distance
            })
            .fold(0.0, |highest: f64, (_, component)| highest.max(*component));
        20.0 * highest.log10()
    }

    /// Amplitude and phase of a sine with `frequency` from the frame `start` on.
    fn sine(output: &[f32], frequency: f64, start: f64) -> (f64, f64) {
        let mean = output.iter().map(|sample| f64::from(*sample)).sum::<f64>();
        let mean = mean / output.len() as f64;
        let (mut in_phase, mut quadrature, mut weight_sum) = (0.0, 0.0, 0.0);
        for (index, sample) in output.iter().enumerate() {
            let weight = 1.0 - (TAU * index as f64 / output.len() as f64).cos();
            let angle = TAU * frequency / 48_000.0 * (start + index as f64);
            in_phase += weight * (f64::from(*sample) - mean) * angle.sin();
            quadrature += weight * (f64::from(*sample) - mean) * angle.cos();
            weight_sum += weight;
        }
        (
            2.0 * f64::hypot(in_phase, quadrature) / weight_sum,
            quadrature.atan2(in_phase),
        )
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
        (0..end / SAMPLE_CYCLES)
            .map(|sample| {
                let cycle = sample * SAMPLE_CYCLES;
                let phase = TAU * frequency * cycle as f64 / f64::from(CYCLE_HERTZ);
                let level = 0.5 + 0.45 * phase.sin();
                let nearest = (0..16u8)
                    .min_by_key(|amplitude| {
                        let level_of = f64::from(AY_3_8910_LEVELS[2 * usize::from(*amplitude)]);
                        ((level_of / f64::from(CHANNEL_PEAK) - level).abs() * 1e6) as u64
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
            let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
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
                    edge_frame::<PSG_VARIANT_AY_3_8910>(clock, cycle_hertz, write_cycle),
                    edge_frame::<PSG_VARIANT_YM2149>(clock, cycle_hertz, write_cycle),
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
            let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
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
        let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
        write_register(&mut psg, (0, 0x08, 0x0F));
        assert_eq!(psg.selected_register(), 0x08);
        assert_eq!(psg.data_r(), 0x0F);
    }

    #[test]
    fn ports_read_the_external_state_as_inputs_and_the_latch_as_outputs() {
        let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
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
            let mut original = psg::<PSG_VARIANT_YM2149>();
            let start = random_writes(seed, 0..SPLIT);
            play(&mut original, &mut mixer, &start, 20_000, 0..SPLIT);
            for write in random_writes(seed + 100, SPLIT..WAITING) {
                write_register(&mut original, write);
            }

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
            let mut restored = psg::<PSG_VARIANT_YM2149>();
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored.state, original.state);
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
        let mut target = psg::<PSG_VARIANT_AY_3_8910>();
        let mut disordered = psg::<PSG_VARIANT_AY_3_8910>();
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
        let mut psg = psg::<PSG_VARIANT_AY_3_8910>();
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
