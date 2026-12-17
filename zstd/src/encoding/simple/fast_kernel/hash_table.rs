//! Flat `Vec<u32>` hash table used by the upstream zstd-shape Fast strategy
//! match-finder. Direct port of `ZSTD_hash4`/`ZSTD_hash5`/`ZSTD_hash6`/
//! `ZSTD_hash7`/`ZSTD_hash8` from
//! `lib/compress/zstd_compress_internal.h` — multiply-shift on the first
//! `mls` bytes of the suffix at `ptr`, keyed into a power-of-two table
//! sized `1 << hash_log` entries.

use alloc::vec;

use crate::encoding::util::hash_top_bits;
use crate::encoding::workspace::{Table, Workspace, region_bytes};

/// Upstream zstd `ZSTD_HASHLOG_MAX` (`lib/zstd.h`). The cap applies uniformly
/// across all five `mls` instantiations (`mls ∈ {4, 5, 6, 7, 8}`): even
/// though `mls >= 5` widens the hash to a `u64` reduction, the Fast
/// strategy's per-level `hashLog` is sourced from the upstream zstd's
/// `ZSTD_defaultCParameters` table where the maximum is `14` (level 1,
/// `srcSize > 256 KB`), and the user-tunable upper bound is `30`.
/// Enforcing this in the constructor catches misuse before the first
/// `hash_ptr` would otherwise panic on the `(32 - hash_log)` /
/// `(64 - hash_log)` shift.
const ZSTD_HASHLOG_MAX: u32 = 30;

/// Upstream zstd multiplicative hash constants — exact bit-for-bit match with
/// `lib/compress/zstd_compress_internal.h` so the table-keying behaviour
/// stays identical to the reference encoder.
/// Non-allocating parameter validation shared by [`FastHashTable::new`] and
/// the constructor-accept-path tests. Extracted so tests can prove the
/// `(1..=ZSTD_HASHLOG_MAX, 4..=8)` accept band without forcing a
/// `1 << ZSTD_HASHLOG_MAX` allocation (≈4 GiB at `ZSTD_HASHLOG_MAX = 30`,
/// well above per-test memory budgets on CI runners). Panics with the
/// same messages the [`FastHashTable::new`] doc-comment cites.
fn validate_params(hash_log: u32, mls: u32) {
    assert!(
        (1..=ZSTD_HASHLOG_MAX).contains(&hash_log),
        "hash_log must be in 1..={ZSTD_HASHLOG_MAX} for upstream zstd-compatible Fast hashing (got {hash_log}); \
         the lower bound prevents a full-word-width shift in hash_ptr, the upper bound is upstream zstd's ZSTD_HASHLOG_MAX",
    );
    assert!(
        (4..=8).contains(&mls),
        "ZSTD Fast strategy only supports mls 4..=8 (got {mls})",
    );
}

/// Short-cache tag width (upstream zstd `ZSTD_SHORT_CACHE_TAG_BITS`,
/// `zstd_compress_internal.h`). A tagged slot packs `(position << TAG_BITS) |
/// tag`, the tag being the low bits of a `hash_log + TAG_BITS`-wide hash whose
/// top `hash_log` bits are exactly the untagged slot index. A probe whose tag
/// differs is rejected without loading the candidate's bytes, which is a random
/// access into the window.
pub(crate) const TAG_BITS: u32 = 8;
pub(crate) const TAG_MASK: u32 = (1 << TAG_BITS) - 1;

/// Positions a tagged slot can hold: what is left of a `u32` beside the tag.
pub(crate) const TAGGED_POSITION_LIMIT: usize = 1 << (32 - TAG_BITS);

const PRIME_4_BYTES: u32 = 0x9E3779B1;
const PRIME_5_BYTES: u64 = 889_523_592_379;
const PRIME_6_BYTES: u64 = 227_718_039_650_203;
const PRIME_7_BYTES: u64 = 58_295_818_150_454_627;
const PRIME_8_BYTES: u64 = 0xCF1BBCDCB7A56463;

