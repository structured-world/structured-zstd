//! Upstream zstd-shape Fast strategy block compressor — port of
//! `ZSTD_compressBlock_fast_noDict_generic` from
//! `lib/compress/zstd_fast.c`. Includes the 4-cursor
//! (`ip0/ip1/ip2/ip3`) lookahead pipeline with `kSearchStrength`
//! step-doubling, repcode-at-ip2 probe, two explicit-match probes
//! per do-while iter, immediate-rep2 inner loop after match emit,
//! and both upstream zstd variants of the match-found check
//! (`ZSTD_match4Found_branch` + `ZSTD_match4Found_cmov`) selected
//! per-call via the `USE_CMOV` const generic.

use super::count::{count_forward, count_forward_dict_2segment};
use super::hash_table::{FastHashTable, TAG_BITS, TAG_MASK, TAGGED_POSITION_LIMIT, hash_ptr_raw};
use crate::encoding::Sequence;

/// Bits a slot's position is shifted by: [`TAG_BITS`] in a tagged table.
#[inline(always)]
const fn tag_shift<const TAGGED: bool>() -> u32 {
    if TAGGED { TAG_BITS } else { 0 }
}

/// Table index of a hash taken at `hash_log + tag_shift` bits.
#[inline(always)]
fn slot_index<const TAGGED: bool>(hash: u32) -> usize {
    (hash >> tag_shift::<TAGGED>()) as usize
}

/// The word stored for `pos` under `hash`.
#[inline(always)]
fn slot_value<const TAGGED: bool>(pos: usize, hash: u32) -> u32 {
    if TAGGED {
        ((pos as u32) << TAG_BITS) | (hash & TAG_MASK)
    } else {
        pos as u32
    }
}

/// The wire offset (RFC 8878 3.1.1.5) of a hashed match at `offset` after
/// `literal_len` literals, against the decoder's first two repeat offsets
/// `rep1` and `rep2`, which it advances as the decoder will: repeat 1 when the
/// offset is the repeat the literal count names (`rep1` after literals, `rep2`
/// after none), the offset plus 3 otherwise. Upstream codes every hashed match
/// as the offset plus 3 (`zstd_fast.c`); naming the repeat is the shorter code
/// (0.002-0.007% of a frame at negative levels) and costs once per match.
#[inline(always)]
pub(crate) fn hashed_off_base(
    rep1: &mut usize,
    rep2: &mut usize,
    offset: usize,
    literal_len: usize,
) -> usize {
    if literal_len != 0 && offset == *rep1 {
        return 1;
    }
    // After no literals repeat 1 names `rep2`, and the decoder swaps the two:
    // the same rotation as a new offset's.
    let names_rep2 = literal_len == 0 && offset == *rep2;
    *rep2 = *rep1;
    *rep1 = offset;
    if names_rep2 { 1 } else { offset + 3 }
}

/// Whether the Fast scans code their sequences against the decoder's repeats
/// themselves, a pair of their own beside the search's, which saves the block
/// a recoding pass. On x86 and x86_64 the pair held a register through the
/// scan loop although the loop never reads it, pushing the table base and the
/// hash shift to the stack (i686 L-1 10 KiB random 6.5% slower), so there the
/// scans code against the search's pair, as upstream does, and the block
/// encoder recodes the block once after it. On aarch64 the registers suffice
/// and the pass is the dearer of the two (z000033 L-1: 3% more time).
pub(crate) const SCAN_CODES_DECODER_REPEATS: bool =
    !cfg!(any(target_arch = "x86", target_arch = "x86_64"));

/// The wire offset of a sequence at `offset` after `literal_len` literals,
/// `hashed` or a repcode hit: against the decoder's repeats `dec1` and `dec2`
/// where the scan carries them ([`SCAN_CODES_DECODER_REPEATS`]), otherwise
/// against the search's, as upstream's store codes it (repeat 1 for the hit,
/// the offset plus 3 for a hashed match).
#[inline(always)]
fn scan_off_base(
    dec1: &mut usize,
    dec2: &mut usize,
    offset: usize,
    literal_len: usize,
    hashed: bool,
) -> usize {
    if SCAN_CODES_DECODER_REPEATS {
        hashed_off_base(dec1, dec2, offset, literal_len)
    } else if hashed {
        offset + 3
    } else {
        1
    }
}

/// The scan's window floor as a probe reads it. On i686 the loop has no
/// register for it: LLVM loaded it from its stack slot for the first probe,
/// held it across the probe's two tests, then stored it back into the same
/// slot, so every iteration's load waited on the last one's store though the
/// value never changes. Read through a volatile load from where it lives, it
/// is loaded at each probe and never stored. Elsewhere it stays a register.
#[inline(always)]
fn probe_floor(floor: &u32) -> u32 {
    if cfg!(target_arch = "x86") {
        // SAFETY: a shared reference is valid for a read.
        unsafe { core::ptr::read_volatile(floor) }
    } else {
        *floor
    }
}

/// The slot `hash` names in the table at `table`.
///
/// # Safety
/// `hash` comes from `hash_ptr_raw` at the table's width, so the slot is in it.
#[inline(always)]
unsafe fn slot_at<const TAGGED: bool>(table: *mut u32, hash: u32) -> *mut u32 {
    unsafe { table.add(slot_index::<TAGGED>(hash)) }
}

/// Whether the scan carries a bare table's slots as addresses. On i686 a
/// store or load then needs neither the table base nor the index, two stack
/// reloads each in a loop where neither stays in a register. On x86_64 both
/// stay in registers, and the carried addresses cost the random-input scan
/// about five instructions per probe (1 MiB L-1, callgrind).
const CARRY_SLOT_ADDRESS: bool = cfg!(target_arch = "x86");

/// Whether the foot of the scan body tests `ip2` once against the nearer of
/// the step's next widening and the scan's end, and makes upstream's two
/// tests only past it, in the scan of an `mls`-byte hash. The joined bound
/// pays below a 6-byte hash: on i686 the two tests apart cost the loop a stack
/// reload and a branch each (L-1 1 KiB random: 9% more cycles), and on aarch64
/// random input up to 256 KiB runs 1.2% fewer cycles. From a 6-byte hash on,
/// which the larger inputs use, the step widens at every other iteration once
/// it passes half of `K_STEP_INCR` on input with no match, so the joined bound
/// takes its slow path there and tests both again (i686 L-1 1 MiB random: 1.1%
/// more instructions; aarch64 512 KiB: 2.6% more cycles). On x86_64 the two
/// tests stay separate at every width, as upstream's.
const fn joined_step_bound(mls: u32) -> bool {
    !cfg!(target_arch = "x86_64") && mls < 6
}

/// What the scan carries for a hash's slot: the slot itself in a bare table
/// where [`CARRY_SLOT_ADDRESS`] holds. A tagged table needs the hash anyway
/// (its tag), so it keeps only that and carries nothing here, as does every
/// table where the slot is cheaper to address from the hash.
///
/// # Safety
/// As [`slot_at`].
#[inline(always)]
unsafe fn carry_slot<const TAGGED: bool>(table: *mut u32, hash: u32) -> *mut u32 {
    if TAGGED || !CARRY_SLOT_ADDRESS {
        table
    } else {
        unsafe { slot_at::<TAGGED>(table, hash) }
    }
}

/// The slot of `hash`, from what [`carry_slot`] carried for it.
///
/// # Safety
/// `carried` is [`carry_slot`] of the same `table` and `hash`.
#[inline(always)]
unsafe fn carried_slot<const TAGGED: bool>(
    table: *mut u32,
    carried: *mut u32,
    hash: u32,
) -> *mut u32 {
    if TAGGED || !CARRY_SLOT_ADDRESS {
        unsafe { slot_at::<TAGGED>(table, hash) }
    } else {
        carried
    }
}

/// Whether `entry` was stored under the same tag as `hash`; always in an
/// untagged table.
#[inline(always)]
fn tag_matches<const TAGGED: bool>(entry: u32, hash: u32) -> bool {
    !TAGGED || (entry ^ hash) & TAG_MASK == 0
}

/// The position a slot word names.
#[inline(always)]
fn slot_position<const TAGGED: bool>(entry: u32) -> u32 {
    entry >> tag_shift::<TAGGED>()
}

/// Per-iteration diagnostic tracing of the Fast kernel inner loop.
///
/// Compile-time gated by `--features kernel-trace`; runtime-gated by
/// `STRUCTURED_ZSTD_KERNEL_TRACE` env var (any non-empty value).
/// Production builds carry ZERO cost — the macro expands to a no-op
/// when the feature is off, so the hot loop never even sees the
/// `if std::env::var(..)` check.
///
/// Used by `examples/trace_fast_kernel.rs` to diff our kernel's
/// state against upstream zstd `zstd_fast.c:266-348` reasoning at every iter
/// in the first block of decodecorpus-z000033 (issue #220 ratio gap).
#[cfg(feature = "kernel-trace")]
macro_rules! ktrace {
    ($($arg:tt)*) => {
        if crate::encoding::simple::fast_kernel::kernel::kernel_trace_enabled() {
            ::std::eprintln!($($arg)*);
        }
    };
}
#[cfg(not(feature = "kernel-trace"))]
macro_rules! ktrace {
    ($($arg:tt)*) => {};
}

#[cfg(feature = "kernel-trace")]
pub(crate) fn kernel_trace_enabled() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static CACHED: AtomicU8 = AtomicU8::new(0); // 0=unknown, 1=off, 2=on
    match CACHED.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var("STRUCTURED_ZSTD_KERNEL_TRACE")
                .map(|v| !v.is_empty())
                .unwrap_or(false);
            CACHED.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// Upstream zstd `kSearchStrength` — defined in `zstd_compress_internal.h:32`
/// as `#define kSearchStrength 8`. The step-skip accelerator advances
/// the per-iteration step every `1 << (kSearchStrength - 1) = 128`
/// bytes when no matches are found, so incompressible regions skip
/// ahead faster than the linear 1-byte advance.
///
/// Issue #220 fix: previously had `SEARCH_STRENGTH = 6` (`K_STEP_INCR
/// = 32`), causing our step doubling to fire 4× more frequently than
/// upstream zstd — by ip0=1280 our step was ~40 while upstream zstd's was 12. This
/// drove the +7.43% ratio gap on decodecorpus-z000033 at Level(1)
/// Fast: cursor skipped too many positions, missing matches upstream zstd
/// found via finer-grained probing.
const SEARCH_STRENGTH: usize = 8;

/// Upstream zstd `kStepIncr = 1 << (kSearchStrength - 1) = 128` — every this-
/// many bytes of no-match scanning, the per-iteration `step` is
/// bumped by 1 (upstream zstd's `step++` at `zstd_fast.c:343`). Drives the
/// incompressible-region step acceleration.
const K_STEP_INCR: usize = 1 << (SEARCH_STRENGTH - 1);

/// Largest initial step the kernel takes; upstream zstd's is
/// `ZSTD_TARGETLENGTH_MAX + 1` (128 KiB + 1). Bounding it keeps the scan's
/// position sums from wrapping without a check per step.
const MAX_STEP_SIZE: usize = 1 << 20;

/// Upstream zstd's `kStepIncr` for the **dictMatchState** fast path
/// (`zstd_fast.c:553`) is `1 << kSearchStrength = 256` — DOUBLE the no-dict /
/// extDict value (`zstd_fast.c:234`,`:754`). The dict scan therefore ramps its
/// no-match step half as often as the plain fast scan.
const K_STEP_INCR_DICT: usize = 1 << SEARCH_STRENGTH;

/// How far past the last position it may store the borrowed-dictionary scan
/// carries its slot-coordinate cursor and step threshold: the cursor passes
/// the limit by one step, at most `MAX_STEP_SIZE` plus one ramp per
/// `K_STEP_INCR_DICT` bytes of a block, and the threshold sits at most one
/// ramp interval past the cursor. Where `usize` is 32 bits the positions a
/// window may take stop this far short of its top.
pub(crate) const SLOT_SCAN_OVERRUN: usize = MAX_STEP_SIZE
    + crate::common::MAX_BLOCK_SIZE as usize / K_STEP_INCR_DICT
    + 2 * K_STEP_INCR_DICT;

/// Upstream zstd `HASH_READ_SIZE`. The forward-progress invariant is that the
/// hash read at `ip0` MUST stay inside `[base, iend)`, so the
/// `ilimit = iend - HASH_READ_SIZE` cap is applied to the loop
/// boundary check.
const HASH_READ_SIZE: usize = 8;

/// Short-cache tag width for the dictionary hash table (upstream zstd
/// `ZSTD_SHORT_CACHE_TAG_BITS`). Each dict slot packs `(position << TAG_BITS) |
/// tag`, where `tag` is the low `TAG_BITS` of a `hashLog + TAG_BITS`-wide hash.
/// On lookup the stored tag must equal the query tag, so a colliding dict
/// position with a different tag is rejected WITHOUT the candidate load + 4-byte
/// `MEM_read32` the untagged variant pays on every collision — a speed win on
/// the dict-probe hot path. The slot index `hash >> TAG_BITS` is identical to
/// the plain `hashLog` hash, so tagging does not change which slot a position
/// lands in (only adds the collision-reject), keeping the every-position
/// last-wins fill's nearest-occurrence guarantee intact.
pub(crate) const DICT_TAG_BITS: u32 = 8;

/// Marks the path that calls it as rarely taken, so the branch into it stays
/// a branch rather than a select computed on every pass (`core::hint::
/// cold_path`, which the supported toolchains do not all have yet). Inlined
/// to nothing.
#[cold]
#[inline(always)]
fn cold() {}
pub(crate) const DICT_TAG_MASK: u32 = (1 << DICT_TAG_BITS) - 1;

/// Tagged dictionary-table lookup (upstream zstd
/// `ZSTD_compressBlock_fast_dictMatchState_generic`, zstd_fast.c:546-548).
/// Hashes `ptr` to `dict_hash_log + DICT_TAG_BITS` bits, reads slot
/// `hash >> DICT_TAG_BITS` (== the plain `dict_hash_log` hash), and returns the
/// stored dict position ONLY if the packed tag matches; otherwise `0` (the
/// never-filled sentinel — dict positions start at `1`, and the caller's
/// `dict_idx >= 1` gate rejects it). The tag check rejects collisions without a
/// candidate load.
///
/// # Safety
/// `ptr` must have the readable-bytes context `hash_ptr_raw::<MLS>` requires;
/// `dict_slots` is [`FastHashTable::dict_slots`] of a table of
/// `dict_hash_log` bits, and `dict_hash_log + DICT_TAG_BITS <= 32` so the slot
/// index stays in range.
#[inline(always)]
pub(crate) unsafe fn dict_lookup<const MLS: u32>(
    dict_slots: &[u32],
    ptr: *const u8,
    dict_hash_log: u32,
) -> u32 {
    let hat = unsafe { hash_ptr_raw::<MLS>(ptr, dict_hash_log + DICT_TAG_BITS) };
    let index = (hat >> DICT_TAG_BITS) as usize;
    debug_assert!(index < dict_slots.len());
    // SAFETY: `index` < `1 << dict_hash_log` = the slot count.
    let stored = unsafe { *dict_slots.get_unchecked(index) };
    if stored & DICT_TAG_MASK == hat & DICT_TAG_MASK {
        stored >> DICT_TAG_BITS
    } else {
        0
    }
}

