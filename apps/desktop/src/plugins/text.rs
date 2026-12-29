//! 插件页文案、类型筛选与元信息格式化辅助，不认识任何特定插件。

use std::collections::BTreeSet;

use hs_m3u8_core::Url;
use solen_app::PluginSource;
use solen_app::plugin::{ClaimRule, HostPattern, Listing, Op, Permission, ProvidesSpec};

/// 插件功能与接入维度筛选（优先按协议第 3 版 `provides` 契约角色判定，兼容协议第 1 / 2 版 `ops`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    All,
    UrlResolve,
    PlacesStorage,
    ListsSearch,
}

impl Category {
    pub const ALL: [Category; 4] = [
        Category::All,
        Category::UrlResolve,
        Category::PlacesStorage,
        Category::ListsSearch,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::All => tr!("全部", "全部", "All"),
            Category::UrlResolve => tr!("网址解析", "網址解析", "URL parsing"),
            Category::PlacesStorage => tr!("存储与网盘", "儲存與網碟", "Storage"),
            Category::ListsSearch => tr!("列表与搜索", "清單與搜尋", "Lists & search"),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Category::All => "cat-all",
            Category::UrlResolve => "cat-resolve",
            Category::PlacesStorage => "cat-places",
            Category::ListsSearch => "cat-lists-search",
        }
    }

    /// 判断插件（优先看 `provides` 契约声明，回退看协议 1/2 的 `ops`）是否属于当前筛选维度。
    pub fn matches(self, provides: Option<&ProvidesSpec>, ops: &[Op]) -> bool {
        match self {
            Category::All => true,
            Category::UrlResolve => match provides {
                Some(p) => p.claims.is_some(),
                None => {
                    ops.contains(&Op::Resolve)
                        || ops.contains(&Op::ClaimsResolveUrl)
                        || ops.contains(&Op::Download)
                        || ops.contains(&Op::Key)
                        || ops.contains(&Op::Segment)
                }
            },
            Category::PlacesStorage => match provides {
                Some(p) => p.storage.is_some(),
                None => {
                    ops.contains(&Op::StorageRoots)
                        || ops.contains(&Op::StorageList)
                        || ops.contains(&Op::StorageResolve)
                }
            },
            Category::ListsSearch => match provides {
                Some(p) => p.generic.is_some() || p.torrent.is_some() || p.video.is_some(),
                None => {
                    ops.contains(&Op::Browse)
                        || ops.contains(&Op::Search)
                        || ops.contains(&Op::GenericList)
                        || ops.contains(&Op::GenericSearch)
                }
            },
        }
    }
}

