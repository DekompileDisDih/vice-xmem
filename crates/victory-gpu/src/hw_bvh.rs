//! Stage 2 of Hardware Ray Tracing (`VICTORY_HW_BVH=1`): GPU transcoder from
//! the console GPU's BVH4 acceleration structures to native D3D12 DXR 1.1
//! hardware BLAS & TLAS.
//!
//! Static world geometry ships as packed ("dehydrated") Xbox BVH4 blobs that
//! `XboxBvhBuilder.dll` unpacks into 64-byte nodes in `ArenaPool 0`; dynamic
//! meshes are built into the same 64-byte node format every frame. Rather than
//! hooking CPU geometry uploads, this module extracts triangles directly on the
//! GPU from the console's BVH4 triangle nodes (`victory_shader::bvh`) and builds
//! cached native DXR 1.1 BLASes (`PREFER_FAST_TRACE`) + a per-frame native TLAS
//! (`PREFER_FAST_BUILD`).
//!
//! Each BLAS also gets a `prim_remap` buffer mapping `native_prim_idx` back to
//! the exact Xbox node pointer `((node_byte_offset >> 3) | k)` so post-hit
//! shading in lifted shaders stays bit-exact.

#![allow(dead_code)] // Stage 2 infrastructure; live draw-path binding arrives in Stage 4.

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

use std::sync::Mutex;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::Host;

/// Build native D3D12 DXR 1.1 hardware BLAS/TLAS from the console GPU's BVH4
/// structures (`VICTORY_HW_BVH=1`, off by default) so lifted RT trace shaders
/// execute on hardware RT cores via `RayQuery::TraceRayInline`.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH").is_some_and(|v| v == "1"))
}

/// Split each direct-path BLAS into opaque (`D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE`)
/// and non-opaque (`D3D12_RAYTRACING_GEOMETRY_FLAG_NONE`) geometries using bit 0
/// of the Xbox triangle node's `geometryIndexAndFlags` dword (`+48`), and preserve
/// Xbox TLAS `InstanceFlags`/`InstanceMask` (`VICTORY_HW_BVH_OPAQUE_SPLIT=1`, off
/// by default; pairs with `VICTORY_HW_BVH_ALPHA=1` so opaque geometry skips
/// `RayQuery::Proceed()` alpha-test callbacks on hardware RT cores).
pub(crate) fn opaque_split() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_OPAQUE_SPLIT").is_some_and(|v| v == "1"))
}

/// Walk each Xbox BVH4 TLAS's internal box tree on the GPU to filter out
/// instances hidden by inverted parent boxes (`min > max`) or detached from
/// the box tree (`VICTORY_HW_BVH_FILTER_BOXES=1`, off by default).
pub(crate) fn filter_boxes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_FILTER_BOXES").is_some_and(|v| v == "1"))
}

/// Compact native DXR 1.1 BLASes asynchronously via
/// `EmitRaytracingAccelerationStructurePostbuildInfo(COMPACTED_SIZE)` +
/// `CopyRaytracingAccelerationStructure(COMPACT)` (`VICTORY_HW_BVH_COMPACT=1`,
/// off by default). Shrinks static/mixed BLAS VRAM ~45-60% and reclaims old
/// uncompacted slab slices safely after all live TLASes advance.
pub(crate) fn compact_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_COMPACT").is_some_and(|v| v == "1"))
}

/// Track compute-written BLAS addresses in `memory.rs` (`use_ != Use::Reads`)
/// and rebuild dirty dynamic/skinned BLASes each frame with `PREFER_FAST_BUILD`
/// (`VICTORY_HW_BVH_DYNAMIC=1`, off by default) so animated characters and
/// vehicles stay in sync with their Xbox BVH4 nodes and `prim_remap`.
pub(crate) fn dynamic_blases() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_DYNAMIC").is_some_and(|v| v == "1"))
}

/// Enable safe epoch-tracked BLAS slab free-list reclamation + LRU eviction
/// when `VICTORY_HW_BVH_VRAM_MB` is reached (`VICTORY_HW_BVH_RECLAIM=1`, off
/// by default; automatically enabled by `VICTORY_HW_BVH_COMPACT=1`). Prevents
/// slab leaks across map streaming and eliminates BLAS cache starvation.
pub(crate) fn reclaim_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        compact_on() || std::env::var_os("VICTORY_HW_BVH_RECLAIM").is_some_and(|v| v == "1")
    })
}

/// Per-BLAS opacity classification used by `build_blas_direct` so all-opaque
/// and all-non-opaque BLASes use a compact single-geometry (`NumDescs = 1`)
/// build instead of inflating VRAM ~1.7x with a 2-geometry split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlasOpacity {
    /// Every valid triangle node is opaque -> single `OPAQUE` geometry.
    AllOpaque,
    /// Every valid triangle node is non-opaque -> single `NONE` geometry.
    AllNonOpaque,
    /// Contains both opaque and non-opaque nodes -> 2-geometry split.
    Mixed,
}

/// Scans an Xbox BVH4 BLAS's triangle nodes in unified memory once at build
/// time, matching `BVH4_EXTRACT_TRIANGLES`'s exact per-node opacity predicate.
fn classify_blas_opacity(blas_nodes_addr: u64, node_count: u32) -> BlasOpacity {
    if !victory_shader::emit::hw_bvh_alpha() {
        return BlasOpacity::AllOpaque;
    }
    if !opaque_split() {
        return BlasOpacity::AllNonOpaque;
    }
    let mut buf = [0u8; 4096];
    let mut saw_opaque = false;
    let mut saw_non_opaque = false;
    let mut done = 0u32;
    while done < node_count {
        let chunk = (node_count - done).min(64);
        let bytes = (chunk as usize) * 64;
        let src = (blas_nodes_addr + u64::from(done) * 64) as *const u8;
        crate::host::copy_mapped(buf.as_mut_ptr(), src, bytes, false);
        for i in 0..(chunk as usize) {
            let node = &buf[i * 64..(i + 1) * 64];
            let id_word = u32::from_le_bytes(node[60..64].try_into().unwrap());
            let mut has_any = false;
            for k in 0..4u32 {
                let id_k = (id_word >> (8 * k)) & 0xFF;
                let bi = id_k & 3;
                let bj = (id_k >> 2) & 3;
                if bi < 3 && bj < 3 && bi != bj {
                    has_any = true;
                    break;
                }
            }
            if !has_any {
                continue;
            }
            let id2 = (id_word >> 16) & 0xFF;
            let id3 = (id_word >> 24) & 0xFF;
            let has_v4 = ((id2 & 3) < 3 && ((id2 >> 2) & 3) < 3 && (id2 & 3) != ((id2 >> 2) & 3))
                || ((id3 & 3) < 3 && ((id3 >> 2) & 3) < 3 && (id3 & 3) != ((id3 >> 2) & 3));
            let v4_x = u32::from_le_bytes(node[48..52].try_into().unwrap());
            if !has_v4 && (v4_x & 1) != 0 {
                saw_opaque = true;
            } else {
                saw_non_opaque = true;
            }
            if saw_opaque && saw_non_opaque {
                return BlasOpacity::Mixed;
            }
        }
        done += chunk;
    }
    if saw_non_opaque && !saw_opaque {
        BlasOpacity::AllNonOpaque
    } else {
        BlasOpacity::AllOpaque
    }
}

/// Xbox BVH4 header size in bytes (16 dwords).
pub(crate) const BVH4_HEADER_BYTES: u64 = 64;
/// Xbox BVH4 triangle / 16-bit box node size in bytes.
pub(crate) const BVH4_NODE_BYTES: u64 = 64;
/// Xbox BVH4 TLAS instance node size in bytes (32 dwords).
pub(crate) const BVH4_INSTANCE_BYTES: u64 = 128;
/// Xbox BVH4 header version (low 16 bits of dword 0).
pub(crate) const BVH4_VERSION: u32 = 6;
/// Xbox BVH4 header mark (high 16 bits of dword 0): bottom-level structure.
pub(crate) const BVH4_MARK_BLAS: u32 = 0x8000;
/// Xbox BVH4 header mark: still packed ("dehydrated").
pub(crate) const BVH4_MARK_PACKED: u32 = 0x0100;
/// Xbox BVH4 header mark: rehydrated.
pub(crate) const BVH4_MARK_REHYDRATED: u32 = 0x0002;

/// Extracts up to 4 triangles per 64-byte Xbox BVH4 triangle node into packed
/// `float3` vertices (`out_verts`) in exact `(V_first, V_i, V_j)` order so
/// DXR 1.1 `CommittedTriangleBarycentrics` matches Xbox `image_bvh64_intersect_ray`
/// `(I, J)` bit-for-bit, and writes the Xbox node pointer `(byte_off >> 3) | k`
/// into `out_remap`. Inactive triangle slots get `v0.x = NaN` (`0x7fc00000`),
/// which D3D12 DXR ignores as inactive primitives.
const BVH4_EXTRACT_TRIANGLES: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Params : register(b0) {
    uint src_byte_offset;
    uint node_count;
    uint node_base_offset;
    uint split_opaque_stride;
};
ByteAddressBuffer bvh_src : register(t0);
RWByteAddressBuffer out_verts : register(u0);
RWByteAddressBuffer out_remap : register(u1);

static const uint TRI_VERTS[4][3] = {
    { 0, 1, 2 },
    { 1, 3, 2 },
    { 2, 3, 4 },
    { 2, 4, 0 }
};

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= node_count) return;

    uint base = src_byte_offset + tid * 64u;
    uint id_word = bvh_src.Load(base + 60u);

    uint3 v[5];
    v[0] = bvh_src.Load3(base + 0u);
    v[1] = bvh_src.Load3(base + 12u);
    v[2] = bvh_src.Load3(base + 24u);
    v[3] = bvh_src.Load3(base + 36u);
    v[4] = bvh_src.Load3(base + 48u);

    bool node_opaque = false;
    if (split_opaque_stride != 0u) {
        uint id2 = (id_word >> 16u) & 0xFFu;
        uint id3 = (id_word >> 24u) & 0xFFu;
        bool has_v4 = ((id2 & 3u) < 3u && ((id2 >> 2u) & 3u) < 3u && (id2 & 3u) != ((id2 >> 2u) & 3u))
                   || ((id3 & 3u) < 3u && ((id3 >> 2u) & 3u) < 3u && (id3 & 3u) != ((id3 >> 2u) & 3u));
        node_opaque = !has_v4 && ((v[4].x & 1u) != 0u);
    }

    uint node_ptr_base = (node_base_offset + tid * 64u) >> 3;

    [unroll]
    for (uint k = 0u; k < 4u; ++k) {
        uint prim = tid * 4u + k;
        uint out_v = prim * 36u;
        uint id_k = (id_word >> (8u * k)) & 0xFFu;
        uint bi = id_k & 3u;
        uint bj = (id_k >> 2u) & 3u;
        if (bi < 3u && bj < 3u && bi != bj) {
            // Emit vertices in exact Xbox node order so DXR hardware triangle
            // winding (and hardware `CULL_BACK_FACING_TRIANGLES` / `FrontFace`)
            // matches Xbox `bvh::triangle` on every triangle (never flipping
            // odd-permutation triangles!). Encode `(bi, bj)` in bits `[31:28]`
            // of `out_remap` so `rt_lift.rs` permutes `(1-u-v, u, v)` into
            // exact Xbox `(I, J)` barycentrics.
            uint3 p0 = v[TRI_VERTS[k][0]];
            uint3 p1 = v[TRI_VERTS[k][1]];
            uint3 p2 = v[TRI_VERTS[k][2]];
            if (split_opaque_stride == 0u) {
                out_verts.Store3(out_v + 0u, p0);
                out_verts.Store3(out_v + 12u, p1);
                out_verts.Store3(out_v + 24u, p2);
            } else if (node_opaque) {
                out_verts.Store3(out_v + 0u, p0);
                out_verts.Store3(out_v + 12u, p1);
                out_verts.Store3(out_v + 24u, p2);
                uint out_no = split_opaque_stride + out_v;
                out_verts.Store3(out_no + 0u, uint3(0x7fc00000u, 0u, 0u));
                out_verts.Store3(out_no + 12u, uint3(0u, 0u, 0u));
                out_verts.Store3(out_no + 24u, uint3(0u, 0u, 0u));
            } else {
                out_verts.Store3(out_v + 0u, uint3(0x7fc00000u, 0u, 0u));
                out_verts.Store3(out_v + 12u, uint3(0u, 0u, 0u));
                out_verts.Store3(out_v + 24u, uint3(0u, 0u, 0u));
                uint out_no = split_opaque_stride + out_v;
                out_verts.Store3(out_no + 0u, p0);
                out_verts.Store3(out_no + 12u, p1);
                out_verts.Store3(out_no + 24u, p2);
            }
            uint bary_bits = (bi << 28u) | (bj << 30u);
            out_remap.Store(prim * 4u, (node_ptr_base | k) | bary_bits);
        } else {
            out_verts.Store3(out_v + 0u, uint3(0x7fc00000u, 0u, 0u));
            out_verts.Store3(out_v + 12u, uint3(0u, 0u, 0u));
            out_verts.Store3(out_v + 24u, uint3(0u, 0u, 0u));
            if (split_opaque_stride != 0u) {
                uint out_no = split_opaque_stride + out_v;
                out_verts.Store3(out_no + 0u, uint3(0x7fc00000u, 0u, 0u));
                out_verts.Store3(out_no + 12u, uint3(0u, 0u, 0u));
                out_verts.Store3(out_no + 24u, uint3(0u, 0u, 0u));
            }
            out_remap.Store(prim * 4u, 0xFFFFFFFFu);
        }
    }
}
"#;

/// Paged variant of [`BVH4_EXTRACT_TRIANGLES`] that resolves each 64-byte
/// triangle node's 40-bit title address through `memory.rs`'s 64 KiB page
/// directory (`t0`) into `ArenaPool 0` (`u2`, kept in `UNORDERED_ACCESS` by
/// `memory.rs`). Safely handles multi-page BLASes scattered across
/// non-contiguous 64 KiB pages.
const BVH4_EXTRACT_TRIANGLES_PAGED: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1), UAV(u2)"
cbuffer Params : register(b0) {
    uint addr_lo;
    uint addr_hi;
    uint node_count;
    uint node_base_offset;
    uint target_slot;
    uint _pad;
};
ByteAddressBuffer directory : register(t0);
RWByteAddressBuffer out_verts : register(u0);
RWByteAddressBuffer out_remap : register(u1);
RWByteAddressBuffer arena_pool : register(u2);

static const uint TRI_VERTS[4][3] = {
    { 0, 1, 2 },
    { 1, 3, 2 },
    { 2, 3, 4 },
    { 2, 4, 0 }
};

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= node_count) return;

    uint off = tid * 64u;
    uint lo = addr_lo + off;
    uint hi = addr_hi + (lo < addr_lo ? 1u : 0u);
    uint page = (lo >> 16) | (hi << 16);
    uint2 dir = directory.Load2(page * 8u);
    uint slot_plus_1 = dir.x & 0x7FFFFFFFu;

    if (slot_plus_1 == 0u || (slot_plus_1 - 1u) != target_slot) {
        [unroll]
        for (uint k = 0u; k < 4u; ++k) {
            uint prim = tid * 4u + k;
            uint out_v = prim * 36u;
            out_verts.Store3(out_v + 0u, uint3(0x7fc00000u, 0u, 0u));
            out_verts.Store3(out_v + 12u, uint3(0u, 0u, 0u));
            out_verts.Store3(out_v + 24u, uint3(0u, 0u, 0u));
            out_remap.Store(prim * 4u, 0xFFFFFFFFu);
        }
        return;
    }

    uint base = dir.y + (lo & 0xFFFFu);
    uint id_word = arena_pool.Load(base + 60u);

    uint3 v[5];
    v[0] = arena_pool.Load3(base + 0u);
    v[1] = arena_pool.Load3(base + 12u);
    v[2] = arena_pool.Load3(base + 24u);
    v[3] = arena_pool.Load3(base + 36u);
    v[4] = arena_pool.Load3(base + 48u);

    uint node_ptr_base = (node_base_offset + off) >> 3;

    [unroll]
    for (uint k = 0u; k < 4u; ++k) {
        uint prim = tid * 4u + k;
        uint out_v = prim * 36u;
        uint id_k = (id_word >> (8u * k)) & 0xFFu;
        uint bi = id_k & 3u;
        uint bj = (id_k >> 2u) & 3u;
        if (bi < 3u && bj < 3u && bi != bj) {
            uint3 p0 = v[TRI_VERTS[k][0]];
            uint3 p1 = v[TRI_VERTS[k][1]];
            uint3 p2 = v[TRI_VERTS[k][2]];
            out_verts.Store3(out_v + 0u, p0);
            out_verts.Store3(out_v + 12u, p1);
            out_verts.Store3(out_v + 24u, p2);
            uint bary_bits = (bi << 28u) | (bj << 30u);
            out_remap.Store(prim * 4u, (node_ptr_base | k) | bary_bits);
        } else {
            out_verts.Store3(out_v + 0u, uint3(0x7fc00000u, 0u, 0u));
            out_verts.Store3(out_v + 12u, uint3(0u, 0u, 0u));
            out_verts.Store3(out_v + 24u, uint3(0u, 0u, 0u));
            out_remap.Store(prim * 4u, 0xFFFFFFFFu);
        }
    }
}
"#;

/// Reads unpacked 64-byte Xbox BVH4 headers from `ArenaPool 0` (`u1`, kept in
/// `UNORDERED_ACCESS`) through `memory.rs`'s 64 KiB page `directory` (`t1`)
/// for a batch of 40-bit title addresses (`t0`), writing packed 64-byte headers
/// to `u0` for async 1-frame-delayed readback.
const BVH4_READ_HEADERS: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Params : register(b0) {
    uint count;
    uint target_slot;
};
ByteAddressBuffer addrs : register(t0);
ByteAddressBuffer directory : register(t1);
RWByteAddressBuffer out_hdrs : register(u0);
RWByteAddressBuffer arena_pool : register(u1);

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= count) return;
    uint2 a = addrs.Load2(tid * 8u);
    uint page = (a.x >> 16) | (a.y << 16);
    uint2 dir = directory.Load2(page * 8u);
    uint slot_plus_1 = dir.x & 0x7FFFFFFFu;
    uint dst = tid * 64u;
    if (slot_plus_1 == 0u || (slot_plus_1 - 1u) != target_slot) {
        out_hdrs.Store4(dst + 0u,  uint4(0u, 0u, 0u, 0u));
        out_hdrs.Store4(dst + 16u, uint4(0u, 0u, 0u, 0u));
        out_hdrs.Store4(dst + 32u, uint4(0u, 0u, 0u, 0u));
        out_hdrs.Store4(dst + 48u, uint4(0u, 0u, 0u, 0u));
        return;
    }
    uint src = dir.y + (a.x & 0xFFFFu);
    out_hdrs.Store4(dst + 0u,  arena_pool.Load4(src + 0u));
    out_hdrs.Store4(dst + 16u, arena_pool.Load4(src + 16u));
    out_hdrs.Store4(dst + 32u, arena_pool.Load4(src + 32u));
    out_hdrs.Store4(dst + 48u, arena_pool.Load4(src + 48u));
}
"#;

