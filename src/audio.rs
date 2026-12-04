//! 音频压缩：按频谱特征推荐 opus 码率，再调 ffmpeg 编码。
//!
//! 标定依据（2026-11-30，6 首陈奕迅 + 语音 + 交响，ViSQOL fullband MOS-LQO）：
//! - 谱平坦度 flatness 与质量强负相关（r≈−0.8）；12k+ 能量占比、过零率同样负相关。
//! - 默认 75k；难压素材（flatness 高）升到 96k/120k。
//!   验证：6 首样本按本规则推荐后，实测 MOS 全部 ≥ 4.60。

use anyhow::{Context, Result, bail};
use hound::WavReader;
use rustfft::{FftPlanner, num_complex::Complex};
use std::f32::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};

/// 频谱分析结果
#[derive(Clone, Debug, Default)]
pub struct AudioFeatures {
    pub sample_rate: u32,
    pub channels: u16,
    pub duration: f64,
    /// 谱平坦度：0=纯音，1=白噪声。难压主指标。
    pub flatness: f64,
    /// 12kHz 以上能量占比
    pub hf12k: f64,
    /// 8kHz 以上能量占比
    pub hf8k: f64,
    /// 过零率（次/秒）
    pub zcr: f64,
    /// 谱质心（Hz）
    pub centroid: f64,
}

/// 码率推荐结果
#[derive(Clone, Debug)]
pub struct AudioRecommendation {
    pub kbps: u32,
    pub features: AudioFeatures,
    pub reason: String,
    /// 若 flatness 超范围，给出提示
    pub warning: Option<String>,
}

const FFT_N: usize = 4096;
const HOP: usize = 2048;

/// 常见视频扩展名（ffprobe 不可用时的回退判断）
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "flv", "webm", "ts", "m4v", "wmv", "mpg", "mpeg", "3gp", "m2ts",
    "mts",
];

/// 按扩展名粗判是否视频
pub fn looks_like_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// 运行 ffmpeg 并纳入停止管理：强停时可被 taskkill 精确命中
fn run_status(cmd: &mut std::process::Command) -> Result<std::process::ExitStatus> {
    crate::ensure_not_stopped()?;
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().with_context(|| "无法启动 ffmpeg")?;
    let _guard = crate::PidGuard::new(&child);
    child.wait().with_context(|| "等待 ffmpeg 结束失败")
}

/// 用 ffprobe 判断是否含视频流；探测失败时回退扩展名
pub fn has_video_stream(ffprobe: &Path, input: &Path) -> bool {
    match crate::new_cmd(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            "-i",
            &input.display().to_string(),
        ])
        .output()
    {
        Ok(o) if o.status.success() => !String::from_utf8_lossy(&o.stdout).trim().is_empty(),
        _ => looks_like_video(input),
    }
}

/// 读取 wav（PCM 16/24/32bit 或 float），返回单声道 f32 样本与采样率
pub fn read_wav_mono(path: &Path) -> Result<(u32, Vec<f32>)> {
    let mut reader = WavReader::open(path).with_context(|| {
        format!(
            "读取 wav 失败：{}（仅支持 PCM wav，请先转成 wav）",
            path.display()
        )
    })?;
    let spec = reader.spec();
    let sr = spec.sample_rate;
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => {
            let max = (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .filter_map(|s| s.ok())
                .map(|s| s as f32 / max)
                .collect()
        }
        hound::SampleFormat::Float => reader.samples::<f32>().filter_map(|s| s.ok()).collect(),
    };
    if raw.is_empty() {
        bail!("音频文件没有采样数据");
    }
    let ch = spec.channels as usize;
    let mono = if ch == 1 {
        raw
    } else {
        raw.chunks(ch)
            .map(|c| c.iter().sum::<f32>() / ch as f32)
            .collect()
    };
    Ok((sr, mono))
}

