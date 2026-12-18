// Solen 浏览器扩展后台脚本（Chrome / Edge MV3 Service Worker 与 Firefox MV3 Event Page 共用）。
//
// 职责：
// 1. 维护与 Solen 桌面端的 Native Messaging 握手与规则同步（仅存内存，私密窗口零持久化）；
// 2. 自动接管幂等 GET 下载（按应用设置过滤总开关/最小大小/扩展名/排除站点、支持 Option/Alt 临时放行）；
//    - 仅在主程序明确返回 { ok: true, accepted: true } 后才取消浏览器下载；
//    - 主程序未运行、超时、拒绝或建单失败时严禁取消浏览器下载，实现零丢单；
// 3. 右键菜单「用 Solen 下载」单条链接/媒体，以及「用 Solen 下载全部链接」（选区优先，严格按目标源隔离 Cookie，
//    严禁向第三方跨站外链混发主页面 Cookie，提交至宿主批量预览且默认批次标题为网页标题）；
// 4. 嗅探当前标签页媒体流（HLS / DASH / MP4 / FLV 等），合并页面 DOM 与 EME DRM 信号，
//    支持弹窗多选批量提交（DRM/不可下载项禁选禁提交）与可按站点关闭的视频悬浮按钮（无痕站点开关绝不写 storage.local）。

import {
  ALT_BYPASS_WINDOW_MS,
  CONTEXT_MENU_DOWNLOAD_ALL_ID,
  CONTEXT_MENU_DOWNLOAD_ID,
  EXTENSION_VERSION,
  MAX_BATCH_ITEMS,
  MAX_MEDIA_PER_TAB,
  METHOD_CACHE_TTL_MS,
  STORAGE_KEY_OVERLAY_DISABLED_HOSTS,
} from "./shared/constants.js";
import {
  MAX_BATCH_FRAME_BYTES,
  buildTargetHeaders,
  collectDownloadableLinks,
  filterSelectableMediaItems,
  isHttpsDowngrade,
  isSameSiteForCookies,
  packBatchItemsWithHeaderTable,
  utf8JsonByteLength,
} from "./shared/batch.js";
import {
  canChooseVideo,
  classifyMediaResource,
  formatDuration,
  formatDrmSystem,
  inspectDashManifest,
  inspectHlsManifest,
  resolveSupportStatus,
} from "./shared/media.js";
import { NativeBridgeClient, api } from "./shared/native.js";
import {
  applyOverlaySiteToggle,
  isOverlayDisabledForHost,
} from "./shared/overlay.js";
import {
  extractHttpHost,
  isPrivateCookieStore,
  DownloadRequests,
  shouldAutoTakeover,
  validRules,
} from "./shared/rules.js";

const bridge = new NativeBridgeClient();

let appRunning = false;

/** 普通窗口持久化的禁用视频悬浮按钮站点列表 */
let persistedDisabledOverlayHosts = [];
let overlayPrefsLoaded = false;

/** 无痕/私密会话内按站点覆盖视频悬浮按钮开关（仅存内存，绝不写入 storage.local） */
let sessionOverlayOverrides = {};

/** @type {Map<number, { text: string, ok: boolean, at: number }>} 标签页最近一次交接结果，不写入浏览器存储。 */
const tabLastFeedback = new Map();

const requests = new DownloadRequests();

/** @type {Map<number, Map<string, { until: number, owner: Promise<string | null> }>>} Option/Alt 点击只放行首个匹配的请求 */
const altBypassByTab = new Map();

let documentSequence = 0;
/** @typedef {{tabId: number, origin: string, sequence: number}} SourceDocument */
/** @type {Map<number, { document: SourceDocument, pageUrl: string, incognito: boolean, drmDetected: boolean, drmSystem: string | null, items: Map<string, object> }>} */
const tabMedia = new Map();

/** @type {Map<number, Promise<SourceDocument | null>>} 空白窗口的首次导航与打开关系可以乱序到达。 */
const pendingOpeners = new Map();

/** @type {Map<number, ReturnType<typeof setTimeout>>} 按 tabId 防抖推送媒体更新给视频悬浮条 */
const overlayPushTimers = new Map();

/** @type {Set<number>} 已完成最终判定的浏览器下载 ID，避免重复接管 */
const handledDownloads = new Set();

// Firefox 的下载创建、文件名确定与响应头通知没有固定顺序。仅保留仍在下载、尚未交接的条目。
const pendingDownloads = new Map();

function matchDownload(item, requestId) {
  const request = requests.candidate(item);
  if (request === null || (requestId !== undefined && request?.requestId !== requestId)) {
    pendingDownloads.delete(item.id);
    return;
  }
  if (request?.responded && item.filename) {
    pendingDownloads.delete(item.id);
    void evaluateAndTakeoverDownload(item);
    return;
  }
  if (!pendingDownloads.has(item.id)) {
    setTimeout(() => pendingDownloads.delete(item.id), METHOD_CACHE_TTL_MS);
  }
  pendingDownloads.set(item.id, { item, requestId: request?.requestId });
}

function i18nMsg(key, fallback) {
  try {
    const text = api.i18n?.getMessage?.(key);
    if (text) return text;
  } catch {
    // 忽略
  }
  return fallback;
}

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

function sendTabMessage(tabId, message, options) {
  if (!api.tabs?.sendMessage || typeof tabId !== "number" || tabId < 0) {
    return Promise.resolve(null);
  }
  try {
    if (typeof globalThis.browser !== "undefined") {
      return options ? api.tabs.sendMessage(tabId, message, options) : api.tabs.sendMessage(tabId, message);
    }
    return new Promise((resolve) => {
      const cb = (res) => {
        if (api.runtime.lastError) {
          resolve(null);
        } else {
          resolve(res ?? null);
        }
      };
      if (options) {
        api.tabs.sendMessage(tabId, message, options, cb);
      } else {
        api.tabs.sendMessage(tabId, message, cb);
      }
    });
  } catch {
    return Promise.resolve(null);
  }
}

async function ensureOverlayPrefsLoaded() {
  if (overlayPrefsLoaded) {
    return persistedDisabledOverlayHosts;
  }
  overlayPrefsLoaded = true;
  if (!api.storage?.local) {
    return persistedDisabledOverlayHosts;
  }
  try {
    const stored = await promisify(
      api.storage.local.get.bind(api.storage.local),
      [STORAGE_KEY_OVERLAY_DISABLED_HOSTS],
    );
    const list = stored?.[STORAGE_KEY_OVERLAY_DISABLED_HOSTS];
    if (Array.isArray(list)) {
      persistedDisabledOverlayHosts = list.filter((s) => typeof s === "string" && s.trim());
    }
  } catch {
    // 忽略存储读取错误，默认全部站点开启
  }
  return persistedDisabledOverlayHosts;
}

function isOverlayEnabledForTab(pageUrl, incognito) {
  const host = extractHttpHost(pageUrl);
  if (!host) {
    return false;
  }
  const overrides = incognito ? sessionOverlayOverrides : {};
  return !isOverlayDisabledForHost(host, persistedDisabledOverlayHosts, overrides);
}

