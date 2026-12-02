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

/// Which `RayQuery` committed-hit result a loop-live-out SSA value represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // InstanceId/PrimitiveIndex wired as instance-load patterns expand.
pub(crate) enum OutputKind {
    /// Committed hit status (`0` = miss, `1` = triangle hit).
    Status,
    /// Committed ray distance `t` (or `tmax` on miss).
    HitT,
    /// Committed triangle barycentric `u` (`0.0` on miss).
    BaryU,
    /// Committed triangle barycentric `v` (`0.0` on miss).
    BaryV,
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

/// A matched opaque RT traversal loop ready to be lowered to DXIL `RayQuery`.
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

/// Returns `true` if `inst` is a pure `+1` integer increment (`v_add_nc_u32(target, 1)`
/// or `v_add_nc_u32(1, target)`) with no other non-constant inputs.
fn is_inc_of(inst: &Inst, target: Value) -> bool {
    if !inst.name().starts_with("v_add_nc_u32") {
        return false;
    }
    let Fields::Valu(val) = &inst.fields else {
        return false;
    };
    if val.src.len() < 2 {
        return false;
    }
    let is_one = |op: Operand| match op {
        Operand::Literal(1) => true,
        Operand::Const(c) => crate::resource::inline(c) == Some(1),
        _ => false,
    };
    let reads_target = |op: Operand| match op {
        Operand::Vector { reg, .. } => inst.read(Reg::V(reg)) == Some(target),
        _ => false,
    };
    (reads_target(val.src[0]) && is_one(val.src[1]))
        || (reads_target(val.src[1]) && is_one(val.src[0]))
}

/// Checks whether a live-out `v` is a pure software BVH traversal step counter:
/// either a header phi `ph = phi(pre, inc)` where every back-edge `inc` is `ph`
/// or `v_add_nc_u32(ph, 1)`, OR the `v_add_nc_u32(ph, 1)` instruction itself.
/// Any non-`+1` add (e.g. a real accumulator) returns `false`.
fn is_step_counter(
    p: &Program,
    header: usize,
    preheader_idx: usize,
    body: &HashSet<usize>,
    def_block: &HashMap<Value, usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    v: Value,
) -> bool {
    let check_phi = |phi_val: Value| -> bool {
        let Some(ph) = p.blocks[header].phis.iter().find(|ph| ph.value == phi_val) else {
            return false;
        };
        let pre = ph.args[preheader_idx];
        if def_block.get(&pre).is_some_and(|b| body.contains(b)) {
            return false;
        }
        let mut saw_inc = false;
        for (idx, &arg) in ph.args.iter().enumerate() {
            if idx == preheader_idx || arg == phi_val {
                continue;
            }
            match def_inst.get(&arg) {
                Some(&(db, Some(i))) if body.contains(&db) && is_inc_of(&p.blocks[db].insts[i], phi_val) => {
                    saw_inc = true;
                }
                _ => return false,
            }
        }
        saw_inc
    };
    match def_inst.get(&v) {
        Some(&(db, None)) if db == header => check_phi(v),
        Some(&(db, Some(i))) if body.contains(&db) => {
            let inst = &p.blocks[db].insts[i];
            if !inst.name().starts_with("v_add_nc_u32") {
                return false;
            }
            p.blocks[header]
                .phis
                .iter()
                .any(|ph| is_inc_of(inst, ph.value) && check_phi(ph.value))
        }
        _ => false,
    }
}

/// Checks whether `target` depends on `source` inside `body` (bounded BFS
/// backwards through instruction reads and phis within `body`).
fn depends_on_in_body(
    p: &Program,
    body: &HashSet<usize>,
    def_inst: &HashMap<Value, (usize, Option<usize>)>,
    target: Value,
    source: Value,
) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![target];
    while let Some(cur) = stack.pop() {
        if cur == source {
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
                // Phi in `b`.
                if let Some(phi) = p.blocks[b].phis.iter().find(|ph| ph.value == cur) {
                    for &a in &phi.args {
                        stack.push(a);
                    }
                }
            }
            Some(i) => {
                // Stop at the BVH intersect instruction itself so outputs
                // (`bvh_res[0..3]`) don't cross-contaminate through loop-carried
                // `best_t` read by the intersect op.
                let inst = &p.blocks[b].insts[i];
                if inst.name().starts_with("image_bvh") {
                    continue;
                }
                for &(reg, r) in &inst.reads {
                    // Skip implicit EXEC/M0 control reads so the BFS stays on
                    // actual data dependencies instead of walking mask chains.
                    if matches!(reg, Reg::S(124 | 126 | 127)) {
                        continue;
                    }
                    stack.push(r);
                }
            }
        }
    }
    false
}

