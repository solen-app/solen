// 接管与放行判定纯函数（可在浏览器与 Node.js 测试中共同运行）。

import { METHOD_CACHE_TTL_MS } from "./constants.js";

/**
 * 规范化主机名（小写、去掉尾点）。
 * @param {string} host
 * @returns {string}
 */
export function normalizeHost(host) {
  return String(host || "").trim().replace(/\.+$/, "").toLowerCase();
}

/**
 * 从 URL 提取主机名；非法或非 http(s) URL 返回空串。
 * @param {string} rawUrl
 * @returns {string}
 */
export function extractHttpHost(rawUrl) {
  try {
    const parsed = new URL(rawUrl);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return "";
    }
    return normalizeHost(parsed.hostname);
  } catch {
    return "";
  }
}

/**
 * 判断站点主机是否命中「不接管的网站」列表（支持子域名匹配：example.com 匹配 sub.example.com）。
 * @param {string} host
 * @param {string[]} excludedSites
 * @returns {boolean}
 */
export function isSiteExcluded(host, excludedSites) {
  const normalized = normalizeHost(host);
  if (!normalized || !Array.isArray(excludedSites)) {
    return false;
  }
  for (const raw of excludedSites) {
    const pattern = normalizeHost(raw);
    if (!pattern) {
      continue;
    }
    if (normalized === pattern || normalized.endsWith(`.${pattern}`)) {
      return true;
    }
  }
  return false;
}

/**
 * 从文件名或 URL 路径提取小写扩展名（不含点）。
 * @param {string} filename
 * @param {string} rawUrl
 * @returns {string}
 */
export function extractExtension(filename, rawUrl) {
  const fromName = extractExtFromName(filename);
  if (fromName) {
    return fromName;
  }
  try {
    const parsed = new URL(rawUrl);
    const segments = parsed.pathname.split("/").filter(Boolean);
    if (segments.length > 0) {
      const last = decodeURIComponent(segments[segments.length - 1]);
      return extractExtFromName(last);
    }
  } catch {
    // 忽略无法解析的 URL
  }
  return "";
}

/**
 * @param {string} name
 * @returns {string}
 */
function extractExtFromName(name) {
  const base = String(name || "").trim().split(/[\\/]/).pop() || "";
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) {
    return "";
  }
  const ext = base.slice(dot + 1).toLowerCase();
  return /^[a-z0-9+_-]{1,16}$/.test(ext) ? ext : "";
}

/**
 * 判断 Cookie Store ID 是否属于无痕/私密浏览上下文。
 * - Firefox 固定为 `"firefox-private"`（严禁把 `"firefox-default"` 或 Multi-Account Containers 的 `"firefox-container-*"` 当作私密 Store）；
 * - Chromium 默认普通 Store 为 `"0"`，无痕窗口使用独立的非 `"0"` Store。
 * @param {string | null | undefined} storeId
 * @returns {boolean}
 */
export function isPrivateCookieStore(storeId) {
  if (typeof storeId !== "string" || !storeId) {
    return false;
  }
  if (storeId === "firefox-private") {
    return true;
  }
  if (storeId === "0" || storeId === "firefox-default" || storeId.startsWith("firefox-container-")) {
    return false;
  }
  return !storeId.startsWith("firefox-");
}

/**
 * webRequest 的 requestId 在重定向链内保持不变，DownloadItem 没有对应的 ID。
 * 只接管可唯一匹配到成功响应、且全链路均为 GET 的下载。不能用当前标签或最后一次同址请求推断。
 */
export class DownloadRequests {
  byId = new Map();

  // 仅新请求可以消费一次临时放行，重定向沿用发起时的决定。
  observe({ requestId, method, url, tabId, type, statusCode, timeStamp, sizeBytes, source }, now = Date.now(), altBypass = false) {
    if (!requestId || !["main_frame", "sub_frame", "other"].includes(type)) return false;
    const prior = this.byId.get(requestId);
    const hosts = prior?.hosts ?? new Set();
    hosts.add(extractHttpHost(url));
    this.byId.set(requestId, {
      hosts,
      requestId,
      source: prior ? prior.source : source,
      initial: prior?.initial ?? url,
      started: prior?.started ?? Math.floor(timeStamp),
      sizeBytes,
      url,
      tabId: prior?.tabId ?? tabId,
      // 仅请求发起时的按键有效，慢响应和后续重定向均沿用该决定。
      altBypass: prior?.altBypass ?? altBypass,
      get: method === "GET" && (prior ? prior.get : statusCode === undefined),
      responded: statusCode >= 200 && statusCode < 300,
      at: now,
    });
    if (this.byId.size > 512) this.prune(now);
    return !prior && statusCode === undefined;
  }

