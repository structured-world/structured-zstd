#!/bin/sh
# This tree against a base revision on the same hosted runner: the dashboard
# shard (run-benchmarks.sh, i686) for both, rounds interleaved, so host
# variance cancels out of the head/base comparison. Usage: ab.sh <base rev> <levels>
set -eu
base=$1
levels=$2
echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
git worktree add -q ../base "$base"
export STRUCTURED_ZSTD_BENCH_TARGET=i686-gnu
export STRUCTURED_ZSTD_BENCH_TRIPLE=i686-unknown-linux-gnu
export STRUCTURED_ZSTD_BENCH_LEVEL_FILTER="$levels"
for dir in . ../base; do
  (cd "$dir" && cargo bench -q -p ffi-bench --bench compare_ffi --target i686-unknown-linux-gnu --no-run) > build.txt 2>&1 || { cat build.txt; exit 1; }
done
for round in 1 2; do
  for tree in head base; do
    dir=.
    [ "$tree" = base ] && dir=../base
    echo "== r$round $tree $(git -C "$dir" log --oneline -1)"
    (cd "$dir" && STRUCTURED_ZSTD_BENCH_CORPUS_PATH="$PWD/zstd/decodecorpus_files/z000033" \
      bash .github/scripts/run-benchmarks.sh) > out.txt 2>&1 || { cat out.txt; exit 1; }
    grep -E '^REPORT_PAIR stage=decompress' out.txt || true
  done
done