/// 按 `provides` 契约角色（或旧版 `ops`）汇总面向用户的能力与接入位置说明（去重保序，隐藏底层 RPC 动词）。
pub fn capabilities_summary(provides: Option<&ProvidesSpec>, ops: &[Op]) -> String {
    let mut labels: Vec<&'static str> = Vec::new();
    let mut push = |label: &'static str| {
        if !labels.contains(&label) {
            labels.push(label);
        }
    };
    if let Some(p) = provides {
        if p.video.is_some() {
            push(tr!("影视数据源", "影視資料源", "Video source"));
        }
        if p.storage.is_some() {
            push(tr!(
                "浏览 · 存储目录",
                "瀏覽 · 儲存目錄",
                "Browse · Storage"
            ));
        }
        if let Some(g) = &p.generic {
            match (!g.lists.is_empty(), g.search.is_some()) {
                (true, true) => push(tr!(
                    "浏览列表 · 统一搜索",
                    "瀏覽清單 · 統一搜尋",
                    "Browse lists · Search"
                )),
                (true, false) => push(tr!("浏览 · 通用列表", "瀏覽 · 通用清單", "Browse · Lists")),
                (false, true) => push(tr!("浏览 · 在线搜索", "瀏覽 · 線上搜尋", "Browse · Search")),
                (false, false) => push(tr!("通用数据源", "通用資料源", "Generic source")),
            }
        }
        if p.torrent.is_some() {
            push(tr!("种子搜索", "種子搜尋", "Torrent search"));
        }
        if p.claims.is_some() {
            push(tr!("网址解析", "網址解析", "URL parsing"));
        }
        if p.postprocess.is_some() {
            push(tr!("媒体后处理", "媒體後處理", "Media post-processing"));
        }
        if p.cloud.is_some() {
            push(tr!("云离线", "雲離線", "Cloud offload"));
        }
        if ops.contains(&Op::Login) {
            push(tr!("账号登录", "帳號登入", "Account sign-in"));
        }
    } else {
        for op in ops {
            match op {
                Op::Resolve | Op::ClaimsResolveUrl => {
                    push(tr!("网址解析", "網址解析", "URL parsing"))
                }
                Op::Download | Op::Key | Op::Segment => {
                    push(tr!("自定义传输", "自訂傳輸", "Custom transfer"))
                }
                Op::Login => push(tr!("账号登录", "帳號登入", "Account sign-in")),
                Op::Browse | Op::GenericList => push(tr!("分步浏览", "分步瀏覽", "Guided browse")),
                Op::StorageRoots | Op::StorageList | Op::StorageResolve => push(tr!(
                    "浏览 · 存储目录",
                    "瀏覽 · 儲存目錄",
                    "Browse · Storage"
                )),
                Op::Search | Op::GenericSearch => push(tr!("搜索", "搜尋", "Search")),
                Op::PostprocessRun => {
                    push(tr!("媒体后处理", "媒體後處理", "Media post-processing"))
                }
                Op::VideoCategories
                | Op::VideoSearch
                | Op::VideoBrowse
                | Op::VideoDetail
                | Op::VideoResolve
                | Op::VideoValidateInstance => {
                    push(tr!("影视数据源", "影視資料源", "Video source"))
                }
                Op::TorrentSearch | Op::TorrentFiles | Op::TorrentValidateInstance => {
                    push(tr!("种子搜索", "種子搜尋", "Torrent search"))
                }
                Op::CloudOffload
                | Op::CloudPoll
                | Op::CloudFiles
                | Op::CloudLink
                | Op::CloudCleanup => push(tr!("云离线", "雲離線", "Cloud offload")),
                Op::Claim | Op::Options | Op::Logout | Op::Cleanup => {}
            }
        }
    }
    if labels.is_empty() {
        "—".to_owned()
    } else {
        labels.join(" · ")
    }
}

/// 权限简称（用于四格读数与列表摘要）。
pub fn permission_name(permission: Permission) -> &'static str {
    match permission {
        Permission::BrowserCookies => tr!(
            "读取浏览器登录信息",
            "讀取瀏覽器登入資訊",
            "Read browser sign-in data"
        ),
        Permission::AnyHost => tr!("匹配任意主机", "匹配任意主機", "Match any host"),
    }
}

/// 权限详细说明（用于安装与更新确认面板）。
pub fn permission_detail(permission: Permission) -> &'static str {
    match permission {
        Permission::BrowserCookies => {
            tr!(
                "读取本机浏览器的登录信息（需访问浏览器数据与钥匙串，此插件不隔离）",
                "讀取本機瀏覽器的登入資訊（需訪問瀏覽器資料與鑰匙圈，此外掛不隔離）",
                "Read browser sign-in data, including browser files and keychain access. This disables the sandbox."
            )
        }
        Permission::AnyHost => tr!(
            "允许按正则匹配不限主机的网址",
            "允許按正則匹配不限主機的網址",
            "Match URLs on any host using regular expressions"
        ),
    }
}

/// 四格读数里的权限汇总：未声明时为「无」。
pub fn permissions_summary(permissions: &[Permission]) -> String {
    if permissions.is_empty() {
        tr!("无", "無", "None").to_owned()
    } else {
        permissions
            .iter()
            .map(|p| permission_name(*p))
            .collect::<Vec<_>>()
            .join(tr!("、", "、", ", "))
    }
}

/// 来源展示文案。
pub fn source_label(source: &PluginSource) -> String {
    match source {
        PluginSource::Repo { repository, .. } => tr_format!(
            "插件仓库 {repository}",
            "外掛儲存庫 {repository}",
            "Repository {repository}"
        ),
        PluginSource::GitHub {
            repository,
            tag,
            path,
        } => {
            if path.is_empty() {
                format!("GitHub {repository}@{tag}")
            } else {
                tr_format!(
                    "GitHub {repository}@{tag}（{path}）",
                    "GitHub {repository}@{tag}（{path}）",
                    "GitHub {repository}@{tag} ({path})"
                )
            }
        }
        PluginSource::Local { dir } => tr_format!(
            "本地目录 {}",
            "本地目錄 {}",
            "Local folder {}",
            dir.display()
        ),
    }
}

