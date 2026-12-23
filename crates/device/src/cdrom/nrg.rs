//! Images of Nero (NRG).
//!
//! The file starts with the sectors of the tracks. A list of chunks follows them, and the end of
//! the file names the start of the list. All numbers are in big endian order. Each session has a
//! chunk with the positions of its indices (CUEX or CUES) and a chunk with the places of its tracks
//! in the file (DAOX or DAOI). The file can hold a pregap, and the pregap of the first track
//! includes the 2 seconds before LBA 0.

use super::{
    CdError, FRAMES_PER_SECOND, SECONDS_PER_MINUTE,
    extent::{DiscLayout, FIRST_PREGAP_LBA, TrackExtent, stored_sector_size},
    sheet::{MAX_TRACK_NUMBER, SectorLayout},
};

/// The identifier in front of the 64 bit offset of the chunk list at the end of the file.
const TRAILER_64_BIT: &[u8; 4] = b"NER5";

/// The identifier in front of the 32 bit offset of the chunk list at the end of the file.
const TRAILER_32_BIT: &[u8; 4] = b"NERO";

/// Size of the header of a chunk with the places of the tracks.
const PLACES_HEADER_SIZE: usize = 22;

/// Number of bytes of the place of a track in front of its offsets.
const PLACE_OFFSETS_START: usize = 18;

/// The largest number of entries in a chunk with positions: 99 tracks with the indices 0 to 99, the
/// lead-in and the lead-out.
const MAX_INDEX_ENTRIES: usize = MAX_TRACK_NUMBER as usize * 100 + 2;

/// The track number of the lead-out in a chunk with positions.
const LEAD_OUT_TRACK: u8 = 0xAA;

/// Reads a byte of a time.
type DigitReader = fn(u8) -> Option<u8>;

/// The chunks of an NRG file that describe its sessions.
struct ChunkList<'a> {
    /// Offset of the first chunk in the file.
    offset: u64,
    /// The positions of the indices of each session.
    positions: Vec<PositionChunk<'a>>,
    /// The places of the tracks of each session.
    places: Vec<Vec<TrackPlace>>,
}

/// A chunk with the positions of the indices of a session.
struct PositionChunk<'a> {
    entries: &'a [[u8; 8]],
    /// Whether the positions are absolute times. They are LBAs otherwise.
    has_times: bool,
}

/// The position of an index.
struct IndexEntry {
    /// The track number as the file holds it.
    track: u8,
    index: u8,
    lba: i64,
}

/// The place of a track in the file.
struct TrackPlace {
    stored_size: u16,
    mode: u8,
    pregap_offset: u64,
    start_offset: u64,
    end_offset: u64,
}

/// Returns an error of the parser.
fn parse_error(message: impl Into<String>) -> CdError {
    CdError::ParseError(message.into())
}

/// Parses an NRG file and lays out its disc.
///
/// The numbers of the times in a CUES chunk are BCD or binary. A reading is valid when its times
/// exist and its positions fit the places of the tracks. Two valid readings must agree.
pub(super) fn parse_nrg(content: &[u8]) -> Result<DiscLayout, CdError> {
    let chunks = read_chunks(content)?;
    let read = |read_digits: DigitReader| {
        let extents = read_extents(&chunks, read_digits)?;
        let layout = DiscLayout::new(&extents, chunks.places.len() as u32, chunks.offset)?;
        Ok((extents, layout))
    };
    let binary = read(Some);
    if !has_valid_times(&chunks, from_bcd) {
        return binary.map(|(_, layout)| layout);
    }
    match (read(from_bcd), binary) {
        (Ok((bcd_extents, _)), Ok((binary_extents, _))) if bcd_extents != binary_extents => {
            Err(parse_error(
                "the times of the NRG file are valid as BCD numbers and as binary numbers, and \
                 both give different positions of the tracks",
            ))
        }
        (Ok((_, layout)), _) | (Err(_), Ok((_, layout))) => Ok(layout),
        (Err(error), Err(_)) => Err(error),
    }
}

