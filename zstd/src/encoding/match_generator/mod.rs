//! Matching algorithm used find repeated parts in the original data
//!
//! The Zstd format relies on finden repeated sequences of data and compressing these sequences as instructions to the decoder.
//! A sequence basically tells the decoder "Go back X bytes and copy Y bytes to the end of your decode buffer".
//!
//! The task here is to efficiently find matches in the already encoded data for the current suffix of the not yet encoded data.

use alloc::vec::Vec;
// SIMD/CRC intrinsics now live in `crate::encoding::fastpath::*` where they
// sit under per-CPU `#[target_feature]` umbrellas; no architecture-specific
// intrinsic imports remain in this file.
use super::CompressionLevel;
use super::Matcher;
use super::Sequence;
#[cfg(test)]
use super::cost_model::HC_MAX_LIT;
#[cfg(test)]
use super::cost_model::{
    HC_BITCOST_MULTIPLIER, HC_OPT_NUM, HC_PREDEF_THRESHOLD, HcOptState, HcOptimalCostProfile,
};
#[cfg(test)]
use super::cost_model::{HC_BLOCKSIZE_MAX, HC_MAX_LL, HC_MAX_ML, HC_MAX_OFF, HcOptPriceType};
use super::dfast::DfastMatchGenerator;
use super::fastpath::EncodeTier;
#[cfg(test)]
use super::hc::HC_MIN_MATCH_LEN;
#[cfg(test)]
use super::match_table::storage::HC3_HASH_LOG;
use super::sequences::{ExternalSequence, SequenceProducer};
// FAST_HASH_FILL_STEP test-only re-export was tied to the legacy
// SuffixStore MatchGenerator's interleaved hash-fill stride. The
// upstream zstd-shape Fast kernel walks ip0 with kSearchStrength step-skip
// acceleration instead, so the constant has no consumer in the
// remaining live test set today.
#[cfg(test)]
use super::match_table::helpers::INCOMPRESSIBLE_SKIP_STEP;
use super::match_table::helpers::MIN_MATCH_LEN;
#[cfg(test)]
use super::match_table::helpers::common_prefix_len;
#[cfg(test)]
use super::opt::ldm::HcRawSeq;
#[cfg(test)]
use super::opt::types::{HcCandidateQuery, MatchCandidate, OptMatch};
use super::row::RowMatchGenerator;
use super::simple::fast_matcher::{
    FAST_LEVEL_1_HASH_LOG, FAST_LEVEL_1_MLS, FastKernelMatcher, TableCarry,
};
use super::workspace::HistoryBuf;

pub(crate) const DFAST_MIN_MATCH_LEN: usize = 5;
pub(crate) const ROW_MIN_MATCH_LEN: usize = 5;
// Upstream zstd `clevels.h:31` at level 3 large-input bucket sets
// `hashLog = 17` (the long-hash table) and `chainLog = 16` (the
// short-hash table — upstream zstd names this `chainTable` even though for
// dfast it's used as a plain single-slot hash). Each table holds one
// `U32` per slot; the upstream zstd overwrites on collision and recovers
// compression quality via the inline `_search_next_long` retry
// (after a short-hash hit, probes `hashLong[hl1]` at `ip + 1` and
// keeps the longer match).
//
// We mirror that storage layout: single `u32` per bucket (no
// `[u32; N]` array), `long_hash` sized `1 << DFAST_HASH_BITS` and
// `short_hash` one bit smaller via `DFAST_SHORT_HASH_BITS_DELTA`.
// Two-table footprint at Level 3: `2^17 × 4 + 2^16 × 4 = 768 KiB`,
// exact upstream parity. The `_search_next_long` retry lives in
// `DfastMatchGenerator::hash_candidate` (called via
// `best_match`). Earlier revisions kept a
// 4-slot bucket per hash position; that paid 4× the upstream zstd memory
// without measurable ratio gain once the retry was in place.
pub(crate) const DFAST_HASH_BITS: usize = 17;
/// Difference between `long_hash_bits` and `short_hash_bits` —
/// upstream zstd `hashLog - chainLog` is 1 at every dfast level (`clevels.h`
/// level 2: 16-15=1; level 3: 17-16=1). The short hash is one bit
/// smaller than the long hash so the per-bucket footprint matches
/// upstream zstd sizing exactly.
pub(crate) const DFAST_SHORT_HASH_BITS_DELTA: usize = 1;
/// Sentinel value for an empty slot in the dfast hash tables. Real
/// positions are stored as `(abs_pos - position_base + 1) as u32`, so
/// `0` is reserved as the "empty" marker and a true relative offset
/// of `0` never appears in the table. Mirrors the LDM table's
/// `LdmEntry.offset == 0` convention (see `encoding/ldm/table.rs`)
/// so both rebasing structures share
/// one sentinel scheme.
pub(crate) const DFAST_EMPTY_SLOT: u32 = 0;

/// Guard band reserved above the high-water mark before triggering a
/// rebase on the Dfast hash tables. When the next insert would push a
/// relative offset above `u32::MAX - DFAST_REBASE_GUARD_BAND`, the
/// table calls `reduce(GUARD_BAND)` to shift every slot down and
/// advance `position_base` so future inserts stay inside the `u32`
/// window. Same scheme as `encoding/ldm/table.rs`.
pub(crate) const DFAST_REBASE_GUARD_BAND: u32 = 1u32 << 30;

/// What a rebase of `u32` positions takes off every stored position for a
/// `window`, in the dfast and long-distance tables: the guard band, or less
/// where the window leaves less of the `u32` range above it. A rebase fires
/// once a position passes `u32::MAX - reducer`, so the window's oldest byte
/// then sits above `u32::MAX - reducer - window`, which this keeps above the
/// reducer by two blocks: the whole window stays addressable through the
/// rebase, as upstream's correction keeps every index up to `maxDist` in the
/// past valid (`ZSTD_window_correctOverflow`). Up to a 2^30 window (and a
/// dictionary under it) that is the guard band.
pub(crate) fn rebase_reducer(window: usize) -> u32 {
    // `window <= MAX_PRIMED_WINDOW_SIZE`, which leaves well over two blocks of
    // the `u32` range above it.
    debug_assert!(window <= super::match_table::storage::MAX_PRIMED_WINDOW_SIZE);
    let spare = (u32::MAX as usize - window - 2 * crate::common::MAX_BLOCK_SIZE as usize) / 2;
    spare.min(DFAST_REBASE_GUARD_BAND as usize) as u32
}
// `kSearchStrength` (upstream `zstd_compress_internal.h:32`). The dfast step
// ramp grows one position every `1 << kSearchStrength` = 256 bytes travelled
// (upstream `kStepIncr`, zstd_double_fast.c:131). A smaller value accelerates
// the scan faster and skips source positions upstream still inserts, which
// drops the short matches upstream finds at a block start — so the
// `#167`-disabled path must use the upstream 8 to stay byte-identical.
pub(crate) const DFAST_SKIP_SEARCH_STRENGTH: usize = 8;
pub(crate) const DFAST_SKIP_STEP_GROWTH_INTERVAL: usize = 1 << DFAST_SKIP_SEARCH_STRENGTH;
/// How densely dfast indexes a block it wrote off without searching.
///
/// The block is not searched, so the only reason to index it at all is that a
/// LATER block may duplicate it, and a duplicate is block-sized: the search
/// that scans it meets an indexed position within one step, which is far inside
/// what it scans anyway. Indexing at every sixteenth position instead cost a
/// third of the encode on incompressible input — two tables, sixty-five
/// thousand stores per mebibyte — for a proximity nothing needs. Fast reads the
/// same reasoning from
/// [`RAW_SKIP_INDEX_STEP`](crate::encoding::incompressible::RAW_SKIP_INDEX_STEP).
pub(crate) const DFAST_INCOMPRESSIBLE_SKIP_STEP: usize =
    crate::encoding::incompressible::RAW_SKIP_INDEX_STEP;
pub(crate) const ROW_HASH_BITS: usize = 20;
pub(crate) const ROW_LOG: usize = 5;
pub(crate) const ROW_SEARCH_DEPTH: usize = 16;
pub(crate) const ROW_TARGET_LEN: usize = 48;
pub(crate) const ROW_TAG_BITS: usize = 8;
pub(crate) const ROW_EMPTY_SLOT: u32 = u32::MAX;
pub(crate) const ROW_HASH_KEY_LEN: usize = 4;
// HC_PRIME3BYTES / HC_PRIME4BYTES moved to match_table::storage
// alongside the hash helpers in Phase 1e Stage A. Only the test
// module references the constants directly (production code goes
// through `MatchTable::hash_value_with_mls`).
#[cfg(test)]
use super::match_table::storage::{HC_PRIME3BYTES, HC_PRIME4BYTES};

// HC_HASH_LOG / HC_CHAIN_LOG / HC3_HASH_LOG / HC_EMPTY live on the
// shared storage module so MatchTable methods can reference them
// without pulling in this module. Re-imported here so existing
// macros / configs / tests keep their unqualified names.
#[cfg(test)]
use super::match_table::storage::HC_EMPTY;
pub(crate) const HC_SEARCH_DEPTH: usize = 16;
pub(crate) const HC_TARGET_LEN: usize = 48;

// Per-level tuning config (the config structs + `LEVEL_TABLE` + the
// level→params resolution chain) lives in `levels::config`; the driver imports
// that resolution API here.
use super::levels::config::*;
// The HashChain / BT match generator + its optimal-parse machinery lives in
// `hc::generator`; the driver stores it in the `HashChain` storage variant.
use super::hc::generator::HcMatchGenerator;

// Dictionary prime + CDict-equivalent snapshot lifecycle. A child module so it
// can reach the driver's private `primed` / `reset_shape` state directly; the
// `Matcher` trait's dict entry points forward to its inherent `*_impl` helpers.
mod dict_prime;
// Long-distance matching: the search ahead of the blocks and the blocks
// matched around its matches. A child module for the same private access.
#[cfg(feature = "ldm")]
mod long_distance;

// `Strategy` and `StrategyTag` live in `crate::encoding::strategy`.
// The driver carries a `StrategyTag` field set at `reset()` and
// dispatches each block into a monomorphised `compress_block::<S>`
// per concrete strategy.

/// Backend storage for [`MatchGeneratorDriver`]. Exactly one match-finder
/// state lives in the driver at a time — the active variant. Backend
/// transitions in [`Matcher::reset`] release the current variant's tables and
/// then replace `storage` with a freshly constructed variant for the new
/// backend.
///
/// Replaces the prior pattern of four parallel fields (`match_generator`,
/// `dfast_match_generator: Option<…>`, `row_match_generator: Option<…>`,
/// `hc_match_generator: Option<…>`) + an `active_backend: BackendTag`
/// discriminator: the parallel layout kept drained inner structures
/// allocated across backend switches, and every per-frame/per-slice
/// driver operation had to dispatch on `active_backend` to pick the
/// right field. A single enum collapses the storage and makes the
/// dispatcher pattern-match on the storage variant directly — same
/// number of arms, but `storage.backend()` is now the canonical source
/// of truth and dead variants are dropped when the active backend
/// changes.
///
/// The variant is chosen by the resolved search method,
/// [`LevelParams::backend`](crate::encoding::levels::config::LevelParams::backend),
/// never by the level number alone: the search method comes from the
/// (level, source size) cParams row plus any parameter override, and the
/// size tier can change it. Level 11, for one, runs lazy2 on the Row backend
/// for a large source and btopt on the HashChain backend for 16 KiB or less.
/// Resolve the parameters for the input before assuming which backend runs.
#[derive(Clone)]
enum MatcherStorage {
    /// Upstream zstd `ZSTD_fast` family, for `SearchMethod::Fast`.
    /// Constructed by [`MatchGeneratorDriver::for_level`] for a Fast level
    /// and re-selected by [`Matcher::reset`] when that search method resolves.
    Simple(FastKernelMatcher),
    /// Upstream zstd `ZSTD_dfast` family — two-table hash chain, for
    /// `SearchMethod::DoubleFast`.
    Dfast(DfastMatchGenerator),
    /// Upstream zstd `lazy_generic` parse (`ZSTD_greedy` / `ZSTD_lazy` /
    /// `ZSTD_lazy2` / `ZSTD_btlazy2`), for `SearchMethod::RowHash` and
    /// `SearchMethod::BinaryTreeLazy`. The Row backend itself searches a hash
    /// chain instead of rows when the resolved window is small.
    Row(RowMatchGenerator),
    /// The binary-tree matcher of the optimal parsers (`btopt` / `btultra` /
    /// `btultra2`), for `SearchMethod::BinaryTree`.
    HashChain(HcMatchGenerator),
}

impl MatcherStorage {
    /// Heap bytes the active backend variant holds (tables, history, scratch).
    fn heap_size(&self) -> usize {
        match self {
            Self::Simple(m) => m.heap_size(),
            Self::Dfast(m) => m.heap_size(),
            Self::Row(m) => m.heap_size(),
            Self::HashChain(m) => m.heap_size(),
        }
    }

    /// Capacity of the buffer blocks are read into, for the backends that
    /// ingest in place. A frame sized up front reserves this exactly; one that
    /// grew into it lands on a doubling step instead, which is what makes the
    /// difference observable to a test.
    #[cfg(test)]
    fn ingest_capacity(&self) -> usize {
        match self {
            Self::Simple(m) => m.history_capacity(),
            Self::Dfast(m) => m.history.capacity(),
            Self::Row(m) => m.history.capacity(),
            Self::HashChain(m) => m.table.history.capacity(),
        }
    }

    /// See the backends' `set_dictionary_index_floor`.
    fn set_dictionary_index_floor(&mut self, floor: usize) {
        match self {
            Self::Simple(m) => m.set_dictionary_index_floor(floor),
            Self::Dfast(m) => m.set_dictionary_index_floor(floor),
            Self::Row(m) => m.set_dictionary_index_floor(floor),
            Self::HashChain(m) => m.table.set_dictionary_index_floor(floor),
        }
    }

    /// Whether the backend's history may wrap as a ring once full rather than
    /// move its window to the front (see `DfastMatchGenerator::wrap_history`).
    fn set_ring_history(&mut self, ring: bool) {
        if let Self::Dfast(m) = self {
            m.set_ring(ring);
        }
    }

    /// Copy a dictionary the history holds borrowed into its own room, before
    /// the dictionary goes away (see [`HistoryBuf::release_borrowed`]).
    fn release_borrowed_history(&mut self) {
        match self {
            Self::Simple(m) => m.release_borrowed_history(),
            Self::Dfast(m) => m.history.release_borrowed(),
            Self::Row(m) => m.history.release_borrowed(),
            Self::HashChain(m) => m.table.history.release_borrowed(),
        }
    }

    /// The committed window of the owned history, oldest byte first.
    #[cfg(feature = "ldm")]
    fn committed_window(&self) -> &[u8] {
        match self {
            Self::Simple(m) => m.committed_window(),
            Self::Dfast(m) => m.live_history(),
            Self::Row(m) => m.live_history(),
            Self::HashChain(m) => m.table.live_history(),
        }
    }

    /// The whole input of a frame scanned in place, which only the Fast
    /// backend does under long-distance matching.
    #[cfg(feature = "ldm")]
    fn borrowed_window(&self) -> Option<&[u8]> {
        match self {
            Self::Simple(m) => m.borrowed_window(),
            Self::Dfast(_) | Self::Row(_) | Self::HashChain(_) => None,
        }
    }

    /// The committed window followed by the input read but not committed.
    #[cfg(feature = "ldm")]
    fn window_with_pending(&self) -> &[u8] {
        match self {
            Self::Simple(m) => m.window_with_pending(),
            Self::Dfast(m) => m.window_with_pending(),
            Self::Row(m) => m.window_with_pending(),
            Self::HashChain(m) => m.table.window_with_pending(),
        }
    }

