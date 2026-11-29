use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub mod docs;
pub use docs::{DOC_NAMES, EncoderDoc, encoder_doc};

pub const FFMPEG_CANDIDATES: &[&str] = &[
    r"E:\AI-models\ffmpeg-v1\ffmpeg-master-latest-win64-gpl-shared\bin\ffmpeg.exe",
    r"E:\AI-models\_installers\_ffmpeg\ffmpeg-9.1-full_build\bin\ffmpeg.exe",
];

const HW_BACKENDS: &[&str] = &[
    "nvenc",
    "qsv",
    "amf",
    "vaapi",
    "videotoolbox",
    "mf",
    "vulkan",
    "d3d12va",
];
const HW_CODECS: &[&str] = &["av1", "hevc", "h264"];

pub const MODEL_CANDIDATES: &[&str] = &[
    "vmaf_v1.0.16_3d0h",
    "vmaf_v1.0.16_5d0h",
    "vmaf_v1.0.16_3d0h_2160",
    "vmaf_v1.0.16_1d5h_2160",
    "vmaf_v0.6.1",
];

#[derive(Clone, Debug)]
pub struct Meta {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// 原片视频码率（kbps）。ffprobe 报不出时为 None，自动上限会退回分辨率阶梯最高档。
    pub bitrate_kbps: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EncoderKind {
    Hardware,
    Software,
}

#[derive(Clone, Debug)]
pub struct EncoderInfo {
    pub name: String,
    pub label: String,
    pub kind: EncoderKind,
    pub usable: bool,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub name: String,
    pub usable: bool,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub input: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub at: Vec<String>,
    pub center: bool,
    pub clip: f64,
    pub threshold: f64,
    pub model: String,
    pub codec: String,
    pub preset: String,
    pub tune: String,
    pub bitrate_min: Option<u32>,
    pub bitrate_max: Option<u32>,
    pub max_iter: usize,
    /// 并行度；0 = 自动。仅软件编码器生效，硬件编码固定串行。
    pub parallel: usize,
    /// 外部取消标志
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug)]
pub struct CancelledError;

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "已取消")
    }
}

impl std::error::Error for CancelledError {}

pub struct SearchOutcome {
    pub meta: Meta,
    pub rows: Vec<Row>,
    pub cancelled: bool,
}

fn is_cancelled(cfg: &SearchConfig) -> bool {
    cfg.cancel
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(false)
}

pub fn auto_parallel() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 4).clamp(1, 4))
        .unwrap_or(1)
}

pub fn effective_parallel(cfg: &SearchConfig) -> usize {
    let is_sw = matches!(encoder_kind_of(&cfg.codec), EncoderKind::Software);
    if !is_sw {
        return 1;
    }
    if cfg.parallel == 0 {
        auto_parallel()
    } else {
        cfg.parallel.clamp(1, 16)
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub clip: usize,
    pub label: String,
    pub start: f64,
    pub end: f64,
    pub kbps: u32,
    pub model: String,
    pub vmaf: f64,
    pub pass: bool,
    pub trials: Vec<(u32, f64)>,
}

impl Row {
    pub fn csv_header() -> &'static str {
        "clip,label,start_sec,end_sec,bitrate_kbps,model,vmaf,pass,trials"
    }

    pub fn to_csv_line(&self) -> String {
        let trials = self
            .trials
            .iter()
            .map(|(k, v)| format!("{k}:{v:.3}"))
            .collect::<Vec<_>>()
            .join(";");
        format!(
            "{},{},{:.3},{:.3},{},{},{:.3},{},{}",
            self.clip,
            self.label,
            self.start,
            self.end,
            self.kbps,
            self.model,
            self.vmaf,
            if self.pass { "yes" } else { "no" },
            trials
        )
    }
}

#[derive(Deserialize)]
struct ProbeOut {
    streams: Vec<ProbeStream>,
    format: ProbeFormat,
}

#[derive(Deserialize)]
struct ProbeStream {
    width: u32,
    height: u32,
    #[serde(default)]
    avg_frame_rate: String,
    #[serde(default)]
    r_frame_rate: String,
    #[serde(default)]
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: String,
    #[serde(default)]
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct VmafLog {
    pooled_metrics: PooledMetrics,
}

#[derive(Deserialize)]
struct PooledMetrics {
    vmaf: VmafScore,
}

#[derive(Deserialize)]
struct VmafScore {
    mean: f64,
}

pub fn parse_time(s: &str) -> Result<f64> {
    let s = s.trim();
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        let nums: Result<Vec<f64>> = parts
            .iter()
            .map(|p| {
                p.parse::<f64>()
                    .map_err(|e| anyhow!("时间格式错误 {s}: {e}"))
            })
            .collect();
        let n = nums?;
        return match n.len() {
            2 => Ok(n[0] * 60.0 + n[1]),
            3 => Ok(n[0] * 3600.0 + n[1] * 60.0 + n[2]),
            _ => Err(anyhow!("时间格式错误: {s}")),
        };
    }
    s.parse::<f64>()
        .map_err(|e| anyhow!("时间格式错误 {s}: {e}"))
}

