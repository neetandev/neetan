//! High-level emulation of the keyboard/cassette sub-controller.
//!
//! The sub-controller scans the key matrix and reports a key to the main CPU
//! as a vectored interrupt with a key code in the port A latch. It builds the
//! key code from the key position, the held modifier keys and the kana state.
//!
//! Host events arrive as a single byte: bit 7 marks a key release, and the low
//! seven bits are the key position `row * 8 + column` in the key matrix.
//!
//! | Row | 0     | 1    | 2     | 3     | 4     | 5      | 6    | 7     |
//! | --- | ----- | ---- | ----- | ----- | ----- | ------ | ---- | ----- |
//! | 0   |       | CTRL | SHIFT | GRAPH |       |        |      |       |
//! | 1   | 1     | Q    | A     | Z     | K     | I      | 8    | ,     |
//! | 2   | 2     | W    | S     | X     | L     | O      | 9    | .     |
//! | 3   | 3     | E    | D     | C     | ;     | P      | F1   | /     |
//! | 4   | 4     | R    | F     | V     | :     | @      | F2   | _     |
//! | 5   | 5     | T    | G     | B     | ]     | [      | F3   | SPACE |
//! | 6   | 6     | Y    | H     | N     | -     | ^      | F4   | 0     |
//! | 7   | 7     | U    | J     | M     |       | YEN    | F5   |       |
//! | 8   | RET   | STOP | UP    | DOWN  | RIGHT | LEFT   | TAB  | ESC   |
//! | 9   | KANA  | INS  | DEL   | PAGE  | HOME  | MODE   | CAPS |       |

use std::collections::VecDeque;

/// Vector of a character key.
const NORMAL_KEY_VECTOR: u8 = 0x02;
/// Vector of a function key, a graphic character or a key with a special code.
const SPECIAL_KEY_VECTOR: u8 = 0x14;
/// Release marker bit on a host event.
const RELEASE_FLAG: u8 = 0x80;

/// Rows of the key matrix.
const ROW_COUNT: usize = 10;
/// Rows of the key matrix with character keys, from row 1 on.
const CHARACTER_ROW_COUNT: usize = 7;
/// Row of the modifier keys.
const MODIFIER_ROW: usize = 0;
/// Row of the SPACE key.
const SPACE_ROW: usize = 5;
/// Row of the STOP and cursor keys.
const CURSOR_ROW: usize = 8;

/// CTRL key in the modifier row.
const CONTROL_BIT: u8 = 1 << 1;
/// SHIFT key in the modifier row.
const SHIFT_BIT: u8 = 1 << 2;
/// GRAPH key in the modifier row.
const GRAPH_BIT: u8 = 1 << 3;

const KEY_F1: u8 = 0x1E;
const KEY_F2: u8 = 0x26;
const KEY_F3: u8 = 0x2E;
const KEY_F4: u8 = 0x36;
const KEY_F5: u8 = 0x3E;
const KEY_RETURN: u8 = 0x40;
const KEY_STOP: u8 = 0x41;
const KEY_UP: u8 = 0x42;
const KEY_DOWN: u8 = 0x43;
const KEY_RIGHT: u8 = 0x44;
const KEY_LEFT: u8 = 0x45;
const KEY_TAB: u8 = 0x46;
const KEY_ESCAPE: u8 = 0x47;
const KEY_KANA: u8 = 0x48;
const KEY_INSERT: u8 = 0x49;
const KEY_DELETE: u8 = 0x4A;
const KEY_PAGE: u8 = 0x4B;
const KEY_HOME: u8 = 0x4C;
const KEY_MODE: u8 = 0x4D;
const KEY_CAPS: u8 = 0x4E;

