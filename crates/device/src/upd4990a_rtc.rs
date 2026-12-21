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
//! The host provides its time on every port write. The clock of the chip is the
//! host time plus an offset. It advances with the host time and takes its second
//! boundaries. The time read command copies the clock into the shift register.
//! The time set command computes a new offset from the shift register, and the
//! clock runs on at once. The counter hold of the time set command is not
//! modelled.
//!
//! The day of week is a counter of its own that advances at midnight. It takes
//! any value from 0 to 6 for any date.
//!
//! A serial time set takes all calendar bytes. A parallel time set keeps the
//! year. The two digit year covers 1980 to 2079. A calendar field that is out of
//! range keeps its current value, and a day past the end of the month becomes
//! the last day of the month.

use std::ops::RangeInclusive;

use common::{HostDateTime, days_in_month};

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

/// First two digit year that belongs to the 20th century.
const FIRST_YEAR_OF_20TH_CENTURY: u8 = 80;

/// Highest day of week. Sunday is 0.
const LAST_DAY_OF_WEEK: u8 = 6;

/// Days in a week.
const DAYS_PER_WEEK: i64 = 7;

/// Seconds in a day.
const SECONDS_PER_DAY: i64 = 86_400;

/// Seconds in the 400 years of a Gregorian calendar cycle. A cycle holds a
/// whole number of weeks.
const CALENDAR_CYCLE_SECONDS: i64 = 146_097 * SECONDS_PER_DAY;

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
    /// Seconds from the host time to the time of the clock.
    pub time_offset_seconds: i64,
    /// Days that the clock adds to the day of week of the host time plus the time
    /// offset.
    pub day_of_week_offset: u8,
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
    /// Stops the register shift and sets the clock from the shift register.
    TimeSet,
    /// Stops the register shift and loads the clock into the shift register.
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

/// Extent of the calendar that a time set writes to the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalendarExtent {
    /// All fields.
    Full,
    /// All fields except the year.
    WithoutYear,
}

/// Decodes a packed BCD value that lies in `range`.
fn decode_bcd(value: u8, range: RangeInclusive<u8>) -> Option<u8> {
    let (tens, ones) = (value >> 4, value & 0x0F);
    if tens > 9 || ones > 9 {
        return None;
    }
    Some(tens * 10 + ones).filter(|decoded| range.contains(decoded))
}

/// Decodes a two digit BCD year into a full year from 1980 to 2079.
fn decode_year(value: u8) -> Option<u16> {
    let year = decode_bcd(value, 0..=99)?;
    let century = if year >= FIRST_YEAR_OF_20TH_CENTURY {
        1900
    } else {
        2000
    };
    Some(century + u16::from(year))
}

