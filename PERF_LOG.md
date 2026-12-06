# PERF_LOG.md — Valhalla-xmem Performance & Visuals Log

**Hardware:** AMD Ryzen 7 5800X3D (8C/16T) · AMD Radeon RX 9060 XT (`gfx1200`, RDNA 4, 16 GB VRAM, 32 CUs, ReBAR/HVV, DXR 1.1)  
**Stack:** Linux (CachyOS) · Patched RADV (Mesa 26.3.1) · Patched `vkd3d-proton` · Proton-CachyOS (`ntsync`)  
**Standard Benchmark:** `1920×1080`, Series X profile, `RT_PRESET=performance`, `FSR=1` (FSR 4 Quality), **NO Frame Generation (`FG=0`)**, **NO FSR Performance (`0.5`)** — strictly **real rendered FPS**.

---

## Summary Table (Chronological)

| Date | Commit | Config / Key Change | Draws | Real FPS | `frame_ms` | `preparing_ms` | `refresh all_ms` | `sender busy_ms` | GPU Busy % | Visuals / Verdict |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| 2026-11-30 | `SlaktarnVI` base | Split-memory baseline (RT ON) | ~9k | `5.2` | `191.0` | `~114.0` | — | — | `~65%` | Baseline before `Valhalla-xmem` unified memory |
| 2026-12-01 | `90e30fb` | `Valhalla-xmem` + `BVH_IN_PLACE=1` (SW-BVH baseline) | ~9–11k | `14.9–15.6` (heavy) / `18.5–20.9` (med) | `47.8–67.0` | `19.8–23.6` | `17.44` | `59.1–63.3` | `80.5%` | **HUGE WIN** (`3×` over split-memory); baseline ~10% upstream texture flicker |
| 2026-12-01 | `0552d92` | **Stage 1 + Stage 2:** Indirect batch clamp, `VICTORY_TITLE_AFFINITY=spread`, `VICTORY_WRITTEN_RANGE=1`, AES-NI texture digest, O(1) `TextureQueue`, `VICTORY_PLACED_SHARDS=1` (SW-BVH) | `11.2k` / `5.8k` | **`17.6–18.5`** (`11.2k`) / **`24.6`** (`5.8k`) | `40.6–56.8` | `13.66` | `5.57–7.71` | `46.4–50.6` | **`94.4%`** | **HUGE CPU WIN:** `victory-list` `-32%` (`213→138 ms`), `refresh` `-60%`, GPU busy `80.5% → 94.4%` |
| 2026-12-01 | `ff47eb3` | `HW_BVH=1` + `VICTORY_HW_BVH_OPAQUE_ALPHA=1` (naive) | ~9k | `~16` | `~62` | — | — | — | — | **REVERTED (`3fccd95`):** `dep_ch(v, 2)` misclassified `image_sample` as `BaryU`, causing black textures |
| 2026-12-02 | `bb4aec9`–`3897a23` | `HW_BVH=1` + GPU `miss_ring` + multi-TLAS (`3` TLASes, 99.9% BLAS coverage) + 64 MiB `BlasSlab` + `VICTORY_ROOM_PERCENT=94` | `~9–11k` | `15.8–16.2` | `61.5–63.3` | `~14` | `~6` | `~50` | `~92%` | **NET SLOWER (`-2 FPS` vs SW-BVH) + MORE FLICKER:** Only 23/64 opaque RT shaders lifted; all 41 heaviest 24/36-loop `alpha_sample` shaders still ran SW-BVH while paying TLAS rebuild cost. `ROOM_PERCENT=94` cut placed-texture evictions `1,026 → 144`. |
| 2026-12-02 | **`8aaf6be`** | **SW-BVH RDNA 4 DXIL + Fast `Layout::walk`:** coalesced 64B box load, 99.9% same-page `bvh_second_half_words`, `VICTORY_RT_FAST_MATH=1` (FMA), fast `Layout::walk`, `ROOM_PERCENT=94` | `9.4k` / `7.2k` | **`19.4–19.8`** (`9.4k`) / **`23.2`** (`7.2k`) | `43.2–51.5` | `8.4–11.0` | `2.9–4.3` (steady) / `15–31` (stream) | `40.0–49.4` (steady) / `65–73.7` (stream) | **`95.1–96.0%`** (steady) / `60–78%` (stream) | **CLEAN GPU + DETILE WIN (`+1.5–2.0 FPS`, `~4–5 ms` GPU):** `texture_ms = 0.03 ms`, `placed texture views = 0 writes`. Little texture flickering / occasional black textures still present (upstream `Valhalla-xmem` known issue). |
| 2026-12-02 | `ddbecf6` | `shadow.rs` `CARD_RESERVED` fix + `VICTORY_STRETCH_MB=1024` (`182→32` stretches) + `VICTORY_RT_WAVE_UNIFORM=1` | `9.1k` (steady) / `9.4k` (stream) | `18.5` (steady) / `13.4–15.9` (stream) | `54.0` (steady) / `62.9–74.7` (stream) | `11.8` (steady) / `21.6–39.6` (stream) | `8.5–37.9` (stream) | `48.7–82.3` | `~82%` (stream) | **`VICTORY_RT_WAVE_UNIFORM=1` SLIGHT REGRESSION (`-1 FPS`, `+2.5–3 ms` GPU):** explicit `if (all_same)` branch duplicated loads + increased VGPR pressure while RADV's native waterfall already exits in 1 iteration when uniform. Keep `VICTORY_RT_WAVE_UNIFORM=0`; keep `VICTORY_STRETCH_MB=1024` (`182→32` stretches) and `CARD_RESERVED` fix (`52` PC copies vs `69`). |
| 2026-12-02 | `376ddc5` | `VICTORY_ASYNC_COMPUTE=1` (dedicated host `COMPUTE` queue) | — | — | — | — | — | — | — | **GPU HANG / DEVICE REMOVED (`0x887A0005`):** ran cleanly through menus (`8,420` subs, `async_compute_subs=0.00`), then triggered AMDGPU GPU reset on frame `3700` (first gameplay compute submission — likely illegal command or unsynchronized cross-queue transition on `VK_QUEUE_COMPUTE_BIT`). Keep `VICTORY_ASYNC_COMPUTE=0` (default off) until validated with `VICTORY_D3D12_DEBUG=1`. |
| 2026-12-03 | `8c36fe6` | **Sound `XboxRayQuery` + `SLOT_HW_REMAP` + `VICTORY_HW_BVH_ALPHA=1`** (19/64 shaders, 20/680 loops lifted) | `8.9k–10.0k` / `7.4k` | `17.7` (`8.9k`) / `22.9` (`7.4k`) / `14.5–16.3` (stream) | `43.7–68.9` | `13.1–28.2` | `6.4–15.8` | `54.6–65.9` | `81–90%` | **STABLE END-TO-END (ZERO CRASHES / ZERO GPUVM FAULTS):** 3 native DXR 1.1 TLASes (`5,932` instances, `2,141` cached BLASes, `99.98%` coverage). Still net slower than SW-BVH (`19.5 FPS`) because only `20 / ~680` loops (`~3%`) are lifted while paying full BLAS/TLAS rebuild cost. Next: unlock the remaining `182` `phi(out=["out_phi"])` + `104` `v_readlane_b32` loops to hit 60–90% HW-BVH coverage. |

