//! FM Towns game port (I/O 0x04D0/0x04D2/0x04D6).
//!
//! Port 0 (0x04D0) carries a 2/6-button pad; port 1 (0x04D2) carries the
//! MSX-style relative mouse or a second pad. The output port (0x04D6) drives
//! each port's COM strobe and trigger lines.
//!
//! The mouse reports a signed 8-bit X/Y delta as four nibbles clocked out by
//! toggling the COM line: X-high, X-low, Y-high, Y-low. The rising COM edge that
//! enters X-high latches the movement, and the rest of the accumulated movement
//! waits for the next cycle. An idle gap restarts the cycle. The pad reports its
//! directions and buttons active-low. The 6-button pad multiplexes the extra
//! buttons on the COM line.

use common::JoystickState;

/// Type of the digital pads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TownsPadType {
    /// Two-button pad.
    #[default]
    TwoButton,
    /// Six-button pad with multiplexed extra buttons.
    SixButton,
}

impl std::str::FromStr for TownsPadType {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.to_ascii_lowercase().as_str() {
            "2" | "2button" | "two" => Ok(Self::TwoButton),
            "6" | "6button" | "six" => Ok(Self::SixButton),
            _ => Err(format!(
                "unknown FM Towns pad type '{text}', expected 2 or 6"
            )),
        }
    }
}

/// Reset-to-first-nibble timeout: an idle gap returns the read state to X-high.
const MOUSE_RESET_TIMEOUT_NANOS: u64 = 1_000_000;
/// Number of nanoseconds in one second.
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Mouse nibble read phases, advanced by COM toggles.
const MOUSE_STATE_X_HIGH: u8 = 0;
const MOUSE_STATE_X_LOW: u8 = 1;
const MOUSE_STATE_Y_HIGH: u8 = 2;
const MOUSE_STATE_Y_LOW: u8 = 3;

/// Read-data bits.
const BIT_COM: u8 = 0x40;
const BIT_BUTTON_LEFT: u8 = 0x10;
const BIT_BUTTON_RIGHT: u8 = 0x20;
const NIBBLE_MASK: u8 = 0x0F;
/// Base mask applied before the trigger lines gate the button bits.
const READ_BUTTON_GATE_BASE: u8 = 0xCF;

/// Output-port bit assignments (0x04D6 write).
const OUTPUT_PORT0_COM: u8 = 0x10;
const OUTPUT_PORT1_COM: u8 = 0x20;
const OUTPUT_TRIG_MASK: u8 = 0x03;
const OUTPUT_PORT0_TRIG_SHIFT: u8 = 0;
const OUTPUT_PORT1_TRIG_SHIFT: u8 = 2;

/// Pad read-data bits (active low: a released input reads 1).
const PAD_UP: u8 = 0x01;
const PAD_DOWN: u8 = 0x02;
const PAD_LEFT: u8 = 0x04;
const PAD_RIGHT: u8 = 0x08;
const PAD_BUTTON_A: u8 = 0x10;
const PAD_BUTTON_B: u8 = 0x20;
const PAD_COM_ECHO: u8 = 0x40;
const PAD_SIXBUTTON: u8 = 0x80;
/// All four directions plus the two face buttons.
const PAD_DIRECTION_BUTTON_MASK: u8 = 0x3F;
/// Base mask before the trigger lines gate the two face-button bits.
const PAD_BUTTON_GATE_BASE: u8 = 0xCF;
/// Run/Start forces the left+right lines; Select forces up+down.
const PAD_RUN_CHORD: u8 = PAD_LEFT | PAD_RIGHT;
const PAD_SELECT_CHORD: u8 = PAD_UP | PAD_DOWN;

/// Extra 6-button pad bits, read while COM is high.
const PAD_BUTTON_Z: u8 = 0x01;
const PAD_BUTTON_Y: u8 = 0x02;
const PAD_BUTTON_X: u8 = 0x04;
const PAD_BUTTON_C: u8 = 0x08;

save_state::runtime_state! {
/// Authoritative input and handshake state of one FM Towns pad port.
#[derive(Clone)]
struct TownsPadPortState {
    kind: u8,
    buttons: [bool; 12],
    com: bool,
    trigger: u8,
}}

