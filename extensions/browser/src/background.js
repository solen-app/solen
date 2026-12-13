// Solen 浏览器扩展后台脚本（Chrome / Edge MV3 Service Worker 与 Firefox MV3 Event Page 共用）。
//
// 职责（9a 批：单条交接）：
// 1. 维护与 Solen 桌面端的 Native Messaging 握手与规则同步（仅存内存，私密窗口零持久化）；
// 2. 自动接管幂等 GET 下载（按应用设置过滤总开关/最小大小/扩展名/排除站点、支持 Option/Alt 临时放行）；
//    - 仅在主程序明确返回 { ok: true, accepted: true } 后才取消浏览器下载；
//    - 主程序未运行、超时、拒绝或建单失败时严禁取消浏览器下载，实现零丢单；
// 3. 右键菜单「用 Solen 下载」单条链接/视频/音频；
// 4. 嗅探当前标签页媒体流（HLS / DASH / MP4 / FLV 等），合并页面 DOM 与 EME DRM 信号，供弹窗单条发送下载。

import {
  ALT_BYPASS_WINDOW_MS,
  CONTEXT_MENU_DOWNLOAD_ID,
  DEFAULT_RULES,
  EXTENSION_VERSION,
  MAX_MEDIA_PER_TAB,
  METHOD_CACHE_TTL_MS,
} from "./shared/constants.js";
import {
  classifyMediaResource,
  formatDrmSystem,
  inspectDashManifest,
  inspectHlsManifest,
  resolveSupportStatus,
} from "./shared/media.js";
import { NativeBridgeClient, api } from "./shared/native.js";
import { shouldAutoTakeover } from "./shared/rules.js";

const bridge = new NativeBridgeClient();

/** 运行态宿主连接状态（仅内存，不持久化任何私密信息） */
const hostState = {
  reachable: false,
  appRunning: false,
  hostVersion: null,
  rules: { ...DEFAULT_RULES },
  lastCheckedAt: 0,
  lastError: null,
};

/** @type {Map<string, { method: string, at: number }>} 短期记录请求方法，识别 POST 下载并放行 */
const recentRequestMethods = new Map();

/** @type {Map<number, number>} 按 tabId 记录 Option/Alt 按下放行截止时间戳 */
const altBypassByTab = new Map();
let globalAltBypassUntil = 0;

/** @type {Map<number, { pageUrl: string, incognito: boolean, drmDetected: boolean, drmSystem: string | null, items: Map<string, object> }>} */
const tabMedia = new Map();

/** @type {Set<number>} 已处理过的浏览器下载 ID，避免重复接管 */
const handledDownloads = new Set();

function promisify(fn, ...args) {
  if (typeof globalThis.browser !== "undefined") {
    return fn(...args);
  }
  return new Promise((resolve, reject) => {
    fn(...args, (result) => {
      if (api.runtime.lastError) {
        reject(new Error(api.runtime.lastError.message));
      } else {
        resolve(result);
      }
    });
  });
}

async function syncHostAndRules() {
  try {
    const reply = await bridge.request("hello", {}, 3000);
    hostState.reachable = true;
    hostState.appRunning = Boolean(reply.appRunning);
    hostState.hostVersion = typeof reply.hostVersion === "string" ? reply.hostVersion : null;
    hostState.lastError = null;
    if (reply.rules && typeof reply.rules === "object") {
      hostState.rules = {
        autoTakeover: Boolean(reply.rules.autoTakeover),
        minSizeBytes: Number(reply.rules.minSizeBytes ?? DEFAULT_RULES.minSizeBytes),
        extensions: Array.isArray(reply.rules.extensions) ? reply.rules.extensions : DEFAULT_RULES.extensions,
        excludedSites: Array.isArray(reply.rules.excludedSites) ? reply.rules.excludedSites : [],
      };
    }
  } catch (err) {
    hostState.reachable = false;
    hostState.appRunning = false;
    hostState.lastError = err instanceof Error ? err.message : String(err);
  } finally {
    hostState.lastCheckedAt = Date.now();
  }
  return { ...hostState };
}

function setupContextMenu() {
  try {
    api.contextMenus.removeAll(() => {
      api.contextMenus.create({
        id: CONTEXT_MENU_DOWNLOAD_ID,
        title: api.i18n.getMessage("contextDownloadLink") || "Download with Solen",
        contexts: ["link", "video", "audio"],
      });
    });
  } catch {
    // 忽略重复创建或浏览器不支持的上下文错误
  }
}

