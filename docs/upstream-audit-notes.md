# Upstream Audit & Porting Log (`larp-amd` + `ReVIctory` -> `Valhalla-xmem`)

## 1. Ported & Verified in This Batch

### From `larp-amd`
- **AMD RDNA Wave64 compute shader fallback (`750aabb`)** — `crates/victory-shader/src/emit/mod.rs`, `lower.rs`: retries wave64 compute shaders failing `needs_every_lane` with `without_early_outs` / `without_skips` on 64-lane hosts and falls back to `with_forced_wave32` if 64-lane translation still fails (fixes dropped compute dispatches on AMD RDNA).
- **Water surface mosaic tiles fix (`9a42871`)** — `crates/victory-shader/src/emit/lower.rs`: ported Darner `first_thread_init` so thread (0,0) always initializes constant LDS setup writes even when its pixel left early (our `ir.rs` already had `walks_with_empty_exec`).
- **Rebound descriptor-heap stride buffer UAF fix (`22dd01b`)** — `crates/victory-gpu/src/draw.rs`: `list.keep(buffer)` now runs before the `first_use(ONCE)` early return in `State::heap_buffers`.
- **Never budget-drop one-time LUT / decoration pipelines (`fea84bb`)** — `crates/victory-gpu/src/draw.rs`, `pipeline/make.rs`: expanded `BAKE_PIXEL_SHADERS` from 4 → 12 (`PS_DecorationBlend_*` + 6 one-time env BRDF / area light / hair phase LUT integration shaders), prioritized them in `Pending::screen`, and added `dropped_once` so any pipeline dropped once waits in full on its next use (fixes black skin & crushed interiors).
- **Audio DSP convolution switches (`e49298a`)** — `crates/victory-hle/src/modules/dsp.rs`: added `VICTORY_DSP_CONVOLVE=0` (mutes DSP pass-through/reverb) and `VICTORY_DSP_GAIN` (0..=4 multiplier) against crackling TVs and phone calls.

### From `ReVIctory`
- **AVX2 BCPack + Fast Packed BC7 decoder (`89a8e2b`, `09478ad`)** — `crates/victory-formats/src/bcpack.rs`, `bcpack/{avx2.rs,bc7_fast.rs,reference.rs}`: steps all 16 rANS lanes per round with AVX2 and decodes 64 blocks at a time (2.5×–3.8× texture decompression throughput), plus opt-in `VICTORY_BCPACK_FAST_BC7=1` BMI2 packed BC7 decoder. Preserves `VICTORY_BC7_DICTIONARY` fix and passes all 53 bit-exact reference tests.
- **Console-only instruction multi-thread fault race fix (`35c87fc`)** — `crates/victory-loader/src/console_insn.rs`: `replaced_already(code)` prevents `0xc000001d` crashes (~4% of starts) when two threads fault simultaneously on the same unpatched console instruction.
- **Water flow map copy-back default (`001123e`)** — `crates/victory-gpu/src/texback.rs`: added `64x64f50` (`R8G8_UNORM`) to `DEFAULT` so rivers and pools no longer push the player/boats in one fixed direction.
- **Sampler-in-view-heap crash fix (`c8e29fa`)** — `crates/victory-gpu/src/descriptor/host.rs`: guards all 4 view-making paths with `sampler_in_views()` so `CreateSampler` never writes into a CBV/SRV/UAV view heap slot (fixes AMD driver crash).

