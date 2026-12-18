#!/bin/sh
# This tree (head) against a base revision on the same hosted runner, libzstd
# beside them: the fresh-context loop on distinct random frames and the
# one-shot loop (bench mode) on files, raw skip off, x86_64 (x86-64-v3) and
# i686, rounds interleaved with alternating arm order so host variance cancels
# out of the head/base comparison. Hosted runners have no PMU: time is the
# script's own wall clock around each run. Raw lines only; parsed afterwards.
# Usage: ab.sh <base rev>. Env: ROUNDS (default 7).
set -eu
base=$1
ROUNDS=${ROUNDS:-7}
echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
echo "nproc $(nproc) load $(cut -d' ' -f1-3 /proc/loadavg)"
export RAW_SKIP=0
echo "RAW_SKIP=$RAW_SKIP"
T=$PWD/../ab720
mkdir -p "$T/s"
git worktree add -q ../base "$base"
# The base tree runs this tree's one-shot example, whose bench mode an older
# tree may lack; it uses the public API only.
cp zstd/examples/encode_loop_oneshot_z000033.rs ../base/zstd/examples/
curl -sSfL -o "$T/silesia.zip" https://sun.aei.polsl.pl//~sdeor/corpus/silesia.zip
unzip -q "$T/silesia.zip" -d "$T/s"
cp zstd/decodecorpus_files/z000033 "$T/s/z000033"
head -c 1048576 /dev/urandom > "$T/rnd1m"
TARGETS="x86_64-unknown-linux-gnu i686-unknown-linux-gnu"
for target in $TARGETS; do
  flags=
  [ "$target" != x86_64-unknown-linux-gnu ] || flags="-C target-cpu=x86-64-v3"
  for arm in head base; do
    dir=.
    [ "$arm" = head ] || dir=../base
    (cd "$dir" && RUSTFLAGS="$flags" cargo build -q --profile bench -p ffi-bench --features dict-builder \
      --target "$target" --target-dir "$T/t-$arm" \
      --example encode_loop_fresh_z000033 --example encode_loop_oneshot_z000033 --example ffi_encode_loop_z000033)
    for ex in encode_loop_fresh_z000033 encode_loop_oneshot_z000033; do
      cp "$T/t-$arm/$target/release/examples/$ex" "$T/$ex-$arm-$target"
    done
    cp "$T/t-$arm/$target/release/examples/ffi_encode_loop_z000033" "$T/ffi-$target"
    rm -rf "$T/t-$arm"
    echo "built $arm $target ($(git -C "$dir" log --oneline -1))"
  done
done
iters() {
  # About 256 MiB of input per level 1-3 run, a tenth of that at level -1.
  n=$((268435456 / $2))
  case "$1" in
    -1) echo $((n / 10)) ;;
    *) echo "$n" ;;
  esac
}
timed() {
  # $1 label, rest the command; prints the label with the wall time.
  label=$1
  shift
  t0=$(date +%s%N)
  "$@" > "$T/out.txt" 2>&1
  t1=$(date +%s%N)
  echo "$label wall_ns=$((t1 - t0)) $(tail -n 1 "$T/out.txt")"
}
for r in $(seq 1 "$ROUNDS"); do
  arms="base head ffi"
  [ $((r % 2)) -eq 1 ] || arms="head base ffi"
  for target in $TARGETS; do
    tag=${target%%-*}
    for level in -1 1 2 3; do
      for size in 1024 10240; do
        n=$(iters "$level" "$size")
        for arm in $arms; do
          bin="$T/encode_loop_fresh_z000033-$arm-$target"
          [ "$arm" != ffi ] || bin="$T/ffi-$target"
          FRAME_CHUNK=$size timed "rab $tag L$level s$size r$r $arm" "$bin" "$level" "$n" "$T/rnd1m"
        done
      done
    done
    for f in z000033 webster xml dickens mozilla; do
      frames=5
      [ "$(wc -c < "$T/s/$f")" -ge 1048576 ] || frames=4000
      for level in -1 1 2 3; do
        for arm in $arms; do
          bin="$T/encode_loop_oneshot_z000033-$arm-$target"
          [ "$arm" != ffi ] || bin="$T/ffi-$target"
          timed "ab $tag $f L$level r$r $arm" "$bin" "$level" "$frames" "$T/s/$f" bench
        done
      done
    done
  done
done
