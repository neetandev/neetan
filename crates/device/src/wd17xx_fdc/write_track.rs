//! Format of a track by the Write Track command.
//!
//! The host sends the bytes of the whole track. Control bytes write the sync
//! bytes, the address marks and the CRC bytes.

use super::Wd17xxFdc;
use crate::floppy::FormatDataField;

/// Write Track byte that writes an MFM 0xA1 sync byte with a missing clock.
const WRITE_TRACK_SYNC: u8 = 0xF5;
/// Write Track byte that writes the ID address mark.
const WRITE_TRACK_ID_MARK: u8 = 0xFE;
/// Write Track byte that writes the data address mark.
const WRITE_TRACK_DATA_MARK: u8 = 0xFB;
/// Write Track byte that writes the deleted data address mark. The bytes up
/// to [`WRITE_TRACK_DATA_MARK`] write data address marks too; 0xF8 and 0xF9
/// mark deleted data.
const WRITE_TRACK_DELETED_DATA_MARK: u8 = 0xF8;
/// Write Track byte that writes the two CRC bytes.
const WRITE_TRACK_CRC: u8 = 0xF7;

impl<const PLATFORM: u8> Wd17xxFdc<PLATFORM> {
    /// Reformats the physical track from a Write Track byte stream and stores
    /// the data field written after each ID.
    pub(super) fn write_track(&mut self, data: &[u8]) {
        if self.presence.present(self.drive_select) {
            self.access.record();
        }
        let sectors = parse_write_track(data, self.double_density);
        if sectors.is_empty() {
            return;
        }
        let chrn: Vec<(u8, u8, u8, u8)> = sectors.iter().map(|sector| sector.chrn).collect();
        let data_fields: Vec<FormatDataField<'_>> = sectors
            .iter()
            .enumerate()
            .filter_map(|(slot, sector)| {
                sector.data.as_deref().map(|field| FormatDataField {
                    slot,
                    data: field,
                    deleted_mark: sector.deleted,
                })
            })
            .collect();
        let data_n = chrn[0].3;
        let double_density = self.double_density;
        let track_index = self.track_index();
        if let Some(mounted) = self.reachable_mut(self.drive_select) {
            mounted.format_track(
                track_index,
                &chrn,
                data_n,
                0xE5,
                double_density,
                &data_fields,
            );
        }
    }
}

/// One sector laid out by a Write Track byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WriteTrackSector {
    /// Cylinder, head, record and size code of the ID field.
    chrn: (u8, u8, u8, u8),
    /// The data field written after the ID, if the stream holds one.
    data: Option<Vec<u8>>,
    /// Whether the data field carries a deleted data address mark.
    deleted: bool,
}

/// Parses a Write Track byte stream into its sectors. An address mark counts
/// only outside a data field, and in MFM only after a 0xF5 sync byte. A data
/// field ends at the 0xF7 CRC byte or after `128 << N` bytes of the N in the
/// ID before it.
fn parse_write_track(data: &[u8], double_density: bool) -> Vec<WriteTrackSector> {
    let mut sectors: Vec<WriteTrackSector> = Vec::new();
    let mut awaiting_data = false;
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        let marked = !double_density || (index > 0 && data[index - 1] == WRITE_TRACK_SYNC);
        if marked && byte == WRITE_TRACK_ID_MARK && index + 4 < data.len() {
            sectors.push(WriteTrackSector {
                chrn: (
                    data[index + 1],
                    data[index + 2],
                    data[index + 3],
                    data[index + 4],
                ),
                data: None,
                deleted: false,
            });
            awaiting_data = true;
            index += 5;
        } else if marked
            && awaiting_data
            && (WRITE_TRACK_DELETED_DATA_MARK..=WRITE_TRACK_DATA_MARK).contains(&byte)
            && let Some(sector) = sectors.last_mut()
        {
            awaiting_data = false;
            let size = 128usize << usize::from(sector.chrn.3.min(7));
            let start = index + 1;
            let limit = (start + size).min(data.len());
            let end = data[start..limit]
                .iter()
                .position(|&value| value == WRITE_TRACK_CRC)
                .map_or(limit, |offset| start + offset);
            sector.data = Some(data[start..end].to_vec());
            sector.deleted = byte & 0xFE == WRITE_TRACK_DELETED_DATA_MARK;
            index = end;
        } else {
            index += 1;
        }
    }
    sectors
}

#[cfg(test)]
mod tests {
    use super::{
        super::test_support::{
            BlockFdc, INDEX_PULSE, REVOLUTION, controller, run_command, run_to_end, two_sector_disk,
        },
        *,
    };

    /// Command byte of READ ADDRESS.
    const COMMAND_READ_ADDRESS: u8 = 0xC0;
    /// Command byte of WRITE TRACK.
    const COMMAND_WRITE_TRACK: u8 = 0xF0;

    /// Appends one MFM ID field and data field to a Write Track stream.
    fn push_mfm_sector(stream: &mut Vec<u8>, record: u8, data_mark: u8, data: &[u8]) {
        stream.extend_from_slice(&[0x00; 12]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, record, 0x01, 0xF7]);
        stream.extend_from_slice(&[0x4E; 22]);
        stream.extend_from_slice(&[0x00; 12]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(data_mark);
        stream.extend_from_slice(data);
        stream.push(0xF7);
        stream.extend_from_slice(&[0x4E; 54]);
    }

