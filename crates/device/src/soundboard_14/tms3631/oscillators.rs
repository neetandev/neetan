//! Tone generation of the TMS3631: top octave synthesizer, dividers and feet.
//!
//! All page numbers refer to the datasheet article in Transistor Gijutsu June 1983.
//!
//! # Divider chain
//!
//! Figure 3 (p. 262) shows the chain. The top octave synthesizer (TOS) divides
//! the input clock FCLK by the divisors of Table 2 and gives the notes C7 to B7.
//! Six flip-flop stages follow. Each stage divides by 2, down to C1 to B1.
//!
//! ```text
//! TOS output = FCLK / divisor                                     C7 to B7
//! 2' foot    = TOS output / 2^(3 - octave)    octave 0 to 3 of the key
//! 4' foot    = 2' foot / 2
//! 8' foot    = 2' foot / 4
//! 16' foot   = 2' foot / 8                    lowest octave:      C1 to B1
//! ```
//!
//! Three of the six stages select the octave of the key. The other three make
//! the feet 4', 8' and 16'. The 2' foot of the highest octave is the undivided
//! TOS output.
//!
//! Example (p. 263, CLK): key 34 (data 0x2A, octave 2, note A) gives A = 440 Hz
//! at FCLK = 440 * 284 * 2^4 = 1.999360 MHz. The TOS output is
//! 1999360 / 284 = 7040 Hz. The octave 2 divides it by 2 and the 16' foot by 8:
//! 7040 / 2 / 8 = 440 Hz. The factor 2^4 of the datasheet holds both divisions.
//! At the board clock the same key gives 1996800 / 284 / 16 = 439.44 Hz. The
//! highest octave (data 0x3A) has 878.87 Hz on its 16' foot.
//!
//! The octave numbers of the article are one lower than the usual ones. The
//! article calls the tone of 440 Hz A3 and the tone of 7040 Hz A7.
//!
//! # Ticks
//!
//! All outputs are square waves with a duty of 50 % (p. 267). A TOS output has a
//! half period of `divisor / 2` input clocks. Some divisors are odd. The
//! oscillators count ticks with twice the rate of the input clock and every half
//! period is a whole number of ticks:
//!
//! ```text
//! half period of the 2' foot = divisor * 2^(3 - octave) ticks
//! ```
//!
//! # Phase of the channels
//!
//! The chip has one TOS and one divider chain for all channels, and all its
//! outputs are synchronous (p. 266, wired OR). This model gives each channel its
//! own dividers. They hold their phase while the channel is silent, and a new
//! key continues the phase.

use save_state::StateValidationError;

/// Chip master clock on a PC-9801-14 board: 7.9872 MHz / 4 = 1.9968 MHz.
///
/// The clock comes from the 8 MHz system clock of the PC-98. The datasheet's
/// ideal calibration of 1.99936 MHz (p. 263, CLK) would produce A4 = 440 Hz
/// exactly. The board clock produces A4 ~ 439.44 Hz (about 0.13% flat). The chip
/// permits up to 2.2 MHz (Table 3, p. 263).
pub(super) const TMS3631_FCLK: u32 = 1_996_800;

/// Counted ticks per cycle of the chip clock. A half cycle is the half period of
/// the divisor 1.
const TICKS_PER_CLOCK: u32 = 2;

/// Rate of the counted ticks in Hz: 2 * 1.9968 MHz = 3.9936 MHz.
pub(super) const TICK_HERTZ: u32 = TICKS_PER_CLOCK * TMS3631_FCLK;

/// Number of channels of the chip.
pub(super) const CHANNELS: usize = 8;