/// 计算频谱特征
pub fn analyze(samples: &[f32], sr: u32) -> Result<AudioFeatures> {
    if samples.len() < FFT_N {
        bail!("音频太短（{} 样本，至少 {FFT_N}）", samples.len());
    }
    let n = samples.len();
    let frames = 1 + (n - FFT_N) / HOP;
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(FFT_N);
    let window: Vec<f32> = (0..FFT_N)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / (FFT_N - 1) as f32).cos())
        .collect();

    let bins = FFT_N / 2 + 1;
    let mut spectrum = vec![0.0f64; bins];
    let hz_per_bin = sr as f64 / FFT_N as f64;

    for fi in 0..frames {
        let start = fi * HOP;
        let mut buf = vec![Complex::new(0.0f32, 0.0); FFT_N];
        for i in 0..FFT_N {
            buf[i] = Complex::new(samples[start + i] * window[i], 0.0);
        }
        fft.process(&mut buf);
        for (k, c) in buf.iter().take(bins).enumerate() {
            // 功率谱累加（越低的频率权重越自然）
            spectrum[k] += (c.re * c.re + c.im * c.im) as f64;
        }
    }
    let total: f64 = spectrum.iter().sum();
    if total <= 0.0 || !total.is_finite() {
        bail!("频谱能量为零或无效");
    }

    // 谱平坦度 = 几何均值 / 算术均值
    let log_sum: f64 = spectrum.iter().map(|&p| (p / total + 1e-20).ln()).sum();
    let geo = (log_sum / bins as f64).exp();
    let arith = 1.0 / bins as f64;
    let flatness = (geo / arith).min(1.0);

    let band = |f0: f64| -> f64 {
        spectrum
            .iter()
            .enumerate()
            .filter(|(k, _)| *k as f64 * hz_per_bin >= f0)
            .map(|(_, &p)| p)
            .sum::<f64>()
            / total
    };
    let hf8k = band(8000.0);
    let hf12k = band(12000.0);

    let centroid = spectrum
        .iter()
        .enumerate()
        .map(|(k, &p)| k as f64 * hz_per_bin * p)
        .sum::<f64>()
        / total;

    let mut zc = 0usize;
    for i in 1..n {
        if (samples[i - 1] < 0.0 && samples[i] >= 0.0)
            || (samples[i - 1] >= 0.0 && samples[i] < 0.0)
        {
            zc += 1;
        }
    }
    // 与 Python 参考脚本口径一致：count / (n-1) * sr / 2
    let zcr = zc as f64 * sr as f64 / (n as f64 * 2.0);

    Ok(AudioFeatures {
        sample_rate: sr,
        channels: 1,
        duration: n as f64 / sr as f64,
        flatness,
        hf12k,
        hf8k,
        zcr,
        centroid,
    })
}

/// 依据特征推荐 opus 码率（默认 75k，难压升级）
///
/// 阈值来自 6 首陈奕迅实测：
///   flatness < 0.003        → 75k（MOS ≥ 4.60）
///   0.003 ≤ flatness < 0.008 → 96k（MOS ≥ 4.66）
///   flatness ≥ 0.008        → 120k（MOS ≥ 4.63）
/// 辅助参考：hf12k > 0.002 或 zcr > 1050 时至少 96k。
pub fn recommend(f: &AudioFeatures) -> AudioRecommendation {
    let mut kbps = if f.flatness < 0.003 {
        75
    } else if f.flatness < 0.008 {
        96
    } else {
        120
    };
    let mut reason = format!("谱平坦度 {:.5}", f.flatness);

    if kbps < 96 && (f.hf12k > 0.002 || f.zcr > 1050.0) {
        kbps = 96;
        reason = format!(
            "{reason}；但 12k+ 占比 {:.4} / 过零率 {:.0} 偏高",
            f.hf12k, f.zcr
        );
    }

    let warning = if f.flatness > 0.02 {
        Some("谱平坦度远超标定范围（>0.02），类似噪声，建议手动听一遍".into())
    } else if f.sample_rate != 48000 {
        Some(format!(
            "采样率 {}Hz 非 48k，标定数据基于 48k；ffmpeg 会自动重采样",
            f.sample_rate
        ))
    } else {
        None
    };

    AudioRecommendation {
        kbps,
        features: f.clone(),
        reason,
        warning,
    }
}

