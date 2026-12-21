//! Square wave beeper with a gate.
//!
//! Two hardware variants exist (per undoc98 `io_tcu.txt`):
//!
//! * [`BeeperKind::Fixed`] - PC-9801 first generation, E, F, M: a
//!   fixed-frequency hardware oscillator (~2 kHz) gated by PPI Port C bit 3.
//!   PIT channel 1 on these machines is the memory-refresh generator and is
//!   not allowed to alter the audible tone, so [`Beeper::set_pit_reload`]
//!   no-ops in this mode.
//! * [`BeeperKind::PitDriven`] - PC-9801U, VM, and later: PIT channel 1
//!   drives a 1-bit DAC speaker, so the beep frequency follows the PIT ch1
//!   reload value.
//!
//! The tone changes at ticks of the PIT clock, the gate at cycles of the CPU
//! clock. The square wave has the mode 3 shape of the PIT: the high part of an
//! odd period is one tick longer than the low part.

use std::{iter, mem};

use common::BeeperKind;
use step_synthesis::{Clock, LevelSource, Rate, StereoMixer};

/// Level of the high part of the square wave. The low part has the negative level.
const BEEPER_LEVEL: f32 = 0.5;

/// Highest tone frequency that is written as a square wave. A higher tone
/// has only its mean level in the output band.
const HIGHEST_SQUARE_WAVE_HERTZ: u32 = 96_000;

/// Lowest reload value with a tone.
const LOWEST_RELOAD: u16 = 2;

/// Changes that fit into the log without an allocation.
const RESERVED_EVENTS: usize = 2_048;

save_state::runtime_state! {
/// Authoritative beeper state.
#[derive(Debug, Clone, PartialEq)]
pub struct BeeperState {
    /// Whether the buzzer is enabled (PPI port C bit 3 inverted: 0 = sound on).
    pub buzzer_enabled: bool,
    /// Last count written to the PIT channel of the beeper.
    pub pit_reload: u16,
    /// Changes after the last written block in time order.
    events: Vec<BeeperEvent>,
    /// Tone at `next_tick`.
    tone: Tone,
    /// Count that waits for its boundary in the tone.
    waiting_reload: Option<WaitingReload>,
    /// Whether the gate is open at `next_tick`.
    gate_open: bool,
    /// First PIT tick that is not written.
    next_tick: u64,
    source: LevelSource,
}}

save_state::runtime_state! {
/// One change of the gate or of the PIT counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BeeperEvent {
    cycle: u64,
    load: Option<CounterLoad>,
    /// The gate after the change.
    gate_open: bool,
}}

save_state::runtime_state! {
/// Load of the PIT counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CounterLoad {
    reload: u16,
    /// Start of the new count in the running tone. Without it a new period starts at once.
    boundary: Option<ReloadBoundary>,
}}

save_state::runtime_state! {
/// Count that starts at a boundary of the running tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitingReload {
    reload: u16,
    boundary: ReloadBoundary,
}}

save_state::runtime_state_enum! {
/// Point in a period that starts a waiting count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadBoundary {
    /// Next edge of the square wave, as in mode 3 of the PIT.
    HalfPeriod = 0,
    /// Next start of a period, as in mode 2 of the PIT.
    Period = 1,
}}

save_state::runtime_state! {
/// Square wave in ticks of the PIT clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tone {
    reload: u16,
    /// First tick of the high part or of the low part of a period.
    start_tick: u64,
    /// Whether the high part is at `start_tick`.
    starts_high: bool,
}}

impl Tone {
    /// Position of `tick` in the period.
    fn position(self, tick: u64) -> u64 {
        let start_position = if self.starts_high {
            0
        } else {
            self.high_ticks()
        };
        (start_position + tick.saturating_sub(self.start_tick)) % u64::from(self.reload)
    }

    /// Ticks of the high part of a period.
    fn high_ticks(self) -> u64 {
        u64::from(self.reload.div_ceil(2))
    }

    /// Mean level of a period.
    fn mean_level(self) -> f32 {
        BEEPER_LEVEL * f32::from(self.reload % 2) / f32::from(self.reload)
    }

    /// Level of the square wave from `tick` on.
    fn level(self, tick: u64) -> f32 {
        if self.position(tick) < self.high_ticks() {
            BEEPER_LEVEL
        } else {
            -BEEPER_LEVEL
        }
    }

