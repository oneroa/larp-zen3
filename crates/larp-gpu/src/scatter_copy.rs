//! GPU scatter-copy compute pass for small scattered buffer uploads (mainly
//! `heapfeed`, which otherwise emits 8,000–12,500 individual `CopyBufferRegion`
//! / `vkCmdCopyBuffer` calls per frame).
//!
//! For each disjoint run produced by `copy_runs`, copies targeting a UAV-capable
//! destination buffer (such as the fed graphics heap) that are 4-byte aligned
//! are grouped by `(to, from)` and executed with a single `Dispatch(count, 1, 1)`
//! on the graphics queue instead of thousands of `CopyBufferRegion` calls.
//!
//! Opt out with `LARP_SCATTER_COPY=0`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR, s};

use crate::host::CopyUp;

/// 16 MiB descriptor ring = 1,048,576 `CopyDesc` entries (~80+ frames of headroom).
const RING_BYTES: usize = 16 * 1024 * 1024;
const DESC_BYTES: usize = 16;
const RING_ENTRIES: usize = RING_BYTES / DESC_BYTES;

/// Minimum copies in a `(to, from)` group before using compute scatter-copy.
const MIN_GROUP_COPIES: usize = 16;

const SHADER_SRC: &str = r#"
cbuffer Params : register(b0) {
    uint count;
    uint desc_base;
};
ByteAddressBuffer src : register(t0);
ByteAddressBuffer descs : register(t1);
RWByteAddressBuffer dst : register(u0);

[numthreads(64, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex) {
    uint idx = gid.x;
    if (idx >= count) return;
    uint4 d = descs.Load4((desc_base + idx) << 4);
    uint src_b = d.x;
    uint dst_b = d.y;
    uint n = d.z;
    for (uint i = tid; i < n; i += 64) {
        uint off = i << 2;
        dst.Store(dst_b + off, src.Load(src_b + off));
    }
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct CopyDesc {
    src_byte: u32,
    dst_byte: u32,
    len_dwords: u32,
    _pad: u32,
}

struct State {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    ring_buf: ID3D12Resource,
    ring_va: u64,
    ring_ptr: *mut CopyDesc,
    cursor: usize,
}

// SAFETY: accessed only under `STATE`'s mutex (and submission lock).
unsafe impl Send for State {}

static STATE: OnceLock<Option<Mutex<State>>> = OnceLock::new();
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4]; // [copies, descs, dispatches, fallback_copies]

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_SCATTER_COPY").map_or(true, |v| v.trim() != "0"))
}

fn init(device: &ID3D12Device) -> Option<Mutex<State>> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: source lives through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            SHADER_SRC.as_ptr().cast(),
            SHADER_SRC.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_1"),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if compiled.is_err() {
        let text = errors.map(|e| {
            // SAFETY: blob's own bytes.
            let b = unsafe { std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize()) };
            String::from_utf8_lossy(b).into_owned()
        });
        tracing::warn!(errors = text.unwrap_or_default(), "scatter_copy: shader failed to compile; using CopyBufferRegion");
        return None;
    }
    let code = code?;
    let params = [
        crate::host::root_param_constants(0, 2),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 1),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
    ];
    let root = crate::host::root_signature_from_params(device, &params).ok()?;
    // SAFETY: blob bytes and root signature live through the call.
    let pso = unsafe {
        let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
        device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })
            .ok()?
    };

    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: RING_BYTES as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..Default::default()
    };
    let mut ring_buf: Option<ID3D12Resource> = None;
    // SAFETY: plain upload buffer creation.
    unsafe {
        device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut ring_buf)
            .ok()?;
    }
    let ring_buf = ring_buf?;
    let mut ptr = std::ptr::null_mut();
    // SAFETY: persistent map of upload buffer.
    unsafe {
        ring_buf.Map(0, None, Some(&mut ptr)).ok()?;
    }
    // SAFETY: live buffer.
    let ring_va = unsafe { ring_buf.GetGPUVirtualAddress() };
    tracing::info!("scatter_copy: GPU compute scatter-copy ready (16 MiB ring)");
    Some(Mutex::new(State { root, pso, ring_buf, ring_va, ring_ptr: ptr.cast(), cursor: 0 }))
}

fn state(device: &ID3D12Device) -> Option<&'static Mutex<State>> {
    STATE.get_or_init(|| init(device)).as_ref()
}

/// Checks whether a copy is eligible for the 4-byte-aligned compute scatter-copy.
#[inline]
pub(crate) fn eligible(c: &CopyUp) -> bool {
    matches!(c.class, crate::host::CopyClass::Heap)
        && c.len > 0
        && c.len <= (1 << 20)
        && (c.at & 3) == 0
        && (c.offset & 3) == 0
        && (c.len & 3) == 0
        && c.at + c.len <= u32::MAX as u64
        && c.offset + c.len <= u32::MAX as u64
}

