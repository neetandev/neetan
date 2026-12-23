//! The window, the engines and the input devices of the shell that outlive a
//! session.

use std::path::PathBuf;

use audio_engine::AudioEngine;
use common::{info, warn};
use gui::ui::ThemeKind;
use sdl3::{
    gamepad::{Gamepad, GamepadSubsystem},
    video::{DisplayArea, Window},
};
use sdl3_backend::{DisplayAspectMode, GraphicsEngine, Scaling};

use crate::{
    config::{AspectMode, Backend, EmulatorConfig, GraphicboardType, GuiLanguage, ScalingMode},
    gui_host::GuiHost,
    language::catalog_of,
    session::AccessLightsScene,
    state::{WindowGeometry, WindowPlacement},
};

/// The width of a new window in screen coordinates.
const INITIAL_WINDOW_WIDTH: u32 = 1280;
/// The height of a new window with the 4:3 aspect mode.
const INITIAL_WINDOW_HEIGHT_ASPECT_4_BY_3: u32 = 960;
/// The height of a new window with the 1:1 aspect mode.
const INITIAL_WINDOW_HEIGHT_ASPECT_1_BY_1: u32 = 800;

/// The smallest size of the window of the game manager in logical units of
/// the user interface.
pub(crate) const MINIMUM_WINDOW_SIZE: (u32, u32) = (1024, 640);

/// Whether the window grabs the keyboard while Right Ctrl is held. Windows
/// reserves Ctrl+Esc for the Start menu and delivers it only to a window with
/// a grabbed keyboard.
const GRAB_KEYBOARD_WITH_RIGHT_CONTROL: bool = cfg!(target_os = "windows");

/// The smallest size of the window of a game session in screen coordinates.
pub(crate) const SESSION_MINIMUM_WINDOW_SIZE: (u32, u32) = (960, 600);

/// The size of the window of the game manager in logical units of the user
/// interface.
pub(crate) const MANAGER_WINDOW_SIZE: (u32, u32) = (1280, 800);

/// The part of the usable display area that a new window fills at most.
const DISPLAY_FILL: f32 = 0.9;

/// The part of the top edge of a restored window that must lie on a display,
/// in screen coordinates. It leaves enough of the title bar to drag.
const MINIMUM_REACHABLE_EDGE: i64 = 64;

/// The window, the engines, the gamepad and the GUI host. They stay across
/// sessions.
///
/// The field order is the drop order: the engines go before the window.
pub(crate) struct Host {
    /// The graphics engine.
    pub(crate) graphics_engine: Box<dyn GraphicsEngine>,
    /// The audio engine. Its consumption rate paces the emulation.
    pub(crate) audio_engine: AudioEngine,
    /// The host of the graphical user interface. `None` when the font did
    /// not load, which disables the in-game overlays and the game manager.
    pub(crate) gui: Option<GuiHost>,
    /// The reason the font did not load.
    pub(crate) gui_error: Option<String>,
    /// The scene of the access lights. It draws without the GUI font.
    pub(crate) access_lights: AccessLightsScene,
    /// The opened gamepad, if one is connected.
    pub(crate) gamepad: Option<Gamepad>,
    /// The SDL3 gamepad subsystem, if it initialized.
    gamepad_subsystem: Option<GamepadSubsystem>,
    /// The window.
    pub(crate) window: Window,
    /// The active graphics backend.
    pub(crate) backend: Backend,
    /// Whether the window is in fullscreen mode.
    pub(crate) fullscreen: bool,
    /// The last recorded placement of the manager window.
    pub(crate) placement: WindowPlacement,
    /// Whether the window system reports window positions.
    reports_position: bool,
    /// Whether the normal state of the window waits for the size of the
    /// manager. It does during a game, and after it until the window is
    /// neither in fullscreen mode nor maximized nor minimized.
    manager_size_pending: bool,
    /// The display scale factor of the window.
    pub(crate) scale_factor: f32,
    /// Whether the right Ctrl key is held.
    right_control_held: bool,
    /// Whether a Shift key is held after the key events so far.
    pub(crate) shift_held: bool,
    /// Whether a media hotkey already logged that the GUI is disabled.
    pub(crate) gui_disabled_reported: bool,
}

