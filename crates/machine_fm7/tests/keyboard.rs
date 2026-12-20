//! FM-7 keyboard tests.

mod harness;

use common::Bus;
use harness::{build_av_bus_with_synthetic_roms, build_bus_with_synthetic_roms, run_bus_cycles};
use machine_fm7::{BootMode, Fm7Bus, SubBusView};

/// Physical scancode of the `Q` key.
const SCANCODE_Q: u8 = 0x11;
/// Physical scancode of the `A` key.
const SCANCODE_A: u8 = 0x1E;
/// Physical scancode of the `1` key.
const SCANCODE_ONE: u8 = 0x02;
/// Physical scancode of the `0` key.
const SCANCODE_ZERO: u8 = 0x0B;
/// Physical scancode of the CTRL key.
const SCANCODE_CTRL: u8 = 0x52;
/// Physical scancode of the GRAPH key.
const SCANCODE_GRAPH: u8 = 0x56;
/// Physical scancode of the left SHIFT key.
const SCANCODE_SHIFT: u8 = 0x53;
/// Physical scancode of the CAPS key.
const SCANCODE_CAPS: u8 = 0x55;
/// Physical scancode of the KANA key.
const SCANCODE_KANA: u8 = 0x5A;
/// Physical scancode of the F1 key.
const SCANCODE_F1: u8 = 0x5D;
/// Physical scancodes of the left, centre and right space bars.
const SPACE_BAR_SCANCODES: [u8; 3] = [0x57, 0x58, 0x35];
/// Physical scancode of the BREAK key.
const SCANCODE_BREAK: u8 = 0x5C;
/// Release flag OR-ed into a scancode.
const RELEASE: u8 = 0x80;

/// Main-clock cycles that comfortably exceed one 20 ms keyboard latch period.
const ONE_LATCH_PERIOD: u64 = 40_000;

/// Poll step for collecting latched keycodes. It is shorter than a latch period.
const POLL_STEP_CYCLES: u64 = 8_000;
/// A hold time below the 700 ms first repeat delay, in milliseconds.
const BEFORE_FIRST_REPEAT_MS: u64 = 690;
/// A further hold time that spans four repeats, in milliseconds.
const FOUR_REPEATS_MS: u64 = 280;

/// `0xFD02` mask bit enabling the keyboard interrupt.
const KEYBOARD_IRQ_ENABLE: u8 = 0x01;

/// Pushes a key press and advances the bus far enough for the latch tick to move
/// the queued keycode into the read latch.
fn press_and_latch(bus: &mut Fm7Bus, scancode: u8) {
    bus.push_keyboard_scancode(scancode);
    run_bus_cycles(bus, ONE_LATCH_PERIOD);
}

/// Reads a sub CPU MMIO byte through a `SubBusView`, honoring read side effects.
fn sub_read(bus: &mut Fm7Bus, address: u16) -> u8 {
    let mut view = SubBusView { bus };
    view.read_byte(u32::from(address))
}

#[test]
fn latches_unmodified_ascii_keycode() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    press_and_latch(&mut bus, SCANCODE_Q);

    assert_eq!(
        bus.read_byte(0xFD00).0 & 0x80,
        0x00,
        "keycode high bit clear"
    );
    assert_eq!(bus.read_byte(0xFD01).0, 0x71, "unmodified Q latches 'q'");
}

#[test]
fn every_space_bar_latches_a_space() {
    for scancode in SPACE_BAR_SCANCODES {
        let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
        press_and_latch(&mut bus, scancode);

        assert_eq!(bus.read_byte(0xFD01).0, 0x20, "scancode {scancode:#04X}");
    }
}

#[test]
fn shift_selects_the_shifted_table() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    bus.push_keyboard_scancode(SCANCODE_SHIFT);
    press_and_latch(&mut bus, SCANCODE_Q);

    assert_eq!(bus.read_byte(0xFD01).0, 0x51, "Shift+Q latches 'Q'");
}

#[test]
fn caps_folds_letter_case() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    bus.push_keyboard_scancode(SCANCODE_CAPS);
    press_and_latch(&mut bus, SCANCODE_A);

    assert_eq!(bus.read_byte(0xFD01).0, 0x41, "caps folds 'a' to 'A'");
}

