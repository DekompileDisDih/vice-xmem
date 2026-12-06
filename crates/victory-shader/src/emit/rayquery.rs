//! DXIL SM 6.6 `RayQuery` (`TraceRayInline`) emission helpers for Stage 1 of
//! Hardware Ray Tracing (`VICTORY_HW_BVH=1`).
//!
//! All opcodes and function names follow the public DXIL 1.5/1.6 specification
//! (`dx.op.allocateRayQuery` = 178 through `dx.op.rayQuery_StateVector` /
//! `dx.op.rayQuery_StateScalar`) and are validated against Microsoft `dxil.dll`
//! and executed on live DXR 1.1 hardware in `rayquery_tests.rs`.

#![allow(dead_code)] // Stage 1 infrastructure; wired into traversal lifter in Stage 3.

use super::bitcode::{Attr, V};
use super::shader::{Shader, flags};

/// DXIL `RayQuery` opcodes (SM 6.5 / 6.6).
pub(crate) mod op {
    pub const ALLOCATE_RAY_QUERY: u32 = 178;
    pub const TRACE_RAY_INLINE: u32 = 179;
    pub const PROCEED: u32 = 180;
    pub const ABORT: u32 = 181;
    pub const COMMIT_NON_OPAQUE_TRIANGLE_HIT: u32 = 182;
    pub const COMMITTED_STATUS: u32 = 184;
    pub const CANDIDATE_TYPE: u32 = 185;
    pub const CANDIDATE_TRIANGLE_FRONT_FACE: u32 = 191;
    pub const COMMITTED_TRIANGLE_FRONT_FACE: u32 = 192;
    pub const CANDIDATE_TRIANGLE_BARYCENTRICS: u32 = 193;
    pub const COMMITTED_TRIANGLE_BARYCENTRICS: u32 = 194;
    pub const CANDIDATE_TRIANGLE_RAY_T: u32 = 199;
    pub const COMMITTED_RAY_T: u32 = 200;
    pub const CANDIDATE_INSTANCE_INDEX: u32 = 201;
    pub const CANDIDATE_INSTANCE_ID: u32 = 202;
    pub const CANDIDATE_GEOMETRY_INDEX: u32 = 203;
    pub const CANDIDATE_PRIMITIVE_INDEX: u32 = 204;
    pub const COMMITTED_INSTANCE_INDEX: u32 = 207;
    pub const COMMITTED_INSTANCE_ID: u32 = 208;
    pub const COMMITTED_GEOMETRY_INDEX: u32 = 209;
    pub const COMMITTED_PRIMITIVE_INDEX: u32 = 210;
}

/// DXR `RAY_FLAG_*` constants.
pub(crate) mod ray_flags {
    pub const NONE: u32 = 0;
    pub const FORCE_OPAQUE: u32 = 0x01;
    pub const FORCE_NON_OPAQUE: u32 = 0x02;
    pub const ACCEPT_FIRST_HIT_AND_END_SEARCH: u32 = 0x04;
    pub const SKIP_CLOSEST_HIT_SHADER: u32 = 0x08;
    pub const CULL_BACK_FACING_TRIANGLES: u32 = 0x10;
    pub const CULL_FRONT_FACING_TRIANGLES: u32 = 0x20;
    pub const CULL_OPAQUE: u32 = 0x40;
    pub const CULL_NON_OPAQUE: u32 = 0x80;
}

impl Shader {
    /// Allocates a DXIL `RayQuery` object (`dx.op.allocateRayQuery`, op 178),
    /// returning its `i32` handle.
    pub(crate) fn allocate_ray_query(&mut self, block: usize, const_ray_flags: u32) -> V {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        let flags_val = self.m.i32(const_ray_flags);
        self.op(
            block,
            "allocateRayQuery",
            Attr::NoUnwind,
            self.t.i32,
            op::ALLOCATE_RAY_QUERY,
            &[flags_val],
        )
    }