/// The size of a new window and its unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSize {
    /// A size in screen coordinates.
    Screen((u32, u32)),
    /// A size in logical units of the user interface, which converts into
    /// screen coordinates with the scale of the window.
    Logical((u32, u32)),
}

/// Returns the screen coordinates of one logical unit of the user interface
/// on a window with the display scale `display_scale` and the pixel density
/// `pixel_density`. The user interface draws `display_scale` physical pixels
/// for each logical unit, and the window has `pixel_density` physical pixels
/// for each screen coordinate. A value that is not positive counts as 1.
pub(crate) fn screen_units_per_logical_unit(display_scale: f32, pixel_density: f32) -> f32 {
    let positive = |value: f32| {
        if value.is_finite() && value > 0.0 {
            value
        } else {
            1.0
        }
    };
    positive(display_scale) / positive(pixel_density)
}

/// Returns `size` in logical units in screen coordinates with `factor`
/// screen coordinates for each logical unit, rounded up to whole
/// coordinates.
pub(crate) fn logical_to_screen(size: (u32, u32), factor: f32) -> (u32, u32) {
    let convert = |value: u32| (value as f32 * factor).ceil() as u32;
    (convert(size.0), convert(size.1))
}

/// Returns the minimum size of the manager window in screen coordinates
/// with `factor` screen coordinates for each logical unit. The size keeps
/// inside the usable display area `usable`.
pub(crate) fn manager_minimum_size(factor: f32, usable: Option<(u32, u32)>) -> (u32, u32) {
    let (width, height) = logical_to_screen(MINIMUM_WINDOW_SIZE, factor);
    match usable {
        Some((usable_width, usable_height)) => (width.min(usable_width), height.min(usable_height)),
        None => (width, height),
    }
}

/// Returns the area of `areas` that shows the largest part of the top edge of
/// a window at `position` with the width `width`. `None` when no area shows
/// enough of the edge to drag the window.
pub(crate) fn reachable_display(
    position: (i32, i32),
    width: u32,
    areas: &[DisplayArea],
) -> Option<DisplayArea> {
    let (left, top) = (i64::from(position.0), i64::from(position.1));
    let right = left + i64::from(width);
    let visible_edge = |area: &DisplayArea| {
        let area_left = i64::from(area.x);
        let area_top = i64::from(area.y);
        let last_top = area_top + i64::from(area.height) - MINIMUM_REACHABLE_EDGE;
        if top < area_top || top > last_top {
            return 0;
        }
        right.min(area_left + i64::from(area.width)) - left.max(area_left)
    };
    areas
        .iter()
        .copied()
        .map(|area| (visible_edge(&area), area))
        .filter(|(edge, _)| *edge >= MINIMUM_REACHABLE_EDGE)
        .max_by_key(|(edge, _)| *edge)
        .map(|(_, area)| area)
}

/// Returns `size` in screen coordinates in logical units with `factor`
/// screen coordinates for each logical unit, rounded to the nearest unit.
pub(crate) fn screen_to_logical(size: (u32, u32), factor: f32) -> (u32, u32) {
    let convert = |value: u32| (value as f32 / factor).round() as u32;
    (convert(size.0), convert(size.1))
}

/// Returns the saved size `saved` in logical units in screen coordinates
/// with `factor` screen coordinates for each logical unit. It rounds to the
/// nearest coordinate, which [`screen_to_logical`] turns back into `saved`
/// at every factor of at least 1.
pub(crate) fn saved_to_screen(saved: (u32, u32), factor: f32) -> (u32, u32) {
    let convert = |value: u32| (value as f32 * factor).round() as u32;
    (convert(saved.0), convert(saved.1))
}