/// Upstream zstd's `MEM_read32(ptr)` — unaligned native-endian 4-byte load,
/// used by the raw match probe on the hot path. The result is only
/// ever compared for equality against another `read32` of the same
/// width on the same host, so the byte ordering does not matter — both
/// sides experience the same endianness, and `a == b` holds iff the
/// underlying byte sequences match. No `.to_le()` conversion is needed
/// (upstream zstd's C `MEM_read32` is also implemented as a native-endian
/// `memcpy` for the same reason).
///
/// # Safety
///
/// `ptr` MUST point to at least 4 readable bytes.
#[inline(always)]
unsafe fn read32(ptr: *const u8) -> u32 {
    // SAFETY: caller contract.
    unsafe { core::ptr::read_unaligned(ptr.cast::<u32>()) }
}

/// Upstream zstd `ZSTD_match4Found_cmov`'s dummy buffer — 4 random-ish bytes
/// to compare against when `match_idx < prefix_start_index`. Chosen
/// so the read32 result is very unlikely to coincide with any real
/// 4-byte window from the input. Used by the cmov branchless variant
/// to avoid the unpredictable `match_idx >= prefix_start_index`
/// branch.
const CMOV_DUMMY: [u8; 4] = [0x12, 0x34, 0x56, 0x78];

/// Where the scan reads the window it indexes: the current position is always
/// in the block being matched, a candidate may lie anywhere the window
/// reaches. Upstream keeps the two cases apart the same way, `base` for the
/// prefix and `dictBase` for an external dictionary segment
/// (`ZSTD_compressBlock_fast_extDict_generic`, zstd_fast.c).
///
/// Every index is a position of the window plus the table's epoch bias.
trait ScanWindow: Copy {
    /// Address of the current-side byte at `index`.
    fn at(self, index: usize) -> *const u8;

    /// The four candidate bytes at `index`.
    ///
    /// # Safety
    /// `index` is in the window, four bytes before its end.
    unsafe fn cand_read32(self, index: usize) -> u32;

    /// [`Self::cand_read32`] when `in_range`, else the four bytes at `dummy`;
    /// the caller re-tests `in_range`, so they need only be readable.
    ///
    /// # Safety
    /// As [`Self::cand_read32`] when `in_range`; `dummy` has four readable bytes.
    unsafe fn cand_read32_or_dummy(self, index: usize, in_range: bool, dummy: *const u8) -> u32;

    /// The candidate byte at `index`.
    ///
    /// # Safety
    /// `index` is in the window.
    unsafe fn cand_byte(self, index: usize) -> u8;

    /// How far the current bytes from `cur` agree with the candidate bytes from
    /// `cand`, up to the current side's `end`.
    ///
    /// # Safety
    /// `cand < cur <= end`, all in the window.
    unsafe fn count(self, cur: usize, cand: usize, end: usize) -> usize;
}

/// Upstream's `base`: the address its index adds to, one epoch bias below the
/// data, so its index runs on from frame to frame. It lies outside the data,
/// which only a wrapping offset may start from.
#[derive(Clone, Copy)]
struct IndexBase(*const u8);

impl IndexBase {
    /// The byte at `index`, which is a position of the data plus the bias.
    #[inline(always)]
    fn add(self, index: usize) -> *const u8 {
        self.0.wrapping_add(index)
    }
}

impl ScanWindow for IndexBase {
    #[inline(always)]
    fn at(self, index: usize) -> *const u8 {
        self.add(index)
    }

    #[inline(always)]
    unsafe fn cand_read32(self, index: usize) -> u32 {
        unsafe { read32(self.add(index)) }
    }

    #[inline(always)]
    unsafe fn cand_read32_or_dummy(self, index: usize, in_range: bool, dummy: *const u8) -> u32 {
        // One address select and one load, the shape upstream's
        // `ZSTD_match4Found_cmov` has, which LLVM lowers to a `cmov`.
        let addr = if in_range { self.add(index) } else { dummy };
        unsafe { read32(addr) }
    }

    #[inline(always)]
    unsafe fn cand_byte(self, index: usize) -> u8 {
        unsafe { *self.add(index) }
    }

    #[inline(always)]
    unsafe fn count(self, cur: usize, cand: usize, end: usize) -> usize {
        unsafe { count_forward(self.add(cur), self.add(cand), self.add(end)) }
    }
}

/// A window in two buffers: a dictionary up to index `split`, then the input
/// read where it lies. Positions run on across the seam as if the input
/// followed the dictionary, which is how the decoder sees them; a candidate
/// past the seam reads the input, one before it the dictionary, and a match
/// starting in the dictionary continues into the input (upstream
/// `ZSTD_count_2segments`).
///
/// The dictionary's buffer carries the input's first [`SEAM_PAD`] bytes after
/// it, so a read of a candidate up to eight bytes before the seam (a repcode,
/// or a seam position a skipped block indexed) finds there the bytes the
/// joined window has and stays one load.
#[derive(Clone, Copy)]
struct SplitWindow {
    /// The dictionary's first byte less the bias.
    dict: *const u8,
    /// The input's first byte less `split`.
    input: *const u8,
    /// Index of the input's first byte.
    split: usize,
}

/// Bytes of the input a split window's dictionary buffer carries after the
/// dictionary: the most any candidate read before the seam, a hash read at the
/// dictionary's last position, reaches past it.
pub(crate) const SEAM_PAD: usize = HASH_READ_SIZE;

impl SplitWindow {
    /// The buffer the candidate at `index` is read from. Which one a table
    /// candidate lies in is a coin toss on input the dictionary does not
    /// describe, so it is a select, not a branch: upstream's
    /// `idxBase = idx < prefixStartIndex ? dictBase : base`.
    #[inline(always)]
    fn segment(self, index: usize) -> *const u8 {
        core::hint::select_unpredictable(index >= self.split, self.input, self.dict)
    }
}

impl ScanWindow for SplitWindow {
    #[inline(always)]
    fn at(self, index: usize) -> *const u8 {
        self.input.wrapping_add(index)
    }

    #[inline(always)]
    unsafe fn cand_read32(self, index: usize) -> u32 {
        unsafe { read32(self.segment(index).wrapping_add(index)) }
    }

    #[inline(always)]
    unsafe fn cand_read32_or_dummy(self, index: usize, in_range: bool, dummy: *const u8) -> u32 {
        let segment = self.segment(index);
        let addr = core::hint::select_unpredictable(in_range, segment.wrapping_add(index), dummy);
        unsafe { read32(addr) }
    }

    #[inline(always)]
    unsafe fn cand_byte(self, index: usize) -> u8 {
        if index >= self.split {
            unsafe { *self.input.wrapping_add(index) }
        } else {
            unsafe { *self.dict.wrapping_add(index) }
        }
    }

    #[inline(always)]
    unsafe fn count(self, cur: usize, cand: usize, end: usize) -> usize {
        if cand >= self.split {
            return unsafe { count_forward(self.at(cur), self.at(cand), self.at(end)) };
        }
        // The dictionary's remainder against the current bytes, then, if all
        // of it agreed, the input's start against what follows them.
        let first = (self.split - cand).min(end - cur);
        let agreed = unsafe {
            count_forward(
                self.at(cur),
                self.dict.wrapping_add(cand),
                self.at(cur + first),
            )
        };
        if agreed < first || cur + first == end {
            return agreed;
        }
        agreed + unsafe { count_forward(self.at(cur + agreed), self.at(self.split), self.at(end)) }
    }
}

/// Upstream zstd `ZSTD_match4Found_branch` / `ZSTD_match4Found_cmov`
/// branchless dispatch via const generic.
///
/// # Safety
///
/// - `ip` MUST point to ≥ 5 readable bytes (the kernel only calls
///   this when ip0..ip3 stay within `iend - HASH_READ_SIZE`).
/// - `base` MUST be the start of the same buffer the kernel scans.
///   For an in-window `match_idx >= prefix_start_index`,
///   `base.add(match_idx as usize)` MUST yield ≥ 4 readable bytes
///   (i.e. `match_idx + 4 <= data_len`). The kernel maintains this
///   invariant by only inserting hash-table entries for positions
///   strictly below `ilimit = data_len - HASH_READ_SIZE`, so every
///   in-range `match_idx` returned by the table is automatically
///   ≥ 4 bytes from the buffer end. See the comment block inside
///   the function body for the full derivation.
///
/// `tag_ok` is the short-cache tag check (always `true` on an untagged table):
/// a candidate it rejects is treated as out of range, so its bytes are never
/// loaded — the random window access the tag exists to skip.
#[inline(always)]
unsafe fn match_found<const USE_CMOV: bool, W: ScanWindow>(
    ip: *const u8,
    window: W,
    match_idx: u32,
    prefix_start_index: u32,
    tag_ok: bool,
) -> bool {
    // Upstream zstd-parity hot-path: the ONLY filter on the branch variant is
    // `match_idx < prefix_start_index` (rejects stale entries below
    // the current window). Two safety invariants make additional
    // bounds checks redundant:
    //
    // 1. `match_pos + 4 <= data_len`: hash table entries are only
    //    written for positions visited by the scan, which by
    //    construction stay strictly below `ilimit = data_len -
    //    HASH_READ_SIZE = data_len - 8`. So any in-window
    //    `match_idx >= prefix_start_index` satisfies `match_pos + 4
    //    < data_len`. The `prefix_start_index >= INITIAL_PREFIX_START_INDEX
    //    = 1` rule at the matcher boundary rejects the stale-zero
    //    initial entry that would otherwise alias to position 0.
    //
    // 2. `match_pos < ip_pos`: hash writes precede probes in upstream zstd's
    //    flow (writeback `hashTable[hash0] = current0` happens before
    //    `matchFound(...)` reads matchIdx). Since `current0 < ip0` at
    //    every shift step, `matchIdx <= current0_prev < ip0_now`.
    //
    // Upstream zstd `ZSTD_match4Found_branch` (`zstd_fast.c:128-141`) takes
    // the same invariants and emits exactly one prefix filter + one
    // 4-byte equality compare. The previous defensive bounds checks
    // we carried here added two extra branches per match probe —
    // and the kernel invokes `match_found` TWICE per inner-loop
    // iteration, so the savings compound to ~4 branches/iter
    // dropped on the hot path.
    let match_pos = match_idx as usize;

    // A tag mismatch leaves as a branch before anything else is computed: it
    // is the common outcome of a probe, so the branch predicts, and the
    // address select and the candidate load it skips are the work the tag
    // exists to save. Folded into `in_range` below it would save nothing.
    if !tag_ok {
        return false;
    }

    if USE_CMOV {
        // Upstream zstd cmov variant (`ZSTD_match4Found_cmov`): pick either
        // `base + match_pos` or a dummy based on the prefix filter, then
        // AND with an explicit `in_range` predicate, which makes any
        // readable dummy correct. Upstream reads a static buffer, as x86_64
        // does here (a rip-relative lea); on i686 a static's address is a GOT
        // load and a stack slot per probe, so it reads the bytes one past
        // `ip`, an address already in hand (instructions -2..-4% at L-1/L1
        // on random frames). Those bytes equal `ip`'s on a run, where the
        // out-of-window candidate then costs the second test.
        //
        // The two tests end up as branches once this is inlined, so their
        // order decides what is predicted: the bytes rarely match, and the
        // floor is the unpredictable one on a frame reading a table the last
        // frame filled. Upstream fences them apart for that reason
        // (`ZSTD_match4Found_cmov`, zstd_fast.c:119-124); written as an AND,
        // LLVM branched on the floor first and that was the scan's most
        // mispredicted branch.
        // SAFETY: both candidate addresses have ≥ 4 readable bytes
        // (`ip` has ≥ 8 by the caller's contract, so `ip + 1` has 4;
        // base+match_pos has ≥ 4 by the bounds check above).
        let in_range = match_idx >= prefix_start_index;
        let dummy = if cfg!(target_arch = "x86") {
            ip.wrapping_add(1)
        } else {
            CMOV_DUMMY.as_ptr()
        };
        if unsafe { read32(ip) != window.cand_read32_or_dummy(match_pos, in_range, dummy) } {
            return false;
        }
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
        in_range
    } else {
        // Upstream zstd branch variant (`ZSTD_match4Found_branch`): explicit
        // branch on the prefix filter. Faster when the branch is
        // strongly predictable — that's the typical Fast strategy
        // case where almost all hash table entries are within the
        // current window.
        if match_idx < prefix_start_index {
            return false;
        }
        unsafe { read32(ip) == window.cand_read32(match_pos) }
    }
}

/// Where a Fast scan stores its sequences, upstream's `ZSTD_storeSeq` target.
/// The block encoder hands the scans a cursor into its sequence buffer, so a
/// store is a write and an advance; any closure taking [`Sequence`]s is a sink
/// as well.
pub(crate) trait FastSink {
    /// One sequence: `literal_len` literals, then `match_len` bytes matched at
    /// the wire offset `off_base` (RFC 8878 3.1.1.5).
    fn triple(&mut self, literal_len: usize, off_base: usize, match_len: usize);
    /// The block's trailing literals, reported once, after its last sequence.
    fn literals(&mut self, len: usize);
}

impl<F: FnMut(Sequence)> FastSink for F {
    #[inline(always)]
    fn triple(&mut self, literal_len: usize, off_base: usize, match_len: usize) {
        self(Sequence::Triple {
            literal_len,
            offset: off_base,
            match_len,
        })
    }

    #[inline(always)]
    fn literals(&mut self, len: usize) {
        self(Sequence::Literals { len })
    }
}

/// Output of [`compress_block_fast`]: the decoder's first two repeat
/// offsets once the block's sequences are applied, plus the number of literal
/// bytes left at the tail (the caller emits these as a trailing
/// `Sequence::Literals` so the encoder pipeline can flush the block).
pub(crate) struct FastBlockResult {
    pub(crate) rep: [u32; 2],
    pub(crate) tail_literals_len: usize,
}