/// Top octave TOS divisors from datasheet Table 2 (p. 263).
///
/// Indexed by note: `[C, C#, D, D#, E, F, F#, G, G#, A, A#, B]`. The output
/// frequency of the TOS is `FCLK / divisor`. The comments give this frequency at
/// the datasheet clock of 1.999360 MHz (column Fx of Table 2) and at the board
/// clock of 1.9968 MHz.
///
/// The largest deviation from the ideal scale is 0.11 % (D, Fx/Fo = 0.998874).
/// The text on p. 262 states about 0.1 %.
const TOP_OCTAVE_DIVISORS: [u32; 12] = [
    478, // C   (FCLK/478 = 4182.762 Hz, board 4177.41 Hz)
    451, // C#  (FCLK/451 = 4433.171 Hz, board 4427.49 Hz)
    426, // D   (FCLK/426 = 4693.333 Hz, board 4687.32 Hz)
    402, // D#  (FCLK/402 = 4973.532 Hz, board 4967.16 Hz)
    379, // E   (FCLK/379 = 5275.356 Hz, board 5268.60 Hz)
    358, // F   (FCLK/358 = 5584.804 Hz, board 5577.65 Hz)
    338, // F#  (FCLK/338 = 5915.266 Hz, board 5907.69 Hz)
    319, // G   (FCLK/319 = 6267.586 Hz, board 6259.56 Hz)
    301, // G#  (FCLK/301 = 6642.392 Hz, board 6633.89 Hz)
    284, // A   (FCLK/284 = 7040.000 Hz, board 7030.99 Hz; A=440 when divided by 16)
    268, // A#  (FCLK/268 = 7460.299 Hz, board 7450.75 Hz)
    253, // B   (FCLK/253 = 7902.609 Hz, board 7892.49 Hz)
];

/// Bits D4 to D1 of a key: the note (datasheet Figure 4, p. 264).
///
/// 0 is silent, 1 is C, 2 is C#, ..., 12 is B. The chip has 49 keys. Key 49 (data
/// 0x3D) is the C above the highest octave with its own divider FCLK/239
/// (Figure 3). This model keeps key 49 silent, like the undefined notes 14 and 15.
const KEY_NOTE_MASK: u8 = 0x0F;
/// Position of the bits D6 and D5 of a key: the octave (datasheet Figure 4).
///
/// 0 is the low, 1 the mid low, 2 the mid high and 3 the high octave.
const KEY_OCTAVE_SHIFT: u32 = 4;
/// Bits D6 to D1 of a key that the chip latches.
pub(super) const KEY_MASK: u8 = 0x3F;
/// Highest octave of a key. Its 2' foot is the undivided TOS output.
const HIGHEST_OCTAVE: u32 = 3;

/// Default foot volumes, in `[2', 4', 8', 16']` order.
///
/// Datasheet Figure 13(b) (p. 267, text on p. 266) gives the example mix
/// `Va:Vb:Vc:Vd = 8:4:2:1` for the feet 16', 8', 4' and 2'. The 16' foot is the
/// heaviest and the 2' foot the lightest. Bit 0 of the feet counter is the 2'
/// foot and the array is `[1, 2, 4, 8]`.
///
/// These weights give a staircase of 16 equal steps. The datasheet calls it an
/// approximate sawtooth.
const DEFAULT_FEET: [i32; 4] = [1, 2, 4, 8];
/// Mask of the feet counter with the levels of the four feet.
///
/// Bit 0 is the 2' foot, bit 1 the 4' foot, bit 2 the 8' foot and bit 3 the 16'
/// foot. The counter counts the edges of the 2' foot. Each bit is a divider by 2
/// for the next foot.
const FEET_MASK: u8 = 0x0F;

/// Bits by which the feet mix is scaled up in 16 bit levels.
const LEVEL_SHIFT: u32 = 5;
/// Default output gain of a channel.
const DEFAULT_CHANNEL_LEVEL: i32 = 15;
/// Output gain of the center channels CH1 and CH2: 15 << 5 = 480.
const CENTER_LEVEL: i32 = DEFAULT_CHANNEL_LEVEL << LEVEL_SHIFT;
/// Output gain of the side channels CH3 to CH8.
const SIDE_LEVEL: i32 = DEFAULT_CHANNEL_LEVEL;
/// Weight of a center channel against a side channel: 480 / 15 = 32.
///
/// This balance belongs to this model. The datasheet has no levels for the mix of
/// the channels.
const CENTER_WEIGHT: i32 = CENTER_LEVEL / SIDE_LEVEL;