const CODE_TAB: u8 = 0x09;
const CODE_CLEAR: u8 = 0x0B;
const CODE_HOME: u8 = 0x0C;
const CODE_RETURN: u8 = 0x0D;
const CODE_INSERT: u8 = 0x12;
const CODE_ESCAPE: u8 = 0x1B;
const CODE_RIGHT: u8 = 0x1C;
const CODE_LEFT: u8 = 0x1D;
const CODE_UP: u8 = 0x1E;
const CODE_DOWN: u8 = 0x1F;
const CODE_DELETE: u8 = 0x7F;
/// Code of F1. SHIFT selects F6 to F10.
const CODE_F1: u8 = 0xF0;
/// Function keys without SHIFT.
const FUNCTION_KEY_COUNT: u8 = 5;
const CODE_STOP: u8 = 0xFA;
const CODE_CAPS: u8 = 0xFB;
const CODE_KATAKANA: u8 = 0xFC;
const CODE_MODE: u8 = 0xFD;
const CODE_KANA: u8 = 0xFE;
const CODE_PAGE: u8 = 0xFE;

/// Bits of a letter code that CTRL keeps.
const CONTROL_CODE_MASK: u8 = 0x1F;
/// Bit that differs between the hiragana and the katakana code of a character.
const KATAKANA_BIT: u8 = 0x20;

/// Cursor and STOP keys in the game key byte, at the bits of their columns.
const GAME_CURSOR_BITS: u8 = 0x3E;
/// SPACE key in the game key byte, at the bit of its column.
const GAME_SPACE_BIT: u8 = 0x80;
/// SHIFT key in the game key byte.
const GAME_SHIFT_BIT: u8 = 0x01;

/// Key codes that can wait for the latch.
const KEY_QUEUE_SIZE: usize = 8;
/// Key scans before a held key repeats for the first time (308 ms).
const FIRST_REPEAT_SCANS: u8 = 77;
/// Key scans between two repeats of a held key (48 ms).
const REPEAT_SCANS: u8 = 12;

/// Codes of the character keys by row and column. A zero marks a key without a
/// character.
type CharacterCodes = [[u8; 8]; CHARACTER_ROW_COUNT];

/// Codes without a modifier key.
const NORMAL_CODES: CharacterCodes = [
    *b"1qazki8,",
    *b"2wsxlo9.",
    *b"3edc;p\0/",
    *b"4rfv:@\0\0",
    *b"5tgb][\0 ",
    *b"6yhn-^\x000",
    *b"7ujm\0\\\0\0",
];

/// Codes with SHIFT.
const SHIFT_CODES: CharacterCodes = [
    *b"!QAZKI(<",
    *b"\"WSXLO)>",
    *b"#EDC+P\0?",
    *b"$RFV*\0\0_",
    *b"%TGB\0\0\0 ",
    *b"&YHN=\0\0\0",
    *b"'UJM\0\0\0\0",
];

/// Graphic characters with GRAPH.
const GRAPH_CODES: CharacterCodes = [
    [0x07, 0x00, 0x00, 0x00, 0x00, 0x16, 0x0D, 0x1F],
    [0x01, 0x00, 0x0C, 0x1C, 0x1E, 0x00, 0x0E, 0x1D],
    [0x02, 0x18, 0x14, 0x1A, 0x82, 0x10, 0x00, 0x80],
    [0x03, 0x12, 0x15, 0x11, 0x81, 0x00, 0x00, 0x83],
    [0x04, 0x19, 0x13, 0x1B, 0x85, 0x84, 0x00, 0x00],
    [0x05, 0x08, 0x0A, 0x00, 0x17, 0x00, 0x00, 0x0F],
    [0x06, 0x00, 0x00, 0x0B, 0x00, 0x09, 0x00, 0x00],
];

