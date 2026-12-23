//! Tracks whose control file states their places on the disc and in the data file.
//!
//! The stored sectors of a track and its pregap follow each other in the data file. The raw
//! subcode of a sector can follow the sector. [`DiscLayout::extract`] keeps the sectors of the
//! disc without their subcode, one track after the other, and returns the subchannel data. The
//! indices of the sheet count these sectors.
//!
//! The standard pregap of the first track lies before LBA 0 and is no part of the disc. The
//! sectors between two sessions have no data and are the postgap of the track before them.

use super::{
    CdError, FRAMES_PER_SECOND, SECTOR_SIZE_COOKED,
    sheet::{
        DataFile, DiscSheet, IndexPosition, MAX_LEAD_OUT, SectorLayout, SheetTrack, session_defect,
    },
    subchannel::{SUBCHANNEL_BYTES_PER_SECTOR, deinterleave, holds_any_position},
};

/// The first possible LBA of the pregap of the first track, 2 seconds before LBA 0.
pub(super) const FIRST_PREGAP_LBA: i64 = -2 * FRAMES_PER_SECOND as i64;

/// A track with its place on the disc and in the data file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrackExtent {
    pub(super) number: u8,
    /// Number of the session in the order of the control file.
    pub(super) session: u32,
    pub(super) sector_layout: SectorLayout,
    /// Whether 96 bytes of raw subcode follow each stored sector.
    pub(super) has_subcode: bool,
    /// Start of the pregap, or same as `start_lba` for a track without a pregap.
    pub(super) pregap_lba: i64,
    /// Start of the track.
    pub(super) start_lba: i64,
    /// Number of sectors from the start of the track.
    pub(super) sector_count: u64,
    /// Whether the data file holds the pregap.
    pub(super) has_stored_pregap: bool,
    /// Byte offset of the first stored sector in the data file.
    pub(super) file_offset: u64,
}

impl TrackExtent {
    /// Returns the number of stored bytes per sector with the subcode.
    fn stored_sector_size(&self) -> u64 {
        stored_sector_size(self.sector_layout, self.has_subcode)
    }
}

/// Returns the number of stored bytes of a sector with its optional subcode.
pub(super) fn stored_sector_size(sector_layout: SectorLayout, has_subcode: bool) -> u64 {
    let subcode_size = if has_subcode {
        SUBCHANNEL_BYTES_PER_SECTOR as u64
    } else {
        0
    };
    u64::from(sector_layout.sector_size()) + subcode_size
}

/// The stored sectors of a track that belong to the disc.
#[derive(Debug)]
struct Stretch {
    file_offset: u64,
    first_lba: u32,
    sector_count: u32,
    sector_layout: SectorLayout,
    has_subcode: bool,
}

/// The layout of a disc whose data file holds the tracks at the given places.
#[derive(Debug)]
pub(super) struct DiscLayout {
    /// The track list. Its indices count the extracted sectors.
    pub(super) sheet: DiscSheet,
    /// Descriptions of the bytes of the data file that belong to no track.
    pub(super) unused_data: Vec<String>,
    stretches: Vec<Stretch>,
}

