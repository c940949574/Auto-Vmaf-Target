//! 全片编码、进度、全片测量与校验。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{MetricSet, Score, SearchConfig};
use crate::control::{PidGuard, ensure_not_stopped, stop_requested};
use crate::encoder::{codec_tag, rate_control_args, tuning_args};
use crate::ffmpeg::{probe_video, run_cmd};
use crate::probe::{VmafLog, combine_psnr, parse_ssim, parse_xpsnr};
use crate::sys::new_temp_dir;
use crate::util::{MIN_BITRATE_STEP_KBPS, fmt_time};

/// 整片压缩 + 全片测量的结果。
#[derive(Clone, Debug)]
pub struct FullReport {
    pub source: PathBuf,
    pub output: PathBuf,
    /// 使用的目标码率
    pub kbps: u32,
    /// 输出文件换算出的实际平均码率
    pub actual_kbps: u32,
    pub out_bytes: u64,
    pub duration: f64,
    /// 测量时每多少帧取 1 帧
    pub skip: u32,
    /// 实际参与比较的帧数
    pub frames: usize,
    pub score: Score,
}

impl FullReport {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "整片 {} kbps（实际 {} kbps，{:.1} MB）{}",
            self.kbps,
            self.actual_kbps,
            self.out_bytes as f64 / 1_048_576.0,
            self.score.summary()
        );
        s.push_str(&format!(
            " | 每 {} 帧取 1，共比较 {} 帧",
            self.skip, self.frames
        ));
        s
    }
}

/// 整片输出路径（指定目录）：`<原名>_<短码>-<码率>.mkv`。
/// 重名自动加序号，绝不覆盖已有文件。
pub fn default_full_output_in(dir: &Path, src: &Path, codec: &str, kbps: u32) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let tag = codec_tag(codec);
    let mut cand = dir.join(format!("{stem}_{tag}-{kbps}.mkv"));
    let mut n = 2;
    while cand.exists() {
        cand = dir.join(format!("{stem}_{tag}-{kbps}-{n}.mkv"));
        n += 1;
    }
    cand
}

/// 默认整片输出路径：源文件同目录，`<原名>_<短码>-<码率>.mkv`。
pub fn default_full_output(src: &Path, codec: &str, kbps: u32) -> PathBuf {
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    default_full_output_in(dir, src, codec, kbps)
}

/// 读成品的视频流 / 音频流实际码率（kbps）。流里没有 bit_rate 时返回 None。
pub fn probe_av_kbps(ffprobe: &Path, path: &Path) -> (Option<u32>, Option<u32>) {
    let stream_rate = |sel: &str| -> Option<u32> {
        let out = crate::new_cmd(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                sel,
                "-show_entries",
                "stream=bit_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .next()
            .map(|b| (b / 1000) as u32)
    };

    // MKV/WebM 不一定在 stream.bit_rate 里写值（ffprobe 返回 N/A），
    // 此时按 packet 字节数 / 时长统计，只读容器不解码，分钟级片子不到 1 秒。
    let packet_rate = |sel: &str, dur: f64| -> Option<u32> {
        let out = crate::new_cmd(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                sel,
                "-show_entries",
                "packet=size",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .ok()?;
        let bytes: u64 = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .sum();
        if bytes > 0 && dur > 0.0 {
            Some((bytes as f64 * 8.0 / dur / 1000.0).round() as u32)
        } else {
            None
        }
    };

    let v = stream_rate("v:0");
    let a = stream_rate("a:0");
    if v.is_some() && a.is_some() {
        return (v, a);
    }
    let dur_out = crate::new_cmd(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok();
    let dur = dur_out.and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<f64>().ok())
            .next()
    });
    let Some(dur) = dur else {
        return (v, a);
    };
    (
        v.or_else(|| packet_rate("v:0", dur)),
        a.or_else(|| packet_rate("a:0", dur)),
    )
}