#[test]
fn kana_selects_the_kana_table() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    bus.push_keyboard_scancode(SCANCODE_KANA);
    press_and_latch(&mut bus, SCANCODE_Q);

    assert_eq!(
        bus.read_byte(0xFD01).0,
        0xC0,
        "kana Q latches its katakana code"
    );
}

#[test]
fn function_key_sets_the_ninth_bit() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    press_and_latch(&mut bus, SCANCODE_F1);

    assert_eq!(
        bus.read_byte(0xFD00).0 & 0x80,
        0x80,
        "F1 sets the keycode high bit"
    );
    assert_eq!(
        bus.read_byte(0xFD01).0,
        0x01,
        "F1 low byte is 0x01 (keycode 0x101)"
    );
}

#[test]
fn keycode_reads_the_same_over_main_and_sub_ports() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    press_and_latch(&mut bus, SCANCODE_F1);

    assert_eq!(sub_read(&mut bus, 0xD400), 0xFF, "sub high port bit 7 set");
    assert_eq!(
        sub_read(&mut bus, 0xD401),
        0x01,
        "sub low port matches main"
    );
}

#[test]
fn reading_main_low_port_clears_the_interrupt() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    bus.write_byte(0xFD02, KEYBOARD_IRQ_ENABLE);
    press_and_latch(&mut bus, SCANCODE_Q);

    assert!(
        bus.has_irq(),
        "latched keycode raises the main IRQ when enabled"
    );
    let _ = bus.read_byte(0xFD01).0;
    assert!(!bus.has_irq(), "reading 0xFD01 clears the keyboard IRQ");
}

#[test]
fn reading_sub_low_port_clears_the_interrupt() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    press_and_latch(&mut bus, SCANCODE_Q);

    assert!(
        bus.sub_has_firq(),
        "the sub CPU owns the keyboard FIRQ by default"
    );
    let _ = sub_read(&mut bus, 0xD401);
    assert!(!bus.sub_has_firq(), "reading 0xD401 clears the sub FIRQ");
}

#[test]
fn main_irq_enable_hands_the_keyboard_from_sub_to_main() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    press_and_latch(&mut bus, SCANCODE_ONE);

    // At reset the main keyboard IRQ is masked, so the sub CPU services the key.
    assert!(!bus.has_irq(), "masked main keyboard IRQ stays low");
    assert!(bus.sub_has_firq(), "the sub FIRQ is enabled by default");

    // Claiming the keyboard IRQ on the main side suppresses the sub FIRQ.
    bus.write_byte(0xFD02, KEYBOARD_IRQ_ENABLE);
    assert!(bus.has_irq(), "enabling 0xFD02 bit 0 exposes the main IRQ");
    assert!(
        !bus.sub_has_firq(),
        "the sub FIRQ is suppressed once main claims it"
    );
}

#[test]
fn break_key_drives_the_main_firq() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    assert!(!bus.firq_active(), "FIRQ idle before BREAK");

    bus.push_keyboard_scancode(SCANCODE_BREAK);
    assert!(bus.firq_active(), "BREAK press raises the main FIRQ");
    assert_eq!(
        bus.read_byte(0xFD04).0 & 0x02,
        0x00,
        "0xFD04 bit 1 active-low while held"
    );

    bus.push_keyboard_scancode(SCANCODE_BREAK | RELEASE);
    assert!(!bus.firq_active(), "BREAK release clears the main FIRQ");
    assert_eq!(
        bus.read_byte(0xFD04).0 & 0x02,
        0x02,
        "0xFD04 bit 1 high once released"
    );
}

/// Builds an FM-7 bus and an FM-77AV bus with synthetic ROMs.
fn build_both_buses() -> [Fm7Bus; 2] {
    [
        build_bus_with_synthetic_roms(BootMode::Basic, |_| {}),
        build_av_bus_with_synthetic_roms(BootMode::Basic, |_| {}),
    ]
}

/// Collects the key bytes latched over `milliseconds`, draining each as it
/// appears on the sub FIRQ line.
fn collect_keycodes(bus: &mut Fm7Bus, milliseconds: u64) -> Vec<u8> {
    let end = bus.current_cycle() + u64::from(bus.cpu_clock_hz()) * milliseconds / 1_000;
    let mut codes = Vec::new();
    while bus.current_cycle() < end {
        run_bus_cycles(bus, POLL_STEP_CYCLES);
        if bus.sub_has_firq() {
            codes.push(sub_read(bus, 0xD401));
        }
    }
    codes
}

