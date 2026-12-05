//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! The transforms themselves are not computed: the hardware takes impulse
//! responses already in its own partitioned frequency-domain layout, which
//! is not known. Room reverbs stay silent (dry). Short-impulse convolutions
//! — the title's phone speaker (40,960 floats, <= `LARP_DSP_PASS_MAX_IR`) —
//! pass their input through a 4th-order Butterworth high-pass cascaded with
//! a 4th-order Butterworth low-pass (`LARP_DSP_PHONE`, default `300,3400` Hz
//! at 48 kHz) scaled by `LARP_DSP_PASS_GAIN` (default `5.0`) and clamped to
//! `[-1, 1]`, so phone callers are audible and sound like a phone speaker.
//!
//! Environment switches (`LARP_*`, falling back to `VICTORY_*`):
//! - `LARP_DSP_PASS`: `4` (default, short-IR convolutions only), `0` (off /
//!   all silence), `1` (all streams), `2` (non-convolutions), `3` (all
//!   convolutions).
//! - `LARP_DSP_PASS_GAIN`: output multiplier (default `5.0`, clamped to `±1`).
//! - `LARP_DSP_PASS_MAX_IR`: max IR length in floats for mode `4` (default `65536`).
//! - `LARP_DSP_PHONE`: `<low>,<high>` Hz band-pass (default `300,3400`), or `0`
//!   for unfiltered dry voice.
//! - `LARP_DSP_LOG`: `1` logs stream activation/deactivation and per-second levels.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

/// Sample rate the telephone band-pass is designed for.
const PHONE_RATE: f32 = 48_000.0;
const DEFAULT_PASS_MODE: u8 = 4;
const DEFAULT_PASS_GAIN: f32 = 5.0;
const DEFAULT_PASS_MAX_IR: u32 = 0x1_0000;
const DEFAULT_PHONE_BAND: (f32, f32) = (300.0, 3400.0);

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    id: u32,
    kind: u32,
    ir_floats: u32,
    level: Level,
    /// Per-channel telephone band-pass state, carried across blocks.
    phone: Option<[Phone; 2]>,
}

/// What `LARP_DSP_LOG` reports of a stream's input, per second.
struct Level {
    since: Instant,
    commands: u32,
    total: u64,
    gains: [f32; 2],
    peak: [f32; 2],
    squares: f64,
    samples: u64,
}

impl Level {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            commands: 0,
            total: 0,
            gains: [0.0; 2],
            peak: [0.0; 2],
            squares: 0.0,
            samples: 0,
        }
    }
}

static STREAMS: AtomicU32 = AtomicU32::new(0);

fn env_var(suffix: &str) -> Option<String> {
    std::env::var(format!("LARP_{suffix}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var(format!("VICTORY_{suffix}"))
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
}

fn log_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_var("DSP_LOG").is_some_and(|v| v.trim() != "0"))
}

fn pass_gain() -> f32 {
    static GAIN: OnceLock<f32> = OnceLock::new();
    *GAIN.get_or_init(|| {
        env_var("DSP_PASS_GAIN")
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite() && *g >= 0.0)
            .unwrap_or(DEFAULT_PASS_GAIN)
    })
}

fn pass_max_ir() -> u32 {
    static MAX: OnceLock<u32> = OnceLock::new();
    *MAX.get_or_init(|| {
        env_var("DSP_PASS_MAX_IR")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_PASS_MAX_IR)
    })
}

/// `LARP_DSP_PASS`: 0 off, 1 all streams, 2 transforms, 3 convolutions,
/// 4 convolutions with a short impulse response (default).
fn pass_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = env_var("DSP_PASS")
            .and_then(|v| v.trim().parse::<u8>().ok())
            .filter(|&m| m <= 4)
            .unwrap_or(DEFAULT_PASS_MODE);
        if mode != 0 {
            tracing::info!(
                mode,
                gain = pass_gain(),
                max_ir = pass_max_ir(),
                phone = ?phone_band(),
                "audio DSP: short-IR phone pass-through enabled (LARP_DSP_PASS)"
            );
        }
        mode
    })
}

