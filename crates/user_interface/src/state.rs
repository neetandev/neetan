//! The state that the game manager keeps between two runs: the last started
//! game with its system and the placement of the window. The file is a
//! `key = value` file in the root of a portable installation.

use std::{io, num::NonZeroU32, path::Path, str::FromStr};

use common::{info, warn};

use crate::config::{ConfigDocument, DocumentError};

/// The key of the folder name of the system of the last started game.
const SYSTEM_KEY: &str = "system";
/// The key of the file name of the last started game.
const GAME_KEY: &str = "game";
/// The key of the horizontal window position.
const WINDOW_X_KEY: &str = "window-x";
/// The key of the vertical window position.
const WINDOW_Y_KEY: &str = "window-y";
/// The key of the window width.
const WINDOW_WIDTH_KEY: &str = "window-width";
/// The key of the window height.
const WINDOW_HEIGHT_KEY: &str = "window-height";

/// A game of the library by its place below the config folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LastGame {
    /// The folder name of the system, for example `pc98`.
    pub(crate) system: String,
    /// The file name in the folder of the system, for example `edge.conf`.
    pub(crate) file_name: String,
}

/// The place of the manager window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WindowPlacement {
    /// The position of the client area in screen coordinates.
    pub(crate) position: Option<(i32, i32)>,
    /// The size of the client area in logical units of the user interface.
    /// It gives the same visible size on displays with different scales.
    pub(crate) size: Option<(u32, u32)>,
}

/// The current geometry of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowGeometry {
    /// Whether the window is neither in fullscreen mode nor maximized nor
    /// minimized.
    pub(crate) normal: bool,
    /// The position in screen coordinates, when the window system reports it.
    pub(crate) position: Option<(i32, i32)>,
    /// The size in logical units of the user interface.
    pub(crate) size: (u32, u32),
    /// Whether the window has the size of the game manager.
    pub(crate) manager_size: bool,
}

impl WindowPlacement {
    /// Records the position of a normal window, and its size when it is the
    /// size of the game manager. Every other value keeps its last record.
    pub(crate) fn record(&mut self, geometry: WindowGeometry) {
        if !geometry.normal {
            return;
        }
        self.position = geometry.position.or(self.position);
        if geometry.manager_size {
            self.size = Some(geometry.size);
        }
    }
}

/// The state between two runs. An unset value has no line in the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ApplicationState {
    /// The last started game.
    pub(crate) last_game: Option<LastGame>,
    /// The placement of the manager window.
    pub(crate) placement: WindowPlacement,
}

impl ApplicationState {
    /// Reads the state from the file at `path`. A missing file gives the
    /// empty state. A file that does not read gives the empty state with a
    /// warning, and an invalid value stays unset with a warning.
    pub(crate) fn load(path: &Path) -> Self {
        let document = match std::fs::read(path) {
            Ok(bytes) => ConfigDocument::from_bytes(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(error) => Err(DocumentError::read(&error)),
        };
        match document {
            Ok(document) => Self::from_document(&document),
            Err(error) => {
                warn!("Failed to read the state file {}: {error}", path.display());
                Self::default()
            }
        }
    }

    /// Writes the state to the file at `path`. The other lines of an
    /// existing file stay. A failed write ends with a warning.
    pub(crate) fn save(&self, path: &Path) {
        let mut document = ConfigDocument::load(path).unwrap_or_default();
        self.write_into(&mut document);
        match document.save(path) {
            Ok(_) => info!("Saved the state file {}", path.display()),
            Err(error) => warn!("Failed to write the state file {}: {error}", path.display()),
        }
    }

    /// Returns the state that `document` holds.
    fn from_document(document: &ConfigDocument) -> Self {
        let last_game = read_pair(document, SYSTEM_KEY, GAME_KEY)
            .map(|(system, file_name)| LastGame { system, file_name });
        let size = read_pair::<NonZeroU32>(document, WINDOW_WIDTH_KEY, WINDOW_HEIGHT_KEY)
            .map(|(width, height)| (width.get(), height.get()));
        Self {
            last_game,
            placement: WindowPlacement {
                position: read_pair(document, WINDOW_X_KEY, WINDOW_Y_KEY),
                size,
            },
        }
    }

    /// Sets the keys of the state in `document` and removes the unset ones.
    fn write_into(&self, document: &mut ConfigDocument) {
        let game = self.last_game.as_ref();
        let (x, y) = self.placement.position.unzip();
        let (width, height) = self.placement.size.unzip();
        for (key, value) in [
            (SYSTEM_KEY, game.map(|game| game.system.clone())),
            (GAME_KEY, game.map(|game| game.file_name.clone())),
            (WINDOW_X_KEY, x.map(|x| x.to_string())),
            (WINDOW_Y_KEY, y.map(|y| y.to_string())),
            (WINDOW_WIDTH_KEY, width.map(|width| width.to_string())),
            (WINDOW_HEIGHT_KEY, height.map(|height| height.to_string())),
        ] {
            match value {
                Some(value) => document.set(key, &value),
                None => document.remove(key),
            }
        }
    }
}

/// Returns the values of the keys `first` and `second` of `document`. A pair
/// with an invalid value or with only one set key gives `None` with a warning.
fn read_pair<T: FromStr>(document: &ConfigDocument, first: &str, second: &str) -> Option<(T, T)> {
    let (first_text, second_text) = (document.get(first), document.get(second));
    if first_text.is_none() && second_text.is_none() {
        return None;
    }
    let parse = |text: Option<&str>| text.filter(|text| !text.is_empty())?.parse().ok();
    let pair = parse(first_text).zip(parse(second_text));
    if pair.is_none() {
        warn!("The state file has no valid values for {first} and {second}");
    }
    pair
}

#[cfg(test)]
mod tests {
    use common::temporary::TemporaryFolder;