/// Returns the size of the manager window in screen coordinates for the saved
/// size `saved` in logical units, or for the size of a new window without
/// one.
///
/// `factor` is the count of screen coordinates for each logical unit and
/// `usable` the usable area of the display. A window that keeps its place in
/// `keeps_place` keeps a saved size that fits the display. Every other window
/// leaves room for its title bar and its borders.
pub(crate) fn manager_window_size(
    saved: Option<(u32, u32)>,
    factor: f32,
    usable: Option<(u32, u32)>,
    keeps_place: bool,
) -> (u32, u32) {
    let minimum = manager_minimum_size(factor, usable);
    let Some(saved) = saved else {
        let requested = logical_to_screen(MANAGER_WINDOW_SIZE, factor);
        return fit_window_size(requested, usable, minimum);
    };
    let (width, height) = saved_to_screen(saved, factor);
    let (width, height) = (width.max(minimum.0), height.max(minimum.1));
    let fits = usable.is_none_or(|usable| width <= usable.0 && height <= usable.1);
    if keeps_place && fits {
        (width, height)
    } else {
        fit_window_size((width, height), usable, minimum)
    }
}

/// The parts of a new [`Host`].
pub(crate) struct HostParts {
    /// The window.
    pub(crate) window: Window,
    /// The graphics engine.
    pub(crate) graphics_engine: Box<dyn GraphicsEngine>,
    /// The active graphics backend.
    pub(crate) backend: Backend,
    /// The audio engine.
    pub(crate) audio_engine: AudioEngine,
    /// The SDL3 gamepad subsystem, if it initialized.
    pub(crate) gamepad_subsystem: Option<GamepadSubsystem>,
    /// Whether the window starts in fullscreen mode.
    pub(crate) fullscreen: bool,
    /// The saved placement of the manager window.
    pub(crate) placement: WindowPlacement,
    /// Whether the window system reports window positions.
    pub(crate) reports_position: bool,
    /// The paths searched for the font file of the user interface in search order.
    pub(crate) gui_font_paths: Vec<PathBuf>,
    /// The theme of the user interface.
    pub(crate) gui_theme: ThemeKind,
    /// The language of the user interface.
    pub(crate) gui_language: GuiLanguage,
    /// The folders searched for the language files in search order.
    pub(crate) language_folders: Vec<PathBuf>,
}

impl Host {
    /// Creates the host from its parts and loads the GUI font and the
    /// catalog of the language.
    pub(crate) fn new(parts: HostParts) -> Self {
        let HostParts {
            window,
            graphics_engine,
            backend,
            audio_engine,
            gamepad_subsystem,
            fullscreen,
            placement,
            reports_position,
            gui_font_paths,
            gui_theme,
            gui_language,
            language_folders,
        } = parts;
        let scale_factor = window.display_scale();
        info!("Window created with scale factor: {scale_factor}");
        let catalog = catalog_of(&gui_language, &language_folders);
        let (gui, gui_error) = match GuiHost::load(&gui_font_paths, gui_theme, catalog) {
            Ok(gui) => (Some(gui), None),
            Err(message) => (None, Some(message)),
        };
        Self {
            graphics_engine,
            audio_engine,
            gui,
            gui_error,
            access_lights: AccessLightsScene::new(),
            gamepad: None,
            gamepad_subsystem,
            window,
            backend,
            fullscreen,
            placement,
            reports_position,
            manager_size_pending: fullscreen,
            scale_factor,
            right_control_held: false,
            shift_held: false,
            gui_disabled_reported: false,
        }
    }

