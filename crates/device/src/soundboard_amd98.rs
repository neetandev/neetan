//! System Sacom AMD-98 (AMUSEMENT BOARD) sound board.
//!
//! The board combines:
//! - Three AY-3-8910 PSGs. The CPU reaches the first two through ports. The
//!   third one hangs on the parallel ports of the other two.
//! - Two joystick connectors on port A of the first two PSGs.
//! - A volume stage for the whole board, driven by port A of the third PSG.
//! - Four drum resonators, triggered by port B of the third PSG.
//! - An 8253 timer whose counter 2 raises the interrupt of the board.
//!
//! # Sound
//!
//! The PSGs and the drums write to the mixer with the times of their register
//! writes. The volume stage scales all of them at the CPU cycle of the write.

mod drums;

use common::JoystickState;
use drums::{Drums, DrumsState};
use step_synthesis::{Clock, Rate, StereoMixer};

use crate::{
    i8253_pit::{I8253Pit, I8253PitState, PIT_CTRL_RL, WriteResult},
    joystick_ports::joystick_lines,
    psg::{Ay38910, Ay38910State, FULL_VOLUME},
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
/// Pins of a joystick port without a joystick line. The chip pulls them up.
const JOYSTICK_UNUSED_PINS: u8 = 0xC0;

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
/// Register of parallel port A.
const REGISTER_PORT_A: u8 = 0x0E;
/// Register of parallel port B.
const REGISTER_PORT_B: u8 = 0x0F;
/// Upper address bits that an AY-3-8910 compares with zero.
const ADDRESS_SELECT_MASK: u8 = 0xF0;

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
/// Output level of one PSG channel at full volume. It equals the level of one
/// SSG channel of the PC-9801-26K.
const CHANNEL_OUTPUT_PEAK: f32 = 1.0 / 6.0;
/// Share of channel B on each side. Both sides together carry the power of one
/// full channel.
const CENTER_LEVEL: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// Left and right level of the three channels of a PSG: left, center and right.
const CHANNEL_GAINS: [[f32; 2]; 3] = [
    [CHANNEL_OUTPUT_PEAK, 0.0],
    [CHANNEL_OUTPUT_PEAK * CENTER_LEVEL; 2],
    [0.0, CHANNEL_OUTPUT_PEAK],
];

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
/// Complete AMD-98 synthesis, timer and pending-action state.
#[derive(Debug, Clone)]
pub struct SoundboardAmd98RuntimeState {
    board: SoundboardAmd98State,
    timer: I8253PitState,
    psgs: [Ay38910State; PSG_COUNT],
    drums: DrumsState,
    cpu_clock_hz: u32,
    pending_actions: Vec<SoundboardAmd98Action>,
}}

/// System Sacom AMD-98 sound board.
pub struct SoundboardAmd98 {
    /// Bus, timer and interrupt state.
    pub state: SoundboardAmd98State,
    timer: I8253Pit,
    psgs: [Ay38910; PSG_COUNT],
    drums: Drums,
    cpu_clock_hz: u32,
    drum_warning_issued: bool,
    /// Actions accumulated since the last `drain_actions()`.
    pending_actions: Vec<SoundboardAmd98Action>,
    /// Reusable buffer returned by `drain_actions()`.
    action_buffer: Vec<SoundboardAmd98Action>,
}

impl SoundboardAmd98 {
    /// Number of joystick connectors of the board.
    pub const JOYSTICK_PORTS: u8 = 2;

    /// Creates a board in the power-on state for the given CPU clock.
    pub fn new(cpu_clock_hz: u32) -> Self {
        let cycle_clock = Clock::new(Rate::from_hertz(cpu_clock_hz));
        let psgs = std::array::from_fn(|_| {
            let mut psg = Ay38910::new(PSG_CLOCK_HZ, 1, cycle_clock);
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
                timer_count_register: 0,
                timer_fire_cycle: None,
                timer_cycle_remainder: 0,
                irq_line: DEFAULT_IRQ_LINE,
                irq_asserted: false,
            },
            timer: I8253Pit::new_zeroed(),
            psgs,
            drums: Drums::new(cycle_clock),
            cpu_clock_hz,
            drum_warning_issued: false,
            pending_actions: Vec::new(),
            action_buffer: Vec::new(),
        }
    }