/// Gain of the board in the mix of the machine. This value belongs to this model
/// and has no source in the datasheet.
const MIX_GAIN: i32 = 4;
/// Full scale of the 16 bit levels.
const FULL_SCALE: f32 = 32_768.0;
/// Output level for one unit of [`Oscillators::levels`].
///
/// One unit is the 2' foot of a side channel. Its 16 bit level is
/// `(1 << 5) * 15 = 480`. The output level is `480 * 4 / 32768 = 0.05859375`.
///
/// The peaks of the channels follow from it:
///
/// ```text
/// CH1         1 * 32 * 0.05859375 =  1.875       both sides
/// CH2        15 * 32 * 0.05859375 = 28.125       both sides
/// CH3 to CH5 15 *      0.05859375 =  0.87890625  left
/// CH6 to CH8 15 *      0.05859375 =  0.87890625  right
/// ```
pub(super) const OUTPUT_SCALE: f32 = ((SIDE_LEVEL << LEVEL_SHIFT) * MIX_GAIN) as f32 / FULL_SCALE;

/// Ticks of half a period of the 2' foot. A silent key gives `None`.
///
/// The half period of the TOS output is `divisor / 2` clocks or `divisor` ticks.
/// Every octave below the highest one doubles it.
fn half_period(key: u8) -> Option<u32> {
    let note = usize::from(key & KEY_NOTE_MASK).checked_sub(1)?;
    let octave = u32::from((key & KEY_MASK) >> KEY_OCTAVE_SHIFT);
    let divisor = TOP_OCTAVE_DIVISORS.get(note)?;
    Some(divisor << (HIGHEST_OCTAVE - octave))
}

/// Mix of the four feet with [`DEFAULT_FEET`]. A high foot adds its volume and a
/// low foot subtracts it.
///
/// The value 0 of the counter gives -1 -2 -4 -8 = -15. The value 15 gives +15. The
/// value 8 with only the 16' foot high gives -1 -2 -4 +8 = +1.
fn feet_mix(feet: u8) -> i32 {
    DEFAULT_FEET
        .into_iter()
        .enumerate()
        .map(|(foot, volume)| {
            if feet >> foot & 1 != 0 {
                volume
            } else {
                -volume
            }
        })
        .sum()
}

save_state::runtime_state! {
/// Oscillator of one channel with its octave dividers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Oscillator {
    /// Ticks of half a period of the 2' foot for the last audible key.
    half_period: u32,
    /// Ticks since the last edge of the 2' foot.
    count: u32,
    /// Levels of the feet as a counter of the edges. See [`FEET_MASK`].
    feet: u8,
    /// Whether the present key is audible.
    has_key: bool,
}}

impl Oscillator {
    /// Creates an oscillator without a key.
    const fn new() -> Self {
        Self {
            half_period: TOP_OCTAVE_DIVISORS[0],
            count: 0,
            feet: 0,
            has_key: false,
        }
    }

    /// Changes the key. The phase stays the same.
    fn set_key(&mut self, key: u8) {
        let half_period = half_period(key);
        self.has_key = half_period.is_some();
        if let Some(half_period) = half_period {
            self.count = self.count * half_period / self.half_period;
            self.half_period = half_period;
        }
    }

    /// Counts `ticks`.
    fn advance(&mut self, ticks: u64) {
        let count = u64::from(self.count) + ticks;
        let half_period = u64::from(self.half_period);
        let edges = count / half_period;
        self.feet = self.feet.wrapping_add(edges as u8) & FEET_MASK;
        self.count = (count % half_period) as u32;
    }

    /// Level of the 2' foot alone.
    const fn shortest_foot_level(&self) -> i32 {
        if self.feet & 1 != 0 {
            DEFAULT_FEET[0]
        } else {
            -DEFAULT_FEET[0]
        }
    }

    /// Whether the chip can reach this state.
    fn is_valid(&self) -> bool {
        self.feet <= FEET_MASK
            && self.count < self.half_period
            && (0..=KEY_MASK).any(|key| half_period(key) == Some(self.half_period))
    }
}

save_state::runtime_state! {
/// Oscillators at the end of the written sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Oscillators {
    channels: [Oscillator; CHANNELS],
    enable_mask: u8,
    /// Number of counted ticks.
    elapsed_ticks: u64,
}}