  prune(now) {
    for (const [key, request] of this.byId) {
      if (now - request.at > METHOD_CACHE_TTL_MS) this.byId.delete(key);
    }
  }

  // undefined 表示尚未观察到请求，null 表示已排除交接。歧义和非 GET 不可在记录过期后重新匹配。
  candidate(item, now = Date.now()) {
    this.prune(now);
    if (item.method && item.method !== "GET") return null;
    let match;
    for (const request of this.byId.values()) {
      if (item.finalUrl) {
        if (request.initial !== item.url || request.url !== item.finalUrl) continue;
      } else if (request.initial !== item.url && request.url !== item.url) {
        continue;
      }
      if (request.started > Date.parse(item.startTime)) return null;
      if (match || !request.get || request.tabId < 0) return null;
      if (request.downloadId !== undefined && request.downloadId !== item.id) return null;
      match = request;
    }
    return match;
  }

  match(item, now = Date.now()) {
    const request = this.candidate(item, now);
    if (!request?.responded) return null;
    request.downloadId = item.id;
    return request;
  }
}

export function validRules(rules) {
  const strings = (items) => Array.isArray(items) && items.every((item) => typeof item === "string" && item.trim());
  return typeof rules?.autoTakeover === "boolean"
    && Number.isSafeInteger(rules.minSizeBytes) && rules.minSizeBytes >= 0
    && strings(rules.extensions) && strings(rules.excludedSites);
}

/**
 * 综合判定是否应自动接管一次浏览器下载。
 *
 * 严格遵循零丢单与安全红线：
 * - 仅接管幂等 GET 请求（POST / PUT 等一律放行给浏览器）；
 * - 仅接管 http / https 协议；
 * - 按住 Option / Alt 时放行给浏览器；
 * - 主程序未连接或总开关关闭时放行；
 * - 排除站点命中（来源页或下载地址）时放行；
 * - 已知大小小于 minSizeBytes 时放行；
 * - 扩展名列表非空且不匹配时放行。
 *
 * @param {{
 *   url: string,
 *   referrer?: string,
 *   filename?: string,
 *   fileSize?: number,
 *   method?: string,
 *   altBypass?: boolean,
 *   appRunning?: boolean,
 *   rules?: object,
 *   hosts?: Set<string>,
 * }} candidate
 * @returns {{ takeover: boolean, reason: string }}
 */
export function shouldAutoTakeover(candidate) {
  if (!candidate || !candidate.appRunning) {
    return { takeover: false, reason: "app-not-running" };
  }
  const rules = candidate.rules;
  if (!validRules(rules)) return { takeover: false, reason: "invalid-rules" };
  if (!rules.autoTakeover) {
    return { takeover: false, reason: "takeover-disabled" };
  }
  if (candidate.altBypass) {
    return { takeover: false, reason: "modifier-bypass" };
  }
  const method = String(candidate.method || "").trim().toUpperCase();
  if (!method) {
    return { takeover: false, reason: "unknown-method" };
  }
  if (method !== "GET") {
    return { takeover: false, reason: "non-get" };
  }
  const downloadHost = extractHttpHost(candidate.url);
  if (!downloadHost) {
    return { takeover: false, reason: "unsupported-scheme" };
  }
  const referrerHost = extractHttpHost(candidate.referrer || "");
  if (
    isSiteExcluded(downloadHost, rules.excludedSites) ||
    Array.from(candidate.hosts ?? []).some((host) => isSiteExcluded(host, rules.excludedSites)) ||
    (referrerHost && isSiteExcluded(referrerHost, rules.excludedSites))
  ) {
    return { takeover: false, reason: "site-excluded" };
  }
  const minSize = rules.minSizeBytes;
  const fileSize = Number(candidate.fileSize);
  if (minSize > 0 && Number.isFinite(fileSize) && fileSize > 0 && fileSize < minSize) {
    return { takeover: false, reason: "below-min-size" };
  }
  const allowedExts = rules.extensions.map((e) => e.trim().replace(/^\./, "").toLowerCase());
  if (allowedExts.length > 0) {
    const ext = extractExtension(candidate.filename || "", candidate.url);
    if (!ext || !allowedExts.includes(ext)) {
      return { takeover: false, reason: "extension-filtered" };
    }
  }
  return { takeover: true, reason: "matched" };
}
