//! Upstream zstd-shape Fast strategy matcher backend — selected for every
//! Fast-strategy level (Uncompressed, Fastest, Level(1), and the
//! negative Level(-7..=-1) variants). Per-level dispatch on
//! `(fast_hash_log, fast_mls, fast_step_size)` is wired through
//! `LevelParams` → `with_params` / `reset` (step_size is part of
//! the construction/reset signature, not a separate setter).
//! Level(1) uses `(hash_log=14, mls=7, step_size=2)`; Fastest /
//! Uncompressed / Level(-1..=-7) use `(hash_log=14, mls=6)` with
//! `step_size` 2..8 driving upstream zstd's acceleration gradient on
//! negative levels.
//!
//! `use_cmov` is derived directly from `window_log` inside the
//! matcher (upstream zstd heuristic `windowLog < 19`) — NOT a
//! `LevelParams` field.
//!
//! Wraps the kernel from
//! [`super::fast_kernel::kernel::compress_block_fast`] and presents the
//! `Matcher` API expected by [`crate::encoding::match_generator::MatchGeneratorDriver`].
//! Replaces the SuffixStore-based `MatchGenerator` for the Fast strategy
//! path with a upstream zstd-parity hash table and tight per-block loop.
//!
//! Wired into production: the driver's `MatcherStorage::Simple` variant
//! holds `FastKernelMatcher` directly; the driver's Matcher trait
//! methods (`commit_filled` / `start_matching` / `skip_matching_with_hint`
//! / `reset` / `prime_with_dictionary` / `trim_after_budget_retire`)
//! all route through this module's inherent API.
//!
//! # Invariants this module guarantees
//!
//! - `prefix_start_index >= INITIAL_PREFIX_START_INDEX = 1` at all
//!   times. `history` holds real input bytes from position 0
//!   onward (no dummy region — M8 dropped the seeded sentinel byte
//!   for upstream zstd byte-range parity). Sentinel-0 protection comes from
//!   the kernel's `match_idx >= prefix_start_index` filter rejecting
//!   the hash table's empty-slot value `0`. After eviction / drain
//!   the buffer is rebased to position 0 and `prefix_start_index`
//!   resets to 1, making the first retained byte (`history[0]`)
//!   unmatchable — small ratio cost, accepted for sentinel safety.
//! - The committed history is bounded by [`eviction_cap`] (two windows, at
//!   most the `u32` position range) once a block is committed. See
//!   [`FastKernelMatcher::commit_block`].
//! - `rep[0..2]` is the decoder's first two repeat offsets as of the
//!   block being matched: the kernel probes against it, reports every
//!   sequence's offset as a wire code against it (RFC 8878 3.1.1.5), and
//!   leaves it as the decoder will hold it after the block. The block
//!   encoder sets it from its own offset history before each block and
//!   takes it back after ([`FastKernelMatcher::set_repeat_offsets`]), so a
//!   block the encoder writes raw, which the decoder never sees, does not
//!   leave it behind.

use crate::encoding::dict_attach::DictAttach;
use crate::encoding::match_table::storage::{FAST_HISTORY_LIMIT, MAX_PRIMED_WINDOW_SIZE};
use crate::encoding::workspace::HistoryBuf;

use super::fast_kernel::hash_table::{
    FastHashTable, TAG_BITS, TAGGED_POSITION_LIMIT, hash_ptr_raw,
};
use super::fast_kernel::kernel::compress_block_fast;
use super::fast_kernel::kernel::{DICT_TAG_BITS, DICT_TAG_MASK, FastSink};

/// Upstream zstd `ZSTD_defaultCParameters[level=1][srcSize > 256 KiB][Fast]`
/// constants. Kept for a driver's initial-state Fast matcher (which runs
/// BEFORE any `reset` from a resolved
/// `LevelParams`). Production calls thread per-level values
/// (`fast_hash_log`, `fast_mls`, `fast_step_size`) through
/// `LevelParams` instead.
pub(crate) const FAST_LEVEL_1_HASH_LOG: u32 = 14;
pub(crate) const FAST_LEVEL_1_MLS: u32 = 7;
/// Upstream zstd level-1 Fast `window_log`. Production code reads
/// `window_log` from the resolved [`crate::encoding::match_generator`]
/// `LevelParams` directly; this const exists only for the
/// [`FastKernelMatcher::new`] test-helper constructor and the
/// invariant assertions in this file's tests.
#[cfg(test)]
pub(crate) const FAST_LEVEL_1_WINDOW_LOG: u8 = 19;

/// Upstream zstd's initial repcode state — `(rep_offset1 = 1, rep_offset2 = 4)`
/// matches `ZSTD_initCCtx`'s reset of `rep` at the start of every
/// frame. Used both as a struct-init constant and as a recovery point
/// in `reset`.
pub(crate) const FAST_INITIAL_REP: [u32; 2] = [1, 4];

/// Drain start offset used by eviction / drain paths. Set to 0:
/// `history` holds real input bytes from position 0 onward,
/// upstream zstd-parity layout, no dummy region. Sentinel-0 protection
/// (hash table's empty-slot value `0` would otherwise be
/// indistinguishable from a real match at position 0) is provided
/// by [`INITIAL_PREFIX_START_INDEX`] = 1 via the kernel's
/// `match_idx >= prefix_start_index` filter.
///
/// Kept as a named constant so the drain math reads consistently
/// against future changes.
pub(crate) const HISTORY_DRAIN_BASE: usize = 0;

/// Upstream zstd's `prefixStartIndex` floor on fresh frames. Set to 1 (not 0)
/// so the kernel's `match_idx >= prefix_start_index` filter rejects
/// stale empty-slot lookups (value 0 in FastHashTable's all-zero
/// initial state). Upstream zstd relies on its `ip0 += (ip0 == prefixStart)`
/// bump to skip position 0 instead — both approaches match the same
/// 0..N-1 byte ranges for the hash table.
///
/// Tradeoff: this rejects legitimate position-0 matches upstream zstd would
/// emit (rare — requires `read32(ip0)` to coincidentally equal
/// `read32(base)`), but cross-block isolation under
/// `skip_matching_with_hint(None)` depends on the sentinel — the
/// `skip_matching_with_none_hint_skips_hash_population` test
/// exercises that contract. Lowering to 0 breaks the test; the
/// position-0 emit rate is too small to be worth that breakage.
const INITIAL_PREFIX_START_INDEX: u32 = 1;

/// Whether a frame's main table pays for short-cache tags. A tag rejects a
/// probe that lands on a slot another position holds, before its candidate is
/// selected and loaded; that saves work only as often as such a slot is hit,
/// so the gate is how full the frame leaves the table. The scan stores two
/// positions per `step_size` bytes, and a copy-mode dictionary fill at least
/// one per three dictionary bytes, so the fill is
/// `(2 * expected_input / step_size + dictionary_len / 3) >> hash_log`, and the
/// tags go on from [`FAST_TAG_MIN_FILL`]. Upstream zstd's no-dictionary Fast
/// table carries none (`zstd_fast.c`, `ZSTD_compressBlock_fast_noDict_generic`).
fn fast_slots_pay_for_tags(
    expected_input: usize,
    dictionary_len: usize,
    step_size: usize,
    hash_log: u32,
) -> bool {
    let (num, den) = FAST_TAG_MIN_FILL;
    // (2 * input / step + dict / 3) / slots >= num / den
    //   <=>  den * (6 * input + step * dict) >= 3 * num * step * slots,
    // in u128 so no factor overflows whatever the sizes.
    let step = step_size as u128;
    den * (6 * expected_input as u128 + step * dictionary_len as u128)
        >= 3 * num * step * (1u128 << hash_log)
}

/// Table fill, as `(numerator, denominator)`, from which Fast slots are tagged.
///
/// Measured on x86_64 (bare against tagged): a fill of 0.31 (10 KiB at levels
/// 1 and -7) and 1.25 (20 KiB at -7, 10 KiB at -1) ran 3-11% faster bare; 2.0
/// (32 KiB at -7) and up ran 7-16% faster tagged, and a 10 KiB frame at level 1
/// over a 110 KiB copy-mode dictionary, whose fill takes the table past it, ran
/// 4% faster tagged. Targets without a measurement of their own take this one.
#[cfg(not(target_arch = "x86"))]
const FAST_TAG_MIN_FILL: (u128, u128) = (3, 2);

/// Table fill, as `(numerator, denominator)`, from which Fast slots are tagged.
///
/// Measured on i686: at a fill of 1.25 (20 KiB at level -7, 10 KiB at -1) the
/// tagged table ran 2% faster, where x86_64 ran it 3-11% slower; with seven
/// general registers the candidate load a tag skips costs more.
#[cfg(target_arch = "x86")]
const FAST_TAG_MIN_FILL: (u128, u128) = (5, 4);

/// The history the Fast backend keeps for a `max_window_size` window before
/// it drains: two windows, cut at [`FAST_HISTORY_LIMIT`] so every position
/// stays a `u32`. Up to a 2^30 window that is the two windows; at 2^31 the
/// drain comes a block short of the position range. It is also what a bare
/// table keeps free above its epoch bias for the frame ahead. (Upstream holds
/// one window and a block in a ring and searches its two segments, so it
/// never moves the window; the drain here moves one window per window of
/// input.)
pub(crate) fn eviction_cap(max_window_size: usize) -> usize {
    // `max_window_size <= MAX_PRIMED_WINDOW_SIZE`: on a 64-bit target the
    // double is far inside `usize`, and on a 32-bit one that ceiling is half
    // the `u32` range less a block, so it fits there too.
    debug_assert!(max_window_size <= MAX_PRIMED_WINDOW_SIZE);
    (2 * max_window_size).min(FAST_HISTORY_LIMIT)
}

/// What a reset does with a hash table that continues the previous frame's
/// (a new table always starts empty).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TableCarry {
    /// Empty it: a copied dictionary is indexed into it next.
    Clear,
    /// A frame with no dictionary: advance the epoch bias past everything the
    /// previous frames stored, as upstream's index runs on through
    /// `ZSTD_window_clear` with the tables left as they are.
    Continue,
    /// The frame re-primes the same dictionary in attach mode: advance the
    /// epoch bias past everything the previous frames stored instead of a
    /// full-table memset (upstream zstd `ZSTD_continueCCtx`), provided the
    /// cached dict table is still primed; otherwise empty it.
    AdvanceEpoch,
    /// A primed snapshot of this geometry, its slots `tagged` or bare, is
    /// copied over the table right after the reset (the copy-mode dictionary
    /// restore), replacing its contents and bias wholesale: leave it. The
    /// restore only lands when the reset chooses the same slot format, so a
    /// reset that chooses the other one empties the table instead.
    OverwrittenByRestore { tagged: bool },
}

/// Upstream zstd-shape Fast-strategy matcher state.
///
/// State layout mirrors the upstream zstd's `ZSTD_compressBlock_fast_*` entry
/// frame:
///
/// - `history` holds the flat byte buffer that the kernel reads from.
///   Both already-matched prior-block bytes (the prefix) and the
///   current block live in this single contiguous buffer; the kernel's
///   `block_start` parameter separates the two.
/// - `prefix_start_index` is upstream zstd's `prefixStartIndex` — the lowest
///   position any match may reference. Pinned to
///   `INITIAL_PREFIX_START_INDEX` (= 1) at construction and after every
///   drain (drain re-indexes the retained tail; the `1` floor rejects
///   the hash table's all-zero empty-slot value from being read as a
///   valid match at position 0).
/// - `rep` carries the two-deep repcode state across blocks.
/// - `hash_table` is the upstream zstd's flat `u32` hash table, persistent
///   across blocks (cleared only on full `reset`).
/// - `staged_block` marks the most recently committed block, already at the
///   end of the window, until `start_matching` / a skip consumes it.
pub(crate) struct FastKernelMatcher {
    /// Concatenated input history: the window (prior blocks and the block
    /// being matched), followed by `uncommitted_len` bytes read in place that
    /// no block has claimed yet. In the context's workspace when a context
    /// drives the matcher.
    history: HistoryBuf,
    /// Bytes at the tail of `history` read by [`Self::fill_uncommitted`] but
    /// not yet claimed by a block: never part of the window.
    uncommitted_len: usize,
    /// Upstream zstd `prefixStartIndex` — earliest position any match may
    /// reference.
    prefix_start_index: u32,
    /// Upstream zstd `rep_offset1, rep_offset2`: the decoder's first two
    /// repeat offsets. Threaded into the kernel as the `rep` array and
    /// updated from the kernel's `FastBlockResult` after every block.
    rep: [u32; 2],
    /// Flat hash table indexed by upstream zstd `hash_ptr<MLS>`. Persistent
    /// across blocks; only `reset` (or a `(hash_log, mls)` parameter
    /// change) reallocates it.
    hash_table: FastHashTable,
    /// `1 << window_log`. Soft upper bound on `history.len()` — once
    /// the buffer grows past this point the prefix is dropped and
    /// `prefix_start_index` advances. `pub(crate)` because the
    /// driver's `prime_with_dictionary` path widens this to accommodate retained dictionary bytes,
    /// matching the legacy MatchGenerator pattern.
    pub(crate) max_window_size: usize,
    /// Decoder-side window size (in `log` bits). Reported to the
    /// frame header via the `Matcher::window_size` trait method.
    window_log: u8,
    /// Upstream zstd heuristic: prefer cmov match-found when
    /// `windowLog < 19` (`ZSTD_compressBlock_fast` line 449). Small-
    /// window encoders have less predictable in-range filtering, so
    /// the branchless variant beats the branchful one on those
    /// levels. Set during `reset` / `with_params` from `window_log`.
    /// Reachable in production via source-size hints (when the
    /// caller passes a small `source_size` to a streaming encoder,
    /// `adjust_params_for_source_size` clamps `window_log` below
    /// the upstream zstd default of 19, flipping `use_cmov` on).
    use_cmov: bool,
    /// The encoder's kernel tier has BMI2 ([`kernel_tier_has_bmi2`]), resolved
    /// once at construction: the plain scan then runs its BMI2 build.
    bmi2: bool,
    /// Initial step the kernel uses for the 4-cursor body's skip
    /// schedule. Upstream zstd `stepSize = targetLength + !(targetLength) +
    /// 1` (min 2). Negative-level frames set this to 2..8 to
    /// recreate upstream zstd's acceleration gradient; Level(1) and other
    /// Fast levels keep step_size=2.
    step_size: usize,
    /// Length of the block [`Self::commit_block`] claimed, until
    /// `start_matching` / a skip consumes it. `None` between frames and after
    /// the block is processed. The driver commits at most one block per
    /// match / skip call.
    staged_block: Option<usize>,
    /// Absolute history position where the most recently committed block
    /// starts, so [`Self::last_committed_space`] can return its bytes for
    /// raw-block emission before and after it is matched.
    last_block_start: usize,
    /// One-shot borrowed match window: `(ptr, len)` into a caller-owned
    /// input buffer that holds the entire frame. When `Some`, all window
    /// *reads* ([`Self::history_bytes`] and the kernel match-slice) view
    /// this range instead of the owned `history` buffer, so the matcher
    /// never copies the input into `history`. `None` selects the owned
    /// streaming path (the default; the borrowed path is opt-in via
    /// [`Self::set_borrowed_window`]).
    ///
    /// A raw pointer (not a borrow) is required because this matcher is
    /// a persistent field of the driver / frame compressor; a borrowed
    /// lifetime would tie those structs to the input buffer. SAFETY
    /// contract (enforced by the caller, see `set_borrowed_window`): the
    /// pointed-to buffer must stay live and unmodified for as long as
    /// the window is set, and the window must be cleared before the
    /// buffer is dropped or the matcher is reused for another frame.
    borrowed: Option<(*const u8, usize)>,
    /// Absolute `[start, end)` range of the block most recently scanned
    /// by [`Self::start_matching_borrowed`], in the borrowed window's
    /// coordinate space. `Some` only while a borrowed window is active
    /// and at least one borrowed block has been scanned; lets
    /// [`Self::last_committed_space`] return that block's bytes
    /// (`borrowed[start..end]`, zero-copy) for the emit path — the
    /// borrowed analogue of `last_block_start` on the owned path.
    last_borrowed_block: Option<(usize, usize)>,
    /// Immutable dictionary hash table (upstream zstd `dictMatchState` Fast path) plus
    /// its CDict cache lifecycle, via the shared [`DictAttach`] level-1
    /// scaffolding. The table is built once during `prime_with_dictionary` over
    /// the dictionary region at the front of `history` (positions
    /// `[1, region_len)`), using the same `(hash_log, mls)` as
    /// [`Self::hash_table`] so a single hash keys both. Attached
    /// (`is_attached()`) activates the dual-probe
    /// [`super::fast_kernel::kernel::compress_block_fast_dict`] kernel;
    /// invalidated on any history eviction (absolute dict positions
    /// would otherwise go stale) so the no-dict kernel takes over —
    /// correctness-safe, only the dict ratio benefit is lost when the input is
    /// large enough to slide the dictionary out of the window. `region_len()`
    /// is the dict/input boundary (`dict_end`).
    dict: DictAttach<FastHashTable>,
    /// High-water mark of any position storable into [`Self::hash_table`]
    /// since the last table clear / epoch advance: the largest history
    /// committed length seen by `take_staged_block` and the largest
    /// borrowed `block_end` scanned. `reset` feeds it to
    /// [`FastHashTable::advance_epoch`] as the span that makes every
    /// previously-stored entry stale, then rearms it at 0.
    table_pos_high_water: usize,
    /// Set by [`Self::reset`] when it re-borrowed a resident attach-mode
    /// dictionary (kept the dict bytes at the front of history + the cached
    /// dict table in place instead of clearing + re-committing them). Signals
    /// the frame compressor to SKIP `prime_with_dictionary` this frame.
    dict_resident: bool,
    /// The attached dictionary table's `hashLog` (the CDict's cParams,
    /// `ZSTD_createCDict`), set by the driver before a dictionary frame's
    /// reset; `None` derives it from the main table's width.
    dict_table_hash_log: Option<u32>,
    /// Upstream zstd `ms->loadedDictEnd` for the COPY-mode dict path (inputs
    /// over the Fast attach cutoff): the history position one past the last
    /// dictionary byte committed at the front of `history`. The copy path
    /// primes the dict into the live hash table as window prefix; this records
    /// the dict/input boundary so `start_matching` can floor the block prefix
    /// at the dict start (upstream zstd `ZSTD_getLowestPrefixIndex` with
    /// `isDictionary`), keeping the whole dict reachable while it is still
    /// within `maxDist` of the block end. `0` when no copy-mode dict is
    /// resident (attach mode tracks its own boundary via `dict.region_len()`,
    /// and a plain frame has none). Cleared on reset / eviction (the dict has
    /// slid out of the window, so the windowed floor takes over).
    loaded_dict_end: usize,
    /// Where the copy-mode dictionary fill resumes its stride, carried across
    /// the slices one dictionary is committed in so the phase stays continuous.
    /// See [`Self::prime_hash_table_for_dict_copy`]. Reset with the table.
    dict_copy_fill_next: usize,
    /// While a dictionary is primed: how far into it the tables start
    /// indexing, `0` for all of it (see [`Self::set_dictionary_index_floor`]).
    dict_index_floor: usize,
}

