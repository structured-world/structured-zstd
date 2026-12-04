use super::{BlockLedger, INLINE};
use alloc::collections::VecDeque;

/// Drives the ledger and a `VecDeque` through the same operations across the
/// inline-to-heap move and back through `clear`: every answer must agree, or
/// a window would evict the wrong block length.
#[test]
fn ledger_answers_as_a_deque_across_the_spill() {
    let mut ledger = BlockLedger::default();
    let mut model = VecDeque::new();
    let mut next = 1usize;
    for round in 0..3 {
        // Wrap the inline ring first, then grow past it.
        for _ in 0..INLINE - 2 {
            ledger.push_back(next);
            model.push_back(next);
            next += 1;
        }
        for _ in 0..3 {
            assert_eq!(ledger.pop_front(), model.pop_front());
        }
        for _ in 0..2 * INLINE + round {
            ledger.push_back(next);
            model.push_back(next);
            next += 1;
            assert_eq!(ledger.back(), model.back().copied());
        }
        assert_eq!(ledger.pop_back(), model.pop_back());
        let mut copy = BlockLedger::default();
        copy.clone_from(&ledger);
        while let Some(expected) = model.pop_front() {
            assert_eq!(ledger.pop_front(), Some(expected));
            assert_eq!(copy.pop_front(), Some(expected));
        }
        assert_eq!(ledger.pop_front(), None);
        assert_eq!(ledger.back(), None);
        ledger.clear();
    }
}

/// The count and the entries read the same before and after the move to the
/// heap, and an empty inline ledger has no newest entry to take back.
#[test]
fn length_and_entries_agree_inline_and_spilled() {
    let mut ledger = BlockLedger::default();
    assert_eq!(ledger.pop_back(), None);
    assert!(ledger.is_empty());
    let values: alloc::vec::Vec<usize> = (1..=INLINE + 3).collect();
    for (held, &value) in values.iter().enumerate() {
        ledger.push_back(value);
        assert_eq!(ledger.len(), held + 1);
        assert_eq!(ledger.to_vec(), values[..=held]);
    }
    assert!(
        ledger.heap_capacity() > 0,
        "past the inline room it spilled"
    );
    assert_eq!(ledger.pop_back(), Some(INLINE + 3));
    assert_eq!(ledger.len(), INLINE + 2);
    assert_eq!(ledger.to_vec(), values[..INLINE + 2]);
}

/// A frame of a dictionary region and a few blocks stays inline: a compressor
/// built per frame allocates nothing for its ledger.
#[test]
fn a_few_blocks_take_no_heap_room() {
    let mut ledger = BlockLedger::default();
    for len in 1..=INLINE {
        ledger.push_back(len);
    }
    assert_eq!(ledger.heap_capacity(), 0);
    assert_eq!(ledger.back(), Some(INLINE));
    assert_eq!(ledger.pop_front(), Some(1));
}

/// Cloning an inline ledger into one that spilled before must take the inline
/// entries, not the heap room the destination still holds.
#[test]
fn clone_from_an_inline_ledger_into_a_spilled_one() {
    let mut spilled = BlockLedger::default();
    for len in 1..=2 * INLINE {
        spilled.push_back(len);
    }
    let mut inline = BlockLedger::default();
    inline.push_back(7);
    inline.push_back(9);
    spilled.clone_from(&inline);
    assert_eq!(spilled.back(), Some(9));
    assert_eq!(spilled.pop_front(), Some(7));
    assert_eq!(spilled.pop_front(), Some(9));
    assert_eq!(spilled.pop_front(), None);
}
