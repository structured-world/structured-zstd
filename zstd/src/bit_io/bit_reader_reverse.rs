use crate::cpu_kernel::{CpuKernel, ScalarKernel};
use core::convert::TryInto;
use core::marker::PhantomData;

/// Pre-computed mask table: `BIT_MASK[n]` equals the lower `n` bits set,
/// i.e. `(1u64 << n) - 1` for `n` in `0..=64`. Kept for the tests that verify
/// mask values directly; `mask_lower_bits` computes the mask instead of
/// loading it.
#[cfg(test)]
const BIT_MASK: [u64; 65] = {
    let mut table = [0u64; 65];
    let mut i: u32 = 1;
    while i < 64 {
        table[i as usize] = (1u64 << i) - 1;
        i += 1;
    }
    table[64] = u64::MAX;
    table
};

/// Zstandard encodes some types of data in a way that the data must be read
/// back to front to decode it properly. `BitReaderReversed` provides a
/// convenient interface to do that.
pub struct BitReaderReversed<'s, K: CpuKernel = ScalarKernel> {
    /// Start offset (in bytes) of the 8-byte source window currently
    /// loaded into `bit_container`. Decreases monotonically as bytes
    /// are consumed: `refill` walks it backward toward 0 by
    /// `bits_consumed / 8`, and `bits_remaining()` uses
    /// `index * 8 + (64 - bits_consumed)` to compute how many stream
    /// bits remain. The byte at `source[index]` is the LSB of the
    /// `from_le_bytes` u64 in `bit_container`; the byte at
    /// `source[index + 7]` is the MSB (= the next stream bit at
    /// position 63 of `bit_container`, before any consumption).
    ///
    /// `pub(crate)` so the HUF 4-stream burst hot loop in
    /// `decoding::literals_section_decoder` can run upstream zstd's
    /// `ip[s] -= nb_bytes; bits[s] = MEM_read64(ip[s]) | 1` reload
    /// pattern directly against the byte stream — see
    /// [`Self::bits_consumed`] for the broader rationale.
    pub(crate) index: usize,

    /// How many bits have been consumed from `bit_container`.
    ///
    /// `pub(crate)` so the HUF 4-stream hot loop in
    /// `decoding::literals_section_decoder` can lift the reader state
    /// into a local `bits[4]` register layout (upstream zstd parity with
    /// `huf_decompress.c:HUF_decompress4X1_usingDTable_internal_fast_c_loop`):
    /// inside the burst, all symbol-decode work happens against a
    /// `bits[s]` u64 that fuses the decoder state with pending input
    /// bits, and the field is written back only at the burst boundary.
    /// Outside the burst the field is treated as opaque internal state.
    pub(crate) bits_consumed: u8,

    /// How many bits have been consumed past the end of the input. Will be zero until all the input
    /// has been read.
    extra_bits: usize,

    /// The source data to read from.
    ///
    /// `pub(crate)` — paired with [`Self::index`], the HUF 4-stream
    /// burst hot loop needs direct slice access for the per-iter
    /// upstream zstd-pattern reload (`MEM_read64(source[ip..ip+8])`).
    pub(crate) source: &'s [u8],

    /// The reader doesn't read directly from the source, it reads bits from here, and the container
    /// is "refilled" as it's emptied.
    ///
    /// `pub(crate)` — see [`Self::bits_consumed`] for the rationale.
    pub(crate) bit_container: u64,

    /// Phantom marker for the CPU kernel type parameter `K`. Zero-sized;
    /// drives monomorphisation of methods that route through `K::mask_lower_bits`
    /// without forcing the struct itself to carry runtime kernel state.
    _kernel: PhantomData<K>,
}

impl<'s, K: CpuKernel> BitReaderReversed<'s, K> {
    /// How many bits are left to read by the reader.
    pub fn bits_remaining(&self) -> isize {
        self.index as isize * 8 + (64 - self.bits_consumed as isize) - self.extra_bits as isize
    }

