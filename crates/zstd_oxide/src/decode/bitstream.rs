use super::{ErrorCode, Result};
use crate::hash::highbit32;

pub(crate) type BitContainer = usize;

/// Number of bytes in the bit container.
const CONTAINER_BYTES: usize = size_of::<BitContainer>();
/// Number of bits in the bit container.
const CONTAINER_BITS: u32 = (CONTAINER_BYTES * 8) as u32;

/// State of a bit stream after a reload.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum BitDStreamStatus {
    Unfinished = 0,
    EndOfBuffer = 1,
    Completed = 2,
    Overflow = 3,
}

/// A reader of a bit stream that starts at the end of its source.
#[derive(Clone, Debug)]
pub(crate) struct BitDStream<'a> {
    src: &'a [u8],
    bit_container: BitContainer,
    bits_consumed: u32,
    ptr: usize,
    limit_ptr: usize,
}

impl<'a> BitDStream<'a> {
    /// Starts at the end mark in the last byte of `src`.
    pub(crate) fn new(src: &'a [u8]) -> Result<Self> {
        if src.is_empty() {
            return Err(ErrorCode::SrcSizeWrong);
        }

        let mut bit_d = Self {
            src,
            bit_container: 0,
            bits_consumed: 0,
            ptr: 0,
            limit_ptr: CONTAINER_BYTES,
        };

        if src.len() >= CONTAINER_BYTES {
            bit_d.ptr = src.len() - CONTAINER_BYTES;
            bit_d.bit_container = read_le_bit_container(src, bit_d.ptr);
            let last_byte = src[src.len() - 1];
            if last_byte == 0 {
                return Err(ErrorCode::CorruptionDetected);
            }
            bit_d.bits_consumed = 8 - highbit32(u32::from(last_byte));
        } else {
            bit_d.bit_container = read_partial_le_bit_container(src);
            let last_byte = src[src.len() - 1];
            if last_byte == 0 {
                return Err(ErrorCode::CorruptionDetected);
            }
            bit_d.bits_consumed =
                8 - highbit32(u32::from(last_byte)) + ((CONTAINER_BYTES - src.len()) * 8) as u32;
        }

        Ok(bit_d)
    }

    /// Continues at the container at `ptr`, of which `bits_consumed` bits are used.
    pub(crate) fn from_loaded_container(
        src: &'a [u8],
        ptr: usize,
        bits_consumed: u32,
    ) -> Result<Self> {
        if ptr
            .checked_add(CONTAINER_BYTES)
            .filter(|&end| end <= src.len())
            .is_none()
            || bits_consumed > CONTAINER_BITS
        {
            return Err(ErrorCode::CorruptionDetected);
        }

        Ok(Self {
            src,
            bit_container: read_le_bit_container(src, ptr),
            bits_consumed,
            ptr,
            limit_ptr: CONTAINER_BYTES,
        })
    }

    /// Returns the next `nb_bits` bits, which can be 0.
    #[inline(always)]
    pub(crate) fn look_bits(&self, nb_bits: u32) -> BitContainer {
        let start = CONTAINER_BITS
            .wrapping_sub(self.bits_consumed)
            .wrapping_sub(nb_bits);
        get_middle_bits(self.bit_container, start, nb_bits)
    }

    /// Returns the next `nb_bits` bits. The number of bits must be above 0.
    #[inline(always)]
    pub(crate) fn look_bits_fast(&self, nb_bits: u32) -> BitContainer {
        let reg_mask = CONTAINER_BITS - 1;
        (self.bit_container << (self.bits_consumed & reg_mask))
            >> (((reg_mask + 1).wrapping_sub(nb_bits)) & reg_mask)
    }

    /// Returns the next `nb_bits` bits, which can be 0 and must be below the container size.
    #[inline(always)]
    pub(crate) fn look_bits_zero_ok(&self, nb_bits: u32) -> BitContainer {
        let start = CONTAINER_BITS
            .wrapping_sub(self.bits_consumed)
            .wrapping_sub(nb_bits);
        get_middle_bits_fast(self.bit_container, start, nb_bits)
    }

    /// Skips `nb_bits` bits.
    #[inline(always)]
    pub(crate) fn skip_bits(&mut self, nb_bits: u32) {
        self.bits_consumed = self.bits_consumed.wrapping_add(nb_bits);
    }

    /// Skips `nb_bits` bits and stops at the end of the container.
    pub(crate) fn skip_bits_clamped_to_end(&mut self, nb_bits: u32) {
        if self.bits_consumed < CONTAINER_BITS {
            self.skip_bits(nb_bits);
            if self.bits_consumed > CONTAINER_BITS {
                self.bits_consumed = CONTAINER_BITS;
            }
        }
    }

