//! 1D floppy disk image format parser.
//!
//! 1D is a headerless raw sector format for the one-sided disks of the PC-6601
//! family (`.dsk`). Fixed geometry: 40 cylinders, 1 head, 16 sectors/track, 256
//! bytes/sector. Total size is always exactly 163,840 bytes.

use std::fmt;

use common::warn;

use super::d88::{D88Disk, D88MediaType, D88Sector};

/// Exact byte size of a raw 1D image.
pub(crate) const ONE_D_FILE_SIZE: usize = 163_840;
const CYLINDERS: u8 = 40;
const SECTORS_PER_TRACK: u8 = 16;
const SECTOR_SIZE: usize = 256;
const TRACK_SIZE: usize = SECTORS_PER_TRACK as usize * SECTOR_SIZE;
const SIZE_CODE: u8 = 1; // 128 << 1 = 256

/// Error type for 1D parsing.
#[derive(Debug, Clone)]
pub enum OneDError {
    /// Image data is not the expected size.
    InvalidSize {
        /// Actual byte count of the image data.
        actual: usize,
    },
}

impl fmt::Display for OneDError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OneDError::InvalidSize { actual } => {
                write!(
                    f,
                    "1D image size is {actual} bytes, expected exactly {ONE_D_FILE_SIZE}"
                )
            }
        }
    }
}

/// Returns the byte offset of a sector in the raw image.
fn sector_offset(cylinder: u8, record: u8) -> usize {
    usize::from(cylinder) * TRACK_SIZE + usize::from(record - 1) * SECTOR_SIZE
}

/// Parses a 1D disk image from raw bytes. The track slots of head 1 stay empty.
pub fn from_bytes(data: &[u8]) -> Result<D88Disk, OneDError> {
    if data.len() != ONE_D_FILE_SIZE {
        return Err(OneDError::InvalidSize { actual: data.len() });
    }

    let mut track_sectors = Vec::with_capacity(usize::from(CYLINDERS) * 2);
    for cylinder in 0..CYLINDERS {
        let sectors = (1..=SECTORS_PER_TRACK)
            .map(|record| {
                let offset = sector_offset(cylinder, record);
                D88Sector {
                    cylinder,
                    head: 0,
                    record,
                    size_code: SIZE_CODE,
                    sector_count: u16::from(SECTORS_PER_TRACK),
                    mfm_flag: 0x00,
                    deleted: 0x00,
                    status: 0x00,
                    reserved: [0u8; 5],
                    data: data[offset..offset + SECTOR_SIZE].to_vec(),
                    source_offset: Some(offset as u64),
                }
            })
            .collect();
        track_sectors.push(Some(sectors));
        track_sectors.push(None);
    }

    Ok(D88Disk::from_tracks(
        String::new(),
        false,
        D88MediaType::Disk1D,
        track_sectors,
    ))
}

/// Serializes a `D88Disk` back into the fixed 1D raw layout
/// (40 cylinders x 1 head x 16 sectors x 256 bytes = 163,840 bytes).
///
/// Sectors are looked up by C/H/R in the fixed geometry. Missing sectors
/// or sectors with non-256-byte data are emitted as 256 zero bytes.
pub fn to_bytes(disk: &D88Disk) -> Vec<u8> {
    let mut out = vec![0u8; ONE_D_FILE_SIZE];
    let mut warned = false;

    for cylinder in 0..CYLINDERS {
        for record in 1..=SECTORS_PER_TRACK {
            match disk.find_sector(cylinder, 0, record, SIZE_CODE) {
                Some(sector) if sector.data.len() == SECTOR_SIZE => {
                    let offset = sector_offset(cylinder, record);
                    out[offset..offset + SECTOR_SIZE].copy_from_slice(&sector.data);
                }
                _ => {
                    if !warned {
                        warn!(
                            "1D serializer: missing or non-256-byte sector at \
                             C={cylinder} H=0 R={record}; emitting zeros. \
                             (1D cannot represent non-standard geometry.)"
                        );
                        warned = true;
                    }
                }
            }
        }
    }

    out
}

/// Returns whether `disk` can be represented without data loss as 1D.
pub(crate) fn is_representable(disk: &D88Disk) -> bool {
    let expected_count = |track_index| {
        let known = track_index % 2 == 0 && track_index / 2 < usize::from(CYLINDERS);
        if known {
            usize::from(SECTORS_PER_TRACK)
        } else {
            0
        }
    };
    disk.has_sector_counts(expected_count)
        && (0..CYLINDERS).all(|cylinder| {
            (1..=SECTORS_PER_TRACK).all(|record| {
                disk.find_sector(cylinder, 0, record, SIZE_CODE)
                    .is_some_and(|sector| sector.data.len() == SECTOR_SIZE)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a raw image whose sectors hold distinct fill bytes in a track.
    fn build_pattern_image() -> Vec<u8> {
        (0..ONE_D_FILE_SIZE)
            .map(|index| (index / SECTOR_SIZE + index / TRACK_SIZE) as u8)
            .collect()
    }

    /// Verifies that every other image size fails.
    #[test]
    fn reject_wrong_size() {
        for size in [0, ONE_D_FILE_SIZE - 1, ONE_D_FILE_SIZE + 1] {
            assert!(matches!(
                from_bytes(&vec![0; size]),
                Err(OneDError::InvalidSize { actual }) if actual == size
            ));
        }
    }

    /// Verifies that the raw sectors fill side 0 in order and side 1 stays empty.
    #[test]
    fn sectors_follow_the_raw_order_on_side_0() {
        let data = build_pattern_image();
        let disk = from_bytes(&data).unwrap();
        assert_eq!(disk.media_type, D88MediaType::Disk1D);
        assert!(!disk.write_protected);
        let mut raw_sectors = data.as_chunks::<SECTOR_SIZE>().0.iter();
        for cylinder in 0..CYLINDERS {
            assert_eq!(disk.sector_count(usize::from(cylinder) * 2), 16);
            assert_eq!(disk.sector_count(usize::from(cylinder) * 2 + 1), 0);
            for record in 1..=SECTORS_PER_TRACK {
                let sector = disk.find_sector(cylinder, 0, record, SIZE_CODE).unwrap();
                assert_eq!(sector.data, raw_sectors.next().unwrap());
            }
        }
        assert!(raw_sectors.next().is_none());
    }

    /// Verifies that an unchanged disk serializes to its source bytes.
    #[test]
    fn roundtrip_unchanged() {
        let original = build_pattern_image();
        let disk = from_bytes(&original).unwrap();
        assert!(is_representable(&disk));
        assert_eq!(to_bytes(&disk), original);
    }

    /// Verifies that a changed sector serializes to its place in the raw layout.
    #[test]
    fn roundtrip_after_sector_mutation() {
        let mut expected = build_pattern_image();
        let mut disk = from_bytes(&expected).unwrap();
        disk.find_sector_on_track_index_mut(78, 39, 0, 4, SIZE_CODE)
            .unwrap()
            .data
            .fill(0xCC);
        let offset = 39 * 16 * 256 + 3 * 256;
        expected[offset..offset + 256].fill(0xCC);
        assert_eq!(to_bytes(&disk), expected);
    }
}
