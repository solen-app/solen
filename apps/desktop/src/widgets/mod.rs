//! 基础部件：按钮、选项与「选中」的画法、输入框与键帽、圆环、步骤条、读数与速度折线、信号时间线、文字。
//!
//! 圆角两档：控件 [`CONTROL_RADIUS`]（按钮、输入框、列表行、选项），容器 [`CONTAINER_RADIUS`]（面板、网页框、弹出
//! 面板）；键帽 [`KEY_RADIUS`]。颜色只取 [`crate::theme`] 的角色，部件不发光。

mod button;
mod choice;
pub mod dropdown;
mod field;
mod record;
pub mod ring;
mod stats;
mod steps;
mod text;

use gpui_kit::{KeyDownEvent, StyleRefinement, Styled as _};

use crate::theme;

pub use button::{Button, Kind, Size};
pub use choice::{Toward, chip, chip_disabled, lit};
pub use dropdown::{
    AnchorStore, DropdownAlign, DropdownPlacement, anchor_probe, apply_dropdown_placement,
    compute_dropdown_placement,
};
pub use field::{caption, field, input_frame, input_frame_focused, kbd, pastes_over};
pub use record::{Line, record};
pub use stats::{Stat, stats, stats_with_limit};
pub use steps::{Step, steps};
pub use text::{check_line, copy_link, dot, error_text, mono, note, typeset};

/// 键盘可激活控件（按钮、选项芯片、导航项）的键盘上下文：用于在 `Shell` 全局 `Enter`/`Space` 快捷键中排除，
/// 避免聚焦到按钮或次级控件按 `Enter`/`Space` 时被外层 `Primary`/`TogglePause` 抢先吞掉。
pub const CONTROL_CONTEXT: &str = "Control";

/// 键盘焦点环样式（仅由 `focus_visible` 在键盘 `Tab`/`Shift+Tab` 导航时应用，鼠标点击不常亮）：
/// 遵循单一光源原则，无外发光与内发光，仅以 2px 主题高光色描边保证日蚀与血月双主题高对比度。
pub fn focus_ring_style(style: StyleRefinement) -> StyleRefinement {
    style.border_2().border_color(theme::focus_ring())
}

/// 判断按键事件是否为无修饰键的键盘激活键（`enter` 或 `space`）。
pub fn is_keyboard_activate(event: &KeyDownEvent) -> bool {
    let mods = &event.keystroke.modifiers;
    !mods.control
        && !mods.alt
        && !mods.platform
        && !mods.function
        && !mods.shift
        && matches!(event.keystroke.key.as_str(), "enter" | "space")
}

/// 判断按键事件是否为无修饰键的 `enter` 键（供任务行选中等不占用 `space` 的场景使用）。
pub fn is_keyboard_enter(event: &KeyDownEvent) -> bool {
    let mods = &event.keystroke.modifiers;
    !mods.control
        && !mods.alt
        && !mods.platform
        && !mods.function
        && !mods.shift
        && event.keystroke.key == "enter"
}

/// 控件的圆角：按钮、输入框、列表行、选项。
pub const CONTROL_RADIUS: f32 = 10.;
/// 容器的圆角：面板、网页框、弹出面板。
pub const CONTAINER_RADIUS: f32 = 16.;
/// 键帽的圆角。
pub const KEY_RADIUS: f32 = 6.;
/// 小标题（11 号字）的行高。
pub const CAPTION_LINE: f32 = 16.;
/// 正文（13 号字）的行高。
pub const TEXT_LINE: f32 = 20.;
/// 界面的字体（随应用打包，见 assets/fonts）；中文落到系统字体。
pub const SANS: &str = "Geist";
/// 等宽的字体：地址、路径、时刻、键帽。
pub const MONO: &str = "Geist Mono";
