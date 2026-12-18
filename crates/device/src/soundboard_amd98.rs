//! System Sacom AMD-98 (AMUSEMENT BOARD) sound board.
//!
//! The board combines:
//! - Three AY-3-8910 PSGs. The CPU reaches the first two through ports. The
//!   third one hangs on the parallel ports of the other two.
//! - A volume stage for the whole board, driven by port A of the third PSG.
//! - Four drum resonators, triggered by port B of the third PSG.
//! - An 8253 timer whose counter 2 raises the interrupt of the board.
//!
//! # Drum voices
//!
//! The drum voices were derived as educated guesses from photos of the board:
//! - The frequencies and decay times were calculated from the resistor and
//!   capacitor values that were readable in the photos. The circuit itself was
//!   inferred, since the traces could not be followed.
//! - The high tom was the least certain. The marking of its capacitor C1 was
//!   unreadable and its value of 18 nF was assumed.
//! - The assignment of the trigger bits to the drums and the relative loudness
//!   were taken from NP21W. No measurement of a real board confirmed them.

use std::f64::consts::TAU;

use crate::{
    i8253_pit::{I8253Pit, I8253PitState, PIT_CTRL_RL, WriteResult},
    psg::{Ay38910, CHANNEL_PEAK, PsgState},
};

save_state::runtime_state_enum! {
/// Timers exposed by the AMD-98 board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundboardAmd98Timer {
    /// Counter 2 of the 8253.
    Timer = 0,
}}

/// Input clock of the three PSGs.
const PSG_CLOCK_HZ: u32 = 2_000_000;

/// Input clock of timer counter 2.
const TIMER_CLOCK_HZ: u32 = 2_000_000;

/// Interrupt line in the factory setting: INT6.
const DEFAULT_IRQ_LINE: u8 = 13;

/// Board ID in the factory setting: ports from D8h and INT6.
const BOARD_ID: u8 = 0x18;

/// Value of a joystick port without a joystick.
const JOYSTICK_IDLE: u8 = 0xFF;

/// Level of parallel port pins in input mode. The chip pulls them up.
const PORT_PULL_UP: u8 = 0xFF;

/// Value on the data bus when no chip answers.
const OPEN_BUS: u8 = 0xFF;

/// Number of PSGs on the board.
const PSG_COUNT: usize = 3;
/// Index of the third PSG.
const THIRD_PSG: usize = 2;

/// Register that holds the tone and noise enables and the port directions.
const REGISTER_MIXER: u8 = 0x07;
/// Amplitude register of channel A.
const REGISTER_AMPLITUDE_A: u8 = 0x08;
/// Amplitude register of channel C.
const REGISTER_AMPLITUDE_C: u8 = 0x0A;
/// Register of parallel port A.
const REGISTER_PORT_A: u8 = 0x0E;
/// Register of parallel port B.
const REGISTER_PORT_B: u8 = 0x0F;
/// Upper address bits that an AY-3-8910 compares with zero.
const ADDRESS_SELECT_MASK: u8 = 0xF0;
/// First noise enable bit of the mixer register. Zero enables the noise.
const MIXER_NOISE_SHIFT: u8 = 3;
/// Fixed level and envelope bits of an amplitude register.
const AMPLITUDE_MASK: u8 = 0x1F;

/// BDIR control line of the third PSG.
const CONTROL_BDIR: u8 = 0x01;
/// BC1 control line of the third PSG.
const CONTROL_BC1: u8 = 0x02;
/// Mask of the address lines A8 and A9 of the third PSG.
const CONTROL_ADDRESS_MASK: u8 = 0xC0;
/// Address lines that select the third PSG: A8 is one and A9 is zero.
const CONTROL_ADDRESS_SELECT: u8 = 0x40;

/// Trigger bits of the drum port that drive a resonator.
const DRUM_TRIGGER_MASK: u8 = 0x0F;
/// Number of drum resonators.
const DRUM_COUNT: usize = 4;
/// Sounding time of a drum, in decay time constants (104 dB of decay).
const DRUM_LENGTH_TIME_CONSTANTS: f64 = 12.0;
/// Rounding margin for the energy of a restored drum.
const DRUM_ENERGY_TOLERANCE: f64 = 1.0E-6;

/// Full volume of the volume stage.
const VOLUME_MAXIMUM: f32 = 255.0;

/// Output level of one PSG channel at full volume. It equals the level of one
/// SSG channel of the PC-9801-26K.
const CHANNEL_OUTPUT_PEAK: f32 = 1.0 / 6.0;
/// Factor from a PSG channel level to the output.
const PSG_SCALE: f32 = CHANNEL_OUTPUT_PEAK / CHANNEL_PEAK;
/// Share of channel B on each side. Both sides together carry the power of one
/// full channel.
const CENTER_LEVEL: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// Peak of a square wave channel in the units of the drum amplitudes.
const DRUM_REFERENCE_PEAK: f64 = 3072.0;
/// Factor from a drum amplitude to the output. A PSG channel swings by half of
/// its peak level around its center.
const DRUM_SCALE: f64 = CHANNEL_OUTPUT_PEAK as f64 / 2.0 / DRUM_REFERENCE_PEAK;

/// Bits of a timer control word that select the counter.
const TIMER_SELECT_SHIFT: u8 = 6;
/// Longest delay of a due timer in a captured state, in seconds. Events wait for
/// the end of the running instruction only.
const TIMER_MAXIMUM_DELAY_SECONDS: u64 = 1;
/// Counter that drives the interrupt.
const TIMER_COUNTER: usize = 2;
/// Mode bits of a control word that are both set in the modes 6 and 7, the
/// aliases of the modes 2 and 3.
const TIMER_MODE_ALIAS_MASK: u8 = 0x0C;
/// Top mode bit of a control word.
const TIMER_MODE_TOP_BIT: u8 = 0x08;

/// Action the bus must process after a board operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundboardAmd98Action {
    /// Schedule the timer to expire at the given CPU cycle.
    ScheduleTimer {
        /// Timer event kind.
        kind: SoundboardAmd98Timer,
        /// Absolute CPU cycle when the timer expires.
        fire_cycle: u64,
    },
    /// Cancel the previously scheduled timer.
    CancelTimer {
        /// Timer event kind.
        kind: SoundboardAmd98Timer,
    },
    /// Assert an IRQ line on the PIC.
    AssertIrq {
        /// IRQ line number.
        irq: u8,
    },
    /// Deassert an IRQ line on the PIC.
    DeassertIrq {
        /// IRQ line number.
        irq: u8,
    },
}

