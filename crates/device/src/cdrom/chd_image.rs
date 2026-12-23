//! CHD images: the tracks of the disc and the decoding of the hunks.
//!
//! A CHD file holds the frames of the disc in hunks. The frames of the tracks without their
//! padding are the data of the disc. The part of a track in a hunk is a piece. Each piece has an
//! own range in the data, and several threads fill the pieces at the same time. One thread at a
//! time reads the stored bytes of the next hunks, in the order of the hunks. Each stored hunk is
//! decoded once for all hunks that repeat it.

use std::{
    io::{Read, Seek, SeekFrom},
    iter::Peekable,
    ops::Range,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    thread,
};

use chd::{ChdError, ChdImage, FRAME_SIZE, Hunk, HunkDecoder, SUBCODE_SIZE, SubcodeType};

use super::{
    CdError, Track,
    sheet::{DiscSheet, IndexPosition, SectorLayout, SheetTrack, session_defect},
    subchannel::{SUBCHANNEL_BYTES_PER_SECTOR, deinterleave, holds_any_position},
};

/// Largest number of bytes that one read takes from the file. A larger hunk is read alone.
const READ_SIZE: u64 = 256 * 1024;

/// Largest number of decoded bytes of the hunks of one read. A larger hunk is read alone.
const DECODED_SIZE: usize = 1024 * 1024;

/// Number of decoded bytes that are worth an additional thread.
const BYTES_PER_THREAD: usize = 1024 * 1024;

const _: () = assert!(SUBCODE_SIZE == SUBCHANNEL_BYTES_PER_SECTOR);

/// Returns the sector layout of a track.
fn sector_layout(track: &chd::Track) -> Result<SectorLayout, CdError> {
    let unsupported = |name: &str| {
        Err(CdError::UnsupportedFormat(format!(
            "track {} has the unsupported type {name}",
            track.number
        )))
    };
    match track.track_type {
        chd::TrackType::Mode1 => Ok(SectorLayout::Cooked),
        chd::TrackType::Mode2Form1 => Ok(SectorLayout::CookedMode2),
        chd::TrackType::Mode1Raw => Ok(SectorLayout::RawMode1),
        chd::TrackType::Mode2Raw => Ok(SectorLayout::RawMode2),
        chd::TrackType::Audio => Ok(SectorLayout::Audio),
        chd::TrackType::Mode2 => unsupported("MODE2"),
        chd::TrackType::Mode2Form2 => unsupported("MODE2_FORM2"),
        chd::TrackType::Mode2FormMix => unsupported("MODE2_FORM_MIX"),
    }
}

/// Returns the track list of a CHD file and the length of its data. The indices count the frames
/// of the tracks without their padding.
pub(super) fn chd_sheet(image: &ChdImage) -> Result<(DiscSheet, u64), CdError> {
    let mut tracks = Vec::with_capacity(image.tracks().len());
    let mut next_sector = 0;
    let mut data_length = 0;
    for track in image.tracks() {
        let sector_layout = sector_layout(track)?;
        let position = |sector| IndexPosition {
            file_index: 0,
            sector,
        };
        let pregap = track.pregap;
        let (index00, index01, pregap_sectors) = if pregap.is_stored {
            let index01 = position(next_sector + pregap.frames);
            (Some(position(next_sector)), index01, 0)
        } else {
            // The pregap of the first track lies outside of the LBA range.
            let missing_sectors = if tracks.is_empty() { 0 } else { pregap.frames };
            (None, position(next_sector), missing_sectors)
        };
        tracks.push(SheetTrack {
            number: track.number,
            sector_layout,
            index00,
            index01,
            pregap_sectors,
            postgap_sectors: track.postgap_frames,
        });
        next_sector += track.frames;
        data_length += u64::from(track.frames) * u64::from(sector_layout.sector_size());
    }
    let session_count = image
        .tracks()
        .last()
        .map_or(1, |track| track.session.into());
    let sheet = DiscSheet {
        files: Vec::new(),
        tracks,
        declared_length: None,
        defect: session_defect(session_count),
    };
    Ok((sheet, data_length))
}

/// The frames of one track in one hunk, with their place on the disc.
struct Piece<'a> {
    /// Index of the stored hunk that holds the frames.
    source: u32,
    /// Number of the first frame in the hunk.
    first_frame: u32,
    sector_layout: SectorLayout,
    subcode_type: SubcodeType,
    /// The place of the sector data.
    data: &'a mut [u8],
    /// The place of the subchannel data. It is empty for a track without subcode.
    subchannel: &'a mut [u8],
}

