use core::mem::size_of;

use crate::{ErrorCode, Result};

/// Returns whether `src` has `len` bytes at `pos`.
pub(crate) fn can_read(src: &[u8], pos: usize, len: usize) -> bool {
    pos.checked_add(len).is_some_and(|end| end <= src.len())
}

/// Reads a little endian `u16` from the start of `src`.
pub(crate) fn read_le16(src: &[u8]) -> Result<u16> {
    if src.len() < 2 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    Ok(u16::from_le_bytes([src[0], src[1]]))
}

/// Reads a little endian number of 24 bits from the start of `src`.
pub(crate) fn read_le24(src: &[u8]) -> u32 {
    u32::from(src[0]) | (u32::from(src[1]) << 8) | (u32::from(src[2]) << 16)
}

/// Reads a little endian `u32` from the start of `src`.
pub(crate) fn read_le32(src: &[u8]) -> Result<u32> {
    if src.len() < 4 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    Ok(u32::from_le_bytes([src[0], src[1], src[2], src[3]]))
}

/// Reads a little endian `u64` from the start of `src`.
pub(crate) fn read_le64(src: &[u8]) -> Result<u64> {
    if src.len() < 8 {
        return Err(ErrorCode::SrcSizeWrong);
    }
    Ok(u64::from_le_bytes([
        src[0], src[1], src[2], src[3], src[4], src[5], src[6], src[7],
    ]))
}

/// Reads a little endian `u32` at `pos`.
///
/// # Safety
///
/// `src` has at least `pos + 4` bytes.
#[inline(always)]
pub(crate) unsafe fn load_le32_unchecked(src: &[u8], pos: usize) -> u32 {
    debug_assert!(can_read(src, pos, 4));
    // SAFETY: The caller guarantees 4 bytes at `pos`, and the read accepts any alignment.
    u32::from_le(unsafe { src.as_ptr().add(pos).cast::<u32>().read_unaligned() })
}

/// Reads a little endian `u64` at `pos`.
///
/// # Safety
///
/// `src` has at least `pos + 8` bytes.
#[inline(always)]
pub(crate) unsafe fn load_le64_unchecked(src: &[u8], pos: usize) -> u64 {
    debug_assert!(can_read(src, pos, 8));
    // SAFETY: The caller guarantees 8 bytes at `pos`, and the read accepts any alignment.
    u64::from_le(unsafe { src.as_ptr().add(pos).cast::<u64>().read_unaligned() })
}

/// Writes a little endian `u16` to the start of `dst`.
pub(crate) fn write_le16(dst: &mut [u8], value: u16) -> Result<()> {
    if dst.len() < 2 {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[..2].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Writes a little endian `u32` to the start of `dst`.
pub(crate) fn write_le32(dst: &mut [u8], value: u32) -> Result<()> {
    if dst.len() < 4 {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[..4].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Writes a little endian `u64` to the start of `dst`.
pub(crate) fn write_le64(dst: &mut [u8], value: u64) -> Result<()> {
    if dst.len() < 8 {
        return Err(ErrorCode::DstSizeTooSmall);
    }
    dst[..8].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Writes a little endian `usize` to the start of `dst`.
pub(crate) fn write_usize(dst: &mut [u8], value: usize) {
    let bytes = value.to_le_bytes();
    dst[..size_of::<usize>()].copy_from_slice(&bytes);
}

/// Reads a little endian `u32` at `pos`.
#[inline(always)]
pub(crate) fn load_le32(src: &[u8], pos: usize) -> u32 {
    let mut bytes = [0; 4];
    bytes.copy_from_slice(&src[pos..pos + 4]);
    u32::from_le_bytes(bytes)
}

/// Reads a little endian `u64` at `pos`.
#[inline(always)]
pub(crate) fn load_le64(src: &[u8], pos: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&src[pos..pos + 8]);
    u64::from_le_bytes(bytes)
}

/// Asks the processor to load the cache line at `address`, which can be any address.
#[inline(always)]
pub(crate) fn prefetch_l1<T>(address: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use core::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        // SAFETY: SSE belongs to every x86-64 processor. A prefetch is a hint that never faults and
        // does not access memory in the sense of the language.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(address.cast()) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = address;
    }
}
