//! 应用自己的更新：查 GitHub 上最新的 Release，下载本平台的安装包（经设置里的代理，能续传），用编进应用的 minisign 公钥
//! 验它的签名，再装上：macOS 先把新的 .app 换到旧的位置，退出后打开它；Windows 退出后静默运行安装程序，装完（或没装上
//! 时）重新打开应用。退出之后的事由 [`Restart`] 起的进程做，没做成的写进结果文件，下次启动时由 [`take_failure`] 读出。
//! Linux 的 .deb 要 root 才能装，只提示去下载页。
//!
//! 签名的可信注释为 `solen <版本> <文件名>`（发版时写入，见 .github/workflows/release.yml），逐字核对：别的版本或别的
//! 文件的有效签名不能拿来冒充。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use hs_m3u8_core::{Engine, Proxy, Source, Url};
use serde::Deserialize;

use crate::Error;

/// GitHub 官方最新 Release REST API 端点（回退权威源）。
pub const OFFICIAL_GITHUB_LATEST: &str =
    "https://api.github.com/repos/solen-app/solen/releases/latest";
/// 官网最新稳定版元数据端点（优先源，支持 ETag 条件请求）。
pub const OFFICIAL_SITE_RELEASE: &str = "https://solenapp.org/release.json";
/// 官网匿名只读休眠 WebSocket 实时更新广播端点。
pub const OFFICIAL_LIVE_WS: &str = "wss://solenapp.org/updates/live";
/// 官网安装包与 `.minisig` 边缘镜像前缀。
pub const OFFICIAL_MIRROR_DL_BASE: &str = "https://solenapp.org/dl/";

const OFFICIAL_RELEASE_TAG_BASE: &str = "https://github.com/solen-app/solen/releases/tag/";
const OFFICIAL_RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/solen-app/solen/releases/download/";

/// 查最新的 Release 时响应体最多多少字节：GitHub 的 Release 说明连同各附件的信息远小于它。
const RELEASE_LIMIT: u64 = 1 << 20;
/// 签名文件最多多少字节：minisign 的签名约 300 字节。
const SIGNATURE_LIMIT: u64 = 4 << 10;
/// 读安装包验签时每次读多少字节。
const READ_CHUNK: usize = 1 << 20;
/// 元数据条件检查请求超时。
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// 边缘镜像拉取 `.minisig` 超时，超时后立即回退 GitHub 直链。
const MIRROR_SIGNATURE_TIMEOUT: Duration = Duration::from_secs(12);

/// 程序旁标记安装来源的文件名（纯文本，第一行有效内容为来源名，如 `scoop`、`portable`、`deb`、`rpm`）。
/// 存在该文件时禁用应用内原地覆盖更新，改为按来源给出对应的升级方式。
pub const MANAGED_BY_FILE: &str = ".solen-managed-by";
/// 读取 `.solen-managed-by` 时的字节上限，防止意外大文件被读入内存。
const MANAGED_BY_LIMIT: usize = 256;

/// 外部包管理器或便携分发来源：由其管理安装与升级时，应用只提示新版本而不执行原地覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedBy {
    Scoop,
    Portable,
    Homebrew,
    Deb,
    Rpm,
    Flatpak,
    Unknown,
    Other(String),
}

impl ManagedBy {
    /// 从 `.solen-managed-by` 文件文本解析安装来源；先剥离可能存在的 UTF-8 BOM，忽略空行与 `#` 注释行，取首条有效值。
    pub fn parse(text: &str) -> Option<ManagedBy> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))?;
        let cleaned: String = line
            .chars()
            .filter(|ch| !ch.is_control())
            .take(64)
            .collect();
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            return None;
        }
        Some(match cleaned.to_ascii_lowercase().as_str() {
            "scoop" => ManagedBy::Scoop,
            "portable" => ManagedBy::Portable,
            "homebrew" | "brew" => ManagedBy::Homebrew,
            "deb" | "apt" => ManagedBy::Deb,
            "rpm" | "dnf" => ManagedBy::Rpm,
            "flatpak" => ManagedBy::Flatpak,
            _ => ManagedBy::Other(cleaned.to_owned()),
        })
    }

    /// 面向协议与日志的规范来源标识。
    pub fn id(&self) -> &str {
        match self {
            ManagedBy::Scoop => "scoop",
            ManagedBy::Portable => "portable",
            ManagedBy::Homebrew => "homebrew",
            ManagedBy::Deb => "deb",
            ManagedBy::Rpm => "rpm",
            ManagedBy::Flatpak => "flatpak",
            ManagedBy::Unknown => "unknown",
            ManagedBy::Other(name) => name.as_str(),
        }
    }

    /// 面向界面的来源名称。
    pub fn label(&self) -> &str {
        match self {
            ManagedBy::Scoop => "Scoop",
            ManagedBy::Portable => "便携版",
            ManagedBy::Homebrew => "Homebrew",
            ManagedBy::Deb => ".deb 软件包",
            ManagedBy::Rpm => ".rpm 软件包",
            ManagedBy::Flatpak => "Flatpak",
            ManagedBy::Unknown => "外部包管理器",
            ManagedBy::Other(name) => name.as_str(),
        }
    }

    /// 可一键复制的包管理器升级命令；便携版或未知来源返回 `None`。
    pub fn upgrade_command(&self) -> Option<&'static str> {
        match self {
            ManagedBy::Scoop => Some("scoop update solen"),
            ManagedBy::Homebrew => Some("brew upgrade --cask solen"),
            ManagedBy::Flatpak => Some("flatpak update org.solenapp.Solen"),
            ManagedBy::Portable
            | ManagedBy::Deb
            | ManagedBy::Rpm
            | ManagedBy::Unknown
            | ManagedBy::Other(_) => None,
        }
    }

    /// 面向用户的升级说明。
    pub fn hint(&self) -> String {
        match self {
            ManagedBy::Scoop => {
                "由 Scoop 安装，请运行 scoop update solen 升级（已禁用应用内覆盖安装）".to_owned()
            }
            ManagedBy::Portable => {
                "当前为便携版，请前往下载页下载新版压缩包替换程序文件（保留 data 目录）".to_owned()
            }
            ManagedBy::Homebrew => {
                "由 Homebrew 管理，请运行 brew upgrade --cask solen 升级".to_owned()
            }
            ManagedBy::Deb => {
                "由系统 .deb 软件包安装，请下载新版软件包或通过系统包管理器升级".to_owned()
            }
            ManagedBy::Rpm => {
                "由系统 .rpm 软件包安装，请下载新版软件包或通过系统包管理器升级".to_owned()
            }
            ManagedBy::Flatpak => {
                "由 Flatpak 安装，请运行 flatpak update org.solenapp.Solen 或安装新版 .flatpak 包升级".to_owned()
            }
            ManagedBy::Unknown => "请通过安装来源更新".to_owned(),
            ManagedBy::Other(name) => {
                format!("由 {name} 管理安装与升级，请通过该渠道更新（已禁用应用内覆盖安装）")
            }
        }
    }
}

/// 检查当前可执行文件所在目录是否带有 [`.solen-managed-by`](MANAGED_BY_FILE) 标记，
/// 或在 Linux Flatpak 沙盒（`/.flatpak-info`）内运行。
pub fn detect_managed_by() -> Option<ManagedBy> {
    if cfg!(target_os = "linux") && Path::new("/.flatpak-info").is_file() {
        return Some(ManagedBy::Flatpak);
    }
    let exe = std::env::current_exe().ok()?;
    detect_managed_by_for_exe(&exe)
}

