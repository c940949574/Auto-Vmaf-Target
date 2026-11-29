use autovmaftarget::{
    EncoderInfo, FullReport, Meta, MetricSet, ModelInfo, Row, SearchConfig, default_preset,
    detect_encoders, detect_metrics, detect_models, find_ffmpeg, global_recommendation,
    has_libvmaf, preset_choices, probe_video, recommend_model, run_search, version_line,
};
use eframe::egui;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

enum Ev {
    Detected {
        ffmpeg_path: PathBuf,
        ffprobe_path: PathBuf,
        ffmpeg_ver: String,
        has_vmaf: bool,
        metrics: MetricSet,
        encoders: Vec<EncoderInfo>,
        models: Vec<ModelInfo>,
    },
    Log(String),
    Progress(f32),
    Done {
        rows: Vec<Row>,
        meta: Meta,
        cancelled: bool,
    },
    FullDone(Box<FullReport>),
    FullErr(String),
    Error(String),
}

struct App {
    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
    ffmpeg_ver: String,
    ffmpeg_has_vmaf: bool,
    encoders: Vec<EncoderInfo>,
    models: Vec<ModelInfo>,
    detecting: bool,
    video: Option<PathBuf>,
    meta: Option<Meta>,
    enc_idx: usize,
    model_idx: usize,
    threshold: f64,
    clip: f64,
    at_text: String,
    use_center: bool,
    preset: String,
    tune: String,
    max_iter: usize,
    parallel: usize,
    m_xpsnr: bool,
    m_psnr: bool,
    m_ssim: bool,
    /// 当前 ffmpeg 实际支持的附加指标
    metrics_avail: MetricSet,
    bitrate_min: u32,
    bitrate_max: u32,
    cancel: Arc<AtomicBool>,
    running: bool,
    progress: f32,
    log: Vec<String>,
    rows: Vec<Row>,
    full_kbps: u32,
    full_skip: u32,
    full_running: bool,
    full_report: Option<FullReport>,
    rx: Receiver<Ev>,
    tx: Sender<Ev>,
    /// 是否显示「编码器说明」窗口
    show_docs: bool,
}

/// 在资源管理器里定位文件。失败也不影响主流程。
fn reveal_in_explorer(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = std::process::Command::new("explorer").arg(arg).spawn();
    }
}

fn font_candidates() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Ok(windir) = std::env::var("WINDIR") {
        let dir = PathBuf::from(windir).join("Fonts");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut misans: Vec<PathBuf> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.to_ascii_lowercase().starts_with("misans"))
                        .unwrap_or(false)
                })
                .collect();
            misans.sort();
            v.extend(misans);
        }
        v.push(dir.join("msyh.ttc"));
        v.push(dir.join("simhei.ttf"));
        v.push(dir.join("simsun.ttc"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        v.push(PathBuf::from(local).join("Microsoft/Windows/Fonts/MiSans VF.ttf"));
    }
    v
}

