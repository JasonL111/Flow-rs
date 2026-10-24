# Flow

[English](README.md) | [简体中文](README_zh.md)

A Linux desktop tool for sorting, filtering, and compressing video files into AV1 — with BLAKE3 deduplication indexing.

Built with [egui](https://github.com/emilk/egui) and [eframe](https://github.com/emilk/egui).

## Features

- **Sort** — Organize files by extension into `MP4/`, `PREVIEW/`, `OTHER/` directories
- **Filter** — Quarantine low-quality videos (duration ≤ 3 s) into `LOW_QUALITY/`
- **Compress** — Transcode video to AV1 via VAAPI (hardware) or SVT-AV1 (software), preserving 10-bit depth, static color metadata (primaries/transfer/colorspace/range) and timestamps
- **Preview** — Generate tiny 1080p HEVC previews via VAAPI (hardware decode + encode): landscape 1920×1080 / portrait 1080×1920, VBR with target = source bitrate / 20 and max = source bitrate / 6, audio copied, output suffixed `_tiny`
- **Index** — Create BLAKE3 hash indexes for deduplication
- **Full Pipeline** — Run all steps sequentially with a single click

## Prerequisites

| Dependency | Purpose | Install |
|---|---|---|
| **ffmpeg** / **ffprobe** | Video transcoding & probing | `sudo apt install ffmpeg` |
| **b3sum** | BLAKE3 file hashing | `cargo install b3sum` |
| **qt-faststart** | Lossless MP4 faststart remux (used when **Fast Start MP4** is enabled and a transcode does not beat the size gate) | build from `ffmpeg/tools/qt-faststart.c` (`make qt-faststart` in the ffmpeg source tree) and install to `/usr/bin` or `/usr/local/bin`, or any PATH location |

Hardware encoding requires a VAAPI-capable GPU and the `/dev/dri/renderD128` device node.

## Building

### 1. System dependencies

**Ubuntu / Debian**

```bash
sudo apt update
sudo apt install -y libxi-dev libxcursor-dev libxrandr-dev libxinerama-dev \
  libgl-dev libclang-dev pkg-config ffmpeg
```

**Fedora**

```bash
sudo dnf install -y libXi-devel libXcursor-devel libXrandr-devel libXinerama-devel \
  mesa-libGL-devel clang-devel pkgconf-pkg-config ffmpeg
```

### 2. Rust toolchain

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

### 3. Build & run

```bash
git clone https://github.com/JasonL111/flow-rs.git
cd flow-rs

# debug
cargo run

# release (optimized binary)
cargo build --release
./target/release/flow
```

## Usage

Launch the GUI and select a root directory. Choose an action from the sidebar:

| Action | Description |
|---|---|
| **Sort** | Move files into `MP4/`, `PREVIEW/`, `OTHER/` by extension |
| **Filter** | Move short videos (≤ 3 s) into `LOW_QUALITY/` |
| **Compress** | Transcode eligible videos to AV1; output goes to source dir or a separate `_C` dir |
| **Preview** | Generate tiny 1080p HEVC previews (`_tiny.mp4`) via VAAPI into a separate `_tiny` dir |
| **Index** | Scan a directory and build a `.b3` BLAKE3 index file |
| **Full Pipeline** | Sort → Filter → Compress → Index |

### Settings

| Setting | Description |
|---|---|
| **Dry Run** | Preview operations without modifying files |
| **Encoder** | `VAAPI` (hardware, via `/dev/dri/renderD128`) or `SVT-AV1` (software) |
| **Codec Mode** | `non_av1` — transcode everything that isn't AV1; `hevc_only` — transcode only H.265/HEVC |
| **Keep Originals** | Preserve source files alongside compressed `_av1.mp4` companions |
| **Fast Start MP4** | Move the `moov` atom to the front of transcoded MP4 files (`+faststart`) so playback can begin before download finishes. When a transcode does not beat the size gate, the original is losslessly remuxed with `qt-faststart` to keep the faststart invariant; if that remux fails, a non-faststart copy is emitted with the `_qtfail` suffix and a warning is logged |

### SVT-AV1 options

When using the software encoder:

- **Preset** (0–13) — lower = slower, better quality; default 8
- **CRF** (0–63) — lower = better quality, larger file; default 30
- **CPU Limit** — pin the encoder process to at most *N* logical CPUs via Linux CPU affinity (`taskset -c 0-N-1`). Leave empty for no limit. This is **not** SVT `lp`/`pin` or an FFmpeg thread count — the kernel scheduler simply prevents FFmpeg's threads from running outside the chosen CPU range. Requires the `taskset` utility.

## Safety

- **Dry run** mode previews all operations before committing
- **Forbidden paths** — refuses to operate on system directories (`/proc`, `/sys`, `/dev`, `/etc`, …)
- **File locking** — uses `flock(2)` on `.flow.lock` to prevent concurrent instances on the same root
- **Integrity checks** — verifies file size and inode before overwriting; validates transcoded duration before replacing originals
- **Size gate** — keeps the original if the AV1 output isn't small enough (configurable in the UI; default requires output `< 0.90` × original size, i.e. at least 10 % smaller)

## License

[Apache 2.0](LICENSE)