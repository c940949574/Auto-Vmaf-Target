//! 配置与结果类型：SearchConfig、Meta、Row、Score、MetricSet 等。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use anyhow::{Result, bail};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// 默认 VMAF 下浮容差：实测比目标低 0.2 以内仍算达标。
pub const DEFAULT_VMAF_TOL_DOWN: f64 = 0.2;
/// 默认 VMAF 上浮容差：实测比目标高 0.4 以内直接定案，不再继续逼近。
pub const DEFAULT_VMAF_TOL_UP: f64 = 0.4;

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

    /// 带下浮容差的达标判定：VMAF 允许比目标低 `tol_down` 也算达标。
    ///
    /// 实测片段 VMAF 与全片 VMAF 有偏差、单次编码也有波动，卡死在 ±0.1 上
    /// 会白跑好几轮探测，所以达标线整体下浮一档。SSIM 仍按硬阈值判定。
    pub fn passes_with_tol(
        self,
        s: &Score,
        vmaf_threshold: f64,
        ssim_threshold: f64,
        tol_down: f64,
    ) -> bool {
        let vmaf_ok = s.vmaf >= vmaf_threshold - tol_down.max(0.0);
        match self {
            Self::Vmaf => vmaf_ok,
            Self::Ssim => s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold),
            Self::Both => vmaf_ok && s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold),
        }
    }

    /// 是否已落入命中带 `[threshold - tol_down, threshold + tol_up]`。
    ///
    /// 命中即可作为最终答案、停止继续逼近：高于目标 `tol_up` 以内说明码率已经够省，
    /// 再往下压只是在追测量波动。SSIM / Both 模式仍要求 SSIM 达标。
    pub fn is_hit(
        self,
        s: &Score,
        vmaf_threshold: f64,
        ssim_threshold: f64,
        tol_down: f64,
        tol_up: f64,
    ) -> bool {
        let in_band = s.vmaf >= vmaf_threshold - tol_down.max(0.0)
            && s.vmaf <= vmaf_threshold + tol_up.max(0.0);
        match self {
            Self::Vmaf => in_band,
            Self::Ssim => s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold),
            Self::Both => in_band && s.ssim.is_some_and(|v| v * 100.0 >= ssim_threshold),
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
    /// VMAF 下浮容差：实测 ≥ threshold - tol_down 即视为达标（默认 0.2）
    pub vmaf_tol_down: f64,
    /// VMAF 上浮容差：实测 ≤ threshold + tol_up 时直接定案，不再逼近（默认 0.4）
    pub vmaf_tol_up: f64,
    pub model: String,
    pub codec: String,
    pub preset: String,
    pub tune: String,
    pub bitrate_min: Option<u32>,
    pub bitrate_max: Option<u32>,
    pub max_iter: usize,
    /// 并行度 1~3；默认 1（最稳）。软件与硬件编码器都生效，
    /// 高端显卡实测 2~3 路并发可用。0 兼容旧配置，按 CPU 线程数推算，同样封顶 3。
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
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        out.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                c => {
                    cur.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        out.push(cur);
    }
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
