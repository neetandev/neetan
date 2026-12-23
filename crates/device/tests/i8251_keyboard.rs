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
    let mut kb = I8251Keyboard::new();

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
    let mut kb = I8251Keyboard::new();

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
    let mut kb = I8251Keyboard::new();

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
    let mut kb = I8251Keyboard::new();

    kb.push_scancode(0x34);
    kb.push_scancode(0xB4);

    assert!(reset_keyboard(&mut kb));
    assert!(drain(&mut kb).is_empty());
}
