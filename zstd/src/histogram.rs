//! Shared byte-histogram helpers used by entropy-table builders.
//!
//! Follows the upstream zstd strategy from `zstd/lib/compress/hist.c`:
//! a scalar path for small inputs and a striped counting path for larger inputs.

use core::mem::MaybeUninit;

const PARALLEL_COUNT_THRESHOLD: usize = 1500;
type CountBytesFn = fn(&[u8], &mut MaybeUninit<[usize; 256]>) -> (usize, usize);

#[inline]
fn count_bytes_scalar(data: &[u8], counts: &mut [usize; 256]) -> (usize, usize) {
    counts.fill(0);
    count_bytes_scalar_zeroed(data, counts)
}

#[inline]
fn count_bytes_scalar_zeroed(data: &[u8], counts: &mut [usize; 256]) -> (usize, usize) {
    if data.is_empty() {
        return (0, 0);
    }

    for &byte in data {
        counts[byte as usize] += 1;
    }

    max_symbol_and_largest(counts)
}

/// Writes every one of the 256 counts, so `counts` needs no clearing first.
#[inline(always)]
fn count_bytes_parallel(data: &[u8], counts: &mut MaybeUninit<[usize; 256]>) -> (usize, usize) {
    if data.len() > u32::MAX as usize {
        // The striped counters are u32-based; preserve correctness for
        // oversized inputs by using the scalar usize accumulator.
        return count_bytes_scalar_zeroed(data, counts.write([0; 256]));
    }

    // One array of four stripes, cleared as one region rather than four.
    let mut stripes = [[0u32; 256]; 4];
    let mut index = 0usize;

    // Each word is counted right after it is loaded, the next one loaded ahead
    // of it, as upstream counts (`HIST_count_parallel_wksp`'s `cached`): with
    // all four of a step's words loaded and split first, their sixteen indices
    // were live at once and one of them spilled to the stack every step.
    macro_rules! count_word {
        ($word:expr) => {{
            let word: u32 = $word;
            stripes[0][(word & 0xFF) as usize] += 1;
            stripes[1][((word >> 8) & 0xFF) as usize] += 1;
            stripes[2][((word >> 16) & 0xFF) as usize] += 1;
            stripes[3][(word >> 24) as usize] += 1;
        }};
    }
    // SAFETY (every load below): `index + 4 <= data.len()` where it is read.
    let load = |at: usize| {
        u32::from_le(unsafe { core::ptr::read_unaligned(data.as_ptr().add(at).cast::<u32>()) })
    };
    if data.len() >= 20 {
        let mut cached = load(0);
        index = 4;
        // Four words a step, each step reading at most up to `index + 16`,
        // so the last one ends four bytes short of the end at the latest.
        while index + 16 <= data.len() {
            let word = cached;
            cached = load(index);
            count_word!(word);
            let word = cached;
            cached = load(index + 4);
            count_word!(word);
            let word = cached;
            cached = load(index + 8);
            count_word!(word);
            let word = cached;
            cached = load(index + 12);
            count_word!(word);
            index += 16;
        }
        // The word loaded ahead is not counted yet.
        index -= 4;
    }

    while index < data.len() {
        stripes[0][data[index] as usize] += 1;
        index += 1;
    }

    // A symbol's count is at most `data.len()`, at most `u32::MAX` by the guard
    // above, so its lanes sum in `u32`, and the largest is taken in the same
    // pass, as upstream merges (`HIST_count_parallel_wksp`): an unsigned
    // maximum over the widened counts is several instructions a lane on x86.
    let out = counts.as_mut_ptr().cast::<usize>();
    let mut largest = 0u32;
    for symbol in 0..256 {
        let count =
            stripes[0][symbol] + stripes[1][symbol] + stripes[2][symbol] + stripes[3][symbol];
        largest = largest.max(count);
        // SAFETY: `symbol < 256`, inside the array `counts` points at.
        unsafe { out.add(symbol).write(count as usize) };
    }
    // SAFETY: the loop above wrote all 256 counts.
    let counts = unsafe { counts.assume_init_ref() };
    let max_symbol = counts.iter().rposition(|&count| count != 0).unwrap_or(0);
    (max_symbol, largest as usize)
}