/// 按可执行文件路径查找 `.solen-managed-by` 标记（Linux 支持 `/usr/bin/solen` 对应的 `../lib/solen/.solen-managed-by`）。
pub fn detect_managed_by_for_exe(exe: &Path) -> Option<ManagedBy> {
    if let Some(found) = detect_managed_by_in(exe.parent()) {
        return Some(found);
    }
    if cfg!(target_os = "linux")
        && let (Some(dir), Some(name)) = (exe.parent(), exe.file_name())
    {
        return detect_managed_by_in(Some(&dir.join("../lib").join(name)));
    }
    None
}

/// 判断 `dir` 是否为 macOS `.app/Contents/MacOS` 目录结构。
fn is_macos_app_macos_dir(dir: &Path) -> bool {
    let Some(contents) = dir
        .file_name()
        .filter(|name| *name == "MacOS")
        .and_then(|_| dir.parent())
    else {
        return false;
    };
    contents
        .file_name()
        .filter(|name| *name == "Contents")
        .and_then(|_| contents.parent())
        .and_then(|bundle| bundle.extension())
        .is_some_and(|ext| ext == "app")
}

fn read_marker(file: std::fs::File) -> std::io::Result<Option<ManagedBy>> {
    use std::io::Read as _;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MANAGED_BY_LIMIT as u64).read_to_end(&mut bytes)?;
    Ok(ManagedBy::parse(&String::from_utf8_lossy(&bytes)))
}

/// 在给定可执行文件目录 `exe_dir`（以及 macOS `*.app/Contents/MacOS` 对应的 `../Resources`）查找 `.solen-managed-by` 标记。
///
/// 标记文件不存在时返回 `None`；存在但无法读取或内容无效时保守返回外部管理占位，
/// 避免标记损坏时意外执行原地覆盖安装。
pub fn detect_managed_by_in(exe_dir: Option<&Path>) -> Option<ManagedBy> {
    let dir = exe_dir?;
    let mut candidates = vec![dir.join(MANAGED_BY_FILE)];
    if cfg!(target_os = "macos") && is_macos_app_macos_dir(dir) {
        candidates.push(dir.join("../Resources").join(MANAGED_BY_FILE));
    }
    for path in candidates {
        let marker = match crate::file::open_no_follow(&path) {
            Ok(file) => read_marker(file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
        };
        return Some(match marker {
            Ok(Some(source)) => source,
            Ok(None) | Err(_) => ManagedBy::Unknown,
        });
    }
    None
}

/// 更新从哪里查、用哪个公钥验、下载到哪。
#[derive(Debug, Clone)]
pub struct UpdateFeed {
    /// GitHub REST API 的最新 Release（`https://api.github.com/repos/<所有者>/<仓库>/releases/latest`）
    pub latest: Url,
    /// 官网 `release.json` 元数据地址（支持 ETag 条件请求，优先访问、失败自动回退 `latest`）
    pub site_release: Option<Url>,
    /// 官网只读休眠 WebSocket 实时广播地址（如 `wss://solenapp.org/updates/live`）
    pub live_ws: Option<Url>,
    /// 官网边缘镜像下载基址（如 `https://solenapp.org/dl/`），下载安装包与 `.minisig` 优先尝试、失败自动回退 GitHub 直链
    pub mirror_dl_base: Option<Url>,
    /// minisign 公钥（公钥文件的第二行，base64）
    pub public_key: String,
    /// 下载的安装包与 macOS 挂载磁盘映像的目录，每次启动时清掉（[`sweep`]）；退出后没装上的原因写在它旁边的
    /// `<目录名>.failed`（[`take_failure`]）
    pub dir: PathBuf,
    /// 外部安装来源标记（见 [`detect_managed_by`]）；为 `Some` 时允许检查更新，禁止下载和原地覆盖安装
    pub managed_by: Option<ManagedBy>,
}

impl UpdateFeed {
    /// 构造官方更新源（官网实时广播 + 官网 ETag 条件检查 + 官网 `/dl/` 边缘加速 + GitHub Releases 权威回退）。
    pub fn official(public_key: String, dir: PathBuf, managed_by: Option<ManagedBy>) -> Self {
        UpdateFeed {
            latest: Url::parse(OFFICIAL_GITHUB_LATEST).expect("写死的官方 GitHub 地址有效"),
            site_release: Some(
                Url::parse(OFFICIAL_SITE_RELEASE).expect("写死的官网 release.json 地址有效"),
            ),
            live_ws: Some(Url::parse(OFFICIAL_LIVE_WS).expect("写死的官网实时广播地址有效")),
            mirror_dl_base: Some(
                Url::parse(OFFICIAL_MIRROR_DL_BASE).expect("写死的官网边缘下载前缀有效"),
            ),
            public_key,
            dir,
            managed_by,
        }
    }

    /// 构造仅查单一 GitHub REST API 地址的更新源（用于调试或本地端到端测试）。
    pub fn github_only(
        latest: Url,
        public_key: String,
        dir: PathBuf,
        managed_by: Option<ManagedBy>,
    ) -> Self {
        UpdateFeed {
            latest,
            site_release: None,
            live_ws: None,
            mirror_dl_base: None,
            public_key,
            dir,
            managed_by,
        }
    }
}

/// 带 ETag 条件检查的更新结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// 服务端返回 HTTP 304 Not Modified，元数据和本地已核验状态一致。
    NotModified { etag: Option<String> },
    /// 完成一次完整元数据核验；`release` 为 `None` 表示当前已是最新或更高版本。
    Checked {
        release: Option<Box<Release>>,
        etag: Option<String>,
    },
}

/// 版本号 `主.次.修订`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// 读 `主.次.修订`（各为十进制数）；别的写法（含预发布、构建号）为 None。
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse::<u64>().ok())
                .flatten()
        });
        let version = Version {
            major: parts.next()??,
            minor: parts.next()??,
            patch: parts.next()??,
        };
        parts.next().is_none().then_some(version)
    }

    /// 本应用的版本。
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("工作区的版本号是 主.次.修订")
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// 比本应用新的 Release。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Release 的网页（更新内容在这里）
    pub page: Url,
    /// 本平台的安装包；None 时本平台不能自动装（Linux），到网页下载
    pub package: Option<Package>,
}

/// Release 里本平台的安装包与它的签名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// 文件名，如 `Solen_0.6.0_aarch64.dmg`
    pub name: String,
    /// 官方 GitHub Releases 权威下载地址（边缘镜像不可用或验签失败时的必选回退）
    pub url: Url,
    /// 官方 GitHub Releases 权威 `.minisig` 下载地址
    pub signature: Url,
    /// 官网边缘镜像下载地址（如 `https://solenapp.org/dl/Solen_0.7.9_aarch64.dmg`），优先尝试
    pub mirror_url: Option<Url>,
    /// 官网边缘镜像 `.minisig` 下载地址，优先尝试
    pub mirror_signature: Option<Url>,
    /// 字节数
    pub size: u64,
}

