use core::{
    mem::{align_of, size_of},
    slice,
};

use super::{CompressionParameters, hist, huf, seq};
use crate::{ErrorCode, Result, frame::ZSTD_BLOCKSIZE_MAX};

/// Alignment of the match finder tables.
const ROW_TABLE_ALIGNMENT: usize = 64;

/// Buffers of one frame.
pub(super) struct EncoderWorkspace<'a> {
    pub(super) scratch: EncoderScratch<'a>,
    pub(super) history: &'a mut [u8],
}

/// Buffers of a prepared dictionary.
pub(super) struct PreparedDictionaryWorkspace<'a> {
    pub(super) hash_table: &'a mut [u32],
    pub(super) tag_table: &'a mut [u8],
    pub(super) history: &'a mut [u8],
}

/// Tables and buffers of the block compression.
pub(super) struct EncoderScratch<'a> {
    pub(super) hash_table: &'a mut [u32],
    pub(super) tag_table: &'a mut [u8],
    pub(super) sequences: &'a mut [seq::SeqDef],
    pub(super) ll_code: &'a mut [u8],
    pub(super) ml_code: &'a mut [u8],
    pub(super) of_code: &'a mut [u8],
    pub(super) literals: &'a mut [u8],
    pub(super) count_workspace: &'a mut [u32],
    pub(super) hist_workspace: &'a mut [u32],
    pub(super) presplit_workspace: &'a mut [u32],
}

impl<'a> EncoderWorkspace<'a> {
    /// Splits `workspace` into the buffers.
    pub(super) fn new(
        workspace: &'a mut [u8],
        c_params: &CompressionParameters,
        max_src_size: usize,
        dict_size: usize,
    ) -> Result<Self> {
        let block_size = max_src_size.clamp(1, ZSTD_BLOCKSIZE_MAX);
        let hash_entries = hash_table_entries(c_params)?;
        let tag_entries = tag_table_entries(c_params)?;
        let max_nb_seq = max_nb_seq(block_size)?;
        let history_len = history_buffer_len(c_params, max_src_size, dict_size)?;
        let mut allocator = WorkspaceAllocator::new(workspace);

        let hash_table = allocator.take_aligned_to::<u32>(hash_entries, ROW_TABLE_ALIGNMENT)?;
        let tag_table = allocator.take_bytes_aligned(tag_entries, ROW_TABLE_ALIGNMENT)?;
        let sequences = allocator.take_aligned::<seq::SeqDef>(max_nb_seq)?;
        let ll_code = allocator.take_bytes(max_nb_seq)?;
        let ml_code = allocator.take_bytes(max_nb_seq)?;
        let of_code = allocator.take_bytes(max_nb_seq)?;
        let literals = allocator.take_bytes(block_size)?;
        let count_workspace = allocator.take_aligned::<u32>(count_workspace_len())?;
        let hist_workspace = allocator.take_aligned::<u32>(hist::HIST_WKSP_SIZE_U32)?;
        let presplit_workspace = allocator.take_aligned::<u32>(super::presplit::WORKSPACE_U32)?;
        let history = allocator.take_bytes(history_len)?;

        Ok(Self {
            scratch: EncoderScratch {
                hash_table,
                tag_table,
                sequences,
                ll_code,
                ml_code,
                of_code,
                literals,
                count_workspace,
                hist_workspace,
                presplit_workspace,
            },
            history,
        })
    }
}

impl<'a> PreparedDictionaryWorkspace<'a> {
    /// Splits `workspace` into the buffers.
    pub(super) fn new(
        workspace: &'a mut [u8],
        c_params: &CompressionParameters,
        dict_size: usize,
    ) -> Result<Self> {
        let hash_entries = hash_table_entries(c_params)?;
        let tag_entries = tag_table_entries(c_params)?;
        let history_len = dictionary_prefix_len(c_params, dict_size)?;
        let mut allocator = WorkspaceAllocator::new(workspace);

        let hash_table = allocator.take_aligned_to::<u32>(hash_entries, ROW_TABLE_ALIGNMENT)?;
        let tag_table = allocator.take_bytes_aligned(tag_entries, ROW_TABLE_ALIGNMENT)?;
        let history = allocator.take_bytes(history_len)?;

        Ok(Self {
            hash_table,
            tag_table,
            history,
        })
    }
}

