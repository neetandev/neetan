//! PC-9801-26K sound board: YM2203 (OPN) FM + SSG synthesis.

use step_synthesis::StereoMixer;
use ymfm_oxide::Ym2203;

use crate::opn_fm::{FmTimerAction, OpnFm, Ym2203RuntimeState};

/// Timer outputs exposed by the PC-9801-26K board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Soundboard26kTimer {
    /// Primary timer A.
    FmTimerA,
    /// Primary timer B.
    FmTimerB,
    /// Alternate-board timer A.
    FmTimer2A,
    /// Alternate-board timer B.
    FmTimer2B,
}

/// YM2203 input clock on the PC-9801-26K board: the 15.9744 MHz system clock
/// divided by 4.
const YM2203_CLOCK_HZ: u32 = 3_993_600;

save_state::runtime_state! {
/// Register and timing state of the PC-9801-26K sound board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Soundboard26kState {
    /// Address latch (write-only via port 0x0188).
    pub address: u8,
    /// IRQ line number (default 12 = INT5).
    pub irq_line: u8,
    /// Whether the IRQ output is currently asserted.
    pub irq_asserted: bool,
    /// CPU cycle at which the busy flag clears.
    pub busy_end_cycle: u64,
    /// Whether this board uses alternate timer event kinds (dual-board config).
    pub alternate_timers: bool,
}}

save_state::runtime_state! {
/// Complete PC-9801-26K chip and streaming state.
#[derive(Clone)]
pub struct Soundboard26kRuntimeState {
    board: Soundboard26kState,
    core: Ym2203RuntimeState,
}}

impl Default for Soundboard26kState {
    fn default() -> Self {
        Self {
            address: 0,
            irq_line: 12,
            irq_asserted: false,
            busy_end_cycle: 0,
            alternate_timers: false,
        }
    }
}

