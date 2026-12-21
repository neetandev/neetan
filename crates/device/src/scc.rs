//! Konami 051649 SCC and 052539 SCC+ sound generators.
//!
//! Five channels play a waveform of 32 signed samples. A channel latches its next sample after as
//! many CPU cycles as its frequency register plus 1. Channels with a frequency up to 8 are halted
//! and hold their level.
//!
//! # Time
//!
//! Every latch lies at an exact CPU cycle. A new frequency latches a sample in the cycle of the
//! write. A new waveform, volume or key takes effect with the next latch. Register reads see a write
//! at once. The channels get the writes from a log when the sound of a block is written.
//!
//! # High frequencies
//!
//! Every latch is written, also far above the output band. The mixer keeps the mean level of the
//! waveform.

mod generators;

use std::iter;

use generators::Generators;
use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, LevelSource, StereoMixer};

/// Sum of the channel levels that has the output level 1.
const FULL_LEVEL: f32 = 1024.0;
/// Changes that fit into the log without an allocation. The fastest store instructions of a Z80 make
/// about 3000 writes in 5 ms.
const RESERVED_EVENTS: usize = 4_096;

/// Standard SCC specialization selector for [`Scc`].
pub const SCC_VARIANT_STANDARD: u8 = 0;
/// SCC+ specialization selector for [`Scc`].
pub const SCC_VARIANT_PLUS: u8 = 1;

save_state::runtime_state_enum! {
/// Target of an [`SccEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SccEventKind {
    Register = 0,
    OutputConnection = 1,
}}

save_state::runtime_state! {
/// Write of a register or of the output connection at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SccEvent {
    cycle: u64,
    kind: SccEventKind,
    /// Address of the written register.
    address: u8,
    value: u8,
}}

impl SccEvent {
    /// Applies the change to `generators` at their cycle.
    fn apply<const VARIANT: u8>(self, generators: &mut Generators) {
        match self.kind {
            SccEventKind::Register => {
                generators.write::<VARIANT>(self.address, self.value);
            }
            SccEventKind::OutputConnection => generators.set_output_connected(self.value != 0),
        }
    }
}

save_state::runtime_state! {
/// Complete Konami SCC family sound state.
#[derive(Debug, Clone, PartialEq)]
pub struct SccState {
    /// Registers and channels at the last write.
    registers: Generators,
    /// Changes after the last written block in time order.
    events: Vec<SccEvent>,
    /// Registers and channels at the end of the written sound.
    sound: Generators,
    source: LevelSource,
}}

/// Konami SCC family sound generator specialized for one chip variant.
#[derive(Debug, Clone)]
pub struct Scc<const VARIANT: u8> {
    state: SccState,
}

/// Standard Konami 051649 SCC sound generator.
pub type StandardScc = Scc<SCC_VARIANT_STANDARD>;

/// Konami 052539 SCC+ sound generator.
pub type SccPlus = Scc<SCC_VARIANT_PLUS>;

impl<const VARIANT: u8> Scc<VARIANT> {
    /// Creates a chip in the power-on state.
    ///
    /// `cycle_clock` is the clock of the channels and of all cycle parameters.
    pub fn new(cycle_clock: Clock, is_output_connected: bool) -> Self {
        let generators = Generators::new(is_output_connected);
        Self {
            state: SccState {
                registers: generators.clone(),
                events: Vec::with_capacity(RESERVED_EVENTS),
                sound: generators,
                source: LevelSource::new(cycle_clock),
            },
        }
    }

    /// Captures registers, waveforms, channels and waiting changes.
    pub fn capture_state(&self) -> SccState {
        self.state.clone()
    }