/// 按目标平台与架构返回可自动安装的官方安装包文件名前后缀（macOS `.dmg` 为 cargo-packager 的 `product-name`，
/// Windows 为 Inno Setup 产出的 `solen_<版本>_<x64|arm64>-setup.exe`）；Linux 系统包由外部包管理器或下载页安装，返回 `None`。
pub(crate) const fn package_shape_for(
    os: &str,
    arch: &str,
) -> Option<(&'static str, &'static str)> {
    match (os.as_bytes(), arch.as_bytes()) {
        (b"macos", b"aarch64") => Some(("Solen_", "_aarch64.dmg")),
        (b"windows", b"x86_64") => Some(("solen_", "_x64-setup.exe")),
        (b"windows", b"aarch64") => Some(("solen_", "_arm64-setup.exe")),
        _ => None,
    }
}

/// 本平台的安装包的文件名在版本号前后的部分；None 为本平台不能自动装。
const PACKAGE_SHAPE: Option<(&str, &str)> =
    package_shape_for(std::env::consts::OS, std::env::consts::ARCH);

/// 按目标平台与架构返回官网 `release.json` / 实时广播帧 `files` 映射中的键名；不支持自动更新的平台为 None。
/// 当官网快照尚未包含某架构键（如 `windows-arm64`）时，解析失败会自动回退至 GitHub Releases API 精确匹配安装包。
pub(crate) const fn package_platform_key_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os.as_bytes(), arch.as_bytes()) {
        (b"macos", b"aarch64") => Some("macos"),
        (b"windows", b"x86_64") => Some("windows"),
        (b"windows", b"aarch64") => Some("windows-arm64"),
        _ => None,
    }
}

/// 本平台在官网 `release.json` / 实时广播帧 `files` 映射中的键名；不支持自动更新的平台为 None。
const PACKAGE_PLATFORM_KEY: Option<&str> =
    package_platform_key_for(std::env::consts::OS, std::env::consts::ARCH);

/// 官网 `release.json` 及 `wss://solenapp.org/updates/live` 广播帧结构。
#[derive(Deserialize)]
struct SiteSnapshot {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    version: String,
    files: HashMap<String, SiteFile>,
}

#[derive(Deserialize)]
struct SiteFile {
    name: String,
    bytes: u64,
}

/// GitHub REST API 的 Release，只取用到的字段。
#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// 读 Release 里的地址；认不出时报 [`Error::Update`]。
fn url_of(text: &str) -> Result<Url, Error> {
    Url::parse(text)
        .map_err(|error| Error::Update(format!("最新版本的信息里的地址认不出：{text}（{error}）")))
}

/// 按镜像基址与精确资产文件名拼接边缘镜像地址。
fn mirror_asset_url(base: Option<&Url>, asset_name: &str) -> Option<Url> {
    let base = base?;
    let mut joined = base.clone();
    if !joined.path().ends_with('/') {
        let with_slash = format!("{}/", joined.path());
        joined.set_path(&with_slash);
    }
    joined.join(asset_name).ok()
}