impl Clone for FastKernelMatcher {
    fn clone(&self) -> Self {
        Self {
            history: self.history.clone(),
            uncommitted_len: self.uncommitted_len,
            prefix_start_index: self.prefix_start_index,
            rep: self.rep,
            hash_table: self.hash_table.clone(),
            max_window_size: self.max_window_size,
            window_log: self.window_log,
            use_cmov: self.use_cmov,
            bmi2: self.bmi2,
            step_size: self.step_size,
            staged_block: self.staged_block,
            last_block_start: self.last_block_start,
            borrowed: self.borrowed,
            last_borrowed_block: self.last_borrowed_block,
            dict: self.dict.clone(),
            table_pos_high_water: self.table_pos_high_water,
            dict_resident: self.dict_resident,
            dict_table_hash_log: self.dict_table_hash_log,
            loaded_dict_end: self.loaded_dict_end,
            dict_copy_fill_next: self.dict_copy_fill_next,
            dict_index_floor: self.dict_index_floor,
        }
    }

    // The per-frame dictionary snapshot restore `clone_from`s this whole
    // matcher; reusing the retained `history` / hash-table / dict-table
    // buffers turns that restore into pure copies (no allocations), which
    // is what the upstream zstd's CDict table-copy regime pays.
    fn clone_from(&mut self, source: &Self) {
        self.history.clone_from(&source.history);
        self.uncommitted_len = source.uncommitted_len;
        self.prefix_start_index = source.prefix_start_index;
        self.rep = source.rep;
        self.hash_table.clone_from(&source.hash_table);
        self.max_window_size = source.max_window_size;
        self.window_log = source.window_log;
        self.use_cmov = source.use_cmov;
        self.bmi2 = source.bmi2;
        self.step_size = source.step_size;
        self.staged_block = source.staged_block;
        self.last_block_start = source.last_block_start;
        self.borrowed = source.borrowed;
        self.last_borrowed_block = source.last_borrowed_block;
        self.dict.clone_from(&source.dict);
        self.table_pos_high_water = source.table_pos_high_water;
        self.dict_resident = source.dict_resident;
        self.loaded_dict_end = source.loaded_dict_end;
        self.dict_copy_fill_next = source.dict_copy_fill_next;
        self.dict_index_floor = source.dict_index_floor;
    }
}

