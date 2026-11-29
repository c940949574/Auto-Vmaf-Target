use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const FFMPEG_CANDIDATES: &[&str] = &[
    r"E:\AI-models\ffmpeg-v1\ffmpeg-master-latest-win64-gpl-shared\bin\ffmpeg.exe",
    r"E:\AI-models\_installers\_ffmpeg\ffmpeg-9.1-full_build\bin\ffmpeg.exe",
];

#[derive(Parser, Debug)]
#[command(name = "AutoVmafTarget", version, about = "Find the minimum AV1 NVENC bitrate that reaches a target VMAF")]
struct Args {
    /// 输入视频路径
    #[arg(short, long)]
    input: PathBuf,

    /// 显式指定 ffmpeg.exe 路径
    #[arg(long)]
    ffmpeg: Option<PathBuf>,

    /// 采样起点，可重复；默认 00:05:15
    #[arg(long)]
    at: Vec<String>,

    /// 不取视频正中间那段
    #[arg(long)]
    no_center: bool,

    /// 片段时长（秒）
    #[arg(long, default_value_t = 15.0)]
    clip: f64,

    /// VMAF 阈值
    #[arg(long, default_value_t = 95.0)]
    threshold: f64,

    /// VMAF 内置模型名
    #[arg(long, default_value = "vmaf_v1.0.16_3d0h")]
    model: String,

    /// av1_nvenc preset
    #[arg(long, default_value = "p6")]
    preset: String,

    /// av1_nvenc tune
    #[arg(long, default_value = "hq")]
    tune: String,

    /// 码率搜索下限 kbps
    #[arg(long)]
    bitrate_min: Option<u32>,

    /// 码率搜索上限 kbps
    #[arg(long)]
    bitrate_max: Option<u32>,

    /// 二分最大次数
    #[arg(long, default_value_t = 7)]
    max_iter: usize,

    /// 输出 CSV 路径
    #[arg(long)]
    out: Option<PathBuf>,

    /// 只打印采样计划，不执行
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Debug)]
struct Meta {
    duration: f64,
    width: u32,
    height: u32,
    fps: f64,
}

