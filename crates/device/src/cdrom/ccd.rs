//! CloneCD control file parser.
//!
//! The `[Entry N]` sections hold the table of contents. The PLBA of the entry of a track is the
//! start of the track. The `[TRACK N]` sections hold the mode and the indices of each track. A
//! track without a usable entry starts at its INDEX 1. An entry is usable when its PLBA lies
//! between the start of the track before and the first index of the next track. An INDEX 0
//! before the start of the track begins its pregap, any other INDEX 0 has no effect. An entry of
//! the lead-out with an impossible position has no effect.
//!
//! A file without `[TRACK N]` sections takes its tracks from the entries alone. The mode comes
//! from the sector header at the start of the track, and the pregap from the Q channel. The entry
//! of the lead-out must be present.
//!
//! The lead-out of a disc with one session gives the end of the last track. An IMG file with fewer
//! sectors lacks the end of the disc. An IMG file with more sectors extends the last track.
//!
//! All positions are LBAs. The sectors from LBA 0 to the start of the first track are its
//! pregap.

use common::{cd_sector::MODE_OFFSET, to_bcd};

use super::{
    CdError, SECTOR_SIZE_RAW,
    sheet::{
        DataFile, DiscSheet, IndexPosition, MAX_LEAD_OUT, MAX_TRACK_NUMBER, SectorLayout,
        SheetTrack, session_defect,
    },
    subchannel::{read_sub_q, sub_q_holds_position},
};

/// Point of the entry that holds the first track number.
const POINT_FIRST_TRACK: i64 = 0xA0;

/// Point of the entry that holds the last track number.
const POINT_LAST_TRACK: i64 = 0xA1;

/// Point of the entry that holds the LBA of the lead-out.
const POINT_LEAD_OUT: i64 = 0xA2;

/// ADR value of an entry that holds a position.
const ADR_POSITION: i64 = 1;

/// Control bit of a data track.
const CONTROL_DATA_TRACK: i64 = 0x04;

/// A section of a control file with its keys and values.
struct Section<'a> {
    name: &'a str,
    argument: Option<&'a str>,
    values: Vec<(&'a str, &'a str)>,
}

impl<'a> Section<'a> {
    /// Returns the last value of a key. The case of the key has no meaning.
    fn value(&self, key: &str) -> Option<&'a str> {
        self.values
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|&(_, value)| value)
    }

    /// Returns the last value of a key as a number.
    fn number(&self, key: &str) -> Result<Option<i64>, CdError> {
        let Some(value) = self.value(key) else {
            return Ok(None);
        };
        parse_number(value).map(Some).ok_or_else(|| {
            CdError::ParseError(format!(
                "invalid value {value} of {key} in section [{} {}]",
                self.name,
                self.argument.unwrap_or_default()
            ))
        })
    }

    /// Returns the LBA of the entry of a track or the lead-out.
    fn entry_lba(&self, owner: &str) -> Result<u32, CdError> {
        let lba = self.number("PLBA")?.ok_or_else(|| {
            CdError::ParseError(format!("the [Entry] section of {owner} misses PLBA"))
        })?;
        u32::try_from(lba)
            .map_err(|_| CdError::ParseError(format!("the PLBA {lba} of {owner} is not on a disc")))
    }

    /// Returns the number of the track whose position an `[Entry N]` section holds.
    fn track_number(&self) -> Option<u8> {
        let point = self.number("Point").ok()??;
        let adr = self.number("ADR").ok()?.unwrap_or(ADR_POSITION);
        u8::try_from(point)
            .ok()
            .filter(|number| (1..=MAX_TRACK_NUMBER).contains(number) && adr == ADR_POSITION)
    }

    /// Returns the number and the PLBA of the track whose position an `[Entry N]` section holds.
    fn track_start(&self) -> Option<(u8, u32)> {
        let number = self.track_number()?;
        let start = u32::try_from(self.number("PLBA").ok()??).ok()?;
        Some((number, start))
    }
}

/// Parses a decimal number or a hexadecimal number with the prefix 0x.
fn parse_number(value: &str) -> Option<i64> {
    match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(digits) => i64::from_str_radix(digits, 16).ok(),
        None => value.parse().ok(),
    }
}

/// Splits a control file into its sections.
fn split_sections(content: &str) -> Vec<Section<'_>> {
    let mut sections: Vec<Section> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if let Some(header) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            let mut parts = header.split_whitespace();
            sections.push(Section {
                name: parts.next().unwrap_or_default(),
                argument: parts.next(),
                values: Vec::new(),
            });
        } else if let Some((key, value)) = line.split_once('=')
            && let Some(section) = sections.last_mut()
        {
            section.values.push((key.trim(), value.trim()));
        }
    }
    sections
}

/// Parses a CloneCD control file. `image` holds the data of the IMG file and `subchannel` the
/// data of the SUB file.
pub(super) fn parse_ccd_sheet(
    content: &str,
    image: &[u8],
    subchannel: Option<&[u8]>,
) -> Result<DiscSheet, CdError> {
    let sections = split_sections(content);
    let named = |name: &'static str| {
        sections
            .iter()
            .filter(move |section| section.name.eq_ignore_ascii_case(name))
    };

    let mut tracks = named("TRACK")
        .map(parse_track_section)
        .collect::<Result<Vec<_>, _>>()?;
    if tracks.len() > usize::from(MAX_TRACK_NUMBER) {
        return Err(CdError::ParseError(format!(
            "the CCD file has more than {MAX_TRACK_NUMBER} [TRACK] sections"
        )));
    }
    let entries: Vec<&Section> = named("Entry").collect();
    let session_count = count_sessions(&sections);
    let image_sectors =
        u32::try_from(image.len() / usize::from(SECTOR_SIZE_RAW)).unwrap_or(u32::MAX);
    let mut defect = session_defect(session_count);
    let mut lead_out = None;
    if tracks.is_empty() {
        for disc in named("Disc") {
            check_session_count(disc.number("Sessions")?.unwrap_or(1))?;
        }
        let (entry_tracks, entry_lead_out) = read_entry_tracks(&entries, image, subchannel)?;
        tracks = entry_tracks;
        lead_out = Some(entry_lead_out);
    } else {
        // The IMG file of a disc with several sessions lacks the sectors between them.
        if session_count == 1 {
            let last_start = tracks.last().map_or(0, |track| track.index01.sector);
            match find_lead_out(&entries, last_start, image_sectors) {
                Ok(found) => lead_out = found,
                Err(error) => defect = Some(error.to_string()),
            }
        }
        defect = defect.or_else(|| find_missing_track(&tracks, &entries));
        let disc_sectors = image_sectors.max(lead_out.unwrap_or(0));
        apply_entry_starts(&mut tracks, &entries, disc_sectors.into());
    }
    if let Some(first) = tracks.first_mut() {
        first.index00 = Some(image_position(0));
    }
    Ok(DiscSheet {
        files: vec![DataFile::raw("image.img")],
        tracks,
        declared_length: lead_out.map(|sectors| u64::from(sectors) * u64::from(SECTOR_SIZE_RAW)),
        defect,
    })
}

