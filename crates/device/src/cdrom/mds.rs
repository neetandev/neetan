//! Control files of Alcohol 120% (MDS).
//!
//! The header names the session blocks, and each session block names its track blocks. All numbers
//! are in little endian order. The data file (MDF) holds the sectors of the tracks without their
//! pregaps. The MDS file of a CD declares each pregap, and the start of a track includes it.
//!
//! A list of additional blocks can name the sectors that were not readable on the disc. The data file
//! holds fill bytes for them.

use std::path::{Path, PathBuf};

use common::shift_jis_to_string;

use super::{
    CdError,
    extent::{TrackExtent, stored_sector_size},
    sheet::{MAX_TRACK_NUMBER, SectorLayout},
};

/// The start of an MDS file.
const SIGNATURE: &[u8; 16] = b"MEDIA DESCRIPTOR";

/// Offset of the major and the minor number of the version.
const VERSION_OFFSET: usize = 0x10;

/// The major number of the version of files without encryption.
const SUPPORTED_VERSION: u8 = 1;

/// Offset of the type of the medium.
const MEDIUM_OFFSET: usize = 0x12;

/// The medium types of a CD-ROM, a CD-R and a CD-RW.
const CD_MEDIA: [u16; 3] = [0x00, 0x01, 0x02];

/// The medium types of a DVD-ROM and a DVD-R. The images of ISO files have them too.
const DVD_MEDIA: [u16; 2] = [0x10, 0x12];

/// Offset of the number of sessions.
const SESSION_COUNT_OFFSET: usize = 0x14;

/// Offset of the position of the session blocks.
const SESSION_BLOCKS_OFFSET: usize = 0x50;

/// Offset of the position of the list of additional blocks, or 0 without a list.
const ADDITIONAL_BLOCKS_OFFSET: usize = 0x54;

/// The type of an additional block with the LBAs of unreadable sectors.
const UNREADABLE_SECTORS_TYPE: u32 = 2;

/// Size of the fields in front of the LBAs of unreadable sectors. The last one is their number.
const UNREADABLE_SECTORS_HEADER_SIZE: usize = 16;

/// Size of a session block.
const SESSION_BLOCK_SIZE: usize = 24;

/// Size of a track block.
const TRACK_BLOCK_SIZE: usize = 80;

/// The first point of the track blocks that describe no track.
const FIRST_POINT_WITHOUT_TRACK: u8 = 0xA0;

/// Subchannel type of a track without subcode.
const SUBCHANNEL_NONE: u8 = 0x00;

/// Subchannel type of a track with 96 bytes of raw subcode behind each sector.
const SUBCHANNEL_RAW: u8 = 0x08;

/// The bits of the mode of a track that tell the content of its sectors.
const MODE_MASK: u8 = 0x07;

/// The largest number of bytes that the search for the end of a file name reads.
const MAX_FILE_NAME_SIZE: usize = 1 << 12;

/// The character at the start of a file name that means the name of the MDS file.
const WILDCARD: char = '*';

/// The content of an MDS file.
#[derive(Debug)]
pub(super) struct MdsFile {
    /// The name of the data file as the MDS file declares it.
    data_file_name: String,
    pub(super) extents: Vec<TrackExtent>,
    pub(super) session_count: u32,
    /// The LBAs of the sectors that were not readable on the disc, in ascending order.
    pub(super) unreadable_sectors: Vec<u32>,
}

impl MdsFile {
    /// Returns the path of the data file. `path` is the path of the MDS file.
    pub(super) fn data_file_path(&self, path: &Path) -> PathBuf {
        match self.data_file_name.strip_prefix(WILDCARD) {
            Some(rest) => {
                let mut name = path.file_stem().unwrap_or_default().to_os_string();
                name.push(rest);
                path.with_file_name(name)
            }
            None => path.with_file_name(&self.data_file_name),
        }
    }
}

/// Returns the bytes at an offset of an MDS file.
fn read_bytes<const N: usize>(content: &[u8], offset: usize) -> Result<[u8; N], CdError> {
    content
        .get(offset..)
        .and_then(|rest| rest.first_chunk().copied())
        .ok_or_else(|| {
            CdError::ParseError(format!(
                "the MDS file with {} bytes lacks its data at the offset {offset}",
                content.len()
            ))
        })
}