/// Flat hash table indexed by `hash_ptr(ptr, hash_log, mls)`. Entries
/// store absolute positions into the encoder's flat history buffer
/// (matches upstream zstd's `U32* hashTable` with `base + matchIdx` lookup).
/// Sentinel `0` is fine because position `0` either belongs to the
/// initial prefix (where the `+= (ip0 == prefixStart)` adjustment at
/// loop entry skips it) or is below `prefixStartIndex` and filtered by
/// the in-range check.
pub(crate) struct FastHashTable {
    /// In the context's workspace for the live table; an allocation of its own
    /// for a dictionary table or a snapshot copy.
    table: Table<u32>,
    /// Upstream zstd `hash_log` — number of bits the hash output is reduced to.
    hash_log: u32,
    /// Upstream zstd `mls` — minimum match length used as the hash input width.
    /// Valid range `4..=8`; the kernel monomorphises over this so it
    /// compiles to a constant inside each instantiation.
    mls: u32,
    /// Epoch bias for continue-mode frame resets (upstream zstd `ZSTD_continueCCtx`
    /// cadence): stored values are `position + bias`, and [`Self::get`]
    /// reads any entry below the current bias as the empty sentinel `0`.
    /// Advancing the bias past every previously-stored value
    /// ([`Self::advance_epoch`]) therefore invalidates the whole table
    /// without the per-frame full-table memset of [`Self::clear`].
    ///
    /// The no-dict kernel adds it to its own coordinates, as upstream's index
    /// runs on through `base` from frame to frame. Always `0` on cached dict
    /// tables.
    bias: u32,
    /// `TAG_BITS` when slots are tagged, `0` when they hold bare positions.
    tag_bits: u32,
}

impl Clone for FastHashTable {
    fn clone(&self) -> Self {
        Self {
            table: self.table.clone(),
            hash_log: self.hash_log,
            mls: self.mls,
            bias: self.bias,
            tag_bits: self.tag_bits,
        }
    }

    // Real buffer reuse: the per-frame dictionary snapshot restore
    // `clone_from`s the whole matcher, and the table is its dominant
    // allocation — copying into the retained buffer avoids a fresh
    // table-sized allocation per frame.
    fn clone_from(&mut self, source: &Self) {
        self.table.clone_from(&source.table);
        self.hash_log = source.hash_log;
        self.mls = source.mls;
        self.bias = source.bias;
        self.tag_bits = source.tag_bits;
    }
}

impl FastHashTable {
    /// Allocate the table at `1 << hash_log` entries, all initialised
    /// to the sentinel `0` position. The encoder is expected to bump
    /// the first real input position to at least `1` so the sentinel
    /// can never be confused with a valid match (the upstream zstd achieves
    /// this via `ip0 += (ip0 == prefixStart)`).
    ///
    /// # Panics
    ///
    /// Parameter-range failures:
    /// - `hash_log` outside `1..=ZSTD_HASHLOG_MAX` (upstream zstd's cap,
    ///   currently `30`). The lower bound exists because `0` would
    ///   make `hash_ptr` shift by the full word width (`32` for
    ///   mls=4, `64` for mls≥5) — UB / panic in Rust. The upper
    ///   bound is the upstream zstd's documented maximum; importantly,
    ///   even on 64-bit targets a `usize::BITS - 1` cap would still
    ///   admit `hash_log ∈ 33..=63` which is invalid for the
    ///   `mls=4` path that shifts by `32 - hash_log` (panics for
    ///   `hash_log >= 32`). Pinning to `ZSTD_HASHLOG_MAX` rejects
    ///   both invalid bands at construction time so every
    ///   subsequent `hash_ptr::<MLS>` call is safe by construction.
    /// - `mls` outside `4..=8`.
    ///
    /// Target-size / allocation failures (per-host, not per-input):
    /// - `1usize << hash_log` overflowing `usize`. Only reachable on
    ///   32-bit hosts at `hash_log >= 32` — but `validate_params`
    ///   already pins `hash_log <= ZSTD_HASHLOG_MAX = 30`, so this
    ///   path is unreachable today for the upstream zstd-compatible band.
    ///   Kept here as a tripwire if `ZSTD_HASHLOG_MAX` is ever
    ///   raised past `31`.
    /// - `entries * size_of::<u32>()` overflowing `usize`. This is
    ///   the deterministic 32-bit failure mode at `hash_log = 30`:
    ///   `1 << 30` entries × 4 bytes = 4 GiB, which is the full
    ///   32-bit address space and overflows the `usize` multiply
    ///   before `vec![]` is even called. The `checked_mul` guard
    ///   surfaces this as a clear panic instead of the opaque
    ///   `Vec`-internal capacity-overflow message.
    /// - Global allocator failure when actually allocating the
    ///   table backing storage — propagates as the standard
    ///   `Vec::with_capacity` allocation-failure panic.
    ///
    /// The first two guards fire BEFORE control reaches `vec![]`
    /// and are deterministic given the inputs and target
    /// architecture. The third bullet IS the `vec![]` allocation
    /// itself — it's the only panic that depends on runtime memory
    /// state.
    pub(crate) fn new(hash_log: u32, mls: u32) -> Self {
        validate_params(hash_log, mls);
        Self {
            table: Table::owned(vec![0u32; entry_count(hash_log)]),
            hash_log,
            mls,
            bias: 0,
            tag_bits: 0,
        }
    }

