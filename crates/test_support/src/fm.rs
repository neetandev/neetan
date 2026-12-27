//! Register writes of FM chips for tests of the time of their sound.
//!
//! A held tone stops the phase of a sounding operator. The operator then holds a constant level, and a
//! change of its total level is a step. Every tone starts without a level.
//!
//! A [`RestartedNote`] is loud at its second key-on. The key-on crossfade then changes its sound.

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

/// Milliseconds of the first note of a [`RestartedNote`].
const FIRST_NOTE_MILLISECONDS: f64 = 10.3;

/// Milliseconds between the key-off and the second key-on of a [`RestartedNote`].
const KEY_OFF_MILLISECONDS: f64 = 0.4;

/// Milliseconds of one read of the sound of a [`RestartedNote`].
const READ_MILLISECONDS: f64 = 5.0;

/// Reads after the second key-on of a [`RestartedNote`].
const READS_AFTER_RESTART: u32 = 2;

/// Register writes of a note with a slow release that a second key-on restarts.
#[derive(Clone, Copy, Debug)]
pub struct RestartedNote {
    /// Writes of the note up to its first key-on.
    pub tone: &'static [(u8, u8)],
    /// Write of the key-off.
    pub key_off: (u8, u8),
    /// Write of the key-on.
    pub key_on: (u8, u8),
}

/// Restarted note on channel 1 of an OPN, OPNA or OPN2.
pub const OPN_RESTART: RestartedNote = RestartedNote {
    tone: &[
        (0xB0, 0x07),
        (0xB4, 0xC0),
        (0x30, 0x01),
        (0x40, 0x00),
        (0x44, 0x7F),
        (0x48, 0x7F),
        (0x4C, 0x7F),
        (0x50, 0x1F),
        (0x60, 0x00),
        (0x70, 0x00),
        (0x80, 0x01),
        (0xA4, 0x22),
        (0xA0, 0x69),
    ],
    key_off: (0x28, 0x00),
    key_on: (0x28, 0xF0),
};

/// Restarted note on channel 1 of an OPL.
pub const OPL_RESTART: RestartedNote = RestartedNote {
    tone: &[
        (0x20, 0x21),
        (0x23, 0x21),
        (0x40, 0x3F),
        (0x43, 0x00),
        (0x60, 0xF0),
        (0x63, 0xF0),
        (0x80, 0x01),
        (0x83, 0x01),
        (0xC0, 0x31),
        (0xA0, 0x98),
    ],
    key_off: (0xB0, 0x15),
    key_on: (0xB0, 0x35),
};

/// Restarted note on channel 1 of an OPLL. The modulator decays to silence. Its phase restarts
/// while the carrier is loud.
pub const OPLL_RESTART: RestartedNote = RestartedNote {
    tone: &[
        (0x00, 0x01),
        (0x01, 0x21),
        (0x02, 0x10),
        (0x03, 0x00),
        (0x04, 0xFF),
        (0x05, 0xF0),
        (0x06, 0xFF),
        (0x07, 0x01),
        (0x30, 0x00),
        (0x10, 0x98),
    ],
    key_off: (0x20, 0x05),
    key_on: (0x20, 0x15),
};

/// Restarted note on channel 1 of an OPM.
pub const OPM_RESTART: RestartedNote = RestartedNote {
    tone: &[
        (0x20, 0xC7),
        (0x28, 0x4A),
        (0x40, 0x01),
        (0x60, 0x00),
        (0x80, 0x1F),
        (0xE0, 0x01),
    ],
    key_off: (0x08, 0x00),
    key_on: (0x08, 0x08),
};

impl RestartedNote {
    /// Plays the note on a machine with `clock_hz` cycles a second and returns its interleaved sound.
    ///
    /// `write` writes a register at a cycle. `read` stores the sound up to a cycle and returns the
    /// number of its samples.
    pub fn play<Machine>(
        &self,
        machine: &mut Machine,
        clock_hz: f64,
        write: impl Fn(&mut Machine, u64, (u8, u8)),
        read: impl Fn(&mut Machine, u64, &mut [f32]) -> usize,
    ) -> Vec<f32> {
        let cycle = |milliseconds: f64| (milliseconds / 1_000.0 * clock_hz) as u64;
        let mut sound = Vec::new();
        let mut read_until = |machine: &mut Machine, milliseconds: f64| {
            let mut output = [0.0; 4_096];
            let count = read(machine, cycle(milliseconds), &mut output);
            sound.extend_from_slice(&output[..count]);
        };
        for &register_write in self.tone {
            write(machine, 0, register_write);
        }
        write(machine, 0, self.key_on);
        read_until(machine, READ_MILLISECONDS);
        read_until(machine, 2.0 * READ_MILLISECONDS);
        write(machine, cycle(FIRST_NOTE_MILLISECONDS), self.key_off);
        let restart = FIRST_NOTE_MILLISECONDS + KEY_OFF_MILLISECONDS;
        write(machine, cycle(restart), self.key_on);
        for index in 1..=READS_AFTER_RESTART {
            read_until(machine, restart + f64::from(index) * READ_MILLISECONDS);
        }
        sound
    }
}

/// Asserts that the key-on crossfade changes the sound of a restarted note. `play` returns the sound
/// with the crossfade on or off.
pub fn assert_crossfade_changes_the_sound(name: &str, play: impl Fn(bool) -> Vec<f32>) {
    let off = play(false);
    assert!(
        off.iter().any(|sample| sample.abs() > 0.01),
        "{name}: the note is silent"
    );
    assert_eq!(off, play(false), "{name}: the sound is deterministic");
    assert_ne!(off, play(true), "{name}: the crossfade is missing");
}
