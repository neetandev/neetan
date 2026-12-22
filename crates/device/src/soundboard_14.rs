//! PC-9801-14 Music Generator sound board.
//!
//! The board combines:
//! - A single TMS3631-RI104 synthesizer (see [`tms3631`]).
//! - An 8255A PPI that writes channel keys via a handshake protocol on Port C.
//! - An 8253 PIT with only counter #2 accessible, wired through a strap
//!   switch to one of INT0/INT41/INT5/INT6 (default INT5 = IRQ 12).

mod tms3631;

use step_synthesis::{Clock, Rate, StereoMixer};
use tms3631::{Tms3631, Tms3631State};

save_state::runtime_state_enum! {
/// Timers exposed by the PC-9801-14 board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Soundboard14Timer {
    /// Counter 2 terminal count.
    Timer = 0,
}}

/// Default IRQ line: strap SW defaults to INT5 which maps to IRQ 12.
const DEFAULT_IRQ_LINE: u8 = 12;

/// Port 0x008E read: I/O-address DIP switch value (per undoc98).
const DIP_SWITCH_VALUE: u8 = 0x08;

/// Port 0x018E read: interrupt strap = INT5 (bits 7:6 = 10b, per undoc98).
const STRAP_SWITCH_VALUE: u8 = 0x80;

/// 8253 PIT counter #2 input clock: 1.9968 MHz / 8.
const PIT_CLOCK_HZ: u32 = 1_996_800 / 8;

/// Bit with the CE signal of the TMS3631 on port C.
const PORT_C_CHIP_ENABLE: u8 = 0x80;

/// Bit with the WCLK signal of the TMS3631 on port C.
const PORT_C_WRITE_CLOCK: u8 = 0x40;

/// Bits with the key data D6 to D1 of the TMS3631 on port C.
const PORT_C_KEY_DATA: u8 = 0x3F;

/// WCLK pulses of a write cycle with a key: CH1 to CH8 (Transistor Gijutsu June 1983, Figure 6,
/// p. 264).
const KEY_PULSES: u8 = 8;

/// Action the bus must process after a Soundboard14 operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Soundboard14Action {
    /// Schedule the 8253 counter #2 to fire at the given CPU cycle.
    ScheduleTimer {
        /// Timer event kind.
        kind: Soundboard14Timer,
        /// Absolute CPU cycle when the timer should fire.
        fire_cycle: u64,
    },
    /// Cancel the previously scheduled timer.
    CancelTimer {
        /// Timer event kind.
        kind: Soundboard14Timer,
    },
    /// Request an interrupt with a rising edge on an IRQ line of the PIC.
    AssertIrq {
        /// IRQ line number.
        irq: u8,
    },
}

impl save_state::StateEncode for Soundboard14Action {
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
        }
    }
}

impl save_state::StateDecode for Soundboard14Action {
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
            _ => Err(save_state::StateDecodeError::InvalidTag),
        }
    }
}

save_state::runtime_state! {
/// Authoritative Port C handshake state.
///
/// Port C on the 8255A PPI carries bit 7 = CE, bit 6 = WCLK, bits 5:0 = key
/// data. The TMS3631 latches one channel per WCLK pulse, starting from CH1
/// when CE goes high. The first eight pulses of a write cycle give the keys of CH1
/// to CH8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PortCState {
    /// Last value written to Port C (bit 7 = CE, bit 6 = WCLK).
    pub last: u8,
    /// Channel index currently addressed for the next write. It is the number of
    /// counted WCLK pulses of the write cycle. The value 8 blocks all further
    /// pulses until CE is low.
    ///
    /// Every falling edge of WCLK counts, with one exception. When CE rises with
    /// WCLK high and the next write lowers WCLK, this edge latches the key of CH1
    /// and does not count. Such a program violates the setup time of CE of 3 us
    /// (Table 3, p. 263).
    pub channel: u8,
    /// Whether the next write latches a key. The rising edge of CE and the falling
    /// edges of the first seven WCLK pulses set it.
    pub latch_armed: bool,
}}

