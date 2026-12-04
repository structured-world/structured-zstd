use super::*;

/// The height limiter can fail to restore a full canonical code on a
/// degenerate distribution, and the weight builder then falls back to the
/// distributed construction. That fallback is a correctness net, not dead
/// code: without it the caller gets a weight sum that is not a power of two
/// and the table builder rejects it. Fibonacci counts are the standard
/// worst case for Huffman depth, so they are what drives the limiter past
/// what it can repair.
///
/// The sequence stops where a real literals section does. Depth costs counts
/// exponentially, so running Fibonacci out to 40 symbols describes a section of
/// hundreds of megabytes, which nothing can hand this function; it also pushes
/// the limiter's cost shift past what a 32-bit `usize` holds, so the test would
/// be failing on an input the encoder cannot see. Twenty-four terms keep the
/// total inside one 128 KiB section and still bury the natural code depth well
/// under the tightest table log.
#[test]
fn a_degenerate_distribution_still_yields_usable_weights() {
    const SYMBOLS: usize = 24;
    let mut counts = [0usize; 256];
    let (mut a, mut b) = (1usize, 1usize);
    for count in counts.iter_mut().take(SYMBOLS) {
        *count = a;
        (a, b) = (b, a + b);
    }
    debug_assert!(
        counts.iter().sum::<usize>() <= 128 * 1024,
        "fixture must stay within one literals section",
    );

    // Across the whole legal table-log range, including the tight end where
    // the natural code is far deeper than the limit allows.
    for max_nb_bits in 5..=11usize {
        let weights = build_limited_weights(&counts[..SYMBOLS], max_nb_bits);
        assert_eq!(
            weights.len(),
            SYMBOLS,
            "weights must cover every symbol slot"
        );
        let sum: usize = weights
            .iter()
            .filter(|w| **w > 0)
            .map(|w| 1usize << (w - 1))
            .sum();
        assert!(
            sum.is_power_of_two(),
            "weight sum {sum} is not a power of two at max_nb_bits={max_nb_bits}; \
             the table builder rejects this",
        );
    }
}

/// A parked table contributes its HEAP bytes and nothing else. The table
/// object itself lives inline in the scratch, so counting its size would
/// report storage that was never allocated — and the figure reaches callers
/// through the C API's context-size query, which they budget against.
#[test]
fn parking_a_table_adds_only_its_heap_bytes() {
    let mut scratch = WeightScratch::default();
    let empty = scratch.heap_size();

    let table = HuffmanTable::build_from_weights(&[2, 2, 2, 1, 1]);
    let table_heap = table.heap_size();
    scratch.recycle(table);

    assert_eq!(
        scratch.heap_size() - empty,
        table_heap,
        "the parked table's own storage is inline in the scratch, not on the heap",
    );
}

/// The weight description a table caches is held for as long as the table is,
/// and a parked table is held across blocks and frames — so it is retained
/// memory and has to appear in the figure a caller budgets against.
#[cfg(feature = "std")]
#[test]
fn the_cached_weight_description_counts_as_retained() {
    // The full-alphabet fixture, which is the shape whose description is
    // actually encodable: a description is only built when the weights are
    // neither all equal nor all distinct.
    let mut sample = Vec::new();
    for symbol in 0u8..=255 {
        sample.extend(core::iter::repeat_n(symbol, usize::from(symbol) + 1));
    }
    let mut table = HuffmanTable::build_from_data(&sample);
    let before = table.heap_size();

    let cached_len = table
        .writeable_table_description_size(&mut fse_encoder::FSETable::blank())
        .expect("the full-alphabet fixture caches an encoded description")
        - 1;

    // At least, not exactly: the accounting reports the buffer's capacity,
    // which the description's length is a lower bound on.
    assert!(
        table.heap_size() - before >= cached_len,
        "the description is a live allocation once built, not a transient: \
         the reported total grew by {} for a {cached_len}-byte description",
        table.heap_size() - before,
    );
}

#[test]
fn huffman() {
    let table = HuffmanTable::build_from_weights(&[2, 2, 2, 1, 1]);
    assert_eq!(table.code_list(), [(1, 2), (2, 2), (3, 2), (0, 3), (1, 3)]);

    let table = HuffmanTable::build_from_weights(&[4, 3, 2, 0, 1, 1]);
    assert_eq!(
        table.code_list(),
        [(1, 1), (1, 2), (1, 3), (0, 0), (0, 4), (1, 4)]
    );
}

/// The packed table is the only form of the codes the table keeps, so every
/// code must read back as the value and length it was packed from, the empty
/// code included, for every length a table can hold.
#[test]
fn every_packed_code_reads_back_as_its_value_and_length() {
    assert_eq!(unpack_code(0), (0, 0));
    for nb_bits in 1..=12u8 {
        for value in [0u32, 1, (1 << nb_bits) - 1, (1 << nb_bits) >> 1] {
            let packed = crate::huff0::huf_cstream::pack_huf_celt(value, nb_bits);
            assert_eq!(
                unpack_code(packed),
                (value, nb_bits),
                "{value} in {nb_bits} bits"
            );
        }
    }
}