function pruneMethodCache(now) {
  for (const [key, entry] of recentRequestMethods) {
    if (now - entry.at > METHOD_CACHE_TTL_MS) {
      recentRequestMethods.delete(key);
    }
  }
}

function getTabMediaBucket(tabId, pageUrl = "", incognito = false) {
  let bucket = tabMedia.get(tabId);
  if (!bucket) {
    bucket = {
      pageUrl,
      incognito,
      drmDetected: false,
      drmSystem: null,
      items: new Map(),
    };
    tabMedia.set(tabId, bucket);
  } else {
    if (pageUrl) bucket.pageUrl = pageUrl;
    if (incognito) bucket.incognito = true;
  }
  return bucket;
}

function recordMediaItem(tabId, rawItem) {
  if (tabId < 0 || !rawItem || !rawItem.url) {
    return;
  }
  const bucket = getTabMediaBucket(tabId, rawItem.pageUrl || "", Boolean(rawItem.incognito));
  const existing = bucket.items.get(rawItem.url);
  const drm = Boolean(rawItem.drm || existing?.drm || bucket.drmDetected);
  const drmSystem = rawItem.drmSystem || existing?.drmSystem || bucket.drmSystem || null;
  const downloadable = rawItem.downloadable ?? existing?.downloadable ?? true;
  const merged = {
    url: rawItem.url,
    format: rawItem.format || existing?.format || "MEDIA",
    filename: rawItem.filename || existing?.filename || deriveNameFromUrl(rawItem.url),
    sizeBytes: rawItem.sizeBytes ?? existing?.sizeBytes ?? null,
    durationSec: rawItem.durationSec ?? existing?.durationSec ?? null,
    quality: rawItem.quality || existing?.quality || null,
    contentType: rawItem.contentType || existing?.contentType || null,
    pageUrl: rawItem.pageUrl || existing?.pageUrl || bucket.pageUrl || "",
    downloadable,
    drm,
    drmSystem,
    status: resolveSupportStatus({ downloadable, drm }),
    seenAt: existing?.seenAt || Date.now(),
  };
  bucket.items.set(rawItem.url, merged);
  if (bucket.items.size > MAX_MEDIA_PER_TAB) {
    const oldestKey = bucket.items.keys().next().value;
    if (oldestKey) bucket.items.delete(oldestKey);
  }
}

function deriveNameFromUrl(rawUrl) {
  try {
    const parsed = new URL(rawUrl);
    const seg = parsed.pathname.split("/").filter(Boolean).pop();
    return seg ? decodeURIComponent(seg) : parsed.hostname;
  } catch {
    return rawUrl;
  }
}

async function collectHeaders(downloadUrl, pageUrl, cookieStoreId) {
  /** @type {[string, string][]} */
  const headers = [];
  if (pageUrl && /^https?:\/\//i.test(pageUrl)) {
    headers.push(["Referer", pageUrl]);
  }
  if (typeof navigator !== "undefined" && navigator.userAgent) {
    headers.push(["User-Agent", navigator.userAgent]);
  }
  if (api.cookies && /^https?:\/\//i.test(downloadUrl)) {
    try {
      const query = { url: downloadUrl };
      if (cookieStoreId) {
        query.storeId = cookieStoreId;
      }
      const cookies = await promisify(api.cookies.getAll.bind(api.cookies), query);
      if (Array.isArray(cookies) && cookies.length > 0) {
        const cookieHeader = cookies.map((c) => `${c.name}=${c.value}`).join("; ");
        if (cookieHeader) {
          headers.push(["Cookie", cookieHeader]);
        }
      }
    } catch {
      // 无权读取 Cookie 时照常提交，不阻断交接
    }
  }
  return headers;
}

async function resolveTabContext(tabId, fallbackIncognito = false) {
  if (typeof tabId === "number" && tabId >= 0) {
    try {
      const tab = await promisify(api.tabs.get.bind(api.tabs), tabId);
      if (tab) {
        return {
          pageUrl: tab.url || "",
          incognito: Boolean(tab.incognito),
          cookieStoreId: tab.cookieStoreId || undefined,
        };
      }
    } catch {
      // 标签页可能已关闭
    }
  }
  return {
    pageUrl: "",
    incognito: Boolean(fallbackIncognito),
    cookieStoreId: undefined,
  };
}