impl FastKernelMatcher {
    /// Test-only zero-arg constructor that bakes in the upstream zstd's
    /// level-1 defaults. Production code goes through
    /// [`Self::with_params`] directly from the driver, threading the
    /// resolved LevelParams `window_log` (and the upstream zstd `hash_log =
    /// 14`, `mls = 7` constants) explicitly — no defaults applied.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_params(
            FAST_LEVEL_1_WINDOW_LOG,
            FAST_LEVEL_1_HASH_LOG,
            FAST_LEVEL_1_MLS,
            2,
        )
    }

    /// Current per-frame `step_size` (set at construction / reset).
    /// Test-only crate helper for verifying driver wiring.
    #[cfg(test)]
    pub(crate) fn step_size(&self) -> usize {
        self.step_size
    }

    /// Hash table `hash_log` (delegates to the inner table). Test-only
    /// crate helper for verifying driver wiring.
    #[cfg(test)]
    pub(crate) fn hash_log(&self) -> u32 {
        self.hash_table.hash_log()
    }

    /// Raw content of main-table slot `hash`. Test-only crate helper for
    /// verifying what a driver reset carries over.
    #[cfg(test)]
    pub(crate) fn table_slot(&self, hash: u32) -> u32 {
        assert!(hash < 1 << self.hash_table.hash_log());
        // SAFETY: `hash` is below the table's `1 << hash_log` entries.
        unsafe { self.hash_table.get(hash) }
    }

    /// Store `value` in main-table slot `hash`. Test-only crate helper.
    #[cfg(test)]
    pub(crate) fn set_table_slot(&mut self, hash: u32, value: u32) {
        assert!(hash < 1 << self.hash_table.hash_log());
        // SAFETY: `hash` is below the table's `1 << hash_log` entries.
        unsafe { self.hash_table.put(hash, value) }
    }

    /// Whether a dictionary table is attached (drives the dual-probe dispatch:
    /// the borrowed scan must consult the dict when set). Mirrors the owned
    /// path's `self.dict.is_attached()` gate.
    pub(crate) fn dict_is_attached(&self) -> bool {
        self.dict.is_attached()
    }

    /// Cheap dict-relevance probe for the raw-fast-path. A high-entropy-LOOKING
    /// block can still compress against an EXTERNAL dictionary: the block's own
    /// content gives no hint (no internal repeat), so only probing the dict
    /// table reveals it. Sample ~32 evenly-spread positions of `block`, hash
    /// each into the attached dict table, and return `true` on the first 4-byte
    /// dict match. The raw-fast-path uses this to keep a dict-matchable block off
    /// the scan-skip (which would ignore the dictionary). Returns `false` when no
    /// dict is attached or `block` is too short to hash — the no-dict path never
    /// calls this, so its incompressibility verdict is unaffected.
    pub(crate) fn block_samples_match_dict(&self, block: &[u8]) -> bool {
        use super::fast_kernel::kernel::dict_lookup;
        const HASH_READ_SIZE: usize = 8;
        if block.len() < HASH_READ_SIZE {
            return false;
        }
        if !self.dict.is_attached() {
            // A dictionary above the attach cutoff is COPIED into live history
            // instead, leaving no dict table to probe. Its content can still
            // supply a block-sized match, so the honest answer is that it
            // might: say so, and the block stays on the scan rather than going
            // out raw unsearched. With no dictionary at all there is nothing
            // to match against and nothing to report.
            return self.loaded_dict_end > 0;
        }
        let Some(dict_tab) = self.dict.table() else {
            return false;
        };
        let dict_end = self.dict.region_len();
        if dict_end > self.committed_len() || dict_end < HASH_READ_SIZE {
            return false;
        }
        let dict_bytes = &self.history[..dict_end];
        let dhl = dict_tab.hash_log();
        let dict_slots = dict_tab.dict_slots();
        let mls = self.hash_table.mls();
        let last = block.len() - HASH_READ_SIZE;
        // ~32 evenly-spread probes (every position for tiny blocks); a dict that
        // covers any sampled record trips on the first hit.
        let step = (block.len() / 32).max(1);
        let base = block.as_ptr();
        let mut pos = 0;
        while pos <= last {
            // SAFETY: pos <= block.len() - 8 ⇒ `base.add(pos)` has ≥ 8 readable
            // bytes, the context `dict_lookup`/`hash_ptr_raw` require.
            let dpos = unsafe {
                match mls {
                    4 => dict_lookup::<4>(dict_slots, base.add(pos), dhl),
                    5 => dict_lookup::<5>(dict_slots, base.add(pos), dhl),
                    6 => dict_lookup::<6>(dict_slots, base.add(pos), dhl),
                    7 => dict_lookup::<7>(dict_slots, base.add(pos), dhl),
                    _ => dict_lookup::<8>(dict_slots, base.add(pos), dhl),
                }
            } as usize;
            // `dpos >= 1` rejects the empty sentinel; verify a real 4-byte match
            // before declaring the dict relevant, and EXTEND it: only a match
            // long enough to be worth committing signals a dict that helps. A
            // short (4-byte) coincidental hit — common when the dict was trained
            // on data statistically like this block, yet contributes no net
            // compression — must NOT force a scan, or an incompressible block
            // with a self-trained dict pays a full wasted scan instead of the
            // fast raw path. `USEFUL_DICT_MATCH` mirrors the magnitude at which a
            // dict match starts paying for its (far) offset coding.
            const USEFUL_DICT_MATCH: usize = 16;
            if dpos >= 1
                && dpos + 4 <= dict_end
                && block[pos..pos + 4] == dict_bytes[dpos..dpos + 4]
            {
                let cap = (block.len() - pos).min(dict_end - dpos);
                let mut len = 4;
                while len < cap && block[pos + len] == dict_bytes[dpos + len] {
                    len += 1;
                }
                if len >= USEFUL_DICT_MATCH {
                    return true;
                }
            }
            pos += step;
        }
        false
    }

    /// Hash table `mls` (delegates to the inner table). Test-only
    /// crate helper for verifying driver wiring.
    #[cfg(test)]
    pub(crate) fn mls(&self) -> u32 {
        self.hash_table.mls()
    }

    /// Construct with the hash table allocated up front at `hash_log`, for a
    /// matcher driven on its own. Test-only: the driver builds the matcher
    /// deferred and lays the table out in the context workspace.
    #[cfg(test)]
    pub(crate) fn with_params(window_log: u8, hash_log: u32, mls: u32, step_size: usize) -> Self {
        Self::with_params_table(
            window_log,
            hash_log,
            mls,
            step_size,
            FastHashTable::new(hash_log, mls),
        )
    }

    /// Construct with the hash table deferred to the first [`Self::reset`],
    /// which lays it out in the workspace at the frame's resolved width. Used
    /// by `MatchGeneratorDriver`, which builds the matcher before any source
    /// size is known.
    ///
    /// Inlined, as is [`Self::with_params_table`], so the driver writes the
    /// matcher straight into its storage: out of line it is returned through
    /// a temporary and copied in.
    #[inline(always)]
    pub(crate) fn with_params_deferred(
        window_log: u8,
        hash_log: u32,
        mls: u32,
        step_size: usize,
    ) -> Self {
        Self::with_params_table(
            window_log,
            hash_log,
            mls,
            step_size,
            FastHashTable::new_deferred(hash_log, mls),
        )
    }

    #[inline(always)]
    fn with_params_table(
        window_log: u8,
        // Redundant here (`hash_table` is already built at this shape), kept in
        // the signature to mirror `with_params`'s call shape at both sites.
        _hash_log: u32,
        _mls: u32,
        step_size: usize,
        hash_table: FastHashTable,
    ) -> Self {
        assert!(
            step_size >= 2,
            "FastKernelMatcher requires step_size >= 2 (got {step_size})"
        );
        // Kernel indices are `u32`: `commit_block` drains the history at
        // `eviction_cap`, which holds every position of the widest window
        // (upstream `ZSTD_WINDOWLOG_MAX`) inside that range.
        assert!(
            u32::from(window_log) <= crate::common::MAX_WINDOW_LOG,
            "FastKernelMatcher requires window_log <= {} (got {window_log})",
            crate::common::MAX_WINDOW_LOG,
        );
        // M8: history starts empty (HISTORY_DRAIN_BASE = 0).
        // Sentinel-0 protection comes from prefix_start_index =
        // INITIAL_PREFIX_START_INDEX = 1, which filters hash table
        // lookups returning the empty-slot value 0.
        let mut history = HistoryBuf::new();
        history.resize(HISTORY_DRAIN_BASE, 0);
        Self {
            last_block_start: HISTORY_DRAIN_BASE,
            history,
            uncommitted_len: 0,
            // Filter `match_idx >= prefix_start_index` rejects the
            // hash table's empty-slot value 0. Eviction in
            // `commit_block` rebases the retained tail and resets
            // prefix_start_index back to 1.
            prefix_start_index: INITIAL_PREFIX_START_INDEX,
            rep: FAST_INITIAL_REP,
            hash_table,
            max_window_size: 1usize << window_log,
            window_log,
            use_cmov: window_log < 19,
            bmi2: kernel_tier_has_bmi2(),
            step_size,
            staged_block: None,
            borrowed: None,
            last_borrowed_block: None,
            dict: DictAttach::new(),
            table_pos_high_water: 0,
            dict_resident: false,
            dict_table_hash_log: None,
            loaded_dict_end: 0,
            dict_copy_fill_next: 0,
            dict_index_floor: 0,
        }
    }

    /// Reset for the next frame.
    ///
    /// Drops all history, clears the repcode and offset stacks, and lays the
    /// hash table out in `workspace` at `(hash_log, mls)`. A table that
    /// continues the previous frame's is then handled as `carry` says; a new
    /// one starts empty. The window_log update redirects the soft-eviction
    /// bound and the decoder-side reported window. `expected_input` is the
    /// input the frame can write into its table (its size when known), and
    /// `dictionary_len` the dictionary priming will put in front of it.
    // Each argument is an independent axis of the frame, resolved by the driver
    // from different sources (level, source size, dictionary state, workspace).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reset(
        &mut self,
        window_log: u8,
        hash_log: u32,
        mls: u32,
        step_size: usize,
        expected_input: usize,
        dictionary_len: usize,
        carry: TableCarry,
        workspace: &mut crate::encoding::workspace::Workspace,
    ) {
        assert!(
            step_size >= 2,
            "FastKernelMatcher requires step_size >= 2 (got {step_size})"
        );
        // Same window_log cap as `with_params`.
        assert!(
            u32::from(window_log) <= crate::common::MAX_WINDOW_LOG,
            "FastKernelMatcher requires window_log <= {} (got {window_log})",
            crate::common::MAX_WINDOW_LOG,
        );
        // Bytes an abandoned frame read but never claimed are not part of the
        // next frame; drop them before anything measures the history.
        self.history.truncate(self.committed_len());
        self.uncommitted_len = 0;
        self.staged_block = None;
        // Re-borrow detection: set to the resident dict region when the
        // epoch-reuse branch below keeps the dict bytes in place (see there).
        let mut reborrow_region: Option<usize> = None;
        // Tagged slots when the scan fills the table enough for tags to pay
        // (see `fast_slots_pay_for_tags`), unless the frame attaches a
        // dictionary (its epoch bias needs the position range the tag takes)
        // or its history could reach past what a tagged slot holds. That
        // history is the window widened by the dictionary exactly as priming
        // widens it, so priming never has to change the format recorded here.
        //
        // The format is not free of output: with `mls` above 4 a tag rejects a
        // candidate whose first four bytes match but whose later hashed bytes
        // do not, which a bare slot accepts as a four-byte match. Bare slots
        // take exactly upstream zstd's decisions (its no-dictionary table has
        // no tags), so a frame this gate leaves bare encodes as upstream does.
        // Measured on 1 MiB inputs at levels -7..2 (z000033, source text, logs,
        // records sharing a four-byte prefix, random, z000033 over 1.25 and
        // 110 KiB copy-mode dictionaries): bare and tagged sizes stay within
        // 0.2% of each other, except the shared-prefix records at level 1,
        // where bare output is 1.1% smaller.
        let primed_window = (1usize << window_log)
            .checked_add(dictionary_len)
            .map_or(MAX_PRIMED_WINDOW_SIZE, |window| {
                window.min(MAX_PRIMED_WINDOW_SIZE)
            });
        // Only under the cmov probe (`window_log < 19`, upstream zstd's
        // `useCmov`). The branch probe keeps the data base, the hash shift and
        // the table base in registers bare; the tag's extra live values push
        // them to the stack, so a tagged branch probe ran about 13 more
        // instructions per position (46 against 33) at the same probe count,
        // and 4-10% slower on z000033 from 512 KiB at levels 1, -1 and -7
        // (upstream zstd runs this probe bare too: the distance to it there is
        // the same with or without tags, so it is not this choice's). The
        // cmov probe is register-bound bare as well, and there the tag's halved
        // D1 misses pay: 4-17% faster tagged from 32 to 256 KiB. A copy-mode
        // dictionary counts toward the fill at any length: on 10 KiB frames at
        // level 1 with a 1.25 KiB dictionary the bare scan took five times the
        // branch misses and 9% more time, and from 16 to 110 KiB the two tied.
        let tagged = window_log < 19
            && fast_slots_pay_for_tags(expected_input, dictionary_len, step_size, hash_log)
            && carry != TableCarry::AdvanceEpoch
            && hash_log + TAG_BITS <= 32
            && tagged_positions_fit(primed_window);
        if !self.hash_table.bind(workspace, hash_log, mls, tagged) {
            // A new table: the first frame, a new shape, or a workspace that
            // moved. It starts empty, so there is nothing to clear, and the
            // cached dict table goes with it: its absolute positions index a
            // table this one no longer continues.
            self.dict.invalidate();
        } else if carry == (TableCarry::OverwrittenByRestore { tagged }) {
            // Leave the table untouched: the snapshot restore copies the
            // primed contents (and bias) over it immediately after.
        } else if carry == TableCarry::AdvanceEpoch && self.dict.is_primed() {
            // Dict-attach frame over the same primed dictionary: advance
            // the epoch bias past every position the previous frames could
            // have stored instead of memsetting the whole table (upstream zstd
            // `ZSTD_continueCCtx`). The dual-probe dict kernel reads the
            // main table only through `FastHashTable::get`, which maps
            // pre-advance entries to the empty sentinel. The cached dict
            // table is untouched (its own instance, bias 0): the dictionary
            // lands at the same absolute history positions every frame, so
            // its hashes stay valid and the per-frame re-hash is skipped
            // (CDict-equivalent).
            let span = u32::try_from(self.table_pos_high_water).unwrap_or(u32::MAX);
            self.hash_table
                .advance_epoch(span, eviction_cap(primed_window));
            // Re-borrow: the dictionary bytes from the previous frame are still
            // resident at the front of history (`[0, region)`), so keep them in
            // place instead of clearing + re-committing — the per-frame dict
            // memmove was the dominant Fast-dict cost (~39% on a profiled small
            // frame). The cached dict table already covers them; the frame
            // compressor skips `prime_with_dictionary`. Gated on the dict still
            // being fully resident (no eviction drained it off the front).
            let region = self.dict.region_len();
            if region > 0 && self.history.len() >= region {
                reborrow_region = Some(region);
            }
        } else if carry == TableCarry::Continue {
            // What the frame can store: its window's history when owned, which
            // `set_borrowed_window` checks again against a longer slice.
            let headroom = if tagged {
                // `primed_window <= MAX_PRIMED_WINDOW_SIZE`, which is
                // `(u32::MAX - MAX_BLOCK_SIZE) / 2`, so this stays within `u32`
                // and so within `usize` on every target.
                debug_assert!(primed_window <= MAX_PRIMED_WINDOW_SIZE);
                2 * primed_window + crate::common::MAX_BLOCK_SIZE as usize
            } else {
                eviction_cap(primed_window)
            };
            let span = u32::try_from(self.table_pos_high_water).unwrap_or(u32::MAX);
            self.hash_table.advance_epoch(span, headroom);
        } else {
            // Same shape — keep the allocation, zero the entries via
            // `memset`. A primed dict table is retained (see the epoch branch
            // above for why that is sound); a copy-mode frame drops it when
            // it primes, which is the only case that must not keep it.
            self.hash_table.clear();
        }
        self.table_pos_high_water = 0;
        // No copy-mode dict is resident across a reset: attach mode re-borrows
        // its separate dict table (handled above), and the copy path re-primes
        // (and re-records `loaded_dict_end`) during this frame's dict prime.
        self.loaded_dict_end = 0;
        // The copy-mode fill starts over with the frame: its stride is anchored
        // at the dictionary's first byte in the new history.
        self.dict_copy_fill_next = 0;
        if let Some(region) = reborrow_region {
            // Keep `[0, region)` (the resident dict); drop the previous input.
            self.history.truncate(region);
            self.dict_resident = true;
        } else {
            // M8: history starts empty (HISTORY_DRAIN_BASE = 0).
            self.history.clear();
            self.history.resize(HISTORY_DRAIN_BASE, 0);
            self.dict_resident = false;
        }
        // Sentinel-0 protection via prefix_start_index >= 1 filter
        // — see `with_params` for the full rationale. Unchanged for re-borrow:
        // the dict sits at `[0, region)`, position 0 is the sentinel, so the
        // dict's `[1, region)` stay reachable to the kernel and the decoder.
        self.prefix_start_index = INITIAL_PREFIX_START_INDEX;
        self.rep = FAST_INITIAL_REP;
        self.window_log = window_log;
        self.use_cmov = window_log < 19;
        self.step_size = step_size;
        self.max_window_size = 1usize << window_log;
        if let Some(region) = reborrow_region {
            // Bump the eviction window by the dict size (exactly as
            // `prime_with_dictionary`, clamped to MAX_PRIMED_WINDOW_SIZE) so the
            // resident dict + the next input both stay in the window. Base is
            // `1 << window_log`, at most the widest window, which
            // MAX_PRIMED_WINDOW_SIZE holds by a compile-time assertion, so the
            // headroom cannot underflow and the sum cannot overflow.
            let headroom = crate::encoding::match_table::storage::MAX_PRIMED_WINDOW_SIZE
                - self.max_window_size;
            self.max_window_size += region.min(headroom);
        }
        // Input starts after the resident dict on a re-borrow frame; otherwise
        // at the drain base. (The first commit re-derives this, but keep it
        // consistent for any earlier reads.)
        self.last_block_start = reborrow_region.unwrap_or(HISTORY_DRAIN_BASE);
        // Drop any borrowed window: the next frame's input buffer is a
        // different allocation, so a stale (ptr, len) would dangle.
        self.borrowed = None;
        self.last_borrowed_block = None;
    }

    /// Reported decoder-side window size (bytes) — test-only.
    ///
    /// Equals `1 << window_log`. Production reads
    /// `reported_window_size` on [`crate::encoding::match_generator::MatchGeneratorDriver`]
    /// directly (it sets the field at `reset` time from
    /// `LevelParams.window_log`); this helper exists so tests can
    /// assert the matcher's own internal record matches.
    #[cfg(test)]
    pub(crate) fn window_size(&self) -> u64 {
        1u64 << self.window_log
    }

    /// Heap bytes this matcher owns: the history buffer and hash table when
    /// they are not in a context's workspace, and any attached dictionary hash
    /// table.
    pub(crate) fn heap_size(&self) -> usize {
        self.history.owned_bytes()
            + self.hash_table.heap_size()
            + self.dict.table().map_or(0, |t| t.heap_size())
    }

    /// Length of the window: the history without the bytes read in place that
    /// no block has claimed yet.
    #[inline(always)]
    fn committed_len(&self) -> usize {
        self.history.len() - self.uncommitted_len
    }

    /// Flat byte view of the match window the kernel scans against.
    ///
    /// Single read accessor for the window storage so the storage
    /// representation (owned buffer or borrowed one-shot view) is
    /// resolved in one place. The owned `window_low` length math and the
    /// last-committed-block peek (`last_committed_space`) call this.
    /// Tail-literal emission is NOT a caller — it happens inside
    /// `run_fast_kernel_block` against the `history` slice handed to it.
    /// The kernel match-slice in `start_matching` does NOT call this — it
    /// inlines the identical owned/borrowed selection so the immutable
    /// window borrow stays a disjoint field projection alongside the
    /// `&mut self.hash_table` borrow (a `&self` accessor call would
    /// borrow all of `self` and collide). Owned-only mutation paths
    /// (append, drain, index slide) keep accessing the backing buffer
    /// directly.
    #[inline(always)]
    fn history_bytes(&self) -> &[u8] {
        match self.borrowed {
            // SAFETY: the (ptr, len) pair was registered via
            // `set_borrowed_window`, whose contract guarantees the
            // buffer stays live and unmodified until the window is
            // cleared (and the window is cleared on `reset` / before the
            // buffer drops). `len` is the exact length passed in, so the
            // reconstructed slice never exceeds the original allocation.
            Some((ptr, len)) => unsafe { core::slice::from_raw_parts(ptr, len) },
            None => &self.history[..self.committed_len()],
        }
    }

    /// Point the match window at a caller-owned input buffer instead of
    /// the owned `history` mirror, so the matcher reads the input in
    /// place without copying it block-by-block.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `buffer` stays live and is not
    /// moved or mutated for as long as the window is set, and that the
    /// window is cleared (via [`Self::clear_borrowed_window`] or
    /// [`Self::reset`]) before `buffer` is dropped or the matcher is
    /// reused for a different frame. The owned-buffer mutation paths
    /// (`fill_uncommitted`, `commit_block`, drain, prime) must not run while
    /// a borrowed window is active.
    pub(crate) unsafe fn set_borrowed_window(&mut self, buffer: &[u8]) {
        // A staged owned block would leave an owned block waiting for a scan
        // the borrowed window replaces, breaking the borrowed/owned
        // equivalence the emit path relies on. The borrowed one-shot caller
        // resets before registering, but this is an unsafe mode switch —
        // make the precondition explicit and loud.
        assert!(
            self.staged_block.is_none() && self.uncommitted_len == 0,
            "set_borrowed_window requires no staged owned block; reset before switching to a borrowed window",
        );
        // A live borrowed window at entry means a prior frame's window was never
        // cleared by a `reset()` — and since `clear_borrowed_window` no longer
        // memsets the table (it relies on the next reset to do so), the table
        // would still hold the prior scan's virtual `dict_end + input_off`
        // positions. The borrowed-dict kernel would then read those as current
        // offsets (`main_idx - dict_end` underflowing to a huge pointer). Catch
        // that missing-reset regression here rather than letting it silently
        // corrupt memory; the production caller always resets first.
        debug_assert!(
            self.borrowed.is_none(),
            "set_borrowed_window called without a preceding reset()/clear_borrowed_window",
        );
        // A borrowed scan stores absolute input positions, up to the whole
        // buffer, above the bias a carried table keeps. Past what a slot holds
        // the table starts over, and past what a tagged slot holds at all the
        // frame runs untagged.
        let tagged = self.hash_table.is_tagged();
        // The borrowed-dictionary scan carries its cursor up to
        // `SLOT_SCAN_OVERRUN` past the last position it stores; where `usize`
        // is 32 bits, that has to stay inside it too.
        let slot_limit = if tagged {
            TAGGED_POSITION_LIMIT as u64
        } else {
            u64::from(u32::MAX)
        }
        .min(usize::MAX as u64 - super::fast_kernel::kernel::SLOT_SCAN_OVERRUN as u64);
        // A dictionary sits in front of the input in the positions the scan
        // stores: a copied one (`loaded_dict_end`), or an attached one's
        // region, which the borrowed-dictionary scan adds to every input
        // position. A copied one is already in the table: the driver scans
        // such a frame in place only when the two together fit a tagged slot,
        // in a table that starts at bias 0, so this never clears it.
        let joined_len =
            buffer.len() as u64 + self.loaded_dict_end.max(self.dict.region_len()) as u64;
        debug_assert!(
            self.loaded_dict_end == 0
                || joined_len + u64::from(self.hash_table.bias()) <= slot_limit,
            "a copied dictionary's frame was handed over past the positions its table holds"
        );
        if joined_len + u64::from(self.hash_table.bias()) > slot_limit {
            self.hash_table.clear();
            if tagged && joined_len > TAGGED_POSITION_LIMIT as u64 {
                self.hash_table.untag_empty();
            }
        }
        if self.loaded_dict_end != 0 {
            // The input's first bytes after the dictionary, for the split scan
            // to read a candidate up to the seam in one load
            // (`SplitWindow`).
            debug_assert_eq!(self.history.len(), self.loaded_dict_end);
            self.history.truncate(self.loaded_dict_end);
            self.history.extend_from_slice(
                &buffer[..buffer.len().min(super::fast_kernel::kernel::SEAM_PAD)],
            );
        }
        self.borrowed = Some((buffer.as_ptr(), buffer.len()));
        self.last_borrowed_block = None;
        // Stale hash-table entries from a prior window are invalidated by the
        // `reset()` the caller (`run_borrowed_block_loop` via
        // `compress_oneshot_borrowed`) ALWAYS runs immediately before this
        // call — `reset` either memsets the table (no-dict / copy frames) or
        // epoch-advances the bias past every prior position (dict-attach
        // frames, upstream zstd `ZSTD_continueCCtx`). Re-clearing here would memset the
        // whole table a SECOND time per frame and, on the dict-attach path,
        // throw away the epoch advance the reset just performed (measured: the
        // redundant clear was ~12% of the borrowed-dict encode). The
        // mode-switch precondition (no staged owned block) is asserted above. Re-flooring `prefix_start_index` is a single store (not a
        // memset), so keep it for self-containment.
        self.prefix_start_index = INITIAL_PREFIX_START_INDEX;
    }

    /// Clear a borrowed window set by [`Self::set_borrowed_window`],
    /// returning the matcher to the owned `history` path.
    pub(crate) fn clear_borrowed_window(&mut self) {
        self.borrowed = None;
        self.last_borrowed_block = None;
        // Detach the window pointer only — do NOT memset the table. The hash
        // table still holds absolute positions into the now-detached borrowed
        // buffer, but every frame begins with `reset()` (which memsets the
        // table for no-dict / copy frames, or epoch-advances the bias for
        // dict-attach frames) BEFORE any subsequent scan reads it, so an
        // owned- or borrowed-path scan never observes the stale entries. The
        // prior unconditional `hash_table.clear()` here was a second
        // full-table memset per borrowed frame (this runs on the
        // `ClearBorrowedOnDrop` guard at every frame exit) on top of the next
        // frame's reset — measured at ~12% of the borrowed-dict encode — with
        // no correctness role the reset does not already cover. `start_matching`
        // (the owned path) additionally asserts `borrowed.is_none()`, which the
        // `self.borrowed = None` above satisfies. Re-floor the sentinel-0
        // baseline (a single store, not a memset).
        self.prefix_start_index = INITIAL_PREFIX_START_INDEX;
    }

    /// Read-only view of the most recently committed block — upstream zstd /
    /// legacy MatchGenerator's `window.last().data` equivalent: empty before
    /// the first commit, then the block's bytes at the end of the window,
    /// before and after it is matched (raw-block emission reads this).
    pub(crate) fn last_committed_space(&self) -> &[u8] {
        // Borrowed one-shot path: the just-scanned block lives at
        // `[start, end)` of the borrowed window, which `history_bytes()`
        // views in place — return it zero-copy for the emit path.
        if let Some((start, end)) = self.last_borrowed_block {
            return &self.history_bytes()[start..end];
        }
        &self.history_bytes()[self.last_block_start..]
    }

    /// Read the next input STRAIGHT into the tail of `history`: `fill` is
    /// handed the buffer with room reserved for `capacity` more bytes and
    /// returns `(appended, eof)`. The bytes are readable through
    /// [`Self::uncommitted`] but are not part of the window until
    /// [`Self::commit_block`] claims them; whatever a block leaves stays for
    /// the next.
    pub(crate) fn fill_uncommitted(
        &mut self,
        capacity: usize,
        fill: impl FnOnce(&mut HistoryBuf) -> (usize, bool),
    ) -> (usize, bool) {
        debug_assert!(
            self.borrowed.is_none(),
            "fill_uncommitted is the owned path; a borrowed window is active",
        );
        self.history.reserve(capacity);
        let before = self.history.len();
        let (appended, eof) = fill(&mut self.history);
        debug_assert_eq!(
            self.history.len(),
            before + appended,
            "fill_uncommitted: fill reported {appended} bytes but grew history by {}",
            self.history.len() - before,
        );
        self.uncommitted_len += appended;
        (appended, eof)
    }

    /// Bytes read but not yet claimed by a block.
    pub(crate) fn uncommitted(&self) -> &[u8] {
        &self.history[self.committed_len()..]
    }

    /// Read `input` in and commit it as one block, the way the driver does
    /// in two calls. Returns the window bytes the commit evicted.
    #[cfg(test)]
    pub(crate) fn commit_input(&mut self, input: impl AsRef<[u8]>) -> usize {
        let input = input.as_ref();
        self.fill_uncommitted(input.len(), |history| {
            history.extend_from_slice(input);
            (input.len(), false)
        });
        self.commit_block(input.len())
    }

    /// Claim the first `len` bytes of [`Self::uncommitted`] as the next
    /// block, for the next [`Self::start_matching`] / skip to process
    /// (upstream zstd's `ZSTD_window_update`). Returns the window bytes this
    /// evicted.
    ///
    /// The window budget is enforced here, at commit time, so the driver
    /// learns the eviction before the block is processed and can retire the
    /// dictionary budget, which shrinks `max_window_size` back to the frame's
    /// contracted window after dictionary priming inflated it. Without it the
    /// matcher could emit offsets past the window the frame header reports
    /// (format-correctness risk).
    pub(crate) fn commit_block(&mut self, len: usize) -> usize {
        assert!(
            self.staged_block.is_none(),
            "FastKernelMatcher: a block was committed while the previous one is \
             still waiting; the driver must run start_matching / a skip between commits",
        );
        // Hard assert, not debug: an over-long claim would wrap
        // `uncommitted_len` in release and surface far from the cause.
        assert!(
            len <= self.uncommitted_len,
            "commit_block: {len} exceeds the {} uncommitted bytes",
            self.uncommitted_len,
        );
        // Eager window eviction: drop the oldest window bytes NOW if this
        // block would push the history past `eviction_cap`. The drain moves
        // the uncommitted tail down with the window, so the block keeps its
        // place right after it.
        // Eviction operates on REAL data length. Post-M8 there is no dummy
        // prefix at the head of `history`, so `real_len` is just the window
        // length minus the `HISTORY_DRAIN_BASE` sentinel-slot offset.
        let real_len = self.committed_len().saturating_sub(HISTORY_DRAIN_BASE);
        // `max_window_size` starts at `1 << window_log` and dictionary priming
        // widens it, always capped at `MAX_PRIMED_WINDOW_SIZE`, so the cap
        // holds a full window and a block and stays inside the `u32` position
        // range. (The `saturating_sub` above stays: it is a real floor at the
        // sentinel slot.)
        let cap = eviction_cap(self.max_window_size);
        // Hard precondition: caller must split blocks into pieces no
        // larger than the cap. Without this, the eviction math below can't
        // keep post-append history under the advertised cap (retain_real
        // saturates to 0 but the full block still appends, violating the
        // invariant).
        assert!(
            len <= cap,
            "FastKernelMatcher requires block_size <= the eviction cap \
             (block={len}, cap={cap})",
        );
        // Subtraction, not `real_len + len > cap`: the assert above
        // guarantees `len <= cap`, so `cap - len` cannot underflow. With a
        // primed `cap` approaching `u32::MAX - MAX_BLOCK_SIZE`, both
        // `real_len` and `len` can each be large enough that the addition
        // would overflow usize on 32-bit targets before the comparison.
        let mut evicted = 0;
        if real_len > cap - len {
            // Compute how many real bytes to KEEP, then drop the delta:
            // retained = (cap - len) clamped to [0, max_window_size], so the
            // history after the append stays within the cap even for a block
            // larger than the window. When the incoming block alone exceeds
            // the cap, retained = 0 (no historical context kept, but the cap
            // is still as close as we can get without truncating the caller's
            // block).
            let retain_real = cap.saturating_sub(len).min(self.max_window_size);
            let drop_n = real_len.saturating_sub(retain_real);
            if drop_n > 0 {
                self.drain_real_prefix(drop_n);
                evicted = drop_n;
            }
        }

        self.uncommitted_len -= len;
        self.last_block_start = self.committed_len() - len;
        self.staged_block = Some(len);
        evicted
    }

    /// Drop the OLDEST `drop_n` real bytes from history and rebase
    /// the retained tail to start at position 0 (M8 layout: no
    /// dummy region). Used by both the eager commit-time eviction
    /// in [`Self::commit_block`] and the dictionary-budget retire
    /// loop's [`Self::trim_to_window`].
    ///
    /// Side effects:
    ///
    /// 1. Drain `history[0..drop_n)`.
    /// 2. Reset `prefix_start_index` to `INITIAL_PREFIX_START_INDEX = 1`
    ///    — drain re-indexes the retained tail; the sentinel-0
    ///    filter restores via this fixed baseline.
    /// 3. Slide the hash table's stored positions down by `drop_n`
    ///    ([`FastHashTable::reduce_indices`], upstream `ZSTD_reduceIndex`)
    ///    so they keep naming the same bytes, with anything that named
    ///    the dropped prefix falling to the empty sentinel.
    /// 4. `saturating_sub` `last_block_start` by `drop_n`.
    ///
    /// Step 3 replaced a clear plus a dense rehash of the whole retained
    /// tail, which was a pass over every byte the window kept — at level 1
    /// on an 8 MiB input the rehash alone was a fifth of the encode, for a
    /// window that slides every `max_window_size` bytes. Sliding the indices
    /// is a pass over the table instead, and it is also the more faithful
    /// state: the rehash indexed every position, including the ones the
    /// matcher's step had skipped and never stored, so the table came out of
    /// a slide holding more than it held going in.
    ///
    /// The two costs scale differently — the slide with the table's entries,
    /// the rehash with the window's bytes — so the choice between them matters
    /// exactly when the table is much larger than the window it indexes.
    ///
    /// Without a dictionary that cannot happen: `hash_log` is bounded by
    /// `window_log + 1` (upstream `ZSTD_adjustCParams_internal`), two entries
    /// per window byte, and the slide measured identical to a rehash over
    /// `windowLog` 10 to 16 with `hashLog` pinned at 20
    /// (`examples/slide_oversized_table.rs`).
    ///
    /// WITH a dictionary it can, and does. The same bound is
    /// `dictAndWindowLog + 1`, which counts the dictionary's content, so a
    /// small window under a large dictionary is sized for the dictionary: an
    /// 18 KiB dictionary under a 1 KiB window resolves `hash_log` 16, a table
    /// of 64 entries per byte the window holds. Measured over a 4 MiB source,
    /// that frame costs 832M cycles against 178M for the same frame without the
    /// dictionary — the window slides every kilobyte and each slide walks the
    /// whole table. Whether a rehash would be cheaper on that shape is NOT
    /// settled here: only the slide arm has been measured, and the rehash arm
    /// is what the comparison still needs.
    fn drain_real_prefix(&mut self, drop_n: usize) {
        const {
            assert!(
                HISTORY_DRAIN_BASE == 0,
                "the drain takes the history's front"
            )
        };
        self.history.drain_front(drop_n);
        self.prefix_start_index = INITIAL_PREFIX_START_INDEX;
        // Any drain rebases the retained tail to position 0, invalidating
        // the immutable dict table's absolute positions (and likely
        // sliding the dictionary out of the live window entirely). Drop it
        // so subsequent blocks fall back to the no-dict kernel — the only
        // cost is the dict ratio benefit on inputs large enough to evict
        // the dictionary, which is exactly when the dict is no longer
        // reachable anyway.
        self.dict.invalidate();
        // Same reasoning for the COPY-mode dict boundary: the rebased tail
        // moves the dict positions, and the drain only fires when history
        // outgrew the window, i.e. the dict has slid out. Clear it so the
        // prefix floor reverts to the windowed value (upstream zstd
        // `ZSTD_window_enforceMaxDist` zeroing `loadedDictEnd`).
        self.loaded_dict_end = 0;
        // `drop_n` is a length inside `history`, which `eviction_cap` keeps
        // inside the `u32` range.
        self.hash_table.reduce_indices(drop_n as u32);
        self.last_block_start = self.last_block_start.saturating_sub(drop_n);
    }

    /// Take the block [`Self::commit_block`] staged for processing. Returns
    /// the absolute position it starts at (upstream zstd's
    /// `currentBlockStart`, what the kernel receives as `block_start`).
    ///
    /// The block is already in place at the end of the window, and the
    /// window was already trimmed for it at commit: when the retained bytes
    /// would exceed [`eviction_cap`], the oldest are dropped back down to a
    /// `max_window_size` tail and the hash table's stored positions slide
    /// down by the same amount ([`Self::drain_real_prefix`], upstream zstd
    /// `ZSTD_reduceIndex`). One eviction every `eviction_cap - max_window_size`
    /// of input: amortised constant.
    fn take_staged_block(&mut self) -> usize {
        let len = self
            .staged_block
            .take()
            .expect("a block is processed only after commit_block staged it");
        let window_end = self.committed_len();
        // Track the largest position any kernel scan over this history
        // could store into the hash table (consumed by `reset`'s epoch
        // advance).
        self.table_pos_high_water = self.table_pos_high_water.max(window_end);
        window_end - len
    }

    /// Capacity of the buffer blocks are appended into, which the context
    /// lays out for the whole frame.
    #[cfg(test)]
    pub(crate) fn history_capacity(&self) -> usize {
        self.history.capacity()
    }

    /// Process the pending block with the upstream zstd-shape kernel,
    /// storing its sequences in `sink` and then the block's trailing
    /// literals, if any remained after the last match.
    ///
    /// The MLS const-generic is dispatched at runtime against the
    /// hash table's `mls` (4..=8). Each arm monomorphises a separate
    /// `compress_block_fast<MLS>` body so the inner-loop hash formula
    /// and shift widths compile to constants per supported mls. The
    /// `_ =>` arm is unreachable because `validate_params` in
    /// [`FastHashTable::new`] rejects mls outside 4..=8 at
    /// construction.
    pub(crate) fn start_matching(&mut self, sink: &mut impl FastSink) {
        // Owned scan path. A borrowed one-shot window (set via
        // `set_borrowed_window`) is mutually exclusive with this path:
        // a committed block lives in `self.history` and `block_start`
        // indexes that owned buffer, so matching against a
        // borrowed window here would index it with an owned-history
        // offset, and the kernel would read `self.history` at hash-table
        // indices that were populated against the (possibly larger)
        // borrowed window — out-of-bounds / UB. Always-on (not
        // debug_assert): the guard must hold in release / `cargo test
        // --release` too, since the failure mode is memory-unsafe, not
        // merely wrong output. The borrowed window is scanned by
        // `start_matching_borrowed` instead.
        assert!(
            self.borrowed.is_none(),
            "start_matching is the owned path; clear the borrowed window first (use start_matching_borrowed)",
        );
        let block_start = self.take_staged_block();
        // Compute the EFFECTIVE prefix floor for this scan against
        // the ADVERTISED frame window (`1 << window_log`), NOT
        // `max_window_size` — the driver may temporarily inflate
        // `max_window_size` by the retained dictionary budget
        // during `prime_with_dictionary`. The frame header still
        // reports `1 << window_log`, so any emitted offset older
        // than `history.len() - (1 << window_log)` would exceed
        // the decoder's reserved window and produce a format-
        // invalid sequence. Upstream zstd's
        // `ZSTD_getLowestPrefixIndex(ms, endIndex, windowLog)`
        // uses `windowLog` for the same reason.
        let advertised_window = 1usize << self.window_log;
        // Upstream zstd's `windowLow` analogue: the absolute floor of in-window
        // positions. Equals 0 at block 0 (no prior input retained) and
        // advances as the window slides. Drives the prologue's
        // `max_rep = ip0 - window_low` computation AND the backward-
        // extension `match_pos > window_low` bound — both paths that
        // upstream zstd expresses against `prefixStart` directly (NOT against
        // a sentinel-1 floor).
        let block_end = self.history_bytes().len();
        let windowed_low = block_end.saturating_sub(advertised_window) as u32;
        // Upstream zstd `ZSTD_getLowestPrefixIndex` with `isDictionary`: when a
        // COPY-mode dict is resident at the front of history AND still within
        // `maxDist` of the block end (`block_end <= advertised_window +
        // loadedDictEnd`), the prefix floor is the DICT START, not the
        // window-clamped floor — so the whole dict stays reachable for the
        // block. A window-clamped floor computed from the history END would
        // reject every dict position once the input fills the window, ignoring
        // the dictionary entirely. Once the block end passes `maxDist +
        // loadedDictEnd` the dict has slid out of the window and the windowed
        // floor takes over (eviction also clears `loaded_dict_end`). Offsets
        // reaching the dict (bounded by `advertised_window + loaded_dict_end`)
        // stay decodable because the decoder loads the same dictionary.
        // `loaded_dict_end` is set only for COPY-mode dicts; an ATTACHED
        // (in-place) dict tracks its boundary via `dict.region_len()` instead. Use
        // whichever mode is active so an owned attach-mode scan keeps the WHOLE
        // dict reachable once the input fills the advertised window — mirrors the
        // borrowed dict floor. Without it the `dpos >= window_low` gate rejects
        // every attached-dict slot past `advertised_window`, silently dropping the
        // dictionary for over-window owned frames.
        let effective_dict_end = if self.loaded_dict_end != 0 {
            self.loaded_dict_end
        } else if self.dict.is_attached() {
            self.dict.region_len()
        } else {
            0
        };
        let dict_in_window =
            effective_dict_end != 0 && block_end <= advertised_window + effective_dict_end;
        let window_low = if dict_in_window { 0 } else { windowed_low };
        // Sentinel-aware prefix for the hash-table filter — match_idx
        // == 0 (an uninitialized FastHashTable slot) must be rejected
        // by `match_found`, so we floor at `INITIAL_PREFIX_START_INDEX
        // = 1` when window_low is 0 (block 0 / pre-eviction blocks).
        // For later blocks (window_low >= 1) the two values coincide.
        //
        // This SPLIT is the upstream zstd-parity fix for issue #220: using
        // `prefix_start_index = 1` for the prologue's max_rep gave
        // `max_rep = 0` at ip0=1, zeroing upstream zstd's default
        // `rep_offset1 = 1` and disabling rep-at-ip2 for the entire
        // first block. With `window_low = 0` we match upstream zstd exactly
        // (`max_rep = 1`, rep_offset1 survives).
        let prefix_start_index = window_low.max(self.prefix_start_index);
        let rep_in = self.rep;
        let mls = self.hash_table.mls();
        let step_size = self.step_size;
        let use_cmov = self.use_cmov;

        // Upstream zstd `dictMatchState` Fast path, active whenever a dictionary is
        // primed (and not yet evicted — `drain_real_prefix` drops the table).
        // The 4-cursor search and its `prefix_start_index` / `window_low`
        // bounds are shared with the no-dict kernel (main matches are input
        // positions, all `>= dict_end >= prefix_start_index`); the dict probe
        // additionally requires `pos >= window_low` and `pos < dict_end` so
        // emitted offsets (`ip0 - pos`) stay within the advertised window,
        // including the pre-drain 1x..2x-window band where `window_low > 0`.
        let use_dict = self.dict.is_attached();
        let history: &[u8] = &self.history[..self.committed_len()];
        let rep_out = if use_dict {
            use super::fast_kernel::kernel::PrefixBounds;
            let dict_end = self.dict.region_len() as u32;
            let bounds = PrefixBounds {
                prefix_start_index,
                window_low,
            };
            let main_table = &mut self.hash_table;
            let dict_table = self
                .dict
                .table()
                .expect("use_dict implies dict_table is Some");
            run_fast_kernel_block_dict(
                history,
                block_start,
                bounds,
                dict_end,
                main_table,
                dict_table,
                rep_in,
                step_size,
                mls,
                use_cmov,
                sink,
            )
        } else {
            // Owned scan reads `self.history` directly (the guard above
            // guarantees no borrowed window is active). Borrowing only the
            // `history` field keeps it a disjoint projection alongside the
            // `&mut self.hash_table` borrow handed to `run_fast_kernel_block`
            // (a `&self` accessor would borrow all of `self` and collide).
            run_fast_kernel_block(
                None,
                0,
                history,
                block_start,
                super::fast_kernel::kernel::PrefixBounds {
                    prefix_start_index,
                    window_low: rep_window_low(
                        window_low,
                        dict_in_window,
                        block_start,
                        advertised_window,
                    ),
                },
                &mut self.hash_table,
                rep_in,
                step_size,
                use_cmov,
                self.bmi2,
                sink,
            )
        };
        // Persist the kernel's rep state for the next block.
        self.rep = rep_out;
    }

    /// Borrowed-window equivalent of [`Self::start_matching`]: scan the
    /// block spanning `[block_start, block_end)` of the registered
    /// borrowed window in place, without appending to or evicting from
    /// the owned `history`. Requires [`Self::set_borrowed_window`] to
    /// have registered the buffer; the caller supplies absolute block
    /// bounds (the one-shot frame path tracks them as it walks the
    /// input). `block_start <= block_end` and `block_end` <= the
    /// registered buffer length.
    ///
    /// Produces a byte-identical sequence stream to the owned path: a
    /// one-shot frame's blocks lie back-to-back in the input buffer
    /// exactly as the owned `history` accumulates them. Over-window inputs
    /// are supported: matches are bounded by `window_low = block_end -
    /// advertised_window` (the same bound the owned evicting path applies),
    /// and the per-position `put` during the scan keeps in-window hash
    /// slots current, so an out-of-window stale slot is rejected exactly
    /// where the owned index slide would have left the slot empty, giving
    /// identical match decisions with or without eviction.
    pub(crate) fn start_matching_borrowed(
        &mut self,
        block_start: usize,
        block_end: usize,
        sink: &mut impl FastSink,
    ) {
        let (ptr, total_len) = self
            .borrowed
            .expect("start_matching_borrowed requires a registered borrowed window");
        // Always-on (not debug_assert): the bounds feed the unsafe
        // `from_raw_parts` below, so they must be validated even in
        // release / `cargo test --release` where debug_assert is
        // compiled out — otherwise an out-of-range block_end would build
        // a slice past the borrowed allocation (immediate UB).
        assert!(
            block_start <= block_end && block_end <= total_len,
            "borrowed block bounds out of range: start={block_start} end={block_end} total={total_len}",
        );
        if self.loaded_dict_end != 0 {
            self.start_matching_borrowed_copied_dict(block_start, block_end, sink);
            return;
        }
        // Borrowed scans store positions up to `block_end`; record them for
        // `reset`'s epoch-advance span.
        self.table_pos_high_water = self.table_pos_high_water.max(block_end);
        // Same window math as the owned path, but against the absolute
        // block end in the borrowed buffer rather than the accumulated
        // history length.
        let advertised_window = 1usize << self.window_log;
        let window_low = block_end.saturating_sub(advertised_window) as u32;
        let prefix_start_index = window_low.max(self.prefix_start_index);
        let rep_in = self.rep;
        // SAFETY: `block_end <= total_len` (the registered buffer length)
        // by the caller contract + the always-on `assert!` above, so the slice stays
        // within the borrowed allocation; `set_borrowed_window`'s
        // liveness contract guarantees the buffer is still live. `ptr` is
        // copied out of the `Copy` `borrowed` field, so `history` is not
        // tied to `&self` and stays disjoint from the `&mut` field
        // borrows passed to the kernel runner.
        let history: &[u8] = unsafe { core::slice::from_raw_parts(ptr, block_end) };
        let rep_out = run_fast_kernel_block(
            None,
            0,
            history,
            block_start,
            super::fast_kernel::kernel::PrefixBounds {
                prefix_start_index,
                window_low: rep_window_low(window_low, false, block_start, advertised_window),
            },
            &mut self.hash_table,
            rep_in,
            self.step_size,
            self.use_cmov,
            self.bmi2,
            sink,
        );
        self.rep = rep_out;
        // Record the scanned range so `last_committed_space` can return
        // this block's bytes (`borrowed[start..end]`) for the emit path.
        self.last_borrowed_block = Some((block_start, block_end));
    }

    /// [`Self::start_matching_borrowed`] for a frame that copied its
    /// dictionary into the table: the dictionary stays at the front of the
    /// history, the input is read where it lies, and positions count as if the
    /// input followed the dictionary, as they do when the owned path appends
    /// it (upstream's copy-mode context scans the input as `extDict`,
    /// `ZSTD_compressBlock_fast_extDict_generic`). The parse is the owned
    /// path's: the same floors, from the same joined length.
    fn start_matching_borrowed_copied_dict(
        &mut self,
        block_start: usize,
        block_end: usize,
        sink: &mut impl FastSink,
    ) {
        let (ptr, _) = self
            .borrowed
            .expect("an in-place scan requires a registered borrowed window");
        let dict_end = self.loaded_dict_end;
        debug_assert!(dict_end <= self.history.len());
        let joined_end = dict_end
            .checked_add(block_end)
            .filter(|&end| end <= u32::MAX as usize)
            .expect("set_borrowed_window keeps the joined window within u32 positions");
        self.table_pos_high_water = self.table_pos_high_water.max(joined_end);
        // The owned path's floors (`start_matching`) over the joined length.
        let advertised_window = 1usize << self.window_log;
        let dict_in_window = joined_end <= advertised_window + dict_end;
        let window_low = if dict_in_window {
            0
        } else {
            (joined_end - advertised_window) as u32
        };
        // The repcode's floor is the window seen from the block's start, as on
        // the owned path, in the same joined positions.
        let rep_low = rep_window_low(
            window_low,
            dict_in_window,
            dict_end + block_start,
            advertised_window,
        );
        let bounds = super::fast_kernel::kernel::PrefixBounds {
            prefix_start_index: window_low.max(self.prefix_start_index),
            window_low: rep_low,
        };
        // SAFETY: `block_end` is within the registered buffer (asserted by the
        // caller), which `set_borrowed_window`'s contract keeps live. The
        // history is the dictionary and the input's first bytes after it
        // (`set_borrowed_window`), which nothing writes while the input is
        // scanned in place, so it can be read beside the `&mut
        // self.hash_table` the scan takes.
        let input: &[u8] = unsafe { core::slice::from_raw_parts(ptr, block_end) };
        let padded: &[u8] =
            unsafe { core::slice::from_raw_parts(self.history.as_ptr(), self.history.len()) };
        // Once the block starts past a window beyond the dictionary, the
        // repcode's floor, the lowest a read can reach, lies past it: the input
        // is scanned alone, at the positions it holds behind the dictionary
        // (upstream zstd `ZSTD_checkDictValidity`, `blockEndIdx > maxDist +
        // loadedDictEnd`, after which `ZSTD_compressBlock_fast` runs in place
        // of the extDict kernel). Until then a repcode may still reach into the
        // dictionary, so both buffers are scanned.
        let copied = (rep_low as usize <= dict_end).then_some((padded, dict_end));
        self.rep = run_fast_kernel_block(
            copied,
            dict_end,
            input,
            block_start,
            bounds,
            &mut self.hash_table,
            self.rep,
            self.step_size,
            self.use_cmov,
            self.bmi2,
            sink,
        );
        self.last_borrowed_block = Some((block_start, block_end));
    }

    /// Borrowed in-place scan WITH an attached dictionary (the dict-attach
    /// counterpart of [`Self::start_matching_borrowed`]). The dictionary
    /// content sits in `history[0..dict_end]`; the frame input is read in
    /// place from the borrowed window, never copied after it. Positions live
    /// in the logical `[dict][input]` window: a dict byte `d` has absolute
    /// position `d`; an input byte `i` has absolute position `dict_end + i`
    /// (the dict precedes the input). A match offset is `cur_abs - cand_abs`.
    ///
    /// Live (input) candidates read from the borrowed window and count flat;
    /// dictionary candidates read from `history[0..dict_end]` and extend across
    /// the dict→input boundary via the 2-segment counter — the 2-segment count
    /// C performs with `dictBase` / `ZSTD_count_2segments`, which the flat
    /// single-base path cannot. Dispatches the active `(mls, use_cmov)` pair to
    /// the monomorphised dual-base kernel
    /// [`super::fast_kernel::kernel::compress_block_fast_dict_borrowed`],
    /// which carries the owned dict kernel's full machinery (repcode probe, step-ramp two-position
    /// lookahead, dense fills, backward extension, immediate repcode-2 loop) —
    /// the prior scalar greedy scan had none of these and was +68% slower.
    /// Validated by roundtrip + cross-validation + the FFI ratio gate.
    pub(crate) fn start_matching_borrowed_dict<K: crate::encoding::fastpath::EncodeTier>(
        &mut self,
        block_start: usize,
        block_end: usize,
        sink: &mut impl FastSink,
    ) {
        use super::fast_kernel::kernel::{PrefixBounds, compress_block_fast_dict_borrowed};
        let (ptr, total_len) = self
            .borrowed
            .expect("start_matching_borrowed_dict requires a registered borrowed window");
        assert!(
            block_start <= block_end && block_end <= total_len,
            "borrowed block bounds out of range: start={block_start} end={block_end} total={total_len}",
        );
        self.last_borrowed_block = Some((block_start, block_end));

        let dict_end = self.dict.region_len();
        // Single checked virtual length of the [dict][input] window. The dual-base
        // kernel stores VIRTUAL positions `dict_end + input_off` (up to
        // `virtual_len`) into the main table, so the next frame's epoch advance
        // must span past it — NOT just `block_end` — or stale entries in
        // `[block_end, virtual_len)` would survive the bias advance and alias as
        // bogus low positions. Checked so the `as u32` casts below cannot
        // truncate (the kernel asserts the same bound).
        let virtual_len = dict_end
            .checked_add(block_end)
            .filter(|&v| v <= u32::MAX as usize)
            .expect("dict_end + block_end exceeds the u32 FastKernel position space");
        self.table_pos_high_water = self.table_pos_high_water.max(virtual_len);
        let advertised_window = 1usize << self.window_log;
        let mls = self.hash_table.mls();
        let use_cmov = self.use_cmov;
        let step_size = self.step_size;
        let rep_in = self.rep;

        // Window bounds in VIRTUAL `[dict][input]` coords, so the kernel's gates
        // match the owned flat dict kernel: `window_low` is the absolute floor;
        // `prefix_start_index` the sentinel-aware floor (`>= 1`) for the
        // hash-slot filter. `virtual_len` was checked above.
        let windowed_low = virtual_len.saturating_sub(advertised_window);
        // Upstream zstd `ZSTD_getLowestPrefixIndex` with `isDictionary`: while the
        // dict (committed at virtual `[0, dict_end)`) is still within
        // `maxDist + loadedDictEnd` of the block end, the floor is the DICT START
        // (0), NOT the window-clamped `virtual_len - window`. `dict_end` is the
        // loaded-dict-end here. Without this, a block over the Fast attach cutoff
        // (now every Fast dict frame) computes `window_low = virtual_len - window`
        // which lands at or above `dict_end`, so the kernel's `dpos >= window_low`
        // gate rejects EVERY dict position and the dictionary is ignored for the
        // whole block (the same prefix-floor bug the owned copy path fixed). Once
        // the block grows past `window + dict_end` the dict has slid out of the
        // window and the windowed floor takes over; offsets reaching the dict stay
        // bounded by `window + dict_end`, so they remain decodable.
        let dict_in_window = dict_end != 0 && virtual_len <= advertised_window + dict_end;
        let window_low = if dict_in_window { 0 } else { windowed_low };
        let prefix_start_index = window_low.max(self.prefix_start_index as usize) as u32;
        let bounds = PrefixBounds {
            prefix_start_index,
            window_low: window_low as u32,
        };

        // SAFETY: `block_end <= total_len` (asserted) and the borrowed window is
        // live for the call; `ptr` is `Copy`d out so `inp` holds no `&self`
        // borrow. The dict slice reborrows `history`'s base through a raw ptr so
        // it coexists with the `&mut self.hash_table` writes inside the kernel —
        // disjoint memory (the dict content is committed at `history[0..
        // dict_end]` and is not mutated during the scan). The dict hash table
        // likewise reborrows through a raw ptr (immutable, built once in
        // `prime_dict_table_*`).
        let inp: &[u8] = unsafe { core::slice::from_raw_parts(ptr, block_end) };
        debug_assert!(
            dict_end <= self.history.len(),
            "dict region_len ({dict_end}) exceeds history.len() ({}) — \
             dictionary bytes must be committed before borrowed-dict scan",
            self.history.len(),
        );
        let dict: &[u8] = unsafe { core::slice::from_raw_parts(self.history.as_ptr(), dict_end) };
        let dict_tab_ptr: *const FastHashTable = self
            .dict
            .table()
            .expect("start_matching_borrowed_dict requires an attached dict table");
        // SAFETY: reborrow the immutable dict table (built once in
        // `prime_dict_table_*`, not mutated during the scan) detached from
        // `&self` so it coexists with the `&mut self.hash_table` borrow below.
        let dict_tab: &FastHashTable = unsafe { &*dict_tab_ptr };
        let main_table = &mut self.hash_table;

        macro_rules! run {
            ($mls:literal, $cmov:literal) => {
                compress_block_fast_dict_borrowed::<K, $mls, $cmov, _>(
                    inp,
                    dict,
                    block_start,
                    block_end,
                    main_table,
                    dict_tab,
                    bounds,
                    rep_in,
                    step_size,
                    sink,
                )
            };
        }
        let result = match (mls, use_cmov) {
            (4, false) => run!(4, false),
            (4, true) => run!(4, true),
            (5, false) => run!(5, false),
            (5, true) => run!(5, true),
            (6, false) => run!(6, false),
            (6, true) => run!(6, true),
            (7, false) => run!(7, false),
            (7, true) => run!(7, true),
            (8, false) => run!(8, false),
            (8, true) => run!(8, true),
            _ => {
                unreachable!("FastHashTable construction rejects mls outside 4..=8 — got mls={mls}")
            }
        };
        self.rep = result.rep;

        if result.tail_literals_len > 0 {
            sink.literals(result.tail_literals_len);
        }
    }

    /// Make `[block_start, block_end)` the block `last_committed_space`
    /// reports BEFORE the scan runs. The emit pipeline reads
    /// `get_last_space().len()` in `collect_block_parts` *before* calling
    /// `start_matching`, so without this the first borrowed block would
    /// report the whole borrowed window (`last_borrowed_block` still
    /// `None` → `history_bytes()[0..]`), over-reserving the literal buffer
    /// and undercutting the peak-alloc win. Called by the driver when it
    /// stages the range; `start_matching_borrowed` / `skip_matching_borrowed`
    /// re-record the same value idempotently.
    pub(crate) fn stage_borrowed_block(&mut self, block_start: usize, block_end: usize) {
        let (_ptr, total_len) = self
            .borrowed
            .expect("stage_borrowed_block requires a registered borrowed window");
        // Always-on (not debug_assert): the staged range is later sliced by
        // `last_committed_space` as `history_bytes()[start..end]`, so an
        // out-of-range or inverted range would panic deep in the emit path
        // instead of at the staging call site. Validate here to match
        // `start_matching_borrowed` / `skip_matching_borrowed`.
        assert!(
            block_start <= block_end && block_end <= total_len,
            "staged borrowed block bounds out of range: start={block_start} end={block_end} total={total_len}",
        );
        self.last_borrowed_block = Some((block_start, block_end));
    }

    /// Upstream zstd's `skipMatching` equivalent: append the pending block to
    /// history without running the kernel.
    ///
    /// The block's bytes are NOT hashed into the table, so block N+1's
    /// matcher cannot find matches against the skipped region. This
    /// trades compression on the skipped bytes for CPU — the driver
    /// calls this when an upstream incompressibility hint marks the
    /// block as not worth scanning. Upstream zstd's
    /// `ZSTD_compressBlock_targetCBlockSize_body` makes the same
    /// trade.
    ///
    /// The `incompressible_hint` parameter accepts the upstream zstd's
    /// `Matcher::skip_matching_with_hint` semantics:
    ///
    /// - `Some(true)` or `None` — incompressible / no opinion: append
    ///   only, no hash entries (cheapest path).
    /// - `Some(false)` — explicitly "this block IS compressible, but
    ///   the driver is skipping it for dictionary-priming reasons":
    ///   the block's bytes need to be matchable in future blocks, so
    ///   pre-populate the hash table for every position in the newly
    ///   appended range. This matches the
    ///   `skip_matching_for_dictionary_priming` flow on the driver.
    pub(crate) fn skip_matching_with_hint(&mut self, incompressible_hint: Option<bool>) {
        let block_start = self.take_staged_block();
        // Rep state survives unchanged: skip should look idempotent
        // to the next block's matcher (no fake match implies no rep
        // promotion).

        // Dictionary-priming path: explicit `Some(false)` means the
        // upstream knows the block is compressible material that the
        // future matcher should be able to reach. Populate hash
        // entries for every position in the appended range that has
        // at least `HASH_READ_SIZE` bytes of forward context — under
        // that threshold the kernel itself can't read the position
        // either, so a hash entry there would be unreachable.
        //
        // Iteration runs while `pos + HASH_READ_SIZE <= history.len()`;
        // a saturating subtract gives the loop bound without ever
        // wrapping for short blocks (history shorter than HASH_READ_SIZE
        // is a legal post-prime state when the dictionary itself is
        // very small).
        // Written off as noise without being searched. Index it sparsely all
        // the same: a later block that duplicates this one has to have
        // something to match against, or the repeat is thrown away on both
        // sides. Same reasoning as the borrowed path.
        if incompressible_hint == Some(true) {
            self.prime_hash_table_for_range_stepped(
                block_start,
                crate::encoding::incompressible::RAW_SKIP_INDEX_STEP,
            );
        }
        if incompressible_hint == Some(false) {
            self.prime_hash_table_for_range(block_start);
        }
    }

    /// Index a dictionary being primed only from `floor` bytes into it, `0`
    /// for all of it; the driver sets it for the prime and clears it after.
    pub(crate) fn set_dictionary_index_floor(&mut self, floor: usize) {
        self.dict_index_floor = floor;
    }

    /// The committed window, oldest byte first.
    #[cfg(feature = "ldm")]
    pub(crate) fn committed_window(&self) -> &[u8] {
        self.history_bytes()
    }

    /// The committed window followed by the input read but not yet committed.
    #[cfg(feature = "ldm")]
    pub(crate) fn window_with_pending(&self) -> &[u8] {
        &self.history[..]
    }

    /// Hand the staged block of `len` bytes back to the uncommitted input,
    /// undoing only the bookkeeping of [`Self::commit_block`]: what it evicted
    /// stays evicted, so committing the same bytes again in pieces evicts
    /// nothing more.
    #[cfg(feature = "ldm")]
    pub(crate) fn uncommit_block(&mut self, len: usize) {
        assert_eq!(self.staged_block.take(), Some(len));
        self.uncommitted_len += len;
    }

    /// Index the staged block as the body of a long-distance match: only its
    /// tail, the way upstream fills the fast table after one
    /// (`ZSTD_ldm_limitTableUpdate` + `ZSTD_fillHashTable`, every third
    /// position), since the match itself is never searched.
    #[cfg(feature = "ldm")]
    pub(crate) fn skip_long_match(&mut self) {
        const FILL_STEP: usize = 3;
        let block_start = self.take_staged_block();
        let end = self.committed_len();
        let from = end - (end - block_start).min(crate::encoding::ldm::LONG_MATCH_INDEXED_TAIL);
        self.prime_hash_table_for_range_stepped(from, FILL_STEP);
    }

    /// [`Self::skip_long_match`] for a match body `[start, end)` of the
    /// borrowed window: the same tail, indexed only up to the match's end, as
    /// the owned window ends there when the body is committed.
    #[cfg(feature = "ldm")]
    pub(crate) fn skip_long_match_borrowed(&mut self, start: usize, end: usize) {
        const FILL_STEP: usize = 3;
        self.table_pos_high_water = self.table_pos_high_water.max(end);
        let from = end - (end - start).min(crate::encoding::ldm::LONG_MATCH_INDEXED_TAIL);
        self.prime_hash_table_for_range_borrowed(from, end, FILL_STEP);
    }

    /// The registered borrowed window, when the frame is scanned in place.
    #[cfg(feature = "ldm")]
    pub(crate) fn borrowed_window(&self) -> Option<&[u8]> {
        self.borrowed.map(|_| self.history_bytes())
    }

    /// Carry a long-distance match the driver takes into the repeat offsets and
    /// return the wire offset it reports for it: the offset plus 3, shifted in
    /// as the newest repeat, as upstream stores a long match
    /// (`ZSTD_ldm_blockCompress`, `OFFSET_TO_OFFBASE`).
    #[cfg(feature = "ldm")]
    pub(crate) fn note_long_match(&mut self, offset: usize) -> usize {
        self.rep = [offset as u32, self.rep[0]];
        offset + 3
    }

    /// Commit one slice of a COPY-mode dictionary: append it to history, index
    /// it into the LIVE table with upstream's dictionary fill, and carry the
    /// dictionary boundary.
    ///
    /// Separate from the `Some(false)` skip hint because the two want different
    /// fills. A block emitted verbatim (RLE / raw) is ordinary window history
    /// and is indexed densely; a dictionary is indexed the way upstream indexes
    /// one — see [`Self::prime_hash_table_for_dict_copy`].
    ///
    /// `loaded_dict_end` records the dictionary/input boundary so
    /// `start_matching` floors the block prefix at the dictionary start while
    /// the dictionary is still within the window (upstream zstd
    /// `ms->loadedDictEnd`); a dictionary committed in several slices advances
    /// it to the running end each time, leaving the full size after the last.
    pub(crate) fn skip_matching_for_dict_copy(&mut self) {
        // This frame searches through the live table, so nothing may reach the
        // attached one: the dual-base kernel it dispatches reads every
        // main-table entry as a virtual `dict_end + offset` position, and this
        // frame is writing raw ones.
        //
        // Setting the table aside instead of dropping it, so the next attach
        // frame need not hash the dictionary again, was tried and measured on
        // the shape it would pay off in: frames alternating either side of the
        // attach cutoff on one compressor (`encode_loop_dict … alt<N>`, 20 000
        // frames of 64 KiB and 4 KiB with a 16 KiB dictionary, i9). Retired
        // instructions came out IDENTICAL — 30,163,334,509 against
        // 30,163,334,255, a difference of 254 in 30 billion — so the attach
        // frame after a copy frame is not rebuilding anything to begin with,
        // and the 0.9% of cycles that moved is the size of a code-layout
        // change. The stash bought nothing and is not here.
        self.dict.invalidate();
        self.take_staged_block();
        self.prime_hash_table_for_dict_copy();
        self.loaded_dict_end = self.committed_len();
    }

    /// Borrowed-window equivalent of [`Self::skip_matching_with_hint`]:
    /// the block `[block_start, block_end)` is emitted as RLE / raw
    /// without running the kernel, but its bytes are already resident in
    /// the borrowed window (no `history` append needed). Records the
    /// range for [`Self::last_committed_space`]; on the dict-priming hint
    /// (`Some(false)`) populates the hash table for the range so a later
    /// block can match into this skipped-but-compressible region, exactly
    /// as the owned path does.
    pub(crate) fn skip_matching_borrowed(
        &mut self,
        block_start: usize,
        block_end: usize,
        incompressible_hint: Option<bool>,
    ) {
        let (_ptr, total_len) = self
            .borrowed
            .expect("skip_matching_borrowed requires a registered borrowed window");
        // Always-on (not debug_assert): the recorded range is later sliced
        // by `last_committed_space` for the emit path, and the priming
        // path below does unsafe pointer reads up to `block_end - 8`. An
        // out-of-range `block_end` would be immediate UB even in release,
        // so validate it before storing the range or touching the table —
        // mirrors `start_matching_borrowed`.
        assert!(
            block_start <= block_end && block_end <= total_len,
            "borrowed block bounds out of range: start={block_start} end={block_end} total={total_len}",
        );
        self.last_borrowed_block = Some((block_start, block_end));
        match incompressible_hint {
            // No verdict: unchanged, nothing is indexed.
            None => {}
            // Judged compressible: index every position, as before.
            Some(false) => {
                self.prime_hash_table_for_range_borrowed(block_start, block_end, 1);
            }
            // Written off as noise without being searched. It still has to be
            // findable: a later block duplicating it must have something to
            // match against, or the repeat is lost on both.
            Some(true) => {
                self.prime_hash_table_for_range_borrowed(
                    block_start,
                    block_end,
                    crate::encoding::incompressible::RAW_SKIP_INDEX_STEP,
                );
            }
        }
    }

    /// Borrowed-window analogue of [`Self::prime_hash_table_for_range`].
    /// Hashes every position in `[range_start, block_end - HASH_READ_SIZE]`
    /// reading from the borrowed input buffer. Bounded by `block_end`
    /// (not the full buffer) so only the just-committed block's positions
    /// are indexed — future blocks aren't matchable yet, mirroring the
    /// owned path where `history` ends at `block_end`.
    fn prime_hash_table_for_range_borrowed(
        &mut self,
        range_start: usize,
        block_end: usize,
        step: usize,
    ) {
        const HASH_READ_SIZE: usize = 8;
        let (base, _len) = self
            .borrowed
            .expect("prime_hash_table_for_range_borrowed requires a registered borrowed window");
        // A copied dictionary is in the table at the positions of the window
        // joined with the input, as the owned history holds them, so the range
        // is taken in those positions too: its backfill reaches the
        // dictionary's last positions, whose hashed bytes run on into the
        // input, exactly as the owned path's does. Those read the input's first
        // bytes from the copy `set_borrowed_window` put after the dictionary.
        if self.loaded_dict_end != 0 {
            let dict_end = self.loaded_dict_end;
            let joined_end = dict_end + block_end;
            if joined_end < HASH_READ_SIZE {
                return;
            }
            let last_hashable = joined_end - HASH_READ_SIZE;
            let backfill_start = (dict_end + range_start).saturating_sub(HASH_READ_SIZE - 1);
            if backfill_start > last_hashable {
                return;
            }
            debug_assert!(
                last_hashable < dict_end
                    || self.history.len() >= dict_end + HASH_READ_SIZE.min(block_end),
                "the input's first bytes follow the dictionary in the history"
            );
            self.table_pos_high_water = self.table_pos_high_water.max(joined_end);
            let dict = self.history.as_ptr();
            // The input's first byte less the dictionary's length: a position
            // past the seam adds to it as one of the dictionary adds to `dict`.
            let input = base.wrapping_sub(dict_end);
            let addr = move |pos: usize| {
                core::hint::select_unpredictable(pos >= dict_end, input, dict).wrapping_add(pos)
            };
            self.prime_hash_table_stepped_dispatch(addr, backfill_start, last_hashable, 0, step);
            return;
        }
        if block_end < HASH_READ_SIZE {
            return;
        }
        let last_hashable = block_end - HASH_READ_SIZE;
        // Backfill the (HASH_READ_SIZE - 1) seam positions below
        // `range_start` (see `prime_hash_table_for_range`): the prior
        // block's trailing positions read across the block boundary, so
        // skipping them drops seam-spanning matches between blocks.
        let backfill_start = range_start.saturating_sub(HASH_READ_SIZE - 1);
        if backfill_start > last_hashable {
            return;
        }
        // Store primed input positions in VIRTUAL `[dict][input]` coords so they
        // match what the dual-base dict kernel reads from the main table; 0 when
        // no dict is attached.
        let base_offset = self.dict.region_len();
        debug_assert!(
            base_offset
                .checked_add(block_end)
                .is_some_and(|v| v <= u32::MAX as usize),
            "virtual position overflow: dict.region_len()={base_offset} + block_end={block_end} exceeds u32",
        );
        // These positions are in the table as surely as a searched block's, so
        // the next frame's epoch advance has to pass them too.
        self.table_pos_high_water = self.table_pos_high_water.max(base_offset + block_end);
        self.prime_hash_table_stepped_dispatch(
            move |pos: usize| base.wrapping_add(pos),
            backfill_start,
            last_hashable,
            base_offset,
            step,
        );
    }

    /// [`Self::prime_hash_table_stepped`] at the table's own `mls`.
    fn prime_hash_table_stepped_dispatch(
        &mut self,
        addr: impl Fn(usize) -> *const u8 + Copy,
        range_start: usize,
        last_hashable: usize,
        base_offset: usize,
        step: usize,
    ) {
        match self.hash_table.mls() {
            4 => self.prime_hash_table_stepped::<4>(
                addr,
                range_start,
                last_hashable,
                base_offset,
                step,
            ),
            5 => self.prime_hash_table_stepped::<5>(
                addr,
                range_start,
                last_hashable,
                base_offset,
                step,
            ),
            6 => self.prime_hash_table_stepped::<6>(
                addr,
                range_start,
                last_hashable,
                base_offset,
                step,
            ),
            7 => self.prime_hash_table_stepped::<7>(
                addr,
                range_start,
                last_hashable,
                base_offset,
                step,
            ),
            8 => self.prime_hash_table_stepped::<8>(
                addr,
                range_start,
                last_hashable,
                base_offset,
                step,
            ),
            _ => unreachable!("FastHashTable construction rejects mls outside 4..=8"),
        }
    }

    /// Set the decoder's first two repeat offsets the next scan starts from,
    /// which its wire offsets are coded against: a dictionary's stored ones
    /// (upstream `ZSTD_dictAndWindowLoad`), or the block encoder's history at
    /// a block's start.
    pub(crate) fn set_repeat_offsets(&mut self, rep: [u32; 2]) {
        self.rep = rep;
    }

    /// The decoder's first two repeat offsets after the last scan.
    pub(crate) fn repeat_offsets(&self) -> [u32; 2] {
        self.rep
    }

    /// Drop history bytes past `max_window_size` before the staged block via
    /// [`Self::drain_real_prefix`] (resets `prefix_start_index` to
    /// `INITIAL_PREFIX_START_INDEX` = 1, the sentinel-0 floor, and slides
    /// the table's stored positions down by the evicted count). Returns
    /// evicted byte count; idempotent when the bytes before the staged block
    /// fit `max_window_size`.
    ///
    /// A block committed but not yet scanned keeps a whole window before it,
    /// as [`Self::commit_block`]'s eviction keeps one: a repcode within the
    /// window of the block's start reads that far back. The scan's floors
    /// come from the advertised window, not from what the history holds, so
    /// the retained bytes admit no offset past it.
    pub(crate) fn trim_to_window(&mut self) -> usize {
        let real_len = self.committed_len().saturating_sub(HISTORY_DRAIN_BASE);
        let staged = self.staged_block.unwrap_or(0);
        // The staged block is the history's tail, so it is within its length.
        let before_block = real_len - staged;
        if before_block <= self.max_window_size {
            return 0;
        }
        let drop_n = before_block - self.max_window_size;
        // Front-drain bookkeeping shared with `commit_block`'s
        // eager-eviction branch — see `drain_real_prefix` for the
        // full invariant list. Keeping the two sites in lockstep
        // (rather than inlined-and-duplicated) prevents the next
        // drain-related fix from landing in only one of them.
        self.drain_real_prefix(drop_n);
        drop_n
    }

    /// Pre-populate the hash table with entries for every position in
    /// `history[range_start..end_of_history]` that has at least
    /// `HASH_READ_SIZE` bytes of forward context. Used by the
    /// dictionary-priming skip path (`skip_matching` with
    /// `incompressible_hint = Some(false)`).
    ///
    /// `mls` dispatch is hoisted OUTSIDE the per-position loop so
    /// the inner body is monomorphised per matcher instance (no
    /// branch / mispredict in the hot path).
    fn prime_hash_table_for_range(&mut self, range_start: usize) {
        self.prime_hash_table_for_range_stepped(range_start, 1);
    }

    /// Fill the LIVE table with a copy-mode dictionary, the way upstream's
    /// copy-mode context ends up filled.
    ///
    /// Upstream builds the dictionary's table once with
    /// `ZSTD_fillHashTableForCDict` (zstd_fast.c:16-49) and installs it as the
    /// live table by stripping the short-cache tags out of it
    /// (`ZSTD_copyCDictTableIntoCCtx`, zstd_compress.c:2386-2400). So the live
    /// table holds that fill's occurrence set: stride 3, where the step
    /// position overwrites its slot and the two positions after it are written
    /// only into a slot still empty. A dense every-position fill keeps a
    /// different (nearer) occurrence per bucket, which fragments one long
    /// dictionary match into several short ones — the same defect measured on
    /// the attach table, and the reason copy mode was losing to the reference
    /// on repetitive input where attach was beating it.
    ///
    /// The stride is anchored at [`Self::dict_copy_fill_next`], carried across
    /// dictionary slices, so a dictionary committed in several pieces keeps one
    /// continuous phase (and the positions whose hash read straddles a slice
    /// seam are reached by the next slice) exactly as the attach fill does.
    fn prime_hash_table_for_dict_copy(&mut self) {
        const HASH_READ_SIZE: usize = 8;
        let history_len = self.committed_len();
        if history_len < HASH_READ_SIZE {
            return;
        }
        let last_hashable = history_len - HASH_READ_SIZE;
        let fill_start = self.dict_copy_fill_next.max(self.dict_index_floor);
        if fill_start > last_hashable {
            return;
        }
        let base = self.history.as_ptr();
        self.dict_copy_fill_next = match self.hash_table.mls() {
            4 => self.prime_hash_table_dict_copy_impl::<4>(base, fill_start, last_hashable),
            5 => self.prime_hash_table_dict_copy_impl::<5>(base, fill_start, last_hashable),
            6 => self.prime_hash_table_dict_copy_impl::<6>(base, fill_start, last_hashable),
            7 => self.prime_hash_table_dict_copy_impl::<7>(base, fill_start, last_hashable),
            8 => self.prime_hash_table_dict_copy_impl::<8>(base, fill_start, last_hashable),
            _ => unreachable!("FastHashTable construction rejects mls outside 4..=8"),
        };
    }

    /// Monomorphised body of [`Self::prime_hash_table_for_dict_copy`];
    /// returns where the next slice resumes the stride.
    fn prime_hash_table_dict_copy_impl<const MLS: u32>(
        &mut self,
        base: *const u8,
        range_start: usize,
        last_hashable: usize,
    ) -> usize {
        const FILL_STEP: usize = 3;
        let mut s = range_start;
        // Same bound as upstream (`ip + step < iend + 2`, `iend` being the last
        // hashable position), so the trailing partial group is left to the next
        // slice rather than stepping past the readable region.
        while s + FILL_STEP < last_hashable + 2 {
            // SAFETY: `s <= last_hashable = history.len() - 8`, so the position
            // has the kernel's full load width readable; MLS is the table's own.
            let hash = unsafe { self.hash_table.hash_ptr::<MLS>(base.add(s)) };
            unsafe { self.hash_table.put(hash, s as u32) };
            for p in 1..FILL_STEP {
                let pos = s + p;
                // SAFETY: `pos <= s + 2 <= last_hashable` by the loop bound.
                let hash = unsafe { self.hash_table.hash_ptr::<MLS>(base.add(pos)) };
                if unsafe { self.hash_table.slot_is_empty(hash) } {
                    unsafe { self.hash_table.put(hash, pos as u32) };
                }
            }
            s += FILL_STEP;
        }
        s
    }

    /// [`Self::prime_hash_table_for_range`] taking every `step`-th position.
    fn prime_hash_table_for_range_stepped(&mut self, range_start: usize, step: usize) {
        // The window only: bytes read ahead in place are not hashable yet.
        let history_len = self.committed_len();
        // HASH_READ_SIZE = 8 is the kernel's load-width invariant
        // (upstream zstd `MEM_readST` cadence). Hashing a position with fewer
        // forward bytes would compute a hash over uninitialised /
        // out-of-range memory.
        const HASH_READ_SIZE: usize = 8;
        if history_len < HASH_READ_SIZE {
            return;
        }
        let last_hashable = history_len - HASH_READ_SIZE;
        // Backfill the (HASH_READ_SIZE - 1) positions below `range_start`:
        // their 8-byte hash read straddles the seam into this slice, so
        // without re-hashing them a multi-slice history drops every
        // seam-spanning match. `saturating_sub` floors at HISTORY_DRAIN_BASE
        // (0); re-hashing already-indexed tail positions is idempotent.
        let backfill_start = range_start.saturating_sub(HASH_READ_SIZE - 1);
        if backfill_start > last_hashable {
            return;
        }

        let base = self.history.as_ptr();
        // A range of one repeated byte (a block written as RLE unsearched):
        // every position in it whose hash read stays inside it has the same
        // key, so dense indexing stores to one slot again and again and only
        // its last position is left there. The seam positions below it read
        // other bytes and are indexed as ever; then that last position alone,
        // which leaves the table exactly as the dense walk does.
        if step == 1
            && range_start <= last_hashable
            && crate::encoding::repeated_byte(&self.history[range_start..history_len]).is_some()
        {
            if backfill_start < range_start {
                self.prime_hash_table_stepped_dispatch(
                    move |pos: usize| base.wrapping_add(pos),
                    backfill_start,
                    range_start - 1,
                    0,
                    1,
                );
            }
            self.prime_hash_table_stepped_dispatch(
                move |pos: usize| base.wrapping_add(pos),
                last_hashable,
                last_hashable,
                0,
                1,
            );
            return;
        }
        // Owned path: history offsets are already the flat `[dict][input]`
        // coordinate (input is appended after the dict in `history`), so no
        // virtual rebase is needed.
        self.prime_hash_table_stepped_dispatch(
            move |pos: usize| base.wrapping_add(pos),
            backfill_start,
            last_hashable,
            0,
            step,
        );
    }

    /// Monomorphised per-MLS loop body shared by the owned
    /// [`Self::prime_hash_table_for_range`] and the borrowed
    /// [`Self::skip_matching_borrowed`] dict-priming paths. `addr` gives the
    /// address of a position's bytes (in the owned `history`, the borrowed
    /// input buffer, or either side of a copied dictionary's seam).
    /// `base_offset` is added to every stored position so the main table holds
    /// the SAME coordinate space the active kernel reads. The owned path passes
    /// 0 (history offsets are already the flat `[dict][input]` coordinate). The
    /// borrowed dict path passes `dict_end` so a primed input position `pos` is
    /// stored as the VIRTUAL `dict_end + pos` the dual-base kernel expects —
    /// without this, a primed raw offset in `[1, dict_end)` would underflow the
    /// kernel's `main_idx - dict_end`. No-dict borrowed frames pass 0
    /// (`region_len() == 0`), so their raw offsets are unchanged.
    /// Index `[range_start, last_hashable]` taking every `step`-th position.
    ///
    /// A block emitted raw without being searched still has to be findable, or
    /// a later block that duplicates it has nothing to match against and the
    /// duplicate goes out raw as well — the whole repeat is lost. Indexing it
    /// sparsely costs a few hundred stores per block and leaves a later search
    /// hitting an indexed position within `step` bytes, which is well inside
    /// what it scans anyway.
    fn prime_hash_table_stepped<const MLS: u32>(
        &mut self,
        addr: impl Fn(usize) -> *const u8,
        range_start: usize,
        last_hashable: usize,
        base_offset: usize,
        step: usize,
    ) {
        debug_assert!(step >= 1);
        // The one position in a row a hash is taken at, shared by both loops
        // below so the sparse path cannot drift from the dense one.
        macro_rules! index_at {
            ($pos:expr) => {{
                // SAFETY: the position is within the loop bound, and the
                // kernel's HASH_READ_SIZE load width is readable there by
                // `last_hashable`'s definition. The MLS const-generic is bound
                // at the caller's match arm, so both calls constant-fold.
                let ptr = addr($pos);
                let hash = unsafe { self.hash_table.hash_ptr::<MLS>(ptr) };
                unsafe { self.hash_table.put(hash, (base_offset + $pos) as u32) };
            }};
        }
        // Dense is the ordinary path — every searched block primes through it —
        // and it has to stay a plain counted loop. Two shapes have cost it that:
        // running it as `step_by(1)` keeps the iterator's stride live, and an
        // INCLUSIVE range keeps its exhausted flag live. Neither is reduced back
        // to an induction variable, and both show up as `next` / `lt` frames
        // inside this function's profile. The half-open range is the one that
        // compiles to a counted loop. The bound cannot overflow: `last_hashable`
        // is `history.len() - HASH_READ_SIZE`.
        if step == 1 {
            for pos in range_start..last_hashable + 1 {
                index_at!(pos);
            }
            return;
        }
        {
            // The two ends densely, whatever the step lands on. The head is the
            // seam the caller backfilled for — the previous block's trailing
            // positions read across the boundary, and a stride that skips them
            // drops every seam-spanning match. The tail is the mirror case for
            // the next block. Both are a handful of positions.
            //
            // The span between them stays sparse on purpose: it exists so a
            // later block DUPLICATING this one can find it, and a duplicate is
            // block-sized, so it meets a grid entry long before the stride
            // matters. Indexing it densely is the cost the skip exists to
            // avoid.
            const SEAM: usize = 8;
            let head_end = last_hashable.min(range_start + SEAM);
            for pos in range_start..head_end + 1 {
                index_at!(pos);
            }
            let tail_start = last_hashable.saturating_sub(SEAM).max(range_start);
            for pos in tail_start..last_hashable + 1 {
                index_at!(pos);
            }
        }
        let mut pos = range_start;
        while pos <= last_hashable {
            index_at!(pos);
            // The remaining distance, not the sum: `pos + step` is what would
            // wrap when the last grid position sits within a step of the end of
            // the address space, and a wrapped `pos` re-enters the loop at a
            // small value and never leaves. `pos <= last_hashable` holds here,
            // so the subtraction cannot underflow.
            if last_hashable - pos < step {
                break;
            }
            pos += step;
        }
    }

    /// Dictionary-priming entry for the upstream zstd `dictMatchState` Fast path.
    /// Appends the pending dict slice to `history` and indexes its positions
    /// into the SEPARATE immutable dictionary table held by [`Self::dict`], NOT
    /// the main hash table. Keeping dict positions out of the main table is
    /// what lets the dual-probe kernel prefer recent-input matches (main) over
    /// dictionary matches (dict fallback), matching the upstream zstd's
    /// `prefixStart`/dict split.
    pub(crate) fn skip_matching_for_dict_prime(&mut self, dict_len: usize) {
        let block_start = self.take_staged_block();
        self.prime_dict_table_for_range(block_start, dict_len);
    }

    /// Whether the main table's slots are tagged.
    pub(crate) fn slots_tagged(&self) -> bool {
        self.hash_table.is_tagged()
    }

    /// Stops tagging the main table when a dictionary has widened the window
    /// past what a tagged slot can index. Runs before the dictionary is
    /// committed, while the table still holds nothing.
    pub(crate) fn fit_table_to_window(&mut self) {
        if self.hash_table.is_tagged() && !tagged_positions_fit(self.max_window_size) {
            self.hash_table.untag_empty();
        }
    }

    /// Copy a dictionary the history holds borrowed into its own room, before
    /// the dictionary goes away.
    pub(crate) fn release_borrowed_history(&mut self) {
        self.history.release_borrowed();
    }

    /// Moves the main table and the history out of the context's workspace, for
    /// a matcher leaving that context.
    pub(crate) fn leave_workspace(&mut self) {
        self.hash_table.leave_workspace();
        self.history.leave_workspace();
    }

    /// Drops, ahead of the next frame's layout, the history [`Self::reset`]
    /// would drop: everything but a primed dictionary it may re-borrow. The
    /// reset reads nothing else off the history, so it needs nothing kept.
    pub(crate) fn retire_history(&mut self) {
        self.history.truncate(self.committed_len());
        self.uncommitted_len = 0;
        let region = self.dict.region_len();
        let kept = if self.dict.is_primed() && region > 0 && self.history.len() >= region {
            region
        } else {
            0
        };
        self.history.truncate(kept);
    }

    /// Workspace bytes the history takes for a frame that needs `bytes` of it.
    pub(crate) fn history_workspace_bytes(&self, bytes: usize) -> usize {
        self.history.workspace_bytes(bytes)
    }

    /// Lays the history out in `workspace` for a frame that needs `bytes` of
    /// it. Runs before [`Self::reset`] lays the table out: see
    /// [`HistoryBuf::bind`].
    pub(crate) fn bind_history(
        &mut self,
        workspace: &mut crate::encoding::workspace::Workspace,
        bytes: usize,
    ) {
        self.history.bind(workspace, bytes);
    }

    /// The dictionary table's `hashLog` for the next dictionary frame: the
    /// CDict's cParams (`ZSTD_createCDict`), independent of the
    /// source-capped main table.
    pub(crate) fn set_dict_table_hash_log(&mut self, hash_log: Option<u32>) {
        // A resident table must not be re-borrowed by `reset` when the next
        // frame carries no dictionary (`None`: the frame header declares
        // none, so no output may reference the dict bytes) or resolves
        // another CDict width; drop it so the frame re-primes (or runs
        // plain) instead.
        let stale = match (self.dict.table(), hash_log) {
            (Some(_), None) => true,
            (Some(table), Some(hash_log)) => table.hash_log() != hash_log,
            (None, _) => false,
        };
        if stale {
            self.dict.invalidate();
        }
        self.dict_table_hash_log = hash_log;
    }

    /// `hashLog` of the built dictionary table, if attached. Test-only.
    #[cfg(test)]
    pub(crate) fn built_dict_table_hash_log(&self) -> Option<u32> {
        self.dict.table().map(|t| t.hash_log())
    }

    /// Mark the dict table as fully built (CDict-equivalent). Called by the
    /// driver after the final dictionary chunk has been primed, so the next
    /// frame's [`Self::prime_dict_table_for_range`] skips the re-hash while
    /// the dict bytes are still re-committed to history. Only marks when a
    /// table actually exists — a sub-8-byte dict builds no table and must
    /// re-run the (cheap, no-op) prime path each frame.
    pub(crate) fn mark_dict_primed(&mut self) {
        self.dict.mark_primed();
    }

    /// Whether the last [`Self::reset`] re-borrowed a resident dictionary (kept
    /// the dict bytes + cached dict table in place). The driver reports this up
    /// so the frame compressor skips `prime_with_dictionary` for the frame.
    pub(crate) fn dict_resident(&self) -> bool {
        self.dict_resident
    }

    /// Drop the cached dict table and its primed flag. Called by the driver
    /// when the next frame carries no dictionary, so the kernel never probes
    /// a stale dict region whose bytes are no longer re-committed.
    pub(crate) fn invalidate_dict_cache(&mut self) {
        self.dict.invalidate();
    }

    /// The `(hash_log, mls)` a dictionary table of a `dict_len`-byte
    /// dictionary is built at: the CDict's `hashLog` when the driver resolved
    /// it, else the same downsizing from the main table's width, and the main
    /// table's key width.
    fn dict_table_geometry(&self, dict_len: usize) -> (u32, u32) {
        let main_hash_log = self.hash_table.hash_log();
        let hash_log = self.dict_table_hash_log.unwrap_or_else(|| {
            crate::encoding::cparams::create_cdict_table_logs(
                main_hash_log as u8,
                main_hash_log,
                main_hash_log,
                /* uses_bt */ false,
                dict_len,
            )
            .0
        });
        (hash_log, self.hash_table.mls())
    }

    /// Attach the table a prepared dictionary of `dict_len` bytes holds, when
    /// it is what this prime would build: the geometry
    /// [`Self::dict_table_geometry`] resolves and the index floor. Returns
    /// whether it was.
    pub(crate) fn attach_shared_dict_table(
        &mut self,
        slot: &crate::encoding::dict_attach::DictIndexSlot<FastHashTable>,
        dict_len: usize,
    ) -> bool {
        let (hash_log, mls) = self.dict_table_geometry(dict_len);
        let floor = self.dict_index_floor;
        self.dict
            .attach_published(slot, |table, region_len, index_floor| {
                table.hash_log() == hash_log
                    && table.mls() == mls
                    && index_floor == floor
                    && region_len == dict_len
            })
    }

    /// Dictionary tables this matcher started. Test-only.
    #[cfg(test)]
    pub(crate) fn dict_tables_built(&self) -> usize {
        self.dict.built
    }

    /// The dictionary table this prime finished, for the prepared dictionary
    /// to hold.
    pub(crate) fn published_dict_table(
        &self,
    ) -> Option<crate::encoding::dict_attach::Published<FastHashTable>> {
        self.dict.published(self.dict_index_floor)
    }

    /// Build (or extend) the dictionary table in [`Self::dict`] over
    /// `history[range_start..]`,
    /// the freshly-appended dictionary bytes. Lazily allocates the dict table
    /// at the CDict geometry of the whole `dict_len`-byte dictionary and the
    /// main table's `mls`, so one hash keys both.
    fn prime_dict_table_for_range(&mut self, range_start: usize, dict_len: usize) {
        const HASH_READ_SIZE: usize = 8;
        let history_len = self.committed_len();
        // Record the dict/input boundary regardless of whether any position
        // is hashable (a sub-8-byte dict still bounds the input floor).
        self.dict.set_region_len(history_len);
        if self.dict.is_primed() {
            // CDict-equivalent fast path: `dict_table` was built over the
            // identical dictionary bytes on a prior frame, and those bytes
            // sit at the same absolute history positions now (the dict is
            // re-committed before this call). Skip the re-hash entirely.
            return;
        }
        if history_len < HASH_READ_SIZE {
            return;
        }
        let last_hashable = history_len - HASH_READ_SIZE;
        // The dict fill resumes at the carried-forward fill origin
        // (`next_to_update`), NOT this slice's `range_start`: a position whose
        // wide hash read straddles a slice seam is unreachable by the prior
        // slice (its `last_hashable` stopped `HASH_READ_SIZE - 1` bytes short)
        // and sits below this slice's `range_start`, yet must still be hashed
        // here. Restarting at `range_start` instead would drop those seam
        // positions and fragment a long cross-seam dict match. `next_to_update`
        // starts at the content start (`HISTORY_DRAIN_BASE == 0`, the default).
        debug_assert!(
            self.dict.next_to_update() <= range_start,
            "dict fill origin {} ran ahead of slice start {range_start}",
            self.dict.next_to_update(),
        );
        // Nothing below the index floor is indexed.
        if self.dict.next_to_update().max(self.dict_index_floor) > last_hashable {
            return;
        }
        // Size the dict table to the CDict geometry of the WHOLE dictionary
        // (upstream `ZSTD_createCDict`: `ZSTD_getCParams(level, UNKNOWN,
        // dictSize)` adjusted for a `minSrcSize` source), NOT the
        // source-capped main table nor the slice at hand: the Fast
        // dictMatchState hashes `ip` with `dictCParams->hashLog`, so the
        // occurrence a hash bucket resolves to matches upstream's. The driver
        // resolves that log from the level's CDict cParams
        // (`dict_table_hash_log`); a matcher driven without it derives the
        // same downsizing from its own table width.
        let (hash_log, mls) = self.dict_table_geometry(dict_len);
        // A retained table of another width belongs to another dictionary
        // (or geometry); rebuild from the start.
        if self
            .dict
            .table()
            .is_some_and(|t| t.hash_log() != hash_log || t.mls() != mls)
        {
            self.dict.invalidate();
            self.dict.set_region_len(history_len);
        }
        let fill_start = self.dict.next_to_update().max(self.dict_index_floor);
        self.dict
            .table_mut_or_init(|| FastHashTable::new(hash_log, mls));
        let base = self.history.as_ptr();
        let next = match self.hash_table.mls() {
            4 => self.prime_dict_table_impl::<4>(base, fill_start, last_hashable),
            5 => self.prime_dict_table_impl::<5>(base, fill_start, last_hashable),
            6 => self.prime_dict_table_impl::<6>(base, fill_start, last_hashable),
            7 => self.prime_dict_table_impl::<7>(base, fill_start, last_hashable),
            8 => self.prime_dict_table_impl::<8>(base, fill_start, last_hashable),
            _ => unreachable!("FastHashTable construction rejects mls outside 4..=8"),
        };
        self.dict.set_next_to_update(next);
    }

    /// Monomorphised per-MLS dict-table fill. `base` is a raw pointer into
    /// `self.history` (no borrow held), so mutating `self.dict_table` in the
    /// loop is sound — the loop never touches `history`, which stays put.
    /// Returns the carried-forward fill origin (the first stride position not
    /// yet processed), stored as [`DictAttach::next_to_update`] so the next
    /// committed slice resumes there with the stride phase intact.
    fn prime_dict_table_impl<const MLS: u32>(
        &mut self,
        base: *const u8,
        range_start: usize,
        last_hashable: usize,
    ) -> usize {
        let dict_table = self
            .dict
            .table_mut()
            .expect("prime_dict_table_for_range creates the table before this call");
        // Upstream `ZSTD_fillHashTableForCDict` (zstd_fast.c:16-49) fill policy,
        // replicated exactly: step by `fastHashFillStep = 3`. The step position
        // (`s`, `s+3`, ...) OVERWRITES its slot unconditionally; the two
        // intermediate positions (`s+1`, `s+2`) fill ONLY an empty slot. So a
        // bucket ends up holding the LAST step position that hashed to it, else
        // the FIRST intermediate one — the exact occurrence set C's
        // dictMatchState searches. A full every-position last-wins fill keeps a
        // different (nearer) occurrence per bucket and diverges from C's match
        // selection, which fragments C's long dict matches into several short
        // ones and inflates the offset stream (measured: small-4k-log-lines
        // level_-2 dict frame 58 B vs C's 44 B under last-wins).
        //
        // Each slot stores `(position << DICT_TAG_BITS) | tag` (upstream zstd
        // `ZSTD_SHORT_CACHE`): the slot index is the plain `dict_hash_log` hash,
        // the tag is the low `DICT_TAG_BITS` of the wider hash. `0` is the empty
        // sentinel — the dict occupies positions `1..dict_end` and the kernel
        // rejects `dict_idx < 1`. The tag lets the kernel reject a colliding
        // position without the candidate load + `MEM_read32`; tagging does NOT
        // change the slot, so the last-wins nearest-occurrence guarantee holds.
        let dict_hash_log = dict_table.hash_log();
        // The tagged hash is `hash_ptr_raw(.., dict_hash_log + DICT_TAG_BITS)`,
        // well-defined only while that width fits 32 bits. Guard it here (always-on)
        // before the unsafe fill, matching the kernel-side guards — a `hash_log > 24`
        // dict table would otherwise hash past 32 bits and write a bogus slot.
        assert!(
            dict_hash_log + DICT_TAG_BITS <= 32,
            "tagged Fast dict fill requires dict hash_log <= {} (got {dict_hash_log})",
            32 - DICT_TAG_BITS,
        );
        // Every slot packs the position into the `32 - DICT_TAG_BITS`-bit field
        // (16 MiB with an 8-bit tag). `last_hashable` bounds every position the
        // loop writes, so one check here covers the whole fill; a larger dict
        // region would truncate the high position bits and alias offsets. The
        // driver routes dicts past `MAX_FAST_ATTACH_DICT_REGION` to copy mode, so
        // in production this is a backstop the attach gate already upholds.
        assert!(
            last_hashable >> (32 - DICT_TAG_BITS) == 0,
            "dict region too large for the tagged fast-table position field \
             (last_hashable={last_hashable}, max={})",
            (1usize << (32 - DICT_TAG_BITS)) - 1,
        );
        // `fastHashFillStep` from upstream. The step loop is aligned to
        // `range_start` (our fill origin = `next_to_update`), mirroring C's
        // `ip = base + nextToUpdate` start, and stops where C does
        // (`s + step < iend + 2`, `iend == last_hashable`) so the final partial
        // group's out-of-bounds step is skipped exactly as upstream.
        const FILL_STEP: usize = 3;
        let mut s = range_start;
        while s + FILL_STEP < last_hashable + 2 {
            // Step position: unconditional overwrite (last-wins among steps).
            // SAFETY: s <= last_hashable = history_len - 8, so `base.add(s)`
            // covers >= 8 readable bytes; MLS matches the table's mls. The slot
            // `hat >> DICT_TAG_BITS < 1 << dict_hash_log` = table len.
            let hat = unsafe { hash_ptr_raw::<MLS>(base.add(s), dict_hash_log + DICT_TAG_BITS) };
            unsafe {
                dict_table.put(
                    hat >> DICT_TAG_BITS,
                    ((s as u32) << DICT_TAG_BITS) | (hat & DICT_TAG_MASK),
                )
            };
            // Intermediate positions: fill an empty slot only (first-wins).
            for p in 1..FILL_STEP {
                let pos = s + p;
                // SAFETY: pos <= s + 2 <= last_hashable (loop bound), so
                // `base.add(pos)` covers >= 8 bytes; slot < table len as above.
                let hat =
                    unsafe { hash_ptr_raw::<MLS>(base.add(pos), dict_hash_log + DICT_TAG_BITS) };
                let slot = hat >> DICT_TAG_BITS;
                if unsafe { dict_table.get(slot) } == 0 {
                    unsafe {
                        dict_table.put(
                            slot,
                            ((pos as u32) << DICT_TAG_BITS) | (hat & DICT_TAG_MASK),
                        )
                    };
                }
            }
            s += FILL_STEP;
        }
        // Upstream fills the whole dictionary in ONE stride pass; a slice
        // that ends inside a stride group hands the group's unprocessed
        // positions (`s ..= last_hashable`, at most two) to the next slice
        // by resuming at `s`, which keeps the stride phase and also reaches
        // the seam positions whose 8-byte hash read straddled this slice's
        // tail. Returning `last_hashable + 1` would drop them and shift the
        // phase by the leftover.
        s
    }
}