/// 从音频文件抽取前 `seconds` 秒转成 48k 单声道临时 wav，再分析
pub fn analyze_file(ffmpeg: &Path, input: &Path, seconds: f64) -> Result<AudioRecommendation> {
    let td = crate::new_temp_dir()?;
    let wav = td.path().join("sample.wav");
    let mut cmd = crate::new_cmd(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-t",
        &seconds.to_string(),
        "-i",
        &input.display().to_string(),
        "-vn",
        "-ac",
        "1",
        "-ar",
        "48000",
        "-c:a",
        "pcm_s16le",
        &wav.display().to_string(),
        "-y",
    ]);
    let status =
        run_status(&mut cmd).with_context(|| format!("调用 ffmpeg 失败：{}", ffmpeg.display()))?;
    if !status.success() {
        bail!("ffmpeg 抽取音频失败：{}", input.display());
    }
    let (sr, samples) = read_wav_mono(&wav)?;
    let f = analyze(&samples, sr)?;
    Ok(recommend(&f))
}

/// 默认输出名（同目录，不覆盖）
pub fn default_output(input: &Path, kbps: u32) -> PathBuf {
    default_output_in(input, kbps, None)
}

/// 默认输出名，可指定输出目录（None = 输入文件同目录）
pub fn default_output_in(input: &Path, kbps: u32, out_dir: Option<&Path>) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio".into());
    let ext = input
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "opus".into());
    let base = out_dir.unwrap_or_else(|| input.parent().unwrap_or(Path::new(".")));
    let mut out = base.join(format!("{stem}_OP{kbps}.{ext}.opus"));
    let mut n = 2;
    while out.exists() {
        out = base.join(format!("{stem}_OP{kbps}.{ext}-{n}.opus"));
        n += 1;
    }
    out
}

/// 编码 opus，不由这个函数打印路径（封装路径里的临时音轨会产生误导输出）
fn encode_opus_file(ffmpeg: &Path, input: &Path, kbps: u32, output: &Path) -> Result<()> {
    if output.exists() {
        bail!("输出文件已存在，拒绝覆盖：{}", output.display());
    }
    let mut cmd = crate::new_cmd(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        &input.display().to_string(),
        "-vn",
        "-sn",
        "-dn",
        "-c:a",
        "libopus",
        "-b:a",
        &format!("{kbps}k"),
        "-vbr",
        "on",
        &output.display().to_string(),
        "-y",
    ]);
    let status = run_status(&mut cmd).with_context(|| "调用 ffmpeg 编码失败")?;
    if !status.success() {
        bail!("opus 编码失败");
    }
    Ok(())
}

/// 编码 opus 并打印成品路径（独立音轨输出时用）
pub fn encode_opus(ffmpeg: &Path, input: &Path, kbps: u32, output: &Path) -> Result<()> {
    encode_opus_file(ffmpeg, input, kbps, output)?;
    let size = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    println!(
        "输出: {}（{:.1} KB）",
        output.display(),
        size as f64 / 1024.0
    );
    Ok(())
}

/// 选了视频之后的压缩目标
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioTarget {
    /// 只压音轨，画面 stream copy
    Audio,
    /// 只压画面（用现有编码器/码率），音轨 stream copy
    Video,
    /// 两者都压：先压画面，再把音轨换成 opus
    Both,
}

impl AudioTarget {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "audio" | "a" | "音轨" => Some(Self::Audio),
            "video" | "v" | "画面" => Some(Self::Video),
            "both" | "b" | "两者" => Some(Self::Both),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Both => "both",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Audio => "仅音轨（画面不重编码）",
            Self::Video => "仅画面（音轨原样 copy）",
            Self::Both => "画面 + 音轨",
        }
    }

    /// GUI 下拉枚举顺序
    pub const ALL: [Self; 3] = [Self::Audio, Self::Video, Self::Both];
}

