//! Tagged-container cassette parser for `.p6t` images.
//!
//! A `.p6t` file stores the demodulated tape bytes followed by a tag table that
//! describes how the bytes split into blocks and the baud rate of each. The last
//! four bytes of the file hold the offset of the table. All numbers are little
//! endian. The table holds these fields in order:
//!
//! - the `P6` magic and the version byte,
//! - the number of blocks,
//! - the autostart flag, the BASIC mode and the number of pages,
//! - the length of the autostart command and its bytes,
//! - the length of the extended information and its bytes,
//! - one record per block with the block's baud rate, the silence and the pilot
//!   tone before the block, and its `(offset, length)` slice into the data region
//!   before the table.
//!
//! An image with a missing or inconsistent table is treated as a raw byte stream.

use super::{NormalizedTape, TapeBlock};

/// Signature that opens the tag table: `P6` and version 2.
const TABLE_MAGIC: [u8; 3] = [b'P', b'6', 0x02];
/// Size of the trailer that holds the table offset.
const TRAILER_LEN: usize = 4;
/// Size of the autostart flag, the BASIC mode and the page count.
const START_SETTINGS_LEN: usize = 3;
/// A block record opens with `TI`.
const RECORD_MAGIC: [u8; 2] = *b"TI";
/// Size of one block record.
const RECORD_LEN: usize = 33;
/// Byte offsets of the fields within a record.
const RECORD_BAUD: usize = 19;
const RECORD_SILENCE_MILLISECONDS: usize = 21;
const RECORD_PILOT_MILLISECONDS: usize = 23;
const RECORD_OFFSET: usize = 25;
const RECORD_LENGTH: usize = 29;

pub(super) fn parse(data: &[u8]) -> NormalizedTape {
    parse_tagged(data).unwrap_or_else(|| NormalizedTape::from_raw(data))
}

/// Parses the tag table into blocks, or returns `None` to fall back to raw.
fn parse_tagged(data: &[u8]) -> Option<NormalizedTape> {
    let (body, trailer) = data.split_at_checked(data.len().checked_sub(TRAILER_LEN)?)?;
    let (region, mut table) = body.split_at_checked(read_u32(trailer, 0) as usize)?;

    if take(&mut table, TABLE_MAGIC.len())? != TABLE_MAGIC {
        return None;
    }
    let block_count = take(&mut table, 1)?[0];
    take(&mut table, START_SETTINGS_LEN)?;
    skip_sized_field(&mut table)?;
    skip_sized_field(&mut table)?;

    let mut blocks = Vec::new();
    for _ in 0..block_count {
        let record = take(&mut table, RECORD_LEN)?;
        if !record.starts_with(&RECORD_MAGIC) {
            return None;
        }
        let baud = u32::from(read_u16(record, RECORD_BAUD));
        let leader_milliseconds = u32::from(read_u16(record, RECORD_SILENCE_MILLISECONDS))
            + u32::from(read_u16(record, RECORD_PILOT_MILLISECONDS));
        let offset = read_u32(record, RECORD_OFFSET) as usize;
        let length = read_u32(record, RECORD_LENGTH) as usize;

        let bytes = region.get(offset..offset.checked_add(length)?)?;
        if !bytes.is_empty() {
            blocks.push(TapeBlock {
                baud,
                leader_milliseconds,
                bytes: bytes.to_vec(),
            });
        }
    }

    if blocks.is_empty() {
        return None;
    }
    Some(NormalizedTape { blocks })
}

/// Splits the next `length` bytes off the front of `table`.
fn take<'a>(table: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (field, rest) = table.split_at_checked(length)?;
    *table = rest;
    Some(field)
}

/// Skips a field that opens with its 16-bit length.
fn skip_sized_field(table: &mut &[u8]) -> Option<()> {
    let length = read_u16(take(table, 2)?, 0);
    take(table, usize::from(length))?;
    Some(())
}

fn read_u16(record: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([record[at], record[at + 1]])
}

