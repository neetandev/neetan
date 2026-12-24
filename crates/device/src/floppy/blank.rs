//! Blank floppy disk images: the bytes of an empty disk of one type in one container.

use super::{
    FddType, FloppyGeometry,
    d88::{D88Disk, D88Sector},
    fdi,
};

/// The container of a blank floppy disk image.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum FloppyContainer {
    /// The D88 container with a track table.
    D88,
    /// The Anex86 FDI geometry header followed by the sectors.
    Fdi,
    /// The headerless sectors.
    Raw,
}

/// Returns the bytes of a zero-filled floppy disk of `fdd_type` in `container`, or `None` for a
/// one-sided type in the FDI container.
pub fn blank_floppy_image_bytes(fdd_type: FddType, container: FloppyContainer) -> Option<Vec<u8>> {
    let geometry = fdd_type.geometry();
    let sector_size = usize::from(geometry.sector_size);
    let sectors_per_track = usize::from(geometry.sectors_per_track);
    let track_count = usize::from(geometry.cylinders) * usize::from(geometry.heads);
    let data_size = track_count * sectors_per_track * sector_size;

    match container {
        FloppyContainer::Raw => Some(vec![0u8; data_size]),
        FloppyContainer::Fdi => {
            let mut bytes = fdi::header(fdi::media_code(fdd_type)?, &geometry);
            bytes.resize(bytes.len() + data_size, 0);
            Some(bytes)
        }
        FloppyContainer::D88 => {
            let track_sectors = (0..geometry.cylinders * 2)
                .map(|track_index| {
                    let cylinder = (track_index / 2) as u8;
                    let head = (track_index % 2) as u8;
                    (head < geometry.heads).then(|| blank_track(&geometry, cylinder, head))
                })
                .collect();
            let media_type = fdd_type.media_type();
            let disk = D88Disk::from_tracks(String::new(), false, media_type, track_sectors);
            Some(disk.to_bytes())
        }
    }
}

/// Returns the zero-filled MFM sectors of the track at `cylinder` and `head` of a disk of
/// `geometry`.
fn blank_track(geometry: &FloppyGeometry, cylinder: u8, head: u8) -> Vec<D88Sector> {
    (1..=geometry.sectors_per_track)
        .map(|record| D88Sector {
            cylinder,
            head,
            record,
            size_code: geometry.size_code(),
            sector_count: u16::from(geometry.sectors_per_track),
            mfm_flag: 0x00,
            deleted: 0x00,
            status: 0x00,
            reserved: [0u8; 5],
            data: vec![0u8; usize::from(geometry.sector_size)],
            source_offset: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::floppy::load_floppy_image;

    /// Returns the file names that parse a raw blank image of `fdd_type`.
    fn raw_names(fdd_type: FddType) -> &'static [&'static str] {
        match fdd_type {
            FddType::Hd2 => &["blank.xdf", "blank.img"],
            FddType::Hc2 | FddType::Hd2Fmt144 | FddType::D2Fmt360 => &["blank.img"],
            FddType::Dd2Fmt720 => &["blank.dsk", "blank.img"],
            FddType::Hd2Fmt256
            | FddType::Dd2
            | FddType::Dd2Fmt512
            | FddType::D2
            | FddType::Dd1
            | FddType::D1 => &[],
        }
    }

    /// Verifies that every blank image parses back with the geometry and the media type of its
    /// type.
    #[test]
    fn every_blank_image_parses_with_its_geometry() {
        for fdd_type in FddType::ALL {
            let mut files = vec![("blank.d88", FloppyContainer::D88)];
            if fdd_type.geometry().heads == 2 {
                files.push(("blank.fdi", FloppyContainer::Fdi));
            }
            files.extend(
                raw_names(fdd_type)
                    .iter()
                    .map(|&name| (name, FloppyContainer::Raw)),
            );
            for (name, container) in files {
                let bytes = blank_floppy_image_bytes(fdd_type, container).unwrap();
                let image = load_floppy_image(Path::new(name), &bytes)
                    .unwrap_or_else(|error| panic!("{fdd_type:?} {name}: {error}"));
                assert_eq!(
                    image.physical_geometry(),
                    Some(fdd_type.geometry()),
                    "{fdd_type:?} {name}"
                );
                assert_eq!(
                    image.media_type,
                    fdd_type.media_type(),
                    "{fdd_type:?} {name}"
                );
            }
        }
    }

    /// Verifies that every track of every blank D88 image holds the sectors of its cylinder and
    /// head with the MFM flag, and that side 1 of a one-sided disk is empty.
    #[test]
    fn every_blank_d88_track_holds_its_sectors() {
        for fdd_type in FddType::ALL {
            let geometry = fdd_type.geometry();
            let bytes = blank_floppy_image_bytes(fdd_type, FloppyContainer::D88).unwrap();
            let image = load_floppy_image(Path::new("blank.d88"), &bytes).unwrap();
            for cylinder in 0..geometry.cylinders as u8 {
                for head in 0..2 {
                    let track_index = usize::from(cylinder) * 2 + usize::from(head);
                    let sector_count = if head < geometry.heads {
                        usize::from(geometry.sectors_per_track)
                    } else {
                        0
                    };
                    assert_eq!(
                        image.sector_count(track_index),
                        sector_count,
                        "{fdd_type:?} {track_index}"
                    );
                    for index in 0..sector_count {
                        let sector = image.sector_at_index(track_index, index).unwrap();
                        assert_eq!(
                            (sector.cylinder, sector.head, sector.record),
                            (cylinder, head, index as u8 + 1),
                            "{fdd_type:?}"
                        );
                        assert_eq!(sector.mfm_flag, 0x00, "{fdd_type:?}");
                    }
                }
            }
        }
    }

    /// Verifies that a one-sided type has no FDI image.
    #[test]
    fn one_sided_types_have_no_fdi_image() {
        for fdd_type in [FddType::Dd1, FddType::D1] {
            assert_eq!(
                blank_floppy_image_bytes(fdd_type, FloppyContainer::Fdi),
                None
            );
        }
    }
}