/// Reads a number of 16 bits.
fn read_u16(content: &[u8], offset: usize) -> Result<u16, CdError> {
    read_bytes(content, offset).map(u16::from_le_bytes)
}

/// Reads a number of 32 bits.
fn read_u32(content: &[u8], offset: usize) -> Result<u32, CdError> {
    read_bytes(content, offset).map(u32::from_le_bytes)
}

/// Reads the offset of a block. The offset of an entry of the block is `index` times `size` higher.
fn read_block_offset(
    content: &[u8],
    offset: usize,
    index: usize,
    size: usize,
) -> Result<usize, CdError> {
    Ok((read_u32(content, offset)? as usize).saturating_add(index * size))
}

/// Parses an MDS file.
pub(super) fn parse_mds(content: &[u8]) -> Result<MdsFile, CdError> {
    if !content.starts_with(SIGNATURE) {
        return Err(CdError::ParseError(
            "the file does not start with the signature of an MDS file".to_string(),
        ));
    }
    let [major, minor] = read_bytes(content, VERSION_OFFSET)?;
    if major != SUPPORTED_VERSION {
        return Err(CdError::UnsupportedFormat(format!(
            "MDS file of the version {major}.{minor}, which can be encrypted. Only files of the \
             version {SUPPORTED_VERSION} are supported"
        )));
    }
    let medium = read_u16(content, MEDIUM_OFFSET)?;
    let is_cd = CD_MEDIA.contains(&medium);
    if !is_cd && !DVD_MEDIA.contains(&medium) {
        return Err(CdError::UnsupportedFormat(format!(
            "MDS file with the medium type {medium:#04x}"
        )));
    }

    let session_count = u32::from(read_u16(content, SESSION_COUNT_OFFSET)?);
    let mut data_file_name: Option<String> = None;
    let mut extents: Vec<TrackExtent> = Vec::new();
    for session in 1..=session_count {
        let session_block = read_block_offset(
            content,
            SESSION_BLOCKS_OFFSET,
            session as usize - 1,
            SESSION_BLOCK_SIZE,
        )?;
        let [_, _, _, _, session_end @ .., _, _, block_count, _] =
            read_bytes::<12>(content, session_block)?;
        let session_end = i64::from(i32::from_le_bytes(session_end));
        let session_start = extents.len();
        for index in 0..usize::from(block_count) {
            let track_block =
                read_block_offset(content, session_block + 20, index, TRACK_BLOCK_SIZE)?;
            let block = read_bytes(content, track_block)?;
            let Some(extent) = parse_track_block(content, &block, session, is_cd)? else {
                continue;
            };
            let name = read_data_file_name(content, &block)?;
            if data_file_name.get_or_insert_with(|| name.clone()) != &name {
                return Err(CdError::UnsupportedFormat(
                    "MDS file with more than one data file".to_string(),
                ));
            }
            extents.push(extent);
            if extents.len() > usize::from(MAX_TRACK_NUMBER) {
                return Err(CdError::ParseError(format!(
                    "the MDS file has more than {MAX_TRACK_NUMBER} tracks"
                )));
            }
        }
        if let Some(last) = extents[session_start..].last() {
            let track_end = last.start_lba + last.sector_count as i64;
            if track_end != session_end {
                return Err(CdError::ParseError(format!(
                    "track {} ends at LBA {track_end}, but its session ends at LBA {session_end}",
                    last.number
                )));
            }
        }
    }
    let data_file_name = data_file_name
        .ok_or_else(|| CdError::ParseError("no tracks found in the MDS file".to_string()))?;
    Ok(MdsFile {
        data_file_name,
        extents,
        session_count,
        unreadable_sectors: read_unreadable_sectors(content).unwrap_or_default(),
    })
}

