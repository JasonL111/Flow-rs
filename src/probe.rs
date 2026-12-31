use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::Value;

use crate::error::FlowError;
use crate::process::{self, Profile};
use crate::storage::Source;
use crate::utils;

// Only the local media containers supported by the app. In particular, do not
// let a playlist masquerading as an MP4 trigger reads of secondary resources.
pub const INPUT_OPTIONS: &[&str] = &[
    "-protocol_whitelist",
    "file,pipe",
    "-format_whitelist",
    "mov,matroska,webm,mpegts,avi",
];

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct Stream {
    codec_type: String,
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    sample_aspect_ratio: Option<String>,
    pub(crate) pix_fmt: String,
    channels: Option<u32>,
    channel_layout: Option<String>,
    sample_rate: Value,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    pub color_range: Option<String>,
    duration: Value,
    bit_rate: Value,
    disposition: Value,
    tags: Value,
    side_data_list: Vec<Value>,
}

// FFprobe writes the MP4 display matrix as three labelled rows. The first
// two axes use 16.16 fixed point. Translation in the last row does not
// affect orientation, but perspective and scaling cannot be reproduced by
// a simple transpose. Never infer a reflection from the angle alone.
fn parse_display_axes(text: &str) -> Option<[i32; 4]> {
    let mut lines = text.trim().lines();
    let mut matrix = [[0_i32; 3]; 3];
    for (i, row) in matrix.iter_mut().enumerate() {
        let (label, values) = lines.next()?.split_once(':')?;
        if label.trim().parse::<usize>().ok()? != i {
            return None;
        }
        let mut values = values.split_whitespace();
        for cell in row {
            *cell = values.next()?.parse().ok()?;
        }
        if values.next().is_some() {
            return None;
        }
    }
    const ONE: i32 = 1 << 30;
    let [[a, b, 0], [c, d, 0], [_, _, ONE]] = matrix else {
        return None;
    };
    let axes = [a, b, c, d];
    if lines.next().is_some() || axes.iter().any(|v| !matches!(v, 0 | 65536 | -65536)) {
        return None;
    }
    Some(axes.map(i32::signum))
}

impl Stream {
    /// Display aspect ratio before rotation. FFprobe reports pixel shape as
    /// width:height and may omit it or use 0:1 when it is unknown.
    pub(crate) fn display_aspect_ratio(&self) -> (u64, u64) {
        let (num, den) = self
            .sample_aspect_ratio
            .as_deref()
            .and_then(|sar| sar.split_once(':'))
            .and_then(|(n, d)| Some((n.parse::<u32>().ok()?, d.parse::<u32>().ok()?)))
            .filter(|&(n, d)| n > 0 && d > 0)
            .unwrap_or((1, 1));
        // Both factors fit in u32, so the cross products fit in u64.
        (
            u64::from(self.width) * u64::from(num),
            u64::from(self.height) * u64::from(den),
        )
    }

    /// Preview applies a hardware transform explicitly. Compression still
    /// uses FFmpeg autorotation and its existing output checks.
    pub(crate) fn display_axes(&self) -> Result<[i32; 4], FlowError> {
        let mut matrices = self
            .side_data_list
            .iter()
            .filter(|data| data["side_data_type"] == "Display Matrix");
        if let Some(data) = matrices.next() {
            return data["displaymatrix"]
                .as_str()
                .and_then(parse_display_axes)
                .filter(|_| matrices.next().is_none())
                .ok_or_else(|| {
                    FlowError::Other("unsupported or incomplete preview display matrix".into())
                });
        }
        // Older files may contain just a rotate tag.
        Ok(match self.rotation()? {
            90 => [0, -1, 1, 0],
            180 => [-1, 0, 0, -1],
            270 => [0, 1, -1, 0],
            _ => [1, 0, 0, 1],
        })
    }