async function setOverlaySiteEnabled(host, enabled, incognito) {
  await ensureOverlayPrefsLoaded();
  const next = applyOverlaySiteToggle({
    host,
    enabled: Boolean(enabled),
    incognito: Boolean(incognito),
    persistedDisabledHosts: persistedDisabledOverlayHosts,
    sessionOverrides: sessionOverlayOverrides,
  });
  persistedDisabledOverlayHosts = next.persistedDisabledHosts;
  sessionOverlayOverrides = next.sessionOverrides;
  // 私密窗口零持久化铁律：incognito === true 时 shouldPersist 恒为 false，绝不触碰 storage.local
  if (next.shouldPersist && api.storage?.local) {
    try {
      await promisify(api.storage.local.set.bind(api.storage.local), {
        [STORAGE_KEY_OVERLAY_DISABLED_HOSTS]: persistedDisabledOverlayHosts,
      });
    } catch {
      // 存储写入失败不影响当前内存态
    }
  }
  await broadcastOverlayStateToHost(host, !next.disabled, Boolean(incognito));
  return !next.disabled;
}

async function broadcastOverlayStateToHost(targetHost, enabled, incognito) {
  if (!api.tabs?.query) {
    return;
  }
  try {
    const tabs = await promisify(api.tabs.query.bind(api.tabs), {});
    if (!Array.isArray(tabs)) {
      return;
    }
    for (const tab of tabs) {
      if (!tab || typeof tab.id !== "number") continue;
      if (Boolean(tab.incognito) !== incognito && incognito) continue;
      if (extractHttpHost(tab.url || "") !== targetHost) continue;
      const tabEnabled = isOverlayEnabledForTab(tab.url || "", Boolean(tab.incognito));
      void sendTabMessage(tab.id, {
        type: "overlay_state_updated",
        enabled: incognito ? enabled : tabEnabled,
      });
    }
  } catch {
    // 忽略广播错误
  }
}

async function maybeClearSessionOverlayOverrides(removedTabId = -1) {
  if (Object.keys(sessionOverlayOverrides).length === 0 || !api.tabs?.query) {
    return;
  }
  try {
    const tabs = await promisify(api.tabs.query.bind(api.tabs), {});
    const hasIncognito =
      Array.isArray(tabs) &&
      tabs.some((t) => t && t.id !== removedTabId && Boolean(t.incognito));
    if (!hasIncognito) {
      sessionOverlayOverrides = {};
    }
  } catch {
    // 忽略查询异常
  }
}

function recordTabFeedback(tabId, text, ok = false) {
  if (typeof tabId !== "number" || tabId < 0 || !text) {
    return;
  }
  tabLastFeedback.set(tabId, { text: String(text), ok, at: Date.now() });
}

function consumeTabFeedback(tabId) {
  const entry = tabLastFeedback.get(tabId);
  if (!entry) {
    return null;
  }
  tabLastFeedback.delete(tabId);
  if (Date.now() - entry.at > 120_000) {
    return null;
  }
  return { text: entry.text, ok: entry.ok };
}

