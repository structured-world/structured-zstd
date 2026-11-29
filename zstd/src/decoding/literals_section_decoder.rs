//! This module contains the decompress_literals function, used to take a
//! parsed literals header and a source and decompress it.

use super::super::blocks::literals_section::{LiteralsSection, LiteralsSectionType};
use super::buffer_backend::WILDCOPY_OVERLENGTH;
use super::scratch::{ByteScratch, HuffmanScratch};
use crate::bit_io::BitReaderReversed;
#[cfg(all(target_arch = "x86_64", feature = "kernel-avx2"))]
use crate::cpu_kernel::Avx2Kernel;
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    feature = "kernel-bmi2"
))]
use crate::cpu_kernel::Bmi2Kernel;
#[cfg(all(target_arch = "aarch64", feature = "kernel-neon"))]
use crate::cpu_kernel::NeonKernel;
#[cfg(all(
    target_arch = "aarch64",
    feature = "kernel-sve",
    any(feature = "std", target_feature = "sve"),
))]
use crate::cpu_kernel::SveKernel;
#[cfg(all(target_arch = "x86_64", feature = "kernel-vbmi2"))]
use crate::cpu_kernel::Vbmi2Kernel;
#[cfg(test)]
use crate::cpu_kernel::detect_cpu_kernel;
use crate::cpu_kernel::{CpuKernel, CpuKernelTag, ScalarKernel};
use crate::decoding::dictionary::Dictionary;
use crate::decoding::errors::DecompressLiteralsError;
use crate::huff0::HuffmanDecoder;
#[cfg(test)]
use alloc::vec::Vec;

/// Decode and decompress the provided literals section into `target`, returning the number of bytes read.
/// Test-only Vec-output wrapper retained for the existing roundtrip
/// test suite, which asserts the literal byte stream lands fully
/// in a Vec. Production callers use [`decode_literals_zerocopy`].
#[cfg(test)]
pub fn decode_literals(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut Vec<u8>,
) -> Result<u32, DecompressLiteralsError> {
    match section.ls_type {
        LiteralsSectionType::Raw => {
            target.extend(&source[0..section.regenerated_size as usize]);
            Ok(section.regenerated_size)
        }
        LiteralsSectionType::RLE => {
            target.resize(target.len() + section.regenerated_size as usize, source[0]);
            Ok(1)
        }
        LiteralsSectionType::Compressed | LiteralsSectionType::Treeless => {
            // Standalone entry point: nobody upstream owns a resolved tag, so
            // this is where detection belongs — once, on the way in, ahead of
            // the decode rather than inside it.
            let bytes_read =
                decompress_literals(section, scratch, dict, source, target, detect_cpu_kernel())?;
            Ok(bytes_read)
        }
    }
}

/// Result of [`decode_literals_zerocopy`]. For Raw sections this is a
/// borrow straight into the input — no memcpy. For RLE / HUF
/// sections it's a borrow of the scratch `literals_buffer` where the
/// data was materialised.
pub struct LiteralsView<'a> {
    /// The literal bytes, followed by at least [`WILDCOPY_OVERLENGTH`] more
    /// readable bytes WHEN THE CALLER ASKED FOR SLACK. The executor's copiers
    /// read the literal length rounded up to their stride (and 16 bytes
    /// whatever the length), so that slack is what lets them do it without
    /// asking per sequence whether it is there.
    ///
    /// A block with no sequences runs no copiers, asks for no slack, and gets a
    /// view that ends at the literals: an unsafe consumer must not assume the
    /// overread room unless it passed `needs_slack`. Either way the literal
    /// data ends at `len`, and anything past it is not literal content.
    pub data: &'a [u8],
    /// How many of `data`'s bytes are literals. Always `<= data.len()`.
    pub len: usize,
    /// Bytes consumed from the input literals section payload
    /// (Raw: regenerated_size; HUF: header + jump + 4 streams).
    pub bytes_used: u32,
}

/// Decode the provided literals section without copying where it can. For Raw literal sections
/// returns a slice straight into `source` instead of copying bytes
/// into a Vec — eliminates one memcpy + one zero-touch wave per RAW
/// literal byte on the direct-decode path. RLE / HUF paths still go
/// through `target` because they have to produce new bytes (RLE: N
/// copies of one byte; HUF: indexed burst writes).
///
/// Upstream zstd parity: `dctx->litPtr` is set to either `src` (Raw) or
/// `dctx->litBuffer` (HUF); the seq executor reads from
/// `dctx->litPtr` uniformly.
///
/// `source` is the literals payload FOLLOWED BY whatever else the block holds,
/// and `payload_len` says where the payload ends. The tail is what decides
/// whether a Raw section can be borrowed rather than copied: borrowing is only
/// safe when the block carries the copiers' read slack after the literals. The
/// entropy paths never see past `payload_len`.
/// `needs_slack` says whether a sequence executor will read these literals. A
/// block with no sequences writes them out as they are, so it gets no padding
/// and a Raw section stays borrowed however little follows it in the block.
// The block's literals inputs, each a borrow or a scalar the caller already
// holds; a struct here would marshal a record per block to satisfy the lint.
#[allow(clippy::too_many_arguments)]
pub fn decode_literals_zerocopy<'a, L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &'a [u8],
    payload_len: usize,
    needs_slack: bool,
    target: &'a mut L,
    kernel: CpuKernelTag,
) -> Result<LiteralsView<'a>, DecompressLiteralsError> {
    // Snapshot `target.len()` before any decode work — the returned
    // view must point ONLY at the newly-decoded bytes, not at any
    // pre-existing tail the caller forgot to `clear()`. The current
    // in-tree callers clear before this call, but anchoring the
    // view at `base..` makes the API robust against future
    // misuse and matches upstream zstd's `dctx->litPtr` semantics (always
    // points at the current frame's literals, never carries
    // history from earlier blocks' Vecs).
    let base = target.len();
    match section.ls_type {
        LiteralsSectionType::Raw => {
            let n = section.regenerated_size as usize;
            // Bounds check: a truncated frame can claim more raw
            // literals than the source slice carries. Return a
            // structured error instead of panicking on `source[0..n]`.
            if source.len() < n {
                return Err(DecompressLiteralsError::MissingBytesForLiterals {
                    got: source.len(),
                    needed: n,
                });
            }
            // Borrow the payload from the input when the block carries enough
            // bytes after it for the copiers' slack, exactly as upstream
            // decides between `dctx->litPtr = istart + lhSize` and a copy into
            // `dctx->litBuffer` (zstd_decompress_block.c:275-295). Asked once
            // per block here, the executor never asks again. With no sequences
            // to run there is nothing to give slack to, so the borrow stands
            // whatever follows the payload.
            if !needs_slack || source.len() >= n + WILDCOPY_OVERLENGTH {
                let end = if needs_slack {
                    n + WILDCOPY_OVERLENGTH
                } else {
                    n
                };
                return Ok(LiteralsView {
                    data: &source[..end],
                    len: n,
                    bytes_used: section.regenerated_size,
                });
            }
            target.extend_from_slice(&source[..n]);
            pad_with_slack(target, base, n, bytes_used_raw(section), needs_slack)
        }
        LiteralsSectionType::RLE => {
            // RLE expands one byte to N — has to write into target.
            // Need at least one source byte (the fill byte).
            if source.is_empty() {
                return Err(DecompressLiteralsError::MissingBytesForLiterals { got: 0, needed: 1 });
            }
            let n = section.regenerated_size as usize;
            target.resize(base + n, source[0]);
            pad_with_slack(target, base, n, 1, needs_slack)
        }
        LiteralsSectionType::Compressed | LiteralsSectionType::Treeless => {
            let payload = &source[..payload_len.min(source.len())];
            let bytes_used = decompress_literals(section, scratch, dict, payload, target, kernel)?;
            let n = target.len() - base;
            pad_with_slack(target, base, n, bytes_used, needs_slack)
        }
    }
}

/// Bytes a Raw section consumes from the payload: the literals themselves.
fn bytes_used_raw(section: &LiteralsSection) -> u32 {
    section.regenerated_size
}

