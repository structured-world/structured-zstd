//! AVX2-tier monolithic sequence-section decoder.
//!
//! One self-contained `#[target_feature(enable = "bmi2,avx2")]` function
//! with the entire decode + execute pipeline as ONE body. Sequence-decode
//! and sequence-execute logic lives in `macro_rules!` blocks that expand
//! textually at every callsite — no inner function CALL boundaries, no
//! reliance on the LLVM inline cost-model (which would not inline through
//! `target_feature` + multiple callsites + `Result<>` panic landings).
//! Macros expand BEFORE LLVM sees the code, guaranteeing zero call
//! overhead regardless of cost-model decisions.
//!
//! BitReader pinned to `Avx2Kernel`; triple-bit extract goes directly
//! through `peek_bits_triple_bmi2` (`_pext_u64` inline at every callsite).
//! Match copy routes to `BufferBackend::exec_sequence_inline_avx2`
//! (32-byte ymm wildcopy).

#![cfg(target_arch = "x86_64")]

use super::buffer_backend::BufferBackend;
use super::decode_buffer::{DecodeBuffer, dict_match_slice};
use super::exec_sequence_inline::{
    MAX_WILDCOPY_OVERSHOOT, exec_sequence_avx2_dict_inline, exec_sequence_avx2_dict_inline_at,
    exec_sequence_avx2_inline_at,
};
use super::scratch::FSEScratch;
#[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
use super::seq_loop_asm::{Exit, Loop, Out};
use super::sequence_section_decoder::{
    ADVANCE, ADVANCE_MASK, ExecSeq, SeqStreamSetup, init_sequence_stream,
};
use crate::blocks::sequence_section::{MAX_OFFSET_CODE, Sequence, SequencesHeader};
use crate::cpu_kernel::Avx2Kernel;
use crate::decoding::errors::{DecodeSequenceError, DecompressBlockError, ExecuteSequencesError};
use crate::decoding::sequence_execution::do_offset_history;
#[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
use crate::{bit_io::BitReaderReversed, fse::SeqFSEDecoder};

/// Textual expansion of per-sequence decode. Reads LL/ML/OF state,
/// performs triple-bit extract via `peek_bits_triple_bmi2` (`_pext_u64`
/// inline when vendor cache enables it), advances the bit cursor.
/// Expands at every callsite inside the AVX2 monolith — no function
/// boundary survives compilation.
macro_rules! decode_one_body {
    ($ll_dec:expr, $ml_dec:expr, $of_dec:expr, $br:expr) => {{
        let ll_state = $ll_dec.state;
        let ml_state = $ml_dec.state;
        let of_state = $of_dec.state;

        let ll_value = ll_state.base_value;
        let ll_num_bits = ll_state.num_additional_bits;
        let ml_value = ml_state.base_value;
        let ml_num_bits = ml_state.num_additional_bits;
        let of_num_bits = of_state.num_additional_bits;
        let of_base = of_state.base_value;

        debug_assert!(of_num_bits <= MAX_OFFSET_CODE);

        let sum_wide = u16::from(of_num_bits) + u16::from(ml_num_bits) + u16::from(ll_num_bits);
        let (obits, ml_add, ll_add) = if sum_wide <= 56 {
            // Upstream `ZSTD_decodeSequence` reads OF/ML/LL as three separate
            // `BIT_readBitsFast` after one reload. The fields are independent so
            // the CPU pipelines them; the old PEXT-triple folded all three into
            // one serial `pext` dependency. One `ensure_bits` up front, then
            // three unchecked reads (same bit order, byte-identical).
            $br.ensure_bits(sum_wide as u8);
            (
                $br.get_bits_unchecked(of_num_bits),
                $br.get_bits_unchecked(ml_num_bits),
                $br.get_bits_unchecked(ll_num_bits),
            )
        } else {
            (
                $br.get_bits(of_num_bits),
                $br.get_bits(ml_num_bits),
                $br.get_bits(ll_num_bits),
            )
        };
        let offset = obits as u32 + of_base;
        debug_assert_ne!(offset, 0);

        Sequence {
            ll: ll_value + ll_add as u32,
            ml: ml_value + ml_add as u32,
            of: offset,
        }
    }};
}

