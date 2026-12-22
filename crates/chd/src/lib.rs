//! Reader of CHD files (Compressed Hunks of Data, version 5) that hold the image of a CD-ROM.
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
//! # Use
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
mod checksum;
mod code_tree;
mod decoder;
mod error;
mod file_reader;
mod header;
mod image;
mod map;
mod metadata;
#[cfg(test)]
mod test_image;
mod track;

pub use decoder::HunkDecoder;
pub use error::ChdError;
pub use image::ChdImage;
pub use map::Hunk;
#[cfg(test)]
use test_support::allocation::CountingAllocator;
pub use track::{Pregap, SubcodeType, Track, TrackType};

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