    /// First tick after `tick` with an edge.
    fn next_edge(self, tick: u64) -> u64 {
        let position = self.position(tick);
        let high_ticks = self.high_ticks();
        let part_end = if position < high_ticks {
            high_ticks
        } else {
            u64::from(self.reload)
        };
        tick + part_end - position
    }

    /// First tick from `tick` on with the boundary `boundary`.
    fn boundary_tick(self, tick: u64, boundary: ReloadBoundary) -> u64 {
        if self.reload < LOWEST_RELOAD {
            return tick;
        }
        let edge = if tick <= self.start_tick {
            self.start_tick
        } else {
            self.next_edge(tick - 1)
        };
        match boundary {
            ReloadBoundary::Period if self.position(edge) != 0 => self.next_edge(edge),
            ReloadBoundary::Period | ReloadBoundary::HalfPeriod => edge,
        }
    }

    /// Returns the tone with a new count from the edge at `tick` on.
    fn with_reload(self, reload: u16, tick: u64) -> Self {
        Self {
            reload,
            start_tick: tick,
            starts_high: self.reload < LOWEST_RELOAD || self.position(tick) < self.high_ticks(),
        }
    }
}

/// Beeper device.
pub struct Beeper {
    /// Embedded state for save/restore.
    state: BeeperState,
    /// Hardware architecture variant. Set at construction; not part of save state.
    kind: BeeperKind,
    cycle_clock: Clock,
    pit_clock: Clock,
    pit_clock_hz: u32,
}

impl Beeper {
    /// Creates a beeper in the muted state for the given hardware variant.
    ///
    /// `cycle_clock` is the clock of all cycle parameters. Tick 0 of the PIT clock is
    /// at the start of the output.
    pub fn new(kind: BeeperKind, cycle_clock: Clock, pit_clock_hz: u32) -> Self {
        let reload = match kind {
            BeeperKind::Fixed { hz } if hz > 0 => (pit_clock_hz / hz) as u16,
            BeeperKind::Fixed { .. } | BeeperKind::PitDriven => 0,
        };
        Self {
            state: BeeperState {
                buzzer_enabled: false,
                pit_reload: reload,
                events: Vec::with_capacity(RESERVED_EVENTS),
                tone: Tone {
                    reload,
                    start_tick: 0,
                    starts_high: true,
                },
                waiting_reload: None,
                gate_open: false,
                next_tick: 0,
                source: LevelSource::new(cycle_clock),
            },
            kind,
            cycle_clock,
            pit_clock: Clock::new(Rate::from_hertz(pit_clock_hz)),
            pit_clock_hz,
        }
    }

    /// Current state.
    pub fn state(&self) -> &BeeperState {
        &self.state
    }

    /// Captures the complete beeper state.
    pub fn capture_state(&self) -> BeeperState {
        self.state.clone()
    }

    /// Restores the complete beeper state.
    pub fn restore_state(
        &mut self,
        state: BeeperState,
    ) -> Result<(), save_state::StateValidationError> {
        save_state::restore_root(self, state, &())
    }

    /// Returns the hardware architecture variant of this beeper.
    pub fn kind(&self) -> BeeperKind {
        self.kind
    }

    /// Opens or closes the gate at `cycle`.
    pub fn set_buzzer_enabled(&mut self, enabled: bool, cycle: u64) {
        if enabled != self.state.buzzer_enabled {
            self.state.buzzer_enabled = enabled;
            self.log(cycle, None);
        }
    }

    /// Loads the PIT counter at `cycle`. The tone starts a new period.
    ///
    /// On [`BeeperKind::Fixed`] machines (PC-9801 first/E/F/M) PIT ch1 is the
    /// memory-refresh generator and writes must not change the audible tone -
    /// this function is a no-op in that case.
    pub fn set_pit_reload(&mut self, reload: u16, cycle: u64) {
        self.load_counter(reload, None, cycle);
    }

    /// Writes a new count at `cycle` while the PIT counter runs. The count takes effect at the
    /// first `boundary` of the tone from this cycle on.
    ///
    /// The rules of [`Self::set_pit_reload`] for [`BeeperKind::Fixed`] apply.
    pub fn defer_pit_reload(&mut self, reload: u16, boundary: ReloadBoundary, cycle: u64) {
        self.load_counter(reload, Some(boundary), cycle);
    }

    fn load_counter(&mut self, reload: u16, boundary: Option<ReloadBoundary>, cycle: u64) {
        match self.kind {
            BeeperKind::Fixed { .. } => {}
            BeeperKind::PitDriven => {
                self.state.pit_reload = reload;
                self.log(cycle, Some(CounterLoad { reload, boundary }));
            }
        }
    }

