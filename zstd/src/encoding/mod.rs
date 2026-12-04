//! Zstandard encoder — frame compression, streaming, dictionary support.
//!
//! Five entry points cover the common use cases:
//!
//! * [`compress`] — one-shot helper that builds a self-contained
//!   Zstandard frame from a `Read` source to a `Write` sink. The
//!   input is consumed incrementally from `Read`, so input buffering
//!   stays bounded; however, the compressed output is buffered in
//!   memory until the frame is complete so the Frame Content Size
//!   field can be filled in the header — peak memory is
//!   `O(compressed_size)` (worst-case `O(input_size)` for
//!   incompressible payloads, plus a small frame overhead). The
//!   savings vs [`compress_to_vec`] come from not materialising the
//!   input alongside the output.
//! * [`compress_to_vec`] — same one-shot path as [`compress`] but
//!   the input is eagerly drained into an internal `Vec` first
//!   (`read_to_end`) so the encoder can be handed a `&[u8]` and a
//!   precise source-size hint. Peak memory is therefore ≈
//!   `input_size + output_size`; prefer [`compress`] or
//!   [`StreamingEncoder`] when the input is large or unbounded.
//! * [`StreamingEncoder`] — implements [`crate::io::Write`], which
//!   re-exports [`std::io::Write`] under the `std` feature and falls
//!   back to a `no_std`-friendly trait otherwise. Accepts bytes
//!   incrementally and flushes compressed output as blocks fill.
//!   Requires `set_pledged_content_size` before the first write if
//!   the Frame Content Size field is to be populated.
//! * [`CompressionContext`] — the reusable state behind
//!   [`StreamingEncoder`], with the output passed to each call: compresses
//!   frame after frame with one set of settings, one attached dictionary and
//!   one set of match-finder allocations, as upstream's `ZSTD_CCtx` does.
//! * [`FrameCompressor`] — lower-level builder that owns the matcher and
//!   the per-frame configuration; the streaming and one-shot helpers are
//!   thin wrappers over it. Reach for it when you need to swap in a custom
//!   [`Matcher`] implementation or share the matcher across frames.
//!
//! Compression intensity is selected via [`CompressionLevel`], which
//! provides both named presets (`Fastest`, `Default`, `Better`, `Best`) and
//! numeric levels (`from_level(n)`) that mirror C zstd's level numbering
//! (negative for ultra-fast, `0` = default, `1..=22` for the standard
//! range).
//!
//! All produced frames are valid RFC 8878 Zstandard streams and decode
//! through both this crate's [`crate::decoding`] module and upstream C zstd.
//!
//! For memory budgeting, [`estimated_compression_workspace_bytes`] reports
//! the approximate steady-state heap footprint of a one-shot compression at
//! a given level (window + match-finder tables + block staging).

pub(crate) mod block_header;
pub(crate) mod block_ledger;
pub(crate) mod blocks;
pub(crate) mod cparams;
pub(crate) mod dict_attach;
pub(crate) mod fastpath;
pub(crate) mod frame_header;
pub(crate) mod incompressible;
pub(crate) mod match_generator;
pub(crate) mod util;

// `#111` encoder architecture rewrite. `cost_model`, `opt`,
// `strategy`, `dfast`, `row`, and `simple` host the relocated
// cost-model types, the optimal-parser plain-data types, the
// const-generic [`strategy::Strategy`] trait + per-level [`strategy::
// StrategyTag`] dispatcher, and the Dfast / Row / Simple matchers
// respectively. `match_table::helpers` hosts the shared match-finder
// primitives. The rewrite plan is tracked in
// <https://github.com/structured-world/structured-zstd/issues/111>;
// per-phase boundaries are `perf/post-pr-110-baseline` (start),
// `perf/post-pr-121-baseline` (post-Phase-2).
#[cfg(feature = "kernel-trace")]
#[doc(hidden)]
pub mod branch_profile;
pub(crate) mod bt;
pub(crate) mod cost_model;
pub(crate) mod dfast;
pub(crate) mod hc;
#[cfg(test)]
pub(crate) mod lazy_parse;
// LDM hashes each `min_match_length` window with XXH64 (upstream zstd
// `zstd_ldm.c:315`), so the `ldm` feature implies `hash` and the
// `twox-hash` dependency it pulls in. `BtMatcher::ldm_producer` and the
// `cfg(feature = "ldm")` blocks inside `BtMatcher::prepare_ldm_candidates` /
// `BtMatcher::reset` carry the same gate; the call site in
// `hc::optimal::HcMatchGenerator::start_matching_optimal` invokes
// `prepare_ldm_candidates` unconditionally because the gating is internal to
// the method body (without the feature it shrinks to an
// `ldm_sequences.clear()` stub).
pub(crate) mod block_input;
#[cfg(feature = "ldm")]
pub(crate) mod ldm;
pub(crate) mod match_table;
pub(crate) mod opt;
pub(crate) mod ring;
pub(crate) mod row;
pub mod sequences;
pub(crate) mod simple;
pub(crate) mod strategy;
pub(crate) mod workspace;