    #[test]
    fn write_track_parser_skips_id_mark_bytes_inside_data_fields() {
        let mut first = vec![0x00; 256];
        first[0x66] = WRITE_TRACK_ID_MARK;
        first[0x67] = 0x00;
        let mut stream = vec![0x4E; 32];
        push_mfm_sector(&mut stream, 0xA0, WRITE_TRACK_DATA_MARK, &first);
        push_mfm_sector(
            &mut stream,
            0x01,
            WRITE_TRACK_DELETED_DATA_MARK,
            &[0x5A; 256],
        );
        stream.extend_from_slice(&[0x18, WRITE_TRACK_ID_MARK, 0x00, 0x34, 0x00, 0x7F]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].chrn, (0x00, 0x00, 0xA0, 0x01));
        assert_eq!(sectors[0].data.as_deref(), Some(&first[..]));
        assert!(!sectors[0].deleted);
        assert_eq!(sectors[1].chrn, (0x00, 0x00, 0x01, 0x01));
        assert_eq!(sectors[1].data.as_deref(), Some(&[0x5A; 256][..]));
        assert!(sectors[1].deleted);
    }

    #[test]
    fn write_track_parser_reads_fm_marks_without_sync_bytes() {
        let mut stream = vec![0xFF; 16];
        stream.extend_from_slice(&[0x00; 6]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x02, 0x01, 0x03, 0x00, 0xF7]);
        stream.extend_from_slice(&[0xFF; 11]);
        stream.extend_from_slice(&[0x00; 6]);
        stream.push(WRITE_TRACK_DATA_MARK);
        stream.extend_from_slice(&[0xE5; 128]);
        stream.push(0xF7);

        let sectors = parse_write_track(&stream, false);

        assert_eq!(sectors.len(), 1);
        assert_eq!(sectors[0].chrn, (0x02, 0x01, 0x03, 0x00));
        assert_eq!(sectors[0].data.as_deref(), Some(&[0xE5; 128][..]));
    }

    #[test]
    fn write_track_parser_ends_a_short_data_field_at_the_crc_byte() {
        let mut stream = vec![0x4E; 8];
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x01, 0x04, 0xF7]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(0xF9);
        stream.extend_from_slice(&[0x11; 100]);
        stream.push(WRITE_TRACK_CRC);
        stream.extend_from_slice(&[0x4E; 8]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x02, 0x01, 0xF7]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.push(0xFA);
        stream.extend_from_slice(&[0x22; 40]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].data.as_deref(), Some(&[0x11; 100][..]));
        assert!(sectors[0].deleted);
        assert_eq!(sectors[1].chrn, (0x00, 0x00, 0x02, 0x01));
        assert_eq!(sectors[1].data.as_deref(), Some(&[0x22; 40][..]));
        assert!(!sectors[1].deleted);
    }

    #[test]
    fn write_track_parser_keeps_an_id_without_a_data_field() {
        let mut stream = vec![0x4E; 8];
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x01, 0x01, 0xF7]);
        stream.extend_from_slice(&[0x4E; 22]);
        stream.extend_from_slice(&[WRITE_TRACK_SYNC; 3]);
        stream.extend_from_slice(&[WRITE_TRACK_ID_MARK, 0x00, 0x00, 0x02, 0x01, 0xF7]);

        let sectors = parse_write_track(&stream, true);

        assert_eq!(sectors.len(), 2);
        assert_eq!(sectors[0].data, None);
        assert_eq!(sectors[1].data, None);
    }

    /// Formats track 0 with `stream`, which gap bytes extend to the length of the
    /// track. Returns the controller and the cycle of the index pulse at the end
    /// of the track.
    fn format(mut stream: Vec<u8>) -> (BlockFdc, u64) {
        let mut fdc: BlockFdc = controller(two_sector_disk());
        let (_, outcome) = run_command(&mut fdc, COMMAND_WRITE_TRACK, INDEX_PULSE);
        let length = outcome.dma_write_len.expect("write track requests data");
        assert!(stream.len() <= length);
        stream.resize(length, 0x4E);
        fdc.on_write_dma_complete(&stream);
        let end = run_to_end(&mut fdc);
        (fdc, end)
    }

    #[test]
    fn write_track_stores_the_written_data_fields() {
        let mut stream = vec![0x4E; 32];
        push_mfm_sector(&mut stream, 0x01, WRITE_TRACK_DATA_MARK, &[0x12; 256]);
        push_mfm_sector(&mut stream, 0x02, WRITE_TRACK_DATA_MARK, &[0x34; 256]);
        let (fdc, _) = format(stream);

        assert_eq!(fdc.drive_sector_count(0, 0, 0), 2);
        for (record, fill) in [(1, 0x12), (2, 0x34)] {
            assert_eq!(
                fdc.read_sector_direct(0, 0, 0, record),
                Some((vec![fill; 256], false))
            );
        }
    }

    #[test]
    fn read_address_finds_every_record_of_a_formatted_track_in_one_revolution() {
        let mut stream = vec![0x4E; 32];
        for record in 1..=16 {
            push_mfm_sector(&mut stream, record, WRITE_TRACK_DATA_MARK, &[0xFF; 256]);
        }
        let (mut fdc, track_start) = format(stream);

        let mut now = track_start;
        for record in 1..=16 {
            let (cycle, outcome) = run_command(&mut fdc, COMMAND_READ_ADDRESS, now);
            let id = outcome.dma_read.expect("the track holds ID fields");
            assert_eq!(id[2], record);
            fdc.on_read_dma_complete(cycle, id.len());
            now = run_to_end(&mut fdc);
            assert!(now < track_start + REVOLUTION);
        }
    }
}
