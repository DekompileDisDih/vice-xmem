#!/usr/bin/env python3
"""Valhalla launcher, by Slaktarn - adapted for Valhalla-xmem (lobomfz/VIctory-xmem base).

Settings before the game starts, a system check, shader preparation, and
Play / Stop. It starts the game through vice-xmem/play.sh with the settings as
its environment (system Wine, the folder's own RADV and prefix).
Not offered under xmem (yet): safe/low memory mode, pipeline wait, F4 capture, hardware log.

    python3 vice-xmem/launcher/valhalla.py            the window
    python3 vice-xmem/launcher/valhalla.py --dry-run  print what Play would run
    python3 vice-xmem/launcher/valhalla.py --selftest check the settings
"""
from __future__ import annotations

import json
import math
import os
import re
import shutil
import signal
import statistics
import subprocess
import struct
import sys
import tempfile
import threading
import time
from dataclasses import asdict, dataclass, field, fields
from pathlib import Path
sys.dont_write_bytecode = True
import updater
import dependencies

HERE = Path(__file__).resolve().parent
# The source tree (vice-xmem/launcher/ is in it); the runtime refuses to write in it.
REPO = Path(os.environ.get("VICTORY_LAUNCH_ROOT", str(HERE.parent.parent)))
HOME_CONFIG = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "vice-xmem" / "launcher-home.json"
HOME_OVERRIDE = bool(os.environ.get("VALHALLA_HOME"))
try:
    saved_home = json.loads(HOME_CONFIG.read_text()).get("home", "")
    if not isinstance(saved_home, str) or not Path(saved_home).is_absolute():
        saved_home = ""
except (OSError, ValueError, AttributeError):
    saved_home = ""