    /// Opens the gamepad `which` if no gamepad is in use.
    pub(crate) fn open_gamepad(&mut self, which: u32) {
        if self.gamepad.is_some() {
            return;
        }
        let Some(subsystem) = self.gamepad_subsystem.as_ref() else {
            return;
        };
        match subsystem.open(which) {
            Ok(pad) => {
                info!("Gamepad connected (instance {which})");
                self.gamepad = Some(pad);
            }
            Err(error) => warn!("Failed to open gamepad {which}: {error}"),
        }
    }

    /// Closes the gamepad `which` when it is the opened one. Returns whether
    /// it was.
    pub(crate) fn close_gamepad(&mut self, which: u32) -> bool {
        if !self.is_active_gamepad(which) {
            return false;
        }
        self.gamepad = None;
        if let Some(gui) = self.gui.as_mut() {
            gui.gamepad.clear();
        }
        true
    }

    /// Whether `which` is the instance of the opened gamepad.
    pub(crate) fn is_active_gamepad(&self, which: u32) -> bool {
        self.gamepad
            .as_ref()
            .is_some_and(|pad| pad.instance_id() == which)
    }

    /// The screen coordinates of one logical unit of the user interface on
    /// the window.
    pub(crate) fn screen_units_per_logical_unit(&self) -> f32 {
        screen_units_per_logical_unit(self.window.display_scale(), self.window.pixel_density())
    }

    /// Sets the minimum size of the manager window for the scale of its
    /// display, inside the usable area of the display.
    pub(crate) fn apply_manager_minimum_size(&self) {
        let minimum = manager_minimum_size(
            self.screen_units_per_logical_unit(),
            self.window.display_usable_size(),
        );
        self.set_minimum_size(minimum);
    }

    /// Sets the minimum size of the window of a game session.
    pub(crate) fn apply_session_minimum_size(&self) {
        self.set_minimum_size(SESSION_MINIMUM_WINDOW_SIZE);
    }

    /// Sets the minimum size of the window to `size` in screen coordinates.
    fn set_minimum_size(&self, (width, height): (u32, u32)) {
        if let Err(error) = self.window.set_minimum_size(width, height) {
            warn!("Failed to set the minimum window size {width} x {height}: {error}");
        }
    }

    /// Takes the size and the scale of the window into the user interface.
    pub(crate) fn update_gui_window(&mut self) {
        if let Some(gui) = self.gui.as_mut() {
            gui.update_window(&self.window);
        }
    }

    /// Whether the right Ctrl key is held.
    pub(crate) fn right_control_held(&self) -> bool {
        self.right_control_held
    }

    /// Records whether the right Ctrl key is held. On Windows the window
    /// grabs the keyboard while the key is held.
    pub(crate) fn set_right_control_held(&mut self, held: bool) {
        if held == self.right_control_held {
            return;
        }
        self.right_control_held = held;
        if !GRAB_KEYBOARD_WITH_RIGHT_CONTROL {
            return;
        }
        if let Err(error) = self.window.set_keyboard_grab(held) {
            warn!("Failed to set the keyboard grab to {held}: {error}");
        }
    }

    /// Switches the window into or out of fullscreen mode. Records the
    /// placement of the window before it enters fullscreen mode.
    pub(crate) fn set_fullscreen(&mut self, fullscreen: bool) {
        if fullscreen {
            self.record_placement();
        }
        if let Err(error) = self.window.set_fullscreen(fullscreen) {
            warn!("Failed to toggle fullscreen: {error}");
        } else {
            self.fullscreen = fullscreen;
        }
    }

    /// Records the placement of the manager window as
    /// [`WindowPlacement::record`] describes.
    pub(crate) fn record_placement(&mut self) {
        let window = &self.window;
        self.placement.record(WindowGeometry {
            normal: window.is_normal(),
            position: self.reports_position.then(|| window.position()),
            size: screen_to_logical(window.size(), self.screen_units_per_logical_unit()),
            manager_size: !self.manager_size_pending,
        });
    }

    /// Records the placement of the manager window and gives the window to a
    /// game, which sets its own size.
    pub(crate) fn lend_window_to_game(&mut self) {
        self.record_placement();
        self.manager_size_pending = true;
    }