save_state::runtime_state! {
/// Authoritative board PIT state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pit8253State {
    /// Control-word register (from 0x018E writes). 0 means no mode loaded.
    pub control: u8,
    /// Current reload value (16-bit).
    pub reload: u16,
    /// Next byte of the reload being assembled (LSB then MSB).
    pub writing_msb_next: bool,
    /// Whether the counter is actively counting.
    pub running: bool,
    /// CPU cycle the counter was most recently loaded/fired at.
    pub start_cycle: u64,
    /// Current CPU-clock frequency (needed to convert PIT ticks to cycles).
    pub cpu_clock_hz: u32,
}}

save_state::runtime_state! {
/// Register and timer state of the PC-9801-14 board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Soundboard14State {
    /// 8255A Port A (envelope 1 latch; otherwise unused).
    pub port_a: u8,
    /// 8255A Port B (envelope 2 latch; otherwise unused).
    pub port_b: u8,
    /// 8255A Port C handshake state.
    pub port_c: PortCState,
    /// 8255A mode register latch (0x008E writes).
    pub ppi_mode: u8,
    /// Latched 6-bit keys for each of the 8 channels.
    pub keys: [u8; 8],
    /// 8253 counter #2 state.
    pub pit: Pit8253State,
    /// IRQ line on the PIC.
    pub irq_line: u8,
}}

save_state::runtime_state! {
/// Complete PC-9801-14 synthesis and pending-action state.
#[derive(Debug, Clone, PartialEq)]
pub struct Soundboard14RuntimeState {
    board: Soundboard14State,
    chip: Tms3631State,
    cpu_clock_hz: u32,
    pending_actions: Vec<Soundboard14Action>,
}}

impl Default for Soundboard14State {
    fn default() -> Self {
        Self {
            port_a: 0,
            port_b: 0,
            port_c: PortCState::default(),
            ppi_mode: 0,
            keys: [0; 8],
            pit: Pit8253State::default(),
            irq_line: DEFAULT_IRQ_LINE,
        }
    }
}

/// PC-9801-14 Music Generator Board.
pub struct Soundboard14 {
    /// Current state (saveable).
    pub state: Soundboard14State,
    chip: Tms3631,
    cpu_clock_hz: u32,
    /// Actions accumulated by port writes since the last `drain_actions()`.
    pending_actions: Vec<Soundboard14Action>,
    /// Reusable buffer returned by `drain_actions()`. Cleared on entry of
    /// each `drain_actions()` call so the slice reflects only new events.
    action_buffer: Vec<Soundboard14Action>,
}

impl Soundboard14 {
    /// Creates a new board instance for the given CPU clock.
    pub fn new(cpu_clock_hz: u32) -> Self {
        let mut state = Soundboard14State::default();
        state.pit.cpu_clock_hz = cpu_clock_hz;
        Self {
            state,
            chip: Tms3631::new(Clock::new(Rate::from_hertz(cpu_clock_hz))),
            cpu_clock_hz,
            pending_actions: Vec::new(),
            action_buffer: Vec::new(),
        }
    }

    /// Captures phases, registers, timing, waiting sound changes, and pending actions.
    pub fn capture_state(&self) -> Soundboard14RuntimeState {
        Soundboard14RuntimeState {
            board: self.state.clone(),
            chip: self.chip.capture_state(),
            cpu_clock_hz: self.cpu_clock_hz,
            pending_actions: self.pending_actions.clone(),
        }
    }

    /// Restores a complete state. The board keeps its own state on an error.
    pub fn restore_state(
        &mut self,
        state: Soundboard14RuntimeState,
    ) -> Result<(), save_state::StateValidationError> {
        if state.cpu_clock_hz != self.cpu_clock_hz
            || state.board.pit.cpu_clock_hz != self.cpu_clock_hz
            || state.board.port_c.channel > KEY_PULSES
            || state.board.port_c.latch_armed && state.board.port_c.channel == KEY_PULSES
        {
            return Err(save_state::StateValidationError::new(
                "PC-9801-14 configuration or channel state differs",
            ));
        }
        self.chip.restore_state(state.chip)?;
        self.state = state.board;
        self.pending_actions = state.pending_actions;
        self.action_buffer.clear();
        Ok(())
    }

    /// Returns the configured IRQ line number.
    pub fn irq_line(&self) -> u8 {
        self.state.irq_line
    }

