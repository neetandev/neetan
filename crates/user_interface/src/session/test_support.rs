//! A fake machine and a session over it for the session tests.

use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    time::Instant,
};

use common::{
    DriveActivity, FlushError, JoystickState, LineDoubling, Machine, MediaBacking, MediaImage,
    StartupCapabilities, temporary::TemporaryFolder,
};
use save_state::{
    MachineStateBlob, MediaManifest, MediaMismatch, ResourceManifest, SaveStateError,
    capture_machine_state,
};

use super::{DriveLights, MessageLatch, SelectedJoystick, Session};
use crate::{
    config::{ScalingMode, test_support::first_model_config},
    input::{KeyOverrides, KeyboardForwardingState},
    media_dialog::ImageEntry,
};

/// The calls a fake machine records.
pub(super) type CallLog = Rc<RefCell<Vec<&'static str>>>;

/// The state and the analog axes of a connected joystick.
pub(super) type ConnectedJoystick = (JoystickState, Option<(i16, i16)>);

/// A machine that records its flushes, its media changes and its line
/// doubling and panics on request.
pub(super) struct FakeMachine {
    /// The recorded calls.
    pub(super) log: CallLog,
    /// The frame of the machine.
    pub(super) framebuffer: Vec<u8>,
    /// Whether flushing the floppy disks panics.
    pub(super) panic_on_floppy_flush: bool,
    /// Whether reading the frame panics.
    pub(super) panic_on_framebuffer: bool,
    /// The error of the flush of the hard disks.
    pub(super) hard_disk_flush_error: Option<&'static str>,
    /// The error of the flush of the floppy disks.
    pub(super) floppy_flush_error: Option<&'static str>,
    /// The pending write of the disk in each floppy drive. An insert and an
    /// eject lose it.
    pub(super) pending_floppies: Rc<Cell<[Option<&'static str>; 2]>>,
    /// Whether the capture and the restore of a state fail.
    pub(super) fails_states: bool,
    /// The media difference that the next restore of a state finds.
    pub(super) media_mismatch: Option<MediaMismatch>,
    /// The drive activity since the last take.
    pub(super) drive_activity: DriveActivity,
    /// Whether each floppy drive holds a disk.
    pub(super) floppies_inserted: [bool; 2],
    /// The names of the inserted floppy and CD-ROM images in insert order.
    pub(super) inserted_names: Vec<String>,
    /// The name of the image that fails to insert.
    pub(super) unreadable_image: Option<&'static str>,
    /// The battery-backed memory.
    pub(super) battery_memory: Option<Vec<u8>>,
    /// The cycles each call of `run_for` adds to its budget.
    pub(super) overshoot_cycles: u64,
    /// The sum of the cycles of all runs, when the test reads it.
    pub(super) ran_cycles: Option<Rc<Cell<u64>>>,
    /// The connected joysticks.
    pub(super) joysticks: Rc<Cell<[Option<ConnectedJoystick>; 2]>>,
    /// The capabilities of the machine.
    pub(super) capabilities: StartupCapabilities,
}

impl FakeMachine {
    /// Records the insert of the image `name`, or fails when the image is
    /// unreadable.
    fn record_insert(&mut self, name: &str) -> Result<(), String> {
        if self.unreadable_image == Some(name) {
            return Err("the image is unreadable".to_owned());
        }
        self.inserted_names.push(name.to_owned());
        Ok(())
    }

    /// Forgets the pending write of the disk in `drive`.
    fn lose_pending_write(&mut self, drive: usize) {
        let mut pending = self.pending_floppies.get();
        if let Some(message) = pending.get_mut(drive) {
            *message = None;
        }
        self.pending_floppies.set(pending);
    }
}

impl Machine for FakeMachine {
    fn capture_state(&mut self) -> Result<MachineStateBlob, SaveStateError> {
        if self.fails_states {
            return Err(SaveStateError::Unsupported);
        }
        Ok(empty_state())
    }

    fn restore_state(&mut self, _blob: &MachineStateBlob) -> Result<(), SaveStateError> {
        if self.fails_states {
            return Err(SaveStateError::Unsupported);
        }
        match self.media_mismatch.take() {
            Some(mismatch) => Err(SaveStateError::MediaMismatch(mismatch)),
            None => Ok(()),
        }
    }

    fn startup_capabilities(&self) -> StartupCapabilities {
        self.capabilities
    }

    fn set_joystick(&mut self, index: usize, state: JoystickState) {
        let mut joysticks = self.joysticks.get();
        joysticks[index] = Some((state, None));
        self.joysticks.set(joysticks);
    }

    fn disconnect_joystick(&mut self, index: usize) {
        let mut joysticks = self.joysticks.get();
        joysticks[index] = None;
        self.joysticks.set(joysticks);
    }

    fn set_joystick_axes(&mut self, index: usize, axes: Option<(i16, i16)>) {
        let mut joysticks = self.joysticks.get();
        if let Some((_, connected_axes)) = &mut joysticks[index] {
            *connected_axes = axes;
        }
        self.joysticks.set(joysticks);
    }

    fn cpu_clock_hz(&self) -> f64 {
        8_000_000.0
    }

    fn run_for(&mut self, budget: u64) -> u64 {
        let ran = budget + self.overshoot_cycles;
        if let Some(ran_cycles) = &self.ran_cycles {
            ran_cycles.set(ran_cycles.get() + ran);
        }
        ran
    }

    fn shutdown_requested(&self) -> bool {
        false
    }

    fn display_framebuffer(&self) -> &[u8] {
        assert!(!self.panic_on_framebuffer, "the frame is unreadable");
        &self.framebuffer
    }

    fn display_dimensions(&self) -> (u32, u32) {
        (2, 1)
    }