save_state::runtime_state! {
/// Authoritative movement and handshake state of one FM Towns mouse port.
#[derive(Clone)]
struct TownsMousePortState {
    com: bool,
    trigger: u8,
    state: u8,
    accumulator_x: i32,
    accumulator_y: i32,
    latched_x: u8,
    latched_y: u8,
    button_left: bool,
    button_right: bool,
    last_access_cycle: u64,
}}

save_state::runtime_state! {
/// Authoritative FM Towns pad and relative mouse state.
#[derive(Clone)]
pub struct TownsGamePortState {
    pad: TownsPadPortState,
    second_pad: TownsPadPortState,
    second_pad_connected: bool,
    mouse: TownsMousePortState,
    output_latch: u8,
    reset_timeout_cycles: u64,
}}

/// A digital pad on a game port.
struct PadPort {
    kind: TownsPadType,
    state: JoystickState,
    com: bool,
    trigger: u8,
}

impl PadPort {
    fn new() -> Self {
        Self {
            kind: TownsPadType::default(),
            state: JoystickState::default(),
            com: false,
            trigger: 0,
        }
    }

    /// Captures the pad type, the pressed controls and the driven lines.
    fn capture_state(&self) -> TownsPadPortState {
        let input = self.state;
        TownsPadPortState {
            kind: match self.kind {
                TownsPadType::TwoButton => 0,
                TownsPadType::SixButton => 1,
            },
            buttons: [
                input.up,
                input.down,
                input.left,
                input.right,
                input.trigger1,
                input.trigger2,
                input.button_c,
                input.button_x,
                input.button_y,
                input.button_z,
                input.run,
                input.select,
            ],
            com: self.com,
            trigger: self.trigger,
        }
    }

    /// Creates the pad of a captured state.
    fn from_state(state: &TownsPadPortState) -> Result<Self, save_state::StateValidationError> {
        let kind = match state.kind {
            0 => TownsPadType::TwoButton,
            1 => TownsPadType::SixButton,
            _ => {
                return Err(save_state::StateValidationError::new(
                    "FM Towns pad type is invalid",
                ));
            }
        };
        if state.trigger > OUTPUT_TRIG_MASK {
            return Err(save_state::StateValidationError::new(
                "FM Towns game port state is invalid",
            ));
        }
        let buttons = state.buttons;
        Ok(Self {
            kind,
            state: JoystickState {
                up: buttons[0],
                down: buttons[1],
                left: buttons[2],
                right: buttons[3],
                trigger1: buttons[4],
                trigger2: buttons[5],
                button_c: buttons[6],
                button_x: buttons[7],
                button_y: buttons[8],
                button_z: buttons[9],
                run: buttons[10],
                select: buttons[11],
            },
            com: state.com,
            trigger: state.trigger,
        })
    }

    /// Latches the COM strobe and trigger lines driven by the output port.
    fn write(&mut self, com: bool, trigger: u8) {
        self.com = com;
        self.trigger = trigger;
    }

    /// Reads the pad byte for the current COM/trigger lines.
    fn read(&self) -> u8 {
        match self.kind {
            TownsPadType::TwoButton => self.read_two_button(),
            TownsPadType::SixButton => self.read_six_button(),
        }
    }

    /// 2-button pad: directions (with Run/Select chords) and A/B active-low, the
    /// face buttons gated by the trigger lines. Bit 0 is up and bit 1 is down
    /// (swapped vs the databook, per the Errata).
    fn read_two_button(&self) -> u8 {
        let mut data = PAD_DIRECTION_BUTTON_MASK;
        if self.com {
            data |= PAD_COM_ECHO;
        }
        if self.state.up {
            data &= !PAD_UP;
        }
        if self.state.down {
            data &= !PAD_DOWN;
        }
        if self.state.left {
            data &= !PAD_LEFT;
        }
        if self.state.right {
            data &= !PAD_RIGHT;
        }
        if self.state.run {
            data &= !PAD_RUN_CHORD;
        }
        if self.state.select {
            data &= !PAD_SELECT_CHORD;
        }
        if self.state.trigger1 {
            data &= !PAD_BUTTON_A;
        }
        if self.state.trigger2 {
            data &= !PAD_BUTTON_B;
        }
        data & (PAD_BUTTON_GATE_BASE | (self.trigger << 4))
    }

