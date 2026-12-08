//! 码率搜索（二分 / 曲线拟合）与结果汇总。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Result, anyhow, bail};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::config::{
    CancelledError, Meta, RandomClips, Row, Score, SearchConfig, SearchOutcome, TargetMetric, Trial,
};
use crate::control::{effective_parallel, is_cancelled};
use crate::curve::fit_rate_curve;
use crate::encoder::is_hw_encoder;
use crate::ffmpeg::{probe_video, resolve_ffprobe};
use crate::full::{clip_actual_kbps, measure_quality};
use crate::plan::{bitrate_plan, effective_clip, sampling_plan};
use crate::probe::{encode_clip, make_ref_clip};
use crate::sys::new_temp_dir;
use crate::util::{
    MIN_BITRATE_STEP_KBPS, bitrate_source_note, bitrate_step_kbps, fmt_time, probe_offset,
    resolve_seed, snap_kbps,
};

#[allow(clippy::too_many_arguments)] // 评测需要配置、元数据、缓存与记录表同时在场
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
/// 命中带判定：实测落在 `[threshold - tol_down, threshold + tol_up]` 内即可定案。
fn is_hit(cfg: &SearchConfig, s: &Score) -> bool {
    cfg.target.is_hit(
        s,
        cfg.threshold,
        cfg.ssim_threshold,
        cfg.vmaf_tol_down,
        cfg.vmaf_tol_up,
    )
}

/// 缓存里码率最低的命中点：粗扫 / hint 段结束后一次性收尾，避免继续逼近。
fn lowest_hit(cfg: &SearchConfig, cache: &HashMap<u32, Score>) -> Option<(u32, Score)> {
    cache
        .iter()
        .filter(|(_, s)| is_hit(cfg, s))
        .min_by_key(|(k, _)| **k)
        .map(|(k, s)| (*k, *s))
}

/// 二分下一探测点；`None` = 已收敛，不必再探。
///
/// - 区间宽度不超过当前量级的一格就停：高码率下 25 kbps 的细分没有意义
/// - 中点可能因网格取整撞到 lo / hi 或已测点，此时顺延一格；顺延后出界也停
pub fn bisect_next(lo: u32, hi: u32, tested: impl Fn(u32) -> bool) -> Option<u32> {
    let step = bitrate_step_kbps(hi);
    if hi <= lo || hi - lo <= step {
        return None;
    }
    let mut mid = snap_kbps((lo + hi) / 2);
    if mid <= lo || mid >= hi || tested(mid) {
        mid = snap_kbps(mid + bitrate_step_kbps(mid));
        if mid >= hi || tested(mid) {
            return None;
        }
    }
    Some(mid)
}

/// 收敛后向下复验的探测点：VMAF 对码率并非严格单调，达标点下方还要再验一次。
pub fn verify_probe_down(best: u32, lo: u32, floor: u32) -> Option<u32> {
    let probe = best.saturating_sub(probe_offset(best)).max(floor);
    (probe > lo && probe < best).then_some(probe)
}