/**
 * 将单条下载提交给 Solen 桌面端（自动接管 / 右键 / 弹窗共用）。
 * 返回主程序原始应答；调用方仅在 `reply.ok && reply.accepted` 时才可取消浏览器下载。
 */
async function submitSingleDownload({
  mode,
  url,
  pageUrl,
  filename,
  incognito,
  cookieStoreId,
  method = "GET",
}) {
  const headers = await collectHeaders(url, pageUrl, cookieStoreId);
  const reply = await bridge.request(
    "download",
    {
      mode,
      url,
      pageUrl: pageUrl || null,
      filename: filename || null,
      headers,
      incognito: Boolean(incognito),
      method,
    },
    6000,
  );
  if (typeof reply.appRunning === "boolean") {
    hostState.appRunning = reply.appRunning;
    hostState.reachable = true;
  }
  return reply;
}

async function handleBrowserDownloadCreated(item) {
  if (!item || typeof item.id !== "number" || handledDownloads.has(item.id)) {
    return;
  }
  handledDownloads.add(item.id);
  setTimeout(() => handledDownloads.delete(item.id), 60_000);

  const downloadUrl = item.finalUrl || item.url;
  if (!downloadUrl || !/^https?:\/\//i.test(downloadUrl)) {
    return;
  }

  // 检查实时规则与宿主连接状态（若距上次同步超过 5 秒先刷新一次）
  if (!hostState.appRunning || Date.now() - hostState.lastCheckedAt > 5000) {
    await syncHostAndRules();
  }

  const now = Date.now();
  pruneMethodCache(now);
  const cachedMethod = recentRequestMethods.get(downloadUrl)?.method;
  const method = item.method || cachedMethod || "GET";

  const activeTab = await getActiveTabSafe();
  const tabAltUntil = activeTab ? altBypassByTab.get(activeTab.id) || 0 : 0;
  const altBypass = now < Math.max(tabAltUntil, globalAltBypassUntil);

  const verdict = shouldAutoTakeover({
    url: downloadUrl,
    referrer: item.referrer || activeTab?.url || "",
    filename: item.filename || "",
    fileSize: typeof item.fileSize === "number" ? item.fileSize : item.totalBytes,
    method,
    altBypass,
    appRunning: hostState.appRunning,
    rules: hostState.rules,
  });

  if (!verdict.takeover) {
    return;
  }

  const incognito = Boolean(item.incognito || activeTab?.incognito);
  const cookieStoreId = activeTab?.cookieStoreId;
  const pageUrl = item.referrer || activeTab?.url || "";

  try {
    const reply = await submitSingleDownload({
      mode: "auto",
      url: downloadUrl,
      pageUrl,
      filename: item.filename ? item.filename.split(/[\\/]/).pop() : "",
      incognito,
      cookieStoreId,
      method,
    });
    // 严格零丢单红线：只有主程序明确接受建单后，才取消并移除浏览器自身下载
    if (reply && reply.ok === true && reply.accepted === true) {
      try {
        await promisify(api.downloads.cancel.bind(api.downloads), item.id);
      } catch {
        // 下载可能已极快完成
      }
      try {
        await promisify(api.downloads.erase.bind(api.downloads), { id: item.id });
      } catch {
        // 清理下载历史失败不影响主程序下载
      }
    }
  } catch {
    // 通信失败或超时：严禁取消浏览器下载，由浏览器继续完成
  }
}

async function getActiveTabSafe() {
  try {
    const tabs = await promisify(api.tabs.query.bind(api.tabs), {
      active: true,
      lastFocusedWindow: true,
    });
    return Array.isArray(tabs) && tabs.length > 0 ? tabs[0] : null;
  } catch {
    return null;
  }
}

async function inspectManifestForTab(tabId, url, format, incognito) {
  // 私密窗口不额外发起持久化侧探测，仅使用已有响应/EME 信号
  if (incognito || (format !== "HLS" && format !== "DASH")) {
    return;
  }
  try {
    const resp = await fetch(url, { method: "GET", credentials: "include" });
    if (!resp.ok) return;
    const text = await resp.text();
    if (text.length > 512 * 1024) return;
    const parsed = format === "HLS" ? inspectHlsManifest(text) : inspectDashManifest(text);
    recordMediaItem(tabId, {
      url,
      format,
      quality: parsed.quality,
      durationSec: parsed.durationSec,
      drm: parsed.drm,
      drmSystem: parsed.drmSystem,
    });
  } catch {
    // 跨域或鉴权限制时保持已有基础识别信息
  }
}

