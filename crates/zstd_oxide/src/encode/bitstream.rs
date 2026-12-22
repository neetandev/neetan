use core::mem::size_of;

use crate::{ErrorCode, Result, endian::write_usize};

pub(super) type BitContainer = usize;

/// Number of bytes in the bit container.
const BIT_CONTAINER_BYTES: usize = size_of::<BitContainer>();
/// Number of bits in the bit container.
const BIT_CONTAINER_BITS: u32 = BitContainer::BITS;

/// A writer of a bit stream.
#[derive(Debug)]
pub(super) struct BitCStream<'a> {
    dst: &'a mut [u8],
    bit_container: BitContainer,
    bit_pos: u32,
    ptr: usize,
    end_ptr: usize,
}

impl<'a> BitCStream<'a> {
    /// Starts a stream in `dst`, which must be larger than a container.
    pub(super) fn new(dst: &'a mut [u8]) -> Result<Self> {
        if dst.len() <= BIT_CONTAINER_BYTES {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        let end_ptr = dst.len() - BIT_CONTAINER_BYTES;
        Ok(Self {
            dst,
            bit_container: 0,
            bit_pos: 0,
            ptr: 0,
            end_ptr,
        })
    }

    /// Adds the low `nb_bits` bits of `value`.
    pub(super) fn add_bits(&mut self, value: BitContainer, nb_bits: u32) {
        debug_assert!(nb_bits < 32);
        debug_assert!(nb_bits + self.bit_pos < BIT_CONTAINER_BITS);
        self.bit_container |= lower_bits(value, nb_bits) << self.bit_pos;
        self.bit_pos += nb_bits;
    }

    /// Adds `value`, which has no bits above `nb_bits`.
    pub(super) fn add_bits_fast(&mut self, value: BitContainer, nb_bits: u32) {
        debug_assert!(nb_bits == 0 || (value >> nb_bits) == 0);
        debug_assert!(nb_bits + self.bit_pos < BIT_CONTAINER_BITS);
        self.bit_container |= value << self.bit_pos;
        self.bit_pos += nb_bits;
    }

    /// Writes the full bytes of the container.
    pub(super) fn flush_bits(&mut self) {
        let nb_bytes = (self.bit_pos >> 3) as usize;
        debug_assert!(self.bit_pos < BIT_CONTAINER_BITS);
        debug_assert!(self.ptr <= self.end_ptr);
        write_usize(&mut self.dst[self.ptr..], self.bit_container);
        self.ptr += nb_bytes;
        if self.ptr > self.end_ptr {
            self.ptr = self.end_ptr;
        }
        self.bit_pos &= 7;
        self.bit_container >>= nb_bytes * 8;
    }

    /// Writes the end mark and returns the size of the stream.
    ///
    /// Gives `ErrorCode::DstSizeTooSmall` when the stream does not fit into `dst`.
    pub(super) fn close(mut self) -> Result<usize> {
        self.add_bits_fast(1, 1);
        self.flush_bits();
        if self.ptr >= self.end_ptr {
            return Err(ErrorCode::DstSizeTooSmall);
        }
        Ok(self.ptr + usize::from(self.bit_pos > 0))
    }
}

/// Returns the low `nb_bits` bits.
fn lower_bits(value: BitContainer, nb_bits: u32) -> BitContainer {
    if nb_bits == 0 {
        0
    } else {
        value & ((1usize << nb_bits) - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_lifo_bitstream_with_end_mark() {
        let mut dst = [0u8; 16];
        let mut stream = BitCStream::new(&mut dst).unwrap();
        stream.add_bits(0b101, 3);
        stream.add_bits(0b11, 2);

        let written = stream.close().unwrap();

        assert_eq!(written, 1);
        assert_eq!(dst[0], 0b0011_1101);
    }

    #[test]
    fn rejects_tiny_destination() {
        let mut dst = [0u8; BIT_CONTAINER_BYTES];

        let err = BitCStream::new(&mut dst).unwrap_err();

        assert_eq!(err, ErrorCode::DstSizeTooSmall);
    }

    #[test]
    fn flush_keeps_residual_bits() {
        let mut dst = [0u8; 16];
        let mut stream = BitCStream::new(&mut dst).unwrap();
        stream.add_bits(0xABCD, 16);
        stream.flush_bits();
        stream.add_bits(0b10, 2);

        let written = stream.close().unwrap();

        assert_eq!(written, 3);
        assert_eq!(&dst[..3], &[0xCD, 0xAB, 0b0000_0110]);
    }
}
