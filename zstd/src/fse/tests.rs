use super::*;

/// The sequence loop's view copies only the transforms of the codes a block
/// asks for, rounded up to four. A code past them would read uninitialised
/// memory; debug builds stop it at the read instead.
fn sequence_view_for(
    storage: &mut core::mem::MaybeUninit<fse_encoder::SequenceStateTables>,
    symbols: [usize; 3],
) -> &fse_encoder::SequenceStateTables {
    unsafe fn copy(src: *const u8, dst: *mut u8, len: usize) {
        // SAFETY: as `SequenceStateTables::init` requires of its copy.
        unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
    }
    let table = fse_encoder::default_ll_table();
    // A `&'static` table or a box, by target; either derefs to the table.
    let table: &fse_encoder::FSETable = core::ops::Deref::deref(&table);
    // SAFETY: `copy` is a plain non-overlapping copy, callable everywhere.
    unsafe {
        fse_encoder::SequenceStateTables::init(
            storage,
            [Some(table), Some(table), Some(table)],
            symbols,
            copy,
        )
    }
}

/// Every code below the count a stream was built for, rounded up to the
/// chunk, reads a transform.
#[test]
fn sequence_view_reads_the_codes_it_was_built_for() {
    let mut storage = core::mem::MaybeUninit::uninit();
    let view = sequence_view_for(&mut storage, [3, 36, 1]);
    for symbol in 0..4 {
        view.next_state::<0>(symbol, 0);
    }
    for symbol in 0..36 {
        view.next_state::<1>(symbol, 0);
    }
    view.next_state::<2>(0, 0);
}

/// A code past what the stream wrote (bound 3 writes codes 0..4) is caught
/// before its transform is read.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "code 10 is past the 4 transforms stream 0 wrote")]
fn sequence_view_refuses_a_code_it_did_not_write() {
    let mut storage = core::mem::MaybeUninit::uninit();
    let view = sequence_view_for(&mut storage, [3, 3, 3]);
    view.next_state::<0>(10, 0);
}

/// A context takes the room for a Huffman weight description's FSE table on
/// fresh, zeroed pages as an already blank table and does not clear it first
/// (`WeightScratch::bind`). That holds only while a blank table is all zero
/// bytes; a non-zero default would leave the description reading garbage.
#[test]
fn a_blank_encoder_table_is_all_zero_bytes() {
    let blank = fse_encoder::FSETable::blank();
    // SAFETY: the table is plain integers with no padding between them
    // (`[i32; 256]`, `usize`, `[u16; 512]`, `[SymbolTT; 256]` of two `u32`-sized
    // fields, `usize`), so every byte of it is initialised.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            core::ptr::from_ref(&blank).cast::<u8>(),
            core::mem::size_of::<fse_encoder::FSETable>(),
        )
    };
    assert!(bytes.iter().all(|&byte| byte == 0));
}

#[test]
fn an_encoder_table_holds_nothing_on_the_heap() {
    // The dictionary-entropy footprint reports a cached `Custom` table as
    // `size_of::<FSETable>() + table.heap_size()`, and this is the half that
    // says the rest is inline. It is only correct while every array the table
    // carries is fixed-size; give it a `Vec` and the sum silently under-reports
    // a per-dictionary allocation through `ZSTD_sizeof_CCtx`, with no roundtrip
    // test able to notice. Pin it against a table built from real counts, not
    // a default one, so a lazily-allocated field would show up too.
    let mut counts = [0usize; 256];
    for (symbol, count) in counts.iter_mut().enumerate().take(64) {
        *count = symbol + 1;
    }
    let table = fse_encoder::build_table_from_symbol_counts(&counts[..64], 10, false);
    assert_eq!(
        table.heap_size(),
        0,
        "FSETable grew a heap allocation the dictionary footprint does not count",
    );
}

