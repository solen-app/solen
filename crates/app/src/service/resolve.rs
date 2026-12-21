//! 交给插件解析网页：带上任务请求头里的 Cookie、照设置的代理与画质取向；插件给出不全的媒体或以多为插件过时的种类
//! 失败时，开着自动更新的先换上渠道上的新版再试一次（见 [`Shared::bring_current`]）。

use std::num::NonZeroU32;
use std::sync::Arc;

use hs_m3u8_core::{CancellationToken, Proxy, Url};
use solen_plugin::{Media, PluginError, ResolveOutput, ResolveRequest, Runner};

use super::Shared;
use crate::Error;
use crate::web::{Choice, Freshness, Preference, choices, pick_preferred};

/// 一个网页地址解析出的单个媒体及其画质选项。
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// 解析出该结果的插件编号
    pub plugin: String,
    /// 本次解析所用并核对成功的插件账号编号（匿名解析成功时为 None）
    pub account_id: Option<String>,
    pub media: Media,
    /// 见 [`crate::web::choices`]；没有能下的格式时为空
    pub choices: Vec<Choice>,
    /// 按当前画质取向与上限推荐的默认下标（`choices` 非空时在范围内）
    pub preferred: usize,
    /// 给出不全的媒体（[`Media::incomplete`]）时换新版为什么没换成；其余情况为 None
    pub freshness: Option<Freshness>,
}

/// 插件 `resolve` 在服务层的三种成功分支。
#[derive(Debug)]
pub(super) enum PluginResolved {
    Media(Box<Resolved>),
    Redirect(solen_plugin::Redirect),
    Entries(Vec<solen_plugin::Entry>),
}

/// 按应用的代理配置计算访问 `url` 时传给插件子进程的代理地址（`None` 为直连）。
pub(super) fn proxy_url_for(proxy: &Proxy, url: &Url) -> Result<Option<Url>, PluginError> {
    match proxy {
        Proxy::Direct => Ok(None),
        Proxy::Url(proxy) => Ok(Some(proxy.clone())),
        Proxy::System => match hs_m3u8_core::system_proxy() {
            Ok(Some(system)) => Ok(system.proxy_for(url).cloned()),
            Ok(None) => Ok(None),
            Err(error) => Err(PluginError::Proxy(error.to_string())),
        },
    }
}

/// 常驻进程会把全局代理广播到所有在途请求，不能让它覆盖用户为单个任务指定的出口。
pub(super) fn check_route(runner: &Runner, pinned: bool) -> Result<(), PluginError> {
    if pinned && runner.is_multiplex() {
        return Err(PluginError::Proxy(
            "该插件共享连接，请将任务代理改为跟随全局后重试".to_owned(),
        ));
    }
    Ok(())
}

/// 以多为插件过时的种类失败：解析失败（`other`）、进程异常退出或回应不合协议。
pub(super) fn outdated(error: &PluginError) -> bool {
    matches!(error, PluginError::Other(_) | PluginError::Crashed(_))
}

/// 调用 [`Shared::resolving_with`] 时的可选上下文与画质/路由偏好。
pub(super) struct ResolveOptions {
    pub(super) task_id: Option<crate::TaskId>,
    pub(super) account_id: Option<String>,
    pub(super) preference: Preference,
    pub(super) max_height: Option<NonZeroU32>,
    pub(super) route: crate::TaskProxy,
}

impl Shared {
    /// 经插件进程管理器 `runner` 解析网页地址 `url`（带上请求头 `headers` 里的 Cookie，发往网页所在的可
    /// 注册域名），返回媒体格式选项、重定向目标或播放列表条目。Cookie 的请求头不合要求时报 [`Error::InvalidInput`]。
    pub(super) fn resolving_with(
        self: &Arc<Self>,
        runner: Arc<Runner>,
        url: Url,
        headers: &[(String, String)],
        cancel: CancellationToken,
        options: ResolveOptions,
    ) -> Result<impl Future<Output = Result<PluginResolved, PluginError>> + Send + use<>, Error>
    {
        let ResolveOptions {
            task_id,
            account_id,
            preference,
            max_height,
            route,
        } = options;
        let cookies: Vec<(String, String)> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .cloned()
            .collect();
        for (name, value) in &cookies {
            hs_m3u8_core::check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        super::web_task::check_headers(&cookies)?;
        let pinned = route.0.is_some();
        let proxy = route.effective(self.settings()?.proxy);
        let request = ResolveRequest {
            cookies: self.effective_plugin_cookies(task_id, &url, &cookies),
            url,
            expected_id: None,
            account_id: account_id.clone(),
        };
        let (shared, plugin) = (self.clone(), runner.plugin().manifest.id.clone());
        Ok(async move {
            let proxy_url = proxy_url_for(&proxy, &request.url)?;
            let once = |runner: Arc<Runner>| {
                let (shared, plugin, request, proxy_url, cancel) = (
                    shared.clone(),
                    plugin.clone(),
                    request.clone(),
                    proxy_url.clone(),
                    cancel.clone(),
                );
                async move {
                    check_route(&runner, pinned)?;
                    shared.plugins.ensure_runtimes().await?;
                    let first = runner.resolve(&request, proxy_url.as_ref(), &cancel).await;
                    let retried = match first {
                        // 同进程因其他卡死请求被强杀连带重置时，在新进程上自动透明重试 1 次
                        Err(PluginError::CollateralReset(_)) if !cancel.is_cancelled() => {
                            runner.resolve(&request, proxy_url.as_ref(), &cancel).await
                        }
                        other => other,
                    };
                    retried.inspect_err(|error| {
                        if let PluginError::Broken(reason) = error {
                            shared.plugin_broken(&plugin, &runner, reason.clone());
                        }
                    })
                }
            };
            let output = match once(runner.clone()).await {
                Err(error) if outdated(&error) => {
                    let (newer, _) = shared.bring_current(&plugin, &runner).await;
                    match newer {
                        Some(newer) => once(newer).await?,
                        None => return Err(error),
                    }
                }
                output => output?,
            };
            let media = match output {
                ResolveOutput::Media(media) if media.incomplete => media,
                output => {
                    return Ok(into_plugin_resolved(
                        plugin, account_id, output, preference, max_height, None,
                    ));
                }
            };
            let (newer, freshness) = shared.bring_current(&plugin, &runner).await;
            let Some(newer) = newer else {
                let output = ResolveOutput::Media(media);
                return Ok(into_plugin_resolved(
                    plugin,
                    account_id,
                    output,
                    preference,
                    max_height,
                    Some(freshness),
                ));
            };
            let output = once(newer).await?;
            let freshness = matches!(&output, ResolveOutput::Media(media) if media.incomplete)
                .then_some(freshness);
            Ok(into_plugin_resolved(
                plugin, account_id, output, preference, max_height, freshness,
            ))
        })
    }
}

fn into_plugin_resolved(
    plugin: String,
    account_id: Option<String>,
    output: ResolveOutput,
    preference: Preference,
    max_height: Option<NonZeroU32>,
    freshness: Option<Freshness>,
) -> PluginResolved {
    match output {
        ResolveOutput::Media(media) => {
            let found = choices(&media, preference);
            let preferred = pick_preferred(&found, max_height);
            PluginResolved::Media(Box::new(Resolved {
                plugin,
                account_id,
                media: *media,
                choices: found,
                preferred,
                freshness,
            }))
        }
        ResolveOutput::Redirect(redirect) => PluginResolved::Redirect(redirect),
        ResolveOutput::Entries(entries) => PluginResolved::Entries(entries),
    }
}
