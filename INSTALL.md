# Installing Vice xmem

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
git clone https://github.com/DekompileDisDih/vice-xmem.git
cd vice-xmem
```

Everything that is built or derived goes to `../valhalla-xmem-home` (next to the repository, never inside it).
To put it elsewhere, set `VALHALLA_HOME=/some/path` for every command below.

## 4. Build

```sh
vice-xmem/build.sh drivers    # patched RADV (Mesa 26.3.1) + vkd3d-proton, a few minutes
vice-xmem/build.sh            # victory.exe, about a minute
```

The patched driver is used for this game only, through `VK_DRIVER_FILES`. Your system's Mesa is not touched.

## 5. Add the third-party DLLs

The launcher can download pinned DXVK, DXIL, D3DCompiler, and AMD FidelityFX DLLs under **Tools → Runtime DLLs**. D3DCompiler is fetched from the Mozilla-hosted copy already used by `setup.sh`; the other files come from their upstream sources. It verifies SHA-256 checksums and keeps existing files. It also copies the AMD bridge and driver from the selected Proton folder if they are present. Proton-CachyOS and Proton-GE are recommended. If a required file is still missing, provide it as shown below.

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

Without `fidelityfx/` and `fsr4/`, select the game's upscaler in the launcher or set `FSR=0` in the shell.

## 6. Point it at your dump

```sh
echo "/path/to/your/dump" > ../valhalla-xmem-home/game-dir.txt
```

The folder is the one that contains the title's `game.exe`. The launcher can also pick it (System, The game).

## 7. Prepare and play

```sh
vice-xmem/play.sh shaders                 # once: translates the title's shaders (about a minute)
python3 vice-xmem/launcher/valhalla.py    # the launcher
```

In the launcher, choose FSR quality and optional frame generation on the Play screen, then press Play. The default output matches the primary monitor. The **first start builds every pipeline and takes about 5–7 minutes**; later
starts take under a minute.

Under **System → Wine and Proton**, choose a Proton installation or browse to a Proton root containing `files/bin/wine` and `files/bin/wineserver`. Automatic selection searches `~/.local/share/Steam/compatibilitytools.d`, preferring `Proton-CachyOS Latest` when present and otherwise using the first installation alphabetically; if none are found, it uses system Wine. Your choice applies to shader preparation and play.

Without the launcher:

```sh
vice-xmem/play.sh                                   # 1920x1080, FSR 4 Quality
XOUT=2560x1440 FSR=1 vice-xmem/play.sh              # 1440p with FSR 4 Quality
XOUT=2560x1440 FSR=1 FG=ml vice-xmem/play.sh        # plus ML frame generation
```

**Controls:** a controller works (DualSense/DualShock through SDL). Mouse and keyboard work as on a PC: click
into the window to capture the mouse, Esc or P frees it. F3 shows or hides the stats panel.

## Troubleshooting

For a wider camera view on a Series X profile, enable **Graphics → Native ultrawide** in the launcher. For a shell launch, use `VICTORY_ULTRAWIDE=1 XOUT=3440x1440 ./vice-xmem/play.sh`. Supported sizes are 2560×1080, 3440×1440, 3840×1600, 5120×1440 and 5120×2160. The launcher uses a standard output with pillarboxing on an ultrawide monitor by default. Native ultrawide uses its own HUD layout and pause-map cursor patches. Narrower Bink movies and the opening loading screens are centered with blurred sides. Set `VICTORY_ULTRAWIDE_MEDIA=0` to disable that treatment.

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
vice-xmem/build.sh            # the program
vice-xmem/build.sh drivers    # only if patches/ changed
```

## AppImage releases

The manually triggered **Build AppImage** workflow produces an x86-64 AppImage and SHA-256 checksum as workflow artifacts. Supplying an existing tag also publishes a GitHub release; run the workflow on that tag's commit. The AppImage bundles the launcher, project executable and patched graphics drivers. Wine or Proton and the third-party DLLs above remain separate requirements.

Make the downloaded AppImage executable and run it. On first launch, accept the default data folder (`$XDG_DATA_HOME/vice-xmem`, or `~/.local/share/vice-xmem`) or select an existing installation. Put the third-party DLLs in that directory's `dlls/` folder. Change the location later under System and restart the launcher; selecting a folder does not move any files. The choice is stored in `$XDG_CONFIG_HOME/vice-xmem/launcher-home.json` (or `~/.config/vice-xmem/launcher-home.json`). An explicitly set `VALHALLA_HOME` overrides it. Select the game folder under System; Tools can import saves after backing up the existing managed saves.

The launcher checks for stable releases at startup and offers the release notes before installing. Tools also has a manual check. An update verifies the downloaded AppImage against the release checksum, retains a copy of the previous AppImage, and takes effect when reopened. The checksum detects download corruption; it is not a cryptographic signature independent of GitHub. If the original location is not writable, choose another location for the new AppImage.
