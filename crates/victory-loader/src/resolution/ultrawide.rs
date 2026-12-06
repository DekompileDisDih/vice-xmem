//! Series X native ultrawide, adapted from ReVIctory (zeex64, 33ce87f,
//! 681e858, 2b910e0 and 47d0db4). All sites are verified before writing.

use super::{Patch, Site, rel};

/// `+0x1d488b1` inside `FUN_141d488a0`: `mov esi, 0x2c60` (Series X transient
/// render-target alias pool = 11,360 × 64 KiB pages = 710 MiB, backed by the
/// compiled-in static page array `DAT_1475eaee0[16384]` spanning `0x20000`
/// bytes up to `DAT_14760aee0`). Resolutions wider/taller than 4K (such as
/// `5120x2160` 5K2K ultrawide, which needs ~803 MiB = `0x3236` pages) overflow
/// 710 MiB and trip `int3` at `+0x2473e88`. Growing to `0x4000` pages (1,024
/// MiB) uses the exact compiled capacity of `DAT_1475eaee0[16384]` with zero
/// out-of-bounds writes.
pub const RT_ALIAS_POOL: Site = Site {
    at: 0x1d488b1,
    what: "Series X render-target alias pool size",
    bytes: &[0xbe, 0x60, 0x2c, 0x00, 0x00], // mov esi, 0x2c60
};

/// What goes at [`RT_ALIAS_POOL`] for `pages` (64 KiB pages; max `0x4000` = 1024 MiB).
pub fn rt_alias_pool_code(pages: u32) -> Vec<u8> {
    let mut c = vec![0xbe];
    c.extend(pages.min(0x4000).to_le_bytes());
    c
}

/// Slot 1 (`1664x936 @ 60 Hz`) of the title's built-in 5-entry display mode
/// table (`+0x615c0c0`, read solely by `FUN_145a38910` at `+0x5a38a31`).
/// Repurposed for custom/ultrawide resolutions so `FUN_145c46eb0` finds an
/// exact mode match while leaving `3840x2160` (`+0x615c100`) untouched.
pub const CUSTOM_MODE: Site = Site {
    at: 0x615c0d0,
    what: "display mode table slot 1 (custom/ultrawide mode)",
    bytes: &[
        0x80, 0x06, 0x00, 0x00, // width = 1664
        0xa8, 0x03, 0x00, 0x00, // height = 936
        0x3c, 0x00, 0x00, 0x00, // refreshNum = 60
        0x01, 0x00, 0x00, 0x00, // refreshDen = 1
    ],
};

/// What goes at [`CUSTOM_MODE`] for `width` x `height` @ 60 Hz.
pub fn custom_mode_code(width: u32, height: u32) -> Vec<u8> {
    let mut c = Vec::with_capacity(16);
    c.extend(width.to_le_bytes());
    c.extend(height.to_le_bytes());
    c.extend(60u32.to_le_bytes());
    c.extend(1u32.to_le_bytes());
    c
}

/// `+0x5e13216` inside `FUN_145e131e0`: `vmovss [DAT_148013340], xmm0` —
/// overwrites the true `width / height` aspect ratio (just written by
/// `FUN_140875aa0`) with a hardcoded 4:3 / 16:9 float from `+0x617c1f8`.
/// NOP-ing this 8-byte store preserves true Hor+ aspect ratio for 16:10,
/// 21:9, and 32:9 ultrawide resolutions.
pub const ASPECT_SNAP: Site = Site {
    at: 0x5e13216,
    what: "ultrawide aspect-ratio snap (keep true width/height)",
    bytes: &[0xc5, 0xfa, 0x11, 0x05, 0x22, 0x01, 0x20, 0x02],
};

/// What goes at [`ASPECT_SNAP`]: 8 NOP bytes so `DAT_148013340` keeps true aspect.
pub fn aspect_snap_nop() -> Vec<u8> {
    vec![0x90; ASPECT_SNAP.bytes.len()]
}

