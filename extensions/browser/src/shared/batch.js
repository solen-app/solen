// 扩展批量链接提取、跨站外链 Cookie 隔离与本页媒体多选过滤纯函数（浏览器与 Node.js 测试共用）。

import { MAX_BATCH_ITEMS } from "./constants.js";
import { normalizeHost } from "./rules.js";

// 常见多段公共后缀（防止 a.co.uk 与 b.co.uk 被误判为同站点）
const MULTI_PART_PUBLIC_SUFFIXES = new Set([
  "co.uk", "org.uk", "gov.uk", "ac.uk", "net.uk",
  "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn",
  "com.tw", "org.tw", "net.tw", "edu.tw", "gov.tw",
  "com.hk", "org.hk", "net.hk", "edu.hk", "gov.hk",
  "co.jp", "ne.jp", "or.jp", "ac.jp", "go.jp",
  "co.kr", "or.kr", "ne.kr", "go.kr",
  "com.au", "net.au", "org.au", "edu.au",
  "com.br", "net.br", "org.br",
  "com.sg", "com.my", "co.nz", "co.in", "com.mx",
]);

const IPV4_RE = /^(?:\d{1,3}\.){3}\d{1,3}$/;

/**
 * 提取主机名对应的可注册站点（近似 eTLD+1），用于严格同站点 Cookie 隔离判定。
 * IPv4 / IPv6 / localhost / 单段主机名原样返回（要求主机完全一致）。
 *
 * @param {string} rawHost
 * @returns {string}
 */
export function extractRegistrableSite(rawHost) {
  const host = normalizeHost(rawHost);
  if (!host) {
    return "";
  }
  if (host === "localhost" || host.includes(":") || IPV4_RE.test(host)) {
    return host;
  }
  const parts = host.split(".").filter(Boolean);
  if (parts.length <= 2) {
    return host;
  }
  const tail2 = `${parts[parts.length - 2]}.${parts[parts.length - 1]}`;
  if (MULTI_PART_PUBLIC_SUFFIXES.has(tail2) && parts.length >= 3) {
    return `${parts[parts.length - 3]}.${tail2}`;
  }
  return tail2;
}

/**
 * 判断批量采链时目标链接是否允许读取并附带浏览器中匹配该目标源的 Cookie：
 * - 双方均须为 http(s)；
 * - 禁止从 HTTPS 页面向 HTTP 目标降级发送 Cookie；
 * - 双方必须同站点（同一 eTLD+1，或 IP / localhost 主机名完全一致），
 *   严禁将主页面或第三方站点的 Cookie 附带给页面上的跨站外链。
 *
 * @param {string} pageUrl
 * @param {string} targetUrl
 * @returns {boolean}
 */
export function isSameSiteForCookies(pageUrl, targetUrl) {
  if (!pageUrl || !targetUrl) {
    return false;
  }
  let page;
  let target;
  try {
    page = new URL(pageUrl);
    target = new URL(targetUrl);
  } catch {
    return false;
  }
  if (
    (page.protocol !== "http:" && page.protocol !== "https:") ||
    (target.protocol !== "http:" && target.protocol !== "https:")
  ) {
    return false;
  }
  // 防止 HTTPS 页面向降级 HTTP 链接泄露 Cookie
  if (page.protocol === "https:" && target.protocol === "http:") {
    return false;
  }
  const pageHost = normalizeHost(page.hostname);
  const targetHost = normalizeHost(target.hostname);
  if (!pageHost || !targetHost) {
    return false;
  }
  if (pageHost === targetHost) {
    return true;
  }
  const pageSite = extractRegistrableSite(pageHost);
  const targetSite = extractRegistrableSite(targetHost);
  if (!pageSite || !targetSite) {
    return false;
  }
  // 公共后缀本身或 IP/localhost 不可跨主机匹配
  if (
    pageSite === "localhost" ||
    targetSite === "localhost" ||
    pageSite.includes(":") ||
    targetSite.includes(":") ||
    IPV4_RE.test(pageSite) ||
    IPV4_RE.test(targetSite)
  ) {
    return false;
  }
  return pageSite === targetSite;
}

/**
 * 判断是否应附加 Referer 头（防止从 HTTPS 页面降级向明文 HTTP 发送 Referer）。
 *
 * @param {string} pageUrl
 * @param {string} targetUrl
 * @returns {boolean}
 */
export function shouldAttachReferer(pageUrl, targetUrl) {
  if (!pageUrl || !targetUrl) {
    return false;
  }
  let page;
  let target;
  try {
    page = new URL(pageUrl);
    target = new URL(targetUrl);
  } catch {
    return false;
  }
  if (
    (page.protocol !== "http:" && page.protocol !== "https:") ||
    (target.protocol !== "http:" && target.protocol !== "https:")
  ) {
    return false;
  }
  if (page.protocol === "https:" && target.protocol === "http:") {
    return false;
  }
  return true;
}

/**
 * 规范化页面提取出的单条链接，过滤禁止协议与纯页内锚点。
 * 允许 `http:`、`https:` 与 `magnet:`；返回去掉 `#fragment` 的规范地址，无效时返回 null。
 *
 * @param {string} rawHref
 * @param {string} pageUrl
 * @returns {string | null}
 */