/// 从输出文件名读回目标码率，供全片测量复用。
/// 新格式 `<短码>-<码率>[_OP<a>][-n]`；兼容旧格式 `<编码器>_<码率>k[-n]`。
/// 末尾的重名序号 `-2` 用「至少 25 kbps」过滤掉，不会被误读成码率。
pub fn kbps_from_output_name(p: &Path) -> Option<u32> {
    let stem = p.file_stem()?.to_string_lossy().to_string();
    let parts: Vec<&str> = stem.rsplit('_').collect();
    for part in parts.iter().take(2).filter(|s| s.contains('-')) {
        for tok in part.split('-') {
            if let Ok(v) = tok.parse::<u32>()
                && v >= MIN_BITRATE_STEP_KBPS
            {
                return Some(v);
            }
        }
    }
    for part in parts.iter().take(2) {
        let head = part.split('-').next().unwrap_or("");
        if let Some(v) = head.strip_suffix('k').and_then(|s| s.parse::<u32>().ok()) {
            return Some(v);
        }
    }
    None
}

/// ffmpeg `-progress pipe:1` 的一次进度快照。
/// `kbps` 取 ffmpeg 的 `bitrate` 字段；`N/A` 时用 `total_size / out_time` 反推。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EncodeProgress {
    pub pct: f32,
    pub kbps: Option<u32>,
    pub speed: Option<f64>,
}

/// 解析一个 `-progress` 输出块（以 `progress=` 行结束）。
pub fn parse_ffmpeg_progress(block: &str, duration: f64) -> Option<EncodeProgress> {
    let mut time_us = 0u64;
    let mut total_size = 0u64;
    let mut bitrate = None;
    let mut speed = None;
    let mut saw_progress = false;
    for line in block.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "out_time_us" => time_us = v.parse().unwrap_or(0),
            "total_size" => total_size = v.parse().unwrap_or(0),
            "bitrate" if v != "N/A" => {
                bitrate = v
                    .strip_suffix("kbits/s")
                    .map(str::trim)
                    .and_then(|s| s.parse::<f64>().ok());
            }
            "speed" if v != "N/A" => {
                speed = v.trim_end_matches('x').trim().parse::<f64>().ok();
            }
            "progress" => saw_progress = true,
            _ => {}
        }
    }
    if !saw_progress {
        return None;
    }
    let kbps = bitrate.map(|b| b.round() as u32).or_else(|| {
        let secs = time_us as f64 / 1_000_000.0;
        if secs > 0.0 && total_size > 0 {
            Some(((total_size as f64 * 8.0 / secs) / 1000.0).round() as u32)
        } else {
            None
        }
    });
    let pct = if duration > 0.0 {
        (time_us as f64 / 1_000_000.0 / duration).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some(EncodeProgress {
        pct: pct as f32,
        kbps,
        speed,
    })
}

/// 跑 ffmpeg 并逐块转发进度；失败时带 stderr 尾部。
fn run_encode_with_progress(
    cmd: &mut Command,
    duration: f64,
    progress: &dyn Fn(EncodeProgress),
) -> Result<()> {
    ensure_not_stopped()?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().context("无法启动 ffmpeg")?;
    let _guard = PidGuard::new(&child);
    let stderr = child.stderr.take().context("无法读取 ffmpeg 错误输出")?;
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });
    let stdout = child.stdout.take().context("无法读取 ffmpeg 进度")?;
    let mut block = String::new();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        block.push_str(&line);
        block.push('\n');
        if line.starts_with("progress=") {
            if let Some(p) = parse_ffmpeg_progress(&block, duration) {
                progress(p);
            }
            block.clear();
        }
    }
    let status = child.wait().context("等待 ffmpeg 结束失败")?;
    let err_text = err_thread.join().unwrap_or_default();
    if !status.success() {
        let tail: String = err_text
            .chars()
            .rev()
            .take(600)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("ffmpeg 退出码 {status}：{}", tail.trim());
    }
    Ok(())
}