/// 构造用于元数据条件请求的受控 `reqwest::Client`（禁止跨源重定向，完整复用系统/手动代理）。
fn build_check_client(proxy: &Proxy) -> Result<reqwest::Client, Error> {
    let mut builder = reqwest::Client::builder()
        .timeout(CHECK_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Solen");
    match proxy {
        Proxy::Direct => {
            builder = builder.no_proxy();
        }
        Proxy::System => {
            let system = hs_m3u8_core::system_proxy()
                .map_err(|error| Error::Update(format!("读取系统代理失败：{error}")))?;
            builder = match system {
                Some(system) => builder.proxy(reqwest::Proxy::custom(move |url| {
                    system.proxy_for(url).cloned()
                })),
                None => builder.no_proxy(),
            };
        }
        Proxy::Url(url) => {
            let p = reqwest::Proxy::all(url.as_str())
                .map_err(|error| Error::Update(format!("代理配置无效：{error}")))?;
            builder = builder.proxy(p);
        }
    }
    builder
        .build()
        .map_err(|error| Error::Update(format!("初始化更新客户端失败：{error}")))
}

/// 受限字节流读取 HTTP 响应体，防止超限响应占用内存。
async fn read_limited_response(mut resp: reqwest::Response, limit: u64) -> Result<Vec<u8>, Error> {
    if resp.content_length().is_some_and(|len| len > limit) {
        return Err(Error::Update("更新元数据响应超过大小上限".to_owned()));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| Error::Update(format!("读取更新元数据失败：{error}")))?
    {
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > limit {
            return Err(Error::Update("更新元数据响应超过大小上限".to_owned()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// 查 `feed` 上最新的 Release，经代理 `proxy`；不比 `current` 新时为 None。
pub(crate) async fn check(
    engine: &Engine,
    feed: &UpdateFeed,
    proxy: &Proxy,
    current: Version,
) -> Result<Option<Release>, Error> {
    match check_conditional(engine, feed, proxy, current, None).await? {
        UpdateCheckOutcome::NotModified { .. } => Ok(None),
        UpdateCheckOutcome::Checked { release, .. } => Ok(release.map(|r| *r)),
    }
}

/// 带 `If-None-Match` (`ETag`) 条件请求的更新检查：优先访问官网 `release.json`（304 零正文），
/// 失败或超时时自动回退至 GitHub Releases REST API。
pub(crate) async fn check_conditional(
    engine: &Engine,
    feed: &UpdateFeed,
    proxy: &Proxy,
    current: Version,
    etag: Option<&str>,
) -> Result<UpdateCheckOutcome, Error> {
    if let Some(site_url) = &feed.site_release
        && let Ok(client) = build_check_client(proxy)
    {
        let mut req = client.get(site_url.as_str());
        if let Some(tag) = etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        if let Ok(resp) = req.send().await {
            let resp_etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                return Ok(UpdateCheckOutcome::NotModified {
                    etag: resp_etag.or_else(|| etag.map(str::to_owned)),
                });
            }
            if resp.status() == reqwest::StatusCode::OK
                && let Ok(body) = read_limited_response(resp, RELEASE_LIMIT).await
                && let Ok(release) = release_of_site_snapshot(
                    &body,
                    current,
                    PACKAGE_SHAPE,
                    PACKAGE_PLATFORM_KEY,
                    feed.mirror_dl_base.as_ref(),
                )
            {
                return Ok(UpdateCheckOutcome::Checked {
                    release: release.map(Box::new),
                    etag: resp_etag,
                });
            }
        }
    }

    // 官网元数据不可用或解析失败时无缝回退 GitHub Releases REST API
    let mut source = Source::new(feed.latest.clone());
    source.http.proxy = proxy.clone();
    source.http.headers = vec![
        (
            "Accept".to_owned(),
            "application/vnd.github+json".to_owned(),
        ),
        ("X-GitHub-Api-Version".to_owned(), "2022-11-28".to_owned()),
    ];
    let fetched = engine
        .fetch(&source, RELEASE_LIMIT)
        .await
        .map_err(Error::UpdateCheck)?;
    let release = release_of(
        &fetched.body,
        current,
        PACKAGE_SHAPE,
        feed.mirror_dl_base.as_ref(),
    )?;
    Ok(UpdateCheckOutcome::Checked {
        release: release.map(Box::new),
        etag: None,
    })
}

/// 解析 `wss://solenapp.org/updates/live` 推送的实时广播帧（要求 `type == "release"`）。
pub(crate) fn release_of_live_frame(
    body: &[u8],
    current: Version,
    mirror_dl_base: Option<&Url>,
) -> Result<Option<Release>, Error> {
    let snapshot: SiteSnapshot = serde_json::from_slice(body)
        .map_err(|error| Error::Update(format!("实时更新帧格式认不出：{error}")))?;
    if snapshot.kind.as_deref() != Some("release") {
        return Err(Error::Update("实时更新帧缺少 release 类型标记".to_owned()));
    }
    release_from_site_snapshot(
        snapshot,
        current,
        PACKAGE_SHAPE,
        PACKAGE_PLATFORM_KEY,
        mirror_dl_base,
    )
}

/// 解析官网 `release.json` 快照（或实时帧），版本 `<= current` 时返回 `Ok(None)`，严格防降级。
fn release_of_site_snapshot(
    body: &[u8],
    current: Version,
    shape: Option<(&str, &str)>,
    platform_key: Option<&str>,
    mirror_dl_base: Option<&Url>,
) -> Result<Option<Release>, Error> {
    let snapshot: SiteSnapshot = serde_json::from_slice(body)
        .map_err(|error| Error::Update(format!("官网版本快照格式认不出：{error}")))?;
    release_from_site_snapshot(snapshot, current, shape, platform_key, mirror_dl_base)
}

fn release_from_site_snapshot(
    snapshot: SiteSnapshot,
    current: Version,
    shape: Option<(&str, &str)>,
    platform_key: Option<&str>,
    mirror_dl_base: Option<&Url>,
) -> Result<Option<Release>, Error> {
    let version = Version::parse(snapshot.version.trim())
        .ok_or_else(|| Error::Update(format!("官网快照的版本号认不出：{}", snapshot.version)))?;
    if version <= current {
        return Ok(None);
    }
    let tag = format!("v{version}");
    let page = url_of(&format!("{OFFICIAL_RELEASE_TAG_BASE}{tag}"))?;
    let package = match (shape, platform_key) {
        (Some((prefix, suffix)), Some(key)) => {
            let expected_name = format!("{prefix}{version}{suffix}");
            let file = snapshot
                .files
                .get(key)
                .ok_or_else(|| Error::Update(format!("官网快照里没有 {key} 平台安装包")))?;
            if file.name != expected_name || file.bytes == 0 {
                return Err(Error::Update(format!(
                    "官网快照里的 {key} 安装包信息异常（{}）",
                    file.name
                )));
            }
            let sig_name = format!("{expected_name}.minisig");
            let official_url = url_of(&format!(
                "{OFFICIAL_RELEASE_DOWNLOAD_BASE}{tag}/{expected_name}"
            ))?;
            let official_sig =
                url_of(&format!("{OFFICIAL_RELEASE_DOWNLOAD_BASE}{tag}/{sig_name}"))?;
            Some(Package {
                name: expected_name.clone(),
                url: official_url,
                signature: official_sig,
                mirror_url: mirror_asset_url(mirror_dl_base, &expected_name),
                mirror_signature: mirror_asset_url(mirror_dl_base, &sig_name),
                size: file.bytes,
            })
        }
        _ => None,
    };
    Ok(Some(Release {
        version,
        page,
        package,
    }))
}

/// 读 GitHub 的 Release（见 [`check`]），本平台的安装包文件名为 `<prefix><版本><suffix>`。
fn release_of(
    body: &[u8],
    current: Version,
    shape: Option<(&str, &str)>,
    mirror_dl_base: Option<&Url>,
) -> Result<Option<Release>, Error> {
    let release: GitHubRelease = serde_json::from_slice(body)
        .map_err(|error| Error::Update(format!("最新版本的信息认不出：{error}")))?;
    if release.draft || release.prerelease {
        return Err(Error::Update(format!(
            "最新版本 {} 是草稿或预发布",
            release.tag_name
        )));
    }
    let version = release
        .tag_name
        .strip_prefix('v')
        .and_then(Version::parse)
        .ok_or_else(|| Error::Update(format!("最新版本的标签认不出：{}", release.tag_name)))?;
    if version <= current {
        return Ok(None);
    }
    let official_prefix = format!("{OFFICIAL_RELEASE_DOWNLOAD_BASE}v{version}/");
    let package = shape
        .map(|(prefix, suffix)| {
            let name = format!("{prefix}{version}{suffix}");
            let signature_name = format!("{name}.minisig");
            let find = |wanted: &str| {
                release
                    .assets
                    .iter()
                    .find(|asset| asset.name == wanted)
                    .ok_or_else(|| Error::Update(format!("{version} 的 Release 里没有 {wanted}")))
            };
            let (asset, signed) = (find(&name)?, find(&signature_name)?);
            let url = url_of(&asset.browser_download_url)?;
            let signature = url_of(&signed.browser_download_url)?;
            // 仅当资产来自官方 solen-app/solen 发布路径时才关联官网边缘镜像
            let is_official = asset.browser_download_url == format!("{official_prefix}{name}");
            let mirror_url = is_official
                .then(|| mirror_asset_url(mirror_dl_base, &name))
                .flatten();
            let mirror_signature = is_official
                .then(|| mirror_asset_url(mirror_dl_base, &signature_name))
                .flatten();
            Ok::<_, Error>(Package {
                name,
                url,
                signature,
                mirror_url,
                mirror_signature,
                size: asset.size,
            })
        })
        .transpose()?;
    Ok(Some(Release {
        version,
        page: url_of(&release.html_url)?,
        package,
    }))
}

/// 从给定地址拉取并校验 `.minisig` 文本的可信注释。
async fn fetch_and_parse_signature(
    engine: &Engine,
    proxy: &Proxy,
    url: &Url,
    version: Version,
    package_name: &str,
) -> Result<minisign_verify::Signature, Error> {
    let mut source = Source::new(url.clone());
    source.http.proxy = proxy.clone();
    let fetched = engine
        .fetch(&source, SIGNATURE_LIMIT)
        .await
        .map_err(|error| Error::Update(format!("取不到 {package_name} 的签名：{error}")))?;
    let text = String::from_utf8(fetched.body)
        .map_err(|_| Error::Update(format!("{package_name} 的签名不是 UTF-8 的文字")))?;
    signed_for(&text, version, package_name)
}

/// 从指定地址拉取并解析 `.minisig` 签名（带可选超时），核对公钥与 `solen <version> <name>` 可信注释。
pub(crate) async fn signature_from(
    engine: &Engine,
    proxy: &Proxy,
    public_key: &str,
    version: Version,
    package_name: &str,
    sig_url: &Url,
    timeout: Option<Duration>,
) -> Result<(minisign_verify::PublicKey, minisign_verify::Signature), Error> {
    let key = minisign_verify::PublicKey::from_base64(public_key)
        .map_err(|error| Error::Update(format!("更新的公钥认不出：{error}")))?;
    let fetch = fetch_and_parse_signature(engine, proxy, sig_url, version, package_name);
    let sig = match timeout {
        Some(limit) => tokio::time::timeout(limit, fetch)
            .await
            .map_err(|_| Error::Update(format!("取不到 {package_name} 的签名：请求超时")))??,
        None => fetch.await?,
    };
    Ok((key, sig))
}

/// 边缘镜像 `.minisig` 拉取超时，供服务层按候选源独立拉取签名时使用。
pub(crate) fn mirror_signature_timeout() -> Duration {
    MIRROR_SIGNATURE_TIMEOUT
}

/// 解出签名并核对可信注释为 `solen <version> <name>`。
fn signed_for(
    text: &str,
    version: Version,
    name: &str,
) -> Result<minisign_verify::Signature, Error> {
    let signature = minisign_verify::Signature::decode(text)
        .map_err(|error| Error::Update(format!("{name} 的签名认不出：{error}")))?;
    let expected = format!("solen {version} {name}");
    if signature.trusted_comment() != expected {
        return Err(Error::Update(format!(
            "{name} 的签名不是这个文件的（签的是「{}」）",
            signature.trusted_comment()
        )));
    }
    Ok(signature)
}

/// 验 `path` 的内容与签名 `signature` 相符（minisign 的 prehashed 签名）；不符或读不了时报 [`Error::Update`]。读整个文件，
/// 在阻塞线程上调用。
pub(crate) fn verify(
    path: &Path,
    key: &minisign_verify::PublicKey,
    signature: &minisign_verify::Signature,
) -> Result<(), Error> {
    use std::io::Read as _;
    let name = path.display();
    let mut verifier = key
        .verify_stream(signature)
        .map_err(|error| Error::Update(format!("{name} 的签名用不了：{error}")))?;
    let mut file = std::fs::File::open(path)
        .map_err(|error| Error::Update(format!("读不了 {name}：{error}")))?;
    let mut buffer = vec![0; READ_CHUNK];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| Error::Update(format!("读不了 {name}：{error}")))?;
        if read == 0 {
            break;
        }
        verifier.update(&buffer[..read]);
    }
    verifier
        .finalize()
        .map_err(|_| Error::Update(format!("{name} 与签名不符：不是发布的那个文件，没有安装")))
}

/// 退出后没装上的原因写在哪个文件。
fn failure_file(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".failed");
    dir.with_file_name(name)
}

/// 记下退出之后没做成的事（下次启动时由 [`take_failure`] 读出）；写不进时为原因。
pub fn record_failure(dir: &Path, reason: &str) -> Result<(), String> {
    let file = failure_file(dir);
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("记不下更新没做成的原因（{reason}）：{error}"))?;
    }
    std::fs::write(&file, reason)
        .map_err(|error| format!("记不下更新没做成的原因（{reason}）：{error}"))
}

