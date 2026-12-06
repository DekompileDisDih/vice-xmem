#!/bin/bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/sdk.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export SDK_TEST_MODE=complete SDK_TEST_CALLS="$work/calls"
deps="$work/deps with spaces"
mkdir -p "$deps" "$work/bin" "$work/archive/pkg"
cat > "$work/bin/clang-cl" <<'SH'
#!/bin/bash
set -eu
while (( $# )); do
  case "$1" in
    -winsysroot) sdk=$2; shift;;
    /Fe*) out=${1#/Fe};;
  esac
  shift
done
[ -f "$sdk/Windows Kits/complete" ] || exit 1
printf 'test' > "$out"
SH
cat > "$work/archive/pkg/xwin" <<'SH'
#!/bin/bash
set -eu
while (( $# )); do
  case "$1" in
    --output) out=$2; shift;;
  esac
  shift
done
printf '%s\n' "$SDK_TEST_MODE" >> "$SDK_TEST_CALLS"
mkdir -p "$out/VC" "$out/Windows Kits"
case "$SDK_TEST_MODE" in
  failed) exit 1;;
  incomplete) exit 0;;
  complete) touch "$out/Windows Kits/complete";;
esac
SH
chmod +x "$work/bin/clang-cl" "$work/archive/pkg/xwin"
export PATH="$work/bin:$PATH"
tar -czf "$work/xwin.tar.gz" -C "$work/archive" pkg
XWIN=(unused unused)
fetch() {
  mkdir -p "$deps/xwin-cache"
  cp "$work/xwin.tar.gz" "$3"
}

# An interrupted install must not be accepted just because VC exists.
mkdir -p "$deps/msvc/VC"
if sdk_ready "$deps/msvc"; then exit 1; fi
export SDK_TEST_MODE=failed
if step_sdk; then exit 1; fi
[ -d "$deps/msvc/VC" ] && [ -d "$deps/xwin-cache" ]
[ -z "$(find "$deps" -maxdepth 1 -name 'msvc-stage.*' -print)" ]

# An installer that returns success without a usable SDK must also fail.
export SDK_TEST_MODE=incomplete
if step_sdk; then exit 1; fi
[ -d "$deps/msvc/VC" ] && [ -d "$deps/xwin-cache" ]
if sdk_ready "$deps/msvc"; then exit 1; fi

# A successful retry replaces the incomplete tree but keeps it as a backup.
export SDK_TEST_MODE=complete
step_sdk
sdk_ready "$deps/msvc"
[ ! -e "$deps/xwin-cache" ]
[ -n "$(find "$deps" -path '*/msvc-incomplete.*/msvc/VC' -print)" ]

# A valid SDK is reused without downloading anything again.
step_sdk
[ "$(wc -l < "$SDK_TEST_CALLS")" -eq 3 ]
[ -z "$(find "$deps" -maxdepth 1 -name 'msvc-stage.*' -print)" ]

# A clean install works without a backup.
deps="$work/fresh deps"
mkdir -p "$deps"
step_sdk
sdk_ready "$deps/msvc"
[ -z "$(find "$deps" -maxdepth 1 -name 'msvc-incomplete.*' -print)" ]
echo 'SDK setup regression cases passed'