---

## Detailed Findings: What Worked vs. What Didn't

### What Worked (Keep Enabled)
1. **Unified Memory (`Valhalla-xmem` + `VICTORY_BVH_IN_PLACE=1`):** Eliminated `~67 ms` staging copies and `~20 ms` BVH readback/upload (`0.00 ms` `memory.rs` CPU cost, `149,323` pages in-place).
2. **Stage 1 + Stage 2 CPU Suite (`9257fad`, `0552d92`):**
   - `VICTORY_TITLE_AFFINITY=spread`: spreads title threads across all 8 physical cores of 5800X3D instead of 4 cores × 2 SMT.
   - `VICTORY_PLACED_SHARDS=1`: 64-shard `RwLock` for `PLACED_TEXTURES` cut `victory-list` by 32% (`213 → 138 ms`).
   - AES-NI 8-lane texture digest + `BTreeSet` due-frame `TextureQueue`: cut steady-state `refresh all_ms` by 60% (`17.4 → 3.5 ms`).
3. **VRAM Headroom (`VICTORY_ROOM_PERCENT=94`, `3897a23`):** Eliminated placed-texture view thrashing (`1,026 → 144 → 0 writes`).
4. **RDNA 4 SW-BVH DXIL + Fast `Layout::walk` (`8aaf6be`):**
   - Coalesced 64-byte first-half box load + 99.9% same-page `bvh_second_half_words` (verified 100% bit-exact across all 311 RX 9060 XT test cases).
   - `VICTORY_RT_FAST_MATH=1` (precomputed `-origin * inv_dir` + `v_fma_f32` box slabs & triangle dot): `+1.5–2.0 FPS` (`~4–5 ms` GPU saved), `texture_ms = 0.03 ms`.

