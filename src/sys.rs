//! 暂存目录与子进程封装：temp_root / new_temp_dir / new_cmd。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;



/// 全局 TEMP_ROOT 是进程级状态，并行测试会互相踩；所有改它的测试都先拿这把锁。
#[cfg(test)]
pub(crate) static TEMP_ROOT_LOCK: Mutex<()> = Mutex::new(());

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

/// 孤儿暂存目录的最短保留时间：比这更旧的 `avt_*` 目录视为进程异常退出留下的。
pub const STALE_TEMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// 清理暂存根目录下过期的 `avt_*` 孤儿目录，返回删除数量。
///
/// 正常退出时 TempDir 会自己删；进程被强杀、崩溃或断电才会留下。
/// 只处理 `avt_` 前缀的目录（`new_temp_dir` 的命名），不碰其它文件/目录；
/// 删除失败静默跳过——清理不该阻塞启动。
pub fn clean_stale_temp_dirs(max_age: std::time::Duration) -> usize {
    let root = temp_root();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("avt_") || !path.is_dir() {
            continue;
        }
        let old_enough = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|age| age >= max_age)
            .unwrap_or(false);
        if old_enough && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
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

#[cfg(test)]
mod tests {
    use super::*;

    struct RootGuard;
    impl Drop for RootGuard {
        fn drop(&mut self) {
            set_temp_root(None);
        }
    }



    fn sandbox(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "avt_clean_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        set_temp_root(Some(base.clone()));
        base
    }

    #[test]
    fn test_clean_stale_temp_dirs_only_touches_avt_dirs() {
        let _lock = TEMP_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RootGuard;
        let base = sandbox("only");
        let doomed = base.join("avt_orphan");
        let keep_named = base.join("other_dir");
        std::fs::create_dir_all(&doomed).unwrap();
        std::fs::create_dir_all(&keep_named).unwrap();
        std::fs::write(doomed.join("x.part"), b"junk").unwrap();

        // 阈值为 0：所有 avt_ 目录都算过期
        let removed = clean_stale_temp_dirs(std::time::Duration::ZERO);
        assert_eq!(removed, 1, "只应删掉 avt_ 前缀目录");
        assert!(!doomed.exists(), "过期 avt_ 目录应被删除");
        assert!(keep_named.exists(), "非 avt_ 目录不能碰");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_clean_stale_temp_dirs_respects_age() {
        let _lock = TEMP_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RootGuard;
        let base = sandbox("age");
        let fresh = base.join("avt_fresh");
        std::fs::create_dir_all(&fresh).unwrap();

        // 阈值极大：刚建的目录不该被删
        let removed = clean_stale_temp_dirs(std::time::Duration::from_secs(u32::MAX as u64));
        assert_eq!(removed, 0, "未超过阈值的目录不应删除");
        assert!(fresh.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_clean_stale_temp_dirs_missing_root_is_silent() {
        let _lock = TEMP_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = RootGuard;
        set_temp_root(Some(PathBuf::from("Z:/avt_no_such_root_4f2c")));
        assert_eq!(clean_stale_temp_dirs(std::time::Duration::ZERO), 0);
    }
}
