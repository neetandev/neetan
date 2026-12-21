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
//! The highest key K49 is a C above the four octaves. A divider of its own makes
//! C8 = FCLK/239 (Figure 3) for its 2' foot. 239 is half of the divisor 478 of C7.
//! The feet 4', 8' and 16' of K49 are the notes C7, C6 and C5 of the chain.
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
//! # Common dividers
//!
//! The chip has one TOS and one divider chain for all channels (Figures 2 and 3,
//! p. 262). The latch of a channel only selects the outputs of the chain through
//! the sound cross point matrix. All outputs of the chip are synchronous (p. 266,
//! wired OR).
//!
//! The model counts the ticks since the reset for the whole chip. The count always
//! runs, also with all channels off. The state of every divider follows from it:
//!
//! ```text
//! feet counter = floor(ticks / half period of the 2' foot) mod 16
//! bit 0 = 2' foot, bit 1 = 4' foot, bit 2 = 8' foot, bit 3 = 16' foot
//! ```
//!
//! A new key or a new enable mask changes the selection at its CPU cycle. Channels
//! with the same key have the same phase.
//!
//! Assumptions of the model without a source in the datasheet:
//!
//! - All twelve notes and C8 start in phase at the reset with a low level.
//! - A SYNC pulse leaves the running dividers unchanged. The datasheet uses it to
//!   start the TOS and the dividers after power on (p. 263).
//! - The dividers run from the reset on. The model leaves out the sound protector,
//!   which keeps the chip silent before the first SYNC pulse (p. 263).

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
/// 0 is silent, 1 is C, 2 is C#, ..., 12 is B. The chip has 49 keys. The note 13
/// exists only in the high octave as [`HIGHEST_KEY`].
///
/// The datasheet does not define the note 13 of the octaves 0 to 2 and the notes 14
/// and 15 of all octaves. Their silence is an assumption of the model.
const KEY_NOTE_MASK: u8 = 0x0F;
/// Position of the bits D6 and D5 of a key: the octave (datasheet Figure 4).
///
/// 0 is the low, 1 the mid low, 2 the mid high and 3 the high octave.
const KEY_OCTAVE_SHIFT: u32 = 4;
/// Bits D6 to D1 of a key that the chip latches.
pub(super) const KEY_MASK: u8 = 0x3F;
/// Highest octave of a key. Its 2' foot is the undivided TOS output.
const HIGHEST_OCTAVE: u32 = 3;

/// Key 49 of Figure 4 (p. 264): data 111101, the C above the high octave.
const HIGHEST_KEY: u8 = 0x3D;
/// Divisor of the 2' foot of [`HIGHEST_KEY`] from Figure 3 (p. 262): C8 = FCLK/239.
///
/// The value is half of the divisor 478 of C7. The feet at both clocks:
///
/// ```text
/// foot  signal  1.999360 MHz  board clock 1.9968 MHz
/// 2'    C8      8365.52 Hz    8354.81 Hz
/// 4'    C7      4182.76 Hz    4177.41 Hz
/// 8'    C6      2091.38 Hz    2088.70 Hz
/// 16'   C5      1045.69 Hz    1044.35 Hz
/// ```
const HIGHEST_KEY_DIVISOR: u32 = 239;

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
/// Default output gain of a channel. All channels have the same gain.
///
/// The equal gain agrees with the example synthesizer of the article (Figure 16,
/// p. 270). See [`CH1_AMPLITUDE`]. The value 15 belongs to this model.
const DEFAULT_CHANNEL_LEVEL: i32 = 15;
/// Amplitude of CH1 in units of the 2' foot of the other channels: sqrt(85).
///
/// CH1 has only a 2' output (Figure 9(b), p. 266). Figure 16 (p. 270) shows the mix
/// of the example synthesizer of the article:
///
/// ```text
/// foot output     diode 1S1588, 33k to the control voltage of the foot, 33k to
///                 the channel amplifier
/// channel         amplifier 4558 with 9.8k feedback, 33k to the sum
/// control voltage one slider for each foot length, common to all channels.
///                 CH1 uses the voltage of the 2' feet.
/// ```
///
/// All channels have the same resistors. CH2 to CH8 have equal levels in this
/// circuit. CH1 has the level of one 2' foot of another channel. With the feet
/// weights 1, 2, 4 and 8 this is an amplitude of 1 unit. Its RMS ratio to another
/// channel is 1 / sqrt(85) = 0.108 or -19.3 dB.
///
/// The article does not describe the PC-9801-14 board. The mix of the board has no
/// source here. The model deliberately deviates from the example synthesizer: CH1
/// gets the RMS level of the feet mix of the other channels with the same key.
///
/// The RMS of a square wave with a duty of 50 % is its amplitude. The four feet have
/// the frequency ratios 1:2:4:8 and the mean product of two of them is 0. The
/// squares of the RMS levels add up:
///
/// ```text
/// sqrt(1^2 + 2^2 + 4^2 + 8^2) = sqrt(1 + 4 + 16 + 64) = sqrt(85) = 9.2195
/// ```
const CH1_AMPLITUDE: f32 = 9.219_544;

