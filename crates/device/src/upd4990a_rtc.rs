//! uPD4990A serial calendar clock.
//!
//! The chip sees one byte with its input lines: C0-C2 in bits 0-2, STB in
//! bit 3, CLK in bit 4 and DATA IN in bit 5 (PC-98 port 0x20). A write with
//! STB and CLK low latches C0-C2. A rising STB edge executes the latched
//! command. A rising CLK edge takes the DATA IN level that the previous write
//! set up.
//!
//! The shift register holds 64 cells in eight bytes. Bytes 2 to 7 hold the
//! calendar in BCD: year, month and day of week, day, hour, minute and second.
//! Byte 1 holds the status and byte 0 is padding. The register shift command
//! starts at the least significant bit of the seconds byte. While it is active
//! every CLK edge writes DATA IN into the current cell, steps one bit toward
//! the most significant bit of the same byte and from there to the next lower
//! byte, and presents the new cell on DATA OUT. The cells and DATA OUT keep
//! their values on a CLK edge without an active register shift.
//!
//! The serial command register holds four bits. Every CLK edge shifts it one
//! bit toward bit 0 and puts DATA IN into bit 3, for any level of C0-C2 and
//! during a register shift as well. A rising STB edge with C0-C2 all high
//! executes the command in this register.
//!
//! The host provides the time on every port write. The chip keeps no time
//! counter of its own.

/// Mask of the C0-C2 command lines.
const LINE_COMMAND: u8 = 0x07;

/// STB line.
const LINE_STROBE: u8 = 0x08;

/// CLK line.
const LINE_CLOCK: u8 = 0x10;

/// DATA IN line.
const LINE_DATA_IN: u8 = 0x20;

/// Command code on C0-C2 that selects the serial command register.
const SERIAL_MODE_SELECT: u8 = 0x07;

/// Command: register hold.
const COMMAND_REGISTER_HOLD: u8 = 0x0;

/// Command: register shift.
const COMMAND_REGISTER_SHIFT: u8 = 0x1;

/// Command: time set and counter hold.
const COMMAND_TIME_SET: u8 = 0x2;

/// Command: time read.
const COMMAND_TIME_READ: u8 = 0x3;

/// Bit of the serial command register that receives DATA IN.
const SERIAL_COMMAND_INPUT: u8 = 0x08;

/// Shift register length in bytes.
const REGISTER_BYTES: usize = 8;

/// Bit position of the first cell that the register shift command presents.
const FIRST_SHIFT_POSITION: usize = REGISTER_BYTES * 8 - 1;

/// Shift register byte that receives the status of a time read.
const STATUS_BYTE: usize = 1;

/// Status of a completed time read.
const STATUS_TIME_VALID: u8 = 0x01;

/// First shift register byte of the calendar.
const CALENDAR_FIRST_BYTE: usize = 2;

save_state::runtime_state! {
/// uPD4990A state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Upd4990aState {
    /// Shift register cells.
    pub register: [u8; REGISTER_BYTES],
    /// Bit position of the current shift register cell (0 to 63).
    pub bit_position: usize,
    /// Whether the register shift command is active.
    pub shifting: bool,
    /// DATA OUT line (0 or 1).
    pub data_out: u8,
    /// C0-C2 lines latched by the last write with STB and CLK low.
    pub command_lines: u8,
    /// Serial command register. Bits 3-0 hold the command, bit 3 takes DATA IN.
    pub serial_command: u8,
    /// Input lines of the last port write.
    pub input_lines: u8,
}}

/// uPD4990A serial calendar clock.
#[derive(Default)]
pub struct Upd4990aRtc {
    /// Embedded state for save/restore.
    pub state: Upd4990aState,
}

impl_simple_state_accessors!(Upd4990aRtc, Upd4990aState);

/// Phase of the serial interface selected by the STB and CLK lines of a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputPhase {
    /// STB is high. A rising STB edge executes the latched command.
    Strobe,
    /// STB is low and CLK is high. A rising CLK edge shifts the registers.
    Clock,
    /// STB and CLK are low. The chip latches C0-C2.
    Data,
}

