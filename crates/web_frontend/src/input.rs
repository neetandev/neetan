//! The keys and the gamepad buttons of the browser.

use common::{HostKey, JoystickState};

/// The stick position that counts as a pressed direction.
const AXIS_DEADZONE: i16 = 16384;

/// The state of a connected gamepad.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct GamepadState {
    /// The buttons and the directions of the left stick.
    pub(crate) joystick: JoystickState,
    /// The position of the left stick.
    pub(crate) axes: (i16, i16),
}

impl GamepadState {
    /// The state of a gamepad with the standard layout of the browsers. Bit N
    /// of `buttons` is its button N.
    pub(crate) fn new(buttons: u32, axis_x: i16, axis_y: i16) -> Self {
        let pressed = |button: u32| buttons & (1 << button) != 0;
        Self {
            joystick: JoystickState {
                up: pressed(12) || axis_y <= -AXIS_DEADZONE,
                down: pressed(13) || axis_y >= AXIS_DEADZONE,
                left: pressed(14) || axis_x <= -AXIS_DEADZONE,
                right: pressed(15) || axis_x >= AXIS_DEADZONE,
                trigger1: pressed(0),
                trigger2: pressed(1),
                button_c: pressed(2),
                button_x: pressed(3),
                button_y: pressed(4),
                button_z: pressed(5),
                run: pressed(9),
                select: pressed(8),
            },
            axes: (axis_x, axis_y),
        }
    }
}

/// Sets or clears the input of `state` that `key` drives.
pub(crate) fn set_joystick_key(state: &mut JoystickState, key: HostKey, pressed: bool) {
    let input = match key {
        HostKey::Up => &mut state.up,
        HostKey::Down => &mut state.down,
        HostKey::Left => &mut state.left,
        HostKey::Right => &mut state.right,
        HostKey::Z => &mut state.trigger1,
        HostKey::X => &mut state.trigger2,
        HostKey::C => &mut state.button_c,
        HostKey::V => &mut state.button_x,
        HostKey::B => &mut state.button_y,
        HostKey::N => &mut state.button_z,
        HostKey::R => &mut state.run,
        HostKey::E => &mut state.select,
        _ => return,
    };
    *input = pressed;
}

/// Maps a `KeyboardEvent.code` value to the key at the same position.
pub(crate) fn host_key_from_code(code: &str) -> Option<HostKey> {
    Some(match code {
        "KeyA" => HostKey::A,
        "KeyB" => HostKey::B,
        "KeyC" => HostKey::C,
        "KeyD" => HostKey::D,
        "KeyE" => HostKey::E,
        "KeyF" => HostKey::F,
        "KeyG" => HostKey::G,
        "KeyH" => HostKey::H,
        "KeyI" => HostKey::I,
        "KeyJ" => HostKey::J,
        "KeyK" => HostKey::K,
        "KeyL" => HostKey::L,
        "KeyM" => HostKey::M,
        "KeyN" => HostKey::N,
        "KeyO" => HostKey::O,
        "KeyP" => HostKey::P,
        "KeyQ" => HostKey::Q,
        "KeyR" => HostKey::R,
        "KeyS" => HostKey::S,
        "KeyT" => HostKey::T,
        "KeyU" => HostKey::U,
        "KeyV" => HostKey::V,
        "KeyW" => HostKey::W,
        "KeyX" => HostKey::X,
        "KeyY" => HostKey::Y,
        "KeyZ" => HostKey::Z,
        "Digit0" => HostKey::Digit0,
        "Digit1" => HostKey::Digit1,
        "Digit2" => HostKey::Digit2,
        "Digit3" => HostKey::Digit3,
        "Digit4" => HostKey::Digit4,
        "Digit5" => HostKey::Digit5,
        "Digit6" => HostKey::Digit6,
        "Digit7" => HostKey::Digit7,
        "Digit8" => HostKey::Digit8,
        "Digit9" => HostKey::Digit9,
        "Space" => HostKey::Space,
        "Minus" => HostKey::Minus,
        "Equal" => HostKey::Equals,
        "BracketLeft" => HostKey::LeftBracket,
        "BracketRight" => HostKey::RightBracket,
        "Semicolon" => HostKey::Semicolon,
        "Quote" => HostKey::Apostrophe,
        "Backquote" => HostKey::Grave,
        "Comma" => HostKey::Comma,
        "Period" => HostKey::Period,
        "Slash" => HostKey::Slash,
        "Backslash" => HostKey::Backslash,
        "IntlBackslash" => HostKey::NonUsBackslash,
        "Escape" => HostKey::Escape,
        "Backspace" => HostKey::Backspace,
        "Tab" => HostKey::Tab,
        "Enter" => HostKey::Return,
        "Insert" => HostKey::Insert,
        "Delete" => HostKey::Delete,
        "Home" => HostKey::Home,
        "End" => HostKey::End,
        "PageUp" => HostKey::PageUp,
        "PageDown" => HostKey::PageDown,
        "ArrowUp" => HostKey::Up,
        "ArrowDown" => HostKey::Down,
        "ArrowLeft" => HostKey::Left,
        "ArrowRight" => HostKey::Right,
        "Pause" => HostKey::Pause,
        "PrintScreen" => HostKey::PrintScreen,
        "ContextMenu" => HostKey::Application,
        "Numpad0" => HostKey::Kp0,
        "Numpad1" => HostKey::Kp1,
        "Numpad2" => HostKey::Kp2,
        "Numpad3" => HostKey::Kp3,
        "Numpad4" => HostKey::Kp4,
        "Numpad5" => HostKey::Kp5,
        "Numpad6" => HostKey::Kp6,
        "Numpad7" => HostKey::Kp7,
        "Numpad8" => HostKey::Kp8,
        "Numpad9" => HostKey::Kp9,
        "NumpadSubtract" => HostKey::KpMinus,
        "NumpadDivide" => HostKey::KpDivide,
        "NumpadMultiply" => HostKey::KpMultiply,
        "NumpadAdd" => HostKey::KpPlus,
        "NumpadComma" => HostKey::KpComma,
        "NumpadDecimal" => HostKey::KpPeriod,
        "NumpadEnter" => HostKey::KpEnter,
        "F1" => HostKey::F1,
        "F2" => HostKey::F2,
        "F3" => HostKey::F3,
        "F4" => HostKey::F4,
        "F5" => HostKey::F5,
        "F6" => HostKey::F6,
        "F7" => HostKey::F7,
        "F8" => HostKey::F8,
        "F9" => HostKey::F9,
        "F10" => HostKey::F10,
        "F11" => HostKey::F11,
        "F12" => HostKey::F12,
        "F13" => HostKey::F13,
        "F14" => HostKey::F14,
        "F15" => HostKey::F15,
        "ShiftLeft" => HostKey::LeftShift,
        "ShiftRight" => HostKey::RightShift,
        "ControlLeft" => HostKey::LeftControl,
        "AltLeft" => HostKey::LeftAlt,
        "AltRight" => HostKey::RightAlt,
        "CapsLock" => HostKey::CapsLock,
        "NumLock" => HostKey::NumLock,
        "IntlRo" => HostKey::International1,
        "KanaMode" => HostKey::International2,
        "IntlYen" => HostKey::International3,
        "Convert" => HostKey::International4,
        "NonConvert" => HostKey::International5,
        _ => return None,
    })
}
