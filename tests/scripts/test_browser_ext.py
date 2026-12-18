"""验证 Solen 浏览器扩展的清单一致性、三语对齐、双端打包与 JS 接管/媒体/DRM 纯函数逻辑。"""

from __future__ import annotations

import json
import shutil
import subprocess
import zipfile
from typing import TYPE_CHECKING

import browser_ext

if TYPE_CHECKING:
    from pathlib import Path


def test_verify_extension_matches_rust_and_locales() -> None:
    info = browser_ext.verify_extension()
    assert info["version"] == "0.7.5"
    assert info["chromium_id"] == "pmollacndcnpihhfnhlmakahlehhinhg"
    assert info["firefox_id"] == "browser-extension@solenapp.org"
    assert info["native_host"] == "org.solenapp.solen"


def test_build_extension_produces_chromium_and_firefox_zips(tmp_path: Path) -> None:
    artifacts = browser_ext.build_extension(tmp_path)
    assert set(artifacts.keys()) == {"chromium", "firefox"}

    for target, zip_path in artifacts.items():
        assert zip_path.is_file()
        with zipfile.ZipFile(zip_path) as zf:
            names = set(zf.namelist())
            assert "manifest.json" in names
            assert "manifest.chromium.json" not in names
            assert "manifest.firefox.json" not in names
            assert "background.js" in names
            assert "content.js" in names
            assert "shared/batch.js" in names
            assert "shared/overlay.js" in names
            assert "popup/popup.html" in names
            assert "_locales/zh_CN/messages.json" in names
            assert "_locales/zh_TW/messages.json" in names
            assert "_locales/en/messages.json" in names
            manifest = json.loads(zf.read("manifest.json").decode("utf-8"))
            assert manifest["manifest_version"] == browser_ext.MANIFEST_V3
            if target == "chromium":
                assert "key" in manifest
                assert manifest["background"]["service_worker"] == "background.js"
            else:
                assert manifest["browser_specific_settings"]["gecko"]["id"] == "browser-extension@solenapp.org"
                assert manifest["background"]["scripts"] == ["background.js"]