impl InputPhase {
    /// Returns the phase of the input lines `lines`.
    fn of(lines: u8) -> Self {
        if lines & LINE_STROBE != 0 {
            Self::Strobe
        } else if lines & LINE_CLOCK != 0 {
            Self::Clock
        } else {
            Self::Data
        }
    }
}

/// Command that a rising STB edge executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// Stops the register shift.
    RegisterHold,
    /// Starts the register shift at the first cell.
    RegisterShift,
    /// Stops the register shift. The host time stays authoritative.
    TimeSet,
    /// Loads the host time into the shift register.
    TimeRead,
    /// A command without an effect in this model.
    Other,
}

impl Command {
    /// Decodes a command code of C0-C2 or of the serial command register.
    fn decode(code: u8) -> Self {
        match code {
            COMMAND_REGISTER_HOLD => Self::RegisterHold,
            COMMAND_REGISTER_SHIFT => Self::RegisterShift,
            COMMAND_TIME_SET => Self::TimeSet,
            COMMAND_TIME_READ => Self::TimeRead,
            _ => Self::Other,
        }
    }
}

impl Upd4990aState {
    /// Returns the shift register bit at `position`. Position 0 is bit 7 of
    /// byte 0 and every following position is the next lower bit.
    fn bit_at(&self, position: usize) -> u8 {
        let byte = self.register[position / 8];
        (byte >> (7 - position % 8)) & 1
    }

    /// Sets or clears the shift register bit at `position`.
    fn set_bit_at(&mut self, position: usize, set: bool) {
        let mask = 0x80 >> (position % 8);
        let byte = &mut self.register[position / 8];
        *byte = if set { *byte | mask } else { *byte & !mask };
    }

    /// Presents the cell at `position` on DATA OUT.
    fn present(&mut self, position: usize) {
        self.data_out = self.bit_at(position);
    }
}

impl Upd4990aRtc {
    /// Creates a new uPD4990A in its reset state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the DATA OUT line (0 or 1).
    pub fn cdat(&self) -> u8 {
        self.state.data_out
    }

    /// Writes a BCD time in the layout `[year, month << 4 | day_of_week, day,
    /// hour, minute, second]` into the calendar bytes of the shift register.
    pub fn load_shift_register(&mut self, time_bcd: &[u8; 6]) {
        self.state.register[CALENDAR_FIRST_BYTE..].copy_from_slice(time_bcd);
    }

    /// Applies a write of the chip input lines.
    ///
    /// `host_time_bcd` is the current time in the layout
    /// `[year, month << 4 | day_of_week, day, hour, minute, second]`. The time
    /// read command copies it into the shift register.
    pub fn write_port(&mut self, value: u8, host_time_bcd: &[u8; 6]) {
        let previous = std::mem::replace(&mut self.state.input_lines, value);
        let raised = |line: u8| value & line != 0 && previous & line == 0;
        match InputPhase::of(value) {
            InputPhase::Strobe if raised(LINE_STROBE) => {
                self.execute(self.latched_command(), host_time_bcd);
            }
            InputPhase::Clock if raised(LINE_CLOCK) => {
                self.clock_edge(previous & LINE_DATA_IN != 0);
            }
            InputPhase::Data => self.state.command_lines = value & LINE_COMMAND,
            InputPhase::Strobe | InputPhase::Clock => {}
        }
    }

    /// Returns the command that a rising STB edge executes. With C0-C2 all
    /// high the serial command register supplies it.
    fn latched_command(&self) -> Command {
        let code = if self.state.command_lines == SERIAL_MODE_SELECT {
            self.state.serial_command
        } else {
            self.state.command_lines
        };
        Command::decode(code)
    }

