use super::{
    FseTableMode, LastUsedTable, RawSequence, SEQUENCE_CODE_SLOTS, SequenceHistogram,
    choose_table_from_counts, emit_single_sequence_block, encode_literal_length, encode_match_len,
    encode_offset_with_history, min_gain, min_literals_to_compress, name_repeats, previous_table,
    remember_last_used_tables,
};
use crate::encoding::frame_compressor::{
    CompressState, DictTable, FseTables, LastHuffTable, PreviousFseTable, SharedFseTable,
};
use crate::encoding::strategy::StrategyTag;
use crate::encoding::workspace::{RegionVec, Workspace, region_bytes};
use crate::fse::fse_encoder::{FSETable, build_table_from_symbol_counts};
use crate::huff0::huff0_encoder;
use alloc::vec::Vec;

/// The table selection for a stream given as codes: counts them, then selects
/// as the encoder does, pricing the unadjusted histogram.
fn choose_table<'a>(
    previous: Option<&'a PreviousFseTable>,
    default_table: &'a FSETable,
    data: impl Iterator<Item = u8>,
    max_log: u8,
    strategy: StrategyTag,
    next: &'a mut Option<SharedFseTable>,
) -> FseTableMode<'a> {
    let mut counts: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
    let mut total = 0usize;
    let mut max_symbol = 0usize;
    for symbol in data {
        let symbol = symbol as usize;
        counts[symbol] += 1;
        total += 1;
        max_symbol = max_symbol.max(symbol);
    }
    choose_table_from_counts(
        previous,
        default_table,
        &mut counts,
        total,
        max_symbol,
        max_log,
        strategy,
        None,
        next,
    )
}

fn tables_match(
    lhs: &crate::fse::fse_encoder::FSETable,
    rhs: &crate::fse::fse_encoder::FSETable,
) -> bool {
    lhs.table_size == rhs.table_size
        && (0..=255u8)
            .all(|symbol| lhs.symbol_probability(symbol) == rhs.symbol_probability(symbol))
}

#[test]
fn repeat_offset_codes_follow_rfc_mapping() {
    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(10, 5, &mut hist), 1);
    assert_eq!(hist, [10, 20, 30]);

    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(20, 5, &mut hist), 2);
    assert_eq!(hist, [20, 10, 30]);

    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(30, 5, &mut hist), 3);
    assert_eq!(hist, [30, 10, 20]);

    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(20, 0, &mut hist), 1);
    assert_eq!(hist, [20, 10, 30]);

    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(30, 0, &mut hist), 2);
    assert_eq!(hist, [30, 10, 20]);

    let mut hist = [10, 20, 30];
    assert_eq!(encode_offset_with_history(9, 0, &mut hist), 3);
    assert_eq!(hist, [9, 10, 20]);
}

/// A scan coding against its search's repeats codes a hashed match as the
/// offset plus 3 even when it equals the repeat its literal count names, and
/// rotates its own repeats; the block recode names that repeat and keeps the
/// decoder's history, where the search's shifted (0.002-0.007% of a frame at
/// the negative levels). A repcode hit after it, coded against the search's
/// repeats, must come out against the decoder's. Runs on every target.
#[test]
fn name_repeats_codes_a_hashed_match_equal_to_the_named_repeat_as_that_repeat() {
    let seq = |ll: u32, off_base: u32| RawSequence {
        ll,
        ml: 4,
        off_base,
    };
    // Repeats [10, 20]. 1: a hashed match at 10 after literals (search: 13,
    // repeats -> [10, 10]); 2: a hashed match at 20 after none (search: 23,
    // repeats -> [20, 10]; decoder: rep[1] after none, repeat 1, swap ->
    // [20, 10]); 3: the search's repcode hit at 20 after literals (repeat 1);
    // 4: a new offset 30.
    let mut block = [seq(3, 13), seq(0, 23), seq(2, 1), seq(5, 33)];
    let mut hist = [10, 20, 40];
    name_repeats(&mut block, &mut hist);
    let codes: Vec<u32> = block.iter().map(|s| s.off_base).collect();
    assert_eq!(codes, [1, 1, 1, 33]);
    assert_eq!(hist[..2], [30, 20]);
}

#[test]
fn min_literals_to_compress_returns_per_strategy_floor() {
    for strat in [
        StrategyTag::Fast,
        StrategyTag::Dfast,
        StrategyTag::Greedy,
        StrategyTag::Lazy,
        StrategyTag::Btlazy2,
    ] {
        assert_eq!(min_literals_to_compress(strat, false), 64);
        assert_eq!(min_literals_to_compress(strat, true), 6);
    }
    assert_eq!(min_literals_to_compress(StrategyTag::BtOpt, false), 32);
    assert_eq!(min_literals_to_compress(StrategyTag::BtOpt, true), 6);
    assert_eq!(min_literals_to_compress(StrategyTag::BtUltra, false), 16);
    assert_eq!(min_literals_to_compress(StrategyTag::BtUltra, true), 6);
    assert_eq!(min_literals_to_compress(StrategyTag::BtUltra2, false), 8);
    assert_eq!(min_literals_to_compress(StrategyTag::BtUltra2, true), 6);
}

#[test]
fn min_gain_returns_per_strategy_margin() {
    let src = 4096usize;
    for strat in [
        StrategyTag::Fast,
        StrategyTag::Dfast,
        StrategyTag::Greedy,
        StrategyTag::Lazy,
        StrategyTag::Btlazy2,
        StrategyTag::BtOpt,
    ] {
        assert_eq!(min_gain(src, strat), (src >> 6) + 2);
    }
    assert_eq!(min_gain(src, StrategyTag::BtUltra), (src >> 7) + 2);
    assert_eq!(min_gain(src, StrategyTag::BtUltra2), (src >> 8) + 2);
    assert_eq!(min_gain(0, StrategyTag::Fast), 2);
    assert_eq!(min_gain(63, StrategyTag::Fast), 2);
    assert_eq!(min_gain(64, StrategyTag::Fast), 3);
}

#[test]
fn use_raw_literal_fallback_uses_payload_vs_srcsize_threshold() {
    use super::{compressed_literals_header_bytes, use_raw_literal_fallback};
    // Upstream zstd formula: `huf_section_size >= literals_len - min_gain`,
    // payload-vs-srcSize (no headers on either side). Verify the
    // gate is symmetric in header overhead by hitting the boundary
    // where the old on-wire `total >= raw_section - mg` form would
    // have disagreed.
    let strategy = StrategyTag::Fast; // min_gain(20, Fast) = (20>>6)+2 = 2

    // literals_len = 20: raw_header = 1, compressed_header = 3.
    // New threshold (payload-vs-srcSize):
    //   keep huf iff huf_section_size <  20 - 2 = 18
    //   fallback   iff huf_section_size >= 18
    //
    // Old (regressed) threshold on-wire-vs-on-wire:
    //   total = huf_section_size + 3
    //   fallback iff total >= (20 + 1) - 2 = 19
    //                iff huf_section_size >= 16
    //
    // Gap where formulas disagree: huf_section_size in [16, 18).
    // The new formula MUST keep huf in this gap.
    let literals_len = 20usize;
    // Sanity-check the literals-header constants the math relies on.
    assert_eq!(compressed_literals_header_bytes(literals_len), 3);
    assert_eq!(super::uncompressed_literals_header_bytes(literals_len), 1);

    // Inside the gap — new keeps, old would have rejected:
    assert!(!use_raw_literal_fallback(16, literals_len, strategy));
    assert!(!use_raw_literal_fallback(17, literals_len, strategy));

    // At/above new threshold — both new and old fall back:
    assert!(use_raw_literal_fallback(18, literals_len, strategy));
    assert!(use_raw_literal_fallback(19, literals_len, strategy));

    // Below the old threshold — both keep:
    assert!(!use_raw_literal_fallback(15, literals_len, strategy));
    assert!(!use_raw_literal_fallback(0, literals_len, strategy));
}

#[test]
fn prefer_repeat_eligible_applies_gate() {
    use super::prefer_repeat_eligible;
    // Upstream zstd `zstd_compress_literals.c:165`:
    //   strategy < ZSTD_lazy && srcSize <= 1024 -> HUF_flags_preferRepeat
    // ZSTD_lazy == 4 in upstream zstd enum; our `< Lazy` set is
    // {Fast, Dfast, Greedy}. Verify the gate fires for each
    // and stays off for the rest.
    for lit_len in [0usize, 1, 64, 256, 1024] {
        assert!(
            prefer_repeat_eligible(StrategyTag::Fast, lit_len),
            "Fast/{lit_len}"
        );
        assert!(
            prefer_repeat_eligible(StrategyTag::Dfast, lit_len),
            "Dfast/{lit_len}"
        );
        assert!(
            prefer_repeat_eligible(StrategyTag::Greedy, lit_len),
            "Greedy/{lit_len}"
        );
        assert!(
            !prefer_repeat_eligible(StrategyTag::Lazy, lit_len),
            "Lazy/{lit_len}"
        );
        assert!(
            !prefer_repeat_eligible(StrategyTag::Btlazy2, lit_len),
            "Btlazy2/{lit_len}"
        );
        assert!(
            !prefer_repeat_eligible(StrategyTag::BtOpt, lit_len),
            "BtOpt/{lit_len}"
        );
        assert!(
            !prefer_repeat_eligible(StrategyTag::BtUltra, lit_len),
            "BtUltra/{lit_len}"
        );
        assert!(
            !prefer_repeat_eligible(StrategyTag::BtUltra2, lit_len),
            "BtUltra2/{lit_len}"
        );
    }
    // Above the 1024-byte size threshold the gate stays off
    // for ALL strategies (upstream zstd `srcSize <= 1024` is the
    // closed upper bound).
    for lit_len in [1025usize, 2048, 16384] {
        assert!(!prefer_repeat_eligible(StrategyTag::Fast, lit_len));
        assert!(!prefer_repeat_eligible(StrategyTag::Dfast, lit_len));
        assert!(!prefer_repeat_eligible(StrategyTag::Greedy, lit_len));
        assert!(!prefer_repeat_eligible(StrategyTag::Btlazy2, lit_len));
    }
}