def test_js_rules_and_media_drm_logic() -> None:
    node = shutil.which("node")
    if not node:
        return
    ext_src = browser_ext.EXT_SRC
    rules_url = (ext_src / "shared" / "rules.js").as_uri()
    media_url = (ext_src / "shared" / "media.js").as_uri()
    batch_url = (ext_src / "shared" / "batch.js").as_uri()
    overlay_url = (ext_src / "shared" / "overlay.js").as_uri()
    script = f"""
import assert from "node:assert/strict";
import {{
  shouldAutoTakeover,
  isSiteExcluded,
  extractExtension,
  isPrivateCookieStore,
  DownloadRequests,
}} from "{rules_url}";
import {{
  classifyMediaResource,
  inspectHlsManifest,
  inspectDashManifest,
  resolveSupportStatus,
  formatBytes,
  formatDuration,
}} from "{media_url}";
import {{
  MAX_BATCH_FRAME_BYTES,
  extractRegistrableSite,
  isHttpsDowngrade,
  isSameSiteForCookies,
  shouldAttachReferer,
  normalizeLinkUrl,
  collectDownloadableLinks,
  buildTargetHeaders,
  packBatchItemsWithHeaderTable,
  utf8JsonByteLength,
  filterSelectableMediaItems,
}} from "{batch_url}";
import {{
  shouldAttachVideoOverlay,
  computeVideoOverlayPosition,
  isOverlayDisabledForHost,
  applyOverlaySiteToggle,
  selectOverlayMediaForVideo,
}} from "{overlay_url}";

// 1. 自动接管规则：幂等 GET 接管、POST 放行、Option/Alt 放行、最小大小、扩展名、排除站点、未运行不接管
const baseRules = {{
  autoTakeover: true,
  minSizeBytes: 2_000_000,
  extensions: ["zip", "mp4", "iso"],
  excludedSites: ["docs.google.com"],
}};

assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/release.zip",
    referrer: "https://example.test/download",
    filename: "release.zip",
    fileSize: 5_000_000,
    method: "GET",
    appRunning: true,
    rules: baseRules,
  }}).takeover,
  true,
);

const download = {{
  url: "https://cdn.example.test/files/release.zip",
  fileSize: 5_000_000,
  method: "GET",
  appRunning: true,
}};
for (const rules of [null, {{ ...baseRules, minSizeBytes: -1 }}, {{ ...baseRules, extensions: null }}]) {{
  assert.equal(shouldAutoTakeover({{ ...download, rules }}).reason, "invalid-rules");
}}

// POST 下载必须放行给浏览器
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/export/report.zip",
    fileSize: 5_000_000,
    method: "POST",
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "non-get",
);

// 方法未知时（例如 SW 冷启动丢失记录）绝不静默默认 GET，必须放行给浏览器
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/export/report.zip",
    fileSize: 5_000_000,
    method: "",
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "unknown-method",
);
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/export/report.zip",
    fileSize: 5_000_000,
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "unknown-method",
);

// 两个标签请求同一地址，POST 的响应比 GET 晚到。DownloadItem 未携带请求方法。
const reqs = new DownloadRequests();
const report = "https://example.test/report.zip";
const post = {{ requestId: "1", method: "POST", url: report, tabId: 4, type: "main_frame" }};
const get = {{ requestId: "2", method: "GET", url: report, tabId: 5, type: "main_frame" }};
const item = {{ id: 11, url: report, finalUrl: report }};
reqs.observe(post);
reqs.observe(get);
reqs.observe({{ ...get, statusCode: 200 }});
assert.equal(reqs.match(item), null);
reqs.observe({{ ...post, statusCode: 200 }});
assert.equal(reqs.match(item), null);

// 另一标签页的 fetch 不能成为浏览器下载的 GET 凭据。
const fetched = new DownloadRequests();
const xhr = {{ ...get, type: "xmlhttprequest" }};
fetched.observe(xhr);
fetched.observe({{ ...xhr, statusCode: 200 }});
assert.equal(fetched.match(item), null);

// 同一请求 ID 的 POST → 303 → GET 不允许重放。只有 GET 的链路保留原始标签。
for (const first of [post, get]) {{
  const redirects = new DownloadRequests();
  const next = {{ ...first, method: "GET", url: "https://cdn.example.test/result.zip" }};
  redirects.observe(first);
  redirects.observe({{ ...first, statusCode: 303 }});
  redirects.observe(next);
  redirects.observe({{ ...next, statusCode: 200 }});
  const matched = redirects.match({{ ...item, finalUrl: next.url }});
  assert.equal(redirects.match({{ ...item, id: 12, finalUrl: next.url }}), null);
  if (first === post) assert.equal(matched, null);
  else assert.equal(matched.tabId, get.tabId);
}}

// 响应和跳转晚于放行窗口。反过来，跳转时才按下 Option 也不应影响已发起的下载。
for (const bypass of [true, false]) {{
  const slow = new DownloadRequests();
  const next = {{ ...get, url: "https://cdn.example.test/slow.zip" }};
  slow.observe({{ ...get, cookieStoreId: "firefox-container-1" }}, 0, () => ({{ altBypass: bypass }}));
  slow.observe({{ ...get, statusCode: 302 }}, 3000);
  const via = {{ ...get, url: "https://docs.google.com/redirect" }};
  slow.observe(via, 3001);
  slow.observe({{ ...via, statusCode: 302 }}, 3002);
  slow.observe(next, 3003, () => ({{ altBypass: !bypass }}));
  slow.observe({{ ...next, statusCode: 200 }}, 6000);
  const matched = slow.match({{ ...item, finalUrl: next.url }}, 6001);
  assert.equal(matched.origin.altBypass, bypass);
  assert.equal(matched.cookieStoreId, "firefox-container-1");
  assert.equal(shouldAutoTakeover({{ ...download, rules: baseRules, hosts: matched.hosts }}).reason, "site-excluded");
}}

// 私密 Cookie Store 判定：严禁把普通 Store 或 Firefox Multi-Account Containers 当作私密 Store
assert.equal(isPrivateCookieStore("firefox-private"), true);
assert.equal(isPrivateCookieStore("1"), true);
assert.equal(isPrivateCookieStore("0"), false);
assert.equal(isPrivateCookieStore("firefox-default"), false);
assert.equal(isPrivateCookieStore("firefox-container-1"), false);
assert.equal(isPrivateCookieStore(""), false);

// 主程序未运行时严禁接管
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/release.zip",
    fileSize: 5_000_000,
    method: "GET",
    appRunning: false,
    rules: baseRules,
  }}).reason,
  "app-not-running",
);

// 按住 Option/Alt 临时放行
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/release.zip",
    fileSize: 5_000_000,
    method: "GET",
    altBypass: true,
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "modifier-bypass",
);

// 低于最小大小放行
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/small.zip",
    fileSize: 500_000,
    method: "GET",
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "below-min-size",
);

// 排除站点（含子域名）放行
assert.equal(isSiteExcluded("sub.docs.google.com", ["docs.google.com"]), true);
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/doc.zip",
    referrer: "https://docs.google.com/document/1",
    fileSize: 5_000_000,
    method: "GET",
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "site-excluded",
);

// 扩展名过滤
assert.equal(extractExtension("", "https://cdn.example.test/a/b.ISO?token=1"), "iso");
assert.equal(
  shouldAutoTakeover({{
    url: "https://cdn.example.test/files/readme.txt",
    fileSize: 5_000_000,
    method: "GET",
    appRunning: true,
    rules: baseRules,
  }}).reason,
  "extension-filtered",
);

// 2. 媒体识别：区分「识别到媒体」与「能够下载」，以及 DRM 禁止下载
const hls = classifyMediaResource("https://cdn.example.test/video/master.m3u8");
assert.deepEqual(hls, {{ format: "HLS", downloadable: true }});
assert.equal(resolveSupportStatus(hls), "supported");

const dash = classifyMediaResource("https://cdn.example.test/video/stream.mpd");
assert.deepEqual(dash, {{ format: "DASH", downloadable: true }});
assert.equal(resolveSupportStatus(dash), "supported");

const flv = classifyMediaResource("https://live.example.test/room/stream.flv", "video/x-flv");
assert.deepEqual(flv, {{ format: "FLV", downloadable: false }});
assert.equal(resolveSupportStatus(flv), "detected-only");

// 忽略零散分片
assert.equal(classifyMediaResource("https://cdn.example.test/seg001.m4s"), null);
assert.equal(classifyMediaResource("https://cdn.example.test/seg001.ts"), null);

// HLS DRM 检测（SAMPLE-AES）与画质/时长解析
const hlsDrm = inspectHlsManifest(`
#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://fairplay"
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080
v1080.m3u8
`);
assert.equal(hlsDrm.drm, true);
assert.equal(hlsDrm.quality, "1080p");
assert.equal(resolveSupportStatus({{ downloadable: true, drm: hlsDrm.drm }}), "drm");

// DASH MPD ContentProtection DRM 检测与时长解析
const mpdDrm = inspectDashManifest(`
<MPD mediaPresentationDuration="PT1H2M3S">
  <Period>
    <AdaptationSet>
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <Representation width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>
`);
assert.equal(mpdDrm.drm, true);
assert.equal(mpdDrm.drmSystem, "Widevine");
assert.equal(mpdDrm.quality, "720p");
assert.equal(mpdDrm.durationSec, 3723);

assert.equal(formatBytes(2_500_000), "2.5 MB");
assert.equal(formatDuration(3723), "1:02:03");
assert.equal(hlsDrm.width, 1920);
assert.equal(hlsDrm.height, 1080);
assert.equal(mpdDrm.width, 1280);
assert.equal(mpdDrm.height, 720);

// 3. 批量采链过滤、去重与跨站外链 Cookie 严格隔离
assert.equal(extractRegistrableSite("dl.sub.example.co.uk"), "example.co.uk");
assert.equal(extractRegistrableSite("127.0.0.1"), "127.0.0.1");

// 同站点允许 Cookie，跨站第三方域名与 HTTPS->HTTP 降级一律严禁携带 Cookie
assert.equal(isSameSiteForCookies("https://app.example.com/list", "https://cdn.example.com/file.zip"), true);
assert.equal(isSameSiteForCookies("https://app.example.com/list", "https://files.thirdparty.org/file.zip"), false);
assert.equal(isSameSiteForCookies("https://a.co.uk/list", "https://b.co.uk/file.zip"), false);
assert.equal(isSameSiteForCookies("https://alice.github.io/list", "https://bob.github.io/file.zip"), false);
assert.equal(isSameSiteForCookies("https://app.pages.dev/list", "https://other.pages.dev/file.zip"), false);
assert.equal(isSameSiteForCookies("https://app.example.com/list", "http://cdn.example.com/file.zip"), false);
assert.equal(isHttpsDowngrade("https://app.example.com/watch", "http://app.example.com/v.mp4"), true);
assert.equal(shouldAttachReferer("https://app.example.com/list", "http://other.example.net/file.zip"), false);
assert.equal(shouldAttachReferer("https://app.example.com/list", "https://other.example.net/file.zip"), true);

// 即使 strictSameSiteCookies 为 false，HTTPS -> HTTP 降级也严禁发送 Cookie
const downgradeMediaHeaders = buildTargetHeaders({{
  targetUrl: "http://media.example.com/v.mp4",
  pageUrl: "https://media.example.com/watch",
  userAgent: "TestUA/1.0",
  cookieHeader: "sid=secret",
  strictSameSiteCookies: false,
}});
assert.equal(downgradeMediaHeaders.some(([k]) => k.toLowerCase() === "cookie"), false);

// headerTable 压缩：2000 条共享 2KB Cookie 的同站链接帧体积必须远小于 960 KiB 上限
const bigCookie = "sid=" + "x".repeat(2048);
const bigBatch = Array.from({{ length: 2000 }}, (_, i) => ({{
  url: `https://cdn.example.com/files/part-${{i}}.zip`,
  filename: `part-${{i}}.zip`,
  headers: [["Referer", "https://www.example.com/list"], ["Cookie", bigCookie]],
}}));
const packed = packBatchItemsWithHeaderTable(bigBatch);
assert.equal(packed.headerTable.length, 1);
assert.equal(packed.items[0].headerGroup, 0);
assert.equal(packed.items[0].headers, undefined);
assert.ok(utf8JsonByteLength(packed) < MAX_BATCH_FRAME_BYTES);

const sameSiteHeaders = buildTargetHeaders({{
  targetUrl: "https://cdn.example.com/a.zip",
  pageUrl: "https://www.example.com/downloads",
  userAgent: "TestUA/1.0",
  cookieHeader: "sid=main-site-secret",
  strictSameSiteCookies: true,
}});
assert.equal(sameSiteHeaders.some(([k, v]) => k === "Cookie" && v === "sid=main-site-secret"), true);

const crossSiteHeaders = buildTargetHeaders({{
  targetUrl: "https://cdn.thirdparty.org/a.zip",
  pageUrl: "https://www.example.com/downloads",
  userAgent: "TestUA/1.0",
  cookieHeader: "sid=main-site-secret",
  strictSameSiteCookies: true,
}});
assert.equal(crossSiteHeaders.some(([k]) => k.toLowerCase() === "cookie"), false);
assert.equal(crossSiteHeaders.some(([k]) => k === "Referer"), true);

// magnet: 链接剥离全部 HTTP 头
const magnetHeaders = buildTargetHeaders({{
  targetUrl: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
  pageUrl: "https://www.example.com/downloads",
  userAgent: "TestUA/1.0",
  cookieHeader: "sid=main-site-secret",
  strictSameSiteCookies: true,
}});
assert.deepEqual(magnetHeaders, []);

// 链接提取：过滤 javascript:/mailto:/tel:/blob:/data:/页内 # 锚点，保序去重并补全文件名提示
assert.equal(normalizeLinkUrl("javascript:void(0)", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("mailto:test@example.com", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("tel:+123456", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("blob:https://example.com/abc", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("data:text/plain;base64,QQ==", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("#section-1", "https://example.com/page"), null);
assert.equal(normalizeLinkUrl("/page#section-2", "https://example.com/page"), null);

const validMagnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample";
const collectedLinks = collectDownloadableLinks(
  [
    {{ href: "javascript:alert(1)", text: "bad" }},
    {{ href: "/files/part1.zip#top", text: "Part One" }},
    {{ href: "https://example.com/files/part1.zip#bottom", text: "dup", download: "part1-custom.zip" }},
    {{ href: "mailto:a@b.c", text: "mail" }},
    {{ href: "https://mirror.other.org/files/part2.tar.gz", text: "Part Two" }},
    {{ href: validMagnet, text: "Magnet Link" }},
    {{ href: "/downloads#anchor", text: "same page" }},
  ],
  "https://example.com/downloads",
);
assert.equal(collectedLinks.length, 3);
assert.equal(collectedLinks[0].url, "https://example.com/files/part1.zip");
assert.equal(collectedLinks[0].filename, "Part One");
assert.equal(collectedLinks[1].url, "https://mirror.other.org/files/part2.tar.gz");
assert.equal(collectedLinks[2].url, validMagnet);

// 4. 弹窗媒体多选过滤：DRM 与仅识别条目严禁选中与提交
const mixedMedia = [
  {{ url: "https://cdn.example.test/v1.m3u8", status: "supported", downloadable: true, drm: false }},
  {{ url: "https://cdn.example.test/drm.mpd", status: "drm", downloadable: true, drm: true }},
  {{ url: "https://cdn.example.test/live.flv", status: "detected-only", downloadable: false, drm: false }},
  {{ url: "https://cdn.example.test/v2.mp4", status: "supported", downloadable: true, drm: false }},
];
const filtered = filterSelectableMediaItems(mixedMedia, mixedMedia.map((m) => m.url));
assert.deepEqual(filtered.map((m) => m.url), [
  "https://cdn.example.test/v1.m3u8",
  "https://cdn.example.test/v2.mp4",
]);

// 5. Shadow DOM 视频悬浮条过滤与无痕站点开关零持久化
assert.equal(
  shouldAttachVideoOverlay({{ width: 640, height: 360, visible: true, opacity: 1, inFullscreen: false }}),
  true,
);
assert.equal(
  shouldAttachVideoOverlay({{ width: 64, height: 64, visible: true, opacity: 1, inFullscreen: false }}),
  false,
);
assert.equal(
  shouldAttachVideoOverlay({{ width: 640, height: 360, visible: false, opacity: 1, inFullscreen: false }}),
  false,
);
assert.equal(
  shouldAttachVideoOverlay({{ width: 640, height: 360, visible: true, opacity: 0, inFullscreen: false }}),
  false,
);
assert.equal(
  shouldAttachVideoOverlay({{ width: 640, height: 360, visible: true, opacity: 1, inFullscreen: true }}),
  false,
);
// 视频滚出顶部只剩底部控制栏露出或刚进入底部时，严禁遮挡原生控制栏或漂移出视频外
assert.equal(
  computeVideoOverlayPosition(
    {{ top: -345, bottom: 55, left: 100, right: 740, width: 640, height: 400 }},
    {{ width: 1280, height: 800 }},
  ),
  null,
);
assert.equal(
  computeVideoOverlayPosition(
    {{ top: 780, bottom: 1180, left: 100, right: 740, width: 640, height: 400 }},
    {{ width: 1280, height: 800 }},
  ),
  null,
);
const validPos = computeVideoOverlayPosition(
  {{ top: 80, bottom: 480, left: 100, right: 740, width: 640, height: 400 }},
  {{ width: 1280, height: 800 }},
);
assert.deepEqual(validPos, {{ top: 90, right: 550 }});

// 无痕窗口关闭站点：绝不修改 persistedDisabledHosts 且 shouldPersist 必须为 false
const incognitoOff = applyOverlaySiteToggle({{
  host: "Secret.Private.Test",
  enabled: false,
  incognito: true,
  persistedDisabledHosts: ["normal.example.com"],
  sessionOverrides: {{}},
}});
assert.equal(incognitoOff.shouldPersist, false);
assert.deepEqual(incognitoOff.persistedDisabledHosts, ["normal.example.com"]);
assert.equal(
  isOverlayDisabledForHost(
    "secret.private.test",
    incognitoOff.persistedDisabledHosts,
    incognitoOff.sessionOverrides,
  ),
  true,
);
// 普通窗口下不应受无痕 sessionOverrides 影响
assert.equal(
  isOverlayDisabledForHost("secret.private.test", incognitoOff.persistedDisabledHosts, {{}}),
  false,
);

// 普通窗口关闭与重新开启站点：正常写入持久化列表
const normalOff = applyOverlaySiteToggle({{
  host: "video.example.com",
  enabled: false,
  incognito: false,
  persistedDisabledHosts: [],
  sessionOverrides: {{}},
}});
assert.equal(normalOff.shouldPersist, true);
assert.deepEqual(normalOff.persistedDisabledHosts, ["video.example.com"]);
assert.equal(
  isOverlayDisabledForHost(
    "video.example.com",
    normalOff.persistedDisabledHosts,
    normalOff.sessionOverrides,
  ),
  true,
);

const normalOn = applyOverlaySiteToggle({{
  host: "video.example.com",
  enabled: true,
  incognito: false,
  persistedDisabledHosts: normalOff.persistedDisabledHosts,
  sessionOverrides: {{}},
}});
assert.equal(normalOn.shouldPersist, true);
assert.deepEqual(normalOn.persistedDisabledHosts, []);

// 视频候选匹配：DRM 视频返回 drm: true 且 bestItem 为 null；普通多流按匹配源与画质择优
const drmMatch = selectOverlayMediaForVideo(
  ["https://cdn.example.test/v1.mp4"],
  mixedMedia,
  {{ videoDrm: true, drmSystem: "Widevine" }},
);
assert.equal(drmMatch.drm, true);
assert.equal(drmMatch.bestItem, null);
assert.equal(drmMatch.downloadable.length, 0);

const normalMatch = selectOverlayMediaForVideo(
  ["https://cdn.example.test/v2.mp4"],
  [
    {{ url: "https://cdn.example.test/v1.m3u8", status: "supported", downloadable: true, drm: false, height: 1080 }},
    {{ url: "https://cdn.example.test/v2.mp4", status: "supported", downloadable: true, drm: false, height: 720 }},
  ],
);
assert.equal(normalMatch.drm, false);
assert.equal(normalMatch.bestItem.url, "https://cdn.example.test/v2.mp4");
"""
    result = subprocess.run(
        [node, "--input-type=module", "-e", script],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, f"Node 扩展逻辑测试失败：{result.stderr}"