    /// Length of the last committed block.
    #[cfg(feature = "ldm")]
    fn last_block_len(&self) -> usize {
        match self {
            Self::Simple(m) => m.last_committed_space().len(),
            Self::Dfast(m) => m.get_last_space().len(),
            Self::Row(m) => m.get_last_space().len(),
            Self::HashChain(m) => m.table.get_last_space().len(),
        }
    }

    /// See the backends' `uncommit_block`.
    #[cfg(feature = "ldm")]
    fn uncommit_block(&mut self, len: usize) {
        match self {
            Self::Simple(m) => m.uncommit_block(len),
            Self::Dfast(m) => m.uncommit_block(len),
            Self::Row(m) => m.uncommit_block(len),
            Self::HashChain(m) => m.table.uncommit_block(len),
        }
    }

    /// Commit `len` bytes of a block handed back by [`Self::uncommit_block`].
    /// The whole block fit the window when it was first committed, so a piece
    /// of it evicts nothing.
    #[cfg(feature = "ldm")]
    fn commit_piece(&mut self, len: usize) {
        match self {
            Self::Simple(m) => {
                let evicted = m.commit_block(len);
                debug_assert_eq!(evicted, 0, "a recommitted piece evicted window bytes");
            }
            Self::Dfast(m) => m.commit_block(len),
            Self::Row(m) => m.commit_block(len),
            Self::HashChain(m) => m.table.commit_block(len),
        }
    }

    /// See the backends' `skip_long_match`.
    #[cfg(feature = "ldm")]
    fn skip_long_match(&mut self) {
        match self {
            Self::Simple(m) => m.skip_long_match(),
            Self::Dfast(m) => m.skip_long_match(),
            Self::Row(m) => m.skip_long_match(),
            Self::HashChain(m) => m.table.skip_long_match(),
        }
    }

    /// See the backends' `note_long_match`. Returns the offset to report for
    /// the long match: the wire offset where the backend reports wire offsets
    /// (the Fast scan), the plain one otherwise.
    #[cfg(feature = "ldm")]
    fn note_long_match(&mut self, offset: usize, literal_len: usize) -> usize {
        match self {
            Self::Simple(m) => return m.note_long_match(offset, literal_len),
            Self::Dfast(m) => m.note_long_match(offset, literal_len),
            Self::Row(m) => m.note_long_match(offset, literal_len),
            Self::HashChain(m) => m.table.note_long_match(offset, literal_len),
        }
        offset
    }

    /// [`super::strategy::BackendTag`] family of the active variant.
    fn backend(&self) -> super::strategy::BackendTag {
        use super::strategy::BackendTag;
        match self {
            Self::Simple(_) => BackendTag::Simple,
            Self::Dfast(_) => BackendTag::Dfast,
            Self::Row(_) => BackendTag::Row,
            Self::HashChain(_) => BackendTag::HashChain,
        }
    }
}

/// This is the default implementation of the `Matcher` trait. It allocates and reuses the buffers when possible.
pub struct MatchGeneratorDriver {
    /// Active match-finder state. Exactly one backend lives here at a
    /// time; [`Matcher::reset`] swaps in a freshly constructed variant for
    /// the new backend. `storage.backend()` is the canonical source of
    /// truth for the parse family; `strategy_tag` carries the
    /// compile-time strategy chosen at the last `reset()`.
    storage: MatcherStorage,
    // Compile-time strategy tag resolved at `reset()` from the
    // requested `CompressionLevel`'s `LevelParams`. The driver's
    // hot-block dispatcher in `blocks/compressed.rs` matches on
    // this tag to enter the corresponding `Strategy`
    // monomorphisation (`compress_block::<S>`).
    strategy_tag: super::strategy::StrategyTag,
    // Decoupled search-method axis resolved at `reset()` from
    // `LevelParams.search`. The per-block dispatcher routes on this
    // (not on `strategy_tag`) so a level's parse and search backend can
    // be chosen independently. The `BinaryTree` arm still consults
    // `strategy_tag` to pick the opt `Strategy` ZST.
    search: super::strategy::SearchMethod,
    // Decoupled parse-mode axis resolved at `reset()` from
    // `LevelParams::parse()`. Independent of `search`: greedy / lazy /
    // lazy2 can run on any non-opt search backend. The backends still
    // read their own `lazy_depth` (kept in sync at `reset()`); this is
    // the authoritative parse selector for the dispatcher.
    pub(crate) parse: super::strategy::ParseMode,
    /// Test-only per-level recipe override applied in `reset()` before
    /// backend selection. Lets the parse×search matrix be exercised
    /// without editing `LEVEL_TABLE`; never compiled into production.
    #[cfg(test)]
    config_override: Option<(super::strategy::SearchMethod, super::strategy::ParseMode)>,
    /// Fine-grained per-knob overrides from the public
    /// [`super::parameters::CompressionParameters`] surface (#27).
    /// `None` (or an all-`None` [`super::parameters::ParamOverrides`])
    /// keeps the resolved level geometry byte-identical to plain
    /// level-based compression. Applied in [`Matcher::reset`] after the
    /// level params are resolved, before backend selection. Persists
    /// across resets (it is frame configuration, not a one-shot) until
    /// the caller changes it.
    param_overrides: Option<super::parameters::ParamOverrides>,
    /// Chunk a dictionary is primed in: `base_slice_size` capped by the
    /// frame's window.
    slice_size: usize,
    base_slice_size: usize,
    // Frame header window size must stay at the configured live-window budget.
    // Dictionary retention expands internal matcher capacity only.
    reported_window_size: usize,
    // Tracks currently retained bytes that originated from primed dictionary
    // history and have not been evicted yet.
    dictionary_retained_budget: usize,
    // Source size hint for next frame (set via set_source_size_hint, cleared on reset).
    source_size_hint: Option<u64>,
    // Dictionary sizes for the next frame (set via set_dictionary_size_hint,
    // consumed on reset): the serialized size keys the CDict cParams tier the
    // frame runs (upstream `ZSTD_getCParamRowSize` on `dictSize`), the content
    // size the dictionary tables and attach cutoffs.
    dictionary_size_hint: Option<super::DictionarySizes>,
    // Normalized `ceil_log2` bucket of the frame's source-size hint, captured at
    // `reset` (where `source_size_hint` is consumed) via [`source_size_ceil_log`].
    // `None` means the frame was unhinted. Bounds the dfast table widths; the
    // primed-snapshot key is the resolved shape ([`reset_shape`](Self::reset_shape)),
    // not this bucket.
    reset_size_log: Option<u8>,
    /// The resolution of the dictionary frame the last reset prepared, `None`
    /// without a dictionary: how the frame uses its dictionary, read by every
    /// backend's layout and prime.
    dict_frame: Option<crate::encoding::levels::config::FrameParams>,
    // Hint-resolved matcher shape from the last `reset`: the [`LevelParams`], the
    // active backend's applied Dfast/Row hash-table width (`0` for HC/Fast), the
    // Fast attach-vs-copy mode and the Fast slot format. Combined with the
    // frame's level into the [`PrimedKey`] that keys the primed snapshot, so it
    // is only restored into a reset that resolved the identical matcher. `None`
    // before the first `reset`.
    reset_shape: Option<(LevelParams, usize, bool, bool)>,
    /// How much of the frame's dictionary the match-finder tables index, as
    /// a log of its suffix length: from the CDict's cParams, so every frame
    /// of one dictionary indexes the same part of it, as every frame upstream
    /// takes the CDict's tables (`ZSTD_loadDictionaryContent`). `None`
    /// without a dictionary.
    dict_reach_log: Option<u32>,
    /// The last dictionary frame's resolved params, which the next frame of
    /// the same dictionary and source size reuses.
    dict_params: crate::encoding::levels::config::DictParamsMemo,
    /// `dict_frame` already holds the next dictionary frame's params as the
    /// encoder resolved them (set by [`Self::set_dict_frame_params`],
    /// consumed on reset), so the reset keeps them where they are rather
    /// than resolving the frame again.
    dict_frame_preset: bool,
    // One-shot borrowed block range `[start, end)` staged by the borrowed
    // Fast frame path (`set_borrowed_block`) for the NEXT
    // `start_matching` / `skip_matching_with_hint`. `Some` routes that
    // call to the Simple backend's borrowed scan instead of the owned
    // committed-block path; consumed (reset to `None`) by the routed
    // call. Always `None` on the owned streaming path.
    borrowed_pending: Option<(usize, usize)>,
    /// Length of the borrowed one-shot input, the whole frame's, while it is
    /// registered; 0 otherwise.
    borrowed_len: usize,
    /// CDict-equivalent: snapshot of the post-prime matcher state taken
    /// once after the first dictionary prime — the backend `storage`
    /// (hash tables + dictionary history + offset history + window) plus
    /// the driver-level `dictionary_retained_budget`, the only two pieces
    /// `prime_with_dictionary` writes. Subsequent frames restore this
    /// (a table memcpy) instead of re-hashing every dictionary position,
    /// mirroring upstream zstd `ZSTD_compressBegin_usingCDict` copying the
    /// precomputed `cdict->matchState`. Invalidated when the dictionary
    /// changes; keyed by the [`PrimedKey`] resolved matcher shape so a snapshot
    /// is only restored into a reset that produces the same matcher — see
    /// `restore_primed_dictionary`.
    ///
    /// Boxed with `primed_spare`: a backend's state is the largest part of
    /// the driver, a fresh compressor never holds either, and every move of
    /// the compressor would copy their room.
    primed: Option<alloc::boxed::Box<(MatcherStorage, usize, PrimedKey)>>,
    /// The snapshot a dictionary change set aside, kept for its buffers: the
    /// next dictionary's snapshot is captured into them rather than cloned
    /// anew. Dropped with the dictionary when none is attached any more.
    primed_spare: Option<alloc::boxed::Box<MatcherStorage>>,
    /// Where the tables live when the driver is reset on its own through
    /// [`Matcher::reset`]; inside a compression context they live in the
    /// context's workspace instead and this stays empty.
    ///
    /// Boxed: a driver inside a context never uses it, and inline it was room
    /// every compressor built for one frame zeroed and moved for nothing.
    own_workspace: Option<alloc::boxed::Box<crate::encoding::workspace::Workspace>>,
    /// Whether this frame's input, handed over as one slice, is scanned in
    /// place rather than copied into the history. Decided at the reset,
    /// because it decides how large the history is laid out.
    frame_in_place: bool,
    /// Long-distance matcher, `Some` while the frame runs with it on. It
    /// belongs to the driver rather than to a backend, as upstream keeps
    /// `ldmState` beside the match state: every strategy reads the same one.
    #[cfg(feature = "ldm")]
    ldm: Option<super::ldm::LdmProducer>,
    /// The long-distance matches searched ahead of the blocks.
    #[cfg(feature = "ldm")]
    ldm_store: super::ldm::store::LdmSequenceStore,
    /// What the last search found, before the store takes it.
    #[cfg(feature = "ldm")]
    ldm_found: Vec<super::opt::ldm::HcRawSeq>,
    /// The long-distance sequences of the block being matched.
    #[cfg(feature = "ldm")]
    ldm_block: Vec<super::opt::ldm::HcRawSeq>,
    /// Stream position of the committed end, in the coordinates the
    /// long-distance matcher keeps its table in: the frame's first byte
    /// (its dictionary's, when it has one) is `0`.
    #[cfg(feature = "ldm")]
    ldm_committed_end: usize,
    /// Where the frame's dictionary ends in those coordinates, `0` without
    /// one: what a match may still reach while the window has not passed it.
    #[cfg(feature = "ldm")]
    ldm_dict_end: usize,
    /// Length of a block the long-distance matcher recommitted in pieces, so
    /// [`Matcher::get_last_space`] reports the whole block, not its last piece.
    #[cfg(feature = "ldm")]
    ldm_split_block: Option<usize>,
    /// A parser asked for each block in place of the backends, when one is
    /// installed (C `ZSTD_registerSequenceProducer`).
    producer: Option<ProducerSlot>,
    /// A producer (or its removal, `None`) set since the frame was laid out,
    /// applied at the next reset: whether a producer parses the frame sizes
    /// its block buffers, so one cannot start halfway through it. Upstream
    /// likewise applies a registered producer at the next frame.
    staged_producer: Option<(Option<alloc::boxed::Box<dyn SequenceProducer>>, bool)>,
    /// This CPU's kernel tier, detected once at construction: the tier the
    /// [`Matcher`] entry points run under when a caller drives the driver
    /// through the trait rather than through the encoder's own tier.
    tier: super::fastpath::FastpathKernel,
}

/// A [`SequenceProducer`] and what to do when it gives no parse.
struct ProducerSlot {
    producer: alloc::boxed::Box<dyn SequenceProducer>,
    /// Match the block with the backend instead when the producer fails;
    /// otherwise the block goes out as literals and the failure is recorded.
    fallback: bool,
    /// A block the producer failed on went out without a fallback.
    failed: bool,
    /// The producer's parse of the block in hand, kept for its allocation.
    parse: Vec<ExternalSequence>,
}

/// Identity of the matcher configuration a primed snapshot was captured under:
/// the FULLY RESOLVED matcher shape, not the raw source-size hint.
///
/// `reset()` resolves the hint into a [`LevelParams`] (window_log cap, the
/// HC/Fast table and search geometry, the parse depth/target-length that get
/// baked into the restored `storage`) plus, for the Dfast/Row backends, a
/// table-width derived from the hint's ceil-log bucket. The mapping from hint
/// to resolved shape is many-to-one: the source-size adjustment is monotone in
/// `ceil_log2(hint)`, and Level 22 additionally collapses several buckets onto
/// one upstream zstd tier (its `<= 16/128/256 KiB` thresholds). Keying on the raw hint
/// (or even its ceil-log bucket) therefore over-keys — two hints that resolve
/// to the identical matcher would each force a full re-prime. Keying on the
/// resolved (`params`, `table_bits`) pair restores across them.
///
/// `table_bits` is the hint-dependent hash-table width the ACTIVE backend
/// applied (`set_hash_bits` value for Dfast/Row; `0` for HC/Fast, whose widths
/// already live in `params`). The snapshot is only ever captured on the COPY
/// path (a hinted, above-cutoff frame), so `table_bits` is always the resolved
/// Dfast/Row value there, never the unhinted default.
///
/// `level` is kept alongside the resolved `params` because some stored matcher
/// state is derived from the level DIRECTLY, not through `params`: e.g. Dfast's
/// `use_fast_loop` is true for L3 but false for L4, yet L3 and L4 resolve to
/// byte-identical `params`. Without `level` a snapshot captured at L3 could be
/// restored into an L4 reset, installing the wrong `use_fast_loop`.
///
/// `fast_attach` records the Fast backend's attach-vs-copy mode because the
/// mode is not a function of the resolved shape: the 8 KiB cutoff falls inside
/// one (an 8192- and an 8193-byte Level 1 hint both clamp to window_log 14
/// with identical `params`/`table_bits`, yet 8192 attaches into a separate
/// dict table while 8193 copies into the live table), and a caller's
/// preference can force either at any size. The frame compressor only
/// captures/restores snapshots on the copy path, but keying on the mode keeps
/// the snapshot identity self-sufficient rather than relying on that gate.
///
/// Restoring a snapshot whose key differs would reinstate the old `storage`
/// (and its `max_window_size` / table dimensions / parse params / dict-table
/// shape) under a reset that resolved a different shape — the encoder could
/// then search past the frame header's window and emit an undecodable match.
/// All fields must match before a restore is allowed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PrimedKey {
    level: super::CompressionLevel,
    params: LevelParams,
    table_bits: usize,
    fast_attach: bool,
    /// Whether the Fast table's slots are tagged. The format is chosen per
    /// frame from how full the input will leave the table, so two frames of one
    /// geometry can differ in it; a restore carries the snapshot's format in.
    fast_tagged: bool,
}