// ---------- 事件监听注册 ----------

api.runtime.onInstalled.addListener(() => {
  setupContextMenu();
  void syncHostAndRules();
});

api.runtime.onStartup.addListener(() => {
  setupContextMenu();
  void syncHostAndRules();
});

if (api.alarms) {
  api.alarms.create("solen-keepalive", { periodInMinutes: 5 });
  api.alarms.onAlarm.addListener((alarm) => {
    if (alarm.name === "solen-keepalive") {
      void syncHostAndRules();
    }
  });
}

if (api.downloads?.onCreated) {
  api.downloads.onCreated.addListener((item) => {
    void handleBrowserDownloadCreated(item);
  });
}

if (api.contextMenus?.onClicked) {
  api.contextMenus.onClicked.addListener((info, tab) => {
    if (info.menuItemId !== CONTEXT_MENU_DOWNLOAD_ID) {
      return;
    }
    const targetUrl = info.linkUrl || info.srcUrl;
    if (!targetUrl) {
      return;
    }
    void (async () => {
      const ctx = await resolveTabContext(tab?.id ?? -1, Boolean(tab?.incognito));
      const pageUrl = info.pageUrl || ctx.pageUrl;
      try {
        await submitSingleDownload({
          mode: "manual",
          url: targetUrl,
          pageUrl,
          filename: "",
          incognito: ctx.incognito,
          cookieStoreId: ctx.cookieStoreId,
          method: "GET",
        });
      } catch {
        // 交接失败时静默保持不崩溃；用户可在弹窗查看连接状态
      }
    })();
  });
}

if (api.webRequest) {
  api.webRequest.onBeforeRequest.addListener(
    (details) => {
      if (!details || !details.url) return;
      const now = Date.now();
      recentRequestMethods.set(details.url, {
        method: (details.method || "GET").toUpperCase(),
        at: now,
      });
      if (recentRequestMethods.size > 512) {
        pruneMethodCache(now);
      }
    },
    { urls: ["http://*/*", "https://*/*"] },
  );

  api.webRequest.onHeadersReceived.addListener(
    (details) => {
      if (!details || details.tabId < 0 || !details.url) return;
      if (details.statusCode < 200 || details.statusCode >= 400) return;
      const headers = Array.isArray(details.responseHeaders) ? details.responseHeaders : [];
      let contentType = "";
      let sizeBytes = null;
      for (const h of headers) {
        const name = String(h.name || "").toLowerCase();
        if (name === "content-type") contentType = String(h.value || "");
        if (name === "content-length") {
          const parsed = Number(h.value);
          if (Number.isFinite(parsed) && parsed > 0) sizeBytes = parsed;
        }
      }
      const classified = classifyMediaResource(details.url, contentType);
      if (!classified) return;
      void (async () => {
        const ctx = await resolveTabContext(details.tabId);
        recordMediaItem(details.tabId, {
          url: details.url,
          format: classified.format,
          downloadable: classified.downloadable,
          sizeBytes,
          contentType: contentType.split(";")[0].trim() || null,
          pageUrl: ctx.pageUrl,
          incognito: ctx.incognito,
        });
        if (classified.format === "HLS" || classified.format === "DASH") {
          void inspectManifestForTab(details.tabId, details.url, classified.format, ctx.incognito);
        }
      })();
    },
    { urls: ["http://*/*", "https://*/*"] },
    ["responseHeaders"],
  );
}

if (api.tabs) {
  api.tabs.onRemoved.addListener((tabId) => {
    tabMedia.delete(tabId);
    altBypassByTab.delete(tabId);
  });
  api.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
    if (changeInfo.status === "loading" && changeInfo.url) {
      tabMedia.delete(tabId);
      getTabMediaBucket(tabId, changeInfo.url, Boolean(tab?.incognito));
    }
  });
}

