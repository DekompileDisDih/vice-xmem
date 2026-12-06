# Known Issues — vice-xmem (AMD RDNA 4 / Linux)

Tracked remaining issues as of 2026-12-06.

---

## 1. Crash 1–2 Seconds After Loading Into the World (`3440×1440`)
- **Symptom:** `radv: GPUVM fault detected at address 0x8026xxxxxxxx` (`CLIENT_ID: (TCP) 0x8`, `PERMISSION_FAULTS: 3`, `RW: 0`) → `0x887A0005` roughly 1–2 seconds after loading into the world at `3440×1440` ultrawide.
- **Ruled out:**
  - `VICTORY_ASYNC_COMPUTE=1` (crashed identically with `VICTORY_ASYNC_COMPUTE=0` and `VICTORY_ASYNC_COMPUTE_SYNC=1`)
  - Frame Generation (`FG=off` crashed identically)
  - Texture eviction `sweep` (`0dfb81b` stopped `let_go_idle` below 80% real VRAM; crashed with `let_go=0` and `0 given back to the card`)
  - Buffers / HW-BVH (`book-244.tsv` confirmed zero buffers exist within 596 MiB of the faulting VA)
- **Key clue:** Running with `RADV_DEBUG=hang` (which serializes/drains GPU submissions) **stopped the crash completely** → confirms a CPU↔GPU timing/synchronization race during the 1–2s world-load burst.
- **Action:** Porting upstream `Valhalla-xmem` texture/memory synchronization fixes (`VICTORY_READ_LOCK`, `VICTORY_BAKE_SETTLE`, `VICTORY_BAKE_EXACT`, `VICTORY_STAND_EARLY`) and 16 GB VRAM management (`VICTORY_TARGETS_SCALED`, `VICTORY_TARGETS_LATER`, `VICTORY_COLD_FOR_TEXTURES`) first, then re-testing.

---

## 2. & 3. HW-BVH `AhsPayload` Leftover Artifacts (`VICTORY_HW_BVH_PAYLOAD=1`)
- **Confirmed root cause:** Setting `VICTORY_HW_BVH_PAYLOAD=0` **completely removes** the greyish artifacts on water and car glass (and isolates the under-bridge dark moving shadow artifact to the `AhsPayload` RT lifting path).
- **What we fixed previously (`2f8c05b`, `4802e2b`):**
  1. Fixed Xbox Scarlett 128-byte TLAS `InstanceNode` `ObjectToWorld` matrix offset (`src + 0, 16, 32` instead of `src + 64, 80, 96`, which was `WorldToObject`).
  2. Removed the bogus `RAY_FLAG_FORCE_NON_OPAQUE` override on `AhsPayload` loops so opaque triangles bypass `InlineAHS`.
  3. Added `VICTORY_HW_BVH_DYNAMIC=1` + mid-frame `dirty_blases` rebuilds (`cap 64 -> 256`) to stop stale dynamic character/vehicle BLASes from producing pink/blue spots.
  - That eliminated ~99% of the severe pink/blue/white GI corruption, **but leftover artifacts remain** on water/car glass reflections (greyish patches) and shadowed areas under bridges (dark moving shadows).
- **Why ad-hoc visual whack-a-mole is NOT sustainable:**
  - `AhsPayload` lifts multiple distinct RT shaders (GI, reflections, shadows) with custom per-ray payload state (`HitT`, `FrontFace`, `InstanceMask`, `RayFlags`, `InstanceID`, `PrimitiveIndex`, `Barycentrics`, `ObjectToWorld`, multi-hit attenuation).
  - Visually hunting one shader at a time in live gameplay misses subtle per-shader divergences (e.g., water/glass reflection rays vs. shadow rays vs. GI rays).
- **Proper end-to-end engineering solution needed:**
  1. **Keep `VICTORY_HW_BVH_PAYLOAD=1` auditable per-shader** (or gate reflection/shadow shaders cleanly until verified).
  2. **Build an automated GPU Differential Parity Test Harness** (extending `victory-shader` GPU tests / `victory replay --compare`):
     - Capture 1 deterministic RT frame containing water, car glass, and under-bridge shadows (`VICTORY_RECORD=<dir>`).
     - Run **both** software-BVH (`VICTORY_HW_BVH_PAYLOAD=0`) and hardware-BVH (`VICTORY_HW_BVH_PAYLOAD=1`) on the exact same frame via `victory replay --compare`.
     - Diff per-pass outputs (pixel-exact / RMSE per RT dispatch hash) to immediately pinpoint **which exact shader hash + loop header** diverges on water, glass, and under-bridge shadows, and verify every fix deterministically in <10 seconds before any live run.