/// Paged GPU TLAS instance extractor: reads 128-byte Xbox TLAS instance nodes
/// from `ArenaPool 0` (`u1`) via `directory` (`t0`), resolves each instance's
/// `blas_addr_256` against the open-addressed GPU BLAS VA hash table (`t1`),
/// and writes 64-byte native `D3D12_RAYTRACING_INSTANCE_DESC` records (`u0`).
const TLAS_EXTRACT_INSTANCES_PAGED: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Params : register(b0) {
    uint addr_lo;
    uint addr_hi;
    uint inst_count;
    uint target_slot;
    uint table_mask;
    uint _pad;
};
ByteAddressBuffer directory : register(t0);
ByteAddressBuffer blas_table : register(t1);
RWByteAddressBuffer out_descs : register(u0);
RWByteAddressBuffer arena_pool : register(u1);

uint2 lookup_blas_va(uint key_256) {
    if (key_256 == 0u) return uint2(0u, 0u);
    uint h = (key_256 * 2654435761u) & table_mask;
    [loop]
    for (uint probe = 0u; probe < 16u; ++probe) {
        uint slot = (h + probe) & table_mask;
        uint4 entry = blas_table.Load4(slot * 16u);
        if (entry.x == key_256) return entry.zw;
        if (entry.x == 0u) break;
    }
    return uint2(0u, 0u);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= inst_count) return;

    uint off = tid * 128u;
    uint lo = addr_lo + off;
    uint hi = addr_hi + (lo < addr_lo ? 1u : 0u);
    uint page = (lo >> 16) | (hi << 16);
    uint2 dir = directory.Load2(page * 8u);
    uint slot_plus_1 = dir.x & 0x7FFFFFFFu;
    uint dst = tid * 64u;

    if (slot_plus_1 == 0u || (slot_plus_1 - 1u) != target_slot) {
        out_descs.Store4(dst + 0u,  uint4(0u, 0u, 0u, 0u));
        out_descs.Store4(dst + 16u, uint4(0u, 0u, 0u, 0u));
        out_descs.Store4(dst + 32u, uint4(0u, 0u, 0u, 0u));
        out_descs.Store4(dst + 48u, uint4(0u, 0u, 0u, 0u));
        return;
    }

    uint src = dir.y + (lo & 0xFFFFu);
    // In a 128-byte Xbox Scarlett BVH4 instance node (verified from compiled
    // DXR traversal `b108..b110`): bytes 0..48 hold the forward Object-to-World
    // 3x4 matrix expected by D3D12_RAYTRACING_INSTANCE_DESC, while bytes 64..112
    // hold the inverse World-to-Object transform `(inv_t[3], inv_M[3][3])`.
    out_descs.Store4(dst + 0u,  arena_pool.Load4(src + 0u));
    out_descs.Store4(dst + 16u, arena_pool.Load4(src + 16u));
    out_descs.Store4(dst + 32u, arena_pool.Load4(src + 32u));
    uint id_mask = (arena_pool.Load(src + 48u) & 0x00FFFFFFu) | 0xFF000000u;
    uint contrib_flags = arena_pool.Load(src + 52u) & 0x00FFFFFFu;
    uint blas_addr_256 = arena_pool.Load(src + 60u);
    uint2 blas_va = lookup_blas_va(blas_addr_256);
    out_descs.Store4(dst + 48u, uint4(id_mask, contrib_flags, blas_va.x, blas_va.y));
}
"#;

/// Converts 128-byte Xbox TLAS instance nodes (`t0`) + pre-resolved native HW
/// BLAS GPU virtual addresses (`t1`, `uint2` per instance) into 64-byte native
/// `D3D12_RAYTRACING_INSTANCE_DESC` records (`u0`).
const TLAS_EXTRACT_INSTANCES: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0)"
cbuffer Params : register(b0) {
    uint src_byte_offset;
    uint inst_count;
    uint _pad0;
    uint _pad1;
};
ByteAddressBuffer tlas_src : register(t0);
ByteAddressBuffer blas_vas : register(t1);
RWByteAddressBuffer out_descs : register(u0);

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= inst_count) return;

    uint src = src_byte_offset + tid * 128u;
    uint dst = tid * 64u;

    // 3x4 row-major transform matrix (48 bytes).
    out_descs.Store4(dst + 0u,  tlas_src.Load4(src + 0u));
    out_descs.Store4(dst + 16u, tlas_src.Load4(src + 16u));
    out_descs.Store4(dst + 32u, tlas_src.Load4(src + 32u));

    // InstanceID(24)|Mask(8), Contrib(24)|Flags(8), 64-bit HW BLAS GPU VA.
    uint id_mask = tlas_src.Load(src + 48u);
    uint contrib_flags = tlas_src.Load(src + 52u);
    uint2 blas_va = blas_vas.Load2(tid * 8u);
    out_descs.Store4(dst + 48u, uint4(id_mask, contrib_flags, blas_va.x, blas_va.y));
}
"#;

/// Direct (non-paged) unified-memory variant of [`TLAS_EXTRACT_INSTANCES_PAGED`]
/// for `VICTORY_BVH_IN_PLACE=1` (`um.rs`): reads 128-byte Xbox TLAS instance
/// nodes straight from `tlas_src` (`t0`, bound at `tlas_addr + elem_offset`),
/// copies the forward Object-to-World 3x4 matrix from bytes `64..112`, resolves
/// each instance's native HW BLAS VA via `blas_table` (`t1`), and atomically
/// appends any uncached `blas_addr_256` into `miss_out` (`u1`) so the CPU never
/// reads WC-VRAM TLAS instance nodes.
const TLAS_EXTRACT_INSTANCES_DIRECT: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1), UAV(u2)"
cbuffer Params : register(b0) {
    uint inst_count;
    uint table_mask;
    uint miss_cap;
    uint elem_offset;
    uint slot_bias;
    uint preserve_flags;
};
ByteAddressBuffer tlas_src : register(t0);
ByteAddressBuffer blas_table : register(t1);
RWByteAddressBuffer out_descs : register(u0);
RWByteAddressBuffer miss_out : register(u1);
RWByteAddressBuffer remap_out : register(u2);

uint3 lookup_blas(uint addr_256) {
    if (addr_256 == 0u) return uint3(0u, 0u, 0u);
    uint h = (addr_256 * 2654435761u) & table_mask;
    [loop]
    for (uint probe = 0u; probe < 16u; ++probe) {
        uint slot = (h + probe) & table_mask;
        uint4 entry = blas_table.Load4(slot * 16u);
        if (entry.x == addr_256) return uint3(entry.z, entry.w, entry.y);
        if (entry.x == 0u) return uint3(0u, 0u, 0u);
    }
    return uint3(0u, 0u, 0u);
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint tid = id.x;
    if (tid >= inst_count) return;

    uint src = tid * 128u;
    uint dst = tid * 64u;

    // Xbox Scarlett 128-byte instance node: bytes 0..48 hold the forward
    // Object-to-World 3x4 matrix; bytes 64..112 hold `(inv_t[3], inv_M[3][3])`.
    out_descs.Store4(dst + 0u,  tlas_src.Load4(src + 0u));
    out_descs.Store4(dst + 16u, tlas_src.Load4(src + 16u));
    out_descs.Store4(dst + 32u, tlas_src.Load4(src + 32u));
    uint raw_id_mask = tlas_src.Load(src + 48u);
    uint id_mask = (preserve_flags != 0u) ? raw_id_mask : ((raw_id_mask & 0x00FFFFFFu) | 0xFF000000u);
    uint raw_contrib_flags = tlas_src.Load(src + 52u);
    uint contrib_flags = (preserve_flags != 0u) ? (raw_contrib_flags & 0x0FFFFFFFu) : (raw_contrib_flags & 0x00FFFFFFu);
    uint blas_addr_256 = tlas_src.Load(src + 60u);
    uint3 blas_info = lookup_blas(blas_addr_256);
    uint2 blas_va = blas_info.xy;
    if (blas_addr_256 != 0u && blas_va.x == 0u && blas_va.y == 0u && miss_cap > 0u) {
        uint slot_idx;
        miss_out.InterlockedAdd(0u, 1u, slot_idx);
        if (slot_idx < miss_cap) {
            miss_out.Store(4u + slot_idx * 4u, blas_addr_256);
        }
    }
    out_descs.Store4(dst + 48u, uint4(id_mask, contrib_flags, blas_va.x, blas_va.y));
    uint xbox_inst_ptr = ((elem_offset + src) >> 3u) | 6u;
    uint prim_rel_off = (blas_info.z >= slot_bias) ? (blas_info.z - slot_bias) : 0u;
    remap_out.Store2(tid * 8u, uint2(xbox_inst_ptr, prim_rel_off));
}
"#;

/// Walks an Xbox BVH4 TLAS box tree from `hdr[48..52]` (`root_ptr`)
/// and zeroes `AccelerationStructure` (`blas_va`) in `out_descs` for any instance
/// whose parent box is inverted (`min > max`) or unreachable from the root.
const TLAS_FILTER_INVERTED_BOXES: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"
cbuffer Params : register(b0) {
    uint inst_count;
    uint elem_offset;
    uint _pad0;
    uint _pad1;
};
ByteAddressBuffer tlas_base : register(t0);
RWByteAddressBuffer out_descs : register(u0);

[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    if (inst_count == 0u) return;
    // `hdr[4..8]` is the last 64-byte node index (0-based inclusive).
    uint tlas_size = (tlas_base.Load(4u) + 1u) * 64u;
    uint root_ptr = tlas_base.Load(48u);
    if (tlas_size < 128u || root_ptr == 0u || root_ptr == 0xFFFFFFFFu) return;

    // Mark all instances unvisited via unused bit 31 of contrib_flags (+52).
    for (uint i = 0u; i < inst_count; ++i) {
        uint w = out_descs.Load(i * 64u + 52u);
        out_descs.Store(i * 64u + 52u, w | 0x80000000u);
    }

    uint stack[256];
    uint sp = 0u;
    uint rk = root_ptr & 7u;
    if (rk == 6u) {
        uint ioff = (root_ptr >> 3u) << 6u;
        if (ioff >= elem_offset) {
            uint idx = (ioff - elem_offset) >> 7u;
            if (idx < inst_count) {
                uint w = out_descs.Load(idx * 64u + 52u);
                out_descs.Store(idx * 64u + 52u, w & 0x7FFFFFFFu);
            }
        }
    } else if (rk == 5u || rk == 4u) {
        stack[sp++] = root_ptr;
    }

    uint steps = 0u;
    uint visited = 0u;
    while (sp > 0u && steps < 16384u) {
        ++steps;
        uint ptr = stack[--sp];
        uint kind = ptr & 7u;
        uint off = (ptr >> 3u) << 6u;
        uint node_bytes = (kind == 5u) ? 128u : 64u;
        if (off + node_bytes > tlas_size) continue;

        uint4 children = tlas_base.Load4(off);
        uint ch[4] = { children.x, children.y, children.z, children.w };

        [unroll]
        for (uint c = 0u; c < 4u; ++c) {
            uint cp = ch[c];
            if (cp == 0xFFFFFFFFu) continue;
            bool ok = false;
            if (kind == 5u) {
                uint bo = off + 16u + c * 24u;
                float3 mn = asfloat(tlas_base.Load3(bo));
                float3 mx = asfloat(tlas_base.Load3(bo + 12u));
                ok = (mn.x <= mx.x) && (mn.y <= mx.y) && (mn.z <= mx.z);
            } else if (kind == 4u) {
                uint bo = off + 16u + c * 12u;
                uint3 packed = tlas_base.Load3(bo);
                float mn_x = f16tof32(packed.x & 0xFFFFu);
                float mn_y = f16tof32(packed.x >> 16u);
                float mn_z = f16tof32(packed.y & 0xFFFFu);
                float mx_x = f16tof32(packed.y >> 16u);
                float mx_y = f16tof32(packed.z & 0xFFFFu);
                float mx_z = f16tof32(packed.z >> 16u);
                ok = (mn_x <= mx_x) && (mn_y <= mx_y) && (mn_z <= mx_z);
            }
            if (!ok) continue;

            uint ck = cp & 7u;
            if (ck == 6u) {
                uint ioff = (cp >> 3u) << 6u;
                if (ioff >= elem_offset) {
                    uint idx = (ioff - elem_offset) >> 7u;
                    if (idx < inst_count) {
                        uint w = out_descs.Load(idx * 64u + 52u);
                        out_descs.Store(idx * 64u + 52u, w & 0x7FFFFFFFu);
                        ++visited;
                    }
                }
            } else if ((ck == 5u || ck == 4u) && sp < 256u) {
                stack[sp++] = cp;
            }
        }
    }

    // Fail-open guard: only zero unvisited instances if the tree walk actually
    // visited at least one instance (prevents ever emptying a TLAS on unexpected format).
    for (uint j = 0u; j < inst_count; ++j) {
        uint w = out_descs.Load(j * 64u + 52u);
        if ((w & 0x80000000u) != 0u) {
            out_descs.Store(j * 64u + 52u, w & 0x7FFFFFFFu);
            if (visited > 0u) {
                out_descs.Store2(j * 64u + 56u, uint2(0u, 0u));
            }
        }
    }
}
"#;

struct ComputePass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn compile_pass(device: &ID3D12Device, hlsl: &str, label: &str) -> Option<ComputePass> {
    let code = match crate::host::compile(hlsl, windows::core::s!("main"), windows::core::s!("cs_5_1")) {
        Ok(c) => c,
        Err(e) => {
            #[cfg(test)]
            eprintln!("hw_bvh compile_pass({label}) compile failed: {e}");
            tracing::warn!(label, error = %e, "hw_bvh: HLSL compile failed");
            return None;
        }
    };
    // SAFETY: `code` is compiled with `[RootSignature(RS)]` embedded.
    let root: ID3D12RootSignature = match unsafe { device.CreateRootSignature(0, &code) } {
        Ok(r) => r,
        Err(e) => {
            #[cfg(test)]
            eprintln!("hw_bvh compile_pass({label}) CreateRootSignature failed: {e}");
            tracing::warn!(label, error = %e, "hw_bvh: CreateRootSignature failed");
            return None;
        }
    };
    // SAFETY: `root` and `code` stay alive through `CreateComputePipelineState`.
    let pso: ID3D12PipelineState = match unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        })
    } {
        Ok(p) => p,
        Err(e) => {
            #[cfg(test)]
            eprintln!("hw_bvh compile_pass({label}) CreateComputePipelineState failed: {e}");
            tracing::warn!(label, error = %e, "hw_bvh: CreateComputePipelineState failed");
            return None;
        }
    };
    crate::host::name(&pso, || label.into());
    Some(ComputePass { root, pso })
}

struct Passes {
    extract_tris: ComputePass,
    extract_tris_paged: ComputePass,
    extract_insts: ComputePass,
    extract_insts_paged: ComputePass,
    extract_insts_direct: ComputePass,
    filter_tlas_boxes: ComputePass,
    read_headers: ComputePass,
}

fn passes(device: &ID3D12Device) -> Option<&'static Passes> {
    static PASSES: OnceLock<Option<Passes>> = OnceLock::new();
    PASSES
        .get_or_init(|| {
            let extract_tris = compile_pass(device, BVH4_EXTRACT_TRIANGLES, "victory: hw_bvh extract triangles")?;
            let extract_tris_paged = compile_pass(
                device,
                BVH4_EXTRACT_TRIANGLES_PAGED,
                "victory: hw_bvh extract triangles paged",
            )?;
            let extract_insts = compile_pass(device, TLAS_EXTRACT_INSTANCES, "victory: hw_bvh extract instances")?;
            let extract_insts_paged = compile_pass(
                device,
                TLAS_EXTRACT_INSTANCES_PAGED,
                "victory: hw_bvh extract instances paged",
            )?;
            let extract_insts_direct = compile_pass(
                device,
                TLAS_EXTRACT_INSTANCES_DIRECT,
                "victory: hw_bvh extract instances direct",
            )?;
            let filter_tlas_boxes = compile_pass(
                device,
                TLAS_FILTER_INVERTED_BOXES,
                "victory: hw_bvh filter inverted boxes",
            )?;
            let read_headers = compile_pass(device, BVH4_READ_HEADERS, "victory: hw_bvh read headers")?;
            Some(Passes {
                extract_tris,
                extract_tris_paged,
                extract_insts,
                extract_insts_paged,
                extract_insts_direct,
                filter_tlas_boxes,
                read_headers,
            })
        })
        .as_ref()
}

/// Aligns `size` up to `align` (must be a power of two).
fn align_up(size: u64, align: u64) -> u64 {
    (size + align - 1) & !(align - 1)
}

/// Creates a `DEFAULT` heap buffer with `ALLOW_UNORDERED_ACCESS`.
fn make_default_uav_buffer(
    device: &ID3D12Device,
    size: u64,
    initial_state: D3D12_RESOURCE_STATES,
    label: &str,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: valid D3D12 descriptors and output pointer.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)
            .ok()?;
    }
    let res = res?;
    crate::host::name(&res, || label.into());
    Some(res)
}

fn uav_barrier(list: &ID3D12GraphicsCommandList4, resource: &ID3D12Resource) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: `resource` stays alive through `ResourceBarrier`.
                pResource: unsafe { std::mem::transmute_copy(resource) },
            }),
        },
    };
    // SAFETY: valid single-element barrier slice; `ManuallyDrop` ensures
    // `transmute_copy` does not double-Release `resource`.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