/// History bytes a frame lays out: the dictionary primed at its head and the
/// input it is expected to bring. Input that can fill the window slides it, and
/// the history then grows to the most it ever holds, which is laid out from the
/// start, as upstream sizes its input buffer from the window: for the Fast
/// backend twice the window grown by the dictionary (it drains back to one
/// window when an append would pass two) and a pending block, for a wrapping
/// double-fast history its ring, for the one-segment histories the window, the
/// dead history they drain and two blocks (`ring::one_segment_room`).
///
/// A size known exactly (a slice, or a pledge the context enforces) is taken as
/// it is, and its reads are held to what remains, so nothing past it is ever
/// asked for. A size hint on a stream is a claim about data not yet read,
/// trusted only up to the window the LEVEL would choose for it, and a read may
/// find more than it said, so it keeps one block of slack; overriding the
/// window is a claim of its own that only the data can confirm. An unknown size
/// may fill any window, and is laid out for it up front, as upstream's buffered
/// stream takes `windowSize + blockSize` of input buffer for an unknown pledge
/// (`ZSTD_resetCCtx_internal`, `zstd_compress.c:2131-2139`). Room no input
/// reaches is never written, so it is never resident: a one-byte stream through
/// the CLI at levels 3, 19 and 22 peaks at the same RSS as a history grown by
/// reading, and growing it instead measured no faster.
/// How a frame's history slides its window, which decides the most it holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HistoryLayout {
    /// The Fast backend: twice the window, drained back to one.
    Fast,
    /// The double-fast backend's ring, which wraps instead of moving.
    Ring,
    /// One segment that drains its dead prefix: the row and tree backends,
    /// and the double-fast backend under long-distance matching, which reads
    /// the window as one slice.
    OneSegment,
}

impl HistoryLayout {
    /// The layout `backend` keeps, with or without long-distance matching.
    pub(crate) fn of(backend: super::strategy::BackendTag, long_distance: bool) -> Self {
        use super::strategy::BackendTag;
        match backend {
            BackendTag::Simple => Self::Fast,
            BackendTag::Dfast if !long_distance => Self::Ring,
            _ => Self::OneSegment,
        }
    }
}

/// The most history a `layout` keeps for a `window`-byte window with
/// `dict_len` bytes of dictionary and blocks of up to `block` bytes: the room
/// its commit reserves once the window slides, so a history laid out to this
/// ceiling never moves to an allocation of its own.
pub(crate) fn history_ceiling(
    layout: HistoryLayout,
    window: usize,
    dict_len: usize,
    block: usize,
) -> usize {
    use super::match_table::storage::MAX_PRIMED_WINDOW_SIZE;
    // A sum past `usize` is past the ceiling too.
    let window = window
        .checked_add(dict_len)
        .map_or(MAX_PRIMED_WINDOW_SIZE, |w| w.min(MAX_PRIMED_WINDOW_SIZE));
    match layout {
        HistoryLayout::Fast => crate::encoding::simple::fast_matcher::eviction_cap(window) + block,
        HistoryLayout::Ring => crate::encoding::ring::Ring::room(window),
        HistoryLayout::OneSegment => crate::encoding::ring::one_segment_room(window, block),
    }
}

fn frame_history_bytes(
    layout: HistoryLayout,
    workspace: &crate::encoding::workspace::Workspace,
    in_place: bool,
    hint: Option<u64>,
    dict_len: usize,
    max_window_size: usize,
    level: CompressionLevel,
) -> usize {
    use crate::encoding::workspace::IngestPlan;
    let block = workspace.block_for_window(max_window_size);
    let ceiling = history_ceiling(layout, max_window_size, dict_len, block);
    // A size past `usize` is past the ceiling too.
    let bytes = hint.map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX));
    // The input, the room past it its last read may ask for, and whether the
    // size is exact: an exact input of the whole window never evicts, where an
    // advisory hint, capped at the level's window, says only "at least this".
    let (input, read_slack, exact) = match workspace.ingest() {
        IngestPlan::Raw => return 0,
        IngestPlan::Slice(_) if in_place => return dict_len.min(ceiling),
        IngestPlan::Slice(len) | IngestPlan::PledgedStream(len) => (Some(len), 0, true),
        IngestPlan::Stream => (
            bytes.map(|bytes| {
                let level_window_log =
                    crate::encoding::levels::config::resolve_level_params(level, hint).window_log;
                bytes.min(1usize << level_window_log)
            }),
            block,
            false,
        ),
    };
    match input {
        // A window stays below 2^31 and a block below 2^17, so
        // `bytes + read_slack` fits; a dictionary large enough to overflow the
        // rest is past the ceiling anyway.
        Some(bytes) if bytes < max_window_size || (exact && bytes == max_window_size) => dict_len
            .checked_add(bytes + read_slack)
            .map_or(ceiling, |sum| sum.min(ceiling)),
        _ => ceiling,
    }
}

impl MatchGeneratorDriver {
    /// See [`MatcherStorage::ingest_capacity`].
    #[cfg(test)]
    pub(crate) fn ingest_capacity(&self) -> usize {
        self.storage.ingest_capacity()
    }

    /// `(tables, history)` bytes the active window backend holds in
    /// allocations of its own rather than in a context's workspace.
    #[cfg(test)]
    pub(crate) fn owned_table_and_history_bytes(&self) -> (usize, usize) {
        match &self.storage {
            MatcherStorage::Simple(_) => panic!("asked of a window backend only"),
            MatcherStorage::Dfast(m) => (m.tables.owned_bytes(), m.history.owned_bytes()),
            MatcherStorage::Row(m) => (m.tables.owned_bytes(), m.history.owned_bytes()),
            MatcherStorage::HashChain(m) => {
                (m.table.tables.owned_bytes(), m.table.history.owned_bytes())
            }
        }
    }

    /// Read `input` in and commit it as one block, the way the frame loop
    /// does in two calls.
    #[cfg(any(test, feature = "bench-internals"))]
    pub(crate) fn commit_input(&mut self, input: &[u8]) {
        self.fill_in_place(input.len(), &mut |history| {
            history.extend_from_slice(input);
            (input.len(), false)
        });
        self.commit_filled(input.len());
    }

    /// A driver starting as a Fast matcher, whatever level it will run: the
    /// starting state the tests that drive a matcher by hand are written for.
    #[cfg(test)]
    pub(crate) fn new(slice_size: usize, max_slices_in_window: usize) -> Self {
        Self::with_backend(slice_size, max_slices_in_window, None)
    }

    /// A driver for a compressor that will run `level`. `slice_size` sets the
    /// chunk a dictionary is primed in; `max_slices_in_window` determines the
    /// initial window capacity at construction time. Effective window sizing is
    /// recalculated on every [`reset`](Self::reset) from the resolved
    /// compression level and optional source-size hint.
    ///
    /// The matcher starts as the backend the level resolves to with no source
    /// size, so the first reset finds it in place instead of dropping a Fast
    /// matcher to build it, which a compressor built for one frame paid on that
    /// frame. A source size or dictionary that moves the level to another
    /// backend switches it there as before.
    ///
    /// Inlined so a compressor built around it writes the driver in place:
    /// out of line it is returned through a temporary and copied in.
    #[inline(always)]
    pub(crate) fn for_level(
        slice_size: usize,
        max_slices_in_window: usize,
        level: CompressionLevel,
    ) -> Self {
        let params = crate::encoding::levels::config::resolve_level_params(level, None);
        Self::with_backend(slice_size, max_slices_in_window, Some(&params))
    }

    /// [`Self::for_level`] with the matcher starting as the backend `params`
    /// resolve to (Fast for `None`), holding no tables until the first reset
    /// lays them out.
    #[inline(always)]
    fn with_backend(
        slice_size: usize,
        max_slices_in_window: usize,
        params: Option<&LevelParams>,
    ) -> Self {
        let backend = params.map_or(super::strategy::BackendTag::Simple, LevelParams::backend);
        let (strategy_tag, search, parse) = params.map_or(
            (
                super::strategy::StrategyTag::Fast,
                super::strategy::SearchMethod::Fast,
                super::strategy::ParseMode::Greedy,
            ),
            |params| (params.strategy_tag, params.search, params.parse()),
        );
        // Validate inputs before deriving window_log_init. Three
        // failure modes need explicit guards:
        //
        // 1. Zero args → `max_window_size = 0` → silent 1-byte
        //    degenerate window (useless).
        // 2. Multiplication overflow on `slice_size *
        //    max_slices_in_window` → wraps silently in release.
        // 3. `next_power_of_two` overflow when the product is
        //    above `1 << (usize::BITS - 1)` → modern Rust PANICS
        //    on overflow (older Rust returned 0).
        //
        // Catch all three at construction with a clear domain-
        // specific message via `assert!` + `checked_mul` +
        // `checked_next_power_of_two`, rather than letting either
        // mode produce a silent degenerate matcher OR a generic
        // panic deep in `FastKernelMatcher::with_params`.
        assert!(
            slice_size > 0,
            "MatchGeneratorDriver::new requires slice_size > 0 (got 0)",
        );
        assert!(
            max_slices_in_window > 0,
            "MatchGeneratorDriver::new requires max_slices_in_window > 0 (got 0)",
        );
        let max_window_size = max_slices_in_window
            .checked_mul(slice_size)
            .expect("MatchGeneratorDriver::new: slice_size * max_slices_in_window overflows usize");
        // Derive an effective window_log for the initial-state matcher.
        // The driver is built BEFORE any reset, so it has no source-sized
        // LevelParams to consult — we initialise to whatever
        // window_log fits the caller's requested max_window_size
        // (round up to the next power of two via `next_power_of_two`'s
        // log). Reset() overwrites all three params from the resolved
        // LevelParams.
        //
        // `checked_next_power_of_two` returns `None` if the next power
        // of two would overflow `usize`. Modern Rust's
        // `next_power_of_two` PANICS on overflow rather than returning
        // 0 (the panic message is generic and unhelpful), so use the
        // checked variant to surface the failure with a clear,
        // domain-specific error.
        let next_pow2 = max_window_size.checked_next_power_of_two().expect(
            "MatchGeneratorDriver::new: max_window_size too large for \
             next_power_of_two without overflow",
        );
        let window_log_init = next_pow2.trailing_zeros() as u8;
        Self {
            // Deferred table: `new` runs before any source size or resolved
            // LevelParams exist, so allocating at the level-default hash_log
            // here would be thrown away by the first frame's reset (which
            // clamps the window to the input and reallocs at the resolved
            // size). The deferral lets that first reset allocate exactly once.
            storage: match backend {
                super::strategy::BackendTag::Simple => {
                    MatcherStorage::Simple(FastKernelMatcher::with_params_deferred(
                        window_log_init,
                        FAST_LEVEL_1_HASH_LOG,
                        FAST_LEVEL_1_MLS,
                        2, // upstream zstd default step_size (targetLength=0 → step=2)
                    ))
                }
                super::strategy::BackendTag::Dfast => {
                    MatcherStorage::Dfast(DfastMatchGenerator::new(next_pow2))
                }
                super::strategy::BackendTag::Row => {
                    MatcherStorage::Row(RowMatchGenerator::new(next_pow2))
                }
                super::strategy::BackendTag::HashChain => {
                    MatcherStorage::HashChain(HcMatchGenerator::new(next_pow2))
                }
            },
            strategy_tag,
            search,
            parse,
            #[cfg(test)]
            config_override: None,
            param_overrides: None,
            slice_size,
            base_slice_size: slice_size,
            // Report the ROUNDED-UP window size that the matcher
            // actually carries (via `window_log_init = log2(next_pow2)`
            // → matcher's `max_window_size = 1 << window_log_init =
            // next_pow2`). For non-power-of-two `slice_size *
            // max_slices_in_window` inputs, the unrounded value
            // would under-report the active backend's window until
            // the first `reset()` overwrites both sides from the
            // resolved LevelParams.
            reported_window_size: next_pow2,
            reset_size_log: None,
            dict_frame: None,
            reset_shape: None,
            dict_reach_log: None,
            dict_params: Default::default(),
            dict_frame_preset: false,
            dictionary_retained_budget: 0,
            source_size_hint: None,
            dictionary_size_hint: None,
            borrowed_pending: None,
            borrowed_len: 0,
            primed: None,
            primed_spare: None,
            own_workspace: None,
            frame_in_place: false,
            #[cfg(feature = "ldm")]
            ldm: None,
            #[cfg(feature = "ldm")]
            ldm_store: Default::default(),
            #[cfg(feature = "ldm")]
            ldm_found: Vec::new(),
            #[cfg(feature = "ldm")]
            ldm_block: Vec::new(),
            #[cfg(feature = "ldm")]
            ldm_committed_end: 0,
            #[cfg(feature = "ldm")]
            ldm_dict_end: 0,
            #[cfg(feature = "ldm")]
            ldm_split_block: None,
            producer: None,
            staged_producer: None,
            tier: super::fastpath::select_kernel(),
        }
    }

    /// Ask `producer` for each block's parse from the next frame on, in place
    /// of the backends; `None` removes it. With `fallback` a block it fails on
    /// is matched by the backend instead; without, it goes out as literals
    /// and [`Self::take_producer_failure`] reports it.
    pub(crate) fn set_sequence_producer(
        &mut self,
        producer: Option<alloc::boxed::Box<dyn SequenceProducer>>,
        fallback: bool,
    ) {
        self.staged_producer = Some((producer, fallback));
    }

    /// Install the staged producer, if one was set since the last frame.
    fn apply_staged_producer(&mut self) {
        let Some((producer, fallback)) = self.staged_producer.take() else {
            return;
        };
        // Callers install the producer before every frame: the parse buffer
        // the last one grew stays for the next.
        let parse = self
            .producer
            .take()
            .map(|slot| slot.parse)
            .unwrap_or_default();
        self.producer = producer.map(|producer| ProducerSlot {
            producer,
            fallback,
            failed: false,
            parse,
        });
    }

    /// Whether a block went out as literals because the producer failed on
    /// it with no fallback, since this was last asked.
    pub(crate) fn take_producer_failure(&mut self) -> bool {
        self.producer
            .as_mut()
            .is_some_and(|slot| core::mem::take(&mut slot.failed))
    }

    /// Report the producer's parse of the last committed block, or of the
    /// piece of one between long matches, indexing it as an unsearched one.
    /// Returns `false`, having done nothing, when the producer failed and the
    /// backend is to match it.
    fn match_produced<K: EncodeTier>(
        &mut self,
        handle_sequence: &mut impl FnMut(Sequence),
    ) -> bool {
        let mut slot = self
            .producer
            .take()
            .expect("called with a producer installed");
        slot.parse.clear();
        let window = self.window_size();
        let block = self.get_last_space();
        let block_len = block.len();
        // The parse must cover the block exactly, with matches inside it (the
        // producer sees no history, as upstream hands it none), and each match
        // must copy the bytes it stands for: a parse of the right shape that
        // misreads the block would otherwise write a frame decoding to other
        // data.
        let produced = slot
            .producer
            .produce(block, window, &mut slot.parse)
            .is_ok()
            && crate::encoding::sequences::validate_parse(
                &slot.parse,
                block_len,
                window,
                0,
                true,
                block_len,
            )
            .is_ok()
            && crate::encoding::sequences::parse_reproduces(&slot.parse, block, &[]).is_ok();
        if !produced && slot.fallback {
            self.producer = Some(slot);
            return false;
        }
        // The block's long matches, if any, were taken before it got here.
        self.skip_backend::<K>(None);
        if produced {
            // The Fast backend reports wire offsets, so the producer's are coded
            // as its scan's are, against the repeat offsets the scan's next
            // piece starts from.
            let mut fast_rep = match &self.storage {
                MatcherStorage::Simple(m) => Some(m.repeat_offsets()),
                _ => None,
            };
            let mut literals = 0usize;
            for sequence in &slot.parse {
                literals += sequence.lit_len as usize;
                if sequence.match_len == 0 {
                    continue;
                }
                let plain = sequence.offset as usize;
                handle_sequence(Sequence::Triple {
                    literal_len: literals,
                    offset: match fast_rep.as_mut() {
                        Some(rep) => crate::encoding::simple::fast_matcher::fast_wire_offset(
                            rep, plain, literals,
                        ),
                        None => plain,
                    },
                    match_len: sequence.match_len as usize,
                });
                literals = 0;
            }
            if let (Some(rep), MatcherStorage::Simple(m)) = (fast_rep, &mut self.storage) {
                m.set_repeat_offsets(rep);
            }
            if literals > 0 {
                handle_sequence(Sequence::Literals { len: literals });
            }
        } else {
            slot.failed = true;
            if block_len > 0 {
                handle_sequence(Sequence::Literals { len: block_len });
            }
        }
        self.producer = Some(slot);
        true
    }