pub(crate) mod frame_compressor;
#[cfg(feature = "lsm")]
pub mod frame_emit_info;
mod levels;
pub(crate) mod parameters;
#[cfg(feature = "bench-internals")]
pub mod sequence_capture;
mod streaming_encoder;
pub use frame_compressor::{DictionaryHold, EncoderDictionary, FrameCompressor};
#[cfg(feature = "lsm")]
pub use frame_emit_info::{BlockType, FrameBlock, FrameEmitInfo};
pub use levels::config::{
    estimated_bt_strategy_extra_bytes, estimated_compression_workspace_bytes,
    estimated_compression_workspace_bytes_for_parameters,
    estimated_compression_workspace_bytes_for_run,
    estimated_compression_workspace_bytes_for_source, estimated_dictionary_table_bytes,
};
pub use match_generator::MatchGeneratorDriver;
pub use parameters::{
    Bounds, CParameter, CompressionParameters, CompressionParametersBuilder, DictionaryAttachMode,
    LevelParameters, LiteralCompressionMode, ParameterError, RowMatchFinderMode, Strategy,
};
pub use streaming_encoder::{CompressionContext, StreamingEncoder};
pub use workspace::HistoryBuf;

/// Name of the kernel tier the match finders run for this process (`scalar`,
/// `sse2`, `sse4.2`, `avx2`, `neon`, `simd128`), chosen by run-time CPU
/// detection under any [`set_cpu_ceiling`](crate::set_cpu_ceiling).
///
/// # Examples
/// ```
/// let name = structured_zstd::encoding::active_match_kernel_name();
/// assert!(!name.is_empty());
/// ```
pub fn active_match_kernel_name() -> &'static str {
    fastpath::select_kernel().name()
}

use crate::io::{Read, Write};
use alloc::vec::Vec;

/// The byte `bytes` repeats throughout, when it is one byte repeated (an empty
/// slice repeats none). The first bytes are compared in place: almost every
/// block and literals section differs within them, so that answer comes with
/// no call. Past them it is asked as whether the slice equals itself shifted
/// by one, a `memcmp` over the rest: vectorised, where a scan that stops at
/// the first other byte runs a byte at a time.
#[inline]
pub(crate) fn repeated_byte(bytes: &[u8]) -> Option<u8> {
    const HEAD: usize = 16;
    let (&first, rest) = bytes.split_first()?;
    let head = rest.len().min(HEAD);
    for &byte in &rest[..head] {
        if byte != first {
            return None;
        }
    }
    // `rest[head..]` is `bytes[head + 1..]`, each byte against the one before.
    (rest[head..] == bytes[head..rest.len()]).then_some(first)
}

/// Convenience function to compress some source into a target without reusing any resources of the compressor
/// ```rust
/// use structured_zstd::encoding::{compress, CompressionLevel};
/// let data: &[u8] = &[0,0,0,0,0,0,0,0,0,0,0,0];
/// let mut target = Vec::new();
/// compress(data, &mut target, CompressionLevel::Fastest);
/// ```
pub fn compress<R: Read, W: Write>(source: R, target: W, level: CompressionLevel) {
    let mut frame_enc = FrameCompressor::new(level);
    frame_enc.set_source(source);
    frame_enc.set_drain(target);
    frame_enc.compress();
}

