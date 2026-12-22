//! Deflate compressed data (RFC 1951) and the gzip file format (RFC 1952).
//!
//! [`Decoder`] decodes a raw Deflate stream from a byte slice into an output slice. One value
//! decodes any number of streams and never allocates memory. [`decompress_gzip`] reads a whole
//! gzip file and verifies its checksums. [`crc32()`] computes the checksum of the gzip format.

#![warn(missing_docs)]
#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bit_reader;
mod crc32;
mod decode_table;
mod decoder;
mod format;
mod gzip;

pub use crc32::crc32;
pub use decoder::{DecodeError, DecodedLengths, Decoder};
pub use gzip::{GzipError, decompress_gzip};