impl Piece<'_> {
    /// Fills the piece from the frames of the decoded hunk. The stored audio samples are big
    /// endian. The cooked subcode has the layout of a SUB file.
    fn fill(&mut self, hunk_frames: &[u8]) {
        let sector_size = usize::from(self.sector_layout.sector_size());
        let frames = &hunk_frames.as_chunks::<FRAME_SIZE>().0[self.first_frame as usize..];
        for (sector, frame) in self.data.chunks_exact_mut(sector_size).zip(frames) {
            let stored = &frame[..sector_size];
            match self.sector_layout {
                SectorLayout::Cooked
                | SectorLayout::CookedMode2
                | SectorLayout::RawMode1
                | SectorLayout::RawMode2 => {
                    sector.copy_from_slice(stored);
                }
                SectorLayout::Audio => {
                    let samples = sector.as_chunks_mut::<2>().0;
                    for (sample, &[high, low]) in samples.iter_mut().zip(stored.as_chunks().0) {
                        *sample = [low, high];
                    }
                }
            }
        }
        let sectors = self.subchannel.as_chunks_mut::<SUBCODE_SIZE>().0;
        for (sector, frame) in sectors.iter_mut().zip(frames) {
            let Some(subcode) = frame[sector_size..].first_chunk::<SUBCODE_SIZE>() else {
                continue;
            };
            *sector = match self.subcode_type {
                SubcodeType::None => continue,
                SubcodeType::Cooked => *subcode,
                SubcodeType::Raw => deinterleave(subcode),
            };
        }
    }
}

/// Splits the data and the subchannel data of the disc into the pieces of all tracks. The pieces
/// are in the order of their stored hunks.
fn split_into_pieces<'a>(
    image: &ChdImage,
    tracks: &[Track],
    mut data: &'a mut [u8],
    mut subchannel: &'a mut [u8],
) -> Vec<Piece<'a>> {
    let frames_per_hunk = image.frames_per_hunk();
    let mut pieces = Vec::with_capacity(image.hunk_count() as usize + tracks.len());
    let mut subchannel_lba = 0;
    for (stored_track, track) in image.tracks().iter().zip(tracks) {
        let sector_size = usize::from(track.sector_size);
        let (mut lba, _) = track.stored_start();
        let mut frame = stored_track.first_frame;
        let end = frame + stored_track.frames;
        while frame < end {
            let first_frame = frame % frames_per_hunk;
            let count = (frames_per_hunk - first_frame).min(end - frame);
            let hunk = image.hunk(frame / frames_per_hunk);
            let piece_data = data.split_off_mut(..count as usize * sector_size);
            let piece_subchannel = match stored_track.subcode_type {
                SubcodeType::None => Some(Default::default()),
                SubcodeType::Cooked | SubcodeType::Raw => {
                    let gap_length = (lba - subchannel_lba) as usize * SUBCODE_SIZE;
                    subchannel_lba = lba + count;
                    subchannel
                        .split_off_mut(..gap_length)
                        .and_then(|_| subchannel.split_off_mut(..count as usize * SUBCODE_SIZE))
                }
            };
            pieces.push(Piece {
                source: hunk
                    .expect("the file holds all frames of its tracks")
                    .source(),
                first_frame,
                sector_layout: track.sector_layout,
                subcode_type: stored_track.subcode_type,
                data: piece_data.expect("the data has the length of all tracks"),
                subchannel: piece_subchannel.expect("the subchannel data covers the disc"),
            });
            frame += count;
            lba += count;
        }
    }
    pieces.sort_unstable_by_key(|piece| piece.source);
    pieces
}

/// A stored hunk with all pieces that take their frames from it.
struct Job<'p, 'a> {
    hunk: Hunk,
    /// The place of the stored bytes in the buffer of the thread.
    stored_range: Range<usize>,
    pieces: &'p mut [Piece<'a>],
}

/// The file and the hunks that no thread has taken yet.
struct Queue<'i, F, G: Iterator> {
    image: &'i ChdImage,
    file: F,
    /// The pieces of each stored hunk in the order of the hunks.
    groups: Peekable<G>,
    /// The failed hunk with the lowest index.
    failure: Option<(u32, ChdError)>,
}

