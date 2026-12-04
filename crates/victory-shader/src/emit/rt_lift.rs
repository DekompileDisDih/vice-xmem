//! Stage 3 of Hardware Ray Tracing (`VICTORY_HW_BVH=1`): opaque RT traversal
//! loop lifter (`image_bvh*_intersect_ray` loop -> DXIL SM 6.6 `RayQuery`).
//!
//! When `VICTORY_HW_BVH=1` is set, [`detect`] scans a program's natural loops
//! for inline BVH4 traversal loops around `image_bvh64_intersect_ray` (or
//! `image_bvh_intersect_ray`). Matched opaque loops are lowered directly to
//! `dx.op.allocateRayQuery` + `rayQuery_TraceRayInline` + `rayQuery_Proceed`
//! against root RTAS `t<SLOT_TLAS>, space 1` so ray traversal runs on hardware
//! RT cores. Any loop with alpha-test texture sampling, escaping side effects,
//! or unclassified live-out values is left untouched on the software
//! [`super::intersect`] path.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::super::bitcode::{Cast, Term, V};
use super::super::rayquery::ray_flags;
use super::super::shader::SLOT_TLAS;
use super::{Lower, Stop, Val};
use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Program, Reg, Value};

#[cfg(test)]
thread_local! {
    static TEST_HW_BVH: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static TEST_HW_BVH_ALPHA: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Enable hardware ray-tracing traversal-loop lifting to DXIL SM 6.6 `RayQuery`
/// (`VICTORY_HW_BVH=1`, off by default). Keyed in `victory-gpu`'s shader cache.
pub fn hw_bvh() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_HW_BVH.with(|c| c.get()) {
        return v;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH").is_some_and(|v| v == "1"))
}

/// Enable DXR 1.1 `RayQuery::Proceed()` lifting for alpha-tested (`InlineAHS`)
/// BVH traversal loops (`VICTORY_HW_BVH_ALPHA=1`, off by default; requires
/// `VICTORY_HW_BVH=1`). Keyed in `victory-gpu`'s shader cache.
pub fn hw_bvh_alpha() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_HW_BVH_ALPHA.with(|c| c.get()) {
        return v;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_ALPHA").is_some_and(|v| v == "1"))
}

#[cfg(test)]
pub(crate) fn with_hw_bvh<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_HW_BVH.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_HW_BVH.with(|c| c.replace(Some(on)));
    let _guard = Reset(prev);
    f()
}

#[cfg(test)]
pub(crate) fn with_hw_bvh_alpha<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_HW_BVH_ALPHA.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_HW_BVH_ALPHA.with(|c| c.replace(Some(on)));
    let _guard = Reset(prev);
    f()
}

/// Which `RayQuery` committed-hit result a loop-live-out SSA value represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // InstanceId/PrimitiveIndex wired as instance-load patterns expand.
pub(crate) enum OutputKind {
    /// Committed hit status (`0` = miss, `1` = triangle hit).
    Status,
    /// Committed hit status mask (`0` = miss, `0xFFFF_FFFF` = triangle hit).
    StatusMask,
    /// Committed ray distance `t` (or `tmax` on miss).
    HitT,
    /// Committed triangle barycentric `u` (`0.0` on miss).
    BaryU,
    /// Committed triangle barycentric `v` (`0.0` on miss).
    BaryV,
    /// Committed triangle hit kind (`254` = front face, `255` = back face, `0` on miss).
    HitKind,
    /// Committed Xbox TLAS instance node pointer (`((inst_byte_off >> 3) | 6)`, `0` on miss),
    /// reconstructed via `SLOT_HW_REMAP[CommittedInstanceIndex()].x`.
    InstNodePtr,
    /// Committed Xbox BLAS triangle node pointer (`((tri_byte_off >> 3) | k)`, `0` on miss),
    /// reconstructed via `SLOT_HW_REMAP[prim_remap_off + CommittedPrimitiveIndex() * 4]`.
    TriNodePtr,
    /// Committed `InstanceID` (`0` on miss).
    InstanceId,
    /// Committed `PrimitiveIndex` (`0` on miss).
    PrimitiveIndex,
    /// Committed `FrontFace` (`0` or `1`).
    FrontFace,
    /// Loop-invariant / pass-through value from outside `body`.
    PassThrough(Value),
    /// Constant 32-bit literal/inline value (e.g. `v_mov_b32 v, const`).
    Const(u32),
}

/// Which DXR 1.1 `Candidate*` value an `InlineAHS` input SSA value represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandInput {
    /// `CandidateTriangleRayT()`.
    HitT,
    /// `CandidateTriangleBarycentrics().x`.
    BaryU,
    /// `CandidateTriangleBarycentrics().y`.
    BaryV,
    /// `CandidateTriangleFrontFace() ? 254 : 255`.
    HitKind,
    /// `SLOT_HW_REMAP[CandidateInstanceIndex()].x`.
    InstNodePtr,
    /// `SLOT_HW_REMAP[prim_rel_off + CandidatePrimitiveIndex() * 4]`.
    TriNodePtr,
    /// Loop-invariant value from outside `body`.
    PassThrough(Value),
    /// Constant 32-bit bits (also used for `old_*` sentinel `-1.0f = 0xBF80_0000`
    /// or dead/inactive `0` values).
    Const(u32),
}

/// A single step rematerialized in `ahs_setup_bb` before entering `ahs.entry`.
#[derive(Debug, Clone)]
pub(crate) enum PrologueStep {
    /// Rematerialize a pure ALU instruction `(block, inst_idx)` from `body \ blocks`.
    Inst(usize, usize),
    /// Bind a loop-carried `phi` value `dst` to its unique resolved leaf `src`.
    Alias(Value, Value),
}

/// A matched single-entry single-exit `InlineAHS` region inside an alpha-tested
/// BVH traversal loop, lowered inside `while (RayQuery::Proceed())`.
#[derive(Debug, Clone)]
pub(crate) struct InlineAhsRegion {
    /// Entry IR block of the SESE InlineAHS region inside `body`.
    pub entry: usize,
    /// Post-AHS merge IR block inside `body` (outside `blocks`).
    pub merge: usize,
    /// IR blocks belonging to the InlineAHS region in RPO order.
    pub blocks: Vec<usize>,
    /// Candidate inputs (values defined in `body \ blocks` and read inside `blocks`
    /// or `prologue_steps`).
    pub inputs: Vec<(Value, CandInput)>,
    /// Pure ALU instructions and loop-carried phi aliases from `body \ blocks`
    /// (in dependency order) that derive AHS inputs (e.g. 64-bit instance-node
    /// address from `InstNodePtr`) and are rematerialized in `ahs_setup_bb`.
    pub prologue_steps: Vec<PrologueStep>,
    /// Incoming `(pred_block_in_ahs, value)` pairs at `merge` for the commit probe.
    pub probe_incoming: Vec<(usize, Value)>,
    /// Sentinel bit pattern written to `old_hit_t` (`-1.0f = 0xBF80_0000`) or
    /// `0` for boolean-returning AHS blocks.
    /// If the merged probe value != `sentinel`, AHS accepted -> `CommitNonOpaqueTriangleHit()`.
    pub sentinel: u32,
}

/// A matched RT traversal loop ready to be lowered to DXIL `RayQuery`.
#[derive(Debug, Clone)]
#[allow(dead_code)] // Diagnostic/CFG metadata kept for future loop-lifting passes.
pub(crate) struct RtLoop {
    /// Loop header IR block index.
    pub header: usize,
    /// Unique outside-loop predecessor of `header`.
    pub preheader: usize,
    /// Unique outside-loop successor exited to when traversal finishes.
    pub exit: usize,
    /// All IR blocks belonging to the natural loop (including `header`).
    pub body: HashSet<usize>,
    /// World-space ray origin `[ox, oy, oz]` (values defined outside `body`).
    pub origin: [Value; 3],
    /// World-space ray direction `[dx, dy, dz]` (values defined outside `body`).
    pub direction: [Value; 3],
    /// Initial ray `tmax` / extent (value defined outside `body`).
    pub tmax: Value,
    /// Optional `tmin` (defaults to `0.0` if `None`).
    pub tmin: Option<Value>,
    /// Optional instance mask (defaults to `0xFF` if `None`).
    pub mask: Option<Value>,
    /// True if a triangle hit terminates traversal immediately (shadow/any-hit ray).
    pub any_hit: bool,
    /// Optional `InlineAHS` region for alpha-tested loops (`VICTORY_HW_BVH_ALPHA=1`).
    pub ahs: Option<InlineAhsRegion>,
    /// Every SSA value defined in `body` (including `header.phis`) that is read
    /// outside `body`, mapped to its `RayQuery` committed-hit output.
    pub outputs: Vec<(Value, OutputKind)>,
}

/// Result of scanning a [`Program`] for liftable RT traversal loops.
#[derive(Debug, Default)]
pub(crate) struct LiftedLoops {
    /// `header -> RtLoop`.
    pub by_header: HashMap<usize, RtLoop>,
    /// Interior blocks (excluding `header`) that should be skipped during lowering.
    pub skipped: HashSet<usize>,
}

/// Computes dominator sets for reachable blocks of `p` (entry = block 0).
fn dominators(p: &Program) -> Vec<Option<HashSet<usize>>> {
    let n = p.blocks.len();
    let mut reachable = vec![false; n];
    let mut stack = vec![0usize];
    reachable[0] = true;
    while let Some(b) = stack.pop() {
        for s in p.blocks[b].exit.successors() {
            if s < n && !reachable[s] {
                reachable[s] = true;
                stack.push(s);
            }
        }
    }
    let all: HashSet<usize> = (0..n).filter(|&b| reachable[b]).collect();
    let mut dom: Vec<Option<HashSet<usize>>> = vec![None; n];
    dom[0] = Some(HashSet::from([0]));
    for b in 1..n {
        if reachable[b] {
            dom[b] = Some(all.clone());
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            if !reachable[b] {
                continue;
            }
            let mut next: Option<HashSet<usize>> = None;
            for &pred in &p.blocks[b].preds {
                if !reachable[pred] {
                    continue;
                }
                let Some(pd) = &dom[pred] else { continue };
                next = Some(match next {
                    None => pd.clone(),
                    Some(cur) => cur.intersection(pd).copied().collect(),
                });
            }
            if let Some(mut s) = next {
                s.insert(b);
                if dom[b].as_ref() != Some(&s) {
                    dom[b] = Some(s);
                    changed = true;
                }
            }
        }
    }
    dom
}

/// Collects natural loops `(header -> body blocks)` from back-edges.
fn natural_loops(p: &Program) -> HashMap<usize, HashSet<usize>> {
    let dom = dominators(p);
    let mut loops: HashMap<usize, HashSet<usize>> = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        let Some(b_dom) = &dom[b] else { continue };
        for s in block.exit.successors() {
            if b_dom.contains(&s) {
                // Back-edge `b -> s` (`s` is the loop header).
                let entry = loops.entry(s).or_insert_with(|| HashSet::from([s]));
                let mut work = Vec::new();
                if entry.insert(b) {
                    work.push(b);
                }
                while let Some(curr) = work.pop() {
                    if curr == s {
                        continue;
                    }
                    for &pred in &p.blocks[curr].preds {
                        if entry.insert(pred) {
                            work.push(pred);
                        }
                    }
                }
            }
        }
    }
    loops
}

/// Returns the `(bvh_block, inst_index)` and the 10 ray operand values
/// `[extent, ox, oy, oz, dx, dy, dz, inv_x, inv_y, inv_z]` of an
/// `image_bvh*_intersect_ray` instruction.
fn bvh_ray_operands(inst: &Inst) -> Option<[Value; 10]> {
    let name = inst.name();
    if name != "image_bvh64_intersect_ray" && name != "image_bvh_intersect_ray" {
        return None;
    }
    let Fields::Image { addr, .. } = &inst.fields else {
        return None;
    };
    let wide = name == "image_bvh64_intersect_ray";
    let mut regs = Vec::new();
    for a in addr {
        if let Operand::Vector { reg, dwords } = *a {
            regs.extend((0..dwords).map(|k| reg + k));
        }
    }
    let ptr_words = 1 + usize::from(wide);
    if regs.len() != ptr_words + 10 {
        return None;
    }
    let mut vals = [Value(0); 10];
    for (k, &r) in regs[ptr_words..].iter().enumerate() {
        vals[k] = inst.read(Reg::V(r))?;
    }
    Some(vals)
}

/// Print per-loop alpha-sample structural counts during `rt_lift::detect`
/// (`VICTORY_HW_BVH_DIAG=1`, off by default).
fn hw_bvh_diag() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_BVH_DIAG").is_some_and(|v| v == "1"))
}

/// Returns true if an instruction samples/loads a texture (alpha-test foliage).
fn is_alpha_sample(inst: &Inst) -> bool {
    let name = inst.name();
    name.starts_with("image_sample")
        || name.starts_with("image_gather")
        || (name.starts_with("image_load") && !name.starts_with("image_bvh"))
}

/// Returns true if an instruction performs a memory store/atomic that escapes the loop.
fn is_escaping_store(inst: &Inst) -> bool {
    let name = inst.name();
    name.starts_with("image_store")
        || name.starts_with("image_atomic")
        || name.starts_with("global_store")
        || name.starts_with("global_atomic")
        || name.starts_with("buffer_store")
        || name.starts_with("buffer_atomic")
        || name.starts_with("flat_store")
        || name.starts_with("flat_atomic")
}

/// Resolves a ray operand `v` back to its world-space value defined outside
/// `body`, tracing through `header` phis (via `preheader_pred_idx`), nested
/// interior phis, and pure moves/selects (`v_mov_b32`, `s_mov_b32`,
/// `v_cndmask_b32`, `s_cselect_b32`, `v_readfirstlane_b32`). Does NOT cross
/// arithmetic (so 3x4 instance matrix transforms are ignored and only the
/// world-space ray input is returned).
fn resolve_outside(
    p: &Program,
    header: usize,
    preheader_pred_idx: usize,
    body: &HashSet<usize>,
    def_block: &HashMap<Value, usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    v: Value,
    allow_min: bool,
) -> Option<Value> {
    let mut visited = HashSet::new();
    let mut stack = vec![v];
    let mut found: Option<Value> = None;
    while let Some(cur) = stack.pop() {
        if !def_block.get(&cur).is_some_and(|b| body.contains(b)) {
            if let Some(prev) = found {
                if prev != cur {
                    return None; // ambiguous outside-loop inputs
                }
            } else {
                found = Some(cur);
            }
            continue;
        }
        if !visited.insert(cur) || visited.len() > 24 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            continue;
        };
        match idx {
            None => {
                if let Some(phi) = p.blocks[b].phis.iter().find(|ph| ph.value == cur) {
                    if b == header {
                        stack.push(phi.args[preheader_pred_idx]);
                    } else {
                        for &a in &phi.args {
                            stack.push(a);
                        }
                    }
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let name = inst.name();
                let data_srcs: Option<usize> = if name.starts_with("v_mov_b32")
                    || name.starts_with("s_mov_b32")
                    || name.starts_with("v_readfirstlane_b32")
                {
                    Some(1)
                } else if name.starts_with("v_cndmask_b32")
                    || name.starts_with("s_cselect_b32")
                    || (allow_min && (name.starts_with("v_min_f32") || name.starts_with("v_min_num_f32")))
                {
                    Some(2)
                } else {
                    None
                };
                if let Some(n_srcs) = data_srcs {
                    // Use explicit decoded source operands only — skip the VOP3
                    // condition SGPR (`src[2]` on `v_cndmask_b32`) and the
                    // implicit EXEC-masked old-`dst` read.
                    let ops: &[Operand] = match &inst.fields {
                        Fields::Valu(v) => &v.src[..v.src.len().min(n_srcs)],
                        Fields::Sop { src, .. } => &src[..src.len().min(n_srcs)],
                        _ => &[],
                    };
                    if !ops.is_empty() {
                        let mut resolved_ops = Vec::with_capacity(ops.len());
                        for op in ops {
                            match *op {
                                Operand::Vector { reg, .. } => {
                                    if let Some(r) = inst.read(Reg::V(reg)) {
                                        resolved_ops.push(r);
                                    }
                                }
                                Operand::Scalar { code, .. } if code < 106 => {
                                    if let Some(r) = inst.read(Reg::S(code)) {
                                        resolved_ops.push(r);
                                    }
                                }
                                _ => {}
                            }
                        }
                        // For `v_cndmask_b32(ox_world, ox_obj_phi)`: if exactly
                        // one operand is directly loop-invariant (defined
                        // outside `body`), prefer it and do not walk the
                        // loop-carried object-space phi into its dummy `0.0`
                        // preheader initializer.
                        let direct_outside: Vec<Value> = resolved_ops
                            .iter()
                            .copied()
                            .filter(|r| !def_block.get(r).is_some_and(|db| body.contains(db)))
                            .collect();
                        if direct_outside.len() == 1 {
                            stack.push(direct_outside[0]);
                        } else {
                            stack.extend(resolved_ops);
                        }
                    } else {
                        for &(reg, r) in &inst.reads {
                            if matches!(reg, Reg::Scc | Reg::S(_)) {
                                continue;
                            }
                            stack.push(r);
                        }
                    }
                }
            }
        }
    }
    found
}

