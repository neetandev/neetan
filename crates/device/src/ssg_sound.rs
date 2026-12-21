//! Sound of the square wave part of the PSG and FM chips.
//!
//! # Time
//!
//! Tones, noise and the envelope change the level at ticks of a divided input clock. A register
//! write changes the level at its CPU cycle. The generators get the writes from a log when the sound
//! of a block is written. An FM chip can change the divider while it plays. The next tick keeps its
//! time then, and the ticks after it have the new distance.
//!
//! # Ultrasonic tones
//!
//! Every edge of a tone is written, also far above the output band. The mixer removes the edges and
//! keeps the mean level, half of the amplitude. Software plays samples with such a tone and a
//! changing amplitude. A tone period of 0 equals a period of 1.

use std::{iter, mem};

use save_state::{StateValidationError, ValidateState};
use step_synthesis::{Clock, LevelSource, OutputTime, Rate, StereoMixer};
use ymfm_oxide::{SSG_CHANNEL_PEAK, SSG_CHANNELS, SSG_GENERATOR_REGISTERS, Ssg};

/// Volume without an attenuation.
pub const FULL_VOLUME: u8 = u8::MAX;

/// Changes that fit into the log without an allocation.
pub(crate) const RESERVED_EVENTS: usize = 2_048;

save_state::runtime_state_enum! {
/// Target of a [`SsgEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SsgEventKind {
    Register = 0,
    Volume = 1,
    TickClocks = 2,
    Reset = 3,
}}

save_state::runtime_state! {
/// Change of the sound at a CPU cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SsgEvent {
    cycle: u64,
    kind: SsgEventKind,
    /// Number of the written register.
    register: u8,
    /// Written register value, volume or input clocks of one tick.
    value: u8,
}}

save_state::runtime_state! {
/// Authoritative state of the sound.
#[derive(Debug, Clone, PartialEq)]
pub struct SsgSoundState<const VARIANT: u8> {
    /// Changes after the last written block in time order.
    events: Vec<SsgEvent>,
    /// Generators at the end of the written sound.
    generators: Ssg<VARIANT>,
    /// Volume at the end of the written sound.
    volume: u8,
    /// Input clocks of one tick at the end of the written sound.
    tick_clocks: u8,
    /// Clock of the ticks since the last change of their distance.
    tick_clock: Clock,
    source: LevelSource,
}}

/// Channel routing to the stereo output.
#[derive(Clone, Copy)]
pub(crate) enum Routing {
    /// The sum of all channels on both sides. A sum of `full_scale` has the level `gain`.
    Mono { full_scale: f32, gain: f32 },
    /// Left and right level of each channel at its peak.
    Stereo([[f32; 2]; SSG_CHANNELS]),
}

impl Routing {
    /// Adds changes of the channel levels to the open block of `mixer`.
    fn write(
        self,
        mixer: &mut StereoMixer,
        source: &mut LevelSource,
        volume: u8,
        changes: impl Iterator<Item = (u64, [i32; SSG_CHANNELS])>,
    ) {
        let volume = f32::from(volume) / f32::from(FULL_VOLUME);
        match self {
            Self::Mono { full_scale, gain } => {
                let sums = changes.map(|(tick, levels)| (tick, levels.iter().sum::<i32>() as f32));
                source.write_mono(mixer, [gain * volume / full_scale; 2], sums);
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
                source.write_stereo(mixer, [volume / SSG_CHANNEL_PEAK as f32; 2], sides);
            }
        }
    }
}

/// Input clock of a chip in Hz as a numerator and a denominator.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InputClock {
    pub(crate) hertz: u32,
    pub(crate) divisor: u32,
}

impl InputClock {
    /// Rate of an event in every `clocks` input clocks.
    pub(crate) const fn rate(self, clocks: u32) -> Rate {
        Rate::new(self.hertz, self.divisor * clocks)
    }
}

/// Sound of the square wave part of one chip.
#[derive(Debug, Clone)]
pub(crate) struct SsgSound<const VARIANT: u8> {
    state: SsgSoundState<VARIANT>,
    input_clock: InputClock,
    /// Clock of all cycle parameters.
    cycle_clock: Clock,
}

impl<const VARIANT: u8> SsgSound<VARIANT> {
    /// Creates the sound of a chip in the power-on state with its first tick at `start`.
    pub(crate) fn new(
        input_clock: InputClock,
        tick_clocks: u32,
        cycle_clock: Clock,
        start: OutputTime,
    ) -> Self {
        Self {
            state: SsgSoundState {
                events: Vec::with_capacity(RESERVED_EVENTS),
                generators: Ssg::new(),
                volume: FULL_VOLUME,
                tick_clocks: tick_clocks as u8,
                tick_clock: Clock::starting_at(input_clock.rate(tick_clocks), start),
                source: LevelSource::new(cycle_clock),
            },
            input_clock,
            cycle_clock,
        }
    }

