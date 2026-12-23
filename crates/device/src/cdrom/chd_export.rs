//! The export of a disc to a CHD file and the comparison of two discs.
//!
//! A CHD file holds the stored sectors of the tracks, the lengths of their gaps, and the
//! subchannel data of the stored sectors. An image with a sign of damage in its source files has no
//! export.

use std::{
    io::{Seek, Write},
    num::NonZeroUsize,
    ops::ControlFlow,
};

use chd::{
    ChdWriteError, Codec, DEFAULT_CODECS, FAST_CODECS, MAXIMUM_DISC_FRAMES, Pregap, SubcodeType,
    WriteOptions,
};

use super::{
    CdError, CdImage, FRAMES_PER_SECOND, SECONDS_PER_MINUTE, Track,
    sheet::SectorLayout,
    subchannel::{SUBCHANNEL_BYTES_PER_SECTOR, holds_any_position, interleave},
};

/// The choice of the codecs of a new CHD file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChdCodecs {
    /// LZMA, Deflate and FLAC for the smallest files. All programs with support for version 5 read
    /// them.
    #[default]
    Small,
    /// Zstandard and FLAC for a fast write and a fast read.
    Fast,
}

impl ChdCodecs {
    /// Returns the list of the codecs.
    fn list(self) -> &'static [Codec] {
        match self {
            ChdCodecs::Small => &DEFAULT_CODECS,
            ChdCodecs::Fast => &FAST_CODECS,
        }
    }
}

/// A disc that a CHD file can hold without a loss.
#[derive(Debug)]
pub struct ChdExport<'a> {
    image: &'a CdImage,
    /// The tracks of the CHD file in the order of the tracks of the disc.
    tracks: Vec<chd::Track>,
}

impl<'a> ChdExport<'a> {
    /// Checks a disc and lays out its tracks for a CHD file. Fails for a disc with a sign of damage
    /// in its source files, for a disc with missing data, and for a disc that
    /// [`CdImage::from_chd`] cannot give back unchanged.
    pub fn new(image: &'a CdImage) -> Result<Self, CdError> {
        if let Some(defect) = &image.source_defect {
            return Err(CdError::Chd(defect.clone()));
        }
        check_tracks(image)?;
        check_subchannel(image)?;
        check_size(image)?;
        Ok(Self {
            image,
            tracks: chd_tracks(image),
        })
    }

    /// Returns the number of bytes of the stored sectors and of the subchannel data.
    pub fn disc_size(&self) -> u64 {
        let sector_data_size: u64 = self.image.tracks.iter().map(track_data_size).sum();
        sector_data_size + self.image.subchannel.as_ref().map_or(0, Vec::len) as u64
    }

    /// Writes the CHD file to an empty output and returns its size in bytes. At most `thread_count`
    /// threads compress the disc. `progress` gets the number of finished steps and the number of
    /// all steps.
    pub fn write(
        &self,
        output: &mut (impl Write + Seek + ?Sized),
        codecs: ChdCodecs,
        thread_count: NonZeroUsize,
        mut progress: impl FnMut(u32, u32),
    ) -> Result<u64, CdError> {
        let options = WriteOptions {
            codecs: codecs.list(),
            thread_count,
        };
        let summary = chd::write_chd(
            output,
            &self.tracks,
            &|track: &chd::Track, frame, output: &mut [u8]| self.read_frame(track, frame, output),
            &options,
            |finished, total| {
                progress(finished, total);
                ControlFlow::Continue(())
            },
        )?;
        Ok(summary.file_size)
    }

    /// Writes the sector data and the raw subcode of a stored sector to `output`. `frame` counts
    /// the stored sectors of the track.
    fn read_frame(&self, chd_track: &chd::Track, frame: u32, output: &mut [u8]) {
        let track = &self.image.tracks[usize::from(chd_track.number) - 1];
        let sector_size = usize::from(track.sector_size);
        let (first_lba, first_offset) = track.stored_start();
        let start = first_offset as usize + frame as usize * sector_size;
        let stored = &self.image.data[start..start + sector_size];
        let (sector, subcode) = output.split_at_mut(sector_size);
        match track.sector_layout {
            SectorLayout::Cooked
            | SectorLayout::CookedMode2
            | SectorLayout::RawMode1
            | SectorLayout::RawMode2 => sector.copy_from_slice(stored),
            SectorLayout::Audio => {
                let samples = sector.as_chunks_mut::<2>().0;
                for (sample, &[low, high]) in samples.iter_mut().zip(stored.as_chunks().0) {
                    *sample = [high, low];
                }
            }
        }
        if let Some(subchannel) = &self.image.subchannel {
            let sectors = subchannel.as_chunks::<SUBCHANNEL_BYTES_PER_SECTOR>().0;
            subcode.copy_from_slice(&interleave(&sectors[(first_lba + frame) as usize]));
        }
    }
}

