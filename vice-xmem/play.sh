#!/bin/bash
# Play with vice-xmem (Valhalla-xmem self-contained launcher, keeps all runtime data in VALHALLA_HOME).
# Defaults: 1920x1080, FSR=1 (Quality), frame generation off, HW_BVH + InlineAHS + Opaque Split +
# Async Compute + unified-memory streaming optimizations ON.
#
#   ./vice-xmem/play.sh                       launch with vice-xmem defaults
#   XOUT=2560x1440 ./vice-xmem/play.sh        override output resolution
#   FSR=0 ./vice-xmem/play.sh                 disable FSR upscaling
#   FG=ml ./vice-xmem/play.sh                 enable AMD ML frame generation
#   ./vice-xmem/play.sh shaders               pre-translate shaders (once, ~1 min; no game window)
#
# Machine-local paths (VALHALLA_HOME, WINE_BIN, WINESERVER_BIN, GAME_EXE, SAVES) can be stored once
# in ~/.config/vice-xmem/local.env (or $VALHALLA_HOME/local.env) using VAR="${VAR:-value}" so CLI
# overrides always win. Unattended runs: SECS=<seconds>, KEYS=<VICTORY_KEYS>, SAVES=<dir>, LOG=<file>.
# Any VICTORY_* variable can be overridden in front of ./vice-xmem/play.sh.
#
# Note: ./run.sh is the upstream VIctory-xmem launcher (uses ./setup.sh + run.conf); kept intact
# for clean upstream merges. Everything here stays outside the repo (docs/asset-policy.md).
set -u
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
# Optional user-local machine config (kept outside the repo per docs/asset-policy.md).
# Use VAR="${VAR:-value}" inside local.env so CLI overrides always win.
_USER_ENV="${XDG_CONFIG_HOME:-$HOME/.config}/vice-xmem/local.env"
[ -f "$_USER_ENV" ] && source "$_USER_ENV"
H="${VALHALLA_HOME:-$(dirname "$REPO")/valhalla-xmem-home}"
case "$(readlink -f "$H")/" in "$REPO"/*) echo "VALHALLA_HOME must be outside the source tree"; exit 1;; esac
mkdir -p "$H"
H="$(cd "$H" && pwd)"
RUNTIME="${VICTORY_RUNTIME_DIR:-$H}"
[ -f "$H/local.env" ] && source "$H/local.env"
# The title's folder: GAME=..., else the first line of $VALHALLA_HOME/game-dir.txt.
[ -z "${GAME:-}" ] && [ -s "$H/game-dir.txt" ] && GAME="$(head -1 "$H/game-dir.txt")"
if [ -z "${GAME:-}" ] || [ ! -f "$GAME/${GAME_EXE:-game.exe}" ]; then
  echo "Title not found: put the path of its folder in $H/game-dir.txt (or GAME=...)"; exit 1
fi
WINE_BIN="${WINE_BIN:-/usr/bin/wine}" WINESERVER_BIN="${WINESERVER_BIN:-/usr/bin/wineserver}"
for t in "$WINE_BIN" "$WINESERVER_BIN"; do [ -x "$t" ] || { echo "$t is missing: install Wine (tested: 11.23)"; exit 1; }; done
[ -f "$RUNTIME/drivers/mesa/lib/libvulkan_radeon.so" ] && [ -f "$RUNTIME/drivers/vkd3d/d3d12core.dll" ] && [ -f "$RUNTIME/bin/victory.exe" ] ||
  { echo "Not built yet: vice-xmem/build.sh drivers, then vice-xmem/build.sh"; exit 1; }
win() { printf 'Z:%s' "${1//\//\\}"; }
if pgrep -f '[v]ictory\.exe run' >/dev/null; then echo "The game is running already."; exit 1; fi

# Wine and the graphics driver. The patched RADV is used by this game only (VK_DRIVER_FILES).
export WINESERVER="$WINESERVER_BIN"
export WINEPREFIX="${PREFIX:-$H/prefix}" WINEDEBUG="${WINEDEBUG:--all}" WINEFSYNC=1 GLIBC_TUNABLES=glibc.pthread.rseq=0
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47,dxil=n,b;winemenubuilder.exe=d'
mkdir -p "$H/data/cache" "$H/data/saves" "$H/data/mesa-cache" "$H/data/vkd3d-cache" "$H/logs"
# The driver description with the path this folder is at now (the folder may move).
printf '{\n    "ICD": {\n        "api_version": "1.4.363",\n        "library_arch": "64",\n        "library_path": "%s"\n    },\n    "file_format_version": "1.0.1"\n}\n' \
  "$RUNTIME/drivers/mesa/lib/libvulkan_radeon.so" > "$H/data/radeon_icd.json"
export VK_DRIVER_FILES="$H/data/radeon_icd.json"
export MESA_SHADER_CACHE_DIR="$H/data/mesa-cache" VKD3D_SHADER_CACHE_PATH="$H/data/vkd3d-cache"
export RADV_PERFTEST="${RADV_PERFTEST-nosam}" DISABLE_LSFGVK=1

# A new prefix the first time; pads through SDL (DualSense/DualShock read as a mapped pad, not raw HID).
if [ ! -f "$WINEPREFIX/system.reg" ]; then
  echo "Making a Wine prefix (once, about a minute) ..."
  WINEDLLOVERRIDES='mscoree,mshtml=d;winemenubuilder.exe=d' "$WINE_BIN" wineboot -u >/dev/null 2>&1
  "$WINE_BIN" reg add 'HKLM\System\CurrentControlSet\Services\winebus' /v DisableHidraw /t REG_DWORD /d 1 /f >/dev/null 2>&1
  "$WINESERVER_BIN" -w
fi
# vkd3d-proton and DXVK's dxgi in the prefix, Microsoft's shader compiler beside the program.
S="$WINEPREFIX/drive_c/windows/system32"
BIN="$H/bin"
if [ "$RUNTIME" != "$H" ]; then
  # A bundled build must not overwrite a user's locally built executable.
  BIN="$H/appimage-bin"
fi
mkdir -p "$BIN"
if [ "$RUNTIME" != "$H" ] && ! cmp -s "$RUNTIME/bin/victory.exe" "$BIN/victory.exe"; then
  cp "$RUNTIME/bin/victory.exe" "$BIN/victory.exe.tmp" && mv "$BIN/victory.exe.tmp" "$BIN/victory.exe" || exit 1
fi
for f in d3d12.dll d3d12core.dll; do cmp -s "$RUNTIME/drivers/vkd3d/$f" "$S/$f" || cp "$RUNTIME/drivers/vkd3d/$f" "$S/$f"; done
for f in dxgi.dll d3dcompiler_47.dll dxil.dll; do
  [ -f "$H/dlls/$f" ] || { echo "$H/dlls/$f is missing (README: Third-party DLLs)"; exit 1; }
done
cmp -s "$H/dlls/dxgi.dll" "$S/dxgi.dll" || cp "$H/dlls/dxgi.dll" "$S/dxgi.dll"
for f in d3dcompiler_47.dll dxil.dll; do cmp -s "$H/dlls/$f" "$BIN/$f" || cp "$H/dlls/$f" "$BIN/$f"; done

# The runtime: paths, picture, input.
export VICTORY_GAME_DIR="$(win "$GAME")" VICTORY_CACHE_DIR="$(win "$H/data/cache")"
export VICTORY_DATA_DIR="$(win "${SAVES:-$H/data/saves}")" VICTORY_DXIL="$(win "$H/dlls/dxil.dll")"
export VICTORY_OUTPUT="${XOUT:-${VICTORY_OUTPUT:-1920x1080}}" VICTORY_FRAME_INTERVAL_MS="${VICTORY_FRAME_INTERVAL_MS:-16.667}"
# vice-xmem default performance & stability flags (override any with VAR=0 on CLI).
export VICTORY_BVH_BUILDER="${VICTORY_BVH_BUILDER:-1}"
export VICTORY_BVH_IN_PLACE="${VICTORY_BVH_IN_PLACE:-1}"
export VICTORY_HW_BVH="${VICTORY_HW_BVH:-1}"
export VICTORY_HW_BVH_ALPHA="${VICTORY_HW_BVH_ALPHA:-1}"
export VICTORY_HW_BVH_OPAQUE_SPLIT="${VICTORY_HW_BVH_OPAQUE_SPLIT:-1}"
export VICTORY_HW_BVH_FILTER_BOXES="${VICTORY_HW_BVH_FILTER_BOXES:-1}"
export VICTORY_HW_BVH_DYNAMIC="${VICTORY_HW_BVH_DYNAMIC:-1}"
export VICTORY_HW_BVH_PAYLOAD="${VICTORY_HW_BVH_PAYLOAD:-1}"
export VICTORY_HW_BVH_COMPACT="${VICTORY_HW_BVH_COMPACT:-1}"
export VICTORY_HW_BVH_VRAM_MB="${VICTORY_HW_BVH_VRAM_MB:-1024}"
export VICTORY_NATIVE_FP16="${VICTORY_NATIVE_FP16:-1}"
export VICTORY_FAST_MATH="${VICTORY_FAST_MATH:-1}"
export VICTORY_HEAP_FIRST_LANE="${VICTORY_HEAP_FIRST_LANE:-1}"
export VICTORY_COALESCE_BARRIERS="${VICTORY_COALESCE_BARRIERS:-1}"
export VICTORY_RT_FAST_MATH="${VICTORY_RT_FAST_MATH:-1}"
export VICTORY_ASYNC_COMPUTE="${VICTORY_ASYNC_COMPUTE:-1}"
export VICTORY_ASYNC_MAP="${VICTORY_ASYNC_MAP:-1}"
export VICTORY_ASYNC_LAND="${VICTORY_ASYNC_LAND:-1}"
export VICTORY_SHARED_PRELUDE_ALLOC="${VICTORY_SHARED_PRELUDE_ALLOC:-1}"
export VICTORY_ASYNC_PRELUDE="${VICTORY_ASYNC_PRELUDE:-1}"
export VICTORY_SPLIT_PRELUDE="${VICTORY_SPLIT_PRELUDE:-1}"
export VICTORY_MAP_GROUP="${VICTORY_MAP_GROUP:-512}"
export VICTORY_KEEP_HOST_BUFFERS="${VICTORY_KEEP_HOST_BUFFERS:-1}"
export VICTORY_KEEP_SHOWN="${VICTORY_KEEP_SHOWN:-2}"
export VICTORY_PARTLY_CLAMP="${VICTORY_PARTLY_CLAMP:-1}"
export VICTORY_PLACED_SHARDS="${VICTORY_PLACED_SHARDS:-1}"
export VICTORY_ROOM_PERCENT="${VICTORY_ROOM_PERCENT:-86}"
export VICTORY_TITLE_AFFINITY="${VICTORY_TITLE_AFFINITY:-spread}"
export VICTORY_OCCLUSION_FAR="${VICTORY_OCCLUSION_FAR:-1}"
export VICTORY_PLACED_BY_VIEW="${VICTORY_PLACED_BY_VIEW:-1}"
export VICTORY_SNAPSHOT_UAV_TABLES="${VICTORY_SNAPSHOT_UAV_TABLES:-1}"
export VICTORY_VIEW_EVICT="${VICTORY_VIEW_EVICT:-1}"
export VICTORY_HDR_CLAMP="${VICTORY_HDR_CLAMP:-1}"
export VICTORY_DIRECT_ALIAS="${VICTORY_DIRECT_ALIAS:-1}"
export VICTORY_TABLE_WRITES="${VICTORY_TABLE_WRITES:-1}"
export VICTORY_NO_WATCHDOG="${VICTORY_NO_WATCHDOG:-1}"
export VICTORY_RECOMP="${VICTORY_RECOMP:-1}"
export VICTORY_PIPE_SUBMIT="${VICTORY_PIPE_SUBMIT:-1}"
export VICTORY_THIN_SPLIT="${VICTORY_THIN_SPLIT:-1}"
export VICTORY_ASYNC_MAP_BIND="${VICTORY_ASYNC_MAP_BIND:-1}"
if [ "${VICTORY_HW_BVH}" = 1 ]; then
  case ",${VKD3D_CONFIG:-}," in
    *,dxr,*) ;;
    *) export VKD3D_CONFIG="${VKD3D_CONFIG:+$VKD3D_CONFIG,}dxr,dxr11" ;;
  esac
fi
[ -n "${RT_PRESET:-}" ] && export VICTORY_RT_PRESET="$RT_PRESET"
# Mouse and keyboard as on a PC: a click into the window captures the mouse, Esc/P frees it.
export VICTORY_KBM_PC="${VICTORY_KBM_PC:-1}"
# xmem's own mouse path (raw WM_INPUT) is on by default in the code and turns the mouse look above off;
# under Wine/Wayland its motion did not turn the camera. =1 for it.
export VICTORY_NATIVE_INPUT="${VICTORY_NATIVE_INPUT:-0}"
# One pad for the title, fed by a controller, the keyboard and the mouse; otherwise a connected
# controller silences the mouse.
export VICTORY_ONE_PAD="${VICTORY_ONE_PAD:-1}"
if [ "${FSR:-1}" = 1 ]; then
  # FSR 4 needs AMD's driver part (amdxcffx64.dll) and Proton's bridge to it (amdxc64.dll, a Wine builtin
  # DLL: no "=n" override, or Wine refuses it). vkd3d-proton loads amdxc64.dll when it makes the device;
  # without it FidelityFX offers FSR 3.1 only and the title's own FSR runs, which leaves the world black.
  [ -f "$H/dlls/fsr4/amdxc64.dll" ] && [ -f "$H/dlls/fsr4/amdxcffx64.dll" ] && [ -f "$H/dlls/fidelityfx/amd_fidelityfx_upscaler_dx12.dll" ] ||
    { echo "FSR needs $H/dlls/fsr4/ and $H/dlls/fidelityfx/ (README: Third-party DLLs); start without FSR=1"; exit 1; }
  for f in amdxc64.dll amdxcffx64.dll; do cmp -s "$H/dlls/fsr4/$f" "$S/$f" || cp "$H/dlls/fsr4/$f" "$S/$f"; done
  case "${FG:-0}" in
    1|4|ml|ML) [ -f "$H/dlls/fidelityfx/amd_fidelityfx_framegeneration_dx12.dll" ] ||
      { echo "Frame generation needs $H/dlls/fidelityfx/amd_fidelityfx_framegeneration_dx12.dll"; exit 1; } ;;
  esac
  case "${FG:-0}" in
    1) export VICTORY_FIDELITYFX_FRAMEGEN=1 ;;
    4|ml|ML) export VICTORY_FIDELITYFX_FRAMEGEN=4 ;;
  esac
  export VICTORY_FIDELITYFX_DIR="$(win "$H/dlls/fidelityfx")" FSR4_UPGRADE=1 VICTORY_UPSCALER=7 VICTORY_FFX_SCALE="${VICTORY_FFX_SCALE:-0.6667}"
fi
case "${FG:-0}" in
  1|4|ml|ML) [ "${FSR:-1}" != 1 ] && { echo "Frame generation needs FSR=1"; exit 1; } ;;
esac
[ -n "${KEYS:-}" ] && export VICTORY_KEYS="$KEYS"
[ -n "${VICTORY_RECORD:-}" ] && [[ "$VICTORY_RECORD" = /* ]] && { mkdir -p "$VICTORY_RECORD"; export VICTORY_RECORD="$(win "$VICTORY_RECORD")"; }

if [ "${1:-}" = shaders ]; then
  cd "$BIN"
  "$WINE_BIN" "$BIN/victory.exe" shaders "$(win "$GAME/${SHADERS:-shaders.rpf}")" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g'
  rc=${PIPESTATUS[0]}; "$WINESERVER_BIN" -k 2>/dev/null; exit $rc
fi
EXE="${EXE:-$BIN/victory.exe}"
run=("$WINE_BIN" "$EXE" run "$(win "$GAME/${GAME_EXE:-game.exe}")" --execute --console "${CONSOLE:-series-x}")
[ -n "${SECS:-}" ] && run=(timeout "$SECS" "${run[@]}")
LOG="${LOG:-$H/logs/play.log}"
cd "$BIN"
"${run[@]}" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g' > "$LOG"
rc=${PIPESTATUS[0]}
# Nothing of the game is left running.
sleep 2; pkill -f '[v]ictory\.exe run' 2>/dev/null; "$WINESERVER_BIN" -k 2>/dev/null; sleep 2; pkill -9 -f '[v]ictory\.exe run' 2>/dev/null
echo "exit $rc" >> "$LOG"
exit $rc
