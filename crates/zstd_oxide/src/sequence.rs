/// Largest match length code.
pub(crate) const MAX_ML: usize = 52;
/// Largest literal length code.
pub(crate) const MAX_LL: usize = 35;
/// Largest offset code of the predefined table.
pub(crate) const DEFAULT_MAX_OFF: usize = 28;
/// Largest offset code.
pub(crate) const MAX_OFF: usize = 31;
/// Largest code of all three kinds.
pub(crate) const MAX_SEQ: usize = MAX_ML;

/// Largest table log of the match length codes.
pub(crate) const ML_FSE_LOG: u32 = 9;
/// Largest table log of the literal length codes.
pub(crate) const LL_FSE_LOG: u32 = 9;
/// Largest table log of the offset codes.
pub(crate) const OFF_FSE_LOG: u32 = 8;
/// Largest table log of all three codes.
pub(crate) const MAX_FSE_LOG: u32 = 9;
/// Number of entries in the largest table.
pub(crate) const MAX_FSE_TABLE_SIZE: usize = 1 << MAX_FSE_LOG;

/// Table log of the predefined literal length table.
pub(crate) const LL_DEFAULT_NORM_LOG: u32 = 6;
/// Table log of the predefined match length table.
pub(crate) const ML_DEFAULT_NORM_LOG: u32 = 6;
/// Table log of the predefined offset table.
pub(crate) const OF_DEFAULT_NORM_LOG: u32 = 5;

/// Normalized counts of the predefined literal length table.
pub(crate) const LL_DEFAULT_NORM: [i16; MAX_LL + 1] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
/// Normalized counts of the predefined match length table.
pub(crate) const ML_DEFAULT_NORM: [i16; MAX_ML + 1] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
/// Normalized counts of the predefined offset table.
pub(crate) const OF_DEFAULT_NORM: [i16; DEFAULT_MAX_OFF + 1] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

/// Smallest literal length of each code.
pub(crate) const LL_BASE: [u32; MAX_LL + 1] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    0x80, 0x100, 0x200, 0x400, 0x800, 0x1000, 0x2000, 0x4000, 0x8000, 0x10000,
];
/// Smallest offset of each code.
pub(crate) const OF_BASE: [u32; MAX_OFF + 1] = [
    0, 1, 1, 5, 0xD, 0x1D, 0x3D, 0x7D, 0xFD, 0x1FD, 0x3FD, 0x7FD, 0xFFD, 0x1FFD, 0x3FFD, 0x7FFD,
    0xFFFD, 0x1FFFD, 0x3FFFD, 0x7FFFD, 0xFFFFD, 0x1FFFFD, 0x3FFFFD, 0x7FFFFD, 0xFFFFFD, 0x1FFFFFD,
    0x3FFFFFD, 0x7FFFFFD, 0xFFFFFFD, 0x1FFFFFFD, 0x3FFFFFFD, 0x7FFFFFFD,
];
/// Smallest match length of each code.
pub(crate) const ML_BASE: [u32; MAX_ML + 1] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 0x83, 0x103, 0x203,
    0x403, 0x803, 0x1003, 0x2003, 0x4003, 0x8003, 0x10003,
];
/// Number of additional bits of each literal length code.
pub(crate) const LL_BITS: [u8; MAX_LL + 1] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
/// Number of additional bits of each offset code.
pub(crate) const OF_BITS: [u8; MAX_OFF + 1] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];
/// Number of additional bits of each match length code.
pub(crate) const ML_BITS: [u8; MAX_ML + 1] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];
