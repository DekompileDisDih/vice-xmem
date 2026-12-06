# vice-xmem

**vice-xmem** is a Linux / AMD GPU performance fork built on top of [VIctory-xmem](https://github.com/lobomfz/VIctory-xmem) and [VIctory](https://github.com/Marvisak/VIctory), using a patched RADV unified-memory stack (`vkd3d-proton` + Proton/Wine) to run natively without per-frame memory copies.

## Quick start

You need Linux, an AMD graphics card, and your own copy of the game.

1. Download the AppImage from the [latest release](https://github.com/DekompileDisDih/vice-xmem/releases/latest). Mark it as executable in your file manager and open it.
2. When asked where to keep your data, choose the suggested folder. If you already use Vice, choose your existing Vice data folder instead.
3. Open **System** and select your game folder. You can also use **Find game**.
4. Choose Proton under **System**. We recommend Proton-CachyOS or Proton-GE.
5. Press **Play** and follow any prompts to download the required files. The first start may take a while while the game prepares its shaders.

You can change graphics and other options in the launcher. To import saves or check for updates, open **Tools**.

For source builds and more detailed setup, see [INSTALL.md](INSTALL.md).

### What vice-xmem adds on top of VIctory-xmem
- **Hardware DXR 1.1 Ray Tracing (`VICTORY_HW_BVH=1`):** Lifts Xbox software BVH4 ray-tracing loops (`454+` loops, including `InlineAHS` alpha-tested traversal via `VICTORY_HW_BVH_ALPHA=1` and compact single-geometry opaque/non-opaque BLAS splitting via `VICTORY_HW_BVH_OPAQUE_SPLIT=1`) directly onto AMD hardware RT cores (`RayQuery` / native DXR 1.1 BLAS & TLAS).
- **True Async Compute (`VICTORY_ASYNC_COMPUTE=1`):** Routes title compute command lists onto a dedicated host `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue with exact per-producer GPU fence synchronization, overlapping compute work with graphics rasterization on AMD CUs.
- **Submission & Unified-Memory Streaming Pipeline:** Frame-scoped prelude allocators (`VICTORY_SHARED_PRELUDE_ALLOC=1`), non-draining async page mapping (`VICTORY_ASYNC_MAP=1`, `VICTORY_MAP_GROUP=512`), off-thread command-list recycling (`VICTORY_ASYNC_LAND=1`), tight texture alignment, send-buffer reuse, and ReVIctory anti-flicker & stability fixes — all enabled by default in `./run.sh`.

This repository contains source code only. Use only a lawfully obtained copy of
the game; the project does not help obtain it and does not support unlawfully
obtained copies.

## Performance

Measured on Linux (CachyOS, patched RADV + `vkd3d-proton` + Proton-CachyOS `ntsync`), **1920×1080**, **RT Performance**, **FSR 4.1.2 Quality** (`1280×720 → 1920×1080`), **Frame Generation OFF** (real rendered FPS):

| Hardware | Scenario | Avg FPS | Median FPS | Min / Max FPS | Avg Draws | VRAM (Avg / Peak) | System RAM (Avg / Peak) |
|---|---|---:|---:|---:|---:|---:|---:|
| Ryzen 7 5800X3D · RX 9060 XT 16 GB (RDNA 4) | Night-time city driving | **20.2 FPS** | **21.5 FPS** | 12.1 / 28.3 FPS | 5,318 | 8.4 / 12.4 GB (14.4 GB budget) | 11.0 / 12.0 GB |

- **FSR 4 & ML Frame Generation:** `FSR=1` enables AMD FSR 4.1.2 ML upscaling (`1280×720 → 1920×1080`). Add `FG=1` for FSR 3.1 frame generation or `FG=ml` (`VICTORY_FIDELITYFX_FRAMEGEN=4`) for AMD ML frame generation.

## Requirements

Linux and an AMD GPU. `setup.sh` names missing tools and Mesas dependencies.
The full tool and `pkg-config` lists are in [docs/BUILD.md](docs/BUILD.md).

`wine` is required when Proton is not used. Proton is auto-detected unless
`USE_SYSTEM_WINE=1`; `PROTON=` overrides the detection.

## Build and update

`setup.sh` fetches and builds Mesa, vkd3d-proton, a patched Wine server (unless
Proton is used), the Windows SDK and VIctory itself. `./setup.sh fsr4` is the
optional FSR 4 step. `build.sh` builds the Windows target; `update.sh` merges
the latest `origin/main` and rebuilds. Before merging, it backs up the title's
saves and settings to `saves-backup/` in this checkout, keeping the newest 10
per data directory.

See [docs/BUILD.md](docs/BUILD.md) for versions, required packages and the
single-step rebuild commands.

## Running

| Command | Effect |
|---|---|
| `./run.sh shaders` | Translates every shader in `shaders.rpf` into the shader cache |
| `./run.sh warm` | Prepares pipelines |
| `./run.sh play` | Runs the game with vice-xmem's default performance flags, preparing pipelines first unless `VICTORY_WARM=0` |

### Default performance flags (`./run.sh`)

`./run.sh` enables the verified vice-xmem optimizations out of the box (any flag can be overridden in `run.conf` or on the command line, e.g. `./run.sh play VICTORY_ASYNC_COMPUTE=0`):

- **Hardware Ray Tracing (DXR 1.1):** `VICTORY_HW_BVH=1`, `VICTORY_HW_BVH_ALPHA=1` (InlineAHS), `VICTORY_HW_BVH_OPAQUE_SPLIT=1` (compact single-geometry all-opaque BLASes), `VICTORY_HW_BVH_VRAM_MB=2560`, `VICTORY_RT_FAST_MATH=1`
- **True Async Compute:** `VICTORY_ASYNC_COMPUTE=1` (dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue with per-producer GPU fence sync)
- **Unified Memory & Submission Throughput:** `VICTORY_ASYNC_MAP=1`, `VICTORY_ASYNC_LAND=1`, `VICTORY_SHARED_PRELUDE_ALLOC=1`, `VICTORY_MAP_GROUP=512`, `VICTORY_KEEP_HOST_BUFFERS=1`, `VICTORY_KEEP_SHOWN=2`, `VICTORY_PARTLY_CLAMP=1`, `VICTORY_PLACED_SHARDS=1`, `VICTORY_ROOM_PERCENT=86`, `VICTORY_TITLE_AFFINITY=spread`
- **Visual Stability & Memory:** `VICTORY_OCCLUSION_FAR=1`, `VICTORY_PLACED_BY_VIEW=1`, `VICTORY_SNAPSHOT_UAV_TABLES=1`, `VICTORY_VIEW_EVICT=1` (plus tight texture alignment and send-buffer reuse)

The launcher warns when GPU-accessible memory (GTT) is below 10240 MiB.
`KEEP_FREE` leaves 8192 MiB of RAM to the system by default, or 2048 MiB on
hosts with 18 GiB or less. Below 12288 MiB available for the game, it may swap
and stutter. A `systemd-inhibit sleep:idle` lock is held while the game runs.

### 16 GB of RAM

The title allocates a fixed amount of memory at start: about 12 GB on Series X
and 7.8 GB on Series S, the same on every preset. Here it is pinned RAM unless
it is paged to the card, so presets lower detail and card memory but not this.
It fits in 16 GB, but tightly:

- Raise the GPU's memory limit: `amdgpu.gttsize=11264 ttm.pages_limit=3145728`
  on the kernel command line (the launcher warns below 10240 MiB).
- Close what you can. Browsers and launchers come out of the same RAM.
- **Series S is the more stable choice**: it fits with room to spare. It uses
  the title's own upscaler and 1920x1080 output by default. Larger outputs stop
  it while it starts, and render scales above 2/3 once gameplay starts.
- **Series X needs `VICTORY_TILE_HEAP_MB=3977`.** Its streaming heap is
  6236 MiB against Series S's 3977 MiB, and the title fills it once the world
  loads. With Series S's size Series X fits, but it is still tighter and slower
  than Series S, and it may stream more than the smaller heap holds. It is the
  only profile with FSR 4 output and frame generation.
- Frame generation and ray tracing add to memory use: turn them off first when
  it is too tight.

### SteamOS game mode

Launching from a Steam library shortcut in game mode needs Steam's Vulkan and
overlay environment cleaned out, and the display left as Steam passes it, or the
swap chain never builds — the window stays black with audio playing. Steps and an
example wrapper: [docs/STEAMOS.md](docs/STEAMOS.md).

## Configuration

Put settings in `run.conf`, or after the mode:

```sh
./run.sh play VICTORY_PRESET=medium
```

> **`VICTORY_*` variables set before `./run.sh` are cleared.** Put them after the
> mode instead.

Precedence, from lowest to highest:

1. Preset files
2. `run.conf`
3. `NAME=value` arguments after the mode

`F1` opens the in-game menu. It is on by default; `VICTORY_MENU=0` disables it.
In it, `F10` saves and restarts the game.
The menu edits `run.conf` directly, keeps comments and unknown lines, and saves
at once. Changes apply at the next start, except `VICTORY_PANEL`, which applies
immediately. Choosing a preset writes its name and clears explicit overrides
for the settings it owns; preset values are not copied into the file. An
existing `local/menu.conf` is migrated once, with a backup at
`local/run.conf.before-menu`.

> Settings without an explicit choices list only cycle `0|1` in the menu,
> including numeric ones. Edit `run.conf` for other values.

### Common settings

| Setting | Default | Effect |
|---|---|---|
| `CONSOLE` | `series-x` | `series-x` or `series-s` |
| `VICTORY_PRESET` | unset | `potato`, `low`, `medium`, `high`, `ultra` |
| `VICTORY_OUTPUT` | `2560x1440` | Output size; with FSR 4, 3840x2160 unless set; Series S: 1920x1080 unless set, and no larger ([#66](https://github.com/lobomfz/VIctory-xmem/issues/66)) |
| `VICTORY_FULLSCREEN` | unset | `1`: borderless fullscreen |
| `VICTORY_FRAME_INTERVAL_MS` | unset | 16.667 is 60 fps, 33.333 is 30 fps, 0 is no wait |
| `VICTORY_FSR_4K` | unset | FSR 4 (or FSR 3.1 fallback on RDNA 2/3) to the output size; requires `CONSOLE=series-x` and `./setup.sh fsr4` |
| `VICTORY_FIDELITYFX_FRAMEGEN` | unset | AMD frame generation over FSR 4 (or FSR 3.1 fallback on RDNA 2/3); `4`: experimental ML frame generation (FSR FG 4.x from the driver, direct path only; RDNA 4, run `./setup.sh win11` once for a Windows 11 prefix, and an amdxc64.dll shim with MLFG support from GE-Proton 11, Proton-EM 10.0-33+ or proton-cachyos (`./setup.sh fsr4` picks it); without it, falls back to the built-in 3.x generator on the direct path, never the proxy) |
| `VICTORY_BVH_BUILDER` | `1` | `0`: no ray tracing |
| `VICTORY_BENCH_ROUTE` | unset | `downtown`, or the experimental `drive`; see [Benchmark routes](#benchmark-routes) |
| `VICTORY_CARD_PULL` | unset | `0`: CPU reads GPU memory; `1`: GPU copies; unset auto |
| `VICTORY_PANEL` | `full` | `full`, `compact`, `fps`, `off`; `F3` hides, `Shift+F3` steps |
| `VICTORY_LOG` | `info` | `info`, `warn`, `error`, `off` |
| `VICTORY_KBM_PC` | unset | `1`: PC-style keyboard and mouse |
| `VICTORY_DUALSENSE` | unset | `1`: DualSense light bar, triggers and haptics |
| `VICTORY_DUALSHOCK` | unset | `1`: DualShock 4 light bar only |
| `VICTORY_WARM` | unset | `0`: no pipeline preparation |
| `KEEP_FREE` | `8192` | MiB of RAM left to the system; 2048 on hosts with 18 GiB or less |

The full reference, including ranges, defaults and diagnostics-only switches, is
in [docs/SETTINGS.md](docs/SETTINGS.md). `run.conf.default` is the source for
the menu: its sections, names and descriptions.

## Presets

Preset files are in `presets/`. Select one with `VICTORY_PRESET` or in the `F1`
menu. Individual settings override it. Presets do not set the output resolution.

| Preset | Intended hardware | Ray tracing | FSR 4 |
|---|---|---|---|
| `potato` | 8 GB cards, slow CPUs | off | performance |
| `low` | 8-12 GB cards | off | performance |
| `medium` | 12-16 GB cards | off | balanced |
| `high` | 16 GB cards | off | quality |
| `ultra` | 16 GB+ cards | on | quality |

Every preset sets `VICTORY_FSR_4K`, which requires `CONSOLE=series-x` and
`./setup.sh fsr4`. Exact values are in the preset files.

Measured on a 16 GB AMD GPU, 8-core AMD CPU, 32 GB RAM at 1080p, runs of 3-5
minutes (empirical):

| Preset | Avg FPS | Median | Min 5 s |
|---|---:|---:|---:|
| potato | 45.0 | 45.0 | 15.7 |
| low | 39.5 | 40.9 | 23.2 |
| medium | 35.8 | 36.1 | 14.9 |
| high | 34.8 | 34.8 | 21.2 |
| ultra | 28.5 | 27.4 | 15.8 |

The route and sample count varied. "Min 5 s" is the worst 5-second window, not a
per-frame 1% low.

## Controls

A controller works, as does the keyboard while the window has focus.

| Keys | Controller |
|---|---|
| W/A/S/D, I/J/K/L | Left stick, right stick |
| Arrows | D-pad |
| Enter, Backspace, X, Y | A, B, X, Y |
| Q/E, Z/C | Shoulders, triggers |
| F/H | Stick clicks |
| Esc, Tab | Menu, View |

`VICTORY_KBM_PC=1` adds a PC-style keyboard and mouse layout. The full layout,
mouse-lock keys, DualSense/DualShock details and controller settings are in
[docs/CONTROLS.md](docs/CONTROLS.md).

## Benchmark

```sh
./run.sh play VICTORY_BENCH=rt
./run.sh play VICTORY_BENCH=nort
```

`rt` runs with ray tracing on, `nort` with it off. `VICTORY_BENCH_MINUTES` sets
the length: 1 to 240, default 5. The run uses Series X, FSR 4 Quality to
3840x2160, no frame generation, intro skipped and the full panel.
The `F1` menu's benchmark rows start the same run. Benchmark runs force
`VICTORY_FRAME_INTERVAL_MS=0`, so a play cap in `run.conf` or the title's
settings does not limit the measured frame rate.

Enter (and the first controller's A) is pressed once a second from 5 to 65
seconds. The game closes after the requested time. For runs of 2 minutes or
more, stats leave out the first 60 seconds.

`screenshot.png`, `bench_stats.txt` and `bench_results.txt` are saved under
`local/benchmark/<date>-rt|nort/`. Reported figures are average, slowest and
quickest whole second, 1% low, peak video memory and working set; no frame-time
log is made. The game restarts with your settings; a crash also writes results
and restarts. Uploading to the [PortWatch](https://portwatch-vi.xyz/lab/#report)
form is manual.

### Benchmark routes

```sh
./run.sh play VICTORY_BENCH=nort VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=downtown
./run.sh play VICTORY_BENCH=rt VICTORY_BENCH_MINUTES=6 VICTORY_BENCH_ROUTE=drive
./run.sh play VICTORY_BENCH_ROUTE=drive    # just watch it, no recording
```

`VICTORY_BENCH_ROUTE` takes the player along a fixed route, built into
VIctory (no mods needed). Downtown aims to show runs on different machines the
same places; drive is an experimental demo. Coordinates are fixed in the code,
not taken from your save.
After a 15 second settle, each route waits for the ground at its start to
stream in (downtown at the corner, drive over the start) and for the car to be
made; the route clock starts after that setup, so its start is about 15
seconds plus load time after the player appears. It sets the time to 12:00 with
the clock paused and the weather to clear (`sunny`, held), allows no wanted
level (a police chase would make runs differ), and makes the player invincible.
Use downtown against downtown for comparable figures; the drive route is an
experimental demo whose path and scenes vary from run to run.

- `downtown`: a noclip flight around a 2400 m square over the city (corner
  -2600, -1000), at 30 m/s, 40 m above the ground (following it, smoothed),
  in a Dinka Blista with collision off, the camera sweeping 60 degrees each
  way every 6 seconds. One lap is about 5 min 20 s; the default 5 minute run
  stops before the lap ends, so set `VICTORY_BENCH_MINUTES=6` for a full lap.
- `drive`: **experimental, not comparable.** The player is put at -2556,
  6948 in a Dinka Blista, and the game's own AI drives to -2405, 6862.5, a
  vehicle-node point, turns around and comes back, with traffic on. The AI
  may take a different road each time: in the six-minute gate run, legs took
  111, 31 and 63 seconds, and another leg had passed 155 seconds when the run
  ended; the first lap took 142 seconds, and the next was not finished after
  more than 218 seconds. The earlier -2399, 7172 to -2566, 7202 leg left the
  road network and drove into trees; the vehicle-node query found no road at
  either point. A leg not done in 600 seconds stops the route instead of
  skipping it, but a normal 6-minute run ends well before that, so a stuck
  experimental-drive run can still report `ran`; use downtown for gate
  comparisons. Each leg's log line has its time and distance; keep those lines
  with the result, and do not compare drive figures across machines.
With `VICTORY_BENCH`, the run's time and its figures start when the route
starts; the first 30 seconds of the route are left out, and
`bench_stats.txt` names the route and says whether it ran or stopped. The game
log has a `bench route:` line for the start, each lap or leg, and anything that
stops the route. A route that cannot start (another game build, a fault in a
game call, a failed spawn) is not recorded as a route: the benchmark is timed
and skipped as a normal run. A failure after setup has begun to change the
world (a ground or spawn timeout, a refused car) is marked
`route_status=failed_after_setup`; that run is not comparable and should not
be submitted. A route that stops after starting is recorded as
`route_status=stopped`; the game may then be in an inconsistent state, so
restart it.
The routes need game build 1.0.2.1 (Xbox Series) and do not mix with ViceHook,
which hooks the same game function.

## Diagnostics and development

Build the diagnostics profile with `PROFILE=diag ./build.sh`. Page sampling, RT
timestamps, capture/replay, shader optimization switches and the Xbox frame
comparison are documented in
[docs/DIAGNOSTICS.md](docs/DIAGNOSTICS.md).

`tools/session-fps.sh [log] [min-draws]` summarizes in-world `stats: frame`
samples.

## Troubleshooting: Wine crashes and freezes

A crash in `ntdll.dll` (`RtlWakeAddressSingle`, a read near null) or a random
freeze, minutes or hours in, points to a known Wine wait-on-address race. It is
fixed by Wine commit `81e52628b` (2026-10-14). `tools/wake-race.sh` tests
whether your Wine or Proton has the fix.

## Patches

Changes to Mesa, vkd3d-proton and Wine are in `patches/`. Edit under
`deps/<name>`, rebuild with `./setup.sh <name>`, and save with
`tools/patch.sh <name>`.

## Repacks and third-party distributions

This project does not collaborate with, endorse or support repacks that include
proprietary code, assets, keys or cracks. Such a package is not this project,
and problems it causes are out of scope. Do not ask for, link to or distribute
them.

If you share a build, share this repository's source only and let each user
supply their own copy. Do not put proprietary files in a release archive.

## Credits

The launcher was originally created by Slaktarn and adapted for this fork.

[VIctory](https://github.com/Marvisak/VIctory) by Marvisak and contributors,
through [avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX),
[fxceless](https://github.com/fxceless/victory-fork),
[DexNom](https://github.com/DexNom/VIctory),
[Belobug](https://github.com/Belobug/VIctory-Belobug-AMD),
[FQY55kai](https://github.com/FQY55kai/ZJOU-VICTORY),
[myokex](https://github.com/myokex/victory-amd),
[triippywhale](https://github.com/triippywhale/VIctory-7900XTX),
[trustno1-coder](https://github.com/trustno1-coder/VIctory-NVIDIA),
[PastiiJay](https://github.com/PastiiJay/klbf-lab), Geckomacabre,
cxy0072019-sketch and [gassy](https://codeberg.org/erry/coasting/src/branch/sex).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE). Third-party notices are in
[THIRD-PARTY.md](THIRD-PARTY.md).