impl From<ChdWriteError> for CdError {
    /// Keeps the message of the error.
    fn from(error: ChdWriteError) -> Self {
        CdError::Chd(error.to_string())
    }
}

/// Returns the number of bytes of the stored sectors of a track and its pregap.
fn track_data_size(track: &Track) -> u64 {
    u64::from(track.stored_sectors()) * u64::from(track.sector_size)
}

/// Checks that the track numbers ascend from 1 without a gap and that the data files hold all
/// tracks.
fn check_tracks(image: &CdImage) -> Result<(), CdError> {
    for (index, track) in image.tracks.iter().enumerate() {
        if usize::from(track.number) != index + 1 {
            return Err(CdError::Chd(format!(
                "the disc has the track number {} at the position {}, but the tracks of a CHD file \
                 have the numbers from 1 without a gap",
                track.number,
                index + 1
            )));
        }
        if track.sector_count == 0 {
            return Err(CdError::Chd(format!(
                "the data file lacks the data of track {}",
                track.number
            )));
        }
    }
    if let Some(first) = image.tracks.first()
        && first.pregap_sectors() > 0
        && !first.has_stored_pregap
    {
        return Err(CdError::Chd(format!(
            "track {} begins at LBA {}, and a CHD file cannot hold the gap in front of it without \
             its data",
            first.number, first.start_lba
        )));
    }
    let missing_lba = image.first_unreadable_sector(0);
    if missing_lba < image.total_sectors {
        let track = image.track_with_pregap_for_lba(missing_lba);
        return Err(CdError::Chd(format!(
            "the data file lacks the sector at LBA {missing_lba} of track {}",
            track.map_or(0, |track| track.number)
        )));
    }
    Ok(())
}

/// Checks that a CHD file can hold all subchannel data and that its loader accepts the data.
fn check_subchannel(image: &CdImage) -> Result<(), CdError> {
    let Some(subchannel) = &image.subchannel else {
        return Ok(());
    };
    if !holds_any_position(subchannel) {
        return Err(CdError::Chd(
            "the subchannel data of the disc has no valid position in the Q channel, and it would \
             be lost in a CHD file"
                .to_string(),
        ));
    }
    let sectors = subchannel.as_chunks::<SUBCHANNEL_BYTES_PER_SECTOR>().0;
    for track in &image.tracks {
        for lba in track.pregap_lba..track.end_lba() {
            if !track.is_stored(lba) && sectors[lba as usize].iter().any(|&byte| byte != 0) {
                return Err(CdError::Chd(format!(
                    "the gap sector at LBA {lba} of track {} has subchannel data, but a CHD file \
                     holds no data of this gap",
                    track.number
                )));
            }
        }
    }
    Ok(())
}

/// Checks that the stored sectors fit into a CHD file.
fn check_size(image: &CdImage) -> Result<(), CdError> {
    let sectors = image.tracks.iter().map(Track::stored_sectors).sum::<u32>();
    if sectors > MAXIMUM_DISC_FRAMES {
        return Err(CdError::Chd(format!(
            "the disc has {sectors} sectors, but a CHD file of a CD-ROM holds at most \
             {MAXIMUM_DISC_FRAMES} sectors ({} minutes)",
            MAXIMUM_DISC_FRAMES / FRAMES_PER_SECOND / SECONDS_PER_MINUTE
        )));
    }
    Ok(())
}

/// Returns the tracks of the CHD file.
fn chd_tracks(image: &CdImage) -> Vec<chd::Track> {
    let subcode_type = if image.subchannel.is_some() {
        SubcodeType::Raw
    } else {
        SubcodeType::None
    };
    let mut tracks: Vec<chd::Track> = Vec::with_capacity(image.tracks.len());
    for track in &image.tracks {
        let track_type = chd_track_type(track.sector_layout);
        let pregap = if track.has_stored_pregap {
            Pregap {
                frames: track.pregap_sectors(),
                track_type,
                subcode_type,
                is_stored: true,
            }
        } else {
            Pregap {
                frames: track.pregap_sectors(),
                track_type: chd::TrackType::Mode1,
                subcode_type: SubcodeType::None,
                is_stored: false,
            }
        };
        tracks.push(chd::Track {
            number: track.number,
            session: 1,
            track_type,
            subcode_type,
            first_frame: tracks.last().map_or(0, chd::Track::end_frame),
            frames: track.stored_sectors(),
            pregap,
            postgap_frames: track.postgap_sectors,
        });
    }
    tracks
}