/// Resolves the loop's exit blocks to a single post-loop merge block.
/// If `exits.len() == 1`, returns that exit directly. If `exits.len() > 1`,
/// checks whether every exit block either IS the common merge block `M` or is
/// a side-effect-free trampoline that jumps unconditionally to `M`, returning
/// `(M, absorbed_trampolines)`.
fn resolve_unique_exit(p: &Program, body: &HashSet<usize>, exits: &HashSet<usize>) -> Option<(usize, Vec<usize>)> {
    if exits.len() == 1 {
        return Some((*exits.iter().next().unwrap(), Vec::new()));
    }
    if exits.is_empty() || exits.len() > 4 {
        return None;
    }
    // Candidate merge targets: each exit block itself, plus any single unconditional successor.
    let mut candidates = HashSet::new();
    for &e in exits {
        candidates.insert(e);
        let succs = p.blocks[e].exit.successors();
        if succs.len() == 1 && !body.contains(&succs[0]) {
            candidates.insert(succs[0]);
        }
    }
    for &m in &candidates {
        let mut trampolines = Vec::new();
        let mut ok = true;
        for &e in exits {
            if e == m {
                continue;
            }
            let succs = p.blocks[e].exit.successors();
            let clean = succs.len() == 1
                && succs[0] == m
                && p.blocks[e].preds.iter().all(|pr| body.contains(pr))
                && !p.blocks[e]
                    .insts
                    .iter()
                    .any(|inst| is_alpha_sample(inst) || is_escaping_store(inst));
            if clean {
                trampolines.push(e);
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some((m, trampolines));
        }
    }
    None
}

/// Checks whether a live-out `v` is a pure software BVH traversal step counter:
/// every instruction reaching `v` inside `body` is a `phi`, `v_mov`/`s_mov`,
/// `v_cndmask`/`s_cselect`, or `+1` increment (`v_add_nc_u32`, `s_add_i32`,
/// `s_add_u32`, `s_addk_i32`) with at least one `+1` increment and at most one
/// outside-body initial value. Any non-`+1` add (e.g. a real accumulator or
/// stack pointer) returns `false`.
fn is_step_counter(
    p: &Program,
    _header: usize,
    _preheader_idx: usize,
    body: &HashSet<usize>,
    def_block: &HashMap<Value, usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    v: Value,
) -> bool {
    let is_one = |op: Operand| match op {
        Operand::Literal(1) => true,
        Operand::Const(c) => crate::resource::inline(c) == Some(1),
        _ => false,
    };
    let is_zero_or_one = |op: Operand| match op {
        Operand::Literal(0 | 1) => true,
        Operand::Const(c) => matches!(crate::resource::inline(c), Some(0 | 1)),
        _ => false,
    };
    let mut stack = vec![v];
    let mut visited = HashSet::new();
    let mut outside: Option<Value> = None;
    let mut saw_inc = false;
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        if !def_block.get(&cur).is_some_and(|b| body.contains(b)) {
            if let Some(prev) = outside && prev != cur {
                return false;
            }
            outside = Some(cur);
            continue;
        }
        let Some(&(db, idx)) = def_inst.get(&cur) else {
            return false;
        };
        match idx {
            None => {
                let Some(ph) = p.blocks[db].phis.iter().find(|ph| ph.value == cur) else {
                    return false;
                };
                for &a in &ph.args {
                    stack.push(a);
                }
            }
            Some(i) => {
                let inst = &p.blocks[db].insts[i];
                let nm = inst.name();
                if nm.starts_with("v_add_nc_u32")
                    && let Fields::Valu(val) = &inst.fields
                    && val.src.len() >= 2
                {
                    let next = if is_one(val.src[1]) {
                        match val.src[0] {
                            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
                            Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
                            _ => None,
                        }
                    } else if is_one(val.src[0]) {
                        match val.src[1] {
                            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
                            Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let Some(nv) = next else {
                        return false;
                    };
                    saw_inc = true;
                    stack.push(nv);
                } else if (nm.starts_with("s_add_i32") || nm.starts_with("s_add_u32"))
                    && let Fields::Sop { src, .. } = &inst.fields
                    && src.len() >= 2
                {
                    let next = if is_one(src[1]) {
                        match src[0] {
                            Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
                            _ => None,
                        }
                    } else if is_one(src[0]) {
                        match src[1] {
                            Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let Some(nv) = next else {
                        return false;
                    };
                    saw_inc = true;
                    stack.push(nv);
                } else if nm.starts_with("s_addk_i32")
                    && let Fields::Sop { src, imm, .. } = &inst.fields
                    && *imm == Some(1)
                    && let Some(Operand::Scalar { code, .. }) = src.first().copied()
                    && code < 106
                {
                    let Some(nv) = inst.read(Reg::S(code)) else {
                        return false;
                    };
                    saw_inc = true;
                    stack.push(nv);
                } else if (nm.starts_with("v_mov") || nm.starts_with("v_cndmask"))
                    && let Fields::Valu(val) = &inst.fields
                {
                    let tn = if nm.starts_with("v_cndmask") { 2 } else { 1 };
                    for op in val.src.iter().take(tn).copied() {
                        if is_zero_or_one(op) {
                            continue;
                        }
                        match op {
                            Operand::Vector { reg, .. } => {
                                let Some(r) = inst.read(Reg::V(reg)) else {
                                    return false;
                                };
                                stack.push(r);
                            }
                            Operand::Scalar { code, .. } if code < 106 => {
                                let Some(r) = inst.read(Reg::S(code)) else {
                                    return false;
                                };
                                stack.push(r);
                            }
                            _ => return false,
                        }
                    }
                } else if (nm.starts_with("s_mov_b32") || nm.starts_with("s_cselect_b32"))
                    && let Fields::Sop { src, .. } = &inst.fields
                {
                    let tn = if nm.starts_with("s_cselect") { 2 } else { 1 };
                    for op in src.iter().take(tn).copied() {
                        if is_zero_or_one(op) {
                            continue;
                        }
                        match op {
                            Operand::Scalar { code, .. } if code < 106 => {
                                let Some(r) = inst.read(Reg::S(code)) else {
                                    return false;
                                };
                                stack.push(r);
                            }
                            _ => return false,
                        }
                    }
                } else {
                    return false;
                }
            }
        }
    }
    saw_inc
}

/// Checks whether `target` depends on `source` inside `body` (bounded BFS
/// backwards through instruction reads and phis within `body`).
/// Traces `v_readlane_b32(v_spill, lane)` back through phis and `v_writelane_b32`
/// instructions to find the unique value spilled into `lane` (outside `body` or
/// inside `body`). Returns `Some(spilled_val)` if all reaching writes to `lane`
/// agree on a single `Value`.
fn trace_readlane_source(
    p: &Program,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    inst: &Inst,
) -> Option<Value> {
    if inst.name() != "v_readlane_b32" {
        return None;
    }
    let Fields::Valu(val) = &inst.fields else {
        return None;
    };
    let [Operand::Vector { reg, .. }, lane_op] = val.src[..] else {
        return None;
    };
    let lane = match lane_op {
        Operand::Literal(bits) => bits,
        Operand::Const(c) => crate::resource::inline(c)?,
        _ => return None,
    };
    let start = inst.read(Reg::V(reg))?;
    let mut stack = vec![start];
    let mut visited = HashSet::new();
    let mut found: Option<Value> = None;
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            return None;
        };
        match idx {
            None => {
                let ph = p.blocks[b].phis.iter().find(|ph| ph.value == cur)?;
                for &a in &ph.args {
                    stack.push(a);
                }
            }
            Some(i) => {
                let wi = &p.blocks[b].insts[i];
                if wi.name() != "v_writelane_b32" {
                    return None;
                }
                let Fields::Valu(wv) = &wi.fields else {
                    return None;
                };
                let (Some(Operand::Vector { reg: wreg, .. }), [wsrc, wlane_op]) = (wv.dst, &wv.src[..]) else {
                    return None;
                };
                let wlane = match *wlane_op {
                    Operand::Literal(bits) => bits,
                    Operand::Const(c) => crate::resource::inline(c)?,
                    _ => return None,
                };
                if wlane == lane {
                    let sv = match *wsrc {
                        Operand::Scalar { code, .. } if code < 106 => wi.read(Reg::S(code))?,
                        Operand::Vector { reg: sr, .. } => wi.read(Reg::V(sr))?,
                        _ => return None,
                    };
                    if let Some(prev) = found && prev != sv {
                        return None;
                    }
                    found = Some(sv);
                } else {
                    // Different lane written; follow the previous value of `wreg`.
                    stack.push(wi.read(Reg::V(wreg))?);
                }
            }
        }
    }
    found
}

/// Extracts `(exec_before, mask, taken, not_taken)` if block `b` ends with
/// `s_and_saveexec_b32`/`s_and_saveexec_b64` followed by `s_cbranch_execz`.
/// `exec_before` is `[exec_lo, exec_hi]` (`exec_hi = None` for wave32) and
/// `mask` is `[mask_lo, mask_hi]`.
fn saveexec_branch_info(
    p: &Program,
    b: usize,
) -> Option<([Option<Value>; 2], [Option<Value>; 2], usize, usize)> {
    let blk = &p.blocks[b];
    if !blk.insts.last().is_some_and(|ins| ins.name() == "s_cbranch_execz") {
        return None;
    }
    let crate::ir::Exit::Branch { taken, not_taken } = blk.exit else {
        return None;
    };
    let ins = blk
        .insts
        .iter()
        .rev()
        .find(|ins| ins.writes.iter().any(|&(wr, _)| wr == Reg::S(126)))?;
    let is_64 = match ins.name() {
        "s_and_saveexec_b32" => false,
        "s_and_saveexec_b64" => true,
        _ => return None,
    };
    let Fields::Sop { src, .. } = &ins.fields else {
        return None;
    };
    let Operand::Scalar { code, .. } = *src.first()? else {
        return None;
    };
    if code >= 106 {
        return None;
    }
    let exec_lo = ins.read(Reg::S(126))?;
    let mask_lo = ins.read(Reg::S(code))?;
    let (exec_hi, mask_hi) = if is_64 {
        (Some(ins.read(Reg::S(127))?), Some(ins.read(Reg::S(code + 1))?))
    } else {
        (None, None)
    };
    Some(([Some(exec_lo), exec_hi], [Some(mask_lo), mask_hi], taken, not_taken))
}

/// Traces a single 32-bit EXEC/saved-EXEC SSA value through `s_mov_b32`/`s_mov_b64`,
/// the saved-EXEC destination of `s_*_saveexec_b*`, and trivial single-root `phi`s.
fn exec_word_root(
    p: &Program,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    mut v: Value,
) -> Value {
    for _ in 0..24 {
        let Some(&(b, idx)) = def_inst.get(&v) else {
            break;
        };
        match idx {
            None => {
                let Some(ph) = p.blocks[b].phis.iter().find(|ph| ph.value == v) else {
                    break;
                };
                // Unwrap trivial phis whose non-self args all match.
                let mut uniq: Option<Value> = None;
                let mut ok = true;
                for &a in &ph.args {
                    if a == v {
                        continue;
                    }
                    match uniq {
                        None => uniq = Some(a),
                        Some(u) if u == a => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && let Some(u) = uniq {
                    v = u;
                } else {
                    break;
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let nm = inst.name();
                if matches!(nm, "s_mov_b32" | "s_mov_b64")
                    && let Fields::Sop { dst, src, .. } = &inst.fields
                    && let (Some(Operand::Scalar { code: dc, .. }), Some(Operand::Scalar { code: sc, .. })) =
                        (dst.as_ref(), src.first())
                {
                    let word_off = inst
                        .writes
                        .iter()
                        .find_map(|&(r, w)| match r {
                            Reg::S(rc) if w == v => Some(rc.saturating_sub(*dc)),
                            _ => None,
                        })
                        .unwrap_or(0);
                    if let Some(prev) = inst.read(Reg::S(sc + word_off)) {
                        v = prev;
                        continue;
                    }
                } else if nm.contains("_saveexec_")
                    && let Fields::Sop { dst: Some(Operand::Scalar { code: dc, .. }), .. } = &inst.fields
                {
                    // Writing to the saved-EXEC destination (not S(126|127)) copies old EXEC.
                    if let Some(word_off) = inst.writes.iter().find_map(|&(r, w)| match r {
                        Reg::S(rc) if w == v && !matches!(rc, 126 | 127) => {
                            Some(rc.saturating_sub(*dc))
                        }
                        _ => None,
                    }) && let Some(prev) = inst.read(Reg::S(126 + word_off))
                    {
                        v = prev;
                        continue;
                    }
                }
                break;
            }
        }
    }
    v
}

/// Returns `true` if `exec_b` is guaranteed to be a bitwise subset of `exec_a`
/// (either equal roots, or `exec_b` is narrowed from `exec_a` via `s_and_saveexec`/`s_and`).
fn exec_word_subset_of(
    p: &Program,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    exec_b: Value,
    exec_a: Value,
) -> bool {
    let target = exec_word_root(p, def_inst, exec_a);
    let mut cur = exec_word_root(p, def_inst, exec_b);
    for _ in 0..8 {
        if cur == target {
            return true;
        }
        let Some(&(b, Some(i))) = def_inst.get(&cur) else {
            return false;
        };
        let inst = &p.blocks[b].insts[i];
        let nm = inst.name();
        if matches!(nm, "s_and_saveexec_b32" | "s_and_saveexec_b64")
            && let Some(word_off) = inst.writes.iter().find_map(|&(r, w)| match r {
                Reg::S(rc @ (126 | 127)) if w == cur => Some(rc - 126),
                _ => None,
            })
            && let Some(prev) = inst.read(Reg::S(126 + word_off))
        {
            cur = exec_word_root(p, def_inst, prev);
            continue;
        }
        return false;
    }
    false
}

/// Returns `true` if `[exec_b_lo, exec_b_hi]` is a bitwise subset of `[exec_a_lo, exec_a_hi]`.
fn exec_subset_of(
    p: &Program,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    exec_b: [Option<Value>; 2],
    exec_a: [Option<Value>; 2],
) -> bool {
    let (Some(bl), Some(al)) = (exec_b[0], exec_a[0]) else {
        return false;
    };
    if !exec_word_subset_of(p, def_inst, bl, al) {
        return false;
    }
    match (exec_b[1], exec_a[1]) {
        (None, None) => true,
        (Some(bh), Some(ah)) => exec_word_subset_of(p, def_inst, bh, ah),
        _ => false,
    }
}

/// If `v` is only threaded through `phi`s / `v_mov_b32` / `s_mov_b32` /
/// `v_readlane_b32` spill-restores inside `body` without ever being modified,
/// returns its unique outside-of-loop source value.
fn unchanged_passthrough(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
) -> Option<Value> {
    let mut visited = HashSet::new();
    let mut stack = vec![target];
    let mut outside: Option<Value> = None;
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            if let Some(prev) = outside && prev != cur {
                return None;
            }
            outside = Some(cur);
            continue;
        };
        if !body.contains(&b) {
            if let Some(prev) = outside && prev != cur {
                return None;
            }
            outside = Some(cur);
            continue;
        }
        match idx {
            None => {
                let ph = p.blocks[b].phis.iter().find(|ph| ph.value == cur)?;
                for &a in &ph.args {
                    stack.push(a);
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let nm = inst.name();
                if (nm.starts_with("v_mov") || nm.starts_with("v_cndmask") || nm == "v_readfirstlane_b32")
                    && let Fields::Valu(val) = &inst.fields
                {
                    let tn = if nm.starts_with("v_cndmask") { 2 } else { 1 };
                    for op in val.src.iter().take(tn).copied() {
                        match op {
                            Operand::Vector { reg, .. } => stack.push(inst.read(Reg::V(reg))?),
                            Operand::Scalar { code, .. } if code < 106 => stack.push(inst.read(Reg::S(code))?),
                            _ => return None,
                        }
                    }
                } else if nm.starts_with("s_mov_b32")
                    && let Fields::Sop { src, .. } = &inst.fields
                    && let Some(Operand::Scalar { code, .. }) = src.first().copied()
                    && code < 106
                {
                    stack.push(inst.read(Reg::S(code))?);
                } else if let Some(spilled) = trace_readlane_source(p, def_inst, inst) {
                    stack.push(spilled);
                } else {
                    return None;
                }
            }
        }
    }
    outside
}

/// If every data leaf feeding `target` inside `body` (through `phi`, `v_mov`,
/// and `v_cndmask` data operands) is an integer constant, returns the set of
/// constant values. Used to soundly identify `Status` (`{0, 1}`) and
/// `HitKind` (`{254, 255}` / `{0, 254, 255}`).
fn const_leaves_in_body(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
) -> Option<Vec<u32>> {
    let mut visited = HashSet::new();
    let mut stack = vec![target];
    let mut consts = Vec::new();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            return None;
        };
        if !body.contains(&b) {
            // Check if outside-body def is a constant `v_mov_b32` / `s_mov_b32` / `s_movk_i32`.
            if let Some(i) = idx {
                let inst = &p.blocks[b].insts[i];
                let c_opt = match &inst.fields {
                    Fields::Valu(val) if inst.name().starts_with("v_mov") => {
                        val.src.first().copied().and_then(|op| match op {
                            Operand::Literal(bits) => Some(bits),
                            Operand::Const(c) => crate::resource::inline(c),
                            _ => None,
                        })
                    }
                    Fields::Sop { src, imm, .. }
                        if inst.name().starts_with("s_mov_b32")
                            || inst.name().starts_with("s_movk_i32") =>
                    {
                        imm.map(|k| k as i16 as i32 as u32).or_else(|| {
                            src.first().copied().and_then(|op| match op {
                                Operand::Literal(bits) => Some(bits),
                                Operand::Const(c) => crate::resource::inline(c),
                                _ => None,
                            })
                        })
                    }
                    _ => None,
                };
                if let Some(c) = c_opt {
                    if !consts.contains(&c) {
                        consts.push(c);
                    }
                    continue;
                }
            }
            return None;
        }
        match idx {
            None => {
                let ph = p.blocks[b].phis.iter().find(|ph| ph.value == cur)?;
                for &a in &ph.args {
                    stack.push(a);
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let name = inst.name();
                if name.starts_with("v_mov") || name.starts_with("v_cndmask") {
                    if let Fields::Valu(val) = &inst.fields {
                        let take_n = if name.starts_with("v_cndmask") { 2 } else { 1 };
                        for op in val.src.iter().take(take_n).copied() {
                            match op {
                                Operand::Literal(bits) => {
                                    if !consts.contains(&bits) {
                                        consts.push(bits);
                                    }
                                }
                                Operand::Const(c) => {
                                    if let Some(bits) = crate::resource::inline(c) {
                                        if !consts.contains(&bits) {
                                            consts.push(bits);
                                        }
                                    } else {
                                        return None;
                                    }
                                }
                                Operand::Vector { reg, .. } => stack.push(inst.read(Reg::V(reg))?),
                                Operand::Scalar { code, .. } if code < 106 => stack.push(inst.read(Reg::S(code))?),
                                _ => return None,
                            }
                        }
                    } else {
                        return None;
                    }
                } else {
                    return None;
                }
            }
        }
    }
    (!consts.is_empty()).then_some(consts)
}

/// Recognizes `v_cndmask_b32(0, v_min3_u32(...), cond)` which Scarlett `dxc`
/// emits for `XboxRayQuery::CommittedStatus()` (`0` on miss, `1` on triangle hit).
fn is_min3_status_cndmask(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    v: Value,
) -> bool {
    let Some(&(db, Some(i))) = def_inst.get(&v) else {
        return false;
    };
    if !body.contains(&db) {
        return false;
    }
    let inst = &p.blocks[db].insts[i];
    if !inst.name().starts_with("v_cndmask") {
        return false;
    }
    let Fields::Valu(val) = &inst.fields else {
        return false;
    };
    let src0_is_zero = val.src.first().is_some_and(|op| match *op {
        Operand::Literal(0) => true,
        Operand::Const(c) => crate::resource::inline(c) == Some(0),
        _ => false,
    });
    if !src0_is_zero {
        return false;
    }
    let Some(r1) = val.src.get(1).and_then(|op| match *op {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
        Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
        _ => None,
    }) else {
        return false;
    };
    let mut stack = vec![r1];
    let mut vis = HashSet::new();
    let mut saw_min3 = false;
    while let Some(c) = stack.pop() {
        if !vis.insert(c) || vis.len() > 64 {
            continue;
        }
        let Some(&(cb, ci)) = def_inst.get(&c) else {
            return false;
        };
        if !body.contains(&cb) {
            continue;
        }
        match ci {
            None => {
                if let Some(ph) = p.blocks[cb].phis.iter().find(|ph| ph.value == c) {
                    for &a in &ph.args {
                        stack.push(a);
                    }
                }
            }
            Some(ix) => {
                let ni = &p.blocks[cb].insts[ix];
                let nm = ni.name();
                if nm == "v_min3_u32" {
                    saw_min3 = true;
                } else if (nm.starts_with("v_mov") || nm.starts_with("v_cndmask"))
                    && let Fields::Valu(nv) = &ni.fields
                {
                    let tn = if nm.starts_with("v_cndmask") { 2 } else { 1 };
                    for nop in nv.src.iter().take(tn).copied() {
                        match nop {
                            Operand::Vector { reg, .. } => {
                                if let Some(nr) = ni.read(Reg::V(reg)) {
                                    stack.push(nr);
                                }
                            }
                            Operand::Scalar { code, .. } if code < 106 => {
                                if let Some(nr) = ni.read(Reg::S(code)) {
                                    stack.push(nr);
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    return false;
                }
            }
        }
    }
    saw_min3
}

/// Returns `true` if `target` is computed in `body` as the Xbox `HitKind`
/// (`254` = front face, `255` = back face, optionally XORed with a 1-bit
/// winding-flip flag from instance flags).
fn is_hit_kind_in_body(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![target];
    let mut saw_254 = false;
    let mut saw_255 = false;
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            continue;
        };
        if !body.contains(&b) {
            continue;
        }
        match idx {
            None => {
                if let Some(ph) = p.blocks[b].phis.iter().find(|ph| ph.value == cur) {
                    for &a in &ph.args {
                        stack.push(a);
                    }
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let name = inst.name();
                if (name.starts_with("v_mov") || name.starts_with("v_cndmask") || name.starts_with("v_xor"))
                    && let Fields::Valu(val) = &inst.fields
                {
                    let take_n = if name.starts_with("v_mov") { 1 } else { 2 };
                    for op in val.src.iter().take(take_n).copied() {
                        match op {
                            Operand::Literal(254) => saw_254 = true,
                            Operand::Literal(255) => saw_255 = true,
                            Operand::Vector { reg, .. } => {
                                if let Some(r) = inst.read(Reg::V(reg)) {
                                    stack.push(r);
                                }
                            }
                            Operand::Scalar { code, .. } if code < 106 => {
                                if let Some(r) = inst.read(Reg::S(code)) {
                                    stack.push(r);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    saw_254 && saw_255
}

/// Scans `body` for `XDXRStandaloneTraverse` instance-vs-triangle node pointer
/// tracking: `v_cmp_eq_u32`/`v_cmp_ne_u32 s, 6, kind` followed by
/// `v_cndmask_b32 dst, src0, src1, s`. Returns `(inst_ptr_defs, tri_ptr_defs)`.
fn find_node_ptr_trackers(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
) -> (HashSet<Value>, HashSet<Value>) {
    let mut kind6_eq_masks: HashSet<Value> = HashSet::new();
    let mut kind6_ne_masks: HashSet<Value> = HashSet::new();
    for &b in body {
        for inst in &p.blocks[b].insts {
            let is_eq = inst.name().starts_with("v_cmp_eq_u32");
            let is_ne = inst.name().starts_with("v_cmp_ne_u32");
            if (is_eq || is_ne)
                && let Fields::Valu(val) = &inst.fields
                && val.src.iter().any(|op| {
                    matches!(*op, Operand::Literal(6))
                        || matches!(*op, Operand::Const(c) if crate::resource::inline(c) == Some(6))
                })
            {
                for &(reg, w) in &inst.writes {
                    if matches!(reg, Reg::S(_)) {
                        if is_eq {
                            kind6_eq_masks.insert(w);
                        } else {
                            kind6_ne_masks.insert(w);
                        }
                    }
                }
            }
        }
    }
    let mut inst_defs = HashSet::new();
    let mut tri_defs = HashSet::new();
    let is_body_phi = |inst: &Inst, op: Operand| -> bool {
        let r = match op {
            Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
            Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
            _ => None,
        };
        r.is_some_and(|v| matches!(def_inst.get(&v), Some(&(db, None)) if body.contains(&db)))
    };
    if !kind6_eq_masks.is_empty() || !kind6_ne_masks.is_empty() {
        for &b in body {
            for inst in &p.blocks[b].insts {
                if inst.name().starts_with("v_cndmask")
                    && let Fields::Valu(val) = &inst.fields
                    && val.src.len() >= 3
                {
                    let cond_val = match val.src[2] {
                        Operand::Scalar { code, .. } => inst.read(Reg::S(code)),
                        _ => None,
                    };
                    let Some(cv) = cond_val else {
                        continue;
                    };
                    let is_eq = kind6_eq_masks.contains(&cv);
                    let is_ne = kind6_ne_masks.contains(&cv);
                    if !is_eq && !is_ne {
                        continue;
                    }
                    let Some(Operand::Vector { reg: dst, .. }) = val.dst else {
                        continue;
                    };
                    let Some(w) = inst.write(Reg::V(dst)) else {
                        continue;
                    };
                    let src0_is_self = matches!(val.src[0], Operand::Vector { reg, .. } if reg == dst);
                    let src1_is_self = matches!(val.src[1], Operand::Vector { reg, .. } if reg == dst);
                    let (src0_is_old, src1_is_old) = if src0_is_self != src1_is_self {
                        (src0_is_self, src1_is_self)
                    } else {
                        (is_body_phi(inst, val.src[0]), is_body_phi(inst, val.src[1]))
                    };
                    // For `is_eq` (`kind == 6`): `src1` is chosen when `kind == 6`, `src0` when `kind != 6`.
                    // For `is_ne` (`kind != 6`): `src0` is chosen when `kind == 6`, `src1` when `kind != 6`.
                    if src0_is_old && !src1_is_old {
                        if is_eq {
                            inst_defs.insert(w);
                        } else {
                            tri_defs.insert(w);
                        }
                    } else if src1_is_old && !src0_is_old {
                        if is_eq {
                            tri_defs.insert(w);
                        } else {
                            inst_defs.insert(w);
                        }
                    }
                }
            }
        }
    }
    // Also detect waterfall TLAS instance pointers: `v_readfirstlane_b32 s_inst, v_node`
    // where `v_node` (or its `v_and_b32(..., 7)` kind) is tested against `6` inside `body`,
    // and seed `tri_defs` from the `node_ptr` (`vaddr[0]`) passed to `image_bvh*_intersect_ray`.
    let mut tested_kind6_vals: HashSet<Value> = HashSet::new();
    for &b in body {
        for inst in &p.blocks[b].insts {
            let nm = inst.name();
            if (nm.starts_with("v_cmp_eq_u32")
                || nm.starts_with("v_cmp_ne_u32")
                || nm.starts_with("v_cmpx_eq_u32")
                || nm.starts_with("v_cmpx_ne_u32"))
                && let Fields::Valu(val) = &inst.fields
                && val.src.iter().any(|op| {
                    matches!(*op, Operand::Literal(6))
                        || matches!(*op, Operand::Const(c) if crate::resource::inline(c) == Some(6))
                })
            {
                for op in &val.src {
                    if let Operand::Vector { reg, .. } = *op
                        && let Some(r) = inst.read(Reg::V(reg))
                    {
                        tested_kind6_vals.insert(r);
                        // If `r = v_and_b32(node_ptr, 7)`, also record `node_ptr`!
                        if let Some(&(db, Some(di))) = def_inst.get(&r)
                            && p.blocks[db].insts[di].name().starts_with("v_and_b32")
                        {
                            for &(_, ar) in &p.blocks[db].insts[di].reads {
                                tested_kind6_vals.insert(ar);
                            }
                        }
                    }
                }
            }
        }
    }
    if !tested_kind6_vals.is_empty() {
        for &b in body {
            for inst in &p.blocks[b].insts {
                if inst.name() == "v_readfirstlane_b32"
                    && let Fields::Valu(val) = &inst.fields
                    && let Some(Operand::Vector { reg, .. }) = val.src.first().copied()
                    && let Some(src_v) = inst.read(Reg::V(reg))
                {
                    // Check if `src_v` is (or copies from) a node_ptr tested against kind 6.
                    if tested_kind6_vals.contains(&src_v)
                        || copy_reaches_in_body(p, body, def_inst, src_v, &tested_kind6_vals)
                    {
                        for &(wreg, w) in &inst.writes {
                            if matches!(wreg, Reg::S(c) if c < 106) {
                                inst_defs.insert(w);
                            }
                        }
                    }
                }
            }
        }
    }
    // Also detect wave-coherent / scalar BVH traversal (`s_cmp_eq_u32` / `s_cmp_lg_u32`
    // against `6` on `s_and_b32(s_node, 7)`):
    // When `s_node` is saved in the `kind == 6` branch -> `inst_defs`; when used in a
    // non-kind6 branch (triangle hit) -> `tri_defs`.
    let mut scalar_node_ptrs: HashSet<Value> = HashSet::new();
    let mut kind6_blocks: HashSet<usize> = HashSet::new();
    for &b in body {
        let insts = &p.blocks[b].insts;
        for inst in insts {
            let nm = inst.name();
            if (nm == "s_cmp_eq_u32" || nm == "s_cmp_lg_u32")
                && let Fields::Sop { src, .. } = &inst.fields
                && src.iter().any(|op| {
                    matches!(*op, Operand::Literal(6))
                        || matches!(*op, Operand::Const(c) if crate::resource::inline(c) == Some(6))
                })
            {
                for op in src {
                    if let Operand::Scalar { code, .. } = *op
                        && code < 106
                        && let Some(r) = inst.read(Reg::S(code))
                    {
                        scalar_node_ptrs.insert(r);
                        if let Some(&(db, Some(di))) = def_inst.get(&r)
                            && (p.blocks[db].insts[di].name().starts_with("s_and_b32")
                                || p.blocks[db].insts[di].name().starts_with("s_bfe_"))
                        {
                            for &(ar_reg, ar) in &p.blocks[db].insts[di].reads {
                                if matches!(ar_reg, Reg::S(c) if c < 106) {
                                    scalar_node_ptrs.insert(ar);
                                }
                            }
                        }
                    }
                }
                // Record the successor block taken when `kind == 6`:
                // `s_cmp_eq_u32` + `s_cbranch_scc1` -> taken target is kind == 6.
                // `s_cmp_lg_u32` + `s_cbranch_scc0` -> taken target is kind == 6.
                // Otherwise fallthrough target is kind == 6.
                if let crate::ir::Exit::Branch { taken, not_taken } = p.blocks[b].exit {
                    let branch_name = insts.last().map(|i| i.name()).unwrap_or("");
                    let eq_taken = (nm == "s_cmp_eq_u32" && branch_name == "s_cbranch_scc1")
                        || (nm == "s_cmp_lg_u32" && branch_name == "s_cbranch_scc0");
                    let target = if eq_taken { taken } else { not_taken };
                    if body.contains(&target) {
                        kind6_blocks.insert(target);
                    }
                }
            }
        }
    }
    // Expand any `phi` in `scalar_node_ptrs` to include its incoming args inside `body`
    // (so back-edge / exit values of `cur_node_ptr` are also recognized).
    let initial: Vec<Value> = scalar_node_ptrs.iter().copied().collect();
    for v in initial {
        if let Some(&(pb, None)) = def_inst.get(&v)
            && body.contains(&pb)
            && let Some(ph) = p.blocks[pb].phis.iter().find(|ph| ph.value == v)
        {
            for &a in &ph.args {
                if def_inst.get(&a).is_some_and(|(ab, _)| body.contains(ab)) {
                    scalar_node_ptrs.insert(a);
                }
            }
        }
    }
    if !scalar_node_ptrs.is_empty() {
        for &b in body {
            let in_kind6 = kind6_blocks.contains(&b);
            for inst in &p.blocks[b].insts {
                let nm = inst.name();
                if nm == "s_mov_b32" || nm == "v_mov_b32" || nm.starts_with("v_cndmask") {
                    let reads_node = inst.reads.iter().any(|&(reg, r)| {
                        !matches!(reg, Reg::Scc | Reg::S(106 | 107 | 124 | 126 | 127))
                            && (scalar_node_ptrs.contains(&r)
                                || copy_reaches_in_body(p, body, def_inst, r, &scalar_node_ptrs))
                    });
                    if reads_node {
                        for &(wreg, w) in &inst.writes {
                            if !matches!(wreg, Reg::Scc | Reg::S(106 | 107 | 124 | 126 | 127)) {
                                if in_kind6 {
                                    inst_defs.insert(w);
                                } else {
                                    tri_defs.insert(w);
                                }
                            }
                        }
                    }
                }
            }
        }
        for &v in &scalar_node_ptrs {
            inst_defs.insert(v);
        }
    }
    // Seed `tri_defs` from the `node_ptr` (`vaddr[0]`) operand of every
    // `image_bvh*_intersect_ray` inside `body` (covers 2-level TLAS+BLAS loops
    // where the inner BLAS loop never tests `kind == 6`).
    for &b in body {
        for inst in &p.blocks[b].insts {
            let nm = inst.name();
            if (nm == "image_bvh64_intersect_ray" || nm == "image_bvh_intersect_ray")
                && let Fields::Image { addr, .. } = &inst.fields
                && let Some(Operand::Vector { reg, .. }) = addr.first().copied()
                && let Some(np) = inst.read(Reg::V(reg))
            {
                if !inst_defs.contains(&np) {
                    tri_defs.insert(np);
                }
            }
        }
    }
    (inst_defs, tri_defs)
}

/// Returns `true` if `target` reaches any value in `sources` solely through
/// `phi`, `v_mov`, `s_mov_b32`, `v_cndmask`, `v_readfirstlane_b32`, and
/// `v_readlane_b32` data operands inside `body`.
fn copy_reaches_in_body(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
    sources: &HashSet<Value>,
) -> bool {
    if sources.is_empty() {
        return false;
    }
    let mut visited = HashSet::new();
    let mut stack = vec![target];
    while let Some(cur) = stack.pop() {
        if sources.contains(&cur) {
            return true;
        }
        if !visited.insert(cur) || visited.len() > 256 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            continue;
        };
        if !body.contains(&b) {
            continue;
        }
        match idx {
            None => {
                if let Some(ph) = p.blocks[b].phis.iter().find(|ph| ph.value == cur) {
                    for &a in &ph.args {
                        stack.push(a);
                    }
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let name = inst.name();
                if (name.starts_with("v_mov")
                    || name.starts_with("v_cndmask")
                    || name == "v_readfirstlane_b32")
                    && let Fields::Valu(val) = &inst.fields
                {
                    let take_n = if name.starts_with("v_cndmask") { 2 } else { 1 };
                    for op in val.src.iter().take(take_n).copied() {
                        match op {
                            Operand::Vector { reg, .. } => {
                                if let Some(r) = inst.read(Reg::V(reg)) {
                                    stack.push(r);
                                }
                            }
                            Operand::Scalar { code, .. } if code < 106 => {
                                if let Some(r) = inst.read(Reg::S(code)) {
                                    stack.push(r);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if name.starts_with("s_mov_b32")
                    && let Fields::Sop { src, .. } = &inst.fields
                    && let Some(Operand::Scalar { code, .. }) = src.first().copied()
                    && code < 106
                {
                    if let Some(r) = inst.read(Reg::S(code)) {
                        stack.push(r);
                    }
                } else if let Some(spilled) = trace_readlane_source(p, def_inst, inst) {
                    stack.push(spilled);
                }
            }
        }
    }
    false
}

/// Returns `true` if `target` has a **floating-point data dependency** on
/// `source` (`bvh_res[0..3]`) inside `body`. Restricting to float arithmetic,
/// moves, `v_cndmask` data operands, and phis prevents integer box-child
/// pointers returned in `bvh_res[0..3]` (`v_lshl_or_b32`, `v_min3_u32`,
/// `v_bfe_i32`, etc.) from contaminating `HitT`/`BaryU`/`BaryV` classification.
fn depends_on_in_body(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
    source: Value,
) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![(target, false)];
    while let Some((cur, saw_float)) = stack.pop() {
        if cur == source {
            if saw_float {
                return true;
            }
            continue;
        }
        if !visited.insert((cur, saw_float)) || visited.len() > 512 {
            continue;
        }
        let Some(&(b, idx)) = def_inst.get(&cur) else {
            continue;
        };
        if !body.contains(&b) {
            continue;
        }
        match idx {
            None => {
                // Phi in `b`.
                if let Some(phi) = p.blocks[b].phis.iter().find(|ph| ph.value == cur) {
                    for &a in &phi.args {
                        stack.push((a, saw_float));
                    }
                }
            }
            Some(i) => {
                let inst = &p.blocks[b].insts[i];
                let name = inst.name();
                // Helper: push only the explicit source operands of `Fields::Valu`
                // (never the implicit `(dst_reg, old_dst)` lane-preservation read or EXEC/VCC/SCC).
                let push_valu_srcs = |take_n: usize, next_f: bool, stack: &mut Vec<(Value, bool)>| {
                    if let Fields::Valu(val) = &inst.fields {
                        for op in val.src.iter().take(take_n) {
                            match *op {
                                Operand::Vector { reg, .. } => {
                                    if let Some(r) = inst.read(Reg::V(reg)) {
                                        stack.push((r, next_f));
                                    }
                                }
                                Operand::Scalar { code, .. } if code < 106 => {
                                    if let Some(r) = inst.read(Reg::S(code)) {
                                        stack.push((r, next_f));
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else {
                        for &(reg, r) in inst.reads.iter().take(take_n) {
                            if !matches!(reg, Reg::Scc | Reg::S(106 | 107 | 124 | 126 | 127)) {
                                stack.push((r, next_f));
                            }
                        }
                    }
                };
                if name.starts_with("v_cndmask") {
                    push_valu_srcs(2, saw_float, &mut stack);
                    continue;
                }
                let is_mov = name.starts_with("v_mov");
                let is_float = name.starts_with("v_rcp_f32")
                    || name.starts_with("v_mul_f32")
                    || name.starts_with("v_mul_legacy_f32")
                    || name.starts_with("v_fma_f32")
                    || name.starts_with("v_fmac_f32")
                    || name.starts_with("v_mad_f32")
                    || name.starts_with("v_add_f32")
                    || name.starts_with("v_sub_f32")
                    || name.starts_with("v_subrev_f32")
                    || name.starts_with("v_min_f32")
                    || name.starts_with("v_max_f32")
                    || name.starts_with("v_div_");
                if !is_mov && !is_float {
                    continue;
                }
                push_valu_srcs(3, saw_float || is_float, &mut stack);
            }
        }
    }
    false
}

/// Checks whether `target` is only used inside `ahs_set` by pure copy/select
/// operations (`v_cndmask*`, `v_mov*`, or `Phi`), never in arithmetic or
/// comparisons. This guarantees a sentinel value bound to `target` cannot
/// alter the alpha-test computation itself.
fn only_copy_or_select_in_ahs(p: &Program, ahs_set: &HashSet<usize>, target: Value) -> bool {
    let mut used = false;
    for &b in ahs_set {
        for phi in &p.blocks[b].phis {
            if phi.args.contains(&target) {
                used = true;
            }
        }
        for inst in &p.blocks[b].insts {
            if !inst.reads.iter().any(|&(_, r)| r == target) {
                continue;
            }
            used = true;
            let name = inst.name();
            if name.starts_with("v_cndmask") || name.starts_with("v_mov") {
                continue;
            }
            // Implicit overwrite read of destination register is also harmless.
            let only_implicit = inst.reads.iter().all(|&(reg, r)| {
                r != target
                    || (inst.writes.iter().any(|&(wr, _)| wr == reg)
                        && match &inst.fields {
                            Fields::Valu(val) => !val.src.iter().any(|op| match (*op, reg) {
                                (Operand::Vector { reg: sr, dwords }, Reg::V(rr)) => {
                                    rr >= sr && rr < sr + dwords
                                }
                                (Operand::Scalar { code, dwords }, Reg::S(rr)) => {
                                    rr >= code && rr < code + dwords
                                }
                                _ => false,
                            }),
                            _ if name.contains("_load") => true,
                            _ => false,
                        })
            });
            if !only_implicit {
                return false;
            }
        }
    }
    used
}

/// Attempts to isolate a single-entry single-exit `InlineAHS` region inside
/// `body` containing all `alpha_blocks`, classify its candidate inputs, and
/// identify a sentinel-based commit probe for `RayQuery::Proceed()`.
#[allow(clippy::too_many_arguments)]
fn find_inline_ahs(
    p: &Program,
    header: usize,
    body: &HashSet<usize>,
    alpha_blocks: &HashSet<usize>,
    bvh_blocks: &HashSet<usize>,
    bvh_sites: &[([Value; 10], [Value; 4])],
    def_block: &HashMap<Value, usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    inst_ptr_defs: &HashSet<Value>,
    tri_ptr_defs: &HashSet<Value>,
    outputs: &[(Value, OutputKind)],
) -> Result<InlineAhsRegion, String> {
    // 1. Compute loop-internal dominators starting from `header` (no back-edges to `header`).
    if p.wave64 {
        return Err("ahs_wave64".into());
    }
    let mut ldom: HashMap<usize, HashSet<usize>> = HashMap::new();
    ldom.insert(header, HashSet::from([header]));
    for &b in body {
        if b != header {
            ldom.insert(b, body.clone());
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &b in body {
            if b == header {
                continue;
            }
            let preds: Vec<usize> = p.blocks[b]
                .preds
                .iter()
                .copied()
                .filter(|pr| body.contains(pr))
                .collect();
            if preds.is_empty() {
                continue;
            }
            let mut new_set = ldom[&preds[0]].clone();
            for &pr in &preds[1..] {
                let ps = &ldom[&pr];
                new_set.retain(|x| ps.contains(x));
            }
            new_set.insert(b);
            if new_set != ldom[&b] {
                ldom.insert(b, new_set);
                changed = true;
            }
        }
    }

    // Common dominators of all `alpha_blocks`, sorted deepest-first (largest dom set first).
    let mut common_doms: HashSet<usize> = body.clone();
    for &ab in alpha_blocks {
        if let Some(ds) = ldom.get(&ab) {
            common_doms.retain(|x| ds.contains(x));
        }
    }
    let mut cand_entries: Vec<usize> = common_doms
        .into_iter()
        .filter(|&b| b != header && !bvh_blocks.contains(&b))
        .collect();
    cand_entries.sort_by(|a, b| ldom[b].len().cmp(&ldom[a].len()).then_with(|| a.cmp(b)));

    // 2. Collect all valid SESE `(guard, entry, merge, ahs_set)` containing all `alpha_blocks`,
    //    ordered from smallest to largest, and try each until one cleanly classifies all inputs.
    let mut candidates: Vec<(usize, usize, usize, HashSet<usize>)> = Vec::new();
    for entry in cand_entries {
        let preds: Vec<usize> = p.blocks[entry]
            .preds
            .iter()
            .copied()
            .filter(|pr| body.contains(pr))
            .collect();
        if preds.len() != 1 {
            continue;
        }
        let guard = preds[0];
        let g_succs: Vec<usize> = p.blocks[guard]
            .exit
            .successors()
            .into_iter()
            .filter(|s| body.contains(s))
            .collect();
        if g_succs.len() != 2 {
            continue;
        }
        let merge = if g_succs[0] == entry {
            g_succs[1]
        } else if g_succs[1] == entry {
            g_succs[0]
        } else {
            continue;
        };
        if merge == header || merge == entry {
            continue;
        }
        // BFS from `entry` inside `body` stopping at `merge`.
        let mut ahs_set: HashSet<usize> = HashSet::new();
        let mut q = vec![entry];
        ahs_set.insert(entry);
        let mut valid = true;
        while let Some(u) = q.pop() {
            if u == header || u == guard || bvh_blocks.contains(&u) {
                valid = false;
                break;
            }
            for s in p.blocks[u].exit.successors() {
                if s == merge {
                    continue;
                }
                if !body.contains(&s) || s == header || s == guard {
                    valid = false;
                    break;
                }
                if ahs_set.insert(s) {
                    q.push(s);
                }
            }
            if !valid {
                break;
            }
        }
        if !valid || !alpha_blocks.iter().all(|ab| ahs_set.contains(ab)) {
            continue;
        }
        // Single-entry check: every interior block's predecessors must be inside `ahs_set`.
        let single_entry = ahs_set.iter().all(|&b| {
            b == entry
                || p.blocks[b]
                    .preds
                    .iter()
                    .all(|pr| ahs_set.contains(pr))
        });
        if !single_entry {
            continue;
        }
        candidates.push((guard, entry, merge, ahs_set));
    }
    if candidates.is_empty() {
        return Err("ahs_no_sese".to_string());
    }
    candidates.sort_by_key(|(_, _, _, s)| s.len());

    // 3. Identify committed loop-header phis once.
    let mut hit_t_phis: HashSet<Value> = HashSet::new();
    let mut ptr_phis: HashSet<Value> = HashSet::new();
    let mut committed_phis: HashSet<Value> = HashSet::new();
    for &(v, kind) in outputs {
        match kind {
            OutputKind::HitT => {
                hit_t_phis.insert(v);
                committed_phis.insert(v);
            }
            OutputKind::TriNodePtr | OutputKind::InstNodePtr => {
                ptr_phis.insert(v);
                committed_phis.insert(v);
            }
            OutputKind::BaryU
            | OutputKind::BaryV
            | OutputKind::HitKind
            | OutputKind::Status => {
                committed_phis.insert(v);
            }
            _ => {}
        }
    }

    let mut last_err = "ahs_no_sese".to_string();
    for (_guard, entry, merge, ahs_set) in candidates {
        // Order `ahs_set` in RPO starting from `entry`.
        let mut postorder = Vec::with_capacity(ahs_set.len());
        let mut seen = HashSet::new();
        fn dfs_rpo(
            p: &Program,
            u: usize,
            ahs_set: &HashSet<usize>,
            seen: &mut HashSet<usize>,
            postorder: &mut Vec<usize>,
        ) {
            if !seen.insert(u) {
                return;
            }
            for s in p.blocks[u].exit.successors() {
                if ahs_set.contains(&s) {
                    dfs_rpo(p, s, ahs_set, seen, postorder);
                }
            }
            postorder.push(u);
        }
        dfs_rpo(p, entry, &ahs_set, &mut seen, &mut postorder);
        postorder.reverse();
        let ahs_blocks = postorder;

    // Collect all `ahs_inputs` reachable from a value in `ahs_set` via copies/selects/phis.
    let ahs_reachable_inputs = |start: Value| -> Vec<Value> {
        let mut res = Vec::new();
        let mut stack = vec![start];
        let mut visited = HashSet::new();
        while let Some(v) = stack.pop() {
            if !visited.insert(v) {
                continue;
            }
            let Some(&(db, idx)) = def_inst.get(&v) else {
                continue;
            };
            if !ahs_set.contains(&db) {
                if body.contains(&db) {
                    res.push(v);
                }
                continue;
            }
            match idx {
                None => {
                    if let Some(phi) = p.blocks[db].phis.iter().find(|ph| ph.value == v) {
                        for &a in &phi.args {
                            stack.push(a);
                        }
                    }
                }
                Some(i) => {
                    let inst = &p.blocks[db].insts[i];
                    let name = inst.name();
                    if name.starts_with("v_cndmask") || name.starts_with("v_mov") {
                        if let Fields::Valu(val) = &inst.fields {
                            let limit = if name.starts_with("v_cndmask") { 2 } else { 1 };
                            for op in val.src.iter().take(limit) {
                                match *op {
                                    Operand::Vector { reg, .. } => {
                                        if let Some(r) = inst.read(Reg::V(reg)) {
                                            stack.push(r);
                                        }
                                    }
                                    Operand::Scalar { code, .. } if code < 106 => {
                                        if let Some(r) = inst.read(Reg::S(code)) {
                                            stack.push(r);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
        res
    };

    // An `ahs_input` `x` is a committed-old value if it is in `committed_phis`
    // or reaches one via copies/phis in `body` (e.g. intermediate loop phi).
    let reaches_set = |x: Value, set: &HashSet<Value>| -> bool {
        set.contains(&x) || copy_reaches_in_body(p, body, def_inst, x, set)
    };

    let mut chosen_probe: Option<(Value, u32, Vec<(usize, Value)>)> = None;
    for phi in &p.blocks[merge].phis {
        let mut incoming: Vec<(usize, Value)> = Vec::new();
        for (&pred, &arg) in p.blocks[merge].preds.iter().zip(phi.args.iter()) {
            if ahs_set.contains(&pred) {
                incoming.push((pred, arg));
            }
        }
        if incoming.is_empty() {
            continue;
        }
        let mut cand_old_inputs = Vec::new();
        for &(_, arg) in &incoming {
            cand_old_inputs.extend(ahs_reachable_inputs(arg));
        }
        // Prefer HitT probe (sentinel = -1.0f = 0xBF80_0000), fallback to Tri/InstNodePtr (0xFFFF_FFFF).
        if let Some(&old_t) = cand_old_inputs
            .iter()
            .find(|&&x| reaches_set(x, &hit_t_phis) && only_copy_or_select_in_ahs(p, &ahs_set, x))
        {
            chosen_probe = Some((old_t, 0xBF80_0000u32, incoming));
            break;
        }
        if let Some(&old_p) = cand_old_inputs
            .iter()
            .find(|&&x| reaches_set(x, &ptr_phis) && only_copy_or_select_in_ahs(p, &ahs_set, x))
        {
            chosen_probe = Some((old_p, 0xFFFF_FFFFu32, incoming));
            break;
        }
    }
    // Fallback probe: many `InlineAHS` blocks return a boolean `v_cndmask_b32(0, 1/-1, cmp)`
    // (or `v_cndmask_b32(1/-1, 0, cmp)`) into `merge`, where `0` = reject and non-zero = accept.
    if chosen_probe.is_none() {
        let const_of = |op: Operand| match op {
            Operand::Literal(bits) => Some(bits),
            Operand::Const(c) => crate::resource::inline(c),
            _ => None,
        };
        for phi in &p.blocks[merge].phis {
            let mut incoming: Vec<(usize, Value)> = Vec::new();
            for (&pred, &arg) in p.blocks[merge].preds.iter().zip(phi.args.iter()) {
                if ahs_set.contains(&pred) {
                    incoming.push((pred, arg));
                }
            }
            if incoming.is_empty() {
                continue;
            }
            let is_bool_cndmask = incoming.iter().all(|&(_, arg)| {
                let Some(&(db, Some(di))) = def_inst.get(&arg) else {
                    return false;
                };
                if !ahs_set.contains(&db) {
                    return false;
                }
                let inst = &p.blocks[db].insts[di];
                if !inst.name().starts_with("v_cndmask") {
                    return false;
                }
                let Fields::Valu(val) = &inst.fields else {
                    return false;
                };
                if val.src.len() < 2 {
                    return false;
                }
                match (const_of(val.src[0]), const_of(val.src[1])) {
                    (Some(0), Some(nz)) | (Some(nz), Some(0)) if nz != 0 => true,
                    _ => false,
                }
            });
            if is_bool_cndmask {
                // Dummy `old_probe_phi = Value(u32::MAX)` (won't match any real Value);
                // `sentinel = 0` -> commit iff `probe_val != 0`!
                chosen_probe = Some((Value(u32::MAX), 0u32, incoming));
                break;
            }
        }
    }
    let Some((old_probe_phi, sentinel, probe_incoming)) = chosen_probe else {
        last_err = format!(
            "ahs_no_probe(blocks={},merge_phis={})",
            ahs_blocks.len(),
            p.blocks[merge].phis.len()
        );
        continue;
    };

    // 4. Collect and classify every value defined in `body \ ahs_set` read inside `ahs_set`.
    let dep_ch = |v: Value, ch: usize| -> bool {
        bvh_sites
            .iter()
            .any(|&(_, res)| depends_on_in_body(p, body, def_inst, v, res[ch]))
    };

    // Compute the backward slice inside `ahs_set` of `probe_incoming` plus all
    // branch/EXEC-controlling instructions inside `ahs_blocks`. Any input to
    // `ahs_blocks` outside this slice only feeds dead post-commit writes (e.g.
    // `BaryU`/`BaryV`/`HitKind` updates that `RayQuery` tracks in hardware) and
    // cannot affect the accept/reject decision, so it can safely bind to `Const(0)`.
    let mut ahs_probe_live: HashSet<Value> = HashSet::new();
    let mut probe_work: Vec<Value> = Vec::new();
    for &(_, pv) in &probe_incoming {
        if ahs_probe_live.insert(pv) {
            probe_work.push(pv);
        }
    }
    for &b in &ahs_blocks {
        for inst in &p.blocks[b].insts {
            let nm = inst.name();
            if nm.starts_with("s_cbranch")
                || nm.starts_with("s_and_saveexec")
                || nm.starts_with("s_andn2")
                || nm.starts_with("v_cmpx_")
                || inst.writes.iter().any(|&(wr, _)| matches!(wr, Reg::S(126 | 127)))
            {
                for &(_, r) in &inst.reads {
                    if ahs_probe_live.insert(r) {
                        probe_work.push(r);
                    }
                }
            }
        }
    }
    while let Some(v) = probe_work.pop() {
        let Some(&(db, di)) = def_inst.get(&v) else {
            continue;
        };
        if !ahs_set.contains(&db) {
            continue;
        }
        match di {
            None => {
                if let Some(ph) = p.blocks[db].phis.iter().find(|ph| ph.value == v) {
                    for &a in &ph.args {
                        if ahs_probe_live.insert(a) {
                            probe_work.push(a);
                        }
                    }
                }
            }
            Some(i) => {
                let inst = &p.blocks[db].insts[i];
                for &(reg, r) in &inst.reads {
                    if matches!(reg, Reg::S(124 | 126 | 127)) {
                        continue;
                    }
                    let is_dst = inst.writes.iter().any(|&(wr, _)| wr == reg);
                    let is_implicit = is_dst
                        && match &inst.fields {
                            Fields::Valu(val) => !val.src.iter().any(|op| match (*op, reg) {
                                (Operand::Vector { reg: sr, dwords }, Reg::V(rr)) => {
                                    rr >= sr && rr < sr + dwords
                                }
                                (Operand::Scalar { code, dwords }, Reg::S(rr)) => {
                                    rr >= code && rr < code + dwords
                                }
                                _ => false,
                            }),
                            Fields::Image { .. } => {
                                !inst.name().contains("_store") && !inst.name().contains("_atomic")
                            }
                            _ if inst.name().contains("_load")
                                || inst.name().starts_with("ds_read")
                                || inst.name().starts_with("s_load")
                                || inst.name().starts_with("s_buffer_load") =>
                            {
                                true
                            }
                            _ => false,
                        };
                    if !is_implicit && ahs_probe_live.insert(r) {
                        probe_work.push(r);
                    }
                }
            }
        }
    }

    let mut ahs_in_list: Vec<Value> = Vec::new();
    let mut ahs_in_seen: HashSet<Value> = HashSet::new();
    let mut ahs_real_in: HashSet<Value> = HashSet::new();
    for &b in &ahs_blocks {
        for phi in &p.blocks[b].phis {
            for &a in &phi.args {
                if def_block
                    .get(&a)
                    .is_some_and(|db| body.contains(db) && !ahs_set.contains(db))
                {
                    if ahs_probe_live.contains(&a) {
                        ahs_real_in.insert(a);
                    }
                    if ahs_in_seen.insert(a) {
                        ahs_in_list.push(a);
                    }
                }
            }
        }
        for inst in &p.blocks[b].insts {
            for &(reg, r) in &inst.reads {
                if matches!(reg, Reg::S(124 | 126 | 127)) {
                    continue;
                }
                if !def_block
                    .get(&r)
                    .is_some_and(|db| body.contains(db) && !ahs_set.contains(db))
                {
                    continue;
                }
                let is_dst = inst.writes.iter().any(|&(wr, _)| wr == reg);
                let is_implicit = is_dst
                    && match &inst.fields {
                        Fields::Valu(val) => !val.src.iter().any(|op| match (*op, reg) {
                            (Operand::Vector { reg: sr, dwords }, Reg::V(rr)) => {
                                rr >= sr && rr < sr + dwords
                            }
                            (Operand::Scalar { code, dwords }, Reg::S(rr)) => {
                                rr >= code && rr < code + dwords
                            }
                            _ => false,
                        }),
                        Fields::Image { .. } => {
                            !inst.name().contains("_store") && !inst.name().contains("_atomic")
                        }
                        _ if inst.name().contains("_load")
                            || inst.name().starts_with("ds_read")
                            || inst.name().starts_with("s_load")
                            || inst.name().starts_with("s_buffer_load") =>
                        {
                            true
                        }
                        _ => false,
                    };
                if !is_implicit && ahs_probe_live.contains(&r) {
                    ahs_real_in.insert(r);
                }
                if ahs_in_seen.insert(r) {
                    ahs_in_list.push(r);
                }
            }
        }
    }

    let is_pure_prologue_op = |inst: &Inst| -> bool {
        let nm = inst.name();
        nm.starts_with("s_add")
            || nm.starts_with("s_sub")
            || nm.starts_with("s_mul")
            || nm.starts_with("s_lshl")
            || nm.starts_with("s_lshr")
            || nm.starts_with("s_and")
            || nm.starts_with("s_or")
            || nm.starts_with("s_xor")
            || nm.starts_with("s_bfe")
            || nm.starts_with("s_mov")
            || nm.starts_with("v_add")
            || nm.starts_with("v_sub")
            || nm.starts_with("v_mul")
            || nm.starts_with("v_mad")
            || nm.starts_with("v_mac")
            || nm.starts_with("v_fma")
            || nm.starts_with("v_lshl")
            || nm.starts_with("v_lshr")
            || nm.starts_with("v_and")
            || nm.starts_with("v_or")
            || nm.starts_with("v_xor")
            || nm.starts_with("v_bfe")
            || nm.starts_with("v_bfi")
            || nm.starts_with("v_mov")
            || nm.starts_with("v_rcp")
            || nm.starts_with("v_cvt")
            || nm == "v_readfirstlane_b32"
            || nm == "v_readlane_b32"
            || nm.starts_with("s_load_")
            || nm.starts_with("s_buffer_load_")
            || nm.starts_with("global_load_")
            || nm.starts_with("buffer_load_")
    };

    let classify_direct = |v: Value, is_direct: bool| -> Option<CandInput> {
        if v == old_probe_phi {
            Some(CandInput::Const(sentinel))
        } else if is_direct && !ahs_real_in.contains(&v) {
            Some(CandInput::Const(0))
        } else if reaches_set(v, &committed_phis) && only_copy_or_select_in_ahs(p, &ahs_set, v) {
            Some(CandInput::Const(0))
        } else if let Some(pre) = unchanged_passthrough(p, body, def_inst, v) {
            Some(CandInput::PassThrough(pre))
        } else if let Some(cs) = const_leaves_in_body(p, body, def_inst, v)
            && cs.len() == 1
        {
            Some(CandInput::Const(*cs.iter().next().unwrap()))
        } else if is_hit_kind_in_body(p, body, def_inst, v) {
            Some(CandInput::HitKind)
        } else if copy_reaches_in_body(p, body, def_inst, v, inst_ptr_defs) {
            Some(CandInput::InstNodePtr)
        } else if copy_reaches_in_body(p, body, def_inst, v, tri_ptr_defs) {
            Some(CandInput::TriNodePtr)
        } else if dep_ch(v, 2) {
            Some(CandInput::BaryU)
        } else if dep_ch(v, 3) {
            Some(CandInput::BaryV)
        } else if dep_ch(v, 0) {
            Some(CandInput::HitT)
        } else {
            None
        }
    };

    let mut inputs: Vec<(Value, CandInput)> = Vec::with_capacity(ahs_in_list.len());
    let mut input_seen: HashSet<Value> = HashSet::new();
    let mut prologue_steps: Vec<PrologueStep> = Vec::new();
    let mut prologue_seen: HashSet<(usize, usize)> = HashSet::new();
    let mut visiting: HashSet<Value> = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn resolve_ahs_val(
        p: &Program,
        body: &HashSet<usize>,
        ahs_set: &HashSet<usize>,
        def_block: &HashMap<Value, usize>,
        def_inst: &HashMap<Value, (usize, Option<usize>)>,
        classify_direct: &dyn Fn(Value, bool) -> Option<CandInput>,
        is_pure_prologue_op: &dyn Fn(&Inst) -> bool,
        v: Value,
        depth: usize,
        visiting: &mut HashSet<Value>,
        inputs: &mut Vec<(Value, CandInput)>,
        input_seen: &mut HashSet<Value>,
        prologue_steps: &mut Vec<PrologueStep>,
        prologue_seen: &mut HashSet<(usize, usize)>,
    ) -> Result<(), String> {
        if !def_block.get(&v).is_some_and(|db| body.contains(db) && !ahs_set.contains(db)) {
            return Ok(());
        }
        if input_seen.contains(&v) {
            return Ok(());
        }
        if let Some(&(db, None)) = def_inst.get(&v)
            && let Some(phi) = p.blocks[db].phis.iter().find(|ph| ph.value == v)
            && matches!(phi.reg, Reg::Scc | Reg::S(106 | 107 | 124 | 126 | 127))
        {
            return Ok(());
        }
        if let Some(kind) = classify_direct(v, depth == 0) {
            input_seen.insert(v);
            inputs.push((v, kind));
            return Ok(());
        }
        if depth > 12 || !visiting.insert(v) {
            return Err("ahs_prologue_cycle".into());
        }
        let Some(&(db, Some(di))) = def_inst.get(&v) else {
            // Unwrap a loop-carried `phi` inside `body \ ahs_set` (e.g. inner BLAS
            // loop header carrying `inst_node_va` computed in outer TLAS `kind == 6`):
            // BFS through phis in `body \ ahs_set` and check for a unique in-body leaf.
            if let Some(&(pb, None)) = def_inst.get(&v) {
                let mut phi_vis: HashSet<Value> = HashSet::new();
                let mut stack = vec![v];
                let mut in_leaves: Vec<Value> = Vec::new();
                let mut out_leaves: Vec<Value> = Vec::new();
                while let Some(cur) = stack.pop() {
                    if !phi_vis.insert(cur) {
                        continue;
                    }
                    match def_inst.get(&cur) {
                        Some(&(cb, None)) if body.contains(&cb) && !ahs_set.contains(&cb) => {
                            if let Some(ph) = p.blocks[cb].phis.iter().find(|ph| ph.value == cur) {
                                for &a in &ph.args {
                                    stack.push(a);
                                }
                            }
                        }
                        Some(&(cb, _)) if body.contains(&cb) && !ahs_set.contains(&cb) => {
                            if !in_leaves.contains(&cur) {
                                in_leaves.push(cur);
                            }
                        }
                        _ => {
                            if !out_leaves.contains(&cur) {
                                out_leaves.push(cur);
                            }
                        }
                    }
                }
                if in_leaves.len() == 1 {
                    let leaf = in_leaves[0];
                    resolve_ahs_val(
                        p,
                        body,
                        ahs_set,
                        def_block,
                        def_inst,
                        classify_direct,
                        is_pure_prologue_op,
                        leaf,
                        depth + 1,
                        visiting,
                        inputs,
                        input_seen,
                        prologue_steps,
                        prologue_seen,
                    )?;
                    prologue_steps.push(PrologueStep::Alias(v, leaf));
                    input_seen.insert(v);
                    visiting.remove(&v);
                    return Ok(());
                }
                let leaf_names: Vec<&str> = in_leaves
                    .iter()
                    .map(|l| match def_inst.get(l) {
                        Some(&(lb, Some(li))) => p.blocks[lb].insts[li].name(),
                        _ => "?",
                    })
                    .collect();
                let reg = p.blocks[pb]
                    .phis
                    .iter()
                    .find(|ph| ph.value == v)
                    .map(|ph| format!("{:?}", ph.reg))
                    .unwrap_or_default();
                return Err(format!(
                    "ahs_unclassified_in(phi(b{pb},{reg},in={leaf_names:?},out={}))",
                    out_leaves.len()
                ));
            }
            return Err("ahs_unclassified_in(unknown)".into());
        };
        let inst = &p.blocks[db].insts[di];
        if !is_pure_prologue_op(inst) {
            return Err(format!("ahs_unclassified_in({})", inst.name()));
        }
        if !prologue_seen.contains(&(db, di)) {
            for &(reg, r) in &inst.reads {
                if matches!(reg, Reg::S(106 | 107 | 124 | 126 | 127)) {
                    continue;
                }
                // Note: allow `Scc` carry-in (e.g. `s_addc_u32` reading `s_add_u32`'s `Scc`)!
                let is_dst = inst.writes.iter().any(|&(wr, _)| wr == reg);
                let is_implicit = is_dst
                    && match &inst.fields {
                        Fields::Valu(val) => !val.src.iter().any(|op| match (*op, reg) {
                            (Operand::Vector { reg: sr, dwords }, Reg::V(rr)) => {
                                rr >= sr && rr < sr + dwords
                            }
                            (Operand::Scalar { code, dwords }, Reg::S(rr)) => {
                                rr >= code && rr < code + dwords
                            }
                            _ => false,
                        }),
                        _ => false,
                    };
                if is_implicit {
                    continue;
                }
                resolve_ahs_val(
                    p,
                    body,
                    ahs_set,
                    def_block,
                    def_inst,
                    classify_direct,
                    is_pure_prologue_op,
                    r,
                    depth + 1,
                    visiting,
                    inputs,
                    input_seen,
                    prologue_steps,
                    prologue_seen,
                )?;
            }
            if prologue_seen.insert((db, di)) {
                prologue_steps.push(PrologueStep::Inst(db, di));
            }
        }
        visiting.remove(&v);
        Ok(())
    }

    let mut cand_ok = true;
    for v in ahs_in_list {
        if let Err(e) = resolve_ahs_val(
            p,
            body,
            &ahs_set,
            def_block,
            def_inst,
            &classify_direct,
            &is_pure_prologue_op,
            v,
            0,
            &mut visiting,
            &mut inputs,
            &mut input_seen,
            &mut prologue_steps,
            &mut prologue_seen,
        ) {
            last_err = e;
            cand_ok = false;
            break;
        }
    }
    if !cand_ok {
        continue;
    }

    return Ok(InlineAhsRegion {
        entry,
        merge,
        blocks: ahs_blocks,
        inputs,
        prologue_steps,
        probe_incoming,
        sentinel,
    });
    }
    Err(last_err)
}

/// Scans `p` for RT traversal loops that can be lifted to DXIL `RayQuery`.
pub(crate) fn detect(p: &Program) -> LiftedLoops {
    let mut out = LiftedLoops::default();
    if !hw_bvh() {
        return out;
    }

    // Map every defined SSA Value -> (block, Option<inst_idx>) (`None` for phi).
    let mut def_block: HashMap<Value, usize> = HashMap::new();
    let mut def_inst: HashMap<Value, (usize, Option<usize>)> = HashMap::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for phi in &block.phis {
            def_block.insert(phi.value, b);
            def_inst.insert(phi.value, (b, None));
        }
        for (i, inst) in block.insts.iter().enumerate() {
            for &(_, w) in &inst.writes {
                def_block.insert(w, b);
                def_inst.insert(w, (b, Some(i)));
            }
        }
    }

    let spill_vgprs: HashSet<u8> = HashSet::new();
    // Sort natural loops outermost-first (largest body first) so a 2-level
    // TLAS+BLAS outer loop is matched as one RayQuery before its nested inner
    // BLAS loop (whose ray is in object space).
    let mut loops: Vec<(usize, HashSet<usize>)> = natural_loops(p).into_iter().collect();
    loops.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut bvh_loops_seen = 0u32;
    let mut skip_reasons: Vec<String> = Vec::new();
    for (header, mut body) in loops {
        // Skip nested inner loops already absorbed by an outer lifted loop.
        if body.iter().any(|b| out.skipped.contains(b) || out.by_header.contains_key(b)) {
            continue;
        }
        let has_bvh = body.iter().any(|&b| {
            p.blocks[b]
                .insts
                .iter()
                .any(|inst| bvh_ray_operands(inst).is_some())
        });
        if !has_bvh {
            continue;
        }
        bvh_loops_seen += 1;
        // Must have exactly 1 outside-loop predecessor (preheader).
        let outside_preds: Vec<(usize, usize)> = p.blocks[header]
            .preds
            .iter()
            .enumerate()
            .filter(|&(_, &pred)| !body.contains(&pred))
            .map(|(idx, &pred)| (idx, pred))
            .collect();
        if outside_preds.len() != 1 {
            skip_reasons.push("multi_preheader".into());
            continue;
        }
        let (preheader_idx, preheader) = outside_preds[0];

        // Collect all outside-loop exit targets and resolve to a single merge block.
        let mut exits = HashSet::new();
        for &b in &body {
            for s in p.blocks[b].exit.successors() {
                if !body.contains(&s) {
                    exits.insert(s);
                }
            }
        }
        let Some((exit, trampolines)) = resolve_unique_exit(p, &body, &exits) else {
            skip_reasons.push(format!("multi_exit({})", exits.len()));
            continue;
        };
        for t in trampolines {
            body.insert(t);
        }

        // Collect all BVH intersect sites and check for alpha-test / escaping stores.
        let mut bvh_sites: Vec<([Value; 10], [Value; 4])> = Vec::new();
        let mut bvh_blocks: HashSet<usize> = HashSet::new();
        let mut alpha_blocks: HashSet<usize> = HashSet::new();
        let mut alpha_vals: Vec<Value> = Vec::new();
        let mut mem_vals: Vec<Value> = Vec::new();
        let mut skip_op: Option<&'static str> = None;
        for &b in &body {
            for inst in &p.blocks[b].insts {
                if is_alpha_sample(inst) {
                    alpha_blocks.insert(b);
                    for &(_, w) in &inst.writes {
                        alpha_vals.push(w);
                    }
                    if !hw_bvh_alpha() {
                        skip_op = Some("alpha_sample");
                        if !hw_bvh_diag() {
                            break;
                        }
                    }
                }
                if inst.name().starts_with("buffer_load") || inst.name().starts_with("global_load") {
                    for &(_, w) in &inst.writes {
                        mem_vals.push(w);
                    }
                }
                if is_escaping_store(inst) {
                    skip_op = Some("escaping_store");
                    break;
                }
                if let Some(ray_ops) = bvh_ray_operands(inst) {
                    let Fields::Image { data: Operand::Vector { reg: dst, .. }, .. } = &inst.fields else {
                        skip_op = Some("malformed_bvh");
                        break;
                    };
                    let mut res = [Value(0); 4];
                    let mut ok = true;
                    for k in 0..4u8 {
                        if let Some(w) = inst.write(Reg::V(dst + k)) {
                            res[k as usize] = w;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        skip_op = Some("malformed_bvh");
                        break;
                    }
                    bvh_blocks.insert(b);
                    bvh_sites.push((ray_ops, res));
                }
            }
            if skip_op.is_some() && !(hw_bvh_diag() && skip_op == Some("alpha_sample")) {
                break;
            }
        }
        if let Some(reason) = skip_op {
            if hw_bvh_diag() && reason == "alpha_sample" && !bvh_sites.is_empty() {
                let mut live_outs = Vec::new();
                let mut seen = HashSet::new();
                for (b, block) in p.blocks.iter().enumerate() {
                    if body.contains(&b) {
                        continue;
                    }
                    for phi in &block.phis {
                        for &arg in &phi.args {
                            if def_block.get(&arg).is_some_and(|db| body.contains(db)) && seen.insert(arg) {
                                live_outs.push(arg);
                            }
                        }
                    }
                    for inst in &block.insts {
                        for &(_, r) in &inst.reads {
                            if def_block.get(&r).is_some_and(|db| body.contains(db)) && seen.insert(r) {
                                live_outs.push(r);
                            }
                        }
                    }
                }
                let alpha_dep = live_outs
                    .iter()
                    .filter(|&&v| alpha_vals.iter().any(|&a| depends_on_in_body(p, &body, &def_inst, v, a)))
                    .count();
                let mem_dep = live_outs
                    .iter()
                    .filter(|&&v| mem_vals.iter().any(|&m| depends_on_in_body(p, &body, &def_inst, v, m)))
                    .count();
                let inv_ray = bvh_sites.iter().any(|&(ray_ops, _)| {
                    resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[0], true).is_some()
                        && (0..3).all(|k| {
                            resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[1 + k], false).is_some()
                                && resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[4 + k], false).is_some()
                        })
                });
                eprintln!(
                    "hw_bvh_diag: alpha_loop blocks={} bvh_sites={} alpha_writes={} inv_ray={} live_outs={} alpha_dep={} mem_dep={}",
                    body.len(),
                    bvh_sites.len(),
                    alpha_vals.len(),
                    inv_ray,
                    live_outs.len(),
                    alpha_dep,
                    mem_dep,
                );
            }
            skip_reasons.push(reason.into());
            continue;
        }
        if bvh_sites.is_empty() {
            continue;
        }

        // Find a BVH site whose world-space `(tmax, origin[0..3], direction[0..3])`
        // resolves cleanly outside `body` (handles both 1-site and 2-level TLAS+BLAS loops).
        let mut resolved_ray: Option<(Value, [Value; 3], [Value; 3])> = None;
        let mut fail_detail = String::new();
        let describe_val = |v: Value| -> String {
            match def_inst.get(&v) {
                Some(&(db, Some(i))) => p.blocks[db].insts[i].name().to_string(),
                Some(&(db, None)) => {
                    if db == header {
                        "header_phi".into()
                    } else {
                        "inner_phi".into()
                    }
                }
                None => "input".into(),
            }
        };
        for &(ray_ops, _) in &bvh_sites {
            let Some(tmax) = resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[0], true) else {
                fail_detail = format!("tmax={}", describe_val(ray_ops[0]));
                continue;
            };
            let mut origin = [Value(0); 3];
            let mut direction = [Value(0); 3];
            let mut ok = true;
            for k in 0..3 {
                let Some(o) = resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[1 + k], false) else {
                    fail_detail = format!("o{k}={}", describe_val(ray_ops[1 + k]));
                    ok = false;
                    break;
                };
                let Some(d) = resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, ray_ops[4 + k], false) else {
                    fail_detail = format!("d{k}={}", describe_val(ray_ops[4 + k]));
                    ok = false;
                    break;
                };
                origin[k] = o;
                direction[k] = d;
            }
            if ok {
                resolved_ray = Some((tmax, origin, direction));
                break;
            }
        }
        let Some((tmax, origin, direction)) = resolved_ray else {
            skip_reasons.push(format!("non_invariant_ray(sites={}, {fail_detail})", bvh_sites.len()));
            continue;
        };

        // Forward reachability from `exit` tracking which post-loop blocks can
        // execute lanes that were active in `body`:
        // 1. Collect `post_exit`: all blocks outside `body` reachable from `exit`.
        // 2. Walk from `exit`: at any `s_andn2_* S(126), saved, exec` +
        //    `s_cbranch_execz` whose `saved` mask was defined BEFORE `body`
        //    (neither in `body` nor in `post_exit`, i.e. an enclosing `if / else`),
        //    every lane active in `body` is guaranteed OFF throughout the `else`
        //    region (`not_taken .. taken`), so `active_blocks` follows only `taken`
        //    (the merge block after `else`). Post-loop `if / else` pairs have
        //    `saved` defined inside `post_exit` and visit both arms conservatively.
        let mut post_exit: HashSet<usize> = HashSet::new();
        let mut pe_work: Vec<usize> = vec![exit];
        post_exit.insert(exit);
        while let Some(b) = pe_work.pop() {
            for s in p.blocks[b].exit.successors() {
                if !body.contains(&s) && post_exit.insert(s) {
                    pe_work.push(s);
                }
            }
        }
        let mut active_blocks: HashSet<usize> = HashSet::new();
        let mut reach_work: Vec<usize> = vec![exit];
        active_blocks.insert(exit);
        while let Some(b) = reach_work.pop() {
            let blk = &p.blocks[b];
            let enclosing_else_flip = blk
                .insts
                .iter()
                .rev()
                .find(|ins| ins.writes.iter().any(|&(wr, _)| wr == Reg::S(126)))
                .filter(|ins| ins.name().starts_with("s_andn2_"))
                .is_some_and(|ins| {
                    let saved = ins.reads.iter().find(|&&(r, _)| !matches!(r, Reg::S(126 | 127)));
                    saved.is_some_and(|&(_, sv)| {
                        def_block
                            .get(&sv)
                            .is_none_or(|db| !body.contains(db) && !post_exit.contains(db))
                    })
                });
            let term_execz = blk
                .insts
                .last()
                .is_some_and(|ins| ins.name() == "s_cbranch_execz");
            if enclosing_else_flip
                && term_execz
                && let crate::ir::Exit::Branch { taken, .. } = blk.exit
            {
                if !body.contains(&taken) && active_blocks.insert(taken) {
                    reach_work.push(taken);
                }
            } else {
                for s in blk.exit.successors() {
                    if !body.contains(&s) && active_blocks.insert(s) {
                        reach_work.push(s);
                    }
                }
            }
        }

        // Collect every SSA value defined in `body` that is read outside `body`.
        // Track whether each value is actually read as a real operand (`real_live`)
        // vs only referenced by dead post-loop phis or implicit `(dst_reg, old_dst)`
        // lane-preservation reads on pure-overwrite ops (`!real_live` -> `Const(0)`),
        // and separately track reads in `active_blocks` (`real_live_active`).
        let mut live_out: Vec<Value> = Vec::new();
        let mut live_seen: HashSet<Value> = HashSet::new();
        let mut outside_phis: HashMap<Value, (usize, &[Value])> = HashMap::new();
        let mut live_work: Vec<(Value, &'static str)> = Vec::new();
        let mut live_visited: HashSet<Value> = HashSet::new();
        type ExecGuard = ([Option<Value>; 2], [Option<Value>; 2]);
        let mut active_work: Vec<(Value, (usize, &'static str), Option<ExecGuard>)> = Vec::new();
        let mut active_visited: HashSet<(Value, Option<ExecGuard>)> = HashSet::new();
        let block_guard = |start: usize| -> Option<ExecGuard> {
            let mut cur = start;
            for _ in 0..8 {
                let preds = &p.blocks[cur].preds;
                if preds.len() != 1 {
                    return None;
                }
                let pred = preds[0];
                if let Some((exec_b, mask_b, _, not_taken)) = saveexec_branch_info(p, pred)
                    && not_taken == cur
                {
                    return Some((exec_b, mask_b));
                }
                cur = pred;
            }
            None
        };
        for (b, block) in p.blocks.iter().enumerate() {
            if body.contains(&b) {
                continue;
            }
            let in_active = active_blocks.contains(&b);
            let b_guard = if in_active { block_guard(b) } else { None };
            for phi in &block.phis {
                outside_phis.insert(phi.value, (b, &phi.args));
                for &arg in &phi.args {
                    if def_block.get(&arg).is_some_and(|db| body.contains(db))
                        && live_seen.insert(arg)
                    {
                        live_out.push(arg);
                    }
                }
            }
            for inst in &block.insts {
                for &(reg, r) in &inst.reads {
                    let is_dst = inst.writes.iter().any(|&(wr, _)| wr == reg);
                    let is_implicit_overwrite = is_dst
                        && match &inst.fields {
                            Fields::Valu(val) => !val.src.iter().any(|op| match (*op, reg) {
                                (Operand::Vector { reg: sr, dwords }, Reg::V(rr)) => {
                                    rr >= sr && rr < sr + dwords
                                }
                                (Operand::Scalar { code, dwords }, Reg::S(rr)) => {
                                    rr >= code && rr < code + dwords
                                }
                                _ => false,
                            }),
                            // Global/buffer/image/ds/smem loads & samples overwrite their
                            // destination registers; `(dst_reg, old_dst)` is only for inactive lanes.
                            Fields::Image { .. } => {
                                !inst.name().contains("_store") && !inst.name().contains("_atomic")
                            }
                            _ if inst.name().contains("_load")
                                || inst.name().starts_with("ds_read")
                                || inst.name().starts_with("s_load")
                                || inst.name().starts_with("s_buffer_load") =>
                            {
                                true
                            }
                            _ => false,
                        };
                    if !is_implicit_overwrite {
                        if live_visited.insert(r) {
                            live_work.push((r, inst.name()));
                        }
                        if in_active && active_visited.insert((r, b_guard)) {
                            active_work.push((r, (b, inst.name()), b_guard));
                        }
                    }
                    if def_block.get(&r).is_some_and(|db| body.contains(db))
                        && live_seen.insert(r)
                    {
                        live_out.push(r);
                    }
                }
            }
        }
        let mut real_live: HashMap<Value, &'static str> = HashMap::new();
        while let Some((v, user)) = live_work.pop() {
            if def_block.get(&v).is_some_and(|db| body.contains(db)) {
                real_live.entry(v).or_insert(user);
            } else if let Some(&(_, args)) = outside_phis.get(&v) {
                for &a in args {
                    if live_visited.insert(a) {
                        live_work.push((a, user));
                    }
                }
            }
        }
        let mut real_live_active: HashMap<Value, (usize, &'static str)> = HashMap::new();
        while let Some((v, user, guard)) = active_work.pop() {
            if def_block.get(&v).is_some_and(|db| body.contains(db)) {
                real_live_active.entry(v).or_insert(user);
            } else if let Some(&(b_phi, args)) = outside_phis.get(&v) {
                let preds = &p.blocks[b_phi].preds;
                for (pi, &a) in args.iter().enumerate() {
                    // Correlated `s_and_saveexec` pruning: if the use is guarded by
                    // `exec_b & mask_b != 0` and this phi edge is the `execz` skip edge
                    // of `exec_a & mask_a == 0` with `mask_a == mask_b` and `exec_b ⊆ exec_a`,
                    // this phi edge is dynamically infeasible whenever the use executes.
                    if let Some((exec_b, mask_b)) = guard
                        && let Some(&pred) = preds.get(pi)
                        && let Some((exec_a, mask_a, taken, _)) = saveexec_branch_info(p, pred)
                        && taken == b_phi
                        && mask_a == mask_b
                        && exec_subset_of(p, &def_inst, exec_b, exec_a)
                    {
                        continue;
                    }
                    if active_visited.insert((a, guard)) {
                        active_work.push((a, user, guard));
                    }
                }
            }
        }

        let (inst_ptr_defs, tri_ptr_defs) = find_node_ptr_trackers(p, &body, &def_inst);

        // Helper: checks if `v` depends on channel `ch` (0=t_num, 1=det, 2=u_num, 3=v_num)
        // of ANY BVH intersect site in the loop.
        let dep_ch = |v: Value, ch: usize| -> bool {
            bvh_sites
                .iter()
                .any(|&(_, res)| depends_on_in_body(p, &body, &def_inst, v, res[ch]))
        };

        // Classify each live-out value. Reject if any live-out value is unknown.
        let mut outputs = Vec::with_capacity(live_out.len());
        let mut bad_out: Option<String> = None;
        for v in live_out {
            // Skip EXEC/SCC/M0/VCC control registers if they happen to appear as live-outs.
            if let Some(&(db, None)) = def_inst.get(&v)
                && let Some(phi) = p.blocks[db].phis.iter().find(|ph| ph.value == v)
                && matches!(phi.reg, Reg::Scc | Reg::S(106 | 107 | 124 | 126 | 127))
            {
                continue;
            }

            let is_extent = bvh_sites.iter().any(|&(ops, _)| v == ops[0]);
            let const_leaves = const_leaves_in_body(p, &body, &def_inst, v);
            let is_const_status = const_leaves
                .as_ref()
                .is_some_and(|cs| cs.contains(&1) && cs.iter().all(|&c| c == 0 || c == 1 || c == 2));
            let is_const_status_mask = const_leaves.as_ref().is_some_and(|cs| {
                cs.contains(&0xFFFF_FFFF) && cs.iter().all(|&c| c == 0 || c == 0xFFFF_FFFF)
            });
            let is_const_hit_kind = const_leaves
                .as_ref()
                .is_some_and(|cs| (cs.contains(&254) || cs.contains(&255)) && cs.iter().all(|&c| c == 0 || c == 254 || c == 255));
            let kind = if !real_live.contains_key(&v) {
                OutputKind::Const(0)
            } else if !real_live_active.contains_key(&v) {
                // `v` is ONLY read in post-loop `else`-branch blocks (`s_andn2_b* EXEC`),
                // i.e. strictly by lanes that were INACTIVE during `body`. For those
                // lanes, the register's exact value is its pre-loop `PassThrough(pre)`.
                let reg_of_v = match def_inst.get(&v) {
                    Some(&(db, None)) => p.blocks[db]
                        .phis
                        .iter()
                        .find(|ph| ph.value == v)
                        .map(|ph| ph.reg),
                    Some(&(db, Some(di))) => p.blocks[db].insts[di]
                        .writes
                        .iter()
                        .find(|&&(_, w)| w == v)
                        .map(|&(r, _)| r),
                    None => None,
                };
                let pre = reg_of_v.and_then(|reg| {
                    p.blocks[header]
                        .phis
                        .iter()
                        .find(|hph| hph.reg == reg)
                        .map(|hph| hph.args[preheader_idx])
                        .filter(|a| !def_block.get(a).is_some_and(|b| body.contains(b)))
                });
                match pre {
                    Some(p_val) => OutputKind::PassThrough(p_val),
                    None => OutputKind::Const(0),
                }
            } else if let Some(pre) = unchanged_passthrough(p, &body, &def_inst, v) {
                OutputKind::PassThrough(pre)
            } else if is_const_status || is_min3_status_cndmask(p, &body, &def_inst, v) {
                OutputKind::Status
            } else if is_const_status_mask {
                OutputKind::StatusMask
            } else if is_const_hit_kind || is_hit_kind_in_body(p, &body, &def_inst, v) {
                OutputKind::HitKind
            } else if copy_reaches_in_body(p, &body, &def_inst, v, &inst_ptr_defs) {
                OutputKind::InstNodePtr
            } else if copy_reaches_in_body(p, &body, &def_inst, v, &tri_ptr_defs) {
                OutputKind::TriNodePtr
            } else if is_extent || dep_ch(v, 0) {
                if dep_ch(v, 2) {
                    OutputKind::BaryU
                } else if dep_ch(v, 3) {
                    OutputKind::BaryV
                } else {
                    OutputKind::HitT
                }
            } else if dep_ch(v, 2) {
                OutputKind::BaryU
            } else if dep_ch(v, 3) {
                OutputKind::BaryV
            } else if dep_ch(v, 1) {
                OutputKind::Status
            } else {
                let is_status_phi = p.blocks[header].phis.iter().any(|ph| {
                    ph.value == v
                        && ph.args.iter().enumerate().any(|(idx, &a)| {
                            idx != preheader_idx && (dep_ch(a, 0) || dep_ch(a, 1))
                        })
                });
                let true_passthrough = match def_inst.get(&v) {
                    Some(&(db, None)) => p.blocks[db].phis.iter().find_map(|ph| {
                        if ph.value != v {
                            return None;
                        }
                        // `ir::WALK_REG` (`V(255)`) is victory-shader's own
                        // synthetic software-BVH walk-cycle counter; irrelevant
                        // once lifted to hardware `RayQuery`.
                        if ph.reg == Reg::V(255) {
                            return Some(OutputKind::Const(0));
                        }
                        let is_spill = matches!(ph.reg, Reg::V(r) if spill_vgprs.contains(&r));
                        // Find the preheader incoming value for `ph.reg`.
                        let pre = if db == header {
                            Some(ph.args[preheader_idx])
                        } else {
                            p.blocks[header]
                                .phis
                                .iter()
                                .find(|hph| hph.reg == ph.reg)
                                .map(|hph| hph.args[preheader_idx])
                                .or_else(|| {
                                    ph.args
                                        .iter()
                                        .copied()
                                        .find(|a| !def_block.get(a).is_some_and(|b| body.contains(b)))
                                })
                        };
                        if let Some(pre) = pre
                            && !def_block.get(&pre).is_some_and(|b| body.contains(b))
                        {
                            let unchanged = db == header
                                && ph
                                    .args
                                    .iter()
                                    .enumerate()
                                    .all(|(idx, &a)| idx == preheader_idx || a == v || a == pre);
                            if unchanged || is_spill {
                                return Some(OutputKind::PassThrough(pre));
                            }
                        } else if is_spill {
                            // Spill VGPR whose first lane write was inside `body`:
                            // loop-local scalar spills disappear when lifted.
                            return Some(OutputKind::Const(0));
                        }
                        None
                    }),
                    _ => None,
                };
                // Also recognize `v_mov_b32` of a constant or outside-loop value.
                let mov_output = match def_inst.get(&v) {
                    Some(&(db, Some(i))) if p.blocks[db].insts[i].name().starts_with("v_mov_b32") => {
                        let inst = &p.blocks[db].insts[i];
                        match &inst.fields {
                            Fields::Valu(val) => match val.src.first().copied() {
                                Some(Operand::Literal(bits)) => Some(OutputKind::Const(bits)),
                                Some(Operand::Const(c)) => crate::resource::inline(c).map(OutputKind::Const),
                                Some(Operand::Vector { reg, .. }) => inst
                                    .read(Reg::V(reg))
                                    .and_then(|r| {
                                        resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, r, false)
                                    })
                                    .map(OutputKind::PassThrough),
                                Some(Operand::Scalar { code, .. }) if code < 106 => inst
                                    .read(Reg::S(code))
                                    .and_then(|r| {
                                        resolve_outside(p, header, preheader_idx, &body, &def_block, &def_inst, r, false)
                                    })
                                    .map(OutputKind::PassThrough),
                                _ => None,
                            },
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if is_status_phi {
                    OutputKind::Status
                } else if let Some(pass) = true_passthrough {
                    pass
                } else if let Some(mo) = mov_output {
                    mo
                } else if is_step_counter(p, header, preheader_idx, &body, &def_block, &def_inst, v) {
                    // Pure software BVH traversal step counter (`steps += 1`):
                    // hardware `RayQuery` completes traversal in one op.
                    OutputKind::Const(1)
                } else {
                    let desc = match def_inst.get(&v) {
                        Some(&(db, Some(i))) => {
                            let inst = &p.blocks[db].insts[i];
                            if hw_bvh_diag() && inst.name().starts_with("v_cndmask") {
                                if let Fields::Valu(val) = &inst.fields {
                                    let d1 = val.src.get(1).and_then(|op| match *op {
                                        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)),
                                        Operand::Scalar { code, .. } if code < 106 => inst.read(Reg::S(code)),
                                        _ => None,
                                    }).map(|r| {
                                        let mut lvs: Vec<&'static str> = Vec::new();
                                        let mut st = vec![r];
                                        let mut vis = HashSet::new();
                                        while let Some(c) = st.pop() {
                                            if !vis.insert(c) || vis.len() > 64 { continue; }
                                            let Some(&(cb, ci)) = def_inst.get(&c) else { continue; };
                                            if !body.contains(&cb) {
                                                let tag = match ci { Some(ix) => p.blocks[cb].insts[ix].name(), None => "out_phi" };
                                                if !lvs.contains(&tag) && lvs.len() < 4 { lvs.push(tag); }
                                                continue;
                                            }
                                            match ci {
                                                None => {
                                                    if let Some(ph) = p.blocks[cb].phis.iter().find(|ph| ph.value == c) {
                                                        for &a in &ph.args { st.push(a); }
                                                    }
                                                }
                                                Some(ix) => {
                                                    let ni = &p.blocks[cb].insts[ix];
                                                    let nm = ni.name();
                                                    if (nm.starts_with("v_mov") || nm.starts_with("v_cndmask"))
                                                        && let Fields::Valu(nv) = &ni.fields
                                                    {
                                                        let tn = if nm.starts_with("v_cndmask") { 2 } else { 1 };
                                                        for nop in nv.src.iter().take(tn).copied() {
                                                            match nop {
                                                                Operand::Vector { reg, .. } => if let Some(nr) = ni.read(Reg::V(reg)) { st.push(nr); },
                                                                Operand::Scalar { code, .. } if code < 106 => if let Some(nr) = ni.read(Reg::S(code)) { st.push(nr); },
                                                                _ => {}
                                                            }
                                                        }
                                                    } else if !lvs.contains(&nm) && lvs.len() < 4 {
                                                        lvs.push(nm);
                                                    }
                                                }
                                            }
                                        }
                                        format!("{lvs:?}")
                                    }).unwrap_or_else(|| format!("{:?}", val.src.get(1)));
                                    format!("{}({:?},{d1})", inst.name(), val.src.first())
                                } else {
                                    inst.name().to_string()
                                }
                            } else {
                                inst.name().to_string()
                            }
                        }
                        Some(&(_db, None)) => {
                            let mut leaves: Vec<&'static str> = Vec::new();
                            let mut out_leaves: Vec<&'static str> = Vec::new();
                            let mut c_leaves: Vec<u32> = Vec::new();
                            let mut st = vec![v];
                            let mut vis = HashSet::new();
                            while let Some(c) = st.pop() {
                                if !vis.insert(c) || vis.len() > 64 {
                                    continue;
                                }
                                let Some(&(cb, ci)) = def_inst.get(&c) else {
                                    if !out_leaves.contains(&"arg") && out_leaves.len() < 4 {
                                        out_leaves.push("arg");
                                    }
                                    continue;
                                };
                                if !body.contains(&cb) {
                                    let tag = match ci {
                                        Some(ix) => p.blocks[cb].insts[ix].name(),
                                        None => "out_phi",
                                    };
                                    if !out_leaves.contains(&tag) && out_leaves.len() < 4 {
                                        out_leaves.push(tag);
                                    }
                                    continue;
                                }
                                match ci {
                                    None => {
                                        if let Some(ph) = p.blocks[cb].phis.iter().find(|ph| ph.value == c) {
                                            for &a in &ph.args {
                                                st.push(a);
                                            }
                                        }
                                    }
                                    Some(ix) => {
                                        let inst = &p.blocks[cb].insts[ix];
                                        let nm = inst.name();
                                        if (nm.starts_with("v_mov") || nm.starts_with("v_cndmask"))
                                            && let Fields::Valu(val) = &inst.fields
                                        {
                                            let tn = if nm.starts_with("v_cndmask") { 2 } else { 1 };
                                            for op in val.src.iter().take(tn).copied() {
                                                match op {
                                                    Operand::Vector { reg, .. } => {
                                                        if let Some(r) = inst.read(Reg::V(reg)) {
                                                            st.push(r);
                                                        }
                                                    }
                                                    Operand::Scalar { code, .. } if code < 106 => {
                                                        if let Some(r) = inst.read(Reg::S(code)) {
                                                            st.push(r);
                                                        }
                                                    }
                                                    Operand::Literal(bits) => {
                                                        if !c_leaves.contains(&bits) && c_leaves.len() < 4 {
                                                            c_leaves.push(bits);
                                                        }
                                                    }
                                                    Operand::Const(cc) => {
                                                        if let Some(bits) = crate::resource::inline(cc)
                                                            && !c_leaves.contains(&bits)
                                                            && c_leaves.len() < 4
                                                        {
                                                            c_leaves.push(bits);
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        } else if !leaves.contains(&nm) && leaves.len() < 4 {
                                            leaves.push(nm);
                                        }
                                    }
                                }
                            }
                            if leaves.is_empty() {
                                let out_n = vis.iter().filter(|c| def_inst.get(c).is_some_and(|(cb, _)| !body.contains(cb))).count();
                                format!("phi(vis={},out_n={out_n},out={out_leaves:?},c={c_leaves:?})", vis.len())
                            } else {
                                format!("phi(leaves={leaves:?})")
                            }
                        }
                        None => "unknown".into(),
                    };
                    let user = real_live_active
                        .get(&v)
                        .map(|(ub, un)| format!("b{ub}:{un}"))
                        .unwrap_or_else(|| real_live.get(&v).copied().unwrap_or("?").to_string());
                    if hw_bvh_diag() {
                        let reg = match def_inst.get(&v) {
                            Some(&(db, None)) => p.blocks[db]
                                .phis
                                .iter()
                                .find(|ph| ph.value == v)
                                .map(|ph| format!("{:?}", ph.reg))
                                .unwrap_or_else(|| "?".into()),
                            Some(&(db, Some(di))) => p.blocks[db].insts[di]
                                .writes
                                .iter()
                                .find(|&&(_, w)| w == v)
                                .map(|&(r, _)| format!("{r:?}"))
                                .unwrap_or_else(|| "?".into()),
                            None => "?".into(),
                        };
                        eprintln!(
                            "hw_bvh_diag:   bad_out header={header} exit={exit} v={v:?} reg={reg} desc={desc}@{user}"
                        );
                    }
                    bad_out = Some(format!("{desc}@{user}"));
                    if !hw_bvh_diag() {
                        break;
                    }
                    continue;
                }
            };
            outputs.push((v, kind));
        }

        if let Some(desc) = bad_out {
            if hw_bvh_diag() {
                eprintln!(
                    "hw_bvh_diag: unclassified header={header} exit={exit} bad={desc} classified_so_far={outputs:?}"
                );
            }
            skip_reasons.push(format!("unclassified_live_out({desc})"));
            continue;
        }
        if outputs.is_empty() {
            skip_reasons.push("no_live_outs".into());
            continue;
        }

        let ahs = if !alpha_blocks.is_empty() {
            match find_inline_ahs(
                p,
                header,
                &body,
                &alpha_blocks,
                &bvh_blocks,
                &bvh_sites,
                &def_block,
                &def_inst,
                &inst_ptr_defs,
                &tri_ptr_defs,
                &outputs,
            ) {
                Ok(region) => Some(region),
                Err(why) => {
                    if hw_bvh_diag() {
                        eprintln!("hw_bvh_diag: ahs_skip header={header} exit={exit} why={why}");
                    }
                    skip_reasons.push(why);
                    continue;
                }
            }
        } else {
            None
        };

        // Ensure no overlap with already-claimed loops.
        if body.iter().any(|b| out.skipped.contains(b) || out.by_header.contains_key(b)) {
            continue;
        }

        for &b in &body {
            if b != header {
                out.skipped.insert(b);
            }
        }
        out.by_header.insert(
            header,
            RtLoop {
                header,
                preheader,
                exit,
                body,
                origin,
                direction,
                tmax,
                tmin: None,
                mask: None,
                any_hit: false,
                ahs,
                outputs,
            },
        );
    }

    if bvh_loops_seen > 0 && !cfg!(test) {
        eprintln!(
            "hw_bvh: rt_lift scanned {bvh_loops_seen} bvh loop(s): lifted={}, skipped={skip_reasons:?}",
            out.by_header.len()
        );
    }

    out
}

impl<'a> Lower<'a> {
    /// If block `b` belongs to a lifted RT traversal loop (`VICTORY_HW_BVH=1`),
    /// either skips it (interior block) or emits DXIL SM 6.6 `RayQuery`
    /// (`TraceRayInline` + `Proceed`) and jumps to the loop's exit block.
    /// Returns `Ok(true)` if `b` was handled, `Ok(false)` to lower normally.
    pub(super) fn try_emit_rt_loop(&mut self, b: usize) -> Result<bool, Stop> {
        if self.rt_loops.skipped.contains(&b) {
            self.block[b] = None;
            return Ok(true);
        }
        let Some(rt) = self.rt_loops.by_header.get(&b).cloned() else {
            return Ok(false);
        };

        let cur = self.cur;
        let tlas = self.s.root_rtas_handle(SLOT_TLAS);

        let to_f32 = |l: &mut Self, v: Value| -> Result<V, Stop> {
            let iv = l.i32_of(v).map_err(|w| Stop::Fail(crate::ShaderError::Unsupported { offset: 0, what: w }))?;
            Ok(l.as_float(iv))
        };

        let ox = to_f32(self, rt.origin[0])?;
        let oy = to_f32(self, rt.origin[1])?;
        let oz = to_f32(self, rt.origin[2])?;
        let dx = to_f32(self, rt.direction[0])?;
        let dy = to_f32(self, rt.direction[1])?;
        let dz = to_f32(self, rt.direction[2])?;
        let tmax = to_f32(self, rt.tmax)?;
        let tmin = match rt.tmin {
            Some(v) => to_f32(self, v)?,
            None => self.s.m.f32(0.0f32.to_bits()),
        };
        let mask = match rt.mask {
            Some(v) => self
                .i32_of(v)
                .map_err(|w| Stop::Fail(crate::ShaderError::Unsupported { offset: 0, what: w }))?,
            None => self.s.m.i32(0xFF),
        };

        let mut flags = if rt.ahs.is_some() {
            ray_flags::NONE
        } else {
            ray_flags::FORCE_OPAQUE
        };
        if rt.any_hit {
            flags |= ray_flags::ACCEPT_FIRST_HIT_AND_END_SEARCH;
        }
        let rq = self.s.allocate_ray_query(cur, flags);
        let rf = self.s.m.i32(flags);
        self.s
            .ray_query_trace_inline(cur, rq, tlas, rf, mask, [ox, oy, oz], tmin, [dx, dy, dz], tmax);

        let loop_bb = self.s.m.new_block();
        let done_bb = self.s.m.new_block();
        self.s.m.terminate(cur, Term::Br(loop_bb));

        let more = self.s.ray_query_proceed(loop_bb, rq);
        if let Some(ahs) = &rt.ahs {
            let cand_check_bb = self.s.m.new_block();
            let ahs_setup_bb = self.s.m.new_block();
            let ahs_done_bb = self.s.m.new_block();
            let commit_bb = self.s.m.new_block();
            self.s.m.terminate(loop_bb, Term::CondBr(more, cand_check_bb, done_bb));

            let ctype = self.s.ray_query_candidate_type(cand_check_bb, rq);
            let k0 = self.s.m.i32(0);
            let is_tri = self.s.m.cmp(cand_check_bb, super::pred::EQ, ctype, k0);
            self.s
                .m
                .terminate(cand_check_bb, Term::CondBr(is_tri, ahs_setup_bb, loop_bb));

            // Materialize DXR 1.1 candidate inputs in `ahs_setup_bb`.
            let mut cand_t: Option<V> = None;
            let mut cand_bary: Option<[V; 2]> = None;
            let mut cand_hk: Option<V> = None;
            let mut cand_remap: Option<(V, V)> = None;
            let mut cand_tri: Option<V> = None;
            let mut ensure_cand_remap = |s: &mut super::super::shader::Shader| -> (V, V) {
                *cand_remap.get_or_insert_with(|| {
                    let remap = s.root_srv_handle(super::super::shader::SLOT_HW_REMAP);
                    let i_idx = s.ray_query_candidate_instance_index(ahs_setup_bb, rq);
                    let k3 = s.m.i32(3);
                    let byte = s.m.bin(ahs_setup_bb, super::Bin::Shl, i_idx, k3);
                    let iu = s.m.undef(s.t.i32);
                    let m2 = s.m.i8(0x3);
                    let align = s.m.i32(4);
                    let r = s.op(
                        ahs_setup_bb,
                        "rawBufferLoad.f32",
                        super::Attr::ReadOnly,
                        s.t.res_ret,
                        139,
                        &[remap, byte, iu, m2, align],
                    );
                    let f0 = s.m.extract(ahs_setup_bb, r, 0);
                    let f1 = s.m.extract(ahs_setup_bb, r, 1);
                    (
                        s.m.cast(ahs_setup_bb, Cast::Bitcast, f0, s.t.i32),
                        s.m.cast(ahs_setup_bb, Cast::Bitcast, f1, s.t.i32),
                    )
                })
            };
            for &(val, kind) in &ahs.inputs {
                let iv = match kind {
                    CandInput::HitT => *cand_t.get_or_insert_with(|| {
                        let f = self.s.ray_query_candidate_t(ahs_setup_bb, rq);
                        self.s.m.cast(ahs_setup_bb, Cast::Bitcast, f, self.s.t.i32)
                    }),
                    CandInput::BaryU => {
                        let [bu, _] = *cand_bary.get_or_insert_with(|| {
                            let [u, v] = self.s.ray_query_candidate_barycentrics(ahs_setup_bb, rq);
                            [
                                self.s.m.cast(ahs_setup_bb, Cast::Bitcast, u, self.s.t.i32),
                                self.s.m.cast(ahs_setup_bb, Cast::Bitcast, v, self.s.t.i32),
                            ]
                        });
                        bu
                    }
                    CandInput::BaryV => {
                        let [_, bv] = *cand_bary.get_or_insert_with(|| {
                            let [u, v] = self.s.ray_query_candidate_barycentrics(ahs_setup_bb, rq);
                            [
                                self.s.m.cast(ahs_setup_bb, Cast::Bitcast, u, self.s.t.i32),
                                self.s.m.cast(ahs_setup_bb, Cast::Bitcast, v, self.s.t.i32),
                            ]
                        });
                        bv
                    }
                    CandInput::HitKind => *cand_hk.get_or_insert_with(|| {
                        let ff = self.s.ray_query_candidate_front_face(ahs_setup_bb, rq);
                        let k254 = self.s.m.i32(254);
                        let k255 = self.s.m.i32(255);
                        self.s.m.select(ahs_setup_bb, ff, k254, k255)
                    }),
                    CandInput::InstNodePtr => ensure_cand_remap(&mut self.s).0,
                    CandInput::TriNodePtr => *cand_tri.get_or_insert_with(|| {
                        let (_, prim_base) = ensure_cand_remap(&mut self.s);
                        let p_idx = self.s.ray_query_candidate_primitive_index(ahs_setup_bb, rq);
                        let remap = self.s.root_srv_handle(super::super::shader::SLOT_HW_REMAP);
                        let k2 = self.s.m.i32(2);
                        let p_off = self.s.m.bin(ahs_setup_bb, super::Bin::Shl, p_idx, k2);
                        let byte = self.s.m.bin(ahs_setup_bb, super::Bin::Add, prim_base, p_off);
                        let iu = self.s.m.undef(self.s.t.i32);
                        let m1 = self.s.m.i8(0x1);
                        let align = self.s.m.i32(4);
                        let r = self.s.op(
                            ahs_setup_bb,
                            "rawBufferLoad.f32",
                            super::Attr::ReadOnly,
                            self.s.t.res_ret,
                            139,
                            &[remap, byte, iu, m1, align],
                        );
                        let f0 = self.s.m.extract(ahs_setup_bb, r, 0);
                        self.s.m.cast(ahs_setup_bb, Cast::Bitcast, f0, self.s.t.i32)
                    }),
                    CandInput::PassThrough(src) => self
                        .i32_of(src)
                        .map_err(|w| Stop::Fail(crate::ShaderError::Unsupported { offset: 0, what: w }))?,
                    CandInput::Const(bits) => self.s.m.i32(bits),
                };
                self.vals.insert(val, Val::I32(iv));
            }
            // Rematerialize any pure pre-AHS prologue ALU instructions & phi aliases in `ahs_setup_bb`.
            self.cur = ahs_setup_bb;
            for step in &ahs.prologue_steps {
                match *step {
                    PrologueStep::Inst(pb, pi) => {
                        self.cur_ir = pb;
                        self.inst(pb, pi)?;
                    }
                    PrologueStep::Alias(dst, src) => {
                        if let Some(dv) = self.vals.get(&src).cloned() {
                            self.vals.insert(dst, dv);
                        }
                    }
                }
            }
            let ahs_setup_tail = self.cur;

            // Allocate DXIL blocks for each IR block in `ahs.blocks`, temporarily
            // wire `self.block` so `self.exit(ab)` jumps to them (and `ahs.merge` -> `ahs_done_bb`).
            let mut ahs_bbs: HashMap<usize, usize> = HashMap::with_capacity(ahs.blocks.len());
            for &ab in &ahs.blocks {
                let bb = self.s.m.new_block();
                ahs_bbs.insert(ab, bb);
                self.block[ab] = Some(bb);
            }
            self.block[ahs.merge] = Some(ahs_done_bb);
            self.s.m.terminate(ahs_setup_tail, Term::Br(ahs_bbs[&ahs.entry]));

            // Lower each block in `ahs.blocks` in RPO order.
            let mut ahs_phis: Vec<(V, usize, usize)> = Vec::new();
            let mut ahs_tails: HashMap<usize, usize> = HashMap::with_capacity(ahs.blocks.len());
            for &ab in &ahs.blocks {
                self.cur = ahs_bbs[&ab];
                self.cur_ir = ab;
                for (pi, phi) in self.x.p.blocks[ab].phis.iter().enumerate() {
                    let val = match phi.reg {
                        Reg::S(126 | 127) => Val::Missing("a lane mask"),
                        Reg::Scc => {
                            let v = self.s.m.phi(self.cur, self.s.t.i1);
                            ahs_phis.push((v, ab, pi));
                            Val::Bit(v)
                        }
                        _ => {
                            let v = self.s.m.phi(self.cur, self.s.t.i32);
                            ahs_phis.push((v, ab, pi));
                            Val::I32(v)
                        }
                    };
                    self.vals.insert(phi.value, val);
                }
                let mut i = 0;
                while i < self.x.p.blocks[ab].insts.len() {
                    self.inst(ab, i)?;
                    if let Some(end) = self
                        .idx
                        .sections
                        .get(&ab)
                        .and_then(|s| s.get(&i))
                        .map(|s| s.end)
                    {
                        for j in i + 1..end {
                            self.section_inst(ab, j, i);
                        }
                        i = end;
                        continue;
                    }
                    i += 1;
                }
                ahs_tails.insert(ab, self.cur);
                self.exit(ab)?;
            }

            // Fill internal phis of `ahs.blocks`.
            for (phi_v, ab, pi) in ahs_phis {
                let phi = &self.x.p.blocks[ab].phis[pi];
                let mut incoming = Vec::new();
                for (&pred, &arg) in self.x.p.blocks[ab].preds.iter().zip(phi.args.iter()) {
                    if let Some(&pred_bb) = ahs_tails.get(&pred) {
                        let v = if matches!(phi.reg, Reg::Scc) {
                            match self.vals.get(&arg) {
                                Some(&Val::Bit(bv)) => bv,
                                _ => self.s.m.bool(false),
                            }
                        } else {
                            self.i32_of(arg).unwrap_or_else(|_| self.s.m.i32(0))
                        };
                        incoming.push((v, pred_bb));
                    }
                }
                self.s.m.set_phi(phi_v, incoming);
            }

            // Restore `self.block` entries for `ahs.blocks` and `ahs.merge` to `None`.
            for &ab in &ahs.blocks {
                self.block[ab] = None;
            }
            self.block[ahs.merge] = None;
            self.cur_ir = b;

            // Evaluate commit probe in `ahs_done_bb`: if `probe != sentinel`, commit!
            let probe_val = if ahs.probe_incoming.len() == 1 {
                let (_, pv) = ahs.probe_incoming[0];
                self.i32_of(pv).unwrap_or_else(|_| self.s.m.i32(ahs.sentinel))
            } else {
                let pv_phi = self.s.m.phi(ahs_done_bb, self.s.t.i32);
                let mut inc = Vec::with_capacity(ahs.probe_incoming.len());
                for &(pred, arg) in &ahs.probe_incoming {
                    if let Some(&pred_bb) = ahs_tails.get(&pred) {
                        let av = self.i32_of(arg).unwrap_or_else(|_| self.s.m.i32(ahs.sentinel));
                        inc.push((av, pred_bb));
                    }
                }
                self.s.m.set_phi(pv_phi, inc);
                pv_phi
            };
            let sent = self.s.m.i32(ahs.sentinel);
            let accepted = self.s.m.cmp(ahs_done_bb, super::pred::NE, probe_val, sent);
            self.s
                .m
                .terminate(ahs_done_bb, Term::CondBr(accepted, commit_bb, loop_bb));

            self.s.ray_query_commit_non_opaque_triangle(commit_bb, rq);
            self.s.m.terminate(commit_bb, Term::Br(loop_bb));
        } else {
            self.s.m.terminate(loop_bb, Term::CondBr(more, loop_bb, done_bb));
        }

        // Query committed-hit state in `done_bb`.
        let status = self.s.ray_query_committed_status(done_bb, rq);
        let zero = self.s.m.i32(0);
        let hit_bool = self.s.m.cmp(done_bb, super::pred::NE, status, zero);

        let f_zero = self.s.m.f32(0.0f32.to_bits());
        let raw_t = self.s.ray_query_committed_t(done_bb, rq);
        let hit_t = self.s.m.select(done_bb, hit_bool, raw_t, tmax);
        let [raw_u, raw_v] = self.s.ray_query_committed_barycentrics(done_bb, rq);
        let bary_u = self.s.m.select(done_bb, hit_bool, raw_u, f_zero);
        let bary_v = self.s.m.select(done_bb, hit_bool, raw_v, f_zero);

        let mut inst_id: Option<V> = None;
        let mut prim_idx: Option<V> = None;
        let mut remap_pair: Option<(V, V)> = None;
        let mut ensure_remap = |s: &mut super::super::shader::Shader| -> (V, V) {
            *remap_pair.get_or_insert_with(|| {
                let remap = s.root_srv_handle(super::super::shader::SLOT_HW_REMAP);
                let raw_i_idx = s.ray_query_committed_instance_index(done_bb, rq);
                // Guard against undefined/0xFFFFFFFF instance index on ray miss:
                // root SRVs are unbounded, so an unguarded negative/huge offset
                // faults the GPU VM.
                let i_idx = s.m.select(done_bb, hit_bool, raw_i_idx, zero);
                let k3 = s.m.i32(3);
                let byte = s.m.bin(done_bb, super::Bin::Shl, i_idx, k3);
                let iu = s.m.undef(s.t.i32);
                let m2 = s.m.i8(0x3);
                let align = s.m.i32(4);
                let r = s.op(
                    done_bb,
                    "rawBufferLoad.f32",
                    super::Attr::ReadOnly,
                    s.t.res_ret,
                    139,
                    &[remap, byte, iu, m2, align],
                );
                let f0 = s.m.extract(done_bb, r, 0);
                let f1 = s.m.extract(done_bb, r, 1);
                let inst_ptr = s.m.cast(done_bb, Cast::Bitcast, f0, s.t.i32);
                let prim_base = s.m.cast(done_bb, Cast::Bitcast, f1, s.t.i32);
                (inst_ptr, prim_base)
            })
        };

        for (val, kind) in &rt.outputs {
            let i32_val = match kind {
                OutputKind::Status => status,
                OutputKind::StatusMask => {
                    self.lane_bits.insert(*val, hit_bool);
                    let neg1 = self.s.m.i32(0xFFFF_FFFF);
                    self.s.m.select(done_bb, hit_bool, neg1, zero)
                }
                OutputKind::HitT => self.s.m.cast(done_bb, Cast::Bitcast, hit_t, self.s.t.i32),
                OutputKind::BaryU => self.s.m.cast(done_bb, Cast::Bitcast, bary_u, self.s.t.i32),
                OutputKind::BaryV => self.s.m.cast(done_bb, Cast::Bitcast, bary_v, self.s.t.i32),
                OutputKind::HitKind => {
                    let ff = self.s.ray_query_committed_front_face(done_bb, rq);
                    let k254 = self.s.m.i32(254);
                    let k255 = self.s.m.i32(255);
                    let hk = self.s.m.select(done_bb, ff, k254, k255);
                    self.s.m.select(done_bb, hit_bool, hk, zero)
                }
                OutputKind::InstNodePtr => {
                    let (inst_ptr, _) = ensure_remap(&mut self.s);
                    self.s.m.select(done_bb, hit_bool, inst_ptr, zero)
                }
                OutputKind::TriNodePtr => {
                    let (_, prim_base) = ensure_remap(&mut self.s);
                    let raw_p_idx = *prim_idx.get_or_insert_with(|| {
                        self.s.ray_query_committed_primitive_index(done_bb, rq)
                    });
                    let p_idx = self.s.m.select(done_bb, hit_bool, raw_p_idx, zero);
                    let remap = self.s.root_srv_handle(super::super::shader::SLOT_HW_REMAP);
                    let k2 = self.s.m.i32(2);
                    let p_off = self.s.m.bin(done_bb, super::Bin::Shl, p_idx, k2);
                    let raw_byte = self.s.m.bin(done_bb, super::Bin::Add, prim_base, p_off);
                    let byte = self.s.m.select(done_bb, hit_bool, raw_byte, zero);
                    let iu = self.s.m.undef(self.s.t.i32);
                    let m1 = self.s.m.i8(0x1);
                    let align = self.s.m.i32(4);
                    let r = self.s.op(
                        done_bb,
                        "rawBufferLoad.f32",
                        super::Attr::ReadOnly,
                        self.s.t.res_ret,
                        139,
                        &[remap, byte, iu, m1, align],
                    );
                    let f0 = self.s.m.extract(done_bb, r, 0);
                    let tri_ptr = self.s.m.cast(done_bb, Cast::Bitcast, f0, self.s.t.i32);
                    self.s.m.select(done_bb, hit_bool, tri_ptr, zero)
                }
                OutputKind::InstanceId => *inst_id.get_or_insert_with(|| {
                    let raw = self.s.ray_query_committed_instance_id(done_bb, rq);
                    self.s.m.select(done_bb, hit_bool, raw, zero)
                }),
                OutputKind::PrimitiveIndex => *prim_idx.get_or_insert_with(|| {
                    let raw = self.s.ray_query_committed_primitive_index(done_bb, rq);
                    self.s.m.select(done_bb, hit_bool, raw, zero)
                }),
                OutputKind::FrontFace => {
                    let ff_i1 = self.s.ray_query_committed_front_face(done_bb, rq);
                    let ff = self.s.m.cast(done_bb, Cast::ZExt, ff_i1, self.s.t.i32);
                    self.s.m.select(done_bb, hit_bool, ff, zero)
                }
                OutputKind::PassThrough(src) => {
                    if let Some(&lb) = self.lane_bits.get(src) {
                        self.lane_bits.insert(*val, lb);
                    }
                    self.i32_of(*src)
                        .map_err(|w| Stop::Fail(crate::ShaderError::Unsupported { offset: 0, what: w }))?
                }
                OutputKind::Const(bits) => {
                    self.lane_bits.insert(*val, self.s.m.bool(*bits != 0));
                    self.s.m.i32(*bits)
                }
            };
            self.vals.insert(*val, Val::I32(i32_val));
        }

        // Jump directly to `rt.exit`.
        let exit_bb = self.block[rt.exit].expect("exit block exists");
        self.s.m.terminate(done_bb, Term::Br(exit_bb));
        self.tail[b] = Some(done_bb);
        self.cur = done_bb;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx10::{Cache, Instruction, Operand};
    use crate::ir::{Block, Exit, Phi};

    fn dummy_inst(name: &'static str, fields: Fields, reads: Vec<(Reg, Value)>, writes: Vec<(Reg, Value)>) -> Inst {
        Inst {
            machine: Instruction::synthetic(name),
            fields,
            reads,
            writes,
        }
    }

    fn nop_fields() -> Fields {
        Fields::Sopp { imm: 0 }
    }

    /// Builds a minimal synthetic SSA `Program` with a software BVH4 traversal
    /// loop (`preheader -> header -> body -> header`, `header -> exit`) and
    /// verifies `rt_lift::detect` matches it and classifies all 4 outputs.
    fn make_synthetic_bvh_program(with_alpha_sample: bool) -> Program {
        // Values:
        //  0..2: origin (ox, oy, oz)
        //  3..5: dir (dx, dy, dz)
        //  6..8: inv_dir
        //  9: tmax
        //  10: init_node_lo, 11: init_node_hi, 12: zero
        //  13: phi node_lo, 14: phi best_t, 15: phi hit, 16: phi bary_u, 17: phi bary_v
        //  18..21: bvh_res[0..4] (t_num, det, u_num, v_num)
        //  22: rcp_det, 23: cand_t, 24: cand_u, 25: cand_v
        //  26: next_t, 27: next_hit, 28: next_u, 29: next_v, 30: next_node_lo
        let inputs: Vec<(Reg, Value)> = (0..13u8).map(|r| (Reg::V(r), Value(u32::from(r)))).collect();

        let preheader = Block {
            offset: 0,
            preds: vec![],
            phis: vec![],
            insts: vec![],
            exit: Exit::Jump(1),
        };

        let header = Block {
            offset: 4,
            preds: vec![0, 2],
            phis: vec![
                Phi { reg: Reg::V(10), value: Value(13), args: vec![Value(10), Value(30)] },
                Phi { reg: Reg::V(9), value: Value(14), args: vec![Value(9), Value(26)] },
                Phi { reg: Reg::V(12), value: Value(15), args: vec![Value(12), Value(27)] },
                Phi { reg: Reg::V(13), value: Value(16), args: vec![Value(12), Value(28)] },
                Phi { reg: Reg::V(14), value: Value(17), args: vec![Value(12), Value(29)] },
            ],
            insts: vec![],
            exit: Exit::Branch { taken: 2, not_taken: 3 },
        };

        let bvh_inst = dummy_inst(
            "image_bvh64_intersect_ray",
            Fields::Image {
                data: Operand::Vector { reg: 20, dwords: 4 },
                addr: vec![Operand::Vector { reg: 10, dwords: 12 }],
                rsrc: Operand::Scalar { code: 0, dwords: 4 },
                sampler: None,
                dmask: 0xf,
                dim: 0,
                unorm: false,
                r128: false,
                a16: false,
                d16: false,
                tfe: false,
                lwe: false,
                cache: Cache::default(),
            },
            vec![
                (Reg::V(10), Value(13)), // ptr_lo
                (Reg::V(11), Value(11)), // ptr_hi
                (Reg::V(12), Value(14)), // extent = best_t
                (Reg::V(13), Value(0)),  // ox
                (Reg::V(14), Value(1)),  // oy
                (Reg::V(15), Value(2)),  // oz
                (Reg::V(16), Value(3)),  // dx
                (Reg::V(17), Value(4)),  // dy
                (Reg::V(18), Value(5)),  // dz
                (Reg::V(19), Value(6)),  // inv_x
                (Reg::V(20), Value(7)),  // inv_y
                (Reg::V(21), Value(8)),  // inv_z
            ],
            vec![
                (Reg::V(20), Value(18)), // t_num
                (Reg::V(21), Value(19)), // det
                (Reg::V(22), Value(20)), // u_num
                (Reg::V(23), Value(21)), // v_num
            ],
        );

        let mut body_insts = vec![
            bvh_inst,
            dummy_inst("v_rcp_f32", nop_fields(), vec![(Reg::V(21), Value(19))], vec![(Reg::V(24), Value(22))]),
            dummy_inst(
                "v_mul_f32",
                nop_fields(),
                vec![(Reg::V(20), Value(18)), (Reg::V(24), Value(22))],
                vec![(Reg::V(25), Value(23))],
            ),
            dummy_inst(
                "v_mul_f32",
                nop_fields(),
                vec![(Reg::V(22), Value(20)), (Reg::V(24), Value(22))],
                vec![(Reg::V(26), Value(24))],
            ),
            dummy_inst(
                "v_mul_f32",
                nop_fields(),
                vec![(Reg::V(23), Value(21)), (Reg::V(24), Value(22))],
                vec![(Reg::V(27), Value(25))],
            ),
            dummy_inst(
                "v_cndmask_b32",
                nop_fields(),
                vec![(Reg::V(9), Value(14)), (Reg::V(25), Value(23))],
                vec![(Reg::V(9), Value(26))],
            ),
            dummy_inst(
                "v_cndmask_b32",
                nop_fields(),
                vec![(Reg::V(12), Value(15)), (Reg::V(24), Value(22))],
                vec![(Reg::V(12), Value(27))],
            ),
            dummy_inst(
                "v_cndmask_b32",
                nop_fields(),
                vec![(Reg::V(13), Value(16)), (Reg::V(26), Value(24))],
                vec![(Reg::V(13), Value(28))],
            ),
            dummy_inst(
                "v_cndmask_b32",
                nop_fields(),
                vec![(Reg::V(14), Value(17)), (Reg::V(27), Value(25))],
                vec![(Reg::V(14), Value(29))],
            ),
            dummy_inst("v_mov_b32", nop_fields(), vec![(Reg::V(10), Value(13))], vec![(Reg::V(10), Value(30))]),
        ];
        if with_alpha_sample {
            body_insts.push(dummy_inst("image_sample_lz", nop_fields(), vec![], vec![]));
        }

        let body = Block {
            offset: 8,
            preds: vec![1],
            phis: vec![],
            insts: body_insts,
            exit: Exit::Jump(1),
        };

        let exit = Block {
            offset: 64,
            preds: vec![1],
            phis: vec![],
            insts: vec![dummy_inst(
                "s_nop",
                nop_fields(),
                vec![
                    (Reg::V(9), Value(14)),
                    (Reg::V(12), Value(15)),
                    (Reg::V(13), Value(16)),
                    (Reg::V(14), Value(17)),
                ],
                vec![],
            )],
            exit: Exit::End,
        };

        Program {
            wave64: false,
            vgprs: 32,
            blocks: vec![preheader, header, body, exit],
            inputs,
        }
    }

    #[test]
    fn detect_lifts_opaque_bvh_loop_and_rejects_alpha_test() {
        let opaque = make_synthetic_bvh_program(false);

        // Off by default -> no lift.
        with_hw_bvh(false, || {
            let lifted = detect(&opaque);
            assert!(lifted.by_header.is_empty());
        });

        // Enabled -> matches opaque loop cleanly.
        with_hw_bvh(true, || {
            let lifted = detect(&opaque);
            assert_eq!(lifted.by_header.len(), 1);
            let rt = lifted.by_header.get(&1).expect("header 1 lifted");
            assert_eq!(rt.preheader, 0);
            assert_eq!(rt.exit, 3);
            assert_eq!(rt.origin, [Value(0), Value(1), Value(2)]);
            assert_eq!(rt.direction, [Value(3), Value(4), Value(5)]);
            assert_eq!(rt.tmax, Value(9));
            assert!(lifted.skipped.contains(&2));
            assert_eq!(rt.outputs.len(), 4);
            assert!(rt.outputs.contains(&(Value(14), OutputKind::HitT)));
            assert!(rt.outputs.contains(&(Value(15), OutputKind::Status)));
            assert!(rt.outputs.contains(&(Value(16), OutputKind::BaryU)));
            assert!(rt.outputs.contains(&(Value(17), OutputKind::BaryV)));
        });

        // Alpha-tested loop (contains `image_sample_lz`) -> rejected safely!
        let alpha = make_synthetic_bvh_program(true);
        with_hw_bvh(true, || {
            let lifted = detect(&alpha);
            assert!(lifted.by_header.is_empty());
        });
    }

    #[test]
    fn step_counter_inc_by_one_lifts_but_general_add_is_rejected() {
        use crate::gfx10::Valu;
        let mut p = make_synthetic_bvh_program(false);
        // Add a header phi `V(30) = phi(pre=Value(0), back=Value(40))` and
        // `Value(40) = v_add_nc_u32(Value(39), 1)` inside body, live-out to exit.
        p.blocks[1].phis.push(Phi {
            reg: Reg::V(30),
            value: Value(39),
            args: vec![Value(0), Value(40)],
        });
        let make_valu = |src1: Operand| {
            Fields::Valu(Valu {
                dst: Some(Operand::Vector { reg: 30, dwords: 1 }),
                src: vec![Operand::Vector { reg: 30, dwords: 1 }, src1],
                abs: 0,
                neg: 0,
                neg_hi: 0,
                omod: 0,
                clamp: false,
                carry: None,
                opsel: 0,
                opsel_hi: 0,
                sdwa: None,
                dpp: None,
            })
        };
        p.blocks[2].insts.push(dummy_inst(
            "v_add_nc_u32",
            make_valu(Operand::Literal(1)),
            vec![(Reg::V(30), Value(39))],
            vec![(Reg::V(30), Value(40))],
        ));
        p.blocks[3].insts[0].reads.push((Reg::V(30), Value(39)));
        with_hw_bvh(true, || {
            let lifted = detect(&p);
            assert_eq!(lifted.by_header.len(), 1);
            let rt = lifted.by_header.get(&1).expect("step counter loop lifted");
            assert!(rt.outputs.contains(&(Value(39), OutputKind::Const(1))));
        });

        // Change `+ 1` to `+ V(1)` (a general accumulator, NOT a step counter) -> MUST reject!
        p.blocks[2].insts.last_mut().unwrap().fields =
            make_valu(Operand::Vector { reg: 1, dwords: 1 });
        with_hw_bvh(true, || {
            let lifted = detect(&p);
            assert!(lifted.by_header.is_empty(), "non-counter v_add_nc_u32 must be rejected");
        });
    }

    #[test]
    fn inspect_scarlett_bin_if_env_set() {
        let Some(path) = std::env::var_os("VICTORY_TEST_SCARLETT_BIN") else {
            return;
        };
        let bytes = std::fs::read(&path).expect("read scarlett bin");
        let container = crate::Container::parse(&bytes).expect("parse dxbc");
        let dxil = container
            .part(crate::FourCC::DXIL)
            .or(container.part(crate::FourCC::ACCC))
            .expect("DXIL part");
        let progs = crate::native_programs(dxil.data).expect("native_programs");
        for (i, np) in progs.iter().enumerate() {
            let ir = crate::spill::build(np).expect("spill::build");
            eprintln!("prog[{i}]: blocks={} vgprs={} wave64={}", ir.blocks.len(), ir.vgprs, ir.wave64);
            with_hw_bvh(true, || {
                let lifted = detect(&ir);
                eprintln!("prog[{i}]: lifted={} skipped_blocks={}", lifted.by_header.len(), lifted.skipped.len());
                for (h, rt) in &lifted.by_header {
                    eprintln!("  header={h} exit={} outputs={:?}", rt.exit, rt.outputs);
                }
                let translated = crate::emit::translate(&bytes).expect("emit::translate lifted shader");
                eprintln!("prog[{i}]: translated DXIL len={} bytes", translated.dxil.len());
            });
        }
    }

    #[test]
    fn inspect_scarlett_dir_if_env_set() {
        let Some(dir) = std::env::var_os("VICTORY_TEST_SCARLETT_DIR") else {
            return;
        };
        let filter_out = std::env::var_os("VICTORY_FILTER_RT_OUT");
        if let Some(ref out_dir) = filter_out {
            std::fs::create_dir_all(out_dir).expect("create filter out dir");
        }
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "bin"))
            .collect();
        entries.sort();
        let mut rt_shaders = 0usize;
        let mut lifted_shaders = 0usize;
        let mut total_loops = 0usize;
        let mut lifted_loops = 0usize;
        let mut lifted_ahs = 0usize;
        let mut translate_ok = 0usize;
        let mut translate_err = 0usize;
        let do_translate = std::env::var_os("VICTORY_TEST_TRANSLATE").is_some_and(|v| v == "1");
        with_hw_bvh(true, || {
            with_hw_bvh_alpha(true, || {
                for path in &entries {
                    let Ok(bytes) = std::fs::read(path) else { continue };
                    let Ok(container) = crate::Container::parse(&bytes) else { continue };
                    let Some(dxil) = container.part(crate::FourCC::DXIL).or(container.part(crate::FourCC::ACCC)) else {
                        continue;
                    };
                    let Ok(progs) = crate::native_programs(dxil.data) else { continue };
                    let mut is_rt = false;
                    let mut shader_lifted = 0usize;
                    for np in &progs {
                        let Ok(ir) = crate::spill::build(np) else { continue };
                        let has_bvh = ir.blocks.iter().any(|b| b.insts.iter().any(|i| bvh_ray_operands(i).is_some()));
                        if !has_bvh {
                            continue;
                        }
                        is_rt = true;
                        let loops = natural_loops(&ir);
                        for (_, body) in &loops {
                            if body.iter().any(|&b| ir.blocks[b].insts.iter().any(|i| bvh_ray_operands(i).is_some())) {
                                total_loops += 1;
                            }
                        }
                        let lifted = detect(&ir);
                        shader_lifted += lifted.by_header.len();
                        lifted_loops += lifted.by_header.len();
                        lifted_ahs += lifted.by_header.values().filter(|r| r.ahs.is_some()).count();
                    }
                    if is_rt {
                        rt_shaders += 1;
                        if let Some(ref out_dir) = filter_out {
                            let dst = std::path::Path::new(out_dir).join(path.file_name().unwrap());
                            let _ = std::fs::copy(path, dst);
                        }
                        if shader_lifted > 0 {
                            lifted_shaders += 1;
                            if do_translate {
                                match crate::emit::translate(&bytes) {
                                    Ok(_) => translate_ok += 1,
                                    Err(e) => {
                                        translate_err += 1;
                                        eprintln!("TRANSLATE ERR {:?}: {e:?}", path.file_name());
                                    }
                                }
                            }
                        }
                    }
                }
            });
        });
        eprintln!(
            "SUMMARY: rt_shaders={rt_shaders} lifted_shaders={lifted_shaders} lifted_loops={lifted_loops} (ahs={lifted_ahs}) / total_bvh_loops={total_loops} translate_ok={translate_ok} translate_err={translate_err}"
        );
    }
}