    fn push_keyboard_scancode(&mut self, _code: u8) {}

    fn battery_memory(&self) -> Option<&[u8]> {
        self.battery_memory.as_deref()
    }

    fn restore_battery_memory(&mut self, bytes: &[u8]) {
        self.battery_memory = Some(bytes.to_vec());
    }

    fn generate_audio_samples(&mut self, _volume: f32, _output: &mut [f32]) -> usize {
        0
    }

    fn insert_floppy(
        &mut self,
        drive: usize,
        image: MediaImage<'_>,
        _backing: MediaBacking,
    ) -> Result<String, String> {
        self.record_insert(image.name)?;
        if let Some(inserted) = self.floppies_inserted.get_mut(drive) {
            *inserted = true;
        }
        self.lose_pending_write(drive);
        self.log.borrow_mut().push(match drive {
            0 => "insert floppy 0",
            1 => "insert floppy 1",
            _ => "insert floppy of another drive",
        });
        Ok(String::new())
    }

    fn eject_floppy(&mut self, drive: usize) {
        if let Some(inserted) = self.floppies_inserted.get_mut(drive) {
            *inserted = false;
        }
        self.lose_pending_write(drive);
        self.log.borrow_mut().push(match drive {
            0 => "eject floppy 0",
            1 => "eject floppy 1",
            _ => "eject floppy of another drive",
        });
    }

    fn floppy_inserted(&self, drive: usize) -> bool {
        self.floppies_inserted.get(drive).copied().unwrap_or(false)
    }

    fn insert_cdrom(&mut self, path: &Path) -> Result<String, String> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.record_insert(&name)?;
        self.log.borrow_mut().push("insert cdrom");
        Ok(String::new())
    }

    fn eject_cdrom(&mut self) {
        self.log.borrow_mut().push("eject cdrom");
    }

    fn flush_floppies(&mut self) -> Result<(), FlushError> {
        self.log.borrow_mut().push("floppies");
        assert!(!self.panic_on_floppy_flush, "the floppy image is gone");
        FlushError::combine(
            self.floppy_flush_error
                .map(|message| Err(FlushError::new(message)))
                .into_iter()
                .chain(
                    self.pending_floppies
                        .get()
                        .into_iter()
                        .flatten()
                        .map(|message| Err(FlushError::pending(message))),
                ),
        )
    }

    fn flush_hdds(&mut self) -> Result<(), FlushError> {
        self.log.borrow_mut().push("hard disks");
        match self.hard_disk_flush_error {
            Some(message) => Err(FlushError::new(message)),
            None => Ok(()),
        }
    }

    fn flush_cartridges(&mut self) -> Result<(), FlushError> {
        self.log.borrow_mut().push("cartridges");
        Ok(())
    }

    fn flush_printer(&mut self) -> Result<(), FlushError> {
        self.log.borrow_mut().push("printer");
        Ok(())
    }

    fn take_drive_activity(&mut self) -> DriveActivity {
        std::mem::take(&mut self.drive_activity)
    }

    fn set_line_doubling(&mut self, line_doubling: LineDoubling) {
        self.log.borrow_mut().push(match line_doubling {
            LineDoubling::Auto => "line doubling auto",
            LineDoubling::On => "line doubling on",
            LineDoubling::Off => "line doubling off",
        });
    }
}

/// The state of a machine without content.
pub(super) fn empty_state() -> MachineStateBlob {
    capture_machine_state(
        0u8,
        ResourceManifest::new(Vec::new()).expect("an empty resource manifest"),
        MediaManifest::new(Vec::new()).expect("an empty media manifest"),
    )
    .expect("an empty state")
}

/// A session over `machine` without media.
pub(super) fn session_with(machine: FakeMachine) -> Session {
    let config = first_model_config();
    Session {
        machine: Box::new(machine),
        runtime_snapshot: None,
        cpu_hz: 8_000_000.0,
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
        key_overrides: KeyOverrides::new(),
        keyboard_forwarding_state: KeyboardForwardingState::new(),
        fdd1_entries: Vec::new(),
        fdd1_index: None,
        fdd2_entries: Vec::new(),
        fdd2_index: None,
        cdrom_entries: Vec::new(),
        cdrom_index: None,
        overlay: None,
        drive_lights: DriveLights::default(),
        message_latch: MessageLatch::default(),
        crt_enabled: false,
        composite_phase: 0,
        scaling: ScalingMode::Nearest,
        fast_forward: false,
        last_emulation_tick: Instant::now(),
        exit: None,
        media_flushed: false,
        earlier_flush_errors: Vec::new(),
        cancelled_flush: None,
        discarded_writes: None,
        config,
    }
}

/// A fake machine that records into `log`.
pub(super) fn fake_machine(log: &CallLog) -> FakeMachine {
    FakeMachine {
        log: Rc::clone(log),
        framebuffer: vec![0; 8],
        panic_on_floppy_flush: false,
        panic_on_framebuffer: false,
        hard_disk_flush_error: None,
        floppy_flush_error: None,
        pending_floppies: Rc::default(),
        fails_states: false,
        media_mismatch: None,
        drive_activity: DriveActivity::default(),
        floppies_inserted: [false; 2],
        inserted_names: Vec::new(),
        unreadable_image: None,
        battery_memory: None,
        overshoot_cycles: 0,
        ran_cycles: None,
        joysticks: Rc::default(),
        capabilities: StartupCapabilities::default(),
    }
}

/// Writes an empty floppy image for each of `names` into `folder` and returns
/// their entries.
pub(super) fn floppy_entries(folder: &TemporaryFolder, names: [&str; 2]) -> Vec<ImageEntry> {
    names
        .into_iter()
        .map(|name| ImageEntry::new(folder.write_file(name, b"")))
        .collect()
}