/// Reads the LBAs of the sectors that were not readable on the disc. Returns `None` for a damaged
/// list.
fn read_unreadable_sectors(content: &[u8]) -> Option<Vec<u32>> {
    let list = read_u32(content, ADDITIONAL_BLOCKS_OFFSET).ok()? as usize;
    if list == 0 {
        return None;
    }
    let mut sectors: Vec<u32> = Vec::new();
    let block_offsets = content.get(list.checked_add(4)?..)?.as_chunks().0;
    let block_count = read_u32(content, list).ok()? as usize;
    for &block_offset in block_offsets.get(..block_count)? {
        let block = content.get(u32::from_le_bytes(block_offset) as usize..)?;
        if read_u32(block, 0).ok()? != UNREADABLE_SECTORS_TYPE {
            continue;
        }
        let sector_count = read_u32(block, UNREADABLE_SECTORS_HEADER_SIZE - 4).ok()? as usize;
        let block_sectors = block
            .get(UNREADABLE_SECTORS_HEADER_SIZE..)?
            .as_chunks()
            .0
            .get(..sector_count)?;
        // Blocks that share their bytes are damaged.
        if (sectors.len() + sector_count) * size_of::<u32>() > content.len() {
            return None;
        }
        sectors.extend(block_sectors.iter().copied().map(u32::from_le_bytes));
    }
    sectors.sort_unstable();
    sectors.dedup();
    Some(sectors)
}

/// Parses a track block. Returns `None` for a block that describes no track.
fn parse_track_block(
    content: &[u8],
    block: &[u8; TRACK_BLOCK_SIZE],
    session: u32,
    is_cd: bool,
) -> Result<Option<TrackExtent>, CdError> {
    let [mode, subchannel_type, _, _, number, ..] = *block;
    if number >= FIRST_POINT_WITHOUT_TRACK {
        return Ok(None);
    }
    let has_subcode = match subchannel_type {
        SUBCHANNEL_NONE => false,
        SUBCHANNEL_RAW => true,
        _ => {
            return Err(CdError::UnsupportedFormat(format!(
                "track {number} has the unsupported subchannel type {subchannel_type:#04x}"
            )));
        }
    };
    let stored_size = read_u16(block, 16)?;
    let sector_layout = find_sector_layout(mode, stored_size, has_subcode).ok_or_else(|| {
        CdError::UnsupportedFormat(format!(
            "track {number} has the mode {mode:#04x} with {stored_size} bytes per sector"
        ))
    })?;

    // The field holds the position of the lengths for a CD and the number of sectors for a DVD.
    let extra_field = read_u32(block, 12)?;
    let (pregap_sectors, sector_count) = if is_cd {
        let extra_block = extra_field as usize;
        (
            read_u32(content, extra_block)?,
            read_u32(content, extra_block.saturating_add(4))?,
        )
    } else {
        (0, extra_field)
    };
    let start_lba = i64::from(read_u32(block, 36)?);
    Ok(Some(TrackExtent {
        number,
        session,
        sector_layout,
        has_subcode,
        pregap_lba: start_lba - i64::from(pregap_sectors),
        start_lba,
        sector_count: sector_count.into(),
        has_stored_pregap: false,
        file_offset: u64::from_le_bytes(read_bytes(block, 40)?),
    }))
}

/// Returns the sector layout of a track, or `None` for an unknown mode and for a size of the stored
/// sectors that does not fit the mode.
fn find_sector_layout(mode: u8, stored_size: u16, has_subcode: bool) -> Option<SectorLayout> {
    let layouts: &[SectorLayout] = match mode & MODE_MASK {
        1 => &[SectorLayout::Audio],
        2 => &[SectorLayout::RawMode1, SectorLayout::Cooked],
        3 | 5 => &[SectorLayout::RawMode2],
        4 => &[SectorLayout::RawMode2, SectorLayout::CookedMode2],
        _ => &[],
    };
    layouts
        .iter()
        .copied()
        .find(|&layout| stored_sector_size(layout, has_subcode) == u64::from(stored_size))
}

