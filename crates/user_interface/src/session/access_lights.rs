//! The access lights of a session: one host time latch for each drive type.

mod scene;

use std::time::{Duration, Instant};

use common::DriveActivity;

use super::Session;
use crate::config::AccessLightsMode;

/// The number of lights.
const LIGHT_COUNT: usize = 3;

/// The time a light stays fully lit after the last access.
const HOLD: Duration = Duration::from_millis(250);

/// The time a light fades out after the hold.
const FADE: Duration = Duration::from_millis(150);

/// The size of the lights.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LightSize {
    /// Small lights without text.
    #[default]
    Small,
    /// Larger lights with the name of the drive type.
    Large,
}

/// The intensity of the light of each drive type, from 0 (dark) to 1 (fully lit), and the size
/// of the lights.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct AccessLights {
    /// The intensity of the floppy disk light.
    floppy: f32,
    /// The intensity of the hard disk light.
    hard_disk: f32,
    /// The intensity of the CD-ROM light.
    cdrom: f32,
    /// The size of the lights.
    size: LightSize,
}

impl AccessLights {
    /// Whether no light shines.
    pub(crate) fn is_dark(self) -> bool {
        !self.intensities().iter().any(|intensity| *intensity > 0.0)
    }

    /// The intensities in slot order: floppy disk, hard disk, CD-ROM.
    fn intensities(self) -> [f32; LIGHT_COUNT] {
        [self.floppy, self.hard_disk, self.cdrom]
    }
}

#[cfg(test)]
impl AccessLights {
    /// All small lights fully lit.
    pub(crate) const ALL_SMALL: Self = Self {
        floppy: 1.0,
        hard_disk: 1.0,
        cdrom: 1.0,
        size: LightSize::Small,
    };

    /// All large lights fully lit.
    pub(crate) const ALL_LARGE: Self = Self {
        size: LightSize::Large,
        ..Self::ALL_SMALL
    };
}

/// The host time of the last access of one drive type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AccessLatch {
    /// The instant of the last access, `None` before the first access.
    last_access: Option<Instant>,
}

impl AccessLatch {
    /// Records an access at `now`.
    fn record(&mut self, now: Instant) {
        self.last_access = Some(now);
    }

    /// The intensity of the light at `now`: 1 during the hold, a linear fade
    /// to 0 over the fade time, then 0.
    fn intensity(&self, now: Instant) -> f32 {
        let Some(last_access) = self.last_access else {
            return 0.0;
        };
        let elapsed = now.saturating_duration_since(last_access);
        if elapsed <= HOLD {
            return 1.0;
        }
        let fading = (elapsed - HOLD).as_secs_f32() / FADE.as_secs_f32();
        (1.0 - fading).max(0.0)
    }
}

/// The access latches of the floppy disk, hard disk and CD-ROM drives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DriveLights {
    /// The latch of the floppy disk drives.
    floppy: AccessLatch,
    /// The latch of the hard disk drives.
    hard_disk: AccessLatch,
    /// The latch of the CD-ROM drives.
    cdrom: AccessLatch,
}

impl DriveLights {
    /// Records the drive types of `activity` as accessed at `now`.
    fn record(&mut self, activity: DriveActivity, now: Instant) {
        if activity.floppy {
            self.floppy.record(now);
        }
        if activity.hard_disk {
            self.hard_disk.record(now);
        }
        if activity.cdrom {
            self.cdrom.record(now);
        }
    }

    /// The intensities of the lights at `now` with the default size.
    fn lights(&self, now: Instant) -> AccessLights {
        AccessLights {
            floppy: self.floppy.intensity(now),
            hard_disk: self.hard_disk.intensity(now),
            cdrom: self.cdrom.intensity(now),
            size: LightSize::default(),
        }
    }
}

impl Session {
    /// Takes the drive activity of the machine since the last poll and
    /// records it at `now`.
    pub(super) fn poll_drive_activity(&mut self, now: Instant) {
        let activity = self.machine.take_drive_activity();
        self.drive_lights.record(activity, now);
    }

