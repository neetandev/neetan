//! Logical input: key presses, text entry, joystick, and mouse control.

use common::{HostKey, RunOutcome, RunTarget};

use super::{AutomationSession, INPUT_DRAIN_INTERVAL_TICKS, OpError, TrackedControls};
use crate::input::{
    KeyboardLayout, MouseButton, apply_joystick_control, char_to_stroke, is_text_character,
};

impl AutomationSession {
    /// Presses a host key and records it as held.
    pub fn key_down(&mut self, key: HostKey) -> Result<(), OpError> {
        let active = self.active.as_mut().ok_or(OpError::NoMachine)?;
        let machine = &mut active.machine;
        if !machine.supports_host_key(key) {
            return Err(OpError::Unsupported(format!(
                "key {key:?} is not supported by this machine"
            )));
        }
        machine.push_host_key(key, true);
        active.tracked.keys_down.insert(key);
        Ok(())
    }

    /// Releases a host key.
    pub fn key_up(&mut self, key: HostKey) -> Result<(), OpError> {
        let active = self.active.as_mut().ok_or(OpError::NoMachine)?;
        let machine = &mut active.machine;
        if !machine.supports_host_key(key) {
            return Err(OpError::Unsupported(format!(
                "key {key:?} is not supported by this machine"
            )));
        }
        machine.push_host_key(key, false);
        active.tracked.keys_down.remove(&key);
        Ok(())
    }

    /// Holds a key across `frames` presentations, then always releases it.
    pub fn key_tap(
        &mut self,
        key: HostKey,
        frames: u64,
        max_ticks: u64,
    ) -> Result<RunOutcome, OpError> {
        self.key_down(key)?;
        let outcome = self
            .run(
                RunTarget::Frames(frames),
                max_ticks,
                INPUT_DRAIN_INTERVAL_TICKS,
            )
            .map_err(OpError::from_run);
        let _ = self.key_up(key);
        outcome
    }

    /// Types a run of text, validating every character before injecting any.
    ///
    /// Each character is typed with the key and shift state of the keyboard
    /// layout of the active machine. A shifted character holds the Shift key
    /// of the machine while its key is pressed.
    pub fn type_text(
        &mut self,
        text: &str,
        spacing_frames: u64,
        max_ticks_per_char: u64,
    ) -> Result<(), OpError> {
        let machine = &self.active.as_ref().ok_or(OpError::NoMachine)?.machine;
        let layout = KeyboardLayout::for_target(machine.automation_descriptor().target)
            .ok_or_else(|| OpError::Unsupported("this machine has no text layout".to_owned()))?;
        let has_shift_key = machine.supports_host_key(HostKey::LeftShift);
        let mut strokes = Vec::new();
        for character in text.chars() {
            if !is_text_character(character) {
                return Err(OpError::Argument(format!(
                    "character {character:?} is not in the supported set"
                )));
            }
            let stroke = char_to_stroke(layout, character)
                .filter(|stroke| machine.supports_host_key(stroke.key))
                .ok_or_else(|| {
                    OpError::Unsupported(format!(
                        "character {character:?} cannot be typed on the keyboard of this machine"
                    ))
                })?;
            strokes.push(stroke);
        }
        for stroke in strokes {
            let press_shift = stroke.shift && has_shift_key;
            if press_shift {
                self.key_down(HostKey::LeftShift)?;
            }
            self.key_down(stroke.key)?;
            let _ = self.run(
                RunTarget::Frames(spacing_frames),
                max_ticks_per_char,
                INPUT_DRAIN_INTERVAL_TICKS,
            );
            self.key_up(stroke.key)?;
            if press_shift {
                self.key_up(HostKey::LeftShift)?;
            }
        }
        Ok(())
    }

    /// Sets a joystick control on the port at `index`.
    pub fn joystick_set(
        &mut self,
        index: usize,
        control: &str,
        pressed: bool,
    ) -> Result<(), OpError> {
        if self.active.is_none() {
            return Err(OpError::NoMachine);
        }
        let ports = self
            .input_capabilities()
            .map_or(0, |input| input.joystick_ports);
        if index >= ports as usize {
            return Err(OpError::Unsupported(format!(
                "joystick port {index} is not available"
            )));
        }
        let active = self.active.as_mut().expect("machine present");
        let mut state = active
            .tracked
            .joysticks
            .get(&index)
            .copied()
            .unwrap_or_default();
        if !apply_joystick_control(&mut state, control, pressed) {
            return Err(OpError::Unsupported(format!(
                "unknown joystick control {control:?}"
            )));
        }
        active.tracked.joysticks.insert(index, state);
        active.machine.set_joystick(index, state);
        Ok(())
    }

    /// Releases every control on the joystick port at `index` and disconnects
    /// the joystick.
    pub fn joystick_clear(&mut self, index: usize) -> Result<(), OpError> {
        if self.active.is_none() {
            return Err(OpError::NoMachine);
        }
        let ports = self
            .input_capabilities()
            .map_or(0, |input| input.joystick_ports);
        if index >= ports as usize {
            return Err(OpError::Unsupported(format!(
                "joystick port {index} is not available"
            )));
        }
        let active = self.active.as_mut().expect("machine present");
        active.tracked.joysticks.remove(&index);
        active.machine.disconnect_joystick(index);
        Ok(())
    }