#[test]
fn decide_huff_reuse_prefer_repeat_forces_reuse_for_fast_band() {
    use super::{HuffChoice, compress_literals, decide_huff_reuse_like_encoder, huff0_encoder};
    use crate::bit_io::BitWriter;
    // Fixture chosen so size-comparison heuristic and the
    // preferRepeat short-circuit DISAGREE: `prev` is built
    // from a broad uniform sweep so it can encode any byte;
    // the literals payload is heavily skewed (240 zeros + 16
    // outliers) so a freshly-built `new_tbl` would compress
    // strictly better than `prev`. The size comparison picks the
    // new table; preferRepeat, applied before any table is built
    // (huf_compress.c:1389-1398), repeats the previous one for the fast
    // band at up to 1024 literals.
    let prev_training: Vec<u8> = (0..1024u32).map(|i| (i % 256) as u8).collect();
    let prev = huff0_encoder::HuffmanTable::build_from_data(&prev_training);
    let mut skewed_literals: Vec<u8> = Vec::with_capacity(256);
    skewed_literals.extend(core::iter::repeat_n(0u8, 240));
    skewed_literals.extend((0..16u8).map(|i| 200 + i));
    let mut new_tbl = huff0_encoder::HuffmanTable::build_from_data(&skewed_literals);
    let new_desc = new_tbl
        .writeable_table_description_size(&mut crate::fse::fse_encoder::FSETable::blank())
        .expect("non-empty table emits a description");

    // The decision reads its sizes off the histogram of the very literals it
    // is deciding for, so build one per fixture here as the encoder does.
    let counts_of = |bytes: &[u8]| -> [usize; 256] {
        let mut counts = [0usize; 256];
        for &b in bytes {
            counts[b as usize] += 1;
        }
        counts
    };
    let skewed_counts = counts_of(&skewed_literals);

    // Distinguishing precondition: the size comparison prefers the new table
    // (else the test isn't exercising the override).
    assert_eq!(
        decide_huff_reuse_like_encoder(
            &new_tbl,
            &mut None,
            super::previous_table_stream_bytes(Some(&prev), &skewed_counts),
            new_desc,
            &skewed_literals,
            &skewed_counts,
        ),
        HuffChoice::New,
        "fixture precondition: size-comparison must prefer new on skewed literals"
    );

    // Whether `compress_literals` built a table, and the section's type.
    let section = |literals: &[u8], strategy: StrategyTag| {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let built = compress_literals::<crate::encoding::fastpath::ScalarTier>(
            literals,
            Some(&prev),
            false,
            &mut writer,
            strategy,
            false,
            &mut huff0_encoder::WeightScratch::default(),
            false,
            super::VERIFY_REFUSALS,
        );
        writer.flush();
        (built.is_some(), out[0] & 0b11)
    };
    // Eligible fast band: preferRepeat repeats the previous table despite the
    // size comparison preferring new, and builds none. The uniform `prev`
    // codes these skewed literals at eight bits apiece, which does not save
    // `minGain`, so the repeated section goes out raw (type 0), as upstream's
    // `cLitSize >= srcSize - minGain` sends it.
    for strategy in [StrategyTag::Fast, StrategyTag::Dfast, StrategyTag::Greedy] {
        assert_eq!(
            section(&skewed_literals, strategy),
            (false, 0),
            "{strategy:?} <= 1024 must repeat despite size-comparison favouring new"
        );
    }
    // Outside the band the size comparison decides: a new table (type 2).
    assert_eq!(section(&skewed_literals, StrategyTag::Lazy), (true, 2));

    // Above the 1024-byte threshold the gate stays off even for the fast band,
    // which falls through to the size comparison.
    let mut big_skewed = skewed_literals.clone();
    big_skewed.extend(core::iter::repeat_n(0u8, 1024));
    assert!(
        big_skewed.len() > 1024,
        "fixture must exceed 1024 to disable preferRepeat"
    );
    assert_eq!(
        decide_huff_reuse_like_encoder(
            &new_tbl,
            &mut None,
            super::previous_table_stream_bytes(Some(&prev), &counts_of(&big_skewed)),
            new_desc,
            &big_skewed,
            &counts_of(&big_skewed),
        ),
        HuffChoice::New,
    );
    assert_eq!(section(&big_skewed, StrategyTag::Fast), (true, 2));

    // The new table's stream size is summed at most once: a comparison that
    // had to sum it leaves it for the caller, one handed a size reads that
    // size and no other, and a description that eats the section settles on
    // the previous table without it.
    let previous_stream = super::previous_table_stream_bytes(Some(&prev), &skewed_counts);
    let exact = new_tbl.estimate_compressed_size_from_counts(&skewed_counts);
    let mut summed = None;
    decide_huff_reuse_like_encoder(
        &new_tbl,
        &mut summed,
        previous_stream,
        new_desc,
        &skewed_literals,
        &skewed_counts,
    );
    assert_eq!(summed, Some(exact));
    let mut handed = Some(skewed_literals.len() * 2);
    assert_eq!(
        decide_huff_reuse_like_encoder(
            &new_tbl,
            &mut handed,
            previous_stream,
            new_desc,
            &skewed_literals,
            &skewed_counts,
        ),
        HuffChoice::Repeat(previous_stream.expect("the uniform table codes every byte")),
        "a new stream handed in at twice the section must lose to the previous table"
    );
    let mut untouched = None;
    assert_eq!(
        decide_huff_reuse_like_encoder(
            &new_tbl,
            &mut untouched,
            previous_stream,
            skewed_literals.len(),
            &skewed_literals,
            &skewed_counts,
        ),
        HuffChoice::Repeat(previous_stream.expect("the uniform table codes every byte")),
    );
    assert_eq!(untouched, None);
}

#[test]
fn estimator_literals_section_mirrors_emit_for_short_inputs() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size,
    };
    // For each strategy at boundary literal lengths around `min_lits`
    // and across the all-identical RLE pre-check (fires for any
    // non-empty all-identical input under every strategy/HUF state),
    // estimator's predicted size MUST equal the bytes the emitter
    // actually writes. Cases include: (a) fresh state with
    // `last_huff_table: None` covering the strategy-specific
    // `min_lits` band (8/16/32/64), (b) seeded HUF-reuse state at
    // the lowered floor of 6 — under the prior hardcoded `len >= 8`
    // gate 6/7-byte all-identical sections went raw, now they pass
    // `min_lits == 6` and the upstream zstd-parity HUF+`cLitSize==1` path
    // would route them to RLE; the pre-check shortcuts that path,
    // (c) sub-`min_lits` all-identical sections that take the
    // RLE pre-check regardless of strategy.
    type Inputs = &'static [(usize, bool)];
    let cases: &[(StrategyTag, bool, Inputs)] = &[
        // (strategy, seed_huff_reuse, [(len, all_identical)])
        (
            StrategyTag::Fast,
            false,
            &[
                (1, true), // sub-min_lits all-identical → RLE
                (5, true), // sub-min_lits all-identical → RLE
                (8, true),
                (8, false),
                (63, true),
                (63, false),
                (64, false),
            ],
        ),
        (
            StrategyTag::BtUltra2,
            false,
            &[(7, true), (7, false), (8, true), (8, false), (16, false)],
        ),
        (
            StrategyTag::BtOpt,
            false,
            &[(8, true), (31, true), (32, false)],
        ),
        // HUF reuse path: floor drops to 6. Under the prior
        // hardcoded `len >= 8` gate 6/7-byte sections went raw;
        // post-fix, all-identical 6/7-byte sections take the RLE
        // pre-check and stay byte-equivalent estimator-vs-emit
        // (upstream zstd parity would route them HUF→cLitSize==1→RLE).
        // Also exercise non-identical 6-byte raw fallback and
        // 16-byte HUF reuse path.
        (
            StrategyTag::Lazy,
            true,
            &[(6, true), (7, true), (6, false), (16, false)],
        ),
    ];

    for (strat, seed_huff, inputs) in cases {
        for (len, identical) in *inputs {
            let literals: Vec<u8> = if *identical {
                alloc::vec![0x5Au8; *len]
            } else {
                (0..*len as u8).collect()
            };
            // Seed both estimator and emit state with the same
            // synthetic HUF table when `seed_huff` is true so the
            // reuse path's `min_lits == 6` floor is exercised.
            // Counts from a varied byte sequence give a valid
            // (writeable) table that survives the `decide_huff_reuse`
            // decision when literals are large enough to consider it.
            let seed_table = if *seed_huff {
                let mut counts = [0usize; 256];
                for b in (0..=63u8).chain(64..=127u8) {
                    counts[b as usize] = 1;
                }
                Some(huff0_encoder::HuffmanTable::build_from_counts(&counts))
            } else {
                None
            };
            let mut est_state = CompressState::<EntropyOnlyMatcher> {
                matcher: EntropyOnlyMatcher,
                sequence_capture: None,
                copy_kernel: crate::encoding::fastpath::select_kernel(),
                last_huff_table: seed_table
                    .clone()
                    .map_or(LastHuffTable::Empty, LastHuffTable::Built),
                huf_repeat_valid: false,
                huff_weights: Default::default(),
                seen_content: Default::default(),
                fse_tables: FseTables::new(),
                block_scratch: CompressedBlockScratch::new(),
                workspace: Workspace::new(),
                offset_hist: [1, 4, 8],
                search_coded_offsets: false,
                strategy_tag: *strat,
                split_strategy: *strat,
                pre_split: None,
                huf_optimal_search: true,
                literal_compression_disabled: false,
                post_split_allowed: true,
            };
            let mut emit_state = CompressState::<EntropyOnlyMatcher> {
                matcher: EntropyOnlyMatcher,
                sequence_capture: None,
                copy_kernel: crate::encoding::fastpath::select_kernel(),
                last_huff_table: seed_table.map_or(LastHuffTable::Empty, LastHuffTable::Built),
                huf_repeat_valid: false,
                huff_weights: Default::default(),
                seen_content: Default::default(),
                fse_tables: FseTables::new(),
                block_scratch: CompressedBlockScratch::new(),
                workspace: Workspace::new(),
                offset_hist: [1, 4, 8],
                search_coded_offsets: false,
                strategy_tag: *strat,
                split_strategy: *strat,
                pre_split: None,
                huf_optimal_search: true,
                literal_compression_disabled: false,
                post_split_allowed: true,
            };
            let mut workspace = EstimatorWorkspace::default();
            let est = estimate_block_parts_size(&mut est_state, &literals, &[], &mut workspace);
            let mut emitted: Vec<u8> = Vec::new();
            crate::encoding::fastpath::with_encode_tier!(
                emit_state.copy_kernel,
                K => encode_block_parts::<_, K>(
                    &mut emit_state,
                    &literals,
                    &mut [],
                    &mut emitted,
                )
            );
            assert_eq!(
                est,
                emitted.len(),
                "estimator/emit parity broken: strategy={:?} seed_huff={} len={} identical={} est={} emit={}",
                strat,
                seed_huff,
                len,
                identical,
                est,
                emitted.len(),
            );
        }
    }
}

