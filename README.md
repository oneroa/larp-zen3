# larp-zen3

A performance-tuned fork of **CNF-Larp-Linux** / **[VIctory](https://github.com/Marvisak/VIctory)** focused on maximizing native FPS, frame pacing, and long-session stability on **Linux (Proton/Wayland)** and **Windows x64** without touching `crates/larp-shader/` (preserving existing shader/pipeline caches).

**This repository contains no game files, code, or assets.** You must supply your own unpacked copy of the title. This project is not affiliated with or endorsed by the game's developer or publisher.

---

## Key Optimizations & Fixes

### CPU & GPU Runtime Hotpath
- **GPU compute `scatter_copy` for `heapfeed`**: offloads buffer scatter-copies from CPU to GPU compute (`CopyFlush` ~10.5 ms → ~1.5 ms).
- **Zero-clone `HeapBatch` & O(1) dead-overwrite elimination** in `heap_runs_sorted` (−94% redundant overlaps, −61% sort time).
- **Skip empty host command lists** (`LARP_SKIP_EMPTY_LISTS=1` by default, ported from ReVictory-RDNA3 with `Host::execute` / `Host::execute_own` `must_run()` safety): skips ~170–220 empty command lists per frame.
- **Host fixed-function state deduplication** (`LARP_HOST_DEDUPE=1` by default, from `dsvk/bandaid`): skips redundant topology, viewport, scissor, blend factor, stencil ref, and depth-bounds D3D12 calls on the same host list and caches `ID3D12GraphicsCommandList1` per list.
- **Root signature sharing, per-submission buffer objects & `slotfree` fast-path** (from Mythical Larp): creates each distinct host root signature once, sends each buffer object once per submission instead of per list, and stops rescanning stamped slots on every view slot free.
- **Arena page retention** (`LARP_ARENA_KEEP=256` MB by default, from `dsvk/bandaid`): keeps up to 256 MB of returned streaming arena pages committed instead of constantly decommitting and zero-filling on reuse.
- **Triple-buffered swapchain (`BUFFERS = 3`) & async pacer** for the first generated frame (`Present` ~7.9 ms → ~0.4 ms).
- **`LATE_MOST = 512` & batched `list::recycle` locks**: eliminates late-list stalls (`Most` ~2–5 ms → 0.0 ms).
- **AVX2 128-byte-unrolled `larp_read_in_place`** (`crates/larp-gpu/src/safecopy.rs`) and **AVX2 `changed_runs` shadow diff** (from `larp-amd`).
- **Lock-free `RangeSet`**, **DirectStorage scratch buffer reuse**, and **RT live-holds / borrow release / mip layout zero-allocs**.
- **`mimalloc` v3 (`0.1.52`)** global allocator (from `larpcity/larp`) + `fat LTO` & `codegen-units = 1` release builds.

### Long-Session Stability & Audio
- **View-table leak prevention** (`LARP_VIEW_LEAKS=1` by default, from `dsvk/bandaid` / `larp-homie`): normalizes uninitialized stack padding in placed-view descriptions and caps ownerless views at 1M entries (FIFO), preventing multi-GB RAM growth in long sessions, with fast-path single-lookup caching and conditional `host.remake()`.
- **FTZ/DAZ floating-point mode (`LARP_DENORMALS=flush` by default)**: sets MXCSR flush-to-zero and denormals-are-zero on all title threads (matching console behavior), eliminating progressive CPU degradation after 20–30 minutes of gameplay caused by decaying denormal floats in audio filters/reverbs/physics.
- **Zero-alloc Opus decoding & decoder reuse** (`crates/larp-hle/src/modules/apu.rs`): reuses a per-connection scratch buffer instead of allocating 46 KB per packet and pools reset `OpusDecoder` instances across stream activations.
- **Atomic XMA context-word updates** (`crates/larp-hle/src/modules/audio.rs`) + XMA decode lock split & **precomputed frame-length tables** (−14% XMA decode CPU time, bit-identical, from `dsvk/bandaid`).
- **Stability, visual & anti-hang fixes**: unbounded VRAM growth / GPU heap pinning fix, descriptor/RT/resource use-after-free GPU fault fixes, dynamic weather progression fix on 1.0.2.1, FSR FG late-wake pacer fix, BC7 dictionary index fix, exact wave32 shader forms (reflections, probes, shadow masks, tiled sun & hair shadows) + blocky RT local shadow fix, audio mixer no-output unlock, binoculars/patio hang fix, range-allocator & tint-lookup anti-hang fixes, 64 MiB pipeline worker stack under Wine, DirectStorage destination index fix, and save-game safety.

### Features & Controls
- **FSR 4.0.1 ML Frame Generation** (`FSR_FG_VER=4`, with `FSR_FG_VER=3` fallback to FSR 3.1.6 FG).
- **`native` 1:1 upscaler mode**, **`F3` performance HUD**, and **`F10` controller toggle**.

---

## Benchmarks & Test Rig

### Test Machine
- **CPU:** AMD Ryzen 7 5700 (8c/16t Zen 3, 16 MB L3)
- **GPU:** AMD Radeon RX 9060 XT 16 GB (RDNA 4)
- **RAM:** 32 GB DDR4
- **Display / Settings:** 2560×1440, `CONSOLE=series-s`, FSR 4.1.2 Quality + FSR 4.0.1 ML Frame Generation (`2x`), `lod_scale = 0.75`, `grass_lod = default`, `small_cull_threshold = default`
- **OS / Runtime:** Arch Linux (Omarchy), Hyprland (Wayland), Proton-CachyOS 11.0 (`x86_64_v3`)

### Real Gameplay Benchmarks (5-second samples, >1,000 draws/frame)
| Metric | 34-min Session (408 samples) | 2-hour Continuous Session (1,350 samples) |
|---|---|---|
| **Overall native FPS** | **30.61 fps** (~61 FG) · med **30.40** · peak **47.00** | **29.28 fps** (~58.5 FG) · med **27.90** · p90 **38.10** · peak **51.40** |
| **p10 native FPS** | **24.60 fps** | **23.50 fps** |
| **Heavy city (`8k–11k` draws/frame)** | **26.00 fps** avg · **26.30** med · `prep` **5.94 ms** (n=89) | **24.45 fps** avg · **24.40** med · `prep` **5.85 ms** (n=244) |
| **Overall `preparing` / GPU time** | **4.34 ms** preparing · **0.02 ms** GPU | **4.45 ms** preparing · **0.01 ms** GPU (max 12,395 draws/f) |
| **Session pacing (by quarter)** | Q1 `30.07` → Q2 `30.73` → Q3 `30.74` → Q4 `30.92` | Q1 `32.10` → Q2 `29.03` → Q3 `29.83` → Q4 `26.17` (`prep` 4.07→4.86 ms) |

*Note:* Thread-priority hijacking hooks (`recordside` / `SetProcessPriorityBoost`) were intentionally excluded because they degraded `preparing` time and frame pacing under Wine/Linux on 8-core CPUs; keeping only `LARP_DENORMALS=flush` (FTZ/DAZ) + Opus zero-alloc/decoder pooling delivered both higher city FPS and consistent `preparing` times across 2-hour sessions.

---

## Building & Running

### Linux (Proton / Wine)

Use the included Linux build and launch scripts:

```bash
./build.sh
```

Launch with `./launch-linux.sh` (or create a personal wrapper script):

```bash
WAYLAND=1 HDR=off CONSOLE=series-s FSR_FG_VER=4 \
  PROTON="/path/to/proton" \
  ./launch-linux.sh
```

### Windows x64 (Native)

**GPU compatibility:** Works on **AMD (RDNA 2+)**, **NVIDIA (Turing / GTX 16 / RTX 20+)**, and **Intel Arc** (any D3D12 GPU with Mesh Shaders).
- On **NVIDIA** or **AMD RDNA 2/3**, set `FSR_FG_VER=3` to use **FSR 3.1.6 Frame Generation** (`FSR_FG_VER=4` targets AMD RDNA 4 / RX 9000 ML FG).
- Use `-TargetCpu x86-64-v3` (the default) for a universal AVX2 build compatible with all modern Intel & AMD CPUs.

Requirements: Windows 10/11 x64, [Rust](https://rustup.rs/) (toolchain pinned in `rust-toolchain.toml`), Visual Studio Build Tools (C++17 / MSVC), and `dxc.exe` (included in the Windows 10/11 SDK or on `PATH`).

Use the included PowerShell script to build (and optionally package into `dist\larp-win64-*\`):

```powershell
# Universal AVX2 build (works on Intel Haswell+ / AMD Zen 1+):
.\build-windows.ps1 -TargetCpu x86-64-v3 -Package

# Or tuned specifically for your CPU (e.g. znver3, znver4, native):
.\build-windows.ps1 -TargetCpu znver3 -Package
```

Or build manually with Cargo:

```powershell
cargo build --release -p larp
target\release\larp.exe run <game dir>\<the title's exe> --execute
```

#### Windows Runtime DLLs (Optional but Recommended)
- **Do not** copy the `vkd3d-proton/` folder on Windows (those DLLs are for Linux/Proton only; Windows uses native D3D12).
- **FSR Upscaler & Frame Generation:** The title runs without extra DLLs in `native`/`taa` mode. To enable FSR 3/4 upscaling and Frame Generation on Windows, download the official **[AMD FidelityFX SDK](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/releases)** and place these signed DLLs next to `larp.exe`:
  - `amd_fidelityfx_dx12.dll`
  - `amd_fidelityfx_upscaler_dx12.dll`
  - `amd_fidelityfx_framegeneration_dx12.dll`
- **Windows 10 (older D3D12 runtime):** If your Windows 10 build lacks a recent D3D12 runtime, place the `D3D12\` folder (`D3D12Core.dll` / `d3d12SDKLayers.dll`) from the official **[Microsoft DirectX 12 Agility SDK](https://www.nuget.org/packages/Microsoft.Direct3D.D3D12)** next to `larp.exe`. Windows 11 normally works out of the box.

### Useful Environment Variables
- `FSR_FG_VER=4` (default) or `3` — switch between FSR 4.0.1 ML FG and FSR 3.1.6 FG.
- `LARP_DENORMALS=flush` (default) or `0` — toggle MXCSR FTZ/DAZ on title threads.
- `LARP_SKIP_EMPTY_LISTS=1` (default) or `0` — toggle empty host command list skipping.
- `LARP_HOST_DEDUPE=1` (default) or `0` — toggle redundant host fixed-function state deduplication.
- `LARP_VIEW_LEAKS=1` (default) or `0` — toggle placed-view padding normalization and 1M ownerless-view cap.
- `LARP_ARENA_KEEP=256` (default, MB) or `0` — MB of returned streaming arena pages kept committed.

---

## Credits

This fork builds directly on the work of the community (all GPL-3.0-or-later unless noted):

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors — the foundation of the compatibility layer.
- **[XCL](https://github.com/ivall/xcl)** by ivall and contributors (GPL-2.0-only) — behavioral reference for title fixes.
- **CNF-Larp-Linux** — Linux/Proton build & launcher base (`build.sh`, `launch-linux.sh`, `vkd3d-proton`).
- **[larpcity/larp](https://github.com/larpcity/larp)** — `mimalloc` v3 global allocator, Opus scratch-buffer pattern, SSR 4×4 reflection reciprocal rounding fix (`#3251`), zero-alloc copyback deduplication (`#2226`), held queue fence ref safety (`#3033`), and concurrent pipeline cache hit fix (`#2219`).
- **[VGLALALA/ReVictory-RDNA3](https://github.com/VGLALALA/ReVictory-RDNA3)** — empty host command list skipping (`LARP_SKIP_EMPTY_LISTS`) and `Host::execute` / `Host::execute_own` `must_run()` fix.
- **larp-amd** — lock-free `RangeSet`, AVX2 `changed_runs` shadow diff, DirectStorage scratch reuse, and zero-alloc RT/borrow paths.
- **[RicerBoy/DropItLikeItsHot](https://github.com/RicerBoy/DropItLikeItsHot)** (and **GIMZZY's fork**) — FTZ/DAZ (`LARP_DENORMALS=flush`), Opus decoder pooling, and atomic XMA context-word writes.
- **[dsvk/bandaid](https://github.com/dsvk/bandaid)** (and `larp-homie` contributors **unluckiestly** & **mikakod**) — `LARP_VIEW_LEAKS` (placed-view padding normalization & 1M ownerless-view cap), `LARP_ARENA_KEEP=256`, `LARP_HOST_DEDUPE`, and precomputed XMA decode tables (−14% decode CPU).
- **[Mythical Larp (`iris.radicle.network`)](https://radicle.network/nodes/iris.radicle.network/rad:z2tadPKSM3uTodtWFW6Fxwco7aksS)** — major source of performance, visual, and stability fixes cherry-picked into this fork (`slotfree` rescan skip, per-submission buffer objects, shared root signatures, dynamic weather fix, FSR FG late-wake pacer, BC7 decoder fix, wave32 reflection/probe/shadow & blocky RT local shadow fixes, descriptor/RT/resource anti-UAF fixes, audio mixer unlock, XMA decode speedup, draw-count release skip, DirectStorage destination index fix, tint-lookup anti-hang, 64 MiB Wine pipeline worker stack, save-game safety, GPU buffer sync, `native` upscaler mode, and `F10` controller toggle).

---

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