### What Didn't Work / Known Pitfalls
1. **`VICTORY_HW_BVH_OPAQUE_ALPHA=1` (naive alpha bypass):** Misclassified texture-sampled live-outs as barycentric coordinates → black textures. Reverted in `3fccd95`. Proper `RayQuery::Proceed()` candidate-triangle lifting is required.
2. **Partial `HW_BVH=1` (opaque-only, 23/64 shaders):** Net `-2 FPS` vs SW-BVH because TLAS rebuilds (`3` TLASes, `5,911` instances) cost `~4–5 ms` GPU while the 41 heaviest 24/36-loop `alpha_sample` RTGI/reflection shaders still ran in SW-BVH.
3. **DXIL `phi %dx.types.Handle`:** Rejected by DXIL validator (`Resource handle should returned by createHandle`). Always emit buffer loads inside each branch and `phi` the loaded scalar words.
4. **`RADV_LAZY_L2_WRITEBACK=0` (Valhalla-xmem PR #6):** Did not resolve texture flickering.
5. **`VICTORY_RECORD` on `Valhalla-xmem`:** Dumping unified memory wrote 11 GB `deltas.bin` (~30s), tripping the game's watchdog (`exit 5`). Use RX 9060 XT GPU unit tests (`emit::intersect_tests`, `emit::rayquery_tests`, `hw_bvh::tests`) + live `play.log` A/B benchmarks instead.
6. **`rt_lift.rs` `dep_ch` misclassification bug (discovered 2026-12-02 via Scarlett `dxc.exe` + `XDXRStandaloneTraverseShortStack.hlsli`):** `depends_on_in_body` follows `EXEC`/control/phi edges across the loop, causing all live-outs of real `XboxRayQuery` loops (including `committedInstNodePtr`, `committedTriNodePtr`, `committedHitKind`) to be misclassified as `OutputKind::BaryU`. This explains the extra flickering under `HW_BVH=1`. Fixing `HW_BVH=1` properly requires data-only output classification + `SLOT_HW_REMAP` (`committedInstNodePtr`/`committedTriNodePtr`) + `Proceed()` alpha-test, verified against Scarlett `dxc.exe`-compiled synthetic `XboxRayQuery` shaders.

---

## Active Bottlenecks as of `8aaf6be`
1. **Steady-state GPU (`~48 ms`, 95–96% busy):**
   - `memory.rs` has **182 × 128 MiB stretches**; every BVH node fetch in all 14 RT read + 332 BVH build dispatches executes `SLOT_MEMORY` directory load + `NonUniformResourceIndex` Wave64 waterfall loops.
   - All 41 heaviest RT shaders run in SW-BVH VALU instead of RDNA 4 hardware RT cores.
   - All 332 BVH build + 14 RT compute dispatches run serially on the single graphics queue (no Async Compute).
2. **Streaming CPU spikes (`15–31 ms` `refresh all_ms`):**
   - When loading new areas (`13–15 MB/frame` textures), `refresh` + `preparing_ms` (`23–33 ms`) drops GPU busy from `96% → 60–78%`.
3. **Visuals (Random Black / Flickering Textures):**
   - Upstream `Valhalla-xmem` known issue; `play.log` also shows `WARN victory_gpu::resource: a placed texture lies where a texture the host writes does, and is not like it` during streaming.


### 2026-12-03 — `66b2bfe` (`VICTORY_HW_BVH=1 VICTORY_HW_BVH_ALPHA=1`, 41/54 RT shaders, 119 loops / 94 InlineAHS lifted)
- **Command:** Standard 1080p, RT ON (`RT_PRESET=performance`), `FSR=1`, no FG, `VICTORY_HW_BVH=1 VICTORY_HW_BVH_ALPHA=1`.
- **Stability & Visuals:** **Zero errors** (`0` `dxil-spirv` errors, `0` crashes, `0` assertions, `0` GPUVM faults). All 41 lifted RT shaders (119 outer loops, 94 real-game `InlineAHS` loops, including `18/54` loops on the heavyweight RTGI shader) compiled and ran cleanly on RX 9060 XT (`3` native TLASes, `2,977` cached BLASes).
- **Results (`play.log`):**
  - Steady gameplay (`9.14k–9.36k` draws, `preparing_ms=14.81–14.88`): **`20.15–22.01 FPS` (`45.44–49.62 ms`)** — **+4.3 FPS (+24%, -11 ms/frame)** over `8c36fe6` (`17.7 FPS` at `8.9k` draws).
  - Streaming (`9.0k–9.2k` draws, `preparing_ms=22–37.5 ms`, `refresh all_ms=10.5–22.0 ms`): **`13.6–17.2 FPS` (`58–73 ms`)**.
  - **Key bottleneck shift:** GPU `clock busy_percent` dropped from `95–96%` down to **`69.5–85.3%`** (`idle_behind_us_ms = 6.6–17.6 ms`), while `sender busy_ms` rose to **`54.0–78.8 ms`** (CPU-bound on `victory-submit` during BLAS streaming + `refresh`).
- **Next bottlenecks:**
  1. Unlock the remaining live RTGI/reflection loops (`unclassified_live_out` in `rt_lift.rs`, e.g., remaining `36/54` loops in `0d1cbda2.bin`).
  2. Cut `victory-submit` CPU overhead (`hw_bvh::sync_frame` per-frame BLAS build throttling / async prep + `refresh` stalls / 2-stage pipelined submission).

### 2026-12-03 — `804e109` (`VICTORY_HW_BVH=0` vs `VICTORY_HW_BVH=1 VICTORY_HW_BVH_ALPHA=1`, 42/54 RT shaders, 175 loops / 143 InlineAHS, 34/36 RTGI)
- **A/B Baseline (`VICTORY_HW_BVH=0` SW-BVH):** `14.5–14.9 FPS` (`67–69 ms`) at `9.8k` draws, `sender busy_ms = 63–78 ms`, `clock busy_percent = 71–86%`.
- **With `VICTORY_HW_BVH=1 VICTORY_HW_BVH_ALPHA=1`:** `15.85–16.9 FPS` (`59.2–63.1 ms`) at `10.0k–11.4k` draws; 20-bucket `victory-submit` profile (`other_ms = 0.00`) proved `map_drain_ms = 23.1–42.25 ms/frame` (`CopyPageMappingsBatchX` calling `host.queue_drained()` / `LockCommandQueue` 3.5–5.2×/frame despite `replacements = 0` out of 311k page ops) and `prep_def_ms = 7.8–24.1 ms/frame` (dominated by `list.prelude()`).

### 2026-12-03 — Phase 1 (`VICTORY_ASYNC_MAP=1` + `hw_bvh` VRAM cap + `VICTORY_ROOM_PERCENT=86`)
- **Command:** Standard 1080p, RT ON (`RT_PRESET=performance`), `FSR=1`, no FG, `VICTORY_HW_BVH=1 VICTORY_HW_BVH_ALPHA=1 VICTORY_ASYNC_MAP=1 VICTORY_ROOM_PERCENT=86`.
- **Results (`play.log`):**
  - `am_fall = 0.0` (100% of `CopyPageMappingsBatchX` ran async with zero `Replace` fallbacks).
  - `map_drain_ms` dropped from **`26–42 ms` → `0.31–3.96 ms/frame`** (**-90%+**).
  - Steady state: **`18.44–22.76 FPS` (`43.94–54.22 ms`)** at `8.1k–8.5k` draws, `preparing_ms = 9.66–13.43 ms`, `gpu_wait_ms = 11.64–17.35 ms`, **`clock busy_percent = 93.2–99.23%`** (`idle_ms = 0.33–3.48 ms`).
  - **Bottleneck shifted cleanly back to 94–99% GPU-bound (`~44–51 ms` GPU time)!**
  - **VRAM safety note:** Earlier stress run with `VICTORY_ROOM_PERCENT=94` and uncapped `hw_bvh` `BlasSlab` (`4,725` BLASes) overflowed `16332/16304 MB` VRAM and triggered an `amdgpu` reset. Dropping `VICTORY_ROOM_PERCENT=86` + capping `VICTORY_HW_BVH_VRAM_MB` (`1024 → 1536 MiB` default) kept VRAM rock-solid at `12581/14802 MB` (`0` errors, `0` resets).
  - **Sub-split of `prep_def_ms`:** `def_prel` (`list.prelude()`) = `3.3–22.4 ms` (~90% of `prep_def_ms`), `def_host` = `1.2–2.4 ms`, `def_copy/placed/fill/flush = 0.0 ms`.
  - **Note on `VICTORY_ASYNC_COMPUTE=1`:** Existing implementation hit `DXGI_ERROR_DEVICE_REMOVED (0x887A0005)` on frame 2570 (missing direct↔compute cross-queue fence sync); kept off until Phase 3 wires proper cross-queue dependencies.

### 2026-12-03 — `VICTORY_RT_WAVE_UNIFORM=1` + `VICTORY_STRETCH_MB=1024` (REGRESSION — Reverted)
- **Result (`play.log`):** Dropped to **`10.0–11.3 FPS` (`88.7–99.9 ms`)** at `8.1k–12.5k` draws (`gpu_wait_ms = 20–42 ms`, `def_prel = 12–33 ms`).
- **Root Cause:** In RADV ACO, `non_uniform = true` already emits an inline 1-iteration waterfall loop when lanes agree. Wrapping every `global_load_*` and `bvh_node_words` in an explicit DXIL `if (waveAllTrue) { ... } else { ... }` diamond doubled shader code size and VGPR pressure, hurting RDNA 4 occupancy. Reverted cleanly.

### 2026-12-04 — `b11216e` (Upstream `VIctory-xmem` merge + Waves 1–4 from `ReVIctory`/`Darner`/`Vael`) + `VICTORY_CARD_RANK=60`
- **Wins:**
  - `VICTORY_POOL_SMALL=1` saved **~1.3–1.5 GB VRAM** (`pool` `4,416 → 2,880–3,136 MB`, total VRAM `11.5–12.1 / 14.5 GB`).
  - `VICTORY_KEEP_HOST_BUFFERS=1` eliminated command allocator remakes (`0` lists, `0` preludes).
  - `VICTORY_KEEP_SHOWN=2 VICTORY_PARTLY_CLAMP=1` + `Staging::staged` visibly reduced black/grey texture flickering.
- **Regression caught & reverted:** `VICTORY_LATE_WAIT_LISTS=512` queued 2+ frames in flight and spiked `VICTORY_ASYNC_MAP=1` `am_stall` (`map_drain_ms = 64–235 ms`). Reverted default back to `256`.
- **GPU smoking gun (`VICTORY_CARD_RANK=60`):** Single compute shader `[compute a1b20bc47e3c9597]` (`4`-loop `alpha_sample` RT shader, `lifted=4` via `VICTORY_HW_BVH_ALPHA=1`) burned **`33.14 – 41.06 ms/frame`** in dense city scenes while every other shader in the game was `<= 1.41 ms/frame`.

### 2026-12-04 — `VICTORY_HW_BVH_OPAQUE_SPLIT=1` + `VICTORY_SHARED_PRELUDE_ALLOC=1`
- **Root Cause Fixed (GPU):** Under `VICTORY_HW_BVH_ALPHA=1`, `hw_bvh.rs` marked all BLASes `D3D12_RAYTRACING_GEOMETRY_FLAG_NONE` and zeroed Xbox TLAS `InstanceFlags`/`InstanceMask`, forcing every opaque building/road/car triangle to exit hardware RT traversal into `RayQuery::Proceed()`. `VICTORY_HW_BVH_OPAQUE_SPLIT=1` splits opaque vs. non-opaque triangles per BLAS using bit 0 of Xbox's `geometryIndexAndFlags` (`+48`) and preserves TLAS `InstanceFlags`/`InstanceMask`.
- **Results (`play.log`):**
  - **`a1b20bc47e3c9597` GPU time:** **`33.14 – 41.06 ms/frame` → `< 0.35 ms/frame`** (**>100× faster**, fell completely off the Top 20; new `#1` shader is `f22a76fcb967ee59` at `1.87 ms/frame`). Visuals clean (RT lighting, reflections, foliage, fences).
  - **Medium scenes (`7.2k–8.2k` draws):** **`16.65 – 17.61 FPS`** (`56.8–60.0 ms`, `89–93%` GPU busy, steady-state `prel_take = 0.21 ms`).
  - **Dense city streaming (`9.4k–12.5k` draws, `16–25 MB/frame` textures):** **`11.86 – 13.28 FPS`** (`75.3–84.3 ms`), **100% CPU-bound on `victory-submit`** (`sender busy_ms = 76–81 ms`, GPU idle `13–29 ms/frame`, `busy_percent = 71.7–82.6%`).
  - **Next bottlenecks on `victory-submit`:** `map_ms = 26–47 ms` (`map_drain_ms = 15–30 ms` + `map_bind_ms = 6–22 ms`) and `def_prel = 14–36 ms` (`prel_take = 12–24 ms` + `prel_rec = 6–14 ms`).

### 2026-12-04 — Frame-Scoped Prelude Allocator + Batched `title_memory_views` + `VICTORY_MAP_GROUP=512`
- **Changes:** Upgraded `VICTORY_SHARED_PRELUDE_ALLOC=1` to 1 prelude `ID3D12CommandAllocator` per *frame* (retired at `present_planes`) with zero-wait `PRELUDE_LIST_POOL` reuse; added batched `inplace::title_memory_views` in `bind.rs`; added `VICTORY_MAP_GROUP` (tested at `512`).
- **Extensive Playtest (`20,628` log lines, `107` gameplay windows, `0` errors):**
  - **`prel_take`:** `12.5–23.9 ms` → **`0.40 ms` median** (`5.59 ms` p95) — **30–60× faster**.
  - **`def_prel`:** `14.2–35.9 ms` → **`7.03 ms` median** (`13.58 ms` p95) — **`-15 to -22 ms/frame`**.
  - **`map_bind_ms`:** `6–22 ms` → **`4.97 ms` median** (`17.73 ms` p95).
  - **Real FPS:** `13.02` median (`76.84 ms`, `8.1k` med / `10.8k` max draws, `15.9 MB/frame` med textures), **`29.62 FPS` peak** (`33.76 ms`, `99.16%` GPU busy).
  - **Remaining bottlenecks:** `map_drain_ms = 23.56 ms` med (`39.31 ms` p95, `am_stall = 0.80/frame`) + `prep_ms = 22.45 ms` med + `land_ms = 6.22 ms` med (`18.14 ms` p95), leaving GPU idle `11.46 ms` med (`84.95%` busy). Also `hw_bvh` hit `2560 MiB` cap at `1,578` BLASes (2-geom `opaque_split` prebuild sizing ~1.7× larger), raising `missed` to `163–344` after driving across neighborhoods.

### 2026-12-04 — `VICTORY_ASYNC_LAND=1` (Verified Win) & FIFO BLAS Slab Recycle (Reverted)
- **`VICTORY_ASYNC_LAND=1` (`host.rs`):** Skips redundant synchronous `land()` on `victory-submit` (letting `late_helper` recycle landed command lists off-thread).
  - **Results (`18,692` log lines, `63` gameplay windows, `0` errors):** `land_ms` dropped **`6.22 ms` → `0.73 ms` median** (`18.14 ms` → `3.84 ms` p95), `sender busy_ms` p95 dropped **`90.65 ms` → `81.69 ms`**, peak real FPS hit **`33.38 FPS`** (`29.96 ms`, `99.96%` GPU busy), heavy streaming median `12.34 FPS` (`21 MB/frame` textures, `map_ms = 33.8 ms`, `prep_ms = 24.6 ms`).
- **FIFO BLAS slab recycling (Reverted):** Retiring/reusing 64 MiB BLAS slabs while secondary cached TLASes (`self.tlases`) still held pointers into the old slab triggered `0x887A0005` device removal even with a 128-tick grace period. Reverted cleanly.

### 2026-12-04 — ReVIctory Ports (`cores.rs` `VICTORY_LANE_PRIORITY`, `texture/ahead.rs` unstaged guard, `cac3d3c` anti-flicker, `1d5151a` bounded views + `HashMap`)
- **Changes:**
  - `cores.rs`: `VICTORY_LANE_PRIORITY` (on unless `0`) now applies `THREAD_PRIORITY_HIGHEST` on homogeneous CPUs (Ryzen 7 5800X3D).
  - `texture/ahead.rs`: Partitions background upload jobs into `(staged, unstaged)`, aborts & re-queues unstaged/failed jobs via `levels_changed_after`, guards `Job::then()` on `DONE`.
  - `descriptor/host.rs`, `draw.rs`, `resource.rs`: Opt-in `VICTORY_OCCLUSION_FAR=1`, `VICTORY_PLACED_BY_VIEW=1`, `VICTORY_SNAPSHOT_UAV_TABLES=1`.
  - `descriptor.rs`: Switched `Views::index` / `shape_index` to `HashMap` + opt-in `VICTORY_VIEW_EVICT=1` bounded placed-view shapes & sliced idle eviction.
- **Results (`18,219` log lines, `66` gameplay windows, `0` errors):**
  - **Visuals:** Flickering dramatically reduced ("flickering is sooooooo much better"; `VICTORY_OCCLUSION_FAR` fired `far=4 null=0`).
  - **Real FPS:** Median jumped **`12.3–13.0 FPS` → `16.80 FPS`** (`59.52 ms`, `+30–36%`!), min rose `9.3 → 11.74 FPS`, peak **`31.94 FPS`** (`31.31 ms`).
  - **CPU & GPU utilization:** `clock busy_percent` median rose **`82.9% → 91.61%`** (p95 `99.73%`), `idle_ms` halved **`11.63 ms → 4.92 ms`** median, `sender busy_ms` median dropped **`67–70 ms → 56.06 ms`**.
  - **Bottleneck shift:** Now **91.6% GPU-bound** in median gameplay (`~50–54 ms` GPU time), with CPU streaming p95 spikes (`idle_ms = 15.7 ms` p95, `map_ms = 45.4 ms` p95, `prep_ms = 38.2 ms` p95) only during heavy `21 MB/frame` streaming bursts.

### 2026-12-04 — `rt_lift.rs` Correlated `s_and_saveexec` Pruning (`3d84e16`) + Compact Single-Geometry BLAS (`b1eed97`)
- **`3d84e16` (`rt_lift.rs`):** Extended `is_step_counter` to scalar traversal counters and added correlated `s_and_saveexec` false-SSA-phi pruning (`TRANSLATOR_VERSION=21`). Live game lifted **`454/860` RT loops** (`30/83` RT shaders 100%-lifted, 2.6× previous `175`), `0` errors, no visual diff.
- **`b1eed97` (`hw_bvh.rs`):** Added `BlasOpacity::{AllOpaque, AllNonOpaque, Mixed}` CPU pre-scan so all-opaque (`85%` of BLASes, `1,544/1,817`) and all-non-opaque BLASes use single-geometry `NumDescs=1` instead of 2-geometry `opaque_split`. Main 5,000-instance world TLAS `missed` dropped **`126–344` → `4–13`** (`99.7%` hit rate). Median `15.77 FPS` (`63.40 ms`, `91.72%` GPU busy, p95 `99.82%`, `0` errors).

### 2026-12-04 — `VICTORY_ASYNC_COMPUTE=1` + `VICTORY_HW_BVH=1` Fixed & Crash-Free (`2ac6c90` + `hw_bvh.rs` BLAS/TLAS Race Fixes)
- **Changes:**
  - `2ac6c90`: Split `BACKS`/`BACKS_COMPUTE` command-list pools, enforced compute-legal `waits::after` and `sanitize_state`, added `Host::submit_compute_segments` + `image_fence` dual-queue tracking + exact per-producer cross-queue fence targets (`WAIT_DIRECT_ON_COMPUTE` / `WAIT_COMPUTE_ON_DIRECT`), fixed `Job::Value` cross-queue sync.
  - `hw_bvh.rs`: Fixed `VICTORY_ASYNC_COMPUTE=1` + `VICTORY_HW_BVH=1` GPUVM fault (`0x8025.../0x8027...`):
    1. Prebuilt immutable `empty_tlas` synchronously once in `HwBvhManager::new` (eliminates `ensure_empty_tlas` recording `BuildRaytracingAccelerationStructure` out of order on `VICTORY_THIN` / compute lists).
    2. Tracked `HwBlas::born_frame` and filtered `sync_blas_table` to `born_frame < frame` (eliminates out-of-order `VICTORY_THIN` direct lists tracing newly allocated BLASes whose builds were recorded on a later list).
    3. Keyed `blas_tables` / `miss_ring` by `slot = (frame % 3)` with once-per-frame upload/drain (eliminates `frame_tick % 3` same-frame wraparound overwriting in-flight `blas_tables[slot]` and `miss_uav[slot]`).
    4. Made `sync_frame_in_place` read-only on `host_list.is_compute == true` and set `uses_hw_bvh = true` on all `hw_bvh` readers (`current_tlas_va`, `current_remap_va`, fast path).
- **Results (`10` gameplay windows, `0` errors, `0` GPUVM faults):**
  - **Real FPS:** **`16.96 FPS` median** (`59.79 ms`, up from `15.77 FPS` / `63.40 ms`), **`33.42 FPS` peak** (`29.93 ms`), `draws = 7,709` med (up to `9,891`).
  - **Async Compute:** **`24.08` async compute submissions/frame** median (`27.92` max), `1,764` cached BLASes (`2,560 MiB`), `6,560` TLAS instances.
  - **Remaining bottleneck:** Heavy city streaming bursts still hit `map_ms = 26–52 ms` + `prep_ms = 23–39 ms` on `victory-submit`, leaving GPU idle `11–18 ms` (`80–87%` busy) → next up: Pillar 4 (`VICTORY_PIPE_SUBMIT=1`) + GPU shader profiling.

### 2026-12-05 — RT Lifter Correctness, Multi-TLAS, Odd-Winding Parity, DXIL Validator Harness (`TRANSLATOR_VERSION = 28`)
- **Changes:**
  - `rt_lift.rs` + `rayquery.rs` + `hw_bvh.rs` + `draw.rs` + `memory.rs`:
    - Multi-TLAS support (`SLOT_TLAS_SLOTS[0..4]`, `SLOT_HW_REMAP_SLOTS[0..4]`, `USER_TLAS_SOURCE`, `sync_tlas_slots_in_place`, `empty_tlas_va`).
    - Exact `InstanceInclusionMask` (`0x48` / `0x58` / `0xDA`) and `RAY_FLAG_FORCE_NON_OPAQUE` (`0x02`) extraction; `hw_bvh.rs` always preserves TLAS `InstanceMask`/`InstanceFlags`.
    - Odd-permutation `(bi, bj)` winding parity encoded in bit 31 of `out_remap` and XORed into `FrontFace` (verified bit-exact against `bvh::triangle(det > 0)` in `emit::rayquery_tests` on RX 9060 XT).
    - Fixed `InlineAHS` critical-edge PHI predecessor resolution (`self.edges` / `self.killed`), primary `ray_extent` probe enforcement (`chosen_probe`), and BDD forced-literal seeding for `reach[ahs.entry]`.
    - Added reusable Microsoft `dxil.dll` validator test (`emit::validator::tests::validate_dxil_dir_if_env_set`) — all 5 Top-5 GI shaders pass `IDxcValidator::Validate` (`VALID OK`).
    - Gated experimental custom-`AhsPayload` GI lifting behind `VICTORY_HW_BVH_PAYLOAD=1` (off by default) after isolating remaining screen-space overlay / glow artifacts to `VICTORY_HW_BVH_PAYLOAD=1`.
  - `host.rs`: Removed redundant `note_compute_wait_on_direct` stall after `hw_bvh` direct submits.
  - `valhalla/play.sh` + `README.md`: Enabled verified defaults in `./valhalla/play.sh` with `~/.config/vice-xmem/local.env` auto-loading; documented `./valhalla/play.sh` vs upstream `./run.sh`.
- **Live Result (Backed-up Bridge Save, 1080p, RT Performance, FSR Quality, no FG):**
  - `fps = 23.4–27.2 FPS` (`frame_ms = 36.75–42.73 ms`, `preparing_ms = 4.7–12.5 ms`, `gpu_wait_ms = 10.2–18.3 ms`, `draws = 3,897–6,190`), **0 dropped shaders**, **0 errors**.

### 2026-12-06 — Upstream Ports (Rounds 1–5) + Pillar 4 (`VICTORY_PIPE_SUBMIT=1`, `635b9a2`)
- **Changes:**
  - Merged 121 upstream `VIctory-xmem` PRs + ported `larp-amd` & `ReVIctory` improvements (`VICTORY_DIRECT_ALIAS=1`, `VICTORY_TABLE_WRITES=1`, `VICTORY_NO_WATCHDOG=1`, `VICTORY_RECOMP=1` 78 native title CPU functions, AVX2 BCPack, AVX2+FMA DSP convolution, `OMSetSampleMaskX` with non-blocking `ready_async`, boat-mission `view_finish_fix`, FG `hudless.rs`, phone-call `DECODE_CONVERT_OPUS`/`CONVERT_PCM`).
  - **Pillar 4 (`VICTORY_PIPE_SUBMIT=1`):** Added non-blocking `host::has_pending_unmaps` + `Ask::Unmaps` in `queue/behind.rs::Lane::step` so copy-queue `Job::Map`s waiting on pending GPU unmap fences yield to ready graphics/compute submissions instead of stalling `victory-submit`.
- **Live Result (1080p, RT Performance, FSR Quality, no FG):**
  - **`map_drain_ms`:** `32.25–36.63 ms` → **`0.00–1.08 ms`** (**-97%**, `am_stall` `1.0–1.13` → `0.00–0.07`, `pipe_defer = 6.7–37.4`).
  - **`sender busy_ms`:** `68.88–70.75 ms` → **`36.19–48.40 ms`** (**-25 to -32 ms/frame**).
  - **`gpu_wait_ms`:** `31.16–37.76 ms` → **`7.55–20.16 ms`**.
  - **Real FPS:** Lighter scene **`31.95–34.69 FPS`** (`28.8–31.3 ms`); heavy city streaming (`5k–8.6k` draws) jumped **`13.3–18.4 FPS` → `16.0–22.6 FPS`** (`14.6 FPS` even at `10,826` draws). `0` errors, `0.0` unmet waits. Promoted `VICTORY_PIPE_SUBMIT=1` to default in `vice-xmem/play.sh`.
  - **Visuals:** 100% parity with `VICTORY_HW_BVH=0` (under-bridge shadows, colors, and lighting clean; remaining distant grey squares & water grey artifact confirmed identical under `VICTORY_HW_BVH=0`).
  - **Honest Note on `VICTORY_HW_BVH_PAYLOAD=1`:** Reached `30.5–31.4 FPS` when lifting the 13 GI shaders, but still produces moving dark shadows, color glows, and a camera-locked grey overlay (plus 3 dropped shaders) → kept off by default until offline GPU differential parity passes.

### 2026-12-05 — Native ultrawide startup media smoke test

Staged release on RX 9060 XT under Proton-CachyOS. The 3440×1440 presenter logged a 2560×1440 center rectangle at x=440 with blurred sides. FSR 4.1.2 created its 3440×1440 output at Quality with frame generation disabled. The run covered startup, logged the same six shader translation warnings seen in previous runs, and reported no device removal before the deliberate timeout. This was a display smoke test without a gameplay performance comparison. The aspect and Bink tests ran under Proton, including compilation of the blur shader.

### 2026-12-05 — Gaussian side blur and ultrawide startup failure

The Gaussian presenter compiled in release and passed all seven presenter tests under Proton, including shader compilation. At 3440×1440, the earlier blur build and the Gaussian build both reproduced the title watchdog abort at `+0x2215c35` before the first frame. The user’s release log showed the same failure with FSR 4.1.2 at a 0.5882 render scale and ML frame generation. The main title thread was waiting for startup while the window thread was in its message pump, and the GPU submission lane was idle. The hang persisted with explicit paint validation, with PC mouse capture disabled, and in windowed mode. The paint change was removed. A 2560×1440 run reached gameplay and exited cleanly. No gameplay comparison was made for the Gaussian build.

A screenshot capture from the 16:9 reference run remained stuck in XWayland after that run closed. After terminating the capture, the installed release presented frames at 2560×1440 with frame generation disabled. It also presented at 3440×1440 with FSR 4.1.2, scale 0.5882 and ML frame generation enabled. The 3440×1440 run logged a 2560×1440 center rectangle with blurred sides. No window-handling change was needed.

## VICTORY_HW_BVH_PAYLOAD=1 Bisection Log (2026-12-06)

Target: Lift Top 5 GI RT compute shaders (`~12.1 ms/frame` GPU; live bridge save jumped to `24.7–33.7 FPS`, `29.7–40.4 ms`), currently blocked by visual glitch: **blue & pink glows on the ground + dark moving shadows on the ground and bridge wall**.

### Verified Facts (Bridge Save `SAVES=/mnt/Games/victory/saves-backup-bridge`)
- `f22a76fcb967ee59` `header=27` alone (`t252` TLAS 0, 2 `AhsPayload`s): **CLEAN**
- `f22a76fcb967ee59` `header=151` alone (`t252` TLAS 0, 3 `AhsPayload`s, `VICTORY_ASYNC_COMPUTE=0`): **CLEAN**
- `36f04a4ed0ad1d9b` `header=274` alone (`VICTORY_ASYNC_COMPUTE=0`): **CLEAN**
- `f22a76fcb967ee59` all headers (`27, 90, 151`): **GLITCHES** -> bug is 100% isolated to `header=90` (`t250` TLAS 1, 8 `AhsPayload`s).

### Ruled Out on `f22a76fcb967ee59` `header=90` (Do NOT Re-Test)
1. **Step-limit timeout `StatusMask` misclassification (`06f7900`, `e175932`)**: fixed (`0/9` remaining across `gi9/*.bin`); glitch persisted.
2. **`RAY_FLAG_FORCE_NON_OPAQUE` on `AhsPayload` loops**: tested both forced (`b44dfca`) and respecting `rt.extracted_flags` (`b114[12..13]` opaque bypass); exact same glitch.
3. **`VICTORY_HW_BVH_FILTER_BOXES=1`** (inverted/detached TLAS parent boxes): tested; exact same glitch.
4. **`VICTORY_HW_BVH_OPAQUE_SPLIT=0` + `VICTORY_HW_BVH_COMPACT=0`** (2-geometry BLAS split, `preserve_flags`, BLAS compaction): tested; exact same glitch.
5. **Xbox TLAS instance node `+48`/`+52` field order**: verified against `b107[0]` (`+48` = `InstanceMask` in bits `24..31`), `b110` (`+52` = `InstanceFlags` in bits `24..31`), `b115`/`b121` (`+52` = `InstanceID`, `+48` = `InstanceContributionToHitGroupIndex`).
6. **`b115..b137` InlineAHS DXIL vs Xbox IR**: audited instruction-for-instruction; all 4 branches match.

### Root Cause Found (`b108..b110` vs `hw_bvh.rs` `TLAS_EXTRACT_INSTANCES_DIRECT`)
- Disassembly of `f22a76fcb967ee59.bin` `b108[10]` + `b109[0..7]` + `b110[1,3,5]` proved that in a 128-byte Xbox Scarlett BVH4 TLAS instance node, **bytes `64..112` hold the inverse World-to-Object transform in `(inv_tx, inv_ty, inv_tz, inv_M[3][3])` layout** — NOT `float3x4 ObjectToWorld`!
- `TLAS_EXTRACT_INSTANCES_DIRECT` (`hw_bvh.rs:552`) and `TLAS_EXTRACT_INSTANCES_PAGED` (`hw_bvh.rs:459`) were copying `src + 64u, 80u, 96u` straight into `D3D12_RAYTRACING_INSTANCE_DESC::Transform[3][4]`, scrambling `(inv_tx, inv_ty, inv_tz, inv_M00)` into `row0` of every instance transform.
- Fixed both shaders to copy `src + 0u, 16u, 32u` (matching `TLAS_EXTRACT_INSTANCES:495` and `pack_xbox_instance:3953`).
- **Live ground truth from `play.log`:**
  - `m0_48   = [111.0, 0.0, 0.0, -110.77783, 0.0, 310.0, 0.0, -2930.5723, 0.0, 0.0, 0.01, -35.00885]` -> exact `float3x4 ObjectToWorld`!
  - `m64_112 = [0.99799854, 9.45346, 3500.885, 0.009009009, 0.0, 0.0, 0.0, 0.0032258066, 0.0, 0.0, 0.0, 100.0]` -> exact `(inv_t[3], inv_M[3][3])`!
- **Live result with `m0_48` fix + `VICTORY_HW_BVH_FILTER_BOXES=1` + `VICTORY_HW_BVH_DYNAMIC=1` (`f22a76fcb967ee59`):** **100% VISUALLY CLEAN** on bridge save + full city driving stress test (`dyn_rebuilds=9358`, `cached_blases=2175`, `blas_mb=64`, `temp_mb=192`, `evicted=0`, `dropped=0.0`, `15.7–17.6 FPS` at `5.4k–9.7k` draws in dense city driving).
- **Live result with ALL GI shaders (`VICTORY_HW_BVH_PAYLOAD=1`, no `_ONLY`) on bridge save:** **26.48–27.09 FPS** (`36.9–37.8 ms` at `3.9k–4.7k` draws, **`98.4–100.0%` GPU busy**, `0` errors, `0` dropped draws), 99% visually clean (one split-second pink flash on character/ground from mid-frame dynamic BLAS write skipping rebuild until next frame). Fixed mid-frame rebuild (`!dirty_blases.is_empty()` bypasses `tlas_frame` cache, cap `64 -> 256`, clears `tlas_frame` on rebuild) and promoted `VICTORY_HW_BVH_FILTER_BOXES=1`, `VICTORY_HW_BVH_DYNAMIC=1`, and `VICTORY_HW_BVH_PAYLOAD=1` to defaults in `vice-xmem/play.sh`.