impl DiscLayout {
    /// Checks the places of the tracks against each other and lays out the disc. `data_length` is
    /// the length of the data file, which can lack the end of the disc.
    pub(super) fn new(
        extents: &[TrackExtent],
        session_count: u32,
        data_length: u64,
    ) -> Result<Self, CdError> {
        let largest_lba = (data_length / u64::from(SECTOR_SIZE_COOKED)).max(MAX_LEAD_OUT.into());
        let mut tracks: Vec<SheetTrack> = Vec::with_capacity(extents.len());
        let mut stretches = Vec::with_capacity(extents.len());
        let mut unused_data = Vec::new();
        let mut previous: Option<&TrackExtent> = None;
        let mut next_lba = 0;
        let mut next_offset = 0;
        let mut next_sector = 0;
        let mut extracted_length = 0;
        for extent in extents {
            let number = extent.number;
            let gap_sectors = check_position(extent, previous, next_lba)?;
            if let Some(track) = tracks.last_mut() {
                track.postgap_sectors = gap_sectors;
            }

            let stored_pregap = if extent.has_stored_pregap {
                (extent.start_lba - extent.pregap_lba) as u64
            } else {
                0
            };
            let stored_sector_size = extent.stored_sector_size();
            let end_offset = stored_pregap
                .checked_add(extent.sector_count)
                .and_then(|sectors| sectors.checked_mul(stored_sector_size))
                .and_then(|length| length.checked_add(extent.file_offset));
            let end_lba = u32::try_from(extent.sector_count)
                .ok()
                .and_then(|sectors| u32::try_from(extent.start_lba).ok()?.checked_add(sectors))
                .filter(|&end| u64::from(end) <= largest_lba);
            let (Some(end_offset), Some(end_lba)) = (end_offset, end_lba) else {
                return Err(CdError::ParseError(format!(
                    "track {number} ends beyond the end of the largest disc"
                )));
            };
            if extent.file_offset < next_offset {
                return Err(CdError::ParseError(format!(
                    "track {number} begins at the offset {} of the data file, but the data of the \
                     track before it ends at the offset {next_offset}",
                    extent.file_offset
                )));
            }
            if extent.file_offset > next_offset {
                unused_data.push(format!(
                    "The {} bytes in front of track {number} in the data file belong to no track",
                    extent.file_offset - next_offset
                ));
            }

            let disc_pregap_lba = extent.pregap_lba.max(0);
            let pregap_sectors = (extent.start_lba - disc_pregap_lba) as u32;
            let first_lba = if extent.has_stored_pregap {
                disc_pregap_lba as u32
            } else {
                extent.start_lba as u32
            };
            let skipped_sectors = if extent.has_stored_pregap {
                (disc_pregap_lba - extent.pregap_lba) as u64
            } else {
                0
            };
            let stretch = Stretch {
                file_offset: extent.file_offset + skipped_sectors * stored_sector_size,
                first_lba,
                sector_count: end_lba - first_lba,
                sector_layout: extent.sector_layout,
                has_subcode: extent.has_subcode,
            };

            let position = |sector| IndexPosition {
                file_index: 0,
                sector,
            };
            let has_stored_pregap = extent.has_stored_pregap && pregap_sectors > 0;
            tracks.push(SheetTrack {
                number,
                sector_layout: extent.sector_layout,
                index00: has_stored_pregap.then_some(position(next_sector)),
                index01: position(next_sector + (extent.start_lba as u32 - first_lba)),
                pregap_sectors: if has_stored_pregap { 0 } else { pregap_sectors },
                postgap_sectors: 0,
            });
            next_sector += stretch.sector_count;
            extracted_length +=
                u64::from(stretch.sector_count) * u64::from(extent.sector_layout.sector_size());
            next_lba = i64::from(end_lba);
            next_offset = end_offset;
            previous = Some(extent);
            stretches.push(stretch);
        }
        if data_length > next_offset {
            unused_data.push(format!(
                "The last {} bytes of the data file belong to no track",
                data_length - next_offset
            ));
        }
        Ok(Self {
            sheet: DiscSheet {
                files: vec![DataFile::raw("image")],
                tracks,
                declared_length: Some(extracted_length),
                defect: session_defect(session_count),
            },
            unused_data,
            stretches,
        })
    }

