//! Drawing cycle timing of the uPD7220.
//!
//! A drawing cycle is one read-modify-write cycle of display memory. The GDC runs drawing cycles
//! only in the free windows of a line. A displayed line has two windows: the horizontal back
//! porch and the horizontal front porch. The active words of a displayed line belong to the
//! display cycles. A blanked line and a line of the vertical blanking interval have one window
//! over the whole line. The horizontal sync of the graphics GDC takes no drawing cycle, the text
//! GDC draws through it. A drawing cycle never crosses the end of its window. The windows are
//! measured on a PC-9801VM2 with the SYNC that its BIOS sets, which has the F bit clear. The same
//! windows for a SYNC with the F bit set are an estimate.

use super::{Gdc, frame::DISPLAY_CYCLE_CLOCKS};

/// GDC clocks of one drawing read-modify-write cycle. A blanked line of 98 free clocks holds 24
/// cycles and a displayed line with porches of 8 and 10 clocks holds 4 cycles, as measured on a
/// PC-9801VM2.
const DRAWING_CYCLE_CLOCKS: u64 = 4;

/// GDC clocks from the FIGD or GCHRD command to the first drawing cycle: 10.6 us at 2.5 MHz in
/// both CPU modes, as measured on a PC-9801VM2.
pub(super) const FIGURE_START_CLOCKS: u64 = 28;

/// GDC clocks from the second data byte of a word WDAT to the first drawing cycle, as measured
/// on a PC-9801VM2 in both CPU modes.
pub(super) const WORD_TRANSFER_START_CLOCKS: u64 = 14;

/// GDC clocks from the data byte of a byte WDAT to the first drawing cycle, as measured on a
/// PC-9801VM2 in both CPU modes.
pub(super) const BYTE_TRANSFER_START_CLOCKS: u64 = 21;

/// GDC clocks from the rise of the drawing flag to the start of the first drawing cycle. The
/// flag of a one dot figure is high for about six clocks on a PC-9801VM2. The flag stays high
/// while the figure waits for a drawing window.
const DRAWING_FLAG_LEAD_CLOCKS: u64 = 2;

/// Drawing cycles of one dot of a pattern line of a graphics character at zoom factor 1, as
/// measured on a PC-9801VM2 for the 8x8, 16x8 and 8x16 dot characters at the zoom factors 1, 2
/// and 4.
const CHARACTER_CYCLES_PER_LINE_DOT: u32 = 2;

/// Returns the drawing cycles of a graphics character with `width` dots per pattern line at
/// the ZOOM parameter `zoom`: the cycles of one pattern line times the square of the zoom
/// factor. Every dot takes its cycles, set or clear. An 8x16 character takes the time of an 8x8
/// character on a PC-9801VM2. The line count adds no cycles for 8 and 16 lines as measured, and
/// the same for every other line count is an estimate.
pub(super) fn character_cycles(width: u16, zoom: u16) -> u32 {
    let factor = u32::from(zoom) + 1;
    CHARACTER_CYCLES_PER_LINE_DOT * u32::from(width) * factor * factor
}

/// Drawing windows of a line, as start and end clock from the start of the back porch.
type LineWindows = [(u64, u64); 2];

/// GDC clocks of a figure, counted from the start of the first active line of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawingClocks {
    /// Clock at which the drawing flag rises.
    pub flag_rise: u64,
    /// Clock at which the last drawing cycle ends.
    pub end: u64,
}

/// Returns the number of drawing cycles in `windows` from `offset` on.
fn window_cycles(windows: &LineWindows, offset: u64) -> u64 {
    windows
        .iter()
        .map(|&(start, end)| end.saturating_sub(offset.max(start)) / DRAWING_CYCLE_CLOCKS)
        .sum()
}

impl Gdc {
    /// Returns the GDC clock in Hz. One word of the SYNC parameters takes two clocks.
    pub fn clock_hz(&self) -> u64 {
        u64::from(self.dot_clock_hz) * DISPLAY_CYCLE_CLOCKS / self.dots_per_word()
    }

    /// Returns the clocks of a figure of `cycle_count` drawing cycles whose command arrives at
    /// `frame_clock` and starts `start_clocks` later. All clocks count from the start of the
    /// first active line of a frame. A line starts with its back porch and ends with its
    /// horizontal sync.
    pub fn drawing_clocks(
        &self,
        frame_clock: u64,
        cycle_count: u32,
        start_clocks: u64,
    ) -> DrawingClocks {
        let start_clock = frame_clock + start_clocks;
        DrawingClocks {
            flag_rise: start_clock - DRAWING_FLAG_LEAD_CLOCKS,
            end: self.drawing_end_clock(start_clock, cycle_count.max(1)),
        }
    }

