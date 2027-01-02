//! The configuration file of the page in the format of the desktop.

use std::{fs, path::Path};

use common::warn;
use machine_factory::config::{
    EmulatorConfig, MachineSelection,
    settings::{
        ExplicitSettings, MACHINE_KEY, Setting, ValueKind, apply_derived_defaults, find_setting,
    },
    systems::apply_rom_folder_defaults,
};

/// Reads the configuration file at `path` and checks its images. Relative paths start at its
/// folder.
pub(crate) fn read(path: &Path) -> Result<EmulatorConfig, String> {
    fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| parse(&text, path.parent().unwrap_or(path)))
        .and_then(|config| check_images(&config).map(|()| config))
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// Returns the configuration with the lines of `text`. The log gets a warning for each line that
/// has no effect.
fn parse(text: &str, folder: &Path) -> Result<EmulatorConfig, String> {
    let mut model = None;
    let mut settings: Vec<(&Setting, &str)> = Vec::new();
    for line in text.trim_start_matches('\u{FEFF}').lines().map(str::trim) {
        if line.is_empty() || line.starts_with([';', '#']) || line.starts_with("meta.") {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            warn!("The line {line} has no value");
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let Some(setting) = find_setting(key) else {
            warn!("The page does not know the key {key}");
            continue;
        };
        let is_repeated = settings.iter().any(|(earlier, _)| earlier.key == key);
        if is_repeated && setting.kind != ValueKind::PathList {
            warn!("The key {key} is repeated, and its last line applies");
        }
        if key == MACHINE_KEY {
            model = Some(value.parse::<MachineSelection>()?);
        }
        settings.push((setting, value));
    }

    let model = model.ok_or("the line with the key machine is missing")?;
    let mut config = EmulatorConfig::for_model(model);
    let mut explicit = ExplicitSettings::default();
    for (setting, value) in settings {
        let is_path = matches!(setting.kind, ValueKind::Path(_) | ValueKind::PathList);
        let path = folder.join(value);
        let value = if is_path && !value.is_empty() {
            path.to_str().unwrap_or(value)
        } else {
            value
        };
        if setting.key != MACHINE_KEY
            && let Err(error) = explicit.apply(&mut config, setting, value)
        {
            warn!("The key {} has no effect: {error}", setting.key);
        }
    }
    let roms_folder = folder.join(&config.roms_folder);
    apply_rom_folder_defaults(&mut config, &roms_folder);
    apply_derived_defaults(&mut config, explicit);
    Ok(config)
}

/// Checks that each disk and disc image of `config` exists.
fn check_images(config: &EmulatorConfig) -> Result<(), String> {
    for (key, paths) in [
        ("fdd1", config.fdd1.as_slice()),
        ("fdd2", config.fdd2.as_slice()),
        ("cdrom", config.cdrom.as_slice()),
        ("hdd1", config.hdd1.as_slice()),
        ("hdd2", config.hdd2.as_slice()),
    ] {
        if let Some(path) = paths.iter().find(|path| !path.exists()) {
            return Err(format!("{key} image not found: {}", path.display()));
        }
    }
    Ok(())
}