/// 读出并删掉上次退出之后更新没做成的原因；没有时为 None。读不了或删不掉时把这一点也写进原因。
pub fn take_failure(dir: &Path) -> Option<String> {
    let file = failure_file(dir);
    let reason = match std::fs::read(&file) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => format!("读不了 {}：{error}", file.display()),
    };
    Some(match std::fs::remove_file(&file) {
        Ok(()) => reason,
        Err(error) => format!("{reason}（{} 删不掉：{error}）", file.display()),
    })
}

/// 装的时候就已换上新版本，重启即用：macOS 为真（.app 已换上）；Windows 为假（运行中的程序换不了，点了重启
/// 退出之后才运行安装程序）。
pub const INSTALLED_BEFORE_RESTART: bool = cfg!(target_os = "macos");

/// 退出之后由它接着做：等本进程退出，macOS 打开换上的新版本，Windows 运行安装程序、装完再打开应用。
pub struct Restart(Command);

impl Restart {
    /// 构造「等本进程退出后重新打开当前应用」的重启指令（供 macOS 授权生效等需重开应用的场景）。
    ///
    /// macOS 下在 `.app` 包内运行时由 `open` 拉起当前 `.app`（使新进程获得最新 TCC 授权）；
    /// 非 `.app` 裸二进制开发态则拉起当前可执行文件，并沿用 `control_port`（若有）。
    pub fn relaunch_current(control_port: Option<u16>) -> Result<Restart, Error> {
        platform::relaunch_current(control_port)
    }

    /// 起等待的进程（独立于本进程，本进程退出后照样运行）：等本进程退出后打开新版本（Windows 先装）。只在为重启而退出、
    /// 且退出已不可撤回时调用（Windows 上不在注销、关机等别的退出里装：安装可能被系统中途结束）；起不来时报
    /// [`Error::Update`]。
    pub fn spawn(mut self) -> Result<(), Error> {
        self.0
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|error| Error::Update(format!("起不来接着更新的进程：{error}")))
    }
}

/// 装上验过签名的安装包 `package`（下载目录为 `dir`），返回退出之后怎么接着做。没装上、已装的版本不受影响时报
/// [`Error::Update`]；换到一半没换回去时报 [`Error::UpdateStranded`]，说明里写明两份各在哪。在阻塞线程上调用。
pub(crate) fn install(package: &Path, dir: &Path) -> Result<Restart, Error> {
    platform::install(package, dir)
}

/// 启动时清掉上次更新留下的：下载目录（macOS 先卸下还挂着的磁盘映像），与 macOS 上暂存的新版本、换下来的旧版本。
/// 删不掉时为说明。
pub fn sweep(dir: &Path) -> Result<(), String> {
    let mut left = Vec::new();
    if let Err(reason) = platform::unmount(dir) {
        left.push(reason);
    }
    let mut remove = |path: PathBuf| match std::fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => left.push(format!("{}（{error}）", path.display())),
    };
    remove(dir.to_path_buf());
    for leftover in platform::leftovers() {
        remove(leftover);
    }
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!("上次更新留下的没删掉：{}", left.join("、")))
    }
}