    /// 6-button pad: COM low reports the 2-button layout (with Run/Select
    /// chords); COM high reports the extra buttons Z/Y/X/C. Bit 7 is always set
    /// so software can distinguish it from a 2-button pad.
    fn read_six_button(&self) -> u8 {
        let mut pressed = 0u8;
        if self.com {
            if self.state.button_z {
                pressed |= PAD_BUTTON_Z;
            }
            if self.state.button_y {
                pressed |= PAD_BUTTON_Y;
            }
            if self.state.button_x {
                pressed |= PAD_BUTTON_X;
            }
            if self.state.button_c {
                pressed |= PAD_BUTTON_C;
            }
        } else {
            if self.state.up {
                pressed |= PAD_UP;
            }
            if self.state.down {
                pressed |= PAD_DOWN;
            }
            if self.state.left {
                pressed |= PAD_LEFT;
            }
            if self.state.right {
                pressed |= PAD_RIGHT;
            }
            if self.state.run {
                pressed |= PAD_RUN_CHORD;
            }
            if self.state.select {
                pressed |= PAD_SELECT_CHORD;
            }
        }
        if self.state.trigger1 {
            pressed |= PAD_BUTTON_A;
        }
        if self.state.trigger2 {
            pressed |= PAD_BUTTON_B;
        }
        let mut data = (!pressed) & PAD_DIRECTION_BUTTON_MASK;
        if self.com {
            data |= PAD_COM_ECHO;
        }
        data | PAD_SIXBUTTON
    }
}

/// MSX-style relative mouse on game port 1.
struct MousePort {
    com: bool,
    trigger: u8,
    state: u8,
    accumulator_x: i32,
    accumulator_y: i32,
    latched_x: u8,
    latched_y: u8,
    button_left: bool,
    button_right: bool,
    last_access_cycle: u64,
}

impl MousePort {
    fn new() -> Self {
        Self {
            com: false,
            trigger: 0,
            state: MOUSE_STATE_Y_LOW,
            accumulator_x: 0,
            accumulator_y: 0,
            latched_x: 0,
            latched_y: 0,
            button_left: false,
            button_right: false,
            last_access_cycle: 0,
        }
    }

    /// Starts a new nibble cycle: selects X-high and latches the movement.
    fn start_cycle(&mut self) {
        self.state = MOUSE_STATE_X_HIGH;
        self.latched_x = clamp_to_signed_byte(self.accumulator_x);
        self.latched_y = clamp_to_signed_byte(self.accumulator_y);
        self.accumulator_x -= i32::from(self.latched_x as i8);
        self.accumulator_y -= i32::from(self.latched_y as i8);
    }

    /// Advances the nibble read state on a COM edge. A write after an idle gap
    /// restarts the cycle: COM high selects X-high at once, and COM low waits in
    /// Y-low for the rising edge that selects X-high.
    fn write(&mut self, now: u64, com: bool, trigger: u8, reset_timeout_cycles: u64) {
        if now.saturating_sub(self.last_access_cycle) > reset_timeout_cycles {
            if com {
                self.start_cycle();
            } else {
                self.state = MOUSE_STATE_Y_LOW;
            }
        } else if self.com != com {
            match self.state {
                MOUSE_STATE_X_HIGH | MOUSE_STATE_Y_HIGH if !com => self.state += 1,
                MOUSE_STATE_X_LOW if com => self.state += 1,
                MOUSE_STATE_Y_LOW if com => self.start_cycle(),
                _ => {}
            }
        }
        self.com = com;
        self.trigger = trigger;
        self.last_access_cycle = now;
    }