### Round 2 — Ported & Verified
- **Zero-copy `R32_UINT ↔ R9G9B9E5_SHAREDEXP` relaxed format casting (`ReVIctory be69a40`)** — `crates/victory-gpu/src/resource.rs`, `descriptor/host.rs`, `draw.rs`, `external.rs`: gated behind opt-in `VICTORY_DIRECT_ALIAS=1` (checks `D3D12_FEATURE_D3D12_OPTIONS12::RelaxedFormatCastingSupported` + `ID3D12Device10::CreateCommittedResource3` with automatic fallback).
- **Real AVX2+FMA partitioned FFT audio DSP convolution (`ReVIctory 3e5cb1d`)** — `crates/victory-hle/src/modules/dsp.rs`, `dsp/convolve.rs`: replaces passthrough stub with real spatial/reverb convolution on async DSP worker threads (`VICTORY_DSP_CONVOLUTION=auto|samples|dry|0`, `VICTORY_DSP_ASYNC`, `VICTORY_DSP_THREADS`, `VICTORY_DSP_IR_S`).
- **`HostHeap::flip()` lock-free `quick_is` cache restore (`ReVIctory 3e5cb1d`)** — `crates/victory-gpu/src/descriptor/host.rs`: restores `self.quick_is(f.index, f.key)` after uploaded texture flips so subsequent frames hit the lock-free fast path instead of `Made::lock`.

### Round 3 — Ported & Verified
- **121 upstream `VIctory-xmem` commits merged (`5b755f1`)** + `VICTORY_DIRECT_ALIAS=1` enabled by default in `vice-xmem/play.sh` (verified `relaxed_format_casting=true` on RADV/vkd3d-proton).
- **Pixel Output & Image Store NaN Scrubbing (`ReVIctory 42a334d`)** — `crates/victory-shader/src/emit/scrub.rs`, `lower.rs`, `mod.rs`, `crates/victory-gpu/src/shader_cache.rs`: opt-in `VICTORY_NAN_SCRUB=1|2` (`VICTORY_NAN_SCRUB_INF`, `VICTORY_NAN_SCRUB_STORE_INF`, `VICTORY_NAN_EXACT`).
- **Title Hang Watchdog Disarm (`ReVIctory e5653a4`)** — `crates/victory-loader/src/watchdog.rs`, `lib.rs`, `apps/victory/src/run.rs`: opt-in `VICTORY_NO_WATCHDOG=1` (byte-checked sites for build `b99f876b74d4a77f`).
- **Eager Buffer-View Table Writes (`ReVIctory d772bee`, UM-native)** — `crates/victory-gpu/src/descriptor/host.rs`, `draw.rs`: opt-in `VICTORY_TABLE_WRITES=1` mirrors buffer views immediately when written into a descriptor-table slot already read by a draw of the current frame (eliminates whole-frame blinking props/foliage under `VICTORY_THIN`).

### Round 4 — Ported & Verified (`684c753`)
- **Promoted Round 3 switches to default** in `vice-xmem/play.sh`: `VICTORY_TABLE_WRITES=1`, `VICTORY_NO_WATCHDOG=1`.
- **Surgical Native Recompilation (`ReVIctory victory-recomp`)** — `crates/victory-recomp` (78 clean-room native x86-64 / AVX2 / AVX-512 replacements for hot title CPU functions across `alloc`, `core_rt`, `jobs`, `lod`, `lookup`, `mem`, `render`, `ring`, `spatial`, `stream_gc`, `sync`, `tables`), prologue-verified and gated behind `VICTORY_RECOMP=1` (promoted to default in Round 5 after user verification).

