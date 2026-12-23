//! The track list of a parsed control file and the placement of its tracks on the disc.
//!
//! The indices of a sheet count sectors from the start of a data file. The byte offset of an
//! index is the sum of the sectors before it, each with the sector size of its track. The last
//! track of a file gets the rest of the file.

use super::{
    CdError, FRAMES_PER_SECOND, SECONDS_PER_MINUTE, SECTOR_SIZE_COOKED, SECTOR_SIZE_RAW, Track,
    TrackType,
};

/// The largest number of sectors of a disc.
const MAX_DISC_SECTORS: u32 = i32::MAX as u32;

/// The highest possible LBA of the lead-out: 100 minutes, the range of an MSF time.
pub(super) const MAX_LEAD_OUT: u32 = 100 * SECONDS_PER_MINUTE * FRAMES_PER_SECOND;

/// The largest number of sectors in all gaps of a sheet that the data files lack: 100 minutes,
/// the range of an MSF time.
const MAX_MISSING_GAP_SECTORS: u64 = 450_000;

/// The largest track number of a disc.
pub(super) const MAX_TRACK_NUMBER: u8 = 99;

/// Layout of the stored sectors of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectorLayout {
    /// User data of 2048 bytes of a Mode 1 sector.
    Cooked,
    /// User data of 2048 bytes of a Mode 2 Form 1 sector.
    CookedMode2,
    /// Mode 1 frame of 2352 bytes.
    RawMode1,
    /// Mode 2 frame of 2352 bytes.
    RawMode2,
    /// Audio samples of 2352 bytes.
    Audio,
}

impl SectorLayout {
    /// Returns the number of stored bytes per sector.
    pub(super) const fn sector_size(self) -> u16 {
        match self {
            SectorLayout::Cooked | SectorLayout::CookedMode2 => SECTOR_SIZE_COOKED,
            SectorLayout::RawMode1 | SectorLayout::RawMode2 | SectorLayout::Audio => {
                SECTOR_SIZE_RAW
            }
        }
    }

    /// Returns the type of a track with these sectors.
    pub(super) const fn track_type(self) -> TrackType {
        match self {
            SectorLayout::Cooked
            | SectorLayout::CookedMode2
            | SectorLayout::RawMode1
            | SectorLayout::RawMode2 => TrackType::Data,
            SectorLayout::Audio => TrackType::Audio,
        }
    }
}

/// Position of an index in the data files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IndexPosition {
    /// Number of the data file in the order of the sheet.
    pub(super) file_index: usize,
    /// Number of sectors from the start of the data file.
    pub(super) sector: u32,
}

/// A track of a sheet.
#[derive(Debug, Clone)]
pub(super) struct SheetTrack {
    pub(super) number: u8,
    pub(super) sector_layout: SectorLayout,
    /// Start of the stored pregap.
    pub(super) index00: Option<IndexPosition>,
    /// Start of the track.
    pub(super) index01: IndexPosition,
    /// Length of a pregap that the data file lacks.
    pub(super) pregap_sectors: u32,
    /// Length of a postgap that the data file lacks.
    pub(super) postgap_sectors: u32,
}

/// The meaning of the content of a data file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileFormat {
    /// The stored sectors of the tracks.
    Raw,
    /// The samples of audio tracks in a WAVE or FLAC file.
    Sound,
}

/// A data file of a sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DataFile {
    pub(super) name: String,
    pub(super) format: FileFormat,
}

impl DataFile {
    /// Creates a file with stored sectors.
    pub(super) fn raw(name: &str) -> Self {
        Self {
            name: name.to_string(),
            format: FileFormat::Raw,
        }
    }
}

/// The content of a control file.
#[derive(Debug, Clone)]
pub(super) struct DiscSheet {
    pub(super) files: Vec<DataFile>,
    pub(super) tracks: Vec<SheetTrack>,
    /// Length of the last data file in bytes that the control file declares. A shorter file lacks
    /// data at its end.
    pub(super) declared_length: Option<u64>,
    /// A fact of the source files that keeps an exact copy of the disc from a CHD file.
    pub(super) defect: Option<String>,
}

