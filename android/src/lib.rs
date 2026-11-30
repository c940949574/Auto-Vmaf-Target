//! Android 版入口：eframe/egui 跑在 NativeActivity 里。
//! ffmpeg/ffprobe 以 libffmpeg.so / libffprobe.so 放进 jniLibs，
//! 运行时从 nativeLibraryDir 取路径调用（Android 10+ 只允许从那里 exec）。

use std::path::{Path, PathBuf};

use eframe::egui;
use winit::platform::android::activity::AndroidApp;

/// 从 /proc/self/maps 找本进程已映射的 cdylib 所在目录，即 nativeLibraryDir。
/// 不用 JNI：`AndroidApp` 没有暴露 `nativeLibraryDir`，而我们的 cdylib 一定
/// 从该目录被 linker 加载，maps 里第一条形如 `/data/app/.../lib/arm64/*.so`
/// 的路径就是它。
fn native_library_dir() -> Option<PathBuf> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        if let Some(path) = line.split_whitespace().last() {
            if path.starts_with("/data/app/") && path.ends_with(".so") {
                return Path::new(path).parent().map(Path::to_path_buf);
            }
        }
    }
    None
}

#[derive(Default)]
struct FfmpegInfo {
    state: String,
    version: String,
    encoders: Vec<String>,
    models: Vec<String>,
}

/// 探测 nativeLibraryDir 里的 ffmpeg。注意 core 的 `find_ffmpeg` 会找同名
/// `ffprobe`，而 Android 上文件叫 `libffprobe.so`，所以这里自己拼路径。
fn detect_ffmpeg() -> FfmpegInfo {
    let Some(dir) = native_library_dir() else {
        return FfmpegInfo {
            state: "找不到 nativeLibraryDir".into(),
            ..Default::default()
        };
    };
    // libffmpeg.so 动态依赖 libc++_shared.so（同目录），子进程要能找到它
    unsafe { std::env::set_var("LD_LIBRARY_PATH", &dir) };

    let ffmpeg = dir.join("libffmpeg.so");
    let probe = dir.join("libffprobe.so");
    if !ffmpeg.is_file() || !probe.is_file() {
        return FfmpegInfo {
            state: format!("缺少可执行文件: {} / {}", ffmpeg.display(), probe.display()),
            ..Default::default()
        };
    }

    let version = autovmaftarget::version_line(&ffmpeg);
    let mut encoders: Vec<String> = autovmaftarget::detect_encoders(&ffmpeg)
        .into_iter()
        .filter(|e| e.usable)
        .map(|e| e.label)
        .collect();
    encoders.truncate(8);
    let mut models: Vec<String> = autovmaftarget::detect_models(&ffmpeg)
        .into_iter()
        .filter(|m| m.usable)
        .map(|m| m.name)
        .collect();
    models.truncate(6);

    FfmpegInfo {
        state: format!("就绪（{}）", dir.display()),
        version,
        encoders,
        models,
    }
}

/// Android 系统没有 Windows 那套中文字体，egui 默认字体不含 CJK，
/// 必须内嵌一份。这里用 MiSans VF 静态化后的 Regular（wght=330）。
fn install_chinese_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "MiSans".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/MiSans-Regular.ttf")).into(),
    );
    // 放到最前：中文优先用 MiSans，其余（含 emoji）仍走默认 fallback
    for family in [
        egui::FontFamily::Proportional,
        egui::FontFamily::Monospace,
    ] {
        let list = fonts.families.entry(family).or_default();
        list.insert(0, "MiSans".to_owned());
    }
    ctx.set_fonts(fonts);
}

struct AndroidAppGui {
    version: String,
    ffmpeg: FfmpegInfo,
}

impl eframe::App for AndroidAppGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("AutoVmafTarget (Android)");
            ui.separator();
            ui.label(format!("版本: {}", self.version));
            ui.label(format!("ffmpeg: {}", self.ffmpeg.state));
            if !self.ffmpeg.version.is_empty() {
                ui.monospace(&self.ffmpeg.version);
            }

            ui.add_space(12.0);
            ui.separator();
            ui.label(egui::RichText::new("可用编码器").strong());
            if self.ffmpeg.encoders.is_empty() {
                ui.label("（无）");
            } else {
                for name in &self.ffmpeg.encoders {
                    ui.label(name);
                }
            }

            ui.add_space(12.0);
            ui.separator();
            ui.label(egui::RichText::new("VMAF 模型").strong());
            if self.ffmpeg.models.is_empty() {
                ui.label("（无）");
            } else {
                for name in &self.ffmpeg.models {
                    ui.label(name);
                }
            }

            ui.add_space(20.0);
            ui.separator();
            ui.label(egui::RichText::new("设备信息").strong());
            ui.label(format!("ABI: {}", std::env::consts::ARCH));
            ui.label(format!("OS: {}", std::env::consts::OS));
        });
    }
}

/// NativeActivity 的入口。edition 2024 要求 `#[unsafe(no_mangle)]`。
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    log::info!("AutoVmafTarget Android 启动");

    let options = eframe::NativeOptions {
        // eframe 0.31 在 Android 上必填，缺了会在 build event loop 时报错
        android_app: Some(app),
        viewport: egui::ViewportBuilder::default().with_resizable(true),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "AutoVmafTarget",
        options,
        Box::new(|cc| {
            install_chinese_font(&cc.egui_ctx);
            Ok(Box::new(AndroidAppGui {
                version: env!("CARGO_PKG_VERSION").to_string(),
                ffmpeg: detect_ffmpeg(),
            }))
        }),
    ) {
        log::error!("eframe 退出: {e}");
    }
}