fn parse_ratio(s: &str) -> Option<f64> {
    let mut it = s.split('/');
    let a: f64 = it.next()?.parse().ok()?;
    let b: f64 = it.next()?.parse().ok()?;
    if b == 0.0 {
        None
    } else {
        Some(a / b)
    }
}

pub fn fmt_time(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

pub fn coarse_rates(width: u32, height: u32) -> Vec<u32> {
    let area = width as u64 * height as u64;
    if area >= 3840 * 2160 {
        vec![2000, 4000, 8000, 16000, 32000, 64000]
    } else if area >= 2560 * 1440 {
        vec![1500, 3000, 6000, 12000, 24000, 48000]
    } else if area >= 1920 * 1080 {
        vec![800, 1500, 3000, 6000, 12000, 24000]
    } else if area >= 1280 * 720 {
        vec![500, 1000, 2000, 4000, 8000, 16000]
    } else {
        vec![300, 600, 1200, 2400, 4800, 9600]
    }
}

/// 自动码率上限：原片码率的 75%。压缩测试里超过原片码率没有意义。
/// 探测不到原片码率时退回分辨率阶梯的最高档，保持旧行为。
pub fn auto_cap_kbps(meta: &Meta) -> u32 {
    match meta.bitrate_kbps {
        Some(b) => ((b as u64 * 75) / 100).max(100) as u32,
        None => *coarse_rates(meta.width, meta.height).last().unwrap_or(&9600),
    }
}

pub fn recommend_model(width: u32, height: u32, fps: f64) -> &'static str {
    if width >= 3840 || height >= 2160 {
        "vmaf_v1.0.16_1d5h_2160"
    } else if fps >= 50.0 && width >= 1920 {
        "vmaf_v1.0.16_5d0h"
    } else {
        "vmaf_v1.0.16_3d0h"
    }
}

pub fn encoder_label(name: &str) -> String {
    match name {
        "libx264" => return "H.264 · x264 (CPU)".into(),
        "libx265" => return "HEVC · x265 (CPU)".into(),
        "libsvtav1" => return "AV1 · SVT-AV1 (CPU)".into(),
        "libaom-av1" => return "AV1 · libaom (CPU)".into(),
        "librav1e" => return "AV1 · rav1e (CPU)".into(),
        "libvpx-vp9" => return "VP9 · libvpx (CPU)".into(),
        "libvvenc" => return "H.266 · vvenc (CPU)".into(),
        _ => {}
    }
    let (codec, backend) = name.split_once('_').unwrap_or((name, ""));
    let c = match codec {
        "av1" => "AV1",
        "hevc" => "HEVC",
        "h264" => "H.264",
        other => other,
    };
    let b = match backend {
        "nvenc" => "NVIDIA NVENC",
        "qsv" => "Intel QSV",
        "amf" => "AMD AMF",
        "vaapi" => "VAAPI",
        "videotoolbox" => "VideoToolbox",
        "mf" => "MediaFoundation",
        "vulkan" => "Vulkan",
        "d3d12va" => "D3D12VA",
        other => other,
    };
    format!("{c} · {b}")
}

pub fn is_hw_encoder(name: &str) -> bool {
    HW_CODECS
        .iter()
        .any(|c| name.starts_with(&format!("{c}_")))
        && HW_BACKENDS.iter().any(|b| name.ends_with(b))
}

pub const SW_ENCODERS: &[&str] = &[
    "libx264",
    "libx265",
    "libsvtav1",
    "libaom-av1",
    "librav1e",
    "libvpx-vp9",
    "libvvenc",
];

pub fn is_software_encoder(name: &str) -> bool {
    SW_ENCODERS.contains(&name)
}

pub fn encoder_kind_of(name: &str) -> EncoderKind {
    if is_software_encoder(name) {
        EncoderKind::Software
    } else {
        EncoderKind::Hardware
    }
}