/// The tracks of a sheet with their places on the disc.
#[derive(Debug, Clone)]
pub(super) struct Placement {
    pub(super) tracks: Vec<Track>,
    /// Number of sectors of the disc.
    pub(super) total_sectors: u32,
    /// The first sign of damage in the data files, or the defect of the sheet.
    pub(super) defect: Option<String>,
    /// Descriptions of the data that belongs to no track.
    pub(super) unused_data: Vec<String>,
}

/// Returns the defect of a disc with more than one session.
pub(super) fn session_defect(session_count: u32) -> Option<String> {
    (session_count > 1).then(|| {
        format!(
            "the disc has {session_count} sessions, and the division into sessions would be lost"
        )
    })
}

/// The sectors of one track in one data file.
struct Stretch {
    track_index: usize,
    file_index: usize,
    first_sector: u32,
    /// The highest index of the track in this file.
    last_index_sector: u32,
    byte_offset: u64,
    sector_count: u32,
}

/// Places the tracks of a sheet on the disc. `file_lengths` holds the byte length of each data file.
pub(super) fn place_tracks(sheet: &DiscSheet, file_lengths: &[u64]) -> Result<Placement, CdError> {
    check_track_numbers(&sheet.tracks)?;
    check_missing_gaps(&sheet.tracks)?;
    let stretches = measure_stretches(sheet, file_lengths)?;
    let maximum_sectors = maximum_disc_sectors(file_lengths);

    let mut tracks = Vec::with_capacity(sheet.tracks.len());
    let mut next_lba = 0u32;
    let mut defect = sheet.defect.clone();
    for (track_index, sheet_track) in sheet.tracks.iter().enumerate() {
        let mut track_stretches = stretches
            .iter()
            .filter(|stretch| stretch.track_index == track_index);
        let Some(first) = track_stretches.next() else {
            continue;
        };
        let stored_sectors = track_stretches.fold(first.sector_count, |sum, stretch| {
            sum.saturating_add(stretch.sector_count)
        });
        let first_offset = file_lengths[..first.file_index].iter().sum::<u64>() + first.byte_offset;

        let index01 = sheet_track.index01;
        let stored_pregap_sectors = if first.file_index == index01.file_index {
            index01.sector - first.first_sector
        } else {
            first.sector_count.saturating_add(index01.sector)
        };
        if stored_sectors <= stored_pregap_sectors {
            defect.get_or_insert_with(|| {
                format!(
                    "the data file lacks the data of track {}",
                    sheet_track.number
                )
            });
        }

        if first.file_index != index01.file_index && first.sector_count == 0 {
            defect.get_or_insert_with(|| {
                format!(
                    "the data file {} lacks the pregap of track {}",
                    first.file_index + 1,
                    sheet_track.number
                )
            });
        }

        let has_missing_pregap = sheet_track.pregap_sectors > 0;
        let (pregap_sectors, skipped_sectors) = if has_missing_pregap {
            (sheet_track.pregap_sectors, 0)
        } else {
            (stored_pregap_sectors, stored_pregap_sectors)
        };
        let sector_size = sheet_track.sector_layout.sector_size();
        let sector_count = stored_sectors.saturating_sub(skipped_sectors);

        let pregap_lba = next_lba;
        let advance_lba = |lba: u32, sectors: u32| {
            lba.checked_add(sectors)
                .filter(|&end| end <= maximum_sectors)
                .ok_or_else(|| {
                    CdError::ParseError(format!(
                        "track {} ends beyond the largest disc of {maximum_sectors} sectors",
                        sheet_track.number
                    ))
                })
        };
        let start_lba = advance_lba(pregap_lba, pregap_sectors)?;
        let stored_end = advance_lba(start_lba, sector_count)?;
        next_lba = advance_lba(stored_end, sheet_track.postgap_sectors)?;

        tracks.push(Track {
            number: sheet_track.number,
            track_type: sheet_track.sector_layout.track_type(),
            sector_size,
            start_lba,
            pregap_lba,
            has_stored_pregap: pregap_sectors > 0 && !has_missing_pregap,
            sector_count,
            postgap_sectors: sheet_track.postgap_sectors,
            file_offset: first_offset + u64::from(skipped_sectors) * u64::from(sector_size),
            sector_layout: sheet_track.sector_layout,
        });
    }
    let (incomplete_sector, unused_data) = inspect_files(sheet, file_lengths, &stretches);
    Ok(Placement {
        tracks,
        total_sectors: next_lba,
        defect: defect.or(incomplete_sector),
        unused_data,
    })
}