    /// Workspace bytes a table of `1 << hash_log` entries takes.
    pub(crate) fn workspace_bytes(hash_log: u32) -> usize {
        region_bytes::<u32>(entry_count(hash_log))
    }

    /// Lays the table out in the open `workspace` at `(hash_log, mls)`, its
    /// slots tagged when `tagged`. Returns `true` when it continues the
    /// previous frame's table at the same shape, contents and epoch bias
    /// intact; otherwise every entry is the empty sentinel and the bias is `0`,
    /// as [`Self::new`] leaves them.
    ///
    /// # Panics
    ///
    /// On the parameters [`Self::new`] refuses, and on a tagged table whose
    /// tagged hash would not fit a `u32`.
    pub(crate) fn bind(
        &mut self,
        workspace: &mut Workspace,
        hash_log: u32,
        mls: u32,
        tagged: bool,
    ) -> bool {
        validate_params(hash_log, mls);
        let tag_bits = if tagged { TAG_BITS } else { 0 };
        assert!(
            hash_log + tag_bits <= 32,
            "a tagged table needs hash_log <= {} (got {hash_log})",
            32 - TAG_BITS,
        );
        let same_shape = self.hash_log == hash_log && self.mls == mls && self.tag_bits == tag_bits;
        let kept = self.table.bind(workspace, entry_count(hash_log), 0);
        self.hash_log = hash_log;
        self.mls = mls;
        self.tag_bits = tag_bits;
        if kept && same_shape {
            return true;
        }
        if kept {
            // The same bytes, keyed by a different hash or in another slot
            // format: nothing in them names what the new shape would look up.
            self.table.fill(0);
        }
        self.bias = 0;
        false
    }

    /// Whether slots are tagged (see [`TAG_BITS`]).
    #[inline(always)]
    pub(crate) fn is_tagged(&self) -> bool {
        self.tag_bits != 0
    }

    /// Stops tagging, for a frame whose positions outgrow what a tagged slot
    /// holds. Only valid on a table holding nothing, which the caller asserts
    /// by calling this before the frame stores anything.
    pub(crate) fn untag_empty(&mut self) {
        debug_assert!(
            self.table.iter().all(|&slot| slot == 0),
            "untag_empty on a table that holds entries"
        );
        self.tag_bits = 0;
    }

    /// Moves the entries out of the context's workspace (see
    /// [`Table::leave_workspace`]).
    pub(crate) fn leave_workspace(&mut self) {
        self.table.leave_workspace();
    }

    /// Construct without the entry storage. Records the requested
    /// `(hash_log, mls)` and validates them, but leaves `table` empty: the
    /// first per-frame reset lays it out in the workspace at the
    /// source-size-clamped width with [`Self::bind`] (upstream zstd carves its
    /// cwksp at the resolved `hashLog` for the same reason). The matcher's
    /// reset always binds before the kernel runs, so the hot path never
    /// observes the empty state.
    pub(crate) fn new_deferred(hash_log: u32, mls: u32) -> Self {
        validate_params(hash_log, mls);
        Self {
            table: Table::empty(),
            hash_log,
            mls,
            bias: 0,
            tag_bits: 0,
        }
    }

    #[inline(always)]
    pub(crate) fn hash_log(&self) -> u32 {
        self.hash_log
    }

