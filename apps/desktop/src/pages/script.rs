//! 注入网页的脚本与它发回的消息。脚本找 HLS 播放列表与直链视频文件的地址、报顶层文档的类型；发回的内容来自网页，
//! 按不可信数据校验，认不出的丢掉。页面的地址与标题、发消息的框架不经脚本，由网页引擎报。

use hs_m3u8_core::Url;
use serde::Deserialize;

use super::http_url;

/// 注入网页的脚本。
///
/// - 在哪些框架里跑：WebKit（macOS、Linux）上每一层框架都直接经引擎的 `ipc` 消息通道发（不经别的框架转发，嵌入它的
///   页面截不到）；别的引擎（WebView2）上 wry 把脚本注入每一层框架，而只有顶层框架发得回来，脚本在子框架里直接退出。
///   简化：WebView2 上找不到嵌入框架里的流，接上它按框架发消息的接口（`ICoreWebView2Frame2::WebMessageReceived`）
///   并实测后去掉这一限制。
/// - 视频流：fetch 与 XHR 的响应类型是 HLS 播放列表（`application/vnd.apple.mpegurl` 之类）或视频文件（`video/*`、
///   `application/mp4`，排除 `video/mp2t` 与 `video/iso.segment` 分片）的，地址路径以 `.m3u8` 或常见视频扩展名
///   （`.mp4`/`.webm`/`.mov`/`.m4v`/`.flv`/`.mkv`/`.ogv`/`.3gp`）结尾的资源请求，以及 `<video>` 与其 `<source>`
///   上的 http(s) 地址（附带清晰度标签线索，排除 `blob:` 与 `.ts`/`.m4s` 分片）。同一地址仅首次上报，后续补充出清晰度
///   线索时补报一次。
/// - 文档类型：顶层框架在文档建出时（页面脚本跑之前）报一次 `document.contentType` 与从导航记录读到的 HTTP 状态码
///   （`responseStatus`：Chromium（WebView2）有，WebKit 没有，为 null），正文就绪（DOMContentLoaded）时再报一次正文是否以
///   `#EXTM3U` 开头（按网页类型发来的播放列表）、是不是整页的人机验证。人机验证只认 Cloudflare 的验证页（页面脚本
///   定义了它的 `_cf_chl_opt`）；过了验证即换成新文档，新文档再报一次。页面里嵌的验证框（登录框旁隐形的 reCAPTCHA
///   之类）不算：不该为它把网页弹出来。
/// - 发回 JSON（见 [`Report`]）。发送出的任何错都不抛进页面：脚本改写了页面的 fetch 与 XHR，抛出的异常会成为页面
///   自己的请求失败。
pub const SCRIPT: &str = r#"
(function () {
  if (window.__solenSniff) return;
  Object.defineProperty(window, '__solenSniff', { value: true });
  var handlers = window.webkit && window.webkit.messageHandlers;
  var webkit = handlers && handlers.ipc;
  if (!webkit && window !== window.top) return;
  // 页面脚本跑起来之后可能换掉发送的对象与 JSON.stringify：先拿到原来的。WebView2 上 wry 的 window.ipc 每次发时才去
  // 找 window.chrome.webview，所以直接拿它
  var webview2 = !webkit && window.chrome && window.chrome.webview;
  var channel = webkit || webview2 || window.ipc;
  var post = channel.postMessage.bind(channel);
  var stringify = JSON.stringify;
  var setPrototype = Object.setPrototypeOf;
  var prefix = "@channel@";
  var send = function (message) {
    // 页面定义的 Object.prototype.toJSON 不能改写上报的消息类型与关联地址。
    try { post(prefix + stringify(setPrototype(message, null))); } catch (e) {}
  };
  if (window === window.top) {
    var status = null;
    try {
      var navigation = performance.getEntriesByType('navigation')[0];
      if (navigation && navigation.responseStatus > 0) status = navigation.responseStatus;
    } catch (e) {}
    send({ kind: 'document', type: document.contentType, status: status });
    var content = function () {
      var text = document.body ? document.body.textContent : '';
      send({
        kind: 'content',
        playlist: /^\s*#EXTM3U/.test(text.slice(0, 64)),
        challenge: typeof window._cf_chl_opt !== 'undefined'
      });
    };
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', content);
    else content();
  }
  var URL0 = window.URL;
  var Request0 = window.Request;
  var create0 = Object.create;
  var playlist = /^\s*(application\/(vnd\.apple\.mpegurl|x-mpegurl)|audio\/(x-)?mpegurl)\s*(;|$)/i;
  var videoType = /^\s*(video\/(?!mp2t\b|iso\.segment\b)[a-z0-9.+-]+|(application|audio)\/mp4|audio\/x-m4a)\s*(;|$)/i;
  var namedExt = /\.(m3u8|mpd|mp4|m4a|webm|mov|m4v|flv|mkv|ogv|3gp)$/i;
  var ignoredExt = /\.(ts|m4s|m4f|m4i|cmfv|cmfa|vtt|srt|ass|jpe?g|png|gif|webp|svg|ico|css|js|json|woff2?|ttf|otf)$/i;
  var normalizeUrl = function (raw) {
    var url;
    try { url = new URL0(String(raw), location.href); } catch (e) { return null; }
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return null;
    return url;
  };
  var named = function (raw) {
    var url = normalizeUrl(raw);
    return url !== null && namedExt.test(url.pathname);
  };
  var labelOf = function (el, allowHeight) {
    var heading = el.previousElementSibling;
    if (heading && /^H[1-6]$/.test(heading.tagName)) {
      var title = heading.textContent.trim();
      if (title) return title.slice(0, 64);
    }
    var attrs = ['aria-label', 'label', 'data-label', 'data-quality', 'data-res', 'res', 'size', 'title'];
    for (var i = 0; i < attrs.length; i++) {
      var val = el.getAttribute && el.getAttribute(attrs[i]);
      if (val) {
        val = val.trim();
        if (/^\d{3,4}$/.test(val)) {
          var n = parseInt(val, 10);
          if (n >= 144 && n <= 4320) return n + 'p';
        }
        if (val) return val.slice(0, 64);
      }
    }
    if (allowHeight && el.videoHeight >= 144 && el.videoHeight <= 4320) {
      return el.videoHeight + 'p';
    }
    return '';
  };
  var seen = create0(null);
  var seenCount = 0;
  var found = function (raw, label) {
    try {
      var parsed = normalizeUrl(raw);
      if (!parsed) return;
      var url = parsed.href;
      var lbl = typeof label === 'string' ? label.trim().slice(0, 64) : '';
      if (url in seen) {
        if (!seen[url] && lbl) {
          seen[url] = lbl;
          send({ kind: 'stream', url: url, agent: navigator.userAgent, label: lbl });
        }
        return;
      }
      if (seenCount >= 500) return;
      seen[url] = lbl;
      seenCount += 1;
      send({ kind: 'stream', url: url, agent: navigator.userAgent, label: lbl || null });
    } catch (e) {}
  };
  var foundDom = function (raw, label) {
    try {
      var parsed = normalizeUrl(raw);
      if (!parsed || ignoredExt.test(parsed.pathname)) return;
      found(parsed.href, label);
    } catch (e) {}
  };
  // 只关联可追溯到原始响应的缓冲区。播放器自己拼接、转码或切换地址后无法证明来源。
  if (window.MediaSource && window.SourceBuffer && window.Response) {
    var origins = new WeakMap();
    var sources = new WeakMap();
    var buffers = new WeakMap();
    var read = Response.prototype.arrayBuffer;
    Response.prototype.arrayBuffer = function () {
      var pending = read.apply(this, arguments);
      var url = this.url;
      pending.then(function (bytes) { origins.set(bytes, url); }, function () { /* 原 Promise 向调用方报告读取失败 */ });
      return pending;
    };
    var response = Object.getOwnPropertyDescriptor(XMLHttpRequest.prototype, "response");
    if (response && response.get && response.configurable) {
      var get = response.get;
      response.get = function () {
        var bytes = get.call(this);
        if (bytes instanceof ArrayBuffer) origins.set(bytes, this.responseURL);
        return bytes;
      };
      Object.defineProperty(XMLHttpRequest.prototype, "response", response);
    }
    var add = MediaSource.prototype.addSourceBuffer;
    MediaSource.prototype.addSourceBuffer = function (type) {
      var buffer = add.apply(this, arguments);
      var group = sources.get(this);
      if (!group) {
        group = [];
        sources.set(this, group);
        this.addEventListener("sourceended", function (event) {
          if (!event.isTrusted || this.readyState !== "ended" || group.length !== 2 || this.activeSourceBuffers.length !== 2) return;
          var v = group.find(function (x) { return x.kind === "video"; });
          var a = group.find(function (x) { return x.kind === "audio"; });
          if (!v || !a || typeof v.url !== "string" || typeof a.url !== "string" || !v.url || !a.url || v.url === a.url) return;
          var span = function (track) {
            var ranges = track.buffer.buffered;
            if (ranges.length !== 1 || ranges.start(0) > 0.1) return 0;
            return ranges.end(0);
          };
          var width = span(v), sound = span(a);
          if (!width || !sound || Math.abs(width - sound) > Math.min(0.5, width * 0.05)) return;
          found(v.url); found(a.url);
          send({kind:"pair", video:v.url, audio:a.url});
        }, { once:true });
      }
      var track = { buffer:buffer, kind:String(type).split("/")[0].toLowerCase(), url:undefined };
      group.push(track);
      buffers.set(buffer, track);
      return buffer;
    };
    var append = SourceBuffer.prototype.appendBuffer;
    SourceBuffer.prototype.appendBuffer = function (input) {
      var track = buffers.get(this);
      if (track) {
        var view = ArrayBuffer.isView(input);
        var complete = !view || (input.byteOffset === 0 && input.byteLength === input.buffer.byteLength);
        var url = complete && origins.get(view ? input.buffer : input);
        if (!url || this.timestampOffset !== 0 || this.mode !== "segments" ||
          (track.url !== undefined && track.url !== url)) track.url = null;
        else track.url = url;
      }
      return append.apply(this, arguments);
    };
  }
  var fetch0 = window.fetch;
  if (fetch0) {
    window.fetch = function (input) {
      try {
        var url = (typeof Request0 === 'function' && input instanceof Request0) ? input.url : String(input);
        if (named(url)) found(url);
      } catch (e) {}
      var pending = fetch0.apply(this, arguments);
      // 只看响应类型；请求失败由页面自己处理，这里另接一个处理只为不多出一个没人处理的失败
      try {
        pending.then(function (response) {
          try {
            var ct = response.headers.get('content-type') || '';
            if (playlist.test(ct) || videoType.test(ct)) found(response.url);
          } catch (e) {}
        }, function () {});
      } catch (e) {}
      return pending;
    };
  }
  var open0 = XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open = function (method, url) {
    try {
      if (named(url)) found(url);
      this.addEventListener('load', function () {
        try {
          var ct = this.getResponseHeader('content-type') || '';
          if (playlist.test(ct) || videoType.test(ct)) found(this.responseURL);
        } catch (e) {}
      });
    } catch (e) {}
    return open0.apply(this, arguments);
  };
  try {
    new PerformanceObserver(function (list) {
      try {
        list.getEntries().forEach(function (entry) {
          if (named(entry.name)) found(entry.name);
        });
      } catch (e) {}
    }).observe({ type: 'resource', buffered: true });
  } catch (e) {}
  var scan = function () {
    try {
      document.querySelectorAll('video,audio').forEach(function (video) {
        if (video.currentSrc) foundDom(video.currentSrc, labelOf(video, true));
        var direct = video.getAttribute('src');
        if (direct) foundDom(direct, labelOf(video, false));
        video.querySelectorAll('source').forEach(function (source) {
          var type = (source.getAttribute('type') || '').trim().toLowerCase();
          if (type.indexOf('image/') === 0 || type.indexOf('text/') === 0) return;
          var src = source.src || source.getAttribute('src');
          if (src) foundDom(src, labelOf(source, false));
        });
      });
    } catch (e) {}
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', scan);
  else scan();
  setInterval(scan, 1000);
})();
"#;

/// 一条消息、一个地址最长多少字节：页面能发任意多、任意长的，超过的不收。带签名的下载地址与登录弹窗的地址有几 KB 长。
pub const MAX_MESSAGE: usize = 16 * 1024;
/// User-Agent、文档类型与网页标题最长多少字符，超出的截掉。
pub const MAX_TEXT: usize = 300;
/// 清晰度或名称线索最长多少字符，超出的截掉。
const MAX_LABEL: usize = 64;

/// 脚本发回、校验过的一条消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Pair {
        video: Url,
        audio: Url,
    },
    /// 找到一条视频流或直链视频的地址；`agent` 为网页的 User-Agent，`label` 为可选清晰度线索
    Stream {
        url: Url,
        agent: String,
        label: Option<String>,
    },
    /// 顶层文档建出：类型（MIME，如 `text/html`）与页面读到的 HTTP 状态码（读不到时为 None）
    Document {
        content_type: String,
        status: Option<u16>,
    },
    /// 顶层文档的正文就绪：`playlist` 为正文以 `#EXTM3U` 开头，`challenge` 为这一页是整页的人机验证
    Content {
        playlist: bool,
        challenge: bool,
    },
}

