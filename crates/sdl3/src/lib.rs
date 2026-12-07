//! Safe wrapper around SDL3.
#![deny(missing_docs)]

/// Audio subsystem.
pub mod audio;
/// Clipboard text I/O.
pub mod clipboard;
/// Event polling.
pub mod event;
/// Filesystem path utilities.
pub mod filesystem;
/// Gamepad subsystem.
pub mod gamepad;
/// SDL3 GPU API.
pub mod gpu;
/// System information queries (version, platform, CPU, RAM).
pub mod info;
/// Keyboard scancodes and modifiers.
pub mod keyboard;
/// Preferred locales of the user.
pub mod locale;
/// SDL3 log output capture.
pub mod log;
/// Mouse button types.
pub mod mouse;
/// SDL3 property groups (`SDL_Properties*`).
pub mod properties;
/// 2D rendering with `SDL_Renderer` and `SDL_Texture`.
pub mod render;
/// `SDL_Surface` wrapper with in-memory PNG load and save.
pub mod surface;
/// Date and time utilities.
pub mod time;
/// Video subsystem and window creation.
pub mod video;

use std::{
    error,
    ffi::{CStr, CString},
    fmt,
    marker::PhantomData,
};

/// An SDL3 error message.
#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for Error {}

/// Returns the last SDL3 error as an [`Error`].
pub fn get_error() -> Error {
    // Safety: SDL_GetError always returns a valid C string pointer.
    let msg = unsafe {
        let ptr = sdl3_sys::error::SDL_GetError();
        if ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    };
    Error(msg)
}

/// Sets the name, the version and the reverse-domain or plain identifier of
/// the application. SDL reads them for the X11 window class, the Wayland app
/// id and the names of the audio streams. Call it before [`init`].
pub fn set_app_metadata(name: &str, version: &str, identifier: &str) -> Result<(), Error> {
    let to_c_string = |text: &str| {
        CString::new(text).map_err(|_| Error(format!("set_app_metadata: {text:?} holds a NUL")))
    };
    let name = to_c_string(name)?;
    let version = to_c_string(version)?;
    let identifier = to_c_string(identifier)?;
    // Safety: All three pointers are valid C strings; SDL copies them.
    let ok = unsafe {
        sdl3_sys::init::SDL_SetAppMetadata(name.as_ptr(), version.as_ptr(), identifier.as_ptr())
    };
    if !ok {
        return Err(get_error());
    }
    Ok(())
}

/// Initializes SDL3 and returns the top-level context.
pub fn init() -> Result<Sdl, Error> {
    // Safety: SDL_Init(0) performs base initialization without any subsystems.
    let ok = unsafe { sdl3_sys::init::SDL_Init(sdl3_sys::init::SDL_InitFlags(0)) };
    if !ok {
        return Err(get_error());
    }
    Ok(Sdl {
        _marker: PhantomData,
    })
}

/// Top-level SDL3 context. Calls `SDL_Quit` on drop.
pub struct Sdl {
    _marker: PhantomData<*mut ()>,
}

impl Sdl {
    /// Initializes the audio subsystem.
    pub fn audio(&self) -> Result<audio::AudioSubsystem, Error> {
        audio::AudioSubsystem::new()
    }

    /// Initializes the video subsystem.
    pub fn video(&self) -> Result<video::VideoSubsystem, Error> {
        video::VideoSubsystem::new()
    }

    /// Initializes the gamepad subsystem.
    pub fn gamepad(&self) -> Result<gamepad::GamepadSubsystem, Error> {
        gamepad::GamepadSubsystem::new()
    }

    /// Creates an event pump for polling input events.
    pub fn event_pump(&self) -> Result<event::EventPump, Error> {
        event::EventPump::new()
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        // Safety: Matches the SDL_Init call in init().
        unsafe { sdl3_sys::init::SDL_Quit() }
    }
}