impl Oscillators {
    /// Creates the oscillators without keys and with all channels disabled.
    pub(super) const fn new() -> Self {
        Self {
            channels: [Oscillator::new(); CHANNELS],
            enable_mask: 0,
            elapsed_ticks: 0,
        }
    }

    /// Checks if the chip can reach this state.
    pub(super) fn validate_state(&self) -> Result<(), StateValidationError> {
        if self.channels.iter().all(Oscillator::is_valid) {
            Ok(())
        } else {
            Err(StateValidationError::new(
                "TMS3631 oscillator state is invalid",
            ))
        }
    }

    /// Changes the key of a channel.
    pub(super) fn set_key(&mut self, channel: u8, key: u8) {
        if let Some(oscillator) = self.channels.get_mut(usize::from(channel)) {
            oscillator.set_key(key);
        }
    }

    /// Changes the enabled channels. Bit 0 enables CH1.
    pub(super) fn set_enable_mask(&mut self, mask: u8) {
        self.enable_mask = mask;
    }

    /// Whether a channel is enabled and has a key. All other channels are silent and hold their
    /// phase.
    fn is_active(&self, channel: usize) -> bool {
        self.enable_mask >> channel & 1 != 0 && self.channels[channel].has_key
    }

    /// Counts up to the next tick with an edge and returns this tick. Without an edge before
    /// `end_tick` it counts up to `end_tick`.
    pub(super) fn advance_to_edge(&mut self, end_tick: u64) -> Option<u64> {
        let remaining = end_tick.saturating_sub(self.elapsed_ticks);
        let next_edge = (0..CHANNELS)
            .filter(|channel| self.is_active(*channel))
            .map(|channel| self.channels[channel])
            .map(|oscillator| u64::from(oscillator.half_period - oscillator.count))
            .min()
            .filter(|ticks| *ticks <= remaining);
        let ticks = next_edge.unwrap_or(remaining);
        for channel in 0..CHANNELS {
            if self.is_active(channel) {
                self.channels[channel].advance(ticks);
            }
        }
        self.elapsed_ticks += ticks;
        next_edge.map(|_| self.elapsed_ticks - 1)
    }

