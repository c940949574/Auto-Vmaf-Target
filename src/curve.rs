//! 率失真曲线拟合：VMAF = Vmax - k / rate^p。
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


/// 率失真曲线拟合结果：`vmaf = vmax - k / rate^p`。
///
/// 实测三段不同帧率/分辨率素材（60fps 1080x1920 / 30fps 900x720 /
/// 30fps 1920x1080）在 12 个码率点上 R² 均 > 0.999，最大残差 < 0.07 VMAF。
/// 相比 ln(rate) 线性模型（R² 0.90~0.97）显著更准，因为编码器在高码率段
/// 会饱和，不是对数直线。
#[derive(Clone, Copy, Debug)]
pub struct RateCurve {
    pub vmax: f64,
    pub k: f64,
    pub p: f64,
}

impl RateCurve {
    /// 求达到目标 VMAF 所需的码率（kbps）。目标不可达时返回 None。
    pub fn rate_for(&self, target: f64) -> Option<f64> {
        if self.vmax <= target || self.k <= 0.0 || self.p <= 0.0 {
            return None;
        }
        Some((self.k / (self.vmax - target)).powf(1.0 / self.p))
    }

    /// 给定码率预测 VMAF。
    pub fn vmaf_at(&self, rate_kbps: f64) -> f64 {
        if rate_kbps <= 0.0 {
            return f64::NEG_INFINITY;
        }
        self.vmax - self.k / rate_kbps.powf(self.p)
    }
}

/// 用 (实际码率, VMAF) 样本拟合饱和率失真曲线。
///
/// 做法：对指数 p 做一维网格搜索；给定 p 时模型对 (vmax, k) 是线性的
/// （令 x = rate^-p，则 vmaf = vmax - k·x），用最小二乘闭式解。
/// 至少 3 个不同码率点；点太少或全部 VMAF 相同时返回 None。
pub fn fit_rate_curve(samples: &[(f64, f64)]) -> Option<RateCurve> {
    if samples.len() < 3 {
        return None;
    }
    let mut best: Option<(RateCurve, f64)> = None;
    // p 覆盖实测范围（0.53~0.85）并留余量；0.05~1.5 足够宽。
    for i in 1..=60 {
        let p = 0.05 + i as f64 * 0.025;
        let mut sx = 0.0;
        let mut sy = 0.0;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        for &(rate, vmaf) in samples {
            if rate <= 0.0 || !vmaf.is_finite() {
                return None;
            }
            let x = -rate.powf(-p); // vmaf = vmax + k*x，x = -rate^-p
            sx += x;
            sy += vmaf;
            sxx += x * x;
            sxy += x * vmaf;
        }
        let n = samples.len() as f64;
        let den = n * sxx - sx * sx;
        if den.abs() < 1e-12 {
            continue;
        }
        let k = (n * sxy - sx * sy) / den;
        let vmax = (sy - k * sx) / n;
        if !k.is_finite() || !vmax.is_finite() || k <= 0.0 {
            continue;
        }
        let curve = RateCurve { vmax, k, p };
        let sse: f64 = samples
            .iter()
            .map(|&(rate, vmaf)| {
                let d = vmaf - curve.vmaf_at(rate);
                d * d
            })
            .sum();
        if best.map_or(true, |(_, e)| sse < e) {
            best = Some((curve, sse));
        }
    }
    best.map(|(c, _)| c)
}
