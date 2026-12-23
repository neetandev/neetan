//! CUE sheet parser.

use super::{
    CdError, FRAMES_PER_SECOND, SECONDS_PER_MINUTE,
    sheet::{
        DataFile, DiscSheet, FileFormat, IndexPosition, MAX_TRACK_NUMBER, SectorLayout, SheetTrack,
        session_defect,
    },
};

/// The largest number of FILE directives of a sheet. A track has its pregap in one file and its
/// sectors from INDEX 01 on in the next one.
const MAX_DATA_FILES: usize = 2 * MAX_TRACK_NUMBER as usize;

/// A track of a CUE sheet whose directives are not complete.
struct CueTrack {
    number: u8,
    sector_layout: SectorLayout,
    index00: Option<IndexPosition>,
    index01: Option<IndexPosition>,
    pregap_sectors: u32,
    postgap_sectors: u32,
}

/// Parses a "mm:ss:ff" time of a directive into a number of sectors.
fn parse_time(time: &str, directive: &str) -> Result<u32, CdError> {
    let invalid = || CdError::ParseError(format!("invalid time {time} in {directive}"));
    let mut fields = [0u32; 3];
    let mut parts = time.split(':');
    for field in &mut fields {
        *field = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(invalid)?;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    let [minutes, seconds, frames] = fields;
    minutes
        .checked_mul(SECONDS_PER_MINUTE)
        .and_then(|sum| sum.checked_add(seconds))
        .and_then(|sum| sum.checked_mul(FRAMES_PER_SECOND))
        .and_then(|sum| sum.checked_add(frames))
        .ok_or_else(|| CdError::ParseError(format!("the time {time} in {directive} is too large")))
}

/// Returns the sector layout of a TRACK mode.
fn parse_mode(mode: &str, track_number: u8) -> Result<SectorLayout, CdError> {
    match mode.to_uppercase().as_str() {
        "MODE1/2352" => Ok(SectorLayout::RawMode1),
        "MODE2/2352" => Ok(SectorLayout::RawMode2),
        "MODE1/2048" => Ok(SectorLayout::Cooked),
        "MODE2/2048" => Ok(SectorLayout::CookedMode2),
        "AUDIO" => Ok(SectorLayout::Audio),
        _ => Err(CdError::UnsupportedFormat(format!(
            "track {track_number} has the unsupported mode {mode}"
        ))),
    }
}

/// Returns the argument of a directive at `position`.
fn argument<'a>(tokens: &[&'a str], position: usize) -> Result<&'a str, CdError> {
    tokens.get(position).copied().ok_or_else(|| {
        CdError::ParseError(format!(
            "{} directive missing arguments",
            tokens[0].to_uppercase()
        ))
    })
}

/// Returns the track that a directive belongs to.
fn current_track<'a>(
    tracks: &'a mut [CueTrack],
    directive: &str,
) -> Result<&'a mut CueTrack, CdError> {
    tracks
        .last_mut()
        .ok_or_else(|| CdError::ParseError(format!("{directive} before TRACK")))
}

/// Parses a FILE directive.
fn parse_file(line: &str, tokens: &[&str]) -> Result<DataFile, CdError> {
    let name_token = argument(tokens, 1)?;
    argument(tokens, 2)?;
    let file_type = tokens[tokens.len() - 1].to_uppercase();
    let format = match file_type.as_str() {
        "BINARY" => FileFormat::Raw,
        "WAVE" | "FLAC" => FileFormat::Sound,
        _ => {
            return Err(CdError::UnsupportedFormat(format!(
                "FILE directive with the type {file_type}. The supported types are BINARY, WAVE \
                 and FLAC"
            )));
        }
    };
    let arguments = line[tokens[0].len()..].trim();
    let name = match arguments.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next().unwrap_or(""),
        None => name_token,
    };
    Ok(DataFile {
        name: name.to_string(),
        format,
    })
}

/// Returns the number of the session that the remark `REM SESSION` starts.
fn parse_session(tokens: &[&str]) -> Option<u32> {
    let [_, keyword, number, ..] = tokens else {
        return None;
    };
    if !keyword.eq_ignore_ascii_case("SESSION") {
        return None;
    }
    number.parse().ok()
}

/// Checks that the sound files hold only audio tracks.
fn check_sound_files(files: &[DataFile], tracks: &[SheetTrack]) -> Result<(), CdError> {
    let data_tracks = tracks
        .iter()
        .filter(|track| track.sector_layout != SectorLayout::Audio);
    for track in data_tracks {
        for position in track.index00.iter().chain([&track.index01]) {
            let file = &files[position.file_index];
            if file.format == FileFormat::Sound {
                return Err(CdError::ParseError(format!(
                    "the data track {} lies in the sound file {}",
                    track.number, file.name
                )));
            }
        }
    }
    Ok(())
}

