use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use fs2::FileExt;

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

pub struct FlowApp {
    // Config
    root: String,
    device: String,
    vaapi_target_bitrate: f64,
    vaapi_max_bitrate: f64,
    dry_run: bool,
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
    index_scan_root: String,
    index_path: String,

    // UI state
    running: bool,
    progress: ProgressState,
    logs: Vec<(String, LogLevel)>,
    selected_action: AppAction,
    show_compress_dialog: bool,
    show_preview_dialog: bool,
    show_index_dialog: bool,
    pipeline_pending: bool,

    // Worker
    cancel_flag: Arc<AtomicBool>,
    ui_rx: Option<Receiver<UiMessage>>,
    lock_file: Option<std::fs::File>,
    lock_path: Option<PathBuf>,
}

impl Default for FlowApp {
    fn default() -> Self {
        let root = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".to_string());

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
            root,
            device,
            vaapi_target_bitrate: 36.0,
            vaapi_max_bitrate: 46.0,
            dry_run: false,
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
            index_scan_root: String::new(),
            index_path: String::new(),

            running: false,
            progress: ProgressState::default(),
            logs: Vec::new(),
            selected_action: AppAction::Sort,
            show_compress_dialog: false,
            show_preview_dialog: false,
            show_index_dialog: false,
            pipeline_pending: false,

            cancel_flag: Arc::new(AtomicBool::new(false)),
            ui_rx: None,
            lock_file: None,
            lock_path: None,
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
        if lower.contains("failed") || lower.contains("error") {
            LogLevel::Error
        } else if lower.contains("skip")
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

    fn check_forbidden_paths(&mut self) -> bool {
        let paths: [(&str, &str); 6] = [
            (&self.compress_source, "compress source"),
            (&self.compress_output, "compress output"),
            (&self.preview_source, "preview source"),
            (&self.preview_output, "preview output"),
            (&self.index_scan_root, "index scan root"),
            (&self.index_path, "index path"),
        ];
        for (path_str, label) in &paths {
            if path_str.is_empty() {
                continue;
            }
            let resolved = utils::resolve_path(path_str);
            if utils::is_forbidden_path(&resolved) {
                self.log(
                    format!(
                        "refusing to operate on system directory: {} ({})",
                        resolved.display(),
                        label
                    ),
                    LogLevel::Error,
                );
                return false;
            }
        }
        true
    }

    fn cleanup_lock(&mut self) {
        self.lock_file = None;
        if let Some(ref p) = self.lock_path.take() {
            let _ = std::fs::remove_file(p);
        }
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
                        self.progress.current = current;
                        self.progress.total = total;
                        self.progress.detail = detail;
                        self.progress.file_current = 0;
                        self.progress.file_total = 0;
                    }
                    UiMessage::FileProgress {
                        file_idx,
                        file_total,
                        ts_us,
                        total_us,
                        filename,
                    } => {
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
                        self.running = false;
                        self.progress = ProgressState::default();
                        self.cleanup_lock();
                        self.cancel_flag
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    UiMessage::Error(e) => {
                        self.log(format!("error: {}", e), LogLevel::Error);
                        self.running = false;
                        self.progress = ProgressState::default();
                        self.cleanup_lock();
                        self.cancel_flag
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    UiMessage::Cancelled => {
                        self.log("cancelled".to_string(), LogLevel::Warn);
                        self.running = false;
                        self.progress = ProgressState::default();
                        self.cleanup_lock();
                        self.cancel_flag
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => drain = false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.running = false;
                    self.progress = ProgressState::default();
                    self.cleanup_lock();
                    drain = false;
                }
            }
        }

        // Put receiver back if we're still running
        if self.running {
            self.ui_rx = Some(rx);
        }
    }

    fn start_action(&mut self) {
        if self.running {
            return;
        }

        // VAAPI device validation only matters for actions that actually
        // invoke the encoder; Sort/Filter/Index must not require a GPU.
        let needs_encoder = matches!(
            self.selected_action,
            AppAction::Compress | AppAction::FullPipeline
        );
        if needs_encoder && self.encoder == EncoderType::Vaapi {
            if let Err(e) = utils::validate_device(&self.device) {
                self.log(e.to_string(), LogLevel::Error);
                return;
            }
        }

        // Preview always encodes via hevc_vaapi, independent of the
        // compress encoder selection, so the device is mandatory here.
        if self.selected_action == AppAction::Preview {
            if let Err(e) = utils::validate_device(&self.device) {
                self.log(e.to_string(), LogLevel::Error);
                return;
            }
        }

        let root = utils::resolve_path(&self.root);
        if !root.exists() {
            self.log(
                format!("root does not exist: {}", self.root),
                LogLevel::Error,
            );
            return;
        }
        if !root.is_dir() {
            self.log(
                format!("root is not a directory: {}", self.root),
                LogLevel::Error,
            );
            return;
        }

        // M3: Forbidden directories check
        if utils::is_forbidden_path(&root) {
            self.log(
                format!(
                    "refusing to operate on system directory: {}",
                    root.display()
                ),
                LogLevel::Error,
            );
            return;
        }

        if !self.check_forbidden_paths() {
            return;
        }

        // Lock file via flock(2) to prevent concurrent instances on same root
        let lock_path = root.join(".flow.lock");
        let lock_handle = match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&lock_path)
        {
            Ok(h) => h,
            Err(e) => {
                self.log(format!("cannot create lock file: {}", e), LogLevel::Error);
                return;
            }
        };

