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

#[cfg(target_os = "android")]
pub mod android_media;
pub mod audio;
pub mod docs;
pub mod gui_app;
pub use docs::{DOC_NAMES, EncoderDoc, encoder_doc};

pub const FFMPEG_CANDIDATES: &[&str] = &[
    r"E:\AI-models\ffmpeg-v1\ffmpeg-master-latest-win64-gpl-shared\bin\ffmpeg.exe",
    r"E:\AI-models\_installers\_ffmpeg\ffmpeg-9.1-full_build\bin\ffmpeg.exe",
];

const HW_BACKENDS: &[&str] = &[
    "nvenc",
    "qsv",
    "amf",
    "vaapi",
    "videotoolbox",
    "mf",
    "vulkan",
    "d3d12va",
];
const HW_CODECS: &[&str] = &["av1", "hevc", "h264"];

pub const MODEL_CANDIDATES: &[&str] = &[
    "vmaf_v1.0.16_3d0h",
    "vmaf_v1.0.16_5d0h",
    "vmaf_v1.0.16_3d0h_2160",
    "vmaf_v1.0.16_1d5h_2160",
    "vmaf_v0.6.1",
];

#[derive(Clone, Debug)]
pub struct Meta {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// 原片视频码率（kbps）。ffprobe 报不出时为 None，自动上限会退回分辨率阶梯最高档。
    pub bitrate_kbps: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EncoderKind {
    Hardware,
    Software,
}

#[derive(Clone, Debug)]
pub struct EncoderInfo {
    pub name: String,
    pub label: String,
    pub kind: EncoderKind,
    pub usable: bool,
    pub note: String,
}

#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub name: String,
    pub usable: bool,
    pub note: String,
}

/// 二分判定用哪个指标。SSIM 按 ×100 折算到与 VMAF 同一 0–100 标尺。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TargetMetric {
    #[default]
    Vmaf,
    Ssim,
    /// 两个都算，取较低者（等价于两个都要达标）
    Both,
}

impl TargetMetric {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vmaf => "VMAF",
            Self::Ssim => "SSIM×100",
            Self::Both => "VMAF+SSIM 同时",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "vmaf" => Some(Self::Vmaf),
            "ssim" => Some(Self::Ssim),
            "both" | "all" | "min" => Some(Self::Both),
            _ => None,
        }
    }

    /// 该目标是否需要算 SSIM
    pub fn needs_ssim(self) -> bool {
        !matches!(self, Self::Vmaf)
    }

    /// 该目标是否用到 VMAF 阈值
    pub fn needs_vmaf(self) -> bool {
        !matches!(self, Self::Ssim)
    }

    /// 参与判定的分数（0–100）。SSIM 缺失时返回 None。
    pub fn score(self, s: &Score) -> Option<f64> {
        match self {
            Self::Vmaf => Some(s.vmaf),
            Self::Ssim => s.ssim.map(|v| v * 100.0),
            Self::Both => s.ssim.map(|v| s.vmaf.min(v * 100.0)),
        }
    }

    /// 单阈值判定（兼容旧调用：两个指标共用同一个阈值）
    pub fn passes(self, s: &Score, threshold: f64) -> bool {
        self.passes_with(s, threshold, threshold)
    }

    /// 双阈值判定：VMAF 与 SSIM×100 各有自己的达标线。
    /// - Vmaf → 只看 vmaf_threshold
    /// - Ssim → 只看 ssim_threshold
    /// - Both → 两个都必须达标（不是取较低者比同一个阈值）
    pub fn passes_with(self, s: &Score, vmaf_threshold: f64, ssim_threshold: f64) -> bool {
        match self {
            Self::Vmaf => s.vmaf >= vmaf_threshold,
            Self::Ssim => s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold),
            Self::Both => {
                s.vmaf >= vmaf_threshold && s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold)
            }
        }
    }

    /// UI 提示：阈值的含义
    pub fn threshold_hint(self) -> &'static str {
        match self {
            Self::Vmaf => "VMAF 0–100",
            Self::Ssim => "SSIM×100（0.9500 记作 95）",
            Self::Both => "VMAF 与 SSIM×100 各有独立阈值，两个都要达标",
        }
    }
}

/// 随机片段采样：把可用时间轴分层，每层内用固定种子取一个起点。
/// 同一 seed / 段数 / 片段长度 / 视频时长 → 起点完全一致，可复现。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RandomClips {
    pub count: usize,
    pub seed: u64,
}

impl RandomClips {
    pub fn new(count: usize, seed: u64) -> Self {
        Self {
            count: count.max(1),
            seed,
        }
    }
}

/// splitmix64：只用来生成采样起点，避免为一点随机数引入额外依赖。
fn splitmix64(state: &mut u64) -> u64 {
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
fn probe_offset(kbps: u32) -> u32 {
    let step = bitrate_step_kbps(kbps);
    let pct = (kbps as f64 * 0.03).ceil() as u32;
    ((pct + step - 1) / step * step).max(step)
}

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

#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub input: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub at: Vec<String>,
    pub center: bool,
    pub clip: f64,
    /// VMAF 达标线（0–100）
    pub threshold: f64,
    /// SSIM 达标线，按 SSIM×100 计（默认 95 = 0.9500）
    pub ssim_threshold: f64,
    pub model: String,
    pub codec: String,
    pub preset: String,
    pub tune: String,
    pub bitrate_min: Option<u32>,
    pub bitrate_max: Option<u32>,
    pub max_iter: usize,
    /// 并行度；0 = 自动。仅软件编码器生效，硬件编码固定串行。
    pub parallel: usize,
    /// 附加质量指标（只记录，不参与二分判断）；构建不支持时由 detect_metrics 过滤
    pub metrics: MetricSet,
    /// 二分判定用哪个指标（VMAF / SSIM / 两者取低）
    pub target: TargetMetric,
    /// 片段测量抽样：每 N 帧比 1 帧（1 = 逐帧）；影响所测 VMAF 数值，默认 1
    pub clip_skip: u32,
    /// 全片测量起始时间（秒）；None / Some(0) = 从头开始
    pub full_measure_start: Option<f64>,
    /// 全片测量时长上限（秒）；None = 整片全测，Some(600) = 只取前 10 分钟
    pub full_measure_sec: Option<f64>,
    /// 随机片段采样；设置后忽略 `at` / `center`
    pub random: Option<RandomClips>,
    /// 自定义 ffmpeg 参数（原样追加到编码命令的 tuning/rc 之后，可覆盖默认编码参数）
    pub ffmpeg_extra: Vec<String>,
    /// 用率失真曲线拟合法搜索（分散探 3 点→拟合→解析求码率），而非逐次二分
    pub use_curve: bool,
    /// 外部取消标志
    pub cancel: Option<Arc<AtomicBool>>,
}