    /// Reads `nb_bits` bits, which can be 0.
    #[inline(always)]
    pub(crate) fn read_bits(&mut self, nb_bits: u32) -> BitContainer {
        let value = self.look_bits(nb_bits);
        self.skip_bits(nb_bits);
        value
    }

    /// Reads `nb_bits` bits. The number of bits must be above 0.
    #[inline(always)]
    pub(crate) fn read_bits_fast(&mut self, nb_bits: u32) -> BitContainer {
        let value = self.look_bits_fast(nb_bits);
        self.skip_bits(nb_bits);
        value
    }

    /// Reads `nb_bits` bits, which can be 0 and must be below the container size.
    #[inline(always)]
    pub(crate) fn read_bits_zero_ok(&mut self, nb_bits: u32) -> BitContainer {
        let value = self.look_bits_zero_ok(nb_bits);
        self.skip_bits(nb_bits);
        value
    }

    /// Refills the container when a full container is left before it.
    #[inline(always)]
    pub(crate) fn reload_fast(&mut self) -> BitDStreamStatus {
        if self.ptr < self.limit_ptr {
            return BitDStreamStatus::Overflow;
        }
        self.reload_internal()
    }

    /// Refills the container.
    #[inline(always)]
    pub(crate) fn reload(&mut self) -> BitDStreamStatus {
        if self.bits_consumed > CONTAINER_BITS {
            self.ptr = 0;
            return BitDStreamStatus::Overflow;
        }

        if self.ptr >= self.limit_ptr {
            return self.reload_internal();
        }
        if self.ptr == 0 {
            if self.bits_consumed < CONTAINER_BITS {
                return BitDStreamStatus::EndOfBuffer;
            }
            return BitDStreamStatus::Completed;
        }

        let mut nb_bytes = (self.bits_consumed >> 3) as usize;
        let mut result = BitDStreamStatus::Unfinished;
        if nb_bytes > self.ptr {
            nb_bytes = self.ptr;
            result = BitDStreamStatus::EndOfBuffer;
        }
        self.ptr -= nb_bytes;
        self.bits_consumed -= (nb_bytes * 8) as u32;
        self.bit_container = read_le_bit_container(self.src, self.ptr);
        result
    }

    /// Returns whether all bits are used up.
    pub(crate) fn end_of_dstream(&self) -> bool {
        self.ptr == 0 && self.bits_consumed == CONTAINER_BITS
    }

    /// Refills the container without a check of the start of the source.
    #[inline(always)]
    fn reload_internal(&mut self) -> BitDStreamStatus {
        self.ptr -= (self.bits_consumed >> 3) as usize;
        self.bits_consumed &= 7;
        self.bit_container = read_le_bit_container(self.src, self.ptr);
        BitDStreamStatus::Unfinished
    }
}

/// Loads the container at `position`.
#[inline(always)]
fn read_le_bit_container(src: &[u8], position: usize) -> BitContainer {
    match src[position..].first_chunk() {
        Some(bytes) => BitContainer::from_le_bytes(*bytes),
        None => unreachable!("a stream keeps a full container behind its position"),
    }
}

/// Loads a container from a source that is smaller than a container.
fn read_partial_le_bit_container(src: &[u8]) -> BitContainer {
    let mut value = 0usize;
    let mut shift = 0usize;
    let mut pos = 0usize;
    while pos < src.len() {
        value |= (src[pos] as usize) << shift;
        shift += 8;
        pos += 1;
    }
    value
}

/// Returns `nb_bits` bits from bit `start` upwards.
fn get_middle_bits(bit_container: BitContainer, start: u32, nb_bits: u32) -> BitContainer {
    let reg_mask = CONTAINER_BITS - 1;
    (bit_container >> (start & reg_mask)) & bit_mask(nb_bits)
}

/// Returns `nb_bits` bits from bit `start` upwards, fewer than the container holds.
#[inline(always)]
fn get_middle_bits_fast(bit_container: BitContainer, start: u32, nb_bits: u32) -> BitContainer {
    debug_assert!(nb_bits < CONTAINER_BITS);
    let reg_mask = CONTAINER_BITS - 1;
    let shifted = bit_container >> (start & reg_mask);
    lower_bits_fast(shifted, nb_bits)
}

/// Returns the low `nb_bits` bits, fewer than the container holds.
#[inline(always)]
fn lower_bits_fast(value: BitContainer, nb_bits: u32) -> BitContainer {
    debug_assert!(nb_bits < CONTAINER_BITS);

    value & ((1usize << nb_bits) - 1)
}

/// Returns a mask of the low `nb_bits` bits.
fn bit_mask(nb_bits: u32) -> BitContainer {
    if nb_bits == 0 {
        0
    } else if nb_bits >= CONTAINER_BITS {
        BitContainer::MAX
    } else {
        (1usize << nb_bits) - 1
    }
}