/// UI scale factor relative to the title's 4K (`3840x2160`) authored UI space.
///
/// Uses `min(w / 3840, h / 2160)` so 16:9 and ultrawide resolutions match 4K
/// vertical HUD proportions (`0.5` at 1080p, `2/3` at 1440p, `1.0` at 2160p /
/// 5120x2160) while narrower aspects (e.g. 16:10) never squeeze the virtual
/// canvas below 3840px wide. Returns `None` when `scale == 1.0`.
pub fn ui_scale_for_output(width: u32, height: u32) -> Option<f32> {
    let scale = (width as f32 / 3840.0).min(height as f32 / 2160.0);
    ((scale - 1.0).abs() > 1e-4).then_some(scale)
}

/// Pause-map cursor setter helper (`FUN_1423247b0`), called by `FUN_1423246d0`
/// to write `m_cursorX` (`+0x140`) and `m_cursorY` (`+0x144`) and notify `fwui`
/// data bindings.
pub const MAP_CURSOR_SET_PROP: usize = 0x23247b0;

/// `+0x2324330..+0x2324380` (`FUN_142324330` + trailing `int3` padding, 80 B):
/// originally divides `*(this + 0x140)` by physical `(W, H)` to recover
/// normalized cursor coordinates, which `FUN_1423246d0` already stores at
/// `this + 0xa8`. Replaced with a 11-byte copy from `[rcx + 0xa8]`, two leaf
/// helpers (`+0x0b` for `rsi`, `+0x15` for `rdi`) that compute physical pixel
/// coordinates `[reg + 0xa8] * (W, H)` into `xmm0`, and 16-byte-aligned
/// `[W, H, 0, 0]` at `+0x40`.
pub const MAP_CURSOR_NORM: Site = Site {
    at: 0x2324330,
    what: "pause-map cursor normalized getter and physical helpers",
    bytes: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xcf, 0x48, 0x8b, 0x49, 0x30, 0x48,
        0x89, 0xd6, 0xe8, 0x7a, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x5c, 0x24, 0x28, 0x48, 0x89, 0xc1,
        0x48, 0x89, 0xda, 0xe8, 0xea, 0x64, 0xfb, 0xff, 0xc5, 0xfb, 0x10, 0x87, 0x40, 0x01, 0x00,
        0x00, 0xc5, 0xfb, 0x10, 0x0b, 0xc5, 0xf8, 0x5e, 0xc1, 0xc5, 0xf8, 0x13, 0x06, 0x48, 0x83,
        0xc4, 0x30, 0x5b, 0x5f, 0x5e, 0xc3, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
        0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    ],
};

pub const MAP_CURSOR_RSI_HELPER_OFF: usize = 0x0b;
pub const MAP_CURSOR_RDI_HELPER_OFF: usize = 0x15;
pub const MAP_CURSOR_RCX_XMM6_HELPER_OFF: usize = 0x26;
pub const MAP_CURSOR_DATA_WH_OFF: usize = 0x40;

/// `+0x2324770..+0x23247b0` (`FUN_142324770` + trailing `int3` padding, 64 B):
/// converts normalized cursor coordinates `*r8` to physical pixels `*rdx`.
/// Replaced with an 18-byte multiply against `[W, H]`, a 30-byte `px_to_ui`
/// helper at `+0x12` that maps physical `[rbx]` into centered `3840x2160`
/// `fwuiSafeZone`-local coordinates at `[rbx - 8]` (returning `ux` in `xmm1`),
/// and 16-byte-aligned `[inv_scale, inv_scale, off_x, off_y]` at `+0x30`.
pub const MAP_CURSOR_NORM_TO_PX: Site = Site {
    at: 0x2324770,
    what: "pause-map cursor norm-to-px and safezone UI transform",
    bytes: &[
        0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x4c, 0x89, 0xc6, 0x48, 0x89, 0xd7, 0xe8, 0x3e,
        0xfc, 0xff, 0xff, 0x48, 0x8d, 0x5c, 0x24, 0x28, 0x48, 0x89, 0xc1, 0x48, 0x89, 0xda, 0xe8,
        0xae, 0x60, 0xfb, 0xff, 0xc5, 0xfb, 0x10, 0x06, 0xc5, 0xfb, 0x10, 0x0b, 0xc5, 0xf0, 0x59,
        0xc0, 0xc5, 0xf8, 0x13, 0x07, 0x48, 0x83, 0xc4, 0x30, 0x5b, 0x5f, 0x5e, 0xc3, 0xcc, 0xcc,
        0xcc, 0xcc, 0xcc, 0xcc,
    ],
};

