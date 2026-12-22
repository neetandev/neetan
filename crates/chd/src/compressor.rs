//! The threads that compress the hunks of a disc.
//!
//! The work has two passes. The first pass computes a fingerprint of each hunk. The fingerprints
//! give for each hunk the only earlier hunk that it can repeat. The second pass compares the frames
//! of these two hunks and compresses the hunks without an equal earlier hunk. All decisions depend
//! only on the frames, and the order of the threads has no effect.
//!
//! The threads take the hunks in order. A ring of places holds the finished hunks until the calling
//! thread consumes them. A thread takes a hunk only when the ring has a place for it, and the size
//! of the ring limits the memory. One more thread computes the SHA-1 of the frames.
//!
//! A pass continues with fewer threads when the system refuses to start one. It fails only without
//! any thread. The calling thread joins all threads and forwards the first panic.

use std::{
    io,
    num::NonZeroUsize,
    panic::resume_unwind,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, Scope, ScopedJoinHandle},
};

use crate::{
    ChdWriteError, FRAME_SIZE, Track,
    checksum::checksum,
    disc::{Disc, FRAMES_PER_HUNK, HUNK_SIZE},
    header::Codec,
    hunk_encoder::{EncodedHunk, HunkEncoder},
    map_writer::HunkRecord,
    repeats::{fingerprint, first_hunks},
    sha1::Sha1,
};

/// Number of places in the ring for each thread.
const PLACES_PER_THREAD: usize = 8;

/// Number of hunks that a thread of the first pass takes together.
const FINGERPRINT_BATCH_SIZE: u32 = 256;

/// Name of the thread that computes the SHA-1.
pub(crate) const SHA1_THREAD_NAME: &str = "chd-sha1";

/// Name of the threads of the first pass.
pub(crate) const FINGERPRINT_THREAD_NAME: &str = "chd-fingerprint";

/// Name of the threads of the second pass.
pub(crate) const COMPRESS_THREAD_NAME: &str = "chd-compress";

/// The start of threads.
pub(crate) trait ThreadStarter {
    /// Starts a thread in a scope.
    fn start<'scope, T: Send + 'scope>(
        &self,
        scope: &'scope Scope<'scope, '_>,
        name: &str,
        function: impl FnOnce() -> T + Send + 'scope,
    ) -> io::Result<ScopedJoinHandle<'scope, T>>;
}

/// The start of threads by the system.
pub(crate) struct SystemThreads;

impl ThreadStarter for SystemThreads {
    /// Starts a thread and returns the error of the system.
    fn start<'scope, T: Send + 'scope>(
        &self,
        scope: &'scope Scope<'scope, '_>,
        name: &str,
        function: impl FnOnce() -> T + Send + 'scope,
    ) -> io::Result<ScopedJoinHandle<'scope, T>> {
        thread::Builder::new()
            .name(name.to_string())
            .spawn_scoped(scope, function)
    }
}

/// Starts up to `count` threads with functions from `create_function`. The first failed start ends
/// the loop. It is an error only when no thread runs.
fn start_threads<'scope, F: FnOnce() + Send + 'scope>(
    threads: &impl ThreadStarter,
    scope: &'scope Scope<'scope, '_>,
    name: &str,
    count: usize,
    mut create_function: impl FnMut() -> F,
) -> io::Result<Vec<ScopedJoinHandle<'scope, ()>>> {
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        match threads.start(scope, name, create_function()) {
            Ok(handle) => handles.push(handle),
            Err(error) if handles.is_empty() => return Err(error),
            Err(_) => break,
        }
    }
    Ok(handles)
}

/// Waits for the end of all threads and forwards the first panic.
fn join_threads(handles: Vec<ScopedJoinHandle<'_, ()>>) {
    let results: Vec<_> = handles.into_iter().map(ScopedJoinHandle::join).collect();
    for result in results {
        result.unwrap_or_else(|panic| resume_unwind(panic));
    }
}

/// An event of the work for the calling thread.
pub(crate) enum WorkEvent<'a> {
    /// The first pass finished some hunks.
    FingerprintsFinished,
    /// The second pass finished the next hunk: its storage and its bytes for the file.
    HunkFinished(HunkRecord, &'a [u8]),
}