fn transition_barrier(
    list: &ID3D12GraphicsCommandList4,
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    if before == after {
        return;
    }
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: `resource` stays alive through `ResourceBarrier`.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    // SAFETY: valid single-element barrier slice; `ManuallyDrop` ensures
    // `transmute_copy` does not double-Release `resource`.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// A cached native DXR 1.1 bottom-level acceleration structure.
pub(crate) struct HwBlas {
    /// Native DXR BLAS buffer (`D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`).
    pub(crate) blas_buffer: ID3D12Resource,
    /// Native `prim_idx -> xbox_node_ptr` (`(byte_off >> 3) | k`) SRV buffer.
    pub(crate) prim_remap: ID3D12Resource,
    /// Byte offset of this BLAS's `prim_remap` slice inside `remap_pool` (`0` if not in pool).
    pub(crate) prim_remap_off: u32,
    /// GPU virtual address of `blas_buffer`.
    pub(crate) gpu_va: u64,
    /// Total triangle slots (`node_count * 4`, inactive slots are `NaN`).
    pub(crate) tri_count: u32,
    /// Generation/version tag for invalidation.
    pub(crate) generation: u64,
    /// Byte length of the source Xbox BLAS (for range invalidation).
    pub(crate) src_len: u64,
    /// Frame on which this BLAS was built (only published to `blas_tables` on
    /// `frame > born_frame` so out-of-order `VICTORY_THIN` lists never trace an
    /// unbuilt BLAS).
    pub(crate) born_frame: u64,
    /// Slab index inside `HwBvhManager::blas_slabs` (`usize::MAX` if standalone).
    pub(crate) slab_idx: usize,
    /// Byte offset inside `blas_slabs[slab_idx]`.
    pub(crate) slab_off: u64,
    /// Allocated byte size inside `blas_slabs[slab_idx]`.
    pub(crate) alloc_size: u64,
    /// Whether this BLAS has already been compacted via `COMPACT`.
    pub(crate) compacted: bool,
    /// Whether this BLAS currently lives in temporary uncompacted `temp_slabs`.
    pub(crate) is_temp: bool,
}

/// A native DXR 1.1 top-level acceleration structure for one frame.
pub(crate) struct HwTlas {
    /// Native DXR TLAS buffer (`D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`).
    pub(crate) tlas_buffer: ID3D12Resource,
    /// GPU virtual address of `tlas_buffer`.
    pub(crate) gpu_va: u64,
    /// Allocated byte capacity of `tlas_buffer`.
    pub(crate) capacity: u64,
    /// Number of instances in the last build.
    pub(crate) instance_count: u32,
    /// Slot index (`0..REMAP_TLAS_SLOTS`) in `remap_pool` for this TLAS's instance remap table.
    pub(crate) remap_slot: u32,
    /// GPU virtual address of this TLAS's `SLOT_HW_REMAP` table (`0` if not built).
    pub(crate) remap_va: u64,
    /// Frame when `tlas_buffer` was freshly allocated or grown (cannot use fast-path
    /// reuse on this same frame under parallel `VICTORY_THIN` translation).
    pub(crate) born_frame: u64,
    /// Last frame on which this TLAS was rebuilt (used to guarantee no live TLAS
    /// references a recycled BLAS slab slice).
    pub(crate) last_built_frame: u64,
}

const REMAP_TLAS_SLOTS: u32 = 8;
const REMAP_SLOT_BYTES: u32 = 512 << 10; // 65536 instances * 8 bytes
const REMAP_PRIM_START: u32 = REMAP_TLAS_SLOTS * REMAP_SLOT_BYTES; // 4 MiB
const REMAP_POOL_BYTES: u64 = 64 << 20; // 64 MiB (60 MiB prim remap = 15.7M triangles)

/// Reusable grow-only scratch buffer with tracked state.
struct ScratchBuf {
    res: ID3D12Resource,
    size: u64,
    state: D3D12_RESOURCE_STATES,
}

const HDR_BATCH: usize = 256;
const BLAS_TABLE_SLOTS: usize = 32768; // must be power of two

/// One frame slot of the 3-frame async GPU header-probe ring (`16 KiB` readback).
struct HdrSlot {
    addr_upload: ID3D12Resource,
    hdr_uav: ID3D12Resource,
    hdr_readback: ID3D12Resource,
    pending: Vec<(u64, u64)>,
}

fn make_cpu_buffer(
    device: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    initial_state: D3D12_RESOURCE_STATES,
    label: &str,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: valid D3D12 descriptors and output pointer.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)
            .ok()?;
    }
    let res = res?;
    crate::host::name(&res, || label.into());
    Some(res)
}

/// Manages cached native HW BLASes, per-frame HW TLAS, async GPU header probe
/// ring, GPU BLAS VA hash table, and reusable extraction/build scratch buffers.
/// 64 MiB VRAM slab for 256-byte aligned BLAS sub-allocation (`build_blas_direct`).
/// Replaces thousands of individual `CreateCommittedResource` calls (which fragmented
/// VRAM by gigabytes and triggered massive texture evictions).
const BLAS_SLAB_BYTES: u64 = 64 << 20;

struct BlasSlab {
    res: ID3D12Resource,
    gpu_va: u64,
    used: u64,
    size: u64,
    /// Coalesced `(offset, size)` free ranges returned after GPU/TLAS retirement.
    free_list: Vec<(u64, u64)>,
}

/// A freed BLAS slab slice waiting for GPU in-flight frames and all live TLASes
/// to advance past `freed_frame` before being returned to `BlasSlab::free_list`.
struct PendingBlasFree {
    ready_frame: u64,
    freed_frame: u64,
    compute_fence: u64,
    is_temp: bool,
    slab_idx: usize,
    offset: u64,
    size: u64,
}

/// Max BLAS post-build compacted-size queries per frame slot.
const COMPACT_CAP: usize = 256;
const COMPACT_BYTES: u64 = (COMPACT_CAP as u64) * 8;

/// One slot of the 3-frame async DXR BLAS compaction readback ring.
struct CompactSlot {
    uav: ID3D12Resource,
    readback: ID3D12Resource,
    /// `(blas_addr, orig_va, orig_size)` matching indices `0..entries.len()` in `uav`/`readback`.
    entries: Vec<(u64, u64, u64)>,
    pending: bool,
}

/// Max missing `blas_addr_256` entries recorded per frame by `TLAS_EXTRACT_INSTANCES_DIRECT`.
const MISS_CAP: u32 = 4096;
const MISS_BYTES: u64 = 4 + (MISS_CAP as u64) * 4;

struct MissSlot {
    uav: ID3D12Resource,
    readback: ID3D12Resource,
    pending: bool,
}

pub(crate) struct HwBvhManager {
    device: ID3D12Device,
    device5: ID3D12Device5,
    blases: HashMap<u64, HwBlas>,
    /// Unpacked BLASes discovered from `ArenaPool 0`: `addr -> (len, elem_count, elem_offset)`.
    ready_blases: HashMap<u64, (u64, u32, u32)>,
    /// Latest live GPU TLAS discovered from `ArenaPool 0`: `(tlas_addr, inst_count, elem_offset)`.
    live_tlas: Option<(u64, u32, u32)>,
    /// 3-frame async header readback ring.
    hdr_ring: Option<[HdrSlot; 3]>,
    /// 3-frame GPU-driven missing-BLAS discovery ring (`sync_frame_in_place`).
    miss_ring: Option<[MissSlot; 3]>,
    /// 4-byte zero UPLOAD buffer used to reset `miss_ring[slot].uav` dword 0.
    miss_zero: Option<ID3D12Resource>,
    /// 3-frame GPU open-addressed BLAS VA table (`BLAS_TABLE_SLOTS * 16` bytes each).
    blas_tables: Option<[ID3D12Resource; 3]>,
    blas_table_gen: u64,
    blas_table_uploaded: [u64; 3],
    blas_table_frame: [u64; 3],
    miss_frame: u64,
    frame_tick: u64,
    tlas: Option<HwTlas>,
    /// Per-Xbox-`tlas_addr` native DXR 1.1 TLASes (`sync_frame_in_place`) so
    /// multiple TLASes in the same frame (e.g. 1.6k secondary vs 5.7k world)
    /// never overwrite each other.
    tlases: HashMap<u64, HwTlas>,
    /// Last frame each `(tlas_addr, is_compute)` was rebuilt.
    tlas_frame: HashMap<(u64, bool), u64>,
    /// Shared 64 MiB VRAM slabs for sub-allocating permanent (compacted) HW BLASes.
    blas_slabs: Vec<BlasSlab>,
    /// Dedicated temporary 64 MiB VRAM slabs (capped at 192 MiB) for uncompacted
    /// BLAS builds when `VICTORY_HW_BVH_COMPACT=1`, keeping permanent `blas_slabs`
    /// fragmentation-free and tiny.
    temp_slabs: Vec<BlasSlab>,
    /// Shared 64 MiB VRAM buffer for `SLOT_HW_REMAP` (8 TLAS slots + packed BLAS `prim_remap`).
    remap_pool: Option<ScratchBuf>,
    remap_pool_va: u64,
    remap_next: u32,
    next_tlas_slot: u32,
    extract_verts: Option<ScratchBuf>,
    extract_remap: Option<ScratchBuf>,
    instance_descs: Option<ScratchBuf>,
    build_scratch: Option<ScratchBuf>,
    /// Reusable set for deduplicating missing BLAS addresses in `sync_frame_in_place`.
    inst_scan_seen: std::collections::HashSet<u64>,
    /// Last frame's reported GPU missing-BLAS count (for diagnostics).
    last_miss_count: u32,
    /// Counts of built BLASes by opacity class (single-geom vs 2-geom split).
    blas_all_opaque: u32,
    blas_all_non_opaque: u32,
    blas_mixed: u32,
    /// Last frame seen by `sync_frame_in_place` (used for safe epoch retirement).
    last_frame: u64,
    /// Delayed slab-slice frees waiting for GPU + live TLASes to advance.
    pending_frees: VecDeque<PendingBlasFree>,
    /// 3-frame async BLAS compaction post-build info ring (`VICTORY_HW_BVH_COMPACT=1`).
    compact_ring: Option<[CompactSlot; 3]>,
    /// Compaction & reclamation telemetry.
    blas_compacted_count: u64,
    blas_saved_bytes: u64,
    blas_evicted_count: u64,
    /// Dynamic/skinned BLAS addresses written by compute shaders since last TLAS sync.
    dirty_blases: std::collections::HashSet<u64>,
    /// Total dynamic BLAS rebuilds performed (`VICTORY_HW_BVH_DYNAMIC=1`).
    dynamic_rebuilds: u64,
}

// SAFETY: D3D12 device and resource COM interfaces are free-threaded.
unsafe impl Send for HwBvhManager {}

impl HwBvhManager {
    /// Creates a new manager if the host supports DXR 1.1 (`ID3D12Device5`).
    pub(crate) fn new(host: &Host) -> Option<Self> {
        if !host.dxr11_supported() {
            return None;
        }
        let device5 = host.device5()?;
        // Ensure internal compute passes compile cleanly up front.
        let _ = passes(&host.device)?;
        let mut mgr = Self {
            device: host.device.clone(),
            device5,
            blases: HashMap::new(),
            ready_blases: HashMap::new(),
            live_tlas: None,
            hdr_ring: None,
            miss_ring: None,
            miss_zero: None,
            blas_tables: None,
            blas_table_gen: 1,
            blas_table_uploaded: [0; 3],
            blas_table_frame: [u64::MAX; 3],
            miss_frame: u64::MAX,
            frame_tick: 0,
            tlas: None,
            tlases: HashMap::new(),
            tlas_frame: HashMap::new(),
            blas_slabs: Vec::new(),
            temp_slabs: Vec::new(),
            remap_pool: None,
            remap_pool_va: 0,
            remap_next: REMAP_PRIM_START,
            next_tlas_slot: 0,
            extract_verts: None,
            extract_remap: None,
            instance_descs: None,
            build_scratch: None,
            inst_scan_seen: std::collections::HashSet::new(),
            last_miss_count: 0,
            blas_all_opaque: 0,
            blas_all_non_opaque: 0,
            blas_mixed: 0,
            last_frame: 0,
            pending_frees: VecDeque::new(),
            compact_ring: None,
            blas_compacted_count: 0,
            blas_saved_bytes: 0,
            blas_evicted_count: 0,
            dirty_blases: std::collections::HashSet::new(),
            dynamic_rebuilds: 0,
        };
        // Pre-build the fallback empty TLAS synchronously on a one-shot direct
        // queue so `self.tlas` is 100% GPU-ready before any direct or async
        // compute command list ever traces it (eliminates out-of-order thin
        // worker / cross-queue races on `ensure_empty_tlas`).
        mgr.prebuild_empty_tlas_sync();
        Some(mgr)
    }

