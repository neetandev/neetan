use super::{DecodeOptions, Result, dict::load_dictionary, huf, seq};

/// Repeated offsets at the start of a frame.
pub(super) const REP_START_VALUE: [usize; 3] = [1, 4, 8];

/// State of a decoder: the tables and offsets that later blocks can reuse.
pub(crate) struct DContext {
    pub(super) max_window_size: u64,
    pub(super) dict_id: u32,
    pub(super) fse_entropy: bool,
    pub(super) rep: [usize; 3],
    pub(super) lit_entropy: bool,
    pub(super) huf_table: Option<huf::DTable>,
    pub(super) ll_table: seq::SeqTable,
    pub(super) of_table: seq::SeqTable,
    pub(super) ml_table: seq::SeqTable,
    pub(super) ll_table_default: bool,
    pub(super) of_table_default: bool,
    pub(super) ml_table_default: bool,
}

impl DContext {
    /// Returns a context for the first frame.
    pub(super) const fn new(options: DecodeOptions) -> Self {
        Self {
            max_window_size: options.max_window_size as u64,
            dict_id: 0,
            fse_entropy: false,
            rep: REP_START_VALUE,
            lit_entropy: false,
            huf_table: None,
            ll_table: seq::SeqTable::new(),
            of_table: seq::SeqTable::new(),
            ml_table: seq::SeqTable::new(),
            ll_table_default: true,
            of_table_default: true,
            ml_table_default: true,
        }
    }

    /// Forgets the tables, the offsets and the dictionary of the last frame.
    pub(super) fn reset_entropy(&mut self) {
        self.fse_entropy = false;
        self.dict_id = 0;
        self.rep = REP_START_VALUE;
        self.lit_entropy = false;
        self.huf_table = None;
        self.ll_table_default = true;
        self.of_table_default = true;
        self.ml_table_default = true;
    }

    /// Returns the current table of the literal lengths.
    pub(super) fn ll_table_ref(&self) -> &seq::SeqTable {
        if self.ll_table_default {
            &seq::DEFAULT_LL_TABLE
        } else {
            &self.ll_table
        }
    }

    /// Returns the current table of the offsets.
    pub(super) fn of_table_ref(&self) -> &seq::SeqTable {
        if self.of_table_default {
            &seq::DEFAULT_OF_TABLE
        } else {
            &self.of_table
        }
    }

    /// Returns the current table of the match lengths.
    pub(super) fn ml_table_ref(&self) -> &seq::SeqTable {
        if self.ml_table_default {
            &seq::DEFAULT_ML_TABLE
        } else {
            &self.ml_table
        }
    }
}

/// Prepared dictionary state for repeated decompression.
#[derive(Clone)]
pub struct DecodeDictionary<'a> {
    pub(super) dict_id: u32,
    pub(super) dict_content: &'a [u8],
    pub(super) fse_entropy: bool,
    pub(super) rep: [usize; 3],
    pub(super) lit_entropy: bool,
    pub(super) huf_table: Option<huf::DTable>,
    pub(super) ll_table: seq::SeqTable,
    pub(super) of_table: seq::SeqTable,
    pub(super) ml_table: seq::SeqTable,
    pub(super) ll_table_default: bool,
    pub(super) of_table_default: bool,
    pub(super) ml_table_default: bool,
}

impl<'a> DecodeDictionary<'a> {
    /// Parses and prepares a raw or full Zstandard dictionary.
    pub fn new(dict: &'a [u8]) -> Result<Self> {
        let mut dctx = DContext::new(DecodeOptions::DEFAULT);
        let dict_content = load_dictionary(&mut dctx, dict)?;
        Ok(Self {
            dict_id: dctx.dict_id,
            dict_content,
            fse_entropy: dctx.fse_entropy,
            rep: dctx.rep,
            lit_entropy: dctx.lit_entropy,
            huf_table: dctx.huf_table,
            ll_table: dctx.ll_table,
            of_table: dctx.of_table,
            ml_table: dctx.ml_table,
            ll_table_default: dctx.ll_table_default,
            of_table_default: dctx.of_table_default,
            ml_table_default: dctx.ml_table_default,
        })
    }

    /// Returns the dictionary id, or zero for raw content dictionaries.
    pub fn dict_id(&self) -> u32 {
        self.dict_id
    }

    /// Returns the dictionary content used as match history.
    pub fn dict_content(&self) -> &'a [u8] {
        self.dict_content
    }
}