fn setup_fonts(ctx: &egui::Context) {
    for p in font_candidates() {
        if let Ok(bytes) = std::fs::read(&p) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_owned(), egui::FontData::from_owned(bytes).into());
            if let Some(f) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                f.insert(0, "cjk".to_owned());
            }
            if let Some(f) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                f.push("cjk".to_owned());
            }
            ctx.set_fonts(fonts);
            break;
        }
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        let (tx, rx) = channel();
        let tx2 = tx.clone();
        std::thread::spawn(move || match find_ffmpeg(None) {
            Ok((ff, fp)) => {
                let ver = version_line(&ff);
                let has_vmaf = has_libvmaf(&ff);
                let encoders = detect_encoders(&ff);
                let models = detect_models(&ff);
                let metrics = detect_metrics(&ff);
                let _ = tx2.send(Ev::Detected {
                    ffmpeg_path: ff,
                    ffprobe_path: fp,
                    ffmpeg_ver: ver,
                    has_vmaf,
                    metrics,
                    encoders,
                    models,
                });
            }
            Err(e) => {
                let _ = tx2.send(Ev::Error(format!("找不到 ffmpeg: {e:#}")));
            }
        });

        Self {
            ffmpeg_path: PathBuf::new(),
            ffprobe_path: PathBuf::new(),
            ffmpeg_ver: String::new(),
            ffmpeg_has_vmaf: true,
            encoders: Vec::new(),
            models: Vec::new(),
            detecting: true,
            video: None,
            meta: None,
            enc_idx: 0,
            model_idx: 0,
            threshold: 90.0,
            clip: 15.0,
            at_text: "00:05:15".to_string(),
            use_center: true,
            preset: String::new(),
            tune: "hq".to_string(),
            max_iter: 7,
            parallel: 0,
            m_xpsnr: true,
            m_psnr: true,
            m_ssim: false,
            metrics_avail: MetricSet::NONE,
            bitrate_min: 0,
            bitrate_max: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            running: false,
            progress: 0.0,
            log: Vec::new(),
            rows: Vec::new(),
            full_kbps: 0,
            full_skip: 10,
            full_running: false,
            full_report: None,
            rx,
            show_docs: false,
            tx,
        }
    }

    fn pick_video(&mut self) {
        if self.detecting || self.ffprobe_path.as_os_str().is_empty() {
            self.log
                .push("ffmpeg 仍在检测中，请等顶部提示消失后再选择视频".into());
            return;
        }
        let Some(p) = rfd::FileDialog::new()
            .add_filter("视频", &["mp4", "mkv", "mov", "avi", "webm", "ts", "flv"])
            .pick_file()
        else {
            return;
        };
        match probe_video(&self.ffprobe_path, &p) {
            Ok(m) => {
                let rec = recommend_model(m.width, m.height, m.fps);
                if let Some(i) = self.models.iter().position(|x| x.usable && x.name == rec) {
                    self.model_idx = i;
                }
                self.log.push(format!(
                    "视频: {}x{} {:.2}fps {}，推荐模型 {}",
                    m.width,
                    m.height,
                    m.fps,
                    autovmaftarget::fmt_time(m.duration),
                    rec
                ));
                self.video = Some(p);
                self.meta = Some(m);
                self.rows.clear();
            }
            Err(e) => self.log.push(format!("读取视频失败: {e:#}")),
        }
    }

    /// 按当前界面状态组出配置；缺视频/编码器/模型时返回 None
    fn make_cfg(&self) -> Option<SearchConfig> {
        let video = self.video.clone()?;
        let enc = self.encoders.get(self.enc_idx).cloned()?;
        let model = self.models.get(self.model_idx).cloned()?;
        let at: Vec<String> = self
            .at_text
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Some(SearchConfig {
            input: video,
            ffmpeg: self.ffmpeg_path.clone(),
            ffprobe: self.ffprobe_path.clone(),
            at,
            center: self.use_center,
            clip: self.clip,
            threshold: self.threshold,
            model: model.name,
            codec: enc.name,
            preset: self.preset.clone(),
            tune: self.tune.clone(),
            bitrate_min: (self.bitrate_min > 0).then_some(self.bitrate_min),
            bitrate_max: (self.bitrate_max > 0).then_some(self.bitrate_max),
            max_iter: self.max_iter,
            parallel: self.parallel,
            metrics: MetricSet {
                xpsnr: self.m_xpsnr && self.metrics_avail.xpsnr,
                psnr: self.m_psnr && self.metrics_avail.psnr,
                ssim: self.m_ssim && self.metrics_avail.ssim,
            },
            cancel: Some(self.cancel.clone()),
        })
    }

    fn start(&mut self) {
        let Some(cfg) = self.make_cfg() else {
            self.log.push("先选择视频、可用编码器和模型".into());
            return;
        };

        self.cancel.store(false, Ordering::Relaxed);
        self.running = true;
        self.progress = 0.0;
        self.log.clear();
        self.rows.clear();

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let log_tx = tx.clone();
            let prog_tx = tx.clone();
            let res = run_search(
                &cfg,
                move |s| {
                    let _ = log_tx.send(Ev::Log(s.to_string()));
                },
                move |p| {
                    let _ = prog_tx.send(Ev::Progress(p));
                },
            );
            match res {
                Ok(o) => {
                    let _ = tx.send(Ev::Done {
                        rows: o.rows,
                        meta: o.meta,
                        cancelled: o.cancelled,
                    });
                }
                Err(e) => {
                    let _ = tx.send(Ev::Error(format!("{e:#}")));
                }
            }
        });
    }

    /// 用当前码率把整片压一遍，再测全片 VMAF/PSNR
    fn start_full(&mut self) {
        let Some(cfg) = self.make_cfg() else {
            self.log.push("先选择视频、可用编码器和模型".into());
            return;
        };
        let kbps = self.full_kbps;
        if kbps == 0 {
            self.log
                .push("整片码率为 0：先跑一次搜索，或手动填一个码率".into());
            return;
        }
        let skip = self.full_skip.max(1);
        let out = autovmaftarget::default_full_output(&cfg.input, &cfg.codec, kbps);
        if out.exists() {
            self.log
                .push(format!("输出已存在，拒绝覆盖：{}", out.display()));
            return;
        }
        self.full_running = true;
        self.full_report = None;
        self.log
            .push(format!("开始整片压缩：{kbps} kbps，输出 {}", out.display()));

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let log_tx = tx.clone();
            let logger = move |s: &str| {
                let _ = log_tx.send(Ev::Log(s.to_string()));
            };
            match autovmaftarget::full_verify(&cfg, kbps, &out, skip, &logger) {
                Ok(report) => {
                    let _ = tx.send(Ev::FullDone(Box::new(report)));
                }
                Err(e) => {
                    let _ = tx.send(Ev::FullErr(format!("{e:#}")));
                }
            }
        });
    }

    fn export_csv(&mut self) {
        if self.rows.is_empty() {
            self.log.push("没有结果可导出".into());
            return;
        }
        let Some(p) = rfd::FileDialog::new()
            .set_file_name("autovmaf_result.csv")
            .save_file()
        else {
            return;
        };
        let write = || -> std::io::Result<()> {
            let mut f = File::create(&p)?;
            writeln!(f, "{}", Row::csv_header())?;
            for r in &self.rows {
                writeln!(f, "{}", r.to_csv_line())?;
            }
            Ok(())
        };
        match write() {
            Ok(()) => self.log.push(format!("已导出: {}", p.display())),
            Err(e) => self.log.push(format!("导出失败: {e}")),
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Ev::Detected {
                    ffmpeg_path,
                    ffprobe_path,
                    ffmpeg_ver,
                    metrics,
                    has_vmaf,
                    encoders,
                    models,
                } => {
                    self.ffmpeg_path = ffmpeg_path;
                    self.ffprobe_path = ffprobe_path;
                    self.ffmpeg_ver = ffmpeg_ver;
                    self.ffmpeg_has_vmaf = has_vmaf;
                    self.metrics_avail = metrics;
                    self.m_xpsnr = self.m_xpsnr && metrics.xpsnr;
                    self.m_psnr = self.m_psnr && metrics.psnr;
                    self.m_ssim = self.m_ssim && metrics.ssim;
                    if !has_vmaf {
                        self.log.push(
                            "警告：当前 ffmpeg 构建不含 libvmaf 滤镜，VMAF 模型不可用".into(),
                        );
                    }
                    let usable_enc = encoders.iter().filter(|e| e.usable).count();
                    let usable_model = models.iter().filter(|m| m.usable).count();
                    self.encoders = encoders;
                    self.models = models;
                    self.enc_idx = self
                        .encoders
                        .iter()
                        .position(|e| e.usable && e.name == "av1_nvenc")
                        .or_else(|| self.encoders.iter().position(|e| e.usable))
                        .unwrap_or(0);
                    // preset 跟随编码器切换，避免把 NVENC 的 p6 塞给 libx264
                    if let Some(e) = self.encoders.get(self.enc_idx) {
                        self.preset = default_preset(&e.name).to_string();
                    }
                    self.model_idx = self
                        .models
                        .iter()
                        .position(|m| m.usable && m.name == "vmaf_v1.0.16_3d0h")
                        .or_else(|| self.models.iter().position(|m| m.usable))
                        .unwrap_or(0);
                    self.detecting = false;
                    self.log.push(format!(
                        "检测完成：{} 个编码器（{} 个可用），{} 个 VMAF 模型（{} 可用）",
                        self.encoders.len(),
                        usable_enc,
                        self.models.len(),
                        usable_model
                    ));
                }
                Ev::Log(s) => self.log.push(s),
                Ev::Progress(p) => self.progress = p,
                Ev::Done {
                    rows,
                    meta,
                    cancelled,
                } => {
                    self.meta = Some(meta);
                    self.rows = rows;
                    self.running = false;
                    // 整片压缩的默认码率跟着建议值走，用户可以再改
                    if let Some(best) = global_recommendation(&self.rows) {
                        self.full_kbps = best;
                    }
                    if cancelled {
                        self.log.push("已停止搜索，保留已完成结果".into());
                    } else {
                        self.progress = 1.0;
                    }
                }
                Ev::FullDone(report) => {
                    self.full_running = false;
                    self.log.push(report.summary());
                    self.full_report = Some(*report);
                }
                Ev::FullErr(e) => {
                    self.full_running = false;
                    self.log.push(format!("整片压缩失败: {e}"));
                }
                Ev::Error(e) => {
                    self.log.push(format!("错误: {e}"));
                    self.running = false;
                    self.detecting = false;
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        if self.detecting || self.running || self.full_running {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("AutoVmafTarget");
                ui.separator();
                if self.detecting {
                    ui.spinner();
                    ui.label("正在检测本机硬件编码器与 VMAF 模型…");
                } else {
                    ui.label(egui::RichText::new(&self.ffmpeg_ver).small().weak());
                    if !self.ffmpeg_has_vmaf {
                        ui.colored_label(egui::Color32::RED, "此 ffmpeg 不带 libvmaf");
                    }
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.detecting, egui::Button::new("选择视频…"))
                    .clicked()
                {
                    self.pick_video();
                }
                ui.label(
                    self.video
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "未选择".into()),
                );
            });
            if let Some(m) = &self.meta {
                let mut line = format!(
                    "{}x{} · {:.2}fps · {}",
                    m.width,
                    m.height,
                    m.fps,
                    autovmaftarget::fmt_time(m.duration)
                );
                match m.bitrate_kbps {
                    Some(b) => line.push_str(&format!(
                        " · 原片 {:.1} Mbps → 自动上限 {} kbps",
                        b as f64 / 1000.0,
                        autovmaftarget::auto_cap_kbps(m)
                    )),
                    None => line.push_str(" · 原片码率未知，上限退回阶梯最高档"),
                }
                ui.label(line);
            }

            ui.separator();

            ui.horizontal(|ui| {
                ui.label("编码器");
                let current = self
                    .encoders
                    .get(self.enc_idx)
                    .map(|e| {
                        if e.usable {
                            e.label.clone()
                        } else {
                            format!("{}（不可用）", e.label)
                        }
                    })
                    .unwrap_or_else(|| "—".into());
                // 弹层高度按「按钮下方还剩多少空间」算，窗口再小也不会被底边裁掉
                let screen = ui.ctx().screen_rect();
                let combo_w = (screen.width() * 0.26).clamp(200.0, 340.0);
                let popup_h =
                    (screen.bottom() - ui.next_widget_position().y - 44.0).clamp(120.0, 360.0);
                let mut new_idx = None;
                egui::ComboBox::from_id_salt("enc")
                    .width(combo_w)
                    .height(popup_h)
                    .truncate()
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        // 弹层高度依赖上一帧尺寸：按实际条目数给最小高度（条目多时封顶到可用高度），
                        // 既不会只露出两三行，也不会在条目少时留一片空白
                        let content_h = self.encoders.len() as f32 * 24.0;
                        ui.set_min_height(content_h.min(popup_h - 12.0));
                        ui.ctx().request_repaint();
                        for (i, e) in self.encoders.iter().enumerate() {
                            let text = if e.usable {
                                e.label.clone()
                            } else {
                                format!("{}（不可用）", e.label)
                            };
                            let resp = ui.add_enabled(
                                e.usable,
                                egui::SelectableLabel::new(self.enc_idx == i, text),
                            );
                            let resp = if e.note.is_empty() {
                                resp
                            } else {
                                resp.on_hover_text(&e.note)
                            };
                            if resp.clicked() {
                                new_idx = Some(i);
                            }
                        }
                    });
                if let Some(i) = new_idx {
                    self.enc_idx = i;
                    if let Some(e) = self.encoders.get(i) {
                        let d = default_preset(&e.name);
                        self.preset = d.to_string();
                        self.log.push(format!(
                            "编码器切换为 {}，preset 重置为 {}",
                            e.name,
                            if d.is_empty() {
                                "（该编码器无 preset）"
                            } else {
                                d
                            }
                        ));
                    }
                }
                if ui
                    .button("说明")
                    .on_hover_text("查看每个编码器的用途、preset 语义与限制")
                    .clicked()
                {
                    self.show_docs = true;
                }
            });

            ui.horizontal(|ui| {
                ui.label("目标 VMAF");
                ui.add(
                    egui::DragValue::new(&mut self.threshold)
                        .range(50.0..=100.0)
                        .speed(0.1),
                );
                ui.separator();
                ui.label("模型");
                let current = self
                    .models
                    .get(self.model_idx)
                    .map(|m| {
                        if m.usable {
                            m.name.clone()
                        } else {
                            format!("{}（不可用）", m.name)
                        }
                    })
                    .unwrap_or_else(|| "—".into());
                let screen = ui.ctx().screen_rect();
                let combo_w = (screen.width() * 0.22).clamp(190.0, 300.0);
                let popup_h =
                    (screen.bottom() - ui.next_widget_position().y - 44.0).clamp(110.0, 220.0);
                let mut new_idx = None;
                egui::ComboBox::from_id_salt("model")
                    .width(combo_w)
                    .height(popup_h)
                    .truncate()
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        let content_h = self.models.len() as f32 * 24.0;
                        ui.set_min_height(content_h.min(popup_h - 12.0));
                        ui.ctx().request_repaint();
                        for (i, m) in self.models.iter().enumerate() {
                            let text = if m.usable {
                                m.name.clone()
                            } else {
                                format!("{}（不可用）", m.name)
                            };
                            let resp = ui.add_enabled(
                                m.usable,
                                egui::SelectableLabel::new(self.model_idx == i, text),
                            );
                            let resp = if m.note.is_empty() {
                                resp
                            } else {
                                resp.on_hover_text(&m.note)
                            };
                            if resp.clicked() {
                                new_idx = Some(i);
                            }
                        }
                    });
                if let Some(i) = new_idx {
                    self.model_idx = i;
                }
                if ui.button("按视频推荐").clicked() {
                    if let Some(m) = &self.meta {
                        let rec = recommend_model(m.width, m.height, m.fps);
                        if let Some(i) = self.models.iter().position(|x| x.usable && x.name == rec)
                        {
                            self.model_idx = i;
                            self.log.push(format!("已按视频推荐模型: {rec}"));
                        } else {
                            self.log
                                .push(format!("推荐模型 {rec} 不可用，保持当前选择"));
                        }
                    } else {
                        self.log.push("先选择视频再推荐模型".into());
                    }
                }
            });

            egui::CollapsingHeader::new("高级参数").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("片段长度(s)");
                    ui.add(
                        egui::DragValue::new(&mut self.clip)
                            .range(2.0..=60.0)
                            .speed(0.5),
                    );
                    ui.label("采样起点(逗号分隔)");
                    ui.text_edit_singleline(&mut self.at_text);
                    ui.checkbox(&mut self.use_center, "追加视频正中片段");
                });
                ui.horizontal(|ui| {
                    let codec = self
                        .encoders
                        .get(self.enc_idx)
                        .map(|e| e.name.clone())
                        .unwrap_or_default();
                    let choices = preset_choices(&codec);
                    ui.label("preset");
                    if choices.is_empty() {
                        ui.text_edit_singleline(&mut self.preset);
                        ui.label("(该编码器无预设参数)");
                    } else {
                        if self.preset.is_empty() {
                            self.preset = default_preset(&codec).to_string();
                        }
                        let cur = self.preset.clone();
                        egui::ComboBox::from_id_salt("preset")
                            .selected_text(cur.clone())
                            .show_ui(ui, |ui| {
                                for c in choices {
                                    if ui
                                        .add(egui::SelectableLabel::new(self.preset == *c, *c))
                                        .clicked()
                                    {
                                        self.preset = c.to_string();
                                    }
                                }
                            });
                        if ui
                            .button("默认")
                            .on_hover_text("恢复该编码器的默认 preset")
                            .clicked()
                        {
                            self.preset = default_preset(&codec).to_string();
                        }
                    }
                    if codec.ends_with("nvenc") {
                        ui.label("tune");
                        ui.text_edit_singleline(&mut self.tune);
                    }
                    ui.label("二分次数");
                    ui.add(egui::DragValue::new(&mut self.max_iter).range(1..=12));
                });
                ui.horizontal(|ui| {
                    let is_sw = self
                        .encoders
                        .get(self.enc_idx)
                        .map(|e| e.kind == autovmaftarget::EncoderKind::Software)
                        .unwrap_or(false);
                    ui.label("并行度");
                    ui.add_enabled(
                        is_sw,
                        egui::DragValue::new(&mut self.parallel).range(0..=16),
                    );
                    ui.label(if is_sw {
                        "0 = 自动（仅 CPU 编码生效）"
                    } else {
                        "硬件编码固定串行"
                    });
                });
                ui.horizontal(|ui| {
                    ui.label("附加指标");
                    ui.add_enabled(
                        self.metrics_avail.psnr,
                        egui::Checkbox::new(&mut self.m_psnr, "PSNR"),
                    )
                    .on_disabled_hover_text("该 ffmpeg 的 libvmaf 不带 psnr 特征");
                    ui.add_enabled(
                        self.metrics_avail.ssim,
                        egui::Checkbox::new(&mut self.m_ssim, "SSIM"),
                    )
                    .on_disabled_hover_text("该 ffmpeg 不带 ssim 滤镜");
                    ui.add_enabled(
                        self.metrics_avail.xpsnr,
                        egui::Checkbox::new(&mut self.m_xpsnr, "XPSNR"),
                    )
                    .on_disabled_hover_text("该 ffmpeg 不带 xpsnr 滤镜");
                    ui.label("（只记录，不参与二分；都在同一趟解码里算）");
                });
                ui.horizontal(|ui| {
                    ui.label("码率下限 kbps");
                    ui.add(egui::DragValue::new(&mut self.bitrate_min).range(0..=200000));
                    ui.label("上限 kbps");
                    ui.add(egui::DragValue::new(&mut self.bitrate_max).range(0..=200000));
                    let hint = match &self.meta {
                        Some(m) => format!(
                            "0 = 自动（原片 75% ≈ {} kbps）",
                            autovmaftarget::auto_cap_kbps(m)
                        ),
                        None => "0 = 自动（原片码率的 75%）".to_string(),
                    };
                    ui.label(hint);
                });
            });

            ui.separator();

            ui.horizontal(|ui| {
                let can_start = !self.running
                    && !self.detecting
                    && self.video.is_some()
                    && !self.encoders.is_empty();
                if ui
                    .add_enabled(can_start, egui::Button::new("开始搜索"))
                    .clicked()
                {
                    self.start();
                }
                if ui
                    .add_enabled(!self.rows.is_empty(), egui::Button::new("导出 CSV"))
                    .clicked()
                {
                    self.export_csv();
                }
                if self.running && ui.button("停止").clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.log
                        .push("正在停止…（当前编码/比对会跑完再退出）".into());
                }
                if self.running {
                    ui.spinner();
                    ui.label("搜索中…");
                }
            });

            if self.running || self.progress > 0.0 {
                ui.add(egui::ProgressBar::new(self.progress).show_percentage());
            }

            ui.separator();
            ui.label("结果");
            let mut pending_full = false;
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .id_salt("results")
                .show(ui, |ui| {
                    if self.rows.is_empty() {
                        ui.weak("暂无结果");
                    } else {
                        egui::Grid::new("result_grid").striped(true).show(ui, |ui| {
                            ui.strong("片段");
                            ui.strong("起点");
                            ui.strong("码率 kbps");
                            ui.strong("VMAF");
                            ui.strong("PSNR");
                            ui.strong("SSIM");
                            ui.strong("XPSNR");
                            ui.strong("状态");
                            ui.end_row();
                            for r in &self.rows {
                                ui.label(&r.label);
                                ui.label(autovmaftarget::fmt_time(r.start));
                                ui.label(r.kbps.to_string());
                                ui.label(format!("{:.3}", r.vmaf));
                                match r.psnr {
                                    Some(x) => ui.label(format!("{x:.2}")),
                                    None => ui.weak("—"),
                                };
                                match r.ssim {
                                    Some(x) => ui.label(format!("{x:.4}")),
                                    None => ui.weak("—"),
                                };
                                match r.xpsnr {
                                    Some(x) => ui.label(format!("{x:.2}")),
                                    None => ui.weak("—"),
                                };
                                ui.label(if r.pass { "达标" } else { "未达标" });
                                ui.end_row();
                            }
                        });
                        if let Some(best) = global_recommendation(&self.rows) {
                            ui.label(
                                egui::RichText::new(format!("全局建议码率: {best} kbps")).strong(),
                            );
                        }
                        if let Some(warn) = autovmaftarget::recommendation_caveat(&self.rows) {
                            ui.label(
                                egui::RichText::new(warn)
                                    .small()
                                    .color(egui::Color32::from_rgb(220, 150, 40)),
                            );
                        }

                        ui.separator();
                        ui.label("整片压缩（按建议码率压全片，再测全片 VMAF/PSNR）");
                        let can_full = !self.running && !self.full_running && !self.rows.is_empty();
                        let mut do_full = false;
                        ui.horizontal(|ui| {
                            ui.label("码率");
                            ui.add(
                                egui::DragValue::new(&mut self.full_kbps)
                                    .range(0..=200000)
                                    .suffix(" kbps"),
                            );
                            ui.label("抽样");
                            ui.add(
                                egui::DragValue::new(&mut self.full_skip)
                                    .range(1..=60)
                                    .suffix(" 帧取 1"),
                            );
                            if ui
                                .add_enabled(can_full, egui::Button::new("整片压缩并测量"))
                                .on_disabled_hover_text("先跑一次搜索出结果，且当前没有任务在跑")
                                .clicked()
                            {
                                do_full = true;
                            }
                            if self.full_running {
                                ui.spinner();
                                ui.label("压缩 + 测量中…");
                            }
                        });
                        if let Some(r) = &self.full_report {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(r.summary()).small().strong());
                                if ui.small_button("打开所在文件夹").clicked() {
                                    reveal_in_explorer(&r.output);
                                }
                            });
                            ui.label(
                                egui::RichText::new(r.output.display().to_string())
                                    .small()
                                    .weak(),
                            );
                        }
                        if do_full {
                            pending_full = true;
                        }
                    }
                });
            if pending_full {
                self.start_full();
            }

            ui.separator();
            ui.label("日志");
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .stick_to_bottom(true)
                .id_salt("log")
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
        });

        self.docs_window(ctx);
    }
}

