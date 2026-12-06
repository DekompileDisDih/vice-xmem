//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Convolution commands run on our own threads and complete there
//! (`VICTORY_DSP_ASYNC`, on unless `0`; `VICTORY_DSP_THREADS`, 2), as on the
//! console's DSP beside its CPU; others complete when submitted.
//!
//! The transforms themselves are not computed: the hardware takes impulse
//! responses already in its own partitioned frequency-domain layout, which
//! is not known. Short convolutions, like the phone speaker that carries
//! callers' voices, pass their input through louder; every other output is
//! silence, so reverb returns are dry.
// shortcut: no convolution or block transform; short convolutions pass
// through, the rest are zeros. Needs the coprocessor's impulse response and
// spectrum layouts to do better.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

/// Activation counter used to assign each stream to a DSP worker thread.
static ACTIVATIONS: AtomicU32 = AtomicU32::new(0);

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
/// Stereo blocks are one channel after the other (else interleaved).
const DEINTERLEAVED: u32 = 2;
const NOT_FOR_CONVOLUTION: u32 = 4;
const PASS_IR_FLOATS: u32 = 0x1_0000;
const PASS_GAIN: f32 = 5.0;

/// Whether DSP pass-through/convolution streams produce audio (`VICTORY_DSP_CONVOLVE=0`
/// leaves their outputs silent, against crackling TVs and phone calls).
fn convolve_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSP_CONVOLVE").is_none_or(|v| v != "0"))
}

/// Extra gain multiplier applied on top of `PASS_GAIN` (`VICTORY_DSP_GAIN`, 0..=4;
/// default `1.0`). Lower values prevent loud TVs and phone calls from clipping.
fn dsp_gain() -> f32 {
    static GAIN: OnceLock<f32> = OnceLock::new();
    *GAIN.get_or_init(|| {
        std::env::var("VICTORY_DSP_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite())
            .map_or(1.0, |g| g.clamp(0.0, 4.0))
    })
}

pub(crate) struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub(crate) struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub(crate) struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub(crate) struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    /// Stereo blocks interleaved (activated without option 2).
    interleaved: bool,
    passes: bool,
    /// Read by the title; `submitted` written by the title's thread,
    /// `completed` and `result` by whichever thread runs the command.
    status: Box<UnsafeCell<Status>>,
    /// Its activation number: which of our threads runs its commands.
    id: u32,
    /// Commands run on our threads ([`asynchronous`]: convolution streams).
    asynchronous: bool,
    /// Commands sent to our threads and not yet completed.
    in_flight: AtomicU32,
    /// Reusable output scratch block, serialized per stream.
    out_scratch: Mutex<Vec<f32>>,
    /// Input blocks to reuse (avoids heap allocations in `XDspSubmitCommand`).
    spare: Mutex<Vec<Vec<f32>>>,
}

