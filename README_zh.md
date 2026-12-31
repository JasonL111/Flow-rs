# Flow

[English](README.md) | [简体中文](README_zh.md)

Flow 是一款 Linux 桌面工具，用于整理视频、转码 AV1、生成 HEVC 预览和维护 BLAKE3 完整性校验基线。界面基于 [egui](https://github.com/emilk/egui) 与 [eframe](https://github.com/emilk/egui) 构建。

## 功能特性

| 操作 | 说明 |
|---|---|
| **Sort** | 递归分类，将 MP4 文件移入 `MP4/`、LRF 文件移入 `PREVIEW/`，其余符合条件的文件移入 `OTHER/` |
| **Filter** | 将时长不超过 3 秒的视频移入 `LOW_QUALITY/` |
| **Compress** | 用 VAAPI 或 SVT-AV1 将符合条件的 MP4 转码为 AV1，支持保留 10-bit 位深、静态颜色元数据和文件时间戳 |
| **Preview** | 用 VAAPI 生成 `_tiny.mp4` HEVC Main10 预览，横屏 1920×1080，竖屏 1080×1920，音频直接复制 |
| **Index** | 向 `.b3` 校验清单添加新文件 |
| **Full Pipeline** | Sort → 在 `MP4/` 内执行 Filter → Compress → Index。Preview 需单独运行 |

## 前置依赖

| 依赖 | 用途 | 安装 |
|---|---|---|
| **ffmpeg** / **ffprobe** | 媒体探测和转码 | 安装发行版提供的 FFmpeg，确认包含所需编码器 |
| **b3sum** | BLAKE3 索引和校验 | 安装系统软件包或执行 `cargo install --locked b3sum` |
| **qt-faststart** | 可选的无损 MP4 重封装 | 使用 FFmpeg 软件包提供的工具，或在 FFmpeg 源码树中执行 `make qt-faststart` |

Flow 在 `/usr/bin` 和 `/usr/local/bin` 中查找工具。`b3sum` 也可安装到 Cargo 的 bin 目录。请使用可信来源并及时更新。VAAPI 需要兼容的 GPU、驱动以及访问渲染设备（如 `/dev/dri/renderD128`）的权限。

## 构建

### 1. 系统依赖

Wayland 客户端绘制的窗口标题通过 Crossfont 使用 Fontconfig 和 FreeType。请安装相应的开发包和至少一种系统字体。X11、Wayland 和 AccessKit 无障碍支持保持启用。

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

### 2. Rust 工具链

通过 [rustup](https://rustup.rs/) 安装稳定版 Rust，构建时使用仓库内锁定的依赖版本。

Linux 无障碍支持使用固定版本的 AT-SPI。首次构建时 Cargo 会从 GitHub 获取对应提交。源码、许可证和更新步骤见 [AccessKit 适配器说明](vendor/README.md)。

### 3. 构建与运行

```bash
git clone https://github.com/JasonL111/Flow-rs.git
cd Flow-rs
cargo run --locked
# 发布版
cargo build --release --locked
./target/release/flow
```

## 使用方法

在 **Root** 中选择专用素材目录。根目录初始为空，切换后会重置来源、输出和索引路径。**Dry Run** 和 **Keep Originals** 默认开启。

1. 选择操作并点击 **Run**。预演可能调用媒体探测工具，不创建输出文件或目录。依赖后续移动或转码结果的步骤会标记为 `deferred`（待确定）。
2. 核对计划。压缩和预览的默认输入目录为 `MP4/`，建议输出目录分别为 `MP4_C/` 和 `MP4_tiny/`。
3. 取消勾选 **Dry Run**，重新运行，确认 Live 模式下的实际路径。查看完成、跳过和失败数量。批次失败会阻止流水线继续执行，取消或失败时已完成的操作仍然保留。

压缩输出留空或与来源相同时，Flow 在每个文件所在的目录原地处理，保留子目录结构。另选输出目录时，所有结果集中写入该目录。文件名中含有 `_temp_` 的普通 MP4 仍参与处理。索引扫描目录留空表示根目录。切换到 Live 会保留这些选择。单独的 Index 和 Full Pipeline 分别记住设置。若不同源会写入同一个固定目标，压缩会在开始编码前报告冲突。

Sort 跳过隐藏项、版本控制项目、受管目录和默认输出目录。Full Pipeline 分类时还会跳过本次选择的输出子目录。建议将其他自定义输出放在分类目录之外。Sort 和 Filter 遇到重名时会保留两份文件，即使内容相同，也会给新文件加上编号，如 `clip__1.mp4`。

Full Pipeline 不允许将分类根目录用作与来源不同的压缩输出目录，以免下次分类时搬走已有产物。可选择独立子目录、原地处理或单独运行 Compress。在 Filter 扫描范围内的子目录（如 `MP4/day/`）原地处理时，仍会先隔离不超过 3 秒的短片。Filter 跳过隐藏子目录以及 `LOW_QUALITY/`、`MP4_C/` 等受管子目录。若直接将这些目录选为压缩来源，其中的文件仍可参与压缩。压缩预检显示正在检查的文件，编码时同时显示当前文件进度和已处理数量。

### 设置

| 设置 | 说明 |
|---|---|
| **Encoder** | 默认使用 VAAPI 硬件编码，可切换到 SVT-AV1 软件压缩。生成预览始终使用 VAAPI |
| **Codec Mode** | `non_av1` 选择非 AV1 视频，`hevc_only` 仅选择 H.265/HEVC |
| **Keep Originals** | 保留原件并生成 `_av1.mp4` 等副本。关闭后允许移动或替换原件。转码时如有未纳入输出的额外轨道，仍保留原件 |
| **Size keep ratio** | 默认仅接受小于原件体积 90% 的 AV1 文件。未达标时保留原始内容，另存副本时使用 `_oth` 后缀 |
| **Fast Start MP4** | 将 `moov` 原子移至文件头部。压缩比未达标时尝试用 `qt-faststart` 重封装。失败时记录警告，并以 `_qtfail` 后缀保留原始内容 |

SVT-AV1 和 VAAPI 均输出 4:2:0。对于识别出的 10、12、14、16 位素材，Flow 以 10 位编码，并在发布前核对输出格式。其他输入沿用 8 位路径。VAAPI 的 10 位路径需要设备支持 P010 和 10 位 AV1 编码。如果还需要更高位深或 4:2:2、4:4:4 色度采样，请保留原片。

`non_av1` 模式可以直接复制或移动已有 AV1 和带 `_av1`、`_oth` 或 `_qtfail` 后缀的文件。`hevc_only` 模式会原地跳过这些文件。已启用 Fast Start 的原片在压缩比未达标时无需再重封装。

预演和实际执行在跳过已有压缩产物、回退副本、预览或单独目录中的同名副本前，会用 FFprobe 比对媒体信息。容器和主视频轨道时长沿用新产物的校验规则，分别取对应原始时长的 2%，限制在 0.1 至 2 秒内，且不超过对应原始时长的 10%。Flow 还会核对预期的视频格式、方向、尺寸和相关轨道。每条音轨的平均码率允许相对原片偏差 1%，任一侧缺少码率时略过该项。此检查不抽样读取音视频内容。即使媒体信息匹配，内容或编码参数也可能不同。

已有产物无法解析或信息冲突时，Flow 保留双方文件并将该项记为失败，继续处理本批其他文件。全流程中的压缩批次如果失败，后续索引步骤不会执行。

预览目标码率为源码率的 1/20，最低 300 kb/s。最大码率取源码率的 1/6 与目标码率中的较大值。

预览根据像素宽高比、旋转和镜像信息选择横屏或竖屏。像素宽高比未知时按方形像素处理。带旋转或镜像的输入需要支持 `-display_rotation` 的 FFmpeg 和支持相应 `transpose_vaapi` 操作的驱动。显示矩阵不完整或含不支持的变换时，预览会报告错误。

### SVT-AV1 选项

- **Preset** 范围 0–13，默认 8。数值越小，速度越慢，质量通常越高。
- **CRF** 范围 0–63，默认 30。数值越小，质量通常越高，文件越大。
- **CPU Limit** 通过 `/usr/bin/taskset` 将编码进程限制在当前进程允许使用的前 *N* 个逻辑 CPU 上。留空表示不限制 CPU 亲和性。

## 校验 BLAKE3 基线

每条记录依次包含由 64 个小写十六进制字符组成的摘要、两个空格和相对于扫描目录的路径。预演和正式同步都会逐个检查现存文件能否打开。正式同步只计算新路径的摘要，保留已有哈希和已缺失文件的记录，以便发现文件修改或删除。即使清单另存于其他位置，也应在扫描目录下执行校验。

```bash
cd /data/import/MP4_C
b3sum -c MP4_C.b3
```

如果本机将 `b3sum` 命名为 `b3`，可执行 `b3 -c MP4_C.b3`。建议另外保管一份可信基线。若旧清单只记录文件名，无法确定对应的子目录，请保留旧清单并选择新的 `.b3` 路径。遇到不可读条目、链接或无效记录时，索引操作会停止。

新写入的清单在支持用户扩展属性的 Linux 文件系统上用 `user.flow.scan-root-v1` 保存扫描目录的设备号和 inode。如果文件系统提供目录创建时间，还会用 `user.flow.scan-btime-v1` 保存该时间，以降低目录重建后 inode 被复用的风险。清单正文保持不变。

复制文件可能丢失扩展属性，部分文件系统的创建时间精度有限。请核对扫描根目录。若无法同时确认上述标记，且扫描结果既有旧路径缺失又有新路径出现，Flow 会停止追加。遇到这种情况或绑定不匹配时，请保留旧清单，先在预期目录校验，确需新建基线时另选文件。

## 安全与恢复

- 使用普通账号和支持目录锁、`renameat2`、目录同步的 Linux 本地文件系统。移动操作要求源与目标位于同一文件系统。请选择受保护目录（包括 `/tmp` 和 `/var`）以外的 UTF-8 路径。Flow 拒绝 `..` 和所选路径中的符号链接，媒体扫描跳过链接。
- Flow 锁定任务目录并在提交前检查源文件身份和元数据，其他程序仍可修改文件。请先完成导入，暂停其他写入任务并做好备份。处理不可信媒体时，建议隔离任务并禁用网络，预演时同样适用。媒体工具通过 `/proc/<pid>/fd` 访问已打开的文件。
- 子进程继承 Linux `no_new_privs` 和最小环境，只允许指定的本地媒体格式和协议。探测超时 60 秒，每个文件的哈希计算和重封装各限 1 小时，转码限 24 小时，连续 5 分钟无输出也会终止。各进程虚拟内存上限分别为探测和哈希计算 4 GiB、重封装 16 GiB、转码 32 GiB。处理外部素材时仍需操作系统隔离和配额。
- 发布前会核验时长、画面尺寸、旋转标记以及复制音轨的声道数、声道布局和采样率等信息。AV1 转码会按显示方向旋转画面，Fast Start 重封装保留原尺寸和角度。被替换的原件和旧版索引存放在原文件所在目录的私有子目录 `.flow-recovery/<id>/`。核实结果并恢复所需文件后，请手动清理以释放空间。
- 中断可能留下 `.flow-recovery/pending-<设备号>-<inode>-<id>/`。其中可能是候选产物，也可能是原件。请保留现场，使用 `stat -c '%d-%i' 文件名` 对照原件身份并核验内容后再决定是否恢复。
- **Save task log** 默认关闭。仅在 Live 模式勾选后，才会将任务报告保存至根目录下的 `.flow-reports/`。报告记录相对于根目录的任务路径，包括索引扫描目录和清单路径。外部目录可含 `../`。日志可能包含文件名和工具输出，请谨慎分享并手动清理。

## 回归检查

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
# 使用独立的 Xvfb 和 D-Bus 会话测试 Linux 无障碍功能
cargo build --locked
bash scripts/check-accesskit.sh target/debug/flow
# 需要 b3sum、FFprobe 和支持 libx264、libopenjpeg、libsvtav1 的 FFmpeg
cargo test --locked -- --include-ignored --skip preview_all_encodes_landscape_and_portrait
# 需要 /dev/dri/renderD128 上的兼容 VAAPI 设备
cargo test --locked preview_all_encodes_landscape_and_portrait -- --ignored
```

## 许可证

[Apache 2.0](LICENSE)
