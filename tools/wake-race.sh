#!/bin/bash
# Tells whether the Wine that VIctory runs on has the wait-on-address wake race.
# Usage: tools/wake-race.sh [SECONDS]   (30 by default; needs x86_64-w64-mingw32-gcc)
#
# RtlWakeAddressSingle() and RtlWakeAddressAll() cleared a waiter's entry
# before they unlinked it. A waiter that woke on its own in between saw it
# cleared, returned, and its stack, where the entry lies, was used again; the
# waker then unlinked through whatever was there. After that a thread faults in
# RtlWakeAddressSingle (a near-null read) or never comes back from it. Rust's
# locks, condition variables and thread parking all wait this way, so VIctory
# hits it: a crash or a freeze at a random moment, minutes or hours in.
#
# Fixed in Wine by 81e52628b (2026-10-14, "ntdll: Make sure entry is removed
# from queue if unlocked entry.addr precheck in RtlWaitOnAddress() suggests
# so."). Builds without it stood still here within 8 to 16 seconds.
# A run to the end does not prove the fix is there; a run that stands still or
# crashes proves it is not.
set -eu
source "$(dirname "$(readlink -f "$0")")/../env.sh"
secs=${1:-30}
if ! command -v x86_64-w64-mingw32-gcc >/dev/null; then echo "needs x86_64-w64-mingw32-gcc"; exit 1; fi
if [ ! -f "$WINEPREFIX/system.reg" ]; then echo "no prefix yet: run $root/setup.sh first"; exit 1; fi
work=$(mktemp -d)
trap 'rm -rf -- "${work:?}"' EXIT
x86_64-w64-mingw32-gcc -O2 -o "$work/wake-race.exe" "$root/tools/wake-race.c" -lntdll
echo "runtime: ${PROTON_DIR:-$WINE_BIN}"
code=0
WINESERVER="$WINESERVER_BIN" timeout -k 5s "$((secs + 20))s" "$WINE_BIN" "$work/wake-race.exe" "$secs" || code=$?
case $code in
  0) echo "ok: no damage in $secs s" ;;
  2|124|137) echo "this Wine has the wake race: use one with Wine commit 81e52628b"; exit 2 ;;
  *) echo "the stress ended with code $code: most likely the wake race (Wine commit 81e52628b fixes it)"; exit 2 ;;
esac