/// Describes the first data file that ends inside a sector, and the data that belongs to no track.
fn inspect_files(
    sheet: &DiscSheet,
    file_lengths: &[u64],
    stretches: &[Stretch],
) -> (Option<String>, Vec<String>) {
    let mut incomplete_sector = None;
    let mut unused_data = Vec::new();
    for (file_index, &length) in file_lengths.iter().enumerate() {
        let file_number = file_index + 1;
        let sound_file = sheet
            .files
            .get(file_index)
            .filter(|file| file.format == FileFormat::Sound);
        let sector_size = u64::from(SECTOR_SIZE_RAW);
        let mut file_stretches = stretches
            .iter()
            .filter(|stretch| stretch.file_index == file_index);
        let Some(first) = file_stretches.next() else {
            if length > 0 {
                unused_data.push(if let Some(file) = sound_file {
                    format!(
                        "The {} sectors of the sound file {} belong to no track",
                        length / sector_size,
                        file.name
                    )
                } else {
                    format!("The data file {file_number} with {length} bytes belongs to no track")
                });
            }
            continue;
        };
        if first.byte_offset > 0 {
            let number = sheet.tracks[first.track_index].number;
            let sector = first.first_sector;
            unused_data.push(if let Some(file) = sound_file {
                format!(
                    "Track {number} begins at sector {sector} of the sound file {}. The {sector} \
                     sectors in front of it belong to no track",
                    file.name
                )
            } else {
                format!(
                    "Track {number} begins at sector {sector} of the data file {file_number}. The \
                     {} bytes in front of it belong to no track",
                    first.byte_offset
                )
            });
        }
        let last = file_stretches.next_back().unwrap_or(first);
        let sector_layout = sheet.tracks[last.track_index].sector_layout;
        let rest = length.saturating_sub(last.byte_offset) % u64::from(sector_layout.sector_size());
        if rest > 0 && incomplete_sector.is_none() {
            incomplete_sector = Some(format!(
                "the data file {file_number} ends with an incomplete sector of {rest} bytes"
            ));
        }
    }
    (incomplete_sector, unused_data)
}

/// Checks that the track numbers ascend and lie in the range of a disc.
fn check_track_numbers(tracks: &[SheetTrack]) -> Result<(), CdError> {
    let mut previous_number = 0;
    for track in tracks {
        if !(1..=MAX_TRACK_NUMBER).contains(&track.number) {
            return Err(CdError::ParseError(format!(
                "track number {} lies outside of 1 to {MAX_TRACK_NUMBER}",
                track.number
            )));
        }
        if track.number <= previous_number {
            return Err(CdError::ParseError(format!(
                "track {} follows track {previous_number}",
                track.number
            )));
        }
        previous_number = track.number;
    }
    Ok(())
}

/// Checks the total length of the gaps that the data files lack.
fn check_missing_gaps(tracks: &[SheetTrack]) -> Result<(), CdError> {
    let mut total_sectors = 0u64;
    for track in tracks {
        total_sectors += u64::from(track.pregap_sectors) + u64::from(track.postgap_sectors);
        if total_sectors > MAX_MISSING_GAP_SECTORS {
            return Err(CdError::ParseError(format!(
                "the gaps without data up to track {} have {total_sectors} sectors. The limit is \
                 {MAX_MISSING_GAP_SECTORS} sectors",
                track.number
            )));
        }
    }
    Ok(())
}

/// Returns the largest number of sectors of a disc with data files of the given byte lengths. The
/// sectors without data have the length of one CD at most.
fn maximum_disc_sectors(file_lengths: &[u64]) -> u32 {
    let stored_sectors = file_lengths.iter().sum::<u64>() / u64::from(SECTOR_SIZE_COOKED);
    let sectors = stored_sectors + u64::from(MAX_LEAD_OUT);
    sectors.min(MAX_DISC_SECTORS.into()) as u32
}