// Regression: the non-search literal-table path (fast / negative levels,
// `build_from_counts_gated(use_search=false)`) builds
// `build_from_weights(build_limited_weights(counts, 11))` with NO power-of-two
// guard, so any `counts` whose height-limited weights break the canonical
// `Σ 2^(weight-1)` invariant panics in `build_from_weights`. Height limiting
// must ALWAYS restore that invariant (full Kraft sum). Fuzz to prove it does.
#[test]
fn build_limited_weights_always_power_of_two() {
    // A real-shaped literal histogram: 100 symbols with small, skewed counts
    // (a ~60:1 spread), exactly what a single block produces. Its natural
    // Huffman depth exceeds the 11-bit limit, and the broken limiter left the
    // code under-full here, projecting to non-power-of-two weights that
    // panicked the table builder on the non-search literal path.
    const TRIGGER: &[usize] = &[
        53, 53, 45, 13, 21, 31, 36, 16, 59, 25, 27, 19, 50, 56, 49, 34, 38, 49, 24, 50, 61, 30, 54,
        6, 62, 50, 34, 61, 15, 37, 34, 61, 26, 49, 21, 59, 30, 31, 17, 14, 51, 14, 60, 30, 34, 1,
        49, 25, 58, 1, 41, 19, 49, 34, 42, 2, 55, 11, 17, 40, 34, 25, 13, 26, 56, 19, 19, 61, 2, 2,
        45, 24, 53, 10, 31, 46, 61, 49, 38, 10, 14, 28, 26, 19, 20, 42, 18, 34, 44, 55, 1, 0, 37,
        41, 1, 33, 1, 25, 46, 52,
    ];
    assert!(
        huffman_weight_sum_is_power_of_two(&build_limited_weights(TRIGGER, 11)),
        "height limiter left a non-power-of-two weight sum on a real-shaped histogram"
    );
    let _ = HuffmanTable::build_from_counts_gated(TRIGGER, false);

    // A modest randomized sweep keeps ongoing breadth in the default suite
    // without dominating its wall-clock; the deep 300k sweep is the separate
    // `#[ignore]` stress test below.
    fuzz_limited_weights_power_of_two(4_000);
}

/// Deep randomized sweep over the height limiter. Excluded from the debug
/// run; CI runs it in the release-profile job (`--run-ignored only`).
#[test]
#[ignore = "stress: 300k-case height-limiter fuzz, run in release with --run-ignored only"]
fn build_limited_weights_power_of_two_stress() {
    fuzz_limited_weights_power_of_two(300_000);
}

/// Drive `iterations` randomized histograms through the height limiter,
/// asserting every one yields a power-of-two Kraft sum (and builds without
/// panicking on the non-search literal path).
fn fuzz_limited_weights_power_of_two(iterations: usize) {
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..iterations {
        let n = 2 + (next() % 255) as usize;
        let skew = (next() % 6) as u32;
        let mut counts = alloc::vec![0usize; n];
        // Counts are byte-frequency histograms of a single block, so each is
        // bounded by the max block size; keep the fuzz within that envelope.
        const MAX_COUNT: usize = 128 * 1024;
        match skew {
            // Fibonacci-like + geometric distributions force a natural Huffman
            // depth well past 11 (a Fibonacci ladder hits ~26 distinct values
            // under MAX_COUNT), so the height limiter actually runs (and its
            // Kraft-sum restoration is exercised) instead of a shallow tree.
            4 => {
                let (mut a, mut b) = (1usize, 1usize);
                for c in counts.iter_mut() {
                    *c = a;
                    let nb = (a + b).min(MAX_COUNT);
                    a = b;
                    b = nb;
                }
            }
            5 => {
                let mut v = MAX_COUNT;
                for c in counts.iter_mut() {
                    *c = v.max(1);
                    v = (v * (2 + (next() % 2) as usize)) / 3;
                }
            }
            _ => {
                for c in counts.iter_mut() {
                    *c = match skew {
                        0 => (next() % 64) as usize,
                        1 => (next() % 4) as usize,
                        2 => (next() % 4096) as usize,
                        _ => 1 + (next() % 3) as usize,
                    };
                }
            }
        }
        if counts.iter().filter(|&&c| c > 0).count() < 2 {
            continue;
        }
        let weights = build_limited_weights(&counts, 11);
        assert!(
            huffman_weight_sum_is_power_of_two(&weights),
            "build_limited_weights broke the power-of-two invariant: counts={counts:?} weights={weights:?}"
        );
        let _ = HuffmanTable::build_from_counts_gated(&counts, false);
    }
}