/// Convenience function to compress some source into a Vec without reusing any resources of the compressor.
///
/// This helper eagerly buffers the full input (`Read`) before compression so it
/// can provide a source-size hint to the one-shot encoder path. Peak memory can
/// therefore be roughly `input_size + output_size`. For very large payloads or
/// tighter memory budgets, prefer streaming APIs such as [`StreamingEncoder`].
///
/// **This is NOT a streaming API.** The source is fully buffered
/// into a `Vec<u8>` before any compression work begins, so peak input
/// memory is bounded by `source.len()` (not "constant regardless of
/// payload size" as a stream-shaped encoder would offer). If the
/// source is large enough that holding it in memory is not acceptable,
/// use [`StreamingEncoder`] which consumes chunks incrementally
/// without the up-front Vec build.
///
/// This helper drives `read_to_end` to materialize the full source
/// into a `Vec<u8>` before forwarding the slice to
/// [`compress_slice_to_vec`]. For a `Read` whose size is unknown ahead
/// of time, `read_to_end` grows that input `Vec` via power-of-two
/// doubling: peak input allocation can be up to 2× the final source
/// length transiently. The live working set on this entry point is
/// roughly `input.capacity()` plus the block-accumulation buffer and
/// per-block scratch carried by [`compress_slice_to_vec`], plus the
/// exactly-sized output `Vec`. [`StreamingEncoder`] avoids the input
/// materialization step entirely and is the right entry point when
/// the source is large or unbounded.
///
/// ```rust
/// use structured_zstd::encoding::{compress_to_vec, CompressionLevel};
/// let data: &[u8] = &[0,0,0,0,0,0,0,0,0,0,0,0];
/// let compressed = compress_to_vec(data, CompressionLevel::Fastest);
/// ```
pub fn compress_to_vec<R: Read>(source: R, level: CompressionLevel) -> Vec<u8> {
    let mut source = source;
    let mut input = Vec::new();
    source.read_to_end(&mut input).unwrap();
    compress_slice_to_vec(input.as_slice(), level)
}

/// Compress a contiguous byte slice into a fresh `Vec<u8>` without the
/// input-buffering step that [`compress_to_vec`] performs to adapt a
/// `Read` source.
///
/// One-shot wrapper over
/// [`FrameCompressor::compress_independent_frame`]: the input is read by
/// reference (the eligible Fast path scans it in place, no per-block
/// history copy), and the returned `Vec` is allocated exactly once at the
/// final frame size after compression. Peak transient memory is the
/// block-accumulation buffer (grown via amortized doubling, ≈ 2× current
/// compressed size at the last realloc) plus the exactly-sized output. The
/// worst-case compressed-size bound is never pinned upfront, so a highly
/// compressible 100 MiB input does not charge ~100 MiB of worst-case
/// expansion against peak.
///
/// To compress many slices, construct one [`FrameCompressor`] and call
/// [`compress_independent_frame_into`](FrameCompressor::compress_independent_frame_into)
/// in a loop instead, which reuses the matcher tables, scratch, and output
/// buffer across frames (this function allocates and primes from scratch
/// each call).
///
/// # Panics
///
/// Panics on encoder error (matches the failure surface of
/// [`compress_to_vec`], which this function backs). Out-of-memory during
/// the output / per-block scratch allocations is handled by the global
/// allocator's abort policy. The slice/Vec entry points mirror the upstream zstd
/// `ZSTD_compress` shape (no error return on the bulk path).
///
/// ```rust
/// use structured_zstd::encoding::{compress_slice_to_vec, CompressionLevel};
/// let data: &[u8] = &[0,0,0,0,0,0,0,0,0,0,0,0];
/// let compressed = compress_slice_to_vec(data, CompressionLevel::Fastest);
/// ```
pub fn compress_slice_to_vec(source: &[u8], level: CompressionLevel) -> Vec<u8> {
    // Bare `FrameCompressor` resolves all three type params to their
    // defaults (`&'static [u8]` reader, `Vec<u8>` drain, MatchGeneratorDriver);
    // neither the reader nor the drain is used by the in-place
    // `compress_independent_frame` path.
    let mut enc: FrameCompressor = FrameCompressor::new(level);
    enc.compress_independent_frame(source)
}