pub const MAP_CURSOR_PX_TO_UI_OFF: usize = 0x12;

/// `+0x2324701..+0x2324725` inside `FUN_1423246d0`: writes `m_cursorX/+0x140`
/// and `m_cursorY/+0x144` via `FUN_1423247b0`. Patched to convert physical
/// `[rbx]` into `fwuiSafeZone`-local coordinates before publishing to the UI.
pub const MAP_CURSOR_SET_UI: Site = Site {
    at: 0x2324701,
    what: "pause-map cursor UI binding transform",
    bytes: &[
        0xc5, 0xfa, 0x10, 0x0b, // vmovss xmm1, [rbx]
        0x48, 0x8d, 0xb7, 0x40, 0x01, 0x00, 0x00, // lea rsi, [rdi+0x140]
        0x48, 0x89, 0xf1, // mov rcx, rsi
        0xe8, 0x9c, 0x00, 0x00, 0x00, // call +0x23247b0
        0xc5, 0xfa, 0x10, 0x4b, 0x04, // vmovss xmm1, [rbx+4]
        0x48, 0x8d, 0x8f, 0x44, 0x01, 0x00, 0x00, // lea rcx, [rdi+0x144]
        0xe8, 0x8b, 0x00, 0x00, 0x00, // call +0x23247b0
    ],
};

/// `+0x232474a` inside `FUN_1423246d0`: passes cursor position to
/// `FUN_142a7ebe0` (`map + 0x19a48`). Changed from `[rsi]` (UI coords) to
/// `[rbx]` (physical pixels already on the stack).
pub const MAP_CURSOR_PASS_PHYS: Site = Site {
    at: 0x232474a,
    what: "pause-map cursor physical handoff to map instance",
    bytes: &[0xc5, 0xfb, 0x10, 0x06], // vmovsd xmm0, [rsi]
};

/// `+0x23240fa` inside `FUN_1423240d0`: reads cursor position for blip click /
/// pan start. Patched to compute physical `[rdi + 0xa8] * (W, H)`.
pub const MAP_CURSOR_GET_PHYS: Site = Site {
    at: 0x23240fa,
    what: "pause-map cursor physical getter",
    bytes: &[0xc5, 0xfb, 0x10, 0x87, 0x40, 0x01, 0x00, 0x00], // vmovsd xmm0, [rdi+0x140]
};

/// `+0x2324f1d` inside `FUN_142324f00`: reads cursor position for screen-to-
/// world unproject (street/zone name, waypoint, marker). Patched to compute
/// physical `[rdi + 0xa8] * (W, H)`.
pub const MAP_CURSOR_UNPROJECT_PHYS: Site = Site {
    at: 0x2324f1d,
    what: "pause-map cursor physical unproject",
    bytes: &[0xc5, 0xfb, 0x10, 0x87, 0x40, 0x01, 0x00, 0x00], // vmovsd xmm0, [rdi+0x140]
};

/// `+0x2322fec` inside `FUN_142322ea0`: reads cursor position for per-frame
/// blip hover picking (`FUN_142324d50`). Patched to compute physical
/// `[rsi + 0xa8] * (W, H)`.
pub const MAP_CURSOR_HOVER_PHYS: Site = Site {
    at: 0x2322fec,
    what: "pause-map cursor physical hover",
    bytes: &[0xc5, 0xfb, 0x10, 0x86, 0x40, 0x01, 0x00, 0x00], // vmovsd xmm0, [rsi+0x140]
};

