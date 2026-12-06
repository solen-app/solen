"""yt-dlp 插件与 hs_dlx_plugin 辅助模块测试：对本地 HTTP 服务运行真实 yt-dlp，不访问外网。"""

from __future__ import annotations

import http.server
import importlib
import io
import json
import socket
import ssl
import struct
import sys
import threading
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, Protocol

import pytest

import main as ytdlp_plugin

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    import hs_dlx_plugin

ROOT = Path(__file__).resolve().parent.parent.parent
QJS_DIST = ROOT / "third_party/runtime/dist" / ("qjs.exe" if sys.platform == "win32" else "qjs")
YOUTUBE = "https://www.youtube.com/watch?v=V8dKO3snMG8"
EXPIRES = 4102444800
SAMPLE_REQ_ID = 7


class Warns(Protocol):
    """yt-dlp 警告日志接口。"""

    def warning(self, message: str, *, only_once: bool = False) -> None:
        """记录警告。"""
        ...


@pytest.fixture
def site(tmp_path: Path) -> Iterator[str]:
    """本地测试网页：`/video.html` 内嵌 `/clip.mp4`，`/empty.html` 无媒体。"""
    (tmp_path / "video.html").write_text(
        '<html><head><title>本地视频</title></head><body><video src="/clip.mp4"></video></body></html>',
        encoding="utf-8",
    )
    (tmp_path / "empty.html").write_text("<html><body>没有视频</body></html>", encoding="utf-8")
    (tmp_path / "clip.mp4").write_bytes(b"\x00\x00\x00\x18ftypisom" + bytes(64))
    handler = partial(http.server.SimpleHTTPRequestHandler, directory=str(tmp_path))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


def fake_qjs(tmp_path: Path) -> str:
    """返回可用的 QuickJS-NG 路径；当前平台未备好二进制时在临时目录生成自检桩脚本。"""
    if QJS_DIST.is_file():
        return str(QJS_DIST)
    stub = tmp_path / "qjs"
    stub.write_text(
        '#!/bin/sh\n[ "$1" = --help ] && echo "QuickJS-ng version 0.18.0" || echo 42\n',
        encoding="utf-8",
    )
    stub.chmod(0o755)
    return str(stub)


def run_session(
    requests: list[Mapping[str, object]],
    tmp_path: Path,
    *,
    settings: Mapping[str, object] | None = None,
    data_dir: Path | None = None,
) -> list[dict[str, object]]:
    """发送 `hello` 与 `requests`，返回除 `hello` 响应外的全部输出行（含 `stage` 与 `progress`）。"""
    actual_data = data_dir or (tmp_path / "data")
    actual_data.mkdir(parents=True, exist_ok=True)
    cache_dir = tmp_path / "cache"
    cache_dir.mkdir(parents=True, exist_ok=True)
    hello: dict[str, object] = {
        "id": 0,
        "op": "hello",
        "protocol": 1,
        "runtimes": {"python": sys.executable, "quickjs": fake_qjs(tmp_path)},
        "data_dir": str(actual_data),
        "cache_dir": str(cache_dir),
        "settings": dict(settings or {}),
    }
    all_lines = "".join(json.dumps(item) + "\n" for item in [hello, *requests])
    replies = io.StringIO()
    ytdlp_plugin.plugin.serve_streams(io.StringIO(all_lines), replies, exit_on_abort=False)
    parsed = [json.loads(line) for line in replies.getvalue().splitlines()]
    assert parsed[0]["id"] == 0
    assert "ok" in parsed[0], parsed[0]
    return parsed[1:]


def run_replies(
    requests: list[Mapping[str, object]],
    tmp_path: Path,
    *,
    settings: Mapping[str, object] | None = None,
) -> list[dict[str, object]]:
    """同 `run_session`，过滤掉中间 `stage` / `progress` 通知，只留最终响应。"""
    return [
        line
        for line in run_session(requests, tmp_path, settings=settings)
        if "stage" not in line and "progress" not in line
    ]