/// Splits the data files into the stretches of the tracks. A track whose INDEX 00 lies in the
/// file before INDEX 01 has two stretches, all other tracks have one.
fn measure_stretches(sheet: &DiscSheet, file_lengths: &[u64]) -> Result<Vec<Stretch>, CdError> {
    let mut stretches: Vec<Stretch> = Vec::with_capacity(sheet.tracks.len() + 1);
    for (track_index, track) in sheet.tracks.iter().enumerate() {
        let index01 = track.index01;
        let first = track.index00.unwrap_or(index01);
        if (first.file_index, first.sector) > (index01.file_index, index01.sector) {
            return Err(CdError::ParseError(format!(
                "INDEX 01 of track {} lies before its INDEX 00",
                track.number
            )));
        }

        let mut last_stretch_start = first;
        if first.file_index != index01.file_index {
            if index01.file_index - first.file_index > 1 {
                return Err(CdError::ParseError(format!(
                    "INDEX 00 of track {} lies more than one FILE before its INDEX 01",
                    track.number
                )));
            }
            let stretch = start_stretch(sheet, file_lengths, &mut stretches, track_index, first)?;
            check_split_pregap(sheet, file_lengths, stretches.last(), &stretch)?;
            stretches.push(stretch);
            last_stretch_start = IndexPosition {
                file_index: index01.file_index,
                sector: 0,
            };
        }
        let mut stretch = start_stretch(
            sheet,
            file_lengths,
            &mut stretches,
            track_index,
            last_stretch_start,
        )?;
        stretch.last_index_sector = index01.sector;
        stretches.push(stretch);
    }
    Ok(stretches)
}

/// Returns the stretch of a track from `first` to the end of its file. The stretch before it in
/// the same file ends there.
fn start_stretch(
    sheet: &DiscSheet,
    file_lengths: &[u64],
    stretches: &mut [Stretch],
    track_index: usize,
    first: IndexPosition,
) -> Result<Stretch, CdError> {
    let track = &sheet.tracks[track_index];
    let sector_size = u64::from(track.sector_layout.sector_size());
    let previous = stretches
        .last_mut()
        .filter(|previous| previous.file_index == first.file_index);
    let byte_offset = if let Some(previous) = previous {
        let previous_track = &sheet.tracks[previous.track_index];
        if first.sector < previous.last_index_sector {
            return Err(CdError::ParseError(format!(
                "track {} begins before INDEX 01 of track {}",
                track.number, previous_track.number
            )));
        }
        previous.sector_count = first.sector - previous.first_sector;
        let previous_size = u64::from(previous_track.sector_layout.sector_size());
        previous.byte_offset + u64::from(previous.sector_count) * previous_size
    } else {
        u64::from(first.sector) * sector_size
    };
    let stored_bytes = file_lengths[first.file_index].saturating_sub(byte_offset);
    Ok(Stretch {
        track_index,
        file_index: first.file_index,
        first_sector: first.sector,
        last_index_sector: first.sector,
        byte_offset,
        sector_count: u32::try_from(stored_bytes / sector_size).unwrap_or(u32::MAX),
    })
}