/// 各编码器的默认 preset（空字符串表示该封装器不吃 preset，走自身默认）。
pub fn default_preset(codec: &str) -> &'static str {
    match codec {
        c if c.ends_with("nvenc") => "p6",
        c if c.ends_with("qsv") => "medium",
        c if c.ends_with("amf") => "quality",
        "libx264" | "libx265" => "medium",
        "libsvtav1" => "6",
        "libaom-av1" => "6",
        "librav1e" => "6",
        "libvpx-vp9" => "2",
        "libvvenc" => "medium",
        _ => "",
    }
}

/// 该编码器可选的 preset 取值；返回空切片表示不支持（GUI 退化成文本框）。
pub fn preset_choices(codec: &str) -> &'static [&'static str] {
    match codec {
        c if c.ends_with("nvenc") => &["p1", "p2", "p3", "p4", "p5", "p6", "p7"],
        c if c.ends_with("qsv") => &[
            "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
        ],
        c if c.ends_with("amf") => &["speed", "balanced", "quality"],
        "libx264" | "libx265" => &[
            "ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower",
            "veryslow",
        ],
        "libsvtav1" => &["0", "2", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13"],
        "libaom-av1" => &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        "librav1e" => &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"],
        "libvpx-vp9" => &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        "libvvenc" => &["faster", "fast", "medium", "slow", "slower"],
        _ => &[],
    }
}

/// 按编码器生成 preset/tune 参数。不同封装器的选项名不一样，不能一律用 `-preset`：
/// NVENC/QSV 用 `-preset`，AMF 用 `-quality`，libaom 用 `-cpu-used`，rav1e 用 `-speed`。
pub fn tuning_args(codec: &str, preset: &str, tune: &str) -> Vec<String> {
    let p = if preset.trim().is_empty() {
        default_preset(codec)
    } else {
        preset.trim()
    };
    if p.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<String> = Vec::new();
    if codec.ends_with("nvenc") {
        let t = if tune.trim().is_empty() { "hq" } else { tune.trim() };
        v.extend(["-preset".to_string(), p.to_string()]);
        v.extend(["-tune".to_string(), t.to_string()]);
        v.extend(["-rc".to_string(), "vbr".to_string()]);
    } else if codec.ends_with("qsv") {
        v.extend(["-preset".to_string(), p.to_string()]);
    } else if codec.ends_with("amf") {
        v.extend(["-quality".to_string(), p.to_string()]);
    } else if codec == "libaom-av1" {
        v.extend(["-cpu-used".to_string(), p.to_string()]);
    } else if codec == "librav1e" {
        v.extend(["-speed".to_string(), p.to_string()]);
    } else if codec == "libvpx-vp9" {
        v.extend([
            "-deadline".to_string(),
            "good".to_string(),
            "-cpu-used".to_string(),
            p.to_string(),
        ]);
    } else if !preset_choices(codec).is_empty() {
        v.extend(["-preset".to_string(), p.to_string()]);
    }
    v
}

fn run_cmd(cmd: &mut Command) -> Result<Output> {
    let out = cmd
        .output()
        .with_context(|| format!("无法启动命令: {cmd:?}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = err.lines().rev().take(15).collect::<Vec<_>>().join("\n");
        bail!("命令失败: {cmd:?}\n{tail}");
    }
    Ok(out)
}

fn run_timeout(mut cmd: Command, secs: u64) -> Option<Output> {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if start.elapsed() >= Duration::from_secs(secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub fn has_libvmaf(ffmpeg: &Path) -> bool {
    Command::new(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("libvmaf"))
        .unwrap_or(false)
}

pub fn find_ffmpeg(explicit: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    let mut candidates: Vec<PathBuf> = match explicit {
        Some(p) => vec![p.to_path_buf()],
        None => {
            let mut v: Vec<PathBuf> = FFMPEG_CANDIDATES.iter().map(PathBuf::from).collect();
            let exe_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
            if let Some(p) = which_in_path(exe_name) {
                v.push(p);
            }
            v
        }
    };
    candidates.dedup();
    let mut fallback: Option<(PathBuf, PathBuf)> = None;
    for exe in candidates {
        if exe.is_file() {
            let probe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
            let probe = exe.with_file_name(probe_name);
            if has_libvmaf(&exe) {
                return Ok((exe, probe));
            }
            if fallback.is_none() {
                fallback = Some((exe, probe));
            }
        }
    }
    fallback.ok_or_else(|| anyhow!("找不到 ffmpeg；用 --ffmpeg 显式指定路径"))
}

pub fn version_line(ffmpeg: &Path) -> String {
    Command::new(ffmpeg)
        .arg("-version")
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(|s| s.to_string())
        })
        .unwrap_or_default()
}

pub fn probe_video(ffprobe: &Path, src: &Path) -> Result<Meta> {
    let out = run_cmd(
        Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,r_frame_rate,avg_frame_rate,bit_rate:format=duration,bit_rate",
                "-of",
                "json",
            ])
            .arg(src),
    )?;
    let text = String::from_utf8_lossy(&out.stdout);
    let data: ProbeOut = serde_json::from_str(&text).context("ffprobe JSON 解析失败")?;
    let st = data
        .streams
        .first()
        .ok_or_else(|| anyhow!("视频没有视频流"))?;
    let rate = if !st.avg_frame_rate.is_empty() && st.avg_frame_rate != "0/0" {
        &st.avg_frame_rate
    } else {
        &st.r_frame_rate
    };
    let fps = parse_ratio(rate).unwrap_or(30.0);
    let duration: f64 = data.format.duration.parse().context("视频时长解析失败")?;
    if duration <= 0.0 {
        bail!("视频时长无效");
    }

    // 原片码率：容器 → 视频流 → 文件大小÷时长，逐级回退
    let parsed = |s: &Option<String>| {
        s.as_deref()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
    };
    let from_size = fs::metadata(src)
        .ok()
        .map(|m| (m.len() as f64 * 8.0 / duration) as u64)
        .filter(|v| *v > 0);
    let bitrate_kbps = parsed(&data.format.bit_rate)
        .or_else(|| parsed(&st.bit_rate))
        .or(from_size)
        .map(|bps| (bps / 1000).max(1) as u32);

    Ok(Meta {
        duration,
        width: st.width,
        height: st.height,
        fps,
        bitrate_kbps,
    })
}

