// 网页媒体识别、元信息解析与 DRM 检测纯函数。
// 明确区分三种状态：
// - "supported": 已识别且当前版本 Solen 能够下载（HLS、DASH、MP4、MKV、MOV、WEBM、TS、音频文件等且无 DRM）
// - "detected-only": 已识别到媒体但暂不支持直接下载（如 HTTP-FLV 或无源地址的 MSE blob）
// - "drm": 检测到 DRM 版权保护（EME / SAMPLE-AES / MPD ContentProtection），明确标记并禁止下载

export function canChooseVideo(item) {
  return item.status === "supported" && item.downloadable && !item.drm && !item.nonGet &&
    ["HLS", "DASH", "MP4", "M4A", "MKV", "MOV", "WEBM"].includes(item.format) &&
    !item.contentType?.startsWith("audio/webm");
}

const FORMAT_RULES = [
  { format: "HLS", ext: ["m3u8"], mimes: ["application/vnd.apple.mpegurl", "application/x-mpegurl", "audio/mpegurl"], downloadable: true },
  { format: "DASH", ext: ["mpd"], mimes: ["application/dash+xml"], downloadable: true },
  { format: "MP4", ext: ["mp4", "m4v"], mimes: ["video/mp4"], downloadable: true },
  { format: "M4A", ext: ["m4a"], mimes: ["audio/mp4", "audio/x-m4a"], downloadable: true },
  { format: "FLV", ext: ["flv"], mimes: ["video/x-flv", "flv-application/octet-stream"], downloadable: false },
  { format: "WEBM", ext: ["webm"], mimes: ["video/webm", "audio/webm"], downloadable: true },
  { format: "MKV", ext: ["mkv"], mimes: ["video/x-matroska"], downloadable: true },
  { format: "MOV", ext: ["mov"], mimes: ["video/quicktime"], downloadable: true },
  { format: "MP3", ext: ["mp3"], mimes: ["audio/mpeg"], downloadable: true },
  { format: "OPUS", ext: ["opus", "ogg"], mimes: ["audio/ogg", "audio/opus"], downloadable: true },
];

