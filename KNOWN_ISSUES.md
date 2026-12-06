# Known Issues — Valhalla-xmem (AMD RDNA 4 / Linux)

Tracked remaining issues as of 2026-12-06 (`HEAD = 0dfb81b`).

---

## 1. Crash 1–2 Seconds After Loading Into the World (`3440×1440`)
- **Symptom:** `radv: GPUVM fault detected at address 0x8026xxxxxxxx` (`CLIENT_ID: (TCP) 0x8`, `PERMISSION_FAULTS: 3`, `RW: 0`) → `0x887A0005` roughly 1–2 seconds after loading into the world at `3440×1440` ultrawide.
- **Ruled out:**
  - `VICTORY_ASYNC_COMPUTE=1` (still crashed identically with `VICTORY_ASYNC_COMPUTE=0` and `VICTORY_ASYNC_COMPUTE_SYNC=1`)
  - Frame Generation (`FG=off` still crashed identically)
  - Texture eviction `sweep` (`0dfb81b` stopped `let_go_idle` below 80% real VRAM; crashed with `let_go=0` and `0 given back to the card`)
  - Buffers / HW-BVH (`book-244.tsv` confirmed zero buffers exist within 596 MiB of the faulting VA)
- **Key clue:** Running with `RADV_DEBUG=hang` (which serializes/drains GPU submissions) **stopped the crash completely** → confirms a CPU↔GPU timing/synchronization race on newly allocated texture memory or descriptor publication during the 1–2s world-load burst.
- **Next steps:**
  - Audit `texture/ahead.rs` (copy-queue uploads), `host.rs::submit()` (`image_fence::sending` timing vs `vkd3d-proton` async submit), and `descriptor/host.rs` (`HostHeap` descriptor publication / `CopyDescriptorsSimple`) for any path that publishes a newly allocated texture or heap before in-flight GPU work finishes.

---

## 2. Greyish Artifacts on Water and Glass (Cars, Windows, etc.)
- **Symptom:** Greyish artifacts/patches on water surfaces and transparent glass (car windshields/windows).
- **Primary suspects:**
  - **HW-BVH RT reflection/refraction shaders (`VICTORY_HW_BVH_ALPHA=1` / `VICTORY_HW_BVH_PAYLOAD=1` / `VICTORY_HW_BVH_OPAQUE_SPLIT=1`):** Water and car glass are the primary consumers of transparent/non-opaque RT rays (`InlineAHS` / `AhsPayload`), `InstanceInclusionMask` filtering, and `FrontFace` winding.
  - **Quick bisection:** Test toggling `VICTORY_HW_BVH_PAYLOAD=0` / `VICTORY_HW_BVH_OPAQUE_SPLIT=0` / `VICTORY_HW_BVH=0` on a car glass / water scene to confirm whether the grey tint comes from HW-BVH ray traversal or from a raster/format/SSR shader.

---

## 3. Dark Moving Shadows Under Shadowed Areas (e.g., Under a Bridge)
- **Symptom:** Dark moving shadows/smears appearing in already-shadowed areas (such as under a bridge).
- **Primary suspects:**
  - **RTGI / RT shadow shaders (`VICTORY_HW_BVH_PAYLOAD=1` / `VICTORY_HW_BVH_FILTER_BOXES=1` / `VICTORY_HW_BVH_DYNAMIC=1`):** Moving dark shadows under bridges strongly point to either:
    1. Stale/missing dynamic BLASes or TLAS instance updates (`dirty_blases` / `tlas_frame` cache),
    2. `AhsPayload` / `InlineAHS` committing a hit or returning wrong `HitT` / `FrontFace` / `InstanceMask` on shadow/GI rays, or
    3. `VICTORY_HW_BVH_FILTER_BOXES=1` filtering or mis-classifying thin/degenerate shadow-caster geometry.
  - **Quick bisection:** Compare the bridge shadow area with `VICTORY_HW_BVH_PAYLOAD=0` and `VICTORY_HW_BVH_FILTER_BOXES=0` (or `VICTORY_HW_BVH=0`) to isolate the exact switch and shader hash.
