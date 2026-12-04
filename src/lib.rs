//! AutoVmafTarget 库入口。
//!
//! 这里只做模块声明与对外 API 重导出；实现按依赖分层放在各模块文件里：
//! sys / util / encoder / curve / config / control / ffmpeg / probe / plan / full / search。

mod config;
mod control;
mod curve;
mod encoder;
mod ffmpeg;
mod full;
mod plan;
mod probe;
mod sys;
mod util;

#[cfg(target_os = "android")]
pub mod android_media;
pub mod audio;
pub mod docs;
pub mod gui_app;

pub use config::*;
pub use control::*;
pub use curve::*;
pub use encoder::*;
pub use ffmpeg::*;
pub use full::*;
pub use plan::*;
pub use probe::*;
pub use sys::*;
pub use util::*;

pub(crate) use full::{clamp_measure_sec, clip_actual_kbps};

use anyhow::{Context, Result, anyhow, bail};

use serde::Deserialize;

use std::collections::HashMap;

use std::fs;

use std::io::{BufRead, BufReader, Read};

use std::path::{Path, PathBuf};

use std::process::{Command, Output, Stdio};

use std::sync::{Arc, Mutex};

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use std::time::{Duration, Instant};

pub use docs::{DOC_NAMES, EncoderDoc, encoder_doc};

#[cfg(test)]
mod cap_input_tests {
    use super::parse_cap_input;

    #[test]
    fn parses_absolute_kbps() {
        assert_eq!(parse_cap_input("8000", Some(10000)), Some(8000));
        assert_eq!(parse_cap_input(" 3000 ", None), Some(3000));
    }

    #[test]
    fn parses_percent_and_ratio() {
        // 50% = 原片 10000 的 50%
        assert_eq!(parse_cap_input("50%", Some(10000)), Some(5000));
        assert_eq!(parse_cap_input("0.5", Some(10000)), Some(5000));
        assert_eq!(parse_cap_input("75%", Some(8000)), Some(6000));
    }

    #[test]
    fn percent_without_source_falls_back() {
        assert_eq!(parse_cap_input("50%", None), None);
        assert_eq!(parse_cap_input("0.5", None), None);
    }

    #[test]
    fn auto_and_invalid() {
        assert_eq!(parse_cap_input("0", Some(10000)), None);
        assert_eq!(parse_cap_input("auto", None), None);
        assert_eq!(parse_cap_input("自动", None), None);
        assert_eq!(parse_cap_input("", None), None);
        assert_eq!(parse_cap_input("abc", Some(10000)), None);
        assert_eq!(parse_cap_input("-5", Some(10000)), None);
    }
}

fn evaluate(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    cache: &mut HashMap<u32, Score>,
    trials: &mut Vec<Trial>,
    kbps: u32,
    log: &dyn Fn(&str),
) -> Result<Score> {
    if let Some(&v) = cache.get(&kbps) {
        return Ok(v);
    }
    let enc = work.join(format!("enc_{tag}_{kbps}.mkv"));
    encode_clip(cfg, ref_clip, kbps, &enc)?;
    let mut score = measure_quality(
        &cfg.ffmpeg,
        ref_clip,
        &enc,
        meta.fps,
        work,
        &format!("{tag}_{kbps}"),
        &cfg.model,
        cfg.metrics,
        cfg.clip_skip,
    )?;
    let probe = resolve_ffprobe(&cfg.ffmpeg);
    score.actual_kbps = clip_actual_kbps(&enc, cfg.clip, probe.as_deref());
    cache.insert(kbps, score);
    trials.push(score.to_trial(kbps));
    log(&format!("{kbps:>6} kbps -> {}", score.summary()));
    let _ = fs::remove_file(&enc);
    Ok(score)
}