    /// Executes `command`.
    ///
    /// The register shift and the time read present the first shift cell on
    /// DATA OUT. The time read keeps the bit position.
    fn execute(&mut self, command: Command, host_time_bcd: &[u8; 6]) {
        match command {
            Command::RegisterShift => self.state.bit_position = FIRST_SHIFT_POSITION,
            Command::TimeRead => {
                let mut register = [0; REGISTER_BYTES];
                register[STATUS_BYTE] = STATUS_TIME_VALID;
                register[CALENDAR_FIRST_BYTE..].copy_from_slice(host_time_bcd);
                self.state.register = register;
            }
            Command::RegisterHold | Command::TimeSet | Command::Other => {}
        }
        if command != Command::Other {
            self.state.shifting = command == Command::RegisterShift;
        }
        if matches!(command, Command::RegisterShift | Command::TimeRead) {
            self.state.present(FIRST_SHIFT_POSITION);
        }
    }

    /// Handles a rising CLK edge with the DATA IN level `data_in`.
    ///
    /// The serial command register shifts one bit toward bit 0 and takes
    /// DATA IN. An active register shift writes DATA IN into the current cell
    /// and steps to the next cell until it reaches the last one. DATA OUT then
    /// shows the current cell.
    fn clock_edge(&mut self, data_in: bool) {
        let state = &mut self.state;
        let command_input = if data_in { SERIAL_COMMAND_INPUT } else { 0 };
        state.serial_command = (state.serial_command >> 1) | command_input;
        if state.shifting {
            state.set_bit_at(state.bit_position, data_in);
            state.bit_position = state.bit_position.saturating_sub(1);
            state.present(state.bit_position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TIME: [u8; 6] = [
        0x26, // year: 2026 (BCD)
        0x31, // month=3, day_of_week=1 (Monday)
        0x03, // day: 3rd (BCD)
        0x14, // hour: 14 (BCD)
        0x30, // minute: 30 (BCD)
        0x45, // second: 45 (BCD)
    ];

    fn stb_command(rtc: &mut Upd4990aRtc, cmd: u8) {
        // DATA phase: latch command.
        rtc.write_port(cmd & 0x07, &TEST_TIME);
        // STB rising edge.
        rtc.write_port((cmd & 0x07) | 0x08, &TEST_TIME);
        // Release STB.
        rtc.write_port(0x00, &TEST_TIME);
    }

    fn clock_pulse(rtc: &mut Upd4990aRtc) {
        rtc.write_port(0x10, &TEST_TIME);
        rtc.write_port(0x00, &TEST_TIME);
    }

    /// Clocks one bit in with `lines` on C0-C2 and DATA IN.
    fn clock_lines(rtc: &mut Upd4990aRtc, lines: u8, time: &[u8; 6]) {
        rtc.write_port(lines, time);
        rtc.write_port(lines | LINE_CLOCK, time);
        rtc.write_port(lines, time);
    }

    /// Sends a serial command like the N88-BASIC ROM. The command byte rotates
    /// through C0-C2 and DATA IN, and C0-C2 are 7 only for the STB pulse.
    fn serial_command(rtc: &mut Upd4990aRtc, command: u8, time: &[u8; 6]) {
        let mut rotated = command.rotate_left(3);
        for _ in 0..4 {
            let data_in = if rotated & 0x08 != 0 { LINE_DATA_IN } else { 0 };
            clock_lines(rtc, (rotated & LINE_COMMAND) | data_in, time);
            rotated = rotated.rotate_right(1);
        }
        rtc.write_port(SERIAL_MODE_SELECT, time);
        rtc.write_port(SERIAL_MODE_SELECT | LINE_STROBE, time);
        rtc.write_port(SERIAL_MODE_SELECT, time);
    }

    /// Clocks the 48 calendar bits out with `lines` on C0-C2 and DATA IN.
    fn shift_out_calendar(rtc: &mut Upd4990aRtc, lines: u8, time: &[u8; 6]) -> [u8; 6] {
        let mut calendar = [0u8; 6];
        for index in 0..48 {
            calendar[5 - index / 8] |= rtc.cdat() << (index % 8);
            clock_lines(rtc, lines, time);
        }
        calendar
    }

    #[test]
    fn time_read_populates_register() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, 0x03);

        assert_eq!(rtc.state.register[0], 0x00); // padding
        assert_eq!(rtc.state.register[1], 0x01); // status
        assert_eq!(rtc.state.register[2], 0x26); // year
        assert_eq!(rtc.state.register[3], 0x31); // month|dow
        assert_eq!(rtc.state.register[4], 0x03); // day
        assert_eq!(rtc.state.register[5], 0x14); // hour
        assert_eq!(rtc.state.register[6], 0x30); // minute
        assert_eq!(rtc.state.register[7], 0x45); // second
    }

    #[test]
    fn register_shift_outputs_correct_bits() {
        let mut rtc = Upd4990aRtc::new();
        // Load time into register.
        stb_command(&mut rtc, 0x03);
        // Enter shift mode.
        stb_command(&mut rtc, 0x01);

        // The shift starts at position 63, bit 0 of the seconds byte.
        // The seconds byte is 0x45 = 0100_0101, bit 0 is 1.
        assert_eq!(rtc.cdat(), 1);

        // Position 62 presents bit 1 of the seconds byte, which is 0.
        clock_pulse(&mut rtc);
        assert_eq!(rtc.cdat(), 0);

        // Position 61 presents bit 2 of the seconds byte, which is 1.
        clock_pulse(&mut rtc);
        assert_eq!(rtc.cdat(), 1);
    }

    #[test]
    fn clock_shifts_through_all_48_bits() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, 0x03);
        stb_command(&mut rtc, 0x01);