/// 把用户输入的字符串拆成 ffmpeg 参数列表，支持单/双引号包裹含空格的值。
/// 例：`-x264-params "keyint=30:min-keyint=30" -rc-lookahead 20`
/// 拆成 ["-x264-params", "keyint=30:min-keyint=30", "-rc-lookahead", "20"]
pub fn split_ffmpeg_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in s.chars() {
        match quote {
            Some(q) => {
                if ch == q { quote = None; }
                else { cur.push(ch); }
            }
            None => match ch {
                '\'' | '"' => { quote = Some(ch); started = true; }
                c if c.is_whitespace() => {
                    if started { out.push(std::mem::take(&mut cur)); started = false; }
                }
                c => { cur.push(c); started = true; }
            },
        }
    }
    if started { out.push(cur); }
    out
}

impl SearchConfig {
    /// 参数边界校验。CLI 没有 GUI 的控件约束，越界值必须在这里拦下，
    /// 否则会退化成「静默降精度」或拖到 ffmpeg 才报一句看不懂的错。
    pub fn validate(&self) -> Result<()> {
        if !self.clip.is_finite() || self.clip < 1.0 {
            bail!("片段长度必须是 ≥1 的有限秒数（当前 {}）", self.clip);
        }
        if !self.threshold.is_finite() || !(0.0..=100.0).contains(&self.threshold) {
            bail!(
                "VMAF 目标阈值必须落在 0–100（当前 {}；当前判定指标 {}）",
                self.threshold,
                self.target.label()
            );
        }
        if !self.ssim_threshold.is_finite() || !(0.0..=100.0).contains(&self.ssim_threshold) {
            bail!(
                "SSIM 目标阈值必须落在 0–100（0.95 记作 95；当前 {}）",
                self.ssim_threshold
            );
        }
        if self.clip_skip == 0 {
            bail!("片段抽样必须是 ≥1 的帧数间隔（1 = 逐帧）");
        }
        if self.max_iter == 0 {
            bail!("--max-iter 至少为 1；0 会让搜索退化成只做粗扫");
        }
        if self.codec.trim().is_empty() {
            bail!("编码器名不能为空");
        }
        if self.model.trim().is_empty() {
            bail!("VMAF 模型名不能为空");
        }
        match (self.bitrate_min, self.bitrate_max) {
            (Some(0), _) => bail!("码率下限不能为 0"),
            (_, Some(0)) => bail!("码率上限不能为 0；想用自动上限（原片 75%）就不要传这个参数"),
            (Some(min), Some(max)) if min > max => {
                bail!("码率下限 {min} kbps 高于上限 {max} kbps")
            }
            _ => {}
        }
        Ok(())
    }
}

/// 采样计划：要测哪些片段、每段从哪秒开始。
pub struct SamplingPlan {
    pub times: Vec<(String, f64)>,
    /// 被剔除的片段及原因，供调用方打日志
    pub skipped: Vec<String>,
}

/// 码率搜索计划，dry-run 与真实运行共用，保证两边看到的是同一份计划。
pub struct RatePlan {
    pub rates: Vec<u32>,
    pub cap: u32,
    pub floor: u32,
}

#[derive(Debug)]
pub struct CancelledError;

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "已取消")
    }
}

impl std::error::Error for CancelledError {}

pub struct SearchOutcome {
    pub meta: Meta,
    pub rows: Vec<Row>,
    pub cancelled: bool,
}

fn is_cancelled(cfg: &SearchConfig) -> bool {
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

/// 额外质量指标开关。VMAF 是判定依据，永远计算；其余只做记录。
#[derive(Clone, Copy, Debug)]
pub struct MetricSet {
    /// XPSNR：独立的 `xpsnr` 滤镜，需要拆两路 + 第二个输出
    pub xpsnr: bool,
    /// PSNR：libvmaf 内置特征，实测几乎不增加耗时
    pub psnr: bool,
    /// SSIM：ffmpeg 的 ssim 滤镜（与命令行 `-lavfi ssim` 数值一致）。
    /// 挂在同一趟解码的并行分支上，实测几乎不增加耗时。
    pub ssim: bool,
}

impl Default for MetricSet {
    fn default() -> Self {
        Self {
            // XPSNR 要拆两路 + 第二个输出，实测 +30~40%，默认关
            xpsnr: false,
            psnr: true,
            // SSIM 只在同一趟解码里多挂一个分支，+5~10%，默认开
            ssim: true,
        }
    }
}

impl MetricSet {
    /// 不带任何附加指标
    pub const NONE: Self = Self {
        xpsnr: false,
        psnr: false,
        ssim: false,
    };

    pub fn describe(self) -> String {
        let mut parts = vec!["VMAF"];
        if self.psnr {
            parts.push("PSNR");
        }
        if self.ssim {
            parts.push("SSIM");
        }
        if self.xpsnr {
            parts.push("XPSNR");
        }
        parts.join("+")
    }
}

/// 单个码率点的测量结果。附加指标只记录，不参与二分判断。
#[derive(Clone, Copy, Debug)]
pub struct Trial {
    /// 目标码率（喂给编码器的）
    pub kbps: u32,
    /// 实际压出来的平均码率（文件大小 ÷ 片段时长）
    pub actual_kbps: u32,
    pub vmaf: f64,
    pub xpsnr: Option<f64>,
    pub psnr: Option<f64>,
    pub ssim: Option<f64>,
}

/// VMAF 与附加指标的组合得分。
#[derive(Clone, Copy, Debug)]
pub struct Score {
    pub vmaf: f64,
    /// XPSNR，按 (4·Y + U + V) / 6 加权
    pub xpsnr: Option<f64>,
    /// PSNR 平均值，按 4:1:1 的 MSE 加权还原
    pub psnr: Option<f64>,
    /// SSIM（ffmpeg ssim 滤镜的平均值）
    pub ssim: Option<f64>,
    /// 片段压完后换算出的实际码率（kbps）；0 = 未统计
    pub actual_kbps: u32,
}

impl Score {
    /// 一行日志摘要，只列出本次实际算了的指标
    pub fn summary(&self) -> String {
        let mut out = format!("VMAF {:.2}", self.vmaf);
        if let Some(x) = self.xpsnr {
            out.push_str(&format!(" | XPSNR {x:.2}"));
        }
        if let Some(p) = self.psnr {
            out.push_str(&format!(" | PSNR {p:.2}"));
        }
        if let Some(v) = self.ssim {
            out.push_str(&format!(" | SSIM {v:.4}"));
        }
        if self.actual_kbps > 0 {
            out.push_str(&format!(" | 实际 {} kbps", self.actual_kbps));
        }
        out
    }

    pub fn to_trial(self, kbps: u32) -> Trial {
        let round = |v: Option<f64>| v.map(|x| (x * 1000.0).round() / 1000.0);
        Trial {
            kbps,
            actual_kbps: self.actual_kbps,
            vmaf: (self.vmaf * 1000.0).round() / 1000.0,
            xpsnr: round(self.xpsnr),
            psnr: round(self.psnr),
            ssim: round(self.ssim),
        }
    }
}

fn fmt_opt(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{x:.3}"),
        _ => String::new(),
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub clip: usize,
    pub label: String,
    pub start: f64,
    pub end: f64,
    /// 目标码率（最终选中点，也是全片压缩要用的值）
    pub kbps: u32,
    /// 该码率下实际压出的平均码率
    pub actual_kbps: u32,
    pub model: String,
    pub vmaf: f64,
    pub xpsnr: Option<f64>,
    pub psnr: Option<f64>,
    pub ssim: Option<f64>,
    pub pass: bool,
    pub trials: Vec<Trial>,
    /// 随机片段用的 seed（0 = 手动起点/正中，未用随机）
    pub seed: u64,
}

/// CSV 字段转义：含逗号、引号、换行时加引号并把内部引号翻倍。
/// `--at` 的标签是用户原样输入，不转义会直接把列结构搞乱。
pub fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

impl Row {
    pub fn csv_header() -> &'static str {
        "clip,label,start_sec,end_sec,bitrate_kbps,actual_kbps,model,vmaf,xpsnr,psnr,ssim,pass,trials,seed"
    }

    pub fn to_csv_line(&self) -> String {
        let trials = self
            .trials
            .iter()
            .map(|t| {
                // 固定列位：目标码率/实际码率:VMAF:XPSNR:PSNR:SSIM，未启用的留空
                let rate = if t.actual_kbps > 0 {
                    format!("{}/{}", t.kbps, t.actual_kbps)
                } else {
                    t.kbps.to_string()
                };
                let mut parts = vec![
                    rate,
                    format!("{:.3}", t.vmaf),
                    fmt_opt(t.xpsnr),
                    fmt_opt(t.psnr),
                    fmt_opt(t.ssim),
                ];
                while parts.last().is_some_and(|s| s.is_empty()) {
                    parts.pop();
                }
                parts.join(":")
            })
            .collect::<Vec<_>>()
            .join(";");
        format!(
            "{},{},{:.3},{:.3},{},{},{},{:.3},{},{},{},{},{},{}",
            self.clip,
            csv_field(&self.label),
            self.start,
            self.end,
            self.kbps,
            self.actual_kbps,
            csv_field(&self.model),
            self.vmaf,
            fmt_opt(self.xpsnr),
            fmt_opt(self.psnr),
            fmt_opt(self.ssim),
            if self.pass { "yes" } else { "no" },
            csv_field(&trials),
            self.seed
        )
    }
}