    /// Captures generators and waiting changes.
    pub(crate) fn capture_state(&self) -> SsgSoundState<VARIANT> {
        self.state.clone()
    }

    /// Checks if `state` belongs to a sound with the same clocks.
    pub(crate) fn validate_state(
        &self,
        state: &SsgSoundState<VARIANT>,
    ) -> Result<(), StateValidationError> {
        state.source.validate_state(&())?;
        state.tick_clock.validate_state(&())?;
        let source_clock = state.source.clock();
        let tick_clocks = u32::from(state.tick_clocks);
        if tick_clocks == 0
            || state.tick_clock.rate() != self.input_clock.rate(tick_clocks)
            || (*source_clock != self.cycle_clock && *source_clock != state.tick_clock)
        {
            return Err(StateValidationError::new("SSG clock is invalid"));
        }
        let is_valid = |event: &SsgEvent| match event.kind {
            SsgEventKind::Register => usize::from(event.register) < SSG_GENERATOR_REGISTERS,
            SsgEventKind::TickClocks => event.value != 0,
            SsgEventKind::Volume | SsgEventKind::Reset => true,
        };
        if !state.events.is_sorted_by_key(|event| event.cycle) || !state.events.iter().all(is_valid)
        {
            return Err(StateValidationError::new("SSG events are invalid"));
        }
        Ok(())
    }

    /// Replaces the state after its validation.
    pub(crate) fn replace_state(&mut self, state: SsgSoundState<VARIANT>) {
        self.state = state;
        let waiting = self.state.events.len();
        self.state
            .events
            .reserve(RESERVED_EVENTS.saturating_sub(waiting));
    }

    /// Writes a register of the generators at `cycle`.
    pub(crate) fn write_register(&mut self, register: u8, value: u8, cycle: u64) {
        self.push_event(cycle, SsgEventKind::Register, register, value);
    }

    /// Changes the linear volume of the output at `cycle`.
    pub(crate) fn set_volume(&mut self, volume: u8, cycle: u64) {
        self.push_event(cycle, SsgEventKind::Volume, 0, volume);
    }

    /// Changes the input clocks of one tick at `cycle`. The next tick keeps its time.
    pub(crate) fn set_tick_clocks(&mut self, tick_clocks: u32, cycle: u64) {
        self.push_event(cycle, SsgEventKind::TickClocks, 0, tick_clocks as u8);
    }

    /// Resets the generators at `cycle`. The ticks continue.
    pub(crate) fn reset(&mut self, cycle: u64) {
        self.push_event(cycle, SsgEventKind::Reset, 0, 0);
    }

    fn push_event(&mut self, cycle: u64, kind: SsgEventKind, register: u8, value: u8) {
        self.state.events.push(SsgEvent {
            cycle,
            kind,
            register,
            value,
        });
    }

    /// Replays the logged changes and writes the levels up to the end of the open block.
    pub(crate) fn write(&mut self, mixer: &mut StereoMixer, routing: Routing) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let time = self.cycle_clock.time(event.cycle);
            let tick = self.state.tick_clock.ticks_before(time);
            self.write_ticks(mixer, routing, tick);
            if self.apply_event(event, tick) {
                let state = &mut self.state;
                let levels = state.generators.channel_levels();
                state.source.set_clock(self.cycle_clock);
                let change = iter::once((event.cycle, levels));
                routing.write(mixer, &mut state.source, state.volume, change);
            }
        }
        self.state.events = events;
        let end_tick = self.state.tick_clock.ticks_before(mixer.block_end());
        self.write_ticks(mixer, routing, end_tick);
    }

    /// Applies a change before the tick `next_tick`. Returns whether it can change a level at once.
    fn apply_event(&mut self, event: SsgEvent, next_tick: u64) -> bool {
        let state = &mut self.state;
        match event.kind {
            SsgEventKind::Register => state.generators.write(event.register, event.value),
            SsgEventKind::Volume => {
                state.volume = event.value;
                true
            }
            SsgEventKind::TickClocks => {
                state.tick_clocks = event.value;
                self.restart_ticks(next_tick);
                false
            }
            SsgEventKind::Reset => {
                state.generators = Ssg::new();
                self.restart_ticks(next_tick);
                true
            }
        }
    }

    /// Starts a new count of the ticks at the time of `next_tick`.
    fn restart_ticks(&mut self, next_tick: u64) {
        let state = &mut self.state;
        let tick_rate = self.input_clock.rate(u32::from(state.tick_clocks));
        state.tick_clock = Clock::starting_at(tick_rate, state.tick_clock.time(next_tick));
        state.generators.restart_ticks();
    }

    /// Writes the level changes of the generators before `end_tick`.
    fn write_ticks(&mut self, mixer: &mut StereoMixer, routing: Routing, end_tick: u64) {
        let state = &mut self.state;
        let generators = &mut state.generators;
        let changes = iter::from_fn(|| {
            let tick = generators.advance_to_event(end_tick)?;
            Some((tick, generators.channel_levels()))
        });
        state.source.set_clock(state.tick_clock);
        routing.write(mixer, &mut state.source, state.volume, changes);
    }
}

