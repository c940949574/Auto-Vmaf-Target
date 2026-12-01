// 隐藏 GUI 的控制台窗口：所有输出改走 GUI 日志区，不再弹 CMD。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Windows 桌面 GUI 入口。完整 GUI 逻辑在 core lib 的 gui_app 模块，Android 共用。
use autovmaftarget::gui_app::App;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let icon = egui::IconData {
        rgba: include_bytes!("../../assets/icon_128.rgba").to_vec(),
        width: 128,
        height: 128,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 820.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(icon)
            .with_resizable(true),
        ..Default::default()
    };
    eframe::run_native(
        "AutoVmafTarget",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
