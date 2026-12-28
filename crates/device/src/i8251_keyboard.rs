//! i8251A USART keyboard controller for the PC-98.
//!
//! The PC-98 keyboard connects to the system board via an i8251A USART chip.
//! Port 0x41 is the data register (read: scan codes, write: keyboard commands).
//! Port 0x43 is the control register (read: status, write: mode/command word).
//!
//! Reference: `undoc98/io_kb.txt`.

use std::{
    collections::VecDeque,
    ops::{Deref, DerefMut},
};

/// Status register bit: Transmitter Ready.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 0
const STATUS_TXRDY: u8 = 1 << 0;

/// Status register bit: Receiver Ready (data available from keyboard).
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 1
const STATUS_RXRDY: u8 = 1 << 1;

/// Status register bit: Transmitter Empty.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 2
const STATUS_TXEMPTY: u8 = 1 << 2;

/// Status register bit: Parity Error.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 3
const STATUS_PE: u8 = 1 << 3;

/// Status register bit: Overrun Error.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 4
const STATUS_OE: u8 = 1 << 4;

/// Status register bit: Framing Error.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 5
const STATUS_FE: u8 = 1 << 5;

/// Status register bit: Data Set Ready.
/// Ref: undoc98 `io_kb.txt` port 0x43 bit 7
const STATUS_DSR: u8 = 1 << 7;

/// Mask for bits always set when reading the status register: TxRDY | TxEMPTY | DSR.
const STATUS_ALWAYS_ON: u8 = STATUS_TXRDY | STATUS_TXEMPTY | STATUS_DSR;

/// Mask for error bits (PE | OE | FE), cleared by the Error Reset command.
/// Ref: undoc98 `io_kb.txt` port 0x43 command bit 4
const STATUS_ERROR_MASK: u8 = STATUS_PE | STATUS_OE | STATUS_FE;

/// Command register bit: Transmit Enable - enables sending commands to the keyboard.
/// Ref: undoc98 `io_kb.txt` port 0x43 command bit 0
const CMD_TXEN: u8 = 1 << 0;

/// Command register bit: Send Break - controls RST# signal to keyboard.
/// Falling edge (1->0) triggers keyboard reset.
/// Ref: undoc98 `io_kb.txt` port 0x43 command bit 3
const CMD_SBRK: u8 = 1 << 3;

/// Command register bit: Error Reset - clears FE, OE, PE in status.
/// Ref: undoc98 `io_kb.txt` port 0x43 command bit 4
const CMD_ER: u8 = 1 << 4;

/// Command register bit: Internal Reset - next write becomes a mode word.
/// Ref: undoc98 `io_kb.txt` port 0x43 command bit 6
const CMD_IR: u8 = 1 << 6;

/// Default mode word: async 8-bit odd parity, 1 stop bit, 16x baud factor (0x5E).
/// Ref: undoc98 `io_kb.txt` port 0x43 mode word
const DEFAULT_MODE: u8 = 0x5E;

/// Default data register value on reset (no key pressed).
const DEFAULT_DATA: u8 = 0xFF;
/// Maximum number of scan codes the keyboard holds until it can send them.
const SEND_QUEUE_CAPACITY: usize = 16;

/// Bit rate of the serial line from the keyboard.
/// Ref: undoc98 `io_kb.txt`
const SERIAL_BITS_PER_SECOND: u64 = 19_200;

/// Bits of one serial frame: a start bit, eight data bits, an odd parity bit and a stop bit.
const SERIAL_FRAME_BITS: u64 = 11;

/// Bit of a scan code that marks a break code.
const BREAK_CODE_BIT: u8 = 0x80;

/// Keyboard answer: the command or its parameter is accepted.
/// Ref: undoc98 `io_kb.txt` port 0x41
const RESPONSE_ACKNOWLEDGE: u8 = 0xFA;

/// Keyboard answer: the command is unknown.
/// Ref: undoc98 `io_kb.txt` port 0x41
const RESPONSE_REJECT: u8 = 0xFC;

/// Keyboard command: sets the key repeat rate with one parameter byte.
/// Ref: undoc98 `io_kb.txt` port 0x41
const COMMAND_REPEAT_RATE: u8 = 0x9C;

/// Keyboard command: reads or sets the lock LEDs with one parameter byte.
/// Ref: undoc98 `io_kb.txt` port 0x41
const COMMAND_LOCK_LEDS: u8 = 0x9D;

/// Keyboard command: identifies the keyboard type.
/// Ref: undoc98 `io_kb.txt` port 0x41
const COMMAND_IDENTIFY: u8 = 0x9F;

/// Keyboard type that follows the acknowledge of `COMMAND_IDENTIFY`.
const KEYBOARD_TYPE: [u8; 2] = [0xA0, 0x80];

/// Parameter of `COMMAND_LOCK_LEDS` that reads the LEDs.
const LOCK_LEDS_READ: u8 = 0x60;