def test_hello_verifies_environment_and_isolates_yt_dlp_plugins(tmp_path: Path) -> None:
    data_dir = tmp_path / "plugin_data"
    custom_plugins = data_dir / "plugins"
    custom_plugins.mkdir(parents=True)
    replies = io.StringIO()
    hello = {
        "id": 0,
        "op": "hello",
        "protocol": 1,
        "runtimes": {"python": sys.executable, "quickjs": fake_qjs(tmp_path)},
        "data_dir": str(data_dir),
        "cache_dir": str(tmp_path / "cache"),
        "settings": {},
    }
    ytdlp_plugin.plugin.serve_streams(io.StringIO(json.dumps(hello) + "\n"), replies, exit_on_abort=False)
    [ack_env] = [json.loads(line) for line in replies.getvalue().splitlines()]
    ack = ytdlp_plugin.mapping(ack_env["ok"]) or {}
    assert ack["id"] == "yt-dlp"
    assert ack["version"] == "1.0.0"
    assert set(ytdlp_plugin.items(ack["ops"])) == {"resolve", "download", "claim", "options"}
    assert isinstance(ack.get("package_version"), str)

    yt_globals = importlib.import_module("yt_dlp.globals")
    assert yt_globals.plugin_dirs.value == [str(custom_plugins)]


def test_a_page_with_a_video_resolves_to_protocol_v1_media(site: str, tmp_path: Path) -> None:
    cookies = [
        {
            "domain": "127.0.0.1",
            "include_subdomains": False,
            "path": "/",
            "secure": False,
            "expires": None,
            "name": "session",
            "value": "abc",
        }
    ]
    req = {
        "id": SAMPLE_REQ_ID,
        "op": "resolve",
        "url": f"{site}/video.html",
        "proxy": "",
        "cookies": cookies,
        "site": "127.0.0.1",
        "expected_id": "video",
    }
    [reply] = run_replies([req], tmp_path)
    assert reply["id"] == SAMPLE_REQ_ID
    ok = ytdlp_plugin.mapping(reply["ok"]) or {}
    media = ytdlp_plugin.mapping(ok["media"]) or {}
    [fmt] = [ytdlp_plugin.mapping(item) or {} for item in ytdlp_plugin.items(media["formats"])]
    assert fmt["url"] == f"{site}/clip.mp4"
    assert fmt["protocol"] == "http"
    assert fmt["download"] == "auto"
    assert fmt["cookie"] == "session=abc"


def test_a_page_without_a_video_is_unsupported_and_worker_stays_alive(site: str, tmp_path: Path) -> None:
    replies = run_replies(
        [
            {"id": 1, "op": "resolve", "url": f"{site}/empty.html", "proxy": "", "cookies": [], "expected_id": "x"},
            {"id": 2, "op": "resolve", "url": f"{site}/video.html", "proxy": "", "cookies": [], "expected_id": "x"},
        ],
        tmp_path,
    )
    assert [r["id"] for r in replies] == [1, 2]
    assert (ytdlp_plugin.mapping(replies[0]["error"]) or {})["kind"] == "unsupported"
    assert "ok" in replies[1]


@pytest.mark.parametrize(
    "url",
    [
        "http://127.0.0.1:9/page.html",
        "http://jable.tv/videos/x/",
    ],
)
def test_unclaimed_url_without_expected_id_is_rejected_without_network(url: str, tmp_path: Path) -> None:
    [reply] = run_replies([{"id": 1, "op": "resolve", "url": url, "proxy": "", "cookies": []}], tmp_path)
    assert (ytdlp_plugin.mapping(reply["error"]) or {})["kind"] == "unsupported"


def test_claim_and_drm_sites_work_without_network(tmp_path: Path) -> None:
    assert ytdlp_plugin.claim_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ") == "claim"
    assert ytdlp_plugin.claim_url("https://example.com/page.html") == "none"
    assert ytdlp_plugin.claim_url("https://jable.tv/videos/x/") == "none"
    assert ytdlp_plugin.claim_url("https://open.spotify.com/track/x") == "drm"

    replies = run_replies(
        [
            {"id": 1, "op": "claim", "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ"},
            {"id": 2, "op": "claim", "url": "https://open.spotify.com/track/x"},
            {"id": 3, "op": "claim", "url": "https://example.com/page.html"},
            {"id": 4, "op": "resolve", "url": "http://open.spotify.com/track/x", "proxy": "", "cookies": []},
        ],
        tmp_path,
    )
    assert replies[:3] == [
        {"id": 1, "ok": {"claim": "claim"}},
        {"id": 2, "ok": {"claim": "drm"}},
        {"id": 3, "ok": {"claim": "none"}},
    ]
    assert (ytdlp_plugin.mapping(replies[3]["error"]) or {})["kind"] == "drm"