    /// Gives the window the recorded size of the manager after a game or a
    /// start in fullscreen mode. SDL ignores the size of a window in
    /// fullscreen mode and of a maximized window. Such a window takes the
    /// size in a later call, when it is back in its normal state.
    pub(crate) fn apply_pending_manager_size(&mut self) {
        if !self.manager_size_pending || !self.window.is_normal() {
            return;
        }
        self.manager_size_pending = false;
        let (width, height) = manager_window_size(
            self.placement.size,
            self.screen_units_per_logical_unit(),
            self.window.display_usable_size(),
            true,
        );
        if self.window.size() != (width, height)
            && let Err(error) = self.window.set_size(width, height)
        {
            warn!("Failed to restore the window size {width} x {height}: {error}");
        }
    }

    /// Whether the GUI is available. Logs once when it is not.
    pub(crate) fn gui_available(&mut self) -> bool {
        if self.gui.is_some() {
            return true;
        }
        if !self.gui_disabled_reported {
            warn!("The in-game overlays are unavailable because the GUI font did not load");
            self.gui_disabled_reported = true;
        }
        false
    }
}

/// The size of a new window for `aspect_mode`.
pub(crate) fn initial_window_size(aspect_mode: AspectMode) -> (u32, u32) {
    let initial_height = match aspect_mode {
        AspectMode::Aspect4By3 => INITIAL_WINDOW_HEIGHT_ASPECT_4_BY_3,
        AspectMode::Aspect1By1 => INITIAL_WINDOW_HEIGHT_ASPECT_1_BY_1,
    };
    (INITIAL_WINDOW_WIDTH, initial_height)
}

/// The size of a window of `requested` size on a display with the usable
/// area `usable`. A window that does not fit shrinks with its aspect ratio
/// to the fill part of the display, and never below `minimum`. Every size is
/// in screen coordinates.
pub(crate) fn fit_window_size(
    requested: (u32, u32),
    usable: Option<(u32, u32)>,
    minimum: (u32, u32),
) -> (u32, u32) {
    let Some((usable_width, usable_height)) = usable else {
        return requested;
    };
    let (width, height) = requested;
    let room_width = usable_width as f32 * DISPLAY_FILL;
    let room_height = usable_height as f32 * DISPLAY_FILL;
    let factor = (room_width / width as f32).min(room_height / height as f32);
    if factor >= 1.0 {
        return requested;
    }
    (
        ((width as f32 * factor) as u32).max(minimum.0),
        ((height as f32 * factor) as u32).max(minimum.1),
    )
}

/// Whether the frames of the machine of `config` need the large native target.
pub(crate) fn wants_large_native_target(config: &EmulatorConfig) -> bool {
    config.graphicboard != GraphicboardType::None || config.target.wants_large_native_surface()
}

/// The window aspect ratio of `aspect_mode`.
pub(crate) fn aspect_ratio_for_mode(aspect_mode: AspectMode) -> f32 {
    match aspect_mode {
        AspectMode::Aspect4By3 => 4.0 / 3.0,
        AspectMode::Aspect1By1 => 16.0 / 10.0,
    }
}

/// The display aspect mode of the graphics engine for `aspect_mode`.
pub(crate) fn graphics_display_aspect_mode(aspect_mode: AspectMode) -> DisplayAspectMode {
    match aspect_mode {
        AspectMode::Aspect4By3 => DisplayAspectMode::Aspect4By3,
        AspectMode::Aspect1By1 => DisplayAspectMode::Aspect1By1,
    }
}