/// Read off the finished counts (upstream zstd `HIST_count_simple`): tracked per
/// symbol, the highest one is a branch per symbol on the alphabet's own gaps.
#[inline(always)]
fn max_symbol_and_largest(counts: &[usize; 256]) -> (usize, usize) {
    let max_symbol = counts.iter().rposition(|&count| count != 0).unwrap_or(0);
    let largest_count = counts[..=max_symbol]
        .iter()
        .fold(0, |largest, &c| largest.max(c));
    (max_symbol, largest_count)
}

/// Counts byte frequencies in `data` and writes them into `counts`.
///
/// Returns `(max_symbol, largest_count)` where:
/// - `max_symbol` is the highest symbol index with non-zero count
/// - `largest_count` is the highest observed frequency
///
/// Uses a scalar path for small buffers and a striped-count path for larger
/// buffers. On AArch64 + `std`, dispatches through a cached SVE2-gated variant when
/// the runtime reports `sve2` support.
pub(crate) fn count_bytes(data: &[u8], counts: &mut [usize; 256]) -> (usize, usize) {
    if data.len() < PARALLEL_COUNT_THRESHOLD {
        return count_bytes_scalar(data, counts);
    }

    // SAFETY: the striped count only ever writes initialised counts, so the
    // array stays initialised through the cast.
    let storage = unsafe { &mut *core::ptr::from_mut(counts).cast::<MaybeUninit<[usize; 256]>>() };
    count_bytes_dispatch()(data, storage)
}

/// [`count_bytes`] into storage nobody cleared, returned initialised: only the
/// scalar path, which counts by increment, zeroes it first (as upstream
/// `HIST_count_simple`); the striped path writes every count anyway.
#[inline]
pub(crate) fn count_bytes_uninit<'a>(
    data: &[u8],
    counts: &'a mut MaybeUninit<[usize; 256]>,
) -> (&'a mut [usize; 256], usize, usize) {
    if data.len() < PARALLEL_COUNT_THRESHOLD {
        let counts = counts.write([0; 256]);
        let (max_symbol, largest) = count_bytes_scalar_zeroed(data, counts);
        return (counts, max_symbol, largest);
    }

    let (max_symbol, largest) = count_bytes_dispatch()(data, counts);
    // SAFETY: the striped count writes all 256 counts.
    (unsafe { counts.assume_init_mut() }, max_symbol, largest)
}

#[cfg(all(feature = "std", target_arch = "aarch64"))]
#[inline]
fn count_bytes_dispatch() -> CountBytesFn {
    static DISPATCH: std::sync::OnceLock<CountBytesFn> = std::sync::OnceLock::new();

    *DISPATCH.get_or_init(|| {
        use crate::cpu_kernel::{CpuLevel, cpu_allows};
        if cpu_allows(CpuLevel::Sve) && std::arch::is_aarch64_feature_detected!("sve2") {
            count_bytes_sve2_wrapper
        } else {
            count_bytes_parallel
        }
    })
}

#[cfg(not(all(feature = "std", target_arch = "aarch64")))]
#[inline]
fn count_bytes_dispatch() -> CountBytesFn {
    count_bytes_parallel
}

#[cfg(all(feature = "std", target_arch = "aarch64"))]
#[inline]
fn count_bytes_sve2_wrapper(data: &[u8], counts: &mut MaybeUninit<[usize; 256]>) -> (usize, usize) {
    // SAFETY: dispatch cache selects this only when runtime detection reports
    // SVE2 support for the current process.
    unsafe { count_bytes_sve2(data, counts) }
}

#[cfg(all(feature = "std", target_arch = "aarch64"))]
#[target_feature(enable = "sve2")]
unsafe fn count_bytes_sve2(data: &[u8], counts: &mut MaybeUninit<[usize; 256]>) -> (usize, usize) {
    // Rust stable does not expose HISTCNT intrinsics yet, so we keep the same
    // striped algorithm while compiling this variant with SVE2 enabled.
    count_bytes_parallel(data, counts)
}

#[cfg(test)]
mod tests;
