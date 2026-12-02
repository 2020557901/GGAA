# GGAA PC 整合包

**[下载测试版 / Download preview](https://github.com/2020557901/GGAA/releases/download/v0.1.0-preview.1/GGAA-PC-Integration.zip)** · [发布说明 / Release notes](https://github.com/2020557901/GGAA/releases/tag/v0.1.0-preview.1)

基于 Whiplash NVIDIA 的非官方 Windows x64 整合测试版。 这是个人借助 AI 整理、修改和打包的非官方整合版。

- **键鼠适配**：包含原生鼠标视角、驾驶键位、键鼠提示和 F9 键位编辑。默认鼠标左键加油，W 驾驶油门。
- **手机操作**：首页滚轮左右切换 App；直接进入 App 后，滚轮同时模拟方向键上下和右摇杆上下。
- **豪华版附加权益兼容**：包含本地附加权益处理。实际可用内容取决于你自行提供的游戏文件。
- **便携默认配置**：请求 4K、DLSS Quality 和 4× 帧生成。实际支持取决于显卡、驱动和运行库。
- **RTX 4090 实测**：4K 输出、DLSS Quality，部分游戏场景的原始渲染帧率约 **20–30 FPS**（帧生成前）。以上为个人单机测试，尚未经过广泛验证，实际表现随场景与硬件配置变化。

到 [Releases](https://github.com/2020557901/GGAA/releases/tag/v0.1.0-preview.1) 下载便携 ZIP。解压后运行 `Play-GGAA.cmd`，选择自己的游戏 EXE。包内包含对应源码和 GPL 许可证。

## English · GGAA PC Integration Pack

An unofficial Windows x64 preview based on Whiplash NVIDIA. This is an unofficial personal build assembled, modified, and packaged with AI assistance.

- **Keyboard and mouse support.** Native mouse camera control, keyboard driving controls, keyboard and mouse prompts, and an F9 key-binding editor. Left-click refuels and W accelerates when driving.
- **In-game phone.** Scroll left or right through apps on the home screen. Inside an app, the wheel sends vertical D-pad and right-stick input, including when the phone opens directly into an app.
- **Deluxe Edition add-on entitlement compatibility.** Available content depends on the game files you supply.
- **Default graphics settings.** 4K output, DLSS Quality, and 4× frame generation where supported. Asset-based pipeline prediction, refreshes scoped to written ranges, and parallel CPU upload are disabled by default. The standard pipeline cache and upload-list reuse remain enabled.
- **RTX 4090 performance.** Approximately **20–30 FPS before frame generation** in some gameplay scenes at 4K output with DLSS Quality. This was personal testing on a single PC and has not been widely verified. Performance varies by scene and hardware.

Download **GGAA-PC-Integration.zip** from [Releases](https://github.com/2020557901/GGAA/releases/tag/v0.1.0-preview.1), extract it, run `Play-GGAA.cmd`, and select your own game executable. The archive includes the application, corresponding source code, a GPL license, and Chinese setup instructions. You supply the base game and any Deluxe Edition content.

The preview passed offline input regression tests, OCR replay of previously captured phone screens, and portable launcher argument checks. Opening directly into an app in this build still awaits in-game validation.

## 上游说明

# Whiplash NVIDIA (`dev`)

A compatibility layer that runs an Xbox Series title natively on Windows from
files the user supplies, tuned for NVIDIA GeForce (Ada / Blackwell Wave32)
cards. It runs the title's own x86-64 code directly on your processor, stands in
for the console's system software underneath it, and translates the title's
GFX10 shaders to Direct3D 12 Shader Model 6.6 DXIL.

**This repository contains no game files, code, or assets.** You need your own
copy of the title, from your own console, on your own disk. This project is
not affiliated with or endorsed by the title's developer or publisher.

---

## Requirements

- **OS:** Windows 11 x64 (or Windows 10 x64 with Microsoft's D3D12 Agility SDK `D3D12Core.dll` placed in `D3D12\` beside `whiplash-nvidia.exe` so SM 6.6 root signatures are supported; see also [docs/linux-proton.md](docs/linux-proton.md) for experimental Linux/Proton notes).
- **CPU:** x86-64 with **AVX2**.
- **GPU:** Direct3D 12 GPU with **Shader Model 6.6** and **Mesh Shader** support (tuned for NVIDIA Ada/Blackwell Wave32 cards).
- **Memory:** 32 GiB system RAM supported with automatic Windows paging and OS-commit-aware residency management (see [docs/windows-memory.md](docs/windows-memory.md)).
- **Build tools:** The Rust toolchain pinned in `rust-toolchain.toml`, MSVC C++ build tools, and a Windows 10/11 SDK.

---

## Build

```powershell
# Release build (uses mimalloc by default; set WHIPLASH_HEAP=system to fall back to the Windows heap)
cargo build --release --locked --bin whiplash-nvidia

# Diagnostics build (enables frame replay, crash/stack dumps, D3D12 debug hooks, and extra profilers)
cargo build --profile diag --locked --bin whiplash-nvidia --features diagnostics
```

---

## Configure & Run

Set `WHIPLASH_GAME_DIR`, `WHIPLASH_CACHE_DIR`, and `WHIPLASH_DATA_DIR` (or point
`WHIPLASH_CONFIG` at a TOML config file) to folders **outside** this repository
(caches and saves are also prevented from living inside your game dump). Inspect
resolved paths with:

```powershell
target\release\whiplash-nvidia.exe config
```

### Quick Start (`whiplash-nvidia play`)

`whiplash-nvidia.exe play` applies the verified `dev` runtime defaults
automatically (per-GPU DXGI VRAM auto-budget, on-demand mip levels, GPU-resident
tracking, async PSO library save, split indirect dispatch, paired-lane allowlist,
title camera/normals for ambient lighting, and helper-thread priority tuning).

Place `target\release\whiplash-nvidia.exe` beside the title's
`MicrosoftGame.config` and run it directly (double-click or from a terminal), or
pass either the game folder or executable path:

```powershell
# Series X profile (stock 4K output; accepts a game folder or executable path)
target\release\whiplash-nvidia.exe play "<path-to-game-folder-or-exe>"

# Series S profile (1080p output, lower VRAM/commit footprint, native FidelityFX interposition)
target\release\whiplash-nvidia.exe play "<path-to-game-folder-or-exe>" --series-s

# Preload shaders and pipelines ahead of first launch (resumable if interrupted)
target\release\whiplash-nvidia.exe preload "<path-to-title-folder>"
```

### Direct Runner & Offline Tools

```powershell
# Run directly with explicit switches
target\release\whiplash-nvidia.exe run "<path-to-title.exe>" --execute --console series-s

# Pre-translate shaders into the cache (or --index-only for precompiled 0x1c8/0x218 lookup)
target\release\whiplash-nvidia.exe shaders "<path-to-title-folder>"
target\release\whiplash-nvidia.exe shaders --index-only "<path-to-title-folder>"

# Pre-warm host driver pipelines recorded by earlier runs
target\release\whiplash-nvidia.exe warm --used

# Offline shader translation census / DXIL validation
target\release\whiplash-nvidia.exe translate --validate "<path-to-title-folder>"

# Verify optional Streamline DLSS / Frame Generation DLLs without launching the title
target\release\whiplash-nvidia.exe upscaler-check --device
```

This build downloads nothing. Optional vendor libraries are placed manually by
the user (and `whiplash-nvidia play` prints the exact destination if enabled
without them):
- **D3D12 Agility SDK (Windows 10):** `D3D12\D3D12Core.dll` beside `whiplash-nvidia.exe`.
- **NVIDIA Streamline / DLSS:** Set `WHIPLASH_STREAMLINE_DIR` (or place `sl.interposer.dll` in the default per-user `nvidia-sdk\Streamline\bin\x64\` directory printed by `whiplash-nvidia play`).
- **AMD FidelityFX FSR 3 Frame Generation:** Set `WHIPLASH_FIDELITYFX_DIR` (or place the DLLs in the default per-user `amd-fidelityfx\` directory printed by `whiplash-nvidia play`).

Executable binary patching for non-stock output sizes or Series X upscaler
injection is omitted in this build. Use `--console series-s` / `--series-s` for
1080p output and native FidelityFX interposition.

---

## In-Game Controls & Overlays

- **F1:** Open the in-game settings menu (saves under `WHIPLASH_HOME` or the default local app-data folder, including `EXPORT SAVE` / `IMPORT SAVE` sharing).
- **F3:** Toggle the release performance HUD (frame pacing percentiles, VRAM local/budget/shared usage, Windows commit headroom, BVH/pipeline counters).
- **Title Bar:** Displays live frame rate, frame time, draws, and memory telemetry.
- **Input:** Native XInput + DualSense controller support, plus opt-in PC keyboard/mouse bindings.
- **Offline by design:** No online play and no network features (`rpcrt4` / networking stubs keep all title traffic offline).

---

## Key Capabilities

- **Unified GFX10 -> DXIL Shader Compiler:** Blackwell/Ada Wave32 lowering, 32 KiB mesh+pixel signature linking, native `f64` lowering, sound mod-256 LDS ordering proof (`lds_order.rs`), O(N) structuring with recursion depth guards (`depth.rs`), CPU 64-lane Wave64 reference model (`wave_model.rs`), written-resource analysis (`written.rs`), split-dispatch first-group lowering (`first_group.rs`), 3D LUT linear-clamp filtering, strict-halves/pair-meetings checks, and automatic BLAKE3 cache invalidation.
- **32 GiB Residency & GPU Memory Architecture:** Unified OS-commit-aware and VRAM-watermarked residency manager, Class 2 GPU-resident tracking (`gpu_owned.rs`), 64 KiB Tier-4 sparse virtual buffer pools (`sparse_buf.rs`), 1,000,000-slot NVIDIA shader-visible heap (`737,855` bindless + `262,144` L1-resident `DynamicBits`), fence-gated pool rest & deferred retirement (`bury_lag()`), deterministic static-sampler ordering (`pipeline/samplers.rs`), bounded/async PSO library checkpointing, indirect `>65,535`-group dispatch splitting, and hybrid `mimalloc` allocator (`WHIPLASH_HEAP=system` escape hatch).
- **Lighting, Upscaling & UX:** Ambient indirect-light estimator with indoor reflections, EMA settle, and opt-in title camera/normals; opt-in RT indirect lighting; NVIDIA Streamline DLSS/FG & AMD FSR 3 FG interposition; F1 menu, F3 HUD, borderless window mode, and Bink movie skip.
- **Diagnostics & Replay:** Frame capture & offline replay ([docs/replay.md](docs/replay.md)), native D3D12 `BeginEvent`/`EndEvent` pass & title markers, PIX markers, Aftermath crash dumps, graph dumps, live target-dump trigger, and `--capture-safe-uploads`.

---

## Launcher Environment Variables

`whiplash-nvidia.exe` maps launcher-facing `WHIPLASH_*` environment variables
before any worker thread starts (additional per-feature runtime switches are
documented in the source where each switch is read and in `whiplash-nvidia.exe
play --help`):

| Variable | Effect |
|---|---|
| `WHIPLASH_HOME` | Override the root directory for settings, logs, and caches |
| `WHIPLASH_CONFIG` | Path to a custom TOML configuration file |
| `WHIPLASH_GAME_DIR` | Path to the read-only game installation folder |
| `WHIPLASH_CACHE_DIR` | Path to the shader and pipeline cache folder |
| `WHIPLASH_DATA_DIR` | Path to the saves and runtime data folder |
| `WHIPLASH_ADAPTER` / `WHIPLASH_D3D12_ADAPTER` | Select a specific GPU adapter by index or name substring |
| `WHIPLASH_HEAP=system` | Bypass `mimalloc` and use the Windows process heap |
| `WHIPLASH_STREAMLINE_DIR` | Directory containing NVIDIA Streamline / DLSS DLLs |
| `WHIPLASH_FIDELITYFX_DIR` | Directory containing AMD FidelityFX FSR 3 DLLs |
| `WHIPLASH_LOG` | Logging filter level (e.g. `info`, `debug`) |
| `WHIPLASH_PRELOAD=1` | Run shader and pipeline preloading before launching |

---

## Documentation

- [AGENTS.md](AGENTS.md) — Org-wide rules and setup commands
- [docs/agents/workflow.md](docs/agents/workflow.md) — Claiming, branches, pull requests, and reviews
- [docs/agents/testing.md](docs/agents/testing.md) — Local CI gates and standard game test protocol
- [docs/agents/safety.md](docs/agents/safety.md) — Tokens, destructive commands, and posting rules
- [docs/architecture.md](docs/architecture.md) — Workspace crate boundaries and data flow
- [docs/asset-policy.md](docs/asset-policy.md) — Strict zero-game-asset repository policy
- [docs/windows-memory.md](docs/windows-memory.md) — Windows commit charge, paging, and 32 GiB / 8 GiB VRAM troubleshooting
- [docs/replay.md](docs/replay.md) — Frame capture and offline replay workflow
- [docs/fork-ray-tracing.md](docs/fork-ray-tracing.md) — Ray tracing and BVH architecture notes
- [docs/findings.md](docs/findings.md) — Performance investigation notes
- [docs/native-graphics-proposal.md](docs/native-graphics-proposal.md) — Native Graphics settings integration proposal
- [docs/linux-proton.md](docs/linux-proton.md) — Experimental Linux / Proton notes
- [docs/external-rd-roadmap.md](docs/external-rd-roadmap.md) — External R&D roadmap

---

## Checks & Testing

Run all local checks before opening a pull request (see
[docs/agents/testing.md](docs/agents/testing.md)):

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --all-features --locked -- --test-threads=1
cargo run --locked -p xtask -- policy
```

---

## Credits

Whiplash NVIDIA is built by the Whiplash team and contributors across the
shader-compiler, D3D12-backend, HLE, testing, and research communities.
Contributor credits are maintained through the team credits process (`#23`), and
detailed technical attributions are kept in the team repository's history.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE); the sole non-source data file is
documented in [docs/asset-policy.md](docs/asset-policy.md).
