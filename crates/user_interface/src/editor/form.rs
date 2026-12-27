//! The form of the editor: its sections and the fields that the settings
//! table generates for the family of a game or for the host settings.

use std::fmt;

use i18n::{Catalog, Key, ListKind, Message};
use machine_factory::config::{
    MachineSelection, Target,
    settings::{Families, SETTINGS, Scope, Section, Setting, model_limits::ModelLimit},
};

use super::note_writer::NoteWriter;
use crate::{
    config::metadata::{METADATA_FIELDS, MetadataField},
    texts::{LimitSentence, editor, in_catalog, note, section, setting_label},
};

/// A section of the editor, one tab of its tab bar.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum EditorSection {
    /// The `meta.*` keys.
    Metadata,
    /// Model, CPU, boot and memory settings.
    Machine,
    /// Disk, disc, cartridge and cassette images.
    Media,
    /// Sound boards and MIDI.
    Sound,
    /// Screen presentation and video hardware.
    Display,
    /// Printer, text extractor and the lines of the file that the editor keeps as written.
    Advanced,
    /// The root, the config folder, the ROM folder and the GUI font of the settings page.
    Folders,
    /// The ROM folder of every system and MIDI module of the settings page.
    Roms,
    /// The rendering backend and the audio volume of the settings page.
    VideoAndAudio,
}

/// Every section of the editor in tab order.
pub(crate) const EDITOR_SECTIONS: [EditorSection; 6] = [
    EditorSection::Metadata,
    EditorSection::Machine,
    EditorSection::Media,
    EditorSection::Sound,
    EditorSection::Display,
    EditorSection::Advanced,
];

/// The sections of the editor of a system defaults file in tab order. A
/// system defaults file holds no metadata.
pub(crate) const DEFAULTS_SECTIONS: [EditorSection; 5] = [
    EditorSection::Machine,
    EditorSection::Media,
    EditorSection::Sound,
    EditorSection::Display,
    EditorSection::Advanced,
];

/// The sections of the settings page in tab order.
pub(crate) const SETTINGS_SECTIONS: [EditorSection; 3] = [
    EditorSection::Folders,
    EditorSection::Roms,
    EditorSection::VideoAndAudio,
];

impl EditorSection {
    /// The key of the caption of the tab of the section.
    pub(crate) fn caption(self) -> Key {
        match self {
            Self::Metadata => section::METADATA,
            Self::Machine => section::MACHINE,
            Self::Media => section::MEDIA,
            Self::Sound => section::SOUND,
            Self::Display => section::DISPLAY,
            Self::Advanced => section::ADVANCED,
            Self::Folders => section::FOLDERS,
            Self::Roms => section::ROMS,
            Self::VideoAndAudio => section::VIDEO_AND_AUDIO,
        }
    }

    /// The section of the settings table that fills this section. The
    /// metadata section has none.
    pub(crate) fn table_section(self) -> Option<Section> {
        match self {
            Self::Metadata => None,
            Self::Machine => Some(Section::Machine),
            Self::Media => Some(Section::Media),
            Self::Sound => Some(Section::Sound),
            Self::Display => Some(Section::Display),
            Self::Advanced => Some(Section::Advanced),
            Self::Folders => Some(Section::Folders),
            Self::Roms => Some(Section::Roms),
            Self::VideoAndAudio => Some(Section::VideoAndAudio),
        }
    }

    /// The sentence of a section of a game or a system defaults file
    /// without fields on the system `label`, for example `The PC-88 has no
    /// advanced settings.` The Metadata section and the sections of the
    /// settings page have none.
    pub(crate) fn empty_text(self, label: &dyn fmt::Display) -> Option<Message<'_, 1>> {
        match self {
            Self::Machine => Some(editor::empty_machine(label)),
            Self::Media => Some(editor::empty_media(label)),
            Self::Sound => Some(editor::empty_sound(label)),
            Self::Display => Some(editor::empty_display(label)),
            Self::Advanced => Some(editor::empty_advanced(label)),
            Self::Metadata | Self::Folders | Self::Roms | Self::VideoAndAudio => None,
        }
    }
}