/// Checks that `stretch`, the part of a pregap in the file before INDEX 01, continues without a
/// gap in the next file. `previous` is the stretch before it.
fn check_split_pregap(
    sheet: &DiscSheet,
    file_lengths: &[u64],
    previous: Option<&Stretch>,
    stretch: &Stretch,
) -> Result<(), CdError> {
    let track = &sheet.tracks[stretch.track_index];
    let sector_size = track.sector_layout.sector_size();
    if let Some(previous) = previous
        && previous.file_index == stretch.file_index
    {
        let previous_track = &sheet.tracks[previous.track_index];
        let previous_size = previous_track.sector_layout.sector_size();
        if previous_size != sector_size {
            return Err(CdError::UnsupportedFormat(format!(
                "INDEX 00 of track {} with {sector_size} bytes per sector lies in the FILE of \
                 track {} with {previous_size} bytes per sector",
                track.number, previous_track.number
            )));
        }
    }

    let file_length = file_lengths[stretch.file_index];
    if stretch.byte_offset > file_length {
        return Err(CdError::ParseError(format!(
            "INDEX 00 of track {} lies past the end of its FILE",
            track.number
        )));
    }
    if !(file_length - stretch.byte_offset).is_multiple_of(u64::from(sector_size)) {
        return Err(CdError::ParseError(format!(
            "the FILE with INDEX 00 of track {} ends with an incomplete sector",
            track.number
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            CdImage,
            tests::{assert_layout, assert_raw_sectors, numbered_sectors},
        },
        *,
    };

    #[test]
    fn multi_file_cue_uses_file_relative_indices() {
        let cue = r#"FILE "track01.bin" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
FILE "track02.bin" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:02:00
"#;
        let file_one = vec![0x11u8; 4 * 2352];
        let file_two = vec![0xAAu8; 152 * 2352];

        let image = CdImage::from_cue_files(cue, vec![file_one, file_two]).unwrap();

        let track_one = image.track(1).unwrap();
        assert_eq!(track_one.start_lba, 0);
        assert_eq!(track_one.sector_count, 4);

        let track_two = image.track(2).unwrap();
        assert_eq!(track_two.pregap_lba, 4);
        assert_eq!(track_two.start_lba, 154);
        assert_eq!(track_two.sector_count, 2);

        let mut buf = [0u8; 2048];
        assert!(image.read_sector(0, &mut buf).is_some());

        let mut raw_buf = [0u8; 2352];
        assert!(image.read_sector_raw(154, &mut raw_buf).is_some());
        assert!(raw_buf.iter().all(|&byte| byte == 0xAA));
    }

    #[test]
    fn cue_with_pregap_directive() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:10:00
"#;
        // Track 1: LBA 0 to 749. Pregap of track 2: LBA 750 to 899. Track 2 starts at LBA 900.
        let bin_data = vec![0u8; 2048 * 750 + 2352 * 100];
        let image = CdImage::from_cue(cue, bin_data).unwrap();

        assert_eq!(image.track_count(), 2);
        let t1 = image.track(1).unwrap();
        assert_eq!(t1.start_lba, 0);
        assert_eq!(t1.sector_count, 750);

        let t2 = image.track(2).unwrap();
        assert_eq!(t2.start_lba, 900);
        assert_eq!(t2.pregap_lba, 750);
        assert_eq!(t2.pregap_sectors(), 150);
        assert!(!t2.has_stored_pregap);
    }

    #[test]
    fn single_file_sheet_with_all_kinds_of_pregaps() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:03
  TRACK 03 AUDIO
    INDEX 00 00:00:05
    INDEX 01 00:00:06
  TRACK 04 AUDIO
    PREGAP 00:00:03
    INDEX 00 00:00:08
    INDEX 01 00:00:10
  TRACK 05 AUDIO
    INDEX 01 00:00:11
";
        let image = CdImage::from_cue(sheet, numbered_sectors(1..14)).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 3, 5, 2, false),
                (3, 7, 8, 2, true),
                (4, 10, 13, 3, false),
                (5, 16, 16, 2, false),
            ],
        );
        assert_raw_sectors(
            &image,
            &[1, 2, 3, 0, 0, 4, 5, 6, 7, 8, 0, 0, 0, 9, 10, 11, 12, 13],
        );
    }

    #[test]
    fn multi_file_sheet_with_all_kinds_of_pregaps() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:00
FILE \"3.bin\" BINARY
  TRACK 03 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:00:01
FILE \"4.bin\" BINARY
  TRACK 04 AUDIO
    PREGAP 00:00:01
    INDEX 00 00:00:00
    INDEX 01 00:00:02
";
        let files = [1..3, 3..5, 5..8, 8..11].map(numbered_sectors);
        let image = CdImage::from_cue_files(sheet, files.into()).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 2, false),
                (2, 2, 4, 2, false),
                (3, 6, 7, 2, true),
                (4, 9, 10, 3, false),
            ],
        );
        assert_raw_sectors(&image, &[1, 2, 0, 0, 3, 4, 5, 6, 7, 0, 8, 9, 10]);
    }

    #[test]
    fn pregap_directive_has_no_effect_on_the_first_track() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    PREGAP 00:02:00
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:03
";
        let image = CdImage::from_cue(sheet, numbered_sectors(1..6)).unwrap();
        assert_layout(&image, &[(1, 0, 0, 3, false), (2, 3, 5, 2, false)]);
        assert_raw_sectors(&image, &[1, 2, 3, 0, 0, 4, 5]);
    }

    #[test]
    fn first_track_with_pregap_directive_keeps_its_stored_pregap() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    PREGAP 00:02:00
    INDEX 00 00:00:00
    INDEX 01 00:00:02
  TRACK 02 AUDIO
    PREGAP 00:00:01
    INDEX 01 00:00:04