/// Upstream zstd-parity Fast block compressor, monomorphised over `MLS` (4..=8).
/// Each call processes one full block; produced sequences are emitted
/// via `handle_sequence` in order. The caller is responsible for
/// flushing the trailing literals (returned in `tail_literals_len`)
/// after this function returns.
///
/// # Arguments
///
/// - `data`: the full prefix history followed by the current block,
///   laid out as a single flat buffer (matches upstream zstd's `base`).
/// - `block_start`: byte offset of the current block's first byte
///   within `data`. The kernel hashes/searches only positions in
///   `[block_start, data.len())`, but matches may reach back into the
///   prefix all the way to `bounds.prefix_start_index`.
/// - `bounds: PrefixBounds`: bundle of two upstream zstd-derived absolute
///   floors (kept together so the kernel signature stays inside the
///   clippy 7-argument cap). See [`PrefixBounds`] field docs for the
///   exact semantics:
///   - `prefix_start_index`: sentinel-aware match-table filter (rejects
///     the all-zero empty-slot value at position 0).
///   - `window_low`: upstream zstd `windowLow`-equivalent absolute floor used
///     by the prologue's `max_rep` computation and the backward-extension
///     `match_pos > window_low` bound.
/// - `hash_table`: the encoder's `FastHashTable`. Mutated in place;
///   entries are absolute indices into `data`.
/// - `rep`: the decoder's first two repeat offsets at the block's start.
///   Returned in `FastBlockResult.rep` as they stand after it.
/// - `step_size`: upstream zstd `stepSize = targetLength + !(targetLength) + 1`
///   (min 2). Drives the initial step in the 4-cursor skip schedule.
/// - `sink`: where each sequence is stored, upstream zstd's `ZSTD_storeSeq`.
///
/// # Preconditions / algorithm invariants
///
/// `compress_block_fast` is a SAFE function — memory-safety holds for
/// every input that doesn't trigger one of the entry-time
/// `assert!`s (see the **Panics** section below for that list). The
/// contract below is about algorithmic correctness (correct output
/// sequences, upstream zstd-parity match coverage), not Rust memory safety.
/// Passing a smaller `data` is well-defined but the kernel falls
/// into the short-input early-return branch and emits no sequences,
/// which may not be what the caller wanted.
///
/// # Panics
///
/// Entry-time `assert!`s reject misuse loudly in every build (debug
/// AND release) rather than silently miscompressing:
/// - `block_start > data.len()` — invalidates the block range and
///   breaks the arithmetic used by both code paths: in the
///   short-input branch `tail_literals_len = data.len() -
///   block_start` underflows; in the main loop
///   `block_start + HASH_READ_SIZE` can wrap and skip the
///   short-input early-return entirely, then `base.add(ip0)`
///   reads out of bounds. Either side is a clean panic instead
///   of UB / garbage output.
/// - `data.len() > u32::MAX as usize` — the kernel stores
///   absolute positions into a u32 hash table and computes offsets
///   as u32, so larger inputs would silently truncate match indices.
/// - `MLS` outside `4..=8` — the upstream zstd's Fast strategy supports
///   only mls 4..=8; out-of-range MLS would route to a
///   non-existent hash formula.
/// - `MLS` != `hash_table.mls()` — a mismatched table layout would
///   cause the kernel to hash with the wrong formula and probe
///   entries indexed by a different formula, leading to garbage
///   match candidates.
///
/// The remaining-block length `data.len() - block_start` SHOULD be
/// at least `HASH_READ_SIZE` (8) bytes — `data` itself may be much
/// longer because it holds the prefix history before `block_start`,
/// so the slice's total size is not the relevant gate. The kernel's
/// short-input early-return (line below) compares precisely
/// `data.len() < block_start + HASH_READ_SIZE`, matching this
/// remaining-block phrasing.
///
/// The `ilimit = data.len() - HASH_READ_SIZE` cap constrains where
/// the main loop hashes and probes — i.e. it stops emitting new
/// matches once `ip0 >= ilimit`. It does NOT mean the trailing 7
/// bytes are ALWAYS literals: an in-progress forward match found at
/// `ip0 < ilimit` extends through `count_forward` and can reach all
/// the way to `iend`, leaving `tail_literals_len = 0`. The kernel
/// reports the actual number of trailing literal bytes (zero or
/// more) in `FastBlockResult.tail_literals_len`, and the caller
/// emits a terminal `Sequence::Literals` only when that value is
/// non-zero.
///
/// # Sequence emission contract
///
/// The kernel emits ONLY `Sequence::Triple` callbacks — one per
/// emitted match (repcode or explicit). A `Triple`'s `offset` is the
/// sequence's wire offset (RFC 8878 3.1.1.5) against `rep`: 1 for a
/// repcode hit (`rep[0]` after literals, `rep[1]` after none), the match
/// offset plus 3 for a hashed match, as upstream's `ZSTD_storeSeq` call
/// sites store them. `rep` must therefore be the decoder's first two repeat
/// offsets at the block's start. Each `Triple` carries the
/// literal-run that precedes the match in its `literals` field, so
/// the kernel never needs a separate `Sequence::Literals` mid-block
/// call. The trailing bytes from the last anchor to the end of
/// `data` are NOT emitted via the closure; they are accounted for
/// by `FastBlockResult.tail_literals_len`, and emitting them as
/// the terminal `Sequence::Literals` (or absorbing them however
/// the caller wants) is the caller's responsibility. This rule
/// applies UNIFORMLY across every exit branch, including the
/// short-input early-return; without that uniformity a caller
/// wrapping the kernel's output would have to special-case "did
/// the kernel already emit the tail" per branch, which is exactly
/// the inconsistency this contract removes.
/// Upstream zstd `prefixStartIndex` + `windowLow` bundled into a single
/// argument so the kernel signature stays within the 7-arg clippy
/// budget. Both fields are u32 absolute positions in the flat
/// history buffer; see [`compress_block_fast`] doc for which path
/// uses which.
#[derive(Clone, Copy)]
pub(crate) struct PrefixBounds {
    /// Sentinel-aware floor for the hash-table `match_idx` filter
    /// (`match_found::<USE_CMOV>` rejects `match_idx <
    /// prefix_start_index`). Caller is expected to maintain
    /// `prefix_start_index >= 1` so the all-zero empty-slot value
    /// can't be confused with a valid match at position 0.
    pub prefix_start_index: u32,
    /// Upstream zstd `windowLow` analogue — the absolute floor of in-window
    /// positions, equals 0 at block 0 / pre-eviction blocks and
    /// advances as the window slides. Drives the prologue's
    /// `max_rep = ip0 - window_low` computation AND the backward-
    /// extension `match_pos > window_low` bound (both paths upstream zstd
    /// expresses against `prefixStart` directly, NOT against a
    /// sentinel-1 floor).
    pub window_low: u32,
}

///
/// `TAGGED` selects the slot format of `hash_table` (see
/// [`FastHashTable::is_tagged`]); the caller dispatches on it.
///
/// Each monomorph is a function of its own, as upstream zstd generates one per
/// (mls, cmov) (`zstd_fast.c`, `ZSTD_GEN_FAST_FN`): inlined into the dispatcher,
/// every combination shares one frame and one register allocation, and the
/// scan loop spills on a 32-bit target.
///
/// `data` stands at position `origin` of the window (0 for a window that
/// starts with it): positions, the table's and `bounds` included, count from
/// the window's start, and `block_start` is an offset in `data`. Nothing
/// before `data` is read, so `bounds` must keep every candidate at or past
/// `origin`. A frame whose dictionary has left the window scans the rest of
/// its input this way (upstream zstd `ZSTD_checkDictValidity` drops the
/// dictionary and `ZSTD_compressBlock_fast` runs in place of the extDict
/// kernel).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_block_fast<const MLS: u32, const USE_CMOV: bool, const TAGGED: bool>(
    data: &[u8],
    origin: usize,
    block_start: usize,
    bounds: PrefixBounds,
    hash_table: &mut FastHashTable,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    compress_block_fast_impl::<MLS, USE_CMOV, TAGGED>(
        data,
        origin,
        block_start,
        bounds,
        hash_table,
        rep,
        step_size,
        sink,
    )
}

/// [`compress_block_fast`] built with BMI2, for a CPU the encoder's tier
/// says has it: the scan's hash shift (`shrx`) then takes any register, where
/// the baseline shift needs `%cl` and spills it in the register-saturated
/// scan loop.
///
/// # Safety
/// The CPU must support BMI1 and BMI2.
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    feature = "kernel-avx2"
))]
#[target_feature(enable = "bmi1,bmi2")]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn compress_block_fast_bmi2<
    const MLS: u32,
    const USE_CMOV: bool,
    const TAGGED: bool,
>(
    data: &[u8],
    origin: usize,
    block_start: usize,
    bounds: PrefixBounds,
    hash_table: &mut FastHashTable,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    compress_block_fast_impl::<MLS, USE_CMOV, TAGGED>(
        data,
        origin,
        block_start,
        bounds,
        hash_table,
        rep,
        step_size,
        sink,
    )
}

/// The body of [`compress_block_fast`], inlined into each build of it.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn compress_block_fast_impl<const MLS: u32, const USE_CMOV: bool, const TAGGED: bool>(
    data: &[u8],
    origin: usize,
    block_start: usize,
    bounds: PrefixBounds,
    hash_table: &mut FastHashTable,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    // Every read lies at or past the window floor, so none reaches before
    // `data` when the floor is past `origin`.
    assert!(
        origin == 0 || bounds.window_low as usize >= origin,
        "a scan from position {origin} needs its window floor ({}) at or past it",
        bounds.window_low,
    );
    let window = IndexBase(
        data.as_ptr()
            .wrapping_sub(hash_table.bias() as usize + origin),
    );
    let data_len = origin
        .checked_add(data.len())
        .expect("a window's length fits a usize");
    fast_scan::<MLS, USE_CMOV, TAGGED, _>(
        window,
        data_len,
        origin + block_start,
        bounds,
        hash_table,
        rep,
        step_size,
        sink,
    )
}

/// [`compress_block_fast`] over a window in two buffers: the dictionary's
/// `dict_len` bytes at the front of `dict`, which carries the input's first
/// [`SEAM_PAD`] bytes after them, then the input `input` read in place, so a
/// frame that copies its dictionary's index into its table scans the input
/// without copying it behind the dictionary (upstream
/// `ZSTD_compressBlock_fast_extDict_generic`). Every
/// position, the table's included, counts as if the input followed the
/// dictionary: `block_start` is the block's offset in `input`, and `bounds`
/// are positions of the joined window. The parse is the one
/// [`compress_block_fast`] takes over the two buffers joined.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_block_fast_split<
    const MLS: u32,
    const USE_CMOV: bool,
    const TAGGED: bool,
>(
    dict: &[u8],
    dict_len: usize,
    input: &[u8],
    block_start: usize,
    bounds: PrefixBounds,
    hash_table: &mut FastHashTable,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    // `dict` is the dictionary's `dict_len` bytes and the input's first ones
    // after them (`SEAM_PAD`, or the whole input when it is shorter): every
    // read before the seam stays in that buffer.
    let pad = input.len().min(SEAM_PAD);
    assert!(
        dict_len >= 1
            && dict_len
                .checked_add(pad)
                .is_some_and(|end| end <= dict.len()),
        "a split window needs a dictionary of {dict_len} bytes and {pad} of the input after it, \
         got {} bytes",
        dict.len(),
    );
    debug_assert_eq!(
        &dict[dict_len..dict_len + pad],
        &input[..pad],
        "the bytes after the dictionary are the input's first"
    );
    let bias = hash_table.bias() as usize;
    let split = dict_len + bias;
    let window = SplitWindow {
        dict: dict.as_ptr().wrapping_sub(bias),
        input: input.as_ptr().wrapping_sub(split),
        split,
    };
    let joined_len = dict_len
        .checked_add(input.len())
        .expect("a window's length fits a usize");
    fast_scan::<MLS, USE_CMOV, TAGGED, _>(
        window,
        joined_len,
        dict_len + block_start,
        bounds,
        hash_table,
        rep,
        step_size,
        sink,
    )
}