/// The fast, double-fast and greedy strategies prefer the previous Huffman
/// table on a section of at most 1 KiB (upstream `preferRepeat`): taken
/// unchecked when it is known valid, checked against the histogram when not,
/// and priced raw when the repeat does not save the minimum gain. The
/// estimator walks those branches in the emitter's order, so its price is the
/// size the emitter writes for each; with no table to repeat, a compressible
/// section builds a new one.
#[test]
fn the_preferred_repeat_costs_what_the_emitter_writes() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size,
    };
    // Every byte value present, so the table codes any section.
    let seed = {
        let mut counts = [1usize; 256];
        counts[b'a' as usize] = 200;
        counts[b'b' as usize] = 100;
        huff0_encoder::HuffmanTable::build_from_counts(&counts)
    };
    let skewed: Vec<u8> = (0..600u32)
        .map(|i| match i % 7 {
            0..=3 => b'a',
            4 | 5 => b'b',
            _ => b'c',
        })
        .collect();
    let flat: Vec<u8> = (0..=255u8).collect();
    for strat in [StrategyTag::Fast, StrategyTag::Dfast, StrategyTag::Greedy] {
        for (literals, seeded, valid) in [
            (&skewed, true, true),
            (&skewed, true, false),
            (&flat, true, true),
            (&skewed, false, false),
        ] {
            let make_state = || CompressState::<EntropyOnlyMatcher> {
                matcher: EntropyOnlyMatcher,
                sequence_capture: None,
                copy_kernel: crate::encoding::fastpath::select_kernel(),
                last_huff_table: if seeded {
                    LastHuffTable::Built(seed.clone())
                } else {
                    LastHuffTable::Empty
                },
                huf_repeat_valid: valid,
                huff_weights: Default::default(),
                seen_content: Default::default(),
                fse_tables: FseTables::new(),
                block_scratch: CompressedBlockScratch::new(),
                workspace: Workspace::new(),
                offset_hist: [1, 4, 8],
                search_coded_offsets: false,
                strategy_tag: strat,
                split_strategy: strat,
                pre_split: None,
                huf_optimal_search: true,
                literal_compression_disabled: false,
                post_split_allowed: true,
            };
            let mut est_state = make_state();
            let mut emit_state = make_state();
            let mut workspace = EstimatorWorkspace::default();
            let est = estimate_block_parts_size(&mut est_state, literals, &[], &mut workspace);
            let mut emitted: Vec<u8> = Vec::new();
            crate::encoding::fastpath::with_encode_tier!(
                emit_state.copy_kernel,
                K => encode_block_parts::<_, K>(
                    &mut emit_state,
                    literals,
                    &mut [],
                    &mut emitted,
                )
            );
            assert_eq!(
                est,
                emitted.len(),
                "{strat:?} seeded={seeded} valid={valid} len={}: the estimate is not what the \
                 emitter writes",
                literals.len(),
            );
        }
    }
}

/// A short section whose new table would take nearly all it saves goes out
/// raw (`hSize + 12 >= srcSize`), on the emitter's side and in the price the
/// estimator gives it.
#[test]
fn a_table_not_worth_its_description_costs_a_raw_section() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size,
    };
    // Skewed past the flat-histogram gate, too short to carry a description.
    let mut literals = alloc::vec![b'a'; 6];
    literals.extend(b'b'..=b'k');
    let make_state = || CompressState::<EntropyOnlyMatcher> {
        matcher: EntropyOnlyMatcher,
        sequence_capture: None,
        copy_kernel: crate::encoding::fastpath::select_kernel(),
        last_huff_table: LastHuffTable::Empty,
        huf_repeat_valid: false,
        huff_weights: Default::default(),
        seen_content: Default::default(),
        fse_tables: FseTables::new(),
        block_scratch: CompressedBlockScratch::new(),
        workspace: Workspace::new(),
        offset_hist: [1, 4, 8],
        search_coded_offsets: false,
        strategy_tag: StrategyTag::BtUltra2,
        split_strategy: StrategyTag::BtUltra2,
        pre_split: None,
        huf_optimal_search: true,
        literal_compression_disabled: false,
        post_split_allowed: true,
    };
    let mut est_state = make_state();
    let mut emit_state = make_state();
    let mut workspace = EstimatorWorkspace::default();
    let est = estimate_block_parts_size(&mut est_state, &literals, &[], &mut workspace);
    let mut emitted: Vec<u8> = Vec::new();
    crate::encoding::fastpath::with_encode_tier!(
        emit_state.copy_kernel,
        K => encode_block_parts::<_, K>(
            &mut emit_state,
            &literals,
            &mut [],
            &mut emitted,
        )
    );
    // Raw literals: a one-byte header, the bytes, one byte of no sequences.
    assert_eq!(
        emitted.len(),
        1 + literals.len() + 1,
        "the section is not raw"
    );
    assert_eq!(
        est,
        emitted.len(),
        "the estimate is not what the emitter writes"
    );
}

/// A literals section refused from its code lengths is one the built table
/// leaves raw. Across alphabets, lengths, distributions and strategies the
/// emitter and the estimator build the table anyway in this (debug) build and
/// assert the outcome, and their sizes agree. The refusal catches most of the
/// sections that end raw, and leaves alone the ones a table pays for.
#[test]
fn a_section_refused_from_its_code_lengths_is_one_the_table_leaves_raw() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size, min_literals_to_compress, new_table_cannot_pay,
        single_literal_stream,
    };
    let mut state = 0x1234_5678u32;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let (mut sections, mut raw, mut refused) = (0usize, 0usize, 0usize);
    for strategy in [
        StrategyTag::Fast,
        StrategyTag::Dfast,
        StrategyTag::Lazy,
        StrategyTag::BtOpt,
        StrategyTag::BtUltra2,
    ] {
        for alphabet in [2usize, 4, 10, 16, 40, 64, 95, 128, 200, 256] {
            for len in [64usize, 78, 100, 128, 200, 256, 500, 1023, 1024, 2000, 5000] {
                // Uniform, leaning to the low symbols, and leaning hard.
                for draws in 1..=3 {
                    let base = (next() as usize) % (257 - alphabet);
                    let literals: Vec<u8> = (0..len)
                        .map(|_| {
                            let symbol = (0..draws)
                                .map(|_| next() as usize % alphabet)
                                .min()
                                .unwrap();
                            (base + symbol) as u8
                        })
                        .collect();
                    let make_state = || CompressState::<EntropyOnlyMatcher> {
                        matcher: EntropyOnlyMatcher,
                        sequence_capture: None,
                        copy_kernel: crate::encoding::fastpath::select_kernel(),
                        last_huff_table: LastHuffTable::Empty,
                        huf_repeat_valid: false,
                        huff_weights: Default::default(),
                        seen_content: Default::default(),
                        fse_tables: FseTables::new(),
                        block_scratch: CompressedBlockScratch::new(),
                        workspace: Workspace::new(),
                        offset_hist: [1, 4, 8],
                        search_coded_offsets: false,
                        strategy_tag: strategy,
                        split_strategy: strategy,
                        pre_split: None,
                        huf_optimal_search: false,
                        literal_compression_disabled: false,
                        post_split_allowed: true,
                    };
                    let mut est_state = make_state();
                    let mut workspace = EstimatorWorkspace::default();
                    let est =
                        estimate_block_parts_size(&mut est_state, &literals, &[], &mut workspace);
                    let mut emit_state = make_state();
                    let mut emitted: Vec<u8> = Vec::new();
                    crate::encoding::fastpath::with_encode_tier!(
                        emit_state.copy_kernel,
                        K => encode_block_parts::<_, K>(
                            &mut emit_state,
                            &literals,
                            &mut [],
                            &mut emitted,
                        )
                    );
                    assert_eq!(
                        est,
                        emitted.len(),
                        "{strategy:?}, {alphabet} symbols, {len} bytes, {draws} draws"
                    );
                    sections += 1;
                    // A raw section costs more than its bytes; a coded one less.
                    let is_raw = emitted.len() > len;
                    // Only a section long enough and past the flat-histogram
                    // gate reaches the tree at all.
                    let mut counts = [0usize; 256];
                    let (max_symbol, largest) =
                        crate::histogram::count_bytes(&literals, &mut counts);
                    let reaches_tree = len >= min_literals_to_compress(strategy, false)
                        && largest > (len >> 7) + 4
                        && largest < len;
                    raw += usize::from(is_raw && reaches_tree);
                    // The refusal as the emitter asks it of this section, put
                    // to the same build here: nothing shared with another
                    // test's sections.
                    let mut was_refused = false;
                    if reaches_tree {
                        let mut scratch = huff0_encoder::WeightScratch::default();
                        huff0_encoder::HuffmanTable::build_from_counts_gated_unless(
                            &counts[..=max_symbol],
                            len,
                            false,
                            &mut scratch,
                            |shape| {
                                was_refused = new_table_cannot_pay(
                                    shape,
                                    len,
                                    strategy,
                                    single_literal_stream(len, false),
                                );
                                false
                            },
                        );
                    }
                    refused += usize::from(was_refused);
                    assert!(
                        !was_refused || is_raw,
                        "{strategy:?}, {alphabet} symbols, {len} bytes: refused, yet coded"
                    );
                }
            }
        }
    }
    assert!(
        refused * 2 > raw && sections > 4 * raw,
        "{refused} refused of {raw} raw among {sections} sections"
    );
}