/// Compresses all hunks and gives them in order to `handle_event` on the calling thread. Returns
/// the SHA-1 of all frames.
///
/// An error of `handle_event` ends the work.
pub(crate) fn compress_disc(
    disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
    codecs: &[Codec],
    thread_count: NonZeroUsize,
    threads: &impl ThreadStarter,
    mut handle_event: impl FnMut(WorkEvent<'_>) -> Result<(), ChdWriteError>,
) -> Result<[u8; 20], ChdWriteError> {
    let thread_count = thread_count.get().min(disc.hunk_count() as usize);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let raw_sha1 = threads.start(scope, SHA1_THREAD_NAME, || hash_frames(disc, &stop))?;
        let guard = StopGuard(|| stop.store(true, Ordering::Relaxed));
        let result = compute_fingerprints(disc, thread_count, threads, &stop, || {
            handle_event(WorkEvent::FingerprintsFinished)
        })
        .and_then(|fingerprints| {
            let first_hunks = first_hunks(&fingerprints);
            compress_hunks(
                disc,
                codecs,
                thread_count,
                threads,
                &first_hunks,
                |record, bytes| handle_event(WorkEvent::HunkFinished(record, bytes)),
            )
        });
        if result.is_err() {
            drop(guard);
        }
        let raw_sha1 = raw_sha1.join().unwrap_or_else(|panic| resume_unwind(panic));
        result.map(|()| raw_sha1)
    })
}

/// Calls a function at the end of its life, also after a panic.
struct StopGuard<F: Fn()>(F);

impl<F: Fn()> Drop for StopGuard<F> {
    /// Calls the function.
    fn drop(&mut self) {
        self.0();
    }
}

/// Returns the SHA-1 of all frames. The value has no meaning after a stop.
fn hash_frames(
    disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
    stop: &AtomicBool,
) -> [u8; 20] {
    let mut sha1 = Sha1::new();
    let mut frames = vec![0; HUNK_SIZE];
    for index in 0..disc.hunk_count() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        disc.read_hunk(index, &mut frames);
        let count = FRAMES_PER_HUNK.min(disc.frame_count() - index * FRAMES_PER_HUNK);
        sha1.update(&frames[..count as usize * FRAME_SIZE]);
    }
    sha1.finish()
}

/// Returns the fingerprints of all hunks. Calls `report` on the calling thread after each batch.
/// An error of `report` ends the work.
fn compute_fingerprints(
    disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
    thread_count: usize,
    threads: &impl ThreadStarter,
    stop: &AtomicBool,
    mut report: impl FnMut() -> Result<(), ChdWriteError>,
) -> Result<Vec<u64>, ChdWriteError> {
    let mut fingerprints = vec![0; disc.hunk_count() as usize];
    let batch_count = disc.hunk_count().div_ceil(FINGERPRINT_BATCH_SIZE);
    let next_batch = &AtomicU32::new(0);
    thread::scope(|scope| {
        let stop_after_panic = || {
            StopGuard(|| {
                if thread::panicking() {
                    stop.store(true, Ordering::Relaxed);
                }
            })
        };
        let (sender, receiver) = mpsc::channel();
        let create_function = || {
            let sender = sender.clone();
            move || {
                let _guard = stop_after_panic();
                let mut frames = vec![0; HUNK_SIZE];
                loop {
                    let batch = next_batch.fetch_add(1, Ordering::Relaxed);
                    if batch >= batch_count {
                        break;
                    }
                    let Some(values) = fingerprint_batch(disc, batch, &mut frames, stop) else {
                        break;
                    };
                    if sender.send((batch, values)).is_err() {
                        break;
                    }
                }
            }
        };
        let name = FINGERPRINT_THREAD_NAME;
        let handles = start_threads(threads, scope, name, thread_count, create_function)?;
        let _guard = stop_after_panic();
        // The channel ends with the last thread.
        drop(sender);
        let result = receiver.iter().try_for_each(|(batch, values)| {
            let start = (batch * FINGERPRINT_BATCH_SIZE) as usize;
            fingerprints[start..start + values.len()].copy_from_slice(&values);
            report()
        });
        if result.is_err() {
            stop.store(true, Ordering::Relaxed);
        }
        join_threads(handles);
        result
    })?;
    Ok(fingerprints)
}

/// Returns the fingerprints of the hunks of a batch, or `None` after a stop.
fn fingerprint_batch(
    disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
    batch: u32,
    frames: &mut [u8],
    stop: &AtomicBool,
) -> Option<Vec<u64>> {
    let start = batch * FINGERPRINT_BATCH_SIZE;
    let end = disc.hunk_count().min(start + FINGERPRINT_BATCH_SIZE);
    (start..end)
        .map(|index| {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            disc.read_hunk(index, frames);
            Some(fingerprint(frames))
        })
        .collect()
}

/// A place of the ring.
struct Place {
    /// The storage of a finished hunk.
    record: Option<HunkRecord>,
    /// Memory for the bytes of the hunk.
    bytes: Vec<u8>,
}

/// The state that the threads share.
struct Ring {
    /// Index of the next hunk without a thread.
    next_hunk: u32,
    /// Number of hunks that left the ring.
    consumed: u32,
    /// Whether the work ends early.
    is_stopped: bool,
    /// The places. A hunk has the place with its index modulo the number of places.
    places: Vec<Place>,
}

