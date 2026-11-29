//! Regression coverage for `decode_literals_zerocopy` on
//! truncated / corrupt payloads: every branch must return a
//! structured error instead of panicking on out-of-bounds
//! slice indexing. Hit each `*[..n]` / `*[0]` index in the
//! function with a payload one byte short of what the header
//! declares.
//
// Tests live in a separate module so the broader `burst_gate_tests`
// module's helpers don't have to depend on truncated-input
// builders.
use super::{LiteralsView, decode_literals_zerocopy};
use crate::blocks::literals_section::{LiteralsSection, LiteralsSectionType};
use crate::cpu_kernel::detect_cpu_kernel;
use crate::decoding::scratch::HuffmanScratch;
use alloc::vec::Vec;

fn raw_section(regen: u32) -> LiteralsSection {
    LiteralsSection {
        ls_type: LiteralsSectionType::Raw,
        regenerated_size: regen,
        compressed_size: None,
        num_streams: None,
    }
}

fn rle_section(regen: u32) -> LiteralsSection {
    LiteralsSection {
        ls_type: LiteralsSectionType::RLE,
        regenerated_size: regen,
        compressed_size: None,
        num_streams: None,
    }
}

fn fresh_scratch() -> HuffmanScratch {
    HuffmanScratch::new()
}

#[test]
fn raw_truncated_source_returns_error_no_panic() {
    // Header claims 10 raw literal bytes, source carries 3.
    // Indexing `source[0..10]` would panic; the fix must turn
    // it into a structured DecompressLiteralsError.
    let section = raw_section(10);
    let source: [u8; 3] = [1, 2, 3];
    let mut target: Vec<u8> = Vec::new();
    let mut scratch = fresh_scratch();
    let result = decode_literals_zerocopy(
        &section,
        &mut scratch,
        None,
        &source,
        source.len(),
        true,
        &mut target,
        detect_cpu_kernel(),
    );
    assert!(
        result.is_err(),
        "truncated raw source must error, not panic; got {:?}",
        result.map(|_| ())
    );
}

#[test]
fn rle_empty_source_returns_error_no_panic() {
    // RLE section needs at least one source byte (the fill byte).
    // Indexing `source[0]` on an empty slice would panic.
    let section = rle_section(10);
    let source: [u8; 0] = [];
    let mut target: Vec<u8> = Vec::new();
    let mut scratch = fresh_scratch();
    let result = decode_literals_zerocopy(
        &section,
        &mut scratch,
        None,
        &source,
        source.len(),
        true,
        &mut target,
        detect_cpu_kernel(),
    );
    assert!(
        result.is_err(),
        "empty RLE source must error, not panic; got {:?}",
        result.map(|_| ())
    );
}

#[test]
fn compressed_truncated_source_returns_error_no_panic() {
    // Header claims compressed_size = 10 but the source carries 3 bytes.
    // Slicing `source[0..10]` for a Compressed/Treeless section would
    // panic (decoder DoS on truncated input); the fix must turn it into
    // a structured DecompressLiteralsError, matching the Raw/RLE paths.
    let section = LiteralsSection {
        ls_type: LiteralsSectionType::Compressed,
        regenerated_size: 5,
        compressed_size: Some(10),
        num_streams: Some(1),
    };
    let source: [u8; 3] = [1, 2, 3];
    let mut target: Vec<u8> = Vec::new();
    let mut scratch = fresh_scratch();
    let result = decode_literals_zerocopy(
        &section,
        &mut scratch,
        None,
        &source,
        10,
        true,
        &mut target,
        detect_cpu_kernel(),
    );
    // Pin the EXACT contract: a truncated Compressed section must report
    // MissingBytesForLiterals with the precise got/needed, not just "some
    // error" (a weaker is_err() would also pass on MissingNumStreams /
    // UninitializedHuffmanTable, missing the real regression).
    assert!(
        matches!(
            &result,
            Err(
                crate::decoding::errors::DecompressLiteralsError::MissingBytesForLiterals {
                    got: 3,
                    needed: 10,
                }
            )
        ),
        "truncated compressed source must report MissingBytesForLiterals, got {:?}",
        result.map(|_| ())
    );
}