    /// Captures registers, phases, timing, waiting sound changes and pending actions.
    pub fn capture_state(&self) -> SoundboardAmd98RuntimeState {
        SoundboardAmd98RuntimeState {
            board: self.state.clone(),
            timer: self.timer.capture_state(),
            psgs: self.psgs.each_ref().map(Ay38910::capture_state),
            drums: self.drums.capture_state(),
            cpu_clock_hz: self.cpu_clock_hz,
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
        if state.cpu_clock_hz != self.cpu_clock_hz {
            return Err(save_state::StateValidationError::new(
                "AMD-98 clock configuration differs",
            ));
        }
        if state.board.irq_line != self.state.irq_line
            || state.board.timer_cycle_remainder >= u64::from(TIMER_CLOCK_HZ)
        {
            return Err(save_state::StateValidationError::new(
                "AMD-98 interrupt or timer state is invalid",
            ));
        }
        self.drums.validate_state(&state.drums)?;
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
        self.drums.restore_state(state.drums);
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

    /// Sets the held controls of the joystick on the connector `index`. An index without a
    /// connector is ignored.
    pub fn set_joystick(&mut self, index: usize, state: JoystickState) {
        if index < usize::from(Self::JOYSTICK_PORTS) {
            self.psgs[index].set_port_a_input(JOYSTICK_UNUSED_PINS | joystick_lines(state));
        }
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
        self.psgs[index].data_w(value, current_cycle);
        if matches!(
            self.psgs[index].selected_register(),
            REGISTER_MIXER | REGISTER_PORT_B
        ) {
            self.update_third_psg_bus(current_cycle);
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

    /// Writes the sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer) {
        for psg in &mut self.psgs {
            psg.write_stereo(mixer, CHANNEL_GAINS);
        }
        self.drums.write(mixer);
    }

    /// Returns the linear volume of the volume stage.
    fn board_volume(&self) -> u8 {
        let psg = &self.psgs[THIRD_PSG];
        if self.state.volume_written && psg.port_a_is_output() {
            psg.port_a_output()
        } else {
            FULL_VOLUME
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
    fn update_third_psg_bus(&mut self, current_cycle: u64) {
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
                    self.write_third_psg(data, current_cycle);
                }
            }
        }
    }

    /// Writes the selected register of the third PSG.
    fn write_third_psg(&mut self, value: u8, current_cycle: u64) {
        if !self.state.psg_selected[THIRD_PSG] {
            return;
        }
        let psg = &mut self.psgs[THIRD_PSG];
        let previous_triggers = psg.port_b_output();
        psg.data_w(value, current_cycle);
        match psg.selected_register() {
            REGISTER_PORT_A => self.state.volume_written = true,
            REGISTER_PORT_B => self.trigger_drums(value, previous_triggers, current_cycle),
            _ => {}
        }
        let volume = self.board_volume();
        for psg in &mut self.psgs {
            psg.set_volume(volume, current_cycle);
        }
        self.drums.set_volume(volume, current_cycle);
    }

    /// Starts the drums whose trigger line rises and issues a warning the first
    /// time an unconnected trigger bit is set.
    fn trigger_drums(&mut self, value: u8, previous: u8, current_cycle: u64) {
        if !self.drum_warning_issued && value & !DRUM_TRIGGER_MASK != 0 {
            self.drum_warning_issued = true;
            common::warn!("AMD-98: the game sets unused bits of the drum port ({value:02X}h)");
        }
        if self.psgs[THIRD_PSG].port_b_is_output() {
            let rising = value & !previous & DRUM_TRIGGER_MASK;
            self.drums.trigger(rising, current_cycle);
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
    use test_support::{allocation::count_allocations, sound::rise_frame};

    use super::*;

    const CPU_CLOCK: u32 = 8_000_000;
    const CYCLE_CLOCK: Clock = Clock::new(Rate::from_hertz(CPU_CLOCK));
    /// Delay of the mixer in frames.
    const MIXER_DELAY: usize = 47;
    /// Frames from a change until the output is settled.
    const SETTLED_FRAMES: usize = 100;
    const CPU_CYCLES_PER_TIMER_TICK: u64 = 4;

    /// Amplitude register of channel A.
    const REGISTER_AMPLITUDE_A: u8 = 0x08;
    /// Amplitude register of channel C.
    const REGISTER_AMPLITUDE_C: u8 = 0x0A;

    fn new_board() -> SoundboardAmd98 {
        SoundboardAmd98::new(CPU_CLOCK)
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

    /// Plays the block of `mixer` up to `end_cycle`.
    fn play_block(
        board: &mut SoundboardAmd98,
        mixer: &mut StereoMixer,
        end_cycle: u64,
    ) -> Vec<[f32; 2]> {
        mixer.open_block(CYCLE_CLOCK.time(end_cycle));
        board.write(mixer);
        let mut output = vec![0.0; 100_000];
        let count = mixer.read(1.0, &mut output);
        output[..count].as_chunks::<2>().0.to_vec()
    }

    /// Plays the logged changes of a new board up to `end_cycle`.
    fn play(board: &mut SoundboardAmd98, end_cycle: u64) -> Vec<[f32; 2]> {
        play_block(board, &mut StereoMixer::default(), end_cycle)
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
        board.write_address(SoundboardAmd98Psg::First, 0x00);
        assert_eq!(board.read_data(SoundboardAmd98Psg::First), 0x12);
    }

    #[test]
    fn board_id_and_irq_line_have_the_factory_setting() {
        let board = new_board();
        assert_eq!(board.board_id(), 0x18);
        assert_eq!(board.irq_line(), 13);
    }

    #[test]
    fn each_joystick_reaches_port_a_of_its_own_psg() {
        let released = JoystickState::default();
        let held = JoystickState {
            up: true,
            down: true,
            left: true,
            right: true,
            trigger1: true,
            trigger2: true,
            ..released
        };
        let mut board = new_board();
        for psg in [SoundboardAmd98Psg::First, SoundboardAmd98Psg::Second] {
            board.write_address(psg, REGISTER_PORT_A);
        }
        for (index, state, ports) in [
            (0, released, [0xFF, 0xFF]),
            (0, held, [0xC0, 0xFF]),
            (0, released, [0xFF, 0xFF]),
            (1, held, [0xFF, 0xC0]),
            (2, held, [0xFF, 0xC0]),
            (1, released, [0xFF, 0xFF]),
        ] {
            board.set_joystick(index, state);
            let reads = [SoundboardAmd98Psg::First, SoundboardAmd98Psg::Second]
                .map(|psg| board.read_data(psg));
            assert_eq!(reads, ports, "joystick {index}: {state:?}");
        }

        enable_third_psg(&mut board);
        strobe(&mut board, REGISTER_PORT_A, &[0x40, 0x43, 0x40], 0);
        assert_eq!(board.psgs[THIRD_PSG].data_r(), JOYSTICK_IDLE);
    }

    #[test]
    fn third_psg_takes_address_and_data_through_the_port_lines() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        strobe(&mut board, 0x04, &[0x40, 0x43, 0x40], 0);
        assert_eq!(board.psgs[THIRD_PSG].selected_register(), 0x04);
        strobe(&mut board, 0x5A, &[0x41, 0x40], 0);
        strobe(&mut board, 0xA5, &[0x40, 0x00], 0);
        assert_eq!(board.psgs[THIRD_PSG].data_r(), 0x5A);

        strobe(&mut board, 0x05, &[0x00, 0x40, 0x47, 0x40], 0);
        strobe(&mut board, 0x03, &[0x41, 0x40], 0);
        assert_eq!(board.psgs[THIRD_PSG].data_r(), 0x03);
    }

    #[test]
    fn third_psg_evaluates_its_chip_select_at_the_address_latch() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        for select in [0x00, 0x80, 0xC0] {
            write_third(&mut board, 0x04, 0x11, 0);
            strobe(&mut board, 0x04, &[select, select | 0x03, select], 0);
            strobe(&mut board, 0x22, &[0x41, 0x40], 0);
            assert_eq!(board.psgs[THIRD_PSG].data_r(), 0x11);

            strobe(&mut board, 0x04, &[0x40, 0x43, 0x40], 0);
            strobe(&mut board, 0x33, &[select | 0x01, select], 0);
            assert_eq!(board.psgs[THIRD_PSG].data_r(), 0x33);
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
                for frame in &play(&mut board, 50_000)[SETTLED_FRAMES..] {
                    assert!((frame[0] - levels[0]).abs() < 1.0E-6);
                    assert!((frame[1] - levels[1]).abs() < 1.0E-6);
                }
            }
        }
    }

    #[test]
    fn register_writes_take_effect_at_their_cycle() {
        const WRITE_CYCLE: u64 = 16_777;
        let expected = WRITE_CYCLE as f64 * 48_000.0 / f64::from(CPU_CLOCK);
        let register = REGISTER_AMPLITUDE_A;
        let mut first = new_board();
        enable_third_psg(&mut first);
        write_register(
            &mut first,
            SoundboardAmd98Psg::First,
            register,
            0x0F,
            WRITE_CYCLE,
        );
        let mut third = new_board();
        enable_third_psg(&mut third);
        write_third(&mut third, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut third, register, 0x0F, WRITE_CYCLE);
        for board in [&mut first, &mut third] {
            let samples = play(board, 50_000);
            let left: Vec<f32> = samples.iter().map(|frame| frame[0]).collect();
            let error = rise_frame(&left, f64::from(CHANNEL_OUTPUT_PEAK), MIXER_DELAY) - expected;
            assert!(error.abs() < 1.0E-3, "{error} frames");
        }
    }

    #[test]
    fn volume_register_scales_the_whole_board_at_its_cycle() {
        const VOLUME_CYCLE: u64 = 100_001;
        const VOLUME_FRAME: usize = 600;
        let mut reference = new_board();
        let mut scaled = new_board();
        for board in [&mut reference, &mut scaled] {
            enable_third_psg(board);
            write_third(board, REGISTER_MIXER, 0xF8, 0);
            write_third(board, 0x00, 0x80, 0);
            for register in REGISTER_AMPLITUDE_A..=REGISTER_AMPLITUDE_C {
                write_register(board, SoundboardAmd98Psg::First, register, 0x0F, 0);
                write_third(board, register, 0x0C, 0);
            }
            write_third(board, REGISTER_PORT_B, 0x01, 0);
        }
        write_third(&mut scaled, REGISTER_PORT_A, 51, VOLUME_CYCLE);
        let reference = play(&mut reference, 400_000);
        let scaled = play(&mut scaled, 400_000);
        assert_eq!(reference[..VOLUME_FRAME], scaled[..VOLUME_FRAME]);
        let settled = VOLUME_FRAME + SETTLED_FRAMES;
        for (full, quiet) in reference[settled..].iter().zip(&scaled[settled..]) {
            for side in 0..2 {
                assert!((full[side] * 0.2 - quiet[side]).abs() < 1.0E-6);
            }
        }
    }

    #[test]
    fn volume_change_has_the_exact_time_of_its_cycle() {
        const VOLUME_CYCLE: u64 = 16_777;
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_A, 0, 0);
        write_register(
            &mut board,
            SoundboardAmd98Psg::Second,
            REGISTER_AMPLITUDE_C,
            0x0F,
            0,
        );
        write_third(&mut board, REGISTER_PORT_A, 102, VOLUME_CYCLE);
        let samples = play(&mut board, 50_000);
        let right: Vec<f32> = samples.iter().map(|frame| frame[1]).collect();
        let expected = VOLUME_CYCLE as f64 * 48_000.0 / f64::from(CPU_CLOCK);
        let error =
            rise_frame(&right, f64::from(0.4 * CHANNEL_OUTPUT_PEAK), MIXER_DELAY) - expected;
        assert!(error.abs() < 1.0E-3, "{error} frames");
    }

    #[test]
    fn volume_stage_is_open_without_an_output_port() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_register(
            &mut board,
            SoundboardAmd98Psg::First,
            REGISTER_AMPLITUDE_A,
            0x0F,
            0,
        );
        write_third(&mut board, REGISTER_PORT_A, 0, 0);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 50_000);
        write_third(&mut board, REGISTER_MIXER, 0xBF, 100_000);
        let samples = play(&mut board, 150_000);
        assert!((samples[290][0] - CHANNEL_OUTPUT_PEAK).abs() < 1.0E-6);
        assert!(samples[590][0].abs() < 1.0E-6);
        assert!((samples[890][0] - CHANNEL_OUTPUT_PEAK).abs() < 1.0E-6);
    }

    /// Plays the bass drum with `writes` to the trigger register.
    fn play_bass_drum(writes: &[(u64, u8)]) -> Vec<[f32; 2]> {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        for &(cycle, value) in writes {
            write_third(&mut board, REGISTER_PORT_B, value, cycle);
        }
        play(&mut board, 400_000)
    }

    #[test]
    fn drum_starts_on_the_rising_trigger_and_restarts() {
        // 100000 cycles are 600 frames.
        let single = play_bass_drum(&[(0, 0x01)]);
        assert!(single.iter().any(|frame| frame[0] > 0.1));
        assert!(
            single[..MIXER_DELAY - 1]
                .iter()
                .all(|frame| frame[0].abs() < 1.0E-3)
        );
        let held = play_bass_drum(&[(0, 0x01), (100_000, 0x01)]);
        assert_eq!(held, single);

        let released = play_bass_drum(&[(0, 0x01), (100_000, 0x00)]);
        assert_eq!(released, single);
        let restarted = play_bass_drum(&[(0, 0x01), (90_000, 0x00), (100_000, 0x01)]);
        for (restarted, first) in restarted[600 + SETTLED_FRAMES..]
            .iter()
            .zip(&single[SETTLED_FRAMES..])
        {
            assert!((restarted[0] - first[0]).abs() < 1.0E-6);
        }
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
        let mut board = SoundboardAmd98::new(4_915_200);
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
        let mut mixer = StereoMixer::default();
        play_block(&mut board, &mut mixer, 50_123);
        write_register(
            &mut board,
            SoundboardAmd98Psg::First,
            REGISTER_AMPLITUDE_A,
            0x0E,
            50_200,
        );
        write_third(&mut board, REGISTER_PORT_A, 180, 50_300);
        write_third(&mut board, REGISTER_PORT_B, 0x0F, 50_400);

        let encoded = save_state::encode_runtime_state(&board.capture_state());
        let decoded: SoundboardAmd98RuntimeState =
            save_state::decode_runtime_state(&encoded, 1 << 20).unwrap();
        let mut restored = new_board();
        restored.restore_state(decoded.clone(), 50_123).unwrap();
        assert!(
            SoundboardAmd98::new(CPU_CLOCK * 2)
                .restore_state(decoded, 50_123)
                .is_err()
        );

        let mut restored_mixer = StereoMixer::default();
        restored_mixer.restore_state(mixer.capture_state()).unwrap();

        let mut outputs = Vec::new();
        for (board, mixer) in [
            (&mut board, &mut mixer),
            (&mut restored, &mut restored_mixer),
        ] {
            strobe(board, 0x0B, &[0x40, 0x41, 0x40], 60_000);
            let counter = board.read_timer_counter(61_000);
            let interrupts = interrupt_cycles(board, 400_000);
            let sound = [
                play_block(board, mixer, 300_000),
                play_block(board, mixer, 600_000),
            ];
            outputs.push((counter, interrupts, sound));
        }
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(
            save_state::encode_runtime_state(&board.capture_state()),
            save_state::encode_runtime_state(&restored.capture_state())
        );
    }

    #[test]
    fn restore_accepts_every_reachable_drum_and_timer_state() {
        let mut board = SoundboardAmd98::new(4_915_200);
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x0F, 0);
        program_timer(&mut board, 0xB6, &[0x80, 0x3E]);
        let mut mixer = StereoMixer::default();
        let cycle_clock = Clock::new(Rate::from_hertz(4_915_200));
        for step in 1..400 {
            let cycle = step * 12_345;
            mixer.open_block(cycle_clock.time(cycle));
            board.write(&mut mixer);
            mixer.read(1.0, &mut []);
            SoundboardAmd98::new(4_915_200)
                .restore_state(board.capture_state(), cycle)
                .unwrap();
            if board.state.timer_fire_cycle.unwrap() <= cycle {
                board.timer_expired(cycle);
            }
        }
    }

    #[test]
    fn restore_rejects_unreachable_timer_states() {
        let mut board = new_board();
        enable_third_psg(&mut board);
        write_third(&mut board, REGISTER_MIXER, 0xFF, 0);
        write_third(&mut board, REGISTER_PORT_B, 0x01, 0);
        program_timer(&mut board, 0xB6, &[0xE8, 0x03]);
        let valid = board.capture_state();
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

    #[test]
    fn blocks_make_no_allocation() {
        const BLOCK_CYCLES: u64 = 40_000;
        let mut board = new_board();
        enable_third_psg(&mut board);
        let mut mixer = StereoMixer::default();
        let mut output = [0.0; 480];
        let mut play_blocks = |board: &mut SoundboardAmd98, blocks: std::ops::Range<u64>| {
            count_allocations(|| {
                for block in blocks {
                    let start = block * BLOCK_CYCLES;
                    for write in 0..100 {
                        let cycle = start + write * 300;
                        let psg = SoundboardAmd98Psg::First;
                        write_register(board, psg, write as u8 % 7, block as u8, cycle);
                        write_register(board, psg, REGISTER_AMPLITUDE_A, write as u8, cycle);
                        write_third(board, REGISTER_PORT_A, write as u8, cycle);
                        write_third(board, REGISTER_PORT_B, write as u8 % 16, cycle);
                    }
                    mixer.open_block(CYCLE_CLOCK.time(start + BLOCK_CYCLES));
                    board.write(&mut mixer);
                    mixer.read(1.0, &mut output);
                }
            })
            .0
        };
        assert_eq!(play_blocks(&mut board, 0..20), 0);
        let state = board.capture_state();
        board.restore_state(state, 20 * BLOCK_CYCLES).unwrap();
        assert_eq!(play_blocks(&mut board, 20..40), 0);
    }
}