    /// Reads the current nibble plus the COM and button bits. A read after an
    /// idle gap restarts the cycle at X-high.
    fn read(&mut self, now: u64, reset_timeout_cycles: u64) -> u8 {
        let mut data = 0;
        if self.com {
            data |= BIT_COM;
        }
        if now.saturating_sub(self.last_access_cycle) > reset_timeout_cycles
            && self.state != MOUSE_STATE_X_HIGH
        {
            self.start_cycle();
        }
        if !self.button_left {
            data |= BIT_BUTTON_LEFT;
        }
        if !self.button_right {
            data |= BIT_BUTTON_RIGHT;
        }
        match self.state {
            MOUSE_STATE_X_HIGH => data |= (self.latched_x >> 4) & NIBBLE_MASK,
            MOUSE_STATE_X_LOW => data |= self.latched_x & NIBBLE_MASK,
            MOUSE_STATE_Y_HIGH => data |= (self.latched_y >> 4) & NIBBLE_MASK,
            MOUSE_STATE_Y_LOW => data |= self.latched_y & NIBBLE_MASK,
            _ => data |= NIBBLE_MASK,
        }
        data &= READ_BUTTON_GATE_BASE | (self.trigger << 4);
        self.last_access_cycle = now;
        data
    }
}

/// FM Towns game port.
pub struct TownsGamePort {
    /// The pad on game port 0.
    pad: PadPort,
    /// The pad for game port 1.
    second_pad: PadPort,
    /// Whether game port 1 carries the second pad. It carries the mouse
    /// otherwise.
    second_pad_connected: bool,
    mouse: MousePort,
    output_latch: u8,
    reset_timeout_cycles: u64,
}

impl TownsGamePort {
    /// Creates the game port for the given CPU clock (used for the mouse timeout).
    pub fn new(cpu_clock_hz: u32) -> Self {
        let reset_timeout_cycles =
            (u64::from(cpu_clock_hz) * MOUSE_RESET_TIMEOUT_NANOS / NANOS_PER_SECOND).max(1);
        Self {
            pad: PadPort::new(),
            second_pad: PadPort::new(),
            second_pad_connected: false,
            mouse: MousePort::new(),
            output_latch: 0,
            reset_timeout_cycles,
        }
    }

    /// Captures the pad multiplexer and relative mouse nibble phase.
    pub fn capture_state(&self) -> TownsGamePortState {
        TownsGamePortState {
            pad: self.pad.capture_state(),
            second_pad: self.second_pad.capture_state(),
            second_pad_connected: self.second_pad_connected,
            mouse: TownsMousePortState {
                com: self.mouse.com,
                trigger: self.mouse.trigger,
                state: self.mouse.state,
                accumulator_x: self.mouse.accumulator_x,
                accumulator_y: self.mouse.accumulator_y,
                latched_x: self.mouse.latched_x,
                latched_y: self.mouse.latched_y,
                button_left: self.mouse.button_left,
                button_right: self.mouse.button_right,
                last_access_cycle: self.mouse.last_access_cycle,
            },
            output_latch: self.output_latch,
            reset_timeout_cycles: self.reset_timeout_cycles,
        }
    }

    /// Restores the pad multiplexer and relative mouse nibble phase.
    pub fn restore_state(
        &mut self,
        state: TownsGamePortState,
    ) -> Result<(), save_state::StateValidationError> {
        let pad = PadPort::from_state(&state.pad)?;
        let second_pad = PadPort::from_state(&state.second_pad)?;
        if state.mouse.trigger > 3
            || state.mouse.state > MOUSE_STATE_Y_LOW
            || state.reset_timeout_cycles != self.reset_timeout_cycles
        {
            return Err(save_state::StateValidationError::new(
                "FM Towns game port state is invalid",
            ));
        }
        self.pad = pad;
        self.second_pad = second_pad;
        self.second_pad_connected = state.second_pad_connected;
        self.mouse = MousePort {
            com: state.mouse.com,
            trigger: state.mouse.trigger,
            state: state.mouse.state,
            accumulator_x: state.mouse.accumulator_x,
            accumulator_y: state.mouse.accumulator_y,
            latched_x: state.mouse.latched_x,
            latched_y: state.mouse.latched_y,
            button_left: state.mouse.button_left,
            button_right: state.mouse.button_right,
            last_access_cycle: state.mouse.last_access_cycle,
        };
        self.output_latch = state.output_latch;
        Ok(())
    }

    /// Reads game port 0 (0x04D0): the pad.
    pub fn read_port_a(&self) -> u8 {
        self.pad.read()
    }

