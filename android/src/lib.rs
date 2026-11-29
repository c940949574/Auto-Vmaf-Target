//! Android 版入口：eframe/egui 跑在 NativeActivity 里。
//! 第一阶段只验证 GUI 能否在 Android 渲染，ffmpeg 探测走占位；
//! 第二阶段再把 src/lib.rs 的核心搜索与打包的 ffmpeg 接进来。

use eframe::egui;
use winit::platform::android::activity::AndroidApp;

struct AndroidAppGui {
    version: String,
    ffmpeg_state: String,
}

impl eframe::App for AndroidAppGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("AutoVmafTarget (Android)");
            ui.separator();
            ui.label(format!("版本: {}", self.version));
            ui.label(format!("ffmpeg: {}", self.ffmpeg_state));
            ui.add_space(12.0);
            ui.label("第一阶段：验证 GUI 渲染与 NativeActivity 生命周期");
            ui.label("第二阶段：接入 ffmpeg / ffprobe 与码率二分搜索");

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
        Box::new(|_cc| {
            Ok(Box::new(AndroidAppGui {
                version: env!("CARGO_PKG_VERSION").to_string(),
                ffmpeg_state: "待接入（第二阶段）".to_string(),
            }))
        }),
    ) {
        log::error!("eframe 退出: {e}");
    }
}