/// The 4-cursor scan of [`compress_block_fast`] over any [`ScanWindow`] of
/// `data_len` bytes, the block starting at `block_start`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn fast_scan<const MLS: u32, const USE_CMOV: bool, const TAGGED: bool, W: ScanWindow>(
    base: W,
    data_len: usize,
    block_start: usize,
    bounds: PrefixBounds,
    hash_table: &mut FastHashTable,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    // Everything below counts in upstream's index: a position of the window
    // plus the table's bias, so what earlier frames stored lies under the floor
    // and a frame neither clears the table nor carries a second coordinate.
    let bias = hash_table.bias() as usize;
    let prefix_start_index = bounds.prefix_start_index + bias as u32;
    let window_low = bounds.window_low + bias as u32;
    // Upstream zstd's `stepSize = targetLength + !(targetLength) + 1`
    // (min 2). Callers must pass >= 2; values larger than 2 drive
    // the kernel's acceleration gradient on negative levels.
    // Validated in release builds too: `compress_block_fast` is a
    // safe `pub(crate)` boundary, so any direct caller bypassing
    // `FastKernelMatcher::with_params` / `reset` must not silently
    // mis-iterate the loop cadence on a mis-typed step. The
    // once-per-block branch is negligible relative to the per-block
    // hash/probe work that follows.
    assert!(
        (2..=MAX_STEP_SIZE).contains(&step_size),
        "Fast kernel requires step_size in 2..={MAX_STEP_SIZE} (got {step_size}); \
         the upstream zstd formula clamps to a min of 2",
    );
    // Real runtime check (not debug_assert) — MLS is a const-generic
    // so the wrong value would compile, and a mismatched table at the
    // call site would silently hash/probe with the wrong layout in
    // release: `compress_block_fast::<5, false>(..., &mut
    // FastHashTable::new(_, 4), ...)` would route to the mls=5 hash
    // formula but read entries indexed by the mls=4 hash → garbage
    // match candidates, mis-compression instead of a clean failure.
    // The `(4..=8).contains(&MLS)` check is logically redundant given
    // the `_ => debug_assert!(false)` arm in `FastHashTable::hash_ptr`,
    // but stating it here surfaces the contract at the call site of
    // the entry point and produces a clearer panic message than the
    // hash-table-internal one.
    assert!(
        (4..=8).contains(&MLS),
        "Fast kernel only supports MLS in 4..=8 (got {MLS})",
    );
    assert_eq!(
        MLS,
        hash_table.mls(),
        "compress_block_fast<{MLS}> called with hash_table whose mls = {}; \
         the table's hash formula must match the kernel's monomorphised mls",
        hash_table.mls(),
    );
    // Real runtime checks (not debug_assert) — both run in every
    // build because they catch distinct failure modes:
    //
    // `block_start > data.len()` is a memory-safety risk: it would
    // wrap `block_start + HASH_READ_SIZE` in the short-input guard
    // below, skip the early return, and proceed into the main loop
    // with an out-of-bounds ip0 → OOB read via `base.add(ip0)`.
    //
    // `data.len() > u32::MAX` is an algorithmic-correctness risk:
    // the kernel stores absolute positions into a u32 hash table
    // (`ip0 as u32`) and computes offsets as u32 (`offset as u32`).
    // For inputs above 4 GiB the silent truncation would corrupt
    // match indices and repcode offsets — every downstream pointer
    // read still stays in-bounds (we re-bound by `data.len()`
    // before any dereference), so it's not memory-unsafe, but the
    // emitted sequences would reference wrong positions and the
    // decoder would produce wrong output. Surfacing the bound at
    // entry turns this into a loud assertion instead of silent
    // miscompression.
    assert!(
        block_start <= data_len,
        "block_start ({block_start}) must not exceed the window's {data_len} bytes",
    );
    assert!(
        data_len + bias <= u32::MAX as usize,
        "FastKernel does not support a window of {data_len} bytes + bias ({bias}) > u32::MAX ({}); \
         the kernel stores absolute positions in a u32 hash table and \
         u32 offset codes, so larger inputs would silently truncate",
        u32::MAX,
    );
    assert_eq!(
        TAGGED,
        hash_table.is_tagged(),
        "compress_block_fast called with a table in the other slot format",
    );
    // A tagged slot holds positions below `TAGGED_POSITION_LIMIT`, and every
    // position stored is below `data.len()`.
    assert!(
        !TAGGED || data_len + bias <= TAGGED_POSITION_LIMIT,
        "a tagged table cannot hold positions of a {data_len}-byte window at bias {bias}",
    );

    // Block too short to do any matching — report the whole block
    // as trailing literals without emitting anything. Upstream zstd mirrors
    // the same shape via the `_cleanup` path (`anchor = istart`,
    // returns `iend - anchor`). The caller emits the
    // `Sequence::Literals` wrapper per the contract above; we don't
    // double-emit here.
    if data_len < block_start + HASH_READ_SIZE {
        return FastBlockResult {
            rep,
            tail_literals_len: data_len - block_start,
        };
    }

    let iend_addr = data_len + bias;
    let ilimit = iend_addr - HASH_READ_SIZE;

    let mut anchor: usize = block_start + bias;
    // Upstream zstd: `ip0 += (ip0 == prefixStart);`. Equivalent in flat-buffer
    // terms is to ensure ip0 isn't at the absolute zero position
    // (where the sentinel could be confused with a valid match).
    let mut ip0: usize = anchor + usize::from(block_start == 0);

    // The repcodes are carried as `usize`, the width they are used at, so the
    // scan holds one register per repcode rather than a `u32` for the zero
    // test and its widened copy for the address. They leave as `u32` again:
    // an offset is below `data.len() <= u32::MAX`.
    let mut rep_offset1 = rep[0] as usize;
    let mut rep_offset2 = rep[1] as usize;
    // The two above are the search's repeats, rotated on every hashed match
    // as upstream rotates them; these are the decoder's, which the sequences
    // are coded against (`hashed_off_base`) and which the block hands on where
    // the scan carries them (`SCAN_CODES_DECODER_REPEATS`). They part when a
    // hashed match equals the repeat its literal count names.
    let mut dec_rep1 = rep[0] as usize;
    let mut dec_rep2 = rep[1] as usize;
    // Upstream zstd drops a repcode out of range for the current block from
    // the search and restores it at `_cleanup` (`zstd_fast.c:240-244`); the
    // decoder never dropped it. Where the scan reports the search's pair, it
    // restores them the same way.
    let mut offset_saved1: usize = 0;
    let mut offset_saved2: usize = 0;
    {
        // Upstream zstd (`zstd_fast.c:240-244`): `maxRep = curr - windowLow`.
        // `windowLow` is the absolute floor of in-window positions
        // (= 0 at block 0). It is NOT `prefixStartIndex` — upstream zstd's
        // `prefixStartIndex == windowLow` in the canonical fast path,
        // but our `prefix_start_index` carries the sentinel-1 floor
        // for hash-filter purposes. Using `prefix_start_index` here
        // would zero `rep_offset1 = 1` at block 0 (ip0=1 →
        // max_rep=0; 1>0), disabling rep-at-ip2 for the entire first
        // block — see the `block_zero_prologue_preserves_default_rep_offset_one`
        // regression test in `fast_matcher.rs`.
        let max_rep = (ip0 as u32).saturating_sub(window_low) as usize;
        if rep_offset2 > max_rep {
            offset_saved2 = rep_offset2;
            rep_offset2 = 0;
        }
        if rep_offset1 > max_rep {
            offset_saved1 = rep_offset1;
            rep_offset1 = 0;
        }
    }

    // Step-skip state: upstream zstd's `step = stepSize` (`targetLength + 1`
    // = 2 for Fast strategy with `targetLength == 0`). The 4-cursor
    // loop walks ip0/ip1 = ip0 + 1 adjacent + ip2/ip3 at `step` gap.
    // `next_step` is the absolute position where step doubles next;
    // upstream zstd increments by `kStepIncr = 1 << (kSearchStrength - 1)`.
    let mut step: usize = step_size;
    let mut next_step: usize = ip0 + K_STEP_INCR;

    // 4-cursor upstream zstd port. Outer `'restart` loop matches upstream zstd's
    // `_start:` reentry: every emitted match `goto _start`s back
    // here for a fresh setup. The inner `do-while` walks ip0..ip3
    // with hash precomputation, repcode-at-ip2 probe, two explicit-
    // match probes (at ip0 then at the shifted ip0), and a step-
    // doubling cadence.
    ktrace!(
        "ENTER block_start={} ip0_initial={} ilimit={} window_low={} prefix={} rep1={} rep2={} step={} mls={}",
        block_start,
        ip0,
        ilimit,
        window_low,
        prefix_start_index,
        rep_offset1,
        rep_offset2,
        step_size,
        MLS,
    );
    // Hoist the hash table's backing slice + hash_log into locals so the hot
    // loop's `get`/`put`/hash compute don't re-read the `Vec` header / the
    // `hash_log` field through `&mut FastHashTable` on every access (see
    // `FastHashTable::hot_state`). The table is fixed-size for the frame, so
    // the slice ptr stays valid for the whole loop. Every access below goes
    // through the one raw pointer, so carried slot pointers stay valid.
    let (table, hlog) = hash_table.hot_state();
    let table = table.as_mut_ptr();
    // A tagged table hashes `TAG_BITS` wider: the top `hlog` bits are the
    // slot, the rest the tag.
    let hlog = hlog + tag_shift::<TAGGED>();
    'restart: while ip0 < ilimit {
        // On x86_64 the four-byte key scan otherwise keeps the table base in a
        // stack slot from the function's entry and reloads it twice per
        // iteration, the allocator's choice over the whole function. An empty
        // asm defines it again at every restart, so the scan holds a value
        // whose life starts here and fits a register.
        #[cfg(target_arch = "x86_64")]
        let table = if MLS == 4 {
            let mut fresh = table;
            // SAFETY: an empty template; it reads and writes no memory.
            unsafe {
                core::arch::asm!(
                    "/* {0} */",
                    inout(reg) fresh,
                    options(nomem, nostack, preserves_flags)
                )
            };
            fresh
        } else {
            table
        };
        // _start: setup. ip0 already positioned; derive ip1/ip2/ip3
        // from current step. If even ip3 is past ilimit, the loop
        // can't make forward progress on this iteration — drain to
        // the cleanup path below. The sums cannot wrap: a position is
        // below `data.len() <= isize::MAX` and `step` below
        // `MAX_STEP_SIZE + data.len() / K_STEP_INCR + 1`, together under
        // `usize::MAX`.
        debug_assert!(
            step <= MAX_STEP_SIZE + data_len / K_STEP_INCR + 1,
            "scan step {step} past the bound that keeps position sums from wrapping"
        );
        // Upstream zstd's four cursors are two pairs of adjacent positions,
        // `ip1 == ip0 + 1` and `ip3 == ip2 + 1`, at every iteration boundary,
        // so the scan carries only `ip0` and `ip2` and derives the others
        // where they are used: rotating four cursors through registers costs
        // a move per cursor per half-iteration.
        let mut ip2 = ip0 + step;
        if ip2 + 1 > ilimit {
            break;
        }
        // Where [`joined_step_bound`] holds: the nearer of the two positions
        // the foot of the body tests `ip2` against, the step's next widening
        // and the scan's end.
        let mut bound = next_step.min(ilimit);
        // Hash precomputation for ip0 + ip1 (upstream zstd lines 261-262).
        // SAFETY: ip0, ip1 < ilimit = iend - 8, so ≥ 8 readable
        // bytes at each `base + ip*`. MLS ≤ 8 matches hash_ptr's
        // contract.
        let mut hash0 = unsafe { hash_ptr_raw::<MLS>(base.at(ip0), hlog) };
        let mut hash1 = unsafe { hash_ptr_raw::<MLS>(base.at(ip0 + 1), hlog) };
        let mut slot0 = unsafe { carry_slot::<TAGGED>(table, hash0) };
        let mut slot1 = unsafe { carry_slot::<TAGGED>(table, hash1) };
        // The slot word probed for the current ip0, tagged or bare.
        let mut match_idx = unsafe { *carried_slot::<TAGGED>(table, slot0, hash0) };
        ktrace!(
            "OUTER ip0={} ip1={} ip2={} ip3={} step={} hash0={} hash1={} match_idx={} rep1={} rep2={}",
            ip0,
            ip0 + 1,
            ip2,
            ip2 + 1,
            step,
            hash0,
            hash1,
            match_idx,
            rep_offset1,
            rep_offset2
        );

        // Inner do-while body. On any match, break out with the
        // `MatchFound` enum carrying the match coordinates; the
        // post-loop block handles backward/forward extension + emit.
        enum MatchFound {
            Rep {
                new_ip: usize,
                match0: usize,
                m_len: usize,
                // Upstream zstd's `current0` — position of the LAST hash
                // writeback before the rep was found. For the
                // rep-at-ip2 path that's the iter-start ip0 (the
                // writeback at the top of the do-while body).
                // Used post-emit to insert hash at `current0 + 2`
                // (upstream zstd zstd_fast.c:407). Captured BEFORE the
                // backward-extension decrement so it doesn't
                // collapse onto new_ip for rep matches.
                current0: usize,
            },
            Explicit {
                new_ip: usize,
                match_idx: u32,
                // Same role as `current0` on the Rep variant: the
                // position of the LAST writeback before the match.
                // Path 1 (probe at iter-start ip0) → current0 == ip0;
                // path 2 (probe at shifted ip0) → current0 == shifted
                // ip0. Identical to new_ip for explicit since
                // explicit emits don't decrement new_ip pre-emit.
                current0: usize,
            },
        }
        // SAFETY of every slot access below: `slot0`/`slot1` are
        // `carry_slot` of `hash0`/`hash1`, kept in step with them; a hash comes
        // from hash_ptr ⇒ in-bounds; ip0 ≤ u32::MAX by the entry-point cap.
        // Place the scan loop's body at a fixed offset in its 4 KiB page, so
        // its branches keep the same low address bits (and so the same branch
        // predictor entries) wherever the function lands. The compiler enters
        // the rotated loop through a 2-byte jump and aligns the body to 16
        // after it, so the body starts 16 bytes past the label below. The
        // padding is jumped over, never executed.
        #[cfg(target_arch = "x86_64")]
        if MLS == 4 {
            unsafe {
                core::arch::asm!(
                    "jmp 2f",
                    ".p2align 12, 0xcc",
                    ".skip 0x520, 0xcc",
                    "2:",
                    options(nomem, nostack, preserves_flags)
                )
            };
        } else {
            unsafe {
                core::arch::asm!(
                    "jmp 2f",
                    ".p2align 12, 0xcc",
                    ".skip 0x470, 0xcc",
                    "2:",
                    options(nomem, nostack, preserves_flags)
                )
            };
        }
        let found: Option<MatchFound> = loop {
            // Writeback hash for ip0 (upstream zstd line 272), before the rep
            // probe so the table holds ip0 even when the match is the rep at ip2.
            ktrace!("PUT hash0={} pos={} (iter-start)", hash0, ip0);
            unsafe {
                *carried_slot::<TAGGED>(table, slot0, hash0) = slot_value::<TAGGED>(ip0, hash0)
            };

            // Repcode-at-ip2 check (upstream zstd `zstd_fast.c:270`). Upstream
            // joins the two tests with a bitwise and; here a zero repcode
            // leaves before either load. It stays zero until the block's first
            // match, so the branch predicts, and on input with no match (a
            // random block) it skips both loads at every position, where the
            // joined form cost 18% more instructions at negative levels.
            // SAFETY: ip2 < ilimit ⇒ ≥ 4 readable bytes at ip2; with
            // rep_offset1 > 0 the prologue, which drops a repeat reaching past
            // the window from the search, keeps `ip2 - rep_offset1` inside it.
            if rep_offset1 > 0
                && unsafe { read32(base.at(ip2)) == base.cand_read32(ip2 - rep_offset1) }
            {
                // Repcode match. ip0 fast-forwards to ip2; backward-
                // extend by 1 if the byte before ip2 also matches.
                // Upstream zstd's `mLength = ip0[-1] == match0[-1]` is a
                // single-byte extension with implicit `new_ip >
                // anchor` AND `match > prefix` checks via the
                // prologue's window check on rep_offset1.
                let mut new_ip = ip2;
                let mut match0 = new_ip - rep_offset1;
                let mut m_len: usize = 4;
                // Upstream zstd bound: `match0 > prefixStart` ≡
                // `match_pos > windowLow` (upstream zstd's prefixStart and
                // windowLow are the same pointer in the no-dict
                // fast path). We use `window_low` here rather than
                // the sentinel-aware `prefix_start_index` so the
                // backward step can reach position 1 (impossible
                // under the sentinel) at block 0.
                // SAFETY: `new_ip > anchor >= 0` ⇒ `new_ip >= 1` and
                // `new_ip - 1 <= ip2 < data.len()`; `match0 > window_low
                // >= 0` ⇒ `match0 >= 1` and `match0 - 1 < new_ip <
                // data.len()`. Both indices are in bounds, so the raw
                // single-byte loads replace bounds-checked indexing on
                // the hot backward-extension path. `base == data.as_ptr()`.
                // Neither bound can fail, so neither is tested (upstream zstd
                // `zstd_fast.c:273` reads `ip0[-1] == match0[-1]` outright):
                // `ip2` stands at least two past `ip0 >= anchor`, and a valid
                // repcode reaches back no further than `ip0 - window_low` at
                // the block's start (the prologue zeroes one that does) or
                // than the start of a match already inside the window.
                debug_assert!(new_ip > anchor && match0 > window_low as usize);
                if unsafe { *base.at(new_ip - 1) == base.cand_byte(match0 - 1) } {
                    new_ip -= 1;
                    match0 -= 1;
                    m_len += 1;
                }
                // Safe writeback for hash1 — ip1 is BEFORE ip2 (the
                // match site), so its position won't conflict with
                // the match's forward extension. Upstream zstd lines 286-287.
                ktrace!("PUT hash1={} pos={} (rep-emit post)", hash1, ip0 + 1);
                unsafe {
                    *carried_slot::<TAGGED>(table, slot1, hash1) =
                        slot_value::<TAGGED>(ip0 + 1, hash1)
                };
                ktrace!(
                    "MATCH rep new_ip={} match0={} m_len={} offset={}",
                    new_ip,
                    match0,
                    m_len,
                    rep_offset1
                );
                break Some(MatchFound::Rep {
                    new_ip,
                    match0,
                    m_len,
                    // Iter-start ip0 (the writeback at line 426
                    // above) — upstream zstd's `current0` for this path.
                    current0: ip0,
                });
            }

            // First explicit-match probe at ip0 (upstream zstd line 292).
            ktrace!("PROBE1 ip0={} match_idx={}", ip0, match_idx);
            let match_pos = slot_position::<TAGGED>(match_idx);
            if unsafe {
                match_found::<USE_CMOV, W>(
                    base.at(ip0),
                    base,
                    match_pos,
                    probe_floor(&prefix_start_index),
                    tag_matches::<TAGGED>(match_idx, hash0),
                )
            } {
                // Safe writeback for hash1 (ip1 = ip0 + 1, before
                // search resumption). Upstream zstd line 296.
                ktrace!("PUT hash1={} pos={} (explicit1 post)", hash1, ip0 + 1);
                unsafe {
                    *carried_slot::<TAGGED>(table, slot1, hash1) =
                        slot_value::<TAGGED>(ip0 + 1, hash1)
                };
                ktrace!(
                    "MATCH explicit1 ip0={} match_idx={} offset={}",
                    ip0,
                    match_pos,
                    ip0 as i64 - match_pos as i64
                );
                break Some(MatchFound::Explicit {
                    new_ip: ip0,
                    match_idx: match_pos,
                    current0: ip0,
                });
            }

            // Shift: ip0 ← ip1, ip1 ← ip2, ip2 ← ip3. hash0 ← hash1
            // (precomputed last iteration). hash1 is recomputed from
            // the CURRENT ip2 (before the cursor shift below), which
            // becomes the new ip1 — so post-shift `hash1` matches
            // the new `ip1`, NOT the new `ip2`.
            match_idx = unsafe { *carried_slot::<TAGGED>(table, slot1, hash1) };
            hash0 = hash1;
            slot0 = slot1;
            hash1 = unsafe { hash_ptr_raw::<MLS>(base.at(ip2), hlog) };
            slot1 = unsafe { carry_slot::<TAGGED>(table, hash1) };
            // Upstream's `ip0 = ip1; ip1 = ip2; ip2 = ip3`: from here to the
            // second shift its `ip1` is `ip2` and its `ip2` is `ip2 + 1`.
            ip0 += 1;

            // Writeback for new ip0 (upstream zstd lines 314-315).
            ktrace!("PUT hash0={} pos={} (post-shift1)", hash0, ip0);
            unsafe {
                *carried_slot::<TAGGED>(table, slot0, hash0) = slot_value::<TAGGED>(ip0, hash0)
            };

            // Second explicit-match probe at the shifted ip0
            // (upstream zstd line 317).
            ktrace!("PROBE2 ip0={} match_idx={}", ip0, match_idx);
            let match_pos = slot_position::<TAGGED>(match_idx);
            if unsafe {
                match_found::<USE_CMOV, W>(
                    base.at(ip0),
                    base,
                    match_pos,
                    probe_floor(&prefix_start_index),
                    tag_matches::<TAGGED>(match_idx, hash0),
                )
            } {
                // Conditional writeback: only safe if `step <= 4`
                // (upstream zstd lines 319-324) — otherwise ip1 might fall
                // past the match start when we resume scanning.
                if step <= 4 {
                    ktrace!("PUT hash1={} pos={} (explicit2 post, step<=4)", hash1, ip2);
                    unsafe {
                        *carried_slot::<TAGGED>(table, slot1, hash1) =
                            slot_value::<TAGGED>(ip2, hash1)
                    };
                }
                ktrace!(
                    "MATCH explicit2 ip0={} match_idx={} offset={}",
                    ip0,
                    match_pos,
                    ip0 as i64 - match_pos as i64
                );
                break Some(MatchFound::Explicit {
                    new_ip: ip0,
                    match_idx: match_pos,
                    current0: ip0,
                });
            }

            // Shift again with the larger `step` gap. The second
            // shift is the one that advances ip2/ip3 by `step`
            // rather than by 1; this is where the step-skip kicks
            // in. Upstream zstd lines 329-339.
            match_idx = unsafe { *carried_slot::<TAGGED>(table, slot1, hash1) };
            hash0 = hash1;
            slot0 = slot1;
            hash1 = unsafe { hash_ptr_raw::<MLS>(base.at(ip2 + 1), hlog) };
            slot1 = unsafe { carry_slot::<TAGGED>(table, hash1) };
            // Upstream's `ip0 = ip1; ip1 = ip2; ip2 = ip0 + step;
            // ip3 = ip1 + step`, which leaves `ip1 == ip0 + 1` and
            // `ip3 == ip2 + 1` again. Cannot wrap, by the bound given at the
            // loop head.
            ip0 = ip2;
            ip2 = ip0 + step;

            // Below `bound` neither test below can pass (see
            // [`joined_step_bound`]); elsewhere both run, as upstream's.
            if !const { joined_step_bound(MLS) } || ip2 >= bound {
                // Step-doubling: upstream zstd lines 342-347. Drives the
                // kSearchStrength-based acceleration on incompressible
                // regions.
                if ip2 >= next_step {
                    step += 1;
                    debug_assert!(
                        step <= MAX_STEP_SIZE + data_len / K_STEP_INCR + 1,
                        "scan step {step} past the bound that keeps position sums from wrapping"
                    );
                    // Upstream zstd `zstd_fast.c:344-345`: the widening step
                    // jumps ahead of the lines the scan has pulled in, so warm
                    // the next two. A prefetch never faults, and
                    // `wrapping_add` keeps an address past the buffer end a
                    // plain value, not a pointer offset out of bounds.
                    crate::decoding::prefetch::prefetch_l1_at(base.at(ip0 + 1 + 64));
                    crate::decoding::prefetch::prefetch_l1_at(base.at(ip0 + 1 + 128));
                    next_step += K_STEP_INCR;
                }

                // do-while termination: if ip3 walks past ilimit, drain.
                if ip2 + 1 > ilimit {
                    break None;
                }
                if const { joined_step_bound(MLS) } {
                    bound = next_step.min(ilimit);
                }
            }
        };

        // _cleanup path: drain to the block's result.
        let Some(found) = found else {
            break 'restart;
        };

        // _offset / _match — backward + forward extension + emit.
        // Upstream zstd's `current0` = position of the LAST hash writeback
        // before the match was found. Captured at break-time on
        // each MatchFound variant so the Rep path's backward
        // extension doesn't collapse `current0` onto the post-
        // backward `new_ip` (upstream zstd zstd_fast.c:407 uses the
        // pre-backward iter-start position).
        let current0 = match found {
            MatchFound::Rep { current0, .. } => current0,
            MatchFound::Explicit { current0, .. } => current0,
        };
        // A repcode hit's wire offset (RFC 8878 3.1.1.5) is repeat 1, as
        // upstream's store codes it (`zstd_fast.c`). A hashed match is the
        // offset plus 3 against the search's repeats, rotated here, before the
        // backward walk, as upstream stores it (lines 381-383); against the
        // decoder's (`SCAN_CODES_DECODER_REPEATS`) its code waits for the
        // literal count. The i686 loop keeps this shape: moving the rotation
        // past the walk cost it 12% more instructions at L-1 10 KiB.
        let (mut match_ip, mut match_pos, mut m_len, search_off_base, is_rep) = match found {
            MatchFound::Rep {
                new_ip,
                match0,
                m_len,
                current0: _,
            } => (new_ip, match0, m_len, 1, true),
            MatchFound::Explicit {
                new_ip,
                match_idx,
                current0: _,
            } => {
                let match_pos = match_idx as usize;
                // Upstream zstd invariant: hash table writes for ip_pos
                // happen BEFORE the probe reads `match_idx` (see the
                // writeback at the top of the do-while body), so the
                // returned `match_idx` is always strictly less than
                // `new_ip` (it was a hash slot occupant from a prior
                // shift step where `current0_prev < ip0_now`).
                // Upstream zstd `ZSTD_match4Found_branch` relies on the same
                // invariant — neither side adds a release-time check.
                debug_assert!(
                    match_pos < new_ip,
                    "kernel invariant violated: match_pos ({match_pos}) >= new_ip ({new_ip}); \
                     hash table holds forward-pointing entry — driver/test broke writeback ordering"
                );
                let offset = new_ip - match_pos;
                if !SCAN_CODES_DECODER_REPEATS {
                    rep_offset2 = rep_offset1;
                    rep_offset1 = offset;
                }
                (new_ip, match_pos, 4usize, offset + 3, false)
            }
        };

        // Backward extension — only for explicit matches; rep path
        // already handled the 1-byte backward step above. Upstream zstd's
        // bound is `match0 > prefixStart` ≡ `match_pos > windowLow`;
        // we mirror it via `window_low` (NOT `prefix_start_index`,
        // which is sentinel-floored at 1 for hash-filter purposes
        // only).
        if !is_rep {
            // SAFETY: each iteration's guard `match_ip > anchor >= 0` and
            // `match_pos > window_low >= 0` give `match_ip >= 1`,
            // `match_pos >= 1`; `match_ip - 1 < match_ip <= ip0 <
            // data.len()` and `match_pos - 1 < match_pos < match_ip`, so
            // both single-byte loads are in bounds. Raw loads replace
            // bounds-checked indexing on the hot backward-extension loop.
            // `base == data.as_ptr()`.
            // The two bounds as one test, as upstream zstd joins them with `&`
            // (`zstd_fast.c:382`): one branch per step instead of two.
            while ((match_ip > anchor) & (match_pos > window_low as usize))
                && unsafe { *base.at(match_ip - 1) == base.cand_byte(match_pos - 1) }
            {
                match_ip -= 1;
                match_pos -= 1;
                m_len += 1;
            }
        }

        // Forward extension via ZSTD_count.
        // SAFETY: both sides stay within the window; the candidate precedes
        // the current position, and the count stops at the window's end.
        let forward = unsafe { base.count(match_ip + m_len, match_pos + m_len, iend_addr) };
        m_len += forward;

        // Emit. The backward-extension loop above stops at `match_ip ==
        // anchor` (or a byte mismatch), so `anchor <= match_ip`. A repcode
        // hit lies past the anchor (the probe sits two bytes in and steps back
        // at most one). The backward walk moves the offset of neither kind.
        // Against the decoder's repeats the search rotates its own here, on a
        // hashed match whatever repeat it equals, as upstream does.
        debug_assert!(!is_rep || match_ip > anchor);
        let off_base = if SCAN_CODES_DECODER_REPEATS {
            let offset = match_ip - match_pos;
            if !is_rep {
                rep_offset2 = rep_offset1;
                rep_offset1 = offset;
            }
            hashed_off_base(&mut dec_rep1, &mut dec_rep2, offset, match_ip - anchor)
        } else {
            search_off_base
        };
        sink.triple(match_ip - anchor, off_base, m_len);

        ip0 = match_ip + m_len;
        anchor = ip0;

        // Immediate-rep2 inner loop (upstream zstd lines 404-420). After a
        // match emit, upstream zstd (a) refills the hash for `ip0 - 2` to
        // give the next scan a head start, (b) probes for repcode-2
        // matches at the new ip0 — if found, emit them as lit_len=0
        // rep1 sequences (with rep stack swap) until exhausted.
        if ip0 <= ilimit {
            // Upstream zstd inserts TWO hashes after a match emit
            // (zstd_fast.c:407-408): one at `current0 + 2` (2 bytes
            // past the trigger-ip position, filling a slot inside
            // the now-consumed match), one at `ip0 - 2` (2 bytes
            // before the next scan start). Both are vital — missing
            // either makes the hash table sparser than upstream zstd's and
            // costs subsequent matches.
            //
            // A match reaches past its trigger by at least four bytes, so with
            // `ip0 <= ilimit` both positions lie below `ilimit` and neither
            // needs a bound (upstream zstd tests none, zstd_fast.c:407-408).
            debug_assert!(current0 + 4 <= ip0);
            // SAFETY: each `base.add(N)` covers ≥ 8 readable bytes when
            // N ≤ ilimit (ilimit = iend - 8).
            let current0_plus_2 = current0 + 2;
            let h_fwd = unsafe { hash_ptr_raw::<MLS>(base.at(current0_plus_2), hlog) };
            unsafe {
                *slot_at::<TAGGED>(table, h_fwd) = slot_value::<TAGGED>(current0_plus_2, h_fwd)
            };
            let h_back = unsafe { hash_ptr_raw::<MLS>(base.at(ip0 - 2), hlog) };
            unsafe { *slot_at::<TAGGED>(table, h_back) = slot_value::<TAGGED>(ip0 - 2, h_back) };

            // Repcode-2 inner loop. Upstream zstd swaps rep1 / rep2 on each
            // hit so the just-found offset becomes the new rep1.
            // A nonzero repcode reaches no further back than the window: the
            // prologue zeroes one that does, and a matched offset starts inside
            // it. Upstream tests no more than this (zstd_fast.c:410).
            debug_assert!(rep_offset2 == 0 || ip0 - rep_offset2 >= window_low as usize);
            while rep_offset2 > 0
                && ip0 <= ilimit
                && unsafe { read32(base.at(ip0)) == base.cand_read32(ip0 - rep_offset2) }
            {
                // 4-byte match guaranteed by the equality probe.
                // Extend forward via count_forward starting at
                // ip0 + 4.
                let r_off = rep_offset2;
                let r_extra = unsafe { base.count(ip0 + 4, ip0 + 4 - r_off, iend_addr) };
                let r_len = 4 + r_extra;

                // Swap rep1 / rep2 (upstream zstd line 414).
                core::mem::swap(&mut rep_offset1, &mut rep_offset2);

                // Hash refill at ip0 (upstream zstd line 415).
                let h_at = unsafe { hash_ptr_raw::<MLS>(base.at(ip0), hlog) };
                unsafe { *slot_at::<TAGGED>(table, h_at) = slot_value::<TAGGED>(ip0, h_at) };

                // Emit a lit_len=0 sequence: this branch runs with
                // `anchor == ip0`, set by the emit before it.
                debug_assert_eq!(anchor, ip0);
                let off_base = scan_off_base(&mut dec_rep1, &mut dec_rep2, r_off, 0, false);
                sink.triple(0, off_base, r_len);

                ip0 += r_len;
                anchor = ip0;
            }
        }

        // `goto _start` — restart the outer loop with fresh step (reset to the
        // level-resolved initial step_size). `ip0` is a position in the block,
        // bounded by `u32::MAX`, so the addition cannot wrap.
        step = step_size;
        next_step = ip0 + K_STEP_INCR;
        continue 'restart;
    }

    let rep = if SCAN_CODES_DECODER_REPEATS {
        [dec_rep1 as u32, dec_rep2 as u32]
    } else {
        // Upstream's `_cleanup`: a repeat dropped from the search comes back,
        // and `offsetSaved2 = (offsetSaved1 && rep_offset1) ? offsetSaved1 :
        // offsetSaved2`.
        if offset_saved1 != 0 && rep_offset1 != 0 {
            offset_saved2 = offset_saved1;
        }
        [
            if rep_offset1 != 0 {
                rep_offset1
            } else {
                offset_saved1
            } as u32,
            if rep_offset2 != 0 {
                rep_offset2
            } else {
                offset_saved2
            } as u32,
        ]
    };
    FastBlockResult {
        rep,
        tail_literals_len: iend_addr - anchor,
    }
}

