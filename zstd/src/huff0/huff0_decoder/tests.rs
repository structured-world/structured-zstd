use super::*;

fn test_table() -> HuffmanTable {
    // Packed `num_bits | (symbol << 8)` per state index (upstream zstd `HUF_DEltX1`).
    let mut packed_decode = DecodeTableBuf::new();
    packed_decode.extend_from_slice(&[
        1u16 | (u16::from(b'A') << 8),
        2u16 | (u16::from(b'B') << 8),
        1u16 | (u16::from(b'C') << 8),
        2u16 | (u16::from(b'D') << 8),
    ]);

    HuffmanTable {
        packed_decode,
        weights: SymbolBuf::new(),
        max_num_bits: 2,
        state_mask: 0b11,
        weight_sum: 0,
        weight_rank_count: [0; (MAX_MAX_NUM_BITS as usize) + 1],
        last_weight: 0,
        fse_table: FSETable::new(255),
    }
}

#[test]
fn build_decoder_rejects_fse_streams_with_256_explicit_weights() {
    // The format caps explicit weights at 255: symbols are u8 and one
    // more weight is inferred, so 256 explicit weights would create a
    // 257-symbol table whose last index wraps through `symbol as u8`.
    // FSE-encode exactly 256 weights (alternating 1/2 keeps the table
    // otherwise valid: weight_sum 384, leftover 128 = 2^7) the same way
    // the encoder's weight-description path does, and require a loud
    // `TooManyWeights` instead of acceptance.
    use crate::bit_io::BitWriter;
    use crate::fse::fse_encoder::{FSEEncoder, build_table_from_symbol_counts};

    let weights: Vec<u8> = (0..256).map(|i| if i % 2 == 0 { 1 } else { 2 }).collect();

    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut counts = [0usize; 13];
        for &w in &weights {
            counts[w as usize] += 1;
        }
        let table = build_table_from_symbol_counts(&counts, 6, false);
        let mut encoder = FSEEncoder::new(&table, &mut writer);
        encoder.encode_interleaved(&weights);
        writer.flush();
    }
    assert!(
        encoded.len() < 128,
        "fixture must fit the FSE-described header byte, got {}",
        encoded.len()
    );

    let mut description = Vec::with_capacity(encoded.len() + 1);
    description.push(encoded.len() as u8);
    description.extend_from_slice(&encoded);

    let mut table = HuffmanTable::new();
    let result = table.build_decoder(description.as_slice());
    assert!(
        matches!(result, Err(HuffmanTableError::TooManyWeights { .. })),
        "256 explicit weights must be rejected, got {result:?}"
    );
}

/// An FSE-described weight above the limit that lands in the four-at-a-time
/// part of the weight decode is refused, and the first such weight is the one
/// reported, as when every weight was checked as it landed.
#[test]
fn build_decoder_refuses_a_wide_fse_weight_in_the_bulk_decode() {
    use crate::bit_io::BitWriter;
    use crate::fse::fse_encoder::{FSEEncoder, build_table_from_symbol_counts};

    // Long enough that the bulk loop runs (8 bytes of stream past the
    // reader), with 13 then 14 early in it.
    let mut weights: Vec<u8> = (0..120).map(|i| if i % 2 == 0 { 1 } else { 2 }).collect();
    weights[5] = 13;
    weights[9] = 14;

    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut counts = [0usize; 15];
        for &w in &weights {
            counts[w as usize] += 1;
        }
        let table = build_table_from_symbol_counts(&counts, 6, false);
        let mut encoder = FSEEncoder::new(&table, &mut writer);
        encoder.encode_interleaved(&weights);
        writer.flush();
    }
    assert!(
        (16..128).contains(&encoded.len()),
        "fixture must reach the bulk decode and fit the FSE header byte, got {}",
        encoded.len()
    );

    let mut description = Vec::with_capacity(encoded.len() + 1);
    description.push(encoded.len() as u8);
    description.extend_from_slice(&encoded);

    let mut table = HuffmanTable::new();
    let result = table.build_decoder(description.as_slice());
    assert!(
        matches!(
            result,
            Err(HuffmanTableError::WeightBiggerThanMaxNumBits { got: 13 })
        ),
        "the first weight past 12 must be refused, got {result:?}"
    );
}

