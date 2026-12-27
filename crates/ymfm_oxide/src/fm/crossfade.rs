//! Crossfade from a sounding note to the note that restarts its channel.
//!
//! A key-on resets the phase of the operators. The waveform of a note that still sounds jumps at
//! this point. The crossfade keeps a copy of the old note, lets it run on and blends it into the
//! new note.

use super::{FmChannel, FmOperator, FmRegisters};

/// Fraction bits of a gain.
const GAIN_SHIFT: u32 = 14;

/// Gain of 1.
const FULL_GAIN: i32 = 1 << GAIN_SHIFT;

/// Old notes of one channel that fade at the same time.
const OLD_NOTES: usize = 2;

/// Operators of the longest channel.
const CHANNEL_OPERATORS: usize = 4;

/// Operator list of an old note with two operators.
const TWO_OPERATORS: [Option<usize>; CHANNEL_OPERATORS] = [Some(0), Some(1), None, None];

/// Operator list of an old note with four operators.
const FOUR_OPERATORS: [Option<usize>; CHANNEL_OPERATORS] = [Some(0), Some(1), Some(2), Some(3)];

/// Returns the gain of the next note `age` samples after its key-on. It rises from 0 to 1 within
/// `length` samples with a horizontal slope at both ends.
fn next_note_gain(age: u16, length: u16) -> i32 {
    let age = u64::from(age);
    let length = u64::from(length);
    (((age * age * (3 * length - 2 * age)) << GAIN_SHIFT) / (length * length * length)) as i32
}

save_state::runtime_state! {
/// Copy of a note at the key-on that replaces it.
#[derive(Clone)]
struct OldNote {
    channel: FmChannel, // its operator list selects from `operators`
    operators: [FmOperator; CHANNEL_OPERATORS],
    age: u16,    // samples since the key-on
    length: u16, // samples of the fade
}}

impl OldNote {
    /// Copies the note of `channel` with its operators from the list of the engine.
    fn new(channel: &FmChannel, operators: &[FmOperator], length: u16) -> Self {
        let first = channel.op[0].unwrap_or(0);
        let mut copy = channel.clone();
        copy.op = if channel.op[2].is_some() {
            FOUR_OPERATORS
        } else {
            TWO_OPERATORS
        };
        Self {
            channel: copy,
            operators: channel
                .op
                .map(|operator| operators[operator.unwrap_or(first)].clone()),
            age: 0,
            length,
        }
    }

    /// Returns whether the note is in a fade and has the operators of a channel of the chip.
    fn is_valid<R: FmRegisters>(&self) -> bool {
        let has_valid_operators = if self.channel.is4op::<R>() {
            self.channel.op == FOUR_OPERATORS
        } else {
            self.channel.op == TWO_OPERATORS
        };
        has_valid_operators && self.age < self.length
    }
}

save_state::runtime_state! {
/// Key-on crossfade of one channel.
#[derive(Clone)]
pub(crate) struct KeyOnCrossfade {
    old_notes: [Option<OldNote>; OLD_NOTES], // oldest first, without a gap
}}

impl KeyOnCrossfade {
    /// Creates a crossfade without an old note.
    pub(crate) fn new() -> Self {
        Self {
            old_notes: [const { None }; OLD_NOTES],
        }
    }

    /// Drops all old notes.
    pub(crate) fn clear(&mut self) {
        self.remove_oldest(OLD_NOTES);
    }

    /// Returns whether an old note still sounds.
    pub(crate) fn is_active(&self) -> bool {
        self.old_notes[0].is_some()
    }

    /// Returns whether the old notes form a valid state for the chip.
    pub(crate) fn is_valid<R: FmRegisters>(&self) -> bool {
        let count = self.old_notes.iter().flatten().count();
        self.old_notes[..count].iter().all(Option::is_some)
            && self.old_notes.iter().flatten().all(OldNote::is_valid::<R>)
    }

    fn remove_oldest(&mut self, count: usize) {
        self.old_notes[..count].fill_with(|| None);
        self.old_notes.rotate_left(count);
    }

