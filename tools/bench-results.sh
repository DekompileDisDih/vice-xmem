#!/bin/bash
# bench_results.txt for a benchmark run: the answers to PortWatch's report
# form that can be known here, and where to find the others.
# usage: bench-results.sh FOLDER rt|nort EXIT_CODE ROOT
dir=$1 rt=$2 code=$3 root=$4
declare -A s
if [ -f "$dir/bench_stats.txt" ]; then
  while IFS='=' read -r k v; do [[ $k =~ ^[a-z0-9_]+$ ]] && s[$k]=$v; done < "$dir/bench_stats.txt"
fi
get() { echo "${s[$1]:-not measured}"; }
if [ -f "$dir/bench_stats.txt" ]; then
  crashes="none in this run"
  played="${VICTORY_BENCH_MINUTES:-5} min"
else
  played="the run did not finish: fill in how long you played"
  if (( code != 0 )); then crashes="yes, the game crashed or was killed (exit code $code); see local/run/last.log"
  else crashes="none seen (the game was closed before the time was up)"; fi
fi
fsr="FSR (FSR 4), on Quality"
if grep -q '^VICTORY_FSR_4K=' "$root/local/attention" 2>/dev/null; then
  fsr="INVALID RUN: FSR 4 was turned off ($(sed -n 's/^VICTORY_FSR_4K=//p' "$root/local/attention"))"
fi
if [ -f "$dir/screenshot.png" ]; then shot="$dir/screenshot.png (${s[width]:-?}x${s[height]:-?})"
else shot="none saved: take one in the world at 4K with the panel showing"; fi
gpu=$(lspci 2>/dev/null | sed -nE 's/.*(VGA compatible controller|3D controller): //p' | paste -sd ';')
cpu=$(sed -nE 's/^model name\s*: //p' /proc/cpuinfo | head -1)
ram=$(awk '/MemTotal/{printf "%.0f GB", $2/1048576}' /proc/meminfo)
os=$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-Linux}")
version=$(git -C "$root" log -1 --format='%h (%cs)' 2>/dev/null)
git -C "$root" diff --quiet HEAD 2>/dev/null || version="$version, with local changes"
if [ -n "${s[route]:-}" ]; then
  route_skip=${s[route_skip]:-30}
  if [ "$route_skip" = 0 ]; then
    measured_note="no route warm-up is left out"
  else
    measured_note="the first ${route_skip} s of the route are left out"
  fi
  route_display=${s[route]}
  if [ "${s[route_status]:-}" = stopped ]; then
    banner="INCOMPLETE: route stopped at ${s[route_stopped_at]:-?} s after start; figures are cut at the stop."
  else
    banner=""
  fi
  # The drive route is experimental: its path and scenes vary between runs.
  if [ "${s[route]}" = drive ]; then
    if [ -n "$banner" ]; then
      banner="$banner
EXPERIMENTAL: drive figures are not comparable; do not submit them."
    else
      banner="EXPERIMENTAL: drive figures are not comparable; do not submit them."
    fi
  fi
elif [ "${s[route_invalid]:-0}" = 1 ] || [ "${s[route_status]:-}" = failed_after_setup ]; then
  measured_note="INVALID RUN: the route failed after setup; the run is not comparable and should not be submitted"
  route_display="none (route failed after setup)"
  banner="INVALID RUN: route failed after setup; do not submit these figures."
elif [ "${s[route_failed]:-0}" = 1 ]; then
  measured_note="the route failed to start; the run is timed as a normal benchmark"
  route_display="none (route failed to start)"
  banner=""
else
  measured_note="the first minute is left out of runs of 2 min or more"
  route_display="none (free roam)"
  banner=""
fi
cat > "$dir/bench_results.txt" <<TXT
PortWatch Lab report: https://portwatch-vi.xyz/lab/#report
Copy each answer into the form. Lines marked "you:" are for you to answer.
$banner

== What you tested ==
Build:    VIctory-xmem  (lobomfz/VIctory-xmem in the list)
PC:       you: add it under "My PC" (up to 3), with:
            Graphics card: ${gpu:-see lspci}
            Processor:     ${cpu:-see lscpu}
            RAM:           $ram
            System:        Linux ($os, kernel $(uname -r))
Version:  ${version:-you: git log -1 in the build folder}

== Your settings ==
Upscaler:     $fsr
Render:       2560x1440 upscaled to a 3840x2160 output
Ray tracing:  $([ "$rt" = rt ] && echo On || echo Off)
Route:        $route_display
Route status: ${s[route_status]:-not applicable}
Route stop:   ${s[route_stopped_at]:-not stopped}${s[route_stopped_at]:+ s after start}
Frame generation, RSR, NIS: none
              you: also check nothing in your driver or desktop adds them
              (AFMF, lsfg-vk, gamescope upscaling).

== How far it got ==
you: Doesn't start / Exe runs / First frame / Main menu / In the world / Playable (you controlled a character)
Time played:  $played
Crashes:      $crashes

== Frame rate (at a 4K output) ==
Average:      $(get average)
Lowest:       $(get lowest)    (slowest whole second)
Highest:      $(get highest)    (quickest whole second)
1% low:       $(get low_1pct)    (for your notes)
Measured:     $(get seconds) s, $(get frames) frames ($measured_note;
              loading screens or menus after it are counted: say so, or run again)
Frame-time log: not made by this benchmark. The form takes PresentMon, CapFrameX or OCAT recordings.

== Memory ==
Video memory used:     $(get vram_gb) GB (peak, this process)
RAM used by the game:  $(get ram_gb) GB (peak working set of the game's process; MangoHud procmem or htop RES to check)
Ran out of video memory: you: did you see heavy stutter, missing textures or a warning?
RAM was full:            you: did the PC slow down and page to disk?

== Graphical fidelity ==
you: compare each part of the picture with the Series X.

== Evidence and notes ==
Screenshot:   $shot
              you: post it in #evidence on PortWatch's Fluxer; the bot reacts to a 4K image. Right-click your
              message -> Copy message link, and paste that into "Screenshot link".
              The game draws its own 3840x2160 output, so no gamescope was used, whatever the screen's size.
Notes:        $([ "$rt" = rt ] && echo "RT on" || echo "RT off") benchmark run of VIctory-xmem ${version}: average $(get average) fps, 1% low $(get low_1pct) fps over $(get seconds) s. FSR 4 Quality, 1440p to 4K, no frame generation, intro movies skipped.
TXT
echo "Benchmark results: $dir/bench_results.txt"