/// 规整 Windows 安装目录以安全放进 Inno Setup 的 `/DIR="..."` 参数：
/// Inno Setup 自带的命令行解析器只认 `"` 作引号开关、不把 `\` 当作转义符，
/// 因此盘符根（如 `D:\`）保持单反斜杠 `D:\`，非盘符根去掉末尾多余斜杠。
#[cfg(any(target_os = "windows", test))]
fn windows_dir_param(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        format!("{trimmed}\\")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::Restart;
    use crate::Error;

    /// 新版本先拷到旧的旁边的这个名字，拷完再换上；拷到一半失败时删掉，下次启动时也删。
    const STAGED: &str = ".solen-update.app";
    /// 换下来的旧版本，下次启动时删。
    const REPLACED: &str = ".solen-old.app";
    /// 磁盘映像里的应用。
    const BUNDLE: &str = "Solen.app";

    fn update(message: String) -> Error {
        Error::Update(message)
    }

    /// 正在运行的 .app；不是从 .app 运行的时为 None。
    fn bundle() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let bundle = exe.parent()?.parent()?.parent()?;
        (bundle.extension()? == "app").then(|| bundle.to_path_buf())
    }

    pub(super) fn leftovers() -> Vec<PathBuf> {
        bundle().map_or_else(Vec::new, |bundle| {
            vec![
                bundle.with_file_name(STAGED),
                bundle.with_file_name(REPLACED),
            ]
        })
    }

    /// 磁盘映像挂在下载目录的这个子目录。
    fn mount_point(dir: &Path) -> PathBuf {
        dir.join("mount")
    }

    /// 运行 `program`，失败时报出它的输出。
    fn run(program: &str, args: &[&std::ffi::OsStr], what: &str) -> Result<(), String> {
        let output = Command::new(program)
            .args(args)
            .output()
            .map_err(|error| format!("{what}：起不来 {program}：{error}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "{what}：{program} 失败（{}）：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    fn detach(mount: &Path) -> Result<(), String> {
        run(
            "hdiutil",
            &["detach".as_ref(), mount.as_os_str(), "-force".as_ref()],
            "卸下磁盘映像",
        )
    }

    /// 下载目录里还挂着磁盘映像（上次装到一半退出）时卸下；卸不下时为原因。
    pub(super) fn unmount(dir: &Path) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt as _;
        let mount = mount_point(dir);
        let (Ok(inner), Ok(outer)) = (std::fs::metadata(&mount), std::fs::metadata(dir)) else {
            return Ok(());
        };
        // 挂着时挂载点与所在目录不在同一个设备上
        if inner.dev() == outer.dev() {
            return Ok(());
        }
        detach(&mount)
    }

    /// 挂着的磁盘映像，释放时卸下；卸不下时留到下次启动（[`unmount`]）。
    struct Mounted(PathBuf);

    impl Drop for Mounted {
        fn drop(&mut self) {
            // 卸不下只占着挂载点：下次启动时清理再卸，那时卸不下会报出来
            let _later = detach(&self.0);
        }
    }

    pub(super) fn install(package: &Path, dir: &Path) -> Result<Restart, Error> {
        let bundle =
            bundle().ok_or_else(|| update("不是从 .app 运行的，不能自动更新".to_owned()))?;
        if bundle
            .components()
            .any(|part| part.as_os_str() == "AppTranslocation")
        {
            return Err(update(
                "请先把 Solen 拖入「应用程序」，从该处打开后再更新".to_owned(),
            ));
        }
        let mount = mount_point(dir);
        unmount(dir).map_err(update)?;
        std::fs::create_dir_all(&mount)
            .map_err(|error| update(format!("建不了 {}：{error}", mount.display())))?;
        run(
            "hdiutil",
            &[
                "attach".as_ref(),
                "-nobrowse".as_ref(),
                "-readonly".as_ref(),
                "-noautoopen".as_ref(),
                "-mountpoint".as_ref(),
                mount.as_os_str(),
                package.as_os_str(),
            ],
            "挂载新版本的磁盘映像",
        )
        .map_err(update)?;
        let mounted = Mounted(mount);
        let source = mounted.0.join(BUNDLE);
        if !source.is_dir() {
            return Err(update(format!("新版本的磁盘映像里没有 {BUNDLE}")));
        }
        let staged = bundle.with_file_name(STAGED);
        let replaced = bundle.with_file_name(REPLACED);
        for path in [&staged, &replaced] {
            match std::fs::remove_dir_all(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(update(format!("删不掉 {}：{error}", path.display())));
                }
            }
        }
        // ditto 保留符号链接、扩展属性与代码签名
        if let Err(reason) = run(
            "ditto",
            &[source.as_os_str(), staged.as_os_str()],
            &format!(
                "把新版本拷到 {}（没有写入权限时先把应用移到自己能改的位置）",
                staged.display()
            ),
        ) {
            return Err(update(match std::fs::remove_dir_all(&staged) {
                Ok(()) => reason,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => reason,
                Err(error) => format!(
                    "{reason}；拷了一半的 {} 也删不掉：{error}",
                    staged.display()
                ),
            }));
        }
        drop(mounted);
        std::fs::rename(&bundle, &replaced)
            .map_err(|error| update(format!("换不下旧版本 {}：{error}", bundle.display())))?;
        if let Err(error) = std::fs::rename(&staged, &bundle) {
            return match std::fs::rename(&replaced, &bundle) {
                Ok(()) => Err(update(format!("换不上新版本：{error}"))),
                Err(back) => Err(Error::UpdateStranded(format!(
                    "换不上新版本（{error}），旧版本也没换回去（{back}）：旧版本在 {}，新版本在 {}，把其中一个改名为 {} 即可",
                    replaced.display(),
                    staged.display(),
                    bundle.display()
                ))),
            };
        }
        // 退出不可撤回时才起（见 Restart::spawn）：caffeinate -w 用 kqueue 等本进程退出（等的这几秒里系统不会空闲睡眠），
        // 再打开换上的新版本；打不开时写进结果文件
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                "/usr/bin/caffeinate -w \"$1\"; /usr/bin/open \"$2\" || printf '%s' \"打不开新版本 $2\" > \"$3\"",
            )
            .arg("solen-restart")
            .arg(std::process::id().to_string())
            .arg(&bundle)
            .arg(super::failure_file(dir));
        Ok(Restart(command))
    }

    pub(super) fn relaunch_current(control_port: Option<u16>) -> Result<Restart, Error> {
        let mut command = Command::new("/bin/sh");
        if let Some(bundle) = bundle() {
            if let Some(port) = control_port {
                command
                    .arg("-c")
                    .arg("/usr/bin/caffeinate -w \"$1\"; /usr/bin/open -n \"$2\" --args --control-port \"$3\"")
                    .arg("solen-relaunch")
                    .arg(std::process::id().to_string())
                    .arg(bundle)
                    .arg(port.to_string());
            } else {
                command
                    .arg("-c")
                    .arg("/usr/bin/caffeinate -w \"$1\"; /usr/bin/open -n \"$2\"")
                    .arg("solen-relaunch")
                    .arg(std::process::id().to_string())
                    .arg(bundle);
            }
            return Ok(Restart(command));
        }
        let exe = std::env::current_exe()
            .map_err(|error| Error::Update(format!("找不到当前程序的位置：{error}")))?;
        if let Some(port) = control_port {
            command
                .arg("-c")
                .arg("/usr/bin/caffeinate -w \"$1\"; exec \"$2\" --control-port \"$3\"")
                .arg("solen-relaunch")
                .arg(std::process::id().to_string())
                .arg(exe)
                .arg(port.to_string());
        } else {
            command
                .arg("-c")
                .arg("/usr/bin/caffeinate -w \"$1\"; exec \"$2\"")
                .arg("solen-relaunch")
                .arg(std::process::id().to_string())
                .arg(exe);
        }
        Ok(Restart(command))
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::Restart;
    use crate::Error;

    /// Windows PowerShell 5.1 在 DETACHED_PROCESS 下可能成功退出却不执行脚本。
    /// CREATE_NO_WINDOW 单独使用即可让它在后台运行，等待主进程退出。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// 等本进程退出再装（安装程序见到应用还在运行会尝试关闭它）；装完（或没装上）再打开应用（不用安装程序自动启动：
    /// 新版本启动时清理可能会撞上尚未退出的安装程序）。重开前先写入安装错误，供应用启动时读取；
    /// 重开本身失败时追加原因，保留两步的错误。路径通过环境变量传入。
    ///
    /// 新版本的安装包由 Inno Setup 生成：`/VERYSILENT`（不显示界面）、`/SUPPRESSMSGBOXES`（不弹消息框）、`/NORESTART`
    /// （不自动重启系统）、`/CLOSEAPPLICATIONS`（必要时关闭占用进程）、`/NS`（脚本自识别参数，不重建桌面快捷方式）、
    /// `/DIR="..."`（原地升级到当前安装目录，含自定义目录与挪动过的目录）。
    const SCRIPT: &str = "Wait-Process -Id $env:SOLEN_PID -ErrorAction SilentlyContinue; \
        try { $code = (Start-Process -FilePath $env:SOLEN_SETUP \
        -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART','/CLOSEAPPLICATIONS','/NS',(\"/DIR=`\"$env:SOLEN_DIR`\"\") -Wait -PassThru -ErrorAction Stop).ExitCode } \
        catch { $code = $_.Exception.Message }; \
        if (-not ($code -is [int] -and $code -eq 0)) { \
            [IO.File]::WriteAllText($env:SOLEN_FAILED, (\"installer: $code\" + [Environment]::NewLine)) \
        }; \
        try { Start-Process -FilePath $env:SOLEN_EXE -ErrorAction Stop } \
        catch { [IO.File]::AppendAllText($env:SOLEN_FAILED, \"relaunch: $($_.Exception.Message)\") }";

    pub(super) fn leftovers() -> Vec<PathBuf> {
        Vec::new()
    }

    pub(super) fn unmount(_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn install(package: &Path, dir: &Path) -> Result<Restart, Error> {
        let exe = std::env::current_exe()
            .map_err(|error| Error::Update(format!("找不到程序所在的位置：{error}")))?;
        let install_dir = exe
            .parent()
            .ok_or_else(|| Error::Update("程序没有所在的目录".to_owned()))?;
        let install_dir = super::windows_dir_param(install_dir);
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("SOLEN_PID", std::process::id().to_string())
            .env("SOLEN_SETUP", package)
            .env("SOLEN_EXE", exe)
            .env("SOLEN_DIR", install_dir)
            .env("SOLEN_FAILED", super::failure_file(dir))
            .creation_flags(CREATE_NO_WINDOW);
        Ok(Restart(command))
    }

    pub(super) fn relaunch_current(_control_port: Option<u16>) -> Result<Restart, Error> {
        Err(Error::Update("此平台无需自动重开当前应用".to_owned()))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use std::path::{Path, PathBuf};

    use super::Restart;
    use crate::Error;

    pub(super) fn leftovers() -> Vec<PathBuf> {
        Vec::new()
    }

    pub(super) fn unmount(_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn install(_package: &Path, _dir: &Path) -> Result<Restart, Error> {
        Err(Error::Update(
            "此平台不支持自动更新，请到下载页下载新版本".to_owned(),
        ))
    }

    pub(super) fn relaunch_current(_control_port: Option<u16>) -> Result<Restart, Error> {
        Err(Error::Update("此平台无需自动重开当前应用".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_three_numbers() {
        assert_eq!(
            Version::parse("0.10.2"),
            Some(Version {
                major: 0,
                minor: 10,
                patch: 2
            })
        );
        for bad in ["0.3", "0.3.0.1", "0.3.0-beta", "v0.3.0", "0..1", "0.3.+1"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version::parse("0.10.0") > Version::parse("0.9.9"));
    }

    fn github(tag: &str, assets: &[&str]) -> Vec<u8> {
        let assets: Vec<serde_json::Value> = assets
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "size": 42,
                    "browser_download_url": format!("https://example.test/{name}"),
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag,
            "html_url": "https://example.test/release",
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn releases_pick_this_platforms_package() {
        let current = Version::parse("0.2.0").unwrap();
        let body = github(
            "v0.3.0",
            &[
                "Solen_0.3.0_aarch64.dmg",
                "Solen_0.3.0_aarch64.dmg.minisig",
                "solen_0.3.0_x64-setup.exe",
                "solen_0.3.0_arm64-setup.exe",
                "solen_0.3.0_arm64-setup.exe.minisig",
            ],
        );
        let release = release_of(&body, current, package_shape_for("macos", "aarch64"), None)
            .unwrap()
            .unwrap();
        assert_eq!(release.version.to_string(), "0.3.0");
        let package = release.package.unwrap();
        assert_eq!(package.name, "Solen_0.3.0_aarch64.dmg");
        assert_eq!(
            package.signature.as_str(),
            "https://example.test/Solen_0.3.0_aarch64.dmg.minisig"
        );
        // Windows ARM64 精确匹配 arm64-setup.exe 与其 .minisig
        let win_arm64 = release_of(
            &body,
            current,
            package_shape_for("windows", "aarch64"),
            None,
        )
        .unwrap()
        .unwrap()
        .package
        .unwrap();
        assert_eq!(win_arm64.name, "solen_0.3.0_arm64-setup.exe");
        assert_eq!(
            win_arm64.signature.as_str(),
            "https://example.test/solen_0.3.0_arm64-setup.exe.minisig"
        );
        assert_eq!(
            package_platform_key_for("windows", "aarch64"),
            Some("windows-arm64")
        );
        // Linux x86_64 与 aarch64 均交由下载页/系统包管理器
        assert_eq!(package_shape_for("linux", "x86_64"), None);
        assert_eq!(package_shape_for("linux", "aarch64"), None);
        assert_eq!(package_platform_key_for("linux", "aarch64"), None);
        // 没有签名的安装包不用
        let missing =
            release_of(&body, current, package_shape_for("windows", "x86_64"), None).unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("solen_0.3.0_x64-setup.exe.minisig")
        );
        // 不能自动装的平台只给网页
        let page = release_of(&body, current, None, None).unwrap().unwrap();
        assert_eq!(page.package, None);
        // 不比现在的新
        let same = Version::parse("0.3.0").unwrap();
        assert_eq!(
            release_of(&body, same, Some(("Solen_", "_aarch64.dmg")), None).unwrap(),
            None
        );
        assert!(release_of(&github("0.3.0", &[]), current, None, None).is_err());
        assert!(release_of(b"<html>", current, None, None).is_err());

        // 官网快照与实时广播帧解析（含边缘镜像路径与防降级）
        let site_body = serde_json::json!({
            "type": "release",
            "version": "0.9.0",
            "date": "2026-12-23",
            "files": {
                "macos": { "name": "Solen_0.9.0_aarch64.dmg", "bytes": 12345 },
                "windows": { "name": "solen_0.9.0_x64-setup.exe", "bytes": 23456 }
            }
        })
        .to_string();
        let mirror_base = Url::parse(OFFICIAL_MIRROR_DL_BASE).unwrap();
        let from_site = release_of_site_snapshot(
            site_body.as_bytes(),
            current,
            Some(("Solen_", "_aarch64.dmg")),
            Some("macos"),
            Some(&mirror_base),
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_site.version.to_string(), "0.9.0");
        let site_pkg = from_site.package.unwrap();
        assert_eq!(
            site_pkg.mirror_url.as_ref().map(Url::as_str),
            Some("https://solenapp.org/dl/Solen_0.9.0_aarch64.dmg")
        );
        assert_eq!(
            site_pkg.mirror_signature.as_ref().map(Url::as_str),
            Some("https://solenapp.org/dl/Solen_0.9.0_aarch64.dmg.minisig")
        );
        assert_eq!(
            site_pkg.url.as_str(),
            "https://github.com/solen-app/solen/releases/download/v0.9.0/Solen_0.9.0_aarch64.dmg"
        );
        // 降级版本被忽略
        let newer = Version::parse("1.0.0").unwrap();
        assert_eq!(
            release_of_site_snapshot(
                site_body.as_bytes(),
                newer,
                Some(("Solen_", "_aarch64.dmg")),
                Some("macos"),
                Some(&mirror_base),
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn failures_after_exit_are_read_once() {
        let dir = std::env::temp_dir()
            .join(format!("solen-update-failure-{}", std::process::id()))
            .join("solen-update");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(take_failure(&dir), None);
        record_failure(&dir, "installer: 2").unwrap();
        assert_eq!(take_failure(&dir).as_deref(), Some("installer: 2"));
        assert_eq!(take_failure(&dir), None);
        // 下载目录清掉也不影响下次读出
        record_failure(&dir, "起不来").unwrap();
        sweep(&dir).unwrap();
        assert!(!dir.exists());
        assert_eq!(take_failure(&dir).as_deref(), Some("起不来"));
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// 测试用的密钥对（与发布用的无关）签的 `b"solen update test\n"`，可信注释为 `solen 99.0.0 <文件名>`。
    const TEST_PUBLIC_KEY: &str = include_str!("../tests/fixtures/update/test.pub");
    const TEST_SIGNATURE: &str =
        include_str!("../tests/fixtures/update/Solen_99.0.0_aarch64.dmg.minisig");
    const TEST_PACKAGE: &[u8] = include_bytes!("../tests/fixtures/update/package");

    #[test]
    fn signatures_are_checked_against_version_name_and_content() {
        let key = minisign_verify::PublicKey::decode(TEST_PUBLIC_KEY).unwrap();
        let version = Version::parse("99.0.0").unwrap();
        let name = "Solen_99.0.0_aarch64.dmg";
        let signature = signed_for(TEST_SIGNATURE, version, name).unwrap();
        // 别的版本、别的文件不认
        let older = Version::parse("98.0.0").unwrap();
        assert!(signed_for(TEST_SIGNATURE, older, name).is_err());
        assert!(signed_for(TEST_SIGNATURE, version, "solen_99.0.0_x64-setup.exe").is_err());

        let dir = std::env::temp_dir().join(format!("solen-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, TEST_PACKAGE).unwrap();
        verify(&path, &key, &signature).unwrap();
        let mut tampered = TEST_PACKAGE.to_vec();
        tampered[0] ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(
            verify(&path, &key, &signature)
                .unwrap_err()
                .to_string()
                .contains("与签名不符")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn windows_dir_param_handles_trailing_slashes_and_drive_roots() {
        assert_eq!(
            windows_dir_param(Path::new(r"C:\Users\Alice Smith\Solen")),
            r"C:\Users\Alice Smith\Solen"
        );
        assert_eq!(
            windows_dir_param(Path::new(r"C:\Users\Alice\Solen\")),
            r"C:\Users\Alice\Solen"
        );
        assert_eq!(windows_dir_param(Path::new(r"D:\")), r"D:\");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_restart_runs_the_installer_and_reopens_after_failure() {
        use std::time::{Duration, Instant};

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Solen 更新");
        std::fs::create_dir(&dir).unwrap();
        let setup = dir.join("setup.cmd");
        let app = dir.join("app.cmd");
        std::fs::write(&setup, "@exit /b 7\r\n").unwrap();
        std::fs::write(&app, "@echo ok>\"%~dp0reopened\"\r\n").unwrap();

        // 用短命子进程代替正在运行的测试进程，避免更新脚本一直等本测试退出。
        let mut parent = Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .spawn()
            .unwrap();
        let mut restart = install(&setup, &dir).unwrap();
        restart
            .0
            .env("SOLEN_PID", parent.id().to_string())
            .env("SOLEN_EXE", app);
        restart.spawn().unwrap();
        assert!(parent.wait().unwrap().success());

        let deadline = Instant::now() + Duration::from_secs(30);
        let reopened = dir.join("reopened");
        while !reopened.try_exists().unwrap() {
            assert!(Instant::now() < deadline, "安装后没有重开应用");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(take_failure(&dir).as_deref(), Some("installer: 7"));
    }

    #[test]
    fn managed_by_parses_known_and_custom_markers() {
        assert_eq!(ManagedBy::parse("scoop\n"), Some(ManagedBy::Scoop));
        assert_eq!(
            ManagedBy::parse("\u{feff}scoop\r\n"),
            Some(ManagedBy::Scoop)
        );
        assert_eq!(
            ManagedBy::parse("\u{feff}# comment\n\n  PORTABLE  \r\n"),
            Some(ManagedBy::Portable)
        );
        assert_eq!(ManagedBy::parse("brew"), Some(ManagedBy::Homebrew));
        assert_eq!(ManagedBy::parse("deb"), Some(ManagedBy::Deb));
        assert_eq!(ManagedBy::parse("rpm"), Some(ManagedBy::Rpm));
        assert_eq!(ManagedBy::parse("flatpak"), Some(ManagedBy::Flatpak));
        assert_eq!(
            ManagedBy::Flatpak.upgrade_command(),
            Some("flatpak update org.solenapp.Solen")
        );
        assert_eq!(
            ManagedBy::parse("Nix"),
            Some(ManagedBy::Other("Nix".to_owned()))
        );
        assert_eq!(ManagedBy::parse("   \n# only comment\n"), None);
        assert_eq!(
            ManagedBy::Scoop.upgrade_command(),
            Some("scoop update solen")
        );
        assert_eq!(ManagedBy::Portable.upgrade_command(), None);
        assert!(ManagedBy::Scoop.hint().contains("scoop update solen"));
    }

    #[test]
    fn detect_managed_by_reads_marker_and_fails_safe_when_empty() {
        let dir = std::env::temp_dir().join(format!("solen-managed-by-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(detect_managed_by_in(Some(&dir)), None);

        std::fs::write(dir.join(MANAGED_BY_FILE), "scoop\n").unwrap();
        assert_eq!(detect_managed_by_in(Some(&dir)), Some(ManagedBy::Scoop));

        // 标记文件存在但内容为空时保守拦截原地更新
        std::fs::write(dir.join(MANAGED_BY_FILE), "   \n").unwrap();
        assert_eq!(detect_managed_by_in(Some(&dir)), Some(ManagedBy::Unknown));

        // 超长标记文件只读前 MANAGED_BY_LIMIT 字节即可识别
        let mut oversized = b"\xef\xbb\xbfportable\n".to_vec();
        oversized.extend(std::iter::repeat_n(b'x', 4096));
        std::fs::write(dir.join(MANAGED_BY_FILE), oversized).unwrap();
        assert_eq!(detect_managed_by_in(Some(&dir)), Some(ManagedBy::Portable));

        #[cfg(unix)]
        {
            let marker = dir.join(MANAGED_BY_FILE);
            std::fs::remove_file(&marker).unwrap();
            std::os::unix::fs::symlink(dir.join("missing"), marker).unwrap();
            assert!(matches!(
                detect_managed_by_in(Some(&dir)),
                Some(ManagedBy::Unknown)
            ));
        }

        // 仅真正的 *.app/Contents/MacOS 目录判定为 macOS app 包结构
        assert!(is_macos_app_macos_dir(Path::new(
            "/Applications/Solen.app/Contents/MacOS"
        )));
        assert!(!is_macos_app_macos_dir(Path::new("/usr/local/bin")));
        assert!(!is_macos_app_macos_dir(Path::new("/tmp/Contents/MacOS")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