    /// Starts an inline ray trace (`dx.op.rayQuery_TraceRayInline`, op 179).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ray_query_trace_inline(
        &mut self,
        block: usize,
        rq: V,
        tlas: V,
        ray_flags: V,
        instance_mask: V,
        origin: [V; 3],
        t_min: V,
        dir: [V; 3],
        t_max: V,
    ) {
        self.flags |= flags::RAYTRACING_TIER_1_1;
        self.op(
            block,
            "rayQuery_TraceRayInline",
            Attr::NoUnwind,
            self.t.void,
            op::TRACE_RAY_INLINE,
            &[
                rq,
                tlas,
                ray_flags,
                instance_mask,
                origin[0],
                origin[1],
                origin[2],
                t_min,
                dir[0],
                dir[1],
                dir[2],
                t_max,
            ],
        );
    }

    /// Advances inline ray traversal (`dx.op.rayQuery_Proceed.i1`, op 180) -> `i1`.
    pub(crate) fn ray_query_proceed(&mut self, block: usize, rq: V) -> V {
        self.op(
            block,
            "rayQuery_Proceed.i1",
            Attr::NoUnwind,
            self.t.i1,
            op::PROCEED,
            &[rq],
        )
    }

    /// Aborts inline ray traversal (`dx.op.rayQuery_Abort`, op 181).
    pub(crate) fn ray_query_abort(&mut self, block: usize, rq: V) {
        self.op(
            block,
            "rayQuery_Abort",
            Attr::NoUnwind,
            self.t.void,
            op::ABORT,
            &[rq],
        );
    }

    /// Commits a non-opaque candidate triangle hit (`op 182`).
    pub(crate) fn ray_query_commit_non_opaque_triangle(&mut self, block: usize, rq: V) {
        self.op(
            block,
            "rayQuery_CommitNonOpaqueTriangleHit",
            Attr::NoUnwind,
            self.t.void,
            op::COMMIT_NON_OPAQUE_TRIANGLE_HIT,
            &[rq],
        );
    }

    /// Queries an `i32` scalar state from a `RayQuery` (`dx.op.rayQuery_StateScalar.i32`).
    pub(crate) fn ray_query_state_i32(&mut self, block: usize, opcode: u32, rq: V) -> V {
        self.op(
            block,
            "rayQuery_StateScalar.i32",
            Attr::ReadOnly,
            self.t.i32,
            opcode,
            &[rq],
        )
    }

    /// Queries an `i1` scalar state from a `RayQuery` (`dx.op.rayQuery_StateScalar.i1`).
    pub(crate) fn ray_query_state_i1(&mut self, block: usize, opcode: u32, rq: V) -> V {
        self.op(
            block,
            "rayQuery_StateScalar.i1",
            Attr::ReadOnly,
            self.t.i1,
            opcode,
            &[rq],
        )
    }

    /// Queries an `f32` scalar state from a `RayQuery` (`dx.op.rayQuery_StateScalar.f32`).
    pub(crate) fn ray_query_state_f32(&mut self, block: usize, opcode: u32, rq: V) -> V {
        self.op(
            block,
            "rayQuery_StateScalar.f32",
            Attr::ReadOnly,
            self.t.f32,
            opcode,
            &[rq],
        )
    }

    /// Queries an `f32` vector component from a `RayQuery` (`dx.op.rayQuery_StateVector.f32`).
    pub(crate) fn ray_query_state_vec_f32(&mut self, block: usize, opcode: u32, rq: V, comp: u8) -> V {
        let c = self.m.i8(comp);
        self.op(
            block,
            "rayQuery_StateVector.f32",
            Attr::ReadOnly,
            self.t.f32,
            opcode,
            &[rq, c],
        )
    }

    /// Committed hit status (`0 = NOTHING`, `1 = TRIANGLE_HIT`, `2 = PROCEDURAL_HIT`).
    pub(crate) fn ray_query_committed_status(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::COMMITTED_STATUS, rq)
    }

    /// Committed hit ray distance `t` (`f32`).
    pub(crate) fn ray_query_committed_t(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_f32(block, op::COMMITTED_RAY_T, rq)
    }

    /// Committed hit triangle barycentrics `(u, v)` (`[f32; 2]`).
    pub(crate) fn ray_query_committed_barycentrics(&mut self, block: usize, rq: V) -> [V; 2] {
        [
            self.ray_query_state_vec_f32(block, op::COMMITTED_TRIANGLE_BARYCENTRICS, rq, 0),
            self.ray_query_state_vec_f32(block, op::COMMITTED_TRIANGLE_BARYCENTRICS, rq, 1),
        ]
    }

    /// Committed hit `InstanceIndex` (`i32`).
    pub(crate) fn ray_query_committed_instance_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::COMMITTED_INSTANCE_INDEX, rq)
    }

    /// Committed hit `InstanceID` (`i32`).
    pub(crate) fn ray_query_committed_instance_id(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::COMMITTED_INSTANCE_ID, rq)
    }

    /// Committed hit `GeometryIndex` (`i32`).
    pub(crate) fn ray_query_committed_geometry_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::COMMITTED_GEOMETRY_INDEX, rq)
    }

    /// Committed hit `PrimitiveIndex` (`i32`).
    pub(crate) fn ray_query_committed_primitive_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::COMMITTED_PRIMITIVE_INDEX, rq)
    }

    /// Committed hit `FrontFace` (`i1`).
    pub(crate) fn ray_query_committed_front_face(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i1(block, op::COMMITTED_TRIANGLE_FRONT_FACE, rq)
    }

    /// Candidate type (`0 = NON_OPAQUE_TRIANGLE`, `1 = PROCEDURAL_PRIMITIVE`).
    pub(crate) fn ray_query_candidate_type(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::CANDIDATE_TYPE, rq)
    }

    /// Candidate triangle ray distance `t` (`f32`).
    pub(crate) fn ray_query_candidate_t(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_f32(block, op::CANDIDATE_TRIANGLE_RAY_T, rq)
    }

    /// Candidate triangle barycentrics `(u, v)` (`[f32; 2]`).
    pub(crate) fn ray_query_candidate_barycentrics(&mut self, block: usize, rq: V) -> [V; 2] {
        [
            self.ray_query_state_vec_f32(block, op::CANDIDATE_TRIANGLE_BARYCENTRICS, rq, 0),
            self.ray_query_state_vec_f32(block, op::CANDIDATE_TRIANGLE_BARYCENTRICS, rq, 1),
        ]
    }

    /// Candidate triangle `InstanceIndex` (`i32`).
    pub(crate) fn ray_query_candidate_instance_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::CANDIDATE_INSTANCE_INDEX, rq)
    }

    /// Candidate triangle `InstanceID` (`i32`).
    pub(crate) fn ray_query_candidate_instance_id(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::CANDIDATE_INSTANCE_ID, rq)
    }

    /// Candidate triangle `GeometryIndex` (`i32`).
    pub(crate) fn ray_query_candidate_geometry_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::CANDIDATE_GEOMETRY_INDEX, rq)
    }

    /// Candidate triangle `PrimitiveIndex` (`i32`).
    pub(crate) fn ray_query_candidate_primitive_index(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i32(block, op::CANDIDATE_PRIMITIVE_INDEX, rq)
    }

    /// Candidate triangle `FrontFace` (`i1`).
    pub(crate) fn ray_query_candidate_front_face(&mut self, block: usize, rq: V) -> V {
        self.ray_query_state_i1(block, op::CANDIDATE_TRIANGLE_FRONT_FACE, rq)
    }
}

