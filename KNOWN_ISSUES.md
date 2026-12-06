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
- **What we found and fixed via systematic IR audit of all 9 `AhsPayload` shaders (`gi9/*.bin`) + RX 9060 XT GPU test:**
  1. **`find_instance_mask` returned `None` (`0xFF`) on 20/41 `AhsPayload` loops across 5 of the 9 shaders:**
     - `41d9434155880e8a` & `6d7fe7745ab9c6d8` (8 loops): computed `s_lshl_b32(S_mask, 24)` inside `body` before `v_and_b32`, which `find_instance_mask` rejected because the shift was in-loop. Now unwrapped to `RayMask::Val(S_mask)`.
     - `381ef16494cc782d` & `8e5d070d8d4793ea` (6 loops): scalarized TLAS instance fetches (`s_load_dwordx4` from `inst_node + 48` via `v_cndmask_b32` + `v_readfirstlane_b32`, masked via `s_and_b32` with `s_lshl_b32(S_mask, 24)`). Now extracted as `RayMask::Val(S_mask)`.
     - `22f3f0f74693bff9` (6 loops): scalarized `s_and_b32(S(8), 0xA000_0000)` now extracted as `RayMask::Const(0xA0)`.
     - **Zero** `AhsPayload` loops now fall back to `mask = 0xFF`.
  2. **`find_ray_flags` dropped `CULL_BACK_FACING_TRIANGLES` (`0x10`) to `0x0` on 6 loops (`381ef16494cc782d`, `8e5d070d8d4793ea`):**
     - Compiler emitted unfused `v_or_b32(opq, v_and_b32(3, v_mul_i32_i24(1, v_cull)))` inside `v_bfi_b32(60, v_lshlrev_b32(2, ...))` instead of fused `v_and_or_b32`. Now recognized and emitted as `0x10`.
  3. **`find_blas_base_shr8` ignored 32-bit `image_bvh_intersect_ray` loops (`381ef16494cc782d`, `8e5d070d8d4793ea`):**
     - Left `tlas_load_site = None` (slot 0 fallback). Now traces `rsrc` (`Scalar { code, dwords: 4 }`) back to the originating `s_load_dwordx4`.
  4. **Verification:**
     - All 9 lifted `AhsPayload` shaders pass Microsoft `dxil.dll` (`IDxcValidator::Validate` → `VALID OK`, 0 errors).
     - Added permanent RX 9060 XT DXR 1.1 GPU test `emit::rayquery_tests::ray_query_ahs_payload_mask_and_cull_parity` verifying 2-geometry `OPAQUE_SPLIT` BLAS + `InlineAHS` `AhsPayload` + `InstanceInclusionMask` (`0xA0`) + `RAY_FLAG_CULL_BACK_FACING_TRIANGLES` (`0x10`) — passed 3/3 on live hardware.
  - **Status:** Ready for live visual verification on water, car glass, and under-bridge shadows.
