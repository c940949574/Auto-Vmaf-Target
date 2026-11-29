//! 内置编码器说明。
//!
//! 这些文字是为了让用户在选编码器时不必去翻 ffmpeg 文档：每条说明都对应本程序
//! `preset_choices()` / `tuning_args()` 实际下发的参数，参数名与取值已用本机
//! ffmpeg 的 `-h encoder=<name>` 核对过。

/// 单个编码器的说明。字段都用 `&'static str`，运行时零分配。
pub struct EncoderDoc {
    /// 一句话定位：这是什么、跑在哪
    pub summary: &'static str,
    /// preset / 质量档位的语义（和 `preset_choices()` 对应）
    pub preset: &'static str,
    /// 码率控制方式
    pub rate: &'static str,
    /// 优点
    pub pros: &'static str,
    /// 缺点 / 限制
    pub cons: &'static str,
    /// 官方或 ffmpeg wiki 文档地址
    pub url: &'static str,
}

const URL_FFMPEG: &str = "https://ffmpeg.org/ffmpeg-codecs.html";
const URL_NVENC: &str = "https://trac.ffmpeg.org/wiki/HWAccelIntro#NVENC";
const URL_QSV: &str = "https://trac.ffmpeg.org/wiki/Hardware/QuickSync";
const URL_AMF: &str = "https://trac.ffmpeg.org/wiki/Hardware/AMD";
const URL_VAAPI: &str = "https://trac.ffmpeg.org/wiki/Hardware/VAAPI";
const URL_H264: &str = "https://trac.ffmpeg.org/wiki/Encode/H.264";
const URL_H265: &str = "https://trac.ffmpeg.org/wiki/Encode/H.265";
const URL_AV1: &str = "https://trac.ffmpeg.org/wiki/Encode/AV1";
const URL_VP9: &str = "https://trac.ffmpeg.org/wiki/Encode/VP9";

static NVENC: EncoderDoc = EncoderDoc {
    summary: "NVIDIA 显卡的硬件编码器，走专用 NVENC 电路，几乎不占用 CUDA 核心。",
    preset: "p1–p7：p1 最快、画质最差，p7 最慢、压缩效率最好，默认 p4；本项目默认 p6。\
             另可配 -tune hq（高质量）或 uhq（AV1 专属的更高画质）。",
    rate: "本项目用 -rc vbr + 目标码率；也可用 -cq 做恒定质量。",
    pros: "速度极快，1080p60 通常是几十倍实时；CPU 占用几乎为零，功耗低。",
    cons: "同码率画质一般弱于 x265 / SVT-AV1；AV1 编码需要 RTX 40 系及以上；\
           消费级驱动对并发编码会话数有上限。",
    url: URL_NVENC,
};

static QSV: EncoderDoc = EncoderDoc {
    summary: "Intel 核显 / Arc 显卡的 Quick Sync 硬件编码器。",
    preset: "veryfast / faster / fast / medium / slow / slower / veryslow，\
             数字档位 7→1 对应从快到慢，默认 medium。",
    rate: "支持 VBR、CBR，以及 ICQ / global_quality 恒定质量；-look_ahead 可提升 VBR 效果。",
    pros: "有核显就能用，功耗低；11 代以后核显 / Arc 支持 AV1 编码。",
    cons: "驱动与 mfx 版本差异大，部分模式需要 low_power；同码率画质中规中矩。",
    url: URL_QSV,
};

static AMF: EncoderDoc = EncoderDoc {
    summary: "AMD 显卡的 Advanced Media Framework 编码器（A 卡 / APU）。",
    preset: "不是 -preset，而是 -quality speed / balanced / quality / high_quality；本项目默认 quality。",
    rate: "支持 cqp / cbr / vbr_peak / vbr_latency / qvbr / hqvbr / hqcbr；\
           qvbr 用 qvbr_quality_level 控制质量。",
    pros: "A 卡与 APU 可用，速度接近 NVENC。",
    cons: "驱动质量参差，不同版本行为不一致；AV1 需要 RX 7000 系；同码率画质偏弱。",
    url: URL_AMF,
};

