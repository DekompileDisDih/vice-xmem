# Check the actual cross-compiler inputs, not merely an extracted VC directory.
sdk_ready() (
  local sdk=$1 probe
  [ -d "$sdk/VC" ] && [ -d "$sdk/Windows Kits" ] || return 1
  probe=$(mktemp -d) || return 1
  trap 'rm -rf -- "$probe"' EXIT
  cat > "$probe/check.c" <<'C'
#include <windows.h>
#include <stdlib.h>
int main(void) { return GetCurrentProcessId() == 0; }
C
  env -u INCLUDE -u LIB -u LIBPATH clang-cl --target=x86_64-pc-windows-msvc \
    -fuse-ld=lld-link -winsysroot "$sdk" /nologo /MD /TC "$probe/check.c" \
    "/Fo$probe/check.obj" "/Fe$probe/check.exe" /link "/winsysroot:$sdk" kernel32.lib \
    >/dev/null 2>&1 || return 1
  [ -s "$probe/check.exe" ]
)

step_sdk() (
  if sdk_ready "$deps/msvc"; then return; fi
  local stage backup=""
  stage=$(mktemp -d "$deps/msvc-stage.XXXXXX") || return 1
  trap 'rm -rf -- "$stage"' EXIT
  fetch "${XWIN[@]}" "$deps/xwin.tar.gz" || return 1
  tar -xzf "$deps/xwin.tar.gz" -C "$deps" --strip-components 1 --wildcards '*/xwin' || return 1
  echo "fetching the windows sdk"
  "$deps/xwin" --accept-license --cache-dir "$deps/xwin-cache" splat --use-winsysroot-style --preserve-ms-arch-notation --output "$stage" || return 1
  if ! sdk_ready "$stage"; then echo "windows sdk is incomplete; run ./setup.sh sdk again"; return 1; fi
  if [ -e "$deps/msvc" ] || [ -L "$deps/msvc" ]; then
    backup=$(mktemp -d "$deps/msvc-incomplete.XXXXXX") || return 1
    mv -T -- "$deps/msvc" "$backup/msvc" || return 1
    echo "previous sdk kept in $backup/msvc"
  fi
  if ! mv -T -- "$stage" "$deps/msvc"; then
    if [ -n "$backup" ] && [ ! -e "$deps/msvc" ] && [ ! -L "$deps/msvc" ]; then
      mv -T -- "$backup/msvc" "$deps/msvc"
    fi
    return 1
  fi
  if ! sdk_ready "$deps/msvc"; then echo "windows sdk is incomplete; run ./setup.sh sdk again"; return 1; fi
  rm -rf "$deps/xwin-cache" "$deps/xwin.tar.gz" "$deps/xwin"
)