/// The wire offset (RFC 8878 3.1.1.5) of a plain `offset` after `literal_len`
/// literals, against the decoder's first two repeat offsets `rep`, which it
/// advances as the decoder will: repeat 1 when the offset is the repeat the
/// literal count names (`rep[0]` after literals, `rep[1]` after none), the
/// offset plus 3 otherwise. For a sequence that reaches the Fast backend's
/// report from elsewhere (a sequence producer), coded so that the scan's
/// sequences after it read the same history.
pub(crate) fn fast_wire_offset(rep: &mut [u32; 2], offset: usize, literal_len: usize) -> usize {
    let named = if literal_len == 0 { rep[1] } else { rep[0] };
    if offset == named as usize {
        if literal_len == 0 {
            rep.swap(0, 1);
        }
        1
    } else {
        *rep = [offset as u32, rep[0]];
        offset + 3
    }
}

/// The plain offset of a wire offset the Fast backend reported after
/// `literal_len` literals, against `rep`, which it advances as
/// [`fast_wire_offset`] did: the inverse of that coding.
pub(crate) fn fast_plain_offset(rep: &mut [u32; 2], off_base: usize, literal_len: usize) -> usize {
    // The Fast backend names no repeat but the one its literal count selects.
    debug_assert!(off_base == 1 || off_base > 3, "wire offset {off_base}");
    if off_base > 3 {
        let offset = off_base - 3;
        *rep = [offset as u32, rep[0]];
        offset
    } else if literal_len == 0 {
        rep.swap(0, 1);
        rep[0] as usize
    } else {
        rep[0] as usize
    }
}