/// Scans `p` for opaque BVH traversal loops that can be lifted to DXIL `RayQuery`.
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
        let mut alpha_vals: Vec<Value> = Vec::new();
        let mut mem_vals: Vec<Value> = Vec::new();
        let mut skip_op: Option<&'static str> = None;
        for &b in &body {
            for inst in &p.blocks[b].insts {
                if is_alpha_sample(inst) {
                    for &(_, w) in &inst.writes {
                        alpha_vals.push(w);
                    }
                    skip_op = Some("alpha_sample");
                    if !hw_bvh_diag() {
                        break;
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

        // Collect every SSA value defined in `body` that is read outside `body`.
        let mut live_out: Vec<Value> = Vec::new();
        let mut live_seen: HashSet<Value> = HashSet::new();
        for (b, block) in p.blocks.iter().enumerate() {
            if body.contains(&b) {
                continue;
            }
            for phi in &block.phis {
                for &arg in &phi.args {
                    if def_block.get(&arg).is_some_and(|db| body.contains(db)) && live_seen.insert(arg) {
                        live_out.push(arg);
                    }
                }
            }
            for inst in &block.insts {
                for &(_, r) in &inst.reads {
                    if def_block.get(&r).is_some_and(|db| body.contains(db)) && live_seen.insert(r) {
                        live_out.push(r);
                    }
                }
            }
        }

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
            let kind = if is_extent || dep_ch(v, 0) {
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
                        && ph.args.iter().enumerate().any(|(idx, &a)| idx != preheader_idx && dep_ch(a, 0))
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
                        Some(&(db, Some(i))) => p.blocks[db].insts[i].name().to_string(),
                        Some(&(db, None)) => {
                            let info = p.blocks[db]
                                .phis
                                .iter()
                                .find(|ph| ph.value == v)
                                .map(|ph| {
                                    let back = ph
                                        .args
                                        .iter()
                                        .enumerate()
                                        .find(|&(idx, _)| db != header || idx != preheader_idx)
                                        .and_then(|(_, a)| def_inst.get(a))
                                        .map(|&(bb, ii)| match ii {
                                            Some(ix) => p.blocks[bb].insts[ix].name(),
                                            None => "phi",
                                        })
                                        .unwrap_or("ext");
                                    format!("{:?},back={back}", ph.reg)
                                })
                                .unwrap_or_default();
                            format!("phi({info})")
                        }
                        None => "unknown".into(),
                    };
                    bad_out = Some(desc);
                    break;
                }
            };
            outputs.push((v, kind));
        }

        if let Some(desc) = bad_out {
            skip_reasons.push(format!("unclassified_live_out({desc})"));
            continue;
        }
        if outputs.is_empty() {
            skip_reasons.push("no_live_outs".into());
            continue;
        }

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

        let mut flags = ray_flags::FORCE_OPAQUE;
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
        self.s.m.terminate(loop_bb, Term::CondBr(more, loop_bb, done_bb));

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

        for (val, kind) in &rt.outputs {
            let i32_val = match kind {
                OutputKind::Status => status,
                OutputKind::HitT => self.s.m.cast(done_bb, Cast::Bitcast, hit_t, self.s.t.i32),
                OutputKind::BaryU => self.s.m.cast(done_bb, Cast::Bitcast, bary_u, self.s.t.i32),
                OutputKind::BaryV => self.s.m.cast(done_bb, Cast::Bitcast, bary_v, self.s.t.i32),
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
                OutputKind::PassThrough(src) => self
                    .i32_of(*src)
                    .map_err(|w| Stop::Fail(crate::ShaderError::Unsupported { offset: 0, what: w }))?,
                OutputKind::Const(bits) => self.s.m.i32(*bits),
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
                vec![(Reg::V(12), Value(15)), (Reg::V(21), Value(19))],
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
            });
        }
    }
}