/// Returns the workspace size of one frame.
pub(super) fn workspace_bound(
    c_params: &CompressionParameters,
    max_src_size: usize,
    dict_size: usize,
) -> Result<usize> {
    let block_size = max_src_size.clamp(1, ZSTD_BLOCKSIZE_MAX);
    let hash_entries = hash_table_entries(c_params)?;
    let tag_entries = tag_table_entries(c_params)?;
    let max_nb_seq = max_nb_seq(block_size)?;
    let history_len = history_buffer_len(c_params, max_src_size, dict_size)?;

    let mut size = 0usize;
    add_aligned_to::<u32>(&mut size, hash_entries, ROW_TABLE_ALIGNMENT)?;
    add_bytes_aligned(&mut size, tag_entries, ROW_TABLE_ALIGNMENT)?;
    add_aligned::<seq::SeqDef>(&mut size, max_nb_seq)?;
    add_bytes(&mut size, max_nb_seq)?;
    add_bytes(&mut size, max_nb_seq)?;
    add_bytes(&mut size, max_nb_seq)?;
    add_bytes(&mut size, block_size)?;
    add_aligned::<u32>(&mut size, count_workspace_len())?;
    add_aligned::<u32>(&mut size, hist::HIST_WKSP_SIZE_U32)?;
    add_aligned::<u32>(&mut size, super::presplit::WORKSPACE_U32)?;
    add_bytes(&mut size, history_len)?;
    Ok(size)
}

/// Returns the workspace size of a prepared dictionary.
pub(super) fn cdict_workspace_bound(
    c_params: &CompressionParameters,
    dict_size: usize,
) -> Result<usize> {
    if dict_size == 0 {
        return Ok(0);
    }

    let hash_entries = hash_table_entries(c_params)?;
    let tag_entries = tag_table_entries(c_params)?;
    let history_len = dictionary_prefix_len(c_params, dict_size)?;

    let mut size = 0usize;
    add_aligned_to::<u32>(&mut size, hash_entries, ROW_TABLE_ALIGNMENT)?;
    add_bytes_aligned(&mut size, tag_entries, ROW_TABLE_ALIGNMENT)?;
    add_bytes(&mut size, history_len)?;
    Ok(size)
}

/// Returns the number of positions in the match finder table.
fn hash_table_entries(c_params: &CompressionParameters) -> Result<usize> {
    table_entries(c_params.hash_log)
}

/// Returns the number of tags in the match finder table.
fn tag_table_entries(c_params: &CompressionParameters) -> Result<usize> {
    table_entries(c_params.hash_log)
}

/// Returns the number of entries for a table log.
fn table_entries(table_log: u32) -> Result<usize> {
    if table_log >= usize::BITS {
        return Err(ErrorCode::ParameterOutOfBound);
    }
    1usize
        .checked_shl(table_log)
        .ok_or(ErrorCode::ParameterOutOfBound)
}

/// Returns the largest number of sequences in a block.
fn max_nb_seq(block_size: usize) -> Result<usize> {
    (block_size / seq::MINMATCH as usize)
        .checked_add(1)
        .ok_or(ErrorCode::WorkSpaceTooSmall)
}

/// Returns the size of the dictionary part inside of the window.
pub(super) fn dictionary_prefix_len(
    c_params: &CompressionParameters,
    dict_size: usize,
) -> Result<usize> {
    if dict_size == 0 {
        return Ok(0);
    }
    let window_log = c_params.window_log.min(usize::BITS - 1);
    let window_size = 1usize
        .checked_shl(window_log)
        .ok_or(ErrorCode::ParameterOutOfBound)?;
    Ok(dict_size.min(window_size))
}

/// Returns the size of a buffer for the dictionary and the input.
fn history_buffer_len(
    c_params: &CompressionParameters,
    max_src_size: usize,
    dict_size: usize,
) -> Result<usize> {
    let prefix_len = dictionary_prefix_len(c_params, dict_size)?;
    if prefix_len == 0 {
        return Ok(0);
    }
    prefix_len
        .checked_add(max_src_size)
        .ok_or(ErrorCode::WorkSpaceTooSmall)
}

/// Returns the number of elements in the largest histogram.
const fn count_workspace_len() -> usize {
    if huf::HUF_COUNT_SIZE > seq::MAX_ML as usize + 1 {
        huf::HUF_COUNT_SIZE
    } else {
        seq::MAX_ML as usize + 1
    }
}

/// Adds `len` elements of `T` to a size.
fn add_aligned<T>(size: &mut usize, len: usize) -> Result<()> {
    add_aligned_to::<T>(size, len, align_of::<T>())
}

/// Adds `len` elements of `T` with the given alignment to a size.
fn add_aligned_to<T>(size: &mut usize, len: usize, align: usize) -> Result<()> {
    debug_assert!(align >= align_of::<T>());
    add_alignment_slack(size, align)?;
    *size = align_up(*size, align)?;
    let bytes = len
        .checked_mul(size_of::<T>())
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    add_bytes(size, bytes)
}

/// Adds bytes with the given alignment to a size.
fn add_bytes_aligned(size: &mut usize, bytes: usize, align: usize) -> Result<()> {
    add_alignment_slack(size, align)?;
    add_bytes(size, bytes)
}

/// Adds the padding of an alignment to a size.
fn add_alignment_slack(size: &mut usize, align: usize) -> Result<()> {
    debug_assert!(align.is_power_of_two());
    *size = size
        .checked_add(align - 1)
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    Ok(())
}

/// Adds bytes to a size.
fn add_bytes(size: &mut usize, bytes: usize) -> Result<()> {
    *size = size
        .checked_add(bytes)
        .ok_or(ErrorCode::WorkSpaceTooSmall)?;
    Ok(())
}

