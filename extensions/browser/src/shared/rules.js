// 接管与放行判定纯函数（可在浏览器与 Node.js 测试中共同运行）。

import { DEFAULT_RULES } from "./constants.js";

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
 *   rules?: typeof DEFAULT_RULES | null,
 * }} candidate
 * @returns {{ takeover: boolean, reason: string }}
 */
export function shouldAutoTakeover(candidate) {
  if (!candidate || !candidate.appRunning) {
    return { takeover: false, reason: "app-not-running" };
  }
  const rules = candidate.rules || DEFAULT_RULES;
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
    (referrerHost && isSiteExcluded(referrerHost, rules.excludedSites))
  ) {
    return { takeover: false, reason: "site-excluded" };
  }
  const minSize = Number(rules.minSizeBytes || 0);
  const fileSize = Number(candidate.fileSize);
  if (minSize > 0 && Number.isFinite(fileSize) && fileSize > 0 && fileSize < minSize) {
    return { takeover: false, reason: "below-min-size" };
  }
  const allowedExts = Array.isArray(rules.extensions)
    ? rules.extensions.map((e) => String(e).trim().replace(/^\./, "").toLowerCase()).filter(Boolean)
    : [];
  if (allowedExts.length > 0) {
    const ext = extractExtension(candidate.filename || "", candidate.url);
    if (!ext || !allowedExts.includes(ext)) {
      return { takeover: false, reason: "extension-filtered" };
    }
  }
  return { takeover: true, reason: "matched" };
}