/// Reads the name of the data file of a track without its folder.
fn read_data_file_name(content: &[u8], block: &[u8; TRACK_BLOCK_SIZE]) -> Result<String, CdError> {
    let file_count = read_u32(block, 48)?;
    if file_count > 1 {
        return Err(CdError::UnsupportedFormat(format!(
            "MDS file with {file_count} data files"
        )));
    }
    let footer = read_u32(block, 52)? as usize;
    let name_offset = read_u32(content, footer)? as usize;
    let is_utf16 = read_u32(content, footer.saturating_add(4))? != 0;
    let bytes = content.get(name_offset..).unwrap_or_default();
    let bytes = &bytes[..bytes.len().min(MAX_FILE_NAME_SIZE)];
    let name = if is_utf16 {
        let units: Vec<u16> = bytes
            .as_chunks()
            .0
            .iter()
            .map(|&unit| u16::from_le_bytes(unit))
            .take_while(|&unit| unit != 0)
            .collect();
        String::from_utf16(&units).ok()
    } else {
        let end = bytes.iter().position(|&byte| byte == 0);
        let bytes = &bytes[..end.unwrap_or(bytes.len())];
        str::from_utf8(bytes)
            .map(str::to_string)
            .ok()
            .or_else(|| shift_jis_to_string(bytes))
    };
    name.as_deref()
        .and_then(|name| name.rsplit(['/', '\\']).next())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            CdError::ParseError("the MDS file has no readable name of its data file".to_string())
        })
}

#[cfg(test)]
pub(super) mod tests {
    use common::temporary::TemporaryFolder;
    use test_support::allocation::count_allocated_bytes;

    use super::{
        super::{
            CdImage, ChdCodecs, ChdExport, UnreadableSectors,
            extent::tests::{stored_sectors, subchannel_block},
            load_cd_image,
            tests::{assert_layout, assert_raw_sectors},
        },
        *,
    };

    /// A track of a synthetic MDS file.
    #[derive(Clone, Copy)]
    struct TestTrack {
        mode: u8,
        subchannel_type: u8,
        sector_size: u16,
        pregap_sectors: u32,
        start_lba: u32,
        sector_count: u32,
        file_offset: u64,
    }

    /// The tracks of [`cd_file`]: 3 data sectors, and 2 audio sectors with a pregap of 2 sectors.
    const TRACKS: [TestTrack; 2] = [
        TestTrack {
            mode: 0xAA,
            subchannel_type: SUBCHANNEL_NONE,
            sector_size: 2352,
            pregap_sectors: 150,
            start_lba: 0,
            sector_count: 3,
            file_offset: 0,
        },
        TestTrack {
            mode: 0xA9,
            subchannel_type: SUBCHANNEL_NONE,
            sector_size: 2352,
            pregap_sectors: 2,
            start_lba: 5,
            sector_count: 2,
            file_offset: 3 * 2352,
        },
    ];

    /// Offset of the first track block of [`mds_file`].
    const TRACK_BLOCKS: usize = 0x58 + SESSION_BLOCK_SIZE;

    /// Offset of the first block of a track of [`mds_file`]. A block without a track precedes it.
    const FIRST_TRACK: usize = TRACK_BLOCKS + TRACK_BLOCK_SIZE;

