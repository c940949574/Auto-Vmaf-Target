use anyhow::{Context, Result, anyhow, bail};
use autovmaftarget::{
    DOC_NAMES, Row, SearchConfig, TargetMetric, default_preset, encoder_doc, encoder_label,
    find_ffmpeg, global_recommendation, run_search, version_line,
};
use clap::Parser;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Parser, Debug)]
#[command(
    name = "AutoVmafTarget",
    version,
    about = "Find the minimum hardware-encoder bitrate that reaches a target VMAF"
)]
struct Args {
    /// 输入视频路径（可重复；按顺序依次处理）
    #[arg(short, long)]
    input: Vec<PathBuf>,

    /// 输入目录：扫描其中的视频文件加入队列（可与其他 -i 混用）
    #[arg(long)]
    input_dir: Option<PathBuf>,

    /// 打印编码器说明；不给名字则列出全部内置说明
    #[arg(long, value_name = "ENCODER", num_args = 0..=1, default_missing_value = "")]
    doc: Option<String>,

    /// 显式指定 ffmpeg.exe 路径
    #[arg(long)]
    ffmpeg: Option<PathBuf>,

    /// 硬件编码器名（如 av1_nvenc / hevc_nvenc / h264_nvenc / av1_qsv）
    #[arg(long, default_value = "av1_nvenc")]
    codec: String,

    /// 采样起点，可重复；默认 00:05:15
    #[arg(long)]
    at: Vec<String>,

    /// 随机片段数（分层随机覆盖全片；>0 时忽略 --at/--center，每段时长仍由 --clip 决定）
    #[arg(long, default_value_t = 0)]
    random_clips: usize,

    /// 随机采样种子；0 = 每次自动换一组（生成的实际值会打进日志与 CSV，可据此复现）
    #[arg(long, default_value_t = 1)]
    seed: u64,

    /// 不取视频正中间那段
    #[arg(long)]
    no_center: bool,

    /// 片段时长（秒）
    #[arg(long, default_value_t = 15.0)]
    clip: f64,

    /// VMAF 目标阈值（0–100）
    #[arg(long, default_value_t = 90.0)]
    threshold: f64,

    /// SSIM 目标阈值，按 SSIM×100 计（默认 95 = 0.9500）
    #[arg(long, default_value_t = 95.0)]
    ssim_threshold: f64,

    /// VMAF 下浮容差：实测低于目标多少仍算达标（默认 0.2）
    #[arg(long, default_value_t = 0.2)]
    vmaf_tol_down: f64,

    /// VMAF 上浮容差：实测高于目标多少以内直接定案，不再逼近（默认 0.4）
    #[arg(long, default_value_t = 0.4)]
    vmaf_tol_up: f64,

    /// 二分判定指标：vmaf / ssim / both（both = 两个阈值都达标）
    #[arg(long, default_value = "vmaf", value_parser = ["vmaf", "ssim", "both"])]
    metric: String,

    /// 片段测量抽样：每 N 帧取 1 帧（1 = 逐帧；调大更快，但跳帧会让 VMAF 偏高）
    #[arg(long, default_value_t = 1)]
    clip_skip: u32,

    /// VMAF 内置模型名
    #[arg(long, default_value = "vmaf_v1.0.16_3d0h")]
    model: String,

    /// 编码 preset（留空 = 按编码器取默认：NVENC p6 / x264 medium / SVT-AV1 6 …）
    #[arg(long, default_value = "")]
    preset: String,

    /// 编码 tune（仅 NVENC 生效）
    #[arg(long, default_value = "hq")]
    tune: String,

    /// 追加给 ffmpeg 的自定义编码参数（如 -x264-params "keyint=30"；可覆盖默认编码参数）
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    ffmpeg_extra: String,

    /// 码率搜索下限 kbps
    #[arg(long)]
    bitrate_min: Option<u32>,

    /// 码率搜索上限 kbps（不给则取原片码率的 75%）
    #[arg(long)]
    bitrate_max: Option<u32>,

    /// 二分最大次数
    #[arg(long, default_value_t = 7)]
    max_iter: usize,