    /// Install the public-parameter per-knob overrides (#27) applied at
    /// the next [`Matcher::reset`]. `None` (or an all-`None` set) restores
    /// plain level-based geometry. Persists across resets until changed.
    pub(crate) fn set_param_overrides(
        &mut self,
        overrides: Option<super::parameters::ParamOverrides>,
    ) {
        self.param_overrides = overrides;
    }

    /// Active backend family derived from the storage variant. Single
    /// source of truth — no separate runtime tag to drift against.
    pub(crate) fn active_backend(&self) -> super::strategy::BackendTag {
        self.storage.backend()
    }

    /// Whether the borrowed (no-copy, in-place over-window) scan is
    /// implemented for the current backend.
    pub(crate) fn borrowed_supported(&self) -> bool {
        use super::strategy::BackendTag;
        // A producer reads the committed block, which the in-place scan never
        // commits.
        if self.producer.is_some() {
            return false;
        }
        match self.active_backend() {
            BackendTag::Simple | BackendTag::Dfast | BackendTag::Row => true,
            // The optimal parsers scan in place only a frame that fits the
            // window (the reset checks it): with nothing evicted, the in-place
            // window, blocks and positions are the owned path's, and so are
            // the candidates the cost-based parse weighs.
            BackendTag::HashChain => true,
        }
    }

    /// Whether this frame, handed over as one slice with no dictionary, is
    /// scanned in place. Settled by the reset, which laid the history out for
    /// it, so the frame loop must take the path this names.
    pub(crate) fn frame_scans_in_place(&self) -> bool {
        self.frame_in_place
    }

    /// Whether a DICTIONARY frame can take the borrowed (no input copy) path.
    /// The Simple (Fast) backend, whether it attaches or copies the dictionary,
    /// and the Dfast backend with the dictionary ATTACHED have a borrowed dict
    /// scan: live matches read the borrowed input in place and dict matches the
    /// committed dict prefix via the 2-segment counter. Every other backend,
    /// and copy-mode Dfast frames, stay on the owned path.
    pub(crate) fn borrowed_dict_supported(&self) -> bool {
        // As in `borrowed_supported`: a producer reads the committed block. A
        // long-distance search counts the dictionary ahead of the input, which
        // only the owned history lays out, so the reset keeps such a frame
        // owned and this must agree.
        self.producer.is_none()
            && !self.matches_beyond_window_tables()
            && match &self.storage {
                // Attached or copied, the reset laid the frame out to be
                // scanned in place, which is what it settled here.
                MatcherStorage::Simple(_) => self.frame_in_place,
                // The reset also asked that the input fit the window, so that
                // no block evicts the dictionary the scan reads.
                MatcherStorage::Dfast(d) => d.dict.is_attached() && self.frame_in_place,
                _ => false,
            }
    }

    fn simple_mut(&mut self) -> &mut FastKernelMatcher {
        match &mut self.storage {
            MatcherStorage::Simple(m) => m,
            _ => panic!("simple backend must be initialized by reset() before use"),
        }
    }

    /// Register a caller-owned input buffer as the Simple backend's
    /// borrowed one-shot match window. Only valid on the Simple (Fast)
    /// backend; the one-shot frame path gates on that before calling.
    ///
    /// # Safety
    /// Same contract as [`FastKernelMatcher::set_borrowed_window`]: the
    /// buffer must stay live and unmodified until the window is cleared,
    /// and must be cleared before the buffer is dropped or the matcher is
    /// reused for another frame.
    pub(crate) unsafe fn set_borrowed_window(&mut self, buffer: &[u8]) {
        self.borrowed_len = buffer.len();
        // SAFETY: forwarded contract — caller upholds liveness/clear.
        match self.active_backend() {
            super::strategy::BackendTag::Simple => unsafe {
                self.simple_mut().set_borrowed_window(buffer)
            },
            super::strategy::BackendTag::Dfast => unsafe {
                self.dfast_matcher_mut().set_borrowed_window(buffer)
            },
            super::strategy::BackendTag::Row => unsafe {
                self.row_matcher_mut().set_borrowed_window(buffer)
            },
            super::strategy::BackendTag::HashChain => unsafe {
                self.hc_matcher_mut().table.set_borrowed_window(buffer)
            },
        }
    }

    /// Clear the borrowed one-shot window, returning the active backend
    /// to the owned `history` path.
    pub(crate) fn clear_borrowed_window(&mut self) {
        match self.active_backend() {
            super::strategy::BackendTag::Simple => self.simple_mut().clear_borrowed_window(),
            super::strategy::BackendTag::Dfast => self.dfast_matcher_mut().clear_borrowed_window(),
            super::strategy::BackendTag::Row => self.row_matcher_mut().clear_borrowed_window(),
            super::strategy::BackendTag::HashChain => {
                self.hc_matcher_mut().table.clear_borrowed_window()
            }
        }
        self.borrowed_pending = None;
        self.borrowed_len = 0;
    }

    /// Stage the borrowed block range `[block_start, block_end)` for the
    /// NEXT `start_matching` / `skip_matching_with_hint`, which the
    /// borrowed frame path uses in place of `commit_filled`. While
    /// staged, those trait calls route to the Simple backend's borrowed
    /// scan/skip (consuming the stage) instead of the owned committed
    /// block. See [`Matcher::start_matching`] /
    /// [`Matcher::skip_matching_with_hint`] on this type.
    pub(crate) fn set_borrowed_block(&mut self, block_start: usize, block_end: usize) {
        assert!(
            self.borrowed_supported(),
            "borrowed block staging is not supported for the active backend/search config",
        );
        assert!(
            block_start <= block_end,
            "borrowed block range must satisfy start <= end (start={block_start} end={block_end})",
        );
        self.borrowed_pending = Some((block_start, block_end));
        // The long-distance search tracks the stream end the way
        // `commit_filled` does for an owned block; a frame scanned in place has
        // no dictionary ahead of it, so stream positions are input offsets.
        #[cfg(feature = "ldm")]
        if self.ldm.is_some() {
            debug_assert_eq!(self.ldm_committed_end, block_start);
            self.ldm_committed_end = block_end;
            self.ldm_split_block = None;
        }
        // Make the range visible to `get_last_space()` immediately: the
        // emit pipeline reads `get_last_space().len()` in
        // `collect_block_parts` BEFORE `start_matching` consumes the
        // stage, so the staged block (not the whole borrowed window) must
        // be reported now to keep the literal-buffer reservation right.
        match self.active_backend() {
            super::strategy::BackendTag::Simple => self
                .simple_mut()
                .stage_borrowed_block(block_start, block_end),
            super::strategy::BackendTag::Dfast => self
                .dfast_matcher_mut()
                .stage_borrowed_block(block_start, block_end),
            super::strategy::BackendTag::Row => self
                .row_matcher_mut()
                .stage_borrowed_block(block_start, block_end),
            // Staged once, here: the stage claims the block, as committing
            // an owned one does, and the scan or skip that follows reads it.
            super::strategy::BackendTag::HashChain => self
                .hc_matcher_mut()
                .table
                .stage_borrowed_block(block_start, block_end),
        }
    }

    #[cfg(test)]
    fn dfast_matcher(&self) -> &DfastMatchGenerator {
        match &self.storage {
            MatcherStorage::Dfast(m) => m,
            _ => panic!("dfast backend must be initialized by reset() before use"),
        }
    }

    /// The dfast backend's dict table builds started and how many allocated.
    /// Test-only.
    #[cfg(test)]
    pub(crate) fn dfast_dict_table_builds(&self) -> (usize, usize) {
        self.dfast_matcher().dict_table_builds
    }

    /// Dictionary tables the active backend started, built anew or copied
    /// from a shared one. Test-only.
    #[cfg(test)]
    pub(crate) fn dict_tables_built(&self) -> usize {
        match &self.storage {
            MatcherStorage::Simple(s) => s.dict_tables_built(),
            MatcherStorage::Dfast(d) => d.dict.built,
            MatcherStorage::Row(r) => r.dict.built,
            MatcherStorage::HashChain(hc) => hc.table.dms.built,
        }
    }

    /// Whether a snapshot of a primed dictionary's tables is held. Test-only.
    #[cfg(test)]
    pub(crate) fn holds_primed_snapshot(&self) -> bool {
        self.primed.is_some()
    }

    /// The compare budget an attached dictionary's tree was sorted with and
    /// the one the optimal search runs with now; `None` without such a tree.
    /// Test-only.
    #[cfg(test)]
    pub(crate) fn attached_tree_compare_budgets(&self) -> Option<(usize, usize)> {
        let MatcherStorage::HashChain(hc) = &self.storage else {
            return None;
        };
        let tree = hc.table.dms.table().filter(|_| hc.table.dms.is_primed())?;
        Some((tree.nb_compares, hc.table.search_depth.max(1)))
    }

    /// The row backend's dict index builds started and how many allocated.
    /// Test-only.
    #[cfg(test)]
    pub(crate) fn row_dict_index_builds(&self) -> (usize, usize) {
        self.row_matcher().dict_index_builds
    }

    fn dfast_matcher_mut(&mut self) -> &mut DfastMatchGenerator {
        match &mut self.storage {
            MatcherStorage::Dfast(m) => m,
            _ => panic!("dfast backend must be initialized by reset() before use"),
        }
    }

    #[cfg(test)]
    pub(crate) fn row_matcher(&self) -> &RowMatchGenerator {
        match &self.storage {
            MatcherStorage::Row(m) => m,
            _ => panic!("row backend must be initialized by reset() before use"),
        }
    }

    pub(crate) fn row_matcher_mut(&mut self) -> &mut RowMatchGenerator {
        match &mut self.storage {
            MatcherStorage::Row(m) => m,
            _ => panic!("row backend must be initialized by reset() before use"),
        }
    }

    #[cfg(test)]
    fn hc_matcher(&self) -> &HcMatchGenerator {
        match &self.storage {
            MatcherStorage::HashChain(m) => m,
            _ => panic!("hash chain backend must be initialized by reset() before use"),
        }
    }

    fn hc_matcher_mut(&mut self) -> &mut HcMatchGenerator {
        match &mut self.storage {
            MatcherStorage::HashChain(m) => m,
            _ => panic!("hash chain backend must be initialized by reset() before use"),
        }
    }

    /// Shrink the active backend's `max_window_size` by the bytes
    /// reclaimed from the dictionary-retention budget. Returns `true`
    /// iff any reclamation happened — the caller uses that as the
    /// gate for [`Self::trim_after_budget_retire`] (which is a no-op
    /// otherwise: with `max_window_size` unchanged the backend's
    /// `trim_to_window` cannot find anything to evict, so calling it
    /// just runs an extra `match` ladder + a single early-out check
    /// per slice commit).
    #[must_use]
    fn retire_dictionary_budget(&mut self, evicted_bytes: usize) -> bool {
        let reclaimed = evicted_bytes.min(self.dictionary_retained_budget);
        if reclaimed == 0 {
            return false;
        }
        self.dictionary_retained_budget -= reclaimed;
        match self.active_backend() {
            super::strategy::BackendTag::Simple => {
                let matcher = self.simple_mut();
                // `reclaimed` can exceed the CURRENT `max_window_size`: the
                // retained dict budget is tracked independently and the
                // window may already have been shrunk by a prior eviction,
                // so the floor at 0 is the correct clamp, not a masked bug.
                matcher.max_window_size = matcher.max_window_size.saturating_sub(reclaimed);
            }
            super::strategy::BackendTag::Dfast => {
                let matcher = self.dfast_matcher_mut();
                // `reclaimed` can exceed the CURRENT `max_window_size`: the
                // retained dict budget is tracked independently and the
                // window may already have been shrunk by a prior eviction,
                // so the floor at 0 is the correct clamp, not a masked bug.
                matcher.max_window_size = matcher.max_window_size.saturating_sub(reclaimed);
            }
            super::strategy::BackendTag::Row => {
                let matcher = self.row_matcher_mut();
                // `reclaimed` can exceed the CURRENT `max_window_size`: the
                // retained dict budget is tracked independently and the
                // window may already have been shrunk by a prior eviction,
                // so the floor at 0 is the correct clamp, not a masked bug.
                matcher.max_window_size = matcher.max_window_size.saturating_sub(reclaimed);
            }
            super::strategy::BackendTag::HashChain => {
                let matcher = self.hc_matcher_mut();
                // See the Simple arm: `reclaimed` may exceed the current
                // window, so saturating to 0 is the correct clamp.
                matcher.table.max_window_size =
                    matcher.table.max_window_size.saturating_sub(reclaimed);
            }
        }
        true
    }

    fn trim_after_budget_retire(&mut self) {
        loop {
            let mut evicted_bytes = 0usize;
            match self.active_backend() {
                // The Fast backend drains the oldest bytes in place and
                // reports the count; the window backends evict whole blocks,
                // so their count is the `window_size` delta.
                super::strategy::BackendTag::Simple => {
                    let MatcherStorage::Simple(m) = &mut self.storage else {
                        unreachable!("active_backend() == Simple proven above");
                    };
                    evicted_bytes += m.trim_to_window();
                }
                super::strategy::BackendTag::Dfast => {
                    let dfast = self.dfast_matcher_mut();
                    let pre = dfast.window_size;
                    dfast.trim_to_window();
                    evicted_bytes += pre - dfast.window_size;
                }
                super::strategy::BackendTag::Row => {
                    let row = self.row_matcher_mut();
                    let pre = row.window_size;
                    row.trim_to_window();
                    evicted_bytes += pre - row.window_size;
                }
                super::strategy::BackendTag::HashChain => {
                    let table = &mut self.hc_matcher_mut().table;
                    let pre = table.window_size;
                    table.trim_to_window();
                    evicted_bytes += pre - table.window_size;
                }
            }
            if evicted_bytes == 0 {
                break;
            }
            // The loop's invariant is "the backend's previous
            // `max_window_size` shrink had downstream bytes left to
            // evict" — that's what `evicted_bytes != 0` proves at
            // this point. `dictionary_retained_budget` is NOT
            // guaranteed to be positive here: the outer
            // `retire_dictionary_budget` call may have already
            // drained it to zero by reclaiming the last retained
            // bytes, while the backend still has bytes above the
            // freshly-shrunk window cap waiting for this loop to
            // evict. The return value of the retire call below is
            // therefore intentionally discarded — the loop's
            // termination is driven by `evicted_bytes == 0`, not by
            // whether the budget has more bytes left to reclaim.
            let _ = self.retire_dictionary_budget(evicted_bytes);
        }
    }

    /// Whether the frame the last reset prepared searches its dictionary in
    /// tables of its own rather than holding it in the frame's
    /// ([`DictUse`], resolved once
    /// per frame). The reset lays the tables out by it and the prime fills
    /// them by it, so the two cannot disagree.
    fn dict_attached(&self) -> bool {
        self.reset_dict_use()
            .is_some_and(crate::encoding::levels::config::DictUse::attaches)
    }

    /// How the frame the last reset prepared uses its dictionary, `None`
    /// without one.
    #[inline]
    fn reset_dict_use(&self) -> Option<crate::encoding::levels::config::DictUse> {
        self.dict_frame.as_ref().and_then(|frame| frame.dict_use)
    }

    /// Hand the next reset the dictionary frame's params the encoder has
    /// resolved for the same level, source size, dictionary and knobs it
    /// hinted, so the reset takes them instead of resolving them again.
    /// Written where the reset leaves them, so they are not copied twice;
    /// nothing reads `dict_frame` between this and that reset. Taken by
    /// reference and copied once, straight from where the answer is kept: by
    /// value, the struct crossed a stack temporary on its way in, and a copy
    /// that reads such a freshly written temporary stalls on store forwarding.
    #[inline]
    pub(crate) fn set_dict_frame_params(
        &mut self,
        frame: &crate::encoding::levels::config::FrameParams,
    ) {
        self.dict_frame = Some(*frame);
        self.dict_frame_preset = true;
    }

