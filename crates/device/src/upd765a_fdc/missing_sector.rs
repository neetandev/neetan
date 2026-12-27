//! Result status of a READ, WRITE or SCAN whose sector the track does not have.

use super::{ST1_MISSING_ADDRESS_MARK, ST1_NO_DATA, ST2_BAD_CYLINDER, ST2_WRONG_CYLINDER};
use crate::floppy::d88::{D88Sector, SectorDefect};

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

#[cfg(test)]
mod tests {
    use super::*;

    /// Wanted sector of the searches.
    const TARGET: SectorIdentifier = (2, 0, 9, 1);

    #[test]
    fn status_follows_the_passed_ids() {
        const WRONG: u8 = ST2_WRONG_CYLINDER;
        const BAD: u8 = ST2_WRONG_CYLINDER | ST2_BAD_CYLINDER;

        for (identifiers, expected) in [
            (vec![], (ST1_MISSING_ADDRESS_MARK, 0)),
            (vec![((2, 0, 1, 1), true)], (ST1_NO_DATA, 0)),
            (vec![((2, 1, 9, 1), true)], (ST1_NO_DATA, 0)),
            (vec![((2, 0, 9, 2), true)], (ST1_NO_DATA, 0)),
            (vec![((5, 0, 9, 1), true)], (ST1_NO_DATA, WRONG)),
            (vec![((0xFF, 0, 9, 1), true)], (ST1_NO_DATA, BAD)),
            (
                vec![((2, 0, 1, 1), true), ((5, 0, 2, 1), true)],
                (ST1_NO_DATA, WRONG),
            ),
            (vec![((2, 0, 1, 1), false)], (ST1_MISSING_ADDRESS_MARK, 0)),
            (
                vec![((2, 0, 1, 1), false), ((2, 0, 2, 1), true)],
                (ST1_NO_DATA, 0),
            ),
            (
                vec![((2, 0, 1, 1), true), (TARGET, false)],
                (ST1_MISSING_ADDRESS_MARK, 0),
            ),
        ] {
            let status = search_status(identifiers.iter().copied(), TARGET);
            assert_eq!(status, expected, "{identifiers:?}");
        }
    }
}