/// A refused section written raw without its table is, byte for byte and at
/// the same price, the section the built table falls back to; a section whose
/// table pays is coded either way. The first mode is the one a release build
/// runs, the second the one a debug build checks it with.
#[test]
fn a_refusal_writes_the_bytes_the_built_table_falls_back_to() {
    use super::{BitWriter, HuffOutcome, compress_literals, estimate_literals_section_bytes};
    let mut state = 0x9E37_79B9u32;
    let mut draw = move |alphabet: u32| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (b' ' as u32 + state % alphabet) as u8
    };
    // 78 bytes of the 95 printable characters: nearly every symbol once.
    let wide: Vec<u8> = (0..78).map(|_| draw(95)).collect();
    // 128 bytes of 16 symbols: half a byte each under a table.
    let narrow: Vec<u8> = (0..128).map(|_| draw(16)).collect();
    // Outside the band that repeats a previous table before building one, so
    // a previous table reaches the refusal and the size comparison.
    let strategy = StrategyTag::Lazy;
    // A previous table with no code for these literals, and one that codes
    // every byte at eight bits: the first leaves the refusal standing, the
    // second withdraws it and loses the size comparison to a table that pays.
    let foreign = huff0_encoder::HuffmanTable::build_from_data(&[200, 200, 201, 202, 203, 203]);
    let every_byte: Vec<u8> = (0..1024u32).map(|i| (i % 256) as u8).collect();
    let every_byte = huff0_encoder::HuffmanTable::build_from_data(&every_byte);
    let cases = [(&wide, true), (&narrow, false)]
        .into_iter()
        .flat_map(|section| [None, Some(&foreign), Some(&every_byte)].map(|prev| (section, prev)));
    for ((literals, ends_raw), previous) in cases {
        let emitted = |verify_refusals: bool| {
            let mut out = Vec::new();
            let mut writer = BitWriter::from(&mut out);
            let mut scratch = huff0_encoder::WeightScratch::default();
            let table = crate::encoding::fastpath::with_encode_tier!(
                crate::encoding::fastpath::select_kernel(),
                K => compress_literals::<K>(
                    literals,
                    previous,
                    false,
                    &mut writer,
                    strategy,
                    false,
                    &mut scratch,
                    false,
                    verify_refusals,
                )
            );
            writer.flush();
            (out, table.is_some())
        };
        let priced = |verify_refusals: bool| {
            let mut counts = [0usize; 256];
            let mut scratch = huff0_encoder::WeightScratch::default();
            let (bytes, outcome) = estimate_literals_section_bytes(
                literals,
                previous,
                false,
                &mut counts,
                strategy,
                false,
                false,
                &mut scratch,
                false,
                verify_refusals,
            );
            (bytes, matches!(outcome, HuffOutcome::New(_)))
        };
        // Only a table with a code for every symbol present is one to repeat.
        assert_eq!(
            super::previous_table_stream_bytes(previous, &{
                let mut counts = [0usize; 256];
                crate::histogram::count_bytes(literals, &mut counts);
                counts
            })
            .is_some(),
            previous.is_some_and(|table| core::ptr::eq(table, &every_byte)),
        );
        // The section is one the code lengths refuse, or one they leave to
        // its table: otherwise the two modes below would not differ.
        let mut counts = [0usize; 256];
        let (max_symbol, _) = crate::histogram::count_bytes(literals, &mut counts);
        let mut refused = false;
        huff0_encoder::HuffmanTable::build_from_counts_gated_unless(
            &counts[..=max_symbol],
            literals.len(),
            false,
            &mut huff0_encoder::WeightScratch::default(),
            |shape| {
                refused = super::new_table_cannot_pay(shape, literals.len(), strategy, true);
                false
            },
        );
        assert_eq!(refused, ends_raw, "{} bytes", literals.len());
        let (taken, taken_table) = emitted(false);
        let (verified, verified_table) = emitted(true);
        assert_eq!(taken, verified, "{} bytes", literals.len());
        assert_eq!(taken_table, verified_table, "{} bytes", literals.len());
        assert_eq!(taken_table, !ends_raw, "{} bytes", literals.len());
        assert_eq!(taken.len() > literals.len(), ends_raw);
        assert_eq!(priced(false), priced(true), "{} bytes", literals.len());
        assert_eq!(priced(false), (taken.len(), !ends_raw));
    }
}

#[test]
fn a_section_with_flat_ends_costs_what_the_emitter_writes_for_it() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size,
    };
    // The shape the end-sample shortcut exists for, and the one where the
    // estimator and the emitter can disagree: both ends look random, the
    // interior is heavily biased. A histogram of the whole section says
    // "compresses well"; the two 4 KiB end samples say "flat". The emitter
    // trusts the samples and writes a raw section, so the estimator has to
    // reach the same decision at the same point in the branch order. If it
    // prices this as Huffman-compressed instead, the splitter picks a
    // partition on a price nothing can produce.
    //
    // Sized past the shortcut's own floor (it declines to sample sections
    // smaller than ratio x sample), with each end cycling all 256 values so
    // the largest per-end count is far under the flatness bound.
    let mut literals: Vec<u8> = (0..4096u32).map(|i| (i % 256) as u8).collect();
    literals.extend(core::iter::repeat_n(0u8, 40_000));
    literals.extend((0..4096u32).map(|i| (i % 256) as u8));

    let make_state = || CompressState::<EntropyOnlyMatcher> {
        matcher: EntropyOnlyMatcher,
        sequence_capture: None,
        copy_kernel: crate::encoding::fastpath::select_kernel(),
        last_huff_table: LastHuffTable::Empty,
        huf_repeat_valid: false,
        huff_weights: Default::default(),
        seen_content: Default::default(),
        fse_tables: FseTables::new(),
        block_scratch: CompressedBlockScratch::new(),
        workspace: Workspace::new(),
        offset_hist: [1, 4, 8],
        search_coded_offsets: false,
        strategy_tag: StrategyTag::Lazy,
        split_strategy: StrategyTag::Lazy,
        pre_split: None,
        huf_optimal_search: true,
        literal_compression_disabled: false,
        post_split_allowed: true,
    };
    let mut est_state = make_state();
    let mut emit_state = make_state();

    let mut workspace = EstimatorWorkspace::default();
    let est = estimate_block_parts_size(&mut est_state, &literals, &[], &mut workspace);
    let mut emitted: Vec<u8> = Vec::new();
    crate::encoding::fastpath::with_encode_tier!(
        emit_state.copy_kernel,
        K => encode_block_parts::<_, K>(
            &mut emit_state,
            &literals,
            &mut [],
            &mut emitted,
        )
    );

    assert_eq!(
        est,
        emitted.len(),
        "estimator priced a flat-ended section at {est} bytes, emitter wrote {}",
        emitted.len(),
    );
    // Pin that this really is the raw outcome, not parity reached by both
    // sides compressing: a shortcut that stopped firing on both would keep
    // the equality above while losing what the test is about.
    assert!(
        emitted.len() >= literals.len(),
        "expected a raw literals section, got {} bytes for {} literals",
        emitted.len(),
        literals.len(),
    );
    // The shortcut clears any carried table on both sides.
    assert!(!est_state.last_huff_table.is_some());
    assert!(!emit_state.last_huff_table.is_some());
}

#[test]
fn encode_match_len_uses_correct_upper_range_base() {
    assert_eq!(encode_match_len(65539), (52, 0, 16));
    assert_eq!(encode_match_len(65540), (52, 1, 16));
    assert_eq!(encode_match_len(131074), (52, 65535, 16));
}

/// The literal, sequence and code buffers live in the context's workspace, which
/// survives every frame, so it is retained allocation a context reports through
/// `ZSTD_sizeof_CCtx`. A caller budgeting memory sees whatever this sum leaves
/// out.
#[test]
fn retained_heap_size_counts_the_block_buffers() {
    let mut state = CompressState {
        matcher: super::EntropyOnlyMatcher,
        sequence_capture: None,
        copy_kernel: crate::encoding::fastpath::select_kernel(),
        last_huff_table: LastHuffTable::Empty,
        huf_repeat_valid: false,
        huff_weights: Default::default(),
        seen_content: Default::default(),
        fse_tables: FseTables::new(),
        block_scratch: super::CompressedBlockScratch::new(),
        workspace: Workspace::new(),
        offset_hist: [1, 4, 8],
        search_coded_offsets: false,
        strategy_tag: StrategyTag::Fast,
        split_strategy: StrategyTag::Fast,
        pre_split: None,
        huf_optimal_search: true,
        literal_compression_disabled: false,
        post_split_allowed: true,
    };
    let before = state.retained_scratch_heap_size();
    let block = 64 * 1024;
    state.reset_for_frame(
        crate::encoding::CompressionLevel::Fastest,
        block,
        crate::encoding::workspace::IngestPlan::Stream,
    );
    state.finish_layout(block);
    let after = state.retained_scratch_heap_size();
    let needed =
        super::CompressedBlockScratch::workspace_bytes(block, state.workspace.sequence_floor());
    assert!(
        after - before >= needed,
        "laying out {needed} bytes of block buffers grew the reported retained size by only {} bytes",
        after - before,
    );
}

/// The splitter's workspace survives the block that created it, so its count
/// tables are retained allocation the context must report.
#[test]
fn retained_heap_size_counts_the_estimator_workspace() {
    let mut scratch = super::CompressedBlockScratch::new();
    let before = scratch.retained_heap_size();
    scratch.estimator_workspace = Some(Default::default());
    let tables =
        core::mem::size_of::<[usize; 256]>() + 3 * core::mem::size_of::<SequenceHistogram>();
    assert!(
        scratch.retained_heap_size() - before >= tables,
        "the estimator's {tables} bytes of count tables went unreported",
    );
}

/// A block written raw is not confirmed: the tables the next block repeats stay
/// those it started from, and a Huffman table it built is kept as a buffer
/// rather than becoming the carried table.
#[test]
fn discarded_block_keeps_the_entry_tables() {
    let mut state = CompressState {
        matcher: super::EntropyOnlyMatcher,
        sequence_capture: None,
        copy_kernel: crate::encoding::fastpath::select_kernel(),
        last_huff_table: LastHuffTable::Built(huff0_encoder::HuffmanTable::build_from_data(
            b"aaaabbc",
        )),
        huf_repeat_valid: false,
        huff_weights: Default::default(),
        seen_content: Default::default(),
        fse_tables: FseTables::new(),
        block_scratch: super::CompressedBlockScratch::new(),
        workspace: Workspace::new(),
        offset_hist: [1, 4, 8],
        search_coded_offsets: false,
        strategy_tag: StrategyTag::Fast,
        split_strategy: StrategyTag::Fast,
        pre_split: None,
        huf_optimal_search: true,
        literal_compression_disabled: false,
        post_split_allowed: true,
    };
    let entry_fse = [(); 3].map(|()| SharedFseTable::new(FSETable::blank()));
    state.fse_tables.ll_previous = Some(PreviousFseTable::Custom(entry_fse[0].clone()));
    state.fse_tables.ml_previous = Some(PreviousFseTable::Custom(entry_fse[1].clone()));
    state.fse_tables.of_previous = Some(PreviousFseTable::Custom(entry_fse[2].clone()));
    let entry_codes = state.last_huff_table.get().unwrap().packed_codes().to_vec();
    let built = huff0_encoder::HuffmanTable::build_from_data(b"xyzzzzzzzzzz");
    let built_codes = built.packed_codes().to_vec();
    assert_ne!(entry_codes, built_codes);
    let built_heap = built.heap_size();
    let weights_before = state.huff_weights.heap_size();
    super::discard_block_tables(
        &mut state,
        super::BlockTables {
            fse: [
                LastUsedTable::Default,
                LastUsedTable::Rle(3),
                LastUsedTable::Default,
            ],
            huff: super::HuffOutcome::New(built),
        },
    );
    assert_eq!(
        state.last_huff_table.get().unwrap().packed_codes()[..],
        entry_codes
    );
    assert!(
        state.huff_weights.heap_size() >= weights_before + built_heap,
        "the discarded block's table was dropped rather than kept for the next build",
    );
    let previous = [
        &state.fse_tables.ll_previous,
        &state.fse_tables.ml_previous,
        &state.fse_tables.of_previous,
    ];
    for (slot, entry) in previous.into_iter().zip(&entry_fse) {
        assert!(
            matches!(slot, Some(PreviousFseTable::Custom(t)) if SharedFseTable::ptr_eq(t, entry)),
            "a discarded block replaced the FSE table the next block repeats",
        );
    }
}