/// Returns the highest number of sessions that a section names. Damaged values have no effect.
fn count_sessions(sections: &[Section]) -> u32 {
    let session_numbers = sections.iter().filter_map(|section| {
        let number = if section.name.eq_ignore_ascii_case("Disc") {
            section.number("Sessions").ok()??
        } else if section.name.eq_ignore_ascii_case("Entry") {
            section.number("Session").ok()??
        } else if section.name.eq_ignore_ascii_case("Session") {
            parse_number(section.argument?)?
        } else {
            return None;
        };
        u32::try_from(number).ok()
    });
    session_numbers.max().unwrap_or(1).max(1)
}

/// Returns the LBA of the lead-out, or `None` for a file without an entry of the lead-out. Fails for
/// a damaged entry. `last_start` is the start of the last track.
fn find_lead_out(
    entries: &[&Section],
    last_start: u32,
    image_sectors: u32,
) -> Result<Option<u32>, CdError> {
    let is_lead_out = |entry: &&&Section| {
        let adr = entry.number("ADR").ok().flatten().unwrap_or(ADR_POSITION);
        matches!(entry.number("Point"), Ok(Some(POINT_LEAD_OUT))) && adr == ADR_POSITION
    };
    let Some(entry) = entries.iter().rfind(is_lead_out) else {
        return Ok(None);
    };
    let lead_out = entry.entry_lba("the lead-out")?;
    check_lead_out(lead_out, last_start, image_sectors)?;
    Ok(Some(lead_out))
}

/// Describes the first track that only the `[TRACK N]` sections or only the `[Entry N]` sections
/// hold. A file without entries of tracks has no such track.
fn find_missing_track(tracks: &[SheetTrack], entries: &[&Section]) -> Option<String> {
    let entry_numbers: Vec<u8> = entries
        .iter()
        .filter_map(|entry| entry.track_number())
        .collect();
    if entry_numbers.is_empty() {
        return None;
    }
    let without_section = entry_numbers
        .iter()
        .find(|&&number| tracks.iter().all(|track| track.number != number));
    if let Some(number) = without_section {
        return Some(format!(
            "the CCD file has an entry of track {number}, but no section [TRACK {number}]"
        ));
    }
    let without_entry = tracks
        .iter()
        .find(|track| !entry_numbers.contains(&track.number))?;
    Some(format!(
        "the CCD file has the section [TRACK {number}], but no entry of track {number}",
        number = without_entry.number
    ))
}

/// Checks that a lead-out lies behind the start of the last track and on a disc.
fn check_lead_out(lead_out: u32, last_start: u32, image_sectors: u32) -> Result<(), CdError> {
    if lead_out <= last_start {
        return Err(CdError::ParseError(format!(
            "the last track at LBA {last_start} begins after the lead-out at LBA {lead_out}"
        )));
    }
    if lead_out > image_sectors.max(MAX_LEAD_OUT) {
        return Err(CdError::ParseError(format!(
            "the lead-out at LBA {lead_out} lies beyond the end of the largest disc"
        )));
    }
    Ok(())
}

/// Gives the tracks of the `[TRACK N]` sections the starts of the table of contents and removes
/// each INDEX 00 that does not lie before the start of its track.
fn apply_entry_starts(tracks: &mut [SheetTrack], entries: &[&Section], disc_sectors: u64) {
    let track_starts: Vec<(u8, u32)> = entries
        .iter()
        .filter_map(|entry| entry.track_start())
        .collect();
    let mut previous_start = None;
    for index in 0..tracks.len() {
        let end = tracks.get(index + 1).map_or(disc_sectors, |next| {
            let first_index = next.index00.map_or(next.index01.sector, |index00| {
                index00.sector.min(next.index01.sector)
            });
            u64::from(first_index)
        });
        let track = &mut tracks[index];
        let start = track_starts
            .iter()
            .filter(|&&(number, _)| number == track.number)
            .map(|&(_, start)| start)
            .find(|&start| {
                previous_start.is_none_or(|previous| start > previous) && u64::from(start) < end
            })
            .unwrap_or(track.index01.sector);
        track.index01 = image_position(start);
        track.index00 = track.index00.filter(|index00| index00.sector < start);
        previous_start = Some(start);
    }
}

/// Fails for a disc with more than one session. The IMG file lacks the sectors between them.
fn check_session_count(sessions: i64) -> Result<(), CdError> {
    if sessions > 1 {
        return Err(CdError::UnsupportedFormat(format!(
            "CCD file of a disc with {sessions} sessions. Only one session is supported"
        )));
    }
    Ok(())
}

/// Returns the position of a sector in the IMG file.
const fn image_position(sector: u32) -> IndexPosition {
    IndexPosition {
        file_index: 0,
        sector,
    }
}

