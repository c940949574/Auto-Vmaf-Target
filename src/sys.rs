//! 暂存目录与子进程封装：temp_root / new_temp_dir / new_cmd。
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


/// 自定义暂存根目录；None = 用默认位置。
static TEMP_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 设置暂存根目录（GUI/CLI 共用）。传 None 恢复默认。
pub fn set_temp_root(dir: Option<PathBuf>) {
    if let Ok(mut g) = TEMP_ROOT.lock() {
        *g = dir;
    }
}

/// 当前暂存根目录：环境变量 AVT_TEMP_DIR > set_temp_root() 设置值 >
/// <exe 所在目录>/VideoTemp > 系统 temp。
pub fn temp_root() -> PathBuf {
    if let Some(v) = std::env::var_os("AVT_TEMP_DIR") {
        let p = PathBuf::from(v);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    if let Ok(g) = TEMP_ROOT.lock() {
        if let Some(p) = g.as_ref() {
            return p.clone();
        }
    }
    #[cfg(target_os = "android")]
    if let Some(p) = crate::gui_app::android_files_dir() {
        return p.join("VideoTemp");
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("VideoTemp");
        }
    }
    std::env::temp_dir()
}

/// 在暂存根目录下建一个自动清理的临时子目录；根目录不可写时回退系统 temp。
pub fn new_temp_dir() -> Result<tempfile::TempDir> {
    let root = temp_root();
    if std::fs::create_dir_all(&root).is_ok() {
        if let Ok(d) = tempfile::Builder::new().prefix("avt_").tempdir_in(&root) {
            return Ok(d);
        }
    }
    tempfile::tempdir().context("创建临时目录失败")
}

/// 统一创建子进程：Windows GUI 没有控制台，子进程默认会闪一个控制台窗口，
/// 这里加 CREATE_NO_WINDOW 避免启动/探测/编码时狂弹窗口。
pub(crate) fn new_cmd<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}