    /// [`Self::dict_attached`] for the frame the last reset prepared.
    /// Test-only.
    #[cfg(test)]
    pub(crate) fn frame_attaches_dictionary(&self) -> bool {
        self.dict_attached()
    }

    /// Whether the dfast backend fills this frame's tables from the index of
    /// its `dict_len`-byte dictionary rather than hashing the dictionary into
    /// them: a frame that copies the dictionary, whose tables have the
    /// index's geometry. A dictionary loaded into tables resolved for the
    /// frame's source is hashed into them, as upstream loads it per frame.
    fn dfast_copies_dict_index(&self, dict_len: usize) -> bool {
        self.reset_dict_use() == Some(crate::encoding::levels::config::DictUse::Copy)
            && matches!(
                &self.storage,
                MatcherStorage::Dfast(dfast) if dfast.dict_index_serves_copy(dict_len)
            )
    }

    fn skip_matching_for_dictionary_priming<K: EncodeTier>(&mut self, dict_len: usize) {
        match self.active_backend() {
            super::strategy::BackendTag::Simple => {
                // Attached, the dictionary's positions go into a SEPARATE
                // immutable table, which the dual-probe 2-cursor
                // `compress_block_fast_dict` falls back to after recent input;
                // copied or loaded, into the live table, where the 4-cursor
                // `compress_block_fast` matches it as window history. The
                // dispatch in `start_matching` keys off `dict_table.is_some()`,
                // which only the attach path populates.
                if self.dict_attached() {
                    self.simple_mut().skip_matching_for_dict_prime(dict_len);
                } else {
                    self.simple_mut().skip_matching_for_dict_copy();
                }
            }
            super::strategy::BackendTag::Dfast => {
                // Attached, the dictionary gets separate immutable long+short
                // tables, which the dual-probe `start_matching_fast_loop`
                // searches beside the live ones; copied or loaded, it is primed
                // into the live tables via `skip_matching_dense`, where the
                // dense scan matches it as window history.
                // `skip_matching_for_dict_attach` self-gates on `use_fast_loop`
                // (only fast-loop levels carry the dual-probe; general-path
                // levels fall back to the dense copy).
                // A copied dictionary of the CDict's geometry goes into the
                // same index, and the live tables are filled from it once the
                // whole dictionary is in (`finish_dict_copy`).
                if self.dict_attached() {
                    self.dfast_matcher_mut().skip_matching_for_dict_attach();
                } else if self.dfast_copies_dict_index(dict_len) {
                    self.dfast_matcher_mut().skip_matching_for_dict_copy();
                } else {
                    self.dfast_matcher_mut().park_dict_cache();
                    self.dfast_matcher_mut().skip_matching_dense();
                }
            }
            super::strategy::BackendTag::Row => {
                // Upstream zstd `ZSTD_RowFindBestMatch` `dictMatchState`: small /
                // unknown-size inputs ATTACH (build the separate immutable dict
                // row index; the bounded dual-probe in `row_candidate_rl`
                // searches live + dict, avoiding the per-frame dict re-index),
                // larger known-size inputs COPY (dense re-prime into the live
                // rows).
                // The attach / copy decision was made with the CDict's cParams
                // at `reset` (`RowDictPlan`); the backend indexes the dictionary
                // block accordingly.
                self.row_matcher_mut().prime_dictionary_current_block();
            }
            super::strategy::BackendTag::HashChain => {
                // Attached, the dictionary stays in history but out of the
                // live tree (`skip_matching_dict_bt`) and gets a DUBT dms of its
                // own; copied or loaded, the normal `skip_matching` merges it
                // into the live tree. The dms is built-or-dropped to match in
                // `prime_with_dictionary`.
                if self.dict_attached() {
                    self.hc_matcher_mut().table.skip_matching_dict_bt();
                } else {
                    self.hc_matcher_mut().skip_matching::<K>(Some(false));
                }
            }
        }
    }
}

impl Matcher for MatchGeneratorDriver {
    fn supports_dictionary_priming(&self) -> bool {
        true
    }

    fn set_source_size_hint(&mut self, size: u64) {
        self.source_size_hint = Some(size);
    }

    /// Announcing the dictionary is what lets the reset lay the frame out to
    /// attach it; one primed without this goes into the frame's own tables.
    fn set_dictionary_size_hint(&mut self, sizes: super::DictionarySizes) {
        self.dictionary_size_hint = Some(sizes);
    }

    /// Dict-relevance gate for the raw-fast-path. Reached only when a dictionary
    /// is active (the caller short-circuits on `dict_active`), so this answers
    /// "could the dict compress this otherwise-incompressible-looking block?".
    /// The Simple (Fast) backend samples its dict table precisely
    /// (`FastKernelMatcher::block_samples_match_dict`); the other backends
    /// (Dfast / Row / HashChain / BT) have their own dict structures and no cheap
    /// probe here, so they answer CONSERVATIVELY `true`: without a probe they
    /// cannot tell whether the dict compresses an incompressible-LOOKING block,
    /// and answering `false` would let the raw-fast-path emit such a block raw
    /// and miss an embedded dict segment. `dictionary_segment_in_incompressible_input_is_matched`
    /// pins this for Dfast/Row/BT — the 512-byte dict run inside high-entropy
    /// filler is matched only because these backends stay on the scan. So they
    /// keep the blanket scan the old `!dict_active` gate gave them; only the
    /// Simple/Fast backend trades it for the precise probe.
    fn block_samples_match_dict(&self, block: &[u8]) -> bool {
        match &self.storage {
            MatcherStorage::Simple(m) => m.block_samples_match_dict(block),
            _ => true,
        }
    }

    /// Heap bytes this driver owns: the active backend's tables/history, the
    /// primed-dictionary snapshot (a cloned backend kept for CDict-equivalent
    /// reuse), and the workspace its tables live in when it is reset on its
    /// own. Tables laid out in a compression context's workspace are the
    /// context's to count. The inline struct itself is accounted by the
    /// owner's `size_of`.
    fn heap_size(&self) -> usize {
        // The boxed snapshots' own room counts too: it is on the heap.
        let snapshot = self.primed.as_deref().map_or(0, |primed| {
            primed.0.heap_size() + core::mem::size_of::<(MatcherStorage, usize, PrimedKey)>()
        }) + self.primed_spare.as_deref().map_or(0, |spare| {
            spare.heap_size() + core::mem::size_of::<MatcherStorage>()
        });
        #[cfg(feature = "ldm")]
        let ldm = self.ldm.as_ref().map_or(0, |p| p.heap_size())
            + self.ldm_store.heap_size()
            + (self.ldm_found.capacity() + self.ldm_block.capacity())
                * core::mem::size_of::<super::opt::ldm::HcRawSeq>();
        #[cfg(not(feature = "ldm"))]
        let ldm = 0;
        // The producer's parse buffer is kept from block to block.
        let produced = self.producer.as_ref().map_or(0, |slot| {
            slot.parse.capacity() * core::mem::size_of::<ExternalSequence>()
        });
        self.storage.heap_size()
            + snapshot
            // The box itself is on the heap too.
            + self.own_workspace.as_deref().map_or(0, |own| {
                own.heap_bytes() + core::mem::size_of::<crate::encoding::workspace::Workspace>()
            })
            + ldm
            + produced
            + self.dict_params.heap_size()
    }

    fn clear_param_overrides(&mut self) {
        self.param_overrides = None;
    }

    fn reset(&mut self, level: CompressionLevel) {
        // On its own the driver lays its tables out in a workspace of its own,
        // which is moved out for the call and back: moving it leaves the
        // allocation, and so every region carved from it, where it is.
        // Driven directly, it takes blocks of any size up to the format's, so
        // that is the block its history leaves room for; it carves no block
        // buffers of its own.
        let mut own = self.own_workspace.take().unwrap_or_else(|| {
            alloc::boxed::Box::new(crate::encoding::workspace::Workspace::new())
        });
        own.begin_layout(
            crate::common::MAX_BLOCK_SIZE as usize,
            crate::encoding::workspace::no_trailing,
            crate::encoding::workspace::IngestPlan::Stream,
        );
        self.reset_in_workspace(level, &mut own);
        own.release_retired();
        self.own_workspace = Some(own);
    }