#[derive(Deserialize)]
struct ProbeOut {
    streams: Vec<ProbeStream>,
    format: ProbeFormat,
}

#[derive(Deserialize)]
struct ProbeStream {
    width: u32,
    height: u32,
    #[serde(default)]
    avg_frame_rate: String,
    #[serde(default)]
    r_frame_rate: String,
    #[serde(default)]
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: String,
    #[serde(default)]
    bit_rate: Option<String>,
}

#[derive(Deserialize)]
struct VmafLog {
    pooled_metrics: HashMap<String, MetricScore>,
    #[serde(default)]
    frames: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct MetricScore {
    mean: f64,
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

fn parse_ratio(s: &str) -> Option<f64> {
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

pub fn recommend_model(width: u32, height: u32, fps: f64) -> &'static str {
    if width >= 3840 || height >= 2160 {
        "vmaf_v1.0.16_1d5h_2160"
    } else if fps >= 50.0 && width >= 1920 {
        "vmaf_v1.0.16_5d0h"
    } else {
        "vmaf_v1.0.16_3d0h"
    }
}

/// 输出文件名里的编码器短码：格式三字符 + 实现/后端三字母。
/// 例如 `libsvtav1 → AV1SVT`、`hevc_qsv → 265QSV`、`av1_d3d12va → AV1D12`。
/// 用 `-` 把码率与短码隔开，避免 `libsvtav14608k` 这种数字粘连误读。
pub fn codec_tag(name: &str) -> String {
    match name {
        "libsvtav1" => return "AV1SVT".into(),
        "libaom-av1" => return "AV1AOM".into(),
        "librav1e" => return "AV1RAV".into(),
        "libx264" => return "264X64".into(),
        "libx265" => return "265X65".into(),
        "libvpx-vp9" => return "VP9VPX".into(),
        "libvvenc" => return "266VVE".into(),
        _ => {}
    }
    let (codec, backend) = name.split_once('_').unwrap_or((name, ""));
    let c = match codec {
        "av1" => "AV1",
        "hevc" => "265",
        "h264" => "264",
        other => other,
    };
    let b = match backend {
        "nvenc" => "NVE",
        "qsv" => "QSV",
        "amf" => "AMF",
        "vaapi" => "VAA",
        "videotoolbox" => "VTB",
        "mf" => "MFD",
        "vulkan" => "VLK",
        "d3d12va" => "D12",
        other => other,
    };
    format!("{c}{b}").replace(['/', '\\', ':'], "_")
}

pub fn encoder_label(name: &str) -> String {
    match name {
        "libx264" => return "H.264 · x264 (CPU)".into(),
        "libx265" => return "HEVC · x265 (CPU)".into(),
        "libsvtav1" => return "AV1 · SVT-AV1 (CPU)".into(),
        "libaom-av1" => return "AV1 · libaom (CPU)".into(),
        "librav1e" => return "AV1 · rav1e (CPU)".into(),
        "libvpx-vp9" => return "VP9 · libvpx (CPU)".into(),
        "libvvenc" => return "H.266 · vvenc (CPU)".into(),
        _ => {}
    }
    let (codec, backend) = name.split_once('_').unwrap_or((name, ""));
    let c = match codec {
        "av1" => "AV1",
        "hevc" => "HEVC",
        "h264" => "H.264",
        other => other,
    };
    let b = match backend {
        "nvenc" => "NVIDIA NVENC",
        "qsv" => "Intel QSV",
        "amf" => "AMD AMF",
        "vaapi" => "VAAPI",
        "videotoolbox" => "VideoToolbox",
        "mf" => "MediaFoundation",
        "vulkan" => "Vulkan",
        "d3d12va" => "D3D12VA",
        other => other,
    };
    format!("{c} · {b}")
}

pub fn is_hw_encoder(name: &str) -> bool {
    HW_CODECS.iter().any(|c| name.starts_with(&format!("{c}_")))
        && HW_BACKENDS.iter().any(|b| name.ends_with(b))
}

pub const SW_ENCODERS: &[&str] = &[
    "libx264",
    "libx265",
    "libsvtav1",
    "libaom-av1",
    "librav1e",
    "libvpx-vp9",
    "libvvenc",
];

pub fn is_software_encoder(name: &str) -> bool {
    SW_ENCODERS.contains(&name)
}

pub fn encoder_kind_of(name: &str) -> EncoderKind {
    if is_software_encoder(name) {
        EncoderKind::Software
    } else {
        EncoderKind::Hardware
    }
}

/// 各编码器的默认 preset（空字符串表示该封装器不吃 preset，走自身默认）。
pub fn default_preset(codec: &str) -> &'static str {
    match codec {
        c if c.ends_with("nvenc") => "p6",
        c if c.ends_with("qsv") => "medium",
        c if c.ends_with("amf") => "quality",
        "libx264" | "libx265" => "medium",
        "libsvtav1" => "6",
        "libaom-av1" => "6",
        "librav1e" => "6",
        "libvpx-vp9" => "2",
        "libvvenc" => "medium",
        _ => "",
    }
}

/// 「最优压缩」按钮用：各编码器实测最优的 ffmpeg 追加参数。
///
/// 来源：同一素材 12 个码率点的参数扫描（见工作日志 2026-12-03）。
/// tune 走界面上的 tune 框（按钮会把 hq 改成 uhq），不在这里重复追加，
/// 否则命令行会出现两条 `-tune`，可读性差且容易被覆盖。
/// AV1：rc-lookahead / temporal-aq / tf_level / spatial-aq / aq-strength 均提升 VMAF。
/// HEVC：rc-lookahead / temporal-aq 有效；bf 0 与 tune uhq 冲突，
/// spatial-aq 和 tf_level 反而有害或报错，故用另一套。
/// 返回 None 表示该编码器没有实测结论，不应套用。
pub fn optimal_encode_params(codec: &str) -> Option<&'static str> {
    match codec {
        "av1_nvenc" => Some(
            "-rc-lookahead 24 -temporal-aq 1 -tf_level 4 -spatial-aq 1 -aq-strength 1",
        ),
        "hevc_nvenc" => Some("-rc-lookahead 24 -temporal-aq 1"),
        _ => None,
    }
}