/// Worst-case compressed-frame size for an input of `src_size` bytes.
///
/// A destination buffer of this size is always large enough to hold the
/// output of [`compress_slice_to_vec`] (or any single-frame compression) for
/// an input of `src_size` bytes, so a caller sizing a fixed buffer once (the
/// shape the C `ZSTD_compress` entry point needs) never has to grow it.
///
/// Mirrors the upstream `ZSTD_COMPRESSBOUND` formula exactly:
/// `src_size + (src_size >> 8) + margin`, where `margin` is
/// `(128 KiB - src_size) >> 11` for inputs below 128 KiB and `0` otherwise.
/// The margin guarantees `bound(a) + bound(b) <= bound(a + b)` for blocks of
/// at least 128 KiB, which keeps multi-frame concatenation sizing sound.
///
/// Saturates at [`usize::MAX`] if the formula would overflow on a
/// pathologically large `src_size` — no allocation that large can exist, so
/// the saturated value is the correct "cannot fit" sentinel rather than a
/// masked wrap.
///
/// ```rust
/// use structured_zstd::encoding::{compress_bound, compress_slice_to_vec, CompressionLevel};
/// let data = [7u8; 4096];
/// assert!(compress_slice_to_vec(&data, CompressionLevel::Default).len() <= compress_bound(data.len()));
/// ```
pub const fn compress_bound(src_size: usize) -> usize {
    const LOWER: usize = 128 * 1024;
    let margin = if src_size < LOWER {
        (LOWER - src_size) >> 11
    } else {
        0
    };
    // Saturating is the correct UPPER-BOUND semantic here, not a masked bug:
    // this is a public API over an arbitrary `usize`, and the largest meaningful
    // bound is `usize::MAX`. A real slice is at most `isize::MAX` bytes, so the
    // `* 1.004 + margin` cannot overflow for genuine inputs; the saturation only
    // caps a pathological caller-supplied size at the representable ceiling.
    src_size
        .saturating_add(src_size >> 8)
        .saturating_add(margin)
}

/// Compress a byte slice into a fresh `Vec<u8>` using fine-grained
/// [`CompressionParameters`] (#27) instead of a bare
/// [`CompressionLevel`].
///
/// One-shot wrapper over [`FrameCompressor::set_parameters`] +
/// [`FrameCompressor::compress_independent_frame`]. The produced frame is
/// a valid RFC 8878 stream regardless of the knobs chosen.
///
/// ```rust
/// use structured_zstd::encoding::{
///     compress_with_parameters, CompressionLevel, CompressionParameters, Strategy,
/// };
/// let data: &[u8] = b"the quick brown fox jumps over the lazy dog";
/// let params = CompressionParameters::builder(CompressionLevel::Level(5))
///     .strategy(Strategy::Greedy)
///     .build()
///     .unwrap();
/// let compressed = compress_with_parameters(data, &params);
/// assert!(!compressed.is_empty());
/// ```
pub fn compress_with_parameters(source: &[u8], params: &CompressionParameters) -> Vec<u8> {
    let mut enc: FrameCompressor = FrameCompressor::new(params.level());
    enc.set_parameters(params);
    enc.compress_independent_frame(source)
}

/// The compression mode used impacts the speed of compression,
/// and resulting compression ratios. Faster compression will result
/// in worse compression ratios, and vice versa.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompressionLevel {
    /// This level does not compress the data at all, and simply wraps
    /// it in a Zstandard frame.
    Uncompressed,
    /// This level is roughly equivalent to Zstd compression level 1
    Fastest,
    /// This level uses the crate's dedicated `dfast`-style matcher to
    /// target a better speed/ratio tradeoff than [`CompressionLevel::Fastest`].
    ///
    /// It represents this crate's "default" compression setting and may
    /// evolve in future versions as the implementation moves closer to
    /// reference zstd level 3 behavior.
    Default,
    /// This level is roughly equivalent to Zstd level 7.
    ///
    /// Uses the hash-chain matcher with a lazy2 matching strategy: the encoder
    /// evaluates up to two positions ahead before committing to a match,
    /// trading speed for a better compression ratio than [`CompressionLevel::Default`].
    Better,
    /// This level is equivalent to Zstd level 13.
    ///
    /// Uses the lazy2 parse over the binary-tree match finder (`btlazy2`),
    /// the first level of the deep band that strictly dominates every level
    /// below it on ratio; compared to [`CompressionLevel::Better`] it
    /// trades speed for the best ratio of the named presets.
    Best,
    /// Numeric compression level.
    ///
    /// Levels 1–22 correspond to the C zstd level numbering.  Higher values
    /// produce smaller output at the cost of more CPU time.  Negative values
    /// select ultra-fast modes that trade ratio for speed.  Level 0 is
    /// treated as [`DEFAULT_LEVEL`](Self::DEFAULT_LEVEL), matching C zstd
    /// semantics.
    ///
    /// Named variants map to specific numeric levels:
    /// [`Fastest`](Self::Fastest) = 1, [`Default`](Self::Default) = 3,
    /// [`Better`](Self::Better) = 7, [`Best`](Self::Best) = 13.
    /// [`Best`](Self::Best) remains the highest-ratio named preset, but
    /// [`Level`](Self::Level) values above 13 can target stronger (slower)
    /// tuning than the named hierarchy.
    ///
    /// Levels above 13 use progressively larger windows and deeper search.
    /// Levels 16–17 use a `btopt`-style price parser, 18 uses `btultra`,
    /// and 19–22 use a `btultra2`-style two-pass selection profile.
    ///
    /// Semver note: this variant was added after the initial enum shape and
    /// is a breaking API change for downstream crates that exhaustively
    /// `match` on [`CompressionLevel`] without a wildcard arm.
    Level(i32),
}

