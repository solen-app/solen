//! 渲染 Windows Inno Setup 安装程序的日蚀背景图（`packaging/windows/installer-bg.png`）：
//! `cargo run -p solen-scene --example installer_bg -- packaging/windows/installer-bg.png`
//!
//! Inno Setup 向导客户区默认纵横比为 497:360（96 DPI 下 497×360），这里按 2x 渲染为 994×720 PNG：
//! 底色与日蚀主题（`0x04060A`）一致，日冕弧位于右下角（与设置页 C8 同一构图），左上与中间表单区域保持纯净深暗底以确保
//! 控件与文字清晰可读。

use std::path::Path;
use std::time::Duration;

use solen_scene::{Mode, Motion, Params, Renderer, Target, Theme};

/// 向导默认逻辑尺寸（Inno Setup `WizardKeepAspectRatio=yes` 基准 497:360）。
const WIDTH: f32 = 497.;
const HEIGHT: f32 = 360.;
/// 2 倍高清输出（994×720）。
const SCALE: f32 = 2.0;
/// 日蚀主题底色（与 `apps/desktop/src/theme.rs` 及 `packaging/windows/solen.iss` 一致）。
const ECLIPSE_BG: u32 = 0x04060A;
/// 日冕相位，与 `examples/frame.rs` 一致。
const PHASE: f32 = 0.3;

fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "packaging/windows/installer-bg.png".to_owned());
    let out = Path::new(&out);
    if let Some(parent) = out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).expect("创建背景图输出目录");
    }

    let mut motion = Motion::new();
    let target = Target {
        // 圆盘中心放在右侧偏下外侧，青蓝日冕光弧柔和铺展在右中偏下区域，避开底部操作按钮文字区
        center: [WIDTH + 68., HEIGHT + 42.],
        radius: 138.,
        mode: Mode::Settings,
    };
    motion.step(Some(&target), Theme::Eclipse, Duration::ZERO, true);
    let mut corona = motion.corona().expect("刚给过目标");
    corona.phase = PHASE;

    let mut renderer = Renderer::new().expect("建 GPU 背景渲染器");
    let params = Params {
        width: (WIDTH * SCALE) as u32,
        height: (HEIGHT * SCALE) as u32,
        scale: SCALE,
        corona,
        ground: srgb(ECLIPSE_BG),
    };
    let frame = renderer.render(&params).expect("渲染安装程序背景图");
    let mut rgba = frame.bgra;
    for pixel in rgba.chunks_mut(4) {
        pixel.swap(0, 2);
    }
    image::save_buffer(
        out,
        &rgba,
        frame.width,
        frame.height,
        image::ExtendedColorType::Rgba8,
    )
    .expect("写出安装程序背景图 PNG");
    println!(
        "已生成 {}（{}×{}）",
        out.display(),
        frame.width,
        frame.height
    );
}

fn srgb(hex: u32) -> [f32; 3] {
    [hex >> 16, hex >> 8, hex].map(|channel| (channel & 0xFF) as f32 / 255.)
}