/// An FSE-described weight stream whose last byte is zero has no end marker:
/// the table is refused as `ExtraPadding`, the count a bit-by-bit search for
/// the marker gives up at, rather than read from a misplaced start.
#[test]
fn build_decoder_refuses_fse_weights_ending_in_a_zero_byte() {
    use crate::bit_io::BitWriter;
    use crate::fse::fse_encoder::{FSEEncoder, build_table_from_symbol_counts};

    let weights: Vec<u8> = (0..40).map(|i| if i % 2 == 0 { 1 } else { 2 }).collect();
    let mut encoded = Vec::new();
    {
        let mut writer = BitWriter::from(&mut encoded);
        let mut counts = [0usize; 13];
        for &w in &weights {
            counts[w as usize] += 1;
        }
        let table = build_table_from_symbol_counts(&counts, 6, false);
        let mut encoder = FSEEncoder::new(&table, &mut writer);
        encoder.encode_interleaved(&weights);
        writer.flush();
    }
    // The same stream decodes; a zero byte past its marker is the defect.
    let mut valid = alloc::vec![encoded.len() as u8];
    valid.extend_from_slice(&encoded);
    assert!(HuffmanTable::new().build_decoder(&valid).is_ok());

    encoded.push(0);
    let mut description = alloc::vec![encoded.len() as u8];
    description.extend_from_slice(&encoded);
    let result = HuffmanTable::new().build_decoder(&description);
    assert!(
        matches!(
            result,
            Err(HuffmanTableError::ExtraPadding { skipped_bits: 9 })
        ),
        "a weight stream ending in a zero byte must be refused, got {result:?}"
    );
}

/// A direct-weights description (header `127 + n`, two 4-bit weights a byte).
fn direct_weights(weights: &[u8]) -> Vec<u8> {
    let mut description = alloc::vec![127 + weights.len() as u8];
    for pair in weights.chunks(2) {
        description.push((pair[0] << 4) | pair.get(1).copied().unwrap_or(0));
    }
    description
}

/// Upstream zstd accepts a weight and a table log of up to `HUF_TABLELOG_MAX`
/// = 12 (`huf.h`; checked in `HUF_readStats_body`), and its dictionary builder
/// can emit such a table. Weights 12, 11, ..., 1 sum to 4095, so the inferred
/// last weight is 1 and the longest code is 12 bits.
#[test]
fn build_decoder_accepts_a_twelve_bit_table() {
    let weights: Vec<u8> = (1..=12).rev().collect();
    let mut table = HuffmanTable::new();
    table
        .build_decoder(&direct_weights(&weights))
        .expect("a 12-bit table is within the format's limit");
    assert_eq!(table.max_num_bits, 12);
    assert_eq!(table.packed_decode.len(), 1 << 12);
    // Symbol 0 holds weight 12, the 1-bit code: half the states decode it.
    let ones = table
        .packed_decode
        .iter()
        .filter(|&&entry| entry == 1)
        .count();
    assert_eq!(ones, 1 << 11);
}

/// One bit past the limit is refused, both as a weight and as a table log
/// reached through weights that are each within it.
#[test]
fn build_decoder_refuses_a_thirteen_bit_table() {
    let weights: Vec<u8> = (1..=13).rev().collect();
    let mut table = HuffmanTable::new();
    assert!(matches!(
        table.build_decoder(&direct_weights(&weights)),
        Err(HuffmanTableError::WeightBiggerThanMaxNumBits { got: 13 })
    ));

    // 3 * 2^11 = 6144: the table log is 13 and the inferred last weight 12.
    let mut table = HuffmanTable::new();
    assert!(matches!(
        table.build_decoder(&direct_weights(&[12, 12, 12])),
        Err(HuffmanTableError::MaxBitsTooHigh { got: 13 })
    ));
}

#[test]
fn decode_symbol_and_advance_scalar_matches_manual_transition() {
    let table = test_table();
    let initial_state = 1_u64;
    let packed = table.packed_decode[initial_state as usize];
    let entry_num_bits = packed as u8;
    let entry_symbol = (packed >> 8) as u8;
    let mut manual_br =
        BitReaderReversed::<crate::cpu_kernel::ScalarKernel>::new(&[0b10101010, 0b01010101]);
    let expected_new_bits = manual_br.get_bits(entry_num_bits);
    let expected_state = ((initial_state << entry_num_bits) & table.state_mask) | expected_new_bits;

    let mut decoder = HuffmanDecoder {
        table: &table,
        state: initial_state,
    };
    let mut br =
        BitReaderReversed::<crate::cpu_kernel::ScalarKernel>::new(&[0b10101010, 0b01010101]);
    let symbol = decoder.decode_symbol_and_advance(&mut br);

    assert_eq!(symbol, entry_symbol);
    assert_eq!(decoder.state, expected_state);
}

