use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum UiMessage {
    Progress {
        current: u32,
        total: u32,
        detail: String,
    },
    FileProgress {
        file_idx: u32,
        file_total: u32,
        ts_us: u64,
        total_us: u64,
        filename: String,
    },
    Log(String),
    Done {
        summary: String,
    },
    Error(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppAction {
    Sort,
    Filter,
    Compress,
    Index,
    FullPipeline,
}

#[derive(Debug, Clone)]
pub struct ActionRequest {
    pub action: AppAction,
    pub root: PathBuf,
    pub device: String,
    pub vaapi_target_bitrate: f64,
    pub vaapi_max_bitrate: f64,
    pub dry_run: bool,
    pub compress_source: Option<PathBuf>,
    pub compress_output: Option<PathBuf>,
    pub keep_original: bool,
    pub codec_mode: CodecMode,
    pub encoder: EncoderType,
    pub svt_preset: u32,
    pub svt_crf: u32,
    pub svt_threads: Option<u32>,
    pub svt_lp: Option<u32>,
    pub index_scan_root: Option<PathBuf>,
    pub index_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CodecMode {
    NonAv1,
    HevcOnly,
}

impl CodecMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CodecMode::NonAv1 => "non_av1",
            CodecMode::HevcOnly => "hevc_only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EncoderType {
    Vaapi,
    SvtAv1,
}

impl EncoderType {
    pub fn as_str(&self) -> &'static str {
        match self {
            EncoderType::Vaapi => "vaapi",
            EncoderType::SvtAv1 => "svt_av1",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProgressState {
    pub current: u32,
    pub total: u32,
    pub detail: String,
    pub file_current: u32,
    pub file_total: u32,
}