### Round 5 — Ported & Verified
- **Promoted `VICTORY_RECOMP=1` to default** in `vice-xmem/play.sh`.
- **Terrain VT Integer/UAV Image Ops (`ReVIctory 0b64e1e`)** — `crates/victory-shader/src/emit/{shader.rs,mod.rs,lower.rs}`, `crates/victory-gpu/src/descriptor/host.rs`: adds `VIEW_UAV` (`1 << 28`, avoiding `VIEW_RAW_HALF` at bit 29) and texture `format_integer_kind` so heap-indexed integer textures (`R16_UINT`/`R32_UINT` terrain VT page tables) use integer `textureLoad.i32`/`textureStore.i32` ops and heap-indexed UAV textures annotate as `RWTexture*` (`TRANSLATOR_VERSION = 32`).
- **DPP/SDWA Float Cache Corruption Guard (`ReVIctory a5645a2`)** — `crates/victory-shader/src/emit/lower.rs`: guards `self.floats.insert` on `v.sdwa.is_none() && v.dpp.is_none()`.
- **Console Sample Masks (`ReVIctory 2239170`, `OMSetSampleMaskX`)** — `crates/victory-shader/src/emit/{shader.rs,mod.rs,lower.rs}`, `crates/victory-gpu/src/{shader_cache.rs,pipeline.rs,pipeline/host.rs,pipeline/make.rs,list.rs,list/thin.rs,draw.rs}`: honors 2x2 quad coverage masks (`USER_PIXEL_MASK = 0x10B`) with guarded masked pipeline twins (`VICTORY_SAMPLE_MASK=0` kill switch).
- **Dynamic Descriptor Exhaustion Retry (`ReVIctory 6e4a980`, `take_dynamic`)** — `crates/victory-gpu/src/draw.rs`: retries dynamic descriptor slot allocation after `host::settle_for_fence()` on exhaustion.
- **Boat Mission Infinite-Spin Crash Fix (`larp-amd cf2ef8f`)** — `apps/victory/src/view_finish_fix.rs`, `main.rs`, `run.rs`: prologue-verified detour on `frameheap_view_finish_fill_items` (`0x3_1890`) filters entries absent from the frame's instance map after Chapter 1 binoculars (`VICTORY_VIEW_FINISH_FIX=0` kill switch).
- **Frame Generation HUDLess Capture (`larp-amd 0739949`, `334be94`)** — `crates/victory-gpu/src/hudless.rs`, `host.rs`, `framegen.rs`, `draw.rs`, `lib.rs`: copies presented frame before interface composite draw and feeds `Configure.hudless` for ghost-free HUD under FSR FG / MLFG (`VICTORY_FG_HUDLESS=0` kill switch).
- **Phone Call Audio Fix (`larp-amd 1250552`)** — `crates/victory-hle/src/modules/apu.rs`: adds `DECODE_CONVERT_OPUS` (2), `CONVERT_PCM` (3), and pitch-ramping `Converter` while preserving async APU workers and upstream `#362` XMA VLC speedup.

---

## 2. Remaining Candidates Queued for Future Rounds

1. **SM 6.2 Native FP16 codegen + chains (`ReVIctory 985f2af` + `a5645a2`)** — requires base SM 6.2 `native_fp16` (`f16_vals`) lowering first.
2. **Experimental `VICTORY_HW_BVH_PAYLOAD=1` visual parity** — see `docs/hw-bvh-payload-notes.md` (unlocks remaining 5 GI RT loops on RX 9060 XT hardware RT cores).
3. **Completed in Round 6 (`3113719` + `8cec51a`) & Pillar 4 (`635b9a2`):**
   - `VICTORY_PIPE_SUBMIT=1` (non-blocking cross-queue map scheduling: `map_drain_ms` `32–36 ms → 0.0–1.1 ms`, promoted to default).
   - `VICTORY_THIN_SPLIT=1` (`ReVIctory 0a29302`, parallel thin-list splitting across up to 4 parts: 100% state-check parity, promoted to default).

---

## 3. Already Present in `Valhalla-xmem` or N/A (Skipped)
- GFX10.3 XOR swizzle addressing (`victory-formats/src/texture.rs` already has `xor_addresses_follow_addrlib`).
- Empty-EXEC loop guard in `without_skips` (`victory-shader/src/ir.rs` already has `walks_with_empty_exec`).
- `VICTORY_BC7_DICTIONARY`, `VICTORY_LDS_BOUNDS`, `VICTORY_HDR_CLAMP`, `VICTORY_PARTLY_CLAMP`, `BVH_FENCES`, `PORTABLE_VIEWS = 1_000_000`, DualSense HID/haptics, async APU/DSP workers, indirect unfilled record clamping, ultrawide/pillarbox, AMD glass fix.
- Split-memory Windows-only paths (`VICTORY_INPLACE_COPIED`, `VICTORY_FINALS`, `barriers.rs`, `hostmem.rs`/`pager.rs`, NVAPI/MFGUnlocker) — superseded by Linux unified memory (`um.rs`) and native DXR 1.1 (`hw_bvh.rs`).
