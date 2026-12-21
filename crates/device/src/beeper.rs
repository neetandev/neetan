//! Beeper with a PIT channel and a gate.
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
//! The output of the counter follows the mode of the PIT channel:
//!
//! * Mode 0: low from the control word or a new count on, and high after the count. A closed gate
//!   stops the count.
//! * Mode 1: high, with a low pulse of the length of the count after a rising gate.
//! * Modes 2 and 3: a square wave with the shape of mode 3. The high part of an odd period is one
//!   tick longer than the low part. A closed gate holds the output high.
//! * Modes 4 and 5: high. The strobe of one tick is omitted.
//!
//! A control word sets the output at once: low in mode 0 and high in the other modes. A stream of
//! counts in mode 0 or 1 is sound with pulse width modulation.
//!
//! The counter changes its output at ticks of the PIT clock. Register writes and gates change it at
//! cycles of the CPU clock.
//!
//! The speaker gets the output of the counter only while the buzzer is enabled. The buzzer bit alone
//! drives the speaker while the output of the counter is high. A capacitor removes the mean level: a
//! tone swings around 0, and a level that is held decays to 0.

use std::{iter, mem};

use common::BeeperKind;
use step_synthesis::{Clock, LevelSource, Rate, StereoMixer};

/// Level of the high part of the square wave. The low part has the negative level.
const BEEPER_LEVEL: f32 = 0.5;

/// Highest tone frequency that is written as a square wave. A higher tone
/// has only its mean level in the output band.
const HIGHEST_SQUARE_WAVE_HERTZ: u32 = 96_000;

/// Step of the speaker between the low and the high output.
const SPEAKER_SWING: f32 = 2.0 * BEEPER_LEVEL;

/// Rate of the steps of a decaying level. The steps are above the output band.
const DECAY_STEP_HERTZ: u32 = 40_000;

/// Factor of one decay step. The time constant is 25.6 ms, a high pass at 6.2 Hz.
const DECAY_FACTOR: f32 = 1.0 - 1.0 / 1_024.0;

/// Magnitude below which a decaying level is 0.
const DECAY_END: f32 = 1e-5;

/// Lowest reload value with a tone.
const LOWEST_RELOAD: u32 = 2;

/// Changes that fit into the log without an allocation.
const RESERVED_EVENTS: usize = 2_048;

save_state::runtime_state! {
/// Authoritative beeper state.
#[derive(Debug, Clone, PartialEq)]
pub struct BeeperState {
    /// Whether the buzzer is enabled (PPI port C bit 3 inverted: 0 = sound on).
    pub buzzer_enabled: bool,
    /// Whether the gate of the PIT channel is open.
    pub counter_gate: bool,
    /// Period of the last count written to the PIT channel of the beeper in ticks. The value is 0
    /// before the first count.
    pub pit_reload: u32,
    /// Mode of the last control word.
    counter_mode: CounterMode,
    /// Changes after the last written block in time order.
    events: Vec<BeeperEvent>,
    /// Output of the counter at `next_tick`.
    output: CounterOutput,
    /// Tone of [`CounterOutput::Tone`].
    tone: Tone,
    /// Count that waits for its boundary in the tone.
    waiting_reload: Option<WaitingReload>,
    /// Count of the low pulse in the modes 0 and 1.
    pulse: Pulse,
    /// Gates at `next_tick`.
    gates: Gates,
    /// Level of the speaker at `next_tick` while its input has no tone.
    held_level: f32,
    /// Correction of the next decay step in level ticks. It holds the difference between the past
    /// level of the step and `held_level`.
    decay_correction: f32,
    /// First PIT tick that is not written.
    next_tick: u64,
    source: LevelSource,
}}

save_state::runtime_state! {
/// Gates between the counter clock and the speaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gates {
    /// Whether the speaker gets the output of the counter.
    buzzer: bool,
    /// Whether the counter runs.
    counter: bool,
}}

save_state::runtime_state_enum! {
/// Mode of the PIT counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CounterMode {
    /// Mode 0.
    TerminalCount = 0,
    /// Mode 1.
    OneShot = 1,
    /// Modes 2 and 3.
    Periodic = 2,
    /// Modes 4 and 5.
    Strobe = 3,
}}

impl CounterMode {
    /// Mode of a control word. The mode bits 6 and 7 select the modes 2 and 3.
    fn from_control_word(control_word: u8) -> Self {
        match (control_word >> 1) & 7 {
            0 => Self::TerminalCount,
            1 => Self::OneShot,
            4 | 5 => Self::Strobe,
            _ => Self::Periodic,
        }
    }
}

