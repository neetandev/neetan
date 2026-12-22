//! The write of a new file.

use std::{
    io::{self, Seek, SeekFrom, Write},
    num::NonZeroUsize,
    ops::ControlFlow,
};

use crate::{
    ChdWriteError, Codec, FRAME_SIZE, Track,
    compressor::{SystemThreads, ThreadStarter, WorkEvent, compress_disc},
    disc::{Disc, HUNK_SIZE},
    header::{CODEC_COUNT, FILE_TAG, HEADER_LENGTH, VERSION},
    map_writer::{HunkRecord, encode_map},
    metadata_writer::{encode_entries, file_sha1, track_entries},
};

/// The codecs for the smallest files. All programs with support for version 5 read them.
pub const DEFAULT_CODECS: [Codec; 3] = [Codec::Lzma, Codec::Deflate, Codec::Flac];

/// The codecs for a fast write and a fast read. Old programs do not know Zstandard.
pub const FAST_CODECS: [Codec; 2] = [Codec::Zstandard, Codec::Flac];

/// The settings of a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteOptions<'a> {
    /// The codecs that the writer tries for each hunk: 1 to 4 different ones. The codec with the
    /// smallest result wins, and the first one of the list for equal sizes.
    pub codecs: &'a [Codec],
    /// Largest number of threads that compress hunks at the same time. One more thread computes the
    /// SHA-1, and the calling thread writes the file. The number has no effect on the file.
    pub thread_count: NonZeroUsize,
}

/// The values of a written file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteSummary {
    /// Number of bytes of the file.
    pub file_size: u64,
    /// The codecs of the list and the number of hunks that each one compressed.
    pub compressed_hunks: Vec<(Codec, u32)>,
    /// Number of hunks that the file holds without compression.
    pub uncompressed_hunks: u32,
    /// Number of hunks that repeat an earlier hunk.
    pub repeated_hunks: u32,
    /// SHA-1 of all frames with the padding of the tracks. The header holds the same value.
    pub raw_sha1: [u8; 20],
}

/// Writes a file with the frames of a disc. [`ChdImage`](crate::ChdImage) reads every written file
/// and gives the same tracks.
///
/// The tracks must have the numbers from 1 and the sessions from 1 in order, at least one frame
/// each, and the first frame at [`Track::end_frame`] of the track before. The sum of their frames is
/// at most [`MAXIMUM_DISC_FRAMES`](crate::MAXIMUM_DISC_FRAMES). A stored pregap is a part of its
/// track. Invalid values give an error before the first write.
///
/// `source` writes a frame of a track. Its arguments are the track, the index of the frame in the
/// track from 0, and the place for the frame. The place holds zero bytes and has the
/// [size of the sector data](crate::TrackType::data_size) of the track plus the
/// [size of its subcode](crate::SubcodeType::data_size). The subcode follows directly after the
/// sector data. The samples of audio are big endian. Several threads call the function at the same
/// time and in any order, and more than once for a frame. It must give the same bytes each time. The
/// writer adds the padding of the tracks.
///
/// `progress` gets the number of finished hunks and the number of all hunks. The first calls have
/// zero finished hunks: one at the start, and more at regular steps while the writer searches for
/// repeated hunks. One call after each finished hunk follows. The function runs on the calling
/// thread. The value [`ControlFlow::Break`] cancels the work at each call.
///
/// `output` must be empty. The file depends only on the tracks, the frames and the list of the
/// codecs. The start of the file is zero until all other bytes are written. After an error no
/// reader accepts an incomplete file.
///
/// The work continues with fewer threads when the system does not start all of them. It ends with
/// [`ChdWriteError::Io`] when the thread of the SHA-1 or all compressing threads do not start.
///
/// # Panics
///
/// Forwards a panic of `source` and `progress` with its payload after the end of all threads.
pub fn write_chd(
    output: &mut (impl Write + Seek + ?Sized),
    tracks: &[Track],
    source: &(impl Fn(&Track, u32, &mut [u8]) + Sync),
    options: &WriteOptions<'_>,
    progress: impl FnMut(u32, u32) -> ControlFlow<()>,
) -> Result<WriteSummary, ChdWriteError> {
    write_with_threads(output, tracks, source, options, &SystemThreads, progress)
}

