//! 编码器常量与 ffmpeg 参数：preset / tune / 码控 / 标签。
//!
//! 由 src/lib.rs 拆分而来；对外 API 通过 lib.rs 的 `pub use` 重导出。

use crate::config::EncoderKind;

/// 程序自己身边的 ffmpeg：`<exe 目录>\ffmpeg.exe` 和 `<exe 目录>\ffmpeg\ffmpeg.exe`。
///
/// 便携包是最常见的用法——把 ffmpeg 解压到程序旁边或 `ffmpeg\` 子目录，
/// 拷到任何机器都能跑，不必改 PATH、也不用每次传 `--ffmpeg`。
/// 返回顺序即查找优先级：同目录优先，其次子目录。
pub fn local_ffmpeg_candidates() -> Vec<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    else {
        return Vec::new();
    };
    vec![dir.join(name), dir.join("ffmpeg").join(name)]
}

#[cfg(test)]
mod local_ffmpeg_tests {
    use super::*;

    #[test]
    fn local_candidates_sit_beside_and_under_exe() {
        let c = local_ffmpeg_candidates();
        assert_eq!(c.len(), 2, "同目录 + 子目录各一条");
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(c[0].parent().unwrap(), dir, "第一条在 exe 同目录");
        assert_eq!(
            c[1].parent().unwrap(),
            dir.join("ffmpeg"),
            "第二条在 exe 目录/ffmpeg"
        );
        assert_eq!(c[0].file_name().unwrap(), c[1].file_name().unwrap());
    }
}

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
        "av1_nvenc" => {
            Some("-rc-lookahead 24 -temporal-aq 1 -tf_level 4 -spatial-aq 1 -aq-strength 1")
        }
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