/// The Fast band codes offsets as the sequences are collected. The codes and
/// the final history must be what the fast derivation gives over the raw
/// offsets in order, including the explicit offset that equals `rep[0]`
/// (coded as offBase 1) and the litLength-0 match of `rep[1]` (offBase 1,
/// rotating); without coding, the raw offsets are kept and the history is left
/// alone.
#[test]
fn collected_fast_band_sequences_carry_the_fast_derivation() {
    use super::{Sequence, encode_offset_with_history_fast, record_sequence};
    let reported = [
        (5usize, 100usize, 9usize),
        (3, 100, 6),
        (0, 4, 7),
        (2, 4, 5),
        (0, 100, 8),
        (7, 250, 4),
        (1, 1, 4),
    ];
    let mut expected_hist = [1u32, 4, 8];
    let expected: Vec<u32> = reported
        .iter()
        .map(|&(ll, off, _)| {
            encode_offset_with_history_fast(off as u32, ll as u32, &mut expected_hist)
        })
        .collect();
    assert!(expected.contains(&1) && expected.iter().any(|&code| code > 3));

    for coded in [true, false] {
        let mut ws = Workspace::new();
        ws.begin_layout(
            region_bytes::<RawSequence>(reported.len()),
            |bytes, _| bytes,
            crate::encoding::workspace::IngestPlan::Stream,
        );
        ws.open(0, usize::MAX);
        let mut sequences: RegionVec<RawSequence> = ws.buffer(reported.len());
        let mut tail = 0usize;
        let mut hist = [1u32, 4, 8];
        for &(literal_len, offset, match_len) in &reported {
            let seq = Sequence::Triple {
                literal_len,
                offset,
                match_len,
            };
            record_sequence(seq, &mut tail, &mut sequences, coded, &mut hist);
        }
        let trailing = Sequence::Literals { len: 11 };
        record_sequence(trailing, &mut tail, &mut sequences, coded, &mut hist);
        assert_eq!(tail, 11);
        let off_bases: Vec<u32> = sequences.iter().map(|seq| seq.off_base).collect();
        if coded {
            assert_eq!(off_bases, expected);
            assert_eq!(hist, expected_hist);
        } else {
            let raw: Vec<u32> = reported.iter().map(|&(_, off, _)| off as u32).collect();
            assert_eq!(off_bases, raw);
            assert_eq!(hist, [1, 4, 8]);
        }
        let lengths: Vec<(u32, u32)> = sequences.iter().map(|seq| (seq.ll, seq.ml)).collect();
        let reported_lengths: Vec<(u32, u32)> = reported
            .iter()
            .map(|&(ll, _, ml)| (ll as u32, ml as u32))
            .collect();
        assert_eq!(lengths, reported_lengths);
    }
}

/// The estimator prices a block the splitter is thinking about; the emitter
/// writes the one it chose. They walk the sequences by different routes: the
/// emitter derives each offset code, packs it with the extra-bit widths and
/// runs the FSE writer, while the estimator counts from a scratch history and
/// prices the streams from a per-symbol cost model. The parity tests above use
/// empty sequence arrays; this one carries sequences through both.
///
/// The two agree EXACTLY on the literals section, whose Huffman code lengths
/// are known per symbol. They cannot on the sequences section, and are not
/// meant to: the FSE cost model prices a symbol at its average width from the
/// normalised probability (upstream does the same in `ZSTD_fseBitCost`), where
/// the writer pays what the state trajectory actually costs. What must hold is
/// that the two stay within that model's rounding of each other, and that they
/// walked the same sequences — a wrong offset code on either side moves the
/// histogram, the table choice and the price by far more than rounding.
#[test]
fn estimator_and_emitter_agree_on_a_block_with_sequences() {
    use super::{
        CompressedBlockScratch, EntropyOnlyMatcher, EstimatorWorkspace, encode_block_parts,
        estimate_block_parts_size,
    };
    // Enough sequences for the section to carry real FSE tables rather than
    // the degenerate single-symbol shapes, with repeats among the offsets so
    // the repeat-offset codes are exercised beside the explicit ones.
    let literals: Vec<u8> = (0..512u32).map(|i| (i % 251) as u8).collect();
    let sequences: Vec<RawSequence> = (0..64u32)
        .map(|i| RawSequence {
            ll: i % 8,
            ml: 4 + i % 13,
            off_base: 1 + (i % 5) * 7,
        })
        .collect();

    // Not the Fast band: it never post-splits, so it is never estimated, and
    // its sequences reach the emitter already coded.
    // Greedy is the one cheap strategy whose sequences reach the estimator
    // uncoded; it chooses its tables without pricing them.
    for strat in [
        StrategyTag::Greedy,
        StrategyTag::Lazy,
        StrategyTag::BtUltra2,
    ] {
        let make_state = || CompressState::<EntropyOnlyMatcher> {
            matcher: EntropyOnlyMatcher,
            sequence_capture: None,
            copy_kernel: crate::encoding::fastpath::select_kernel(),
            last_huff_table: LastHuffTable::Empty,
            huf_repeat_valid: false,
            huff_weights: Default::default(),
            seen_content: Default::default(),
            fse_tables: FseTables::new(),
            block_scratch: CompressedBlockScratch::new(),
            workspace: Workspace::new(),
            offset_hist: [1, 4, 8],
            search_coded_offsets: false,
            strategy_tag: strat,
            split_strategy: strat,
            pre_split: None,
            huf_optimal_search: true,
            literal_compression_disabled: false,
            post_split_allowed: true,
        };
        let mut est_state = make_state();
        let mut emit_state = make_state();

        let mut workspace = EstimatorWorkspace::default();
        let est = estimate_block_parts_size(&mut est_state, &literals, &sequences, &mut workspace);

        let mut emitted: Vec<u8> = Vec::new();
        let mut to_emit = sequences.clone();
        crate::encoding::fastpath::with_encode_tier!(
            emit_state.copy_kernel,
            K => encode_block_parts::<_, K>(
                &mut emit_state,
                &literals,
                &mut to_emit,
                &mut emitted,
            )
        );

        // Both sides must have advanced the repeat-offset history the same
        // way. This is the assertion that catches a wrong offset code: the
        // byte counts could coincide, the histories cannot.
        assert_eq!(
            est_state.offset_hist, emit_state.offset_hist,
            "estimator and emitter disagree on the repeat-offset history at {strat:?}",
        );
        // The block really did carry a sequence section — otherwise the rest
        // of this test would be passing on the literals path alone.
        assert!(emitted.len() > literals.len() / 2);
        // One byte per sixteen sequences plus four, against a model that
        // rounds each symbol's width down from a 256-scale log table. The
        // measured divergence for this fixture is two bytes on every strategy;
        // the bound leaves room for the rounding to accumulate without letting
        // a real divergence through, which moves the price by tens of bytes.
        let allowed = 4 + sequences.len() / 16;
        let diff = est.abs_diff(emitted.len());
        assert!(
            diff <= allowed,
            "estimator priced {est} bytes against {} emitted for {} sequences at {strat:?}: \
             off by {diff}, more than the {allowed} the cost model can round away",
            emitted.len(),
            sequences.len(),
        );
    }
}

#[test]
fn raw_partition_fallback_restores_repeat_offset_history() {
    let mut state = CompressState {
        matcher: super::EntropyOnlyMatcher,
        sequence_capture: None,
        copy_kernel: crate::encoding::fastpath::select_kernel(),
        last_huff_table: LastHuffTable::Empty,
        huf_repeat_valid: false,
        huff_weights: Default::default(),
        seen_content: Default::default(),
        fse_tables: FseTables::new(),
        block_scratch: super::CompressedBlockScratch::new(),
        workspace: Workspace::new(),
        offset_hist: [10, 20, 30],
        search_coded_offsets: false,
        // A post-split strategy, the only kind whose partitions reach this
        // emitter, so the offset is coded here and moves the history (offset 20
        // at litLength 0 is `rep[1]`, which rotates) before the raw fallback
        // has to put it back.
        strategy_tag: crate::encoding::strategy::StrategyTag::BtUltra2,
        split_strategy: crate::encoding::strategy::StrategyTag::BtUltra2,
        pre_split: None,
        huf_optimal_search: true,
        literal_compression_disabled: false,
        post_split_allowed: true,
    };
    let source = [0xA5; 8];
    let mut sequences = [RawSequence {
        ll: 0,
        ml: 5,
        off_base: 20,
    }];
    let mut output = Vec::new();
    let mut compressed_scratch = Vec::new();

    let mut emit_buffers = super::SingleSequenceEmitBuffers {
        output: &mut output,
        compressed: &mut compressed_scratch,
    };
    let emitted_raw = crate::encoding::fastpath::with_encode_tier!(
        state.copy_kernel,
        K => emit_single_sequence_block::<_, K>(
            &mut state,
            true,
            source.len(),
            &[],
            &mut sequences,
            &mut emit_buffers,
        )
    );
    if emitted_raw {
        output.extend_from_slice(&source);
    }

    assert_eq!(
        state.offset_hist,
        [10, 20, 30],
        "raw post-split fallback must not advance decoder repeat-offset history"
    );
    assert_eq!(
        (output[0] >> 1) & 0b11,
        0,
        "fixture should force the partition to fall back to a Raw block"
    );
}

/// A block that goes predefined or RLE must park the custom table it replaces,
/// not drop it.
///
/// Distributions move between custom and predefined from block to block, and
/// dropping the handle on the way out means the next custom block builds into a
/// freshly allocated table. That is the per-block allocation the two-buffer
/// design removes, coming back through the one transition that does not go
/// through the swap.
#[test]
fn a_predefined_or_rle_block_parks_the_custom_table_it_replaces() {
    use crate::encoding::frame_compressor::SharedFseTable;
    use crate::fse::fse_encoder::FSETable;

    for decision in [LastUsedTable::Default, LastUsedTable::Rle(7)] {
        let mut previous = Some(PreviousFseTable::Custom(SharedFseTable::new(
            FSETable::blank(),
        )));
        let mut next = None;
        super::commit_last_used_table(&mut previous, &mut next, decision);
        assert!(
            next.is_some(),
            "{decision:?}: the displaced custom table is the next block's buffer",
        );
    }
}