impl save_state::StateEncode for SoundboardAmd98Action {
    fn encode_state(&self, output: &mut Vec<u8>) {
        match self {
            Self::ScheduleTimer { kind, fire_cycle } => {
                save_state::StateEncode::encode_state(&0u8, output);
                save_state::StateEncode::encode_state(kind, output);
                save_state::StateEncode::encode_state(fire_cycle, output);
            }
            Self::CancelTimer { kind } => {
                save_state::StateEncode::encode_state(&1u8, output);
                save_state::StateEncode::encode_state(kind, output);
            }
            Self::AssertIrq { irq } => {
                save_state::StateEncode::encode_state(&2u8, output);
                save_state::StateEncode::encode_state(irq, output);
            }
            Self::DeassertIrq { irq } => {
                save_state::StateEncode::encode_state(&3u8, output);
                save_state::StateEncode::encode_state(irq, output);
            }
        }
    }
}

impl save_state::StateDecode for SoundboardAmd98Action {
    fn decode_state(
        decoder: &mut save_state::StateDecoder<'_>,
    ) -> Result<Self, save_state::StateDecodeError> {
        match <u8 as save_state::StateDecode>::decode_state(decoder)? {
            0 => Ok(Self::ScheduleTimer {
                kind: save_state::StateDecode::decode_state(decoder)?,
                fire_cycle: save_state::StateDecode::decode_state(decoder)?,
            }),
            1 => Ok(Self::CancelTimer {
                kind: save_state::StateDecode::decode_state(decoder)?,
            }),
            2 => Ok(Self::AssertIrq {
                irq: save_state::StateDecode::decode_state(decoder)?,
            }),
            3 => Ok(Self::DeassertIrq {
                irq: save_state::StateDecode::decode_state(decoder)?,
            }),
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

/// PSG that the CPU reaches through its own address and data port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundboardAmd98Psg {
    /// PSG 1: address port D8h, data port DAh.
    First = 0,
    /// PSG 2: address port D9h, data port DBh.
    Second = 1,
}

save_state::runtime_state_enum! {
/// Bus cycle that the control lines of the third PSG select.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThirdPsgBusCycle {
    /// The chip ignores its data bus.
    Inactive = 0,
    /// The chip takes the register address from its data bus.
    LatchAddress = 1,
    /// The chip writes its data bus to the selected register.
    WriteData = 2,
}}

impl ThirdPsgBusCycle {
    /// Decodes the control lines on port B of PSG 2.
    fn from_control_lines(lines: u8) -> Self {
        if lines & CONTROL_BDIR == 0 {
            Self::Inactive
        } else if lines & CONTROL_BC1 != 0 {
            Self::LatchAddress
        } else {
            Self::WriteData
        }
    }
}

save_state::runtime_state! {
/// Bus, timer and interrupt state of the AMD-98 board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundboardAmd98State {
    /// Whether the last address latched by each PSG selects that chip.
    pub psg_selected: [bool; PSG_COUNT],
    /// Bus cycle in progress on the third PSG.
    pub third_psg_bus_cycle: ThirdPsgBusCycle,
    /// Last value on the data bus of the third PSG.
    pub third_psg_data: u8,
    /// Whether the volume register was written since power-on.
    pub volume_written: bool,
    /// Whether the mixer register of the third PSG was written since power-on.
    pub third_psg_mixer_written: bool,
    /// Count register of the timer. The counter loads it as a whole.
    pub timer_count_register: u16,
    /// CPU cycle at which the running count ends.
    pub timer_fire_cycle: Option<u64>,
    /// Fraction of a CPU cycle carried into the next count, in units of one
    /// CPU cycle divided by the timer clock frequency.
    pub timer_cycle_remainder: u64,
    /// IRQ line on the PIC.
    pub irq_line: u8,
    /// Whether the IRQ output is currently asserted.
    pub irq_asserted: bool,
}}

save_state::runtime_state! {
/// Oscillation of one drum resonator.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct DrumState {
    current: f64,
    next: f64,
    remaining_samples: u32,
}}

save_state::runtime_state! {
/// Complete AMD-98 synthesis, timer and pending-action state.
#[derive(Debug, Clone)]
pub struct SoundboardAmd98RuntimeState {
    board: SoundboardAmd98State,
    timer: I8253PitState,
    psgs: [PsgState; PSG_COUNT],
    drums: [DrumState; DRUM_COUNT],
    pending_samples: Vec<[f32; 2]>,
    cpu_clock_hz: u32,
    sample_rate: u32,
    pending_actions: Vec<SoundboardAmd98Action>,
}}

/// Sound of one drum resonator: a decaying sine wave.
struct DrumVoice {
    frequency_hz: f64,
    time_constant_seconds: f64,
    amplitude: f64,
}

/// The drums in the order of their trigger bits: bass drum, low tom, high tom and
/// snare drum. All values were derived as educated guesses from photos of the
/// board, see the module documentation.
const DRUM_VOICES: [DrumVoice; DRUM_COUNT] = [
    DrumVoice {
        frequency_hz: 50.3,
        time_constant_seconds: 0.1,
        amplitude: 24_000.0,
    },
    DrumVoice {
        frequency_hz: 172.5,
        time_constant_seconds: 0.0385,
        amplitude: 6_400.0,
    },
    DrumVoice {
        frequency_hz: 206.0,
        time_constant_seconds: 0.039,
        amplitude: 9_600.0,
    },
    DrumVoice {
        frequency_hz: 172.5,
        time_constant_seconds: 0.0385,
        amplitude: 12_000.0,
    },
];

/// Coefficients of the two-pole recursion that generates one drum.
#[derive(Debug, Clone, Copy)]
struct DrumRecursion {
    current_factor: f64,
    previous_factor: f64,
    first_sample: f64,
    length_samples: u32,
}

impl DrumRecursion {
    /// Derives the recursion of a drum for the given sample rate.
    fn new(voice: &DrumVoice, sample_rate: u32) -> Self {
        let sample_rate = f64::from(sample_rate);
        let angle = TAU * voice.frequency_hz / sample_rate;
        let decay = (-1.0 / (voice.time_constant_seconds * sample_rate)).exp();
        Self {
            current_factor: 2.0 * decay * angle.cos(),
            previous_factor: -decay * decay,
            first_sample: voice.amplitude * DRUM_SCALE * decay * angle.sin(),
            length_samples: (DRUM_LENGTH_TIME_CONSTANTS * voice.time_constant_seconds * sample_rate)
                as u32,
        }
    }

    /// Returns the state of a resonator at the start of its oscillation.
    fn trigger(&self) -> DrumState {
        DrumState {
            current: 0.0,
            next: self.first_sample,
            remaining_samples: self.length_samples,
        }
    }

    /// Returns whether a triggered resonator can have the given state. The energy of
    /// the oscillation is highest at the trigger and only falls afterward.
    fn can_reach(&self, state: &DrumState) -> bool {
        let energy = state.next * state.next
            - self.current_factor * state.next * state.current
            - self.previous_factor * state.current * state.current;
        let trigger_energy = self.first_sample * self.first_sample;
        state.remaining_samples <= self.length_samples
            && energy <= trigger_energy * (1.0 + DRUM_ENERGY_TOLERANCE)
    }