    /// Reduces the content of the data file to the sectors of the disc and returns the subchannel
    /// data in the layout of a SUB file. The subchannel data ends with the last sector that the data
    /// file holds. Returns `None` when no sector has a valid position in the Q channel.
    pub(super) fn extract(&self, data: &mut Vec<u8>) -> Option<Vec<u8>> {
        let present_sectors: Vec<u32> = self
            .stretches
            .iter()
            .map(|stretch| {
                let size = stored_sector_size(stretch.sector_layout, stretch.has_subcode);
                let present = (data.len() as u64).saturating_sub(stretch.file_offset) / size;
                present.min(u64::from(stretch.sector_count)) as u32
            })
            .collect();
        let stretches = || self.stretches.iter().zip(present_sectors.iter().copied());

        let has_subcode = self.stretches.iter().any(|stretch| stretch.has_subcode);
        let subchannel_sectors = stretches()
            .filter(|&(_, present)| has_subcode && present > 0)
            .map(|(stretch, present)| stretch.first_lba + present)
            .max()
            .unwrap_or(0);
        let mut subchannel = vec![0; subchannel_sectors as usize * SUBCHANNEL_BYTES_PER_SECTOR];
        let subchannel_blocks = subchannel.as_chunks_mut::<SUBCHANNEL_BYTES_PER_SECTOR>().0;

        let mut target = 0;
        for (stretch, present) in stretches().filter(|&(_, present)| present > 0) {
            let sector_size = usize::from(stretch.sector_layout.sector_size());
            let mut source = stretch.file_offset as usize;
            if !stretch.has_subcode {
                let length = present as usize * sector_size;
                data.copy_within(source..source + length, target);
                target += length;
                continue;
            }
            let blocks = &mut subchannel_blocks[stretch.first_lba as usize..][..present as usize];
            for block in blocks {
                let subcode_start = source + sector_size;
                if let Some(raw_subcode) = data[subcode_start..].first_chunk() {
                    *block = deinterleave(raw_subcode);
                }
                data.copy_within(source..subcode_start, target);
                target += sector_size;
                source = subcode_start + SUBCHANNEL_BYTES_PER_SECTOR;
            }
        }
        data.truncate(target);
        holds_any_position(&subchannel).then_some(subchannel)
    }
}