/// Combines the chunks of all sessions into the tracks of the disc.
fn read_extents(chunks: &ChunkList, read_digits: DigitReader) -> Result<Vec<TrackExtent>, CdError> {
    let mut extents = Vec::new();
    let sessions = chunks.positions.iter().zip(&chunks.places);
    for (session, (positions, places)) in (1..).zip(sessions) {
        let entries = read_index_entries(positions, read_digits)?;
        extents.extend(combine_session(&entries, places, session, chunks.offset)?);
    }
    Ok(extents)
}

/// Returns whether all times of the chunks exist when `read_digits` reads their numbers.
fn has_valid_times(chunks: &ChunkList, read_digits: DigitReader) -> bool {
    let mut time_chunks = chunks.positions.iter().filter(|chunk| chunk.has_times);
    time_chunks.all(|chunk| {
        let mut entries = chunk.entries.iter();
        entries.all(|&[_, _, _, _, time @ ..]| read_time(time, read_digits).is_some())
    })
}

/// Returns the LBA of an absolute time, or `None` for a time that does not exist. An unused byte
/// precedes the minutes, the seconds and the frames.
fn read_time(time: [u8; 4], read_digits: DigitReader) -> Option<i64> {
    let [_, minutes, seconds, frames] = time;
    let minutes = u32::from(read_digits(minutes)?);
    let seconds = u32::from(read_digits(seconds)?);
    let frames = u32::from(read_digits(frames)?);
    if seconds >= SECONDS_PER_MINUTE || frames >= FRAMES_PER_SECOND {
        return None;
    }
    let sectors = (minutes * SECONDS_PER_MINUTE + seconds) * FRAMES_PER_SECOND + frames;
    Some(i64::from(sectors) + FIRST_PREGAP_LBA)
}

/// Returns the value of a BCD byte.
fn from_bcd(byte: u8) -> Option<u8> {
    let (tens, ones) = (byte >> 4, byte & 0x0F);
    (tens < 10 && ones < 10).then_some(tens * 10 + ones)
}

/// Returns the offset of the chunk list and the offset of its end.
fn find_chunk_list(content: &[u8]) -> Option<(u64, usize)> {
    if let Some((rest, trailer)) = content.split_last_chunk::<12>()
        && let Some(offset) = trailer.strip_prefix(TRAILER_64_BIT)
    {
        return Some((read_number(offset), rest.len()));
    }
    let (rest, trailer) = content.split_last_chunk::<8>()?;
    let offset = trailer.strip_prefix(TRAILER_32_BIT)?;
    Some((read_number(offset), rest.len()))
}

/// Returns the value of at most 8 bytes in big endian order.
fn read_number(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |number, &byte| number << 8 | u64::from(byte))
}

