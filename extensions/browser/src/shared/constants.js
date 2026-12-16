// Solen 浏览器扩展共享常量（与主程序 crates/app/src/browser.rs 保持一致）。

export const NATIVE_HOST_NAME = "org.solenapp.solen";
export const EXTENSION_VERSION = "0.7.1";
export const MIN_EXTENSION_VERSION = "0.7.1";

export const DEFAULT_RULES = Object.freeze({
  autoTakeover: true,
  minSizeBytes: 2_000_000,
  extensions: [
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst",
    "dmg", "pkg", "exe", "msi", "deb", "rpm", "appimage", "iso", "img", "apk",
    "mp4", "mkv", "webm", "mov", "avi", "flv", "ts",
    "mp3", "m4a", "opus", "flac", "wav",
    "pdf", "epub",
  ],
  excludedSites: [],
});

export const CONTEXT_MENU_DOWNLOAD_ID = "solen-download-single";
export const CONTEXT_MENU_DOWNLOAD_ALL_ID = "solen-download-all-links";

// 与宿主 crates/app/src/intake.rs 的 MAX_LINES 保持一致
export const MAX_BATCH_ITEMS = 2000;

// 普通窗口持久化「已关闭视频悬浮按钮的站点」键名（无痕/私密窗口严禁写入 storage.local）
export const STORAGE_KEY_OVERLAY_DISABLED_HOSTS = "solenOverlayDisabledHosts";

// 视频悬浮按钮最小逻辑尺寸阈值（像素），过滤小图标与装饰性动画视频
export const VIDEO_OVERLAY_MIN_WIDTH = 200;
export const VIDEO_OVERLAY_MIN_HEIGHT = 120;

// Option/Alt 按住点击下载的临时放行窗口（毫秒）
export const ALT_BYPASS_WINDOW_MS = 2000;

// HTTP 请求方法短期记忆窗口（毫秒），用于识别非幂等 POST 下载并放行给浏览器
export const METHOD_CACHE_TTL_MS = 30_000;

// 每个标签页最多保留的嗅探媒体条数
export const MAX_MEDIA_PER_TAB = 64;