/// Append the copiers' read slack after `n` literals at `base` and return the
/// view over both. The slack is written, not merely reserved: the copiers read
/// it, and reading uninitialised memory is undefined behaviour here even though
/// the bytes are discarded.
fn pad_with_slack<L: ByteScratch>(
    target: &mut L,
    base: usize,
    n: usize,
    bytes_used: u32,
    needs_slack: bool,
) -> Result<LiteralsView<'_>, DecompressLiteralsError> {
    if needs_slack {
        // A fixed-size write, which compiles to a couple of vector stores; a
        // `resize` to the same length calls libc `memset` for a variable count.
        let len = base + n;
        debug_assert_eq!(target.len(), len);
        target.reserve(WILDCOPY_OVERLENGTH);
        // SAFETY: `reserve` leaves room for the slack past `len`, and the
        // write initialises every byte `set_len` exposes.
        unsafe {
            target
                .as_mut_ptr()
                .add(len)
                .write_bytes(0, WILDCOPY_OVERLENGTH);
            target.set_len(len + WILDCOPY_OVERLENGTH);
        }
    }
    Ok(LiteralsView {
        data: &target.as_slice()[base..],
        len: n,
        bytes_used,
    })
}

/// Decompress the provided literals section and source into the provided `target`.
/// This function is used when the literals section is `Compressed` or `Treeless`
///
/// Returns the number of bytes read.
fn decompress_literals<L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut L,
    kernel: CpuKernelTag,
) -> Result<u32, DecompressLiteralsError> {
    // `kernel` was resolved once, before the first block, by whoever owns the
    // decode; nothing here re-runs feature detection. What remains is the
    // dispatch itself: one branch per literals section selecting the monomorph
    // that then runs with no further tier decisions inside it.
    // Each arm dispatches into a target_feature-wrapped outer function
    // so the entire impl::<K> pipeline executes inside the matching
    // target_feature context — without that wrapping, LLVM cannot
    // inline target_feature'd intrinsics (e.g. _bzhi_u64 inside
    // K::mask_lower_bits) through the trait-method call boundary back
    // into the generic caller, and the inlined-intrinsic win
    // evaporates into a function-call trampoline per mask op.
    match kernel {
        #[cfg(all(target_arch = "x86_64", feature = "kernel-vbmi2"))]
        CpuKernelTag::Vbmi2 => unsafe {
            decompress_literals_vbmi2(section, scratch, dict, source, target)
        },
        #[cfg(all(target_arch = "x86_64", feature = "kernel-avx2"))]
        CpuKernelTag::Avx2 => unsafe {
            decompress_literals_avx2(section, scratch, dict, source, target)
        },
        // On 32-bit x86 the AVX2 tier changes only the buffer copies, which
        // literals decoding does not make; they decode as the BMI2 tier does.
        #[cfg(all(target_arch = "x86", feature = "kernel-avx2"))]
        CpuKernelTag::Avx2 | CpuKernelTag::Avx2RawLoop => unsafe {
            decompress_literals_bmi2(section, scratch, dict, source, target)
        },
        #[cfg(all(
            any(target_arch = "x86", target_arch = "x86_64"),
            feature = "kernel-bmi2"
        ))]
        CpuKernelTag::Bmi2 => unsafe {
            decompress_literals_bmi2(section, scratch, dict, source, target)
        },
        // The aarch64 tiers need no `target_feature` wrapper: NEON is part of
        // the baseline ABI there, and SVE reaches nothing in this pipeline yet.
        // They take their own monomorph all the same, so a body that diverges
        // from the scalar one later arrives here instead of being dispatched
        // past.
        #[cfg(all(target_arch = "aarch64", feature = "kernel-neon"))]
        CpuKernelTag::Neon => {
            decompress_literals_impl::<NeonKernel, L>(section, scratch, dict, source, target)
        }
        #[cfg(all(
            target_arch = "aarch64",
            feature = "kernel-sve",
            any(feature = "std", target_feature = "sve"),
        ))]
        CpuKernelTag::Sve => {
            decompress_literals_impl::<SveKernel, L>(section, scratch, dict, source, target)
        }
        _ => decompress_literals_impl::<ScalarKernel, L>(section, scratch, dict, source, target),
    }
}

#[cfg(all(target_arch = "x86_64", feature = "kernel-avx2"))]
#[target_feature(enable = "bmi2,avx2")]
unsafe fn decompress_literals_avx2<L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut L,
) -> Result<u32, DecompressLiteralsError> {
    decompress_literals_impl::<Avx2Kernel, L>(section, scratch, dict, source, target)
}

#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    feature = "kernel-bmi2"
))]
#[target_feature(enable = "bmi2")]
unsafe fn decompress_literals_bmi2<L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut L,
) -> Result<u32, DecompressLiteralsError> {
    decompress_literals_impl::<Bmi2Kernel, L>(section, scratch, dict, source, target)
}

#[cfg(all(target_arch = "x86_64", feature = "kernel-vbmi2"))]
#[target_feature(enable = "avx512vbmi2,avx512f,avx512vl,avx512bw,bmi2,avx2")]
unsafe fn decompress_literals_vbmi2<L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut L,
) -> Result<u32, DecompressLiteralsError> {
    decompress_literals_impl::<Vbmi2Kernel, L>(section, scratch, dict, source, target)
}

