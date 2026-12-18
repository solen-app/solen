import { canChooseVideo, formatBytes, formatDuration } from "../shared/media.js";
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
const elSiteOverlayRow = document.getElementById("site-overlay-row");
const elSiteOverlayTitle = document.getElementById("site-overlay-title");
const elSiteOverlayHost = document.getElementById("site-overlay-host");
const elSiteOverlayIncognito = document.getElementById("site-overlay-incognito");
const elChkSiteOverlay = document.getElementById("chk-site-overlay");
const elMediaHeading = document.getElementById("media-heading");
const elMediaSummary = document.getElementById("media-summary");
const elMediaBatchBar = document.getElementById("media-batch-bar");
const elChkSelectAll = document.getElementById("chk-select-all");
const elSelectAllText = document.getElementById("select-all-text");
const elSelectedCount = document.getElementById("selected-count");
const elBtnChooseVideo = document.getElementById("btn-choose-video");
const elBtnDownloadSelected = document.getElementById("btn-download-selected");
const elMediaList = document.getElementById("media-list");
const elMediaEmpty = document.getElementById("media-empty");
const elFeedback = document.getElementById("feedback");
const elShortcut = document.getElementById("shortcut-hint");

/** @type {Set<string>} 当前弹窗勾选的可下载媒体 URL 集合 */
const selectedKeys = new Set();
/** @type {Record<string, any> | null} */
let currentState = null;

function initStaticText() {
  elBtnChooseVideo.textContent = msg("btnChooseVideo");
  elRefresh.textContent = msg("btnRefresh");
  elSettings.textContent = msg("btnOpenApp");
  elMediaHeading.textContent = msg("sectionMedia");
  elMediaEmpty.textContent = msg("mediaEmpty");
  elIncognito.textContent = msg("incognitoNotice");
  elSiteOverlayTitle.textContent = msg("overlayToggleLabel");
  elSiteOverlayIncognito.textContent = msg("overlayToggleIncognitoHint");
  elSelectAllText.textContent = msg("selectAllDownloadable");
  const isMac = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || "");
  elShortcut.textContent = msg(isMac ? "shortcutHintMac" : "shortcutHintOther");
}

function showFeedback(text, isOk = false) {
  if (!text) {
    elFeedback.classList.add("hidden");
    elFeedback.textContent = "";
    elFeedback.classList.remove("ok");
    return;
  }
  elFeedback.textContent = text;
  elFeedback.classList.toggle("ok", Boolean(isOk));
  elFeedback.classList.remove("hidden");
}

function isItemSelectable(item) {
  return Boolean(item && item.status === "supported" && !item.drm && item.downloadable !== false);
}

function getDownloadableItems(state) {
  const items = Array.isArray(state?.media) ? state.media : [];
  return items.filter(isItemSelectable);
}

function syncBatchBar() {
  const downloadable = getDownloadableItems(currentState);
  const totalDownloadable = downloadable.length;
  elMediaBatchBar.classList.toggle("hidden", totalDownloadable === 0);
  if (totalDownloadable === 0) {
    return;
  }
  let count = 0;
  for (const item of downloadable) {
    if (selectedKeys.has(item.key)) {
      count += 1;
    }
  }
  elBtnChooseVideo.classList.toggle("hidden", !currentState.host?.chooseVideo ||
    currentState.drmDetected || !downloadable.some(canChooseVideo));
  elBtnChooseVideo.disabled = !count || !currentState.host?.appRunning ||
    downloadable.some((item) => selectedKeys.has(item.key) && !canChooseVideo(item));
  elChkSelectAll.checked = count > 0 && count === totalDownloadable;
  elChkSelectAll.indeterminate = count > 0 && count < totalDownloadable;
  elSelectedCount.textContent = msg("selectedCount", [String(count)]);
  const urlCount = new Set(downloadable.filter((item) => selectedKeys.has(item.key)).map((item) => item.url)).size;
  elBtnDownloadSelected.textContent = msg("btnDownloadSelected", [String(urlCount)]);
  elBtnDownloadSelected.disabled = count === 0 || !currentState?.host?.appRunning;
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
    elStatusDetail.textContent = [msg("statusDisconnectedDetail"), host.lastError].filter(Boolean).join(" ");
    elSettings.disabled = true;
  }
  const incognito = Boolean(state.tab?.incognito);
  elIncognito.classList.toggle("hidden", !incognito);

  const siteHost = state.tab?.host || "";
  if (siteHost) {
    elSiteOverlayRow.classList.remove("hidden");
    elSiteOverlayHost.textContent = siteHost;
    elChkSiteOverlay.checked = Boolean(state.overlayEnabled);
    elSiteOverlayIncognito.classList.toggle("hidden", !incognito);
  } else {
    elSiteOverlayRow.classList.add("hidden");
  }
}