#[allow(clippy::too_many_arguments)]
fn eval_points(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    cache: &HashMap<u32, Score>,
    points: &[u32],
    parallel: usize,
    log: &dyn Fn(&str),
) -> Result<Vec<(u32, Score)>> {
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
        let results: Vec<Result<(u32, Score)>> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|&kbps| {
                    s.spawn(move || -> Result<(u32, Score)> {
                        let enc = work.join(format!("enc_{tag}_{kbps}.mkv"));
                        encode_clip(cfg, ref_clip, kbps, &enc)?;
                        let mut score = measure_quality(
                            &cfg.ffmpeg,
                            ref_clip,
                            &enc,
                            meta.fps,
                            work,
                            &format!("{tag}_{kbps}"),
                            &cfg.model,
                            cfg.metrics,
                            cfg.clip_skip,
                        )?;
                        let probe = resolve_ffprobe(&cfg.ffmpeg);
                        score.actual_kbps = clip_actual_kbps(&enc, cfg.clip, probe.as_deref());
                        let _ = fs::remove_file(&enc);
                        Ok((kbps, score))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow!("编码线程异常退出")))
                })
                .collect()
        });
        for r in results {
            let (k, s) = r?;
            log(&format!("{k:>6} kbps -> {}", s.summary()));
            out.push((k, s));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn search_one(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    hint: Option<u32>,
    log: &dyn Fn(&str),
) -> Result<(u32, Score, Vec<Trial>)> {
    let rate_plan = bitrate_plan(cfg, meta)?;
    let floor = rate_plan.floor;
    let rates = rate_plan.rates;

    let mut cache: HashMap<u32, Score> = HashMap::new();
    let mut trials: Vec<Trial> = Vec::new();
    let parallel = effective_parallel(cfg);

    // hint 是上一段的达标码率，只决定「从哪里开始探」，不限制搜索范围：
    // 达标就往下找第一个不达标点当 lo，不达标就往上找第一个达标点当 hi。
    // 这样片段难度差很多时也不会被困在错误区间，但通常省掉整段低位粗扫。
    let mut hi: Option<u32> = None;
    let mut lo: Option<u32> = None;
    if let Some(h) = hint
        .map(snap_kbps)
        .filter(|&x| x >= floor && x <= *rates.last().unwrap())
    {
        log(&format!("   沿用上一段结果 {h} kbps 作为起点"));
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            h,
            log,
        )?;
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            hi = Some(h);
            let below: Vec<u32> = rates.iter().copied().filter(|&r| r < h).collect();
            for r in below.iter().rev() {
                let sr = evaluate(
                    cfg,
                    meta,
                    ref_clip,
                    tag,
                    work,
                    &mut cache,
                    &mut trials,
                    *r,
                    log,
                )?;
                if cfg.target.passes_with(&sr, cfg.threshold, cfg.ssim_threshold) {
                    hi = Some(*r);
                } else {
                    lo = Some(*r);
                    break;
                }
            }
        } else {
            lo = Some(h);
            for r in rates.iter().copied().filter(|&r| r > h) {
                let sr = evaluate(
                    cfg,
                    meta,
                    ref_clip,
                    tag,
                    work,
                    &mut cache,
                    &mut trials,
                    r,
                    log,
                )?;
                if cfg.target.passes_with(&sr, cfg.threshold, cfg.ssim_threshold) {
                    hi = Some(r);
                    break;
                }
                lo = Some(r);
            }
        }
    } else {
        // 没有可用 hint：保持原来的并行粗扫
        for chunk in rates.chunks(parallel) {
            let res = eval_points(cfg, meta, ref_clip, tag, work, &cache, chunk, parallel, log)?;
            for (k, s) in res {
                cache.insert(k, s);
                trials.push(s.to_trial(k));
                if hi.is_none() && cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
                    hi = Some(k);
                }
            }
            if hi.is_some() {
                break;
            }
        }
    }

    let mut hi = match hi {
        Some(x) => x,
        None => {
            let last = *rates.last().unwrap();
            return Ok((last, cache[&last], trials));
        }
    };
    // lo 还没落在实测的不达标点上（例如低位全达标），从最低档的 1/4 继续往下探
    let mut lo = lo.unwrap_or_else(|| {
        snap_kbps((rates[0] / 4).max(MIN_BITRATE_STEP_KBPS).max(floor))
    });
    while lo >= MIN_BITRATE_STEP_KBPS && lo < hi {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            lo,
            log,
        )?;
        if !cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            break;
        }
        hi = lo;
        let next = snap_kbps((lo / 2).max(MIN_BITRATE_STEP_KBPS).max(floor));
        if next >= lo {
            break;
        }
        lo = next;
    }

    // 曲线拟合快速定位：实测三段素材证明 VMAF = vmax - k/rate^p 的
    // R² > 0.999。粗扫已产生分散的实测点，直接拟合解析求出目标码率，
    // 通常一次探测就能把区间收窄到很接近答案，省掉多次二分。
    // 仅在「纯 VMAF 判定」时启用；SSIM/Both 判定仍需原二分（拟合模型是 VMAF 的）。
    // 曲线拟合实验特性，默认关闭。
    // 实测 A/B（1920x1080 30fps，阈值 90/92.5/95）：拟合法探测点 12/13/16，
    // 纯二分 12/12/14 —— 因为现有并行粗扫 + hint 已很高效，拟合点基本落在
    // 二分本来就要探的位置，多出的探测是净开销。设 AVT_CURVE_FIT=1 可启用。
    // 保留此路径是为了极端场景（粗扫点极分散、无 hint）下备用与继续研究。
    if cfg.target == TargetMetric::Vmaf && std::env::var("AVT_CURVE_FIT").is_ok() {
        let mut pts: Vec<(f64, f64)> = cache
            .iter()
            .filter(|(_, s)| s.actual_kbps > 0 && s.vmaf.is_finite())
            .map(|(_, s)| (s.actual_kbps as f64, s.vmaf))
            .collect();
        pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        // 去掉重复码率点，保证模型看到的是分散样本
        pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1.0);
        if let Some(curve) = fit_rate_curve(&pts) {
            if let Some(pred) = curve.rate_for(cfg.threshold) {
                let guess = snap_kbps(pred.round() as u32);
                if guess > lo && guess < hi && !cache.contains_key(&guess) {
                    log(&format!(
                        "   率失真拟合预测 {} kbps 可达 VMAF {:.1}（Vmax={:.1}, p={:.2}）",
                        guess, cfg.threshold, curve.vmax, curve.p
                    ));
                    let s = evaluate(
                        cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, guess, log,
                    )?;
                    if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
                        hi = guess;
                    } else {
                        lo = guess;
                    }
                }
            }
        }
    }

    for _ in 0..cfg.max_iter {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        // 按当前码率量级的网格收敛：高码率下 25 kbps 的细分没有意义。
        let step = bitrate_step_kbps(hi);
        if hi <= lo || hi - lo <= step {
            break;
        }
        let mut mid = snap_kbps((lo + hi) / 2);
        if mid <= lo || mid >= hi || cache.contains_key(&mid) {
            // 撞到已测点（或边界）：跳到下一个网格点
            mid = snap_kbps(mid + bitrate_step_kbps(mid));
            if mid >= hi || cache.contains_key(&mid) {
                break;
            }
        }
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            mid,
            log,
        )?;
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            hi = mid;
        } else {
            lo = mid;
        }
    }

    // VMAF 对码率并非严格单调：收敛后对达标点下方、不达标点上方各复验。
    // 这里只用局部变量 best 做上界，不再回写 hi/lo 之外的区间状态：
    // 复验结束后 hi 不再被读，best 就是最终答案；lo 只在下降复验失败时收窄，
    // 供后面的向上探针使用。所以「复验不更新 hi」不构成逻辑缺陷。
    let mut best = hi;
    for _ in 0..2 {
        let probe = best.saturating_sub(probe_offset(best)).max(floor);
        if probe <= lo || probe >= best {
            break;
        }
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            probe,
            log,
        )?;
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            best = probe;
        } else {
            lo = probe;
            break;
        }
    }
    let probe_up = lo.saturating_add(probe_offset(lo)).min(best);
    if probe_up > lo && probe_up < best {
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            probe_up,
            log,
        )?;
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            best = probe_up;
        }
    }

    Ok((best, cache[&best], trials))
}

/// 探测点选点规则（AVT_PROBE_RULE，默认 default）：
/// - default : 低 / 中 / 高（索引均匀）
/// - pct     : 目标码率上限的 10% / 30% / 75%
fn probe_rule_name() -> String {
    std::env::var("AVT_PROBE_RULE").unwrap_or_else(|_| "default".into())
}

/// 从码率阶梯里挑分散的探测点（默认低 / 中 / 高），用于拟合率失真曲线。
/// 实测：3~4 个分散点预测 92.5 码率误差 0.1%~4.9%；集中低码率点误差达 17%~41%。
fn spread_probes(rates: &[u32], count: usize) -> Vec<u32> {
    spread_probes_with_rule(rates, count, &probe_rule_name())
}