    /// Builds an MDS file of a disc with one session. `name` is the stored name of the data file.
    fn mds_file(medium: u16, tracks: &[TestTrack], name: &[u8], is_utf16: bool) -> Vec<u8> {
        let block_count = tracks.len() as u8 + 1;
        let extra_blocks = TRACK_BLOCKS + usize::from(block_count) * TRACK_BLOCK_SIZE;
        let footer = extra_blocks + tracks.len() * 8;
        let end = tracks
            .last()
            .map_or(0, |track| track.start_lba + track.sector_count);

        let mut file = SIGNATURE.to_vec();
        file.extend([1, 3]);
        file.extend(medium.to_le_bytes());
        file.extend(1u16.to_le_bytes());
        file.resize(SESSION_BLOCKS_OFFSET, 0);
        file.extend(0x58u32.to_le_bytes());
        file.extend([0; 4]);

        file.extend((-150i32).to_le_bytes());
        file.extend(end.to_le_bytes());
        file.extend([1, 0, block_count, 1, 1, 0, tracks.len() as u8, 0]);
        file.extend([0; 4]);
        file.extend((TRACK_BLOCKS as u32).to_le_bytes());

        let mut lead_out = [0; TRACK_BLOCK_SIZE];
        lead_out[4] = 0xA2;
        file.extend(lead_out);
        for (index, track) in tracks.iter().enumerate() {
            let extra_field = if CD_MEDIA.contains(&medium) {
                (extra_blocks + index * 8) as u32
            } else {
                track.sector_count
            };
            let mut block = [0; TRACK_BLOCK_SIZE];
            block[0] = track.mode;
            block[1] = track.subchannel_type;
            block[4] = index as u8 + 1;
            block[12..16].copy_from_slice(&extra_field.to_le_bytes());
            block[16..18].copy_from_slice(&track.sector_size.to_le_bytes());
            block[36..40].copy_from_slice(&track.start_lba.to_le_bytes());
            block[40..48].copy_from_slice(&track.file_offset.to_le_bytes());
            block[48] = 1;
            block[52..56].copy_from_slice(&(footer as u32).to_le_bytes());
            file.extend(block);
        }
        for track in tracks {
            file.extend(track.pregap_sectors.to_le_bytes());
            file.extend(track.sector_count.to_le_bytes());
        }
        file.extend((footer as u32 + 16).to_le_bytes());
        file.extend(u32::from(is_utf16).to_le_bytes());
        file.extend([0; 8]);
        file.extend(name);
        file
    }

    /// Returns the MDS file of a CD with the data file `*.mdf`.
    fn cd_file(tracks: &[TestTrack]) -> Vec<u8> {
        mds_file(0, tracks, b"*.mdf\0", false)
    }

    /// Returns the MDS file of [`TRACKS`].
    pub(in super::super) fn valid_file() -> Vec<u8> {
        cd_file(&TRACKS)
    }

    /// Returns the data file of [`TRACKS`].
    fn cd_data() -> Vec<u8> {
        stored_sectors(1..6, SectorLayout::Audio, false)
    }