/// Textual expansion of per-sequence execute. Fast path: the inlined AVX2
/// match-copy macro `exec_sequence_avx2_inline_at!`. Cold path: legacy
/// `try_push` + `repeat_lookahead_prefetched`. Expands as a statement-block
/// returning `Result<(), DecompressBlockError>` so the caller can `?`
/// or branch on it as needed.
/// Where the block's output stands, carried in locals for the length of the
/// sequence loop.
///
/// Upstream hoists `op`, `oend`, `litPtr`, `prefixStart` and the rest out of its
/// context before the loop and touches none of them through it
/// (`zstd_decompress_block.c:1620-1670`); its per-sequence gates are then
/// comparisons between registers. Ours asked the buffer instead, and a question
/// asked through `&mut` after a write is a reload the optimiser cannot hoist.
/// The cold paths still own the buffer, so they publish this cursor before
/// running and take it back afterwards.
struct OutCursor {
    /// Start of the linear output. Null when the backend has no inline path,
    /// where it is never read.
    base: *mut u8,
    /// Write position, the backend's `tail`.
    op: usize,
    /// Where writes must stop: the backend's `cap`.
    cap: usize,
    /// `cap` less the wildcopy overshoot, so the per-sequence question "does
    /// this fit, overshoot included" is one comparison against a value the
    /// block computed once. Upstream carries the same thing as a pointer
    /// (`oend_w = oend - WILDCOPY_OVERLENGTH`).
    cap_w: usize,
    /// What `op` is measured against to get the live length: the loop advances
    /// one cursor rather than two, since this does not move while a block
    /// decodes.
    ///
    /// It is a VIRTUAL coordinate, not a position in the buffer. A wrapped
    /// `RingBuffer` has a live length larger than its physical `tail` (it spans
    /// the segment above `head` and the one below `tail`), so this is below
    /// zero there and both it and the subtraction that reads it back are
    /// modular. The buffer's own `head` would not do: `op - head` is not the
    /// live length once the ring wraps.
    live_base: core::num::Wrapping<usize>,
    /// A dictionary match's literals must end below this write position for
    /// the window to still hold the dictionary: the position at capture plus
    /// the room [`DecodeBuffer::dict_window_room`] reported, plus one, or zero
    /// when there was none. Output since capture is counted against that room
    /// in full, which is exact where the backend counts inline writes and
    /// errs toward refusing where it does not; a refusal goes to the paths
    /// that ask the buffer. Only a block-stable cursor reads it.
    dict_end: usize,
}

impl OutCursor {
    /// Take the buffer's position into locals.
    #[inline(always)]
    fn capture<B: BufferBackend>(buffer: &mut DecodeBuffer<B>) -> Self {
        let live = buffer.len();
        let dict_room = if B::CURSOR_IS_BLOCK_STABLE {
            buffer.dict_window_room()
        } else {
            None
        };
        let backend = buffer.buffer_mut();
        let base = if B::SUPPORTS_INLINE_SEQUENCE_EXEC {
            // SAFETY: the const says this backend is linear and overrides it.
            unsafe { backend.inline_exec_base_ptr() }
        } else {
            core::ptr::null_mut()
        };
        let op = backend.tail();
        // The write limit, not the raw capacity: it carries the per-block
        // output ceiling, which a carried cursor cannot ask the backend about
        // once it is ahead of it.
        let cap = backend.inline_write_limit();
        // Past `usize::MAX` the window never runs out within this output.
        let dict_end = dict_room.map_or(0, |room| {
            op.checked_add(room)
                .and_then(|end| end.checked_add(1))
                .unwrap_or(usize::MAX)
        });
        Self {
            base,
            op,
            cap,
            // A sequence takes the overshooting copy when its own bytes end
            // within the write limit and the overshoot within the backend's
            // memory, as upstream bounds it. The limit carries the block
            // maximum, which for a small single-segment frame is the frame's
            // end; folding the overshoot into the limit itself sent the last
            // sequence of every such frame, most of it, to the exact copier
            // even when the caller's slice had room for the overshoot.
            //
            // Saturating is the meaning here, not a masked bound: memory shorter
            // than the overshoot leaves no room for an overshooting write at all,
            // and an end of zero says exactly that, sending every sequence to the
            // exact copier. This is a value computed once per block, not the
            // per-sequence gate; the gate is the comparison against it.
            cap_w: cap.min(
                backend
                    .inline_overshoot_end()
                    .saturating_sub(MAX_WILDCOPY_OVERSHOOT),
            ),
            live_base: core::num::Wrapping(op) - core::num::Wrapping(live),
            dict_end,
        }
    }

    /// Bytes the block can reach back into, which is what a match offset is
    /// checked against.
    #[inline(always)]
    fn live(&self) -> usize {
        (core::num::Wrapping(self.op) - self.live_base).0
    }

    /// Hand the position back to the buffer, before anything that reads or
    /// writes through it.
    #[inline(always)]
    fn publish<B: BufferBackend>(&self, buffer: &mut DecodeBuffer<B>) {
        if B::SUPPORTS_INLINE_SEQUENCE_EXEC {
            // SAFETY: every byte below `op` was written by the copies this
            // cursor tracked, and `op <= cap` held at each of them.
            unsafe { buffer.buffer_mut().inline_exec_commit(self.op) };
        }
    }
}