/// Attach-mode dict Fast kernel — flat-buffer port of upstream zstd
/// `ZSTD_compressBlock_fast_dictMatchState_generic` (`zstd_fast.c:483-678`),
/// the 2-cursor dict-aware search C uses for small / unknown-size inputs
/// (`ZSTD_shouldAttachDict`: `pledgedSrcSize <= 8 KB` for the Fast strategy, or
/// size unknown). The caller routes large known-size inputs through the plain
/// 4-cursor [`compress_block_fast`] with the dictionary copied into the window
/// instead (upstream zstd's "copy" mode) — that path already matches/beats the upstream zstd on
/// large corpora, so this attach path exists ONLY to win the small/unknown case
/// the 4-cursor parse-order misses.
///
/// Flat-model adaptations vs the upstream zstd: the dictionary occupies `data[1..
/// dict_end]` immediately before the frame input (mirroring the decoder's
/// `[dict][output]` window), so a dict-match offset is `ip - dict_pos` like any
/// in-window match and match counts cross the dict→input boundary freely (no
/// `ZSTD_count_2segments`, no `dictBase`/`dictIndexDelta`). `dict_table` stores
/// short-cache tagged positions (`(position << DICT_TAG_BITS) | tag`, upstream
/// zstd `ZSTD_SHORT_CACHE` — the tag rejects a colliding slot without a wasted
/// candidate load); `main_table` holds ONLY frame-input positions. Search order
/// mirrors the upstream zstd: rep@ip0+1 → dict (only when the main candidate is
/// invalid) → main. Correctness is independent of table contents (every match
/// byte-verified + bounds-guarded).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_block_fast_dict<const MLS: u32, const USE_CMOV: bool>(
    data: &[u8],
    block_start: usize,
    bounds: PrefixBounds,
    main_table: &mut FastHashTable,
    dict_table: &FastHashTable,
    dict_end: u32,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
) -> FastBlockResult {
    assert!(
        block_start <= data.len(),
        "block_start ({block_start}) must not exceed data.len() ({})",
        data.len(),
    );
    assert!(
        data.len() <= u32::MAX as usize,
        "FastKernel does not support data.len() ({}) > u32::MAX",
        data.len(),
    );
    debug_assert_eq!(MLS, main_table.mls());
    debug_assert_eq!(MLS, dict_table.mls());
    // Main and dict tables carry INDEPENDENT hash_logs: the dict table is sized
    // to the CDict geometry (upstream `ZSTD_cpm_createCDict`: dict-and-window
    // log off a `minSrcSize` source), which for a small dictionary is narrower
    // than the source-window-sized main table. `dict_lookup` hashes with the
    // dict table's own `dict_hash_log` (read below), so they need not match.

    // The dict path is 2-cursor (ip0/ip1), matching upstream
    // `ZSTD_compressBlock_fast_dictMatchState_generic`, so it uses upstream's
    // exact `stepSize = targetLength + !(targetLength)`. The shared level
    // step_size carries a `+1` that only the 4-cursor NON-dict pipeline needs
    // (its `step_size >= 2` invariant); undo it here so the dict scan advances
    // one position at a time like C at the base fast tier. Stepping one MORE
    // than C skipped candidate positions and coarsened the parse, inflating the
    // dict frame on the negative-level band (measured: level_-2 50 B -> 44 B,
    // now byte-exact with the reference across the whole fast dict band).
    // step_size >= 2 at entry, so `- 1 >= 1`.
    let step_size = step_size - 1;

    let prefix_start_index = bounds.prefix_start_index;
    let window_low = bounds.window_low as usize;
    let dict_end = dict_end as usize;

    if data.len() < block_start + HASH_READ_SIZE {
        return FastBlockResult {
            rep,
            tail_literals_len: data.len() - block_start,
        };
    }

    let base = data.as_ptr();
    let iend_addr = data.len();
    let ilimit = iend_addr - HASH_READ_SIZE;

    let mut anchor: usize = block_start;
    let mut ip0: usize = block_start;
    if ip0 == 0 {
        ip0 = 1;
    }
    let mut ip1 = ip0 + step_size;

    let mut offset_1: u32 = rep[0];
    let mut offset_2: u32 = rep[1];
    // The decoder's repeats, as in `fast_scan`: the search rotates the two
    // above on every hashed match, the sequences are coded against these.
    let mut dec_rep1 = rep[0] as usize;
    let mut dec_rep2 = rep[1] as usize;

    // Slot width for the dict table: `dict_lookup` hashes `ptr` to
    // `dict_hash_log + DICT_TAG_BITS` bits — the high `dict_hash_log` select the
    // slot (table length `1 << dict_hash_log`), the low `DICT_TAG_BITS` are the
    // collision tag. That hash is only well-defined while the total width fits 32
    // bits, so guard it here (always-on, not debug_assert): these safe kernels
    // accept any `FastHashTable::new` shape, and a `hash_log > 24` dict table
    // would otherwise reach an out-of-range slot in release.
    let dict_hash_log = dict_table.hash_log();
    assert!(
        dict_hash_log + DICT_TAG_BITS <= 32,
        "tagged Fast dict lookup requires dict hash_log <= {} (got {dict_hash_log})",
        32 - DICT_TAG_BITS,
    );
    // Hoist the main table's backing slice + hash_log + epoch bias into locals
    // so the hot loop's hash/get/put avoid re-reading the `Vec` header / the
    // `hash_log` / `bias` field through `&mut FastHashTable` on every access (the
    // "chases the Vec" reload). The dict kernel runs on a POSSIBLY-biased table,
    // so the bias is applied inline (`saturating_sub` on read, `+ bias` on write)
    // exactly as `FastHashTable::get`/`put` do — byte-identical, reload-free.
    let (main_tbl, main_hlog, main_bias) = main_table.hot_state_biased();
    let dict_slots = dict_table.dict_slots();

    // Inner-loop result: literals end (where the match copy begins), the
    // match's offset and whether it was hashed (not the repcode), the match
    // length, and the upstream zstd `curr` (probe position, for the post-match
    // `curr + 2` fill). `None` → drain to cleanup.
    struct DictMatch {
        lit_end: usize,
        offset: usize,
        hashed: bool,
        m_len: usize,
        curr: usize,
    }

    'outer: while ip1 <= ilimit {
        // SAFETY: ip0 < ip1 <= ilimit = iend - 8 ⇒ ≥ 8 readable bytes at ip0.
        let mut hash0 = unsafe { hash_ptr_raw::<MLS>(base.add(ip0), main_hlog) };
        let mut main_idx =
            unsafe { (*main_tbl.get_unchecked(hash0 as usize)).saturating_sub(main_bias) };
        let mut dict_idx = unsafe { dict_lookup::<MLS>(dict_slots, base.add(ip0), dict_hash_log) };
        let mut curr = ip0;

        // No-match step accelerator (upstream zstd `zstd_fast.c:552-554`):
        // `step`/`next_step` reset once per found match (declared inside the
        // outer loop like C), and the inner search loop bumps `step` every
        // `K_STEP_INCR_DICT` bytes of fruitless scanning so incompressible
        // stretches skip ahead instead of probing every `step_size` position.
        let mut step = step_size;
        let mut next_step = ip0 + K_STEP_INCR_DICT;

        let found: Option<DictMatch> = loop {
            // SAFETY: ip1 <= ilimit ⇒ ≥ 8 readable bytes at ip1.
            let hash1 = unsafe { hash_ptr_raw::<MLS>(base.add(ip1), main_hlog) };
            // Insert current position into the MAIN table (upstream zstd line 565).
            unsafe { *main_tbl.get_unchecked_mut(hash0 as usize) = curr as u32 + main_bias };

            // Repcode probe for a match starting at ip0 + 1 (upstream zstd 559-574).
            if offset_1 > 0 && curr + 1 >= offset_1 as usize + window_low {
                let rep_index = curr + 1 - offset_1 as usize;
                // SAFETY: ip0+1+4 <= ilimit+5 < iend; rep_index < ip0+1 so
                // rep_index+4 < iend. Both 4-byte reads in bounds.
                if unsafe { read32(base.add(ip0 + 1)) == read32(base.add(rep_index)) } {
                    let m_len = 4 + unsafe {
                        count_forward(
                            base.add(ip0 + 1 + 4),
                            base.add(rep_index + 4),
                            base.add(iend_addr),
                        )
                    };
                    break Some(DictMatch {
                        lit_end: ip0 + 1,
                        offset: offset_1 as usize,
                        hashed: false,
                        m_len,
                        curr,
                    });
                }
            }

            // Dictionary match — taken ONLY when the main candidate is below
            // the window floor, i.e. exactly the indices `match_found` rejects
            // (`match_idx >= prefix_start_index` is in-window). The floor-
            // aligned case `main_idx == prefix_start_index` is a VALID recent
            // candidate, so it must fall through to the main-match probe below
            // rather than the dict path — keeping "recent input wins, dict is
            // the fallback". (Upstream zstd's `matchIndex <= prefixStartIndex` gate is
            // an if/else-if with no main fallthrough; our two-`if` structure
            // needs `<` here to stay consistent with `match_found`'s floor.)
            // Tested last, after the tag and the bytes, as upstream orders them
            // (zstd_fast.c:576-583): the floor is the unpredictable one.
            let dpos = dict_idx as usize;
            if dict_idx >= 1
                && dpos < dict_end
                && dpos >= window_low
                && unsafe { read32(base.add(ip0)) == read32(base.add(dpos)) }
                && main_idx < prefix_start_index
            {
                let mut match_ip = ip0;
                let mut match_pos = dpos;
                let mut m_len = 4 + unsafe {
                    count_forward(base.add(ip0 + 4), base.add(dpos + 4), base.add(iend_addr))
                };
                // Catch-up backward extension into the dict (upstream zstd 586-591).
                while match_ip > anchor
                    && match_pos > window_low
                    && unsafe { *base.add(match_ip - 1) == *base.add(match_pos - 1) }
                {
                    match_ip -= 1;
                    match_pos -= 1;
                    m_len += 1;
                }
                // Any four-byte dictionary match is taken, as upstream takes it
                // (zstd_fast.c:585-595).
                break Some(DictMatch {
                    lit_end: match_ip,
                    offset: match_ip - match_pos,
                    hashed: true,
                    m_len,
                    curr,
                });
            }

            // Main match (recent input) — upstream zstd line 600.
            if unsafe {
                match_found::<USE_CMOV, _>(
                    base.add(ip0),
                    IndexBase(base),
                    main_idx,
                    prefix_start_index,
                    true,
                )
            } {
                let mut match_ip = ip0;
                let mut match_pos = main_idx as usize;
                let mut m_len = 4 + unsafe {
                    count_forward(
                        base.add(ip0 + 4),
                        base.add(match_pos + 4),
                        base.add(iend_addr),
                    )
                };
                while match_ip > anchor
                    && match_pos > window_low
                    && unsafe { *base.add(match_ip - 1) == *base.add(match_pos - 1) }
                {
                    match_ip -= 1;
                    match_pos -= 1;
                    m_len += 1;
                }
                break Some(DictMatch {
                    lit_end: match_ip,
                    offset: match_ip - match_pos,
                    hashed: true,
                    m_len,
                    curr,
                });
            }

            // Prepare next iteration (upstream zstd 616-630).
            dict_idx = unsafe { dict_lookup::<MLS>(dict_slots, base.add(ip1), dict_hash_log) };
            main_idx =
                unsafe { (*main_tbl.get_unchecked(hash1 as usize)).saturating_sub(main_bias) };
            if ip1 >= next_step {
                step += 1;
                next_step += K_STEP_INCR_DICT;
            }
            ip0 = ip1;
            ip1 += step;
            if ip1 > ilimit {
                break None;
            }
            curr = ip0;
            hash0 = hash1;
        };

        let Some(m) = found else {
            break 'outer;
        };

        // The backward extension stops at `anchor`; a repcode hit starts a byte
        // past the probe. The search rotates its repeats on a hashed match, as
        // upstream does; the sequence is coded against the decoder's.
        debug_assert!(m.lit_end >= anchor);
        debug_assert!(m.hashed || m.lit_end > anchor);
        let off_base = scan_off_base(
            &mut dec_rep1,
            &mut dec_rep2,
            m.offset,
            m.lit_end - anchor,
            m.hashed,
        );
        if m.hashed {
            offset_2 = offset_1;
            offset_1 = m.offset as u32;
        }
        sink.triple(m.lit_end - anchor, off_base, m.m_len);
        ip0 = m.lit_end + m.m_len;
        anchor = ip0;

        if ip0 <= ilimit {
            // Post-match dense fills (upstream zstd 641-642): a match reaches
            // past `curr` by at least four bytes, so with `ip0 <= ilimit` both
            // lie below `ilimit`.
            debug_assert!(m.curr + 4 <= ip0);
            let h = unsafe { hash_ptr_raw::<MLS>(base.add(m.curr + 2), main_hlog) };
            unsafe { *main_tbl.get_unchecked_mut(h as usize) = (m.curr + 2) as u32 + main_bias };
            let h = unsafe { hash_ptr_raw::<MLS>(base.add(ip0 - 2), main_hlog) };
            unsafe { *main_tbl.get_unchecked_mut(h as usize) = (ip0 - 2) as u32 + main_bias };
            // Immediate repcode-2 loop (upstream zstd 644-663).
            while ip0 <= ilimit
                && offset_2 > 0
                && ip0 >= offset_2 as usize + window_low
                && unsafe { read32(base.add(ip0)) == read32(base.add(ip0 - offset_2 as usize)) }
            {
                let r_off = offset_2 as usize;
                let r_len = 4 + unsafe {
                    count_forward(
                        base.add(ip0 + 4),
                        base.add(ip0 + 4 - r_off),
                        base.add(iend_addr),
                    )
                };
                core::mem::swap(&mut offset_1, &mut offset_2);
                let h = unsafe { hash_ptr_raw::<MLS>(base.add(ip0), main_hlog) };
                unsafe { *main_tbl.get_unchecked_mut(h as usize) = ip0 as u32 + main_bias };
                // The emit before this loop set `anchor = ip0`.
                debug_assert_eq!(anchor, ip0);
                let off_base = scan_off_base(&mut dec_rep1, &mut dec_rep2, r_off, 0, false);
                sink.triple(0, off_base, r_len);
                ip0 += r_len;
                anchor = ip0;
            }
        }

        ip1 = ip0 + step_size;
    }

    FastBlockResult {
        rep: if SCAN_CODES_DECODER_REPEATS {
            [dec_rep1 as u32, dec_rep2 as u32]
        } else {
            [offset_1, offset_2]
        },
        tail_literals_len: data.len() - anchor,
    }
}