";
        let image = CdImage::from_cue(sheet, numbered_sectors(1..7)).unwrap();
        assert_layout(&image, &[(1, 0, 2, 2, true), (2, 4, 5, 2, false)]);
        assert_raw_sectors(&image, &[1, 2, 3, 4, 0, 5, 6]);
    }

    /// Returns the message of the error of a CUE sheet.
    fn error_message(sheet: &str, files: Vec<Vec<u8>>) -> String {
        CdImage::from_cue_files(sheet, files)
            .unwrap_err()
            .to_string()
    }

    /// Builds cooked sectors. Each byte of a sector holds its number.
    fn cooked_sectors(numbers: std::ops::Range<u8>) -> Vec<u8> {
        numbers.flat_map(|number| [number; 2048]).collect()
    }

    /// Checks the user data of each sector of the disc. `None` marks a sector without user data.
    fn assert_user_data(image: &CdImage, expected: &[Option<u8>]) {
        assert_eq!(image.total_sectors(), expected.len() as u32);
        for (lba, byte) in expected.iter().enumerate() {
            let mut user_data = [0xEE; 2048];
            let length = image.read_sector(lba as u32, &mut user_data);
            assert_eq!(length, byte.map(|_| 2048), "LBA {lba}");
            assert!(
                byte.is_none_or(|byte| user_data == [byte; 2048]),
                "LBA {lba}"
            );
        }
    }

    #[test]
    fn postgaps_follow_their_tracks() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
    POSTGAP 00:00:02
  TRACK 02 AUDIO
    PREGAP 00:00:01
    INDEX 01 00:00:02
    POSTGAP 00:00:01
  TRACK 03 AUDIO
    INDEX 00 00:00:04
    INDEX 01 00:00:05
    POSTGAP 00:00:03
";
        let image = CdImage::from_cue(sheet, numbered_sectors(1..8)).unwrap();
        assert_layout(
            &image,
            &[(1, 0, 0, 2, false), (2, 4, 5, 2, false), (3, 8, 9, 2, true)],
        );
        let postgaps: Vec<u32> = image
            .tracks()
            .iter()
            .map(|track| track.postgap_sectors)
            .collect();
        assert_eq!(postgaps, [2, 1, 3]);
        assert_raw_sectors(&image, &[1, 2, 0, 0, 0, 3, 4, 0, 5, 6, 7, 0, 0, 0]);
        for (lba, number) in [(1, 1), (2, 1), (3, 1), (7, 2), (8, 3), (11, 3), (13, 3)] {
            assert_eq!(image.track_with_pregap_for_lba(lba).unwrap().number, number);
        }
        assert_eq!(image.track_for_lba(3).unwrap().number, 1);
        assert_eq!(image.track_for_lba(13).unwrap().number, 3);
        assert!(image.track_with_pregap_for_lba(14).is_none());
    }

    #[test]
    fn a_data_postgap_gives_zeros() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
    POSTGAP 00:00:02
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 01 00:00:00
    POSTGAP 00:00:01
";
        let files = vec![cooked_sectors(1..3), numbered_sectors(3..4)];
        let image = CdImage::from_cue_files(sheet, files).unwrap();
        assert_user_data(&image, &[Some(1), Some(2), Some(0), Some(0), None, None]);
        let mut frame = [0xEE; 2352];
        assert_eq!(image.read_sector_raw(3, &mut frame), Some(2352));
        assert_eq!(frame, [0; 2352]);
        assert_eq!(image.first_unreadable_sector(0), 6);
    }

    #[test]
    fn tracks_of_one_file_can_have_different_sector_sizes() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:03
  TRACK 03 AUDIO
    INDEX 00 00:00:05
    INDEX 01 00:00:06
  TRACK 04 MODE1/2048
    INDEX 00 00:00:08
    INDEX 01 00:00:09