fn decompress_literals_impl<K: CpuKernel, L: ByteScratch>(
    section: &LiteralsSection,
    scratch: &mut HuffmanScratch,
    dict: Option<&Dictionary>,
    source: &[u8],
    target: &mut L,
) -> Result<u32, DecompressLiteralsError> {
    use DecompressLiteralsError as err;

    let compressed_size = section.compressed_size.ok_or(err::MissingCompressedSize)? as usize;
    let num_streams = section.num_streams.ok_or(err::MissingNumStreams)?;
    let base = target.len();
    let regen = section.regenerated_size as usize;

    target.reserve(regen);
    // Bounds-check the header-derived `compressed_size` before slicing: a
    // truncated/corrupt frame can claim more compressed literal bytes than
    // the source carries. Return a structured error instead of panicking on
    // `source[0..compressed_size]` (decoder DoS), matching the Raw/RLE paths.
    let source = source
        .get(..compressed_size)
        .ok_or(err::MissingBytesForLiterals {
            got: source.len(),
            needed: compressed_size,
        })?;
    let mut bytes_read = 0;

    match section.ls_type {
        LiteralsSectionType::Compressed => {
            //read Huffman tree description
            bytes_read += scratch.table.build_decoder(source)?;
            // Copy-on-write "write": a freshly-built table is local, so the
            // section no longer reads the shared dictionary's Huffman table.
            scratch.mark_table_local();
            vprintln!("Built huffman table using {} bytes", bytes_read);
        }
        LiteralsSectionType::Treeless if scratch.huf_table(dict).max_num_bits == 0 => {
            return Err(err::UninitializedHuffmanTable);
        }

        _ => { /* nothing to do, huffman tree has been provided by previous block */ }
    }

    let source = &source[bytes_read as usize..];

    // Copy-on-write source: the dictionary's Huffman table (zero-copy) on a
    // Treeless section that still reads `Dict`, else the locally-built one.
    let table = scratch.huf_table(dict);

    if num_streams == 4 {
        //build jumptable
        if source.len() < 6 {
            return Err(err::MissingBytesForJumpHeader { got: source.len() });
        }
        let jump1 = source[0] as usize + ((source[1] as usize) << 8);
        let jump2 = jump1 + source[2] as usize + ((source[3] as usize) << 8);
        let jump3 = jump2 + source[4] as usize + ((source[5] as usize) << 8);
        bytes_read += 6;
        // The jump table and the four streams, upstream's `istart`.
        let section = source;
        let source = &source[6..];

        if source.len() < jump3 {
            return Err(err::MissingBytesForLiterals {
                got: source.len(),
                needed: jump3,
            });
        }

        // Each stream's reader reads the section from its start up to the
        // stream's end, so a window near a stream's start may take bytes
        // below it, as upstream's readers all start at `ilowest` (the
        // section's start): the four-stream loop can then run until stream 0
        // nears the section's start, where a reader confined to its own
        // stream would stop when the shortest stream nears its own. The bits
        // below a stream are never consumed from a valid stream; they only
        // fill the state's lookahead, which a prefix code does not read.
        // Upstream reads this way only when every stream holds eight bytes
        // (`HUF_DecompressFastArgs_init`); a shorter one is read within its
        // own bounds, as its fallback does. `stream_offsets[i]` is where the
        // bytes of reader `i`'s source start before stream `i`.
        let wide =
            jump1 >= 8 && jump2 - jump1 >= 8 && jump3 - jump2 >= 8 && source.len() - jump3 >= 8;
        let (streams, stream_offsets): ([&[u8]; 4], [usize; 4]) = if wide {
            (
                [
                    &section[..6 + jump1],
                    &section[..6 + jump2],
                    &section[..6 + jump3],
                    section,
                ],
                [6, 6 + jump1, 6 + jump2, 6 + jump3],
            )
        } else {
            (
                [
                    &source[..jump1],
                    &source[jump1..jump2],
                    &source[jump2..jump3],
                    &source[jump3..],
                ],
                [0; 4],
            )
        };

        let mut decoders: [HuffmanDecoder<'_>; 4] = [
            HuffmanDecoder::new(table),
            HuffmanDecoder::new(table),
            HuffmanDecoder::new(table),
            HuffmanDecoder::new(table),
        ];
        let mut brs: [BitReaderReversed<'_, K>; 4] = [
            BitReaderReversed::<K>::new(streams[0]),
            BitReaderReversed::<K>::new(streams[1]),
            BitReaderReversed::<K>::new(streams[2]),
            BitReaderReversed::<K>::new(streams[3]),
        ];

        // Initialize all 4 streams: skip padding and set initial state
        for i in 0..4 {
            brs[i]
                .skip_padding()
                .map_err(|skipped_bits| DecompressLiteralsError::ExtraPadding { skipped_bits })?;
            decoders[i].init_state(&mut brs[i]);
        }

        let max_bits = table.max_num_bits as isize;

        // RFC 8878 §3.1.1.3.2: first 3 streams produce ceil(regen_size/4)
        // symbols each, 4th produces the remainder. Pre-allocate target and
        // decode directly into slices — no temporary Vec allocations.
        let seg = regen.div_ceil(4);

        // Stream the burst + drain output through a raw `*mut u8` into
        // `target`'s spare capacity, leaving `target.len()` at `base`
        // until every byte in [base, base+regen) is written. Only then
        // do we commit via `set_len(base + regen)`. This avoids the
        // `__memset_avx2` zero-init pass that a `resize(base+regen, 0)`
        // would emit (~0.5% of decode self-time on z000033 L-5) while
        // staying sound: at no point does the code construct a
        // `&mut [u8]` reference covering uninitialised bytes.
        //
        // SAFETY: `target.reserve(regen)` at the top of this function
        // guarantees `capacity() >= base + regen`, so the raw pointer
        // can safely address every index in [base, base+regen). Error
        // paths exit BEFORE the final `set_len`, leaving `target.len()`
        // at the pre-call `base` value — uninitialised bytes never
        // become observable to any caller. `u8` has no Drop, so the
        // raw uninitialised tail in spare capacity carries no
        // teardown obligations.
        let target_ptr: *mut u8 = target.as_mut_ptr();
        // Clamp every start/end into [base, base+regen] so cursors can
        // never index past the pre-allocated region, even with corrupted
        // frame headers that produce small regen (where N*seg > regen).
        let limit = base + regen;
        let starts: [usize; 4] = [
            base,
            (base + seg).min(limit),
            (base + 2 * seg).min(limit),
            (base + 3 * seg).min(limit),
        ];
        let ends: [usize; 4] = [starts[1], starts[2], starts[3], limit];
        let mut cursors = starts;

        // Upstream zstd-parity 4-stream HUF decode. `bits[s]` is the fused
        // state+stream+sentinel word (`BurstWord`, see `run_4stream_burst_loop`).
        // Each iter decodes `symbols_per_burst` symbols × 4 streams,
        // then reloads all 4 stream registers via `ip[s] -= nb_bytes;
        // MEM_read64(ip[s]) | 1`.
        let max_num_bits = table.max_num_bits;
        // Safety constraint per upstream zstd `HUF_decompress4X1_usingDTable_internal_fast_c_loop`:
        // before each `bits[s] >> table_shift` read, the sentinel-bit position
        // must be strictly below bit `W - max_num_bits` (i.e. outside the top
        // `max_num_bits` read region), `W` the word's width. After `s` shifts
        // the sentinel is at bit `padding_skip + s*max_num_bits`. The N-th read
        // happens after (N-1) shifts, so the inclusive bound is
        //   padding_skip + (N-1)*max_num_bits < W - max_num_bits
        // i.e.
        //   padding_skip + N*max_num_bits <= W - 1
        // Solving for N with padding_skip ≤ 8:
        //   N <= (W - 9) / max_num_bits
        // (Letter `s` is used here for shift-count to avoid colliding with
        // the surrounding generic parameter `K: CpuKernel`.)
        // A 64-bit word takes 5 symbols at max=10 or 11 and 6 at max=8; a
        // 32-bit word takes 2 at max=8 to 11, as upstream's 32-bit loop does.
        // As many symbols per stream an iteration as the word holds: five at
        // 10 and 11 bits, where the assembly loop runs, six or seven on the
        // Rust loop below 10. Upstream widens a narrower table to 11 bits and
        // runs its loop at five; taking narrower tables into the assembly
        // loop at five measured 0.5-1.5% slower on Zen 3 and Zen 5.
        let symbols_per_burst: usize = (BURST_WORD_BITS as usize - 9) / max_num_bits as usize;
        let burst_bits = (symbols_per_burst * max_num_bits as usize) as u8;
        let table_shift = BURST_WORD_BITS - u32::from(max_num_bits);
        let packed = table.packed_decode.as_slice();

        // Lockstep cursor invariant: every burst iter advances all 4
        // cursors by `symbols_per_burst` in step, so `cursors[0]`
        // tracks progress for all four streams. `cursor_exit_olimit
        // = starts[0] + min(seg_len[i])` is the cursor value at which
        // the lagging segment runs out — upstream zstd parity with
        // `huf_decompress.c` `olimit`-style single-pointer bound.
        let min_seg_len = (ends[0] - starts[0])
            .min(ends[1] - starts[1])
            .min(ends[2] - starts[2])
            .min(ends[3] - starts[3]);
        // `burst_eligible` is a load-bearing safety gate against
        // adversarial frame headers. If `min_seg_len < symbols_per_burst`
        // (small `regenerated_size` paired with large compressed
        // streams, forging a 4-stream HUF block where
        // `seg = div_ceil(regen, 4) < symbols_per_burst`) then
        // `cursor_burst_ceil` saturates to 0 and `cursors[0] <= 0`
        // is trivially true on entry, admitting a burst whose inner
        // loop would advance `cursors[i]` past `ends[i]` and panic
        // on the `target[cursors[i]]` write. Requiring
        // `min_seg_len >= symbols_per_burst` up front means the
        // burst only runs when a full burst fits inside EVERY
        // segment; the drain phase outside `run_4stream_burst_loop`
        // handles the small-`min_seg_len` case via single-symbol
        // per-stream decode.
        // The loop's input bound is stream 0's distance to the section's
        // start, which holds only with every reader on the section (`wide`);
        // with a stream under eight bytes upstream skips its fast loop too.
        let burst_eligible = wide && symbols_per_burst >= 1 && min_seg_len >= symbols_per_burst;
        let cursor_burst_ceil = (starts[0] + min_seg_len).saturating_sub(symbols_per_burst);

        let bounds = LoopBounds {
            symbols_per_burst,
            burst_bits,
            table_shift,
            cursor_burst_ceil,
            burst_eligible,
            alloc_upper_bound: base + regen,
        };

        // Burst is identical across all kernels (upstream zstd parity: reads
        // `packed[idx]` u16 directly + `MEM_read64` reload pattern,
        // no SIMD intrinsics needed). Specialize common widths so the table
        // index uses an immediate shift and the burst length is constant.
        //
        // SAFETY: caller guarantees `brs[s].source` is the same as the
        // stream slice each decoder was initialised against; `target_ptr`
        // addresses an allocation of at least `base + regen` bytes (via
        // the `target.reserve(regen)` above), so cursor writes in
        // [base, base+regen) are in-bounds; `packed` length matches
        // `1 << max_num_bits` by `HuffmanTable::build_decoder`'s `resize`.
        unsafe {
            macro_rules! run {
                ($bits:expr) => {
                    run_4stream_burst_loop::<K, $bits>(
                        &mut decoders,
                        &mut brs,
                        target_ptr,
                        packed,
                        &mut cursors,
                        &bounds,
                    )
                };
            }
            match max_num_bits {
                // The assembly loop takes the shift at run time and five
                // symbols an iteration at either width, so one monomorph
                // serves both: two would put two copies of the loop in the
                // code a stream of small blocks with mixed widths runs on
                // every frame.
                #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
                10 | 11 if K::HAS_BMI2 => run!(ASM_TABLE_BITS),
                10 => run!(10),
                11 => run!(11),
                _ => run!(0),
            }
        }

        // Drain remaining symbols from each stream, bounded by segment end.
        // SAFETY: cursors[i] ∈ [base, base+regen) by `starts`/`ends` clamping
        // earlier; `target_ptr.add(cursors[i])` is therefore within the
        // reserved allocation. Each write initialises one previously-
        // uninitialised byte; `target.len()` remains at `base` so no
        // `&mut [u8]` reference is constructed to that byte before it is
        // written. The error exits below DO NOT call `target.truncate(base)`
        // — `target.len()` is still `base` already, so a truncate would be
        // a no-op; eliding it also lets us hold `target_ptr` without an
        // intervening `&mut Vec<u8>` borrow that invalidates the pointer
        // under stacked-borrows.
        // Per-stream tail decode, mirroring upstream zstd `HUF_decodeStreamX1`
        // (huf_decompress.c:546): decode in groups of 4 with ONE reload per
        // group, then the final < 4 symbols per-symbol. The previous form
        // reloaded the bit reader on EVERY symbol, so each trailing symbol near
        // a stream end paid `refill_slow` — the dominant drain cost on a
        // literal-heavy frame.
        for i in 0..4 {
            // SAFETY: `[cursors[i], ends[i])` lies in the reserved allocation
            // (see above) and is this stream's own segment.
            cursors[i] = unsafe {
                drain_stream(
                    &mut brs[i],
                    &mut decoders[i],
                    target_ptr,
                    cursors[i],
                    ends[i],
                )
            };
            // The bits left past this stream's own start: the reader also
            // holds the section's bytes below it.
            let read_til = brs[i].bits_remaining() - 8 * stream_offsets[i] as isize;
            if read_til != -max_bits {
                return Err(DecompressLiteralsError::BitstreamReadMismatch {
                    read_til,
                    expected: -max_bits,
                });
            }
        }

        // Verify total decoded count matches expected regenerated size.
        let decoded: usize = cursors.iter().zip(starts.iter()).map(|(c, s)| c - s).sum();
        if decoded != regen {
            return Err(DecompressLiteralsError::DecodedLiteralCountMismatch {
                decoded,
                expected: regen,
            });
        }

        // Commit: every byte in [base, base+regen) was written above
        // (cursors[s] reached ends[s] for all s, and the decoded total
        // equals regen). `target.len()` was `base` until this point —
        // exposing the freshly-initialised tail is now sound.
        // SAFETY: see the `target_ptr` block above.
        unsafe {
            target.set_len(base + regen);
        }

        bytes_read += source.len() as u32;
    } else {
        //just decode the one stream
        assert!(num_streams == 1);
        let mut br = BitReaderReversed::<K>::new(source);
        // A last byte of zero is not the end of a bit stream: a bug or
        // corrupted data.
        br.skip_padding()
            .map_err(|skipped_bits| DecompressLiteralsError::ExtraPadding { skipped_bits })?;
        // Each symbol is the table entry the next `max_bits` bits index, and
        // takes the entry's code length off the stream, as upstream's
        // `HUF_decodeSymbolX1` looks the bits up and skips them; no state
        // carries those bits between symbols, so `bits_remaining` counts them
        // as unread and the stream ends at 0 left.
        let max_bits = table.max_num_bits;
        let packed = &table.packed_decode[..];
        debug_assert_eq!(packed.len(), 1usize << max_bits);
        // Four symbols per refill, written straight into the reserved room,
        // while each of the four would pass the loop condition below (a
        // symbol takes at most `max_bits`, so more than `3 * max_bits` left
        // keeps the fourth's lookup window inside the stream) and four fit
        // the section: upstream's `HUF_decodeStreamX1` reloads once per four
        // symbols on a 64-bit container. The loop below finishes the stream
        // symbol by symbol.
        let fast_floor = 3 * max_bits as isize;
        let limit = base + regen;
        let target_ptr: *mut u8 = target.as_mut_ptr();
        let mut cursor = base;
        // The lookup takes the next `max_bits` bits as upstream's
        // `BIT_lookBitsFast` does: shift the consumed bits out, then down by
        // a constant, with no mask and no shift amount to compute on the
        // chain each symbol waits on. Equal to `peek_bits(max_bits)` while
        // `bits_consumed + max_bits <= 64`, which the refill below holds.
        let index_shift = u32::from(64 - max_bits);
        while cursor + 4 <= limit && br.bits_remaining() > fast_floor {
            br.ensure_bits(4 * max_bits);
            for _ in 0..4 {
                debug_assert!(br.bits_consumed + max_bits <= 64);
                // SAFETY: `max_bits` bits index below `1 << max_bits`, the
                // table's length; `target.reserve(regen)` above leaves room
                // through `base + regen`, and `cursor + 4 <= limit` keeps the
                // four writes inside it.
                unsafe {
                    let index = (br.bit_container << br.bits_consumed) >> index_shift;
                    let entry = *packed.get_unchecked(index as usize);
                    br.consume(entry as u8);
                    target_ptr.add(cursor).write((entry >> 8) as u8);
                }
                cursor += 1;
            }
        }
        // SAFETY: every byte in `[base, cursor)` was written above.
        unsafe { target.set_len(cursor) };
        while br.bits_remaining() > 0 {
            br.ensure_bits(max_bits);
            // SAFETY: as above.
            let entry = unsafe { *packed.get_unchecked(br.peek_bits(max_bits) as usize) };
            br.consume(entry as u8);
            target.push((entry >> 8) as u8);
        }
        if br.bits_remaining() != 0 {
            target.truncate(base);
            // Reported as the reader that carried the lookup bits as state
            // counted them, `max_bits` lower.
            let max_bits = max_bits as isize;
            return Err(DecompressLiteralsError::BitstreamReadMismatch {
                read_til: br.bits_remaining() - max_bits,
                expected: -max_bits,
            });
        }
        bytes_read += source.len() as u32;
    }

    if target.len() != base + regen {
        let decoded = target.len() - base;
        target.truncate(base);
        return Err(DecompressLiteralsError::DecodedLiteralCountMismatch {
            decoded,
            expected: regen,
        });
    }

    Ok(bytes_read)
}

