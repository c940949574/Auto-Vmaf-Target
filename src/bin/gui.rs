// 隐藏 GUI 的控制台窗口：所有输出改走 GUI 日志区，不再弹 CMD。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Windows 桌面 GUI 入口。完整 GUI 逻辑在 core lib 的 gui_app 模块，Android 共用。
use autovmaftarget::gui_app::{App, load_ui_zoom};
use eframe::egui;

fn main() -> eframe::Result<()> {
    // 必须先声明 Per-Monitor V2 DPI 感知：否则高缩放屏下 winit 只报 1.0，
    // 界面被系统按位图拉伸（字糊），界面缩放的基准也会算错。
    autovmaftarget::dpi::enable_awareness();
    // 上次保存的界面缩放要在建窗口前读到，初始尺寸才算得对
    let ui_zoom = load_ui_zoom();
    let icon = egui::IconData {
        rgba: include_bytes!("../../assets/icon_128.rgba").to_vec(),
        width: 128,
        height: 128,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(autovmaftarget::dpi::initial_inner_size(ui_zoom))
            .with_min_inner_size([720.0, 520.0])
            .with_icon(icon)
            .with_resizable(true),
        ..Default::default()
    };
    // 命令行参数里的文件直接进批处理队列（也支持把文件拖到 exe 图标上）
    let args: Vec<std::path::PathBuf> = std::env::args_os()
        .skip(1)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .collect();

    eframe::run_native(
        "AutoVmafTarget",
        options,
        Box::new(move |cc| {
            let mut app = App::new(cc);
            if !args.is_empty() {
                app.queue_from_args(args);
            }
            Ok(Box::new(app))
        }),
    )
}
