//! The running machine with its clock, its sound and its picture.

mod media;

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use common::{
    HostDateTime, HostDateTimeSource, HostKey, JoystickState, Machine, SharedHostDateTimeSource,
};
use machine_factory::{
    config::{
        AspectMode, EmulatorConfig, GraphicboardType, ScalingMode,
        settings::{LINE_DOUBLING_KEY, find_setting},
    },
    machines::initialize_machine,
};

use self::media::{Media, QuickSave};
use crate::input::{GamepadState, set_joystick_key};

/// The most sound frames between two reads of the machine sound.
const STEP_FRAMES: u32 = 240;

/// The texture size of the machines with a small picture.
const SMALL_TEXTURE: [u32; 2] = [640, 480];

/// The texture size of the machines with a large picture.
const LARGE_TEXTURE: [u32; 2] = [1600, 1024];

/// The values of `SCALE_MODE_*` in `web/shaders/present.slang`.
#[repr(u32)]
enum ScaleMode {
    Nearest = 0,
    Bilinear = 1,
    Pixelart = 2,
    Crt = 3,
    CrtComposite = 4,
}

impl ScaleMode {
    /// The scale mode of `config`. The CRT effect replaces the scaling method.
    fn of(config: &EmulatorConfig) -> Self {
        match config.scaling {
            _ if config.crt && config.target.has_composite_video() => Self::CrtComposite,
            _ if config.crt => Self::Crt,
            ScalingMode::Nearest => Self::Nearest,
            ScalingMode::Bilinear => Self::Bilinear,
            ScalingMode::Pixelart => Self::Pixelart,
        }
    }
}

/// The sound and the picture of the machine after a run. Each
/// field element takes 32 bits on a 32-bit target.
#[repr(C)]
pub(crate) struct FrameOutput {
    /// Whether the machine is still switched on.
    is_running: u32,
    /// The interleaved stereo samples.
    samples: *const f32,
    sample_count: usize,
    /// The packed `R, G, B, A` rows of the picture.
    pixels: *const u8,
    size: [u32; 2],
    texture_size: [u32; 2],
    /// The width and the height of the picture on the screen as a ratio.
    aspect: [u32; 2],
    scale_mode: ScaleMode,
    composite_phase: u32,
    /// The drive types with a data transfer since the last run. Bit 0 is the floppy disk, bit 1
    /// the hard disk and bit 2 the CD-ROM.
    drive_activity: u32,
}

/// A clock with the local time of the player.
struct LocalClock {
    /// The distance of the local time from UTC in seconds.
    time_zone_offset: i32,
}

impl HostDateTimeSource for LocalClock {
    fn now(&self) -> HostDateTime {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        HostDateTime::from_unix_seconds(
            seconds.saturating_add_signed(i64::from(self.time_zone_offset)),
        )
    }
}

/// A machine that runs in steps of sound frames.
pub(crate) struct Emulator {
    pub(crate) machine: Box<dyn Machine>,
    config: EmulatorConfig,
    sample_rate: u32,
    clock: SharedHostDateTimeSource,
    media: Media,
    quick_save: Option<QuickSave>,
    /// CPU cycles of one sound frame.
    cycles_per_frame: f64,
    /// Cycles that the next step still owes. Negative after a run past its budget.
    due_cycles: f64,
    samples: Vec<f32>,
    output: Option<FrameOutput>,
    held_keys: Vec<HostKey>,
    keyboard_joystick: JoystickState,
    gamepad: Option<GamepadState>,
    /// The joystick that the gamepad or the keyboard drives: 0 or 1.
    selected_joystick: usize,
    /// The held mouse buttons: left, right and middle.
    mouse_buttons: [bool; 3],
}

impl Emulator {
    /// Creates the machine of `config` and inserts the first image of each drive.
    pub(crate) fn new(
        config: EmulatorConfig,
        sample_rate: u32,
        time_zone_offset: i32,
    ) -> Result<Self, String> {
        let [fdd1, fdd2, cdrom] =
            [&config.fdd1, &config.fdd2, &config.cdrom].map(|list| list.first().cloned());
        let hdd1 = config.hdd1.clone();
        let clock: SharedHostDateTimeSource = Arc::new(LocalClock { time_zone_offset });
        let machine = initialize_machine(&config, sample_rate, clock.clone())
            .map_err(|error| error.to_string())?;
        let mut emulator = Self {
            cycles_per_frame: machine.cpu_clock_hz() / f64::from(sample_rate),
            machine,
            config,
            sample_rate,
            clock,
            media: [None, None, hdd1.clone(), None],
            quick_save: None,
            due_cycles: 0.0,
            samples: Vec::new(),
            output: None,
            held_keys: Vec::new(),
            keyboard_joystick: JoystickState::default(),
            gamepad: None,
            selected_joystick: 0,
            mouse_buttons: [false; 3],
        };
        emulator.change_media(&[fdd1, fdd2, hdd1, cdrom])?;
        Ok(emulator)
    }

