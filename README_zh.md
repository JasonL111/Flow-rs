# Flow

[English](README.md) | [简体中文](README_zh.md)

一款 Linux 桌面工具，用于对视频文件进行分类、筛选，并压缩为 AV1 — 自带 BLAKE3 去重索引。

基于 [egui](https://github.com/emilk/egui) 与 [eframe](https://github.com/emilk/egui) 构建。

## 功能特性

- **分类（Sort）** — 按扩展名将文件整理到 `MP4/`、`PREVIEW/`、`OTHER/` 目录
- **筛选（Filter）** — 将低质量视频（时长 ≤ 3 秒）隔离至 `LOW_QUALITY/`
- **压缩（Compress）** — 通过 VAAPI（硬件）或 SVT-AV1（软件）将视频转码为 AV1，保留 10-bit 位深、静态颜色元数据（原色/传输/色彩空间/范围）与时间戳
- **预览（Preview）** — 通过 VAAPI（硬件解码 + 编码）生成 1080p 小型 HEVC 预览：横屏 1920×1080 / 竖屏 1080×1920，VBR 目标码率 = 源码率 / 20、最大码率 = 源码率 / 6，音频直接复制，输出文件带 `_tiny` 后缀
- **索引（Index）** — 为去重创建 BLAKE3 哈希索引
- **完整流水线（Full Pipeline）** — 一键依次执行全部步骤

## 前置依赖

| 依赖 | 用途 | 安装 |
|---|---|---|
| **ffmpeg** / **ffprobe** | 视频转码与探测 | `sudo apt install ffmpeg` |
| **b3sum** | BLAKE3 文件哈希 | `cargo install b3sum` |
| **qt-faststart** | 无损 MP4 faststart 重封装（仅在启用 **Fast Start MP4** 且转码未达到压缩比阈值时使用） | 从 `ffmpeg/tools/qt-faststart.c` 编译（在 ffmpeg 源码树中执行 `make qt-faststart`），安装到 `/usr/bin` 或 `/usr/local/bin`，或任意 PATH 路径 |

硬件编码需要支持 VAAPI 的 GPU 以及 `/dev/dri/renderD128` 设备节点。

## 构建

### 1. 系统依赖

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

### 2. Rust 工具链

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

### 3. 构建与运行

```bash
git clone https://github.com/JasonL111/flow-rs.git
cd flow-rs

# debug
cargo run

# release（优化二进制）
cargo build --release
./target/release/flow
```

## 使用方法

启动 GUI 并选择根目录。从侧边栏选择一个操作：

| 操作 | 说明 |
|---|---|
| **Sort** | 按扩展名将文件移动到 `MP4/`、`PREVIEW/`、`OTHER/` |
| **Filter** | 将短视频（≤ 3 秒）移动到 `LOW_QUALITY/` |
| **Compress** | 将符合条件的视频转码为 AV1；输出到源目录或单独的 `_C` 目录 |
| **Preview** | 通过 VAAPI 生成 1080p 小型 HEVC 预览（`_tiny.mp4`），输出到单独的 `_tiny` 目录 |
| **Index** | 扫描目录并生成 `.b3` BLAKE3 索引文件 |
| **Full Pipeline** | Sort → Filter → Compress → Index |

### 设置

| 设置 | 说明 |
|---|---|
| **Dry Run** | 仅预览操作，不修改文件 |
| **Encoder** | `VAAPI`（硬件，通过 `/dev/dri/renderD128`）或 `SVT-AV1`（软件） |
| **Codec Mode** | `non_av1` — 转码所有非 AV1 内容；`hevc_only` — 仅转码 H.265/HEVC |
| **Keep Originals** | 保留源文件，同时保留压缩后的 `_av1.mp4` 副本 |
| **Fast Start MP4** | 将转码后 MP4 的 `moov` 原子移至文件头部（`+faststart`），使播放可在下载完成前开始。当转码未达到压缩比阈值时，使用 `qt-faststart` 对原文件进行无损重封装以保持 faststart 不变；若重封装失败，则以 `_qtfail` 后缀输出非 faststart 副本并记录警告日志 |

### SVT-AV1 选项

使用软件编码器时：

- **Preset**（0–13）— 数值越小越慢、质量越好；默认 8
- **CRF**（0–63）— 数值越小质量越好、文件越大；默认 30
- **CPU Limit** — 通过 Linux CPU 亲和性（`taskset -c 0-N-1`）将编码进程限制在最多 *N* 个逻辑 CPU 上运行。留空表示不限制。**这不是** SVT 的 `lp`/`pin`，也不是 FFmpeg 的线程数 — 内核调度器只是阻止 FFmpeg 的线程跑到所选 CPU 范围之外。需要系统安装 `taskset` 工具。

## 安全性

- **Dry run** 模式在执行前预览所有操作
- **禁用路径** — 拒绝操作系统目录（`/proc`、`/sys`、`/dev`、`/etc` 等）
- **文件锁** — 在根目录使用 `flock(2)` 锁定 `.flow.lock`，防止同一根目录上的并发实例
- **完整性校验** — 覆盖前校验文件大小与 inode；替换原文件前验证转码时长
- **压缩比阈值** — 当 AV1 输出不够小时保留原文件（可在界面中配置；默认要求输出 `< 0.90` × 原始大小，即至少小 10 %）

## 许可证

[Apache 2.0](LICENSE)