/// 该编码器可选的 preset 取值；返回空切片表示不支持（GUI 退化成文本框）。
pub fn preset_choices(codec: &str) -> &'static [&'static str] {
    match codec {
        c if c.ends_with("nvenc") => &["p1", "p2", "p3", "p4", "p5", "p6", "p7"],
        c if c.ends_with("qsv") => &[
            "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
        ],
        c if c.ends_with("amf") => &["speed", "balanced", "quality"],
        "libx264" | "libx265" => &[
            "ultrafast",
            "superfast",
            "veryfast",
            "faster",
            "fast",
            "medium",
            "slow",
            "slower",
            "veryslow",
        ],
        "libsvtav1" => &[
            "0", "2", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13",
        ],
        "libaom-av1" => &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        "librav1e" => &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"],
        "libvpx-vp9" => &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        "libvvenc" => &["faster", "fast", "medium", "slow", "slower"],
        _ => &[],
    }
}

/// 按编码器生成 preset/tune 参数。不同封装器的选项名不一样，不能一律用 `-preset`：
/// NVENC/QSV 用 `-preset`，AMF 用 `-quality`，libaom 用 `-cpu-used`，rav1e 用 `-speed`。
pub fn tuning_args(codec: &str, preset: &str, tune: &str) -> Vec<String> {
    let p = if preset.trim().is_empty() {
        default_preset(codec)
    } else {
        preset.trim()
    };
    if p.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<String> = Vec::new();
    if codec.ends_with("nvenc") {
        let t = if tune.trim().is_empty() {
            "hq"
        } else {
            tune.trim()
        };
        v.extend(["-preset".to_string(), p.to_string()]);
        v.extend(["-tune".to_string(), t.to_string()]);
        v.extend(["-rc".to_string(), "vbr".to_string()]);
    } else if codec.ends_with("qsv") {
        v.extend(["-preset".to_string(), p.to_string()]);
    } else if codec.ends_with("amf") {
        v.extend(["-quality".to_string(), p.to_string()]);
    } else if codec == "libaom-av1" {
        v.extend(["-cpu-used".to_string(), p.to_string()]);
    } else if codec == "librav1e" {
        v.extend(["-speed".to_string(), p.to_string()]);
    } else if codec == "libvpx-vp9" {
        v.extend([
            "-deadline".to_string(),
            "good".to_string(),
            "-cpu-used".to_string(),
            p.to_string(),
        ]);
    } else if !preset_choices(codec).is_empty() {
        v.extend(["-preset".to_string(), p.to_string()]);
    }
    v
}

/// 码控参数。
///
/// `libsvtav1` 的 VBR 模式不接受 `-maxrate`，一给就报
/// `Max Bitrate only supported with CRF mode` 并拒绝打开编码器；
/// 只给目标码率时 ffmpeg 会自动进 VBR（日志里是 `BRC mode: VBR / <kbps>`）。
pub fn rate_control_args(codec: &str, kbps: u32) -> Vec<String> {
    let mut v = vec!["-b:v".to_string(), format!("{kbps}k")];
    if codec != "libsvtav1" {
        v.extend(["-maxrate".to_string(), format!("{}k", kbps * 3 / 2)]);
        v.extend(["-bufsize".to_string(), format!("{}k", kbps * 2)]);
    }
    v
}

