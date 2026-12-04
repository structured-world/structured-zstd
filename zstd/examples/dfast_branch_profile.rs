//! Branch outcome counts of the double-fast scan for one cell: compress the
//! input `iters` times with a reused compressor, as one frame or, given a
//! chunk size, as one frame per chunk, then print, for each probed scan
//! branch, how often it ran, was taken, and changed outcome.
//!
//! Run: `cargo run --release -p structured-zstd --features
//!        kernel-trace,dict-builder --example dfast_branch_profile --
//!        <level> <iters> <input> [dict] [chunk]`

use structured_zstd::encoding::{CompressionLevel, FrameCompressor, branch_profile};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let level: i32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let iters: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1000);
    let src = std::fs::read(args.get(3).expect("input path")).expect("read input");
    let mut cctx: FrameCompressor = FrameCompressor::new(CompressionLevel::from_level(level));
    if let Some(path) = args.get(4) {
        let dict = std::fs::read(path).expect("read dict");
        cctx.set_dictionary_from_bytes(&dict)
            .expect("dictionary should attach");
    }
    let chunk: usize = args
        .get(5)
        .and_then(|s| s.parse().ok())
        .unwrap_or(src.len())
        .max(1);
    // An empty input is still one (empty) frame per iteration.
    let frames: Vec<&[u8]> = if src.is_empty() {
        vec![&src[..]]
    } else {
        src.chunks(chunk).collect()
    };
    let mut out = Vec::new();
    for _ in 0..iters {
        for frame in &frames {
            cctx.compress_independent_frame_into(frame, &mut out);
        }
    }
    print!("{}", branch_profile::report());
    eprintln!(
        "iterations {iters} frames {} last frame {} bytes",
        u64::from(iters) * frames.len() as u64,
        out.len()
    );
}