    /// Starts a fade of `length` samples from the current note of `channel`. The oldest note ends
    /// when all copies are in use.
    pub(crate) fn start(&mut self, channel: &FmChannel, operators: &[FmOperator], length: u16) {
        if self.old_notes.iter().all(Option::is_some) {
            self.remove_oldest(1);
        }
        if let Some(free) = self.old_notes.iter_mut().find(|note| note.is_none()) {
            *free = Some(OldNote::new(channel, operators, length));
        }
    }

    /// Advances the fades by one sample. A finished fade ends its old note and all older ones.
    pub(crate) fn advance(&mut self) {
        for note in self.old_notes.iter_mut().flatten() {
            note.age += 1;
        }
        let finished = self
            .old_notes
            .iter()
            .rposition(|note| note.as_ref().is_some_and(|note| note.age >= note.length));
        if let Some(index) = finished {
            self.remove_oldest(index + 1);
        }
    }

    /// Clocks the operators of the old notes.
    pub(crate) fn clock<R: FmRegisters>(&mut self, env_counter: u32, lfo_raw_pm: i32, regs: &R) {
        for note in self.old_notes.iter_mut().flatten() {
            note.channel
                .clock::<R>(env_counter, lfo_raw_pm, &mut note.operators, regs);
        }
    }

    /// Blends the old notes into `new_value`, the sample of the current note.
    pub(crate) fn blend<R: FmRegisters>(
        &mut self,
        new_value: i32,
        rshift: u32,
        clipmax: i32,
        regs: &R,
    ) -> i32 {
        let mut mix = 0;
        let mut gain = FULL_GAIN;
        for note in self.old_notes.iter_mut().flatten() {
            let value = note
                .channel
                .output::<R>(rshift, clipmax, regs, &note.operators);
            mix += ((value - mix) * gain) >> GAIN_SHIFT;
            gain = next_note_gain(note.age, note.length);
        }
        mix + (((new_value - mix) * gain) >> GAIN_SHIFT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{opl::OplRegisters, opn::OpnRegisters};

    /// Verifies the ends and the direction of the gain for the shortest and for long fades.
    #[test]
    fn the_gain_rises_from_zero_to_one() {
        for length in [1, 2, 34, 55, 1_000, u16::MAX] {
            assert_eq!(next_note_gain(0, length), 0);
            assert_eq!(next_note_gain(length, length), FULL_GAIN);
            for age in 1..=length {
                assert!(next_note_gain(age, length) >= next_note_gain(age - 1, length));
            }
        }
    }

    /// Creates a crossfade with two old notes of the first channel of a chip.
    fn crossfade_with_two_notes<R: FmRegisters>() -> KeyOnCrossfade {
        let operators: Vec<FmOperator> = (0..4).map(FmOperator::new).collect();
        let mut channel = FmChannel::new(0);
        for index in 0..R::OPERATORS / R::CHANNELS {
            channel.op[index] = Some(index);
        }
        let mut crossfade = KeyOnCrossfade::new();
        crossfade.start(&channel, &operators, 55);
        crossfade.start(&channel, &operators, 55);
        crossfade
    }

    /// Verifies that a state with a gap, a finished fade or foreign operators is invalid.
    #[test]
    fn invalid_states_are_detected() {
        assert!(KeyOnCrossfade::new().is_valid::<OpnRegisters>());
        assert!(crossfade_with_two_notes::<OplRegisters>().is_valid::<OplRegisters>());
        assert!(!crossfade_with_two_notes::<OplRegisters>().is_valid::<OpnRegisters>());
        let valid = crossfade_with_two_notes::<OpnRegisters>();
        assert!(valid.is_valid::<OpnRegisters>());

        let mut gap = valid.clone();
        gap.old_notes[0] = None;
        assert!(!gap.is_valid::<OpnRegisters>());

        let changes: [fn(&mut OldNote); 3] = [
            |note| note.age = note.length,
            |note| note.channel.op[3] = Some(4),
            |note| note.channel.op[1] = None,
        ];
        for change in changes {
            let mut invalid = valid.clone();
            change(invalid.old_notes[1].as_mut().expect("the second note"));
            assert!(!invalid.is_valid::<OpnRegisters>());
        }
    }
}