    /// FFprobe reports counter-clockwise degrees, including negative angles.
    /// Prefer the display matrix over legacy rotate tags when both exist.
    pub(crate) fn rotation(&self) -> Result<u16, FlowError> {
        let rotation = self
            .side_data_list
            .iter()
            .find(|data| data["side_data_type"] == "Display Matrix")
            .and_then(|data| data.get("rotation"))
            .or_else(|| self.tags.get("rotate"));
        let Some(value) = rotation else { return Ok(0) };
        let degrees = value
            .as_f64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|n| n.is_finite() && n.rem_euclid(90.0) == 0.0)
            .ok_or_else(|| FlowError::Other(format!("unsupported display rotation: {value}")))?;
        Ok(degrees.rem_euclid(360.0) as u16)
    }

    /// Both AV1 backends target 4:2:0 at either 8 or 10 bits per component.
    /// FFmpeg names packed formats by layout or total bits per pixel.
    pub(crate) fn av1_uses_10bit(&self) -> bool {
        let pix = self.pix_fmt.to_ascii_lowercase();
        let name = pix
            .strip_suffix("le")
            .or_else(|| pix.strip_suffix("be"))
            .unwrap_or(&pix);
        match name {
            "p010" | "p210" | "p410" | "nv20" | "y210" | "x2rgb10" | "x2bgr10" | "xv30"
            | "p012" | "p212" | "p412" | "y212" | "xv36" | "xyz12" | "p016" | "p216" | "p416"
            | "rgb48" | "bgr48" | "rgba64" | "bgra64" | "ayuv64" | "ya16" | "rgbaf16" => true,
            _ => ["10", "12", "14", "16"].iter().any(|depth| {
                matches!(
                    name.strip_suffix(depth),
                    Some(
                        "yuv420p"
                            | "yuv422p"
                            | "yuv440p"
                            | "yuv444p"
                            | "yuva420p"
                            | "yuva422p"
                            | "yuva444p"
                            | "gbrp"
                            | "gbrap"
                            | "gray"
                    )
                )
            }),
        }
    }

    fn duration_matches(&self, other: &Self) -> bool {
        match duration(&self.duration) {
            Some(src) => {
                duration(&other.duration).is_some_and(|dst| utils::verify_duration(src, dst))
            }
            None => true, // format duration is always required
        }
    }

    fn preserves_video_metadata(&self, other: &Self) -> bool {
        let color_matches = |src: &Option<String>, dst: &Option<String>| {
            matches!(
                src.as_deref(),
                None | Some("" | "unknown" | "unspecified" | "reserved")
            ) || src == dst
        };
        color_matches(&self.color_primaries, &other.color_primaries)
            && color_matches(&self.color_transfer, &other.color_transfer)
            && color_matches(&self.color_space, &other.color_space)
            && color_matches(&self.color_range, &other.color_range)
    }

    fn copied_track_matches(&self, other: &Self) -> bool {
        !self.codec_name.is_empty()
            && self.codec_type == other.codec_type
            && self.codec_name == other.codec_name
            && self.duration_matches(other)
            && (self.codec_type != "audio"
                || (self.channels == other.channels
                    && self.sample_rate == other.sample_rate
                    && self.channel_layout == other.channel_layout))
            && self.tags == other.tags
    }
}

#[derive(Debug, Deserialize)]
struct Probe {
    format: Value,
    streams: Vec<Stream>,
    #[serde(default)]
    chapters: Vec<Value>,
}

#[derive(Debug)]
pub struct VideoInfo {
    pub duration: f64,
    pub bit_rate: Option<u64>,
    pub video: Stream,
    audio: Vec<Stream>,
    subtitles: Vec<Stream>,
    extra: Vec<Stream>,
    chapters: Vec<Value>,
}

fn duration(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
}