/// Records compute scatter-copy dispatches for `runs` of eligible heap copies
/// onto `list` (which must be open on the graphics queue). Returns `true` if
/// any dispatches were recorded; returns `false` if the pass is unavailable or
/// the batch is too small (caller falls back to `CopyBufferRegion`).
pub(crate) fn record_runs(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    copies: &[CopyUp],
    runs: &[Vec<usize>],
) -> bool {
    if !enabled() {
        return false;
    }
    let total: usize = runs.iter().map(Vec::len).sum();
    if total < MIN_GROUP_COPIES {
        return false;
    }
    let Some(lock) = state(device) else {
        return false;
    };
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut dispatches = 0u64;
    let mut copied = 0u64;
    let mut descs_written = 0u64;
    const MAX_COALESCED_BYTES: u64 = 65536;

    // SAFETY: live PSO, root signature, mapped ring, and open graphics command list.
    unsafe {
        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        }]);
        list.SetComputeRootSignature(&st.root);
        list.SetPipelineState(&st.pso);
        list.SetComputeRootShaderResourceView(2, st.ring_va);

        for (run_idx, run) in runs.iter().enumerate() {
            if run.is_empty() {
                continue;
            }
            if run_idx > 0 {
                // Separate overlapping runs with a UAV barrier so later runs see earlier writes.
                list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    ..Default::default()
                }]);
            }
            // Group by (to, from) — run is already sorted by (to, from, at).
            let mut i = 0;
            while i < run.len() {
                let first = &copies[run[i]];
                let to_raw = first.to.as_raw();
                let from_raw = first.from.as_raw();
                let mut j = i + 1;
                while j < run.len() {
                    let c = &copies[run[j]];
                    if c.to.as_raw() != to_raw || c.from.as_raw() != from_raw {
                        break;
                    }
                    j += 1;
                }
                let group = &run[i..j];
                let max_count = group.len();
                if max_count > RING_ENTRIES {
                    // Extremely unlikely (>1M copies in one submission); fall back.
                    return false;
                }
                if st.cursor + max_count > RING_ENTRIES {
                    st.cursor = 0;
                }
                let base = st.cursor;
                let dst_slice = std::slice::from_raw_parts_mut(st.ring_ptr.add(base), max_count);
                let mut written = 0usize;
                let mut cur_src = first.offset;
                let mut cur_dst = first.at;
                let mut cur_len = first.len;
                for &idx in &group[1..] {
                    let c = &copies[idx];
                    if c.at == cur_dst + cur_len
                        && c.offset == cur_src + cur_len
                        && cur_len + c.len <= MAX_COALESCED_BYTES
                    {
                        cur_len += c.len;
                    } else {
                        dst_slice[written] = CopyDesc {
                            src_byte: cur_src as u32,
                            dst_byte: cur_dst as u32,
                            len_dwords: (cur_len >> 2) as u32,
                            _pad: 0,
                        };
                        written += 1;
                        cur_src = c.offset;
                        cur_dst = c.at;
                        cur_len = c.len;
                    }
                }
                dst_slice[written] = CopyDesc {
                    src_byte: cur_src as u32,
                    dst_byte: cur_dst as u32,
                    len_dwords: (cur_len >> 2) as u32,
                    _pad: 0,
                };
                written += 1;
                st.cursor += written;

                list.SetComputeRootShaderResourceView(1, first.from.GetGPUVirtualAddress());
                list.SetComputeRootUnorderedAccessView(3, first.to.GetGPUVirtualAddress());
                // Chunk in case written > 65535 (D3D12 dispatch limit).
                let mut done = 0usize;
                while done < written {
                    let chunk = (written - done).min(65535);
                    let params = [chunk as u32, (base + done) as u32];
                    list.SetComputeRoot32BitConstants(0, 2, params.as_ptr().cast(), 0);
                    list.Dispatch(chunk as u32, 1, 1);
                    dispatches += 1;
                    done += chunk;
                }
                copied += max_count as u64;
                descs_written += written as u64;
                i = j;
            }
        }
        // Final UAV barrier so subsequent graphics/compute shaders see all scattered writes.
        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        }]);
    }
    let _ = &st.ring_buf;
    STATS[0].fetch_add(copied, Ordering::Relaxed);
    STATS[1].fetch_add(descs_written, Ordering::Relaxed);
    STATS[2].fetch_add(dispatches, Ordering::Relaxed);
    dispatches > 0
}

pub(crate) fn report(frames: f64) {
    if !crate::submitzones::profile_on() || frames <= 0.0 {
        return;
    }
    let c = STATS[0].swap(0, Ordering::Relaxed);
    let ds = STATS[1].swap(0, Ordering::Relaxed);
    let d = STATS[2].swap(0, Ordering::Relaxed);
    let f = STATS[3].swap(0, Ordering::Relaxed);
    if c > 0 || d > 0 {
        tracing::info!(
            "scatter_copy/frame: {:.1} copies -> {:.1} descs in {:.1} dispatches (fallback {:.1})",
            c as f64 / frames,
            ds as f64 / frames,
            d as f64 / frames,
            f as f64 / frames,
        );
    }
}

pub(crate) fn note_fallback(n: u64) {
    STATS[3].fetch_add(n, Ordering::Relaxed);
}
