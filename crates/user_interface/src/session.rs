//! One running game: the machine, its media, its input state and its
//! overlay.

mod access_lights;
mod disk_change;
mod display;
mod emulation;
mod game_scene;
mod hotkey_message;
mod input_events;
mod media;
mod overlay;
mod panic_guard;
mod removable_media;
mod snapshot;
#[cfg(test)]
mod test_support;

use std::{result, time::Instant};

use common::{Error, FlushError, JoystickState, Machine, StringError, error, info, warn};
use device::floppy::file::insert_floppy_from_path;
use save_state::MachineStateBlob;
use sdl3_backend::DisplayAspectMode;

use self::{
    access_lights::DriveLights,
    hotkey_message::{HotkeyMessage, MessageLatch},
    overlay::SessionOverlay,
};
pub(crate) use self::{game_scene::GameScene, panic_guard::catch_panic};
use crate::{
    Result,
    config::{AspectMode, Backend, EmulatorConfig, ScalingMode, WindowMode},
    gui_host::run_pending_passes,
    host::{Host, graphics_display_aspect_mode, wants_large_native_target},
    input::{KeyOverrides, KeyboardForwardingState},
    machines::{initialize_machine, sdl_host_date_time_source},
    media_dialog::ImageEntry,
};

/// Analog-stick magnitude past which a left-stick axis counts as a held direction.
const GAMEPAD_AXIS_DEADZONE: i16 = 16384;

/// The reason a session ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionExit {
    /// The user pressed Right Ctrl + Esc.
    UserExit,
    /// The guest requested a system shutdown.
    GuestShutdown,
    /// Emulator code panicked.
    Panic {
        /// The message of the panic.
        message: String,
    },
}

/// One of the two joysticks of a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectedJoystick {
    /// Joystick 1.
    First,
    /// Joystick 2.
    Second,
}

impl SelectedJoystick {
    /// The index of the joystick on the machine.
    const fn index(self) -> usize {
        match self {
            SelectedJoystick::First => 0,
            SelectedJoystick::Second => 1,
        }
    }

    /// The number of the joystick for the user.
    const fn number(self) -> usize {
        self.index() + 1
    }

    /// The other joystick.
    const fn other(self) -> Self {
        match self {
            SelectedJoystick::First => SelectedJoystick::Second,
            SelectedJoystick::Second => SelectedJoystick::First,
        }
    }
}

/// One running game.
pub(crate) struct Session {
    /// The configuration of the game.
    config: EmulatorConfig,
    /// The emulated machine.
    machine: Box<dyn Machine>,
    /// The single in-memory runtime snapshot.
    runtime_snapshot: Option<MachineStateBlob>,
    /// The speed of the CPU on cycles per second.
    cpu_hz: f64,
    /// Tracks CPU cycle overshoot from previous audio steps for precise timing.
    cycle_overshoot: u64,
    /// The fraction of a cycle that the audio steps owe the machine.
    cycle_fraction: f64,
    /// Accumulated mouse X delta since last frame sync (sub-pixel).
    mouse_dx: f32,
    /// Accumulated mouse Y delta since last frame sync (sub-pixel).
    mouse_dy: f32,
    /// Whether the left mouse button is held.
    mouse_left: bool,
    /// Whether the right mouse button is held.
    mouse_right: bool,
    /// Whether the middle mouse button is held.
    mouse_middle: bool,
    /// Whether relative mouse mode is active (Right Ctrl + M toggles).
    mouse_captured: bool,
    /// The joystick that the gamepad and the keyboard fallback drive.
    selected_joystick: SelectedJoystick,
    /// Joystick directions and triggers from the gamepad d-pad and face buttons.
    gamepad_buttons: JoystickState,
    /// Left analog stick X position (range -32768 to 32767).
    gamepad_axis_x: i16,
    /// Left analog stick Y position (range -32768 to 32767).
    gamepad_axis_y: i16,
    /// Joystick state from the keyboard fallback (used when no gamepad is connected).
    keyboard_joystick: JoystickState,
    /// Per-scancode native key-code overrides from `key.*` config bindings.
    key_overrides: KeyOverrides,
    /// The keys held on the machine keyboard and the pending key actions.
    keyboard_forwarding_state: KeyboardForwardingState,
    /// Floppy disk image entries for drive 1.
    fdd1_entries: Vec<ImageEntry>,
    /// Current index into fdd1_entries, or `None` if no floppy is loaded.
    fdd1_index: Option<usize>,
    /// Floppy disk image entries for drive 2.
    fdd2_entries: Vec<ImageEntry>,
    /// Current index into fdd2_entries, or `None` if no floppy is loaded.
    fdd2_index: Option<usize>,
    /// CD-ROM disc image entries.
    cdrom_entries: Vec<ImageEntry>,
    /// Current index into cdrom_entries, or `None` if no disc is loaded.
    cdrom_index: Option<usize>,
    /// The open overlay over the paused game. It is the root of the pass of
    /// the session, run with `run`.
    overlay: Option<SessionOverlay>,
    /// The host time latches of the access lights.
    drive_lights: DriveLights,
    /// The last message of a hotkey.
    message_latch: MessageLatch,
    /// Whether the CRT effect is enabled.
    crt_enabled: bool,
    /// Composite subcarrier phase select (0..3), cycled with Right Ctrl + P. It
    /// swaps the PC-6001 artifact-color pair of the composite video.
    composite_phase: u32,
    /// Scaling method of the native texture.
    scaling: ScalingMode,
    /// Whether fast forward is currently active (held).
    fast_forward: bool,
    /// Wall-clock instant of the last fast-forward emulation step, used to pace
    /// emulation at a fixed multiple of real time.
    last_emulation_tick: Instant,
    /// The reason the session ends, once one is known.
    exit: Option<SessionExit>,
    /// Whether the media of the machine were flushed.
    media_flushed: bool,
    /// The failed writes of the flushes before a media swap, an eject and a
    /// hard reset. The flush at the end of the session reports them too.
    earlier_flush_errors: Vec<FlushError>,
    /// The pending write that cancelled the last disk change.
    cancelled_flush: Option<FlushError>,
    /// The messages of the pending writes that the running disk change
    /// discards. A disk change without a discard has none.
    discarded_writes: Option<Vec<String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.media_flushed {
            let _ = self.flush_media();
        }
    }
}

