# Flow

[English](README.md) | [简体中文](README_zh.md)

Flow is a Linux desktop app for organizing video, encoding AV1, making HEVC previews and maintaining BLAKE3 integrity baselines. Built with [egui](https://github.com/emilk/egui) and [eframe](https://github.com/emilk/egui).

## Features

| Action | What it does |
|---|---|
| **Sort** | Recursively move MP4 files to `MP4/`, LRF files to `PREVIEW/` and other eligible files to `OTHER/` |
| **Filter** | Move clips of 3 seconds or less into `LOW_QUALITY/` |
| **Compress** | Encode eligible MP4 files as AV1 using VAAPI or SVT-AV1, with support for 10-bit video, static color metadata and file timestamps |
| **Preview** | Generate `_tiny.mp4` HEVC Main10 previews using VAAPI, with copied audio and 1920×1080 landscape or 1080×1920 portrait video |
| **Index** | Add new files to a `.b3` checksum list |
| **Full Pipeline** | Sort → Filter in `MP4/` → Compress → Index. Run Preview separately |

## Prerequisites

| Dependency | Use | Installation |
|---|---|---|
| **ffmpeg** / **ffprobe** | Media probing and conversion | Install the distribution's FFmpeg package with the encoders you need |
| **b3sum** | BLAKE3 indexing and verification | Install the system package or run `cargo install --locked b3sum` |
| **qt-faststart** | Optional lossless MP4 remux | Use the FFmpeg package or build `make qt-faststart` in the FFmpeg source tree |

Flow looks in `/usr/bin` and `/usr/local/bin`. It also checks the Cargo bin directory for `b3sum`. Use trusted installations and keep these tools up to date. VAAPI requires a supported GPU, driver and access to a render node such as `/dev/dri/renderD128`.

## Building

### 1. System dependencies

Wayland client-side window titles use Crossfont with Fontconfig and FreeType. Install the development packages and at least one system font. X11, Wayland and AccessKit support remain enabled.

**Ubuntu / Debian**

```bash
sudo apt update
sudo apt install -y build-essential git libxi-dev libxcursor-dev libxrandr-dev libxinerama-dev libxkbcommon-x11-0 \
  libgl-dev libclang-dev pkg-config libfontconfig-dev libfreetype-dev fonts-dejavu-core ffmpeg
```

**Fedora**

```bash
sudo dnf install -y gcc git libXi-devel libXcursor-devel libXrandr-devel libXinerama-devel libxkbcommon-x11 \
  mesa-libGL-devel clang-devel pkgconf-pkg-config fontconfig-devel freetype-devel dejavu-sans-fonts ffmpeg
```

### 2. Rust toolchain

Install stable Rust with [rustup](https://rustup.rs/). Use the checked-in dependency lockfile.

For Linux accessibility, Cargo fetches a pinned AT-SPI revision from GitHub on the first build. See [the AccessKit adapter notes](vendor/README.md) for the source, licenses and update procedure.

### 3. Build & run

```bash
git clone https://github.com/JasonL111/Flow-rs.git
cd Flow-rs
cargo run --locked
# Release build
cargo build --release --locked
./target/release/flow
```

## Usage

Choose a dedicated media folder under **Root**. The initial root is empty. Changing it resets the source, output and index paths. **Dry Run** and **Keep Originals** start enabled.

1. Select an action and click **Run**. Dry Run can probe files but creates no outputs or directories. Steps that depend on future moves or encodes are marked `deferred`.
2. Review the plan. The default input for compression and preview is `MP4/`. The suggested output folders are `MP4_C/` and `MP4_tiny/`.
3. Uncheck **Dry Run**, run again and confirm the Live paths. Review the completed, skipped and failed counts. A failed batch stops the pipeline. Cancellation and failures leave completed work in place.

Leave the compression output empty or choose the source directory to process each file in its own folder. A separate output collects results in one directory. Ordinary MP4 files with `_temp_` in their names are included. An empty index scan field means the root. These choices persist when switching to Live. Index and Full Pipeline keep separate settings. Compression checks conflicting fixed output names before encoding.

Sort skips hidden entries, version-controlled project trees, managed folders and the default output folders. Full Pipeline also excludes the selected output subfolder from sorting. Keep other custom outputs outside the sorting tree. Sort and Filter preserve duplicate files using names such as `clip__1.mp4`, even when the contents match.

Full Pipeline rejects a separate compression output at Root because the next Sort would move existing exports. Choose a dedicated subfolder, process in place or run Compress separately. In-place processing in a subfolder scanned by Filter, such as `MP4/day/`, still quarantines clips of 3 seconds or less before compression. Filter skips hidden and managed subfolders such as `LOW_QUALITY/` and `MP4_C/`. Selecting one of these directly as a compression source can still process its files. The progress panel shows which file is being inspected, then tracks batch and per-file encoding progress.

### Settings

| Setting | Behavior |
|---|---|
| **Encoder** | VAAPI by default, or SVT-AV1 for software compression. Preview always uses VAAPI |
| **Codec Mode** | `non_av1` selects non-AV1 video. `hevc_only` selects H.265/HEVC |
| **Keep Originals** | Create companion files such as `_av1.mp4`. Unchecking allows moves or replacement. Sources with extra unmapped tracks are retained during transcoding |
| **Size keep ratio** | The AV1 file must be smaller than 90% of the original by default. Otherwise Flow keeps the original content and uses `_oth` for companion files |
| **Fast Start MP4** | Move the `moov` atom to the front. If the size test fails, try `qt-faststart`. A failed remux logs a warning and uses `_qtfail` for the unmodified content |

SVT-AV1 and VAAPI encode 4:2:0 video. Flow targets 10-bit output for recognized 10-, 12-, 14- and 16-bit formats and checks the result before publishing it. Other inputs use the 8-bit path. VAAPI needs P010 and 10-bit AV1 encoding support for the 10-bit path. Keep the originals if you need higher precision or 4:2:2 or 4:4:4 chroma.

In `non_av1` mode, AV1 inputs and files tagged `_av1`, `_oth` or `_qtfail` can be copied or moved without encoding. In `hevc_only` mode they stay in place. Flow avoids remuxing an already optimized Fast Start input.

Before skipping an existing companion, preview or separate copy, Dry Run and Live compare FFprobe metadata. Container and primary video durations use the same tolerance as new outputs (2% of the source duration, clamped to 0.1–2 seconds and capped at 10%). Flow checks the expected video format, orientation, dimensions and relevant tracks. It compares each audio track’s average bitrate within 1% of the source when both rates are available. Missing rates are omitted. No audio or video content is sampled. Matching metadata cannot establish that the contents or encoder settings are identical.

An unreadable or conflicting output fails that item and leaves both files in place. The batch continues with other files. A failed compression batch stops Full Pipeline before indexing.

Preview targets 1/20 of the source bitrate with a 300 kb/s floor and a maximum of 1/6 of the source bitrate or the target, whichever is greater.

Previews choose landscape or portrait using pixel aspect ratio, rotation and reflection. Unknown pixel ratios default to square pixels. Rotated or mirrored inputs require FFmpeg with `-display_rotation` and a driver supporting the corresponding `transpose_vaapi` operation. Incomplete display matrices and unsupported transformations produce a preview error.

### SVT-AV1 options

- **Preset** ranges from 0 to 13, default 8. Lower values favor quality over speed.
- **CRF** ranges from 0 to 63, default 30. Lower values generally yield larger, higher-quality files.
- **CPU Limit** uses `/usr/bin/taskset` to restrict the encoder to the first *N* logical CPUs allowed by the current affinity mask. Leave blank for no affinity restriction.

## Checking a BLAKE3 baseline

Each record contains 64 lowercase hexadecimal digits, two spaces and a path relative to the scan directory. Both Dry Run and Live check that each file present can be opened for reading. Live hashes only new paths. It retains previous hashes and missing entries so verification can detect changed or deleted files. Run the check from the scan directory, even when the index is stored elsewhere.

```bash
cd /data/import/MP4_C
b3sum -c MP4_C.b3
```

If your local command for `b3sum` is `b3`, use `b3 -c MP4_C.b3`. Keep a trusted copy of the baseline separately. When an old flat index has ambiguous names, preserve it and choose a new `.b3` path. Unreadable entries, links or invalid records stop indexing.

On Linux filesystems supporting user attributes, newly written indexes store the scan directory device and inode in `user.flow.scan-root-v1`. When available, Flow also stores the directory creation time in `user.flow.scan-btime-v1` to help distinguish reused inodes. This leaves the checksum text unchanged.

Copies can lose these attributes and filesystem timestamp precision varies. Check the scan directory before syncing. If Flow cannot confirm both markers and the scan has both missing and new paths, it stops before appending. In that case or if a binding fails, keep the old list, verify it from the intended directory and choose another file for any new baseline.

## Safety and recovery

- Run as an unprivileged user on a local Linux filesystem supporting directory locks, `renameat2` and directory sync. Moves require the same filesystem. Choose UTF-8 paths outside protected directories (including `/tmp` and `/var`). Flow rejects `..` and symlinks in selected paths. Media scans skip links.
- Flow locks job directories and checks source identity and metadata before committing. Other software can still change files. Finish imports first, pause concurrent writers and keep backups. For untrusted media, isolate the job and deny network access even during Dry Run. The media tools access open files via `/proc/<pid>/fd`.
- Workers inherit Linux `no_new_privs` and a minimal environment. Media inputs are restricted to local formats and protocols. Probes have 60 seconds, hashing and remuxing have one hour per file, and encodes have 24 hours with a five-minute output inactivity timeout. Per-process virtual memory caps are 4 GiB for probes/hashing, 16 GiB for remuxing and 32 GiB for encoding. Use OS isolation and quotas for untrusted input.
- Before publication Flow checks duration, dimensions, rotation and the channel count, channel layout and sample rate of copied audio tracks. AV1 encoding applies the display rotation to the frames. Fast Start remuxing preserves the original dimensions and angle. Replaced originals and previous index versions go to a private `.flow-recovery/<id>/` next to the affected file. Verify results, restore any needed files and clean up manually to reclaim space.
- A pending recovery slot, `.flow-recovery/pending-<device>-<inode>-<id>/`, may hold either the original or an uncommitted candidate after interruption. Preserve both copies and compare the original identity with `stat -c '%d-%i' FILE`. Verify the contents before restoring.
- **Save task log** is off by default. When enabled for Live runs, it saves reports under `.flow-reports/` in the root. Reports record task paths relative to Root, including the scan directory and index file. External paths may include `../`. Logs may include file names and tool output. Review them before sharing and clean them up manually.

## Regression checks

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
# Linux accessibility test in a private Xvfb and D-Bus session
cargo build --locked
bash scripts/check-accesskit.sh target/debug/flow
# With b3sum, FFprobe and FFmpeg supporting libx264, libopenjpeg and libsvtav1
cargo test --locked -- --include-ignored --skip preview_all_encodes_landscape_and_portrait
# With a compatible VAAPI device at /dev/dri/renderD128
cargo test --locked preview_all_encodes_landscape_and_portrait -- --ignored
```

## License

[Apache 2.0](LICENSE)
