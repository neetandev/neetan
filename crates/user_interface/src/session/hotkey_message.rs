//! The message of a hotkey over the running game: its result in the language of the user.

mod scene;

use std::{
    fmt,
    time::{Duration, Instant},
};

use common::LineDoubling;
use i18n::Catalog;

use super::{SelectedJoystick, Session, game_scene::fading_intensity};
use crate::{
    config::ScalingMode,
    texts::{CatalogText, hotkey_message},
};

/// The time a message stays fully visible.
const HOLD: Duration = Duration::from_millis(1500);

/// The time a message fades out after the hold.
const FADE: Duration = Duration::from_millis(300);

/// The result of a hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HotkeyMessage {
    /// Whether the CRT effect is on.
    CrtEffect(bool),
    /// The scaling method of the native texture.
    Scaling(ScalingMode),
    /// The composite artifact phase.
    CompositePhase(u32),
    /// The line doubling mode.
    LineDoubling(LineDoubling),
    /// Whether the window captures the mouse.
    MouseCapture(bool),
    /// Joystick 2 uses the port of the mouse and blocks the mouse capture.
    MouseBlocked,
    /// The selected joystick.
    Joystick(SelectedJoystick),
    /// The hard reset created the machine again.
    HardResetComplete,
    /// The hard reset could not create the machine.
    HardResetFailed,
    /// The quick save holds the state of the machine.
    QuickSaveCreated,
    /// The machine did not give its state to the quick save.
    QuickSaveFailed,
    /// The machine has the state of the quick save.
    QuickSaveLoaded,
    /// The machine did not take the state of the quick save.
    QuickLoadFailed,
    /// No quick save exists for the quick load.
    QuickSaveMissing,
    /// The hotkey has no function on the machine or the backend.
    ShortcutUnavailable,
}

impl CatalogText for HotkeyMessage {
    /// Writes the message through the keys of the section `[hotkey-message]`.
    fn write_text(&self, catalog: &Catalog, out: &mut dyn fmt::Write) -> fmt::Result {
        let key = match self {
            Self::CrtEffect(true) => hotkey_message::CRT_ON,
            Self::CrtEffect(false) => hotkey_message::CRT_OFF,
            Self::Scaling(method) => return catalog.write(out, hotkey_message::scaling(method)),
            Self::CompositePhase(phase) => {
                return catalog.write(out, hotkey_message::composite_phase(phase));
            }
            Self::LineDoubling(LineDoubling::Auto) => hotkey_message::LINE_DOUBLING_AUTO,
            Self::LineDoubling(LineDoubling::On) => hotkey_message::LINE_DOUBLING_ON,
            Self::LineDoubling(LineDoubling::Off) => hotkey_message::LINE_DOUBLING_OFF,
            Self::MouseCapture(true) => hotkey_message::MOUSE_CAPTURED,
            Self::MouseCapture(false) => hotkey_message::MOUSE_RELEASED,
            Self::MouseBlocked => hotkey_message::MOUSE_BLOCKED,
            Self::Joystick(joystick) => {
                return catalog.write(out, hotkey_message::joystick(&joystick.number()));
            }
            Self::HardResetComplete => hotkey_message::HARD_RESET_COMPLETE,
            Self::HardResetFailed => hotkey_message::HARD_RESET_FAILED,
            Self::QuickSaveCreated => hotkey_message::QUICK_SAVE_CREATED,
            Self::QuickSaveFailed => hotkey_message::QUICK_SAVE_FAILED,
            Self::QuickSaveLoaded => hotkey_message::QUICK_SAVE_LOADED,
            Self::QuickLoadFailed => hotkey_message::QUICK_LOAD_FAILED,
            Self::QuickSaveMissing => hotkey_message::QUICK_SAVE_MISSING,
            Self::ShortcutUnavailable => hotkey_message::SHORTCUT_UNAVAILABLE,
        };
        out.write_str(catalog.text(key))
    }
}

/// A message with its intensity in one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VisibleMessage {
    /// The message.
    message: HotkeyMessage,
    /// The intensity above 0 and up to 1 (fully visible).
    intensity: f32,
}

/// The last message and the host time of its start.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MessageLatch {
    /// The message and its start, `None` before the first message.
    last: Option<(HotkeyMessage, Instant)>,
}

impl MessageLatch {
    /// Replaces the message with `message`, which starts at `now`.
    fn record(&mut self, message: HotkeyMessage, now: Instant) {
        self.last = Some((message, now));
    }

    /// The message at `now`, or `None` after its fade.
    fn visible(&self, now: Instant) -> Option<VisibleMessage> {
        let (message, start) = self.last?;
        let intensity = fading_intensity(now.saturating_duration_since(start), HOLD, FADE);
        (intensity > 0.0).then_some(VisibleMessage { message, intensity })
    }
}

impl Session {
    /// Shows `message` from now on in place of the last message.
    pub(super) fn show_message(&mut self, message: HotkeyMessage) {
        self.message_latch.record(message, Instant::now());
    }

    /// Shows that the hotkey has no function. An open overlay suppresses the message, which would
    /// otherwise appear after a quick close of the overlay.
    pub(super) fn show_unavailable_shortcut(&mut self) {
        if self.overlay.is_none() {
            self.show_message(HotkeyMessage::ShortcutUnavailable);
        }
    }

    /// The message of the last hotkey at `now`. An open overlay hides it.
    pub(crate) fn hotkey_message(&self, now: Instant) -> Option<VisibleMessage> {
        if self.overlay.is_some() {
            return None;
        }
        self.message_latch.visible(now)
    }
}

#[cfg(test)]
impl VisibleMessage {
    /// A fully visible message with a scaling method.
    pub(super) const SCALING: Self = Self {
        message: HotkeyMessage::Scaling(ScalingMode::Bilinear),
        intensity: 1.0,
    };
}