    /// Returns the message of the error of an MDS file.
    fn error_message(content: &[u8]) -> String {
        CdImage::from_mds(content, cd_data())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_disc_equals_its_cue_sheet() {
        let sheet = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2352
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:03
";
        let image = CdImage::from_mds(&cd_file(&TRACKS), cd_data()).unwrap();
        let expected = CdImage::from_cue(sheet, cd_data()).unwrap();
        assert_eq!(image.first_difference(&expected), None);
        assert_eq!(image.unused_data(), [""; 0]);
        assert!(!image.has_subchannel());
    }

    #[test]
    fn subcode_equals_a_sub_file() {
        let layout = SectorLayout::Audio;
        let mut tracks = TRACKS;
        for track in &mut tracks {
            track.subchannel_type = SUBCHANNEL_RAW;
            track.sector_size = 2448;
        }
        tracks[1].pregap_sectors = 0;
        tracks[1].start_lba = 3;
        tracks[1].file_offset = 3 * 2448;
        let image =
            CdImage::from_mds(&cd_file(&tracks), stored_sectors(1..6, layout, true)).unwrap();
        let sheet = "[TRACK 1]\nMODE=1\nINDEX 1=0\n[TRACK 2]\nMODE=0\nINDEX 1=3\n";
        let subchannel = (1..6).flat_map(subchannel_block).collect();
        let expected = CdImage::from_ccd(sheet, cd_data(), Some(subchannel)).unwrap();
        assert_eq!(image.first_difference(&expected), None);

        let mut file = std::io::Cursor::new(Vec::new());
        ChdExport::new(&image)
            .unwrap()
            .write(
                &mut file,
                ChdCodecs::Fast,
                std::num::NonZeroUsize::MIN,
                |_, _| {},
            )
            .unwrap();
        let converted = CdImage::from_chd(file).unwrap();
        assert_eq!(image.first_difference(&converted), None);
    }

    #[test]
    fn an_iso_file_loads_as_a_data_track() {
        let track = TestTrack {
            mode: 0x02,
            sector_size: 2048,
            pregap_sectors: 0,
            sector_count: 4,
            ..TRACKS[0]
        };
        let data = stored_sectors(1..5, SectorLayout::Cooked, false);
        for medium in DVD_MEDIA {
            let content = mds_file(medium, &[track], b"*.ISO\0", false);
            let image = CdImage::from_mds(&content, data.clone()).unwrap();
            let expected = CdImage::from_iso(data.clone()).unwrap();
            assert_eq!(image.first_difference(&expected), None);
        }
    }

    #[test]
    fn the_mode_and_the_sector_size_give_the_layout() {
        for (mode, stored_size, has_subcode, expected) in [
            (0xA9, 2352, false, Some(SectorLayout::Audio)),
            (0xA9, 2448, true, Some(SectorLayout::Audio)),
            (0xA9, 2448, false, None),
            (0xA9, 2048, false, None),
            (0xAA, 2352, false, Some(SectorLayout::RawMode1)),
            (0xAA, 2448, true, Some(SectorLayout::RawMode1)),
            (0x02, 2048, false, Some(SectorLayout::Cooked)),
            (0xAB, 2352, false, Some(SectorLayout::RawMode2)),
            (0xAB, 2336, false, None),
            (0xAC, 2352, false, Some(SectorLayout::RawMode2)),
            (0xAC, 2048, false, Some(SectorLayout::CookedMode2)),
            (0xAD, 2448, true, Some(SectorLayout::RawMode2)),
            (0xAD, 2324, false, None),
            (0xA8, 2352, false, None),
            (0xAE, 2352, false, None),
        ] {
            let layout = find_sector_layout(mode, stored_size, has_subcode);
            assert_eq!(layout, expected, "mode {mode:#x} with {stored_size} bytes");
        }
    }

    #[test]
    fn the_data_file_has_the_name_of_the_footer() {
        let utf16 = |name: &str| -> Vec<u8> {
            let units = name.encode_utf16().chain([0]);
            units.flat_map(u16::to_le_bytes).collect()
        };
        for (name, is_utf16, data_file) in [
            (b"*.mdf\0".to_vec(), false, "Disc 1.mdf"),
            (b"*.mdf".to_vec(), false, "Disc 1.MDF"),
            (utf16("*.mdf"), true, "disc 1.mdf"),
            (b"other.bin\0".to_vec(), false, "other.bin"),
            (b"C:\\cd\\other.bin\0".to_vec(), false, "Other.bin"),
            (utf16("\u{3042}.mdf"), true, "\u{3042}.mdf"),
            (b"\x82\xA0.mdf\0".to_vec(), false, "\u{3042}.mdf"),
            ("\u{3042}.mdf\0".into(), false, "\u{3042}.mdf"),
        ] {
            let folder = TemporaryFolder::new("mds-names");
            let path = folder.write_file("Disc 1.mds", &mds_file(0, &TRACKS, &name, is_utf16));
            let error = load_cd_image(&path).unwrap_err();
            assert!(error.contains("the file does not exist"), "{error}");
            let data_path = folder.write_file(data_file, &cd_data());
            let (image, description) = load_cd_image(&path).unwrap();
            assert_layout(&image, &[(1, 0, 0, 3, false), (2, 3, 5, 2, false)]);
            assert_eq!(image.source_files(), [path, data_path]);
            assert_eq!(
                description,
                format!("{data_file} (2 tracks, 7 sectors, MDS)")
            );
        }
        for name in [b"\0".as_slice(), b"\x82", b"folder/\0"] {
            let message = error_message(&mds_file(0, &TRACKS, name, false));
            assert!(message.contains("no readable name"), "{message}");
        }
    }

    #[test]
    fn several_sessions_give_a_defect() {
        let mut content = cd_file(&TRACKS);
        // The second session has the second track.
        content[SESSION_COUNT_OFFSET] = 2;
        let blocks = content.len() as u32;
        content[SESSION_BLOCKS_OFFSET..][..4].copy_from_slice(&blocks.to_le_bytes());
        for (end, first_block) in [(3u32, TRACK_BLOCKS), (7, FIRST_TRACK + TRACK_BLOCK_SIZE)] {
            let block_count = if end == 3 { 2 } else { 1 };
            content.extend([0; 4]);
            content.extend(end.to_le_bytes());
            content.extend([1, 0, block_count, 0, 1, 0, 2, 0, 0, 0, 0, 0]);
            content.extend((first_block as u32).to_le_bytes());
        }
        let image = CdImage::from_mds(&content, cd_data()).unwrap();
        assert_layout(&image, &[(1, 0, 0, 3, false), (2, 3, 5, 2, false)]);
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("2 sessions"), "{message}");
    }

