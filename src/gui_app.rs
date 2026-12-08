use crate::theme::{
    Theme, apply_style, follows_system, read_system_dark, theme_dark_for, theme_mode_label,
};
use crate::{
    EncodeProgress, EncoderInfo, FullReport, Meta, MetricSet, ModelInfo, Row, SearchConfig,
    TargetMetric, auto_cap_kbps, codec_tag, default_full_output_in, default_preset,
    detect_encoders, detect_metrics, detect_models, encode_full, full_measure_only,
    global_recommendation, has_libvmaf, kbps_from_output_name, optimal_encode_params,
    preset_choices, probe_video, recommend_model, run_search, version_line,
};
use eframe::egui;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// 界面缩放档位（顶部菜单里列的）
const ZOOM_STEPS: [f32; 7] = [0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 2.0];
/// 快捷键 / 菜单按钮的单步幅度
const ZOOM_STEP: f32 = 0.1;

pub enum Ev {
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
    /// 整片压缩完成，附成品路径
    FullEncoded(PathBuf),
    /// 压缩进度：百分比 + 实时码率 + 速度
    EncodeProgress(EncodeProgress),
    /// 整片测量完成
    FullMeasured(Box<FullReport>),
    FullErr(String),
    /// 音频分析完成（推荐码率 + 特征摘要）
    AudioAnalyzed {
        rec: crate::audio::AudioRecommendation,
        summary: String,
    },
    /// 音频压缩完成
    AudioEncoded(PathBuf),
    Error(String),
}

/// 只存用户可改的设置；运行时状态（纹理、通道、进度、结果、临时成品）不进存储。
const PREFS_KEY: &str = "autovmaf_target_prefs";

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct GuiPrefs {
    codec: String,
    model: String,
    threshold: f64,
    ssim_threshold: f64,
    /// VMAF 下浮容差：实测低于目标多少仍算达标
    #[serde(default = "default_vmaf_tol_down")]
    vmaf_tol_down: f64,
    /// VMAF 上浮容差：实测高于目标多少可直接定案
    #[serde(default = "default_vmaf_tol_up")]
    vmaf_tol_up: f64,
    target: String,
    preset: String,
    tune: String,
    /// 用户自定义 ffmpeg 编码参数（原始字符串，使用时再拆）
    ffmpeg_extra: String,
    /// 搜索算法：true = 率失真曲线逼近（默认）；false = 原二分
    use_curve: bool,
    clip_skip: u32,
    clip: f64,
    at_text: String,
    use_center: bool,
    random_clips: usize,
    seed: u64,
    max_iter: usize,
    parallel: usize,
    m_xpsnr: bool,
    m_psnr: bool,
    m_ssim: bool,
    bitrate_min: u32,
    bitrate_max: u32,
    /// 码率上限表达式（新），优先于 bitrate_max；空串时从旧字段迁移
    bitrate_max_expr: String,
    full_skip: u32,
    /// 全片测量起始时间（秒）；0 = 从头
    #[serde(default = "default_full_measure_start")]
    full_measure_start: f64,
    /// 全片测量时长上限（秒）；0 = 整片全测
    #[serde(default = "default_full_measure_sec")]
    full_measure_sec: f64,
    full_keep: bool,
    /// 暂存根目录（压缩中间成品/wav/测量工作目录）；空 = exe 旁 VideoTemp
    #[serde(default)]
    temp_dir: String,
    auto_full: bool,
    /// 旧配置文件没有这个字段，缺省按「开」处理
    #[serde(default = "default_cap_fallback")]
    cap_fallback: bool,
    auto_measure: bool,
    full_out_dir: Option<PathBuf>,
    audio_target: String,
    audio_seconds: f64,
    audio_force_kbps: u32,
    skip_audio_eval: bool,
    audio_manual: bool,
    audio_video_mux: bool,
    audio_video_kbps: u32,
    keep_partial: bool,
    /// 主题：system（跟随系统）/ light / dark
    #[serde(default = "default_theme_mode")]
    theme_mode: String,
    /// 界面缩放倍率：1.0 = 100%，限制在 0.7~2.0
    #[serde(default = "default_ui_zoom")]
    ui_zoom: f32,
}

fn default_theme_mode() -> String {
    "system".into()
}

fn default_ui_zoom() -> f32 {
    1.0
}

fn default_vmaf_tol_down() -> f64 {
    crate::DEFAULT_VMAF_TOL_DOWN
}
fn default_vmaf_tol_up() -> f64 {
    crate::DEFAULT_VMAF_TOL_UP
}
fn default_cap_fallback() -> bool {
    true
}
fn default_full_measure_sec() -> f64 {
    600.0
}
fn default_full_measure_start() -> f64 {
    0.0
}

/// 压缩进度文案：已用（剩余）/ 预计总时长。
///
/// 按已用时与当前进度线性外推。进度 ≤ 1% 时先不估算——前 1% 的线性外推误差太大，
/// 报个假数字反而误导。进度溢出（>100%）时剩余按 0 处理，不出现负数。
pub(crate) fn encode_eta_text(elapsed: f64, pct: f64) -> String {
    let elapsed = elapsed.max(0.0);
    if pct > 0.01 {
        let total = elapsed / pct;
        let remain = (total - elapsed).max(0.0);
        format!(
            "已用 {}（剩 {}）/ 预计 {}",
            crate::fmt_time(elapsed),
            crate::fmt_time(remain),
            crate::fmt_time(total)
        )
    } else {
        format!("已用 {}（估算中…）", crate::fmt_time(elapsed))
    }
}

#[cfg(test)]
mod eta_tests {
    use super::encode_eta_text;

    #[test]
    fn test_eta_estimation() {
        // 已用 60 秒、进度 50% → 总 120 秒，剩 60 秒
        assert_eq!(
            encode_eta_text(60.0, 0.5),
            "已用 00:01:00（剩 00:01:00）/ 预计 00:02:00"
        );
        // 超过 1 小时要进位到 hh
        let text = encode_eta_text(3600.0, 0.5);
        assert!(text.contains("已用 01:00:00"), "{text}");
        assert!(text.contains("预计 02:00:00"), "{text}");
    }

    #[test]
    fn test_eta_edges() {
        // 进度 ≤ 1% 只报已用，不给假数字
        assert_eq!(encode_eta_text(3.0, 0.0), "已用 00:00:03（估算中…）");
        assert_eq!(encode_eta_text(3.0, 0.01), "已用 00:00:03（估算中…）");
        assert_eq!(
            encode_eta_text(3.0, 0.02),
            "已用 00:00:03（剩 00:02:27）/ 预计 00:02:30"
        );
        // 进度 >100% 时剩余不能为负
        let text = encode_eta_text(100.0, 1.2);
        assert!(text.contains("剩 00:00:00"), "溢出时剩余应为 0: {text}");
        // 负的已用时间按 0 处理
        assert_eq!(encode_eta_text(-5.0, 0.0), "已用 00:00:00（估算中…）");
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::stamp_now;

    #[test]
    fn stamp_shape() {
        let s = stamp_now();
        // yyyyMMdd-mmss = 8 位日期 + '-' + 4 位时分
        assert_eq!(s.len(), 13, "时间戳格式异常: {s}");
        assert_eq!(s.as_bytes()[8], b'-');
        let date = &s[..8];
        let time = &s[9..];
        assert!(date.chars().all(|c| c.is_ascii_digit()));
        assert!(time.chars().all(|c| c.is_ascii_digit()));
        let mm: u32 = date[4..6].parse().unwrap();
        let dd: u32 = date[6..8].parse().unwrap();
        let hh: u32 = time[..2].parse().unwrap();
        let mi: u32 = time[2..].parse().unwrap();
        assert!((1..=12).contains(&mm), "月份异常: {mm}");
        assert!((1..=31).contains(&dd), "日期异常: {dd}");
        assert!(hh < 24, "小时异常: {hh}");
        assert!(mi < 60, "分钟异常: {mi}");
    }
}

/// 本地时间的 yyyyMMdd-mmss（Windows 用 GetLocalTime 拿真实本地时区，零依赖）
fn stamp_now() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct SysTime {
            w_year: u16,
            w_month: u16,
            w_day_of_week: u16,
            w_day: u16,
            w_hour: u16,
            w_minute: u16,
            w_second: u16,
            w_milliseconds: u16,
        }
        unsafe extern "system" {
            fn GetLocalTime(st: *mut SysTime);
        }
        let mut st = SysTime::default();
        unsafe { GetLocalTime(&mut st) };
        format!(
            "{:04}{:02}{:02}-{:02}{:02}",
            st.w_year, st.w_month, st.w_day, st.w_hour, st.w_minute
        )
    }
    #[cfg(not(windows))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let hour = rem / 3600;
        let minute = (rem % 3600) / 60;
        let z = days + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let mut y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        y += if m <= 2 { 1 } else { 0 };
        format!("{y:04}{m:02}{d:02}-{hour:02}{minute:02}")
    }
}

/// 没有达标片段时，在源视频所在目录写一条 errorlog：
/// 文件名 = 父目录名_yyyyMMdd-mmss.log
fn write_cap_fallback_errorlog(video: &std::path::Path, cap: u32, rows: &[Row]) -> Option<PathBuf> {
    let parent_name = video
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    let dir = video.parent().unwrap_or_else(|| std::path::Path::new("."));
    let path = dir.join(format!("{parent_name}_{}.log", stamp_now()));
    let mut body = format!(
        "ERROR: 没有达标片段，按搜索上限 {cap} kbps 压缩（结果必然未达标）\r\n\
         视频: {}\r\n\
         时间: {}\r\n",
        video.display(),
        stamp_now(),
    );
    for r in rows {
        body.push_str(&format!(
            "  片段 {} {} kbps 未达标 (VMAF {:.2})\r\n",
            r.label, r.kbps, r.vmaf
        ));
    }
    match std::fs::write(&path, body) {
        Ok(()) => Some(path),
        Err(_) => None,
    }
}

impl Default for GuiPrefs {
    fn default() -> Self {
        Self {
            codec: String::new(),
            model: String::new(),
            threshold: 90.0,
            ssim_threshold: 95.0,
            vmaf_tol_down: crate::DEFAULT_VMAF_TOL_DOWN,
            vmaf_tol_up: crate::DEFAULT_VMAF_TOL_UP,
            target: "vmaf".into(),
            preset: String::new(),
            tune: "hq".into(),
            ffmpeg_extra: String::new(),
            use_curve: true,
            clip_skip: 1,
            clip: 15.0,
            at_text: "00:05:15".into(),
            use_center: true,
            random_clips: 0,
            seed: 1,
            max_iter: 7,
            parallel: 0,
            m_xpsnr: false,
            m_psnr: true,
            m_ssim: true,
            bitrate_min: 0,
            bitrate_max: 0,
            bitrate_max_expr: String::new(),
            full_skip: 10,
            full_measure_start: 0.0,
            full_measure_sec: 600.0,
            full_keep: true,
            temp_dir: String::new(),
            auto_full: false,
            cap_fallback: true,
            auto_measure: false,
            full_out_dir: None,
            audio_target: "both".into(),
            audio_seconds: 30.0,
            audio_force_kbps: 75,
            skip_audio_eval: false,
            audio_manual: false,
            audio_video_mux: true,
            audio_video_kbps: 0,
            keep_partial: false,
            theme_mode: default_theme_mode(),
            ui_zoom: 1.0,
        }
    }
}

impl GuiPrefs {
    fn from_app(app: &App) -> Self {
        Self {
            codec: app
                .encoders
                .get(app.enc_idx)
                .map(|e| e.name.clone())
                .unwrap_or_default(),
            model: app
                .models
                .get(app.model_idx)
                .map(|m| m.name.clone())
                .unwrap_or_default(),
            threshold: app.threshold,
            ssim_threshold: app.ssim_threshold,
            vmaf_tol_down: app.vmaf_tol_down,
            vmaf_tol_up: app.vmaf_tol_up,
            target: target_key(app.target).into(),
            preset: app.preset.clone(),
            tune: app.tune.clone(),
            ffmpeg_extra: app.ffmpeg_extra.clone(),
            use_curve: app.use_curve,
            clip_skip: app.clip_skip,
            clip: app.clip,
            at_text: app.at_text.clone(),
            use_center: app.use_center,
            random_clips: app.random_clips,
            seed: app.seed,
            max_iter: app.max_iter,
            parallel: app.parallel,
            m_xpsnr: app.m_xpsnr,
            m_psnr: app.m_psnr,
            m_ssim: app.m_ssim,
            bitrate_min: app.bitrate_min,
            bitrate_max: app.bitrate_max_expr.parse::<u32>().unwrap_or(0),
            bitrate_max_expr: app.bitrate_max_expr.clone(),
            full_skip: app.full_skip,
            full_measure_start: app.full_measure_start,
            full_measure_sec: app.full_measure_sec,
            full_keep: app.full_keep,
            temp_dir: app.temp_dir.clone(),
            auto_full: app.auto_full,
            cap_fallback: app.cap_fallback,
            auto_measure: app.auto_measure,
            full_out_dir: app.full_out_dir.clone(),
            audio_target: audio_target_key(app.audio_target).into(),
            audio_seconds: app.audio_seconds,
            audio_force_kbps: app.audio_force_kbps,
            skip_audio_eval: app.skip_audio_eval,
            audio_manual: app.audio_manual,
            audio_video_mux: app.audio_video_mux,
            audio_video_kbps: app.audio_video_kbps,
            keep_partial: app.keep_partial,
            theme_mode: app.theme_mode.clone(),
            ui_zoom: app.ui_zoom,
        }
    }
}

impl GuiPrefs {
    /// 设置文件里手工改出的坏值不能直接进 UI / ffmpeg 参数。
    fn sanitized(mut self) -> Self {
        if !self.threshold.is_finite() {
            self.threshold = 90.0;
        }
        if !self.ssim_threshold.is_finite() {
            self.ssim_threshold = 95.0;
        }
        if !self.clip.is_finite() {
            self.clip = 15.0;
        }
        if !self.audio_seconds.is_finite() {
            self.audio_seconds = 30.0;
        }
        self.threshold = self.threshold.clamp(50.0, 100.0);
        self.ssim_threshold = self.ssim_threshold.clamp(50.0, 100.0);
        if !self.vmaf_tol_down.is_finite() {
            self.vmaf_tol_down = crate::DEFAULT_VMAF_TOL_DOWN;
        }
        if !self.vmaf_tol_up.is_finite() {
            self.vmaf_tol_up = crate::DEFAULT_VMAF_TOL_UP;
        }
        self.vmaf_tol_down = self.vmaf_tol_down.clamp(0.0, 5.0);
        self.vmaf_tol_up = self.vmaf_tol_up.clamp(0.0, 5.0);
        self.clip = self.clip.clamp(2.0, 60.0);
        self.clip_skip = self.clip_skip.clamp(1, 60);
        self.max_iter = self.max_iter.clamp(1, 30);
        self.full_skip = self.full_skip.clamp(1, 60);
        self.full_measure_start = self.full_measure_start.clamp(0.0, 86_400.0);
        self.full_measure_sec = self.full_measure_sec.clamp(0.0, 86_400.0);
        self.random_clips = self.random_clips.min(100);
        self.audio_seconds = self.audio_seconds.clamp(5.0, 120.0);
        if self.audio_force_kbps == 0 {
            self.audio_force_kbps = 75;
        }
        if self.at_text.trim().is_empty() {
            self.at_text = "00:05:15".into();
        }
        if self.tune.trim().is_empty() {
            self.tune = "hq".into();
        }
        if !matches!(self.theme_mode.as_str(), "system" | "light" | "dark") {
            self.theme_mode = default_theme_mode();
        }
        if !self.ui_zoom.is_finite() {
            self.ui_zoom = 1.0;
        }
        self.ui_zoom = App::clamp_zoom(self.ui_zoom);
        self
    }
}