/// Parses the text of a CUE sheet.
pub(super) fn parse_cue_sheet(content: &str) -> Result<DiscSheet, CdError> {
    let mut tracks: Vec<CueTrack> = Vec::new();
    let mut files = Vec::new();
    let mut session_count = 1;

    for line in content.lines() {
        let line = line.trim();
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some(directive) = tokens.first() else {
            continue;
        };

        match directive.to_uppercase().as_str() {
            "FILE" => {
                files.push(parse_file(line, &tokens)?);
                if files.len() > MAX_DATA_FILES {
                    return Err(CdError::ParseError(format!(
                        "the CUE sheet has more than {MAX_DATA_FILES} FILE directives"
                    )));
                }
            }
            "TRACK" => {
                if files.is_empty() {
                    return Err(CdError::ParseError("TRACK before FILE directive".into()));
                }
                let number_token = argument(&tokens, 1)?;
                let number = number_token.parse::<u8>().map_err(|_| {
                    CdError::ParseError(format!("invalid track number: {number_token}"))
                })?;
                tracks.push(CueTrack {
                    number,
                    sector_layout: parse_mode(argument(&tokens, 2)?, number)?,
                    index00: None,
                    index01: None,
                    pregap_sectors: 0,
                    postgap_sectors: 0,
                });
                if tracks.len() > usize::from(MAX_TRACK_NUMBER) {
                    return Err(CdError::ParseError(format!(
                        "the CUE sheet has more than {MAX_TRACK_NUMBER} tracks"
                    )));
                }
            }
            "INDEX" => {
                let track = current_track(&mut tracks, "INDEX")?;
                let index_token = argument(&tokens, 1)?;
                let index_number = index_token.parse::<u8>().map_err(|_| {
                    CdError::ParseError(format!(
                        "invalid index number {index_token} of track {}",
                        track.number
                    ))
                })?;
                let directive = format!("INDEX {index_number:02} of track {}", track.number);
                let position = IndexPosition {
                    file_index: files.len() - 1,
                    sector: parse_time(argument(&tokens, 2)?, &directive)?,
                };
                match index_number {
                    0 => track.index00 = Some(position),
                    1 => track.index01 = Some(position),
                    _ => {}
                }
            }
            "PREGAP" => {
                let track = current_track(&mut tracks, "PREGAP")?;
                let directive = format!("PREGAP of track {}", track.number);
                track.pregap_sectors = parse_time(argument(&tokens, 1)?, &directive)?;
            }
            "POSTGAP" => {
                let track = current_track(&mut tracks, "POSTGAP")?;
                let directive = format!("POSTGAP of track {}", track.number);
                track.postgap_sectors = parse_time(argument(&tokens, 1)?, &directive)?;
            }
            "REM" => session_count = session_count.max(parse_session(&tokens).unwrap_or(1)),
            _ => {}
        }
    }

    if tracks.is_empty() {
        return Err(CdError::ParseError("no tracks found in CUE sheet".into()));
    }
    // PREGAP describes the lead-in on the first track, which lies outside of the LBA range.
    tracks[0].pregap_sectors = 0;
    let tracks = tracks
        .into_iter()
        .map(|track| {
            let index01 = track.index01.ok_or_else(|| {
                CdError::ParseError(format!("track {} missing INDEX 01", track.number))
            })?;
            Ok(SheetTrack {
                number: track.number,
                sector_layout: track.sector_layout,
                index00: track.index00,
                index01,
                pregap_sectors: track.pregap_sectors,
                postgap_sectors: track.postgap_sectors,
            })
        })
        .collect::<Result<Vec<_>, CdError>>()?;
    check_sound_files(&files, &tracks)?;
    Ok(DiscSheet {
        files,
        tracks,
        declared_length: None,
        defect: session_defect(session_count),
    })
}

#[cfg(test)]
mod tests {
    use super::{super::CdImage, *};

    #[test]
    fn cue_missing_file_directive() {
        let cue = r#"TRACK 01 MODE1/2048
    INDEX 01 00:00:00
"#;
        assert!(CdImage::from_cue(cue, vec![]).is_err());
    }