    /// Synchronously builds the 0-instance fallback TLAS once on a temporary
    /// direct queue so `self.tlas` is immutable and GPU-initialized for all
    /// subsequent direct and compute lists.
    fn prebuild_empty_tlas_sync(&mut self) {
        let qdesc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        // SAFETY: valid device and descriptors for a one-shot init queue/list/fence.
        let built = unsafe {
            let Ok(queue): Result<ID3D12CommandQueue, _> = self.device.CreateCommandQueue(&qdesc) else {
                return;
            };
            let Ok(alloc): Result<ID3D12CommandAllocator, _> =
                self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            else {
                return;
            };
            let Ok(list4): Result<ID3D12GraphicsCommandList4, _> = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &alloc,
                None,
            ) else {
                return;
            };
            let Ok(fence): Result<ID3D12Fence, _> =
                self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE)
            else {
                return;
            };
            let va = self.ensure_empty_tlas(&list4);
            let _ = list4.Close();
            if va.is_some() {
                let cmd: ID3D12CommandList = list4.cast().unwrap();
                queue.ExecuteCommandLists(&[Some(cmd)]);
                if queue.Signal(&fence, 1).is_ok() {
                    let _ = fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default());
                }
            }
            va.is_some()
        };
        if built {
            tracing::info!("hw_bvh: prebuilt immutable empty TLAS synchronously");
        }
    }

    /// Creates a manager directly from a raw `ID3D12Device` (for standalone GPU tests).
    #[cfg(test)]
    fn from_device(device: &ID3D12Device) -> Option<Self> {
        let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
        // SAFETY: queries DXR tier on valid device.
        let ok = unsafe {
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS5,
                    (&raw mut opts).cast(),
                    size_of_val(&opts) as u32,
                )
                .is_ok()
        };
        if !ok || opts.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0 {
            return None;
        }
        let device5: ID3D12Device5 = device.cast().ok()?;
        let _ = passes(device)?;
        Some(Self {
            device: device.clone(),
            device5,
            blases: HashMap::new(),
            ready_blases: HashMap::new(),
            live_tlas: None,
            hdr_ring: None,
            miss_ring: None,
            miss_zero: None,
            blas_tables: None,
            blas_table_gen: 1,
            blas_table_uploaded: [0; 3],
            blas_table_frame: [u64::MAX; 3],
            miss_frame: u64::MAX,
            frame_tick: 0,
            tlas: None,
            tlases: HashMap::new(),
            tlas_frame: HashMap::new(),
            blas_slabs: Vec::new(),
            temp_slabs: Vec::new(),
            remap_pool: None,
            remap_pool_va: 0,
            remap_next: REMAP_PRIM_START,
            next_tlas_slot: 0,
            extract_verts: None,
            extract_remap: None,
            instance_descs: None,
            build_scratch: None,
            inst_scan_seen: std::collections::HashSet::new(),
            last_miss_count: 0,
            blas_all_opaque: 0,
            blas_all_non_opaque: 0,
            blas_mixed: 0,
            last_frame: 0,
            pending_frees: VecDeque::new(),
            compact_ring: None,
            blas_compacted_count: 0,
            blas_saved_bytes: 0,
            blas_evicted_count: 0,
            dirty_blases: std::collections::HashSet::new(),
            dynamic_rebuilds: 0,
        })
    }

    fn ensure_scratch<'a>(
        device: &ID3D12Device,
        slot: &'a mut Option<ScratchBuf>,
        needed: u64,
        label: &str,
    ) -> Option<&'a mut ScratchBuf> {
        let aligned = align_up(needed.max(256), 256);
        let grow = slot.as_ref().is_none_or(|b| b.size < aligned);
        if grow {
            let alloc = aligned.next_power_of_two().max(4096);
            let res = make_default_uav_buffer(device, alloc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, label)?;
            if let Some(old) = slot.replace(ScratchBuf {
                res,
                size: alloc,
                state: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            }) {
                crate::host::retire_resource(old.res);
            }
        }
        slot.as_mut()
    }

    /// Returns the cached native HW BLAS GPU virtual address for `blas_addr`, if present.
    pub(crate) fn blas_gpu_va(&self, blas_addr: u64) -> Option<u64> {
        self.blases.get(&blas_addr).map(|b| b.gpu_va)
    }

    /// Returns a reference to a cached `HwBlas`, if present.
    pub(crate) fn get_blas(&self, blas_addr: u64) -> Option<&HwBlas> {
        self.blases.get(&blas_addr)
    }

    /// Returns a reference to the current native `HwTlas`, if built.
    pub(crate) fn tlas(&self) -> Option<&HwTlas> {
        self.tlas.as_ref()
    }

    /// Schedules a slab slice from a removed/replaced `HwBlas` for safe delayed reuse.
    fn queue_blas_free(
        &mut self,
        is_temp: bool,
        slab_idx: usize,
        offset: u64,
        size: u64,
        frame: u64,
    ) {
        if !reclaim_on() || slab_idx == usize::MAX || size == 0 {
            return;
        }
        self.pending_frees.push_back(PendingBlasFree {
            ready_frame: frame.saturating_add(16),
            freed_frame: frame,
            compute_fence: crate::host::compute_submitted_value(),
            is_temp,
            slab_idx,
            offset,
            size,
        });
    }

    /// Prunes stale secondary TLASes idle for `> 30` frames and returns any
    /// `pending_frees` whose GPU work and all live TLASes have safely advanced.
    fn drain_pending_frees(&mut self, frame: u64) {
        if !reclaim_on() {
            return;
        }
        // Drop secondary TLASes that have not been rebuilt in > 30 frames so
        // inactive one-shot TLASes cannot pin freed slab slices.
        if self.tlases.len() > 1 {
            let stale: Vec<u64> = self
                .tlases
                .iter()
                .filter_map(|(&addr, t)| {
                    (frame.saturating_sub(t.last_built_frame) > 30).then_some(addr)
                })
                .collect();
            for addr in stale {
                if let Some(old) = self.tlases.remove(&addr) {
                    crate::host::retire_resource(old.tlas_buffer);
                }
            }
        }
        let oldest_live_tlas = self
            .tlases
            .values()
            .map(|t| t.last_built_frame)
            .min()
            .unwrap_or(frame);
        let c_completed = crate::host::compute_completed_value();
        while let Some(front) = self.pending_frees.front() {
            if frame < front.ready_frame
                || oldest_live_tlas <= front.freed_frame
                || c_completed < front.compute_fence
            {
                break;
            }
            let pf = self.pending_frees.pop_front().unwrap();
            let slabs = if pf.is_temp {
                &mut self.temp_slabs
            } else {
                &mut self.blas_slabs
            };
            if let Some(slab) = slabs.get_mut(pf.slab_idx) {
                Self::slab_return(slab, pf.offset, pf.size);
            }
        }
    }

    /// Inserts `(offset, size)` into `slab.free_list`, coalescing adjacent ranges.
    fn slab_return(slab: &mut BlasSlab, offset: u64, size: u64) {
        let mut start = offset;
        let mut end = offset + size;
        let mut i = 0;
        while i < slab.free_list.len() {
            let (s, len) = slab.free_list[i];
            let e = s + len;
            if e == start || s == end {
                start = start.min(s);
                end = end.max(e);
                slab.free_list.swap_remove(i);
            } else {
                i += 1;
            }
        }
        if end == slab.used {
            slab.used = start;
        } else {
            slab.free_list.push((start, end - start));
        }
    }

    /// Evicts the oldest cached BLASes (`born_frame + 60 <= frame`) to reclaim
    /// at least `target_bytes` into `pending_frees` when the VRAM cap is hit.
    fn evict_lru_blases(&mut self, target_bytes: u64, frame: u64) -> u64 {
        let mut candidates: Vec<(u64, u64, u64)> = self
            .blases
            .iter()
            .filter_map(|(&addr, b)| {
                (!b.is_temp && b.slab_idx != usize::MAX && frame.saturating_sub(b.born_frame) >= 60)
                    .then_some((b.born_frame, addr, b.alloc_size))
            })
            .collect();
        if candidates.is_empty() {
            return 0;
        }
        candidates.sort_unstable_by_key(|&(born, _, _)| born);
        let mut freed = 0u64;
        for (_, addr, _) in candidates {
            if freed >= target_bytes {
                break;
            }
            if let Some(old) = self.blases.remove(&addr) {
                freed = freed.saturating_add(old.alloc_size);
                self.blas_evicted_count += 1;
                self.queue_blas_free(old.is_temp, old.slab_idx, old.slab_off, old.alloc_size, frame);
                crate::host::retire_resource(old.blas_buffer);
                crate::host::retire_resource(old.prim_remap);
            }
        }
        if freed > 0 {
            self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        }
        freed
    }

    /// Evicts a single cached BLAS (called when `memory.rs` marks a packed structure gone).
    pub(crate) fn invalidate_blas(&mut self, blas_addr: u64) {
        self.ready_blases.remove(&blas_addr);
        if let Some(old) = self.blases.remove(&blas_addr) {
            self.queue_blas_free(
                old.is_temp,
                old.slab_idx,
                old.slab_off,
                old.alloc_size,
                self.last_frame,
            );
            crate::host::retire_resource(old.blas_buffer);
            crate::host::retire_resource(old.prim_remap);
            self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        }
    }

    /// Evicts any cached BLAS overlapping `[at, at + len)` (called when `memory.rs` releases pages).
    pub(crate) fn invalidate_range(&mut self, at: u64, len: u64) {
        let end = if len == 0 { u64::MAX } else { at.saturating_add(len) };
        self.ready_blases.retain(|&addr, &mut (src_len, _, _)| {
            let blas_end = addr.saturating_add(src_len.max(BVH4_HEADER_BYTES));
            blas_end <= at || addr >= end
        });
        if self.blases.is_empty() {
            return;
        }
        let evicted: Vec<u64> = self
            .blases
            .iter()
            .filter_map(|(&addr, blas)| {
                let blas_end = addr.saturating_add(blas.src_len.max(BVH4_HEADER_BYTES));
                (!(blas_end <= at || addr >= end)).then_some(addr)
            })
            .collect();
        if !evicted.is_empty() {
            let frame = self.last_frame;
            for addr in evicted {
                if let Some(old) = self.blases.remove(&addr) {
                    self.queue_blas_free(
                        old.is_temp,
                        old.slab_idx,
                        old.slab_off,
                        old.alloc_size,
                        frame,
                    );
                    crate::host::retire_resource(old.blas_buffer);
                    crate::host::retire_resource(old.prim_remap);
                }
            }
            self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        }
    }

    /// Extracts triangles from an Xbox BVH4 BLAS on the GPU and records a native
    /// DXR 1.1 `BuildRaytracingAccelerationStructure` (`PREFER_FAST_TRACE`) on `list`.
    ///
    /// - `blas_addr`: title 40-bit address (cache key).
    /// - `src_len`: byte length of the Xbox BLAS (for range invalidation).
    /// - `generation`: caller version counter; skips rebuild if already cached at this generation.
    /// - `bvh_src_va`: GPU virtual address of the buffer holding the Xbox BVH4 triangle nodes.
    /// - `src_byte_offset`: byte offset inside `bvh_src_va` where the triangle nodes start.
    /// - `node_count`: number of 64-byte Xbox triangle nodes.
    /// - `node_base_offset`: byte offset of those triangle nodes relative to the Xbox BLAS header
    ///   (used to populate `prim_remap` with exact Xbox node pointers `(offset >> 3) | k`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_blas(
        &mut self,
        list: &ID3D12GraphicsCommandList4,
        blas_addr: u64,
        src_len: u64,
        generation: u64,
        bvh_src_va: u64,
        src_byte_offset: u32,
        node_count: u32,
        node_base_offset: u32,
    ) -> Option<u64> {
        if node_count == 0 {
            return None;
        }
        if let Some(existing) = self.blases.get(&blas_addr)
            && existing.generation == generation
        {
            return Some(existing.gpu_va);
        }

        let passes = passes(&self.device)?;
        let tri_count = node_count.checked_mul(4)?;
        let verts_bytes = u64::from(tri_count) * 36; // 3 x float3 per triangle
        let remap_bytes = u64::from(tri_count) * 4;

        let verts_buf = Self::ensure_scratch(
            &self.device,
            &mut self.extract_verts,
            verts_bytes,
            "victory: hw_bvh extract verts",
        )?;
        transition_barrier(list, &verts_buf.res, verts_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        verts_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let verts_va = unsafe { verts_buf.res.GetGPUVirtualAddress() };

        let prim_remap = make_default_uav_buffer(
            &self.device,
            remap_bytes,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            "victory: hw_bvh prim_remap",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let remap_va = unsafe { prim_remap.GetGPUVirtualAddress() };

        // Step 1: Dispatch GPU BVH4 triangle extractor.
        let constants = [src_byte_offset, node_count, node_base_offset, 0u32];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_tris.root);
            list.SetPipelineState(&passes.extract_tris.pso);
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, bvh_src_va);
            list.SetComputeRootUnorderedAccessView(2, verts_va);
            list.SetComputeRootUnorderedAccessView(3, remap_va);
            list.Dispatch(node_count.div_ceil(64), 1, 1);
        }

        // Transition extracted vertices & prim_remap for DXR build / SRV reads.
        transition_barrier(
            list,
            &verts_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        verts_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        transition_barrier(
            list,
            &prim_remap,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );

        // Step 2: Query DXR 1.1 BLAS prebuild sizes.
        let split_opaque = false;
        let geoms = [
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: if split_opaque || !victory_shader::emit::hw_bvh_alpha() {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE
                } else {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_NONE
                },
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va + verts_bytes,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
        ];
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: if split_opaque { 2 } else { 1 },
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geoms.as_ptr(),
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: `inputs` and `prebuild` are valid stack structs.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }

        let blas_size = align_up(prebuild.ResultDataMaxSizeInBytes, 256);
        let blas_buffer = make_default_uav_buffer(
            &self.device,
            blas_size,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            "victory: hw_bvh blas",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let blas_va = unsafe { blas_buffer.GetGPUVirtualAddress() };

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        // Step 3: Build native HW BLAS.
        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and properly barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        uav_barrier(list, &blas_buffer);

        self.blases.insert(
            blas_addr,
            HwBlas {
                blas_buffer,
                prim_remap,
                prim_remap_off: 0,
                gpu_va: blas_va,
                tri_count,
                generation,
                src_len,
                born_frame: 0,
                slab_idx: usize::MAX,
                slab_off: 0,
                alloc_size: 0,
                compacted: false,
                is_temp: false,
            },
        );
        self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        Some(blas_va)
    }

    /// Converts Xbox 128-byte TLAS instance nodes on the GPU into native
    /// `D3D12_RAYTRACING_INSTANCE_DESC` records and builds the frame's native
    /// DXR 1.1 HW TLAS (`PREFER_FAST_BUILD`).
    ///
    /// - `tlas_src_va`: GPU virtual address of the Xbox TLAS instance buffer.
    /// - `src_byte_offset`: byte offset inside `tlas_src_va` where instance nodes begin.
    /// - `blas_vas_va`: GPU virtual address of a buffer holding `inst_count` × `u64`
    ///   native HW BLAS GPU virtual addresses (0 = skip instance).
    /// - `inst_count`: number of instances.
    pub(crate) fn build_tlas(
        &mut self,
        list: &ID3D12GraphicsCommandList4,
        tlas_src_va: u64,
        src_byte_offset: u32,
        blas_vas_va: u64,
        inst_count: u32,
    ) -> Option<u64> {
        if inst_count == 0 {
            return None;
        }
        let passes = passes(&self.device)?;
        let descs_bytes = u64::from(inst_count) * 64; // sizeof(D3D12_RAYTRACING_INSTANCE_DESC)

        let descs_buf = Self::ensure_scratch(
            &self.device,
            &mut self.instance_descs,
            descs_bytes,
            "victory: hw_bvh instance descs",
        )?;
        transition_barrier(list, &descs_buf.res, descs_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        descs_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let descs_va = unsafe { descs_buf.res.GetGPUVirtualAddress() };

        // Step 1: Dispatch GPU TLAS instance extractor.
        let constants = [src_byte_offset, inst_count, 0u32, 0u32];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_insts.root);
            list.SetPipelineState(&passes.extract_insts.pso);
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, tlas_src_va);
            list.SetComputeRootShaderResourceView(2, blas_vas_va);
            list.SetComputeRootUnorderedAccessView(3, descs_va);
            list.Dispatch(inst_count.div_ceil(64), 1, 1);
        }

        transition_barrier(
            list,
            &descs_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        descs_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

        // Step 2: Query DXR 1.1 TLAS prebuild sizes.
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
            NumDescs: inst_count,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: descs_va,
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }

        let needed_tlas = align_up(prebuild.ResultDataMaxSizeInBytes, 256);
        let grow_tlas = self.tlas.as_ref().is_none_or(|t| t.capacity < needed_tlas);
        if grow_tlas {
            let cap = needed_tlas.next_power_of_two().max(4096);
            let tlas_buffer = make_default_uav_buffer(
                &self.device,
                cap,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                "victory: hw_bvh tlas",
            )?;
            // SAFETY: valid D3D12 buffer VA.
            let gpu_va = unsafe { tlas_buffer.GetGPUVirtualAddress() };
            if let Some(old) = self.tlas.replace(HwTlas {
                tlas_buffer,
                gpu_va,
                capacity: cap,
                instance_count: inst_count,
                remap_slot: 0,
                remap_va: 0,
                born_frame: 0,
                last_built_frame: 0,
            }) {
                crate::host::retire_resource(old.tlas_buffer);
            }
        }
        let tlas = self.tlas.as_mut()?;
        tlas.instance_count = inst_count;
        let tlas_va = tlas.gpu_va;

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        // Step 3: Build native HW TLAS.
        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and properly barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        let tlas_res = &self.tlas.as_ref()?.tlas_buffer;
        uav_barrier(list, tlas_res);
        Some(tlas_va)
    }
    /// Paged variant of [`Self::build_blas`] that extracts triangles from a
    /// multi-page Xbox BVH4 BLAS stored in `ArenaPool 0` via `memory.rs`'s
    /// 64 KiB page `directory_va`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_blas_paged(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        blas_addr: u64,
        src_len: u64,
        generation: u64,
        arena_pool_va: u64,
        target_slot: u32,
        directory_va: u64,
        node_count: u32,
        node_base_offset: u32,
    ) -> Option<u64> {
        if node_count == 0 {
            return None;
        }
        if let Some(existing) = self.blases.get(&blas_addr)
            && existing.generation == generation
        {
            return Some(existing.gpu_va);
        }

        let passes = passes(&self.device)?;
        let tri_count = node_count.checked_mul(4)?;
        let verts_bytes = u64::from(tri_count) * 36;
        let split_opaque = false;
        let alloc_verts_bytes = verts_bytes;
        let remap_bytes = u64::from(tri_count) * 4;

        let verts_buf = Self::ensure_scratch(
            &self.device,
            &mut self.extract_verts,
            alloc_verts_bytes,
            "victory: hw_bvh extract verts",
        )?;
        host_list.keep(&verts_buf.res);
        transition_barrier(list, &verts_buf.res, verts_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        verts_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let verts_va = unsafe { verts_buf.res.GetGPUVirtualAddress() };

        let prim_remap = make_default_uav_buffer(
            &self.device,
            remap_bytes,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            "victory: hw_bvh prim_remap",
        )?;
        host_list.keep(&prim_remap);
        // SAFETY: valid D3D12 buffer VA.
        let remap_va = unsafe { prim_remap.GetGPUVirtualAddress() };

        let elem_addr = blas_addr.wrapping_add(u64::from(node_base_offset));
        let constants = [
            elem_addr as u32,
            (elem_addr >> 32) as u32,
            node_count,
            node_base_offset,
            target_slot,
            0u32,
        ];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_tris_paged.root);
            list.SetPipelineState(&passes.extract_tris_paged.pso);
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, directory_va);
            list.SetComputeRootUnorderedAccessView(2, verts_va);
            list.SetComputeRootUnorderedAccessView(3, remap_va);
            list.SetComputeRootUnorderedAccessView(4, arena_pool_va);
            list.Dispatch(node_count.div_ceil(64), 1, 1);
        }

        transition_barrier(
            list,
            &verts_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        verts_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        transition_barrier(
            list,
            &prim_remap,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );

        let geoms = [
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: if !victory_shader::emit::hw_bvh_alpha() {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE
                } else {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_NONE
                },
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va + verts_bytes,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
        ];
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
            NumDescs: if split_opaque { 2 } else { 1 },
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geoms.as_ptr(),
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }

        let blas_size = align_up(prebuild.ResultDataMaxSizeInBytes, 256);
        let blas_buffer = make_default_uav_buffer(
            &self.device,
            blas_size,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            "victory: hw_bvh blas paged",
        )?;
        host_list.keep(&blas_buffer);
        // SAFETY: valid D3D12 buffer VA.
        let blas_va = unsafe { blas_buffer.GetGPUVirtualAddress() };

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        host_list.keep(&scratch.res);
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        uav_barrier(list, &blas_buffer);
        uav_barrier(list, &scratch.res);

        self.blases.insert(
            blas_addr,
            HwBlas {
                blas_buffer,
                prim_remap,
                prim_remap_off: 0,
                gpu_va: blas_va,
                tri_count,
                generation,
                src_len,
                born_frame: 0,
                slab_idx: usize::MAX,
                slab_off: 0,
                alloc_size: 0,
                compacted: false,
                is_temp: false,
            },
        );
        self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        Some(blas_va)
    }

    /// Ensures the 3-frame async header-probe ring is allocated.
    fn ensure_hdr_ring(&mut self) -> Option<&mut [HdrSlot; 3]> {
        if self.hdr_ring.is_none() {
            let mut slots = Vec::with_capacity(3);
            for i in 0..3 {
                let addr_upload = make_cpu_buffer(
                    &self.device,
                    (HDR_BATCH * 8) as u64,
                    D3D12_HEAP_TYPE_UPLOAD,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    &format!("victory: hw_bvh hdr addrs {i}"),
                )?;
                let hdr_uav = make_default_uav_buffer(
                    &self.device,
                    (HDR_BATCH * 64) as u64,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    &format!("victory: hw_bvh hdr uav {i}"),
                )?;
                let hdr_readback = make_cpu_buffer(
                    &self.device,
                    (HDR_BATCH * 64) as u64,
                    D3D12_HEAP_TYPE_READBACK,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    &format!("victory: hw_bvh hdr rb {i}"),
                )?;
                slots.push(HdrSlot {
                    addr_upload,
                    hdr_uav,
                    hdr_readback,
                    pending: Vec::new(),
                });
            }
            let arr: [HdrSlot; 3] = slots.try_into().ok()?;
            self.hdr_ring = Some(arr);
        }
        self.hdr_ring.as_mut()
    }

    /// Uploads the open-addressed GPU BLAS VA hash table for frame `slot` if
    /// stale, returning its GPU VA. Only includes BLASes with
    /// `born_frame <= max_born_frame` (and uploads at most once per
    /// `(slot, max_born_frame)` so multiple TLASes in the same frame never
    /// overwrite an in-flight UPLOAD buffer).
    fn sync_blas_table(
        &mut self,
        host_list: &crate::host::HostList,
        slot: usize,
        max_born_frame: u64,
    ) -> Option<u64> {
        if self.blas_tables.is_none() {
            let mut tables = Vec::with_capacity(3);
            for i in 0..3 {
                tables.push(make_cpu_buffer(
                    &self.device,
                    (BLAS_TABLE_SLOTS * 16) as u64,
                    D3D12_HEAP_TYPE_UPLOAD,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    &format!("victory: hw_bvh blas table {i}"),
                )?);
            }
            let arr: [ID3D12Resource; 3] = tables.try_into().ok()?;
            self.blas_tables = Some(arr);
        }
        let table_res = &self.blas_tables.as_ref()?[slot];
        host_list.keep(table_res);
        // Never re-map/overwrite `blas_tables[slot]` within the same frame once
        // already uploaded for `max_born_frame`.
        if self.blas_table_frame[slot] != max_born_frame
            && (self.blas_table_uploaded[slot] != self.blas_table_gen
                || self.blas_table_frame[slot] == u64::MAX
                || self.blases.values().any(|b| b.born_frame == max_born_frame))
        {
            let mask = (BLAS_TABLE_SLOTS - 1) as u32;
            let mut entries = vec![[0u32; 4]; BLAS_TABLE_SLOTS];
            for (&addr, blas) in &self.blases {
                if blas.born_frame > max_born_frame {
                    continue;
                }
                let key = (addr >> 8) as u32;
                if key == 0 {
                    continue;
                }
                let h = key.wrapping_mul(2654435761) & mask;
                for probe in 0..16u32 {
                    let idx = ((h + probe) & mask) as usize;
                    if entries[idx][0] == 0 || entries[idx][0] == key {
                        entries[idx] = [
                            key,
                            blas.prim_remap_off,
                            blas.gpu_va as u32,
                            (blas.gpu_va >> 32) as u32,
                        ];
                        break;
                    }
                }
            }
            // SAFETY: valid UPLOAD buffer mapping and write of exact byte length.
            unsafe {
                let mut ptr = std::ptr::null_mut();
                if table_res.Map(0, None, Some(&mut ptr)).is_ok() {
                    std::ptr::copy_nonoverlapping(
                        entries.as_ptr().cast::<u8>(),
                        ptr.cast::<u8>(),
                        BLAS_TABLE_SLOTS * 16,
                    );
                    table_res.Unmap(0, None);
                }
            }
            self.blas_table_uploaded[slot] = self.blas_table_gen;
            self.blas_table_frame[slot] = max_born_frame;
        }
        // SAFETY: valid D3D12 buffer VA.
        Some(unsafe { table_res.GetGPUVirtualAddress() })
    }

    /// Builds the live frame's native DXR 1.1 HW TLAS directly on the GPU from
    /// Xbox TLAS 128-byte instance nodes in `ArenaPool 0`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_tlas_paged(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        tlas_addr: u64,
        elem_offset: u32,
        inst_count: u32,
        arena_pool_va: u64,
        target_slot: u32,
        directory_va: u64,
        blas_table_va: u64,
    ) -> Option<u64> {
        if inst_count == 0 {
            return None;
        }
        let passes = passes(&self.device)?;
        let descs_bytes = u64::from(inst_count) * 64;

        let descs_buf = Self::ensure_scratch(
            &self.device,
            &mut self.instance_descs,
            descs_bytes,
            "victory: hw_bvh instance descs",
        )?;
        host_list.keep(&descs_buf.res);
        transition_barrier(list, &descs_buf.res, descs_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        descs_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let descs_va = unsafe { descs_buf.res.GetGPUVirtualAddress() };

        let inst_addr = tlas_addr.wrapping_add(u64::from(elem_offset));
        let constants = [
            inst_addr as u32,
            (inst_addr >> 32) as u32,
            inst_count,
            target_slot,
            (BLAS_TABLE_SLOTS - 1) as u32,
            0u32,
        ];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_insts_paged.root);
            list.SetPipelineState(&passes.extract_insts_paged.pso);
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, directory_va);
            list.SetComputeRootShaderResourceView(2, blas_table_va);
            list.SetComputeRootUnorderedAccessView(3, descs_va);
            list.SetComputeRootUnorderedAccessView(4, arena_pool_va);
            list.Dispatch(inst_count.div_ceil(64), 1, 1);
        }

        transition_barrier(
            list,
            &descs_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        descs_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
            NumDescs: inst_count,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: descs_va,
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }

        let needed_tlas = align_up(prebuild.ResultDataMaxSizeInBytes, 256);
        let grow_tlas = self
            .tlases
            .get(&tlas_addr)
            .is_none_or(|t| t.capacity < needed_tlas);
        if grow_tlas {
            let cap = needed_tlas.next_power_of_two().max(4096);
            let tlas_buffer = make_default_uav_buffer(
                &self.device,
                cap,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                "victory: hw_bvh tlas",
            )?;
            // SAFETY: valid D3D12 buffer VA.
            let gpu_va = unsafe { tlas_buffer.GetGPUVirtualAddress() };
            if let Some(old) = self.tlases.insert(
                tlas_addr,
                HwTlas {
                    tlas_buffer,
                    gpu_va,
                    capacity: cap,
                    instance_count: inst_count,
                    remap_slot: 0,
                    remap_va: 0,
                    born_frame: 0,
                    last_built_frame: 0,
                },
            ) {
                crate::host::retire_resource(old.tlas_buffer);
            }
        }
        let tlas = self.tlases.get_mut(&tlas_addr)?;
        tlas.instance_count = inst_count;
        let tlas_va = tlas.gpu_va;
        host_list.keep(&tlas.tlas_buffer);

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        host_list.keep(&scratch.res);
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        let tlas_res = &self.tlases.get(&tlas_addr)?.tlas_buffer;
        uav_barrier(list, tlas_res);
        uav_barrier(list, &scratch.res);
        Some(tlas_va)
    }

    /// Direct unified-memory BLAS build (`VICTORY_BVH_IN_PLACE=1`): extracts
    /// triangles straight from `src_buf + src_offset` (from `um::mirror_at`)
    /// without page-directory indirection and keeps all buffers alive on
    /// `host_list`.
    pub(crate) fn build_blas_direct(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        blas_addr: u64,
        src_len: u64,
        generation: u64,
        src_buf: &ID3D12Resource,
        src_offset: u64,
        node_count: u32,
        node_base_offset: u32,
        opacity: BlasOpacity,
        allow_compact: bool,
        frame: u64,
    ) -> Option<u64> {
        if node_count == 0 {
            return None;
        }
        if let Some(existing) = self.blases.get(&blas_addr)
            && existing.generation == generation
        {
            return Some(existing.gpu_va);
        }
        host_list.keep(src_buf);
        // SAFETY: valid D3D12 buffer VA.
        let bvh_src_va = unsafe { src_buf.GetGPUVirtualAddress() } + src_offset;
        let passes = passes(&self.device)?;
        let tri_count = node_count.checked_mul(4)?;
        let verts_bytes = u64::from(tri_count) * 36;
        let split_opaque = opacity == BlasOpacity::Mixed;
        let alloc_verts_bytes = if split_opaque {
            verts_bytes.checked_mul(2)?
        } else {
            verts_bytes
        };
        let remap_bytes = u64::from(tri_count) * 4;

        let verts_buf = Self::ensure_scratch(
            &self.device,
            &mut self.extract_verts,
            alloc_verts_bytes,
            "victory: hw_bvh extract verts",
        )?;
        host_list.keep(&verts_buf.res);
        transition_barrier(list, &verts_buf.res, verts_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        verts_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let verts_va = unsafe { verts_buf.res.GetGPUVirtualAddress() };

        // Allocate a slice in the shared 64 MiB `remap_pool` so `extract_tris`
        // writes `prim_remap` directly into `SLOT_HW_REMAP` with zero extra copies.
        let pool_buf = Self::ensure_scratch(
            &self.device,
            &mut self.remap_pool,
            REMAP_POOL_BYTES,
            "victory: hw_bvh remap pool",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let pool_va = unsafe { pool_buf.res.GetGPUVirtualAddress() };
        self.remap_pool_va = pool_va;
        host_list.keep(&pool_buf.res);
        transition_barrier(
            list,
            &pool_buf.res,
            pool_buf.state,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        pool_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let aligned_remap = align_up(remap_bytes, 16) as u32;
        let reuse_off = self
            .blases
            .get(&blas_addr)
            .filter(|old| tri_count <= old.tri_count && old.prim_remap_off >= REMAP_PRIM_START)
            .map(|old| old.prim_remap_off);
        let prim_remap_off = if let Some(off) = reuse_off {
            off
        } else if u64::from(self.remap_next) + u64::from(aligned_remap) <= REMAP_POOL_BYTES {
            let off = self.remap_next;
            self.remap_next += aligned_remap;
            off
        } else {
            // Pool full: wrap around to start of prim pool.
            self.remap_next = REMAP_PRIM_START + aligned_remap;
            REMAP_PRIM_START
        };
        let prim_remap = pool_buf.res.clone();
        let remap_va = pool_va + u64::from(prim_remap_off);

        let split_stride = if split_opaque { verts_bytes as u32 } else { 0u32 };
        let constants = [0u32, node_count, node_base_offset, split_stride];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_tris.root);
            list.SetPipelineState(&passes.extract_tris.pso);
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, bvh_src_va);
            list.SetComputeRootUnorderedAccessView(2, verts_va);
            list.SetComputeRootUnorderedAccessView(3, remap_va);
            list.Dispatch(node_count.div_ceil(64), 1, 1);
        }

        transition_barrier(
            list,
            &verts_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        verts_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

        let geoms = [
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: if opacity != BlasOpacity::AllNonOpaque {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE
                } else {
                    D3D12_RAYTRACING_GEOMETRY_FLAG_NONE
                },
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
            D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_NONE,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                    Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                        Transform3x4: 0,
                        IndexFormat: DXGI_FORMAT_UNKNOWN,
                        VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                        IndexCount: 0,
                        VertexCount: tri_count * 3,
                        IndexBuffer: 0,
                        VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                            StartAddress: verts_va + verts_bytes,
                            StrideInBytes: 12,
                        },
                    },
                },
            },
        ];
        let do_compact = allow_compact && compact_on();
        let mut blas_flags = if allow_compact {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD
        };
        if do_compact {
            blas_flags |= D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION;
        }
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: blas_flags,
            NumDescs: if split_opaque { 2 } else { 1 },
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geoms.as_ptr(),
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }
        let result_size = align_up(prebuild.ResultDataMaxSizeInBytes.max(256), 256);
        let is_temp = compact_on();
        let (blas_buffer, blas_va, slab_idx, slab_off) = if is_temp {
            self.alloc_temp_slice(result_size)?
        } else {
            self.alloc_blas_slice(result_size, frame)?
        };
        host_list.keep(&blas_buffer);

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        host_list.keep(&scratch.res);
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: blas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        uav_barrier(list, &blas_buffer);
        uav_barrier(list, &scratch.res);

        // Emit compacted-size postbuild info into this frame's compaction ring slot.
        if do_compact {
            let slot = (frame % 3) as usize;
            if let Some(ring) = self.ensure_compact_ring() {
                let cslot = &mut ring[slot];
                if cslot.entries.len() < COMPACT_CAP {
                    let idx = cslot.entries.len() as u64;
                    host_list.keep(&cslot.uav);
                    // SAFETY: valid D3D12 buffer VA and postbuild info descriptor.
                    unsafe {
                        let dest_va = cslot.uav.GetGPUVirtualAddress() + idx * 8;
                        let desc = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                            DestBuffer: dest_va,
                            InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
                        };
                        let srcs = [blas_va];
                        list.EmitRaytracingAccelerationStructurePostbuildInfo(&desc, &srcs);
                    }
                    cslot.entries.push((blas_addr, blas_va, result_size));
                }
            }
        }

        if let Some(old) = self.blases.insert(
            blas_addr,
            HwBlas {
                blas_buffer,
                gpu_va: blas_va,
                prim_remap,
                prim_remap_off,
                tri_count,
                src_len,
                generation,
                born_frame: frame,
                slab_idx,
                slab_off,
                alloc_size: result_size,
                compacted: false,
                is_temp,
            },
        ) {
            self.queue_blas_free(old.is_temp, old.slab_idx, old.slab_off, old.alloc_size, frame);
            crate::host::retire_resource(old.blas_buffer);
            crate::host::retire_resource(old.prim_remap);
        }
        self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        Some(blas_va)
    }

    /// Sub-allocates a temporary uncompacted BLAS slice from dedicated `temp_slabs`
    /// (capped at 192 MiB) when `VICTORY_HW_BVH_COMPACT=1`. Keeps permanent
    /// compacted `blas_slabs` completely free of uncompacted fragmentation.
    fn alloc_temp_slice(&mut self, bytes: u64) -> Option<(ID3D12Resource, u64, usize, u64)> {
        const TEMP_CAP_BYTES: u64 = 192 << 20;
        let size = align_up(bytes.max(256), 256);
        let mut best: Option<(usize, usize, u64)> = None;
        for (si, slab) in self.temp_slabs.iter().enumerate() {
            for (fi, &(_, flen)) in slab.free_list.iter().enumerate() {
                if flen >= size && best.is_none_or(|(_, _, blen)| flen < blen) {
                    best = Some((si, fi, flen));
                    if flen == size {
                        break;
                    }
                }
            }
        }
        if let Some((si, fi, flen)) = best {
            let slab = &mut self.temp_slabs[si];
            let (off, _) = slab.free_list[fi];
            if flen == size {
                slab.free_list.swap_remove(fi);
            } else {
                slab.free_list[fi] = (off + size, flen - size);
            }
            return Some((slab.res.clone(), slab.gpu_va + off, si, off));
        }
        for (si, slab) in self.temp_slabs.iter_mut().enumerate().rev() {
            if slab.used + size <= slab.size {
                let off = slab.used;
                let va = slab.gpu_va + off;
                slab.used += size;
                return Some((slab.res.clone(), va, si, off));
            }
        }
        let used_total: u64 = self.temp_slabs.iter().map(|s| s.size).sum();
        let slab_size = BLAS_SLAB_BYTES.max(size.next_power_of_two());
        if used_total.saturating_add(slab_size) > TEMP_CAP_BYTES {
            return None;
        }
        let res = make_default_uav_buffer(
            &self.device,
            slab_size,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            "victory: hw_bvh temp blas slab",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let gpu_va = unsafe { res.GetGPUVirtualAddress() };
        let si = self.temp_slabs.len();
        self.temp_slabs.push(BlasSlab {
            res: res.clone(),
            gpu_va,
            used: size,
            size: slab_size,
            free_list: Vec::new(),
        });
        Some((res, gpu_va, si, 0))
    }

    /// Sub-allocates a 256-byte aligned BLAS slice from shared 64 MiB VRAM slabs,
    /// reusing reclaimed free-list slices when `VICTORY_HW_BVH_RECLAIM=1` (or
    /// `VICTORY_HW_BVH_COMPACT=1`) and evicting oldest BLASes if `VICTORY_HW_BVH_VRAM_MB`
    /// is reached.
    fn alloc_blas_slice(
        &mut self,
        bytes: u64,
        frame: u64,
    ) -> Option<(ID3D12Resource, u64, usize, u64)> {
        let size = align_up(bytes.max(256), 256);
        if reclaim_on() {
            // Best-fit search across reclaimed free ranges to minimize fragmentation.
            let mut best: Option<(usize, usize, u64)> = None;
            for (si, slab) in self.blas_slabs.iter().enumerate() {
                for (fi, &(_, flen)) in slab.free_list.iter().enumerate() {
                    if flen >= size && best.is_none_or(|(_, _, blen)| flen < blen) {
                        best = Some((si, fi, flen));
                        if flen == size {
                            break;
                        }
                    }
                }
            }
            if let Some((si, fi, flen)) = best {
                let slab = &mut self.blas_slabs[si];
                let (off, _) = slab.free_list[fi];
                if flen == size {
                    slab.free_list.swap_remove(fi);
                } else {
                    slab.free_list[fi] = (off + size, flen - size);
                }
                return Some((slab.res.clone(), slab.gpu_va + off, si, off));
            }
        }
        for (si, slab) in self.blas_slabs.iter_mut().enumerate().rev() {
            if slab.used + size <= slab.size {
                let off = slab.used;
                let va = slab.gpu_va + off;
                slab.used += size;
                return Some((slab.res.clone(), va, si, off));
            }
        }
        let max_bytes: u64 = {
            static CAP: OnceLock<u64> = OnceLock::new();
            *CAP.get_or_init(|| {
                std::env::var("VICTORY_HW_BVH_VRAM_MB")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(1536)
                    .saturating_mul(1024 * 1024)
            })
        };
        let used_total: u64 = self.blas_slabs.iter().map(|s| s.size).sum();
        let slab_size = BLAS_SLAB_BYTES.max(size.next_power_of_two());
        if used_total.saturating_add(slab_size) > max_bytes {
            if reclaim_on() {
                // Evict oldest BLASes into pending_frees; they become reusable
                // once GPU + live TLASes advance past this frame.
                let target = size.max(32 << 20);
                let _ = self.evict_lru_blases(target, frame);
                return None;
            }
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(
                    used_mb = used_total / (1024 * 1024),
                    cap_mb = max_bytes / (1024 * 1024),
                    cached_blases = self.blases.len(),
                    "hw_bvh: BLAS slab VRAM cap reached; skipping new BLAS allocations"
                );
            });
            return None;
        }
        let res = make_default_uav_buffer(
            &self.device,
            slab_size,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            "victory: hw_bvh blas slab",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let gpu_va = unsafe { res.GetGPUVirtualAddress() };
        let si = self.blas_slabs.len();
        self.blas_slabs.push(BlasSlab {
            res: res.clone(),
            gpu_va,
            used: size,
            size: slab_size,
            free_list: Vec::new(),
        });
        Some((res, gpu_va, si, 0))
    }

    /// Ensures the 3-frame async BLAS compaction postbuild-info readback ring exists.
    fn ensure_compact_ring(&mut self) -> Option<&mut [CompactSlot; 3]> {
        if self.compact_ring.is_none() {
            let mut slots = Vec::with_capacity(3);
            for _ in 0..3 {
                let uav = make_default_uav_buffer(
                    &self.device,
                    COMPACT_BYTES,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    "victory: hw_bvh compact info uav",
                )?;
                let readback = make_cpu_buffer(
                    &self.device,
                    COMPACT_BYTES,
                    D3D12_HEAP_TYPE_READBACK,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    "victory: hw_bvh compact info readback",
                )?;
                slots.push(CompactSlot {
                    uav,
                    readback,
                    entries: Vec::new(),
                    pending: false,
                });
            }
            self.compact_ring = slots.try_into().ok();
        }
        self.compact_ring.as_mut()
    }

    /// Reads back compacted BLAS sizes from 3 frames ago and issues
    /// `CopyRaytracingAccelerationStructure(COMPACT)` for each BLAS that saves
    /// at least 4 KiB, queueing its old uncompacted slice for safe delayed reuse.
    fn drain_compactions(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        slot: usize,
        frame: u64,
    ) {
        if !compact_on() {
            return;
        }
        let (pending, readback, entries) = {
            let Some(ring) = self.compact_ring.as_mut() else {
                return;
            };
            let cslot = &mut ring[slot];
            let p = cslot.pending;
            cslot.pending = false;
            (p, cslot.readback.clone(), std::mem::take(&mut cslot.entries))
        };
        if !pending || entries.is_empty() {
            return;
        }
        let mut sizes: Vec<u64> = Vec::with_capacity(entries.len());
        let range = D3D12_RANGE {
            Begin: 0,
            End: entries.len() * 8,
        };
        // SAFETY: valid READBACK buffer mapped after 3-frame ring latency.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            if readback.Map(0, Some(&range), Some(&mut ptr)).is_ok() {
                let slice = std::slice::from_raw_parts(ptr.cast::<u64>(), entries.len());
                sizes.extend_from_slice(slice);
                let empty = D3D12_RANGE { Begin: 0, End: 0 };
                readback.Unmap(0, Some(&empty));
            }
        }
        let mut any_compacted = false;
        for ((blas_addr, orig_va, orig_size), raw_compact) in entries.into_iter().zip(sizes) {
            let compact_size = align_up(raw_compact.max(256), 256);
            if raw_compact == 0 {
                continue;
            }
            let Some(existing) = self.blases.get(&blas_addr) else {
                continue;
            };
            if existing.gpu_va != orig_va || existing.compacted {
                continue;
            }
            // Always move BLASes out of temporary `temp_slabs` into permanent
            // `blas_slabs` so `temp_slabs` drains cleanly; for non-temp slices,
            // only compact when saving >= 4 KiB.
            if !existing.is_temp && compact_size + 4096 >= orig_size {
                continue;
            }
            let old_buf = existing.blas_buffer.clone();
            let old_is_temp = existing.is_temp;
            let old_slab_idx = existing.slab_idx;
            let old_slab_off = existing.slab_off;
            let Some((c_buf, c_va, c_slab_idx, c_slab_off)) =
                self.alloc_blas_slice(compact_size, frame)
            else {
                break;
            };
            host_list.keep(&old_buf);
            host_list.keep(&c_buf);
            // SAFETY: both `c_va` and `orig_va` are valid BLAS allocations in
            // `RAYTRACING_ACCELERATION_STRUCTURE` state; `orig_va` was built
            // with `ALLOW_COMPACTION` 3+ frames ago.
            unsafe {
                list.CopyRaytracingAccelerationStructure(
                    c_va,
                    orig_va,
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT,
                );
            }
            uav_barrier(list, &c_buf);
            if let Some(b) = self.blases.get_mut(&blas_addr) {
                b.blas_buffer = c_buf;
                b.gpu_va = c_va;
                b.slab_idx = c_slab_idx;
                b.slab_off = c_slab_off;
                b.alloc_size = compact_size;
                b.born_frame = frame;
                b.compacted = true;
                b.is_temp = false;
            }
            self.queue_blas_free(old_is_temp, old_slab_idx, old_slab_off, orig_size, frame);
            self.blas_compacted_count += 1;
            self.blas_saved_bytes = self
                .blas_saved_bytes
                .saturating_add(orig_size.saturating_sub(compact_size));
            any_compacted = true;
        }
        if any_compacted {
            self.blas_table_gen = self.blas_table_gen.wrapping_add(1);
        }
    }

    /// Copies the current frame's emitted postbuild compacted-size info to its
    /// readback buffer for consumption 3 frames later.
    fn flush_compact_queries(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        slot: usize,
    ) {
        if !compact_on() {
            return;
        }
        let Some(ring) = self.compact_ring.as_mut() else {
            return;
        };
        let cslot = &mut ring[slot];
        if cslot.entries.is_empty() {
            return;
        }
        let bytes = (cslot.entries.len() as u64) * 8;
        host_list.keep(&cslot.uav);
        host_list.keep(&cslot.readback);
        transition_barrier(
            list,
            &cslot.uav,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        );
        // SAFETY: valid UAV -> READBACK buffer copy.
        unsafe {
            list.CopyBufferRegion(&cslot.readback, 0, &cslot.uav, 0, bytes);
        }
        transition_barrier(
            list,
            &cslot.uav,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        cslot.pending = true;
    }

    /// Ensures the 3-frame GPU-driven missing-BLAS discovery ring and zero buffer exist.
    fn ensure_miss_ring(&mut self) -> Option<(&mut [MissSlot; 3], &ID3D12Resource)> {
        if self.miss_zero.is_none() {
            let z = make_cpu_buffer(
                &self.device,
                16,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                "victory: hw_bvh miss zero",
            )?;
            // SAFETY: valid 16-byte UPLOAD buffer map and zero-init.
            unsafe {
                let mut ptr = std::ptr::null_mut();
                if z.Map(0, None, Some(&mut ptr)).is_ok() {
                    std::ptr::write_bytes(ptr.cast::<u8>(), 0, 16);
                    z.Unmap(0, None);
                }
            }
            self.miss_zero = Some(z);
        }
        if self.miss_ring.is_none() {
            let mut slots = Vec::with_capacity(3);
            for i in 0..3 {
                let uav = make_default_uav_buffer(
                    &self.device,
                    MISS_BYTES,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    &format!("victory: hw_bvh miss uav {i}"),
                )?;
                let readback = make_cpu_buffer(
                    &self.device,
                    MISS_BYTES,
                    D3D12_HEAP_TYPE_READBACK,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    &format!("victory: hw_bvh miss readback {i}"),
                )?;
                slots.push(MissSlot {
                    uav,
                    readback,
                    pending: false,
                });
            }
            let arr: [MissSlot; 3] = slots.try_into().ok()?;
            self.miss_ring = Some(arr);
        }
        Some((self.miss_ring.as_mut()?, self.miss_zero.as_ref()?))
    }

    /// Direct unified-memory TLAS build (`VICTORY_BVH_IN_PLACE=1`): reads
    /// 128-byte Xbox TLAS instance nodes straight from `tlas_buf + tlas_offset`,
    /// resolves native HW BLAS VAs via `blas_table_va`, and records any missing
    /// `blas_addr_256` entries into `miss_uav_va` (`u1`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_tlas_direct(
        &mut self,
        host_list: &crate::host::HostList,
        list: &ID3D12GraphicsCommandList4,
        tlas_addr: u64,
        tlas_buf: &ID3D12Resource,
        tlas_offset: u64,
        tlas_elem_offset: u32,
        inst_count: u32,
        blas_table_va: u64,
        miss_uav_va: u64,
        frame: u64,
    ) -> Option<(u64, u64)> {
        if inst_count == 0 {
            return None;
        }
        host_list.keep(tlas_buf);
        // SAFETY: valid D3D12 buffer VA.
        let tlas_src_va = unsafe { tlas_buf.GetGPUVirtualAddress() } + tlas_offset;
        let passes = passes(&self.device)?;
        let descs_bytes = u64::from(inst_count) * 64;

        let descs_buf = Self::ensure_scratch(
            &self.device,
            &mut self.instance_descs,
            descs_bytes,
            "victory: hw_bvh instance descs",
        )?;
        host_list.keep(&descs_buf.res);
        transition_barrier(list, &descs_buf.res, descs_buf.state, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        descs_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        let descs_va = unsafe { descs_buf.res.GetGPUVirtualAddress() };

        // Ensure shared `remap_pool` exists and assign a stable slot for this `tlas_addr`.
        let remap_slot = if let Some(existing) = self.tlases.get(&tlas_addr) {
            existing.remap_slot
        } else {
            let s = self.next_tlas_slot % REMAP_TLAS_SLOTS;
            self.next_tlas_slot = self.next_tlas_slot.wrapping_add(1);
            s
        };
        let slot_bias = remap_slot * REMAP_SLOT_BYTES;
        let pool_buf = Self::ensure_scratch(
            &self.device,
            &mut self.remap_pool,
            REMAP_POOL_BYTES,
            "victory: hw_bvh remap pool",
        )?;
        host_list.keep(&pool_buf.res);
        transition_barrier(
            list,
            &pool_buf.res,
            pool_buf.state,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        pool_buf.state = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        // SAFETY: valid D3D12 buffer VA.
        // SAFETY: valid D3D12 buffer VA.
        let pool_va = unsafe { pool_buf.res.GetGPUVirtualAddress() };
        self.remap_pool_va = pool_va;
        let remap_va = pool_va + u64::from(slot_bias);

        let constants = [
            inst_count,
            (BLAS_TABLE_SLOTS - 1) as u32,
            MISS_CAP,
            tlas_elem_offset,
            slot_bias,
            1u32,
        ];
        // SAFETY: valid root signature, PSO, and root descriptors.
        unsafe {
            list.SetComputeRootSignature(&passes.extract_insts_direct.root);
            list.SetPipelineState(&passes.extract_insts_direct.pso);
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, tlas_src_va);
            list.SetComputeRootShaderResourceView(2, blas_table_va);
            list.SetComputeRootUnorderedAccessView(3, descs_va);
            list.SetComputeRootUnorderedAccessView(4, miss_uav_va);
            list.SetComputeRootUnorderedAccessView(5, remap_va);
            list.Dispatch(inst_count.div_ceil(64), 1, 1);
        }

        if filter_boxes()
            && tlas_elem_offset > 64
            && tlas_offset >= u64::from(tlas_elem_offset)
        {
            uav_barrier(list, &descs_buf.res);
            let tlas_base_va = tlas_src_va.wrapping_sub(u64::from(tlas_elem_offset));
            let fconsts = [inst_count, tlas_elem_offset, 64u32, 0u32];
            // SAFETY: valid root signature, PSO, and root descriptors.
            unsafe {
                list.SetComputeRootSignature(&passes.filter_tlas_boxes.root);
                list.SetPipelineState(&passes.filter_tlas_boxes.pso);
                list.SetComputeRoot32BitConstants(0, 4, fconsts.as_ptr().cast(), 0);
                list.SetComputeRootShaderResourceView(1, tlas_base_va);
                list.SetComputeRootUnorderedAccessView(2, descs_va);
                list.Dispatch(1, 1, 1);
            }
        }

        transition_barrier(
            list,
            &pool_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        pool_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

        transition_barrier(
            list,
            &descs_buf.res,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
        );
        descs_buf.state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
            NumDescs: inst_count,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: descs_va,
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }
        let needed_tlas = align_up(prebuild.ResultDataMaxSizeInBytes, 256);
        let grow_tlas = self
            .tlases
            .get(&tlas_addr)
            .is_none_or(|t| t.capacity < needed_tlas);
        if grow_tlas {
            let cap = needed_tlas.next_power_of_two().max(4096);
            let tlas_buffer = make_default_uav_buffer(
                &self.device,
                cap,
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                "victory: hw_bvh tlas",
            )?;
            // SAFETY: valid D3D12 buffer VA.
            let gpu_va = unsafe { tlas_buffer.GetGPUVirtualAddress() };
            if let Some(old) = self.tlases.insert(
                tlas_addr,
                HwTlas {
                    tlas_buffer,
                    gpu_va,
                    capacity: cap,
                    instance_count: inst_count,
                    remap_slot,
                    remap_va,
                    born_frame: frame,
                    last_built_frame: frame,
                },
            ) {
                crate::host::retire_resource(old.tlas_buffer);
            }
        }
        let tlas = self.tlases.get_mut(&tlas_addr)?;
        tlas.instance_count = inst_count;
        tlas.remap_slot = remap_slot;
        tlas.remap_va = remap_va;
        tlas.last_built_frame = frame;
        let tlas_va = tlas.gpu_va;
        host_list.keep(&tlas.tlas_buffer);

        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes,
            "victory: hw_bvh build scratch",
        )?;
        host_list.keep(&scratch.res);
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };

        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: tlas_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid and barriered.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        let tlas_res = &self.tlases.get(&tlas_addr)?.tlas_buffer;
        uav_barrier(list, tlas_res);
        uav_barrier(list, &scratch.res);
        Some((tlas_va, remap_va))
    }

    /// Ensures a valid (empty, 0-instance) native DXR 1.1 TLAS exists so
    /// `SLOT_TLAS` is never bound to a null GPU VA before the first scene TLAS
    /// build runs.
    pub(crate) fn ensure_empty_tlas(&mut self, list: &ID3D12GraphicsCommandList4) -> Option<u64> {
        if let Some(tlas) = &self.tlas {
            return Some(tlas.gpu_va);
        }
        let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD,
            NumDescs: 0,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: 0,
            },
        };
        let mut prebuild = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: valid stack descriptors.
        unsafe {
            self.device5
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut prebuild);
        }
        let cap = align_up(prebuild.ResultDataMaxSizeInBytes.max(256), 256).max(4096);
        let tlas_buffer = make_default_uav_buffer(
            &self.device,
            cap,
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            "victory: hw_bvh empty tlas",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let gpu_va = unsafe { tlas_buffer.GetGPUVirtualAddress() };
        let scratch = Self::ensure_scratch(
            &self.device,
            &mut self.build_scratch,
            prebuild.ScratchDataSizeInBytes.max(256),
            "victory: hw_bvh build scratch",
        )?;
        // SAFETY: valid D3D12 buffer VA.
        let scratch_va = unsafe { scratch.res.GetGPUVirtualAddress() };
        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: gpu_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        // SAFETY: all GPU VAs are valid.
        unsafe {
            list.BuildRaytracingAccelerationStructure(&build_desc, None);
        }
        uav_barrier(list, &tlas_buffer);
        self.tlas = Some(HwTlas {
            tlas_buffer,
            gpu_va,
            capacity: cap,
            instance_count: 0,
            remap_slot: 0,
            remap_va: 0,
            born_frame: 0,
            last_built_frame: 0,
        });
        Some(gpu_va)
    }
}