/// Writes a file like [`write_chd`] with threads from `threads`.
fn write_with_threads(
    output: &mut (impl Write + Seek + ?Sized),
    tracks: &[Track],
    source: &(impl Fn(&Track, u32, &mut [u8]) + Sync),
    options: &WriteOptions<'_>,
    threads: &impl ThreadStarter,
    mut progress: impl FnMut(u32, u32) -> ControlFlow<()>,
) -> Result<WriteSummary, ChdWriteError> {
    let codecs = options.codecs;
    if !is_valid_codec_list(codecs) {
        return Err(ChdWriteError::InvalidCodecList);
    }
    let disc = Disc::new(tracks, source)?;
    let hunk_count = disc.hunk_count();
    let mut report = |finished| match progress(finished, hunk_count) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(()) => Err(ChdWriteError::Cancelled),
    };

    let entries = track_entries(tracks);
    let metadata = encode_entries(&entries, HEADER_LENGTH as u64);
    output.seek(SeekFrom::Start(0))?;
    output.write_all(&[0; HEADER_LENGTH])?;
    output.write_all(&metadata)?;
    let first_offset = (HEADER_LENGTH + metadata.len()) as u64;
    let mut map_offset = first_offset;

    report(0)?;
    let mut records = Vec::with_capacity(hunk_count as usize);
    let handle_event = |event: WorkEvent<'_>| {
        if let WorkEvent::HunkFinished(record, bytes) = event {
            output.write_all(bytes)?;
            map_offset += bytes.len() as u64;
            records.push(record);
        }
        report(records.len() as u32)
    };
    let raw_sha1 = compress_disc(&disc, codecs, options.thread_count, threads, handle_event)?;

    let map = encode_map(&records, HUNK_SIZE as u32, first_offset);
    output.write_all(&map)?;
    let mut header = [0; HEADER_LENGTH];
    header[..8].copy_from_slice(&FILE_TAG);
    header[8..12].copy_from_slice(&(HEADER_LENGTH as u32).to_be_bytes());
    header[12..16].copy_from_slice(&VERSION.to_be_bytes());
    for (place, codec) in header[16..32].as_chunks_mut().0.iter_mut().zip(codecs) {
        *place = codec.tag();
    }
    let logical_size = u64::from(disc.frame_count()) * FRAME_SIZE as u64;
    header[32..40].copy_from_slice(&logical_size.to_be_bytes());
    header[40..48].copy_from_slice(&map_offset.to_be_bytes());
    header[48..56].copy_from_slice(&(HEADER_LENGTH as u64).to_be_bytes());
    header[56..60].copy_from_slice(&(HUNK_SIZE as u32).to_be_bytes());
    header[60..64].copy_from_slice(&(FRAME_SIZE as u32).to_be_bytes());
    header[64..84].copy_from_slice(&raw_sha1);
    header[84..104].copy_from_slice(&file_sha1(&raw_sha1, &entries));
    write_header(output, &header)?;
    Ok(summary(
        codecs,
        &records,
        map_offset + map.len() as u64,
        raw_sha1,
    ))
}

/// Writes the header. The tag at the start of the file comes last and makes the file valid.
fn write_header(
    output: &mut (impl Write + Seek + ?Sized),
    header: &[u8; HEADER_LENGTH],
) -> io::Result<()> {
    let (tag, values) = header.split_at(FILE_TAG.len());
    output.seek(SeekFrom::Start(tag.len() as u64))?;
    output.write_all(values)?;
    output.flush()?;
    output.seek(SeekFrom::Start(0))?;
    output.write_all(tag)?;
    output.flush()
}

/// Returns whether a list has 1 to 4 different codecs.
fn is_valid_codec_list(codecs: &[Codec]) -> bool {
    (1..=CODEC_COUNT).contains(&codecs.len())
        && (1..codecs.len()).all(|index| !codecs[..index].contains(&codecs[index]))
}