#[cfg(test)]
impl Session {
    /// The last message, visible or not.
    pub(super) fn last_message(&self) -> Option<HotkeyMessage> {
        self.message_latch.last.map(|(message, _)| message)
    }
}

/// Every message of the hotkeys.
#[cfg(test)]
const ALL_MESSAGES: [HotkeyMessage; 25] = [
    HotkeyMessage::CrtEffect(true),
    HotkeyMessage::CrtEffect(false),
    HotkeyMessage::Scaling(ScalingMode::Nearest),
    HotkeyMessage::Scaling(ScalingMode::Bilinear),
    HotkeyMessage::Scaling(ScalingMode::Pixelart),
    HotkeyMessage::CompositePhase(0),
    HotkeyMessage::CompositePhase(1),
    HotkeyMessage::CompositePhase(2),
    HotkeyMessage::CompositePhase(3),
    HotkeyMessage::LineDoubling(LineDoubling::Auto),
    HotkeyMessage::LineDoubling(LineDoubling::On),
    HotkeyMessage::LineDoubling(LineDoubling::Off),
    HotkeyMessage::MouseCapture(true),
    HotkeyMessage::MouseCapture(false),
    HotkeyMessage::MouseBlocked,
    HotkeyMessage::Joystick(SelectedJoystick::First),
    HotkeyMessage::Joystick(SelectedJoystick::Second),
    HotkeyMessage::HardResetComplete,
    HotkeyMessage::HardResetFailed,
    HotkeyMessage::QuickSaveCreated,
    HotkeyMessage::QuickSaveFailed,
    HotkeyMessage::QuickSaveLoaded,
    HotkeyMessage::QuickLoadFailed,
    HotkeyMessage::QuickSaveMissing,
    HotkeyMessage::ShortcutUnavailable,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        help_overlay::HelpOverlay,
        hotkeys::HotkeyList,
        session::{
            overlay::SessionOverlay,
            test_support::{CallLog, fake_machine, session_with},
        },
        texts::{english, in_catalog, repository::german},
    };

    /// A message for the time tests.
    const MESSAGE: HotkeyMessage = HotkeyMessage::CrtEffect(true);

    /// The intensity of the message of `latch` at `now`, or 0 without a message.
    fn intensity(latch: &MessageLatch, now: Instant) -> f32 {
        latch.visible(now).map_or(0.0, |visible| visible.intensity)
    }

    #[test]
    fn a_message_holds_then_fades_out() {
        let start = Instant::now();
        let mut latch = MessageLatch::default();
        assert_eq!(latch.visible(start), None);
        latch.record(MESSAGE, start);
        assert_eq!(intensity(&latch, start), 1.0);
        assert_eq!(intensity(&latch, start + Duration::from_millis(1500)), 1.0);
        let half = intensity(&latch, start + Duration::from_millis(1650));
        assert!((half - 0.5).abs() < 1e-3, "{half}");
        assert!(intensity(&latch, start + Duration::from_millis(1799)) > 0.0);
        assert_eq!(latch.visible(start + Duration::from_millis(1800)), None);
    }

    #[test]
    fn a_new_message_replaces_the_last_one_and_restarts_the_time() {
        let start = Instant::now();
        let mut latch = MessageLatch::default();
        latch.record(MESSAGE, start);
        let second = HotkeyMessage::CompositePhase(2);
        let restart = start + Duration::from_millis(1700);
        latch.record(second, restart);
        assert_eq!(
            latch.visible(restart + HOLD),
            Some(VisibleMessage {
                message: second,
                intensity: 1.0,
            })
        );
        assert_eq!(latch.visible(restart + HOLD + FADE), None);
    }

    #[test]
    fn an_open_overlay_hides_the_message() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        assert_eq!(session.hotkey_message(Instant::now()), None);
        session.show_message(MESSAGE);
        let now = Instant::now();
        assert_eq!(
            session.hotkey_message(now).map(|visible| visible.message),
            Some(MESSAGE)
        );
        session.overlay = Some(SessionOverlay::Help(Box::new(HelpOverlay::new(
            HotkeyList::new(),
        ))));
        assert_eq!(session.hotkey_message(now), None);
    }

    #[test]
    fn an_open_overlay_suppresses_the_unavailable_shortcut() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        session.overlay = Some(SessionOverlay::Help(Box::new(HelpOverlay::new(
            HotkeyList::new(),
        ))));
        session.show_unavailable_shortcut();
        assert_eq!(session.last_message(), None);
        session.overlay = None;
        session.show_unavailable_shortcut();
        assert_eq!(
            session.last_message(),
            Some(HotkeyMessage::ShortcutUnavailable)
        );
    }

    #[test]
    fn every_message_names_the_result_of_the_hotkey() {
        let texts = |catalog| ALL_MESSAGES.map(|message| in_catalog(catalog, &message).to_string());
        assert_eq!(
            texts(english()),
            [
                "CRT effect: on",
                "CRT effect: off",
                "Scaling: nearest",
                "Scaling: bilinear",
                "Scaling: pixelart",
                "Composite phase: 0",
                "Composite phase: 1",
                "Composite phase: 2",
                "Composite phase: 3",
                "Line doubling: auto",
                "Line doubling: on",
                "Line doubling: off",
                "Mouse: captured",
                "Mouse: released",
                "Mouse: blocked by joystick 2",
                "Joystick: 1",
                "Joystick: 2",
                "Hard reset complete",
                "Hard reset failed",
                "Quick save created",
                "Quick save failed",
                "Quick save loaded",
                "Quick load failed",
                "No quick save exists",
                "Shortcut not available",
            ]
        );
        assert_eq!(texts(german())[9], "Zeilenverdopplung: automatisch");
    }
}