static VAAPI: EncoderDoc = EncoderDoc {
    summary: "Linux 下通过 VA-API 调用 Intel / AMD 硬件编码的统一接口。",
    preset: "没有 preset 概念，用 -quality（数值越大越快，画质越差）。",
    rate: "CQP / ICQ / QVBR；可用 -qp 指定恒定 QP。",
    pros: "Linux 上跨厂商通用，核显也能跑。",
    cons: "Windows 下不可用；依赖驱动与 /dev/dri 权限；功能覆盖不如厂商原生接口。",
    url: URL_VAAPI,
};

static MF: EncoderDoc = EncoderDoc {
    summary: "Windows 自带的 Media Foundation 编码器，实际调用显卡厂商的 MFT 组件。",
    preset: "-quality 0–100（越大越偏向质量），另有 -scenario 选择使用场景。",
    rate: "支持 CBR / VBR / 质量模式，具体能力取决于底层 MFT 实现。",
    pros: "不依赖额外编码组件，Windows 上普遍可用。",
    cons: "可调项少、码控不透明，画质与码率关系不稳定，不适合精细调优。",
    url: URL_FFMPEG,
};

static VULKAN: EncoderDoc = EncoderDoc {
    summary: "走 Vulkan Video 扩展的硬件编码接口，跨厂商但较新。",
    preset: "-quality（越大越慢）、-tune hq；没有字符串档位。",
    rate: "以 CQP / QVBR 为主，能力取决于驱动实现了哪些扩展。",
    pros: "统一接口，理论上 A/N/I 卡通用。",
    cons: "需要较新的驱动与 ffmpeg 构建；稳定性与功能覆盖仍在完善，容易不可用。",
    url: URL_FFMPEG,
};

static D3D12VA: EncoderDoc = EncoderDoc {
    summary: "Windows D3D12 视频加速接口的硬件编码器。",
    preset: "按 quality 档位选择（maximum / 等），没有字符串 preset。",
    rate: "CQP / QVBR；-qp 指定恒定 QP。",
    pros: "与 D3D12 管线结合，Windows 上逐步可用。",
    cons: "很新的接口，驱动支持不全，可调参数少。",
    url: URL_FFMPEG,
};

static X264: EncoderDoc = EncoderDoc {
    summary: "最成熟的 H.264 软件编码器，兼容性最好。",
    preset: "ultrafast → veryslow，越慢压缩效率越高（同码率画质更好），默认 medium。",
    rate: "ABR（-b:v）/ CRF（常用 18–28）/ CQP 都支持。",
    pros: "到处都能播；调参成熟，同码率画质明显好于硬件 H.264。",
    cons: "纯 CPU 计算，1080p60 只有几倍实时；slow 以下很吃多核。",
    url: URL_H264,
};

static X265: EncoderDoc = EncoderDoc {
    summary: "HEVC（H.265）软件编码器，同画质比 x264 省约 30–50% 码率。",
    preset: "与 x264 同名档位；高级参数可经 -x265-params 传入。",
    rate: "ABR / CRF（常用 20–28）。",
    pros: "压缩效率高，HEVC 生态成熟，4K HDR 常用。",
    cons: "比 x264 慢 3–10 倍；有专利授权问题，部分老设备不支持。",
    url: URL_H265,
};

static SVT_AV1: EncoderDoc = EncoderDoc {
    summary: "Intel 主导的 AV1 软件编码器，速度与质量的平衡最好。",
    preset: "0–13，数字越小越慢越好，常用 4–8；本项目默认 6。",
    rate: "CRF（常用 20–40）或目标码率。",
    pros: "AV1 里最快的软件实现，多线程扩展好，同码率明显优于 HEVC。",
    cons: "0–2 档极慢；AV1 在老旧播放器 / 剪辑软件里兼容性不如 H.264。",
    url: URL_AV1,
};

static AOM_AV1: EncoderDoc = EncoderDoc {
    summary: "AOMedia 官方参考编码器，AV1 画质的基准实现。",
    preset: "-cpu-used 0–8，0 最慢最好；本项目默认 6。",
    rate: "CRF（常用 20–35）或目标码率。",
    pros: "同码率画质标杆，参考实现，参数语义清晰。",
    cons: "速度极慢，cpu-used 0–2 基本不适合做码率搜索。",
    url: URL_AV1,
};

