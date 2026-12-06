//! 深色 / 浅色配色与全局样式。
//!
//! 方案沿用 RS录播姬（BililiveRecorder RustGui，同为 egui 0.31）里已经跑通的那套：
//! 一套调色板 `Theme`，按 `theme_mode`（system / light / dark）选出深或浅，
//! 再由 `apply_style` 一次性写进 egui 的 `Visuals`。
//!
//! 三档模式的语义：
//! - `system`：每 5 秒读一次注册表 `AppsUseLightTheme`，用户改系统主题界面跟着变；
//! - `light` / `dark`：手动选过就固定住，不再被系统覆盖（重启后仍按保存值）。
//!
//! 只改颜色，不动 `style.spacing`：本项目的界面密度是按默认间距排的，
//! 改内边距会让按钮/输入框在 1100×820 里挤行。

use eframe::egui;

/// 界面配色，深色 / 浅色两套。
#[derive(Clone)]
pub struct Theme {
    pub dark: bool,
    /// 面板底色
    pub bg: egui::Color32,
    /// 卡片 / 按钮 / 窗口底色
    pub card: egui::Color32,
    /// 悬停 / 按下底色
    pub hover: egui::Color32,
    /// 输入框底色（extreme_bg）
    pub input: egui::Color32,
    /// 分隔线
    pub line: egui::Color32,
    /// 正文
    pub text: egui::Color32,
    /// 次要文字（weak 的兜底基准）
    pub muted: egui::Color32,
    /// 警告（琥珀），浅色下要比纯黄深，否则看不清
    pub warn: egui::Color32,
    /// 错误
    pub bad: egui::Color32,
    /// 选中区域 / 图表填充
    pub area: egui::Color32,
}

impl Theme {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                bg: egui::Color32::from_rgb(0x17, 0x18, 0x1C),
                card: egui::Color32::from_rgb(0x1E, 0x20, 0x25),
                hover: egui::Color32::from_rgb(0x2A, 0x2D, 0x33),
                input: egui::Color32::from_rgb(0x10, 0x11, 0x14),
                line: egui::Color32::from_rgba_premultiplied(26, 26, 26, 26),
                text: egui::Color32::from_rgb(0xF2, 0xF3, 0xF5),
                muted: egui::Color32::from_rgb(0x8A, 0x8D, 0x93),
                warn: egui::Color32::from_rgb(239, 159, 39),
                bad: egui::Color32::from_rgb(226, 75, 74),
                area: egui::Color32::from_rgba_unmultiplied(226, 75, 74, 36),
            }
        } else {
            Self {
                dark,
                bg: egui::Color32::from_rgb(0xF2, 0xF3, 0xF5),
                card: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
                hover: egui::Color32::from_rgb(0xE8, 0xEA, 0xED),
                input: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
                line: egui::Color32::from_rgba_premultiplied(0, 0, 0, 26),
                text: egui::Color32::from_rgb(0x1B, 0x1D, 0x22),
                muted: egui::Color32::from_rgb(0x6B, 0x6F, 0x76),
                warn: egui::Color32::from_rgb(0x85, 0x4F, 0x0B),
                bad: egui::Color32::from_rgb(0xA3, 0x2D, 0x2D),
                area: egui::Color32::from_rgba_unmultiplied(163, 45, 45, 30),
            }
        }
    }

    pub fn label(&self) -> &'static str {
        if self.dark { "深色" } else { "浅色" }
    }
}

/// 读取 Windows 系统主题；true = 深色。
/// 键不存在时按深色处理，和本程序原本的默认观感一致。
#[cfg(windows)]
pub fn read_system_dark() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme"))
        .map(|v| v == 0)
        .unwrap_or(true)
}

#[cfg(not(windows))]
pub fn read_system_dark() -> bool {
    true
}

/// 按设置决定深色/浅色：手动选过就听用户的，只有 system（或空值）才跟系统。
pub fn theme_dark_for(mode: &str) -> bool {
    match mode {
        "dark" => true,
        "light" => false,
        _ => read_system_dark(),
    }
}

/// 是否跟随系统配色。
pub fn follows_system(mode: &str) -> bool {
    !matches!(mode, "dark" | "light")
}

/// 菜单里显示的模式名。
pub fn theme_mode_label(mode: &str) -> &'static str {
    match mode {
        "dark" => "深色",
        "light" => "浅色",
        _ => "跟随系统",
    }
}

/// 把主题套到 egui 全局样式上。
pub fn apply_style(ctx: &egui::Context, th: &Theme) {
    let mut style = (*ctx.style()).clone();
    let v = &mut style.visuals;
    v.dark_mode = th.dark;
    v.panel_fill = th.bg;
    v.window_fill = th.card;
    v.extreme_bg_color = th.input;
    v.faint_bg_color = th.card;
    v.override_text_color = Some(th.text);
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(0.5_f32, th.line);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.inactive.bg_fill = th.card;
    v.widgets.inactive.weak_bg_fill = th.card;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, th.line);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.hovered.bg_fill = th.hover;
    v.widgets.hovered.weak_bg_fill = th.hover;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(
        0.5_f32,
        if th.dark {
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 60)
        } else {
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 50)
        },
    );
    // strong()/weak() 的文本不走 override_text_color，分别取 active/inactive 的字色
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.widgets.active.bg_fill = th.hover;
    v.widgets.active.weak_bg_fill = th.hover;
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, th.text);
    v.selection.bg_fill = th.area;
    v.selection.stroke = egui::Stroke::new(1.0_f32, th.bad);
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_modes_win_over_system() {
        assert!(theme_dark_for("dark"));
        assert!(!theme_dark_for("light"));
        assert!(follows_system("system"));
        assert!(!follows_system("light"));
        assert!(!follows_system("dark"));
    }

    #[test]
    fn labels_match_modes() {
        assert_eq!(theme_mode_label("system"), "跟随系统");
        assert_eq!(theme_mode_label("light"), "浅色");
        assert_eq!(theme_mode_label("dark"), "深色");
        assert_eq!(Theme::new(true).label(), "深色");
        assert_eq!(Theme::new(false).label(), "浅色");
    }
}