/// Degenerate alphabets take the height limiter's `leaves.len() <= 1`
/// early-out: a single non-zero symbol maps to a one-bit code (power-of-two
/// weight sum), and an all-zero histogram finds no leaf and stays all-zero. A
/// real block always has at least one literal, so the all-zero input never
/// reaches production; it is asserted only for the actual early-out behavior
/// (all-zero weights), not the power-of-two invariant a zero-symbol code cannot
/// satisfy. A two-symbol alphabet is the smallest input that runs the full
/// build past the early-out.
#[test]
fn build_limited_weights_handles_degenerate_alphabets() {
    // Single non-zero symbol: the lone leaf gets weight 1, every other slot 0.
    let mut single = alloc::vec![0usize; 8];
    single[3] = 1000;
    let w = build_limited_weights(&single, 11);
    assert!(
        huffman_weight_sum_is_power_of_two(&w),
        "single-symbol weights broke the power-of-two invariant: {w:?}"
    );
    assert_eq!(w[3], 1, "the only symbol should map to a one-bit code");
    assert!(
        w.iter().enumerate().all(|(i, &x)| i == 3 || x == 0),
        "no symbol other than the single non-zero one may carry a weight: {w:?}"
    );

    // Two symbols: the smallest alphabet that runs the full build path
    // (leaves.len() > 1) rather than the degenerate early-out.
    let mut pair = alloc::vec![0usize; 8];
    pair[1] = 600;
    pair[5] = 400;
    let w2 = build_limited_weights(&pair, 11);
    assert!(
        huffman_weight_sum_is_power_of_two(&w2),
        "two-symbol weights broke the power-of-two invariant: {w2:?}"
    );

    // All-zero histogram: the early-out finds no leaf and leaves every weight
    // at zero. This never occurs for a real block (always >= 1 literal), so the
    // power-of-two invariant (which a zero-symbol code cannot meet) is not
    // claimed; assert only the actual degenerate output.
    let empty = build_limited_weights(&alloc::vec![0usize; 8], 11);
    assert!(
        empty.iter().all(|&w| w == 0),
        "all-zero histogram must yield all-zero weights: {empty:?}"
    );
}