/// Gain of the board in the mix of the machine. This value belongs to this model
/// and has no source in the datasheet.
const MIX_GAIN: i32 = 4;
/// Full scale of the 16 bit levels.
const FULL_SCALE: f32 = 32_768.0;
/// Output level for one unit of [`Oscillators::levels`].
///
/// One unit is the 2' foot of a channel with four feet. Its 16 bit level is
/// `(1 << 5) * 15 = 480`. The output level is `480 * 4 / 32768 = 0.05859375`.
///
/// The peaks and the RMS levels of the channels follow from it:
///
/// ```text
///             peak                                RMS
/// CH1         sqrt(85) * 0.05859375 = 0.54020768  0.54020768  both sides
/// CH2               15 * 0.05859375 = 0.87890625  0.54020768  both sides
/// CH3 to CH5        15 * 0.05859375 = 0.87890625  0.54020768  left
/// CH6 to CH8        15 * 0.05859375 = 0.87890625  0.54020768  right
/// ```
///
/// CH2 to CH8 have the same four outputs (Figure 9(b), p. 266). Their equal level
/// follows from the equal outputs with equal mixing resistors, as in the example
/// synthesizer (Figure 16, p. 270). Equal resistors on the PC-9801-14 board, the
/// level of CH1, the sides and the total gain are assumptions of the model.
pub(super) const OUTPUT_SCALE: f32 =
    ((DEFAULT_CHANNEL_LEVEL << LEVEL_SHIFT) * MIX_GAIN) as f32 / FULL_SCALE;

/// Ticks of half a period of the 2' foot. A silent key gives `None`.
///
/// The half period of the TOS output is `divisor / 2` clocks or `divisor` ticks.
/// Every octave below the highest one doubles it. [`HIGHEST_KEY`] has its own divider.
fn half_period(key: u8) -> Option<u32> {
    if key & KEY_MASK == HIGHEST_KEY {
        return Some(HIGHEST_KEY_DIVISOR);
    }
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

/// Level of the 2' foot alone with the volume 1 of [`DEFAULT_FEET`].
const fn shortest_foot(feet: u8) -> i32 {
    if feet & 1 != 0 {
        DEFAULT_FEET[0]
    } else {
        -DEFAULT_FEET[0]
    }
}

save_state::runtime_state! {
/// Common dividers and the selection of the channels at the end of the written sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Oscillators {
    /// Latched keys of CH1 to CH8.
    keys: [u8; CHANNELS],
    /// Enabled channels. Bit 0 is CH1.
    enable_mask: u8,
    /// Number of counted ticks since the reset. It holds the state of all dividers.
    elapsed_ticks: u64,
}}