/// Whether every position an owned history can reach fits a tagged slot: the
/// history drains back to one window once an append would pass twice that, so
/// it never holds more than two windows and one pending block.
fn tagged_positions_fit(max_window_size: usize) -> bool {
    max_window_size
        .checked_mul(2)
        .and_then(|band| band.checked_add(crate::common::MAX_BLOCK_SIZE as usize))
        .is_some_and(|len| len <= TAGGED_POSITION_LIMIT)
}

/// The no-dictionary scan's `window_low`: upstream zstd's `windowLow`, the
/// window's floor seen from where the block starts
/// (`ZSTD_getLowestPrefixIndex(ms, curr, windowLog)`, zstd_fast.c), not from
/// where it ends as the floor for new matches is. A repcode within one window
/// of the block's start survives into it, and the history keeps a window
/// before every block, so its source is in place. A dictionary in the window
/// keeps the floor at its start.
fn rep_window_low(
    window_low: u32,
    dict_in_window: bool,
    block_start: usize,
    advertised_window: usize,
) -> u32 {
    if dict_in_window {
        window_low
    } else {
        // Before a window of input is in, the floor is the input's start.
        (block_start.max(advertised_window) - advertised_window) as u32
    }
}

/// Run the fast scan over `history`, the block starting at `block_start`.
/// With `copied` (a buffer holding the copied dictionary's bytes and the
/// input's first ones after them, and the dictionary's length), `history` is
/// the input read in place behind that dictionary: `block_start` is an offset
/// in it and `bounds` are positions of the joined window
/// ([`super::fast_kernel::kernel::compress_block_fast_split`]). Without it,
/// `history` stands at position `origin` of the window
/// ([`super::fast_kernel::kernel::compress_block_fast`]).
#[allow(clippy::too_many_arguments)]
fn run_fast_kernel_block(
    copied: Option<(&[u8], usize)>,
    origin: usize,
    history: &[u8],
    block_start: usize,
    bounds: super::fast_kernel::kernel::PrefixBounds,
    hash_table: &mut FastHashTable,
    rep_in: [u32; 2],
    step_size: usize,
    use_cmov: bool,
    bmi2: bool,
    sink: &mut impl FastSink,
) -> [u32; 2] {
    use super::fast_kernel::kernel::compress_block_fast_split;
    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-avx2"
    )))]
    let _ = bmi2;
    // Dispatch on (mls, use_cmov, tagged): each triple monomorphises the
    // kernel hot loop independently. A table is tagged only under the cmov
    // probe (see `reset`), so the branch probe dispatches to the bare kernel
    // alone and no tagged branch-probe copy is built; the kernel asserts its
    // slot format against the table's on entry. `_` is unreachable:
    // `FastHashTable::new` rejects mls outside 4..=8 at construction.
    let mls = hash_table.mls();
    let tagged = hash_table.is_tagged();
    macro_rules! run {
        ($mls:literal, $cmov:literal, $tagged:literal) => {
            if let Some((dict, dict_len)) = copied {
                compress_block_fast_split::<$mls, $cmov, $tagged>(
                    dict,
                    dict_len,
                    history,
                    block_start,
                    bounds,
                    hash_table,
                    rep_in,
                    step_size,
                    sink,
                )
            } else {
                #[cfg(all(
                    any(target_arch = "x86", target_arch = "x86_64"),
                    feature = "kernel-avx2"
                ))]
                if bmi2 {
                    // SAFETY: `bmi2` holds only when the encoder's tier is
                    // `Avx2Bmi2`, which detection grants on a CPU with BMI2
                    // (`kernel_tier_has_bmi2`).
                    return finish_fast_block(
                        unsafe {
                            super::fast_kernel::kernel::compress_block_fast_bmi2::<
                                $mls,
                                $cmov,
                                $tagged,
                            >(
                                history,
                                origin,
                                block_start,
                                bounds,
                                hash_table,
                                rep_in,
                                step_size,
                                sink,
                            )
                        },
                        sink,
                    );
                }
                compress_block_fast::<$mls, $cmov, $tagged>(
                    history,
                    origin,
                    block_start,
                    bounds,
                    hash_table,
                    rep_in,
                    step_size,
                    sink,
                )
            }
        };
    }
    let result = match (mls, use_cmov, tagged) {
        (4, false, _) => run!(4, false, false),
        (4, true, false) => run!(4, true, false),
        (4, true, true) => run!(4, true, true),
        (5, false, _) => run!(5, false, false),
        (5, true, false) => run!(5, true, false),
        (5, true, true) => run!(5, true, true),
        (6, false, _) => run!(6, false, false),
        (6, true, false) => run!(6, true, false),
        (6, true, true) => run!(6, true, true),
        (7, false, _) => run!(7, false, false),
        (7, true, false) => run!(7, true, false),
        (7, true, true) => run!(7, true, true),
        (8, false, _) => run!(8, false, false),
        (8, true, false) => run!(8, true, false),
        (8, true, true) => run!(8, true, true),
        _ => unreachable!(
            "FastHashTable construction rejects mls outside 4..=8; \
             got mls={mls}, which means the table was bypassed",
        ),
    };
    finish_fast_block(result, sink)
}