    /// Appends a list with additional blocks to an MDS file. Each block has a type and LBAs.
    fn add_blocks(content: &mut Vec<u8>, blocks: &[(u32, &[u32])]) {
        let list = content.len();
        content[ADDITIONAL_BLOCKS_OFFSET..][..4].copy_from_slice(&(list as u32).to_le_bytes());
        let mut block_offset = list + 4 + blocks.len() * 4;
        content.extend((blocks.len() as u32).to_le_bytes());
        for (_, sectors) in blocks {
            content.extend((block_offset as u32).to_le_bytes());
            block_offset += UNREADABLE_SECTORS_HEADER_SIZE + sectors.len() * 4;
        }
        for (block_type, sectors) in blocks {
            for field in [*block_type, 7, 1, sectors.len() as u32] {
                content.extend(field.to_le_bytes());
            }
            content.extend(sectors.iter().flat_map(|sector| sector.to_le_bytes()));
        }
    }

    #[test]
    fn unreadable_sectors_are_counted() {
        let unreadable = |blocks: &[(u32, &[u32])]| {
            let mut content = cd_file(&TRACKS);
            add_blocks(&mut content, blocks);
            let image = CdImage::from_mds(&content, cd_data()).unwrap();
            ChdExport::new(&image).unwrap();
            image.unreadable_sectors()
        };
        let expected = |count, first_lba, last_lba| {
            Some(UnreadableSectors {
                count,
                first_lba,
                last_lba,
            })
        };
        assert_eq!(unreadable(&[]), None);
        assert_eq!(unreadable(&[(1, &[1, 2])]), None);
        assert_eq!(unreadable(&[(2, &[])]), None);
        assert_eq!(unreadable(&[(2, &[6])]), expected(1, 6, 6));
        let blocks: [(u32, &[u32]); 3] = [(2, &[2, 1]), (1, &[0]), (2, &[2, 5])];
        assert_eq!(unreadable(&blocks), expected(3, 1, 5));
        // The disc has 7 sectors.
        assert_eq!(unreadable(&[(2, &[1, 7])]), None);
    }