#[cfg(test)]
mod tests {
    use test_support::sound::assert_close;
    use ymfm_oxide::SSG_VARIANT_OPN;

    use super::*;

    /// The cycles are the input clocks of the chip.
    const INPUT_CLOCK_HZ: u32 = 4_000_000;
    const CLOCK: Clock = Clock::new(Rate::from_hertz(INPUT_CLOCK_HZ));
    const FIRST_TICK: u64 = 4;
    const END: u64 = 400_000;
    const ROUTING: Routing = Routing::Mono {
        full_scale: 3.0 * SSG_CHANNEL_PEAK as f32,
        gain: 1.0,
    };

    #[derive(Clone, Copy)]
    enum Change {
        Register(u8, u8),
        TickClocks(u32),
        Reset,
    }

    /// Tones, noise and an envelope with changes of the tick distance and a reset.
    fn changes() -> Vec<(u64, Change)> {
        let setup = [
            (0, 9),
            (2, 40),
            (6, 3),
            (7, 0x18),
            (8, 12),
            (9, 15),
            (10, 16),
            (11, 7),
        ];
        let mut changes = Vec::new();
        for start in [0, 250_011] {
            changes
                .extend(setup.map(|(register, value)| (start, Change::Register(register, value))));
            changes.push((start, Change::Register(13, 14)));
        }
        let tick_clocks = [8, 16, 4, 8, 4, 16];
        for (index, tick_clocks) in (0..).zip(tick_clocks.into_iter().cycle().take(70)) {
            changes.push((index * 5_003 + 7, Change::TickClocks(tick_clocks)));
            changes.push((index * 5_003 + 9, Change::Register(0, index as u8)));
        }
        changes.push((200_003, Change::Reset));
        changes.sort_by_key(|(cycle, _)| *cycle);
        changes
    }

    fn output(write: impl FnOnce(&mut StereoMixer)) -> Vec<f32> {
        let mut mixer = StereoMixer::default();
        mixer.open_block(CLOCK.time(END));
        write(&mut mixer);
        let mut output = vec![0.0; 2 * END as usize];
        let count = mixer.read(1.0, &mut output);
        output.truncate(count);
        output
    }

    #[test]
    fn ticks_keep_the_grid_of_the_input_clock_through_all_changes() {
        let played = output(|mixer| {
            let input_clock = InputClock {
                hertz: INPUT_CLOCK_HZ,
                divisor: 1,
            };
            let start = CLOCK.time(FIRST_TICK);
            let mut sound = SsgSound::<SSG_VARIANT_OPN>::new(input_clock, 16, CLOCK, start);
            for (cycle, change) in changes() {
                match change {
                    Change::Register(register, value) => {
                        sound.write_register(register, value, cycle);
                    }
                    Change::TickClocks(tick_clocks) => sound.set_tick_clocks(tick_clocks, cycle),
                    Change::Reset => sound.reset(cycle),
                }
            }
            sound.write(mixer, ROUTING);
        });

        let mut generators = Ssg::<SSG_VARIANT_OPN>::new();
        let mut levels = Vec::new();
        let mut changes = changes().into_iter().peekable();
        let (mut next_tick, mut tick_clocks, mut ticks) = (FIRST_TICK, 16, 0);
        for cycle in 0..END {
            while let Some((_, change)) = changes.next_if(|(at, _)| *at == cycle) {
                match change {
                    Change::Register(register, value) => {
                        generators.write(register, value);
                    }
                    Change::TickClocks(clocks) => tick_clocks = u64::from(clocks),
                    Change::Reset => (generators, ticks) = (Ssg::new(), 0),
                }
            }
            if cycle == next_tick {
                next_tick += tick_clocks;
                ticks += 1;
                while generators.advance_to_event(ticks).is_some() {}
            }
            levels.push((cycle, generators.channel_levels()));
        }
        let expected = output(|mixer| {
            ROUTING.write(
                mixer,
                &mut LevelSource::new(CLOCK),
                FULL_VOLUME,
                levels.into_iter(),
            );
        });
        assert!(expected.iter().any(|sample| *sample > 0.5));
        assert_close(&played, &expected, 1e-5);
    }
}
