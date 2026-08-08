# Flow

A Linux desktop tool for sorting, filtering, and compressing video files into AV1 — with BLAKE3 deduplication indexing.

Built with [egui](https://github.com/emilk/egui) and [eframe](https://github.com/emilk/egui).

## Features

- **Sort** — Organize files by extension into `MP4/`, `PREVIEW/`, `OTHER/` directories
- **Filter** — Quarantine low-quality videos (duration ≤ 3 s) into `LOW_QUALITY/`
- **Compress** — Transcode video to AV1 via VAAPI (hardware) or SVT-AV1 (software), preserving 10-bit depth, static color metadata (primaries/transfer/colorspace/range) and timestamps
- **Index** — Create BLAKE3 hash indexes for deduplication
- **Full Pipeline** — Run all steps sequentially with a single click

## Prerequisites

| Dependency | Purpose | Install |
|---|---|---|
| **ffmpeg** / **ffprobe** | Video transcoding & probing | `sudo apt install ffmpeg` |
| **b3sum** | BLAKE3 file hashing | `cargo install b3sum` |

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
| **Index** | Scan a directory and build a `.b3` BLAKE3 index file |
| **Full Pipeline** | Sort → Filter → Compress → Index |

### Settings

| Setting | Description |
|---|---|
| **Dry Run** | Preview operations without modifying files |
| **Encoder** | `VAAPI` (hardware, via `/dev/dri/renderD128`) or `SVT-AV1` (software) |
| **Codec Mode** | `non_av1` — transcode everything that isn't AV1; `hevc_only` — transcode only H.265/HEVC |
| **Keep Originals** | Preserve source files alongside compressed `_av1.mp4` companions |

### SVT-AV1 options

When using the software encoder:

- **Preset** (0–13) — lower = slower, better quality; default 8
- **CRF** (0–63) — lower = better quality, larger file; default 30
- **Threads** — pinned thread count (optional)
- **LP** — linear photo placing / parallelism (optional)

## Safety

- **Dry run** mode previews all operations before committing
- **Forbidden paths** — refuses to operate on system directories (`/proc`, `/sys`, `/dev`, `/etc`, …)
- **File locking** — uses `flock(2)` on `.flow.lock` to prevent concurrent instances on the same root
- **Integrity checks** — verifies file size and inode before overwriting; validates transcoded duration before replacing originals
- **Size gate** — keeps the original if the AV1 output isn't at least 10 % smaller (`SIZE_KEEP_RATIO = 0.90`)

## License

[Apache 2.0](LICENSE)