    /// Restores a complete state. The chip keeps its own state on an error.
    pub fn restore_state(&mut self, state: SccState) -> Result<(), StateValidationError> {
        state.source.validate_state(&())?;
        if state.source.clock() != self.state.source.clock() {
            return Err(StateValidationError::new("SCC clock differs"));
        }
        state.registers.validate_state()?;
        state.sound.validate_state()?;
        if !state.events.is_sorted_by_key(|event| event.cycle) {
            return Err(StateValidationError::new(
                "SCC changes are not in time order",
            ));
        }
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
        Ok(())
    }

    /// Reads a register at `cycle`. Registers without a read function give `None`.
    pub fn read(&self, address: u8, cycle: u64) -> Option<u8> {
        self.state.registers.read::<VARIANT>(address, cycle)
    }

    /// Writes a register at `cycle` and returns whether the chip decodes its address.
    pub fn write(&mut self, address: u8, value: u8, cycle: u64) -> bool {
        self.state.registers.advance_to(cycle);
        let is_decoded = self.state.registers.write::<VARIANT>(address, value);
        if is_decoded {
            self.state.events.push(SccEvent {
                cycle,
                kind: SccEventKind::Register,
                address,
                value,
            });
        }
        is_decoded
    }

    /// Connects or disconnects the output at `cycle`. The channels continue without the output.
    pub fn set_output_connected(&mut self, is_connected: bool, cycle: u64) {
        if is_connected != self.state.registers.is_output_connected() {
            self.state.registers.set_output_connected(is_connected);
            self.state.events.push(SccEvent {
                cycle,
                kind: SccEventKind::OutputConnection,
                address: 0,
                value: u8::from(is_connected),
            });
        }
    }