macro_rules! execute_one_body {
    (
        $cur:expr,
        $buffer:expr,
        $dict:expr,
        $dict_content:expr,
        $literals_buffer:expr,
        $lit_cur:expr,
        $literals_buffer_len:expr,
        $seq_ll:expr,
        $seq_ml:expr,
        $resolved_offset:expr
    ) => {{
        // Labeled-block expansion — every early exit is
        // `break 'exec_inner Err(...)`, no closure, no `?` operator,
        // so the macro body inlines into the caller with zero CALL
        // boundary even at -Copt-level=0.
        let _result: Result<(), DecompressBlockError> = 'exec_inner: {
            let seq_ll_v: u32 = $seq_ll;
            let seq_ml_v: u32 = $seq_ml;
            let resolved_offset_v: u32 = $resolved_offset;
            let literals_buffer_len_v: usize = $literals_buffer_len;
            let lit_cur_before = *$lit_cur;
            let high = match lit_cur_before
                .checked_add(seq_ll_v as usize)
                .filter(|&h| h <= literals_buffer_len_v)
            {
                Some(h) => h,
                None => {
                    break 'exec_inner Err(ExecuteSequencesError::NotEnoughBytesForSequence {
                        wanted: lit_cur_before.saturating_add(seq_ll_v as usize),
                        have: literals_buffer_len_v,
                    }
                    .into());
                }
            };
            // SAFETY: high <= literals_buffer_len_v, lit_cur_before <= high.
            let lits = unsafe { $literals_buffer.get_unchecked(lit_cur_before..high) };
            *$lit_cur = high;

            // The literal-source slack both inline paths need (their `copy16`
            // reads 16 bytes whatever the length, and the wildcopy regime reads
            // the length rounded up to its stride) is guaranteed for the whole
            // block by the literals decoder, which either borrows a Raw section
            // that has the room after it or copies into a buffer that does.
            // Upstream settles it the same way and at the same place
            // (zstd_decompress_block.c:275), which is why its executor has no
            // such test either.
            let inline_literals_ok = B::SUPPORTS_INLINE_SEQUENCE_EXEC;
            let offset = resolved_offset_v as usize;
            // A wrapping backend keeps its own position: the gate below and the
            // commit that normalises the wrap both read the backend's `tail`,
            // so it gets the cursor back before each sequence rather than at
            // the end of the block. Const-folded away for the linear backends,
            // which is where the carried cursor was measured.
            if !B::CURSOR_IS_BLOCK_STABLE {
                *$cur = OutCursor::capture($buffer);
            }
            // Both terms are bounded (the live output by the window cap, the
            // literal run by a block), so this cannot wrap on any target this
            // builds for, and it reads locals rather than the buffer. The
            // assertion keeps the bound the plain addition replaced: if a
            // backend or window change ever breaks it, the whole debug suite
            // says so rather than a release build wrapping into a wrong
            // prefix-resident answer.
            debug_assert!(
                $cur.live().checked_add(lits.len()).is_some(),
                "live output plus the literal run must not wrap",
            );
            // A zero offset IS reachable on malformed input (fuzzing found it on
            // the lookahead arm, through `do_offset_history`), and executing it
            // would take the write position as its own match source. Measuring
            // `offset - 1` modularly folds that refusal into this gate: zero
            // wraps to the largest value and is never resident, so it leaves
            // the hot path here and is named on the cold one below, while every
            // other offset compares exactly as `offset <= live + lits`.
            // Upstream does the same with `temp -= !temp`
            // (zstd_decompress_block.c, ZSTD_decodeSequence).
            let prefix_resident = offset.wrapping_sub(1) < $cur.live() + lits.len();

            // `inline_exec_ok` lets a wrapping backend (RingBuffer) veto the
            // inline path when the live region is not contiguous at `tail`;
            // linear backends fold it to a capacity question.
            if prefix_resident {
                // The backend gate answers two things: a wrapping backend's
                // "does this write stay contiguous", and a linear one's
                // per-block ceiling. The ceiling is already folded into the
                // limit this cursor carries, and the cursor is ahead of the
                // backend's own length, so for a carried cursor that gate is
                // strictly weaker than the comparison below and only costs the
                // loads it takes to ask. The ring, which cannot carry a cursor,
                // still needs it.
                if inline_literals_ok
                    && (B::CURSOR_IS_BLOCK_STABLE
                        || $buffer.buffer_mut().inline_exec_ok(
                            seq_ll_v as usize,
                            seq_ml_v as usize,
                            offset,
                        ))
                {
                    // SAFETY: parent-slice provenance; offset prefix-resident.
                    let lit_src = unsafe { $literals_buffer.as_ptr().add(lit_cur_before) };
                    // Inline the AVX2 exec body at the call site (no trait-method
                    // call boundary; see `exec_sequence_avx2_inline`), addressed
                    // by the cursor this loop carries.
                    let r = exec_sequence_avx2_inline_at!(
                        $cur.base,
                        $cur.op,
                        $cur.cap,
                        $cur.cap_w,
                        lit_src,
                        seq_ll_v as usize,
                        offset,
                        seq_ml_v as usize,
                        $buffer.far_copy_by_string_moves()
                    );
                    match r {
                        Ok(total) => {
                            $cur.op += total;
                            // A wrapping backend has to see the write now, so
                            // its commit can normalise the wrap before the next
                            // sequence asks the gate above.
                            if !B::CURSOR_IS_BLOCK_STABLE {
                                $cur.publish($buffer);
                            }
                            // Inline path bypasses the wrapper's output counter;
                            // keep it current for backends that read it
                            // (Ring/Flat resume + dict gate). Const-folded away
                            // for UserSliceBackend.
                            if B::INLINE_EXEC_MAINTAINS_OUTPUT_COUNTER {
                                $buffer.advance_output_counter((seq_ll_v + seq_ml_v) as u64);
                            }
                            break 'exec_inner Ok(());
                        }
                        Err(e) => {
                            break 'exec_inner Err(DecompressBlockError::ExecuteSequencesError(e));
                        }
                    }
                }
                // Reaches past the output into the dictionary. When the whole match
                // sits inside reachable dictionary content the copy is one more
                // inline copy, the way upstream handles its extDict branch;
                // anything else is the cold path's. The gate is the DICTIONARY one:
                // the source is a separate allocation, so the output-resident bound
                // does not apply and asking for it would refuse every such match on
                // a wrapped ring.
            }

            // A match wholly inside the dictionary, on the cursor this loop
            // carries: upstream's extDict branch of `ZSTD_execSequence`
            // (zstd_decompress_block.c 1052-1058) rebases onto the dictionary
            // and copies, on registers. A zero offset is no dictionary match
            // and goes on to the refusal below.
            if B::CURSOR_IS_BLOCK_STABLE
                && inline_literals_ok
                && $cur.op + lits.len() < $cur.dict_end
                && let Some(dict_src) = dict_match_slice(
                    $dict_content,
                    $cur.live() + lits.len(),
                    offset,
                    seq_ml_v as usize,
                )
            {
                // SAFETY: parent-slice provenance, as above.
                let lit_src = unsafe { $literals_buffer.as_ptr().add(lit_cur_before) };
                let r = exec_sequence_avx2_dict_inline_at!(
                    $cur.base,
                    $cur.op,
                    $cur.cap,
                    $cur.cap_w,
                    lit_src,
                    seq_ll_v as usize,
                    dict_src,
                    seq_ml_v as usize
                );
                match r {
                    Ok(total) => {
                        $cur.op += total;
                        if B::INLINE_EXEC_MAINTAINS_OUTPUT_COUNTER {
                            $buffer.advance_output_counter((seq_ll_v + seq_ml_v) as u64);
                        }
                        break 'exec_inner Ok(());
                    }
                    Err(e) => {
                        break 'exec_inner Err(DecompressBlockError::ExecuteSequencesError(e));
                    }
                }
            }

            // Everything below reads or writes through the buffer, so it gets
            // the cursor back first and this loop re-reads it afterwards.
            $cur.publish($buffer);

            if resolved_offset_v == 0 {
                break 'exec_inner Err(ExecuteSequencesError::ZeroOffset.into());
            }

            // Reaches past the output into the dictionary. When the whole match
            // sits inside reachable dictionary content the copy is one more
            // inline copy, the way upstream handles its extDict branch;
            // anything else is the cold path's. The gate is the DICTIONARY one:
            // the source is a separate allocation, so the output-resident bound
            // does not apply and asking for it would refuse every such match on
            // a wrapped ring.
            if !prefix_resident
                && inline_literals_ok
                && $buffer
                    .buffer_mut()
                    .inline_exec_dict_ok(seq_ll_v as usize, seq_ml_v as usize)
                && let Some(dict_src) = $buffer.dict_match_source(
                    $dict_content,
                    seq_ll_v as usize,
                    offset,
                    seq_ml_v as usize,
                )
            {
                // SAFETY: parent-slice provenance, as above.
                let lit_src = unsafe { $literals_buffer.as_ptr().add(lit_cur_before) };
                let r = exec_sequence_avx2_dict_inline!(
                    $buffer,
                    lit_src,
                    seq_ll_v as usize,
                    dict_src,
                    seq_ml_v as usize
                );
                if r.is_ok() && B::INLINE_EXEC_MAINTAINS_OUTPUT_COUNTER {
                    $buffer.advance_output_counter((seq_ll_v + seq_ml_v) as u64);
                }
                *$cur = OutCursor::capture($buffer);
                break 'exec_inner r.map_err(DecompressBlockError::ExecuteSequencesError);
            }

            // Cold fallback.
            let cold = 'cold: {
                if let Err(e) = $buffer.try_push::<Avx2Kernel>(lits) {
                    break 'cold Err(ExecuteSequencesError::from(e).into());
                }
                match $buffer.repeat_lookahead_prefetched::<Avx2Kernel>(
                    $dict,
                    resolved_offset_v as usize,
                    seq_ml_v as usize,
                ) {
                    Ok(()) => Ok(()),
                    Err(e) => Err(ExecuteSequencesError::from(e).into()),
                }
            };
            *$cur = OutCursor::capture($buffer);
            cold
        };
        _result
    }};
}

