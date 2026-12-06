//! A host list's D3D12 list, with barrier calls joined
//! (`VICTORY_COALESCE_BARRIERS=1`; off by default).
//!
//! The state changes the host asks for (`crate::list::ensure_state`, the
//! aliasing before a texture's first upload) and the title's own barriers
//! wait here instead of going to the list at once; they go, in the order
//! they were asked for, in one call, at the next use of the list for
//! anything else. Every use goes through [`Rec`]'s `Deref`, so nothing is
//! recorded before a barrier asked for earlier. In a replay of capture
//! replay5 joining the calls that had no work between them saved 2.4 ms of
//! 79.5 (2,490 calls joined, 1,619 of them a texture's state change after
//! its upload followed by the next texture's aliasing).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

/// Opt-in barrier coalescing and redundant UAV-barrier deduplication
/// (`VICTORY_COALESCE_BARRIERS=1`; off by default).
pub(crate) fn coalesce_barriers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COALESCE_BARRIERS").is_some_and(|v| v == "1"))
}

/// Barriers held. Their resources are borrowed: the list's states hold the
/// textures (`HostList::transition`), and the title's barriers name what
/// the title keeps alive until the list has run.
struct Held(Vec<D3D12_RESOURCE_BARRIER>);

// SAFETY: borrowed interface pointers of free-threaded objects.
unsafe impl Send for Held {}

/// Since the last frame-rate line: barrier calls asked for while held, and
/// calls made of them.
pub(crate) static STATS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) struct Rec {
    list: ID3D12GraphicsCommandList,
    precise: std::sync::OnceLock<Option<ID3D12GraphicsCommandList7>>,
    any: AtomicBool,
    held: Mutex<Held>,
}

impl Rec {
    pub(crate) fn new(list: ID3D12GraphicsCommandList) -> Self {
        Self {
            list,
            precise: std::sync::OnceLock::new(),
            any: AtomicBool::new(false),
            held: Mutex::new(Held(Vec::new())),
        }
    }

    pub(crate) fn precise(&self) -> Option<&ID3D12GraphicsCommandList7> {
        use windows::core::Interface;
        let list = self
            .precise
            .get_or_init(|| {
                if crate::waits::precise() {
                    self.list.cast().ok()
                } else {
                    None
                }
            })
            .as_ref()?;
        if self.any.load(Relaxed) {
            self.flush();
        }
        Some(list)
    }

    /// Records `barriers` now, or holds them for the next use of the list.
    ///
    /// # Safety
    /// As `ResourceBarrier`'s: an open list, live resources.
    pub(crate) unsafe fn barriers(&self, barriers: &[D3D12_RESOURCE_BARRIER]) {
        if barriers.is_empty() {
            return;
        }
        if !coalesce_barriers() {
            // (What was held while it was on goes first.)
            if self.any.load(Relaxed) {
                self.flush();
            }
            // SAFETY: the caller's.
            unsafe { self.list.ResourceBarrier(barriers) };
            return;
        }
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        STATS[0].fetch_add(1, Relaxed);
        // If every incoming barrier is a UAV barrier already covered by a
        // held global or same-resource UAV barrier, skip it entirely.
        if !held.0.is_empty() && barriers.iter().all(|b| uav_covered(&held.0, b)) {
            return;
        }
        // A resource whose state changes again (or aliases/transitions after a
        // held barrier on the same resource): flush what is held first so no
        // single ResourceBarrier call holds two conflicting transitions on one
        // resource.
        if !held.0.is_empty() && conflicts(&held.0, barriers) {
            // SAFETY: the barriers were asked for on this open list, in order;
            // their resources are alive (`Held`).
            unsafe { self.list.ResourceBarrier(&held.0) };
            held.0.clear();
            STATS[1].fetch_add(1, Relaxed);
        }
        for b in barriers {
            if uav_covered(&held.0, b) {
                continue;
            }
            // SAFETY: a plain copy of the description; nothing is released
            // through it (its resource pointers are borrowed, `ManuallyDrop`).
            held.0.push(unsafe { std::ptr::read(b) });
        }
        if !held.0.is_empty() {
            self.any.store(true, Relaxed);
        }
    }

    /// What is held goes to the list, in one call.
    fn flush(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        self.any.store(false, Relaxed);
        if held.0.is_empty() {
            return;
        }
        // SAFETY: the barriers were asked for on this open list, in order;
        // their resources are alive (`Held`).
        unsafe { self.list.ResourceBarrier(&held.0) };
        held.0.clear();
        STATS[1].fetch_add(1, Relaxed);
    }
}

/// Resource interface pointers named by a barrier (up to 2 for aliasing).
fn barrier_resources(b: &D3D12_RESOURCE_BARRIER) -> [Option<usize>; 2] {
    use windows::core::Interface;
    // SAFETY: the union's member matches `b.Type`; pointer reads only.
    unsafe {
        match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => [
                b.Anonymous
                    .Transition
                    .pResource
                    .as_ref()
                    .map(|r| r.as_raw() as usize),
                None,
            ],
            D3D12_RESOURCE_BARRIER_TYPE_ALIASING => [
                b.Anonymous
                    .Aliasing
                    .pResourceBefore
                    .as_ref()
                    .map(|r| r.as_raw() as usize),
                b.Anonymous
                    .Aliasing
                    .pResourceAfter
                    .as_ref()
                    .map(|r| r.as_raw() as usize),
            ],
            D3D12_RESOURCE_BARRIER_TYPE_UAV => [
                b.Anonymous
                    .UAV
                    .pResource
                    .as_ref()
                    .map(|r| r.as_raw() as usize),
                None,
            ],
            _ => [None, None],
        }
    }
}

/// True if `b` is a UAV barrier already covered by a held global UAV barrier
/// (`pResource == None`) or a held UAV barrier on the same resource.
fn uav_covered(held: &[D3D12_RESOURCE_BARRIER], b: &D3D12_RESOURCE_BARRIER) -> bool {
    if b.Type != D3D12_RESOURCE_BARRIER_TYPE_UAV {
        return false;
    }
    let target = barrier_resources(b)[0];
    held.iter().any(|h| {
        if h.Type != D3D12_RESOURCE_BARRIER_TYPE_UAV {
            return false;
        }
        let existing = barrier_resources(h)[0];
        existing.is_none() || existing == target
    })
}

/// True if any incoming non-UAV barrier touches a resource already referenced
/// by a held barrier (so held barriers must flush first).
fn conflicts(held: &[D3D12_RESOURCE_BARRIER], incoming: &[D3D12_RESOURCE_BARRIER]) -> bool {
    for b in incoming {
        if b.Type == D3D12_RESOURCE_BARRIER_TYPE_UAV {
            continue;
        }
        for r in barrier_resources(b).into_iter().flatten() {
            if held
                .iter()
                .any(|h| barrier_resources(h).into_iter().flatten().any(|hr| hr == r))
            {
                return true;
            }
        }
    }
    false
}

impl std::ops::Deref for Rec {
    type Target = ID3D12GraphicsCommandList;

    /// The list, with what is held recorded first.
    fn deref(&self) -> &ID3D12GraphicsCommandList {
        if self.any.load(Relaxed) {
            self.flush();
        }
        &self.list
    }
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let [asked, made] = [0, 1].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    if asked > 0.0 {
        tracing::info!("barrier calls per frame: {asked:.0} asked for, {made:.0} made of them");
    }
}
