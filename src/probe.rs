//! ffmpeg 能力探测、片段编码与质量指标解析。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Result, anyhow};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::config::{EncoderInfo, EncoderKind, MetricSet, ModelInfo, SearchConfig};
use crate::control::stop_requested;
use crate::encoder::{
    MODEL_CANDIDATES, encoder_label, is_hw_encoder, is_software_encoder, rate_control_args,
    tuning_args,
};
use crate::ffmpeg::{run_cmd, run_timeout};

#[derive(Deserialize)]
pub(crate) struct VmafLog {
    pub(crate) pooled_metrics: HashMap<String, MetricScore>,
    #[serde(default)]
    pub(crate) frames: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
pub(crate) struct MetricScore {
    pub(crate) mean: f64,
}

pub fn detect_encoders(ffmpeg: &Path) -> Vec<EncoderInfo> {
    let out = match crate::new_cmd(ffmpeg)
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
            if let Some(k) = kind
                && !names.iter().any(|(n, _)| n == name)
            {
                names.push((name.to_string(), k));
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
                        let mut cmd = crate::new_cmd(ffmpeg);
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
                .map(|h| {
                    h.join().unwrap_or_else(|_| EncoderInfo {
                        name: String::new(),
                        label: "探测线程异常".into(),
                        kind: EncoderKind::Software,
                        usable: false,
                        note: "panic".into(),
                    })
                })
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
            .then_with(|| (a.kind == EncoderKind::Software).cmp(&(b.kind == EncoderKind::Software)))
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
                        let mut cmd = crate::new_cmd(ffmpeg);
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
    let mut cmd = crate::new_cmd(&cfg.ffmpeg);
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
    let no_tuning: Vec<String> = Vec::new();
    let rc_full = rate_control_args(&cfg.codec, kbps);
    let rc_bare = vec!["-b:v".to_string(), format!("{kbps}k")];

    let build = |tuning: &[String], rc: &[String]| {
        let mut cmd = crate::new_cmd(&cfg.ffmpeg);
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
        cmd.args(tuning);
        cmd.args(rc);
        // 用户自定义参数放在 rc 之后：可覆盖 tuning/rc 的默认值，
        // 但 -pix_fmt/-fps_mode/-y/out 仍由程序控制，避免破坏输出路径
        cmd.args(&cfg.ffmpeg_extra);
        cmd.arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-fps_mode")
            .arg("passthrough")
            .arg("-y")
            .arg(out);
        cmd
    };

    // 逐级降级：完整参数 → 去掉 preset → 去掉码率上下限 → 两者都去。
    // 不同封装器 / 不同构建对 preset 和 -maxrate 的接受度不一样，硬碰会直接让整轮搜索失败。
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
        let mut cmd = build(t, rc);
        match run_cmd(&mut cmd) {
            Ok(_) => return Ok(()),
            Err(e) => {
                // 强停 kill 掉 ffmpeg 后会走到这里；停止中不能再降级重试，
                // 否则又 spawn 下一个 ffmpeg，用户要反复点「立即终止」
                if stop_requested() {
                    return Err(e);
                }
                last_err = Some(e)
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("编码 {kbps} kbps 失败：没有可用的参数组合")))
}

/// 构建是否带 xpsnr 滤镜（FFmpeg 7.0 起才有）。
pub fn has_filter(ffmpeg: &Path, name: &str) -> bool {
    crate::new_cmd(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(name))
        })
        .unwrap_or(false)
}

pub fn has_xpsnr(ffmpeg: &Path) -> bool {
    has_filter(ffmpeg, "xpsnr")
}

/// libvmaf 是否带某个特征提取器（psnr / float_ssim / float_ms_ssim…）。
/// 用 64x64 两帧跑一次，构建缺该特征会直接失败。
pub fn has_vmaf_feature(ffmpeg: &Path, feature: &str) -> bool {
    crate::new_cmd(ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=1:duration=1",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=1:duration=1",
            "-lavfi",
            &format!("libvmaf=feature=name={feature}"),
            "-f",
            "null",
            "-",
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 探测当前 ffmpeg 支持哪些附加指标。
pub fn detect_metrics(ffmpeg: &Path) -> MetricSet {
    MetricSet {
        xpsnr: has_xpsnr(ffmpeg),
        psnr: has_vmaf_feature(ffmpeg, "psnr"),
        ssim: has_filter(ffmpeg, "ssim"),
    }
}

/// 解析 xpsnr 的 stats_file，返回按 (4Y+U+V)/6 加权的平均值。
pub(crate) fn parse_xpsnr(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    let (mut sy, mut su, mut sv, mut n) = (0.0f64, 0.0f64, 0.0f64, 0u32);
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let (mut y, mut u, mut v) = (None, None, None);
        for w in toks.windows(2) {
            match w[0] {
                "y:" => y = w[1].parse::<f64>().ok(),
                "u:" => u = w[1].parse::<f64>().ok(),
                "v:" => v = w[1].parse::<f64>().ok(),
                _ => {}
            }
        }
        if let (Some(y), Some(u), Some(v)) = (y, u, v) {
            sy += y;
            su += u;
            sv += v;
            n += 1;
        }
    }
    if n == 0 {
        return None;
    }
    let n = n as f64;
    Some((4.0 * (sy / n) + su / n + sv / n) / 6.0)
}

/// 解析 ssim 的 stats_file，返回逐帧 `All:` 的算术平均。
/// 用 ffmpeg 自带 ssim 而不是 libvmaf 的 float_ssim：两者实现不同，
/// 同一对素材能差 0.03–0.04，和 ffmpeg 命令行对齐更有可比性。
pub(crate) fn parse_ssim(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    let (mut sum, mut n) = (0.0f64, 0u32);
    for line in text.lines() {
        if let Some(idx) = line.find("All:") {
            let digits: String = line[idx + 4..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(v) = digits.parse::<f64>() {
                sum += v;
                n += 1;
            }
        }
    }
    if n == 0 {
        return None;
    }
    Some(sum / n as f64)
}

/// 把 Y/Cb/Cr 三个 PSNR 按 4:1:1 的 MSE 权重合回一个平均值（8bit，峰值 255）。
pub(crate) fn combine_psnr(y: Option<f64>, u: Option<f64>, v: Option<f64>) -> Option<f64> {
    let peak = 255.0f64;
    let mse = |p: f64| peak * peak / 10f64.powf(p / 10.0);
    match (y, u, v) {
        (Some(y), Some(u), Some(v)) => {
            let m = (4.0 * mse(y) + mse(u) + mse(v)) / 6.0;
            Some(10.0 * (peak * peak / m).log10())
        }
        // 只有亮度时退回 PSNR-Y
        (Some(y), _, _) => Some(y),
        _ => None,
    }
}