/// Executes a sequence the assembly loop left decoded: the whole Rust
/// execution path, out of line, so the loop's caller stays the size of the
/// loop. A loop leaves a couple of sequences a block this way.
///
/// # Safety
/// The CPU has BMI2 and AVX2, and the arguments are those of
/// [`run_short_arm_asm`] for the block.
#[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
#[target_feature(enable = "bmi2,avx2")]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn execute_pending<B: BufferBackend>(
    cur: &mut OutCursor,
    buffer: &mut DecodeBuffer<B>,
    dict: Option<&crate::decoding::dictionary::Dictionary>,
    dict_content: &[u8],
    literals_buffer: &[u8],
    lit_cur: &mut usize,
    literals_buffer_len: usize,
    seq_ll: u32,
    seq_ml: u32,
    resolved_offset: u32,
) -> Result<(), DecompressBlockError> {
    execute_one_body!(
        cur,
        buffer,
        dict,
        dict_content,
        literals_buffer,
        lit_cur,
        literals_buffer_len,
        seq_ll,
        seq_ml,
        resolved_offset
    )
}

/// The short arm in assembly (`seq_loop_asm`) for a backend whose cursor
/// holds for the block: runs the block's last `steps` sequences, the last
/// leaving the states alone, executing here every sequence the loop leaves
/// decoded, and returns how many are still to run, decoded from the reader's
/// position (only after a corrupt stream ran the reader past its window).
/// Inlined into the block driver: the loop runs every block, so a call would
/// pay its frame and the spill of its arguments once a block, while the Rust
/// loop it once kept apart is the cold fallback now. One monomorph per entry
/// form (`WORDS`, see [`Loop`]), picked by the caller.
///
/// # Safety
/// The CPU has BMI2 and AVX2. The reader holds a plain window
/// (`seq_loop_asm::can_enter`), the states come from validated tables, `cur`
/// is the block's cursor over a linear output, and the literals carry their 32
/// bytes of read slack. `steps >= 1`.
#[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
#[target_feature(enable = "bmi2,avx2")]
#[inline]
#[allow(clippy::too_many_arguments)]
unsafe fn run_short_arm_asm<B: BufferBackend, const WORDS: bool>(
    buffer: &mut DecodeBuffer<B>,
    cur: &mut OutCursor,
    br: &mut BitReaderReversed<'_, Avx2Kernel>,
    ll_dec: &mut SeqFSEDecoder<'_>,
    ml_dec: &mut SeqFSEDecoder<'_>,
    of_dec: &mut SeqFSEDecoder<'_>,
    hist: &mut [u32; 3],
    dict: Option<&crate::decoding::dictionary::Dictionary>,
    dict_content: &[u8],
    literals_buffer: &[u8],
    literals_buffer_len: usize,
    lit_cur: &mut usize,
    seq_sum: &mut u32,
    steps: usize,
) -> Result<usize, DecompressBlockError> {
    let out = Out {
        base: cur.base,
        cap_w: cur.cap_w,
        cap: cur.cap,
        live_base: cur.live_base.0,
        dict_end: cur.dict_end,
    };
    // SAFETY: the caller's contract; the reader, states and history stay
    // with the loop until `finish` below.
    let mut asm_loop = unsafe {
        Loop::<WORDS>::new(
            br,
            ll_dec,
            ml_dec,
            of_dec,
            hist,
            &out,
            literals_buffer.as_ptr(),
            literals_buffer_len,
            dict_content,
            steps,
        )
    };
    let mut result = Ok(());
    loop {
        let op_before = cur.op;
        // SAFETY: `Loop::new` above; every pending sequence so far was
        // executed below and counted.
        let exit = unsafe { asm_loop.pass(&mut cur.op, lit_cur) };
        let ran = cur.op - op_before;
        *seq_sum = seq_sum.wrapping_add(ran as u32);
        if B::INLINE_EXEC_MAINTAINS_OUTPUT_COUNTER {
            buffer.advance_output_counter(ran as u64);
        }
        let (seq_ll, seq_ml, resolved_offset) = match exit {
            Exit::Pending { ll, ml, offset } => (ll, ml, offset),
            Exit::Done | Exit::Boundary => break,
        };
        // SAFETY: the CPU has BMI2 and AVX2 (this function's own contract).
        let r = unsafe {
            execute_pending(
                cur,
                buffer,
                dict,
                dict_content,
                literals_buffer,
                lit_cur,
                literals_buffer_len,
                seq_ll,
                seq_ml,
                resolved_offset,
            )
        };
        if let Err(e) = r {
            result = Err(e);
            break;
        }
        *seq_sum = seq_sum.wrapping_add(seq_ll).wrapping_add(seq_ml);
        asm_loop.executed_pending();
        if asm_loop.left() == 0 {
            break;
        }
    }
    let left = asm_loop.left();
    asm_loop.finish(br, ll_dec, ml_dec, of_dec, hist);
    result.map(|()| left)
}