/// A frame start replaces the previous slots, and the table that was there is
/// the next frame's buffer — dropping it costs a reused compressor an
/// allocation per axis on every frame that builds a custom table.
#[test]
fn a_frame_start_keeps_the_last_frames_table_as_a_buffer() {
    use crate::encoding::frame_compressor::SharedFseTable;
    use crate::fse::fse_encoder::FSETable;

    let mut fse_tables = FseTables::new();
    fse_tables.ll_previous = Some(PreviousFseTable::Custom(SharedFseTable::new(
        FSETable::blank(),
    )));
    // Shared with the dictionary entropy cache: parking it would hand the axis
    // a buffer it cannot build into.
    let shared = SharedFseTable::new(FSETable::blank());
    let _cache_holds_it = shared.clone();
    fse_tables.ml_previous = Some(PreviousFseTable::Custom(shared));

    fse_tables.park_previous_before_frame();

    assert!(
        fse_tables.ll_next.is_some(),
        "the frame's own table is what the next one builds into",
    );
    assert!(
        fse_tables.ml_next.is_none(),
        "a table the dictionary cache still holds is not a free buffer",
    );
}

#[test]
fn remember_last_used_tables_keeps_predefined_and_repeat_modes() {
    let mut fse_tables = FseTables::new();

    remember_last_used_tables(
        &mut fse_tables,
        [
            LastUsedTable::Default,
            LastUsedTable::Default,
            LastUsedTable::Default,
        ],
    );

    assert!(tables_match(
        previous_table(fse_tables.ll_previous.as_ref(), fse_tables.ll_default_ref()).unwrap(),
        fse_tables.ll_default_ref()
    ));
    assert!(tables_match(
        previous_table(fse_tables.ml_previous.as_ref(), fse_tables.ml_default_ref()).unwrap(),
        fse_tables.ml_default_ref()
    ));
    assert!(tables_match(
        previous_table(fse_tables.of_previous.as_ref(), fse_tables.of_default_ref()).unwrap(),
        fse_tables.of_default_ref()
    ));

    let sample_codes = [0u8, 1u8];
    // Lazy is a non-fast-band strategy, so this exercises the cost-based
    // repeat decision (not the fast-band shortcut).
    let strat = crate::encoding::strategy::StrategyTag::Lazy;
    // Slots for a table these calls are expected NOT to build; the assertions
    // below are that every axis repeats instead.
    let mut ll_slot = None;
    let mut ml_slot = None;
    let mut of_slot = None;
    let ll_repeat = choose_table(
        fse_tables.ll_previous.as_ref(),
        fse_tables.ll_default_ref(),
        sample_codes.iter().copied(),
        9,
        strat,
        &mut ll_slot,
    );
    let ml_repeat = choose_table(
        fse_tables.ml_previous.as_ref(),
        fse_tables.ml_default_ref(),
        sample_codes.iter().copied(),
        9,
        strat,
        &mut ml_slot,
    );
    let of_repeat = choose_table(
        fse_tables.of_previous.as_ref(),
        fse_tables.of_default_ref(),
        sample_codes.iter().copied(),
        8,
        strat,
        &mut of_slot,
    );

    // The predefined table repeated costs exactly what writing it again does,
    // and upstream breaks that tie for the predefined table: after a
    // predefined block its repeat mode is `none`, so repeating is not even an
    // option (zstd_compress_sequences.c:201, :219).
    assert!(matches!(ll_repeat, FseTableMode::Predefined(_)));
    assert!(matches!(ml_repeat, FseTableMode::Predefined(_)));
    assert!(matches!(of_repeat, FseTableMode::Predefined(_)));
}

/// Fast-band strategies (fast/dfast/greedy) repeat a VALID previous FSE table,
/// a dictionary's that covers its stream, without building a new one, even on
/// a fresh distribution where the cost-based path could pick a new table
/// (upstream zstd `ZSTD_selectEncodingType`, zstd_compress_sequences.c:187).
/// A table a block built is only `FSE_repeat_check`, which this band never
/// repeats.
#[test]
fn fast_band_strategies_prefer_repeat_fse_table() {
    use crate::encoding::frame_compressor::SharedFseTable;
    use crate::encoding::strategy::StrategyTag;
    let prev = || build_table_from_symbol_counts(&[8, 1], 9, false);
    let fse_tables = FseTables::new();
    // Distribution over symbols {0,1}, both covered by the previous table.
    let mut counts: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
    counts[0] = 4;
    counts[1] = 6;
    let total = 10;

    let dictionary_table = prev();
    // SAFETY: the table outlives every slot made from it, all in this test.
    let lent = unsafe { DictTable::new(&dictionary_table) };
    for (previous, repeats) in [
        (PreviousFseTable::Dictionary(lent, Some(1)), true),
        (PreviousFseTable::Dictionary(lent, None), false),
        (PreviousFseTable::Custom(SharedFseTable::new(prev())), false),
    ] {
        // Every fast-band arm, so an enum-arm regression in the implementation
        // branch is caught.
        for strategy in [StrategyTag::Fast, StrategyTag::Dfast, StrategyTag::Greedy] {
            // A slot the reuse path must leave alone.
            let mut slot = None;
            let mode = super::choose_table_from_counts(
                Some(&previous),
                fse_tables.ll_default_ref(),
                &mut counts,
                total,
                1, // highest non-zero code in {0,1}
                9,
                strategy,
                None,
                &mut slot,
            );
            assert_eq!(
                matches!(mode, FseTableMode::RepeatLast(_)),
                repeats,
                "fast-band {strategy:?} repeats exactly a valid previous table",
            );
        }
    }
}

/// A dictionary's table with no state for a code below the highest one a
/// block uses is repeated only when the block leaves that code unused: the
/// coverage read finds the gap, and the block is priced against the table to
/// see whether it steps into it.
#[test]
fn a_dictionary_table_with_a_gap_repeats_only_for_a_block_that_avoids_it() {
    use crate::encoding::strategy::StrategyTag;
    // States for codes 0 and 2, none for code 1.
    // Covered through code 0, the last before the gap.
    let table = build_table_from_symbol_counts(&[8, 0, 1], 9, false);
    // SAFETY: the table outlives the slot, both in this test.
    let previous = PreviousFseTable::Dictionary(unsafe { DictTable::new(&table) }, Some(0));
    let fse_tables = FseTables::new();
    for (code_one, repeats) in [(0usize, true), (3, false)] {
        let mut counts: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
        counts[0] = 4;
        counts[1] = code_one as u32;
        counts[2] = 6;
        let total = 10 + code_one;
        let mut slot = None;
        let mode = super::choose_table_from_counts(
            Some(&previous),
            fse_tables.ll_default_ref(),
            &mut counts,
            total,
            2,
            9,
            StrategyTag::Dfast,
            None,
            &mut slot,
        );
        assert_eq!(
            matches!(mode, FseTableMode::RepeatLast(_)),
            repeats,
            "{code_one} sequences on the code the table has no state for",
        );
    }
}

#[test]
fn remember_last_used_tables_reuses_existing_custom_slot_for_repeat() {
    let mut fse_tables = FseTables::new();
    let custom = build_table_from_symbol_counts(&[1, 1], 5, false);
    fse_tables.ll_previous = Some(PreviousFseTable::Custom(
        crate::encoding::frame_compressor::SharedFseTable::new(custom),
    ));

    let before = core::ptr::from_ref(
        previous_table(fse_tables.ll_previous.as_ref(), fse_tables.ll_default_ref()).unwrap(),
    );

    remember_last_used_tables(
        &mut fse_tables,
        [
            LastUsedTable::Keep,
            LastUsedTable::Default,
            LastUsedTable::Default,
        ],
    );

    let after = core::ptr::from_ref(
        previous_table(fse_tables.ll_previous.as_ref(), fse_tables.ll_default_ref()).unwrap(),
    );

    assert_eq!(before, after);
    assert!(matches!(
        fse_tables.ll_previous.as_ref(),
        Some(PreviousFseTable::Custom(_))
    ));
}

#[test]
fn choose_table_handles_single_symbol_distribution() {
    let fse_tables = FseTables::new();
    let mut slot = None;
    let mode = choose_table(
        None,
        fse_tables.ll_default_ref(),
        core::iter::repeat_n(0u8, 32),
        9,
        crate::encoding::strategy::StrategyTag::Lazy,
        &mut slot,
    );
    assert!(matches!(mode, FseTableMode::Rle(0)));
}

/// The range-match form both length coders had before they became table
/// lookups, kept as an oracle. It spells out every code's baseline and width
/// explicitly, so it is the readable statement of the format and an
/// independent check that the tables and the extra-bit masking agree with it.
fn literal_length_ranges(len: u32) -> (u8, u32, usize) {
    match len {
        0..=15 => (len as u8, 0, 0),
        16..=17 => (16, len - 16, 1),
        18..=19 => (17, len - 18, 1),
        20..=21 => (18, len - 20, 1),
        22..=23 => (19, len - 22, 1),
        24..=27 => (20, len - 24, 2),
        28..=31 => (21, len - 28, 2),
        32..=39 => (22, len - 32, 3),
        40..=47 => (23, len - 40, 3),
        48..=63 => (24, len - 48, 4),
        64..=127 => (25, len - 64, 6),
        128..=255 => (26, len - 128, 7),
        256..=511 => (27, len - 256, 8),
        512..=1023 => (28, len - 512, 9),
        1024..=2047 => (29, len - 1024, 10),
        2048..=4095 => (30, len - 2048, 11),
        4096..=8191 => (31, len - 4096, 12),
        8192..=16383 => (32, len - 8192, 13),
        16384..=32767 => (33, len - 16384, 14),
        32768..=65535 => (34, len - 32768, 15),
        65536..=131071 => (35, len - 65536, 16),
        131072.. => unreachable!(),
    }
}

fn match_len_ranges(len: u32) -> (u8, u32, usize) {
    match len {
        0..=2 => unreachable!(),
        3..=34 => (len as u8 - 3, 0, 0),
        35..=36 => (32, len - 35, 1),
        37..=38 => (33, len - 37, 1),
        39..=40 => (34, len - 39, 1),
        41..=42 => (35, len - 41, 1),
        43..=46 => (36, len - 43, 2),
        47..=50 => (37, len - 47, 2),
        51..=58 => (38, len - 51, 3),
        59..=66 => (39, len - 59, 3),
        67..=82 => (40, len - 67, 4),
        83..=98 => (41, len - 83, 4),
        99..=130 => (42, len - 99, 5),
        131..=258 => (43, len - 131, 7),
        259..=514 => (44, len - 259, 8),
        515..=1026 => (45, len - 515, 9),
        1027..=2050 => (46, len - 1027, 10),
        2051..=4098 => (47, len - 2051, 11),
        4099..=8194 => (48, len - 4099, 12),
        8195..=16386 => (49, len - 8195, 13),
        16387..=32770 => (50, len - 16387, 14),
        32771..=65538 => (51, len - 32771, 15),
        65539..=131074 => (52, len - 65539, 16),
        131075.. => unreachable!(),
    }
}