impl<'p, 'a: 'p, F: Read + Seek, G: Iterator<Item = &'p mut [Piece<'a>]>> Queue<'_, F, G> {
    /// Takes the next hunks and reads their stored bytes with one read. `jobs` stays empty at the
    /// end and after a failure.
    fn take_jobs(&mut self, jobs: &mut Vec<Job<'p, 'a>>, stored: &mut Vec<u8>) {
        jobs.clear();
        if self.failure.is_some() {
            return;
        }
        let mut read_range = 0..0;
        while (jobs.is_empty() || (jobs.len() + 1) * self.image.hunk_size() <= DECODED_SIZE)
            && let Some(source) = self.groups.peek().map(|pieces| pieces[0].source)
        {
            let hunk = self.image.hunk(source).expect("the source is a hunk");
            let range = hunk.stored_range();
            let stored_range = if range.is_empty() {
                0..0
            } else {
                if read_range.is_empty() {
                    read_range = range.clone();
                } else if range.start >= read_range.end && range.end - read_range.start <= READ_SIZE
                {
                    read_range.end = range.end;
                } else {
                    break;
                }
                let offset = |position| (position - read_range.start) as usize;
                offset(range.start)..offset(range.end)
            };
            jobs.extend(self.groups.next().map(|pieces| Job {
                hunk,
                stored_range,
                pieces,
            }));
        }

        let Some(first_hunk) = jobs.first().map(|job| job.hunk.index()) else {
            return;
        };
        stored.resize((read_range.end - read_range.start) as usize, 0);
        let result = self
            .file
            .seek(SeekFrom::Start(read_range.start))
            .and_then(|_| self.file.read_exact(stored));
        if let Err(error) = result {
            jobs.clear();
            self.fail(first_hunk, error.into());
        }
    }

    /// Records a failed hunk. The failure of the hunk with the lowest index remains.
    fn fail(&mut self, hunk: u32, error: ChdError) {
        if self.failure.as_ref().is_none_or(|&(first, _)| hunk < first) {
            self.failure = Some((hunk, error));
        }
    }
}

/// Locks a queue.
fn lock<T>(queue: &Mutex<T>) -> MutexGuard<'_, T> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Decodes hunks until the queue is empty or a hunk fails.
///
/// `failed_hunk` is the lowest index of a failed hunk. All hunks below it are still decoded, and
/// the reported failure is the same for every order of the threads.
fn decode_jobs<'p, 'a: 'p, F: Read + Seek, G: Iterator<Item = &'p mut [Piece<'a>]>>(
    image: &ChdImage,
    queue: &Mutex<Queue<'_, F, G>>,
    failed_hunk: &AtomicU32,
) {
    let mut decoder = HunkDecoder::new(image);
    let mut frames = vec![0; image.hunk_size()];
    let mut stored = Vec::new();
    let mut jobs = Vec::new();
    loop {
        lock(queue).take_jobs(&mut jobs, &mut stored);
        if jobs.is_empty() {
            return;
        }
        for job in jobs.drain(..) {
            let index = job.hunk.index();
            if index > failed_hunk.load(Ordering::Relaxed) {
                return;
            }
            if let Err(error) = decoder.decode(&job.hunk, &stored[job.stored_range], &mut frames) {
                failed_hunk.fetch_min(index, Ordering::Relaxed);
                lock(queue).fail(index, error);
                return;
            }
            for piece in job.pieces {
                piece.fill(&frames);
            }
        }
    }
}

/// Decodes the data of the disc and its subchannel data. `tracks` holds the tracks of the image
/// with their place on the disc. The result has no subchannel data when no sector has a valid
/// position in the Q channel.
pub(super) fn decode_disc(
    file: impl Read + Seek + Send,
    image: &ChdImage,
    tracks: &[Track],
    data_length: u64,
    total_sectors: u32,
    maximum_threads: usize,
) -> Result<(Vec<u8>, Option<Vec<u8>>), ChdError> {
    let has_subcode = image
        .tracks()
        .iter()
        .any(|track| track.subcode_type != SubcodeType::None);
    let subchannel_sectors = if has_subcode { total_sectors } else { 0 };
    let mut data = vec![0; data_length as usize];
    let mut subchannel = vec![0; subchannel_sectors as usize * SUBCHANNEL_BYTES_PER_SECTOR];

    let mut pieces = split_into_pieces(image, tracks, &mut data, &mut subchannel);
    let is_same_hunk = |left: &Piece, right: &Piece| left.source == right.source;
    let stored_hunks = pieces.chunk_by(is_same_hunk).count();
    let useful_threads = (stored_hunks * image.hunk_size()).div_ceil(BYTES_PER_THREAD);
    let queue = Mutex::new(Queue {
        image,
        file,
        groups: pieces.chunk_by_mut(is_same_hunk).peekable(),
        failure: None,
    });
    let failed_hunk = AtomicU32::new(u32::MAX);
    thread::scope(|scope| {
        for _ in 1..useful_threads.min(maximum_threads) {
            let worker = || decode_jobs(image, &queue, &failed_hunk);
            // The present thread decodes all hunks that no other thread takes.
            if thread::Builder::new().spawn_scoped(scope, worker).is_err() {
                break;
            }
        }
        decode_jobs(image, &queue, &failed_hunk);
    });
    let queue = queue.into_inner().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, error)) = queue.failure {
        return Err(error);
    }

    let holds_position = holds_any_position(&subchannel);
    Ok((data, holds_position.then_some(subchannel)))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Cursor},
        num::NonZero,
        path::Path,
    };

    use common::temporary::TemporaryFolder;

    use super::{
        super::{
            CdImage, ChdCodecs, ChdExport, TrackType, load_cd_image, subchannel::sub_q_crc,
            tests::assert_layout,
        },
        *,
    };
    use crate::scsi::cdrom::sub_channel_position_payload;

    /// A disc with tracks of all supported layouts from `chdman`. A hunk has two frames.
    const DISC: &[u8] = include_bytes!("../../tests/fixture/disc.chd");

    /// The sheet of [`DISC`].
    const DISC_SHEET: &str = "FILE \"disc.bin\" BINARY
  TRACK 01 MODE1/2048
    INDEX 01 00:00:00
  TRACK 02 MODE2/2352
    INDEX 01 00:00:09
  TRACK 03 AUDIO
    INDEX 00 00:00:14
    INDEX 01 00:00:16
  TRACK 04 AUDIO
    PREGAP 00:00:02
    INDEX 01 00:00:20
    POSTGAP 00:00:03
  TRACK 05 MODE1/2352
    INDEX 01 00:00:23