    /// Updates the direction and button state of the pad on game port `index`
    /// from the host. On game port 1 the pad takes the place of the mouse.
    pub fn set_pad(&mut self, index: usize, state: JoystickState) {
        match index {
            0 => self.pad.state = state,
            1 => {
                self.second_pad.state = state;
                self.second_pad_connected = true;
            }
            _ => {}
        }
    }

    /// Releases the controls of the pad on game port `index`. Game port 1
    /// carries the mouse again.
    pub fn disconnect_pad(&mut self, index: usize) {
        match index {
            0 => self.pad.state = JoystickState::default(),
            1 => {
                self.second_pad.state = JoystickState::default();
                self.second_pad_connected = false;
            }
            _ => {}
        }
    }

    /// Selects the type of both pads.
    pub fn set_pad_type(&mut self, kind: TownsPadType) {
        self.pad.kind = kind;
        self.second_pad.kind = kind;
    }

    /// Reads game port 1 (0x04D2): the mouse or the second pad.
    pub fn read_port_b(&mut self, now: u64) -> u8 {
        if self.second_pad_connected {
            self.second_pad.read()
        } else {
            self.mouse.read(now, self.reset_timeout_cycles)
        }
    }

    /// Reads the output-port latch (0x04D6).
    pub fn read_output(&self) -> u8 {
        self.output_latch
    }

    /// Writes the output port (0x04D6): COM and trigger lines for both ports.
    pub fn write_output(&mut self, now: u64, value: u8) {
        self.output_latch = value;
        let pad_com = value & OUTPUT_PORT0_COM != 0;
        let pad_trigger = (value >> OUTPUT_PORT0_TRIG_SHIFT) & OUTPUT_TRIG_MASK;
        self.pad.write(pad_com, pad_trigger);
        let second_com = value & OUTPUT_PORT1_COM != 0;
        let second_trigger = (value >> OUTPUT_PORT1_TRIG_SHIFT) & OUTPUT_TRIG_MASK;
        self.second_pad.write(second_com, second_trigger);
        self.mouse
            .write(now, second_com, second_trigger, self.reset_timeout_cycles);
    }

    /// Accumulates a relative mouse movement from the host. A disconnected
    /// mouse drops the movement.
    pub fn push_mouse_delta(&mut self, dx: i16, dy: i16) {
        if self.second_pad_connected {
            return;
        }
        self.mouse.accumulator_x -= i32::from(dx);
        self.mouse.accumulator_y -= i32::from(dy);
    }

    /// Updates the mouse button state.
    pub fn set_mouse_buttons(&mut self, left: bool, right: bool) {
        self.mouse.button_left = left;
        self.mouse.button_right = right;
    }
}

