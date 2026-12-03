# AGENTS.md — Valhalla-xmem (AMD RDNA 4 / Linux) Engineering & Architecture Guide

This repository (`Valhalla-xmem`, branch `perf/hw-bvh-rdna4`) runs an Xbox Series title directly on Linux + AMD RDNA 4 GPUs via patched RADV unified memory (`um.rs`) + `vkd3d-proton` + Proton/Wine (`ntsync`), with a target of **30+ FPS real (no Frame Generation / no FSR Performance crutches) at 1080p → 1440p with Ray Tracing ON**.

Our core philosophy is **porting, not emulating**: replace software page-directory waterfalls, CPU memory scans, and serialized queues with native RDNA 4 D3D12 / DXR 1.1 architecture.

---

## 1. Reference Hardware & Runtime Environment

- **CPU:** AMD Ryzen 7 5800X3D (8C / 16T, 3D V-Cache)
- **GPU:** AMD Radeon RX 9060 XT (`gfx1200`, RDNA 4, 16 GB VRAM, 32 CUs, ReBAR / HVV, DXR 1.1)
- **OS / Stack:** Linux (CachyOS), patched RADV (Mesa 26.3.1), patched `vkd3d-proton`, Proton-CachyOS (`ntsync`)
- **All runtime/derived data lives outside the repo (`VALHALLA_HOME=/mnt/Games/victory/xmem-home`):**
  - Game dump: `/mnt/Games/GTA6.Xbox` (`game_scarlett_master.exe`)
  - Built binaries: `/mnt/Games/victory/xmem-home/bin/{victory.exe,victory-diag.exe}`
  - Third-party DLLs (`dxgi.dll`, `d3dcompiler_47.dll`, `dxil.dll`, `fidelityfx/`, `fsr4/`): `/mnt/Games/victory/xmem-home/dlls/` and `/mnt/Games/victory/xmem-home/bin/`
  - Wine prefix: `/mnt/Games/victory/xmem-home/prefix`
  - Logs: `/mnt/Games/victory/xmem-home/logs/play.log`
  - Saves: `/mnt/Games/victory/data`

---

## 2. North-Star Architecture (The 4 Structural Pillars)

Every major performance change should move the codebase toward these four pillars (all gated behind opt-in `VICTORY_*` switches until verified):

1. **Pillar 1 — Fast RDNA 4 RT Traversal: Hardware RayQuery (`HW_BVH=1`) + Waterfall-Free SW-BVH (`intersect.rs`, `rt_lift.rs`, `hw_bvh.rs`, `memory.rs`)**
   - *SW-BVH Problem:* Even with `VICTORY_BVH_IN_PLACE=1`, `memory.rs` slices unified memory into `182 × 128 MiB` stretches and `lower.rs::memory` emits `NonUniformResourceIndex` (`non_uniform = true`) on every `rawBufferLoad`, forcing RDNA 4 Wave64 waterfall serialization loops across all 64 RT shaders and 332 BVH build dispatches.
   - *HW-BVH Problem:* DXR 1.1 `RayQuery` + GPU `miss_ring` + multi-TLAS caching + 64 MiB `BlasSlab` sub-allocation are working (99.9% BLAS coverage), but only `23 / 64` opaque RT shaders are lifted — all `41` heaviest 24/36-loop RTGI/reflection shaders are skipped for `alpha_sample`.
   - *Direction:*
     - Collapse `memory.rs` stretches (`128 MiB → 2 GiB`, matching `um.rs` `STRIDE`) + add Wave64 uniform fast path (`WaveActiveAllEqual(copy)` → `non_uniform = false`) to immediately speed up both SW-BVH and the 332 BVH build dispatches.
     - Implement proper `RayQuery::Proceed()` candidate-triangle lifting for `alpha_sample` loops in `rt_lift.rs` (`RAY_FLAG_NONE` → `CandidateTriangleBarycentrics` → existing alpha-test texture sample → `CommitNonOpaqueTriangleHit()`), verified with RX 9060 XT GPU unit tests.