/// Returns the type of a track with the given sectors.
fn chd_track_type(sector_layout: SectorLayout) -> chd::TrackType {
    match sector_layout {
        SectorLayout::Cooked => chd::TrackType::Mode1,
        SectorLayout::CookedMode2 => chd::TrackType::Mode2Form1,
        SectorLayout::RawMode1 => chd::TrackType::Mode1Raw,
        SectorLayout::RawMode2 => chd::TrackType::Mode2Raw,
        SectorLayout::Audio => chd::TrackType::Audio,
    }
}

impl CdImage {
    /// Compares the tracks, the stored sectors and the subchannel data of two discs. Returns a
    /// description of the first difference, or `None` for equal discs. The place of the sectors in
    /// the data files and the bytes that belong to no track have no effect.
    pub fn first_difference(&self, other: &CdImage) -> Option<String> {
        if self.tracks.len() != other.tracks.len() {
            return Some(format!(
                "the number of tracks: {} and {}",
                self.tracks.len(),
                other.tracks.len()
            ));
        }
        if self.total_sectors != other.total_sectors {
            return Some(format!(
                "the number of sectors: {} and {}",
                self.total_sectors, other.total_sectors
            ));
        }
        let mut pairs = self.tracks.iter().zip(&other.tracks);
        pairs
            .clone()
            .find_map(|(track, other_track)| track_difference(track, other_track))
            .or_else(|| pairs.find_map(|(track, _)| self.sector_difference(other, track)))
            .or_else(|| self.subchannel_difference(other))
    }

    /// Returns the stored bytes of all sectors of a track, or `None` if the data files lack some of
    /// them.
    fn stored_data(&self, track: &Track) -> Option<&[u8]> {
        let start = track.stored_start().1 as usize;
        self.data
            .get(start..start + track_data_size(track) as usize)
    }

    /// Describes the first different stored sector of a track that both discs have.
    fn sector_difference(&self, other: &CdImage, track: &Track) -> Option<String> {
        let other_track = other.track(track.number)?;
        let number = track.number;
        let (Some(data), Some(other_data)) =
            (self.stored_data(track), other.stored_data(other_track))
        else {
            return Some(format!("the data of track {number} is incomplete"));
        };
        let index = first_different_chunk(data, other_data, usize::from(track.sector_size))?;
        let lba = track.stored_start().0 + index;
        Some(format!("the sector at LBA {lba} of track {number}"))
    }

    /// Describes the first sector with different subchannel data.
    fn subchannel_difference(&self, other: &CdImage) -> Option<String> {
        let (subchannel, other_subchannel) = match (&self.subchannel, &other.subchannel) {
            (None, None) => return None,
            (Some(subchannel), Some(other_subchannel)) => (subchannel, other_subchannel),
            (Some(_), None) | (None, Some(_)) => {
                return Some("only one disc has subchannel data".to_string());
            }
        };
        let lba = first_different_chunk(subchannel, other_subchannel, SUBCHANNEL_BYTES_PER_SECTOR)?;
        Some(format!("the subchannel data of the sector at LBA {lba}"))
    }
}

/// Returns the index of the first chunk that differs. A missing chunk differs from any other.
fn first_different_chunk(data: &[u8], other_data: &[u8], chunk_size: usize) -> Option<u32> {
    if data == other_data {
        return None;
    }
    let is_equal = |(chunk, other_chunk)| chunk == other_chunk;
    let mut pairs = data.chunks(chunk_size).zip(other_data.chunks(chunk_size));
    let equal_chunks = data.len().min(other_data.len()).div_ceil(chunk_size);
    Some(
        pairs
            .position(|pair| !is_equal(pair))
            .unwrap_or(equal_chunks) as u32,
    )
}