        match lock_handle.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.log(
                    "another Flow instance is using this directory".to_string(),
                    LogLevel::Error,
                );
                return;
            }
            Err(e) => {
                self.log(format!("cannot acquire lock file: {}", e), LogLevel::Error);
                return;
            }
        }

        self.lock_file = Some(lock_handle);
        self.lock_path = Some(lock_path);

        let (ui_tx, ui_rx) = std::sync::mpsc::channel::<UiMessage>();

        self.ui_rx = Some(ui_rx);
        self.cancel_flag
            .store(false, std::sync::atomic::Ordering::Relaxed);

        let cancel = self.cancel_flag.clone();
        let action = self.selected_action;
        let device = self.device.clone();
        let vaapi_target_bitrate = self.vaapi_target_bitrate;
        let vaapi_max_bitrate = self.vaapi_max_bitrate;
        let dry_run = self.dry_run;
        let keep_original = self.keep_original;
        let codec_mode = self.codec_mode;
        let encoder = self.encoder;
        let svt_preset = self.svt_preset;
        let svt_crf = self.svt_crf;
        // CPU affinity is only meaningful for the SVT-AV1 software encoder.
        // For Sort/Filter/Index or VAAPI we must NOT touch the field, so that
        // a stale/invalid value left over from a previous encoder choice can
        // never block unrelated actions from running.
        let needs_cpu_limit = needs_encoder && self.encoder == EncoderType::SvtAv1;
        let cpu_limit = if !needs_cpu_limit || self.cpu_limit.trim().is_empty() {
            None
        } else {
            match self.cpu_limit.trim().parse::<u32>() {
                Ok(n) if n > 0 => {
                    let available = std::thread::available_parallelism()
                        .map(|n| n.get() as u32)
                        .unwrap_or(1);
                    if n > available {
                        self.log(
                            format!(
                                "CPU limit must be between 1 and {}, got {}",
                                available, n
                            ),
                            LogLevel::Error,
                        );
                        return;
                    }
                    Some(n)
                }
                Ok(_) => {
                    self.log(
                        "CPU limit must be a positive integer".to_string(),
                        LogLevel::Error,
                    );
                    return;
                }
                Err(_) => {
                    self.log(
                        "CPU limit must be a positive integer".to_string(),
                        LogLevel::Error,
                    );
                    return;
                }
            }
        };
        let mp4_faststart = self.mp4_faststart;
        let size_keep_ratio = self.size_keep_ratio;
        let compress_source = self.compress_source.clone();
        let compress_output = self.compress_output.clone();
        let preview_source = self.preview_source.clone();
        let preview_output = self.preview_output.clone();
        let index_scan_root = self.index_scan_root.clone();
        let index_path = self.index_path.clone();

        self.progress = ProgressState::default();
        self.running = true;

        std::thread::spawn(move || {
            let tx = ui_tx;
            let req = ActionRequest {
                action,
                root: root.clone(),
                device: device.clone(),
                vaapi_target_bitrate,
                vaapi_max_bitrate,
                dry_run,
                compress_source: if compress_source.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&compress_source))
                },
                compress_output: if compress_output.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&compress_output))
                },
                preview_source: if preview_source.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&preview_source))
                },
                preview_output: if preview_output.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&preview_output))
                },
                keep_original,
                codec_mode,
                encoder,
                svt_preset,
                svt_crf,
                cpu_limit,
                mp4_faststart,
                size_keep_ratio,
                index_scan_root: if index_scan_root.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&index_scan_root))
                },
                index_path: if index_path.is_empty() {
                    None
                } else {
                    Some(utils::resolve_path(&index_path))
                },
            };

            let result = match req.action {
                AppAction::Sort => {
                    let _ = tx.send(UiMessage::Log("--- sort ---".into()));
                    pipeline::sort_by_extension(&req.root, req.dry_run, &tx, &cancel)
                        .map(|n| format!("sorted {} files", n))
                }
                AppAction::Filter => {
                    let _ = tx.send(UiMessage::Log("--- filter ---".into()));
                    pipeline::filter_low_quality_videos(&req.root, req.dry_run, 3.0, &tx, &cancel)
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
                        &tx,
                        &cancel,
                    )
                    .map(|n| format!("compressed {} files", n))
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
                    crate::preview::preview_all(&src, &out, &req.device, req.dry_run, &tx, &cancel)
                        .map(|n| format!("generated {} previews", n))
                }
                AppAction::Index => {
                    let _ = tx.send(UiMessage::Log("--- index ---".into()));
                    crate::index::sync_blake3_index(
                        &req.root,
                        req.dry_run,
                        req.index_path,
                        req.index_scan_root,
                        &tx,
                        &cancel,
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
                        &tx,
                        &cancel,
                    )
                    .map(|_| "pipeline complete".to_string())
                }
            };

            match result {
                Ok(summary) => {
                    let _ = tx.send(UiMessage::Log(format!("=== {} ===", summary)));
                    let _ = tx.send(UiMessage::Done);
                }
                Err(crate::error::FlowError::Cancelled) => {
                    let _ = tx.send(UiMessage::Cancelled);
                }
                Err(e) => {
                    let _ = tx.send(UiMessage::Error(e.to_string()));
                }
            }
        });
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
                        ui.add_enabled_ui(!self.running, |ui| {
                            ui.label("Root:");
                            ui.horizontal(|ui| {
                                ui.text_edit_singleline(&mut self.root);
                                if ui.button("Browse").clicked() {
                                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                        self.root = path.display().to_string();
                                    }
                                }
                            });

                            if self.encoder == EncoderType::Vaapi {
                                self.render_vaapi_settings(ui);
                            }

                            ui.checkbox(&mut self.dry_run, "Dry Run");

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

                        ui.add_enabled_ui(!self.running, |ui| {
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

                        ui.add_enabled_ui(!self.running, |ui| {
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
                        .add(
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
        match self.selected_action {
            AppAction::Compress | AppAction::FullPipeline => {
                let src = if self.compress_source.is_empty() {
                    format!(
                        "{}/{}",
                        self.root.trim_end_matches('/'),
                        crate::utils::sorted_dirs::MP4
                    )
                } else {
                    self.compress_source.clone()
                };
                let out = if self.compress_output.is_empty() {
                    format!("{}_C", src.trim_end_matches('/'))
                } else {
                    self.compress_output.clone()
                };
                self.compress_source = src;
                self.compress_output = out;
                self.pipeline_pending = self.selected_action == AppAction::FullPipeline;
                self.show_compress_dialog = true;
            }
            AppAction::Preview => {
                let src = if self.preview_source.is_empty() {
                    format!(
                        "{}/{}",
                        self.root.trim_end_matches('/'),
                        crate::utils::sorted_dirs::MP4
                    )
                } else {
                    self.preview_source.clone()
                };
                let out = if self.preview_output.is_empty() {
                    format!("{}_tiny", src.trim_end_matches('/'))
                } else {
                    self.preview_output.clone()
                };
                self.preview_source = src;
                self.preview_output = out;
                self.show_preview_dialog = true;
            }
            AppAction::Index => {
                let scan = if self.index_scan_root.is_empty() {
                    let out_dir = if self.compress_output.is_empty() {
                        format!(
                            "{}/{}_C",
                            self.root.trim_end_matches('/'),
                            crate::utils::sorted_dirs::MP4
                        )
                    } else {
                        self.compress_output.clone()
                    };
                    out_dir
                } else {
                    self.index_scan_root.clone()
                };
                self.index_scan_root = scan.clone();
                if self.index_path.is_empty() {
                    let dir_name = std::path::Path::new(&scan)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    self.index_path = format!("{}/{}.b3", scan.trim_end_matches('/'), dir_name);
                }
                self.show_index_dialog = true;
            }
            _ => {
                self.start_action();
            }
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
                        ui.text_edit_singleline(&mut self.compress_source);

                        ui.label("Output directory:");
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
                                self.pipeline_pending = false;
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
                                self.show_compress_dialog = false;
                                if self.pipeline_pending {
                                    self.pipeline_pending = false;
                                    let out_dir = if self.compress_output.is_empty() {
                                        format!(
                                            "{}/{}_C",
                                            self.root.trim_end_matches('/'),
                                            crate::utils::sorted_dirs::MP4
                                        )
                                    } else {
                                        self.compress_output.clone()
                                    };
                                    let dir_name = std::path::Path::new(&out_dir)
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .to_string();
                                    self.index_scan_root = out_dir.clone();
                                    self.index_path = format!(
                                        "{}/{}.b3",
                                        out_dir.trim_end_matches('/'),
                                        dir_name
                                    );
                                    self.show_index_dialog = true;
                                } else {
                                    self.start_action();
                                }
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
                ui.text_edit_singleline(&mut self.preview_source);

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
                        ui.label("Scan directory (leave empty for root):");
                        ui.text_edit_singleline(&mut self.index_scan_root);

                        ui.label("Index file path (auto-created if missing):");
                        ui.text_edit_singleline(&mut self.index_path);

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
        self.process_messages();

        self.render_top_bar(ui);
        self.render_sidebar(ui);
        self.render_main(ui);
        self.render_compress_dialog(ui.ctx());
        self.render_preview_dialog(ui.ctx());
        self.render_index_dialog(ui.ctx());

        if self.running {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}