    pub fn new(source: &'s [u8]) -> BitReaderReversed<'s, K> {
        BitReaderReversed {
            index: source.len(),
            bits_consumed: 64,
            source,
            bit_container: 0,
            extra_bits: 0,
            _kernel: PhantomData,
        }
    }

    /// Refill the bit container with up to 64 fresh bits from `source`.
    ///
    /// Hot path (mid-stream, `self.index >= bytes_consumed`) is `#[inline(always)]`
    /// and folds into every caller — three operations: subtract index, mask
    /// off byte-aligned bit count, load 8 bytes. The pre-PR version wore a
    /// blanket `#[cold]` annotation which actively penalised the hot path
    /// (refill fires roughly every 2 sequences during sequence decode, so
    /// it is NOT cold). The rare edge cases — running out of source, going
    /// past the start of the stream, exhausting all useful bits — branch
    /// into the cold `refill_slow` path. Both bodies inline so the reader's
    /// state can stay in registers across the sequence loop.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        let bytes_consumed = self.bits_consumed as usize / 8;
        if cfg!(target_arch = "x86_64") && self.index >= 8 {
            // The live bit count is at most 64, so this input window has
            // room for every possible byte advance, including zero.
            debug_assert!(bytes_consumed <= 8);
            self.index -= bytes_consumed;
            self.bits_consumed &= 7;
            self.bit_container =
                u64::from_le_bytes((&self.source[self.index..][..8]).try_into().unwrap());
        } else if bytes_consumed == 0 {
            return;
        } else if self.index >= bytes_consumed {
            self.index -= bytes_consumed;
            self.bits_consumed &= 7;
            self.bit_container =
                u64::from_le_bytes((&self.source[self.index..][..8]).try_into().unwrap());
        } else {
            self.refill_slow();
        }

        // Assert that at least `56 = 64 - 8` bits are available to read.
        debug_assert!(self.bits_consumed < 8);
    }