impl CompressionLevel {
    /// The minimum supported numeric compression level (ultra-fast mode).
    pub const MIN_LEVEL: i32 = -131072;
    /// The maximum supported numeric compression level.
    pub const MAX_LEVEL: i32 = 22;
    /// The default numeric compression level (equivalent to [`Default`](Self::Default)).
    pub const DEFAULT_LEVEL: i32 = 3;

    /// Create a compression level from a numeric value.
    ///
    /// Returns named variants for canonical levels (`0`/`3`, `1`, `7`, `13`)
    /// and [`Level`](Self::Level) for all other values.
    ///
    /// With the default matcher backend (`MatchGeneratorDriver`), values
    /// outside [`MIN_LEVEL`](Self::MIN_LEVEL)..=[`MAX_LEVEL`](Self::MAX_LEVEL)
    /// are silently clamped during built-in level parameter resolution.
    pub const fn from_level(level: i32) -> Self {
        match level {
            0 | Self::DEFAULT_LEVEL => Self::Default,
            1 => Self::Fastest,
            7 => Self::Better,
            13 => Self::Best,
            _ => Self::Level(level),
        }
    }
}

/// The sizes of a dictionary handed to [`Matcher::set_dictionary_size_hint`].
///
/// Upstream picks the CDict's cParams tier from the size of the serialized
/// dictionary buffer (`ZSTD_createCDict(dictBuffer, dictSize, level)`, header
/// and entropy tables included), while the dictionary tables and the attach
/// cutoffs are sized from the content that is actually indexed.
///
/// # Examples
/// ```
/// use structured_zstd::encoding::DictionarySizes;
/// let sizes = DictionarySizes::raw_content(4096);
/// assert_eq!(sizes.serialized, sizes.content);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DictionarySizes {
    /// Bytes of dictionary content the matcher indexes.
    pub content: usize,
    /// Bytes of the serialized dictionary (the CDict cParams tier key); equal
    /// to `content` for a raw-content dictionary.
    pub serialized: usize,
    /// The dictionary was prepared for a compression level of its own (see
    /// [`EncoderDictionary::with_level_of_its_own`]), so a frame that outgrows it
    /// resolves its own parameters (see [`dictionary_describes_frame`]).
    pub prepared_at_level: bool,
}

impl DictionarySizes {
    /// Sizes of a raw-content dictionary: nothing but the content is
    /// serialized, and it carries no level of its own.
    pub const fn raw_content(len: usize) -> Self {
        Self {
            content: len,
            serialized: len,
            prepared_at_level: false,
        }
    }
}

/// Bytes below which a frame is still about its dictionary rather than about
/// its own content (upstream `ZSTD_USE_CDICT_PARAMS_SRCSIZE_CUTOFF`).
const DICTIONARY_DESCRIBES_FRAME_BELOW: u64 = 128 * 1024;
/// Multiple of the dictionary's content below which the same holds however
/// large both are (upstream `ZSTD_USE_CDICT_PARAMS_DICTSIZE_MULTIPLIER`).
const DICTIONARY_DESCRIBES_FRAME_MULTIPLE: u64 = 6;