/// The source of one field of the form.
#[derive(Debug, Copy, Clone)]
pub(crate) enum FieldSource {
    /// A `meta.*` key.
    Metadata(MetadataField),
    /// A key of the settings table.
    Setting(&'static Setting),
}

impl FieldSource {
    /// The key of the field.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Metadata(field) => field.key,
            Self::Setting(setting) => setting.key,
        }
    }

    /// The label of the field in `catalog`.
    pub(crate) fn label(self, catalog: &Catalog) -> &str {
        match self {
            Self::Metadata(field) => catalog.text(field.label),
            Self::Setting(setting) => setting_label(catalog, setting),
        }
    }

    /// The settings table entry of the field. A metadata field has none.
    pub(crate) fn setting(self) -> Option<&'static Setting> {
        match self {
            Self::Metadata(_) => None,
            Self::Setting(setting) => Some(setting),
        }
    }
}

/// Returns the settings of `section` that a game file of the family `target`
/// sets, in the order of the settings table.
///
/// A game file sets the keys of the system and the game scope. A setting
/// outside every section, such as a debug setting, has no field.
pub(crate) fn section_settings(section: Section, target: Target) -> Vec<&'static Setting> {
    SETTINGS
        .iter()
        .filter(|setting| {
            setting.scope != Scope::Host
                && setting.section == Some(section)
                && setting.families.contains_target(target)
        })
        .collect()
}

/// Returns every field of the form of a game of the family `target`, with
/// its section, in tab order.
pub(crate) fn form_fields(target: Target) -> Vec<(EditorSection, FieldSource)> {
    let mut fields: Vec<(EditorSection, FieldSource)> = METADATA_FIELDS
        .iter()
        .map(|field| (EditorSection::Metadata, FieldSource::Metadata(*field)))
        .collect();
    for section in EDITOR_SECTIONS {
        if let Some(table_section) = section.table_section() {
            fields.extend(
                section_settings(table_section, target)
                    .into_iter()
                    .map(|setting| (section, FieldSource::Setting(setting))),
            );
        }
    }
    fields
}

/// Returns every field of the settings page, with its section, in tab
/// order: the host keys of the settings table that a compiled family
/// reads, in the order of the table.
pub(crate) fn host_fields() -> Vec<(EditorSection, FieldSource)> {
    let compiled = Families::compiled();
    SETTINGS_SECTIONS
        .iter()
        .flat_map(|section| {
            SETTINGS
                .iter()
                .filter(move |setting| {
                    setting.scope == Scope::Host
                        && setting.section == section.table_section()
                        && setting.families.intersects(compiled)
                })
                .map(|setting| (*section, FieldSource::Setting(setting)))
        })
        .collect()
}

/// Splits a model name into its family prefix up to its last digit and the
/// rest, for example `PC9801` and `VX`. A name without a digit, or with
/// nothing after its last digit, has no rest.
fn split_model_name(name: &str) -> (&str, &str) {
    match name.rfind(|character: char| character.is_ascii_digit()) {
        Some(end) => name.split_at(end + 1),
        None => (name, ""),
    }
}