    use super::*;

    /// Verifies that a written state reads back and that the file holds one line for each value.
    #[test]
    fn a_written_state_reads_back() {
        let folder = TemporaryFolder::new("state_test_round_trip");
        let path = folder.path().join("state.conf");
        let state = ApplicationState {
            last_game: Some(LastGame {
                system: "pc98".to_owned(),
                file_name: "edge = 2.conf".to_owned(),
            }),
            placement: WindowPlacement {
                position: Some((-1800, 42)),
                size: Some((1300, 820)),
            },
        };
        state.save(&path);
        assert_eq!(
            std::fs::read_to_string(&path).expect("file reads"),
            "system = pc98\ngame = edge = 2.conf\nwindow-x = -1800\nwindow-y = 42\n\
             window-width = 1300\nwindow-height = 820\n"
        );
        assert_eq!(ApplicationState::load(&path), state);
    }

    /// Verifies that only a normal window records its place and that only the size of the manager counts.
    #[test]
    fn a_record_takes_the_size_of_the_manager_only() {
        let start = WindowPlacement {
            position: Some((10, 20)),
            size: Some((1280, 800)),
        };
        let geometry = WindowGeometry {
            normal: true,
            position: Some((30, 40)),
            size: (1500, 900),
            manager_size: true,
        };
        let recorded = |geometry| {
            let mut placement = start;
            placement.record(geometry);
            (placement.position, placement.size)
        };
        assert_eq!(recorded(geometry), (Some((30, 40)), Some((1500, 900))));
        assert_eq!(
            recorded(WindowGeometry {
                manager_size: false,
                ..geometry
            }),
            (Some((30, 40)), Some((1280, 800)))
        );
        assert_eq!(
            recorded(WindowGeometry {
                position: None,
                ..geometry
            }),
            (Some((10, 20)), Some((1500, 900)))
        );
        for manager_size in [false, true] {
            assert_eq!(
                recorded(WindowGeometry {
                    normal: false,
                    manager_size,
                    ..geometry
                }),
                (start.position, start.size)
            );
        }
    }

    /// Verifies that a save keeps the comments and the unknown keys of the file.
    #[test]
    fn a_save_keeps_the_other_lines() {
        let folder = TemporaryFolder::new("state_test_other_lines");
        let path = folder.path().join("state.conf");
        folder.write_file(
            "state.conf",
            b"; comment\nother = 1\nwindow-width = 5\nwindow-height = 6\n",
        );
        ApplicationState {
            last_game: None,
            placement: WindowPlacement {
                position: None,
                size: Some((1280, 800)),
            },
        }
        .save(&path);
        assert_eq!(
            std::fs::read_to_string(&path).expect("file reads"),
            "; comment\nother = 1\nwindow-width = 1280\nwindow-height = 800\n"
        );
    }

    /// Verifies that an unset value has no line and that a save replaces the lines of the old state.
    #[test]
    fn an_unset_value_has_no_line() {
        let folder = TemporaryFolder::new("state_test_unset");
        let path = folder.path().join("state.conf");
        folder.write_file("state.conf", b"system = pc98\ngame = edge.conf\n");
        let state = ApplicationState {
            last_game: None,
            placement: WindowPlacement {
                position: None,
                size: Some((1280, 800)),
            },
        };
        state.save(&path);
        assert_eq!(
            std::fs::read_to_string(&path).expect("file reads"),
            "window-width = 1280\nwindow-height = 800\n"
        );
        assert_eq!(ApplicationState::load(&path), state);
    }

    /// Verifies that a missing file and a file with bytes that are not UTF-8 give the empty state.
    #[test]
    fn a_missing_or_unreadable_file_gives_the_empty_state() {
        let folder = TemporaryFolder::new("state_test_missing");
        let path = folder.path().join("state.conf");
        assert_eq!(ApplicationState::load(&path), ApplicationState::default());
        folder.write_file("state.conf", b"system = \xFF\n");
        assert_eq!(ApplicationState::load(&path), ApplicationState::default());
    }

    /// Verifies that an invalid value and a half pair leave only their own pair unset.
    #[test]
    fn invalid_values_and_half_pairs_stay_unset() {
        let read = |text: &str| ApplicationState::from_document(&ConfigDocument::parse(text));
        let size = "window-width = 1280\nwindow-height = 800\n";
        for text in [
            "window-x = 5\n",
            "window-x = 5\nwindow-y = top\n",
            "window-x = 5\nwindow-y =\n",
            "window-x = 5\nwindow-y = 99999999999\n",
            "system = pc98\n",
            "system = pc98\ngame =\n",
        ] {
            let state = read(&format!("{text}{size}"));
            assert_eq!(state.last_game, None, "{text}");
            assert_eq!(state.placement.position, None, "{text}");
            assert_eq!(state.placement.size, Some((1280, 800)), "{text}");
        }
        for text in [
            "window-width = 0\nwindow-height = 800\n",
            "window-width = 1280\nwindow-height = -800\n",
        ] {
            assert_eq!(read(text), ApplicationState::default(), "{text}");
        }
    }
}
