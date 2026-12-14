// 视频悬浮按钮的可见性过滤、站点开关策略（无痕零持久化）与候选流匹配纯函数。

import { VIDEO_OVERLAY_MIN_HEIGHT, VIDEO_OVERLAY_MIN_WIDTH } from "./constants.js";
import { normalizeHost } from "./rules.js";

/**
 * 判断某个 `<video>` 元素是否满足注入悬浮下载条的条件：
 * - 逻辑宽高均不低于阈值（过滤微小图标、装饰动画与跟踪像素）；
 * - 处于可见态（非 display:none / visibility:hidden / opacity === 0）；
 * - 不处于全屏态（避免遮挡全屏原生控制栏）。
 *
 * @param {{
 *   width: number,
 *   height: number,
 *   visible?: boolean,
 *   opacity?: number,
 *   inFullscreen?: boolean,
 *   minWidth?: number,
 *   minHeight?: number,
 * }} metrics
 * @returns {boolean}
 */
export function shouldAttachVideoOverlay(metrics) {
  if (!metrics || typeof metrics !== "object") {
    return false;
  }
  if (metrics.inFullscreen) {
    return false;
  }
  if (metrics.visible === false) {
    return false;
  }
  if (typeof metrics.opacity === "number" && metrics.opacity <= 0.05) {
    return false;
  }
  const minW = Number(metrics.minWidth ?? VIDEO_OVERLAY_MIN_WIDTH);
  const minH = Number(metrics.minHeight ?? VIDEO_OVERLAY_MIN_HEIGHT);
  const w = Number(metrics.width);
  const h = Number(metrics.height);
  if (!Number.isFinite(w) || !Number.isFinite(h)) {
    return false;
  }
  return w >= minW && h >= minH;
}

/**
 * 判断指定站点当前是否禁用了视频悬浮按钮。
 *
 * @param {string} host
 * @param {string[]} persistedDisabledHosts 普通窗口持久化禁用列表
 * @param {Record<string, boolean>} [sessionOverrides] 无痕会话内存覆盖（true=禁用，false=开启）
 * @returns {boolean}
 */
export function isOverlayDisabledForHost(host, persistedDisabledHosts, sessionOverrides = {}) {
  const normalized = normalizeHost(host);
  if (!normalized) {
    return true;
  }
  if (
    sessionOverrides &&
    Object.prototype.hasOwnProperty.call(sessionOverrides, normalized)
  ) {
    return Boolean(sessionOverrides[normalized]);
  }
  if (!Array.isArray(persistedDisabledHosts)) {
    return false;
  }
  return persistedDisabledHosts.some((h) => normalizeHost(h) === normalized);
}

/**
 * 处理「在此网站关闭/开启视频悬浮按钮」切换：
 * - 普通窗口（`incognito === false`）：更新持久化列表 `persistedDisabledHosts`，返回 `shouldPersist: true`；
 * - 无痕/私密窗口（`incognito === true`）：**严禁修改持久化列表**，返回 `shouldPersist: false`，
 *   仅在内存 `sessionOverrides` 中记录当前会话覆盖，杜绝向 `storage.local` 泄露无痕浏览过的域名。
 *
 * @param {{
 *   host: string,
 *   enabled: boolean,
 *   incognito: boolean,
 *   persistedDisabledHosts?: string[],
 *   sessionOverrides?: Record<string, boolean>,
 * }} params
 * @returns {{
 *   persistedDisabledHosts: string[],
 *   sessionOverrides: Record<string, boolean>,
 *   shouldPersist: boolean,
 *   disabled: boolean,
 * }}
 */
export function applyOverlaySiteToggle({
  host,
  enabled,
  incognito,
  persistedDisabledHosts = [],
  sessionOverrides = {},
}) {
  const normalized = normalizeHost(host);
  const nextPersisted = Array.isArray(persistedDisabledHosts)
    ? Array.from(new Set(persistedDisabledHosts.map(normalizeHost).filter(Boolean))).sort()
    : [];
  const nextSession = { ...(sessionOverrides || {}) };
  if (!normalized) {
    return {
      persistedDisabledHosts: nextPersisted,
      sessionOverrides: nextSession,
      shouldPersist: false,
      disabled: true,
    };
  }
  if (incognito) {
    // 无痕红线：绝不写入或改动 persistedDisabledHosts，仅写内存 sessionOverrides
    nextSession[normalized] = !enabled;
    return {
      persistedDisabledHosts: nextPersisted,
      sessionOverrides: nextSession,
      shouldPersist: false,
      disabled: !enabled,
    };
  }
  delete nextSession[normalized];
  const filtered = nextPersisted.filter((h) => h !== normalized);
  if (!enabled) {
    filtered.push(normalized);
    filtered.sort();
  }
  return {
    persistedDisabledHosts: filtered,
    sessionOverrides: nextSession,
    shouldPersist: true,
    disabled: !enabled,
  };
}

function qualityScore(item) {
  if (Number.isFinite(item?.height) && item.height > 0) {
    return Number(item.height);
  }
  const m = String(item?.quality || "").match(/(\d+)p/i);
  return m ? Number(m[1]) : 0;
}

/**
 * 为页面 `<video>` 元素匹配可供悬浮按钮展示与一键交接的媒体候选。
 *
 * @param {string[]} videoSources
 * @param {Array<Record<string, any>>} tabMediaItems
 * @param {{ videoDrm?: boolean, pageDrm?: boolean, drmSystem?: string | null }} [drmInfo]
 * @returns {{
 *   drm: boolean,
 *   drmSystem: string | null,
 *   downloadable: Array<Record<string, any>>,
 *   allItems: Array<Record<string, any>>,
 *   bestItem: Record<string, any> | null,
 * }}
 */
export function selectOverlayMediaForVideo(videoSources, tabMediaItems, drmInfo = {}) {
  const items = Array.isArray(tabMediaItems) ? tabMediaItems : [];
  const drmDetected = Boolean(drmInfo.videoDrm || drmInfo.pageDrm || items.some((i) => i.drm || i.status === "drm"));
  const drmSystem = drmInfo.drmSystem || items.find((i) => i.drmSystem)?.drmSystem || (drmDetected ? "DRM" : null);
  if (drmDetected) {
    return {
      drm: true,
      drmSystem,
      downloadable: [],
      allItems: items,
      bestItem: null,
    };
  }
  const srcSet = new Set(
    (Array.isArray(videoSources) ? videoSources : []).filter((u) => typeof u === "string" && /^https?:\/\//i.test(u)),
  );
  const downloadable = items
    .filter((i) => i && i.status === "supported" && !i.drm && i.downloadable !== false)
    .sort((a, b) => {
      const aMatch = srcSet.has(a.url) ? 1 : 0;
      const bMatch = srcSet.has(b.url) ? 1 : 0;
      if (aMatch !== bMatch) return bMatch - aMatch;
      const qDiff = qualityScore(b) - qualityScore(a);
      if (qDiff !== 0) return qDiff;
      return (b.sizeBytes || 0) - (a.sizeBytes || 0);
    });
  return {
    drm: false,
    drmSystem: null,
    downloadable,
    allItems: items,
    bestItem: downloadable[0] || null,
  };
}
