//! GPUI 没开放、桌面应用又要用的 macOS 应用级接口。别的平台上这个 crate 是空的。

#[cfg(target_os = "macos")]
mod disk_access;
#[cfg(target_os = "macos")]
mod safari;
#[cfg(target_os = "macos")]
mod terminate;

#[cfg(target_os = "macos")]
pub use disk_access::{
    GuideContent, GuideEvent, GuidePalette, Rect, compute_panel_origin,
    flush_background_frame_then, guide_window_number, hide_guide, is_guide_visible,
    park_background_test_window, quartz_to_appkit, reposition_guide_beside_settings,
    set_guide_handler, show_guide, update_guide,
};
#[cfg(target_os = "macos")]
pub use safari::{SAFARI_EXTENSION_BUNDLE_ID, open_safari_extension_preferences};
#[cfg(target_os = "macos")]
pub use terminate::{Error, Reply, ask_before_terminate, install, reply_to_terminate};