fn target_key(t: TargetMetric) -> &'static str {
    match t {
        TargetMetric::Vmaf => "vmaf",
        TargetMetric::Ssim => "ssim",
        TargetMetric::Both => "both",
    }
}

fn parse_target_key(s: &str) -> TargetMetric {
    match s {
        "ssim" => TargetMetric::Ssim,
        "both" => TargetMetric::Both,
        _ => TargetMetric::Vmaf,
    }
}

fn audio_target_key(t: crate::audio::AudioTarget) -> &'static str {
    use crate::audio::AudioTarget;
    match t {
        AudioTarget::Audio => "audio",
        AudioTarget::Video => "video",
        AudioTarget::Both => "both",
    }
}

fn parse_audio_target_key(s: &str) -> crate::audio::AudioTarget {
    use crate::audio::AudioTarget;
    match s {
        "audio" => AudioTarget::Audio,
        "video" => AudioTarget::Video,
        _ => AudioTarget::Both,
    }
}

/// 启动前读取上次保存的界面缩放：窗口初始尺寸要用，而这时 App 还没构造。
pub fn load_ui_zoom() -> f32 {
    std::fs::read_to_string(platform::prefs_path())
        .ok()
        .and_then(|s| serde_json::from_str::<GuiPrefs>(&s).ok())
        .map(|p| p.sanitized().ui_zoom)
        .unwrap_or(1.0)
}

pub struct App {
    /// 顶部 logo 的原始 RGBA 纹理（直接由像素创建，不经过图片解码器）
    logo: Option<egui::TextureHandle>,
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
    /// SSIM 达标线，按 SSIM×100 计（默认 95 = 0.9500）
    ssim_threshold: f64,
    /// VMAF 下浮容差：实测比目标低多少仍算达标
    vmaf_tol_down: f64,
    /// VMAF 上浮容差：实测比目标高多少以内直接定案
    vmaf_tol_up: f64,
    /// 二分判定指标：VMAF / SSIM / 两者取低
    target: TargetMetric,
    /// 片段测量抽样：每 N 帧取 1 帧
    clip_skip: u32,
    clip: f64,
    at_text: String,
    use_center: bool,
    /// 随机片段数（0 = 关闭，用 at_text + 正中）
    random_clips: usize,
    seed: u64,
    preset: String,
    tune: String,
    /// 自定义 ffmpeg 编码参数（原始字符串）
    ffmpeg_extra: String,
    /// 搜索算法：true = 率失真曲线逼近（默认）；false = 原二分
    use_curve: bool,
    max_iter: usize,
    parallel: usize,
    m_xpsnr: bool,
    m_psnr: bool,
    m_ssim: bool,
    /// 当前 ffmpeg 实际支持的附加指标
    metrics_avail: MetricSet,
    bitrate_min: u32,
    /// 码率上限表达式：空/0/auto=自动原片75%；50% 或 0.5=原片的50%；8000=8000kbps
    bitrate_max_expr: String,
    cancel: Arc<AtomicBool>,
    running: bool,
    progress: f32,
    log: Vec<String>,
    rows: Vec<Row>,
    full_kbps: u32,
    full_skip: u32,
    /// 全片测量起始时间（秒）；0 = 从头
    full_measure_start: f64,
    /// 全片测量时长上限（秒）；0 = 整片全测
    full_measure_sec: f64,
    /// 整片输出目录；None = 源视频所在目录
    full_out_dir: Option<PathBuf>,
    /// 勾选则把压缩成品留在输出目录，不勾则压到临时目录（测完随程序退出清理）
    full_keep: bool,
    /// 暂存根目录（中间成品/wav/测量工作目录）；空 = exe 旁 VideoTemp
    temp_dir: String,
    /// 搜索出达标码率后，自动用它压全片
    auto_full: bool,
    /// 没有达标片段时，是否按搜索上限压全片（默认开；关掉则跳过并继续队列）
    cap_fallback: bool,
    /// 全片压缩完成后自动对成品做全片测量
    auto_measure: bool,
    /// 批处理队列（多选文件 / 文件夹扫描），第一个正在处理
    queue: Vec<PathBuf>,
    /// 已完成的批处理结果（文件名 + 行），供汇总 CSV
    batch_rows: Vec<(String, Vec<Row>)>,
    /// 最近一次压缩成品路径（不保留时指向临时目录里的文件）
    full_out: Option<PathBuf>,
    /// 不保留时的临时目录，按住以便测量阶段还能读到文件
    full_temp: Option<tempfile::TempDir>,
    full_encoding: bool,
    full_measuring: bool,
    full_report: Option<FullReport>,
    /// 压缩中的实时状态文本（码率/速度）
    encode_status: Option<String>,
    /// 本轮压缩开始时刻，用于推算「已用（剩余）/ 预计总」时长；非压缩期为 None
    encode_started: Option<std::time::Instant>,
    rx: Receiver<Ev>,
    tx: Sender<Ev>,
    /// 是否显示「编码器说明」窗口
    show_docs: bool,
    /// 点了「↓ 底部」后下一帧滚到最新日志
    log_scroll_bottom: bool,
    /// 启动时恢复的偏好：编码器/模型列表是异步检测出来的，检测完成后按名字匹配
    pending_codec: Option<String>,
    pending_model: Option<String>,
    pending_preset: Option<String>,
    /// Android: 视频路径输入框（PC 上不使用）
    #[allow(dead_code)]
    video_path_input: String,
    /// Android: 是否显示可访问视频列表
    #[allow(dead_code)]
    show_video_list: bool,
    // ---- 音频压缩 ----
    audio_input: Option<PathBuf>,
    audio_seconds: f64,
    audio_force_kbps: u32,
    /// 勾选后跳过频谱测评，直接用默认 75k
    skip_audio_eval: bool,
    /// 勾选后使用手动码率
    audio_manual: bool,
    /// 输入是视频时，把压缩后的音轨封装回新视频（画面 stream copy）
    audio_video_mux: bool,
    /// 选了视频后的压缩目标
    audio_target: crate::audio::AudioTarget,
    /// 画面码率；0 = 自动取原片码率 75%
    audio_video_kbps: u32,
    audio_rec: Option<crate::audio::AudioRecommendation>,
    /// 音轨/画面压缩进行中（占用 busy）
    audio_busy: bool,
    /// 频谱测评进行中；与 audio_busy 分开，避免压缩时误显示「测评中」
    audio_analyzing: bool,
    /// 音轨压缩前自动测评已发起，测评完成后接着压缩（批处理/自动路径用）
    audio_encode_pending: bool,
    // ---- 停止控制 ----
    /// 已点过一次停止（下一次点击 = 强停 kill）
    stop_armed: bool,
    /// 保留被停止任务留下的半成品（默认删除）
    keep_partial: bool,
    /// 当前正在写出的文件，强停后用于清理半成品
    partial_out: Option<PathBuf>,
    // ---- 外观：深浅主题 / 界面缩放 ----
    /// 当前调色板（深 / 浅两套）
    th: Theme,
    /// system / light / dark
    theme_mode: String,
    /// 界面缩放倍率，1.0 = 100%
    ui_zoom: f32,
    /// 系统像素密度基准 = pixels_per_point ÷ ui_zoom
    zoom_base: f32,
    /// 启动后还没恢复上次保存的缩放（DPI 密度要等窗口建好才准）
    zoom_restore: bool,
    /// 缩放改了之后，还要修正几次窗口物理尺寸
    size_fix: u8,
    /// 进程启动时刻
    started: Instant,
    /// 上次检查系统主题的时刻（跟随系统时每 5 秒一次）
    last_theme_check: Instant,
    /// DPI 探针：上一次记录过的 (native, ppp, 窗口 x, y, w, h)，值没变就不重复写
    dpi_probe_last: Option<(f32, f32, i32, i32, i32, i32)>,
    /// 上一帧的窗口物理矩形（换屏时拿它当「跨屏前的尺寸」）
    last_rect: [i32; 4],
    /// 换屏后要把窗口恢复成的物理尺寸；`None` = 没有待办
    keep_size: Option<[i32; 2]>,
    /// 还要等几帧再恢复（等 winit 把 DPI 那一下处理完）
    keep_wait: u8,
}

#[cfg(target_os = "android")]
pub fn native_library_dir() -> Option<PathBuf> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        if let Some(path) = line.split_whitespace().last() {
            if path.starts_with("/data/app/") && path.ends_with(".so") {
                return Path::new(path).parent().map(Path::to_path_buf);
            }
        }
    }
    None
}

#[cfg(target_os = "android")]
pub fn android_files_dir() -> Option<PathBuf> {
    // NativeActivity 的 app 私有外部目录；无需存储权限即可读写
    let candidates = [
        "/sdcard/Android/data/com.c940949574.autovmaftarget/files",
        "/storage/emulated/0/Android/data/com.c940949574.autovmaftarget/files",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_dir() {
            return Some(p);
        }
        if std::fs::create_dir_all(&p).is_ok() {
            return Some(p);
        }
    }
    std::env::temp_dir().into()
}

/// 平台差异适配层。桌面版保持原有行为；Android 版：
/// - ffmpeg 从 nativeLibraryDir 取（jniLibs 伪装 .so）
/// - 文件选择改为扫描可访问目录 + 手动输入路径（rfd 在 Android 无 backend）
/// - 输出固定到 app 私有目录
mod platform {
    use super::*;

    #[cfg(not(target_os = "android"))]
    pub fn setup_fonts(ctx: &egui::Context) {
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
        for p in v {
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

    #[cfg(target_os = "android")]
    pub fn setup_fonts(ctx: &egui::Context) {
        // Android 版由 android/src/lib.rs 的 install_chinese_font 先装 MiSans；
        // 这里不再覆盖，否则会把它换回不含 CJK 的默认字体。
        let _ = ctx;
    }

    /// 返回 (ffmpeg, ffprobe) 路径；Android 从 nativeLibraryDir 拼。
    #[cfg(not(target_os = "android"))]
    pub fn ffmpeg_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
        crate::find_ffmpeg(None)
    }

    #[cfg(target_os = "android")]
    pub fn ffmpeg_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
        let dir = super::native_library_dir()
            .ok_or_else(|| anyhow::anyhow!("找不到 nativeLibraryDir"))?;
        let ff = dir.join("libffmpeg.so");
        let fp = dir.join("libffprobe.so");
        if !ff.is_file() || !fp.is_file() {
            anyhow::bail!(
                "nativeLibraryDir 缺少 libffmpeg.so / libffprobe.so: {}",
                dir.display()
            );
        }
        // libffmpeg.so 动态依赖 libc++_shared.so，子进程必须能找到
        unsafe { std::env::set_var("LD_LIBRARY_PATH", &dir) };
        Ok((ff, fp))
    }

    /// 选择音频文件（PC；Android 复用视频路径输入框）
    #[cfg(not(target_os = "android"))]
    #[allow(dead_code)] // 保留给后续音频入口，暂未接入界面
    pub fn pick_audio_file() -> Option<PathBuf> {
        rfd::FileDialog::new()
            .add_filter(
                "音频/视频",
                &[
                    "flac", "wav", "mp3", "ogg", "m4a", "aac", "opus", "mp4", "mkv", "flv", "mov",
                    "avi", "webm", "ts", "wmv",
                ],
            )
            .pick_file()
    }

    /// Android 无文件对话框：音频路径由上层路径框提供
    #[cfg(target_os = "android")]
    pub fn pick_audio_file() -> Option<PathBuf> {
        None
    }

    /// 多选视频文件（批处理入口）
    #[cfg(not(target_os = "android"))]
    pub fn pick_video_files() -> Vec<PathBuf> {
        rfd::FileDialog::new()
            .add_filter(
                "视频 / 音频",
                &[
                    "mp4", "mkv", "mov", "avi", "webm", "ts", "flv", "wmv", "mpg", "flac", "wav",
                    "mp3", "ogg", "m4a", "aac", "opus",
                ],
            )
            .pick_files()
            .unwrap_or_default()
    }

    #[cfg(target_os = "android")]
    pub fn pick_video_files() -> Vec<PathBuf> {
        Vec::new()
    }

    /// 选文件夹并扫描其中的视频文件（批处理入口）
    #[cfg(not(target_os = "android"))]
    pub fn pick_video_folder() -> Option<PathBuf> {
        rfd::FileDialog::new().pick_folder()
    }

    #[cfg(target_os = "android")]
    pub fn pick_video_folder() -> Option<PathBuf> {
        None
    }

    /// CSV 保存路径。Android 上直接写到 app 私有目录。
    #[cfg(not(target_os = "android"))]
    pub fn csv_path() -> Option<PathBuf> {
        rfd::FileDialog::new()
            .set_file_name("autovmaf_result.csv")
            .save_file()
    }

    #[cfg(target_os = "android")]
    pub fn csv_path() -> Option<PathBuf> {
        super::android_files_dir().map(|d| d.join("autovmaf_result.csv"))
    }

    /// 输出目录。Android 上固定为 app 私有目录。
    #[cfg(not(target_os = "android"))]
    pub fn pick_output_dir(current: Option<&Path>) -> Option<PathBuf> {
        let mut dlg = rfd::FileDialog::new();
        if let Some(d) = current {
            dlg = dlg.set_directory(d);
        }
        dlg.pick_folder()
    }

    #[cfg(target_os = "android")]
    pub fn pick_output_dir(_current: Option<&Path>) -> Option<PathBuf> {
        super::android_files_dir()
    }