#[derive(Debug)]
struct Trial {
    kbps: u32,
    vmaf: f64,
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
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: String,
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

fn parse_time(s: &str) -> Result<f64> {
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

fn fmt_time(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

fn coarse_rates(width: u32, height: u32) -> Vec<u32> {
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

fn run_cmd(cmd: &mut Command) -> Result<Output> {
    let out = cmd
        .output()
        .with_context(|| format!("无法启动命令: {cmd:?}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = err
            .lines()
            .rev()
            .take(15)
            .collect::<Vec<_>>()
            .join("\n");
        bail!("命令失败: {cmd:?}\n{tail}");
    }
    Ok(out)
}

fn find_ffmpeg(explicit: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    let candidates: Vec<PathBuf> = match explicit {
        Some(p) => vec![p.to_path_buf()],
        None => FFMPEG_CANDIDATES.iter().map(PathBuf::from).collect(),
    };
    for exe in candidates {
        if exe.is_file() {
            let probe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
            let probe = exe.with_file_name(probe_name);
            return Ok((exe, probe));
        }
    }
    bail!("找不到 ffmpeg；用 --ffmpeg 显式指定路径")
}

fn version_line(ffmpeg: &Path) -> String {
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

fn probe_video(ffprobe: &Path, src: &Path) -> Result<Meta> {
    let out = run_cmd(Command::new(ffprobe).args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,r_frame_rate,avg_frame_rate:format=duration",
        "-of",
        "json",
    ]).arg(src))?;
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
    let duration: f64 = data
        .format
        .duration
        .parse()
        .context("视频时长解析失败")?;
    if duration <= 0.0 {
        bail!("视频时长无效");
    }
    Ok(Meta {
        duration,
        width: st.width,
        height: st.height,
        fps,
    })
}

fn encode_clip(
    ffmpeg: &Path,
    src: &Path,
    start: f64,
    clip: f64,
    kbps: u32,
    preset: &str,
    tune: &str,
    out: &Path,
) -> Result<()> {
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-t")
        .arg(format!("{clip:.3}"))
        .arg("-i")
        .arg(src)
        .arg("-an")
        .arg("-sn")
        .arg("-dn")
        .arg("-c:v")
        .arg("av1_nvenc")
        .arg("-preset")
        .arg(preset)
        .arg("-tune")
        .arg(tune)
        .arg("-rc")
        .arg("vbr")
        .arg("-b:v")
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
    run_cmd(&mut cmd)?;
    Ok(())
}

fn measure_vmaf(
    ffmpeg: &Path,
    src: &Path,
    enc: &Path,
    start: f64,
    clip: f64,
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
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-t")
        .arg(format!("{clip:.3}"))
        .arg("-i")
        .arg(src)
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

#[allow(clippy::too_many_arguments)]
fn evaluate(
    ffmpeg: &Path,
    src: &Path,
    meta: &Meta,
    start: f64,
    clip: f64,
    args: &Args,
    model: &str,
    work: &Path,
    tag: u32,
    cache: &mut HashMap<u32, f64>,
    trials: &mut Vec<Trial>,
    kbps: u32,
) -> Result<f64> {
    if let Some(&v) = cache.get(&kbps) {
        return Ok(v);
    }
    let enc = work.join(format!("enc_{tag}_{kbps}.mkv"));
    encode_clip(
        ffmpeg,
        src,
        start,
        clip,
        kbps,
        &args.preset,
        &args.tune,
        &enc,
    )?;
    let score = measure_vmaf(
        ffmpeg,
        src,
        &enc,
        start,
        clip,
        meta.fps,
        work,
        &format!("{tag}_{kbps}"),
        model,
    )?;
    cache.insert(kbps, score);
    trials.push(Trial {
        kbps,
        vmaf: (score * 1000.0).round() / 1000.0,
    });
    println!("    {kbps:>6} kbps -> VMAF {score:.2}");
    let _ = fs::remove_file(&enc);
    Ok(score)
}

#[allow(clippy::too_many_arguments)]
fn search_one(
    ffmpeg: &Path,
    src: &Path,
    meta: &Meta,
    start: f64,
    args: &Args,
    model: &str,
    work: &Path,
    tag: u32,
) -> Result<(u32, f64, Vec<Trial>)> {
    let mut rates = coarse_rates(meta.width, meta.height);
    if let Some(min) = args.bitrate_min {
        rates = if rates.iter().any(|&r| r >= min) {
            rates.into_iter().filter(|&r| r >= min).collect()
        } else {
            vec![min]
        };
    }
    if let Some(max) = args.bitrate_max {
        rates = if rates.iter().any(|&r| r <= max) {
            rates.into_iter().filter(|&r| r <= max).collect()
        } else {
            vec![max]
        };
    }
    if rates.is_empty() {
        bail!("码率范围为空");
    }

    let mut cache: HashMap<u32, f64> = HashMap::new();
    let mut trials: Vec<Trial> = Vec::new();

    let mut found: Option<u32> = None;
    for &r in &rates {
        let s = evaluate(
            ffmpeg, src, meta, start, args.clip, args, model, work, tag,
            &mut cache, &mut trials, r,
        )?;
        if s >= args.threshold {
            found = Some(r);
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
        while lo >= 50 {
            let s = evaluate(
                ffmpeg, src, meta, start, args.clip, args, model, work, tag,
                &mut cache, &mut trials, lo,
            )?;
            if s < args.threshold {
                break;
            }
            hi = lo;
            lo = (lo / 2).max(50);
        }
    }

    for _ in 0..args.max_iter {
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
            ffmpeg, src, meta, start, args.clip, args, model, work, tag,
            &mut cache, &mut trials, mid,
        )?;
        if s >= args.threshold {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Ok((hi, cache[&hi], trials))
}

fn stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn main() -> Result<()> {
    let args = Args::parse();
    if !args.input.is_file() {
        bail!("输入文件不存在: {}", args.input.display());
    }

    let (ffmpeg, ffprobe) = find_ffmpeg(args.ffmpeg.as_deref())?;
    println!("FFmpeg : {}", version_line(&ffmpeg));
    println!("FFprobe: {}", ffprobe.display());

    let meta = probe_video(&ffprobe, &args.input)?;
    println!(
        "视频   : {} | {}x{} | {:.3}fps | {:.1}s",
        args.input.file_name().unwrap_or_default().to_string_lossy(),
        meta.width,
        meta.height,
        meta.fps,
        meta.duration
    );

    let mut model = args.model.clone();
    if model == "vmaf_v1.0.16_3d0h" && meta.width >= 3840 {
        model = "vmaf_v1.0.16_1d5h_2160".to_string();
    }

    let mut times: Vec<(String, f64)> = Vec::new();
    if args.at.is_empty() {
        times.push(("00:05:15".to_string(), parse_time("00:05:15")?));
    } else {
        for spec in &args.at {
            times.push((spec.clone(), parse_time(spec)?));
        }
    }
    if !args.no_center {
        times.push((
            "center".to_string(),
            (meta.duration - args.clip).max(0.0) / 2.0,
        ));
    }
    times.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    for (label, start) in &times {
        if *start < 0.0 || *start + args.clip > meta.duration + 1e-6 {
            bail!(
                "片段 {label} 越界: {} ~ {} (视频时长 {})",
                fmt_time(*start),
                fmt_time(*start + args.clip),
                fmt_time(meta.duration)
            );
        }
    }

    println!(
        "目标   : VMAF >= {} | 模型 {model} | av1_nvenc preset={} tune={} | 每段 {}s",
        args.threshold, args.preset, args.tune, args.clip
    );
    println!("采样   : 共 {} 段", times.len());
    for (i, (label, start)) in times.iter().enumerate() {
        println!(
            "  {}. {:>12} -> {} ~ {}",
            i + 1,
            label,
            fmt_time(*start),
            fmt_time(*start + args.clip)
        );
    }
    if args.dry_run {
        return Ok(());
    }

    let work = tempfile::tempdir().context("创建临时目录失败")?;
    let mut rows: Vec<String> = Vec::new();
    for (i, (label, start)) in times.iter().enumerate() {
        println!("\n[{}/{}] {} @ {}", i + 1, times.len(), label, fmt_time(*start));
        let (kbps, vmaf, trials) = search_one(
            &ffmpeg,
            &args.input,
            &meta,
            *start,
            &args,
            &model,
            work.path(),
            i as u32,
        )?;
        let ok = vmaf >= args.threshold;
        println!(
            "  => {} {} kbps, VMAF {:.2}",
            if ok { "达标" } else { "未达标" },
            kbps,
            vmaf
        );
        let trial_str = trials
            .iter()
            .map(|t| format!("{}:{:.3}", t.kbps, t.vmaf))
            .collect::<Vec<_>>()
            .join(";");
        rows.push(format!(
            "{},{},{:.3},{:.3},{},{},{:.3},{},{}",
            i + 1,
            label,
            start,
            start + args.clip,
            kbps,
            model,
            vmaf,
            if ok { "yes" } else { "no" },
            trial_str
        ));
    }

    let out = args.out.clone().unwrap_or_else(|| {
        PathBuf::from(format!(
            "AutoVmafTarget_result_{}.csv",
            stamp()
        ))
    });
    let mut f = File::create(&out).with_context(|| format!("写入 {} 失败", out.display()))?;
    writeln!(
        f,
        "clip,label,start_sec,end_sec,bitrate_kbps,model,vmaf,pass,trials"
    )?;
    for row in &rows {
        writeln!(f, "{row}")?;
    }

    println!("\n===== 结果 =====");
    println!("CSV: {}", out.display());
    let passed: Vec<u32> = rows
        .iter()
        .filter_map(|r| {
            let p: Vec<&str> = r.split(',').collect();
            if p.get(7) == Some(&"yes") {
                p.get(4)?.parse().ok()
            } else {
                None
            }
        })
        .collect();
    if let Some(&best) = passed.iter().max() {
        println!("全局建议码率 (覆盖全部样本): {best} kbps");
    } else {
        println!("所有样本均未达标；请提高 --bitrate-max 或降低 --threshold");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_time() {
        assert_eq!(parse_time("00:05:15").unwrap(), 315.0);
        assert_eq!(parse_time("5:15").unwrap(), 315.0);
        assert_eq!(parse_time("1:02:03").unwrap(), 3723.0);
        assert_eq!(parse_time("315").unwrap(), 315.0);
        assert!(parse_time("abc").is_err());
    }

    #[test]
    fn test_coarse_rates() {
        assert_eq!(coarse_rates(1920, 1080)[0], 800);
        assert_eq!(coarse_rates(3840, 2160)[0], 2000);
        assert_eq!(coarse_rates(1280, 720)[0], 500);
    }

    #[test]
    fn test_fmt_time() {
        assert_eq!(fmt_time(315.0), "00:05:15");
        assert_eq!(fmt_time(653.279), "00:10:53");
    }
}
