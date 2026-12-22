//! Register writes of FM chips for tests of the time of their sound.
//!
//! A held tone stops the phase of a sounding operator. The operator then holds a constant level, and a
//! change of its total level is a step. Every tone starts without a level.

/// Writes of a sustained OPN, OPNA or OPN2 tone on channel 1. Operator 1 is the only operator with a
/// level, and it starts with the lowest level.
pub const OPN_TONE: [(u8, u8); 14] = [
    (0xB0, 0x07),
    (0xB4, 0xC0),
    (0x30, 0x01),
    (0x40, 0x7F),
    (0x44, 0x7F),
    (0x48, 0x7F),
    (0x4C, 0x7F),
    (0x50, 0x1F),
    (0x60, 0x00),
    (0x70, 0x00),
    (0x80, 0x0F),
    (0xA4, 0x22),
    (0xA0, 0x69),
    (0x28, 0xF0),
];

/// Writes that stop the phase of [`OPN_TONE`]. The tone holds its last level.
pub const OPN_HOLD: [(u8, u8); 2] = [(0xA4, 0x00), (0xA0, 0x00)];

/// Write of the full level of operator 1 of [`OPN_TONE`].
pub const OPN_UNMUTE: [(u8, u8); 1] = [(0x40, 0x00)];

/// Write of the lowest level of operator 1 of [`OPN_TONE`].
pub const OPN_MUTE: [(u8, u8); 1] = [(0x40, 0x7F)];

/// Writes of a sustained OPL tone on channel 1 with both operators as outputs. The modulator has no
/// level, and the carrier starts with the lowest level.
pub const OPL_TONE: [(u8, u8); 11] = [
    (0x20, 0x21),
    (0x23, 0x21),
    (0x40, 0x3F),
    (0x43, 0x3F),
    (0x60, 0xF0),
    (0x63, 0xF0),
    (0x80, 0x0F),
    (0x83, 0x0F),
    (0xC0, 0x31),
    (0xA0, 0x98),
    (0xB0, 0x35),
];

/// Writes that stop the phase of [`OPL_TONE`]. The tone holds its last level.
pub const OPL_HOLD: [(u8, u8); 2] = [(0xA0, 0x00), (0xB0, 0x20)];

/// Write of the full level of the carrier of [`OPL_TONE`].
pub const OPL_UNMUTE: [(u8, u8); 1] = [(0x43, 0x00)];

/// Write of the lowest level of the carrier of [`OPL_TONE`].
pub const OPL_MUTE: [(u8, u8); 1] = [(0x43, 0x3F)];

/// Writes of the lowest OPM tone with the fastest attack on the channels 1 and 2. Channel 1 plays on
/// the left side with the full level. Channel 2 plays the same tone on the right side and starts with
/// the lowest level. The tone has 9.66 Hz with an input clock of 4 MHz.
pub const OPM_TONES: [(u8, u8); 14] = [
    (0x20, 0x47),
    (0x21, 0x87),
    (0x28, 0x00),
    (0x29, 0x00),
    (0x40, 0x00),
    (0x41, 0x00),
    (0x60, 0x00),
    (0x61, 0x7F),
    (0x80, 0x1F),
    (0x81, 0x1F),
    (0xE0, 0x0F),
    (0xE1, 0x0F),
    (0x08, 0x08),
    (0x08, 0x09),
];

/// Write of the full level of channel 2 of [`OPM_TONES`]. Both sides then have the same tone.
pub const OPM_UNMUTE: [(u8, u8); 1] = [(0x61, 0x00)];

/// Writes of the key-off of both channels of [`OPM_TONES`].
pub const OPM_KEY_OFF: [(u8, u8); 2] = [(0x08, 0x00), (0x08, 0x01)];