function renderMedia(state) {
  const items = Array.isArray(state.media) ? state.media : [];
  const downloadable = items.filter(isItemSelectable);
  const validKeys = new Set(downloadable.map((i) => i.key));
  for (const existing of Array.from(selectedKeys)) {
    if (!validKeys.has(existing)) {
      selectedKeys.delete(existing);
    }
  }

  elMediaSummary.textContent = msg("mediaSummary", [String(items.length), String(downloadable.length)]);
  elMediaList.replaceChildren();
  elMediaEmpty.classList.toggle("hidden", items.length > 0);
  if (state.lastFeedback) {
    showFeedback(state.lastFeedback.text, state.lastFeedback.ok);
  } else {
    showFeedback("");
  }

  for (const item of items) {
    const selectable = isItemSelectable(item);
    const row = document.createElement("div");
    row.className = "media-item";
    if (!selectable) {
      row.classList.add("unselectable");
    } else if (selectedKeys.has(item.key)) {
      row.classList.add("selected");
    }

    const chk = document.createElement("input");
    chk.type = "checkbox";
    chk.className = "media-checkbox";
    chk.checked = selectable && selectedKeys.has(item.key);
    // DRM 与仅识别不可下载条目严禁勾选
    chk.disabled = !selectable;
    if (item.status === "drm" || item.drm) {
      chk.title = msg("drmHint");
    }
    chk.addEventListener("change", () => {
      if (!selectable) {
        chk.checked = false;
        return;
      }
      if (chk.checked) {
        selectedKeys.add(item.key);
        row.classList.add("selected");
      } else {
        selectedKeys.delete(item.key);
        row.classList.remove("selected");
      }
      syncBatchBar();
    });
    row.appendChild(chk);

    const info = document.createElement("div");
    info.className = "media-info";

    const name = document.createElement("div");
    name.className = "media-name";
    name.textContent = item.title || item.filename || item.url;
    name.title = item.url;
    info.appendChild(name);

    const meta = document.createElement("div");
    meta.className = "media-meta";

    const fmtBadge = document.createElement("span");
    fmtBadge.className = "badge format";
    fmtBadge.textContent = item.format || "MEDIA";
    meta.appendChild(fmtBadge);

    const stateBadge = document.createElement("span");
    if (item.status === "drm" || item.drm) {
      stateBadge.className = "badge drm";
      stateBadge.textContent = item.drmSystem ? `DRM (${item.drmSystem})` : msg("badgeDrm");
      stateBadge.title = msg("drmHint");
    } else if (selectable) {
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
    btn.className = selectable ? "btn btn-primary" : "btn btn-secondary";
    btn.textContent = item.status === "drm" || item.drm ? "DRM" : msg("btnDownload");
    btn.disabled = !selectable || !state.host?.appRunning;
    if (item.status === "drm" || item.drm) {
      btn.title = msg("drmHint");
    }
    btn.addEventListener("click", async () => {
      if (!selectable) return;
      btn.disabled = true;
      showFeedback("");
      try {
        const res = await sendBg({ type: "popup_download_media", key: item.key, tabId: state.tab.id, pageUrl: state.tab.url });
        if (res && res.ok && res.accepted) {
          btn.textContent = msg("btnSent");
        } else {
          btn.disabled = false;
          showFeedback(msg("sendFailed", [res?.message || "unknown"]));
        }
      } catch (err) {
        btn.disabled = false;
        showFeedback(msg("sendFailed", [err instanceof Error ? err.message : String(err)]));
      }
    });
    row.appendChild(btn);
    elMediaList.appendChild(row);
  }

  syncBatchBar();
}

async function refresh() {
  try {
    const state = await sendBg({ type: "popup_state" });
    if (state && state.ok) {
      currentState = state;
      renderStatus(state);
      renderMedia(state);
    }
  } catch (err) {
    currentState = {
      host: { reachable: false, appRunning: false, lastError: err instanceof Error ? err.message : String(err) },
      tab: null,
      media: [],
    };
    renderStatus(currentState);
    renderMedia(currentState);
  }
}

elChkSelectAll.addEventListener("change", () => {
  const downloadable = getDownloadableItems(currentState);
  selectedKeys.clear();
  if (elChkSelectAll.checked) {
    for (const item of downloadable) {
      selectedKeys.add(item.key);
    }
  }
  if (currentState) {
    renderMedia(currentState);
  }
});

elBtnChooseVideo.addEventListener("click", async () => {
  elBtnChooseVideo.disabled = true;
  try {
    const res = await sendBg({
      type: "popup_choose_video",
      keys: [...selectedKeys],
      tabId: currentState.tab.id,
      pageUrl: currentState.tab.url,
    });
    if (!res?.ok || !res.accepted) throw new Error(res?.message || msg("errRequestFailed"));
    selectedKeys.clear();
    renderMedia(currentState);
    showFeedback(msg("overlaySent"), true);
  } catch (err) {
    showFeedback(msg("sendFailed", [err instanceof Error ? err.message : String(err)]));
    syncBatchBar();
  }
});

elBtnDownloadSelected.addEventListener("click", async () => {
  const downloadable = getDownloadableItems(currentState);
  // 普通下载按地址去重，保留用户实际选中的框架。选片则保留每个框架。
  const chosen = [...new Map(downloadable.filter((item) => selectedKeys.has(item.key))
    .map((item) => [item.url, item.key])).values()];
  if (chosen.length === 0) {
    return;
  }
  elBtnDownloadSelected.disabled = true;
  showFeedback("");
  try {
    const res = await sendBg({ type: "popup_download_media_batch", keys: chosen, tabId: currentState.tab.id, pageUrl: currentState.tab.url });
    if (res && res.ok && res.accepted) {
      showFeedback(
        res.kind === "batch" || chosen.length >= 2 ? msg("btnBatchSent") : msg("btnSent"),
        true,
      );
      selectedKeys.clear();
      if (currentState) {
        renderMedia(currentState);
      }
    } else {
      showFeedback(msg("sendFailed", [res?.message || "unknown"]));
      syncBatchBar();
    }
  } catch (err) {
    showFeedback(msg("sendFailed", [err instanceof Error ? err.message : String(err)]));
    syncBatchBar();
  }
});

elChkSiteOverlay.addEventListener("change", async () => {
  const enabled = elChkSiteOverlay.checked;
  elChkSiteOverlay.disabled = true;
  try {
    const res = await sendBg({
      type: "overlay_set_site_enabled",
      enabled,
      tabId: currentState?.tab?.id ?? -1,
      incognito: Boolean(currentState?.tab?.incognito),
      pageUrl: currentState?.tab?.url || "",
    });
    if (res && res.ok) {
      if (currentState) {
        currentState.overlayEnabled = Boolean(res.enabled);
      }
      elChkSiteOverlay.checked = Boolean(res.enabled);
    } else {
      elChkSiteOverlay.checked = !enabled;
    }
  } catch {
    elChkSiteOverlay.checked = !enabled;
  } finally {
    elChkSiteOverlay.disabled = false;
  }
});

elRefresh.addEventListener("click", () => {
  void refresh();
});

elSettings.addEventListener("click", async () => {
  try {
    const reply = await sendBg({ type: "popup_open_settings" });
    if (!reply?.ok) showFeedback(msg("sendFailed", [reply?.message || msg("statusDisconnectedDetail")]));
  } catch (err) {
    showFeedback(msg("sendFailed", [err instanceof Error ? err.message : String(err)]));
  }
});

initStaticText();
void refresh();