/// Clamps an accumulated delta to a signed byte and returns its two's-complement
/// bit pattern for nibble extraction.
fn clamp_to_signed_byte(value: i32) -> u8 {
    value.clamp(-128, 127) as i8 as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU_HZ: u32 = 66_000_000;

    /// Clocks one full nibble cycle starting with the rising COM edge and
    /// returns the four nibbles.
    fn read_mouse_cycle(port: &mut TownsGamePort, start: u64) -> [u8; 4] {
        let trig = 0x0C;
        port.write_output(start, OUTPUT_PORT1_COM | trig);
        let x_high = port.read_port_b(start + 1) & NIBBLE_MASK;
        port.write_output(start + 2, trig);
        let x_low = port.read_port_b(start + 3) & NIBBLE_MASK;
        port.write_output(start + 4, OUTPUT_PORT1_COM | trig);
        let y_high = port.read_port_b(start + 5) & NIBBLE_MASK;
        port.write_output(start + 6, trig);
        let y_low = port.read_port_b(start + 7) & NIBBLE_MASK;
        [x_high, x_low, y_high, y_low]
    }

    #[test]
    fn mouse_clocks_out_four_nibbles() {
        let mut port = TownsGamePort::new(CPU_HZ);
        // Both axes are inverted: X = +0x12, Y = -0x34.
        port.push_mouse_delta(-0x12, 0x34);
        assert_eq!(read_mouse_cycle(&mut port, 1), [0x1, 0x2, 0xC, 0xC]);
    }

    #[test]
    fn mouse_buttons_are_active_low() {
        let mut port = TownsGamePort::new(CPU_HZ);
        // Trigger lines high so button bits pass through.
        port.write_output(1, OUTPUT_PORT1_COM | 0x0C);
        // Nothing pressed: both button bits set (released).
        let released = port.read_port_b(1);
        assert_eq!(released & BIT_BUTTON_LEFT, BIT_BUTTON_LEFT);
        assert_eq!(released & BIT_BUTTON_RIGHT, BIT_BUTTON_RIGHT);

        port.set_mouse_buttons(true, true);
        let pressed = port.read_port_b(1);
        assert_eq!(pressed & BIT_BUTTON_LEFT, 0);
        assert_eq!(pressed & BIT_BUTTON_RIGHT, 0);
    }

    #[test]
    fn idle_read_restarts_the_cycle() {
        let mut port = TownsGamePort::new(CPU_HZ);
        // Advance to Y-low.
        port.write_output(10, OUTPUT_PORT1_COM);
        port.write_output(20, 0);
        port.write_output(30, OUTPUT_PORT1_COM);
        port.write_output(40, 0);
        port.push_mouse_delta(-0x30, -0x40);
        // A read after a long idle gap returns the X-high nibble.
        let far = 40 + u64::from(CPU_HZ); // one second later.
        let value = port.read_port_b(far) & NIBBLE_MASK;
        assert_eq!(value, 0x3);
    }

    #[test]
    fn idle_write_with_com_low_waits_for_the_rising_edge() {
        let mut port = TownsGamePort::new(CPU_HZ);
        // Leave the cycle at Y-high, then pause.
        port.write_output(10, OUTPUT_PORT1_COM);
        port.write_output(20, 0);
        port.write_output(30, OUTPUT_PORT1_COM);
        port.push_mouse_delta(-0x56, 0);
        // After the pause, COM low then COM high starts a cycle at X-high.
        let far = 30 + u64::from(CPU_HZ);
        port.write_output(far, 0);
        let nibbles = read_mouse_cycle(&mut port, far + 1);
        assert_eq!(nibbles, [0x5, 0x6, 0x0, 0x0]);
    }

    #[test]
    fn movement_during_a_cycle_waits_for_the_next_cycle() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.push_mouse_delta(-0x01, 0);
        let trig = 0x0C;
        port.write_output(1, OUTPUT_PORT1_COM | trig);
        assert_eq!(port.read_port_b(2) & NIBBLE_MASK, 0x0);
        // Movement arriving after the latch is kept for the next cycle.
        port.push_mouse_delta(-0x20, 0);
        port.write_output(3, trig);
        assert_eq!(port.read_port_b(4) & NIBBLE_MASK, 0x1);
        port.write_output(5, OUTPUT_PORT1_COM | trig);
        port.write_output(6, trig);
        assert_eq!(read_mouse_cycle(&mut port, 7), [0x2, 0x0, 0x0, 0x0]);
    }

    #[test]
    fn large_movement_spreads_over_cycles() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.push_mouse_delta(-200, 0);
        assert_eq!(read_mouse_cycle(&mut port, 1), [0x7, 0xF, 0x0, 0x0]);
        assert_eq!(read_mouse_cycle(&mut port, 9), [0x4, 0x9, 0x0, 0x0]);
    }

    /// Port 1 COM and trigger lines high.
    const PORT1_LINES_HIGH: u8 = OUTPUT_PORT1_COM | OUTPUT_TRIG_MASK << OUTPUT_PORT1_TRIG_SHIFT;

    fn pad_left() -> JoystickState {
        JoystickState {
            left: true,
            ..JoystickState::default()
        }
    }

    #[test]
    fn second_pad_follows_the_lines_of_port_1() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);
        port.set_pad(0, pad_left());
        let first_pad = port.read_port_a();
        port.disconnect_pad(0);
        let released = port.read_port_a();
        assert_ne!(first_pad, released);

        port.set_pad(1, pad_left());
        port.write_output(0, PORT1_LINES_HIGH);
        assert_eq!(port.read_port_b(1), first_pad);
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);
        assert_eq!(port.read_port_a(), released);
    }

    #[test]
    fn disconnected_second_pad_returns_port_1_to_the_mouse() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad(1, pad_left());
        port.push_mouse_delta(-0x55, 0);
        port.disconnect_pad(1);
        assert_eq!(read_mouse_cycle(&mut port, 1), [0x0; 4]);
        port.push_mouse_delta(-0x12, 0x34);
        assert_eq!(read_mouse_cycle(&mut port, 9), [0x1, 0x2, 0xC, 0xC]);
    }

    #[test]
    fn captured_state_keeps_the_second_pad() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad(1, pad_left());
        port.write_output(0, PORT1_LINES_HIGH);
        let expected = port.read_port_b(1);

        let mut restored = TownsGamePort::new(CPU_HZ);
        restored
            .restore_state(port.capture_state())
            .expect("the captured state is valid");
        assert_eq!(restored.read_port_b(1), expected);
    }

    #[test]
    fn two_button_pad_direction_bits_are_swapped() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad_type(TownsPadType::TwoButton);
        let state = JoystickState {
            up: true,
            ..JoystickState::default()
        };
        port.set_pad(0, state);
        // Drive port 0 COM and both trigger lines high.
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);
        let data = port.read_port_a();
        // Bit 0 is up (pressed -> 0), bit 1 is down (released -> 1).
        assert_eq!(data & PAD_UP, 0);
        assert_eq!(data & PAD_DOWN, PAD_DOWN);
    }

    #[test]
    fn two_button_pad_reports_run_and_select_chords() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad_type(TownsPadType::TwoButton);
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);

        port.set_pad(
            0,
            JoystickState {
                run: true,
                ..JoystickState::default()
            },
        );
        let data = port.read_port_a();
        assert_eq!(data & PAD_RUN_CHORD, 0);
        assert_eq!(data & PAD_SELECT_CHORD, PAD_SELECT_CHORD);

        port.set_pad(
            0,
            JoystickState {
                select: true,
                ..JoystickState::default()
            },
        );
        let data = port.read_port_a();
        assert_eq!(data & PAD_SELECT_CHORD, 0);
        assert_eq!(data & PAD_RUN_CHORD, PAD_RUN_CHORD);
    }

    #[test]
    fn two_button_face_buttons_gated_by_trigger() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad_type(TownsPadType::TwoButton);
        let state = JoystickState {
            trigger1: true,
            ..JoystickState::default()
        };
        port.set_pad(0, state);

        // Trigger lines high: button A is visible (pressed -> 0).
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);
        assert_eq!(port.read_port_a() & PAD_BUTTON_A, 0);

        // Trigger lines low: the face-button bits are masked out (read as 0).
        port.write_output(0, OUTPUT_PORT0_COM);
        assert_eq!(port.read_port_a() & PAD_BUTTON_A, 0);
        // A released with triggers low still reads 0 (masked), confirming gating.
        let released = JoystickState::default();
        port.set_pad(0, released);
        assert_eq!(port.read_port_a() & PAD_BUTTON_A, 0);
        // With triggers high and released, the bit reads 1.
        port.write_output(0, OUTPUT_PORT0_COM | OUTPUT_TRIG_MASK);
        assert_eq!(port.read_port_a() & PAD_BUTTON_A, PAD_BUTTON_A);
    }

    #[test]
    fn six_button_pad_multiplexes_on_com() {
        let mut port = TownsGamePort::new(CPU_HZ);
        port.set_pad_type(TownsPadType::SixButton);
        let state = JoystickState {
            button_z: true,
            up: true,
            ..JoystickState::default()
        };
        port.set_pad(0, state);

        // COM high: the extra buttons are reported; Z is pressed (bit 0 -> 0).
        port.write_output(0, OUTPUT_PORT0_COM);
        let high = port.read_port_a();
        assert_eq!(high & PAD_SIXBUTTON, PAD_SIXBUTTON);
        assert_eq!(high & PAD_BUTTON_Z, 0);

        // COM low: the directions are reported; up is pressed (bit 0 -> 0), and
        // the Z press does not leak into the direction bits.
        port.write_output(0, 0);
        let low = port.read_port_a();
        assert_eq!(low & PAD_SIXBUTTON, PAD_SIXBUTTON);
        assert_eq!(low & PAD_UP, 0);
    }
}
