use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideoInfo {
    pub probed_ok: bool,
    pub duration: Option<f64>,
    pub video_codec: Option<String>,
    #[serde(default)]
    pub width: Option<i64>,
    #[serde(default)]
    pub height: Option<i64>,
    pub pix_fmt: Option<String>,
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    pub color_range: Option<String>,
    #[serde(default)]
    pub stream_count: usize,
    #[serde(default)]
    pub has_data_streams: bool,
}

use crate::utils;

pub fn ffprobe_duration(file_path: &Path) -> Option<f64> {
    let safe_path = utils::sanitize_cli_path(file_path);
    let output = Command::new(utils::ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(safe_path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.trim().parse::<f64>().ok()
}

pub fn ffprobe_video_codec(file_path: &Path) -> Option<String> {
    let safe_path = utils::sanitize_cli_path(file_path);
    let output = Command::new(utils::ffprobe_bin())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(safe_path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let codec = String::from_utf8_lossy(&output.stdout)
        .trim()
        .to_lowercase();
    if codec.is_empty() {
        None
    } else {
        Some(codec)
    }
}

/// Verify that a file is a parseable media container by running
/// `ffprobe -v error` against it. Returns true iff ffprobe exits 0.
pub fn ffprobe_container_ok(file_path: &Path) -> bool {
    let safe_path = utils::sanitize_cli_path(file_path);
    Command::new(utils::ffprobe_bin())
        .args(["-v", "error"])
        .arg(safe_path)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Read the source bitrate in bits/s: video stream bit_rate first,
/// falling back to the container format bit_rate when the stream does
/// not report one.
pub fn ffprobe_bit_rate(file_path: &Path) -> Option<u64> {
    fn parse_bit_rate(output: std::process::Output) -> Option<u64> {
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if s.is_empty() || s == "N/A" {
            return None;
        }
        s.parse::<u64>().ok()
    }

    let safe_path = utils::sanitize_cli_path(file_path);
    let stream_out = Command::new(utils::ffprobe_bin())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=bit_rate",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&safe_path)
        .output()
        .ok()?;
    if let Some(b) = parse_bit_rate(stream_out) {
        return Some(b);
    }

    let fmt_out = Command::new(utils::ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=bit_rate",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&safe_path)
        .output()
        .ok()?;
    parse_bit_rate(fmt_out)
}

impl VideoInfo {
    pub fn is_10bit(&self) -> bool {
        let pix = self.pix_fmt.as_deref().unwrap_or("").to_lowercase();
        pix.ends_with("10le")
            || pix.ends_with("10be")
            || pix.ends_with("p10")
            || pix.contains("10le")
    }
}

pub fn ffprobe_video_info(file_path: &Path) -> VideoInfo {
    let safe_path = utils::sanitize_cli_path(file_path);
    let output = match Command::new(utils::ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(safe_path)
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return VideoInfo::default(),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let data: serde_json::Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(_) => return VideoInfo::default(),
    };

    let mut info = VideoInfo {
        probed_ok: true,
        ..Default::default()
    };

    if let Some(fmt) = data.get("format") {
        if let Some(dur) = fmt.get("duration").and_then(|v| v.as_f64()) {
            info.duration = Some(dur);
        }
    }

    if let Some(streams) = data.get("streams").and_then(|v| v.as_array()) {
        info.stream_count = streams.len();
        info.has_data_streams = streams
            .iter()
            .any(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("data"));

        for stream in streams {
            if stream.get("codec_type").and_then(|v| v.as_str()) == Some("video")
                && info.video_codec.is_none()
            {
                info.video_codec = stream
                    .get("codec_name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_lowercase());
                info.width = stream.get("width").and_then(|v| v.as_i64());
                info.height = stream.get("height").and_then(|v| v.as_i64());
                info.pix_fmt = stream
                    .get("pix_fmt")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                info.color_primaries =
                    sanitize_color(stream.get("color_primaries").and_then(|v| v.as_str()));
                info.color_transfer =
                    sanitize_color(stream.get("color_transfer").and_then(|v| v.as_str()));
                info.color_space =
                    sanitize_color(stream.get("color_space").and_then(|v| v.as_str()));
                info.color_range =
                    sanitize_color(stream.get("color_range").and_then(|v| v.as_str()));
            }
        }
    }

    info
}

fn sanitize_color(value: Option<&str>) -> Option<String> {
    let val = value.unwrap_or("");
    if val.is_empty() {
        return None;
    }
    let lowered = val.to_lowercase();
    if lowered == "unknown" || lowered == "unspecified" || lowered == "reserved" {
        return None;
    }
    Some(val.to_string())
}