static RAV1E: EncoderDoc = EncoderDoc {
    summary: "Rust 编写的 AV1 编码器，主打速度可调与内存安全。",
    preset: "-speed 0–10，0 最慢最好；本项目默认 6。",
    rate: "-qp 恒定质量，或目标码率。",
    pros: "速度快于 libaom，质量接近 SVT-AV1，代码可读性好。",
    cons: "调优资料与生态弱于 SVT-AV1；高画质档同样很慢。",
    url: URL_AV1,
};

static VP9: EncoderDoc = EncoderDoc {
    summary: "Google libvpx 的 VP9 编码器，WebM 生态主力。",
    preset: "-deadline good / best / realtime 配 -cpu-used 0–8（0 最好）；本项目默认 good + 2。",
    rate: "恒定质量用 -crf 配 -b:v 0，也可指定目标码率。",
    pros: "WebM / 浏览器兼容好，免专利争议。",
    cons: "压缩效率低于 AV1；多线程扩展性一般，慢档很慢。",
    url: URL_VP9,
};

static VVENC: EncoderDoc = EncoderDoc {
    summary: "Fraunhofer 的 H.266 / VVC 编码器，压缩效率最高的一档。",
    preset: "faster / fast / medium / slow / slower；本项目默认 medium。",
    rate: "-qp（默认 32，越小越好）。",
    pros: "同画质比 HEVC 再省约 30–50% 码率。",
    cons: "极慢；硬件与播放器几乎不支持，属于实验性质。",
    url: URL_FFMPEG,
};

/// 取某个编码器的说明。硬件编码器按后端归类，软件编码器逐个列。
pub fn encoder_doc(name: &str) -> Option<&'static EncoderDoc> {
    if let Some(suffix) = name.rsplit_once('_').map(|(_, b)| b) {
        let doc = match suffix {
            "nvenc" => &NVENC,
            "qsv" => &QSV,
            "amf" => &AMF,
            "vaapi" => &VAAPI,
            "mf" => &MF,
            "vulkan" => &VULKAN,
            "d3d12va" => &D3D12VA,
            _ => return software_doc(name),
        };
        return Some(doc);
    }
    software_doc(name)
}

fn software_doc(name: &str) -> Option<&'static EncoderDoc> {
    let doc = match name {
        "libx264" => &X264,
        "libx265" => &X265,
        "libsvtav1" => &SVT_AV1,
        "libaom-av1" => &AOM_AV1,
        "librav1e" => &RAV1E,
        "libvpx-vp9" => &VP9,
        "libvvenc" => &VVENC,
        _ => return None,
    };
    Some(doc)
}

/// 程序认识的编码器全集（顺序与 GUI 列表的排序规则一致：可用性由探测决定）。
pub const DOC_NAMES: &[&str] = &[
    "av1_nvenc",
    "av1_qsv",
    "av1_amf",
    "av1_vaapi",
    "av1_mf",
    "av1_vulkan",
    "av1_d3d12va",
    "hevc_nvenc",
    "hevc_qsv",
    "hevc_amf",
    "hevc_vaapi",
    "hevc_mf",
    "hevc_vulkan",
    "hevc_d3d12va",
    "h264_nvenc",
    "h264_qsv",
    "h264_amf",
    "h264_vaapi",
    "h264_mf",
    "h264_vulkan",
    "h264_d3d12va",
    "libx264",
    "libx265",
    "libsvtav1",
    "libaom-av1",
    "librav1e",
    "libvpx-vp9",
    "libvvenc",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_doc_name_has_doc() {
        for n in DOC_NAMES {
            assert!(encoder_doc(n).is_some(), "{n} 缺说明");
        }
    }

    #[test]
    fn hardware_docs_are_shared_by_backend() {
        let a = encoder_doc("av1_nvenc").unwrap() as *const EncoderDoc;
        let b = encoder_doc("h264_nvenc").unwrap() as *const EncoderDoc;
        assert_eq!(a, b, "同一后端的硬件编码器应共用一份说明");
    }

    #[test]
    fn unknown_encoder_has_no_doc() {
        assert!(encoder_doc("libx264rgb").is_none());
        assert!(encoder_doc("whatever").is_none());
    }
}