/// Runs one flush of the machine and logs its error or its panic. A panic
/// becomes an error of the flush.
fn flush_guarded(
    what: &str,
    flush: impl FnOnce() -> result::Result<(), FlushError>,
) -> result::Result<(), FlushError> {
    let result = catch_panic(flush).unwrap_or_else(|message| {
        Err(FlushError::new(format!(
            "the flush of the {what} panicked: {message}"
        )))
    });
    if let Err(error) = &result {
        for message in error.messages.iter().chain(&error.pending) {
            error!("Flushing the {what} failed: {message}");
        }
    }
    result
}

/// Writes the printer output, the cartridges, the floppy disks and the hard
/// disks of `machine` back. Each flush runs under its own guard. Returns the
/// errors of every flush that failed or panicked.
pub(super) fn flush_machine_media(machine: &mut dyn Machine) -> result::Result<(), FlushError> {
    let printer = flush_guarded("printer", || machine.flush_printer());
    let cartridges = flush_guarded("cartridges", || machine.flush_cartridges());
    let floppies = flush_guarded("floppy disks", || machine.flush_floppies());
    let hard_disks = flush_guarded("hard disks", || machine.flush_hdds());
    FlushError::combine([printer, cartridges, floppies, hard_disks])
}

impl Session {
    /// Creates the machine of `config` and inserts the first image of every
    /// drive. `backend` decides whether the CRT effect is available.
    pub(crate) fn new(
        config: EmulatorConfig,
        key_overrides: KeyOverrides,
        backend: Backend,
    ) -> Result<Self> {
        let fdd1_entries: Vec<ImageEntry> =
            config.fdd1.iter().cloned().map(ImageEntry::new).collect();
        let fdd2_entries: Vec<ImageEntry> =
            config.fdd2.iter().cloned().map(ImageEntry::new).collect();
        let cdrom_entries: Vec<ImageEntry> =
            config.cdrom.iter().cloned().map(ImageEntry::new).collect();

        let mut machine = initialize_machine(
            &config,
            audio_engine::SAMPLE_RATE as u32,
            sdl_host_date_time_source(),
        )?;

        if config.enable_extractor {
            machine.install_text_extractor(Box::new(text_extractor::ClipboardExtractor::new()));
            info!("Text extractor enabled (clipboard sink)");
        }

        let mut fdd1_index = None;
        if let Some(entry) = fdd1_entries.first() {
            match insert_floppy_from_path(machine.as_mut(), 0, &entry.path) {
                Ok(desc) => {
                    info!("Inserted FDD1: {desc} from {}", entry.path.display());
                    fdd1_index = Some(0);
                }
                Err(e) => return Err(Error::from(StringError(e))),
            }
        }
        let mut fdd2_index = None;
        if let Some(entry) = fdd2_entries.first() {
            match insert_floppy_from_path(machine.as_mut(), 1, &entry.path) {
                Ok(desc) => {
                    info!("Inserted FDD2: {desc} from {}", entry.path.display());
                    fdd2_index = Some(0);
                }
                Err(e) => return Err(Error::from(StringError(e))),
            }
        }
        let mut cdrom_index = None;
        if let Some(entry) = cdrom_entries.first() {
            match machine.insert_cdrom(&entry.path) {
                Ok(desc) => {
                    info!("Inserted CD-ROM: {desc} from {}", entry.path.display());
                    cdrom_index = Some(0);
                }
                Err(e) => return Err(Error::from(StringError(e))),
            }
        }

        let cpu_hz = machine.cpu_clock_hz();

        Ok(Self {
            machine,
            runtime_snapshot: None,
            cpu_hz,
            cycle_overshoot: 0,
            cycle_fraction: 0.0,
            mouse_dx: 0.0,
            mouse_dy: 0.0,
            mouse_left: false,
            mouse_right: false,
            mouse_middle: false,
            mouse_captured: false,
            selected_joystick: SelectedJoystick::First,
            gamepad_buttons: JoystickState::default(),
            gamepad_axis_x: 0,
            gamepad_axis_y: 0,
            keyboard_joystick: JoystickState::default(),
            key_overrides,
            keyboard_forwarding_state: KeyboardForwardingState::new(),
            fdd1_entries,
            fdd1_index,
            fdd2_entries,
            fdd2_index,
            cdrom_entries,
            cdrom_index,
            overlay: None,
            drive_lights: DriveLights::default(),
            message_latch: MessageLatch::default(),
            crt_enabled: config.crt && backend == Backend::Modern,
            composite_phase: config.pc60_composite_phase,
            scaling: config.scaling,
            fast_forward: false,
            last_emulation_tick: Instant::now(),
            exit: None,
            media_flushed: false,
            earlier_flush_errors: Vec::new(),
            cancelled_flush: None,
            discarded_writes: None,
            config,
        })
    }