/// `+0x232415d` inside `FUN_142324150`: reads cursor position into `xmm6`
/// when clicking the map to place or toggle a waypoint/marker (`FUN_1422da890`).
/// Patched to compute physical `[rcx + 0xa8] * (W, H)` into `xmm6`.
pub const MAP_CURSOR_MARKER_PHYS: Site = Site {
    at: 0x232415d,
    what: "pause-map cursor physical marker click",
    bytes: &[0xc5, 0xfb, 0x10, 0xb1, 0x40, 0x01, 0x00, 0x00], // vmovsd xmm6, [rcx+0x140]
};

/// Affine transform `(inv_scale, off_x, off_y)` mapping physical map pixel
/// coordinates `(px, py)` into the centered `3840x2160` `fwuiSafeZone` local
/// coordinates `(ux, uy) = (px * inv_scale + off_x, py * inv_scale + off_y)`
/// bound to the pause-menu map center reticle.
///
/// Returns `None` when the transform is the identity (`3840x2160`).
pub fn map_cursor_ui_transform(width: u32, height: u32) -> Option<(f32, f32, f32)> {
    let scale = ui_scale_for_output(width, height).unwrap_or(1.0);
    let inv_scale = 1.0f32 / scale;
    let off_x = 1920.0 - (width as f32) * 0.5 * inv_scale;
    let off_y = 1080.0 - (height as f32) * 0.5 * inv_scale;
    if (inv_scale - 1.0).abs() <= 1e-4 && off_x.abs() <= 1e-2 && off_y.abs() <= 1e-2 {
        return None;
    }
    Some((inv_scale, off_x, off_y))
}

/// Code for [`MAP_CURSOR_NORM`] (`+0x2324330`, 80 bytes).
pub fn map_cursor_norm_code(width: u32, height: u32) -> Vec<u8> {
    let at = MAP_CURSOR_NORM.at;
    let data_wh = at + MAP_CURSOR_DATA_WH_OFF;
    let mut c = Vec::with_capacity(MAP_CURSOR_NORM.bytes.len());
    // +0x00: FUN_142324330(rcx=this, rdx=out_norm) -> *rdx = *(rcx + 0xa8)
    c.extend([0x48, 0x8b, 0x81, 0xa8, 0x00, 0x00, 0x00]); // mov rax, [rcx+0xa8]
    c.extend([0x48, 0x89, 0x02]); // mov [rdx], rax
    c.push(0xc3); // ret
    assert_eq!(c.len(), MAP_CURSOR_RSI_HELPER_OFF);
    // +0x0b: helper_rsi_phys: xmm0 = [rsi+0xa8] * (W, H)
    c.extend([0xc5, 0xfb, 0x10, 0x86, 0xa8, 0x00, 0x00, 0x00]); // vmovsd xmm0, [rsi+0xa8]
    c.extend([0xeb, 0x08]); // jmp +8 (skip helper_rdi_phys load)
    assert_eq!(c.len(), MAP_CURSOR_RDI_HELPER_OFF);
    // +0x15: helper_rdi_phys: xmm0 = [rdi+0xa8] * (W, H)
    c.extend([0xc5, 0xfb, 0x10, 0x87, 0xa8, 0x00, 0x00, 0x00]); // vmovsd xmm0, [rdi+0xa8]
    c.extend([0xc5, 0xf8, 0x59, 0x05]); // vmulps xmm0, xmm0, [rip+data_wh]
    c.extend(rel(data_wh, at + c.len() + 4));
    c.push(0xc3); // ret
    assert_eq!(c.len(), MAP_CURSOR_RCX_XMM6_HELPER_OFF);
    // +0x26: helper_rcx_xmm6_phys: xmm6 = [rcx+0xa8] * (W, H) (lanes 2..3 zeroed)
    c.extend([0xc5, 0xfb, 0x10, 0xb1, 0xa8, 0x00, 0x00, 0x00]); // vmovsd xmm6, [rcx+0xa8]
    c.extend([0xc5, 0xc8, 0x59, 0x35]); // vmulps xmm6, xmm6, [rip+data_wh]
    c.extend(rel(data_wh, at + c.len() + 4));
    c.push(0xc3); // ret
    assert!(c.len() <= MAP_CURSOR_DATA_WH_OFF);
    c.resize(MAP_CURSOR_DATA_WH_OFF, 0xcc);
    c.extend((width as f32).to_le_bytes());
    c.extend((height as f32).to_le_bytes());
    c.extend(0.0f32.to_le_bytes());
    c.extend(0.0f32.to_le_bytes());
    assert_eq!(c.len(), MAP_CURSOR_NORM.bytes.len());
    c
}