/// 消息 `body` 是报顶层文档的类型或正文的（定论要用，见 [`Report::Document`]、[`Report::Content`]）。
pub fn reports_page(body: &str) -> bool {
    matches!(
        parse(body),
        Some(Report::Document { .. } | Report::Content { .. })
    )
}

/// 消息的原样内容，未校验。
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Raw {
    Pair {
        video: String,
        audio: String,
    },
    Stream {
        url: String,
        agent: String,
        #[serde(default)]
        label: Option<String>,
    },
    Document {
        #[serde(rename = "type")]
        content_type: String,
        status: Option<u16>,
    },
    Content {
        playlist: bool,
        challenge: bool,
    },
}

/// 校验一条消息；太长、不是认得的 JSON、地址不是 http(s) 的为 None。
pub fn parse(message: &str) -> Option<Report> {
    if message.len() > MAX_MESSAGE {
        return None;
    }
    Some(match serde_json::from_str(message).ok()? {
        Raw::Pair { video, audio } => Report::Pair {
            video: http_url(&video)?,
            audio: http_url(&audio)?,
        },
        Raw::Stream { url, agent, label } => Report::Stream {
            url: http_url(&url)?,
            agent: clip(&agent),
            label: label.and_then(|text| clip_label(&text)),
        },
        Raw::Document {
            content_type,
            status,
        } => Report::Document {
            content_type: clip(&content_type),
            status,
        },
        Raw::Content {
            playlist,
            challenge,
        } => Report::Content {
            playlist,
            challenge,
        },
    })
}