impl Oscillators {
    /// Creates the oscillators without keys and with all channels disabled.
    pub(super) const fn new() -> Self {
        Self {
            keys: [0; CHANNELS],
            enable_mask: 0,
            elapsed_ticks: 0,
        }
    }

    /// Checks if the chip can reach this state.
    pub(super) fn validate_state(&self) -> Result<(), StateValidationError> {
        if self.keys.iter().all(|key| *key <= KEY_MASK) {
            Ok(())
        } else {
            Err(StateValidationError::new(
                "TMS3631 oscillator state is invalid",
            ))
        }
    }

    /// Whether the selection consists of `keys` and `enable_mask`.
    pub(super) fn has_selection(&self, keys: &[u8; CHANNELS], enable_mask: u8) -> bool {
        self.keys == *keys && self.enable_mask == enable_mask
    }

    /// Changes the key of a channel.
    pub(super) fn set_key(&mut self, channel: u8, key: u8) {
        if let Some(latch) = self.keys.get_mut(usize::from(channel)) {
            *latch = key;
        }
    }

    /// Changes the enabled channels. Bit 0 enables CH1.
    pub(super) fn set_enable_mask(&mut self, mask: u8) {
        self.enable_mask = mask;
    }

    /// Numbers of the enabled channels with an audible key and the half periods of their 2' feet.
    fn audible_channels(&self) -> impl Iterator<Item = (usize, u64)> {
        self.keys
            .iter()
            .enumerate()
            .filter(|(channel, _)| self.enable_mask >> channel & 1 != 0)
            .filter_map(|(channel, key)| Some((channel, u64::from(half_period(*key)?))))
    }

    /// Counts up to the next tick with an edge and returns this tick. Without an edge before
    /// `end_tick` it counts up to `end_tick`.
    ///
    /// The tick 0 at the reset counts. The first edge of a square wave is at the tick
    /// `half period - 1`.
    pub(super) fn advance_to_edge(&mut self, end_tick: u64) -> Option<u64> {
        let remaining = end_tick.saturating_sub(self.elapsed_ticks);
        let next_edge = self
            .audible_channels()
            .map(|(_, half_period)| half_period - self.elapsed_ticks % half_period)
            .min()
            .filter(|ticks| *ticks <= remaining);
        self.elapsed_ticks += next_edge.unwrap_or(remaining);
        next_edge.map(|_| self.elapsed_ticks - 1)
    }