/// Hiragana codes without a modifier key.
const HIRAGANA_CODES: CharacterCodes = [
    [0xE7, 0xE0, 0xE1, 0xE2, 0xE9, 0xE6, 0xF5, 0xE8],
    [0xEC, 0xE3, 0xE4, 0x9B, 0xF8, 0xF7, 0xF6, 0xF9],
    [0x91, 0x92, 0x9C, 0x9F, 0xFA, 0x9E, 0x00, 0xF2],
    [0x93, 0x9D, 0xEA, 0xEB, 0x99, 0xDE, 0x00, 0xFB],
    [0x94, 0x96, 0x97, 0x9A, 0xF1, 0xDF, 0x00, 0x20],
    [0x95, 0xFD, 0x98, 0xF0, 0xEE, 0xED, 0x00, 0xFC],
    [0xF4, 0xE5, 0xEF, 0xF3, 0x00, 0xB0, 0x00, 0x00],
];

/// Hiragana codes with SHIFT: the small characters and the punctuation.
const HIRAGANA_SHIFT_CODES: CharacterCodes = [
    [0x00, 0x00, 0x00, 0x8F, 0x00, 0x00, 0x8D, 0xA4],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8E, 0xA1],
    [0x87, 0x88, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA5],
    [0x89, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x8A, 0x00, 0x00, 0x00, 0xA3, 0xA2, 0x00, 0x20],
    [0x8B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x86],
    [0x8C, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
];

/// The modifier key that selects the code of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modifier {
    None,
    Control,
    Shift,
    Graph,
}

save_state::runtime_state! {
/// Keyboard sub-controller state.
#[derive(Debug, Clone)]
pub struct SubHle {
    extended_keyboard: bool,
    held: [u8; ROW_COUNT],
    kana: bool,
    katakana: bool,
    waiting: VecDeque<(u8, u8)>,
    repeat_key: Option<u8>,
    repeat_scans: u8,
    latch: u8,
    latch_full: bool,
    cassette_byte_unread: bool,
}}

impl SubHle {
    /// Creates an idle sub-controller. `extended_keyboard` selects the keyboard
    /// with the MODE and CAPS keys and the codes of the keys that change a state.
    pub fn new(extended_keyboard: bool) -> Self {
        Self {
            extended_keyboard,
            held: [0; ROW_COUNT],
            kana: false,
            katakana: false,
            waiting: VecDeque::new(),
            repeat_key: None,
            repeat_scans: 0,
            latch: 0,
            latch_full: false,
            cassette_byte_unread: false,
        }
    }

    /// Records a host key event. A press queues its key code unless
    /// `scan_active` is clear.
    pub fn push_scancode(&mut self, code: u8, scan_active: bool) {
        let position = code & !RELEASE_FLAG;
        let Some(row) = self.held.get_mut(usize::from(position / 8)) else {
            return;
        };
        let column_bit = 1 << (position % 8);
        if code & RELEASE_FLAG != 0 {
            *row &= !column_bit;
            if self.repeat_key == Some(position) {
                self.repeat_key = None;
            }
            return;
        }
        *row |= column_bit;
        if scan_active {
            self.press_key(position);
        }
    }

    /// Runs one key scan. Latches the first waiting key code once the main CPU
    /// has read the latch and returns the interrupt vector to raise.
    pub fn scan(&mut self) -> Option<u8> {
        self.repeat_held_key();
        if self.latch_full {
            return None;
        }
        let (code, vector) = self.waiting.pop_front()?;
        self.fill_latch(code);
        Some(vector)
    }

    /// Latches the state of the game keys. Returns whether the latch was free.
    pub fn latch_game_keys(&mut self) -> bool {
        if self.latch_full || self.cassette_byte_unread {
            return false;
        }
        let mut game_keys = self.held[CURSOR_ROW] & GAME_CURSOR_BITS;
        game_keys |= self.held[SPACE_ROW] & GAME_SPACE_BIT;
        if self.held[MODIFIER_ROW] & SHIFT_BIT != 0 {
            game_keys |= GAME_SHIFT_BIT;
        }
        self.fill_latch(game_keys);
        true
    }

    /// Switches between the alphanumeric and the kana characters.
    pub fn toggle_kana(&mut self) {
        self.kana = !self.kana;
    }

