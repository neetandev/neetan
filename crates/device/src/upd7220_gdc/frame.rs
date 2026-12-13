//! Frame timing of the uPD7220: the frame periods in CPU cycles and the VSYNC and HBLANK status
//! bits at a position in the frame.
//!
//! A frame starts with the first active line. The active lines follow the vertical front
//! porch, the vertical sync and the vertical back porch. A line starts with its horizontal back
//! porch, then the active words, the horizontal front porch and the horizontal sync. The
//! vertical periods change at the end of the active words of a line, the rise of HBLANK. In a
//! frame of 440 lines a PC-9801VM2 counts 439 rises of HBLANK from one rise of VSYNC to the
//! next.

use super::{Gdc, STATUS_HBLANK, STATUS_VSYNC};

/// Dots of one word of the graphics GDC.
const GRAPHICS_GDC_DOTS_PER_WORD: u64 = 16;

/// Dots of one character of the text GDC.
const TEXT_GDC_DOTS_PER_WORD: u64 = 8;

/// GDC clocks of one word of the SYNC parameters.
pub(super) const DISPLAY_CYCLE_CLOCKS: u64 = 2;

/// Interlace mode of the SYNC command that repeats each field.
const INTERLACE_REPEAT_FIELD: u8 = 0x09;

impl Gdc {
    /// Returns the dots of one word of the SYNC parameters. The display circuit of the GDC sets
    /// the width of a word in every display mode.
    pub(super) fn dots_per_word(&self) -> u64 {
        if self.is_slave {
            GRAPHICS_GDC_DOTS_PER_WORD
        } else {
            TEXT_GDC_DOTS_PER_WORD
        }
    }

    /// Returns the factor of the vertical SYNC parameters to frame lines.
    pub(super) fn vertical_multiplier(&self) -> u64 {
        if self.interlace_mode == INTERLACE_REPEAT_FIELD {
            2
        } else {
            1
        }
    }

    /// Returns the words of one line: sync, back porch, active words and front porch.
    pub(super) fn line_words(&self) -> u64 {
        u64::from(self.hs + self.hbp + self.aw + self.hfp)
    }

    /// Returns the lines of one frame.
    pub(super) fn frame_lines(&self) -> u64 {
        (u64::from(self.vs + self.vbp + self.vfp) + u64::from(self.al)) * self.vertical_multiplier()
    }

    /// Returns the CPU cycles of `words` words.
    fn words_cycles(&self, words: u64) -> u64 {
        u64::from(self.cpu_clock_hz) * words * self.dots_per_word() / u64::from(self.dot_clock_hz)
    }

    /// Returns the words from the start of a line to the end of its active words.
    fn active_end_words(&self) -> u64 {
        u64::from(self.hbp + self.aw)
    }

    /// Recomputes the frame periods in CPU cycles from the SYNC parameters, the dot clock and
    /// the CPU clock. VSYNC rises at the end of the active words of the last line of the
    /// vertical front porch.
    pub fn recompute_timing(&mut self) {
        if self.aw == 0 || self.al == 0 || self.dot_clock_hz == 0 || self.cpu_clock_hz == 0 {
            return;
        }
        let multiplier = self.vertical_multiplier();
        let active_lines = u64::from(self.al) * multiplier;
        let front_porch_lines = u64::from(self.vfp) * multiplier;
        let line_words = self.line_words();
        self.vsync_period = self.words_cycles(self.frame_lines() * line_words);
        self.vsync_start_period = self.words_cycles(
            (active_lines + front_porch_lines - 1) * line_words + self.active_end_words(),
        );
    }

    /// Sets the VSYNC and HBLANK status bits for the position `frame_cycles` CPU cycles after the
    /// start of the first active line of the current frame. VSYNC is high for the lines of the
    /// vertical sync. HBLANK is high outside the active words of every line: the front porch,
    /// the sync and the back porch. A PC-9801VM2 shows VSYNC high for 8 lines and HBLANK high
    /// for 24.5 % of a line with the SYNC of its BIOS.
    pub fn update_sync_status(&mut self, frame_cycles: u64) {
        let line_clocks = self.line_words() * DISPLAY_CYCLE_CLOCKS;
        let frame_lines = self.frame_lines();
        if self.aw == 0 || line_clocks == 0 || frame_lines == 0 || self.cpu_clock_hz == 0 {
            self.status &= !(STATUS_VSYNC | STATUS_HBLANK);
            return;
        }
        let frame_clock = frame_cycles * self.clock_hz() / u64::from(self.cpu_clock_hz);
        let line_offset = frame_clock % line_clocks;
        let active_start = u64::from(self.hbp) * DISPLAY_CYCLE_CLOCKS;
        let active_end = self.active_end_words() * DISPLAY_CYCLE_CLOCKS;
        let vertical_line = (frame_clock + line_clocks - active_end) / line_clocks % frame_lines;

        let multiplier = self.vertical_multiplier();
        let vsync_start = (u64::from(self.al) + u64::from(self.vfp)) * multiplier;
        let vsync_end = vsync_start + u64::from(self.vs) * multiplier;

        let mut status = self.status & !(STATUS_VSYNC | STATUS_HBLANK);
        if (vsync_start..vsync_end).contains(&vertical_line) {
            status |= STATUS_VSYNC;
        }
        if !(active_start..active_end).contains(&line_offset) {
            status |= STATUS_HBLANK;
        }
        self.status = status;
    }
}