/// Describes the first different field of two tracks.
fn track_difference(track: &Track, other: &Track) -> Option<String> {
    let Track {
        number,
        track_type,
        sector_size,
        start_lba,
        pregap_lba,
        has_stored_pregap,
        sector_count,
        postgap_sectors,
        file_offset: _,
        sector_layout,
    } = *track;
    let describe = |field: &str, value: String, other_value: String| {
        (value != other_value)
            .then(|| format!("the {field} of track {number}: {value} and {other_value}"))
    };
    let compare = |field, value: u32, other_value: u32| {
        describe(field, value.to_string(), other_value.to_string())
    };
    let yes_or_no = |value| if value { "yes" } else { "no" }.to_string();
    compare("number", number.into(), other.number.into())
        .or_else(|| {
            let (value, other_value) = (track_type, other.track_type);
            describe("type", format!("{value:?}"), format!("{other_value:?}"))
        })
        .or_else(|| {
            let (value, other_value) = (sector_layout, other.sector_layout);
            describe(
                "sector layout",
                format!("{value:?}"),
                format!("{other_value:?}"),
            )
        })
        .or_else(|| compare("sector size", sector_size.into(), other.sector_size.into()))
        .or_else(|| compare("pregap LBA", pregap_lba, other.pregap_lba))
        .or_else(|| compare("start LBA", start_lba, other.start_lba))
        .or_else(|| {
            let (value, other_value) = (has_stored_pregap, other.has_stored_pregap);
            describe("stored pregap", yes_or_no(value), yes_or_no(other_value))
        })
        .or_else(|| compare("sector count", sector_count, other.sector_count))
        .or_else(|| compare("postgap", postgap_sectors, other.postgap_sectors))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{
        super::{
            TrackType,
            sound_file::tests::flac_file,
            subchannel::sub_q_crc,
            wave_file::tests::{wave_file, wave_file_with_length},
        },
        *,
    };

    /// Returns sectors whose content depends on their number.
    fn sectors(numbers: std::ops::Range<usize>, sector_size: usize) -> Vec<u8> {
        numbers
            .flat_map(|number| (0..sector_size).map(move |index| (number * 7 + index / 5) as u8))
            .collect()
    }

    /// Returns the disc of a CUE sheet.
    fn cue_disc(sheet: &str, files: Vec<Vec<u8>>) -> CdImage {
        CdImage::from_cue_files(sheet, files).unwrap()
    }

    /// Returns subchannel data with a position in each sector and data in the other channels.
    fn subchannel_data(sector_count: u8) -> Vec<u8> {
        (0..sector_count)
            .flat_map(|number| {
                let mut sector: [u8; 96] =
                    std::array::from_fn(|index| number.wrapping_mul(31) ^ index as u8);
                sector[12..22].copy_from_slice(&[1, 1, 1, 0, 0, number, 0, 0, 2, number]);
                let crc = sub_q_crc(&sector[12..22]);
                sector[22..24].copy_from_slice(&crc);
                sector
            })
            .collect()
    }

    /// Returns a disc of a CCD file with 11 sectors, a stored pregap and subchannel data.
    fn ccd_disc() -> CdImage {
        let sheet = "[TRACK 1]\nMODE=1\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 0=5\nINDEX 1=7\n";
        CdImage::from_ccd(sheet, sectors(0..11, 2352), Some(subchannel_data(11))).unwrap()
    }

    /// Returns a disc with a data track, a gap without data, a stored pregap and a postgap.
    fn mixed_disc() -> CdImage {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:05
    POSTGAP 00:00:03
  TRACK 03 AUDIO
    INDEX 00 00:00:09
    INDEX 01 00:00:11
";
        cue_disc(
            sheet,
            vec![[sectors(0..5, 2048), sectors(5..18, 2352)].concat()],
        )
    }

    /// Writes a disc to a CHD file and loads it again.
    fn round_trip(image: &CdImage, codecs: ChdCodecs) -> CdImage {
        let mut file = Cursor::new(Vec::new());
        let export = ChdExport::new(image).unwrap();
        let threads = NonZeroUsize::new(2).unwrap();
        let mut last_progress = None;
        let size = export
            .write(&mut file, codecs, threads, |finished, total| {
                last_progress = Some((finished, total));
            })
            .unwrap();
        assert_eq!(size, file.get_ref().len() as u64);
        assert!(last_progress.is_some_and(|(finished, total)| finished == total));
        file.set_position(0);
        CdImage::from_chd(file).unwrap()
    }

    /// Checks that a CHD file gives back all sectors of a disc and that the comparison agrees.
    fn assert_round_trip(image: &CdImage) {
        for codecs in [ChdCodecs::Small, ChdCodecs::Fast] {
            let loaded = round_trip(image, codecs);
            assert_eq!(loaded.total_sectors(), image.total_sectors());
            let layout = |disc: &CdImage| -> Vec<String> {
                let without_offset = |track: &Track| Track {
                    file_offset: 0,
                    ..track.clone()
                };
                let tracks = disc.tracks().iter().map(without_offset);
                tracks.map(|track| format!("{track:?}")).collect()
            };
            assert_eq!(layout(&loaded), layout(image));
            let mut frames = [[0x11; 2352], [0x22; 2352]];
            for lba in 0..image.total_sectors() {
                let [frame, loaded_frame] = &mut frames;
                assert_eq!(image.read_sector_raw(lba, frame), Some(2352));
                assert_eq!(loaded.read_sector_raw(lba, loaded_frame), Some(2352));
                assert!(frame == loaded_frame, "LBA {lba}");
            }
            assert!(loaded.subchannel == image.subchannel);
            assert_eq!(image.first_difference(&loaded), None);
            assert_eq!(loaded.first_difference(image), None);
        }
    }

    /// Verifies a disc with one track of each mode. The number of sectors is no multiple of 4.
    #[test]
    fn discs_of_all_modes_round_trip() {
        for (mode, sector_size) in [
            ("MODE1/2048", 2048),
            ("MODE2/2048", 2048),
            ("MODE1/2352", 2352),
            ("MODE2/2352", 2352),
            ("AUDIO", 2352),
        ] {
            let sheet =
                format!("FILE \"disc.bin\" BINARY\n  TRACK 01 {mode}\n    INDEX 01 00:00:00\n");
            for count in [1, 4, 13] {
                let disc = cue_disc(&sheet, vec![sectors(0..count, sector_size)]);
                assert_round_trip(&disc);
                let export = ChdExport::new(&disc).unwrap();
                assert_eq!(export.disc_size(), (count * sector_size) as u64);
                assert!(disc.unused_data().is_empty());
            }
        }
    }

    /// Verifies all gaps in one file with tracks of both sector sizes.
    #[test]
    fn a_disc_with_all_gaps_round_trips() {
        assert_round_trip(&mixed_disc());
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2352
    PREGAP 00:02:00
    INDEX 00 00:00:00
    INDEX 01 00:00:03
  TRACK 02 MODE1/2048
    PREGAP 00:00:01
    INDEX 00 00:00:08
    INDEX 01 00:00:10
    POSTGAP 00:00:02
  TRACK 03 MODE2/2352
    INDEX 00 00:00:15
    INDEX 01 00:00:16
";
        let data = [
            sectors(0..8, 2352),
            sectors(8..15, 2048),
            sectors(15..18, 2352),
        ];
        assert_round_trip(&cue_disc(sheet, vec![data.concat()]));
    }

    /// Verifies the descriptions of the samples that belong to no track.
    #[test]
    fn unused_samples_are_counted_in_sectors() {
        let sheet = "FILE \"1.wav\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:02
FILE \"2.wav\" WAVE
";
        let file = wave_file(&sectors(0..3, 2352)[..5000]);
        let disc = cue_disc(sheet, vec![file.clone(), file]);
        let expected = [
            "Track 1 begins at sector 2 of the sound file 1.wav. The 2 sectors in front of it \
             belong to no track",
            "The 3 sectors of the sound file 2.wav belong to no track",
        ];
        assert_eq!(disc.unused_data(), expected);
        assert_round_trip(&disc);
    }

    /// Verifies a disc with a data file and sound files with an incomplete last sector, and the
    /// refusal of a truncated WAVE file.
    #[test]
    fn a_disc_with_sound_files_round_trips() {
        let sheet = "FILE \"1.iso\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
FILE \"2.flac\" FLAC
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:00
FILE \"3.wav\" WAVE
  TRACK 03 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:00:01
";
        let data = sectors(0..5, 2048);
        let flac = flac_file(&sectors(5..9, 2352)[..9000]);
        let wave = sectors(9..13, 2352);
        let disc = cue_disc(
            sheet,
            vec![data.clone(), flac.clone(), wave_file(&wave[..9000])],
        );
        assert_round_trip(&disc);
        let truncated = wave_file_with_length(&wave, 10_000);
        let disc = cue_disc(sheet, vec![data, flac, truncated]);
        let error = ChdExport::new(&disc).unwrap_err().to_string();
        assert!(
            error.contains("the sound file 3.wav declares 10000 bytes"),
            "{error}"
        );
    }

    /// Verifies a pregap that is split between two files, and bytes that belong to no track: the
    /// sectors in front of a late INDEX 01 and a file without a track.
    #[test]
    fn a_disc_of_several_files_round_trips() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:02
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    INDEX 00 00:00:06
FILE \"3.bin\" BINARY
    INDEX 01 00:00:01
FILE \"4.bin\" BINARY
";
        let files = vec![
            sectors(0..9, 2048),
            sectors(9..18, 2352),
            sectors(18..23, 2352),
            vec![0x77; 100],
        ];
        let disc = cue_disc(sheet, files);
        assert_round_trip(&disc);
        let export = ChdExport::new(&disc).unwrap();
        let expected = [
            "Track 1 begins at sector 2 of the data file 1. The 4096 bytes in front of it belong to \
             no track",
            "The data file 4 with 100 bytes belongs to no track",
        ];
        assert_eq!(disc.unused_data(), expected);
        assert_eq!(export.disc_size(), 7 * 2048 + 14 * 2352);
    }

    #[test]
    fn ccd_and_iso_discs_round_trip() {
        let disc = ccd_disc();
        assert!(disc.has_subchannel());
        assert_round_trip(&disc);
        let export = ChdExport::new(&disc).unwrap();
        assert_eq!(export.disc_size(), 11 * (2352 + 96));

        assert_round_trip(&CdImage::from_iso(sectors(0..19, 2048)).unwrap());
    }

    #[test]
    fn a_disc_with_99_tracks_round_trips() {
        let mut sheet = "FILE \"disc.bin\" BINARY\n".to_string();
        for number in 1..=99 {
            sheet += &format!(
                "  TRACK {number:02} AUDIO\n    INDEX 01 00:00:{:02}\n",
                (number - 1) % 75
            );
            if number == 75 {
                sheet += "FILE \"disc2.bin\" BINARY\n";
            }
        }
        let disc = cue_disc(&sheet, vec![sectors(0..75, 2352), sectors(75..101, 2352)]);
        assert_eq!(disc.track_count(), 99);
        assert_round_trip(&disc);
    }

    /// Verifies that the comparison finds a changed byte in the first and the last sector of each
    /// track and in a stored pregap.
    #[test]
    fn a_changed_byte_is_a_difference() {
        let disc = mixed_disc();
        for (lba, number) in [(0, 1), (4, 1), (7, 2), (10, 2), (14, 3), (15, 3), (22, 3)] {
            let track = disc.track(number).unwrap();
            let start = track.stored_offset(lba).unwrap();
            for offset in [start, start + usize::from(track.sector_size) - 1] {
                let mut changed = disc.clone();
                changed.data[offset] ^= 1;
                let expected = format!("the sector at LBA {lba} of track {number}");
                assert_eq!(disc.first_difference(&changed), Some(expected.clone()));
                assert_eq!(changed.first_difference(&disc), Some(expected));
            }
        }
        let mut changed = disc.clone();
        changed.data.pop();
        let expected = Some("the data of track 3 is incomplete".to_string());
        assert_eq!(disc.first_difference(&changed), expected);
        assert_eq!(changed.first_difference(&disc), expected);
    }

    #[test]
    fn changed_or_missing_subchannel_data_is_a_difference() {
        let disc = ccd_disc();
        for (offset, lba) in [(0, 0), (95, 0), (6 * 96 + 50, 6), (11 * 96 - 1, 10)] {
            let mut changed = disc.clone();
            changed.subchannel.as_mut().unwrap()[offset] ^= 0x80;
            assert_eq!(
                disc.first_difference(&changed),
                Some(format!("the subchannel data of the sector at LBA {lba}"))
            );
        }
        let mut changed = disc.clone();
        changed.subchannel.as_mut().unwrap().truncate(10 * 96);
        assert!(disc.first_difference(&changed).unwrap().contains("LBA 10"));
        changed.subchannel = None;
        for (left, right) in [(&disc, &changed), (&changed, &disc)] {
            let difference = left.first_difference(right).unwrap();
            assert_eq!(difference, "only one disc has subchannel data");
        }
    }

    #[test]
    fn a_changed_track_is_a_difference() {
        let disc = mixed_disc();
        let assert_difference = |change: fn(&mut Track), expected: &str| {
            let mut changed = disc.clone();
            change(&mut changed.tracks[1]);
            let difference = disc.first_difference(&changed).unwrap();
            assert_eq!(difference, format!("the {expected}"));
        };
        assert_difference(|track| track.number = 7, "number of track 2: 2 and 7");
        assert_difference(
            |track| track.track_type = TrackType::Data,
            "type of track 2: Audio and Data",
        );
        assert_difference(
            |track| track.sector_layout = SectorLayout::RawMode1,
            "sector layout of track 2: Audio and RawMode1",
        );
        assert_difference(
            |track| track.sector_size = 2048,
            "sector size of track 2: 2352 and 2048",
        );
        assert_difference(
            |track| track.pregap_lba = 6,
            "pregap LBA of track 2: 5 and 6",
        );
        assert_difference(|track| track.start_lba = 8, "start LBA of track 2: 7 and 8");
        assert_difference(
            |track| track.has_stored_pregap = true,
            "stored pregap of track 2: no and yes",
        );
        assert_difference(
            |track| track.sector_count = 5,
            "sector count of track 2: 4 and 5",
        );
        assert_difference(
            |track| track.postgap_sectors = 0,
            "postgap of track 2: 3 and 0",
        );

        let mut changed = disc.clone();
        changed.total_sectors += 1;
        assert_eq!(
            disc.first_difference(&changed).unwrap(),
            "the number of sectors: 23 and 24"
        );
        changed.tracks.pop();
        assert_eq!(
            disc.first_difference(&changed).unwrap(),
            "the number of tracks: 3 and 2"
        );
    }

    /// Returns the message of the refusal of a disc.
    fn refusal(disc: &CdImage) -> String {
        ChdExport::new(disc).unwrap_err().to_string()
    }

    /// Verifies the refusal of tracks past the end of a file and of a truncated file.
    #[test]
    fn missing_data_is_refused() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 00:00:04
