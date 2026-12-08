//! AutoVmafTarget 库入口。
//!
//! 这里只做模块声明与对外 API 重导出；实现按依赖分层放在各模块文件里：
//! sys / util / encoder / curve / config / control / ffmpeg / probe / plan / full / search。

mod config;
mod control;
mod curve;
mod encoder;
mod ffmpeg;
mod full;
mod plan;
mod probe;
mod search;
mod sys;
mod util;

#[cfg(target_os = "android")]
pub mod android_media;
pub mod audio;
pub mod docs;
// 窗口 DPI 感知/初始尺寸：bin/gui.rs 在 App 构造前就要用，必须对外
pub mod dpi;
pub mod gui_app;
mod theme;

pub use config::*;
pub use control::*;
pub use curve::*;
pub use encoder::*;
pub use ffmpeg::*;
pub use full::*;
pub use plan::*;
pub use probe::*;
pub use search::*;
pub use sys::*;
pub use util::*;

pub use docs::{DOC_NAMES, EncoderDoc, encoder_doc};

#[cfg(test)]
mod tests {
    use crate::*;

    use std::fs;

    use std::path::{Path, PathBuf};

    #[test]
    fn test_measure_window() {
        // 长片 + 600 秒上限：按设置从头测 600s
        assert_eq!(measure_window(3600.0, 0.0, 600.0), (0.0, 600.0));
        // 短片：上限不起作用，整片全测
        assert_eq!(measure_window(120.0, 0.0, 600.0), (0.0, 120.0));
        // 起点 600、时长 600、片长 1200 → 正好放得下
        assert_eq!(measure_window(1200.0, 600.0, 600.0), (600.0, 600.0));
        // 片长放不下「起点+时长」：起点归零，不是只测个尾巴
        assert_eq!(measure_window(700.0, 600.0, 600.0), (0.0, 600.0));
        // 15 秒短片：同样归零，测满全片
        assert_eq!(measure_window(15.0, 600.0, 600.0), (0.0, 15.0));
        // limit = 0 表示测到片尾
        assert_eq!(measure_window(900.0, 120.0, 0.0), (120.0, 780.0));
        // 负起点、NaN、无穷都按「起点 0」处理
        assert_eq!(measure_window(900.0, -30.0, 600.0), (0.0, 600.0));
        assert_eq!(measure_window(900.0, f64::NAN, 600.0), (0.0, 600.0));
        assert_eq!(measure_window(900.0, f64::INFINITY, 600.0), (0.0, 600.0));
        assert_eq!(measure_window(900.0, 0.0, f64::INFINITY), (0.0, 900.0));
        // 无效片长
        assert_eq!(measure_window(0.0, 10.0, 600.0), (0.0, 0.0));
        assert_eq!(measure_window(f64::NAN, 0.0, 600.0), (0.0, 0.0));
    }