/// Reads the chunks that describe the sessions.
fn read_chunks(content: &[u8]) -> Result<ChunkList<'_>, CdError> {
    let (offset, end) = find_chunk_list(content).ok_or_else(|| {
        parse_error("the file does not end like an NRG file. It is incomplete or no image of Nero")
    })?;
    let mut rest = usize::try_from(offset)
        .ok()
        .and_then(|offset| content.get(offset..end))
        .ok_or_else(|| parse_error("the chunk list of the NRG file lies outside of the file"))?;
    let mut chunks = ChunkList {
        offset,
        positions: Vec::new(),
        places: Vec::new(),
    };
    loop {
        let (header, chunk_data) = rest
            .split_first_chunk::<8>()
            .ok_or_else(|| parse_error("the chunk list of the NRG file has no end"))?;
        let (identifier, length) = header.split_at(4);
        let name = String::from_utf8_lossy(identifier);
        let length = read_number(length) as usize;
        let (data, next) = chunk_data.split_at_checked(length).ok_or_else(|| {
            parse_error(format!(
                "the chunk {name} of the NRG file with {length} bytes is incomplete"
            ))
        })?;
        match identifier {
            b"END!" => break,
            b"CUEX" | b"CUES" => {
                let entries = data.as_chunks().0;
                if entries.len() > MAX_INDEX_ENTRIES {
                    return Err(parse_error(format!(
                        "the chunk {name} of the NRG file has {} entries. The limit is \
                         {MAX_INDEX_ENTRIES} entries",
                        entries.len()
                    )));
                }
                chunks.positions.push(PositionChunk {
                    entries,
                    has_times: identifier == b"CUES",
                });
            }
            b"DAOX" => chunks.places.push(read_places(data, size_of::<u64>())?),
            b"DAOI" => chunks.places.push(read_places(data, size_of::<u32>())?),
            b"ETN2" | b"ETNF" => {
                return Err(CdError::UnsupportedFormat(format!(
                    "NRG file of a disc that was written track at once ({name}). Only images of \
                     the kind disc at once are supported"
                )));
            }
            _ => {}
        }
        if chunks.positions.len().max(chunks.places.len()) > usize::from(MAX_TRACK_NUMBER) {
            return Err(parse_error(format!(
                "the NRG file has more than {MAX_TRACK_NUMBER} sessions"
            )));
        }
        rest = next;
    }
    if chunks.places.is_empty() {
        return Err(parse_error("no tracks found in the NRG file"));
    }
    if chunks.positions.len() != chunks.places.len() {
        return Err(parse_error(format!(
            "the NRG file has the positions of {} sessions, but the tracks of {} sessions",
            chunks.positions.len(),
            chunks.places.len()
        )));
    }
    Ok(chunks)
}

/// Reads the places of the tracks of a session. `offset_size` is the size of an offset in bytes.
fn read_places(data: &[u8], offset_size: usize) -> Result<Vec<TrackPlace>, CdError> {
    let place_size = PLACE_OFFSETS_START + 3 * offset_size;
    let places = data
        .get(PLACES_HEADER_SIZE..)
        .map(|places| places.chunks_exact(place_size))
        .filter(|places| places.remainder().is_empty())
        .filter(|places| (1..=usize::from(MAX_TRACK_NUMBER)).contains(&places.len()))
        .ok_or_else(|| {
            parse_error(format!(
                "the track list of the NRG file has the wrong length of {} bytes",
                data.len()
            ))
        })?;
    Ok(places
        .map(|place| {
            let offset = |index: usize| {
                let start = PLACE_OFFSETS_START + index * offset_size;
                read_number(&place[start..start + offset_size])
            };
            TrackPlace {
                stored_size: read_number(&place[12..14]) as u16,
                mode: place[14],
                pregap_offset: offset(0),
                start_offset: offset(1),
                end_offset: offset(2),
            }
        })
        .collect())
}

/// Reads the positions of the indices of a session.
fn read_index_entries(
    chunk: &PositionChunk,
    read_digits: DigitReader,
) -> Result<Vec<IndexEntry>, CdError> {
    chunk
        .entries
        .iter()
        .map(|&[_, track, index, _, position @ ..]| {
            let lba = if chunk.has_times {
                read_time(position, read_digits).ok_or_else(|| {
                    let [_, minutes, seconds, frames] = position;
                    parse_error(format!(
                        "invalid time {minutes:02x}:{seconds:02x}:{frames:02x} in the NRG file"
                    ))
                })?
            } else {
                i32::from_be_bytes(position).into()
            };
            Ok(IndexEntry { track, index, lba })
        })
        .collect()
}