    fn log(&mut self, cycle: u64, load: Option<CounterLoad>) {
        self.state.events.push(BeeperEvent {
            cycle,
            load,
            gate_open: self.state.buzzer_enabled,
        });
    }

    /// Writes the sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let tick = self
                .pit_clock
                .ticks_before(self.cycle_clock.time(event.cycle));
            self.write_tone(mixer, tick);
            if let Some(CounterLoad { reload, boundary }) = event.load {
                self.state.waiting_reload =
                    boundary.map(|boundary| WaitingReload { reload, boundary });
                if boundary.is_none() {
                    self.state.tone = Tone {
                        reload,
                        start_tick: tick,
                        starts_high: true,
                    };
                }
            }
            if event.gate_open != self.state.gate_open {
                self.state.gate_open = event.gate_open;
                // The tick before the cycle gives the level at the cycle.
                let level = self.level(tick.saturating_sub(1));
                self.state.source.set_clock(self.cycle_clock);
                self.write_changes(mixer, iter::once((event.cycle, level)));
            }
        }
        self.state.events = events;
        self.write_tone(mixer, self.pit_clock.ticks_before(mixer.block_end()));
    }

    /// Writes the tone from the next tick up to `end_tick` and starts a waiting count.
    fn write_tone(&mut self, mixer: &mut StereoMixer, end_tick: u64) {
        if let Some(WaitingReload { reload, boundary }) = self.state.waiting_reload {
            let tone = self.state.tone;
            let start_tick = tone.boundary_tick(self.state.next_tick, boundary);
            if start_tick < end_tick {
                self.write_wave(mixer, start_tick);
                self.state.tone = tone.with_reload(reload, start_tick);
                self.state.waiting_reload = None;
            }
        }
        self.write_wave(mixer, end_tick);
    }

    /// Writes the wave of the present count from the next tick up to `end_tick`.
    fn write_wave(&mut self, mixer: &mut StereoMixer, end_tick: u64) {
        let start_tick = self.state.next_tick;
        self.state.next_tick = end_tick.max(start_tick);
        self.state.source.set_clock(self.pit_clock);
        if self.has_square_wave() {
            let tone = self.state.tone;
            let edges = iter::successors(Some(start_tick), |tick| Some(tone.next_edge(*tick)))
                .take_while(|tick| *tick < end_tick)
                .map(|tick| (tick, tone.level(tick)));
            self.write_changes(mixer, edges);
        } else {
            let level = (start_tick < end_tick).then(|| (start_tick, self.level(start_tick)));
            self.write_changes(mixer, level);
        }
    }

    fn write_changes(
        &mut self,
        mixer: &mut StereoMixer,
        changes: impl IntoIterator<Item = (u64, f32)>,
    ) {
        self.state.source.write_mono(mixer, [1.0; 2], changes);
    }

    /// Whether the output is a square wave. Otherwise the level is constant.
    fn has_square_wave(&self) -> bool {
        let reload = self.state.tone.reload;
        self.state.gate_open
            && reload >= LOWEST_RELOAD
            && u64::from(reload) * u64::from(HIGHEST_SQUARE_WAVE_HERTZ)
                >= u64::from(self.pit_clock_hz)
    }

    /// Output level from `tick` on.
    fn level(&self, tick: u64) -> f32 {
        let tone = self.state.tone;
        if !self.state.gate_open || tone.reload < LOWEST_RELOAD {
            0.0
        } else if self.has_square_wave() {
            tone.level(tick)
        } else {
            tone.mean_level()
        }
    }
}

impl save_state::ValidateState for BeeperState {
    fn validate_state(&self, context: &()) -> Result<(), save_state::StateValidationError> {
        if !self.events.is_sorted_by_key(|event| event.cycle) {
            return Err(save_state::StateValidationError::new(
                "beeper events are not in time order",
            ));
        }
        if self.tone.start_tick > self.next_tick {
            return Err(save_state::StateValidationError::new(
                "beeper tone starts after its first tick",
            ));
        }
        self.source.validate_state(context)
    }
}

impl save_state::AfterRestore for Beeper {
    fn after_restore(&mut self) {
        self.state.events.reserve(RESERVED_EVENTS);
    }
}

impl save_state::RestoreTarget for Beeper {
    type State = BeeperState;
    type ValidationContext = ();

    fn replace_state(&mut self, state: Self::State) {
        self.state = state;
    }
}

#[cfg(test)]
mod tests {
    use allocation_counter::count_allocations;

    use super::*;