        // Clock all 48 BCD time bits (positions 63 down to 16).
        let mut bits = Vec::new();
        bits.push(rtc.cdat());
        for _ in 0..47 {
            clock_pulse(&mut rtc);
            bits.push(rtc.cdat());
        }

        // The shift register outputs the seconds byte first, then the minute
        // byte and so on. Each byte comes out least significant bit first.
        let mut reconstructed = [0u8; 6];
        for (i, bit) in bits.iter().enumerate() {
            let byte_index = 5 - (i / 8); // seconds byte down to year byte
            let bit_index = i % 8;
            reconstructed[byte_index] |= bit << bit_index;
        }
        assert_eq!(reconstructed, TEST_TIME);
    }

    #[test]
    fn register_hold_clears_shift_flag() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, 0x01);
        assert!(rtc.state.shifting);

        stb_command(&mut rtc, 0x00);
        assert!(!rtc.state.shifting);
    }

    #[test]
    fn register_shift_takes_data_in_on_the_clock_edge() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, COMMAND_REGISTER_SHIFT);

        // DATA IN without a CLK edge leaves the cells unchanged.
        rtc.write_port(LINE_DATA_IN, &TEST_TIME);
        assert_eq!(rtc.state.register, [0; REGISTER_BYTES]);

        // The first bit enters bit 0 of the seconds byte.
        rtc.write_port(LINE_DATA_IN | LINE_CLOCK, &TEST_TIME);
        assert_eq!(rtc.state.register, [0, 0, 0, 0, 0, 0, 0, 0x01]);
    }

    #[test]
    fn data_in_without_register_shift_keeps_the_register() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, COMMAND_REGISTER_SHIFT);
        stb_command(&mut rtc, COMMAND_TIME_READ);
        let register = rtc.state.register;
        let data_out = rtc.cdat();

        for lines in [LINE_DATA_IN, 0, LINE_DATA_IN | SERIAL_MODE_SELECT, 0] {
            clock_lines(&mut rtc, lines, &TEST_TIME);
            assert_eq!(rtc.state.register, register);
            assert_eq!(rtc.cdat(), data_out);
        }
    }

    #[test]
    fn serial_command_shifts_in_for_every_level_of_the_command_lines() {
        for command_lines in 0..=LINE_COMMAND {
            let mut rtc = Upd4990aRtc::new();
            // 1100 arrives least significant bit first.
            for data_in in [0, 0, LINE_DATA_IN, LINE_DATA_IN] {
                clock_lines(&mut rtc, command_lines | data_in, &TEST_TIME);
            }
            assert_eq!(rtc.state.serial_command, 0b1100);
        }
    }

    #[test]
    fn serial_command_runs_only_with_all_command_lines_high() {
        let mut rtc = Upd4990aRtc::new();
        for data_in in [LINE_DATA_IN, LINE_DATA_IN, 0, 0] {
            clock_lines(&mut rtc, data_in, &TEST_TIME);
        }

        stb_command(&mut rtc, COMMAND_REGISTER_HOLD);
        assert_eq!(rtc.state.register, [0; REGISTER_BYTES]);

        stb_command(&mut rtc, SERIAL_MODE_SELECT);
        assert_eq!(
            rtc.state.register[CALENDAR_FIRST_BYTE..],
            TEST_TIME,
            "the serial time read loads the calendar"
        );
    }

    #[test]
    fn serial_sequence_reads_the_time_repeatedly() {
        let times = [
            TEST_TIME,
            [0x99, 0xC6, 0x31, 0x23, 0x59, 0x59],
            [0x00, 0x10, 0x01, 0x00, 0x00, 0x00],
            TEST_TIME,
        ];
        let mut rtc = Upd4990aRtc::new();
        for lines in [0, LINE_DATA_IN | 0x05] {
            for time in &times {
                serial_command(&mut rtc, COMMAND_TIME_READ, time);
                serial_command(&mut rtc, COMMAND_REGISTER_SHIFT, time);
                assert_eq!(shift_out_calendar(&mut rtc, lines, time), *time);
            }
        }
    }

    #[test]
    fn parallel_sequence_reads_the_time_repeatedly() {
        let times = [TEST_TIME, [0x99, 0xC6, 0x31, 0x23, 0x59, 0x59], TEST_TIME];
        let mut rtc = Upd4990aRtc::new();
        for time in &times {
            for command in [COMMAND_TIME_READ, COMMAND_REGISTER_SHIFT] {
                rtc.write_port(command, time);
                rtc.write_port(command | LINE_STROBE, time);
                rtc.write_port(command, time);
            }
            let calendar = shift_out_calendar(&mut rtc, COMMAND_REGISTER_SHIFT, time);
            assert_eq!(calendar, *time);
        }
    }

    #[test]
    fn clock_edge_takes_the_data_in_level_of_the_previous_write() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, COMMAND_REGISTER_SHIFT);

        // DATA IN falls together with the rising CLK edge. A 1 enters bit 0.
        rtc.write_port(LINE_DATA_IN, &TEST_TIME);
        rtc.write_port(LINE_CLOCK, &TEST_TIME);
        assert_eq!(rtc.state.register[7], 0b01);
        assert_eq!(rtc.state.serial_command, 0b1000);

        // DATA IN rises together with the rising CLK edge. A 0 enters bit 1.
        rtc.write_port(0, &TEST_TIME);
        rtc.write_port(LINE_CLOCK | LINE_DATA_IN, &TEST_TIME);
        assert_eq!(rtc.state.register[7], 0b01);
        assert_eq!(rtc.state.serial_command, 0b0100);
    }

    #[test]
    fn register_shift_stores_the_calendar_before_a_serial_command() {
        const HOST_TIME: [u8; 6] = [0x99, 0xC6, 0x31, 0x23, 0x59, 0x58];

        let mut rtc = Upd4990aRtc::new();
        serial_command(&mut rtc, COMMAND_REGISTER_SHIFT, &HOST_TIME);
        for index in 0..48 {
            let bit = (TEST_TIME[5 - index / 8] >> (index % 8)) & 1;
            let data_in = if bit != 0 { LINE_DATA_IN } else { 0 };
            clock_lines(&mut rtc, data_in, &HOST_TIME);
        }

        serial_command(&mut rtc, COMMAND_TIME_SET, &HOST_TIME);
        assert_eq!(rtc.state.serial_command, COMMAND_TIME_SET);
        assert!(!rtc.state.shifting);
        assert_eq!(rtc.state.register[CALENDAR_FIRST_BYTE..], TEST_TIME);
    }
}