    /// Returns the current sample and advances the oscillation.
    fn advance(&self, state: &mut DrumState) -> f32 {
        let sample = state.current;
        let following = self.current_factor * state.next + self.previous_factor * state.current;
        state.current = state.next;
        state.next = following;
        state.remaining_samples -= 1;
        sample as f32
    }
}

/// System Sacom AMD-98 sound board.
pub struct SoundboardAmd98 {
    /// Bus, timer and interrupt state.
    pub state: SoundboardAmd98State,
    timer: I8253Pit,
    psgs: [Ay38910; PSG_COUNT],
    drums: [DrumState; DRUM_COUNT],
    drum_recursions: [DrumRecursion; DRUM_COUNT],
    /// Mixed stereo samples not yet collected, without the host volume.
    pending_samples: Vec<[f32; 2]>,
    cpu_clock_hz: u32,
    sample_rate: u32,
    noise_warning_issued: bool,
    drum_warning_issued: bool,
    /// Actions accumulated since the last `drain_actions()`.
    pending_actions: Vec<SoundboardAmd98Action>,
    /// Reusable buffer returned by `drain_actions()`.
    action_buffer: Vec<SoundboardAmd98Action>,
}

impl SoundboardAmd98 {
    /// Creates a board in the power-on state for the given CPU clock and sample
    /// rate.
    pub fn new(cpu_clock_hz: u32, sample_rate: u32) -> Self {
        let psgs = std::array::from_fn(|_| {
            let mut psg = Ay38910::new();
            psg.configure_audio(PSG_CLOCK_HZ, cpu_clock_hz, sample_rate);
            psg.set_port_a_input(JOYSTICK_IDLE);
            psg.set_port_b_input(PORT_PULL_UP);
            psg
        });
        Self {
            state: SoundboardAmd98State {
                psg_selected: [true, true, false],
                third_psg_bus_cycle: ThirdPsgBusCycle::from_control_lines(PORT_PULL_UP),
                third_psg_data: PORT_PULL_UP,
                volume_written: false,
                third_psg_mixer_written: false,
                timer_count_register: 0,
                timer_fire_cycle: None,
                timer_cycle_remainder: 0,
                irq_line: DEFAULT_IRQ_LINE,
                irq_asserted: false,
            },
            timer: I8253Pit::new_zeroed(),
            psgs,
            drums: [DrumState::default(); DRUM_COUNT],
            drum_recursions: DRUM_VOICES
                .each_ref()
                .map(|voice| DrumRecursion::new(voice, sample_rate)),
            pending_samples: Vec::with_capacity(sample_rate as usize / 10),
            cpu_clock_hz,
            sample_rate,
            noise_warning_issued: false,
            drum_warning_issued: false,
            pending_actions: Vec::new(),
            action_buffer: Vec::new(),
        }
    }

    /// Captures registers, phases, timing, pending audio and pending actions.
    pub fn capture_state(&self) -> SoundboardAmd98RuntimeState {
        SoundboardAmd98RuntimeState {
            board: self.state.clone(),
            timer: self.timer.capture_state(),
            psgs: self.psgs.each_ref().map(Ay38910::capture_state),
            drums: self.drums,
            pending_samples: self.pending_samples.clone(),
            cpu_clock_hz: self.cpu_clock_hz,
            sample_rate: self.sample_rate,
            pending_actions: self.pending_actions.clone(),
        }
    }

    /// Restores a state captured at `current_cycle`. The board keeps its own state
    /// on an error.
    pub fn restore_state(
        &mut self,
        state: SoundboardAmd98RuntimeState,
        current_cycle: u64,
    ) -> Result<(), save_state::StateValidationError> {
        if state.cpu_clock_hz != self.cpu_clock_hz || state.sample_rate != self.sample_rate {
            return Err(save_state::StateValidationError::new(
                "AMD-98 clock configuration differs",
            ));
        }
        if state.board.irq_line != self.state.irq_line
            || state.board.timer_cycle_remainder >= u64::from(TIMER_CLOCK_HZ)
            || state
                .drums
                .iter()
                .zip(&self.drum_recursions)
                .any(|(drum, recursion)| !recursion.can_reach(drum))
            || state
                .pending_samples
                .iter()
                .flatten()
                .any(|sample| !sample.is_finite())
        {
            return Err(save_state::StateValidationError::new(
                "AMD-98 interrupt, timer or audio state is invalid",
            ));
        }
        let mut timer = I8253Pit::new_zeroed();
        timer.restore_state(state.timer);
        if let Some(fire_cycle) = state.board.timer_fire_cycle
            && !self.is_valid_fire_cycle(&timer, fire_cycle, current_cycle)
        {
            return Err(save_state::StateValidationError::new(
                "AMD-98 timer schedule is invalid",
            ));
        }
        let mut psgs = self.psgs.clone();
        for (psg, psg_state) in psgs.iter_mut().zip(state.psgs) {
            psg.restore_state(psg_state)?;
        }
        self.psgs = psgs;
        self.state = state.board;
        self.timer = timer;
        self.drums = state.drums;
        self.pending_samples.clear();
        self.pending_samples
            .extend_from_slice(&state.pending_samples);
        self.pending_actions = state.pending_actions;
        self.action_buffer.clear();
        Ok(())
    }

    /// Creates a snapshot of the bus, timer and interrupt state.
    pub fn save_state(&self) -> SoundboardAmd98State {
        self.state.clone()
    }

    /// Returns the configured IRQ line number.
    pub fn irq_line(&self) -> u8 {
        self.state.irq_line
    }

    /// Returns the board ID (port F0h).
    pub const fn board_id(&self) -> u8 {
        BOARD_ID
    }

    /// Latches the register address of PSG 1 or PSG 2 (ports D8h and D9h).
    pub fn write_address(&mut self, psg: SoundboardAmd98Psg, value: u8) {
        self.latch_address(psg as usize, value);
    }

    /// Reads the selected register of PSG 1 or PSG 2 (ports DAh and DBh).
    pub fn read_data(&self, psg: SoundboardAmd98Psg) -> u8 {
        let index = psg as usize;
        if self.state.psg_selected[index] {
            self.psgs[index].data_r()
        } else {
            OPEN_BUS
        }
    }

    /// Writes the selected register of PSG 1 or PSG 2 (ports DAh and DBh).
    pub fn write_data(&mut self, psg: SoundboardAmd98Psg, value: u8, current_cycle: u64) {
        let index = psg as usize;
        if !self.state.psg_selected[index] {
            return;
        }
        self.sync(current_cycle);
        self.psgs[index].data_w(value);
        if matches!(
            self.psgs[index].selected_register(),
            REGISTER_MIXER | REGISTER_PORT_B
        ) {
            self.update_third_psg_bus();
        }
    }

    /// Reads a byte of timer counter 2 (port DCh).
    pub fn read_timer_counter(&mut self, current_cycle: u64) -> u8 {
        self.timer.read_counter(
            TIMER_COUNTER,
            current_cycle,
            self.cpu_clock_hz,
            TIMER_CLOCK_HZ,
        )
    }

