//! The browser frontend: C functions that run an emulated machine inside a web page. Each text that
//! they take is a pointer to a string with a terminating zero.
#![deny(missing_docs)]

mod config;
mod emulator;
mod input;

use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char},
    panic,
    path::Path,
    ptr,
    sync::OnceLock,
};

use common::log::{Level, initialize_logger};

use crate::{
    emulator::{Emulator, FrameOutput},
    input::{GamepadState, host_key_from_code},
};

thread_local! {
    /// The running emulator.
    static EMULATOR: RefCell<Option<Emulator>> = const { RefCell::new(None) };
    /// The last text that a function returned.
    static RETURNED_TEXT: RefCell<CString> = RefCell::default();
}

/// The message of the first failure.
static FAILURE: OnceLock<CString> = OnceLock::new();

/// Returns `text` with a terminating zero.
fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', " ")).unwrap_or_default()
}

/// Keeps the first failure message.
fn record_failure(message: &str) {
    FAILURE.get_or_init(|| c_string(message));
}

/// Returns the address of a copy of `text`. It is valid until the next returned text.
fn return_text(text: &str) -> *const c_char {
    RETURNED_TEXT.with_borrow_mut(|returned| {
        *returned = c_string(text);
        returned.as_ptr()
    })
}

/// Calls `action` with the running emulator.
fn with_emulator<R>(action: impl FnOnce(&mut Emulator) -> R) -> R {
    EMULATOR.with_borrow_mut(|emulator| action(emulator.as_mut().expect("the emulator runs")))
}

/// The text at `text`.
///
/// # Safety
///
/// `text` points to a string with a terminating zero that stays unchanged during `'a`.
unsafe fn text_at<'a>(text: *const c_char) -> &'a str {
    unsafe { CStr::from_ptr(text) }.to_str().unwrap_or_default()
}

/// Creates the machine of the configuration file at `path`. Returns whether it succeeded. The local
/// time is `time_zone_offset` seconds ahead of UTC.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_start(
    path: *const c_char,
    sample_rate: u32,
    time_zone_offset: i32,
) -> bool {
    let path = Path::new(unsafe { text_at(path) });
    match config::read(path).and_then(|config| Emulator::new(config, sample_rate, time_zone_offset))
    {
        Ok(emulator) => {
            EMULATOR.set(Some(emulator));
            true
        }
        Err(message) => {
            record_failure(&message);
            false
        }
    }
}

/// Returns the message of the first failure or panic, or null without one.
#[unsafe(no_mangle)]
extern "C" fn emulator_failure() -> *const c_char {
    FAILURE
        .get()
        .map_or(ptr::null(), |message| message.as_ptr())
}

/// Runs the machine for `frames` sound frames. The output is valid until the next call.
#[unsafe(no_mangle)]
extern "C" fn emulator_run(frames: u32) -> *const FrameOutput {
    with_emulator(|emulator| ptr::from_ref(emulator.run(frames)))
}

/// Presses or releases the key with the `KeyboardEvent.code` value `code`.
/// Returns whether the machine has the key.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_key(code: *const c_char, pressed: bool, repeated: bool) -> bool {
    let code = unsafe { text_at(code) };
    host_key_from_code(code)
        .is_some_and(|key| with_emulator(|emulator| emulator.key(key, pressed, repeated)))
}

/// Releases all held keys.
#[unsafe(no_mangle)]
extern "C" fn emulator_release_keys() {
    with_emulator(Emulator::release_keys);
}

/// Passes the mouse movement since the last frame to the machine.
#[unsafe(no_mangle)]
extern "C" fn emulator_mouse_move(delta_x: i16, delta_y: i16) {
    with_emulator(|emulator| emulator.machine.push_mouse_delta(delta_x, delta_y));
}

/// Passes the mouse buttons to the machine. `buttons` is a `MouseEvent.buttons` value.
#[unsafe(no_mangle)]
extern "C" fn emulator_mouse_buttons(buttons: u32) {
    let buttons = [1, 2, 4].map(|bit| buttons & bit != 0);
    with_emulator(|emulator| emulator.set_mouse_buttons(buttons));
}