/// High nibble of a `COMMAND_LOCK_LEDS` parameter that sets the LEDs.
const LOCK_LEDS_SET: u8 = 0x70;

/// Lock key codes with their LED bits: CAPS and KANA.
const LOCK_KEY_LEDS: [(u8, u8); 2] = [(0x71, 1 << 2), (0x72, 1 << 3)];

/// Number of bytes of the held key bitmap, one bit for each of the 128 key codes.
const HELD_KEYS_BYTES: usize = 16;

save_state::runtime_state! {
/// Authoritative i8251A keyboard controller state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I8251KeyboardState {
    /// Mode word (set after reset, default `DEFAULT_MODE` = 0x5E for async 8-bit odd parity
    /// 1 stop 16x baud).
    pub mode: u8,
    /// Command word.
    pub command: u8,
    /// Status register (error bits only; TxRDY/TxEMPTY/DSR are always-on via `STATUS_ALWAYS_ON`).
    pub status: u8,
    /// Last received scan code.
    pub data: u8,
    /// Data available from keyboard (drives `STATUS_RXRDY` bit).
    pub rx_ready: bool,
    /// Scan codes the keyboard still has to send (oldest first).
    pub send_queue: VecDeque<u8>,
    /// Answers to commands the keyboard still has to send (oldest first). They precede the
    /// queued scan codes.
    pub answer_queue: VecDeque<u8>,
    /// Next write to port 0x43 is a mode word (true after reset).
    pub expect_mode: bool,
    /// Keys the keyboard holds down, one bit for each key code. The bit of a lock key is the
    /// state of its lock.
    pub held_keys: [u8; HELD_KEYS_BYTES],
    /// Keyboard command that waits for its parameter byte.
    pub pending_command: Option<u8>,
}}

/// i8251A keyboard controller.
pub struct I8251Keyboard {
    /// Embedded state for save/restore.
    pub state: I8251KeyboardState,
    /// Whether the keyboard takes commands from the system.
    accepts_commands: bool,
}

impl_simple_state_accessors!(I8251Keyboard, I8251KeyboardState);

