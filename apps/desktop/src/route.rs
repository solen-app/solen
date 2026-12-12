//! 设置里的代理跟随系统时，任务的请求经哪里走（显示用）：照系统代理设置读，与任务实际走的相同。读系统代理要调操作系统的接口，在后台调。内置网页见 [`crate::web_route`]。

use hs_m3u8_core::{ProxySource, bare_url};

/// 请求经哪里走。
pub enum Route {
    /// 经这个代理（已去掉凭据的写法）与它来自哪里
    Proxy(String, ProxySource),
    /// 系统未设置代理
    Direct,
    /// 系统代理读不出、用不了，值为原因；任务开始时同样会失败
    Broken(String),
}

impl Route {
    /// 跟随系统时一般的网址（https）经哪里走：系统代理设置里给 https 的代理，没有时给 http 的。
    pub fn of_system() -> Route {
        match hs_m3u8_core::system_proxy() {
            Ok(Some(system)) => match system.https.as_ref().or(system.http.as_ref()) {
                Some(proxy) => Route::Proxy(bare_url(proxy), system.source),
                None => Route::Direct,
            },
            Ok(None) => Route::Direct,
            Err(error) => Route::Broken(error.to_string()),
        }
    }
}

/// 系统代理设置从哪里读到的说法。
pub fn source_name(source: &ProxySource) -> &'static str {
    match source {
        ProxySource::Environment => tr!("环境变量", "環境變數", "Environment"),
        ProxySource::MacOs => tr!("系统设置", "系統設定", "System settings"),
        ProxySource::Windows => tr!("Internet 选项", "Internet 選項", "Internet Options"),
    }
}