/// The ring and the events of its state.
struct SharedRing {
    /// The ring.
    ring: Mutex<Ring>,
    /// The hunk that the calling thread needs next is finished, or the work ends early.
    hunk_finished: Condvar,
    /// A place is free, or the work ends early.
    place_free: Condvar,
}

impl SharedRing {
    /// Creates an empty ring.
    fn new(place_count: usize) -> Self {
        let place = || Place {
            record: None,
            bytes: vec![0; HUNK_SIZE],
        };
        Self {
            ring: Mutex::new(Ring {
                next_hunk: 0,
                consumed: 0,
                is_stopped: false,
                places: std::iter::repeat_with(place).take(place_count).collect(),
            }),
            hunk_finished: Condvar::new(),
            place_free: Condvar::new(),
        }
    }

    /// Locks the ring. No thread panics while it changes the ring.
    fn lock(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the work of all threads.
    fn stop(&self) {
        self.lock().is_stopped = true;
        self.hunk_finished.notify_all();
        self.place_free.notify_all();
    }

    /// Returns the next hunk after a wait for a free place. Returns `None` at the end of the work.
    fn take_hunk(&self, hunk_count: u32) -> Option<u32> {
        let mut ring = self
            .place_free
            .wait_while(self.lock(), |ring| {
                !ring.is_stopped
                    && ring.next_hunk < hunk_count
                    && (ring.next_hunk - ring.consumed) as usize >= ring.places.len()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if ring.is_stopped || ring.next_hunk == hunk_count {
            return None;
        }
        ring.next_hunk += 1;
        Some(ring.next_hunk - 1)
    }

    /// Puts a finished hunk into its place and exchanges the memory for the bytes.
    fn put_hunk(&self, index: u32, record: HunkRecord, bytes: &mut Vec<u8>) {
        let mut ring = self.lock();
        let place_count = ring.places.len();
        let place = &mut ring.places[index as usize % place_count];
        place.record = Some(record);
        std::mem::swap(&mut place.bytes, bytes);
        if index == ring.consumed {
            self.hunk_finished.notify_one();
        }
    }

    /// Removes the next hunk after a wait for it and exchanges the memory for the bytes. Returns
    /// `None` when the work ended early.
    fn consume_hunk(&self, bytes: &mut Vec<u8>) -> Option<HunkRecord> {
        let mut ring = self.lock();
        loop {
            let index = ring.consumed as usize % ring.places.len();
            let place = &mut ring.places[index];
            if let Some(record) = place.record.take() {
                std::mem::swap(&mut place.bytes, bytes);
                ring.consumed += 1;
                self.place_free.notify_one();
                return Some(record);
            }
            if ring.is_stopped {
                return None;
            }
            ring = self
                .hunk_finished
                .wait(ring)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Compresses all hunks and gives them in order to `consume`.
fn compress_hunks(
    disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
    codecs: &[Codec],
    thread_count: usize,
    threads: &impl ThreadStarter,
    first_hunks: &[u32],
    mut consume: impl FnMut(HunkRecord, &[u8]) -> Result<(), ChdWriteError>,
) -> Result<(), ChdWriteError> {
    let hunk_count = disc.hunk_count();
    let shared = SharedRing::new((thread_count * PLACES_PER_THREAD).min(hunk_count as usize));
    thread::scope(|scope| {
        let guard = StopGuard(|| shared.stop());
        let compress = || {
            let _guard = StopGuard(|| {
                if thread::panicking() {
                    shared.stop();
                }
            });
            let mut compressor = HunkCompressor::new(codecs);
            let mut bytes = vec![0; HUNK_SIZE];
            while let Some(index) = shared.take_hunk(hunk_count) {
                let first_hunk = first_hunks[index as usize];
                let record = compressor.compress(disc, index, first_hunk, &mut bytes);
                shared.put_hunk(index, record, &mut bytes);
            }
        };
        let name = COMPRESS_THREAD_NAME;
        let handles = start_threads(threads, scope, name, thread_count, || compress)?;
        let mut bytes = vec![0; HUNK_SIZE];
        let result = (0..hunk_count).try_for_each(|_| {
            let Some(record) = shared.consume_hunk(&mut bytes) else {
                // Only a panic ends the work here. The join of the threads forwards it.
                return Ok(());
            };
            let length = match record {
                HunkRecord::Compressed { length, .. } => length as usize,
                HunkRecord::Uncompressed { .. } => HUNK_SIZE,
                HunkRecord::Repeat(_) => 0,
            };
            consume(record, &bytes[..length])
        });
        drop(guard);
        join_threads(handles);
        result
    })
}

/// The state of a thread that compresses hunks.
struct HunkCompressor {
    /// The encoder.
    encoder: HunkEncoder,
    /// The frames of the hunk.
    frames: Vec<u8>,
    /// The frames of the earlier hunk that the hunk can repeat.
    earlier_frames: Vec<u8>,
}

impl HunkCompressor {
    /// Creates the state for a list of codecs.
    fn new(codecs: &[Codec]) -> Self {
        Self {
            encoder: HunkEncoder::new(codecs),
            frames: vec![0; HUNK_SIZE],
            earlier_frames: vec![0; HUNK_SIZE],
        }
    }

    /// Writes the bytes of a hunk for the file to the start of `output`. The hunk is a repeat when
    /// `first_hunk` is another hunk with the same frames.
    fn compress(
        &mut self,
        disc: &Disc<'_, impl Fn(&Track, u32, &mut [u8]) + Sync>,
        index: u32,
        first_hunk: u32,
        output: &mut Vec<u8>,
    ) -> HunkRecord {
        disc.read_hunk(index, &mut self.frames);
        if first_hunk != index {
            disc.read_hunk(first_hunk, &mut self.earlier_frames);
            if self.earlier_frames == self.frames {
                return HunkRecord::Repeat(first_hunk);
            }
        }
        let checksum = checksum(&self.frames);
        match self.encoder.encode(&self.frames, output) {
            Some(EncodedHunk { codec, length }) => HunkRecord::Compressed {
                codec,
                length: length as u32,
                checksum,
            },
            None => {
                output.copy_from_slice(&self.frames);
                HunkRecord::Uncompressed { checksum }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SubcodeType, TrackType, test_image::test_tracks};

    /// Verifies that hunks with the same fingerprint and other frames are stored.
    #[test]
    fn equal_fingerprints_are_no_repeats() {
        let tracks = test_tracks(&[(TrackType::Mode1, SubcodeType::None, 32)]);
        let source = |_: &Track, frame: u32, output: &mut [u8]| {
            output.fill([1, 2, 1, 2][frame as usize / 8]);
        };
        let disc = Disc::new(&tracks, &source).ok().unwrap();
        let mut repeats = Vec::new();
        compress_hunks(
            &disc,
            &[Codec::Deflate],
            2,
            &SystemThreads,
            &[0; 4],
            |record, bytes| {
                assert_eq!(record == HunkRecord::Repeat(0), bytes.is_empty());
                repeats.push(record == HunkRecord::Repeat(0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(repeats, [false, false, true, false]);
    }

    /// Verifies that a batch has all of its hunks, and that a stop ends it before the first frame.
    #[test]
    fn a_stop_ends_a_batch() {
        let hunk_count = FINGERPRINT_BATCH_SIZE + 3;
        let kind = (
            TrackType::Audio,
            SubcodeType::None,
            hunk_count * FRAMES_PER_HUNK,
        );
        let tracks = test_tracks(&[kind]);
        let calls = AtomicU32::new(0);
        let source = |_: &Track, _, _: &mut [u8]| {
            calls.fetch_add(1, Ordering::Relaxed);
        };
        let disc = Disc::new(&tracks, &source).ok().unwrap();
        let mut frames = vec![0; HUNK_SIZE];
        let stop = AtomicBool::new(false);
        let mut batch_length = |batch, stop: &AtomicBool| {
            fingerprint_batch(&disc, batch, &mut frames, stop).map(|batch| batch.len())
        };
        assert_eq!(batch_length(0, &stop), Some(256));
        assert_eq!(batch_length(1, &stop), Some(3));
        assert_eq!(
            calls.swap(0, Ordering::Relaxed),
            hunk_count * FRAMES_PER_HUNK
        );
        stop.store(true, Ordering::Relaxed);
        assert_eq!(batch_length(0, &stop), None);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    /// Verifies that the ring gives the hunks in order and ends the work after a stop.
    #[test]
    fn the_ring_keeps_the_order() {
        let shared = SharedRing::new(2);
        let mut bytes = vec![0; HUNK_SIZE];
        assert_eq!(shared.take_hunk(3), Some(0));
        assert_eq!(shared.take_hunk(3), Some(1));
        shared.put_hunk(1, HunkRecord::Repeat(11), &mut bytes);
        shared.put_hunk(0, HunkRecord::Repeat(10), &mut bytes);
        assert_eq!(
            shared.consume_hunk(&mut bytes),
            Some(HunkRecord::Repeat(10))
        );
        assert_eq!(shared.take_hunk(3), Some(2));
        assert_eq!(shared.take_hunk(3), None);
        assert_eq!(
            shared.consume_hunk(&mut bytes),
            Some(HunkRecord::Repeat(11))
        );
        shared.stop();
        assert_eq!(shared.consume_hunk(&mut bytes), None);
        assert_eq!(shared.take_hunk(9), None);
    }
}