default_home = ((Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share") / "vice-xmem")
                if os.environ.get("VICTORY_LAUNCH_ROOT") else REPO.parent / "valhalla-xmem-home")
BASE = Path(os.environ.get("VALHALLA_HOME") or saved_home or default_home).expanduser().resolve()
os.environ["VALHALLA_HOME"] = str(BASE)
RUNTIME = Path(os.environ.get("VICTORY_RUNTIME_DIR", str(BASE))).expanduser().resolve()
DATA_ROOT = BASE / "data"
CACHE_DIR = DATA_ROOT / "cache"
SAVES_DIR = DATA_ROOT / "saves"
VKD3D_CACHE = DATA_ROOT / "vkd3d-cache"
SETTINGS_FILE = DATA_ROOT / "launcher.json"
LOG_FILE = BASE / "logs" / "play.log"
EXE = RUNTIME / "bin" / "victory.exe"
LAUNCH = REPO / "vice-xmem" / "play.sh"
GAME_EXE_NAMES = ((os.environ["GAME_EXE"],) if os.environ.get("GAME_EXE")
                  else ("game.exe", "game_scarlett_master.exe"))
FIDELITYFX = BASE / "dlls" / "fidelityfx"
CAPTURES = DATA_ROOT / "captures"
SHADER_CACHE = CACHE_DIR / "shaders"
PREPARED_VERSION = DATA_ROOT / "prepared-translator-version.txt"


def inside_repo(p: Path) -> bool:
    """Whether a path lies in the source tree (the runtime refuses that)."""
    if not (REPO / ".git").exists():
        return False
    return p.resolve().is_relative_to(REPO.resolve())


def data_env() -> dict[str, str]:
    """Let play.sh resolve SAVES, including its machine-local configuration."""
    return {}


def make_data_dirs() -> None:
    for d in (CACHE_DIR, SAVES_DIR, VKD3D_CACHE):
        d.mkdir(parents=True, exist_ok=True)


def shaders_prepared() -> bool:
    """Whether this PC has translated the game's shaders (Tools > Prepare)."""
    try:
        return any(SHADER_CACHE.iterdir())
    except OSError:
        return False


def translator_version() -> str | None:
    try:
        bundled = Path(getattr(sys, "_MEIPASS", "")) / "translator-version.txt"
        if getattr(sys, "frozen", False):
            version = bundled.read_text().strip()
            return version if version.isdecimal() else None
        source = (REPO / "crates/victory-shader/src/lib.rs").read_text()
        match = re.search(r"pub const TRANSLATOR_VERSION: u32 = (\d+);", source)
        return match.group(1) if match else None
    except OSError:
        return None


def mark_shaders_prepared() -> None:
    version = translator_version()
    if version:
        PREPARED_VERSION.parent.mkdir(parents=True, exist_ok=True)
        PREPARED_VERSION.write_text(version + "\n")


def shaders_stale() -> bool:
    version = translator_version()
    if not version or not shaders_prepared():
        return False
    try:
        return PREPARED_VERSION.read_text().strip() != version
    except OSError:
        return False  # Existing installs predate the version marker.
# The title's own key art and logo, read from its folder when the window opens.
def key_art(game_dir: Path) -> list[Path]:
    return [game_dir / "xbs_splash.png", game_dir / "xbs_logo_480.png"]


def game_executable(game_dir: Path) -> Path | None:
    return next((game_dir / name for name in GAME_EXE_NAMES if (game_dir / name).is_file()), None)

RESOLUTIONS = ["1280x720", "1600x900", "1920x1080", "2560x1440", "3840x2160"]
ULTRAWIDE_RESOLUTIONS = ("2560x1080", "3440x1440", "3840x1600", "5120x1440", "5120x2160")
# Name, render scale (of the output) for AMD FSR.
FSR_QUALITY = [
    ("Native AA", 1.0),
    ("Quality", 0.6667),
    ("Balanced", 0.5882),
    ("Performance", 0.5),
    ("Ultra Performance", 0.3333),
]
# Name, frame interval the title is paced at (ms): whole vblanks of 60 Hz, as
# on the console. (16 ms ticks put 30 fps video on a 2-2-2-3 tick cadence:
# Bink's logo video juddered, 2026-11-26.)
FRAME_CAPS = [("30 fps", "33.333"), ("60 fps", "16.667"), ("120 fps", "8.333"), ("Unlimited", "0")]
RT_PRESETS = [
    ("Stock (Series X)", "stock"),
    ("Balanced (50% rays)", "balanced"),
    ("Performance (quarter-res, 35% rays)", "performance"),
]


@dataclass
class Settings:
    resolution: str = "auto"
    fullscreen: bool = True
    ultrawide: bool = False
    upscaler: str = "fsr"  # FSR 4 Quality
    fsr_quality: str = "Quality"
    fsr4: bool = False  # not offered under xmem
    frame_generation: bool = False  # Off until enabled by the user.
    frame_generation_mode: str = "ml"  # ML (4.x); 1 selects FSR 3.1.
    frame_cap: str = "auto"
    console: str = "series-x"  # or "series-s": lighter settings, lower resolution
    reflections_hold: bool = True
    ambient: float = 0.8
    ray_tracing: bool = True
    rt_preset: str = "stock"
    safe_mode: bool = False  # without the newest, faster ways
    low_memory: bool = False  # for PCs with 16 GB
    pipeline_wait_ms: int = 30
    stats_overlay: bool = True
    skip_intro: bool = False
    mouse_keyboard: bool = True  # PC controls: mouse turns the camera (VICTORY_KBM_PC)
    mouse_sens: float = 1.0
    mouse_invert_y: bool = False
    f4_capture: bool = False  # F4 saves the next frame (for bug reports)
    hw_log: bool = True
    game_dir: str = ""  # the game's folder (its own files); empty: game/ beside Valhalla
    proton_dir: str = "auto"  # Discover Steam compatibility tools; fall back to system Wine.

    def game_path(self) -> Path:
        if self.game_dir:
            return Path(self.game_dir).expanduser()
        try:
            line = (BASE / "game-dir.txt").read_text().splitlines()[0].strip()
            if line:
                return Path(line)
        except (OSError, IndexError):
            pass
        return BASE / "game-not-set"

    @staticmethod
    def load() -> "Settings":
        try:
            data = json.loads(SETTINGS_FILE.read_text())
        except (OSError, ValueError):
            return recommended_settings()
        known = {f.name for f in fields(Settings)}
        return Settings(**{k: v for k, v in data.items() if k in known})

    def save(self) -> None:
        SETTINGS_FILE.parent.mkdir(parents=True, exist_ok=True)
        SETTINGS_FILE.write_text(json.dumps(asdict(self), indent=2))


def windows_path(p: Path) -> str:
    """The Wine drive Z: path of a Linux path."""
    return "Z:" + str(p).replace("/", "\\")


def proton_bins(directory: Path) -> tuple[Path, Path] | None:
    """Accept a Proton root containing files/bin/wine and wineserver."""
    wine, server = directory / "files/bin/wine", directory / "files/bin/wineserver"
    if all(p.is_file() and os.access(p, os.X_OK) for p in (wine, server)):
        return wine, server
    return None


def discover_proton() -> list[Path]:
    root = Path.home() / ".local/share/Steam/compatibilitytools.d"
    try:
        return sorted((p for p in root.iterdir() if proton_bins(p)),
                      key=lambda p: (p.name.casefold() != "proton-cachyos latest", p.name.casefold()))
    except OSError:
        return []


def selected_wine(s: Settings) -> tuple[Path, Path] | None:
    if s.proton_dir == "auto":
        found = discover_proton()
        if found:
            return proton_bins(found[0])
        wine = Path(os.environ.get("WINE_BIN", "/usr/bin/wine"))
        server = Path(os.environ.get("WINESERVER_BIN", "/usr/bin/wineserver"))
        return (wine, server) if all(p.is_file() and os.access(p, os.X_OK) for p in (wine, server)) else None
    if s.proton_dir == "system":
        wine, server = Path("/usr/bin/wine"), Path("/usr/bin/wineserver")
        return (wine, server) if all(p.is_file() and os.access(p, os.X_OK) for p in (wine, server)) else None
    return proton_bins(Path(s.proton_dir).expanduser())


def classify_amd_arch(gpu_name: str) -> str:
    """Classify an AMD GPU string into 'rdna4', 'rdna3', 'rdna2', or 'other'."""
    name = gpu_name.lower()
    if any(k in name for k in ("9070", "9060", "9050", "navi 48", "navi 44", "gfx12")):
        return "rdna4"
    if any(k in name for k in ("7900", "7800", "7700", "7600", "780m", "890m", "880m", "navi 31", "navi 32", "navi 33", "phoenix", "strix", "gfx11")):
        return "rdna3"
    if any(k in name for k in ("6950", "6900", "6800", "6750", "6700", "6650", "6600", "6500", "6400", "680m", "navi 21", "navi 22", "navi 23", "navi 24", "vangogh", "rembrandt", "gfx103")):
        return "rdna2"
    return "other"


def detect_hardware() -> dict[str, object]:
    """Detect GPU name, AMD RDNA generation, VRAM (GB), and system RAM (GB)."""
    ram_gb = 0.0
    try:
        for line in open("/proc/meminfo"):
            if line.startswith("MemTotal"):
                ram_gb = int(line.split()[1]) / 1024 / 1024
                break
    except OSError:
        pass
    gpu = "?"
    if shutil.which("lspci"):
        try:
            out = subprocess.run(["lspci"], capture_output=True, text=True, timeout=5).stdout
            for line in out.splitlines():
                if re.search(r"VGA|3D controller|Display controller", line):
                    gpu = line.split(": ", 1)[-1]
                    if "AMD" in gpu or "ATI" in gpu:
                        break
        except (OSError, subprocess.SubprocessError):
            pass
    vram_gb = 0.0
    try:
        for card in sorted(Path("/sys/class/drm").glob("card[0-9]*/device")):
            vendor = (card / "vendor").read_text().strip().lower() if (card / "vendor").is_file() else ""
            vram_file = card / "mem_info_vram_total"
            if vram_file.is_file():
                gb = int(vram_file.read_text().strip()) / (1024 ** 3)
                if vendor == "0x1002":
                    vram_gb = max(vram_gb, gb)
                elif vram_gb == 0.0:
                    vram_gb = gb
    except (OSError, ValueError):
        pass
    return {
        "gpu": gpu,
        "arch": classify_amd_arch(gpu),
        "vram_gb": round(vram_gb, 1),
        "ram_gb": round(ram_gb, 1),
    }


def recommended_settings(hw: dict[str, object] | None = None) -> Settings:
    """Choose sensible first-run settings based on detected AMD GPU, VRAM, and RAM."""
    info = hw if hw is not None else detect_hardware()
    arch = str(info.get("arch", "other"))
    vram_gb = float(info.get("vram_gb", 0.0))
    ram_gb = float(info.get("ram_gb", 0.0))
    s = Settings()
    if 0 < ram_gb < 24:
        s.low_memory = True
    if arch == "rdna4":
        s.console = "series-x"
        s.ray_tracing = True
        s.rt_preset = "balanced" if (0 < vram_gb <= 10.5) else "stock"
        s.fsr_quality = "Quality"
    elif arch == "rdna3":
        s.console = "series-x"
        s.ray_tracing = True
        if vram_gb >= 14.0:
            s.rt_preset = "balanced"
            s.fsr_quality = "Quality"
        else:
            s.rt_preset = "performance"
            s.fsr_quality = "Balanced"
    elif arch == "rdna2":
        if vram_gb >= 11.0:
            s.console = "series-x"
            s.ray_tracing = True
            s.rt_preset = "performance"
            s.fsr_quality = "Balanced"
        else:
            s.console = "series-s"
            s.ray_tracing = False
            s.rt_preset = "performance"
            s.fsr_quality = "Performance"
    else:
        if 0 < vram_gb <= 10.5:
            s.console = "series-s"
            s.ray_tracing = False
            s.rt_preset = "performance"
            s.fsr_quality = "Balanced"
        else:
            s.rt_preset = "balanced"
    return s


def launch_env(s: Settings, monitor_resolution: str = "1920x1080", monitor_refresh: float = 60.0, hw: dict[str, object] | None = None) -> dict[str, str]:
    """The settings as play.sh's environment."""
    try:
        monitor_width, monitor_height = (int(value) for value in monitor_resolution.lower().split("x"))
        ultrawide = monitor_height > 0 and monitor_width / monitor_height > 16 / 9 + 0.02
    except (ValueError, TypeError):
        ultrawide = False
    output = monitor_resolution if s.resolution == "auto" else s.resolution
    native_ultrawide = s.ultrawide and s.console == "series-x" and output in ULTRAWIDE_RESOLUTIONS
    if not native_ultrawide and (output in ULTRAWIDE_RESOLUTIONS or (s.resolution == "auto" and ultrawide)):
        height = int(output.split("x")[1])
        output = min(("1280x720", "1920x1080", "2560x1440", "3840x2160"),
                     key=lambda mode: abs(int(mode.split("x")[1]) - height))
    env: dict[str, str] = {
        "LOG": str(LOG_FILE),
        "XOUT": output,
        "VICTORY_FULLSCREEN": "1" if s.fullscreen else "0",
        "VICTORY_ULTRAWIDE": "1" if native_ultrawide else "0",
        "VICTORY_PILLARBOX": "1" if s.fullscreen and (ultrawide or native_ultrawide) and output != monitor_resolution else "0",
        "FSR": "1" if s.upscaler == "fsr" else "0",
        "FG": s.frame_generation_mode if s.upscaler == "fsr" and s.frame_generation else "0",
        "VICTORY_FRAME_INTERVAL_MS": (f"{1000 / monitor_refresh:.3f}" if s.frame_cap == "auto" and math.isfinite(monitor_refresh) and monitor_refresh > 0
                                      else dict(FRAME_CAPS).get(s.frame_cap, "16.667")),
        "VICTORY_AMBIENT": f"{s.ambient:g}",
        "VICTORY_PANEL": "1" if s.stats_overlay else "0",
        "VICTORY_KBM_PC": "1" if s.mouse_keyboard else "0",
        "VICTORY_MOUSE_SENS": f"{s.mouse_sens:g}",
        "VICTORY_MOUSE_INVERT_Y": "1" if s.mouse_invert_y else "0",
        "VICTORY_BVH_BUILDER": "1" if s.ray_tracing else "0",
        "GAME": str(s.game_path()),
        **data_env(),
    }
    executable = game_executable(s.game_path())
    if executable:
        env["GAME_EXE"] = executable.name
    if s.skip_intro:
        # Enter every 2 s up to 40 s: through the opening screens (as Valhalla's SKIP_INTRO).
        env["KEYS"] = ",".join(f"{t}:Enter" for t in range(8, 41, 2))
    bins = selected_wine(s)
    if bins is not None:
        env["WINE_BIN"], env["WINESERVER_BIN"] = map(str, bins)
    if s.console == "series-s":
        env["CONSOLE"] = "series-s"
    if s.upscaler == "fsr":
        env["VICTORY_FFX_SCALE"] = f"{dict(FSR_QUALITY).get(s.fsr_quality, 0.6667):g}"
    if s.ray_tracing and s.rt_preset in ("balanced", "performance"):
        env["RT_PRESET"] = s.rt_preset
    info = hw if hw is not None else detect_hardware()
    vram_gb = float(info.get("vram_gb", 0.0))
    if 0 < vram_gb <= 9.0:
        env["VICTORY_HW_BVH_VRAM_MB"] = "512"
        env["VICTORY_ROOM_PERCENT"] = "80"
    elif 9.0 < vram_gb <= 13.0:
        env["VICTORY_HW_BVH_VRAM_MB"] = "768"
        env["VICTORY_ROOM_PERCENT"] = "83"
    return env


def child_env() -> dict[str, str]:
    """Do not pass PyInstaller's private library search path to Wine."""
    env = dict(os.environ)
    if getattr(sys, "frozen", False):
        original = env.pop("LD_LIBRARY_PATH_ORIG", None)
        if original is None:
            env.pop("LD_LIBRARY_PATH", None)
        else:
            env["LD_LIBRARY_PATH"] = original
    return env


def game_pids() -> list[int]:
    """The game's process: args with `victory.exe run`."""
    out = []
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            comm = (proc / "comm").read_text().strip()
            args = (proc / "cmdline").read_bytes().replace(b"\0", b" ")
        except OSError:
            continue
        if b"victory.exe run" in args and comm != "bash":
            out.append(int(proc.name))
    return out


def last_fps() -> str | None:
    """The newest frame-rate line of the game's log, in short."""
    try:
        with open(LOG_FILE, "rb") as f:
            f.seek(0, os.SEEK_END)
            f.seek(max(0, f.tell() - 200_000))
            tail = f.read().decode(errors="replace")
    except OSError:
        return None
    lines = re.findall(r"stats: frame fps=([\d.]+) frame_ms=([\d.]+).*? draws=([\d.]+)", tail)
    if not lines:
        return None
    fps, ms, draws = lines[-1]
    return f"{float(fps):.1f} fps · {float(ms):.1f} ms a frame · {float(draws):.0f} draws"


def last_session() -> str:
    try:
        with LOG_FILE.open("rb") as stream:
            stream.seek(0, os.SEEK_END)
            stream.seek(max(0, stream.tell() - 2_000_000))
            tail = stream.read().decode(errors="replace")
        fps = [float(value) for value in re.findall(r"stats: frame fps=([\d.]+)", tail)]
        if fps:
            return f"Last session: {statistics.median(fps):.1f} FPS median across {len(fps)} logged samples"
    except (OSError, ValueError):
        pass
    return "No previous frame-rate samples"


def dll_fault(path: Path) -> str:
    """Check that a required DLL is a complete 64-bit PE image."""
    try:
        data = path.read_bytes()
        if data[:2] != b"MZ":
            return "not a Windows DLL"
        pe = struct.unpack_from("<I", data, 0x3c)[0]
        if data[pe:pe + 4] != b"PE\0\0":
            return "invalid PE header"
        machine, sections = struct.unpack_from("<HH", data, pe + 4)
        if machine != 0x8664:
            return "not an x86-64 DLL"
        if not 1 <= sections <= 96:
            return "invalid section count"
        table = pe + 24 + struct.unpack_from("<H", data, pe + 20)[0]
        end = max(sum(struct.unpack_from("<II", data, table + 40 * i + 16)) for i in range(sections))
        return "truncated DLL" if end > len(data) else ""
    except FileNotFoundError:
        return "missing"
    except (OSError, ValueError, struct.error):
        return "unreadable or invalid DLL"


def find_game_dirs(roots=None, depth=3, budget_s=3.0):
    """Search common locations for the configured executable, with a time bound."""
    if roots is None:
        home = Path.home()
        roots = [home / "Games", home / "Downloads", home / ".local/share/Steam/steamapps/common", Path("/mnt/Games"), Path("/media"), Path("/run/media")]
    deadline = time.monotonic() + budget_s
    found, seen = [], set()
    pending = [(p, 0) for p in roots]
    while pending and time.monotonic() < deadline and len(found) < 5:
        path, level = pending.pop(0)
        try:
            path = path.resolve()
            if path in seen:
                continue
            seen.add(path)
            if game_executable(path) and (path / "shaders.rpf").is_file():
                found.append(path)
                continue
            if level < depth:
                pending.extend((p, level + 1) for p in path.iterdir() if p.is_dir() and not p.name.startswith(".") and p.name not in {"target", "node_modules", "deps"})
        except OSError:
            continue
    return found


# Other programs (desktop, browser, Discord, video) may hold this much of the card's memory before the game
# starts without costing it much; above it the game's texture room shrinks.
VRAM_OTHERS_OK_GB = 1.6


def vram_in_use() -> tuple[float, float] | None:
    """(in use, all) GB of the card's own memory now, by every program (sysfs, the largest card)."""
    best = None
    for dev in Path("/sys/class/drm").glob("card[0-9]*/device"):
        try:
            total = int((dev / "mem_info_vram_total").read_text())
            used = int((dev / "mem_info_vram_used").read_text())
        except (OSError, ValueError):
            continue
        if best is None or total > best[1]:
            best = (used / 2**30, total / 2**30)
    return best


def system_info(game_dir: Path | None = None, settings: Settings | None = None) -> list[tuple[str, str, bool]]:
    """(what, found, all right) for the system check."""
    rows = []
    cpu = "?"
    try:
        for line in open("/proc/cpuinfo"):
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    rows.append(("Processor", cpu, cpu != "?"))
    hw = detect_hardware()
    ram_gb = float(hw["ram_gb"])
    rows.append(("Memory", f"{ram_gb:.0f} GB" + ("" if ram_gb >= 24 else " (Low memory auto-recommended)"), ram_gb >= 15))
    gpu = str(hw["gpu"])
    arch = str(hw["arch"])
    vram_gb = float(hw["vram_gb"])
    tag = []
    if arch != "other":
        tag.append(arch.upper())
    if vram_gb > 0:
        tag.append(f"{vram_gb:.0f} GB VRAM")
    gpu_desc = f"{gpu} ({' · '.join(tag)})" if tag and gpu != "?" else gpu
    rows.append(("Graphics card", gpu_desc, gpu != "?"))
    vram = vram_in_use()
    if vram is not None:
        used, total = vram
        if game_pids():
            rows.append(("Video memory", f"{used:.1f} of {total:.1f} GB in use (the game runs)", True))
        else:
            many = used > VRAM_OTHERS_OK_GB
            rows.append(("Video memory", f"{used:.1f} of {total:.1f} GB held by other programs"
                         + (" - close browsers, Discord and videos for more texture room" if many else ""), not many))
    wine = selected_wine(settings or Settings.load())
    rows.append(("Wine", str(wine[0]) if wine else "missing or invalid Proton/Wine (see System)", wine is not None))
    driver = (RUNTIME / "drivers" / "mesa" / "lib" / "libvulkan_radeon.so").exists()
    rows.append(("xmem driver", "found" if driver else "missing (vice-xmem/build.sh drivers)", driver))
    game_folder = game_dir or Settings.load().game_path()
    game = game_executable(game_folder)
    rows.append(("Game files", str(game_folder) if game else f"missing executable in {game_folder}", game is not None))
    rows.append(("Vice xmem build", "found" if EXE.exists() else "missing (vice-xmem/build.sh)", EXE.exists()))
    for name in ("dxgi.dll", "d3dcompiler_47.dll", "dxil.dll"):
        fault = dll_fault(BASE / "dlls" / name)
        rows.append((name, fault or "found", not fault))
    fsr = (FIDELITYFX / "amd_fidelityfx_upscaler_dx12.dll").exists()
    rows.append(("AMD FidelityFX", "found" if fsr else "missing (FSR off)", fsr))
    rows.append(("Launch script", "found" if LAUNCH.exists() else "missing", LAUNCH.exists()))
    outside = not inside_repo(DATA_ROOT)
    rows.append(("Data folder", str(DATA_ROOT) if outside else
                 f"{DATA_ROOT} is inside the source tree (set VALHALLA_HOME)", outside))
    return rows


# ---------------------------------------------------------------- the window

ACCENT = "#ff5c8a"
ACCENT2 = "#ffa14d"

STYLE = """
* { font-family: "Inter", "Noto Sans", sans-serif; font-size: 10pt; color: #eef0f3; }
QDialog, QMessageBox { background-color: #17151e; color: #eef0f3; }
QDialog QLabel, QMessageBox QLabel { background: transparent; color: #eef0f3; }
QDialog QPushButton, QMessageBox QPushButton { background: #302835; color: #f5eef4; border: 1px solid #665465;
    border-radius: 4px; padding: 7px 18px; min-width: 60px; }
QDialog QPushButton:hover, QMessageBox QPushButton:hover { background: #493246; border-color: #ff68b2; }
QProgressBar { background: #302835; border: 1px solid #665465; border-radius: 4px; min-height: 14px;
    color: #ffffff; text-align: center; }
QProgressBar::chunk { background: #e94d9b; border-radius: 3px; }
QLabel#wordmark { font-size: 22pt; font-weight: 800; font-style: italic; letter-spacing: 2px; color: #ff68b2; }
QLabel#wordmarksub { font-size: 8pt; font-weight: 600; letter-spacing: 3px; color: rgba(212,218,241,0.58); }
QLabel#credit { font-size: 9pt; color: rgba(255,255,255,0.62); }
QPushButton#nav { background: transparent; border: none; border-bottom: 2px solid transparent; padding: 8px 2px;
    margin: 0 12px; color: rgba(255,255,255,0.66); font-size: 10pt; font-weight: 600; letter-spacing: 1px; }
QPushButton#nav:hover { color: #ffffff; }
QPushButton#nav:checked { color: #ffffff; border-bottom: 2px solid """ + ACCENT + """; }
QLabel#herotitle { font-size: 30pt; font-weight: 800; color: #ffffff; }
QLabel#herosub { font-size: 11pt; color: rgba(255,255,255,0.78); }
QLabel#pagetitle { font-size: 20pt; font-weight: 700; color: #ffffff; }
QLabel#pagesub { color: rgba(255,255,255,0.65); }
QLabel#group { font-size: 8.5pt; font-weight: 700; color: rgba(255,255,255,0.55); letter-spacing: 2px; }
QLabel#rowtitle { font-size: 10.5pt; color: #f1f2f4; font-weight: 500; }
QLabel#rowdesc { font-size: 9pt; color: rgba(255,255,255,0.55); }
QFrame#rows { background: rgba(14,15,20,0.80); border: 1px solid rgba(255,255,255,0.08); border-radius: 4px; }
QFrame#divider { background: rgba(255,255,255,0.07); max-height: 1px; min-height: 1px; border: none; }
QComboBox, QSpinBox { background: rgba(255,255,255,0.06); border: 1px solid rgba(255,255,255,0.14); border-radius: 3px;
    padding: 5px 10px; min-height: 22px; min-width: 180px; }
QComboBox:hover, QSpinBox:hover { border-color: rgba(255,255,255,0.32); }
QComboBox:focus, QSpinBox:focus { border-color: """ + ACCENT + """; }
QComboBox::drop-down { border: none; width: 22px; }
QComboBox QAbstractItemView { background: #17181e; border: 1px solid #2c2e37; selection-background-color: #3a2230;
    outline: none; padding: 4px; }
QRadioButton { spacing: 10px; }
QRadioButton::indicator { width: 14px; height: 14px; border-radius: 8px; border: 2px solid rgba(255,255,255,0.4); background: transparent; }
QRadioButton::indicator:checked { border: 5px solid """ + ACCENT + """; background: #ffffff; }
QPushButton#seg, QPushButton#segfirst, QPushButton#seglast { background: rgba(10,10,14,0.55); border: 1px solid rgba(255,255,255,0.16);
    padding: 7px 18px; color: rgba(255,255,255,0.8); font-weight: 600; border-radius: 0; }
QPushButton#segfirst { border-top-left-radius: 3px; border-bottom-left-radius: 3px; }
QPushButton#seglast { border-top-right-radius: 3px; border-bottom-right-radius: 3px; }
QPushButton#seg:checked, QPushButton#segfirst:checked, QPushButton#seglast:checked {
    background: rgba(255,92,138,0.22); border-color: """ + ACCENT + """; color: #ffffff; }
QPushButton#ghost { background: rgba(10,10,14,0.55); border: 1px solid rgba(255,255,255,0.22); border-radius: 3px;
    padding: 9px 20px; color: #eef0f3; font-weight: 600; }
QPushButton#ghost:hover { border-color: rgba(255,255,255,0.5); }
QPushButton#ghost:disabled { color: rgba(255,255,255,0.3); border-color: rgba(255,255,255,0.1); }
QPushButton#play { background: qlineargradient(x1:0,y1:0,x2:1,y2:0, stop:0 """ + ACCENT + """, stop:1 """ + ACCENT2 + """);
    color: #1a0a10; border: none; border-radius: 3px; font-size: 15pt; font-weight: 800; letter-spacing: 4px; padding: 14px 64px; }
QPushButton#play:hover { background: qlineargradient(x1:0,y1:0,x2:1,y2:0, stop:0 #ff7aa0, stop:1 #ffb56e); }
QPushButton#play:disabled { background: rgba(255,255,255,0.12); color: rgba(255,255,255,0.4); }
QLabel#status { color: rgba(255,255,255,0.72); }
QLabel#chip { background: rgba(10,10,14,0.6); border: 1px solid rgba(255,255,255,0.16); border-radius: 3px;
    padding: 4px 10px; color: #f1f2f4; font-size: 9pt; font-weight: 600; }
QLabel#ok { color: #6fdc9b; } QLabel#bad { color: #ff7d6e; }
QPlainTextEdit { background: rgba(8,8,11,0.85); border: 1px solid rgba(255,255,255,0.08); border-radius: 4px;
    font-family: "JetBrains Mono", "Noto Sans Mono", monospace; font-size: 9pt; color: #c8ccd2; padding: 6px; }
QSlider::groove:horizontal { height: 4px; background: rgba(255,255,255,0.18); border-radius: 2px; }
QSlider::sub-page:horizontal { background: """ + ACCENT + """; border-radius: 2px; }
QSlider::handle:horizontal { background: #ffffff; width: 14px; margin: -6px 0; border-radius: 7px; }
QScrollArea, QScrollArea > QWidget > QWidget { border: none; background: transparent; }
QScrollBar:vertical { background: transparent; width: 8px; }
QScrollBar::handle:vertical { background: rgba(255,255,255,0.2); border-radius: 4px; min-height: 30px; }
QScrollBar::add-line, QScrollBar::sub-line { height: 0; }
QStackedWidget, QWidget#page { background: transparent; }
"""


def run_window() -> int:
    from PySide6.QtCore import QProcess, QProcessEnvironment, QRectF, QSize, Qt, QTimer, QThread, Signal
    from PySide6.QtGui import QColor, QIcon, QLinearGradient, QPainter, QPixmap
    from PySide6.QtWidgets import (
        QAbstractButton, QApplication, QButtonGroup, QComboBox, QDoubleSpinBox, QFrame, QGridLayout, QHBoxLayout, QLabel,
        QDialog, QGraphicsDropShadowEffect, QMainWindow, QMessageBox, QPlainTextEdit, QProgressBar, QPushButton, QRadioButton, QScrollArea, QSlider, QSpinBox,
        QStackedWidget, QVBoxLayout, QWidget,
    )

    app = QApplication(sys.argv)
    app.setApplicationName("Vice xmem")
    icon_root = Path(getattr(sys, "_MEIPASS", HERE))
    app.setWindowIcon(QIcon(str(icon_root / "vice-xmem.svg")))
    app.setStyleSheet(STYLE)

    class UpdateWorker(QThread):
        result = Signal(object, str)

        def __init__(self, release=None, target=None):
            super().__init__()
            self.release, self.target = release, target
            self.output = (None, "")

        def run(self):
            try:
                if self.release is None:
                    self.output = (updater.latest(), "")
                else:
                    updater.install(self.release, self.target)
                    self.output = (None, "")
            except Exception as exc:
                self.output = (None, str(exc))

    class DependencyWorker(QThread):
        progress = Signal(str)
        transfer = Signal(str, int, int)

        def __init__(self, proton):
            super().__init__()
            self.proton = proton
            self.error = ""
            self.cancel = threading.Event()

        def run(self):
            try:
                dependencies.install_missing(BASE / "dlls", self.progress.emit, self.proton, self.transfer.emit,
                                             self.cancel.is_set)
            except dependencies.DownloadCancelled:
                pass
            except Exception as exc:
                self.error = str(exc)

    class Backdrop(QWidget):
        """The title's key art over the whole window in two layers: a soft,
        blurred one deep behind and the sharp art in front. Both follow the
        mouse a little (the front one more: parallax) and drift slowly. The
        Play page shows the art; the settings pages the soft layer, darker."""

        DEPTH_FRONT = 22.0  # pixels the front layer moves, at the window's edge
        DEPTH_BACK = 9.0

        def __init__(self) -> None:
            super().__init__()
            self.art = QPixmap()
            self.dim = 0.0
            self.front = QPixmap()
            self.back = QPixmap()
            self.size_cached = (0, 0)
            self.set_game_art(Settings.load().game_path())
            self.offset = [0.0, 0.0]
            self.started = time.time()
            self.timer = QTimer(self)
            self.timer.timeout.connect(self.step)
            self.timer.start(16)

        def set_game_art(self, game_dir: Path) -> None:
            self.art = QPixmap()
            for path in key_art(game_dir):
                art = QPixmap(str(path))
                if not art.isNull():
                    self.art = art
                    break
            self.front = QPixmap()
            self.back = QPixmap()
            self.size_cached = (0, 0)
            self.update()

        def layers(self) -> None:
            w, h = self.width(), self.height()
            if self.art.isNull() or self.size_cached == (w, h):
                return
            self.size_cached = (w, h)
            # Room for the layers to move: a little larger than the window.
            margin = 1.0 + 2.6 * self.DEPTH_FRONT / max(1, min(w, h))
            cw, ch = int(w * margin), int(h * margin)
            self.front = self.art.scaled(cw, ch, Qt.KeepAspectRatioByExpanding, Qt.SmoothTransformation)
            self.back = self.soft().scaled(int(cw * 1.04), int(ch * 1.04), Qt.KeepAspectRatioByExpanding,
                                           Qt.SmoothTransformation)

        def soft(self) -> "QPixmap":
            """The art blurred (Gaussian, once), for the deep layer."""
            if getattr(self, "_soft", None) is not None:
                return self._soft
            pix = self.art.scaled(640, 360, Qt.KeepAspectRatioByExpanding, Qt.SmoothTransformation)
            try:
                import io
                from PIL import Image, ImageFilter
                from PySide6.QtCore import QBuffer, QByteArray, QIODevice
                data = QByteArray()
                buf = QBuffer(data)
                buf.open(QIODevice.WriteOnly)
                pix.save(buf, "PNG")
                im = Image.open(io.BytesIO(bytes(data))).convert("RGB").filter(ImageFilter.GaussianBlur(14))
                out = io.BytesIO()
                im.save(out, "PNG")
                blurred = QPixmap()
                blurred.loadFromData(out.getvalue())
                self._soft = blurred
            except Exception:
                self._soft = pix.scaled(40, 22, Qt.IgnoreAspectRatio, Qt.SmoothTransformation)
            return self._soft

        def step(self) -> None:
            if not self.isVisible():
                return
            from PySide6.QtGui import QCursor
            pos = self.mapFromGlobal(QCursor.pos())
            w, h = max(1, self.width()), max(1, self.height())
            target = [max(-1.0, min(1.0, (pos.x() - w / 2) / (w / 2))),
                      max(-1.0, min(1.0, (pos.y() - h / 2) / (h / 2)))]
            t = time.time() - self.started
            target[0] += 0.18 * math.sin(t * 0.11)
            target[1] += 0.12 * math.cos(t * 0.08)
            moved = False
            for i in range(2):
                new = self.offset[i] + (target[i] - self.offset[i]) * 0.06
                moved |= abs(new - self.offset[i]) > 0.002
                self.offset[i] = new
            if moved:
                self.update()

        def draw(self, p: "QPainter", pix: "QPixmap", depth: float) -> None:
            w, h = self.width(), self.height()
            x = (w - pix.width()) / 2 - self.offset[0] * depth
            y = (h - pix.height()) / 2 - self.offset[1] * depth
            p.drawPixmap(int(x), int(y), pix)

        def paintEvent(self, _event: object) -> None:
            self.layers()
            p = QPainter(self)
            p.setRenderHint(QPainter.SmoothPixmapTransform)
            w, h = self.width(), self.height()
            p.fillRect(self.rect(), QColor("#0b0b10"))
            if not self.back.isNull():
                self.draw(p, self.back, self.DEPTH_BACK)
            if not self.front.isNull() and self.dim < 0.3:
                p.setOpacity(1.0 - self.dim / 0.3)
                self.draw(p, self.front, self.DEPTH_FRONT)
                p.setOpacity(1.0)
            top = QLinearGradient(0, 0, 0, 130)
            top.setColorAt(0, QColor(6, 6, 10, 220))
            top.setColorAt(1, QColor(6, 6, 10, 0))
            p.fillRect(0, 0, w, 130, top)
            bottom = QLinearGradient(0, h * 0.42, 0, h)
            bottom.setColorAt(0, QColor(6, 6, 10, 0))
            bottom.setColorAt(1, QColor(6, 6, 10, 240))
            p.fillRect(0, int(h * 0.42), w, h - int(h * 0.42), bottom)
            left = QLinearGradient(0, 0, w * 0.6, 0)
            left.setColorAt(0, QColor(6, 6, 10, 180))
            left.setColorAt(1, QColor(6, 6, 10, 0))
            p.fillRect(0, 0, int(w * 0.6), h, left)
            if self.dim:
                p.fillRect(self.rect(), QColor(8, 8, 12, int(255 * self.dim)))

    class Toggle(QAbstractButton):
        """A switch."""

        def __init__(self) -> None:
            super().__init__()
            self.setCheckable(True)
            self.setCursor(Qt.PointingHandCursor)

        def sizeHint(self) -> QSize:
            return QSize(40, 22)

        def paintEvent(self, _event: object) -> None:
            p = QPainter(self)
            p.setRenderHint(QPainter.Antialiasing)
            on = self.isChecked()
            track = QColor(ACCENT) if on else QColor("#3a3f47")
            if not self.isEnabled():
                track = QColor("#2a2e34")
            p.setPen(Qt.NoPen)
            p.setBrush(track)
            p.drawRoundedRect(QRectF(0, 2, 40, 18), 9, 9)
            p.setBrush(QColor("#ffffff" if self.isEnabled() else "#6b7079"))
            x = 22 if on else 2
            p.drawEllipse(QRectF(x, 4, 14, 14))

    def label(text: str, name: str, wrap: bool = False) -> QLabel:
        l = QLabel(text)
        l.setObjectName(name)
        l.setWordWrap(wrap)
        return l

    class Rows(QFrame):
        """A group of settings rows: title and description left, control right."""

        def __init__(self) -> None:
            super().__init__()
            self.setObjectName("rows")
            self.box = QVBoxLayout(self)
            self.box.setContentsMargins(0, 0, 0, 0)
            self.box.setSpacing(0)
            self.count = 0

        def add(self, title: str, desc: str, control: QWidget) -> QWidget:
            if self.count:
                d = QFrame()
                d.setObjectName("divider")
                self.box.addWidget(d)
            row = QWidget()
            h = QHBoxLayout(row)
            h.setContentsMargins(18, 12, 18, 12)
            text = QVBoxLayout()
            text.setSpacing(2)
            text.addWidget(label(title, "rowtitle"))
            if desc:
                text.addWidget(label(desc, "rowdesc", True))
            h.addLayout(text, 1)
            h.addSpacing(24)
            h.addWidget(control, 0, Qt.AlignRight | Qt.AlignVCenter)
            self.box.addWidget(row)
            self.count += 1
            return row

    def page(title: str, subtitle: str) -> tuple[QScrollArea, QVBoxLayout]:
        inner = QWidget()
        inner.setObjectName("page")
        inner.setMaximumWidth(900)
        v = QVBoxLayout(inner)
        v.setContentsMargins(48, 26, 48, 30)
        v.setSpacing(8)
        v.addWidget(label(title, "pagetitle"))
        v.addWidget(label(subtitle, "pagesub", True))
        v.addSpacing(14)
        area = QScrollArea()
        area.setWidgetResizable(True)
        area.setWidget(inner)
        return area, v

    def group(v: QVBoxLayout, name: str) -> Rows:
        v.addSpacing(8)
        v.addWidget(label(name.upper(), "group"))
        v.addSpacing(2)
        rows = Rows()
        v.addWidget(rows)
        return rows

    class Window(QMainWindow):
        def __init__(self) -> None:
            super().__init__()
            self.s = Settings.load()
            self.loading = True
            self.started_at = 0.0
            self.game: subprocess.Popen | None = None
            self.tool: QProcess | None = None
            self.update_worker = None
            self.dependency_worker = None
            self.quit_after_download = False
            self.release = None
            self.loading_dialog = None
            self.loading_phase = None
            self.log_offset = 0
            self.log_mtime = 0
            self.setWindowTitle("Vice xmem")
            self.resize(1120, 740)
            self.setMinimumSize(980, 640)
            self.backdrop = Backdrop()
            self.setCentralWidget(self.backdrop)
            v = QVBoxLayout(self.backdrop)
            v.setContentsMargins(0, 0, 0, 0)
            v.setSpacing(0)

            # The top bar.
            bar = QHBoxLayout()
            bar.setContentsMargins(40, 18, 40, 0)
            brand = QWidget()
            brand_layout = QVBoxLayout(brand)
            brand_layout.setContentsMargins(4, 0, 4, 0)
            brand_layout.setSpacing(0)
            wordmark = label("Vice", "wordmark")
            wordmark.setFixedHeight(30)
            glow = QGraphicsDropShadowEffect(wordmark)
            glow.setBlurRadius(18)
            glow.setColor(QColor(255, 53, 164, 190))
            glow.setOffset(0, 0)
            wordmark.setGraphicsEffect(glow)
            brand_layout.addWidget(wordmark)
            submark = label("xmem", "wordmarksub")
            submark.setFixedHeight(12)
            brand_layout.addWidget(submark, alignment=Qt.AlignRight)
            bar.addWidget(brand)
            bar.addSpacing(34)
            self.stack = QStackedWidget()
            self.nav = QButtonGroup(self)
            for i, name in enumerate(["PLAY", "GRAPHICS", "PERFORMANCE", "SYSTEM", "TOOLS"]):
                b = QPushButton(name)
                b.setObjectName("nav")
                b.setCheckable(True)
                b.setCursor(Qt.PointingHandCursor)
                b.clicked.connect(lambda _=False, i=i: self.go(i))
                self.nav.addButton(b, i)
                bar.addWidget(b)
            bar.addStretch(1)
            self.side_status = label("", "credit")
            bar.addWidget(self.side_status)
            bar.addSpacing(18)
            v.addLayout(bar)
            v.addWidget(self.stack, 1)

            self.build_play()
            self.build_graphics()
            self.build_performance()
            self.build_system()
            self.build_tools()

            self.nav.button(0).setChecked(True)
            self.show_settings()
            self.connect_changes()
            self.loading = False
            self.timer = QTimer(self)
            self.timer.timeout.connect(self.tick)
            self.timer.start(2000)
            self.loading_timer = QTimer(self)
            self.loading_timer.timeout.connect(self.poll_loading_log)
            self.loading_timer.start(500)
            self.tick()
            if not HOME_OVERRIDE and not HOME_CONFIG.exists():
                QTimer.singleShot(0, self.first_run_home)
            if os.environ.get("APPIMAGE"):
                QTimer.singleShot(1000, lambda: self.check_updates(silent=True))

        # Pages.
        def go(self, i: int) -> None:
            self.stack.setCurrentIndex(i)
            self.backdrop.dim = 0.0 if i == 0 else 0.5
            self.backdrop.update()

        def build_play(self) -> None:
            hero = QWidget()
            hero.setObjectName("page")
            v = QVBoxLayout(hero)
            v.setContentsMargins(48, 20, 48, 40)
            v.setSpacing(10)
            v.addStretch(1)
            rows = group(v, "AMD FidelityFX")
            self.upscaler = QComboBox()
            self.upscaler.addItem("FSR 4.1.2 upscaling", "fsr")
            self.upscaler.addItem("Game upscaling", "game")
            rows.add("Upscaling", "FSR 4 uses AMD's upscaler; the game option uses its own.", self.upscaler)
            self.fsr_quality = QComboBox()
            for name, scale in FSR_QUALITY:
                self.fsr_quality.addItem(f"{name} ({scale * 100:.0f}%)", name)
            rows.add("FSR quality", "Rendering resolution before FSR upscales to the output.", self.fsr_quality)
            self.frame_generation = QComboBox()
            self.frame_generation.addItem("Off", "0")
            self.frame_generation.addItem("FSR ML (4.x)", "ml")
            self.frame_generation.addItem("FSR 3.1", "1")
            rows.add("Frame generation", "Requires FSR upscaling. ML may fall back to FSR 3.1 if unsupported.", self.frame_generation)
            self.ray_tracing = Toggle()
            rows.add("Ray tracing", "Enable the BVH builder used by the game's ray-traced lighting.", self.ray_tracing)
            self.rt_preset = QComboBox()
            for name, value in RT_PRESETS:
                self.rt_preset.addItem(name, value)
            rows.add("RT preset", "Ray-traced GI quality. Balanced halves rays; Performance uses quarter-res RT for higher FPS.", self.rt_preset)
            self.fsr4 = Toggle()
            self.chips = QHBoxLayout()
            self.chips.setSpacing(8)
            self.chip_labels = [label("", "chip") for _ in range(5)]
            for c in self.chip_labels:
                self.chips.addWidget(c)
            self.chips.addStretch(1)
            v.addLayout(self.chips)
            v.addSpacing(14)
            row = QHBoxLayout()
            row.setSpacing(12)
            self.play_button = QPushButton("PLAY")
            self.play_button.setObjectName("play")
            self.play_button.setCursor(Qt.PointingHandCursor)
            self.play_button.clicked.connect(self.play)
            row.addWidget(self.play_button)
            self.stop_button = QPushButton("STOP")
            self.stop_button.setObjectName("ghost")
            self.stop_button.clicked.connect(self.stop)
            row.addWidget(self.stop_button)
            row.addSpacing(10)
            self.status = label("", "status")
            row.addWidget(self.status, 1)
            v.addLayout(row)
            self.checks_line = label("", "rowdesc", True)
            v.addWidget(self.checks_line)
            self.last_session_label = label(last_session(), "rowdesc", True)
            v.addWidget(self.last_session_label)
            self.summary_labels = {}
            self.stack.addWidget(hero)

        def build_graphics(self) -> None:
            area, v = page("Graphics", "Picture and AMD FidelityFX. Changes apply the next time the game starts.")
            rows = group(v, "Display")
            self.fullscreen = Toggle()
            rows.add("Borderless fullscreen", "Fill the primary monitor without window borders.", self.fullscreen)
            self.ultrawide = Toggle()
            rows.add("Native ultrawide", "Experimental wider camera view on supported Series X outputs.", self.ultrawide)
            self.resolution = QComboBox()
            self.resolution.addItem("Match primary monitor", "auto")
            for resolution in (*RESOLUTIONS, *ULTRAWIDE_RESOLUTIONS):
                self.resolution.addItem(resolution, resolution)
            rows.add("Output resolution", "The size the game renders its frame for.", self.resolution)
            self.frame_cap = QComboBox()
            self.frame_cap.addItem("Match primary monitor", "auto")
            for name, _ in FRAME_CAPS:
                self.frame_cap.addItem(name, name)
            rows.add("Frame rate cap", "Match the monitor refresh rate, or choose a fixed frame rate.", self.frame_cap)
            rows = group(v, "Lighting")
            slider = QWidget()
            sh = QHBoxLayout(slider)
            sh.setContentsMargins(0, 0, 0, 0)
            self.ambient = QSlider(Qt.Horizontal)
            self.ambient.setRange(40, 140)
            self.ambient.setFixedWidth(150)
            self.ambient_label = label("", "rowdesc")
            self.ambient_label.setFixedWidth(34)
            sh.addWidget(self.ambient)
            sh.addWidget(self.ambient_label)
            rows.add("Indirect light", "The strength of the light that stands in for ray-traced bounce light.", slider)
            self.reflections_hold = Toggle()
            v.addStretch(1)
            self.stack.addWidget(area)

        def build_performance(self) -> None:
            area, v = page("Performance", "The console the game believes it runs on, and how Vice xmem works.")
            rows = group(v, "Console profile")
            self.console_profile = QComboBox()
            self.console_profile.addItem("Series X (recommended)", "series-x")
            self.console_profile.addItem("Series S (experimental)", "series-s")
            rows.add("Game profile", "Series X is recommended. Series S uses lighter settings but has failed to start in testing.",
                     self.console_profile)
            rows = group(v, "Engine")
            self.safe_mode = Toggle()
            self.low_memory = Toggle()
            self.pipeline_wait = QSpinBox()
            self.pipeline_wait.setRange(0, 500)
            self.pipeline_wait.setSuffix(" ms")
            rows = group(v, "While playing")
            self.stats_overlay = Toggle()
            rows.add("Stats overlay", "Real and final fps and the frame's parts. F3 shows and hides it.",
                     self.stats_overlay)
            self.skip_intro = Toggle()
            rows.add("Skip the intro", "Presses Enter through the opening screens.", self.skip_intro)
            rows = group(v, "Controls")
            self.mouse_keyboard = Toggle()
            rows.add("Mouse and keyboard", "PC controls: click into the window and the mouse turns the camera, "
                     "left/right button shoot/aim. Esc or P frees the mouse, F2 switches it on and off.",
                     self.mouse_keyboard)
            self.mouse_sens = QDoubleSpinBox()
            self.mouse_sens.setRange(0.1, 10.0)
            self.mouse_sens.setSingleStep(0.1)
            self.mouse_sens.setDecimals(1)
            rows.add("Mouse sensitivity", "How far the camera turns per mouse pixel (1.0: 0.065 degrees, a full turn in about 5,500 pixels).", self.mouse_sens)
            self.mouse_invert_y = Toggle()
            rows.add("Invert mouse Y", "Mouse forward looks down.", self.mouse_invert_y)
            self.f4_capture = Toggle()
            self.hw_log = Toggle()
            v.addStretch(1)
            self.stack.addWidget(area)

        def build_system(self) -> None:
            area, v = page("System", "What Vice xmem found on this PC.")
            rows = group(v, "Data folder")
            change_home = QPushButton("Change…")
            change_home.setObjectName("ghost")
            change_home.clicked.connect(self.choose_home)
            rows.add("Data location", f"{BASE} — saves, settings, caches and DLLs. Changing this requires a restart.", change_home)
            rows = group(v, "The game")
            self.game_label = label(str(self.s.game_path()), "rowdesc")
            cell = QWidget()
            ch = QHBoxLayout(cell)
            ch.setContentsMargins(0, 0, 0, 0)
            ch.addWidget(self.game_label)
            change = QPushButton("Change…")
            change.setObjectName("ghost")
            change.clicked.connect(self.choose_game_dir)
            ch.addWidget(change)
            rows.add("Game folder", "Your own copy of the game (the folder with game.exe or game_scarlett_master.exe). "
                     "Vice xmem ships without any game files.", cell)
            find_game = QPushButton("Find game")
            find_game.setObjectName("ghost")
            find_game.clicked.connect(self.find_game)
            rows.add("Find game", "Search common game folders for your executable and shader archive.", find_game)
            rows = group(v, "Wine and Proton")
            cell = QWidget()
            ch = QHBoxLayout(cell)
            ch.setContentsMargins(0, 0, 0, 0)
            self.proton_choice = QComboBox()
            self.proton_choice.addItem("Automatic (prefer Proton-CachyOS, then system Wine)", "auto")
            self.proton_choice.addItem("System Wine", "system")
            for path in discover_proton():
                self.proton_choice.addItem(path.name, str(path))
            if self.proton_choice.findData(self.s.proton_dir) < 0:
                self.proton_choice.addItem(self.s.proton_dir, self.s.proton_dir)
            self.proton_choice.setCurrentIndex(self.proton_choice.findData(self.s.proton_dir))
            self.proton_choice.currentIndexChanged.connect(self.proton_changed)
            ch.addWidget(self.proton_choice)
            browse = QPushButton("Browse…")
            browse.setObjectName("ghost")
            browse.clicked.connect(self.choose_proton)
            ch.addWidget(browse)
            rows.add("Proton", "Proton-CachyOS or Proton-GE is recommended. Select a folder containing files/bin/wine and wineserver.", cell)
            rows = group(v, "This PC")
            for what, found, ok in system_info(settings=self.s):
                value = label(found, "rowdesc")
                if what == "Wine":
                    self.wine_status = value
                value.setAlignment(Qt.AlignRight | Qt.AlignVCenter)
                cell = QWidget()
                ch = QHBoxLayout(cell)
                ch.setContentsMargins(0, 0, 0, 0)
                ch.addWidget(value)
                indicator = label("●", "ok" if ok else "bad")
                if what == "Wine":
                    self.wine_indicator = indicator
                ch.addWidget(indicator)
                rows.add(what, "", cell)
            v.addStretch(1)
            self.stack.addWidget(area)

        def build_tools(self) -> None:
            area, v = page("Tools", "Preparation and files.")
            rows = group(v, "Preparation")
            self.dependencies_button = QPushButton("Download")
            self.dependencies_button.setObjectName("ghost")
            self.dependencies_button.clicked.connect(self.download_dependencies)
            rows.add("Runtime DLLs", "Download missing DXVK, DXIL, D3DCompiler and FidelityFX files; reuse files from the selected Proton.", self.dependencies_button)
            self.prepare_button = QPushButton("Prepare")
            self.prepare_button.setObjectName("ghost")
            self.prepare_button.clicked.connect(self.prepare)
            rows.add("Shaders and pipelines", "After an update: translates every shader and builds the pipelines "
                     "the game used ahead, so the first minutes stutter less.", self.prepare_button)
            self.dependencies_status = label("", "rowdesc", True)
            self.dependencies_progress = QProgressBar()
            self.dependencies_status.hide()
            self.dependencies_progress.hide()
            v.addWidget(self.dependencies_status)
            v.addWidget(self.dependencies_progress)
            rows = group(v, "Files")
            b = QPushButton("Check")
            b.setObjectName("ghost")
            b.clicked.connect(lambda: self.check_updates())
            rows.add("Updates", "Check for the latest stable release and read its notes.", b)
            b = QPushButton("Import")
            b.setObjectName("ghost")
            b.clicked.connect(self.import_saves)
            rows.add("Import saves", "Copy saves into the managed folder and back up existing saves. A SAVES override can select another folder.", b)
            b = QPushButton("Open")
            b.setObjectName("ghost")
            b.clicked.connect(lambda: self.open_path(LOG_FILE))
            rows.add("The game's log", str(LOG_FILE), b)
            b = QPushButton("Open")
            b.setObjectName("ghost")
            b.clicked.connect(lambda: self.open_path(CAPTURES))
            rows.add("Captures", str(CAPTURES), b)
            b = QPushButton("Copy")
            b.setObjectName("ghost")
            b.clicked.connect(self.copy_report)
            rows.add("Diagnostic report", "Copy system details and the end of the game log; review it before sharing.", b)
            b = QPushButton("Clear…")
            b.setObjectName("ghost")
            b.clicked.connect(self.clear_caches)
            rows.add("Clear caches", "Remove generated caches. Saves and launcher settings are kept.", b)
            v.addSpacing(10)
            v.addWidget(label("OUTPUT", "group"))
            self.console_out = QPlainTextEdit()
            self.console_out.setReadOnly(True)
            self.console_out.setMinimumHeight(220)
            v.addWidget(self.console_out, 1)
            self.stack.addWidget(area)

        # Settings <-> widgets.
        def toggles(self) -> list:
            return [self.fullscreen, self.ultrawide, self.fsr4, self.reflections_hold, self.ray_tracing, self.safe_mode,
                    self.low_memory, self.stats_overlay, self.skip_intro, self.f4_capture, self.hw_log,
                    self.mouse_keyboard, self.mouse_invert_y]

        def connect_changes(self) -> None:
            for w in (self.resolution, self.frame_cap, self.upscaler, self.fsr_quality, self.frame_generation, self.rt_preset, self.console_profile):
                w.currentIndexChanged.connect(self.changed)
            for w in self.toggles():
                w.toggled.connect(self.changed)
            self.ambient.valueChanged.connect(self.changed)
            self.pipeline_wait.valueChanged.connect(self.changed)
            self.mouse_sens.valueChanged.connect(self.changed)

        def show_settings(self) -> None:
            s = self.s
            self.loading = True
            if self.resolution.findData(s.resolution) < 0:
                self.resolution.addItem(s.resolution, s.resolution)
            self.resolution.setCurrentIndex(self.resolution.findData(s.resolution))
            self.fullscreen.setChecked(s.fullscreen)
            self.ultrawide.setChecked(s.ultrawide)
            self.frame_cap.setCurrentIndex(max(0, self.frame_cap.findData(s.frame_cap)))
            self.ambient.setValue(int(round(s.ambient * 100)))
            self.reflections_hold.setChecked(s.reflections_hold)
            self.ray_tracing.setChecked(s.ray_tracing)
            self.rt_preset.setCurrentIndex(max(0, self.rt_preset.findData(s.rt_preset)))
            self.upscaler.setCurrentIndex(max(0, self.upscaler.findData(s.upscaler)))
            self.fsr_quality.setCurrentIndex(max(0, self.fsr_quality.findData(s.fsr_quality)))
            self.fsr4.setChecked(s.fsr4)
            self.frame_generation.setCurrentIndex(max(0, self.frame_generation.findData(s.frame_generation_mode if s.frame_generation else "0")))
            self.console_profile.setCurrentIndex(max(0, self.console_profile.findData(s.console)))
            self.safe_mode.setChecked(s.safe_mode)
            self.low_memory.setChecked(s.low_memory)
            self.pipeline_wait.setValue(int(s.pipeline_wait_ms))
            self.stats_overlay.setChecked(s.stats_overlay)
            self.skip_intro.setChecked(s.skip_intro)
            self.mouse_keyboard.setChecked(s.mouse_keyboard)
            self.mouse_sens.setValue(float(s.mouse_sens))
            self.mouse_invert_y.setChecked(s.mouse_invert_y)
            self.f4_capture.setChecked(s.f4_capture)
            self.hw_log.setChecked(s.hw_log)
            self.refresh()
            self.loading = False

        def read_settings(self) -> None:
            s = self.s
            s.resolution = self.resolution.currentData()
            s.fullscreen = self.fullscreen.isChecked()
            s.ultrawide = self.ultrawide.isChecked()
            s.frame_cap = self.frame_cap.currentData()
            s.ambient = self.ambient.value() / 100
            s.reflections_hold = self.reflections_hold.isChecked()
            s.ray_tracing = self.ray_tracing.isChecked()
            s.rt_preset = self.rt_preset.currentData()
            s.upscaler = self.upscaler.currentData()
            s.fsr_quality = self.fsr_quality.currentData()
            s.fsr4 = self.fsr4.isChecked()
            fg = self.frame_generation.currentData()
            s.frame_generation = fg != "0"
            if s.frame_generation:
                s.frame_generation_mode = fg
            s.console = self.console_profile.currentData()
            s.safe_mode = self.safe_mode.isChecked()
            s.low_memory = self.low_memory.isChecked()
            s.pipeline_wait_ms = self.pipeline_wait.value()
            s.stats_overlay = self.stats_overlay.isChecked()
            s.skip_intro = self.skip_intro.isChecked()
            s.mouse_keyboard = self.mouse_keyboard.isChecked()
            s.mouse_sens = round(self.mouse_sens.value(), 1)
            s.mouse_invert_y = self.mouse_invert_y.isChecked()
            s.f4_capture = self.f4_capture.isChecked()
            s.hw_log = self.hw_log.isChecked()

        def refresh(self) -> None:
            s = self.s
            fsr = self.upscaler.currentData() == "fsr"
            for w in (self.fsr_quality, self.frame_generation):
                w.setEnabled(fsr)
            self.rt_preset.setEnabled(self.ray_tracing.isChecked())
            self.ambient_label.setText(f"{self.ambient.value() / 100:.2f}")
            up = f"FSR 4 {s.fsr_quality}" if s.upscaler == "fsr" else "GAME UPSCALER"
            chips = [self.monitor_resolution() if s.resolution == "auto" else s.resolution, up.upper(),
                     "FRAME GENERATION" if s.upscaler == "fsr" and s.frame_generation else "NO FRAME GENERATION",
                     "SERIES S" if s.console == "series-s" else "SERIES X",
                     f"{self.monitor_refresh():g} FPS" if s.frame_cap == "auto" else s.frame_cap.upper()]
            for c, text in zip(self.chip_labels, chips):
                c.setText(text)
            info = system_info(settings=self.s)
            self.wine_status.setText(next(found for what, found, _ in info if what == "Wine"))
            wine_ok = next(ok for what, _, ok in info if what == "Wine")
            self.wine_indicator.setObjectName("ok" if wine_ok else "bad")
            self.wine_indicator.style().unpolish(self.wine_indicator)
            self.wine_indicator.style().polish(self.wine_indicator)
            bad = [what for what, _, ok in info if not ok and what != "Video memory"]
            crowded = [found for what, found, ok in info if not ok and what == "Video memory"]
            line = ("Everything Vice xmem needs is in place." if not bad
                    else "Missing: " + ", ".join(bad) + "  (see System)")
            if crowded:
                line += "  Video memory: " + crowded[0].split(" - ")[0] + "."
            self.checks_line.setText(line)
            for w in self.toggles():
                w.update()

        def changed(self, *_: object) -> None:
            if self.loading:
                return
            self.read_settings()
            self.refresh()
            self.s.save()
            self.tick()

        def monitor_resolution(self) -> str:
            screen = QApplication.primaryScreen()
            if screen is None:
                return "1920x1080"
            size = screen.geometry().size()
            scale = screen.devicePixelRatio()
            return f"{round(size.width() * scale)}x{round(size.height() * scale)}"

        def monitor_refresh(self) -> float:
            screen = QApplication.primaryScreen()
            rate = screen.refreshRate() if screen else 60.0
            return rate if math.isfinite(rate) and rate > 0 else 60.0

        # Play, stop and the status.
        def play(self) -> None:
            if self.dependency_worker is not None and self.dependency_worker.isRunning():
                QMessageBox.information(self, "Runtime DLLs", "Wait for the downloads to finish.")
                return
            if self.update_worker is not None and self.update_worker.isRunning():
                QMessageBox.information(self, "Updates", "Wait for the update operation to finish.")
                return
            if game_pids():
                QMessageBox.information(self, "Vice xmem", "The game is running already.")
                return
            missing = [what for what, _, ok in system_info(settings=self.s) if not ok and what in
                       ("Wine", "xmem driver", "Game files", "Vice xmem build", "Launch script", "Data folder", "dxgi.dll", "d3dcompiler_47.dll", "dxil.dll")]
            if self.upscaler.currentData() == "fsr":
                for path in (FIDELITYFX / "amd_fidelityfx_upscaler_dx12.dll",
                             BASE / "dlls/fsr4/amdxc64.dll", BASE / "dlls/fsr4/amdxcffx64.dll"):
                    if not path.is_file():
                        missing.append(str(path))
                if self.frame_generation.currentData() != "0":
                    path = FIDELITYFX / "amd_fidelityfx_framegeneration_dx12.dll"
                    if not path.is_file():
                        missing.append(str(path))
            if missing:
                required = {"dxgi.dll", "dxil.dll", "d3dcompiler_47.dll"}
                if self.upscaler.currentData() == "fsr":
                    required.add("fidelityfx/amd_fidelityfx_upscaler_dx12.dll")
                    if self.frame_generation.currentData() != "0":
                        required.add("fidelityfx/amd_fidelityfx_framegeneration_dx12.dll")
                downloadable = any(relative in required and not (BASE / "dlls" / relative).is_file()
                                   for _, _, _, relative in dependencies.SOURCES)
                bins = selected_wine(self.s)
                proton = bins[0].parent.parent.parent if bins and bins[0].parent.parent.name == "files" else None
                copyable = bool(proton and self.upscaler.currentData() == "fsr" and any(
                    source.is_file() and not (BASE / "dlls/fsr4" / name).is_file()
                    for source, name in ((proton / "files/lib/wine/x86_64-windows/amdxc64.dll", "amdxc64.dll"),
                                         (proton / "contrib/amdxcffx64.dll", "amdxcffx64.dll"))))
                text = "Missing:\n" + "\n".join(missing)
                if downloadable or copyable:
                    text += "\n\nDownload available DLLs and copy available files from the selected Proton? Other missing items may still need to be supplied manually."
                    if QMessageBox.question(self, "Missing components", text) == QMessageBox.Yes:
                        self.download_dependencies()
                else:
                    QMessageBox.warning(self, "Missing components", text)
                return
            self.read_settings()
            self.s.save()
            if shaders_stale() and QMessageBox.question(self, "Shader update", "The shader translator changed. Prepare shaders again before playing? This can take several minutes.") == QMessageBox.Yes:
                self.play_after_prepare = True
                self.go(4)
                self.nav.button(4).setChecked(True)
                self.prepare()
                return
            if shaders_prepared() and not PREPARED_VERSION.exists():
                try:
                    mark_shaders_prepared()
                except OSError:
                    pass
            # The first start on a PC: the shaders are translated and the
            # pipelines built first (else the world is black while they are
            # made in play), then the game starts by itself.
            if not shaders_prepared():
                self.play_after_prepare = True
                self.status.setText("First start: preparing the shaders (a few minutes, once)…")
                self.go(4)
                self.nav.button(4).setChecked(True)
                self.prepare()
                return
            env = child_env()
            env.update(launch_env(self.s, self.monitor_resolution(), self.monitor_refresh()))
            make_data_dirs()
            (BASE / "logs").mkdir(exist_ok=True)
            try:
                self.log_mtime = LOG_FILE.stat().st_mtime_ns
            except OSError:
                self.log_mtime = 0
            self.log_offset = 0
            self.log_pending = ""
            self.show_loading("Starting game", "Checking and preparing shader and pipeline caches…", "game")
            self.game = subprocess.Popen(["bash", str(LAUNCH)], cwd=REPO, env=env,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                         start_new_session=True)
            self.stopping = False
            self.started_at = time.time()
            self.tick()

        def stop(self) -> None:
            self.stopping = True
            for pid in game_pids():
                try:
                    os.kill(pid, signal.SIGTERM)
                except OSError:
                    pass
            self.tick()

        def tick(self) -> None:
            running = bool(game_pids()) or (self.game is not None and self.game.poll() is None)
            if self.game is not None and self.game.poll() is not None:
                code = self.game.returncode
                self.game = None
                self.last_session_label.setText(last_session())
                if code and not getattr(self, "stopping", False):
                    QMessageBox.warning(self, "Game stopped", f"The game exited with code {code}. Open the log or copy a diagnostic report from Tools.")
            self.play_button.setEnabled(not running)
            self.stop_button.setEnabled(running)
            if running:
                secs = int(time.time() - self.started_at) if self.started_at else 0
                fps = last_fps() if secs > 5 or not self.started_at else None
                text = "Running" + (f"  ·  {secs // 60}:{secs % 60:02d}" if self.started_at else "")
                if fps:
                    text += f"  ·  {fps}"
                self.status.setText(text)
                self.side_status.setText("●  GAME RUNNING")
            else:
                s = self.s
                parts = [s.resolution,
                         (f"FSR 4 {s.fsr_quality}" if s.upscaler == "fsr" else "Game upscaler"),
                         ("Frame generation" if s.upscaler == "fsr" and s.frame_generation else None),
                         ("Series S" if s.console == "series-s" else "Series X"), s.frame_cap]
                self.status.setText("Ready")
                self.side_status.setText("")

        # Tools.
        def prepare(self) -> None:
            if self.dependency_worker is not None and self.dependency_worker.isRunning():
                QMessageBox.information(self, "Runtime DLLs", "Wait for the downloads to finish.")
                return
            if self.update_worker is not None and self.update_worker.isRunning():
                QMessageBox.information(self, "Updates", "Wait for the update operation to finish.")
                return
            if self.tool is not None:
                return
            if selected_wine(self.s) is None:
                QMessageBox.warning(self, "Wine and Proton", "The selected Proton or Wine installation is missing or invalid. Choose a valid installation under System.")
                return
            if inside_repo(DATA_ROOT):
                QMessageBox.warning(self, "Vice xmem", f"{DATA_ROOT} is inside the source tree: "
                                    "set VALHALLA_HOME to a folder outside it (docs/asset-policy.md).")
                return
            make_data_dirs()
            self.console_out.clear()
            self.show_loading("Preparing shaders", "Scanning and translating shaders. This can take several minutes.", "shaders")
            # The shaders; the pipelines are built at the first Play (a few minutes, once).
            steps = [["bash", str(LAUNCH), "shaders"]]
            env = child_env()
            env.update(launch_env(self.s, self.monitor_resolution(), self.monitor_refresh()))
            self.prepare_button.setEnabled(False)
            self.prepare_button.setText("Preparing…")
            self.run_steps(steps, env)

        def run_steps(self, steps: list[list[str]], env: dict[str, str]) -> None:
            if not steps:
                self.tool = None
                self.hide_loading()
                try:
                    mark_shaders_prepared()
                except OSError:
                    pass
                self.prepare_button.setEnabled(True)
                self.prepare_button.setText("Prepare")
                self.console_out.appendPlainText("\nDone.")
                if getattr(self, "play_after_prepare", False):
                    self.play_after_prepare = False
                    if shaders_prepared():
                        self.play()
                    else:
                        QMessageBox.warning(self, "Vice xmem", "The shaders were not prepared: see Tools.")
                return
            proc = QProcess(self)
            proc.setWorkingDirectory(str(REPO))
            penv = QProcessEnvironment()
            for k, v in env.items():
                penv.insert(k, v)
            proc.setProcessEnvironment(penv)
            proc.setProcessChannelMode(QProcess.MergedChannels)
            proc.readyReadStandardOutput.connect(lambda: self.read_prepare_output(proc))
            proc.finished.connect(lambda code, status: self.prepare_finished(proc, code, status, steps[1:], env))
            proc.errorOccurred.connect(lambda error: self.prepare_start_failed(proc) if error == QProcess.FailedToStart else None)
            self.console_out.appendPlainText("$ " + " ".join(steps[0][1:]))
            self.tool = proc
            proc.start(steps[0][0], steps[0][1:])

        def prepare_start_failed(self, proc: QProcess) -> None:
            self.tool = None
            self.play_after_prepare = False
            self.prepare_button.setEnabled(True)
            self.prepare_button.setText("Prepare")
            self.hide_loading()
            QMessageBox.warning(self, "Preparation failed", f"Could not start shader preparation: {proc.errorString()}")

        def read_prepare_output(self, proc: QProcess) -> None:
            output = re.sub(r"\x1b\[[0-9;]*m", "", bytes(proc.readAllStandardOutput()).decode(errors="replace"))
            if output:
                self.console_out.appendPlainText(output.rstrip())
                for line in output.splitlines():
                    match = re.search(r"(\d+) shaders in the cache", line)
                    if match and self.loading_phase == "shaders":
                        self.loading_detail.setText(f"{int(match.group(1)):,} shaders processed or already cached")

        def prepare_finished(self, proc, code, status, steps, env) -> None:
            self.read_prepare_output(proc)
            if code != 0 or status != QProcess.NormalExit:
                self.tool = None
                self.play_after_prepare = False
                self.prepare_button.setEnabled(True)
                self.prepare_button.setText("Prepare")
                self.hide_loading()
                QMessageBox.warning(self, "Preparation failed", f"Shader preparation stopped (exit {code}). See Tools for output.")
                return
            self.run_steps(steps, env)

        def show_loading(self, title, message, phase) -> None:
            self.hide_loading()
            dialog = QDialog(self)
            dialog.setWindowTitle(title)
            dialog.setMinimumWidth(490)
            layout = QVBoxLayout(dialog)
            layout.setContentsMargins(28, 24, 28, 24)
            layout.addWidget(label(title.upper(), "pagetitle"))
            layout.addWidget(label(message, "rowdesc", True))
            self.loading_detail = label("Preparing…", "rowtitle", True)
            layout.addWidget(self.loading_detail)
            self.loading_bar = QProgressBar()
            self.loading_bar.setRange(0, 0)
            layout.addWidget(self.loading_bar)
            dismiss = QPushButton("Hide")
            dismiss.clicked.connect(dialog.hide)
            layout.addWidget(dismiss, alignment=Qt.AlignRight)
            self.loading_dialog = dialog
            self.loading_phase = phase
            dialog.show()

        def hide_loading(self) -> None:
            if self.loading_dialog is not None:
                self.loading_dialog.close()
                self.loading_dialog.deleteLater()
            self.loading_dialog = None
            self.loading_phase = None

        def poll_loading_log(self) -> None:
            if self.loading_phase != "game":
                return
            if self.game is not None and self.game.poll() is not None:
                self.hide_loading()
                return
            try:
                stat = LOG_FILE.stat()
                if self.log_offset == 0 and stat.st_mtime_ns <= self.log_mtime:
                    return
                with LOG_FILE.open("rb") as log:
                    log.seek(self.log_offset)
                    chunk = log.read(1024 * 1024)
                    self.log_offset = log.tell()
            except OSError:
                chunk = b""
            self.log_pending += chunk.decode(errors="replace")
            lines = self.log_pending.split("\n")
            self.log_pending = lines.pop()[-4096:]
            for line in lines:
                known = re.search(r"title pipelines known from earlier runs pipelines=(\d+) shaders=(\d+)", line)
                progress = re.search(r"^(\d+) of (\d+),\s*[\d.]+ s", line.strip())
                repaired = re.search(r"(\d+) shader translations repaired", line)
                if known:
                    self.loading_detail.setText(f"Catalog: {int(known.group(2)):,} shaders and {int(known.group(1)):,} pipelines")
                elif repaired:
                    self.loading_detail.setText(f"{int(repaired.group(1)):,} shader translations repaired")
                elif progress and int(progress.group(2)) > 0:
                    current, total = map(int, progress.groups())
                    self.loading_bar.setRange(0, total)
                    self.loading_bar.setValue(min(current, total))
                    self.loading_detail.setText(f"Pipelines prepared this run: {current:,} / {total:,}")
                if "vice-xmem: startup preparation complete" in line or "native pipelines on disk (" in line:
                    self.hide_loading()
                    return

        def closeEvent(self, event) -> None:
            if self.dependency_worker is not None and self.dependency_worker.isRunning():
                if not self.quit_after_download and QMessageBox.question(
                    self, "Cancel download?", "A runtime DLL download is in progress. Cancel it and quit?") == QMessageBox.Yes:
                    self.quit_after_download = True
                    self.dependency_worker.cancel.set()
                    self.dependencies_status.setText("Stopping download…")
                    self.dependencies_progress.setRange(0, 0)
                event.ignore()
                return
            if self.update_worker is not None and self.update_worker.isRunning():
                QMessageBox.information(self, "Updates", "Wait for the update operation to finish.")
                event.ignore()
                return
            super().closeEvent(event)

        def download_dependencies(self) -> None:
            if self.dependency_worker is not None and self.dependency_worker.isRunning():
                return
            if game_pids() or (self.game is not None and self.game.poll() is None) or self.tool is not None:
                QMessageBox.information(self, "Runtime DLLs", "Stop the game and shader preparation first.")
                return
            bins = selected_wine(self.s)
            proton = bins[0].parent.parent.parent if bins and bins[0].parent.name == "bin" and bins[0].parent.parent.name == "files" else None
            self.go(4)
            self.nav.button(4).setChecked(True)
            self.console_out.clear()
            self.dependencies_button.setEnabled(False)
            self.dependencies_button.setText("Downloading…")
            self.dependencies_status.setText("Checking runtime DLLs…")
            self.dependencies_status.show()
            self.dependencies_progress.setRange(0, 0)
            self.dependencies_progress.show()
            self.dependency_worker = DependencyWorker(proton)
            worker = self.dependency_worker
            worker.progress.connect(self.dependency_status)
            worker.transfer.connect(self.dependency_transfer)
            worker.finished.connect(lambda: self.dependencies_finished(worker))
            worker.start()

        def dependency_status(self, message) -> None:
            self.console_out.appendPlainText(message)
            self.dependencies_status.setText(message)
            if message.startswith("Downloading "):
                self.dependencies_progress.setRange(0, 0)

        def dependency_transfer(self, name, received, total) -> None:
            mib = 1024 * 1024
            if total > 0:
                self.dependencies_progress.setRange(0, 1000)
                self.dependencies_progress.setValue(min(1000, received * 1000 // total))
                self.dependencies_status.setText(f"{name}: {received / mib:.1f} / {total / mib:.1f} MiB")
            else:
                self.dependencies_progress.setRange(0, 0)
                self.dependencies_status.setText(f"{name}: {received / mib:.1f} MiB downloaded")

        def dependencies_finished(self, worker) -> None:
            self.dependencies_button.setEnabled(True)
            self.dependencies_button.setText("Download")
            self.dependencies_progress.hide()
            self.dependencies_status.hide()
            if self.quit_after_download:
                self.close()
                return
            if worker.error:
                QMessageBox.warning(self, "Runtime DLLs", f"Download failed: {worker.error}\nSee Tools for details.")
            else:
                missing = [str(path) for path in (BASE / "dlls/d3dcompiler_47.dll", BASE / "dlls/fsr4/amdxc64.dll", BASE / "dlls/fsr4/amdxcffx64.dll") if not path.is_file()]
                text = "Downloaded components are ready."
                if missing:
                    text += "\n\nStill needed (supply from an appropriate SDK or Proton installation):\n" + "\n".join(missing)
                QMessageBox.information(self, "Runtime DLLs", text)
            self.refresh()

        def check_updates(self, silent=False) -> None:
            if self.update_worker is not None and self.update_worker.isRunning():
                return
            self.update_worker = UpdateWorker()
            worker = self.update_worker
            worker.finished.connect(lambda: self.update_checked(*worker.output, silent))
            worker.start()

        def update_checked(self, release, error, silent) -> None:
            if error:
                if not silent:
                    QMessageBox.warning(self, "Updates", error)
                return
            if release["version"] == os.environ.get("VICTORY_VERSION"):
                if not silent:
                    QMessageBox.information(self, "Updates", "You have the latest stable release.")
                return
            if QMessageBox.question(self, "Update available", f"{release['version']} is available.\n\n{release['notes'][:4000]}\n\nInstall now?") != QMessageBox.Yes:
                return
            if game_pids() or (self.game is not None and self.game.poll() is None) or self.tool is not None:
                QMessageBox.warning(self, "Updates", "Stop the game and preparation before updating.")
                return
            from PySide6.QtWidgets import QFileDialog
            target = os.environ.get("APPIMAGE", "")
            if not target or not os.access(Path(target).parent, os.W_OK):
                target, _ = QFileDialog.getSaveFileName(self, "Save AppImage", str(Path.home() / updater.ASSET))
            if not target:
                return
            self.update_worker = UpdateWorker(release, target)
            worker = self.update_worker
            worker.finished.connect(lambda: self.update_finished(*worker.output))
            self.update_worker.start()

        def update_finished(self, result, error) -> None:
            if error:
                QMessageBox.warning(self, "Updates", f"Update failed: {error}")
            else:
                QMessageBox.information(self, "Updates", "Update installed. Close and reopen the AppImage to use it.")

        def import_saves(self) -> None:
            from PySide6.QtWidgets import QFileDialog
            if game_pids() or (self.game is not None and self.game.poll() is None):
                QMessageBox.warning(self, "Import saves", "Stop the game before importing saves.")
                return
            chosen = QFileDialog.getExistingDirectory(self, "Choose a save folder")
            if not chosen:
                return
            source = Path(chosen).resolve()
            destination = SAVES_DIR.resolve()
            if source == destination or source in destination.parents or destination in source.parents:
                QMessageBox.warning(self, "Import saves", "Choose a folder outside the managed save directory.")
                return
            if QMessageBox.question(self, "Import saves", f"Copy saves from {source} to {destination}? Existing saves will be backed up.") != QMessageBox.Yes:
                return
            try:
                destination.parent.mkdir(parents=True, exist_ok=True)
                with tempfile.TemporaryDirectory(prefix="save-import-", dir=destination.parent) as tmp:
                    staged = Path(tmp) / "saves"
                    shutil.copytree(source, staged, symlinks=False)
                    backup = None
                    if destination.exists():
                        backup = Path(tempfile.mkdtemp(prefix="saves-backup-", dir=destination.parent))
                        backup.rmdir()
                        destination.rename(backup)
                    try:
                        staged.rename(destination)
                    except OSError:
                        if backup is not None:
                            backup.rename(destination)
                        raise
                QMessageBox.information(self, "Import saves", f"Saves imported to {destination}." + (f"\nBackup: {backup}" if backup else ""))
            except (OSError, shutil.Error) as exc:
                QMessageBox.warning(self, "Import saves", f"Import failed: {exc}")

        def remember_home(self, path: Path) -> bool:
            if inside_repo(path):
                QMessageBox.warning(self, "Data folder", "Choose a folder outside the source tree.")
                return False
            try:
                if not path.is_dir() or not os.access(path, os.W_OK | os.X_OK):
                    raise OSError("The folder must exist and be writable.")
                HOME_CONFIG.parent.mkdir(parents=True, exist_ok=True)
                with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=HOME_CONFIG.parent,
                                                 prefix=".launcher-home-", delete=False) as output:
                    name = output.name
                    try:
                        json.dump({"home": str(path)}, output)
                    except Exception:
                        os.unlink(name)
                        raise
                try:
                    os.replace(name, HOME_CONFIG)
                finally:
                    if os.path.exists(name):
                        os.unlink(name)
                return True
            except OSError as exc:
                QMessageBox.warning(self, "Data folder", f"Could not save the data folder: {exc}")
                return False

        def first_run_home(self) -> None:
            answer = QMessageBox.question(self, "Choose data folder",
                f"Use {BASE} for saves, settings, caches and DLLs?\n\nChoose No to select an existing folder. "
                "No files will be moved.")
            if answer == QMessageBox.Yes:
                try:
                    BASE.mkdir(parents=True, exist_ok=True)
                except OSError as exc:
                    QMessageBox.warning(self, "Data folder", f"Could not create the folder: {exc}")
                    return
                self.remember_home(BASE)
            else:
                self.choose_home()

        def proton_changed(self) -> None:
            if self.loading:
                return
            self.s.proton_dir = self.proton_choice.currentData()
            self.s.save()
            self.refresh()

        def choose_proton(self) -> None:
            from PySide6.QtWidgets import QFileDialog
            chosen = QFileDialog.getExistingDirectory(self, "Choose a Proton directory", str(Path.home() / ".local/share/Steam/compatibilitytools.d"))
            if not chosen:
                return
            path = Path(chosen).expanduser().resolve()
            if proton_bins(path) is None:
                QMessageBox.warning(self, "Proton", "Choose a Proton directory containing executable files/bin/wine and files/bin/wineserver.")
                return
            index = self.proton_choice.findData(str(path))
            if index < 0:
                self.proton_choice.addItem(path.name, str(path))
                index = self.proton_choice.count() - 1
            self.proton_choice.setCurrentIndex(index)

        def choose_home(self) -> None:
            from PySide6.QtWidgets import QFileDialog
            chosen = QFileDialog.getExistingDirectory(self, "Choose a data folder", str(BASE))
            if not chosen:
                return
            path = Path(chosen).expanduser().resolve()
            if not self.remember_home(path):
                return
            if HOME_OVERRIDE:
                QMessageBox.information(self, "Data folder", "Saved for future launches. The current VALHALLA_HOME environment variable overrides this choice; remove it and restart to use the selected folder. No files were moved.")
            elif path != BASE:
                QMessageBox.information(self, "Data folder", "Restart the launcher to use the selected folder. No files were moved.")

        def find_game(self) -> None:
            found = find_game_dirs()
            if not found:
                QMessageBox.information(self, "Find game", "No matching game folder was found. Select it manually.")
                return
            from PySide6.QtWidgets import QInputDialog
            chosen, accepted = QInputDialog.getItem(self, "Find game", "Choose a game folder:", [str(p) for p in found], 0, False)
            if accepted and chosen:
                self.s.game_dir = chosen
                self.s.save()
                self.game_label.setText(chosen)
                self.backdrop.set_game_art(Path(chosen))
                self.refresh()

        def copy_report(self) -> None:
            lines = [f"{name}: {value}" for name, value, _ in system_info(settings=self.s)]
            try:
                with LOG_FILE.open("rb") as stream:
                    stream.seek(0, os.SEEK_END)
                    stream.seek(max(0, stream.tell() - 12000))
                    lines += ["", "Game log (end):", stream.read().decode(errors="replace")]
            except OSError:
                lines.append("Game log unavailable.")
            report = "\n".join(lines)
            for private in sorted({str(Path.home()), str(BASE), str(self.s.game_path())}, key=len, reverse=True):
                if private and private != "/":
                    report = report.replace(private, "<path>").replace(private.replace("/", "\\"), "<path>")
            QApplication.clipboard().setText(report)
            QMessageBox.information(self, "Diagnostic report", "Copied to clipboard. Review it before sharing.")

        def clear_caches(self) -> None:
            if game_pids() or (self.game is not None and self.game.poll() is None) or self.tool is not None:
                QMessageBox.warning(self, "Clear caches", "Stop the game and shader preparation first.")
                return
            if QMessageBox.question(self, "Clear caches", "Delete generated shader and pipeline caches? The next start may take longer. Saves and settings will be kept.") != QMessageBox.Yes:
                return
            try:
                if DATA_ROOT.is_symlink() or inside_repo(DATA_ROOT):
                    raise OSError("The data directory must be a real directory outside the source tree.")
                for path in (CACHE_DIR, DATA_ROOT / "mesa-cache", VKD3D_CACHE):
                    if path.is_symlink():
                        raise OSError(f"Refusing to clear symlink: {path}")
                    if path.exists():
                        shutil.rmtree(path)
                QMessageBox.information(self, "Clear caches", "Caches cleared.")
            except OSError as exc:
                QMessageBox.warning(self, "Clear caches", f"Could not clear caches: {exc}")

        def choose_game_dir(self) -> None:
            from PySide6.QtWidgets import QFileDialog
            chosen = QFileDialog.getExistingDirectory(self, "The game's folder", str(self.s.game_path()))
            if not chosen:
                return
            if not game_executable(Path(chosen)):
                QMessageBox.warning(self, "Vice xmem", f"None of these executables were found in that folder: {', '.join(GAME_EXE_NAMES)}.")
                return
            self.s.game_dir = chosen
            self.s.save()
            self.game_label.setText(chosen)
            self.backdrop.set_game_art(Path(chosen))
            self.refresh()

        def open_path(self, path: Path) -> None:
            if not path.exists():
                QMessageBox.information(self, "Vice xmem", f"{path} does not exist yet.")
                return
            subprocess.Popen(["xdg-open", str(path)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)

    w = Window()
    w.show()
    return app.exec()


def selftest() -> int:
    """Check default display and FSR environment mappings."""
    env = launch_env(Settings(), "2560x1440")
    assert env["VICTORY_FULLSCREEN"] == "1"
    assert launch_env(Settings(fullscreen=False))["VICTORY_FULLSCREEN"] == "0"
    assert launch_env(Settings(), "3440x1440")["VICTORY_PILLARBOX"] == "1"
    assert launch_env(Settings(), "3440x1440")["XOUT"] == "2560x1440"
    wide = launch_env(Settings(ultrawide=True), "3440x1440")
    assert (wide["XOUT"], wide["VICTORY_ULTRAWIDE"], wide["VICTORY_PILLARBOX"]) == ("3440x1440", "1", "0")
    assert launch_env(Settings(ultrawide=True, console="series-s"), "3440x1440")["VICTORY_ULTRAWIDE"] == "0"
    assert launch_env(Settings(fullscreen=False), "3440x1440")["VICTORY_PILLARBOX"] == "0"
    assert launch_env(Settings(), "1920x1080")["VICTORY_PILLARBOX"] == "0"
    assert env["XOUT"] == "2560x1440" and env["FSR"] == "1" and env["FG"] == "0"
    assert env["VICTORY_BVH_BUILDER"] == "1" and env["VICTORY_FFX_SCALE"] == "0.6667"
    assert "RT_PRESET" not in env
    assert launch_env(Settings(rt_preset="balanced"))["RT_PRESET"] == "balanced"
    assert launch_env(Settings(rt_preset="performance"))["RT_PRESET"] == "performance"
    assert "RT_PRESET" not in launch_env(Settings(ray_tracing=False, rt_preset="performance"))
    # Hardware auto-detection profiles (RDNA 4 / RDNA 3 / RDNA 2 / low VRAM & RAM).
    rdna4_16 = recommended_settings({"arch": "rdna4", "vram_gb": 16.0, "ram_gb": 32.0})
    assert (rdna4_16.console, rdna4_16.ray_tracing, rdna4_16.rt_preset, rdna4_16.low_memory) == ("series-x", True, "stock", False)
    rdna3_12 = recommended_settings({"arch": "rdna3", "vram_gb": 12.0, "ram_gb": 32.0})
    assert (rdna3_12.console, rdna3_12.ray_tracing, rdna3_12.rt_preset) == ("series-x", True, "performance")
    rdna2_8 = recommended_settings({"arch": "rdna2", "vram_gb": 8.0, "ram_gb": 16.0})
    assert (rdna2_8.console, rdna2_8.ray_tracing, rdna2_8.low_memory) == ("series-s", False, True)
    low_vram_env = launch_env(Settings(), hw={"arch": "rdna2", "vram_gb": 8.0, "ram_gb": 16.0})
    assert low_vram_env["VICTORY_HW_BVH_VRAM_MB"] == "512" and low_vram_env["VICTORY_ROOM_PERCENT"] == "80"
    assert launch_env(Settings(frame_generation=True))["FG"] == "ml"
    assert launch_env(Settings(frame_generation=True, frame_generation_mode="1"))["FG"] == "1"
    assert launch_env(Settings(upscaler="game", frame_generation=True))["FSR"] == "0"
    assert launch_env(Settings(resolution="1280x720"))["XOUT"] == "1280x720"
    assert launch_env(Settings(), monitor_refresh=144)["VICTORY_FRAME_INTERVAL_MS"] == "6.944"
    assert launch_env(Settings(), monitor_refresh=0)["VICTORY_FRAME_INTERVAL_MS"] == "16.667"
    assert launch_env(Settings(frame_cap="30 fps"), monitor_refresh=144)["VICTORY_FRAME_INTERVAL_MS"] == "33.333"
    assert "KEYS" not in env
    assert windows_path(Path("/a/b")) == "Z:\\a\\b"
    # Saves and the log stay outside the source tree (docs/asset-policy.md).
    assert not inside_repo(SAVES_DIR) and not inside_repo(LOG_FILE) and not inside_repo(DATA_ROOT)
    # Every variable the launcher sets is read: by play.sh or the runtime's sources.
    every = Settings(upscaler="fsr", resolution="1920x1080", console="series-s", ray_tracing=True, rt_preset="balanced")
    names = set(launch_env(every))
    sources = [LAUNCH] + list((REPO / "crates").rglob("*.rs")) + list((REPO / "apps").rglob("*.rs"))
    text = "\n".join(p.read_text(errors="replace") for p in sources if p.exists())
    if (REPO / "crates").exists():
        unread = sorted(n for n in names if n not in text)
        assert not unread, f"set by the launcher, read nowhere: {unread}"
    print("selftest ok")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv:
        sys.exit(selftest())
    if "--dry-run" in sys.argv:
        settings = Settings.load()
        for k, v in sorted(launch_env(settings).items()):
            print(f"{k}={v}")
        print(f"bash {LAUNCH}")
        sys.exit(0)
    sys.exit(run_window())