/// The state advance is the kernel's own instruction (`bzhi` where the tier
/// has it, the table's mask elsewhere) and every tier must agree bit for bit,
/// since the stream they decode does not know which one ran. Every kernel the
/// dispatcher can select on this build runs here, not just the first one.
///
/// The state starts nonzero and the entry decodes fewer bits than the table's
/// width, so the masked value is nonzero too: a kernel that masked wrongly
/// would show it.
#[test]
fn every_kernel_advances_the_state_alike() {
    let mut table = test_table();
    // State 3 decoding one bit leaves `(3 << 1) & 0b11 == 0b10` behind, so the
    // mask has something to keep and a kernel that masked wrongly would show.
    table.packed_decode[3] = 1u16 | (u16::from(b'D') << 8);
    let source = [0b10101010, 0b01010101];
    const START: u64 = 3;

    let mut scalar = HuffmanDecoder::new(&table);
    scalar.state = START;
    let mut scalar_br = BitReaderReversed::<crate::cpu_kernel::ScalarKernel>::new(&source);
    let scalar_symbol = scalar.decode_symbol_and_advance(&mut scalar_br);
    assert_ne!(scalar.state, 0, "the masked state must be nonzero");

    /// Run one kernel over the same bits from the same state and compare.
    macro_rules! same_as_scalar {
        ($kernel:ty) => {{
            let mut decoder = HuffmanDecoder::new(&table);
            decoder.state = START;
            let mut reader = BitReaderReversed::<$kernel>::new(&source);
            assert_eq!(
                decoder.decode_symbol_and_advance(&mut reader),
                scalar_symbol,
                "{} decoded another symbol",
                stringify!($kernel)
            );
            assert_eq!(
                decoder.state,
                scalar.state,
                "{} advanced the state differently",
                stringify!($kernel)
            );
        }};
    }

    // A fresh scalar decoder over the same bits must repeat itself: the
    // baseline every tier below is held to, and the one comparison a build
    // with no SIMD tier still runs.
    same_as_scalar!(crate::cpu_kernel::ScalarKernel);
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        feature = "kernel-bmi2"
    ))]
    if std::arch::is_x86_feature_detected!("bmi2") {
        same_as_scalar!(crate::cpu_kernel::Bmi2Kernel);
    }
    #[cfg(all(target_arch = "x86_64", feature = "kernel-avx2"))]
    if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("bmi2") {
        same_as_scalar!(crate::cpu_kernel::Avx2Kernel);
    }
    // The same predicate the kernel selection uses, in full: the tier mixes
    // VBMI2 with AVX2 widths and BMI2 masking, so a CPU that offers VBMI2 while
    // masking any of the rest must not reach this monomorph. It would decode
    // through instructions it does not have.
    #[cfg(all(target_arch = "x86_64", feature = "kernel-vbmi2"))]
    if std::arch::is_x86_feature_detected!("avx512vbmi2")
        && std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512vl")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("bmi2")
        && std::arch::is_x86_feature_detected!("avx2")
    {
        same_as_scalar!(crate::cpu_kernel::Vbmi2Kernel);
    }
    #[cfg(all(target_arch = "aarch64", feature = "kernel-neon"))]
    same_as_scalar!(crate::cpu_kernel::NeonKernel);
    #[cfg(all(target_arch = "aarch64", feature = "kernel-sve", feature = "std"))]
    if std::arch::is_aarch64_feature_detected!("sve") {
        same_as_scalar!(crate::cpu_kernel::SveKernel);
    }
}

/// A failed rebuild must leave the table without a width: the literal decoder
/// trusts a nonzero `max_num_bits` to mean a decode table of `1 << max_num_bits`
/// entries and indexes it unchecked, so a width left over from the previous
/// table (or one set before a later check rejects it) over an emptied table
/// would read past it on the next Treeless section.
#[test]
fn a_failed_rebuild_leaves_the_table_without_a_width() {
    // Two direct weights of 1: a valid 2-bit table.
    let valid = [129u8, 0x11];
    // Three direct weights of 12: their sum needs 13 bits, past the 12 allowed.
    let too_wide = [130u8, 0xCC, 0xC0];

    let mut table = HuffmanTable::new();
    table
        .build_decoder(&valid)
        .expect("two weights of 1 build a table");
    assert_eq!(table.max_num_bits, 2);

    assert!(table.build_decoder(&[]).is_err());
    assert_eq!(
        (
            table.max_num_bits,
            table.state_mask,
            table.packed_decode.len()
        ),
        (0, 0, 0),
        "a rebuild failing on its header leaves the previous width"
    );

    table
        .build_decoder(&valid)
        .expect("two weights of 1 build a table");
    assert!(matches!(
        table.build_decoder(&too_wide),
        Err(HuffmanTableError::MaxBitsTooHigh { got: 13 })
    ));
    assert_eq!(
        (
            table.max_num_bits,
            table.state_mask,
            table.packed_decode.len()
        ),
        (0, 0, 0),
        "a rebuild rejected for its width keeps that width"
    );
}