FILE \"2.bin\" BINARY
  TRACK 03 AUDIO
    INDEX 00 00:00:00
    INDEX 01 00:00:02
";
        for (first, second, number) in [(3, 5, 2), (4, 5, 2), (6, 2, 3), (6, 1, 3), (6, 0, 3)] {
            let disc = cue_disc(
                sheet,
                vec![sectors(0..first, 2352), sectors(0..second, 2352)],
            );
            assert_eq!(
                refusal(&disc),
                format!("the data file lacks the data of track {number}")
            );
        }

        let mut disc = mixed_disc();
        disc.data.pop();
        assert_eq!(
            refusal(&disc),
            "the data file lacks the sector at LBA 22 of track 3"
        );
    }

    /// Verifies the refusal of a data file that ends inside a sector. The sector size of the last
    /// track of the file counts.
    #[test]
    fn an_incomplete_sector_is_refused() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 MODE1/2048
    INDEX 01 00:00:03
FILE \"2.bin\" BINARY
  TRACK 03 AUDIO
    INDEX 01 00:00:01
";
        let first = [sectors(0..3, 2352), sectors(3..6, 2048)].concat();
        let second = sectors(6..9, 2352);
        for (first_rest, second_rest, expected) in [
            (0, 0, None),
            (100, 0, Some((1, 100))),
            (0, 1, Some((2, 1))),
            (2047, 2351, Some((1, 2047))),
        ] {
            let mut files = vec![first.clone(), second.clone()];
            files[0].extend(vec![0x77; first_rest]);
            files[1].extend(vec![0x77; second_rest]);
            let disc = cue_disc(sheet, files);
            assert_eq!(disc.first_unreadable_sector(0), disc.total_sectors());
            let message = ChdExport::new(&disc).err().map(|error| error.to_string());
            let expected = expected.map(|(file, rest)| {
                format!("the data file {file} ends with an incomplete sector of {rest} bytes")
            });
            assert_eq!(message, expected);
        }
        let mut iso = sectors(0..18, 2048);
        iso[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
        iso.push(0);
        let disc = CdImage::from_iso(iso).unwrap();
        assert!(refusal(&disc).contains("incomplete sector of 1 bytes"));
    }

    /// Verifies the refusal of a track with PREGAP and INDEX 00 whose INDEX 01 lies at or behind the
    /// end of its file, or in an empty file.
    #[test]
    fn a_track_without_data_at_its_index_is_refused() {
        for (last_index, count, is_complete) in [(7, 8, true), (7, 7, false), (7, 6, false)] {
            let sheet = format!(
                "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 00 00:00:05
    INDEX 01 00:00:0{last_index}
"
            );
            let disc = cue_disc(&sheet, vec![sectors(0..count, 2352)]);
            assert_eq!(ChdExport::new(&disc).is_ok(), is_complete);
            if !is_complete {
                assert_eq!(refusal(&disc), "the data file lacks the data of track 2");
            }
        }
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 00 00:00:05
FILE \"2.bin\" BINARY
    INDEX 01 00:00:00
";
        let disc = cue_disc(sheet, vec![sectors(0..8, 2352), Vec::new()]);
        assert_eq!(refusal(&disc), "the data file lacks the data of track 2");
        let disc = cue_disc(sheet, vec![sectors(0..8, 2352), sectors(8..9, 2352)]);
        assert_round_trip(&disc);
    }

    /// Verifies the refusal of a file that ends at the INDEX 00 of a pregap whose INDEX 01 lies in
    /// the next file.
    #[test]
    fn a_split_pregap_without_data_in_its_first_file_is_refused() {
        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"2.bin\" BINARY
  TRACK 02 AUDIO
    INDEX 00 00:00:00
FILE \"3.bin\" BINARY
    INDEX 01 00:00:00
";
        let files = |count: usize| {
            vec![
                sectors(0..5, 2352),
                sectors(5..5 + count, 2352),
                sectors(9..12, 2352),
            ]
        };
        let disc = cue_disc(sheet, files(0));
        assert_eq!(disc.track_count(), 2);
        assert_eq!(
            refusal(&disc),
            "the data file 2 lacks the pregap of track 2"
        );
        assert_round_trip(&cue_disc(sheet, files(1)));

        let sheet = "FILE \"1.bin\" BINARY
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 00 00:00:05
FILE \"2.bin\" BINARY
    INDEX 01 00:00:00
";
        for (count, is_complete) in [(5, false), (6, true)] {
            let disc = cue_disc(sheet, vec![sectors(0..count, 2352), sectors(9..12, 2352)]);
            assert_eq!(ChdExport::new(&disc).is_ok(), is_complete);
        }
    }

    #[test]
    fn several_sessions_are_refused() {
        for (remark, is_accepted) in [
            ("REM SESSION 01", true),
            ("REM SESSION", true),
            ("REM SESSIONS 02", true),
            ("REM SESSION 02", false),
            ("rem session 3", false),
        ] {
            let sheet = format!(
                "FILE \"disc.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n{remark}\n  \
                 TRACK 02 AUDIO\n    INDEX 01 00:00:04\n"
            );
            let disc = cue_disc(&sheet, vec![sectors(0..8, 2352)]);
            assert_eq!(ChdExport::new(&disc).is_ok(), is_accepted, "{remark}");
            if !is_accepted {
                assert!(refusal(&disc).contains("sessions"));
            }
        }
    }

    /// Verifies the refusal of track numbers, sizes and subchannel data that have no place in a CHD
    /// file.
    #[test]
    fn discs_without_a_lossless_chd_file_are_refused() {
        let sheet = "FILE \"disc.bin\" BINARY\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n";
        assert!(refusal(&cue_disc(sheet, vec![sectors(0..4, 2352)])).contains("track number 2"));

        let mut large = mixed_disc();
        large.tracks.truncate(1);
        large.tracks[0].sector_count = MAXIMUM_DISC_FRAMES;
        large.total_sectors = MAXIMUM_DISC_FRAMES;
        assert!(check_size(&large).is_ok());
        large.tracks[0].sector_count += 1;
        let message = check_size(&large).unwrap_err().to_string();
        assert!(message.contains("450001 sectors") && message.contains("100 minutes"));

        let mut disc = ccd_disc();
        disc.subchannel = Some(vec![0; 11 * 96]);
        assert!(refusal(&disc).contains("no valid position"));

        let mut disc = mixed_disc();
        let mut subchannel = subchannel_data(23);
        for lba in [5, 6, 11, 12, 13] {
            subchannel[lba * 96..][..96].fill(0);
        }
        disc.subchannel = Some(subchannel);
        assert_round_trip(&disc);
        disc.subchannel.as_mut().unwrap()[12 * 96 + 95] = 1;
        assert!(refusal(&disc).contains("LBA 12 of track 2"));
    }
}