    /// Levels of the left and the right side.
    ///
    /// The feet of the channels follow datasheet Figure 9(b) (p. 266). The article
    /// gives no sides. The sides belong to the model of the PC-9801-14 board.
    ///
    /// - CH1: single 2' foot output, center
    /// - CH2: full drawbar (16', 8', 4', 2'), center
    /// - CH3 to CH5: full drawbar, left only
    /// - CH6 to CH8: full drawbar, right only
    pub(super) fn levels(&self) -> [i32; 2] {
        let [mut center, mut left, mut right] = [0; 3];
        for (channel, oscillator) in self.channels.iter().enumerate() {
            if !self.is_active(channel) {
                continue;
            }
            match channel {
                0 => center += oscillator.shortest_foot_level(),
                1 => center += feet_mix(oscillator.feet),
                2..=4 => left += feet_mix(oscillator.feet),
                _ => right += feet_mix(oscillator.feet),
            }
        }
        [left, right].map(|side| CENTER_WEIGHT * center + side)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clock of datasheet Table 2 (p. 263) in Hz.
    const DATASHEET_CLOCK: f64 = 1_999_360.0;

    /// Rows C7 to B7 of datasheet Table 2 (p. 263): divisor, frequency Fx at 1.999360 MHz, ideal
    /// frequency Fo (London pitch of 1939) and Fx/Fo.
    const TABLE_2: [(u32, f64, f64, f64); 12] = [
        (478, 4_182.762, 4_185.984, 0.999_230),
        (451, 4_433.171, 4_434.944, 0.999_600),
        (426, 4_693.333, 4_698.624, 0.998_874),
        (402, 4_973.532, 4_978.048, 0.999_093),
        (379, 5_275.356, 5_273.984, 1.000_260),
        (358, 5_584.804, 5_587.712, 0.999_480),
        (338, 5_915.266, 5_919.872, 0.999_222),
        (319, 6_267.586, 6_271.872, 0.999_317),
        (301, 6_642.392, 6_644.864, 0.999_628),
        (284, 7_040.000, 7_040.000, 1.000_000),
        (268, 7_460.299, 7_458.560, 1.000_233),
        (253, 7_902.609, 7_902.080, 1.000_067),
    ];

    /// Frequency of the foot with the bit number `foot` in Hz at a chip clock.
    fn foot_frequency(key: u8, foot: u32, chip_clock: f64) -> f64 {
        let half_period = half_period(key).expect("the key is audible") << foot;
        chip_clock * f64::from(TICKS_PER_CLOCK) / f64::from(2 * half_period)
    }

    #[test]
    fn highest_octave_has_the_frequencies_of_table_2() {
        let mut largest_error = 0.0f64;
        for (note, (divisor, frequency, ideal, ratio)) in (1..).zip(TABLE_2) {
            assert_eq!(half_period(3 << 4 | note), Some(divisor));
            let actual = foot_frequency(3 << 4 | note, 0, DATASHEET_CLOCK);
            assert!(
                (actual - frequency).abs() < 0.000_6,
                "note {note}: {actual} Hz"
            );
            // The table has six decimals.
            assert!((actual / ideal - ratio).abs() < 1.1e-6, "note {note}");
            largest_error = largest_error.max((actual / ideal - 1.0).abs());
        }
        // The text on p. 262 states about 0.1 %.
        assert!((largest_error - 0.001_126).abs() < 1e-6);
    }

    #[test]
    fn key_34_is_a_440_at_the_datasheet_clock() {
        // Data 101010 of Figure 4: octave 2 and note A.
        const KEY_34: u8 = 0b10_1010;
        // p. 263, CLK: 440 * 284 * 2^4 = 1.999360 MHz.
        assert_eq!(440.0 * 284.0 * 16.0, DATASHEET_CLOCK);
        assert_eq!(foot_frequency(KEY_34, 3, DATASHEET_CLOCK), 440.0);
        assert_eq!(foot_frequency(KEY_34, 0, DATASHEET_CLOCK), 3_520.0);
        // The board clock is 0.13 % lower.
        let board = foot_frequency(KEY_34, 3, f64::from(TMS3631_FCLK));
        assert!((board - 439.437).abs() < 0.001, "{board} Hz");
    }

    #[test]
    fn lower_octaves_and_longer_feet_divide_by_two() {
        for note in 1..=12 {
            let top = foot_frequency(3 << 4 | note, 0, DATASHEET_CLOCK);
            for octave in 0..4u8 {
                for foot in 0..4 {
                    let stages = u32::from(3 - octave) + foot;
                    let frequency = foot_frequency(octave << 4 | note, foot, DATASHEET_CLOCK);
                    assert_eq!(frequency, top / f64::from(1u32 << stages));
                }
            }
        }
    }

    #[test]
    fn notes_outside_of_the_scale_are_silent() {
        for octave in 0..4u8 {
            for note in [0, 13, 14, 15] {
                assert_eq!(half_period(octave << 4 | note), None);
            }
        }
    }

    #[test]
    fn feet_mix_matches_the_datasheet_example() {
        // All feet low: -1 -2 -4 -8 = -15.
        assert_eq!(feet_mix(0), -15);
        // All feet high: +1 +2 +4 +8 = +15.
        assert_eq!(feet_mix(15), 15);
        // Only the 16' foot high: -1 -2 -4 +8 = +1.
        assert_eq!(feet_mix(8), 1);
        // Figure 13(b): the mix 8:4:2:1 is a staircase with 16 equal steps.
        for feet in 0..15 {
            assert_eq!(feet_mix(feet + 1) - feet_mix(feet), 2);
        }
    }

    #[test]
    fn levels_follow_from_the_gains_of_the_channels() {
        assert_eq!(CENTER_WEIGHT, 32);
        assert_eq!(OUTPUT_SCALE, 0.058_593_75);
        // 16 bit level of a full side channel: (15 << 5) * 15 = 7200.
        let full_side = (feet_mix(15) << LEVEL_SHIFT) * SIDE_LEVEL;
        assert_eq!(full_side, 7_200);
        let level = (full_side * MIX_GAIN) as f32 / FULL_SCALE;
        assert_eq!(level, feet_mix(15) as f32 * OUTPUT_SCALE);
    }
}