pub fn detect_encoders(ffmpeg: &Path) -> Vec<EncoderInfo> {
    let out = match Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
    {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut names: Vec<(String, EncoderKind)> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 2 {
            let name = f[1];
            let kind = if is_hw_encoder(name) {
                Some(EncoderKind::Hardware)
            } else if is_software_encoder(name) {
                Some(EncoderKind::Software)
            } else {
                None
            };
            if let Some(k) = kind {
                if !names.iter().any(|(n, _)| n == name) {
                    names.push((name.to_string(), k));
                }
            }
        }
    }

    let mut infos: Vec<EncoderInfo> = Vec::new();
    for chunk in names.chunks(4) {
        let batch: Vec<EncoderInfo> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(name, kind)| {
                    s.spawn(move || {
                        let mut cmd = Command::new(ffmpeg);
                        cmd.args([
                            "-hide_banner",
                            "-loglevel",
                            "error",
                            "-f",
                            "lavfi",
                            "-i",
                            "testsrc=size=320x240:rate=1:duration=1",
                            "-frames:v",
                            "1",
                            "-vf",
                            "format=yuv420p",
                            "-c:v",
                        ])
                        .arg(name)
                        .args(["-f", "null", "-"]);
                        let ok = run_timeout(cmd, 15)
                            .map(|o| o.status.success())
                            .unwrap_or(false);
                        EncoderInfo {
                            label: encoder_label(name),
                            kind: *kind,
                            note: if ok {
                                String::new()
                            } else if *kind == EncoderKind::Hardware {
                                "硬件不支持或驱动不可用".into()
                            } else {
                                "构建缺少该编码器".into()
                            },
                            usable: ok,
                            name: name.clone(),
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| EncoderInfo {
                    name: String::new(),
                    label: "探测线程异常".into(),
                    kind: EncoderKind::Software,
                    usable: false,
                    note: "panic".into(),
                }))
                .collect()
        });
        infos.extend(batch);
    }
    sort_encoders(&mut infos);
    infos
}

/// 可用的排前面；同组内硬件优先，再按名称；不支持/不可用的沉到列表末尾。
pub fn sort_encoders(infos: &mut [EncoderInfo]) {
    infos.sort_by(|a, b| {
        b.usable
            .cmp(&a.usable)
            .then_with(|| {
                (a.kind == EncoderKind::Software).cmp(&(b.kind == EncoderKind::Software))
            })
            .then_with(|| a.label.cmp(&b.label))
    });
}