/// Counts the hunks of each kind.
fn summary(
    codecs: &[Codec],
    records: &[HunkRecord],
    file_size: u64,
    raw_sha1: [u8; 20],
) -> WriteSummary {
    let mut summary = WriteSummary {
        file_size,
        compressed_hunks: codecs.iter().map(|&codec| (codec, 0)).collect(),
        uncompressed_hunks: 0,
        repeated_hunks: 0,
        raw_sha1,
    };
    for record in records {
        match *record {
            HunkRecord::Compressed { codec, .. } => {
                summary.compressed_hunks[usize::from(codec)].1 += 1;
            }
            HunkRecord::Uncompressed { .. } => summary.uncompressed_hunks += 1,
            HunkRecord::Repeat(_) => summary.repeated_hunks += 1,
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        panic::{AssertUnwindSafe, catch_unwind},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        thread::{self, Scope, ScopedJoinHandle},
    };

    use super::*;
    use crate::{
        ChdImage, SubcodeType, TrackType,
        compressor::{COMPRESS_THREAD_NAME, FINGERPRINT_THREAD_NAME, SHA1_THREAD_NAME},
        disc::FRAMES_PER_HUNK,
        test_image::{Random, decode, test_frames, test_tracks},
    };

    /// Lists with each codec alone, the constant lists, and all codecs.
    const LISTS: [&[Codec]; 7] = [
        &[Codec::Deflate],
        &[Codec::Lzma],
        &[Codec::Zstandard],
        &[Codec::Flac],
        &DEFAULT_CODECS,
        &FAST_CODECS,
        &[Codec::Flac, Codec::Zstandard, Codec::Deflate, Codec::Lzma],
    ];

    /// Returns the settings for a list and a number of threads.
    fn options(codecs: &[Codec], thread_count: usize) -> WriteOptions<'_> {
        WriteOptions {
            codecs,
            thread_count: NonZeroUsize::new(thread_count).unwrap(),
        }
    }

    /// Returns a source that takes the frames of the tracks from their places in the file.
    fn frame_source(frames: &[u8]) -> impl Fn(&Track, u32, &mut [u8]) + Sync {
        |track, frame, output| {
            let start = (track.first_frame + frame) as usize * FRAME_SIZE;
            output.copy_from_slice(&frames[start..start + output.len()]);
        }
    }

    /// Writes a file to memory.
    fn write(
        tracks: &[Track],
        frames: &[u8],
        options: &WriteOptions<'_>,
    ) -> (Vec<u8>, WriteSummary) {
        let mut output = Cursor::new(Vec::new());
        let progress = |_, _| ControlFlow::Continue(());
        let source = frame_source(frames);
        let summary = write_chd(&mut output, tracks, &source, options, progress).unwrap();
        (output.into_inner(), summary)
    }

    /// Returns a track with all kinds of frames, repeated hunks and noise, and its frames.
    fn mixed_disc() -> (Vec<Track>, Vec<u8>) {
        let mut frames = test_frames(40);
        frames.extend_from_within(8 * FRAME_SIZE..24 * FRAME_SIZE);
        let mut random = Random(4);
        frames.extend((0..8 * FRAME_SIZE).map(|_| random.below(256) as u8));
        frames.resize(84 * FRAME_SIZE, 0);
        let tracks = test_tracks(&[(TrackType::Mode1Raw, SubcodeType::Cooked, 84)]);
        (tracks, frames)
    }

    /// Verifies the frames, the tracks and the counts of a file for all lists, and that the number
    /// of threads has no effect.
    #[test]
    fn files_round_trip_with_all_lists() {
        let (tracks, frames) = mixed_disc();
        for codecs in LISTS {
            let (file, summary) = write(&tracks, &frames, &options(codecs, 1));
            let (image, decoded) = decode(&file);
            assert!(decoded == frames, "{codecs:?}");
            assert_eq!(image.tracks(), tracks);
            assert_eq!(image.raw_sha1(), summary.raw_sha1);
            assert_eq!(summary.file_size, file.len() as u64);
            assert_eq!(summary.uncompressed_hunks, 1);
            // The last hunk has 4 frames of the track and zero bytes after them.
            assert_eq!(summary.repeated_hunks, 4);
            let compressed: u32 = summary.compressed_hunks.iter().map(|entry| entry.1).sum();
            assert_eq!(compressed, image.hunk_count() - 5);
            for thread_count in [2, 8] {
                let result = write(&tracks, &frames, &options(codecs, thread_count));
                assert!(result == (file.clone(), summary.clone()), "{codecs:?}");
            }
        }
    }

    /// Verifies tracks of all types with a few frames, with and without subcode.
    #[test]
    fn small_tracks_of_all_types_round_trip() {
        let mut kinds = Vec::new();
        for (index, track_type) in [
            TrackType::Mode1,
            TrackType::Mode1Raw,
            TrackType::Mode2,
            TrackType::Mode2Form1,
            TrackType::Mode2Form2,
            TrackType::Mode2FormMix,
            TrackType::Mode2Raw,
            TrackType::Audio,
        ]
        .into_iter()
        .enumerate()
        {
            for subcode_type in [SubcodeType::None, SubcodeType::Cooked, SubcodeType::Raw] {
                kinds.push((track_type, subcode_type, 1 + index as u32 % 3));
            }
        }
        let mut discs: Vec<Vec<Track>> = kinds.iter().map(|&kind| test_tracks(&[kind])).collect();
        discs.push(test_tracks(&kinds));
        let all_kinds = kinds.iter().copied().cycle().take(99);
        discs.push(test_tracks(&all_kinds.collect::<Vec<_>>()));
        for tracks in discs {
            let mut frames = vec![0; tracks.last().unwrap().end_frame() as usize * FRAME_SIZE];
            for track in &tracks {
                let size = track.track_type.data_size() + track.subcode_type.data_size();
                for frame in 0..track.frames {
                    let start = (track.first_frame + frame) as usize * FRAME_SIZE;
                    let text = format!("track {} frame {frame} ", track.number).repeat(200);
                    frames[start..start + size].copy_from_slice(&text.as_bytes()[..size]);
                }
            }
            for codecs in [&DEFAULT_CODECS[..], &FAST_CODECS[..]] {
                let (file, _) = write(&tracks, &frames, &options(codecs, 2));
                let (image, decoded) = decode(&file);
                assert_eq!(image.tracks(), tracks);
                assert!(decoded == frames);
            }
        }
    }

    /// Verifies that sessions and gaps come back from the file.
    #[test]
    fn sessions_and_gaps_round_trip() {
        let mut tracks = test_tracks(&[(TrackType::Audio, SubcodeType::None, 6); 3]);
        tracks[0].postgap_frames = 75;
        tracks[1].pregap.frames = 6;
        tracks[1].pregap.is_stored = true;
        tracks[2].pregap.frames = 150;
        tracks[2].session = 2;
        let frames = vec![0; 24 * FRAME_SIZE];
        let (file, summary) = write(&tracks, &frames, &options(&DEFAULT_CODECS, 1));
        assert_eq!(summary.repeated_hunks, 2);
        assert_eq!(decode(&file).0.tracks(), tracks);
    }

    /// Verifies that invalid lists and tracks give an error before the first write.
    #[test]
    fn invalid_input_gives_no_output() {
        let (tracks, frames) = mixed_disc();
        let too_many = [
            Codec::Flac,
            Codec::Lzma,
            Codec::Deflate,
            Codec::Zstandard,
            Codec::Flac,
        ];
        let double = [Codec::Lzma, Codec::Flac, Codec::Lzma];
        for (codecs, tracks) in [
            (&[][..], &tracks[..]),
            (&too_many, &tracks),
            (&double, &tracks),
            (&DEFAULT_CODECS, &[]),
        ] {
            let mut output = Cursor::new(Vec::new());
            let error = write_chd(
                &mut output,
                tracks,
                &frame_source(&frames),
                &options(codecs, 1),
                |_, _| panic!("no progress"),
            )
            .unwrap_err();
            assert_eq!(
                matches!(error, ChdWriteError::InvalidTrackCount(0)),
                tracks.is_empty()
            );
            assert_eq!(
                matches!(error, ChdWriteError::InvalidCodecList),
                !tracks.is_empty()
            );
            assert!(output.into_inner().is_empty());
        }
    }

    /// Number of hunks of the large disc. It has more hunks than the ring has places, and the first
    /// pass has 3 batches.
    const LARGE_HUNK_COUNT: u32 = 600;

    /// Returns the track of the large disc.
    fn large_disc() -> Vec<Track> {
        let frames = LARGE_HUNK_COUNT * FRAMES_PER_HUNK;
        test_tracks(&[(TrackType::Mode1, SubcodeType::None, frames)])
    }

    /// Writes a frame of the large disc. Some hunks repeat earlier ones.
    fn large_disc_source(_: &Track, frame: u32, output: &mut [u8]) {
        let hunk = frame / FRAMES_PER_HUNK;
        output[..4].copy_from_slice(&(hunk % 500).to_be_bytes());
    }

    /// Returns whether the current thread has a name.
    fn is_thread(name: &str) -> bool {
        thread::current().name() == Some(name)
    }

    /// Verifies the values of the progress and a cancel at each of its calls. The first calls come
    /// before the start of the compression.
    #[test]
    fn progress_and_cancel() {
        let tracks = large_disc();
        // One call at the start and one for each batch of the first pass.
        let first_calls = 1 + 3;
        for last_call in (0..8).chain([300, first_calls + LARGE_HUNK_COUNT - 1]) {
            let mut output = Cursor::new(Vec::new());
            let has_compressed = AtomicBool::new(false);
            let mut call = 0;
            let error = write_chd(
                &mut output,
                &tracks,
                &|track: &Track, frame, output: &mut [u8]| {
                    if is_thread(COMPRESS_THREAD_NAME) {
                        has_compressed.store(true, Ordering::Relaxed);
                    }
                    large_disc_source(track, frame, output);
                },
                &options(&FAST_CODECS, 3),
                |finished, total| {
                    let expected = (call + 1u32).saturating_sub(first_calls);
                    assert_eq!((finished, total), (expected, LARGE_HUNK_COUNT));
                    call += 1;
                    if call > last_call {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
            )
            .unwrap_err();
            assert!(matches!(error, ChdWriteError::Cancelled));
            assert_eq!(call, last_call + 1);
            assert_eq!(has_compressed.into_inner(), last_call >= first_calls);
            assert!(ChdImage::open(&mut output).is_err());
        }
    }

    /// Threads of the system with a failed start.
    struct FailingThreads {
        /// Name of the threads with the failed start.
        name: &'static str,
        /// Number of threads with this name that start.
        remaining: AtomicUsize,
    }

    impl ThreadStarter for FailingThreads {
        /// Starts a thread or gives the error.
        fn start<'scope, T: Send + 'scope>(
            &self,
            scope: &'scope Scope<'scope, '_>,
            name: &str,
            function: impl FnOnce() -> T + Send + 'scope,
        ) -> io::Result<ScopedJoinHandle<'scope, T>> {
            let count = |remaining: usize| remaining.checked_sub(1);
            if name == self.name
                && (self.remaining)
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, count)
                    .is_err()
            {
                return Err(io::Error::other("no more threads"));
            }
            SystemThreads.start(scope, name, function)
        }
    }

    /// Verifies that the work continues with the started threads, and the error without them.
    #[test]
    fn failed_starts_of_threads() {
        let thread_count = 5;
        let tracks = large_disc();
        let write = |name, started, thread_count| {
            let mut output = Cursor::new(Vec::new());
            let threads = FailingThreads {
                name,
                remaining: AtomicUsize::new(started),
            };
            let result = write_with_threads(
                &mut output,
                &tracks,
                &large_disc_source,
                &options(&FAST_CODECS, thread_count),
                &threads,
                |_, _| ControlFlow::Continue(()),
            );
            (result, output)
        };
        let (_, expected) = write("", 0, 1);
        for name in [FINGERPRINT_THREAD_NAME, COMPRESS_THREAD_NAME] {
            for started in 1..thread_count {
                let (result, output) = write(name, started, thread_count);
                assert_eq!(result.unwrap().repeated_hunks, LARGE_HUNK_COUNT - 500);
                assert!(output == expected, "{started} threads with the name {name}");
            }
        }
        for name in [
            SHA1_THREAD_NAME,
            FINGERPRINT_THREAD_NAME,
            COMPRESS_THREAD_NAME,
        ] {
            let (result, mut output) = write(name, 0, thread_count);
            assert!(
                matches!(result, Err(ChdWriteError::Io(error)) if error.to_string() == "no more threads")
            );
            assert!(ChdImage::open(&mut output).is_err());
        }
    }

    /// An output that fails at one operation and after it.
    struct FailingOutput {
        /// The bytes.
        file: Cursor<Vec<u8>>,
        /// Number of operations before the error.
        remaining: usize,
    }

    impl FailingOutput {
        /// Counts an operation.
        fn step(&mut self) -> io::Result<()> {
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("full disk"))?;
            Ok(())
        }
    }

    impl Write for FailingOutput {
        /// Writes a part of the bytes.
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.step()?;
            self.file.write(&bytes[..bytes.len().min(5000)])
        }

        /// Counts the operation.
        fn flush(&mut self) -> io::Result<()> {
            self.step()
        }
    }

    impl Seek for FailingOutput {
        /// Changes the position.
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.step()?;
            self.file.seek(position)
        }
    }

    /// Verifies the error for a failure of each write, seek and flush. Only the last flush comes
    /// after a complete file.
    #[test]
    fn output_errors_leave_no_valid_file() {
        let (tracks, frames) = mixed_disc();
        let mut operations = 0;
        loop {
            let mut output = FailingOutput {
                file: Cursor::new(Vec::new()),
                remaining: operations,
            };
            let result = write_chd(
                &mut output,
                &tracks,
                &frame_source(&frames),
                &options(&FAST_CODECS, 2),
                |_, _| ControlFlow::Continue(()),
            );
            let is_complete = ChdImage::open(&mut output.file).is_ok();
            match result {
                Ok(_) => {
                    assert!(is_complete);
                    break;
                }
                Err(error) => {
                    assert!(matches!(error, ChdWriteError::Io(_)));
                    if is_complete {
                        output.file.set_position(0);
                        assert!(decode(output.file.get_ref()).1 == frames);
                    }
                }
            }
            operations += 1;
        }
        assert!(operations > 20);
        let mut output = FailingOutput {
            file: Cursor::new(Vec::new()),
            remaining: operations - 2,
        };
        let source = frame_source(&frames);
        let progress = |_, _| ControlFlow::Continue(());
        let options = options(&FAST_CODECS, 2);
        assert!(write_chd(&mut output, &tracks, &source, &options, progress).is_err());
        assert!(ChdImage::open(&mut output.file).is_err());
    }

    /// Returns the text of the panic of a write of the large disc.
    fn panic_text(
        source: impl Fn(u32) + Sync,
        progress: impl FnMut(u32) -> ControlFlow<()>,
    ) -> String {
        let mut progress = progress;
        let result = catch_unwind(AssertUnwindSafe(|| {
            write_chd(
                &mut Cursor::new(Vec::new()),
                &large_disc(),
                &|track: &Track, frame, output: &mut [u8]| {
                    source(frame);
                    large_disc_source(track, frame, output);
                },
                &options(&FAST_CODECS, 3),
                |finished, _| progress(finished),
            )
        }));
        *result.unwrap_err().downcast::<String>().unwrap()
    }

    /// Verifies that a panic of the source in each thread and of the progress function ends the
    /// work with its own text, also together with a cancel.
    #[test]
    fn panics_are_forwarded() {
        let last_frame = LARGE_HUNK_COUNT * FRAMES_PER_HUNK - 1;
        for name in [
            SHA1_THREAD_NAME,
            FINGERPRINT_THREAD_NAME,
            COMPRESS_THREAD_NAME,
        ] {
            for panic_frame in [0, 2500, last_frame] {
                let source = |frame| {
                    if is_thread(name) && frame == panic_frame {
                        panic!("frame {frame} in {name}");
                    }
                };
                let text = panic_text(source, |_| ControlFlow::Continue(()));
                assert_eq!(text, format!("frame {panic_frame} in {name}"));
            }

            // The cancel waits for the thread with the panic.
            let is_panicking = AtomicBool::new(false);
            let source = |_| {
                if is_thread(name) {
                    is_panicking.store(true, Ordering::Release);
                    panic!("source in {name}");
                }
            };
            let text = panic_text(source, |_| {
                if is_panicking.load(Ordering::Acquire) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            assert_eq!(text, format!("source in {name}"));
        }
        for panic_call in [0, 1, 3, 4, 200, 603] {
            let mut call = 0;
            let progress = |finished| {
                if call == panic_call {
                    panic!("progress with {finished} hunks");
                }
                call += 1;
                ControlFlow::Continue(())
            };
            let finished = (panic_call + 1u32).saturating_sub(4);
            assert_eq!(
                panic_text(|_| (), progress),
                format!("progress with {finished} hunks")
            );
        }
    }
}