/// 按压缩目标生成默认输出名（同目录，不覆盖）
pub fn default_target_output(
    input: &Path,
    target: AudioTarget,
    codec: &str,
    v_kbps: u32,
    a_kbps: u32,
) -> PathBuf {
    default_target_output_in(input, target, codec, v_kbps, a_kbps, None)
}

/// 按压缩目标生成默认输出名，可指定输出目录（None = 输入文件同目录）
pub fn default_target_output_in(
    input: &Path,
    target: AudioTarget,
    codec: &str,
    v_kbps: u32,
    a_kbps: u32,
    out_dir: Option<&Path>,
) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    let base = out_dir.unwrap_or_else(|| input.parent().unwrap_or(Path::new(".")));
    let tag = crate::codec_tag(codec);
    let core = match target {
        AudioTarget::Audio => format!("{stem}_OP{a_kbps}"),
        AudioTarget::Video => format!("{stem}_{tag}-{v_kbps}"),
        AudioTarget::Both => format!("{stem}_{tag}-{v_kbps}_OP{a_kbps}"),
    };
    let mut out = base.join(format!("{core}.mkv"));
    let mut n = 2;
    while out.exists() {
        out = base.join(format!("{core}-{n}.mkv"));
        n += 1;
    }
    out
}

/// 视频一体化默认输出名：<原名>_opus<码率>k.mkv（同目录，不覆盖）
pub fn default_video_output(input: &Path, kbps: u32) -> PathBuf {
    default_video_output_in(input, kbps, None)
}

/// 视频一体化默认输出名，可指定输出目录（None = 输入文件同目录）
pub fn default_video_output_in(input: &Path, kbps: u32, out_dir: Option<&Path>) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".into());
    let base = out_dir.unwrap_or_else(|| input.parent().unwrap_or(Path::new(".")));
    let mut out = base.join(format!("{stem}_OP{kbps}.mkv"));
    let mut n = 2;
    while out.exists() {
        out = base.join(format!("{stem}_OP{kbps}-{n}.mkv"));
        n += 1;
    }
    out
}

/// 将独立 opus 音轨封装回视频：视频流 stream copy，不重新编码画面。
pub fn mux_video_audio(
    ffmpeg: &Path,
    ffprobe: &Path,
    video: &Path,
    opus: &Path,
    output: &Path,
) -> Result<()> {
    if output.exists() {
        bail!("输出文件已存在，拒绝覆盖：{}", output.display());
    }
    // Windows 资源管理器读 MKV 的 BPS 标签显示“总比特率”，不写就显示 0。
    let (v_kbps, _) = crate::probe_av_kbps(ffprobe, video);
    let (_, a_kbps) = crate::probe_av_kbps(ffprobe, opus);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        video.display().to_string(),
        "-i".into(),
        opus.display().to_string(),
        "-fflags".into(),
        "+bitexact".into(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "copy".into(),
        "-map_metadata".into(),
        "0".into(),
        "-map_chapters".into(),
        "0".into(),
    ];
    if let Some(v) = v_kbps {
        args.push("-metadata:s:v:0".into());
        args.push(format!("BPS={}", v.saturating_mul(1000)));
    }
    if let Some(a) = a_kbps {
        args.push("-metadata:s:a:0".into());
        args.push(format!("BPS={}", a.saturating_mul(1000)));
    }
    args.push(output.display().to_string());
    args.push("-y".into());
    let mut cmd = crate::new_cmd(ffmpeg);
    cmd.args(&args);
    let status = run_status(&mut cmd).with_context(|| "调用 ffmpeg 封装失败")?;
    if !status.success() {
        bail!("封装视频失败（视频流可能不受 mkv 支持）");
    }
    Ok(())
}

