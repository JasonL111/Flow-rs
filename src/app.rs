use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use crate::{error::FlowError, storage};

use crate::messages::{ActionRequest, AppAction, CodecMode, EncoderType, ProgressState, UiMessage};
use crate::pipeline;
use crate::utils;
use crate::utils::DEFAULT_SIZE_KEEP_RATIO;

#[derive(Clone, Copy, PartialEq)]
enum LogLevel {
    Info,
    Warn,
    Error,
}

/// Keep independent choices for Index and Full Pipeline. A blank scan field
/// explicitly means the root, so it cannot double as "not initialized yet".
#[derive(Default)]
struct IndexDialog {
    scan: String,
    file: String,
    suggested_scan: Option<String>,
}

impl IndexDialog {
    fn default_file(scan: &str) -> String {
        std::path::Path::new(scan)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|base| format!("{}/{base}.b3", scan.trim_end_matches('/')))
            .unwrap_or_default()
    }

    fn open(&mut self, output: &str) {
        if self
            .suggested_scan
            .as_ref()
            .is_some_and(|old| self.scan != *old)
        {
            // A user-selected scan directory is independent of the encoder.
            return;
        }
        if self.suggested_scan.is_none() || self.file == Self::default_file(&self.scan) {
            self.file = Self::default_file(output);
        }
        self.scan = output.to_owned();
        self.suggested_scan = Some(self.scan.clone());
    }

    fn edit(&mut self, ui: &mut egui::Ui) {
        ui.label("Scan directory (leave empty for root):");
        let previous = self.scan.clone();
        if ui.text_edit_singleline(&mut self.scan).changed()
            && (self.file.is_empty() || self.file == Self::default_file(&previous))
        {
            self.file = Self::default_file(&self.scan);
        }
        ui.label("Index file path (auto-created if missing):");
        ui.text_edit_singleline(&mut self.file);
    }
}

pub struct FlowApp {
    // Config
    root: String,
    device: String,
    vaapi_target_bitrate: f64,
    vaapi_max_bitrate: f64,
    dry_run: bool,
    save_report: bool,
    codec_mode: CodecMode,
    keep_original: bool,
    encoder: EncoderType,
    svt_preset: u32,
    svt_crf: u32,
    cpu_limit: String,
    mp4_faststart: bool,
    size_keep_ratio: f64,
    compress_source: String,
    compress_output: String,
    preview_source: String,
    preview_output: String,
    standalone_index: IndexDialog,
    pipeline_index: IndexDialog,
    // The on-disk b3 format has no scan root. Remember successful jobs for
    // this session, even if the user switches actions or changes the root.
    index_bindings: HashMap<PathBuf, PathBuf>,
    running_index: Option<(PathBuf, PathBuf)>,

    // UI state
    running: bool,
    progress: ProgressState,
    logs: Vec<(String, LogLevel)>,
    selected_action: AppAction,
    show_compress_dialog: bool,
    show_preview_dialog: bool,
    show_index_dialog: bool,

    // Worker
    cancel_flag: Arc<AtomicBool>,
    ui_rx: Option<Receiver<UiMessage>>,
    worker: Option<std::thread::JoinHandle<()>>,
    paths_root: String,
    pending: Option<ActionRequest>,
}

impl Default for FlowApp {
    fn default() -> Self {
        let device = if std::path::Path::new("/dev/dri/renderD128").exists() {
            "/dev/dri/renderD128".to_string()
        } else {
            let mut found = String::new();
            if let Ok(entries) = std::fs::read_dir("/dev/dri") {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with("renderD") {
                        found = format!("/dev/dri/{}", name_str);
                        break;
                    }
                }
            }
            found
        };

        Self {
            root: String::new(),
            device,
            vaapi_target_bitrate: 36.0,
            vaapi_max_bitrate: 46.0,
            dry_run: true,
            save_report: false,
            codec_mode: CodecMode::NonAv1,
            keep_original: true,
            encoder: EncoderType::Vaapi,
            svt_preset: 8,
            svt_crf: 30,
            cpu_limit: String::new(),
            mp4_faststart: false,
            size_keep_ratio: DEFAULT_SIZE_KEEP_RATIO,
            compress_source: String::new(),
            compress_output: String::new(),
            preview_source: String::new(),
            preview_output: String::new(),
            standalone_index: IndexDialog::default(),
            pipeline_index: IndexDialog::default(),
            index_bindings: HashMap::new(),
            running_index: None,

            running: false,
            progress: ProgressState::default(),
            logs: Vec::new(),
            selected_action: AppAction::Sort,
            show_compress_dialog: false,
            show_preview_dialog: false,
            show_index_dialog: false,

            cancel_flag: Arc::new(AtomicBool::new(false)),
            ui_rx: None,
            worker: None,
            paths_root: String::new(),
            pending: None,
        }
    }
}

impl FlowApp {
    fn log(&mut self, msg: String, level: LogLevel) {
        self.logs.push((msg, level));
        if self.logs.len() > 500 {
            self.logs.drain(0..50);
        }
    }

    fn classify_level(msg: &str) -> LogLevel {
        let lower = msg.to_lowercase();
        if (lower.contains("failed") && !lower.contains("failed=0")) || lower.contains("error") {
            LogLevel::Error
        } else if (lower.contains("skip") && !lower.contains("skipped=0"))
            || lower.contains("already")
            || lower.contains("output not smaller")
            || lower.contains("quarantined")
            || lower.contains("warning")
        {
            LogLevel::Warn
        } else {
            LogLevel::Info
        }
    }