    fn reset_in_workspace(
        &mut self,
        level: CompressionLevel,
        workspace: &mut crate::encoding::workspace::Workspace,
    ) {
        let hint = self.source_size_hint.take();
        // An empty dictionary is "no dictionary": it primes nothing, so every
        // dictionary-frame decision below must see `None` for it.
        let dict_hint = self
            .dictionary_size_hint
            .take()
            .filter(|sizes| sizes.content > 0);
        // A frame without a dictionary has no snapshot to capture into the
        // set-aside buffers, nor will one follow until a dictionary comes.
        if dict_hint.is_none() {
            self.primed_spare = None;
        }
        // The hint's normalized ceil-log bucket, which bounds the dfast table
        // widths below.
        self.reset_size_log = hint.map(source_size_ceil_log);
        // A dictionary frame takes its cParams and match-finder from the
        // CDict's cParams (upstream `ZSTD_resetCCtx_usingCDict`), whose tier
        // is keyed by the serialized dictionary size; a lazy-band CDict also
        // carries `dict_plan` to the Row backend. The dictionary is prepared
        // under the caller's parameters, so they are part of those cParams.
        let overrides = self.param_overrides.unwrap_or_default();
        // Every backend attaches, copies or loads the dictionary as this
        // resolution says; the prime that follows reads the same field.
        let preset = core::mem::take(&mut self.dict_frame_preset);
        match dict_hint {
            Some(sizes) if preset => {
                debug_assert!(
                    self.dict_frame
                        == Some(
                            crate::encoding::levels::config::resolve_level_params_with_dict(
                                level, hint, sizes, &overrides
                            )
                        ),
                    "the encoder resolved the dictionary frame differently from the matcher"
                );
            }
            Some(sizes) => {
                self.dict_frame = Some(*self.dict_params.resolve(level, hint, sizes, &overrides));
            }
            None => self.dict_frame = None,
        }
        // Each read straight from the kept answer: gathered into one tuple
        // first, the params were copied twice more, the second copy reading the
        // first while its stores were still in flight.
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut params = match &self.dict_frame {
            Some(frame) => frame.params,
            None => crate::encoding::levels::config::resolve_frame_params(level, hint, &overrides),
        };
        let dict_plan = self.dict_frame.as_ref().and_then(|frame| frame.row_plan);
        let dict_use = self.dict_frame.as_ref().and_then(|frame| frame.dict_use);
        let dict_tables = self.dict_frame.as_ref().and_then(|frame| frame.dict_tables);
        // A dictionary loaded into the frame's tables is indexed at the frame's
        // own cParams: there is no separate set of tables sized for it.
        let loaded_into_frame = dict_use == Some(crate::encoding::levels::config::DictUse::Load);
        // Upstream indexes the last `1 << max(hashLog + 3, chainLog + 1)`
        // bytes of a dictionary into the tables it is loaded into, at their
        // cParams (`ZSTD_loadDictionaryContent`, zstd_compress.c:4987).
        // The tables the dictionary is indexed into: the frame's own when it
        // is loaded, the CDict's otherwise, as the resolution gave them.
        debug_assert_eq!(dict_hint.is_some(), dict_tables.is_some());
        self.dict_reach_log = dict_tables.map(|cd| (cd.hash_log + 3).max(cd.chain_log + 1).min(31));
        // Test-only: apply a parse×search override so the matrix can be
        // exercised without editing `LEVEL_TABLE`. Mutating `params` here
        // (before `next_backend`) flows the override through storage
        // selection, `configure`, and the `self.search`/`self.parse`
        // writes uniformly. Consumed with `take()` so it is one-shot: the
        // synthetic pairing applies to exactly this `reset()`, and a later
        // reset on the same driver falls back to the level's real config.
        #[cfg(test)]
        if let Some((search, parse)) = self.config_override.take() {
            params.search = search;
            params.lazy_depth = parse.lazy_depth();
            // The matrix sweep can pair a level with a backend its native
            // row doesn't populate (e.g. dfast L3, which carries only `dfast`,
            // run on rows). Synthesize a default config for the
            // overridden backend so its `configure` arm has something to read.
            use super::strategy::SearchMethod;
            match search {
                SearchMethod::Fast => {
                    params.fast.get_or_insert(FAST_L1);
                }
                SearchMethod::DoubleFast => {
                    params.dfast.get_or_insert(DFAST_L3);
                }
                SearchMethod::RowHash | SearchMethod::BinaryTreeLazy => {
                    let row = params.row.get_or_insert(ROW_CONFIG);
                    row.bt = matches!(search, SearchMethod::BinaryTreeLazy);
                }
                SearchMethod::BinaryTree => {
                    params.hc.get_or_insert(HC_CONFIG);
                }
            }
        }
        // The long-distance matcher's parameters for the frame, `None` without one.
        #[cfg(feature = "ldm")]
        let frame_ldm = self
            .param_overrides
            .and_then(|ov| ov.ldm)
            .map(|ldm_ov| crate::encoding::levels::config::frame_ldm_params(&params, &ldm_ov));
        // A dictionary frame's hash-chain / binary-tree widths are the CDict's
        // (`resolve_level_params_with_dict`): verbatim when the dictionary is
        // copied into the live tables (`ZSTD_resetCCtx_byCopyingCDict` builds
        // the context from the CDict's cParams), re-adjusted to the source
        // alone when it is attached (`byAttachingCDict`: the live tables hold
        // no dictionary entry, the dms carries its own dict-sized tables), so
        // a small source under a large attached dictionary keeps small live
        // tables. Nothing re-sizes `params.hc` here.
        // Upstream `ZSTD_resolveRowMatchFinderMode` (zstd_compress.c:238): the
        // greedy/lazy/lazy2 band searches rows only above a 2^14 window and a
        // hash chain otherwise. The Row backend runs that switch itself
        // (`RowMatchGenerator::use_chain`), so both finders share ONE parse
        // (upstream's single `lazy_generic`) and the level stays on `RowHash`.
        // Fixed before any table opens the layout: the block buffers behind the
        // tables are sized from it. A producer's matches may be as short as the
        // format allows whatever the level searches for, so a frame it parses
        // keeps the format's floor (upstream `ZSTD_maxNbSeq` divides by 3 under
        // `useSequenceProducer`).
        self.apply_staged_producer();
        let sequence_floor = if self.producer.is_some() {
            crate::encoding::workspace::FORMAT_MIN_MATCH
        } else {
            params.sequence_floor()
        };
        workspace.set_sequence_floor(sequence_floor);
        let next_backend = params.backend();
        let max_window_size = 1usize << params.window_log;
        self.dictionary_retained_budget = 0;
        // Drop any frame-local borrowed staging so it can't leak across a
        // reset and misroute the next start/skip into borrowed dispatch.
        self.borrowed_pending = None;
        self.borrowed_len = 0;
        if self.active_backend() != next_backend {
            // Drain the outgoing backend's allocations into the shared
            // pool. The `match &mut self.storage { ... }` block runs to
            // completion before the assignment below replaces the
            // variant, so the inner state we just drained is dropped
            // with the old variant.
            match &mut self.storage {
                MatcherStorage::Simple(_m) => {
                    // FastKernelMatcher owns a flat Vec<u8> history
                    // and a Vec<u32> hash table — both drop with the
                    // variant assignment below, no per-block buffers
                    // to recycle into the driver pools. The
                    // assignment-replace path collapses to a noop
                    // pre-pass for this backend.
                }
                MatcherStorage::Dfast(m) => {
                    // Drop the long / short hash table allocations
                    // before calling `m.reset`. Without this prepass,
                    // `DfastMatchGenerator::reset` would `fill` both
                    // tables with `DFAST_EMPTY_SLOT` sentinels — wasted
                    // work given the next assignment to `self.storage`
                    // is about to drop `m` entirely. `reset` itself
                    // short-circuits on `if !self.tables.is_empty()`, so
                    // handing it an empty `Vec` skips the fill loop.
                    // Mirrors the pre-drain pattern in the HashChain
                    // arm below (and serves the same peak-memory
                    // purpose: release the table-allocation footprint
                    // before constructing the replacement variant).
                    m.tables = crate::encoding::workspace::Table::empty();
                    m.reset();
                }
                MatcherStorage::Row(m) => {
                    // One buffer holds the positions and, in its byte tail,
                    // the cursors and tags — releasing it releases all three.
                    m.release_tables();
                    m.reset();
                }
                MatcherStorage::HashChain(m) => {
                    // Release oversized tables when switching away from
                    // HashChain so Best's larger allocations don't persist.
                    // hash3_table must be released alongside the other
                    // two: BtUltra2's `1 << HC3_HASH_LOG` entries would
                    // otherwise stay pinned across the backend switch,
                    // even though no future caller of this backend will
                    // touch them.
                    m.table.tables = crate::encoding::workspace::Table::empty();
                    m.table.chain_off = 0;
                    m.table.hash3_off = 0;
                    m.reset();
                }
            }
            // Swap in a fresh variant for the new backend. The previous
            // `storage` is dropped here.
            self.storage = match next_backend {
                super::strategy::BackendTag::Simple => {
                    // Per-level Fast cParams from resolve_level_params:
                    // Level(1) gets (hash_log=14, mls=7); Level(-7..=-1)
                    // get upstream zstd row-0 (hash_log=13, mls=7); Fastest /
                    // Uncompressed keep (hash_log=14, mls=6). See
                    // resolve_level_params for rationale.
                    let fast = params.fast.expect("Fast level row carries a FastConfig");
                    // Deferred: the reset below lays the table out in the
                    // workspace at the frame's resolved width.
                    MatcherStorage::Simple(FastKernelMatcher::with_params_deferred(
                        params.window_log,
                        fast.hash_log,
                        fast.mls,
                        fast.step_size,
                    ))
                }
                super::strategy::BackendTag::Dfast => {
                    MatcherStorage::Dfast(DfastMatchGenerator::new(max_window_size))
                }
                super::strategy::BackendTag::Row => {
                    MatcherStorage::Row(RowMatchGenerator::new(max_window_size))
                }
                super::strategy::BackendTag::HashChain => {
                    MatcherStorage::HashChain(HcMatchGenerator::new(max_window_size))
                }
            };
        }

        // Single source of truth: `LevelParams::strategy_tag` is the
        // authoritative mapping from `CompressionLevel` to strategy.
        // `storage.backend()` derives the parse family from the variant,
        // so there is no separate runtime tag that could drift against
        // `LEVEL_TABLE`.
        self.strategy_tag = params.strategy_tag;
        self.search = params.search;
        self.parse = params.parse();
        self.slice_size = self.base_slice_size.min(max_window_size);
        self.reported_window_size = max_window_size;
        let strategy_tag = self.strategy_tag;
        // The Fast backend's dictionary mode, which `prime_with_dictionary`
        // reads from the same field: attached, the dictionary goes into a
        // table of its own and the input is scanned in place.
        let fast_attach =
            matches!(next_backend, super::strategy::BackendTag::Simple) && self.dict_attached();
        // A slice on a backend that can scan it in place never enters the
        // history, with no dictionary or one the Fast backend attaches; the frame
        // loop reads this decision back (`frame_scans_in_place`) instead of
        // taking it again. The kernels keep positions in `u32`, counting a
        // dictionary ahead of the slice, so a longer one is copied.
        let dict_len = dict_hint.map_or(0, |sizes| sizes.content);
        // The long-distance matcher matches a block in pieces. The Fast backend
        // scans those pieces in place (`start_matching_long_distance_borrowed`),
        // as upstream's one-shot frame reads its input where it lies; the other
        // backends, and a dictionary frame, split the block through the owned
        // history, so their frames keep the input there.
        #[cfg(feature = "ldm")]
        let long_distance = self.param_overrides.is_some_and(|ov| ov.ldm.is_some());
        #[cfg(not(feature = "ldm"))]
        let long_distance = false;
        let long_distance_in_place =
            matches!(next_backend, super::strategy::BackendTag::Simple) && dict_hint.is_none();
        // The prime reads the same field, so the layout chosen here is the one
        // the dictionary is primed into.
        let dict_attaches = self.dict_attached();
        // The dfast backend reads an attached dictionary in place as well, once
        // it has tables: a dictionary shorter than a short key indexes nothing
        // and stays unattached. The input has to fit the window too, or a
        // later block would evict the dictionary the scan reads in front of it.
        let dfast_key_len = params
            .dfast
            .map_or(0, |d| crate::encoding::dfast::dfast_key_len(d.min_match));
        let dfast_dict_in_place = |len: usize| {
            matches!(next_backend, super::strategy::BackendTag::Dfast)
                && dict_attaches
                && dict_len >= dfast_key_len
                && len <= max_window_size
        };
        // The Fast backend scans a slice in place behind a dictionary however it
        // holds it: attached, in a table of its own; copied or loaded, in the
        // frame's table, the dictionary's bytes at the front of the history and
        // the input read where it lies (upstream's `extDict` scan). A copied
        // dictionary fills the table before the input is registered, so the
        // two together must fit the positions a tagged slot holds: past them
        // the in-place scan would have to start the table over and lose the
        // dictionary, where the owned history drains and keeps it.
        let fast_dict_in_place = |len: usize| {
            matches!(next_backend, super::strategy::BackendTag::Simple)
                && (fast_attach
                    || len.checked_add(dict_len).is_some_and(|joined| {
                        joined <= crate::encoding::simple::fast_kernel::hash_table::TAGGED_POSITION_LIMIT
                    }))
        };
        // The optimal parsers scan in place only a frame that fits the window:
        // past it the owned history evicts block by block, and the in-place
        // positions would no longer be the owned ones.
        let fits_optimal_window = |len: usize| {
            !matches!(next_backend, super::strategy::BackendTag::HashChain)
                || len <= max_window_size
        };
        self.frame_in_place = match workspace.ingest() {
            crate::encoding::workspace::IngestPlan::Slice(len) => {
                (dict_hint.is_none() || fast_dict_in_place(len) || dfast_dict_in_place(len))
                    && fits_optimal_window(len)
                    && (!long_distance || long_distance_in_place)
                    && self.borrowed_supported()
                    && len
                        .checked_add(dict_len)
                        .is_some_and(|len| len <= u32::MAX as usize)
            }
            _ => false,
        };
        // A Fast frame that copies its dictionary and is scanned in place keeps
        // the input's first bytes after the dictionary in its history
        // (`SEAM_PAD`).
        let seam_pad = if self.frame_in_place
            && dict_len > 0
            && !fast_attach
            && matches!(next_backend, super::strategy::BackendTag::Simple)
        {
            crate::encoding::simple::fast_kernel::kernel::SEAM_PAD
        } else {
            0
        };
        let history_bytes = frame_history_bytes(
            HistoryLayout::of(next_backend, long_distance),
            workspace,
            self.frame_in_place,
            hint,
            dict_len + seam_pad,
            max_window_size,
            level,
        );
        // The input the frame can write into its tables: the size when known,
        // otherwise the most its history is laid out to hold.
        let expected_input = hint.map_or(history_bytes, |bytes| {
            usize::try_from(bytes).unwrap_or(usize::MAX)
        });
        // The hint-dependent hash-table width the active backend applies, for
        // the primed-snapshot key. Dfast/Row compute it from `table_window_size`
        // below; HC/Fast leave it `0` because their widths live in `params`
        // (`hc.{hash,chain}_log` / `fast_hash_log`) — already part of the key.
        let mut resolved_table_bits: usize = 0;
        match &mut self.storage {
            MatcherStorage::Simple(m) => {
                // Per-level Fast cParams threaded from
                // resolve_level_params (see Simple-backend swap
                // arm above for the (level → params) mapping).
                let fast = params.fast.expect("Fast level row carries a FastConfig");
                // Same attach/copy split the dict-prime dispatch applies
                // below (`prime_with_dictionary`): only attach-mode dict
                // frames may keep the dictionary across the reset via an
                // epoch advance; a copy-mode frame re-primes its table.
                let dict_attach_epoch = fast_attach;
                // Dictionary frame the caller will restore the primed snapshot
                // into (the same `restores_primed_snapshot` rule on the same
                // mode and size) and whose snapshot matches this exact
                // resolved shape:
                // `restore_primed_dictionary`, called right after this reset,
                // will `clone_from` the snapshot over this matcher, replacing
                // the table contents and bias wholesale, so the reset's
                // full-table memset would be thrown away. The
                // key components mirror `reset_shape` below: Simple leaves
                // `resolved_table_bits` 0, and `fast_attach` is false in copy
                // mode by construction.
                // The slot format is the one component this reset has yet to
                // choose, so it travels with the carry: the reset leaves the
                // table only if it chooses the snapshot's format, which is
                // the only case the restore then accepts.
                let restored_slot_format = self
                    .primed
                    .as_deref()
                    .filter(|(_, _, captured)| {
                        restores_primed_snapshot(dict_use, hint)
                            && *captured
                                == PrimedKey {
                                    level,
                                    params,
                                    table_bits: 0,
                                    fast_attach: false,
                                    fast_tagged: captured.fast_tagged,
                                }
                    })
                    .map(|(_, _, captured)| captured.fast_tagged);
                let carry = if let Some(tagged) = restored_slot_format {
                    TableCarry::OverwrittenByRestore { tagged }
                } else if dict_attach_epoch {
                    TableCarry::AdvanceEpoch
                } else if dict_hint.is_none() {
                    TableCarry::Continue
                } else {
                    TableCarry::Clear
                };
                // The resolved `hashLog`, already bounded by the source in
                // `ZSTD_adjustCParams_internal` (`<= dictAndWindowLog + 1`).
                let hash_log = fast.hash_log;
                // The attached dictionary table takes the CDict's `hashLog`
                // (upstream `ZSTD_createCDict`: `ZSTD_getCParams(level,
                // UNKNOWN, dictSize)` adjusted for a `minSrcSize` source), not
                // the source-capped main width: a small source must not
                // shrink the table a large dictionary was sized for.
                // A dictionary loaded into the frame's tables is indexed at the
                // frame's own width: there is no separately-sized set.
                m.set_dict_table_hash_log(dict_tables.map(|cd| {
                    if loaded_into_frame {
                        hash_log
                    } else {
                        cd.hash_log
                    }
                }));
                let tables =
                    crate::encoding::simple::fast_kernel::hash_table::FastHashTable::workspace_bytes(
                        hash_log,
                    );
                // The history keeps only what the reset will, as on the dfast arm.
                m.retire_history();
                workspace.open(
                    tables + m.history_workspace_bytes(history_bytes),
                    max_window_size,
                );
                // The history binds first, carrying its bytes out from under
                // where the table may now land.
                m.bind_history(workspace, history_bytes);
                m.reset(
                    params.window_log,
                    hash_log,
                    fast.mls,
                    fast.step_size,
                    expected_input,
                    dict_hint.map_or(0, |sizes| sizes.content),
                    carry,
                    workspace,
                );
            }
            MatcherStorage::Dfast(dfast) => {
                dfast.max_window_size = max_window_size;
                let dcfg = params
                    .dfast
                    .expect("Dfast level row must carry a DfastConfig");
                // Upstream zstd `cParams.hashLog`/`chainLog` as resolved: every
                // path that produces them (the level, a dictionary's CDict, the
                // parameter overrides) has already down-sized them for the
                // source the way `ZSTD_adjustCParams_internal` does, `hashLog`
                // to the source's log plus one and `chainLog` to the log.
                //
                // A hinted frame then caps both at the source's own log,
                // deliberately one bit under upstream's `hashLog`: the long
                // table's extra bit doubles what a small frame clears (a fresh
                // 10 KiB level-3 frame ran 36% slower) for a few bytes per
                // megabyte of output. Only frames without a dictionary are
                // capped: a copied or loaded dictionary sits in the live tables
                // too, which keep the widths resolved for it, and an attached
                // one keeps upstream's widths for the input alone. Capped, its
                // long table held twice the live slots a position probes, so
                // the in-window test there ran 25% taken where upstream's runs
                // 15%, and mispredicted with it.
                let input_only = dict_hint.is_none();
                let window_bits =
                    self.reset_size_log
                        .filter(|_| input_only)
                        .map_or(usize::MAX, |log| {
                            let log =
                                log.max(crate::encoding::levels::config::MIN_WINDOW_LOG) as usize;
                            log.min(max_window_size.ilog2() as usize)
                        });
                let long_bits = (dcfg.long_hash_log as usize).min(window_bits);
                let short_bits = (dcfg.short_hash_log as usize).min(window_bits);
                resolved_table_bits = long_bits;
                dfast.set_hash_bits(long_bits, short_bits);
                dfast.set_min_match(dcfg.min_match);
                // The attached dictionary tables take the CDict's geometry
                // (upstream hashes the dictMatchState tables with
                // `dictCParams`), not the source-capped live widths.
                dfast.set_dict_table_bits(dict_tables.map(|cd| {
                    // Loaded into the frame's tables: the frame's own widths.
                    if loaded_into_frame {
                        return (long_bits, short_bits);
                    }
                    (cd.hash_log as usize, cd.chain_log as usize)
                }));
                // A copy-mode frame (source past the attach cutoff, or a
                // dictionary too large to tag) merges the dictionary into the
                // live tables; a resident attach-mode table must not be
                // re-borrowed under it (same decision as the prime dispatch).
                // The width-change detach in `set_hash_bits` does not cover an
                // unhinted attach frame followed by a large hinted one whose
                // live widths coincide at the level's full widths. Parked, the
                // tables serve the next frame that attaches this dictionary.
                if dict_hint.is_some() && !dict_attaches {
                    dfast.park_dict_cache();
                }
                // The widths are settled, so the tables can be laid out; the
                // reset below reads whether they continue the last frame's.
                // The history binds first, carrying its bytes out from under
                // where the tables may now land.
                let tables = dfast.tables_workspace_bytes();
                // The history keeps only what the reset will: laid out and
                // carried over at its full length, a long stream's window would
                // be moved into room the next frame never reads.
                dfast.retire_history();
                workspace.open(
                    tables + dfast.history.workspace_bytes(history_bytes),
                    max_window_size,
                );
                dfast.history.bind(workspace, history_bytes);
                // Tagged slots unless the dictionary is attached (its loop reads
                // the live tables bare), the window, dictionary included, is
                // past what a tagged slot's position range keeps across a rebase,
                // or the target scans that window faster bare.
                // A slice scanned in place rebases as a staged stream does, at
                // the start of the block that would pass the range, so its
                // length does not enter.
                let dict_len = dict_hint.map_or(0, |sizes| sizes.content);
                let tagged = !dict_attaches
                    && max_window_size.checked_add(dict_len).is_some_and(|window| {
                        window <= crate::encoding::dfast::DFAST_TAGGED_WINDOW_LIMIT
                            && !crate::encoding::dfast::DFAST_BARE_WINDOWS.contains(&window)
                    });
                dfast.bind_tables(workspace, tagged);
                dfast.reset();
            }
            MatcherStorage::Row(row) => {
                row.max_window_size = max_window_size;
                row.lazy_depth = params.lazy_depth;
                row.set_dict_plan(dict_plan);
                // The resolved widths, already bounded by the source (or taken
                // from the CDict's cParams for a dictionary frame).
                let row_cfg = params.row.expect("Row level row carries a RowConfig");
                row.configure(row_cfg);
                // Key the primed snapshot on the width the backend ACTUALLY
                // applied (`set_hash_bits` clamps the request): recording the
                // request — or the 0 default on the unhinted path — keys
                // identical table geometries apart and forces needless
                // dictionary re-primes.
                resolved_table_bits = row.hash_bits();
                // The finder and its widths are settled by `configure`, so the
                // tables can be laid out; the reset reads whether they continue
                // the last frame's. The history keeps only what the reset can,
                // as on the dfast arm.
                row.retire_history();
                workspace.open(
                    row.tables_workspace_bytes() + row.history.workspace_bytes(history_bytes),
                    max_window_size,
                );
                row.history.bind(workspace, history_bytes);
                row.bind_tables(workspace);
                row.reset();
            }
            MatcherStorage::HashChain(hc) => {
                hc.table.max_window_size = max_window_size;
                // The resolved widths, already bounded by the source (or taken
                // from the CDict's cParams for a dictionary frame).
                let hc_cfg = params.hc.expect("HashChain level row carries an HcConfig");
                hc.configure(hc_cfg, strategy_tag, params.window_log);
                // The attached dictionary tree takes the CDict's `hashLog`, as
                // the Fast and Dfast attached tables do.
                // A primed tree of another width is dropped here, as the Fast
                // backend's `set_dict_table_hash_log` does: the reset below
                // re-borrows a primed tree without the shape check of the
                // build, and source-capped live widths can stay the same while
                // the CDict's changes.
                let dict_hash_log = dict_tables.map_or(0, |cd| cd.hash_log as usize);
                if hc
                    .table
                    .dms
                    .table()
                    .is_some_and(|t| t.hash_log != dict_hash_log)
                {
                    hc.table.dms.invalidate();
                }
                hc.table.dict_table_hash_log = dict_hash_log;
                // A copy-mode frame merges the dictionary into the live tables,
                // so the previous attach frame's dms must not be re-borrowed
                // under it (the same decision the prime makes, taken here
                // because the reset below re-borrows on a primed dms alone).
                if dict_hint.is_some() && !dict_attaches {
                    hc.table.dms.invalidate();
                }
                // The widths are settled by `configure`, so the tables can be
                // laid out before the reset retires the previous frame's
                // entries in them.
                let tables = hc.table.tables_workspace_bytes();
                // The history keeps only what the reset will, as on the dfast arm.
                hc.table.retire_history();
                // The optimal parser's scratch sits beside the tables, so a
                // frame takes one allocation, as upstream's context does. Its
                // plan holds a block, the one `open` sizes the layout for.
                let block = workspace.block_for_window(max_window_size);
                workspace.open(
                    tables
                        + crate::encoding::bt::BtMatcher::scratch_workspace_bytes(block)
                        + hc.table.history.workspace_bytes(history_bytes),
                    max_window_size,
                );
                hc.table.history.bind(workspace, history_bytes);
                hc.table.bind_tables(workspace);
                hc.bt.bind_scratch(
                    workspace,
                    block,
                    matches!(
                        hc.strategy_tag,
                        super::strategy::StrategyTag::BtUltra
                            | super::strategy::StrategyTag::BtUltra2
                    ),
                );
                hc.reset();
            }
        }
        // The long-distance matcher for the frame, whichever strategy runs it.
        // The same parameters keep the table allocation and only clear it, as
        // upstream reuses its `ldmState_t`.
        #[cfg(feature = "ldm")]
        {
            // Edited in place: the producer is never moved out and back.
            match (frame_ldm, &mut self.ldm) {
                (Some(p), Some(existing)) if existing.params() == p => existing.clear(),
                (Some(p), slot) => *slot = Some(super::ldm::LdmProducer::new(p)),
                (None, slot) => {
                    if slot.is_some() {
                        *slot = None;
                    }
                }
            }
            // A dictionary the reset kept in place is the frame's first bytes.
            self.ldm_committed_end = self.storage.committed_window().len();
            self.ldm_dict_end = self.ldm_committed_end;
            self.ldm_split_block = None;
        }
        // Long-distance matching reads the committed window as one slice, so
        // its frames keep the history in one segment.
        #[cfg(feature = "ldm")]
        let one_segment = self.ldm.is_some();
        #[cfg(not(feature = "ldm"))]
        let one_segment = false;
        self.storage.set_ring_history(!one_segment);
        // Record the resolved matcher shape for the primed-snapshot key. Captured
        // here (post-resolution, after the test-only param override) so the key
        // reflects exactly the geometry the restored `storage` must match. The
        // Fast attach-vs-copy mode is part of the shape ONLY for the Simple
        // backend (it decides the distinct dict-table shape that backend builds).
        // Dfast/Row/HashChain have their OWN attach/copy regimes, but this bit
        // models only the Fast table split; those backends are keyed by the
        // resolved matcher geometry instead, so folding the Fast bit into their
        // key would over-key identical resolved shapes. `fast_attach` is the
        // decision `prime_with_dictionary` makes from the same `reset_size_log`.
        // The Fast slot format this reset chose; only the Simple backend has one.
        let fast_tagged = matches!(&self.storage, MatcherStorage::Simple(m) if m.slots_tagged());
        self.reset_shape = Some((params, resolved_table_bits, fast_attach, fast_tagged));
        // Everything is laid out in `workspace` now. A driver reset on its own
        // before it joined a context still holds the workspace it used then,
        // which nothing points into any more; on its own the field is empty
        // here, since `reset` has it out for the call.
        self.own_workspace = None;
    }