/// Decode a compressed literals section whose Huffman description is two
/// direct weights (symbols 0 and 1, one bit each) followed by `streams`;
/// the number of literals it produced.
fn decode_two_symbol_section(
    regen: u32,
    num_streams: u8,
    streams: &[u8],
) -> Result<usize, crate::decoding::errors::DecompressLiteralsError> {
    let mut source = alloc::vec![0x80, 0x10];
    source.extend_from_slice(streams);
    let mut target: Vec<u8> = Vec::new();
    let mut scratch = fresh_scratch();
    let section = LiteralsSection {
        ls_type: LiteralsSectionType::Compressed,
        regenerated_size: regen,
        compressed_size: Some(source.len() as u32),
        num_streams: Some(num_streams),
    };
    decode_literals_zerocopy(
        &section,
        &mut scratch,
        None,
        &source,
        source.len(),
        true,
        &mut target,
        detect_cpu_kernel(),
    )
    .map(|view| view.len)
}

/// A Huffman stream whose last byte is zero has no end marker: the section is
/// refused as `ExtraPadding` (the count a bit-by-bit marker search gives up
/// at), in the single-stream decode and in each of the four streams.
#[test]
fn a_stream_ending_in_a_zero_byte_is_refused() {
    use crate::decoding::errors::DecompressLiteralsError;
    // Eight one-bit symbols then the marker: decodes.
    let one = decode_two_symbol_section(8, 1, &[0xA5, 0x01]);
    assert!(
        matches!(one, Ok(8)),
        "valid stream must decode, got {one:?}"
    );
    let one = decode_two_symbol_section(8, 1, &[0xA5, 0x00]);
    assert!(
        matches!(
            one,
            Err(DecompressLiteralsError::ExtraPadding { skipped_bits: 9 })
        ),
        "single stream ending in zero must be refused, got {one:?}"
    );
    // Four one-byte streams (the jump table gives the first three sizes),
    // each in turn ending in zero.
    let jumps = [1, 0, 1, 0, 1, 0];
    for zero in 0..4 {
        let mut streams = jumps.to_vec();
        let mut bodies = [0x0Fu8; 4];
        bodies[zero] = 0;
        streams.extend_from_slice(&bodies);
        let four = decode_two_symbol_section(8, 4, &streams);
        assert!(
            matches!(
                four,
                Err(DecompressLiteralsError::ExtraPadding { skipped_bits: 9 })
            ),
            "stream {zero} ending in zero must be refused, got {four:?}"
        );
    }
}

#[test]
fn rle_view_excludes_pre_existing_target_bytes() {
    // Even if the caller forgot to clear `target`, the returned
    // LiteralsView::data must point only at the bytes this call
    // produced. The API hardening (`&target[base..]`) is what
    // makes this hold.
    let mut target: Vec<u8> = Vec::from([0xAA, 0xBB, 0xCC]);
    let section = rle_section(4);
    let source: [u8; 1] = [0x42];
    let mut scratch = fresh_scratch();
    let view = decode_literals_zerocopy(
        &section,
        &mut scratch,
        None,
        &source,
        source.len(),
        true,
        &mut target,
        detect_cpu_kernel(),
    )
    .expect("RLE with valid source must succeed");
    assert_eq!(view.len, 4, "literal count must match regen_size");
    assert!(
        view.data[..view.len].iter().all(|&b| b == 0x42),
        "view must contain only the newly-RLE-expanded bytes, got {:?}",
        &view.data[..view.len]
    );
    // The copiers read past the literals, so the view carries that much more
    // readable room; the literals themselves end at `len`.
    assert!(
        view.data.len() >= view.len + crate::WILDCOPY_OVERLENGTH,
        "view must carry the copiers' read slack, got {} for {} literals",
        view.data.len(),
        view.len
    );
    // Silence unused-warning if the compiler ever strips
    // LiteralsView fields — read bytes_used too.
    let _ = LiteralsView {
        data: view.data,
        len: view.len,
        bytes_used: view.bytes_used,
    };
}