    #[inline(always)]
    pub(crate) fn mls(&self) -> u32 {
        self.mls
    }

    /// Heap bytes the table owns; a table in the context's workspace is
    /// counted with the workspace.
    pub(crate) fn heap_size(&self) -> usize {
        self.table.owned_bytes()
    }
}

impl crate::encoding::dict_attach::DictTableHeap for FastHashTable {
    fn heap_bytes(&self) -> usize {
        self.heap_size()
    }
}

impl FastHashTable {
    /// Clear the table back to all-sentinel. Used on encoder reset
    /// between independent frames so a stale absolute index from the
    /// previous frame can't get mistaken for a current-frame match.
    pub(crate) fn clear(&mut self) {
        // `fill(0)` lowers to a single `memset` and is significantly
        // faster than re-allocating; the table can be hundreds of KiB.
        self.table.fill(0);
        self.bias = 0;
    }

    /// Slide every stored position down by `drop_n`, the way upstream's
    /// `ZSTD_reduceIndex` does when the window moves: the table keeps naming
    /// the same bytes, and a position that named part of the dropped prefix
    /// becomes the empty sentinel.
    ///
    /// This is what a window slide costs when the caller does not rebuild the
    /// table: one pass over the table's own entries, against a pass over every
    /// byte the window kept. It also leaves the table holding exactly what it
    /// held before the slide, where a rebuild adds entries for positions the
    /// matcher had skipped and never indexed.
    ///
    /// `saturating_sub` is the semantics here, not a guard: below the bias a
    /// slot is already empty, and at or under `drop_n` the position it names is
    /// gone. Both floor at the sentinel, and both floor at the same place, so
    /// the two are one subtraction of their sum — which is what the loop does,
    /// since it runs once per table entry and both terms are fixed for the
    /// whole slide.
    pub(crate) fn reduce_indices(&mut self, drop_n: u32) {
        // Plain `+`: [`Self::advance_epoch`] keeps `bias + headroom` within the
        // slot range, the headroom being the matcher's eviction cap, and
        // `drop_n` is a length inside a history held under that cap, so the
        // sum lands at `u32::MAX` at the very most. Asserted rather than
        // assumed, because a wrap here would not fail — it would quietly
        // resurrect dropped positions.
        debug_assert!(
            self.bias.checked_add(drop_n).is_some(),
            "epoch bias {} plus a {drop_n}-byte slide overflows a stored position",
            self.bias,
        );
        // A tagged slot is `position << TAG_BITS | tag`: subtracting the shifted
        // count moves the position and keeps the tag, and a position at or
        // under the count floors to a slot that is empty or names position 0,
        // which the kernels' `prefix_start_index >= 1` rejects. A tagged table's
        // biased positions stay under `TAGGED_POSITION_LIMIT`, so the shift
        // cannot overflow.
        let correction = (self.bias + drop_n) << self.tag_bits;
        for slot in self.table.iter_mut() {
            *slot = slot.saturating_sub(correction);
        }
        self.bias = 0;
    }

    /// Continue-mode frame reset (upstream zstd `ZSTD_continueCCtx` cadence): keep
    /// the table contents and advance the epoch bias past every entry the
    /// previous frame stored, so all of them read back as the empty
    /// sentinel via [`Self::get`]'s epoch filter — no full-table memset.
    ///
    /// `span` must be at least the largest unbiased position stored since the
    /// last clear/advance (the caller passes its history high-water mark), and
    /// `headroom` bound what the coming frame can store. Falls back to a real
    /// [`Self::clear`] when those positions would no longer fit a slot.
    pub(crate) fn advance_epoch(&mut self, span: u32, headroom: usize) {
        let limit = if self.is_tagged() {
            TAGGED_POSITION_LIMIT as u64
        } else {
            u64::from(u32::MAX)
        };
        let advanced = u64::from(self.bias) + u64::from(span);
        if advanced + headroom as u64 <= limit {
            self.bias = advanced as u32;
        } else {
            self.clear();
        }
    }

