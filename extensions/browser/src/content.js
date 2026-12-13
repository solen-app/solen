// Solen 内容脚本（自包含，无外部 import）：
// 1. 追踪 Option / Alt 修饰键，按下点击下载链接时即时通知后台放行给浏览器；
// 2. 扫描页面 <video>/<audio>/<source> 收集分辨率与时长；
// 3. 监听 EME encrypted 事件识别页面 DRM 保护并通知后台禁用下载。

(() => {
  const api = typeof globalThis.browser !== "undefined" ? globalThis.browser : globalThis.chrome;
  if (!api || !api.runtime) {
    return;
  }

  let lastAltNotifyAt = 0;

  function notifyAltBypass() {
    const now = Date.now();
    if (now - lastAltNotifyAt < 250) {
      return;
    }
    lastAltNotifyAt = now;
    try {
      api.runtime.sendMessage({ type: "alt_bypass" });
    } catch {
      // 扩展重载期间忽略
    }
  }

  window.addEventListener(
    "mousedown",
    (event) => {
      if (event.altKey) {
        notifyAltBypass();
      }
    },
    true,
  );

  window.addEventListener(
    "click",
    (event) => {
      if (event.altKey) {
        notifyAltBypass();
      }
    },
    true,
  );

  window.addEventListener(
    "keydown",
    (event) => {
      if (event.key === "Alt" || event.altKey) {
        notifyAltBypass();
      }
    },
    true,
  );

  function reportDrm(keySystem) {
    try {
      api.runtime.sendMessage({
        type: "drm_detected",
        keySystem: String(keySystem || "DRM"),
      });
    } catch {
      // 忽略扩展上下文失效
    }
  }

  // 监听媒体元素 EME encrypted 事件（Widevine / FairPlay / PlayReady 均会触发）
  document.addEventListener(
    "encrypted",
    (event) => {
      const target = event.target;
      const keySystem =
        (target && target.mediaKeys && target.mediaKeys.keySystem) ||
        event.initDataType ||
        "DRM";
      reportDrm(keySystem);
    },
    true,
  );

  // 扫描 DOM 媒体元素，提取分辨率、时长与非 blob 源地址
  function scanDomMedia() {
    const nodes = document.querySelectorAll("video, audio");
    if (nodes.length === 0) {
      return;
    }
    const items = [];
    for (const el of nodes) {
      const durationSec =
        Number.isFinite(el.duration) && el.duration > 0 ? Math.round(el.duration) : null;
      let quality = null;
      if (el instanceof HTMLVideoElement && el.videoWidth > 0 && el.videoHeight > 0) {
        quality = `${Math.min(el.videoWidth, el.videoHeight)}p`;
      }
      if (el.mediaKeys) {
        reportDrm("DRM");
      }
      const urls = new Set();
      if (el.currentSrc && /^https?:\/\//i.test(el.currentSrc)) {
        urls.add(el.currentSrc);
      }
      if (el.src && /^https?:\/\//i.test(el.src)) {
        urls.add(el.src);
      }
      for (const srcEl of el.querySelectorAll("source[src]")) {
        const src = srcEl.getAttribute("src");
        if (src) {
          try {
            const abs = new URL(src, location.href).href;
            if (/^https?:\/\//i.test(abs)) {
              urls.add(abs);
            }
          } catch {
            // 忽略无效相对地址
          }
        }
      }
      for (const url of urls) {
        items.push({ url, quality, durationSec });
      }
    }
    if (items.length > 0) {
      try {
        api.runtime.sendMessage({
          type: "dom_media",
          pageUrl: location.href,
          items,
        });
      } catch {
        // 忽略扩展上下文失效
      }
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", scanDomMedia, { once: true });
  } else {
    scanDomMedia();
  }
  document.addEventListener("loadedmetadata", scanDomMedia, true);
})();