    /// Read 0x0088 / 0x008A / 0x008C: PPI Port A / B / C latched values.
    pub fn read_port_a(&self) -> u8 {
        self.state.port_a
    }

    /// Read Port B latch (0x008A).
    pub fn read_port_b(&self) -> u8 {
        self.state.port_b
    }

    /// Read Port C latch (0x008C).
    pub fn read_port_c(&self) -> u8 {
        self.state.port_c.last
    }

    /// Read 0x008E: fixed DIP-switch value (undoc98).
    pub fn read_dip_switch(&self) -> u8 {
        DIP_SWITCH_VALUE
    }

    /// Read 0x018E: fixed strap-switch value (INT5 by default).
    pub fn read_strap_switch(&self) -> u8 {
        STRAP_SWITCH_VALUE
    }

    /// Write 0x0088: latch 8255A Port A (envelope 1). No audible effect.
    pub fn write_port_a(&mut self, value: u8) {
        self.state.port_a = value;
    }

    /// Write 0x008A: latch 8255A Port B (envelope 2). No audible effect.
    pub fn write_port_b(&mut self, value: u8) {
        self.state.port_b = value;
    }

    /// Write 0x008C at `current_cycle`: run the TMS3631 key-write handshake,
    /// latching the current channel's key when a valid WCLK strobe arrives.
    ///
    /// Protocol of the chip (Transistor Gijutsu June 1983, pp. 262-265,
    /// Figures 6 to 8):
    /// 1. CE = L clears the channel counter and blocks WCLK. CE = H starts a
    ///    write cycle.
    /// 2. The host sets the key data and gives a pulse on WCLK. The pulses 1 to 8
    ///    latch the keys of CH1 to CH8 in this order.
    /// 3. The ninth pulse is the SYNC signal. Its data is "don't care" (Figure 6).
    ///    It starts the TOS and the dividers after power on. The sound protector
    ///    keeps the chip silent before it. Later write cycles need no SYNC.
    /// 4. CE = L ends the cycle. The host can end it after any channel.
    ///
    /// The program in Figure 17 (p. 271, INIT) starts the chip with nine pulses and
    /// the key 0. All its later write cycles have eight pulses (SET).
    ///
    /// The model arms the latch at the rising edge of CE and at the falling edges of
    /// the first seven WCLK pulses. The first write after that gives the key. The
    /// channel counter stays at 8 after the eighth pulse. The SYNC pulse and all
    /// further pulses change no key until CE is low.
    ///
    /// Assumptions of the model without a source in the datasheet:
    ///
    /// - The pulses after the ninth one have no effect. The chip counts the pulses in
    ///   four bits (Figure 2, p. 262). The article does not describe a tenth pulse.
    /// - The sound needs no SYNC. The model leaves out the silence before the first
    ///   SYNC pulse. The dividers run from the reset on.
    pub fn write_port_c(&mut self, value: u8, current_cycle: u64) {
        let previous = self.state.port_c.last;
        let ce_high = value & PORT_C_CHIP_ENABLE != 0;
        let ce_previously_high = previous & PORT_C_CHIP_ENABLE != 0;
        let wclk_high = value & PORT_C_WRITE_CLOCK != 0;
        let wclk_previously_high = previous & PORT_C_WRITE_CLOCK != 0;
        let key = value & PORT_C_KEY_DATA;

        if ce_high {
            let channel = self.state.port_c.channel;
            if !ce_previously_high {
                // CE rising edge: start write cycle at CH1.
                self.state.port_c.latch_armed = true;
                self.state.port_c.channel = 0;
            } else if self.state.port_c.latch_armed {
                // First sample with the latch armed: write to current channel.
                self.state.port_c.latch_armed = false;
                if let Some(latch) = self.state.keys.get_mut(usize::from(channel)) {
                    *latch = key;
                    self.chip.set_key(channel, key, current_cycle);
                }
            } else if !wclk_high && wclk_previously_high && channel < KEY_PULSES {
                // WCLK falling edge: advance to the next channel and re-arm.
                self.state.port_c.channel = channel + 1;
                self.state.port_c.latch_armed = channel + 1 < KEY_PULSES;
            }
        }

        self.state.port_c.last = value;
    }

