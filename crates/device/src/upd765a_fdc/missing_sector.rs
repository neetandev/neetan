//! Result status of a READ, WRITE or SCAN whose sector the track does not have.

use super::{
    ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST2_BAD_CYLINDER, ST2_WRONG_CYLINDER, Upd765aFdc,
};
use crate::floppy::{
    FloppyImage,
    d88::{D88Sector, SectorDefect},
};

/// C, H, R and N of an ID field.
pub type SectorIdentifier = (u8, u8, u8, u8);

/// Cylinder number that marks a bad track.
const BAD_TRACK_CYLINDER: u8 = 0xFF;

/// Returns the ID field of a sector.
pub(super) fn sector_identifier(sector: &D88Sector) -> SectorIdentifier {
    (
        sector.cylinder,
        sector.head,
        sector.record,
        sector.size_code,
    )
}

/// Returns whether the controller finds the ID address mark of a sector.
pub(super) fn identifier_readable(sector: &D88Sector) -> bool {
    sector.defect() != SectorDefect::NoIdAddressMark
}

/// Returns ST1 and ST2 of a search that passed `identifiers` without a match
/// for `target`. Each ID comes with whether its address mark is readable. No
/// readable ID, or an unreadable one of the target, gives Missing Address Mark.
/// Any other search gives No Data, and ST2 marks the IDs of other cylinders.
pub(super) fn search_status(
    identifiers: impl IntoIterator<Item = (SectorIdentifier, bool)>,
    target: SectorIdentifier,
) -> (u8, u8) {
    let mut identifier_seen = false;
    let mut st2 = 0;
    for (identifier, readable) in identifiers {
        if !readable {
            if identifier == target {
                return (ST1_MISSING_ADDRESS_MARK, 0);
            }
            continue;
        }
        identifier_seen = true;
        if identifier.0 != target.0 {
            st2 |= ST2_WRONG_CYLINDER;
            if identifier.0 == BAD_TRACK_CYLINDER {
                st2 |= ST2_BAD_CYLINDER;
            }
        }
    }
    if identifier_seen {
        (ST1_NO_DATA, st2)
    } else {
        (ST1_MISSING_ADDRESS_MARK, 0)
    }
}

/// Returns ST1 and ST2 of a search for `target` on a track that does not have
/// it. The controller reads only the IDs in the recording mode of the command.
pub fn missing_sector_status(
    image: &FloppyImage,
    track_index: usize,
    mfm: bool,
    target: SectorIdentifier,
) -> (u8, u8) {
    let identifiers = (0..image.sector_count(track_index))
        .filter_map(|slot| image.sector_at_index(track_index, slot))
        .filter(|sector| sector.recorded_in_mfm() == mfm)
        .map(|sector| (sector_identifier(sector), identifier_readable(sector)));
    search_status(identifiers, target)
}

impl Upd765aFdc {
    /// Returns ST1 and ST2 of the active command when the track under the
    /// selected head of `image` does not have the sector C/H/R/N. A drive
    /// without a disk gives Missing Address Mark.
    pub fn missing_sector_status(&self, image: Option<&FloppyImage>) -> (u8, u8) {
        let Some(image) = image else {
            return (ST1_MISSING_ADDRESS_MARK, 0);
        };
        let state = &self.state;
        missing_sector_status(
            image,
            self.current_track_index(),
            state.mf,
            (state.c, state.h, state.r, state.n),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::floppy::d88::{
        D88_SINGLE_DENSITY_FLAG, D88_STATUS_NO_ID_ADDRESS_MARK, D88Disk, D88MediaType,
    };

    /// Wanted sector of the searches.
    const TARGET: SectorIdentifier = (2, 0, 9, 1);

    /// Returns a disk with a track 4 of the given IDs, recording flags and
    /// status bytes.
    fn disk(sectors: &[(SectorIdentifier, u8, u8)]) -> FloppyImage {
        let track = sectors
            .iter()
            .map(
                |&((cylinder, head, record, size_code), mfm_flag, status)| D88Sector {
                    cylinder,
                    head,
                    record,
                    size_code,
                    sector_count: sectors.len() as u16,
                    mfm_flag,
                    deleted: 0x00,
                    status,
                    reserved: [0; 5],
                    data: vec![0; 256],
                    source_offset: None,
                },
            )
            .collect();
        let mut tracks = vec![None; 4];
        tracks.push(Some(track));
        FloppyImage::from_d88(D88Disk::from_tracks(
            String::new(),
            false,
            D88MediaType::Disk2D,
            tracks,
        ))
    }

    #[test]
    fn status_follows_the_ids_of_the_track() {
        const FM: u8 = D88_SINGLE_DENSITY_FLAG;
        const NO_MARK: u8 = D88_STATUS_NO_ID_ADDRESS_MARK;
        const WRONG: u8 = ST2_WRONG_CYLINDER;
        const BAD: u8 = ST2_WRONG_CYLINDER | ST2_BAD_CYLINDER;

        for (sectors, expected) in [
            (vec![], (ST1_MISSING_ADDRESS_MARK, 0)),
            (vec![((2, 0, 1, 1), 0, 0)], (ST1_NO_DATA, 0)),
            (vec![((2, 1, 9, 1), 0, 0)], (ST1_NO_DATA, 0)),
            (vec![((2, 0, 9, 2), 0, 0)], (ST1_NO_DATA, 0)),
            (vec![((5, 0, 9, 1), 0, 0)], (ST1_NO_DATA, WRONG)),
            (vec![((0xFF, 0, 9, 1), 0, 0)], (ST1_NO_DATA, BAD)),
            (
                vec![((2, 0, 1, 1), 0, 0), ((5, 0, 2, 1), 0, 0)],
                (ST1_NO_DATA, WRONG),
            ),
            (vec![((2, 0, 1, 1), FM, 0)], (ST1_MISSING_ADDRESS_MARK, 0)),
            (
                vec![(TARGET, FM, 0), ((2, 0, 1, 1), 0, 0)],
                (ST1_NO_DATA, 0),
            ),
            (
                vec![((2, 0, 1, 1), 0, 0), ((5, 0, 2, 1), FM, 0)],
                (ST1_NO_DATA, 0),
            ),
            (
                vec![((2, 0, 1, 1), FM, 0), ((2, 0, 2, 1), 0, NO_MARK)],
                (ST1_MISSING_ADDRESS_MARK, 0),
            ),
            (
                vec![((2, 0, 1, 1), 0, NO_MARK)],
                (ST1_MISSING_ADDRESS_MARK, 0),
            ),
            (
                vec![((2, 0, 1, 1), 0, NO_MARK), ((2, 0, 2, 1), 0, 0)],
                (ST1_NO_DATA, 0),
            ),
            (
                vec![((2, 0, 1, 1), 0, 0), (TARGET, 0, NO_MARK)],
                (ST1_MISSING_ADDRESS_MARK, 0),
            ),
        ] {
            let image = disk(&sectors);
            let status = missing_sector_status(&image, 4, true, TARGET);
            assert_eq!(status, expected, "{sectors:?}");
        }
    }
}