/// The scaling of the graphics engine for `mode`.
pub(crate) fn graphics_scaling(mode: ScalingMode) -> Scaling {
    match mode {
        ScalingMode::Nearest => Scaling::Nearest,
        ScalingMode::Bilinear => Scaling::Bilinear,
        ScalingMode::Pixelart => Scaling::Pixelart,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::first_model_config;

    /// Verifies that a window shrinks with its aspect ratio to the display and keeps the minimum size.
    #[test]
    fn a_window_shrinks_with_its_aspect_ratio_to_fit_the_display() {
        let minimum = MINIMUM_WINDOW_SIZE;
        assert_eq!(fit_window_size((1280, 800), None, minimum), (1280, 800));
        assert_eq!(
            fit_window_size((1280, 800), Some((2560, 1400)), minimum),
            (1280, 800)
        );
        assert_eq!(
            fit_window_size((1280, 960), Some((1920, 1000)), minimum),
            (1200, 900)
        );
        assert_eq!(
            fit_window_size((1280, 800), Some((800, 500)), minimum),
            minimum
        );
        assert_eq!(
            fit_window_size(
                (1920, 1200),
                Some((1920, 1050)),
                logical_to_screen(MINIMUM_WINDOW_SIZE, 1.5)
            ),
            (1536, 960)
        );
    }

    /// Verifies the conversion from logical units into screen coordinates on X11, Wayland and macOS style scales.
    #[test]
    fn logical_units_convert_into_screen_coordinates() {
        let x11 = screen_units_per_logical_unit(1.5, 1.0);
        assert_eq!(x11, 1.5);
        assert_eq!(logical_to_screen(MINIMUM_WINDOW_SIZE, x11), (1536, 960));
        assert_eq!(logical_to_screen(MANAGER_WINDOW_SIZE, x11), (1920, 1200));
        let wayland = screen_units_per_logical_unit(1.5, 1.5);
        assert_eq!(
            logical_to_screen(MINIMUM_WINDOW_SIZE, wayland),
            MINIMUM_WINDOW_SIZE
        );
        let retina = screen_units_per_logical_unit(2.0, 2.0);
        assert_eq!(logical_to_screen(MANAGER_WINDOW_SIZE, retina), (1280, 800));
        let odd = screen_units_per_logical_unit(1.25, 1.0);
        assert_eq!(logical_to_screen((961, 601), odd), (1202, 752));
        assert_eq!(screen_units_per_logical_unit(0.0, f32::NAN), 1.0);
        let (width, height) = logical_to_screen(MINIMUM_WINDOW_SIZE, x11);
        let (minimum_width, minimum_height) = MINIMUM_WINDOW_SIZE;
        assert!(width as f32 / x11 >= minimum_width as f32);
        assert!(height as f32 / x11 >= minimum_height as f32);
    }

    /// Verifies that the minimum size of the manager keeps inside a small display at the display scale 1.5.
    #[test]
    fn the_manager_minimum_keeps_inside_the_display() {
        let scaled = logical_to_screen(MINIMUM_WINDOW_SIZE, 1.5);
        assert_eq!(manager_minimum_size(1.5, None), scaled);
        assert_eq!(manager_minimum_size(1.5, Some((2560, 1400))), scaled);
        assert_eq!(manager_minimum_size(1.5, Some((1366, 768))), (1366, 768));
        assert_eq!(
            manager_minimum_size(1.0, Some((1366, 768))),
            MINIMUM_WINDOW_SIZE
        );
    }

    /// Verifies that a position counts only while a display shows enough of the top edge of the window.
    #[test]
    fn a_reachable_window_has_its_top_edge_on_a_display() {
        let left = DisplayArea {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1040,
        };
        let right = DisplayArea {
            x: 0,
            y: 30,
            width: 2560,
            height: 1400,
        };
        let areas = [left, right];
        for (position, expected) in [
            ((100, 100), Some(right)),
            ((-1900, 0), Some(left)),
            ((-200, 100), Some(right)),
            ((-1100, 100), Some(left)),
            ((2560 - 64, 100), Some(right)),
            ((2560 - 63, 100), None),
            ((-1920 - 1280 + 64, 100), Some(left)),
            ((-1920 - 1280 + 63, 100), None),
            ((100, 29), None),
            ((100, 1430 - 64), Some(right)),
            ((100, 1430 - 63), None),
            ((i32::MAX, i32::MIN), None),
        ] {
            assert_eq!(
                reachable_display(position, 1280, &areas),
                expected,
                "{position:?}"
            );
        }
        assert_eq!(reachable_display((-1900, 0), 1280, &[right]), None);
        assert_eq!(reachable_display((0, 0), 1280, &[]), None);
    }

    /// Verifies that a saved size returns unchanged while it fits and leaves room for the title bar otherwise.
    #[test]
    fn a_saved_size_returns_while_it_fits_the_display() {
        let usable = Some((1920, 1040));
        let size = |saved, keeps_place| manager_window_size(Some(saved), 1.0, usable, keeps_place);
        assert_eq!(size((1900, 1010), true), (1900, 1010));
        assert_eq!(size((1900, 1010), false), (1728, 918));
        assert_eq!(size((1300, 820), false), (1300, 820));
        assert_eq!(size((3000, 2000), true), (1404, 936));
        assert_eq!(size((100, 900), true), (MINIMUM_WINDOW_SIZE.0, 900));
        assert_eq!(
            manager_window_size(Some((3000, 2000)), 1.0, None, true),
            (3000, 2000)
        );
        for keeps_place in [false, true] {
            assert_eq!(
                manager_window_size(None, 1.0, usable, keeps_place),
                MANAGER_WINDOW_SIZE
            );
        }
    }

    /// Verifies that a saved size follows the display scale and does not drift over repeated starts.
    #[test]
    fn a_saved_size_follows_the_display_scale_without_a_drift() {
        assert_eq!(screen_to_logical((1920, 1200), 1.5), (1280, 800));
        assert_eq!(saved_to_screen((1280, 800), 2.0), (2560, 1600));
        for factor in [1.0, 1.1, 1.25, 1.35, 1.5, 1.75, 2.0, 2.25, 3.0] {
            for width in 1000..3000 {
                let saved = (width, width / 2);
                let screen = saved_to_screen(saved, factor);
                assert_eq!(screen_to_logical(screen, factor), saved, "{factor}");
            }
        }
    }

    /// Verifies that a game session keeps its 4:3 window of 1280 x 960 at the display scale 1.5, where the manager minimum is wider.
    #[test]
    fn a_session_keeps_its_window_at_the_display_scale_one_and_a_half() {
        let requested = initial_window_size(AspectMode::Aspect4By3);
        assert_eq!(requested, (1280, 960));
        let usable = Some((2560, 1400));
        assert_eq!(
            fit_window_size(requested, usable, SESSION_MINIMUM_WINDOW_SIZE),
            (1280, 960)
        );
        let manager_minimum = manager_minimum_size(1.5, usable);
        assert!(manager_minimum.0 > requested.0);
        assert!(SESSION_MINIMUM_WINDOW_SIZE.0 <= requested.0);
        assert!(SESSION_MINIMUM_WINDOW_SIZE.1 <= requested.1);
    }

    /// Verifies that a graphics board selects the large native target.
    #[test]
    fn a_graphic_board_needs_the_large_native_target() {
        let config = first_model_config();
        let large = config.target.wants_large_native_surface();
        assert_eq!(wants_large_native_target(&config), large);
        let with_board = EmulatorConfig {
            graphicboard: GraphicboardType::Ga1280a,
            ..config
        };
        assert!(wants_large_native_target(&with_board));
    }

    #[test]
    fn a_new_window_has_the_locked_aspect_ratio() {
        for mode in [AspectMode::Aspect4By3, AspectMode::Aspect1By1] {
            let (width, height) = initial_window_size(mode);
            assert_eq!(width as f32 / height as f32, aspect_ratio_for_mode(mode));
        }
    }
}