    /// Writes the printer output, the cartridges, the floppy disks and the
    /// hard disks of the machine back. Each flush runs under its own guard.
    /// Returns the errors of every flush that failed or panicked, after the
    /// errors of the earlier flushes of the session.
    pub(crate) fn flush_media(&mut self) -> result::Result<(), FlushError> {
        self.media_flushed = true;
        let earlier = std::mem::take(&mut self.earlier_flush_errors);
        let last = flush_machine_media(self.machine.as_mut());
        FlushError::combine(earlier.into_iter().map(Err).chain(std::iter::once(last)))
    }

    /// The display aspect mode of the graphics engine for the game.
    pub(crate) fn display_aspect_mode(&self) -> DisplayAspectMode {
        graphics_display_aspect_mode(self.config.aspect_mode)
    }

    /// Whether the frames of the game need the large native target.
    pub(crate) fn large_native_target(&self) -> bool {
        wants_large_native_target(&self.config)
    }

    /// The aspect mode of the game.
    pub(crate) fn aspect_mode(&self) -> AspectMode {
        self.config.aspect_mode
    }

    /// The window mode of the game.
    pub(crate) fn window_mode(&self) -> WindowMode {
        self.config.window_mode
    }

    /// Whether the configuration asks for the CRT effect.
    pub(crate) fn crt_requested(&self) -> bool {
        self.config.crt
    }

    /// Whether the CRT effect is enabled.
    pub(crate) fn crt_enabled(&self) -> bool {
        self.crt_enabled
    }

    /// The scaling method of the native texture.
    pub(crate) fn scaling(&self) -> ScalingMode {
        self.scaling
    }

    /// Whether an overlay is open.
    pub(crate) fn overlay_open(&self) -> bool {
        self.overlay.is_some()
    }

    /// The reason the session ends, once one is known.
    pub(crate) fn exit(&self) -> Option<&SessionExit> {
        self.exit.as_ref()
    }

    /// Ends the session with `exit` unless it already has a reason.
    fn request_exit(&mut self, exit: SessionExit) {
        if self.exit.is_none() {
            self.exit = Some(exit);
        }
    }