impl Deref for I8251Keyboard {
    type Target = I8251KeyboardState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl DerefMut for I8251Keyboard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl I8251Keyboard {
    /// Creates a new keyboard controller in reset state. `accepts_commands` selects the
    /// keyboard type that answers the commands of the system.
    pub fn new(accepts_commands: bool) -> Self {
        Self {
            state: I8251KeyboardState {
                mode: DEFAULT_MODE,
                command: 0x00,
                status: 0x00,
                data: DEFAULT_DATA,
                rx_ready: false,
                send_queue: VecDeque::new(),
                answer_queue: VecDeque::new(),
                expect_mode: true,
                held_keys: [0; HELD_KEYS_BYTES],
                pending_command: None,
            },
            accepts_commands,
        }
    }

    /// Reads the data register (port 0x41) and clears RxRDY.
    ///
    /// Returns the last received scan code.
    pub fn read_data(&mut self) -> u8 {
        self.rx_ready = false;
        self.status &= !STATUS_RXRDY;
        self.data
    }

    /// Reads the status register (port 0x43).
    ///
    /// Always sets DSR, TxEMPTY, and TxRDY (`STATUS_ALWAYS_ON`).
    /// Sets RxRDY when data is available.
    pub fn read_status(&self) -> u8 {
        let mut result = self.status | STATUS_ALWAYS_ON;
        if self.rx_ready {
            result |= STATUS_RXRDY;
        }
        result
    }

    /// Writes to the data register (port 0x41).
    ///
    /// If `CMD_TXEN` is set, the value is a keyboard command.
    /// Otherwise, it is stored as a mode word.
    pub fn write_data(&mut self, value: u8) {
        if self.command & CMD_TXEN != 0 {
            common::trace!("Keyboard command sent: {value:#04X}");
            if self.accepts_commands {
                self.execute_command_byte(value);
            }
        } else {
            self.mode = value;
        }
    }

    /// Queues the answer to a command byte or to the parameter byte of the pending command.
    fn execute_command_byte(&mut self, value: u8) {
        match self.pending_command.take() {
            None => match value {
                COMMAND_REPEAT_RATE | COMMAND_LOCK_LEDS => {
                    self.pending_command = Some(value);
                    self.queue_answer(RESPONSE_ACKNOWLEDGE);
                }
                COMMAND_IDENTIFY => {
                    self.queue_answer(RESPONSE_ACKNOWLEDGE);
                    for code in KEYBOARD_TYPE {
                        self.queue_answer(code);
                    }
                }
                _ => self.queue_answer(RESPONSE_REJECT),
            },
            Some(COMMAND_LOCK_LEDS) if value == LOCK_LEDS_READ => {
                self.queue_answer(RESPONSE_ACKNOWLEDGE);
                self.queue_answer(self.lock_leds());
            }
            Some(COMMAND_LOCK_LEDS) if value & 0xF0 == LOCK_LEDS_SET => {
                for (code, led) in LOCK_KEY_LEDS {
                    self.set_key_held(code, value & led != 0);
                }
                self.queue_answer(RESPONSE_ACKNOWLEDGE);
            }
            Some(_) => self.queue_answer(RESPONSE_ACKNOWLEDGE),
        }
    }

    /// Appends a byte to the answer queue.
    fn queue_answer(&mut self, value: u8) {
        if self.answer_queue.len() >= SEND_QUEUE_CAPACITY {
            common::warn!("Keyboard answer queue overflow, dropping answer {value:#04X}");
            return;
        }
        self.answer_queue.push_back(value);
    }

    /// Drops the pending command and the queued answers.
    pub fn clear_commands(&mut self) {
        self.pending_command = None;
        self.answer_queue.clear();
    }

    /// Returns the LED bits of the lock keys.
    fn lock_leds(&self) -> u8 {
        LOCK_KEY_LEDS
            .iter()
            .filter(|(code, _)| self.is_key_held(*code))
            .fold(0, |leds, (_, led)| leds | led)
    }

    /// Writes to the control register (port 0x43).
    ///
    /// After reset, the first write is a mode word. Subsequent writes
    /// are command words until an internal reset (`CMD_IR`) occurs.
    /// Returns whether the write reset the keyboard, which discards the scan code
    /// on the serial line and queues the make codes of the held keys.
    pub fn write_command(&mut self, value: u8) -> bool {
        if self.expect_mode {
            self.mode = value;
            self.expect_mode = false;
            return false;
        }

        let prev_command = self.command;
        self.command = value;

        if value & CMD_IR != 0 {
            self.expect_mode = true;
        }

        if value & CMD_ER != 0 {
            self.status &= !STATUS_ERROR_MASK;
        }

        // SBRK falling edge (1->0) triggers keyboard reset.
        if prev_command & CMD_SBRK != 0 && value & CMD_SBRK == 0 {
            common::trace!("Keyboard reset signal (SBRK 1->0)");
            self.status = 0x00;
            self.rx_ready = false;
            self.send_queue.clear();
            self.clear_commands();
            self.queue_held_keys();
            return true;
        }

        false
    }

    /// Queues the make code of every held key, the way the keyboard reports
    /// its keys after a reset.
    fn queue_held_keys(&mut self) {
        for code in 0..BREAK_CODE_BIT {
            if self.is_key_held(code) {
                self.queue_scancode(code);
            }
        }
    }

    /// Returns whether the key with the make code `code` is held.
    fn is_key_held(&self, code: u8) -> bool {
        self.held_keys[usize::from(code >> 3)] & (1 << (code & 0x07)) != 0
    }

    /// Records whether the key with the make code `code` is held.
    fn set_key_held(&mut self, code: u8, held: bool) {
        let byte = &mut self.held_keys[usize::from(code >> 3)];
        let bit = 1 << (code & 0x07);
        if held {
            *byte |= bit;
        } else {
            *byte &= !bit;
        }
    }

    /// Queues a scan code in the keyboard and records whether its key is held.
    pub fn push_scancode(&mut self, code: u8) {
        self.set_key_held(code & !BREAK_CODE_BIT, code & BREAK_CODE_BIT == 0);
        self.queue_scancode(code);
    }

    /// Appends a scan code to the send queue.
    fn queue_scancode(&mut self, code: u8) {
        if self.send_queue.len() >= SEND_QUEUE_CAPACITY {
            common::warn!("Keyboard send queue overflow, dropping scan code {code:#04X}");
            return;
        }
        self.send_queue.push_back(code);
    }

    /// Returns whether the keyboard has an answer or a scan code to send and the
    /// receive register is free.
    pub fn can_send_scancode(&self) -> bool {
        !self.rx_ready && !(self.answer_queue.is_empty() && self.send_queue.is_empty())
    }

    /// Returns the CPU cycles that one scan code takes on the serial line.
    pub fn scancode_transmission_cycles(cpu_clock_hz: u32) -> u64 {
        (u64::from(cpu_clock_hz) * SERIAL_FRAME_BITS).div_ceil(SERIAL_BITS_PER_SECOND)
    }

    /// Ends the transmission of the oldest queued answer or scan code: loads it into
    /// the receive register and sets RxRDY. Returns whether a byte arrived.
    pub fn receive_scancode(&mut self) -> bool {
        let next_byte = self
            .answer_queue
            .pop_front()
            .or_else(|| self.send_queue.pop_front());
        let Some(code) = next_byte else {
            return false;
        };
        self.data = code;
        self.rx_ready = true;
        self.status |= STATUS_RXRDY;
        true
    }

    /// Returns whether RxRDY is set (data available from keyboard).
    pub fn has_rx_ready(&self) -> bool {
        self.rx_ready
    }
}