/// Rounds `value` up to a multiple of `align`.
fn align_up(value: usize, align: usize) -> Result<usize> {
    debug_assert!(align.is_power_of_two());
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
        .ok_or(ErrorCode::WorkSpaceTooSmall)
}

/// A type without padding that accepts every bit pattern.
trait WorkspaceElement {}

impl WorkspaceElement for u8 {}

impl WorkspaceElement for u32 {}

impl WorkspaceElement for seq::SeqDef {}

/// Takes buffers from the start of a workspace.
struct WorkspaceAllocator<'a> {
    remaining: &'a mut [u8],
}

impl<'a> WorkspaceAllocator<'a> {
    /// Starts with the whole workspace.
    fn new(workspace: &'a mut [u8]) -> Self {
        Self {
            remaining: workspace,
        }
    }

    /// Takes `len` bytes.
    fn take_bytes(&mut self, len: usize) -> Result<&'a mut [u8]> {
        if len > self.remaining.len() {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }

        let remaining = core::mem::take(&mut self.remaining);
        let (taken, rest) = remaining.split_at_mut(len);
        self.remaining = rest;
        Ok(taken)
    }

    /// Takes `len` bytes with the given alignment.
    fn take_bytes_aligned(&mut self, len: usize, align: usize) -> Result<&'a mut [u8]> {
        self.take_aligned_to::<u8>(len, align)
    }

    /// Takes `len` elements.
    fn take_aligned<T: WorkspaceElement>(&mut self, len: usize) -> Result<&'a mut [T]> {
        self.take_aligned_to::<T>(len, align_of::<T>())
    }

    /// Takes `len` elements with the given alignment.
    fn take_aligned_to<T: WorkspaceElement>(
        &mut self,
        len: usize,
        align: usize,
    ) -> Result<&'a mut [T]> {
        debug_assert!(align.is_power_of_two());
        assert!(align >= align_of::<T>());

        let base = self.remaining.as_ptr().addr();
        let start = align_up(base, align)?
            .checked_sub(base)
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        let byte_len = len
            .checked_mul(size_of::<T>())
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        let end = start
            .checked_add(byte_len)
            .ok_or(ErrorCode::WorkSpaceTooSmall)?;
        if end > self.remaining.len() {
            return Err(ErrorCode::WorkSpaceTooSmall);
        }

        let remaining = core::mem::take(&mut self.remaining);
        let (_, aligned_and_rest) = remaining.split_at_mut(start);
        let (taken, rest) = aligned_and_rest.split_at_mut(byte_len);
        self.remaining = rest;

        // SAFETY: `taken` has `len * size_of::<T>()` bytes and `start` aligns it to at least
        // `align_of::<T>()`. A `WorkspaceElement` accepts the initialized bytes as they are and
        // leaves them initialized. The result keeps the exclusive borrow of `taken`.
        Ok(unsafe { slice::from_raw_parts_mut(taken.as_mut_ptr().cast::<T>(), len) })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec;

    use super::*;
    use crate::encode::CompressionParameters;

    #[test]
    fn bound_is_sufficient_for_workspace_carving() {
        let params = CompressionParameters::for_level(1, 4096, 0);
        let bound = workspace_bound(&params, 4096, 0).unwrap();
        let mut workspace = vec![0u8; bound];

        let carved = EncoderWorkspace::new(&mut workspace, &params, 4096, 0).unwrap();

        assert_eq!(carved.scratch.hash_table.len(), 1usize << params.hash_log);
        assert_eq!(carved.scratch.tag_table.len(), 1usize << params.hash_log);
        assert_eq!(
            carved.scratch.hash_table.as_ptr() as usize & (ROW_TABLE_ALIGNMENT - 1),
            0
        );
        assert_eq!(
            carved.scratch.tag_table.as_ptr() as usize & (ROW_TABLE_ALIGNMENT - 1),
            0
        );
        assert_eq!(carved.scratch.literals.len(), 4096);
        assert!(carved.history.is_empty());
    }

    #[test]
    fn bound_includes_raw_dictionary_history_buffer() {
        let params = CompressionParameters::for_level(1, 4096, 2048);
        let bound = workspace_bound(&params, 4096, 2048).unwrap();
        let mut workspace = vec![0u8; bound];

        let carved = EncoderWorkspace::new(&mut workspace, &params, 4096, 2048).unwrap();

        assert_eq!(carved.history.len(), 2048 + 4096);
    }

    #[test]
    fn too_small_workspace_is_rejected() {
        let params = CompressionParameters::for_level(1, 4096, 0);
        let bound = workspace_bound(&params, 4096, 0).unwrap();
        let mut workspace = vec![0u8; bound / 2];

        let err = match EncoderWorkspace::new(&mut workspace, &params, 4096, 0) {
            Ok(_) => panic!("workspace unexpectedly carved"),
            Err(err) => err,
        };

        assert_eq!(err, ErrorCode::WorkSpaceTooSmall);
    }
}