    /// Writes a byte of the count of timer counter 2 (port DCh). A running
    /// periodic count ends before the new count takes over. The counter ignores the
    /// byte until a control word sets its mode.
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn write_timer_counter(&mut self, value: u8, current_cycle: u64) {
        if self.timer.channels[TIMER_COUNTER].ctrl & PIT_CTRL_RL == 0 {
            return;
        }
        let running_count = self.timer.channels[TIMER_COUNTER].value;
        self.timer.channels[TIMER_COUNTER].value = self.state.timer_count_register;
        let result = self.timer.write_counter(TIMER_COUNTER, value);
        let new_count = self.timer.channels[TIMER_COUNTER].value;
        self.state.timer_count_register = new_count;

        match result {
            WriteResult::Skip => {
                self.timer.channels[TIMER_COUNTER].value = running_count;
                if self.timer_mode() == 0 {
                    self.stop_timer();
                }
            }
            WriteResult::SubsequentLoad if self.timer_is_periodic() => {
                self.timer.channels[TIMER_COUNTER].value = running_count;
                self.timer.channels[TIMER_COUNTER].reload_pending = Some(new_count);
            }
            WriteResult::InitialLoad | WriteResult::SubsequentLoad => {
                self.release_irq();
                self.state.timer_cycle_remainder = 0;
                self.start_count(current_cycle);
            }
        }
    }

    /// Writes the timer control word (port DEh). A word for another counter has
    /// no effect.
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn write_timer_control(&mut self, value: u8, current_cycle: u64) {
        if usize::from(value >> TIMER_SELECT_SHIFT) != TIMER_COUNTER {
            return;
        }
        let value = if value & TIMER_MODE_ALIAS_MASK == TIMER_MODE_ALIAS_MASK {
            value & !TIMER_MODE_TOP_BIT
        } else {
            value
        };
        self.timer.write_control(
            TIMER_COUNTER,
            value,
            current_cycle,
            self.cpu_clock_hz,
            TIMER_CLOCK_HZ,
        );
        if value & PIT_CTRL_RL != 0 {
            self.state.timer_count_register = 0;
            self.stop_timer();
        }
    }

    /// Ends the running count of the timer, raises the interrupt and starts the next
    /// count in the periodic modes. Periods that ended before `current_cycle` share
    /// this interrupt, since the interrupt controller holds one request per line.
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn timer_expired(&mut self, current_cycle: u64) {
        let Some(fire_cycle) = self.state.timer_fire_cycle.take() else {
            return;
        };
        self.release_irq();
        self.state.irq_asserted = true;
        self.pending_actions.push(SoundboardAmd98Action::AssertIrq {
            irq: self.state.irq_line,
        });
        if self.timer_is_periodic() {
            let channel = &mut self.timer.channels[TIMER_COUNTER];
            if let Some(count) = channel.reload_pending.take() {
                channel.value = count;
            }
            let start_cycle = self.skip_elapsed_periods(fire_cycle, current_cycle);
            self.start_count(start_cycle);
        }
    }

    /// Drains accumulated actions for the bus to apply.
    pub fn drain_actions(&mut self) -> &[SoundboardAmd98Action] {
        self.action_buffer.clear();
        self.action_buffer.append(&mut self.pending_actions);
        self.action_buffer.as_slice()
    }

    /// Returns true if any actions have been queued since the last drain.
    pub fn has_actions(&self) -> bool {
        !self.pending_actions.is_empty()
    }