    /// Write 0x008E: 8255A mode register. Hardware-wise this (re)configures
    /// the PPI's port directions.
    pub fn write_ppi_mode(&mut self, value: u8) {
        self.state.ppi_mode = value;
    }

    /// Write 0x0188 / 0x018A at `current_cycle`: TMS3631 channel-enable mask.
    pub fn write_enable_mask(&mut self, value: u8, current_cycle: u64) {
        self.chip.set_enable(value, current_cycle);
    }

    /// Read 0x0188 / 0x018A: current channel-enable mask (write-only on the real board).
    pub fn read_enable_mask(&self) -> u8 {
        self.chip.enable_mask()
    }

    /// Read 0x018C: the current 8253 counter #2 value.
    pub fn read_pit_counter(&self) -> u8 {
        // We return open-bus value as is NP21W doing.
        0xFF
    }

    /// Write 0x018C: reload the 8253 counter #2 (LSB then MSB).
    pub fn write_pit_counter(&mut self, value: u8, current_cycle: u64) {
        if self.state.pit.writing_msb_next {
            self.state.pit.reload = (self.state.pit.reload & 0x00FF) | (u16::from(value) << 8);
            self.state.pit.writing_msb_next = false;
            self.start_pit(current_cycle);
        } else {
            self.state.pit.reload = (self.state.pit.reload & 0xFF00) | u16::from(value);
            self.state.pit.writing_msb_next = true;
            // If the control word loaded mode + RL=LSB only, the timer
            // starts on this write. Otherwise it waits for the MSB.
            let rl_bits = (self.state.pit.control >> 4) & 0x03;
            if rl_bits == 0x01 {
                self.start_pit(current_cycle);
            }
        }
    }

    /// Write 0x018E: 8253 control-word register.
    ///
    /// Format: `SC[7:6] RL[5:4] M[3:1] BCD[0]`.
    pub fn write_pit_control(&mut self, value: u8, _current_cycle: u64) {
        self.state.pit.control = value;
        self.state.pit.writing_msb_next = false;
        self.state.pit.reload = 0;
        self.state.pit.running = false;
        // Cancel any previously scheduled event until the counter is reloaded.
        self.pending_actions.push(Soundboard14Action::CancelTimer {
            kind: Soundboard14Timer::Timer,
        });
    }

    /// Handles the terminal count of counter #2.
    ///
    /// The output of the counter drives the IRQ line without a latch on the board. Every
    /// terminal count gives a rising edge and a new interrupt request.
    pub fn timer_expired(&mut self, current_cycle: u64) {
        self.pending_actions.push(Soundboard14Action::AssertIrq {
            irq: self.state.irq_line,
        });
        // Mode 2 (rate generator) and mode 3 (square wave) are periodic.
        let mode = (self.state.pit.control >> 1) & 0x07;
        let periodic = matches!(mode, 2 | 3 | 6 | 7);
        if periodic {
            self.start_pit(current_cycle);
        } else {
            self.state.pit.running = false;
        }
    }

    fn start_pit(&mut self, current_cycle: u64) {
        let reload = if self.state.pit.reload == 0 {
            0x10000u64
        } else {
            u64::from(self.state.pit.reload)
        };
        let cpu_ticks = reload * u64::from(self.cpu_clock_hz) / u64::from(PIT_CLOCK_HZ);
        self.state.pit.start_cycle = current_cycle;
        self.state.pit.running = true;
        self.pending_actions
            .push(Soundboard14Action::ScheduleTimer {
                kind: Soundboard14Timer::Timer,
                fire_cycle: current_cycle.saturating_add(cpu_ticks),
            });
    }

    /// Drain accumulated actions for the bus to apply.
    ///
    /// Returns a borrow of the reused `action_buffer`; the buffer is cleared
    /// on entry and refilled from `pending_actions`, matching the
    /// non-allocating pattern used by the 26K/86 boards.
    pub fn drain_actions(&mut self) -> &[Soundboard14Action] {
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
        self.chip.write(mixer);
    }