    /// Switches between the hiragana and the katakana characters.
    pub fn toggle_katakana(&mut self) {
        self.katakana = !self.katakana;
    }

    /// Latches a demodulated cassette byte into the shared port A latch. A tape
    /// byte replaces an unread byte.
    pub fn set_cassette_byte(&mut self, byte: u8) {
        self.latch = byte;
        self.cassette_byte_unread = true;
    }

    /// Gives up an unread tape byte after the tape has stopped.
    pub fn release_cassette_byte(&mut self) {
        self.cassette_byte_unread = false;
    }

    /// The byte in the port A latch.
    pub fn latch(&self) -> u8 {
        self.latch
    }

    /// Reads the port A latch and frees it for the next byte.
    pub fn read_latch(&mut self) -> u8 {
        self.reset_latch();
        self.latch
    }

    /// Frees the port A latch for the next byte and drops an unread byte.
    pub fn reset_latch(&mut self) {
        self.latch_full = false;
        self.cassette_byte_unread = false;
    }

    fn fill_latch(&mut self, byte: u8) {
        self.latch = byte;
        self.latch_full = true;
    }

    /// Applies the state change of a pressed key, queues its code and starts
    /// the repeat.
    fn press_key(&mut self, position: u8) {
        match position {
            KEY_KANA => self.toggle_kana(),
            KEY_PAGE if self.modifier() == Modifier::Shift => self.toggle_katakana(),
            _ => {}
        }
        let Some(key_code) = self.key_code(position) else {
            return;
        };
        if self.waiting.len() < KEY_QUEUE_SIZE {
            self.waiting.push_back(key_code);
        }
        let repeats = !matches!(
            position,
            KEY_KANA | KEY_PAGE | KEY_MODE | KEY_CAPS | KEY_STOP
        );
        self.repeat_key = repeats.then_some(position);
        self.repeat_scans = FIRST_REPEAT_SCANS;
    }

    /// Queues the code of the held key again when its repeat is due and no code
    /// waits.
    fn repeat_held_key(&mut self) {
        let Some(position) = self.repeat_key else {
            return;
        };
        if self.repeat_scans > 1 {
            self.repeat_scans -= 1;
            return;
        }
        self.repeat_scans = REPEAT_SCANS;
        if self.waiting.is_empty() {
            self.waiting.extend(self.key_code(position));
        }
    }

    /// The held modifier key with the highest priority.
    fn modifier(&self) -> Modifier {
        let modifiers = self.held[MODIFIER_ROW];
        if modifiers & CONTROL_BIT != 0 {
            Modifier::Control
        } else if modifiers & SHIFT_BIT != 0 {
            Modifier::Shift
        } else if modifiers & GRAPH_BIT != 0 {
            Modifier::Graph
        } else {
            Modifier::None
        }
    }

    /// The code and the interrupt vector of a key with the current modifier and
    /// kana state, or `None` for a key without a code.
    fn key_code(&self, position: u8) -> Option<(u8, u8)> {
        let shift = self.modifier() == Modifier::Shift;
        let normal = |code| Some((code, NORMAL_KEY_VECTOR));
        let special = |code| Some((code, SPECIAL_KEY_VECTOR));
        let extended = |code| self.extended_keyboard.then_some((code, SPECIAL_KEY_VECTOR));
        match position {
            KEY_F1 => self.function_key_code(0),
            KEY_F2 => self.function_key_code(1),
            KEY_F3 => self.function_key_code(2),
            KEY_F4 => self.function_key_code(3),
            KEY_F5 => self.function_key_code(4),
            KEY_RETURN => normal(CODE_RETURN),
            KEY_STOP => special(CODE_STOP),
            KEY_UP => normal(CODE_UP),
            KEY_DOWN => normal(CODE_DOWN),
            KEY_RIGHT => normal(CODE_RIGHT),
            KEY_LEFT => normal(CODE_LEFT),
            KEY_TAB => normal(CODE_TAB),
            KEY_ESCAPE => normal(CODE_ESCAPE),
            KEY_INSERT => normal(CODE_INSERT),
            KEY_DELETE => normal(CODE_DELETE),
            KEY_HOME if shift => normal(CODE_CLEAR),
            KEY_HOME => normal(CODE_HOME),
            KEY_PAGE if shift => extended(CODE_KATAKANA),
            KEY_PAGE => normal(CODE_PAGE),
            KEY_KANA => extended(CODE_KANA),
            KEY_MODE => extended(CODE_MODE),
            KEY_CAPS => extended(CODE_CAPS),
            _ => self.character_key_code(position),
        }
    }