";

    /// An audio track with 24 hunks of 104 frames from `chdman`.
    const LARGE_DISC: &[u8] = include_bytes!("../../tests/fixture/large.chd");

    /// A crafted file with a compressed hunk that has a stored length of 0.
    const EMPTY_HUNK: &[u8] = include_bytes!("../../tests/fixture/empty_hunk.chd");

    /// The sheet of [`LARGE_DISC`].
    const LARGE_SHEET: &str =
        "FILE \"large.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n";

    /// Number of bytes in front of the first hunk of [`build_chd`] without the metadata.
    const HEADER_LENGTH: usize = 124;

    /// Returns a sector with a text that names it.
    fn text_sector(number: usize, size: usize) -> Vec<u8> {
        let text = format!("The sector {number} of the disc. ");
        text.bytes().cycle().take(size).collect()
    }

    /// A file with a byte that cannot be read.
    struct FaultyFile<'a> {
        file: Cursor<&'a [u8]>,
        /// The position of the byte.
        fault: u64,
        /// The text of the error. Without a text the read ends in front of the byte.
        error: Option<&'static str>,
    }

    impl Read for FaultyFile<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let position = self.file.position();
            let end = position + buffer.len() as u64;
            if !(position..end).contains(&self.fault) {
                return self.file.read(buffer);
            }
            let readable = (self.fault - position) as usize;
            match self.error {
                Some(text) if readable == 0 => Err(io::Error::other(text)),
                Some(_) | None => self.file.read(&mut buffer[..readable]),
            }
        }
    }

    impl Seek for FaultyFile<'_> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.file.seek(position)
        }
    }

    /// Exchanges the two bytes of each sample.
    fn swap_bytes(bytes: &[u8]) -> Vec<u8> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[first, second]| [second, first])
            .collect()
    }

    /// Returns the data file of [`DISC_SHEET`]. The audio sectors 16 and 17 have the frames of the
    /// sectors 0 and 1, and the data sectors 23 and 24 have the frames of the sectors 9 and 10.
    fn disc_data() -> Vec<u8> {
        let mut sectors: Vec<Vec<u8>> = (0..31)
            .map(|number| text_sector(number, if number < 9 { 2048 } else { 2352 }))
            .collect();
        for index in 0..2 {
            let mut frame = sectors[index].clone();
            frame.resize(2352, 0);
            sectors[16 + index] = swap_bytes(&frame);
            sectors[23 + index] = sectors[9 + index].clone();
        }
        sectors.concat()
    }

    /// Returns the data file of [`LARGE_SHEET`].
    fn large_data() -> Vec<u8> {
        (0..24 * 104 * 2352)
            .map(|index| (index / (104 * 2352) * 7 + index % 50) as u8)
            .collect()
    }

    /// Builds a CHD file without compression from metadata entries and frames. A hunk has five
    /// frames.
    fn build_chd(entries: &[([u8; 4], &str)], frames: &[[u8; FRAME_SIZE]]) -> Vec<u8> {
        const HUNK_SIZE: usize = 5 * FRAME_SIZE;
        let hunk_count = frames.len().div_ceil(5);
        let map_offset = HEADER_LENGTH;
        let metadata_offset = map_offset + hunk_count * 4;

        let mut file = b"MComprHD".to_vec();
        file.extend(124u32.to_be_bytes());
        file.extend(5u32.to_be_bytes());
        file.extend([0; 16]);
        file.extend(((frames.len() * FRAME_SIZE) as u64).to_be_bytes());
        file.extend((map_offset as u64).to_be_bytes());
        file.extend((metadata_offset as u64).to_be_bytes());
        file.extend((HUNK_SIZE as u32).to_be_bytes());
        file.extend((FRAME_SIZE as u32).to_be_bytes());
        file.resize(HEADER_LENGTH, 0);
        for hunk in 1..=hunk_count {
            file.extend((hunk as u32).to_be_bytes());
        }
        for (index, (tag, text)) in entries.iter().enumerate() {
            let next = if index + 1 < entries.len() {
                file.len() + 16 + text.len()
            } else {
                0
            };
            file.extend(tag);
            file.extend((text.len() as u32).to_be_bytes());
            file.extend((next as u64).to_be_bytes());
            file.extend(text.as_bytes());
        }
        assert!(file.len() <= HUNK_SIZE);
        file.resize(HUNK_SIZE, 0);
        file.extend(frames.as_flattened());
        file.resize((hunk_count + 1) * HUNK_SIZE, 0);
        file
    }

    /// Loads the file of [`build_chd`] with track entries.
    fn load_tracks(texts: &[&str], frames: &[[u8; FRAME_SIZE]]) -> Result<CdImage, CdError> {
        let entries: Vec<_> = texts.iter().map(|&text| (*b"CHT2", text)).collect();
        CdImage::from_chd(Cursor::new(build_chd(&entries, frames)))
    }

    /// Returns frames whose sector data starts with the number of the frame and 0xEE.
    fn numbered_frames(count: u8) -> Vec<[u8; FRAME_SIZE]> {
        (0..count)
            .map(|number| {
                let mut frame = [0; FRAME_SIZE];
                frame[..2].copy_from_slice(&[number, 0xEE]);
                frame
            })
            .collect()
    }

    /// Returns the first two bytes of all sectors.
    fn sector_starts(image: &CdImage) -> Vec<[u8; 2]> {
        let mut sector = [0; 2352];
        (0..image.total_sectors())
            .map(|lba| {
                assert_eq!(image.read_sector_raw(lba, &mut sector), Some(2352));
                [sector[0], sector[1]]
            })
            .collect()
    }

    /// Asserts that two images have the same tracks and the same data.
    fn assert_same_disc(image: &CdImage, expected: &CdImage) {
        assert_eq!(
            format!("{:?}", image.tracks()),
            format!("{:?}", expected.tracks())
        );
        assert_eq!(image.total_sectors(), expected.total_sectors());
        assert!(image.data == expected.data);
        assert_eq!(image.identity_structure(), expected.identity_structure());
    }

    /// Returns a Q channel with a position and a valid CRC.
    fn position_block(number: u8) -> [u8; 12] {
        let mut block = [0x41, 0x07, 0x03, 0, 0, number, 0, 0, 0x02, number, 0, 0];
        let crc = sub_q_crc(&block[..10]);
        block[10..].copy_from_slice(&crc);
        block
    }

    #[test]
    fn a_chd_file_has_the_disc_of_its_cue_sheet() {
        let expected = CdImage::from_cue(DISC_SHEET, disc_data()).unwrap();
        let image = CdImage::from_chd(Cursor::new(DISC)).unwrap();
        assert_same_disc(&image, &expected);
        assert!(!image.has_subchannel());

        // The hunks of the tracks 3 and 5 repeat the ones of the tracks 1 and 2.
        let chd = ChdImage::open(&mut Cursor::new(DISC)).unwrap();
        for (track, sector, source) in [(2, 2, 0), (4, 0, 12)] {
            let hunk = (chd.tracks()[track].first_frame + sector) / chd.frames_per_hunk();
            assert_eq!(chd.hunk(hunk).unwrap().source(), source / 2);
        }
    }

    /// Verifies that an export has the SHA-1 of the frames and the SHA-1 of the file from `chdman`.
    #[test]
    fn an_export_has_the_checksums_of_the_file_from_chdman() {
        let disc = CdImage::from_cue(DISC_SHEET, disc_data()).unwrap();
        let mut file = Cursor::new(Vec::new());
        ChdExport::new(&disc)
            .unwrap()
            .write(
                &mut file,
                ChdCodecs::Small,
                NonZero::<usize>::MIN,
                |_, _| {},
            )
            .unwrap();
        let checksums = 64..104;
        assert_eq!(file.get_ref()[checksums.clone()], DISC[checksums]);
    }

    #[test]
    fn the_number_of_threads_has_no_effect_on_the_data() {
        let expected = CdImage::from_cue(LARGE_SHEET, large_data()).unwrap();
        for threads in [0, 1, 2, 7] {
            let image = CdImage::from_chd_with_threads(Cursor::new(LARGE_DISC), threads).unwrap();
            assert_same_disc(&image, &expected);
        }
    }

    /// Verifies that the damaged hunk with the lowest index is reported in every run.
    #[test]
    fn the_first_damaged_hunk_is_reported() {
        let chd = ChdImage::open(&mut Cursor::new(LARGE_DISC)).unwrap();
        let mut file = LARGE_DISC.to_vec();
        for hunk in [6, 7, 11, 23] {
            let range = chd.hunk(hunk).unwrap().stored_range();
            file[range.start as usize..range.end as usize].fill(0x5A);
        }
        for threads in [1, 2, 8] {
            for _ in 0..10 {
                let error = CdImage::from_chd_with_threads(Cursor::new(&file), threads);
                assert_eq!(
                    error.unwrap_err().to_string(),
                    "The hunk 6 of the CHD file is damaged"
                );
            }
        }
    }

    /// Verifies the error of a read that fails or meets the end of the file after the map was
    /// read. A damaged hunk before the failed read has priority.
    #[test]
    fn a_failed_read_is_reported() {
        let chd = ChdImage::open(&mut Cursor::new(LARGE_DISC)).unwrap();
        let stored_range = |hunk| chd.hunk(hunk).unwrap().stored_range();
        let damaged_file = |hunk| {
            let mut file = LARGE_DISC.to_vec();
            let range = stored_range(hunk);
            file[range.start as usize..range.end as usize].fill(0x5A);
            file
        };
        let damaged_before = damaged_file(2);
        let damaged_after = damaged_file(20);
        let read_error = "The CHD file cannot be read: broken cable";
        for (file, error, expected) in [
            (LARGE_DISC, Some("broken cable"), read_error),
            (LARGE_DISC, None, "The CHD file is incomplete"),
            (&damaged_after, Some("broken cable"), read_error),
            (&damaged_after, None, "The CHD file is incomplete"),
            (
                &damaged_before,
                Some("broken cable"),
                "The hunk 2 of the CHD file is damaged",
            ),
        ] {
            for threads in [1, 2, 8] {
                for _ in 0..10 {
                    let faulty_file = FaultyFile {
                        file: Cursor::new(file),
                        fault: stored_range(13).start + 1,
                        error,
                    };
                    let result = CdImage::from_chd_with_threads(faulty_file, threads);
                    assert_eq!(result.unwrap_err().to_string(), expected);
                }
            }
        }
    }

    #[test]
    fn a_hunk_without_stored_bytes_gives_an_error() {
        let error = CdImage::from_chd(Cursor::new(EMPTY_HUNK)).unwrap_err();
        assert_eq!(error.to_string(), "The hunk map of the CHD file is damaged");
    }

    /// Verifies the padding between the tracks, the bytes of a cooked sector and the byte order
    /// of audio.
    #[test]
    fn tracks_with_padding_in_hunks_across_tracks() {
        let image = load_tracks(
            &[
                "TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:5 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE \
                 POSTGAP:0",
                "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:1 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE \
                 POSTGAP:0",
                "TRACK:3 TYPE:MODE2_RAW SUBTYPE:NONE FRAMES:6 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE \
                 POSTGAP:0",
                "TRACK:4 TYPE:MODE2_FORM1 SUBTYPE:NONE FRAMES:2 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE \
                 POSTGAP:0",
            ],
            &numbered_frames(24),
        )
        .unwrap();
        assert_layout(
            &image,
            &[
                (1, 0, 0, 5, false),
                (2, 5, 5, 1, false),
                (3, 6, 6, 6, false),
                (4, 12, 12, 2, false),
            ],
        );
        assert_eq!(image.data.len(), 7 * 2048 + 7 * 2352);
        let mut user_data = [0; 2048];
        for (lba, number) in [(0, 0), (4, 4), (12, 20), (13, 21)] {
            assert_eq!(image.read_sector(lba, &mut user_data), Some(2048));
            assert_eq!(user_data[..2], [number, 0xEE]);
        }
        assert_eq!(image.read_sector(5, &mut user_data), None);
        assert_eq!(sector_starts(&image)[5], [0xEE, 8]);
        assert_eq!(
            sector_starts(&image)[6..12].concat(),
            [12, 0xEE, 13, 0xEE, 14, 0xEE, 15, 0xEE, 16, 0xEE, 17, 0xEE]
        );
    }

    #[test]
    fn gaps_with_and_without_stored_frames() {
        let track = |number, frames, pregap, pregap_type, postgap| {
            format!(
                "TRACK:{number} TYPE:MODE1_RAW SUBTYPE:NONE FRAMES:{frames} PREGAP:{pregap} \
                 PGTYPE:{pregap_type} PGSUB:NONE POSTGAP:{postgap}"
            )
        };
        let load = |first: String| {
            let texts = [
                first,
                track(2, 4, 3, "MODE1", 0),
                track(3, 4, 1, "VMODE1_RAW", 0),
            ];
            load_tracks(&texts.each_ref().map(String::as_str), &numbered_frames(12)).unwrap()
        };
        let numbers = |image: &CdImage| -> Vec<u8> {
            let is_stored = |start: &[u8; 2]| start[1] == 0xEE;
            let starts = sector_starts(image);
            starts
                .iter()
                .map(|start| if is_stored(start) { start[0] } else { 0xFF })
                .collect()
        };

        let image = load(track(1, 3, 150, "MODE1", 2));
        assert_layout(
            &image,
            &[
                (1, 0, 0, 3, false),
                (2, 5, 8, 4, false),
                (3, 12, 13, 3, true),
            ],
        );
        assert_eq!(image.track(1).unwrap().postgap_sectors, 2);
        assert_eq!(
            numbers(&image),
            [
                0, 1, 2, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 4, 5, 6, 7, 8, 9, 10, 11
            ]
        );

        let image = load(track(1, 3, 2, "VMODE1_RAW", 0));
        assert_layout(
            &image,
            &[
                (1, 0, 2, 1, true),
                (2, 3, 6, 4, false),
                (3, 10, 11, 3, true),
            ],
        );
        assert_eq!(
            numbers(&image),
            [0, 1, 2, 0xFF, 0xFF, 0xFF, 4, 5, 6, 7, 8, 9, 10, 11]
        );
    }

    /// Verifies both forms of the subcode, zero bytes for all sectors without subcode, and the
    /// computed position of these sectors.
    #[test]
    fn subcode_gives_the_subchannel_data_of_the_disc() {
        let mut frames = numbered_frames(16);
        for (number, frame) in frames.iter_mut().enumerate() {
            let position = position_block(number as u8);
            if number < 4 {
                frame[2048 + 12..2048 + 24].copy_from_slice(&position);
                frame[2048 + 95] = 0x99;
            } else if number >= 8 {
                for index in 0..96 {
                    let q_bit = position[index / 8] >> (7 - index % 8) & 1;
                    let w_bit = u8::from(index >= 88) & (0x99 >> (7 - index % 8));
                    frame[2352 + index] = q_bit << 6 | w_bit;
                }
            }
        }
        let texts = [
            "TRACK:1 TYPE:MODE1 SUBTYPE:RW FRAMES:3 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:1",
            "TRACK:2 TYPE:AUDIO SUBTYPE:NONE FRAMES:2 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0",
            "TRACK:3 TYPE:AUDIO SUBTYPE:RW_RAW FRAMES:7 PREGAP:2 PGTYPE:MODE1 PGSUB:NONE POSTGAP:0",
        ];
        let image = load_tracks(&texts, &frames).unwrap();
        let expected_numbers = [
            Some(0),
            Some(1),
            Some(2),
            None,
            None,
            None,
            None,
            None,
            Some(8),
            Some(9),
            Some(10),
            Some(11),
            Some(12),
            Some(13),
            Some(14),
        ];
        assert_eq!(image.total_sectors(), expected_numbers.len() as u32);
        let subchannel = image.subchannel.as_ref().unwrap();
        assert_eq!(subchannel.len(), expected_numbers.len() * 96);
        for (lba, number) in expected_numbers.into_iter().enumerate() {
            let mut expected = [0; 96];
            if let Some(number) = number {
                expected[12..24].copy_from_slice(&position_block(number));
                expected[95] = 0x99;
            }
            assert_eq!(subchannel[lba * 96..][..96], expected, "LBA {lba}");

            let payload =
                sub_channel_position_payload(Some(&image), lba as u32, 0x13, false, false);
            let track = image.track_with_pregap_for_lba(lba as u32).unwrap();
            let track_number = if number.is_some() { 7 } else { track.number };
            assert_eq!(payload[6], track_number, "LBA {lba}");
        }

        let silent = load_tracks(&texts, &numbered_frames(16)).unwrap();
        assert!(!silent.has_subchannel());
        assert_eq!(silent.total_sectors(), image.total_sectors());
    }

    #[test]
    fn track_types_without_support_give_an_error() {
        for name in ["MODE2", "MODE2_FORM2", "MODE2_FORM_MIX"] {
            let track = format!("TRACK:2 TYPE:{name} SUBTYPE:NONE FRAMES:1");
            let entries = [
                (*b"CHTR", "TRACK:1 TYPE:AUDIO SUBTYPE:NONE FRAMES:4"),
                (*b"CHTR", track.as_str()),
            ];
            let error = CdImage::from_chd(Cursor::new(build_chd(&entries, &numbered_frames(8))));
            assert_eq!(
                error.unwrap_err().to_string(),
                format!("unsupported format: track 2 has the unsupported type {name}")
            );
        }
    }

    /// Verifies the description of a loaded file and the path in the text of each error.
    #[test]
    fn load_describes_the_disc_and_names_the_file_of_an_error() {
        let folder = TemporaryFolder::new("chd-load");
        let load = |bytes: &[u8]| {
            let path = folder.write_file("disc.CHD", bytes);
            (load_cd_image(&path), path.display().to_string())
        };
        let (result, path) = load(DISC);
        let (image, description) = result.unwrap();
        assert_eq!(description, "disc.CHD (5 tracks, 36 sectors, CHD)");
        assert_eq!(image.track(1).unwrap().track_type, TrackType::Data);
        let expected_path = save_state::MediaSourcePath::from_path(Path::new(&path));
        assert_eq!(image.source_path(), Some(&expected_path));

        let mut frame = [0; FRAME_SIZE];
        frame[2352 + 12..2352 + 24].copy_from_slice(&position_block(1));
        let track = [(*b"CHTR", "TRACK:1 TYPE:AUDIO SUBTYPE:RW FRAMES:4")];
        let (result, _) = load(&build_chd(&track, &[frame; 4]));
        assert_eq!(result.unwrap().1, "disc.CHD (1 tracks, 4 sectors, CHD+SUB)");

        let gd_rom = build_chd(&[(*b"CHGD", "TRACK:1")], &numbered_frames(4));
        let mut old_version = DISC.to_vec();
        old_version[15] = 4;
        for (file, cause) in [
            (gd_rom.as_slice(), "holds a GD-ROM"),
            (&old_version, "version 4"),
            (&DISC[..DISC.len() - 1], "is incomplete"),
            (b"FILE", "is not a CHD file"),
        ] {
            let (result, path) = load(file);
            let error = result.unwrap_err();
            assert!(error.contains(&path) && error.contains(cause), "{error}");
        }
    }
}
