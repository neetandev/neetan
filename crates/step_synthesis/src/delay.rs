//! Selection of the common delay.

/// Common delay of all sources in output frames.
///
/// A longer delay allows a longer kernel with a steeper filter. Rates from 44100 Hz have a flat pass band
/// up to 20 kHz with every delay.
///
/// A slower stream has a low pass with a transition centered at half of its rate. The transition is at most
/// 6750, 3375 or 2250 Hz wide for 15, 31 or 47 frames. Tones below it keep their level within 0.17 dB.
///
/// The usable rates start at 6000 Hz for 15 frames, at 3000 Hz for 31 frames and at 2000 Hz for 47 frames.
/// From there on, the ripple of a constant level is below -70 dB. The images of the tones below the
/// transition stay below these levels:
///
/// | rates from | 15 frames | 31 frames | 47 frames |
/// | ---------- | --------- | --------- | --------- |
/// | 8000 Hz    | -90 dB    | -97 dB    | -99 dB    |
/// | 6000 Hz    | -88 dB    | -97 dB    | -99 dB    |
/// | 5200 Hz    | -78 dB    | -97 dB    | -99 dB    |
/// | 3900 Hz    | -56 dB    | -95 dB    | -99 dB    |
/// | 3000 Hz    | -39 dB    | -92 dB    | -98 dB    |
/// | 2000 Hz    | -22 dB    | -58 dB    | -92 dB    |
/// | 1000 Hz    | -6 dB     | -22 dB    | -40 dB    |
///
/// Below the usable rates the output has clear images, and a constant level gets a ripple. At 1000 Hz the
/// ripple reaches 120, 25 or 6 percent of the level for 15, 31 or 47 frames. Even slower streams become
/// separate pulses with a level far above the samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delay {
    /// 15 frames, 0.31 ms.
    _15,
    /// 31 frames, 0.65 ms.
    _31,
    /// 47 frames, 0.98 ms.
    #[default]
    _47,
}

impl Delay {
    /// Every selectable delay.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 3] = [Self::_15, Self::_31, Self::_47];

    /// Number of output frames between an input time and its output.
    pub const fn frames(self) -> usize {
        self.taps() / 2 - 1
    }

    /// Kernel length in output frames.
    pub(crate) const fn taps(self) -> usize {
        match self {
            Self::_15 => crate::table::TAPS_FOR_DELAY_15,
            Self::_31 => crate::table::TAPS_FOR_DELAY_31,
            Self::_47 => crate::table::TAPS_FOR_DELAY_47,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_in_frames_matches_the_name() {
        assert_eq!(Delay::_15.frames(), 15);
        assert_eq!(Delay::_31.frames(), 31);
        assert_eq!(Delay::_47.frames(), 47);
        assert_eq!(Delay::default(), Delay::_47);
    }
}