    /// Whether emulator code of this session panicked.
    fn panicked(&self) -> bool {
        matches!(self.exit, Some(SessionExit::Panic { .. }))
    }

    /// Ends the session after a panic with `message`.
    pub(crate) fn record_panic(&mut self, message: String) {
        error!("The emulation stopped after a panic: {message}");
        self.exit = Some(SessionExit::Panic { message });
    }

    /// Runs `call` on the session and catches a panic of it. A panic ends the
    /// session. After a panic no further call runs and the result is `None`.
    /// The session state after a panic is never used for emulation again.
    /// The only machine calls after it are the flushes of the teardown.
    pub(crate) fn guarded<R>(&mut self, call: impl FnOnce(&mut Self) -> R) -> Option<R> {
        if self.panicked() {
            return None;
        }
        match catch_panic(|| call(self)) {
            Ok(result) => Some(result),
            Err(message) => {
                self.record_panic(message);
                None
            }
        }
    }

    /// Runs the pending passes of the open overlay, the gamepad key repeat
    /// and the edge repeat of a text drag of the GUI. The passes run until the
    /// GUI settles, so the next frame shows the settled overlay.
    pub(crate) fn update_overlay(&mut self, host: &mut Host) {
        if self.overlay.is_none() {
            return;
        }
        let repeat = host
            .gui
            .as_mut()
            .and_then(|gui| gui.gamepad.poll(Instant::now()));
        if let Some(gui_event) = repeat {
            self.handle_gui_event(gui_event, host);
        }
        if let Some(gui) = host.gui.as_mut() {
            gui.poll_edge_repeat(Instant::now());
        }
        run_pending_passes(|| {
            let due = self.overlay.is_some() && host.gui.as_ref().is_some_and(|gui| gui.pending());
            if due {
                self.overlay_pass(host);
            }
            due
        });
    }

    /// Stops fast forward when the window loses the focus.
    pub(crate) fn focus_lost(&mut self, host: &mut Host) {
        self.set_fast_forward(false, host);
    }

    /// Releases the gamepad state after the gamepad disconnected.
    pub(crate) fn gamepad_disconnected(&mut self, host: &Host) {
        self.gamepad_buttons = JoystickState::default();
        self.gamepad_axis_x = 0;
        self.gamepad_axis_y = 0;
        self.update_joystick(host);
    }

    /// Recomputes the effective joystick state and pushes it to the selected
    /// joystick of the machine.
    fn update_joystick(&mut self, host: &Host) {
        self.drive_joystick(host.gamepad.is_some());
    }

    /// Pushes the joystick state to the selected joystick of the machine and
    /// disconnects the other joystick. A connected gamepad takes precedence
    /// over the keyboard fallback.
    fn drive_joystick(&mut self, gamepad_connected: bool) {
        let state = if gamepad_connected {
            let mut state = self.gamepad_buttons;
            state.left |= self.gamepad_axis_x <= -GAMEPAD_AXIS_DEADZONE;
            state.right |= self.gamepad_axis_x >= GAMEPAD_AXIS_DEADZONE;
            state.up |= self.gamepad_axis_y <= -GAMEPAD_AXIS_DEADZONE;
            state.down |= self.gamepad_axis_y >= GAMEPAD_AXIS_DEADZONE;
            state
        } else {
            self.keyboard_joystick
        };
        let axes = gamepad_connected.then_some((self.gamepad_axis_x, self.gamepad_axis_y));
        self.machine
            .disconnect_joystick(self.selected_joystick.other().index());
        let index = self.selected_joystick.index();
        self.machine.set_joystick(index, state);
        self.machine.set_joystick_axes(index, axes);
    }

    /// Switches between joystick 1 and joystick 2. A captured mouse is released
    /// when joystick 2 takes its port.
    fn toggle_joystick(&mut self, host: &Host) {
        self.select_other_joystick(host.gamepad.is_some());
        if self.mouse_captured && self.joystick_occupies_mouse_port() {
            self.set_mouse_capture(false, host);
        }
    }

    /// Selects the other joystick and pushes the joystick state to it.
    fn select_other_joystick(&mut self, gamepad_connected: bool) {
        self.selected_joystick = self.selected_joystick.other();
        self.drive_joystick(gamepad_connected);
        info!("Joystick {} selected", self.selected_joystick.number());
        self.show_message(HotkeyMessage::Joystick(self.selected_joystick));
    }

