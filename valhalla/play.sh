#!/bin/bash
# Play with Valhalla-xmem.
#   valhalla/play.sh                       1920x1080, no upscaler, ray tracing off
#   XOUT=2560x1440 valhalla/play.sh        another output size
#   FSR=1 valhalla/play.sh                 AMD FSR 4 Quality (VICTORY_FFX_SCALE=0.5 for Performance)
#   FSR=1 FG=1 valhalla/play.sh            plus AMD frame generation
#   valhalla/play.sh shaders               translate the title's shaders ahead (once, about a minute; no game)
# Unattended runs: SECS=<seconds> (time limit), KEYS=<VICTORY_KEYS>, SAVES=<folder> (another save folder),
# LOG=<file>. Any other VICTORY_* variable can be put in front as well.
# Quit by closing the window; the script then stops the wineserver.
#
# Everything lives in VALHALLA_HOME (default: valhalla-xmem-home beside this repository), never in the
# source tree (docs/asset-policy.md): bin/, drivers/, dlls/, prefix/, data/, logs/, game-dir.txt.
# From outside it needs system Wine (tested: 11.23) and the title's folder (your own dump).
set -u
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
H="${VALHALLA_HOME:-$(dirname "$REPO")/valhalla-xmem-home}"
case "$(readlink -f "$H")/" in "$REPO"/*) echo "VALHALLA_HOME must be outside the source tree"; exit 1;; esac
mkdir -p "$H"
H="$(cd "$H" && pwd)"
# The title's folder: GAME=..., else the first line of $VALHALLA_HOME/game-dir.txt.
[ -z "${GAME:-}" ] && [ -s "$H/game-dir.txt" ] && GAME="$(head -1 "$H/game-dir.txt")"
if [ -z "${GAME:-}" ] || [ ! -f "$GAME/${GAME_EXE:-game.exe}" ]; then
  echo "Title not found: put the path of its folder in $H/game-dir.txt (or GAME=...)"; exit 1
fi
WINE_BIN="${WINE_BIN:-/usr/bin/wine}" WINESERVER_BIN="${WINESERVER_BIN:-/usr/bin/wineserver}"
for t in "$WINE_BIN" "$WINESERVER_BIN"; do [ -x "$t" ] || { echo "$t is missing: install Wine (tested: 11.23)"; exit 1; }; done
[ -f "$H/drivers/mesa/lib/libvulkan_radeon.so" ] && [ -f "$H/drivers/vkd3d/d3d12core.dll" ] && [ -f "$H/bin/victory.exe" ] ||
  { echo "Not built yet: valhalla/build.sh drivers, then valhalla/build.sh"; exit 1; }
win() { printf 'Z:%s' "${1//\//\\}"; }
if pgrep -f '[v]ictory\.exe run' >/dev/null; then echo "The game is running already."; exit 1; fi

# Wine and the graphics driver. The patched RADV is used by this game only (VK_DRIVER_FILES).
export WINESERVER="$WINESERVER_BIN"
export WINEPREFIX="${PREFIX:-$H/prefix}" WINEDEBUG="${WINEDEBUG:--all}" WINEFSYNC=1 GLIBC_TUNABLES=glibc.pthread.rseq=0
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47,dxil=n,b;winemenubuilder.exe=d'
mkdir -p "$H/data/cache" "$H/data/saves" "$H/data/mesa-cache" "$H/data/vkd3d-cache" "$H/logs"
# The driver description with the path this folder is at now (the folder may move).
printf '{\n    "ICD": {\n        "api_version": "1.4.363",\n        "library_arch": "64",\n        "library_path": "%s"\n    },\n    "file_format_version": "1.0.1"\n}\n' \
  "$H/drivers/mesa/lib/libvulkan_radeon.so" > "$H/data/radeon_icd.json"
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
for f in d3d12.dll d3d12core.dll; do cmp -s "$H/drivers/vkd3d/$f" "$S/$f" || cp "$H/drivers/vkd3d/$f" "$S/$f"; done
for f in dxgi.dll d3dcompiler_47.dll dxil.dll; do
  [ -f "$H/dlls/$f" ] || { echo "$H/dlls/$f is missing (README: Third-party DLLs)"; exit 1; }
done
cmp -s "$H/dlls/dxgi.dll" "$S/dxgi.dll" || cp "$H/dlls/dxgi.dll" "$S/dxgi.dll"
for f in d3dcompiler_47.dll dxil.dll; do cmp -s "$H/dlls/$f" "$H/bin/$f" || cp "$H/dlls/$f" "$H/bin/$f"; done

# The runtime: paths, picture, input.
export VICTORY_GAME_DIR="$(win "$GAME")" VICTORY_CACHE_DIR="$(win "$H/data/cache")"
export VICTORY_DATA_DIR="$(win "${SAVES:-$H/data/saves}")" VICTORY_DXIL="$(win "$H/dlls/dxil.dll")"
export VICTORY_OUTPUT="${XOUT:-${VICTORY_OUTPUT:-1920x1080}}" VICTORY_FRAME_INTERVAL_MS="${VICTORY_FRAME_INTERVAL_MS:-16.667}"
export VICTORY_BVH_BUILDER="${VICTORY_BVH_BUILDER:-0}"   # 1: ray tracing (about three times slower)
if [ "${HW_BVH:-0}" = 1 ]; then
  export VICTORY_BVH_BUILDER=1
  export VICTORY_BVH_IN_PLACE="${VICTORY_BVH_IN_PLACE:-1}"
  export VICTORY_HW_BVH=1
  export VKD3D_CONFIG="${VKD3D_CONFIG:+$VKD3D_CONFIG,}dxr,dxr11"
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
if [ "${FSR:-0}" = 1 ]; then
  # FSR 4 needs AMD's driver part (amdxcffx64.dll) and Proton's bridge to it (amdxc64.dll, a Wine builtin
  # DLL: no "=n" override, or Wine refuses it). vkd3d-proton loads amdxc64.dll when it makes the device;
  # without it FidelityFX offers FSR 3.1 only and the title's own FSR runs, which leaves the world black.
  [ -f "$H/dlls/fsr4/amdxc64.dll" ] && [ -f "$H/dlls/fsr4/amdxcffx64.dll" ] && [ -f "$H/dlls/fidelityfx/amd_fidelityfx_upscaler_dx12.dll" ] ||
    { echo "FSR needs $H/dlls/fsr4/ and $H/dlls/fidelityfx/ (README: Third-party DLLs); start without FSR=1"; exit 1; }
  for f in amdxc64.dll amdxcffx64.dll; do cmp -s "$H/dlls/fsr4/$f" "$S/$f" || cp "$H/dlls/fsr4/$f" "$S/$f"; done
  [ "${FG:-0}" = 1 ] && export VICTORY_FIDELITYFX_FRAMEGEN=1
  export VICTORY_FIDELITYFX_DIR="$(win "$H/dlls/fidelityfx")" FSR4_UPGRADE=1 VICTORY_UPSCALER=7 VICTORY_FFX_SCALE="${VICTORY_FFX_SCALE:-0.6667}"
fi
[ "${FG:-0}" = 1 ] && [ "${FSR:-0}" != 1 ] && { echo "Frame generation needs FSR=1"; exit 1; }
[ -n "${KEYS:-}" ] && export VICTORY_KEYS="$KEYS"

if [ "${1:-}" = shaders ]; then
  cd "$H/bin"
  "$WINE_BIN" "$H/bin/victory.exe" shaders "$(win "$GAME/${SHADERS:-shaders.rpf}")" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g'
  rc=${PIPESTATUS[0]}; "$WINESERVER_BIN" -k 2>/dev/null; exit $rc
fi
EXE="${EXE:-$H/bin/victory.exe}"
run=("$WINE_BIN" "$EXE" run "$(win "$GAME/${GAME_EXE:-game.exe}")" --execute --console "${CONSOLE:-series-x}")
[ -n "${SECS:-}" ] && run=(timeout "$SECS" "${run[@]}")
LOG="${LOG:-$H/logs/play.log}"
cd "$H/bin"
"${run[@]}" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g' > "$LOG"
rc=${PIPESTATUS[0]}
# Nothing of the game is left running.
sleep 2; pkill -f '[v]ictory\.exe run' 2>/dev/null; "$WINESERVER_BIN" -k 2>/dev/null; sleep 2; pkill -9 -f '[v]ictory\.exe run' 2>/dev/null
echo "exit $rc" >> "$LOG"
exit $rc