/// The long-pipeline arm (an 8-deep lookahead ring that prefetches each
/// match's source ahead of executing it), out of line: it runs on blocks whose
/// offsets reach far, and the short arm's caller keeps only what it runs.
/// Returns the offset history the block leaves; the caller publishes the
/// cursor and restores the buffer on an error.
///
/// # Safety
/// The CPU has BMI2 and AVX2; the reader, the states and the cursor come from
/// the block's `init_sequence_stream` and [`OutCursor::capture`].
#[target_feature(enable = "bmi2,avx2")]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn run_long_pipeline<B: BufferBackend>(
    br: &mut crate::bit_io::BitReaderReversed<'_, Avx2Kernel>,
    ll_dec: &mut crate::fse::SeqFSEDecoder<'_>,
    ml_dec: &mut crate::fse::SeqFSEDecoder<'_>,
    of_dec: &mut crate::fse::SeqFSEDecoder<'_>,
    max_update_bits: u8,
    old_buffer_size: usize,
    num_sequences: usize,
    cur: &mut OutCursor,
    buffer: &mut DecodeBuffer<B>,
    dict: Option<&crate::decoding::dictionary::Dictionary>,
    dict_content: &[u8],
    literals_buffer: &[u8],
    literals_buffer_len: usize,
    lit_cur: &mut usize,
    seq_sum: &mut u32,
    offset_hist: &[u32; 3],
) -> Result<[u32; 3], DecompressBlockError> {
    let mut prefetch_pos: usize = old_buffer_size;
    let mut shadow_hist: [u32; 3] = *offset_hist;
    let mut ring: [ExecSeq; ADVANCE] = [ExecSeq {
        ll: 0,
        ml: 0,
        actual_offset: 0,
    }; ADVANCE];

    // The probe below is bounded by the BACKEND's length, which a carried
    // cursor leaves behind for the whole block, so every source the block
    // itself produced is refused. That is deliberate, and it was measured:
    // addressing the probe through the cursor instead (128 KiB block, one
    // cold dictionary, so 281 of its 391 probes are the refused ones) cost
    // 3.0% — 9.07 s against 9.34 s over 20k decodes, ranges disjoint across
    // three interleaved pairs. A source this block wrote is at most a block
    // back and microseconds old, so warming it buys nothing while the two
    // hints and the bound cost per sequence. The probe exists for the long
    // offsets the arm is gated on, and those sit below the backend's length
    // already.
    //
    // Prefill ring with ADVANCE decoded+prefetched sequences.
    for slot in ring.iter_mut() {
        let seq = decode_one_body!(ll_dec, ml_dec, of_dec, br);
        let actual_offset = do_offset_history(seq.of, seq.ll, &mut shadow_hist);
        let match_start = prefetch_pos.wrapping_add(seq.ll as usize);
        let source_idx = match_start.wrapping_sub(actual_offset as usize);
        buffer.prefetch_lookahead_match_source(source_idx);
        prefetch_pos = match_start.wrapping_add(seq.ml as usize);
        *slot = ExecSeq {
            ll: seq.ll,
            ml: seq.ml,
            actual_offset,
        };
        br.ensure_bits(max_update_bits);
        ll_dec.update_state_fast(br);
        ml_dec.update_state_fast(br);
        of_dec.update_state_fast(br);
    }

    // SAFETY: alignment-only asm, no memory or register clobbers.
    unsafe {
        core::arch::asm!(
            ".p2align 6",
            "nop",
            ".p2align 5",
            "nop",
            ".p2align 3",
            options(nomem, nostack, preserves_flags)
        );
    }

    for i in ADVANCE..num_sequences {
        let seq = decode_one_body!(ll_dec, ml_dec, of_dec, br);
        let actual_offset = do_offset_history(seq.of, seq.ll, &mut shadow_hist);
        let match_start = prefetch_pos.wrapping_add(seq.ll as usize);
        let source_idx = match_start.wrapping_sub(actual_offset as usize);
        buffer.prefetch_lookahead_match_source(source_idx);
        prefetch_pos = match_start.wrapping_add(seq.ml as usize);

        let slot = i & ADVANCE_MASK;
        let exec_seq = ring[slot];
        ring[slot] = ExecSeq {
            ll: seq.ll,
            ml: seq.ml,
            actual_offset,
        };

        execute_one_body!(
            cur,
            buffer,
            dict,
            dict_content,
            literals_buffer,
            lit_cur,
            literals_buffer_len,
            exec_seq.ll,
            exec_seq.ml,
            exec_seq.actual_offset
        )?;
        *seq_sum = seq_sum.wrapping_add(exec_seq.ll).wrapping_add(exec_seq.ml);

        if i + 1 < num_sequences {
            br.ensure_bits(max_update_bits);
            ll_dec.update_state_fast(br);
            ml_dec.update_state_fast(br);
            of_dec.update_state_fast(br);
        }
    }

    // Drain the remaining ADVANCE ring slots.
    for k in 0..ADVANCE {
        let slot = (num_sequences + k) & ADVANCE_MASK;
        let exec_seq = ring[slot];
        execute_one_body!(
            cur,
            buffer,
            dict,
            dict_content,
            literals_buffer,
            lit_cur,
            literals_buffer_len,
            exec_seq.ll,
            exec_seq.ml,
            exec_seq.actual_offset
        )?;
        *seq_sum = seq_sum.wrapping_add(exec_seq.ll).wrapping_add(exec_seq.ml);
    }
    Ok(shadow_hist)
}