    /// Whether joystick 2 is selected and uses the port of the mouse.
    fn joystick_occupies_mouse_port(&self) -> bool {
        self.selected_joystick == SelectedJoystick::Second
            && self.machine.startup_capabilities().mouse_shares_joystick_2
    }

    /// Toggles mouse capture. The mouse stays released while joystick 2
    /// occupies its port.
    fn toggle_mouse_capture(&mut self, host: &Host) {
        if let Some(captured) = self.next_mouse_capture()
            && self.set_mouse_capture(captured, host)
        {
            self.show_message(HotkeyMessage::MouseCapture(captured));
        }
    }

    /// Whether the next toggle captures the mouse. While joystick 2 occupies the port of the
    /// mouse, the result is `None` and a message reports the blocked mouse.
    fn next_mouse_capture(&mut self) -> Option<bool> {
        if self.joystick_occupies_mouse_port() {
            info!("The mouse is disabled while joystick 2 uses its port");
            self.show_message(HotkeyMessage::MouseBlocked);
            return None;
        }
        Some(!self.mouse_captured)
    }

    /// Switches mouse capture (relative mouse mode) on the window on or off. Returns whether the
    /// window took the change.
    fn set_mouse_capture(&mut self, desired: bool, host: &Host) -> bool {
        if let Err(error) = host.window.set_relative_mouse_mode(desired) {
            warn!("Failed to set relative mouse mode: {error}");
            return false;
        }

        self.mouse_captured = desired;

        if !self.mouse_captured {
            self.release_mouse_buttons();
        }

        info!(
            "Mouse {}",
            if self.mouse_captured {
                "captured"
            } else {
                "released"
            }
        );
        true
    }

    /// Releases the held mouse buttons of the machine and drops the pending
    /// mouse movement.
    fn release_mouse_buttons(&mut self) {
        self.mouse_left = false;
        self.mouse_right = false;
        self.mouse_middle = false;
        self.machine.set_mouse_buttons(false, false, false);
        self.mouse_dx = 0.0;
        self.mouse_dy = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use common::{JoystickState, StartupCapabilities};

    use super::{
        SelectedJoystick, SessionExit,
        hotkey_message::HotkeyMessage,
        test_support::{CallLog, FakeMachine, fake_machine, session_with},
    };

    #[test]
    fn the_selected_joystick_gets_the_input_and_the_other_one_is_disconnected() {
        let machine = fake_machine(&CallLog::default());
        let joysticks = Rc::clone(&machine.joysticks);
        let mut session = session_with(machine);
        let left = JoystickState {
            left: true,
            ..JoystickState::default()
        };
        session.keyboard_joystick = left;
        session.gamepad_axis_x = i16::MAX;

        session.drive_joystick(false);
        assert_eq!(joysticks.get(), [Some((left, None)), None]);

        session.select_other_joystick(false);
        assert_eq!(joysticks.get(), [None, Some((left, None))]);
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::Joystick(SelectedJoystick::Second))
        );

        let right = JoystickState {
            right: true,
            ..JoystickState::default()
        };
        session.drive_joystick(true);
        assert_eq!(joysticks.get(), [None, Some((right, Some((i16::MAX, 0))))]);