/// Returns the position of `time` in the calendar cycle that starts in 1970, in
/// seconds.
fn calendar_cycle_position(time: HostDateTime) -> i64 {
    (time.to_unix_seconds() % CALENDAR_CYCLE_SECONDS as u64) as i64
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

    /// Returns the time of the clock at the host time `host_time`.
    fn clock_time(&self, host_time: HostDateTime) -> HostDateTime {
        let host_position = calendar_cycle_position(host_time);
        let position = (host_position + self.time_offset_seconds % CALENDAR_CYCLE_SECONDS)
            .rem_euclid(CALENDAR_CYCLE_SECONDS);
        let days = position / SECONDS_PER_DAY - host_position / SECONDS_PER_DAY;
        let day_of_week =
            i64::from(host_time.day_of_week) + i64::from(self.day_of_week_offset) + days;
        HostDateTime {
            day_of_week: day_of_week.rem_euclid(DAYS_PER_WEEK) as u8,
            ..HostDateTime::from_unix_seconds(position as u64)
        }
    }

    /// Sets the clock at the host time `host_time` to the calendar in the shift
    /// register. A field that is out of range keeps its current value.
    fn set_clock(&mut self, extent: CalendarExtent, host_time: HostDateTime) {
        let current = self.clock_time(host_time);
        let [_, _, year, month_and_day_of_week, day, hour, minute, second] = self.register;

        let year = match extent {
            CalendarExtent::Full => decode_year(year).unwrap_or(current.year),
            CalendarExtent::WithoutYear => current.year,
        };
        let month = match month_and_day_of_week >> 4 {
            month @ 1..=12 => month,
            _ => current.month,
        };
        let day_of_week = match month_and_day_of_week & 0x0F {
            day_of_week @ 0..=LAST_DAY_OF_WEEK => day_of_week,
            _ => current.day_of_week,
        };
        let time = HostDateTime {
            year,
            month,
            day: decode_bcd(day, 1..=31)
                .unwrap_or(current.day)
                .min(days_in_month(year, month)),
            day_of_week,
            hour: decode_bcd(hour, 0..=23).unwrap_or(current.hour),
            minute: decode_bcd(minute, 0..=59).unwrap_or(current.minute),
            second: decode_bcd(second, 0..=59).unwrap_or(current.second),
        };

        self.time_offset_seconds =
            calendar_cycle_position(time) - calendar_cycle_position(host_time);
        self.day_of_week_offset = 0;
        let derived_day_of_week = self.clock_time(host_time).day_of_week;
        self.day_of_week_offset = (i64::from(day_of_week) - i64::from(derived_day_of_week))
            .rem_euclid(DAYS_PER_WEEK) as u8;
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

    /// Returns the clock at the host time `host_time` in BCD. The layout is
    /// `[year, month << 4 | day_of_week, day, hour, minute, second]`.
    pub fn calendar(&self, host_time: HostDateTime) -> [u8; 6] {
        self.state.clock_time(host_time).to_bcd_bytes()
    }

    /// Loads a BCD calendar into the shift register and sets the clock at the
    /// host time `host_time` to it, the year included. The layout is
    /// `[year, month << 4 | day_of_week, day, hour, minute, second]`.
    pub fn set_calendar(&mut self, calendar: [u8; 6], host_time: HostDateTime) {
        self.state.register[CALENDAR_FIRST_BYTE..].copy_from_slice(&calendar);
        self.state.set_clock(CalendarExtent::Full, host_time);
    }

    /// Applies a write of the chip input lines at the host time `host_time`.
    pub fn write_port(&mut self, value: u8, host_time: HostDateTime) {
        let previous = std::mem::replace(&mut self.state.input_lines, value);
        let raised = |line: u8| value & line != 0 && previous & line == 0;
        match InputPhase::of(value) {
            InputPhase::Strobe if raised(LINE_STROBE) => {
                self.execute(self.latched_command(), host_time);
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
    fn execute(&mut self, command: Command, host_time: HostDateTime) {
        match command {
            Command::RegisterShift => self.state.bit_position = FIRST_SHIFT_POSITION,
            Command::TimeRead => {
                let mut register = [0; REGISTER_BYTES];
                register[STATUS_BYTE] = STATUS_TIME_VALID;
                register[CALENDAR_FIRST_BYTE..].copy_from_slice(&self.calendar(host_time));
                self.state.register = register;
            }
            Command::TimeSet => {
                let extent = if self.state.command_lines == SERIAL_MODE_SELECT {
                    CalendarExtent::Full
                } else {
                    CalendarExtent::WithoutYear
                };
                self.state.set_clock(extent, host_time);
            }
            Command::RegisterHold | Command::Other => {}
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

    const TEST_TIME: HostDateTime = date_time([2026, 3, 3], 2, [14, 30, 45]);
    const YEAR_END: HostDateTime = date_time([1999, 12, 31], 5, [23, 59, 59]);

    /// Builds a date and time from `[year, month, day]`, the day of week and
    /// `[hour, minute, second]`.
    const fn date_time(date: [u16; 3], day_of_week: u8, time: [u8; 3]) -> HostDateTime {
        HostDateTime {
            year: date[0],
            month: date[1] as u8,
            day: date[2] as u8,
            day_of_week,
            hour: time[0],
            minute: time[1],
            second: time[2],
        }
    }

    fn stb_command(rtc: &mut Upd4990aRtc, cmd: u8) {
        // DATA phase: latch command.
        rtc.write_port(cmd & 0x07, TEST_TIME);
        // STB rising edge.
        rtc.write_port((cmd & 0x07) | 0x08, TEST_TIME);
        // Release STB.
        rtc.write_port(0x00, TEST_TIME);
    }

    fn clock_pulse(rtc: &mut Upd4990aRtc) {
        rtc.write_port(0x10, TEST_TIME);
        rtc.write_port(0x00, TEST_TIME);
    }

    /// Clocks one bit in with `lines` on C0-C2 and DATA IN.
    fn clock_lines(rtc: &mut Upd4990aRtc, lines: u8, time: HostDateTime) {
        rtc.write_port(lines, time);
        rtc.write_port(lines | LINE_CLOCK, time);
        rtc.write_port(lines, time);
    }

    /// Sends a serial command like the N88-BASIC ROM. The command byte rotates
    /// through C0-C2 and DATA IN, and C0-C2 are 7 only for the STB pulse.
    fn serial_command(rtc: &mut Upd4990aRtc, command: u8, time: HostDateTime) {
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
    fn shift_out_calendar(rtc: &mut Upd4990aRtc, lines: u8, time: HostDateTime) -> [u8; 6] {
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
        assert_eq!(rtc.state.register[3], 0x32); // month|dow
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
        assert_eq!(reconstructed, TEST_TIME.to_bcd_bytes());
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
        rtc.write_port(LINE_DATA_IN, TEST_TIME);
        assert_eq!(rtc.state.register, [0; REGISTER_BYTES]);

        // The first bit enters bit 0 of the seconds byte.
        rtc.write_port(LINE_DATA_IN | LINE_CLOCK, TEST_TIME);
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
            clock_lines(&mut rtc, lines, TEST_TIME);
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
                clock_lines(&mut rtc, command_lines | data_in, TEST_TIME);
            }
            assert_eq!(rtc.state.serial_command, 0b1100);
        }
    }

    #[test]
    fn serial_command_runs_only_with_all_command_lines_high() {
        let mut rtc = Upd4990aRtc::new();
        for data_in in [LINE_DATA_IN, LINE_DATA_IN, 0, 0] {
            clock_lines(&mut rtc, data_in, TEST_TIME);
        }

        stb_command(&mut rtc, COMMAND_REGISTER_HOLD);
        assert_eq!(rtc.state.register, [0; REGISTER_BYTES]);

        stb_command(&mut rtc, SERIAL_MODE_SELECT);
        assert_eq!(
            rtc.state.register[CALENDAR_FIRST_BYTE..],
            TEST_TIME.to_bcd_bytes(),
            "the serial time read loads the calendar"
        );
    }

    #[test]
    fn serial_sequence_reads_the_time_repeatedly() {
        let times = [
            TEST_TIME,
            YEAR_END,
            date_time([2000, 1, 1], 6, [0, 0, 0]),
            TEST_TIME,
        ];
        let mut rtc = Upd4990aRtc::new();
        for lines in [0, LINE_DATA_IN | 0x05] {
            for time in times {
                serial_command(&mut rtc, COMMAND_TIME_READ, time);
                serial_command(&mut rtc, COMMAND_REGISTER_SHIFT, time);
                assert_eq!(
                    shift_out_calendar(&mut rtc, lines, time),
                    time.to_bcd_bytes()
                );
            }
        }
    }

    #[test]
    fn parallel_sequence_reads_the_time_repeatedly() {
        let times = [TEST_TIME, YEAR_END, TEST_TIME];
        let mut rtc = Upd4990aRtc::new();
        for time in times {
            for command in [COMMAND_TIME_READ, COMMAND_REGISTER_SHIFT] {
                rtc.write_port(command, time);
                rtc.write_port(command | LINE_STROBE, time);
                rtc.write_port(command, time);
            }
            let calendar = shift_out_calendar(&mut rtc, COMMAND_REGISTER_SHIFT, time);
            assert_eq!(calendar, time.to_bcd_bytes());
        }
    }

    #[test]
    fn clock_edge_takes_the_data_in_level_of_the_previous_write() {
        let mut rtc = Upd4990aRtc::new();
        stb_command(&mut rtc, COMMAND_REGISTER_SHIFT);

        // DATA IN falls together with the rising CLK edge. A 1 enters bit 0.
        rtc.write_port(LINE_DATA_IN, TEST_TIME);
        rtc.write_port(LINE_CLOCK, TEST_TIME);
        assert_eq!(rtc.state.register[7], 0b01);
        assert_eq!(rtc.state.serial_command, 0b1000);

        // DATA IN rises together with the rising CLK edge. A 0 enters bit 1.
        rtc.write_port(0, TEST_TIME);
        rtc.write_port(LINE_CLOCK | LINE_DATA_IN, TEST_TIME);
        assert_eq!(rtc.state.register[7], 0b01);
        assert_eq!(rtc.state.serial_command, 0b0100);
    }

    /// Shifts the bits of `calendar` in with `lines` on C0-C2, the last byte
    /// first.
    fn shift_in_calendar(
        rtc: &mut Upd4990aRtc,
        lines: u8,
        calendar: &[u8],
        host_time: HostDateTime,
    ) {
        for byte in calendar.iter().rev() {
            for bit in 0..8 {
                let data_in = if byte >> bit & 1 != 0 {
                    LINE_DATA_IN
                } else {
                    0
                };
                clock_lines(rtc, lines | data_in, host_time);
            }
        }
    }

    /// Runs a parallel command.
    fn parallel_command(rtc: &mut Upd4990aRtc, command: u8, host_time: HostDateTime) {
        rtc.write_port(command, host_time);
        rtc.write_port(command | LINE_STROBE, host_time);
        rtc.write_port(command, host_time);
    }

    /// Sets the clock with serial commands.
    fn serial_set(rtc: &mut Upd4990aRtc, calendar: [u8; 6], host_time: HostDateTime) {
        serial_command(rtc, COMMAND_REGISTER_HOLD, host_time);
        serial_command(rtc, COMMAND_REGISTER_SHIFT, host_time);
        shift_in_calendar(rtc, 0, &calendar, host_time);
        serial_command(rtc, COMMAND_TIME_SET, host_time);
    }

    /// Reads the clock with serial commands.
    fn serial_read(rtc: &mut Upd4990aRtc, host_time: HostDateTime) -> [u8; 6] {
        serial_command(rtc, COMMAND_TIME_READ, host_time);
        serial_command(rtc, COMMAND_REGISTER_SHIFT, host_time);
        shift_out_calendar(rtc, 0, host_time)
    }

    /// Returns `time` with `seconds` added.
    fn after(time: HostDateTime, seconds: u64) -> HostDateTime {
        HostDateTime::from_unix_seconds(time.to_unix_seconds() + seconds)
    }

    #[test]
    fn serial_time_set_changes_the_clock_at_once() {
        for calendar in [
            [0x99, 0xC5, 0x31, 0x23, 0x59, 0x58],
            [0x80, 0x12, 0x01, 0x00, 0x00, 0x00],
            [0x79, 0xC0, 0x31, 0x23, 0x59, 0x59],
            [0x26, 0x32, 0x03, 0x00, 0x00, 0x00],
        ] {
            let mut rtc = Upd4990aRtc::new();
            serial_set(&mut rtc, calendar, TEST_TIME);
            assert!(!rtc.state.shifting);
            assert_eq!(rtc.state.register[CALENDAR_FIRST_BYTE..], calendar);
            assert_eq!(serial_read(&mut rtc, TEST_TIME), calendar);
            assert_eq!(rtc.calendar(TEST_TIME), calendar);
        }
    }

    #[test]
    fn a_second_time_set_replaces_the_first_one() {
        let mut rtc = Upd4990aRtc::new();
        serial_set(&mut rtc, [0x85, 0x71, 0x15, 0x08, 0x00, 0x00], TEST_TIME);
        let later = after(TEST_TIME, 100_000);
        serial_set(&mut rtc, [0x31, 0x24, 0x28, 0x23, 0x00, 0x07], later);
        assert_eq!(
            serial_read(&mut rtc, after(later, 3)),
            [0x31, 0x24, 0x28, 0x23, 0x00, 0x10]
        );
    }

    #[test]
    fn parallel_time_set_keeps_the_year() {
        let mut rtc = Upd4990aRtc::new();
        let set = |rtc: &mut Upd4990aRtc| {
            parallel_command(rtc, COMMAND_REGISTER_SHIFT, TEST_TIME);
            shift_in_calendar(
                rtc,
                COMMAND_REGISTER_SHIFT,
                &[0xB3, 0x20, 0x21, 0x22, 0x23],
                TEST_TIME,
            );
            parallel_command(rtc, COMMAND_TIME_SET, TEST_TIME);
            parallel_command(rtc, COMMAND_TIME_READ, TEST_TIME);
            parallel_command(rtc, COMMAND_REGISTER_SHIFT, TEST_TIME);
            shift_out_calendar(rtc, COMMAND_REGISTER_SHIFT, TEST_TIME)
        };
        assert_eq!(set(&mut rtc), [0x26, 0xB3, 0x20, 0x21, 0x22, 0x23]);

        // The year of an earlier serial time set stays as well.
        serial_set(&mut rtc, [0x91, 0x10, 0x01, 0x00, 0x00, 0x00], TEST_TIME);
        assert_eq!(set(&mut rtc), [0x91, 0xB3, 0x20, 0x21, 0x22, 0x23]);
    }

    #[test]
    fn set_clock_advances_with_the_host_time() {
        // Set calendar, elapsed host seconds, expected calendar.
        let cases = [
            // Second and minute.
            (
                [0x90, 0x65, 0x15, 0x10, 0x20, 0x30],
                1,
                [0x90, 0x65, 0x15, 0x10, 0x20, 0x31],
            ),
            (
                [0x90, 0x65, 0x15, 0x10, 0x20, 0x59],
                1,
                [0x90, 0x65, 0x15, 0x10, 0x21, 0x00],
            ),
            // Midnight.
            (
                [0x90, 0x65, 0x15, 0x23, 0x59, 0x59],
                1,
                [0x90, 0x66, 0x16, 0x00, 0x00, 0x00],
            ),
            // Month end, day of week from Saturday to Sunday.
            (
                [0x90, 0x66, 0x30, 0x23, 0x59, 0x50],
                10,
                [0x90, 0x70, 0x01, 0x00, 0x00, 0x00],
            ),
            // Leap day of 1992 and February of 1993.
            (
                [0x92, 0x25, 0x28, 0x23, 0x59, 0x59],
                1,
                [0x92, 0x26, 0x29, 0x00, 0x00, 0x00],
            ),
            (
                [0x92, 0x25, 0x28, 0x23, 0x59, 0x59],
                86_401,
                [0x92, 0x30, 0x01, 0x00, 0x00, 0x00],
            ),
            (
                [0x93, 0x20, 0x28, 0x23, 0x59, 0x59],
                1,
                [0x93, 0x31, 0x01, 0x00, 0x00, 0x00],
            ),
            // Century end.
            (
                [0x99, 0xC5, 0x31, 0x23, 0x59, 0x59],
                1,
                [0x00, 0x16, 0x01, 0x00, 0x00, 0x00],
            ),
        ];
        for host_start in [TEST_TIME, YEAR_END] {
            for (calendar, seconds, expected) in cases {
                let mut rtc = Upd4990aRtc::new();
                serial_set(&mut rtc, calendar, host_start);
                assert_eq!(serial_read(&mut rtc, after(host_start, seconds)), expected);
            }
        }
    }

    #[test]
    fn day_of_week_counts_on_from_a_value_that_differs_from_the_date() {
        // 1990-06-15 is a Friday.
        for day_of_week in 0..=LAST_DAY_OF_WEEK {
            let mut rtc = Upd4990aRtc::new();
            let calendar = [0x90, 0x60 | day_of_week, 0x15, 0x23, 0x59, 0x59];
            serial_set(&mut rtc, calendar, TEST_TIME);
            assert_eq!(rtc.calendar(TEST_TIME), calendar);
            for days in 0..8u8 {
                let elapsed = 1 + u64::from(days) * 86_400;
                assert_eq!(
                    rtc.calendar(after(TEST_TIME, elapsed))[1] & 0x0F,
                    (day_of_week + 1 + days) % 7
                );
            }
        }
    }

    #[test]
    fn a_field_out_of_range_keeps_its_current_value() {
        let current = [0x90, 0x65, 0x15, 0x10, 0x20, 0x30];
        let cases = [
            (
                [0xA0, 0x65, 0x15, 0x11, 0x20, 0x30],
                [0x90, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x91, 0x05, 0x15, 0x11, 0x20, 0x30],
                [0x91, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x90, 0xD5, 0x15, 0x11, 0x20, 0x30],
                [0x90, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x90, 0x67, 0x15, 0x11, 0x20, 0x30],
                [0x90, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x90, 0x65, 0x00, 0x11, 0x20, 0x30],
                [0x90, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x90, 0x65, 0x32, 0x11, 0x20, 0x30],
                [0x90, 0x65, 0x15, 0x11, 0x20, 0x30],
            ),
            (
                [0x90, 0x65, 0x16, 0x24, 0x21, 0x31],
                [0x90, 0x65, 0x16, 0x10, 0x21, 0x31],
            ),
            (
                [0x90, 0x65, 0x16, 0x11, 0x60, 0x31],
                [0x90, 0x65, 0x16, 0x11, 0x20, 0x31],
            ),
            (
                [0x90, 0x65, 0x16, 0x11, 0x21, 0x5A],
                [0x90, 0x65, 0x16, 0x11, 0x21, 0x30],
            ),
            ([0xFF; 6], current),
        ];
        for (calendar, expected) in cases {
            let mut rtc = Upd4990aRtc::new();
            serial_set(&mut rtc, current, TEST_TIME);
            serial_set(&mut rtc, calendar, TEST_TIME);
            assert_eq!(
                serial_read(&mut rtc, TEST_TIME),
                expected,
                "{calendar:02X?}"
            );
        }
    }

    #[test]
    fn a_day_past_the_month_end_becomes_the_last_day() {
        let cases = [
            ([0x93, 0x20, 0x31, 0x01, 0x02, 0x03], 0x28),
            ([0x92, 0x20, 0x31, 0x01, 0x02, 0x03], 0x29),
            ([0x93, 0x40, 0x31, 0x01, 0x02, 0x03], 0x30),
        ];
        for (mut calendar, last_day) in cases {
            let mut rtc = Upd4990aRtc::new();
            serial_set(&mut rtc, calendar, TEST_TIME);
            calendar[2] = last_day;
            assert_eq!(serial_read(&mut rtc, TEST_TIME), calendar);
        }
    }

    #[test]
    fn restored_state_keeps_the_set_clock() {
        let mut rtc = Upd4990aRtc::new();
        serial_set(&mut rtc, [0x90, 0x62, 0x15, 0x10, 0x20, 0x30], TEST_TIME);

        let mut restored = Upd4990aRtc::new();
        restored.restore_state(rtc.capture_state());
        assert_eq!(
            serial_read(&mut restored, after(TEST_TIME, 5)),
            [0x90, 0x62, 0x15, 0x10, 0x20, 0x35]
        );
    }

    #[test]
    fn offsets_wrap_in_the_calendar_cycle() {
        let cases = [
            (-1, [0x26, 0x32, 0x03, 0x14, 0x30, 0x44]),
            (
                CALENDAR_CYCLE_SECONDS + SECONDS_PER_DAY,
                [0x26, 0x33, 0x04, 0x14, 0x30, 0x45],
            ),
            (
                -CALENDAR_CYCLE_SECONDS - SECONDS_PER_DAY,
                [0x26, 0x31, 0x02, 0x14, 0x30, 0x45],
            ),
            // 2199-03-29 is a Friday and 2253-02-05 is a Saturday.
            (i64::MIN, [0x99, 0x35, 0x29, 0x23, 0x00, 0x37]),
            (i64::MAX, [0x53, 0x26, 0x05, 0x06, 0x00, 0x52]),
        ];
        for (time_offset_seconds, expected) in cases {
            let mut rtc = Upd4990aRtc::new();
            rtc.state.time_offset_seconds = time_offset_seconds;
            assert_eq!(serial_read(&mut rtc, TEST_TIME), expected);
        }
    }

    #[test]
    fn extreme_offsets_give_a_valid_clock_that_can_be_set() {
        let far_future = date_time([u16::MAX, 12, 31], 6, [23, 59, 59]);
        for time_offset_seconds in [i64::MIN, -1, i64::MAX] {
            for host_time in [TEST_TIME, YEAR_END, far_future] {
                let mut rtc = Upd4990aRtc::new();
                rtc.state.time_offset_seconds = time_offset_seconds;
                rtc.state.day_of_week_offset = u8::MAX;

                let time = rtc.state.clock_time(host_time);
                assert!((1..=12).contains(&time.month));
                assert!((1..=31).contains(&time.day));
                assert!(time.day_of_week <= LAST_DAY_OF_WEEK);

                let calendar = [0x90, 0x65, 0x15, 0x10, 0x20, 0x30];
                serial_set(&mut rtc, calendar, host_time);
                assert_eq!(serial_read(&mut rtc, host_time), calendar);
            }
        }
    }
}