/// `LARP_DSP_PHONE`: the band-pass edges in Hz, or `None` (`0`).
fn phone_band() -> Option<(f32, f32)> {
    static BAND: OnceLock<Option<(f32, f32)>> = OnceLock::new();
    *BAND.get_or_init(|| parse_band(env_var("DSP_PHONE").as_deref()))
}

fn parse_band(value: Option<&str>) -> Option<(f32, f32)> {
    let Some(value) = value.map(str::trim) else {
        return Some(DEFAULT_PHONE_BAND);
    };
    if value == "0" {
        return None;
    }
    let band = value
        .split_once(',')
        .and_then(|(low, high)| Some((low.trim().parse().ok()?, high.trim().parse().ok()?)))
        .filter(|&(low, high): &(f32, f32)| {
            low.is_finite() && high.is_finite() && 0.0 < low && low < high && high < PHONE_RATE / 2.0
        });
    if band.is_none() {
        tracing::warn!(
            value,
            "LARP_DSP_PHONE is not <low>,<high> in Hz: using default 300,3400"
        );
    }
    Some(band.unwrap_or(DEFAULT_PHONE_BAND))
}

/// One second-order section (RBJ cookbook), direct form I.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn new(high: bool, hz: f32, q: f32) -> Self {
        let w = std::f32::consts::TAU * hz / PHONE_RATE;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        let (b0, b1) = if high {
            ((1.0 + cos) / 2.0, -(1.0 + cos))
        } else {
            ((1.0 - cos) / 2.0, 1.0 - cos)
        };
        Self {
            b: [b0 / a0, b1 / a0, b0 / a0],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            ..Self::default()
        }
    }

    fn run(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let mut y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        if !y.is_finite() || y.abs() < 1e-20 {
            y = 0.0;
        }
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// A phone speaker's band: 4th-order Butterworth high-pass cascaded with
/// 4th-order Butterworth low-pass.
#[derive(Clone, Copy)]
struct Phone([Biquad; 4]);

impl Phone {
    fn new((low, high): (f32, f32)) -> Self {
        const Q: [f32; 2] = [0.541_196_1, 1.306_563];
        Self([
            Biquad::new(true, low, Q[0]),
            Biquad::new(true, low, Q[1]),
            Biquad::new(false, high, Q[0]),
            Biquad::new(false, high, Q[1]),
        ])
    }

    fn run(&mut self, block: &mut [f32]) {
        for x in block {
            *x = self.0.iter_mut().fold(*x, |x, section| section.run(x));
        }
    }
}

fn short_convolution(kind: u32, ir_floats: u32) -> bool {
    kind == CONVOLUTION && ir_floats <= pass_max_ir()
}

fn passes(kind: u32, ir_floats: u32) -> bool {
    passes_in(pass_mode(), kind, ir_floats)
}

fn passes_in(mode: u8, kind: u32, ir_floats: u32) -> bool {
    match mode {
        1 => true,
        2 => kind != CONVOLUTION,
        3 => kind == CONVOLUTION,
        4 => short_convolution(kind, ir_floats),
        _ => false,
    }
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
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
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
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

pub extern "system" fn XDspActivate(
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
    let (kind, options, frames, channels, ir_floats) =
        (desc.kind, desc.options, desc.frames, desc.channels, desc.ir_floats);
    let id = STREAMS.fetch_add(1, Relaxed);
    let will_pass = passes(kind, ir_floats);
    if log_on() {
        let ir_rms = if kind != CONVOLUTION || desc.ir.is_null() || ir_floats == 0 {
            0.0
        } else {
            // SAFETY: convolution stream's impulse response, `ir_floats` long.
            let ir = unsafe { std::slice::from_raw_parts(desc.ir, ir_floats as usize) };
            let sum: f64 = ir.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            (sum / f64::from(ir_floats)).sqrt() as f32
        };
        tracing::info!(
            id,
            kind,
            options,
            frames,
            channels,
            ir_floats,
            ir_rms,
            pass = will_pass,
            "audio DSP stream: activated"
        );
    } else {
        tracing::trace!(
            kind,
            options,
            frames,
            channels,
            ir_floats,
            pass = will_pass,
            "audio DSP stream: activated"
        );
    }
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        id,
        kind,
        ir_floats,
        level: Level::new(),
        phone: phone_band()
            .filter(|_| short_convolution(kind, ir_floats))
            .map(|band| [Phone::new(band); 2]),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    if log_on() {
        tracing::info!(
            id = stream.id,
            commands = stream.level.total,
            "audio DSP stream: deactivated"
        );
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

fn measure(stream: &mut Stream, command: &Command) {
    let frames = stream.frames as usize;
    let level = &mut stream.level;
    level.commands += 1;
    level.total += 1;
    level.gains = command.gains;
    if !command.input.is_null() {
        // SAFETY: the input holds at least one channel's block.
        let first = unsafe { std::slice::from_raw_parts(command.input, frames) };
        for &x in first {
            level.peak[0] = level.peak[0].max(x.abs());
            level.squares += f64::from(x) * f64::from(x);
        }
        level.samples += frames as u64;
        if stream.channels == 2 {
            // SAFETY: a stereo stream's block, as the output is.
            let second = unsafe { std::slice::from_raw_parts(command.input.add(frames), frames) };
            level.peak[1] = second.iter().fold(level.peak[1], |m, x| m.max(x.abs()));
        }
    }
    if level.since.elapsed().as_secs() >= 1 {
        let rms = (level.squares / level.samples.max(1) as f64).sqrt() as f32;
        tracing::info!(
            id = stream.id,
            kind = stream.kind,
            commands = level.commands,
            gains = ?level.gains,
            peak = level.peak[0],
            peak_second_half = level.peak[1],
            rms,
            "audio DSP stream: fed"
        );
        let total = level.total;
        *level = Level::new();
        level.total = total;
    }
}

/// Completes the command at once: passes short-IR phone-speaker convolutions
/// through the telephone band-pass + gain; other streams output silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if log_on() {
        measure(stream, command);
    }
    if !command.output.is_null() {
        let samples = (stream.frames * stream.channels) as usize;
        if !command.input.is_null() && passes(stream.kind, stream.ir_floats) {
            // SAFETY: input and output each hold one block of the stream;
            // `copy` allows them to be the same buffer.
            unsafe { std::ptr::copy(command.input, command.output, samples) };
            // SAFETY: the output block just written.
            let out = unsafe { std::slice::from_raw_parts_mut(command.output, samples) };
            shape(stream.phone.as_mut(), stream.frames as usize, out);
        } else {
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// A passed block: its telephone band-pass, if any, then the gain, clamped to `±1`.
fn shape(phone: Option<&mut [Phone; 2]>, frames: usize, out: &mut [f32]) {
    let gain = pass_gain();
    if let Some(phone) = phone {
        for (filter, channel) in phone.iter_mut().zip(out.chunks_mut(frames)) {
            filter.run(channel);
        }
    }
    for x in out {
        let v = *x * gain;
        *x = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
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

    fn measure_tone(hz: f32) -> f32 {
        let mut phone = Phone::new((300.0, 3400.0));
        let mut buf: Vec<f32> = (0..8192)
            .map(|i| (std::f32::consts::TAU * hz * i as f32 / PHONE_RATE).sin())
            .collect();
        phone.run(&mut buf);
        buf[4096..].iter().fold(0.0_f32, |m, &x| m.max(x.abs()))
    }

    #[test]
    fn phone_bandpass_response() {
        assert!(measure_tone(50.0) < 0.01);
        let mid = measure_tone(1000.0);
        assert!(mid > 0.98 && mid < 1.02, "1 kHz gain: {mid}");
        assert!(measure_tone(10_000.0) < 0.02);
    }

    #[test]
    fn phone_state_carries_across_blocks() {
        let input: Vec<f32> = (0..2048)
            .map(|i| ((i * 37 % 101) as f32 / 50.0) - 1.0)
            .collect();
        let mut whole = input.clone();
        Phone::new((300.0, 3400.0)).run(&mut whole);
        let mut parts = input;
        let mut phone = Phone::new((300.0, 3400.0));
        for block in parts.chunks_mut(512) {
            phone.run(block);
        }
        assert_eq!(whole, parts);
    }

    #[test]
    fn short_ir_passes_and_long_reverb_silences() {
        assert!(passes_in(4, CONVOLUTION, 40_960));
        assert!(!passes_in(4, CONVOLUTION, 135_168));
        assert!(!passes_in(0, CONVOLUTION, 40_960));
    }

    #[test]
    fn pass_modes_pick_streams() {
        assert!(!passes_in(0, CONVOLUTION, 40_960));
        assert!(passes_in(1, CONVOLUTION, 40_960));
        assert!(passes_in(1, CONVOLUTION, 135_168));
        assert!(passes_in(1, 0, 0));
        assert!(!passes_in(2, CONVOLUTION, 135_168));
        assert!(passes_in(2, 0, 0));
        assert!(passes_in(3, CONVOLUTION, 40_960));
        assert!(passes_in(3, CONVOLUTION, 135_168));
        assert!(!passes_in(3, 0, 0));
        assert!(passes_in(4, CONVOLUTION, 40_960));
        assert!(!passes_in(4, CONVOLUTION, 135_168));
        assert!(!passes_in(4, 0, 0));
    }

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut scratch = vec![0u8; 0x1_0000];
        let mut dsp: *mut Dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                scratch.as_mut_ptr().cast(),
                scratch.len() as u32,
                8,
                8,
                2,
                &mut dsp,
            ),
            S_OK
        );
        assert!(!dsp.is_null());

        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir: std::ptr::null(),
            ir_floats: 40_960,
        };
        let mut status: *const Status = std::ptr::null();
        let mut stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        assert!(!status.is_null());
        assert!(!stream.is_null());

        // Feed a 1 kHz tone through the short-IR convolution stream.
        let input: Vec<f32> = (0..0x200)
            .map(|i| 0.1 * (std::f32::consts::TAU * 1000.0 * i as f32 / PHONE_RATE).sin())
            .collect();
        let mut output = vec![0.0f32; 0x200];
        let cmd = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0u32;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);
        // SAFETY: status lives until XDspDeactivate.
        let st = unsafe { &*status };
        assert_eq!(st.submitted, 1);
        assert_eq!(st.completed, 1);
        assert_eq!(st.result, S_OK);
        let peak = output.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(peak > 0.2 && peak <= 1.0, "expected audible band-passed signal, got peak {peak}");

        // Also verify a long-IR reverb stream stays silent under default mode 4.
        let long_desc = StreamDesc {
            ir_floats: 135_168,
            ..desc
        };
        let mut long_status: *const Status = std::ptr::null();
        let mut long_stream: *mut Stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &long_desc, &mut long_status, &mut long_stream), S_OK);
        output.fill(1.0);
        let cmd_long = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        assert_eq!(XDspSubmitCommand(long_stream, &cmd_long, std::ptr::null_mut()), S_OK);
        assert!(output.iter().all(|&x| x == 0.0));

        assert_eq!(XDspDeactivate(long_stream), S_OK);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn parse_band_variants() {
        assert_eq!(parse_band(None), Some(DEFAULT_PHONE_BAND));
        assert_eq!(parse_band(Some("0")), None);
        assert_eq!(parse_band(Some("400, 3000")), Some((400.0, 3000.0)));
        assert_eq!(parse_band(Some("bad")), Some(DEFAULT_PHONE_BAND));
    }
}