/// The block's trailing literals reported to `sink`, and the repcodes the
/// scan leaves for the next block.
#[inline(always)]
fn finish_fast_block(
    result: super::fast_kernel::kernel::FastBlockResult,
    sink: &mut impl FastSink,
) -> [u32; 2] {
    if result.tail_literals_len > 0 {
        sink.literals(result.tail_literals_len);
    }
    result.rep
}

/// Whether the encoder's kernel tier (`select_kernel`) has BMI2. Detection
/// grants `Avx2Bmi2` only on a CPU with AVX2 and BMI2, and a capped tier
/// (`cpu_allows`) keeps the baseline build.
fn kernel_tier_has_bmi2() -> bool {
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-avx2"
    ))]
    {
        matches!(
            crate::encoding::fastpath::select_kernel(),
            crate::encoding::fastpath::FastpathKernel::Avx2Bmi2
        )
    }
    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-avx2"
    )))]
    {
        false
    }
}

/// Dictionary-primed counterpart of [`run_fast_kernel_block`]: dispatches the
/// `(mls, use_cmov)` pair to
/// [`super::fast_kernel::kernel::compress_block_fast_dict`], threading the
/// immutable `dict_table` alongside the main table. Emits any terminal tail
/// literals exactly as the no-dict helper does.
#[allow(clippy::too_many_arguments)]
fn run_fast_kernel_block_dict(
    history: &[u8],
    block_start: usize,
    bounds: super::fast_kernel::kernel::PrefixBounds,
    dict_end: u32,
    main_table: &mut FastHashTable,
    dict_table: &FastHashTable,
    rep_in: [u32; 2],
    step_size: usize,
    mls: u32,
    use_cmov: bool,
    sink: &mut impl FastSink,
) -> [u32; 2] {
    use super::fast_kernel::kernel::compress_block_fast_dict;

    macro_rules! run {
        ($mls:literal, $cmov:literal) => {
            compress_block_fast_dict::<$mls, $cmov>(
                history,
                block_start,
                bounds,
                main_table,
                dict_table,
                dict_end,
                rep_in,
                step_size,
                sink,
            )
        };
    }
    let result = match (mls, use_cmov) {
        (4, false) => run!(4, false),
        (4, true) => run!(4, true),
        (5, false) => run!(5, false),
        (5, true) => run!(5, true),
        (6, false) => run!(6, false),
        (6, true) => run!(6, true),
        (7, false) => run!(7, false),
        (7, true) => run!(7, true),
        (8, false) => run!(8, false),
        (8, true) => run!(8, true),
        _ => unreachable!("FastHashTable construction rejects mls outside 4..=8 — got mls={mls}",),
    };

    if result.tail_literals_len > 0 {
        sink.literals(result.tail_literals_len);
    }

    result.rep
}

#[cfg(test)]
mod tests;