save_state::runtime_state_enum! {
/// Output of the PIT counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CounterOutput {
    /// The tone of the modes 2 and 3.
    Tone = 0,
    /// High until the next write or trigger.
    High = 1,
    /// Low until the next count.
    Low = 2,
    /// Low until the end of the pulse.
    Pulse = 3,
    /// Low with a pulse that is stopped by the gate.
    StoppedPulse = 4,
    /// High until the load tick of the pulse.
    Triggered = 5,
}}

save_state::runtime_state! {
/// Count of a low pulse in ticks of the PIT clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pulse {
    /// First tick that decreases the count. The tick before it loads the count.
    start_tick: u64,
    count: u32,
}}

impl Pulse {
    /// Creates a pulse with the load of `count` at `load_tick`.
    fn new(count: u32, load_tick: u64) -> Self {
        Self {
            start_tick: load_tick + 1,
            count,
        }
    }

    /// Tick that loads the count.
    fn load_tick(self) -> u64 {
        self.start_tick.saturating_sub(1)
    }

    /// Tick that decreases the count to 0.
    fn end_tick(self) -> u64 {
        self.load_tick().saturating_add(u64::from(self.count))
    }

    /// Returns the rest of the pulse from `tick` on. The tick is not after the end.
    fn stopped_at(self, tick: u64) -> Self {
        let elapsed = tick.saturating_sub(self.start_tick);
        Self {
            start_tick: self.start_tick.max(tick),
            count: self.count.saturating_sub(elapsed as u32),
        }
    }

    /// Returns the pulse that counts again from `tick` on.
    fn continued_at(self, tick: u64) -> Self {
        Self {
            start_tick: self.start_tick.max(tick),
            count: self.count,
        }
    }
}

save_state::runtime_state! {
/// One change of the gates or one write to the PIT channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BeeperEvent {
    cycle: u64,
    kind: EventKind,
    /// The mode after the change.
    mode: CounterMode,
    /// The last written count.
    reload: u32,
    /// Start of a new count in the running tone. Without it a new period starts at once.
    boundary: Option<ReloadBoundary>,
    /// The gates after the change.
    gates: Gates,
}}

save_state::runtime_state_enum! {
/// Kind of a [`BeeperEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Gates = 0,
    ControlWord = 1,
    FirstCountByte = 2,
    Count = 3,
}}

save_state::runtime_state! {
/// Count that starts at a boundary of the running tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitingReload {
    reload: u32,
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
    reload: u32,
    /// First tick of the high part or of the low part of a period.
    start_tick: u64,
    /// Whether the high part is at `start_tick`.
    starts_high: bool,
}}

impl Tone {
    /// Creates a tone with the start of its first period at `start_tick`.
    fn new(reload: u32, start_tick: u64) -> Self {
        Self {
            reload,
            start_tick,
            starts_high: true,
        }
    }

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
        BEEPER_LEVEL * (self.reload % 2) as f32 / self.reload as f32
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
    fn with_reload(self, reload: u32, tick: u64) -> Self {
        Self {
            reload,
            start_tick: tick,
            starts_high: self.reload < LOWEST_RELOAD || self.position(tick) < self.high_ticks(),
        }
    }
}

/// Input of the speaker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeakerInput {
    /// Low without a counter output.
    Off,
    Low,
    High,
    Tone,
}