#[cfg(test)]
mod tests {
    use super::{super::DOT_CLOCK_400LINE, *};

    /// CPU clock of the PC-9801VM in high speed mode.
    const CPU_CLOCK_HZ: u32 = 9_830_400;

    fn text_gdc() -> Gdc {
        let mut gdc = Gdc::new_master(CPU_CLOCK_HZ);
        gdc.recompute_timing();
        gdc
    }

    /// Returns the CPU cycle of the GDC clock `clock` of the text GDC, rounded up.
    fn cycle_of_clock(gdc: &Gdc, clock: u64) -> u64 {
        (clock * u64::from(CPU_CLOCK_HZ)).div_ceil(gdc.clock_hz())
    }

    #[test]
    fn the_400_line_frame_has_440_lines_of_106_characters() {
        let gdc = text_gdc();
        let line_cycles = u64::from(CPU_CLOCK_HZ) * 106 * 8 / u64::from(DOT_CLOCK_400LINE);
        assert_eq!(line_cycles, 395);
        assert_eq!(
            gdc.vsync_period,
            u64::from(CPU_CLOCK_HZ) * 106 * 8 * 440 / u64::from(DOT_CLOCK_400LINE)
        );
        assert_eq!(gdc.vsync_period, 174_226);
        assert_eq!(gdc.vsync_start_period, 161_092);
    }

    #[test]
    fn vsync_is_high_for_eight_lines_from_the_end_of_the_front_porch() {
        let mut gdc = text_gdc();
        let line_clocks = 106 * 2;
        let active_end = 88 * 2;
        let vsync_at = |gdc: &mut Gdc, line: u64, offset: u64| {
            gdc.update_sync_status(cycle_of_clock(gdc, line * line_clocks + offset));
            gdc.status & STATUS_VSYNC != 0
        };
        assert!(!vsync_at(&mut gdc, 406, active_end - 1));
        assert!(vsync_at(&mut gdc, 406, active_end));
        assert!(vsync_at(&mut gdc, 414, active_end - 1));
        assert!(!vsync_at(&mut gdc, 414, active_end));
        assert!(vsync_at(&mut gdc, 440 + 410, 0));
    }

    #[test]
    fn hblank_is_high_outside_the_active_characters() {
        let mut gdc = text_gdc();
        let hblank_at_clock = |gdc: &mut Gdc, clock: u64| {
            gdc.update_sync_status(cycle_of_clock(gdc, clock));
            gdc.status & STATUS_HBLANK != 0
        };
        assert!(hblank_at_clock(&mut gdc, 0));
        assert!(hblank_at_clock(&mut gdc, 15));
        assert!(!hblank_at_clock(&mut gdc, 16));
        assert!(!hblank_at_clock(&mut gdc, 175));
        assert!(hblank_at_clock(&mut gdc, 176));
        assert!(hblank_at_clock(&mut gdc, 211));
        assert!(hblank_at_clock(&mut gdc, 212));
        assert!(!hblank_at_clock(&mut gdc, 212 + 16));
    }

    #[test]
    fn hblank_takes_a_quarter_of_the_line() {
        let mut gdc = text_gdc();
        let frame_cycles = gdc.vsync_period;
        let high = (0..frame_cycles)
            .filter(|&cycle| {
                gdc.update_sync_status(cycle);
                gdc.status & STATUS_HBLANK != 0
            })
            .count() as u64;
        assert_eq!(high * 1000 / frame_cycles, 245);
    }

    #[test]
    fn hblank_rises_once_per_line() {
        let mut gdc = text_gdc();
        let mut rises = 0;
        let mut high = true;
        for cycle in 0..gdc.vsync_period {
            gdc.update_sync_status(cycle);
            let now = gdc.status & STATUS_HBLANK != 0;
            if now && !high {
                rises += 1;
            }
            high = now;
        }
        assert_eq!(rises, 440);
    }

    #[test]
    fn a_graphics_gdc_word_is_16_dots_in_every_display_mode() {
        let mut gdc = Gdc::new_slave(CPU_CLOCK_HZ);
        gdc.dot_clock_hz = DOT_CLOCK_400LINE;
        (gdc.aw, gdc.hs, gdc.hfp, gdc.hbp) = (40, 4, 5, 4);
        (gdc.al, gdc.vfp, gdc.vs, gdc.vbp) = (400, 7, 8, 25);
        gdc.recompute_timing();
        let graphics_period = gdc.vsync_period;
        gdc.display_mode = 0;
        gdc.recompute_timing();
        assert_eq!(gdc.vsync_period, graphics_period);
        assert_eq!(gdc.vsync_period, text_gdc().vsync_period);
    }
}
