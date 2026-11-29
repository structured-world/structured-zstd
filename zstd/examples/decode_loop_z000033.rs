//! Standalone decode-loop binary for clean perf-record profiles.
//! Decodes the in-tree z000033 corpus (or a user-provided file) in a tight
//! loop after one-time FFI encoding at the given level. N iters of
//! `decode_all`, no criterion overhead, no per-iter encode: pure decoder
//! hot path. The random LCG synthetic source is opt-in via the `synthetic`
//! arg only.
//!
//! Build: cargo build --profile flamegraph -p structured-zstd \
//!          --example decode_loop_z000033 --features dict-builder
//! Run:   perf record -F 999 -g --call-graph dwarf,16384 -- \
//!          target/flamegraph/examples/decode_loop_z000033 3 50000

use std::env;

use structured_zstd::WILDCOPY_OVERLENGTH;
use structured_zstd::decoding::FrameDecoder;
use zstd::zstd_safe::zstd_sys;

fn main() {
    let args: Vec<String> = env::args().collect();
    let level: i32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let iters: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(50_000);
    let mode: &str = args.get(3).map(|s| s.as_str()).unwrap_or("rust");
    let corpus_path: Option<&str> = args.get(4).map(|s| s.as_str());
    // 6th arg, comma-separated encode options: "checksum" sets
    // content_checksum_flag = 1 so the decode loop exercises the post-decode
    // XXH64 verify pass; "ldm" turns on long-distance matching. The
    // benchmark's `level_<N>_*_ldm` decode cells read frames with both, so
    // reproduce one with `checksum,ldm`. "exact" decodes into a buffer of
    // exactly the content size, as a caller that knows it allocates, with no
    // room past it for either decoder's wide copies.
    let options: Vec<&str> = args.get(5).map_or(Vec::new(), |s| s.split(',').collect());
    let checksum = options.contains(&"checksum");
    let ldm = options.contains(&"ldm");
    let exact = options.contains(&"exact");
    // "ours" decodes the frame our encoder writes (one standalone frame, as
    // `compress_independent_frame` emits per block) instead of libzstd's.
    let ours = options.contains(&"ours");

    // Source resolution. This example is named after the `z000033` corpus,
    // so an explicit path or the in-tree corpus is the contract. The LCG
    // synthetic is RANDOM (≈incompressible → mostly RAW blocks → a trivial,
    // unrepresentative decode workload), so it is NEVER substituted silently:
    // a missing corpus fails loudly, and synthetic is opt-in via the
    // `synthetic` arg (case-insensitive). (A silent fallback here previously
    // masked a missing corpus and produced ~30 GB/s "decode" numbers that hid
    // the real gap.)
    let src: Vec<u8> = match corpus_path {
        // Case-insensitive so `Synthetic` / `SYNTHETIC` hit the opt-in source
        // rather than being treated as a (missing) file path.
        Some(arg) if arg.eq_ignore_ascii_case("synthetic") => {
            eprintln!(
                "decode_loop_z000033: WARNING — using the random LCG synthetic \
                 source; decode timings are NOT representative of z000033 \
                 (random data decodes as RAW blocks)."
            );
            let n = 1_048_576usize;
            let mut src = Vec::with_capacity(n);
            let mut state: u64 = 0x517cc1b727220a95;
            while src.len() < n {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                src.push((state >> 56) as u8);
            }
            src
        }
        Some(path) => std::fs::read(path).expect("read corpus file"),
        None => {
            // Default to the in-tree z000033 this example is named after.
            // Follow the same resolution order as the benchmarks (see
            // `zstd/benches/support/mod.rs`): explicit env var first, then
            // the cargo-driven manifest dir, then cwd-relative locations
            // (repo root / `zstd/`). Fail loudly if absent — never silently
            // synthesize.
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(explicit) = std::env::var("STRUCTURED_ZSTD_BENCH_CORPUS_PATH") {
                let trimmed = explicit.trim();
                if !trimmed.is_empty() {
                    candidates.push(std::path::PathBuf::from(trimmed));
                }
            }
            if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
                candidates.push(
                    std::path::PathBuf::from(manifest_dir).join("decodecorpus_files/z000033"),
                );
            }
            candidates.push(std::path::PathBuf::from("zstd/decodecorpus_files/z000033"));
            candidates.push(std::path::PathBuf::from("decodecorpus_files/z000033"));
            candidates
                .iter()
                .find_map(|p| std::fs::read(p).ok())
                .unwrap_or_else(|| {
                    panic!(
                        "decode_loop_z000033: corpus z000033 not found via env vars or in \
                         {candidates:?}; pass an explicit path as arg 4, or `synthetic` to \
                         opt into the random LCG fallback"
                    )
                })
        }
    };
    let n = src.len();

    // FFI encode once at requested level.
    let dst_cap = unsafe { zstd_sys::ZSTD_compressBound(src.len()) };
    let mut compressed: Vec<u8> = vec![0u8; dst_cap];
    let written = if checksum || ldm {
        // ZSTD_compress2 honours CCtx params, the checksum and LDM flags.
        let cctx = unsafe { zstd_sys::ZSTD_createCCtx() };
        assert!(!cctx.is_null(), "ZSTD_createCCtx failed");
        unsafe {
            zstd_sys::ZSTD_CCtx_setParameter(
                cctx,
                zstd_sys::ZSTD_cParameter::ZSTD_c_compressionLevel,
                level,
            );
            zstd_sys::ZSTD_CCtx_setParameter(
                cctx,
                zstd_sys::ZSTD_cParameter::ZSTD_c_checksumFlag,
                i32::from(checksum),
            );
            zstd_sys::ZSTD_CCtx_setParameter(
                cctx,
                zstd_sys::ZSTD_cParameter::ZSTD_c_enableLongDistanceMatching,
                i32::from(ldm),
            );
        }
        let w = unsafe {
            zstd_sys::ZSTD_compress2(
                cctx,
                compressed.as_mut_ptr() as *mut core::ffi::c_void,
                dst_cap,
                src.as_ptr() as *const core::ffi::c_void,
                src.len(),
            )
        };
        unsafe { zstd_sys::ZSTD_freeCCtx(cctx) };
        w
    } else {
        unsafe {
            zstd_sys::ZSTD_compress(
                compressed.as_mut_ptr() as *mut core::ffi::c_void,
                dst_cap,
                src.as_ptr() as *const core::ffi::c_void,
                src.len(),
                level,
            )
        }
    };
    assert_eq!(
        unsafe { zstd_sys::ZSTD_isError(written) },
        0,
        "encode failed"
    );
    compressed.truncate(written);
    // Our encoder with the same options libzstd took above: the level, the
    // checksum flag, and long-distance matching when `ldm` asks for it.
    let rust_compressor = || {
        use structured_zstd::encoding::{CompressionLevel, CompressionParameters, FrameCompressor};
        let mut compressor: FrameCompressor = FrameCompressor::new(CompressionLevel::Level(level));
        if ldm {
            let params = CompressionParameters::builder(CompressionLevel::Level(level))
                .enable_long_distance_matching(true)
                .build()
                .expect("level with long-distance matching");
            compressor.set_parameters(&params);
        }
        compressor.set_content_checksum(checksum);
        compressor
    };
    if ours {
        rust_compressor().compress_independent_frame_into(&src, &mut compressed);
    }
    let written = compressed.len();
    eprintln!(
        "frame by {}, last bytes {:02x?}",
        if ours { "structured-zstd" } else { "libzstd" },
        &compressed[written.saturating_sub(8)..]
    );
    eprintln!(
        "encoded {} bytes → {} bytes at level {}",
        src.len(),
        written,
        level
    );
    eprintln!(
        "FHD byte4=0x{:02x}, content_checksum_flag (bit 2) = {}",
        compressed[4],
        (compressed[4] >> 2) & 1
    );

    let mut target = vec![0u8; if exact { n } else { n + WILDCOPY_OVERLENGTH }];
    // Pre-touch pages so first iter doesn't pay anon-fault cost.
    for chunk in target.chunks_mut(4096) {
        chunk[0] = 0;
    }
    eprintln!("starting {} decode iters in mode {}", iters, mode);
    let start = std::time::Instant::now();
    let mut total = 0usize;
    match mode {
        "enc-rust" => {
            // The encode side of the same frames: one reused compressor, one
            // reused output buffer, a standalone frame per call.
            let mut compressor = rust_compressor();
            let mut out = Vec::new();
            for _ in 0..iters {
                compressor.compress_independent_frame_into(std::hint::black_box(&src), &mut out);
                total = total.wrapping_add(out.len());
            }
        }
        "enc-ffi" => {
            let cctx = unsafe { zstd_sys::ZSTD_createCCtx() };
            assert!(!cctx.is_null(), "ZSTD_createCCtx failed");
            unsafe {
                zstd_sys::ZSTD_CCtx_setParameter(
                    cctx,
                    zstd_sys::ZSTD_cParameter::ZSTD_c_compressionLevel,
                    level,
                );
                zstd_sys::ZSTD_CCtx_setParameter(
                    cctx,
                    zstd_sys::ZSTD_cParameter::ZSTD_c_checksumFlag,
                    i32::from(checksum),
                );
                zstd_sys::ZSTD_CCtx_setParameter(
                    cctx,
                    zstd_sys::ZSTD_cParameter::ZSTD_c_enableLongDistanceMatching,
                    i32::from(ldm),
                );
            }
            let mut out = vec![0u8; dst_cap];
            for _ in 0..iters {
                let w = unsafe {
                    zstd_sys::ZSTD_compress2(
                        cctx,
                        out.as_mut_ptr() as *mut core::ffi::c_void,
                        dst_cap,
                        std::hint::black_box(src.as_ptr()) as *const core::ffi::c_void,
                        src.len(),
                    )
                };
                assert_eq!(unsafe { zstd_sys::ZSTD_isError(w) }, 0, "ZSTD_compress2");
                total = total.wrapping_add(w);
            }
            unsafe { zstd_sys::ZSTD_freeCCtx(cctx) };
        }
        "ffi" => {
            // Reuse one DCtx to mirror the c_ffi compare_ffi arm. RAII
            // guard ensures `ZSTD_freeDCtx` runs even if the per-iter
            // `assert_eq!` below panics on a corrupted fixture.
            struct DCtxGuard(*mut zstd_sys::ZSTD_DCtx_s);
            impl Drop for DCtxGuard {
                fn drop(&mut self) {
                    unsafe { zstd_sys::ZSTD_freeDCtx(self.0) };
                }
            }
            let dctx = DCtxGuard(unsafe { zstd_sys::ZSTD_createDCtx() });
            assert!(!dctx.0.is_null(), "ZSTD_createDCtx failed");
            for _ in 0..iters {
                let wrote = unsafe {
                    zstd_sys::ZSTD_decompressDCtx(
                        dctx.0,
                        target.as_mut_ptr() as *mut _,
                        target.len(),
                        std::hint::black_box(compressed.as_ptr() as *const _),
                        compressed.len(),
                    )
                };
                assert_eq!(
                    unsafe { zstd_sys::ZSTD_isError(wrote) },
                    0,
                    "ZSTD_decompressDCtx"
                );
                total = total.wrapping_add(wrote);
            }
        }
        "stream" => {
            // Streaming decode path: `StreamingDecoder` is backed by the
            // wrapping `RingBuffer` (the `source=rust_stream` dashboard arm),
            // distinct from `decode_all`'s flat/UserSlice backend.
            use std::io::Read as _;
            use structured_zstd::decoding::StreamingDecoder;
            let mut sink = Vec::with_capacity(n + WILDCOPY_OVERLENGTH);
            for _ in 0..iters {
                sink.clear();
                let mut decoder =
                    StreamingDecoder::new(std::hint::black_box(compressed.as_slice()));
                decoder.read_to_end(&mut sink).expect("stream decode");
                total = total.wrapping_add(sink.len());
            }
        }
        "read" => {
            // `Read::read` into a 64 KiB buffer: output handed over block by
            // block from the decode buffer, the path `read_to_end`'s direct
            // decode of a sized frame bypasses.
            use std::io::Read as _;
            use structured_zstd::decoding::StreamingDecoder;
            let mut buf = vec![0u8; 1 << 16];
            for _ in 0..iters {
                let mut decoder =
                    StreamingDecoder::new(std::hint::black_box(compressed.as_slice()));
                loop {
                    let n = decoder.read(&mut buf).expect("stream decode");
                    if n == 0 {
                        break;
                    }
                    total = total.wrapping_add(n);
                }
            }
        }
        _ => {
            let mut decoder = FrameDecoder::new();
            for _ in 0..iters {
                let wrote = decoder
                    .decode_all(std::hint::black_box(&compressed), &mut target)
                    .expect("decode_all");
                total = total.wrapping_add(wrote);
            }
        }
    }
    let elapsed = start.elapsed();
    eprintln!(
        "decoded {} iters, {} total bytes, {:?} wall, {:.0} ns/iter ({})",
        iters,
        total,
        elapsed,
        elapsed.as_nanos() as f64 / iters as f64,
        mode
    );
}