";
        let data = [
            cooked_sectors(1..4),
            numbered_sectors(4..9),
            cooked_sectors(9..13),
            vec![0xEE; 100],
        ]
        .concat();
        let image = CdImage::from_cue(sheet, data).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 3, 5, 2, false),
                (3, 7, 8, 2, true),
                (4, 10, 11, 3, true),
            ],
        );
        let offsets: Vec<u64> = image
            .tracks()
            .iter()
            .map(|track| track.file_offset)
            .collect();
        let audio_start = 3 * 2048;
        assert_eq!(
            offsets,
            [
                0,
                audio_start,
                audio_start + 3 * 2352,
                audio_start + 5 * 2352 + 2048
            ]
        );
        for (lba, byte) in [(3, 0), (4, 0), (5, 4), (6, 5), (7, 6), (8, 7), (9, 8)] {
            let mut frame = [0xEE; 2352];
            assert_eq!(image.read_sector_raw(lba, &mut frame), Some(2352));
            assert_eq!(frame, [byte; 2352], "LBA {lba}");
        }
        let mut expected = vec![Some(1), Some(2), Some(3)];
        expected.extend([None; 7]);
        expected.extend([Some(9), Some(10), Some(11), Some(12)]);
        assert_user_data(&image, &expected);
    }

    #[test]
    fn index00_in_the_file_before_index01() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:00:03
FILE \"2.bin\" BINARY
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    INDEX 00 00:00:02
FILE \"3.bin\" BINARY
    INDEX 01 00:00:01
  TRACK 04 AUDIO
    PREGAP 00:00:02
    INDEX 00 00:00:03
FILE \"4.bin\" BINARY
    INDEX 01 00:00:01
";
        let files = [1..6, 6..9, 9..13, 13..15].map(numbered_sectors);
        let image = CdImage::from_cue_files(sheet, files.into()).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 3, 5, 2, true),
                (3, 7, 9, 2, true),
                (4, 11, 13, 3, false),
            ],
        );
        assert_raw_sectors(
            &image,
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0, 0, 12, 13, 14],
        );
    }

    #[test]
    fn index00_at_the_end_of_the_file_before_index01() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:00:02
FILE \"2.bin\" BINARY
    INDEX 01 00:00:00