// 过滤零散分片请求，避免把几百个 .ts / .m4s 分片刷满弹窗列表
const SEGMENT_EXT_RE = /\.(m4s|cmfv|cmfa|cmft|ts)(\?|#|$)/i;
const INIT_SEGMENT_RE = /(?:^|[/_-])(init|seg|chunk|frag)[_-]?\d*\.(mp4|m4s|m4v|m4a)(\?|#|$)/i;

// 已知 DRM KeySystem / UUID 特征
const DRM_HLS_RE = /#EXT-X-KEY:[^\n]*(METHOD\s*=\s*SAMPLE-AES(?:-[A-Z0-9-]+)?|KEYFORMAT\s*=\s*"(?:urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed|com\.apple\.streamingkeydelivery|com\.microsoft\.playready)[^"]*")/i;
const DRM_MPD_CONTENT_PROTECTION_RE = /<(?:\w+:)?ContentProtection\b[^>]*>/gi;
const DRM_UUID_RE = /(edef8ba9-79d6-4ace-a3c8-27dcd51d21ed|9a04f079-9840-4286-ab92-e65be0885f95|94ce86fb-07ff-4f43-adb8-93d2fa968ca2|urn:mpeg:dash:mp4protection:2011)/i;

/**
 * 识别 URL 与可选 Content-Type 是否对应可展示的媒体条目。
 * 返回 null 表示非媒体或仅为底层分片。
 *
 * @param {string} rawUrl
 * @param {string} [contentType]
 * @returns {{ format: string, downloadable: boolean } | null}
 */
export function classifyMediaResource(rawUrl, contentType = "") {
  if (!rawUrl || typeof rawUrl !== "string") {
    return null;
  }
  let parsed;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return null;
  }
  const mime = String(contentType || "").split(";")[0].trim().toLowerCase();
  const pathname = parsed.pathname.toLowerCase();
  const lastSegment = pathname.split("/").filter(Boolean).pop() || "";
  const dot = lastSegment.lastIndexOf(".");
  const ext = dot > 0 ? lastSegment.slice(dot + 1) : "";

  // 忽略音视频切片（HLS/DASH 本身已由清单捕获）
  if (SEGMENT_EXT_RE.test(pathname) && ext !== "m3u8" && ext !== "mpd") {
    return null;
  }
  if ((ext === "mp4" || ext === "m4v" || ext === "m4a") && INIT_SEGMENT_RE.test(pathname)) {
    return null;
  }

  // Azure Media Services 等清单 URL 形如 manifest(format=mpd-time-csf) / manifest(format=m3u8-aapl)
  if (lastSegment.includes("format=mpd")) {
    return { format: "DASH", downloadable: true };
  }
  if (lastSegment.includes("format=m3u8")) {
    return { format: "HLS", downloadable: true };
  }

  for (const rule of FORMAT_RULES) {
    if (ext && rule.ext.includes(ext)) {
      return { format: rule.format, downloadable: rule.downloadable };
    }
    if (mime && rule.mimes.includes(mime)) {
      return { format: rule.format, downloadable: rule.downloadable };
    }
  }
  return null;
}

/**
 * 检查 HLS 清单文本是否包含 DRM 加密特征（SAMPLE-AES / Widevine / FairPlay / PlayReady），
 * 并尽量解析可确认的最高分辨率（画质）与总时长。
 *
 * @param {string} text
 * @returns {{ drm: boolean, drmSystem: string | null, quality: string | null, durationSec: number | null }}
 */
export function inspectHlsManifest(text) {
  const source = String(text || "");
  let drm = false;
  let drmSystem = null;
  const drmMatch = source.match(DRM_HLS_RE);
  if (drmMatch) {
    drm = true;
    const raw = drmMatch[0].toLowerCase();
    if (raw.includes("edef8ba9")) {
      drmSystem = "Widevine";
    } else if (raw.includes("streamingkeydelivery")) {
      drmSystem = "FairPlay";
    } else if (raw.includes("playready")) {
      drmSystem = "PlayReady";
    } else {
      drmSystem = "SAMPLE-AES";
    }
  }
  let bestShortSide = 0;
  let bestWidth = null;
  let bestHeight = null;
  for (const match of source.matchAll(/RESOLUTION\s*=\s*(\d+)x(\d+)/gi)) {
    const w = Number(match[1]);
    const h = Number(match[2]);
    if (w > 0 && h > 0) {
      const shortSide = Math.min(w, h);
      if (shortSide > bestShortSide) {
        bestShortSide = shortSide;
        bestWidth = w;
        bestHeight = h;
      }
    }
  }
  let durationSec = 0;
  let hasInf = false;
  for (const match of source.matchAll(/#EXTINF:([0-9]+(?:\.[0-9]+)?)/gi)) {
    const val = Number(match[1]);
    if (Number.isFinite(val) && val > 0) {
      durationSec += val;
      hasInf = true;
    }
  }
  return {
    drm,
    drmSystem,
    quality: bestShortSide > 0 ? `${bestShortSide}p` : null,
    width: bestWidth,
    height: bestHeight,
    durationSec: hasInf ? Math.round(durationSec) : null,
  };
}

/**
 * 检查 DASH MPD 清单文本是否包含 DRM ContentProtection，并提取可确认的最高分辨率与时长。
 *
 * @param {string} text
 * @returns {{ drm: boolean, drmSystem: string | null, quality: string | null, durationSec: number | null }}
 */
export function inspectDashManifest(text) {
  const source = String(text || "");
  let drm = false;
  let drmSystem = null;
  const tags = source.match(DRM_MPD_CONTENT_PROTECTION_RE) || [];
  for (const tag of tags) {
    const lower = tag.toLowerCase();
    if (DRM_UUID_RE.test(tag) || !lower.includes("clearkey")) {
      drm = true;
      if (lower.includes("edef8ba9")) {
        drmSystem = "Widevine";
        break;
      }
      if (lower.includes("9a04f079")) {
        drmSystem = "PlayReady";
      } else if (lower.includes("94ce86fb")) {
        drmSystem = "FairPlay";
      } else if (!drmSystem) {
        drmSystem = "DRM";
      }
    }
  }
  let bestShortSide = 0;
  let bestWidth = null;
  let bestHeight = null;
  for (const match of source.matchAll(/<Representation\b[^>]*>/gi)) {
    const tag = match[0];
    const wMatch = tag.match(/\bwidth\s*=\s*"(\d+)"/i);
    const hMatch = tag.match(/\bheight\s*=\s*"(\d+)"/i);
    if (wMatch && hMatch) {
      const w = Number(wMatch[1]);
      const h = Number(hMatch[1]);
      if (w > 0 && h > 0) {
        const shortSide = Math.min(w, h);
        if (shortSide > bestShortSide) {
          bestShortSide = shortSide;
          bestWidth = w;
          bestHeight = h;
        }
      }
    }
  }
  const durMatch = source.match(/mediaPresentationDuration\s*=\s*"PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+(?:\.\d+)?)S)?"/i);
  let durationSec = null;
  if (durMatch && (durMatch[1] || durMatch[2] || durMatch[3])) {
    const h = Number(durMatch[1] || 0);
    const m = Number(durMatch[2] || 0);
    const s = Number(durMatch[3] || 0);
    durationSec = Math.round(h * 3600 + m * 60 + s);
  }
  return {
    drm,
    drmSystem,
    quality: bestShortSide > 0 ? `${bestShortSide}p` : null,
    width: bestWidth,
    height: bestHeight,
    durationSec,
  };
}

/**
 * 根据识别结果计算媒体条目的最终支持状态，明确区分「识别到媒体」「能够下载」与「DRM 禁止下载」。
 *
 * @param {{ downloadable: boolean, drm?: boolean }} item
 * @returns {"drm" | "supported" | "detected-only"}
 */
export function resolveSupportStatus(item) {
  if (item.drm) {
    return "drm";
  }
  return item.downloadable ? "supported" : "detected-only";
}

/**
 * 识别 EME keySystem 字符串对应的人类可读 DRM 名称。
 * @param {string} keySystem
 * @returns {string}
 */
export function formatDrmSystem(keySystem) {
  const lower = String(keySystem || "").toLowerCase();
  if (lower.includes("widevine")) return "Widevine";
  if (lower.includes("playready")) return "PlayReady";
  if (lower.includes("fairplay") || lower.includes("fps")) return "FairPlay";
  if (lower.includes("clearkey")) return "ClearKey";
  return "DRM";
}

/**
 * 格式化字节数（十进制 1000，与桌面端 format::bytes 一致）。
 * @param {number | null | undefined} bytes
 * @returns {string | null}
 */
export function formatBytes(bytes) {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return null;
  }
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (idx < units.length - 1 && Math.round(value * 10) / 10 >= 1000) {
    value /= 1000;
    idx += 1;
  }
  return idx === 0 ? `${Math.round(value)} B` : `${value.toFixed(1)} ${units[idx]}`;
}

/**
 * 格式化时长（秒 -> mm:ss 或 h:mm:ss）。
 * @param {number | null | undefined} seconds
 * @returns {string | null}
 */
export function formatDuration(seconds) {
  if (!Number.isFinite(seconds) || seconds <= 0) {
    return null;
  }
  const total = Math.round(seconds);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (n) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}