    fn finish_worker(&mut self) {
        self.running_index = None;
        self.running = false;
        self.progress = ProgressState::default();
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                self.log(
                    "worker stopped unexpectedly; verify partial results".into(),
                    LogLevel::Error,
                );
            }
        }
    }

    fn dialog_open(&self) -> bool {
        self.pending.is_some()
            || self.show_index_dialog
            || self.show_compress_dialog
            || self.show_preview_dialog
    }

    fn process_messages(&mut self) {
        let rx = match self.ui_rx.take() {
            Some(rx) => rx,
            None => return,
        };

        let mut drain = true;
        while drain {
            match rx.try_recv() {
                Ok(msg) => match msg {
                    UiMessage::Progress {
                        current,
                        total,
                        detail,
                    } => {
                        self.progress = ProgressState {
                            current,
                            total,
                            detail,
                            ..ProgressState::default()
                        };
                    }
                    UiMessage::FileProgress {
                        file_idx,
                        file_total,
                        ts_us,
                        total_us,
                        filename,
                    } => {
                        // File indices are one-based. The active file still
                        // needs verification and publication, even at 100%.
                        self.progress.current = file_idx.saturating_sub(1);
                        self.progress.total = file_total;
                        self.progress.file_current = file_idx;
                        self.progress.file_total = file_total;
                        self.progress.file_ts_us = ts_us;
                        self.progress.file_total_us = total_us;
                        self.progress.detail = filename;
                    }
                    UiMessage::Log(line) => {
                        let level = Self::classify_level(&line);
                        self.log(line, level);
                    }
                    UiMessage::Done => {
                        if let Some((file, scan)) = self.running_index.take() {
                            self.index_bindings.insert(file, scan);
                        }
                        self.finish_worker();
                    }
                    UiMessage::Error(e) => {
                        self.log(format!("error: {}", e), LogLevel::Error);
                        self.finish_worker();
                    }
                    UiMessage::Cancelled => {
                        self.log("cancelled".to_string(), LogLevel::Warn);
                        self.finish_worker();
                    }
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => drain = false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.running {
                        self.log(
                            "worker disconnected before reporting completion".into(),
                            LogLevel::Error,
                        );
                        self.finish_worker();
                    }
                    drain = false;
                }
            }
        }

        // Put receiver back if we're still running
        if self.running {
            self.ui_rx = Some(rx);
        }
    }

    fn prepare(&self) -> Result<ActionRequest, FlowError> {
        let action = self.selected_action;
        let root = utils::resolve_path(&self.root)?;
        storage::validate_dir(&root)?;
        let compress = matches!(action, AppAction::Compress | AppAction::FullPipeline);
        let preview = action == AppAction::Preview;
        let index = matches!(action, AppAction::Index | AppAction::FullPipeline);
        if !self.dry_run && (preview || (compress && self.encoder == EncoderType::Vaapi)) {
            utils::validate_device(&self.device)?;
            use std::os::unix::fs::FileTypeExt;
            if !std::fs::symlink_metadata(&self.device)
                .is_ok_and(|m| m.file_type().is_char_device())
            {
                return Err(FlowError::Other(
                    "select an available VAAPI render device".into(),
                ));
            }
        }
        let cpu_limit =
            if compress && self.encoder == EncoderType::SvtAv1 && !self.cpu_limit.trim().is_empty()
            {
                let max = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
                Some(
                    self.cpu_limit
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|n| (1..=max).contains(n))
                        .ok_or_else(|| {
                            FlowError::Other(format!("CPU limit must be between 1 and {max}"))
                        })?,
                )
            } else {
                None
            };
        let path =
            |active: bool, value: &str, default: PathBuf| -> Result<Option<PathBuf>, FlowError> {
                if !active {
                    return Ok(None);
                }
                let p = if value.is_empty() {
                    default
                } else {
                    utils::resolve_path(value)?
                };
                storage::validate_output(&p)?;
                Ok(Some(p))
            };
        let mp4 = root.join(utils::sorted_dirs::MP4);
        let compress_source = path(compress, &self.compress_source, mp4.clone())?;
        let compress_output = path(
            compress,
            &self.compress_output,
            compress_source.clone().unwrap_or_default(),
        )?;
        let preview_source = path(preview, &self.preview_source, mp4)?;
        let preview_output = path(
            preview,
            &self.preview_output,
            preview_source
                .as_ref()
                .map(|src| {
                    let mut out = src.as_os_str().to_owned();
                    out.push("_tiny");
                    PathBuf::from(out)
                })
                .unwrap_or_default(),
        )?;
        let settings = if action == AppAction::FullPipeline {
            &self.pipeline_index
        } else {
            &self.standalone_index
        };
        let index_scan_root = path(index, &settings.scan, root.clone())?;
        let index_path = if let Some(scan) = &index_scan_root {
            let path = if settings.file.is_empty() {
                let base = scan
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| FlowError::Other("choose an explicit index file".into()))?;
                scan.join(format!("{base}.b3"))
            } else {
                utils::resolve_path(&settings.file)?
            };
            storage::validate_output(
                path.parent()
                    .ok_or_else(|| FlowError::Other("invalid index path".into()))?,
            )?;
            if let Some(previous) = self.index_bindings.get(&path) {
                if previous != scan && utils::occupied(&path)? {
                    return Err(FlowError::Other(format!(
                        "Index {} was used for {} in this session. Choose a different .b3 file for {}.",
                        path.display(), previous.display(), scan.display()
                    )));
                }
            }
            Some(path)
        } else {
            None
        };
        Ok(ActionRequest {
            action,
            root,
            device: self.device.clone(),
            vaapi_target_bitrate: self.vaapi_target_bitrate,
            vaapi_max_bitrate: self.vaapi_max_bitrate,
            dry_run: self.dry_run,
            save_report: self.save_report && !self.dry_run,
            compress_source,
            compress_output,
            preview_source,
            preview_output,
            keep_original: self.keep_original,
            codec_mode: self.codec_mode,
            encoder: self.encoder,
            svt_preset: self.svt_preset,
            svt_crf: self.svt_crf,
            cpu_limit,
            mp4_faststart: self.mp4_faststart,
            size_keep_ratio: self.size_keep_ratio,
            index_scan_root,
            index_path,
        })
    }

    fn start_action(&mut self) {
        if self.running {
            return;
        }
        match self.prepare() {
            Err(e) => self.log(e.to_string(), LogLevel::Error),
            Ok(req) if req.dry_run => self.launch(req),
            Ok(req) => self.pending = Some(req),
        }
    }

    fn launch(&mut self, req: ActionRequest) {
        self.running_index = req.index_path.clone().zip(req.index_scan_root.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel_flag.clone();
        self.ui_rx = Some(rx);
        self.progress = ProgressState::default();
        self.running = true;
        self.worker = Some(std::thread::spawn(move || {
            let dry = req.dry_run;
            let result = Self::execute(req, &tx, &cancel);
            let status = match result {
                Ok(summary) => {
                    let prefix = if dry { "Dry Run · " } else { "" };
                    let _ = tx.send(UiMessage::Log(format!("=== {prefix}{summary} ===")));
                    UiMessage::Done
                }
                Err(FlowError::Cancelled) => UiMessage::Cancelled,
                Err(e) => UiMessage::Error(e.to_string()),
            };
            let _ = tx.send(status);
        }));
    }

    fn execute(
        req: ActionRequest,
        tx: &std::sync::mpsc::Sender<UiMessage>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, FlowError> {
        let mut dirs = vec![req.root.as_path()];
        dirs.extend(
            [
                req.compress_source.as_deref(),
                req.compress_output.as_deref(),
                req.preview_source.as_deref(),
                req.preview_output.as_deref(),
                req.index_scan_root.as_deref(),
                req.index_path.as_deref().and_then(|p| p.parent()),
            ]
            .into_iter()
            .flatten(),
        );
        let _locks = storage::lock_job(&dirs, req.dry_run)?;
        storage::validate_dir(&req.root)?;
        crate::process::check_cancel(cancel)?;
        crate::report::record(req, tx, |req, relay| Self::dispatch(req, relay, cancel))
    }

    fn dispatch(
        req: ActionRequest,
        tx: &std::sync::mpsc::Sender<UiMessage>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<String, FlowError> {
        match req.action {
            AppAction::Sort => {
                let _ = tx.send(UiMessage::Log("--- sort ---".into()));
                pipeline::sort_by_extension(&req.root, req.dry_run, tx, cancel)
                    .map(|n| format!("sorted {} files", n))
            }
            AppAction::Filter => {
                let _ = tx.send(UiMessage::Log("--- filter ---".into()));
                pipeline::filter_low_quality_videos(&req.root, req.dry_run, 3.0, tx, cancel)
                    .map(|n| format!("quarantined {} files", n))
            }
            AppAction::Compress => {
                let _ = tx.send(UiMessage::Log("--- compress ---".into()));
                let src = req
                    .compress_source
                    .as_deref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| req.root.join("MP4"));
                let out = req
                    .compress_output
                    .as_deref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| src.clone());
                let enc_cfg = crate::compress::EncoderConfig::from_request(&req);
                pipeline::compress_all_mp4(
                    &src,
                    &out,
                    &enc_cfg,
                    req.dry_run,
                    req.keep_original,
                    req.codec_mode.as_str(),
                    tx,
                    cancel,
                )
                .map(|n| format!("processed {} files", n))
            }
            AppAction::Preview => {
                let _ = tx.send(UiMessage::Log("--- preview ---".into()));
                let src = req
                    .preview_source
                    .as_deref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| req.root.join("MP4"));
                let out = req
                    .preview_output
                    .as_deref()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| {
                        std::path::PathBuf::from(format!(
                            "{}_tiny",
                            src.to_string_lossy().trim_end_matches('/')
                        ))
                    });
                crate::preview::preview_all(&src, &out, &req.device, req.dry_run, tx, cancel)
                    .map(|n| format!("generated {} previews", n))
            }
            AppAction::Index => {
                let _ = tx.send(UiMessage::Log("--- index ---".into()));
                crate::index::sync_blake3_index(
                    &req.root,
                    req.dry_run,
                    req.index_path,
                    req.index_scan_root,
                    tx,
                    cancel,
                )
                .map(|n| format!("indexed {} entries", n))
            }
            AppAction::FullPipeline => {
                let _ = tx.send(UiMessage::Log("--- full pipeline ---".into()));
                let enc_cfg = crate::compress::EncoderConfig::from_request(&req);
                pipeline::full_pipeline(
                    &req.root,
                    &enc_cfg,
                    req.dry_run,
                    req.keep_original,
                    req.codec_mode.as_str(),
                    req.compress_source.as_deref(),
                    req.compress_output.as_deref(),
                    req.index_scan_root.as_deref(),
                    req.index_path,
                    tx,
                    cancel,
                )
                .map(|_| "pipeline complete".to_string())
            }
        }
    }

    fn show_plan(ui: &mut egui::Ui, req: &ActionRequest) {
        ui.heading(format!("{:?} · Live", req.action));
        ui.label(format!("Root: {}", req.root.display()));
        for (label, path) in [
            ("Compression input", &req.compress_source),
            ("Compression output", &req.compress_output),
            ("Preview input", &req.preview_source),
            ("Preview output", &req.preview_output),
            ("Index scan", &req.index_scan_root),
            ("Index file", &req.index_path),
        ] {
            if let Some(path) = path {
                let text = format!("{label}: {}", path.display());
                if path.starts_with(&req.root) {
                    ui.label(text);
                } else {
                    ui.colored_label(egui::Color32::ORANGE, format!("{text} (outside root)"));
                }
            }
        }
        if matches!(
            req.action,
            AppAction::Sort | AppAction::FullPipeline | AppAction::Filter
        ) {
            ui.label("Files will be moved. Name collisions keep both files.");
        }
        if req.compress_source.is_some() && !req.keep_original {
            ui.label("Superseded originals go to .flow-recovery. Verify outputs before clearing it to reclaim disk space.");
        }
        if req.index_path.is_some() {
            ui.label("Existing hashes stay unchanged. Use b3sum -c separately to detect changes.");
        }
        if req.save_report {
            ui.label("Logs in .flow-reports include paths relative to Root and may contain file names. Delete them after review.");
        }
    }

    fn confirm_live(&mut self, ctx: &egui::Context) {
        let Some(req) = &self.pending else { return };
        let mut start = false;
        let mut dismiss = false;
        egui::Window::new("Confirm file operations")
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(ui.ctx().content_rect().height() * 0.7)
                    .show(ui, |ui| Self::show_plan(ui, req));
                ui.horizontal(|ui| {
                    dismiss = ui.button("Cancel").clicked();
                    start = ui.button("Confirm and run").clicked();
                });
            });
        if dismiss {
            self.pending = None;
        } else if start {
            if let Some(req) = self.pending.take() {
                self.launch(req);
            }
        }
    }

    fn cancel_action(&self) {
        self.cancel_flag
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn render_top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("◆ Flow");
                ui.separator();
                ui.label(format!("root: {}", self.root));
                ui.separator();
                ui.label(format!(
                    "encoder: {}",
                    match self.encoder {
                        EncoderType::Vaapi => format!(
                            "VAAPI({},{:.1}M/{:.1}M)",
                            self.device, self.vaapi_target_bitrate, self.vaapi_max_bitrate
                        ),
                        EncoderType::SvtAv1 => {
                            let mut s =
                                format!("SVT-AV1(preset={},crf={}", self.svt_preset, self.svt_crf);
                            if let Some(n) =
                                self.cpu_limit.trim().parse::<u32>().ok().filter(|&n| n > 0)
                            {
                                s = format!("{},cpu={}", s, n);
                            }
                            s.push(')');
                            s
                        }
                    }
                ));
                ui.separator();
                let mode = if self.dry_run { "Dry Run" } else { "Live" };
                ui.label(format!("mode: {}", mode));
                if self.running {
                    ui.separator();
                    ui.colored_label(egui::Color32::YELLOW, "RUNNING");
                }
            });
        });
    }

    /// VAAPI device + bitrate controls (shared by sidebar and compress dialog).
    fn render_vaapi_settings(&mut self, ui: &mut egui::Ui) {
        ui.label("Device:");
        ui.text_edit_singleline(&mut self.device);
        ui.horizontal(|ui| {
            ui.label("Target bitrate (Mbps):");
            ui.add(
                egui::DragValue::new(&mut self.vaapi_target_bitrate)
                    .range(0.5..=200.0)
                    .speed(0.5)
                    .clamp_existing_to_range(true),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Max bitrate (Mbps):");
            ui.add(
                egui::DragValue::new(&mut self.vaapi_max_bitrate)
                    .range(0.5..=200.0)
                    .speed(0.5)
                    .clamp_existing_to_range(true),
            );
        });
    }

    /// SVT-AV1 preset/crf/cpu-limit controls (shared by sidebar and dialog).
    fn render_svt_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Preset:");
            ui.add(egui::Slider::new(&mut self.svt_preset, 0..=13));
        });
        ui.horizontal(|ui| {
            ui.label("CRF:");
            ui.add(egui::Slider::new(&mut self.svt_crf, 0..=63));
        });
        ui.horizontal(|ui| {
            ui.label("CPU Limit:");
            ui.add(
                egui::TextEdit::singleline(&mut self.cpu_limit)
                    .desired_width(80.0)
                    .hint_text("empty = none"),
            );
        });
        // Validate input: reject zero, negatives, and non-numeric; also cap to
        // the system's logical CPU count.
        let trimmed = self.cpu_limit.trim();
        if !trimmed.is_empty() {
            let available = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1);
            match trimmed.parse::<u32>() {
                Ok(0) => {
                    ui.colored_label(egui::Color32::RED, "CPU limit must be >= 1");
                }
                Ok(n) if n > available => {
                    ui.colored_label(
                        egui::Color32::RED,
                        format!("CPU limit must be between 1 and {}", available),
                    );
                }
                Ok(_) => {}
                Err(_) => {
                    ui.colored_label(egui::Color32::RED, "CPU limit must be a positive integer");
                }
            }
        }
    }

    /// Codec mode combo box; `salt` keeps the egui id unique per call site.
    fn render_codec_mode_picker(&mut self, ui: &mut egui::Ui, salt: &str) {
        let mode_str = match self.codec_mode {
            CodecMode::NonAv1 => "non_av1",
            CodecMode::HevcOnly => "hevc_only",
        };
        egui::ComboBox::from_id_salt(salt)
            .selected_text(mode_str)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.codec_mode, CodecMode::NonAv1, "non_av1 (all MP4)");
                ui.selectable_value(
                    &mut self.codec_mode,
                    CodecMode::HevcOnly,
                    "hevc_only (H265 only)",
                );
            });
    }

    /// Encoder type combo box; `salt` keeps the egui id unique per call site.
    fn render_encoder_picker(&mut self, ui: &mut egui::Ui, salt: &str) {
        let enc_str = match self.encoder {
            EncoderType::Vaapi => "VAAPI (HW)",
            EncoderType::SvtAv1 => "SVT-AV1 (SW)",
        };
        egui::ComboBox::from_id_salt(salt)
            .selected_text(enc_str)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.encoder, EncoderType::Vaapi, "VAAPI (HW)");
                ui.selectable_value(&mut self.encoder, EncoderType::SvtAv1, "SVT-AV1 (SW)");
            });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("sidebar")
            .default_size(320.0)
            .show(ui, |ui| {
                ui.heading("Settings");
                ui.separator();

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Settings are disabled while a task is running:
                        // edits would not take effect and only mislead.
                        ui.add_enabled_ui(!self.running && !self.dialog_open(), |ui| {
                            ui.label("Root:");
                            ui.horizontal(|ui| {
                                ui.text_edit_singleline(&mut self.root);
                                if ui.button("Browse").clicked() {
                                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                        if let Some(value) = path.to_str() {
                                            self.root = value.to_owned();
                                        } else {
                                            self.log(
                                                "choose a UTF-8 directory name".into(),
                                                LogLevel::Error,
                                            );
                                        }
                                    }
                                }
                            });

                            if self.encoder == EncoderType::Vaapi {
                                self.render_vaapi_settings(ui);
                            }

                            ui.checkbox(&mut self.dry_run, "Dry Run");
                            ui.add_enabled_ui(!self.dry_run, |ui| {
                                ui.checkbox(&mut self.save_report, "Save task log (.flow-reports)");
                            });

                            ui.label("Codec:");
                            self.render_codec_mode_picker(ui, "codec_mode");

                            ui.label("Encoder:");
                            self.render_encoder_picker(ui, "encoder_type");

                            if self.encoder == EncoderType::SvtAv1 {
                                self.render_svt_settings(ui);
                            }

                            ui.checkbox(&mut self.keep_original, "Keep Originals");
                            ui.checkbox(&mut self.mp4_faststart, "Fast Start MP4");
                            ui.horizontal(|ui| {
                                ui.label("Size keep ratio:");
                                ui.add(
                                    egui::Slider::new(&mut self.size_keep_ratio, 0.0..=0.99)
                                        .fixed_decimals(2)
                                        .text("smaller = stricter"),
                                );
                            });
                        });

                        ui.separator();
                        ui.heading("Actions");
                        ui.separator();

                        ui.add_enabled_ui(!self.running && !self.dialog_open(), |ui| {
                            for action in [
                                AppAction::Sort,
                                AppAction::Filter,
                                AppAction::Compress,
                                AppAction::Preview,
                                AppAction::Index,
                            ]
                            .iter()
                            {
                                let label = match action {
                                    AppAction::Sort => "Sort by extension",
                                    AppAction::Filter => "Filter low quality",
                                    AppAction::Compress => "Compress MP4",
                                    AppAction::Preview => "Make previews (tiny)",
                                    AppAction::Index => "Sync BLAKE3 index",
                                    AppAction::FullPipeline => "▶ Full Pipeline",
                                };

                                if ui
                                    .selectable_label(
                                        self.selected_action == *action && !self.running,
                                        label,
                                    )
                                    .clicked()
                                {
                                    self.selected_action = *action;
                                }
                            }
                        });

                        ui.separator();

                        ui.add_enabled_ui(!self.running && !self.dialog_open(), |ui| {
                            if ui
                                .selectable_label(
                                    self.selected_action == AppAction::FullPipeline
                                        && !self.running,
                                    "▶ Full Pipeline",
                                )
                                .clicked()
                            {
                                self.selected_action = AppAction::FullPipeline;
                            }
                        });
                    });
            });
    }

    fn render_main(&mut self, ui: &mut egui::Ui) {
        // Bottom action bar — always visible
        egui::Panel::bottom("action_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.running {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Cancel").color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::RED),
                        )
                        .clicked()
                    {
                        self.cancel_action();
                        self.log("cancelling...".to_string(), LogLevel::Warn);
                    }
                } else {
                    if ui
                        .add_enabled(
                            !self.dialog_open(),
                            egui::Button::new(
                                egui::RichText::new("Run").color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(59, 130, 246)),
                        )
                        .clicked()
                    {
                        self.on_run_clicked();
                    }
                }
                if ui.button("Clear Log").clicked() {
                    self.logs.clear();
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            // Progress section
            if self.progress.total > 0 {
                ui.heading("Progress");
                let pct = (self.progress.current as f32 / self.progress.total as f32).min(1.0);
                ui.add(
                    egui::ProgressBar::new(pct)
                        .text(format!(
                            "{} / {} {}",
                            self.progress.current, self.progress.total, self.progress.detail
                        ))
                        .desired_width(ui.available_width()),
                );

                if self.progress.file_total > 0 {
                    // Per-file encode progress reported by ffmpeg
                    // (-progress pipe:1), as a fraction of the duration.
                    let fpct = if self.progress.file_total_us > 0 {
                        (self.progress.file_ts_us as f32 / self.progress.file_total_us as f32)
                            .min(1.0)
                    } else {
                        0.0
                    };
                    let verb = if self.selected_action == AppAction::Preview {
                        "Previewing"
                    } else {
                        "Compressing"
                    };
                    ui.add(
                        egui::ProgressBar::new(fpct)
                            .text(format!(
                                "{} {} ({}/{}) — {:.0}%",
                                verb,
                                self.progress.detail,
                                self.progress.file_current,
                                self.progress.file_total,
                                fpct * 100.0
                            ))
                            .fill(egui::Color32::from_rgb(245, 158, 11))
                            .desired_width(ui.available_width()),
                    );
                }
                ui.separator();
            }

            // Log section
            ui.heading("Log");
            ui.separator();

            let text_style = egui::TextStyle::Monospace;
            let row_height = ui.text_style_height(&text_style);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show_rows(ui, row_height, self.logs.len(), |ui, row_range| {
                    for i in row_range {
                        if let Some((msg, level)) = self.logs.get(i) {
                            let color = match level {
                                LogLevel::Error => egui::Color32::RED,
                                LogLevel::Warn => egui::Color32::from_rgb(245, 158, 11),
                                LogLevel::Info => ui.style().visuals.text_color(),
                            };
                            ui.colored_label(color, msg);
                        }
                    }
                });
        });
    }

    fn on_run_clicked(&mut self) {
        if let Err(e) = utils::resolve_path(&self.root) {
            self.log(e.to_string(), LogLevel::Error);
            return;
        }
        if self.paths_root != self.root {
            self.paths_root = self.root.clone();
            self.compress_source = self.default_source();
            self.compress_output = format!("{}_C", self.compress_source);
            self.preview_source.clear();
            self.preview_output.clear();
            self.standalone_index = IndexDialog::default();
            self.pipeline_index = IndexDialog::default();
        }
        match self.selected_action {
            AppAction::Compress | AppAction::FullPipeline => self.show_compress_dialog = true,
            AppAction::Preview => {
                if self.preview_source.is_empty() && self.preview_output.is_empty() {
                    self.preview_source = self.default_source();
                    self.preview_output = format!("{}_tiny", self.preview_source);
                }
                self.show_preview_dialog = true;
            }
            AppAction::Index => self.open_index_dialog(),
            _ => self.start_action(),
        }
    }

    fn default_source(&self) -> String {
        format!(
            "{}/{}",
            self.root.trim_end_matches('/'),
            utils::sorted_dirs::MP4
        )
    }

    fn open_index_dialog(&mut self) {
        let output = if !self.compress_output.is_empty() {
            self.compress_output.clone()
        } else if !self.compress_source.is_empty() {
            self.compress_source.clone()
        } else {
            self.default_source()
        };
        self.index_settings_mut().open(&output);
        self.show_index_dialog = true;
    }

    fn index_settings_mut(&mut self) -> &mut IndexDialog {
        if self.selected_action == AppAction::FullPipeline {
            &mut self.pipeline_index
        } else {
            &mut self.standalone_index
        }
    }

    fn confirm_compression(&mut self) {
        self.show_compress_dialog = false;
        if self.selected_action == AppAction::FullPipeline {
            self.open_index_dialog();
        } else {
            self.start_action();
        }
    }

    fn edit_source(
        ui: &mut egui::Ui,
        source: &mut String,
        output: &mut String,
        suffix: &str,
        default_source: &str,
    ) {
        let suggested = |value: &str| {
            let src = if value.is_empty() {
                default_source
            } else {
                value
            };
            format!("{}{suffix}", src.trim_end_matches('/'))
        };
        let previous = suggested(source);
        if ui.text_edit_singleline(source).changed() && *output == previous {
            *output = suggested(source);
        }
    }

    fn render_compress_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_compress_dialog {
            return;
        }
        egui::Window::new("Compress Settings")
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(ui.ctx().content_rect().height() * 0.8)
                    .show(ui, |ui| {
                        ui.label("Source directory:");
                        let default_source = self.default_source();
                        Self::edit_source(
                            ui,
                            &mut self.compress_source,
                            &mut self.compress_output,
                            "_C",
                            &default_source,
                        );

                        ui.label("Output directory (leave empty for in-place processing):");
                        ui.text_edit_singleline(&mut self.compress_output);

                        ui.label("Codec mode:");
                        self.render_codec_mode_picker(ui, "dialog_codec_mode");

                        ui.label("Encoder:");
                        self.render_encoder_picker(ui, "dialog_encoder_type");

                        if self.encoder == EncoderType::Vaapi {
                            self.render_vaapi_settings(ui);
                        }

                        if self.encoder == EncoderType::SvtAv1 {
                            self.render_svt_settings(ui);
                        }

                        ui.checkbox(&mut self.keep_original, "Keep original files");
                        ui.checkbox(&mut self.mp4_faststart, "Fast Start MP4");
                        ui.horizontal(|ui| {
                            ui.label("Size keep ratio:");
                            ui.add(
                                egui::Slider::new(&mut self.size_keep_ratio, 0.0..=0.99)
                                    .fixed_decimals(2)
                                    .text("smaller = stricter"),
                            );
                        });

                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                self.show_compress_dialog = false;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Start").color(egui::Color32::WHITE),
                                    )
                                    .fill(egui::Color32::from_rgb(59, 130, 246)),
                                )
                                .clicked()
                            {
                                self.confirm_compression();
                            }
                        });
                    });
            });
    }

    fn render_preview_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_preview_dialog {
            return;
        }
        egui::Window::new("Preview Settings")
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("Source directory:");
                let default_source = self.default_source();
                Self::edit_source(
                    ui,
                    &mut self.preview_source,
                    &mut self.preview_output,
                    "_tiny",
                    &default_source,
                );

                ui.label("Output directory:");
                ui.text_edit_singleline(&mut self.preview_output);

                ui.label("VAAPI device:");
                ui.text_edit_singleline(&mut self.device);

                ui.separator();
                ui.label("Fixed settings: 1080p HEVC (VAAPI, Main10), landscape 1920x1080 /");
                ui.label("portrait 1080x1920, VBR target = source/20, max = source/6,");
                ui.label("audio copy, output suffix _tiny.");

                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.show_preview_dialog = false;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Start").color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(59, 130, 246)),
                        )
                        .clicked()
                    {
                        self.show_preview_dialog = false;
                        self.start_action();
                    }
                });
            });
    }

    fn render_index_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_index_dialog {
            return;
        }
        egui::Window::new("Index / Pipeline Settings")
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(ui.ctx().content_rect().height() * 0.8)
                    .show(ui, |ui| {
                        self.index_settings_mut().edit(ui);

                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                self.show_index_dialog = false;
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Start").color(egui::Color32::WHITE),
                                    )
                                    .fill(egui::Color32::from_rgb(59, 130, 246)),
                                )
                                .clicked()
                            {
                                self.show_index_dialog = false;
                                self.start_action();
                            }
                        });
                    });
            });
    }
}