/// 收敛后向上复验的探测点：不达标点上方 offset 处，不超过当前最优。
pub fn verify_probe_up(lo: u32, best: u32) -> Option<u32> {
    let probe = lo.saturating_add(probe_offset(lo)).min(best);
    (probe > lo && probe < best).then_some(probe)
}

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
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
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
                if cfg.target.passes_with_tol(
                    &sr,
                    cfg.threshold,
                    cfg.ssim_threshold,
                    cfg.vmaf_tol_down,
                ) {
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
                if cfg.target.passes_with_tol(
                    &sr,
                    cfg.threshold,
                    cfg.ssim_threshold,
                    cfg.vmaf_tol_down,
                ) {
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
                if hi.is_none()
                    && cfg.target.passes_with_tol(
                        &s,
                        cfg.threshold,
                        cfg.ssim_threshold,
                        cfg.vmaf_tol_down,
                    )
                {
                    hi = Some(k);
                }
            }
            if hi.is_some() {
                break;
            }
        }
    }

    // 命中容差带：已有落在 [目标-下浮, 目标+上浮] 的点就直接定案，不再逼近
    if let Some((k, s)) = lowest_hit(cfg, &cache) {
        log(&format!(
            "   命中容差带（{:.1} −{:.1}/+{:.1}）：{k} kbps 直接定案",
            cfg.threshold, cfg.vmaf_tol_down, cfg.vmaf_tol_up
        ));
        return Ok((k, s, trials));
    }

    let mut hi = match hi {
        Some(x) => x,
        None => {
            let last = *rates.last().unwrap();
            return Ok((last, cache[&last], trials));
        }
    };
    // lo 还没落在实测的不达标点上（例如低位全达标），从最低档的 1/4 继续往下探
    let mut lo =
        lo.unwrap_or_else(|| snap_kbps((rates[0] / 4).max(MIN_BITRATE_STEP_KBPS).max(floor)));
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
        if !cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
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
        if let Some(curve) = fit_rate_curve(&pts)
            && let Some(pred) = curve.rate_for(curve_target(cfg, meta))
        {
            let guess = snap_kbps(pred.round() as u32);
            if guess > lo && guess < hi && !cache.contains_key(&guess) {
                log(&format!(
                    "   率失真拟合预测 {} kbps 可达 VMAF {:.1}（Vmax={:.1}, p={:.2}）",
                    guess,
                    curve_target(cfg, meta),
                    curve.vmax,
                    curve.p
                ));
                let s = evaluate(
                    cfg,
                    meta,
                    ref_clip,
                    tag,
                    work,
                    &mut cache,
                    &mut trials,
                    guess,
                    log,
                )?;
                if cfg.target.passes_with_tol(
                    &s,
                    cfg.threshold,
                    cfg.ssim_threshold,
                    cfg.vmaf_tol_down,
                ) {
                    hi = guess;
                } else {
                    lo = guess;
                }
            }
        }
    }

    for _ in 0..cfg.max_iter {
        if is_cancelled(cfg) {
            return Err(CancelledError.into());
        }
        // 选点与停条件见 bisect_next：按当前量级网格收敛，撞已测点顺延一格
        let Some(mid) = bisect_next(lo, hi, |k| cache.contains_key(&k)) else {
            break;
        };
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
        if is_hit(cfg, &s) {
            log(&format!(
                "   命中容差带（VMAF {:.2}，目标 {:.1} −{:.1}/+{:.1}）：二分停止",
                s.vmaf, cfg.threshold, cfg.vmaf_tol_down, cfg.vmaf_tol_up
            ));
            return Ok((mid, s, trials));
        }
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
            hi = mid;
        } else {
            lo = mid;
        }
    }

    // VMAF 对码率并非严格单调：收敛后对达标点下方、不达标点上方各复验。
    // 这里只用局部变量 best 做上界，不再回写 hi/lo 之外的区间状态：
    // 复验结束后 hi 不再被读，best 就是最终答案；lo 只在下降复验失败时收窄，
    // 供后面的向上探针使用。所以「复验不更新 hi」不构成逻辑缺陷。
    // 已命中容差带就不再做上下复验（复验只为找边界，命中时边界已不重要）
    if is_hit(cfg, &cache[&hi]) {
        return Ok((hi, cache[&hi], trials));
    }

    let mut best = hi;
    for _ in 0..2 {
        let Some(probe) = verify_probe_down(best, lo, floor) else {
            break;
        };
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
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
            best = probe;
        } else {
            lo = probe;
            break;
        }
    }
    if let Some(probe_up) = verify_probe_up(lo, best) {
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
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
            best = probe_up;
        }
    }

    Ok((best, cache[&best], trials))
}

/// 探测点选点规则（AVT_PROBE_RULE，默认 target）：
/// - target  : 围绕经验目标码率取 低/中/高 三档（默认）
/// - default : 低 / 中 / 高（索引均匀，4K 会跳过 4000 档）
/// - pct     : 目标码率上限的 10% / 30% / 75%
fn probe_rule_name() -> String {
    std::env::var("AVT_PROBE_RULE").unwrap_or_else(|_| "target".into())
}

/// 经验目标码率（kbps）：目标 VMAF 90 附近，编码器大致需要 `w·h·fps·0.015`。
///
/// 量级校验：4K60 ≈ 7.5 Mbps、4K30 ≈ 3.7 Mbps、1080p30 ≈ 0.93 Mbps，
/// 与实测（4K 游戏内容达标 4~6 Mbps、1080p 2~3 Mbps）同量级。
/// 只用来挑首轮探测档位，不参与最终判定，偏差由后续拟合/二分纠正。
pub(crate) fn expected_rate_kbps(meta: &Meta) -> f64 {
    let fps = if meta.fps.is_finite() && meta.fps > 1.0 {
        meta.fps
    } else {
        30.0
    };
    (f64::from(meta.width) * f64::from(meta.height) * fps * 0.015 / 1000.0).max(50.0)
}