/// AVX2-tier monolithic decode + execute. Outer init, RLE dispatch, FSE
/// state init, both pipeline arms, sequence-decode (via
/// `decode_one_body!`) and sequence-execute (via `execute_one_body!`)
/// all live in one function body. Macros guarantee textual expansion
/// at every callsite — no inner function boundaries.
///
/// # Safety
/// Caller must have verified that the runtime CPU advertises BMI2 + AVX2.
/// The dispatcher in `decode_and_execute_sequences` gates this on
/// `detect_cpu_kernel() == Avx2`. The section holds at least one sequence.
#[target_feature(enable = "bmi2,avx2")]
#[allow(clippy::too_many_lines)]
// The block's inputs, each already a scalar or a borrow the caller holds.
// Grouping them into a struct to satisfy the lint would marshal a record per
// block for a function whose whole point is to keep the loop's operands in
// registers; upstream passes the same set the same way.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn decode_and_execute_sequences_avx2<'fse, B: BufferBackend>(
    section: &SequencesHeader,
    source: &[u8],
    fse: &'fse mut FSEScratch,
    buffer: &mut DecodeBuffer<B>,
    offset_hist: &mut [u32; 3],
    literals_buffer: &[u8],
    literals_len: usize,
    dict: Option<&'fse crate::decoding::dictionary::Dictionary>,
) -> Result<(), DecompressBlockError> {
    let SeqStreamSetup {
        mut br,
        mut ll_dec,
        mut ml_dec,
        mut of_dec,
        max_update_bits,
        old_buffer_size,
        num_sequences,
        use_long_pipeline,
    } = init_sequence_stream::<B, Avx2Kernel>(section, source, fse, buffer, dict)?;
    // `literals_buffer` runs past the literals by the copiers' read slack, so
    // the literal count is the parameter, never the slice's length. The slack
    // is the source-read contract of the inline copiers, which read sixteen
    // bytes whatever the literal length and round the wildcopy up to its
    // stride, so assert it rather than the count alone: a sequence section
    // exists here, and the literals decoder pads whenever one does.
    let literals_buffer_len = literals_len;
    debug_assert!(
        literals_buffer.len() >= literals_len + crate::WILDCOPY_OVERLENGTH,
        "literals view lacks the copiers' read slack: {} bytes for {literals_len} literals",
        literals_buffer.len(),
    );
    let mut lit_cur: usize = 0;
    let mut seq_sum: u32 = 0;
    // Invariant for the whole block, so it is resolved here rather than per
    // sequence inside the dictionary-source selector.
    let dict_content: &[u8] = match dict {
        Some(d) => &d.dict_content,
        None => &[],
    };

    let buffer_checkpoint = buffer.checkpoint();
    let saved_offset_hist = *offset_hist;
    // Where the output stands, in locals for the length of the loop. Published
    // back to the buffer on every path that leaves it.
    let mut cur = OutCursor::capture(buffer);

    if use_long_pipeline {
        // SAFETY: the CPU has BMI2 and AVX2 (this function's own contract).
        let r = unsafe {
            run_long_pipeline(
                &mut br,
                &mut ll_dec,
                &mut ml_dec,
                &mut of_dec,
                max_update_bits,
                old_buffer_size,
                num_sequences,
                &mut cur,
                buffer,
                dict,
                dict_content,
                literals_buffer,
                literals_buffer_len,
                &mut lit_cur,
                &mut seq_sum,
                offset_hist,
            )
        };
        cur.publish(buffer);
        match r {
            Ok(shadow_hist) => *offset_hist = shadow_hist,
            Err(e) => {
                if buffer.try_restore_checkpoint(buffer_checkpoint) {
                    *offset_hist = saved_offset_hist;
                }
                return Err(e);
            }
        }
    } else {
        // === Short-block arm (straight single-pass fused loop) ===
        let mut shadow_hist = *offset_hist;
        let mut fallback_err: Option<DecompressBlockError> = None;
        debug_assert!(max_update_bits <= 9 + 9 + 8);
        // SAFETY: init_sequence_stream established the reader window by
        // reading the padding marker, and at most 64 bits are consumed between
        // reloads (see `refill_sequence`).
        unsafe { br.refill_sequence() };
        // One sequence: decode it, advance the states unless it is the last,
        // execute it. A failure leaves `$out` with the error recorded.
        macro_rules! short_step {
            ($advance:expr, $out:lifetime) => {{
                // The states advance for the NEXT sequence inside the decode,
                // ahead of executing this one, as upstream advances them at the
                // end of `ZSTD_decodeSequence` and only then calls
                // `ZSTD_execSequence`. The execute reads no bits, so the
                // bitstream order is unchanged, and the three FSE states plus the
                // bit reader stop being live across the heavy match copy.
                // SAFETY: init_sequence_stream validated the states and
                // established the reader window. The initial and per-sequence
                // checked refills restore bits_consumed < 8, and decode_resolved
                // reserves enough bits for the state updates below.
                let seq = unsafe {
                    super::seq_decoder_scalar::decode_resolved(
                        &ll_dec,
                        &ml_dec,
                        &of_dec,
                        &mut br,
                        &mut shadow_hist,
                    )
                };
                let (seq_ll, seq_ml, resolved_offset) = (seq.ll, seq.ml, seq.of);
                if $advance {
                    ll_dec.update_state_fast(&mut br);
                    ml_dec.update_state_fast(&mut br);
                    of_dec.update_state_fast(&mut br);
                    // SAFETY: as before the loop; the window only moves toward
                    // the start of the source.
                    unsafe { br.refill_sequence() };
                }
                // Where the assembly loop runs, the sequences it leaves and the
                // block's tail share one out-of-line copy of the execution
                // path, so the frame's hot code holds it once.
                #[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
                let shared = B::CURSOR_IS_BLOCK_STABLE && B::SUPPORTS_INLINE_SEQUENCE_EXEC;
                #[cfg(not(all(target_pointer_width = "64", not(feature = "fuzz-exports"))))]
                let shared = false;
                let r = if shared {
                    #[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
                    // SAFETY: the CPU has BMI2 and AVX2 (this function's own
                    // contract); the arguments are the block's.
                    let r = unsafe {
                        execute_pending(
                            &mut cur,
                            buffer,
                            dict,
                            dict_content,
                            literals_buffer,
                            &mut lit_cur,
                            literals_buffer_len,
                            seq_ll,
                            seq_ml,
                            resolved_offset,
                        )
                    };
                    #[cfg(not(all(target_pointer_width = "64", not(feature = "fuzz-exports"))))]
                    let r = Ok(());
                    r
                } else {
                    execute_one_body!(
                        &mut cur,
                        buffer,
                        dict,
                        dict_content,
                        literals_buffer,
                        &mut lit_cur,
                        literals_buffer_len,
                        seq_ll,
                        seq_ml,
                        resolved_offset
                    )
                };
                if let Err(e) = r {
                    fallback_err = Some(e);
                    break $out;
                }
                seq_sum = seq_sum.wrapping_add(seq_ll).wrapping_add(seq_ml);
            }};
        }
        // The block decoder calls in only for a section with sequences.
        debug_assert!(num_sequences > 0, "sequence section without sequences");
        'short: {
            // Sequences still to run in Rust: all of them, unless the assembly
            // below takes them first.
            #[cfg_attr(
                not(all(target_pointer_width = "64", not(feature = "fuzz-exports"))),
                allow(unused_mut)
            )]
            let mut rust_steps = num_sequences;
            // Where the cursor holds for the whole block, the assembly
            // (`seq_loop_asm`) runs the block, as upstream's one loop does; a
            // sequence it leaves decoded is executed here. The Rust loop below
            // takes a stream too short for the assembly's reload, and the rest
            // of a corrupt one.
            #[cfg(all(target_pointer_width = "64", not(feature = "fuzz-exports")))]
            if B::CURSOR_IS_BLOCK_STABLE
                && B::SUPPORTS_INLINE_SEQUENCE_EXEC
                && super::seq_loop_asm::can_enter(&br)
            {
                // SAFETY: the reader was refilled after its last read (before
                // the loop) and holds a plain window, the states come from
                // validated tables, the cursor's base is a linear output
                // writable through `cap_w + 31` with its live bytes written,
                // and the literals carry their 32 bytes of read slack (the
                // assertion at the top of this function).
                // The entry form is the decoder's kept answer for this CPU,
                // taken once per block; each form is its own monomorph.
                let words = buffer.seq_entries_as_words();
                #[cfg(all(test, feature = "std"))]
                let words = super::seq_loop_asm::tests::forced_words().unwrap_or(words);
                macro_rules! run_form {
                    ($words:literal) => {
                        run_short_arm_asm::<B, $words>(
                            buffer,
                            &mut cur,
                            &mut br,
                            &mut ll_dec,
                            &mut ml_dec,
                            &mut of_dec,
                            &mut shadow_hist,
                            dict,
                            dict_content,
                            literals_buffer,
                            literals_buffer_len,
                            &mut lit_cur,
                            &mut seq_sum,
                            rust_steps,
                        )
                    };
                }
                let r = unsafe {
                    if words {
                        run_form!(true)
                    } else {
                        run_form!(false)
                    }
                };
                match r {
                    Ok(left) => rust_steps = left,
                    Err(e) => {
                        fallback_err = Some(e);
                        break 'short;
                    }
                }
            }
            // One expansion for every sequence, the last leaving the states
            // alone: the question is one predictable branch, where a second
            // expansion for the last would double the code this loop holds.
            for step in 0..rust_steps {
                short_step!(step + 1 < rust_steps, 'short);
            }
        }
        cur.publish(buffer);
        if let Some(e) = fallback_err {
            let _ = buffer.try_restore_checkpoint(buffer_checkpoint);
            return Err(e);
        }
        *offset_hist = shadow_hist;
    }

    let remaining = br.bits_remaining();
    if remaining != 0 {
        if buffer.try_restore_checkpoint(buffer_checkpoint) {
            *offset_hist = saved_offset_hist;
        }
        if remaining < 0 {
            return Err(DecodeSequenceError::NotEnoughBytesForNumSequences.into());
        }
        return Err(DecodeSequenceError::ExtraBits {
            bits_remaining: remaining,
        }
        .into());
    }

    if lit_cur < literals_buffer_len {
        let rest = &literals_buffer[lit_cur..literals_buffer_len];
        buffer
            .try_push::<Avx2Kernel>(rest)
            .map_err(ExecuteSequencesError::from)?;
        seq_sum = seq_sum.wrapping_add(rest.len() as u32);
    }

    let diff = buffer.len() - old_buffer_size;
    debug_assert_eq!(
        seq_sum as usize, diff,
        "seq_sum {seq_sum} != buffer growth {diff}"
    );
    Ok(())
}