    // Dictionary entry points forward to the `dict_prime` child module, which
    // owns the prime / snapshot lifecycle (it reaches the driver's private
    // `primed` / `reset_shape` state directly as a descendant module).

    #[inline]
    fn dictionary_is_resident(&self) -> bool {
        self.dictionary_is_resident_impl()
    }

    #[inline]
    fn reapply_resident_dictionary(&mut self, offset_hist: [u32; 3]) {
        self.reapply_resident_dictionary_impl(offset_hist)
    }

    #[inline]
    fn prime_with_dictionary(&mut self, dict_content: &[u8], offset_hist: [u32; 3]) {
        // For a caller driving the matcher through the trait; the encoder
        // calls `prime_with_dictionary_with` under its frame's tier.
        crate::encoding::fastpath::with_encode_tier!(
            self.tier,
            // SAFETY: without `borrow` the content is copied, so no lifetime
            // is asked of it.
            K => unsafe { self.prime_with_dictionary_with::<K>(dict_content, offset_hist, None, false) }
        )
    }

    #[inline]
    fn restore_primed_dictionary(&mut self, level: super::CompressionLevel) -> bool {
        self.restore_primed_dictionary_impl(level)
    }

    #[inline]
    fn capture_primed_dictionary(&mut self, level: super::CompressionLevel) {
        self.capture_primed_dictionary_impl(level)
    }

    #[inline]
    fn invalidate_primed_dictionary(&mut self) {
        self.invalidate_primed_dictionary_impl()
    }

    #[inline]
    fn seed_dictionary_entropy(
        &mut self,
        huff: Option<&crate::huff0::huff0_encoder::HuffmanTable>,
        ll: Option<&crate::fse::fse_encoder::FSETable>,
        ml: Option<&crate::fse::fse_encoder::FSETable>,
        of: Option<&crate::fse::fse_encoder::FSETable>,
    ) {
        self.seed_dictionary_entropy_impl(huff, ll, ml, of)
    }

    fn leave_workspace(&mut self) {
        match &mut self.storage {
            MatcherStorage::Simple(m) => m.leave_workspace(),
            MatcherStorage::Dfast(m) => {
                m.tables.leave_workspace();
                m.history.leave_workspace();
            }
            MatcherStorage::Row(m) => {
                m.tables.leave_workspace();
                m.history.leave_workspace();
            }
            MatcherStorage::HashChain(m) => {
                m.table.tables.leave_workspace();
                m.table.history.leave_workspace();
                m.bt.leave_workspace();
            }
        }
    }

    fn window_size(&self) -> u64 {
        self.reported_window_size as u64
    }

    fn matches_beyond_window_tables(&self) -> bool {
        #[cfg(feature = "ldm")]
        return self.ldm.is_some();
        #[cfg(not(feature = "ldm"))]
        false
    }

    fn settle_block_cut(&mut self, window: usize, cut: usize) -> usize {
        // For a caller driving the matcher through the trait; the encoder
        // calls `settle_block_cut_with` under its frame's tier.
        crate::encoding::fastpath::with_encode_tier!(
            self.tier,
            K => self.settle_block_cut_with::<K>(window, cut)
        )
    }

    fn get_last_space(&mut self) -> &[u8] {
        // A block matched in pieces is still one block to the encoder.
        #[cfg(feature = "ldm")]
        if let Some(len) = self.ldm_split_block {
            let window = self.storage.committed_window();
            return &window[window.len() - len..];
        }
        match &self.storage {
            MatcherStorage::Simple(m) => m.last_committed_space(),
            MatcherStorage::Dfast(m) => m.get_last_space(),
            MatcherStorage::Row(m) => m.get_last_space(),
            MatcherStorage::HashChain(m) => m.table.get_last_space(),
        }
    }

    /// Read the next block STRAIGHT into the backend's history buffer.
    ///
    /// The bytes are in the buffer but not yet part of the window: the caller
    /// picks the block boundary from [`Self::uncommitted_input`] and then
    /// calls [`Self::commit_filled`].
    fn fill_in_place(
        &mut self,
        capacity: usize,
        fill: &mut dyn FnMut(&mut HistoryBuf) -> (usize, bool),
    ) -> (usize, bool) {
        match &mut self.storage {
            MatcherStorage::Simple(m) => m.fill_uncommitted(capacity, fill),
            MatcherStorage::Dfast(m) => m.fill_uncommitted(capacity, fill),
            MatcherStorage::Row(m) => m.fill_uncommitted(capacity, fill),
            MatcherStorage::HashChain(m) => m.table.fill_uncommitted(capacity, fill),
        }
    }

    /// Bytes read by [`Self::fill_in_place`] that no block has claimed yet.
    fn uncommitted_input(&self) -> &[u8] {
        match &self.storage {
            MatcherStorage::Simple(m) => m.uncommitted(),
            MatcherStorage::Dfast(m) => m.uncommitted(),
            MatcherStorage::Row(m) => m.uncommitted(),
            MatcherStorage::HashChain(m) => m.table.uncommitted(),
        }
    }

    /// Claim `len` bytes of [`Self::uncommitted_input`] as the next block.
    ///
    /// A dictionary inflates `max_window_size` so the primed bytes stay
    /// reachable, and once eviction carries them out of the window that
    /// inflation has to be retired. Skipping it leaves the backend admitting
    /// matches older than the window the frame header reports, which encodes
    /// an offset no decoder can resolve.
    fn commit_filled(&mut self, len: usize) {
        #[cfg(feature = "ldm")]
        {
            self.ldm_committed_end += len;
            self.ldm_split_block = None;
        }
        // The window backends evict whole blocks inside `commit_block`,
        // subtracting each evicted block from `window_size` and then adding
        // `len`, so `pre + len - post` is exactly what was evicted and never
        // negative; the sum is two byte counts bounded by the window. The Fast
        // backend reports the bytes it drained itself.
        let evicted_bytes = match &mut self.storage {
            MatcherStorage::Simple(m) => m.commit_block(len),
            MatcherStorage::Dfast(m) => {
                let pre = m.window_size;
                m.commit_block(len);
                pre + len - m.window_size
            }
            MatcherStorage::Row(m) => {
                let pre = m.window_size;
                m.commit_block(len);
                pre + len - m.window_size
            }
            MatcherStorage::HashChain(m) => {
                let pre = m.table.window_size;
                m.table.commit_block(len);
                pre + len - m.table.window_size
            }
        };
        // The second trim pass only does work when retiring the budget shrank
        // `max_window_size` below the backend's window, so the common
        // no-dictionary commit skips it.
        if self.retire_dictionary_budget(evicted_bytes) {
            self.trim_after_budget_retire();
        }
    }

    fn start_matching(&mut self, mut handle_sequence: impl FnMut(Sequence)) {
        // For a caller driving the matcher through the trait itself, such as
        // a wrapper that records what it emits. The encoder does not come
        // here: it reaches the driver through `builtin_driver` and searches
        // under the tier it chose for the frame. Either way the tier was
        // detected once, at construction.
        //
        // The trait reports plain offsets. The Fast backend reports wire ones
        // against the repeat offsets it starts the block from, so they are
        // turned back here, against a copy that follows the scan's own.
        let mut fast_rep = match &self.storage {
            MatcherStorage::Simple(m) => Some(m.repeat_offsets()),
            _ => None,
        };
        let mut plain = |sequence: Sequence| match (sequence, fast_rep.as_mut()) {
            (
                Sequence::Triple {
                    literal_len,
                    offset,
                    match_len,
                },
                Some(rep),
            ) => handle_sequence(Sequence::Triple {
                literal_len,
                offset: crate::encoding::simple::fast_matcher::fast_plain_offset(
                    rep,
                    offset,
                    literal_len,
                ),
                match_len,
            }),
            (sequence, _) => handle_sequence(sequence),
        };
        // The sink is passed on as one `dyn` type, so the search is compiled
        // once per tier for every such caller rather than once per caller's
        // closure; the encoder's own path keeps its sink's concrete type.
        let sink: &mut dyn FnMut(Sequence) = &mut plain;
        crate::encoding::fastpath::with_encode_tier!(
            self.tier,
            K => self.start_matching_with::<K>(&mut *sink)
        )
    }

    #[inline]
    fn builtin_driver(&mut self) -> Option<&mut MatchGeneratorDriver> {
        Some(self)
    }

    fn skip_matching(&mut self) {
        self.skip_matching_with_hint(None);
    }

    fn skip_matching_with_hint(&mut self, incompressible_hint: Option<bool>) {
        // For a caller driving the matcher through the trait; the encoder
        // calls `skip_matching_with_hint_with` under its frame's tier.
        crate::encoding::fastpath::with_encode_tier!(
            self.tier,
            K => self.skip_matching_with_hint_with::<K>(incompressible_hint)
        )
    }
}

impl MatchGeneratorDriver {
    /// [`Matcher::skip_matching_with_hint`] compiled for the kernel tier `K`:
    /// the block is still searched for long-distance matches.
    pub(crate) fn skip_matching_with_hint_with<K: EncodeTier>(
        &mut self,
        incompressible_hint: Option<bool>,
    ) {
        // Borrowed one-shot Fast path: a staged block range routes to the
        // borrowed skip (records the range for `get_last_space`, primes
        // hashes on the dict-priming hint) with no owned-history append
        // and nothing to recycle. Stage is consumed.
        if let Some((block_start, block_end)) = self.borrowed_pending.take() {
            // As below for an owned block: the long-distance store moves past
            // this block, keeping what was searched ahead of it.
            #[cfg(feature = "ldm")]
            if self.ldm.is_some() {
                self.take_long_distance_block::<K>();
            }
            // The input is the whole frame, so nothing reads what its last
            // block would index: no later block follows, and the next frame
            // starts a window past it or, behind a dictionary, verifies every
            // candidate it takes. Unsearched, that block is then only staged.
            let last_block = block_end == self.borrowed_len;
            let staged_hint = if last_block {
                None
            } else {
                incompressible_hint
            };
            match self.active_backend() {
                super::strategy::BackendTag::Simple => {
                    self.simple_mut()
                        .skip_matching_borrowed(block_start, block_end, staged_hint)
                }
                super::strategy::BackendTag::Dfast => self
                    .dfast_matcher_mut()
                    .skip_matching_borrowed(block_start, block_end, staged_hint),
                super::strategy::BackendTag::Row => self.row_matcher_mut().skip_matching_borrowed(
                    block_start,
                    block_end,
                    staged_hint,
                ),
                // The block was staged with `set_borrowed_block`; the skip
                // indexes it like an owned one, and the last one not at all:
                // the tree has no "staged only" form short of leaving it alone.
                super::strategy::BackendTag::HashChain => {
                    if !last_block {
                        self.skip_backend::<K>(incompressible_hint)
                    }
                }
            }
            return;
        }
        // A block written out unsearched is still searched for long matches,
        // as upstream searches every block it compresses, and its matches are
        // taken past.
        #[cfg(feature = "ldm")]
        if self.ldm.is_some() {
            self.take_long_distance_block::<K>();
        }
        self.skip_backend::<K>(incompressible_hint);
    }
}

