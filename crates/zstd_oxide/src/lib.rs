//! A `no_std` encoder and decoder for Zstandard frames.
//!
//! The crate allocates no memory. The caller provides a workspace for each operation, and one
//! workspace can serve any number of operations.
//!
//! The encoder has the algorithm of level 9 of the Zstandard library. The level in `EncodeOptions`
//! sets the size of the window. The encoder writes one frame with a content size and a
//! checksum, the low 32 bits of the XXH64 hash of the content. The options can turn the checksum off.
//!
//! The decoder supports all standard frames, skippable frames, and raw and full dictionaries. It
//! contains no `unsafe` code.
//!
//! # Example
//!
//! ```
//! use zstd_oxide::{
//!     DecodeOptions, EncodeOptions, compress, compress_bound, compress_workspace_bound,
//!     decompress_frame, decompress_workspace_bound,
//! };
//!
//! let input = [b'z'; 2000];
//! let mut workspace = vec![0; compress_workspace_bound(EncodeOptions::DEFAULT, 2000, 0)?];
//! let mut compressed = vec![0; compress_bound(2000)?];
//! let length = compress(&mut compressed, &input, &mut workspace)?;
//!
//! let mut workspace = vec![0; decompress_workspace_bound()];
//! let mut output = [0; 2000];
//! let options = DecodeOptions::DEFAULT;
//! let frame = decompress_frame(&mut output, &compressed, options, &mut workspace)?;
//! assert_eq!(frame.read, length);
//! assert_eq!(frame.written, 2000);
//! assert_eq!(output, input);
//! # Ok::<(), zstd_oxide::ErrorCode>(())
//! ```
//!
//! # Credits
//!
//! A port of [Zstandard](https://github.com/facebook/zstd) by Meta Platforms, Inc.
//!
//! # License
//!
//! This crate is available under the BSD-3-Clause license.

#![no_std]
#![warn(missing_docs)]

#[forbid(unsafe_code)]
mod decode;
mod encode;
mod endian;
mod frame;
mod hash;
mod sequence;

pub use decode::*;
pub use encode::*;