/// Forward match length for a candidate at virtual position `cand_abs` in the
/// logical `[dict][input]` window, compared against the current input at offset
/// `cur_off`, for the borrowed dual-base dict kernel. Dispatches ONCE on which
/// buffer the candidate lives in (never per byte): an input candidate
/// (`cand_abs >= dict_end`) takes the `read32` 4-byte gate + word-at-a-time
/// [`count_forward`] hot path over the borrowed input; a dict-prefix candidate
/// (`cand_abs < dict_end`) falls to the scalar [`count_forward_dict_2segment`]
/// that crosses the dict→input boundary (the cold fallback, mirroring upstream
/// zstd's `repBase`/`dictBase` candidate split). Returns 0 when the 4-byte gate
/// fails so the caller's `>= 4` check rejects it in one place.
///
/// # Safety
/// `inp_base` must have `block_end` readable bytes; `cur_off + 4 <= block_end`
/// and, for an input candidate, `cand_off + 4 <= block_end`. `dict` covers the
/// `[0, dict_end)` prefix and `inp` covers `[0, block_end)`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn borrowed_candidate_len<C: Fn(*const u8, *const u8, usize) -> usize>(
    cand_abs: usize,
    cur_off: usize,
    dict_end: usize,
    dict: &[u8],
    inp: &[u8],
    inp_base: *const u8,
    block_end: usize,
    cpl: &C,
) -> usize {
    if cand_abs >= dict_end {
        let cand_off = cand_abs - dict_end;
        // SAFETY: caller guarantees `cur_off + 4 <= block_end` and
        // `cand_off + 4 <= block_end` (cand_off < cur_off). `cpl` (the active
        // tier's `common_prefix_len_ptr`) is bounded by `max = block_end -
        // (cur_off + 4)`, so the current side reads `inp[cur_off+4 ..
        // block_end]` and the candidate side `cand_off < cur_off` more bytes
        // — both within `inp`.
        if unsafe { read32(inp_base.add(cur_off)) != read32(inp_base.add(cand_off)) } {
            return 0;
        }
        4 + unsafe {
            cpl(
                inp_base.add(cur_off + 4),
                inp_base.add(cand_off + 4),
                block_end - (cur_off + 4),
            )
        }
    } else {
        // Same four-byte gate as the input-candidate arm above, and for the
        // same reason: the count only ever survives when the first four bytes
        // agree, so comparing them first keeps the segmented count off every
        // rejected candidate. Only a candidate within three bytes of the
        // dictionary's end lacks four bytes to compare on its own side (the
        // rest of its match would come from the input, a different buffer
        // here); those keep the counting form.
        let known = if cand_abs + 4 <= dict_end {
            // SAFETY: `cand_abs + 4 <= dict_end == dict.len()`, and the caller
            // guarantees `cur_off + 4 <= block_end`.
            if unsafe { read32(dict.as_ptr().add(cand_abs)) != read32(inp_base.add(cur_off)) } {
                return 0;
            }
            4
        } else {
            0
        };
        let l = count_forward_dict_2segment(dict, cand_abs, inp, cur_off, known);
        if l >= 4 { l } else { 0 }
    }
}