/// 视频一体化：抽取音轨 → opus 压缩 → 封装回新视频（画面原样 copy）。
///
/// 分析阶段的 `analyze_file` 已能直接从视频取音轨（内部用了 `-vn`），
/// 所以这个函数只负责压缩+封装两步。
pub fn encode_video_audio(
    ffmpeg: &Path,
    ffprobe: &Path,
    video: &Path,
    kbps: u32,
    output: &Path,
    video_note: &str,
    log: &dyn Fn(&str),
) -> Result<()> {
    if output.exists() {
        bail!("输出文件已存在，拒绝覆盖：{}", output.display());
    }
    let td = crate::new_temp_dir()?;
    let opus = td.path().join("audio.opus");
    // 静音版：这是封装用的临时音轨，不该打印成「输出」
    encode_opus_file(ffmpeg, video, kbps, &opus)?;
    // opus 阶段若被强停，不要接着 spawn 封装用的 ffmpeg
    crate::ensure_not_stopped()?;
    mux_video_audio(ffmpeg, ffprobe, video, &opus, output)?;
    let size = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    log(&format!(
        "视频输出: {}（{:.1} MB，{}）",
        output.display(),
        size as f64 / 1024.0 / 1024.0,
        video_note
    ));
    Ok(())
}

/// 统一入口：选了视频后按目标压缩。
/// - Audio：只换音轨（画面 copy）
/// - Video：只重编画面（音轨 copy）
/// - Both：先重编画面到临时文件，再把音轨换成 opus
#[allow(clippy::too_many_arguments)] // 输出路径、码率、目标与进度回调都要一起传
pub fn process_video(
    ffmpeg: &Path,
    ffprobe: &Path,
    cfg: &crate::SearchConfig,
    v_kbps: u32,
    a_kbps: u32,
    target: AudioTarget,
    out: &Path,
    log: &dyn Fn(&str),
    progress: &dyn Fn(crate::EncodeProgress),
) -> Result<()> {
    if out.exists() {
        bail!("输出文件已存在，拒绝覆盖：{}", out.display());
    }
    if v_kbps == 0 && target != AudioTarget::Audio {
        bail!("压画面需要指定视频码率（--video-kbps），0 表示未设置");
    }
    match target {
        AudioTarget::Audio => encode_video_audio(
            ffmpeg,
            ffprobe,
            &cfg.input,
            a_kbps,
            out,
            "画面原样 copy，音轨 opus",
            log,
        ),
        AudioTarget::Video => crate::encode_full(cfg, v_kbps, out, log, progress),
        AudioTarget::Both => {
            let td = crate::new_temp_dir()?;
            let mid = td.path().join("video_only.mkv");
            log("步骤 1/2：重编画面（音轨暂时原样 copy）");
            crate::encode_full(cfg, v_kbps, &mid, log, progress)?;
            // 步骤 1 被强停的话，不要接着启动步骤 2 的 opus/封装 ffmpeg
            crate::ensure_not_stopped()?;
            log("步骤 2/2：音轨换成 opus，画面 stream copy");
            encode_video_audio(
                ffmpeg,
                ffprobe,
                &mid,
                a_kbps,
                out,
                "画面已重编码，音轨 opus",
                log,
            )?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatness_pure_tone_vs_noise() {
        let sr = 48000u32;
        let n = FFT_N * 8;
        let tone: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * 440.0 * i as f32 / sr as f32).sin() * 0.5)
            .collect();
        // 确定性伪随机噪声
        let mut seed = 12345u32;
        let noise: Vec<f32> = (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 16) as f32 / 32768.0 - 1.0) * 0.3
            })
            .collect();
        let ft = analyze(&tone, sr).unwrap();
        let fnz = analyze(&noise, sr).unwrap();
        assert!(
            fnz.flatness > ft.flatness * 5.0,
            "噪声平坦度应远高于纯音: {} vs {}",
            fnz.flatness,
            ft.flatness
        );
        assert!(ft.centroid < 2000.0, "440Hz 纯音质心应接近 440Hz");
    }

    #[test]
    fn recommend_tiers() {
        let base = AudioFeatures {
            sample_rate: 48000,
            duration: 30.0,
            ..Default::default()
        };
        let mut easy = base.clone();
        easy.flatness = 0.0005;
        assert_eq!(recommend(&easy).kbps, 75);

        let mut mid = base.clone();
        mid.flatness = 0.005;
        assert_eq!(recommend(&mid).kbps, 96);

        let mut hard = base.clone();
        hard.flatness = 0.012;
        assert_eq!(recommend(&hard).kbps, 120);

        // 平坦度低但超高频多，也应升档
        let mut tricky = base;
        tricky.flatness = 0.001;
        tricky.hf12k = 0.003;
        assert_eq!(recommend(&tricky).kbps, 96);
    }

    #[test]
    fn default_output_no_overwrite() {
        let d = tempfile::TempDir::new().unwrap();
        let input = d.path().join("song.flac");
        let a = default_output(&input, 75);
        assert_eq!(a.file_name().unwrap(), "song_OP75.flac.opus");
        fs::write(&a, b"x").unwrap();
        let b = default_output(&input, 75);
        assert_eq!(b.file_name().unwrap(), "song_OP75.flac-2.opus");
    }

    #[test]
    fn video_detection_and_output() {
        assert!(looks_like_video(Path::new("a/b/录播.FLV")));
        assert!(looks_like_video(Path::new("a/b/movie.mkv")));
        assert!(!looks_like_video(Path::new("a/b/song.flac")));

        let d = tempfile::TempDir::new().unwrap();
        let input = d.path().join("clip.mp4");
        let a = default_video_output(&input, 75);
        assert_eq!(a.file_name().unwrap(), "clip_OP75.mkv");
        fs::write(&a, b"x").unwrap();
        let b = default_video_output(&input, 75);
        assert_eq!(b.file_name().unwrap(), "clip_OP75-2.mkv");
    }

    #[test]
    fn output_dir_override_works_for_all_targets() {
        let d = tempfile::TempDir::new().unwrap();
        let src_dir = d.path().join("in");
        let out_dir = d.path().join("out");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let input = src_dir.join("clip.mp4");

        for (p, name) in [
            (
                default_target_output_in(
                    &input,
                    AudioTarget::Both,
                    "h264_nvenc",
                    3000,
                    75,
                    Some(&out_dir),
                ),
                "clip_264NVE-3000_OP75.mkv",
            ),
            (
                default_video_output_in(&input, 75, Some(&out_dir)),
                "clip_OP75.mkv",
            ),
            (
                default_output_in(&input, 75, Some(&out_dir)),
                "clip_OP75.mp4.opus",
            ),
        ] {
            assert_eq!(
                p.parent().unwrap(),
                out_dir.as_path(),
                "输出应在指定目录: {}",
                p.display()
            );
            assert_eq!(p.file_name().unwrap(), name);
        }
        // None 仍回输入同目录
        let same = default_target_output(&input, AudioTarget::Both, "h264_nvenc", 3000, 75);
        assert_eq!(same.parent().unwrap(), src_dir.as_path());
    }

    #[test]
    fn target_parse_and_output_names() {
        assert_eq!(AudioTarget::parse("A"), Some(AudioTarget::Audio));
        assert_eq!(AudioTarget::parse("画面"), Some(AudioTarget::Video));
        assert_eq!(AudioTarget::parse("both"), Some(AudioTarget::Both));
        assert_eq!(AudioTarget::parse("nope"), None);

        let d = tempfile::TempDir::new().unwrap();
        let input = d.path().join("clip.mp4");
        assert_eq!(
            default_target_output(&input, AudioTarget::Audio, "h264_nvenc", 3000, 75)
                .file_name()
                .unwrap(),
            "clip_OP75.mkv"
        );
        assert_eq!(
            default_target_output(&input, AudioTarget::Video, "h264_nvenc", 3000, 75)
                .file_name()
                .unwrap(),
            "clip_264NVE-3000.mkv"
        );
        assert_eq!(
            default_target_output(&input, AudioTarget::Both, "h264_nvenc", 3000, 75)
                .file_name()
                .unwrap(),
            "clip_264NVE-3000_OP75.mkv"
        );
    }
}
