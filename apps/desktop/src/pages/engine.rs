//! 建网页：注入脚本、不放行新窗口与下载，网页引擎报来的事都交给收件箱。

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{App, AppContext as _, Entity, Window};
use hs_m3u8_core::Url;
use solen_webview::{WEBVIEW2_DOWNLOAD_URL, WebProxy, WebView, WebViewError};
use tokio::sync::mpsc;

use super::inbox::{Engine, Inbox};
use super::script;

/// 创建内置网页失败的分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// Windows 未安装 Microsoft Edge WebView2 运行时
    RuntimeMissing,
    /// 其他可本地化展示的建页失败原因
    Other(String),
}

/// 生成缺少 Microsoft Edge WebView2 运行时的三语产品提示（内含微软官方下载页地址，供界面与持久化失败页识别）。
pub fn webview2_missing_message() -> String {
    tr_format!(
        "当前系统未安装 Microsoft Edge WebView2 运行时，无法打开内置网页。请前往 {WEBVIEW2_DOWNLOAD_URL} 安装常青版运行库后重试。",
        "目前系統未安裝 Microsoft Edge WebView2 執行階段，無法開啟內建網頁。請前往 {WEBVIEW2_DOWNLOAD_URL} 安裝常青版執行階段後重試。",
        "Microsoft Edge WebView2 Runtime is not installed, so the built-in browser cannot open. Install the Evergreen Runtime from {WEBVIEW2_DOWNLOAD_URL} and try again."
    )
}

/// 建好的网页与它报来的事。
pub struct Built {
    pub webview: Entity<WebView>,
    pub inbox: Rc<Inbox>,
    pub events: mpsc::UnboundedReceiver<Engine>,
}

/// 在 `window` 里建网页、经 `proxy` 加载 `url`，不显示；`data_dir` 为自定义网页数据目录（Windows 上放进应用数据根
/// 目录）；建不出时为结构化原因。
pub fn build(
    data_dir: Option<PathBuf>,
    url: &Url,
    proxy: &WebProxy,
    window: &mut Window,
    cx: &mut App,
) -> Result<Built, BuildError> {
    if let Some(dir) = &data_dir {
        std::fs::create_dir_all(dir).map_err(|error| {
            BuildError::Other(tr_format!(
                "无法创建内置网页数据目录 {}：{error}",
                "無法建立內建網頁資料目錄 {}：{error}",
                "Could not create web data folder {}. {error}",
                dir.display()
            ))
        })?;
    }
    // 每个网页视图独立生成随机前缀，只接收本视图注入脚本发来的事件。
    let prefix = solen_control::new_token().map_err(BuildError::Other)?;
    let init = script::SCRIPT.replace("@channel@", &prefix);
    let (inbox, events) = Inbox::new();
    let on_event = {
        let inbox = inbox.clone();
        move |event| {
            inbox.offer(match event {
                solen_webview::Event::LoadFailed(reason) => Engine::LoadFailed(reason),
                solen_webview::Event::ProcessGone => Engine::Crashed,
                solen_webview::Event::Responded { url, status } => {
                    Engine::Responded { url, status }
                }
                solen_webview::Event::Completed(status) => Engine::Completed(status),
            });
        }
    };
    let webview = WebView::build(
        data_dir,
        {
            let inbox = inbox.clone();
            move |builder| {
                let builder = builder
                    .with_visible(false)
                    // 不放开自动播放（各引擎照默认）；视频与音频另由网页引擎暂停或静音（WebView::silence_media）
                    .with_autoplay(false)
                    // 播放器常在嵌入的框架里：每一层框架都注入，脚本自己决定在哪层跑（见 script::SCRIPT）
                    .with_initialization_script_for_main_only(&init, false)
                    .with_ipc_handler({
                        let inbox = inbox.clone();
                        move |request| {
                            let frame = solen_webview::ipc_frame(&request);
                            let mut body = request.into_body();
                            if body.starts_with(&prefix) {
                                body.drain(..prefix.len());
                                inbox.offer(Engine::Message { body, frame });
                            }
                        }
                    })
                    .with_document_title_changed_handler({
                        let inbox = inbox.clone();
                        move |title| inbox.offer(Engine::Title(title))
                    })
                    .with_navigation_handler({
                        let inbox = inbox.clone();
                        move |url| {
                            if let Some(magnet) = magnet_url(&url) {
                                inbox.offer(Engine::Magnet(magnet));
                                return false;
                            }
                            true
                        }
                    })
                    .with_new_window_req_handler({
                        let inbox = inbox.clone();
                        move |url, _| {
                            if let Some(magnet) = magnet_url(&url) {
                                inbox.offer(Engine::Magnet(magnet));
                            } else {
                                inbox.offer(Engine::Popup(script::address(&url)));
                            }
                            wry::NewWindowResponse::Deny
                        }
                    })
                    .with_download_started_handler({
                        let inbox = inbox.clone();
                        move |url, _| {
                            if let Some(magnet) = magnet_url(&url) {
                                inbox.offer(Engine::Magnet(magnet));
                            } else {
                                inbox.offer(Engine::Download(script::address(&url)));
                            }
                            false
                        }
                    })
                    .with_on_page_load_handler({
                        let inbox = inbox.clone();
                        move |event, url| {
                            inbox.offer(match event {
                                wry::PageLoadEvent::Started => Engine::Started(url),
                                wry::PageLoadEvent::Finished => Engine::Finished(url),
                            });
                        }
                    });
                // macOS 上报 Safari 的标识（见 solen_webview::user_agent），网站的人机验证才把它当浏览器
                match solen_webview::user_agent() {
                    Some(agent) => builder.with_user_agent(&agent),
                    None => builder,
                }
            }
        },
        url.as_str(),
        proxy,
        on_event,
        window,
        cx,
    )
    .map_err(|error| match error {
        WebViewError::RuntimeMissing { .. } => BuildError::RuntimeMissing,
        WebViewError::Other(error) => BuildError::Other(tr_format!(
            "无法创建网页：{error}",
            "無法建立網頁：{error}",
            "Could not open the browser. {error}"
        )),
    })?;
    Ok(Built {
        webview: cx.new(|_| webview),
        inbox,
        events,
    })
}

/// 识别通用 `magnet:` 协议跳转链接（带 `xt` 参数且不超过长度上限），不做特定站点判断。
fn magnet_url(raw: &str) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.len() > script::MAX_MESSAGE {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    (url.scheme() == "magnet" && url.query_pairs().any(|(name, _)| name == "xt")).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::magnet_url;

    #[test]
    fn magnet_protocol_urls_are_recognized_generically() {
        let valid = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=test";
        assert_eq!(magnet_url(valid).unwrap().as_str(), valid);
        assert!(magnet_url("magnet:?dn=missing-xt").is_none());
        assert!(magnet_url("https://example.com/a").is_none());
    }
}