/// Commands a title submitted while the stream's one before was still
/// running on our threads (the title sees those as late: an overrun).
static LATE: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_DSP_ASYNC` (on unless `0`): convolution blocks run on our own
/// threads, as on the console's DSP beside its CPU, instead of on the
/// title's mixer thread. Never enabled in unit tests, which drive the
/// synchronous path unless they opt in.
fn asynchronous() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on =
            !cfg!(test) && std::env::var("VICTORY_DSP_ASYNC").map_or(true, |v| v.trim() != "0");
        tracing::info!(
            on,
            threads = threads(),
            "audio DSP: convolution on our own threads (VICTORY_DSP_ASYNC)"
        );
        on
    })
}

/// `VICTORY_DSP_THREADS` (default `2`, clamped to `1..=8`): number of
/// background DSP worker threads when `VICTORY_DSP_ASYNC` is active.
fn threads() -> usize {
    std::env::var("VICTORY_DSP_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(2, |n| n.clamp(1, 8))
}

/// One submitted block.
struct Job {
    stream: *const Stream,
    /// The input block, one channel after the other (`None`: no input).
    input: Option<Vec<f32>>,
    output: *mut f32,
    ticket: u32,
}

// SAFETY: the stream outlives its commands in flight (`XDspDeactivate`
// waits for them); the output block is the title's, untouched by it until
// the command completes, as on the console.
unsafe impl Send for Job {}

/// The DSP threads, made at the first asynchronous stream; a stream's
/// commands go to thread `id % threads`, so they run in order.
fn workers() -> &'static [Mutex<Sender<Job>>] {
    static WORKERS: OnceLock<Vec<Mutex<Sender<Job>>>> = OnceLock::new();
    WORKERS.get_or_init(|| {
        (0..threads())
            .map(|i| {
                let (tx, rx) = channel::<Job>();
                std::thread::Builder::new()
                    .name(format!("victory-dsp-{i}"))
                    .spawn(move || {
                        #[cfg(windows)]
                        {
                            use windows_sys::Win32::System::Threading::{
                                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                            };
                            // SAFETY: our own thread's pseudo handle.
                            unsafe {
                                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST)
                            };
                        }
                        while let Ok(job) = rx.recv() {
                            run(job);
                        }
                    })
                    .expect("audio DSP thread");
                Mutex::new(tx)
            })
            .collect()
    })
}

/// One block of work.
#[repr(C)]
pub(crate) struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub(crate) extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub(crate) extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub(crate) extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels, ir_floats) = (
        desc.kind,
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
    );
    let passes = kind == CONVOLUTION && ir_floats <= PASS_IR_FLOATS;
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        passes,
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let id = ACTIVATIONS.fetch_add(1, Ordering::Relaxed);
    let samples = frames as usize * channels as usize;
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        interleaved: channels == 2 && options & DEINTERLEAVED == 0,
        passes,
        status: Box::new(UnsafeCell::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        })),
        id,
        asynchronous: kind == CONVOLUTION && asynchronous(),
        in_flight: AtomicU32::new(0),
        out_scratch: Mutex::new(vec![0.0f32; samples]),
        spare: Mutex::new(vec![vec![0.0f32; samples]]),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(new.status.get().cast_const());
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub(crate) extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let in_flight = unsafe { &(*stream).in_flight };
    let since = std::time::Instant::now();
    while in_flight.load(Ordering::Acquire) != 0 {
        if since.elapsed() > std::time::Duration::from_secs(5) {
            tracing::warn!(
                "audio DSP: a stream's commands still running after 5 s; the stream is left in place"
            );
            return S_OK;
        }
        std::thread::yield_now();
    }
    // SAFETY: as above; no command of it runs any more.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Processes one block of a stream: a short convolution passes its input
/// through louder, any other output block is silence. Convolution streams
/// run on our threads ([`asynchronous`]) and complete there; others at once.
pub(crate) extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command. Shared: our
    // threads may be running the stream's command before this one.
    let (s, command) = unsafe { (&*stream, &*command) };
    let status = s.status.get();
    // SAFETY: only the title's submitting thread writes `submitted`.
    let next = unsafe { std::ptr::read_volatile(&raw const (*status).submitted) }.wrapping_add(1);
    let input = if command.output.is_null() || !s.passes || command.input.is_null() {
        None
    } else {
        let frames = s.frames as usize;
        let samples = frames * s.channels as usize;
        // SAFETY: the title's input block, one block of the stream; copied
        // now, since it may be the output block and the title reuses it.
        let raw_in = unsafe { std::slice::from_raw_parts(command.input, samples) };
        let mut block = s
            .spare
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        block.resize(samples, 0.0);
        if s.interleaved {
            let (left, right) = block.split_at_mut(frames);
            for (i, pair) in raw_in.chunks_exact(2).enumerate() {
                left[i] = pair[0];
                right[i] = pair[1];
            }
        } else {
            block.copy_from_slice(raw_in);
        }
        Some(block)
    };
    let job = Job {
        stream: s,
        input,
        output: command.output,
        ticket: next,
    };
    // SAFETY: the status block is read by title code on other threads.
    unsafe { std::ptr::write_volatile(&raw mut (*status).submitted, next) };
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    if s.asynchronous {
        if s.in_flight.fetch_add(1, Ordering::AcqRel) != 0 {
            let late = LATE.fetch_add(1, Ordering::Relaxed);
            if late < 5 {
                tracing::warn!(
                    ticket = next,
                    "audio DSP: a block submitted while the stream's one before still runs on our threads (the title sees it late)"
                );
            }
        }
        let workers = workers();
        let sent = workers[s.id as usize % workers.len()]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(job);
        if let Err(back) = sent {
            run(back.0);
        }
    } else {
        run(job);
    }
    S_OK
}

/// Runs one block of a stream and completes its command.
fn run(job: Job) {
    let Job {
        stream,
        input,
        output,
        ticket,
    } = job;
    // SAFETY: see `Job`.
    let s = unsafe { &*stream };
    {
        let mut out_scratch = s.out_scratch.lock().unwrap_or_else(|e| e.into_inner());
        if !output.is_null() {
            let frames = s.frames as usize;
            let samples = frames * s.channels as usize;
            out_scratch.resize(samples, 0.0);
            if convolve_on()
                && let Some(inp) = input.as_deref()
            {
                let gain = PASS_GAIN * dsp_gain();
                for (dst, &sample) in out_scratch.iter_mut().zip(inp) {
                    *dst = (sample * gain).clamp(-1.0, 1.0);
                }
            } else {
                out_scratch.fill(0.0);
            }
            // SAFETY: the title's output buffer holds one block of the stream,
            // one channel after the other when deinterleaved, else interleaved.
            let out = unsafe { std::slice::from_raw_parts_mut(output, samples) };
            if s.interleaved {
                let (left, right) = out_scratch.split_at(frames);
                for (i, pair) in out.chunks_exact_mut(2).enumerate() {
                    pair[0] = left[i];
                    pair[1] = right[i];
                }
            } else {
                out.copy_from_slice(&out_scratch);
            }
        }
    }
    if let Some(block) = input {
        s.spare
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(block);
    }
    let status = s.status.get();
    // SAFETY: the status block is read by title code on other threads; the
    // output is written before `completed` says so.
    unsafe {
        std::ptr::write_volatile(&raw mut (*status).result, S_OK);
        std::sync::atomic::fence(Ordering::Release);
        std::ptr::write_volatile(&raw mut (*status).completed, ticket);
    }
    if s.asynchronous {
        s.in_flight.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let ir = vec![0f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe { ((*status).completed, (*status).result) };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 1.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    /// Blocks processed on our threads come out bit for bit as at once, in
    /// order, each complete when its ticket is, interleaved and in place as
    /// the title's submix gives them.
    #[test]
    fn convolves_on_our_threads_as_at_once() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                8,
                2,
                &mut dsp
            ),
            S_OK
        );
        let p = 0x400usize;
        // A decaying response within `PASS_IR_FLOATS` so the stream passes audio.
        let taps = 8 * p;
        let ir: Vec<f32> = (0..taps)
            .map(|i| ((i * 37 % 101) as f32 / 101.0 - 0.5) * (-(i as f32) / 2000.0).exp())
            .collect();
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: p as u32,
            channels: 2,
            ir_floats: taps as u32,
            ir: ir.as_ptr(),
        };
        let blocks = 40;
        let mut outputs = Vec::new();
        for on_threads in [false, true] {
            let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
            assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
            // SAFETY: the stream just made, before any command.
            unsafe { (*stream).asynchronous = on_threads };
            let mut all = Vec::new();
            for b in 0..blocks {
                let mut block: Vec<f32> = (0..2 * p)
                    .map(|i| {
                        (((i + 13 * b) * 7919 % 211) as f32 / 211.0 - 0.5)
                            * if b % 9 == 4 { 0.0 } else { 1.0 }
                    })
                    .collect();
                let command = Command {
                    gains: [(b % 3) as f32 / 2.0, ((b + 1) % 3) as f32 / 2.0],
                    input: block.as_ptr(),
                    output: block.as_mut_ptr(),
                    reserved: 0,
                };
                let mut ticket = 0;
                assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
                assert_eq!(ticket, b as u32 + 1);
                let since = std::time::Instant::now();
                // SAFETY: the stream's status block.
                while unsafe { std::ptr::read_volatile(&(*status).completed) } != ticket {
                    assert!(since.elapsed().as_secs() < 10, "block {b} never completed");
                    std::thread::yield_now();
                }
                std::sync::atomic::fence(Ordering::Acquire);
                all.extend_from_slice(&block);
            }
            assert_eq!(XDspDeactivate(stream), S_OK);
            assert!(all.iter().any(|v| v.abs() > 1e-3), "silent");
            outputs.push(all);
        }
        assert!(
            outputs[0]
                .iter()
                .map(|v| v.to_bits())
                .eq(outputs[1].iter().map(|v| v.to_bits())),
            "differs on our threads"
        );
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}
