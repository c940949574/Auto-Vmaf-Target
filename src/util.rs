//! 无状态工具：时间解析与格式化、码率网格、随机种子、码率上限。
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


/// splitmix64：只用来生成采样起点，避免为一点随机数引入额外依赖。
pub(crate) fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// 随机种子的取值范围上限（与 GUI 输入框一致）
pub const SEED_MAX: u64 = 999_999;

/// 生成一个新的随机种子（1..=SEED_MAX）。
/// 熵来自纳秒时间 + 进程 id + 栈地址（ASLR），只用于挑片段，不做密码学用途。
pub fn random_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stack = &nanos as *const u64 as u64;
    let mut st = nanos ^ ((std::process::id() as u64) << 32) ^ stack;
    let _ = splitmix64(&mut st);
    (splitmix64(&mut st) % SEED_MAX) + 1
}

/// `seed == 0` 表示「这次随便给一个」：自动生成并返回；其他值原样返回。
pub fn resolve_seed(seed: u64) -> u64 {
    if seed == 0 { random_seed() } else { seed }
}

/// 码率网格的最小步进（低码率档）：低于 25 kbps 的差别在 VMAF 上基本是噪声。
/// 更高码率按量级放粗，避免 3072→3075 这种没有意义的细分。
pub const MIN_BITRATE_STEP_KBPS: u32 = 25;

/// 按码率量级选择有意义的最小步进：
/// `< 1000` 用 25 kbps 一格，`1000..5000` 用 50，`>= 5000` 用 100。
/// 边界值 1000 / 5000 本身恰好是下一档网格的整数倍。
pub fn bitrate_step_kbps(kbps: u32) -> u32 {
    match kbps {
        0..=999 => MIN_BITRATE_STEP_KBPS,
        1000..=4999 => 50,
        _ => 100,
    }
}

/// 把任意码率对齐到「当前量级」的网格（向下取整，保证不越过上界）。
/// 返回至少一格，避免出现 0 码率。
pub fn snap_kbps(kbps: u32) -> u32 {
    let step = bitrate_step_kbps(kbps);
    ((kbps / step) * step).max(step)
}

/// 复验/二分时相对当前码率的探针偏移：取 3% 并向上取整到当前量级的网格，
/// 至少一格。向上取整保证偏移不小于 3%，不会在高码率上退化成细碎步进。
pub(crate) fn probe_offset(kbps: u32) -> u32 {
    let step = bitrate_step_kbps(kbps);
    let pct = (kbps as f64 * 0.03).ceil() as u32;
    ((pct + step - 1) / step * step).max(step)
}

pub fn parse_time(s: &str) -> Result<f64> {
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

pub(crate) fn parse_ratio(s: &str) -> Option<f64> {
    let mut it = s.split('/');
    let a: f64 = it.next()?.parse().ok()?;
    let b: f64 = it.next()?.parse().ok()?;
    if b == 0.0 { None } else { Some(a / b) }
}

pub fn fmt_time(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

pub fn coarse_rates(width: u32, height: u32) -> Vec<u32> {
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

/// 自动码率上限：原片码率的 75%。压缩测试里超过原片码率没有意义。
/// 探测不到原片码率时退回分辨率阶梯的最高档，保持旧行为。
pub fn auto_cap_kbps(meta: &Meta) -> u32 {
    match meta.bitrate_kbps {
        Some(b) => ((b as u64 * 75) / 100).max(100) as u32,
        None => *coarse_rates(meta.width, meta.height)
            .last()
            .unwrap_or(&9600),
    }
}

/// 解析「码率上限」输入框：
/// - 空 / 0 / auto / 自动 → None（维持自动上限 = 原片 75%）
/// - 末尾 %：`50%` → 原片码率的 50%
/// - 0<x<1 的小数：`0.5` → 原片码率的 50%
/// - ≥1 的数字：`8000` → 8000 kbps（兼容原来的绝对码率输入）
///
/// 百分比需要原片码率；探测不到时返回 None，交给自动上限兜底。
pub fn parse_cap_input(input: &str, src_kbps: Option<u32>) -> Option<u32> {
    let s = input.trim();
    if s.is_empty() || s == "0" || s.eq_ignore_ascii_case("auto") || s == "自动" {
        return None;
    }
    if let Some(num) = s.strip_suffix('%') {
        let pct: f64 = num.trim().parse().ok()?;
        if !pct.is_finite() || pct <= 0.0 { return None; }
        let src = src_kbps?;
        return Some(((src as f64 * pct / 100.0).round() as u32).max(100));
    }
    let v: f64 = s.parse().ok()?;
    if !v.is_finite() || v <= 0.0 { return None; }
    if v < 1.0 {
        let src = src_kbps?;
        return Some(((src as f64 * v).round() as u32).max(100));
    }
    Some(v.round() as u32)
}

/// 码率来源的一句话说明，CLI 运行横幅和 dry-run 共用。
pub fn bitrate_source_note(meta: &Meta, cap_override: Option<u32>) -> String {
    match (meta.bitrate_kbps, cap_override) {
        (Some(src_br), None) => format!(
            "原片码率约 {src_br} kbps，自动上限取其 75% = {} kbps（--bitrate-max 可覆盖）",
            auto_cap_kbps(meta)
        ),
        (None, None) => format!(
            "未能探测原片码率，自动上限退回分辨率阶梯最高档 {} kbps",
            auto_cap_kbps(meta)
        ),
        (Some(src_br), Some(cap)) => format!("原片码率约 {src_br} kbps，手动上限 {cap} kbps"),
        (None, Some(cap)) => format!("未能探测原片码率，手动上限 {cap} kbps"),
    }
}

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