    /// Upstream zstd-parity `ZSTD_hashPtr` — multiply-shift hash over the first
    /// `mls` bytes at `ptr`, output reduced to `hash_log` bits, or to
    /// `hash_log + TAG_BITS` on a tagged table (the form [`Self::get`] and
    /// [`Self::put`] take).
    ///
    /// # Safety
    ///
    /// **Readable-bytes contract on `ptr`:**
    /// - `MLS == 4`: at least **4** readable bytes (a `u32` load).
    /// - `MLS >= 5`: at least **8** readable bytes — every mls ∈ {5,
    ///   6, 7, 8} path performs an unaligned `u64::read_unaligned`
    ///   and shifts off the unused top bits, so the underlying load
    ///   is always 8 bytes wide regardless of `mls`. Promising only
    ///   `mls` readable bytes for `mls ∈ {5,6,7}` would leave the
    ///   trailing 8-mls bytes of the u64 read past the caller's
    ///   range — UB.
    ///
    /// The kernel satisfies the readable-bytes promise uniformly
    /// via the `ilimit = iend - HASH_READ_SIZE` cap
    /// (`HASH_READ_SIZE = 8`), mirroring upstream zstd's same invariant.
    ///
    /// **`MLS` const-generic contract:**
    /// - `MLS` MUST equal `self.mls()`.
    /// - `MLS` MUST be in `4..=8`.
    ///
    /// Today only `debug_assert_eq!` checks the equality at runtime,
    /// so in release a mismatch silently routes to the wrong hash
    /// formula (different multiply prime, different shift width)
    /// and probes entries indexed by a different formula — garbage
    /// match candidates. Callers must guarantee both invariants
    /// before invoking `hash_ptr`. The crate-internal entry point
    /// [`crate::encoding::simple::fast_kernel::kernel::compress_block_fast`]
    /// enforces both via real `assert!`s before any `hash_ptr` call,
    /// so invocation through the kernel is safe by construction;
    /// direct callers (tests, future helpers) must uphold the
    /// contract themselves.
    #[inline(always)]
    pub(crate) unsafe fn hash_ptr<const MLS: u32>(&self, ptr: *const u8) -> u32 {
        debug_assert_eq!(MLS, self.mls, "monomorphised MLS must match table mls");
        // SAFETY: forwarded — caller upholds `hash_ptr`'s readable-bytes
        // contract; `bind` checked that the tagged width fits a `u32`.
        unsafe { hash_ptr_raw::<MLS>(ptr, self.hash_log + self.tag_bits) }
    }

    /// Hoist the table's backing slice + `hash_log` into locals for a hot
    /// loop. Binding `&mut [u32]` to a local caches the `(ptr, len)` once, so
    /// per-position `get_unchecked` / `get_unchecked_mut` don't reload the
    /// `Vec` header on every access — the optimiser otherwise conservatively
    /// re-reads it through `&mut FastHashTable` after each interior write
    /// (the "chases the Vec" reload). Pair with [`hash_ptr_raw`] so the loop
    /// never touches `self` and stays reload-free. The caller works in biased
    /// positions (see [`Self::bias`]); the slot format (tagged or not) is its
    /// monomorph, read from [`Self::is_tagged`].
    #[inline(always)]
    pub(crate) fn hot_state(&mut self) -> (&mut [u32], u32) {
        (self.table.as_mut_slice(), self.hash_log)
    }

    /// What a stored value adds to a position in this epoch.
    #[inline(always)]
    pub(crate) fn bias(&self) -> u32 {
        self.bias
    }

    /// Like [`Self::hot_state`] but also exposes the epoch `bias`, so a hot
    /// loop on a POSSIBLY-biased table (the dict-attach kernels) can hoist the
    /// backing slice + `hash_log` and apply the bias inline —
    /// `slot.saturating_sub(bias)` on read, `pos + bias` on write — exactly as
    /// [`Self::get`]/[`Self::put`] do, without
    /// re-reading the `Vec` header / `hash_log` / `bias` through `&mut self` on
    /// every access. On a bias-0 table this is identical to `hot_state` + raw
    /// access (`saturating_sub(0)` / `+ 0` fold away).
    #[inline(always)]
    pub(crate) fn hot_state_biased(&mut self) -> (&mut [u32], u32, u32) {
        debug_assert!(!self.is_tagged(), "the biased kernels read bare positions");
        (self.table.as_mut_slice(), self.hash_log, self.bias)
    }

