//! The media dialog: a tab for each removable media drive of the machine, the
//! configured images of the drive with a filter, and the insert and eject
//! actions.

use std::{convert::Infallible, fmt::Write, path::PathBuf};

use gui::{
    Rect,
    component::{Component, Layer, Status, Update},
    ui::{
        Align, Button, ButtonKind, Icon, ListState, PATH_LINE_HEIGHT, RowContent, RowMark, Tab,
        Truncation, UiContext, UiId, label, list, modal_in, tab_bar, text_field,
    },
};
use i18n::Key;
use stack_vec::StackVec;

use crate::texts::{common, media};

/// The size of the dialog panel in logical units.
pub(crate) const PANEL_SIZE: (f32, f32) = (640.0, 540.0);

/// The height of the tab bar in logical units.
pub(crate) const TAB_BAR_HEIGHT: f32 = 40.0;

/// The id of the image list.
const LIST_ID: &str = "images";

/// The id of the modal layer of the dialog.
const MEDIA_LAYER_ID: &str = "media";

/// The most drives of the dialog: two floppy drives and the CD-ROM drive.
pub(crate) const MAXIMUM_DRIVES: usize = 3;

/// The removable media drives of a machine in tab order.
pub(crate) type Drives = StackVec<Drive, MAXIMUM_DRIVES>;

/// A removable media drive that the dialog changes the medium of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Drive {
    /// The floppy drive with this 0-based index.
    Floppy(usize),
    /// The CD-ROM drive.
    CdRom,
}

impl Drive {
    /// The key of the caption of the tab of the drive.
    fn caption(self) -> Key {
        match self {
            Drive::Floppy(0) => media::FDD_1,
            Drive::Floppy(_) => media::FDD_2,
            Drive::CdRom => media::CD_ROM,
        }
    }

    /// The icon of the drive and its images.
    fn icon(self) -> Icon {
        match self {
            Drive::Floppy(_) => Icon::Disk,
            Drive::CdRom => Icon::Disc,
        }
    }

    /// The key of the title of the dialog while the tab of the drive is selected.
    fn title(self) -> Key {
        match self {
            Drive::Floppy(_) => media::INSERT_DISK_TITLE,
            Drive::CdRom => media::INSERT_DISC_TITLE,
        }
    }

    /// The key of the caption of the eject row while the drive holds a medium.
    fn eject_caption(self) -> Key {
        match self {
            Drive::Floppy(_) => media::EJECT_DISK,
            Drive::CdRom => media::EJECT_DISC,
        }
    }

    /// The key of the caption of the eject row while the drive is empty.
    fn empty_caption(self) -> Key {
        match self {
            Drive::Floppy(_) => media::NO_DISK,
            Drive::CdRom => media::NO_DISC,
        }
    }

    /// The name of the drive in log lines.
    pub(crate) fn log_name(self) -> &'static str {
        match self {
            Drive::Floppy(0) => "FDD1",
            Drive::Floppy(_) => "FDD2",
            Drive::CdRom => "CD-ROM",
        }
    }
}

/// The drives of a machine with removable media, in tab order: the floppy
/// drives up to the two the configuration can fill, then the CD-ROM drive.
pub(crate) fn available_drives(floppy_drives: u8, cdrom: bool) -> Drives {
    let mut drives: Drives = (0..usize::from(floppy_drives.min(2)))
        .map(Drive::Floppy)
        .collect();
    if cdrom {
        drives.push(Drive::CdRom);
    }
    drives
}

/// A disk image that the configuration offers for a drive.
#[derive(Debug, Clone)]
pub(crate) struct ImageEntry {
    /// The path of the image file.
    pub(crate) path: PathBuf,
    /// The file name that the list shows.
    pub(crate) name: String,
    /// The file name in lowercase for the filter.
    folded_name: String,
}

impl ImageEntry {
    /// An entry for the image file at `path`.
    pub(crate) fn new(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let folded_name = name.to_lowercase();
        Self {
            path,
            name,
            folded_name,
        }
    }
}

/// The images of a drive and its loaded image in a pass.
#[derive(Clone, Copy)]
pub(crate) struct DriveMedia<'a> {
    /// The images the configuration offers for the drive.
    pub(crate) entries: &'a [ImageEntry],
    /// The index of the loaded image in `entries`.
    pub(crate) loaded: Option<usize>,
}

/// What the user can ask the media dialog to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaMessage {
    /// The tab bar selects the tab `tab`, whose drive holds the image `loaded`.
    SwitchTab {
        /// The index of the tab.
        tab: usize,
        /// The index of the loaded image of the drive of the tab.
        loaded: Option<usize>,
    },
    /// The text of the filter field changed.
    FilterChanged,
    /// The user picked another row of the list.
    SelectionChanged {
        /// The picked entry. `None` is the eject row.
        selection: Option<usize>,
    },
    /// The close button or the cancel button closes the dialog without a change.
    Close,
    /// The insert button, an activated row or a submitted filter chooses the
    /// selected row.
    Choose,
}