    /// The code and the vector of the function key at `index`.
    fn function_key_code(&self, index: u8) -> Option<(u8, u8)> {
        match self.modifier() {
            Modifier::None => Some((CODE_F1 + index, SPECIAL_KEY_VECTOR)),
            Modifier::Shift => Some((CODE_F1 + FUNCTION_KEY_COUNT + index, SPECIAL_KEY_VECTOR)),
            Modifier::Control | Modifier::Graph => None,
        }
    }

    /// The code and the vector of a character key.
    fn character_key_code(&self, position: u8) -> Option<(u8, u8)> {
        let row = usize::from(position / 8).checked_sub(1)?;
        let column = usize::from(position % 8);
        let lookup = |codes: &CharacterCodes| codes.get(row).map_or(0, |codes| codes[column]);
        let (code, vector) = match (self.modifier(), self.kana) {
            (Modifier::None, false) => (lookup(&NORMAL_CODES), NORMAL_KEY_VECTOR),
            (Modifier::Shift, false) => (lookup(&SHIFT_CODES), NORMAL_KEY_VECTOR),
            (Modifier::Graph, false) => (lookup(&GRAPH_CODES), SPECIAL_KEY_VECTOR),
            (Modifier::Control, false) => (control_code(lookup(&NORMAL_CODES)), NORMAL_KEY_VECTOR),
            (Modifier::None, true) => (self.kana_code(lookup(&HIRAGANA_CODES)), NORMAL_KEY_VECTOR),
            (Modifier::Shift, true) => (
                self.kana_code(lookup(&HIRAGANA_SHIFT_CODES)),
                NORMAL_KEY_VECTOR,
            ),
            (Modifier::Control | Modifier::Graph, true) => return None,
        };
        (code != 0).then_some((code, vector))
    }

    /// Converts a hiragana code into the code of the selected kana characters.
    fn kana_code(&self, hiragana: u8) -> u8 {
        match hiragana {
            0x86..=0x9F | 0xE0..=0xFD if self.katakana => hiragana ^ KATAKANA_BIT,
            code => code,
        }
    }
}