/// Action the bus must process after a sound board operation.
#[derive(Clone, Copy)]
pub enum Soundboard26kAction {
    /// Schedule a timer to fire at the given cycle.
    ScheduleTimer {
        /// Timer event kind.
        kind: Soundboard26kTimer,
        /// CPU cycle at which the timer should fire.
        fire_cycle: u64,
    },
    /// Cancel a previously scheduled timer.
    CancelTimer {
        /// Timer event kind.
        kind: Soundboard26kTimer,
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

/// PC-9801-26K sound board: YM2203 (OPN) FM + SSG synthesis.
pub struct Soundboard26k {
    /// Current device state (saveable).
    pub state: Soundboard26kState,
    core: OpnFm<Ym2203>,
    action_buffer: Vec<Soundboard26kAction>,
}

impl Soundboard26k {
    /// Creates a new PC-9801-26K sound board instance.
    ///
    /// When `alternate_timers` is `true`, uses `FmTimer2A`/`FmTimer2B` event
    /// kinds instead of `FmTimerA`/`FmTimerB` (for dual-board configurations).
    pub fn new(cpu_clock_hz: u32, alternate_timers: bool) -> Self {
        let core = OpnFm::<Ym2203>::new(cpu_clock_hz, YM2203_CLOCK_HZ);
        let state = Soundboard26kState {
            alternate_timers,
            ..Default::default()
        };
        Self {
            state,
            core,
            action_buffer: Vec::new(),
        }
    }

    /// Turns the crossfade at the key-on of a sounding FM note on or off.
    pub fn set_fm_crossfade(&mut self, enabled: bool) {
        self.core.set_crossfade(enabled);
    }

    /// Captures complete board, YM2203, and stream state.
    pub fn capture_state(&self) -> Soundboard26kRuntimeState {
        Soundboard26kRuntimeState {
            board: self.save_state(),
            core: self.core.capture_state(),
        }
    }

    /// Restores complete board state without recreating the YM2203.
    pub fn restore_state(
        &mut self,
        state: Soundboard26kRuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        self.core.restore_state(state.core)?;
        self.state = state.board;
        self.action_buffer.clear();
        Ok(())
    }

    const fn timer_kind(&self, timer_id: u8) -> Soundboard26kTimer {
        match (self.state.alternate_timers, timer_id) {
            (true, 0) => Soundboard26kTimer::FmTimer2A,
            (true, _) => Soundboard26kTimer::FmTimer2B,
            (false, 0) => Soundboard26kTimer::FmTimerA,
            (false, _) => Soundboard26kTimer::FmTimerB,
        }
    }

    /// Returns the currently latched register address.
    pub fn address(&self) -> u8 {
        self.state.address
    }

    /// Returns the configured IRQ line number.
    pub fn irq_line(&self) -> u8 {
        self.state.irq_line
    }

    /// Sets the address latch to a specific value (used by ITF initialization).
    pub fn set_address(&mut self, address: u8) {
        self.state.address = address;
    }

    /// Reads the chip status register (port 0x0188 read).
    pub fn read_status(&mut self, current_cycle: u64) -> u8 {
        self.core.read_status(current_cycle)
    }

    /// Reads data from the currently addressed register (port 0x018A read).
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn read_data(&mut self, current_cycle: u64) -> u8 {
        self.core.read_data(current_cycle)
    }

    /// Writes the register address latch (port 0x0188 write).
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn write_address(&mut self, value: u8, current_cycle: u64) {
        self.state.address = value;
        self.core.write_address(value, current_cycle);
    }

    /// Writes data to the currently addressed register (port 0x018A write).
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn write_data(&mut self, value: u8, current_cycle: u64) {
        self.core.write_data(value, current_cycle);
    }

    /// Notifies the chip that a timer has expired.
    ///
    /// Caller must call `drain_actions()` afterward.
    pub fn timer_expired(&mut self, timer_id: u32, current_cycle: u64) {
        self.core.timer_expired(timer_id, current_cycle);
    }

    /// Drains pending actions from the chip.
    ///
    /// Returns actions the bus must process (timer scheduling and IRQ
    /// assertion/deassertion). Also updates `state.irq_asserted` internally.
    pub fn drain_actions(&mut self) -> &[Soundboard26kAction] {
        self.action_buffer.clear();

        // At most two timer actions; copy out to release the core borrow.
        let timers: [Option<FmTimerAction>; 2] = {
            let actions = self.core.drain_timers();
            let mut out = [None, None];
            for (slot, action) in out.iter_mut().zip(actions.iter()) {
                *slot = Some(*action);
            }
            out
        };
        for action in timers.into_iter().flatten() {
            match action {
                FmTimerAction::Cancel { timer_id } => {
                    self.action_buffer.push(Soundboard26kAction::CancelTimer {
                        kind: self.timer_kind(timer_id),
                    });
                }
                FmTimerAction::Schedule {
                    timer_id,
                    fire_cycle,
                } => {
                    self.action_buffer.push(Soundboard26kAction::ScheduleTimer {
                        kind: self.timer_kind(timer_id),
                        fire_cycle,
                    });
                }
            }
        }

        if let Some(asserted) = self.core.take_irq_change() {
            self.state.irq_asserted = asserted;
            if asserted {
                self.action_buffer.push(Soundboard26kAction::AssertIrq {
                    irq: self.state.irq_line,
                });
            } else {
                self.action_buffer.push(Soundboard26kAction::DeassertIrq {
                    irq: self.state.irq_line,
                });
            }
        }
        self.action_buffer.as_slice()
    }

    /// Writes the FM and SSG sound of the open block of `mixer`.
    pub fn write(&mut self, mixer: &mut StereoMixer, gain: f32) {
        self.core.write(mixer, gain);
    }

    /// Creates a snapshot of the current board state.
    pub fn save_state(&self) -> Soundboard26kState {
        let mut state = self.state.clone();
        state.busy_end_cycle = self.core.busy_end_cycle();
        state.irq_asserted = self.core.irq_asserted();
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_timer_a_schedules_with_board_event_kind() {
        let mut board = Soundboard26k::new(4_000_000, false);
        board.write_address(0x24, 0);
        board.write_data(0xFF, 0);
        board.write_address(0x25, 0);
        board.write_data(0x03, 0);
        board.write_address(0x27, 0);
        board.write_data(0x01, 0);
        let scheduled = board.drain_actions().iter().any(|a| {
            matches!(
                a,
                Soundboard26kAction::ScheduleTimer {
                    kind: Soundboard26kTimer::FmTimerA,
                    ..
                }
            )
        });
        assert!(scheduled, "timer A load maps to FmTimerA");
    }

    #[test]
    fn alternate_timers_use_secondary_event_kinds() {
        let mut board = Soundboard26k::new(4_000_000, true);
        board.write_address(0x24, 0);
        board.write_data(0xFF, 0);
        board.write_address(0x25, 0);
        board.write_data(0x03, 0);
        board.write_address(0x27, 0);
        board.write_data(0x01, 0);
        let scheduled = board.drain_actions().iter().any(|a| {
            matches!(
                a,
                Soundboard26kAction::ScheduleTimer {
                    kind: Soundboard26kTimer::FmTimer2A,
                    ..
                }
            )
        });
        assert!(scheduled, "alternate timers map timer A to FmTimer2A");
    }

    #[test]
    fn board_state_shows_the_busy_time_and_the_interrupt() {
        let mut board = Soundboard26k::new(3_993_600, false);
        board.write_address(0x28, 100);
        board.write_data(0xF0, 100);
        let saved = board.save_state();
        assert!(saved.busy_end_cycle > 100);
        assert_eq!(board.read_status(saved.busy_end_cycle - 1) & 0x80, 0x80);
        assert_eq!(board.read_status(saved.busy_end_cycle) & 0x80, 0);
        let mut restored = Soundboard26k::new(3_993_600, false);
        restored.restore_state(board.capture_state()).unwrap();
        assert_eq!(restored.save_state(), saved);
    }
}