    /// The slots of a cached dictionary table, for a scan loop to hoist once.
    /// Its words pack their own tag (`(pos << DICT_TAG_BITS) | tag`) into an
    /// untagged, never epoch-advanced table, so a probe reads them raw and
    /// skips the slot-format and bias handling of [`Self::get`].
    #[inline(always)]
    pub(crate) fn dict_slots(&self) -> &[u32] {
        debug_assert!(!self.is_tagged(), "dictionary slots carry their own tag");
        debug_assert_eq!(self.bias, 0, "a dictionary table is never epoch-advanced");
        self.table.as_slice()
    }

    /// The position stored under `hash`, or the empty sentinel `0` when the
    /// slot is empty, was stored before the last epoch advance, or (tagged)
    /// carries another tag. Bounds-check at index time is provably redundant
    /// because the slot index `hash >> tag_bits` is `< 1 << hash_log ==
    /// table.len()`; LLVM cannot infer this across the `as u32` truncation so
    /// we use `get_unchecked`.
    ///
    /// # Safety
    ///
    /// `hash` MUST be a value returned by [`Self::hash_ptr`] on this table
    /// (or on another table of the same shape).
    #[inline(always)]
    pub(crate) unsafe fn get(&self, hash: u32) -> u32 {
        let raw = unsafe { self.slot(hash) };
        if self.tag_bits != 0 {
            let tag_mask = (1 << self.tag_bits) - 1;
            return if (raw ^ hash) & tag_mask == 0 {
                (raw >> self.tag_bits).saturating_sub(self.bias)
            } else {
                0
            };
        }
        // Epoch filter: entries stored before the last `advance_epoch`
        // (raw < bias, including the all-zero sentinel) must read as the
        // empty sentinel 0 — the saturation floor IS the semantics here.
        // Compiles to sub + cmov; on bias == 0 tables (no-dict, cached
        // dict) it is the identity.
        raw.saturating_sub(self.bias)
    }

    /// Whether the slot `hash` lands on has never been written, whatever
    /// tag it would carry: the fill that writes only into still-empty slots
    /// asks this (upstream zstd `ZSTD_fillHashTableForCDict`).
    ///
    /// # Safety
    ///
    /// As [`Self::get`].
    #[inline(always)]
    pub(crate) unsafe fn slot_is_empty(&self, hash: u32) -> bool {
        (unsafe { self.slot(hash) } >> self.tag_bits).saturating_sub(self.bias) == 0
    }

    /// Direct table write of `pos` under `hash`. Same bounds reasoning as
    /// [`Self::get`].
    ///
    /// # Safety
    ///
    /// `hash` MUST be a value returned by [`Self::hash_ptr`] on this table.
    #[inline(always)]
    pub(crate) unsafe fn put(&mut self, hash: u32, pos: u32) {
        let index = (hash >> self.tag_bits) as usize;
        debug_assert!(index < self.table.len());
        // Cannot overflow: `advance_epoch` leaves room for the frame's
        // positions, under `TAGGED_POSITION_LIMIT` in a tagged table.
        debug_assert!(self.tag_bits == 0 || ((pos + self.bias) as usize) < TAGGED_POSITION_LIMIT);
        let tag_mask = (1u32 << self.tag_bits) - 1;
        let stored = ((pos + self.bias) << self.tag_bits) | (hash & tag_mask);
        // SAFETY: see method-level doc.
        unsafe {
            *self.table.get_unchecked_mut(index) = stored;
        }
    }

    /// The raw word in the slot `hash` lands on.
    ///
    /// # Safety
    ///
    /// As [`Self::get`].
    #[inline(always)]
    unsafe fn slot(&self, hash: u32) -> u32 {
        let index = (hash >> self.tag_bits) as usize;
        debug_assert!(index < self.table.len());
        // SAFETY: the caller's contract bounds the index by the table size.
        unsafe { *self.table.get_unchecked(index) }
    }
}