impl SpeakerInput {
    /// Voltage of the input. A tone has its mean voltage.
    fn voltage(self) -> f32 {
        match self {
            Self::Off | Self::Low => 0.0,
            Self::High => SPEAKER_SWING,
            Self::Tone => BEEPER_LEVEL,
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
            BeeperKind::Fixed { hz } if hz > 0 => pit_clock_hz / hz,
            BeeperKind::Fixed { .. } | BeeperKind::PitDriven => 0,
        };
        Self {
            state: BeeperState {
                buzzer_enabled: false,
                counter_gate: true,
                pit_reload: reload,
                counter_mode: CounterMode::Periodic,
                events: Vec::with_capacity(RESERVED_EVENTS),
                output: CounterOutput::Tone,
                tone: Tone::new(reload, 0),
                waiting_reload: None,
                pulse: Pulse::new(0, 0),
                gates: Gates {
                    buzzer: false,
                    counter: true,
                },
                held_level: 0.0,
                decay_correction: 0.0,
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

    /// Enables or disables the buzzer at `cycle`.
    pub fn set_buzzer_enabled(&mut self, enabled: bool, cycle: u64) {
        self.set_gates(enabled, self.state.counter_gate, cycle);
    }

    /// Changes the buzzer and the gate of the PIT channel together at `cycle`. A rising gate
    /// starts a new period of the tone and the pulse of mode 1.
    pub fn set_gates(&mut self, buzzer_enabled: bool, counter_gate: bool, cycle: u64) {
        if (buzzer_enabled, counter_gate) != (self.state.buzzer_enabled, self.state.counter_gate) {
            self.state.buzzer_enabled = buzzer_enabled;
            self.state.counter_gate = counter_gate;
            self.log(cycle, EventKind::Gates, None);
        }
    }

    /// Writes a control word of the PIT channel with a new mode at `cycle`. The counter waits for
    /// a count.
    ///
    /// The rules of [`Self::set_pit_reload`] for [`BeeperKind::Fixed`] apply.
    pub fn write_control_word(&mut self, control_word: u8, cycle: u64) {
        match self.kind {
            BeeperKind::Fixed { .. } => {}
            BeeperKind::PitDriven => {
                self.state.counter_mode = CounterMode::from_control_word(control_word);
                self.log(cycle, EventKind::ControlWord, None);
            }
        }
    }

    /// Writes the first byte of a count with two bytes at `cycle`. It stops the count of mode 0.
    pub fn write_first_count_byte(&mut self, cycle: u64) {
        if self.state.counter_mode == CounterMode::TerminalCount {
            self.log(cycle, EventKind::FirstCountByte, None);
        }
    }

    /// Writes a complete count of `reload` ticks to the PIT counter at `cycle`. The tone starts a
    /// new period. A period below 2 ticks is silent. Mode 0 starts a low pulse, and mode 1 keeps
    /// the count for the next rising gate.
    ///
    /// On [`BeeperKind::Fixed`] machines (PC-9801 first/E/F/M) PIT ch1 is the
    /// memory-refresh generator and writes must not change the audible tone -
    /// this function is a no-op in that case.
    pub fn set_pit_reload(&mut self, reload: u32, cycle: u64) {
        self.load_counter(reload, None, cycle);
    }

    /// Writes a new count at `cycle` while the PIT counter runs. The count takes effect at the
    /// first `boundary` of the tone from this cycle on.
    ///
    /// The rules of [`Self::set_pit_reload`] for [`BeeperKind::Fixed`] apply.
    pub fn defer_pit_reload(&mut self, reload: u32, boundary: ReloadBoundary, cycle: u64) {
        self.load_counter(reload, Some(boundary), cycle);
    }

    fn load_counter(&mut self, reload: u32, boundary: Option<ReloadBoundary>, cycle: u64) {
        match self.kind {
            BeeperKind::Fixed { .. } => {}
            BeeperKind::PitDriven => {
                self.state.pit_reload = reload;
                self.log(cycle, EventKind::Count, boundary);
            }
        }
    }

    fn log(&mut self, cycle: u64, kind: EventKind, boundary: Option<ReloadBoundary>) {
        self.state.events.push(BeeperEvent {
            cycle,
            kind,
            mode: self.state.counter_mode,
            reload: self.state.pit_reload,
            boundary,
            gates: Gates {
                buzzer: self.state.buzzer_enabled,
                counter: self.state.counter_gate,
            },
        });
    }

    /// Writes the sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        let mut events = mem::take(&mut self.state.events);
        for event in events.drain(..) {
            let tick = self
                .pit_clock
                .ticks_before(self.cycle_clock.time(event.cycle));
            self.write_ticks(mixer, tick);
            self.change_input(tick, |state| state.apply(event, tick));
            if event.kind != EventKind::Count || event.mode != CounterMode::Periodic {
                // The tick before the cycle gives the level at the cycle.
                let level = self.level(tick.saturating_sub(1));
                self.state.source.set_clock(self.cycle_clock);
                self.write_changes(mixer, iter::once((event.cycle, level)));
            }
        }
        self.state.events = events;
        self.write_ticks(mixer, self.pit_clock.ticks_before(mixer.block_end()));
    }

    /// Writes the sound from the next tick up to `end_tick` and runs the counter.
    fn write_ticks(&mut self, mixer: &mut StereoMixer, end_tick: u64) {
        while let Some(tick) = self.state.output_change_tick()
            && tick < end_tick
        {
            self.write_wave(mixer, tick);
            self.change_input(tick, |state| state.change_output(tick));
        }
        self.write_wave(mixer, end_tick);
    }

    /// Writes the wave of the present count from the next tick up to `end_tick`.
    fn write_wave(&mut self, mixer: &mut StereoMixer, end_tick: u64) {
        let start_tick = self.state.next_tick;
        self.state.next_tick = end_tick.max(start_tick);
        self.state.source.set_clock(self.pit_clock);
        if self.speaker_input() != SpeakerInput::Tone {
            self.write_held_level(mixer, start_tick, end_tick);
        } else if self.has_square_wave() {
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

    /// Ticks of one decay step.
    fn decay_step_ticks(&self) -> u32 {
        (self.pit_clock_hz / DECAY_STEP_HERTZ).max(1)
    }

    /// Writes the held level from `start_tick` up to `end_tick` and lets it decay. A decay step is
    /// proportional to the mean level since the last step.
    fn write_held_level(&mut self, mixer: &mut StereoMixer, start_tick: u64, end_tick: u64) {
        let step_ticks = u64::from(self.decay_step_ticks());
        let correction_factor = (1.0 - DECAY_FACTOR) / step_ticks as f32;
        let mut level = self.state.held_level;
        let mut correction = self.state.decay_correction;
        let mut next_tick = start_tick;
        let changes = iter::from_fn(|| {
            if next_tick >= end_tick {
                return None;
            }
            let tick = next_tick;
            if tick.is_multiple_of(step_ticks) {
                level = level * DECAY_FACTOR - correction * correction_factor;
                correction = 0.0;
                if level.abs() < DECAY_END {
                    level = 0.0;
                }
            }
            next_tick = if level == 0.0 && correction == 0.0 {
                end_tick
            } else {
                (tick / step_ticks + 1) * step_ticks
            };
            Some((tick, level))
        });
        self.write_changes(mixer, changes);
        self.state.held_level = level;
        self.state.decay_correction = correction;
    }

    /// Applies `change` to the counter or to the gates at `tick` and adds the step of the speaker
    /// input to the held level.
    fn change_input(&mut self, tick: u64, change: impl FnOnce(&mut BeeperState)) {
        let previous = self.speaker_input();
        change(&mut self.state);
        let input = self.speaker_input();
        let step = input.voltage() - previous.voltage();
        match (previous, input) {
            (_, SpeakerInput::Tone) | (SpeakerInput::Tone, SpeakerInput::Off) => {
                self.state.held_level = 0.0;
                self.state.decay_correction = 0.0;
            }
            (SpeakerInput::Tone, SpeakerInput::Low | SpeakerInput::High) => {
                self.state.held_level = step;
            }
            (
                SpeakerInput::Off | SpeakerInput::Low | SpeakerInput::High,
                SpeakerInput::Off | SpeakerInput::Low | SpeakerInput::High,
            ) => {
                let step_ticks = u64::from(self.decay_step_ticks());
                let past_ticks = (tick + step_ticks - 1) % step_ticks + 1;
                self.state.decay_correction -= step * past_ticks as f32;
                self.state.held_level += step;
            }
        }
    }

    /// Input of the speaker at the next tick.
    fn speaker_input(&self) -> SpeakerInput {
        if !self.state.gates.buzzer {
            return SpeakerInput::Off;
        }
        match self.state.output {
            CounterOutput::Tone if !self.state.gates.counter => SpeakerInput::High,
            CounterOutput::Tone if self.state.tone.reload < LOWEST_RELOAD => SpeakerInput::Off,
            CounterOutput::Tone => SpeakerInput::Tone,
            CounterOutput::High | CounterOutput::Triggered => SpeakerInput::High,
            CounterOutput::Low | CounterOutput::Pulse | CounterOutput::StoppedPulse => {
                SpeakerInput::Low
            }
        }
    }

    fn write_changes(
        &mut self,
        mixer: &mut StereoMixer,
        changes: impl IntoIterator<Item = (u64, f32)>,
    ) {
        self.state.source.write_mono(mixer, [1.0; 2], changes);
    }

    /// Whether the tone is written as a square wave. Otherwise its level is constant.
    fn has_square_wave(&self) -> bool {
        u64::from(self.state.tone.reload) * u64::from(HIGHEST_SQUARE_WAVE_HERTZ)
            >= u64::from(self.pit_clock_hz)
    }

    /// Output level from `tick` on.
    fn level(&self, tick: u64) -> f32 {
        let tone = self.state.tone;
        if self.speaker_input() != SpeakerInput::Tone {
            self.state.held_level
        } else if self.has_square_wave() {
            tone.level(tick)
        } else {
            tone.mean_level()
        }
    }
}

impl BeeperState {
    /// Applies `event`. The counter gets it at `tick`, the first tick from its cycle on.
    fn apply(&mut self, event: BeeperEvent, tick: u64) {
        let opens = event.gates.counter && !self.gates.counter;
        let closes = !event.gates.counter && self.gates.counter;
        self.gates = event.gates;
        match event.kind {
            EventKind::Gates if opens => self.open_counter_gate(event, tick),
            EventKind::Gates if closes && self.output == CounterOutput::Pulse => {
                if event.mode == CounterMode::TerminalCount {
                    self.pulse = self.pulse.stopped_at(tick);
                    self.output = CounterOutput::StoppedPulse;
                }
            }
            EventKind::Gates => {}
            EventKind::ControlWord => {
                self.waiting_reload = None;
                self.output = match event.mode {
                    CounterMode::TerminalCount => CounterOutput::Low,
                    CounterMode::OneShot | CounterMode::Periodic | CounterMode::Strobe => {
                        CounterOutput::High
                    }
                };
            }
            EventKind::FirstCountByte => self.output = CounterOutput::Low,
            EventKind::Count => self.load_count(event, tick),
        }
    }

    /// Opens the gate of the counter at `tick`.
    fn open_counter_gate(&mut self, event: BeeperEvent, tick: u64) {
        match (event.mode, self.output) {
            (CounterMode::TerminalCount, CounterOutput::StoppedPulse) => {
                self.pulse = self.pulse.continued_at(tick);
                self.output = CounterOutput::Pulse;
            }
            (CounterMode::OneShot, output) if event.reload > 0 => {
                self.pulse = Pulse::new(event.reload, tick);
                if output != CounterOutput::Pulse {
                    self.output = CounterOutput::Triggered;
                }
            }
            (CounterMode::Periodic, CounterOutput::Tone) => {
                let reload = match self.waiting_reload.take() {
                    Some(waiting) => waiting.reload,
                    None => self.tone.reload,
                };
                self.tone = Tone::new(reload, tick);
            }
            _ => {}
        }
    }

    /// Loads a complete count at `tick`.
    fn load_count(&mut self, event: BeeperEvent, tick: u64) {
        let reload = event.reload;
        match (event.mode, event.boundary) {
            (CounterMode::TerminalCount, _) => {
                self.pulse = Pulse::new(reload, tick);
                self.output = if self.gates.counter {
                    CounterOutput::Pulse
                } else {
                    CounterOutput::StoppedPulse
                };
            }
            (CounterMode::Periodic, Some(boundary)) if self.output == CounterOutput::Tone => {
                self.waiting_reload = Some(WaitingReload { reload, boundary });
            }
            (CounterMode::Periodic, _) => {
                self.waiting_reload = None;
                self.tone = Tone::new(reload, tick);
                self.output = CounterOutput::Tone;
            }
            (CounterMode::OneShot | CounterMode::Strobe, _) => {}
        }
    }

    /// Next tick with a change that the counter makes without a write.
    fn output_change_tick(&self) -> Option<u64> {
        let tick = match self.output {
            CounterOutput::Tone => {
                let boundary = self.waiting_reload?.boundary;
                self.tone.boundary_tick(self.next_tick, boundary)
            }
            CounterOutput::Triggered => self.pulse.load_tick(),
            CounterOutput::Pulse => self.pulse.end_tick(),
            CounterOutput::High | CounterOutput::Low | CounterOutput::StoppedPulse => return None,
        };
        Some(tick.max(self.next_tick))
    }

    /// Makes the change of [`Self::output_change_tick`] at `tick`.
    fn change_output(&mut self, tick: u64) {
        match self.output {
            CounterOutput::Tone => {
                if let Some(waiting) = self.waiting_reload.take() {
                    self.tone = self.tone.with_reload(waiting.reload, tick);
                }
            }
            CounterOutput::Triggered => self.output = CounterOutput::Pulse,
            CounterOutput::Pulse => self.output = CounterOutput::High,
            CounterOutput::High | CounterOutput::Low | CounterOutput::StoppedPulse => {}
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
        /// The buzzer and the gate of the counter.
        Gates(bool, bool),
        Load(u32),
        Reload(u32, ReloadBoundary),
        /// Control word with a mode.
        Mode(u8),
        FirstByte,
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
            Action::Gates(enabled, counter_gate) => {
                beeper.set_gates(enabled, counter_gate, cycle);
            }
            Action::Load(reload) => beeper.set_pit_reload(reload, cycle),
            Action::Reload(reload, boundary) => beeper.defer_pit_reload(reload, boundary, cycle),
            Action::Mode(mode) => beeper.write_control_word(mode << 1, cycle),
            Action::FirstByte => beeper.write_first_count_byte(cycle),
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
    fn play_reference(actions: &[(u64, Action)], reload: u32, end: u64) -> Vec<f32> {
        const DECAY_TICKS: u64 = 49;
        let (mut mode, mut has_tone) = (3, true);
        let (mut reload, mut count) = (reload, 0);
        let (mut gate_open, mut counter_gate) = (false, true);
        let mut waiting_load = None;
        let mut waiting_reload = None;
        // Output of the counter without a tone, with the count of the one shot and its latch.
        let (mut output, mut latch) = (true, 0);
        let (mut waiting_shot, mut shot) = (None, None);
        // Voltage of the capacitor and sum of the speaker input since its last step.
        let (mut charge, mut input_sum) = (0.0f64, 0.0);
        let mut previous_input = Some(0.0);
        let mut changes = Vec::new();
        for cycle in 0..end {
            let tick = cycle.div_ceil(CYCLES_PER_TICK);
            for &(_, action) in actions.iter().filter(|(at, _)| *at == cycle) {
                match action {
                    Action::Gate(enabled) => gate_open = enabled,
                    Action::Gates(enabled, gate) => {
                        if gate && !counter_gate {
                            if mode == 1 {
                                waiting_shot = Some(latch);
                            } else if has_tone {
                                let waiting = waiting_reload.take().map(|(reload, _)| reload);
                                waiting_load = waiting_load.or(waiting).or(Some(reload));
                            }
                        }
                        (gate_open, counter_gate) = (enabled, gate);
                    }
                    Action::Mode(new_mode) => {
                        (mode, has_tone, output) = (new_mode, false, new_mode != 0);
                        (waiting_load, waiting_reload) = (None, None);
                        (waiting_shot, shot) = (None, None);
                    }
                    Action::FirstByte if mode == 0 => {
                        (output, waiting_shot, shot) = (false, None, None);
                    }
                    Action::FirstByte => {}
                    Action::Load(reload) | Action::Reload(reload, _) if mode == 0 => {
                        (output, waiting_shot, shot) = (false, Some(reload), None);
                    }
                    Action::Load(reload) | Action::Reload(reload, _) if mode == 1 => latch = reload,
                    Action::Load(_) | Action::Reload(..) if mode > 3 => {}
                    Action::Reload(reload, boundary) if has_tone => {
                        waiting_reload = Some((reload, boundary));
                    }
                    Action::Load(reload) | Action::Reload(reload, _) => {
                        (waiting_load, waiting_reload) = (Some(reload), None);
                    }
                }
            }
            if cycle % CYCLES_PER_TICK == 0 {
                count = if count + 1 >= reload { 0 } else { count + 1 };
                if cycle == 0 {
                    count = 0;
                }
                if let Some(value) = waiting_load.take() {
                    (reload, count, has_tone) = (value, 0, true);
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
                if let Some(value) = waiting_shot.take() {
                    (shot, output) = (Some(value), false);
                } else if let Some(value) = shot
                    && (mode == 1 || counter_gate)
                {
                    shot = (value > 1).then_some(value - 1);
                    output = shot.is_none();
                }
            }
            let is_off = !gate_open || (has_tone && counter_gate && reload < 2);
            let input = if is_off {
                Some(0.0)
            } else if has_tone {
                (!counter_gate).then_some(1.0)
            } else {
                Some(f64::from(output))
            };
            match (previous_input, input) {
                (_, None) => charge = 0.5,
                (None, Some(input)) => {
                    charge = if is_off { 0.0 } else { charge };
                    let past_ticks = (tick + DECAY_TICKS - 1) % DECAY_TICKS + 1;
                    input_sum = input * past_ticks as f64;
                }
                (Some(_), Some(_)) => {}
            }
            previous_input = input;
            if cycle % CYCLES_PER_TICK == 0 {
                if tick % DECAY_TICKS == 0 && input.is_some() {
                    charge += (input_sum / DECAY_TICKS as f64 - charge) / 1_024.0;
                    input_sum = 0.0;
                }
                input_sum += input.unwrap_or(0.0);
            }
            let high = f64::from(count < reload.div_ceil(2));
            let level = (input.unwrap_or(high) - charge) as f32;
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
    fn closed_counter_gate_connects_the_buzzer_bit_for_every_block_split() {
        let scene = [
            (0, Action::Load(1_500)),
            (1_001, Action::Gates(true, false)),
            (5_002, Action::Gates(false, false)),
            (9_003, Action::Gates(true, false)),
            (20_000, Action::Gates(false, true)),
            (30_001, Action::Gates(true, true)),
            (80_002, Action::Gates(true, false)),
            (85_000, Action::Load(700)),
            (120_000, Action::Gates(true, true)),
            (150_003, Action::Gates(false, false)),
            (170_000, Action::Gates(true, false)),
            (180_000, Action::Load(0)),
            (190_000, Action::Gates(true, true)),
            (200_001, Action::Load(1_600)),
            (210_002, Action::Gates(false, false)),
            (210_100, Action::Gates(true, true)),
            (215_001, Action::Reload(900, ReloadBoundary::Period)),
            (215_010, Action::Gates(true, false)),
            (215_100, Action::Gates(true, true)),
        ];
        let expected = play_reference(&scene, 0, SCENE_END);
        for block_cycles in [SCENE_END, 39_936, 1_237, 4, 3] {
            let output = play(
                &mut beeper(BeeperKind::PitDriven),
                &mut StereoMixer::default(),
                &scene,
                block_cycles,
                0..SCENE_END,
            );
            assert_eq!(output.len(), expected.len());
            for (output, expected) in output.iter().zip(&expected) {
                assert!((output - expected).abs() < 2e-5);
            }
        }
    }

    /// Compares `scene` with the stepped counter for every block split.
    fn assert_scene_matches(name: &str, scene: &[(u64, Action)], end: u64) {
        let expected = play_reference(scene, 0, end);
        assert!(expected.iter().any(|sample| sample.abs() > 0.1), "{name}");
        for block_cycles in [end, 39_936, 1_237, 4, 3] {
            let output = play(
                &mut beeper(BeeperKind::PitDriven),
                &mut StereoMixer::default(),
                scene,
                block_cycles,
                0..end,
            );
            assert_eq!(output.len(), expected.len());
            for (frame, (output, expected)) in output.iter().zip(&expected).enumerate() {
                let error = (output - expected).abs();
                assert!(error < 3e-5, "{name}, frame {frame}: {error}");
            }
        }
    }

    #[test]
    fn terminal_count_matches_a_stepped_counter_for_every_block_split() {
        let scene = [
            (0, Action::Gate(true)),
            (1_001, Action::Mode(0)),
            (5_000, Action::Load(1_000)),
            // The count ends at the tick of the next count and one tick before it.
            (20_000, Action::Load(100)),
            (20_400, Action::Load(100)),
            (20_804, Action::Load(1)),
            (30_002, Action::Load(3_000)),
            (35_000, Action::FirstByte),
            (45_003, Action::Load(500)),
            (45_402, Action::Gates(true, false)),
            (50_001, Action::Gates(true, true)),
            // The gate closes before the load tick, and it opens after a new count.
            (60_001, Action::Load(700)),
            (60_002, Action::Gates(true, false)),
            (60_003, Action::Gates(true, true)),
            (70_001, Action::Gates(true, false)),
            (70_100, Action::Load(300)),
            (75_000, Action::Gates(true, true)),
            (90_000, Action::Load(5_000)),
            (95_000, Action::Gates(false, true)),
            (100_000, Action::Gates(true, true)),
            (130_000, Action::Load(5_000)),
            (135_000, Action::Mode(0)),
            (160_000, Action::Load(65_536)),
        ];
        assert_scene_matches("mode 0", &scene, 500_000);
    }

    #[test]
    fn one_shot_matches_a_stepped_counter_for_every_block_split() {
        let trigger = |cycle| {
            [
                (cycle, Action::Gates(true, false)),
                (cycle + 1, Action::Gates(true, true)),
            ]
        };
        let mut scene = vec![
            (0, Action::Gates(true, false)),
            (1_001, Action::Mode(1)),
            (2_000, Action::Load(1_000)),
        ];
        scene.extend(trigger(9_002));
        // The new count waits for the next trigger.
        scene.push((9_500, Action::Load(200)));
        scene.extend(trigger(20_000));
        // A trigger during the pulse starts it again.
        scene.extend(trigger(20_401));
        // The closed gate keeps the count running.
        scene.push((30_000, Action::Load(2_000)));
        scene.extend(trigger(31_000));
        scene.push((32_000, Action::Gates(true, false)));
        scene.push((50_000, Action::Mode(1)));
        assert_scene_matches("mode 1", &scene, 100_000);
    }

    #[test]
    fn control_word_sets_the_output_at_once() {
        for mode in 0..=5 {
            let scene = [
                (0, Action::Load(999)),
                (0, Action::Gate(true)),
                (50_002, Action::Mode(mode)),
                (150_001, Action::Load(777)),
                (200_001, Action::Mode(mode)),
                (250_003, Action::Reload(1_400, ReloadBoundary::HalfPeriod)),
                (300_002, Action::Mode(3)),
                (300_005, Action::Load(600)),
            ];
            assert_scene_matches(&format!("mode {mode}"), &scene, SCENE_END);
        }
    }

    /// Counts of a sine wave with 16000 counts a second and the control word before them.
    fn pulse_width_stream(cycles: std::ops::Range<u64>) -> Vec<(u64, Action)> {
        const COUNT_CYCLES: u64 = 499;
        let mut actions = vec![
            (cycles.start, Action::Mode(0)),
            (cycles.start, Action::Gate(true)),
        ];
        for cycle in cycles.step_by(COUNT_CYCLES as usize) {
            let sine = (cycle as f64 * std::f64::consts::TAU / 18_000.0).sin();
            actions.push((cycle, Action::Load((62.0 + 50.0 * sine) as u32)));
        }
        actions
    }

    #[test]
    fn pulse_width_stream_matches_a_stepped_counter_for_every_block_split() {
        assert_scene_matches("stream", &pulse_width_stream(1_001..500_000), 500_000);
    }

    #[test]
    fn restored_beeper_continues_a_pulse_width_stream_bit_identically() {
        const END: u64 = 400_000;
        const COUNT_CYCLES: u64 = 499;
        let stream = pulse_width_stream(0..END);
        // The splits are at different places of a pulse. One count waits in the log.
        for split in [200_000, 200_077, 200_400] {
            let mut mixer = StereoMixer::default();
            let mut original = beeper(BeeperKind::PitDriven);
            play(&mut original, &mut mixer, &stream, 39_936, 0..split);
            let waiting = split.div_ceil(COUNT_CYCLES) * COUNT_CYCLES;
            apply(&mut original, waiting, Action::Load(90));

            let encoded = save_state::encode_runtime_state(&original.capture_state());
            let decoded =
                save_state::decode_runtime_state::<BeeperState>(&encoded, 1 << 16).unwrap();
            let mut restored = beeper(BeeperKind::PitDriven);
            restored.restore_state(decoded).unwrap();
            assert_eq!(restored.state(), original.state());
            let mut restored_mixer = StereoMixer::default();
            restored_mixer.restore_state(mixer.capture_state()).unwrap();

            let rest: Vec<_> = stream
                .iter()
                .copied()
                .filter(|(cycle, _)| *cycle > waiting)
                .collect();
            let expected = play(&mut original, &mut mixer, &rest, 39_936, split..END);
            let output = play(
                &mut restored,
                &mut restored_mixer,
                &rest,
                39_936,
                split..END,
            );
            assert!(output.iter().any(|sample| sample.abs() > 0.1));
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn toggled_buzzer_bit_has_the_level_of_a_tone() {
        const HALF_PERIOD_CYCLES: u64 = 4_000;
        const END: u64 = 4_000_000;
        let toggles: Vec<_> = (0..END / HALF_PERIOD_CYCLES)
            .map(|half| {
                (
                    half * HALF_PERIOD_CYCLES,
                    Action::Gates(half % 2 == 0, false),
                )
            })
            .collect();
        let tone = [(0, Action::Load(2_000)), (0, Action::Gate(true))];
        let [direct, tone] = [&toggles[..], &tone[..]].map(|actions| {
            play(
                &mut beeper(BeeperKind::PitDriven),
                &mut StereoMixer::default(),
                actions,
                39_936,
                0..END,
            )
        });
        for (direct, tone) in direct.iter().zip(&tone).skip(20_000) {
            assert!((direct - tone).abs() < 0.03, "{direct} {tone}");
        }
    }

    #[test]
    fn held_buzzer_bit_decays_to_silence() {
        const END: u64 = 4_000_000;
        let actions = [
            (0, Action::Load(2_000)),
            (0, Action::Gate(true)),
            (100_000, Action::Gates(true, false)),
        ];
        let mut beeper = beeper(BeeperKind::PitDriven);
        let output = play(
            &mut beeper,
            &mut StereoMixer::default(),
            &actions,
            39_936,
            0..END,
        );
        assert!(output.iter().all(|sample| sample.abs() < 0.6));
        assert_eq!(beeper.state().held_level, 0.0);
        assert!(output[20_000..].iter().all(|sample| *sample == 0.0));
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
        beeper.set_pit_reload(65_536, 0);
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
    fn settled_output(reload: u32) -> Vec<f32> {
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
                0.5 / reload as f32
            };
            for sample in settled_output(reload) {
                assert!((sample - mean).abs() < 1e-5, "reload {reload}: {sample}");
            }
        }
    }

    #[test]
    fn longest_period_has_two_equal_parts() {
        let actions = [(0, Action::Load(65_536)), (0, Action::Gate(true))];
        let output = play(
            &mut beeper(BeeperKind::PitDriven),
            &mut StereoMixer::default(),
            &actions,
            39_936,
            0..SCENE_END,
        );
        assert_close(&output, &play_reference(&actions, 0, SCENE_END));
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
            (SPLIT + 9_000, Action::Gates(true, false)),
            (SPLIT + 15_000, Action::Gates(true, true)),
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
                        beeper.write_control_word((change as u8 % 6) << 1, cycle);
                        beeper.set_buzzer_enabled(change % 2 == 0, cycle);
                        beeper.set_pit_reload(20 + change as u32, cycle);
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