fn read_u32(record: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(baud: u16, silence: u16, pilot: u16, offset: u32, length: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; RECORD_LEN];
        bytes[0] = b'T';
        bytes[1] = b'I';
        bytes[RECORD_BAUD..RECORD_BAUD + 2].copy_from_slice(&baud.to_le_bytes());
        bytes[RECORD_SILENCE_MILLISECONDS..RECORD_SILENCE_MILLISECONDS + 2]
            .copy_from_slice(&silence.to_le_bytes());
        bytes[RECORD_PILOT_MILLISECONDS..RECORD_PILOT_MILLISECONDS + 2]
            .copy_from_slice(&pilot.to_le_bytes());
        bytes[RECORD_OFFSET..RECORD_OFFSET + 4].copy_from_slice(&offset.to_le_bytes());
        bytes[RECORD_LENGTH..RECORD_LENGTH + 4].copy_from_slice(&length.to_le_bytes());
        bytes
    }

    /// Builds an image from the data region, the autostart command, the
    /// extended information and the block records.
    fn image(region: &[u8], command: &[u8], extended: &[u8], records: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = region.to_vec();
        bytes.extend_from_slice(&TABLE_MAGIC);
        bytes.push(records.len() as u8);
        bytes.extend_from_slice(&[u8::from(!command.is_empty()), 4, 2]);
        for field in [command, extended] {
            bytes.extend_from_slice(&(field.len() as u16).to_le_bytes());
            bytes.extend_from_slice(field);
        }
        for record in records {
            bytes.extend_from_slice(record);
        }
        bytes.extend_from_slice(&(region.len() as u32).to_le_bytes());
        bytes
    }

    fn assert_raw(image: &[u8]) {
        let bytes: Vec<u8> = parse(image)
            .blocks
            .into_iter()
            .flat_map(|block| block.bytes)
            .collect();
        assert_eq!(bytes, image);
    }

    #[test]
    fn tag_table_splits_into_blocks() {
        let tape = parse(&image(
            &[0xD3, 0xD3, 0x41, 0x42, 0x10, 0x20, 0x30],
            &[],
            &[],
            &[record(600, 3400, 3000, 0, 4), record(1200, 0, 600, 4, 3)],
        ));
        assert_eq!(tape.blocks.len(), 2);
        assert_eq!(tape.blocks[0].baud, 600);
        assert_eq!(tape.blocks[0].leader_milliseconds, 6400);
        assert_eq!(tape.blocks[0].bytes, vec![0xD3, 0xD3, 0x41, 0x42]);
        assert_eq!(tape.blocks[1].baud, 1200);
        assert_eq!(tape.blocks[1].leader_milliseconds, 600);
        assert_eq!(tape.blocks[1].bytes, vec![0x10, 0x20, 0x30]);
    }

    #[test]
    fn autostart_command_precedes_three_blocks() {
        let tape = parse(&image(
            &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            b"cload\nrun\r",
            &[0xAA, 0xBB],
            &[
                record(1200, 3400, 3400, 0, 1),
                record(1200, 0, 50, 1, 2),
                record(1200, 3400, 3000, 3, 3),
            ],
        ));
        assert_eq!(tape.blocks.len(), 3);
        assert_eq!(tape.blocks[0].leader_milliseconds, 6800);
        assert_eq!(tape.blocks[0].bytes, vec![0x01]);
        assert_eq!(tape.blocks[1].leader_milliseconds, 50);
        assert_eq!(tape.blocks[1].bytes, vec![0x02, 0x03]);
        assert_eq!(tape.blocks[2].leader_milliseconds, 6400);
        assert_eq!(tape.blocks[2].bytes, vec![0x04, 0x05, 0x06]);
    }

    #[test]
    fn missing_table_falls_back_to_raw() {
        assert_raw(&[]);
        assert_raw(&[0x01, 0x02, 0x03]);
        assert_raw(&[0x01, 0x02, 0x03, 0x04, 0x05]);
        assert_raw(&[0xFF; 16]);
    }

    #[test]
    fn truncated_table_falls_back_to_raw() {
        let region = [0xAA, 0xBB];
        let complete = image(&region, b"run\r", &[0x01], &[record(1200, 0, 0, 0, 2)]);
        assert_eq!(parse(&complete).blocks[0].bytes, region);

        let table_end = complete.len() - TRAILER_LEN;
        for end in region.len()..table_end {
            let mut truncated = complete[..end].to_vec();
            truncated.extend_from_slice(&complete[table_end..]);
            assert_raw(&truncated);
        }
    }

    #[test]
    fn out_of_range_record_falls_back_to_raw() {
        let region = [0xAA, 0xBB];
        for (offset, length) in [(0, 3), (3, 0), (1, u32::MAX), (u32::MAX, u32::MAX)] {
            assert_raw(&image(
                &region,
                &[],
                &[],
                &[record(1200, 0, 0, offset, length)],
            ));
        }
    }
}