/// The `TABLE_BITS` of [`run_4stream_burst_loop`]'s monomorph for a 10- or
/// 11-bit table whose width is read at run time (the assembly loop's case).
const ASM_TABLE_BITS: u8 = 1;

/// One stream's register in [`run_4stream_burst_loop`]: state, pending stream
/// bits and sentinel fused in a machine word, as upstream zstd's four-stream
/// loops keep a stream in a `size_t`. A 32-bit target holds it in one register
/// rather than a pair, and decodes fewer symbols per reload.
#[cfg(target_pointer_width = "64")]
type BurstWord = u64;
#[cfg(not(target_pointer_width = "64"))]
type BurstWord = u32;
const BURST_WORD_BITS: u32 = BurstWord::BITS;
/// Bytes from the start of the reader's eight-byte window to the start of the
/// burst word's window: both end at the same byte, so they share the count of
/// bits consumed from the top.
const BURST_WINDOW_SKIP: usize = 8 - core::mem::size_of::<BurstWord>();

/// A reader's container as a burst word: its top, the bytes that end its
/// window, with the same count of bits consumed from the top.
#[cfg(target_pointer_width = "64")]
#[inline(always)]
fn burst_word(container: u64) -> BurstWord {
    container
}
#[cfg(not(target_pointer_width = "64"))]
#[inline(always)]
fn burst_word(container: u64) -> BurstWord {
    (container >> 32) as u32
}

