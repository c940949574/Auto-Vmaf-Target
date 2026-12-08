//! ffmpeg/ffprobe 定位、预检、版本与视频探测。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::fs;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::config::Meta;
use crate::control::{PidGuard, ensure_not_stopped, stop_requested};
use crate::util::parse_ratio;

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

pub(crate) fn run_cmd(cmd: &mut Command) -> Result<Output> {
    ensure_not_stopped()?;
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let child = cmd
        .spawn()
        .with_context(|| format!("无法启动命令: {cmd:?}"))?;
    let _guard = PidGuard::new(&child);
    let out = child
        .wait_with_output()
        .with_context(|| format!("等待命令结束失败: {cmd:?}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = err.lines().rev().take(15).collect::<Vec<_>>().join("\n");
        bail!("命令失败: {cmd:?}\n{tail}");
    }
    Ok(out)
}

pub(crate) fn run_timeout(mut cmd: Command, secs: u64) -> Option<Output> {
    if stop_requested() {
        return None;
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let _guard = PidGuard::new(&child);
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

/// 探测可执行文件能否真正运行：跑一次 `-version`，成功返回首行版本串。
///
/// 「文件存在但跑不起来」（缺 DLL、架构不匹配、无执行权限、被杀软拦下）
/// 必须与「能跑但没有 libvmaf」区分开——旧实现里 `has_libvmaf` 用
/// `unwrap_or(false)`，启动失败会被当成「没有 libvmaf」静默跳过，
/// 最后误报成「找不到 ffmpeg」，用户根本不知道问题出在哪。
pub fn probe_executable(path: &Path) -> Result<String> {
    let out = crate::new_cmd(path)
        .arg("-version")
        .output()
        .with_context(|| format!("无法启动 {}", path.display()))?;
    if !out.status.success() {
        bail!("{} 启动后返回非零退出码（{}）", path.display(), out.status);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or_default().trim().to_string();
    if line.is_empty() {
        bail!("{} 启动成功但没有输出版本信息", path.display());
    }
    Ok(line)
}

pub fn has_libvmaf(ffmpeg: &Path) -> bool {
    crate::new_cmd(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("libvmaf"))
        .unwrap_or(false)
}

/// 找配套的 ffprobe：先看 ffmpeg 同目录，再查 PATH。
/// 旧实现只拼同目录、不校验是否存在，`--ffmpeg` 指向别的目录时
/// 会拖到编码阶段才报「无法启动命令」，很难定位。
pub(crate) fn resolve_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let sibling = ffmpeg.with_file_name(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    which_in_path(name)
}

pub fn find_ffmpeg(explicit: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    if let Some(p) = explicit
        && !p.is_file()
    {
        bail!("--ffmpeg 指向的文件不存在: {}", p.display());
    }
    let mut candidates: Vec<PathBuf> = match explicit {
        Some(p) => vec![p.to_path_buf()],
        None => {
            // 只认程序身边的目录（便携包）与 PATH：不写死任何开发机绝对路径
            let exe_name = if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            };
            let mut v: Vec<PathBuf> = crate::local_ffmpeg_candidates();
            if let Some(p) = which_in_path(exe_name) {
                v.push(p);
            }
            v
        }
    };
    candidates.dedup();
    let mut fallback: Option<(PathBuf, PathBuf)> = None;
    let mut missing_probe: Option<PathBuf> = None;
    // 存在但跑不起来的候选，连原因一起留着，最后的报错里列出来
    let mut broken: Vec<(PathBuf, String)> = Vec::new();
    for exe in candidates {
        if !exe.is_file() {
            continue;
        }
        if let Err(e) = probe_executable(&exe) {
            broken.push((exe, format!("{e:#}")));
            continue;
        }
        let Some(probe) = resolve_ffprobe(&exe) else {
            missing_probe.get_or_insert(exe);
            continue;
        };
        if let Err(e) = probe_executable(&probe) {
            broken.push((probe, format!("{e:#}")));
            continue;
        }
        if has_libvmaf(&exe) {
            return Ok((exe, probe));
        }
        if fallback.is_none() {
            fallback = Some((exe, probe));
        }
    }
    if let Some(exe) = missing_probe {
        bail!(
            "找到 ffmpeg（{}）但同目录和 PATH 里都没有 ffprobe。\n\
             ffprobe 用来读时长、分辨率和码率，缺它无法开始。\n\
             请把 ffprobe 放到该 ffmpeg 旁边，或把含 ffprobe 的目录加进 PATH。",
            exe.display()
        );
    }
    if let Some((ff, fp)) = fallback {
        return Ok((ff, fp));
    }
    let mut msg = String::from("找不到可用的 ffmpeg。\n");
    if let Some(p) = explicit {
        msg.push_str(&format!("--ffmpeg 指定的 {} 无法使用。\n", p.display()));
    } else {
        msg.push_str("找过这些位置：\n");
        for c in crate::local_ffmpeg_candidates() {
            msg.push_str(&format!("  - {}\n", c.display()));
        }
        msg.push_str("  - PATH\n");
    }
    if !broken.is_empty() {
        msg.push_str("以下文件存在但无法运行：\n");
        for (p, why) in &broken {
            msg.push_str(&format!("  - {}: {why}\n", p.display()));
        }
    }
    msg.push_str(
        "请把含 ffmpeg 与 ffprobe 的目录加进 PATH，或用 --ffmpeg 指定 ffmpeg 的完整路径。",
    );
    bail!(msg)
}

/// 启动预检结果：只做检查、不失败，供 GUI/CLI 在真正开工前展示环境状态。
#[derive(Debug, Clone, Default)]
pub struct Preflight {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub ffmpeg_version: String,
    pub ffprobe_version: String,
    /// ffmpeg 是否带 libvmaf 滤镜；没有则只能跑 PSNR/SSIM。
    pub libvmaf: bool,
    /// 环境问题（找不到/跑不起来）；None = 一切就绪。
    pub error: Option<String>,
}

impl Preflight {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

/// 环境预检：定位 ffmpeg/ffprobe、确认两者都能真正运行、查 libvmaf。
pub fn preflight(explicit: Option<&Path>) -> Preflight {
    match find_ffmpeg(explicit) {
        Ok((ff, fp)) => {
            let libvmaf = has_libvmaf(&ff);
            Preflight {
                ffmpeg_version: version_line(&ff),
                ffprobe_version: version_line(&fp),
                ffmpeg: Some(ff),
                ffprobe: Some(fp),
                libvmaf,
                error: None,
            }
        }
        Err(e) => Preflight {
            error: Some(format!("{e:#}")),
            ..Default::default()
        },
    }
}

pub fn version_line(ffmpeg: &Path) -> String {
    probe_executable(ffmpeg).unwrap_or_default()
}

pub fn probe_video(ffprobe: &Path, src: &Path) -> Result<Meta> {
    let out = run_cmd(
        crate::new_cmd(ffprobe)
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

    // 原片码率：视频流 → 容器 → 文件大小÷时长，逐级回退。
    // 视频流优先，因为容器码率含音轨和封装开销，多音轨素材能差出几十个百分点。
    let parsed = |s: &Option<String>| {
        s.as_deref()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
    };
    let from_size = fs::metadata(src)
        .ok()
        .map(|m| (m.len() as f64 * 8.0 / duration) as u64)
        .filter(|v| *v > 0);
    let bitrate_kbps = parsed(&st.bit_rate)
        .or_else(|| parsed(&data.format.bit_rate))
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
