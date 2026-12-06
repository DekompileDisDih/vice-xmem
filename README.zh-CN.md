# VIctory xmem

在 Linux 上用 AMD 显卡运行 [VIctory](https://github.com/Marvisak/VIctory)。
经过修补的 RADV 会把游戏的内存直接映射到 GPU，方式就像主机共享内存那样，因此
每帧都不需要来回拷贝任何数据。

本仓库仅包含源代码。请仅使用合法获得的游戏副本；本项目不帮助获取游戏，也不支持
非法获得的副本。

**状态：** VIctory xmem 仍在维护。一个重写版本正在另一个私有仓库中开发。

## 快速开始

```sh
./setup.sh
./run.sh shaders
./run.sh play
```

- 首次运行会询问你的游戏文件夹并写入 `run.conf`。你也可以在其中直接设置
  `GAME=/path/to/your/dump`。
- 首次 `play` 会先打开游戏一次以学习其管线：它会自行按下 Enter、关闭、准备好全部
  管线后再打开。在此之前请勿打扰它：需要数分钟，约 8 GiB 缓存（经验值）。如果
  被中断，再次运行 `play` 即可继续。
- 设置 `VICTORY_WARM=0` 时，游戏会立即打开并在首次使用时构建管线：最初会出现
  几何缺失与卡顿，随着缓存填充而逐渐改善。

## 环境要求

Linux 与 AMD 显卡。`setup.sh` 会指出缺失的工具和 Mesa 依赖。完整的工具与
`pkg-config` 列表见 [docs/BUILD.md](docs/BUILD.md)。

不使用 Proton 时需要 `wine`。除非设置 `USE_SYSTEM_WINE=1`，否则会自动检测
Proton；`PROTON=` 可覆盖检测结果。

## 构建与更新

`setup.sh` 会获取并构建 Mesa、vkd3d-proton、修补过的 Wine 服务端（使用 Proton 时
除外）、Windows SDK 以及 VIctory 本身。`./setup.sh fsr4` 是可选的 FSR 4 步骤。
`build.sh` 构建 Windows 目标；`update.sh` 合并最新的 `origin/main` 并重新构建。
合并前，它会将游戏的存档和设置备份到本检出目录的 `saves-backup/`，每个数据目录
保留最新 10 份。

版本、所需软件包以及单步重建命令见 [docs/BUILD.md](docs/BUILD.md)。

## 运行

| 命令 | 作用 |
|---|---|
| `./run.sh shaders` | 将 `shaders.rpf` 中的所有着色器转换到着色器缓存 |
| `./run.sh warm` | 准备管线 |
| `./run.sh play` | 运行游戏；除非 `VICTORY_WARM=0`，否则先准备管线 |

当 GPU 可访问内存（GTT）低于 10240 MiB 时，启动器会发出警告。`KEEP_FREE` 默认
为系统保留 8192 MiB 内存，在 18 GiB 及以下的主机上为 2048 MiB。若留给游戏的内存
低于 12288 MiB，可能会发生交换和卡顿。游戏运行期间会持有
`systemd-inhibit sleep:idle` 锁。

### 16 GB 内存

游戏启动时会分配固定数量的内存：Series X 上约 12 GB，Series S 上约 7.8 GB，
所有预设都一样。除非分页到显卡，否则这部分是固定占用的内存，因此预设只降低画质
细节和显存，而不改变它。16 GB 可以容纳，但非常紧张：

- 提高 GPU 内存上限：在内核命令行加入
  `amdgpu.gttsize=11264 ttm.pages_limit=3145728`（低于 10240 MiB 时启动器会警告）。
- 尽量关闭其他程序。浏览器和启动器会占用同一份内存。
- **Series S 是更稳妥的选择**：它能宽裕地容纳。它默认使用游戏自带的超分器和
  1920x1080 输出。更大的输出会在启动时使其停止，而渲染比例在进入游戏后超过 2/3
  时也会停止。
- **Series X 需要 `VICTORY_TILE_HEAP_MB=3977`。** 其流式堆为 6236 MiB，而
  Series S 为 3977 MiB，且世界加载后游戏会写满它。使用 Series S 的大小，Series X
  可以容纳，但仍比 Series S 更紧张、更慢，且可能流式加载超出较小堆的容量。它是
  唯一支持 FSR 4 输出和帧生成的配置。
- 帧生成和光线追踪会增加内存占用：内存过于紧张时请先关闭它们。

## 配置

将设置写入 `run.conf`，或写在模式之后：

```sh
./run.sh play VICTORY_PRESET=medium
```

> **在 `./run.sh` 之前设置的 `VICTORY_*` 变量会被清除。** 请改为写在模式之后。

优先级从低到高：

1. 预设文件
2. `run.conf`
3. 模式之后的 `NAME=value` 参数

`F1` 打开游戏内菜单。默认开启；`VICTORY_MENU=0` 可禁用它。菜单中 `F10` 保存并
重启游戏。菜单会直接编辑 `run.conf`，保留注释和未知行，并立即保存。更改在下次
启动时生效，但 `VICTORY_PANEL` 例外，它立即生效。选择预设会写入其名称并清除它
所拥有的设置的显式覆盖值；预设值不会复制进文件。已存在的 `local/menu.conf` 会被
一次性迁移，并在 `local/run.conf.before-menu` 处备份。

> 没有显式选项列表的设置，在菜单中只会在 `0|1` 之间循环，包括数值型设置。其他
> 数值请直接编辑 `run.conf`。

### 常用设置

| 设置 | 默认值 | 作用 |
|---|---|---|
| `CONSOLE` | `series-x` | `series-x` 或 `series-s` |
| `VICTORY_PRESET` | 未设置 | `potato`、`low`、`medium`、`high`、`ultra` |
| `VICTORY_OUTPUT` | `2560x1440` | 输出尺寸；使用 FSR 4 时默认 3840x2160；Series S 默认 1920x1080 且不可更大（[#66](https://github.com/lobomfz/VIctory-xmem/issues/66)） |
| `VICTORY_FULLSCREEN` | 未设置 | `1`：无边框全屏 |
| `VICTORY_FRAME_INTERVAL_MS` | 未设置 | 16.667 为 60 fps，33.333 为 30 fps，0 为不等待 |
| `VICTORY_FSR_4K` | 未设置 | 将 FSR 4（RDNA 2/3 上回退到 FSR 3.1）提升到输出尺寸；需要 `CONSOLE=series-x` 并执行 `./setup.sh fsr4` |
| `VICTORY_FIDELITYFX_FRAMEGEN` | 未设置 | 基于 FSR 4 的 AMD 帧生成（RDNA 2/3 上回退到 FSR 3.1）；`4`：实验性 ML 帧生成（来自驱动的 FSR FG 4.x，仅直接路径；RDNA 4，需先运行一次 `./setup.sh win11` 创建 Windows 11 prefix，以及来自 GE-Proton 11、Proton-EM 10.0-33+ 或 proton-cachyos 的支持 MLFG 的 amdxc64.dll shim（`./setup.sh fsr4` 会选取它）；没有它时，直接路径上回退到内置 3.x 生成器，绝不使用代理） |
| `VICTORY_BVH_BUILDER` | `1` | `0`：关闭光线追踪 |
| `VICTORY_CARD_PULL` | 未设置 | `0`：CPU 读取 GPU 内存；`1`：GPU 复制；未设置则自动 |
| `VICTORY_PANEL` | `full` | `full`、`compact`、`fps`、`off`；`F3` 隐藏，`Shift+F3` 切换 |
| `VICTORY_LOG` | `info` | `info`、`warn`、`error`、`off` |
| `VICTORY_KBM_PC` | 未设置 | `1`：PC 风格键盘与鼠标 |
| `VICTORY_DUALSENSE` | 未设置 | `1`：DualSense 灯条、扳机与触觉反馈 |
| `VICTORY_DUALSHOCK` | 未设置 | `1`：仅 DualShock 4 灯条 |
| `VICTORY_WARM` | 未设置 | `0`：不准备管线 |
| `KEEP_FREE` | `8192` | 为系统保留的 RAM（MiB）；18 GiB 及以下主机为 2048 |

完整参考（包括取值范围、默认值以及仅诊断用的开关）见
[docs/SETTINGS.md](docs/SETTINGS.md)。`run.conf.default` 是菜单的来源：其分区、
名称和描述。

## 预设

预设文件位于 `presets/`。通过 `VICTORY_PRESET` 或在 `F1` 菜单中选择。单独设置会
覆盖预设。预设不设置输出分辨率。

| 预设 | 目标硬件 | 光线追踪 | FSR 4 |
|---|---|---|---|
| `potato` | 8 GB 显卡、较慢 CPU | 关闭 | performance |
| `low` | 8-12 GB 显卡 | 关闭 | performance |
| `medium` | 12-16 GB 显卡 | 关闭 | balanced |
| `high` | 16 GB 显卡 | 关闭 | quality |
| `ultra` | 16 GB+ 显卡 | 开启 | quality |

每个预设都会设置 `VICTORY_FSR_4K`，这需要 `CONSOLE=series-x` 和
`./setup.sh fsr4`。具体数值见预设文件。

在 16 GB AMD 显卡、8 核 AMD CPU、32 GB 内存、1080p 下测量，每次运行 3-5 分钟
（经验值）：

| 预设 | 平均 FPS | 中位数 | 最低 5 秒 |
|---|---:|---:|---:|
| potato | 45.0 | 45.0 | 15.7 |
| low | 39.5 | 40.9 | 23.2 |
| medium | 35.8 | 36.1 | 14.9 |
| high | 34.8 | 34.8 | 21.2 |
| ultra | 28.5 | 27.4 | 15.8 |

路线和采样次数有所变化。“最低 5 秒”是最差的 5 秒窗口，而非逐帧的 1% low。

## 操作

手柄可用，窗口获得焦点时键盘也可用。

| 按键 | 手柄 |
|---|---|
| W/A/S/D、I/J/K/L | 左摇杆、右摇杆 |
| 方向键 | 十字键 |
| Enter、Backspace、X、Y | A、B、X、Y |
| Q/E、Z/C | 肩键、扳机 |
| F/H | 摇杆按下 |
| Esc、Tab | 菜单、View |

`VICTORY_KBM_PC=1` 会增加 PC 风格的键盘鼠标布局。完整布局、鼠标锁定按键、
DualSense/DualShock 细节以及手柄设置见 [docs/CONTROLS.md](docs/CONTROLS.md)。

## 基准测试

```sh
./run.sh play VICTORY_BENCH=rt
./run.sh play VICTORY_BENCH=nort
```

`rt` 开启光线追踪运行，`nort` 关闭。`VICTORY_BENCH_MINUTES` 设置时长：1 到 240，
默认 5。该运行使用 Series X、FSR 4 Quality 输出到 3840x2160、无帧生成、跳过开场
并显示完整面板。`F1` 菜单中的基准测试行会启动同样的运行。

在第 5 到 65 秒之间，每秒按下一次 Enter（以及第一个手柄的 A）。到达指定时间后
游戏关闭。对于 2 分钟及以上的运行，统计会剔除前 60 秒。

`screenshot.png`、`bench_stats.txt` 和 `bench_results.txt` 保存在
`local/benchmark/<日期>-rt|nort/` 下。报告的数据包括平均值、最慢与最快的整秒、
1% low、峰值显存和工作集；不生成帧时间日志。游戏会以你的设置重启；崩溃时也会
写入结果并重启。上传到 [PortWatch](https://portwatch-vi.xyz/lab/#report) 表单需
手动完成。

## 诊断与开发

使用 `PROFILE=diag ./build.sh` 构建诊断配置。页面采样、RT 时间戳、捕获/回放、
着色器优化开关以及 Xbox 帧对比记录于
[docs/DIAGNOSTICS.md](docs/DIAGNOSTICS.md)。

`tools/session-fps.sh [日志] [最小绘制数]` 汇总游戏世界内的 `stats: frame` 采样。

## 疑难排查：Wine 崩溃与卡死

`ntdll.dll` 中的崩溃（`RtlWakeAddressSingle`，接近空指针的读取）或运行数分钟至
数小时后的随机卡死，指向一个已知的 Wine wait-on-address 竞态。该问题已由 Wine
提交 `81e52628b`（2026-10-14）修复。`tools/wake-race.sh` 可测试你的 Wine 或
Proton 是否包含该修复。

## 补丁

对 Mesa、vkd3d-proton 和 Wine 的修改位于 `patches/`。在 `deps/<名称>` 下编辑，
用 `./setup.sh <名称>` 重新构建，并用 `tools/patch.sh <名称>` 保存。

## Repack 与第三方分发

本项目不与包含专有代码、资源、密钥或破解的 repack 合作、为其背书或提供支持。
此类打包并非本项目，其导致的问题不在支持范围内。请勿索取、链接或分发它们。

如果你分享构建，请只分享本仓库的源代码，让每位用户自行提供游戏副本。不要将专有
文件放入发布归档中。

## 致谢

[VIctory](https://github.com/Marvisak/VIctory)，作者 Marvisak 及贡献者，经由
[avatarmanz](https://github.com/avatarmanz/VIctory-7900XTX)、
[fxceless](https://github.com/fxceless/victory-fork)、
[DexNom](https://github.com/DexNom/VIctory)、
[Belobug](https://github.com/Belobug/VIctory-Belobug-AMD)、
[FQY55kai](https://github.com/FQY55kai/ZJOU-VICTORY)、
[myokex](https://github.com/myokex/victory-amd)、
[triippywhale](https://github.com/triippywhale/VIctory-7900XTX)、
[trustno1-coder](https://github.com/trustno1-coder/VIctory-NVIDIA)、
[PastiiJay](https://github.com/PastiiJay/klbf-lab)、Geckomacabre、
cxy0072019-sketch 以及 [gassy](https://codeberg.org/erry/coasting/src/branch/sex)。

## 许可证

GPL-3.0-or-later。见 [LICENSE](LICENSE)。
