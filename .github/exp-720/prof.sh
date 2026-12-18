#!/bin/sh
# Where this tree (head) spends time that a base revision does not, on the
# hosted runner's own CPU: counters and per-symbol / per-instruction profiles
# of the one-shot loop on files, x86_64 (x86-64-v3), both arms on the same
# runner, rounds interleaved. Hardware cycles where the VM exposes a PMU, the
# cpu-clock timer otherwise (the log says which). Sample periods are fixed, so
# sample counts compare across arms. Usage: prof.sh <base rev>.
set -eu
base=$1
FRAMES=${FRAMES:-60}
ROUNDS=${ROUNDS:-3}
echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
echo "nproc $(nproc) load $(cut -d' ' -f1-3 /proc/loadavg) kernel $(uname -r)"
export RAW_SKIP=0
echo "RAW_SKIP=$RAW_SKIP"
PERF=$(ls /usr/lib/linux-tools/*/perf | head -n 1)
echo "perf $PERF"
T=$PWD/../prof720
O=$PWD/prof720-out
mkdir -p "$T/s" "$O"
git worktree add -q ../base "$base"
cp zstd/examples/encode_loop_oneshot_z000033.rs ../base/zstd/examples/
curl -sSfL -o "$T/silesia.zip" https://sun.aei.polsl.pl//~sdeor/corpus/silesia.zip
unzip -q "$T/silesia.zip" -d "$T/s"
target=x86_64-unknown-linux-gnu
for arm in head base; do
  dir=.
  [ "$arm" = head ] || dir=../base
  (cd "$dir" && RUSTFLAGS="-C target-cpu=x86-64-v3" cargo build -q --profile bench -p ffi-bench \
    --features dict-builder --target "$target" --target-dir "$T/t-$arm" \
    --example encode_loop_oneshot_z000033)
  cp "$T/t-$arm/$target/release/examples/encode_loop_oneshot_z000033" "$O/bin-$arm"
  rm -rf "$T/t-$arm"
  echo "built $arm ($(git -C "$dir" log --oneline -1))"
done

probe=$("$PERF" stat -x, -e cycles:u true 2>&1 | tail -n 1)
echo "probe $probe"
case "$probe" in
  [0-9]*) ev=cycles:u; period=1000003 ;;
  *) ev=cpu-clock; period=100000 ;;
esac
echo "sample event $ev period $period"

STAT="task-clock,cycles:u,instructions:u,branches:u,branch-misses:u,L1-icache-load-misses:u,iTLB-load-misses:u,L1-dcache-load-misses:u"
for r in $(seq 1 "$ROUNDS"); do
  arms="base head"
  [ $((r % 2)) -eq 1 ] || arms="head base"
  for f in dickens webster mozilla; do
    for level in 1 2 3; do
      for arm in $arms; do
        "$PERF" stat -x, -e "$STAT" -o "$T/st.txt" -- "$O/bin-$arm" "$level" "$FRAMES" "$T/s/$f" bench > /dev/null
        while IFS= read -r line; do
          case "$line" in
            ''|'#'*) ;;
            *) echo "stat $f L$level r$r $arm $line" ;;
          esac
        done < "$T/st.txt"
        for m in TopdownL1 PipelineL1; do
          if "$PERF" stat -x, -M "$m" -o "$T/st.txt" -- "$O/bin-$arm" "$level" "$FRAMES" "$T/s/$f" bench > /dev/null 2>&1; then
            while IFS= read -r line; do
              case "$line" in
                ''|'#'*) ;;
                *) echo "td $m $f L$level r$r $arm $line" ;;
              esac
            done < "$T/st.txt"
          fi
        done
      done
    done
  done
done

for f in dickens webster mozilla; do
  for level in 1 2 3; do
    for arm in base head; do
      data="$T/p-$f-$level-$arm.data"
      "$PERF" record -q -e "$ev" -c "$period" -o "$data" -- "$O/bin-$arm" "$level" "$FRAMES" "$T/s/$f" bench > /dev/null
      "$PERF" report -i "$data" --stdio --no-children -n --sort symbol --percent-limit 0.2 \
        > "$O/report-$f-L$level-$arm.txt" 2>/dev/null
      while IFS= read -r line; do
        case "$line" in
          ''|'#'*) ;;
          *) echo "sym $f L$level $arm $line" ;;
        esac
      done < "$O/report-$f-L$level-$arm.txt"
      "$PERF" annotate -i "$data" --stdio -n > "$O/annotate-$f-L$level-$arm.txt" 2>/dev/null || true
      rm -f "$data"
    done
  done
done