#[test]
fn weights() {
    // assert_eq!(distribute_weights(5).as_slice(), &[1, 1, 2, 3, 4]);
    for amount in 2..=256 {
        let mut weights = distribute_weights(amount);
        assert_eq!(weights.len(), amount);
        let sum = weights
            .iter()
            .copied()
            .map(|weight| 1 << weight)
            .sum::<usize>();
        assert!(sum.is_power_of_two());

        for num_bit_limit in (amount.ilog2() as usize + 1)..=11 {
            redistribute_weights(&mut weights, num_bit_limit);
            let sum = weights
                .iter()
                .copied()
                .map(|weight| 1 << weight)
                .sum::<usize>();
            assert!(sum.is_power_of_two());
            assert!(
                sum.ilog2() <= 11,
                "Max bits too big: sum: {} {weights:?}",
                sum
            );

            let codes = HuffmanTable::build_from_weights(&weights).code_list();
            for (code, num_bits) in codes.iter().copied() {
                for (code2, num_bits2) in codes.iter().copied() {
                    if num_bits == 0 || num_bits2 == 0 || (code, num_bits) == (code2, num_bits2) {
                        continue;
                    }
                    if num_bits <= num_bits2 {
                        let code2_shifted = code2 >> (num_bits2 - num_bits);
                        assert_ne!(
                            code, code2_shifted,
                            "{code:b},{num_bits:} is prefix of {code2:b},{num_bits2:}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn counts() {
    let counts = &[3, 0, 4, 1, 5];
    let table = HuffmanTable::build_from_counts(counts).code_list();

    assert_eq!(table[1].1, 0);
    assert!(table[3].1 >= table[0].1);
    assert!(table[0].1 >= table[2].1);
    assert!(table[2].1 >= table[4].1);

    let counts = &[3, 0, 4, 0, 7, 2, 2, 2, 0, 2, 2, 1, 5];
    let table = HuffmanTable::build_from_counts(counts).code_list();

    assert_eq!(table[1].1, 0);
    assert_eq!(table[3].1, 0);
    assert_eq!(table[8].1, 0);
    assert!(table[11].1 >= table[5].1);
    assert!(table[5].1 >= table[6].1);
    assert!(table[6].1 >= table[7].1);
    assert!(table[7].1 >= table[9].1);
    assert!(table[9].1 >= table[10].1);
    assert!(table[10].1 >= table[0].1);
    assert!(table[0].1 >= table[2].1);
    assert!(table[2].1 >= table[12].1);
    assert!(table[12].1 >= table[4].1);
}

#[test]
fn from_data() {
    let counts = &[3, 0, 4, 1, 2];
    let table = HuffmanTable::build_from_counts(counts).code_list();

    let data = &[0, 2, 4, 4, 0, 3, 2, 2, 0, 2];
    let table2 = HuffmanTable::build_from_data(data).code_list();

    assert_eq!(table, table2);
}

/// `cheap_desc_size_proxy` is the cheap analytic estimate used inside
/// `HuffmanTable::build_from_counts` to score `table_log` candidates
/// without paying a full FSE encode per iteration. Issue #167.
///
/// Sanity invariants checked here on synthetic weight distributions:
///
/// - The proxy is **conservative** vs the exact serialized size — it
///   may overestimate by a few bytes (entropy upper bound + 8 B FSE
///   header constant), but **never undershoots so far that the proxy
///   estimate falls below the raw nibble representation** for the same
///   weight stream. This is the guardrail that prevents the loop from
///   picking a `table_log` whose real description is larger than the
///   proxy claims.
/// - The proxy returns `Some` exactly when the real
///   `encode_weight_description` / raw fallback would also produce a
///   serializable description.
#[test]
fn cheap_desc_size_proxy_is_conservative_vs_exact() {
    // Fixtures are synthesized via `HuffmanTable::build_from_counts` so
    // every weight vector is Kraft-valid by construction (the encoder's
    // own output passes its own `huffman_weight_sum_is_power_of_two`
    // gate). Hand-curated weight arrays were prone to silently being
    // rejected by the Kraft check, leaving the test body unreached
    // (caught by CodeRabbit on PR #168).
    //
    // Each case is `(counts_input, label)` — fed through
    // `build_from_counts`, then `table.weights()` is the full weight
    // vector and `[..len-1]` is what `try_table_description_size`
    // trims internally before calling the encoder. The proxy is
    // exercised on the same trimmed slice for a fair comparison.
    let cases: &[(Vec<usize>, &str)] = &[
        (alloc::vec![5, 3, 2, 1], "4-symbol skewed"),
        (alloc::vec![1, 1, 1, 1, 1, 1, 1, 1], "8-symbol uniform"),
        (alloc::vec![100, 50, 25, 12, 6, 3, 2, 1], "geometric decay"),
        // Wider alphabet: cycle counts over 32 symbols. Build will
        // produce a valid Huffman code regardless of exact frequencies.
        ((1..=32usize).collect(), "32-symbol increasing"),
        // Very wide alphabet that pushes weight count near the raw limit.
        ((1..=120usize).collect(), "120-symbol near raw limit"),
    ];
    let mut exercised = 0usize;
    for (counts, label) in cases {
        let mut table = HuffmanTable::build_from_counts(counts);
        let weights = table.weights();
        if weights.is_empty() {
            // Single-cardinality fallback path can produce empty
            // weights; nothing for the proxy to score.
            continue;
        }
        // `try_table_description_size` trims internally; mirror that
        // on the proxy call so both score the same slice.
        let trimmed = &weights[..weights.len() - 1];
        let exact = table.try_table_description_size(&mut fse_encoder::FSETable::blank());
        let proxy = cheap_desc_size_proxy(trimmed);
        match (proxy, exact) {
            (Some(p), Some(e)) => {
                exercised += 1;
                // Raw representation floor on the trimmed slice — what
                // `write_raw_weight_description` would actually emit
                // for `trimmed`: ceil(n/2) packed nibbles + 1 length
                // byte. The proxy must either be within +2 B of the
                // exact size or at least cover this floor (overestimate
                // is fine; under-shooting raw is the bug we're
                // guarding against).
                let raw_floor = trimmed.len().div_ceil(2) + 1;
                assert!(
                    p + 2 >= e || p >= raw_floor,
                    "[{label}] proxy {p} under-shot exact {e} (raw_floor {raw_floor})"
                );
            }
            (None, None) => {} // both reject — fine (empty trimmed slice case)
            (proxy_res, exact_res) => panic!(
                "[{label}] proxy/exact disagreement on representability: proxy={proxy_res:?} exact={exact_res:?}"
            ),
        }
    }
    assert!(
        exercised > 0,
        "no fixture exercised the proxy/exact assertion — synthetic counts must produce Kraft-valid Huffman tables"
    );
}

/// Edge-case coverage for [`cheap_desc_size_proxy`] — every return arm of
/// the `(fse_ok, raw_ok)` match exercised + the `n == 0` early-out + the
/// `ratio <= 1` clamp. Plugs uncovered branches that the
/// `is_conservative_vs_exact` table didn't reach. Issue #167.
#[test]
fn cheap_desc_size_proxy_edge_cases() {
    // `n == 0` → `None` (early-out before the histogram loop).
    assert_eq!(cheap_desc_size_proxy(&[]), None);

    // `n == 1`: single symbol, ratio = 1 / 1 = 1 → `<= 1` clamp branch
    // fires (1 bit / symbol minimum). FSE estimate = 1 byte payload + 8
    // header = 9 B; raw = 1.div_ceil(2) + 1 = 2 B. Proxy picks min = 2.
    assert_eq!(cheap_desc_size_proxy(&[3]), Some(2));

    // Highly-skewed (one dominant weight): exercises the `ratio > 1`
    // branch with `bits_per_symbol == 1` for the dominant bin.
    let skew = alloc::vec![1u8; 64];
    let s = cheap_desc_size_proxy(&skew).expect("skewed-small case must be representable");
    assert!(s <= 64usize.div_ceil(2) + 1, "skewed proxy {s} ≤ raw 33");

    // Exactly at the raw boundary (`weights.len() == 128`): raw is
    // representable, both arms reachable depending on which is smaller.
    let at_limit: Vec<u8> = (0u8..13).cycle().take(128).collect();
    let s = cheap_desc_size_proxy(&at_limit).expect("len=128 stays in (_, raw_ok=true)");
    assert!(s > 0);

    // Past raw boundary (`weights.len() == 129`): `raw_ok = false`.
    // The 13-bin uniform-ish histogram still fits FSE → `(true, false)` arm.
    let over_raw: Vec<u8> = (0u8..13).cycle().take(129).collect();
    let s = cheap_desc_size_proxy(&over_raw)
        .expect("uniform 129-symbol stream still fits FSE: (true, false) arm");
    assert!(s > 0);

    // High-entropy + huge length: both representations fail →
    // `(false, false)` arm returns `None`. With 256 weights cycling
    // over 13 bins, `bits/sym ≈ ceil_log2(ceil(256/20)) = 4`. Total
    // payload bits ≈ 1024 b = 128 B, +8 header = 136 > 128 → fse_ok=false.
    // raw is also off the table (256 > 128) → None.
    let way_over: Vec<u8> = (0u8..13).cycle().take(256).collect();
    assert_eq!(
        cheap_desc_size_proxy(&way_over),
        None,
        "huge high-entropy stream hits (false, false) → None"
    );
}

#[test]
fn encoded_weight_description_roundtrips() {
    let data = &include_bytes!("../../../decodecorpus_files/z000033")[..16 * 1024];
    let table = HuffmanTable::build_from_data(data);
    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.write_table();
        writer.flush();
    }

    let mut decoded = crate::huff0::huff0_decoder::HuffmanTable::new();
    decoded.build_decoder(&encoded).unwrap();
    let decoded = decoded.to_encoder_table().unwrap();

    let table_weights = {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.weights()
    };
    let decoded_weights = {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let encoder = HuffmanEncoder::new(&decoded, &mut writer);
        encoder.weights()
    };
    assert_eq!(table_weights, decoded_weights);
}

#[test]
fn fse_weight_descriptions_roundtrip() {
    // Regression for the FSE weight-description encode/decode bug: every weight
    // stream that `encode_weight_description` actually FSE-encodes (i.e. passes
    // the upstream-zstd early-outs) MUST decode back to the same weights, so the
    // encoder can trust its output without a runtime round-trip. Sweep many
    // (cardinality, distribution) alphabets; for each, FSE-encode the weight
    // description exactly as `encode_weight_description` does and confirm it
    // round-trips. Before the early-outs, a single-distinct-weight (uniform)
    // alphabet such as 4 symbols → weights [1,1,1] produced a description the
    // decoder rejected.
    let mut fails: Vec<(usize, u32, alloc::vec::Vec<u8>)> = alloc::vec::Vec::new();
    // One table for every case, as a compressor keeps one: each description
    // is built over whatever the previous case left in it.
    let mut fse_table = fse_encoder::FSETable::blank();
    for card in 2usize..=255 {
        for skew in 0u32..4 {
            let mut data: Vec<u8> = Vec::new();
            for s in 0..card {
                let n = match skew {
                    0 => 1usize,
                    1 => s + 1,
                    2 => card - s,
                    _ => ((s * 7 + 1) % 17) + 1,
                };
                data.extend(core::iter::repeat_n(s as u8, n));
            }
            let table = HuffmanTable::build_from_data(&data);
            let mut weights = {
                let mut out = Vec::new();
                let mut writer = BitWriter::from(&mut out);
                let encoder = HuffmanEncoder::new(&table, &mut writer);
                encoder.weights()
            };
            weights.pop(); // serialized description omits the final weight
            if weights.len() <= 2 {
                continue;
            }
            // Call the PRODUCTION encoder directly so the test can never drift
            // from its early-out / FSE-encode logic (re-implementing the counts
            // + early-outs inline would silently diverge if the encoder
            // changed). `encode_weight_description` returns Some(fse_bytes) only
            // for streams it actually FSE-encodes; None means it chose the raw
            // description (nothing to round-trip). Every Some MUST decode back.
            let mut encoded = Vec::new();
            if !HuffmanEncoder::<Vec<u8>>::encode_weight_description_into(
                &weights,
                &mut encoded,
                &mut fse_table,
            ) {
                continue;
            }
            let mut description = Vec::with_capacity(encoded.len() + 1);
            description.push(encoded.len() as u8);
            description.extend_from_slice(&encoded);

            let mut decoded = crate::huff0::huff0_decoder::HuffmanTable::new();
            let build = decoded.build_decoder(&description);
            let decoded_weights = build
                .ok()
                .and_then(|_| decoded.to_encoder_table())
                .map(|t| {
                    let mut out = Vec::new();
                    let mut writer = BitWriter::from(&mut out);
                    let encoder = HuffmanEncoder::new(&t, &mut writer);
                    encoder.weights()
                });
            let ok = decoded_weights.as_ref().is_some_and(|dw| {
                dw.len() == weights.len() + 1 && dw[..weights.len()] == weights[..]
            });
            if !ok {
                fails.push((card, skew, weights.clone()));
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} FSE weight cases still fail to round-trip after upstream-zstd early-outs; first 5: {:?}",
        fails.len(),
        &fails[..fails.len().min(5)]
    );
}

#[test]
fn large_alphabet_weight_description_uses_fse_when_raw_is_unrepresentable() {
    let mut data = Vec::new();
    for symbol in 0u8..=255 {
        data.extend(core::iter::repeat_n(symbol, usize::from(symbol) + 1));
    }
    let table = HuffmanTable::build_from_data(&data);
    let mut weights = {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.weights()
    };
    weights.pop();
    assert!(
        weights.len() > 128,
        "fixture must require an FSE table description"
    );

    let mut encoded = Vec::new();
    assert!(
        HuffmanEncoder::<Vec<u8>>::encode_weight_description_into(
            &weights,
            &mut encoded,
            &mut fse_encoder::FSETable::blank(),
        ),
        "FSE weight description must be available when raw weights cannot be represented",
    );
    let mut description = Vec::with_capacity(encoded.len() + 1);
    description.push(encoded.len() as u8);
    description.extend_from_slice(&encoded);

    // The encoder no longer round-trip-verifies at runtime (it trusts the FSE
    // encoding after the upstream-zstd early-outs, matching upstream zstd); assert the
    // decodes-back property here instead.
    let mut decoded = crate::huff0::huff0_decoder::HuffmanTable::new();
    decoded
        .build_decoder(&description)
        .expect("FSE weight description must decode");
    let decoded = decoded
        .to_encoder_table()
        .expect("decoded weight table must convert to an encoder table");
    let decoded_weights = {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let encoder = HuffmanEncoder::new(&decoded, &mut writer);
        encoder.weights()
    };
    assert_eq!(decoded_weights.len(), weights.len() + 1);
    assert_eq!(&decoded_weights[..weights.len()], &weights[..]);
}

#[cfg(feature = "std")]
#[test]
fn cached_encoded_weight_description_is_reused_for_write_table() {
    let mut data = Vec::new();
    for symbol in 0u8..=255 {
        data.extend(core::iter::repeat_n(symbol, usize::from(symbol) + 1));
    }
    let mut table = HuffmanTable::build_from_data(&data);
    let desc_size = table
        .writeable_table_description_size(&mut fse_encoder::FSETable::blank())
        .expect("table description must be writable");
    let cached = table
        .cached_encoded_weight_description()
        .expect("large alphabet fixture must cache FSE description")
        .to_vec();
    assert_eq!(desc_size, cached.len() + 1);

    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.write_table();
        writer.flush();
    }
    assert_eq!(encoded[0] as usize, cached.len());
    assert_eq!(&encoded[1..], cached.as_slice());
}

/// A perfectly flat alphabet wider than 128 symbols gives every symbol the same
/// weight, which FSE cannot represent (an RLE weight stream) while the direct
/// nibble form runs out of header byte at 128 symbols. Such a table has no
/// description to write, and callers are expected to ask before writing one.
#[test]
fn flat_wide_alphabet_has_no_writeable_description() {
    // Every one of the 256 symbols exactly once: all code lengths are 8, so all
    // weights are equal.
    let alphabet: Vec<u8> = (0u8..=255).collect();
    let mut table = HuffmanTable::build_from_data(&alphabet);
    assert!(
        table
            .writeable_table_description_size(&mut fse_encoder::FSETable::blank())
            .is_none(),
        "a table this wide and this flat has no representation to write"
    );
}

/// A table whose FSE description is rejected must emit the raw nibble form,
/// and the rejection must be RECORDED rather than rediscovered: the encode
/// costs the same whether it is accepted or refused, so repeating it per write
/// would pay for the refusal twice.
#[cfg(feature = "std")]
#[test]
fn a_rejected_description_is_recorded_and_the_raw_form_written() {
    let mut table = HuffmanTable::build_from_weights(&[1, 1]);
    assert_eq!(
        table.weight_description_state(),
        DescriptionState::NotComputed,
        "nothing should be encoded before anyone asks",
    );

    let mut expected = Vec::new();
    let weights = {
        let mut out = Vec::new();
        let mut writer = BitWriter::from(&mut out);
        let encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.weights()
    };
    {
        let mut writer = BitWriter::from(&mut expected);
        HuffmanEncoder::<Vec<u8>>::write_raw_weight_description(
            &mut writer,
            &weights[..weights.len() - 1],
        );
        writer.flush();
    }

    // The size query is what encodes, and it is what a writer is preceded by.
    assert!(
        table
            .writeable_table_description_size(&mut fse_encoder::FSETable::blank())
            .is_some()
    );
    assert_eq!(
        table.weight_description_state(),
        DescriptionState::NotEncodable,
        "the refusal must be recorded, not rediscovered on the next write",
    );

    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut encoder = HuffmanEncoder::new(&table, &mut writer);
        encoder.write_table();
        writer.flush();
    }
    assert_eq!(encoded, expected);
}

/// The tree node carries its count in a `u32`, which the encoder's own inputs
/// can never overflow: a literals section is at most 128 KiB, so its counts sum
/// to that. The entry point is public, though, and a caller handing it a
/// histogram whose counts do not fit gets a merge that overflows, a count that
/// truncates on the way into a node, and — at exactly `u32::MAX` — a leaf
/// indistinguishable from the sentinel that marks a node the tree has not built
/// yet. Say so at the boundary rather than let any of the three happen.
#[test]
#[should_panic(expected = "symbol counts sum to")]
fn build_from_counts_rejects_a_histogram_wider_than_a_node_count() {
    let counts = [u32::MAX as usize, 1, 1];
    let _ = HuffmanTable::build_from_counts(&counts);
}

/// The cheap path skips the table-log search but reaches the same tree
/// builder, so it needs the same bound. It also reads the histogram on the way
/// there — its table-log pick sums the counts in a `usize`, which overflows on
/// this input on a 32-bit target — so the bound has to be stated at the entry,
/// not at the narrowing.
#[test]
#[should_panic(expected = "symbol counts sum to")]
fn build_from_counts_gated_rejects_a_histogram_wider_than_a_node_count() {
    let counts = [u32::MAX as usize, 1, 1];
    let _ = HuffmanTable::build_from_counts_gated(&counts, false);
}

/// The alphabet bound belongs at the entry too: the search path asserted it,
/// the cheap path did not, and the weight buffers and node indices are sized
/// for 256 symbols on both.
#[test]
#[should_panic(expected = "more than the 256")]
fn build_from_counts_gated_rejects_an_alphabet_wider_than_a_huffman_table() {
    let counts = alloc::vec![1usize; 257];
    let _ = HuffmanTable::build_from_counts_gated(&counts, false);
}

/// A compressor reuses one scratch and one table across blocks whose literal
/// alphabets differ, and a buffer grown by `Vec`'s amortised doubling can end
/// up far past the longest length it held. The maximums the memory estimates
/// are built from must still bound what the reused buffers hold, even when the
/// alphabet widens by one symbol per block, the shape that doubles every time.
#[test]
fn reused_buffers_stay_within_their_maximums() {
    let mut scratch = WeightScratch::default();
    // A snapshot the compressor restores block by block, as rollbacks and
    // dictionary seeds copy a table into one it keeps.
    let mut snapshot = HuffmanTable::build_from_counts_gated(&[1, 2, 3], false);
    for width in 3..=256usize {
        let counts: alloc::vec::Vec<usize> =
            (0..width).map(|i| 1 + (i * 7 % 13) * (i % 5 + 1)).collect();
        let total = counts.iter().sum();
        let mut table =
            HuffmanTable::build_from_counts_gated_with(&counts, total, false, &mut scratch);
        let mut fse_table = fse_encoder::FSETable::blank();
        let _ = table.try_table_description_size(&mut fse_table);
        assert!(
            table.heap_size() <= HuffmanTable::max_heap_size(),
            "table holds {} at width {width}, bound {}",
            table.heap_size(),
            HuffmanTable::max_heap_size()
        );
        snapshot.clone_from(&table);
        assert!(
            snapshot.heap_size() <= HuffmanTable::max_heap_size(),
            "snapshot holds {} at width {width}",
            snapshot.heap_size()
        );
        scratch.recycle(table);
        assert!(
            scratch.heap_size() <= WeightScratch::max_heap_size(),
            "scratch holds {} at width {width}, bound {}",
            scratch.heap_size(),
            WeightScratch::max_heap_size()
        );
    }
}

/// A scratch given no workspace room builds the weight description's FSE table
/// in an allocation of its own and keeps it across frames, so its footprint,
/// which `ZSTD_sizeof_CCtx` reports, has to count that table.
#[test]
fn an_owned_weight_fse_table_counts_in_the_footprint() {
    let mut scratch = WeightScratch::default();
    let before = scratch.heap_size();
    let _ = scratch.weight_fse_table();
    assert_eq!(
        scratch.heap_size(),
        before + core::mem::size_of::<fse_encoder::FSETable>()
    );
    assert!(scratch.heap_size() <= WeightScratch::max_heap_size());
}

/// The weight FSE table bound to a frame's workspace room is the workspace's,
/// not the scratch's, and a frame that lays out no room (a raw frame) drops
/// it: the table must not outlive the layout it was carved from, so the next
/// use takes an allocation of its own.
#[cfg(feature = "std")]
#[test]
fn an_unbound_weight_fse_table_leaves_the_workspace_room() {
    use crate::encoding::workspace::{FRESH_PAGES_FROM, IngestPlan, Workspace, no_trailing};
    let mut ws = Workspace::new();
    ws.begin_layout(0, no_trailing, IngestPlan::Stream);
    ws.reserve_back_room(WeightScratch::workspace_bytes());
    ws.open(FRESH_PAGES_FROM, usize::MAX);
    let mut scratch = WeightScratch::default();
    scratch.bind(&mut ws);
    let _ = scratch.weight_fse_table();
    assert_eq!(
        scratch.heap_size(),
        0,
        "workspace room is not the scratch's"
    );
    scratch.unbind();
    let _ = scratch.weight_fse_table();
    assert_eq!(
        scratch.heap_size(),
        core::mem::size_of::<fse_encoder::FSETable>()
    );
}

/// A small layout on recycled memory still gives the weight FSE table its
/// room, so a context built per frame takes no allocation for it; the table is
/// cleared there on first use (the bytes are not zero), and a later layout over
/// the same bytes keeps the table an earlier build left instead of clearing it
/// again, as a reused context did when the table was an allocation of its own.
#[cfg(feature = "std")]
#[test]
fn a_small_layout_holds_the_weight_fse_table_without_an_allocation() {
    use crate::encoding::workspace::{IngestPlan, Workspace, no_trailing};
    let lay_out = |ws: &mut Workspace, scratch: &mut WeightScratch| {
        ws.begin_layout(0, no_trailing, IngestPlan::Stream);
        ws.reserve_back_room(WeightScratch::workspace_bytes());
        ws.open(4096, usize::MAX);
        scratch.bind(ws);
    };
    let mut ws = Workspace::new();
    let mut scratch = WeightScratch::default();
    lay_out(&mut ws, &mut scratch);
    // Garbage where the table lies, as recycled memory may hold.
    // SAFETY: the room holds one table's bytes, all of them this scratch's.
    unsafe {
        core::ptr::write_bytes(
            scratch.weight_fse_table.as_mut_ptr().cast::<u8>(),
            0xA5,
            core::mem::size_of::<fse_encoder::FSETable>(),
        )
    };
    let table = scratch.weight_fse_table();
    assert_eq!(table.table_size, 0, "cleared on first use");
    table.table_size = 64;
    assert_eq!(scratch.heap_size(), 0, "no allocation of its own");

    lay_out(&mut ws, &mut scratch);
    assert_eq!(
        scratch.weight_fse_table().table_size,
        64,
        "the same bytes again keep the table as it was left"
    );
    assert_eq!(scratch.heap_size(), 0);
}

/// The single-build path reads its table off the limited leaves, and the
/// weight route builds it from a weight per symbol; for the same code the two
/// must give identical codes, packed codes and table log, or the literals the
/// fast levels emit change. Covered: flat, skewed and sparse histograms, small
/// and full alphabets, every table log the cheap path can pick, and a reused
/// table whose previous alphabet was larger.
#[test]
fn a_table_read_off_limited_leaves_matches_the_weight_route() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut leaves = NodeBuf::new();
    let mut spare_leaves: Option<HuffmanTable> = None;
    let mut spare_weights: Option<HuffmanTable> = None;
    for case in 0..2000 {
        let alphabet = 2 + (next() % 255) as usize;
        let mut counts = alloc::vec![0usize; alphabet];
        for count in counts.iter_mut() {
            *count = match case % 4 {
                0 => (next() % 50) as usize,
                1 => (1usize << (next() % 12)) - 1,
                2 if next() % 3 == 0 => 0,
                _ => (next() % 4000) as usize,
            };
        }
        if counts.iter().filter(|&&c| c > 0).count() < 2 {
            continue;
        }
        let table_log = 5 + (next() % 7) as usize;
        build_huffman_leaf_depths_into(&counts, &mut leaves);
        if !limit_leaves_in_place(&mut leaves, table_log) {
            continue;
        }
        let mut weights = alloc::vec![0usize; alphabet];
        for leaf in leaves.iter() {
            weights[leaf.symbol as usize] = table_log + 1 - leaf.nb_bits as usize;
        }
        // What the build reports about the code before it lays the table out:
        // the bits the histogram takes, and a weight per symbol below the last.
        let mut shape_seen = None;
        let from_leaves = HuffmanTable::build_from_limited_leaves(
            &leaves,
            alphabet,
            table_log,
            &mut spare_leaves,
            |shape| {
                shape_seen = Some((shape.payload_bits, shape.weight_counts(), shape.described));
                false
            },
        )
        .expect("nothing refused the build");
        let from_weights = HuffmanTable::build_from_weights_reusing(&weights, spare_weights.take());
        let (payload_bits, weight_counts, described) = shape_seen.expect("the build was asked");
        assert_eq!(
            payload_bits,
            counts
                .iter()
                .zip(from_weights.code_list())
                .map(|(&count, (_, nb_bits))| count * nb_bits as usize)
                .sum::<usize>(),
            "case {case}"
        );
        assert_eq!(described, alphabet - 1, "case {case}");
        let mut listed = [0u16; 13];
        for &weight in &from_weights.weights()[..alphabet - 1] {
            listed[weight as usize] += 1;
        }
        assert_eq!(weight_counts, listed, "case {case}");
        assert_eq!(
            from_leaves.code_list(),
            from_weights.code_list(),
            "case {case}"
        );
        assert_eq!(
            from_leaves.packed_codes, from_weights.packed_codes,
            "case {case}"
        );
        assert_eq!(from_leaves.table_log, from_weights.table_log, "case {case}");
        spare_leaves = Some(from_leaves);
        spare_weights = Some(from_weights);
    }
}

/// The bound is on the SUM, and the largest histogram the encoder can produce
/// has to stay well inside it: a full 128 KiB literals section over one symbol.
#[test]
fn build_from_counts_accepts_the_largest_section_the_encoder_can_produce() {
    let mut counts = [0usize; 256];
    counts[b'a' as usize] = 128 * 1024 - 2;
    counts[b'b' as usize] = 1;
    counts[b'c' as usize] = 1;
    let table = HuffmanTable::build_from_counts(&counts);
    // Three symbols so the depths can differ at all — a two-symbol alphabet
    // gives both a one-bit code whatever their counts. The frequent one taking
    // the shorter code is the tree having been built from these counts rather
    // than from truncated ones.
    let codes = table.code_list();
    assert!(codes[b'a' as usize].1 < codes[b'b' as usize].1);
    assert_eq!(codes[b'b' as usize].1, codes[b'c' as usize].1);
}

/// Every route of the gated build gives a table that codes its histogram: the
/// searched build (the plain one), the cheap build over limited leaves, the
/// weight route a single symbol takes, and the weight route a code the leaf
/// limiter cannot complete falls back to (Fibonacci counts, the worst case for
/// Huffman depth).
#[test]
fn every_route_of_the_gated_build_codes_its_histogram() {
    let mut skewed = [0usize; 256];
    for (i, count) in skewed.iter_mut().take(40).enumerate() {
        *count = 1 + i * i;
    }
    let mut single = [0usize; 256];
    single[b'x' as usize] = 500;
    let mut fibonacci = [0usize; 256];
    let (mut a, mut b) = (1usize, 1usize);
    for count in fibonacci.iter_mut().take(24) {
        *count = a;
        (a, b) = (b, a + b);
    }
    let searched = HuffmanTable::build_from_counts_gated(&skewed, true);
    assert!(
        searched.code_list() == HuffmanTable::build_from_counts(&skewed).code_list(),
        "the searched route is the plain build"
    );
    for (name, counts) in [("skewed", &skewed), ("fibonacci", &fibonacci)] {
        let table = HuffmanTable::build_from_counts_gated(counts, false);
        assert!(
            table
                .estimate_compressed_size_from_counts_checked(counts)
                .is_some(),
            "the {name} table does not code its histogram"
        );
    }
    // One symbol has no Huffman code (the encoder writes such a section as
    // RLE first); the cheap route gives it what the plain builder does.
    assert!(
        HuffmanTable::build_from_counts_gated(&single, false).code_list()
            == HuffmanTable::build_from_counts(&single).code_list(),
        "the single-symbol route differs from the plain build"
    );
}