export function normalizeLinkUrl(rawHref, pageUrl) {
  const trimmed = String(rawHref || "").trim();
  if (!trimmed || trimmed.startsWith("#")) {
    return null;
  }
  const lower = trimmed.toLowerCase();
  if (
    lower.startsWith("javascript:") ||
    lower.startsWith("mailto:") ||
    lower.startsWith("tel:") ||
    lower.startsWith("blob:") ||
    lower.startsWith("data:") ||
    lower.startsWith("about:") ||
    lower.startsWith("file:") ||
    lower.startsWith("chrome:") ||
    lower.startsWith("edge:") ||
    lower.startsWith("moz-extension:") ||
    lower.startsWith("chrome-extension:")
  ) {
    return null;
  }
  if (lower.startsWith("magnet:")) {
    return /^magnet:\?.*xt=urn:btih:[a-z0-9]{32,40}/i.test(trimmed) ? trimmed : null;
  }
  let resolved;
  try {
    resolved = pageUrl ? new URL(trimmed, pageUrl) : new URL(trimmed);
  } catch {
    return null;
  }
  if (resolved.protocol !== "http:" && resolved.protocol !== "https:") {
    return null;
  }
  // 过滤指向当前页自身的纯页内锚点（例如 `<a href="/page#section-2">`）
  if (pageUrl) {
    try {
      const page = new URL(pageUrl);
      const pageNoHash = stripHash(page);
      const targetNoHash = stripHash(resolved);
      if (targetNoHash === pageNoHash) {
        return null;
      }
    } catch {
      // 忽略无效 pageUrl
    }
  }
  resolved.hash = "";
  return resolved.href;
}

function stripHash(parsedUrl) {
  const copy = new URL(parsedUrl.href);
  copy.hash = "";
  return copy.href;
}

/**
 * 从链接文字或 `download` 属性提取简洁可读的提示名称（不替代文件扩展名校验）。
 *
 * @param {string | undefined} downloadAttr
 * @param {string | undefined} linkText
 * @returns {string | null}
 */
function pickLinkHintName(downloadAttr, linkText) {
  const dl = String(downloadAttr || "").trim();
  if (dl && dl.length <= 160) {
    return dl;
  }
  const text = String(linkText || "")
    .replace(/\s+/g, " ")
    .trim();
  if (!text || text.length < 2 || text.length > 140) {
    return null;
  }
  // 链接文本本身是原始 URL 时交给宿主按 URL 推导
  if (/^(?:https?:\/\/|magnet:)/i.test(text)) {
    return null;
  }
  return text;
}

/**
 * 批量清洗、过滤并保序去重页面采集到的链接列表。
 *
 * @param {Array<{ href?: string, text?: string, download?: string }>} rawEntries
 * @param {string} pageUrl
 * @param {number} [maxItems]
 * @returns {Array<{ url: string, filename: string | null }>}
 */
export function collectDownloadableLinks(rawEntries, pageUrl, maxItems = MAX_BATCH_ITEMS) {
  if (!Array.isArray(rawEntries) || rawEntries.length === 0) {
    return [];
  }
  const limit = Math.max(1, Number(maxItems) || MAX_BATCH_ITEMS);
  /** @type {Map<string, { url: string, filename: string | null }>} */
  const deduped = new Map();
  for (const entry of rawEntries) {
    if (!entry || typeof entry !== "object") {
      continue;
    }
    const url = normalizeLinkUrl(entry.href, pageUrl);
    if (!url) {
      continue;
    }
    const hint = pickLinkHintName(entry.download, entry.text);
    const existing = deduped.get(url);
    if (existing) {
      if (!existing.filename && hint) {
        existing.filename = hint;
      }
      continue;
    }
    deduped.set(url, { url, filename: hint });
    if (deduped.size >= limit) {
      break;
    }
  }
  return Array.from(deduped.values());
}

/**
 * 构造单条提交给宿主的 HTTP 请求头，并执行跨站外链 Cookie 隔离校验。
 *
 * @param {{
 *   targetUrl: string,
 *   pageUrl?: string,
 *   userAgent?: string,
 *   cookieHeader?: string,
 *   strictSameSiteCookies?: boolean,
 * }} opts
 * @returns {[string, string][]}
 */
export function buildTargetHeaders({
  targetUrl,
  pageUrl = "",
  userAgent = "",
  cookieHeader = "",
  strictSameSiteCookies = false,
}) {
  if (!targetUrl || !/^https?:\/\//i.test(targetUrl)) {
    return [];
  }
  /** @type {[string, string][]} */
  const headers = [];
  if (pageUrl && shouldAttachReferer(pageUrl, targetUrl)) {
    headers.push(["Referer", pageUrl]);
  }
  if (userAgent) {
    headers.push(["User-Agent", userAgent]);
  }
  if (cookieHeader && (!strictSameSiteCookies || isSameSiteForCookies(pageUrl, targetUrl))) {
    headers.push(["Cookie", cookieHeader]);
  }
  return headers;
}

/**
 * 过滤弹窗多选提交的媒体列表：严禁任何 DRM 或不可下载（detected-only）条目通过。
 *
 * @param {Array<Record<string, any>>} tabItems
 * @param {string[]} selectedUrls
 * @returns {Array<Record<string, any>>}
 */
export function filterSelectableMediaItems(tabItems, selectedUrls) {
  if (!Array.isArray(tabItems) || !Array.isArray(selectedUrls) || selectedUrls.length === 0) {
    return [];
  }
  const wanted = new Set(selectedUrls.map((u) => String(u || "")));
  const out = [];
  for (const item of tabItems) {
    if (!item || !item.url || !wanted.has(item.url)) {
      continue;
    }
    if (item.drm || item.status !== "supported" || item.downloadable === false) {
      continue;
    }
    out.push(item);
  }
  return out;
}
