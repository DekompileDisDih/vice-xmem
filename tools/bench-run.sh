#!/bin/bash
# Automated in-world FPS benchmark pipeline for VIctory-xmem.
# Usage: ./tools/bench-run.sh <label> [VAR=value ...]
# Example: ./tools/bench-run.sh lod-rt-off VICTORY_LOD_SCALE=0.25 VICTORY_SMALL_CULL=5.0 VICTORY_BVH_BUILDER=0
set -euo pipefail
root=$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)
label=${1:?usage: bench-run.sh <label> [VAR=value ...]}
shift
log=$root/local/run/last.log
out=$root/local/bench-results.tsv

pkill -f '[v]ictory.exe' 2>/dev/null || true
sleep 1

# Launch game in background (set EXE=.../diag/victory.exe for diagnostics profile)
"$root/run.sh" play "$@" >/dev/null 2>&1 &
pid=$!
cleanup() {
  pkill -f '[v]ictory.exe' 2>/dev/null || true
  kill "$pid" 2>/dev/null || true
}
trap cleanup EXIT

# Wait for new log to appear and SettingsProfileSettings to load
sleep 5
for _ in $(seq 60); do
  if [ -f "$log" ] && sed 's/\x1b\[[0-9;]*m//g' "$log" | grep -aq "SettingsProfileSettings"; then
    break
  fi
  sleep 1
done
sleep 8

# Enter the world by hand; sampling starts once draws > 2000.
echo "Enter the world; waiting for gameplay..."

# Wait for in-world (draws > 2000) and then let it settle for 15s, collecting 3 samples
samples=()
in_world=0
for _ in $(seq 120); do
  line=$(sed 's/\x1b\[[0-9;]*m//g' "$log" | grep -a "stats: frame " | tail -1 || true)
  if [ -n "$line" ]; then
    draws=$(echo "$line" | sed -n 's/.*draws=\([0-9.]*\).*/\1/p')
    if [ -n "$draws" ] && awk "BEGIN{exit !($draws > 2000)}"; then
      if (( in_world == 0 )); then
        in_world=1
        sleep 12
        continue
      fi
      ts=$(echo "$line" | awk '{print $1}')
      if [[ " ${samples[*]} " != *" $ts "* ]]; then
        samples+=("$ts")
        fps=$(echo "$line" | sed -n 's/.*fps=\([0-9.]*\).*/\1/p')
        fms=$(echo "$line" | sed -n 's/.*frame_ms=\([0-9.]*\).*/\1/p')
        prep=$(echo "$line" | sed -n 's/.*preparing_ms=\([0-9.]*\).*/\1/p')
        gpuw=$(echo "$line" | sed -n 's/.*gpu_wait_ms=\([0-9.]*\).*/\1/p')
        busy=$(cat /sys/class/drm/card*/device/gpu_busy_percent 2>/dev/null | head -1 || echo "?")
        echo "sample ${#samples[@]}/3: fps=$fps frame_ms=$fms draws=$draws prep=$prep gpu_wait=$gpuw gpu_busy=$busy%"
        last_fps=$fps; last_fms=$fms; last_draws=$draws; last_prep=$prep; last_gpuw=$gpuw; last_busy=$busy
      fi
      (( ${#samples[@]} >= 3 )) && break
    fi
  fi
  sleep 2
done

# Capture an in-world screenshot for visual verification before shutting down
shot_dir=$root/local/bench-shots
mkdir -p "$shot_dir"
shot=$shot_dir/${label}.png
if command -v grim >/dev/null 2>&1 && [ -n "${WAYLAND_DISPLAY:-}" ]; then
  grim "$shot" 2>/dev/null && echo "SHOT: $shot" || echo "SHOT: failed"
fi

if (( ${#samples[@]} == 0 )); then
  echo "FAIL: did not reach in-world steady state" >&2
  exit 1
fi

[ -f "$out" ] || printf 'timestamp\tlabel\tfps\tframe_ms\tdraws\tprep_ms\tgpu_wait_ms\tgpu_busy\targs\n' > "$out"
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
  "$(date '+%F %T')" "$label" "$last_fps" "$last_fms" "$last_draws" "$last_prep" "$last_gpuw" "$last_busy" "$*" >> "$out"
echo "SAVED: $label -> fps=$last_fps frame_ms=$last_fms draws=$last_draws gpu_busy=$last_busy%"