fn run_cmd(cmd: &mut Command) -> Result<Output> {
    ensure_not_stopped()?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let child = cmd
        .spawn()
        .with_context(|| format!("无法启动命令: {cmd:?}"))?;
    let _guard = PidGuard::new(&child);
    let out = child
        .wait_with_output()
        .with_context(|| format!("等待命令结束失败: {cmd:?}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = err.lines().rev().take(15).collect::<Vec<_>>().join("\n");
        bail!("命令失败: {cmd:?}\n{tail}");
    }
    Ok(out)
}

fn run_timeout(mut cmd: Command, secs: u64) -> Option<Output> {
    if stop_requested() { return None; }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let _guard = PidGuard::new(&child);
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if start.elapsed() >= Duration::from_secs(secs) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// 探测可执行文件能否真正运行：跑一次 `-version`，成功返回首行版本串。
///
/// 「文件存在但跑不起来」（缺 DLL、架构不匹配、无执行权限、被杀软拦下）
/// 必须与「能跑但没有 libvmaf」区分开——旧实现里 `has_libvmaf` 用
/// `unwrap_or(false)`，启动失败会被当成「没有 libvmaf」静默跳过，
/// 最后误报成「找不到 ffmpeg」，用户根本不知道问题出在哪。
pub fn probe_executable(path: &Path) -> Result<String> {
    let out = crate::new_cmd(path)
        .arg("-version")
        .output()
        .with_context(|| format!("无法启动 {}", path.display()))?;
    if !out.status.success() {
        bail!("{} 启动后返回非零退出码（{}）", path.display(), out.status);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or_default().trim().to_string();
    if line.is_empty() {
        bail!("{} 启动成功但没有输出版本信息", path.display());
    }
    Ok(line)
}

pub fn has_libvmaf(ffmpeg: &Path) -> bool {
    crate::new_cmd(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("libvmaf"))
        .unwrap_or(false)
}

/// 找配套的 ffprobe：先看 ffmpeg 同目录，再查 PATH。
/// 旧实现只拼同目录、不校验是否存在，`--ffmpeg` 指向别的目录时
/// 会拖到编码阶段才报「无法启动命令」，很难定位。
fn resolve_ffprobe(ffmpeg: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let sibling = ffmpeg.with_file_name(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    which_in_path(name)
}

pub fn find_ffmpeg(explicit: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    if let Some(p) = explicit {
        if !p.is_file() {
            bail!("--ffmpeg 指向的文件不存在: {}", p.display());
        }
    }
    let mut candidates: Vec<PathBuf> = match explicit {
        Some(p) => vec![p.to_path_buf()],
        None => {
            let mut v: Vec<PathBuf> = FFMPEG_CANDIDATES.iter().map(PathBuf::from).collect();
            let exe_name = if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            };
            if let Some(p) = which_in_path(exe_name) {
                v.push(p);
            }
            v
        }
    };
    candidates.dedup();
    let mut fallback: Option<(PathBuf, PathBuf)> = None;
    let mut missing_probe: Option<PathBuf> = None;
    // 存在但跑不起来的候选，连原因一起留着，最后的报错里列出来
    let mut broken: Vec<(PathBuf, String)> = Vec::new();
    for exe in candidates {
        if !exe.is_file() {
            continue;
        }
        if let Err(e) = probe_executable(&exe) {
            broken.push((exe, format!("{e:#}")));
            continue;
        }
        let Some(probe) = resolve_ffprobe(&exe) else {
            missing_probe.get_or_insert(exe);
            continue;
        };
        if let Err(e) = probe_executable(&probe) {
            broken.push((probe, format!("{e:#}")));
            continue;
        }
        if has_libvmaf(&exe) {
            return Ok((exe, probe));
        }
        if fallback.is_none() {
            fallback = Some((exe, probe));
        }
    }
    if let Some(exe) = missing_probe {
        bail!(
            "找到 ffmpeg（{}）但同目录和 PATH 里都没有 ffprobe。\n\
             ffprobe 用来读时长、分辨率和码率，缺它无法开始。\n\
             请把 ffprobe 放到该 ffmpeg 旁边，或把含 ffprobe 的目录加进 PATH。",
            exe.display()
        );
    }
    if let Some((ff, fp)) = fallback {
        return Ok((ff, fp));
    }
    let mut msg = String::from("找不到可用的 ffmpeg。\n");
    if let Some(p) = explicit {
        msg.push_str(&format!("--ffmpeg 指定的 {} 无法使用。\n", p.display()));
    } else {
        msg.push_str("找过这些位置：\n");
        for c in FFMPEG_CANDIDATES {
            msg.push_str(&format!("  - {c}\n"));
        }
        msg.push_str("  - PATH\n");
    }
    if !broken.is_empty() {
        msg.push_str("以下文件存在但无法运行：\n");
        for (p, why) in &broken {
            msg.push_str(&format!("  - {}: {why}\n", p.display()));
        }
    }
    msg.push_str(
        "请把含 ffmpeg 与 ffprobe 的目录加进 PATH，或用 --ffmpeg 指定 ffmpeg 的完整路径。",
    );
    bail!(msg)
}

/// 启动预检结果：只做检查、不失败，供 GUI/CLI 在真正开工前展示环境状态。
#[derive(Debug, Clone, Default)]
pub struct Preflight {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub ffmpeg_version: String,
    pub ffprobe_version: String,
    /// ffmpeg 是否带 libvmaf 滤镜；没有则只能跑 PSNR/SSIM。
    pub libvmaf: bool,
    /// 环境问题（找不到/跑不起来）；None = 一切就绪。
    pub error: Option<String>,
}

impl Preflight {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

/// 环境预检：定位 ffmpeg/ffprobe、确认两者都能真正运行、查 libvmaf。
pub fn preflight(explicit: Option<&Path>) -> Preflight {
    match find_ffmpeg(explicit) {
        Ok((ff, fp)) => {
            let libvmaf = has_libvmaf(&ff);
            Preflight {
                ffmpeg_version: version_line(&ff),
                ffprobe_version: version_line(&fp),
                ffmpeg: Some(ff),
                ffprobe: Some(fp),
                libvmaf,
                error: None,
            }
        }
        Err(e) => Preflight {
            error: Some(format!("{e:#}")),
            ..Default::default()
        },
    }
}

pub fn version_line(ffmpeg: &Path) -> String {
    probe_executable(ffmpeg).unwrap_or_default()
}

pub fn probe_video(ffprobe: &Path, src: &Path) -> Result<Meta> {
    let out = run_cmd(
        crate::new_cmd(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,r_frame_rate,avg_frame_rate,bit_rate:format=duration,bit_rate",
                "-of",
                "json",
            ])
            .arg(src),
    )?;
    let text = String::from_utf8_lossy(&out.stdout);
    let data: ProbeOut = serde_json::from_str(&text).context("ffprobe JSON 解析失败")?;
    let st = data
        .streams
        .first()
        .ok_or_else(|| anyhow!("视频没有视频流"))?;
    let rate = if !st.avg_frame_rate.is_empty() && st.avg_frame_rate != "0/0" {
        &st.avg_frame_rate
    } else {
        &st.r_frame_rate
    };
    let fps = parse_ratio(rate).unwrap_or(30.0);
    let duration: f64 = data.format.duration.parse().context("视频时长解析失败")?;
    if duration <= 0.0 {
        bail!("视频时长无效");
    }

    // 原片码率：视频流 → 容器 → 文件大小÷时长，逐级回退。
    // 视频流优先，因为容器码率含音轨和封装开销，多音轨素材能差出几十个百分点。
    let parsed = |s: &Option<String>| {
        s.as_deref()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
    };
    let from_size = fs::metadata(src)
        .ok()
        .map(|m| (m.len() as f64 * 8.0 / duration) as u64)
        .filter(|v| *v > 0);
    let bitrate_kbps = parsed(&st.bit_rate)
        .or_else(|| parsed(&data.format.bit_rate))
        .or(from_size)
        .map(|bps| (bps / 1000).max(1) as u32);

    Ok(Meta {
        duration,
        width: st.width,
        height: st.height,
        fps,
        bitrate_kbps,
    })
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
            if let Some(k) = kind {
                if !names.iter().any(|(n, _)| n == name) {
                    names.push((name.to_string(), k));
                }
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
                if stop_requested() { return Err(e); }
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
fn parse_xpsnr(path: &Path) -> Option<f64> {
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
fn parse_ssim(path: &Path) -> Option<f64> {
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
fn combine_psnr(y: Option<f64>, u: Option<f64>, v: Option<f64>) -> Option<f64> {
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

/// 整片压缩 + 全片测量的结果。
#[derive(Clone, Debug)]
pub struct FullReport {
    pub source: PathBuf,
    pub output: PathBuf,
    /// 使用的目标码率
    pub kbps: u32,
    /// 输出文件换算出的实际平均码率
    pub actual_kbps: u32,
    pub out_bytes: u64,
    pub duration: f64,
    /// 测量时每多少帧取 1 帧
    pub skip: u32,
    /// 实际参与比较的帧数
    pub frames: usize,
    pub score: Score,
}

impl FullReport {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "整片 {} kbps（实际 {} kbps，{:.1} MB）{}",
            self.kbps,
            self.actual_kbps,
            self.out_bytes as f64 / 1_048_576.0,
            self.score.summary()
        );
        s.push_str(&format!(
            " | 每 {} 帧取 1，共比较 {} 帧",
            self.skip, self.frames
        ));
        s
    }
}

/// 整片输出路径（指定目录）：`<原名>_<短码>-<码率>.mkv`。
/// 重名自动加序号，绝不覆盖已有文件。
pub fn default_full_output_in(dir: &Path, src: &Path, codec: &str, kbps: u32) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let tag = codec_tag(codec);
    let mut cand = dir.join(format!("{stem}_{tag}-{kbps}.mkv"));
    let mut n = 2;
    while cand.exists() {
        cand = dir.join(format!("{stem}_{tag}-{kbps}-{n}.mkv"));
        n += 1;
    }
    cand
}

/// 默认整片输出路径：源文件同目录，`<原名>_<短码>-<码率>.mkv`。
pub fn default_full_output(src: &Path, codec: &str, kbps: u32) -> PathBuf {
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    default_full_output_in(dir, src, codec, kbps)
}

/// 读成品的视频流 / 音频流实际码率（kbps）。流里没有 bit_rate 时返回 None。
pub fn probe_av_kbps(ffprobe: &Path, path: &Path) -> (Option<u32>, Option<u32>) {
    let stream_rate = |sel: &str| -> Option<u32> {
        let out = crate::new_cmd(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                sel,
                "-show_entries",
                "stream=bit_rate",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .next()
            .map(|b| (b / 1000) as u32)
    };

    // MKV/WebM 不一定在 stream.bit_rate 里写值（ffprobe 返回 N/A），
    // 此时按 packet 字节数 / 时长统计，只读容器不解码，分钟级片子不到 1 秒。
    let packet_rate = |sel: &str, dur: f64| -> Option<u32> {
        let out = crate::new_cmd(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                sel,
                "-show_entries",
                "packet=size",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .ok()?;
        let bytes: u64 = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .sum();
        if bytes > 0 && dur > 0.0 {
            Some((bytes as f64 * 8.0 / dur / 1000.0).round() as u32)
        } else {
            None
        }
    };

    let v = stream_rate("v:0");
    let a = stream_rate("a:0");
    if v.is_some() && a.is_some() {
        return (v, a);
    }
    let dur_out = crate::new_cmd(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok();
    let dur = dur_out.and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|s| s.trim().parse::<f64>().ok())
            .next()
    });
    let Some(dur) = dur else {
        return (v, a);
    };
    (
        v.or_else(|| packet_rate("v:0", dur)),
        a.or_else(|| packet_rate("a:0", dur)),
    )
}

/// 从输出文件名读回目标码率，供全片测量复用。
/// 新格式 `<短码>-<码率>[_OP<a>][-n]`；兼容旧格式 `<编码器>_<码率>k[-n]`。
/// 末尾的重名序号 `-2` 用「至少 25 kbps」过滤掉，不会被误读成码率。
pub fn kbps_from_output_name(p: &Path) -> Option<u32> {
    let stem = p.file_stem()?.to_string_lossy().to_string();
    let parts: Vec<&str> = stem.rsplit('_').collect();
    for part in parts.iter().take(2).filter(|s| s.contains('-')) {
        for tok in part.split('-') {
            if let Ok(v) = tok.parse::<u32>() {
                if v >= MIN_BITRATE_STEP_KBPS {
                    return Some(v);
                }
            }
        }
    }
    for part in parts.iter().take(2) {
        let head = part.split('-').next().unwrap_or("");
        if let Some(v) = head.strip_suffix('k').and_then(|s| s.parse::<u32>().ok()) {
            return Some(v);
        }
    }
    None
}

/// ffmpeg `-progress pipe:1` 的一次进度快照。
/// `kbps` 取 ffmpeg 的 `bitrate` 字段；`N/A` 时用 `total_size / out_time` 反推。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EncodeProgress {
    pub pct: f32,
    pub kbps: Option<u32>,
    pub speed: Option<f64>,
}

/// 解析一个 `-progress` 输出块（以 `progress=` 行结束）。
pub fn parse_ffmpeg_progress(block: &str, duration: f64) -> Option<EncodeProgress> {
    let mut time_us = 0u64;
    let mut total_size = 0u64;
    let mut bitrate = None;
    let mut speed = None;
    let mut saw_progress = false;
    for line in block.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k {
            "out_time_us" => time_us = v.parse().unwrap_or(0),
            "total_size" => total_size = v.parse().unwrap_or(0),
            "bitrate" if v != "N/A" => {
                bitrate = v
                    .strip_suffix("kbits/s")
                    .map(str::trim)
                    .and_then(|s| s.parse::<f64>().ok());
            }
            "speed" if v != "N/A" => {
                speed = v.trim_end_matches('x').trim().parse::<f64>().ok();
            }
            "progress" => saw_progress = true,
            _ => {}
        }
    }
    if !saw_progress {
        return None;
    }
    let kbps = bitrate.map(|b| b.round() as u32).or_else(|| {
        let secs = time_us as f64 / 1_000_000.0;
        if secs > 0.0 && total_size > 0 {
            Some(((total_size as f64 * 8.0 / secs) / 1000.0).round() as u32)
        } else {
            None
        }
    });
    let pct = if duration > 0.0 {
        (time_us as f64 / 1_000_000.0 / duration).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some(EncodeProgress {
        pct: pct as f32,
        kbps,
        speed,
    })
}

/// 跑 ffmpeg 并逐块转发进度；失败时带 stderr 尾部。
fn run_encode_with_progress(
    cmd: &mut Command,
    duration: f64,
    progress: &dyn Fn(EncodeProgress),
) -> Result<()> {
    ensure_not_stopped()?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().context("无法启动 ffmpeg")?;
    let _guard = PidGuard::new(&child);
    let stderr = child.stderr.take().context("无法读取 ffmpeg 错误输出")?;
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });
    let stdout = child.stdout.take().context("无法读取 ffmpeg 进度")?;
    let mut block = String::new();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        block.push_str(&line);
        block.push('\n');
        if line.starts_with("progress=") {
            if let Some(p) = parse_ffmpeg_progress(&block, duration) {
                progress(p);
            }
            block.clear();
        }
    }
    let status = child.wait().context("等待 ffmpeg 结束失败")?;
    let err_text = err_thread.join().unwrap_or_default();
    if !status.success() {
        let tail: String = err_text
            .chars()
            .rev()
            .take(600)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        bail!("ffmpeg 退出码 {status}：{}", tail.trim());
    }
    Ok(())
}

/// 整片压缩：视频按给定码率重编，音频直接 copy。
pub fn encode_full(
    cfg: &SearchConfig,
    kbps: u32,
    out: &Path,
    log: &dyn Fn(&str),
    progress: &dyn Fn(EncodeProgress),
) -> Result<()> {
    let duration = probe_video(&cfg.ffprobe, &cfg.input)
        .map(|m| m.duration)
        .unwrap_or(0.0);
    let tuning = tuning_args(&cfg.codec, &cfg.preset, &cfg.tune);
    let no_tuning: Vec<String> = Vec::new();
    let rc_full = rate_control_args(&cfg.codec, kbps);
    let rc_bare = vec!["-b:v".to_string(), format!("{kbps}k")];
    // Windows 资源管理器读 MKV 的 BPS 标签显示“总比特率”；默认不写就显示 0。
    // 画面码率用目标值，音轨是 stream copy，用输入音轨实测值。
    let (_, audio_kbps) = probe_av_kbps(&cfg.ffprobe, &cfg.input);

    let build = |tuning: &[String], rc: &[String]| {
        let mut cmd = crate::new_cmd(&cfg.ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-nostdin")
            .arg("-loglevel")
            .arg("error")
            .arg("-progress")
            .arg("pipe:1")
            .arg("-nostats")
            .arg("-i")
            .arg(&cfg.input)
            .arg("-fflags")
            .arg("+bitexact")
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg("0:a?")
            .arg("-c:v")
            .arg(&cfg.codec);
        cmd.args(tuning);
        cmd.args(rc);
        // 同上：自定义参数可覆盖默认编码参数，不动后续封装/元数据
        cmd.args(&cfg.ffmpeg_extra);
        cmd.arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-c:a")
            .arg("copy")
            .arg("-metadata:s:v:0")
            .arg(format!("BPS={}", kbps.saturating_mul(1000)));
        if let Some(a) = audio_kbps {
            cmd.arg("-metadata:s:a:0").arg(format!("BPS={}", a.saturating_mul(1000)));
        }
        cmd.arg("-y").arg(out);
        cmd
    };

    // 和 encode_clip 一样的降级顺序，避免某个封装器不认参数就整片失败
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
        // 降级重试时进度从头来，避免上一次尝试的 100% 留在界面上
        progress(EncodeProgress::default());
        let mut cmd = build(t, rc);
        match run_encode_with_progress(&mut cmd, duration, progress) {
            Ok(_) => {
                progress(EncodeProgress {
                    pct: 1.0,
                    ..EncodeProgress::default()
                });
                log(&format!("整片输出 -> {}", out.display()));
                return Ok(());
            }
            Err(e) => {
                if stop_requested() { return Err(e); }
                last_err = Some(e)
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("整片压缩失败：没有可用的参数组合")))
}

/// 用给定码率把整片压一遍，再对整片做 VMAF/PSNR 测量。
/// `skip > 1` 时测量阶段每 skip 帧只取 1 帧（默认 10）。
pub fn full_verify(
    cfg: &SearchConfig,
    kbps: u32,
    out: &Path,
    skip: u32,
    log: &dyn Fn(&str),
) -> Result<FullReport> {
    if !cfg.input.is_file() {
        bail!("输入文件不存在: {}", cfg.input.display());
    }
    if out.exists() {
        bail!("输出路径已存在，拒绝覆盖: {}", out.display());
    }
    let meta = probe_video(&cfg.ffprobe, &cfg.input)?;
    log(&format!(
        "整片压缩：{} @ {} kbps，时长 {}",
        cfg.codec,
        kbps,
        fmt_time(meta.duration)
    ));
    encode_full(cfg, kbps, out, log, &|p| {
        let speed = p.speed.map(|s| format!(" · {s:.1}x")).unwrap_or_default();
        match p.kbps {
            Some(k) => log(&format!(
                "整片压缩 {:.0}% · {k} kbps{speed}",
                p.pct * 100.0
            )),
            None => log(&format!("整片压缩 {:.0}%{speed}", p.pct * 100.0)),
        }
    })?;
    full_measure_only(cfg, out, Some(kbps), skip, log)
}

/// 只做整片测量：对已存在的整片成品算 VMAF/PSNR（默认每 10 帧取 1 帧）。
/// `kbps` 为 `None` 时按成品文件大小 / 时长反推实际平均码率当作目标码率。
pub fn full_measure_only(
    cfg: &SearchConfig,
    out: &Path,
    kbps: Option<u32>,
    skip: u32,
    log: &dyn Fn(&str),
) -> Result<FullReport> {
    if !cfg.input.is_file() {
        bail!("参考原片不存在: {}", cfg.input.display());
    }
    if !out.is_file() {
        bail!("待测量文件不存在: {}", out.display());
    }
    // 用成品自身的时长/帧率算实际码率：压缩过程被截断时也能对得上
    let meta = probe_video(&cfg.ffprobe, out).or_else(|_| probe_video(&cfg.ffprobe, &cfg.input))?;
    let out_bytes = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    let actual_kbps = if meta.duration > 0.0 {
        ((out_bytes as f64 * 8.0 / meta.duration) / 1000.0).round() as u32
    } else {
        0
    };
    let kbps = kbps.unwrap_or(actual_kbps);
    let start = cfg.full_measure_start.unwrap_or(0.0).max(0.0);
    let limit = cfg.full_measure_sec.unwrap_or(FULL_MEASURE_MAX_SECONDS);
    // 时长上限从 start 之后算：从第 N 秒开始最多再测 limit 秒，且不超过片尾
    let avail = (meta.duration - start).max(0.0);
    let measure_sec = clamp_measure_sec(avail, Some(limit));
    log(&format!(
        "全片测量：{}（{:.1} MB，实际平均 {} kbps，每 {} 帧取 1 帧，从第 {:.0}s 起测 {:.0}s / 全长 {:.0}s）…",
        out.display(),
        out_bytes as f64 / 1_048_576.0,
        actual_kbps,
        skip.max(1),
        start,
        measure_sec,
        meta.duration
    ));

    let work = new_temp_dir()?;
    // 全片测量固定算 PSNR，其余跟随开关；XPSNR 整片代价较高，默认不开
    let metrics = MetricSet {
        xpsnr: false,
        psnr: true,
        ssim: cfg.metrics.ssim,
    };
    let measure_limit = if limit > 0.0 { Some(limit) } else { None };
    let measure_start = if start > 0.0 { Some(start) } else { None };
    let (score, frames) = measure_full(
        &cfg.ffmpeg,
        &cfg.input,
        out,
        meta.fps,
        work.path(),
        "full",
        &cfg.model,
        metrics,
        skip,
        measure_limit,
        measure_start,
    )?;
    log(&format!("全片得分：{}（{} 帧）", score.summary(), frames));
    Ok(FullReport {
        source: cfg.input.clone(),
        output: out.to_path_buf(),
        kbps,
        actual_kbps,
        out_bytes,
        duration: meta.duration,
        skip: skip.max(1),
        frames,
        score,
    })
}

/// 一次解码同时算 VMAF 和选定的附加指标（片段用，逐帧或按 skip 抽样比较）。
#[allow(clippy::too_many_arguments)]
pub fn measure_quality(
    ffmpeg: &Path,
    ref_clip: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
) -> Result<Score> {
    measure_impl(
        ffmpeg,
        ref_clip,
        enc,
        fps,
        work,
        tag,
        model,
        metrics,
        skip.max(1),
        None,
        None,
    )
    .map(|(s, _)| s)
}

/// 全片测量默认时长上限 600 秒（10 分钟）：长片全量比较太慢，取开头 10 分钟足够代表整体质量。
/// 用户可通过 SearchConfig::full_measure_sec 覆盖（GUI/CLI 均可设 0 = 整片全测）。
pub const FULL_MEASURE_MAX_SECONDS: f64 = 600.0;

/// 按用户设置的时长上限算出实际测量秒数。
/// `limit <= 0.0` 或 `None` 表示不限时长（取原长）；上限大于原长时也取原长。
fn clamp_measure_sec(duration: f64, limit: Option<f64>) -> f64 {
    match limit {
        Some(s) if s > 0.0 => duration.min(s),
        _ => duration,
    }
}

/// 整片测量：`skip > 1` 时每 skip 帧只取 1 帧比较，返回 (得分, 实际比较帧数)。
/// `max_seconds = None` 表示整片全测；`start_seconds` 为起始时间（None/0 = 从头）。
#[allow(clippy::too_many_arguments)]
pub fn measure_full(
    ffmpeg: &Path,
    src: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
    max_seconds: Option<f64>,
    start_seconds: Option<f64>,
) -> Result<(Score, usize)> {
    measure_impl(
        ffmpeg,
        src,
        enc,
        fps,
        work,
        tag,
        model,
        metrics,
        skip.max(1),
        max_seconds,
        start_seconds,
    )
}

#[allow(clippy::too_many_arguments)]
fn measure_impl(
    ffmpeg: &Path,
    ref_clip: &Path,
    enc: &Path,
    fps: f64,
    work: &Path,
    tag: &str,
    model: &str,
    metrics: MetricSet,
    skip: u32,
    max_seconds: Option<f64>,
    start_seconds: Option<f64>,
) -> Result<(Score, usize)> {
    let log_name = format!("vmaf_{tag}.json");
    let x_name = format!("xpsnr_{tag}.log");
    let s_name = format!("ssim_{tag}.log");
    let log_path = work.join(&log_name);
    let x_path = work.join(&x_name);
    let s_path = work.join(&s_name);
    for p in [&log_path, &x_path, &s_path] {
        let _ = fs::remove_file(p);
    }

    // PSNR 走 libvmaf 的特征提取器，和 VMAF 共用一次解码
    let mut vmaf = format!("libvmaf=model=version={model}");
    if metrics.psnr {
        vmaf.push_str(":feature=name=psnr");
    }
    vmaf.push_str(&format!(":log_fmt=json:log_path={log_name}"));

    // XPSNR / SSIM 用 ffmpeg 自己的滤镜，靠 split 挂成并行分支，
    // 仍然只解码一次；每个分支一个输出，全部 map 到 null。
    let mut extra: Vec<(String, String)> = Vec::new();
    if metrics.xpsnr {
        extra.push((format!("xpsnr=stats_file={x_name}"), "x".into()));
    }
    if metrics.ssim {
        extra.push((format!("ssim=stats_file={s_name}"), "s".into()));
    }
    let n = extra.len() + 1;
    let dlabels: Vec<String> = (0..n).map(|i| format!("d{i}")).collect();
    let rlabels: Vec<String> = (0..n).map(|i| format!("r{i}")).collect();
    // skip > 1 时先抽帧再比较：10 分钟 60fps 全帧比一遍太慢，默认每 10 帧取 1 帧
    let decimate = if skip > 1 {
        format!(",select='not(mod(n\\,{skip}))',setpts=N/FRAME_RATE/TB")
    } else {
        String::new()
    };
    let prep = |input: &str, outs: &[String]| {
        let base = format!("[{input}]setpts=PTS-STARTPTS,fps={fps:.6},format=yuv420p{decimate}");
        if outs.len() == 1 {
            format!("{base}[{}]", outs[0])
        } else {
            let tags: String = outs.iter().map(|l| format!("[{l}]")).collect();
            format!("{base},split={}{tags}", outs.len())
        }
    };

    let mut graph = format!("{};{}", prep("0:v", &dlabels), prep("1:v", &rlabels));
    graph.push_str(&format!(";[{}][{}]{vmaf}[v]", dlabels[0], rlabels[0]));
    for (i, (f, label)) in extra.iter().enumerate() {
        graph.push_str(&format!(
            ";[{}][{}]{f}[{label}]",
            dlabels[i + 1],
            rlabels[i + 1]
        ));
    }

    let mut cmd = crate::new_cmd(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("error");
    // 起始时间与时长上限对两个输入都要施加，避免一边先读完导致帧对不齐。
    // -ss 放在 -i 前（输入级 seek，快）；setpts=PTS-STARTPTS 会把两边时间戳都归零。
    if let Some(sec) = start_seconds.filter(|s| *s > 0.0) {
        cmd.arg("-ss").arg(format!("{sec:.3}"));
    }
    if let Some(sec) = max_seconds {
        cmd.arg("-t").arg(format!("{sec:.3}"));
    }
    cmd.arg("-i")
        .arg(enc);
    if let Some(sec) = start_seconds.filter(|s| *s > 0.0) {
        cmd.arg("-ss").arg(format!("{sec:.3}"));
    }
    if let Some(sec) = max_seconds {
        cmd.arg("-t").arg(format!("{sec:.3}"));
    }
    cmd.arg("-i")
        .arg(ref_clip)
        .arg("-filter_complex")
        .arg(&graph)
        .arg("-map")
        .arg("[v]");
    for (_, label) in &extra {
        cmd.arg("-map").arg(format!("[{label}]"));
    }
    cmd.arg("-an")
        .arg("-f")
        .arg("null")
        .arg("-")
        .current_dir(work);
    run_cmd(&mut cmd)?;

    let text = fs::read_to_string(&log_path).context("libvmaf 未生成日志")?;
    let log: VmafLog = serde_json::from_str(&text).context("VMAF JSON 解析失败")?;
    let pick = |key: &str| {
        log.pooled_metrics
            .get(key)
            .map(|m| m.mean)
            .filter(|v| v.is_finite())
    };
    let vmaf_score = pick("vmaf").context("libvmaf 未输出 vmaf 分数")?;
    let psnr = if metrics.psnr {
        combine_psnr(pick("psnr_y"), pick("psnr_cb"), pick("psnr_cr"))
    } else {
        None
    };
    let ssim = if metrics.ssim {
        parse_ssim(&s_path)
    } else {
        None
    };
    let xpsnr = if metrics.xpsnr {
        parse_xpsnr(&x_path)
    } else {
        None
    };
    let frames = log.frames.len();
    Ok((
        Score {
            vmaf: vmaf_score,
            xpsnr,
            psnr,
            ssim,
            actual_kbps: 0,
        },
        frames,
    ))
}

/// 编码产物的实际平均码率（kbps）：文件大小 ÷ 片段秒数。
/// 片段时长用切片段时的时长，误差在 ±1 帧，足够看清编码器有没有偏离目标码率。
/// 用「文件大小 / 实际时长」算实际码率。
/// 时长优先用 ffprobe 读编码文件真实值；探测失败回退到传入的名义时长。
/// 不能只用 cfg.clip：片长不足时 effective_clip 会缩短片段，名义时长偏大 → 码率被低估。
fn clip_actual_kbps(path: &Path, seconds: f64, ffprobe: Option<&Path>) -> u32 {
    if !(seconds > 0.0) {
        return 0;
    }
    let actual_sec = ffprobe
        .and_then(|p| probe_duration(p, path))
        .filter(|d| *d > 0.0)
        .unwrap_or(seconds);
    match fs::metadata(path) {
        Ok(m) => ((m.len() as f64 * 8.0 / actual_sec) / 1000.0).round() as u32,
        Err(_) => 0,
    }
}

/// 只探测媒体时长的轻量封装（ffprobe -show_entries format=duration）。
fn probe_duration(ffprobe: &Path, path: &Path) -> Option<f64> {
    let out = crate::new_cmd(ffprobe)
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok().filter(|d| *d > 0.0)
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
    use super::*;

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