/// Returns `models` for a note. Names with one family prefix keep the first
/// name whole and drop the prefix from the others, for example `PC9821AS`
/// and `AP`. Names with several prefixes drop the prefix from every name,
/// for example `VX`, `RS`, `RA`, `AS` and `AP` for the PC-9801 and PC-9821
/// models. The names stay whole when a name would lose all of its letters,
/// start with a digit or be equal to another short name.
pub(crate) fn short_model_names(models: &[&'static str]) -> Vec<&'static str> {
    let Some(first) = models.first() else {
        return Vec::new();
    };
    let parts: Vec<(&'static str, &'static str)> =
        models.iter().map(|name| split_model_name(name)).collect();
    let shortens = parts
        .iter()
        .all(|(_, rest)| rest.starts_with(|character: char| character.is_ascii_alphabetic()));
    let are_distinct = parts
        .iter()
        .enumerate()
        .all(|(index, (_, rest))| parts[..index].iter().all(|(_, other)| other != rest));
    if !shortens || !are_distinct || models.len() < 2 {
        return models.to_vec();
    }
    let one_prefix = parts.iter().all(|(prefix, _)| *prefix == parts[0].0);
    if one_prefix {
        std::iter::once(*first)
            .chain(parts.iter().skip(1).map(|(_, rest)| *rest))
            .collect()
    } else {
        parts.iter().map(|(_, rest)| *rest).collect()
    }
}

/// The models that `limit` allows, shortened for a note and joined with
/// the list patterns of a catalog, for example `PC9821AS and AP`.
struct LimitModels<'a> {
    /// The catalog of the list patterns.
    catalog: &'a Catalog,
    /// The limit.
    limit: &'static ModelLimit,
}

impl fmt::Display for LimitModels<'_> {
    /// Writes the models of the limit joined with the and patterns.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.catalog.write_list(
            formatter,
            ListKind::And,
            &short_model_names(self.limit.models),
        )
    }
}

/// Adds the sentence of the models that `limit` allows, for example
/// `PC9821AS and AP only.`
pub(crate) fn write_models_only(writer: &mut NoteWriter, limit: &'static ModelLimit) {
    let models = LimitModels {
        catalog: writer.catalog(),
        limit,
    };
    writer.message(note::models_only(&models));
}

/// A model that ignores a setting under the model limit of the setting.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IgnoredBy {
    /// The model.
    pub(crate) model: MachineSelection,
    /// The limit of the setting on the family of the model.
    pub(crate) limit: &'static ModelLimit,
}

/// Adds the sentences of a setting that a model ignores, for example
/// `PC9801RA has no CD-ROM drive. PC9821AS and AP only.`
pub(crate) fn write_ignored(writer: &mut NoteWriter, ignored: IgnoredBy) {
    let sentence = LimitSentence {
        reason: ignored.limit.reason,
        model: ignored.model,
    };
    writer.sentence(in_catalog(writer.catalog(), &sentence));
    write_models_only(writer, ignored.limit);
}

/// Returns `None` when the model `model` reads `setting`, else the model
/// and the limit under which the model ignores it.
pub(crate) fn ignored_by(setting: &Setting, model: MachineSelection) -> Option<IgnoredBy> {
    let target = model.target();
    if setting.is_read_by(target, model.name()) {
        return None;
    }
    setting
        .limit_for(target)
        .map(|limit| IgnoredBy { model, limit })
}

#[cfg(test)]
pub(crate) mod tests {
    use machine_factory::config::{
        settings::{MACHINE_KEY, MODEL_CHOICES},
        systems::compiled_systems,
    };

    use super::*;
    use crate::{
        editor::notes::{NoteLook, tests::catalog_note},
        texts::english,
    };

    /// The English note of `setting` on `model`, or `None` while the model reads the setting.
    pub(crate) fn ignored_note(setting: &Setting, model: MachineSelection) -> Option<String> {
        ignored_note_in(english(), setting, model)
    }

    /// The note of `setting` on `model` in `catalog`, or `None` while the model reads the
    /// setting.
    pub(crate) fn ignored_note_in(
        catalog: &Catalog,
        setting: &Setting,
        model: MachineSelection,
    ) -> Option<String> {
        ignored_by(setting, model).map(|ignored| {
            catalog_note(catalog, |writer| {
                write_ignored(writer, ignored);
                NoteLook::PLAIN
            })
            .text
        })
    }