    const PIT_CLOCK_HZ: u32 = 1_996_800;
    const CYCLES_PER_TICK: u64 = 4;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(4 * PIT_CLOCK_HZ));

    /// Change of the registers at a cycle.
    #[derive(Clone, Copy)]
    enum Action {
        Gate(bool),
        Load(u16),
        Reload(u16, ReloadBoundary),
    }

    const SCENE_END: u64 = 400_000;
    const SCENE: [(u64, Action); 12] = [
        (3, Action::Load(998)),
        (1_001, Action::Gate(true)),
        (17_777, Action::Load(1_229)),
        (60_000, Action::Gate(false)),
        (60_001, Action::Gate(true)),
        (90_002, Action::Load(301)),
        (120_000, Action::Load(301)),
        (150_003, Action::Load(0)),
        (170_005, Action::Load(2_001)),
        (300_000, Action::Gate(false)),
        (300_100, Action::Load(777)),
        (333_333, Action::Gate(true)),
    ];

    fn beeper(kind: BeeperKind) -> Beeper {
        Beeper::new(kind, CYCLE_CLOCK, PIT_CLOCK_HZ)
    }

    fn apply(beeper: &mut Beeper, cycle: u64, action: Action) {
        match action {
            Action::Gate(enabled) => beeper.set_buzzer_enabled(enabled, cycle),
            Action::Load(reload) => beeper.set_pit_reload(reload, cycle),
            Action::Reload(reload, boundary) => beeper.defer_pit_reload(reload, boundary, cycle),
        }
    }

    /// Plays `actions` in blocks that end at multiples of `block_cycles` and at `end`.
    fn play(
        beeper: &mut Beeper,
        mixer: &mut StereoMixer,
        actions: &[(u64, Action)],
        block_cycles: u64,
        cycles: std::ops::Range<u64>,
    ) -> Vec<f32> {
        let mut frames = Vec::new();
        let mut output = vec![0.0; 100_000];
        let mut start = cycles.start;
        while start < cycles.end {
            let end = cycles.end.min((start / block_cycles + 1) * block_cycles);
            for &(cycle, action) in actions {
                if (start..end).contains(&cycle) {
                    apply(beeper, cycle, action);
                }
            }
            mixer.open_block(beeper.cycle_clock.time(end));
            beeper.write(mixer);
            let count = mixer.read(1.0, &mut output);
            frames.extend(output[..count].iter().step_by(2));
            start = end;
        }
        frames
    }

    /// Steps a counter tick by tick and writes its level at every cycle of a change.
    fn play_reference(actions: &[(u64, Action)], reload: u16, end: u64) -> Vec<f32> {
        let (mut reload, mut count, mut gate_open) = (reload, 0, false);
        let mut waiting_load = None;
        let mut waiting_reload = None;
        let mut changes = Vec::new();
        for cycle in 0..end {
            for &(_, action) in actions.iter().filter(|(at, _)| *at == cycle) {
                match action {
                    Action::Gate(enabled) => gate_open = enabled,
                    Action::Load(reload) => {
                        (waiting_load, waiting_reload) = (Some(reload), None);
                    }
                    Action::Reload(reload, boundary) => waiting_reload = Some((reload, boundary)),
                }
            }
            if cycle % CYCLES_PER_TICK == 0 {
                count = if count + 1 >= reload { 0 } else { count + 1 };
                if cycle == 0 {
                    count = 0;
                }
                if let Some(value) = waiting_load.take() {
                    (reload, count) = (value, 0);
                }
                if let Some((value, boundary)) = waiting_reload {
                    let falls = boundary == ReloadBoundary::HalfPeriod
                        && reload > 1
                        && count == reload.div_ceil(2);
                    if count == 0 || falls {
                        count = if falls { value.div_ceil(2) } else { 0 };
                        reload = value;
                        waiting_reload = None;
                    }
                }
            }
            let level = match (gate_open && reload > 1, count < reload.div_ceil(2)) {
                (false, _) => 0.0,
                (true, true) => 0.5,
                (true, false) => -0.5,
            };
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

    fn assert_close(output: &[f32], expected: &[f32]) {
        assert_eq!(output.len(), expected.len());
        for (frame, (output, expected)) in output.iter().zip(expected).enumerate() {
            let error = (output - expected).abs();
            assert!(error < 3e-6, "frame {frame}: {error}");
        }
    }

    #[test]
    fn every_edge_matches_a_stepped_counter_for_every_block_split() {
        let expected = play_reference(&SCENE, 0, SCENE_END);
        assert!(expected.iter().any(|sample| *sample < -0.49));
        for block_cycles in [SCENE_END, 39_936, 1_237, 4, 3] {
            let output = play(
                &mut beeper(BeeperKind::PitDriven),
                &mut StereoMixer::default(),
                &SCENE,
                block_cycles,
                0..SCENE_END,
            );
            assert_close(&output, &expected);
        }
    }

    #[test]
    fn deferred_counts_start_at_their_boundary_for_every_block_split() {
        const END: u64 = 60_000;
        // The first period starts at tick 0. The falling edge is at tick 500 and the period ends
        // at tick 999.
        let half_period = |cycle, reload| {
            let boundary = ReloadBoundary::HalfPeriod;
            (cycle, Action::Reload(reload, boundary))
        };
        let period = |cycle, reload| (cycle, Action::Reload(reload, ReloadBoundary::Period));
        let scenes: [&[(u64, Action)]; 11] = [
            &[half_period(1_000, 400)],
            &[half_period(1_999, 401)],
            &[half_period(2_000, 401)],
            &[half_period(2_001, 401)],
            &[half_period(3_996, 700)],
            &[period(1_000, 401)],
            &[period(2_001, 25)],
            &[half_period(1_000, 400), half_period(1_100, 2_001)],
            &[half_period(1_000, 400), (1_500, Action::Load(777))],
            &[half_period(1_000, 1), half_period(5_000, 333)],
            &[
                half_period(5, 30),
                half_period(9_001, 29),
                period(9_100, 801),
            ],
        ];
        for (scene, reloads) in scenes.iter().enumerate() {
            let mut actions = vec![(0, Action::Load(999)), (0, Action::Gate(true))];
            actions.extend_from_slice(reloads);
            let expected = play_reference(&actions, 0, END);
            for block_cycles in [END, 1_237, 4, 3] {
                let output = play(
                    &mut beeper(BeeperKind::PitDriven),
                    &mut StereoMixer::default(),
                    &actions,
                    block_cycles,
                    0..END,
                );
                assert_eq!(output.len(), expected.len());
                for (output, expected) in output.iter().zip(&expected) {
                    assert!((output - expected).abs() < 3e-6, "scene {scene}");
                }
            }
        }
    }

    #[test]
    fn fixed_oscillator_runs_free_and_ignores_the_counter() {
        let mut fixed = beeper(BeeperKind::Fixed { hz: 2_400 });
        assert_eq!(fixed.state().pit_reload, 832);
        let actions = [
            (100, Action::Load(40)),
            (20_001, Action::Gate(true)),
            (30_000, Action::Load(70)),
            (40_000, Action::Reload(50, ReloadBoundary::HalfPeriod)),
        ];
        let output = play(
            &mut fixed,
            &mut StereoMixer::default(),
            &actions,
            10_007,
            0..100_000,
        );
        assert_eq!(fixed.state().pit_reload, 832);
        assert_close(&output, &play_reference(&actions[1..2], 832, 100_000));
    }

    /// Opens the gate at `gate_cycle` with a long high part and returns the time of
    /// the edge in frames.
    fn gate_edge_frame(cycle_hertz: u32, pit_clock_hz: u32, gate_cycle: u64) -> f64 {
        const END_FRAME: u64 = 400;
        let cycle_clock = Clock::new(Rate::from_hertz(cycle_hertz));
        let mut beeper = Beeper::new(BeeperKind::PitDriven, cycle_clock, pit_clock_hz);
        let mut mixer = StereoMixer::default();
        beeper.set_pit_reload(u16::MAX, 0);
        beeper.set_buzzer_enabled(true, gate_cycle);
        let end = cycle_clock.ticks_before(Clock::new(Rate::from_hertz(48_000)).time(END_FRAME));
        mixer.open_block(cycle_clock.time(end));
        beeper.write(&mut mixer);
        let mut output = [0.0; 2 * END_FRAME as usize];
        let count = mixer.read(1.0, &mut output);
        let missing: f64 = output[..count]
            .iter()
            .step_by(2)
            .map(|sample| 1.0 - f64::from(*sample / BEEPER_LEVEL))
            .sum();
        missing - 0.5 - 47.0
    }

    #[test]
    fn gate_edges_have_the_exact_time_of_their_cycle() {
        for (cycle_hertz, pit_clock_hz) in [
            (66_000_000, 1_193_182),
            (20_000_000, 1_996_800),
            (16_000_000, 307_200),
        ] {
            for frame in [10.0, 33.3, 120.7] {
                let gate_cycle = (frame * f64::from(cycle_hertz) / 48_000.0) as u64;
                let expected = gate_cycle as f64 * 48_000.0 / f64::from(cycle_hertz);
                let error = gate_edge_frame(cycle_hertz, pit_clock_hz, gate_cycle) - expected;
                assert!(error.abs() < 1e-3, "{cycle_hertz} Hz: {error} frames");
            }
        }
    }

    /// Returns the settled output of a gated tone.
    fn settled_output(reload: u16) -> Vec<f32> {
        let actions = [(0, Action::Load(reload)), (0, Action::Gate(true))];
        let output = play(
            &mut beeper(BeeperKind::PitDriven),
            &mut StereoMixer::default(),
            &actions,
            39_936,
            0..200_000,
        );
        output[200..].to_vec()
    }

    #[test]
    fn inaudible_tones_keep_their_mean_level() {
        // 96 kHz is a reload of 20.8 ticks.
        for reload in 2..=71 {
            let mean = if reload % 2 == 0 {
                0.0
            } else {
                0.5 / f32::from(reload)
            };
            for sample in settled_output(reload) {
                assert!((sample - mean).abs() < 1e-5, "reload {reload}: {sample}");
            }
        }
    }

    #[test]
    fn reload_values_without_a_tone_are_silent() {
        for reload in [0, 1] {
            assert!(settled_output(reload).iter().all(|sample| *sample == 0.0));
        }
    }

    #[test]
    fn restored_beeper_continues_bit_identically() {
        const SPLIT: u64 = 100_003;
        let mut mixer = StereoMixer::default();
        let mut original = beeper(BeeperKind::PitDriven);
        let mut start = SCENE[..6].to_vec();
        start.push((SPLIT - 2, Action::Reload(555, ReloadBoundary::Period)));
        play(&mut original, &mut mixer, &start, 39_936, 0..SPLIT);
        assert!(original.state().waiting_reload.is_some());
        let waiting = [
            (SPLIT + 5, Action::Load(500)),
            (SPLIT + 900, Action::Gate(false)),
            (SPLIT + 1_301, Action::Gate(true)),
            (
                SPLIT + 1_400,
                Action::Reload(4_000, ReloadBoundary::HalfPeriod),
            ),
        ];
        for (cycle, action) in waiting {
            apply(&mut original, cycle, action);
        }

        let encoded = save_state::encode_runtime_state(&original.capture_state());
        let decoded = save_state::decode_runtime_state::<BeeperState>(&encoded, 1 << 16).unwrap();
        let mut restored = beeper(BeeperKind::PitDriven);
        restored.restore_state(decoded).unwrap();
        assert_eq!(restored.state(), original.state());
        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();

        let rest = &SCENE[6..];
        let expected = play(&mut original, &mut mixer, rest, 39_936, SPLIT..SCENE_END);
        let output = play(
            &mut restored,
            &mut restored_mixer,
            rest,
            39_936,
            SPLIT..SCENE_END,
        );
        assert_eq!(output, expected);
    }

    #[test]
    fn invalid_states_are_rejected() {
        let mut target = beeper(BeeperKind::PitDriven);
        let mut disordered = beeper(BeeperKind::PitDriven);
        disordered.set_buzzer_enabled(true, 20);
        disordered.set_buzzer_enabled(false, 10);
        assert!(target.restore_state(disordered.capture_state()).is_err());
        let mut state = target.capture_state();
        state.tone.start_tick = 1;
        assert!(target.restore_state(state).is_err());
    }

    #[test]
    fn blocks_make_no_allocation() {
        let mut mixer = StereoMixer::default();
        let mut beeper = beeper(BeeperKind::PitDriven);
        let mut output = [0.0; 480];
        let mut play_blocks = |beeper: &mut Beeper, blocks: std::ops::Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * 39_936;
                    for change in 0..500 {
                        let cycle = start + change * 79;
                        beeper.set_buzzer_enabled(change % 2 == 0, cycle);
                        beeper.set_pit_reload(20 + change as u16, cycle);
                        beeper.defer_pit_reload(30, ReloadBoundary::HalfPeriod, cycle);
                    }
                    mixer.open_block(CYCLE_CLOCK.time(start + 39_936));
                    beeper.write(&mut mixer);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut beeper, 0..20), 0);
        let state = beeper.capture_state();
        beeper.restore_state(state).unwrap();
        assert_eq!(play_blocks(&mut beeper, 20..40), 0);
    }
}