    #[test]
    fn test_new_temp_dir_under_root() {
        struct RootGuard;
        impl Drop for RootGuard {
            fn drop(&mut self) {
                set_temp_root(None);
            }
        }
        let _lock = crate::sys::TEMP_ROOT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _guard = RootGuard; // panic 时也恢复全局，不污染同进程其它测试
        let base = std::env::temp_dir().join(format!("avt_temp_root_t{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        set_temp_root(Some(base.clone()));
        let d = new_temp_dir().expect("应能在指定根目录下建临时目录");
        let p = d.path().to_path_buf();
        assert!(
            p.starts_with(&base),
            "临时目录应在暂存根目录下: {}",
            p.display()
        );
        assert!(p.is_dir());
        drop(d);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_probe_executable_rejects_unrunnable() {
        // 不存在的路径
        let missing = std::env::temp_dir().join("avt_no_such_ffmpeg_9d3f.exe");
        let _ = fs::remove_file(&missing);
        let e = probe_executable(&missing).expect_err("不存在的路径必须报错");
        let msg = format!("{e:#}");
        assert!(msg.contains("无法启动"), "错误应说明启动失败: {msg}");
        assert!(
            msg.contains("avt_no_such_ffmpeg_9d3f"),
            "错误应带路径: {msg}"
        );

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
    fn test_find_ffmpeg_reports_reason() {
        // 路径不存在
        let missing = std::env::temp_dir().join("avt_missing_ffmpeg_7c1a.exe");
        let _ = fs::remove_file(&missing);
        let e = find_ffmpeg(Some(&missing)).expect_err("不存在的 --ffmpeg 必须报错");
        assert!(format!("{e:#}").contains("不存在"));

        // 关键回归：文件存在但跑不起来时，报错必须点明是「无法运行」，
        // 旧实现会一路静默跳过、最后只说「找不到 ffmpeg」。
        let dir = std::env::temp_dir().join(format!("avt_brokenff_t{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        });
        fs::write(&p, b"not an executable").unwrap();
        let e = find_ffmpeg(Some(&p)).expect_err("跑不起来的 ffmpeg 必须报错");
        let msg = format!("{e:#}");
        assert!(msg.contains("无法运行"), "应列出损坏候选: {msg}");
        assert!(msg.contains(&*p.display().to_string()), "应带出路径: {msg}");

        // preflight 只诊断、不 panic
        let pf = preflight(Some(&missing));
        assert!(!pf.ok());
        assert!(pf.ffmpeg.is_none() && pf.ffprobe.is_none());
        assert!(pf.error.as_deref().unwrap_or_default().contains("不存在"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_bitrate_grid_invariants() {
        // 分档：<1000 用 25，1–5k 用 50，5k+ 用 100
        assert_eq!(MIN_BITRATE_STEP_KBPS, 25);
        assert_eq!(bitrate_step_kbps(100), 25);
        assert_eq!(bitrate_step_kbps(999), 25);
        assert_eq!(bitrate_step_kbps(1000), 50);
        assert_eq!(bitrate_step_kbps(3072), 50);
        assert_eq!(bitrate_step_kbps(4999), 50);
        assert_eq!(bitrate_step_kbps(5000), 100);
        assert_eq!(bitrate_step_kbps(8000), 100);

        // 探测偏移：3% 向上取整到当前量级网格，至少一格
        assert_eq!(probe_offset(400), 25); // 12 → 25
        assert_eq!(probe_offset(800), 25); // 24 → 25
        assert_eq!(probe_offset(1000), 50); // 30 → 50（50 档）
        assert_eq!(probe_offset(2000), 100); // 60 → 100
        assert_eq!(probe_offset(3072), 100); // 92 → 100，不再是 25 级细碎步进
        assert_eq!(probe_offset(5000), 200); // 150 → 200（100 档）

        // 向下对齐：不足一格也不会给 0 码率
        assert_eq!(snap_kbps(668), 650); // <1000：25 一格
        assert_eq!(snap_kbps(434), 425);
        assert_eq!(snap_kbps(551), 550);
        assert_eq!(snap_kbps(25), 25);
        assert_eq!(snap_kbps(1), 25);
        assert_eq!(snap_kbps(1001), 1000); // 50 档
        assert_eq!(snap_kbps(3072), 3050); // 50 档
        assert_eq!(snap_kbps(5001), 5000); // 100 档
        assert_eq!(snap_kbps(8073), 8000); // 100 档

        // 不变量：偏移与对齐结果永远落在各自量级的网格上
        for k in [
            1, 24, 25, 26, 99, 100, 333, 668, 999, 1000, 1501, 3072, 4321, 4999, 5000, 8000, 8073,
            9999,
        ] {
            assert_eq!(
                probe_offset(k) % bitrate_step_kbps(k),
                0,
                "probe_offset({k}) 不在网格上"
            );
            let snapped = snap_kbps(k);
            assert_eq!(
                snapped % bitrate_step_kbps(snapped),
                0,
                "snap_kbps({k}) 未对齐"
            );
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
    fn test_chroma_weighted_average() {
        // combine_psnr：三分量相同 → 等于分量本身
        let v = combine_psnr(Some(40.0), Some(40.0), Some(40.0)).unwrap();
        assert!((v - 40.0).abs() < 1e-6, "实际 {v}");
        // 只有 Y 时退回亮度 PSNR
        assert_eq!(combine_psnr(Some(38.5), None, None), Some(38.5));
        // Y 好、色度差 → 结果被 4:1:1 权重拉住，落在两者之间
        let v = combine_psnr(Some(45.0), Some(35.0), Some(35.0)).unwrap();
        assert!(v > 35.0 && v < 45.0, "实际 {v}");
        assert_eq!(combine_psnr(None, None, None), None);

        // parse_ssim：按帧取 All 列平均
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
    fn test_target_probes_cover_4k_target_band() {
        // 实测（4K 2160 游戏内容，目标 VMAF 90）：达标码率落在 3950 / 5900 kbps，
        // 而索引均匀取点给出 2000 / 8000 / 48000，恰好跳过 4000 档，
        // 3 个探针全在目标之外 → 拟合只能外推 → 靠二分多探 7 次。
        let rates4k = [2000, 4000, 8000, 16000, 32000, 48000];
        let meta60 = Meta {
            duration: 600.0,
            width: 3840,
            height: 2160,
            fps: 60.0,
            bitrate_kbps: Some(64_000),
        };
        let p60 = super::target_probes(&rates4k, &meta60, 3);
        assert!(p60.contains(&4000), "4K60 探针必须覆盖 4000 档: {p60:?}");

        let meta30 = Meta {
            fps: 30.0,
            ..meta60.clone()
        };
        let p30 = super::target_probes(&rates4k, &meta30, 3);
        assert!(p30.contains(&4000), "4K30 探针必须覆盖 4000 档: {p30:?}");

        // 经验目标码率要和实测同量级（4K 达标 4~6 Mbps）
        let c = super::expected_rate_kbps(&meta30);
        assert!((3000.0..9000.0).contains(&c), "4K 经验码率量级异常: {c}");

        // 1080p 不被带偏到远超目标的档位
        let rates1080 = [800, 1500, 3000, 6000, 12000, 24000];
        let meta1080 = Meta {
            width: 1920,
            height: 1080,
            fps: 30.0,
            bitrate_kbps: Some(8000),
            ..meta60.clone()
        };
        let p = super::target_probes(&rates1080, &meta1080, 3);
        assert!(p.contains(&800), "1080p 应覆盖低档: {p:?}");
        assert!(
            p.iter().all(|&r| r <= 12000),
            "1080p 探针不应超过 12000: {p:?}"
        );
    }

    #[test]
    fn test_uhd_auto_relax_tolerance() {
        // 4K：容差 -0.2/+0.4 → -0.5/+1.0，曲线法按目标 +0.5 求码率
        let uhd = Meta {
            duration: 600.0,
            width: 3840,
            height: 2160,
            fps: 60.0,
            bitrate_kbps: Some(64_000),
        };
        let mut cfg = test_cfg();
        assert!(is_uhd(&uhd));
        assert!(auto_relax_tolerance(&mut cfg, &uhd));
        assert_eq!(cfg.vmaf_tol_down, 0.5);
        assert_eq!(cfg.vmaf_tol_up, 1.0);
        assert_eq!(curve_target(&cfg, &uhd), cfg.threshold + 0.5);

        // 1080p 保持用户设置
        let hd = Meta {
            width: 1920,
            height: 1080,
            fps: 30.0,
            ..uhd.clone()
        };
        let mut cfg2 = test_cfg();
        assert!(!is_uhd(&hd));
        assert!(!auto_relax_tolerance(&mut cfg2, &hd));
        assert_eq!(cfg2.vmaf_tol_down, DEFAULT_VMAF_TOL_DOWN);
        assert_eq!(cfg2.vmaf_tol_up, DEFAULT_VMAF_TOL_UP);
        assert_eq!(curve_target(&cfg2, &hd), cfg2.threshold);

        // 竖屏 2160x3840 也算 4K
        let vertical = Meta {
            width: 2160,
            height: 3840,
            ..uhd.clone()
        };
        assert!(is_uhd(&vertical));
    }

    #[test]
    fn test_bisect_next_rules() {
        let none = |_: u32| false;

        // 正常区间：取中点并按网格对齐
        let mid = bisect_next(1000, 5000, none).expect("应继续探测");
        assert_eq!(mid, 3000);
        assert_eq!(mid % bitrate_step_kbps(mid), 0, "中点必须在网格上");

        // 区间宽度不超过一格 → 收敛
        assert_eq!(bisect_next(3000, 3050, none), None);
        assert_eq!(bisect_next(3000, 3000, none), None);
        assert_eq!(bisect_next(3000, 2000, none), None, "hi <= lo 必须停");

        // 中点已被测过 → 顺延一格
        let mid = bisect_next(1000, 5000, |k| k == 3000).expect("顺延后仍可探");
        assert!(mid > 3000, "应跳到下一个网格点: {mid}");
        assert_eq!(mid % bitrate_step_kbps(mid), 0);

        // 顺延后顶到上界 → 停
        assert_eq!(bisect_next(2950, 3000, |_| false), None);
        // 中点与顺延点都被测过 → 停
        assert_eq!(bisect_next(1000, 3100, |_| true), None);
    }

    #[test]
    fn test_verify_probe_rules() {
        // 向下：3% 偏移后仍要落在 (lo, best) 开区间内
        let down = verify_probe_down(3000, 2000, 100).expect("应向下复验");
        assert!(down < 3000 && down > 2000);
        assert_eq!(down % bitrate_step_kbps(down), 0);
        // lo 紧贴 best：没有复验空间
        assert_eq!(verify_probe_down(3000, 2980, 100), None);
        // floor 顶到 lo 时没有复验空间
        assert_eq!(verify_probe_down(3000, 2990, 2990), None);

        // 向上：不达标点上方 offset 处，不超过 best
        let up = verify_probe_up(2000, 3000).expect("应向上复验");
        assert!(up > 2000 && up < 3000);
        assert_eq!(verify_probe_up(2990, 3000), None, "紧贴 best 时不必再探");
    }

    #[test]
    fn test_fit_rate_curve() {
        // 60fps 1080x1920 实测 12 点中的 4 个分散点（低/中/高/顶）
        let s = [
            (1764.7, 83.20),
            (4376.9, 89.36),
            (8622.4, 92.42),
            (15952.8, 94.29),
        ];
        let c = fit_rate_curve(&s).expect("拟合应成功");
        assert!((c.vmaf_at(4376.9) - 89.36).abs() < 0.5, "拟合点残差过大");
        let r = c.rate_for(92.5).expect("92.5 应可达");
        assert!(
            (r - 8862.0).abs() / 8862.0 < 0.10,
            "92.5 码率预测偏差应 < 10%"
        );

        // 30fps 900x720
        let s2 = [
            (445.3, 85.35),
            (1311.6, 90.11),
            (3146.4, 91.81),
            (6521.1, 92.47),
        ];
        let c2 = fit_rate_curve(&s2).expect("拟合应成功");
        let r2 = c2.rate_for(92.5).expect("92.5 应可达");
        assert!(
            (r2 - 6572.0).abs() / 6572.0 < 0.10,
            "30fps 预测偏差应 < 10%"
        );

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
            vec![
                "-x264-params",
                "keyint=30:min-keyint=30",
                "-rc-lookahead",
                "20"
            ]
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
            "av1_nvenc",
            "hevc_nvenc",
            "h264_qsv",
            "av1_amf",
            "h264_vaapi",
            "hevc_mf",
            "av1_vulkan",
            "h264_d3d12va",
        ] {
            assert!(is_hw_encoder(name), "{name} 应识别为硬件");
        }
        // 软件编码器、后端名不全、前缀不对的都不能算硬件
        for name in [
            "libx264",
            "libsvtav1",
            "libaom-av1",
            "libvpx-vp9",
            "av1_nvenc_extra",
            "notav1_nvenc",
            "nvenc",
            "av1_",
            "_nvenc",
            "",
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
            vmaf_tol_down: DEFAULT_VMAF_TOL_DOWN,
            vmaf_tol_up: DEFAULT_VMAF_TOL_UP,
            model: "vmaf_v1.0.16_3d0h".into(),
            codec: "av1_nvenc".into(),
            preset: String::new(),
            tune: "hq".into(),
            bitrate_min: None,
            bitrate_max: None,
            max_iter: 7,
            parallel: 1,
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
        assert_eq!(
            random_starts(58.0, 10.0, RandomClips::new(20, 42)),
            vec![0.0]
        );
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
    fn test_parse_ffmpeg_progress() {
        let block = "frame=50\nfps=0.00\nbitrate= 169.5kbits/s\ntotal_size=61856\nout_time_us=2920000\nout_time=00:00:02.920000\nspeed=  29x\nprogress=end\n";
        let p = parse_ffmpeg_progress(block, 3.0).unwrap();
        assert!((p.pct - 0.9733).abs() < 0.01, "{}", p.pct);
        assert_eq!(p.kbps, Some(170));
        assert_eq!(p.speed, Some(29.0));

        // bitrate/speed 为 N/A 时，码率从 total_size / out_time 反推
        let block2 =
            "bitrate=N/A\ntotal_size=800000\nout_time_us=1000000\nspeed=N/A\nprogress=continue\n";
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
    fn test_tolerance_band() {
        let sc = |v: f64| Score {
            vmaf: v,
            xpsnr: None,
            psnr: None,
            ssim: Some(0.97),
            actual_kbps: 1000,
        };
        let (t, down, up) = (92.5, DEFAULT_VMAF_TOL_DOWN, DEFAULT_VMAF_TOL_UP);

        // 低于下浮线：真的不达标，要继续找
        assert!(!TargetMetric::Vmaf.passes_with_tol(&sc(92.2), t, 95.0, down));
        assert!(!TargetMetric::Vmaf.is_hit(&sc(92.2), t, 95.0, down, up));
        // 下浮带内：达标，且命中即停
        assert!(TargetMetric::Vmaf.passes_with_tol(&sc(92.3), t, 95.0, down));
        assert!(TargetMetric::Vmaf.is_hit(&sc(92.3), t, 95.0, down, up));
        assert!(TargetMetric::Vmaf.is_hit(&sc(92.4), t, 95.0, down, up));
        // 上浮带内：命中即停，不再为「刚好 92.5」继续逼近
        assert!(TargetMetric::Vmaf.is_hit(&sc(92.5), t, 95.0, down, up));
        assert!(TargetMetric::Vmaf.is_hit(&sc(92.9), t, 95.0, down, up));
        // 高于上浮线：仍然达标，但继续向下逼近
        assert!(TargetMetric::Vmaf.passes_with_tol(&sc(92.95), t, 95.0, down));
        assert!(!TargetMetric::Vmaf.is_hit(&sc(92.95), t, 95.0, down, up));

        // 容差为 0 时退化为硬阈值
        assert!(!TargetMetric::Vmaf.is_hit(&sc(92.4), t, 95.0, 0.0, 0.0));
        assert!(TargetMetric::Vmaf.is_hit(&sc(92.5), t, 95.0, 0.0, 0.0));

        // Both 模式：VMAF 在带内但 SSIM 不达标 → 不算命中
        let low_ssim = Score {
            ssim: Some(0.90),
            ..sc(92.5)
        };
        assert!(!TargetMetric::Both.is_hit(&low_ssim, t, 95.0, down, up));
        assert!(TargetMetric::Both.is_hit(&sc(92.5), t, 95.0, down, up));

        // SSIM 模式不受 VMAF 容差影响
        assert!(TargetMetric::Ssim.is_hit(&low_ssim, t, 85.0, down, up));
        assert!(!TargetMetric::Ssim.is_hit(&low_ssim, t, 95.0, down, up));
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
            if m.psnr {
                want.push_str("+PSNR");
            }
            if m.ssim {
                want.push_str("+SSIM");
            }
            if m.xpsnr {
                want.push_str("+XPSNR");
            }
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
