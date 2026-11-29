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
    /// 输入视频路径
    #[arg(short, long)]
    input: Option<PathBuf>,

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

    /// 目标质量阈值（判定指标为 VMAF 时是 VMAF 分；SSIM 时按 SSIM×100 计）
    #[arg(long, default_value_t = 90.0)]
    threshold: f64,

    /// 二分判定指标：vmaf / ssim / both（both = 两个都达标，按较低者比）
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

    /// 码率搜索下限 kbps
    #[arg(long)]
    bitrate_min: Option<u32>,

    /// 码率搜索上限 kbps（不给则取原片码率的 75%）
    #[arg(long)]
    bitrate_max: Option<u32>,

    /// 二分最大次数
    #[arg(long, default_value_t = 7)]
    max_iter: usize,

    /// 并行度（仅 CPU 软件编码器生效；0 = 自动，硬件编码固定串行）
    #[arg(long, default_value_t = 0)]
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

    /// 整片测量时每 N 帧取 1 帧
    #[arg(long, default_value_t = 10)]
    full_skip: u32,

    /// 只打印采样计划，不执行
    #[arg(long)]
    dry_run: bool,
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

    if let Some(name) = &args.doc {
        print_docs(name)?;
        return Ok(());
    }

    let input = match &args.input {
        Some(p) => p.clone(),
        None => bail!("需要 -i/--input 指定视频；只想看编码器说明可用 --doc"),
    };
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
        bail!("该 ffmpeg 不带 ssim 滤镜，无法按 SSIM 判定；改用 --metric vmaf 或换带 ssim 的构建");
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
        "编码器 : {} | preset {} | 模型 {} | 判定 {} ≥ {}（片段每 {} 帧取 1） | {}",
        args.codec,
        if args.preset.trim().is_empty() {
            format!("{}（默认）", default_preset(&args.codec))
        } else {
            args.preset.clone()
        },
        args.model,
        target.label(),
        args.threshold,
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
        random: (args.random_clips > 0)
            .then(|| autovmaftarget::RandomClips::new(args.random_clips, args.seed)),
        cancel: None,
    };

    if args.dry_run {
        cfg.validate()?;
        let meta = autovmaftarget::probe_video(&cfg.ffprobe, &cfg.input)?;
        println!("视频   : {}", video_line(&meta, args.bitrate_max));

        let clip = autovmaftarget::effective_clip(&meta, cfg.clip);
        if (clip - cfg.clip).abs() > 1e-9 {
            println!(
                "片段   : {:.1}s → {:.1}s（视频仅 {:.1}s，自动缩短）",
                cfg.clip, clip, meta.duration
            );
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
            "上限 {} / 下限 {} kbps | 判定 {} ≥ {}（片段每 {} 帧取 1） | 模型 {}",
            rates.cap,
            rates.floor,
            cfg.target.label(),
            cfg.threshold,
            cfg.clip_skip,
            cfg.model
        );
        println!("\n--dry-run：以上只是计划，未执行任何编码。");
        return Ok(());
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
        let out = args
            .full_out
            .clone()
            .unwrap_or_else(|| autovmaftarget::default_full_output(&cfg.input, &cfg.codec, kbps));
        println!("\n===== 整片压缩 =====");
        let report =
            autovmaftarget::full_verify(&cfg, kbps, &out, args.full_skip, &|s| println!("{s}"))?;
        println!("{}", report.summary());
        println!("文件: {}", report.output.display());
    }
    Ok(())
}
