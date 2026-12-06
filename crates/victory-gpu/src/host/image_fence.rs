use std::collections::HashMap;
use std::sync::atomic::{
    AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{LazyLock, Mutex};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DIMENSION_BUFFER, ID3D12Resource};
use windows::core::Interface;

static AUDIT: LazyLock<bool> = LazyLock::new(|| crate::switch::on("VICTORY_IMAGE_FENCE_AUDIT"));
static SENT: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static LATEST: AtomicU64 = AtomicU64::new(0);
static COMPUTE_SENT: AtomicU64 = AtomicU64::new(0);
static COMPUTE_DONE: AtomicU64 = AtomicU64::new(0);
static COMPUTE_LATEST: AtomicU64 = AtomicU64::new(0);
static BIRTH: LazyLock<[Mutex<HashMap<usize, (u64, u64)>>; 32]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::default()));
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(super) fn sending(value: u64) {
    SENT.store(value, Release);
}

pub(super) fn sending_compute(value: u64) {
    COMPUTE_SENT.store(value, Release);
}

fn done(host: &super::Host) -> u64 {
    // SAFETY: plain fence query on our direct fence.
    let value = unsafe { host.fence.GetCompletedValue() };
    if value == u64::MAX {
        super::fail(format_args!("device removed at image publication"));
    }
    DONE.fetch_max(value, AcqRel);
    value
}

fn done_compute(host: &super::Host) -> u64 {
    let Some(cf) = &host.compute_fence else {
        return u64::MAX;
    };
    // SAFETY: plain fence query on our async compute fence.
    let value = unsafe { cf.GetCompletedValue() };
    if value == u64::MAX {
        super::fail(format_args!("device removed at compute image publication"));
    }
    COMPUTE_DONE.fetch_max(value, AcqRel);
    value
}

fn shard(raw: usize) -> &'static Mutex<HashMap<usize, (u64, u64)>> {
    &BIRTH[(raw >> 4 ^ raw >> 12) % BIRTH.len()]
}

/// Snapshots the currently in-flight `(direct_fence, compute_fence)` values
/// (`0` for any queue with no pending work). Used when creating pooled
/// `ID3D12Heap` texture blocks so placed textures carved from the block
/// inherit the heap's BO-publication fence before any descriptor is published.
pub(crate) fn snapshot() -> (u64, u64) {
    let d_cut = SENT.load(Acquire);
    let c_cut = COMPUTE_SENT.load(Acquire);
    let d_pending = d_cut > DONE.load(Acquire);
    let c_pending = c_cut > COMPUTE_DONE.load(Acquire);
    if !d_pending && !c_pending {
        return (0, 0);
    }
    let Some(host) = super::HOST.get().and_then(Option::as_ref) else {
        return (0, 0);
    };
    let d_completed = if d_pending {
        done(host)
    } else {
        DONE.load(Acquire)
    };
    let c_completed = if c_pending {
        done_compute(host)
    } else {
        COMPUTE_DONE.load(Acquire)
    };
    let d_need = if d_cut > d_completed { d_cut } else { 0 };
    let c_need = if c_cut > c_completed { c_cut } else { 0 };
    (d_need, c_need)
}

/// Registers a newly created texture resource (e.g. a placed texture inside a
/// pooled `ID3D12Heap`) with the `(d_need, c_need)` fences that were in flight
/// when its backing allocation was created.
pub(crate) fn register(texture: &ID3D12Resource, d_need: u64, c_need: u64) {
    let d_done = DONE.load(Acquire);
    let c_done = COMPUTE_DONE.load(Acquire);
    let d_need = if d_need > d_done { d_need } else { 0 };
    let c_need = if c_need > c_done { c_need } else { 0 };
    if d_need == 0 && c_need == 0 {
        return;
    }
    let raw = texture.as_raw() as usize;
    let mut map = shard(raw).lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (dv, cv)| *dv > d_done || *cv > c_done);
    map.insert(raw, (d_need, c_need));
    if d_need > 0 {
        LATEST.fetch_max(d_need, Release);
    }
    if c_need > 0 {
        COMPUTE_LATEST.fetch_max(c_need, Release);
    }
    STATS[0].fetch_add(1, Relaxed);
}

pub(super) fn allocated(object: &impl Interface) {
    let (d_need, c_need) = snapshot();
    if d_need == 0 && c_need == 0 {
        return;
    }
    let Ok(texture) = object.cast::<ID3D12Resource>() else {
        return;
    };
    // SAFETY: a live D3D12 resource.
    if unsafe { texture.GetDesc() }.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return;
    }
    register(&texture, d_need, c_need);
}

fn pending(texture: &ID3D12Resource) -> Option<(&'static super::Host, u64, u64)> {
    let d_last = DONE.load(Acquire);
    let c_last = COMPUTE_DONE.load(Acquire);
    if LATEST.load(Acquire) <= d_last && COMPUTE_LATEST.load(Acquire) <= c_last {
        return None;
    }
    let raw = texture.as_raw() as usize;
    let (d_cut, c_cut) = shard(raw)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&raw)
        .copied()?;
    let d_may = d_cut > d_last;
    let c_may = c_cut > c_last;
    if !d_may && !c_may {
        return None;
    }
    let host = super::HOST.get()?.as_ref()?;
    let d_wait = if d_may && d_cut > done(host) {
        d_cut
    } else {
        0
    };
    let c_wait = if c_may && c_cut > done_compute(host) {
        c_cut
    } else {
        0
    };
    (d_wait > 0 || c_wait > 0).then_some((host, d_wait, c_wait))
}

pub(crate) fn before(texture: &ID3D12Resource) {
    let Some((host, d_cut, c_cut)) = pending(texture) else {
        return;
    };
    let at = std::time::Instant::now();
    if d_cut > 0 {
        // SAFETY: our direct fence; null event waits synchronously until `d_cut`.
        if let Err(e) = unsafe { host.fence.SetEventOnCompletion(d_cut, HANDLE::default()) } {
            super::fail(format_args!("could not wait for image publication: {e}"));
        }
        if done(host) < d_cut {
            super::fail(format_args!("image publication fence incomplete"));
        }
    }
    if c_cut > 0
        && let Some(cf) = &host.compute_fence
    {
        // SAFETY: our compute fence; null event waits synchronously until `c_cut`.
        if let Err(e) = unsafe { cf.SetEventOnCompletion(c_cut, HANDLE::default()) } {
            super::fail(format_args!(
                "could not wait for compute image publication: {e}"
            ));
        }
        if done_compute(host) < c_cut {
            super::fail(format_args!("compute image publication fence incomplete"));
        }
    }
    let us = at.elapsed().as_micros() as u64;
    STATS[1].fetch_add(1, Relaxed);
    STATS[2].fetch_add(us, Relaxed);
    STATS[3].fetch_max(us, Relaxed);
}

pub(crate) fn published(resource: Option<&ID3D12Resource>) {
    if !*AUDIT {
        return;
    }
    if let Some(texture) = resource {
        STATS[4].fetch_add(1, Relaxed);
        if pending(texture).is_some() {
            STATS[5].fetch_add(1, Relaxed);
        }
    }
}

pub(super) fn status() {
    if !*AUDIT {
        return;
    }
    let [births, waits, wait_us, max_us, observed, exposed] =
        STATS.each_ref().map(|x| x.load(Relaxed));
    tracing::info!(
        births,
        waits,
        wait_us,
        max_us,
        observed,
        exposed,
        "shared descriptor image fences"
    );
}
