//! Android 版入口：eframe/egui 跑在 NativeActivity 里。
//! GUI 与 Windows 版共用 core lib 的 gui_app::App；这里只负责字体与 NativeOptions。

use eframe::egui;
use winit::platform::android::activity::AndroidApp;

/// Android 系统没有 Windows 那套中文字体，egui 默认字体不含 CJK，
/// 必须内嵌一份。这里用 MiSans VF 静态化后的 Regular（wght=330）。
fn install_chinese_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "MiSans".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/MiSans-Regular.ttf")).into(),
    );
    for family in [
        egui::FontFamily::Proportional,
        egui::FontFamily::Monospace,
    ] {
        let list = fonts.families.entry(family).or_default();
        list.insert(0, "MiSans".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// NativeActivity 的入口。edition 2024 要求 `#[unsafe(no_mangle)]`。
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );
    log::info!("AutoVmafTarget Android 启动");

    // 桥接系统媒体库：把 JavaVM 交给 android_media，GUI 据此列出全部视频
    let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr() as _) };
    match vm {
        Ok(vm) => autovmaftarget::android_media::init(vm),
        Err(e) => log::error!("JavaVM 获取失败: {e}"),
    }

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
            Ok(Box::new(autovmaftarget::gui_app::App::new(cc)))
        }),
    ) {
        log::error!("eframe 退出: {e}");
    }
}