/// Global HW-BVH manager (lazily initialized when `VICTORY_HW_BVH=1`).
static MANAGER: Mutex<Option<HwBvhManager>> = Mutex::new(None);

/// Returns the current frame's native HW TLAS GPU virtual address when
/// `VICTORY_HW_BVH=1` is enabled and DXR 1.1 is supported. Lazily initializes
/// the manager and ensures a valid TLAS exists on `list` so `SLOT_TLAS` is
/// never null.
/// Returns the GPU virtual address of the shared `SLOT_HW_REMAP` pool (or
/// allocates an empty zeroed pool if none exists yet so `SLOT_HW_REMAP` is
/// never bound to a null GPU VA).
pub(crate) fn current_remap_va(host: &Host, host_list: &crate::host::HostList) -> Option<u64> {
    if !enabled() {
        return None;
    }
    let mut guard = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let mgr = HwBvhManager::new(host)?;
        *guard = Some(mgr);
    }
    let mgr = guard.as_mut()?;
    let pool = HwBvhManager::ensure_scratch(
        &mgr.device,
        &mut mgr.remap_pool,
        REMAP_POOL_BYTES,
        "victory: hw_bvh remap pool",
    )?;
    host_list.keep(&pool.res);
    host_list
        .uses_hw_bvh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: valid D3D12 buffer VA.
    let va = unsafe { pool.res.GetGPUVirtualAddress() };
    mgr.remap_pool_va = va;
    Some(va)
}