/// Whether a dictionary of `dict_content` bytes still describes a frame over
/// `src_size` bytes (`None` = not yet known), so that the shape it was prepared
/// with is the frame's too.
///
/// A source under 128 KiB, or under six times the dictionary, is about the
/// dictionary: the tables it was prepared with are the right ones and can be
/// searched in place. Past that the frame is about its own content, and a shape
/// chosen for a dictionary undersizes it. A frame of unknown size keeps the
/// dictionary's shape, having nothing better to go on. Upstream weighs the same
/// three things at `ZSTD_compressBegin_internal` (zstd_compress.c:5254).
///
/// A size of `u64::MAX` is the encoder's "unknown" sentinel, not a source of
/// that many bytes, and counts as unknown here too.
///
/// This is the codec's rule, exported so that every surface in front of it
/// (the C ABI included) asks rather than re-deciding.
///
/// # Examples
/// ```
/// use structured_zstd::encoding::dictionary_describes_frame;
///
/// // A few kilobytes against a 4 KiB dictionary: about the dictionary.
/// assert!(dictionary_describes_frame(4096, Some(8192)));
/// // A megabyte against the same: about itself.
/// assert!(!dictionary_describes_frame(4096, Some(1 << 20)));
/// // Unknown, so there is nothing better than the dictionary's own shape.
/// assert!(dictionary_describes_frame(4096, None));
/// assert!(dictionary_describes_frame(4096, Some(u64::MAX)));
/// ```
pub fn dictionary_describes_frame(dict_content: usize, src_size: Option<u64>) -> bool {
    if dict_content == 0 {
        return false;
    }
    let Some(src) = src_size.filter(|size| *size != crate::encoding::cparams::CONTENTSIZE_UNKNOWN)
    else {
        return true;
    };
    // Asked as a division rather than `src < dict * 6`: this is public, so the
    // dictionary is whatever the caller names, and six times a large one does
    // not fit the type. For integers the two are the same question, and a
    // division of a `u64` by a constant cannot overflow.
    src < DICTIONARY_DESCRIBES_FRAME_BELOW
        || src / DICTIONARY_DESCRIBES_FRAME_MULTIPLE < dict_content as u64
}