/// 阶梯里离 `want` 最近的档位。
fn nearest_rate(rates: &[u32], want: f64) -> u32 {
    rates
        .iter()
        .copied()
        .min_by(|a, b| {
            (f64::from(*a) - want)
                .abs()
                .total_cmp(&(f64::from(*b) - want).abs())
        })
        .unwrap_or(1)
}

/// 首轮探测点：按经验目标码率取 0.5x / 1x / 4x，覆盖目标最可能落到的量级。
///
/// 均匀取索引在 4K 阶梯 `2000/4000/8000/16000/32000/64000` 上会取到
/// 2000/8000/48000，恰好跳过 4000——而 4K 游戏内容的达标码率常在 4~6 Mbps，
/// 3 点全落在目标之外，拟合只能外推，然后靠二分多探 7 次。
pub(crate) fn target_probes(rates: &[u32], meta: &Meta, count: usize) -> Vec<u32> {
    if count != 3 || rates.len() < 3 {
        return spread_probes_with_rule(rates, count, "default");
    }
    let c = expected_rate_kbps(meta);
    let mut out: Vec<u32> = Vec::new();
    // 主选 0.5x / 1x / 4x；三档落在同一阶梯档时（低分辨率常见）再用 8x 往上补，
    // 保证三个点不重复、且最高点仍在目标量级附近，不会跳到 24 Mbps 这种无意义档。
    for f in [0.5, 1.0, 4.0, 8.0, 16.0] {
        if out.len() == count {
            break;
        }
        let r = nearest_rate(rates, c * f);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out.sort_unstable();
    out
}

/// 按规则挑首轮探测点。
fn probe_rates(rates: &[u32], meta: &Meta, count: usize) -> Vec<u32> {
    match probe_rule_name().as_str() {
        "pct" => spread_probes_with_rule(rates, count, "pct"),
        "default" => spread_probes(rates, count),
        _ => target_probes(rates, meta, count),
    }
}

/// 2160p 及以上按 4K 处理（与 `recommend_model` 的判定口径一致）。
pub(crate) fn is_uhd(meta: &Meta) -> bool {
    meta.width >= 3840 || meta.height >= 2160
}

/// 4K 素材放宽 VMAF 容差：默认 -0.2/+0.4 太窄。
///
/// 实测 4K 低码率段存在「qp 打满的平台 + 台阶」：名义 3400~3900 kbps 实际都只出
/// 2.8 Mbps、VMAF 卡在 88.9，3950 才跳到 91.5。窄容差会把这类本来能用的点判成
/// 不达标，逼着多探好几轮，所以 4K 统一改成 -0.5/+1.0。
pub(crate) fn auto_relax_tolerance(cfg: &mut SearchConfig, meta: &Meta) -> bool {
    if !is_uhd(meta) {
        return false;
    }
    cfg.vmaf_tol_down = 0.5;
    cfg.vmaf_tol_up = 1.0;
    true
}

/// 曲线法求码率的目标分：4K 的率失真曲线在中段明显上凸，按目标分直接求会系统性偏低，
/// 往上抬 0.5 分求码率，预测点更贴近实际达标档。
pub(crate) fn curve_target(cfg: &SearchConfig, meta: &Meta) -> f64 {
    if is_uhd(meta) {
        cfg.threshold + 0.5
    } else {
        cfg.threshold
    }
}

/// 从码率阶梯里挑分散的探测点（默认低 / 中 / 高），用于拟合率失真曲线。
/// 实测：3~4 个分散点预测 92.5 码率误差 0.1%~4.9%；集中低码率点误差达 17%~41%。
fn spread_probes(rates: &[u32], count: usize) -> Vec<u32> {
    spread_probes_with_rule(rates, count, "default")
}

pub(crate) fn spread_probes_with_rule(rates: &[u32], count: usize, rule: &str) -> Vec<u32> {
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
    let probes = probe_rates(&rates, meta, probe_n);
    log(&format!(
        "   曲线法[选点={}]：先并行探测 {} kbps",
        probe_rule_name(),
        probes
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join(" / ")
    ));
    let res = eval_points(
        cfg, meta, ref_clip, tag, work, &cache, &probes, parallel, log,
    )?;
    for (k, s) in res {
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
            last_passing = Some(last_passing.map_or(k, |p| p.min(k)));
        }
        cache.insert(k, s);
        trials.push(s.to_trial(k));
    }
    // 首轮就落在容差带里：不必再拟合
    if let Some((k, s)) = lowest_hit(cfg, &cache) {
        log(&format!(
            "   曲线法：首轮即命中容差带，{k} kbps 定案（VMAF {:.2}）",
            s.vmaf
        ));
        return Ok((k, s, trials));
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
        // 4K 按「目标 +0.5」求码率（曲线中段上凸，按目标分求会偏低）
        let pred_target = curve_target(cfg, meta);
        let pred = match curve.rate_for(pred_target) {
            Some(r) if r.is_finite() => r,
            _ => {
                // 目标 VMAF 超过饱和上限 Vmax：不可达，直接给最高码率
                log(&format!(
                    "   曲线法：目标 {:.1} 超过饱和上限 Vmax={:.1}，不可达",
                    pred_target, curve.vmax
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
            "   曲线法第{}轮：拟合预测 {} kbps（Vmax={:.1}, p={:.2}，目标 {:.1}）",
            round + 1,
            guess,
            curve.vmax,
            curve.p,
            pred_target
        ));
        let s = evaluate(
            cfg,
            meta,
            ref_clip,
            tag,
            work,
            &mut cache,
            &mut trials,
            guess,
            log,
        )?;
        if s.vmaf >= cfg.threshold {
            last_passing = Some(guess);
        }
        best = Some(guess);
        if is_hit(cfg, &s) {
            // 命中带就直接定案：再往下压只是在追测量波动
            log(&format!(
                "   命中容差带（VMAF {:.2}，目标 {:.1} −{:.1}/+{:.1}）：曲线法停止",
                s.vmaf, cfg.threshold, cfg.vmaf_tol_down, cfg.vmaf_tol_up
            ));
            return Ok((guess, s, trials));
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
    if !cfg.target.passes_with_tol(
        &cache[&best],
        cfg.threshold,
        cfg.ssim_threshold,
        cfg.vmaf_tol_down,
    ) {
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
                if cfg.target.passes_with_tol(
                    &s,
                    cfg.threshold,
                    cfg.ssim_threshold,
                    cfg.vmaf_tol_down,
                ) {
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
        if is_hit(cfg, &s) {
            log(&format!(
                "   命中容差带（VMAF {:.2}，目标 {:.1} −{:.1}/+{:.1}）：复验停止",
                s.vmaf, cfg.threshold, cfg.vmaf_tol_down, cfg.vmaf_tol_up
            ));
            return Ok((probe, s, trials));
        }
        if cfg
            .target
            .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
        {
            best = probe;
            last_passing = Some(probe);
        } else {
            break;
        }
    }
    if !cfg.target.passes_with_tol(
        &cache[&best],
        cfg.threshold,
        cfg.ssim_threshold,
        cfg.vmaf_tol_down,
    ) {
        // 插值+微调+复验都没找到达标点：用 cache 里已有的达标/不达标点做区间二分兜底。
        log("   曲线法未找到达标点，改用已测区间二分");
        let mut hi = cache
            .iter()
            .filter(|(k, s)| {
                **k > best
                    && cfg.target.passes_with_tol(
                        s,
                        cfg.threshold,
                        cfg.ssim_threshold,
                        cfg.vmaf_tol_down,
                    )
            })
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
            if cfg
                .target
                .passes_with_tol(&s, cfg.threshold, cfg.ssim_threshold, cfg.vmaf_tol_down)
            {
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
    // 4K 自动放宽容差并抬高曲线目标；批处理时每个文件按自己的分辨率各判各的
    if auto_relax_tolerance(&mut cfg, &meta) {
        log(&format!(
            "输入为 4K（{}x{}）：VMAF 容差由 -{:.1}/+{:.1} 自动切换为 -{:.1}/+{:.1}，曲线法按目标 {:.1} 拟合",
            meta.width,
            meta.height,
            crate::DEFAULT_VMAF_TOL_DOWN,
            crate::DEFAULT_VMAF_TOL_UP,
            cfg.vmaf_tol_down,
            cfg.vmaf_tol_up,
            curve_target(&cfg, &meta)
        ));
    }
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
    if let Some(rc) = cfg.random
        && rc.count as f64 * cfg.clip > meta.duration
    {
        log(&format!(
            "随机 {} 段 × {:.1}s 超过片长 {:.1}s，改用全片采样",
            rc.count, cfg.clip, meta.duration
        ));
        cfg.clip = meta.duration;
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
                let pass = cfg.target.passes_with_tol(
                    &score,
                    cfg.threshold,
                    cfg.ssim_threshold,
                    cfg.vmaf_tol_down,
                );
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
