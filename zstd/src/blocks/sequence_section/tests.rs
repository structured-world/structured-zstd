use super::SequencesHeader;
use crate::decoding::errors::SequencesHeaderParseError;

/// RFC 8878 3.1.1.3.2.1: the two low bits of `Symbol_Compression_Modes` are
/// Reserved and must be zero. The modes byte sits at a different offset for
/// each width of `Number_of_Sequences` (one, two and three bytes), and each
/// width must refuse every non-zero reserved value, as upstream's
/// `ZSTD_decodeSeqHeaders` does.
#[test]
fn modes_byte_with_reserved_bits_is_refused_at_every_count_width() {
    // One sequence in each width; the modes byte is the last one.
    let headers: [&[u8]; 3] = [
        &[0x01, 0x00],
        &[0x80, 0x01, 0x00],
        &[0xFF, 0x00, 0x00, 0x00],
    ];
    for header in headers {
        let modes_at = header.len() - 1;
        for reserved in 1u8..=3 {
            let mut bytes = header.to_vec();
            bytes[modes_at] = reserved;
            let err = SequencesHeader::new()
                .parse_from_header(&bytes)
                .expect_err("reserved bits must be refused");
            assert!(
                matches!(err, SequencesHeaderParseError::ReservedBitsSet { got } if got == reserved),
                "{bytes:02x?}: {err:?}"
            );
        }
        // The same header with the reserved bits clear and every mode set
        // to Repeat parses, so the refusal is the reserved bits alone.
        let mut bytes = header.to_vec();
        bytes[modes_at] = 0xFC;
        let read = SequencesHeader::new().parse_from_header(&bytes).unwrap();
        assert_eq!(usize::from(read), bytes.len(), "{bytes:02x?}");
    }
}

/// A two-byte count of zero carries no modes byte, so the byte after the
/// count is not read as one: the header ends after the count. Whatever
/// follows is the block decoder's to refuse, as a sequence-less section must
/// end there.
#[test]
fn zero_sequences_in_two_bytes_reads_no_modes_byte() {
    let mut header = SequencesHeader::new();
    let read = header.parse_from_header(&[0x80, 0x00, 0x03]).unwrap();
    assert_eq!(read, 2);
    assert_eq!(header.num_sequences, 0);
}