#[test]
fn a_tiny_histogram_keeps_the_requested_table_log() {
    // Upstream `FSE_optimalTableLog_internal` (fse_compress.c:357) computes
    // `highbit(srcSize - 1) - minus` in unsigned arithmetic: for 2..=4 samples
    // under the FSE `minus` of 2 that wraps, so no accuracy reduction applies
    // and the requested log stands. A floor at 0 instead dropped a 3-sequence
    // block's tables to log 5, a header and a stream upstream never writes.
    assert_eq!(fse_encoder::optimal_table_log(9, 3, 2, 2), 9);
    assert_eq!(fse_encoder::optimal_table_log(8, 4, 3, 2), 8);
    assert_eq!(fse_encoder::optimal_table_log(6, 2, 1, 1), 6);
    // Past the wrap the reduction applies as before: 5 samples give
    // highbit(4) - 2 = 0, then the representability floor and the clamp to 5.
    assert_eq!(fse_encoder::optimal_table_log(9, 5, 2, 2), 5);
}

#[test]
fn rebuilding_a_used_table_matches_a_fresh_build() {
    // Block tables are rebuilt in place. A symbol the earlier build had and the
    // new one lacks, inside the new alphabet or past it, must read as absent:
    // the dictionary cost seed takes `max_num_bits_for_symbol` of an absent
    // symbol as zero, and a stale width there prices it as codable.
    let mut wide = [0usize; 64];
    for (symbol, count) in wide.iter_mut().enumerate() {
        *count = symbol + 1;
    }
    let mut narrow = [0usize; 40];
    for (symbol, count) in narrow.iter_mut().enumerate() {
        *count = if symbol == 5 { 0 } else { 2 * symbol + 3 };
    }
    let mut reused = fse_encoder::FSETable::blank();
    fse_encoder::build_table_from_symbol_counts_into(&wide, 9, false, &mut reused);
    fse_encoder::build_table_from_symbol_counts_into(&narrow, 9, false, &mut reused);
    let fresh = fse_encoder::build_table_from_symbol_counts(&narrow, 9, false);
    for symbol in 0..=255u8 {
        assert_eq!(
            reused.symbol_probability(symbol),
            fresh.symbol_probability(symbol),
            "probability of symbol {symbol}"
        );
        assert_eq!(
            reused.max_num_bits_for_symbol(symbol),
            fresh.max_num_bits_for_symbol(symbol),
            "max bits of symbol {symbol}"
        );
    }
    assert_eq!(reused.table_header_bits(), fresh.table_header_bits());
}

/// A description written from counts at a given log, with low-probability
/// symbols and zero runs in it, is the one the table it describes writes: the
/// decoder reads exactly the bytes written, and the encoder table rebuilt from
/// what it read writes the same bytes back.
#[cfg(feature = "dict-builder")]
#[test]
fn a_description_written_from_counts_is_the_tables_own() {
    let mut counts = [0usize; 31];
    counts[0] = 900;
    counts[1] = 1;
    counts[4] = 3;
    counts[9] = 1;
    counts[30] = 40;
    let mut buf = alloc::vec::Vec::new();
    let mut writer = crate::bit_io::BitWriter::from(&mut buf);
    fse_encoder::write_ncount_at_log(&counts, 8, &mut writer);
    writer.flush();
    let mut dec_table = FSETable::new(255);
    let read = dec_table.read_table_probabilities(&buf, 8).unwrap();
    assert_eq!(read, buf.len());
    let table = dec_table
        .to_encoder_table()
        .expect("log 8 has an encoder table");
    let mut again = alloc::vec::Vec::new();
    let mut writer = crate::bit_io::BitWriter::from(&mut again);
    table.write_table(&mut writer);
    writer.flush();
    assert_eq!(again, buf);
}

/// A description written behind whole bytes the writer still holds: the burst
/// that writes it drains them first, and the room it commits has to cover them
/// beside the description itself.
#[cfg(feature = "dict-builder")]
#[test]
fn a_description_behind_held_bytes_stays_in_its_room() {
    let mut buf = alloc::vec::Vec::new();
    let mut writer = crate::bit_io::BitWriter::from(&mut buf);
    for byte in 1..=7u64 {
        writer.write_bits(byte, 8);
    }
    fse_encoder::write_ncount_at_log(&[1, 1], 5, &mut writer);
    writer.flush();
    assert_eq!(buf[..7], [1, 2, 3, 4, 5, 6, 7]);
    let mut dec_table = FSETable::new(255);
    let read = dec_table.read_table_probabilities(&buf[7..], 5).unwrap();
    assert_eq!(read, buf.len() - 7);
}