/// Code for [`MAP_CURSOR_NORM_TO_PX`] (`+0x2324770`, 64 bytes) against the
/// given `data_wh_target` (normally `MAP_CURSOR_NORM.at + MAP_CURSOR_DATA_WH_OFF`).
pub fn map_cursor_norm_to_px_code_with_target(
    inv_scale: f32,
    off_x: f32,
    off_y: f32,
    data_wh_target: usize,
) -> Vec<u8> {
    let at = MAP_CURSOR_NORM_TO_PX.at;
    let data_scale = at + 0x30;
    let data_off = at + 0x38;
    let mut c = Vec::with_capacity(MAP_CURSOR_NORM_TO_PX.bytes.len());
    // +0x00: FUN_142324770(rcx, rdx=out_px, r8=in_norm) -> *rdx = *r8 * (W, H)
    c.extend([0xc4, 0xc1, 0x7b, 0x10, 0x00]); // vmovsd xmm0, [r8]
    c.extend([0xc5, 0xf8, 0x59, 0x05]); // vmulps xmm0, xmm0, [rip+data_wh_target]
    c.extend(rel(data_wh_target, at + c.len() + 4));
    c.extend([0xc5, 0xfb, 0x11, 0x02]); // vmovsd [rdx], xmm0
    c.push(0xc3); // ret
    assert_eq!(c.len(), MAP_CURSOR_PX_TO_UI_OFF);
    // +0x12: helper_px_to_ui: [rbx-8] = [rbx] * inv_scale + (off_x, off_y), xmm1[0] = ux
    c.extend([0xc5, 0xfb, 0x10, 0x0b]); // vmovsd xmm1, [rbx]
    c.extend([0xc5, 0xf0, 0x59, 0x0d]); // vmulps xmm1, xmm1, [rip+data_scale]
    c.extend(rel(data_scale, at + c.len() + 4));
    c.extend([0xc5, 0xfb, 0x10, 0x15]); // vmovsd xmm2, [rip+data_off]
    c.extend(rel(data_off, at + c.len() + 4));
    c.extend([0xc5, 0xf0, 0x58, 0xca]); // vaddps xmm1, xmm1, xmm2
    c.extend([0xc5, 0xfb, 0x11, 0x4b, 0xf8]); // vmovsd [rbx-8], xmm1
    c.push(0xc3); // ret
    assert_eq!(c.len(), 0x30);
    c.extend(inv_scale.to_le_bytes());
    c.extend(inv_scale.to_le_bytes());
    c.extend(off_x.to_le_bytes());
    c.extend(off_y.to_le_bytes());
    assert_eq!(c.len(), MAP_CURSOR_NORM_TO_PX.bytes.len());
    c
}

/// Code for [`MAP_CURSOR_NORM_TO_PX`] against the retail image's targets.
pub fn map_cursor_norm_to_px_code(inv_scale: f32, off_x: f32, off_y: f32) -> Vec<u8> {
    map_cursor_norm_to_px_code_with_target(
        inv_scale,
        off_x,
        off_y,
        MAP_CURSOR_NORM.at + MAP_CURSOR_DATA_WH_OFF,
    )
}