    /// Runs the machine for `frames` sound frames.
    pub(crate) fn run(&mut self, frames: u32) -> &FrameOutput {
        self.samples.clear();
        let mut remaining = frames;
        while remaining > 0 {
            let step = remaining.min(STEP_FRAMES);
            remaining -= step;
            self.run_step(step);
        }
        for sample in &mut self.samples {
            *sample = sample.tanh();
        }
        let (width, height) = self.machine.display_dimensions();
        let activity = self.machine.take_drive_activity();
        self.output.insert(FrameOutput {
            is_running: u32::from(!self.machine.shutdown_requested()),
            samples: self.samples.as_ptr(),
            sample_count: self.samples.len(),
            pixels: self.machine.display_framebuffer().as_ptr(),
            size: [width, height],
            texture_size: if self.config.graphicboard != GraphicboardType::None
                || self.config.target.wants_large_native_surface()
            {
                LARGE_TEXTURE
            } else {
                SMALL_TEXTURE
            },
            aspect: match self.config.aspect_mode {
                AspectMode::Aspect4By3 => [4, 3],
                AspectMode::Aspect1By1 => [width, height],
            },
            scale_mode: ScaleMode::of(&self.config),
            composite_phase: self.config.pc60_composite_phase,
            drive_activity: u32::from(activity.floppy)
                | u32::from(activity.hard_disk) << 1
                | u32::from(activity.cdrom) << 2,
        })
    }

    /// Runs the machine for `frames` sound frames and appends its sound. The
    /// fraction of a cycle and the cycles past the budget count toward the
    /// next step.
    fn run_step(&mut self, frames: u32) {
        self.due_cycles += f64::from(frames) * self.cycles_per_frame;
        if self.due_cycles >= 1.0 {
            self.due_cycles -= self.machine.run_for(self.due_cycles as u64) as f64;
        }
        let start = self.samples.len();
        self.samples.resize(start + frames as usize * 2, 0.0);
        let written = self
            .machine
            .generate_audio_samples(self.config.audio_volume, &mut self.samples[start..]);
        self.samples.truncate(start + written);
    }

    /// Presses or releases `key` on the keyboard and the keyboard joystick.
    /// Returns whether the machine has the key.
    pub(crate) fn key(&mut self, key: HostKey, pressed: bool, repeated: bool) -> bool {
        if !repeated && self.held_keys.contains(&key) != pressed {
            if pressed {
                self.held_keys.push(key);
            } else {
                self.held_keys.retain(|held_key| *held_key != key);
            }
            self.machine.push_host_key(key, pressed);
            set_joystick_key(&mut self.keyboard_joystick, key, pressed);
            self.update_joystick();
        }
        self.machine.supports_host_key(key)
    }

    /// Releases all held keys.
    pub(crate) fn release_keys(&mut self) {
        while let Some(&key) = self.held_keys.last() {
            self.key(key, false, false);
        }
    }

    /// Takes the state of the gamepad, or `None` without a connected one.
    pub(crate) fn set_gamepad(&mut self, gamepad: Option<GamepadState>) {
        if self.gamepad != gamepad {
            self.gamepad = gamepad;
            self.update_joystick();
        }
    }

    /// Takes the held mouse buttons: left, right and middle.
    pub(crate) fn set_mouse_buttons(&mut self, buttons: [bool; 3]) {
        self.mouse_buttons = buttons;
        let [left, right, middle] = buttons;
        self.machine.set_mouse_buttons(left, right, middle);
    }

    /// Passes the gamepad to the selected joystick, or the keyboard joystick without a gamepad.
    /// Disconnects the other joystick.
    fn update_joystick(&mut self) {
        let (state, axes) = self
            .gamepad
            .map_or((self.keyboard_joystick, None), |gamepad| {
                (gamepad.joystick, Some(gamepad.axes))
            });
        let joystick = self.selected_joystick;
        self.machine.disconnect_joystick(1 - joystick);
        self.machine.set_joystick(joystick, state);
        self.machine.set_joystick_axes(joystick, axes);
    }

    /// Passes the held mouse buttons and the joystick state to the machine.
    fn pass_controls(&mut self) {
        self.set_mouse_buttons(self.mouse_buttons);
        self.update_joystick();
    }

    /// Switches between joystick 1 and joystick 2. Returns the number of the selected joystick.
    pub(crate) fn toggle_joystick(&mut self) -> usize {
        self.selected_joystick = 1 - self.selected_joystick;
        self.update_joystick();
        self.selected_joystick + 1
    }

    /// Whether joystick 2 is selected and uses the port of the mouse.
    pub(crate) fn is_mouse_blocked(&self) -> bool {
        self.selected_joystick == 1 && self.machine.startup_capabilities().mouse_shares_joystick_2
    }

    /// Whether the machine supports the hotkey with the key `name` in the section `[hotkeys]` of
    /// the language files. The name `hard-disk` selects the hard disk drive.
    pub(crate) fn has_hotkey(&self, name: &str) -> bool {
        let capabilities = self.machine.startup_capabilities();
        match name {
            "mouse-capture" => capabilities.mouse,
            "joystick" => capabilities.joystick_ports >= 2,
            "composite-phase" => self.config.target.has_composite_video(),
            "line-doubling" => {
                let model = self.config.model();
                find_setting(LINE_DOUBLING_KEY)
                    .is_some_and(|setting| setting.is_read_by(model.target(), model.name()))
            }
            "floppy-1" => capabilities.floppy_drives >= 1,
            "floppy-2" => capabilities.floppy_drives >= 2,
            "cd-rom" => capabilities.cdrom,
            "hard-disk" => capabilities.hard_disk,
            _ => true,
        }
    }

    /// The value of the setting `key` in the form of the configuration files. Each path of a list
    /// takes one line.
    pub(crate) fn setting(&self, key: &str) -> String {
        find_setting(key).map_or_else(String::new, |setting| {
            (setting.format)(&self.config).join("\n")
        })
    }

    /// Gives the display setting `key` the value `value`.
    pub(crate) fn set_setting(&mut self, key: &str, value: &str) {
        let setting = find_setting(key).expect("the setting exists");
        (setting.apply)(&mut self.config, value).expect("the setting takes the value");
        self.machine.set_line_doubling(self.config.line_doubling);
    }
}