#[test]
fn decoder_entry_layout_is_four_bytes_for_huffman_weights() {
    assert_eq!(core::mem::size_of::<fse_decoder::Entry>(), 4);
    assert_eq!(core::mem::offset_of!(fse_decoder::Entry, new_state), 0);
    assert_eq!(core::mem::offset_of!(fse_decoder::Entry, symbol), 2);
    assert_eq!(core::mem::offset_of!(fse_decoder::Entry, num_bits), 3);
}

#[test]
fn build_from_probabilities_rejects_acc_log_over_entry_limit() {
    let mut dec_table = FSETable::new(255);
    let err = dec_table
        .build_from_probabilities(17, &[1, 1, 1, 1])
        .unwrap_err();
    assert!(matches!(
        err,
        crate::decoding::errors::FSETableError::AccLogTooBig { got: 17, max: 16 }
    ));
}

#[test]
fn build_decoder_empty_input_reports_bits_error_with_large_max_log() {
    let mut dec_table = FSETable::new(255);
    let err = dec_table.build_decoder(&[], 17).unwrap_err();
    assert!(matches!(
        err,
        crate::decoding::errors::FSETableError::GetBitsError(_)
    ));
}

#[test]
fn tables_equal() {
    let probs = &[0, 0, -1, 3, 2, 2, (1 << 6) - 8];
    let mut dec_table = FSETable::new(255);
    dec_table.build_from_probabilities(6, probs).unwrap();
    let enc_table = fse_encoder::build_table_from_probabilities(probs, 6);

    check_tables(&dec_table, &enc_table);
}

/// Verify `table_header_bits()` matches the actual byte count written by `write_table()`.
#[test]
#[allow(clippy::borrow_deref_ref)]
fn table_header_bits_exact() {
    use crate::bit_io::BitWriter;
    use fse_encoder::{
        build_table_from_data, build_table_from_probabilities, default_ll_table, default_ml_table,
        default_of_table,
    };

    let check = |table: &fse_encoder::FSETable| {
        let mut buf = alloc::vec::Vec::new();
        let mut writer = BitWriter::from(&mut buf);
        table.write_table(&mut writer);
        writer.flush();
        let written_bits = buf.len() * 8; // flush pads to byte boundary
        let computed_bits = table.table_header_bits();
        assert_eq!(
            computed_bits, written_bits,
            "table_header_bits() mismatch: computed={computed_bits}, written={written_bits}"
        );
    };

    // Predefined tables. Borrow via `&*` so the call compiles on
    // both `FseDefaultTable` shapes — `&'static FSETable` (atomic /
    // `critical-section`) and `Box<FSETable>` (no-atomic-no-CS).
    check(&*default_ll_table());
    check(&*default_ml_table());
    check(&*default_of_table());

    // Tables built from synthetic data
    let data: alloc::vec::Vec<u8> = (0u8..32).cycle().take(1000).collect();
    check(&build_table_from_data(data.iter().copied(), 9, true));

    let data2: alloc::vec::Vec<u8> = alloc::vec![0, 1, 2, 3]
        .into_iter()
        .cycle()
        .take(500)
        .collect();
    check(&build_table_from_data(data2.iter().copied(), 8, true));

    // Uniform distribution: 32 symbols × prob=2 = 64 = 1<<6 (acc_log=6 requires sum=64)
    check(&build_table_from_probabilities(
        &[
            2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
            2, 2, 2,
        ],
        6,
    ));
}

