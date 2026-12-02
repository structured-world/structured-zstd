//! The lengths of the blocks a matcher's window holds, oldest first.
//!
//! A frame of a few blocks keeps them inline, so a compressor built for one
//! small frame takes no allocation for its window's ledger; a window of more
//! blocks moves them to the heap and stays there, so a reused compressor that
//! once needed the room keeps it.

use alloc::collections::VecDeque;

/// Blocks held without an allocation: a dictionary region and a few blocks.
const INLINE: usize = 8;

/// A queue of block lengths with the operations a window's eviction uses.
#[derive(Default)]
pub(crate) struct BlockLedger {
    /// Ring of the entries while `spilled` is false.
    inline: [usize; INLINE],
    /// Ring index of the oldest inline entry.
    head: usize,
    /// Inline entries held.
    len: usize,
    /// Every entry while `spilled` is true; keeps its room after `clear`.
    spill: VecDeque<usize>,
    spilled: bool,
}

impl BlockLedger {
    /// Drops every entry, keeping any heap room for the next window.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.spill.clear();
        self.spilled = false;
    }

    #[inline]
    pub(crate) fn push_back(&mut self, value: usize) {
        if self.spilled {
            self.spill.push_back(value);
        } else if self.len < INLINE {
            self.inline[(self.head + self.len) % INLINE] = value;
            self.len += 1;
        } else {
            self.spill_and_push(value);
        }
    }

    /// Moves the full inline ring to the heap, then appends `value`.
    #[cold]
    #[inline(never)]
    fn spill_and_push(&mut self, value: usize) {
        self.spill.reserve(2 * INLINE);
        for i in 0..self.len {
            self.spill.push_back(self.inline[(self.head + i) % INLINE]);
        }
        self.spill.push_back(value);
        self.head = 0;
        self.len = 0;
        self.spilled = true;
    }

    #[inline]
    pub(crate) fn pop_front(&mut self) -> Option<usize> {
        if self.spilled {
            return self.spill.pop_front();
        }
        if self.len == 0 {
            return None;
        }
        let value = self.inline[self.head];
        self.head = (self.head + 1) % INLINE;
        self.len -= 1;
        Some(value)
    }

    #[inline]
    #[cfg(any(feature = "ldm", test))]
    pub(crate) fn pop_back(&mut self) -> Option<usize> {
        if self.spilled {
            return self.spill.pop_back();
        }
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.inline[(self.head + self.len) % INLINE])
    }

    /// The newest entry.
    #[inline]
    pub(crate) fn back(&self) -> Option<usize> {
        if self.spilled {
            return self.spill.back().copied();
        }
        if self.len == 0 {
            return None;
        }
        Some(self.inline[(self.head + self.len - 1) % INLINE])
    }

    /// Entries held.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        if self.spilled {
            self.spill.len()
        } else {
            self.len
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The entries, oldest first.
    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> alloc::vec::Vec<usize> {
        if self.spilled {
            return self.spill.iter().copied().collect();
        }
        (0..self.len)
            .map(|i| self.inline[(self.head + i) % INLINE])
            .collect()
    }

    /// A ledger holding `values`, oldest first.
    #[cfg(test)]
    pub(crate) fn from_slice(values: &[usize]) -> Self {
        let mut ledger = Self::default();
        for &value in values {
            ledger.push_back(value);
        }
        ledger
    }

    /// Heap entries this ledger holds room for.
    pub(crate) fn heap_capacity(&self) -> usize {
        self.spill.capacity()
    }
}

impl Clone for BlockLedger {
    fn clone(&self) -> Self {
        Self {
            inline: self.inline,
            head: self.head,
            len: self.len,
            spill: self.spill.clone(),
            spilled: self.spilled,
        }
    }

    /// Reuses this ledger's heap room for `source`'s entries.
    fn clone_from(&mut self, source: &Self) {
        self.inline = source.inline;
        self.head = source.head;
        self.len = source.len;
        self.spill.clone_from(&source.spill);
        self.spilled = source.spilled;
    }
}

#[cfg(test)]
mod tests;
