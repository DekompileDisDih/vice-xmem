#!/usr/bin/env bash
# Assemble an AppImage from a prebuilt runtime; all temporary files stay outside the repository.
set -euo pipefail
repo="$(cd "$(dirname "$0")/../.." && pwd)"
: "${VALHALLA_HOME:?Set VALHALLA_HOME to the built runtime}"
: "${APPIMAGETOOL:?Set APPIMAGETOOL to an executable appimagetool}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
sed -n 's/^pub const TRANSLATOR_VERSION: u32 = \([0-9]*\);$/\1/p' "$repo/crates/victory-shader/src/lib.rs" > "$work/translator-version.txt"
test -s "$work/translator-version.txt"
python3 -m PyInstaller --noconfirm --clean --onedir --name valhalla --distpath "$work/dist" --workpath "$work/build" --specpath "$work" --collect-all PySide6 --add-data "$repo/vice-xmem/launcher/vice-xmem.svg:." --add-data "$work/translator-version.txt:." "$repo/vice-xmem/launcher/valhalla.py"
app="$work/AppDir"
mkdir -p "$app/usr/vice-xmem/launcher" "$app/usr/runtime" "$app/usr/bin"
cp -a "$work/dist/valhalla" "$app/usr/bin/"
cp "$repo/vice-xmem/play.sh" "$app/usr/vice-xmem/play.sh"
cp -a "$VALHALLA_HOME/bin" "$VALHALLA_HOME/drivers" "$app/usr/runtime/"
# Do not accidentally include user-provided DLLs or debug binaries.
find "$app/usr/runtime/bin" -type f ! -name victory.exe -delete
cat > "$app/AppRun" <<'RUN'
#!/usr/bin/env bash
set -eu
root="$(cd "$(dirname "$0")" && pwd)"
export VICTORY_RUNTIME_DIR="$root/usr/runtime"
export VICTORY_LAUNCH_ROOT="$root/usr"
export VICTORY_VERSION="@VERSION@"
exec "$root/usr/bin/valhalla/valhalla" "$@"
RUN
# Git tags can contain shell metacharacters; quote the embedded version as data.
python3 - "$app/AppRun" <<'PYVERSION'
import os, pathlib, shlex, sys
path = pathlib.Path(sys.argv[1])
path.write_text(path.read_text().replace('"@VERSION@"', shlex.quote(os.environ.get('VICTORY_VERSION', 'dev'))))
PYVERSION
chmod +x "$app/AppRun"
cat > "$app/valhalla.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Vice xmem
Comment=Launch and configure Vice xmem
Exec=valhalla
Icon=valhalla
Categories=Game;
Terminal=false
DESKTOP
cp "$repo/vice-xmem/launcher/vice-xmem.svg" "$app/valhalla.svg"
mkdir -p "${OUTPUT_DIR:-$PWD}"
ARCH=x86_64 "$APPIMAGETOOL" "$app" "${OUTPUT_DIR:-$PWD}/Valhalla-x86_64.AppImage"
(cd "${OUTPUT_DIR:-$PWD}" && sha256sum Valhalla-x86_64.AppImage > Valhalla-x86_64.AppImage.sha256)
