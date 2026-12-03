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
