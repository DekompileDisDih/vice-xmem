#!/bin/bash
# Builds Valhalla-xmem into VALHALLA_HOME (default: valhalla-xmem-home beside this repository).
#   vice-xmem/build.sh drivers    the patched RADV (Mesa 26.3.1) and vkd3d-proton (71cae091) from patches/
#                                (needs git, meson, ninja, python-mako, glslang, mingw-w64; a few minutes)
#   vice-xmem/build.sh            victory.exe, diagnostics profile (scripted keys, frame generation) -> bin/
#   vice-xmem/build.sh release    release profile with scripted keys (no frame generation)
# victory.exe is built for Windows with cargo-xwin (`cargo install cargo-xwin`; it fetches the
# Windows SDK on first use). Build output goes to VALHALLA_HOME/build, not into the source tree.
set -euo pipefail
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
H="${VALHALLA_HOME:-$(dirname "$REPO")/valhalla-xmem-home}"
case "$(readlink -f "$H")/" in "$REPO"/*) echo "VALHALLA_HOME must be outside the source tree"; exit 1;; esac
mkdir -p "$H/bin" "$H/drivers/vkd3d" "$H/build"
H="$(cd "$H" && pwd)"

if [ "${1:-diag}" = drivers ]; then
  D="$H/build/deps"; mkdir -p "$D"
  src() { # name url ref: a shallow checkout with patches/<name>.patch applied
    local d="$D/$1"
    [ -d "$d/.git" ] || { git init -q "$d"; git -C "$d" remote add origin "$2"; }
    if [ ! -f "$d/.git/valhalla-done" ]; then
      git -C "$d" fetch -q --depth 1 origin "$3"; git -C "$d" checkout -q --detach FETCH_HEAD
      git -C "$d" submodule update -q --init --recursive --depth 1
      git -C "$d" apply --index "$REPO/patches/$1.patch"; touch "$d/.git/valhalla-done"
    fi
  }
  src mesa https://gitlab.freedesktop.org/mesa/mesa.git mesa-26.3.1
  [ -f "$D/mesa/build/build.ninja" ] || meson setup "$D/mesa/build" "$D/mesa" --prefix "$H/drivers/mesa" --libdir lib --buildtype release -Db_ndebug=true \
      -Dvulkan-drivers=amd -Dgallium-drivers= -Dplatforms=x11,wayland -Dllvm=disabled \
      -Dgles1=disabled -Dgles2=disabled -Dopengl=false -Dgbm=disabled -Dglx=disabled -Degl=disabled \
      -Dvideo-codecs= -Dvulkan-layers= -Dtools=
  nice -n 10 meson install -C "$D/mesa/build"
  src vkd3d https://github.com/HansKristian-Work/vkd3d-proton 71cae091b06571e51446cf2a937f0b04c237c04d
  [ -f "$D/vkd3d/build/build.ninja" ] || meson setup "$D/vkd3d/build" "$D/vkd3d" --cross-file "$D/vkd3d/build-win64.txt" \
      --buildtype release -Denable_tests=false -Denable_extras=false
  nice -n 10 meson compile -C "$D/vkd3d/build"
  x86_64-w64-mingw32-strip -o "$H/drivers/vkd3d/d3d12.dll" "$D/vkd3d/build/libs/d3d12/d3d12.dll"
  x86_64-w64-mingw32-strip -o "$H/drivers/vkd3d/d3d12core.dll" "$D/vkd3d/build/libs/d3d12core/d3d12core.dll"
  echo "drivers built in $H/drivers"
  exit
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$H/build/target}"
cd "$REPO"
if [ "${1:-diag}" = release ]; then
  cargo xwin build --locked --release -p victory --features keys --bins --target x86_64-pc-windows-msvc
  out="$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/release/victory.exe"
else
  cargo xwin build --locked --profile diag -p victory --features diagnostics --bins --target x86_64-pc-windows-msvc
  out="$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/diag/victory.exe"
fi
cp "$out" "$H/bin/victory.exe"
echo "$H/bin/victory.exe built"
