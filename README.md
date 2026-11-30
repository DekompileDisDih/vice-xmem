# Valhalla-xmem

A fork of [VIctory](https://github.com/Marvisak/VIctory), an Xbox Series runtime for PCs, that runs titles under
Wine on Linux with an AMD graphics card. It is built on
[lobomfz/VIctory-xmem](https://github.com/lobomfz/VIctory-xmem), whose patched RADV driver maps the title's
memory straight into the GPU, as the console shares one memory between CPU and GPU, so nothing is copied back
and forth every frame. On top of that it adds the launcher, the mouse handling and the frame generation of the
Valhalla fork, and FSR 4 under plain Wine.

**No game files are in this repository, and none will be.** Bring your own dump of a title you own. See
[docs/asset-policy.md](docs/asset-policy.md).

## What it adds to xmem

- **Launcher** (`valhalla/launcher/valhalla.py`, PySide6), from the Valhalla fork: presets, resolution, AMD FSR,
  frame generation, ray tracing, mouse settings, a system check, shader preparation, Play/Stop.
- **AMD FSR 4** with AMD's PC FidelityFX at any output size. The PC FidelityFX is loaded before the D3D12 device
  is made, so vkd3d-proton loads AMD's FSR 4 driver part (`amdxc64.dll`) with it. The title's own console FSR
  only takes a 1920x1080 output and leaves the world black.
- **AMD frame generation** (`VICTORY_FIDELITYFX_FRAMEGEN=1`, diagnostics builds), from the Valhalla fork. The
  title's UI layer is kept out of the generated frames, so text and the minimap do not smear. The stats panel
  shows the displayed and the real frame rate.
- **Mouse look** from the Valhalla fork. A click into the window captures the mouse and Esc/P frees it. The
  camera turns per frame through the inverse of the title's stick curve, so slow movements are not lost in the
  dead zone. Controller, keyboard and mouse feed one pad.
- Scripts that keep everything outside the source tree: `valhalla/play.sh` and `valhalla/build.sh`.

## Measured

On one PC (Ryzen 5 7500F, 32 GB, Radeon RX 9070 XT with resizable BAR, Arch-based Linux, Wine 11.23), Series X
profile, ray tracing off, free roam, the median of 5-second windows:

| | frame time | frames per second |
|---|---|---|
| Valhalla (copying, 2560x1440, FSR 4 Quality) | 67.3 ms | ~15 |
| Valhalla-xmem, 2560x1440, no upscaler | 25.9 ms | ~39 |
| Valhalla-xmem, 2560x1440, FSR 4 Quality | 26.1 ms | ~38 |
| Valhalla-xmem, 2560x1440, FSR 4 Quality + frame generation | 37.5 ms real | ~27 real, ~53 shown |
| Valhalla-xmem, 2560x1440, ray tracing on | 97.1 ms | ~10 |

The first two lines are 3 runs each. The other lines are single runs, and the scenes differed.

## Requirements

- **An AMD graphics card** (tested: RDNA 4) **with resizable BAR on**. Without it the runtime stops at start.
  NVIDIA and Intel cards do not work: the memory mapping is a RADV patch.
- **Linux with Wine 11.23 or newer** (`/usr/bin/wine`). Proton also works (`WINE_BIN`/`WINESERVER_BIN`/`PREFIX`).
- **32 GB of RAM** or more.
- To build: Rust (the toolchain in `rust-toolchain.toml`), [cargo-xwin](https://github.com/rust-cross/cargo-xwin),
  clang/lld, and for the drivers git, meson, ninja, python-mako, glslang and mingw-w64.

## Setup

**Step by step, with the packages to install: [INSTALL.md](INSTALL.md).** In short:

Everything that is built, downloaded or derived goes to `VALHALLA_HOME`. The default is a folder
`valhalla-xmem-home` beside this repository, never inside it.

```sh
valhalla/build.sh drivers   # patched RADV + vkd3d-proton (a few minutes)
valhalla/build.sh           # victory.exe (diagnostics profile)
echo /path/to/your/dump > ../valhalla-xmem-home/game-dir.txt
# put the third-party DLLs into ../valhalla-xmem-home/dlls/ (see below)
valhalla/play.sh shaders    # translate the shaders ahead (once)
python3 valhalla/launcher/valhalla.py
```

Or without the launcher: `valhalla/play.sh` (1080p), `XOUT=2560x1440 FSR=1 valhalla/play.sh`, or
`FSR=1 FG=1 valhalla/play.sh`. The first start builds the pipelines and takes about 5–7 minutes.

## Third-party DLLs

These are not part of this repository and are under their makers' licences. Get them yourself and put them
into `VALHALLA_HOME/dlls/`:

| File | Where from | Needed for |
|---|---|---|
| `dxgi.dll` | [DXVK](https://github.com/doitsujin/dxvk/releases) 3.1.1, `x64/` | always |
| `d3dcompiler_47.dll` | Microsoft (Windows SDK; xmem's `setup.sh` fetches it) | always |
| `dxil.dll` | Microsoft [DirectXShaderCompiler](https://github.com/microsoft/DirectXShaderCompiler/releases), `bin/x64/` | always |
| `fidelityfx/amd_fidelityfx_upscaler_dx12.dll`, `fidelityfx/amd_fidelityfx_framegeneration_dx12.dll` | AMD [FidelityFX SDK](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK) | FSR, frame generation |
| `fsr4/amdxc64.dll` | a Proton install, `files/lib/wine/x86_64-windows/` | FSR 4 |
| `fsr4/amdxcffx64.dll` | a Proton install, `contrib/` | FSR 4 |

## Settings

`valhalla/play.sh` reads these settings. The launcher sets them for you.

| Variable | Effect |
|---|---|
| `XOUT=2560x1440` | output size (default 1920x1080) |
| `FSR=1` | AMD FSR 4 Quality (`VICTORY_FFX_SCALE=0.5` for Performance) |
| `FG=1` | AMD frame generation (needs `FSR=1`) |
| `VICTORY_BVH_BUILDER=1` | ray tracing |
| `VICTORY_PANEL=1` | stats panel (F3 shows and hides it) |
| `VICTORY_MOUSE_SENS=1.0` | mouse sensitivity (1.0: 0.065° a pixel) |
| `CONSOLE=series-s` | Series S profile |

## Known issues

- **Flickering:** some textures and surfaces still flicker. It is much less without frame generation, and in
  one measurement the brightness the title meters still jumped about every 20 seconds. The cause is not found yet.
- **Black buildings in the distance:** some buildings stay black until you get closer. Upstream VIctory and the
  other forks have the same issue.
- **Missing parts of signs and billboards:** the title creates some graphics and compute pipelines through two
  console methods (0x1c8, 0x218) that VIctory does not implement yet, and goes without them. xmem's experimental
  translation of them (`VICTORY_NATIVE_GRAPHICS`, `VICTORY_NATIVE_COMPUTE`) is not ready: with it, faces break.
- The title can crash in the first minutes after a start (in its own code); start it again.
- Ray tracing is about three times slower.
- Frame generation costs about 11 ms of each real frame at 1440p.

## Licence and credits

GPL-3.0-or-later, see [LICENSE](LICENSE). The source of every change is in this repository.

- [VIctory](https://github.com/Marvisak/VIctory) by Marvisak and contributors.
- [VIctory-xmem](https://github.com/lobomfz/VIctory-xmem) by lobomfz: the unified memory (RADV patch, runtime
  side) and much more; its own credits are in [docs/README-xmem.md](docs/README-xmem.md).
- The Valhalla fork by Slaktarn: launcher, mouse look and frame generation, ported here.
- The forks xmem credits: avatarmanz, fxceless, DexNom, Belobug, FQY55kai, myokex, triippywhale, trustno1-coder,
  PastiiJay, Geckomacabre, cxy0072019-sketch, and others.
- Ported changes name their origin in the commit messages.

**Third-party data:** `crates/victory-formats/src/bcpack-tables.bin` holds the constant tables of the BCPack
texture format. They come from upstream VIctory and are needed to decode BCPack textures. They are not covered
by this repository's licence (see [docs/asset-policy.md](docs/asset-policy.md), "The one exception").

This project is not affiliated with Microsoft, AMD, Valve or any game publisher. Use it only with titles you own.
