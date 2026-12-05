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

1. **Pillar 1 — Fast RDNA 4 RT Traversal: Hardware RayQuery (`HW_BVH=1`) + Opaque Split (`intersect.rs`, `rt_lift.rs`, `hw_bvh.rs`, `memory.rs`)**
   - *Completed:* DXR 1.1 `RayQuery` + `InlineAHS` (`VICTORY_HW_BVH_ALPHA=1`, `42/54` RT shaders / `175` loops / `143` `InlineAHS` lifted) + **`VICTORY_HW_BVH_OPAQUE_SPLIT=1`** (splits opaque vs. non-opaque triangles per BLAS via bit 0 of Xbox `geometryIndexAndFlags` `+48` and preserves TLAS `InstanceFlags`/`InstanceMask`, cutting `#1` shader `a1b20bc47e3c9597` from `41 ms → <0.35 ms`).
   - *Direction:* Avoid 2-geometry BLAS VRAM inflation (~1.7×) on all-opaque BLASes so `3,000+` BLASes fit inside `VICTORY_HW_BVH_VRAM_MB=2560` without slab recycling (note: never recycle live BLAS slabs while secondary `self.tlases` may still reference them — triggers `0x887A0005`). Lift remaining SGPR-blocked RT loops if GPU frame time exceeds `33 ms`.

2. **Pillar 2 — True Async Compute (`host.rs`, `queue.rs`, `queue/behind.rs`)**
   - *Status (Dormant):* Dedicated `D3D12_COMMAND_LIST_TYPE_COMPUTE` queue (`VICTORY_ASYNC_COMPUTE=1`) is implemented with cross-queue `Wait`/`Signal`, but kept off by default because RADV unified-memory `image_fence` publication hits `0x887A0005`. Revisit after Pillar 4.

3. **Pillar 3 — Unified-Memory CPU Overhead & Non-Draining `CopyPageMappingsBatchX` (`queue.rs`, `host.rs`, `xmem.rs`, `bind.rs`, `inplace.rs`, `pool.rs`)**
   - *Completed:* `VICTORY_ASYNC_MAP=1` (`am_fall = 0.0`), `VICTORY_POOL_SMALL=1` (`-1.4 GB` VRAM), `VICTORY_KEEP_HOST_BUFFERS=1`, `VICTORY_SHARED_PRELUDE_ALLOC=1` (frame-scoped, `prel_take = 0.40 ms` med), batched `title_memory_views` + `VICTORY_MAP_GROUP=512` (`map_bind_ms = 4.97 ms` med), `VICTORY_ASYNC_LAND=1` (`land_ms = 0.73 ms` med). Keep `VICTORY_LATE_WAIT_LISTS=256` (512 regresses `am_stall`), `VICTORY_ROOM_PERCENT=86`, `VICTORY_PLACED_SHARDS=1`, `VICTORY_TITLE_AFFINITY=spread`.

