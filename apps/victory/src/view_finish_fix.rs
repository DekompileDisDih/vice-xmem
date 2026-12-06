//! Stops the title's view finish job (`frameheap_view_finish_fill_items`, RVA
//! `0x3_1890`) from spinning forever when an entry's object is absent from the
//! frame's instance map (e.g. right after the binoculars scene in chapter 1,
//! Donny / the boat mission).
//!
//! Ported from `larp-amd` commit `cf2ef8f5` (Molier).
//!
//! `VICTORY_VIEW_FINISH_FIX=0`: disabled. On by default when the prologue at
//! RVA `0x3_1890` matches the known build.

#![cfg(windows)]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const VIEW_FINISH_RVA: usize = 0x3_1890;
const PROLOGUE: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55]; // push r15; push r14; push r13

const VIEW_AT: usize = 0x184;
const LISTS: usize = 0x856_3F08;
const LIST_STRIDE: usize = 16;
const COUNT_AT: usize = 4;
const ENTRIES_AT: usize = 8;
const ENTRY_SIZE: usize = 24;
const ENTRY_OBJECT_AT: usize = 0;
const ENTRY_ENTITY_AT: usize = 8;
const SKIP_AT: usize = 0x33C;
const SKIP_BIT: u8 = 4;
const MAP: usize = 0x876_FC48;
const MAP_GROUP: usize = 0x90;
const POOL_AT: usize = 0x30;
const POOLS: usize = 0xABB_E7C0;
const POOL_STRIDE_AT: usize = 8;
const POOL_GENERATIONS_AT: usize = 0x28;
const WALK_GUARD: usize = 1 << 20;

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static UNHELD: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn load<T: Copy>(addr: usize) -> T {
    // SAFETY: caller guarantees `addr` is a readable title address.
    unsafe { (addr as *const T).read_unaligned() }
}

#[inline]
unsafe fn global<T: Copy>(addr: usize) -> T {
    // SAFETY: caller guarantees `addr` is a readable title global.
    unsafe { (addr as *const T).read_volatile() }
}

/// The key of `object` in the frame's instance map as the finish job forms it.
unsafe fn instance_key(image: usize, object: usize, pool: usize) -> Option<u32> {
    if object == 0 {
        return Some(0x1FFFF);
    }
    // SAFETY: title pool descriptor table and per-pool generation array.
    unsafe {
        let descriptor: usize = global(image + POOLS + size_of::<u64>() * (pool & 0x1F));
        if descriptor == 0 {
            return None;
        }
        let base: usize = load(descriptor);
        let stride = load::<u32>(descriptor + POOL_STRIDE_AT) as usize;
        let generations: usize = load(descriptor + POOL_GENERATIONS_AT);
        if stride == 0 || generations == 0 || object < base {
            return None;
        }
        let index = ((object - base) / stride) as u32 & 0x1FFFF;
        let generation: u32 = load(generations + size_of::<u32>() * index as usize);
        Some(index | (pool as u32 & 0x1F) << 17 | (generation << 5) & 0xFFC0_0000)
    }
}

/// Whether the frame's instance map holds `key`, stopping at an empty control byte.
unsafe fn map_holds(image: usize, key: u32) -> bool {
    // SAFETY: title instance map globals and groups within `groups_n`.
    unsafe {
        let groups_n = global::<u32>(image + MAP);
        let groups: usize = global(image + MAP + size_of::<u64>());
        if groups_n == 0 || groups == 0 || !groups_n.is_power_of_two() {
            return false;
        }
        let mut h = key ^ (key >> 16);
        h = h.wrapping_mul(0x85EB_CA6B);
        h ^= h >> 13;
        h = h.wrapping_mul(0xC2B2_AE35);
        h ^= h >> 16;
        let tag = (h & 0x7F) as u8;
        let mut group = (h >> 7) & (groups_n - 1);
        for _ in 0..groups_n {
            let at = groups + MAP_GROUP * group as usize;
            let mut empty = false;
            for i in 0..16 {
                let control: u8 = load(at + i);
                if control == tag && load::<u32>(at + 16 + 8 * i) == key {
                    return true;
                }
                empty |= control == 0x80;
            }
            if empty {
                return false;
            }
            group = (group + 1) & (groups_n - 1);
        }
        false
    }
}