#[test]
fn literal_length_coding_agrees_with_the_ranges_over_every_length() {
    for len in 0..131_072u32 {
        assert_eq!(
            encode_literal_length(len),
            literal_length_ranges(len),
            "literal length {len}",
        );
    }
}

#[test]
fn match_length_coding_agrees_with_the_ranges_over_every_length() {
    for len in 3..131_075u32 {
        assert_eq!(
            encode_match_len(len),
            match_len_ranges(len),
            "match length {len}"
        );
    }
}

/// A literals buffer holding `capacity` bytes, laid out the way a frame lays
/// out its own.
fn literals_buffer(capacity: usize) -> (Workspace, RegionVec<u8>) {
    let mut ws = Workspace::new();
    ws.begin_layout(
        region_bytes::<u8>(capacity),
        |bytes, _| bytes,
        crate::encoding::workspace::IngestPlan::Stream,
    );
    ws.open(0, usize::MAX);
    let literals: RegionVec<u8> = ws.buffer(capacity);
    (ws, literals)
}

/// A block smaller than its literals buffer can hold stops the encoder rather
/// than write past it: the gather writes through a raw pointer.
#[test]
#[should_panic(expected = "workspace buffer sized below what the frame put in it")]
fn literals_past_the_buffer_stop_instead_of_overflowing() {
    let (_ws, mut literals) = literals_buffer(4);
    super::literal_runs::gather_literals::<crate::encoding::fastpath::ScalarTier>(
        &[0xA5; 8],
        &[],
        8,
        &mut literals,
    );
}

/// Sequences that describe more than the block are refused before any byte is
/// read past it. A matcher is a public extension point, so its report is not
/// trusted with an out-of-bounds read.
#[test]
#[should_panic(expected = "sequences reach past the block they describe")]
fn sequences_past_the_block_are_refused() {
    let (_ws, mut literals) = literals_buffer(64);
    let sequences = [RawSequence {
        ll: 4,
        ml: 60,
        off_base: 1,
    }];
    super::literal_runs::gather_literals::<crate::encoding::fastpath::ScalarTier>(
        &[0x5A; 32],
        &sequences,
        0,
        &mut literals,
    );
}

/// A trailing literal count past the block is refused before any copy, however
/// large: a custom matcher reports it unchecked, and near `usize::MAX` the
/// chunked copy's room test would wrap and let a copy of that length through.
#[test]
#[should_panic(expected = "sequences reach past the block they describe")]
fn a_tail_past_the_block_is_refused_before_the_copy() {
    let (_ws, mut literals) = literals_buffer(64);
    super::literal_runs::gather_literals::<crate::encoding::fastpath::ScalarTier>(
        &[0x5A; 64],
        &[],
        usize::MAX - 16,
        &mut literals,
    );
}

/// Every literal-gather tier this CPU can run, not only the one it selects, so
/// a narrower tier's path is exercised on a wider machine.
fn runnable_fastpath_kernels() -> Vec<crate::encoding::fastpath::FastpathKernel> {
    use crate::encoding::fastpath::FastpathKernel;
    #[allow(unused_mut)]
    let mut kernels = alloc::vec![FastpathKernel::Scalar];
    #[cfg(all(
        feature = "std",
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-sse"
    ))]
    if std::is_x86_feature_detected!("sse2") {
        kernels.push(FastpathKernel::Sse2);
        if std::is_x86_feature_detected!("sse4.2") {
            kernels.push(FastpathKernel::Sse42);
        }
    }
    #[cfg(all(
        feature = "std",
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-avx2"
    ))]
    if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("bmi2") {
        kernels.push(FastpathKernel::Avx2Bmi2);
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        feature = "kernel-neon"
    ))]
    kernels.push(FastpathKernel::Neon);
    #[cfg(all(
        target_arch = "wasm32",
        target_feature = "simd128",
        feature = "kernel-simd128"
    ))]
    kernels.push(FastpathKernel::Simd128);
    kernels
}