pub(crate) fn current_tlas_va(host: &Host, host_list: &crate::host::HostList) -> Option<u64> {
    if !enabled() {
        return None;
    }
    let mut guard = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let mgr = HwBvhManager::new(host)?;
        tracing::info!("hw_bvh: DXR 1.1 hardware BLAS/TLAS manager initialized (VICTORY_HW_BVH=1)");
        *guard = Some(mgr);
    }
    let mgr = guard.as_mut()?;
    if let Some(tlas) = mgr.tlas() {
        host_list.keep(&tlas.tlas_buffer);
        host_list
            .uses_hw_bvh
            .store(true, std::sync::atomic::Ordering::Relaxed);
        return Some(tlas.gpu_va);
    }
    if host_list.is_compute {
        return None;
    }
    let list4: ID3D12GraphicsCommandList4 = host_list.list.cast().ok()?;
    let va = mgr.ensure_empty_tlas(&list4)?;
    if let Some(tlas) = mgr.tlas() {
        host_list.keep(&tlas.tlas_buffer);
    }
    if let Some(s) = &mgr.build_scratch {
        host_list.keep(&s.res);
    }
    host_list
        .uses_hw_bvh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    Some(va)
}

/// Returns the GPU VA of the prebuilt immutable 0-instance `empty_tlas` (so an
/// inactive/disabled TLAS slot in a multi-TLAS `_WithFar` shader cleanly traces
/// zero hits without falling back to another TLAS).
pub(crate) fn empty_tlas_va(host: &Host, host_list: &crate::host::HostList) -> Option<u64> {
    if !enabled() {
        return None;
    }
    let mut guard = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let mgr = HwBvhManager::new(host)?;
        tracing::info!("hw_bvh: DXR 1.1 hardware BLAS/TLAS manager initialized (VICTORY_HW_BVH=1)");
        *guard = Some(mgr);
    }
    let mgr = guard.as_mut()?;
    if let Some(tlas) = &mgr.tlas {
        host_list.keep(&tlas.tlas_buffer);
        host_list
            .uses_hw_bvh
            .store(true, std::sync::atomic::Ordering::Relaxed);
        return Some(tlas.gpu_va);
    }
    None
}

/// Synchronizes up to 4 explicit Xbox TLAS addresses (e.g. Near + Secondary + Far
/// TLASes in `_WithFar` shaders) into native DXR 1.1 TLASes + remap tables.
pub(crate) fn sync_tlas_slots_in_place(
    host: &Host,
    host_list: &crate::host::HostList,
    tlas_addrs: &[u64],
    frame: u64,
) -> ([u64; 4], [u64; 4], bool) {
    let mut tlas_vas = [0u64; 4];
    let mut remap_vas = [0u64; 4];
    let mut any_ran = false;
    for (k, &addr) in tlas_addrs.iter().enumerate().take(4) {
        if addr == 0 {
            continue;
        }
        let (tva, rva, ran) = sync_frame_in_place(host, host_list, &[addr], frame);
        tlas_vas[k] = tva;
        remap_vas[k] = rva;
        any_ran |= ran;
    }
    (tlas_vas, remap_vas, any_ran)
}