impl MatchGeneratorDriver {
    /// Index the last committed block (or piece of one) in the backend
    /// without searching it, leaving the long-distance state alone.
    fn skip_backend<K: EncodeTier>(&mut self, incompressible_hint: Option<bool>) {
        match self.active_backend() {
            super::strategy::BackendTag::Simple => {
                self.simple_mut()
                    .skip_matching_with_hint(incompressible_hint);
            }
            super::strategy::BackendTag::Dfast => {
                self.dfast_matcher_mut().skip_matching(incompressible_hint)
            }
            super::strategy::BackendTag::Row => self
                .row_matcher_mut()
                .skip_matching_with_hint(incompressible_hint),
            super::strategy::BackendTag::HashChain => self
                .hc_matcher_mut()
                .skip_matching::<K>(incompressible_hint),
        }
    }
}

/// The sink every owned match runs against: `handle_sequence`, except that a
/// block's trailing literals go to `gap_literals` when it is `Some`, as the
/// gap before a long-distance match needs them. One sink type for the plain
/// block and for those gaps compiles each backend's scan once per caller sink
/// instead of twice.
fn owned_sink<'a, F: FnMut(Sequence)>(
    handle_sequence: &'a mut F,
    gap_literals: &'a mut Option<usize>,
) -> impl FnMut(Sequence) + 'a {
    // The guard is read only for the block's last report, never per triple.
    // Each arm rebuilds the report from its fields: forwarding the matched
    // value whole copies it as one 32-byte block out of the separate stores
    // that wrote it, and that copy stalls on every triple.
    move |sequence| match sequence {
        Sequence::Triple {
            literal_len,
            offset,
            match_len,
        } => handle_sequence(Sequence::Triple {
            literal_len,
            offset,
            match_len,
        }),
        Sequence::Literals { len } => match gap_literals {
            Some(gap) => *gap = len,
            None => handle_sequence(Sequence::Literals { len }),
        },
    }
}

impl MatchGeneratorDriver {
    /// Start the next block from the decoder's repeat offsets `history` if the
    /// active backend reports wire offsets, and say whether it does. The Fast
    /// scan does: it codes each sequence's offset (RFC 8878 3.1.1.5) as it
    /// finds the match, against the decoder's repeats, which it leaves for
    /// [`Self::fast_repeat_offsets`], or on x86 against its search's, with the
    /// block encoder recoding the block after it (`name_repeats`). Every other
    /// backend keeps a history of its own and reports plain offsets.
    pub(crate) fn begin_block_offsets(&mut self, history: &[u32; 3]) -> bool {
        match &mut self.storage {
            MatcherStorage::Simple(m) => {
                m.set_repeat_offsets([history[0], history[1]]);
                true
            }
            _ => false,
        }
    }

    /// The decoder's first two repeat offsets after a block the Fast scan
    /// reported (see [`Self::begin_block_offsets`]).
    pub(crate) fn fast_repeat_offsets(&self) -> [u32; 2] {
        match &self.storage {
            MatcherStorage::Simple(m) => m.repeat_offsets(),
            _ => unreachable!("only the Fast scan reports wire offsets"),
        }
    }

    /// The block's Fast scan into `sink`, as [`Self::start_matching_with`]
    /// runs it, and whether it ran: not when the frame's search is another
    /// backend's, or a sequence producer or long-distance matcher stands in for
    /// the scan. Then nothing is consumed and the caller takes the general path.
    pub(crate) fn fast_scan_block<K: EncodeTier>(
        &mut self,
        sink: &mut impl crate::encoding::simple::fast_kernel::kernel::FastSink,
    ) -> bool {
        #[cfg(feature = "ldm")]
        if self.ldm.is_some() {
            return false;
        }
        if self.borrowed_pending.is_some() {
            if self.active_backend() != super::strategy::BackendTag::Simple {
                return false;
            }
            let Some((block_start, block_end)) = self.borrowed_pending.take() else {
                unreachable!("tested above");
            };
            let m = self.simple_mut();
            if m.dict_is_attached() {
                m.start_matching_borrowed_dict::<K>(block_start, block_end, sink);
            } else {
                m.start_matching_borrowed(block_start, block_end, sink);
            }
            return true;
        }
        if self.producer.is_some() || self.search != super::strategy::SearchMethod::Fast {
            return false;
        }
        self.simple_mut().start_matching(sink);
        true
    }

    /// [`Matcher::start_matching`] compiled for the kernel tier `K`, the one
    /// the encoder chose for the frame. Nothing below asks for a tier.
    pub(crate) fn start_matching_with<K: EncodeTier>(
        &mut self,
        mut handle_sequence: impl FnMut(Sequence),
    ) {
        // Borrowed one-shot Fast path: if the frame driver staged a
        // block range via `set_borrowed_block`, scan it in place against
        // the borrowed window instead of the owned committed block. Only
        // the Simple backend is instrumented (the gate guarantees it),
        // and the stage is consumed so the next block re-stages.
        if let Some((block_start, block_end)) = self.borrowed_pending.take() {
            // Long-distance matches are taken outright below the optimal
            // parser; only the Fast backend reaches here with them (the reset
            // keeps every other backend's long-distance frame owned).
            #[cfg(feature = "ldm")]
            if self.ldm.is_some()
                && self.start_matching_long_distance_borrowed::<K>(
                    block_start,
                    block_end,
                    &mut handle_sequence,
                )
            {
                return;
            }
            // The borrowed scans share their kernels with the owned ones, so
            // they report through the same sink type.
            let mut forward = None;
            let mut sink = owned_sink(&mut handle_sequence, &mut forward);
            match self.active_backend() {
                super::strategy::BackendTag::Simple => {
                    let m = self.simple_mut();
                    if m.dict_is_attached() {
                        // Dict-attach borrowed scan: live matches read the
                        // borrowed input in place, dict matches read the
                        // committed dict prefix via the 2-segment counter.
                        m.start_matching_borrowed_dict::<K>(block_start, block_end, &mut sink);
                    } else {
                        m.start_matching_borrowed(block_start, block_end, &mut sink);
                    }
                }
                super::strategy::BackendTag::Dfast => self
                    .dfast_matcher_mut()
                    .start_matching_borrowed::<K>(block_start, block_end, &mut sink),
                super::strategy::BackendTag::Row => {
                    // Same greedy/lazy parse split as the owned RowHash arm.
                    let greedy = self.parse == super::strategy::ParseMode::Greedy;
                    self.row_matcher_mut().start_matching_borrowed::<K>(
                        block_start,
                        block_end,
                        greedy,
                        &mut sink,
                    );
                }
                // Staged with `set_borrowed_block`; the parse reads the block
                // range and its bytes through the in-place window.
                super::strategy::BackendTag::HashChain => self.start_matching_owned::<K>(&mut sink),
            }
            return;
        }
        if self.producer.is_some() {
            // A producer stands in for every parser, the optimal one too, so
            // its block's long matches are taken outright at any strategy and
            // the producer parses the literals between them. Upstream refuses
            // the pair instead (zstd.h, block-level sequence producer
            // limitations); taking both loses neither.
            #[cfg(feature = "ldm")]
            if self.ldm.is_some() {
                // Where the producer fails with fallback, the backend matches
                // what is left without long-match candidates: this block's are
                // taken outright, and the optimal parser still holds the last
                // block's, whose block-relative positions would name the wrong
                // bytes here (its candidates are trusted, not re-checked).
                if matches!(self.search, super::strategy::SearchMethod::BinaryTree) {
                    let MatcherStorage::HashChain(hc) = &mut self.storage else {
                        unreachable!("the optimal parser runs on the hash-chain backend");
                    };
                    hc.bt.ldm_sequences.clear();
                }
                if self.start_matching_long_distance::<K>(&mut handle_sequence, true) {
                    return;
                }
                if self.match_produced::<K>(&mut handle_sequence) {
                    return;
                }
                // The producer failed with fallback on a block with no long
                // match, which is already taken: the backend matches it.
                let mut gap_literals = None;
                self.start_matching_owned::<K>(&mut owned_sink(
                    &mut handle_sequence,
                    &mut gap_literals,
                ));
                return;
            }
            if self.match_produced::<K>(&mut handle_sequence) {
                return;
            }
        }
        #[cfg(feature = "ldm")]
        if self.ldm.is_some() {
            // The optimal parser weighs long-distance matches as candidates;
            // below it they are taken outright (upstream
            // `ZSTD_ldm_blockCompress`, `zstd_ldm.c:685-749`).
            if matches!(self.search, super::strategy::SearchMethod::BinaryTree) {
                self.take_long_distance_block::<K>();
                let MatcherStorage::HashChain(hc) = &mut self.storage else {
                    unreachable!("the optimal parser runs on the hash-chain backend");
                };
                core::mem::swap(&mut self.ldm_block, &mut hc.bt.ldm_sequences);
            } else if self.start_matching_long_distance::<K>(&mut handle_sequence, false) {
                return;
            }
        }
        let mut gap_literals = None;
        self.start_matching_owned::<K>(&mut owned_sink(&mut handle_sequence, &mut gap_literals));
    }

    /// [`Matcher::settle_block_cut`] compiled for the kernel tier `K`.
    pub(crate) fn settle_block_cut_with<K: EncodeTier>(
        &mut self,
        window: usize,
        cut: usize,
    ) -> usize {
        #[cfg(feature = "ldm")]
        return self.settle_long_distance_cut::<K>(window, cut);
        #[cfg(not(feature = "ldm"))]
        {
            let _ = window;
            cut
        }
    }

    /// Match the last committed block of the owned history with the frame's
    /// backend.
    fn start_matching_owned<K: EncodeTier>(&mut self, handle_sequence: &mut impl FnMut(Sequence)) {
        use super::strategy::{self, StrategyTag};
        // Decoupled parse×search dispatch (fires once per block). The
        // search axis (`self.search`) picks the candidate-finding backend;
        // the parse axis (greedy vs lazy depth) is carried by the
        // backend's runtime `lazy_depth`, set per level at `reset()`.
        // The two are independent, so any parse can run on any search
        // backend. The `BinaryTree` arm still selects the opt `Strategy`
        // ZST off `strategy_tag` so `compress_block::<S>` keeps its
        // const-folded optimal-parser monomorphisation.
        use super::strategy::SearchMethod;
        match self.search {
            SearchMethod::Fast => {
                self.simple_mut().start_matching(handle_sequence);
            }
            SearchMethod::DoubleFast => {
                self.dfast_matcher_mut()
                    .start_matching::<K>(handle_sequence);
            }
            SearchMethod::RowHash | SearchMethod::BinaryTreeLazy => {
                // One upstream `lazy_generic` body for greedy (depth 0: a
                // repcode hit is stored without a search, no lookahead), lazy
                // / lazy2 (`lazy_depth` 1 / 2) and btlazy2 (depth 2 over the
                // binary-tree finder); the finder (rows / chain / tree) was
                // resolved at `configure`.
                self.row_matcher_mut().start_matching::<K>(handle_sequence);
            }
            SearchMethod::BinaryTree => match self.strategy_tag {
                StrategyTag::BtOpt => self.compress_block::<strategy::BtOpt, K>(handle_sequence),
                StrategyTag::BtUltra => {
                    self.compress_block::<strategy::BtUltra, K>(handle_sequence)
                }
                StrategyTag::BtUltra2 => {
                    self.compress_block::<strategy::BtUltra2, K>(handle_sequence)
                }
                _ => unreachable!(
                    "SearchMethod::BinaryTree requires an optimal strategy tag (BtOpt/BtUltra/BtUltra2)"
                ),
            },
        }
    }
}

impl MatchGeneratorDriver {
    /// Monomorphised optimal-parser entry point. Only the `BinaryTree`
    /// search arm of [`Matcher::start_matching`] routes here, selecting
    /// the concrete opt `S: Strategy` (BtOpt / BtUltra / BtUltra2) off
    /// `strategy_tag`, so the optimiser keeps the cost-model predicates
    /// (`S::USE_BT` / `S::USE_HASH3` / `S::ACCURATE_PRICE` /
    /// `S::TWO_PASS_SEED`) const-folded per strategy. The other search
    /// backends are dispatched directly off the search axis and never reach
    /// this method.
    fn compress_block<S: super::strategy::Strategy, K: EncodeTier>(
        &mut self,
        handle_sequence: &mut impl FnMut(Sequence),
    ) {
        debug_assert_eq!(S::BACKEND, super::strategy::BackendTag::HashChain);
        debug_assert!(
            S::USE_BT,
            "compress_block only handles the optimal (BT) path"
        );
        self.hc_matcher_mut()
            .start_matching_optimal::<S, K>(handle_sequence);
    }
}

#[cfg(feature = "bench-internals")]
pub(crate) fn level22_block_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    let mut savings = 0i64;
    while cursor < data.len() {
        let remaining = data.len() - cursor;
        let candidate_len = remaining.min(super::cost_model::HC_BLOCKSIZE_MAX);
        let block_len = crate::encoding::frame_compressor::optimal_block_size(
            CompressionLevel::Level(22),
            &data[cursor..cursor + candidate_len],
            remaining,
            super::cost_model::HC_BLOCKSIZE_MAX,
            savings,
        )
        .min(candidate_len)
        .max(1);
        ranges.push((cursor, block_len));
        cursor += block_len;
        // The exact upstream zstd gate uses compressed-size savings. For this corpus
        // parity harness, after the first full block has compressed, savings is
        // sufficient to authorize the same pre-block splitter path.
        if cursor >= super::cost_model::HC_BLOCKSIZE_MAX {
            savings = 3;
        }
    }
    ranges
}

#[cfg(feature = "bench-internals")]
fn merge_block_delimiters(sequences: Vec<(usize, usize, usize)>) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::with_capacity(sequences.len());
    let mut pending_lits = 0usize;
    for (lit_len, offset, match_len) in sequences {
        if offset == 0 && match_len == 0 {
            pending_lits = pending_lits.saturating_add(lit_len);
            continue;
        }
        out.push((lit_len.saturating_add(pending_lits), offset, match_len));
        pending_lits = 0;
    }
    if pending_lits > 0 {
        out.push((pending_lits, 0, 0));
    }
    out
}

/// White-box capture of the level-22 sequence stream (literal-length,
/// offset, match-length triples) the match generator emits for `data`,
/// with block-delimiter pseudo-sequences merged into the following
/// triple's literal run. Pure Rust; the C-conformance comparison that
/// consumes it lives in the `ffi-bench` crate.
#[cfg(feature = "bench-internals")]
pub(crate) fn collect_level22_sequences(data: &[u8]) -> Vec<(usize, usize, usize)> {
    merge_block_delimiters(collect_level22_sequences_with_delimiters(data))
        .into_iter()
        .filter(|(_, offset, match_len)| *offset != 0 || *match_len != 0)
        .collect()
}

#[cfg(feature = "bench-internals")]
fn collect_level22_sequences_with_delimiters(data: &[u8]) -> Vec<(usize, usize, usize)> {
    let mut driver = MatchGeneratorDriver::for_level(
        super::cost_model::HC_BLOCKSIZE_MAX,
        1,
        CompressionLevel::Level(22),
    );
    driver.set_source_size_hint(data.len() as u64);
    driver.reset(CompressionLevel::Level(22));

    let mut sequences = Vec::new();
    for (chunk_start, chunk_len) in level22_block_ranges(data) {
        driver.commit_input(&data[chunk_start..chunk_start + chunk_len]);
        driver.start_matching(|seq| {
            let entry = match seq {
                Sequence::Literals { len } => (len, 0usize, 0usize),
                Sequence::Triple {
                    literal_len,
                    offset,
                    match_len,
                } => (literal_len, offset, match_len),
            };
            sequences.push(entry);
        });
    }
    sequences
}

#[cfg(test)]
mod tests;