/// Checks that a track begins at the end of the track before it or at the start of a new session.
/// `end_lba` is the end of the track before it. Returns the number of sectors between both.
fn check_position(
    extent: &TrackExtent,
    previous: Option<&TrackExtent>,
    end_lba: i64,
) -> Result<u32, CdError> {
    let number = extent.number;
    let pregap_lba = extent.pregap_lba;
    let fail = |message: String| Err(CdError::ParseError(message));
    if extent.sector_count == 0 {
        return fail(format!("track {number} has no sectors"));
    }
    if extent.start_lba < pregap_lba.max(0) {
        return fail(format!(
            "track {number} with the pregap at LBA {pregap_lba} begins at LBA {}",
            extent.start_lba
        ));
    }
    let Some(previous) = previous else {
        if !(FIRST_PREGAP_LBA..=0).contains(&pregap_lba) {
            return fail(format!(
                "the first track of the disc begins at LBA {pregap_lba}"
            ));
        }
        return Ok(0);
    };
    let is_new_session = extent.session != previous.session;
    if pregap_lba < end_lba || (pregap_lba > end_lba && !is_new_session) {
        return fail(format!(
            "track {number} begins at LBA {pregap_lba}, but the track before it ends at LBA \
             {end_lba}"
        ));
    }
    u32::try_from(pregap_lba - end_lba).or_else(|_| {
        fail(format!(
            "track {number} begins at LBA {pregap_lba} beyond the end of the largest disc"
        ))
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::{
        super::{
            CdImage, ChdExport,
            subchannel::{interleave, sub_q_crc},
            tests::{assert_layout, assert_raw_sectors},
        },
        *,
    };

    /// Returns subchannel data whose Q channel holds the position of the sector `number`.
    pub(in super::super) fn subchannel_block(number: u8) -> [u8; SUBCHANNEL_BYTES_PER_SECTOR] {
        let mut block = [0; SUBCHANNEL_BYTES_PER_SECTOR];
        block[12..22].copy_from_slice(&[0x01, 0x01, 0x01, 0, 0, number, 0, 0, 0x02, number]);
        let crc = sub_q_crc(&block[12..22]);
        block[22..24].copy_from_slice(&crc);
        block[95] = 0x99;
        block
    }

    /// Builds stored sectors. Each byte of a sector holds its number, and the subcode of the number
    /// follows it on request.
    pub(in super::super) fn stored_sectors(
        numbers: std::ops::Range<u8>,
        sector_layout: SectorLayout,
        has_subcode: bool,
    ) -> Vec<u8> {
        numbers
            .flat_map(|number| {
                let mut sector = vec![number; sector_layout.sector_size().into()];
                if has_subcode {
                    sector.extend(interleave(&subchannel_block(number)));
                }
                sector
            })
            .collect()
    }

    /// Returns an audio track without a pregap.
    fn audio_track(number: u8, start_lba: i64, sector_count: u64, file_offset: u64) -> TrackExtent {
        TrackExtent {
            number,
            session: 1,
            sector_layout: SectorLayout::Audio,
            has_subcode: false,
            pregap_lba: start_lba,
            start_lba,
            sector_count,
            has_stored_pregap: false,
            file_offset,
        }
    }

    /// Builds the image of a disc.
    fn build(extents: &[TrackExtent], data: Vec<u8>) -> Result<CdImage, CdError> {
        let session_count = extents.last().map_or(1, |extent| extent.session);
        let layout = DiscLayout::new(extents, session_count, data.len() as u64)?;
        CdImage::from_layout(layout, data)
    }

    /// Returns the message of the error of a disc.
    fn error_message(extents: &[TrackExtent], data_length: u64) -> String {
        DiscLayout::new(extents, 1, data_length)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn pregaps_and_subcode_have_their_places() {
        let audio = SectorLayout::Audio;
        let extents = [
            TrackExtent {
                pregap_lba: -150,
                ..audio_track(1, 0, 2, 0)
            },
            TrackExtent {
                pregap_lba: 2,
                has_subcode: true,
                ..audio_track(2, 4, 3, 2 * 2352)
            },
            TrackExtent {
                pregap_lba: 7,
                has_subcode: true,
                has_stored_pregap: true,
                ..audio_track(3, 8, 2, 2 * 2352 + 3 * 2448)
            },
            audio_track(4, 10, 1, 2 * 2352 + 6 * 2448),
        ];
        let data = [
            stored_sectors(1..3, audio, false),
            stored_sectors(3..9, audio, true),
            stored_sectors(9..10, audio, false),
        ]
        .concat();
        let image = build(&extents, data.clone()).unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 2, false),
                (2, 2, 4, 3, false),
                (3, 7, 8, 2, true),
                (4, 10, 10, 1, false),
            ],
        );
        let numbers = [1, 2, 0, 0, 3, 4, 5, 6, 7, 8, 9];
        assert_raw_sectors(&image, &numbers);
        for (lba, number) in (0..).zip(numbers) {
            let expected = if (3..9).contains(&number) {
                subchannel_block(number)
            } else {
                [0; 96]
            };
            let subchannel = image.subchannel.as_ref().unwrap();
            assert_eq!(subchannel[lba * 96..][..96], expected, "LBA {lba}");
        }
        assert_eq!(image.unused_data(), [""; 0]);
        ChdExport::new(&image).unwrap();

        // The end of the data file is missing.
        let mut data = data;
        data.truncate(2 * 2352 + 4 * 2448 + 2400);
        let image = build(&extents, data).unwrap();
        assert_eq!(image.total_sectors(), 11);
        assert_eq!(image.first_unreadable_sector(0), 8);
        assert_eq!(image.read_subchannel_q(7).unwrap()[5], 6);
        assert_eq!(image.read_subchannel_q(8), None);
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("lacks the sector at LBA 8"), "{message}");
    }

    /// Verifies that the 2 seconds before LBA 0 are no part of the disc, and that the rest of a
    /// longer pregap is.
    #[test]
    fn the_first_pregap_begins_before_the_disc() {
        let numbers = |length: u8| stored_sectors(0..length, SectorLayout::Audio, false);
        let stored = |start_lba| TrackExtent {
            pregap_lba: -150,
            has_stored_pregap: true,
            ..audio_track(1, start_lba, 3, 0)
        };
        let image = build(&[stored(0)], numbers(153)).unwrap();
        assert_layout(&image, &[(1, 0, 0, 3, false)]);
        assert_raw_sectors(&image, &[150, 151, 152]);
        assert_eq!(image.unused_data(), [""; 0]);

        let image = build(&[stored(2)], numbers(155)).unwrap();
        assert_layout(&image, &[(1, 0, 2, 3, true)]);
        assert_raw_sectors(&image, &[150, 151, 152, 153, 154]);

        let missing = TrackExtent {
            has_stored_pregap: false,
            ..stored(2)
        };
        let image = build(&[missing], numbers(3)).unwrap();
        assert_layout(&image, &[(1, 0, 2, 3, false)]);
        assert_raw_sectors(&image, &[0, 0, 0, 1, 2]);
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("track 1 begins at LBA 2"), "{message}");
    }

    /// Verifies the gap between two sessions and the refusal of the conversion.
    #[test]
    fn sessions_keep_their_positions() {
        let second = TrackExtent {
            session: 2,
            pregap_lba: 5,
            ..audio_track(2, 6, 2, 2 * 2352)
        };
        let data = stored_sectors(1..5, SectorLayout::Audio, false);
        let image = build(&[audio_track(1, 0, 2, 0), second], data).unwrap();
        assert_layout(&image, &[(1, 0, 0, 2, false), (2, 5, 6, 2, false)]);
        assert_raw_sectors(&image, &[1, 2, 0, 0, 0, 0, 3, 4]);
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("2 sessions"), "{message}");
    }

    #[test]
    fn bytes_of_no_track_are_described() {
        let sectors = |numbers| stored_sectors(numbers, SectorLayout::Audio, false);
        let data = [vec![0xEE; 5], sectors(1..2), vec![0xEE; 7], sectors(2..4)].concat();
        let extents = [audio_track(1, 0, 1, 5), audio_track(2, 1, 1, 2364)];
        let image = build(&extents, data).unwrap();
        assert_raw_sectors(&image, &[1, 2]);
        assert_eq!(
            image.unused_data(),
            [
                "The 5 bytes in front of track 1 in the data file belong to no track",
                "The 7 bytes in front of track 2 in the data file belong to no track",
                "The last 2352 bytes of the data file belong to no track",
            ]
        );
    }

    #[test]
    fn impossible_places_are_refused() {
        let first = audio_track(1, 0, 2, 0);
        let second = audio_track(2, 2, 2, 2 * 2352);
        let largest = i64::from(MAX_LEAD_OUT);
        let cases = [
            (audio_track(2, 2, 0, 4704), "track 2 has no sectors"),
            (audio_track(2, 1, 2, 4704), "track before it ends at LBA 2"),
            (audio_track(2, 3, 2, 4704), "track before it ends at LBA 2"),
            (audio_track(2, 2, 2, 4703), "ends at the offset 4704"),
            (audio_track(2, 2, u64::MAX, 4704), "largest disc"),
            (audio_track(2, 2, 2, u64::MAX - 9), "largest disc"),
            (audio_track(2, 2, largest as u64 - 1, 4704), "largest disc"),
            (
                TrackExtent {
                    session: 2,
                    ..audio_track(2, 1 << 40, 1, 4704)
                },
                "largest disc",
            ),
            (
                TrackExtent {
                    pregap_lba: 3,
                    ..second.clone()
                },
                "with the pregap at LBA 3 begins at LBA 2",
            ),
        ];
        for (extent, expected) in cases {
            let message = error_message(&[first.clone(), extent], 4 * 2352);
            assert!(message.contains(expected), "{message}");
        }
        for pregap_lba in [-151, 1] {
            let extent = TrackExtent {
                pregap_lba,
                ..audio_track(1, 1, 2, 0)
            };
            let message = error_message(&[extent], 4 * 2352);
            let expected = format!("begins at LBA {pregap_lba}");
            assert!(message.contains(&expected), "{message}");
        }
        DiscLayout::new(&[first, second], 1, 0).unwrap();
        DiscLayout::new(&[audio_track(1, 0, largest as u64, 0)], 1, 0).unwrap();
    }
}