    /// Reload an already-initialized sequence reader. ARM and x64 use the
    /// established window bounds; other targets retain the checked reader.
    ///
    /// # Safety
    /// At most 64 bits have been consumed. If `index >= 8`, an eight-byte
    /// window at `source[index..index + 8]` must already be valid. Sequence
    /// initialization establishes this by reading the padding marker; every
    /// subsequent refill only moves the window toward the start of the source.
    #[inline(always)]
    pub(crate) unsafe fn refill_sequence(&mut self) {
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        self.refill();
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            debug_assert!(self.bits_consumed <= 64);
            let bytes_consumed = usize::from(self.bits_consumed) / 8;
            // A zero advance reloads the same window, which is harmless, so x86
            // takes it rather than branch on it, as upstream's
            // `BIT_reloadDStream` does (bitstream.h).
            if cfg!(target_arch = "aarch64") && bytes_consumed == 0 {
                return;
            }
            if self.index >= 8 {
                debug_assert!(
                    self.index
                        .checked_add(8)
                        .is_some_and(|end| end <= self.source.len())
                );
                self.index -= bytes_consumed;
                self.bits_consumed &= 7;
                // SAFETY: the old window was in bounds and it moves backward by
                // at most eight bytes. The index gate prevents underflow.
                self.bit_container = u64::from_le(unsafe {
                    self.source
                        .as_ptr()
                        .add(self.index)
                        .cast::<u64>()
                        .read_unaligned()
                });
            } else {
                self.refill();
            }
        }
    }

    /// Takes over a position kept outside the reader: the eight-byte window
    /// at `index`, `consumed` bits of it read. A window at the stream's start
    /// read past eight bits is held the way [`Self::refill_slow`] holds it,
    /// the read bits shifted out and counted as extra, so every later read
    /// and [`Self::bits_remaining`] see the same stream. More than 64 bits
    /// read (a corrupt stream) leaves an empty container and a negative
    /// remainder.
    // Only the AVX2 assembly sequence loop keeps a position outside the reader.
    #[cfg_attr(
        not(all(
            target_arch = "x86_64",
            feature = "kernel-avx2",
            not(feature = "fuzz-exports")
        )),
        allow(dead_code)
    )]
    pub(crate) fn restore_position(&mut self, index: usize, consumed: u64, container: u64) {
        self.index = index;
        if index == 0 && consumed > 8 {
            self.bit_container = container.checked_shl(consumed as u32).unwrap_or(0);
            self.extra_bits += consumed as usize;
            self.bits_consumed = 0;
        } else {
            debug_assert!(consumed <= 64);
            self.bit_container = container;
            self.bits_consumed = consumed as u8;
        }
    }

    /// Whether the container is the plain eight-byte window
    /// `source[index..index + 8]`, refilled after its last read: a source of
    /// at least eight bytes, and no bits held past the stream's start the
    /// way [`Self::refill_slow`] holds them. A reader in this state can hand
    /// its position to the AVX2 assembly sequence loop, which reloads its
    /// window by the same rule down to the stream's first byte.
    #[cfg_attr(
        not(all(
            target_arch = "x86_64",
            feature = "kernel-avx2",
            not(feature = "fuzz-exports")
        )),
        allow(dead_code)
    )]
    #[inline(always)]
    pub(crate) fn window_is_plain(&self) -> bool {
        self.extra_bits == 0 && self.source.len() >= 8 && self.bits_consumed < 8
    }

    /// End-of-stream refill paths — runs when the next 8-byte window would
    /// underflow the source buffer. Keep it cold but inline: an out-of-line
    /// mutable borrow forces the reader's fields into memory across the
    /// sequence loop, even when this end-of-stream branch is not taken.
    #[cold]
    #[inline(always)]
    fn refill_slow(&mut self) {
        if self.index > 0 {
            // Read the last portion of source into the `bit_container`
            if self.source.len() >= 8 {
                self.bit_container = u64::from_le_bytes((&self.source[..8]).try_into().unwrap());
            } else {
                let mut value = [0; 8];
                value[..self.source.len()].copy_from_slice(self.source);
                self.bit_container = u64::from_le_bytes(value);
            }

            self.bits_consumed -= 8 * self.index as u8;
            self.index = 0;

            self.bit_container <<= self.bits_consumed;
            self.extra_bits += self.bits_consumed as usize;
            self.bits_consumed = 0;
        } else {
            self.bit_container = self
                .bit_container
                .checked_shl(u32::from(self.bits_consumed))
                .unwrap_or(0);
            self.extra_bits += self.bits_consumed as usize;
            self.bits_consumed = 0;
        }
    }

    /// Consumes the end-of-stream marker: the zero bits above the highest set
    /// bit of the last byte, and that bit, in one read, as upstream zstd's
    /// `BIT_initDStream` takes them from the last byte's high bit. Returns
    /// `Err(9)` when the last byte is zero or there is none, the count a
    /// bit-by-bit search gives up at (eight zeros and one more bit).
    #[inline(always)]
    pub(crate) fn skip_padding(&mut self) -> Result<(), i32> {
        match self.source.last() {
            Some(&last) if last != 0 => {
                self.get_bits(last.leading_zeros() as u8 + 1);
                Ok(())
            }
            _ => Err(9),
        }
    }

    /// Read `n` number of bits from the source. Will read at most 56 bits.
    /// If there are no more bits to be read from the source zero bits will be returned instead.
    #[inline(always)]
    pub fn get_bits(&mut self, n: u8) -> u64 {
        if self.bits_consumed + n > 64 {
            self.refill();
        }

        let value = self.peek_bits(n);
        self.consume(n);
        value
    }

    /// Ensure at least `n` bits are available for subsequent unchecked reads.
    /// After calling this, it is safe to call [`get_bits_unchecked`](Self::get_bits_unchecked)
    /// for a combined total of up to `n` bits without individual refill checks.
    ///
    /// `n` must be at most 56.
    #[inline(always)]
    pub fn ensure_bits(&mut self, n: u8) {
        debug_assert!(n <= 56);
        if self.bits_consumed + n > 64 {
            self.refill();
        }
    }

    /// Read `n` bits from the source **without** checking whether a refill is
    /// needed. The caller **must** guarantee enough bits are available (e.g. via
    /// a prior [`ensure_bits`](Self::ensure_bits) call).
    #[inline(always)]
    pub fn get_bits_unchecked(&mut self, n: u8) -> u64 {
        debug_assert!(n <= 56);
        debug_assert!(
            self.bits_consumed + n <= 64,
            "get_bits_unchecked: not enough bits (consumed={}, requested={})",
            self.bits_consumed,
            n
        );
        let value = self.peek_bits(n);
        self.consume(n);
        value
    }

    /// [`Self::get_bits_unchecked`] by shifts alone, as upstream zstd's
    /// `BIT_lookBitsFast`: no mask, so no table load on a loop's dependency
    /// chain. The extra shift by one keeps `n == 0` at zero.
    ///
    /// Same precondition as `get_bits_unchecked`, and fewer than 64 bits
    /// consumed before the call. Only where the container is one register:
    /// with a 32-bit word the masked read is cheaper.
    #[cfg(target_pointer_width = "64")]
    #[inline(always)]
    pub(crate) fn get_bits_by_shifts(&mut self, n: u8) -> u64 {
        debug_assert!(self.bits_consumed < 64 && n <= 56);
        debug_assert!(self.bits_consumed + n <= 64);
        let value = ((self.bit_container << self.bits_consumed) >> 1) >> (63 - n);
        self.consume(n);
        value
    }

    /// Get the next `n` bits from the source without consuming them.
    /// Caller is responsible for making sure that `n` many bits have been refilled.
    ///
    /// Branchless: when `n == 0` the mask is zero so the result is zero
    /// without a dedicated check. `wrapping_shr` avoids a debug-mode
    /// panic when the computed shift equals 64 (which happens legitimately
    /// when `bits_consumed == 0` and `n == 0`).
    #[inline(always)]
    pub fn peek_bits(&mut self, n: u8) -> u64 {
        // n == 0 is valid (branchless no-op); otherwise the caller must
        // guarantee bits_consumed + n <= 64 via ensure_bits / get_bits.
        debug_assert!(
            n == 0 || self.bits_consumed + n <= 64,
            "peek_bits: not enough bits (consumed={}, requested={})",
            self.bits_consumed,
            n
        );
        let shift_by = (64u8 - self.bits_consumed).wrapping_sub(n);
        K::mask_lower_bits(self.bit_container.wrapping_shr(shift_by as u32), n)
    }

    /// Get the next `n1` `n2` and `n3` bits from the source without consuming them.
    /// Caller is responsible for making sure that `sum` many bits have been refilled.
    ///
    /// # Contract
    /// `sum` **must** equal `n1 + n2 + n3`. This is enforced by `debug_assert`
    /// but not checked in release builds for performance.
    ///
    /// Branchless: when all widths are zero the masks are zero, producing (0, 0, 0).
    #[inline(always)]
    pub fn peek_bits_triple(&mut self, sum: u8, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
        debug_assert_eq!(
            u16::from(sum),
            u16::from(n1) + u16::from(n2) + u16::from(n3),
            "peek_bits_triple: sum ({}) must equal n1+n2+n3 ({}+{}+{})",
            sum,
            n1,
            n2,
            n3
        );
        debug_assert!(
            sum == 0 || self.bits_consumed + sum <= 64,
            "peek_bits_triple: not enough bits (consumed={}, requested={})",
            self.bits_consumed,
            sum
        );
        // all_three contains bits like this: |XXXX..XXX111122223333|
        // Where XXX are already consumed bytes, 1/2/3 are bits of the respective value
        // Lower bits are to the right
        let shift_by = (64u8 - self.bits_consumed).wrapping_sub(sum);
        let all_three = self.bit_container.wrapping_shr(shift_by as u32);

        // The kernel was chosen where this decode was dispatched, so the split
        // is the monomorph's own instruction sequence. The reader used to carry
        // the choice as a flag and branch on it here, once per sequence.
        K::extract_triple(all_three, n1, n2, n3)
    }

    /// BMI2-scoped variant of [`Self::peek_bits`]. The whole body executes
    /// in `#[target_feature(enable = "bmi2")]` scope, so `_bzhi_u64`
    /// inlines as a single `bzhi` instruction at the caller site
    /// instead of crossing the `mask_lower_bits_bmi2_impl` CALL
    /// boundary (the issue documented in #279 round 3).
    ///
    /// Use from any caller that is itself `#[target_feature(bmi2)]`-
    /// scoped and has verified the runtime CPU supports BMI2.
    ///
    /// # Safety
    /// Caller MUST ensure BMI2 is available on the running CPU. The
    /// `bzhi` instruction faults with #UD on hardware that does not
    /// advertise BMI2.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "bmi2")]
    #[inline]
    #[allow(dead_code)]
    pub(crate) unsafe fn peek_bits_bmi2(&mut self, n: u8) -> u64 {
        debug_assert!(
            n == 0 || self.bits_consumed + n <= 64,
            "peek_bits_bmi2: not enough bits (consumed={}, requested={})",
            self.bits_consumed,
            n
        );
        let shift_by = (64u8 - self.bits_consumed).wrapping_sub(n);
        core::arch::x86_64::_bzhi_u64(self.bit_container.wrapping_shr(shift_by as u32), n as u32)
    }

    /// Consume `n` bits from the source.
    #[inline(always)]
    pub fn consume(&mut self, n: u8) {
        self.bits_consumed += n;
        debug_assert!(self.bits_consumed <= 64);
    }

    /// Same as calling get_bits three times but slightly more performant.
    ///
    /// Uses a single conditional refill (via [`ensure_bits`](Self::ensure_bits))
    /// instead of unconditionally refilling, avoiding redundant work when the
    /// bit container already holds enough bits.
    #[inline(always)]
    pub fn get_bits_triple(&mut self, n1: u8, n2: u8, n3: u8) -> (u64, u64, u64) {
        // Compute in u16 to avoid u8 overflow (max realistic sum is ~26,
        // but the type system allows up to 3×255).
        let sum_wide = u16::from(n1) + u16::from(n2) + u16::from(n3);
        if sum_wide <= 56 {
            let sum = sum_wide as u8;
            self.ensure_bits(sum);

            let triple = self.peek_bits_triple(sum, n1, n2, n3);
            self.consume(sum);
            return triple;
        }

        (self.get_bits(n1), self.get_bits(n2), self.get_bits(n3))
    }
}

#[cfg(test)]
mod tests;