api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg !== "object") {
    return false;
  }

  // 来自内容脚本：Option / Alt 临时放行按键
  if (msg.type === "alt_bypass") {
    const until = Date.now() + ALT_BYPASS_WINDOW_MS;
    globalAltBypassUntil = until;
    if (sender.tab && typeof sender.tab.id === "number") {
      altBypassByTab.set(sender.tab.id, until);
    }
    sendResponse({ ok: true });
    return false;
  }

  // 来自内容脚本：DOM 媒体元素元信息
  if (msg.type === "dom_media" && sender.tab && typeof sender.tab.id === "number") {
    const tabId = sender.tab.id;
    const incognito = Boolean(sender.tab.incognito);
    const pageUrl = sender.tab.url || msg.pageUrl || "";
    const entries = Array.isArray(msg.items) ? msg.items : [];
    for (const entry of entries) {
      const classified = classifyMediaResource(entry.url, entry.contentType || "");
      if (classified) {
        recordMediaItem(tabId, {
          url: entry.url,
          format: classified.format,
          downloadable: classified.downloadable,
          quality: entry.quality || null,
          durationSec: entry.durationSec || null,
          pageUrl,
          incognito,
        });
      } else if (entry.drm) {
        // 即使源地址是 MSE blob，也要在页面记录 DRM 信号
        const bucket = getTabMediaBucket(tabId, pageUrl, incognito);
        bucket.drmDetected = true;
        bucket.drmSystem = entry.drmSystem || bucket.drmSystem || "DRM";
      }
    }
    sendResponse({ ok: true });
    return false;
  }

  // 来自内容脚本：EME DRM 信号（Widevine / FairPlay / PlayReady）
  if (msg.type === "drm_detected" && sender.tab && typeof sender.tab.id === "number") {
    const tabId = sender.tab.id;
    const bucket = getTabMediaBucket(tabId, sender.tab.url || "", Boolean(sender.tab.incognito));
    bucket.drmDetected = true;
    bucket.drmSystem = formatDrmSystem(msg.keySystem || "");
    for (const [url, item] of bucket.items) {
      bucket.items.set(url, {
        ...item,
        drm: true,
        drmSystem: item.drmSystem || bucket.drmSystem,
        status: "drm",
      });
    }
    sendResponse({ ok: true });
    return false;
  }

  // 来自弹窗：获取当前状态与本页嗅探到的媒体列表
  if (msg.type === "popup_state") {
    void (async () => {
      const state = await syncHostAndRules();
      const tab = await getActiveTabSafe();
      const tabId = tab?.id ?? -1;
      const bucket = tabMedia.get(tabId);
      const items = bucket ? Array.from(bucket.items.values()) : [];
      sendResponse({
        ok: true,
        extensionVersion: EXTENSION_VERSION,
        browser: bridge.browser,
        host: state,
        tab: tab
          ? {
              id: tab.id,
              url: tab.url || "",
              title: tab.title || "",
              incognito: Boolean(tab.incognito),
            }
          : null,
        drmDetected: Boolean(bucket?.drmDetected),
        drmSystem: bucket?.drmSystem || null,
        media: items,
      });
    })();
    return true;
  }

  // 来自弹窗：单条媒体下载交接（DRM 条目与仅识别条目严禁提交）
  if (msg.type === "popup_download_media") {
    void (async () => {
      const tab = await getActiveTabSafe();
      const tabId = tab?.id ?? -1;
      const bucket = tabMedia.get(tabId);
      const item = bucket?.items.get(msg.url);
      if (!item) {
        sendResponse({ ok: false, message: "Media item not found" });
        return;
      }
      if (item.status === "drm" || item.drm) {
        sendResponse({ ok: false, code: "drm-restricted", message: "DRM protected media cannot be downloaded" });
        return;
      }
      if (item.status !== "supported") {
        sendResponse({ ok: false, code: "unsupported-media", message: "Media format is not supported for direct download" });
        return;
      }
      const ctx = await resolveTabContext(tabId, Boolean(tab?.incognito));
      try {
        const reply = await submitSingleDownload({
          mode: "media",
          url: item.url,
          pageUrl: item.pageUrl || ctx.pageUrl,
          filename: item.filename || "",
          incognito: ctx.incognito,
          cookieStoreId: ctx.cookieStoreId,
          method: "GET",
        });
        sendResponse(reply);
      } catch (err) {
        sendResponse({
          ok: false,
          accepted: false,
          message: err instanceof Error ? err.message : String(err),
        });
      }
    })();
    return true;
  }

  // 来自弹窗：打开 Solen 桌面端设置「浏览器扩展」组
  if (msg.type === "popup_open_settings") {
    void (async () => {
      try {
        const reply = await bridge.request("open_app", { section: "browser" }, 3000);
        sendResponse(reply);
      } catch (err) {
        sendResponse({ ok: false, message: err instanceof Error ? err.message : String(err) });
      }
    })();
    return true;
  }

  return false;
});

// 启动时同步一次状态与菜单
setupContextMenu();
void syncHostAndRules();