    /// 显式保存的偏好文件路径。eframe storage 只在退出时写，这里给「保存设置」按钮即时落盘。
    #[cfg(not(target_os = "android"))]
    pub fn prefs_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("AutoVmafTarget").join("prefs.json")
    }

    #[cfg(target_os = "android")]
    pub fn prefs_path() -> PathBuf {
        super::android_files_dir()
            .unwrap_or_else(|| PathBuf::from("/sdcard"))
            .join("prefs.json")
    }

    /// 默认输出目录：Android 上用 app 私有目录。
    #[cfg(not(target_os = "android"))]
    pub fn default_output_dir(src: &Path) -> PathBuf {
        src.parent().unwrap_or_else(|| Path::new(".")).to_path_buf()
    }

    #[cfg(target_os = "android")]
    pub fn default_output_dir(_src: &Path) -> PathBuf {
        super::android_files_dir().unwrap_or_else(|| PathBuf::from("/sdcard"))
    }

    #[cfg(windows)]
    pub fn reveal_in_explorer(path: &Path) {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = crate::new_cmd("explorer").arg(arg).spawn();
    }
    #[cfg(not(windows))]
    pub fn reveal_in_explorer(_path: &Path) {}
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        platform::setup_fonts(&cc.egui_ctx);
        // 裸 RGBA 直接建纹理：Image::from_bytes 需要图片解码器，会弹 "No image loaders are installed"
        let logo = egui::ColorImage::from_rgba_unmultiplied(
            [128, 128],
            include_bytes!("../assets/icon_128.rgba"),
        );
        let logo = Some(
            cc.egui_ctx
                .load_texture("app_logo", logo, egui::TextureOptions::LINEAR),
        );
        // 优先读显式保存的文件（「保存设置」按钮即时写），其次 eframe storage（退出时写）
        let explicit = std::fs::read_to_string(platform::prefs_path()).ok();
        let raw = explicit.or_else(|| cc.storage.and_then(|s| s.get_string(PREFS_KEY)));
        let prefs: GuiPrefs = raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<GuiPrefs>(s).ok())
            .unwrap_or_default()
            .sanitized();
        // 外观：先套配色，再关掉 egui 内建的 Ctrl±/Ctrl0——
        // 那条路径只改 Context::zoom_factor，不落盘，和「缩放存进设置」冲突。
        let th = Theme::new(theme_dark_for(&prefs.theme_mode));
        apply_style(&cc.egui_ctx, &th);
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        // 暂存目录在 App 构造前就要生效（检测/探测阶段也可能建临时目录）
        crate::set_temp_root(if prefs.temp_dir.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(prefs.temp_dir.trim()))
        });
        // 上次异常退出（强杀/崩溃/断电）留下的 avt_* 孤儿目录，启动时清一次
        let _ = crate::clean_stale_temp_dirs(crate::STALE_TEMP_MAX_AGE);
        let pending_codec = (!prefs.codec.is_empty()).then(|| prefs.codec.clone());
        let pending_model = (!prefs.model.is_empty()).then(|| prefs.model.clone());
        let pending_preset = (!prefs.preset.is_empty()).then(|| prefs.preset.clone());
        let (tx, rx) = channel();
        let tx2 = tx.clone();
        std::thread::spawn(move || match platform::ffmpeg_paths() {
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
                // find_ffmpeg 的报错已自带「找过哪些位置 / 哪些跑不起来及原因」
                let _ = tx2.send(Ev::Error(format!("ffmpeg 环境检查未通过：\n{e:#}")));
            }
        });

        Self {
            logo,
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
            threshold: prefs.threshold,
            ssim_threshold: prefs.ssim_threshold,
            vmaf_tol_down: prefs.vmaf_tol_down,
            vmaf_tol_up: prefs.vmaf_tol_up,
            target: parse_target_key(&prefs.target),
            clip_skip: prefs.clip_skip,
            clip: prefs.clip,
            at_text: prefs.at_text.clone(),
            use_center: prefs.use_center,
            random_clips: prefs.random_clips,
            seed: prefs.seed,
            preset: prefs.preset.clone(),
            tune: prefs.tune.clone(),
            ffmpeg_extra: prefs.ffmpeg_extra.clone(),
            use_curve: prefs.use_curve,
            max_iter: prefs.max_iter,
            parallel: prefs.parallel,
            m_xpsnr: prefs.m_xpsnr,
            m_psnr: prefs.m_psnr,
            m_ssim: prefs.m_ssim,
            metrics_avail: MetricSet::NONE,
            bitrate_min: prefs.bitrate_min,
            bitrate_max_expr: if prefs.bitrate_max_expr.trim().is_empty() {
                if prefs.bitrate_max > 0 {
                    prefs.bitrate_max.to_string()
                } else {
                    String::new()
                }
            } else {
                prefs.bitrate_max_expr.clone()
            },
            cancel: Arc::new(AtomicBool::new(false)),
            running: false,
            progress: 0.0,
            log: Vec::new(),
            rows: Vec::new(),
            full_kbps: 0,
            full_skip: prefs.full_skip,
            full_measure_start: prefs.full_measure_start,
            full_measure_sec: prefs.full_measure_sec,
            full_out_dir: prefs.full_out_dir.clone(),
            full_keep: prefs.full_keep,
            temp_dir: prefs.temp_dir.clone(),
            auto_full: prefs.auto_full,
            cap_fallback: prefs.cap_fallback,
            auto_measure: prefs.auto_measure,
            queue: Vec::new(),
            batch_rows: Vec::new(),
            full_out: None,
            full_temp: None,
            full_encoding: false,
            full_measuring: false,
            full_report: None,
            encode_status: None,
            encode_started: None,
            rx,
            show_docs: false,
            log_scroll_bottom: false,
            pending_codec,
            pending_model,
            pending_preset,
            video_path_input: String::new(),
            show_video_list: cfg!(target_os = "android"),
            audio_input: None,
            audio_seconds: prefs.audio_seconds,
            audio_force_kbps: prefs.audio_force_kbps,
            skip_audio_eval: prefs.skip_audio_eval,
            audio_manual: prefs.audio_manual,
            audio_video_mux: prefs.audio_video_mux,
            audio_target: parse_audio_target_key(&prefs.audio_target),
            audio_video_kbps: prefs.audio_video_kbps,
            stop_armed: false,
            keep_partial: prefs.keep_partial,
            partial_out: None,
            audio_rec: None,
            audio_busy: false,
            audio_analyzing: false,
            audio_encode_pending: false,
            tx,
            th,
            theme_mode: prefs.theme_mode.clone(),
            ui_zoom: prefs.ui_zoom,
            zoom_base: 0.0,
            zoom_restore: true,
            size_fix: 0,
            started: Instant::now(),
            last_theme_check: Instant::now(),
            dpi_probe_last: None,
            last_rect: [0, 0, 0, 0],
            keep_size: None,
            keep_wait: 0,
        }
    }

    // ---------------- 外观：主题 / 界面缩放 ----------------

    /// 缩放值规整：留两位小数，夹在 70%~200%
    fn clamp_zoom(z: f32) -> f32 {
        ((z.clamp(0.7, 2.0) * 100.0).round() / 100.0).clamp(0.7, 2.0)
    }

    /// 应用界面缩放：快捷键、Ctrl+滚轮、顶部菜单都走这里。
    fn set_zoom(&mut self, ctx: &egui::Context, z: f32) {
        let z = Self::clamp_zoom(z);
        if (self.ui_zoom - z).abs() < 0.001 {
            return;
        }
        // 基准永远是系统密度（native），界面缩放只乘在这一层上，
        // 这样反复缩放不会累乘，换屏也会自动跟着新密度走。
        let native = ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
        self.zoom_base = native;
        self.ui_zoom = z;
        ctx.set_pixels_per_point(native * z);
        // 只改界面密度，不动窗口：用户拖出来的大小要保住，内容溢出交给滚动条
        self.persist_quiet();
    }

    /// 日志上限：批处理连着跑十几个文件会堆到几万行，超了就从最早的开始丢。
    fn trim_log(&mut self) {
        const KEEP: usize = 6000;
        const DROP: usize = 2000;
        if self.log.len() > KEEP {
            let dropped = DROP.min(self.log.len());
            self.log.drain(0..dropped);
            self.log
                .insert(0, format!("（日志过长，已裁掉最早的 {dropped} 行）"));
        }
    }

    /// 只写偏好文件、不往日志里塞「设置已保存」，给缩放/主题这种高频操作用。
    fn persist_quiet(&mut self) {
        let path = platform::prefs_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&GuiPrefs::from_app(self)) {
            let _ = std::fs::write(&path, json);
        }
    }

    /// 切主题：system / light / dark，改完立刻落盘。
    fn set_theme_mode(&mut self, ctx: &egui::Context, mode: &str) {
        let mode = match mode {
            "dark" | "light" => mode,
            _ => "system",
        };
        if self.theme_mode == mode {
            return;
        }
        self.theme_mode = mode.to_string();
        self.th = Theme::new(theme_dark_for(mode));
        apply_style(ctx, &self.th);
        self.persist_quiet();
    }

    /// 跟随系统时每 5 秒查一次注册表；手动选过浅/深就不再被覆盖。
    fn tick_system_theme(&mut self, ctx: &egui::Context) {
        if !follows_system(&self.theme_mode)
            || self.last_theme_check.elapsed() < Duration::from_secs(5)
        {
            return;
        }
        self.last_theme_check = Instant::now();
        let sys_dark = read_system_dark();
        if sys_dark != self.th.dark {
            self.th = Theme::new(sys_dark);
            apply_style(ctx, &self.th);
        }
    }

    /// 排查 DPI / 界面缩放问题时把关键数字写到临时文件；
    /// 只有设了环境变量 AVT_DPI_DEBUG 才有输出，平时零开销。
    fn dpi_debug(&self, tag: &str, ctx: &egui::Context) {
        if std::env::var_os("AVT_DPI_DEBUG").is_none() {
            return;
        }
        let native = ctx.native_pixels_per_point().unwrap_or(-1.0);
        let size = ctx.screen_rect().size();
        let line = format!(
            "{tag}: ppp={:.2} native={native:.2} base={:.2} logical={:.0}x{:.0} sys={:.2} zoom={:.2}\n",
            ctx.pixels_per_point(),
            self.zoom_base,
            size.x,
            size.y,
            crate::dpi::system_scale(),
            self.ui_zoom
        );
        let path = std::env::temp_dir().join("avt_dpi_debug.txt");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// 启动后恢复上次的 uiZoom。
    ///
    /// 两个坑：
    /// 1. eframe 会把 egui memory 里的 `zoom_factor` 一起持久化，上次缩到 150% 的话，
    ///    启动那一刻 ppp 已经是「系统 2.0 × 1.5 = 3.0」了。所以基准必须取
    ///    `native_pixels_per_point()`（纯系统密度），不能再拿当前 ppp 当基准，
    ///    否则 3.0 × 1.5 = 4.5，越启动越大。
    /// 2. eframe 要到窗口建好之后才把系统缩放填进来，太早写会被压回 1.0，
    ///    所以等 700ms 再动手。
    fn restore_zoom(&mut self, ctx: &egui::Context) {
        if !self.zoom_restore || self.started.elapsed() < Duration::from_millis(700) {
            return;
        }
        self.zoom_restore = false;
        let native = ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
        let z = Self::clamp_zoom(self.ui_zoom);
        self.zoom_base = native;
        ctx.set_pixels_per_point(native * z);
        // 窗口大小保持不动（用户自己拖过就尊重它），只在启动时兜底一次别跑到屏外
        self.size_fix = 1;
        self.log.push(format!("界面像素密度 {:.2}", native * z));
        self.dpi_debug("restore", ctx);
    }

    /// 窗口被拖到另一块屏（或系统缩放被改）时 native 密度会变，
    /// 这里按「新密度 × 界面缩放」重算，避免在 100% 屏上设的缩放带到 150% 屏就错位。
    ///
    /// 跨屏时 Windows 会按「逻辑尺寸不变」重算窗口物理尺寸（200%→100% 直接缩一半），
    /// 视觉上就是窗口猛地一跳。这里记下换屏前的物理尺寸，等系统处理完再恢复，
    /// 做到「拖过去窗口还是那么大」，只有界面密度变。
    fn sync_zoom(&mut self, ctx: &egui::Context) {
        if self.zoom_restore {
            return;
        }
        let native = ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
        // 最大化/全屏时别插手：SetWindowPos 会把窗口还原成普通大小
        let maximizing = ctx.input(|i| {
            let v = i.viewport();
            v.maximized.unwrap_or(false) || v.fullscreen.unwrap_or(false)
        });
        let changed = self.zoom_base > 0.0 && (native - self.zoom_base).abs() > 0.01;
        // 鼠标按着 = 正在拖窗口。拖动过程中一律不插手：既不改尺寸、也不重置倒数，
        // 免得和系统的换屏动作抢着改，窗口在屏边上反复抽搐。
        let dragging = crate::dpi::mouse_left_down();
        // 窗口横跨两块屏边界时 DPI 会来回判定，谁纠正谁抽，这时候彻底不动
        let single = crate::dpi::window_on_single_monitor();
        if changed && !maximizing && single {
            // 只在没有待办时记基准：连续跨屏时 last_rect 已经是可靠的那个尺寸，
            // 别被系统刚改出来的中间值（803x504 / 3194x1993）污染
            if self.keep_size.is_none() {
                let [_, _, w, h] = self.last_rect;
                if w > 0 && h > 0 {
                    self.keep_size = Some([w, h]);
                }
            }
            // 松手后密度连续稳定十几帧（约 0.3 秒）才纠正，宁可慢一点也别抖
            self.keep_wait = 12;
            ctx.request_repaint();
        }
        self.zoom_base = native;
        // 不再每帧手动重设 ppp：egui 的 ppp = zoom_factor × native，
        // native 跨屏变化后 zoom_factor 不变，密度自己就跟上了（实测 0.70 / 1.40 都对）。
        if let Some([w, h]) = self.keep_size {
            ctx.request_repaint();
            if changed || dragging || !single {
                // 还在换屏、还在拖、或窗口正横跨两块屏，这一帧不倒数
            } else if self.keep_wait > 0 {
                self.keep_wait -= 1;
            } else {
                self.keep_size = None;
                if maximizing {
                    return;
                }
                if let Some([_, _, cw, ch]) = crate::dpi::window_rect_px()
                    && (cw, ch) != (w, h)
                {
                    crate::dpi::set_window_size_px(w, h);
                    self.dpi_debug("keep-size", ctx);
                }
            }
        }
    }

    /// 启动兜底：窗口比工作区还大、或有一半跑到屏幕外时，夹回工作区内。
    ///
    /// 尺寸本身不改成设计值——用户自己拖出来的窗口大小要保住（eframe 也持久化窗口几何）。
    /// 想要设计版面就在缩放菜单里点「窗口改回设计尺寸」。
    #[cfg(not(target_os = "android"))]
    fn fix_window_size(&mut self, ctx: &egui::Context) {
        if self.size_fix == 0 {
            return;
        }
        let target_ppp =
            ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5) * Self::clamp_zoom(self.ui_zoom);
        // 缩放要下一帧才真正生效，密度没稳定之前量出来的尺寸会误导
        if (ctx.pixels_per_point() - target_ppp).abs() > 0.01 {
            return;
        }
        self.size_fix -= 1;
        self.dpi_debug("clamp-before", ctx);
        if let Some([w0, h0, w1, h1]) = crate::dpi::clamp_window_to_work_area() {
            self.log.push(format!(
                "窗口超出屏幕工作区，已夹回：{w0}×{h0} → {w1}×{h1}（物理像素）"
            ));
        }
    }

    #[cfg(target_os = "android")]
    fn fix_window_size(&mut self, _ctx: &egui::Context) {}

    /// 跨屏 DPI 探针：native / ppp / 窗口物理矩形，任一变化就追加一行到
    /// `%TEMP%\avt_dpi_probe.log`。只在 `AVT_DPI_DEBUG=1` 时工作，平时零输出。
    fn dpi_probe(&mut self, ctx: &egui::Context) {
        if std::env::var_os("AVT_DPI_DEBUG").is_none() {
            return;
        }
        let native = ctx.native_pixels_per_point().unwrap_or(-1.0);
        let ppp = ctx.pixels_per_point();
        let rect = crate::dpi::window_rect_px().unwrap_or([0, 0, 0, 0]);
        let key = (native, ppp, rect[0], rect[1], rect[2], rect[3]);
        if self.dpi_probe_last == Some(key) {
            return;
        }
        self.dpi_probe_last = Some(key);
        let line = format!(
            "t={:.2}s native={native:.2} ppp={ppp:.2} zoom={:.2} rect=({},{},{}x{})\n",
            self.started.elapsed().as_secs_f64(),
            self.ui_zoom,
            rect[0],
            rect[1],
            rect[2],
            rect[3]
        );
        let path = std::env::temp_dir().join("avt_dpi_probe.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// 每帧开头处理外观：主题跟随、恢复缩放、换屏纠正、窗口尺寸兜底、快捷键。
    ///
    /// 对照组开关：设 `AVT_BARE_DPI=1` 启动时，除了「启动时设一次界面缩放」之外，
    /// 一律不碰窗口尺寸和密度，完全交给 eframe / winit 自己处理。
    /// 用来分辨跨屏那一闪到底是我们造成的，还是系统那一下必然的。
    fn handle_view(&mut self, ctx: &egui::Context) {
        let bare = std::env::var_os("AVT_BARE_DPI").is_some();
        self.tick_system_theme(ctx);
        self.restore_zoom(ctx);
        if bare {
            self.dpi_probe(ctx);
            return;
        }
        self.sync_zoom(ctx);
        self.fix_window_size(ctx);
        self.dpi_probe(ctx);
        // 记下这一帧的物理矩形：下一帧检测到 native 变化时，拿它当「跨屏前尺寸」。
        // 有待办（keep_size）时不记，免得把系统改出来的中间尺寸当基准
        if self.keep_size.is_none()
            && let Some(r) = crate::dpi::window_rect_px()
        {
            self.last_rect = r;
        }

        let cmd = egui::Modifiers {
            command: true,
            ..Default::default()
        };
        let (zin, zout, zreset) = ctx.input_mut(|i| {
            // Windows 上 Ctrl+= 报 Equals、Ctrl+Shift+= 才是 Plus，两个都认
            let zin = i.consume_key(cmd, egui::Key::Plus) || i.consume_key(cmd, egui::Key::Equals);
            let zout = i.consume_key(cmd, egui::Key::Minus);
            let zreset = i.consume_key(cmd, egui::Key::Num0);
            (zin, zout, zreset)
        });
        if zreset {
            self.set_zoom(ctx, 1.0);
        } else if zin {
            self.set_zoom(ctx, self.ui_zoom + ZOOM_STEP);
        } else if zout {
            self.set_zoom(ctx, self.ui_zoom - ZOOM_STEP);
        } else {
            // Ctrl + 滚轮：和浏览器、编辑器一个习惯（egui 内建只处理 Ctrl±/0，这条得自己接）
            let zd = ctx.input(|i| i.zoom_delta());
            if (zd - 1.0).abs() > 0.001 {
                self.set_zoom(ctx, self.ui_zoom * zd);
            }
        }
    }

    /// 顶部 header 右侧：主题切换 + 界面缩放。
    /// 调用方已经处在 right_to_left 布局里，这里只管按「从右往左」的顺序加控件。
    fn view_controls(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        // ---------- 界面缩放（最右） ----------
        // 两个菜单按钮处在同一个 Ui 里，必须用 push_id 隔开各自的 bar_id，
        // 否则共用一个 BarState，点 A 会弹出 B 的菜单。
        let cur_zoom = self.ui_zoom;
        ui.push_id("ui_zoom_menu", |ui| {
            ui.menu_button(format!("{}%", (cur_zoom * 100.0).round() as i32), |ui| {
                ui.label(
                    egui::RichText::new("界面缩放（只影响界面文字与布局，不改窗口尺寸）")
                        .small()
                        .weak(),
                );
                // 百分比直接输入：Ctrl+滚轮/档位是粗调，这里可以打任意值
                let mut pct = (cur_zoom * 100.0).round();
                ui.horizontal(|ui| {
                    ui.label("界面大小");
                    if ui
                        .add(
                            egui::DragValue::new(&mut pct)
                                .range(70.0..=200.0)
                                .speed(1.0)
                                .suffix("%"),
                        )
                        .changed()
                    {
                        self.set_zoom(&ctx, pct / 100.0);
                    }
                });
                let sys = crate::dpi::system_scale() * 100.0;
                ui.label(
                    egui::RichText::new(format!(
                        "系统缩放 {sys:.0}% × 界面 {:.0}% = 实际 {:.0}%",
                        cur_zoom * 100.0,
                        sys * cur_zoom
                    ))
                    .small()
                    .weak(),
                );
                ui.separator();
                for z in ZOOM_STEPS {
                    let active = (cur_zoom - z).abs() < 0.005;
                    if ui
                        .selectable_label(active, format!("{}%", (z * 100.0).round() as i32))
                        .clicked()
                    {
                        self.set_zoom(&ctx, z);
                        ui.close_menu();
                    }
                }
                ui.separator();
                if ui.button("放大   Ctrl +").clicked() {
                    self.set_zoom(&ctx, cur_zoom + ZOOM_STEP);
                    ui.close_menu();
                }
                if ui.button("缩小   Ctrl -").clicked() {
                    self.set_zoom(&ctx, cur_zoom - ZOOM_STEP);
                    ui.close_menu();
                }
                if ui.button("重置   Ctrl 0").clicked() {
                    self.set_zoom(&ctx, 1.0);
                    ui.close_menu();
                }
                ui.separator();
                if ui
                    .button("窗口改回设计尺寸")
                    .on_hover_text(
                        "拉回 1100×820（按当前缩放换算）；平时窗口大小随便拖，不会被程序改动",
                    )
                    .clicked()
                {
                    crate::dpi::resize_to_design(ctx.pixels_per_point());
                    self.log.push(format!(
                        "窗口已改回设计尺寸 {:.0}×{:.0}（逻辑点）",
                        crate::dpi::DESIGN_SIZE[0],
                        crate::dpi::DESIGN_SIZE[1]
                    ));
                    ui.close_menu();
                }
            })
            .response
            .on_hover_text(format!(
                "界面缩放：Ctrl + / Ctrl - / Ctrl 0，或 Ctrl + 滚轮，范围 70%~200%\n\
                 实际放大 = 系统缩放 {:.0}% × 界面 {:.0}%",
                crate::dpi::system_scale() * 100.0,
                cur_zoom * 100.0
            ));
        });

        ui.separator();

        // ---------- 主题 ----------
        ui.push_id("ui_theme_menu", |ui| {
            ui.menu_button(
                format!("主题：{}", theme_mode_label(&self.theme_mode)),
                |ui| {
                    for (key, label) in
                        [("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")]
                    {
                        if ui.selectable_label(self.theme_mode == key, label).clicked() {
                            self.set_theme_mode(&ctx, key);
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!(
                            "系统当前：{}",
                            if read_system_dark() {
                                "深色"
                            } else {
                                "浅色"
                            }
                        ))
                        .small()
                        .weak(),
                    );
                },
            )
            .response
            .on_hover_text(format!(
                "当前配色：{}。跟随系统时每 5 秒同步一次；手动选过深色/浅色后就不再被覆盖",
                self.th.label()
            ));
        });
    }

    /// 恢复默认设置：清掉偏好影响，避免坏值卡住（下次启动也保持默认）
    /// 立即把当前设置写到显式偏好文件（供「保存设置」按钮调用）
    fn save_now(&mut self) {
        let path = platform::prefs_path();
        match serde_json::to_string_pretty(&GuiPrefs::from_app(self)) {
            Ok(json) => match std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
                .and_then(|_| std::fs::write(&path, json))
            {
                Ok(()) => self.log.push(format!("设置已保存：{}", path.display())),
                Err(e) => self.log.push(format!("保存设置失败：{e}")),
            },
            Err(e) => self.log.push(format!("序列化设置失败：{e}")),
        }
    }

    /// 把当前 temp_dir 设置同步到全局暂存根目录；空 = 默认（exe 旁 VideoTemp）
    fn apply_temp_root(&mut self) {
        crate::set_temp_root(if self.temp_dir.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(self.temp_dir.trim()))
        });
    }

    fn restore_defaults(&mut self) {
        let p = GuiPrefs::default();
        self.threshold = p.threshold;
        self.ssim_threshold = p.ssim_threshold;
        self.vmaf_tol_down = p.vmaf_tol_down;
        self.vmaf_tol_up = p.vmaf_tol_up;
        self.vmaf_tol_down = p.vmaf_tol_down;
        self.vmaf_tol_up = p.vmaf_tol_up;
        self.target = TargetMetric::Vmaf;
        self.clip_skip = p.clip_skip;
        self.clip = p.clip;
        self.at_text = p.at_text;
        self.use_center = p.use_center;
        self.random_clips = p.random_clips;
        self.seed = p.seed;
        self.preset = String::new();
        self.tune = p.tune;
        self.ffmpeg_extra = p.ffmpeg_extra;
        self.use_curve = p.use_curve; // 默认曲线逼近，随偏好持久化
        self.max_iter = p.max_iter;
        self.parallel = p.parallel;
        self.m_xpsnr = p.m_xpsnr;
        self.m_psnr = p.m_psnr;
        self.m_ssim = p.m_ssim;
        self.bitrate_min = p.bitrate_min;
        // 旧配置只有 bitrate_max（纯 kbps），新配置优先用表达式
        self.bitrate_max_expr = if p.bitrate_max_expr.trim().is_empty() {
            if p.bitrate_max > 0 {
                p.bitrate_max.to_string()
            } else {
                String::new()
            }
        } else {
            p.bitrate_max_expr.clone()
        };
        self.full_skip = p.full_skip;
        self.full_measure_start = p.full_measure_start;
        self.full_measure_sec = p.full_measure_sec;
        self.full_keep = p.full_keep;
        self.temp_dir = p.temp_dir;
        self.apply_temp_root();
        self.auto_full = p.auto_full;
        self.cap_fallback = p.cap_fallback;
        self.auto_measure = p.auto_measure;
        self.full_out_dir = None;
        self.audio_seconds = p.audio_seconds;
        self.audio_force_kbps = p.audio_force_kbps;
        self.skip_audio_eval = p.skip_audio_eval;
        self.audio_manual = p.audio_manual;
        self.audio_video_mux = p.audio_video_mux;
        self.audio_target = parse_audio_target_key(&p.audio_target);
        self.audio_video_kbps = p.audio_video_kbps;
        if let Some(i) = self
            .encoders
            .iter()
            .position(|e| e.usable && e.name == "av1_nvenc")
        {
            self.enc_idx = i;
            self.preset = default_preset(&self.encoders[i].name).to_string();
        }
        if let Some(i) = self
            .models
            .iter()
            .position(|m| m.usable && m.name == "vmaf_v1.0.16_3d0h")
        {
            self.model_idx = i;
        }
        self.pending_codec = None;
        self.pending_model = None;
        self.pending_preset = None;
        self.log.push("已恢复默认设置（退出后也会记住）".into());
    }

    /// 选择视频 / 音频：桌面端一次可选多个文件，直接组成批处理队列
    fn pick_video(&mut self) {
        if self.detecting || self.ffprobe_path.as_os_str().is_empty() {
            self.log
                .push("ffmpeg 仍在检测中，请等顶部提示消失后再选择视频".into());
            return;
        }
        #[cfg(not(target_os = "android"))]
        {
            let files = platform::pick_video_files();
            if files.is_empty() {
                return;
            }
            self.start_queue(files);
        }
        #[cfg(target_os = "android")]
        {
            let s = self.video_path_input.trim();
            if s.is_empty() {
                self.log
                    .push("请在下方输入视频路径，或点「刷新列表」后点选".into());
                return;
            }
            self.queue.clear();
            self.batch_rows.clear();
            let _ = self.load_first(&PathBuf::from(s));
        }
    }

    /// 选文件夹：扫描其中的视频/音频文件（不递归）作为队列
    fn pick_queue_folder(&mut self) {
        if self.detecting || self.ffprobe_path.as_os_str().is_empty() {
            self.log.push("ffmpeg 仍在检测中，请稍后再选".into());
            return;
        }
        let Some(dir) = platform::pick_video_folder() else {
            return;
        };
        let exts = [
            "mp4", "mkv", "mov", "avi", "webm", "ts", "flv", "wmv", "mpg", "flac", "wav", "mp3",
            "ogg", "m4a", "aac", "opus",
        ];
        let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
                        .unwrap_or(false)
                })
                .collect(),
            Err(e) => {
                self.log.push(format!("无法读取文件夹：{e}"));
                return;
            }
        };
        files.sort();
        if files.is_empty() {
            self.log
                .push(format!("文件夹里没有可处理的视频/音频：{}", dir.display()));
            return;
        }
        self.start_queue(files);
    }

    /// 入口带文件启动（命令行参数 / 拖到 exe 图标上）：直接当批处理队列跑。
    pub fn queue_from_args(&mut self, files: Vec<PathBuf>) {
        let files: Vec<PathBuf> = files.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return;
        }
        self.start_queue(files);
    }

    fn start_queue(&mut self, mut files: Vec<PathBuf>) {
        files.sort();
        files.dedup();
        self.batch_rows.clear();
        self.log.clear();
        self.log.push(format!("批处理队列：{} 个文件", files.len()));
        // 队首可能在扫描后被删：往前跳过不存在的文件，直到找到可载入的
        let first = loop {
            match files.first() {
                Some(p) => {
                    let p = p.clone();
                    files.remove(0);
                    if p.is_file() {
                        break Some(p);
                    }
                    self.log
                        .push(format!("ERROR: 文件不存在，跳过：{}", p.display()));
                }
                None => break None,
            }
        };
        self.queue = files;
        match first {
            Some(p) => {
                self.load_first(&p);
            }
            None => self
                .log
                .push("ERROR: 队列里的文件都不存在，无可处理项".into()),
        }
    }

    /// 队列推进：搜索完成后自动载入下一个并开跑；不存在的文件直接跳过
    fn advance_queue(&mut self) -> bool {
        while !self.queue.is_empty() {
            let next = self.queue.remove(0);
            let remain = self.queue.len();
            self.log.push(format!(
                "批处理：载入下一个（剩余 {remain} 个）：{}",
                next.display()
            ));
            if !self.load_first(&next) {
                continue; // 文件被删，跳过，继续下一个
            }
            self.start_keep_log();
            return true;
        }
        false
    }

    /// 载入队列的第一个文件；probe 失败时按纯音频处理。
    /// 返回 false 表示文件不存在（被删/移动），调用方应跳过它。
    fn load_first(&mut self, p: &Path) -> bool {
        // 换文件：上一个文件的音轨测评结果/pending 不能再用于新文件
        self.audio_rec = None;
        self.audio_encode_pending = false;
        if !p.is_file() {
            self.log
                .push(format!("ERROR: 文件不存在，跳过：{}", p.display()));
            // 清掉可能的旧状态，避免用上一个文件的信息误跑
            self.video = None;
            self.meta = None;
            self.rows.clear();
            self.full_out = None;
            self.full_temp = None;
            self.full_report = None;
            self.full_out_dir = None;
            return false;
        }
        let p = p.to_path_buf();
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
                    crate::fmt_time(m.duration),
                    rec
                ));
                self.video = Some(p);
                self.meta = Some(m);
                self.rows.clear();
                // 换视频后旧的成品/报告不再对应，输出目录回到「跟随源视频」
                self.full_out = None;
                self.full_temp = None;
                self.full_report = None;
                self.full_out_dir = None;
            }
            Err(_) => {
                // 纯音频文件 probe 不到视频流：照样载入，交给音轨压缩流程
                self.video = Some(p);
                self.meta = None;
                self.rows.clear();
                self.full_out = None;
                self.full_temp = None;
                self.full_report = None;
                self.full_out_dir = None;
                self.log.push(format!(
                    "按音频载入：{}（无视频流，仅可压音轨）",
                    self.video.as_ref().unwrap().display()
                ));
            }
        }
        true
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
        // 随机片段模式忽略手动起点与正中片段
        let random =
            (self.random_clips > 0).then(|| crate::RandomClips::new(self.random_clips, self.seed));
        let (at, center) = if random.is_some() {
            (Vec::new(), false)
        } else {
            (at, self.use_center)
        };
        Some(SearchConfig {
            input: video,
            ffmpeg: self.ffmpeg_path.clone(),
            ffprobe: self.ffprobe_path.clone(),
            at,
            center,
            clip: self.clip,
            threshold: self.threshold,
            ssim_threshold: self.ssim_threshold,
            vmaf_tol_down: self.vmaf_tol_down,
            vmaf_tol_up: self.vmaf_tol_up,
            model: model.name,
            codec: enc.name,
            preset: self.preset.clone(),
            tune: self.tune.clone(),
            bitrate_min: (self.bitrate_min > 0).then_some(self.bitrate_min),
            // 支持 50% / 0.5 = 原片码率的 50%；原片码率未知时回退自动上限
            bitrate_max: crate::parse_cap_input(
                &self.bitrate_max_expr,
                self.meta.as_ref().and_then(|m| m.bitrate_kbps),
            ),
            max_iter: self.max_iter,
            parallel: self.parallel,
            metrics: MetricSet {
                xpsnr: self.m_xpsnr && self.metrics_avail.xpsnr,
                psnr: self.m_psnr && self.metrics_avail.psnr,
                // 判定指标含 SSIM 时必须算 SSIM，勾选框没勾也要打开
                ssim: (self.m_ssim || self.target.needs_ssim()) && self.metrics_avail.ssim,
            },
            target: self.target,
            clip_skip: self.clip_skip.max(1),
            full_measure_start: if self.full_measure_start > 0.0 {
                Some(self.full_measure_start)
            } else {
                None
            },
            full_measure_sec: if self.full_measure_sec > 0.0 {
                Some(self.full_measure_sec)
            } else {
                None
            },
            random,
            ffmpeg_extra: crate::split_ffmpeg_args(&self.ffmpeg_extra),
            use_curve: self.use_curve,
            cancel: Some(self.cancel.clone()),
        })
    }

    fn start(&mut self) {
        self.start_inner(false);
    }

    /// 批处理推进到下一个文件：日志不清空，接着往上叠，上一个文件的处理过程还能翻回去看。
    fn start_keep_log(&mut self) {
        self.start_inner(true);
    }

    fn start_inner(&mut self, keep_log: bool) {
        // seed 填 0 = 这次随便给一组：先定下来再组 cfg，日志里留痕才能复现
        let mut seed_note = None;
        if self.random_clips > 0 && self.seed == 0 {
            self.seed = crate::random_seed();
            seed_note = Some(format!(
                "自动生成随机 seed {}（想复现这组起点就填回这个值）",
                self.seed
            ));
        }
        let Some(cfg) = self.make_cfg() else {
            self.log.push("先选择视频、可用编码器和模型".into());
            return;
        };

        self.cancel.store(false, Ordering::Relaxed);
        crate::reset_stop();
        self.stop_armed = false;
        self.partial_out = None;
        self.running = true;
        self.progress = 0.0;
        if keep_log {
            // 只有手动开始的单文件才会清屏，批处理里保留历史
            let name = self
                .video
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "?".into());
            self.log.push(format!("──────── 开始处理：{name} ────────"));
            self.trim_log();
        } else {
            self.log.clear();
        }
        self.rows.clear();
        if let Some(n) = seed_note {
            self.log.push(n);
        }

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

    /// 全片压缩：按当前码率把整片压一遍，成品放到输出目录或临时目录
    fn start_full_encode(&mut self) {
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

        let out = if self.full_keep {
            let dir = match &self.full_out_dir {
                Some(d) => d.clone(),
                None => platform::default_output_dir(&cfg.input),
            };
            if !dir.is_dir() {
                self.log.push(format!("输出目录不可用：{}", dir.display()));
                return;
            }
            default_full_output_in(&dir, &cfg.input, &cfg.codec, kbps)
        } else {
            // 不保留成品：压到临时目录，本次运行内可继续测量，退出时自动清理
            let td = match crate::new_temp_dir() {
                Ok(t) => t,
                Err(e) => {
                    self.log.push(format!("创建临时目录失败: {e}"));
                    return;
                }
            };
            let stem = cfg
                .input
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "output".to_string());
            let p = td
                .path()
                .join(format!("{stem}_{}-{}.mkv", codec_tag(&cfg.codec), kbps));
            self.full_temp = Some(td);
            p
        };

        crate::reset_stop();
        self.stop_armed = false;
        self.partial_out = Some(out.clone());
        self.full_encoding = true;
        self.progress = 0.0;
        self.encode_started = Some(std::time::Instant::now());
        self.full_report = None;
        self.full_out = None;
        self.log.push(format!(
            "开始全片压缩：{} kbps -> {}{}",
            kbps,
            out.display(),
            if self.full_keep {
                ""
            } else {
                "（临时文件，退出后清理）"
            }
        ));

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let log_tx = tx.clone();
            let logger = move |s: &str| {
                let _ = log_tx.send(Ev::Log(s.to_string()));
            };
            let ptx = tx.clone();
            let progress = move |p: EncodeProgress| {
                let _ = ptx.send(Ev::EncodeProgress(p));
            };
            match encode_full(&cfg, kbps, &out, &logger, &progress) {
                Ok(()) => {
                    let _ = tx.send(Ev::FullEncoded(out));
                }
                Err(e) => {
                    let _ = tx.send(Ev::FullErr(format!("{e:#}")));
                }
            }
        });
    }

    /// 全片测量：对上一次压缩出的成品算全片 VMAF/PSNR（不解码重编）
    fn start_full_measure(&mut self) {
        let Some(cfg) = self.make_cfg() else {
            self.log.push("先选择视频、可用编码器和模型".into());
            return;
        };
        let Some(out) = self.full_out.clone() else {
            self.log.push("还没有全片成品：先点「全片压缩」".into());
            return;
        };
        if !out.is_file() {
            self.log
                .push(format!("成品文件已不存在：{}", out.display()));
            return;
        }
        let skip = self.full_skip.max(1);
        let hint = kbps_from_output_name(&out);
        crate::reset_stop();
        self.stop_armed = false;
        self.partial_out = None;
        self.full_measuring = true;
        self.full_report = None;
        let start_note = if cfg.full_measure_start.map(|s| s > 0.0).unwrap_or(false) {
            format!("从第 {:.0}s 起，", cfg.full_measure_start.unwrap())
        } else {
            "从头起，".to_string()
        };
        let sec_note = if cfg.full_measure_sec.map(|s| s > 0.0).unwrap_or(false) {
            format!("测前 {:.0}s", cfg.full_measure_sec.unwrap())
        } else {
            "整片全测".into()
        };
        self.log.push(format!(
            "开始全片测量：{}（每 {} 帧取 1 帧，{}{}）",
            out.display(),
            skip,
            start_note,
            sec_note
        ));

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let log_tx = tx.clone();
            let logger = move |s: &str| {
                let _ = log_tx.send(Ev::Log(s.to_string()));
            };
            match full_measure_only(&cfg, &out, hint, skip, &logger) {
                Ok(report) => {
                    let _ = tx.send(Ev::FullMeasured(Box::new(report)));
                }
                Err(e) => {
                    let _ = tx.send(Ev::FullErr(format!("{e:#}")));
                }
            }
        });
    }

    fn export_csv(&mut self) {
        if self.rows.is_empty() && self.batch_rows.is_empty() {
            self.log.push("没有结果可导出".into());
            return;
        }
        let Some(p) = platform::csv_path() else {
            self.log.push("无法确定 CSV 保存位置".into());
            return;
        };
        let batch = self.batch_rows.clone();
        let rows = self.rows.clone();
        let write = || -> std::io::Result<()> {
            let mut f = File::create(&p)?;
            if batch.is_empty() {
                writeln!(f, "{}", Row::csv_header())?;
            } else {
                writeln!(f, "file,{}", Row::csv_header())?;
            }
            if batch.is_empty() {
                for r in &rows {
                    writeln!(f, "{}", r.to_csv_line())?;
                }
            } else {
                for (name, rs) in &batch {
                    for r in rs {
                        writeln!(f, "{name},{}", r.to_csv_line())?;
                    }
                }
            }
            Ok(())
        };
        match write() {
            Ok(()) => self.log.push(format!("已导出: {}", p.display())),
            Err(e) => self.log.push(format!("导出失败: {e}")),
        }
    }

    /// 音频：分析频谱特征并推荐码率（后台线程）
    fn start_audio_analyze(&mut self) {
        let Some(input) = self.video.clone().or_else(|| self.audio_input.clone()) else {
            self.log.push("先选择音频文件".into());
            return;
        };
        if !input.is_file() {
            self.log
                .push(format!("音频文件不存在：{}", input.display()));
            return;
        }
        if self.ffmpeg_path.as_os_str().is_empty() {
            self.log.push("ffmpeg 仍在检测中".into());
            return;
        }
        let ffmpeg = self.ffmpeg_path.clone();
        let seconds = self.audio_seconds.max(1.0);
        let tx = self.tx.clone();
        self.audio_analyzing = true;
        self.audio_rec = None;
        self.log.push(format!(
            "分析音频：{}（取前 {seconds:.0}s）",
            input.display()
        ));
        std::thread::spawn(
            move || match crate::audio::analyze_file(&ffmpeg, &input, seconds) {
                Ok(rec) => {
                    let summary = format!(
                        "音频频谱：平坦度 {:.5} | 12k+ {:.4} | 过零率 {:.0}/s | 质心 {:.0}Hz → 推荐 {} kbps",
                        rec.features.flatness,
                        rec.features.hf12k,
                        rec.features.zcr,
                        rec.features.centroid,
                        rec.kbps
                    );
                    let _ = tx.send(Ev::AudioAnalyzed { rec, summary });
                }
                Err(e) => {
                    let _ = tx.send(Ev::Error(format!("音频分析失败：{e:#}")));
                    let _ = tx.send(Ev::Log("音频分析结束".into()));
                }
            },
        );
    }

    /// 音频：按推荐（或手动指定）码率压缩 opus（后台线程）
    fn start_audio_encode(&mut self) {
        if self.audio_busy {
            return;
        }
        let Some(input) = self.video.clone().or_else(|| self.audio_input.clone()) else {
            self.log.push("先选择音频文件".into());
            return;
        };
        if self.ffmpeg_path.as_os_str().is_empty() {
            self.log.push("ffmpeg 仍在检测中".into());
            return;
        }
        use crate::audio::AudioTarget;
        let target = self.audio_target;
        let kbps = if target == AudioTarget::Video {
            0 // 只压画面，音轨不处理
        } else if self.audio_manual {
            self.audio_force_kbps
        } else if self.skip_audio_eval {
            75 // 跳过测评：直接默认 75k
        } else if let Some(rec) = &self.audio_rec {
            rec.kbps
        } else {
            // 没勾跳过、没手动指定、也没测评结果：自动测评一次，完成后接着压缩。
            // 批处理/自动压缩路径不该要求用户先手动点「测评并推荐」。
            if self.audio_encode_pending {
                return; // 测评已经在跑，等 Ev::AudioAnalyzed 回调接续
            }
            self.audio_encode_pending = true;
            self.log.push(
                "音轨码率未定：自动测评频谱，完成后按推荐码率压缩（取消请勾「跳过测评」）".into(),
            );
            self.start_audio_analyze();
            return;
        };
        let ffmpeg = self.ffmpeg_path.clone();
        let ffprobe = self.ffprobe_path.clone();
        let is_video =
            !ffprobe.as_os_str().is_empty() && crate::audio::has_video_stream(&ffprobe, &input);
        if target != AudioTarget::Audio && !is_video {
            self.log
                .push("「仅画面」/「画面+音轨」需要选择视频文件".into());
            return;
        }
        let mux_back = is_video && self.audio_video_mux && target == AudioTarget::Audio;

        // 压画面时构造搜索配置（复用主面板选中的编码器/preset）
        let (v_kbps, cfg) = if target == AudioTarget::Audio {
            (0u32, None)
        } else {
            let v = if self.audio_video_kbps > 0 {
                self.audio_video_kbps
            } else {
                probe_video(&ffprobe, &input)
                    .map(|m| auto_cap_kbps(&m))
                    .unwrap_or(3000)
            };
            let codec = self
                .encoders
                .get(self.enc_idx)
                .map(|e| e.name.clone())
                .unwrap_or_else(|| "libx264".into());
            let c = SearchConfig {
                input: input.clone(),
                ffmpeg: ffmpeg.clone(),
                ffprobe: ffprobe.clone(),
                at: Vec::new(),
                center: false,
                clip: self.clip,
                threshold: self.threshold,
                ssim_threshold: self.ssim_threshold,
                vmaf_tol_down: self.vmaf_tol_down,
                vmaf_tol_up: self.vmaf_tol_up,
                model: self
                    .models
                    .get(self.model_idx)
                    .map(|m| m.name.clone())
                    .unwrap_or_default(),
                codec,
                preset: self.preset.clone(),
                tune: self.tune.clone(),
                bitrate_min: (self.bitrate_min > 0).then_some(self.bitrate_min),
                bitrate_max: Some(v),
                max_iter: self.max_iter,
                parallel: self.parallel,
                metrics: MetricSet {
                    xpsnr: false,
                    psnr: false,
                    ssim: false,
                },
                target: TargetMetric::Vmaf,
                clip_skip: self.clip_skip.max(1),
                full_measure_start: if self.full_measure_start > 0.0 {
                    Some(self.full_measure_start)
                } else {
                    None
                },
                full_measure_sec: if self.full_measure_sec > 0.0 {
                    Some(self.full_measure_sec)
                } else {
                    None
                },
                random: None,
                ffmpeg_extra: crate::split_ffmpeg_args(&self.ffmpeg_extra),
                use_curve: self.use_curve,
                cancel: Some(self.cancel.clone()),
            };
            (v, Some(c))
        };
        // 与「输出压缩后全片」勾选保持一致：选了目录就把音轨/画面成品也放进去
        let out_dir = if self.full_keep {
            if let Some(d) = &self.full_out_dir
                && !d.is_dir()
            {
                self.log.push(format!("输出目录不可用：{}", d.display()));
                return;
            }
            self.full_out_dir.as_deref()
        } else {
            None
        };
        let out = if let Some(c) = &cfg {
            crate::audio::default_target_output_in(&input, target, &c.codec, v_kbps, kbps, out_dir)
        } else if mux_back {
            crate::audio::default_video_output_in(&input, kbps, out_dir)
        } else {
            crate::audio::default_output_in(&input, kbps, out_dir)
        };
        crate::reset_stop();
        self.stop_armed = false;
        self.partial_out = Some(out.clone());
        let tx = self.tx.clone();
        self.audio_busy = true;
        self.progress = 0.0;
        self.encode_started = Some(std::time::Instant::now());
        self.log.push(format!(
            "压缩（{}）：{} -> {}{}",
            target.label(),
            if target == AudioTarget::Audio {
                format!("音轨 {kbps} kbps")
            } else {
                format!(
                    "画面 {v_kbps} kbps / 音轨 {}",
                    if kbps > 0 {
                        format!("{kbps} kbps")
                    } else {
                        "原样".into()
                    }
                )
            },
            out.display(),
            if mux_back {
                "（画面不重编码）"
            } else {
                ""
            }
        ));
        std::thread::spawn(move || {
            let result = if let Some(c) = cfg {
                let tx_log = tx.clone();
                let logger = move |s: &str| {
                    let _ = tx_log.send(Ev::Log(s.to_string()));
                };
                let tx_prog = tx.clone();
                let progress = move |p: EncodeProgress| {
                    let _ = tx_prog.send(Ev::EncodeProgress(p));
                };
                crate::audio::process_video(
                    &ffmpeg, &ffprobe, &c, v_kbps, kbps, target, &out, &logger, &progress,
                )
            } else if mux_back {
                let tx_log = tx.clone();
                let log = move |s: &str| {
                    let _ = tx_log.send(Ev::Log(s.to_string()));
                };
                crate::audio::encode_video_audio(
                    &ffmpeg,
                    &ffprobe,
                    &input,
                    kbps,
                    &out,
                    "画面原样 copy，音轨 opus",
                    &log,
                )
            } else {
                crate::audio::encode_opus(&ffmpeg, &input, kbps, &out)
            };
            match result {
                Ok(()) => {
                    let _ = tx.send(Ev::Log(format!(
                        "完成：{}（{:.1} KB）",
                        out.display(),
                        std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) as f64 / 1024.0
                    )));
                    let _ = tx.send(Ev::AudioEncoded(out));
                }
                Err(e) => {
                    let _ = tx.send(Ev::Error(format!("音频压缩失败：{e:#}")));
                    let _ = tx.send(Ev::Log("音频压缩结束".into()));
                }
            }
        });
    }

    /// 被强停时输出可能是不完整的半成品。默认删掉，勾了「保留半成品」才留下。
    fn cleanup_partial(&mut self) {
        if self.keep_partial || crate::stop_level() < 2 {
            return;
        }
        if let Some(p) = self.partial_out.take()
            && p.is_file()
        {
            match std::fs::remove_file(&p) {
                Ok(()) => self.log.push(format!("已删除半成品：{}", p.display())),
                Err(e) => self.log.push(format!("删除半成品失败：{e}")),
            }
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
                    if self.target.needs_ssim() && !metrics.ssim {
                        self.target = TargetMetric::Vmaf;
                        self.log
                            .push("该 ffmpeg 不带 ssim 滤镜，判定指标回落为 VMAF".into());
                    }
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
                    // 恢复上次设置：列表异步检测完成后才按名字匹配索引
                    if let Some(name) = self.pending_codec.take()
                        && let Some(i) = self
                            .encoders
                            .iter()
                            .position(|e| e.usable && e.name == name)
                    {
                        self.enc_idx = i;
                        if let Some(p) = self.pending_preset.take() {
                            self.preset = p;
                        }
                    }
                    if let Some(name) = self.pending_model.take()
                        && let Some(i) = self.models.iter().position(|m| m.usable && m.name == name)
                    {
                        self.model_idx = i;
                    }
                    self.detecting = false;
                    self.log.push(format!(
                        "检测完成：{} 个编码器（{} 个可用），{} 个 VMAF 模型（{} 可用）",
                        self.encoders.len(),
                        usable_enc,
                        self.models.len(),
                        usable_model
                    ));
                }
                Ev::AudioAnalyzed { rec, summary } => {
                    self.audio_analyzing = false;
                    self.audio_rec = Some(rec);
                    self.log.push(summary);
                    // 自动测评是为音轨压缩发起的：测评完成，接着按推荐码率压缩
                    if self.audio_encode_pending {
                        self.audio_encode_pending = false;
                        self.log.push("自动测评完成，按推荐码率继续音轨压缩".into());
                        self.start_audio_encode();
                    }
                }
                Ev::AudioEncoded(out) => {
                    self.audio_busy = false;
                    self.encode_status = None;
                    self.encode_started = None;
                    let (v_actual, a_actual) = crate::probe_av_kbps(&self.ffprobe_path, &out);
                    let show = |v: Option<u32>| {
                        v.map(|k| format!("{k} kbps"))
                            .unwrap_or_else(|| "未知".into())
                    };
                    self.log.push(format!(
                        "压缩完成 -> {}｜成品实际码率：画面 {} / 音轨 {}",
                        out.display(),
                        show(v_actual),
                        show(a_actual)
                    ));
                    self.full_out = Some(out);
                    // 纯音频输入没有原片画面，量不了 VMAF/PSNR
                    if self.auto_measure && self.video.is_some() {
                        self.start_full_measure();
                    } else if self.auto_full {
                        self.advance_queue();
                    }
                }
                Ev::Log(s) => {
                    self.log.push(s);
                    if self.log.len() > 6000 {
                        self.trim_log();
                    }
                }
                Ev::Progress(p) => self.progress = p,
                Ev::EncodeProgress(p) => {
                    self.progress = p.pct;
                    let mut parts = Vec::new();
                    if let Some(k) = p.kbps {
                        parts.push(format!("{k} kbps"));
                    }
                    if let Some(s) = p.speed {
                        parts.push(format!("{s:.1}x"));
                    }
                    self.encode_status = Some(parts.join(" · "));
                }
                Ev::Done {
                    rows,
                    meta,
                    cancelled,
                } => {
                    // 没达标时按搜索上限压；meta 下面要 move 进 self，先算好 cap
                    let fallback_cap = self
                        .make_cfg()
                        .and_then(|cfg| crate::bitrate_plan(&cfg, &meta).ok())
                        .map(|plan| plan.cap)
                        .unwrap_or_else(|| crate::auto_cap_kbps(&meta));
                    self.meta = Some(meta);
                    self.rows = rows;
                    self.running = false;
                    // 搜索算法保持用户当前选择（默认曲线逼近），跑完不复位
                    // 批处理：记录本文件结果，队列未空且没在自动压缩时推进下一个
                    if let Some(name) = self.video.as_ref().and_then(|p| p.file_name()) {
                        let fname = name.to_string_lossy().into_owned();
                        // 批处理保留日志时，每个文件收尾留一条结论，方便回看上一个文件
                        let verdict = match global_recommendation(&self.rows) {
                            Some(b) => format!("建议 {b} kbps"),
                            None => "没有达标片段".to_string(),
                        };
                        self.batch_rows.push((fname.clone(), self.rows.clone()));
                        self.log
                            .push(format!("──────── 文件结束：{fname}（{verdict}）────────"));
                    }
                    // 整片压缩的默认码率跟着建议值走，用户可以再改
                    if let Some(best) = global_recommendation(&self.rows) {
                        self.full_kbps = best;
                    }
                    if cancelled {
                        self.log.push("已停止搜索，保留已完成结果".into());
                    } else {
                        self.progress = 1.0;
                    }
                    // 达标后自动压全片：按当前处理目标分派，别把音轨留在原样 copy
                    if self.auto_full && !cancelled {
                        // 没有达标片段时按搜索上限压（和 CLI --full 一致），不要卡住整个批处理
                        let best = match global_recommendation(&self.rows) {
                            Some(b) => (b, false),
                            None => {
                                if self.cap_fallback {
                                    let msg = format!(
                                        "没有达标片段，按搜索上限 {fallback_cap} kbps 压缩（结果必然未达标）"
                                    );
                                    self.log.push(format!("ERROR: {msg}"));
                                    // errorlog 落在源视频目录，文件名 = 父目录名_yyyyMMdd-mmss.log
                                    if let Some(v) = self.video.clone() {
                                        match write_cap_fallback_errorlog(
                                            &v,
                                            fallback_cap,
                                            &self.rows,
                                        ) {
                                            Some(p) => {
                                                self.log.push(format!("错误日志: {}", p.display()))
                                            }
                                            None => self
                                                .log
                                                .push("错误日志写入失败（目录不可写）".into()),
                                        }
                                    }
                                    (fallback_cap, true)
                                } else {
                                    // 关掉兜底：跳过压缩，但仍写 errorlog（没达标本身就是异常，两种情况都留痕）
                                    self.log.push(
                                        "ERROR: 没有达标片段，且已关闭「按上限压」；跳过本文件"
                                            .into(),
                                    );
                                    if let Some(v) = self.video.clone() {
                                        match write_cap_fallback_errorlog(
                                            &v,
                                            fallback_cap,
                                            &self.rows,
                                        ) {
                                            Some(p) => {
                                                self.log.push(format!("错误日志: {}", p.display()))
                                            }
                                            None => self
                                                .log
                                                .push("错误日志写入失败（目录不可写）".into()),
                                        }
                                    }
                                    self.advance_queue();
                                    continue;
                                }
                            }
                        };
                        let kbps = best.0;
                        self.full_kbps = kbps;
                        // 音频路径的画面码率是独立字段，自动压制时同步为搜索建议值
                        if self.audio_target != crate::audio::AudioTarget::Video {
                            self.audio_video_kbps = kbps;
                        }
                        self.log.push(format!(
                            "自动全片压缩（{}）：使用{}码率 {} kbps",
                            self.audio_target.label(),
                            if best.1 { "上限" } else { "建议" },
                            kbps
                        ));
                        if self.audio_target == crate::audio::AudioTarget::Video {
                            self.start_full_encode();
                        } else {
                            self.start_audio_encode();
                        }
                    } else if !cancelled {
                        // 未勾自动压缩：搜完就推进队列的下一个
                        self.advance_queue();
                    }
                }
                Ev::FullEncoded(out) => {
                    self.full_encoding = false;
                    self.encode_status = None;
                    self.encode_started = None;
                    let (v_actual, a_actual) = crate::probe_av_kbps(&self.ffprobe_path, &out);
                    let show = |v: Option<u32>| {
                        v.map(|k| format!("{k} kbps"))
                            .unwrap_or_else(|| "未知".into())
                    };
                    self.log.push(format!(
                        "全片压缩完成 -> {}｜成品实际码率：画面 {} / 音轨 {}",
                        out.display(),
                        show(v_actual),
                        show(a_actual)
                    ));
                    self.full_out = Some(out);
                    if self.auto_measure {
                        self.start_full_measure();
                    } else if self.auto_full {
                        self.advance_queue();
                    }
                }
                Ev::FullMeasured(report) => {
                    self.full_measuring = false;
                    self.log.push(report.summary());
                    self.full_report = Some(*report);
                    if self.auto_full && !self.queue.is_empty() {
                        self.advance_queue();
                    }
                }
                Ev::FullErr(e) => {
                    self.full_encoding = false;
                    self.full_measuring = false;
                    self.encode_status = None;
                    self.encode_started = None;
                    self.log.push(format!("全片处理失败: {e}"));
                    self.cleanup_partial();
                    if self.auto_full && !self.queue.is_empty() {
                        self.log.push("批处理：本文件压缩失败，继续下一个".into());
                        self.advance_queue();
                    }
                }
                Ev::Error(e) => {
                    self.log.push(format!("错误: {e}"));
                    self.running = false;
                    self.detecting = false;
                    self.encode_started = None;
                    // 自动测评失败时清掉待压缩标志，避免卡住后续批处理
                    if self.audio_encode_pending {
                        self.audio_encode_pending = false;
                        self.audio_analyzing = false;
                    }
                    self.cleanup_partial();
                    // 批处理中单个文件失败不能阻断整个队列，继续下一个
                    if !self.queue.is_empty() {
                        self.log.push("批处理：本文件失败，继续下一个".into());
                        self.advance_queue();
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let prefs = GuiPrefs::from_app(self);
        if let Ok(s) = serde_json::to_string(&prefs) {
            storage.set_string(PREFS_KEY, s);
        }
        // 同步写显式文件，保证退出时的改动下次也能读到（显式文件优先）
        if let Ok(s) = serde_json::to_string_pretty(&prefs) {
            let path = platform::prefs_path();
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, s);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        // 外观（主题/缩放/快捷键）要在任何控件吃键盘之前处理
        self.handle_view(ctx);
        if self.detecting || self.running || self.full_encoding || self.full_measuring {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        } else if follows_system(&self.theme_mode) {
            // 跟随系统配色：不用 120ms 那么勤，2 秒看一眼就够
            ctx.request_repaint_after(Duration::from_secs(2));
        }

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.horizontal(|ui| {
                // 右侧控件贴在右边：RTL 布局里先加的靠右，
                // 之后用一层 LTR 占住剩下的宽度，把 logo/版本串推到最左边。
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.view_controls(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        // 应用 logo：原始 RGBA 纹理，走 GPU 直传，不依赖图片解码器
                        #[cfg(not(target_os = "android"))]
                        if let Some(logo) = &self.logo {
                            ui.image((logo.id(), egui::vec2(22.0, 22.0)));
                        }
                        // 窗口标题栏已有应用名，这里不再重复标题，只放 ffmpeg 信息
                        if self.detecting {
                            ui.spinner();
                            ui.label("正在检测本机硬件编码器与 VMAF 模型…");
                        } else {
                            if !self.ffmpeg_has_vmaf {
                                ui.colored_label(self.th.bad, "不带 libvmaf ⚠");
                            }
                            // 版本串很长：占满剩余宽度并省略，避免把右侧两个菜单挤出窗口
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&self.ffmpeg_ver).small().weak(),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            // both：界面放大后单行控件可能比窗口宽，给一条横向滚动条兜底，
            // 不然右侧的输入框会被直接裁掉、够不着。
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .show(ui, |ui| {
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.detecting, egui::Button::new("选择视频 / 音频…"))
                    .on_hover_text("可一次选多个文件，组成批处理队列")
                    .clicked()
                {
                    self.pick_video();
                }
                #[cfg(not(target_os = "android"))]
                {
                    if ui
                        .add_enabled(!self.detecting, egui::Button::new("选择文件夹…"))
                        .on_hover_text("扫描文件夹内的视频/音频文件（不递归），组成批处理队列")
                        .clicked()
                    {
                        self.pick_queue_folder();
                    }
                }
                ui.label(
                    self.video
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "未选择".into()),
                );
            });
            if !self.queue.is_empty() || !self.batch_rows.is_empty() {
                ui.label(
                    egui::RichText::new(format!(
                        "批处理：已完成 {} / 待处理 {}（导出 CSV 含全部结果）",
                        self.batch_rows.len(),
                        self.queue.len()
                    ))
                    .small()
                    .weak(),
                );
            }
            #[cfg(target_os = "android")]
            {
                ui.horizontal(|ui| {
                    ui.label("路径");
                    ui.text_edit_singleline(&mut self.video_path_input);
                    if ui.button("打开").clicked() {
                        self.pick_video();
                    }
                    if ui.button("刷新列表").clicked() {
                        self.show_video_list = true;
                    }
                });
                if self.show_video_list {
                    ui.label(
                        egui::RichText::new("系统视频库（MediaStore，点选即载入；点「刷新列表」重新扫描）")
                            .small()
                            .weak(),
                    );
                    // MediaStore 查询较慢，缓存到 StaticCell；点「刷新列表」时清空
                    use std::cell::RefCell;
                    thread_local! {
                        static VIDEO_CACHE: RefCell<Option<Vec<(String, String)>>> = const { RefCell::new(None) };
                    }
                    if VIDEO_CACHE.with(|c| c.borrow().is_none()) {
                        let list: Vec<(String, String)> = match crate::android_media::list_videos() {
                            Ok(v) => v.into_iter()
                                .filter(|m| {
                                    // content:// URI 也能喂给 ffprobe（Android ffmpeg 支持 fd 协议时需转路径）；
                                    // 这里只列 filesystem 路径的条目，避免无意义的失败
                                    m.path.starts_with('/')
                                })
                                .map(|m| (m.path, m.display_name))
                                .collect(),
                            Err(e) => {
                                log::warn!("MediaStore 查询失败: {e}");
                                Vec::new()
                            }
                        };
                        VIDEO_CACHE.with(|c| *c.borrow_mut() = Some(list));
                    }
                    egui::ScrollArea::vertical()
                        .max_height(160.0)
                        .show(ui, |ui| {
                            let items = VIDEO_CACHE.with(|c| c.borrow().clone().unwrap_or_default());
                            for (path, name) in &items {
                                if ui.button(name).clicked() {
                                    self.video_path_input = path.clone();
                                    self.pick_video();
                                }
                            }
                            if items.is_empty() {
                                ui.weak("（媒体库没有视频；也可 adb push 到 app 的 files 目录后手输路径）");
                            }
                        });
                }
            }

            if let Some(m) = &self.meta {
                let mut line = format!(
                    "{}x{} · {:.2}fps · {}",
                    m.width,
                    m.height,
                    m.fps,
                    crate::fmt_time(m.duration)
                );
                match m.bitrate_kbps {
                    Some(b) => line.push_str(&format!(
                        " · 原片 {:.1} Mbps → 自动上限 {} kbps",
                        b as f64 / 1000.0,
                        crate::auto_cap_kbps(m)
                    )),
                    None => line.push_str(" · 原片码率未知，上限退回阶梯最高档"),
                }
                ui.label(line);
            }

            ui.separator();

            // 处理目标：视频工作流的总开关，放在编码器旁边
            ui.horizontal_wrapped(|ui| {
                ui.strong("处理目标");
                egui::ComboBox::from_id_salt("audio_target_combo")
                    .selected_text(self.audio_target.label())
                    .show_ui(ui, |ui| {
                        for t in crate::audio::AudioTarget::ALL {
                            ui.selectable_value(&mut self.audio_target, t, t.label());
                        }
                    });
                if self.audio_target != crate::audio::AudioTarget::Audio {
                    ui.label("画面码率");
                    ui.add(
                        egui::DragValue::new(&mut self.audio_video_kbps)
                            .range(0..=200000)
                            .suffix(" kbps"),
                    );
                    ui.label(egui::RichText::new("0 = 原片 75%").small().weak());
                }
                ui.label(
                    egui::RichText::new(match self.audio_target {
                        crate::audio::AudioTarget::Audio => {
                            "只换音轨，画面零损失 → 用下方「压缩并输出」"
                        }
                        crate::audio::AudioTarget::Video => {
                            "画面重编、音轨原样 copy → 用「全片处理 → 全片压缩」"
                        }
                        crate::audio::AudioTarget::Both => {
                            "画面重编 + 音轨换 opus → 用下方「压缩并输出」"
                        }
                    })
                    .small()
                    .weak(),
                );
            });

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
                ui.label("判定指标");
                let ssim_ok = self.metrics_avail.ssim;
                ui.selectable_value(&mut self.target, TargetMetric::Vmaf, "VMAF")
                    .on_hover_text("只看 VMAF 达标线");
                if ui
                    .add_enabled(
                        ssim_ok,
                        egui::SelectableLabel::new(self.target == TargetMetric::Ssim, "SSIM"),
                    )
                    .on_disabled_hover_text("该 ffmpeg 不带 ssim 滤镜，只能用 VMAF 判定")
                    .on_hover_text("只看 SSIM×100 达标线（0.9500 记作 95）")
                    .clicked()
                {
                    self.target = TargetMetric::Ssim;
                }
                if ui
                    .add_enabled(
                        ssim_ok,
                        egui::SelectableLabel::new(self.target == TargetMetric::Both, "两者同时"),
                    )
                    .on_disabled_hover_text("该 ffmpeg 不带 ssim 滤镜，只能用 VMAF 判定")
                    .on_hover_text("VMAF 与 SSIM×100 各有独立阈值，两个都要达标")
                    .clicked()
                {
                    self.target = TargetMetric::Both;
                }
                ui.separator();
                if self.target.needs_vmaf() {
                    ui.label("VMAF ≥");
                    ui.add(
                        egui::DragValue::new(&mut self.threshold)
                            .range(50.0..=100.0)
                            .speed(0.1),
                    )
                    .on_hover_text(
                        "VMAF：0–100 感知质量分，越高越接近原片。\
                         93 通常被评价为「透明」——与原片难辨；95 基本无损。\
                         追求观感无差别用 93–95；默认 90 是成本与观感的折中。",
                    );
                }
                if self.target.needs_ssim() {
                    ui.label("SSIM ≥");
                    ui.add(
                        egui::DragValue::new(&mut self.ssim_threshold)
                            .range(50.0..=100.0)
                            .speed(0.1),
                    )
                    .on_hover_text(
                        "SSIM：结构相似度，界面按 ×100 显示（0.9700 记作 97）。\
                         不建议低于 96；97–98 一般无感。\
                         它比 VMAF 更线性，短片段上更稳；默认 95 是保守值，追求无感建议 97–98。",
                    );
                }
                if self.target.needs_vmaf() {
                    ui.separator();
                    ui.label("容差 −");
                    ui.add(
                        egui::DragValue::new(&mut self.vmaf_tol_down)
                            .range(0.0..=5.0)
                            .speed(0.05),
                    )
                    .on_hover_text(
                        "下浮容差：实测 VMAF 比目标低这么多以内仍算达标。\
                         片段 VMAF 与全片有偏差、单次编码也会波动，卡死在目标值上会白跑探测。",
                    );
                    ui.label("+");
                    ui.add(
                        egui::DragValue::new(&mut self.vmaf_tol_up)
                            .range(0.0..=5.0)
                            .speed(0.05),
                    )
                    .on_hover_text(
                        "上浮容差：实测 VMAF 比目标高这么多以内就直接定案，不再继续逼近。\
                         默认 0.4 表示 92.5 目标下 92.6–92.9 也视为命中。",
                    );
                }
                ui.label(
                    egui::RichText::new(self.target.threshold_hint())
                        .small()
                        .weak(),
                );
            });
            ui.label(
                egui::RichText::new(
                    "阈值越大越严格、要求码率越高。VMAF 93≈透明、95≈基本无损；SSIM ≥96 起步，97–98 一般无感。悬停数值看详情。",
                )
                .small()
                .weak(),
            );

            ui.horizontal(|ui| {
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
                if ui
                    .button("保存设置")
                    .on_hover_text("立即把当前设置写到本地文件，不必关闭窗口")
                    .clicked()
                {
                    self.save_now();
                }
                if ui
                    .button("恢复默认设置")
                    .on_hover_text("把所有设置恢复为初始默认值；下次启动也保持默认")
                    .clicked()
                {
                    self.restore_defaults();
                }
                ui.horizontal(|ui| {
                    ui.label("片段长度(s)");
                    ui.add(
                        egui::DragValue::new(&mut self.clip)
                            .range(2.0..=60.0)
                            .speed(0.5),
                    );
                    if self.clip < 8.0 {
                        ui.label(
                            egui::RichText::new("短片段下硬件 VBR 可能不收敛")
                                .small()
                                .color(egui::Color32::from_rgb(220, 150, 40)),
                        )
                        .on_hover_text(
                            "实测 5s 片段用 av1_nvenc 压 900k 只出 596k、QP 反而更高；10s 起正常",
                        );
                    }
                    ui.label("片段抽样");
                    ui.add(
                        egui::DragValue::new(&mut self.clip_skip)
                            .range(1..=50)
                            .suffix(" 帧取 1"),
                    )
                    .on_hover_text("1 = 逐帧比较（默认）；调大更快，但跳帧会让 VMAF 偏高");
                    ui.separator();
                    ui.label("随机片段");
                    ui.add(
                        egui::DragValue::new(&mut self.random_clips)
                            .range(0..=30)
                            .suffix(" 段"),
                    )
                    .on_hover_text(
                        ">0 时按 seed 分层随机取整片片段（覆盖全片），忽略下面的手动起点；0 = 关闭",
                    );
                    ui.add_enabled(
                        self.random_clips > 0,
                        egui::DragValue::new(&mut self.seed)
                            .range(0..=crate::SEED_MAX)
                            .prefix("seed "),
                    )
                    .on_hover_text(
                        "同 seed 可复现；0 = 每次开始时自动换一组（生成的实际值会写进日志与 CSV）",
                    );
                    if ui
                        .add_enabled(self.random_clips > 0, egui::Button::new("换一组"))
                        .on_hover_text("生成一个新 seed，值会留在框里，想复现就记着它")
                        .clicked()
                    {
                        self.seed = crate::random_seed();
                    }
                });
                ui.horizontal(|ui| {
                    if self.random_clips > 0 {
                        let mut line = format!(
                            "随机模式：{} 段 × {:.1}s，忽略手动起点",
                            self.random_clips, self.clip
                        );
                        if self.seed == 0 {
                            line.push_str("；seed 将在点「开始搜索」时生成并写进日志");
                        } else if let Some(m) = &self.meta {
                            let rc = crate::RandomClips::new(self.random_clips, self.seed);
                            let starts = crate::random_starts(m.duration, self.clip, rc);
                            let head: Vec<String> =
                                starts.iter().take(3).map(|s| crate::fmt_time(*s)).collect();
                            if !head.is_empty() {
                                line.push_str(&format!("；起点预览 {}", head.join(" / ")));
                                if starts.len() > 3 {
                                    line.push_str(" …");
                                }
                            }
                        }
                        ui.label(egui::RichText::new(line).small().weak());
                    } else {
                        ui.label("采样起点(逗号分隔)");
                        ui.text_edit_singleline(&mut self.at_text);
                        ui.checkbox(&mut self.use_center, "追加视频正中片段");
                    }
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
                // 搜索算法：默认曲线逼近，可切回原二分。选择会随偏好持久化。
                ui.horizontal(|ui| {
                    ui.label("搜索算法");
                    ui.radio_value(&mut self.use_curve, true, "曲线逼近（默认）")
                        .on_hover_text("默认算法：分散探 3 点拟合率失真曲线，解析求目标码率；目标越高越省探测");
                    ui.radio_value(&mut self.use_curve, false, "二分（逐次逼近）")
                        .on_hover_text("原算法：粗扫 + 多次二分，稳定通用");
                });
                // 自定义 ffmpeg 编码参数：原样追加到编码命令的 tuning/rc 之后
                ui.horizontal(|ui| {
                    ui.label("ffmpeg 参数");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ffmpeg_extra)
                            .hint_text(r#"-x264-params "keyint=30:min-keyint=30""#)
                            .desired_width(420.0),
                    )
                    .on_hover_text(
                        "追加给 ffmpeg 的自定义编码参数，可覆盖预设的编码参数；\
                         用引号包裹含空格的值。搜索片段与全片压缩都会带上。\
                         不影响输出路径、-y、pix_fmt 等程序控制项。留空 = 不追加。",
                    );
                    if !self.ffmpeg_extra.trim().is_empty() {
                        let n = crate::split_ffmpeg_args(&self.ffmpeg_extra).len();
                        ui.label(format!("{n} 项")).on_hover_text(
                            "实际拆出的参数个数（按空格拆分，引号内的空格不拆）",
                        );
                    }
                    // 最优压缩：按编码器填入实测最优参数到输入框，并把 tune 框的 hq 改成 uhq。
                    // tune 走界面已有的 tune 框（tuning_args 会生成 -tune），不在追加参数里
                    // 重复写一条 -tune。只填参数、不自动开跑。
                    // 参数来自三段素材 36 组实测：AV1 的 temporal-aq / tf_level /
                    // spatial-aq 等有效；HEVC 的 bf 0 与 tune uhq 冲突，spatial-aq 有害。
                    if ui
                        .button("最优压缩")
                        .on_hover_text(
                            "按当前编码器填入实测最优参数到上方输入框，并把 tune 框改为 uhq；\
                             不会自动开始。确认参数后请点「开始搜索」。\
                             AV1: tune=uhq + rc-lookahead + temporal-aq + tf_level + spatial-aq；\
                             HEVC: tune=uhq + rc-lookahead + temporal-aq（bf 0 与 uhq 冲突）。",
                        )
                        .clicked()
                    {
                        let codec = self
                            .encoders
                            .get(self.enc_idx)
                            .map(|e| e.name.clone())
                            .unwrap_or_default();
                        let best = optimal_encode_params(&codec);
                        if let Some(p) = best {
                            self.ffmpeg_extra = p.to_string();
                            if codec.ends_with("nvenc") {
                                self.tune = "uhq".into();
                            }
                            self.log
                                .push(format!("最优压缩：已填入 {codec} 最优参数，tune=uhq（未开始）"));
                            self.log.push(format!("  tune uhq + {p}"));
                            self.log.push("  确认后点「开始搜索」即可".into());
                        } else {
                            self.log.push(format!("最优压缩：编码器 {codec} 没有实测最优参数"));
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let is_sw = self
                        .encoders
                        .get(self.enc_idx)
                        .map(|e| e.kind == crate::EncoderKind::Software)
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
                    ui.label("上限");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bitrate_max_expr)
                            .desired_width(90.0)
                            .hint_text("0=自动"),
                    ).on_hover_text("可填 kbps（如 8000）、百分数（如 50%）或小数（如 0.5 = 原片 50%）");
                    let src = self.meta.as_ref().and_then(|m| m.bitrate_kbps);
                    let parsed = crate::parse_cap_input(&self.bitrate_max_expr, src);
                    let hint = match (&self.meta, parsed) {
                        (Some(m), Some(k)) => format!("= {k} kbps（原片 {} kbps）", m.bitrate_kbps.unwrap_or(0)),
                        (Some(m), None) => format!("0/auto = 原片 75% ≈ {} kbps", crate::auto_cap_kbps(m)),
                        (None, Some(k)) => format!("= {k} kbps"),
                        (None, None) => "原片码率未知，50%/0.5 会退回自动上限".to_string(),
                    };
                    ui.label(hint);
                });
            });

            ui.separator();

            ui.horizontal(|ui| {
                let can_start = !self.running
                    && !self.detecting
                    && !self.full_encoding
                    && !self.full_measuring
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
                let busy = self.running
                    || self.full_encoding
                    || self.full_measuring
                    || self.audio_busy;
                if busy {
                    let label = if self.stop_armed { "立即终止" } else { "停止" };
                    let btn = egui::Button::new(
                        egui::RichText::new(label).color(egui::Color32::WHITE).strong(),
                    )
                    .fill(egui::Color32::from_rgb(190, 48, 48));
                    if ui.add(btn).on_hover_text(
                        "第一次：软停，当前 ffmpeg 跑完就退出；再点一次：立即杀掉 ffmpeg",
                    ).clicked() {
                        if !self.stop_armed {
                            self.stop_armed = true;
                            self.cancel.store(true, Ordering::Relaxed);
                            crate::request_stop(false);
                            self.log.push("已请求停止：当前步骤跑完就退出；再点一次立即终止".into());
                        } else {
                            crate::request_stop(true);
                            self.log.push("立即终止：已杀掉当前 ffmpeg 进程".into());
                        }
                    }
                }
                if self.running {
                    ui.spinner();
                    ui.label("搜索中…");
                }
            });

            if self.running
                || (self.progress > 0.0
                    && !self.full_encoding
                    && !self.audio_busy
                    && !self.full_measuring)
            {
                ui.add(egui::ProgressBar::new(self.progress).show_percentage());
            }

            ui.separator();
            ui.label("结果");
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
                            ui.strong("实际 kbps");
                            ui.strong("VMAF");
                            ui.strong("PSNR");
                            ui.strong("SSIM");
                            ui.strong("XPSNR");
                            ui.strong("状态");
                            ui.end_row();
                            for r in &self.rows {
                                ui.label(&r.label);
                                ui.label(crate::fmt_time(r.start));
                                ui.label(r.kbps.to_string());
                                if r.actual_kbps > 0 {
                                    ui.label(r.actual_kbps.to_string());
                                } else {
                                    ui.weak("—");
                                }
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
                        if let Some(warn) = crate::recommendation_caveat(&self.rows) {
                            ui.label(
                                egui::RichText::new(warn)
                                    .small()
                                    .color(egui::Color32::from_rgb(220, 150, 40)),
                            );
                        }
                    }
                });

            ui.separator();
            ui.label(egui::RichText::new("全片处理").strong());
            ui.label(
                egui::RichText::new(
                    "按下面的码率压整片，再测 VMAF/PSNR（抽样填的是上限，窗口越短自动越密；起点+时长放不下时自动从头测）",
                )
                .small()
                .weak(),
            );
            let idle = !self.detecting
                && !self.running
                && !self.full_encoding
                && !self.full_measuring
                && !self.audio_busy;
            let mut do_enc = false;
            let mut do_meas = false;
            let mut do_audio_enc = false;
            let has_input = self.video.is_some() || self.audio_input.is_some();
            ui.horizontal(|ui| {
                if self.audio_target == crate::audio::AudioTarget::Video {
                    ui.label("码率");
                    ui.add(
                        egui::DragValue::new(&mut self.full_kbps)
                            .range(0..=200000)
                            .suffix(" kbps"),
                    );
                }
                ui.label("抽样");
                ui.add(
                    egui::DragValue::new(&mut self.full_skip)
                        .range(1..=60)
                        .suffix(" 帧取 1"),
                );
                ui.label("起点");
                ui.add(
                    egui::DragValue::new(&mut self.full_measure_start)
                        .range(0.0..=86_400.0)
                        .speed(10.0)
                        .suffix(" s"),
                )
                .on_hover_text(
                    "全片测量从第 N 秒开始（0 = 从头）。起点 + 时长超出片长时自动改为从头测，\
                     不会只测个尾巴。原片和成品同步 seek，帧仍对齐；只影响测量，不影响压缩。",
                );
                ui.label("时长");
                ui.add(
                    egui::DragValue::new(&mut self.full_measure_sec)
                        .range(0.0..=86_400.0)
                        .speed(10.0)
                        .suffix(" s"),
                )
                .on_hover_text(
                    "从起点开始最多测 N 秒（默认 600s = 10 分钟）；长片全量比较太慢。\
                     设 0 = 测到片尾。抽样会跟着窗口自动加密；只影响测量，不影响压缩。",
                );
                // 压缩按钮固定在「全片处理」区，文案随处理目标变化
                match self.audio_target {
                    crate::audio::AudioTarget::Audio => {
                        if ui
                            .add_enabled(
                                idle && has_input,
                                egui::Button::new("压缩音轨并输出"),
                            )
                            .on_disabled_hover_text("先用顶部按钮选一个视频或音频文件")
                            .clicked()
                        {
                            do_audio_enc = true;
                        }
                    }
                    crate::audio::AudioTarget::Video => {
                        if ui
                            .add_enabled(idle && has_input && self.full_kbps > 0, egui::Button::new("全片压缩"))
                            .on_disabled_hover_text("先选视频、跑一次搜索得到建议码率（或手填码率）")
                            .clicked()
                        {
                            do_enc = true;
                        }
                    }
                    crate::audio::AudioTarget::Both => {
                        if ui
                            .add_enabled(idle && has_input, egui::Button::new("压缩画面 + 音轨"))
                            .on_disabled_hover_text("先用顶部按钮选一个视频文件")
                            .clicked()
                        {
                            do_audio_enc = true;
                        }
                    }
                }
                let has_out = self.full_out.as_ref().map(|p| p.is_file()).unwrap_or(false);
                if ui
                    .add_enabled(idle && has_out, egui::Button::new("全片测量"))
                    .on_disabled_hover_text("先压出成品；成品被删掉后也要重压")
                    .clicked()
                {
                    do_meas = true;
                }
                if self.full_encoding || self.audio_busy {
                    ui.spinner();
                    ui.label("压缩中…");
                    if let Some(s) = &self.encode_status {
                        ui.label(egui::RichText::new(s).small().weak());
                    }
                    // 已用（剩余）/ 预计总时长：按已用时与当前进度线性外推
                    if let Some(started) = self.encode_started {
                        let eta = encode_eta_text(
                            started.elapsed().as_secs_f64(),
                            self.progress as f64,
                        );
                        ui.label(egui::RichText::new(eta).small().weak())
                            .on_hover_text("从压缩开始计时；剩余/预计按当前进度线性外推，仅供参考");
                        ui.ctx().request_repaint();
                    }
                } else if self.full_measuring {
                    ui.spinner();
                    ui.label("测量中…");
                }
            });
            if self.full_encoding || self.audio_busy {
                ui.add(egui::ProgressBar::new(self.progress).show_percentage());
            }
            ui.checkbox(&mut self.auto_full, "搜索出达标码率后自动压全片")
                .on_hover_text(
                    "搜索一结束就用建议码率开始全片压缩；没有达标片段时按下面的「按上限压」开关处理",
                );
            ui.checkbox(
                &mut self.cap_fallback,
                "没达标时按上限压",
            )
            .on_hover_text(
                "默认开：所有片段都没达标时，按搜索上限码率压全片；关掉则跳过本文件、继续批处理队列。\
                 两种情况都会在源视频目录写 errorlog（没达标本身就是异常，都要留痕）",
            );
            ui.checkbox(&mut self.auto_measure, "压完全片后自动测量")
                .on_hover_text(
                    "全片压缩一结束就对成品测 VMAF/PSNR，不用再点「全片测量」；手动测量仍可用",
                );
            ui.checkbox(&mut self.keep_partial, "停止时保留半成品")
                .on_hover_text(
                    "默认关：强停后删掉未完成的输出文件，避免被当成可用成品；勾上则保留供排查",
                );
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.full_keep, "输出压缩后全片")
                    .on_hover_text(
                        "勾选：成品留在输出目录；不勾：压到临时目录，测完随程序退出清理",
                    );
                if self.full_keep {
                    let dir = self.full_out_dir.clone().or_else(|| {
                        self.video
                            .as_ref()
                            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                    });
                    #[cfg(not(target_os = "android"))]
                    if ui.button("选择文件夹…").clicked()
                        && let Some(d) = platform::pick_output_dir(dir.as_deref()) {
                            self.full_out_dir = Some(d);
                        }
                    let text = dir
                        .as_ref()
                        .map(|d| d.display().to_string())
                        .unwrap_or_else(|| "（先选择视频）".into());
                    ui.label(egui::RichText::new(text).small().weak());
                } else {
                    ui.label(
                        egui::RichText::new("临时文件，程序退出后自动清理")
                            .small()
                            .weak(),
                    );
                }
            });
            ui.horizontal(|ui| {
                ui.label("暂存目录");
                let changed = ui
                    .text_edit_singleline(&mut self.temp_dir)
                    .on_hover_text(
                        "压缩中间成品、频谱取样 wav、测量工作目录都放这里（退出自动清理子目录）。\n\
                         留空 = 程序所在目录下的 VideoTemp（避免占用 C 盘）；也可填 D:\\AVT-Temp 等绝对路径",
                    )
                    .changed();
                #[cfg(not(target_os = "android"))]
                if ui.button("选择…").clicked()
                    && let Some(d) = platform::pick_output_dir(None) {
                        self.temp_dir = d.display().to_string();
                    }
                if changed {
                    self.apply_temp_root();
                }
                ui.label(
                    egui::RichText::new(format!("→ {}", crate::temp_root().display()))
                        .small()
                        .weak(),
                )
                .on_hover_text("当前实际生效的暂存根目录（环境变量 AVT_TEMP_DIR 优先级最高）");
            });
            if let Some(p) = &self.full_out {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("成品").small());
                    ui.label(egui::RichText::new(p.display().to_string()).small().weak());
                    if ui.small_button("打开所在文件夹").clicked() {
                        platform::reveal_in_explorer(p);
                    }
                });
            }
            if let Some(r) = &self.full_report {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(r.summary()).small().strong());
                    if ui.small_button("打开所在文件夹").clicked() {
                        platform::reveal_in_explorer(&r.output);
                    }
                });
            }
            if do_enc {
                self.start_full_encode();
            }
            if do_audio_enc {
                self.start_audio_encode();
            }
            if do_meas {
                self.start_full_measure();
            }

            ui.separator();
            // ---- 音轨设置：文件与处理目标都在上方，这里只放音轨参数 ----
            if self.audio_target != crate::audio::AudioTarget::Video {
                let input = self.video.clone().or_else(|| self.audio_input.clone());
                egui::CollapsingHeader::new(format!(
                    "音轨设置 · Opus（默认 75k） — 当前目标：{}",
                    self.audio_target.label()
                ))
                .id_salt("audio_section")
                .default_open(true)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("分析时长");
                        ui.add(egui::DragValue::new(&mut self.audio_seconds).range(5.0..=120.0));
                        ui.label("秒");
                        ui.checkbox(&mut self.skip_audio_eval, "跳过测评（直接默认 75k）")
                            .on_hover_text("勾选后不跑频谱分析，直接用 75k 压缩；省几秒");
                        ui.checkbox(&mut self.audio_manual, "手动指定码率");
                        if self.audio_manual {
                            ui.add(egui::DragValue::new(&mut self.audio_force_kbps).range(32..=512));
                            ui.label("kbps");
                        }
                    });
                    if self.audio_target == crate::audio::AudioTarget::Audio {
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(
                                &mut self.audio_video_mux,
                                "视频输入：音轨替换后封装回新视频",
                            )
                            .on_hover_text(
                                "勾上时选视频会抽取音轨压缩，画面 stream copy 不重编码，输出 .mkv；取消则只输出 .opus 音轨",
                            );
                            ui.label(egui::RichText::new("画面零损失").small().weak());
                        });
                    }
                    if let Some(rec) = &self.audio_rec {
                        ui.horizontal_wrapped(|ui| {
                            ui.strong(format!("推荐 {} kbps", rec.kbps));
                            ui.label(egui::RichText::new(&rec.reason).small().weak());
                        });
                        if let Some(w) = &rec.warning {
                            ui.colored_label(self.th.warn, w);
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        let analyze = ui.add_enabled(
                            !self.audio_analyzing
                                && !self.audio_busy
                                && !self.skip_audio_eval
                                && input.is_some(),
                            egui::Button::new("测评并推荐"),
                        );
                        if analyze.clicked() {
                            self.start_audio_analyze();
                        }
                        if self.audio_analyzing {
                            ui.spinner();
                            ui.label("测评中…");
                        }
                    });
                    ui.label(
                        egui::RichText::new(
                            "压缩按钮在上方「全片处理」区。音轨规则：默认 75k；谱平坦度 ≥0.003 升 96k，≥0.008 升 120k。输出同目录，绝不覆盖。",
                        )
                        .small()
                        .weak(),
                    );
                });
            }

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("日志");
                if ui
                    .button("↓ 底部")
                    .on_hover_text("滚动到最新一条日志")
                    .clicked()
                {
                    self.log_scroll_bottom = true;
                }
                if ui
                    .button("清空")
                    .on_hover_text("清掉全部日志（批处理时会保留上一个文件的记录，想清可以手动点这里）")
                    .clicked()
                {
                    self.log.clear();
                }
            });
            let do_scroll = self.log_scroll_bottom;
            self.log_scroll_bottom = false;
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .stick_to_bottom(true)
                .id_salt("log")
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                    if do_scroll {
                        ui.scroll_to_cursor(Some(egui::Align::Max));
                    }
                });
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
                            let Some(doc) = crate::encoder_doc(&e.name) else {
                                continue;
                            };
                            shown += 1;
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.strong(&e.label);
                                ui.weak(&e.name);
                                if !e.usable {
                                    ui.colored_label(self.th.muted, "不可用");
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