    /// Creates a snapshot of the bus and timer state.
    pub fn save_state(&self) -> Soundboard14State {
        self.state.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU_CLOCK: u32 = 10_000_000;

    /// Gives a WCLK pulse for each key. The data is stable before, during and after the pulse
    /// (Figure 8, p. 264).
    fn give_pulses(board: &mut Soundboard14, keys: &[u8]) {
        for key in keys {
            board.write_port_c(0x80 | key, 0);
            board.write_port_c(0xC0 | key, 0);
            board.write_port_c(0x80 | key, 0);
        }
    }

    /// Runs a write cycle with a WCLK pulse for each key.
    fn run_write_cycle(board: &mut Soundboard14, keys: &[u8]) {
        board.write_port_c(0x80, 0);
        give_pulses(board, keys);
        board.write_port_c(0x00, 0);
    }

    #[test]
    fn port_c_handshake_programs_each_channel_sequentially() {
        let mut board = Soundboard14::new(CPU_CLOCK);

        // CE rising: latch armed, channel reset to 0.
        board.write_port_c(0x80, 0); // CE high, WCLK low, key=0
        // Next write with CE still high: latch key into CH0.
        let key0 = (3u8 << 4) | 10; // top octave A
        board.write_port_c(0x80 | key0, 0);
        assert_eq!(board.state.keys[0], key0);

        // Toggle WCLK high then low to advance to CH1.
        board.write_port_c(0xC0, 0); // WCLK rising (bit 6 on)
        board.write_port_c(0x80, 0); // WCLK falling -> advance channel to 1
        let key1 = (3u8 << 4) | 1; // top octave C
        board.write_port_c(0x80 | key1, 0);
        assert_eq!(board.state.keys[1], key1);
    }

    #[test]
    fn sync_pulse_and_later_pulses_change_no_key() {
        const KEYS: [u8; 8] = [0x31, 0x32, 0x23, 0x24, 0x15, 0x16, 0x07, 0x3D];
        for sync_data in 0..=0x3F {
            let mut board = Soundboard14::new(CPU_CLOCK);
            run_write_cycle(&mut board, &[&KEYS[..], &[sync_data]].concat());
            assert_eq!(board.state.keys, KEYS);

            // Further pulses of a cycle without the end of CE.
            board.write_port_c(0x80, 0);
            give_pulses(&mut board, &KEYS);
            give_pulses(&mut board, &[sync_data; 20]);
            assert_eq!(board.state.keys, KEYS);
            // The data changes while WCLK is high.
            board.write_port_c(0xC0, 0);
            board.write_port_c(0xC0 | sync_data, 0);
            board.write_port_c(0x80, 0);
            assert_eq!(board.state.keys, KEYS);
        }
    }

    #[test]
    fn write_cycle_after_the_sync_starts_at_channel_1() {
        const FIRST: [u8; 9] = [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x3F];
        const SECOND: [u8; 8] = [0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28];
        let mut board = Soundboard14::new(CPU_CLOCK);
        run_write_cycle(&mut board, &FIRST);
        assert_eq!(board.state.keys, FIRST[..8]);
        run_write_cycle(&mut board, &SECOND);
        assert_eq!(board.state.keys, SECOND);
    }

    #[test]
    fn short_write_cycles_end_after_any_channel() {
        const OLD_KEY: u8 = 0x0C;
        for count in 0..=8 {
            let mut board = Soundboard14::new(CPU_CLOCK);
            run_write_cycle(&mut board, &[OLD_KEY; 8]);
            let keys: Vec<u8> = (0x21..).take(count).collect();
            run_write_cycle(&mut board, &keys);
            assert_eq!(board.state.keys[..count], keys);
            assert!(board.state.keys[count..].iter().all(|key| *key == OLD_KEY));
            // The next cycle starts at CH1 again.
            run_write_cycle(&mut board, &[0x3D]);
            assert_eq!(board.state.keys[0], 0x3D);
            assert_eq!(
                board.state.keys[1..],
                [&keys, &[OLD_KEY; 8][..]].concat()[1..8]
            );
        }
    }

    #[test]
    fn datasheet_program_initializes_and_plays() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        run_write_cycle(&mut board, &[0x2A; 8]);
        // Figure 17 (p. 271), INIT: OUT 80H, 9 times OUT 0C0H and OUT 80H, OUT 0.
        board.write_port_c(0x80, 0);
        for _ in 0..9 {
            board.write_port_c(0xC0, 0);
            board.write_port_c(0x80, 0);
        }
        board.write_port_c(0x00, 0);
        assert_eq!(board.state.keys, [0; 8]);

        // SET: OUT 80H, a pulse with the key 0 for CH1, then 7 notes from the buffer.
        const NOTES: [u8; 7] = [0x21, 0x25, 0x28, 0x31, 0x00, 0x3D, 0x0A];
        board.write_port_c(0x80, 0);
        board.write_port_c(0xC0, 0);
        board.write_port_c(0x80, 0);
        give_pulses(&mut board, &NOTES);
        assert_eq!(board.state.keys[0], 0);
        assert_eq!(board.state.keys[1..], NOTES);
    }