/// 网页要在新窗口里打开或要下载的地址 `raw` 能用时为它：不超过 [`MAX_MESSAGE`]、是 http(s) 的。
pub fn address(raw: &str) -> Option<Url> {
    if raw.len() > MAX_MESSAGE {
        return None;
    }
    http_url(raw)
}

/// 只有顶层框架该发的消息（[`Report::Document`]、[`Report::Content`]）是不是它发的：`frame` 为网页引擎给的发消息的
/// 框架的地址，`top` 为顶层页面开始显示时的地址，同源的才算（页面可以不换文档就改掉地址里源以外的部分；同源的子框架
/// 本来就能改顶层的文档，不用防）。引擎认不出框架（Linux）时 `frame` 为 None，都算。
pub fn from_top(frame: Option<&str>, top: Option<&str>) -> bool {
    let Some(frame) = frame else {
        return true;
    };
    let parse = |raw: &str| Url::parse(raw).ok();
    match (parse(frame), top.and_then(parse)) {
        (Some(frame), Some(top)) => frame.origin() == top.origin(),
        _ => false,
    }
}

/// 去掉控制字符、最多留 [`MAX_TEXT`] 个字符。
pub fn clip(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT)
        .collect()
}

/// 清晰度线索去掉控制字符与首尾空白、最多留 [`MAX_LABEL`] 个字符；什么都不剩时为 None。
fn clip_label(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_LABEL)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_top_frame_speaks_for_the_page() {
        let top = Some("https://a.example/watch?v=1");
        // 页面自己改了地址
        assert!(from_top(Some("https://a.example/zh/watch?v=2#t"), top));
        assert!(!from_top(Some("https://ads.example/watch"), top));
        assert!(!from_top(Some("about:blank"), top));
        // 还没显示任何页面
        assert!(!from_top(Some("https://a.example/watch"), None));
        // 引擎认不出框架
        assert!(from_top(None, top));
    }

    #[test]
    fn reports_are_checked_before_use() {
        let stream = r#"{"kind":"stream","url":"https://cdn.example/a/playlist?id=3",
            "agent":"Mozilla/5.0"}"#;
        assert_eq!(
            parse(stream),
            Some(Report::Stream {
                url: Url::parse("https://cdn.example/a/playlist?id=3").unwrap(),
                agent: "Mozilla/5.0".into(),
                label: None,
            })
        );
        let labeled = r#"{"kind":"stream","url":"https://cdn.example/v.mp4",
            "agent":"Mozilla/5.0","label":" 1080p\u0007 "}"#;
        assert_eq!(
            parse(labeled),
            Some(Report::Stream {
                url: Url::parse("https://cdn.example/v.mp4").unwrap(),
                agent: "Mozilla/5.0".into(),
                label: Some("1080p".into()),
            })
        );
        let blank_label = r#"{"kind":"stream","url":"https://cdn.example/v.mp4",
            "agent":"Mozilla/5.0","label":"   "}"#;
        assert_eq!(
            parse(blank_label),
            Some(Report::Stream {
                url: Url::parse("https://cdn.example/v.mp4").unwrap(),
                agent: "Mozilla/5.0".into(),
                label: None,
            })
        );
        assert_eq!(
            parse(r#"{"kind":"document","type":"text/html","status":null}"#),
            Some(Report::Document {
                content_type: "text/html".into(),
                status: None
            })
        );
        assert_eq!(
            parse(r#"{"kind":"document","type":"text/html","status":403}"#),
            Some(Report::Document {
                content_type: "text/html".into(),
                status: Some(403)
            })
        );
        assert_eq!(
            parse(r#"{"kind":"content","playlist":true,"challenge":false}"#),
            Some(Report::Content {
                playlist: true,
                challenge: false
            })
        );
        assert_eq!(parse(r#"{"kind":"content","playlist":true}"#), None);
        // 不是 http(s)、认不出的种类、太长的都不要
        assert_eq!(
            parse(r#"{"kind":"stream","url":"javascript:alert(1)","agent":""}"#),
            None
        );
        assert_eq!(parse(r#"{"kind":"run","command":"rm"}"#), None);
        assert_eq!(parse(&"x".repeat(MAX_MESSAGE + 1)), None);
        // 控制字符去掉、过长的截短
        let long = format!(
            r#"{{"kind":"document","type":"{}\u0007"}}"#,
            "长".repeat(400)
        );
        let Some(Report::Document { content_type, .. }) = parse(&long) else {
            panic!("文档类型消息应认得");
        };
        assert_eq!(content_type.chars().count(), MAX_TEXT);
        assert!(!content_type.contains('\u{7}'));
    }
}
