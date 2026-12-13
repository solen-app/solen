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
    assert info["version"] == "0.7.0"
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
    script = f"""
import assert from "node:assert/strict";
import {{
  shouldAutoTakeover,
  isSiteExcluded,
  extractExtension,
  isPrivateCookieStore,
  resolveEffectiveDownloadMethod,
}} from "{rules_url}";
import {{
  classifyMediaResource,
  inspectHlsManifest,
  inspectDashManifest,
  resolveSupportStatus,
  formatBytes,
  formatDuration,
}} from "{media_url}";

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

// POST -> 303 -> GET 重定向链只要初始 URL 或任一环节是非 GET，必须整体判为非 GET 放行
assert.equal(
  resolveEffectiveDownloadMethod({{
    itemMethod: "",
    initialUrlMethod: "POST",
    finalUrlMethod: "GET",
  }}),
  "POST",
);
assert.equal(
  resolveEffectiveDownloadMethod({{
    itemMethod: "",
    initialUrlMethod: "",
    finalUrlMethod: "",
  }}),
  "",
);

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
"""
    result = subprocess.run(
        [node, "--input-type=module", "-e", script],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, f"Node 扩展逻辑测试失败：{result.stderr}"