/// Called once per frame on the first `Use::Reads` dispatch in `memory.rs` when
/// `VICTORY_HW_BVH=1` and `ArenaPool 0` is active. Incrementally transcodes
/// newly-rehydrated BLASes (up to 16 per frame to avoid streaming hitches) and
/// logs live TLAS discovery.
pub(crate) fn sync_frame(
    host: &Host,
    host_list: &crate::host::HostList,
    arena_pool: &ID3D12Resource,
    target_slot: u32,
    directory_va: u64,
    packed_blases: &[(u64, u64)],
    read_addresses: &[u64],
) {
    if !enabled() {
        return;
    }
    let mut guard = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let Some(mgr) = HwBvhManager::new(host) else {
            return;
        };
        tracing::info!("hw_bvh: DXR 1.1 hardware BLAS/TLAS manager initialized (VICTORY_HW_BVH=1)");
        *guard = Some(mgr);
    }
    let Some(mgr) = guard.as_mut() else {
        return;
    };
    let Ok(list4) = host_list.list.cast::<ID3D12GraphicsCommandList4>() else {
        return;
    };
    // Keep `arena_pool` alive for this command list.
    host_list.keep(arena_pool);
    // SAFETY: valid D3D12 buffer VA.
    let arena_pool_va = unsafe { arena_pool.GetGPUVirtualAddress() };
    let slot = (mgr.frame_tick % 3) as usize;
    mgr.frame_tick = mgr.frame_tick.wrapping_add(1);

    // Step 1: Consume GPU-written 64-byte headers from 3 frames ago (zero GPU stall).
    let mut newly_discovered_blases = Vec::new();
    let mut newly_discovered_tlas = None;
    if let Some(ring) = mgr.ensure_hdr_ring() {
        let hs = &mut ring[slot];
        if !hs.pending.is_empty() {
            let mut buf = vec![0u8; hs.pending.len() * 64];
            // SAFETY: 3-frame-old READBACK buffer; GPU copy has already retired.
            unsafe {
                let mut ptr = std::ptr::null_mut();
                if hs.hdr_readback.Map(0, None, Some(&mut ptr)).is_ok() {
                    std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), buf.as_mut_ptr(), buf.len());
                    hs.hdr_readback.Unmap(0, None);
                }
            }
            for (idx, &(addr, len)) in hs.pending.iter().enumerate() {
                let hdr = &buf[idx * 64..(idx + 1) * 64];
                let version_marks = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let elem_count = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
                let elem_offset = u32::from_le_bytes(hdr[52..56].try_into().unwrap());
                let version = version_marks & 0xFFFF;
                let marks = version_marks >> 16;
                if version != BVH4_VERSION || elem_count == 0 || elem_count > 65536 {
                    continue;
                }
                if (marks & BVH4_MARK_BLAS) != 0 && (marks & BVH4_MARK_PACKED) == 0 {
                    if len == 0 || u64::from(elem_offset) + u64::from(elem_count) * BVH4_NODE_BYTES <= len {
                        newly_discovered_blases.push((addr, len.max(64), elem_count, elem_offset));
                    }
                } else if (marks & BVH4_MARK_BLAS) == 0 {
                    newly_discovered_tlas = Some((addr, elem_count, elem_offset));
                }
            }
            hs.pending.clear();
        }
    }
    for (addr, len, elem_count, elem_offset) in newly_discovered_blases {
        mgr.ready_blases.entry(addr).or_insert((len, elem_count, elem_offset));
    }
    if let Some((tlas_addr, inst_count, elem_offset)) = newly_discovered_tlas {
        let first = mgr.live_tlas.is_none();
        mgr.live_tlas = Some((tlas_addr, inst_count, elem_offset));
        if first {
            tracing::info!(
                tlas_addr = format_args!("{tlas_addr:#x}"),
                inst_count,
                elem_offset,
                ready_blases = mgr.ready_blases.len(),
                cached_blases = mgr.blases.len(),
                "hw_bvh: discovered live GPU Xbox BVH4 TLAS in ArenaPool 0"
            );
        }
    }

    // Step 2: Incrementally build up to 16 newly-discovered unpacked BLASes per frame.
    let to_build: Vec<(u64, u64, u32, u32)> = mgr
        .ready_blases
        .iter()
        .filter(|&(addr, _)| mgr.blas_gpu_va(*addr).is_none())
        .take(16)
        .map(|(&addr, &(len, ec, eo))| (addr, len, ec, eo))
        .collect();
    for (addr, len, elem_count, elem_offset) in to_build {
        let _ = mgr.build_blas_paged(
            host_list,
            &list4,
            addr,
            len,
            1,
            arena_pool_va,
            target_slot,
            directory_va,
            elem_count,
            elem_offset,
        );
    }

    // Step 3: If we have the live TLAS and at least 1 native HW BLAS, build the
    // live frame's native DXR 1.1 HW TLAS on the GPU!
    if let Some((tlas_addr, inst_count, elem_offset)) = mgr.live_tlas
        && !mgr.blases.is_empty()
        && let Some(blas_table_va) = mgr.sync_blas_table(host_list, slot, u64::MAX)
    {
        let _ = mgr.build_tlas_paged(
            host_list,
            &list4,
            tlas_addr,
            elem_offset,
            inst_count,
            arena_pool_va,
            target_slot,
            directory_va,
            blas_table_va,
        );
        if mgr.frame_tick.is_multiple_of(300) {
            tracing::info!(
                cached_blases = mgr.blases.len(),
                ready_blases = mgr.ready_blases.len(),
                inst_count,
                "hw_bvh: live native DXR 1.1 TLAS active"
            );
        }
    }

    // Step 4: Submit next batch (up to 256 addresses) to `BVH4_READ_HEADERS`
    // for async readback 3 frames from now.
    let mut batch: Vec<(u64, u64)> = Vec::with_capacity(HDR_BATCH);
    for &addr in read_addresses {
        if batch.len() >= 32 {
            break;
        }
        if addr >= (1 << 32) && addr.is_multiple_of(256) && !batch.iter().any(|&(a, _)| a == addr) {
            batch.push((addr, 0));
        }
    }
    for &(addr, len) in packed_blases {
        if batch.len() >= HDR_BATCH {
            break;
        }
        if !mgr.ready_blases.contains_key(&addr) && !mgr.blases.contains_key(&addr) {
            batch.push((addr, len));
        }
    }
    if !batch.is_empty()
        && let Some(passes) = passes(&mgr.device)
        && let Some(ring) = mgr.ensure_hdr_ring()
    {
        let hs = &mut ring[slot];
        let count = batch.len() as u32;
        let addr_words: Vec<u64> = batch.iter().map(|&(a, _)| a).collect();
        // SAFETY: valid UPLOAD buffer mapping and copy of `count * 8` bytes.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            if hs.addr_upload.Map(0, None, Some(&mut ptr)).is_ok() {
                std::ptr::copy_nonoverlapping(
                    addr_words.as_ptr().cast::<u8>(),
                    ptr.cast::<u8>(),
                    addr_words.len() * 8,
                );
                hs.addr_upload.Unmap(0, None);
            }
        }
        host_list.keep(&hs.addr_upload);
        host_list.keep(&hs.hdr_uav);
        host_list.keep(&hs.hdr_readback);
        // SAFETY: valid buffer VAs, root signature, PSO, and copy region.
        unsafe {
            let constants = [count, target_slot];
            list4.SetComputeRootSignature(&passes.read_headers.root);
            list4.SetPipelineState(&passes.read_headers.pso);
            list4.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
            list4.SetComputeRootShaderResourceView(1, hs.addr_upload.GetGPUVirtualAddress());
            list4.SetComputeRootShaderResourceView(2, directory_va);
            list4.SetComputeRootUnorderedAccessView(3, hs.hdr_uav.GetGPUVirtualAddress());
            list4.SetComputeRootUnorderedAccessView(4, arena_pool_va);
            list4.Dispatch(count.div_ceil(64), 1, 1);

            transition_barrier(
                &list4,
                &hs.hdr_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list4.CopyBufferRegion(&hs.hdr_readback, 0, &hs.hdr_uav, 0, u64::from(count) * 64);
            transition_barrier(
                &list4,
                &hs.hdr_uav,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
        }
        hs.pending = batch;
    }
}