/// 整片压缩：视频按给定码率重编，音频直接 copy。
pub fn encode_full(
    cfg: &SearchConfig,
    kbps: u32,
    out: &Path,
    log: &dyn Fn(&str),
    progress: &dyn Fn(EncodeProgress),
) -> Result<()> {
    let duration = probe_video(&cfg.ffprobe, &cfg.input)
        .map(|m| m.duration)
        .unwrap_or(0.0);
    let tuning = tuning_args(&cfg.codec, &cfg.preset, &cfg.tune);
    let no_tuning: Vec<String> = Vec::new();
    let rc_full = rate_control_args(&cfg.codec, kbps);
    let rc_bare = vec!["-b:v".to_string(), format!("{kbps}k")];
    // Windows 资源管理器读 MKV 的 BPS 标签显示“总比特率”；默认不写就显示 0。
    // 画面码率用目标值，音轨是 stream copy，用输入音轨实测值。
    let (_, audio_kbps) = probe_av_kbps(&cfg.ffprobe, &cfg.input);

    let build = |tuning: &[String], rc: &[String]| {
        let mut cmd = crate::new_cmd(&cfg.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-progress")
            .arg("pipe:1")
            .arg("-nostats")
            .arg("-i")
            .arg(&cfg.input)
            .arg("-fflags")
            .arg("+bitexact")
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg("0:a?")
            .arg("-c:v")
            .arg(&cfg.codec);
        cmd.args(tuning);
        cmd.args(rc);
        // 同上：自定义参数可覆盖默认编码参数，不动后续封装/元数据
        cmd.args(&cfg.ffmpeg_extra);
        cmd.arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-c:a")
            .arg("copy")
            .arg("-metadata:s:v:0")
            .arg(format!("BPS={}", kbps.saturating_mul(1000)));
        if let Some(a) = audio_kbps {
            cmd.arg("-metadata:s:a:0")
                .arg(format!("BPS={}", a.saturating_mul(1000)));
        }
        cmd.arg("-y").arg(out);
        cmd
    };

    // 和 encode_clip 一样的降级顺序，避免某个封装器不认参数就整片失败
    let mut attempts: Vec<(&[String], &[String])> = vec![(&tuning, &rc_full)];
    if !tuning.is_empty() {
        attempts.push((&no_tuning, &rc_full));
    }
    if rc_full != rc_bare {
        attempts.push((&tuning, &rc_bare));
        if !tuning.is_empty() {
            attempts.push((&no_tuning, &rc_bare));
        }
    }
    let mut last_err: Option<anyhow::Error> = None;
    for (t, rc) in attempts {
        // 降级重试时进度从头来，避免上一次尝试的 100% 留在界面上
        progress(EncodeProgress::default());
        let mut cmd = build(t, rc);
        match run_encode_with_progress(&mut cmd, duration, progress) {
            Ok(_) => {
                progress(EncodeProgress {
                    pct: 1.0,
                    ..EncodeProgress::default()
                });
                log(&format!("整片输出 -> {}", out.display()));
                return Ok(());
            }
            Err(e) => {
                if stop_requested() {
                    return Err(e);
                }
                last_err = Some(e)
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("整片压缩失败：没有可用的参数组合")))
}

/// 用给定码率把整片压一遍，再对整片做 VMAF/PSNR 测量。
/// `skip > 1` 时测量阶段每 skip 帧只取 1 帧（默认 10）。
pub fn full_verify(
    cfg: &SearchConfig,
    kbps: u32,
    out: &Path,
    skip: u32,
    log: &dyn Fn(&str),
) -> Result<FullReport> {
    if !cfg.input.is_file() {
        bail!("输入文件不存在: {}", cfg.input.display());
    }
    if out.exists() {
        bail!("输出路径已存在，拒绝覆盖: {}", out.display());
    }
    let meta = probe_video(&cfg.ffprobe, &cfg.input)?;
    log(&format!(
        "整片压缩：{} @ {} kbps，时长 {}",
        cfg.codec,
        kbps,
        fmt_time(meta.duration)
    ));
    encode_full(cfg, kbps, out, log, &|p| {
        let speed = p.speed.map(|s| format!(" · {s:.1}x")).unwrap_or_default();
        match p.kbps {
            Some(k) => log(&format!("整片压缩 {:.0}% · {k} kbps{speed}", p.pct * 100.0)),
            None => log(&format!("整片压缩 {:.0}%{speed}", p.pct * 100.0)),
        }
    })?;
    full_measure_only(cfg, out, Some(kbps), skip, log)
}

/// 只做整片测量：对已存在的整片成品算 VMAF/PSNR（默认每 10 帧取 1 帧）。
/// `kbps` 为 `None` 时按成品文件大小 / 时长反推实际平均码率当作目标码率。
pub fn full_measure_only(
    cfg: &SearchConfig,
    out: &Path,
    kbps: Option<u32>,
    skip: u32,
    log: &dyn Fn(&str),
) -> Result<FullReport> {
    if !cfg.input.is_file() {
        bail!("参考原片不存在: {}", cfg.input.display());
    }
    if !out.is_file() {
        bail!("待测量文件不存在: {}", out.display());
    }
    // 用成品自身的时长/帧率算实际码率：压缩过程被截断时也能对得上
    let meta = probe_video(&cfg.ffprobe, out).or_else(|_| probe_video(&cfg.ffprobe, &cfg.input))?;
    let out_bytes = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    let actual_kbps = if meta.duration > 0.0 {
        ((out_bytes as f64 * 8.0 / meta.duration) / 1000.0).round() as u32
    } else {
        0
    };
    let kbps = kbps.unwrap_or(actual_kbps);
    let limit = cfg.full_measure_sec.unwrap_or(FULL_MEASURE_MAX_SECONDS);
    let (start, measure_sec) =
        measure_window(meta.duration, cfg.full_measure_start.unwrap_or(0.0), limit);
    // 抽样密度跟着窗口走：600s 配 10 帧取 1 = 60s 当量，窗口缩到 60s 就逐帧比
    let skip = auto_skip(measure_sec, skip);
    let effective = if measure_sec > 0.0 {
        measure_sec / skip as f64
    } else {
        0.0
    };
    log(&format!(
        "全片测量：{}（{:.1} MB，实际平均 {} kbps，每 {} 帧取 1 帧、有效样本≈{:.0}s，从第 {:.0}s 起测 {:.0}s / 全长 {:.0}s）…",
        out.display(),
        out_bytes as f64 / 1_048_576.0,
        actual_kbps,
        skip,
        effective,
        start,
        measure_sec,
        meta.duration
    ));

    let work = new_temp_dir()?;
    // 全片测量固定算 PSNR，其余跟随开关；XPSNR 整片代价较高，默认不开
    let metrics = MetricSet {
        xpsnr: false,
        psnr: true,
        ssim: cfg.metrics.ssim,
    };
    let measure_limit = if measure_sec > 0.0 {
        Some(measure_sec)
    } else {
        None
    };
    let measure_start = if start > 0.0 { Some(start) } else { None };
    let (score, frames) = measure_full(
        &cfg.ffmpeg,
        &cfg.input,
        out,
        meta.fps,
        work.path(),
        "full",
        &cfg.model,
        metrics,
        skip,
        measure_limit,
        measure_start,
    )?;
    log(&format!("全片得分：{}（{} 帧）", score.summary(), frames));
    Ok(FullReport {
        source: cfg.input.clone(),
        output: out.to_path_buf(),
        kbps,
        actual_kbps,
        out_bytes,
        duration: meta.duration,
        skip: skip.max(1),
        frames,
        score,
    })
}

/// 一次解码同时算 VMAF 和选定的附加指标（片段用，逐帧或按 skip 抽样比较）。
#[allow(clippy::too_many_arguments)]
pub fn measure_quality(
    ffmpeg: &Path,
    ref_clip: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
) -> Result<Score> {
    measure_impl(
        ffmpeg,
        ref_clip,
        enc,
        fps,
        work,
        tag,
        model,
        metrics,
        skip.max(1),
        None,
        None,
    )
    .map(|(s, _)| s)
}

/// 全片测量默认时长上限 600 秒（10 分钟）：长片全量比较太慢，取开头 10 分钟足够代表整体质量。
/// 用户可通过 SearchConfig::full_measure_sec 覆盖（GUI/CLI 均可设 0 = 整片全测）。
pub const FULL_MEASURE_MAX_SECONDS: f64 = 600.0;

/// 按用户设置的时长上限算出实际测量秒数。
/// `limit <= 0.0` 或 `None` 表示不限时长（取原长）；上限大于原长时也取原长。
/// 全片测量窗口：给定片长、起点与时长上限，返回 `(实际起点, 实际测量秒数)`。
///
/// - 片长放不下「起点 + 时长」时（`L < S + T`），起点归零、测 `min(L, T)`：
///   否则只剩个尾巴，样本不具代表性（900s 片配 600+600 → 0 起测 600，而不是 600 起测 300）
/// - `limit <= 0` 表示测到片尾（起点越界时同样归零）
/// - 结果不会越过片尾
pub fn measure_window(duration: f64, start: f64, limit: f64) -> (f64, f64) {
    if !duration.is_finite() || duration <= 0.0 {
        return (0.0, 0.0);
    }
    let start = if start.is_finite() {
        start.max(0.0)
    } else {
        0.0
    };
    let limit = if limit.is_finite() {
        limit.max(0.0)
    } else {
        0.0
    };
    if limit <= 0.0 {
        let s = if start >= duration { 0.0 } else { start };
        return (s, duration - s);
    }
    if duration < start + limit {
        return (0.0, limit.min(duration));
    }
    (start, limit)
}

/// 按测量窗口反推抽样密度：窗口越短抽得越密，保证「有效样本」≈ 60 秒当量。
///
/// 600s 窗口配「每 10 帧取 1 帧」= 每 60s 出 1 个当量样本；窗口缩到 60s 就该逐帧比。
/// `user_skip` 是用户填的上限：只在窗口足够长时才会真正用到它。
pub fn auto_skip(measure_sec: f64, user_skip: u32) -> u32 {
    let user = user_skip.max(1);
    if !measure_sec.is_finite() || measure_sec <= 0.0 {
        return user;
    }
    let want = (measure_sec / 60.0).round();
    if !want.is_finite() || want < 1.0 {
        return 1;
    }
    (want as u32).clamp(1, user)
}

/// 整片测量：`skip > 1` 时每 skip 帧只取 1 帧比较，返回 (得分, 实际比较帧数)。
/// `max_seconds = None` 表示整片全测；`start_seconds` 为起始时间（None/0 = 从头）。
#[allow(clippy::too_many_arguments)]
pub fn measure_full(
    ffmpeg: &Path,
    src: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
    max_seconds: Option<f64>,
    start_seconds: Option<f64>,
) -> Result<(Score, usize)> {
    measure_impl(
        ffmpeg,
        src,
        enc,
        fps,
        work,
        tag,
        model,
        metrics,
        skip.max(1),
        max_seconds,
        start_seconds,
    )
}

#[allow(clippy::too_many_arguments)]
fn measure_impl(
    ffmpeg: &Path,
    ref_clip: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
    max_seconds: Option<f64>,
    start_seconds: Option<f64>,
) -> Result<(Score, usize)> {
    let log_name = format!("vmaf_{tag}.json");
    let x_name = format!("xpsnr_{tag}.log");
    let s_name = format!("ssim_{tag}.log");
    let log_path = work.join(&log_name);
    let x_path = work.join(&x_name);
    let s_path = work.join(&s_name);
    for p in [&log_path, &x_path, &s_path] {
        let _ = fs::remove_file(p);
    }

    // PSNR 走 libvmaf 的特征提取器，和 VMAF 共用一次解码
    let mut vmaf = format!("libvmaf=model=version={model}");
    if metrics.psnr {
        vmaf.push_str(":feature=name=psnr");
    }
    vmaf.push_str(&format!(":log_fmt=json:log_path={log_name}"));

    // XPSNR / SSIM 用 ffmpeg 自己的滤镜，靠 split 挂成并行分支，
    // 仍然只解码一次；每个分支一个输出，全部 map 到 null。
    let mut extra: Vec<(String, String)> = Vec::new();
    if metrics.xpsnr {
        extra.push((format!("xpsnr=stats_file={x_name}"), "x".into()));
    }
    if metrics.ssim {
        extra.push((format!("ssim=stats_file={s_name}"), "s".into()));
    }
    let n = extra.len() + 1;
    let dlabels: Vec<String> = (0..n).map(|i| format!("d{i}")).collect();
    let rlabels: Vec<String> = (0..n).map(|i| format!("r{i}")).collect();
    // skip > 1 时先抽帧再比较：10 分钟 60fps 全帧比一遍太慢，默认每 10 帧取 1 帧
    let decimate = if skip > 1 {
        format!(",select='not(mod(n\\,{skip}))',setpts=N/FRAME_RATE/TB")
    } else {
        String::new()
    };
    let prep = |input: &str, outs: &[String]| {
        let base = format!("[{input}]setpts=PTS-STARTPTS,fps={fps:.6},format=yuv420p{decimate}");
        if outs.len() == 1 {
            format!("{base}[{}]", outs[0])
        } else {
            let tags: String = outs.iter().map(|l| format!("[{l}]")).collect();
            format!("{base},split={}{tags}", outs.len())
        }
    };

    let mut graph = format!("{};{}", prep("0:v", &dlabels), prep("1:v", &rlabels));
    graph.push_str(&format!(";[{}][{}]{vmaf}[v]", dlabels[0], rlabels[0]));
    for (i, (f, label)) in extra.iter().enumerate() {
        graph.push_str(&format!(
            ";[{}][{}]{f}[{label}]",
            dlabels[i + 1],
            rlabels[i + 1]
        ));
    }

    let mut cmd = crate::new_cmd(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error");
    // 起始时间与时长上限对两个输入都要施加，避免一边先读完导致帧对不齐。
    // -ss 放在 -i 前（输入级 seek，快）；setpts=PTS-STARTPTS 会把两边时间戳都归零。
    if let Some(sec) = start_seconds.filter(|s| *s > 0.0) {
        cmd.arg("-ss").arg(format!("{sec:.3}"));
    }
    if let Some(sec) = max_seconds {
        cmd.arg("-t").arg(format!("{sec:.3}"));
    }
    cmd.arg("-i").arg(enc);
    if let Some(sec) = start_seconds.filter(|s| *s > 0.0) {
        cmd.arg("-ss").arg(format!("{sec:.3}"));
    }
    if let Some(sec) = max_seconds {
        cmd.arg("-t").arg(format!("{sec:.3}"));
    }
    cmd.arg("-i")
        .arg(ref_clip)
        .arg("-filter_complex")
        .arg(&graph)
        .arg("-map")
        .arg("[v]");
    for (_, label) in &extra {
        cmd.arg("-map").arg(format!("[{label}]"));
    }
    cmd.arg("-an")
        .arg("-f")
        .arg("null")
        .arg("-")
        .current_dir(work);
    run_cmd(&mut cmd)?;

    let text = fs::read_to_string(&log_path).context("libvmaf 未生成日志")?;
    let log: VmafLog = serde_json::from_str(&text).context("VMAF JSON 解析失败")?;
    let pick = |key: &str| {
        log.pooled_metrics
            .get(key)
            .map(|m| m.mean)
            .filter(|v| v.is_finite())
    };
    let vmaf_score = pick("vmaf").context("libvmaf 未输出 vmaf 分数")?;
    let psnr = if metrics.psnr {
        combine_psnr(pick("psnr_y"), pick("psnr_cb"), pick("psnr_cr"))
    } else {
        None
    };
    let ssim = if metrics.ssim {
        parse_ssim(&s_path)
    } else {
        None
    };
    let xpsnr = if metrics.xpsnr {
        parse_xpsnr(&x_path)
    } else {
        None
    };
    let frames = log.frames.len();
    Ok((
        Score {
            vmaf: vmaf_score,
            xpsnr,
            psnr,
            ssim,
            actual_kbps: 0,
        },
        frames,
    ))
}

/// 编码产物的实际平均码率（kbps）：文件大小 ÷ 片段秒数。
/// 片段时长用切片段时的时长，误差在 ±1 帧，足够看清编码器有没有偏离目标码率。
/// 用「文件大小 / 实际时长」算实际码率。
/// 时长优先用 ffprobe 读编码文件真实值；探测失败回退到传入的名义时长。
/// 不能只用 cfg.clip：片长不足时 effective_clip 会缩短片段，名义时长偏大 → 码率被低估。
pub(crate) fn clip_actual_kbps(path: &Path, seconds: f64, ffprobe: Option<&Path>) -> u32 {
    // NaN 与非正值都视为无效时长（与 `!(seconds > 0.0)` 语义一致）
    if seconds.is_nan() || seconds <= 0.0 {
        return 0;
    }
    let actual_sec = ffprobe
        .and_then(|p| probe_duration(p, path))
        .filter(|d| *d > 0.0)
        .unwrap_or(seconds);
    match fs::metadata(path) {
        Ok(m) => ((m.len() as f64 * 8.0 / actual_sec) / 1000.0).round() as u32,
        Err(_) => 0,
    }
}

/// 只探测媒体时长的轻量封装（ffprobe -show_entries format=duration）。
fn probe_duration(ffprobe: &Path, path: &Path) -> Option<f64> {
    let out = crate::new_cmd(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| *d > 0.0)
}

#[cfg(test)]
mod measure_window_tests {
    use super::{auto_skip, measure_window};

    /// 图上的四个例子：S=600 / T=600 / 用户 N=10，目标有效样本 60s 当量
    #[test]
    fn plan_matches_the_four_examples() {
        // L=15s → 0 起测 15s，1 抽 1，有效 15s
        assert_eq!(measure_window(15.0, 600.0, 600.0), (0.0, 15.0));
        assert_eq!(auto_skip(15.0, 10), 1);
        // L=90s → 0 起测 90s，2 抽 1，有效 45s
        assert_eq!(measure_window(90.0, 600.0, 600.0), (0.0, 90.0));
        assert_eq!(auto_skip(90.0, 10), 2);
        // L=900s → 0 起测 600s（不是 600 起测 300），10 抽 1，有效 60s
        assert_eq!(measure_window(900.0, 600.0, 600.0), (0.0, 600.0));
        assert_eq!(auto_skip(600.0, 10), 10);
        // L=1300s → 放得下，按设置 600 起测 600s
        assert_eq!(measure_window(1300.0, 600.0, 600.0), (600.0, 600.0));
        assert_eq!(auto_skip(600.0, 10), 10);
    }

    #[test]
    fn zero_start_keeps_configured_window() {
        // 起点 0 且片长够：从头测 600s
        assert_eq!(measure_window(3600.0, 0.0, 600.0), (0.0, 600.0));
        // 时长 0 = 测到片尾
        assert_eq!(measure_window(3600.0, 0.0, 0.0), (0.0, 3600.0));
        assert_eq!(measure_window(3600.0, 900.0, 0.0), (900.0, 2700.0));
    }

    #[test]
    fn explicit_start_is_kept_when_it_fits() {
        assert_eq!(measure_window(3600.0, 120.5, 600.0), (120.5, 600.0));
        // 起点越界：测到片尾的那一路归零
        assert_eq!(measure_window(900.0, 9999.0, 0.0), (0.0, 900.0));
    }

    #[test]
    fn auto_skip_densifies_short_windows() {
        // 60s 及以下逐帧
        assert_eq!(auto_skip(30.0, 10), 1);
        assert_eq!(auto_skip(60.0, 10), 1);
        // round 是四舍五入：90→2、120→2、150→3
        assert_eq!(auto_skip(90.0, 10), 2);
        assert_eq!(auto_skip(120.0, 10), 2);
        assert_eq!(auto_skip(150.0, 10), 3);
        // 用户 N 是上限：窗口再长也不超过它
        assert_eq!(auto_skip(1800.0, 10), 10);
        assert_eq!(auto_skip(1800.0, 3), 3);
        // 非法输入兜底
        assert_eq!(auto_skip(0.0, 10), 10);
        assert_eq!(auto_skip(f64::NAN, 10), 10);
        assert_eq!(auto_skip(600.0, 0), 1);
    }

    #[test]
    fn degenerate_durations_are_safe() {
        assert_eq!(measure_window(0.0, 0.0, 600.0), (0.0, 0.0));
        assert_eq!(measure_window(f64::NAN, 0.0, 600.0), (0.0, 0.0));
        assert_eq!(measure_window(60.0, f64::NAN, 600.0), (0.0, 60.0));
    }
}