/// Presses `scancode` together with CTRL and SHIFT and releases all three.
fn tap_with_ctrl_shift(bus: &mut Fm7Bus, scancode: u8) {
    for code in [SCANCODE_CTRL, SCANCODE_SHIFT, scancode] {
        bus.push_keyboard_scancode(code);
    }
    for code in [scancode, SCANCODE_SHIFT, SCANCODE_CTRL] {
        bus.push_keyboard_scancode(code | RELEASE);
    }
}

#[test]
fn held_key_repeats_after_power_on() {
    for mut bus in build_both_buses() {
        bus.push_keyboard_scancode(SCANCODE_Q);
        assert_eq!(collect_keycodes(&mut bus, BEFORE_FIRST_REPEAT_MS), [0x71]);
        assert_eq!(collect_keycodes(&mut bus, FOUR_REPEATS_MS), [0x71; 4]);

        bus.push_keyboard_scancode(SCANCODE_Q | RELEASE);
        assert!(collect_keycodes(&mut bus, 1_000).is_empty());
    }
}

#[test]
fn function_key_does_not_repeat() {
    for mut bus in build_both_buses() {
        bus.push_keyboard_scancode(SCANCODE_F1);
        assert_eq!(collect_keycodes(&mut bus, 1_000), [0x01]);
    }
}

#[test]
fn ctrl_shift_digit_switches_the_repeat() {
    for mut bus in build_both_buses() {
        tap_with_ctrl_shift(&mut bus, SCANCODE_ZERO);
        assert!(collect_keycodes(&mut bus, 100).is_empty(), "no keycode");
        bus.push_keyboard_scancode(SCANCODE_Q);
        assert_eq!(collect_keycodes(&mut bus, 1_000), [0x71], "repeat off");
        bus.push_keyboard_scancode(SCANCODE_Q | RELEASE);

        tap_with_ctrl_shift(&mut bus, SCANCODE_ONE);
        assert!(collect_keycodes(&mut bus, 100).is_empty(), "no keycode");
        bus.push_keyboard_scancode(SCANCODE_Q);
        assert!(collect_keycodes(&mut bus, 1_000).len() > 1, "repeat on");
    }
}

#[test]
fn mode_key_ends_the_repeat() {
    for mode_key in [
        SCANCODE_SHIFT,
        SCANCODE_CTRL,
        SCANCODE_GRAPH,
        SCANCODE_CAPS,
        SCANCODE_KANA,
    ] {
        for event in [mode_key, mode_key | RELEASE] {
            let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
            bus.push_keyboard_scancode(SCANCODE_Q);
            assert!(collect_keycodes(&mut bus, 1_000).len() > 1);

            bus.push_keyboard_scancode(event);
            collect_keycodes(&mut bus, 40);
            assert!(
                collect_keycodes(&mut bus, 1_000).is_empty(),
                "event {event:#04X}"
            );
        }
    }
}

#[test]
fn another_key_takes_over_the_repeat() {
    for mut bus in build_both_buses() {
        bus.push_keyboard_scancode(SCANCODE_Q);
        collect_keycodes(&mut bus, 1_000);

        // The new key waits for its own first delay.
        bus.push_keyboard_scancode(SCANCODE_A);
        let codes = collect_keycodes(&mut bus, BEFORE_FIRST_REPEAT_MS);
        assert_eq!(codes.last(), Some(&0x61));
        assert_eq!(codes.iter().filter(|&&code| code == 0x61).count(), 1);
        assert_eq!(collect_keycodes(&mut bus, FOUR_REPEATS_MS), [0x61; 4]);

        // The first key stays silent after the release of the second key.
        bus.push_keyboard_scancode(SCANCODE_A | RELEASE);
        collect_keycodes(&mut bus, 40);
        assert!(collect_keycodes(&mut bus, 1_000).is_empty());
    }
}

#[test]
fn function_key_ends_the_repeat_of_another_key() {
    let mut bus = build_bus_with_synthetic_roms(BootMode::Basic, |_| {});
    bus.push_keyboard_scancode(SCANCODE_Q);
    collect_keycodes(&mut bus, 1_000);

    bus.push_keyboard_scancode(SCANCODE_F1);
    assert_eq!(collect_keycodes(&mut bus, 1_000).last(), Some(&0x01));
    assert!(collect_keycodes(&mut bus, 1_000).is_empty());
}
