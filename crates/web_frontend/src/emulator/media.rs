//! The disk images of the machine, the hard reset and the quick save.

use std::{
    array,
    fmt::Display,
    path::{Path, PathBuf},
};

use common::{FlushError, MachineStateBlob, SaveStateError, warn};
use device::floppy::file::insert_floppy_from_path;
use machine_factory::{
    config::{
        EmulatorConfig,
        settings::{file_types::CompressionList, find_setting},
    },
    machines::initialize_machine,
};

use super::Emulator;

/// The settings with the images of the drives. The index is the number of the drive.
const DRIVE_SETTINGS: [&str; 4] = ["fdd1", "fdd2", "hdd1", "cdrom"];

/// The number of the hard disk drive. The lower numbers are the floppy drives.
const HARD_DISK_DRIVE: usize = 2;

/// The number of the CD-ROM drive.
const CDROM_DRIVE: usize = 3;

/// The path of the image in each drive.
pub(super) type Media = [Option<PathBuf>; DRIVE_SETTINGS.len()];

/// The state of a machine with the images of its drives.
pub(super) struct QuickSave {
    state: MachineStateBlob,
    media: Media,
}

/// Returns whether `result` is a success. The log gets the error of the failed `action`.
fn log_failure(action: &str, result: Result<(), impl Display>) -> bool {
    result
        .inspect_err(|error| warn!("The {action} failed: {error}"))
        .is_ok()
}

impl Emulator {
    /// The path of the image in `drive`. The guest of some machines ejects a floppy disk.
    pub(crate) fn medium(&self, drive: usize) -> Option<&Path> {
        self.media[drive]
            .as_deref()
            .filter(|_| drive >= HARD_DISK_DRIVE || self.machine.floppy_inserted(drive))
    }

    /// The path of the image in each drive.
    fn current_media(&self) -> Media {
        array::from_fn(|drive| self.medium(drive).map(Path::to_path_buf))
    }

    /// Inserts the image at `path` into `drive`, or ejects its medium without a path. A change of
    /// the hard disk restarts the machine. A failure changes nothing.
    pub(crate) fn change_medium(
        &mut self,
        drive: usize,
        path: Option<&Path>,
    ) -> Result<(), String> {
        if drive == HARD_DISK_DRIVE {
            return self.restart(path);
        }
        let machine = self.machine.as_mut();
        match path {
            Some(path) if drive == CDROM_DRIVE => drop(machine.insert_cdrom(path)?),
            Some(path) => drop(insert_floppy_from_path(machine, drive, path)?),
            None if drive == CDROM_DRIVE => machine.eject_cdrom(),
            None => machine.eject_floppy(drive),
        }
        self.media[drive] = path.map(Path::to_path_buf);
        Ok(())
    }

    /// Writes the printer output and the changed cartridges and disks back to their files.
    pub(crate) fn flush(&mut self) -> Result<(), FlushError> {
        let machine = self.machine.as_mut();
        FlushError::combine([
            machine.flush_printer(),
            machine.flush_cartridges(),
            machine.flush_floppies(),
            machine.flush_hdds(),
        ])
    }

    /// The file extensions of the images for `drive`.
    pub(crate) fn extensions(&self, drive: usize) -> String {
        find_setting(DRIVE_SETTINGS[drive])
            .and_then(|setting| setting.file_types_for(self.config.target))
            .map_or_else(String::new, |types| {
                let extensions = types.extensions.join(" .");
                let compression = CompressionList(types.compression_extensions);
                format!(".{extensions}{compression}")
            })
    }

    /// Replaces the machine with a new one that has the same images. Returns whether the new
    /// machine runs.
    pub(crate) fn hard_reset(&mut self) -> bool {
        let hard_disk = self.media[HARD_DISK_DRIVE].clone();
        log_failure("hard reset", self.restart(hard_disk.as_deref()))
    }

    /// Replaces the machine with a new one that has the image at `hard_disk` as its hard disk. It
    /// takes over the settings, the battery memory, the other images and the held controls.
    fn restart(&mut self, hard_disk: Option<&Path>) -> Result<(), String> {
        let config = EmulatorConfig {
            hdd1: hard_disk.map(Path::to_path_buf),
            ..self.config.clone()
        };
        let mut machine = initialize_machine(&config, self.sample_rate, self.clock.clone())
            .map_err(|error| error.to_string())?;
        if let Some(memory) = self.machine.battery_memory() {
            machine.restore_battery_memory(memory);
        }
        let mut media = self.current_media();
        media[HARD_DISK_DRIVE].clone_from(&config.hdd1);
        self.machine = machine;
        self.media = [None, None, config.hdd1, None];
        log_failure("insert after the restart", self.change_media(&media));
        self.due_cycles = 0.0;
        self.pass_controls();
        Ok(())
    }

    /// Gives each drive its image of `media`. Drives with this image keep it. Returns the last error.
    pub(super) fn change_media(&mut self, media: &Media) -> Result<(), String> {
        let current = self.current_media();
        let mut result = Ok(());
        for (drive, path) in media.iter().enumerate() {
            if current[drive] != *path
                && let Err(error) = self.change_medium(drive, path.as_deref())
            {
                result = Err(error);
            }
        }
        result
    }

    /// Keeps the state of the machine in the quick save. Returns whether the machine gave it.
    pub(crate) fn quick_save(&mut self) -> bool {
        let media = self.current_media();
        let result = self.machine.capture_state().map(|state| {
            self.quick_save = Some(QuickSave { state, media });
        });
        log_failure("quick save", result)
    }

    /// Restores the quick save. Returns whether the machine took it.
    pub(crate) fn quick_load(&mut self) -> bool {
        let Some(saved) = self.quick_save.take() else {
            return false;
        };
        let result = self.restore(&saved).map(|()| {
            self.due_cycles = 0.0;
            self.pass_controls();
        });
        self.quick_save = Some(saved);
        log_failure("quick load", result)
    }

    /// Restores `saved`. Inserts its images when the drives hold other ones. The machine needs its
    /// hard disk.
    fn restore(&mut self, saved: &QuickSave) -> Result<(), String> {
        if saved.media[HARD_DISK_DRIVE] != self.media[HARD_DISK_DRIVE] {
            return Err("the machine has another hard disk".to_owned());
        }
        let mut result = self.machine.restore_state(&saved.state);
        if let Err(SaveStateError::MediaMismatch(_)) = result {
            self.change_media(&saved.media)?;
            result = self.machine.restore_state(&saved.state);
        }
        result.map_err(|error| error.to_string())
    }
}