/// Trait used by the encoder that users can use to extend the matching facilities with their own algorithm
/// making their own tradeoffs between runtime, memory usage and compression ratio
///
/// The matcher owns the input: the encoder reads the data to be compressed
/// straight into the matcher's [`HistoryBuf`] through
/// [`fill_in_place`](Self::fill_in_place), where it waits, uncommitted, until
/// the encoder has chosen where the next block ends. The encoder then claims
/// the block with [`commit_filled`](Self::commit_filled) and either calls
/// `start_matching` or, if the block is deemed not worth compressing,
/// `skip_matching`. Bytes left uncommitted head the next block.
///
/// This is repeated until no more data is left to be compressed.
pub trait Matcher {
    /// The block most recently claimed by [`commit_filled`](Self::commit_filled).
    fn get_last_space(&mut self) -> &[u8];
    /// Read input straight into the matcher's history buffer.
    ///
    /// `fill` is handed the buffer, with room for `capacity` more bytes, to
    /// append to, and returns `(appended, eof)`, which this returns. The bytes
    /// are then readable through [`uncommitted_input`](Self::uncommitted_input)
    /// but are NOT yet part of the match window: the encoder chooses the block
    /// boundary (the pre-split pass needs the bytes to decide) and then calls
    /// [`commit_filled`](Self::commit_filled). Whatever is left over stays in
    /// the buffer and becomes the head of the next block, so a carried split
    /// remainder costs no copy.
    fn fill_in_place(
        &mut self,
        capacity: usize,
        fill: &mut dyn FnMut(&mut HistoryBuf) -> (usize, bool),
    ) -> (usize, bool);
    /// Bytes read by [`fill_in_place`](Self::fill_in_place) that no block has
    /// claimed yet.
    fn uncommitted_input(&self) -> &[u8];
    /// Claim `len` bytes from the head of
    /// [`uncommitted_input`](Self::uncommitted_input) as the next block.
    fn commit_filled(&mut self, len: usize);
    /// Just process the data in the last committed space for future matching.
    fn skip_matching(&mut self);
    /// Hint-aware skip path used internally to thread a precomputed block
    /// incompressibility verdict to matcher backends.
    ///
    /// Default implementation preserves backwards compatibility for external
    /// custom matchers by delegating to [`skip_matching`](Self::skip_matching).
    fn skip_matching_with_hint(&mut self, _incompressible_hint: Option<bool>) {
        self.skip_matching();
    }
    /// Process the data in the last committed space for future matching AND
    /// report its sequences, in order, covering the whole block (see
    /// [`Sequence`]).
    fn start_matching(&mut self, handle_sequence: impl FnMut(Sequence));
    /// Reset this matcher so it can be used for the next new frame
    fn reset(&mut self, level: CompressionLevel);
    /// Reset for the next frame at `level`, as [`reset`](Self::reset), with
    /// the compression context's workspace to take tables from rather than
    /// allocating them. The context calls this in place of `reset`, once per
    /// frame.
    ///
    /// The workspace type cannot be named outside this crate, so a matcher
    /// defined elsewhere can neither override nor call this: it keeps the
    /// default, which resets and keeps its own allocations. That is what makes
    /// the workspace's regions sound to hand out: only the context lays it out,
    /// and only for the matcher it is resetting.
    #[doc(hidden)]
    fn reset_in_workspace(
        &mut self,
        level: CompressionLevel,
        _workspace: &mut workspace::Workspace,
    ) {
        self.reset(level);
    }
    /// Move whatever this matcher holds in a compression context's workspace
    /// into allocations of its own, before it leaves that context. Only a
    /// matcher that takes [`reset_in_workspace`](Self::reset_in_workspace)
    /// holds anything there.
    #[doc(hidden)]
    fn leave_workspace(&mut self) {}
    /// The built-in matcher, when this is it. The encoder then runs its
    /// backends compiled for the kernel tier it chose for the block, rather
    /// than through [`start_matching`](Self::start_matching), which leaves the
    /// tier to the matcher. Every other matcher keeps the default.
    #[doc(hidden)]
    #[inline]
    fn builtin_driver(&mut self) -> Option<&mut match_generator::MatchGeneratorDriver> {
        None
    }
    /// Provide a hint about the total uncompressed size for the next frame.
    ///
    /// Implementations may use this to select smaller hash tables and windows
    /// for small inputs, matching the C zstd source-size-class behavior.
    /// Called before [`reset`](Self::reset) when the caller knows the input
    /// size (e.g. from pledged content size or file metadata).
    ///
    /// The default implementation is a no-op for custom matchers and
    /// test stubs. The built-in runtime matcher (`MatchGeneratorDriver`)
    /// overrides this hook and applies the hint during level resolution.
    fn set_source_size_hint(&mut self, _size: u64) {}
    /// Hint the sizes of the dictionary that will be primed into the next
    /// frame. The built-in runtime matcher resolves the frame's cParams from
    /// the dictionary's CDict tier (upstream `ZSTD_createCDict`, keyed by the
    /// serialized size) and sizes its dictionary tables from the content.
    /// Default no-op for custom matchers and test stubs; consumed at the next
    /// [`reset`](Self::reset).
    fn set_dictionary_size_hint(&mut self, _sizes: DictionarySizes) {}
    /// Drop any per-frame fine-grained parameter overrides installed via
    /// the public parameter API, reverting to plain level-based geometry
    /// at the next [`reset`](Self::reset). Called by
    /// [`FrameCompressor::set_compression_level`](crate::encoding::FrameCompressor::set_compression_level)
    /// so switching back to a bare level after a customized frame does not
    /// keep the old overrides sticky. Default no-op for custom matchers.
    fn clear_param_overrides(&mut self) {}
    /// Prime matcher state with dictionary history before compressing the next frame.
    /// Default implementation is a no-op for custom matchers that do not support this.
    fn prime_with_dictionary(&mut self, _dict_content: &[u8], _offset_hist: [u32; 3]) {}
    /// Whether the most recent [`reset`](Self::reset) re-borrowed a resident
    /// attach-mode dictionary (kept the dict bytes + cached index in place).
    /// When `true` the caller MUST skip [`Self::prime_with_dictionary`] and only
    /// reapply the offset history via [`Self::reapply_resident_dictionary`].
    fn dictionary_is_resident(&self) -> bool {
        false
    }
    /// Reapply the dictionary's offset history to a re-borrowed frame — the cheap
    /// tail of priming, without the dict commit / re-index. Default no-op.
    fn reapply_resident_dictionary(&mut self, _offset_hist: [u32; 3]) {}
    /// CDict-equivalent fast path for repeated frames sharing one dictionary.
    /// Restore the matcher state captured by [`Self::capture_primed_dictionary`]
    /// at the SAME level (a table copy) instead of re-running
    /// [`Self::prime_with_dictionary`] (which re-hashes every dictionary
    /// position). Returns `true` when a matching snapshot was restored;
    /// `false` (the default) means the caller must prime then capture.
    fn restore_primed_dictionary(&mut self, _level: CompressionLevel) -> bool {
        false
    }
    /// Snapshot the post-prime matcher state for the given level so later
    /// frames can [`Self::restore_primed_dictionary`] it. Default no-op.
    fn capture_primed_dictionary(&mut self, _level: CompressionLevel) {}
    /// Drop any captured prime snapshot (dictionary or level changed).
    /// Default no-op.
    fn invalidate_primed_dictionary(&mut self) {}
    /// Seed matcher cost model with dictionary entropy tables before the next frame.
    /// Default implementation is a no-op for custom matchers.
    fn seed_dictionary_entropy(
        &mut self,
        _huff: Option<&crate::huff0::huff0_encoder::HuffmanTable>,
        _ll: Option<&crate::fse::fse_encoder::FSETable>,
        _ml: Option<&crate::fse::fse_encoder::FSETable>,
        _of: Option<&crate::fse::fse_encoder::FSETable>,
    ) {
    }
    /// Returns whether this matcher can consume dictionary priming state and produce
    /// dictionary-dependent sequences. Defaults to `false` for custom matchers.
    fn supports_dictionary_priming(&self) -> bool {
        false
    }
    /// Whether a sample of `block` hashes to a match in an attached dictionary.
    /// The raw-fast-path uses this to avoid skipping the scan on a block that
    /// looks incompressible but compresses against the dictionary (an external
    /// match the block's own content cannot reveal). Defaults to `false` for
    /// custom matchers (and the no-dict case), leaving the content-only verdict.
    fn block_samples_match_dict(&self, _block: &[u8]) -> bool {
        false
    }
    /// Whether this matcher finds matches beyond what its regular tables
    /// reach (long-distance matching). A block that looks incompressible can
    /// then still be a repeat from far back, so the encoder searches every
    /// block instead of writing one off on a sample. Defaults to `false`.
    fn matches_beyond_window_tables(&self) -> bool {
        false
    }
    /// Where to cut the next block, given the cut the block splitter
    /// proposes `cut` bytes into the `window` bytes of
    /// [`uncommitted_input`](Self::uncommitted_input) it looked at. A matcher
    /// that already knows a match crossing the cut moves it out of the match,
    /// at most to `window`; cutting inside one only makes the next block
    /// start by repeating it. Defaults to `cut`.
    fn settle_block_cut(&mut self, window: usize, cut: usize) -> usize {
        let _ = window;
        cut
    }
    /// The length the next block must take when this matcher lays the blocks
    /// out itself (a replayed parse with block delimiters), or `None` to leave
    /// the cut to the encoder. A block so laid out is written as one physical
    /// block, held to the block size. Defaults to `None`.
    fn fixed_block_len(&self) -> Option<usize> {
        None
    }
    /// Heap bytes this matcher's allocations hold (tables, history, scratch),
    /// excluding the inline struct itself. Lets a context report its true
    /// footprint via `ZSTD_sizeof_CCtx`. Defaults to `0` for custom matchers.
    fn heap_size(&self) -> usize {
        0
    }
    /// The size of the window the decoder will need to execute all sequences produced by this matcher.
    ///
    /// Must return a positive (non-zero) value; returning 0 causes
    /// [`StreamingEncoder`] to reject the first write with an invalid-input error
    /// (`InvalidInput` with `std`, `Other` with `no_std`).
    ///
    /// Must remain stable for the lifetime of a frame.
    /// It may change only after `reset()` is called for the next frame
    /// (for example because the compression level changed).
    fn window_size(&self) -> u64;
}

/// Sequences that a [`Matcher`] can produce, in block order.
///
/// A sequence names lengths, not bytes: the literals are the block's own bytes,
/// and the encoder reads them from the block by position. The sequences of a
/// block therefore cover it from its first byte, in order, each one's literals
/// followed by its match, with any trailing literals last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sequence {
    /// `literal_len` literal bytes, then `match_len` bytes copied from `offset`
    /// bytes back in the decoded data.
    Triple {
        literal_len: usize,
        offset: usize,
        match_len: usize,
    },
    /// The block's trailing literals, after its last match. Reported last.
    Literals { len: usize },
}

#[cfg(test)]
mod compress_bound_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