extern "system" fn view_finish_detour(vis: usize) -> u64 {
    let tramp = TRAMPOLINE.load(Ordering::Acquire);
    // SAFETY: `tramp` is the executable trampoline written by `install`.
    let original: extern "system" fn(usize) -> u64 = unsafe { std::mem::transmute(tramp) };
    let image = IMAGE_BASE.load(Ordering::Acquire);
    if vis == 0 || image == 0 {
        return original(vis);
    }
    // SAFETY: `vis` is the title's view descriptor at entry to its finish job;
    // the view's list is exclusively read by this job and restored before return.
    unsafe {
        let view = load::<i32>(vis + VIEW_AT);
        if view < 0 {
            return original(vis);
        }
        let list = image + LISTS + LIST_STRIDE * view as usize;
        let count = global::<u32>(list + COUNT_AT) as usize;
        let entries: usize = global(list + ENTRIES_AT);
        if entries == 0 || count == 0 || count > WALK_GUARD {
            return original(vis);
        }
        let unheld = |i: usize| -> Option<(usize, u32, usize)> {
            let entry = entries + ENTRY_SIZE * i;
            let entity: usize = load(entry + ENTRY_ENTITY_AT);
            if entity != 0 && load::<u8>(entity + SKIP_AT) & SKIP_BIT != 0 {
                return None;
            }
            let object: usize = load(entry + ENTRY_OBJECT_AT);
            let pool = if object == 0 {
                0
            } else {
                load::<u8>(object + POOL_AT) as usize
            };
            let key = instance_key(image, object, pool)?;
            (!map_holds(image, key)).then_some((object, key, pool))
        };
        let Some(first) = (0..count).find(|&i| unheld(i).is_some()) else {
            return original(vis);
        };
        let words = ENTRY_SIZE / size_of::<u64>();
        let mut kept: Vec<u64> = Vec::with_capacity(count * words);
        let mut left = 0usize;
        for i in 0..count {
            let entry = entries + ENTRY_SIZE * i;
            if i >= first
                && let Some((object, key, pool)) = unheld(i)
            {
                left += 1;
                let n = UNHELD.fetch_add(1, Ordering::Relaxed);
                if n < 32 {
                    let entity: usize = load(entry + ENTRY_ENTITY_AT);
                    tracing::warn!(
                        "view finish: instance map lacks entry {i} of view {view}'s {count} \
                         (object {object:#x}, pool {pool}, key {key:#010x}, entity {entity:#x}); \
                         skipping to prevent infinite spin (case {})",
                        n + 1,
                    );
                }
                continue;
            }
            kept.extend_from_slice(std::slice::from_raw_parts(entry as *const u64, words));
        }
        let entries_at = (list + ENTRIES_AT) as *mut usize;
        let count_at = (list + COUNT_AT) as *mut u32;
        entries_at.write_volatile(kept.as_ptr() as usize);
        count_at.write_volatile((count - left) as u32);
        let result = original(vis);
        entries_at.write_volatile(entries);
        count_at.write_volatile(count as u32);
        result
    }
}

/// Installs the view-finish guard if `VICTORY_VIEW_FINISH_FIX` is not `"0"` and
/// the prologue at RVA `0x3_1890` matches the expected title build.
///
/// # Safety
/// `image_base` must point to the mapped title image of length `image_size`
/// before title code begins executing.
pub unsafe fn apply_asked(image_base: usize, image_size: usize) {
    // `VICTORY_VIEW_FINISH_FIX=0`: disable the chapter-1 boat-mission
    // view-finish infinite-spin guard.
    if std::env::var_os("VICTORY_VIEW_FINISH_FIX")
        .as_deref()
        .is_some_and(|v| v == "0")
    {
        return;
    }
    if VIEW_FINISH_RVA + PROLOGUE.len() > image_size {
        return;
    }
    let target = image_base + VIEW_FINISH_RVA;
    // SAFETY: readable code inside the mapped image, bounds checked above.
    let head = unsafe { std::slice::from_raw_parts(target as *const u8, PROLOGUE.len()) };
    if head != PROLOGUE {
        return;
    }

    // Allocate an executable page within ±2 GiB holding:
    //   [0..20]  trampoline: 6 prologue bytes + `jmp qword ptr [rip+0]` + target+6
    //   [32..46] relay:      `jmp qword ptr [rip+0]` + view_finish_detour
    let Some(page_addr) = victory_loader::console_insn::near(target) else {
        tracing::warn!("view_finish_fix: near executable allocation failed; guard not installed");
        return;
    };
    let page = page_addr as *mut u8;
    // SAFETY: `page` is at least 4 KiB RWX allocated by `console_insn::near`.
    let relay = unsafe { page.add(32) };
    let Some(jump_bytes) = victory_loader::console_insn::jump(target, relay as usize) else {
        tracing::warn!("view_finish_fix: trampoline out of ±2 GiB range; guard not installed");
        return;
    };

    // SAFETY: `page` is a freshly allocated RWX buffer.
    unsafe {
        // Trampoline at page+0: original 6 bytes + FF 25 00 00 00 00 + (target + 6)
        std::ptr::copy_nonoverlapping(PROLOGUE.as_ptr(), page, PROLOGUE.len());
        let tail = page.add(PROLOGUE.len());
        tail.write(0xFF);
        tail.add(1).write(0x25);
        tail.add(2).cast::<u32>().write_unaligned(0);
        tail.add(6)
            .cast::<usize>()
            .write_unaligned(target + PROLOGUE.len());

        // Relay at page+32: FF 25 00 00 00 00 + view_finish_detour
        relay.write(0xFF);
        relay.add(1).write(0x25);
        relay.add(2).cast::<u32>().write_unaligned(0);
        relay
            .add(6)
            .cast::<usize>()
            .write_unaligned(view_finish_detour as *const () as usize);
    }

    IMAGE_BASE.store(image_base, Ordering::Release);
    TRAMPOLINE.store(page_addr, Ordering::Release);

    let mut patch = [0x90u8; 6];
    patch[..5].copy_from_slice(&jump_bytes);
    // SAFETY: `target` is inside the mapped title image before execution.
    if unsafe { victory_loader::descriptor_sites::write_code_bytes(target, &patch) }.is_ok() {
        tracing::info!(
            rva = format_args!("{VIEW_FINISH_RVA:#x}"),
            "installed view-finish infinite-spin guard (VICTORY_VIEW_FINISH_FIX=0 to disable)"
        );
    } else {
        tracing::warn!("view_finish_fix: failed to patch prologue");
    }
}