4. **Pillar 4 — 2-Stage Pipelined Submission (`queue/behind.rs`, `host.rs`)**
   - *Problem:* In dense city streaming (`21 MB/frame` textures), `victory-submit` stalls `~23–34 ms` on `am_stall` (`map_ms`) waiting for frame `N` on GPU, and *then* runs `prep_ms = 24.6 ms` sequentially, leaving the GPU idle `11.6–20 ms/frame` (`83%` busy) while lighter scenes already hit `33.4 FPS` (`99.9%` busy).
   - *Direction:* Split `Lane::serve` into a 2-stage pipeline (`VICTORY_PIPE_SUBMIT=1`: Stage A `victory-prep` prepares submission `N+1` while Stage B `victory-submit` executes/waits on `N`).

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
   - **Never** wire `InlineAHS` phis (`ahs_phis`, `payloads`, `probe_incoming`) directly to `ahs_tails[&pred]` without resolving critical-edge split blocks via `self.edges.get(&(pred, target))` and skipping `self.killed` edges — mismatched PHI predecessors produce invalid DXIL and random color glitches.
   - **Never** let `chosen_probe` in `rt_lift.rs` pick a secondary/AHS-private `HitT` (e.g. `10000.0f` payload) as `old_probe_phi` — `old_probe_phi` MUST reach primary `ray_extent` (`ops[0]`), otherwise `10000.0f != -1.0f` commits every non-opaque triangle as solid.
   - **Always** preserve TLAS `InstanceMask`/`InstanceFlags` in `hw_bvh.rs` (`preserve_flags = 1`), extract `InstanceInclusionMask` + `RAY_FLAG_FORCE_NON_OPAQUE` in `rt_lift.rs`, and preserve odd-permutation `(bi, bj)` winding parity via bit 31 of `out_remap` (`((bi + 1) % 3) != bj`, XORed into `FrontFace`).
   - **Never** ship or live-test `rt_lift.rs` changes without first validating lifted DXIL with `IDxcValidator::Validate` (`emit::validator::tests::validate_dxil_dir_if_env_set` + `dxc.exe -dumpbin`) and checking `play.log` for **zero** `shader does not translate; its pipelines' draws are dropped` warnings. Keep experimental `VICTORY_HW_BVH_PAYLOAD=1` off by default until GPU differential parity passes.
   - **Never** call `UpdateTileMappings` on a heap opened via `OpenExistingHeapFromAddress*` / `um.rs` — triggers immediate device removal.
   - **Never** let `hw_bvh::sync_frame*` clobber compute root signature, PSO, or bound descriptor tables (`memory_ready` must run before `record_tables`, and restore compute root sig + PSO when `hw_bvh_ran`).
   - **Never** misclassify `image_sample(tex, uv(bary_u, bary_v))` as a barycentric live-out in `rt_lift.rs` (causes black textures).
   - **Never** use `CreateCommittedResource` per BLAS in `hw_bvh.rs` — always sub-allocate inside 64 MiB `BlasSlab` heaps, and **never** recycle/overwrite a `BlasSlab` while any cached secondary TLAS in `self.tlases` may still reference it (triggers `0x887A0005`).
   - **Never** let `VICTORY_ASYNC_MAP=1` execute `Mode::Open` or CPU `VirtualFree`/`Unmap` on a VA overlapping `Line.pending_unmaps` without calling `settle_unmaps()` first; always fall back to `queue_drained` on `Mode::Replace`. Keep `VICTORY_LATE_WAIT_LISTS` default at `256` (`512` regresses `am_stall`).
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
   - `emit::rayquery_tests`: validates DXR 1.1 `RayQuery` DXIL + hardware RT core execution + `FrontFace` vs `bvh::triangle(det > 0)` parity.
   - `emit::validator::tests::validate_dxil_dir_if_env_set`: validates dumped `.dxil` containers (`VICTORY_TEST_DUMP_DXIL` → `VICTORY_VALIDATE_DXIL_DIR`) against Microsoft `dxil.dll` (`IDxcValidator::Validate`).
   - `victory-gpu::hw_bvh::tests::xbox_bvh4_to_native_tlas_roundtrip`: validates GPU BVH4→BLAS→TLAS roundtrip.
3. **Release Build:**
   ```bash
   VALHALLA_HOME=/mnt/Games/victory/xmem-home ./valhalla/build.sh release
   ```
4. **Live Benchmark (Standard Reference Command — 1080p, RT ON, FSR Quality, no FG):**
   Machine-local paths live in `~/.config/vice-xmem/local.env` (outside repo), and verified defaults are built into `./valhalla/play.sh`:
   ```bash
   ./valhalla/play.sh
   # Deterministic bridge save test:
   SAVES=/mnt/Games/victory/saves-backup-bridge ./valhalla/play.sh
   ```
   Always check `play.log` for **0** `shader does not translate` warnings and record `fps`, `frame_ms`, `preparing_ms`, `gpu_wait_ms`, `draws`, and visual parity notes into `PERF_LOG.md`.