/// 渠道展示名：常见渠道译为书面中文，其余原样显示。
pub fn channel_label(channel: &str) -> String {
    match channel {
        "stable" => tr!("稳定版", "穩定版", "Stable").to_owned(),
        "nightly" => tr!("每夜版", "每夜版", "Nightly").to_owned(),
        other => other.to_owned(),
    }
}

/// 提交哈希缩写（前 7 个 ASCII 字符）。
pub fn short_commit(commit: &str) -> &str {
    let end = commit
        .char_indices()
        .nth(7)
        .map_or(commit.len(), |(idx, _)| idx);
    &commit[..end]
}

/// Unix 秒日期格式化（0 或超范围返回「—」）。
pub fn updated_label(seconds: i64) -> String {
    if seconds <= 0 {
        return "—".to_owned();
    }
    crate::clock::local(seconds, "%Y-%m-%d").unwrap_or_else(|| "—".to_owned())
}

/// RFC 2606 内部保留虚拟认领域名后缀（如 `gallery.solen.invalid`），仅用于插件内部路由，不向用户展示。
const INTERNAL_HOST_SUFFIX: &str = ".solen.invalid";

/// 主机名或主机模式是否属于内部保留虚拟域名（不区分大小写）。
pub fn is_internal_host(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    let bare = trimmed.strip_prefix("*.").unwrap_or(trimmed);
    bare.eq_ignore_ascii_case("solen.invalid")
        || bare.to_ascii_lowercase().ends_with(INTERNAL_HOST_SUFFIX)
}

/// 主机模式是否属于内部保留虚拟域名。
pub fn is_internal_pattern(pattern: &HostPattern) -> bool {
    is_internal_host(&pattern.as_pattern_str())
}

/// 过滤掉内部保留虚拟域名，仅保留面向用户展示的真实站点主机模式。
pub fn visible_hosts(hosts: &[HostPattern]) -> Vec<HostPattern> {
    hosts
        .iter()
        .filter(|host| !is_internal_pattern(host))
        .cloned()
        .collect()
}

/// 从仓库索引条目提取支持的主机模式列表（排除 DRM 拒绝规则与内部虚拟域名，去重保序）以及是否含 `any_host`。
pub fn listing_hosts(listing: &Listing) -> (Vec<HostPattern>, bool) {
    claims_hosts(&listing.claims)
}

/// 从认领规则提取支持的主机模式列表（排除 DRM 拒绝规则与内部虚拟域名，去重保序）以及是否含 `any_host`。
pub fn claims_hosts(claims: &[ClaimRule]) -> (Vec<HostPattern>, bool) {
    let mut hosts = Vec::new();
    let mut seen = BTreeSet::new();
    let mut any_host = false;
    for rule in claims {
        if rule.refuse.is_some() {
            continue;
        }
        if rule.any_host {
            any_host = true;
        }
        for host in &rule.hosts {
            if is_internal_pattern(host) {
                continue;
            }
            if seen.insert(host.clone()) {
                hosts.push(host.clone());
            }
        }
    }
    (hosts, any_host)
}

/// 列表行上的「支持网站数量」简短描述。
pub fn hosts_summary(count: usize, any_host: bool) -> Option<String> {
    match (count, any_host) {
        (0, false) => None,
        (0, true) => Some(
            tr!(
                "支持匹配规则的任意网站",
                "支援匹配規則的任意網站",
                "Matches URL patterns on any site"
            )
            .to_owned(),
        ),
        (n, false) => Some(tr_format!(
            "支持 {n} 个网站",
            "支援 {n} 個網站",
            "Sites · {n}"
        )),
        (n, true) => Some(tr_format!(
            "支持 {n} 个网站及任意主机规则",
            "支援 {n} 個網站及任意主機規則",
            "Sites · {n} plus any-host rules"
        )),
    }
}