    #[test]
    fn a_damaged_list_of_unreadable_sectors_has_no_effect() {
        let mut content = cd_file(&TRACKS);
        let list = content.len();
        add_blocks(&mut content, &[(2, &[1, 2]), (2, &[3])]);
        assert_eq!(read_unreadable_sectors(&content), Some(vec![1, 2, 3]));
        for offset in [
            ADDITIONAL_BLOCKS_OFFSET,
            list,
            list + 4,
            list + 12 + 12,
            list + 12 + 24 + 12,
        ] {
            for value in [u32::MAX, content.len() as u32 - 3] {
                let mut content = content.clone();
                content[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
                assert_eq!(read_unreadable_sectors(&content), None, "offset {offset}");
                let image = CdImage::from_mds(&content, cd_data()).unwrap();
                assert_eq!(image.unreadable_sectors(), None);
            }
        }
        for length in list + 1..content.len() {
            assert_eq!(read_unreadable_sectors(&content[..length]), None);
        }

        // Many offsets name the same block.
        let sectors = [1; 100];
        let mut content = cd_file(&TRACKS);
        let blocks = [(2, sectors.as_slice()); 100];
        let list = content.len();
        add_blocks(&mut content, &blocks);
        let first_block = content[list + 4..list + 8].to_vec();
        for offset in content[list + 4..list + 404].as_chunks_mut::<4>().0 {
            offset.copy_from_slice(&first_block);
        }
        content.truncate(list + 404 + UNREADABLE_SECTORS_HEADER_SIZE + 400);
        assert_eq!(read_unreadable_sectors(&content), None);
    }

    /// Verifies that subchannel data without a position in any sector has no effect.
    #[test]
    fn useless_subcode_is_dropped() {
        let track = TestTrack {
            subchannel_type: SUBCHANNEL_RAW,
            sector_size: 2448,
            ..TRACKS[0]
        };
        let mut data = stored_sectors(1..4, SectorLayout::Audio, true);
        for sector in data.as_chunks_mut::<2448>().0 {
            sector[2352..].fill(0);
        }
        let image = CdImage::from_mds(&cd_file(&[track]), data).unwrap();
        assert_raw_sectors(&image, &[1, 2, 3]);
        assert!(!image.has_subchannel());
        ChdExport::new(&image).unwrap();
    }

    #[test]
    fn a_short_data_file_has_a_defect() {
        let data = cd_data()[..4 * 2352].to_vec();
        let image = CdImage::from_mds(&cd_file(&TRACKS), data).unwrap();
        assert_eq!(image.total_sectors(), 7);
        assert_eq!(image.first_unreadable_sector(0), 6);
        let message = ChdExport::new(&image).unwrap_err().to_string();
        assert!(message.contains("LBA 6 of track 2"), "{message}");
    }

    #[test]
    fn unsupported_and_damaged_files_are_refused() {
        let second_track = FIRST_TRACK + TRACK_BLOCK_SIZE;
        let extra_block = second_track + TRACK_BLOCK_SIZE;
        for (offset, value, expected) in [
            (0, 0, "signature of an MDS file"),
            (VERSION_OFFSET, 2, "version 2.3, which can be encrypted"),
            (MEDIUM_OFFSET, 0x40, "medium type 0x40"),
            (SESSION_COUNT_OFFSET, 0, "no tracks found"),
            (SESSION_BLOCKS_OFFSET + 3, 0xFF, "lacks its data"),
            (0x58 + 4, 8, "session ends at LBA 8"),
            (0x58 + 10, 0, "no tracks found"),
            (0x58 + 23, 0xFF, "lacks its data"),
            (FIRST_TRACK, 0xA8, "track 1 has the mode 0xa8"),
            (FIRST_TRACK + 1, 1, "unsupported subchannel type 0x01"),
            (FIRST_TRACK + 16, 0, "with 2304 bytes per sector"),
            (FIRST_TRACK + 48, 2, "2 data files"),
            (second_track + 4, 1, "track 1 follows track 1"),
            (second_track + 15, 0xFF, "lacks its data"),
            (second_track + 40, 0, "of the data file"),
            (second_track + 55, 0xFF, "lacks its data"),
            (extra_block + 8, 3, "before it ends at LBA 3"),
            (extra_block + 8, 1, "before it ends at LBA 3"),
        ] {
            let mut content = cd_file(&TRACKS);
            content[offset] = value;
            let message = error_message(&content);
            assert!(message.contains(expected), "offset {offset}: {message}");
        }
        let content = cd_file(&TRACKS);
        for length in 0..content.len() - b"*.mdf\0".len() {
            error_message(&content[..length]);
        }
    }

    /// Verifies that repeated session blocks do not collect tracks without a limit.
    #[test]
    fn the_number_of_tracks_has_a_limit() {
        let track = TestTrack {
            start_lba: 0,
            ..TRACKS[1]
        };
        let message = error_message(&cd_file(&[track; 100]));
        assert!(message.contains("more than 99 tracks"), "{message}");
    }

    #[test]
    fn the_name_of_the_data_file_has_a_limited_length() {
        for is_utf16 in [false, true] {
            let content = mds_file(0, &TRACKS, &[b'a'; 4 << 20], is_utf16);
            let (allocated, mds) = count_allocated_bytes(|| parse_mds(&content));
            let length = mds.unwrap().data_file_name.len();
            assert!(length <= 2 * MAX_FILE_NAME_SIZE, "{length} bytes");
            assert!(allocated < 2 << 20, "{allocated} bytes");
        }
    }
}