    /// Returns the GDC clock at which the last of `cycle_count` drawing cycles that start at
    /// `start_clock` ends.
    fn drawing_end_clock(&self, start_clock: u64, cycle_count: u32) -> u64 {
        let mut remaining_cycles = u64::from(cycle_count);

        let back_porch = u64::from(self.hbp) * DISPLAY_CYCLE_CLOCKS;
        let active = u64::from(self.aw) * DISPLAY_CYCLE_CLOCKS;
        let front_porch = u64::from(self.hfp) * DISPLAY_CYCLE_CLOCKS;
        let sync = u64::from(self.hs) * DISPLAY_CYCLE_CLOCKS;
        let line_clocks = back_porch + active + front_porch + sync;
        let active_lines = u64::from(self.al) * self.vertical_multiplier();
        let total_lines = self.frame_lines();
        let window_end = if self.is_slave {
            back_porch + active + front_porch
        } else {
            line_clocks
        };

        let displayed_windows: LineWindows = [(0, back_porch), (back_porch + active, window_end)];
        let blank_windows: LineWindows = [(0, window_end), (0, 0)];
        let blank_cycles = window_cycles(&blank_windows, 0);
        let frame_cycles = if self.display_enabled {
            window_cycles(&displayed_windows, 0) * active_lines
                + blank_cycles * (total_lines - active_lines.min(total_lines))
        } else {
            blank_cycles * total_lines
        };
        if line_clocks == 0 || frame_cycles == 0 {
            return start_clock + remaining_cycles * DRAWING_CYCLE_CLOCKS;
        }

        let mut line = start_clock / line_clocks;
        let mut offset = start_clock % line_clocks;
        loop {
            if offset == 0 && remaining_cycles > frame_cycles {
                let frames = (remaining_cycles - 1) / frame_cycles;
                line += frames * total_lines;
                remaining_cycles -= frames * frame_cycles;
            }
            let windows = if self.display_enabled && line % total_lines < active_lines {
                &displayed_windows
            } else {
                &blank_windows
            };
            for &(window_start, window_end) in windows {
                let begin = offset.max(window_start);
                let cycles = window_end.saturating_sub(begin) / DRAWING_CYCLE_CLOCKS;
                if remaining_cycles <= cycles {
                    return line * line_clocks + begin + remaining_cycles * DRAWING_CYCLE_CLOCKS;
                }
                remaining_cycles -= cycles;
            }
            line += 1;
            offset = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::DISPLAY_MODE_GRAPHICS, *};

    /// Line clocks of the 400-line graphics SYNC parameters: 53 words.
    const LINE_CLOCKS: u64 = 106;

    /// Lines of the 400-line frame.
    const FRAME_LINES: u64 = 440;

    fn slave_with_400_line_sync(display_enabled: bool) -> Gdc {
        let mut gdc = Gdc::new_slave(9_830_400);
        gdc.display_mode = DISPLAY_MODE_GRAPHICS;
        gdc.aw = 40;
        gdc.hs = 4;
        gdc.hfp = 5;
        gdc.hbp = 4;
        gdc.vs = 8;
        gdc.vfp = 7;
        gdc.vbp = 25;
        gdc.al = 400;
        gdc.interlace_mode = 0;
        gdc.dot_clock_hz = super::super::DOT_CLOCK_400LINE;
        gdc.display_enabled = display_enabled;
        gdc
    }

    #[test]
    fn the_clock_takes_two_clocks_per_graphics_word() {
        let gdc = slave_with_400_line_sync(false);
        assert_eq!(gdc.clock_hz(), 2_631_575);
    }

    /// Line clocks of the 400-line text SYNC parameters: 106 words.
    const TEXT_LINE_CLOCKS: u64 = 212;

    fn master_with_400_line_sync(display_enabled: bool) -> Gdc {
        let mut gdc = Gdc::new_master(9_830_400);
        gdc.aw = 80;
        gdc.hs = 8;
        gdc.hfp = 10;
        gdc.hbp = 8;
        gdc.vs = 8;
        gdc.vfp = 7;
        gdc.vbp = 25;
        gdc.al = 400;
        gdc.interlace_mode = 0;
        gdc.dot_clock_hz = super::super::DOT_CLOCK_400LINE;
        gdc.display_enabled = display_enabled;
        gdc
    }

    #[test]
    fn a_blanked_line_holds_24_drawing_cycles() {
        let gdc = slave_with_400_line_sync(false);
        assert_eq!(gdc.drawing_end_clock(0, 1), DRAWING_CYCLE_CLOCKS);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 24), LINE_CLOCKS + 96);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 25), 2 * LINE_CLOCKS + 4);
    }

    #[test]
    fn a_displayed_line_holds_two_cycles_in_each_porch() {
        let gdc = slave_with_400_line_sync(true);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 2), LINE_CLOCKS + 8);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 3), LINE_CLOCKS + 88 + 4);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 4), LINE_CLOCKS + 88 + 8);
        assert_eq!(gdc.drawing_end_clock(LINE_CLOCKS, 5), 2 * LINE_CLOCKS + 4);
    }

    #[test]
    fn the_vertical_blanking_lines_hold_24_cycles_while_the_display_is_on() {
        let gdc = slave_with_400_line_sync(true);
        let blanking_start = 400 * LINE_CLOCKS;
        assert_eq!(
            gdc.drawing_end_clock(blanking_start, 40 * 24),
            439 * LINE_CLOCKS + 96
        );
        assert_eq!(
            gdc.drawing_end_clock(blanking_start, 40 * 24 + 1),
            FRAME_LINES * LINE_CLOCKS + 4
        );
    }

    #[test]
    fn whole_frames_take_the_cycles_of_one_frame() {
        let gdc = slave_with_400_line_sync(true);
        let frame_cycles = 400 * 4 + 40 * 24;
        let one = gdc.drawing_end_clock(LINE_CLOCKS, 5);
        let later = gdc.drawing_end_clock(LINE_CLOCKS, 5 + 3 * frame_cycles as u32);
        assert_eq!(later - one, 3 * FRAME_LINES * LINE_CLOCKS);
    }

    #[test]
    fn the_first_cycle_starts_after_the_start_latency() {
        let gdc = slave_with_400_line_sync(false);
        for start_clocks in [
            FIGURE_START_CLOCKS,
            WORD_TRANSFER_START_CLOCKS,
            BYTE_TRANSFER_START_CLOCKS,
        ] {
            let clocks = gdc.drawing_clocks(LINE_CLOCKS, 1, start_clocks);
            assert_eq!(
                clocks.end,
                LINE_CLOCKS + start_clocks + DRAWING_CYCLE_CLOCKS
            );
        }
    }

    #[test]
    fn the_flag_rises_before_the_figure_waits_for_the_next_window() {
        let gdc = slave_with_400_line_sync(true);
        let command_clock = 2 * LINE_CLOCKS + 10 - FIGURE_START_CLOCKS;
        let clocks = gdc.drawing_clocks(command_clock, 3, FIGURE_START_CLOCKS);
        assert_eq!(
            clocks.flag_rise,
            2 * LINE_CLOCKS + 10 - DRAWING_FLAG_LEAD_CLOCKS
        );
        assert_eq!(clocks.end, 3 * LINE_CLOCKS + 4);
    }

    #[test]
    fn the_text_gdc_draws_through_the_horizontal_sync() {
        let blanked = master_with_400_line_sync(false);
        assert_eq!(blanked.drawing_end_clock(0, 53), TEXT_LINE_CLOCKS);
        assert_eq!(blanked.drawing_end_clock(0, 54), TEXT_LINE_CLOCKS + 4);
        let displayed = master_with_400_line_sync(true);
        assert_eq!(displayed.drawing_end_clock(0, 4), 16);
        assert_eq!(displayed.drawing_end_clock(0, 13), TEXT_LINE_CLOCKS);
        assert_eq!(displayed.drawing_end_clock(0, 14), TEXT_LINE_CLOCKS + 4);
    }

    #[test]
    fn a_character_takes_two_cycles_per_line_dot_times_the_square_of_the_zoom() {
        assert_eq!(character_cycles(8, 0), 16);
        assert_eq!(character_cycles(16, 0), 32);
        assert_eq!(character_cycles(8, 1), 64);
        assert_eq!(character_cycles(8, 3), 256);
    }

    #[test]
    fn a_line_without_windows_draws_without_a_display() {
        let mut gdc = slave_with_400_line_sync(true);
        gdc.aw = 0;
        gdc.hbp = 0;
        gdc.hfp = 0;
        assert_eq!(gdc.drawing_end_clock(0, 3), 12);
    }
}
