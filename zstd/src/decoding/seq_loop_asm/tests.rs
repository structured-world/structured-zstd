//! Counts the assembly loop's exits, so the per-tier decode tests in
//! `decoding::tier_tests` can tell the loop ran rather than infer it from the
//! CPU tier and the stream's length.

use crate::cpu_kernel::CpuKernelTag;

std::thread_local! {
    /// Passes of the loop on this thread that ended `Done`, `Boundary` and
    /// `Pending`.
    static EXITS: core::cell::Cell<[u64; 3]> = const { core::cell::Cell::new([0; 3]) };
    /// The entry form the loop takes on this thread in place of the CPU's
    /// (`true` for the words).
    static FORM: core::cell::Cell<Option<bool>> = const { core::cell::Cell::new(None) };
}

/// The entry form a test forced on this thread, if any (`true` for words).
pub(in crate::decoding) fn forced_words() -> Option<bool> {
    FORM.with(core::cell::Cell::get)
}

/// Runs `f` once per entry form for the AVX2 kernel, the one whose loop has
/// both, with the loop forced to it (named in `f`'s argument); once for any
/// other kernel. Whichever form the CPU would choose, both are decoded.
pub(in crate::decoding) fn for_each_entry_form(kernel: CpuKernelTag, mut f: impl FnMut(&str)) {
    if kernel != CpuKernelTag::Avx2 {
        return f("-");
    }
    for (form, name) in [(false, "pointers"), (true, "words")] {
        FORM.with(|c| c.set(Some(form)));
        f(name);
    }
    FORM.with(|c| c.set(None));
}

/// Counts one pass by the assembly's status (0 done, 1 boundary, 2 pending).
pub(super) fn count_exit(status: usize) {
    EXITS.with(|exits| {
        let mut counts = exits.get();
        counts[status.min(2)] += 1;
        exits.set(counts);
    });
}

/// The exit counts on this thread so far.
pub(in crate::decoding) fn exits() -> [u64; 3] {
    EXITS.with(|exits| exits.get())
}

/// Asserts that since `before` the loop ran blocks to their end and never
/// stopped at the stream's start. The loop runs a block's every sequence,
/// its window stopping at the stream's first byte, so an entered block of a
/// valid frame ends `Done` or with its last sequence handed to Rust (a match
/// over 255 bytes, a dictionary match at the output's end); `Boundary` is
/// left for a corrupt stream.
pub(in crate::decoding) fn assert_loop_ran_since(before: [u64; 3], shape: usize) {
    let after = exits();
    assert!(
        after[0] + after[2] > before[0] + before[2],
        "shape {shape}: the assembly loop never ran \
         (exits before {before:?}, after {after:?})"
    );
    assert_eq!(
        after[1], before[1],
        "shape {shape}: the assembly loop stopped at the stream's start on a valid frame \
         (exits before {before:?}, after {after:?})"
    );
}

/// Whether the kernels include AVX2, the one whose loop is the assembly; says
/// so when they do not, so a host that skips the loop's checks shows it.
pub(in crate::decoding) fn assembly_runs(kernels: &[CpuKernelTag]) -> bool {
    let runs = kernels.contains(&CpuKernelTag::Avx2);
    if !runs {
        std::eprintln!("no AVX2 kernel on this CPU: the assembly loop is not exercised");
    }
    runs
}