    /// 用原二分搜索代替默认的率失真曲线逼近
    #[arg(long)]
    binary: bool,

    /// 并行度 1~3（默认 1，最稳）；硬件编码同样生效，高端显卡可用 2~3。0 = 按 CPU 推算（封顶 3）
    #[arg(long, default_value_t = 1)]
    parallel: usize,

    /// 不计算 PSNR（默认开；走 libvmaf 特征，几乎不增加耗时）
    #[arg(long)]
    no_psnr: bool,

    /// 不计算 SSIM（默认开；同一趟解码的并行分支，实测 +5~10%）
    #[arg(long)]
    no_ssim: bool,

    /// 兼容旧参数：SSIM 现在默认开，传它不改变任何行为
    #[arg(long, hide = true)]
    ssim: bool,

    /// 额外计算 XPSNR（默认关；要拆两路输出，实测 +30~40%）
    #[arg(long)]
    xpsnr: bool,

    /// 兼容旧参数：XPSNR 现在默认关，传它不改变任何行为
    #[arg(long, hide = true)]
    no_xpsnr: bool,

    /// 输出 CSV 路径
    #[arg(long)]
    out: Option<PathBuf>,

    /// 搜索完成后，用建议码率把整片压一遍并测全片 VMAF/PSNR（默认不做）
    #[arg(long)]
    full: bool,

    /// 整片输出路径（默认源文件同目录，自动避免覆盖）
    #[arg(long)]
    full_out: Option<PathBuf>,

    /// 整片测量抽样上限（每 N 帧取 1 帧；窗口越短自动越密，约 60s 当量）
    #[arg(long, default_value_t = 10)]
    full_skip: u32,

    /// 整片测量起始时间（秒，默认 0 = 从头；起点 + 时长超出片长时自动改为从头测）
    #[arg(long, default_value_t = 0.0)]
    full_measure_start: f64,

    /// 整片测量时长上限（秒，默认 600 = 10 分钟；0 = 测到片尾）
    #[arg(long, default_value_t = 600.0)]
    full_measure_sec: f64,

    /// 暂存根目录（压缩中间成品/wav/测量工作目录）；默认 = 程序所在目录/VideoTemp
    #[arg(long)]
    temp_dir: Option<PathBuf>,

    /// 只打印采样计划，不执行
    #[arg(long)]
    dry_run: bool,

    /// 音频模式：按频谱特征推荐 opus 码率并压缩（输入可传任意音频/视频）
    #[arg(long)]
    audio: bool,

    /// 音频分析时长（秒）
    #[arg(long, default_value_t = 30.0)]
    audio_seconds: f64,

    /// 强制指定 opus 码率（跳过频谱分析与推荐）
    #[arg(long)]
    audio_kbps: Option<u32>,

    /// 音频输出路径（默认同目录，自动避免覆盖）
    #[arg(long)]
    audio_out: Option<PathBuf>,

    /// 只分析并推荐码率，不实际压缩
    #[arg(long)]
    audio_analyze_only: bool,

    /// 输入是视频时只输出 opus 音轨，不封装回视频（默认会自动封装）
    #[arg(long)]
    audio_no_mux: bool,

    /// 压缩目标：audio=仅音轨（默认）/ video=仅画面 / both=两者
    #[arg(long, default_value = "audio")]
    audio_target: String,

    /// 画面码率 kbps（video/both 用；不给则取原片码率的 75%）
    #[arg(long)]
    video_kbps: Option<u32>,

    /// 整片压缩时把音轨重编码为 opus 的码率 kbps（如 75）。
    /// 不给则音轨原样 copy（原行为）。
    #[arg(long)]
    full_audio_kbps: Option<u32>,
}