    /// Mixes the stereo audio elapsed through `current_cycle` into `output`
    /// (`[L, R, ...]`).
    pub fn generate_samples(&mut self, current_cycle: u64, volume: f32, output: &mut [f32]) {
        self.sync(current_cycle);
        let frame_count = self.pending_samples.len().min(output.len() / 2);
        for (frame, sample) in output
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.pending_samples.drain(..frame_count))
        {
            frame[0] += sample[0] * volume;
            frame[1] += sample[1] * volume;
        }
    }

    /// Renders all sound sources through `current_cycle` into the pending samples.
    fn sync(&mut self, current_cycle: u64) {
        let start = self.pending_samples.len();
        for psg in &mut self.psgs {
            let mut position = start;
            psg.render_channels(current_cycle, |channels| {
                if position == self.pending_samples.len() {
                    self.pending_samples.push([0.0; 2]);
                }
                let [left, center, right] = channels.map(|level| level as f32 * PSG_SCALE);
                let frame = &mut self.pending_samples[position];
                frame[0] += left + center * CENTER_LEVEL;
                frame[1] += right + center * CENTER_LEVEL;
                position += 1;
            });
        }
        for (drum, recursion) in self.drums.iter_mut().zip(&self.drum_recursions) {
            for frame in &mut self.pending_samples[start..] {
                if drum.remaining_samples == 0 {
                    break;
                }
                let sample = recursion.advance(drum);
                frame[0] += sample;
                frame[1] += sample;
            }
        }
        let volume = self.board_volume();
        for sample in self.pending_samples[start..].iter_mut().flatten() {
            *sample *= volume;
        }
    }

    /// Returns the linear gain of the volume stage.
    fn board_volume(&self) -> f32 {
        let psg = &self.psgs[THIRD_PSG];
        if self.state.volume_written && psg.port_a_is_output() {
            f32::from(psg.port_a_output()) / VOLUME_MAXIMUM
        } else {
            1.0
        }
    }

    /// Latches a register address. The upper address bits select the chip.
    fn latch_address(&mut self, index: usize, value: u8) {
        self.state.psg_selected[index] = value & ADDRESS_SELECT_MASK == 0;
        self.psgs[index].address_w(value);
    }

    /// Returns the pin levels of port B of PSG 1 or PSG 2.
    fn port_b_pins(&self, psg: SoundboardAmd98Psg) -> u8 {
        let psg = &self.psgs[psg as usize];
        if psg.port_b_is_output() {
            psg.port_b_output()
        } else {
            PORT_PULL_UP
        }
    }

    /// Applies the present levels of the data and control lines to the third PSG.
    /// Its latches are open for as long as BDIR is active. The address latch also
    /// decides whether the chip takes part in the following data cycles.
    fn update_third_psg_bus(&mut self) {
        let data = self.port_b_pins(SoundboardAmd98Psg::First);
        let control = self.port_b_pins(SoundboardAmd98Psg::Second);
        let bus_cycle = ThirdPsgBusCycle::from_control_lines(control);
        let changed =
            bus_cycle != self.state.third_psg_bus_cycle || data != self.state.third_psg_data;
        self.state.third_psg_bus_cycle = bus_cycle;
        self.state.third_psg_data = data;
        match bus_cycle {
            ThirdPsgBusCycle::Inactive => {}
            ThirdPsgBusCycle::LatchAddress => {
                self.latch_address(THIRD_PSG, data);
                self.state.psg_selected[THIRD_PSG] &=
                    control & CONTROL_ADDRESS_MASK == CONTROL_ADDRESS_SELECT;
            }
            ThirdPsgBusCycle::WriteData => {
                if changed {
                    self.write_third_psg(data);
                }
            }
        }
    }

    /// Writes the selected register of the third PSG.
    fn write_third_psg(&mut self, value: u8) {
        if !self.state.psg_selected[THIRD_PSG] {
            return;
        }
        let psg = &mut self.psgs[THIRD_PSG];
        let previous_triggers = psg.port_b_output();
        psg.data_w(value);
        match psg.selected_register() {
            REGISTER_MIXER => {
                self.state.third_psg_mixer_written = true;
                self.check_third_psg_noise();
            }
            REGISTER_AMPLITUDE_A..=REGISTER_AMPLITUDE_C => self.check_third_psg_noise(),
            REGISTER_PORT_A => self.state.volume_written = true,
            REGISTER_PORT_B => self.trigger_drums(value, previous_triggers),
            _ => {}
        }
    }

    /// Issues a warning the first time a channel of the third PSG plays noise.
    fn check_third_psg_noise(&mut self) {
        if !self.noise_warning_issued && self.third_psg_noise_is_audible() {
            self.noise_warning_issued = true;
            common::warn!(
                "AMD-98: the game plays noise on the third PSG. The hi-hats, the claves and \
                 the snare noise of the board are not emulated beyond the PSG itself."
            );
        }
    }

    /// Returns whether a written mixer value of the third PSG enables the noise of
    /// a channel with an amplitude above zero.
    fn third_psg_noise_is_audible(&self) -> bool {
        let psg = &self.psgs[THIRD_PSG];
        self.state.third_psg_mixer_written
            && (0..3).any(|channel| {
                psg.register(REGISTER_MIXER) & (1 << (MIXER_NOISE_SHIFT + channel)) == 0
                    && psg.register(REGISTER_AMPLITUDE_A + channel) & AMPLITUDE_MASK != 0
            })
    }

    /// Starts the drums whose trigger line rises and issues a warning the first
    /// time an unconnected trigger bit is set.
    fn trigger_drums(&mut self, value: u8, previous: u8) {
        if !self.drum_warning_issued && value & !DRUM_TRIGGER_MASK != 0 {
            self.drum_warning_issued = true;
            common::warn!(
                "AMD-98: the game sets bits 4 to 7 of the drum port ({value:02X}h). The hi-hats, \
                 the claves and the snare noise of the board are not emulated beyond the PSG \
                 itself."
            );
        }
        if !self.psgs[THIRD_PSG].port_b_is_output() {
            return;
        }
        let rising = value & !previous;
        for (bit, (drum, recursion)) in self.drums.iter_mut().zip(&self.drum_recursions).enumerate()
        {
            if rising & (1 << bit) != 0 {
                *drum = recursion.trigger();
            }
        }
    }

    /// Returns the programmed timer mode.
    fn timer_mode(&self) -> u8 {
        (self.timer.channels[TIMER_COUNTER].ctrl >> 1) & 7
    }

    /// Returns whether the timer restarts its count by itself.
    fn timer_is_periodic(&self) -> bool {
        matches!(self.timer_mode(), 2 | 3)
    }

    /// Returns the length of a count in CPU cycles multiplied by the timer clock.
    fn scaled_period(&self, timer: &I8253Pit) -> u64 {
        timer.period_ticks(TIMER_COUNTER) * u64::from(self.cpu_clock_hz)
    }

    /// Returns the start of the period that contains `current_cycle`, counted from
    /// a period that starts at `start_cycle`.
    fn skip_elapsed_periods(&mut self, start_cycle: u64, current_cycle: u64) -> u64 {
        let timer_clock_hz = u64::from(TIMER_CLOCK_HZ);
        let scaled_period = self.scaled_period(&self.timer);
        let remainder = self.state.timer_cycle_remainder;
        let scaled_elapsed = current_cycle
            .saturating_sub(start_cycle)
            .saturating_add(1)
            .saturating_mul(timer_clock_hz)
            - 1
            - remainder;
        let scaled_skip = scaled_elapsed / scaled_period * scaled_period + remainder;
        self.state.timer_cycle_remainder = scaled_skip % timer_clock_hz;
        start_cycle + scaled_skip / timer_clock_hz
    }

    /// Starts a count at the given cycle and schedules its end. The modes 1 and 5
    /// wait for a gate pulse that never comes.
    fn start_count(&mut self, start_cycle: u64) {
        self.timer.channels[TIMER_COUNTER].last_load_cycle = start_cycle;
        if matches!(self.timer_mode(), 1 | 5) {
            return;
        }
        let timer_clock_hz = u64::from(TIMER_CLOCK_HZ);
        let scaled_cycles = self.scaled_period(&self.timer) + self.state.timer_cycle_remainder;
        self.state.timer_cycle_remainder = scaled_cycles % timer_clock_hz;
        let fire_cycle = start_cycle.saturating_add(scaled_cycles / timer_clock_hz);
        self.state.timer_fire_cycle = Some(fire_cycle);
        self.pending_actions
            .push(SoundboardAmd98Action::ScheduleTimer {
                kind: SoundboardAmd98Timer::Timer,
                fire_cycle,
            });
    }

    /// Returns whether the running count of `timer` can end at `fire_cycle` in a
    /// state captured at `current_cycle`. The carried fraction lengthens a count by
    /// at most one CPU cycle.
    fn is_valid_fire_cycle(&self, timer: &I8253Pit, fire_cycle: u64, current_cycle: u64) -> bool {
        let start_cycle = timer.channels[TIMER_COUNTER].last_load_cycle;
        let period_cycles = self.scaled_period(timer) / u64::from(TIMER_CLOCK_HZ);
        let maximum_delay = TIMER_MAXIMUM_DELAY_SECONDS * u64::from(self.cpu_clock_hz);
        start_cycle <= current_cycle
            && fire_cycle
                .checked_sub(start_cycle)
                .is_some_and(|length| length == period_cycles || length == period_cycles + 1)
            && current_cycle.saturating_sub(fire_cycle) <= maximum_delay
    }

    /// Stops the running count and releases the interrupt.
    fn stop_timer(&mut self) {
        if self.state.timer_fire_cycle.take().is_some() {
            self.pending_actions
                .push(SoundboardAmd98Action::CancelTimer {
                    kind: SoundboardAmd98Timer::Timer,
                });
        }
        self.release_irq();
    }

    /// Releases the interrupt line if the board asserts it.
    fn release_irq(&mut self) {
        if self.state.irq_asserted {
            self.state.irq_asserted = false;
            self.pending_actions
                .push(SoundboardAmd98Action::DeassertIrq {
                    irq: self.state.irq_line,
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU_CLOCK: u32 = 8_000_000;
    const SAMPLE_RATE: u32 = 48_000;
    const CPU_CYCLES_PER_TIMER_TICK: u64 = 4;

    fn new_board() -> SoundboardAmd98 {
        SoundboardAmd98::new(CPU_CLOCK, SAMPLE_RATE)
    }

    fn cycle_of_sample(sample: u64) -> u64 {
        (sample * u64::from(CPU_CLOCK)).div_ceil(u64::from(SAMPLE_RATE))
    }

    fn write_register(
        board: &mut SoundboardAmd98,
        psg: SoundboardAmd98Psg,
        register: u8,
        value: u8,
        cycle: u64,
    ) {
        board.write_address(psg, register);
        board.write_data(psg, value, cycle);
    }

    /// Makes port B of PSG 1 and PSG 2 an output and disables their sound.
    fn enable_third_psg(board: &mut SoundboardAmd98) {
        for psg in [SoundboardAmd98Psg::First, SoundboardAmd98Psg::Second] {
            write_register(board, psg, REGISTER_MIXER, 0xBF, 0);
        }
    }

    fn strobe(board: &mut SoundboardAmd98, data: u8, control: &[u8], cycle: u64) {
        write_register(
            board,
            SoundboardAmd98Psg::First,
            REGISTER_PORT_B,
            data,
            cycle,
        );
        for &lines in control {
            write_register(
                board,
                SoundboardAmd98Psg::Second,
                REGISTER_PORT_B,
                lines,
                cycle,
            );
        }
    }

    fn write_third(board: &mut SoundboardAmd98, register: u8, value: u8, cycle: u64) {
        strobe(board, register, &[0x40, 0x43, 0x40], cycle);
        strobe(board, value, &[0x41, 0x00], cycle);
    }

    fn render(board: &mut SoundboardAmd98, first: u64, count: u64) -> Vec<[f32; 2]> {
        let mut output = vec![0.0; count as usize * 2];
        board.generate_samples(cycle_of_sample(first + count), 1.0, &mut output);
        output.as_chunks::<2>().0.to_vec()
    }

    fn render_drum(bit: u8, count: u64) -> Vec<[f32; 2]> {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 1 << bit, 0);
        render(&mut board, 0, count)
    }

    #[test]
    fn address_and_data_ports_reach_their_own_psg() {
        let mut board = new_board();
        write_register(&mut board, SoundboardAmd98Psg::First, 0x00, 0x12, 0);
        write_register(&mut board, SoundboardAmd98Psg::Second, 0x00, 0x34, 0);
        assert_eq!(board.read_data(SoundboardAmd98Psg::First), 0x12);
        assert_eq!(board.read_data(SoundboardAmd98Psg::Second), 0x34);

        board.write_address(SoundboardAmd98Psg::First, 0x10);
        board.write_data(SoundboardAmd98Psg::First, 0x56, 0);
        assert_eq!(board.read_data(SoundboardAmd98Psg::First), OPEN_BUS);
        assert_eq!(board.psgs[0].register(0x00), 0x12);
    }

    #[test]
    fn joystick_ports_and_board_id_read_their_idle_values() {
        let mut board = new_board();
        for psg in [SoundboardAmd98Psg::First, SoundboardAmd98Psg::Second] {
            write_register(&mut board, psg, REGISTER_MIXER, 0xB8, 0);
            board.write_address(psg, REGISTER_PORT_A);
            assert_eq!(board.read_data(psg), 0xFF);
        }
        assert_eq!(board.board_id(), 0x18);
        assert_eq!(board.irq_line(), 13);
    }

    #[test]
    fn third_psg_takes_address_and_data_through_the_port_lines() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        strobe(&mut board, 0x04, &[0x40, 0x43, 0x40], 0);
        assert_eq!(board.psgs[THIRD_PSG].selected_register(), 0x04);
        strobe(&mut board, 0x5A, &[0x41, 0x40], 0);
        strobe(&mut board, 0xA5, &[0x40, 0x00], 0);
        assert_eq!(board.psgs[THIRD_PSG].register(0x04), 0x5A);

        strobe(&mut board, 0x05, &[0x00, 0x40, 0x47, 0x40], 0);
        strobe(&mut board, 0x03, &[0x41, 0x40], 0);
        assert_eq!(board.psgs[THIRD_PSG].register(0x05), 0x03);
    }

    #[test]
    fn third_psg_evaluates_its_chip_select_at_the_address_latch() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        for select in [0x00, 0x80, 0xC0] {
            write_third(&mut board, 0x04, 0x11, 0);
            strobe(&mut board, 0x04, &[select, select | 0x03, select], 0);
            strobe(&mut board, 0x22, &[0x41, 0x40], 0);
            assert_eq!(board.psgs[THIRD_PSG].register(0x04), 0x11);

            strobe(&mut board, 0x04, &[0x40, 0x43, 0x40], 0);
            strobe(&mut board, 0x33, &[select | 0x01, select], 0);
            assert_eq!(board.psgs[THIRD_PSG].register(0x04), 0x33);
        }
    }

    #[test]
    fn channels_play_left_center_and_right_on_every_psg() {
        let side = CHANNEL_OUTPUT_PEAK;
        let center = CHANNEL_OUTPUT_PEAK * CENTER_LEVEL;
        let expected = [[side, 0.0], [center, center], [0.0, side]];
        for psg in 0..PSG_COUNT {
            for (channel, levels) in expected.iter().enumerate() {
                let mut board = new_board();
                enable_third_psg(&mut board);
                let register = REGISTER_AMPLITUDE_A + channel as u8;
                match psg {
                    0 => write_register(&mut board, SoundboardAmd98Psg::First, register, 0x0F, 0),
                    1 => write_register(&mut board, SoundboardAmd98Psg::Second, register, 0x0F, 0),
                    _ => {
                        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
                        write_third(&mut board, register, 0x0F, 0);
                    }
                }
                for frame in render(&mut board, 0, 32) {
                    assert!((frame[0] - levels[0]).abs() < 1.0E-6);
                    assert!((frame[1] - levels[1]).abs() < 1.0E-6);
                }
            }
        }
    }

    #[test]
    fn register_writes_take_effect_at_their_cycle() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_register(
            &mut board,
            SoundboardAmd98Psg::First,
            REGISTER_AMPLITUDE_A,
            0x0F,
            cycle_of_sample(100),
        );
        let samples = render(&mut board, 0, 200);
        assert!(samples[..100].iter().all(|frame| frame[0] == 0.0));
        assert!(samples[100..].iter().all(|frame| frame[0] > 0.0));
    }

    #[test]
    fn volume_register_scales_the_whole_board_at_its_cycle() {
        let mut reference = new_board();
        let mut scaled = new_board();
        for board in [&mut reference, &mut scaled] {
            enable_third_psg(board);
            write_third(board, REGISTER_MIXER, 0xFF, 0);
            for register in REGISTER_AMPLITUDE_A..=REGISTER_AMPLITUDE_C {
                write_register(board, SoundboardAmd98Psg::First, register, 0x0F, 0);
            }
            write_third(board, REGISTER_PORT_B, 0x01, 0);
        }
        write_third(&mut scaled, REGISTER_PORT_A, 51, cycle_of_sample(100));
        let reference = render(&mut reference, 0, 200);
        let scaled = render(&mut scaled, 0, 200);
        assert_eq!(reference[..100], scaled[..100]);
        for (full, quiet) in reference[100..].iter().zip(&scaled[100..]) {
            for side in 0..2 {
                assert!((full[side] * 0.2 - quiet[side]).abs() < 1.0E-6);
            }
        }
    }

    #[test]
    fn drums_ring_with_their_frequency_decay_and_level() {
        let expected = [
            (50.3, 0.1, 24_000.0),
            (172.5, 0.0385, 6_400.0),
            (206.0, 0.039, 9_600.0),
            (172.5, 0.0385, 12_000.0),
        ];
        for (bit, (frequency, time_constant, amplitude)) in expected.into_iter().enumerate() {
            let samples = render_drum(bit as u8, 12_000);
            assert!(samples.iter().all(|frame| frame[0] == frame[1]));
            let left: Vec<f64> = samples.iter().map(|frame| f64::from(frame[0])).collect();

            let crossings: Vec<f64> = left
                .windows(2)
                .enumerate()
                .skip(1)
                .filter(|(_, pair)| pair[0] < 0.0 && pair[1] >= 0.0)
                .map(|(index, pair)| index as f64 + pair[0] / (pair[0] - pair[1]))
                .collect();
            let periods = (crossings.len() - 1) as f64;
            let measured_frequency =
                periods * f64::from(SAMPLE_RATE) / (crossings[crossings.len() - 1] - crossings[0]);
            assert!((measured_frequency / frequency - 1.0).abs() < 0.001);

            let period_samples = (f64::from(SAMPLE_RATE) / frequency).round() as usize;
            let energy = |start: usize| -> f64 {
                left[start..start + period_samples]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum()
            };
            let distance = 4 * period_samples;
            let measured_time_constant = 2.0 * distance as f64
                / f64::from(SAMPLE_RATE)
                / (energy(0) / energy(distance)).ln();
            assert!((measured_time_constant / time_constant - 1.0).abs() < 0.01);

            let quarter_period = 0.25 / frequency;
            let peak = left[(quarter_period * f64::from(SAMPLE_RATE)).round() as usize];
            let expected_peak = amplitude * DRUM_SCALE * (-quarter_period / time_constant).exp();
            assert!((peak / expected_peak - 1.0).abs() < 0.01);
        }
    }

    #[test]
    fn drum_starts_on_the_rising_trigger_and_restarts() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x01, 0);
        let first_hit = render(&mut board, 0, 300);

        write_third(&mut board, REGISTER_PORT_B, 0x01, cycle_of_sample(300));
        let held = render(&mut board, 300, 300);
        assert_eq!([first_hit.clone(), held].concat(), render_drum(0, 600));

        write_third(&mut board, REGISTER_PORT_B, 0x00, cycle_of_sample(600));
        write_third(&mut board, REGISTER_PORT_B, 0x01, cycle_of_sample(600));
        assert_eq!(render(&mut board, 600, 300), first_hit);
    }

    #[test]
    fn drum_ends_in_silence() {
        let samples = render_drum(1, u64::from(SAMPLE_RATE));
        assert!(
            samples[SAMPLE_RATE as usize / 2..]
                .iter()
                .all(|frame| *frame == [0.0; 2])
        );
    }

    #[test]
    fn noise_warning_needs_a_written_noise_enable_and_an_amplitude() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_AMPLITUDE_A, 0x0F, 0);
        assert!(!board.noise_warning_issued);
        write_third(&mut board, REGISTER_MIXER, 0xEF, 0);
        write_third(&mut board, REGISTER_AMPLITUDE_A, 0x0F, 0);
        assert!(!board.noise_warning_issued);
        write_third(&mut board, REGISTER_AMPLITUDE_A + 1, 0x10, 0);
        assert!(board.noise_warning_issued);
    }

    #[test]
    fn drum_warning_needs_an_upper_trigger_bit() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_PORT_B, 0x0F, 0);
        assert!(!board.drum_warning_issued);
        write_third(&mut board, REGISTER_PORT_B, 0x10, 0);
        assert!(board.drum_warning_issued);
    }

    /// Runs the timer up to `end_cycle` and returns the cycles of its interrupts.
    fn interrupt_cycles(board: &mut SoundboardAmd98, end_cycle: u64) -> Vec<u64> {
        let mut line = false;
        let mut interrupts = Vec::new();
        let mut scheduled = None;
        let mut cycle = 0;
        loop {
            for action in board.drain_actions() {
                match *action {
                    SoundboardAmd98Action::ScheduleTimer { fire_cycle, .. } => {
                        scheduled = Some(fire_cycle);
                    }
                    SoundboardAmd98Action::CancelTimer { .. } => scheduled = None,
                    SoundboardAmd98Action::AssertIrq { irq } => {
                        assert_eq!(irq, 13);
                        assert!(!line, "the interrupt needs a rising edge");
                        line = true;
                        interrupts.push(cycle);
                    }
                    SoundboardAmd98Action::DeassertIrq { .. } => line = false,
                }
            }
            match scheduled.take() {
                Some(fire_cycle) if fire_cycle <= end_cycle => {
                    cycle = fire_cycle;
                    board.timer_expired(cycle);
                }
                _ => return interrupts,
            }
        }
    }

    fn program_timer(board: &mut SoundboardAmd98, control: u8, count: &[u8]) {
        board.write_timer_control(control, 0);
        for &byte in count {
            board.write_timer_counter(byte, 0);
        }
    }

    #[test]
    fn periodic_modes_interrupt_once_per_period() {
        for control in [0xB4, 0xB6, 0xBC, 0xBE] {
            let mut board = new_board();
            program_timer(&mut board, control, &[0x80, 0x3E]);
            let interrupts = interrupt_cycles(&mut board, u64::from(CPU_CLOCK));
            assert_eq!(interrupts.len(), 125);
            let period = 16_000 * CPU_CYCLES_PER_TIMER_TICK;
            assert!(
                interrupts
                    .iter()
                    .zip(1..)
                    .all(|(&cycle, number)| cycle == number * period)
            );
        }
    }

    #[test]
    fn timer_period_does_not_drift_on_an_uneven_cpu_clock() {
        let mut board = SoundboardAmd98::new(4_915_200, SAMPLE_RATE);
        program_timer(&mut board, 0xB6, &[0x80, 0x3E]);
        let interrupts = interrupt_cycles(&mut board, 4_915_200 * 10);
        assert_eq!(interrupts.len(), 1_250);
        assert_eq!(interrupts.last(), Some(&(4_915_200 * 10)));
    }

    #[test]
    fn late_expiry_raises_one_interrupt_and_keeps_the_period_grid() {
        let mut board = new_board();
        program_timer(&mut board, 0xB6, &[0xE8, 0x03]);
        let _ = board.drain_actions();
        board.timer_expired(4_000 * 5 + 7);
        assert_eq!(
            board.drain_actions(),
            [
                SoundboardAmd98Action::AssertIrq { irq: 13 },
                SoundboardAmd98Action::ScheduleTimer {
                    kind: SoundboardAmd98Timer::Timer,
                    fire_cycle: 4_000 * 6,
                },
            ]
        );
    }

    #[test]
    fn count_without_a_control_word_starts_nothing() {
        let mut board = new_board();
        board.write_timer_counter(0x10, 0);
        board.write_timer_counter(0x10, 0);
        assert!(!board.has_actions());
        assert_eq!(board.state.timer_fire_cycle, None);
    }

    #[test]
    fn one_shot_mode_interrupts_once() {
        let mut board = new_board();
        program_timer(&mut board, 0xB0, &[0xE8, 0x03]);
        assert_eq!(
            interrupt_cycles(&mut board, u64::from(CPU_CLOCK)),
            [1_000 * CPU_CYCLES_PER_TIMER_TICK]
        );
    }

    #[test]
    fn single_byte_access_loads_one_half_of_the_count() {
        for (control, count) in [(0x94, 0x20), (0xA4, 0x2000)] {
            let mut board = new_board();
            program_timer(&mut board, control, &[0x20]);
            let period = count * CPU_CYCLES_PER_TIMER_TICK;
            assert_eq!(interrupt_cycles(&mut board, period), [period]);
        }
    }

    #[test]
    fn new_count_follows_the_running_period() {
        let mut board = new_board();
        program_timer(&mut board, 0xB4, &[0xE8, 0x03]);
        board.write_timer_counter(0xF4, 400);
        board.write_timer_counter(0x01, 400);
        assert_eq!(board.read_timer_counter(400), 0x84);
        assert_eq!(board.read_timer_counter(400), 0x03);
        assert_eq!(interrupt_cycles(&mut board, 8_000), [4_000, 6_000, 8_000]);
    }

    #[test]
    fn counter_latch_holds_the_count_until_it_is_read() {
        let mut board = new_board();
        program_timer(&mut board, 0xB4, &[0xE8, 0x03]);
        board.write_timer_control(0x80, 400);
        assert_eq!(board.read_timer_counter(1_000), 0x84);
        assert_eq!(board.read_timer_counter(1_100), 0x03);
        assert_eq!(board.read_timer_counter(2_000), 0xF4);
        assert_eq!(interrupt_cycles(&mut board, 4_000), [4_000]);
    }

    #[test]
    fn control_word_stops_the_timer_and_releases_the_interrupt() {
        let mut board = new_board();
        program_timer(&mut board, 0xB6, &[0xE8, 0x03]);
        board.timer_expired(4_000);
        let _ = board.drain_actions();
        board.write_timer_control(0x36, 0);
        assert!(!board.has_actions());
        board.write_timer_control(0xB6, 0);
        assert_eq!(
            board.drain_actions(),
            [
                SoundboardAmd98Action::CancelTimer {
                    kind: SoundboardAmd98Timer::Timer
                },
                SoundboardAmd98Action::DeassertIrq { irq: 13 },
            ]
        );
    }

    #[test]
    fn restored_board_continues_with_identical_output() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_register(&mut board, SoundboardAmd98Psg::First, 0x00, 0x80, 0);
        write_register(
            &mut board,
            SoundboardAmd98Psg::First,
            REGISTER_MIXER,
            0xBE,
            0,
        );
        write_register(
            &mut board,
            SoundboardAmd98Psg::First,
            REGISTER_AMPLITUDE_A,
            0x0C,
            0,
        );
        write_third(&mut board, REGISTER_MIXER, 0xC7, 0);
        write_third(&mut board, REGISTER_AMPLITUDE_C, 0x0A, 0);
        write_third(&mut board, REGISTER_PORT_A, 200, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x05, 0);
        strobe(&mut board, 0x09, &[0x40, 0x43], 0);
        program_timer(&mut board, 0xB6, &[0x80, 0x3E]);
        let mut short_output = [0.0; 200];
        board.generate_samples(50_123, 1.0, &mut short_output);

        let encoded = save_state::encode_runtime_state(&board.capture_state());
        let decoded: SoundboardAmd98RuntimeState =
            save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = new_board();
        restored.restore_state(decoded.clone(), 50_123).unwrap();
        assert!(
            SoundboardAmd98::new(CPU_CLOCK * 2, SAMPLE_RATE)
                .restore_state(decoded, 50_123)
                .is_err()
        );

        let mut outputs = Vec::new();
        for board in [&mut board, &mut restored] {
            strobe(board, 0x0B, &[0x40, 0x41, 0x40], 60_000);
            let counter = board.read_timer_counter(61_000);
            let interrupts = interrupt_cycles(board, 400_000);
            outputs.push((counter, interrupts, render(board, 0, 4_000)));
        }
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(
            save_state::encode_runtime_state(&board.capture_state()),
            save_state::encode_runtime_state(&restored.capture_state())
        );
    }

    #[test]
    fn restore_accepts_every_reachable_drum_and_timer_state() {
        let mut board = SoundboardAmd98::new(4_915_200, SAMPLE_RATE);
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x0F, 0);
        program_timer(&mut board, 0xB6, &[0x80, 0x3E]);
        let mut output = [0.0; 4_000];
        for step in 1..400 {
            let cycle = step * 12_345;
            board.generate_samples(cycle, 1.0, &mut output);
            SoundboardAmd98::new(4_915_200, SAMPLE_RATE)
                .restore_state(board.capture_state(), cycle)
                .unwrap();
            if board.state.timer_fire_cycle.unwrap() <= cycle {
                board.timer_expired(cycle);
            }
        }
    }

    #[test]
    fn restore_rejects_unreachable_drum_and_timer_states() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x01, 0);
        program_timer(&mut board, 0xB6, &[0xE8, 0x03]);
        let valid = board.capture_state();
        let length = valid.drums[0].remaining_samples;
        let peak = valid.drums[0].next;

        let drums = [
            (0.0, f64::NAN, length),
            (f64::MAX, -f64::MAX, length),
            (peak * 10.0, -peak * 10.0, length),
            (0.0, peak, length + 1),
        ];
        for (current, next, remaining_samples) in drums {
            let mut state = valid.clone();
            state.drums[0] = DrumState {
                current,
                next,
                remaining_samples,
            };
            assert!(board.restore_state(state, 0).is_err());
        }

        for (fire_cycle, current_cycle) in [
            (3_999, 0),
            (4_002, 0),
            (u64::MAX, 0),
            (4_000, 4_001 + u64::from(CPU_CLOCK)),
        ] {
            let mut state = valid.clone();
            state.board.timer_fire_cycle = Some(fire_cycle);
            assert!(board.restore_state(state, current_cycle).is_err());
        }
        assert!(
            board
                .restore_state(valid, 4_000 + u64::from(CPU_CLOCK))
                .is_ok()
        );
    }
}
