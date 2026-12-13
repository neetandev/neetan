//! The SDL3 start-up of the shell: the subsystems, the window and the
//! graphics backend.

use common::{Context, info, warn};
use sdl3::{
    Sdl,
    audio::AudioSubsystem,
    gamepad::GamepadSubsystem,
    log::LogPriority,
    video::{VideoSubsystem, Window, WindowBuilder},
};
use sdl3_backend::{DisplayAspectMode, GraphicsEngine, LegacySdlBackend, ModernSdlGpuBackend};

use crate::{CARGO_PKG_VERSION, GAME_NAME, Result, config::Backend};

/// The name of the application that SDL reports to the desktop.
const APPLICATION_NAME: &str = "Neetan";

/// The identifier of the application. It matches the name of the desktop
/// entry, which lets Wayland and X11 find the icon of the entry.
const APPLICATION_IDENTIFIER: &str = "neetan";

/// The 64x64 pixel art icon of the window.
#[cfg(not(windows))]
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../../../../artwork/icon_transparent.png");

/// The scale factors of the alternate window icon images for high pixel
/// densities.
#[cfg(not(windows))]
const WINDOW_ICON_SCALES: [u32; 2] = [2, 4];

/// The SDL3 context and its subsystems.
pub(super) struct SdlSubsystems {
    /// The SDL3 context.
    pub(super) context: Sdl,
    /// The audio subsystem.
    pub(super) audio: AudioSubsystem,
    /// The video subsystem.
    pub(super) video: VideoSubsystem,
    /// The gamepad subsystem, if it initialized.
    pub(super) gamepad: Option<GamepadSubsystem>,
}

/// Initializes SDL3, routes its log into the emulator log and opens the
/// subsystems.
pub(super) fn initialize_sdl3() -> Result<SdlSubsystems> {
    if let Err(error) =
        sdl3::set_app_metadata(APPLICATION_NAME, CARGO_PKG_VERSION, APPLICATION_IDENTIFIER)
    {
        warn!("Failed to set the SDL3 application metadata: {error}");
    }

    let context = sdl3::init().context("Failed to initialize SDL3")?;

    sdl3::log::set_log_priorities(LogPriority::Verbose);
    sdl3::log::set_log_output_function(sdl3_log_callback);

    let audio = context
        .audio()
        .context("Failed to initialize SDL3 audio subsystem")?;

    let video = context
        .video()
        .context("Failed to initialize SDL3 video subsystem")?;

    // The gamepad subsystem is optional: a missing controller layer must not
    // prevent the emulator from starting.
    let gamepad = match context.gamepad() {
        Ok(subsystem) => Some(subsystem),
        Err(error) => {
            warn!("Failed to initialize SDL3 gamepad subsystem: {error}");
            None
        }
    };

    Ok(SdlSubsystems {
        context,
        audio,
        video,
        gamepad,
    })
}

/// Start of the SDL3 D3D12 warning about a missing PIX event runtime. The
/// runtime only serves GPU debug labels, which we never set.
const PIX_RUNTIME_WARNING_PREFIX: &str = "WinPixEventRuntime.dll is not available.";

/// Passes one SDL3 log message to the emulator log.
fn sdl3_log_callback(_category: i32, priority: LogPriority, message: &str) {
    if message.starts_with(PIX_RUNTIME_WARNING_PREFIX) {
        return;
    }
    let level = match priority {
        LogPriority::Trace | LogPriority::Verbose => common::log::Level::Trace,
        LogPriority::Debug => common::log::Level::Debug,
        LogPriority::Info => common::log::Level::Info,
        LogPriority::Warn => common::log::Level::Warn,
        LogPriority::Error | LogPriority::Critical => common::log::Level::Error,
    };
    common::log::log_record(level, "sdl3", format_args!("{message}"));
}

/// Logs the SDL3 version and the host platform, CPU count and memory.
pub(super) fn print_system_info() {
    let (sdl3_major, sdl3_minor, sdl3_patch) = sdl3::info::version();
    let sdl3_revision = sdl3::info::revision();
    info!("SDL3 v{sdl3_major}.{sdl3_minor}.{sdl3_patch} ({sdl3_revision})");
    let platform = sdl3::info::platform();
    info!("Running on {platform}");
    let cpu = sdl3::info::num_logical_cpu_cores();
    info!("System has {cpu} CPU(s)");
    let system_ram_mib = sdl3::info::system_ram();
    info!("System has {system_ram_mib} MiB");
}

/// Builds the hidden, resizable and centered window.
pub(super) fn build_window(
    video_subsystem: &VideoSubsystem,
    initial_width: u32,
    initial_height: u32,
    fullscreen: bool,
) -> Result<Window> {
    let mut builder: WindowBuilder = video_subsystem
        .window(GAME_NAME, initial_width, initial_height)
        .high_pixel_density()
        .resizable()
        .position_centered()
        .hidden();

    if fullscreen {
        builder = builder.fullscreen();
    }

    let window = builder
        .build()
        .context("Failed to create window with SDL3")?;

    #[cfg(not(windows))]
    if let Err(error) = set_window_icon(&window) {
        warn!("Failed to set the window icon: {error}");
    }

    Ok(window)
}

/// Sets the window icon, with nearest-neighbour scaled copies as
/// alternate images for high pixel densities. Windows takes the icon of the
/// window from the icon resource of the executable.
#[cfg(not(windows))]
fn set_window_icon(window: &Window) -> std::result::Result<(), sdl3::Error> {
    let icon = sdl3::surface::Surface::load_png(WINDOW_ICON_PNG)?;
    let (width, height) = icon.dimensions();
    for scale in WINDOW_ICON_SCALES {
        let alternate = icon.scale_nearest(width * scale, height * scale)?;
        icon.add_alternate_image(&alternate)?;
    }
    window.set_icon(&icon)
}

/// Constructs the rendering backend and initializes its rendering surface.
///
/// When the modern SDL3 GPU API backend is requested, falls back to the legacy
/// SDL 2D Renderer automatically if either constructing the backend or
/// initializing its surface fails. Returns the engine plus the backend
/// actually selected.
pub(super) fn select_graphics_backend(
    aspect_mode: DisplayAspectMode,
    backend: Backend,
    large_native_target: bool,
    window: &mut Window,
) -> Result<(Box<dyn GraphicsEngine>, Backend)> {
    match backend {
        Backend::Legacy => {
            info!("Using legacy backend");
            let mut engine = LegacySdlBackend::new(aspect_mode, large_native_target);
            engine
                .on_resume(window, true)
                .context("Failed to initialize legacy SDL backend")?;
            Ok((Box::new(engine), Backend::Legacy))
        }
        Backend::Modern => {
            let modern_result = ModernSdlGpuBackend::new(aspect_mode, large_native_target)
                .and_then(|mut engine| engine.on_resume(window, true).map(|()| engine));

            match modern_result {
                Ok(engine) => {
                    info!("Using modern backend");
                    Ok((Box::new(engine), Backend::Modern))
                }
                Err(error) => {
                    warn!("Modern backend unavailable, falling back to legacy backend: {error:#}");
                    let mut legacy = LegacySdlBackend::new(aspect_mode, large_native_target);
                    legacy
                        .on_resume(window, true)
                        .context("Failed to initialize legacy backend after fallback")?;
                    Ok((Box::new(legacy), Backend::Legacy))
                }
            }
        }
    }
}
