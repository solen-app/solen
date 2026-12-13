import { formatBytes, formatDuration } from "../shared/media.js";
import { api } from "../shared/native.js";

function msg(key, substitutions) {
  return api.i18n.getMessage(key, substitutions) || key;
}

function sendBg(payload) {
  if (typeof globalThis.browser !== "undefined") {
    return api.runtime.sendMessage(payload);
  }
  return new Promise((resolve, reject) => {
    api.runtime.sendMessage(payload, (res) => {
      if (api.runtime.lastError) {
        reject(new Error(api.runtime.lastError.message));
      } else {
        resolve(res);
      }
    });
  });
}

const elRefresh = document.getElementById("btn-refresh");
const elSettings = document.getElementById("btn-settings");
const elStatusDot = document.getElementById("status-dot");
const elStatusTitle = document.getElementById("status-title");
const elStatusDetail = document.getElementById("status-detail");
const elIncognito = document.getElementById("incognito-banner");
const elMediaHeading = document.getElementById("media-heading");
const elMediaSummary = document.getElementById("media-summary");
const elMediaList = document.getElementById("media-list");
const elMediaEmpty = document.getElementById("media-empty");
const elFeedback = document.getElementById("feedback");
const elShortcut = document.getElementById("shortcut-hint");

function initStaticText() {
  elRefresh.textContent = msg("btnRefresh");
  elSettings.textContent = msg("btnOpenApp");
  elMediaHeading.textContent = msg("sectionMedia");
  elMediaEmpty.textContent = msg("mediaEmpty");
  elIncognito.textContent = msg("incognitoNotice");
  const isMac = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || "");
  elShortcut.textContent = msg(isMac ? "shortcutHintMac" : "shortcutHintOther");
}

function renderStatus(state) {
  const host = state.host || {};
  elStatusDot.className = "dot";
  if (host.appRunning) {
    elStatusDot.classList.add("ok");
    elStatusTitle.textContent = msg("statusConnected");
    const takeoverLabel = host.rules?.autoTakeover ? msg("takeoverOn") : msg("takeoverOff");
    elStatusDetail.textContent = msg("statusConnectedDetail", [takeoverLabel]);
    elSettings.disabled = false;
  } else if (host.reachable) {
    elStatusDot.classList.add("warn");
    elStatusTitle.textContent = msg("statusNotRunning");
    elStatusDetail.textContent = msg("statusNotRunningDetail");
    elSettings.disabled = true;
  } else {
    elStatusDot.classList.add("warn");
    elStatusTitle.textContent = msg("statusDisconnected");
    elStatusDetail.textContent = host.lastError || msg("statusDisconnectedDetail");
    elSettings.disabled = true;
  }
  elIncognito.classList.toggle("hidden", !state.tab?.incognito);
}

function renderMedia(state) {
  const items = Array.isArray(state.media) ? state.media : [];
  const downloadableCount = items.filter((item) => item.status === "supported").length;
  elMediaSummary.textContent = msg("mediaSummary", [String(items.length), String(downloadableCount)]);
  elMediaList.replaceChildren();
  elMediaEmpty.classList.toggle("hidden", items.length > 0);
  elFeedback.classList.add("hidden");

  for (const item of items) {
    const row = document.createElement("div");
    row.className = "media-item";

    const info = document.createElement("div");
    info.className = "media-info";

    const name = document.createElement("div");
    name.className = "media-name";
    name.textContent = item.filename || item.url;
    name.title = item.url;
    info.appendChild(name);

    const meta = document.createElement("div");
    meta.className = "media-meta";

    const fmtBadge = document.createElement("span");
    fmtBadge.className = "badge format";
    fmtBadge.textContent = item.format || "MEDIA";
    meta.appendChild(fmtBadge);

    const stateBadge = document.createElement("span");
    if (item.status === "drm") {
      stateBadge.className = "badge drm";
      stateBadge.textContent = item.drmSystem ? `DRM (${item.drmSystem})` : msg("badgeDrm");
      stateBadge.title = msg("drmHint");
    } else if (item.status === "supported") {
      stateBadge.className = "badge supported";
      stateBadge.textContent = msg("badgeDownloadable");
    } else {
      stateBadge.className = "badge detected";
      stateBadge.textContent = msg("badgeDetectedOnly");
    }
    meta.appendChild(stateBadge);

    const extras = [];
    if (item.quality) extras.push(item.quality);
    const dur = formatDuration(item.durationSec);
    if (dur) extras.push(dur);
    const sz = formatBytes(item.sizeBytes);
    if (sz) extras.push(sz);
    if (extras.length > 0) {
      const details = document.createElement("span");
      details.textContent = extras.join(" · ");
      meta.appendChild(details);
    }

    info.appendChild(meta);
    row.appendChild(info);

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = item.status === "supported" ? "btn btn-primary" : "btn btn-secondary";
    btn.textContent = item.status === "drm" ? "DRM" : msg("btnDownload");
    btn.disabled = item.status !== "supported" || !state.host?.appRunning;
    if (item.status === "drm") {
      btn.title = msg("drmHint");
    }
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      elFeedback.classList.add("hidden");
      try {
        const res = await sendBg({ type: "popup_download_media", url: item.url });
        if (res && res.ok && res.accepted) {
          btn.textContent = msg("btnSent");
        } else {
          btn.disabled = false;
          elFeedback.textContent = msg("sendFailed", [res?.message || "unknown"]);
          elFeedback.classList.remove("hidden");
        }
      } catch (err) {
        btn.disabled = false;
        elFeedback.textContent = msg("sendFailed", [err instanceof Error ? err.message : String(err)]);
        elFeedback.classList.remove("hidden");
      }
    });
    row.appendChild(btn);
    elMediaList.appendChild(row);
  }
}

async function refresh() {
  try {
    const state = await sendBg({ type: "popup_state" });
    if (state && state.ok) {
      renderStatus(state);
      renderMedia(state);
    }
  } catch (err) {
    renderStatus({
      host: { reachable: false, appRunning: false, lastError: err instanceof Error ? err.message : String(err) },
      tab: null,
    });
  }
}

elRefresh.addEventListener("click", () => {
  void refresh();
});

elSettings.addEventListener("click", async () => {
  try {
    await sendBg({ type: "popup_open_settings" });
  } catch {
    // 忽略
  }
});

initStaticText();
void refresh();
