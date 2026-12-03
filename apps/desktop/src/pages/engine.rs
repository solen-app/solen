//! 建网页：注入脚本、不放行新窗口与下载，网页引擎报来的事都交给收件箱。

use std::rc::Rc;

use gpui_kit::{App, AppContext as _, Entity, Window};
use hs_dlx_webview::{WebProxy, WebView};
use hs_m3u8_core::Url;
use tokio::sync::mpsc;

use super::inbox::{Engine, Inbox};
use super::script;

/// 建好的网页与它报来的事。
pub struct Built {
    pub webview: Entity<WebView>,
    pub inbox: Rc<Inbox>,
    pub events: mpsc::UnboundedReceiver<Engine>,
}

/// 在 `window` 里建网页、经 `proxy` 加载 `url`，不显示；建不出时为原因。
pub fn build(
    url: &Url,
    proxy: &WebProxy,
    window: &mut Window,
    cx: &mut App,
) -> Result<Built, String> {
    let (inbox, events) = Inbox::new();
    let builder = wry::WebViewBuilder::new()
        .with_visible(false)
        // 不放开自动播放（各引擎照默认）；视频与音频另由网页引擎暂停或静音（WebView::silence_media）
        .with_autoplay(false)
        // 播放器常在嵌入的框架里：每一层框架都注入，脚本自己决定在哪层跑（见 script::SCRIPT）
        .with_initialization_script_for_main_only(script::SCRIPT, false)
        .with_ipc_handler({
            let inbox = inbox.clone();
            move |request| {
                let frame = hs_dlx_webview::ipc_frame(&request);
                let body = request.into_body();
                inbox.offer(Engine::Message { body, frame });
            }
        })
        .with_document_title_changed_handler({
            let inbox = inbox.clone();
            move |title| inbox.offer(Engine::Title(title))
        })
        .with_new_window_req_handler({
            let inbox = inbox.clone();
            move |url, _| {
                inbox.offer(Engine::Popup(script::address(&url)));
                wry::NewWindowResponse::Deny
            }
        })
        .with_download_started_handler({
            let inbox = inbox.clone();
            move |url, _| {
                inbox.offer(Engine::Download(script::address(&url)));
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
    // macOS 上报 Safari 的标识（见 hs_dlx_webview::user_agent），网站的人机验证才把它当浏览器
    let builder = match hs_dlx_webview::user_agent() {
        Some(agent) => builder.with_user_agent(&agent),
        None => builder,
    };
    let on_event = {
        let inbox = inbox.clone();
        move |event| {
            inbox.offer(match event {
                hs_dlx_webview::Event::LoadFailed(reason) => Engine::LoadFailed(reason),
                hs_dlx_webview::Event::ProcessGone => Engine::Crashed,
                hs_dlx_webview::Event::Responded { url, status } => {
                    Engine::Responded { url, status }
                }
                hs_dlx_webview::Event::Completed(status) => Engine::Completed(status),
            });
        }
    };
    let webview = WebView::build(builder, url.as_str(), proxy, on_event, window, cx)
        .map_err(|error| format!("无法创建网页：{error}"))?;
    Ok(Built {
        webview: cx.new(|_| webview),
        inbox,
        events,
    })
}
