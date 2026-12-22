//! Reader and writer of CHD files (Compressed Hunks of Data, version 5) that hold the image of a
//! CD-ROM.
//!
//! # Format
//!
//! All numbers of a CHD file are big endian. A header of 124 bytes gives the size of the data,
//! the codecs, and the positions of the map and of the metadata. The data is a sequence of
//! [frames](FRAME_SIZE) of 2352 bytes of sector data and 96 bytes of subcode. A hunk is a fixed
//! number of frames that are compressed together. The map tells for each hunk its codec, its
//! position in the file, and its checksum. A hunk can also repeat an earlier hunk. The metadata
//! is a linked list of entries. One text entry describes each [track](Track).
//!
//! # Read
//!
//! [`ChdImage::open`] reads and checks the header, the metadata and the map. A [`HunkDecoder`]
//! turns the stored bytes of a [`Hunk`] into frames. One thread can read the stored bytes while
//! others decode them, each with an own decoder.
//!
//! ```no_run
//! use std::{fs::File, io::BufReader};
//!
//! use chd::{ChdError, ChdImage, HunkDecoder};
//!
//! let mut file = BufReader::new(File::open("disc.chd")?);
//! let image = ChdImage::open(&mut file)?;
//! let mut decoder = HunkDecoder::new(&image);
//! let size = image.hunk_size();
//! let mut frames = vec![0; image.hunk_count() as usize * size];
//! for index in 0..image.hunk_count() {
//!     let hunk = image.hunk(index).unwrap();
//!     let start = index as usize * size;
//!     if hunk.source() == index {
//!         decoder.read_hunk(&mut file, &hunk, &mut frames[start..start + size])?;
//!     } else {
//!         let source = hunk.source() as usize * size;
//!         frames.copy_within(source..source + size, start);
//!     }
//! }
//! # Ok::<(), ChdError>(())
//! ```
//!
//! # Write
//!
//! [`write_chd`] writes a file from a list of [tracks](Track) and a function that gives their
//! frames. A hunk of a written file has 8 frames. For each hunk the writer tries the
//! [codecs](Codec) of a list and keeps the smallest result. A hunk with the frames of an earlier
//! hunk becomes a repeat. Several threads compress the hunks. The number of threads has no effect
//! on the file.
//!
//! ```
//! use std::{io::Cursor, num::NonZeroUsize, ops::ControlFlow};
//!
//! use chd::{
//!     ChdImage, ChdWriteError, DEFAULT_CODECS, Pregap, SubcodeType, Track, TrackType,
//!     WriteOptions, write_chd,
//! };
//!
//! let track = Track {
//!     number: 1,
//!     session: 1,
//!     track_type: TrackType::Mode1,
//!     subcode_type: SubcodeType::None,
//!     first_frame: 0,
//!     frames: 20,
//!     pregap: Pregap {
//!         frames: 0,
//!         track_type: TrackType::Mode1,
//!         subcode_type: SubcodeType::None,
//!         is_stored: false,
//!     },
//!     postgap_frames: 0,
//! };
//! let sectors = vec![0x5A; 20 * 2048];
//! let options = WriteOptions {
//!     codecs: &DEFAULT_CODECS,
//!     thread_count: NonZeroUsize::MIN,
//! };
//! let mut file = Cursor::new(Vec::new());
//! let summary = write_chd(
//!     &mut file,
//!     &[track],
//!     &|_: &Track, frame, output: &mut [u8]| {
//!         let start = frame as usize * 2048;
//!         output.copy_from_slice(&sectors[start..start + 2048]);
//!     },
//!     &options,
//!     |_finished, _total| ControlFlow::Continue(()),
//! )?;
//! let image = ChdImage::open(&mut file).unwrap();
//! assert_eq!(image.tracks(), [track]);
//! assert_eq!(image.raw_sha1(), summary.raw_sha1);
//! # Ok::<(), ChdWriteError>(())
//! ```
//!
//! # Damaged files
//!
//! No content of a file causes a panic. The size of all buffers has a fixed limit. The checksum
//! of every hunk is verified. Files without compression hold no checksums, and damage of their
//! data stays undetected.
//!
//! A small file can repeat one hunk several hundred thousand times. Decode each
//! [source](Hunk::source) once and copy its frames for the repeated hunks. The decoding work then
//! follows the size of the file.

#![warn(missing_docs)]
#![forbid(unsafe_code)]

mod bit_reader;
mod bit_writer;
mod checksum;
mod code_tree;
mod compressor;
mod decoder;
mod disc;
mod error;
mod file_reader;
mod header;
mod hunk_encoder;
mod image;
mod map;
mod map_writer;
mod metadata;
mod metadata_writer;
mod repeats;
mod sha1;
#[cfg(test)]
mod test_image;
mod track;
mod write_error;
mod writer;

pub use decoder::HunkDecoder;
pub use error::ChdError;
pub use header::Codec;
pub use image::ChdImage;
pub use map::Hunk;
#[cfg(test)]
use test_support::allocation::CountingAllocator;
pub use track::{Pregap, SubcodeType, Track, TrackType};
pub use write_error::ChdWriteError;
pub use writer::{DEFAULT_CODECS, FAST_CODECS, WriteOptions, WriteSummary, write_chd};

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Number of bytes of sector data in a frame.
pub const SECTOR_DATA_SIZE: usize = common::cd_sector::FRAME_SIZE;

/// Number of bytes of subcode in a frame.
pub const SUBCODE_SIZE: usize = 96;

/// Number of bytes in a frame: the sector data and the subcode.
pub const FRAME_SIZE: usize = SECTOR_DATA_SIZE + SUBCODE_SIZE;

/// Largest number of frames of a disc without the padding of its tracks: 100 minutes.
pub const MAXIMUM_DISC_FRAMES: u32 = 100 * 60 * 75;

/// Largest number of tracks of a disc.
pub const MAXIMUM_TRACK_COUNT: usize = 99;