/// The change that the media dialog closes with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaChoice {
    /// The image `index` goes into `drive`, then the dialog closes.
    Insert {
        /// The drive.
        drive: Drive,
        /// The index of the image in the entries of the drive.
        index: usize,
    },
    /// The medium of `drive` comes out, then the dialog closes.
    Eject {
        /// The drive.
        drive: Drive,
    },
}

/// The action of a media hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HotkeyAction {
    /// The dialog opens on the tab with this index.
    Open(usize),
    /// The open dialog switches to the tab with this index.
    Switch(usize),
    /// The open dialog closes.
    Close,
    /// The machine has no such drive.
    Unavailable,
}

/// The action of the hotkey of `pressed` on a machine with `drives`, while
/// the dialog shows the tab `open_tab` or is closed.
pub(crate) fn hotkey_action(
    drives: &[Drive],
    open_tab: Option<usize>,
    pressed: Drive,
) -> HotkeyAction {
    let Some(index) = drives.iter().position(|&drive| drive == pressed) else {
        return HotkeyAction::Unavailable;
    };
    match open_tab {
        None => HotkeyAction::Open(index),
        Some(tab) if tab == index => HotkeyAction::Close,
        Some(_) => HotkeyAction::Switch(index),
    }
}

/// The filter text `filter` in the form that [`matching_entries`] compares:
/// trimmed and in lowercase.
pub(crate) fn fold_filter(filter: &str) -> String {
    filter.trim().to_lowercase()
}

/// The indices of the entries whose file name holds the folded filter
/// `folded_filter` of [`fold_filter`], ignoring the case.
pub(crate) fn matching_entries<'a>(
    entries: &'a [ImageEntry],
    folded_filter: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    entries
        .iter()
        .enumerate()
        .filter(move |(_, entry)| entry.folded_name.contains(folded_filter))
        .map(|(index, _)| index)
}

/// The tab and the images that the visible rows of a [`MediaDialog`] come
/// from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowsSource {
    /// The selected tab.
    tab: usize,
    /// The address of the first image.
    address: usize,
    /// The number of images.
    count: usize,
}

impl RowsSource {
    /// The source of the rows of `entries` on the tab `tab`.
    fn new(tab: usize, entries: &[ImageEntry]) -> Self {
        Self {
            tab,
            address: entries.as_ptr().addr(),
            count: entries.len(),
        }
    }
}

/// The selection among the visible `rows` for the `preferred` entry: the
/// preferred entry when it is visible, else the first visible entry, else
/// the eject row. While `filtering`, the first visible entry also takes the
/// place of a preferred eject row that the user did not pick with
/// `eject_chosen`. `None` selects the eject row.
fn visible_selection(
    preferred: Option<usize>,
    rows: &[usize],
    filtering: bool,
    eject_chosen: bool,
) -> Option<usize> {
    match preferred {
        Some(entry) if rows.contains(&entry) => Some(entry),
        Some(_) => rows.first().copied(),
        None if filtering && !eject_chosen => rows.first().copied(),
        None => None,
    }
}

/// The list row of `selection` among the visible `rows`. The eject row is
/// row 0.
fn row_of(selection: Option<usize>, rows: &[usize]) -> usize {
    selection
        .and_then(|entry| rows.iter().position(|&row| row == entry))
        .map_or(0, |position| position + 1)
}

/// The state of the open media dialog.
pub(crate) struct MediaDialog {
    /// The drives of the machine, one tab each.
    drives: Drives,
    /// The selected tab.
    tab: usize,
    /// The filter text.
    filter: String,
    /// The filter text of the visible rows.
    rows_filter: String,
    /// The filter text of the visible rows in the form of [`fold_filter`].
    folded_filter: String,
    /// The tab and the images of the visible rows. `None` before the first
    /// pass.
    rows_source: Option<RowsSource>,
    /// The indices of the entries that pass the filter.
    rows: Vec<usize>,
    /// The scroll position and the selected row of the list.
    list: ListState,
    /// The entry of the current drive that the user picked or that the
    /// drive holds. A filter that hides it leaves it in place. `None`
    /// selects the eject row.
    preferred: Option<usize>,
    /// Whether the user picked the eject row under the current filter.
    eject_chosen: bool,
    /// The selected entry among the visible rows. `None` selects the eject
    /// row.
    selection: Option<usize>,
    /// Whether the next pass scrolls the selected row into view.
    reveal: bool,
    /// The path of the selected image, written again in each pass.
    path_text: String,
    /// The message buffer.
    messages: Vec<MediaMessage>,
}