/// Dual-base port of [`compress_block_fast_dict`] for the *borrowed* dict-attach
/// path: the dictionary lives in a buffer (`dict`, the `[0, dict_end)` prefix)
/// SEPARATE from the borrowed frame input (`inp`, read in place), so the flat
/// single-base kernel above cannot be used. Positions live in the logical
/// `[dict][input]` window: a dict byte `d` has virtual position `d`; an input
/// byte at offset `i` has virtual position `dict_end + i`. The main hash table
/// stores virtual input positions (`dict_end + i`); the immutable `dict_table`
/// stores dict positions (`< dict_end`). An emitted offset is `cur_abs -
/// cand_abs`.
///
/// Monomorphised on `MLS` + `USE_CMOV` exactly like the owned kernel, so it
/// keeps that path's full machinery — `read32` 4-byte gate, word-at-a-time
/// [`count_forward`], the step-ramped `ip0`/`ip1` two-position lookahead, the
/// repcode-at-`ip0+1` probe, post-match dense fills, backward catch-up
/// extension and the immediate repcode-2 loop — none of which the prior scalar
/// greedy scan had (it was +68% slower than this owned-kernel shape). The only
/// dual-base divergences: current-position reads are always input
/// (`inp_base.add(off)`); a candidate's match length goes through
/// [`borrowed_candidate_len`], which routes dict-prefix candidates (the rep
/// state after dict priming, and the dict-table fallback) through the 2-segment
/// counter while keeping input candidates on the fast flat path.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn compress_block_fast_dict_borrowed_impl<
    const MLS: u32,
    const USE_CMOV: bool,
    C: Fn(*const u8, *const u8, usize) -> usize,
>(
    inp: &[u8],
    dict: &[u8],
    block_start: usize,
    block_end: usize,
    main_table: &mut FastHashTable,
    dict_table: &FastHashTable,
    bounds: PrefixBounds,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut impl FastSink,
    cpl: C,
) -> FastBlockResult {
    assert!(
        block_start <= block_end && block_end <= inp.len(),
        "borrowed dict block bounds out of range: start={block_start} end={block_end} inp_len={}",
        inp.len(),
    );
    let dict_end = dict.len();
    assert!(
        dict_end >= 1,
        "borrowed dict kernel requires a non-empty dictionary (sentinel-0 safety)",
    );
    // Checked virtual-length bound: the [dict][input] coordinate floor relies on
    // `dict_end + block_end` fitting `u32`; validate with `checked_add` rather
    // than adding then checking after (which could itself overflow `usize`).
    assert!(
        dict_end
            .checked_add(block_end)
            .is_some_and(|v| v <= u32::MAX as usize),
        "FastKernel does not support dict_end + block_end > u32::MAX (dict_end={dict_end}, block_end={block_end})",
    );
    // Release checks (not debug_assert): these guard UNCHECKED table access in
    // the hot loop — a mismatched hash_log would hash with `main_table` then
    // index past `dict_table`, and `step_size < 2` would stall the scan.
    assert!(
        (2..=MAX_STEP_SIZE).contains(&step_size),
        "borrowed dict kernel requires step_size in 2..={MAX_STEP_SIZE} (got {step_size})",
    );
    assert_eq!(MLS, main_table.mls());
    assert_eq!(MLS, dict_table.mls());
    // 2-cursor dict scan uses upstream's exact
    // `stepSize = targetLength + !(targetLength)`; undo the shared level `+1`
    // (needed only by the 4-cursor non-dict pipeline). See the flat kernel.
    let step_size = step_size - 1;

    // Window bounds in VIRTUAL `[dict][input]` coords, so the gates match the
    // owned flat kernel: `window_low` is the absolute floor, `prefix_start_index`
    // the sentinel-aware floor for the hash-slot filter.
    let prefix_start_index = bounds.prefix_start_index;
    let window_low = bounds.window_low as usize;

    if block_end < block_start + HASH_READ_SIZE {
        return FastBlockResult {
            rep,
            tail_literals_len: block_end - block_start,
        };
    }

    let inp_base = inp.as_ptr();
    // Last input offset with HASH_READ_SIZE readable bytes ahead.
    let ilimit = block_end - HASH_READ_SIZE;

    let mut anchor: usize = block_start;
    // Input offset 0 maps to virtual `dict_end >= 1`, so it never aliases the
    // empty-slot sentinel 0 — no `ip0 == 0` fixup needed (unlike the owned flat
    // kernel where position 0 is the dict's first byte).
    let mut ip0: usize = block_start;
    let mut ip1 = ip0 + step_size;

    let mut offset_1: u32 = rep[0];
    let mut offset_2: u32 = rep[1];
    // The lowest input offset a rep candidate may take. With the first input
    // position a nonzero offset reaches into the window, `rep_floor + offset` is
    // the one bound on the probe: at or past it, the candidate is in the input
    // and in the window. A zero offset is disabled, so it never gets there.
    let rep_floor = window_low.max(dict_end) - dict_end;
    let mut rep1_from = if offset_1 == 0 {
        usize::MAX
    } else {
        offset_1 as usize + rep_floor
    };
    // The decoder's repeats, as in `fast_scan`: the search rotates `offset_1`
    // and `offset_2` on every hashed match, the sequences are coded on these.
    let mut dec_rep1 = rep[0] as usize;
    let mut dec_rep2 = rep[1] as usize;

    // Same tagged-lookup width guard as the owned kernel: `dict_lookup` hashes to
    // `dict_hash_log + DICT_TAG_BITS` bits, well-defined only while that fits 32
    // bits. Always-on (not debug_assert) — a `hash_log > 24` dict table would
    // reach an out-of-range slot in release otherwise.
    let dict_hash_log = dict_table.hash_log();
    assert!(
        dict_hash_log + DICT_TAG_BITS <= 32,
        "tagged Fast dict lookup requires dict hash_log <= {} (got {dict_hash_log})",
        32 - DICT_TAG_BITS,
    );
    // Hoist the main table's backing slice + hash_log into locals so the hot loop
    // avoids re-reading the `Vec` header / `hash_log` through `&mut FastHashTable`
    // on every access. A slot is read raw and held against a floor raised by the
    // bias, as upstream holds `matchIndex` against `prefixStartIndex`: what an
    // earlier frame stored lies under that floor with nothing subtracted per
    // position. `input_index` is what an input offset adds to become a slot, the
    // one constant between the two coordinates.
    let (main_tbl, main_hlog, main_bias) = main_table.hot_state_biased();
    let prefix_start_index = prefix_start_index + main_bias;
    let input_index = dict_end as u32 + main_bias;
    // The address a main slot names: the input's base moved back by
    // `input_index`, so a candidate is one add off a slot, as upstream's
    // `base + matchIndex`, rather than a subtraction of `input_index` (a value
    // the loop keeps on the stack) and an add per position. Only an in-range
    // slot's address is read, and it lands inside the input.
    let slot_base = inp_base.wrapping_sub(input_index as usize);
    let iidx = input_index as usize;
    // The window was accepted with room for the scan's overrun past its last
    // position (`set_borrowed_window`), so neither the cursor nor the step
    // threshold below can wrap.
    debug_assert!(
        ilimit
            .checked_add(iidx)
            .and_then(|end| end.checked_add(SLOT_SCAN_OVERRUN))
            .is_some(),
        "a borrowed scan up to slot {ilimit} + {iidx} leaves no room for its overrun"
    );
    let dict_slots = dict_table.dict_slots();

    // Inner-loop result: literals end (input offset), the match's offset and
    // whether it was hashed (not the repcode), match length, and the upstream
    // zstd `curr` probe offset for the post-match `curr + 2` fill. `None` →
    // drain to cleanup.
    struct DictMatch {
        lit_end: usize,
        offset: usize,
        hashed: bool,
        m_len: usize,
        curr: usize,
    }

    'outer: while ip1 <= ilimit {
        // SAFETY: ip0 < ip1 <= ilimit = block_end - 8 ⇒ ≥ 8 readable bytes at ip0.
        let mut hash0 = unsafe { hash_ptr_raw::<MLS>(inp_base.add(ip0), main_hlog) };
        let mut main_idx = unsafe { *main_tbl.get_unchecked(hash0 as usize) };
        let mut dict_idx =
            unsafe { dict_lookup::<MLS>(dict_slots, inp_base.add(ip0), dict_hash_log) };

        // No-match step accelerator (upstream zstd `zstd_fast.c:552-554`),
        // reset once per found match; see the flat kernel for the rationale.
        let mut step = step_size;

        // The scan runs in slot coordinates, an input offset plus `iidx`: the
        // value the main table stores is then the position itself and every
        // read is off `slot_base`, so neither the input's base nor
        // `input_index` stays live in the loop (upstream's one coordinate,
        // `base + index`). The bounds move over once here; a position goes back
        // to an input offset only on the paths that found a match.
        // `rep1_from` is `usize::MAX` when no repeat can reach the input, and
        // must stay so: the clamp is the meaning, not a mask. Any other value is
        // an offset plus a floor, far below the type's range.
        let ilimit_s = ilimit + iidx;
        let rep1_from_s = rep1_from.saturating_add(iidx);
        let mut next_step_s = ip0 + K_STEP_INCR_DICT + iidx;
        let mut s0 = ip0 + iidx;
        let mut s1 = ip1 + iidx;

        let found: Option<DictMatch> = loop {
            // SAFETY: s1 <= ilimit_s ⇒ ≥ 8 readable bytes at the slot's input
            // offset.
            let hash1 = unsafe { hash_ptr_raw::<MLS>(slot_base.wrapping_add(s1), main_hlog) };
            // Insert current position into the MAIN table: its slot is the
            // position (`ip0 + input_index`, wrapping as the `u32` sum did).
            unsafe { *main_tbl.get_unchecked_mut(hash0 as usize) = s0 as u32 };

            // Repcode probe for a match starting at ip0 + 1. One compare settles
            // what upstream settles with its checked offsets (zstd_fast.c:535-538):
            // past `rep1_from` the candidate is in the input and in the window.
            let rep_s = s0 + 1;
            if rep_s >= rep1_from_s {
                let cand_s = rep_s - offset_1 as usize;
                // SAFETY: `s0 < s1 <= ilimit_s` leaves 8 readable bytes at
                // `rep_s`, and `cand_s < rep_s` lies in the input past the floor.
                if unsafe {
                    read32(slot_base.wrapping_add(rep_s)) == read32(slot_base.wrapping_add(cand_s))
                } {
                    let ip0 = s0 - iidx;
                    let rep_off = ip0 + 1;
                    let cand_off = rep_off - offset_1 as usize;
                    // SAFETY: `cpl` is bounded by `block_end - (rep_off + 4)`
                    // on the leading side.
                    let m_len = 4 + unsafe {
                        cpl(
                            inp_base.add(rep_off + 4),
                            inp_base.add(cand_off + 4),
                            block_end - (rep_off + 4),
                        )
                    };
                    break Some(DictMatch {
                        lit_end: rep_off,
                        offset: offset_1 as usize,
                        hashed: false,
                        m_len,
                        curr: ip0,
                    });
                }
            } else if offset_1 > 0 && dict_end + (s0 - iidx) + 1 >= offset_1 as usize + window_low {
                let ip0 = s0 - iidx;
                let cur_abs = dict_end + ip0;
                // The candidate sits in the dict (offsets primed from the
                // dictionary's repToConfirm); `borrowed_candidate_len` routes it.
                let rep_abs = cur_abs + 1 - offset_1 as usize;
                let m_len = unsafe {
                    borrowed_candidate_len(
                        rep_abs,
                        ip0 + 1,
                        dict_end,
                        dict,
                        inp,
                        inp_base,
                        block_end,
                        &cpl,
                    )
                };
                if m_len >= 4 {
                    break Some(DictMatch {
                        lit_end: ip0 + 1,
                        offset: offset_1 as usize,
                        hashed: false,
                        m_len,
                        curr: ip0,
                    });
                }
            }

            // Dictionary match — taken ONLY when the main candidate is below the
            // window floor (exactly the indices the main probe rejects), keeping
            // "recent input wins, dict is the fallback". The floor is tested
            // last, after the tag and the bytes, as upstream orders them
            // (zstd_fast.c:576-583): tested first it was the kernel's most
            // mispredicted branch, by far, on a frame reading a table the last
            // frame filled.
            {
                let dpos = dict_idx as usize;
                if dict_idx >= 1 && dpos < dict_end && dpos >= window_low {
                    let ip0 = s0 - iidx;
                    // Four bytes decide it before anything counts, the way
                    // upstream does (`MEM_read32(dictMatch) == MEM_read32(ip0)`,
                    // zstd_fast.c:578). A tag hit is only a candidate, and on
                    // input the dictionary does not describe most of them are
                    // not matches at all: counting first ran the segmented
                    // count from byte zero for every one of them, and it showed
                    // — a fifth of this path's time sat in that counter.
                    //
                    // What it is worth, on 20 000 dictionary frames of a 10 KiB
                    // random fixture (i9, three interleaved rounds of two
                    // prebuilt binaries, with the dfast dictionary loop — which
                    // cannot execute this code — as the control arm): 5387 /
                    // 5463 / 5373 -> 3935 / 3939 / 3943 M cycles, a 27% cut
                    // with no overlap, against 1.4% of drift on the control.
                    // Structured input moves less (339 / 345 / 351 -> 333 /
                    // 333 / 327 M) and input the dictionary describes is flat,
                    // which is the expected shape: there the count would have
                    // succeeded anyway. Against libzstd on the same fixture
                    // and the same counters, the level-1 gap went 2.70x -> 1.85x
                    // in cycles and 3.19x -> 1.99x in instructions.
                    //
                    // The gate emits the same bytes it did without it: frame
                    // md5 is unchanged over three dictionary fixture shapes x
                    // five Fast levels x (with dictionary, without), 30 rows.
                    // Equal compressed LENGTHS would not have shown that — two
                    // different parses can weigh the same.
                    //
                    // The compare needs four bytes on the dictionary side. A
                    // candidate within three bytes of the dictionary's end has
                    // them only by crossing into the input, which is a
                    // different buffer here (upstream's window is contiguous,
                    // so its `MEM_read32` reads across for free), so those few
                    // positions keep the counting form.
                    let m0 = if dpos + 4 <= dict_end {
                        // SAFETY: `dpos + 4 <= dict_end == dict.len()`, and
                        // `ip0 <= ilimit` leaves 8 readable bytes at `ip0`.
                        let (cand4, cur4) =
                            unsafe { (read32(dict.as_ptr().add(dpos)), read32(inp_base.add(ip0))) };
                        if cand4 == cur4 && main_idx < prefix_start_index {
                            // Those four are established, so the count resumes
                            // past them rather than re-reading them.
                            count_forward_dict_2segment(dict, dpos, inp, ip0, 4)
                        } else {
                            0
                        }
                    } else if main_idx < prefix_start_index {
                        count_forward_dict_2segment(dict, dpos, inp, ip0, 0)
                    } else {
                        0
                    };
                    if m0 >= 4 {
                        let mut match_ip = ip0;
                        let mut match_pos = dpos;
                        let mut m_len = m0;
                        // Backward catch-up into the dict (current side in input,
                        // candidate side in the dict prefix).
                        while match_ip > anchor
                            && match_pos > window_low
                            && unsafe { *inp_base.add(match_ip - 1) == dict[match_pos - 1] }
                        {
                            match_ip -= 1;
                            match_pos -= 1;
                            m_len += 1;
                        }
                        // Any four-byte dictionary match is taken, as upstream
                        // takes it (zstd_fast.c:585-595).
                        break Some(DictMatch {
                            lit_end: match_ip,
                            offset: (dict_end + match_ip) - match_pos,
                            hashed: true,
                            m_len,
                            curr: ip0,
                        });
                    }
                }
            }

            // Main match (recent input) — `main_idx` is a slot; the candidate
            // read is at input offset `main_idx - input_index`.
            // INVARIANT: every main-table entry at or over the floor holds an
            // input position of this epoch: the scan stores `off + input_index`
            // and the borrowed priming rebases primed offsets the same way, and
            // the floor is at or over `input_index`'s dictionary part plus the
            // bias. So `main_idx >= prefix_start_index` already implies
            // `main_idx >= input_index`, and the subtraction cannot underflow —
            // no per-candidate range check is needed on the hot path.
            debug_assert!(
                main_idx < prefix_start_index || main_idx >= input_index,
                "a live main-table entry must name an input position: got {main_idx}, input_index={input_index}, floor={prefix_start_index}",
            );
            let main_valid = if USE_CMOV {
                let in_range = main_idx >= prefix_start_index;
                // SAFETY: when `in_range`, `main_idx >= prefix_start_index` and
                // (per the invariant) `>= input_index`, so the difference is a
                // valid input offset with ≥ 4 readable bytes; otherwise
                // `CMOV_DUMMY` (4 bytes) is read instead.
                let mval_addr = if in_range {
                    slot_base.wrapping_add(main_idx as usize)
                } else {
                    CMOV_DUMMY.as_ptr()
                };
                // The bytes first and the floor after them, fenced apart for the
                // reason `match_found` gives.
                if unsafe { read32(slot_base.wrapping_add(s0)) != read32(mval_addr) } {
                    false
                } else {
                    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
                    in_range
                }
            } else {
                main_idx >= prefix_start_index
                    && unsafe {
                        read32(slot_base.wrapping_add(s0))
                            == read32(slot_base.wrapping_add(main_idx as usize))
                    }
            };
            if main_valid {
                let ip0 = s0 - iidx;
                let mut match_ip = ip0;
                let mut match_pos = (main_idx - input_index) as usize;
                let mut m_len = 4 + unsafe {
                    cpl(
                        inp_base.add(ip0 + 4),
                        inp_base.add(match_pos + 4),
                        block_end - (ip0 + 4),
                    )
                };
                while match_ip > anchor
                    && match_pos > 0
                    && (dict_end + match_pos) > window_low
                    && unsafe { *inp_base.add(match_ip - 1) == *inp_base.add(match_pos - 1) }
                {
                    match_ip -= 1;
                    match_pos -= 1;
                    m_len += 1;
                }
                break Some(DictMatch {
                    lit_end: match_ip,
                    offset: match_ip - match_pos,
                    hashed: true,
                    m_len,
                    curr: ip0,
                });
            }

            // Prepare next iteration.
            dict_idx = unsafe {
                dict_lookup::<MLS>(dict_slots, slot_base.wrapping_add(s1), dict_hash_log)
            };
            main_idx = unsafe { *main_tbl.get_unchecked(hash1 as usize) };
            // Taken once every `K_STEP_INCR_DICT` bytes scanned, so a branch
            // as upstream's, not the compare-and-select it compiled to, which
            // ran on every position and chained `step` and `next_step` into it.
            if s1 >= next_step_s {
                cold();
                step += 1;
                next_step_s += K_STEP_INCR_DICT;
            }
            s0 = s1;
            s1 += step;
            if s1 > ilimit_s {
                break None;
            }
            hash0 = hash1;
        };

        let Some(m) = found else {
            break 'outer;
        };

        // The backward extension stops at `anchor`; a repcode hit starts a byte
        // past the probe. The search rotates its repeats on a hashed match, as
        // upstream does; the sequence is coded against the decoder's.
        debug_assert!(m.lit_end >= anchor);
        debug_assert!(m.hashed || m.lit_end > anchor);
        let off_base = scan_off_base(
            &mut dec_rep1,
            &mut dec_rep2,
            m.offset,
            m.lit_end - anchor,
            m.hashed,
        );
        if m.hashed {
            offset_2 = offset_1;
            offset_1 = m.offset as u32;
            rep1_from = m.offset + rep_floor;
        }
        sink.triple(m.lit_end - anchor, off_base, m.m_len);
        ip0 = m.lit_end + m.m_len;
        anchor = ip0;

        if ip0 <= ilimit {
            // Post-match dense fills: a match reaches past `curr` by at least
            // four bytes, so with `ip0 <= ilimit` both lie below `ilimit`.
            debug_assert!(m.curr + 4 <= ip0);
            let h = unsafe { hash_ptr_raw::<MLS>(inp_base.add(m.curr + 2), main_hlog) };
            unsafe { *main_tbl.get_unchecked_mut(h as usize) = (m.curr + 2) as u32 + input_index };
            let h = unsafe { hash_ptr_raw::<MLS>(inp_base.add(ip0 - 2), main_hlog) };
            unsafe { *main_tbl.get_unchecked_mut(h as usize) = (ip0 - 2) as u32 + input_index };
            // Immediate repcode-2 loop, with the bound of the probe above. Only a
            // candidate under that bound can sit in the dict, where
            // `borrowed_candidate_len` routes it.
            while ip0 <= ilimit && offset_2 > 0 {
                let r_off = offset_2 as usize;
                let r_len = if ip0 >= r_off + rep_floor {
                    let cand_off = ip0 - r_off;
                    // SAFETY: `ip0 <= ilimit` leaves 8 readable bytes at `ip0`, and
                    // `cand_off < ip0`. `cpl` is bounded by `block_end - (ip0 + 4)`
                    // on the leading side.
                    if unsafe { read32(inp_base.add(ip0)) != read32(inp_base.add(cand_off)) } {
                        break;
                    }
                    4 + unsafe {
                        cpl(
                            inp_base.add(ip0 + 4),
                            inp_base.add(cand_off + 4),
                            block_end - (ip0 + 4),
                        )
                    }
                } else if dict_end + ip0 >= r_off + window_low {
                    let rep_abs = dict_end + ip0 - r_off;
                    let r_len = unsafe {
                        borrowed_candidate_len(
                            rep_abs, ip0, dict_end, dict, inp, inp_base, block_end, &cpl,
                        )
                    };
                    if r_len < 4 {
                        break;
                    }
                    r_len
                } else {
                    break;
                };
                core::mem::swap(&mut offset_1, &mut offset_2);
                rep1_from = r_off + rep_floor;
                let h = unsafe { hash_ptr_raw::<MLS>(inp_base.add(ip0), main_hlog) };
                unsafe { *main_tbl.get_unchecked_mut(h as usize) = ip0 as u32 + input_index };
                // The emit before this loop set `anchor = ip0`.
                debug_assert_eq!(anchor, ip0);
                let off_base = scan_off_base(&mut dec_rep1, &mut dec_rep2, r_off, 0, false);
                sink.triple(0, off_base, r_len);
                ip0 += r_len;
                anchor = ip0;
            }
        }

        ip1 = ip0 + step_size;
    }

    FastBlockResult {
        rep: if SCAN_CODES_DECODER_REPEATS {
            [dec_rep1 as u32, dec_rep2 as u32]
        } else {
            [offset_1, offset_2]
        },
        tail_literals_len: block_end - anchor,
    }
}