2. **Pillar 2 — True Async Compute (`host.rs`, `queue.rs`, `queue/behind.rs`)**
   - *Problem:* All 332 BVH build/refit + 14 RT compute dispatches run serially on the single host graphics queue.
   - *Direction:* Give compute queues a real host `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue behind `VICTORY_ASYNC_COMPUTE=1`, translating cross-queue waits/signals into real GPU `ID3D12CommandQueue::Wait` / `Signal` calls so BVH/RT compute overlaps with graphics rasterization on RDNA 4 CUs.

3. **Pillar 3 — Unified-Memory CPU Overhead & Non-Draining `CopyPageMappingsBatchX` (`queue.rs`, `host.rs`, `xmem.rs`, `watch.rs`, `descriptor/host.rs`)**
   - *Problem:* 20-bucket `victory-submit` profiling (`other_ms = 0.0`) proved `map_drain_ms = 23–42 ms/frame` (~50% of frame time!) because `CopyPageMappingsBatchX` (`3.5–5.2×/frame`) calls `host.queue_drained()` (`vkd3d-proton::LockCommandQueue`), draining the entire GPU queue 4–5×/frame even though `replacements = 0` out of 311k page ops.
   - *Direction:* Implement `VICTORY_ASYNC_MAP=1`: apply `Mode::Open` immediately with zero queue drain, defer `Mode::Close` as `Late::Unmap` on `victory-relay` behind the latest `Flight` fence, and only settle overlapping pending unmaps or fall back to `queue_drained` on `Mode::Replace`. Keep `VICTORY_PLACED_SHARDS=1` + `VICTORY_ROOM_PERCENT=94` + `VICTORY_TITLE_AFFINITY=spread` clean.

4. **Pillar 4 — `prep_def_ms` Optimization + 2-Stage Pipelined Submission (`queue/behind.rs`, `host.rs`, `list/thin.rs`)**
   - *Problem:* After `map_drain_ms`, `prep_ms = 18–34 ms/frame` (dominated by `prep_def_ms = 8–24 ms`: `run_deferred` + `batch.fill`/`flush`) + `land_ms = 2–13 ms` keep the single `victory-submit` thread above 30 ms.
   - *Direction:* Optimize `prep_def_ms` and split `Lane::serve` into a 2-stage pipeline (`VICTORY_PIPE_SUBMIT=1`: Stage A `victory-prep` prepares submission `N+1` while Stage B `victory-submit` executes/lands `N`).

---

## 3. Crate Map & Platform Boundaries

| Crate | Platform | Role |
|---|---|---|
| `victory-core` | Portable | Config, asset-policy guard (`ensure_outside_repo`), logging |
| `victory-pe` | Portable | Read-only PE32+ and import-library analysis |
| `victory-formats` | Portable | Console texture tiling/detiling (`Layout::walk`), BCPack, XMA/Opus audio |
| `victory-shader` | Portable (GPU tests via Wine) | Xbox GCN/RDNA shaders → SSA IR → DXIL (`bvh.rs`, `emit/intersect.rs`, `emit/rt_lift.rs`, `emit/rayquery.rs`) |
| `victory-pipeline` | Portable | Content-addressed conversion cache |
| `victory-game` | Portable | Title-specific build identities, formats, hooks |
| `victory-loader` | Windows | PE mapping, TLS redirection, crash handler |
| `victory-hle` | Windows | Console OS/API emulation (`xmem.rs`, `kernel.rs`, `files.rs`) |
| `victory-gpu` | Windows | D3D12.X → host D3D12, `um.rs` unified memory, `hw_bvh.rs`, `memory.rs`, submission lane |
| `apps/victory` | Windows | CLI front end (`run`, `shaders`, `warm`, `replay`, `census`) |
| `xtask` | Portable | `cargo run --locked -p xtask -- policy` (asset policy check) |

---

## 4. Hard Invariants (Never Violate)

1. **Asset Policy (`docs/asset-policy.md`, Rule #1):**
   - **Never** commit game assets, executables, shader dumps, disassembled game code, screenshots, `vkd3d-proton.cache`, or binary blobs.
   - All derived/runtime data must stay outside the repo (`VALHALLA_HOME`).
   - Always verify with `cargo run --locked -p xtask -- policy` before committing.
2. **D3D12 / DXIL Device-Removal & Validation Hazards:**
   - **Never** emit `phi %dx.types.Handle` in DXIL — DXIL validator rejects it. Perform buffer loads inside each branch and `phi` the loaded `i32`/`f32` values instead.
   - **Never** call `UpdateTileMappings` on a heap opened via `OpenExistingHeapFromAddress*` / `um.rs` — triggers immediate device removal.
   - **Never** let `hw_bvh::sync_frame*` clobber compute root signature, PSO, or bound descriptor tables (`memory_ready` must run before `record_tables`, and restore compute root sig + PSO when `hw_bvh_ran`).
   - **Never** misclassify `image_sample(tex, uv(bary_u, bary_v))` as a barycentric live-out in `rt_lift.rs` (causes black textures).
   - **Never** use `CreateCommittedResource` per BLAS in `hw_bvh.rs` — always sub-allocate inside 64 MiB `BlasSlab` heaps.
   - **Never** let `VICTORY_ASYNC_MAP=1` execute `Mode::Open` or CPU `VirtualFree`/`Unmap` on a VA overlapping `Line.pending_unmaps` without calling `settle_unmaps()` first; always fall back to `queue_drained` on `Mode::Replace`.
3. **Feature Switches, Honesty & Safety:**
   - Every new optimization must be gated behind an opt-in `VICTORY_*` environment variable (off by default) with a doc comment **at the exact site where the variable is read**.
   - **No FPS crutches:** Always benchmark **real rendered FPS** (no `FG=1`, no `VICTORY_FFX_SCALE=0.5`).
   - Log every tested build honestly in `PERF_LOG.md` (both wins and regressions).
4. **Rust Lint Policy (`Cargo.toml`):**
   - `unsafe_op_in_unsafe_fn = "deny"` and `unused_must_use = "deny"`.
   - Document every `unsafe` block with a `// SAFETY:` comment.

