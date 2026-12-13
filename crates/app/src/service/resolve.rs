//! 交给插件解析网页：带上任务请求头里的 Cookie、照设置的代理与画质取向；插件给出不全的媒体或以多为插件过时的种类
//! 失败时，开着自动更新的先换上渠道上的新版再试一次（见 [`Shared::bring_current`]）。

use std::num::NonZeroU32;
use std::sync::Arc;

use hs_m3u8_core::{CancellationToken, Proxy, Url};
use solen_plugin::{Media, PluginError, ResolveOutput, ResolveRequest, Runner};

use super::Shared;
use crate::Error;
use crate::web::{Choice, Freshness, LimitMatch, Preference, choices, match_limit};

/// 一个网页地址解析出的单个媒体及其画质选项。
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// 解析出该结果的插件编号
    pub plugin: String,
    pub media: Media,
    /// 见 [`crate::web::choices`]；没有能下的格式时为空
    pub choices: Vec<Choice>,
    /// 按当前画质取向与上限推荐的默认下标（`choices` 非空时在范围内）
    pub preferred: usize,
    /// 所有标明分辨率的视频候选均高于设定画质上限时为该上限像素；其余为 None
    pub exceeded_limit: Option<u32>,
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

/// 以多为插件过时的种类失败：解析失败（`other`）、进程异常退出或回应不合协议。
pub(super) fn outdated(error: &PluginError) -> bool {
    matches!(error, PluginError::Other(_) | PluginError::Crashed(_))
}

impl Shared {
    /// 经插件 `plugin` 的进程管理器 `runner` 解析网页地址 `url`（带上请求头 `headers` 里的 Cookie，发往网页所在的可
    /// 注册域名），返回媒体格式选项、重定向目标或播放列表条目。Cookie 的请求头不合要求时报 [`Error::InvalidInput`]。
    pub(super) fn resolving(
        self: &Arc<Self>,
        plugin: &str,
        runner: Arc<Runner>,
        url: Url,
        headers: &[(String, String)],
        cancel: CancellationToken,
    ) -> Result<impl Future<Output = Result<PluginResolved, PluginError>> + Send + use<>, Error>
    {
        let cookies: Vec<(String, String)> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .cloned()
            .collect();
        for (name, value) in &cookies {
            hs_m3u8_core::check_option_header(name, value).map_err(Error::InvalidInput)?;
        }
        super::web_task::check_headers(&cookies)?;
        let settings = self.settings()?;
        let (proxy, preference, max_height) =
            (settings.proxy, settings.web_preference, settings.max_height);
        let request = ResolveRequest {
            cookies: super::web_task::cookies(&url, &cookies),
            url,
            expected_id: None,
        };
        let (shared, plugin) = (self.clone(), plugin.to_owned());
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
                    shared.plugins.ensure_runtimes().await?;
                    runner
                        .resolve(&request, proxy_url.as_ref(), &cancel)
                        .await
                        .inspect_err(|error| {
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
                        plugin, output, preference, max_height, None,
                    ));
                }
            };
            let (newer, freshness) = shared.bring_current(&plugin, &runner).await;
            let Some(newer) = newer else {
                let output = ResolveOutput::Media(media);
                return Ok(into_plugin_resolved(
                    plugin,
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
                plugin, output, preference, max_height, freshness,
            ))
        })
    }
}

fn into_plugin_resolved(
    plugin: String,
    output: ResolveOutput,
    preference: Preference,
    max_height: Option<NonZeroU32>,
    freshness: Option<Freshness>,
) -> PluginResolved {
    match output {
        ResolveOutput::Media(media) => {
            let found = choices(&media, preference);
            let (preferred, exceeded_limit) = match match_limit(&found, max_height) {
                LimitMatch::Unbounded => (0, None),
                LimitMatch::Within(index) => (index, None),
                LimitMatch::Exceeded(limit) => {
                    let lowest = found
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.video.is_some())
                        .min_by_key(|(_, c)| c.short_side().unwrap_or(u32::MAX))
                        .map_or(0, |(index, _)| index);
                    (lowest, Some(limit))
                }
            };
            PluginResolved::Media(Box::new(Resolved {
                plugin,
                media: *media,
                choices: found,
                preferred,
                exceeded_limit,
                freshness,
            }))
        }
        ResolveOutput::Redirect(redirect) => PluginResolved::Redirect(redirect),
        ResolveOutput::Entries(entries) => PluginResolved::Entries(entries),
    }
}