fn spread_probes_with_rule(rates: &[u32], count: usize, rule: &str) -> Vec<u32> {
    if rates.len() <= count {
        return rates.to_vec();
    }
    let last = rates.len() - 1;
    if count == 3 && rates.len() >= 3 {
        let cap = rates[last];
        let picked: Vec<u32> = match rule {
            // 上限的 10% / 30% / 75%：不依赖固定阶梯档位，按目标量级等比取点
            "pct" => [0.10_f64, 0.30, 0.75]
                .iter()
                .map(|f| snap_kbps((cap as f64 * f).round() as u32).min(cap))
                .collect(),
            _ => Vec::new(),
        };
        if !picked.is_empty() {
            let mut out: Vec<u32> = Vec::new();
            for r in picked {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            return out;
        }
    }
    let mut out = Vec::new();
    for i in 0..count {
        let idx = (i * last) / (count - 1).max(1);
        let r = rates[idx];
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// 从 cache 里收集 (实际码率, VMAF) 样本，按码率排序去重。
fn curve_samples(cache: &HashMap<u32, Score>) -> Vec<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = cache
        .values()
        .filter(|s| s.actual_kbps > 0 && s.vmaf.is_finite())
        .map(|s| (s.actual_kbps as f64, s.vmaf))
        .collect();
    pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    pts.dedup_by(|a, b| (a.0 - b.0).abs() < 1.0);
    pts
}

/// 基于率失真曲线拟合的搜索：分散探 3 点 → 拟合 VMAF = Vmax - k/rate^p
/// → 解析求目标码率 → 少量验证/复验。替代"粗扫 + 多次二分"。
#[allow(clippy::too_many_arguments)]
fn search_one_curve(
    cfg: &SearchConfig,
    meta: &Meta,
    ref_clip: &Path,
    tag: u32,
    work: &Path,
    log: &dyn Fn(&str),
) -> Result<(u32, Score, Vec<Trial>)> {
    let rate_plan = bitrate_plan(cfg, meta)?;
    let floor = rate_plan.floor;
    let rates = rate_plan.rates;
    let cap = *rates.last().unwrap();
    let parallel = effective_parallel(cfg);
    let mut cache: HashMap<u32, Score> = HashMap::new();
    let mut trials: Vec<Trial> = Vec::new();

    // 只在纯 VMAF 判定时可用：拟合模型的输出是 VMAF
    if cfg.target != TargetMetric::Vmaf || rates.len() < 3 {
        return search_one(cfg, meta, ref_clip, tag, work, None, log);
    }
    // 记录已测的达标点，回退时作为 hint 传给二分，避免从头重探
    let mut last_passing: Option<u32> = None;

    // ① 分散探 3 点（并行）
    // AVT_PROBE_N 控制首轮并行探测点数（默认 3，可设 4 加密低段）。
    let probe_n = std::env::var("AVT_PROBE_N")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(3, rates.len());
    let probes = spread_probes(&rates, probe_n);
    log(&format!(
        "   曲线法[选点={}]：先并行探测 {} kbps",
        probe_rule_name(),
        probes.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(" / ")
    ));
    let res = eval_points(cfg, meta, ref_clip, tag, work, &cache, &probes, parallel, log)?;
    for (k, s) in res {
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            last_passing = Some(last_passing.map_or(k, |p| p.min(k)));
        }
        cache.insert(k, s);
        trials.push(s.to_trial(k));
    }

    // ② 拟合 + 解析求目标码率；最多 3 轮（每轮验证一个点，偏差大就重新拟合）
    let mut best: Option<u32> = None;
    for round in 0..3 {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        let pts = curve_samples(&cache);
        let curve = match fit_rate_curve(&pts) {
            Some(c) => c,
            None => break,
        };
        let pred = match curve.rate_for(cfg.threshold) {
            Some(r) if r.is_finite() => r,
            _ => {
                // 目标 VMAF 超过饱和上限 Vmax：不可达，直接给最高码率
                log(&format!(
                    "   曲线法：目标 {:.1} 超过饱和上限 Vmax={:.1}，不可达",
                    cfg.threshold, curve.vmax
                ));
                best = Some(cap);
                break;
            }
        };
        let guess = snap_kbps(pred.round() as u32).clamp(floor, cap);
        if cache.contains_key(&guess) {
            best = Some(guess);
            break;
        }
        log(&format!(
            "   曲线法第{}轮：拟合预测 {} kbps（Vmax={:.1}, p={:.2}）",
            round + 1, guess, curve.vmax, curve.p
        ));
        let s = evaluate(cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, guess, log)?;
        if s.vmaf >= cfg.threshold {
            last_passing = Some(guess);
        }
        let err = (s.vmaf - cfg.threshold).abs();
        best = Some(guess);
        if err <= 0.4 {
            break;
        }
        // 偏差大：这个点成为新的拟合样本，下一轮重拟合
    }

    let mut best = match best {
        Some(b) => b,
        None => return search_one(cfg, meta, ref_clip, tag, work, None, log),
    };

    // ③ 预测点未达标时的定位策略：
    //    误差很小（≤0.15）→ 逐格向上微调（差一格就达标，二分反而慢）；
    //    误差较大 → 跳过，直接走下面的区间二分。
    //    实测：率失真平台区（如 850~975 VMAF 几乎不变）里逐格微调会把每格都探一遍，
    //    比二分更慢；而二分能跨过平台区直达达标点。
    if !cfg.target.passes_with(&cache[&best], cfg.threshold, cfg.ssim_threshold) {
        let gap = cfg.threshold - cache[&best].vmaf;
        if gap > 0.0 && gap <= 0.15 {
            // probe 必须独立递增，不能从不变的 best 重算——否则永远探同一格。
            let mut probe = best;
            for _ in 0..4 {
                let step = bitrate_step_kbps(probe);
                let next = probe.saturating_add(step).min(cap);
                if next <= probe {
                    break;
                }
                probe = next;
                if cache.contains_key(&probe) {
                    continue;
                }
                let s = evaluate(cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, probe, log)?;
                if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
                    best = probe;
                    break;
                }
            }
        }
    }

    // ④ 复验：从当前达标点向下按网格步长探，找最小达标点。
    // 用 bitrate_step_kbps 而非 3%：3% 在 2750 时跨过 2700，会漏掉真正的临界点。
    loop {
        let step = bitrate_step_kbps(best);
        let probe = best.saturating_sub(step).max(floor);
        if probe >= best || probe < floor || cache.contains_key(&probe) {
            break;
        }
        let s = evaluate(cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, probe, log)?;
        if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
            best = probe;
            last_passing = Some(probe);
        } else {
            break;
        }
    }
    if !cfg.target.passes_with(&cache[&best], cfg.threshold, cfg.ssim_threshold) {
        // 插值+微调+复验都没找到达标点：用 cache 里已有的达标/不达标点做区间二分兜底。
        log("   曲线法未找到达标点，改用已测区间二分");
        let mut hi = cache
            .iter()
            .filter(|(k, s)| **k > best && cfg.target.passes_with(s, cfg.threshold, cfg.ssim_threshold))
            .map(|(k, _)| *k)
            .min()
            .unwrap_or_else(|| last_passing.filter(|&p| p > best).unwrap_or(cap));
        let mut lo = best;
        for _ in 0..cfg.max_iter {
            let step = bitrate_step_kbps(hi);
            if hi <= lo || hi - lo <= step {
                break;
            }
            let mut mid = snap_kbps((lo + hi) / 2);
            if mid <= lo || mid >= hi || cache.contains_key(&mid) {
                mid = snap_kbps(mid + step);
                if mid >= hi || cache.contains_key(&mid) {
                    break;
                }
            }
            let s = evaluate(cfg, meta, ref_clip, tag, work, &mut cache, &mut trials, mid, log)?;
            if cfg.target.passes_with(&s, cfg.threshold, cfg.ssim_threshold) {
                last_passing = Some(mid);
                hi = mid;
            } else {
                lo = mid;
            }
        }
        best = last_passing.unwrap_or(hi);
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
    cfg.validate()?;
    let meta = probe_video(&cfg.ffprobe, &cfg.input)?;
    log(&bitrate_source_note(&meta, cfg.bitrate_max));

    let mut cfg = cfg.clone();
    // 判定指标含 SSIM 时必须真的算 SSIM，否则判定会永远拿到 None
    if cfg.target.needs_ssim() && !cfg.metrics.ssim {
        log("判定指标含 SSIM，已自动启用 SSIM 计算");
        cfg.metrics.ssim = true;
    }
    // 实测：≤5s 片段上 NVENC 的 VBR 不收敛（目标 900k 只出 596k，QP 反而更高，
    // VMAF 倒挂）；10s 起 QP 单调，30s 码率才贴合目标。这里只提示不拦截。
    if cfg.clip < 8.0 && is_hw_encoder(&cfg.codec) {
        log(&format!(
            "注意：片段仅 {:.1}s，硬件编码器在短片段上 VBR 可能不收敛（目标码率更高、实际输出反而更低），\
             建议片段 ≥10s 或增加段数",
            cfg.clip
        ));
    }
    let new_clip = effective_clip(&meta, cfg.clip);
    if (new_clip - cfg.clip).abs() > 1e-9 {
        log(&format!(
            "片段长度超过片长，由 {:.1}s 改为全片 {:.1}s",
            cfg.clip, new_clip
        ));
        cfg.clip = new_clip;
    }
    if let Some(rc) = cfg.random {
        if rc.count as f64 * cfg.clip > meta.duration {
            log(&format!(
                "随机 {} 段 × {:.1}s 超过片长 {:.1}s，改用全片采样",
                rc.count, cfg.clip, meta.duration
            ));
            cfg.clip = meta.duration;
        }
    }

    if let Some(rc) = cfg.random {
        let seed = resolve_seed(rc.seed);
        if seed != rc.seed {
            log(&format!(
                "随机种子：{seed}（本次自动生成；想复现这组起点就传 --seed {seed}）"
            ));
        }
        cfg.random = Some(RandomClips { seed, ..rc });
        log(&format!(
            "随机采样：{} 段 × {:.1}s，seed {}（分层随机；忽略 --at/--center）",
            rc.count.max(1),
            cfg.clip,
            seed
        ));
    }
    let plan = sampling_plan(&cfg, &meta)?;
    for note in &plan.skipped {
        log(note);
    }
    if plan.times.is_empty() {
        bail!("没有可用采样片段（视频过短），请用 --at 指定更早的起点");
    }
    let rate_plan = bitrate_plan(&cfg, &meta)?;
    log(&format!(
        "判定指标: {} ≥ {}（片段抽样 每 {} 帧取 1）",
        cfg.target.label(),
        cfg.threshold,
        cfg.clip_skip
    ));
    log(&format!(
        "码率候选: {} kbps（上限 {} / 下限 {}）",
        rate_plan
            .rates
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join(" → "),
        rate_plan.cap,
        rate_plan.floor
    ));
    let times = plan.times;

    let total = times.len();
    let work = new_temp_dir()?;
    let mut rows = Vec::new();
    // 上一段的达标码率作为下一段的搜索起点；各段只差一个起点，不共享判定结果
    let mut hint: Option<u32> = None;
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

        // 默认走曲线拟合；GUI 单选按钮切到二分，或 CLI 设 AVT_SEARCH_BINARY=1 可回到原二分。
        // AVT_SEARCH_CURVE=1 保留兼容（强制曲线）。
        let binary = std::env::var("AVT_SEARCH_BINARY").is_ok();
        let one = if !binary && (cfg.use_curve || std::env::var("AVT_SEARCH_CURVE").is_ok()) {
            search_one_curve(&cfg, &meta, &ref_clip, i as u32, work.path(), &log)
        } else {
            search_one(&cfg, &meta, &ref_clip, i as u32, work.path(), hint, &log)
        };
        match one {
            Ok((kbps, score, trials)) => {
                hint = Some(kbps);
                let pass = cfg.target.passes_with(&score, cfg.threshold, cfg.ssim_threshold);
                log(&format!(
                    "  => {} {} kbps, {}",
                    if pass { "达标" } else { "未达标" },
                    kbps,
                    score.summary()
                ));
                rows.push(Row {
                    clip: i + 1,
                    label: label.clone(),
                    start: *start,
                    end: *start + cfg.clip,
                    kbps,
                    actual_kbps: score.actual_kbps,
                    model: cfg.model.clone(),
                    vmaf: score.vmaf,
                    xpsnr: score.xpsnr,
                    psnr: score.psnr,
                    ssim: score.ssim,
                    pass,
                    trials,
                    seed: cfg.random.map(|r| r.seed).unwrap_or(0),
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

/// 有片段未达标时，全局建议码率只覆盖了达标片段，必须显式提示，否则会被当成「全片可用」。
pub fn recommendation_caveat(rows: &[Row]) -> Option<String> {
    let failed: Vec<&Row> = rows.iter().filter(|r| !r.pass).collect();
    if failed.is_empty() {
        return None;
    }
    let names = failed
        .iter()
        .map(|r| r.label.as_str())
        .collect::<Vec<_>>()
        .join("、");
    Some(format!(
        "注意：{} 段未达标（{}）。全局建议只覆盖达标片段，不代表全片都能达到目标质量分。",
        failed.len(),
        names
    ))
}

#[cfg(test)]
mod tests {
    use crate::*;
    use anyhow::{Context, Result, anyhow, bail};
    use serde::Deserialize;
    use std::collections::HashMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Read};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn test_clamp_measure_sec() {
        // 默认 600s：长片截到 600，短片取原长
        assert_eq!(clamp_measure_sec(3600.0, Some(600.0)), 600.0);
        assert_eq!(clamp_measure_sec(120.0, Some(600.0)), 120.0);
        // 0 和 None = 整片全测
        assert_eq!(clamp_measure_sec(3600.0, Some(0.0)), 3600.0);
        assert_eq!(clamp_measure_sec(3600.0, None), 3600.0);
        // 自定义上限
        assert_eq!(clamp_measure_sec(3600.0, Some(90.0)), 90.0);
    }

    #[test]
    fn test_new_temp_dir_under_root() {
        struct RootGuard;
        impl Drop for RootGuard {
            fn drop(&mut self) {
                set_temp_root(None);
            }
        }
        let _guard = RootGuard; // panic 时也恢复全局，不污染同进程其它测试
        let base = std::env::temp_dir().join(format!("avt_temp_root_t{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        set_temp_root(Some(base.clone()));
        let d = new_temp_dir().expect("应能在指定根目录下建临时目录");
        let p = d.path().to_path_buf();
        assert!(p.starts_with(&base), "临时目录应在暂存根目录下: {}", p.display());
        assert!(p.is_dir());
        drop(d);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_probe_executable_missing_file() {
        let p = std::env::temp_dir().join("avt_no_such_ffmpeg_9d3f.exe");
        let _ = fs::remove_file(&p);
        let e = probe_executable(&p).expect_err("不存在的路径必须报错");
        let msg = format!("{e:#}");
        assert!(msg.contains("无法启动"), "错误应说明启动失败: {msg}");
        assert!(msg.contains("avt_no_such_ffmpeg_9d3f"), "错误应带路径: {msg}");
    }

    #[test]
    fn test_probe_executable_not_runnable() {
        // 存在但不是有效可执行文件：Windows 报不是有效 Win32 应用，Unix 报无执行权限
        let dir = std::env::temp_dir().join(format!("avt_badexe_t{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(if cfg!(windows) { "fake.exe" } else { "fake" });
        fs::write(&p, b"not an executable").unwrap();
        assert!(
            probe_executable(&p).is_err(),
            "假 exe 必须被判为跑不起来，而不是当成没有 libvmaf"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_ffmpeg_explicit_missing() {
        let p = std::env::temp_dir().join("avt_missing_ffmpeg_7c1a.exe");
        let _ = fs::remove_file(&p);
        let e = find_ffmpeg(Some(&p)).expect_err("不存在的 --ffmpeg 必须报错");
        assert!(format!("{e:#}").contains("不存在"));
    }

    #[test]
    fn test_find_ffmpeg_explicit_broken_reports_reason() {
        // 关键回归：文件存在但跑不起来时，报错必须点明是「无法运行」，
        // 旧实现会一路静默跳过、最后只说「找不到 ffmpeg」。
        let dir = std::env::temp_dir().join(format!("avt_brokenff_t{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
        fs::write(&p, b"not an executable").unwrap();
        let e = find_ffmpeg(Some(&p)).expect_err("跑不起来的 ffmpeg 必须报错");
        let msg = format!("{e:#}");
        assert!(msg.contains("无法运行"), "应列出损坏候选: {msg}");
        assert!(msg.contains(&*p.display().to_string()), "应带出路径: {msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_preflight_reports_error_without_panicking() {
        let p = std::env::temp_dir().join("avt_preflight_missing_2b8e.exe");
        let _ = fs::remove_file(&p);
        let pf = preflight(Some(&p));
        assert!(!pf.ok());
        assert!(pf.ffmpeg.is_none() && pf.ffprobe.is_none());
        assert!(pf.error.as_deref().unwrap_or_default().contains("不存在"));
    }

    #[test]
    fn test_optimal_encode_params() {
        let av1 = optimal_encode_params("av1_nvenc").expect("AV1 应有最优参数");
        // tune 由界面 tune 框负责，追加参数里不应再出现 -tune
        assert!(!av1.contains("-tune"));
        assert!(av1.contains("-temporal-aq"));
        assert!(av1.contains("-tf_level"));
        let hevc = optimal_encode_params("hevc_nvenc").expect("HEVC 应有最优参数");
        assert!(!hevc.contains("-tune"));
        // HEVC 上 bf 0 与 tune uhq 冲突、spatial-aq 有害，都不应出现
        assert!(!hevc.contains("-bf"));
        assert!(!hevc.contains("spatial-aq"));
        // 其它编码器没有实测结论
        assert!(optimal_encode_params("libx264").is_none());
        assert!(optimal_encode_params("h264_nvenc").is_none());
    }

    #[test]
    fn test_spread_probes_rules() {
        let rates = [800, 1500, 3000, 6000, 12000];
        // 默认：索引均匀 → 低 / 中 / 高
        assert_eq!(
            super::spread_probes_with_rule(&rates, 3, "default"),
            vec![800, 3000, 12000]
        );
        // pct：上限的 10% / 30% / 75%（12000 → 1200 / 3600 / 9000）
        assert_eq!(
            super::spread_probes_with_rule(&rates, 3, "pct"),
            vec![1200, 3600, 9000]
        );
    }

    #[test]
    fn test_fit_rate_curve() {
        // 60fps 1080x1920 实测 12 点中的 4 个分散点（低/中/高/顶）
        let s = [(1764.7, 83.20), (4376.9, 89.36), (8622.4, 92.42), (15952.8, 94.29)];
        let c = fit_rate_curve(&s).expect("拟合应成功");
        assert!((c.vmaf_at(4376.9) - 89.36).abs() < 0.5, "拟合点残差过大");
        let r = c.rate_for(92.5).expect("92.5 应可达");
        assert!((r - 8862.0).abs() / 8862.0 < 0.10, "92.5 码率预测偏差应 < 10%");

        // 30fps 900x720
        let s2 = [(445.3, 85.35), (1311.6, 90.11), (3146.4, 91.81), (6521.1, 92.47)];
        let c2 = fit_rate_curve(&s2).expect("拟合应成功");
        let r2 = c2.rate_for(92.5).expect("92.5 应可达");
        assert!((r2 - 6572.0).abs() / 6572.0 < 0.10, "30fps 预测偏差应 < 10%");

        // 目标超过饱和上限 -> 不可达
        assert!(c2.rate_for(99.0).is_none());
        // 样本不足
        assert!(fit_rate_curve(&[(1000.0, 90.0), (2000.0, 92.0)]).is_none());
    }

    #[test]
    fn test_split_ffmpeg_args() {
        assert!(split_ffmpeg_args("").is_empty());
        assert_eq!(split_ffmpeg_args("  "), Vec::<String>::new());
        assert_eq!(split_ffmpeg_args("-b:v 1000k"), vec!["-b:v", "1000k"]);
        assert_eq!(
            split_ffmpeg_args(r#"-x264-params "keyint=30:min-keyint=30" -rc-lookahead 20"#),
            vec!["-x264-params", "keyint=30:min-keyint=30", "-rc-lookahead", "20"]
        );
        assert_eq!(
            split_ffmpeg_args("-metadata:s:v:0 'BPS=2500000'"),
            vec!["-metadata:s:v:0", "BPS=2500000"]
        );
    }

    #[test]
    fn test_parse_time() {
        assert_eq!(parse_time("00:05:15").unwrap(), 315.0);
        assert_eq!(parse_time("5:15").unwrap(), 315.0);
        assert_eq!(parse_time("1:02:03").unwrap(), 3723.0);
        assert!(parse_time("abc").is_err());
    }

    #[test]
    fn test_coarse_rates() {
        // 五档分辨率各取代表值：整条阶梯 + 档内递增 + 相邻档首值 > 上档首值
        let cases = [
            ((3840, 2160), vec![2000, 4000, 8000, 16000, 32000, 64000]),
            ((2560, 1440), vec![1500, 3000, 6000, 12000, 24000, 48000]),
            ((1920, 1080), vec![800, 1500, 3000, 6000, 12000, 24000]),
            ((1280, 720), vec![500, 1000, 2000, 4000, 8000, 16000]),
            ((640, 480), vec![300, 600, 1200, 2400, 4800, 9600]),
        ];
        let mut prev_first = u32::MAX;
        for ((w, h), want) in cases {
            let got = coarse_rates(w, h);
            assert_eq!(got, want, "{w}x{h} 阶梯不符");
            assert!(got.windows(2).all(|p| p[0] < p[1]), "{w}x{h} 阶梯非递增");
            // cases 按分辨率从高到低排：档位首值应随之递减
            assert!(got[0] < prev_first, "档位首值未随分辨率降低而递减");
            prev_first = got[0];
        }
        // 面积刚好等于档阈值时归入更高档
        assert_eq!(coarse_rates(1920, 1920)[0], 1500); // = 2560*1440
        assert_eq!(coarse_rates(1919, 1920)[0], 800); // 差一点，仍在 1080p 档
        assert_eq!(coarse_rates(1280, 720)[0], 500);
        assert_eq!(coarse_rates(1280, 719)[0], 300); // 低于 720p 阈值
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
        // 真正的硬件编码器：codec 前缀 + 后端后缀都要命中
        for name in [
            "av1_nvenc", "hevc_nvenc", "h264_qsv", "av1_amf", "h264_vaapi",
            "hevc_mf", "av1_vulkan", "h264_d3d12va",
        ] {
            assert!(is_hw_encoder(name), "{name} 应识别为硬件");
        }
        // 软件编码器、后端名不全、前缀不对的都不能算硬件
        for name in [
            "libx264", "libsvtav1", "libaom-av1", "libvpx-vp9",
            "av1_nvenc_extra", "notav1_nvenc", "nvenc", "av1_", "_nvenc", "",
        ] {
            assert!(!is_hw_encoder(name), "{name} 不应识别为硬件");
        }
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
    fn test_tuning_args_per_encoder() {
        assert_eq!(
            tuning_args("av1_nvenc", "", "hq").join(" "),
            "-preset p6 -tune hq -rc vbr"
        );
        assert_eq!(tuning_args("libaom-av1", "", "").join(" "), "-cpu-used 6");
        assert_eq!(tuning_args("av1_amf", "", "").join(" "), "-quality quality");
        assert_eq!(
            tuning_args("libx264", "slow", "hq").join(" "),
            "-preset slow"
        );
        assert_eq!(tuning_args("libsvtav1", "9", "").join(" "), "-preset 9");
        assert_eq!(
            tuning_args("libvpx-vp9", "", "").join(" "),
            "-deadline good -cpu-used 2"
        );
        assert!(tuning_args("h264_vaapi", "", "").is_empty());
    }

    fn test_cfg() -> SearchConfig {
        SearchConfig {
            input: PathBuf::from("x.mp4"),
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            at: Vec::new(),
            center: true,
            clip: 15.0,
            threshold: 95.0,
            ssim_threshold: 95.0,
            model: "vmaf_v1.0.16_3d0h".into(),
            codec: "av1_nvenc".into(),
            preset: String::new(),
            tune: "hq".into(),
            bitrate_min: None,
            bitrate_max: None,
            max_iter: 7,
            parallel: 0,
            metrics: MetricSet {
                xpsnr: true,
                psnr: true,
                ssim: true,
            },
            target: TargetMetric::Vmaf,
            clip_skip: 1,
            full_measure_start: None,
            full_measure_sec: Some(FULL_MEASURE_MAX_SECONDS),
            random: None,
            ffmpeg_extra: Vec::new(),
            use_curve: true,
            cancel: None,
        }
    }

    fn test_meta(duration: f64, br: Option<u32>) -> Meta {
        Meta {
            duration,
            width: 1920,
            height: 1080,
            fps: 60.0,
            bitrate_kbps: br,
        }
    }

    #[test]
    fn test_csv_field_escaping() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("a\nb"), "\"a\nb\"");
        // 带逗号的标签必须整列保持固定字段数（否则 CSV 列会错位）
        let mut row = Row {
            clip: 1,
            label: "a,b".into(),
            start: 0.0,
            end: 15.0,
            kbps: 1000,
            actual_kbps: 987,
            model: "m".into(),
            vmaf: 95.0,
            xpsnr: Some(42.0),
            psnr: Some(40.0),
            ssim: Some(0.98),
            pass: true,
            trials: vec![Trial {
                kbps: 1000,
                actual_kbps: 987,
                vmaf: 95.0,
                xpsnr: Some(42.0),
                psnr: Some(40.0),
                ssim: Some(0.98),
            }],
            seed: 0,
        };
        let line = row.to_csv_line();
        assert!(line.contains("\"a,b\""));
        // 实际码率也进了 CSV
        assert!(line.contains("1000/987"), "{line}");
        row.label = "ok".into();
        assert!(!row.to_csv_line().contains('"'));
    }

    #[test]
    fn test_rate_control_args_per_encoder() {
        // libsvtav1 的 VBR 不接受 -maxrate，一给就拒绝打开编码器
        assert_eq!(rate_control_args("libsvtav1", 3000).join(" "), "-b:v 3000k");
        let nv = rate_control_args("av1_nvenc", 3000).join(" ");
        assert!(nv.contains("-maxrate 4500k"));
        assert!(nv.contains("-bufsize 6000k"));
    }

    #[test]
    fn test_clip_actual_kbps() {
        // 用一个已知长度的小文件：不传 ffprobe 时回退到名义时长
        let dir = std::env::temp_dir().join(format!("avt_actual_kbps_t{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("t.bin");
        fs::write(&p, vec![0u8; 1000]).unwrap();
        // 1000 字节 / 1s = 8 kbps
        assert_eq!(super::clip_actual_kbps(&p, 1.0, None), 8);
        // 名义时长 2s → 4 kbps
        assert_eq!(super::clip_actual_kbps(&p, 2.0, None), 4);
        // ffprobe 探测失败时回退到名义时长
        let bad = std::path::PathBuf::from("no_such_ffprobe.exe");
        assert_eq!(super::clip_actual_kbps(&p, 1.0, Some(&bad)), 8);
        let _ = fs::remove_file(&p);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_effective_clip() {
        assert_eq!(effective_clip(&test_meta(600.0, None), 15.0), 15.0);
        // 14s 视频配 15s 片段：改用全片
        assert_eq!(effective_clip(&test_meta(14.0, None), 15.0), 14.0);
        // 极短视频同样用全片
        assert_eq!(effective_clip(&test_meta(3.0, None), 15.0), 3.0);
    }

    #[test]
    fn test_sampling_plan_skips_and_dedup() {
        // 645s 视频：中心点正好等于 05:15，应去重成 1 段
        let cfg = test_cfg();
        let plan = sampling_plan(&cfg, &test_meta(645.0, None)).unwrap();
        assert_eq!(plan.times.len(), 1, "重复起点应合并");
        assert!(!plan.skipped.is_empty());

        // 短视频：05:15 越界被跳过，只留中心段
        let plan = sampling_plan(&cfg, &test_meta(100.0, None)).unwrap();
        assert_eq!(plan.times.len(), 1);
        assert!(plan.skipped.iter().any(|s| s.contains("05:15")));
    }

    #[test]
    fn test_random_clips_are_stable_and_stratified() {
        let (dur, clip) = (600.0, 5.0);
        let rc = RandomClips::new(6, 42);
        let a = random_starts(dur, clip, rc);
        let b = random_starts(dur, clip, rc);
        assert_eq!(a, b, "同 seed 必须完全一致");
        assert_eq!(a.len(), 6);

        // 每段落进自己的分层区间：覆盖全片、不会全挤在一头
        let seg = (dur - clip) / 6.0;
        for (i, s) in a.iter().enumerate() {
            let lo = seg * i as f64;
            assert!(
                *s >= lo - 1e-9 && *s <= lo + seg + 1e-9,
                "第 {i} 段起点 {s} 越出自己的区间 [{lo}, {}]",
                lo + seg
            );
        }

        // 换 seed 就换一组起点
        let c = random_starts(dur, clip, RandomClips::new(6, 43));
        assert_ne!(a, c);

        // 单段超长 / 段数×片长超出 / 片长不够 → 全片单点采样
        assert_eq!(random_starts(3.0, 5.0, rc), vec![0.0]);
        assert_eq!(random_starts(58.0, 10.0, RandomClips::new(20, 42)), vec![0.0]);
        assert_eq!(random_starts(58.0, 60.0, rc), vec![0.0]);

        // 计划里用 r1..rN 标签，并忽略手动起点
        let mut cfg = test_cfg();
        cfg.clip = clip;
        cfg.random = Some(rc);
        let plan = sampling_plan(&cfg, &test_meta(dur, None)).unwrap();
        assert_eq!(plan.times.len(), 6);
        assert_eq!(plan.times[0].0, "r1");
        assert!(plan.times.iter().all(|(l, _)| !l.contains("center")));
    }

    #[test]
    fn test_bitrate_step_tiers() {
        assert_eq!(MIN_BITRATE_STEP_KBPS, 25);
        assert_eq!(bitrate_step_kbps(100), 25);
        assert_eq!(bitrate_step_kbps(999), 25);
        assert_eq!(bitrate_step_kbps(1000), 50);
        assert_eq!(bitrate_step_kbps(3072), 50);
        assert_eq!(bitrate_step_kbps(4999), 50);
        assert_eq!(bitrate_step_kbps(5000), 100);
        assert_eq!(bitrate_step_kbps(8000), 100);
    }

    #[test]
    fn test_probe_offset_rounds_up_to_tier_grid() {
        // 3% 向上取整到当前量级网格，至少一格
        assert_eq!(probe_offset(400), 25); // 12 → 25
        assert_eq!(probe_offset(800), 25); // 24 → 25
        assert_eq!(probe_offset(1000), 50); // 30 → 50（50 档）
        assert_eq!(probe_offset(2000), 100); // 60 → 100
        assert_eq!(probe_offset(3072), 100); // 92 → 100，不再是 25 级细碎步进
        assert_eq!(probe_offset(5000), 200); // 150 → 200（100 档）
        for k in [25, 100, 333, 668, 1000, 3072, 4321, 5000, 8000] {
            let step = bitrate_step_kbps(k);
            assert_eq!(probe_offset(k) % step, 0, "probe_offset({k}) 不在 {step} 网格上");
        }
    }

    #[test]
    fn test_snap_kbps_tiered_grid() {
        assert_eq!(snap_kbps(668), 650); // <1000：25 一格
        assert_eq!(snap_kbps(434), 425);
        assert_eq!(snap_kbps(551), 550);
        assert_eq!(snap_kbps(25), 25);
        assert_eq!(snap_kbps(1), 25); // 不会给出 0 码率
        assert_eq!(snap_kbps(1001), 1000); // 50 档
        assert_eq!(snap_kbps(3072), 3050); // 50 档
        assert_eq!(snap_kbps(5001), 5000); // 100 档
        assert_eq!(snap_kbps(8073), 8000); // 100 档
        for k in [1, 24, 25, 26, 99, 100, 668, 999, 1000, 1501, 3072, 4999, 5000, 8073, 9999] {
            let snapped = snap_kbps(k);
            assert_eq!(snapped % bitrate_step_kbps(snapped), 0, "snap_kbps({k}) 未对齐");
        }

        // 码率计划的上限/候选点全部落在对应量级的网格上（即使原片 75% 不整除）
        let mut cfg = test_cfg();
        let meta = Meta {
            width: 1920,
            height: 1080,
            fps: 30.0,
            duration: 60.0,
            bitrate_kbps: Some(4096), // 75% = 3072，50 档向下对齐到 3050
        };
        let plan = bitrate_plan(&cfg, &meta).unwrap();
        assert_eq!(plan.cap, 3050);
        assert_eq!(plan.cap % bitrate_step_kbps(plan.cap), 0);
        for r in &plan.rates {
            assert_eq!(*r % bitrate_step_kbps(*r), 0, "候选码率 {r} 未对齐");
        }
        cfg.bitrate_min = Some(337); // 显式下限也不整除
        let plan = bitrate_plan(&cfg, &meta).unwrap();
        assert_eq!(plan.floor % bitrate_step_kbps(plan.floor), 0);
    }

    #[test]
    fn test_random_seed_rules() {
        // 非 0 原样透传（可复现）
        assert_eq!(resolve_seed(7), 7);
        assert_eq!(resolve_seed(SEED_MAX), SEED_MAX);
        // 0 = 自动生成，落在合法区间
        for _ in 0..8 {
            let s = resolve_seed(0);
            assert!((1..=SEED_MAX).contains(&s), "自动 seed {s} 越界");
        }
    }

    #[test]
    fn test_bitrate_plan_cap() {
        let meta = test_meta(600.0, Some(8000));
        let plan = bitrate_plan(&test_cfg(), &meta).unwrap();
        assert_eq!(plan.cap, 6000, "自动上限 = 原片 75%");
        assert_eq!(*plan.rates.last().unwrap(), 6000);

        // 手动上限高于阶梯最高档时要补进去，否则区间被截短
        let mut cfg = test_cfg();
        cfg.bitrate_max = Some(7000);
        let plan = bitrate_plan(&cfg, &meta).unwrap();
        assert_eq!(*plan.rates.last().unwrap(), 7000);

        // 下限高于上限要报错
        cfg.bitrate_min = Some(9000);
        assert!(bitrate_plan(&cfg, &meta).is_err());
    }

    #[test]
    fn test_validate_rejects_bad_params() {
        let mut cfg = test_cfg();
        assert!(cfg.validate().is_ok());

        cfg.threshold = 1000.0;
        assert!(cfg.validate().is_err());
        cfg.threshold = 95.0;

        cfg.clip = f64::NAN;
        assert!(cfg.validate().is_err());
        cfg.clip = 15.0;

        cfg.max_iter = 0;
        assert!(cfg.validate().is_err());
        cfg.max_iter = 7;

        cfg.bitrate_min = Some(3000);
        cfg.bitrate_max = Some(1000);
        assert!(cfg.validate().is_err());

        cfg.bitrate_min = None;
        cfg.bitrate_max = Some(0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_parse_xpsnr_weighting() {
        let dir = std::env::temp_dir().join(format!("xpsnr_t{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("x.log");
        std::fs::write(
            &f,
            "n:    1  XPSNR y: 40.0  XPSNR u: 40.0  XPSNR v: 40.0\n\
             n:    2  XPSNR y: 50.0  XPSNR u: 50.0  XPSNR v: 50.0\n",
        )
        .unwrap();
        let v = parse_xpsnr(&f).unwrap();
        assert!((v - 45.0).abs() < 1e-6, "4:1:1 加权后应为 45，实际 {v}");

        // Y 权重是 4，所以 Y 高 U/V 低时结果应偏向 Y
        std::fs::write(&f, "n:    1  XPSNR y: 60.0  XPSNR u: 30.0  XPSNR v: 30.0\n").unwrap();
        let v = parse_xpsnr(&f).unwrap();
        assert!((v - 50.0).abs() < 1e-6, "应为 (4*60+30+30)/6=50，实际 {v}");
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_parse_ssim() {
        let dir = std::env::temp_dir().join(format!("ssim_t{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("s.log");
        std::fs::write(
            &f,
            "n:1 Y:0.990 U:0.985 V:0.980 All:0.985 (18.2)\n\
             n:2 Y:0.950 U:0.945 V:0.940 All:0.955 (13.4)\n",
        )
        .unwrap();
        let v = parse_ssim(&f).unwrap();
        assert!((v - 0.970).abs() < 1e-9, "应为 (0.985+0.955)/2，实际 {v}");
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_combine_psnr() {
        // 三个分量相同时，加权平均等于分量本身
        let v = combine_psnr(Some(40.0), Some(40.0), Some(40.0)).unwrap();
        assert!((v - 40.0).abs() < 1e-6, "实际 {v}");
        // 只有 Y 时退回亮度 PSNR
        assert_eq!(combine_psnr(Some(38.5), None, None), Some(38.5));
        // Y 好、色度差 → 结果被 4:1:1 权重拉住，落在两者之间
        let v = combine_psnr(Some(45.0), Some(35.0), Some(35.0)).unwrap();
        assert!(v > 35.0 && v < 45.0, "实际 {v}");
        assert_eq!(combine_psnr(None, None, None), None);
    }

    #[test]
    fn test_parse_ffmpeg_progress() {
        let block = "frame=50\nfps=0.00\nbitrate= 169.5kbits/s\ntotal_size=61856\nout_time_us=2920000\nout_time=00:00:02.920000\nspeed=  29x\nprogress=end\n";
        let p = parse_ffmpeg_progress(block, 3.0).unwrap();
        assert!((p.pct - 0.9733).abs() < 0.01, "{}", p.pct);
        assert_eq!(p.kbps, Some(170));
        assert_eq!(p.speed, Some(29.0));

        // bitrate/speed 为 N/A 时，码率从 total_size / out_time 反推
        let block2 = "bitrate=N/A\ntotal_size=800000\nout_time_us=1000000\nspeed=N/A\nprogress=continue\n";
        let p2 = parse_ffmpeg_progress(block2, 2.0).unwrap();
        assert_eq!(p2.pct, 0.5);
        assert_eq!(p2.kbps, Some(6400));
        assert_eq!(p2.speed, None);

        // 没有 progress= 行就不是完整块
        assert!(parse_ffmpeg_progress("frame=10\n", 3.0).is_none());
    }

    #[test]
    fn test_codec_tag_short_codes() {
        assert_eq!(codec_tag("libsvtav1"), "AV1SVT");
        assert_eq!(codec_tag("libaom-av1"), "AV1AOM");
        assert_eq!(codec_tag("librav1e"), "AV1RAV");
        assert_eq!(codec_tag("libx264"), "264X64");
        assert_eq!(codec_tag("libx265"), "265X65");
        assert_eq!(codec_tag("libvvenc"), "266VVE");
        assert_eq!(codec_tag("libvpx-vp9"), "VP9VPX");
        assert_eq!(codec_tag("av1_nvenc"), "AV1NVE");
        assert_eq!(codec_tag("hevc_qsv"), "265QSV");
        assert_eq!(codec_tag("h264_d3d12va"), "264D12");
        assert_eq!(codec_tag("av1_d3d12va"), "AV1D12");
        assert_eq!(codec_tag("hevc_videotoolbox"), "265VTB");
    }

    #[test]
    fn test_kbps_from_output_name() {
        let cases = [
            ("rec_AV1SVT-4608_OP96.mkv", Some(4608)),
            ("rec_AV1SVT-4608_OP96-2.mkv", Some(4608)),
            ("rec_AV1SVT-4608.mkv", Some(4608)),
            ("rec_AV1SVT-4608-2.mkv", Some(4608)),
            ("rec_OP96.mkv", None),
            ("rec_264NVE-1500.mkv", Some(1500)),
            ("rec_av1_nvenc_1500k.mkv", Some(1500)),
            ("rec_av1_nvenc_1500k-2.mkv", Some(1500)),
        ];
        for (name, want) in cases {
            assert_eq!(kbps_from_output_name(Path::new(name)), want, "{name}");
        }
    }

    #[test]
    fn test_default_full_output_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("fullout_t{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("rec.flv");
        std::fs::write(&src, b"x").unwrap();

        let first = default_full_output(&src, "av1_nvenc", 1500);
        assert_eq!(first.file_name().unwrap(), "rec_AV1NVE-1500.mkv");

        std::fs::write(&first, b"x").unwrap();
        let second = default_full_output(&src, "av1_nvenc", 1500);
        assert_eq!(second.file_name().unwrap(), "rec_AV1NVE-1500-2.mkv");
        assert_ne!(first, second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_full_output_goes_to_chosen_dir() {
        let base = std::env::temp_dir().join(format!("fullout_dir{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src_dir = base.join("in");
        let out_dir = base.join("out");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        let src = src_dir.join("rec.mkv");
        std::fs::write(&src, b"x").unwrap();

        let p = default_full_output_in(&out_dir, &src, "av1_nvenc", 2000);
        assert_eq!(p.parent().unwrap(), out_dir.as_path());
        assert_eq!(p.file_name().unwrap(), "rec_AV1NVE-2000.mkv");
        // 文件名里的码率能被读回来
        assert!(p.to_string_lossy().ends_with("_AV1NVE-2000.mkv"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_target_metric_pass_rules() {
        let s = Score {
            vmaf: 95.0,
            xpsnr: None,
            psnr: None,
            ssim: Some(0.9600),
            actual_kbps: 0,
        };
        // VMAF 只看 VMAF
        assert!(TargetMetric::Vmaf.passes(&s, 95.0));
        assert!(!TargetMetric::Vmaf.passes(&s, 95.1));
        // SSIM 按 ×100 折算
        assert!(TargetMetric::Ssim.passes(&s, 96.0));
        assert!(!TargetMetric::Ssim.passes(&s, 96.1));
        // 单阈值兼容路径：两者取低
        assert!(TargetMetric::Both.passes(&s, 95.0));
        assert!(!TargetMetric::Both.passes(&s, 95.5));
        assert_eq!(TargetMetric::Both.score(&s), Some(95.0));

        // 双阈值：VMAF 90 + SSIM 0.95（记作 95），两项各自独立达标
        assert!(TargetMetric::Both.passes_with(&s, 90.0, 95.0));
        assert!(TargetMetric::Both.passes_with(&s, 95.0, 95.0));
        // SSIM 0.96 没到 0.97：即便 VMAF 很高也不达标
        assert!(!TargetMetric::Both.passes_with(&s, 99.0, 97.0));
        // VMAF 不够：SSIM 再高也不达标
        assert!(!TargetMetric::Both.passes_with(&s, 96.0, 95.0));
        // 只看 SSIM 时 VMAF 阈值不参与
        assert!(TargetMetric::Ssim.passes_with(&s, 100.0, 95.0));
        assert!(!TargetMetric::Ssim.passes_with(&s, 0.0, 97.0));

        // SSIM 缺失时只有 VMAF 能判定
        let no_ssim = Score { ssim: None, ..s };
        assert!(TargetMetric::Vmaf.passes(&no_ssim, 90.0));
        assert!(!TargetMetric::Ssim.passes(&no_ssim, 90.0));
        assert!(!TargetMetric::Both.passes(&no_ssim, 90.0));

        assert_eq!(TargetMetric::parse("SSIM"), Some(TargetMetric::Ssim));
        assert_eq!(TargetMetric::parse("both"), Some(TargetMetric::Both));
        assert_eq!(TargetMetric::parse("x"), None);
    }

    #[test]
    fn test_metric_set_describe() {
        // 穷举 8 种开关组合：描述串固定按 VMAF/PSNR/SSIM/XPSNR 顺序拼接
        for mask in 0..8u8 {
            let m = MetricSet {
                psnr: mask & 1 != 0,
                ssim: mask & 2 != 0,
                xpsnr: mask & 4 != 0,
            };
            let mut want = String::from("VMAF");
            if m.psnr { want.push_str("+PSNR"); }
            if m.ssim { want.push_str("+SSIM"); }
            if m.xpsnr { want.push_str("+XPSNR"); }
            assert_eq!(m.describe(), want, "组合 {mask:03b}");
        }
        assert_eq!(MetricSet::NONE.describe(), "VMAF");
        assert_eq!(MetricSet::default().describe(), "VMAF+PSNR+SSIM");
    }

    #[test]
    fn test_recommendation_caveat() {
        let row = |label: &str, pass: bool| Row {
            clip: 1,
            label: label.into(),
            start: 0.0,
            end: 15.0,
            kbps: 1000,
            actual_kbps: 1000,
            model: "m".into(),
            vmaf: 95.0,
            xpsnr: None,
            psnr: None,
            ssim: None,
            pass,
            trials: Vec::new(),
            seed: 0,
        };
        assert!(recommendation_caveat(&[row("a", true), row("b", true)]).is_none());
        let warn = recommendation_caveat(&[row("a", true), row("b", false)]).unwrap();
        assert!(warn.contains("b"));
    }
}