// 只给来源页顶层框架发送用户可见的结果。私密窗口不发送文件名，错误不回显请求参数。
function reportHandoff(request, ctx, filename, text, ok = false) {
  const { source } = request;
  const tabId = source?.tabId;
  const owner = tabMedia.get(tabId);
  if (!ctx || !owner || owner.document !== source) return;
  const pageUrl = tabId === request.tabId ? ctx.pageUrl : owner.pageUrl;
  if (!pageUrl) return;
  const name = ctx.incognito || owner.incognito ? "" : filename.split(/[\\/]/).pop()
    .split(/[?#]/)[0].replace(/[\u0000-\u001f\u202a-\u202e\u2066-\u2069]/gu, "").slice(0, 120);
  const summary = name ? text + " · " + name : text;
  recordTabFeedback(tabId, summary, ok);
  void sendTabMessage(tabId, {
    type: "download_feedback", pageUrl, text: summary, ok,
  }, { frameId: 0 }).catch(() => {
    // 来源页关闭或不允许内容脚本时，结果仍可在扩展弹窗查看。
    console.debug("Solen feedback page unavailable", tabId);
  });
}

async function syncHostAndRules() {
  try {
    const reply = await bridge.request("hello", {}, 3000);
    if (reply.ok !== true || (reply.appRunning !== false &&
        (reply.appRunning !== true || reply.connected !== true || !validRules(reply.rules)))) {
      throw new Error(reply.message || i18nMsg("errRequestFailed", "Invalid host reply"));
    }
    appRunning = reply.appRunning;
    return { reachable: true, appRunning, hostVersion: reply.hostVersion, rules: reply.rules, chooseVideo: reply.chooseVideo === true };
  } catch (err) {
    appRunning = false;
    return { reachable: false, appRunning, lastError: err instanceof Error ? err.message : String(err) };
  }
}

function setupContextMenu() {
  try {
    api.contextMenus.removeAll(() => {
      api.contextMenus.create({
        id: CONTEXT_MENU_DOWNLOAD_ID,
        title: api.i18n.getMessage("contextDownloadLink") || "Download with Solen",
        contexts: ["link", "video", "audio"],
      });
      api.contextMenus.create({
        id: CONTEXT_MENU_DOWNLOAD_ALL_ID,
        title: api.i18n.getMessage("contextDownloadAllLinks") || "Download all links with Solen",
        contexts: ["page", "selection", "link"],
      });
    });
  } catch {
    // 忽略重复创建或浏览器不支持的上下文错误
  }
}

function getTabMediaBucket(tabId, pageUrl = "", incognito = false) {
  let bucket = tabMedia.get(tabId);
  if (!bucket) {
    bucket = {
      document: { tabId, origin: "", sequence: ++documentSequence },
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
  if (pageUrl && extractHttpHost(pageUrl)) bucket.document.origin = new URL(pageUrl).origin;
  return bucket;
}

async function downloadSource(details, now) {
  const { tabId, requestId, type, url } = details;
  if (tabId < 0) return null;
  const opener = type === "main_frame" && pendingOpeners.get(tabId);
  const document = opener ? tabMedia.get(tabId)?.document : getTabMediaBucket(tabId).document;
  let origin = Promise.resolve(document);
  if (opener) {
    pendingOpeners.delete(tabId);
    const initiator = details.initiator || details.originUrl;
    const site = extractHttpHost(initiator) && new URL(initiator).origin;
    origin = opener.then((parent) => site && parent?.origin === site ? parent : document);
  }

  // 先按请求到达顺序登记，再等待窗口来源。较晚的请求不能抢先或重复消费同一次点击。
  const claims = new Map();
  for (const [id, targets] of altBypassByTab) {
    if (!opener && id !== tabId) continue;
    const exact = targets.get(url);
    const button = targets.get("");
    const key = exact && (!button || exact.until >= button.until) ? url : "";
    const click = targets.get(key);
    if (!click || now >= click.until) continue;
    click.owner = Promise.all([click.owner, origin]).then(([owner, source]) => {
      if (owner !== null || source?.tabId !== id) return owner;
      if (targets.get(key) === click) targets.delete(key);
      return requestId;
    });
    claims.set(id, click.owner);
  }
  const source = await origin;
  if (!source) return null;
  return { source, altBypass: (await claims.get(source.tabId)) === requestId };
}

function frameMedia(bucket, frameId) {
  return bucket ? [...bucket.items.values()].filter((item) => item.frameId === frameId) : [];
}

function scheduleOverlayMediaPush(tabId) {
  if (typeof tabId !== "number" || tabId < 0) {
    return;
  }
  if (overlayPushTimers.has(tabId)) {
    return;
  }
  const timer = setTimeout(() => {
    overlayPushTimers.delete(tabId);
    const bucket = tabMedia.get(tabId);
    if (!bucket) return;
    // 媒体地址可能携带签名。跨框架只广播限制状态。
    const frames = bucket.drmDetected ? [null] :
      new Set([...bucket.items.values()].map((item) => item.frameId).filter(Number.isInteger));
    for (const frameId of frames) {
      void sendTabMessage(tabId, {
        type: "overlay_media_updated",
        drmDetected: Boolean(bucket.drmDetected),
        drmSystem: bucket.drmSystem || null,
        media: frameId === null ? [] : frameMedia(bucket, frameId),
      }, frameId === null ? undefined : { frameId }).catch(() => {
        console.debug("Solen overlay frame unavailable", tabId, frameId);
      });
    }
  }, 150);
  overlayPushTimers.set(tabId, timer);
}

// 同一地址在不同框架中的登录上下文不同。低延迟 HLS 刷新只更新地址，不占用新名额。
function mediaKey(rawItem) {
  const url = new URL(rawItem.url);
  url.hash = "";
  if (rawItem.format === "HLS") {
    url.search = url.search.slice(1).split("&")
      .filter((part) => !/^_HLS_(msn|part|skip)(=|$)/.test(part)).join("&");
  }
  return JSON.stringify([rawItem.frameId ?? null, url.href]);
}

function recordMediaItem(tabId, rawItem) {
  if (tabId < 0 || !rawItem || !rawItem.url) {
    return;
  }
  const bucket = getTabMediaBucket(tabId, rawItem.pageUrl || "", Boolean(rawItem.incognito));
  const key = mediaKey(rawItem);
  const existing = bucket.items.get(key);
  const drm = Boolean(rawItem.drm || existing?.drm || bucket.drmDetected);
  const drmSystem = rawItem.drmSystem || existing?.drmSystem || bucket.drmSystem || null;
  // DOM 和清单元数据不表示请求方法。只有同一框架内实际成功的 GET 能解除方法限制。
  const nonGet = existing?.nonGet === false ? false : rawItem.nonGet ?? existing?.nonGet;
  const downloadable = !nonGet && (rawItem.downloadable ?? existing?.downloadable ?? true);
  const merged = {
    url: existing?.nonGet === false && rawItem.nonGet !== false ? existing.url : rawItem.url,
    key,
    frameId: rawItem.frameId ?? null,
    nonGet,
    format: rawItem.format || existing?.format || "MEDIA",
    filename: rawItem.filename || existing?.filename || deriveNameFromUrl(rawItem.url),
    sizeBytes: rawItem.sizeBytes ?? existing?.sizeBytes ?? null,
    durationSec: rawItem.durationSec ?? existing?.durationSec ?? null,
    title: rawItem.title || existing?.title || null,
    quality: rawItem.quality || existing?.quality || null,
    width: rawItem.width ?? existing?.width ?? null,
    height: rawItem.height ?? existing?.height ?? null,
    contentType: rawItem.contentType || existing?.contentType || null,
    pageUrl: rawItem.pageUrl || existing?.pageUrl || bucket.pageUrl || "",
    downloadable,
    drm,
    drmSystem,
    status: resolveSupportStatus({ downloadable, drm }),
    seenAt: existing?.seenAt || Date.now(),
  };
  bucket.items.set(key, merged);
  if (bucket.items.size > MAX_MEDIA_PER_TAB) {
    const oldestKey = bucket.items.keys().next().value;
    if (oldestKey) bucket.items.delete(oldestKey);
  }
  scheduleOverlayMediaPush(tabId);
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

/**
 * 解析标签页对应的 Cookie Store ID：
 * - Chromium 往往不提供 `tab.cookieStoreId`，需要经 `cookies.getAllCookieStores()` 按 `tabId` 查找；
 * - 无痕/私密窗口（`incognito === true`）严禁回退普通默认 store（`"0"` / `"firefox-default"`）
 *   或 Firefox Multi-Account Containers（`"firefox-container-*"`），仅允许匹配独立私密 store；
 *   找不到私密 store 时返回 `null`，避免把普通窗口登录态混入无痕下载。
 */
async function resolveCookieStoreId(tabId, incognito, explicitStoreId) {
  if (explicitStoreId && (!incognito || isPrivateCookieStore(explicitStoreId))) {
    return explicitStoreId;
  }
  if (!api.cookies?.getAllCookieStores) {
    return incognito ? null : undefined;
  }
  try {
    const stores = await promisify(api.cookies.getAllCookieStores.bind(api.cookies));
    if (!Array.isArray(stores)) {
      return incognito ? null : undefined;
    }
    if (typeof tabId === "number" && tabId >= 0) {
      const matched = stores.find(
        (store) => Array.isArray(store.tabIds) && store.tabIds.includes(tabId),
      );
      if (matched?.id) {
        if (incognito && !isPrivateCookieStore(matched.id)) {
          return null;
        }
        return matched.id;
      }
    }
    if (incognito) {
      const privateStore = stores.find((store) => isPrivateCookieStore(store.id));
      return privateStore ? privateStore.id : null;
    }
    return undefined;
  } catch {
    return incognito ? null : undefined;
  }
}

/**
 * 为单条目标地址收集请求头（严格按目标源隔离 Cookie）：
 * - 始终使用 `query = { url: downloadUrl }` 查询严格匹配目标 URL 自身的 Cookie，绝不把 `pageUrl` 域名的 Cookie 套给其他域名；
 * - 当 `strictSameSiteCookies === true`（批量「下载全部链接」）时，额外校验 `isSameSiteForCookies(pageUrl, downloadUrl)`，
 *   对跨站第三方外链与 HTTPS->HTTP 降级链接绝不附加任何 Cookie；
 * - 无痕窗口未能定位独立私密 Cookie Store 时绝不读取普通/容器 Store。
 */
async function collectHeaders(
  downloadUrl,
  pageUrl,
  cookieStoreId,
  incognito = false,
  { strictSameSiteCookies = false } = {},
) {
  if (!downloadUrl || !/^https?:\/\//i.test(downloadUrl)) {
    return [];
  }
  const userAgent = typeof navigator !== "undefined" && navigator.userAgent ? navigator.userAgent : "";
  let cookieHeader = "";
  const downgrade = isHttpsDowngrade(pageUrl, downloadUrl);
  const allowCookies =
    Boolean(api.cookies) &&
    !downgrade &&
    (!incognito || isPrivateCookieStore(cookieStoreId)) &&
    (!strictSameSiteCookies || isSameSiteForCookies(pageUrl, downloadUrl));
  if (allowCookies) {
    const query = { url: downloadUrl };
    if (cookieStoreId) query.storeId = cookieStoreId;
    const cookies = await promisify(api.cookies.getAll.bind(api.cookies), query);
    cookieHeader = cookies.map((c) => c.name + "=" + c.value).join("; ");
  }
  return buildTargetHeaders({
    targetUrl: downloadUrl,
    pageUrl,
    userAgent,
    cookieHeader,
    strictSameSiteCookies,
  });
}

async function resolveTabContext(tabId, fallbackIncognito = false) {
  if (typeof tabId === "number" && tabId >= 0) {
    try {
      const tab = await promisify(api.tabs.get.bind(api.tabs), tabId);
      if (tab) {
        const incognito = Boolean(tab.incognito || fallbackIncognito);
        const cookieStoreId = await resolveCookieStoreId(tabId, incognito, tab.cookieStoreId);
        return {
          pageUrl: tab.url || "",
          pageTitle: tab.title || "",
          incognito,
          cookieStoreId,
        };
      }
    } catch {
      // 标签页可能已关闭
    }
  }
  const incognito = Boolean(fallbackIncognito);
  const cookieStoreId = await resolveCookieStoreId(-1, incognito, undefined);
  return {
    pageUrl: "",
    pageTitle: "",
    incognito,
    cookieStoreId,
  };
}

/**
 * 将单条下载提交给 Solen 桌面端（自动接管 / 右键 / 弹窗 / 悬浮条共用）。
 * 返回主程序原始应答；调用方仅在 `reply.ok && reply.accepted` 时才可取消浏览器下载。
 */
async function submitSingleDownload({ cookieStoreId, strictSameSiteCookies = false, ...download }) {
  const { url, pageUrl, incognito } = download;
  const headers = await collectHeaders(url, pageUrl, cookieStoreId, Boolean(incognito), {
    strictSameSiteCookies,
  });
  return sendSingleDownload(download, headers);
}

async function sendSingleDownload({ mode, url, pageUrl, filename, incognito, method = "GET" }, headers) {
  const reply = await bridge.request(
    "download",
    {
      mode,
      // 为主程序建单和返回确认预留两秒，避免它在浏览器已放行后才收到排队的请求。
      expiresAtMs: mode === "auto" ? Date.now() + 4000 : undefined,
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
    appRunning = reply.appRunning;
  }
  return reply;
}

/**
 * 将批量链接或多选媒体提交给 Solen 桌面端进入第 7 批批量预览。
 */
async function submitBatchDownload({ pageUrl, pageTitle, incognito, items }) {
  const packed = packBatchItemsWithHeaderTable(items);
  const payload = {
    pageUrl: pageUrl || null,
    pageTitle: pageTitle || null,
    incognito: Boolean(incognito),
    headerTable: packed.headerTable,
    items: packed.items,
  };
  if (utf8JsonByteLength(payload) > MAX_BATCH_FRAME_BYTES) {
    return {
      ok: false,
      accepted: false,
      appRunning,
      code: "frame-too-large",
      message: i18nMsg(
        "errBatchTooLarge",
        "Batch payload exceeds messaging frame limit. Select fewer links and retry.",
      ),
    };
  }
  const reply = await bridge.request("download_batch", payload, 10_000);
  if (typeof reply.appRunning === "boolean") {
    appRunning = reply.appRunning;
  }
  return reply;
}

/**
 * 分批并发收集多条链接/媒体的请求头，严格按目标源隔离 Cookie。
 */
async function buildBatchSubmissionItems(rawEntries, { pageUrl, cookieStoreId, incognito, strictSameSiteCookies }) {
  const out = new Array(rawEntries.length);
  const CONCURRENCY = 16;
  let cursor = 0;
  async function worker() {
    while (cursor < rawEntries.length) {
      const idx = cursor++;
      const entry = rawEntries[idx];
      const itemPageUrl = entry.pageUrl || pageUrl;
      const headers = await collectHeaders(entry.url, itemPageUrl, cookieStoreId, Boolean(incognito), {
        strictSameSiteCookies,
      });
      out[idx] = {
        url: entry.url,
        filename: entry.filename || null,
        format: entry.format || null,
        mediaKind: entry.mediaKind || entry.format || null,
        sizeBytes: entry.sizeBytes ?? null,
        durationSec: entry.durationSec ?? null,
        width: entry.width ?? null,
        height: entry.height ?? null,
        headers,
      };
    }
  }
  const workers = [];
  const count = Math.min(CONCURRENCY, rawEntries.length);
  for (let i = 0; i < count; i++) {
    workers.push(worker());
  }
  await Promise.all(workers);
  return out;
}

async function submitContextLinks(info, tab, ctx, source) {
  const tabId = tab.id;
  const pageUrl = ctx.pageUrl || info.pageUrl || "";
  const pageTitle = ctx.pageTitle || tab.title || "";

  let rawLinks = [];
  // 若右键发生在子 frame，优先尝试采集该 frame 的选区链接
  if (typeof info.frameId === "number" && info.frameId > 0) {
    const subResp = await sendTabMessage(
      tabId,
      { type: "collect_page_links", selectionOnly: true },
      { frameId: info.frameId },
    );
    if (subResp && Array.isArray(subResp.links) && subResp.links.length > 0) {
      rawLinks = subResp.links;
    }
  }
  if (rawLinks.length === 0) {
    const topResp = await sendTabMessage(
      tabId,
      { type: "collect_page_links", selectionOnly: false },
      { frameId: 0 },
    );
    if (topResp && Array.isArray(topResp.links)) {
      rawLinks = topResp.links;
    }
  }

  const collected = collectDownloadableLinks(rawLinks, pageUrl, MAX_BATCH_ITEMS);
  if (tabMedia.get(tabId)?.document !== source) return;
  if (collected.length === 0) return { code: "no-links" };
  if (collected.length === 1) {
    return submitSingleDownload({
      mode: "manual",
      url: collected[0].url,
      pageUrl,
      filename: collected[0].filename || "",
      incognito: ctx.incognito,
      cookieStoreId: ctx.cookieStoreId,
      strictSameSiteCookies: true,
    });
  }
  const items = await buildBatchSubmissionItems(collected, {
    pageUrl,
    cookieStoreId: ctx.cookieStoreId,
    incognito: ctx.incognito,
    strictSameSiteCookies: true,
  });
  return submitBatchDownload({ pageUrl, pageTitle, incognito: ctx.incognito, items });
}

// 建单后回写失败时，宿主也可能返回 accepted: false，不能据此引导用户重复提交。
function handoffOutcome(reply) {
  if (reply?.ok === true && reply.accepted === true) return "accepted";
  if (reply?.accepted === false && !["bridge-error", "create-failed"].includes(reply.code)) return "declined";
  return "unknown";
}

function unknownHandoff() {
  return i18nMsg("handoffUnknown", "Check Solen and browser downloads before trying again.");
}

async function handleContextDownload(info, tab) {
  const tabId = tab?.id ?? -1;
  const all = info.menuItemId === CONTEXT_MENU_DOWNLOAD_ALL_ID;
  const url = info.linkUrl || info.srcUrl;
  if (tabId < 0 || (!all && (info.menuItemId !== CONTEXT_MENU_DOWNLOAD_ID || !url))) return;
  const source = getTabMediaBucket(tabId, tab.url, Boolean(tab.incognito)).document;
  const ctx = await resolveTabContext(tabId, Boolean(tab.incognito));
  if (tabMedia.get(tabId)?.document !== source) return;
  const report = (text, ok) => reportHandoff({ tabId, source }, ctx, "", text, ok);
  try {
    const reply = all
      ? await submitContextLinks(info, tab, ctx, source)
      : await submitSingleDownload({
          mode: "manual",
          url,
          pageUrl: info.pageUrl || ctx.pageUrl,
          filename: "",
          incognito: ctx.incognito,
          cookieStoreId: ctx.cookieStoreId,
        });
    const outcome = handoffOutcome(reply);
    if (outcome === "accepted") {
      report(reply.kind === "batch" ? i18nMsg("btnBatchSent", "Sent to batch preview")
        : i18nMsg("handoffAdded", "Added to Solen"), true);
    } else if (reply?.code === "no-links") {
      report(i18nMsg("batchNoLinks", "No downloadable links found on this page or selection"));
    } else if (reply?.code === "frame-too-large") {
      report(i18nMsg("errBatchTooLarge", "Select fewer links and retry."));
    } else if (outcome === "unknown") {
      report(unknownHandoff());
    } else if (reply?.appRunning === false) {
      report(i18nMsg("overlayErrorNotRunning", "Solen is not running"));
    } else {
      report(i18nMsg("errSolenRejected", "Solen rejected the download request"));
    }
  } catch {
    report(unknownHandoff());
  }
}

function markDownloadHandled(id) {
  handledDownloads.add(id);
  setTimeout(() => handledDownloads.delete(id), 60_000);
}

async function evaluateAndTakeoverDownload(item) {
  const request = requests.match(item);
  if (!request || item.state !== "in_progress" || item.paused || handledDownloads.has(item.id)) {
    return;
  }
  markDownloadHandled(item.id);
  const origin = await request.origin;
  if (!origin || origin.altBypass || requests.candidate(item) !== request) return;
  const { tabId, url: downloadUrl, hosts } = request;
  const { source } = origin;
  const handoff = { tabId, source };
  const filename = item.filename || "";
  let accepted = false;
  let canceled = false;
  const declined = i18nMsg("handoffRejected", "Solen did not take over. Check browser downloads.");
  let failure = declined;
  let ctx;
  try {
    let host;
    [host, ctx] = await Promise.all([
      syncHostAndRules(),
      resolveTabContext(tabId, Boolean(item.incognito)),
    ]);
    // Firefox 容器标签可能先于下载通知关闭。只使用浏览器为这次请求确认的存储区。
    const stores = new Set([request.cookieStoreId, item.cookieStoreId, ctx.cookieStoreId].filter(Boolean));
    const [store] = stores;
    if (stores.size > 1 || (!store && (ctx.incognito || bridge.browser === "firefox")) ||
        (store && isPrivateCookieStore(store) !== ctx.incognito)) return;
    // 站点规则需要知道来源，但不能用当前标签页重建被浏览器隐藏的 Referer。
    const referrer = item.referrer || "";
    const sourceOrigin = source.origin;
    if (isHttpsDowngrade(ctx.pageUrl, downloadUrl) || isHttpsDowngrade(referrer, downloadUrl) ||
        isHttpsDowngrade(sourceOrigin, downloadUrl)) {
      return;
    }

    const verdict = shouldAutoTakeover({
      url: downloadUrl,
      referrer: referrer || sourceOrigin || ctx.pageUrl,
      filename,
      fileSize: item.fileSize > 0 ? item.fileSize : item.totalBytes > 0 ? item.totalBytes : request.sizeBytes,
      method: "GET",
      hosts,
      appRunning: host.appRunning,
      rules: host.rules,
    });

    if (!verdict.takeover) return;

    // 下载通知可能先于同址 POST。握手、读取 Cookie 和暂停期间到达的新请求会使原匹配失效。
    const headers = await collectHeaders(downloadUrl, referrer, store, ctx.incognito);
    if (requests.candidate(item) !== request) return;

    // Chromium 在 suggest 前不会完成下载。Firefox 不提供此事件，先暂停，拒绝或通信失败时恢复。
    const pause = !api.downloads.onDeterminingFilename;
    if (pause) {
      try {
        await promisify(api.downloads.pause.bind(api.downloads), item.id);
      } catch (error) {
        // 文件可能在读取规则和请求头期间已保存。此时未向宿主提交下载。
        const [current] = await promisify(api.downloads.search.bind(api.downloads), { id: item.id });
        if (current?.state === "complete") return;
        throw error;
      }
    }
    try {
      if (pause && requests.candidate(item) !== request) return;
      failure = unknownHandoff();
      const reply = await sendSingleDownload({
        mode: "auto",
        url: downloadUrl,
        pageUrl: referrer,
        filename: filename.split(/[\\/]/).pop(),
        incognito: ctx.incognito,
        method: "GET",
      }, headers);
      const outcome = handoffOutcome(reply);
      accepted = outcome === "accepted";
      if (!accepted) {
        if (outcome === "declined") failure = declined;
        reportHandoff(handoff, ctx, filename, failure);
        return;
      }
      await promisify(api.downloads.cancel.bind(api.downloads), item.id);
      canceled = true;
      reportHandoff(handoff, ctx, filename, i18nMsg("handoffAdded", "Added to Solen"), true);
      // cancel 也可能在下载已完成时成功返回，绝不删除已完成的历史。
      await promisify(api.downloads.erase.bind(api.downloads), { id: item.id, state: "interrupted", error: "USER_CANCELED" });
    } finally {
      if (pause && !accepted) {
        await promisify(api.downloads.resume.bind(api.downloads), item.id);
      }
    }
  } catch {
    if (canceled && source === tabMedia.get(source.tabId)?.document) {
      recordTabFeedback(source.tabId, i18nMsg("handoffHistory", "Added to Solen. Could not clear browser download history."));
    } else {
      reportHandoff(handoff, ctx, filename, accepted
        ? i18nMsg("handoffBoth", "Added to Solen. Check the browser for a duplicate download.") : failure);
    }
  }
}

async function getActiveTabSafe() {
  try {
    const tabs = await promisify(api.tabs.query.bind(api.tabs), {
      active: true,
      lastFocusedWindow: true,
    });
    return tabs?.[0] || null;
  } catch {
    return null;
  }
}

async function chooseVideo(msg) {
  const tab = await getActiveTabSafe();
  const bucket = tabMedia.get(msg.tabId);
  const invalid = () => new Error(i18nMsg("errNoDownloadableMedia", "No downloadable media items selected"));
  if (!tab || tab.id !== msg.tabId || tab.url !== msg.pageUrl || !bucket ||
      bucket.pageUrl !== tab.url || bucket.drmDetected || !Array.isArray(msg.keys) || !msg.keys.length) {
    throw invalid();
  }
  const selected = [...new Set(msg.keys)].map((key) => bucket.items.get(key));
  if (selected.length !== msg.keys.length || !selected.every((item) => item && canChooseVideo(item))) throw invalid();
  const incognito = Boolean(tab.incognito || bucket.incognito);
  const store = await resolveCookieStoreId(tab.id, incognito, tab.cookieStoreId);
  const origin = new URL(tab.url).origin;
  const items = await Promise.all(selected.map(async (item) => {
    if (item.pageUrl !== tab.url) throw invalid();
    const { url, frameId, drm, downloadable } = item;
    const headers = new URL(url).origin === origin && frameId === 0
      ? await collectHeaders(url, origin + "/", store, incognito, { strictSameSiteCookies: true })
      : buildTargetHeaders({ targetUrl: url, userAgent: navigator.userAgent });
    const label = item.title || (["HLS", "DASH"].includes(item.format) ? null :
      [item.quality, formatDuration(item.durationSec)].filter(Boolean).join(" · ") || null);
    return { url, frameId, headers, label, drm, downloadable };
  }));
  const current = await getActiveTabSafe();
  if (current?.id !== tab.id || current.url !== tab.url || tabMedia.get(tab.id) !== bucket ||
      bucket.drmDetected || !selected.every((item) => {
        const current = bucket.items.get(item.key);
        return current?.url === item.url && canChooseVideo(current);
      })) {
    throw invalid();
  }
  const payload = { pageUrl: tab.url, incognito, items };
  if (utf8JsonByteLength(payload) > MAX_BATCH_FRAME_BYTES) {
    throw new Error(i18nMsg("errBatchTooLarge", "Select fewer videos and retry."));
  }
  return bridge.request("choose_video", payload, 10_000);
}

async function inspectManifestForTab(tabId, url, format, incognito, frameId) {
  // 私密窗口不额外发起持久化侧探测，仅使用已有响应/EME 信号
  if (incognito || (format !== "HLS" && format !== "DASH")) {
    return;
  }
  const bucket = tabMedia.get(tabId);
  try {
    const resp = await fetch(url, { method: "GET", credentials: "include" });
    if (!resp.ok) return;
    const text = await resp.text();
    if (text.length > 512 * 1024) return;
    if (bucket !== tabMedia.get(tabId) || bucket?.items.get(mediaKey({url, format, frameId}))?.url !== url) return;
    const parsed = format === "HLS" ? inspectHlsManifest(text) : inspectDashManifest(text);
    recordMediaItem(tabId, {
      url,
      frameId,
      format,
      quality: parsed.quality,
      width: parsed.width,
      height: parsed.height,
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
  void ensureOverlayPrefsLoaded();
  void syncHostAndRules();
});

api.runtime.onStartup.addListener(() => {
  setupContextMenu();
  void ensureOverlayPrefsLoaded();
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

if (api.downloads?.onDeterminingFilename) {
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    void evaluateAndTakeoverDownload(item).finally(() => suggest());
    return true;
  });
} else {
  if (api.downloads?.onCreated) {
    api.downloads.onCreated.addListener((item) => {
      if (item.state !== "in_progress" || item.paused) return;
      matchDownload(item);
    });
  }
  if (api.downloads?.onChanged) {
    api.downloads.onChanged.addListener((delta) => {
      const pending = pendingDownloads.get(delta.id);
      if (!pending) return;
      if (delta.paused?.current || (delta.state && delta.state.current !== "in_progress")) {
        pendingDownloads.delete(delta.id);
      } else if (delta.filename?.current) {
        matchDownload({ ...pending.item, filename: delta.filename.current }, pending.requestId);
      }
    });
  }
}

if (api.contextMenus?.onClicked) {
  api.contextMenus.onClicked.addListener((info, tab) => {
    void handleContextDownload(info, tab);
  });
}

if (api.webRequest) {
  api.webRequest.onBeforeRequest.addListener(
    (details) => {
      const now = Date.now();
      requests.observe(details, now, () => downloadSource(details, now));
      // Firefox 可能先送达下载项，再通知发起请求。发起时间晚于下载开始时间的请求不能与其关联。
      for (const { item, requestId } of pendingDownloads.values()) {
        if (requestId === undefined && item.url === details.url) matchDownload(item);
      }
    },
    { urls: ["http://*/*", "https://*/*"] },
  );

  api.webRequest.onHeadersReceived.addListener(
    (details) => {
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
      requests.observe({ ...details, sizeBytes });
      for (const { item, requestId } of pendingDownloads.values()) {
        if (requestId === details.requestId) matchDownload(item, requestId);
      }
      if (details.tabId < 0 || details.statusCode < 200 || details.statusCode >= 400) return;
      const classified = classifyMediaResource(details.url, contentType);
      if (!classified) return;
      const bucket = getTabMediaBucket(details.tabId);
      void (async () => {
        const ctx = await resolveTabContext(details.tabId);
        if (tabMedia.get(details.tabId) !== bucket || !ctx.pageUrl) return;
        recordMediaItem(details.tabId, {
          frameId: details.frameId >= 0 ? details.frameId : null,
          nonGet: details.method !== "GET",
          url: details.url,
          format: classified.format,
          downloadable: classified.downloadable,
          sizeBytes,
          contentType: contentType.split(";")[0].trim() || null,
          pageUrl: ctx.pageUrl,
          incognito: ctx.incognito,
        });
        if (details.method === "GET" && (classified.format === "HLS" || classified.format === "DASH")) {
          void inspectManifestForTab(details.tabId, details.url, classified.format, ctx.incognito, details.frameId >= 0 ? details.frameId : null);
        }
      })();
    },
    { urls: ["http://*/*", "https://*/*"] },
    ["responseHeaders"],
  );
}

if (api.tabs) {
  api.tabs.onCreated.addListener((tab) => {
    if (tab.id == null || (tab.url && tab.url !== "about:blank")) return;
    const { id, incognito } = tab;
    getTabMediaBucket(id, "", Boolean(incognito));
    const created = documentSequence;
    const parent = (current) => {
      const entry = tabMedia.get(current?.openerTabId);
      if (!entry || entry.document.sequence > created || entry.incognito !== Boolean(incognito)) return null;
      return entry.document;
    };
    // 独立窗口创建时可能尚无 openerTabId。首次导航直接持有查询，避免在应答前丢失来源。
    const opener = tab.openerTabId == null
      ? promisify(api.tabs.get.bind(api.tabs), id).then(parent, () => null)
      : Promise.resolve(parent(tab));
    pendingOpeners.set(id, opener);
    // Firefox 可能先关闭临时标签，再送达下载请求。
    setTimeout(() => pendingOpeners.delete(id), METHOD_CACHE_TTL_MS);
  });
  api.tabs.onRemoved.addListener((tabId) => {
    tabMedia.delete(tabId);
    altBypassByTab.delete(tabId);
    tabLastFeedback.delete(tabId);
    const t = overlayPushTimers.get(tabId);
    if (t) {
      clearTimeout(t);
      overlayPushTimers.delete(tabId);
    }
    void maybeClearSessionOverlayOverrides(tabId);
  });
  api.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
    if (changeInfo.status === "loading" || changeInfo.url) {
      const url = changeInfo.url || tab.url;
      // 新标签的初始空白页可能先于目标地址加载。
      if (url && url !== "about:blank") pendingOpeners.delete(tabId);
      tabMedia.delete(tabId);
      tabLastFeedback.delete(tabId);
      getTabMediaBucket(tabId, url, Boolean(tab?.incognito));
    }
  });
}

api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg !== "object") {
    return false;
  }

  // 来自内容脚本：Option / Alt 临时放行按键
  if (msg.type === "alt_bypass") {
    if (sender.tab && typeof sender.tab.id === "number") {
      const tabId = sender.tab.id;
      getTabMediaBucket(tabId, sender.tab.url, Boolean(sender.tab.incognito));
      const targets = altBypassByTab.get(tabId) ?? new Map();
      if (!msg.enabled) {
        targets.delete("");
        targets.delete(msg.url);
        sendResponse({ ok: true });
        return false;
      }
      const click = { until: Date.now() + ALT_BYPASS_WINDOW_MS, owner: Promise.resolve(null) };
      targets.set(msg.url, click);
      altBypassByTab.set(tabId, targets);
      setTimeout(() => {
        if (targets.get(msg.url) === click) targets.delete(msg.url);
        if (!targets.size && altBypassByTab.get(tabId) === targets) altBypassByTab.delete(tabId);
      }, ALT_BYPASS_WINDOW_MS);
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
          frameId: sender.frameId,
          drm: entry.drm,
          format: classified.format,
          downloadable: classified.downloadable,
          title: entry.title,
          quality: ["HLS", "DASH"].includes(classified.format) ? null : entry.quality,
          width: entry.width ?? null,
          height: entry.height ?? null,
          durationSec: entry.durationSec || null,
          pageUrl,
          incognito,
        });
      } else if (entry.drm) {
        const bucket = getTabMediaBucket(tabId, pageUrl, incognito);
        bucket.drmDetected = true;
        bucket.drmSystem = entry.drmSystem || bucket.drmSystem || "DRM";
        scheduleOverlayMediaPush(tabId);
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
    scheduleOverlayMediaPush(tabId);
    sendResponse({ ok: true });
    return false;
  }

  // 来自内容脚本：查询当前页视频悬浮按钮状态与嗅探到的媒体列表
  if (msg.type === "overlay_get_state" && sender.tab && typeof sender.tab.id === "number") {
    void (async () => {
      await ensureOverlayPrefsLoaded();
      const tabId = sender.tab.id;
      const pageUrl = sender.tab.url || msg.pageUrl || "";
      const incognito = Boolean(sender.tab.incognito);
      const host = extractHttpHost(pageUrl);
      const enabled = isOverlayEnabledForTab(pageUrl, incognito);
      const bucket = tabMedia.get(tabId);
      sendResponse({
        ok: true,
        enabled,
        host,
        incognito,
        appRunning,
        drmDetected: Boolean(bucket?.drmDetected),
        drmSystem: bucket?.drmSystem || null,
        media: frameMedia(bucket, sender.frameId),
      });
    })();
    return true;
  }

  // 来自内容脚本或弹窗：切换当前站点视频悬浮按钮开关（无痕窗口绝不写入 storage.local）
  if (msg.type === "overlay_set_site_enabled") {
    void (async () => {
      let host = "";
      // 默认按最保守无痕态兜底：除非明确解析到非无痕目标标签页，否则绝不允许写入 storage.local
      let incognito = true;
      if (sender.tab && typeof sender.tab.id === "number") {
        host = extractHttpHost(sender.tab.url || msg.pageUrl || "");
        incognito = Boolean(sender.tab.incognito);
      } else {
        let targetTab = null;
        if (typeof msg.tabId === "number" && msg.tabId >= 0) {
          try {
            targetTab = await promisify(api.tabs.get.bind(api.tabs), msg.tabId);
          } catch {
            targetTab = null;
          }
        }
        if (!targetTab) {
          targetTab = await getActiveTabSafe();
        }
        if (targetTab && targetTab.url) {
          host = extractHttpHost(targetTab.url);
          incognito = Boolean(targetTab.incognito || msg.incognito);
        } else {
          // 查不到有效目标标签页时即使回退 msg.pageUrl，也强制视为无痕态不落盘
          host = extractHttpHost(msg.pageUrl || "");
          incognito = true;
        }
      }
      if (!host) {
        sendResponse({ ok: false, message: i18nMsg("errNoActiveSite", "Current tab is not a configurable website") });
        return;
      }
      const nextEnabled = await setOverlaySiteEnabled(host, Boolean(msg.enabled), incognito);
      sendResponse({ ok: true, host, enabled: nextEnabled, incognito });
    })();
    return true;
  }

  // 来自视频悬浮按钮：下载单条媒体流
  if (msg.type === "overlay_download_media" && sender.tab && typeof sender.tab.id === "number") {
    void (async () => {
      const tabId = sender.tab.id;
      const ctx = await resolveTabContext(tabId, Boolean(sender.tab.incognito));
      const bucket = tabMedia.get(tabId);
      const targetUrl = String(msg.url || "");
      const item = bucket && [...bucket.items.values()].find((entry) =>
        entry.url === targetUrl && entry.frameId === (sender.frameId ?? null));
      if (bucket?.drmDetected || item?.drm || item?.status === "drm") {
        sendResponse({
          ok: false,
          accepted: false,
          code: "drm-restricted",
          message: i18nMsg("errDrmRestricted", "DRM-protected media cannot be downloaded"),
        });
        return;
      }
      const differentFrame = !item && bucket && [...bucket.items.values()].some((entry) => entry.url === targetUrl);
      if (differentFrame || (item && item.status !== "supported")) {
        sendResponse({
          ok: false,
          accepted: false,
          code: "unsupported-media",
          message: i18nMsg("errUnsupportedMedia", "This media format is not supported for direct download"),
        });
        return;
      }
      if (!targetUrl || !/^https?:\/\//i.test(targetUrl)) {
        sendResponse({
          ok: false,
          accepted: false,
          code: "invalid-url",
          message: i18nMsg("errInvalidUrl", "Invalid download URL"),
        });
        return;
      }
      // 未在 tabMedia 命中的直链必须经 classifyMediaResource 二次核验，严禁放行 FLV / 切片 / 未知格式
      if (!item) {
        const classified = classifyMediaResource(targetUrl, "");
        if (!classified || !classified.downloadable) {
          sendResponse({
            ok: false,
            accepted: false,
            code: "unsupported-media",
            message: i18nMsg("errUnsupportedMedia", "This media format is not supported for direct download"),
          });
          return;
        }
      }
      try {
        const reply = await submitSingleDownload({
          mode: "media",
          url: targetUrl,
          pageUrl: item?.pageUrl || ctx.pageUrl,
          filename: item?.filename || msg.filename || "",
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

  // 来自视频悬浮按钮：将该视频对应的多条可下载流全部提交进批量预览
  if (msg.type === "overlay_download_batch" && sender.tab && typeof sender.tab.id === "number") {
    void (async () => {
      const tabId = sender.tab.id;
      const ctx = await resolveTabContext(tabId, Boolean(sender.tab.incognito));
      const bucket = tabMedia.get(tabId);
      if (bucket?.drmDetected) {
        sendResponse({
          ok: false,
          accepted: false,
          code: "drm-restricted",
          message: i18nMsg("errDrmRestricted", "DRM-protected media cannot be downloaded"),
        });
        return;
      }
      const allItems = frameMedia(bucket, sender.frameId);
      const selected = filterSelectableMediaItems(allItems, Array.isArray(msg.urls) ? msg.urls : []);
      if (selected.length === 0) {
        sendResponse({
          ok: false,
          accepted: false,
          code: "no-downloadable-media",
          message: i18nMsg("errNoDownloadableMedia", "No downloadable media items selected"),
        });
        return;
      }
      try {
        if (selected.length === 1) {
          const reply = await submitSingleDownload({
            mode: "media",
            url: selected[0].url,
            pageUrl: selected[0].pageUrl || ctx.pageUrl,
            filename: selected[0].filename || "",
            incognito: ctx.incognito,
            cookieStoreId: ctx.cookieStoreId,
            method: "GET",
          });
          sendResponse(reply);
          return;
        }
        const items = await buildBatchSubmissionItems(selected, {
          pageUrl: ctx.pageUrl,
          cookieStoreId: ctx.cookieStoreId,
          incognito: ctx.incognito,
          strictSameSiteCookies: false,
        });
        const reply = await submitBatchDownload({
          pageUrl: ctx.pageUrl,
          pageTitle: ctx.pageTitle,
          incognito: ctx.incognito,
          items,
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

  if (["popup_choose_video", "popup_download_media", "popup_download_media_batch", "popup_state"].includes(msg.type) &&
      (sender.id !== api.runtime.id || sender.url !== api.runtime.getURL("popup/popup.html"))) {
    sendResponse({ ok: false, accepted: false, code: "invalid-caller" });
    return false;
  }
  if (msg.type === "popup_choose_video") {
    chooseVideo(msg).then(sendResponse, (err) => sendResponse({
      ok: false, accepted: false, message: err instanceof Error ? err.message : String(err),
    }));
    return true;
  }

  // 来自弹窗：获取当前状态、本页嗅探到的媒体列表与当前站点视频悬浮按钮开关
  if (msg.type === "popup_state") {
    void (async () => {
      await ensureOverlayPrefsLoaded();
      const state = await syncHostAndRules();
      const tab = await getActiveTabSafe();
      const tabId = tab?.id ?? -1;
      const bucket = tabMedia.get(tabId);
      const items = bucket ? Array.from(bucket.items.values()) : [];
      const tabUrl = tab?.url || "";
      const incognito = Boolean(tab?.incognito);
      const siteHost = extractHttpHost(tabUrl);
      sendResponse({
        ok: true,
        extensionVersion: EXTENSION_VERSION,
        browser: bridge.browser,
        host: state,
        tab: tab
          ? {
              id: tab.id,
              url: tabUrl,
              title: tab.title || "",
              incognito,
              host: siteHost,
            }
          : null,
        overlayEnabled: siteHost ? isOverlayEnabledForTab(tabUrl, incognito) : false,
        lastFeedback: tabId >= 0 ? consumeTabFeedback(tabId) : null,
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
      const item = bucket?.items.get(msg.key);
      if (!item || bucket.drmDetected || tabId !== msg.tabId || tab?.url !== msg.pageUrl || item.pageUrl !== tab.url) {
        sendResponse({ ok: false, message: i18nMsg("errNoDownloadableMedia", "No downloadable media items selected") });
        return;
      }
      if (item.status === "drm" || item.drm) {
        sendResponse({
          ok: false,
          code: "drm-restricted",
          message: i18nMsg("errDrmRestricted", "DRM-protected media cannot be downloaded"),
        });
        return;
      }
      if (item.status !== "supported") {
        sendResponse({
          ok: false,
          code: "unsupported-media",
          message: i18nMsg("errUnsupportedMedia", "This media format is not supported for direct download"),
        });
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

  // 来自弹窗：多选媒体批量提交（1 条走单任务，2+ 条进批量预览；严禁 DRM 与不可下载项通过）
  if (msg.type === "popup_download_media_batch") {
    void (async () => {
      const tab = await getActiveTabSafe();
      const tabId = tab?.id ?? -1;
      const bucket = tabMedia.get(tabId);
      const keys = Array.isArray(msg.keys) ? msg.keys : [];
      const selected = keys.map((key) => bucket?.items.get(key));
      if (!selected.length || bucket?.drmDetected || tabId !== msg.tabId || tab?.url !== msg.pageUrl ||
          new Set(keys).size !== keys.length || selected.some((item) =>
            !item || item.pageUrl !== tab.url || item.drm || !item.downloadable || item.status !== "supported")) {
        sendResponse({
          ok: false,
          accepted: false,
          code: "no-downloadable-media",
          message: i18nMsg("errNoDownloadableMedia", "No downloadable media items selected"),
        });
        return;
      }
      const ctx = await resolveTabContext(tabId, Boolean(tab?.incognito));
      try {
        if (selected.length === 1) {
          const one = selected[0];
          const reply = await submitSingleDownload({
            mode: "media",
            url: one.url,
            pageUrl: one.pageUrl || ctx.pageUrl,
            filename: one.filename || "",
            incognito: ctx.incognito,
            cookieStoreId: ctx.cookieStoreId,
            method: "GET",
          });
          sendResponse({ ...reply, kind: "single" });
          return;
        }
        const items = await buildBatchSubmissionItems(selected, {
          pageUrl: ctx.pageUrl,
          cookieStoreId: ctx.cookieStoreId,
          incognito: ctx.incognito,
          strictSameSiteCookies: false,
        });
        const reply = await submitBatchDownload({
          pageUrl: ctx.pageUrl,
          pageTitle: ctx.pageTitle || tab?.title || "",
          incognito: ctx.incognito,
          items,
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

// 启动时同步一次状态、菜单与站点悬浮开关
setupContextMenu();
void ensureOverlayPrefsLoaded();
void syncHostAndRules();
