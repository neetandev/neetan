//! Keyboard sub-controller tests: normal and function key vectors, key release,
//! the game key query and the kana commands.

use machine_60::{Pc6000Bus, Pc6000Model};

mod harness;
use harness::{build_machine, fire_next_event};

const NORMAL_KEY_VECTOR: u8 = 0x02;
const FUNCTION_KEY_VECTOR: u8 = 0x14;
const GAME_KEY_VECTOR: u8 = 0x16;
/// Scancode bit 7 marks a key release.
const RELEASE_FLAG: u8 = 0x80;

const KEY_SHIFT: u8 = 0x02;
const KEY_A: u8 = 0x0A;
const KEY_F1: u8 = 0x1E;
const KEY_SPACE: u8 = 0x2F;
const KEY_UP: u8 = 0x42;
const KEY_RIGHT: u8 = 0x44;

/// Port A of the sub-controller interface.
const SUB_PORT: u16 = 0x90;
/// Control port of the sub-controller interface.
const SUB_CONTROL_PORT: u16 = 0x93;
/// Control word that sets port A to the handshake mode.
const CONTROL_MODE_SET: u8 = 0xC1;
/// Control word that clears a port C bit.
const CONTROL_BIT_RESET: u8 = 0x08;
const COMMAND_TOGGLE_KANA: u8 = 0x04;
const COMMAND_TOGGLE_KATAKANA: u8 = 0x05;
const COMMAND_GAME_KEYS: u8 = 0x06;

fn next_irq_vector(bus: &mut Pc6000Bus) -> u8 {
    for _ in 0..100_000 {
        if let Some(vector) = fire_next_event(bus) {
            return vector;
        }
    }
    panic!("no interrupt was delivered");
}

/// Waits for the next interrupt and reads the byte that comes with it.
fn next_irq(bus: &mut Pc6000Bus) -> (u8, u8) {
    let vector = next_irq_vector(bus);
    (vector, bus.io_read(SUB_PORT).0)
}

fn tap(bus: &mut Pc6000Bus, key: u8) -> (u8, u8) {
    bus.push_keyboard_scancode(key);
    let irq = next_irq(bus);
    bus.push_keyboard_scancode(key | RELEASE_FLAG);
    irq
}

/// Runs all events up to `milliseconds` from now and returns the number of
/// interrupts.
fn irqs_within(bus: &mut Pc6000Bus, milliseconds: u64) -> usize {
    let end = bus.current_cycle() + u64::from(bus.cpu_clock_hz()) * milliseconds / 1000;
    let mut count = 0;
    while bus.current_cycle() < end {
        count += usize::from(fire_next_event(bus).is_some());
    }
    count
}

#[test]
fn keys_raise_their_vector_with_the_key_code() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;
    assert_eq!(tap(bus, KEY_A), (NORMAL_KEY_VECTOR, b'a'));
    assert_eq!(tap(bus, KEY_F1), (FUNCTION_KEY_VECTOR, 0xF0));
}

#[test]
fn a_key_release_raises_no_interrupt() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;
    tap(bus, KEY_A);
    assert_eq!(irqs_within(bus, 1000), 0);
}

#[test]
fn a_game_key_query_answers_after_three_milliseconds() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;

    bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
    assert_eq!(irqs_within(bus, 2), 0);
    bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
    assert_eq!(next_irq(bus), (GAME_KEY_VECTOR, 0x00));
    let elapsed = bus.current_cycle() * 10_000 / u64::from(bus.cpu_clock_hz());
    assert!(
        (29..=31).contains(&elapsed),
        "answer after {elapsed} * 0.1 ms"
    );
    assert_eq!(irqs_within(bus, 20), 0);

    for key in [KEY_UP, KEY_RIGHT, KEY_SHIFT, KEY_SPACE] {
        bus.push_keyboard_scancode(key);
    }
    for code in [0x1E, 0x1C, b' '] {
        assert_eq!(next_irq(bus), (NORMAL_KEY_VECTOR, code));
    }
    bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
    assert_eq!(next_irq(bus), (GAME_KEY_VECTOR, 0x95));
}

#[test]
fn a_game_key_answer_waits_for_the_read_of_the_key_code() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;

    bus.push_keyboard_scancode(KEY_SPACE);
    assert_eq!(next_irq_vector(bus), NORMAL_KEY_VECTOR);
    bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
    assert_eq!(irqs_within(bus, 10), 0);
    assert_eq!(bus.io_read(SUB_PORT).0, b' ');
    assert_eq!(next_irq(bus), (GAME_KEY_VECTOR, 0x80));
}

#[test]
fn a_mode_set_frees_the_latch() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;

    bus.push_keyboard_scancode(KEY_SPACE);
    assert_eq!(next_irq_vector(bus), NORMAL_KEY_VECTOR);
    bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
    bus.io_write(SUB_CONTROL_PORT, CONTROL_BIT_RESET);
    assert_eq!(irqs_within(bus, 10), 0);
    bus.io_write(SUB_CONTROL_PORT, CONTROL_MODE_SET);
    assert_eq!(next_irq(bus), (GAME_KEY_VECTOR, 0x80));

    bus.push_keyboard_scancode(KEY_A);
    assert_eq!(next_irq_vector(bus), NORMAL_KEY_VECTOR);
    bus.io_write(SUB_CONTROL_PORT, CONTROL_MODE_SET);
    assert_eq!(tap(bus, KEY_F1), (FUNCTION_KEY_VECTOR, 0xF0));
}

#[test]
fn key_repeat_and_game_key_answers_keep_their_own_bytes() {
    let mut machine = build_machine(Pc6000Model::Pc6001);
    let bus = &mut machine.bus;

    bus.push_keyboard_scancode(KEY_SPACE);
    let mut key_codes = 0;
    while bus.current_cycle() < u64::from(bus.cpu_clock_hz()) {
        bus.io_write(SUB_PORT, COMMAND_GAME_KEYS);
        match next_irq(bus) {
            (NORMAL_KEY_VECTOR, code) => {
                assert_eq!(code, b' ');
                key_codes += 1;
            }
            irq => assert_eq!(irq, (GAME_KEY_VECTOR, 0x80)),
        }
    }
    assert!((14..=16).contains(&key_codes), "{key_codes} key codes");
}

#[test]
fn kana_commands_switch_the_key_codes_of_the_later_models() {
    for (model, hiragana, katakana) in [
        (Pc6000Model::Pc6001, b'a', b'a'),
        (Pc6000Model::Pc6001Mk2, 0xE1, 0xC1),
        (Pc6000Model::Pc6601Sr, 0xE1, 0xC1),
    ] {
        let mut machine = build_machine(model);
        let bus = &mut machine.bus;
        bus.io_write(SUB_PORT, COMMAND_TOGGLE_KANA);
        assert_eq!(tap(bus, KEY_A).1, hiragana, "{model}");
        bus.io_write(SUB_PORT, COMMAND_TOGGLE_KATAKANA);
        assert_eq!(tap(bus, KEY_A).1, katakana, "{model}");
        bus.io_write(SUB_PORT, COMMAND_TOGGLE_KANA);
        assert_eq!(tap(bus, KEY_A).1, b'a', "{model}");
    }
}