    /// The keys of the fields of `section` for the family `target`.
    fn keys(target: Target, section: EditorSection) -> Vec<&'static str> {
        form_fields(target)
            .into_iter()
            .filter(|(field_section, _)| *field_section == section)
            .map(|(_, source)| source.key())
            .collect()
    }

    /// The model `name`.
    fn model(name: &str) -> MachineSelection {
        name.parse().expect("a compiled model")
    }

    /// The model names of the family `target`.
    fn models_of(target: Target) -> Vec<&'static str> {
        MODEL_CHOICES
            .iter()
            .filter(|choice| choice.families.contains_target(target))
            .map(|choice| choice.value)
            .collect()
    }

    /// Verifies the fields of every compiled family: the metadata keys
    /// first, the machine at the top of its section, no host key and only
    /// keys that the family reads.
    #[test]
    fn every_family_gets_its_own_fields() {
        for system in compiled_systems() {
            let target = MachineSelection::of_system(system)
                .expect("compiled system")
                .target();
            assert_eq!(
                keys(target, EditorSection::Metadata),
                [
                    "meta.title",
                    "meta.title-original",
                    "meta.developer",
                    "meta.publisher",
                    "meta.year",
                    "meta.genre",
                    "meta.notes"
                ]
            );
            assert_eq!(
                keys(target, EditorSection::Machine).first(),
                Some(&MACHINE_KEY),
                "{}",
                system.name
            );
            for (section, source) in form_fields(target) {
                let Some(setting) = source.setting() else {
                    continue;
                };
                assert_ne!(setting.scope, Scope::Host, "{}", setting.key);
                assert!(setting.families.contains_target(target), "{}", setting.key);
                assert_eq!(section.table_section(), setting.section, "{}", setting.key);
            }
            for key in ["debug-bios", "backend", "pc98-roms", "config-folder"] {
                assert!(
                    form_fields(target)
                        .iter()
                        .all(|(_, source)| source.key() != key),
                    "{key} on {}",
                    system.name
                );
            }
            assert!(
                keys(target, EditorSection::Display).contains(&"scaling"),
                "{}",
                system.name
            );
            assert_eq!(
                keys(target, EditorSection::Display).contains(&"line-doubling"),
                matches!(system.name, "pc98" | "pc88va"),
                "{}",
                system.name
            );
        }
    }

    #[cfg(feature = "pc98")]
    /// Verifies the sections of the PC-98 and the notes of its model limits.
    #[test]
    fn the_pc98_form_follows_the_design() {
        let target = Target::Pc98;
        assert_eq!(
            keys(target, EditorSection::Machine),
            [
                "machine",
                "cpu-mode",
                "boot-device",
                "dos-version",
                "bios",
                "ems",
                "xms"
            ]
        );
        assert_eq!(
            keys(target, EditorSection::Media),
            ["fdd1", "fdd2", "cdrom", "hdd1", "hdd2"]
        );
        assert_eq!(
            keys(target, EditorSection::Sound),
            ["soundboard", "adpcm-ram", "fm-crossfade", "midi"]
        );
        assert_eq!(
            keys(target, EditorSection::Display),
            [
                "aspect-mode",
                "window-mode",
                "crt",
                "access-lights",
                "scaling",
                "line-doubling",
                "force-gdc-clock",
                "graphicboard"
            ]
        );
        assert_eq!(
            keys(target, EditorSection::Advanced),
            ["printer", "enable-extractor"]
        );
        let cdrom = machine_factory::config::settings::find_setting("cdrom").expect("key");
        assert_eq!(
            ignored_note(cdrom, model("PC9801RA")).as_deref(),
            Some("PC9801RA has no CD-ROM drive. PC9821AS and AP only.")
        );
        assert_eq!(ignored_note(cdrom, model("PC9821AP")), None);
        let cpu_mode = machine_factory::config::settings::find_setting("cpu-mode").expect("key");
        assert_eq!(
            ignored_note(cpu_mode, model("PC9801RA")).as_deref(),
            Some("PC9801RA runs at a fixed 20\u{A0}MHz. PC9801F, VM and VX only.")
        );
    }

    #[cfg(feature = "towns")]
    /// Verifies the machine section of the FM Towns and that every model reads `bios`.
    #[test]
    fn the_towns_form_has_the_bios_switch() {
        let target = Target::Towns;
        assert_eq!(
            keys(target, EditorSection::Machine),
            ["machine", "cpu-mode", "boot-device", "bios", "towns-pad"]
        );
        let bios = machine_factory::config::settings::find_setting("bios").expect("key");
        for name in ["FMTowns", "FMTownsIICX", "FMTownsIIMX"] {
            assert_eq!(ignored_note(bios, model(name)), None, "{name}");
        }
    }

    #[cfg(feature = "fm7")]
    /// Verifies the machine section of the FM-7 and that only the FM-77AV reads `fm7-mouse`.
    #[test]
    fn the_fm7_form_limits_the_mouse_to_the_fm77av() {
        assert_eq!(
            keys(Target::Fm7, EditorSection::Machine),
            ["machine", "boot-mode", "fm7-mouse"]
        );
        let mouse = machine_factory::config::settings::find_setting("fm7-mouse").expect("key");
        assert_eq!(
            ignored_note(mouse, model("FM7")).as_deref(),
            Some("FM7 has no mouse port. FM77AV only.")
        );
        assert_eq!(ignored_note(mouse, model("FM77AV")), None);
    }

    #[cfg(feature = "pc60")]
    /// Verifies the media and the sound of the PC-6000, the floppy drives that only the PC-6601
    /// models have and the crossfade that only the SR models have.
    #[test]
    fn the_pc6000_form_limits_its_floppy_drives_and_its_crossfade() {
        let target = Target::Pc60;
        assert_eq!(
            keys(target, EditorSection::Media),
            ["fdd1", "fdd2", "cartridge", "cassette"]
        );
        assert_eq!(keys(target, EditorSection::Sound), ["fm-crossfade"]);
        let crossfade =
            machine_factory::config::settings::find_setting("fm-crossfade").expect("key");
        assert_eq!(
            ignored_note(crossfade, model("PC6001")).as_deref(),
            Some("PC6001 has no FM sound chip. PC6001MK2SR and PC6601SR only.")
        );
        assert_eq!(ignored_note(crossfade, model("PC6601SR")), None);
        let fdd1 = machine_factory::config::settings::find_setting("fdd1").expect("key");
        assert_eq!(
            ignored_note(fdd1, model("PC6001MK2SR")).as_deref(),
            Some("PC6001MK2SR has no floppy drive. PC6601 and PC6601SR only.")
        );
        assert_eq!(ignored_note(fdd1, model("PC6601SR")), None);
    }

    #[cfg(feature = "msx")]
    /// Verifies the media of the MSX and the floppy drives that only the MSX2 and the MSX2+ have.
    #[test]
    fn the_msx_form_limits_its_floppy_drives() {
        let target = Target::Msx;
        assert_eq!(
            keys(target, EditorSection::Media),
            ["fdd1", "fdd2", "cartridge", "cassette"]
        );
        for key in ["fdd1", "fdd2"] {
            let drive = machine_factory::config::settings::find_setting(key).expect("key");
            assert_eq!(
                ignored_note(drive, model("MSX")).as_deref(),
                Some("MSX has no floppy drive. MSX2 and MSX2PLUS only."),
                "{key}"
            );
            assert_eq!(ignored_note(drive, model("MSX2")), None, "{key}");
            assert_eq!(ignored_note(drive, model("MSX2PLUS")), None, "{key}");
        }
    }

    /// Verifies that every model limit disables its key on the other models of the family with a note, and enables it on its own models.
    #[test]
    fn model_limits_disable_the_other_models_with_a_note() {
        for system in compiled_systems() {
            let target = MachineSelection::of_system(system)
                .expect("compiled system")
                .target();
            for (_, source) in form_fields(target) {
                let Some(setting) = source.setting() else {
                    continue;
                };
                for model in models_of(target) {
                    let note = ignored_note(setting, self::model(model));
                    let limited = setting
                        .limit_for(target)
                        .is_some_and(|limit| !limit.models.contains(&model));
                    assert_eq!(note.is_some(), limited, "{} on {model}", setting.key);
                    if let Some(note) = note {
                        assert!(note.starts_with(model), "{note}");
                        assert!(note.ends_with(" only."), "{note}");
                    }
                }
            }
        }
    }

    /// Verifies that the model names of a note drop the start they share up to a digit only where a letter follows.
    #[test]
    fn model_names_shorten_after_their_shared_digits() {
        assert_eq!(
            short_model_names(&["PC9821AS", "PC9821AP"]),
            ["PC9821AS", "AP"]
        );
        assert_eq!(
            short_model_names(&["PC9801F", "PC9801VM", "PC9801VX"]),
            ["PC9801F", "VM", "VX"]
        );
        assert_eq!(
            short_model_names(&["PC6601", "PC6601SR"]),
            ["PC6601", "PC6601SR"]
        );
        assert_eq!(
            short_model_names(&["PC9801VX", "PC9801RS", "PC9801RA", "PC9821AS", "PC9821AP"]),
            ["VX", "RS", "RA", "AS", "AP"]
        );
        assert_eq!(
            short_model_names(&["X68000SUPER", "X68000XVI"]),
            ["X68000SUPER", "XVI"]
        );
        assert_eq!(
            short_model_names(&["FMTownsIICX", "FMTownsIIMX"]),
            ["FMTownsIICX", "FMTownsIIMX"]
        );
        assert_eq!(
            short_model_names(&["PC6001MK2SR", "PC6601SR"]),
            ["PC6001MK2SR", "PC6601SR"]
        );
        assert_eq!(short_model_names(&["X1TURBO"]), ["X1TURBO"]);
        assert!(short_model_names(&[]).is_empty());
    }

    /// Verifies the sentence of a section without fields.
    #[test]
    fn an_empty_section_tells_its_system() {
        let text = EditorSection::Sound
            .empty_text(&"PC-88")
            .map(|message| english().display(message).to_string());
        assert_eq!(text.as_deref(), Some("The PC-88 has no sound settings."));
        assert!(EditorSection::Metadata.empty_text(&"PC-88").is_none());
    }

    /// Verifies that the settings page shows the host keys of the table grouped by section in the order of its tabs, the ROM keys of the compiled families, and no system or game key.
    #[test]
    fn the_settings_page_shows_the_host_keys_by_section() {
        let fields = host_fields();
        let keys = |section: EditorSection| -> Vec<&'static str> {
            fields
                .iter()
                .filter(|(field_section, _)| *field_section == section)
                .map(|(_, source)| source.key())
                .collect()
        };
        assert_eq!(
            keys(EditorSection::Folders),
            ["config-folder", "roms-folder", "gui-font"]
        );
        assert_eq!(
            keys(EditorSection::VideoAndAudio),
            ["backend", "gui-theme", "gui-language", "audio-volume"]
        );
        let compiled = Families::compiled();
        let roms: Vec<&'static str> = SETTINGS
            .iter()
            .filter(|setting| setting.section == Some(Section::Roms))
            .filter(|setting| setting.families.intersects(compiled))
            .map(|setting| setting.key)
            .collect();
        assert_eq!(keys(EditorSection::Roms), roms);
        for system in machine_factory::config::systems::compiled_systems() {
            assert!(roms.contains(&system.rom_key), "{}", system.rom_key);
        }
        let sections: Vec<EditorSection> = fields.iter().map(|(section, _)| *section).collect();
        let mut sorted = sections.clone();
        sorted.sort_by_key(|section| {
            SETTINGS_SECTIONS
                .iter()
                .position(|candidate| candidate == section)
        });
        assert_eq!(sections, sorted);
        for (section, source) in &fields {
            let setting = source.setting().expect("a table key");
            assert_eq!(setting.scope, Scope::Host, "{}", setting.key);
            assert!(SETTINGS_SECTIONS.contains(section), "{}", setting.key);
        }
        for key in ["machine", "crt", "fdd1", "window-mode", "debug-bios"] {
            assert!(
                fields.iter().all(|(_, source)| source.key() != key),
                "{key}"
            );
        }
        assert_eq!(
            SETTINGS_SECTIONS.map(|section| english().text(section.caption())),
            ["Folders", "ROMs", "Video and audio"]
        );
    }
}