/// Parses a `[TRACK N]` section.
fn parse_track_section(section: &Section) -> Result<SheetTrack, CdError> {
    let number_text = section
        .argument
        .ok_or_else(|| CdError::ParseError("[TRACK] section missing track number".into()))?;
    let number = number_text
        .parse::<u8>()
        .map_err(|_| CdError::ParseError(format!("invalid CCD track number: {number_text}")))?;

    let mut index00 = None;
    let mut index01 = None;
    for &(key, value) in &section.values {
        let Some(index_number) = parse_index_key(key) else {
            continue;
        };
        let sector = value.parse::<u32>().map_err(|_| {
            CdError::ParseError(format!(
                "invalid value {value} of INDEX {index_number} of track {number}"
            ))
        })?;
        match index_number {
            0 => index00 = Some(image_position(sector)),
            1 => index01 = Some(image_position(sector)),
            _ => {}
        }
    }

    let mode = section
        .value("MODE")
        .ok_or_else(|| CdError::ParseError(format!("track {number} missing MODE")))?;
    let sector_layout = match mode.parse::<u8>() {
        Ok(0) => SectorLayout::Audio,
        Ok(1) => SectorLayout::RawMode1,
        Ok(2) => SectorLayout::RawMode2,
        Ok(_) | Err(_) => {
            return Err(CdError::UnsupportedFormat(format!(
                "track {number} has the unsupported MODE {mode}"
            )));
        }
    };
    Ok(SheetTrack {
        number,
        sector_layout,
        index00,
        index01: index01
            .ok_or_else(|| CdError::ParseError(format!("track {number} missing INDEX 1")))?,
        pregap_sectors: 0,
        postgap_sectors: 0,
    })
}

/// Parses an "INDEX N" key of a `[TRACK N]` section and returns the index number.
fn parse_index_key(key: &str) -> Option<u32> {
    let (name, number) = key.split_at_checked(5)?;
    name.eq_ignore_ascii_case("INDEX")
        .then(|| number.trim().parse().ok())?
}

/// A track of the table of contents.
struct EntryTrack {
    number: u8,
    is_data: bool,
    start: u32,
}

/// Reads the tracks of a disc and the LBA of its lead-out from the `[Entry N]` sections.
fn read_entry_tracks(
    entries: &[&Section],
    image: &[u8],
    subchannel: Option<&[u8]>,
) -> Result<(Vec<SheetTrack>, u32), CdError> {
    let mut entry_tracks: Vec<EntryTrack> = Vec::new();
    let mut first_number = None;
    let mut last_number = None;
    let mut lead_out = None;
    for entry in entries {
        check_session_count(entry.number("Session")?.unwrap_or(1))?;
        if entry.number("ADR")?.unwrap_or(ADR_POSITION) != ADR_POSITION {
            continue;
        }
        let Some(point) = entry.number("Point")? else {
            continue;
        };
        match point {
            POINT_FIRST_TRACK => first_number = entry.number("PMin")?,
            POINT_LAST_TRACK => last_number = entry.number("PMin")?,
            POINT_LEAD_OUT => lead_out = Some(entry.entry_lba("the lead-out")?),
            _ => {
                let Some(number) = u8::try_from(point)
                    .ok()
                    .filter(|number| (1..=MAX_TRACK_NUMBER).contains(number))
                else {
                    continue;
                };
                entry_tracks.push(EntryTrack {
                    number,
                    is_data: entry.number("Control")?.unwrap_or(0) & CONTROL_DATA_TRACK != 0,
                    start: entry.entry_lba(&format!("track {number}"))?,
                });
            }
        }
    }

    entry_tracks.sort_by_key(|track| track.number);
    let ([first, ..], Some(last)) = (entry_tracks.as_slice(), entry_tracks.last()) else {
        return Err(CdError::ParseError("no tracks found in CCD sheet".into()));
    };
    let lead_out = lead_out.ok_or_else(|| {
        CdError::ParseError("CCD sheet without an [Entry] section of the lead-out".into())
    })?;
    let first_number = first_number.unwrap_or(i64::from(first.number));
    let last_number = last_number.unwrap_or(i64::from(last.number));
    check_entry_tracks(&entry_tracks, first_number, last_number, lead_out)?;
    let image_sectors = image.len() / usize::from(SECTOR_SIZE_RAW);
    check_lead_out(
        lead_out,
        0,
        u32::try_from(image_sectors).unwrap_or(u32::MAX),
    )?;

    let mut previous_start = 0;
    let mut tracks = Vec::with_capacity(entry_tracks.len());
    for track in &entry_tracks {
        let pregap_start = subchannel.map_or(track.start, |subchannel| {
            find_pregap_start(subchannel, track, previous_start)
        });
        tracks.push(SheetTrack {
            number: track.number,
            sector_layout: read_sector_layout(track, image)?,
            index00: (pregap_start < track.start).then_some(image_position(pregap_start)),
            index01: image_position(track.start),
            pregap_sectors: 0,
            postgap_sectors: 0,
        });
        previous_start = track.start;
    }
    Ok((tracks, lead_out))
}

/// Checks that the sorted tracks are complete and that their starts ascend up to the lead-out.
fn check_entry_tracks(
    tracks: &[EntryTrack],
    first_number: i64,
    last_number: i64,
    lead_out: u32,
) -> Result<(), CdError> {
    let fail = |message: String| Err(CdError::ParseError(message));
    let has_track = |number| tracks.iter().any(|track| i64::from(track.number) == number);
    if let Some(missing) = (first_number..=last_number).find(|&number| !has_track(number)) {
        return fail(format!(
            "CCD sheet without an [Entry] section of track {missing}"
        ));
    }
    for track in tracks {
        if !(first_number..=last_number).contains(&i64::from(track.number)) {
            return fail(format!(
                "track {} lies outside of the tracks {first_number} to {last_number} of the disc",
                track.number
            ));
        }
        if track.start >= lead_out {
            return fail(format!(
                "track {} at LBA {} begins after the lead-out at LBA {lead_out}",
                track.number, track.start
            ));
        }
    }
    for pair in tracks.windows(2) {
        let [previous, track] = pair else {
            continue;
        };
        if track.number == previous.number {
            return fail(format!(
                "CCD sheet with two [Entry] sections of track {}",
                track.number
            ));
        }
        if track.start <= previous.start {
            return fail(format!(
                "track {} at LBA {} begins before track {} at LBA {}",
                track.number, track.start, previous.number, previous.start
            ));
        }
    }
    Ok(())
}

/// Returns the sector layout of a track. The header of the sector at INDEX 01 holds the mode of
/// a data track.
fn read_sector_layout(track: &EntryTrack, image: &[u8]) -> Result<SectorLayout, CdError> {
    if !track.is_data {
        return Ok(SectorLayout::Audio);
    }
    let offset = track.start as usize * usize::from(SECTOR_SIZE_RAW) + MODE_OFFSET;
    match image.get(offset) {
        Some(1) => Ok(SectorLayout::RawMode1),
        Some(2) => Ok(SectorLayout::RawMode2),
        Some(mode) => Err(CdError::UnsupportedFormat(format!(
            "data track {} has a sector header with the unknown mode {mode}",
            track.number
        ))),
        None => Err(CdError::ParseError(format!(
            "the IMG file lacks the start of track {}",
            track.number
        ))),
    }
}