/// Code for [`MAP_CURSOR_SET_UI`] (`+0x2324701`, 36 bytes) with custom targets.
pub fn map_cursor_set_ui_code_with_targets(
    px_to_ui_target: usize,
    set_prop_target: usize,
) -> Vec<u8> {
    let at = MAP_CURSOR_SET_UI.at;
    let mut c = Vec::with_capacity(MAP_CURSOR_SET_UI.bytes.len());
    c.push(0xe8); // call helper_px_to_ui
    c.extend(rel(px_to_ui_target, at + c.len() + 4));
    c.extend([0x48, 0x8d, 0xb7, 0x40, 0x01, 0x00, 0x00]); // lea rsi, [rdi+0x140]
    c.extend([0x48, 0x89, 0xf1]); // mov rcx, rsi
    c.push(0xe8); // call FUN_1423247b0 (m_cursorX)
    c.extend(rel(set_prop_target, at + c.len() + 4));
    c.extend([0xc5, 0xfa, 0x10, 0x4b, 0xfc]); // vmovss xmm1, [rbx-4]
    c.extend([0x48, 0x8d, 0x4e, 0x04]); // lea rcx, [rsi+4]
    c.push(0xe8); // call FUN_1423247b0 (m_cursorY)
    c.extend(rel(set_prop_target, at + c.len() + 4));
    assert!(c.len() <= MAP_CURSOR_SET_UI.bytes.len());
    c.resize(MAP_CURSOR_SET_UI.bytes.len(), 0x90);
    c
}

/// Code for [`MAP_CURSOR_SET_UI`] against the retail image's targets.
pub fn map_cursor_set_ui_code() -> Vec<u8> {
    map_cursor_set_ui_code_with_targets(
        MAP_CURSOR_NORM_TO_PX.at + MAP_CURSOR_PX_TO_UI_OFF,
        MAP_CURSOR_SET_PROP,
    )
}

/// Code for [`MAP_CURSOR_PASS_PHYS`]: `vmovsd xmm0, qword ptr [rbx]`.
pub fn map_cursor_pass_phys_code() -> Vec<u8> {
    vec![0xc5, 0xfb, 0x10, 0x03]
}

/// 8-byte `call target ; nop ; nop ; nop` patch for the physical cursor readers.
pub fn map_cursor_call_phys_code(site_at: usize, helper_target: usize) -> Vec<u8> {
    let mut c = Vec::with_capacity(8);
    c.push(0xe8);
    c.extend(rel(helper_target, site_at + 5));
    c.extend([0x90, 0x90, 0x90]);
    c
}

/// The interface laid out as at 4K by its root size, for outputs under 2160
/// lines (`2160 / height`; `None` at 2160 and above): the UI root size
/// (+0x1492d7924/28, written with the output size at +0x1de410a) becomes the
/// output times this (3840x2160 for 2560x1440), and the title draws its
/// interface into a target of that size and scales it to the output itself.
/// It takes the place of the `fwui` layout scale ([`ui_scale_for_output`]),
/// which at 2560x1440 drew the phone screen's content in the top-left two
/// thirds of the phone and the nearby-missions markers out of place, since
/// those are not laid out by the root's scale. With the root size the HUD,
/// the phone, the nearby-missions markers, the pause map and the minimap
/// were all right by eye at 2560x1440 (2026-12-04).
pub fn ui_root_scale_for(height: Option<u32>) -> Option<f32> {
    let h = height.filter(|&h| h < 2160)?;
    Some(2160.0 / h as f32)
}