---

## 5. Deterministic Verification Loops

Never claim a performance or correctness win without running the matching check:

1. **Asset Policy & Portable Unit Tests (Linux):**
   ```bash
   cargo run --locked -p xtask -- policy
   cargo test --locked -p victory-shader -p victory-formats -p victory-core
   ```
2. **RX 9060 XT Hardware GPU Unit Tests (Cross-compiled Windows `.exe` under Proton Wine):**
   ```bash
   cargo xwin test --locked -p victory-shader --lib emit::intersect_tests --no-run --target x86_64-pc-windows-msvc
   # Copy compiled deps/victory_shader-*.exe into $VALHALLA_HOME/bin/shader_test.exe (for native d3dcompiler_47.dll & dxil.dll),
   # run with VK_DRIVER_FILES, WINEPREFIX, WINEDLLOVERRIDES='d3d12,d3d12core,dxgi=n;d3dcompiler_47,dxil=n,b', then rm shader_test.exe.
   ```
   - `emit::intersect_tests`: validates **311 ray/node cases** bit-exact on RX 9060 XT (`VICTORY_RT_FAST_MATH=0`).
   - `emit::rayquery_tests`: validates DXR 1.1 `RayQuery` DXIL + hardware RT core execution.
   - `victory-gpu::hw_bvh::tests::xbox_bvh4_to_native_tlas_roundtrip`: validates GPU BVH4→BLAS→TLAS roundtrip.
3. **Release Build:**
   ```bash
   VALHALLA_HOME=/mnt/Games/victory/xmem-home ./valhalla/build.sh release
   ```
4. **Live Benchmark (Standard Reference Command — 1080p, RT ON, FSR Quality, no FG):**
   ```bash
   VALHALLA_HOME=/mnt/Games/victory/xmem-home \
   WINE_BIN=/mnt/Games/victory/proton-cachyos-11.0-20261125-base-247-gf18434dc-x86_64_v3/files/bin/wine \
   WINESERVER_BIN=/mnt/Games/victory/proton-cachyos-11.0-20261125-base-247-gf18434dc-x86_64_v3/files/bin/wineserver \
   GAME_EXE=game_scarlett_master.exe SAVES=/mnt/Games/victory/data \
   VICTORY_BVH_BUILDER=1 VICTORY_BVH_IN_PLACE=1 VICTORY_RT_FAST_MATH=1 \
   VICTORY_TITLE_AFFINITY=spread VICTORY_PLACED_SHARDS=1 VICTORY_ROOM_PERCENT=94 \
   RT_PRESET=performance FSR=1 ./valhalla/play.sh
   ```
   Always record `fps`, `frame_ms`, `preparing_ms`, `refresh all_ms`, `sender busy_ms`, `clock busy_percent`, `draws`, and visual notes from `/mnt/Games/victory/xmem-home/logs/play.log` into `PERF_LOG.md`.