/// Passes the state of the gamepad to the joystick port. Bit N of `buttons`
/// is the button N of the standard gamepad. Without a connected gamepad the
/// keyboard drives the port.
#[unsafe(no_mangle)]
extern "C" fn emulator_gamepad(connected: bool, buttons: u32, axis_x: i16, axis_y: i16) {
    let gamepad = connected.then(|| GamepadState::new(buttons, axis_x, axis_y));
    with_emulator(|emulator| emulator.set_gamepad(gamepad));
}

/// Switches between joystick 1 and joystick 2. Returns the number of the selected joystick.
#[unsafe(no_mangle)]
extern "C" fn emulator_toggle_joystick() -> usize {
    with_emulator(Emulator::toggle_joystick)
}

/// Returns whether joystick 2 uses the port of the mouse.
#[unsafe(no_mangle)]
extern "C" fn emulator_is_mouse_blocked() -> bool {
    with_emulator(|emulator| emulator.is_mouse_blocked())
}

/// Returns whether the machine supports the hotkey with the key `name` in the language files or has
/// the drive `hard-disk`.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_has_hotkey(name: *const c_char) -> bool {
    let name = unsafe { text_at(name) };
    with_emulator(|emulator| emulator.has_hotkey(name))
}

/// Returns the value of the setting `key` of the configuration files.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_setting(key: *const c_char) -> *const c_char {
    let key = unsafe { text_at(key) };
    return_text(&with_emulator(|emulator| emulator.setting(key)))
}

/// Gives the display setting `key` the value `value`.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_set_setting(key: *const c_char, value: *const c_char) {
    let (key, value) = unsafe { (text_at(key), text_at(value)) };
    with_emulator(|emulator| emulator.set_setting(key, value));
}

/// Returns the path of the image in `drive`, or an empty text. The drives are the two floppy
/// drives, the first hard disk drive and the CD-ROM drive.
#[unsafe(no_mangle)]
extern "C" fn emulator_medium(drive: usize) -> *const c_char {
    with_emulator(|emulator| {
        let path = emulator.medium(drive).and_then(Path::to_str);
        return_text(path.unwrap_or_default())
    })
}

/// Inserts the image at `path` into `drive`. An empty path ejects the medium. A change of the hard
/// disk restarts the machine. Returns the message of a failure or an empty text.
#[unsafe(no_mangle)]
unsafe extern "C" fn emulator_change_medium(drive: usize, path: *const c_char) -> *const c_char {
    let path = unsafe { text_at(path) };
    let path = (!path.is_empty()).then(|| Path::new(path));
    let result = with_emulator(|emulator| emulator.change_medium(drive, path));
    return_text(&result.err().unwrap_or_default())
}

/// Returns the file extensions of the images for `drive`.
#[unsafe(no_mangle)]
extern "C" fn emulator_extensions(drive: usize) -> *const c_char {
    return_text(&with_emulator(|emulator| emulator.extensions(drive)))
}

/// Writes the changed media back to their files. Returns the message of a failure or an empty text.
#[unsafe(no_mangle)]
extern "C" fn emulator_flush() -> *const c_char {
    let result = with_emulator(Emulator::flush);
    return_text(&result.map_or_else(|error| error.to_string(), |()| String::new()))
}

/// Replaces the machine with a new one. Returns whether the new machine runs.
#[unsafe(no_mangle)]
extern "C" fn emulator_hard_reset() -> bool {
    with_emulator(Emulator::hard_reset)
}

/// Keeps the state of the machine in the quick save. Returns whether the machine gave it.
#[unsafe(no_mangle)]
extern "C" fn emulator_quick_save() -> bool {
    with_emulator(Emulator::quick_save)
}

/// Restores the quick save. Returns whether the machine took it.
#[unsafe(no_mangle)]
extern "C" fn emulator_quick_load() -> bool {
    with_emulator(Emulator::quick_load)
}

/// Prepares the log and the record of a panic.
fn main() {
    initialize_logger(Level::Info, Vec::new());
    let print_panic = panic::take_hook();
    panic::set_hook(Box::new(move |information| {
        record_failure(&information.to_string());
        print_panic(information);
    }));
}