/// Combines the positions of the tracks of a session with their places in the file. `data_end` is
/// the end of the sectors in the file.
fn combine_session(
    entries: &[IndexEntry],
    places: &[TrackPlace],
    session: u32,
    data_end: u64,
) -> Result<Vec<TrackExtent>, CdError> {
    let find = |track, index| {
        entries
            .iter()
            .find(|entry| entry.track == track && entry.index == index)
            .map(|entry| entry.lba)
    };
    let starts: Vec<&IndexEntry> = entries
        .iter()
        .filter(|entry| entry.index == 1 && entry.track != LEAD_OUT_TRACK)
        .collect();
    if starts.len() != places.len() {
        return Err(parse_error(format!(
            "session {session} of the NRG file has the positions of {} tracks, but the places of \
             {} tracks",
            starts.len(),
            places.len()
        )));
    }
    let extents = starts
        .into_iter()
        .zip(places)
        .map(|(start, place)| {
            let number = from_bcd(start.track).ok_or_else(|| {
                parse_error(format!(
                    "invalid track number {:#04x} in the NRG file",
                    start.track
                ))
            })?;
            combine_track(
                number,
                session,
                find(start.track, 0),
                start.lba,
                place,
                data_end,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;

    let track_end = extents
        .last()
        .map(|extent| extent.start_lba + extent.sector_count as i64);
    let lead_out = find(LEAD_OUT_TRACK, 1);
    if track_end != lead_out {
        let describe = |lba: Option<i64>| lba.map_or("none".to_string(), |lba| lba.to_string());
        return Err(parse_error(format!(
            "the last track of session {session} ends at LBA {}, but the LBA of the lead-out is {}",
            describe(track_end),
            describe(lead_out)
        )));
    }
    Ok(extents)
}

/// Combines the positions of a track with its place in the file. A track without INDEX 00 has the
/// pregap that the file holds.
fn combine_track(
    number: u8,
    session: u32,
    index00: Option<i64>,
    start_lba: i64,
    place: &TrackPlace,
    data_end: u64,
) -> Result<TrackExtent, CdError> {
    let (sector_layout, has_subcode) = find_sector_layout(place.mode, place.stored_size)
        .ok_or_else(|| {
            CdError::UnsupportedFormat(format!(
                "track {number} has the mode {:#04x} with {} bytes per sector",
                place.mode, place.stored_size
            ))
        })?;
    let stored_size = stored_sector_size(sector_layout, has_subcode);
    let count_sectors = |start: u64, end: u64| {
        end.checked_sub(start)
            .filter(|length| length.is_multiple_of(stored_size))
            .map(|length| length / stored_size)
    };
    let (Some(stored_pregap), Some(sector_count)) = (
        count_sectors(place.pregap_offset, place.start_offset),
        count_sectors(place.start_offset, place.end_offset),
    ) else {
        return Err(parse_error(format!(
            "the offsets {}, {} and {} of track {number} do not enclose complete sectors",
            place.pregap_offset, place.start_offset, place.end_offset
        )));
    };
    if place.end_offset > data_end {
        return Err(parse_error(format!(
            "track {number} ends at the offset {} behind the sectors of the NRG file",
            place.end_offset
        )));
    }
    let stored_pregap = stored_pregap as i64;
    let pregap_lba = index00.unwrap_or(start_lba - stored_pregap);
    if stored_pregap != 0 && stored_pregap != start_lba - pregap_lba {
        return Err(parse_error(format!(
            "the pregap of track {number} has {} sectors, but the file holds {stored_pregap}",
            start_lba - pregap_lba
        )));
    }
    Ok(TrackExtent {
        number,
        session,
        sector_layout,
        has_subcode,
        pregap_lba,
        start_lba,
        sector_count,
        has_stored_pregap: stored_pregap > 0,
        file_offset: place.pregap_offset,
    })
}

/// Returns the sector layout of a track and whether subcode follows its sectors. Returns `None` for
/// an unknown mode and for a size of the stored sectors that does not fit the mode.
fn find_sector_layout(mode: u8, stored_size: u16) -> Option<(SectorLayout, bool)> {
    let (sector_layout, has_subcode) = match mode {
        0x00 => (SectorLayout::Cooked, false),
        0x02 => (SectorLayout::CookedMode2, false),
        0x05 => (SectorLayout::RawMode1, false),
        0x06 => (SectorLayout::RawMode2, false),
        0x07 => (SectorLayout::Audio, false),
        0x0F => (SectorLayout::RawMode1, true),
        0x10 => (SectorLayout::Audio, true),
        0x11 => (SectorLayout::RawMode2, true),
        _ => return None,
    };
    let expected_size = stored_sector_size(sector_layout, has_subcode);
    (expected_size == u64::from(stored_size)).then_some((sector_layout, has_subcode))
}

#[cfg(test)]
mod tests {
    use common::{temporary::TemporaryFolder, to_bcd};

    use super::{
        super::{
            CdImage, ChdCodecs, ChdExport,
            extent::tests::{stored_sectors, subchannel_block},
            load_cd_image,
            tests::{assert_layout, assert_raw_sectors},
        },
        *,
    };

    /// A track of a synthetic NRG file.
    #[derive(Clone, Copy)]
    struct TestTrack {
        number: u8,
        mode: u8,
        sector_size: u16,
        pregap_lba: i32,
        start_lba: i32,
        stored_pregap: u64,
        sector_count: u64,
    }

    /// The encoding of the chunks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Form {
        /// Chunks with LBAs and 64 bit offsets.
        New,
        /// Chunks with BCD times and 32 bit offsets.
        OldBcd,
        /// Chunks with binary times and 32 bit offsets.
        OldBinary,
    }

    /// All encodings of the chunks.
    const FORMS: [Form; 3] = [Form::New, Form::OldBcd, Form::OldBinary];

    /// A data track of 3 sectors with its pregap, and two audio tracks. The last one has a pregap
    /// of 2 stored sectors.
    const TRACKS: [TestTrack; 3] = [
        TestTrack {
            number: 1,
            mode: 0x00,
            sector_size: 2048,
            pregap_lba: -150,
            start_lba: 0,
            stored_pregap: 150,
            sector_count: 3,
        },
        TestTrack {
            number: 2,
            mode: 0x10,
            sector_size: 2448,
            pregap_lba: 3,
            start_lba: 3,
            stored_pregap: 0,
            sector_count: 37,
        },
        TestTrack {
            number: 3,
            mode: 0x10,
            sector_size: 2448,
            pregap_lba: 40,
            start_lba: 42,
            stored_pregap: 2,
            sector_count: 2,
        },
    ];

    /// Returns a chunk.
    fn chunk(identifier: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let length = (data.len() as u32).to_be_bytes();
        [identifier, length.as_slice(), data].concat()
    }

    /// Returns the chunks of a session whose data begins at `offset` in the file.
    fn session_chunks(form: Form, tracks: &[TestTrack], mut offset: u64) -> Vec<u8> {
        let mut positions = Vec::new();
        let mut add_position = |track: u8, index: u8, lba: i32| {
            positions.extend([0x01, track, index, 0]);
            let frames = (lba + 150) as u32;
            let time = [0, frames / 75 / 60, frames / 75 % 60, frames % 75].map(|part| part as u8);
            positions.extend(match form {
                Form::New => lba.to_be_bytes(),
                Form::OldBcd => time.map(to_bcd),
                Form::OldBinary => time,
            });
        };
        let mut places = vec![0; PLACES_HEADER_SIZE];
        add_position(0, 0, tracks[0].pregap_lba);
        for track in tracks {
            add_position(to_bcd(track.number), 0, track.pregap_lba);
            add_position(to_bcd(track.number), 1, track.start_lba);
            let start = offset + track.stored_pregap * u64::from(track.sector_size);
            let end = start + track.sector_count * u64::from(track.sector_size);
            places.extend([0; 12]);
            places.extend(track.sector_size.to_be_bytes());
            places.extend([track.mode, 0, 0, 1]);
            for position in [offset, start, end] {
                let bytes = position.to_be_bytes();
                places.extend(&bytes[if form == Form::New { 0 } else { 4 }..]);
            }
            offset = end;
        }
        let end = tracks
            .last()
            .map_or(0, |track| track.start_lba + track.sector_count as i32);
        add_position(LEAD_OUT_TRACK, 1, end);
        let (positions_name, places_name) = match form {
            Form::New => (b"CUEX", b"DAOX"),
            Form::OldBcd | Form::OldBinary => (b"CUES", b"DAOI"),
        };
        [
            chunk(positions_name, &positions),
            chunk(places_name, &places),
            chunk(b"SINF", &[0, 0, 0, tracks.len() as u8]),
        ]
        .concat()
    }

    /// Returns a file with the given sectors and chunks.
    fn nrg_file(form: Form, data: &[u8], chunks: &[u8]) -> Vec<u8> {
        let mut file = [data, chunks, &chunk(b"END!", &[])].concat();
        let offset = data.len() as u64;
        if form == Form::New {
            file.extend(TRAILER_64_BIT);
            file.extend(offset.to_be_bytes());
        } else {
            file.extend(TRAILER_32_BIT);
            file.extend((offset as u32).to_be_bytes());
        }
        file
    }

    /// Returns the sectors of [`TRACKS`]. The sector at LBA n has the number n + 1.
    fn disc_data() -> Vec<u8> {
        let mut data = vec![0xEE; 150 * 2048];
        data.extend(stored_sectors(1..4, SectorLayout::Cooked, false));
        data.extend(stored_sectors(4..45, SectorLayout::Audio, true));
        data
    }

    /// Returns the image of a file with one session.
    fn build(form: Form, tracks: &[TestTrack], data: &[u8]) -> Result<CdImage, CdError> {
        CdImage::from_nrg(nrg_file(form, data, &session_chunks(form, tracks, 0)))
    }

    /// Returns the disc of [`TRACKS`] from a CUE sheet.
    fn cue_disc() -> CdImage {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 00:00:03
  TRACK 03 AUDIO
    INDEX 00 00:00:40
    INDEX 01 00:00:42
";
        let data = [
            stored_sectors(1..4, SectorLayout::Cooked, false),
            stored_sectors(4..45, SectorLayout::Audio, false),
        ];
        CdImage::from_cue(sheet, data.concat()).unwrap()
    }

    #[test]
    fn a_disc_equals_its_cue_sheet() {
        for form in FORMS {
            let image = build(form, &TRACKS, &disc_data()).unwrap();
            let mut expected = cue_disc();
            let subchannel = (1..45).flat_map(|number| {
                if number < 4 {
                    [0; 96]
                } else {
                    subchannel_block(number)
                }
            });
            expected.subchannel = Some(subchannel.collect());
            assert_eq!(image.first_difference(&expected), None, "{form:?}");
            assert_eq!(image.unused_data(), [""; 0]);

            let mut file = std::io::Cursor::new(Vec::new());
            ChdExport::new(&image)
                .unwrap()
                .write(
                    &mut file,
                    ChdCodecs::Small,
                    std::num::NonZeroUsize::MIN,
                    |_, _| {},
                )
                .unwrap();
            let converted = CdImage::from_chd(file).unwrap();
            assert_eq!(image.first_difference(&converted), None);
        }
    }

    /// Verifies the choice between BCD and binary times.
    #[test]
    fn ambiguous_times_are_refused() {
        let first = TestTrack {
            mode: 0x07,
            sector_size: 2352,
            stored_pregap: 0,
            sector_count: 5,
            ..TRACKS[0]
        };
        let second = |start_lba| TestTrack {
            number: 2,
            pregap_lba: 5,
            start_lba,
            sector_count: 1,
            ..first
        };
        let data = stored_sectors(0..6, SectorLayout::Audio, false);
        // The binary frames 0x10 and 0x11 are the BCD frames 10 and 11.
        for (form, start_lba) in [(Form::OldBinary, 16), (Form::OldBcd, 10)] {
            let error = build(form, &[first, second(start_lba)], &data).unwrap_err();
            let expected = "valid as BCD numbers and as binary numbers";
            assert!(error.to_string().contains(expected), "{error}");
        }
        for form in FORMS {
            for start_lba in [5, 8] {
                let image = build(form, &[first, second(start_lba)], &data).unwrap();
                let start_lba = start_lba as u32;
                assert_layout(&image, &[(1, 0, 0, 5, false), (2, 5, start_lba, 1, false)]);
            }
            // The sector count puts the byte 0x0E into the time of the lead-out.
            let unsupported = TestTrack {
                mode: 0x03,
                sector_count: 14,
                ..first
            };
            let error = build(form, &[unsupported], &data).unwrap_err();
            assert!(error.to_string().contains("has the mode 0x03"), "{error}");
        }
        assert_eq!(read_time([0, 0, 0x02, 0x74], from_bcd), Some(74));
        assert_eq!(read_time([0, 0, 0x02, 0x75], from_bcd), None);
        assert_eq!(read_time([0, 0, 0x60, 0], from_bcd), None);
        assert_eq!(read_time([0, 0, 60, 0], Some), None);
    }

    /// Verifies that subchannel data without a position in any sector has no effect.
    #[test]
    fn useless_subcode_is_dropped() {
        let track = TestTrack {
            stored_pregap: 0,
            sector_count: 4,
            mode: 0x10,
            sector_size: 2448,
            ..TRACKS[0]
        };
        let mut data = stored_sectors(1..5, SectorLayout::Audio, true);
        for sector in data.as_chunks_mut::<2448>().0 {
            sector[2352..].fill(0x5A);
        }
        let image = build(Form::New, &[track], &data).unwrap();
        assert_raw_sectors(&image, &[1, 2, 3, 4]);
        assert!(!image.has_subchannel());
        ChdExport::new(&image).unwrap();
    }

    /// Verifies tracks without subchannel data and a pregap that the file lacks.
    #[test]
    fn a_pregap_without_data_reads_as_zeros() {
        let audio = |track| TestTrack {
            mode: 0x07,
            sector_size: 2352,
            stored_pregap: 0,
            ..track
        };
        let tracks = [audio(TRACKS[0]), audio(TRACKS[1]), audio(TRACKS[2])];
        let data = stored_sectors(0..42, SectorLayout::Audio, false);
        for form in FORMS {
            let image = build(form, &tracks, &data).unwrap();
            assert_layout(
                &image,
                &[
                    (1, 0, 0, 3, false),
                    (2, 3, 3, 37, false),
                    (3, 40, 42, 2, false),
                ],
            );
            let mut frame = [0xEE; 2352];
            for (lba, byte) in [(39, 39), (40, 0), (41, 0), (42, 40), (43, 41)] {
                image.read_sector_raw(lba, &mut frame).unwrap();
                assert_eq!(frame, [byte; 2352], "LBA {lba}");
            }
            assert!(!image.has_subchannel());
        }
    }

    #[test]
    fn the_mode_gives_the_layout_and_the_subcode() {
        for (mode, stored_size, expected) in [
            (0x00, 2048, Some((SectorLayout::Cooked, false))),
            (0x00, 2352, None),
            (0x02, 2048, Some((SectorLayout::CookedMode2, false))),
            (0x03, 2336, None),
            (0x05, 2352, Some((SectorLayout::RawMode1, false))),
            (0x06, 2352, Some((SectorLayout::RawMode2, false))),
            (0x07, 2352, Some((SectorLayout::Audio, false))),
            (0x07, 2448, None),
            (0x0F, 2448, Some((SectorLayout::RawMode1, true))),
            (0x10, 2448, Some((SectorLayout::Audio, true))),
            (0x10, 2352, None),
            (0x11, 2448, Some((SectorLayout::RawMode2, true))),
            (0x20, 2352, None),
        ] {
            assert_eq!(find_sector_layout(mode, stored_size), expected);
        }
    }

    #[test]
    fn an_image_loads_from_a_file() {
        let folder = TemporaryFolder::new("nrg");
        let form = Form::New;
        let file = nrg_file(form, &disc_data(), &session_chunks(form, &TRACKS, 0));
        let path = folder.write_file("disc.NRG", &file);
        let (image, description) = load_cd_image(&path).unwrap();
        assert_eq!(description, "disc.NRG (3 tracks, 44 sectors, NRG+SUB)");
        assert_eq!(image.source_files(), [path]);
    }

    #[test]
    fn several_sessions_give_a_defect() {
        let form = Form::New;
        let second = TestTrack {
            pregap_lba: 100,
            start_lba: 102,
            ..TRACKS[2]
        };
        let first_length = (150 + 3) * 2048 + 37 * 2448;
        let chunks = [
            session_chunks(form, &TRACKS[..2], 0),
            session_chunks(form, &[second], first_length),
        ]
        .concat();
        let image = CdImage::from_nrg(nrg_file(form, &disc_data(), &chunks)).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 3, 3, 37, false),
                (3, 100, 102, 2, true),
            ],
        );
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("2 sessions"), "{message}");
    }

    #[test]
    fn unsupported_and_damaged_files_are_refused() {
        let form = Form::New;
        let data = disc_data();
        let message = |tracks: &[TestTrack]| build(form, tracks, &data).unwrap_err().to_string();
        let [first, second, third] = TRACKS;
        for (track, expected) in [
            (TestTrack { mode: 3, ..third }, "track 3 has the mode 0x03"),
            (
                TestTrack { number: 2, ..third },
                "the pregap of track 2 has",
            ),
            (
                TestTrack {
                    stored_pregap: 1,
                    sector_count: 3,
                    start_lba: 42,
                    ..third
                },
                "has 2 sectors, but the file holds 1",
            ),
            (
                TestTrack {
                    pregap_lba: 41,
                    start_lba: 43,
                    ..third
                },
                "track before it ends at LBA 40",
            ),
            (
                TestTrack {
                    sector_count: 3,
                    ..third
                },
                "behind the sectors of the NRG file",
            ),
        ] {
            let message = message(&[first, second, track]);
            assert!(message.contains(expected), "{message}");
        }

        let chunks = session_chunks(form, &TRACKS, 0);
        let refuse = |chunks: &[u8], expected: &str| {
            let error = CdImage::from_nrg(nrg_file(form, &data, chunks)).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        };
        refuse(&[], "no tracks found");
        refuse(&chunk(b"ETN2", &[0; 32]), "track at once (ETN2)");
        refuse(&chunk(b"ETNF", &[0; 20]), "track at once (ETNF)");
        refuse(
            &[chunks.clone(), chunk(b"CUEX", &[])].concat(),
            "2 sessions",
        );
        refuse(
            &[chunks.clone(), chunk(b"DAOX", &[0; 30])].concat(),
            "wrong length of 30",
        );
        refuse(&[chunks.clone(), vec![0xFF; 8]].concat(), "is incomplete");
        // The entry of the lead-out is the last one of the first chunk.
        let mut without_lead_out = chunks.clone();
        without_lead_out[8 + 7 * 8 + 7] ^= 1;
        refuse(&without_lead_out, "the LBA of the lead-out is 45");
        let mut invalid_number = chunks;
        invalid_number[8 + 8 + 1] = 0x0B;
        invalid_number[8 + 16 + 1] = 0x0B;
        refuse(&invalid_number, "invalid track number 0x0b");
    }

    #[test]
    fn a_truncated_file_is_refused() {
        for form in FORMS {
            let data = disc_data();
            let file = nrg_file(form, &data, &session_chunks(form, &TRACKS, 0));
            for length in (0..20).chain(data.len() - 10..file.len()) {
                CdImage::from_nrg(file[..length].to_vec()).unwrap_err();
            }
            for offset in [0u64, data.len() as u64 + 1, u64::from(u32::MAX)] {
                let mut file = file.clone();
                let start = file.len() - 4;
                file[start..].copy_from_slice(&(offset as u32).to_be_bytes());
                CdImage::from_nrg(file).unwrap_err();
            }
        }
    }

    #[test]
    fn the_number_of_index_entries_has_a_limit() {
        let chunks = session_chunks(Form::New, &TRACKS, 0);
        let (positions, places) = chunks[8..].split_at(8 * 8);
        let load = |entry_count: usize| {
            let mut entries = positions.to_vec();
            entries.resize(entry_count * 8, 0);
            let chunks = [chunk(b"CUEX", &entries), places.to_vec()].concat();
            CdImage::from_nrg(nrg_file(Form::New, &disc_data(), &chunks))
        };
        assert_eq!(load(9902).unwrap().track_count(), 3);
        let error = load(9903).unwrap_err().to_string();
        assert!(
            error.contains("the chunk CUEX of the NRG file has 9903 entries"),
            "{error}"
        );
    }
}