impl MediaDialog {
    /// A dialog over `drives` on the tab `tab`, with the image `loaded` of
    /// that drive selected.
    pub(crate) fn new(drives: Drives, tab: usize, loaded: Option<usize>) -> Self {
        Self {
            drives,
            tab,
            filter: String::new(),
            rows_filter: String::new(),
            folded_filter: String::new(),
            rows_source: None,
            rows: Vec::new(),
            list: ListState::new(),
            preferred: loaded,
            eject_chosen: false,
            selection: loaded,
            reveal: true,
            path_text: String::new(),
            messages: Vec::new(),
        }
    }

    /// The drives of the tabs.
    pub(crate) fn drives(&self) -> &[Drive] {
        &self.drives
    }

    /// The selected tab.
    pub(crate) fn tab(&self) -> usize {
        self.tab
    }

    /// Selects the tab `tab` and the image `loaded` of its drive.
    pub(crate) fn switch_tab(&mut self, tab: usize, loaded: Option<usize>) {
        self.tab = tab.min(self.drives.len().saturating_sub(1));
        self.preferred = loaded;
        self.eject_chosen = false;
        self.selection = loaded;
        self.list = ListState::new();
        self.reveal = true;
    }

    /// Fills the visible rows with the entries of `entries` that pass the
    /// filter. The rows keep their buffer and refill only when the filter,
    /// the tab or the images change.
    fn refresh_rows(&mut self, entries: &[ImageEntry]) {
        let source = RowsSource::new(self.tab, entries);
        let filter_changed = self.rows_filter != self.filter;
        if !filter_changed && self.rows_source == Some(source) {
            return;
        }
        if filter_changed {
            self.rows_filter.clone_from(&self.filter);
            self.folded_filter = fold_filter(&self.filter);
        }
        self.rows.clear();
        self.rows
            .extend(matching_entries(entries, &self.folded_filter));
        self.rows_source = Some(source);
    }

    /// Draws the panel of the dialog centered in `area` and pushes the
    /// messages of the pass before the message that ends the dialog. `media`
    /// holds the images of each drive in the order of the tabs. Returns the
    /// message that ends the dialog.
    fn panel(
        &mut self,
        context: &mut UiContext,
        area: Rect,
        media: &[DriveMedia],
        messages: &mut Vec<MediaMessage>,
    ) -> Option<MediaMessage> {
        let Some(&drive) = self.drives.get(self.tab) else {
            return Some(MediaMessage::Close);
        };
        let theme = context.theme;
        let catalog = context.catalog;
        let gap = theme.gap;
        let response = modal_in(
            context,
            MEDIA_LAYER_ID,
            area,
            PANEL_SIZE,
            catalog.text(drive.title()),
        );
        let mut ending = response.closed.then_some(MediaMessage::Close);

        let (tabs_area, rest) = response.content.cut_top(TAB_BAR_HEIGHT);
        let mut tabs = [Tab::new("", None); MAXIMUM_DRIVES];
        for (tab, drive) in tabs.iter_mut().zip(&self.drives) {
            *tab = Tab::new(catalog.text(drive.caption()), Some(drive.icon()));
        }
        let shown = self.drives.len().min(MAXIMUM_DRIVES);
        let mut tab = self.tab;
        let switched = tab_bar(context, "drives", tabs_area, &tabs[..shown], &mut tab);
        if switched {
            let loaded = media.get(tab).and_then(|media| media.loaded);
            messages.push(MediaMessage::SwitchTab { tab, loaded });
        }
        let DriveMedia { entries, loaded } = media.get(self.tab).copied().unwrap_or(DriveMedia {
            entries: &[],
            loaded: None,
        });

        let (filter_area, rest) = rest.cut_top(gap * 1.5).1.cut_top(theme.control_height);
        let filter = text_field(
            context,
            "filter",
            filter_area,
            &mut self.filter,
            catalog.text(media::FILTER_PLACEHOLDER),
        );
        if filter.changed {
            messages.push(MediaMessage::FilterChanged);
        }
        self.refresh_rows(entries);
        // The selection among the visible rows follows the rows of the input, so the view keeps
        // it. It reads the pick of the eject row as the update of a filter change leaves it.
        let rows = &self.rows;
        let selection = visible_selection(
            self.preferred,
            rows,
            !self.filter.trim().is_empty(),
            self.eject_chosen && !filter.changed,
        );
        if selection != self.selection || filter.changed {
            self.selection = selection;
            self.reveal = true;
        }
        if self.reveal {
            self.list.select(row_of(self.selection, rows));
            self.reveal = false;
        }

        let (footer, rest) = rest.cut_bottom(theme.control_height);
        let (path_line, rest) = rest.cut_top(gap).1.cut_top(PATH_LINE_HEIGHT);
        let list_area = rest.cut_top(gap * 0.5).1.cut_bottom(gap * 1.5).1;

        context.default_focus(UiId::from(LIST_ID));
        let list_response = list(
            context,
            LIST_ID,
            list_area,
            rows.len() + 1,
            &mut self.list,
            |context, row| {
                if row.index == 0 {
                    let (caption, marker) = match loaded {
                        Some(_) => (drive.eject_caption(), None),
                        None => (drive.empty_caption(), Some(Icon::Check)),
                    };
                    RowContent::new(catalog.text(caption))
                        .icon(Some(Icon::Eject))
                        .mark(marker.map(RowMark::Marker))
                        .show(context, row);
                } else {
                    let entry = rows[row.index - 1];
                    let marker = (loaded == Some(entry)).then_some(Icon::Check);
                    RowContent::new(&entries[entry].name)
                        .icon(Some(drive.icon()))
                        .mark(marker.map(RowMark::Marker))
                        .show(context, row);
                }
            },
        );
        self.selection = match self.list.selected {
            0 => None,
            row => rows.get(row - 1).copied(),
        };
        // A tab switch of the same pass selects the loaded image of the new tab instead.
        if list_response.selection_changed && !switched {
            messages.push(MediaMessage::SelectionChanged {
                selection: self.selection,
            });
        }
        if rows.is_empty() {
            let hint = if entries.is_empty() {
                catalog.text(media::NO_IMAGES)
            } else {
                catalog.text(media::NO_MATCH)
            };
            let hint_area = Rect::new(
                list_area.x,
                list_area.y + gap + theme.row_height,
                list_area.width,
                theme.row_height,
            );
            label(
                context,
                hint_area,
                &theme.small(),
                hint,
                Align::Center,
                Truncation::End,
            );
        }

        if let Some(entry) = self.selection {
            self.path_text.clear();
            let _ = write!(self.path_text, "{}", entries[entry].path.display());
            let (icon_area, path_area) = path_line.cut_left(theme.icon_size);
            context.icon(
                icon_area,
                Icon::Folder,
                theme.icon_size,
                theme.colors.text_dim,
            );
            label(
                context,
                path_area.cut_left(gap).1,
                &theme.small(),
                &self.path_text,
                Align::Start,
                Truncation::Middle,
            );
        }

        let (caption, icon) = match self.selection {
            Some(_) => (common::INSERT, Icon::Check),
            None => (common::EJECT, Icon::Eject),
        };
        let insert = Button::new("insert", catalog.text(caption))
            .icon(icon)
            .kind(ButtonKind::Primary);
        let cancel = Button::new("cancel", catalog.text(common::CANCEL));
        let (insert_area, footer) = footer.cut_right(insert.width(context));
        let cancel_area = footer.cut_right(gap).1.cut_right(cancel.width(context)).0;
        if cancel.show(context, cancel_area) {
            ending = Some(MediaMessage::Close);
        }
        let insert = insert.show(context, insert_area);

        let filter_activates = filter.submitted && (self.filter.is_empty() || !rows.is_empty());
        if insert || list_response.activated.is_some() || filter_activates {
            ending = Some(MediaMessage::Choose);
        }
        ending
    }
}