        session.select_other_joystick(true);
        assert_eq!(joysticks.get(), [Some((right, Some((i16::MAX, 0)))), None]);
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::Joystick(SelectedJoystick::First))
        );
    }

    #[test]
    fn joystick_2_blocks_the_mouse_only_when_they_share_a_port() {
        for shared in [false, true] {
            let mut session = session_with(FakeMachine {
                capabilities: StartupCapabilities {
                    mouse: true,
                    joystick_ports: 2,
                    mouse_shares_joystick_2: shared,
                    ..StartupCapabilities::default()
                },
                ..fake_machine(&CallLog::default())
            });
            assert_eq!(session.next_mouse_capture(), Some(true));
            session.selected_joystick = SelectedJoystick::Second;
            assert_eq!(session.next_mouse_capture(), (!shared).then_some(true));
            assert_eq!(
                session.last_message(),
                shared.then_some(HotkeyMessage::MouseBlocked)
            );
        }
    }

    #[test]
    fn a_panic_ends_the_session_and_skips_later_calls() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));

        assert_eq!(session.guarded(|_| 3), Some(3));
        assert_eq!(session.exit(), None);

        let result: Option<()> = session.guarded(|_| panic!("opcode 0x0F is broken"));
        assert_eq!(result, None);
        assert_eq!(
            session.exit(),
            Some(&SessionExit::Panic {
                message: "opcode 0x0F is broken".to_owned()
            })
        );

        let mut ran = false;
        assert_eq!(session.guarded(|_| ran = true), None);
        assert!(!ran);
    }

    #[test]
    fn a_panic_replaces_an_earlier_exit_reason() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        session.request_exit(SessionExit::UserExit);
        session.request_exit(SessionExit::GuestShutdown);
        assert_eq!(session.exit(), Some(&SessionExit::UserExit));

        let _: Option<()> = session.guarded(|_| panic!("late panic"));
        assert_eq!(
            session.exit(),
            Some(&SessionExit::Panic {
                message: "late panic".to_owned()
            })
        );
    }

    #[test]
    fn dropping_the_session_flushes_every_medium_once() {
        let log = CallLog::default();
        drop(session_with(fake_machine(&log)));
        assert_eq!(
            *log.borrow(),
            ["printer", "cartridges", "floppies", "hard disks"]
        );
    }

    #[test]
    fn a_session_after_a_panic_still_flushes_every_medium() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        let _: Option<()> = session.guarded(|_| panic!("core halted"));
        assert!(session.panicked());
        drop(session);
        assert_eq!(
            *log.borrow(),
            ["printer", "cartridges", "floppies", "hard disks"]
        );
    }

    #[test]
    fn a_panicking_flush_does_not_stop_the_other_flushes() {
        let log = CallLog::default();
        let machine = FakeMachine {
            panic_on_floppy_flush: true,
            ..fake_machine(&log)
        };
        let mut session = session_with(machine);
        let error = session
            .flush_media()
            .expect_err("the floppy flush panicked");
        assert_eq!(
            error.messages,
            ["the flush of the floppy disks panicked: the floppy image is gone"]
        );
        drop(session);
        assert_eq!(
            *log.borrow(),
            ["printer", "cartridges", "floppies", "hard disks"]
        );
    }

    /// Verifies that a failed write of a medium reaches the result of the flush.
    #[test]
    fn a_failed_write_reaches_the_flush_result() {
        let log = CallLog::default();
        let machine = FakeMachine {
            hard_disk_flush_error: Some("hard disk image /games/a.hdi could not be written"),
            ..fake_machine(&log)
        };
        let mut session = session_with(machine);
        let error = session
            .flush_media()
            .expect_err("the hard disk flush failed");
        assert_eq!(
            error.messages,
            ["hard disk image /games/a.hdi could not be written"]
        );
    }

    /// Verifies that a failed write before an eject reaches the flush at the end of the session.
    #[test]
    fn a_failed_write_before_an_eject_reaches_the_end_of_the_session() {
        let log = CallLog::default();
        let machine = FakeMachine {
            floppy_flush_error: Some("floppy image /games/b.d88 could not be written"),
            ..fake_machine(&log)
        };
        let mut session = session_with(machine);
        assert_eq!(session.eject_floppy(0), Ok(()));
        let error = session.flush_media().expect_err("the writes failed");
        assert_eq!(
            error.messages,
            ["floppy image /games/b.d88 could not be written"]
        );
    }

    /// Verifies that three swaps with one unwritable image in another drive report it once.
    #[test]
    fn repeated_swaps_report_an_unwritable_image_once() {
        let log = CallLog::default();
        let machine = FakeMachine {
            floppy_flush_error: Some("floppy image /games/b.d88 could not be written"),
            ..fake_machine(&log)
        };
        let mut session = session_with(machine);
        for _ in 0..3 {
            assert_eq!(session.eject_floppy(0), Ok(()));
        }
        assert_eq!(
            log.borrow()
                .iter()
                .filter(|call| **call == "floppies")
                .count(),
            3
        );
        let error = session.flush_media().expect_err("the writes failed");
        assert_eq!(
            error.messages,
            ["floppy image /games/b.d88 could not be written"]
        );
    }

    /// Verifies that the drop of a flushed session flushes nothing again.
    #[test]
    fn an_explicit_flush_replaces_the_flush_of_the_drop() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        assert_eq!(session.flush_media(), Ok(()));
        drop(session);
        assert_eq!(
            *log.borrow(),
            ["printer", "cartridges", "floppies", "hard disks"]
        );
    }
}
