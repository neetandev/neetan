//! Raw byte-stream cassette parser for `.cas` and `.p6` images.
//!
//! These formats store the already-demodulated tape bytes verbatim, including
//! the file headers and the data. The bytes reach the deck in order, and every
//! file header starts a new block.

use super::NormalizedTape;

pub(super) fn parse(data: &[u8]) -> NormalizedTape {
    NormalizedTape::from_raw(data)
}