/// Entries of a table of `hash_log` bits.
///
/// # Panics
///
/// When `1 << hash_log` entries do not fit this target: `validate_params` caps
/// `hash_log` at `ZSTD_HASHLOG_MAX = 30`, which is still 4 GiB of `u32`s, past
/// a 32-bit address space. Surfaced here rather than as a generic allocation
/// failure.
fn entry_count(hash_log: u32) -> usize {
    let entries = 1usize.checked_shl(hash_log).unwrap_or_else(|| {
        panic!(
            "FastHashTable cannot allocate 2^{hash_log} u32 entries on this target: \
             `1usize << {hash_log}` overflows {0}-bit usize",
            usize::BITS,
        )
    });
    if entries.checked_mul(core::mem::size_of::<u32>()).is_none() {
        panic!(
            "FastHashTable cannot allocate {entries} u32 entries on this target: \
             byte size overflows {0}-bit usize",
            usize::BITS,
        );
    }
    entries
}

/// `$u * $factor` (wrapping), the factor read from memory on x86_64: a 64-bit
/// constant otherwise costs a 10-byte `movabs` (two uop-cache slots) beside
/// the multiply at every hash of the scan loop, and register pressure makes
/// the compiler rematerialise it per hash rather than keep it live.
macro_rules! mul_by_folded_prime {
    ($u:expr, $factor:expr) => {{
        #[cfg(target_arch = "x86_64")]
        {
            static FACTOR: u64 = $factor;
            let mut x: u64 = $u;
            // SAFETY: reads only the immutable static named by the operand.
            unsafe {
                core::arch::asm!(
                    "imul {x}, qword ptr [rip + {f}]",
                    x = inout(reg) x,
                    f = sym FACTOR,
                    options(pure, readonly, nostack)
                )
            };
            x
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            ($u).wrapping_mul($factor)
        }
    }};
}

/// Free-function form of [`FastHashTable::hash_ptr`] taking `hash_log`
/// explicitly so a hot loop can hoist it into a register once (via
/// [`FastHashTable::hot_state`]) instead of re-reading `self.hash_log` per
/// hash. Bit-for-bit identical to the method.
///
/// # Safety
/// Same readable-bytes contract as [`FastHashTable::hash_ptr`]: `MLS == 4`
/// needs ≥4 readable bytes at `ptr`, `MLS >= 5` needs ≥8. `hash_log` must be
/// in `1..=32`: the table's own band, widened by a slot tag the callers keep
/// within 32 bits.
#[inline(always)]
pub(crate) unsafe fn hash_ptr_raw<const MLS: u32>(ptr: *const u8, hash_log: u32) -> u32 {
    debug_assert!(
        (1..=32).contains(&hash_log),
        "hash_log {hash_log} out of 1..=32"
    );
    match MLS {
        4 => {
            // SAFETY: caller guarantees ≥4 readable bytes at ptr.
            let u = unsafe { core::ptr::read_unaligned(ptr.cast::<u32>()) }.to_le();
            u.wrapping_mul(PRIME_4_BYTES) >> (32 - hash_log)
        }
        5 => {
            // SAFETY: caller guarantees ≥8 readable bytes (wide u64 load).
            let u = unsafe { core::ptr::read_unaligned(ptr.cast::<u64>()) }.to_le();
            // `(u << s) * p == u * (p << s)` modulo 2^64.
            hash_top_bits(
                mul_by_folded_prime!(u, PRIME_5_BYTES << (64 - 40)),
                hash_log,
            )
        }
        6 => {
            // SAFETY: caller guarantees ≥8 readable bytes (u64 load).
            let u = unsafe { core::ptr::read_unaligned(ptr.cast::<u64>()) }.to_le();
            hash_top_bits(
                mul_by_folded_prime!(u, PRIME_6_BYTES << (64 - 48)),
                hash_log,
            )
        }
        7 => {
            // SAFETY: caller guarantees ≥8 readable bytes (u64 load).
            let u = unsafe { core::ptr::read_unaligned(ptr.cast::<u64>()) }.to_le();
            hash_top_bits(
                mul_by_folded_prime!(u, PRIME_7_BYTES << (64 - 56)),
                hash_log,
            )
        }
        8 => {
            // SAFETY: caller guarantees ≥8 readable bytes (full u64).
            let u = unsafe { core::ptr::read_unaligned(ptr.cast::<u64>()) }.to_le();
            hash_top_bits(mul_by_folded_prime!(u, PRIME_8_BYTES), hash_log)
        }
        _ => {
            debug_assert!(false, "unsupported MLS {MLS}");
            0
        }
    }
}

#[cfg(test)]
mod tests;