pub fn detect_models(ffmpeg: &Path) -> Vec<ModelInfo> {
    let mut models = Vec::new();
    for chunk in MODEL_CANDIDATES.chunks(3) {
        let batch: Vec<ModelInfo> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|name| {
                    s.spawn(move || {
                        let n: &str = name;
                        let mut cmd = Command::new(ffmpeg);
                        cmd.args([
                            "-hide_banner",
                            "-loglevel",
                            "error",
                            "-f",
                            "lavfi",
                            "-i",
                            "testsrc=size=1280x720:rate=1:duration=1",
                            "-f",
                            "lavfi",
                            "-i",
                            "testsrc=size=1280x720:rate=1:duration=1",
                            "-lavfi",
                        ])
                        .arg(format!("libvmaf=model=version={n}"))
                        .args(["-f", "null", "-"]);
                        let out = run_timeout(cmd, 30);
                        let (usable, note) = match out {
                            Some(o) => {
                                let err = String::from_utf8_lossy(&o.stderr).to_string();
                                if o.status.success() {
                                    (true, String::new())
                                } else if err.contains("could not load libvmaf model")
                                    || err.contains("no such built-in model")
                                {
                                    (false, "构建不支持".into())
                                } else if err.contains("too small") {
                                    (true, "需更高分辨率输入".into())
                                } else {
                                    (false, "探测失败".into())
                                }
                            }
                            None => (false, "探测超时".into()),
                        };
                        ModelInfo {
                            name: n.to_string(),
                            usable,
                            note,
                        }
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        models.extend(batch);
    }
    models
}

/// 把采样段切一次无损 FFV1 中间片段，后续所有码率试验复用，避免反复 seek 源。
pub fn make_ref_clip(cfg: &SearchConfig, start: f64, out: &Path) -> Result<()> {
    let mut cmd = Command::new(&cfg.ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-t")
        .arg(format!("{:.3}", cfg.clip))
        .arg("-i")
        .arg(&cfg.input)
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-c:v")
        .arg("ffv1")
        .arg("-level")
        .arg("3")
        .arg("-g")
        .arg("1")
        .arg("-y")
        .arg(out);
    run_cmd(&mut cmd)?;
    Ok(())
}

pub fn encode_clip(cfg: &SearchConfig, ref_clip: &Path, kbps: u32, out: &Path) -> Result<()> {
    let tuning = tuning_args(&cfg.codec, &cfg.preset, &cfg.tune);
    let build = |extra: &[String]| {
        let mut cmd = Command::new(&cfg.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(ref_clip)
            .arg("-an")
            .arg("-sn")
            .arg("-dn")
            .arg("-c:v")
            .arg(&cfg.codec);
        cmd.args(extra);
        cmd.arg("-b:v")
            .arg(format!("{kbps}k"))
            .arg("-maxrate")
            .arg(format!("{}k", kbps * 3 / 2))
            .arg("-bufsize")
            .arg(format!("{}k", kbps * 2))
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-fps_mode")
            .arg("passthrough")
            .arg("-y")
            .arg(out);
        cmd
    };

    let mut cmd = build(&tuning);
    match run_cmd(&mut cmd) {
        Ok(_) => Ok(()),
        // 某些 ffmpeg 构建 / 封装器不认这组 preset 参数，去掉后重试一次
        Err(first) if !tuning.is_empty() => {
            let mut retry = build(&[]);
            match run_cmd(&mut retry) {
                Ok(_) => Ok(()),
                Err(_) => Err(first),
            }
        }
        Err(e) => Err(e),
    }
}

pub fn measure_vmaf(
    ffmpeg: &Path,
    ref_clip: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
) -> Result<f64> {
    let log_name = format!("vmaf_{tag}.json");
    let log_path = work.join(&log_name);
    let _ = fs::remove_file(&log_path);
    let vf = format!(
        "[0:v]setpts=PTS-STARTPTS,fps={fps:.6},format=yuv420p[d];\
         [1:v]setpts=PTS-STARTPTS,fps={fps:.6},format=yuv420p[r];\
         [d][r]libvmaf=model=version={model}:log_fmt=json:log_path={log_name}"
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(enc)
        .arg("-i")
        .arg(ref_clip)
        .arg("-filter_complex")
        .arg(vf)
        .arg("-an")
        .arg("-f")
        .arg("null")
        .arg("-")
        .current_dir(work);
    run_cmd(&mut cmd)?;
    let text = fs::read_to_string(&log_path).context("libvmaf 未生成日志")?;
    let log: VmafLog = serde_json::from_str(&text).context("VMAF JSON 解析失败")?;
    Ok(log.pooled_metrics.vmaf.mean)
}

fn evaluate(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    cache: &mut HashMap<u32, f64>,
    trials: &mut Vec<(u32, f64)>,
    kbps: u32,
    log: &dyn Fn(&str),
) -> Result<f64> {
    if let Some(&v) = cache.get(&kbps) {
        return Ok(v);
    }
    let enc = work.join(format!("enc_{tag}_{kbps}.mkv"));
    encode_clip(cfg, ref_clip, kbps, &enc)?;
    let score = measure_vmaf(
        &cfg.ffmpeg,
        ref_clip,
        &enc,
        meta.fps,
        work,
        &format!("{tag}_{kbps}"),
        &cfg.model,
    )?;
    cache.insert(kbps, score);
    trials.push((kbps, (score * 1000.0).round() / 1000.0));
    log(&format!("{kbps:>6} kbps -> VMAF {score:.2}"));
    let _ = fs::remove_file(&enc);
    Ok(score)
}

/// 并行评估一批独立码率点；单点失败会中止整批。
#[allow(clippy::too_many_arguments)]
fn eval_points(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    cache: &HashMap<u32, f64>,
    points: &[u32],
    parallel: usize,
    log: &dyn Fn(&str),
) -> Result<Vec<(u32, f64)>> {
    let todo: Vec<u32> = points
        .iter()
        .copied()
        .filter(|p| !cache.contains_key(p))
        .collect();
    if todo.is_empty() {
        return Ok(Vec::new());
    }
    let parallel = parallel.max(1);
    let mut out = Vec::new();
    for chunk in todo.chunks(parallel) {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        let results: Vec<Result<(u32, f64)>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&kbps| {
                    s.spawn(move || -> Result<(u32, f64)> {
                        let enc = work.join(format!("enc_{tag}_{kbps}.mkv"));
                        encode_clip(cfg, ref_clip, kbps, &enc)?;
                        let score = measure_vmaf(
                            &cfg.ffmpeg,
                            ref_clip,
                            &enc,
                            meta.fps,
                            work,
                            &format!("{tag}_{kbps}"),
                            &cfg.model,
                        )?;
                        let _ = fs::remove_file(&enc);
                        Ok((kbps, score))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("编码线程异常退出"))))
                .collect()
        });
        for r in results {
            let (k, s) = r?;
            log(&format!("{k:>6} kbps -> VMAF {s:.2}"));
            out.push((k, s));
        }
    }
    Ok(out)
}

fn search_one(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    log: &dyn Fn(&str),
) -> Result<(u32, f64, Vec<(u32, f64)>)> {
    // 上限：显式指定优先；否则取原片码率的 75%（压缩测试不需要超过原片）
    let cap = cfg.bitrate_max.unwrap_or_else(|| auto_cap_kbps(meta));
    let min = cfg.bitrate_min.unwrap_or(0);
    if min > cap {
        bail!(
            "码率下限 {min} kbps 高于上限 {cap} kbps\
             （上限默认取原片码率的 75%，可用 --bitrate-max 覆盖）"
        );
    }

    let mut rates: Vec<u32> = coarse_rates(meta.width, meta.height)
        .into_iter()
        .filter(|&r| r <= cap)
        .filter(|&r| r >= min)
        .collect();
    // 阶梯最高点够不到上限时补一个上限点，避免搜索区间被截短
    if rates.last() != Some(&cap) {
        rates.push(cap);
    }
    rates.sort_unstable();
    rates.dedup();
    if rates.is_empty() {
        rates.push(cap);
    }

    let mut cache: HashMap<u32, f64> = HashMap::new();
    let mut trials: Vec<(u32, f64)> = Vec::new();

    let parallel = effective_parallel(cfg);
    let mut found: Option<u32> = None;
    for chunk in rates.chunks(parallel) {
        let res = eval_points(cfg, meta, ref_clip, tag, work, &cache, chunk, parallel, log)?;
        for &(k, s) in &res {
            cache.insert(k, s);
            trials.push((k, (s * 1000.0).round() / 1000.0));
            if found.is_none() && s >= cfg.threshold {
                found = Some(k);
            }
        }
        if found.is_some() {
            break;
        }
    }
    let mut hi = match found {
        Some(x) => x,
        None => {
            let last = *rates.last().unwrap();
            return Ok((last, cache[&last], trials));
        }
    };

    let idx = rates.iter().position(|&r| r == hi).unwrap_or(0);
    let mut lo = if idx > 0 {
        rates[idx - 1]
    } else {
        (rates[0] / 4).max(50)
    };
    if idx == 0 {
        while lo >= 50 && lo < hi {
            if is_cancelled(cfg) {
                return Err(CancelledError.into());
            }
            let s = evaluate(
                cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, lo, log,
            )?;
            if s < cfg.threshold {
                break;
            }
            hi = lo;
            let next = (lo / 2).max(50);
            if next >= lo {
                break;
            }
            lo = next;
        }
    }

    for _ in 0..cfg.max_iter {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        if hi <= lo || hi - lo <= (hi as f64 * 0.02).max(50.0) as u32 {
            break;
        }
        let mut mid = (lo + hi) / 2;
        if mid <= 0 || cache.contains_key(&mid) {
            mid += 1;
            if mid >= hi || cache.contains_key(&mid) {
                break;
            }
        }
        let s = evaluate(
            cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, mid, log,
        )?;
        if s >= cfg.threshold {
            hi = mid;
        } else {
            lo = mid;
        }
    }

    // VMAF 对码率并非严格单调：收敛后对达标点下方、不达标点上方各复验。
    let mut best = hi;
    for _ in 0..2 {
        let probe = (best as f64 * 0.97).round() as u32;
        if probe <= lo || probe >= best {
            break;
        }
        let s = evaluate(
            cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, probe, log,
        )?;
        if s >= cfg.threshold {
            best = probe;
        } else {
            lo = probe;
            break;
        }
    }
    let probe_up = (lo as f64 * 1.03).round() as u32;
    if probe_up > lo && probe_up < best {
        let s = evaluate(
            cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, probe_up, log,
        )?;
        if s >= cfg.threshold {
            best = probe_up;
        }
    }

    Ok((best, cache[&best], trials))
}

pub fn run_search<F, G>(cfg: &SearchConfig, log: F, progress: G) -> Result<SearchOutcome>
where
    F: Fn(&str),
    G: Fn(f32),
{
    if !cfg.input.is_file() {
        bail!("输入文件不存在: {}", cfg.input.display());
    }
    let meta = probe_video(&cfg.ffprobe, &cfg.input)?;
    match (meta.bitrate_kbps, cfg.bitrate_max) {
        (Some(src_br), None) => log(&format!(
            "原片码率约 {src_br} kbps，自动上限取其 75% = {} kbps（--bitrate-max 可覆盖）",
            auto_cap_kbps(&meta)
        )),
        (None, None) => log(&format!(
            "未能探测原片码率，自动上限退回分辨率阶梯最高档 {} kbps",
            auto_cap_kbps(&meta)
        )),
        (Some(src_br), Some(cap)) => {
            log(&format!("原片码率约 {src_br} kbps，手动上限 {cap} kbps"))
        }
        (None, Some(cap)) => log(&format!("未能探测原片码率，手动上限 {cap} kbps")),
    }

    let mut cfg = cfg.clone();
    if meta.duration < cfg.clip + 1.0 {
        let new_clip = (meta.duration / 2.0).max(2.0);
        log(&format!(
            "视频仅 {:.1}s，片段长度由 {:.1}s 自动调整为 {:.1}s",
            meta.duration, cfg.clip, new_clip
        ));
        cfg.clip = new_clip;
    }

    let mut times: Vec<(String, f64)> = Vec::new();
    if cfg.at.is_empty() {
        times.push(("00:05:15".to_string(), parse_time("00:05:15")?));
    } else {
        for spec in &cfg.at {
            times.push((spec.clone(), parse_time(spec)?));
        }
    }
    if cfg.center {
        times.push((
            "center".to_string(),
            (meta.duration - cfg.clip).max(0.0) / 2.0,
        ));
    }
    times.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    times.retain(|(label, start)| {
        let ok = *start >= 0.0 && *start + cfg.clip <= meta.duration + 1e-6;
        if !ok {
            log(&format!(
                "跳过 {label}: {} ~ {} 超出视频时长 {}",
                fmt_time(*start),
                fmt_time(*start + cfg.clip),
                fmt_time(meta.duration)
            ));
        }
        ok
    });
    if times.is_empty() {
        bail!("没有可用采样片段（视频过短），请用 --at 指定更早的起点");
    }

    let total = times.len();
    let work = tempfile::tempdir().context("创建临时目录失败")?;
    let mut rows = Vec::new();
    let mut cancelled = false;
    for (i, (label, start)) in times.iter().enumerate() {
        if is_cancelled(&cfg) {
            cancelled = true;
            break;
        }
        log(&format!(
            "\n[{}/{}] {} @ {}",
            i + 1,
            total,
            label,
            fmt_time(*start)
        ));
        progress(i as f32 / total as f32);

        let ref_clip = work.path().join(format!("ref_{i}.mkv"));
        log("  切无损中间片段…");
        make_ref_clip(&cfg, *start, &ref_clip)?;

        match search_one(&cfg, &meta, &ref_clip, i as u32, work.path(), &log) {
            Ok((kbps, vmaf, trials)) => {
                let pass = vmaf >= cfg.threshold;
                log(&format!(
                    "  => {} {} kbps, VMAF {:.2}",
                    if pass { "达标" } else { "未达标" },
                    kbps,
                    vmaf
                ));
                rows.push(Row {
                    clip: i + 1,
                    label: label.clone(),
                    start: *start,
                    end: *start + cfg.clip,
                    kbps,
                    model: cfg.model.clone(),
                    vmaf,
                    pass,
                    trials,
                });
                progress((i + 1) as f32 / total as f32);
            }
            Err(e) if e.downcast_ref::<CancelledError>().is_some() => {
                cancelled = true;
                break;
            }
            Err(e) => return Err(e),
        }
    }
    if cancelled {
        log("已停止：保留已完成片段的结果");
    }
    Ok(SearchOutcome {
        meta,
        rows,
        cancelled,
    })
}

pub fn global_recommendation(rows: &[Row]) -> Option<u32> {
    rows.iter().filter(|r| r.pass).map(|r| r.kbps).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_time() {
        assert_eq!(parse_time("00:05:15").unwrap(), 315.0);
        assert_eq!(parse_time("5:15").unwrap(), 315.0);
        assert_eq!(parse_time("1:02:03").unwrap(), 3723.0);
        assert!(parse_time("abc").is_err());
    }

    #[test]
    fn test_coarse_rates() {
        assert_eq!(coarse_rates(1920, 1080)[0], 800);
        assert_eq!(coarse_rates(3840, 2160)[0], 2000);
    }

    #[test]
    fn test_auto_cap_is_75_percent_of_source() {
        let mk = |br: Option<u32>| Meta {
            duration: 60.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            bitrate_kbps: br,
        };
        assert_eq!(auto_cap_kbps(&mk(Some(8000))), 6000);
        assert_eq!(auto_cap_kbps(&mk(Some(10000))), 7500);
        // 极小码率有 100 kbps 下限保护
        assert_eq!(auto_cap_kbps(&mk(Some(10))), 100);
        // 探测不到原片码率时退回分辨率阶梯最高档
        assert_eq!(auto_cap_kbps(&mk(None)), 24000);
    }

    #[test]
    fn test_recommend_model() {
        assert_eq!(recommend_model(3840, 2160, 24.0), "vmaf_v1.0.16_1d5h_2160");
        assert_eq!(recommend_model(1920, 1080, 60.0), "vmaf_v1.0.16_5d0h");
        assert_eq!(recommend_model(1280, 720, 30.0), "vmaf_v1.0.16_3d0h");
    }

    #[test]
    fn test_encoder_filter() {
        assert!(is_hw_encoder("av1_nvenc"));
        assert!(is_hw_encoder("hevc_qsv"));
        assert!(!is_hw_encoder("libx264"));
        assert!(!is_hw_encoder("libsvtav1"));
    }

    #[test]
    fn test_sort_encoders_usable_first() {
        let mk = |name: &str, label: &str, kind: EncoderKind, usable: bool| EncoderInfo {
            name: name.to_string(),
            label: label.to_string(),
            kind,
            usable,
            note: String::new(),
        };
        let mut v = vec![
            mk("av1_qsv", "AV1 · Intel QSV", EncoderKind::Hardware, false),
            mk("libx264", "H.264 · x264 (CPU)", EncoderKind::Software, true),
            mk("av1_nvenc", "AV1 · NVENC", EncoderKind::Hardware, true),
            mk("h264_amf", "H.264 · AMD AMF", EncoderKind::Hardware, false),
        ];
        sort_encoders(&mut v);
        let order: Vec<&str> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            order,
            vec!["av1_nvenc", "libx264", "av1_qsv", "h264_amf"],
            "可用的在前，硬件优先，不可用的沉底"
        );
    }

    #[test]
    fn test_per_encoder_presets() {
        assert_eq!(default_preset("av1_nvenc"), "p6");
        assert_eq!(default_preset("libx264"), "medium");
        assert_eq!(default_preset("libsvtav1"), "6");
        assert_eq!(default_preset("h264_vaapi"), "");
        assert!(preset_choices("av1_nvenc").contains(&"p6"));
        assert!(preset_choices("libaom-av1").contains(&"8"));
        assert!(preset_choices("h264_vaapi").is_empty());
    }

    #[test]
    fn test_tuning_args_per_encoder() {        assert_eq!(
            tuning_args("av1_nvenc", "", "hq").join(" "),
            "-preset p6 -tune hq -rc vbr"
        );
        assert_eq!(tuning_args("libaom-av1", "", "").join(" "), "-cpu-used 6");
        assert_eq!(tuning_args("av1_amf", "", "").join(" "), "-quality quality");
        assert_eq!(tuning_args("libx264", "slow", "hq").join(" "), "-preset slow");
        assert_eq!(tuning_args("libsvtav1", "9", "").join(" "), "-preset 9");
        assert_eq!(
            tuning_args("libvpx-vp9", "", "").join(" "),
            "-deadline good -cpu-used 2"
        );
        assert!(tuning_args("h264_vaapi", "", "").is_empty());
    }
}