    #[test]
    fn restored_board_continues_after_the_eighth_pulse() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        board.write_port_c(0x80, 0);
        give_pulses(&mut board, &[0x2A; 8]);
        let state = board.capture_state();

        let mut restored = Soundboard14::new(CPU_CLOCK);
        assert!(restored.restore_state(state.clone()).is_ok());
        give_pulses(&mut restored, &[0x3F]);
        assert_eq!(restored.state.keys, [0x2A; 8]);

        let mut ninth_channel = state.clone();
        ninth_channel.board.port_c.channel = 9;
        let mut armed = state;
        armed.board.port_c.latch_armed = true;
        for invalid in [ninth_channel, armed] {
            assert!(restored.restore_state(invalid).is_err());
        }
    }

    #[test]
    fn read_ports_return_expected_values() {
        let board = Soundboard14::new(CPU_CLOCK);
        assert_eq!(board.read_dip_switch(), 0x08);
        assert_eq!(board.read_strap_switch(), 0x80);
        assert_eq!(board.read_enable_mask(), 0);
    }

    #[test]
    fn enable_mask_round_trip() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        board.write_enable_mask(0x5A, 0);
        assert_eq!(board.read_enable_mask(), 0x5A);
    }

    #[test]
    fn write_control_cancels_scheduled_timer() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        board.write_pit_control(0xB6, 0);
        let actions = board.drain_actions();
        assert_eq!(
            actions,
            vec![Soundboard14Action::CancelTimer {
                kind: Soundboard14Timer::Timer
            }]
        );
    }

    #[test]
    fn program_mode3_schedules_timer() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        board.write_pit_control(0xB6, 0); // mode 3, LSB then MSB
        let _ = board.drain_actions();
        board.write_pit_counter(0xFF, 0); // LSB
        board.write_pit_counter(0xFF, 0); // MSB -> should schedule
        let actions = board.drain_actions();
        assert!(matches!(
            actions.last(),
            Some(Soundboard14Action::ScheduleTimer {
                kind: Soundboard14Timer::Timer,
                ..
            })
        ));
    }

    #[test]
    fn every_terminal_count_asserts_irq_and_reschedules_in_mode3() {
        let mut board = Soundboard14::new(CPU_CLOCK);
        board.write_pit_control(0xB6, 0); // mode 3, LSB then MSB
        let _ = board.drain_actions();
        board.write_pit_counter(0xFF, 0);
        board.write_pit_counter(0xFF, 0);
        let _ = board.drain_actions();

        for cycle in [1_000_000, 2_000_000, 3_000_000] {
            board.timer_expired(cycle);
            assert!(matches!(
                board.drain_actions(),
                [
                    Soundboard14Action::AssertIrq { irq: 12 },
                    Soundboard14Action::ScheduleTimer { .. }
                ]
            ));
        }
    }
    #[test]
    fn count_zero_repeats_with_a_period_of_65536_clocks() {
        let mut board = Soundboard14::new(PIT_CLOCK_HZ);
        board.write_pit_control(0xB6, 0); // mode 3, LSB then MSB
        board.write_pit_counter(0x00, 0);
        board.write_pit_counter(0x00, 0);
        let _ = board.drain_actions();

        for period in 1..=3 {
            board.timer_expired(period * 0x10000);
            assert_eq!(
                board.drain_actions().last(),
                Some(&Soundboard14Action::ScheduleTimer {
                    kind: Soundboard14Timer::Timer,
                    fire_cycle: (period + 1) * 0x10000,
                })
            );
        }
    }
}
