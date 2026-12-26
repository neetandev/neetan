//! Deflate compressed data (RFC 1951) and the gzip file format (RFC 1952).
//!
//! [`Decoder`] decodes a raw Deflate stream from a byte slice into an output slice. One value
//! decodes any number of streams and never allocates memory. [`decompress_gzip`] reads a whole
//! gzip file and verifies its checksums. [`compress_gzip`] writes one.
//! [`crc32()`] computes the checksum of the gzip format.
//!
//! [`Encoder`] encodes a byte slice as a raw Deflate stream. It searches for matches with hash
//! chains and lazy evaluation and divides the data into blocks with similar statistics. One value
//! encodes any number of inputs and reuses its memory. [`maximum_encoded_length`] gives the
//! largest length of a stream.

#![warn(missing_docs)]
#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bit_reader;
mod bit_writer;
mod block;
mod block_splitter;
mod crc32;
mod decode_table;
mod decoder;
mod dynamic_header;
mod encoder;
mod format;
mod gzip;
mod huffman;
mod match_finder;
mod parser;
mod symbols;
#[cfg(test)]
mod test_data;

pub use crc32::crc32;
pub use decoder::{DecodeError, DecodedLengths, Decoder};
pub use encoder::{EncodeError, Encoder, maximum_encoded_length};
pub use gzip::{GzipError, compress_gzip, decompress_gzip, decompress_gzip_with_limit};
#[cfg(test)]
use test_support::allocation::CountingAllocator;

/// The global allocator of the test binary. It counts the allocations of each thread.
#[cfg(test)]
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