/// A decoder state taken from the top of a burst word, as the decoder holds it.
#[cfg(target_pointer_width = "64")]
#[inline(always)]
fn burst_state(state: BurstWord) -> u64 {
    state
}
#[cfg(not(target_pointer_width = "64"))]
#[inline(always)]
fn burst_state(state: BurstWord) -> u64 {
    u64::from(state)
}

/// Decodes the rest of one stream into `target_ptr[cursor..end]` after the
/// four-stream loop, returning the cursor at `end`
/// ([`HuffmanDecoder::decode_tail_into`]).
///
/// # Safety
/// `[cursor, end)` lies inside the allocation `target_ptr` points into.
/// `decoder`'s table is built and its state is one of the table's states
/// (the decoder was initialised on this stream).
#[inline(always)]
unsafe fn drain_stream<K: CpuKernel>(
    br: &mut BitReaderReversed<'_, K>,
    decoder: &mut HuffmanDecoder<'_>,
    target_ptr: *mut u8,
    cursor: usize,
    end: usize,
) -> usize {
    // SAFETY: the caller's range, table and state.
    unsafe { decoder.decode_tail_into(br, target_ptr, cursor, end) }
}

/// Loop-invariant constants for [`run_4stream_burst_loop`]. Derived
/// once per `decompress_literals` call; `Copy` so the burst can
/// destructure `*bounds` for register-resident reads.
#[derive(Copy, Clone)]
struct LoopBounds {
    symbols_per_burst: usize,
    burst_bits: u8,
    table_shift: u32,
    cursor_burst_ceil: usize,
    /// Set iff a full burst (`symbols_per_burst` symbols per stream)
    /// can fit in the lagging segment. When false the burst is
    /// hard-disabled and the drain phase outside the burst loop
    /// decodes ALL symbols via the single-symbol path. Setup-site
    /// safety rationale: adversarial / small-regen DoS guard.
    burst_eligible: bool,
    /// Upper bound (exclusive) on cursor values written through
    /// `target_ptr` — equals `base + regen` at the caller. Carried
    /// here so the burst loop's SAFETY argument can be stated
    /// purely in terms of values visible inside the function. The
    /// caller guarantees the allocation behind `target_ptr` covers
    /// `[0, alloc_upper_bound)` (via `target.reserve(regen)`).
    alloc_upper_bound: usize,
}