/// 判定搜索框输入是否为一条可用于「按网址查找插件」的 http(s) 网址。
pub fn parse_search_url(query: &str) -> Option<Url> {
    let trimmed = query.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    url.host_str().filter(|host| !host.is_empty())?;
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_url_requires_http_scheme_and_host() {
        assert!(parse_search_url("https://example.com/v/1").is_some());
        assert!(parse_search_url("  http://sub.example.org/watch  ").is_some());
        assert!(parse_search_url("example.com").is_none());
        assert!(parse_search_url("ftp://example.com/file").is_none());
        assert!(parse_search_url("https://").is_none());
    }

    #[test]
    fn category_matches_provides_and_legacy_ops() {
        use solen_app::plugin::{
            ClaimsContractSpec, GenericContractSpec, GenericListEntry, GenericSearchSpec,
            StorageContractSpec,
        };

        assert!(Category::All.matches(None, &[]));
        assert!(Category::UrlResolve.matches(None, &[Op::Resolve]));
        assert!(Category::UrlResolve.matches(None, &[Op::Key]));
        assert!(!Category::PlacesStorage.matches(None, &[Op::Resolve]));
        assert!(Category::ListsSearch.matches(None, &[Op::Search]));
        assert!(Category::ListsSearch.matches(None, &[Op::Browse]));

        let storage_provides = ProvidesSpec {
            claims: Some(ClaimsContractSpec {
                version: 1,
                hosts: vec![HostPattern::parse("drive.example.com").unwrap()],
                patterns: Vec::new(),
                any_host: false,
                refuse: None,
                ask: false,
            }),
            storage: Some(StorageContractSpec {
                version: 1,
                accounts: true,
            }),
            ..ProvidesSpec::default()
        };
        assert!(Category::PlacesStorage.matches(Some(&storage_provides), &[]));
        assert!(Category::UrlResolve.matches(Some(&storage_provides), &[]));
        assert!(!Category::ListsSearch.matches(Some(&storage_provides), &[]));

        let generic_provides = ProvidesSpec {
            generic: Some(GenericContractSpec {
                version: 1,
                search: Some(GenericSearchSpec::default()),
                lists: vec![GenericListEntry {
                    id: "starred".to_owned(),
                    title: "星标".to_owned(),
                    title_i18n: Default::default(),
                    requires_account: false,
                }],
            }),
            ..ProvidesSpec::default()
        };
        assert!(!Category::PlacesStorage.matches(Some(&generic_provides), &[]));
        assert!(Category::ListsSearch.matches(Some(&generic_provides), &[]));
    }

    #[test]
    fn capabilities_and_commit_formatting_are_clean() {
        use solen_app::plugin::StorageContractSpec;

        assert_eq!(
            capabilities_summary(
                None,
                &[
                    Op::Resolve,
                    Op::Claim,
                    Op::Download,
                    Op::Key,
                    Op::Options,
                    Op::Login,
                    Op::Logout,
                    Op::Browse,
                    Op::Cleanup,
                ],
            ),
            "网址解析 · 自定义传输 · 账号登录 · 分步浏览"
        );
        let storage_provides = ProvidesSpec {
            storage: Some(StorageContractSpec {
                version: 1,
                accounts: true,
            }),
            ..ProvidesSpec::default()
        };
        assert_eq!(
            capabilities_summary(Some(&storage_provides), &[Op::Login]),
            "浏览 · 存储目录 · 账号登录"
        );
        assert_eq!(short_commit("abcdef1234567890"), "abcdef1");
        assert_eq!(short_commit("abc"), "abc");
    }

    #[test]
    fn internal_solen_invalid_hosts_are_filtered_from_display() {
        assert!(is_internal_host("gallery.solen.invalid"));
        assert!(is_internal_host("TELEGRAM.SOLEN.INVALID"));
        assert!(is_internal_host("*.solen.invalid"));
        assert!(is_internal_host("solen.invalid"));
        assert!(!is_internal_host("example.com"));
        assert!(!is_internal_host("solen.invalid.example.com"));

        let rule = ClaimRule {
            hosts: vec![
                HostPattern::parse("gallery.solen.invalid").unwrap(),
                HostPattern::parse("*.solen.invalid").unwrap(),
                HostPattern::parse("example.com").unwrap(),
                HostPattern::parse("*.example.org").unwrap(),
            ],
            any_host: false,
            pattern: None,
            ask: false,
            refuse: None,
        };
        let (hosts, any_host) = claims_hosts(std::slice::from_ref(&rule));
        assert!(!any_host);
        assert_eq!(
            hosts
                .iter()
                .map(HostPattern::as_pattern_str)
                .collect::<Vec<_>>(),
            ["example.com", "*.example.org"]
        );
        assert_eq!(visible_hosts(&rule.hosts), hosts);
    }
}