/// The gather reproduces the literal runs exactly, under every tier this CPU
/// can run, across run lengths that cross every kernel's
/// size classes (the small copy, the vector kernel and its overlapping tail,
/// and the `memcpy` hand-off).
#[test]
fn gathered_literals_are_the_runs_in_order() {
    let lengths = [
        0usize, 1, 7, 8, 9, 16, 17, 31, 32, 33, 47, 64, 65, 127, 128, 129, 800, 2047, 2048, 3000,
    ];
    let block_len: usize = lengths.iter().map(|&ll| ll + 5).sum::<usize>() + 13;
    let block: Vec<u8> = (0..block_len as u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    let sequences: Vec<RawSequence> = lengths
        .iter()
        .map(|&ll| RawSequence {
            ll: ll as u32,
            ml: 5,
            off_base: 1,
        })
        .collect();
    let mut expected = Vec::new();
    let mut pos = 0;
    for &ll in &lengths {
        expected.extend_from_slice(&block[pos..pos + ll]);
        pos += ll + 5;
    }
    expected.extend_from_slice(&block[pos..]);
    for kernel in runnable_fastpath_kernels() {
        let (_ws, mut literals) = literals_buffer(block_len);
        crate::encoding::fastpath::with_encode_tier!(
            kernel,
            K => super::literal_runs::gather_literals::<K>(&block, &sequences, 13, &mut literals)
        );
        assert_eq!(&literals[..], &expected[..], "{kernel:?}");
    }
}

/// A raw literals section written straight from the runs is byte for byte the
/// one `raw_literals` writes from the gathered runs, under every tier: across
/// every header width, including the counts that take a narrower header than
/// the block's length reserved room for, so the runs are moved down over it
/// (fewer than 32 literals in a long block, 32..4095 in a block past 4 KiB).
#[test]
fn raw_literals_from_runs_are_the_section_of_the_gathered_runs() {
    use crate::bit_io::BitWriter;
    // (block length, literal run lengths, tail)
    let cases: [(usize, &[usize], usize); 8] = [
        (10, &[], 10),
        (40, &[3], 0),
        (40, &[31], 1),
        (5000, &[0, 7], 3),
        (5000, &[31], 0),
        (5000, &[100, 900], 31),
        (5000, &[4095], 0),
        (9000, &[4000, 96], 1),
    ];
    for (block_len, runs, tail) in cases {
        let block: Vec<u8> = (0..block_len as u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        // The match lengths take up whatever the runs and the tail leave.
        let literal_total: usize = runs.iter().sum::<usize>() + tail;
        let match_total = block_len - literal_total;
        let sequences: Vec<RawSequence> = runs
            .iter()
            .enumerate()
            .map(|(i, &ll)| RawSequence {
                ll: ll as u32,
                ml: if i + 1 == runs.len() {
                    (match_total - (runs.len() - 1) * 4) as u32
                } else {
                    4
                },
                off_base: 1,
            })
            .collect();
        for kernel in runnable_fastpath_kernels() {
            let (_ws, mut literals) = literals_buffer(block_len);
            crate::encoding::fastpath::with_encode_tier!(
                kernel,
                K => super::literal_runs::gather_literals::<K>(&block, &sequences, tail, &mut literals)
            );
            let mut expected = alloc::vec![0xEE; 3];
            let mut writer = BitWriter::from(&mut expected);
            super::raw_literals(&literals, &mut writer);
            writer.flush();
            let mut written = alloc::vec![0xEE; 3];
            crate::encoding::fastpath::with_encode_tier!(
                kernel,
                K => super::write_raw_literals_from_runs::<K>(&block, &sequences, tail, &mut written)
            );
            assert_eq!(
                written, expected,
                "{kernel:?}, a {block_len}-byte block with {literal_total} literals"
            );
        }
    }
}

/// Every tier this CPU can run writes the same block, byte for byte, as the
/// scalar tier: the tiers differ in the instructions of the Huffman burst and
/// the sequence-section loop (BMI2 against base shifts), never in their output.
/// The block carries a Huffman-coded literals section and thousands of
/// sequences, so both loops run on every tier.
#[test]
fn every_tier_writes_the_block_the_scalar_tier_writes() {
    use super::{CompressedBlockScratch, EntropyOnlyMatcher, encode_block_parts};
    // Skewed literals, so the section is Huffman-coded rather than raw.
    let literals: Vec<u8> = (0..24_000u32)
        .map(|i| b"eeeettaoinshrdlucmfwyp"[(i.wrapping_mul(2654435761) >> 27) as usize % 22])
        .collect();
    // Lengths and offsets across their extra-bit ranges, so the field widths
    // the loop shifts by vary from one sequence to the next.
    let mut sequences: Vec<RawSequence> = (0..4_000u32)
        .map(|i| {
            let mix = i.wrapping_mul(0x9E37_79B9);
            RawSequence {
                ll: (mix >> 7) % 70,
                ml: 3 + (mix >> 13) % 300,
                off_base: 1 + (mix >> 3) % 100_000,
            }
        })
        .collect();
    // Wide extras for both conditional flushes of the loop: 16 + 16 + 24 =
    // 56 extra bits takes the one before the extras (31 or more) alone, and
    // 16 + 16 + 30 = 62 takes the one before the offset (more than 56) too.
    for (k, seq) in sequences.iter_mut().step_by(97).enumerate() {
        // The first values with 16 extra bits: literal length 65536 and match
        // length 65539 (`ml` counts the 3 the match-length code leaves out).
        seq.ll = 65_536 + k as u32;
        seq.ml = 65_539 + k as u32;
        seq.off_base = if k % 2 == 0 {
            (1u32 << 24) + k as u32
        } else {
            (1u32 << 30) + k as u32
        };
    }
    let encode = |kernel| {
        let mut state = CompressState::<EntropyOnlyMatcher> {
            matcher: EntropyOnlyMatcher,
            sequence_capture: None,
            copy_kernel: kernel,
            last_huff_table: LastHuffTable::Empty,
            huf_repeat_valid: false,
            huff_weights: Default::default(),
            seen_content: Default::default(),
            fse_tables: FseTables::new(),
            block_scratch: CompressedBlockScratch::new(),
            workspace: Workspace::new(),
            offset_hist: [1, 4, 8],
            search_coded_offsets: false,
            strategy_tag: StrategyTag::Lazy,
            split_strategy: StrategyTag::Lazy,
            pre_split: None,
            huf_optimal_search: true,
            literal_compression_disabled: false,
            post_split_allowed: true,
        };
        let mut emitted = Vec::new();
        let mut to_emit = sequences.clone();
        crate::encoding::fastpath::with_encode_tier!(
            kernel,
            K => encode_block_parts::<_, K>(
                &mut state,
                &literals,
                &mut to_emit,
                &mut emitted,
            )
        );
        emitted
    };
    let scalar = encode(crate::encoding::fastpath::FastpathKernel::Scalar);
    // The literals section is Huffman-coded (Literals_Block_Type 2 in the low
    // two bits of its first byte, RFC 8878 3.1.1.3.1.1), so the burst ran.
    assert_eq!(scalar[0] & 0b11, 2, "literals section is not Huffman-coded");
    for kernel in runnable_fastpath_kernels() {
        assert_eq!(encode(kernel), scalar, "{kernel:?}");
    }
}

#[test]
fn choose_table_without_previous_does_not_unwrap_none() {
    let only_zero_one_table = build_table_from_symbol_counts(&[1, 1], 5, false);
    let mut slot = None;
    let mode = choose_table(
        None,
        &only_zero_one_table,
        [1u8, 2].into_iter().cycle().take(32),
        5,
        crate::encoding::strategy::StrategyTag::Lazy,
        &mut slot,
    );
    assert!(matches!(mode, FseTableMode::Encoded(_)));
}

/// An encoded table with no state for a counted code cannot price the section
/// by its transitions, so the section is priced by the counts' entropy plus
/// the table header, not as free.
#[test]
fn an_encoded_table_missing_a_counted_code_is_priced_by_entropy() {
    use super::{SEQUENCE_CODE_SLOTS, entropy_cost, fse_section_bits_for_mode};
    let table = build_table_from_symbol_counts(&[1, 1], 5, false);
    let mut counts = [0u32; SEQUENCE_CODE_SLOTS];
    counts[0] = 3;
    counts[2] = 5;
    let bits = fse_section_bits_for_mode(&FseTableMode::Encoded(&table), &counts, &table);
    assert_eq!(bits, entropy_cost(&counts, 2, 8) + table.acc_log() as usize);
    assert!(bits > table.acc_log() as usize);
}

/// A block stays compressed only when it saves upstream's `minGain`
/// (`ZSTD_entropyCompressSeqStore`, zstd_compress.c:2967), whose margin depends
/// on the strategy, and a block under seven bytes is never compressed
/// (`ZSTD_buildSeqStore`). Keeping any saving at all kept blocks upstream
/// writes raw, and their tables then seeded the blocks after them.
#[test]
fn a_block_is_kept_compressed_only_when_it_saves_min_gain() {
    use crate::encoding::strategy::StrategyTag;
    // Below btultra: (1000 >> 6) + 2 = 17.
    assert!(super::keeps_compressed_block(982, 1000, StrategyTag::Lazy));
    assert!(!super::keeps_compressed_block(983, 1000, StrategyTag::Lazy));
    // btultra2: (1000 >> 8) + 2 = 5.
    assert!(super::keeps_compressed_block(
        994,
        1000,
        StrategyTag::BtUltra2
    ));
    assert!(!super::keeps_compressed_block(
        995,
        1000,
        StrategyTag::BtUltra2
    ));
    assert!(!super::keeps_compressed_block(0, 6, StrategyTag::Fast));
}

/// Only a valid previous literal table (a dictionary's, coding every byte)
/// lowers the literal floor to 6 and codes up to 1023 literals in one stream
/// (zstd_compress_literals.c:123, :171); a table a block built does neither.
#[test]
fn only_a_valid_table_lowers_the_literal_floor_and_takes_one_stream() {
    use crate::encoding::strategy::StrategyTag;
    assert_eq!(super::min_literals_to_compress(StrategyTag::Fast, true), 6);
    assert_eq!(
        super::min_literals_to_compress(StrategyTag::Fast, false),
        64
    );
    assert_eq!(
        super::min_literals_to_compress(StrategyTag::BtUltra2, false),
        8
    );
    assert!(super::single_literal_stream(255, false));
    assert!(!super::single_literal_stream(256, false));
    assert!(super::single_literal_stream(1023, true));
    assert!(!super::single_literal_stream(1024, true));
}

/// The sequence count is written in the form RFC 8878 3.1.1.3.1 gives its
/// range: one byte below 128, two with the first byte at most 254 below
/// 0x7F00, and 0xFF then the excess over 0x7F00 little-endian above. A count
/// of 0x7F00..=0x7FFF written in two bytes led with 0xFF, which reads as the
/// three-byte form, and the three-byte form was written high byte first.
#[test]
fn sequence_count_header_takes_the_form_of_its_range() {
    let header = |count: usize| {
        let mut out = Vec::new();
        let mut writer = super::BitWriter::from(&mut out);
        super::encode_seqnum(count, &mut writer);
        writer.flush();
        out
    };
    assert_eq!(header(127), [127]);
    assert_eq!(header(128), [0x80, 0x80]);
    assert_eq!(header(0x7EFF), [0xFE, 0xFF]);
    assert_eq!(header(0x7F00), [0xFF, 0x00, 0x00]);
    assert_eq!(header(0x7FFF), [0xFF, 0xFF, 0x00]);
    assert_eq!(header(0x8001), [0xFF, 0x01, 0x01]);
    assert_eq!(header(0xFFFF + 0x7F00), [0xFF, 0xFF, 0xFF]);
}

/// Each length's code and extra-bit width ride in the spare high bits of the
/// length: they must read back whole, and the lengths, whose low bits the
/// writer emits, must stay as they were, at the widest values a 128 KiB block
/// allows. The offset code is the high bit of the offset value.
#[test]
fn sequence_codes_ride_in_their_lengths_without_touching_them() {
    let ll = (1u32 << super::LL_CODE_SHIFT) - 1;
    let ml = 1u32 << 17;
    for (ll_code, ll_bits, ml_code, ml_bits) in [
        (0, 0, 0, 0),
        (63, 31, 63, 31),
        (35, 16, 52, 16),
        (1, 0, 0, 1),
    ] {
        let mut seq = RawSequence {
            ll,
            ml,
            off_base: u32::MAX,
        };
        seq.set_codes(
            u32::from(ll_code) | (ll_bits as u32) << 8,
            u32::from(ml_code) | (ml_bits as u32) << 8,
        );
        assert_eq!(
            (seq.ll_code(), seq.ll_bits(), seq.ml_code(), seq.ml_bits()),
            (ll_code, ll_bits, ml_code, ml_bits)
        );
        assert_eq!(seq.ll & ((1 << super::LL_CODE_SHIFT) - 1), ll);
        assert_eq!(seq.ml & ((1 << super::ML_CODE_SHIFT) - 1), ml);
        assert_eq!(seq.of_code(), 31);
    }
    let one = RawSequence {
        ll: 0,
        ml: 3,
        off_base: 1,
    };
    assert_eq!(one.of_code(), 0);
}

/// The sequence-code histograms are exact on both sides of the length where
/// counting switches from one set of tables to two: each count and each
/// stream's highest code agree with a plain count of the codes written. A
/// slip in either path (a sequence counted twice, one dropped, the second set
/// not summed in) shows as a count off by one somewhere.
#[test]
fn sequence_code_counts_are_exact_in_either_counting_path() {
    use super::{SequenceCodeCounts, fill_and_count};
    // Lengths and offsets that spread the codes over each alphabet, with runs
    // of the same code back to back, which is what the second set exists for.
    let make = |len: usize| -> Vec<RawSequence> {
        (0..len as u32)
            .map(|i| RawSequence {
                ll: i.wrapping_mul(7919) % 70_000 / (1 + i % 5),
                ml: 3 + i.wrapping_mul(104_729) % 65_000 / (1 + i % 7),
                off_base: 1 + i.wrapping_mul(15_485_863) % 1_000_000 / (1 + i % 3),
            })
            .collect()
    };
    for len in [0, 1, 17, 1_499, 1_500, 1_501, 3_001] {
        let mut sequences = make(len);
        let mut ll: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
        let mut ml: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
        let mut of: SequenceHistogram = [0; SEQUENCE_CODE_SLOTS];
        let mut hist = [1, 4, 8];
        let maxima = fill_and_count::<false, false>(
            &mut sequences,
            &mut hist,
            SequenceCodeCounts {
                ll: &mut ll,
                ml: &mut ml,
                of: &mut of,
            },
        );
        let mut want: [SequenceHistogram; 3] = [[0; SEQUENCE_CODE_SLOTS]; 3];
        let mut want_max = (0usize, 0usize, 0usize);
        for seq in &sequences {
            let (l, m, o) = (
                seq.ll_code() as usize,
                seq.ml_code() as usize,
                seq.of_code() as usize,
            );
            want[0][l] += 1;
            want[1][m] += 1;
            want[2][o] += 1;
            want_max = (want_max.0.max(l), want_max.1.max(m), want_max.2.max(o));
        }
        assert_eq!([ll, ml, of], want, "{len} sequences");
        assert_eq!(maxima, want_max, "{len} sequences");
    }
}

/// A dictionary's offset table is valid for the frame's first block only: the
/// offsets later blocks reach can outgrow the codes it was checked for
/// (zstd_compress.c:4444). Its literal- and match-length tables stay valid.
#[test]
fn a_dictionary_offset_table_is_valid_for_the_first_block_only() {
    let table = build_table_from_symbol_counts(&[1, 1], 5, false);
    // SAFETY: the table outlives the slots, all in this test.
    let lent = unsafe { DictTable::new(&table) };
    let mut tables = FseTables::new();
    tables.ll_previous = Some(PreviousFseTable::Dictionary(lent, Some(1)));
    tables.of_previous = Some(PreviousFseTable::Dictionary(lent, Some(1)));
    tables.end_block();
    assert!(
        tables
            .ll_previous
            .as_ref()
            .is_some_and(|previous| previous.covered_through().is_some())
    );
    assert!(
        tables
            .of_previous
            .as_ref()
            .is_some_and(|previous| previous.covered_through().is_none())
    );
}

/// A compressor whose matcher can cross threads can cross them too: lending a
/// dictionary's tables by address must not take `Send` or `Sync` away from
/// `FrameCompressor` or `CompressionContext`. Compiling is the assertion. Only
/// where the shared handles are `Arc`: with `Rc` neither type crosses threads.
#[cfg(target_has_atomic = "ptr")]
#[test]
fn a_compressor_with_a_thread_safe_matcher_stays_send_and_sync() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<super::EntropyOnlyMatcher>();
    send_and_sync::<
        crate::encoding::FrameCompressor<&'static [u8], Vec<u8>, super::EntropyOnlyMatcher>,
    >();
    send_and_sync::<crate::encoding::CompressionContext<super::EntropyOnlyMatcher>>();
}
