// Solen 内容脚本（自包含，无外部 import）：
// 1. 追踪 Option / Alt 修饰键，按下点击下载链接时即时通知后台放行给浏览器；
// 2. 扫描页面 <video>/<audio>/<source> 收集分辨率（精确宽高）与时长；
// 3. 监听 EME encrypted 事件识别页面与单视频 DRM 保护并通知后台禁用下载；
// 4. 响应右键「下载全部链接」采集当前选区（优先）或整页链接；
// 5. 使用 Shadow DOM 为页面可见且尺寸达标的 <video> 注入克制的悬浮下载操作条（不污染页面样式、不遮挡原生控制栏与全屏、支持一键在此网站关闭）。

(() => {
  const api = typeof globalThis.browser !== "undefined" ? globalThis.browser : globalThis.chrome;
  if (!api || !api.runtime) {
    return;
  }

  const VIDEO_MIN_WIDTH = 200;
  const VIDEO_MIN_HEIGHT = 120;
  const OVERLAY_HOST_TAG = "solen-video-overlay-root";

  function msg(key, substitutions, fallback) {
    try {
      const text = api.i18n?.getMessage?.(key, substitutions);
      if (text) return text;
    } catch {
      // 扩展上下文失效时使用回退文案
    }
    return fallback;
  }

  function sendBg(payload) {
    try {
      if (typeof globalThis.browser !== "undefined") {
        return api.runtime.sendMessage(payload);
      }
      return new Promise((resolve) => {
        api.runtime.sendMessage(payload, (res) => {
          if (api.runtime.lastError) {
            resolve(null);
          } else {
            resolve(res ?? null);
          }
        });
      });
    } catch {
      return Promise.resolve(null);
    }
  }

  // ---------- 1. Option / Alt 临时放行 ----------

  // 点击前通知后台，避免同一标签页紧接着的普通下载也被放行。
  function notifyAltBypass(event) {
    if (!event.isTrusted) return;
    const link = event.composedPath().find((node) => node instanceof HTMLAnchorElement);
    const href = link?.href?.split("#")[0] || "";
    // 按钮与页内锚点可能由点击事件生成下载地址，下一次普通点击会清除这次放行。
    const target = /^https?:\/\//i.test(href) && href !== location.href.split("#")[0] ? href : "";
    void sendBg({ type: "alt_bypass", enabled: event.altKey, url: target }).catch((err) => {
      window.reportError(err);
    });
  }

  window.addEventListener("mousedown", notifyAltBypass, true);
  window.addEventListener("click", notifyAltBypass, true);

  // ---------- 2. EME DRM 与 DOM 媒体扫描 ----------

  /** @type {WeakSet<HTMLMediaElement>} 明确触发过 EME / mediaKeys 的单个媒体元素 */
  const drmElements = new WeakSet();

  function reportDrm(keySystem, targetEl) {
    if (targetEl instanceof HTMLMediaElement) {
      drmElements.add(targetEl);
    }
    overlayState.drmDetected = true;
    if (keySystem && !overlayState.drmSystem) {
      overlayState.drmSystem = String(keySystem);
    }
    try {
      api.runtime.sendMessage({
        type: "drm_detected",
        keySystem: String(keySystem || "DRM"),
      });
    } catch {
      // 忽略扩展上下文失效
    }
    scheduleOverlaySync();
  }

  document.addEventListener(
    "encrypted",
    (event) => {
      const target = event.target;
      const keySystem =
        (target && target.mediaKeys && target.mediaKeys.keySystem) ||
        event.initDataType ||
        "DRM";
      reportDrm(keySystem, target instanceof HTMLMediaElement ? target : null);
    },
    true,
  );

  function extractMediaElementUrls(el) {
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
    return Array.from(urls);
  }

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
      let width = null;
      let height = null;
      if (el instanceof HTMLVideoElement && el.videoWidth > 0 && el.videoHeight > 0) {
        width = el.videoWidth;
        height = el.videoHeight;
        quality = `${Math.min(width, height)}p`;
      }
      if (el.mediaKeys) {
        reportDrm(el.mediaKeys.keySystem || "DRM", el);
      }
      const urls = extractMediaElementUrls(el);
      for (const url of urls) {
        const heading = el.previousElementSibling;
        const title = (el.getAttribute("aria-label") || el.title ||
          (heading?.matches("h1,h2,h3,h4,h5,h6") ? heading.textContent : "")).replace(/\s+/g, " ").trim().slice(0, 64);
        const current = url === el.currentSrc;
        items.push({ url, title, ...(current ? { quality, width, height, durationSec } : {}) });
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
    scheduleOverlaySync();
  }

  // ---------- 3. 页面 / 选区链接采集（右键「下载全部链接」） ----------

  function extractAnchorEntry(el) {
    const rawHref = el.getAttribute("href") || el.href || "";
    const trimmed = String(rawHref).trim();
    if (!trimmed) return null;
    return {
      href: trimmed,
      text: (el.textContent || el.getAttribute("title") || el.getAttribute("aria-label") || "").trim(),
      download: el.getAttribute("download") || "",
    };
  }

  function collectSelectionLinks() {
    const sel = window.getSelection?.();
    if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
      return [];
    }
    const entries = [];
    const seenNodes = new Set();
    for (let i = 0; i < sel.rangeCount; i++) {
      const range = sel.getRangeAt(i);
      const ancestor = range.commonAncestorContainer;
      const rootEl = ancestor.nodeType === Node.ELEMENT_NODE ? ancestor : ancestor.parentElement;
      if (!rootEl) continue;
      // 若选区落在一个 <a> 内部，直接采集该 <a>
      const closestAnchor = rootEl.closest?.("a[href], area[href]");
      if (closestAnchor && !seenNodes.has(closestAnchor)) {
        seenNodes.add(closestAnchor);
        const item = extractAnchorEntry(closestAnchor);
        if (item) entries.push(item);
      }
      const candidates = rootEl.querySelectorAll?.("a[href], area[href]") || [];
      for (const node of candidates) {
        if (seenNodes.has(node)) continue;
        let intersects = false;
        try {
          intersects = range.intersectsNode(node);
        } catch {
          intersects = false;
        }
        if (intersects) {
          seenNodes.add(node);
          const item = extractAnchorEntry(node);
          if (item) entries.push(item);
        }
      }
    }
    return entries;
  }

  function collectPageLinks(selectionOnly = false) {
    const fromSelection = collectSelectionLinks();
    if (fromSelection.length > 0 || selectionOnly) {
      return { fromSelection: true, links: fromSelection };
    }
    const entries = [];
    for (const el of document.querySelectorAll("a[href], area[href]")) {
      const item = extractAnchorEntry(el);
      if (item) entries.push(item);
    }
    return { fromSelection: false, links: entries };
  }

  // ---------- 4. Shadow DOM 视频悬浮下载条 ----------

  const overlayState = {
    initialized: false,
    enabled: false,
    drmDetected: false,
    drmSystem: null,
    media: [],
  };

  /** @type {HTMLElement | null} */
  let overlayRootHost = null;
  /** @type {ShadowRoot | null} */
  let overlayShadow = null;
  /** @type {HTMLElement | null} */
  let overlayLayer = null;
  /** @type {Map<HTMLVideoElement, { bar: HTMLElement, menu: HTMLElement, menuOpen: boolean, feedbackTimer: number | null, feedbackText: string, feedbackErr: boolean, signature: string }>} */
  const videoOverlays = new Map();
  let syncRaf = 0;

  function isInFullscreen() {
    return Boolean(document.fullscreenElement || document.webkitFullscreenElement);
  }

  function formatShortBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0) return "";
    const units = ["B", "KB", "MB", "GB"];
    let val = bytes;
    let idx = 0;
    while (idx < units.length - 1 && Math.round(val * 10) / 10 >= 1000) {
      val /= 1000;
      idx += 1;
    }
    return idx === 0 ? `${Math.round(val)} B` : `${val.toFixed(1)} ${units[idx]}`;
  }

  function formatShortDuration(sec) {
    if (!Number.isFinite(sec) || sec <= 0) return "";
    const total = Math.round(sec);
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    const pad = (n) => String(n).padStart(2, "0");
    return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
  }

  function ensureOverlayHost() {
    if (overlayShadow && overlayLayer && overlayRootHost?.isConnected) {
      return overlayLayer;
    }
    if (!document.documentElement) {
      return null;
    }
    overlayRootHost = document.createElement(OVERLAY_HOST_TAG);
    overlayRootHost.style.cssText =
      "position:fixed;inset:0;width:0;height:0;overflow:visible;pointer-events:none;z-index:2147483646;";
    overlayShadow = overlayRootHost.attachShadow({ mode: "closed" });

    const style = document.createElement("style");
    style.textContent = `
      :host { all: initial; }
      .layer {
        position: fixed;
        inset: 0;
        pointer-events: none;
        font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Noto Sans CJK SC", sans-serif;
        font-size: 12px;
        line-height: 1.35;
        color: rgba(242, 245, 250, 0.96);
      }
      .bar {
        position: fixed;
        pointer-events: auto;
        display: inline-flex;
        align-items: center;
        gap: 4px;
        padding: 4px 6px;
        border-radius: 10px;
        background: rgba(11, 14, 20, 0.84);
        border: 1px solid rgba(255, 255, 255, 0.14);
        backdrop-filter: blur(10px);
        -webkit-backdrop-filter: blur(10px);
        opacity: 0.78;
        transition: opacity 150ms ease, border-color 150ms ease;
        user-select: none;
        box-sizing: border-box;
      }
      .bar:hover, .bar.active {
        opacity: 1;
        border-color: rgba(56, 189, 248, 0.45);
      }
      .btn {
        appearance: none;
        border: none;
        margin: 0;
        padding: 4px 8px;
        border-radius: 7px;
        background: transparent;
        color: rgba(242, 245, 250, 0.92);
        font: inherit;
        font-size: 11.5px;
        font-weight: 500;
        cursor: pointer;
        white-space: nowrap;
        display: inline-flex;
        align-items: center;
        gap: 4px;
      }
      .btn:hover:not(:disabled) {
        background: rgba(255, 255, 255, 0.1);
      }
      .btn.primary {
        background: #38bdf8;
        color: #061018;
        font-weight: 600;
      }
      .btn.primary:hover:not(:disabled) {
        background: #5ccbfa;
      }
      .btn.subtle {
        color: rgba(242, 245, 250, 0.68);
        padding: 4px 6px;
      }
      .btn:disabled {
        opacity: 0.55;
        cursor: not-allowed;
      }
      .divider {
        width: 1px;
        height: 14px;
        background: rgba(255, 255, 255, 0.12);
        margin: 0 2px;
      }
      .badge-drm {
        padding: 3px 7px;
        border-radius: 7px;
        background: rgba(248, 113, 113, 0.16);
        color: #f87171;
        font-size: 11px;
        font-weight: 600;
        white-space: nowrap;
      }
      .status-pill {
        padding: 3px 7px;
        font-size: 11px;
        color: #38bdf8;
        white-space: nowrap;
      }
      .status-pill.err {
        color: #f59e0b;
      }
      .menu {
        position: absolute;
        top: calc(100% + 6px);
        right: 0;
        min-width: 240px;
        max-width: 320px;
        max-height: 240px;
        overflow-y: auto;
        padding: 6px;
        border-radius: 12px;
        background: rgba(11, 14, 20, 0.94);
        border: 1px solid rgba(255, 255, 255, 0.14);
        backdrop-filter: blur(12px);
        -webkit-backdrop-filter: blur(12px);
        display: flex;
        flex-direction: column;
        gap: 4px;
        box-sizing: border-box;
      }
      .menu.hidden {
        display: none;
      }
      .menu-item {
        appearance: none;
        border: 1px solid transparent;
        background: rgba(255, 255, 255, 0.03);
        color: rgba(242, 245, 250, 0.94);
        border-radius: 8px;
        padding: 6px 8px;
        text-align: left;
        cursor: pointer;
        font: inherit;
        display: flex;
        flex-direction: column;
        gap: 2px;
      }
      .menu-item:hover {
        border-color: rgba(56, 189, 248, 0.45);
        background: rgba(56, 189, 248, 0.12);
      }
      .menu-name {
        font-size: 11.5px;
        font-weight: 500;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
      }
      .menu-meta {
        font-size: 10.5px;
        color: rgba(242, 245, 250, 0.64);
        font-variant-numeric: tabular-nums;
      }
      .menu-batch {
        margin-top: 2px;
        border-top: 1px solid rgba(255, 255, 255, 0.1);
        padding-top: 6px;
      }
      .menu-batch .btn {
        width: 100%;
        justify-content: center;
      }
    `;
    overlayLayer = document.createElement("div");
    overlayLayer.className = "layer";
    overlayShadow.appendChild(style);
    overlayShadow.appendChild(overlayLayer);
    document.documentElement.appendChild(overlayRootHost);
    return overlayLayer;
  }

  function destroyAllOverlays() {
    for (const entry of videoOverlays.values()) {
      if (entry.feedbackTimer) clearTimeout(entry.feedbackTimer);
      entry.bar.remove();
    }
    videoOverlays.clear();
    if (overlayRootHost) {
      overlayRootHost.remove();
      overlayRootHost = null;
      overlayShadow = null;
      overlayLayer = null;
    }
  }

  const DIRECT_DOWNLOADABLE_FORMATS = {
    m3u8: "HLS",
    mpd: "DASH",
    mp4: "MP4",
    m4v: "MP4",
    m4a: "M4A",
    webm: "WEBM",
    mkv: "MKV",
    mov: "MOV",
    mp3: "MP3",
    opus: "OPUS",
    ogg: "OPUS",
  };
  const SEGMENT_EXT_RE = /\.(m4s|cmfv|cmfa|cmft|ts)(\?|#|$)/i;
  const INIT_SEGMENT_RE = /(?:^|[/_-])(init|seg|chunk|frag)[_-]?\d*\.(mp4|m4s|m4v|m4a)(\?|#|$)/i;

  function classifyDirectDownloadableUrl(rawUrl) {
    let parsed;
    try {
      parsed = new URL(rawUrl);
    } catch {
      return null;
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return null;
    }
    const pathname = parsed.pathname.toLowerCase();
    const lastSeg = pathname.split("/").filter(Boolean).pop() || "";
    const dot = lastSeg.lastIndexOf(".");
    const ext = dot > 0 ? lastSeg.slice(dot + 1) : "";
    if (SEGMENT_EXT_RE.test(pathname) && ext !== "m3u8" && ext !== "mpd") {
      return null;
    }
    if ((ext === "mp4" || ext === "m4v" || ext === "m4a") && INIT_SEGMENT_RE.test(pathname)) {
      return null;
    }
    if (lastSeg.includes("format=mpd")) return "DASH";
    if (lastSeg.includes("format=m3u8")) return "HLS";
    return Object.prototype.hasOwnProperty.call(DIRECT_DOWNLOADABLE_FORMATS, ext)
      ? DIRECT_DOWNLOADABLE_FORMATS[ext]
      : null;
  }

  function computeVideoOverlayPosition(video) {
    if (!video || !video.isConnected || isInFullscreen()) {
      return null;
    }
    const style = window.getComputedStyle(video);
    if (
      !style ||
      style.display === "none" ||
      style.visibility === "hidden" ||
      parseFloat(style.opacity || "1") <= 0.05
    ) {
      return null;
    }
    const rect = video.getBoundingClientRect();
    if (rect.width < VIDEO_MIN_WIDTH || rect.height < VIDEO_MIN_HEIGHT) {
      return null;
    }
    const visTop = Math.max(0, rect.top);
    const visBottom = Math.min(window.innerHeight, rect.bottom);
    const visLeft = Math.max(0, rect.left);
    const visRight = Math.min(window.innerWidth, rect.right);
    if (visBottom - visTop < 96 || visRight - visLeft < 160) {
      return null;
    }
    const BAR_HEIGHT = 34;
    const BOTTOM_CONTROLS_RESERVE = 56;
    const minTop = Math.max(8, rect.top + 10);
    const maxTop = Math.min(
      window.innerHeight - BAR_HEIGHT - 8,
      rect.bottom - BOTTOM_CONTROLS_RESERVE - BAR_HEIGHT,
    );
    if (minTop > maxTop) {
      return null;
    }
    const right = Math.max(8, window.innerWidth - Math.min(window.innerWidth, rect.right) + 10);
    return {
      top: Math.round(minTop),
      right: Math.round(right),
    };
  }

  function resolveCandidatesForVideo(video) {
    const directUrls = extractMediaElementUrls(video);
    const directSet = new Set(directUrls);
    const known = Array.isArray(overlayState.media) ? overlayState.media : [];
    const knownByUrl = new Map();
    for (const item of known) {
      if (item && item.url) knownByUrl.set(item.url, item);
    }

    const matchedDrmItem =
      directUrls.map((u) => knownByUrl.get(u)).find((i) => i && (i.drm || i.status === "drm")) ||
      (directUrls.length === 0 ? known.find((i) => i && (i.drm || i.status === "drm")) : null);
    const videoDrm = Boolean(
      video.mediaKeys || drmElements.has(video) || overlayState.drmDetected || matchedDrmItem,
    );
    if (videoDrm) {
      return {
        drm: true,
        drmSystem: matchedDrmItem?.drmSystem || overlayState.drmSystem || "DRM",
        downloadable: [],
      };
    }

    const downloadable = known
      .filter((item) => item && item.status === "supported" && !item.drm && item.downloadable !== false)
      .filter((item) => directSet.has(item.url) || (!directSet.size && document.querySelectorAll("video").length === 1))
      .slice();

    // 仅对后台尚未收录且命中可下载白名单（排除 FLV / 切片 / 未知格式）的直链补充候选；
    // 已在 knownByUrl 中标记为 drm 或 detected-only 的条目绝不允许伪装为 supported。
    for (const url of directUrls) {
      if (knownByUrl.has(url)) {
        continue;
      }
      const fmt = classifyDirectDownloadableUrl(url);
      if (!fmt) {
        continue;
      }
      const seg = url.split("?")[0].split("/").filter(Boolean).pop() || "video";
      downloadable.push({
        url,
        filename: seg,
        format: fmt,
        quality:
          video.videoWidth > 0 && video.videoHeight > 0
            ? `${Math.min(video.videoWidth, video.videoHeight)}p`
            : null,
        durationSec:
          Number.isFinite(video.duration) && video.duration > 0 ? Math.round(video.duration) : null,
        sizeBytes: null,
        status: "supported",
        downloadable: true,
        drm: false,
      });
    }

    const score = (item) => {
      if (Number.isFinite(item?.height) && item.height > 0) return Number(item.height);
      const m = String(item?.quality || "").match(/(\d+)p/i);
      return m ? Number(m[1]) : 0;
    };
    downloadable.sort((a, b) => {
      const aHit = directSet.has(a.url) ? 1 : 0;
      const bHit = directSet.has(b.url) ? 1 : 0;
      if (aHit !== bHit) return bHit - aHit;
      const qDiff = score(b) - score(a);
      if (qDiff !== 0) return qDiff;
      return (b.sizeBytes || 0) - (a.sizeBytes || 0);
    });
    return { drm: false, drmSystem: null, downloadable };
  }

  function setEntryFeedback(entry, text, isErr) {
    if (entry.feedbackTimer) clearTimeout(entry.feedbackTimer);
    entry.feedbackText = text;
    entry.feedbackErr = Boolean(isErr);
    entry.feedbackTimer = window.setTimeout(() => {
      entry.feedbackText = "";
      entry.feedbackErr = false;
      entry.feedbackTimer = null;
      scheduleOverlaySync();
    }, 2600);
    scheduleOverlaySync();
  }

  function renderVideoBarContent(video, entry, candidates) {
    const { bar, menu } = entry;
    bar.replaceChildren();
    menu.replaceChildren();
    bar.classList.toggle("active", Boolean(entry.menuOpen));

    if (entry.feedbackText) {
      const pill = document.createElement("span");
      pill.className = entry.feedbackErr ? "status-pill err" : "status-pill";
      pill.textContent = entry.feedbackText;
      bar.appendChild(pill);
    } else if (candidates.drm) {
      const badge = document.createElement("span");
      badge.className = "badge-drm";
      badge.textContent = candidates.drmSystem
        ? `DRM (${candidates.drmSystem})`
        : msg("overlayDrmLabel", undefined, "DRM · Unavailable");
      bar.appendChild(badge);
    } else if (candidates.downloadable.length > 0) {
      const best = candidates.downloadable[0];
      const dlBtn = document.createElement("button");
      dlBtn.type = "button";
      dlBtn.className = "btn primary";
      dlBtn.textContent = best.quality
        ? `${msg("overlayBtnDownload", undefined, "Download with Solen")} · ${best.quality}`
        : msg("overlayBtnDownload", undefined, "Download with Solen");
      dlBtn.addEventListener("click", async (ev) => {
        ev.stopPropagation();
        ev.preventDefault();
        entry.menuOpen = false;
        dlBtn.disabled = true;
        const reply = await sendBg({
          type: "overlay_download_media",
          url: best.url,
          filename: best.filename || "",
        });
        if (reply && reply.ok && reply.accepted) {
          setEntryFeedback(entry, msg("overlaySent", undefined, "Sent to Solen"), false);
        } else if (reply && reply.code === "app-not-running") {
          setEntryFeedback(entry, msg("overlayErrorNotRunning", undefined, "Solen is not running"), true);
        } else {
          setEntryFeedback(entry, reply?.message || msg("errRequestFailed", undefined, "Request failed"), true);
        }
      });
      bar.appendChild(dlBtn);

      if (candidates.downloadable.length > 1) {
        const streamsBtn = document.createElement("button");
        streamsBtn.type = "button";
        streamsBtn.className = "btn";
        streamsBtn.textContent = `${msg(
          "overlayBtnStreams",
          [String(candidates.downloadable.length)],
          `Streams (${candidates.downloadable.length})`,
        )} ▾`;
        streamsBtn.addEventListener("click", (ev) => {
          ev.stopPropagation();
          ev.preventDefault();
          entry.menuOpen = !entry.menuOpen;
          scheduleOverlaySync();
        });
        bar.appendChild(streamsBtn);

        for (const item of candidates.downloadable) {
          const opt = document.createElement("button");
          opt.type = "button";
          opt.className = "menu-item";
          const nameEl = document.createElement("div");
          nameEl.className = "menu-name";
          nameEl.textContent = item.filename || item.url;
          const metaParts = [item.format || "MEDIA"];
          if (item.quality) metaParts.push(item.quality);
          const dur = formatShortDuration(item.durationSec);
          if (dur) metaParts.push(dur);
          const sz = formatShortBytes(item.sizeBytes);
          if (sz) metaParts.push(sz);
          const metaEl = document.createElement("div");
          metaEl.className = "menu-meta";
          metaEl.textContent = metaParts.join(" · ");
          opt.appendChild(nameEl);
          opt.appendChild(metaEl);
          opt.addEventListener("click", async (ev) => {
            ev.stopPropagation();
            ev.preventDefault();
            entry.menuOpen = false;
            const reply = await sendBg({
              type: "overlay_download_media",
              url: item.url,
              filename: item.filename || "",
            });
            if (reply && reply.ok && reply.accepted) {
              setEntryFeedback(entry, msg("overlaySent", undefined, "Sent to Solen"), false);
            } else if (reply && reply.code === "app-not-running") {
              setEntryFeedback(entry, msg("overlayErrorNotRunning", undefined, "Solen is not running"), true);
            } else {
              setEntryFeedback(entry, reply?.message || msg("errRequestFailed", undefined, "Request failed"), true);
            }
          });
          menu.appendChild(opt);
        }

        const batchWrap = document.createElement("div");
        batchWrap.className = "menu-batch";
        const batchBtn = document.createElement("button");
        batchBtn.type = "button";
        batchBtn.className = "btn primary";
        batchBtn.textContent = msg(
          "overlayBtnBatchAll",
          [String(candidates.downloadable.length)],
          `Batch preview all (${candidates.downloadable.length})`,
        );
        batchBtn.addEventListener("click", async (ev) => {
          ev.stopPropagation();
          ev.preventDefault();
          entry.menuOpen = false;
          const reply = await sendBg({
            type: "overlay_download_batch",
            urls: candidates.downloadable.map((i) => i.url),
          });
          if (reply && reply.ok && reply.accepted) {
            setEntryFeedback(entry, msg("btnBatchSent", undefined, "Sent to batch preview"), false);
          } else if (reply && reply.code === "app-not-running") {
            setEntryFeedback(entry, msg("overlayErrorNotRunning", undefined, "Solen is not running"), true);
          } else {
            setEntryFeedback(entry, reply?.message || msg("errRequestFailed", undefined, "Request failed"), true);
          }
        });
        batchWrap.appendChild(batchBtn);
        menu.appendChild(batchWrap);
      }
    }

    const divider = document.createElement("span");
    divider.className = "divider";
    bar.appendChild(divider);

    const disableBtn = document.createElement("button");
    disableBtn.type = "button";
    disableBtn.className = "btn subtle";
    disableBtn.textContent = msg("overlayBtnDisableSite", undefined, "Hide on this site");
    disableBtn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      ev.preventDefault();
      overlayState.enabled = false;
      destroyAllOverlays();
      await sendBg({
        type: "overlay_set_site_enabled",
        enabled: false,
        pageUrl: location.href,
      });
    });
    bar.appendChild(disableBtn);

    menu.classList.toggle("hidden", !entry.menuOpen || candidates.downloadable.length <= 1);
    bar.appendChild(menu);
  }

  function buildOverlaySignature(entry, candidates) {
    const itemsSig = candidates.downloadable
      .map((i) => `${i.url}|${i.quality || ""}|${i.sizeBytes || ""}|${i.durationSec || ""}|${i.format || ""}`)
      .join(";");
    return `${candidates.drm ? "1" : "0"}|${candidates.drmSystem || ""}|${entry.menuOpen ? "1" : "0"}|${entry.feedbackText}|${entry.feedbackErr ? "1" : "0"}|${itemsSig}`;
  }

  function syncVideoOverlays() {
    syncRaf = 0;
    if (!overlayState.enabled || isInFullscreen()) {
      destroyAllOverlays();
      return;
    }
    const videos = Array.from(document.querySelectorAll("video"));
    const activeVideos = new Set();

    for (const video of videos) {
      const pos = computeVideoOverlayPosition(video);
      if (!pos) continue;
      const candidates = resolveCandidatesForVideo(video);
      if (!candidates.drm && candidates.downloadable.length === 0) {
        continue;
      }
      const layer = ensureOverlayHost();
      if (!layer) return;

      activeVideos.add(video);
      let entry = videoOverlays.get(video);
      if (!entry) {
        const bar = document.createElement("div");
        bar.className = "bar";
        const menu = document.createElement("div");
        menu.className = "menu hidden";
        layer.appendChild(bar);
        entry = {
          bar,
          menu,
          menuOpen: false,
          feedbackTimer: null,
          feedbackText: "",
          feedbackErr: false,
          signature: "",
        };
        videoOverlays.set(video, entry);
      }

      entry.bar.style.top = `${pos.top}px`;
      entry.bar.style.right = `${pos.right}px`;
      const nextSig = buildOverlaySignature(entry, candidates);
      if (nextSig !== entry.signature) {
        entry.signature = nextSig;
        renderVideoBarContent(video, entry, candidates);
      }
    }

    for (const [video, entry] of Array.from(videoOverlays.entries())) {
      if (!activeVideos.has(video)) {
        if (entry.feedbackTimer) clearTimeout(entry.feedbackTimer);
        entry.bar.remove();
        videoOverlays.delete(video);
      }
    }
    if (videoOverlays.size === 0 && overlayRootHost) {
      destroyAllOverlays();
    }
  }

  function scheduleOverlaySync() {
    if (syncRaf) return;
    syncRaf = window.requestAnimationFrame(syncVideoOverlays);
  }

  async function initOverlayState() {
    if (overlayState.initialized) return;
    overlayState.initialized = true;
    const res = await sendBg({ type: "overlay_get_state", pageUrl: location.href });
    if (res && res.ok) {
      overlayState.enabled = Boolean(res.enabled);
      overlayState.drmDetected = Boolean(res.drmDetected);
      overlayState.drmSystem = res.drmSystem || null;
      overlayState.media = Array.isArray(res.media) ? res.media : [];
      scheduleOverlaySync();
    }
  }

  // 交接结果独立于视频悬浮按钮。快速连续下载时只保留最新提示。
  let notice = null;
  let noticeTimer;
  function showDownloadFeedback(message) {
    if (window !== window.top || !document.documentElement || location.href !== message.pageUrl) return false;
    clearTimeout(noticeTimer);
    notice?.remove();
    notice = document.createElement("div");
    notice.style.cssText =
      "all:initial!important;position:fixed!important;top:18px!important;right:18px!important;z-index:2147483647!important;pointer-events:none!important;";
    const panel = document.createElement("div");
    panel.setAttribute("role", message.ok ? "status" : "alert");
    panel.style.cssText =
      "box-sizing:border-box;max-width:min(420px,calc(100vw - 36px));padding:12px 16px;border-radius:12px;" +
      "font:500 14px/1.5 system-ui,sans-serif;overflow-wrap:anywhere;background:#192432;color:white;" +
      "box-shadow:0 6px 24px #0003;border-left:4px solid " + (message.ok ? "#59dbbb" : "#ffbb65");
    panel.textContent = message.text;
    notice.attachShadow({ mode: "closed" }).appendChild(panel);
    document.documentElement.appendChild(notice);
    noticeTimer = window.setTimeout(() => {
      notice.remove();
      notice = null;
    }, message.ok ? 4500 : 8000);
    return true;
  }

  // ---------- 5. 来自后台的消息响应 ----------

  api.runtime.onMessage.addListener((message, _sender, sendResponse) => {
    if (!message || typeof message !== "object") {
      return false;
    }
    if (message.type === "download_feedback") {
      sendResponse({ ok: showDownloadFeedback(message) });
      return false;
    }
    if (message.type === "collect_page_links") {
      const result = collectPageLinks(Boolean(message.selectionOnly));
      sendResponse({ ok: true, ...result });
      return false;
    }
    if (message.type === "overlay_state_updated") {
      overlayState.enabled = Boolean(message.enabled);
      if (!overlayState.enabled) {
        destroyAllOverlays();
      } else {
        scheduleOverlaySync();
      }
      sendResponse({ ok: true });
      return false;
    }
    if (message.type === "overlay_media_updated") {
      overlayState.drmDetected = Boolean(message.drmDetected);
      overlayState.drmSystem = message.drmSystem || null;
      overlayState.media = Array.isArray(message.media) ? message.media : [];
      scheduleOverlaySync();
      sendResponse({ ok: true });
      return false;
    }
    return false;
  });

  function startObservers() {
    scanDomMedia();
    void initOverlayState();
    const observer = new MutationObserver(() => {
      scheduleOverlaySync();
    });
    if (document.documentElement) {
      observer.observe(document.documentElement, { childList: true, subtree: true });
    }
    window.addEventListener("scroll", scheduleOverlaySync, { passive: true, capture: true });
    window.addEventListener("resize", scheduleOverlaySync, { passive: true });
    document.addEventListener(
      "mousedown",
      (ev) => {
        if (overlayRootHost && ev.target === overlayRootHost) {
          return;
        }
        let changed = false;
        for (const entry of videoOverlays.values()) {
          if (entry.menuOpen) {
            entry.menuOpen = false;
            changed = true;
          }
        }
        if (changed) {
          scheduleOverlaySync();
        }
      },
      true,
    );
    document.addEventListener("fullscreenchange", scheduleOverlaySync, true);
    document.addEventListener("webkitfullscreenchange", scheduleOverlaySync, true);
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", startObservers, { once: true });
  } else {
    startObservers();
  }
  document.addEventListener("loadedmetadata", scanDomMedia, true);
  document.addEventListener("play", scanDomMedia, true);
})();