    /// Writes the sound of the open block of `mixer` on both sides with `gain`.
    pub fn write_sound(&mut self, mixer: &mut StereoMixer, gain: f32) {
        let SccState {
            events,
            sound,
            source,
            ..
        } = &mut self.state;
        let end_cycle = source.clock().ticks_before(mixer.block_end());
        let mut waiting = events.iter().peekable();
        let changes = iter::from_fn(|| {
            loop {
                let next_event_cycle = waiting.peek().map_or(end_cycle, |event| event.cycle);
                if let Some(cycle) = sound.advance_to_change(next_event_cycle) {
                    return Some((cycle, sound.level() as f32));
                }
                let event = waiting.next()?;
                event.apply::<VARIANT>(sound);
                if event.kind == SccEventKind::OutputConnection {
                    return Some((event.cycle, sound.level() as f32));
                }
            }
        });
        source.write_mono(mixer, [gain / FULL_LEVEL; 2], changes);
        events.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::{f64::consts::TAU, iter::Peekable, ops::Range, slice::Iter};

    use step_synthesis::{Delay, Rate};
    use test_support::{
        allocation::count_allocations,
        sound::{SETTLED_FRAMES, assert_close, highest_foreign_component, rise_frame, sine},
    };

    use super::*;

    const CYCLE_HERTZ: u32 = 3_579_545;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CYCLE_HERTZ));
    /// Pseudo address for the connection of the output.
    const OUTPUT: u16 = 0x100;

    /// Cycle, address and value of a write.
    type Write = (u64, u16, u8);

    fn scc<const VARIANT: u8>() -> Scc<VARIANT> {
        Scc::new(CYCLE_CLOCK, true)
    }

    /// Address of the frequency register of channel 1. The volume and key registers follow.
    const fn control_start<const VARIANT: u8>() -> u16 {
        if VARIANT == SCC_VARIANT_PLUS {
            0xA0
        } else {
            0x80
        }
    }

    fn write_register<const VARIANT: u8>(
        scc: &mut Scc<VARIANT>,
        (cycle, address, value): Write,
    ) -> bool {
        match u8::try_from(address) {
            Ok(address) => scc.write(address, value, cycle),
            Err(_) => {
                scc.set_output_connected(value != 0, cycle);
                true
            }
        }
    }

    /// Writes the block up to `end_cycle` and returns its left channel.
    fn play_block<const VARIANT: u8>(
        scc: &mut Scc<VARIANT>,
        mixer: &mut StereoMixer,
        end_cycle: u64,
    ) -> Vec<f32> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        scc.write_sound(mixer, 1.0);
        let mut frames = Vec::new();
        let mut output = [0.0; 1_024];
        loop {
            let count = mixer.read(1.0, &mut output);
            let read_frames = output[..count].as_chunks::<2>().0;
            assert!(read_frames.iter().all(|[left, right]| left == right));
            frames.extend(read_frames.iter().map(|[left, _]| *left));
            if count < output.len() {
                return frames;
            }
        }
    }

    /// Plays `writes` in blocks that end at multiples of `block_cycles` and at the end of `cycles`.
    fn play<const VARIANT: u8>(
        scc: &mut Scc<VARIANT>,
        mixer: &mut StereoMixer,
        writes: &[Write],
        block_cycles: u64,
        cycles: Range<u64>,
    ) -> Vec<f32> {
        let mut frames = Vec::new();
        let mut start = cycles.start;
        let mut writes = writes.iter().copied().peekable();
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            while let Some(write) = writes.next_if(|(cycle, ..)| *cycle < end) {
                write_register(scc, write);
            }
            frames.extend(play_block(scc, mixer, end));
            start = end;
        }
        frames
    }

    /// Channel that counts single clocks.
    #[derive(Clone, Copy, Default)]
    struct SteppedChannel {
        counter: usize,
        clock: u32,
        frequency: u32,
        volume: i32,
        product: i32,
        key: bool,
        waveform: [i8; 32],
    }

    /// Chip that executes clock by clock.
    struct SteppedChip<'a, const VARIANT: u8> {
        channels: [SteppedChannel; 5],
        test: u8,
        is_connected: bool,
        writes: Peekable<Iter<'a, Write>>,
    }

    impl SccState {
        /// Registers and channels after the clocks before `cycle`.
        fn registers_at(&self, cycle: u64) -> Generators {
            let mut registers = self.registers.clone();
            registers.advance_to(cycle);
            registers
        }
    }

    impl<'a, const VARIANT: u8> SteppedChip<'a, VARIANT> {
        fn new(writes: &'a [Write]) -> Self {
            let channel = SteppedChannel {
                volume: 15,
                ..SteppedChannel::default()
            };
            Self {
                channels: [channel; 5],
                test: 0,
                is_connected: true,
                writes: writes.iter().peekable(),
            }
        }

        fn write(&mut self, address: u16, value: u8) {
            let control = control_start::<VARIANT>();
            let is_plus = VARIANT == SCC_VARIANT_PLUS;
            let test = if is_plus { 0xC0..0xE0 } else { 0xE0..0x100 };
            if address == OUTPUT {
                self.is_connected = value != 0;
            } else if address < control {
                let is_shared = !is_plus && address >= 0x60;
                if self.test & 0x40 == 0 && !(is_shared && self.test & 0x80 != 0) {
                    let [channel, index] = [usize::from(address / 32), usize::from(address % 32)];
                    self.channels[channel].waveform[index] = value as i8;
                    if is_shared {
                        self.channels[4].waveform[index] = value as i8;
                    }
                }
            } else if address < control + 0x20 {
                match usize::from(address % 16) {
                    register @ 0..10 => {
                        let channel = &mut self.channels[register / 2];
                        channel.frequency = if register % 2 == 0 {
                            channel.frequency & 0xF00 | u32::from(value)
                        } else {
                            channel.frequency & 0x0FF | u32::from(value % 16) << 8
                        };
                        channel.clock = u32::MAX;
                        if self.test & 0x20 != 0 {
                            channel.counter = 0;
                        }
                    }
                    register @ 10..15 => {
                        self.channels[register - 10].volume = i32::from(value % 16);
                    }
                    _ => {
                        for (index, channel) in self.channels.iter_mut().enumerate() {
                            channel.key = value >> index & 1 != 0;
                        }
                    }
                }
            } else if test.contains(&address) {
                self.test = value;
            }
        }

        fn read(&self, address: u8) -> Option<u8> {
            let is_plus = VARIANT == SCC_VARIANT_PLUS;
            let address = usize::from(address);
            let channel = address / 32;
            if address >= if is_plus { 0xA0 } else { 0x80 } {
                let test = if is_plus { 0xC0..0xE0 } else { 0xE0..0x100 };
                return test.contains(&address).then_some(0xFF);
            }
            let rotation = match (is_plus, self.test >> 6) {
                (_, 0) | (true, 2) => 0,
                (true, _) | (false, 3) => self.channels[channel].counter,
                (false, 1) if channel == 3 => self.channels[4].counter,
                (false, 1) => self.channels[channel].counter,
                (false, _) if channel == 3 => self.channels[3].counter,
                (false, _) => 0,
            };
            Some(self.channels[channel].waveform[(address + rotation) % 32] as u8)
        }

        /// Executes the writes and the clock of `cycle` and returns the level.
        fn step(&mut self, cycle: u64) -> i32 {
            while let Some((_, address, value)) = self.writes.next_if(|(at, ..)| *at == cycle) {
                self.write(*address, *value);
            }
            let mut level = 0;
            for channel in &mut self.channels {
                if channel.frequency > 8 {
                    channel.clock = channel.clock.wrapping_add(1);
                    if channel.clock > channel.frequency {
                        channel.clock = 0;
                        channel.counter = (channel.counter + 1) % 32;
                    }
                    if channel.clock == 0 {
                        let sample = i32::from(channel.waveform[channel.counter]);
                        channel.product = sample * channel.volume * i32::from(channel.key);
                    }
                }
                level += channel.product >> 4;
            }
            if self.is_connected { level } else { 0 }
        }
    }

    /// Plays the levels of a stepped chip.
    fn play_reference<const VARIANT: u8>(writes: &[Write], end: u64) -> Vec<f32> {
        let mut chip = SteppedChip::<VARIANT>::new(writes);
        let mut last_level = 0;
        let mut changes = Vec::new();
        for cycle in 0..end {
            let level = chip.step(cycle);
            if level != last_level {
                changes.push((cycle, level as f32 / 1_024.0));
                last_level = level;
            }
        }
        let mut mixer = StereoMixer::default();
        mixer.open_block(CYCLE_CLOCK.time(end));
        LevelSource::new(CYCLE_CLOCK).write_mono(&mut mixer, [1.0; 2], changes);
        let mut output = vec![0.0; 200_000];
        let count = mixer.read(1.0, &mut output);
        output[..count].iter().copied().step_by(2).collect()
    }

    /// Reproducible numbers below a limit.
    fn random_numbers(seed: u32) -> impl FnMut(u32) -> u32 {
        let mut state = seed;
        move |limit| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) % limit
        }
    }

    /// Reproducible writes to all registers at uneven cycles.
    fn random_writes<const VARIANT: u8>(seed: u32, cycles: Range<u64>) -> Vec<Write> {
        let mut random = random_numbers(seed);
        let control = control_start::<VARIANT>();
        let test = if VARIANT == SCC_VARIANT_PLUS {
            0xC5
        } else {
            0xE5
        };
        let mut writes = Vec::new();
        let mut cycle = cycles.start;
        while cycle < cycles.end {
            let (address, limit) = match random(12) {
                0..=4 => (random(u32::from(control)) as u16, 256),
                5..=7 => {
                    let register = random(10) as u16;
                    // One frequency in four is long.
                    let limit = match (register % 2, random(4)) {
                        (0, _) => 40,
                        (_, 0) => 256,
                        _ => 1,
                    };
                    (control + 0x10 * random(2) as u16 + register, limit)
                }
                8 | 9 => (control + 10 + random(5) as u16, 256),
                10 => (control + 15, 256),
                _ if random(3) == 0 => (OUTPUT, 4),
                // The upper bits protect the waveforms. They are set in one write of four.
                _ if random(4) == 0 => (test, 256),
                _ => (test, 64),
            };
            writes.push((cycle, address, random(limit) as u8));
            let longest_pause = if random(3) == 0 { 4_000 } else { 60 };
            cycle += u64::from(random(longest_pause));
        }
        writes
    }

    #[test]
    fn every_level_matches_a_stepped_chip_for_every_block_split() {
        const END: u64 = 400_000;
        fn check<const VARIANT: u8>(seed: u32) {
            let writes = random_writes::<VARIANT>(seed, 0..END);
            let expected = play_reference::<VARIANT>(&writes, END);
            assert!(expected.iter().any(|sample| sample.abs() > 0.05));
            for block_cycles in [END, 17_898, 1_237, 16, 7] {
                let mut mixer = StereoMixer::default();
                let mut scc = scc::<VARIANT>();
                let output = play(&mut scc, &mut mixer, &writes, block_cycles, 0..END);
                assert_close(&output, &expected, 1e-5);
                assert_eq!(scc.state.sound, scc.state.registers_at(END));
            }
        }
        for seed in 0..8 {
            check::<SCC_VARIANT_STANDARD>(seed);
            check::<SCC_VARIANT_PLUS>(seed);
        }
    }

    #[test]
    fn reads_match_a_stepped_chip_at_every_cycle() {
        const END: u64 = 200_000;
        fn check<const VARIANT: u8>(seed: u32) {
            let writes = random_writes::<VARIANT>(seed, 0..END);
            let mut chip = SteppedChip::<VARIANT>::new(&writes);
            let mut random = random_numbers(seed);
            let mut scc = scc::<VARIANT>();
            let mut waiting = writes.iter().copied().peekable();
            let mut differs_from_the_waveform = false;
            for cycle in 0..END {
                // The chip reads before the writes and the clock of the cycle.
                let address = random(256) as u8;
                let value = scc.read(address, cycle);
                assert_eq!(value, chip.read(address), "{address:02X} at {cycle}");
                differs_from_the_waveform |= value != scc.read(address, 0);
                while let Some(write) = waiting.next_if(|(at, ..)| *at == cycle) {
                    write_register(&mut scc, write);
                }
                chip.step(cycle);
            }
            assert!(differs_from_the_waveform);
        }
        for seed in 0..8 {
            check::<SCC_VARIANT_STANDARD>(seed);
            check::<SCC_VARIANT_PLUS>(seed);
        }
    }

    /// Writes that play `waveform` with `frequency` and full volume on channel 1.
    fn tone_writes<const VARIANT: u8>(waveform: [i8; 32], frequency: u16) -> Vec<Write> {
        let control = control_start::<VARIANT>();
        let [low, high] = frequency.to_le_bytes();
        let samples = (0..32).zip(waveform.map(|sample| sample as u8));
        samples
            .chain([
                (control + 10, 15),
                (control + 15, 1),
                (control, low),
                (control + 1, high),
            ])
            .map(|(address, value)| (0, address, value))
            .collect()
    }

    fn sine_waveform() -> [i8; 32] {
        std::array::from_fn(|index| (127.0 * (TAU * index as f64 / 32.0).sin()).round() as i8)
    }

    fn play_tone(waveform: [i8; 32], frequency: u16, end: u64) -> Vec<f32> {
        let writes = tone_writes::<SCC_VARIANT_STANDARD>(waveform, frequency);
        let mut mixer = StereoMixer::default();
        play(
            &mut scc::<SCC_VARIANT_STANDARD>(),
            &mut mixer,
            &writes,
            17_898,
            0..end,
        )
    }

    #[test]
    fn tones_have_their_frequency_and_level() {
        for frequency in [9, 63, 127, 253, 1_015, 4_095] {
            let output = play_tone(sine_waveform(), frequency, 3_579_545);
            let hertz = f64::from(CYCLE_HERTZ) / 32.0 / f64::from(frequency + 1);
            let (amplitude, _) = sine(&output[SETTLED_FRAMES..], hertz, 0.0);
            // The held samples lower the level of the first harmonic of 32 steps.
            let hold = 32.0 / std::f64::consts::PI * (std::f64::consts::PI / 32.0).sin();
            let expected = 127.0 * 15.0 / 16.0 / 1_024.0 * hold;
            let error = 20.0 * (amplitude / expected).log10();
            assert!(error.abs() < 0.05, "frequency {frequency}: {error} dB");
        }
    }

    #[test]
    fn constant_waveforms_have_the_level_of_their_samples() {
        for (sample, level) in [(0x40, 60.0), (127, 119.0), (-128, -120.0), (-1, -1.0)] {
            let output = play_tone([sample; 32], 9, 100_000);
            let expected = level / 1_024.0;
            assert!((output[output.len() - 1] - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn tones_have_no_foreign_components() {
        let mut random = random_numbers(5);
        let noise: [i8; 32] = std::array::from_fn(|_| random(256) as i8);
        for frequency in [9, 10, 11, 13, 17, 31, 63, 127, 253] {
            for waveform in [sine_waveform(), noise] {
                let output = play_tone(waveform, frequency, 1_000_000);
                let tone = f64::from(CYCLE_HERTZ) / 32.0 / f64::from(frequency + 1);
                let highest =
                    highest_foreign_component(&output[SETTLED_FRAMES..][..8_192], |hertz| {
                        (hertz / tone).round() * tone
                    });
                assert!(highest < -96.0, "frequency {frequency}: {highest} dB");
            }
        }
    }

    #[test]
    fn highest_tone_has_the_mean_level_of_its_waveform() {
        let waveform: [i8; 32] = std::array::from_fn(|index| if index < 8 { 96 } else { 0 });
        let output = play_tone(waveform, 9, 2_000_000);
        let mean = output[SETTLED_FRAMES..].iter().sum::<f32>();
        let mean = mean / (output.len() - SETTLED_FRAMES) as f32;
        assert!((mean - 90.0 / 4.0 / 1_024.0).abs() < 1e-5, "{mean}");
    }

    #[test]
    fn frequency_writes_start_a_sample_at_their_cycle() {
        for cycle in [377, 1_001, 5_003] {
            let mut scc = scc::<SCC_VARIANT_STANDARD>();
            for (_, address, value) in tone_writes::<SCC_VARIANT_STANDARD>([64; 32], 0) {
                scc.write(address as u8, value, 0);
            }
            scc.write(0x80, 100, cycle);
            let output = play_block(&mut scc, &mut StereoMixer::default(), 40_000);
            let expected = cycle as f64 * 48_000.0 / f64::from(CYCLE_HERTZ);
            let level = f64::from(output[output.len() - 1]);
            let error = rise_frame(&output, level, Delay::default().frames()) - expected;
            assert!(error.abs() < 1e-3, "{error} frames");
        }
    }

    #[test]
    fn disconnected_output_is_silent_and_the_channels_continue() {
        const END: u64 = 300_000;
        let mut writes = tone_writes::<SCC_VARIANT_PLUS>(sine_waveform(), 253);
        let mut mixer = StereoMixer::default();
        let expected = play(
            &mut scc::<SCC_VARIANT_PLUS>(),
            &mut mixer,
            &writes,
            17_898,
            0..END,
        );
        writes.push((100_000, OUTPUT, 0));
        writes.push((200_000, OUTPUT, 1));
        let mut mixer = StereoMixer::default();
        let output = play(
            &mut scc::<SCC_VARIANT_PLUS>(),
            &mut mixer,
            &writes,
            17_898,
            0..END,
        );
        let frame = |cycle| CYCLE_CLOCK.time(cycle).frame() as usize;
        assert!(
            output[frame(100_000) + 100..frame(200_000)]
                .iter()
                .all(|sample| *sample == 0.0)
        );
        let resumed = frame(200_000) + 100;
        assert_close(&output[resumed..], &expected[resumed..], 1e-5);
    }

    #[test]
    fn undecoded_addresses_are_reported() {
        let mut standard = scc::<SCC_VARIANT_STANDARD>();
        let mut plus = scc::<SCC_VARIANT_PLUS>();
        for address in 0..=0xFF {
            let decoded = [standard.write(address, 0, 0), plus.write(address, 0, 0)];
            let expected = [!(0xA0..0xE0).contains(&address), address < 0xE0];
            assert_eq!(decoded, expected, "{address:02X}");
        }
    }

    #[test]
    fn restored_chip_continues_bit_identically() {
        const SPLIT: u64 = 100_003;
        const WAITING: u64 = SPLIT + 700;
        const END: u64 = 400_000;
        for seed in 0..4 {
            let mut mixer = StereoMixer::default();
            let mut original = scc::<SCC_VARIANT_PLUS>();
            let start = random_writes::<SCC_VARIANT_PLUS>(seed, 0..SPLIT);
            play(&mut original, &mut mixer, &start, 17_898, 0..SPLIT);
            for write in random_writes::<SCC_VARIANT_PLUS>(seed + 100, SPLIT..WAITING) {
                write_register(&mut original, write);
            }

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let decoded = save_state::decode_runtime_state(&encoded, 1 << 16).unwrap();
            let mut restored = scc::<SCC_VARIANT_PLUS>();
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored.state, original.state);
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();

            let rest = random_writes::<SCC_VARIANT_PLUS>(seed + 200, WAITING..END);
            let expected = play(&mut original, &mut mixer, &rest, 17_898, SPLIT..END);
            let output = play(
                &mut restored,
                &mut restored_mixer,
                &rest,
                17_898,
                SPLIT..END,
            );
            assert!(output.iter().any(|sample| *sample > 0.05));
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = scc::<SCC_VARIANT_STANDARD>();
        let mut disordered = scc::<SCC_VARIANT_STANDARD>();
        disordered.write(0x8A, 1, 20);
        disordered.write(0x8A, 2, 10);
        assert!(target.restore_state(disordered.capture_state()).is_err());
        let other_clock = Clock::new(Rate::from_hertz(5_000_000));
        let other_clock = StandardScc::new(other_clock, true);
        assert!(target.restore_state(other_clock.capture_state()).is_err());
        assert!(target.restore_state(target.capture_state()).is_ok());
    }

    #[test]
    fn chip_that_disappears_with_a_level_leaves_silence() {
        let mut mixer = StereoMixer::default();
        let mut scc = scc::<SCC_VARIANT_STANDARD>();
        for write in tone_writes::<SCC_VARIANT_STANDARD>([127; 32], 9) {
            write_register(&mut scc, write);
        }
        let held = play_block(&mut scc, &mut mixer, 100_003);
        assert!(held[held.len() - 1] > 0.1);
        drop(scc);
        mixer.open_block(CYCLE_CLOCK.time(200_000));
        let mut output = [0.0; 4_096];
        let count = mixer.read(1.0, &mut output);
        assert!(output[200..count].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 17_898;
        let mut mixer = StereoMixer::default();
        let mut scc = scc::<SCC_VARIANT_PLUS>();
        let mut output = [0.0; 480];
        let mut play_blocks = |scc: &mut SccPlus, blocks: Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * BLOCK_CYCLES;
                    for write in 0..RESERVED_EVENTS as u64 {
                        let value = (write * 7 + block) as u8;
                        scc.write(write as u8 % 0xE0, value, start + write * 4);
                    }
                    mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                    scc.write_sound(&mut mixer, 1.0);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut scc, 0..20), 0);
        let state = scc.capture_state();
        scc.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut scc, 20..40), 0);
    }
}