impl Component for MediaDialog {
    type Message = MediaMessage;
    type Output = MediaChoice;
    type Effect = Infallible;
    type Input<'a> = &'a [DriveMedia<'a>];

    const LAYER: Layer = Layer::Modal(MEDIA_LAYER_ID);

    fn messages(&mut self) -> &mut Vec<MediaMessage> {
        &mut self.messages
    }

    /// Draws one pass of the dialog centered in `area`. `media` holds the
    /// images of each drive in the order of the tabs.
    fn view(
        &mut self,
        context: &mut UiContext,
        area: Rect,
        media: &[DriveMedia<'_>],
        messages: &mut Vec<MediaMessage>,
    ) {
        if let Some(ending) = self.panel(context, area, media, messages) {
            messages.push(ending);
        }
    }

    fn update(
        &mut self,
        message: MediaMessage,
        _update: &mut Update<'_, Infallible>,
    ) -> Status<MediaChoice> {
        match message {
            MediaMessage::SwitchTab { tab, loaded } => {
                self.switch_tab(tab, loaded);
                Status::Open
            }
            MediaMessage::FilterChanged => {
                self.eject_chosen = false;
                Status::Open
            }
            MediaMessage::SelectionChanged { selection } => {
                self.preferred = selection;
                self.eject_chosen = selection.is_none();
                Status::Open
            }
            MediaMessage::Close => Status::Closed,
            MediaMessage::Choose => {
                let Some(&drive) = self.drives.get(self.tab) else {
                    return Status::Closed;
                };
                Status::Done(match self.selection {
                    Some(index) => MediaChoice::Insert { drive, index },
                    None => MediaChoice::Eject { drive },
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gui::{
        Color,
        component::run,
        ui::{Navigation, ThemeKind, Viewport},
    };

    use super::*;
    use crate::{
        gui_test_support::{GuiHarness, apply},
        texts::{
            LanguageCatalog,
            repository::{RepositoryLanguage, repository_languages},
        },
    };

    /// The image files of the test dialog.
    const FILES: [&str; 12] = [
        "System Disk.d88",
        "Ys II - Ancient Ys Vanished The Final Chapter (Disk A).d88",
        "ドラゴンスレイヤー英雄伝説 (ディスク1).hdm",
        "ドラゴンスレイヤー英雄伝説 (ディスク2).hdm",
        "Brandish (Disk 1 of 4).fdi",
        "Touhou Reiiden - Highly Responsive to Prayers (1996)(Amusement Makers)[Disk 1 of 2][Japanese].fdi",
        "信長の野望・全国版.d88",
        "Rusty (1993)(C-Lab).hdm",
        "Sorcerian.d88",
        "幻影都市 (Disk 1).fdi",
        "Lemmings.d88",
        "Xak - The Art of Visual Stage.d88",
    ];

    /// The entries of `names` in a folder.
    fn entries(names: &[&str]) -> Vec<ImageEntry> {
        names
            .iter()
            .map(|name| ImageEntry::new(PathBuf::from("/home/user/Emulation/PC-98").join(name)))
            .collect()
    }

    /// The images and the loaded image of each drive of `media` and `loaded`.
    fn drive_media(
        media: &[Vec<ImageEntry>; 3],
        loaded: [Option<usize>; 3],
    ) -> Vec<DriveMedia<'_>> {
        media
            .iter()
            .zip(loaded)
            .map(|(entries, loaded)| DriveMedia { entries, loaded })
            .collect()
    }

    /// Runs one pass of `dialog` over `media` in front of a background with the pending
    /// input of `gui`.
    fn frame(
        gui: &mut GuiHarness,
        dialog: &mut MediaDialog,
        media: &[DriveMedia],
    ) -> Status<MediaChoice> {
        gui.frame(|context| {
            let bounds = context.bounds();
            context.fill(bounds, Color::hex(0x204080));
            run(dialog, context, bounds, media, &mut |never| match never {})
        })
    }

    /// The pass state of a dialog without a window and the dialog.
    struct Harness {
        /// The fonts, the theme and the pass state.
        gui: GuiHarness,
        /// The dialog.
        dialog: MediaDialog,
        /// The images of the floppy drives and the CD-ROM drive.
        media: [Vec<ImageEntry>; 3],
        /// The loaded image of each drive.
        loaded: [Option<usize>; 3],
    }

    impl Harness {
        /// A dialog on the first floppy drive at `viewport` in the theme
        /// `kind` with the English texts.
        fn new(viewport: Viewport, kind: ThemeKind) -> Self {
            Self::with_catalog(viewport, kind, LanguageCatalog::English)
        }

        /// A dialog on the first floppy drive at `viewport` in the theme
        /// `kind` with the texts of `catalog`.
        fn with_catalog(viewport: Viewport, kind: ThemeKind, catalog: LanguageCatalog) -> Self {
            Self {
                gui: GuiHarness::with_viewport(viewport, kind, catalog),
                dialog: MediaDialog::new(available_drives(2, true), 0, Some(3)),
                media: [entries(&FILES), entries(&FILES[..4]), Vec::new()],
                loaded: [Some(3), None, None],
            }
        }

        /// Runs one pass with the pending input and then the passes that the
        /// dialog asks for, at most four, as the session does. Stops after the
        /// first pass that ends the dialog. Returns the status of the last pass.
        fn pass(&mut self) -> Status<MediaChoice> {
            let media = drive_media(&self.media, self.loaded);
            let mut status = frame(&mut self.gui, &mut self.dialog, &media);
            for _ in 0..4 {
                if !matches!(status, Status::Open) || !self.gui.state.take_pass_request() {
                    break;
                }
                status = frame(&mut self.gui, &mut self.dialog, &media);
            }
            status
        }

        /// Runs one pass with the pending input and returns the allocations, the text fills
        /// and the wraps of the pass.
        fn counted_pass(&mut self) -> (usize, usize, usize) {
            let media = drive_media(&self.media, self.loaded);
            let dialog = &mut self.dialog;
            let gui = &mut self.gui;
            let (allocations, (fills, (wraps, _))) =
                test_support::allocation::count_allocations(|| {
                    gui::ui::count_fills(|| gui::ui::count_wraps(|| frame(gui, dialog, &media)))
                });
            (allocations, fills, wraps)
        }

        /// Runs one pass with the navigation event `navigation`.
        fn navigate(&mut self, navigation: Navigation) -> Status<MediaChoice> {
            self.gui.input.navigation = Some(navigation);
            self.pass()
        }

        /// Runs one pass with the committed text `text`.
        fn type_text(&mut self, text: &str) -> Status<MediaChoice> {
            self.gui.input.text.push_str(text);
            self.pass()
        }

        /// Runs one pass with confirm.
        fn confirm(&mut self) -> Status<MediaChoice> {
            self.gui.input.confirm = true;
            self.pass()
        }

        /// Runs one pass with cancel.
        fn cancel(&mut self) -> Status<MediaChoice> {
            self.gui.input.cancel = true;
            self.pass()
        }
    }

    #[test]
    fn drives_follow_the_machine() {
        assert!(available_drives(0, false).is_empty());
        assert_eq!(*available_drives(1, false), [Drive::Floppy(0)]);
        assert_eq!(
            *available_drives(4, true),
            [Drive::Floppy(0), Drive::Floppy(1), Drive::CdRom]
        );
        assert_eq!(*available_drives(0, true), [Drive::CdRom]);
    }

    #[test]
    fn hotkeys_open_switch_and_close() {
        let drives = available_drives(2, false);
        assert_eq!(
            hotkey_action(&drives, None, Drive::Floppy(1)),
            HotkeyAction::Open(1)
        );
        assert_eq!(
            hotkey_action(&drives, Some(1), Drive::Floppy(1)),
            HotkeyAction::Close
        );
        assert_eq!(
            hotkey_action(&drives, Some(1), Drive::Floppy(0)),
            HotkeyAction::Switch(0)
        );
        assert_eq!(
            hotkey_action(&drives, None, Drive::CdRom),
            HotkeyAction::Unavailable
        );
        assert_eq!(
            hotkey_action(&drives, Some(0), Drive::CdRom),
            HotkeyAction::Unavailable
        );
    }

    #[test]
    fn the_filter_ignores_case_and_keeps_the_order() {
        let entries = entries(&FILES);
        let matching =
            |filter: &str| matching_entries(&entries, &fold_filter(filter)).collect::<Vec<_>>();
        assert_eq!(matching(""), (0..FILES.len()).collect::<Vec<_>>());
        assert_eq!(matching(" ANCIENT ys "), vec![1]);
        assert_eq!(matching("DISK 1"), vec![4, 5, 9]);
        assert_eq!(matching("英雄伝説"), vec![2, 3]);
        assert!(matching("zzz").is_empty());
    }

    #[test]
    fn the_selection_stays_on_its_entry() {
        assert_eq!(visible_selection(Some(4), &[1, 4, 9], true, false), Some(4));
        assert_eq!(row_of(Some(4), &[1, 4, 9]), 2);
        assert_eq!(visible_selection(Some(3), &[1, 4, 9], true, false), Some(1));
        assert_eq!(visible_selection(Some(3), &[], true, false), None);
        assert_eq!(visible_selection(None, &[1, 4], false, false), None);
        assert_eq!(visible_selection(None, &[1, 4], true, false), Some(1));
        assert_eq!(visible_selection(None, &[1, 4], true, true), None);
        assert_eq!(row_of(None, &[1, 4]), 0);
    }

    /// The dialog over two floppy drives and the CD-ROM drive on the first
    /// floppy drive, with the image 3 selected.
    fn dialog() -> MediaDialog {
        MediaDialog::new(available_drives(2, true), 0, Some(3))
    }

    #[test]
    fn a_tab_switch_selects_the_loaded_image_of_its_message() {
        let mut dialog = dialog();
        dialog.eject_chosen = true;
        dialog.reveal = false;
        dialog.list.select(5);
        assert_eq!(
            apply(
                &mut dialog,
                MediaMessage::SwitchTab {
                    tab: 1,
                    loaded: Some(2)
                }
            ),
            (Status::Open, Vec::new())
        );
        assert_eq!(dialog.tab(), 1);
        assert_eq!(dialog.preferred, Some(2));
        assert_eq!(dialog.selection, Some(2));
        assert!(!dialog.eject_chosen);
        assert!(dialog.reveal);
        assert_eq!(dialog.list.selected, 0);
    }

    #[test]
    fn a_tab_switch_stays_on_the_last_drive() {
        let mut dialog = dialog();
        assert_eq!(
            apply(
                &mut dialog,
                MediaMessage::SwitchTab {
                    tab: 7,
                    loaded: None
                }
            ),
            (Status::Open, Vec::new())
        );
        assert_eq!(dialog.tab(), 2);
        assert_eq!(dialog.selection, None);
    }

    #[test]
    fn close_closes_without_a_change() {
        let mut dialog = dialog();
        assert_eq!(
            apply(&mut dialog, MediaMessage::Close),
            (Status::Closed, Vec::new())
        );
    }

    #[test]
    fn a_filter_change_forgets_the_picked_eject_row() {
        let mut dialog = dialog();
        dialog.preferred = None;
        dialog.eject_chosen = true;
        assert_eq!(
            apply(&mut dialog, MediaMessage::FilterChanged),
            (Status::Open, Vec::new())
        );
        assert!(!dialog.eject_chosen);
        assert_eq!(dialog.preferred, None);
    }

    #[test]
    fn a_selection_change_keeps_the_pick_of_the_user() {
        let mut dialog = dialog();
        assert_eq!(
            apply(
                &mut dialog,
                MediaMessage::SelectionChanged { selection: Some(5) }
            ),
            (Status::Open, Vec::new())
        );
        assert_eq!(dialog.preferred, Some(5));
        assert!(!dialog.eject_chosen);
        apply(
            &mut dialog,
            MediaMessage::SelectionChanged { selection: None },
        );
        assert_eq!(dialog.preferred, None);
        assert!(dialog.eject_chosen);
    }

    #[test]
    fn choose_inserts_the_selected_image() {
        let mut dialog = dialog();
        assert_eq!(
            apply(&mut dialog, MediaMessage::Choose),
            (
                Status::Done(MediaChoice::Insert {
                    drive: Drive::Floppy(0),
                    index: 3
                }),
                Vec::new()
            )
        );
    }

    #[test]
    fn choose_on_the_eject_row_ejects() {
        let mut dialog = dialog();
        dialog.selection = None;
        assert_eq!(
            apply(&mut dialog, MediaMessage::Choose),
            (
                Status::Done(MediaChoice::Eject {
                    drive: Drive::Floppy(0)
                }),
                Vec::new()
            )
        );
    }

    #[test]
    fn choose_after_a_tab_switch_uses_the_drive_of_the_new_tab() {
        let mut dialog = dialog();
        apply(
            &mut dialog,
            MediaMessage::SwitchTab {
                tab: 1,
                loaded: Some(1),
            },
        );
        assert_eq!(
            apply(&mut dialog, MediaMessage::Choose),
            (
                Status::Done(MediaChoice::Insert {
                    drive: Drive::Floppy(1),
                    index: 1
                }),
                Vec::new()
            )
        );
        apply(
            &mut dialog,
            MediaMessage::SwitchTab {
                tab: 2,
                loaded: None,
            },
        );
        assert_eq!(
            apply(&mut dialog, MediaMessage::Choose),
            (
                Status::Done(MediaChoice::Eject {
                    drive: Drive::CdRom
                }),
                Vec::new()
            )
        );
    }

    #[test]
    fn choose_without_drives_closes() {
        let mut dialog = MediaDialog::new(Drives::new(), 0, None);
        assert_eq!(
            apply(&mut dialog, MediaMessage::Choose),
            (Status::Closed, Vec::new())
        );
    }

    #[test]
    fn the_dialog_opens_on_the_loaded_image() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        assert_eq!(harness.pass(), Status::Open);
        assert_eq!(harness.dialog.list.selected, 4);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from(LIST_ID)));
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Insert {
                drive: Drive::Floppy(0),
                index: 3
            })
        );
    }

    #[test]
    fn the_eject_row_ejects() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Home);
        assert_eq!(harness.dialog.selection, None);
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Eject {
                drive: Drive::Floppy(0)
            })
        );
    }

    #[test]
    fn the_filter_keeps_the_selected_entry() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Previous);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("filter")));
        assert_eq!(harness.dialog.selection, Some(3));
        harness.type_text("英雄");
        assert_eq!(harness.dialog.selection, Some(3));
        assert_eq!(harness.dialog.list.selected, 2);
        harness.type_text("伝説 (ディスク1");
        assert_eq!(harness.dialog.selection, Some(2));
        assert_eq!(harness.dialog.list.selected, 1);
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Insert {
                drive: Drive::Floppy(0),
                index: 2
            })
        );
    }

    #[test]
    fn confirm_in_a_filter_without_matches_does_nothing() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Previous);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("filter")));
        harness.type_text("zzz");
        assert_eq!(harness.dialog.selection, None);
        assert_eq!(harness.confirm(), Status::Open);
        assert_eq!(harness.cancel(), Status::Open);
        assert!(harness.dialog.filter.is_empty());
        assert_eq!(harness.cancel(), Status::Closed);
    }

    #[test]
    fn a_filter_without_matches_keeps_the_preferred_entry() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Previous);
        harness.type_text("zzz");
        assert_eq!(harness.dialog.selection, None);
        for _ in 0..3 {
            harness.gui.input.backspace = true;
            harness.pass();
        }
        assert!(harness.dialog.filter.is_empty());
        assert_eq!(harness.dialog.selection, Some(3));
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Insert {
                drive: Drive::Floppy(0),
                index: 3
            })
        );
    }

    #[test]
    fn a_filter_on_an_empty_drive_selects_the_first_match() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.dialog = MediaDialog::new(available_drives(2, true), 0, None);
        harness.loaded = [None, None, None];
        harness.pass();
        harness.navigate(Navigation::Previous);
        harness.type_text("brandish");
        assert_eq!(harness.dialog.selection, Some(4));
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Insert {
                drive: Drive::Floppy(0),
                index: 4
            })
        );
    }

    #[test]
    fn a_picked_eject_row_stays_under_the_filter() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Previous);
        harness.type_text("disk");
        harness.navigate(Navigation::Next);
        harness.navigate(Navigation::Home);
        assert_eq!(harness.dialog.selection, None);
        harness.pass();
        assert_eq!(harness.dialog.selection, None);
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Eject {
                drive: Drive::Floppy(0)
            })
        );
    }

    #[test]
    fn the_first_filter_character_selects_the_first_match_in_its_frame() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::Home);
        assert_eq!(harness.dialog.selection, None);
        assert!(harness.dialog.eject_chosen);
        harness.navigate(Navigation::Previous);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("filter")));
        harness.gui.input.text.push('d');
        let media = drive_media(&harness.media, harness.loaded);
        assert_eq!(
            frame(&mut harness.gui, &mut harness.dialog, &media),
            Status::Open
        );
        assert_eq!(harness.dialog.selection, Some(0));
        assert_eq!(harness.dialog.list.selected, 1);
    }

    #[test]
    fn a_tab_switch_selects_the_loaded_image() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.loaded[1] = Some(2);
        harness.pass();
        harness.gui.input.navigation = Some(Navigation::NextTab);
        let media = drive_media(&harness.media, harness.loaded);
        assert_eq!(
            frame(&mut harness.gui, &mut harness.dialog, &media),
            Status::Open
        );
        assert!(harness.gui.state.take_pass_request());
        harness.pass();
        assert!(!harness.gui.state.take_pass_request());
        assert_eq!(harness.dialog.tab(), 1);
        assert_eq!(harness.dialog.selection, Some(2));
        assert_eq!(harness.dialog.list.selected, 3);
        harness.navigate(Navigation::NextTab);
        assert_eq!(harness.dialog.tab(), 2);
        assert_eq!(harness.dialog.selection, None);
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Eject {
                drive: Drive::CdRom
            })
        );
        harness.dialog.switch_tab(0, Some(5));
        harness.pass();
        assert_eq!(harness.dialog.list.selected, 6);
    }

    /// Verifies that a steady pass of the dialog, the second pass with an unchanged state,
    /// allocates nothing, fills no text and wraps no text, with the focus on the list and on
    /// the filter with a filter text.
    #[test]
    fn a_steady_pass_allocates_nothing() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.pass();
        assert_eq!(harness.gui.state.focused(), Some(UiId::from(LIST_ID)));
        assert_eq!(
            harness.counted_pass(),
            (0, 0, 0),
            "the list holds the focus"
        );
        assert!(!harness.gui.state.take_pass_request());
        harness.navigate(Navigation::Previous);
        harness.type_text("disk");
        harness.pass();
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("filter")));
        assert_eq!(harness.dialog.rows, [0, 1, 4, 5, 9]);
        assert_eq!(
            harness.counted_pass(),
            (0, 0, 0),
            "the filter holds the focus"
        );
        assert!(!harness.gui.state.take_pass_request());
    }

    #[test]
    fn the_buttons_close_and_insert() {
        let mut harness = Harness::new(Viewport::new(1024, 768, 1.0), ThemeKind::Dark);
        harness.pass();
        harness.navigate(Navigation::End);
        harness.navigate(Navigation::Down);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("insert")));
        assert_eq!(
            harness.confirm(),
            Status::Done(MediaChoice::Insert {
                drive: Drive::Floppy(0),
                index: FILES.len() - 1
            })
        );
        harness.navigate(Navigation::Left);
        assert_eq!(harness.gui.state.focused(), Some(UiId::from("cancel")));
        assert_eq!(harness.confirm(), Status::Closed);
    }

    /// Renders the dialog at `scale` in the theme `kind` with the texts of
    /// the catalog of `language` on each tab and with a filter.
    fn screenshots(scale: f32, kind: ThemeKind, language: &RepositoryLanguage) {
        let width = (960.0 * scale) as u32;
        let height = (680.0 * scale) as u32;
        let mut harness = Harness::with_catalog(
            Viewport::new(width, height, scale),
            kind,
            language.catalog(),
        );
        harness.loaded[1] = Some(1);
        harness.pass();
        harness.navigate(Navigation::Down);
        let render = |harness: &Harness, name: &str| {
            harness
                .gui
                .write_screenshot(&format!("media_dialog_{name}_{scale}x"));
        };
        render(&harness, "fdd1");
        harness.navigate(Navigation::NextTab);
        harness.pass();
        render(&harness, "fdd2");
        harness.navigate(Navigation::NextTab);
        harness.pass();
        render(&harness, "cdrom");
        harness.navigate(Navigation::NextTab);
        harness.navigate(Navigation::Previous);
        harness.type_text("ディスク");
        harness.gui.input.composition.push_str("いち");
        harness.pass();
        render(&harness, "filter");
    }

    /// Writes the screenshots of the media dialog in both themes and in
    /// every language of the repository at the scales 1 and 2.
    #[test]
    #[ignore = "writes screenshots into the directory of GUI_SHOTS"]
    fn media_dialog_screenshots() {
        for language in repository_languages() {
            for kind in [ThemeKind::Dark, ThemeKind::Light] {
                screenshots(1.0, kind, language);
                screenshots(2.0, kind, language);
            }
        }
    }
}