    /// Levels of the left and the right side.
    ///
    /// The feet of the channels follow datasheet Figure 9(b) (p. 266). The article
    /// gives no sides. The sides belong to the model of the PC-9801-14 board.
    ///
    /// - CH1: single 2' foot output with [`CH1_AMPLITUDE`], center
    /// - CH2: full drawbar (16', 8', 4', 2'), center
    /// - CH3 to CH5: full drawbar, left only
    /// - CH6 to CH8: full drawbar, right only
    pub(super) fn levels(&self) -> [f32; 2] {
        let [mut single, mut center, mut left, mut right] = [0; 4];
        for (channel, half_period) in self.audible_channels() {
            let feet = (self.elapsed_ticks / half_period) as u8 & FEET_MASK;
            match channel {
                0 => single = shortest_foot(feet),
                1 => center = feet_mix(feet),
                2..=4 => left += feet_mix(feet),
                _ => right += feet_mix(feet),
            }
        }
        [left, right].map(|side| CH1_AMPLITUDE * single as f32 + (center + side) as f32)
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

    /// Data of the keys K1 to K49 of Figure 4 (p. 264).
    fn keys() -> impl Iterator<Item = u8> {
        (0..4)
            .flat_map(|octave| (1..=12).map(move |note| octave << 4 | note))
            .chain([0b11_1101])
    }

    /// Oscillators with one key on the channels of `mask`.
    fn oscillators_with_key(mask: u8, key: u8) -> Oscillators {
        let mut oscillators = Oscillators::new();
        for channel in (0..CHANNELS as u8).filter(|channel| mask >> channel & 1 != 0) {
            oscillators.set_key(channel, key);
        }
        oscillators.set_enable_mask(mask);
        oscillators
    }

    /// Counts up to `end_tick` over all edges.
    fn run_to(oscillators: &mut Oscillators, end_tick: u64) {
        while oscillators.advance_to_edge(end_tick).is_some() {}
    }

    /// RMS of both sides in the ticks 0 to `end_tick`.
    fn rms(oscillators: &mut Oscillators, end_tick: u64) -> [f64; 2] {
        let mut sums = [0.0; 2];
        let mut start = 0;
        while start < end_tick {
            let levels = oscillators.levels();
            let end = oscillators
                .advance_to_edge(end_tick)
                .map_or(end_tick, |tick| tick + 1);
            for (sum, level) in sums.iter_mut().zip(levels) {
                *sum += f64::from(level).powi(2) * (end - start) as f64;
            }
            start = end;
        }
        sums.map(|sum| (sum / end_tick as f64).sqrt())
    }

    /// Whether the foot with the bit number `foot` is high after `ticks`.
    fn is_foot_high(key: u8, foot: u32, ticks: u64) -> bool {
        // The levels -15 to 15 of Figure 13(b) are 16 steps of 2.
        let mut oscillators = oscillators_with_key(0x04, key);
        run_to(&mut oscillators, ticks);
        let step = (oscillators.levels()[0] as i32 + 15) / 2;
        step >> foot & 1 != 0
    }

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
    fn key_49_is_the_c_above_the_highest_octave() {
        // Data 111101 of Figure 4 (p. 264) and the divider 239 of Figure 3 (p. 262).
        const KEY_49: u8 = 0b11_1101;
        const HIGHEST_C: u8 = 0b11_0001;
        let board_clock = f64::from(TMS3631_FCLK);
        for (foot, expected) in (0..).zip([8_354.81, 4_177.41, 2_088.70, 1_044.35]) {
            let frequency = foot_frequency(KEY_49, foot, board_clock);
            assert!(
                (frequency - expected).abs() < 0.005,
                "{foot}: {frequency} Hz"
            );
            let divided = board_clock / 239.0 / f64::from(1u32 << foot);
            assert!((frequency - divided).abs() < 1e-9);
        }
        // C8 is an octave above C7 of Table 2. The feet 4', 8' and 16' are C7, C6 and C5.
        for foot in 1..4 {
            assert_eq!(
                foot_frequency(KEY_49, foot, DATASHEET_CLOCK),
                foot_frequency(HIGHEST_C, foot - 1, DATASHEET_CLOCK)
            );
        }
    }

    #[test]
    fn undefined_codes_are_silent() {
        let undefined = [
            0x00, 0x10, 0x20, 0x30, 0x0D, 0x1D, 0x2D, 0x0E, 0x1E, 0x2E, 0x3E, 0x0F, 0x1F, 0x2F,
            0x3F,
        ];
        // Figure 4 defines 49 of the 64 codes.
        assert_eq!(keys().count(), 49);
        assert_eq!(undefined.len(), 64 - 49);
        for key in undefined {
            assert_eq!(half_period(key), None);
            let mut oscillators = oscillators_with_key(0xFF, key);
            assert_eq!(oscillators.levels(), [0.0; 2]);
            assert_eq!(oscillators.advance_to_edge(100_000), None);
            assert_eq!(oscillators.levels(), [0.0; 2]);
        }
        for key in keys() {
            assert_ne!(oscillators_with_key(0x24, key).levels(), [0.0; 2]);
        }
    }

    #[test]
    fn center_channels_have_the_rms_of_a_side_channel() {
        for key in keys() {
            // One period of the 16' foot has 16 half periods of the 2' foot.
            let period = 16 * u64::from(half_period(key).unwrap());
            let rms_of = |mask| rms(&mut oscillators_with_key(mask, key), period);
            let side = rms_of(0x04)[0];
            assert_eq!(rms_of(0x04), [side, 0.0]);
            assert_eq!(rms_of(0x20), [0.0, side]);
            // The square waves 1, 2, 4 and 8 of Figure 13(b) (p. 267): 1 + 4 + 16 + 64 = 85.
            assert!((side - 85.0f64.sqrt()).abs() < 1e-9);
            for (channel, mask) in [(1, 0x01), (2, 0x02)] {
                for center in rms_of(mask) {
                    let difference = 20.0 * (center / side).log10();
                    assert!(
                        difference.abs() < 0.000_01,
                        "CH{channel}, key {key:02X}: {difference} dB"
                    );
                }
            }
        }
    }

    #[test]
    fn channels_with_one_key_add_up_after_every_history() {
        const HISTORY_TICKS: u64 = 50_000;
        for key in keys() {
            // The channels play other keys and pause at other times.
            let mut oscillators = Oscillators::new();
            for (step, history_key) in (1..).zip(keys()) {
                let channel = (step * 5 % 8) as u8;
                oscillators.set_key(channel, history_key);
                oscillators.set_enable_mask((step * 37) as u8);
                run_to(&mut oscillators, step * 1_013);
            }
            for channel in 0..CHANNELS as u8 {
                oscillators.set_key(channel, key);
            }
            let mut single = oscillators_with_key(0x04, key);
            let mut end_tick = HISTORY_TICKS;
            for _ in 0..40 {
                run_to(&mut oscillators, end_tick);
                run_to(&mut single, end_tick);
                let [level, _] = single.levels();
                for (mask, expected) in [
                    (0x02, [level; 2]),
                    (0x04, [level, 0.0]),
                    (0x0C, [2.0 * level, 0.0]),
                    (0x18, [2.0 * level, 0.0]),
                    (0x1C, [3.0 * level, 0.0]),
                    (0x60, [0.0, 2.0 * level]),
                    (0xE0, [0.0, 3.0 * level]),
                    (0xFE, [4.0 * level; 2]),
                ] {
                    oscillators.set_enable_mask(mask);
                    assert_eq!(oscillators.levels(), expected, "mask {mask:02X}");
                }
                end_tick += 577;
            }
        }
    }

    #[test]
    fn a_foot_equals_the_next_longer_foot_of_the_next_octave() {
        // The 8' foot of C1 to B1 and the 16' foot of C2 to B2 are the same wire in Figure 3.
        for (key, next_octave) in (0..3)
            .flat_map(|octave| (1..=12).map(move |note| octave << 4 | note))
            .map(|key| (key, key + 0x10))
            .chain([(0x31, 0x3D)])
        {
            for ticks in (0..200_000).step_by(1_999) {
                for foot in 0..3 {
                    assert_eq!(
                        is_foot_high(key, foot, ticks),
                        is_foot_high(next_octave, foot + 1, ticks),
                        "key {key:02X}, foot {foot}, tick {ticks}"
                    );
                }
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
        let squares: i32 = DEFAULT_FEET.into_iter().map(|volume| volume * volume).sum();
        assert_eq!(squares, 85);
        assert_eq!(CH1_AMPLITUDE, 85.0f32.sqrt());
        assert!((CH1_AMPLITUDE * OUTPUT_SCALE - 0.540_207_7).abs() < 1e-7);
        assert_eq!(OUTPUT_SCALE, 0.058_593_75);
        // 16 bit level of a full side channel: (15 << 5) * 15 = 7200.
        let full_side = (feet_mix(15) << LEVEL_SHIFT) * DEFAULT_CHANNEL_LEVEL;
        assert_eq!(full_side, 7_200);
        let level = (full_side * MIX_GAIN) as f32 / FULL_SCALE;
        assert_eq!(level, feet_mix(15) as f32 * OUTPUT_SCALE);
    }
}
