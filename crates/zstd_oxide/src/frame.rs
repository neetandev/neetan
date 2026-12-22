/// Magic number for standard Zstandard frames.
pub(crate) const ZSTD_MAGICNUMBER: u32 = 0xFD2F_B528;
/// Magic number for Zstandard dictionary headers.
pub(crate) const ZSTD_MAGIC_DICTIONARY: u32 = 0xEC30_A437;
/// Base magic number for skippable Zstandard frames.
pub(crate) const ZSTD_MAGIC_SKIPPABLE_START: u32 = 0x184D_2A50;

/// Bits that all magic numbers of skippable frames share.
pub(crate) const ZSTD_MAGIC_SKIPPABLE_MASK: u32 = 0xFFFF_FFF0;

/// Base 2 logarithm of the largest block content.
pub(crate) const ZSTD_BLOCKSIZELOG_MAX: usize = 17;
/// Largest number of decompressed bytes in a block.
pub(crate) const ZSTD_BLOCKSIZE_MAX: usize = 1 << ZSTD_BLOCKSIZELOG_MAX;
/// Size of a block header.
pub(crate) const ZSTD_BLOCKHEADERSIZE: usize = 3;
/// Size of a magic number.
pub(crate) const ZSTD_FRAMEIDSIZE: usize = 4;
/// Size of the header of a skippable frame.
pub(crate) const ZSTD_SKIPPABLEHEADERSIZE: usize = 8;
/// Largest size of the header of a standard frame.
pub(crate) const ZSTD_FRAMEHEADERSIZE_MAX: usize = 18;

/// Smallest window log of the format.
pub(crate) const ZSTD_WINDOWLOG_ABSOLUTEMIN: u32 = 10;
/// Largest window log for 32 bit targets.
pub(crate) const ZSTD_WINDOWLOG_MAX_32: u32 = 30;
/// Largest window log for 64 bit targets.
pub(crate) const ZSTD_WINDOWLOG_MAX_64: u32 = 31;
/// Largest supported window log.
pub(crate) const ZSTD_WINDOWLOG_MAX: u32 = if usize::BITS == 32 {
    ZSTD_WINDOWLOG_MAX_32
} else {
    ZSTD_WINDOWLOG_MAX_64
};

/// Content size of a frame that declares none.
pub(crate) const ZSTD_CONTENTSIZE_UNKNOWN: u64 = u64::MAX;
