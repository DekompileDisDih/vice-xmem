# Installing Valhalla-xmem

This guide was tested on an Arch-based distribution with a Radeon RX 9070 XT. Other distributions work if they
have Wine 11.23 or newer; the package names below are Arch's.

**You need your own dump of a title you own.** Nothing from any game is in this repository, and none can be
downloaded through it.

## 1. Check the hardware

- **AMD graphics card** (RDNA 3 or 4 recommended). NVIDIA and Intel cards do not work.
- **Resizable BAR** (sometimes called "Smart Access Memory" or "Above 4G Decoding") **switched on in the
  BIOS/UEFI**. To check it, run `vulkaninfo | grep -A3 "memoryHeaps\[0\]"`: the heap with `DEVICE_LOCAL` should be
  about as large as your VRAM, and there should be a memory type that is `DEVICE_LOCAL | HOST_VISIBLE`.
  Without resizable BAR the runtime stops right at start ("unified memory is not there").
- **32 GB of RAM** or more, and about 30 GB of free disk space (source, build output and caches).

## 2. Install the packages

```sh
sudo pacman -S --needed base-devel git wine \
    rustup clang lld llvm mingw-w64-gcc \
    meson ninja python-mako python-yaml python-packaging glslang spirv-tools \
    libdrm wayland wayland-protocols libx11 libxcb libxrandr libxshmfence libxxf86vm expat zstd libelf \
    pyside6
```

- `wine` must be **11.23 or newer** (`wine --version`). On distributions with an older Wine, use the WineHQ
  packages, or point `WINE_BIN`/`WINESERVER_BIN` at a Proton's `files/bin/wine` and `wineserver`.
- `pyside6` is only needed for the launcher.

Then the Rust tools:

```sh
rustup default stable
cargo install cargo-xwin --locked
```

The toolchain the repository asks for (`rust-toolchain.toml`) and its Windows target are installed
automatically on the first build. cargo-xwin fetches the Windows SDK on first use (you accept Microsoft's
licence by using it).

## 3. Get the source

```sh
mkdir valhalla && cd valhalla
git clone <this repository> Valhalla-xmem
cd Valhalla-xmem
```

Everything that is built or derived goes to `../valhalla-xmem-home` (next to the repository, never inside it).
To put it elsewhere, set `VALHALLA_HOME=/some/path` for every command below.

## 4. Build

```sh
valhalla/build.sh drivers    # patched RADV (Mesa 26.3.1) + vkd3d-proton, a few minutes
valhalla/build.sh            # victory.exe, about a minute
```

The patched driver is used for this game only, through `VK_DRIVER_FILES`. Your system's Mesa is not touched.

## 5. Add the third-party DLLs

Make these folders and put the files in them:

```
../valhalla-xmem-home/dlls/
├── dxgi.dll                 DXVK 3.1.1 release archive, x64/dxgi.dll
│                            https://github.com/doitsujin/dxvk/releases
├── d3dcompiler_47.dll       Microsoft's (64-bit). From a Windows SDK, or see how xmem's setup.sh gets it
├── dxil.dll                 Microsoft DirectXShaderCompiler release archive, bin/x64/dxil.dll
│                            https://github.com/microsoft/DirectXShaderCompiler/releases
├── fidelityfx/              for AMD FSR and frame generation
│   ├── amd_fidelityfx_upscaler_dx12.dll
│   └── amd_fidelityfx_framegeneration_dx12.dll
│                            AMD FidelityFX SDK, Kits/FidelityFX/signedbin/
│                            https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK
└── fsr4/                    for FSR 4 (copy them from a Proton install, e.g. Proton Experimental from Steam)
    ├── amdxc64.dll          <Proton>/files/lib/wine/x86_64-windows/amdxc64.dll
    └── amdxcffx64.dll       <Proton>/contrib/amdxcffx64.dll
```

Without `fidelityfx/` and `fsr4/` the game runs, but only without FSR and frame generation.

## 6. Point it at your dump

```sh
echo "/path/to/your/dump" > ../valhalla-xmem-home/game-dir.txt
```

The folder is the one that contains the title's `game.exe`. The launcher can also pick it (System, The game).

## 7. Prepare and play

```sh
valhalla/play.sh shaders                 # once: translates the title's shaders (about a minute)
python3 valhalla/launcher/valhalla.py    # the launcher
```

In the launcher, choose a preset (High: 2560x1440 with FSR 4 Quality), switch on frame generation under Graphics
if you like, and press Play. The **first start builds every pipeline and takes about 5–7 minutes**; later
starts take under a minute.

Without the launcher:

```sh
valhalla/play.sh                                   # 1920x1080, no upscaler
XOUT=2560x1440 FSR=1 valhalla/play.sh              # 1440p with FSR 4 Quality
XOUT=2560x1440 FSR=1 FG=1 valhalla/play.sh         # plus frame generation
```

**Controls:** a controller works (DualSense/DualShock through SDL). Mouse and keyboard work as on a PC: click
into the window to capture the mouse, Esc or P frees it. F3 shows or hides the stats panel.

## Troubleshooting

| Symptom | Cause, fix |
|---|---|
| "unified memory is not there" at start | resizable BAR is off, or the card is not AMD |
| black world, only the HUD | FSR without its DLLs: check `dlls/fidelityfx/` and `dlls/fsr4/`, or play without FSR |
| FSR 3.1 instead of 4 in the log | `dlls/fsr4/` is missing, or something forces `amdxc64` to "native" in `WINEDLLOVERRIDES` |
| the mouse does not turn the camera | keep `VICTORY_NATIVE_INPUT=0` and `VICTORY_ONE_PAD=1` (play.sh's defaults) |
| crash in the first minutes | the title's own code; start again |
| a very long first start | the pipelines are built once; later starts are quick |

The log of the last run is in `../valhalla-xmem-home/logs/play.log`.

## Updating

```sh
git pull
valhalla/build.sh            # the program
valhalla/build.sh drivers    # only if patches/ changed
```