fn stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn video_line(m: &autovmaftarget::Meta, cap_override: Option<u32>) -> String {
    let mut s = format!(
        "{}x{} | {:.3}fps | {}",
        m.width,
        m.height,
        m.fps,
        autovmaftarget::fmt_time(m.duration)
    );
    let cap = cap_override.unwrap_or_else(|| autovmaftarget::auto_cap_kbps(m));
    let cap_note = if cap_override.is_some() {
        "手动上限"
    } else {
        "自动上限 = 原片 75%"
    };
    match m.bitrate_kbps {
        Some(b) => s.push_str(&format!(
            " | 原片 {:.1} Mbps（{cap_note} {cap} kbps）",
            b as f64 / 1000.0
        )),
        None => s.push_str(&format!(" | 原片码率未知（{cap_note} {cap} kbps）")),
    }
    s
}

fn print_docs(which: &str) -> Result<()> {
    let one = |name: &str| -> Result<()> {
        let doc = encoder_doc(name)
            .ok_or_else(|| anyhow!("没有 {name} 的说明；用 --doc 不带参数可列出全部"))?;
        println!("{}  —  {}", name, encoder_label(name));
        println!("  用途  : {}", doc.summary);
        println!("  preset: {}", doc.preset);
        println!("  码控  : {}", doc.rate);
        println!("  优点  : {}", doc.pros);
        println!("  限制  : {}", doc.cons);
        println!("  文档  : {}\n", doc.url);
        Ok(())
    };

    if which.trim().is_empty() {
        println!("内置编码器说明（共 {} 个）\n", DOC_NAMES.len());
        for name in DOC_NAMES {
            one(name)?;
        }
        return Ok(());
    }
    one(which.trim())
}