/// Root SRV slot for the TLAS in [`build_probe_shader`].
pub const PROBE_TLAS_SLOT: u8 = super::shader::SLOT_TLAS;
/// Register space used by [`build_probe_shader`] (`ROOT_CBV_SPACE`).
pub const PROBE_SPACE: u32 = super::shader::ROOT_CBV_SPACE;

/// Emits a DXIL SM 6.6 compute shader (`numthreads(64, 1, 1)`) that reads one
/// ray per lane from root SRV `t0, space 1` (8 `f32`s = 32 bytes:
/// `[ox, oy, oz, tmin, dx, dy, dz, tmax]`), traces it against root RTAS
/// `t<PROBE_TLAS_SLOT>, space 1` (`FORCE_OPAQUE`, mask `0xFF`), and writes
/// 7 `u32`s (28 bytes) per lane to root UAV `u0, space 1`:
/// `[status, t_bits, u_bits, v_bits, instance_id, prim_idx, front_face]`.
pub fn build_probe_shader() -> Vec<u8> {
    use super::bitcode::{Bin, Cast, Term};
    use super::shader::SLOT_TLAS;

    let mut s = Shader::new(false);
    s.threads = Some([64, 1, 1]);
    let entry = s.entry;

    let tlas = s.root_rtas_handle(SLOT_TLAS);
    let rays = s.root_srv_handle(0);
    let out = s.root_uav_handle(0);

    let zero = s.m.i32(0);
    let tid = s.op(entry, "threadId.i32", Attr::ReadNone, s.t.i32, 93, &[zero]);

    // Load 8 floats (2 x rawBufferLoad.f32 of 4 floats) from `rays` at `tid * 32`.
    let k32 = s.m.i32(32);
    let k16 = s.m.i32(16);
    let ray_base = s.m.bin(entry, Bin::Mul, tid, k32);
    let ray_base2 = s.m.bin(entry, Bin::Add, ray_base, k16);
    let iu = s.m.undef(s.t.i32);
    let align = s.m.i32(4);
    let m4 = s.m.i8(0xF);
    let m3 = s.m.i8(0x7);

    let r0 = s.op(
        entry,
        "rawBufferLoad.i32",
        Attr::ReadOnly,
        s.t.res_ret,
        139,
        &[rays, ray_base, iu, m4, align],
    );
    let ox_i = s.m.extract(entry, r0, 0);
    let oy_i = s.m.extract(entry, r0, 1);
    let oz_i = s.m.extract(entry, r0, 2);
    let tmin_i = s.m.extract(entry, r0, 3);
    let ox = s.m.cast(entry, Cast::Bitcast, ox_i, s.t.f32);
    let oy = s.m.cast(entry, Cast::Bitcast, oy_i, s.t.f32);
    let oz = s.m.cast(entry, Cast::Bitcast, oz_i, s.t.f32);
    let tmin = s.m.cast(entry, Cast::Bitcast, tmin_i, s.t.f32);

    let r1 = s.op(
        entry,
        "rawBufferLoad.i32",
        Attr::ReadOnly,
        s.t.res_ret,
        139,
        &[rays, ray_base2, iu, m4, align],
    );
    let dx_i = s.m.extract(entry, r1, 0);
    let dy_i = s.m.extract(entry, r1, 1);
    let dz_i = s.m.extract(entry, r1, 2);
    let tmax_i = s.m.extract(entry, r1, 3);
    let dx = s.m.cast(entry, Cast::Bitcast, dx_i, s.t.f32);
    let dy = s.m.cast(entry, Cast::Bitcast, dy_i, s.t.f32);
    let dz = s.m.cast(entry, Cast::Bitcast, dz_i, s.t.f32);
    let tmax = s.m.cast(entry, Cast::Bitcast, tmax_i, s.t.f32);

    let rq = s.allocate_ray_query(entry, ray_flags::FORCE_OPAQUE);
    let rf = s.m.i32(ray_flags::FORCE_OPAQUE);
    let mask = s.m.i32(0xFF);
    s.ray_query_trace_inline(entry, rq, tlas, rf, mask, [ox, oy, oz], tmin, [dx, dy, dz], tmax);

    let loop_bb = s.m.new_block();
    let done_bb = s.m.new_block();
    s.m.terminate(entry, Term::Br(loop_bb));

    let more = s.ray_query_proceed(loop_bb, rq);
    s.m.terminate(loop_bb, Term::CondBr(more, loop_bb, done_bb));

    let status = s.ray_query_committed_status(done_bb, rq);
    let t_val = s.ray_query_committed_t(done_bb, rq);
    let [u_val, v_val] = s.ray_query_committed_barycentrics(done_bb, rq);
    let inst_id = s.ray_query_committed_instance_id(done_bb, rq);
    let prim_idx = s.ray_query_committed_primitive_index(done_bb, rq);
    let ff_i1 = s.ray_query_committed_front_face(done_bb, rq);
    let ff = s.m.cast(done_bb, Cast::ZExt, ff_i1, s.t.i32);

    let t_bits = s.m.cast(done_bb, Cast::Bitcast, t_val, s.t.i32);
    let u_bits = s.m.cast(done_bb, Cast::Bitcast, u_val, s.t.i32);
    let v_bits = s.m.cast(done_bb, Cast::Bitcast, v_val, s.t.i32);

    let k28 = s.m.i32(28);
    let out_base = s.m.bin(done_bb, Bin::Mul, tid, k28);
    let out_base2 = s.m.bin(done_bb, Bin::Add, out_base, k16);
    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, out_base, iu, status, t_bits, u_bits, v_bits, m4, align],
    );
    s.op(
        done_bb,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[out, out_base2, iu, inst_id, prim_idx, ff, iu, m3, align],
    );
    s.m.terminate(done_bb, Term::Ret);
    s.finish()
}