// Per-tier `#[target_feature]` wrappers around the borrowed dual-base dict
// kernel. Each carries the tier's umbrella so the inlined `_impl` (and the
// `common_prefix_len_ptr` it calls for the hot input-match extension) compiles
// with that tier's SIMD — the 32-byte AVX2 / 16-byte SSE4.2 / NEON /
// wasm-simd128 compare instead of the generic word-at-a-time scalar count.
// Same pattern the Dfast / Row backends use. The dict-prefix 2-segment count
// (cold fallback) stays scalar inside `_impl`.
macro_rules! fast_dict_borrowed_wrapper {
    ($(#[$attr:meta])* $name:ident, $cpl:path) => {
        $(#[$attr])*
        #[allow(clippy::too_many_arguments)]
        unsafe fn $name<const MLS: u32, const USE_CMOV: bool>(
            inp: &[u8],
            dict: &[u8],
            block_start: usize,
            block_end: usize,
            main_table: &mut FastHashTable,
            dict_table: &FastHashTable,
            bounds: PrefixBounds,
            rep: [u32; 2],
            step_size: usize,
            sink: &mut impl FastSink,
        ) -> FastBlockResult {
            compress_block_fast_dict_borrowed_impl::<MLS, USE_CMOV, _>(
                inp,
                dict,
                block_start,
                block_end,
                main_table,
                dict_table,
                bounds,
                rep,
                step_size,
                sink,
                // SAFETY: only invoked from within this `#[target_feature]`
                // umbrella, so the tier's CPU features are guaranteed present.
                |l, r, m| unsafe { $cpl(l, r, m) },
            )
        }
    };
}

fast_dict_borrowed_wrapper!(
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-avx2"
    ))]
    #[target_feature(enable = "avx2,bmi2")]
    cbfd_borrowed_avx2_bmi2,
    crate::encoding::fastpath::avx2_bmi2::common_prefix_len_ptr
);

fast_dict_borrowed_wrapper!(
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-sse"
    ))]
    #[target_feature(enable = "sse2")]
    cbfd_borrowed_sse2,
    crate::encoding::fastpath::sse2::common_prefix_len_ptr
);

fast_dict_borrowed_wrapper!(
    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        feature = "kernel-neon"
    ))]
    #[target_feature(enable = "neon")]
    cbfd_borrowed_neon,
    crate::encoding::fastpath::neon::common_prefix_len_ptr
);

fast_dict_borrowed_wrapper!(
    #[cfg(all(
        target_arch = "wasm32",
        target_feature = "simd128",
        feature = "kernel-simd128"
    ))]
    #[target_feature(enable = "simd128")]
    cbfd_borrowed_simd128,
    crate::encoding::fastpath::simd128::common_prefix_len_ptr
);

/// The borrowed dual-base dict kernel compiled for the encoder tier `K`: its
/// per-tier SIMD wrapper, or for the scalar tier the plain body (generic
/// word-at-a-time count, no `#[target_feature]`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_block_fast_dict_borrowed<
    K: crate::encoding::fastpath::EncodeTier,
    const MLS: u32,
    const USE_CMOV: bool,
    S: FastSink,
>(
    inp: &[u8],
    dict: &[u8],
    block_start: usize,
    block_end: usize,
    main_table: &mut FastHashTable,
    dict_table: &FastHashTable,
    bounds: PrefixBounds,
    rep: [u32; 2],
    step_size: usize,
    sink: &mut S,
) -> FastBlockResult {
    // Used by the per-tier match arms below; on a target with no SIMD tier
    // (e.g. wasm32 without simd128) only the scalar fallback compiles and the
    // import is unused.
    #[allow(unused_imports)]
    use crate::encoding::fastpath::FastpathKernel;
    // The scalar fallback: generic word-at-a-time `count_forward` for the input
    // match extension, no SIMD umbrella.
    let scalar = |inp: &[u8],
                  dict: &[u8],
                  main_table: &mut FastHashTable,
                  dict_table: &FastHashTable,
                  sink: &mut S|
     -> FastBlockResult {
        compress_block_fast_dict_borrowed_impl::<MLS, USE_CMOV, _>(
            inp,
            dict,
            block_start,
            block_end,
            main_table,
            dict_table,
            bounds,
            rep,
            step_size,
            sink,
            // SAFETY: `count_forward` is a safe word-at-a-time count; the
            // pointer/length contract is identical to the SIMD tiers.
            |l, r, m| unsafe { count_forward(l, r, l.add(m)) },
        )
    };
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        crate::encoding::fastpath::tier_match!(K {
            #[cfg(feature = "kernel-avx2")]
            FastpathKernel::Avx2Bmi2 => unsafe {
                cbfd_borrowed_avx2_bmi2::<MLS, USE_CMOV>(
                    inp,
                    dict,
                    block_start,
                    block_end,
                    main_table,
                    dict_table,
                    bounds,
                    rep,
                    step_size,
                    sink,
                )
            },
            #[cfg(feature = "kernel-sse")]
            FastpathKernel::Sse2 | FastpathKernel::Sse42 => unsafe {
                cbfd_borrowed_sse2::<MLS, USE_CMOV>(
                    inp,
                    dict,
                    block_start,
                    block_end,
                    main_table,
                    dict_table,
                    bounds,
                    rep,
                    step_size,
                    sink,
                )
            },
            FastpathKernel::Scalar => scalar(inp, dict, main_table, dict_table, sink),
        })
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        feature = "kernel-neon"
    ))]
    {
        crate::encoding::fastpath::tier_match!(K {
            FastpathKernel::Neon => unsafe {
                cbfd_borrowed_neon::<MLS, USE_CMOV>(
                    inp,
                    dict,
                    block_start,
                    block_end,
                    main_table,
                    dict_table,
                    bounds,
                    rep,
                    step_size,
                    sink,
                )
            },
            FastpathKernel::Scalar => scalar(inp, dict, main_table, dict_table, sink),
        })
    }
    #[cfg(all(
        target_arch = "wasm32",
        target_feature = "simd128",
        feature = "kernel-simd128"
    ))]
    {
        crate::encoding::fastpath::tier_match!(K {
            FastpathKernel::Simd128 => unsafe {
                cbfd_borrowed_simd128::<MLS, USE_CMOV>(
                    inp,
                    dict,
                    block_start,
                    block_end,
                    main_table,
                    dict_table,
                    bounds,
                    rep,
                    step_size,
                    sink,
                )
            },
            FastpathKernel::Scalar => scalar(inp, dict, main_table, dict_table, sink),
        })
    }
    #[cfg(not(any(
        target_arch = "x86",
        target_arch = "x86_64",
        all(
            target_arch = "aarch64",
            target_endian = "little",
            feature = "kernel-neon"
        ),
        all(
            target_arch = "wasm32",
            target_feature = "simd128",
            feature = "kernel-simd128"
        )
    )))]
    {
        scalar(inp, dict, main_table, dict_table, sink)
    }
}

#[cfg(test)]
mod tests;
