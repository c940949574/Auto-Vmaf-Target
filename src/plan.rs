//! 采样计划与码率探测计划。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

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

use crate::*;


/// 片段长度超过片长时改用全片采样，避免只取一半或越界。
pub fn effective_clip(meta: &Meta, clip: f64) -> f64 {
    if meta.duration < clip + 1.0 {
        meta.duration
    } else {
        clip
    }
}

/// 分层随机起点：把 `[0, duration-clip]` 均分 count 段，每段内用固定种子取一个起点。
/// 分层保证覆盖全片（不会全挤在开头），固定种子保证同一视频每次结果一致。
pub fn random_starts(duration: f64, clip: f64, rc: RandomClips) -> Vec<f64> {
    let span = duration - clip;
    // 单段超长、片长不够、段数×片长超出 → 都退化为全片单点采样
    if !(span > 0.0) || rc.count as f64 * clip > duration {
        return vec![0.0];
    }
    let count = rc.count.max(1);
    let seg = span / count as f64;
    let mut state = rc.seed;
    (0..count)
        .map(|i| {
            let lo = seg * i as f64;
            let r = (splitmix64(&mut state) >> 11) as f64 / (1u64 << 53) as f64;
            (lo + r * seg).min(span)
        })
        .collect()
}

/// 采样计划：默认 05:15 + 正中；给了 `random` 则改为分层随机片段。
/// 按起点去重，并剔除越界片段。
pub fn sampling_plan(cfg: &SearchConfig, meta: &Meta) -> Result<SamplingPlan> {
    let mut times: Vec<(String, f64)> = Vec::new();
    if let Some(rc) = cfg.random {
        let starts = random_starts(meta.duration, cfg.clip, rc);
        if starts.is_empty() {
            bail!(
                "随机采样失败：视频 {:.1}s 容不下 {:.1}s 片段",
                meta.duration,
                cfg.clip
            );
        }
        for (i, s) in starts.into_iter().enumerate() {
            times.push((format!("r{}", i + 1), s));
        }
    } else {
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
    }
    times.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut skipped = Vec::new();
    let mut kept: Vec<(String, f64)> = Vec::new();
    for (label, start) in times {
        if let Some((dup, _)) = kept.iter().find(|(_, s)| (s - start).abs() < 1e-3) {
            skipped.push(format!("跳过 {label}: 起点与 {dup} 相同"));
            continue;
        }
        if start < 0.0 || start + cfg.clip > meta.duration + 1e-6 {
            skipped.push(format!(
                "跳过 {label}: {} ~ {} 超出视频时长 {}",
                fmt_time(start),
                fmt_time(start + cfg.clip),
                fmt_time(meta.duration)
            ));
            continue;
        }
        kept.push((label, start));
    }
    Ok(SamplingPlan {
        times: kept,
        skipped,
    })
}

/// 码率候选阶梯：粗扫档位按上限/下限裁剪，并保证上限本身是一个候选点。
pub fn bitrate_plan(cfg: &SearchConfig, meta: &Meta) -> Result<RatePlan> {
    // 上限：显式指定优先；否则取原片码率的 75%（压缩测试不必超过原片）
    // 按码率量级对齐到 25/50/100 kbps 网格。
    let raw_cap = cfg.bitrate_max.unwrap_or_else(|| auto_cap_kbps(meta));
    let cap = snap_kbps(raw_cap);
    let floor = cfg.bitrate_min.map(snap_kbps).unwrap_or(0);
    if floor > cap {
        bail!(
            "码率下限 {floor} kbps 高于上限 {cap} kbps\
             （上限默认取原片码率的 75%，可用 --bitrate-max 覆盖）"
        );
    }

    let mut rates: Vec<u32> = coarse_rates(meta.width, meta.height)
        .into_iter()
        .filter(|&r| r <= cap && r >= floor)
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
    Ok(RatePlan { rates, cap, floor })
}
