use device::i8251_keyboard::I8251Keyboard;

/// Receives and reads every queued scan code.
fn drain(kb: &mut I8251Keyboard) -> Vec<u8> {
    let mut drained = Vec::new();
    while kb.receive_scancode() {
        drained.push(kb.read_data());
    }
    drained
}

#[test]
fn keyboard_receives_queued_codes_in_order_one_at_a_time() {
    let mut kb = I8251Keyboard::new(false);

    kb.push_scancode(0x1C);
    kb.push_scancode(0x9C);
    assert!(kb.can_send_scancode());
    assert_eq!(kb.read_status() & 0x02, 0x00);

    assert!(kb.receive_scancode());
    assert_eq!(kb.read_status() & 0x02, 0x02);
    assert!(
        !kb.can_send_scancode(),
        "an unread scan code should hold back the next one"
    );

    assert_eq!(kb.read_data(), 0x1C);
    assert_eq!(kb.read_status() & 0x02, 0x00);
    assert!(kb.can_send_scancode());

    assert!(kb.receive_scancode());
    assert_eq!(kb.read_data(), 0x9C);
    assert!(!kb.can_send_scancode());
    assert!(!kb.receive_scancode());
    assert_eq!(kb.read_status() & 0x02, 0x00);
}

#[test]
fn scancode_transmission_takes_one_serial_frame() {
    assert_eq!(
        I8251Keyboard::scancode_transmission_cycles(19_200_000),
        11_000
    );
    assert_eq!(
        I8251Keyboard::scancode_transmission_cycles(8_000_000),
        4_584
    );
}

#[test]
fn keyboard_send_queue_drops_new_data_when_full() {
    let mut kb = I8251Keyboard::new(false);

    for code in 0u8..20 {
        kb.push_scancode(code);
    }

    let drained = drain(&mut kb);
    assert_eq!(drained.len(), 16);
    assert_eq!(drained[0], 0x00);
    assert_eq!(drained[15], 0x0F);
}

/// Writes the mode word and pulses RST# the way the BIOS keyboard reset does.
fn reset_keyboard(kb: &mut I8251Keyboard) -> bool {
    kb.write_command(0x5E);
    assert!(!kb.write_command(0x3A));
    kb.write_command(0x32)
}

#[test]
fn keyboard_reset_sends_make_codes_of_held_keys() {
    let mut kb = I8251Keyboard::new(false);

    kb.push_scancode(0x34);
    kb.push_scancode(0x48);
    kb.push_scancode(0x1C);
    kb.push_scancode(0x9C);
    assert_eq!(drain(&mut kb), [0x34, 0x48, 0x1C, 0x9C]);

    assert!(reset_keyboard(&mut kb));
    assert_eq!(drain(&mut kb), [0x34, 0x48]);
}

#[test]
fn keyboard_reset_without_held_keys_sends_nothing() {
    let mut kb = I8251Keyboard::new(false);

    kb.push_scancode(0x34);
    kb.push_scancode(0xB4);

    assert!(reset_keyboard(&mut kb));
    assert!(drain(&mut kb).is_empty());
}

/// Creates a keyboard that answers commands, with the transmitter enabled.
fn command_keyboard() -> I8251Keyboard {
    let mut keyboard = I8251Keyboard::new(true);
    keyboard.write_command(0x5E);
    keyboard.write_command(0x17);
    keyboard
}

#[test]
fn identify_command_returns_the_keyboard_type() {
    let mut keyboard = command_keyboard();
    keyboard.write_data(0x9F);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xA0, 0x80]);
}

#[test]
fn lock_led_command_sets_and_reads_the_locks() {
    let mut keyboard = command_keyboard();
    keyboard.push_scancode(0x71);
    assert_eq!(drain(&mut keyboard), [0x71]);

    keyboard.write_data(0x9D);
    keyboard.write_data(0x60);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA, 0x04]);

    keyboard.write_data(0x9D);
    keyboard.write_data(0x78);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA]);

    keyboard.write_data(0x9D);
    keyboard.write_data(0x60);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA, 0x08]);
}

#[test]
fn repeat_rate_command_takes_one_parameter() {
    let mut keyboard = command_keyboard();
    keyboard.write_data(0x9C);
    keyboard.write_data(0x9F);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA]);
}

#[test]
fn keyboard_reset_drops_the_pending_command() {
    let mut keyboard = command_keyboard();
    keyboard.write_data(0x9D);
    keyboard.write_command(0x3A);
    assert!(keyboard.write_command(0x33));
    keyboard.write_data(0x9F);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xA0, 0x80]);
}

#[test]
fn unknown_command_is_rejected() {
    let mut keyboard = command_keyboard();
    keyboard.write_data(0x42);
    assert_eq!(drain(&mut keyboard), [0xFC]);
}

#[test]
fn keyboard_without_commands_stays_silent() {
    let mut keyboard = I8251Keyboard::new(false);
    keyboard.write_command(0x5E);
    keyboard.write_command(0x17);
    keyboard.write_data(0x9F);
    assert!(drain(&mut keyboard).is_empty());
}

#[test]
fn answers_precede_the_scan_codes_of_a_full_queue() {
    let mut keyboard = command_keyboard();
    for code in 0u8..16 {
        keyboard.push_scancode(code);
    }
    keyboard.write_data(0x9F);

    let drained = drain(&mut keyboard);
    assert_eq!(drained[..3], [0xFA, 0xA0, 0x80]);
    assert_eq!(drained[3..], (0u8..16).collect::<Vec<u8>>());
}

#[test]
fn lock_led_command_acknowledges_a_parameter_without_led_bits() {
    let mut keyboard = command_keyboard();
    keyboard.push_scancode(0x71);
    keyboard.write_data(0x9D);
    keyboard.write_data(0x00);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA, 0x71]);

    keyboard.write_data(0x9D);
    keyboard.write_data(0x60);
    assert_eq!(drain(&mut keyboard), [0xFA, 0xFA, 0x04]);
}