impl eframe::App for FlowApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render(ui);
    }
}

impl FlowApp {
    fn render(&mut self, ui: &mut egui::Ui) {
        self.process_messages();

        self.render_top_bar(ui);
        self.render_sidebar(ui);
        self.render_main(ui);
        self.render_compress_dialog(ui.ctx());
        self.render_preview_dialog(ui.ctx());
        self.render_index_dialog(ui.ctx());
        self.confirm_live(ui.ctx());

        if self.running {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

impl Drop for FlowApp {
    fn drop(&mut self) {
        self.cancel_action();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt, path::Path, process::Command, sync::mpsc::channel};

    fn selected(dir: &Path, action: AppAction) -> FlowApp {
        let mut app = FlowApp::default();
        app.root = dir.to_str().unwrap().to_owned();
        app.encoder = EncoderType::SvtAv1;
        app.selected_action = action;
        app
    }

    fn execute(app: &FlowApp) -> Result<String, FlowError> {
        let (tx, _rx) = channel();
        FlowApp::execute(app.prepare()?, &tx, &Arc::default())
    }

    fn read_report(root: &Path) -> String {
        let mut reports = fs::read_dir(root.join(".flow-reports")).unwrap();
        let entry = reports.next().unwrap().unwrap();
        assert!(reports.next().is_none());
        assert_eq!(entry.metadata().unwrap().mode() & 0o077, 0);
        fs::read_to_string(entry.path()).unwrap()
    }

    #[test]
    fn headless_ui_renders_settings_and_live_plan_without_starting_work() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for action in [
            AppAction::FullPipeline,
            AppAction::Preview,
            AppAction::Index,
        ] {
            let ctx = egui::Context::default();
            let mut app = selected(dir.path(), action);
            app.on_run_clicked();
            let mut frame = ctx.run_ui(Default::default(), |ui| app.render(ui));
            // No GPU backend consumes textures in this headless test.
            frame.textures_delta.clear();
            assert!(!frame.shapes.is_empty() && app.dialog_open() && !app.running);
            if action == AppAction::FullPipeline {
                app.show_compress_dialog = false;
                app.dry_run = false;
                app.start_action();
                let mut frame = ctx.run_ui(Default::default(), |ui| app.render(ui));
                // No GPU backend consumes textures in this headless test.
                frame.textures_delta.clear();
                assert!(!frame.shapes.is_empty() && app.pending.is_some() && !app.running);
            }
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn first_encode_renders_progress_without_reusing_a_previous_stage() {
        for (action, index, total, verb) in [
            (AppAction::Compress, 1, 1, "Compressing"),
            (AppAction::Preview, 1, 3, "Previewing"),
            (AppAction::FullPipeline, 1, 2, "Compressing"),
            (AppAction::Compress, 2, 3, "Compressing"),
        ] {
            let ctx = egui::Context::default();
            let mut app = selected(Path::new("media"), action);
            let (tx, rx) = channel();
            app.ui_rx = Some(rx);
            app.running = true;
            if action == AppAction::FullPipeline {
                tx.send(UiMessage::Progress {
                    current: 10,
                    total: 10,
                    detail: "filter".into(),
                })
                .unwrap();
            }
            tx.send(UiMessage::FileProgress {
                file_idx: index,
                file_total: total,
                ts_us: 500_000,
                total_us: 2_000_000,
                filename: "camera.mp4".into(),
            })
            .unwrap();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 750.0),
                )),
                ..Default::default()
            };
            let mut frame = ctx.run_ui(input, |ui| app.render(ui));
            frame.textures_delta.clear();
            let visible = |text: &str| {
                frame.shapes.iter().any(
                    |s| matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text() == text),
                )
            };
            assert!(visible(&format!("{} / {total} camera.mp4", index - 1)));
            assert!(visible(&format!(
                "{verb} camera.mp4 ({index}/{total}) — 25%"
            )));

            tx.send(UiMessage::Progress {
                current: index,
                total,
                detail: "camera.mp4".into(),
            })
            .unwrap();
            app.process_messages();
            assert_eq!(app.progress.current, index);
            assert_eq!(app.progress.file_total, 0);
        }
    }

    #[test]
    fn changing_root_resets_all_derived_paths_and_live_needs_confirmation() {
        let a = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let b = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(FlowApp::default().prepare().is_err());
        let mut app = selected(a.path(), AppAction::Compress);
        assert!(app.dry_run && app.keep_original && !app.save_report);
        app.on_run_clicked();
        app.show_compress_dialog = false;
        app.preview_source = app.compress_source.clone();
        app.standalone_index.scan = app.compress_output.clone();
        app.standalone_index.file = format!("{}/old.b3", app.root);
        app.root = b.path().to_str().unwrap().into();
        app.on_run_clicked();
        assert_eq!(Path::new(&app.compress_output), b.path().join("MP4_C"));
        assert_eq!(Path::new(&app.compress_source), b.path().join("MP4"));
        assert!(
            app.preview_source.is_empty()
                && app.standalone_index.scan.is_empty()
                && app.standalone_index.file.is_empty()
        );
        app.cpu_limit = "0".into();
        assert!(app.prepare().is_err());
        app.cpu_limit.clear();
        app.dry_run = false;
        app.show_compress_dialog = false;
        app.start_action();
        assert!(app.pending.is_some() && !app.running);
        assert_eq!(fs::read_dir(b.path()).unwrap().count(), 0);
    }

    fn wait_for_dry_run(app: &mut FlowApp) {
        assert!(app.running && app.dry_run);
        app.worker.take().unwrap().join().unwrap();
        app.process_messages();
        assert!(!app.running);
        assert!(app.logs.iter().any(|(msg, _)| msg.contains("=== Dry Run")));
    }

    #[test]
    fn cleared_compression_output_stays_in_place_from_preview_to_live() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let src = dir.path().join("MP4");
        fs::create_dir(&src).unwrap();
        let mut app = selected(dir.path(), AppAction::Compress);
        app.on_run_clicked();
        assert_eq!(Path::new(&app.compress_output), dir.path().join("MP4_C"));
        app.compress_output.clear();
        app.confirm_compression();
        wait_for_dry_run(&mut app);
        app.dry_run = false;
        app.on_run_clicked();
        assert!(app.compress_output.is_empty());
        app.confirm_compression();
        let live = app.pending.as_ref().unwrap();
        assert_eq!(live.compress_source.as_ref(), Some(&src));
        assert_eq!(live.compress_output.as_ref(), Some(&src));
        assert!(!dir.path().join("MP4_C").exists());
    }

    #[test]
    #[ignore = "requires b3sum"]
    fn custom_index_uses_the_same_root_after_dry_run_and_live() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path();
        let index = root.join("catalog.b3");
        fs::write(root.join("first.txt"), b"first").unwrap();
        let mut app = selected(root, AppAction::Index);
        app.on_run_clicked();
        app.standalone_index.scan.clear();
        app.standalone_index.file = index.display().to_string();
        app.show_index_dialog = false;
        app.dry_run = false;
        execute(&app).unwrap();
        let first = fs::read_to_string(&index).unwrap();
        fs::create_dir(root.join("MP4_C")).unwrap();
        fs::write(root.join("MP4_C/new.txt"), b"new").unwrap();
        app.dry_run = true;
        app.start_action();
        wait_for_dry_run(&mut app);
        assert_eq!(fs::read_to_string(&index).unwrap(), first);
        app.dry_run = false;
        app.save_report = true;
        app.on_run_clicked();
        app.show_index_dialog = false;
        app.start_action();
        let request = app.pending.take().unwrap();
        assert_eq!(request.index_scan_root.as_deref(), Some(root));
        let (tx, _rx) = channel();
        FlowApp::execute(request, &tx, &Arc::default()).unwrap();
        let log = read_report(root);
        assert!(log.contains(r#"index_scan=".""#), "{log}");
        assert!(log.contains(r#"index_file="./catalog.b3""#), "{log}");
        assert!(!log.contains(&app.root), "{log}");
        let catalog = fs::read_to_string(&index).unwrap();
        assert!(catalog.contains(&first) && catalog.contains("  MP4_C/new.txt\n"));
        let result = Command::new(utils::b3sum_bin())
            .current_dir(root)
            .arg("-c")
            .arg(&index)
            .output()
            .unwrap();
        assert!(result.status.success());
    }

    #[test]
    fn index_keeps_explicit_root_and_rejects_rebinding_a_known_baseline() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path();
        let out = root.join("MP4_C");
        fs::create_dir(&out).unwrap();
        let file = root.join("original.b3");
        let baseline = format!(
            "{}  MP4_C/clip.txt\n{}  clip.txt\n",
            "a".repeat(64),
            "b".repeat(64)
        );
        fs::write(&file, &baseline).unwrap();
        // Both directories contain this name. A basename match is insufficient.
        fs::write(root.join("clip.txt"), "root").unwrap();
        fs::write(out.join("clip.txt"), "other").unwrap();
        let mut app = selected(root, AppAction::Index);
        app.on_run_clicked();
        assert_eq!(Path::new(&app.standalone_index.scan), out);
        app.standalone_index.scan.clear();
        app.standalone_index.file = file.display().to_string();
        app.show_index_dialog = false;
        app.start_action();
        wait_for_dry_run(&mut app);
        app.dry_run = false;
        app.on_run_clicked();
        assert!(app.standalone_index.scan.is_empty());
        app.show_index_dialog = false;
        app.start_action();
        let live = app.pending.take().unwrap();
        assert_eq!(live.index_scan_root.as_deref(), Some(root));
        assert_eq!(live.index_path.as_ref(), Some(&file));
        app.standalone_index.scan = out.display().to_string();
        assert!(app
            .prepare()
            .unwrap_err()
            .to_string()
            .contains("different .b3"));
        app.standalone_index.file = root.join("output.b3").display().to_string();
        assert!(app.prepare().is_ok());
        assert_eq!(fs::read_to_string(&file).unwrap(), baseline);
    }

    #[test]
    fn pipeline_and_standalone_keep_independent_settings_and_reset_on_root_change() {
        let a = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let b = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut app = selected(a.path(), AppAction::FullPipeline);
        app.on_run_clicked();
        app.compress_output.clear();
        app.confirm_compression();
        assert_eq!(Path::new(&app.pipeline_index.scan), a.path().join("MP4"));
        app.pipeline_index.scan.clear();
        let baseline = a.path().join("archive.b3");
        app.pipeline_index.file = baseline.display().to_string();
        app.show_index_dialog = false;
        app.start_action();
        wait_for_dry_run(&mut app);

        app.selected_action = AppAction::Index;
        app.on_run_clicked();
        assert_eq!(Path::new(&app.standalone_index.scan), a.path().join("MP4"));
        app.standalone_index.file = a.path().join("separate.b3").display().to_string();
        app.show_index_dialog = false;
        app.selected_action = AppAction::FullPipeline;
        app.dry_run = false;
        app.on_run_clicked();
        app.confirm_compression();
        app.show_index_dialog = false;
        app.start_action();
        let live = app.pending.take().unwrap();
        assert_eq!(live.index_scan_root.as_deref(), Some(a.path()));
        assert_eq!(live.index_path.as_ref(), Some(&baseline));
        app.root = b.path().display().to_string();
        app.on_run_clicked();
        app.confirm_compression();
        let out = b.path().join("MP4_C");
        assert_eq!(Path::new(&app.pipeline_index.scan), out);
        assert_eq!(Path::new(&app.pipeline_index.file), out.join("MP4_C.b3"));
        assert!(app.standalone_index.file.is_empty());
        app.show_index_dialog = false;
        app.on_run_clicked();
        app.compress_output = b.path().join("custom").display().to_string();
        app.confirm_compression();
        assert_eq!(
            Path::new(&app.pipeline_index.file),
            b.path().join("custom/custom.b3")
        );
    }

    #[test]
    fn report_keeps_sibling_paths_distinct_without_exposing_the_root() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path().join("job");
        let input = dir.path().join("job-input");
        let output = dir.path().join("job output");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&input).unwrap();
        fs::write(input.join("clip_av1.mp4"), b"already tagged").unwrap();
        let mut app = selected(&root, AppAction::Compress);
        app.compress_source = input.display().to_string();
        app.compress_output = output.display().to_string();
        app.dry_run = false;
        app.save_report = true;
        let (tx, rx) = channel();
        FlowApp::execute(app.prepare().unwrap(), &tx, &Arc::default()).unwrap();
        assert!(output.join("clip_av1.mp4").exists());
        assert!(rx.try_iter().any(|m| matches!(m, UiMessage::Log(line)
            if line.starts_with("copied: ") && line.contains(&app.compress_source) && line.contains(&app.compress_output))));
        let log = read_report(&root);
        assert!(
            log.contains("copied: ../job-input/clip_av1.mp4 -> ../job output/clip_av1.mp4"),
            "{log}"
        );
        assert!(!log.contains(dir.path().to_str().unwrap()), "{log}");
    }

    #[test]
    fn report_distinguishes_a_root_from_a_filename_with_the_same_prefix() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path().join("day");
        fs::create_dir(&root).unwrap();
        let names = ["day 01_av1.mp4", "day,02_av1.mp4", "day:03_av1.mp4"];
        for name in names {
            fs::write(dir.path().join(name), b"already tagged").unwrap();
        }
        let mut app = selected(&root, AppAction::Compress);
        app.compress_source = dir.path().display().to_string();
        app.compress_output = root.display().to_string();
        app.dry_run = false;
        app.save_report = true;
        execute(&app).unwrap();
        let log = read_report(&root);
        for name in names {
            assert!(root.join(name).exists());
            assert!(
                log.contains(&format!("copied: ../{name} -> ./{name}")),
                "{log}"
            );
        }
    }

    #[test]
    fn index_report_identifies_scan_and_manifest_even_on_failure() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path().join("job");
        fs::create_dir(&root).unwrap();
        let mut app = selected(&root, AppAction::Index);
        app.standalone_index.scan = dir.path().join("job-missing").display().to_string();
        app.standalone_index.file = root.join("catalog/custom.b3").display().to_string();
        app.dry_run = false;
        app.save_report = true;
        assert!(execute(&app).is_err());
        let log = read_report(&root);
        assert!(log.contains(r#"index_scan="../job-missing""#), "{log}");
        assert!(log.contains(r#"index_file="./catalog/custom.b3""#), "{log}");
        assert!(
            log.lines()
                .any(|line| line.starts_with("result=\"failed") && line.contains("../job-missing")),
            "{log}"
        );
        assert!(!log.contains(dir.path().to_str().unwrap()), "{log}");
    }

    #[test]
    fn optional_report_is_private_skipped_during_dry_run_and_records_failure() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut app = selected(dir.path(), AppAction::Sort);
        let reports = dir.path().join(".flow-reports");
        fs::write(dir.path().join("example.mp4"), b"source").unwrap();
        app.save_report = true;
        execute(&app).unwrap();
        assert!(!reports.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        app.dry_run = false;
        fs::write(dir.path().join("MP4"), b"conflicting file").unwrap();
        assert!(execute(&app).is_err());
        let log = read_report(dir.path());
        assert!(
            log.contains("action=Sort") && log.contains("failed") && !log.contains(&app.root),
            "{log}"
        );
        assert!(dir.path().join("example.mp4").exists());
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and libsvtav1, FFprobe and b3sum"]
    fn full_pipeline_is_repeatable_and_detects_changes_after_adding_a_file() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path();
        let original = root.join("camera.mp4");
        assert!(Command::new(utils::ffmpeg_bin())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=12:duration=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "13"
            ])
            .arg(&original)
            .status()
            .unwrap()
            .success());
        let mut app = selected(root, AppAction::FullPipeline);
        app.on_run_clicked();
        app.confirm_compression();
        let out = root.join("MP4_C");
        let index = out.join("MP4_C.b3");
        assert_eq!(Path::new(&app.pipeline_index.file), index);
        execute(&app).unwrap();
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert!(original.exists());

        app.dry_run = false;
        execute(&app).unwrap();
        let encoded = out.join("camera_av1.mp4");
        assert!(encoded.exists() && root.join("MP4/camera.mp4").exists());
        let baseline = fs::read_to_string(&index).unwrap();
        let check = || {
            Command::new(utils::b3sum_bin())
                .arg("-c")
                .arg(&index)
                .current_dir(&out)
                .output()
                .unwrap()
        };
        assert!(check().status.success());
        let old_inode = encoded.metadata().unwrap().ino();
        execute(&app).unwrap();
        assert_eq!(encoded.metadata().unwrap().ino(), old_inode);
        assert_eq!(fs::read_to_string(&index).unwrap(), baseline);

        fs::write(&encoded, b"changed media").unwrap();
        fs::write(out.join("new file.bin"), b"new file").unwrap();
        app.selected_action = AppAction::Index;
        app.on_run_clicked();
        execute(&app).unwrap();
        let after = fs::read_to_string(&index).unwrap();
        assert!(after.starts_with(&baseline) && after.ends_with("  new file.bin\n"));
        assert_eq!(after.lines().count(), 2);
        let verification = check();
        assert!(!verification.status.success());
        let details = format!(
            "{}{}",
            String::from_utf8_lossy(&verification.stdout),
            String::from_utf8_lossy(&verification.stderr)
        );
        assert!(
            details
                .lines()
                .any(|line| line.contains("camera_av1.mp4") && line.contains("FAILED")),
            "{details}"
        );
        assert!(details.contains("new file.bin: OK"), "{details}");
    }
}
