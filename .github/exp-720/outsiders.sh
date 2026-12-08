#!/bin/bash
# Same-host A/B of main against this branch's head, each paired against
# libzstd, on the cells where the dashboard shows main behind libzstd.
# Both compare_ffi binaries are built in this job and run in alternating
# order over three rounds, so every figure comes from one host.
# Usage: outsiders.sh <triple> <criterion regex> <comma-separated levels> <main sha>
set -euo pipefail
triple="$1"
filter="$2"
levels="$3"
main_sha="$4"

echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
echo "family $(grep -m1 'cpu family' /proc/cpuinfo | cut -d: -f2-) model $(grep -m1 '^model[[:space:]]*:' /proc/cpuinfo | cut -d: -f2-) nproc $(nproc)"
echo "head $(git rev-parse HEAD) main $main_sha"

build() {
  (cd "$1" && cargo bench -q -p ffi-bench --bench compare_ffi --target "$triple" --no-run --message-format=json) \
    | jq -r 'select(.executable != null and .target.name == "compare_ffi") | .executable' | tail -1
}

git worktree add -q ../main-tree "$main_sha"
bin_head=$(build .)
bin_main=$(build ../main-tree)

export STRUCTURED_ZSTD_EMIT_REPORT=1
export STRUCTURED_ZSTD_BENCH_LARGE_BYTES=16777216
export STRUCTURED_ZSTD_BENCH_LEVEL_FILTER="$levels"
export STRUCTURED_ZSTD_BENCH_CORPUS_PATH="$PWD/zstd/decodecorpus_files/z000033"
export STRUCTURED_ZSTD_BENCH_ROUNDS=3

run_arm() {
  local arm="$1" bin="$2" round="$3"
  local home
  home=$(mktemp -d)
  CRITERION_HOME="$home" STRUCTURED_ZSTD_BENCH_ROUND="$round" \
    "$bin" --bench --output-format bencher --noplot "$filter" > "arm.txt" 2>&1 || { cat arm.txt; exit 1; }
  rm -rf "$home"
  grep -E '^REPORT_PAIR .* rust_variant=searched ' arm.txt | sed "s/^/arm=$arm round=$round /"
}

for round in 1 2 3; do
  if [ $((round % 2)) -eq 1 ]; then
    run_arm main "$bin_main" "$round"
    run_arm head "$bin_head" "$round"
  else
    run_arm head "$bin_head" "$round"
    run_arm main "$bin_main" "$round"
  fi
done