#[test]
fn roundtrip() {
    round_trip(&(0..64).collect::<alloc::vec::Vec<_>>());
    let mut data = alloc::vec![];
    data.extend(0..32);
    data.extend(0..32);
    data.extend(0..32);
    data.extend(0..32);
    data.extend(0..32);
    data.extend(20..32);
    data.extend(20..32);
    data.extend(0..32);
    data.extend(20..32);
    data.extend(100..255);
    data.extend(20..32);
    data.extend(20..32);
    round_trip(&data);

    #[cfg(feature = "std")]
    if std::fs::exists("fuzz/artifacts/fse").unwrap_or(false) {
        for file in std::fs::read_dir("fuzz/artifacts/fse").unwrap() {
            if file.as_ref().unwrap().file_type().unwrap().is_file() {
                let data = std::fs::read(file.unwrap().path()).unwrap();
                round_trip(&data);
            }
        }
    }
}

#[test]
#[should_panic(expected = "FSE table requires at least 2 samples")]
fn fse_header_pricing_rejects_single_sample_histogram() {
    // A histogram with fewer than two samples cannot form a valid FSE
    // table. Header pricing must trip the same `total > 1` guard as the
    // builder it mirrors, rather than fall through into table-log /
    // normalization arithmetic that underflows on `total <= 1`.
    let _ = fse_encoder::fse_header_bits_for_counts(&[1usize], 9, false);
}

#[test]
fn fse_header_pricing_matches_built_table_header_bits() {
    // The custom-table mode selector trusts that pricing a header from
    // counts returns exactly what the eventually built table's
    // `table_header_bits()` reports. Lock that invariant across a few
    // representative histograms and both `avoid_0_numbit` modes.
    let histograms: [&[usize]; 4] = [
        &[50, 50],
        &[4, 4, 4, 4],
        &[100, 5, 1, 1],
        &[200, 100, 50, 25, 12, 6, 3, 1],
    ];
    for counts in histograms {
        for avoid_0_numbit in [false, true] {
            let priced = fse_encoder::fse_header_bits_for_counts(counts, 9, avoid_0_numbit);
            let built = fse_encoder::build_table_from_symbol_counts(counts, 9, avoid_0_numbit)
                .table_header_bits();
            assert_eq!(
                priced, built,
                "header pricing diverged from built table for counts={counts:?} \
                 avoid_0_numbit={avoid_0_numbit}"
            );
        }
    }
}

/// Many rare codes overflow the first normalisation, and what they leave is
/// spread so thin that the second raises its low-one bound: a code under the
/// raised bound gets a probability of one, and the frequent codes share the
/// rest. The table still spends exactly its states, in either count width.
#[test]
fn a_code_under_the_raised_low_bound_gets_one_state() {
    const RARE: usize = 29;
    // 29 rare codes of one, one of 40 and two of about 465: a total of 1000
    // over 32 codes, so a 64-state table.
    let mut wide = [1usize; RARE + 3];
    wide[RARE] = 40;
    wide[RARE + 1] = 465;
    wide[RARE + 2] = 466;
    let narrow: [u32; RARE + 3] = core::array::from_fn(|symbol| wide[symbol] as u32);
    let check = |table: &fse_encoder::FSETable| {
        assert_eq!(table.acc_log(), 6);
        let probabilities: alloc::vec::Vec<i32> = (0..RARE + 3)
            .map(|symbol| table.symbol_probability(symbol as u8))
            .collect();
        assert_eq!(
            probabilities
                .iter()
                .map(|probability| probability.unsigned_abs() as usize)
                .sum::<usize>(),
            64
        );
        assert!(probabilities[..RARE].iter().all(|&p| p.abs() == 1));
        assert_eq!(probabilities[RARE], 1, "40 is under the raised bound");
        assert_eq!(probabilities[RARE + 1] + probabilities[RARE + 2], 34);
    };
    let mut table = fse_encoder::FSETable::blank();
    fse_encoder::build_table_from_counts_into(&wide, 6, false, &mut table);
    check(&table);
    let mut table = fse_encoder::FSETable::blank();
    fse_encoder::build_table_from_counts_into(&narrow, 6, false, &mut table);
    check(&table);
}