    /// Accumulates a relative mouse movement.
    pub fn mouse_move(&mut self, delta_x: i128, delta_y: i128) -> Result<(), OpError> {
        if self.active.is_none() {
            return Err(OpError::NoMachine);
        }
        if self
            .input_capabilities()
            .map_or(0, |input| input.mouse_buttons)
            == 0
        {
            return Err(OpError::Unsupported("this machine has no mouse".to_owned()));
        }
        let delta_x = i16::try_from(delta_x).map_err(|_| OpError::Range)?;
        let delta_y = i16::try_from(delta_y).map_err(|_| OpError::Range)?;
        self.active
            .as_mut()
            .expect("machine present")
            .machine
            .push_mouse_delta(delta_x, delta_y);
        Ok(())
    }

    /// Sets a mouse button state.
    pub fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), OpError> {
        if self.active.is_none() {
            return Err(OpError::NoMachine);
        }
        if self
            .input_capabilities()
            .map_or(0, |input| input.mouse_buttons)
            == 0
        {
            return Err(OpError::Unsupported("this machine has no mouse".to_owned()));
        }
        let active = self.active.as_mut().expect("machine present");
        match button {
            MouseButton::Left => active.tracked.mouse_buttons.0 = pressed,
            MouseButton::Right => active.tracked.mouse_buttons.1 = pressed,
            MouseButton::Middle => active.tracked.mouse_buttons.2 = pressed,
        }
        let (left, right, middle) = active.tracked.mouse_buttons;
        active.machine.set_mouse_buttons(left, right, middle);
        Ok(())
    }

    /// Presses every tracked key, joystick control, and mouse button on the
    /// active machine. A machine reconstructed while controls are held sees
    /// them held from its first tick.
    pub(super) fn press_tracked_controls(&mut self) {
        if let Some(active) = self.active.as_mut() {
            for key in &active.tracked.keys_down {
                active.machine.push_host_key(*key, true);
            }
            for (index, state) in &active.tracked.joysticks {
                active.machine.set_joystick(*index, *state);
            }
            let (left, right, middle) = active.tracked.mouse_buttons;
            active.machine.set_mouse_buttons(left, right, middle);
        }
    }

    /// Releases every tracked key, every joystick of the machine, and the mouse
    /// buttons. A restored machine state can hold a joystick that is not
    /// tracked.
    pub fn release_all_controls(&mut self) {
        let ports = self
            .input_capabilities()
            .map_or(0, |input| input.joystick_ports);
        if let Some(active) = self.active.as_mut() {
            for key in active.tracked.keys_down.iter().rev() {
                let machine = &mut active.machine;
                machine.push_host_key(*key, false);
            }
            for index in 0..usize::from(ports) {
                active.machine.disconnect_joystick(index);
            }
            active.machine.set_mouse_buttons(false, false, false);
            active.tracked = TrackedControls::default();
        }
    }
}

#[cfg(all(test, feature = "towns"))]
mod tests {
    use std::{path::PathBuf, sync::mpsc};

    use common::{
        CpuMode,
        tracing::{ApplicationTraceSink, TraceLimits},
    };

    use super::*;
    use crate::{config::CommonConfig, watchdog::CancelHandle};

    const SAMPLE_RATE: u32 = 48_000;

    /// Creates a session with an FM Towns on the built-in ROMs. The mouse and
    /// joystick 2 share a port on this machine.
    fn towns_session() -> AutomationSession {
        let (events, _receiver) = mpsc::channel();
        let common = CommonConfig::with_defaults();
        let guest_clock = common.guest_clock();
        let mut session = AutomationSession::new(
            events,
            CancelHandle::new(),
            common,
            guest_clock,
            SAMPLE_RATE,
            PathBuf::new(),
            PathBuf::new(),
        );
        let model = machine_towns::TownsModel::FmTowns;
        let (trace_sink, _) = ApplicationTraceSink::new(TraceLimits::default());
        let bus = machine_towns::TownsBus::new_with_trace_sink(
            model,
            CpuMode::High,
            machine_towns::LoadedRoms::builtin_hle_set(model),
            SAMPLE_RATE,
            trace_sink,
        );
        session.install_machine(machine_towns::build_automated_machine(
            model,
            bus,
            machine_towns::TownsBootDevice::Auto,
            machine_towns::TownsPadType::default(),
            false,
        ));
        session
    }

    /// Returns the encoded state of the machine of `session`.
    fn machine_state(session: &mut AutomationSession) -> Vec<u8> {
        let active = session.active.as_mut().expect("machine present");
        let blob = active.machine.capture_state().expect("machine state");
        blob.payload().to_vec()
    }

    /// Verifies that a restore releases the joysticks that the state holds.
    #[test]
    fn a_restore_releases_the_joysticks_of_the_state() {
        let mut session = towns_session();
        let machine_id = session.active.as_ref().expect("machine present").id.token();
        let released = machine_state(&mut session);

        for index in 0..2 {
            session.joystick_set(index, "left", true).expect("control");
        }
        assert_ne!(machine_state(&mut session), released);
        let state_id = session.save_state(machine_id).expect("saved state");
        for index in 0..2 {
            session.joystick_clear(index).expect("cleared joystick");
        }
        assert_eq!(machine_state(&mut session), released);

        session
            .restore_state(machine_id, state_id)
            .expect("restored state");
        assert_eq!(machine_state(&mut session), released);
    }

    /// Verifies that an unknown control leaves the joystick disconnected.
    #[test]
    fn an_unknown_joystick_control_connects_no_joystick() {
        let mut session = towns_session();
        let released = machine_state(&mut session);
        assert!(session.joystick_set(1, "no-such-control", true).is_err());
        session.press_tracked_controls();
        assert_eq!(machine_state(&mut session), released);
    }
}