/// With the root size ([`ui_root_scale_for`]) the screen map instance took its size from the UI
/// root (3840x2160) while the targets it draws into stay at the output size,
/// so its blips sat off the map, the more the further from its centre
/// (2026-12-04). These give the map the output size back, as with the title's
/// own sizes: `+0x1833fe3`/`+0x1833fed` in `+0x1833fd0` (the screen target's
/// size for the map) read the output height/width (`+0x91ac9fc`/`+0x8fdc560`)
/// instead of the root's (`+0x92d7928`/`+0x92d7924`), and `+0x2a61641` in
/// `+0x2a61610` (which rebuilds the map when the sizes differ) asks the UI
/// root provider's output-size slot (`+0x18`) instead of its root-size slot
/// (`+0x30`).
pub const MAP_SIZE_HEIGHT: Site = Site {
    at: 0x1833fe3,
    what: "screen map's height from the output, not the UI root",
    bytes: &[0xc5, 0xf2, 0x2a, 0x0d, 0x3d, 0x39, 0xaa, 0x07],
};
/// See [`MAP_SIZE_HEIGHT`].
pub const MAP_SIZE_WIDTH: Site = Site {
    at: 0x1833fed,
    what: "screen map's width from the output, not the UI root",
    bytes: &[0xc5, 0xfa, 0x2a, 0x05, 0x2f, 0x39, 0xaa, 0x07],
};
/// See [`MAP_SIZE_HEIGHT`].
pub const MAP_SIZE_CHECK: Site = Site {
    at: 0x2a61641,
    what: "screen map's size check against the output size",
    bytes: &[0xff, 0x50, 0x30],
};
/// The output size the title keeps (width; the height at `+0x91ac9fc`).
pub const OUTPUT_WIDTH_KEPT: usize = 0x8fdc560;
pub const OUTPUT_HEIGHT_KEPT: usize = 0x91ac9fc;

/// `site`'s 8-byte `vcvtsi2ss xmm, xmm, [rip + d]` pointed at `to` instead.
pub fn repoint_load(site: &Site, to: usize) -> Vec<u8> {
    let mut c = site.bytes[..4].to_vec();
    c.extend(rel(to, site.at + 8));
    c
}

/// `+0x1de410a..+0x1de4137` in `+0x1de4030`: the UI root size
/// (+0x1492d7924/28) taken from the output size (or, windowed, +0x134/+0x138).
pub const UI_ROOT_SITE: Site = Site {
    at: 0x1de410a,
    what: "UI root size (the UI's layout size)",
    bytes: &[
        0x48, 0x8d, 0x86, 0x34, 0x01, 0x00, 0x00, 0x48, 0x81, 0xc6, 0x38, 0x01, 0x00, 0x00, 0x80,
        0x3d, 0xd5, 0xf7, 0xb5, 0x08, 0x00, 0x49, 0x0f, 0x44, 0xc7, 0x49, 0x0f, 0x44, 0xf6, 0x8b,
        0x00, 0x89, 0x05, 0xf5, 0x37, 0x4f, 0x07, 0x8b, 0x06, 0x89, 0x05, 0xf1, 0x37, 0x4f, 0x07,
    ],
};
/// The UI root size the title keeps.
pub const UI_ROOT_SIZE: usize = 0x92d7924;

/// What goes at [`UI_ROOT_SITE`]: the root size stored as `width` x
/// `height`, the rest `nop` (the same length).
pub fn ui_root_code(width: u32, height: u32) -> Vec<u8> {
    let mut c = Vec::new();
    for (i, v) in [width, height].into_iter().enumerate() {
        // mov dword [rip + d], imm32 (10 bytes; d from the next instruction)
        c.extend([0xc7, 0x05]);
        c.extend(rel(UI_ROOT_SIZE + 4 * i, UI_ROOT_SITE.at + c.len() + 8));
        c.extend(v.to_le_bytes());
    }
    c.resize(UI_ROOT_SITE.bytes.len(), 0x90);
    c
}