    #[test]
    fn cue_missing_index01() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    INDEX 00 00:00:00
"#;
        assert!(CdImage::from_cue(cue, vec![]).is_err());
    }

    #[test]
    fn cue_no_tracks() {
        let cue = r#"FILE "test.bin" BINARY
"#;
        assert!(CdImage::from_cue(cue, vec![]).is_err());
    }

    #[test]
    fn cue_unsupported_file_type() {
        let cue = r#"FILE "test.mp3" MP3
  TRACK 01 AUDIO
    INDEX 01 00:00:00
"#;
        assert!(CdImage::from_cue(cue, vec![]).is_err());
    }

    #[test]
    fn cue_unsupported_track_mode() {
        let cue = r#"FILE "test.bin" BINARY
  TRACK 01 CDG
    INDEX 01 00:00:00
"#;
        assert!(CdImage::from_cue(cue, vec![]).is_err());
    }

    #[test]
    fn cue_with_remarks_and_metadata() {
        let cue = r#"REM GENRE "Game"
REM DATE 1995
CATALOG 1234567890123
PERFORMER "Test Artist"
TITLE "Test Disc"
FILE "test.bin" BINARY
  TRACK 01 MODE1/2048
    ISRC JPXXX1234567
    FLAGS DCP
    INDEX 01 00:00:00
"#;
        let bin_data = vec![0u8; 2048 * 10];
        let image = CdImage::from_cue(cue, bin_data).unwrap();
        assert_eq!(image.track_count(), 1);
    }

    /// Returns the message of the error of a sheet.
    fn error_message(sheet: &str) -> String {
        parse_cue_sheet(sheet).unwrap_err().to_string()
    }

    #[test]
    fn times_count_sectors() {
        for (time, sectors) in [
            ("00:00:00", 0),
            ("00:00:01", 1),
            ("00:02:00", 150),
            ("01:02:03", 4_653),
            ("72:30:00", 326_250),
        ] {
            assert_eq!(parse_time(time, "INDEX 01").unwrap(), sectors);
        }
        for time in [
            "",
            "00:00",
            "aa:bb:cc",
            "00:00:00:00",
            "-1:00:00",
            "00:00:4294967296",
        ] {
            let message = parse_time(time, "PREGAP of track 3")
                .unwrap_err()
                .to_string();
            assert_eq!(
                message,
                format!("parse error: invalid time {time} in PREGAP of track 3")
            );
        }
        for time in ["4294967295:00:00", "00:4294967295:00", "954437:12:00"] {
            let message = parse_time(time, "INDEX 01 of track 2")
                .unwrap_err()
                .to_string();
            assert!(message.contains(time), "{message}");
            assert!(
                message.contains("INDEX 01 of track 2 is too large"),
                "{message}"
            );
        }
    }

    #[test]
    fn indices_take_the_file_before_them() {
        let sheet = parse_cue_sheet(
            "FILE \"a b.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
    POSTGAP 00:00:07
  TRACK 02 AUDIO
    PREGAP 00:00:03
    INDEX 00 00:00:20
FILE b.bin BINARY
    INDEX 01 00:00:01
    INDEX 02 00:00:02
",
        )
        .unwrap();
        assert_eq!(
            sheet.files,
            [DataFile::raw("a b.bin"), DataFile::raw("b.bin")]
        );
        let [first, second] = sheet.tracks.as_slice() else {
            panic!("two tracks");
        };
        assert_eq!((first.number, second.number), (1, 2));
        assert_eq!(first.sector_layout, SectorLayout::Cooked);
        assert_eq!(second.sector_layout, SectorLayout::Audio);
        let position = |file_index, sector| IndexPosition { file_index, sector };
        assert_eq!((first.index00, first.index01), (None, position(0, 0)));
        assert_eq!(
            (second.index00, second.index01),
            (Some(position(0, 20)), position(1, 1))
        );
        assert_eq!((first.pregap_sectors, first.postgap_sectors), (0, 7));
        assert_eq!((second.pregap_sectors, second.postgap_sectors), (3, 0));
    }

    #[test]
    fn errors_name_the_directive_or_the_track() {
        let track = "FILE \"a.bin\" BINARY\n  TRACK 07 AUDIO\n";
        for (sheet, expected) in [
            ("INDEX 01 00:00:00".into(), "INDEX before TRACK"),
            ("PREGAP 00:00:00".into(), "PREGAP before TRACK"),
            ("POSTGAP 00:00:00".into(), "POSTGAP before TRACK"),
            ("FILE \"a.bin\"".into(), "FILE directive missing arguments"),
            (
                "FILE \"a.mp3\" mp3".into(),
                "FILE directive with the type MP3. The supported types are BINARY, WAVE and FLAC",
            ),
            (
                format!("{track}TRACK 08"),
                "TRACK directive missing arguments",
            ),
            (
                format!("{track}TRACK 256 AUDIO"),
                "invalid track number: 256",
            ),
            (
                format!("{track}TRACK 08 CDG"),
                "track 8 has the unsupported mode CDG",
            ),
            (
                format!("{track}INDEX 01"),
                "INDEX directive missing arguments",
            ),
            (
                format!("{track}INDEX x 00:00:00"),
                "invalid index number x of track 7",
            ),
            (
                format!("{track}INDEX 00 0:0"),
                "invalid time 0:0 in INDEX 00 of track 7",
            ),
            (
                format!("{track}POSTGAP two"),
                "invalid time two in POSTGAP of track 7",
            ),
            (
                format!("{track}POSTGAP"),
                "POSTGAP directive missing arguments",
            ),
            (track.into(), "track 7 missing INDEX 01"),
        ] {
            let message = error_message(&sheet);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn the_numbers_of_files_and_tracks_have_a_limit() {
        let track = "TRACK 07 AUDIO\nINDEX 01 00:00:00\n";
        let files = "FILE \"disc.bin\" BINARY\n".repeat(198);
        assert!(parse_cue_sheet(&format!("{files}{track}")).is_ok());
        let message = error_message(&format!("{files}{files}{track}"));
        assert!(
            message.contains("more than 198 FILE directives"),
            "{message}"
        );
        let tracks = track.repeat(100);
        let message = error_message(&format!("FILE \"disc.bin\" BINARY\n{tracks}"));
        assert!(message.contains("more than 99 tracks"), "{message}");
    }
}
