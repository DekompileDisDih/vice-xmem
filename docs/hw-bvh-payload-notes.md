# HW-BVH `AhsPayload` Investigation & Clean Fixes Log

This document records the engineering work, verified permanent fixes, and open investigation state for experimental `VICTORY_HW_BVH_PAYLOAD=1` (lifting custom-payload `InlineAHS` RT GI shaders on AMD RDNA 4 / DXR 1.1).

---

## 1. Permanent Fixes Shipped (Safe & Verified with `VICTORY_HW_BVH_PAYLOAD=0`)

1. **DXR Face-Culling & Opacity Ray Flags (`crates/victory-shader/src/emit/rayquery.rs`, `rt_lift.rs`)**
   - Added `SKIP_CLOSEST_HIT_SHADER`, `CULL_BACK_FACING_TRIANGLES (0x10)`, `CULL_FRONT_FACING_TRIANGLES (0x20)`, `CULL_OPAQUE (0x40)`, and `CULL_NON_OPAQUE (0x80)` to `ray_flags`.
   - Replaced `find_force_non_opaque` with `find_ray_flags`, extracting `FORCE_NON_OPAQUE`, `FORCE_OPAQUE`, `CULL_BACK_FACING_TRIANGLES`, and `CULL_FRONT_FACING_TRIANGLES` from Xbox `v_mul_i32_i24` + `v_and_or_b32` + `v_bfi_b32`.

2. **Exact Node-Order Triangle Winding + 4-bit `(bi, bj)` Barycentric Remap (`crates/victory-gpu/src/hw_bvh.rs`, `rt_lift.rs`, `lib.rs`)**
   - `BVH4_EXTRACT_TRIANGLES` and `BVH4_EXTRACT_TRIANGLES_PAGED` now emit BLAS vertices in exact Xbox node order `(V0, V1, V2)` instead of permuted `(V_first, V_bi, V_bj)` (which previously flipped winding on ~50% of triangles and broke hardware `CULL_BACK_FACING_TRIANGLES`).
   - Encoded `(bi, bj)` in bits `[31:28]` of `out_remap` (`(node_ptr_base | k) | (bi << 28) | (bj << 30)`).
   - `rt_lift.rs` masks `TriNodePtr` with `0x0FFF_FFFF`, uses `CandidateTriangleFrontFace` / `CommittedTriangleFrontFace` directly (no XOR), and permutes `(1 - u - v, u, v)` into exact Xbox `(I, J)` barycentrics.
   - Bumped `TRANSLATOR_VERSION` to `31`.

3. **Zero Dropped RT Shaders & 100% `dxil.dll` Validation (`crates/victory-shader/src/emit/rt_lift.rs`)**
   - Moved BDD forced-literal & skipped-`EXEC` `self.lane_bits` seeding *before* `ahs.prologue_steps`, eliminating all 3 `"a lane mask from a carry"` translation failures.
   - Wired skipped interior predecessors of `rt.exit` (`self.tail[pred] = Some(done_bb)`) with safe PHI fallbacks for unmapped interior-body args, fixing 23/50 DXIL dominance validation failures and 4 runtime dropped shaders.
   - Result: **0 dropped shaders** across all 25,694 shaders in `shaders.rpf` and in live gameplay (`drops=0`), and 100% pass rate against Microsoft `dxil.dll` (`IDxcValidator::Validate`).

4. **Diagnostics Build Fixes (`draw.rs`, `host.rs`, `fidelityfx.rs`)**
   - Fixed stale `diagnostics`-gated call sites in `draw.rs`, `host.rs` (`fg.prepare` rect), and `fidelityfx.rs` so `./vice-xmem/build.sh diag` compiles cleanly.

5. **Experimental Opt-In Diagnostic Switches (Off by Default)**
   - `VICTORY_HW_BVH_PAYLOAD_ONLY` / `VICTORY_HW_BVH_PAYLOAD_SKIP`: per-shader hash bisection for `AhsPayload` lifting (keyed in `shader_cache.rs`).
   - `VICTORY_HW_BVH_FILTER_BOXES=1`: GPU compute pass (`TLAS_FILTER_INVERTED_BOXES`) walking the Xbox BVH4 TLAS box tree from `hdr[48..52]` (`root_ptr`) up to `(hdr[4..8] + 1) * 64` bytes to zero `AccelerationStructure` for inverted-box hidden instances, with a fail-open guard (`visited > 0`).

---

## 2. Open Issue: `VICTORY_HW_BVH_PAYLOAD=1` Visual Artifacts (Deferred)

### Symptoms
When `VICTORY_HW_BVH_PAYLOAD=1` is enabled, lifting the 5 GI shaders (`36f04a4ed0ad1d9b`, `f22a76fcb967ee59`, `3592426e3e9142d8`, `b58eb3ca6ee46427`, `6d7fe7745ab9c6d8`) produces moving dark shadows and random glowing color patches. With `VICTORY_HW_BVH_PAYLOAD=0` (42 non-payload RT shaders on HW-BVH), visuals are 100% clean.

### Ruled Out
- **Opaque/non-opaque split (`VICTORY_HW_BVH_OPAQUE_SPLIT=0`)**: artifacts remained.
- **Async compute TLAS race (`VICTORY_ASYNC_COMPUTE=0`)**: artifacts remained.
- **Per-shader isolation**: all 5 GI shaders contribute; not a single-shader bug.
- **DXIL validity / dropped shaders**: 0 drops, 100% `IDxcValidator::Validate` pass.
- **Multi-TLAS slot binding (`USER_TLAS_SOURCE`)**: all 5 GI shaders cleanly resolve their 2–3 distinct TLAS table slots (`Other(272..274)`).
- **Triangle winding & `CULL_BACK_FACING_TRIANGLES`**: fixed and verified (reduced dark glitches noticeably, but did not eliminate the glowing patches).

### Confirmed Next Steps When Resuming
1. **Verify `VICTORY_HW_BVH_FILTER_BOXES=1` with the fixed `(hdr[4..8] + 1) * 64` TLAS byte size:**
   - Earlier live runs had two bugs in `TLAS_FILTER_INVERTED_BOXES`: Run 1 hardcoded `root_offset = 64` (visited 0 -> emptied TLAS -> artifacts vanished, proving the artifacts come from hits on the lifted GI shaders); Run 2 used `hdr[4..8]` as bytes instead of 64-byte node count (visited 0 -> fail-open guard disabled filtering).
   - With `(hdr[4..8] + 1) * 64` now fixed, one quick check will tell us whether inverted boxes exist in the TLAS at all.
2. **Offline GPU Differential Test (No Live Launches Needed):**
   - If inverted boxes are not the cause, run one of the 5 GI shaders (e.g. `f22a76fcb967ee59`) on RX 9060 XT under Wine comparing software BVH4 (`VICTORY_HW_BVH_PAYLOAD=0`) vs hardware RayQuery (`VICTORY_HW_BVH_PAYLOAD=1`) on synthetic TLAS/BLAS inputs to pinpoint the exact `AhsPayload` semantic mismatch.