/// Upstream zstd-parity 4-stream HUF decode burst loop. Single code path —
/// no kernel dispatch, no SIMD-fallback hybrid. Mirrors
/// `huf_decompress.c:HUF_decompress4X1_usingDTable_internal_fast_c_loop`:
/// each outer iter decodes `symbols_per_burst` symbols × 4 streams,
/// then reloads all 4 stream registers from raw source bytes via the
/// `ctz(bits[s])` → `ip[s] -= nb_bytes` → `MEM_read64(ip[s])` pattern.
///
/// State + unconsumed stream + sentinel are fused into one u64
/// per stream (`bits[s]`). The decoder's separate `state` field is
/// reconstructed once at burst exit for the drain phase below.
///
/// # Safety
///
/// All four decoders must share the same table (holds by construction —
/// built from `&scratch.table`).
///
/// `target_ptr` must come from a `Vec<u8>` whose allocation is at least
/// `base + regen` bytes (the caller guarantees this via
/// `target.reserve(regen)` before deriving the pointer). The Vec must
/// not be reallocated or moved while `target_ptr` is in use — the
/// caller holds no other references during the burst+drain phase so
/// this invariant is upheld trivially.
///
/// Writes go through raw `target_ptr.add(cursors[s]).write(byte)` so
/// no Rust reference is ever constructed to the uninitialised tail
/// (`target.len()` stays at `base` until the post-loop `set_len`
/// commits initialisation). Cursor bounds `[base, base+regen)` are
/// enforced by the `starts`/`ends` clamping in the caller.
///
/// Each `brs[s].source` must be the slice the corresponding decoder
/// was initialised against.
#[cfg_attr(target_arch = "aarch64", inline(never))]
#[cfg_attr(not(target_arch = "aarch64"), inline(always))]
unsafe fn run_4stream_burst_loop<K: CpuKernel, const TABLE_BITS: u8>(
    decoders: &mut [HuffmanDecoder<'_>; 4],
    brs: &mut [BitReaderReversed<'_, K>; 4],
    target_ptr: *mut u8,
    packed: &[u16],
    cursors: &mut [usize; 4],
    bounds: &LoopBounds,
) {
    let LoopBounds {
        symbols_per_burst,
        burst_bits,
        table_shift,
        cursor_burst_ceil,
        burst_eligible,
        alloc_upper_bound,
    } = *bounds;
    // `ASM_TABLE_BITS` is a 10- or 11-bit table with the width known at run
    // time: five symbols an iteration either way, the shift and the bits per
    // iteration from `bounds`.
    debug_assert!(
        TABLE_BITS == 0
            || TABLE_BITS == ASM_TABLE_BITS
            || table_shift == BURST_WORD_BITS - u32::from(TABLE_BITS)
    );
    let table_shift = if TABLE_BITS == 0 || TABLE_BITS == ASM_TABLE_BITS {
        table_shift
    } else {
        BURST_WORD_BITS - u32::from(TABLE_BITS)
    };
    let symbols_per_burst = if TABLE_BITS == 0 {
        symbols_per_burst
    } else if TABLE_BITS == ASM_TABLE_BITS {
        (BURST_WORD_BITS as usize - 9) / 11
    } else {
        (BURST_WORD_BITS as usize - 9) / usize::from(TABLE_BITS)
    };
    let burst_bits = if TABLE_BITS == 0 || TABLE_BITS == ASM_TABLE_BITS {
        burst_bits
    } else {
        symbols_per_burst as u8 * TABLE_BITS
    };
    let max_num_bits = (BURST_WORD_BITS - table_shift) as u8;

    // Skip burst entirely if min_seg_len < symbols_per_burst — drain
    // (the single-symbol tail outside this function) handles ALL
    // symbols. See the `burst_eligible` doc on `LoopBounds`. Bailing
    // here also covers the malformed-frame case where `regen` is
    // smaller than a single burst's output (the caller's allocation
    // is then too small to hold even one burst, but the drain path
    // handles symbol-by-symbol decode within the segment ends).
    if !burst_eligible {
        return;
    }
    // A narrower word starts `BURST_WINDOW_SKIP` bytes into the reader's
    // window, which only a stream of eight bytes or more has; a shorter one is
    // left to the drain, as the input budget below leaves it on any width.
    #[cfg(not(target_pointer_width = "64"))]
    if brs.iter().any(|br| br.source.len() < 8) {
        return;
    }

    // Caller-side cursor bound check, restated here so SAFETY reasoning
    // below is self-contained against in-scope values only. The outer
    // gate `cursors[0] <= cursor_burst_ceil` plus lockstep advance
    // ensures every write index is `< cursor_burst_ceil + symbols_per_burst`;
    // requiring that bound to fit inside the caller's allocation makes
    // each `target_ptr.add(idx).write(_)` provably in-bounds. Only
    // meaningful once `burst_eligible == true` (a malformed-frame
    // small-regen path can leave `cursor_burst_ceil` saturated below
    // `alloc_upper_bound - symbols_per_burst` — the burst skip above
    // already bails on that case).
    debug_assert!(
        cursor_burst_ceil + symbols_per_burst <= alloc_upper_bound,
        "caller must size the target allocation so the lockstep-advanced \
         cursors stay within bounds across a full burst",
    );

    // Upstream zstd-parity burst loop. `bits[s]` is the unified `BurstWord`
    // register (width `W`) that fuses state + unconsumed stream + sentinel:
    //   bits W-1..(W-max_num_bits): current state (next index into `packed`)
    //   below:                       upcoming stream bits, top-aligned
    //   bottom:                      sentinel `1`, position grows upward
    //                                with each consumed bit
    //
    // The encoder side of HUF writes the bitstream backward such that
    // at every byte boundary the top `max_num_bits` of unconsumed
    // stream = current state. So state is implicit in `bits[s]`; we
    // do NOT carry a separate `decoder.state` inside the burst — it
    // is reconstructed via `bits[s] >> table_shift` at the burst exit
    // and written back to `decoders[s].state` for the drain phase.
    //
    // Composition matches upstream zstd `HUF_DecompressFastArgs_init` and
    // `HUF_4X1_RELOAD_STREAM` (huf_decompress.c:795-804): each iter
    // reloads `bits[s] = MEM_read64(ip[s]) | 1; bits[s] <<= nb_bits`
    // after advancing `ip[s] -= nb_bytes` (where nb_bytes/nb_bits
    // come from `ctz(bits[s])` at the end of the previous iter).
    // Initial composition exactly mirrors upstream zstd `HUF_DecompressFastArgs_init`:
    // `bits[s] = (MEM_read64(ip) | 1) << padding_skip`. Top `max_num_bits`
    // of the result is the state value implicitly (HUF stream encoding
    // ensures the top max bits of unconsumed stream at any consumption
    // point = current state machine state), so we don't inject
    // `decoders[s].state` explicitly here — the bit pattern already
    // carries it.
    //
    // `padding_skip = brs[s].bits_consumed - max_num_bits`: `init_state`
    // pre-consumed `max_num_bits` for `decoders[s].state`, so
    // `brs[s].bits_consumed = padding_skip + max_num_bits`. Upstream zstd leaves
    // state implicit; we reverse our pre-consumption by shifting only
    // by `padding_skip` (not by `bits_consumed`) so the top max bits
    // come from the unshifted stream-position-of-state.
    //
    // Sentinel ends up at bit `padding_skip` after the shift, so
    // `ctz(initial bits[s]) = padding_skip` and the first reload's
    // `nb_bytes = (padding_skip + K) / 8` matches upstream zstd's byte-cursor
    // advance from absolute stream position 0.
    // Scalarise the four per-stream registers into named locals so the
    // optimiser keeps them in registers across the whole burst+reload —
    // upstream zstd's hand-written 4X1 fast loop holds all four stream
    // states in registers. The previous `[u64; 4]` / `[usize; 4]` arrays,
    // plus the `cursors` array reached through a `&mut` reference, forced a
    // stack slot per stream: every decoded symbol reloaded `bits[s]` and did
    // a memory RMW on `cursors[s]` — the dominant cost on literal-heavy
    // frames (measured ~20x the upstream per-symbol instruction count).
    //
    // `b{s}` fuses state + unconsumed stream + sentinel (module doc above):
    // initial composition mirrors `HUF_DecompressFastArgs_init`,
    // `(MEM_read64(ip) | 1) << padding_skip`. `nbl{s}` is the sub-byte phase
    // carried into the writeback so the single-symbol drain resumes with
    // `bits_consumed = nbl + max_num_bits`.
    let mut b0 = (burst_word(brs[0].bit_container) | 1) << (brs[0].bits_consumed - max_num_bits);
    let mut b1 = (burst_word(brs[1].bit_container) | 1) << (brs[1].bits_consumed - max_num_bits);
    let mut b2 = (burst_word(brs[2].bit_container) | 1) << (brs[2].bits_consumed - max_num_bits);
    let mut b3 = (burst_word(brs[3].bit_container) | 1) << (brs[3].bits_consumed - max_num_bits);
    // Each stream reads and writes through a pointer, as upstream's fast loop
    // does: an input slice base plus an index, and an output base plus a
    // cursor, would carry eight more values through a loop that already fills
    // the registers, and the bases went to the stack.
    // `source` is `&[u8]` (a Copy slice reference), so caching it per stream
    // takes no borrow of `brs`; the writeback below can still take `brs`
    // mutably while these stay live.
    let src0 = brs[0].source;
    let src1 = brs[1].source;
    let src2 = brs[2].source;
    let src3 = brs[3].source;
    // SAFETY: `index <= source.len() - 8` for a stream the reader refilled
    // on the fast path, and 0 otherwise; either way inside the slice, and
    // `BURST_WINDOW_SKIP` further on is too: a nonzero skip returned above
    // unless every stream holds eight bytes.
    let mut ip0 = unsafe { src0.as_ptr().add(brs[0].index + BURST_WINDOW_SKIP) };
    let mut ip1 = unsafe { src1.as_ptr().add(brs[1].index + BURST_WINDOW_SKIP) };
    let mut ip2 = unsafe { src2.as_ptr().add(brs[2].index + BURST_WINDOW_SKIP) };
    let mut ip3 = unsafe { src3.as_ptr().add(brs[3].index + BURST_WINDOW_SKIP) };
    // SAFETY: every cursor lies in `[base, base + regen)`, inside the
    // caller's reserved allocation (see `alloc_upper_bound`).
    let mut op0 = unsafe { target_ptr.add(cursors[0]) };
    let mut op1 = unsafe { target_ptr.add(cursors[1]) };
    let mut op2 = unsafe { target_ptr.add(cursors[2]) };
    let mut op3 = unsafe { target_ptr.add(cursors[3]) };

    // Decode one symbol on one stream: index `packed` by the top
    // `max_num_bits` of the fused register, emit the byte, consume the code's
    // bit length. SAFETY: `idx = b >> table_shift` lands in
    // `[0, 1<<max_num_bits) == packed.len()`; the batch bound below keeps
    // every output pointer under `cursor_burst_ceil + symbols_per_burst <=
    // alloc_upper_bound` past `target_ptr` (caller's `reserve`).
    macro_rules! decode1 {
        ($b:ident, $op:ident) => {{
            let idx = ($b >> table_shift) as usize;
            let entry = unsafe { *packed.get_unchecked(idx) };
            unsafe {
                $op.write((entry >> 8) as u8);
                $op = $op.add(1);
            }
            // The low byte is <=12 bits; wrapping_shl discards the symbol
            // byte while keeping the bit count on the dependent path.
            $b = $b.wrapping_shl(u32::from(entry));
        }};
    }
    // Reload one stream (upstream zstd `HUF_4X1_RELOAD_STREAM`):
    // `ip -= ctz>>3; b = (MEM_readLEST(ip) | 1) << (ctz & 7)`. SAFETY: the
    // batch bound below keeps `ip - nb_bytes` at or above `BURST_WINDOW_SKIP`
    // past the stream's start and the word's window inside the stream (see
    // the budget note).
    macro_rules! reload1 {
        ($b:ident, $ip:ident) => {{
            // SAFETY: the sentinel keeps a bit set in `$b` until the reload
            // replaces it, so the count needs no zero case (a bare `bsf` on
            // x86 rather than one guarded by a conditional move).
            let ctz = unsafe { core::num::NonZero::new_unchecked($b) }.trailing_zeros();
            let nb_bits = (ctz & 7) as u8;
            let new_window = unsafe {
                $ip = $ip.sub((ctz >> 3) as usize);
                BurstWord::from_le($ip.cast::<BurstWord>().read_unaligned())
            };
            // Reload order `(MEM_read64 | 1) << nb_bits` (NOT `(.. << nb_bits)
            // | 1`): the sentinel must land at bit `nb_bits` so the next
            // reload's `ctz` accumulates the sub-byte phase.
            $b = (new_window | 1) << nb_bits;
        }};
    }
    // One burst: `$n` symbols across all four streams. `$n` is a literal so
    // the body fully unrolls (upstream zstd's hardcoded `for symbol in 0..N`).
    macro_rules! burst {
        ($n:literal) => {{
            for _ in 0..$n {
                decode1!(b0, op0);
                decode1!(b1, op1);
                decode1!(b2, op2);
                decode1!(b3, op3);
            }
        }};
    }

    // Upstream zstd `iiters` safety budget. Worst-case `nb_bytes` per iter is
    // `floor(ctz_max / 8)` where `ctz_max = pad_max + burst_bits`; taking
    // `pad_max = 8` covers the first iter (sentinel at padding_skip ∈ [1,8])
    // and subsequent iters (nb_bits ∈ [0,7]). An iteration may start while
    // stream 0's index (from the section's start, where every reader's
    // source starts) is at least `bytes_per_iter_upper` and no stream lies
    // below stream 0, which keeps every `ip -= nb_bytes` and 8-byte window
    // read inside the section.
    //
    // `ip + 8 <= source.end`: `BitReaderReversed::new()` starts with
    // `bits_consumed = 64`, so the first `get_bits(1)` of the padding skip
    // refills. Every stream holds eight bytes here (the caller's `wide`), so
    // that leaves `index = source.len() - 8`, and `init_state` stays inside
    // that window. Inside the loop `ip` only decreases.
    debug_assert!(
        src1.as_ptr() == src0.as_ptr()
            && src2.as_ptr() == src0.as_ptr()
            && src3.as_ptr() == src0.as_ptr(),
        "every reader starts at the section's start"
    );
    let bytes_per_iter_upper = (8 + burst_bits as usize) / 8;
    let ceil = unsafe { target_ptr.add(cursor_burst_ceil) };
    // Iterations a stream can still start under the budget at worst-case
    // consumption: one per `bytes_per_iter_upper` bytes above the floor.
    // `index` is where the reader's eight-byte window would start, so the
    // budget is the same on every word width and keeps the writeback's window
    // inside the stream.
    let input_iters = |ip: *const u8, src: &[u8]| -> usize {
        // SAFETY: `ip` points into `src`, `BURST_WINDOW_SKIP` or more past
        // its start (see above).
        let index = unsafe { ip.offset_from(src.as_ptr()) } as usize - BURST_WINDOW_SKIP;
        if index < bytes_per_iter_upper {
            0
        } else {
            (index - bytes_per_iter_upper) / bytes_per_iter_upper + 1
        }
    };
    // Whether any iteration ran is read after the loop off `op0`, which every
    // batch advances (it runs at least one iteration): a flag set inside the
    // loop would have the first batch peeled off with its own copy of the
    // loop body, assembly included.
    let op0_start = op0;

    // Upstream's `olimit` shape: the bound is worked out once per batch of
    // iterations that provably pass both gates (output under `ceil`, every
    // stream above its byte budget), so the loop body tests one pointer. A
    // batch runs exactly the iterations the per-iteration gates would admit:
    // each iteration of it passes them at worst-case consumption, and the
    // next batch re-reads the real positions.
    while op0 <= ceil {
        // SAFETY: both point into the target allocation and `op0 <= ceil`.
        let output_iters = unsafe { ceil.offset_from(op0) } as usize / symbols_per_burst + 1;
        // Every reader starts at the section's start (the caller's `wide`),
        // stream 0 lowest, so stream 0's distance to it bounds all four while
        // no stream lies below the one before it, upstream's `iiters` on
        // `ip[0] - ilowest` and its `ip[s] < ip[s - 1]` exit. A valid stream
        // never crosses below the one before it; one that does is corrupt,
        // and leaving here hands it to the drain's end-of-stream check.
        let iters = output_iters.min(input_iters(ip0, src0));
        if iters == 0 || ip1 < ip0 || ip2 < ip1 || ip3 < ip2 {
            break;
        }
        // SAFETY: `iters` bursts from `op0` end at most `symbols_per_burst`
        // past `ceil`, inside the allocation.
        let olimit = unsafe { op0.add(iters * symbols_per_burst) };

        // Narrower tables keep the Rust loop: the assembly loop at five symbols
        // an iteration measured 0.5-1.5% slower on Zen 3 and Zen 5, and at
        // their own six or seven level with it.
        #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
        if K::HAS_BMI2 && (TABLE_BITS == ASM_TABLE_BITS || TABLE_BITS == 10 || TABLE_BITS == 11) {
            // SAFETY: the kernel guarantees BMI2; both widths take five
            // symbols per stream an iteration, the batch bound above admits
            // `iters` iterations at worst-case consumption, and the loop runs
            // exactly that many (it stops when `op0` reaches `olimit`).
            unsafe {
                burst_batch_asm(
                    [&mut b0, &mut b1, &mut b2, &mut b3],
                    [&mut ip0, &mut ip1, &mut ip2, &mut ip3],
                    [&mut op0, &mut op1, &mut op2, &mut op3],
                    olimit,
                    packed.as_ptr(),
                    table_shift,
                );
            }
            continue;
        }

        // 32-bit x86 runs the loop below: an assembly loop holding the four
        // words in registers with the pointers on the stack measured slower
        // on Broadwell, Ice Lake and Zen 3 to 5 alike (3-25% at levels 1-13
        // on z000033).
        while op0 < olimit {
            // Dispatch on the compile-time symbol count so the dominant cases
            // get a fully-unrolled body. `symbols_per_burst` is loop-invariant,
            // so loop-unswitching hoists the match out of the loop; each arm
            // expands `burst!` to straight-line scalar code. On a 64-bit word
            // SPB=5 covers `max_num_bits ∈ {10, 11}`; 6 covers {8, 9}, 7 covers
            // {7}. A 32-bit word gives 2 for {8..11} and 3 for {6, 7}, counts
            // a 64-bit word never reaches, so those arms exist only there.
            // Rarer small-max tables fall through to the dynamic loop.
            match symbols_per_burst {
                #[cfg(not(target_pointer_width = "64"))]
                2 => burst!(2),
                #[cfg(not(target_pointer_width = "64"))]
                3 => burst!(3),
                5 => burst!(5),
                6 => burst!(6),
                7 => burst!(7),
                _ => {
                    for _ in 0..symbols_per_burst {
                        decode1!(b0, op0);
                        decode1!(b1, op1);
                        decode1!(b2, op2);
                        decode1!(b3, op3);
                    }
                }
            }
            reload1!(b0, ip0);
            reload1!(b1, ip1);
            reload1!(b2, ip2);
            reload1!(b3, ip3);
        }
    }

    // Commit cursors to the caller's array (the drain phase reads them)
    // whether or not any burst iter ran.
    // SAFETY: every output pointer stayed inside the target allocation.
    unsafe {
        cursors[0] = op0.offset_from(target_ptr) as usize;
        cursors[1] = op1.offset_from(target_ptr) as usize;
        cursors[2] = op2.offset_from(target_ptr) as usize;
        cursors[3] = op3.offset_from(target_ptr) as usize;
    }

    // No iter ran → `brs` / `decoders` untouched; the drain resumes from the
    // post-`init_state` reader.
    if op0 == op0_start {
        return;
    }

    // Write back reader + decoder state so the single-symbol drain resumes
    // where the burst stopped: `bits_consumed = nbl + max_num_bits` (the
    // sub-byte phase from the last reload plus the `max_num_bits` consumed
    // for the state just extracted), `state = b >> table_shift`.
    macro_rules! writeback {
        ($i:literal, $b:ident, $ip:ident, $src:expr) => {{
            // SAFETY: `$ip` points into `$src`, `BURST_WINDOW_SKIP` or more
            // past its start, and the eight bytes from `index` end where the
            // word's window does.
            let index = unsafe { $ip.offset_from($src.as_ptr()) } as usize - BURST_WINDOW_SKIP;
            brs[$i].index = index;
            brs[$i].bit_container = u64::from_le_bytes(unsafe {
                $src.get_unchecked(index..index + 8)
                    .try_into()
                    .unwrap_unchecked()
            });
            // bits_consumed = sub-byte phase + max_num_bits. After the final
            // reload b{s} = (window | 1) << nb_bits, so trailing_zeros(b{s}) is
            // exactly that nb_bits (the sentinel sits at bit nb_bits). Recompute
            // it here instead of carrying a per-stream `nbl` register across the
            // whole burst loop — four fewer loop-live values.
            brs[$i].bits_consumed = $b.trailing_zeros() as u8 + max_num_bits;
            decoders[$i].state = burst_state($b >> table_shift);
        }};
    }
    writeback!(0, b0, ip0, src0);
    writeback!(1, b1, ip1, src1);
    writeback!(2, b2, ip2, src2);
    writeback!(3, b3, ip3, src3);
}

/// One symbol of one stream in [`burst_batch_asm`]: the table entry the top
/// bits index (`r15` holds the shift, `r12` the table), the stream advanced by
/// the entry's low byte, the symbol (its high byte, `ch`) stored `$k` past the
/// stream's output pointer.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
macro_rules! huf_x1_symbol {
    ($b:literal, $op:literal, $k:literal) => {
        concat!(
            "shrx rcx, ",
            $b,
            ", r15\n",
            "movzx ecx, word ptr [r12 + rcx*2]\n",
            "shlx ",
            $b,
            ", ",
            $b,
            ", rcx\n",
            "mov byte ptr [",
            $op,
            " + ",
            $k,
            "], ch\n",
        )
    };
}

/// Symbol `$k` of all four streams.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
macro_rules! huf_x1_round {
    ($k:literal) => {
        concat!(
            huf_x1_symbol!("r8", "rsi", $k),
            huf_x1_symbol!("r9", "rdi", $k),
            huf_x1_symbol!("r10", "rdx", $k),
            huf_x1_symbol!("r11", "rax", $k),
        )
    };
}

/// The loop copies its slots to its own stack and addresses them through
/// `rsp`, as upstream's loop does, where Zen's memory renaming applies to the
/// pointers' store and reload every iteration; at `r14`, in the caller's
/// frame, the loop measured 1-2.4% slower on Zen 5.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
macro_rules! huf_slots_in {
    () => {
        concat!(
            "sub rsp, 40\n",
            "mov rcx, qword ptr [r14]\nmov qword ptr [rsp], rcx\n",
            "mov rcx, qword ptr [r14 + 8]\nmov qword ptr [rsp + 8], rcx\n",
            "mov rcx, qword ptr [r14 + 16]\nmov qword ptr [rsp + 16], rcx\n",
            "mov rcx, qword ptr [r14 + 24]\nmov qword ptr [rsp + 24], rcx\n",
            "mov rcx, qword ptr [r14 + 32]\nmov qword ptr [rsp + 32], rcx",
        )
    };
}
/// The pointers back to the caller's slots, the stack given back.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
macro_rules! huf_slots_out {
    () => {
        concat!(
            "mov rcx, qword ptr [rsp]\nmov qword ptr [r14], rcx\n",
            "mov rcx, qword ptr [rsp + 8]\nmov qword ptr [r14 + 8], rcx\n",
            "mov rcx, qword ptr [rsp + 16]\nmov qword ptr [r14 + 16], rcx\n",
            "add rsp, 40",
        )
    };
}

/// Reload a stream whose input pointer lives in slot `$slot`
/// (upstream zstd `HUF_4X1_RELOAD_STREAM`): step back over the whole bytes
/// consumed, read eight, set the sentinel and skip the sub-byte phase. The
/// pointer is read into `r15` ahead of the bit count and stepped there, and
/// the store back is off the stream's chain: subtracting in memory and
/// reading the result back put a store-forwarding wait on every iteration.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
macro_rules! huf_x1_reload_mem {
    ($b:literal, $slot:literal) => {
        concat!(
            "mov r15, qword ptr [rsp + ",
            $slot,
            "]\n",
            "bsf ",
            $b,
            ", ",
            $b,
            "\n",
            "mov rcx, ",
            $b,
            "\n",
            "shr ",
            $b,
            ", 3\n",
            "sub r15, ",
            $b,
            "\n",
            "mov qword ptr [rsp + ",
            $slot,
            "], r15\n",
            "mov ",
            $b,
            ", r15\n",
            "and ecx, 7\n",
            "mov ",
            $b,
            ", qword ptr [",
            $b,
            "]\n",
            "or ",
            $b,
            ", 1\n",
            "shlx ",
            $b,
            ", ",
            $b,
            ", rcx\n",
        )
    };
}

/// Runs whole iterations of the four-stream loop until `op[0]` reaches
/// `olimit`, each decoding five symbols per stream and reloading all four:
/// the shape of upstream zstd's `HUF_decompress4X1_usingDTable_internal_fast_asm_loop`
/// (`huf_decompress_amd64.S`), in registers the compiler would not give the
/// Rust loop. The symbol store writes a high byte register, which an
/// instruction with a REX prefix cannot address, so the four output pointers
/// sit in registers without one (`rsi`, `rdi`, `rdx`, `rax`) and the entry in
/// `rcx`; streams 1-3 keep their input pointers on the stack and touch them
/// once an iteration, as upstream does. The slots are addressed as
/// eight-byte words, so the loop exists only where pointers are eight bytes:
/// the x32 ABI is `x86_64` with four-byte pointers and takes the Rust loop.
///
/// # Safety
/// The CPU has BMI2. `packed` holds `1 << (64 - table_shift)` entries and
/// `table_shift` is 53 or 54, so five symbols fit an iteration. At least one
/// iteration remains before `op[0]` reaches `olimit`, and every iteration up
/// to it keeps each stream's reads inside its input and its writes inside its
/// output segment (the caller's batch bound).
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
#[inline(always)]
unsafe fn burst_batch_asm(
    b: [&mut u64; 4],
    ip: [&mut *const u8; 4],
    op: [&mut *mut u8; 4],
    olimit: *mut u8,
    packed: *const u16,
    table_shift: u32,
) {
    let [b0, b1, b2, b3] = b;
    let [ip0, ip1, ip2, ip3] = ip;
    let [op0, op1, op2, op3] = op;
    // Streams 1-3's input pointers, the loop bound and the table shift,
    // handed over through r14 and copied below `rsp` for the loop. The
    // reloads borrow r15 and take the shift back from its slot.
    let mut slots: [*const u8; 5] = [
        *ip1,
        *ip2,
        *ip3,
        olimit.cast_const(),
        core::ptr::without_provenance(table_shift as usize),
    ];
    // SAFETY: the caller's contract; the asm reads the table and the input
    // windows and writes the output segments named there, the slots, and its
    // own 40 bytes below `rsp`, taken and given back inside the block (so no
    // `nostack`).
    unsafe {
        core::arch::asm!(
            huf_slots_in!(),
            "2:",
            huf_x1_round!("0"),
            huf_x1_round!("1"),
            huf_x1_round!("2"),
            huf_x1_round!("3"),
            huf_x1_round!("4"),
            "bsf r8, r8",
            "mov rcx, r8",
            "shr r8, 3",
            "sub r13, r8",
            "and ecx, 7",
            "mov r8, qword ptr [r13]",
            "or r8, 1",
            "shlx r8, r8, rcx",
            huf_x1_reload_mem!("r9", "0"),
            huf_x1_reload_mem!("r10", "8"),
            huf_x1_reload_mem!("r11", "16"),
            "mov r15, qword ptr [rsp + 32]",
            "add rsi, 5",
            "add rdi, 5",
            "add rdx, 5",
            "add rax, 5",
            "cmp rsi, qword ptr [rsp + 24]",
            "jb 2b",
            huf_slots_out!(),
            inout("r8") *b0,
            inout("r9") *b1,
            inout("r10") *b2,
            inout("r11") *b3,
            inout("rsi") *op0,
            inout("rdi") *op1,
            inout("rdx") *op2,
            inout("rax") *op3,
            inout("r13") *ip0,
            in("r12") packed,
            in("r14") slots.as_mut_ptr(),
            inout("r15") u64::from(table_shift) => _,
            out("rcx") _,
        );
    }
    *ip1 = slots[0];
    *ip2 = slots[1];
    *ip3 = slots[2];
}

#[cfg(test)]
mod zerocopy_robustness_tests;

#[cfg(test)]
mod burst_gate_tests;