/// The control code of a character, or zero for a character without one.
fn control_code(character: u8) -> u8 {
    match character {
        b'a'..=b'z' | b'['..=b'^' => character & CONTROL_CODE_MASK,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_CONTROL: u8 = 0x01;
    const KEY_SHIFT: u8 = 0x02;
    const KEY_GRAPH: u8 = 0x03;
    const KEY_1: u8 = 0x08;
    const KEY_A: u8 = 0x0A;
    const KEY_B: u8 = 0x2B;
    const KEY_E: u8 = 0x19;
    const KEY_AT: u8 = 0x25;
    const KEY_UNDERSCORE: u8 = 0x27;
    const KEY_SPACE: u8 = 0x2F;
    const KEY_Y: u8 = 0x31;
    const KEY_N: u8 = 0x33;
    const KEY_MINUS: u8 = 0x34;
    const KEY_CARET: u8 = 0x35;
    /// Keys A to I in alphabetical order.
    const KEYS_A_TO_I: [u8; 9] = [KEY_A, KEY_B, 0x1B, 0x1A, KEY_E, 0x22, 0x2A, 0x32, 0x0D];

    /// A modifier key, a key and the expected code with its vector.
    type TypedKey = (Option<u8>, u8, Option<(u8, u8)>);

    fn press(sub: &mut SubHle, key: u8) {
        sub.push_scancode(key, true);
    }

    fn release(sub: &mut SubHle, key: u8) {
        sub.push_scancode(key | RELEASE_FLAG, true);
    }

    fn type_key_without_scan(sub: &mut SubHle, key: u8) {
        press(sub, key);
        release(sub, key);
    }

    /// Runs one key scan and reads the latch after an interrupt.
    fn scan_code(sub: &mut SubHle) -> Option<(u8, u8)> {
        let vector = sub.scan()?;
        Some((sub.read_latch(), vector))
    }

    /// Presses and releases `key` while `modifier` is held.
    fn type_key(sub: &mut SubHle, modifier: Option<u8>, key: u8) -> Option<(u8, u8)> {
        if let Some(modifier) = modifier {
            press(sub, modifier);
        }
        press(sub, key);
        let code = scan_code(sub);
        release(sub, key);
        if let Some(modifier) = modifier {
            release(sub, modifier);
        }
        code
    }

    fn assert_codes(sub: &mut SubHle, expected: &[TypedKey]) {
        for &(modifier, key, code) in expected {
            assert_eq!(
                type_key(sub, modifier, key),
                code,
                "modifier {modifier:02X?} key {key:02X}"
            );
        }
    }

    #[test]
    fn modifiers_select_the_character_code() {
        assert_codes(
            &mut SubHle::new(false),
            &[
                (None, KEY_A, Some((b'a', NORMAL_KEY_VECTOR))),
                (Some(KEY_SHIFT), KEY_A, Some((b'A', NORMAL_KEY_VECTOR))),
                (Some(KEY_CONTROL), KEY_A, Some((0x01, NORMAL_KEY_VECTOR))),
                (
                    Some(KEY_CONTROL),
                    KEY_CARET,
                    Some((0x1E, NORMAL_KEY_VECTOR)),
                ),
                (Some(KEY_CONTROL), KEY_1, None),
                (Some(KEY_CONTROL), KEY_AT, None),
                (Some(KEY_SHIFT), KEY_1, Some((b'!', NORMAL_KEY_VECTOR))),
                (Some(KEY_SHIFT), KEY_MINUS, Some((b'=', NORMAL_KEY_VECTOR))),
                (None, KEY_UNDERSCORE, None),
                (
                    Some(KEY_SHIFT),
                    KEY_UNDERSCORE,
                    Some((b'_', NORMAL_KEY_VECTOR)),
                ),
                (Some(KEY_GRAPH), KEY_Y, Some((0x08, SPECIAL_KEY_VECTOR))),
                (None, KEY_DELETE, Some((0x7F, NORMAL_KEY_VECTOR))),
                (Some(KEY_SHIFT), KEY_HOME, Some((0x0B, NORMAL_KEY_VECTOR))),
                (None, KEY_STOP, Some((0xFA, SPECIAL_KEY_VECTOR))),
            ],
        );
    }

    #[test]
    fn letters_and_function_keys_have_distinct_codes() {
        let mut sub = SubHle::new(false);
        for (key, letter) in KEYS_A_TO_I.into_iter().zip(b'a'..) {
            assert_codes(
                &mut sub,
                &[
                    (None, key, Some((letter, NORMAL_KEY_VECTOR))),
                    (
                        Some(KEY_SHIFT),
                        key,
                        Some((letter.to_ascii_uppercase(), NORMAL_KEY_VECTOR)),
                    ),
                ],
            );
        }
        for (key, code) in [KEY_F1, KEY_F2, KEY_F3, KEY_F4, KEY_F5]
            .into_iter()
            .zip(0xF0..)
        {
            assert_codes(
                &mut sub,
                &[
                    (None, key, Some((code, SPECIAL_KEY_VECTOR))),
                    (Some(KEY_SHIFT), key, Some((code + 5, SPECIAL_KEY_VECTOR))),
                ],
            );
        }
    }

    #[test]
    fn kana_key_selects_kana_with_the_normal_vector() {
        let mut sub = SubHle::new(false);
        assert_codes(
            &mut sub,
            &[
                (None, KEY_KANA, None),
                (None, KEY_A, Some((0xE1, NORMAL_KEY_VECTOR))),
                (None, KEY_N, Some((0xF0, NORMAL_KEY_VECTOR))),
                (None, KEY_Y, Some((0xFD, NORMAL_KEY_VECTOR))),
                (Some(KEY_SHIFT), KEY_E, Some((0x88, NORMAL_KEY_VECTOR))),
                (Some(KEY_GRAPH), KEY_A, None),
                (Some(KEY_SHIFT), KEY_PAGE, None),
                (None, KEY_A, Some((0xC1, NORMAL_KEY_VECTOR))),
                (None, KEY_Y, Some((0xDD, NORMAL_KEY_VECTOR))),
                (Some(KEY_SHIFT), KEY_E, Some((0xA8, NORMAL_KEY_VECTOR))),
                (None, KEY_AT, Some((0xDE, NORMAL_KEY_VECTOR))),
                (None, KEY_F1, Some((0xF0, SPECIAL_KEY_VECTOR))),
                (None, KEY_KANA, None),
                (None, KEY_A, Some((b'a', NORMAL_KEY_VECTOR))),
            ],
        );
    }

    #[test]
    fn extended_keyboard_reports_the_state_keys() {
        let expected = [
            (None, KEY_KANA, 0xFE),
            (Some(KEY_SHIFT), KEY_PAGE, 0xFC),
            (None, KEY_MODE, 0xFD),
            (None, KEY_CAPS, 0xFB),
        ];
        for (modifier, key, code) in expected {
            assert_codes(
                &mut SubHle::new(true),
                &[(modifier, key, Some((code, SPECIAL_KEY_VECTOR)))],
            );
            assert_codes(&mut SubHle::new(false), &[(modifier, key, None)]);
        }
    }

    #[test]
    fn a_released_key_stays_silent_after_a_modifier_change() {
        let mut sub = SubHle::new(false);
        press(&mut sub, KEY_SHIFT);
        press(&mut sub, KEY_A);
        release(&mut sub, KEY_SHIFT);
        release(&mut sub, KEY_A);
        assert_eq!(scan_code(&mut sub), Some((b'A', NORMAL_KEY_VECTOR)));
        for _ in 0..2 * FIRST_REPEAT_SCANS {
            assert_eq!(scan_code(&mut sub), None);
        }
        assert_eq!(sub.held, [0; ROW_COUNT]);
    }

    #[test]
    fn a_key_pressed_again_between_two_scans_reports_twice() {
        let mut sub = SubHle::new(false);
        for _ in 0..2 {
            press(&mut sub, KEY_A);
            assert_eq!(scan_code(&mut sub), Some((b'a', NORMAL_KEY_VECTOR)));
            release(&mut sub, KEY_A);
        }
    }

    #[test]
    fn keys_pressed_between_two_scans_arrive_in_order() {
        let mut sub = SubHle::new(false);
        type_key_without_scan(&mut sub, KEY_A);
        type_key_without_scan(&mut sub, KEY_B);
        assert_eq!(scan_code(&mut sub), Some((b'a', NORMAL_KEY_VECTOR)));
        assert_eq!(scan_code(&mut sub), Some((b'b', NORMAL_KEY_VECTOR)));
        assert_eq!(scan_code(&mut sub), None);
    }

    #[test]
    fn a_full_queue_drops_the_new_code() {
        let mut sub = SubHle::new(false);
        for _ in 0..KEY_QUEUE_SIZE {
            type_key_without_scan(&mut sub, KEY_A);
        }
        type_key_without_scan(&mut sub, KEY_B);
        for _ in 0..KEY_QUEUE_SIZE {
            assert_eq!(scan_code(&mut sub), Some((b'a', NORMAL_KEY_VECTOR)));
        }
        assert_eq!(scan_code(&mut sub), None);
    }

    #[test]
    fn the_last_pressed_key_repeats_while_held() {
        let mut sub = SubHle::new(false);
        press(&mut sub, KEY_1);
        assert_eq!(scan_code(&mut sub), Some((b'1', NORMAL_KEY_VECTOR)));
        press(&mut sub, KEY_A);
        let reported: Vec<u8> = (0..=FIRST_REPEAT_SCANS + REPEAT_SCANS)
            .filter(|_| scan_code(&mut sub) == Some((b'a', NORMAL_KEY_VECTOR)))
            .collect();
        assert_eq!(
            reported,
            [
                0,
                FIRST_REPEAT_SCANS - 1,
                FIRST_REPEAT_SCANS + REPEAT_SCANS - 1
            ]
        );
        release(&mut sub, KEY_A);
        for _ in 0..2 * FIRST_REPEAT_SCANS {
            assert_eq!(scan_code(&mut sub), None);
        }
    }

    #[test]
    fn keys_that_change_a_state_do_not_repeat() {
        for key in [KEY_KANA, KEY_PAGE, KEY_MODE, KEY_CAPS, KEY_STOP] {
            let mut sub = SubHle::new(true);
            press(&mut sub, key);
            assert!(scan_code(&mut sub).is_some());
            press(&mut sub, KEY_SHIFT);
            for _ in 0..2 * FIRST_REPEAT_SCANS {
                assert_eq!(scan_code(&mut sub), None, "key {key:02X}");
            }
        }
    }

    #[test]
    fn game_keys_report_every_held_key() {
        let mut sub = SubHle::new(false);
        let mut game_keys = |pressed: &[u8]| {
            pressed.iter().for_each(|&key| press(&mut sub, key));
            assert!(sub.latch_game_keys());
            pressed.iter().for_each(|&key| release(&mut sub, key));
            sub.read_latch()
        };
        assert_eq!(game_keys(&[]), 0x00);
        assert_eq!(game_keys(&[KEY_SHIFT]), 0x01);
        assert_eq!(game_keys(&[KEY_STOP]), 0x02);
        assert_eq!(game_keys(&[KEY_UP]), 0x04);
        assert_eq!(game_keys(&[KEY_DOWN]), 0x08);
        assert_eq!(game_keys(&[KEY_RIGHT]), 0x10);
        assert_eq!(game_keys(&[KEY_LEFT]), 0x20);
        assert_eq!(game_keys(&[KEY_SPACE]), 0x80);
        assert_eq!(game_keys(&[KEY_UP, KEY_RIGHT, KEY_SPACE]), 0x94);
        assert_eq!(game_keys(&[KEY_A, KEY_RETURN]), 0x00);
    }

    #[test]
    fn a_byte_waits_until_the_latch_is_read() {
        let mut sub = SubHle::new(false);
        press(&mut sub, KEY_A);
        assert_eq!(sub.scan(), Some(NORMAL_KEY_VECTOR));
        press(&mut sub, KEY_RETURN);
        assert_eq!(sub.scan(), None);
        assert!(!sub.latch_game_keys());
        assert_eq!(sub.read_latch(), b'a');
        assert_eq!(scan_code(&mut sub), Some((0x0D, NORMAL_KEY_VECTOR)));
    }

    #[test]
    fn positions_outside_the_matrix_are_ignored() {
        let mut sub = SubHle::new(true);
        for key in [0x00, 0x3C, 0x3F, 0x4F, 0x50, 0x7F] {
            press(&mut sub, key);
            assert_eq!(scan_code(&mut sub), None, "key {key:02X}");
        }
    }
}