fn bit_rate(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn parse_video_info(bytes: &[u8]) -> Result<VideoInfo, FlowError> {
    let data: Probe = serde_json::from_slice(bytes)
        .map_err(|e| FlowError::Other(format!("invalid ffprobe JSON: {e}")))?;
    let duration = duration(&data.format["duration"])
        .ok_or_else(|| FlowError::Other("missing or invalid media duration".into()))?;
    let mut video = None;
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    let mut extra = Vec::new();
    for stream in data.streams {
        match stream.codec_type.as_str() {
            "video" if video.is_none() => video = Some(stream),
            "audio" => audio.push(stream),
            "subtitle" => subtitles.push(stream),
            _ => extra.push(stream),
        }
    }
    let video = video
        .filter(|v| {
            !v.codec_name.is_empty()
                && v.width > 0
                && v.height > 0
                && v.disposition["attached_pic"].as_i64().unwrap_or(0) == 0
        })
        .ok_or_else(|| FlowError::Other("missing or unsupported primary video track".into()))?;
    let bit_rate = bit_rate(&video.bit_rate).or_else(|| bit_rate(&data.format["bit_rate"]));
    Ok(VideoInfo {
        duration,
        bit_rate,
        video,
        audio,
        subtitles,
        extra,
        chapters: data.chapters,
    })
}

#[derive(Clone, Copy)]
pub enum OutputKind {
    Compress,
    Preview(u32, u32),
    Remux,
}

impl VideoInfo {
    /// Only the primary video, audio, and subtitle streams are mapped into
    /// AV1 outputs. Never discard a source containing anything else.
    pub fn requires_original(&self) -> bool {
        !self.extra.is_empty()
    }

    /// Reuse only needs metadata. Never infer content equality or permission
    /// to replace a file from this check.
    pub(crate) fn verify_existing(
        &self,
        source: &Source,
        path: &Path,
        kind: OutputKind,
        cancel: &AtomicBool,
    ) -> Result<(), FlowError> {
        let check = || {
            let existing = Source::open(path)?;
            let dst = ffprobe_video_info(&existing.child_path(), cancel)?;
            existing.check()?;
            source.check()?;
            self.compare_existing(&dst, kind)
        };
        check().map_err(|err| match err {
            FlowError::Cancelled => err,
            FlowError::Other(reason) => FlowError::Other(format!(
                "existing output conflict: {} ({reason})",
                path.display()
            )),
        })
    }

    fn compare_existing(&self, dst: &Self, kind: OutputKind) -> Result<(), FlowError> {
        self.verify_output(dst, kind)?;
        // High-depth AV1 and original-format copies are checked by verify_output.
        let pix = dst.video.pix_fmt.as_str();
        match kind {
            OutputKind::Compress if !self.video.av1_uses_10bit() && pix != "yuv420p" => {
                return Err(FlowError::Other(format!(
                    "expected 8-bit 4:2:0 AV1, got {pix}"
                )));
            }
            OutputKind::Preview(..) if !matches!(pix, "yuv420p10le" | "yuv420p10be") => {
                return Err(FlowError::Other(format!(
                    "expected 10-bit 4:2:0 HEVC, got {pix}"
                )));
            }
            _ => {}
        }
        // Average rates can drift after a stream copy. Compare each available
        // pair within 1% of the source, never substitute the container rate.
        for (i, (src, out)) in self.audio.iter().zip(&dst.audio).enumerate() {
            if let (Some(a), Some(b)) = (bit_rate(&src.bit_rate), bit_rate(&out.bit_rate)) {
                if a.abs_diff(b) > a / 100 {
                    return Err(FlowError::Other(format!(
                        "audio track {} bitrate mismatch: {a} vs {b} bps",
                        i + 1
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn verify_output(&self, dst: &Self, kind: OutputKind) -> Result<(), FlowError> {
        if !utils::verify_duration(self.duration, dst.duration) {
            return Err(FlowError::Other(format!(
                "container duration mismatch: source {:.3}s, output {:.3}s",
                self.duration, dst.duration
            )));
        }
        if !self.video.duration_matches(&dst.video) {
            return Err(FlowError::Other(format!(
                "primary video duration mismatch: source {}, output {}",
                self.video.duration, dst.video.duration
            )));
        }

        let same_tracks = |a: &[Stream], b: &[Stream]| {
            a.len() == b.len() && a.iter().zip(b).all(|(s, d)| s.copied_track_matches(d))
        };
        // FFmpeg autorotates decoded frames during compression. A Fast
        // Start remux must instead preserve both the coded size and angle.
        let (codec, width, height, rotation) = match kind {
            OutputKind::Compress => match self.video.rotation()? {
                90 | 270 => ("av1", self.video.height, self.video.width, 0),
                _ => ("av1", self.video.width, self.video.height, 0),
            },
            OutputKind::Preview(w, h) => ("hevc", w, h, 0),
            OutputKind::Remux => (
                self.video.codec_name.as_str(),
                self.video.width,
                self.video.height,
                self.video.rotation()?,
            ),
        };
        // Check the actual decoded output format, not the encoder input
        // surface (e.g. P010) or the depth we would choose for a new encode.
        match kind {
            OutputKind::Compress
                if self.video.av1_uses_10bit()
                    && !matches!(dst.video.pix_fmt.as_str(), "yuv420p10le" | "yuv420p10be") =>
            {
                return Err(FlowError::Other(format!(
                    "expected 10-bit 4:2:0 AV1 for {}, got {}",
                    self.video.pix_fmt, dst.video.pix_fmt
                )));
            }
            OutputKind::Remux if self.video.pix_fmt != dst.video.pix_fmt => {
                return Err(FlowError::Other("remux changed pixel format".into()));
            }
            _ => {}
        }
        let size = (dst.video.width, dst.video.height);
        if dst.video.codec_name != codec {
            return Err(FlowError::Other(format!(
                "video codec mismatch: expected {codec}, got {}",
                dst.video.codec_name
            )));
        }
        if dst.video.rotation()? != rotation
            // A vertical mirror can have a reported rotation of zero.
            || (matches!(kind, OutputKind::Preview(..)) && dst.video.display_axes()? != [1, 0, 0, 1])
            || size != (width, height)
        {
            return Err(FlowError::Other(
                "video dimensions or rotation mismatch".into(),
            ));
        }
        if !matches!(kind, OutputKind::Preview(..)) {
            if !self.video.preserves_video_metadata(&dst.video) {
                return Err(FlowError::Other("video color metadata mismatch".into()));
            }
            if !same_tracks(&self.subtitles, &dst.subtitles) {
                return Err(FlowError::Other("subtitle tracks mismatch".into()));
            }
        }
        if !same_tracks(&self.audio, &dst.audio) {
            return Err(FlowError::Other("audio tracks mismatch".into()));
        }
        if matches!(kind, OutputKind::Remux) && !same_tracks(&self.extra, &dst.extra) {
            return Err(FlowError::Other("extra tracks mismatch".into()));
        }
        if self.chapters != dst.chapters {
            return Err(FlowError::Other("chapters mismatch".into()));
        }
        Ok(())
    }
}

fn probe(file_path: &Path, cancel: &AtomicBool, args: &[&str]) -> Result<Vec<u8>, FlowError> {
    let mut cmd = Command::new(utils::ffprobe_bin());
    cmd.args(["-v", "error"])
        .args(INPUT_OPTIONS)
        .args(args)
        .arg(utils::sanitize_cli_path(file_path));
    let output = process::run(&mut cmd, cancel, Profile::Probe)?;
    if !output.status.success() {
        return Err(FlowError::Other(format!(
            "ffprobe failed for {}: {}",
            file_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

pub fn ffprobe_duration(file_path: &Path, cancel: &AtomicBool) -> Result<f64, FlowError> {
    let out = probe(
        file_path,
        cancel,
        &[
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ],
    )?;
    String::from_utf8_lossy(&out)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| FlowError::Other(format!("invalid duration for {}", file_path.display())))
}

pub fn ffprobe_video_info(file_path: &Path, cancel: &AtomicBool) -> Result<VideoInfo, FlowError> {
    let out = probe(file_path, cancel, &[
        "-show_entries",
        "format=duration,bit_rate:stream=codec_type,codec_name,width,height,sample_aspect_ratio,pix_fmt,color_space,color_range,color_transfer,color_primaries,bit_rate,duration,channels,channel_layout,sample_rate:stream_disposition=attached_pic:stream_tags=language,title,rotate:stream_side_data=side_data_type,rotation,displaymatrix:chapter=start_time,end_time:chapter_tags=title",
        "-of", "json",
    ])?;
    parse_video_info(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn clip(codec: &str, duration: Value) -> Value {
        json!({
            "format": {"duration": duration, "bit_rate": "6000000"},
            "streams": [{"codec_name":codec, "codec_type":"video",
                "width":320,"height":180,"duration":"4.000000","pix_fmt":"yuv420p"}]
        })
    }

    fn parse(input: &Value) -> Result<VideoInfo, FlowError> {
        parse_video_info(input.to_string().as_bytes())
    }

    #[test]
    fn ffprobe_string_and_numeric_durations_are_verified() {
        let src = parse(&clip("h264", json!("4.000000"))).unwrap();
        assert_eq!(src.duration, 4.0);
        let mut out = parse(&clip("av1", json!(4))).unwrap();
        src.verify_output(&out, OutputKind::Compress).unwrap();
        out.duration = 1.0;
        assert!(src.verify_output(&out, OutputKind::Compress).is_err());
        out.duration = 4.0;
        out.video.duration = json!("1.000000");
        assert!(src.verify_output(&out, OutputKind::Compress).is_err());
        for v in [
            json!(null),
            json!("N/A"),
            json!(0),
            json!(-1),
            json!("NaN"),
            json!("inf"),
        ] {
            assert!(parse(&clip("av1", v)).is_err());
        }
        let mut missing = clip("h264", json!(4));
        missing["format"]
            .as_object_mut()
            .unwrap()
            .remove("duration");
        assert!(parse(&missing).is_err());
        assert!(!utils::verify_duration(f64::NAN, 1.0));
        assert!(!utils::verify_duration(1.0, f64::INFINITY));
        assert!(!utils::verify_duration(1.0, 0.5));
        assert!(utils::verify_duration(4.0, 4.05));
        assert!(!utils::verify_duration(4.0, 4.11));
    }

    #[test]
    fn existing_outputs_keep_both_duration_tolerances() {
        for (seconds, allowed) in [(4.0, 0.1), (60.0, 1.2), (3600.0, 2.0)] {
            let mut src = parse(&clip("h264", json!(seconds))).unwrap();
            src.video.duration = json!(seconds);
            for video_only in [false, true] {
                let mut dst = parse(&clip("av1", json!(seconds))).unwrap();
                dst.video.duration = json!(seconds);
                for delta in [allowed - 0.001, allowed + 0.001] {
                    if video_only {
                        dst.video.duration = json!(seconds - delta);
                    } else {
                        dst.duration = seconds - delta;
                    }
                    assert_eq!(
                        src.compare_existing(&dst, OutputKind::Compress).is_ok(),
                        delta < allowed
                    );
                }
            }
        }
    }

    #[test]
    fn existing_outputs_compare_individual_audio_rates_only_when_available() {
        let mut input = clip("h264", json!(4));
        for rate in [json!(128000), json!("64000")] {
            input["streams"].as_array_mut().unwrap().push(json!({
                "codec_type":"audio", "codec_name":"aac", "sample_rate":"48000",
                "channels":2, "channel_layout":"stereo", "bit_rate":rate
            }));
        }
        let src = parse(&input).unwrap();
        for (kind, codec, pix) in [
            (OutputKind::Compress, "av1", "yuv420p"),
            (OutputKind::Remux, "h264", "yuv420p"),
            (OutputKind::Preview(320, 180), "hevc", "yuv420p10le"),
        ] {
            let mut dst = parse(&input).unwrap();
            dst.video.codec_name = codec.into();
            dst.video.pix_fmt = pix.into();
            for rate in [
                json!(63360),
                json!("64640"),
                json!(null),
                json!("N/A"),
                json!(0),
            ] {
                dst.audio[1].bit_rate = rate;
                src.compare_existing(&dst, kind).unwrap();
            }
            for rate in [63359, 64641] {
                dst.audio[1].bit_rate = json!(rate);
                // The reuse heuristic does not gate publication of a fresh encode.
                src.verify_output(&dst, kind).unwrap();
                let err = src.compare_existing(&dst, kind).unwrap_err().to_string();
                assert!(err.contains("audio track 2 bitrate mismatch"), "{err}");
            }
            dst.audio.pop();
            assert!(src.compare_existing(&dst, kind).is_err());
        }
    }

    #[test]
    fn existing_outputs_require_the_expected_pixel_format_without_audio() {
        let src = parse(&clip("h264", json!(4))).unwrap();
        for (kind, codec, good, bad) in [
            (OutputKind::Compress, "av1", "yuv420p", "yuv420p10le"),
            (
                OutputKind::Preview(320, 180),
                "hevc",
                "yuv420p10le",
                "yuv420p",
            ),
        ] {
            let mut dst = parse(&clip(codec, json!(4))).unwrap();
            dst.video.pix_fmt = good.into();
            src.compare_existing(&dst, kind).unwrap();
            dst.video.pix_fmt = bad.into();
            assert!(src.compare_existing(&dst, kind).is_err());
        }
    }

    #[test]
    fn compression_bakes_in_rotation_and_remux_preserves_it() {
        for angle in [0, 90, 180, -90] {
            let mut input = clip("h264", json!(4));
            input["streams"][0]["side_data_list"] = json!([
                {"side_data_type":"Display Matrix","rotation":angle}
            ]);
            let src = parse(&input).unwrap();
            src.verify_output(&src, OutputKind::Remux).unwrap();
            let mut rotated = parse(&input).unwrap();
            rotated.video.side_data_list[0]["rotation"] = json!(angle + 90);
            assert!(src.verify_output(&rotated, OutputKind::Remux).is_err());

            let mut dst = parse(&clip("av1", json!(4))).unwrap();
            if angle == 90 || angle == -90 {
                std::mem::swap(&mut dst.video.width, &mut dst.video.height);
            }
            src.verify_output(&dst, OutputKind::Compress).unwrap();
            std::mem::swap(&mut dst.video.width, &mut dst.video.height);
            assert!(src.verify_output(&dst, OutputKind::Compress).is_err());
            std::mem::swap(&mut dst.video.width, &mut dst.video.height);
            dst.video.tags = json!({"rotate":"180"});
            assert!(src.verify_output(&dst, OutputKind::Compress).is_err());
        }
    }

    #[test]
    fn copied_audio_must_preserve_channels_layout_and_rate() {
        let mut input = clip("h264", json!(4));
        input["streams"].as_array_mut().unwrap().push(json!({
            "codec_type":"audio", "codec_name":"aac", "channels":6,
            "channel_layout":"5.1", "sample_rate":"48000"
        }));
        let src = parse(&input).unwrap();
        for (kind, codec) in [
            (OutputKind::Remux, "h264"),
            (OutputKind::Compress, "av1"),
            (OutputKind::Preview(320, 180), "hevc"),
        ] {
            input["streams"][0]["codec_name"] = json!(codec);
            src.verify_output(&parse(&input).unwrap(), kind).unwrap();
            for (field, value) in [
                ("channels", json!(2)),
                ("sample_rate", json!("44100")),
                ("channel_layout", json!("5.1(side)")),
            ] {
                let mut changed = input.clone();
                changed["streams"][1][field] = value;
                assert!(src.verify_output(&parse(&changed).unwrap(), kind).is_err());
            }
        }
    }

    #[test]
    fn preview_with_residual_rotation_is_rejected() {
        let src = parse(&clip("h264", json!(4))).unwrap();
        let mut output = clip("hevc", json!(4));
        let preview = OutputKind::Preview(320, 180);
        src.verify_output(&parse(&output).unwrap(), preview)
            .unwrap();
        output["streams"][0]["side_data_list"] = json!([
            {"side_data_type":"Display Matrix","rotation":-90}
        ]);
        assert!(src
            .verify_output(&parse(&output).unwrap(), preview)
            .is_err());
        output["streams"][0]["side_data_list"] = json!([{
            "side_data_type":"Display Matrix", "rotation":0,
            "displaymatrix":"00000000: 65536 0 0\n00000001: 0 -65536 0\n00000002: 0 0 1073741824"
        }]);
        assert!(src
            .verify_output(&parse(&output).unwrap(), preview)
            .is_err());
        output["streams"][0]["side_data_list"][0]["displaymatrix"] =
            json!("00000000: 65536 0 0\n00000001: 0 65536 0\n00000002: 0 0 1073741824");
        src.verify_output(&parse(&output).unwrap(), preview)
            .unwrap();
    }

    #[test]
    fn unmapped_streams_force_retention_and_are_required_for_remux() {
        let base = clip("h264", json!("4.0"));
        let regular = parse(&base).unwrap();
        assert!(!regular.requires_original());
        for kind in ["video", "data", "attachment", "unknown"] {
            let mut input = base.clone();
            input["streams"].as_array_mut().unwrap().push(json!({
                "codec_name":"extra", "codec_type":kind
            }));
            let source = parse(&input).unwrap();
            assert!(source.requires_original());
            assert!(source.verify_output(&regular, OutputKind::Remux).is_err());
            source.verify_output(&source, OutputKind::Remux).unwrap();
        }
    }

    #[test]
    fn av1_depth_selection_and_verification_are_distinct_from_remux() {
        let mut src = parse(&clip("hevc", json!(4))).unwrap();
        let mut out = parse(&clip("av1", json!(4))).unwrap();
        let mut remux = parse(&clip("hevc", json!(4))).unwrap();
        for pix in [
            "yuv420p", "yuv422p", "nv12", "rgb565le", "rgb24", "unknown", "",
        ] {
            src.video.pix_fmt = pix.into();
            assert!(!src.video.av1_uses_10bit(), "{pix}");
            src.verify_output(&out, OutputKind::Compress).unwrap();
        }
        for pix in [
            "yuv420p10le",
            "yuv422p10be",
            "p010le",
            "yuv444p12le",
            "p212be",
            "gbrp14le",
            "gray16be",
            "yuv420p16le",
            "p016le",
            "rgb48be",
        ] {
            src.video.pix_fmt = pix.into();
            assert!(src.video.av1_uses_10bit(), "{pix}");
            for bad in ["yuv420p", "yuv420p12le", "yuv422p10le", ""] {
                out.video.pix_fmt = bad.into();
                assert!(
                    src.verify_output(&out, OutputKind::Compress).is_err(),
                    "{pix} -> {bad}"
                );
            }
            out.video.pix_fmt = "yuv420p10le".into();
            src.verify_output(&out, OutputKind::Compress).unwrap();
            remux.video.pix_fmt = pix.into();
            src.verify_output(&remux, OutputKind::Remux).unwrap();
            remux.video.pix_fmt = "yuv420p".into();
            assert!(src.verify_output(&remux, OutputKind::Remux).is_err());
        }
    }

    #[test]
    fn static_color_metadata_and_ten_bit_depth_are_required_for_compression() {
        let mut input = clip("h264", json!("4.0"));
        input["streams"][0]["color_primaries"] = json!("bt2020");
        input["streams"][0]["pix_fmt"] = json!("yuv420p10le");
        let src = parse(&input).unwrap();
        let mut out = parse(&clip("av1", json!(4))).unwrap();
        assert!(src.verify_output(&out, OutputKind::Compress).is_err());
        out.video.pix_fmt = "yuv420p10le".into();
        assert!(src.verify_output(&out, OutputKind::Compress).is_err());
        out.video.color_primaries = Some("bt2020".into());
        src.verify_output(&out, OutputKind::Compress).unwrap();
    }

    #[test]
    fn missing_audio_subtitles_or_chapters_prevent_commit() {
        let dst = parse(&clip("av1", json!("4.0"))).unwrap();
        for kind in ["audio", "subtitle"] {
            let mut input = clip("h264", json!(4.0));
            input["streams"].as_array_mut().unwrap().push(json!({
                "codec_name":"copied", "codec_type":kind
            }));
            assert!(parse(&input)
                .unwrap()
                .verify_output(&dst, OutputKind::Compress)
                .is_err());
        }
        let mut input = clip("h264", json!(4.0));
        input["chapters"] = json!([{"start_time":"0", "end_time":"4.000000"}]);
        assert!(parse(&input)
            .unwrap()
            .verify_output(&dst, OutputKind::Compress)
            .is_err());
    }
}