/// Unified-memory (`VICTORY_BVH_IN_PLACE=1`) per-frame HW-BVH sync: reads the
/// live TLAS header and instance list directly from CPU-readable unified memory
/// (`um.rs`), discovers all active BLASes (both static and dynamic/skinned!),
/// transcodes new BLASes straight from `um::mirror_at(...)`, and rebuilds the
/// native DXR 1.1 TLAS on the RX 9060 XT with zero arena copies or readbacks.
/// Direct unified-memory HW-BVH sync for `VICTORY_BVH_IN_PLACE=1`.
/// Returns `(tlas_gpu_va, recorded_compute)` for the TLAS referenced by `addresses`.
pub(crate) fn sync_frame_in_place(
    host: &Host,
    host_list: &crate::host::HostList,
    addresses: &[u64],
    frame: u64,
) -> (u64, u64, bool) {
    if !enabled() || !host.dxr11_supported() {
        return (0, 0, false);
    }
    let mut guard = MANAGER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let Some(mgr) = HwBvhManager::new(host) else {
            return (0, 0, false);
        };
        tracing::info!("hw_bvh: DXR 1.1 hardware BLAS/TLAS manager initialized (VICTORY_HW_BVH=1)");
        *guard = Some(mgr);
    }
    let Some(mgr) = guard.as_mut() else {
        return (0, 0, false);
    };
    let Ok(list4) = host_list.list.cast::<ID3D12GraphicsCommandList4>() else {
        return (0, 0, false);
    };

    // Step 1: Discover the live TLAS for THIS dispatch from `addresses`.
    let mut found_tlas = None;
    let mut hdr = [0u8; 64];
    let check_tlas_hdr = |addr: u64, hdr: &mut [u8; 64]| -> Option<(u64, u32, u32)> {
        if addr < (1u64 << 32) {
            return None;
        }
        crate::host::copy_mapped(hdr.as_mut_ptr(), addr as *const u8, 64, false);
        let version_marks = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let elem_count = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        let elem_offset = u32::from_le_bytes(hdr[52..56].try_into().unwrap());
        let version = version_marks & 0xFFFF;
        let marks = version_marks >> 16;
        if version == BVH4_VERSION
            && (marks & BVH4_MARK_BLAS) == 0
            && elem_count > 0
            && elem_count <= 65536
        {
            Some((addr, elem_count, elem_offset))
        } else {
            None
        }
    };
    // On `D3D12_COMMAND_LIST_TYPE_COMPUTE` lists (`VICTORY_ASYNC_COMPUTE=1`),
    // never record BLAS/TLAS builds (building mutates `mgr.blases`, `blas_tables`,
    // `miss_ring`, and scratch buffers before `compute_queue` executes, which can
    // race with `self.queue` tracing an uninitialized BLAS/TLAS). Instead, read-only
    // reuse any TLAS already built on `self.queue` (`t.born_frame < frame`).
    if host_list.is_compute {
        for &addr in addresses {
            if let Some(t) = mgr.tlases.get(&addr)
                && t.born_frame < frame
            {
                host_list.keep(&t.tlas_buffer);
                if let Some(pool) = &mgr.remap_pool {
                    host_list.keep(&pool.res);
                }
                host_list
                    .uses_hw_bvh
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return (t.gpu_va, t.remap_va, false);
            }
        }
        return (0, 0, false);
    }

    // Fast path: if any address in `addresses` was already built as a TLAS THIS frame
    // on the same queue type (and its `tlas_buffer` already existed before this frame,
    // so out-of-order `VICTORY_THIN` translation can never trace an uninitialized buffer),
    // reuse it! Always mark `uses_hw_bvh` so cross-queue readers/writers stay synchronized.
    if mgr.dirty_blases.is_empty() {
        for &addr in addresses {
            if mgr.tlas_frame.get(&(addr, host_list.is_compute)) == Some(&frame)
                && let Some(t) = mgr.tlases.get(&addr)
                && t.born_frame < frame
            {
                host_list.keep(&t.tlas_buffer);
                if let Some(pool) = &mgr.remap_pool {
                    host_list.keep(&pool.res);
                }
                host_list
                    .uses_hw_bvh
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return (t.gpu_va, t.remap_va, false);
            }
        }
    }
    for &addr in addresses {
        if let Some(tlas) = check_tlas_hdr(addr, &mut hdr) {
            found_tlas = Some(tlas);
            break;
        }
    }
    let Some((tlas_addr, inst_count, tlas_elem_offset)) = found_tlas else {
        return (0, 0, false);
    };
    let slot = (frame % 3) as usize;
    let first_this_frame = mgr.miss_frame != frame;
    if first_this_frame {
        mgr.miss_frame = frame;
        mgr.last_frame = frame;
        mgr.drain_pending_frees(frame);
        mgr.drain_compactions(host_list, &list4, slot, frame);
    }
    if mgr.live_tlas != Some((tlas_addr, inst_count, tlas_elem_offset)) {
        mgr.live_tlas = Some((tlas_addr, inst_count, tlas_elem_offset));
        static LOGGED_TLAS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if LOGGED_TLAS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            tracing::info!(
                tlas_addr = format_args!("{tlas_addr:#x}"),
                inst_count,
                tlas_elem_offset,
                "hw_bvh: discovered live unified-memory Xbox BVH4 TLAS"
            );
        }
    }

    // Step 2: Drain GPU-discovered missing BLASes from 3 frames ago (CPU RAM
    // read of <= 16 KiB; ZERO WC-VRAM TLAS instance reads!).
    const MAX_BLASES_PER_FRAME: usize = 256;
    let mut missed_addrs: Vec<u32> = Vec::new();
    let Some((miss_ring, miss_zero)) = mgr.ensure_miss_ring() else {
        return (0, 0, false);
    };
    let miss_uav = miss_ring[slot].uav.clone();
    let miss_rb = miss_ring[slot].readback.clone();
    let miss_zero = miss_zero.clone();
    if first_this_frame && miss_ring[slot].pending {
        miss_ring[slot].pending = false;
        let range = D3D12_RANGE {
            Begin: 0,
            End: MISS_BYTES as usize,
        };
        // SAFETY: valid READBACK buffer mapped for CPU read after 3-frame ring latency.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            if miss_rb.Map(0, Some(&range), Some(&mut ptr)).is_ok() {
                let words = std::slice::from_raw_parts(
                    ptr.cast::<u32>(),
                    (MISS_BYTES as usize) / 4,
                );
                let raw_count = words[0];
                mgr.last_miss_count = raw_count;
                let n = (raw_count as usize).min(MISS_CAP as usize);
                missed_addrs.extend_from_slice(&words[1..1 + n]);
                let empty = D3D12_RANGE { Begin: 0, End: 0 };
                miss_rb.Unmap(0, Some(&empty));
            }
        }
    }
    let mut built_this_frame = 0usize;
    mgr.inst_scan_seen.clear();
    for blas_addr_256 in missed_addrs {
        if built_this_frame >= MAX_BLASES_PER_FRAME {
            break;
        }
        if blas_addr_256 == 0 {
            continue;
        }
        let blas_addr = u64::from(blas_addr_256) << 8;
        if mgr.blases.contains_key(&blas_addr) || !mgr.inst_scan_seen.insert(blas_addr) {
            continue;
        }
        crate::host::copy_mapped(hdr.as_mut_ptr(), blas_addr as *const u8, 64, false);
        let version_marks = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let elem_count = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        let elem_offset = u32::from_le_bytes(hdr[52..56].try_into().unwrap());
        let version = version_marks & 0xFFFF;
        let marks = version_marks >> 16;
        if version != BVH4_VERSION
            || (marks & BVH4_MARK_BLAS) == 0
            || (marks & BVH4_MARK_PACKED) != 0
            || elem_count == 0
            || elem_count > 65536
        {
            continue;
        }
        let byte_len = u64::from(elem_count) * BVH4_NODE_BYTES;
        let blas_nodes_addr = blas_addr + u64::from(elem_offset);
        if crate::um::resident(blas_nodes_addr as usize, byte_len as usize)
            && let Some((src_buf, src_off)) = crate::um::mirror_at(blas_nodes_addr, byte_len)
        {
            let opacity = classify_blas_opacity(blas_nodes_addr, elem_count);
            if mgr
                .build_blas_direct(
                    host_list,
                    &list4,
                    blas_addr,
                    u64::from(elem_offset) + byte_len,
                    1,
                    &src_buf,
                    src_off,
                    elem_count,
                    elem_offset,
                    opacity,
                    true,
                    frame,
                )
                .is_some()
            {
                match opacity {
                    BlasOpacity::AllOpaque => mgr.blas_all_opaque += 1,
                    BlasOpacity::AllNonOpaque => mgr.blas_all_non_opaque += 1,
                    BlasOpacity::Mixed => mgr.blas_mixed += 1,
                }
                built_this_frame += 1;
            }
        }
    }
    if dynamic_blases() && !mgr.dirty_blases.is_empty() {
        let dirty: Vec<u64> = mgr.dirty_blases.iter().copied().take(256).collect();
        let mut rebuilt_any = false;
        for blas_addr in dirty {
            mgr.dirty_blases.remove(&blas_addr);
            if !crate::um::resident(blas_addr as usize, 64) {
                continue;
            }
            crate::host::copy_mapped(hdr.as_mut_ptr(), blas_addr as *const u8, 64, false);
            let version_marks = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let elem_count = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
            let elem_offset = u32::from_le_bytes(hdr[52..56].try_into().unwrap());
            let version = version_marks & 0xFFFF;
            let marks = version_marks >> 16;
            if version != BVH4_VERSION
                || (marks & BVH4_MARK_BLAS) == 0
                || (marks & BVH4_MARK_PACKED) != 0
                || elem_count == 0
                || elem_count > 65536
            {
                continue;
            }
            let byte_len = u64::from(elem_count) * BVH4_NODE_BYTES;
            let blas_nodes_addr = blas_addr + u64::from(elem_offset);
            if crate::um::resident(blas_nodes_addr as usize, byte_len as usize)
                && let Some((src_buf, src_off)) = crate::um::mirror_at(blas_nodes_addr, byte_len)
            {
                let opacity = classify_blas_opacity(blas_nodes_addr, elem_count);
                if mgr
                    .build_blas_direct(
                        host_list,
                        &list4,
                        blas_addr,
                        u64::from(elem_offset) + byte_len,
                        frame.max(2),
                        &src_buf,
                        src_off,
                        elem_count,
                        elem_offset,
                        opacity,
                        false,
                        frame,
                    )
                    .is_some()
                {
                    mgr.dynamic_rebuilds += 1;
                    rebuilt_any = true;
                }
            }
        }
        if rebuilt_any {
            // Ensure any TLAS already built earlier in this frame refreshes its
            // BLAS VA pointers if a skinned/dynamic BLAS updated mid-frame.
            mgr.tlas_frame.clear();
        }
    }
    if first_this_frame {
        mgr.flush_compact_queries(host_list, &list4, slot);
    }

    // Step 3: Upload BLAS VA hash table, reset miss_uav counter to 0, build
    // native DXR 1.1 TLAS directly from unified memory, and copy miss_uav to
    // miss_rb for 3 frames from now.
    let inst_bytes = (inst_count as usize) * 128;
    let tlas_nodes_addr = tlas_addr + u64::from(tlas_elem_offset);
    if crate::um::resident(tlas_nodes_addr as usize, inst_bytes)
        && let Some(blas_table_va) = mgr.sync_blas_table(host_list, slot, frame.saturating_sub(1))
        && let Some((tlas_buf, tlas_off)) = crate::um::mirror_at(tlas_nodes_addr, inst_bytes as u64)
    {
        host_list.keep(&miss_uav);
        host_list.keep(&miss_rb);
        host_list.keep(&miss_zero);
        if first_this_frame {
            transition_barrier(
                &list4,
                &miss_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            // SAFETY: valid 4-byte copy from zero UPLOAD buffer to miss_uav[0].
            unsafe {
                list4.CopyBufferRegion(&miss_uav, 0, &miss_zero, 0, 4);
            }
            transition_barrier(
                &list4,
                &miss_uav,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
        }
        // SAFETY: valid D3D12 buffer VA.
        let miss_uav_va = unsafe { miss_uav.GetGPUVirtualAddress() };
        if let Some((tlas_va, remap_va)) = mgr.build_tlas_direct(
            host_list,
            &list4,
            tlas_addr,
            &tlas_buf,
            tlas_off,
            tlas_elem_offset,
            inst_count,
            blas_table_va,
            miss_uav_va,
            frame,
        ) {
            mgr.tlas_frame.insert((tlas_addr, host_list.is_compute), frame);
            host_list
                .uses_hw_bvh
                .store(true, std::sync::atomic::Ordering::Relaxed);
            transition_barrier(
                &list4,
                &miss_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            // SAFETY: valid copy from miss_uav to READBACK buffer.
            unsafe {
                list4.CopyBufferRegion(&miss_rb, 0, &miss_uav, 0, MISS_BYTES);
            }
            transition_barrier(
                &list4,
                &miss_uav,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            if let Some(ring) = mgr.miss_ring.as_mut() {
                ring[slot].pending = true;
            }
            static LOGGED_ACTIVE: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = LOGGED_ACTIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == 0 || n % 120 == 0 {
                let blas_mb: u64 = mgr.blas_slabs.iter().map(|s| s.size).sum::<u64>() / (1024 * 1024);
                let temp_mb: u64 = mgr.temp_slabs.iter().map(|s| s.size).sum::<u64>() / (1024 * 1024);
                let live_blas_mb: u64 =
                    mgr.blases.values().map(|b| b.alloc_size).sum::<u64>() / (1024 * 1024);
                let free_slab_mb: u64 = mgr
                    .blas_slabs
                    .iter()
                    .flat_map(|s| s.free_list.iter().map(|&(_, l)| l))
                    .sum::<u64>()
                    / (1024 * 1024);
                let saved_mb = mgr.blas_saved_bytes / (1024 * 1024);
                tracing::info!(
                    tlas_addr = format_args!("{tlas_addr:#x}"),
                    tlas_va = format_args!("{tlas_va:#x}"),
                    remap_va = format_args!("{remap_va:#x}"),
                    slab0_va = format_args!("{:#x}", mgr.blas_slabs.first().map_or(0, |s| s.gpu_va)),
                    tlases = mgr.tlases.len(),
                    cached_blases = mgr.blases.len(),
                    blas_mb,
                    temp_mb,
                    live_blas_mb,
                    free_slab_mb,
                    compacted = mgr.blas_compacted_count,
                    saved_mb,
                    evicted = mgr.blas_evicted_count,
                    pending_frees = mgr.pending_frees.len(),
                    blas_opaque = mgr.blas_all_opaque,
                    blas_non_opaque = mgr.blas_all_non_opaque,
                    blas_mixed = mgr.blas_mixed,
                    inst_count,
                    missed = mgr.last_miss_count,
                    dyn_rebuilds = mgr.dynamic_rebuilds,
                    "hw_bvh: live native DXR 1.1 TLAS active (unified memory)"
                );
            }
            return (tlas_va, remap_va, true);
        }
    }
    (0, 0, false)
}

/// Marks cached HW BLASes whose header address appears in a compute shader's
/// `addresses`/`written` UAVs as dirty so `sync_frame_in_place` rebuilds them
/// (`VICTORY_HW_BVH_DYNAMIC=1`).
pub(crate) fn mark_written_blases(addresses: &[u64], written: &[u64]) {
    if !enabled() || !dynamic_blases() {
        return;
    }
    if let Some(mgr) = MANAGER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for &addr in addresses.iter().chain(written.iter()) {
            if addr != 0 && mgr.blases.contains_key(&addr) {
                mgr.dirty_blases.insert(addr);
            }
        }
    }
}

/// Invalidates a cached HW BLAS when `memory.rs` marks a packed structure gone.
pub(crate) fn invalidate_blas(blas_addr: u64) {
    if !enabled() {
        return;
    }
    if let Some(mgr) = MANAGER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        mgr.invalidate_blas(blas_addr);
    }
}

/// Invalidates cached HW BLASes overlapping `[at, at + len)` when `memory.rs`
/// releases unmapped pages.
pub(crate) fn invalidate_range(at: u64, len: u64) {
    if !enabled() {
        return;
    }
    if let Some(mgr) = MANAGER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        mgr.invalidate_range(at, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::bvh;
    use victory_shader::emit::rayquery::{PROBE_SPACE, PROBE_TLAS_SLOT, build_probe_shader};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    fn make_test_device() -> Option<ID3D12Device> {
        // SAFETY: standard DXGI + D3D12 device creation for GPU tests.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(idx) {
                idx += 1;
                let adapter: IDXGIAdapter1 = adapter;
                let mut dev: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev).is_ok()
                    && let Some(dev) = dev
                {
                    let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
                    if dev
                        .CheckFeatureSupport(
                            D3D12_FEATURE_D3D12_OPTIONS5,
                            (&raw mut opts).cast(),
                            size_of_val(&opts) as u32,
                        )
                        .is_ok()
                        && opts.RaytracingTier.0 >= D3D12_RAYTRACING_TIER_1_1.0
                    {
                        return Some(dev);
                    }
                }
            }
            None
        }
    }

    fn make_upload_buf(device: &ID3D12Device, bytes: &[u8]) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: (bytes.len() as u64).max(256),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 upload buffer creation and copy.
        unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
                .expect("upload buffer");
            let res = res.unwrap();
            let mut ptr = std::ptr::null_mut();
            res.Map(0, None, Some(&mut ptr)).expect("map upload");
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            res.Unmap(0, None);
            res
        }
    }

    fn make_readback_buf(device: &ID3D12Device, size: u64) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(256),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut res: Option<ID3D12Resource> = None;
        // SAFETY: valid D3D12 readback buffer creation.
        unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res,
                )
                .expect("readback buffer");
        }
        res.unwrap()
    }

    /// Packs a 64-byte Xbox BVH4 triangle node (`[u32; 16]`).
    fn pack_tri_node(verts: &[[f32; 3]], id_word: u32) -> [u32; 16] {
        let mut w = [0u32; 16];
        for (n, v) in verts.iter().enumerate() {
            for (c, x) in v.iter().enumerate() {
                w[3 * n + c] = x.to_bits();
            }
        }
        w[15] = id_word;
        w
    }

    /// Packs a 128-byte Xbox TLAS instance node (`[u32; 32]`).
    fn pack_xbox_instance(transform: [[f32; 4]; 3], instance_id: u32, mask: u8, flags: u8) -> [u32; 32] {
        let mut w = [0u32; 32];
        for (r, row) in transform.iter().enumerate() {
            for (c, &v) in row.iter().enumerate() {
                w[r * 4 + c] = v.to_bits();
            }
        }
        w[12] = (instance_id & 0x00FF_FFFF) | (u32::from(mask) << 24);
        w[13] = u32::from(flags) << 24;
        w
    }

    /// Stage 2 live GPU roundtrip test: builds Xbox BVH4 BLAS (2 triangle nodes,
    /// custom `id` barycentric permutation + inactive slots) & Xbox TLAS (2
    /// instances), transcodes on the GPU via `HwBvhManager`, traces 5 rays with
    /// Stage 1's DXIL SM 6.6 `RayQuery` shader on the RX 9060 XT, and asserts
    /// bit-exact parity against `victory_shader::bvh::intersect` + `prim_remap`.
    #[test]
    fn xbox_bvh4_to_native_tlas_roundtrip() {
        let Some(device) = make_test_device() else {
            eprintln!("skipping hw_bvh GPU test: no DXR 1.1 adapter");
            return;
        };
        let mut mgr = HwBvhManager::from_device(&device).expect("HwBvhManager::from_device");

        // Node 0 at byte offset 0x100 from BLAS header:
        //   5 vertices -> Tri 0 uses [0, 1, 2] with id_0 = 0b00_10_01 (i=1, j=2, first=0)
        //              -> Tri 1 uses [1, 3, 2] with id_1 = 0b00_01_10 (i=2, j=1, first=0 -> swapped barys!)
        //              -> Tri 2 & 3 inactive (id = 0x00 -> NaN triangle, ignored by DXR).
        let node0_verts = [
            [0.0f32, 0.0, 2.0], // v0
            [2.0, 0.0, 2.0],    // v1
            [0.0, 2.0, 2.0],    // v2
            [2.0, 2.0, 4.0],    // v3 (tilted triangle 1: [v1, v3, v2])
            [99.0, 99.0, 99.0], // v4 (unused)
        ];
        let id0 = 0b00_10_01u32; // i=1, j=2 -> V0=v0, V1=v1, V2=v2
        let id1 = 0b00_01_10u32; // i=2, j=1 -> V0=v1, V1=v2, V2=v3 (note swapped!)
        let node0 = pack_tri_node(&node0_verts, id0 | (id1 << 8));

        // Node 1 at byte offset 0x140 from BLAS header:
        //   Tri 0 active at z = 6.0, Tri 1..3 inactive.
        let node1_verts = [
            [-4.0f32, -4.0, 6.0],
            [-2.0, -4.0, 6.0],
            [-4.0, -2.0, 6.0],
        ];
        let node1 = pack_tri_node(&node1_verts, id0);

        let mut blas_words = Vec::new();
        blas_words.extend_from_slice(&node0);
        blas_words.extend_from_slice(&node1);
        let blas_bytes: Vec<u8> = blas_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let xbox_blas_buf = make_upload_buf(&device, &blas_bytes);
        // SAFETY: valid buffer VA.
        let xbox_blas_va = unsafe { xbox_blas_buf.GetGPUVirtualAddress() };

        // Xbox TLAS: 2 instances (128 bytes each):
        //   Instance 0: identity, ID = 0x1234, mask = 0xFF
        //   Instance 1: +10 on X, ID = 0x5678, mask = 0xFF
        let inst0 = pack_xbox_instance(
            [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            0x1234,
            0xFF,
            0,
        );
        let inst1 = pack_xbox_instance(
            [[1.0, 0.0, 0.0, 10.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            0x5678,
            0xFF,
            0,
        );
        let mut tlas_words = Vec::new();
        tlas_words.extend_from_slice(&inst0);
        tlas_words.extend_from_slice(&inst1);
        let tlas_bytes: Vec<u8> = tlas_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let xbox_tlas_buf = make_upload_buf(&device, &tlas_bytes);
        // SAFETY: valid buffer VA.
        let xbox_tlas_va = unsafe { xbox_tlas_buf.GetGPUVirtualAddress() };

        // 5 test rays: [ox, oy, oz, tmin, dx, dy, dz, tmax]
        let rays: [[f32; 8]; 5] = [
            // Ray 0: hits Instance 0, Node 0, Tri 0 at (0.5, 0.25, 2.0) -> t=2.0, u=0.25, v=0.125
            [0.5, 0.25, 0.0, 0.01, 0.0, 0.0, 1.0, 100.0],
            // Ray 1: hits Instance 0, Node 0, Tri 1 (swapped barycentrics!) at (1.5, 1.0, ...)
            [1.5, 1.0, 0.0, 0.01, 0.0, 0.0, 1.0, 100.0],
            // Ray 2: hits Instance 0, Node 1, Tri 0 at (-3.5, -3.5, 6.0) -> t=6.0, prim_idx=4
            [-3.5, -3.5, 0.0, 0.01, 0.0, 0.0, 1.0, 100.0],
            // Ray 3: hits Instance 1 (+10 X), Node 0, Tri 0 at (10.5, 0.25, 2.0) -> inst_id=0x5678
            [10.5, 0.25, 0.0, 0.01, 0.0, 0.0, 1.0, 100.0],
            // Ray 4: misses everything (also tests inactive NaN triangles are ignored)
            [50.0, 50.0, 0.0, 0.01, 0.0, 0.0, 1.0, 100.0],
        ];
        let ray_bytes: Vec<u8> = rays
            .iter()
            .flat_map(|r| r.iter().flat_map(|f| f.to_le_bytes()))
            .collect();
        let rays_buf = make_upload_buf(&device, &ray_bytes);
        // SAFETY: valid buffer VA.
        let rays_va = unsafe { rays_buf.GetGPUVirtualAddress() };

        // Create queue, allocator, list4, fence.
        // SAFETY: standard D3D12 command queue / list / fence setup.
        let (queue, alloc, list, fence, event) = unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .expect("queue");
            let alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("alloc");
            let list: ID3D12GraphicsCommandList4 = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                .expect("list4");
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
            let event = CreateEventW(None, false, false, None).expect("event");
            (queue, alloc, list, fence, event)
        };

        // 1. Build native HW BLAS from Xbox BVH4 triangle nodes (base offset 0x100).
        let node_base_offset = 0x100u32;
        let hw_blas_va = mgr
            .build_blas(&list, 0x1_0000_0000, 0x1000, 1, xbox_blas_va, 0, 2, node_base_offset)
            .expect("build_blas");

        // 2. Upload resolved HW BLAS VAs for the 2 instances and build native HW TLAS.
        let blas_vas: [u64; 2] = [hw_blas_va, hw_blas_va];
        let blas_vas_bytes: Vec<u8> = blas_vas.iter().flat_map(|v| v.to_le_bytes()).collect();
        let blas_vas_buf = make_upload_buf(&device, &blas_vas_bytes);
        // SAFETY: valid buffer VA.
        let blas_vas_va = unsafe { blas_vas_buf.GetGPUVirtualAddress() };
        let hw_tlas_va = mgr
            .build_tlas(&list, xbox_tlas_va, 0, blas_vas_va, 2)
            .expect("build_tlas");

        // 3. Build Stage 1's DXIL SM 6.6 RayQuery probe PSO and trace all 5 rays!
        let probe_dxil = build_probe_shader();
        let out_bytes = 5 * 28u64;
        let out_uav = make_default_uav_buffer(
            &device,
            out_bytes,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            "victory: hw_bvh test out",
        )
        .expect("out_uav");
        let out_rb = make_readback_buf(&device, out_bytes);
        let remap_rb = make_readback_buf(&device, 8 * 4);

        // Root signature:
        //   param 0: Root SRV t<PROBE_TLAS_SLOT>, space PROBE_SPACE (RTAS)
        //   param 1: Root SRV t0, space PROBE_SPACE (rays)
        //   param 2: Root UAV u0, space PROBE_SPACE (results)
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: u32::from(PROBE_TLAS_SLOT),
                        RegisterSpace: PROBE_SPACE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: PROBE_SPACE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: PROBE_SPACE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            ..Default::default()
        };
        // SAFETY: valid root signature, PSO, dispatch, copy, and GPU wait.
        unsafe {
            let mut blob = None;
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
                .expect("serialize probe RS");
            let blob = blob.unwrap();
            let probe_rs: ID3D12RootSignature = device
                .CreateRootSignature(
                    0,
                    std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()),
                )
                .expect("create probe RS");
            let probe_pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&probe_rs),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: probe_dxil.as_ptr().cast(),
                        BytecodeLength: probe_dxil.len(),
                    },
                    ..Default::default()
                })
                .expect("create probe PSO");

            list.SetComputeRootSignature(&probe_rs);
            list.SetPipelineState(&probe_pso);
            list.SetComputeRootShaderResourceView(0, hw_tlas_va);
            list.SetComputeRootShaderResourceView(1, rays_va);
            list.SetComputeRootUnorderedAccessView(2, out_uav.GetGPUVirtualAddress());
            list.Dispatch(1, 1, 1);

            transition_barrier(
                &list,
                &out_uav,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list.CopyBufferRegion(&out_rb, 0, &out_uav, 0, out_bytes);

            // Also read back `prim_remap` to verify exact Xbox node pointers!
            let remap_res = &mgr.get_blas(0x1_0000_0000).unwrap().prim_remap;
            transition_barrier(
                &list,
                remap_res,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            list.CopyBufferRegion(&remap_rb, 0, remap_res, 0, 8 * 4);

            list.Close().expect("close list");
            let base_list: ID3D12CommandList = list.cast().unwrap();
            queue.ExecuteCommandLists(&[Some(base_list)]);
            queue.Signal(&fence, 1).expect("signal");
            fence.SetEventOnCompletion(1, event).expect("set event");
            WaitForSingleObject(event, INFINITE);
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
        let _ = alloc;

        // Read back results: 5 rays x 7 u32s.
        let mut results = [0u32; 35];
        let mut remap = [0u32; 8];
        // SAFETY: GPU work is complete; mapping readback buffers.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            out_rb.Map(0, None, Some(&mut ptr)).expect("map out_rb");
            std::ptr::copy_nonoverlapping(ptr.cast::<u32>(), results.as_mut_ptr(), results.len());
            out_rb.Unmap(0, None);

            let mut rptr = std::ptr::null_mut();
            remap_rb.Map(0, None, Some(&mut rptr)).expect("map remap_rb");
            std::ptr::copy_nonoverlapping(rptr.cast::<u32>(), remap.as_mut_ptr(), remap.len());
            remap_rb.Unmap(0, None);
        }

        // Verify `prim_remap` matches exact Xbox node pointers `(offset >> 3) | k`
        // plus bits `[31:28]` = `(bi << 28) | (bj << 30)` barycentric remap
        // (`id0 = (i=1, j=2)`, `id1 = (i=2, j=1)`).
        assert_eq!(remap[0], ((node_base_offset >> 3) | 0) | (1 << 28) | (2 << 30));
        assert_eq!(remap[1], ((node_base_offset >> 3) | 1) | (2 << 28) | (1 << 30));
        assert_eq!(remap[2], 0xFFFF_FFFF); // inactive
        assert_eq!(remap[3], 0xFFFF_FFFF); // inactive
        assert_eq!(remap[4], (((node_base_offset + 64) >> 3) | 0) | (1 << 28) | (2 << 30));
        assert_eq!(remap[5], 0xFFFF_FFFF);

        // Helper to compare a ray hit against `victory_shader::bvh::intersect` CPU reference.
        let check_hit = |ray_idx: usize, node: &[u32; 16], tri_k: u32, want_inst: u32, want_prim: u32, origin_shift_x: f32| {
            let r = &results[ray_idx * 7..(ray_idx + 1) * 7];
            let status = r[0];
            let got_t = f32::from_bits(r[1]);
            let raw_u = f32::from_bits(r[2]);
            let raw_v = f32::from_bits(r[3]);
            let w = [1.0 - raw_u - raw_v, raw_u, raw_v];
            let bi = ((remap[want_prim as usize] >> 28) & 3) as usize;
            let bj = ((remap[want_prim as usize] >> 30) & 3) as usize;
            let got_u = w[bi];
            let got_v = w[bj];
            let got_inst = r[4];
            let got_prim = r[5];
            // Exact node-order triangle emission preserves native hardware FrontFace directly!
            let got_ff = r[6] != 0;

            let mut words28 = [0u32; 28];
            words28[..16].copy_from_slice(node);
            let ray = bvh::Ray::new(
                [rays[ray_idx][0] - origin_shift_x, rays[ray_idx][1], rays[ray_idx][2]],
                [rays[ray_idx][4], rays[ray_idx][5], rays[ray_idx][6]],
                rays[ray_idx][7],
            );
            let ref_out = bvh::intersect(&words28, tri_k, &ray, false).map(f32::from_bits);
            let ref_t = ref_out[0] / ref_out[1];
            let ref_u = ref_out[2] / ref_out[1];
            let ref_v = ref_out[3] / ref_out[1];
            let ref_ff = ref_out[1] > 0.0;

            assert_eq!(status, 1, "ray {ray_idx}: expected COMMITTED_TRIANGLE_HIT");
            assert_eq!(got_inst, want_inst, "ray {ray_idx}: instance_id");
            assert_eq!(got_prim, want_prim, "ray {ray_idx}: prim_idx");
            assert_eq!(
                got_ff, ref_ff,
                "ray {ray_idx}: front_face mismatch (got={got_ff}, ref_det={})",
                ref_out[1]
            );
            assert!((got_t - ref_t).abs() < 1e-4, "ray {ray_idx}: t got={got_t} ref={ref_t}");
            assert!((got_u - ref_u).abs() < 1e-4, "ray {ray_idx}: u got={got_u} ref={ref_u}");
            assert!((got_v - ref_v).abs() < 1e-4, "ray {ray_idx}: v got={got_v} ref={ref_v}");
        };

        check_hit(0, &node0, 0, 0x1234, 0, 0.0);
        check_hit(1, &node0, 1, 0x1234, 1, 0.0); // swapped barycentrics!
        check_hit(2, &node1, 0, 0x1234, 4, 0.0);
        check_hit(3, &node0, 0, 0x5678, 0, 10.0);

        // Ray 4 must miss.
        assert_eq!(results[4 * 7], 0, "ray 4: expected COMMITTED_NOTHING (miss)");

        // Verify invalidation evicts cleanly.
        mgr.invalidate_range(0x1_0000_0000, 0x1000);
        assert!(mgr.blas_gpu_va(0x1_0000_0000).is_none());
    }
}