/// Returns the first sector of the pregap of a track, or its INDEX 01 without a pregap.
///
/// The walk goes back from INDEX 01 to the last position block of another track. The pregap
/// starts at the first position block of this track after it. Blocks between both without a
/// valid position belong to the track before.
fn find_pregap_start(subchannel: &[u8], track: &EntryTrack, previous_start: u32) -> u32 {
    let track_number = to_bcd(track.number);
    (previous_start..track.start)
        .rev()
        .filter_map(|lba| Some((lba, read_sub_q(subchannel, lba)?)))
        .filter(|(_, sub_q)| sub_q_holds_position(sub_q))
        .take_while(|(_, sub_q)| sub_q[1] == track_number)
        .last()
        .map_or(track.start, |(lba, _)| lba)
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            CdImage, ChdExport, TrackType,
            subchannel::{SUBCHANNEL_BYTES_PER_SECTOR, sub_q_crc},
            tests::{
                assert_layout, assert_raw_sectors, make_raw_data_sector, make_raw_mode2_sector,
                numbered_sectors,
            },
        },
        *,
    };

    #[test]
    fn ccd_pregap_reads_as_stored() {
        let ccd = "[TRACK 1]\nMODE=0\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 0=2\nINDEX 1=4\n";
        let image = CdImage::from_ccd(ccd, numbered_sectors(1..7), None).unwrap();
        assert_layout(&image, &[(1, 0, 0, 2, false), (2, 2, 4, 2, true)]);
        assert_raw_sectors(&image, &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn ccd_single_data_track() {
        let ccd = "[CloneCD]\nVersion=3\n\
            [Disc]\nTocEntries=3\nSessions=1\n\
            [TRACK 1]\nMODE=1\nINDEX 1=0\n";
        let img: Vec<u8> = (0..10).flat_map(|_| make_raw_data_sector(0xAA)).collect();
        let image = CdImage::from_ccd(ccd, img, None).unwrap();
        assert_eq!(image.track_count(), 1);
        assert_eq!(image.total_sectors(), 10);
        let track = image.track(1).unwrap();
        assert_eq!(track.track_type, TrackType::Data);
        assert_eq!(track.sector_size, 2352);
        assert_eq!(track.start_lba, 0);

        let mut buf = [0u8; 2048];
        assert_eq!(image.read_sector(0, &mut buf).unwrap(), 2048);
        assert!(buf.iter().all(|&byte| byte == 0xAA));
    }

    #[test]
    fn ccd_multi_track_data_and_audio() {
        // Track 1: 300 raw Mode 1 sectors, INDEX 1 at LBA 0.
        // Track 2: AUDIO, INDEX 0 at LBA 300 (pregap), INDEX 1 at LBA 450.
        // Track 2 spans LBA 450..650 (200 sectors).
        let ccd = "[CloneCD]\nVersion=3\n\
            [Disc]\nTocEntries=4\nSessions=1\n\
            [TRACK 1]\nMODE=1\nINDEX 1=0\n\
            [TRACK 2]\nMODE=0\nINDEX 0=300\nINDEX 1=450\n";

        let mut img = Vec::new();
        for _ in 0..300 {
            img.extend_from_slice(&make_raw_data_sector(0x11));
        }
        for _ in 0..150 {
            img.extend_from_slice(&[0u8; 2352]);
        }
        for _ in 0..200 {
            img.extend_from_slice(&[0xAAu8; 2352]);
        }

        let image = CdImage::from_ccd(ccd, img, None).unwrap();
        assert_eq!(image.track_count(), 2);
        assert_eq!(image.total_sectors(), 650);

        let t1 = image.track(1).unwrap();
        assert_eq!(t1.track_type, TrackType::Data);
        assert_eq!(t1.start_lba, 0);
        assert_eq!(t1.sector_count, 300);

        let t2 = image.track(2).unwrap();
        assert_eq!(t2.track_type, TrackType::Audio);
        assert_eq!(t2.pregap_lba, 300);
        assert_eq!(t2.start_lba, 450);
        assert_eq!(t2.sector_count, 200);

        let mut raw = [0u8; 2352];
        assert_eq!(image.read_sector_raw(450, &mut raw).unwrap(), 2352);
        assert!(raw.iter().all(|&byte| byte == 0xAA));
    }

    #[test]
    fn ccd_mode2_track_uses_mode2_offset() {
        let ccd = "[TRACK 1]\nMODE=2\nINDEX 1=0\n";
        let img = make_raw_mode2_sector(0x77);
        let image = CdImage::from_ccd(ccd, img, None).unwrap();
        let mut buf = [0u8; 2048];
        assert_eq!(image.read_sector(0, &mut buf).unwrap(), 2048);
        assert!(buf.iter().all(|&byte| byte == 0x77));
    }

    #[test]
    fn ccd_missing_index1_errors() {
        let ccd = "[TRACK 1]\nMODE=1\nINDEX 0=0\n";
        assert!(CdImage::from_ccd(ccd, vec![0u8; 2352], None).is_err());
    }

    #[test]
    fn ccd_missing_mode_errors() {
        let ccd = "[TRACK 1]\nINDEX 1=0\n";
        assert!(CdImage::from_ccd(ccd, vec![0u8; 2352], None).is_err());
    }

    #[test]
    fn ccd_unknown_mode_errors() {
        let ccd = "[TRACK 1]\nMODE=99\nINDEX 1=0\n";
        assert!(CdImage::from_ccd(ccd, vec![0u8; 2352], None).is_err());
    }

    #[test]
    fn ccd_no_tracks_errors() {
        let ccd = "[CloneCD]\nVersion=3\n[Disc]\nTocEntries=0\n";
        assert!(CdImage::from_ccd(ccd, vec![], None).is_err());
    }

    #[test]
    fn ccd_skips_unrelated_sections() {
        let ccd = "[CloneCD]\nVersion=3\n\
            [Disc]\nTocEntries=3\nSessions=1\nDataTracksScrambled=0\n\
            CATALOG=0000000000000\n\
            [Session 1]\nPreGapMode=2\nPreGapSubC=0\n\
            [Entry 0]\nSession=1\nPoint=0xa0\nADR=0x01\nControl=0x04\n\
            TrackNo=0\nAMin=0\nASec=0\nAFrame=0\nALBA=-150\nZero=0\n\
            PMin=1\nPSec=0\nPFrame=0\nPLBA=4350\n\
            [Entry 1]\nSession=1\nPoint=0xa1\nADR=0x01\nControl=0x04\n\
            [Entry 2]\nSession=1\nPoint=0xa2\nADR=0x01\nControl=0x04\n\
            [TRACK 1]\nMODE=1\nINDEX 1=0\nISRC=JPXXX1234567\nFLAGS=DCP\n";
        let img: Vec<u8> = (0..5).flat_map(|_| make_raw_data_sector(0xDD)).collect();
        let image = CdImage::from_ccd(ccd, img, None).unwrap();
        assert_eq!(image.track_count(), 1);
        assert_eq!(image.total_sectors(), 5);
    }

    #[test]
    fn ccd_with_sub_validates_size() {
        let ccd = "[TRACK 1]\nMODE=1\nINDEX 1=0\n";
        let img: Vec<u8> = (0..4).flat_map(|_| make_raw_data_sector(0x01)).collect();
        let total_sectors = 4u32;

        let mismatched_sub = vec![0u8; (total_sectors as usize - 1) * 96];
        let error = CdImage::from_ccd(ccd, img.clone(), Some(mismatched_sub)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the SUB file has 288 bytes, but the disc needs 384 bytes"
        );

        let matched_sub = vec![0u8; total_sectors as usize * 96];
        let image = CdImage::from_ccd(ccd, img, Some(matched_sub)).unwrap();
        assert!(image.has_subchannel());
    }

    /// Builds the text of an `[Entry]` section.
    fn entry(number: u8, point: u8, control: u8, minute: u8, lba: i64) -> String {
        format!(
            "[Entry {number}]\nSession=1\nPoint=0x{point:02x}\nADR=0x01\n\
             Control=0x{control:02x}\nTrackNo=0\nALBA=-150\nPMin={minute}\nPLBA={lba}\n"
        )
    }

    /// Builds a control file without `[TRACK]` sections. A track is a pair of its Control value
    /// and the LBA of its INDEX 01.
    fn entry_sheet(tracks: &[(u8, i64)], lead_out: i64) -> String {
        let mut sheet = String::from("[CloneCD]\nVersion=3\n[Disc]\nSessions=1\n[Session 1]\n");
        sheet += &entry(0, 0xA0, 0x04, 1, 4_350);
        sheet += &entry(1, 0xA1, 0x00, tracks.len() as u8, 8_850);
        sheet += &entry(2, 0xA2, 0x00, 0, lead_out);
        for (index, &(control, lba)) in tracks.iter().enumerate() {
            sheet += &entry(3 + index as u8, 1 + index as u8, control, 0, lba);
        }
        sheet
    }

    /// Builds the subchannel data of a sector with a valid Q block.
    fn subchannel_sector(adr: u8, bcd_track_number: u8) -> [u8; SUBCHANNEL_BYTES_PER_SECTOR] {
        let mut sub_q = [adr, bcd_track_number, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let crc = sub_q_crc(&sub_q[..10]);
        sub_q[10..].copy_from_slice(&crc);
        let mut sector = [0xFF; SUBCHANNEL_BYTES_PER_SECTOR];
        sector[12..24].copy_from_slice(&sub_q);
        sector
    }

    /// Builds a SUB file from the kind of each sector: a digit for a position block of that
    /// track, `m` for a catalog number block and `x` for a damaged block.
    fn subchannel_file(sectors: &str) -> Vec<u8> {
        sectors
            .bytes()
            .flat_map(|kind| match kind {
                b'm' => subchannel_sector(2, 0),
                b'x' => [0x55; SUBCHANNEL_BYTES_PER_SECTOR],
                digit => subchannel_sector(1, digit - b'0'),
            })
            .collect()
    }

    /// Returns the message of the error of a control file.
    fn error_message(sheet: &str, image: Vec<u8>) -> String {
        CdImage::from_ccd(sheet, image, None)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn entries_give_the_tracks() {
        let image_data = [
            make_raw_data_sector(0x11),
            make_raw_data_sector(0x12),
            numbered_sectors(3..6),
            make_raw_mode2_sector(0x16),
        ]
        .concat();
        let sheet = entry_sheet(&[(0x04, 0), (0x00, 3), (0x06, 5)], 6);
        let image = CdImage::from_ccd(&sheet, image_data.clone(), None).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 3, 3, 2, false),
                (3, 5, 5, 1, false),
            ],
        );
        let types: Vec<TrackType> = image
            .tracks()
            .iter()
            .map(|track| track.track_type)
            .collect();
        assert_eq!(types, [TrackType::Data, TrackType::Audio, TrackType::Data]);
        let mut user_data = [0; 2048];
        for (lba, byte) in [(0, 0x11), (1, 0x12), (5, 0x16)] {
            assert_eq!(image.read_sector(lba, &mut user_data), Some(2048));
            assert_eq!(user_data, [byte; 2048]);
        }

        let subchannel = subchannel_file("112223");
        let image = CdImage::from_ccd(&sheet, image_data, Some(subchannel)).unwrap();
        assert_layout(
            &image,
            &[(1, 0, 0, 2, false), (2, 2, 3, 2, true), (3, 5, 5, 1, false)],
        );
    }

    #[test]
    fn entries_can_have_any_order_and_decimal_points() {
        let sheet = "[entry 0]\npoint=2\ncontrol=0\nplba=0x3\n\
            [entry 1]\npoint=162\nplba=5\n\
            [entry 2]\npoint=0X01\ncontrol=0\nplba=0\n\
            [entry 3]\npoint=1\nadr=5\ncontrol=0\nplba=-1\n\
            [entry 4]\npoint=0xb0\nplba=-1\n";
        let image = CdImage::from_ccd(sheet, numbered_sectors(1..6), None).unwrap();
        assert_layout(&image, &[(1, 0, 0, 3, false), (2, 3, 3, 2, false)]);
        assert_raw_sectors(&image, &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_first_track_after_lba_0_has_a_stored_pregap() {
        for sheet in [
            entry_sheet(&[(0x00, 2), (0x00, 4)], 5),
            "[TRACK 1]\nMODE=0\nINDEX 1=2\n[TRACK 2]\nMODE=0\nINDEX 1=4\n".into(),
            "[TRACK 1]\nMODE=0\nINDEX 0=1\nINDEX 1=2\n[TRACK 2]\nMODE=0\nINDEX 1=4\n".into(),
        ] {
            let subchannel = subchannel_file("11112");
            let image =
                CdImage::from_ccd(&sheet, numbered_sectors(1..6), Some(subchannel)).unwrap();
            assert_layout(&image, &[(1, 0, 2, 2, true), (2, 4, 4, 1, false)]);
            assert_raw_sectors(&image, &[1, 2, 3, 4, 5]);
        }
    }

    #[test]
    fn the_q_channel_gives_the_pregap() {
        // Track 2 has its INDEX 01 at LBA 6.
        for (subchannel, pregap_start) in [
            ("1111112222", 6),
            ("1111222222", 4),
            ("1111xx2222", 6),
            ("11112xx222", 4),
            ("11x2mx2222", 3),
            ("111m222222", 4),
            ("111x222222", 4),
            ("11m2m12222", 6),
            ("1222112222", 6),
            ("1322222222", 2),
            ("xxxxxxxxxx", 6),
            ("mmmmmmmmmm", 6),
            ("xx2xxxxxxx", 2),
            ("2222222222", 0),
        ] {
            let sheet = entry_sheet(&[(0x00, 0), (0x00, 6)], 10);
            let image = CdImage::from_ccd(
                &sheet,
                numbered_sectors(0..10),
                Some(subchannel_file(subchannel)),
            )
            .unwrap();
            let track = image.track(2).unwrap();
            assert_eq!(track.pregap_lba, pregap_start, "{subchannel}");
            assert_eq!(track.start_lba, 6, "{subchannel}");
            assert_raw_sectors(&image, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        }
    }

    #[test]
    fn the_q_channel_holds_bcd_track_numbers() {
        let tracks: Vec<(u8, i64)> = (0..12).map(|index| (0x00, 2 * index)).collect();
        let mut subchannel = Vec::new();
        for index in 0..12u8 {
            subchannel.extend(subchannel_sector(1, to_bcd(index + 1)));
            subchannel.extend(subchannel_sector(1, to_bcd(index + 2)));
        }
        let image = CdImage::from_ccd(
            &entry_sheet(&tracks, 24),
            numbered_sectors(0..24),
            Some(subchannel),
        )
        .unwrap();
        for track in &image.tracks()[1..] {
            assert_eq!(track.pregap_sectors(), 1, "track {}", track.number);
        }
    }

    #[test]
    fn a_data_track_needs_a_known_mode_byte() {
        for mode in [0, 3, 0x61] {
            let mut sector = make_raw_data_sector(0);
            sector[15] = mode;
            let image_data = [numbered_sectors(1..3), sector].concat();
            let message = error_message(&entry_sheet(&[(0, 0), (4, 2)], 3), image_data);
            assert!(
                message.contains(&format!(
                    "data track 2 has a sector header with the unknown mode {mode}"
                )),
                "{message}"
            );
        }
    }

    #[test]
    fn more_than_one_session_gives_an_error() {
        let sheet = entry_sheet(&[(0, 0)], 2);
        for sheet in [
            sheet.replace("Sessions=1", "Sessions=2"),
            sheet.replacen("Session=1", "Session=2", 1),
        ] {
            let message = error_message(&sheet, vec![0; 2 * 2352]);
            assert!(message.contains("a disc with 2 sessions"), "{message}");
        }
    }

    #[test]
    fn damaged_entries_give_errors() {
        let sheet = entry_sheet(&[(0, 0), (0, 2), (0, 4)], 6);
        for (sheet, expected) in [
            (entry_sheet(&[], 6), "no tracks found in CCD sheet"),
            (
                sheet.replace("Point=0x02", "Point=0x04"),
                "without an [Entry] section of track 2",
            ),
            (
                sheet.replace("PMin=3", "PMin=4"),
                "without an [Entry] section of track 4",
            ),
            (
                sheet.replace("PMin=3", "PMin=2"),
                "track 3 lies outside of the tracks 1 to 2",
            ),
            (
                sheet.clone() + &entry(9, 2, 0, 0, 3),
                "two [Entry] sections of track 2",
            ),
            (
                sheet.replace("PLBA=2", "PLBA=5"),
                "track 3 at LBA 4 begins before track 2 at LBA 5",
            ),
            (
                sheet.replace("PLBA=4\n", "PLBA=6\n"),
                "track 3 at LBA 6 begins after the lead-out at LBA 6",
            ),
            (
                sheet.replace("PLBA=2", "PLBA=-2"),
                "the PLBA -2 of track 2 is not on a disc",
            ),
            (
                sheet.replace("PLBA=2", "PLBA=4294967296"),
                "the PLBA 4294967296 of track 2 is not on a disc",
            ),
            (
                sheet.replace("PLBA=2", "PLBA=99999999999999999999"),
                "invalid value 99999999999999999999 of PLBA in section [Entry 4]",
            ),
            (
                sheet.replace("PLBA=2", "PFrame=2"),
                "the [Entry] section of track 2 misses PLBA",
            ),
            (
                sheet.replace("Point=0xa2", "Point=0xb2"),
                "without an [Entry] section of the lead-out",
            ),
            (
                sheet.replace("PLBA=6", "PLBA=4294967295"),
                "the lead-out at LBA 4294967295 lies beyond the end of the largest disc",
            ),
        ] {
            let message = error_message(&sheet, vec![0; 6 * 2352]);
            assert!(message.contains(expected), "{message}");
        }
    }

    /// Builds a control file with an `[Entry]` section and a `[TRACK]` section for each of three
    /// audio tracks. A track has a PLBA, an INDEX 0 and an INDEX 1.
    fn sheet_with_both_sections(tracks: [(i64, Option<u32>, u32); 3]) -> String {
        let mut sheet = entry_sheet(&tracks.map(|(lba, _, _)| (0x00, lba)), 12);
        for (number, (_, index0, index1)) in (1..).zip(tracks) {
            sheet += &format!("[TRACK {number}]\nMODE=0\n");
            if let Some(index0) = index0 {
                sheet += &format!("INDEX 0={index0}\n");
            }
            sheet += &format!("INDEX 1={index1}\n");
        }
        sheet
    }

    /// Checks the pregap start and the start of each track of a disc with 12 sectors.
    fn assert_starts(sheet: &str, expected: [(u32, u32); 3]) {
        let image = CdImage::from_ccd(sheet, numbered_sectors(0..12), None).unwrap();
        let starts: Vec<_> = image
            .tracks()
            .iter()
            .map(|track| (track.pregap_lba, track.start_lba))
            .collect();
        assert_eq!(starts, expected, "{sheet}");
        assert_raw_sectors(&image, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn the_entries_give_the_start_of_the_track_sections() {
        for (tracks, expected) in [
            // The start is INDEX 0, or LBA 0 for the first track.
            (
                [(0, None, 2), (4, Some(4), 6), (8, Some(8), 9)],
                [(0, 0), (4, 4), (8, 8)],
            ),
            // The start lies between INDEX 0 and INDEX 1.
            (
                [(1, Some(0), 2), (5, Some(4), 6), (9, Some(8), 9)],
                [(0, 1), (4, 5), (8, 9)],
            ),
            // The start lies before INDEX 0 or after INDEX 1.
            (
                [(0, None, 0), (3, Some(4), 6), (10, Some(8), 9)],
                [(0, 0), (3, 3), (8, 10)],
            ),
            // INDEX 0 lies after INDEX 1.
            (
                [(0, Some(1), 0), (4, Some(6), 4), (9, None, 9)],
                [(0, 0), (4, 4), (9, 9)],
            ),
        ] {
            assert_starts(&sheet_with_both_sections(tracks), expected);
        }
    }

    /// Returns two control files of a disc with the tracks at LBA 0 and 4: one without and one with
    /// `[TRACK]` sections.
    fn sheets_with_lead_out(lead_out: i64) -> [String; 2] {
        let sheet = entry_sheet(&[(0, 0), (0, 4)], lead_out);
        let track_sections = "[TRACK 1]\nMODE=0\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 1=4\n";
        [sheet.clone(), sheet + track_sections]
    }

    /// Returns the message of a refused export.
    fn refusal(image: &CdImage) -> String {
        ChdExport::new(image).unwrap_err().to_string()
    }

    /// Verifies that the missing end of an IMG file belongs to the last track, cannot be read, and
    /// keeps the image from an export.
    #[test]
    fn a_short_img_file_keeps_the_length_of_the_disc() {
        for sheet in sheets_with_lead_out(10) {
            for (image_sectors, missing_lba) in [(9, 9), (5, 5), (4, 4), (2, 2)] {
                let data = numbered_sectors(0..image_sectors);
                let subchannel = subchannel_file("1111222222");
                for subchannel_sectors in [None, Some(10), Some(image_sectors.into())] {
                    let subchannel =
                        subchannel_sectors.map(|count: usize| subchannel[..count * 96].to_vec());
                    let image = CdImage::from_ccd(&sheet, data.clone(), subchannel).unwrap();
                    assert_layout(&image, &[(1, 0, 0, 4, false), (2, 4, 4, 6, false)]);
                    assert_eq!(image.first_unreadable_sector(0), missing_lba);
                    let mut frame = [0; 2352];
                    assert_eq!(image.read_sector_raw(missing_lba, &mut frame), None);
                    let track = if missing_lba < 4 { 1 } else { 2 };
                    assert_eq!(
                        refusal(&image),
                        format!(
                            "the data file lacks the sector at LBA {missing_lba} of track {track}"
                        )
                    );
                }
                let subchannel = Some(subchannel[..96].to_vec());
                assert!(CdImage::from_ccd(&sheet, data, subchannel).is_err());
            }
            let mut data = numbered_sectors(0..10);
            data.pop();
            let image = CdImage::from_ccd(&sheet, data, None).unwrap();
            assert_eq!(image.total_sectors(), 10);
            assert!(refusal(&image).contains("LBA 9 of track 2"));
        }
    }

    #[test]
    fn an_img_file_can_have_sectors_behind_the_lead_out() {
        for sheet in sheets_with_lead_out(6) {
            for image_sectors in [6, 8] {
                let data = numbered_sectors(0..image_sectors);
                let image = CdImage::from_ccd(&sheet, data, None).unwrap();
                assert_eq!(image.total_sectors(), image_sectors.into());
                assert!(ChdExport::new(&image).is_ok());
            }
        }
    }

    /// Verifies that `[TRACK]` sections with a damaged lead-out take the length of the IMG file and
    /// have no export, and that a missing lead-out is no damage.
    #[test]
    fn a_damaged_lead_out_of_track_sections_has_no_effect_on_the_tracks() {
        let [_, sheet] = sheets_with_lead_out(6);
        for (position, message) in [
            ("PLBA=4", "begins after the lead-out"),
            ("PLBA=0", "begins after the lead-out"),
            ("PLBA=450001", "beyond the end of the largest disc"),
            ("PLBA=-1", "is not on a disc"),
            ("PLBA=x", "invalid value x"),
            ("PLBA", "misses PLBA"),
        ] {
            let image = CdImage::from_ccd(
                &sheet.replace("PLBA=6", position),
                numbered_sectors(0..6),
                None,
            )
            .unwrap();
            assert_layout(&image, &[(1, 0, 0, 4, false), (2, 4, 4, 2, false)]);
            assert_eq!(image.first_unreadable_sector(0), 6);
            assert!(refusal(&image).contains(message), "{}", refusal(&image));
        }
        for sheet in [
            sheet.replace("Point=0xa2", "Point=0xb2"),
            sheet.replace("Point=0xa2\nADR=0x01", "Point=0xa2\nADR=0x05"),
        ] {
            let image = CdImage::from_ccd(&sheet, numbered_sectors(0..5), None).unwrap();
            assert_eq!(image.total_sectors(), 5);
            assert!(ChdExport::new(&image).is_ok());
        }
    }

    /// Verifies that the entries of an open CD-R, the points 0xB0 and 0xC0 with ADR 5, have no effect
    /// on the tracks, the lead-out and the number of sessions.
    #[test]
    fn the_entries_of_an_open_disc_have_no_effect() {
        let open_entries = [(0xB0, 100), (0xC0, -11_635)]
            .map(|(point, lba)| entry(9, point, 0, 97, lba).replace("ADR=0x01", "ADR=0x05"));
        for sheet in sheets_with_lead_out(6) {
            for sheet in [
                sheet.clone() + &open_entries.concat(),
                open_entries.concat() + &sheet,
            ] {
                let image = CdImage::from_ccd(&sheet, numbered_sectors(0..6), None).unwrap();
                assert_layout(&image, &[(1, 0, 0, 4, false), (2, 4, 4, 2, false)]);
                assert!(ChdExport::new(&image).is_ok());
            }
        }
    }

    /// Verifies that a track without its section or without its entry keeps the image from an
    /// export, and that a file without entries of tracks has an export.
    #[test]
    fn sections_and_entries_of_different_tracks_have_no_export() {
        let [_, sheet] = sheets_with_lead_out(6);
        let last_section = "[TRACK 2]\nMODE=0\nINDEX 1=4\n";
        let entries = [entry(3, 1, 0, 0, 0), entry(4, 2, 0, 0, 4)];
        assert!(sheet.ends_with(last_section));
        for entry in &entries {
            assert!(sheet.contains(entry.as_str()));
        }
        for (sheet, message) in [
            (sheet.clone(), None),
            (
                sheet.replace(last_section, ""),
                Some("the CCD file has an entry of track 2, but no section [TRACK 2]"),
            ),
            (
                sheet.replace(&entries[1], ""),
                Some("the CCD file has the section [TRACK 2], but no entry of track 2"),
            ),
            (
                sheet.replace(&entries[0], ""),
                Some("the CCD file has the section [TRACK 1], but no entry of track 1"),
            ),
            (
                sheet.replace(&entries[0], "").replace(&entries[1], ""),
                None,
            ),
        ] {
            let image = CdImage::from_ccd(&sheet, numbered_sectors(0..6), None).unwrap();
            assert_eq!(image.total_sectors(), 6);
            let refusal = ChdExport::new(&image).err().map(|error| error.to_string());
            assert_eq!(refusal.as_deref(), message);
        }
    }

    /// Verifies that `[TRACK]` sections of a disc with several sessions take the length of the IMG
    /// file and have no export.
    #[test]
    fn several_sessions_with_track_sections_have_no_export() {
        let [_, sheet] = sheets_with_lead_out(6);
        let second_lead_out = entry(9, 0xA2, 0, 0, 11_406).replace("Session=1", "Session=2");
        for sheet in [
            sheet.replace("Sessions=1", "Sessions=2"),
            sheet.clone() + &second_lead_out,
            sheet.clone() + "[Session 2]\nPreGapMode=1\n",
        ] {
            let image = CdImage::from_ccd(&sheet, numbered_sectors(0..5), None).unwrap();
            assert_layout(&image, &[(1, 0, 0, 4, false), (2, 4, 4, 1, false)]);
            assert_eq!(image.first_unreadable_sector(0), 5);
            assert!(refusal(&image).contains("the disc has 2 sessions"));
        }
    }

    #[test]
    fn a_track_section_without_a_usable_entry_starts_at_index_1() {
        let sheet = sheet_with_both_sections([(0, None, 0), (4, Some(4), 6), (8, Some(8), 9)]);
        let index_1_start = [(0, 0), (4, 6), (8, 8)];
        for (text, replacement) in [
            // The entry is missing or holds no position.
            ("Point=0x02\nADR=0x01", "Point=0x04\nADR=0x01"),
            ("Point=0x02\nADR=0x01", "Point=0x02\nADR=0x05"),
            // The entry is damaged.
            ("Point=0x02", "Point=two"),
            ("Point=0x02\nADR=0x01", "Point=0x02\nADR=x"),
            ("PLBA=4\n", "PLBA\n"),
            ("PLBA=4\n", "PLBA=0x\n"),
            ("PLBA=4\n", "PLBA=-4\n"),
            ("PLBA=4\n", "PLBA=99999999999999999999\n"),
            // The PLBA lies outside of the range between the neighbors.
            ("PLBA=4\n", "PLBA=0\n"),
            ("PLBA=4\n", "PLBA=8\n"),
            ("PLBA=4\n", "PLBA=4294967295\n"),
        ] {
            assert!(sheet.contains(text));
            assert_starts(&sheet.replace(text, replacement), index_1_start);
        }
        // The PLBA of the last track lies past the end of the IMG file.
        assert_starts(
            &sheet.replace("PLBA=8\n", "PLBA=12\n"),
            [(0, 0), (4, 4), (8, 9)],
        );
    }

    #[test]
    fn the_track_sections_keep_their_modes() {
        let sheet = entry_sheet(&[(0x00, 0), (0x04, 1)], 2)
            + "[TRACK 1]\nMODE=1\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 1=1\n";
        let image = CdImage::from_ccd(&sheet, numbered_sectors(1..3), None).unwrap();
        let types: Vec<TrackType> = image
            .tracks()
            .iter()
            .map(|track| track.track_type)
            .collect();
        assert_eq!(types, [TrackType::Data, TrackType::Audio]);
    }

    #[test]
    fn huge_indices_of_track_sections_give_errors() {
        let sheet = "[TRACK 1]\nMODE=0\nINDEX 1=0\n\
            [TRACK 2]\nMODE=0\nINDEX 0=1\nINDEX 1=4294967295\n";
        let message = error_message(sheet, vec![0; 4 * 2352]);
        assert!(
            message.contains("track 2 ends beyond the largest disc"),
            "{message}"
        );
    }

    #[test]
    fn the_number_of_track_sections_has_a_limit() {
        let sheet = "[TRACK 1]\nMODE=0\nINDEX 1=0\n[Entry 0]\nPoint=1\nPLBA=0\n".repeat(100);
        let message = error_message(&sheet, vec![0; 2352]);
        assert!(
            message.contains("more than 99 [TRACK] sections"),
            "{message}"
        );
    }

    /// Verifies that the search for a pregap in the Q channel begins after the check of the
    /// lead-out.
    #[test]
    fn a_huge_lead_out_ends_the_load_before_the_pregap_search() {
        let sheet = entry_sheet(&[(0x00, 0), (0x00, 4_294_967_294)], 4_294_967_295);
        let error = CdImage::from_ccd(&sheet, vec![0; 2352], Some(vec![0; 96])).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the lead-out at LBA 4294967295 lies beyond the end"),
            "{error}"
        );
    }
}
