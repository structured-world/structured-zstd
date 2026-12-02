use super::{dictionary_describes_frame, repeated_byte};
use alloc::vec;

/// One byte repeated is found at every length, and one other byte anywhere
/// refutes it: in the bytes compared in place, at the seam where the shifted
/// compare takes over, and in its tail. A miss at the seam would call a block
/// RLE that is not, which corrupts the frame.
#[test]
fn a_repeated_byte_is_refuted_by_one_other_byte_anywhere() {
    assert_eq!(repeated_byte(&[]), None);
    for len in [1usize, 2, 15, 16, 17, 18, 31, 64, 300] {
        let same = vec![0x5Au8; len];
        assert_eq!(repeated_byte(&same), Some(0x5A), "len {len}");
        // A single byte stays one byte repeated whatever it is.
        if len < 2 {
            continue;
        }
        for at in 0..len {
            let mut other = same.clone();
            other[at] = 0x5B;
            assert_eq!(repeated_byte(&other), None, "len {len}, other byte at {at}");
        }
    }
}

/// The size question answers for any dictionary a caller can name, including
/// one whose six times does not fit the type.
///
/// The comparison is `src < dict * 6`, and it is public, so nothing stops a
/// caller from passing a `usize` whose sixfold overflows: the multiplication
/// then panics in a debug build and wraps in a release one, and a wrapped
/// product reads as a SMALLER bound than the real one, so a source that is
/// plainly about its dictionary is answered as if it were not. Asked as a
/// division it cannot overflow at all.
#[test]
fn a_dictionary_too_large_to_multiply_still_answers() {
    // Six times this is past `u64::MAX`, so the multiplying form cannot hold
    // the bound it needs to compare against.
    let huge = usize::MAX;
    assert!(
        dictionary_describes_frame(huge, Some(1 << 20)),
        "a megabyte against a dictionary of {huge} bytes is about the dictionary"
    );
    // And the answer stays right on both sides of the real bound, at sizes the
    // multiplying form has no trouble with.
    assert!(dictionary_describes_frame(4096, Some(8192)));
    assert!(!dictionary_describes_frame(4096, Some(1 << 20)));
    // The cutoff itself: a source under six times the dictionary is about it,
    // one at six times exactly is not.
    assert!(dictionary_describes_frame(1 << 20, Some((6 << 20) - 1)));
    assert!(!dictionary_describes_frame(1 << 20, Some(6 << 20)));
    // An empty dictionary describes nothing, and an unknown size leaves the
    // dictionary's own shape as the only thing to go on.
    assert!(!dictionary_describes_frame(0, Some(8192)));
    assert!(dictionary_describes_frame(4096, None));
    assert!(dictionary_describes_frame(4096, Some(u64::MAX)));
}