fn write_csv(path: &PathBuf, rows: &[Row]) -> Result<()> {
    let mut f = File::create(path).with_context(|| format!("写入 {} 失败", path.display()))?;
    writeln!(f, "{}", Row::csv_header())?;
    for row in rows {
        writeln!(f, "{}", row.to_csv_line())?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();

    // 暂存目录在任何临时文件产生前设置；环境变量 AVT_TEMP_DIR 优先级更高
    autovmaftarget::set_temp_root(args.temp_dir.clone());
    // 上次异常退出留下的 avt_* 孤儿目录，启动时顺手清一次
    let _ = autovmaftarget::clean_stale_temp_dirs(autovmaftarget::STALE_TEMP_MAX_AGE);

    if let Some(name) = &args.doc {
        print_docs(name)?;
        return Ok(());
    }

    if args.audio {
        let input = args
            .input
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("音频模式需要 -i/--input 指定音频文件"))?;
        if !input.is_file() {
            bail!("输入文件不存在: {}", input.display());
        }
        let (ffmpeg, ffprobe) = find_ffmpeg(args.ffmpeg.as_deref())?;
        println!("FFmpeg : {}", version_line(&ffmpeg));
        println!("输入   : {}", input.display());
        let is_video = autovmaftarget::audio::has_video_stream(&ffprobe, &input);
        let target =
            autovmaftarget::audio::AudioTarget::parse(&args.audio_target).ok_or_else(|| {
                anyhow!(
                    "未知压缩目标 {}，可选 audio / video / both",
                    args.audio_target
                )
            })?;
        if target != autovmaftarget::audio::AudioTarget::Audio && !is_video {
            bail!("--audio-target {} 需要视频输入", target.as_str());
        }
        // 指定 .opus/.ogg 输出路径 = 只要音轨，与压画面冲突
        let audio_only_ext = args
            .audio_out
            .as_ref()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "opus" | "ogg" | "oga"))
            .unwrap_or(false);
        if args.audio_no_mux && target != autovmaftarget::audio::AudioTarget::Audio {
            bail!("--audio-no-mux 与 --audio-target {} 冲突", target.as_str());
        }
        if audio_only_ext && target != autovmaftarget::audio::AudioTarget::Audio {
            bail!("输出为 .opus 时不能压画面，请去掉 --audio-target 或改输出扩展名");
        }
        println!("目标   : {}", target.label());
        if is_video {
            println!(
                "检测到视频：{}",
                match target {
                    autovmaftarget::audio::AudioTarget::Audio => "画面 stream copy，只换音轨",
                    autovmaftarget::audio::AudioTarget::Video => "画面按码率重编，音轨原样 copy",
                    autovmaftarget::audio::AudioTarget::Both => "画面重编 + 音轨换成 opus",
                }
            );
        }

        let need_audio = target != autovmaftarget::audio::AudioTarget::Video;
        let rec = if need_audio {
            match args.audio_kbps {
                Some(k) => autovmaftarget::audio::AudioRecommendation {
                    kbps: k,
                    features: autovmaftarget::audio::AudioFeatures::default(),
                    reason: "手动指定码率，跳过频谱分析".into(),
                    warning: None,
                },
                None => {
                    let r =
                        autovmaftarget::audio::analyze_file(&ffmpeg, &input, args.audio_seconds)?;
                    println!(
                        "频谱   : 平坦度 {:.5} | 12k+ {:.4} | 8k+ {:.4} | 过零率 {:.0}/s | 质心 {:.0}Hz",
                        r.features.flatness,
                        r.features.hf12k,
                        r.features.hf8k,
                        r.features.zcr,
                        r.features.centroid
                    );
                    println!("推荐   : {} kbps（依据：{}）", r.kbps, r.reason);
                    if let Some(w) = &r.warning {
                        println!("注意   : {w}");
                    }
                    r
                }
            }
        } else {
            autovmaftarget::audio::AudioRecommendation {
                kbps: 0,
                features: autovmaftarget::audio::AudioFeatures::default(),
                reason: "仅压画面，音轨不处理".into(),
                warning: None,
            }
        };
        if args.audio_analyze_only {
            if need_audio {
                println!("\n--audio-analyze-only：只分析，未压缩。");
            } else {
                println!("\n--audio-analyze-only：仅画面目标不测评音频，未压缩。");
            }
            return Ok(());
        }

        // 纯音频输出（非视频输入 / --audio-no-mux / 指定了 .opus 路径）
        let audio_only = !is_video || args.audio_no_mux || audio_only_ext;
        if audio_only {
            let out = args
                .audio_out
                .clone()
                .unwrap_or_else(|| autovmaftarget::audio::default_output(&input, rec.kbps));
            println!("\n===== Opus 压缩（{} kbps，只输出音轨）=====", rec.kbps);
            autovmaftarget::audio::encode_opus(&ffmpeg, &input, rec.kbps, &out)?;
            return Ok(());
        }

        let v_kbps = match args.video_kbps {
            Some(k) => k,
            None => {
                let meta = autovmaftarget::probe_video(&ffprobe, &input)?;
                autovmaftarget::auto_cap_kbps(&meta)
            }
        };
        println!(
            "\n===== 压缩（目标 {}{}）=====",
            target.label(),
            if target == autovmaftarget::audio::AudioTarget::Audio {
                format!("，音轨 {} kbps", rec.kbps)
            } else {
                format!(
                    "，画面 {} kbps，音轨 {}",
                    v_kbps,
                    if rec.kbps > 0 {
                        format!("{} kbps", rec.kbps)
                    } else {
                        "原样".into()
                    }
                )
            }
        );
        let cfg = SearchConfig {
            input: input.clone(),
            ffmpeg: ffmpeg.clone(),
            ffprobe: ffprobe.clone(),
            at: Vec::new(),
            center: false,
            clip: args.clip,
            threshold: args.threshold,
            ssim_threshold: args.ssim_threshold,
            vmaf_tol_down: args.vmaf_tol_down.clamp(0.0, 5.0),
            vmaf_tol_up: args.vmaf_tol_up.clamp(0.0, 5.0),
            model: args.model.clone(),
            codec: args.codec.clone(),
            preset: args.preset.clone(),
            tune: args.tune.clone(),
            bitrate_min: args.bitrate_min,
            bitrate_max: Some(v_kbps),
            max_iter: args.max_iter,
            parallel: args.parallel,
            metrics: autovmaftarget::MetricSet {
                xpsnr: false,
                psnr: false,
                ssim: false,
            },
            target: autovmaftarget::TargetMetric::Vmaf,
            clip_skip: args.clip_skip,
            full_measure_start: if args.full_measure_start > 0.0 {
                Some(args.full_measure_start)
            } else {
                None
            },
            full_measure_sec: if args.full_measure_sec > 0.0 {
                Some(args.full_measure_sec)
            } else {
                None
            },
            random: None,
            ffmpeg_extra: autovmaftarget::split_ffmpeg_args(&args.ffmpeg_extra),
            use_curve: !args.binary,
            cancel: None,
        };
        let out = args.audio_out.clone().unwrap_or_else(|| {
            autovmaftarget::audio::default_target_output(
                &input, target, &cfg.codec, v_kbps, rec.kbps,
            )
        });
        let logger = |s: &str| println!("  {s}");
        autovmaftarget::audio::process_video(
            &ffmpeg,
            &ffprobe,
            &cfg,
            v_kbps,
            rec.kbps,
            target,
            &out,
            &logger,
            &|p| {
                let speed = p.speed.map(|s| format!(" · {s:.1}x")).unwrap_or_default();
                match p.kbps {
                    Some(k) => logger(&format!("压缩 {:.0}% · {k} kbps{speed}", p.pct * 100.0)),
                    None => logger(&format!("压缩 {:.0}%{speed}", p.pct * 100.0)),
                }
            },
        )?;
        let (v_actual, a_actual) = autovmaftarget::probe_av_kbps(&ffprobe, &out);
        let show = |v: Option<u32>| {
            v.map(|k| format!("{k} kbps"))
                .unwrap_or_else(|| "未知".into())
        };
        println!(
            "成品实际码率：画面 {} / 音轨 {}（目标：画面 {} kbps / 音轨 {} kbps）",
            show(v_actual),
            show(a_actual),
            v_kbps,
            rec.kbps
        );
        return Ok(());
    }

    let mut inputs: Vec<PathBuf> = args.input.clone();
    if let Some(dir) = &args.input_dir {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("无法读取输入目录 {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| {
                        matches!(
                            e.to_ascii_lowercase().as_str(),
                            "flv" | "mp4" | "mkv" | "mov" | "ts" | "m4v" | "webm" | "avi"
                        )
                    })
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        inputs.extend(files);
    }
    inputs.dedup();
    if inputs.is_empty() {
        bail!("需要 -i/--input 或 --input-dir 指定视频；只想看编码器说明可用 --doc");
    }
    if inputs.len() > 1 {
        println!("批处理队列：{} 个文件", inputs.len());
    }
    for (idx, input_path) in inputs.iter().enumerate() {
        if inputs.len() > 1 {
            println!(
                "\n===== [{}/{}] {} =====",
                idx + 1,
                inputs.len(),
                input_path.display()
            );
        }
        let input = input_path.clone();
        if !input.is_file() {
            bail!("输入文件不存在: {}", input.display());
        }

        let (ffmpeg, ffprobe) = find_ffmpeg(args.ffmpeg.as_deref())?;
        println!("FFmpeg : {}", version_line(&ffmpeg));
        println!("FFprobe: {}", ffprobe.display());
        let target = TargetMetric::parse(&args.metric)
            .ok_or_else(|| anyhow!("未知判定指标 {}，可选 vmaf / ssim / both", args.metric))?;
        let avail = autovmaftarget::detect_metrics(&ffmpeg);
        let need_ssim = !args.no_ssim || target.needs_ssim();
        if target.needs_ssim() && !avail.ssim {
            bail!(
                "该 ffmpeg 不带 ssim 滤镜，无法按 SSIM 判定；改用 --metric vmaf 或换带 ssim 的构建"
            );
        }
        let metrics = autovmaftarget::MetricSet {
            xpsnr: args.xpsnr && avail.xpsnr,
            psnr: !args.no_psnr && avail.psnr,
            ssim: need_ssim && avail.ssim,
        };
        if !args.no_psnr && !avail.psnr {
            println!("注意   : 该 ffmpeg 的 libvmaf 不带 psnr 特征，PSNR 已跳过");
        }
        if need_ssim && !avail.ssim {
            println!("注意   : 该 ffmpeg 不带 ssim 滤镜，SSIM 已跳过");
        }
        if args.xpsnr && !avail.xpsnr {
            println!("注意   : 该 ffmpeg 不带 xpsnr 滤镜，XPSNR 已跳过");
        }
        println!(
            "编码器 : {} | preset {} | 模型 {} | 判定 {}（VMAF ≥ {} / SSIM ≥ {}，片段每 {} 帧取 1） | {}",
            args.codec,
            if args.preset.trim().is_empty() {
                format!("{}（默认）", default_preset(&args.codec))
            } else {
                args.preset.clone()
            },
            args.model,
            target.label(),
            args.threshold,
            args.ssim_threshold,
            args.clip_skip,
            metrics.describe()
        );

        let cfg = SearchConfig {
            input: input.clone(),
            ffmpeg,
            ffprobe,
            at: args.at.clone(),
            center: !args.no_center,
            clip: args.clip,
            threshold: args.threshold,
            ssim_threshold: args.ssim_threshold,
            vmaf_tol_down: args.vmaf_tol_down.clamp(0.0, 5.0),
            vmaf_tol_up: args.vmaf_tol_up.clamp(0.0, 5.0),
            model: args.model.clone(),
            codec: args.codec.clone(),
            preset: args.preset.clone(),
            tune: args.tune.clone(),
            bitrate_min: args.bitrate_min,
            bitrate_max: args.bitrate_max,
            max_iter: args.max_iter,
            parallel: args.parallel,
            metrics,
            target,
            clip_skip: args.clip_skip,
            full_measure_start: if args.full_measure_start > 0.0 {
                Some(args.full_measure_start)
            } else {
                None
            },
            full_measure_sec: if args.full_measure_sec > 0.0 {
                Some(args.full_measure_sec)
            } else {
                None
            },
            random: (args.random_clips > 0)
                .then(|| autovmaftarget::RandomClips::new(args.random_clips, args.seed)),
            ffmpeg_extra: autovmaftarget::split_ffmpeg_args(&args.ffmpeg_extra),
            use_curve: !args.binary,
            cancel: None,
        };

        if args.dry_run {
            cfg.validate()?;
            let meta = autovmaftarget::probe_video(&cfg.ffprobe, &cfg.input)?;
            println!("视频   : {}", video_line(&meta, args.bitrate_max));

            let mut clip = autovmaftarget::effective_clip(&meta, cfg.clip);
            if (clip - cfg.clip).abs() > 1e-9 {
                println!(
                    "片段   : {:.1}s → {:.1}s（超过片长，改用全片）",
                    cfg.clip, clip
                );
            }
            if let Some(rc) = cfg.random
                && rc.count as f64 * clip > meta.duration
            {
                println!(
                    "随机   : {} 段 × {:.1}s 超过片长 {:.1}s，改用全片采样",
                    rc.count, clip, meta.duration
                );
                clip = meta.duration;
            }
            let mut dry_cfg = cfg.clone();
            dry_cfg.clip = clip;
            let mut auto_seed = false;
            if let Some(rc) = dry_cfg.random {
                let seed = autovmaftarget::resolve_seed(rc.seed);
                auto_seed = seed != rc.seed;
                dry_cfg.random = Some(autovmaftarget::RandomClips { seed, ..rc });
            }

            let plan = autovmaftarget::sampling_plan(&dry_cfg, &meta)?;
            for note in &plan.skipped {
                println!("{note}");
            }
            if plan.times.is_empty() {
                bail!("没有可用采样片段（视频过短），请用 --at 指定更早的起点");
            }
            if let Some(rc) = dry_cfg.random {
                println!(
                    "随机   : {} 段 × {:.1}s，seed {}{}｜分层随机，忽略 --at/--center",
                    rc.count.max(1),
                    cfg.clip,
                    rc.seed,
                    if auto_seed {
                        "（本次自动生成，想复现就传这个值）"
                    } else {
                        ""
                    }
                );
            }
            println!("\n采样计划（{} 段 × {:.1}s）", plan.times.len(), clip);
            for (i, (label, start)) in plan.times.iter().enumerate() {
                println!(
                    "  {}. {:<12} {} ~ {}",
                    i + 1,
                    label,
                    autovmaftarget::fmt_time(*start),
                    autovmaftarget::fmt_time(*start + clip)
                );
            }

            let rates = autovmaftarget::bitrate_plan(&dry_cfg, &meta)?;
            println!(
                "\n码率候选（{} 档）: {}",
                rates.rates.len(),
                rates
                    .rates
                    .iter()
                    .map(|r| r.to_string())
                    .collect::<Vec<_>>()
                    .join(" → ")
            );
            println!(
                "上限 {} / 下限 {} kbps | 判定 {}（VMAF ≥ {} / SSIM ≥ {}，片段每 {} 帧取 1） | 模型 {}",
                rates.cap,
                rates.floor,
                cfg.target.label(),
                cfg.threshold,
                cfg.ssim_threshold,
                cfg.clip_skip,
                cfg.model
            );
            println!("\n--dry-run：以上只是计划，未执行任何编码。");
            continue;
        }

        let outcome = run_search(&cfg, |s| println!("{s}"), |_| {})?;
        let (meta, rows) = (outcome.meta, outcome.rows);
        if outcome.cancelled {
            println!("已停止，保留 {} 段已完成结果", rows.len());
        }
        println!("\n视频   : {}", video_line(&meta, args.bitrate_max));

        let out = args
            .out
            .clone()
            .unwrap_or_else(|| PathBuf::from(format!("AutoVmafTarget_result_{}.csv", stamp())));
        write_csv(&out, &rows)?;

        println!("\n===== 结果 =====");
        println!("CSV: {}", out.display());
        for r in &rows {
            let mut extra = String::new();
            if let Some(x) = r.xpsnr {
                extra.push_str(&format!(", XPSNR {x:.2}"));
            }
            if let Some(p) = r.psnr {
                extra.push_str(&format!(", PSNR {p:.2}"));
            }
            if let Some(s) = r.ssim {
                extra.push_str(&format!(", SSIM {s:.4}"));
            }
            println!(
                "  {:>12}: 目标 {} kbps / 实际 {} kbps (VMAF {:.3}{extra}, {})",
                r.label,
                r.kbps,
                r.actual_kbps,
                r.vmaf,
                if r.pass { "达标" } else { "未达标" }
            );
        }
        match global_recommendation(&rows) {
            Some(best) => println!("全局建议码率（取达标片段的最大值）: {best} kbps"),
            None => println!("所有样本均未达标；请提高 --bitrate-max 或降低 --threshold"),
        }
        if let Some(warn) = autovmaftarget::recommendation_caveat(&rows) {
            println!("{warn}");
        }

        if args.full {
            let kbps = match global_recommendation(&rows) {
                Some(b) => b,
                None => {
                    let plan = autovmaftarget::bitrate_plan(&cfg, &meta)?;
                    println!(
                        "\n没有达标片段，整片压缩改用搜索上限 {} kbps（结果必然未达标）",
                        plan.cap
                    );
                    plan.cap
                }
            };
            let out = args.full_out.clone().unwrap_or_else(|| {
                autovmaftarget::default_full_output(&cfg.input, &cfg.codec, kbps)
            });
            println!("\n===== 整片压缩 =====");
            let report = if let Some(a_kbps) = args.full_audio_kbps {
                // 画面按搜索结果重编、音轨锁到指定 opus 码率（如 75k）
                autovmaftarget::audio::process_video(
                    &cfg.ffmpeg,
                    &cfg.ffprobe,
                    &cfg,
                    kbps,
                    a_kbps,
                    autovmaftarget::audio::AudioTarget::Both,
                    &out,
                    &|s| println!("{s}"),
                    &|p| {
                        if let Some(k) = p.kbps {
                            println!("整片压缩 {:.0}% · {k} kbps", p.pct * 100.0);
                        }
                    },
                )?;
                autovmaftarget::full_measure_only(&cfg, &out, Some(kbps), args.full_skip, &|s| {
                    println!("{s}")
                })?
            } else {
                autovmaftarget::full_verify(&cfg, kbps, &out, args.full_skip, &|s| println!("{s}"))?
            };
            println!("{}", report.summary());
            println!("文件: {}", report.output.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod args_tests {
    use super::*;

    fn parse(argv: &[&str]) -> Args {
        Args::parse_from(std::iter::once("avt").chain(argv.iter().copied()))
    }

    #[test]
    fn test_defaults_match_documented_values() {
        let a = parse(&[]);
        assert_eq!(a.codec, "av1_nvenc");
        assert_eq!(a.clip, 15.0);
        assert_eq!(a.seed, 1);
        assert_eq!(a.threshold, 90.0);
        assert_eq!(a.ssim_threshold, 95.0);
        assert_eq!(a.metric, "vmaf");
        assert_eq!(a.clip_skip, 1);
        assert_eq!(a.full_skip, 10);
        assert_eq!(a.max_iter, 7);
        assert_eq!(a.tune, "hq");
        assert_eq!(a.preset, "");
        assert_eq!(a.random_clips, 0);
        // 全片测量默认：起点 0（从头）、时长 600 秒
        assert_eq!(a.full_measure_start, 0.0);
        assert_eq!(a.full_measure_sec, 600.0);
        assert!(a.temp_dir.is_none());
        assert!(!a.binary, "默认走曲线拟合，不是二分");
        assert!(!a.full);
        assert!(!a.audio);
        assert!(a.at.is_empty(), "不给 --at 时为空，由上层取默认起点");
        assert!(a.input.is_empty());
    }

    #[test]
    fn test_input_accepts_short_and_repeatable() {
        let a = parse(&["-i", "a.mp4", "--input", "b.mp4"]);
        assert_eq!(a.input.len(), 2);
        assert_eq!(a.input[1], PathBuf::from("b.mp4"));
    }

    #[test]
    fn test_at_is_repeatable() {
        let a = parse(&["--at", "00:01:00", "--at", "5:15"]);
        assert_eq!(a.at, vec!["00:01:00".to_string(), "5:15".to_string()]);
    }

    #[test]
    fn test_full_measure_options() {
        let a = parse(&[
            "--full-measure-start",
            "120.5",
            "--full-measure-sec",
            "0",
            "--full-skip",
            "5",
        ]);
        assert_eq!(a.full_measure_start, 120.5);
        assert_eq!(a.full_measure_sec, 0.0, "0 = 测到片尾");
        assert_eq!(a.full_skip, 5);
    }

    #[test]
    fn test_path_options() {
        let a = parse(&[
            "--input-dir",
            "D:/clips",
            "--temp-dir",
            "D:/VideoTemp",
            "--out",
            "result.csv",
            "--full-out",
            "D:/out.mkv",
            "--ffmpeg-extra",
            "-x264-params keyint=30:min-keyint=30",
        ]);
        assert_eq!(a.input_dir, Some(PathBuf::from("D:/clips")));
        assert_eq!(a.temp_dir, Some(PathBuf::from("D:/VideoTemp")));
        assert_eq!(a.out, Some(PathBuf::from("result.csv")));
        assert_eq!(a.full_out, Some(PathBuf::from("D:/out.mkv")));
        // 以 '-' 开头的值也要能原样收下（clap 默认会当成未知选项）
        assert_eq!(a.ffmpeg_extra, "-x264-params keyint=30:min-keyint=30");
    }

    #[test]
    fn test_binary_flag_switches_search_mode() {
        assert!(parse(&["--binary"]).binary);
    }

    #[test]
    fn test_rejects_unknown_metric() {
        let err = Args::try_parse_from(["avt", "--metric", "psnr"]);
        assert!(err.is_err(), "--metric 只接受 vmaf / ssim / both");
    }

    #[test]
    fn test_audio_mode_options() {
        let a = parse(&[
            "--audio",
            "--audio-target",
            "both",
            "--audio-kbps",
            "96",
            "--full-audio-kbps",
            "75",
        ]);
        assert!(a.audio);
        assert_eq!(a.audio_target, "both");
        assert_eq!(a.audio_kbps, Some(96));
        assert_eq!(a.full_audio_kbps, Some(75));
    }
}