pub(super) fn patches(w: u32, h: u32) -> Vec<Patch> {
    let mut patches = Vec::new();
    let mut add = |site, code| patches.push((site, code, format!("{w}x{h}")));
    add(&CUSTOM_MODE, custom_mode_code(w, h));
    add(&ASPECT_SNAP, aspect_snap_nop());
    if w > 3840 {
        add(&RT_ALIAS_POOL, rt_alias_pool_code(0x4000));
    }
    if let Some(scale) = ui_root_scale_for(Some(h)) {
        add(
            &UI_ROOT_SITE,
            ui_root_code((w as f32 * scale).round() as u32 & !1, 2160),
        );
        add(
            &MAP_SIZE_HEIGHT,
            repoint_load(&MAP_SIZE_HEIGHT, OUTPUT_HEIGHT_KEPT),
        );
        add(
            &MAP_SIZE_WIDTH,
            repoint_load(&MAP_SIZE_WIDTH, OUTPUT_WIDTH_KEPT),
        );
        add(&MAP_SIZE_CHECK, vec![0xff, 0x50, 0x18]);
    }
    if let Some((inv, x, y)) = map_cursor_ui_transform(w, h) {
        let rdi = MAP_CURSOR_NORM.at + MAP_CURSOR_RDI_HELPER_OFF;
        add(&MAP_CURSOR_NORM, map_cursor_norm_code(w, h));
        add(
            &MAP_CURSOR_NORM_TO_PX,
            map_cursor_norm_to_px_code(inv, x, y),
        );
        add(&MAP_CURSOR_SET_UI, map_cursor_set_ui_code());
        add(&MAP_CURSOR_PASS_PHYS, map_cursor_pass_phys_code());
        add(
            &MAP_CURSOR_GET_PHYS,
            map_cursor_call_phys_code(MAP_CURSOR_GET_PHYS.at, rdi),
        );
        add(
            &MAP_CURSOR_UNPROJECT_PHYS,
            map_cursor_call_phys_code(MAP_CURSOR_UNPROJECT_PHYS.at, rdi),
        );
        add(
            &MAP_CURSOR_HOVER_PHYS,
            map_cursor_call_phys_code(
                MAP_CURSOR_HOVER_PHYS.at,
                MAP_CURSOR_NORM.at + MAP_CURSOR_RSI_HELPER_OFF,
            ),
        );
        add(
            &MAP_CURSOR_MARKER_PHYS,
            map_cursor_call_phys_code(
                MAP_CURSOR_MARKER_PHYS.at,
                MAP_CURSOR_NORM.at + MAP_CURSOR_RCX_XMM6_HELPER_OFF,
            ),
        );
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_center_tracks_the_center_of_each_wide_output() {
        for (w, h) in super::super::ULTRAWIDE_MODES {
            let (inv, x, y) = map_cursor_ui_transform(w, h).unwrap();
            assert!((w as f32 * 0.5 * inv + x - 1920.0).abs() < 0.01);
            assert!((h as f32 * 0.5 * inv + y - 1080.0).abs() < 0.01);
        }
    }

    #[test]
    fn ultrawide_sites_match_the_supplied_image() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for (w, h) in super::super::ULTRAWIDE_MODES {
            let mut image = crate::prepare(&bytes).unwrap();
            super::super::prepare_ultrawide(&mut image, w, h).unwrap();
            let table = image
                .info
                .rva_to_file_offset(CUSTOM_MODE.at as u32)
                .unwrap() as usize;
            assert_eq!(&image.bytes[table..table + 16], &custom_mode_code(w, h));
        }

        let mut image = crate::prepare(&bytes).unwrap();
        let output = image
            .info
            .rva_to_file_offset(super::super::OUTPUT.at as u32)
            .unwrap() as usize;
        let guard = image
            .info
            .rva_to_file_offset(MAP_CURSOR_MARKER_PHYS.at as u32)
            .unwrap() as usize;
        image.bytes[guard] ^= 1;
        assert!(super::super::prepare_ultrawide(&mut image, 3440, 1440).is_err());
        assert_eq!(
            &image.bytes[output..output + super::super::OUTPUT.bytes.len()],
            super::super::OUTPUT.bytes,
        );
    }
}