def test_unexpected_exception_becomes_other_and_worker_continues(site: str, tmp_path: Path) -> None:
    calls = 0
    real = ytdlp_plugin.on_resolve

    def flaky(ctx: hs_dlx_plugin.Context, req: Mapping[str, object]) -> Mapping[str, object]:
        nonlocal calls
        calls += 1
        if calls == 1:
            msg = "模拟站点结构变更"
            raise TypeError(msg)
        return real(ctx, req)

    ytdlp_plugin.plugin.register("resolve", flaky)
    try:
        replies = run_replies(
            [
                {"id": 1, "op": "resolve", "url": f"{site}/video.html", "proxy": "", "cookies": [], "expected_id": "x"},
                {"id": 2, "op": "resolve", "url": f"{site}/video.html", "proxy": "", "cookies": [], "expected_id": "x"},
            ],
            tmp_path,
        )
    finally:
        ytdlp_plugin.plugin.register("resolve", real)
    err = ytdlp_plugin.mapping(replies[0]["error"]) or {}
    assert err["kind"] == "other"
    assert "TypeError" in str(err["message"])
    assert "ok" in replies[1]


def test_stage_and_browser_cookie_errors(site: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("APPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path))

    page: dict[str, object] = {
        "id": 1,
        "op": "resolve",
        "url": f"{site}/video.html",
        "proxy": "",
        "cookies": [],
        "expected_id": "v",
    }
    stuck: dict[str, object] = {"id": 2, "op": "resolve", "url": YOUTUBE, "proxy": "", "cookies": []}
    lines = run_session([page, stuck], tmp_path, settings={"browser": "firefox"})
    assert [(line["id"], line.get("stage"), sorted(line)) for line in lines] == [
        (1, "resolving", ["id", "stage"]),
        (1, None, ["id", "ok"]),
        (2, "cookies", ["id", "stage"]),
        (2, None, ["error", "id"]),
    ]
    err = ytdlp_plugin.mapping(lines[3]["error"]) or {}
    assert (err["kind"], err["reason"]) == ("cookies", "missing")

    # 钥匙串未授权：返回对应平台的密钥错误细类，且解析出指定的用户资料路径
    cookies_mod = importlib.import_module("yt_dlp.cookies")
    profiles: list[str | None] = []

    def keyless(_browser: str, profile: str | None, logger: Warns, **_options: object) -> object:
        profiles.append(profile)
        logger.warning("cannot decrypt v10 cookies: no key found", only_once=True)
        return cookies_mod.YoutubeDLCookieJar()

    monkeypatch.setattr(cookies_mod, "extract_cookies_from_browser", keyless)
    profile_dir = str(tmp_path / "Chrome" / "Profile 2")
    [reply] = run_replies([stuck], tmp_path, settings={"browser": f"chrome:{profile_dir}"})
    assert profiles == [profile_dir]
    err = ytdlp_plugin.mapping(reply["error"]) or {}
    assert err["kind"] == "cookies"
    assert err["reason"] == {"darwin": "keychain", "win32": "encrypted"}.get(sys.platform, "keyring")


def test_site_cookies_scoping_and_integer_expiry() -> None:
    cookies_mod = importlib.import_module("yt_dlp.cookies")
    jar = cookies_mod.YoutubeDLCookieJar()
    jar.load(
        io.StringIO(
            "# Netscape HTTP Cookie File\n"
            f".bilibili.com\tTRUE\t/\tTRUE\t{EXPIRES}\tSESSDATA\tabc\n"
            "api.bilibili.com\tFALSE\t/x/\tFALSE\t0\tbuvid\tdef\n"
            "notbilibili.com\tFALSE\t/\tFALSE\t0\tlookalike\tno\n"
        )
    )
    for cookie in jar:
        if cookie.name == "SESSDATA":
            cookie.expires = EXPIRES + 0.5
    handed = {item["name"]: item for item in ytdlp_plugin.site_cookies(jar, "bilibili.com")}
    assert sorted(handed) == ["SESSDATA", "buvid"]
    assert handed["SESSDATA"]["expires"] == EXPIRES
    assert isinstance(handed["SESSDATA"]["expires"], int)
    assert ytdlp_plugin.site_cookies(jar, "") == []


@pytest.mark.parametrize("on_the_video", [False, True])
def test_hls_extras_mark_download_by_plugin(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, *, on_the_video: bool
) -> None:
    yt_dlp = importlib.import_module("yt_dlp")
    hls = {"url": "https://e.test/v.m3u8", "protocol": "m3u8_native", "ext": "mp4"}
    extracted: dict[str, object] = {
        "id": "x",
        "title": "t",
        "formats": [
            {**hls, "format_id": "keyed", "tbr": 1, "hls_aes": {"key": "0x" + "00" * 16}},
            {**hls, "format_id": "plain", "tbr": 2},
            {**hls, "format_id": "listed", "tbr": 3, "hls_media_playlist_data": "#EXTM3U\n"},
        ],
    }
    if on_the_video:
        extracted["extra_param_to_segment_url"] = "token=1"

    def extract_info(self: object, url: str, *, download: bool) -> object:
        assert url == YOUTUBE
        return yt_dlp.YoutubeDL.process_ie_result(self, dict(extracted), download=download)

    monkeypatch.setattr(yt_dlp.YoutubeDL, "extract_info", extract_info)
    [reply] = run_replies(
        [{"id": 1, "op": "resolve", "url": YOUTUBE, "proxy": "", "cookies": [], "expected_id": "x"}],
        tmp_path,
    )
    media = ytdlp_plugin.mapping((ytdlp_plugin.mapping(reply["ok"]) or {})["media"]) or {}
    formats = [ytdlp_plugin.mapping(item) or {} for item in ytdlp_plugin.items(media["formats"])]
    marks = {fmt["id"]: fmt["download"] for fmt in formats}
    assert marks == {
        "plain": "plugin" if on_the_video else "auto",
        "keyed": "plugin",
        "listed": "plugin",
    }


def test_download_saves_file_and_reports_progress_and_detects_changed_format(site: str, tmp_path: Path) -> None:
    [reply] = run_replies(
        [{"id": 1, "op": "resolve", "url": f"{site}/video.html", "proxy": "", "cookies": [], "expected_id": "v"}],
        tmp_path,
    )
    media = ytdlp_plugin.mapping((ytdlp_plugin.mapping(reply["ok"]) or {})["media"]) or {}
    [fmt] = [ytdlp_plugin.mapping(item) or {} for item in ytdlp_plugin.items(media["formats"])]
    wanted = ytdlp_plugin.key_of(fmt)

    folder = tmp_path / "下载 100% $HOME"
    folder.mkdir()
    lines = run_session(
        [
            {
                "id": 2,
                "op": "download",
                "url": f"{site}/video.html",
                "format": wanted,
                "dir": str(folder),
                "name": "video.mp4",
                "proxy": "",
                "cookies": [],
            }
        ],
        tmp_path,
    )
    assert lines[-1] == {"id": 2, "ok": {}}
    assert any("progress" in line for line in lines)
    assert (folder / "video.mp4").read_bytes() == (tmp_path / "clip.mp4").read_bytes()

    # 格式扩展名变化时返回 changed 错误，不写文件
    [changed] = run_replies(
        [
            {
                "id": 3,
                "op": "download",
                "url": f"{site}/video.html",
                "format": {**wanted, "ext": "webm"},
                "dir": str(folder),
                "name": "other.mp4",
                "proxy": "",
                "cookies": [],
            }
        ],
        tmp_path,
    )
    assert (ytdlp_plugin.mapping(changed["error"]) or {})["kind"] == "changed"
    assert not (folder / "other.mp4").exists()

    # 目标目录不存在时归为 disk 错误而非 other
    [missing_dir] = run_replies(
        [
            {
                "id": 4,
                "op": "download",
                "url": f"{site}/video.html",
                "format": wanted,
                "dir": str(tmp_path / "no-such-folder"),
                "name": "video.mp4",
                "proxy": "",
                "cookies": [],
            }
        ],
        tmp_path,
    )
    assert (ytdlp_plugin.mapping(missing_dir["error"]) or {})["kind"] == "disk"

    # 负数高度或大小哨兵值归一为 None
    assert ytdlp_plugin.key_of({"format_id": "1", "height": -1, "filesize": -1})["height"] is None
    assert ytdlp_plugin.key_of({"format_id": "1", "height": -1, "filesize": -1})["size"] is None


def test_unsafe_names_and_extensions_are_rejected(tmp_path: Path) -> None:
    assert ytdlp_plugin.safe_ext("mp4") == "mp4"
    for bad_ext in ("exe", "bat", "part", "json", "../x", "", None):
        assert ytdlp_plugin.safe_ext(bad_ext) is None
    for bad_name in ("$HOME.mp4", "~x.mp4", "a/b.mp4", ".."):
        [reply] = run_replies(
            [
                {
                    "id": 1,
                    "op": "download",
                    "url": "http://127.0.0.1:9/",
                    "format": {"id": "0"},
                    "dir": str(tmp_path),
                    "name": bad_name,
                }
            ],
            tmp_path,
        )
        assert "error" in reply


def answer_once(how: str) -> int:
    """监听一次性连接以模拟 RST、TLS 中断与非 TLS 响应。"""
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)

    def serve() -> None:
        with listener:
            connection, _ = listener.accept()
            connection.recv(4096)
            if how == "reset":
                connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            elif how == "plain":
                connection.sendall(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            connection.close()

    threading.Thread(target=serve, daemon=True).start()
    return int(listener.getsockname()[1])


def report_error(error: BaseException) -> BaseException:
    """模拟 yt-dlp `report_error` 将底层异常包装为 `DownloadError`。"""
    utils = importlib.import_module("yt_dlp.utils")
    try:
        raise error
    except (utils.YoutubeDLError, OSError) as caught:
        wrapped: BaseException = utils.DownloadError(str(caught), sys.exc_info())
    return wrapped


@pytest.mark.parametrize(
    ("scheme", "how", "kind"),
    [("http", "reset", "reset"), ("https", "close", "reset"), ("https", "plain", "network")],
)
def test_connection_cut_off_classification(scheme: str, how: str, kind: str) -> None:
    yt_dlp = importlib.import_module("yt_dlp")
    utils = importlib.import_module("yt_dlp.utils")
    port = answer_once(how)
    with yt_dlp.YoutubeDL({"quiet": True, "retries": 0, "proxy": ""}) as ydl:
        try:
            ydl.urlopen(f"{scheme}://127.0.0.1:{port}/")
        except utils.YoutubeDLError as error:
            refused = error
        else:
            pytest.fail("预期连接失败")
    assert ytdlp_plugin.classify(report_error(utils.ExtractorError("x", cause=refused)))[0] == kind


def test_error_classification_across_http_proxy_timeout_and_disk() -> None:
    networking = importlib.import_module("yt_dlp.networking")
    utils = importlib.import_module("yt_dlp.utils")
    requests_mod = importlib.import_module("requests")
    urllib3 = importlib.import_module("urllib3")

    connect = urllib3.exceptions.ConnectTimeoutError(None, "Connection timed out")
    timed_out = requests_mod.exceptions.ConnectTimeout(
        urllib3.exceptions.MaxRetryError(None, "https://blocked.example/", reason=connect)
    )
    err = utils.ExtractorError("x", cause=networking.exceptions.TransportError(cause=timed_out))
    assert ytdlp_plugin.classify(report_error(err)) == ("unreachable", "建立连接超时")

    over_proxy = utils.ExtractorError(
        "x",
        cause=networking.exceptions.TransportError(
            cause=RuntimeError("Failed to connect to a.com port 443 over proxy 127.0.0.1: Could not connect")
        ),
    )
    assert ytdlp_plugin.classify(report_error(over_proxy))[0] == "proxy"

    untrusted = networking.exceptions.CertificateVerifyError(cause=ssl.SSLCertVerificationError("bad"))
    assert ytdlp_plugin.classify(report_error(utils.ExtractorError("x", cause=untrusted)))[0] == "network"

    for status, expected in (
        (412, "blocked"),
        (403, "blocked"),
        (401, "login"),
        (404, "unavailable"),
        (429, "rate_limited"),
        (407, "proxy"),
        (503, "network"),
    ):
        resp = networking.Response(io.BytesIO(b""), "http://x/", {}, status=status)
        http_err = networking.exceptions.HTTPError(resp)
        wrapped = utils.ExtractorError(f"HTTP {status}", cause=http_err, expected=True)
        assert ytdlp_plugin.classify(report_error(wrapped))[0] == expected
        dl_expected = expected if status in {429, 407} else "network"
        assert ytdlp_plugin.classify(report_error(http_err), downloading=True)[0] == dl_expected

    full = OSError(28, "No space left on device")
    assert ytdlp_plugin.classify(report_error(full))[0] == "disk"