impl App {
    /// 编码器说明窗口：列出当前探测到的每个编码器，附用途/preset 语义/码控/优缺点/文档链接。
    fn docs_window(&mut self, ctx: &egui::Context) {
        if !self.show_docs {
            return;
        }
        let mut open = true;
        egui::Window::new("编码器说明")
            .open(&mut open)
            .default_width(620.0)
            .default_height(520.0)
            .resizable(true)
            .vscroll(false)
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("灰字为型号，右侧链接指向 ffmpeg wiki / 官方文档")
                        .small()
                        .weak(),
                );
                ui.separator();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let mut shown = 0;
                        for e in &self.encoders {
                            let Some(doc) = autovmaftarget::encoder_doc(&e.name) else {
                                continue;
                            };
                            shown += 1;
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.strong(&e.label);
                                ui.weak(&e.name);
                                if !e.usable {
                                    ui.colored_label(egui::Color32::GRAY, "不可用");
                                }
                                ui.hyperlink_to("文档", doc.url);
                            });
                            ui.label(doc.summary);
                            ui.label(format!("preset：{}", doc.preset));
                            ui.label(format!("码控：{}", doc.rate));
                            ui.label(format!("优点：{}", doc.pros));
                            ui.label(format!("限制：{}", doc.cons));
                            ui.separator();
                        }
                        if shown == 0 {
                            ui.weak("尚未检测到编码器");
                        }
                    });
            });
        self.show_docs = open;
    }
}

fn main() -> eframe::Result<()> {
    let icon = egui::IconData {
        rgba: include_bytes!("../../assets/icon_128.rgba").to_vec(),
        width: 128,
        height: 128,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 820.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(icon)
            .with_resizable(true),
        ..Default::default()
    };
    eframe::run_native(
        "AutoVmafTarget",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
