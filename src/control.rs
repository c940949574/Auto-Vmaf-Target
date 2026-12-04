//! 停止控制（软停/强停）、子进程登记与并发度。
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


pub(crate) fn is_cancelled(cfg: &SearchConfig) -> bool {
    cfg.cancel
        .as_ref()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(false)
        || stop_requested()
}

// ---- 停止控制：0=运行，1=软停（当前 ffmpeg 跑完再退），2=强停（kill 子进程） ----
static STOP_LEVEL: AtomicU8 = AtomicU8::new(0);

static ACTIVE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn reset_stop() {
    STOP_LEVEL.store(0, Ordering::SeqCst);
    if let Ok(mut v) = ACTIVE_PIDS.lock() { v.clear(); }
}

pub fn stop_level() -> u8 {
    STOP_LEVEL.load(Ordering::SeqCst)
}

pub fn stop_requested() -> bool {
    stop_level() > 0
}

/// spawn 子进程前的统一闸门：已请求停止就不再启动新的 ffmpeg/ffprobe。
/// 强停 kill 掉当前进程后，降级重试循环 / 下一步流程若继续 spawn，
/// 用户会看到「已杀掉」但进程又起来了，被迫反复点「立即终止」。
pub(crate) fn ensure_not_stopped() -> Result<()> {
    if stop_requested() {
        bail!("已请求停止");
    }
    Ok(())
}

fn untrack_child(pid: u32) {
    if let Ok(mut v) = ACTIVE_PIDS.lock() { v.retain(|p| *p != pid); }
}

/// 构造时注册 PID，离开作用域自动注销，异常路径也不会留下僵尸记录
pub(crate) struct PidGuard(u32);

impl PidGuard {
    pub(crate) fn new(child: &std::process::Child) -> Self {
        let pid = child.id();
        if let Ok(mut v) = ACTIVE_PIDS.lock() { v.push(pid); }
        Self(pid)
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) { untrack_child(self.0); }
}

/// 请求停止。hard=false 软停；hard=true 立即 kill 所有活跃 ffmpeg。
/// 返回当前级别（0/1/2）。
pub fn request_stop(hard: bool) -> u8 {
    let want = if hard { 2 } else { 1 };
    let cur = STOP_LEVEL.load(Ordering::SeqCst);
    if want > cur { STOP_LEVEL.store(want, Ordering::SeqCst); }
    let cur = STOP_LEVEL.load(Ordering::SeqCst);
    if cur >= 2 {
        let pids: Vec<u32> = ACTIVE_PIDS.lock().map(|v| v.clone()).unwrap_or_default();
        for pid in pids {
            #[cfg(windows)]
            let _ = crate::new_cmd("taskkill").args(["/PID", &pid.to_string(), "/F", "/T"]).output();
            #[cfg(not(windows))]
            let _ = crate::new_cmd("kill").args(["-9", &pid.to_string()]).output();
        }
    }
    cur
}

pub fn auto_parallel() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 4).clamp(1, 4))
        .unwrap_or(1)
}

pub fn effective_parallel(cfg: &SearchConfig) -> usize {
    let is_sw = matches!(encoder_kind_of(&cfg.codec), EncoderKind::Software);
    if !is_sw {
        return 1;
    }
    if cfg.parallel == 0 {
        auto_parallel()
    } else {
        cfg.parallel.clamp(1, 16)
    }
}