";
        let files = [1..3, 3..5].map(numbered_sectors);
        let image = CdImage::from_cue_files(sheet, files.into()).unwrap();
        assert_layout(&image, &[(1, 0, 0, 2, false), (2, 2, 2, 2, false)]);
        assert_raw_sectors(&image, &[1, 2, 3, 4]);
    }

    #[test]
    fn index00_in_the_file_before_index01_needs_whole_sectors_of_one_size() {
        let sheet = |mode: &str, index00: &str| {
            format!(
                "FILE \"1.bin\" BINARY
  TRACK 01 {mode}
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 {index00}
FILE \"2.bin\" BINARY
    INDEX 01 00:00:00
"
            )
        };
        for (mode, index00, first_length, expected) in [
            (
                "MODE1/2048",
                "00:00:02",
                4 * 2048,
                "INDEX 00 of track 2 with 2352 bytes per sector lies in the FILE of track 1 with \
                 2048 bytes per sector",
            ),
            (
                "AUDIO",
                "00:00:05",
                4 * 2352,
                "INDEX 00 of track 2 lies past the end of its FILE",
            ),
            (
                "AUDIO",
                "00:00:02",
                4 * 2352 + 1,
                "the FILE with INDEX 00 of track 2 ends with an incomplete sector",
            ),
        ] {
            let files = vec![vec![0; first_length], vec![0; 2352]];
            let message = error_message(&sheet(mode, index00), files);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn index00_lies_at_most_one_file_before_index01() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 00 00:00:00
FILE \"2.bin\" BINARY
FILE \"3.bin\" BINARY
    INDEX 01 00:00:00
";
        let message = error_message(sheet, vec![vec![0; 2352]; 3]);
        assert!(
            message.contains("INDEX 00 of track 1 lies more than one FILE before its INDEX 01"),
            "{message}"
        );
    }

    #[test]
    fn misplaced_tracks_give_errors() {
        for (tracks, expected) in [
            (
                "TRACK 01 AUDIO\nINDEX 00 00:00:02\nINDEX 01 00:00:01",
                "INDEX 01 of track 1 lies before its INDEX 00",
            ),
            (
                "TRACK 01 AUDIO\nINDEX 01 00:00:00\nFILE \"2.bin\" BINARY\nINDEX 00 00:00:00",
                "INDEX 01 of track 1 lies before its INDEX 00",
            ),
            (
                "TRACK 01 AUDIO\nINDEX 01 00:00:02\nTRACK 02 AUDIO\nINDEX 01 00:00:01",
                "track 2 begins before INDEX 01 of track 1",
            ),
            (
                "TRACK 01 AUDIO\nINDEX 00 00:00:00\nINDEX 01 00:00:02\nTRACK 02 AUDIO\n\
                 INDEX 00 00:00:01\nINDEX 01 00:00:03",
                "track 2 begins before INDEX 01 of track 1",
            ),
            (
                "TRACK 00 AUDIO\nINDEX 01 00:00:00",
                "track number 0 lies outside of 1 to 99",
            ),
            (
                "TRACK 100 AUDIO\nINDEX 01 00:00:00",
                "track number 100 lies outside of 1 to 99",
            ),
            (
                "TRACK 02 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 00:00:01",
                "track 2 follows track 2",
            ),
            (
                "TRACK 01 AUDIO\nINDEX 00 00:00:00\nINDEX 01 954437:00:00",
                "track 1 ends beyond the largest disc",
            ),
        ] {
            let sheet = format!("FILE \"1.bin\" BINARY\n{tracks}\n");
            let file_count = sheet.matches("FILE").count();
            let message = error_message(&sheet, vec![vec![0; 5 * 2352]; file_count]);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn indices_past_the_end_of_the_file_give_empty_tracks() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 90:00:00
    INDEX 01 99:59:74
";
        let image = CdImage::from_cue(sheet, cooked_sectors(1..4)).unwrap();
        assert_layout(
            &image,
            &[(1, 0, 0, 405_000, false), (2, 405_000, 449_999, 0, true)],
        );
        let mut frame = [0; 2352];
        assert_eq!(image.first_unreadable_sector(0), 3);
        for lba in [3, 404_999, 405_000, 449_998, 449_999, u32::MAX] {
            assert_eq!(image.first_unreadable_sector(lba), lba);
            assert!(image.read_sector_raw(lba, &mut frame).is_none());
            assert!(image.read_sector(lba, &mut frame).is_none());
        }
    }

    #[test]
    fn missing_gaps_have_a_limit_of_100_minutes() {
        let sheet = |postgap: &str| {
            format!(
                "FILE \"disc.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
    POSTGAP 50:00:00
  TRACK 02 AUDIO
    PREGAP 49:59:74
    INDEX 01 00:00:01
    POSTGAP {postgap}
"
            )
        };
        let image = CdImage::from_cue(&sheet("00:00:01"), numbered_sectors(1..3)).unwrap();
        assert_eq!(image.total_sectors(), 450_002);
        for (postgap, total) in [("00:00:02", "450001"), ("954437:00:00", "4295416499")] {
            let message = error_message(&sheet(postgap), vec![numbered_sectors(1..3)]);
            let expected = format!("the gaps without data up to track 2 have {total} sectors");
            assert!(message.contains(&expected), "{message}");
        }
    }

    /// Verifies that only the size of the data files extends a disc beyond the length of a CD.
    #[test]
    fn the_length_of_a_disc_follows_its_data_files() {
        let sheet = |sector| DiscSheet {
            files: vec![DataFile::raw("disc.bin")],
            tracks: vec![SheetTrack {
                number: 1,
                sector_layout: SectorLayout::Cooked,
                index00: Some(IndexPosition {
                    file_index: 0,
                    sector: 0,
                }),
                index01: IndexPosition {
                    file_index: 0,
                    sector,
                },
                pregap_sectors: 0,
                postgap_sectors: 0,
            }],
            declared_length: None,
            defect: None,
        };
        let place = |sector, length| place_tracks(&sheet(sector), &[length]);
        assert_eq!(place(450_000, 2047).unwrap().total_sectors, 450_000);
        assert_eq!(place(450_001, 2048).unwrap().total_sectors, 450_001);
        let error = place(450_001, 2047).unwrap_err().to_string();
        assert!(
            error.contains("track 1 ends beyond the largest disc of 450000 sectors"),
            "{error}"
        );
        // A disc of 8 GiB.
        assert_eq!(place(0, 8 << 30).unwrap().total_sectors, 4 << 20);
    }
}