    /// The access lights at `now`. They are dark with the setting off and while
    /// an overlay is open.
    pub(crate) fn access_lights(&self, now: Instant) -> AccessLights {
        let size = match self.config.access_lights {
            AccessLightsMode::Off => return AccessLights::default(),
            AccessLightsMode::Small => LightSize::Small,
            AccessLightsMode::Large => LightSize::Large,
        };
        if self.overlay.is_some() {
            return AccessLights::default();
        }
        AccessLights {
            size,
            ..self.drive_lights.lights(now)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use common::DriveActivity;

    use super::{AccessLatch, AccessLights, DriveLights, FADE, HOLD, LightSize};
    use crate::{
        config::AccessLightsMode,
        help_overlay::HelpOverlay,
        hotkeys::HotkeyList,
        session::{
            overlay::SessionOverlay,
            test_support::{CallLog, FakeMachine, fake_machine, session_with},
        },
    };

    /// The instant `milliseconds` after `start`.
    fn at(start: Instant, milliseconds: u64) -> Instant {
        start + Duration::from_millis(milliseconds)
    }

    #[test]
    fn a_latch_is_dark_before_the_first_access() {
        let latch = AccessLatch::default();
        assert_eq!(latch.intensity(Instant::now()), 0.0);
    }

    #[test]
    fn a_light_holds_then_fades_out() {
        let start = Instant::now();
        let mut latch = AccessLatch::default();
        latch.record(start);
        assert_eq!(latch.intensity(start), 1.0);
        assert_eq!(latch.intensity(at(start, 249)), 1.0);
        assert_eq!(latch.intensity(start + HOLD), 1.0);
        let fading = latch.intensity(at(start, 251));
        assert!(fading > 0.9 && fading < 1.0, "{fading}");
        let half = latch.intensity(at(start, 325));
        assert!((half - 0.5).abs() < 1e-3, "{half}");
        assert_eq!(latch.intensity(start + HOLD + FADE), 0.0);
        assert_eq!(latch.intensity(at(start, 1000)), 0.0);
    }

    #[test]
    fn a_new_access_extends_the_hold_and_relights_a_fading_light() {
        let start = Instant::now();
        let mut latch = AccessLatch::default();
        latch.record(start);
        latch.record(at(start, 200));
        assert_eq!(latch.intensity(at(start, 449)), 1.0);
        assert!(latch.intensity(at(start, 500)) < 1.0);

        latch.record(at(start, 520));
        assert_eq!(latch.intensity(at(start, 520)), 1.0);
        assert_eq!(latch.intensity(at(start, 769)), 1.0);
    }

    #[test]
    fn each_drive_type_drives_its_own_light() {
        let start = Instant::now();
        let mut lights = DriveLights::default();
        lights.record(
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            },
            start,
        );
        assert_eq!(
            lights.lights(start),
            AccessLights {
                hard_disk: 1.0,
                ..AccessLights::default()
            }
        );
        lights.record(
            DriveActivity {
                floppy: true,
                cdrom: true,
                ..DriveActivity::default()
            },
            at(start, 300),
        );
        let later = lights.lights(at(start, 300));
        assert_eq!(later.floppy, 1.0);
        assert_eq!(later.cdrom, 1.0);
        assert!(later.hard_disk < 1.0 && later.hard_disk > 0.0);
        lights.record(DriveActivity::default(), at(start, 400));
        assert_eq!(lights.lights(at(start, 400)).hard_disk, 0.0);
    }

    #[test]
    fn lights_without_an_intensity_are_dark() {
        assert!(AccessLights::default().is_dark());
        let faint = AccessLights {
            cdrom: 0.1,
            ..AccessLights::default()
        };
        assert!(!faint.is_dark());
    }

    #[test]
    fn a_poll_takes_the_activity_of_the_machine() {
        let log = CallLog::default();
        let mut session = session_with(FakeMachine {
            drive_activity: DriveActivity {
                cdrom: true,
                ..DriveActivity::default()
            },
            ..fake_machine(&log)
        });
        let start = Instant::now();
        session.poll_drive_activity(start);
        assert_eq!(
            session.access_lights(start),
            AccessLights {
                cdrom: 1.0,
                ..AccessLights::default()
            }
        );
        session.poll_drive_activity(at(start, 500));
        assert!(session.access_lights(at(start, 500)).is_dark());
    }

    #[test]
    fn the_lights_are_dark_with_the_setting_off_and_under_an_overlay() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        let now = Instant::now();
        session.drive_lights.record(
            DriveActivity {
                floppy: true,
                ..DriveActivity::default()
            },
            now,
        );
        assert_eq!(session.access_lights(now).floppy, 1.0);

        session.config.access_lights = AccessLightsMode::Off;
        assert!(session.access_lights(now).is_dark());

        session.config.access_lights = AccessLightsMode::Small;
        session.overlay = Some(SessionOverlay::Help(Box::new(HelpOverlay::new(
            HotkeyList::new(),
        ))));
        assert!(session.access_lights(now).is_dark());
    }

    #[test]
    fn the_setting_selects_the_size_of_the_lights() {
        let log = CallLog::default();
        let mut session = session_with(fake_machine(&log));
        let now = Instant::now();
        session.drive_lights.record(
            DriveActivity {
                hard_disk: true,
                ..DriveActivity::default()
            },
            now,
        );
        for (mode, size) in [
            (AccessLightsMode::Small, LightSize::Small),
            (AccessLightsMode::Large, LightSize::Large),
        ] {
            session.config.access_lights = mode;
            assert_eq!(
                session.access_lights(now),
                AccessLights {
                    hard_disk: 1.0,
                    size,
                    ..AccessLights::default()
                }
            );
        }
    }
}
