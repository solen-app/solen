//! 契约图片（`Image { url, aspect }` 与影视封面）的宿主受控代理加载、持久连接池与内存/磁盘缓存。
//!
//! 安全不变量：
//! - 仅允许无凭据公网 `http://` / `https://` 图片地址，均禁止 userinfo，且禁止 `https://` 首跳被重定向降级至明文 `http://`；
//! - 绝不携带任何用户账号凭据、Cookie 或插件私有请求头；
//! - 复用持久化连接池并挂载自定义 `PublicOnlyDnsResolver`，在真正 TCP 建连期校验所有解析 IP，手动校验每一跳重定向（最多 3 跳），封禁回环/私网/链路本地/CGNAT/保留地址防 SSRF 与 DNS Rebinding；
//! - 限制单图最大体积（4 MiB）与超时（12 秒），仅放行安全光栅图片格式（拒绝 SVG/HTML）。

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hs_m3u8_core::{Proxy, Url};
use sha2::{Digest as _, Sha256};

use crate::Error;
use crate::places::ProxiedImage;

/// 单张代理图片的最大字节数（4 MiB）。
pub const MAX_IMAGE_BYTES: usize = 4 << 20;
/// 代理拉取单张图片的建连超时时长。
const IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 代理拉取单张图片的总超时时长。
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
/// 允许跟随的最大重定向跳数。
const MAX_REDIRECTS: usize = 3;
/// 内存缓存最大条目数。
const MEMORY_CACHE_MAX_ENTRIES: usize = 256;
/// 内存缓存最大总字节数（64 MiB）。
const MEMORY_CACHE_MAX_BYTES: usize = 64 << 20;
/// 磁盘缓存最多保留的图片条目数。
const DISK_CACHE_MAX_ENTRIES: usize = 1024;
/// 代理模式下缓存复用的 HTTP 客户端上限。
const MAX_CACHED_PROXY_CLIENTS: usize = 8;
/// 常规无追踪桌面浏览器请求头，防止公网图片 CDN 拦截空 UA。
const IMAGE_PROXY_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 建连期强制校验公网单播 IP 的自定义 DNS 解析器（兼顾持久连接池复用与防 DNS Rebinding）。
struct PublicOnlyDnsResolver;

impl reqwest::dns::Resolve for PublicOnlyDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let trimmed = host.trim_end_matches('.').to_ascii_lowercase();
            if let Ok(ip) = trimmed.trim_matches(['[', ']']).parse::<IpAddr>() {
                if !is_public_ip(ip) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("图片代理禁止访问私网或本机地址：{host}"),
                    )
                    .into());
                }
                let addrs: reqwest::dns::Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }
            if is_restricted_hostname(&trimmed) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("图片代理禁止访问本机或内网域名：{host}"),
                )
                .into());
            }
            let lookup_host = host.trim_matches(['[', ']']);
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((lookup_host, 0))
                .await
                .map_err(|err| {
                    std::io::Error::new(err.kind(), format!("解析图片主机 {host} 失败：{err}"))
                })?
                .collect();
            if resolved.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("图片主机 {host} 无可用 IP"),
                )
                .into());
            }
            for addr in &resolved {
                if !is_dns_resolved_public_ip(addr.ip()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("图片主机 {host} 解析到受限地址 {}，已阻止请求", addr.ip()),
                    )
                    .into());
                }
            }
            let addrs: reqwest::dns::Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

fn build_direct_image_client(http1_only: bool) -> Result<reqwest::Client, Error> {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(IMAGE_CONNECT_TIMEOUT)
        .timeout(IMAGE_FETCH_TIMEOUT)
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(60))
        .user_agent(IMAGE_PROXY_USER_AGENT)
        .no_proxy()
        .dns_resolver(Arc::new(PublicOnlyDnsResolver));
    let builder = if http1_only {
        builder.http1_only()
    } else {
        builder
    };
    builder
        .build()
        .map_err(|err| Error::InvalidInput(format!("初始化图片代理直连客户端失败：{err}")))
}

fn build_proxy_image_client(proxy_url: &str, http1_only: bool) -> Result<reqwest::Client, Error> {
    let req_proxy = reqwest::Proxy::all(proxy_url)
        .map_err(|err| Error::InvalidInput(format!("图片代理配置无效：{err}")))?;
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(IMAGE_CONNECT_TIMEOUT)
        .timeout(IMAGE_FETCH_TIMEOUT)
        .pool_max_idle_per_host(12)
        .pool_idle_timeout(Duration::from_secs(60))
        .user_agent(IMAGE_PROXY_USER_AGENT)
        .no_proxy()
        .proxy(req_proxy);
    let builder = if http1_only {
        builder.http1_only()
    } else {
        builder
    };
    builder
        .build()
        .map_err(|err| Error::InvalidInput(format!("初始化图片代理客户端失败：{err}")))
}

/// 原因链是否包含 HTTP/2 协议错误（例如反代在 HTTP/2 响应头或 DATA 帧阶段违规触发 `PROTOCOL_ERROR`）。
fn is_http2_protocol_error(error: &reqwest::Error) -> bool {
    let mut saw_h2 = false;
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(layer) = next {
        let lower = layer.to_string().to_ascii_lowercase();
        if lower.contains("http2 error")
            || lower.starts_with("stream error received:")
            || lower.starts_with("stream error detected:")
            || lower.starts_with("connection error received:")
            || lower.starts_with("connection error detected:")
        {
            saw_h2 = true;
        }
        if saw_h2
            && !lower.contains("refused stream")
            && (lower.contains("protocol error")
                || lower.contains("compression error")
                || lower.contains("unable to maintain the header compression context")
                || lower.contains("frame size error")
                || lower.contains("frame with invalid size")
                || lower.contains("endpoint requires http/1.1")
                || lower.contains("http_1_1_required")
                || lower.contains("inadequate security")
                || lower.contains("malformed")
                || lower.contains("invalid header"))
        {
            return true;
        }
        next = layer.source();
    }
    false
}

#[derive(Clone)]
struct CachedEntry {
    key: String,
    bytes: Vec<u8>,
    content_type: String,
}

#[derive(Default)]
struct MemoryCache {
    entries: VecDeque<CachedEntry>,
    total_bytes: usize,
}

impl MemoryCache {
    fn get(&mut self, key: &str) -> Option<(Vec<u8>, String)> {
        let pos = self.entries.iter().position(|entry| entry.key == key)?;
        let entry = self.entries.remove(pos)?;
        let result = (entry.bytes.clone(), entry.content_type.clone());
        self.entries.push_back(entry);
        Some(result)
    }

    fn insert(&mut self, key: String, bytes: Vec<u8>, content_type: String) {
        if bytes.len() > MEMORY_CACHE_MAX_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e.key == key)
            && let Some(old) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }
        let added = bytes.len();
        while self.entries.len() >= MEMORY_CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(added) > MEMORY_CACHE_MAX_BYTES
        {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(added);
        self.entries.push_back(CachedEntry {
            key,
            bytes,
            content_type,
        });
    }
}

/// 宿主受控图片代理（复用持久化连接池、建连期 SSRF 防护、内存 LRU 与磁盘缓存）。
pub(crate) struct ImageProxy {
    cache_dir: Option<PathBuf>,
    memory: Mutex<MemoryCache>,
    direct_client: Option<reqwest::Client>,
    direct_http1_client: Option<reqwest::Client>,
    proxy_clients: Mutex<HashMap<(String, bool), reqwest::Client>>,
}

impl ImageProxy {
    pub(crate) fn new(cache_dir: Option<PathBuf>) -> Self {
        Self {
            cache_dir,
            memory: Mutex::new(MemoryCache::default()),
            direct_client: build_direct_image_client(false).ok(),
            direct_http1_client: build_direct_image_client(true).ok(),
            proxy_clients: Mutex::new(HashMap::new()),
        }
    }

    fn client_for(
        &self,
        proxy_url: Option<&Url>,
        http1_only: bool,
    ) -> Result<reqwest::Client, Error> {
        if let Some(p_url) = proxy_url {
            let key = (p_url.as_str().to_owned(), http1_only);
            let mut guard = self
                .proxy_clients
                .lock()
                .expect("image_proxy proxy_clients 锁不会中毒");
            if let Some(client) = guard.get(&key) {
                return Ok(client.clone());
            }
            let client = build_proxy_image_client(&key.0, http1_only)?;
            if guard.len() >= MAX_CACHED_PROXY_CLIENTS {
                guard.clear();
            }
            guard.insert(key, client.clone());
            return Ok(client);
        }
        if http1_only {
            if let Some(client) = &self.direct_http1_client {
                return Ok(client.clone());
            }
            return build_direct_image_client(true);
        }
        if let Some(client) = &self.direct_client {
            return Ok(client.clone());
        }
        build_direct_image_client(false)
    }

    /// 校验地址并按内存 -> 磁盘 -> 远端公网 HTTP/HTTPS（无凭据、SSRF 防护、持久连接池）顺序获取图片。
    pub(crate) async fn fetch(&self, raw_url: &str, proxy: &Proxy) -> Result<ProxiedImage, Error> {
        let parsed = parse_and_validate_image_url(raw_url)?;
        let cache_key = cache_key_of(parsed.as_str());

        // 1. 内存缓存命中
        if let Some((bytes, content_type)) = self
            .memory
            .lock()
            .expect("image_proxy 锁不会中毒")
            .get(&cache_key)
        {
            return Ok(ProxiedImage {
                bytes,
                content_type,
                from_cache: true,
            });
        }

        // 2. 磁盘缓存命中
        if let Some(dir) = &self.cache_dir
            && let Some((bytes, content_type)) = read_disk_cache(dir, &cache_key).await
        {
            self.memory.lock().expect("image_proxy 锁不会中毒").insert(
                cache_key,
                bytes.clone(),
                content_type.clone(),
            );
            return Ok(ProxiedImage {
                bytes,
                content_type,
                from_cache: true,
            });
        }

        // 3. 远端无凭据受控拉取（复用连接池）
        let (bytes, content_type) = self.fetch_remote(parsed, proxy).await?;
        if let Some(dir) = &self.cache_dir {
            write_disk_cache(dir, &cache_key, &bytes, &content_type).await;
        }
        self.memory.lock().expect("image_proxy 锁不会中毒").insert(
            cache_key,
            bytes.clone(),
            content_type.clone(),
        );
        Ok(ProxiedImage {
            bytes,
            content_type,
            from_cache: false,
        })
    }

    async fn fetch_remote(
        &self,
        mut current: Url,
        proxy: &Proxy,
    ) -> Result<(Vec<u8>, String), Error> {
        let require_https_hops = current.scheme().eq_ignore_ascii_case("https");
        for hop in 0..=MAX_REDIRECTS {
            let proxy_url = effective_proxy_url(proxy, &current)?;
            if proxy_url.is_some()
                && let Some(host) = current.host_str()
            {
                // 代理模式下执行 2s 有界本地 DNS 预检：一旦解析到回环/私网/链路本地/元数据地址立即拦截（允许 TUN Fake-IP 198.18.0.0/15）
                let port = current.port_or_known_default().unwrap_or(443);
                let lookup_host = host.trim_matches(['[', ']']);
                if lookup_host.parse::<IpAddr>().is_err()
                    && let Ok(Ok(addrs)) = tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::net::lookup_host((lookup_host, port)),
                    )
                    .await
                {
                    for addr in addrs {
                        if !is_dns_resolved_public_ip(addr.ip()) {
                            return Err(Error::InvalidInput(format!(
                                "图片主机 {host} 解析到受限地址 {}，已阻止经代理请求",
                                addr.ip()
                            )));
                        }
                    }
                }
            }

            let client = self.client_for(proxy_url.as_ref(), false)?;
            let send_with = |c: &reqwest::Client| {
                c.get(current.as_str())
                    .header(
                        reqwest::header::ACCEPT,
                        "image/avif,image/webp,image/png,image/jpeg,image/gif;q=0.9,*/*;q=0.1",
                    )
                    .send()
            };
            let mut used_http1 = false;
            let mut response = match send_with(&client).await {
                Ok(resp) => resp,
                Err(err) if is_http2_protocol_error(&err) => {
                    used_http1 = true;
                    let h1 = self.client_for(proxy_url.as_ref(), true)?;
                    send_with(&h1)
                        .await
                        .map_err(|e2| Error::InvalidInput(format!("拉取图片失败：{e2}")))?
                }
                Err(err) => return Err(Error::InvalidInput(format!("拉取图片失败：{err}"))),
            };

            let status = response.status();
            if status.is_redirection() {
                if hop == MAX_REDIRECTS {
                    return Err(Error::InvalidInput("图片重定向次数超过上限".to_owned()));
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Error::InvalidInput("图片重定向缺少 Location 头".to_owned()))?;
                let next = current
                    .join(location)
                    .map_err(|err| Error::InvalidInput(format!("图片重定向地址无效：{err}")))?;
                current = if require_https_hops {
                    parse_and_validate_https_url(next.as_str())?
                } else {
                    parse_and_validate_image_url(next.as_str())?
                };
                continue;
            }

            if !status.is_success() {
                return Err(Error::InvalidInput(format!(
                    "拉取图片返回异常状态码：HTTP {}",
                    status.as_u16()
                )));
            }

            let is_h2 = !used_http1 && response.version() == reqwest::Version::HTTP_2;
            let (buf, header_ct) = match read_bounded_image_body(&mut response).await {
                Ok(ok) => ok,
                Err(ReadBodyFailure::Reqwest(err)) if is_h2 && is_http2_protocol_error(&err) => {
                    let h1 = self.client_for(proxy_url.as_ref(), true)?;
                    let mut retry_resp = send_with(&h1)
                        .await
                        .map_err(|e2| Error::InvalidInput(format!("拉取图片失败：{e2}")))?;
                    if !retry_resp.status().is_success() {
                        return Err(Error::InvalidInput(format!(
                            "拉取图片返回异常状态码：HTTP {}",
                            retry_resp.status().as_u16()
                        )));
                    }
                    read_bounded_image_body(&mut retry_resp)
                        .await
                        .map_err(ReadBodyFailure::into_error)?
                }
                Err(fail) => return Err(fail.into_error()),
            };

            let ct = detect_safe_image_type(header_ct.as_deref(), &buf)?;
            return Ok((buf, ct));
        }

        Err(Error::InvalidInput("图片拉取未完成".to_owned()))
    }

    /// 严格受限于指定插件自身 `cache/` 沙箱目录的本地光栅缩略图读取。
    pub(crate) async fn fetch_plugin_cache(
        &self,
        plugin_id: &str,
        cache_dir: &Path,
        raw_ref: &str,
    ) -> Result<ProxiedImage, Error> {
        solen_plugin::validate_contract_image_ref(raw_ref, "image.url")
            .map_err(Error::InvalidInput)?;
        let rel = raw_ref
            .strip_prefix(solen_plugin::PLUGIN_CACHE_IMAGE_PREFIX)
            .ok_or_else(|| Error::InvalidInput("仅支持 cache:// 插件沙箱图片引用".to_owned()))?;
        self.fetch_sandboxed_image("cache", plugin_id, cache_dir, rel, raw_ref)
            .await
    }

    /// 严格受限于插件包根目录的清单图标读取（`rel` 须来自已校验的 `manifest.icon`）。
    pub(crate) async fn fetch_plugin_manifest_icon(
        &self,
        plugin_id: &str,
        plugin_dir: &Path,
        rel: &str,
    ) -> Result<ProxiedImage, Error> {
        self.fetch_sandboxed_image(
            "icon",
            plugin_id,
            plugin_dir,
            rel,
            solen_plugin::PLUGIN_MANIFEST_ICON_URI,
        )
        .await
    }

    /// 统一沙箱内本地光栅图片读取：
    /// - 逐级检查中间路径分量禁止符号链接 + `canonicalize` 边界断言 + Unix `O_NOFOLLOW` 打开句柄；
    /// - 基于已打开 fd 校验普通文件与体积上限，并使用 `AsyncReadExt::take` 严格有界读取；
    /// - 经光栅魔数校验（拒绝 SVG/HTML/非图片）并按 `(scope, plugin_id, raw_ref, len, mtime)` 写入内存 LRU 缓存。
    async fn fetch_sandboxed_image(
        &self,
        scope: &str,
        plugin_id: &str,
        root_dir: &Path,
        rel: &str,
        raw_ref: &str,
    ) -> Result<ProxiedImage, Error> {
        let canonical_root = tokio::fs::canonicalize(root_dir)
            .await
            .map_err(|_| Error::InvalidInput("插件目录不存在或不可访问".to_owned()))?;

        // 逐级检查中间路径分量禁止符号链接，再配合内核级 O_NOFOLLOW 打开文件句柄，消除路径到读取之间的软链 TOCTOU。
        let mut cursor = canonical_root.clone();
        for segment in rel.split('/') {
            cursor.push(segment);
            let sym_meta = tokio::fs::symlink_metadata(&cursor)
                .await
                .map_err(|_| Error::InvalidInput("插件图片不存在或不可访问".to_owned()))?;
            if sym_meta.file_type().is_symlink() {
                return Err(Error::InvalidInput(
                    "插件图片路径包含符号链接，已拒绝读取".to_owned(),
                ));
            }
        }
        let canonical_file = tokio::fs::canonicalize(&cursor)
            .await
            .map_err(|_| Error::InvalidInput("插件图片不存在或不可访问".to_owned()))?;
        if !canonical_file.starts_with(&canonical_root) || canonical_file == canonical_root {
            return Err(Error::InvalidInput(
                "插件图片路径越界，已拒绝读取".to_owned(),
            ));
        }

        let mut open_opts = tokio::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(unix)]
        open_opts.custom_flags(libc::O_NOFOLLOW);
        let file = open_opts
            .open(&canonical_file)
            .await
            .map_err(|_| Error::InvalidInput("打开插件图片失败".to_owned()))?;

        // 仅信任已打开文件描述符上的元数据，杜绝打开前后被替换为目录、设备文件或超大文件。
        let meta = file
            .metadata()
            .await
            .map_err(|err| Error::InvalidInput(format!("读取插件图片元数据失败：{err}")))?;
        if !meta.is_file() {
            return Err(Error::InvalidInput("插件图片目标不是普通文件".to_owned()));
        }
        if meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES as u64 {
            return Err(Error::InvalidInput(format!(
                "插件图片体积 {} 字节超出允许范围",
                meta.len()
            )));
        }

        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let mem_key = format!(
            "plugin:{scope}:{plugin_id}\0{raw_ref}\0{}\0{mtime_nanos}",
            meta.len()
        );
        if let Some((bytes, content_type)) = self
            .memory
            .lock()
            .expect("image_proxy 锁不会中毒")
            .get(&mem_key)
        {
            return Ok(ProxiedImage {
                bytes,
                content_type,
                from_cache: true,
            });
        }

        // 严格有界读取（最多 MAX_IMAGE_BYTES + 1 字节），防止并发增长导致无上限内存分配。
        use tokio::io::AsyncReadExt as _;
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
        file.take((MAX_IMAGE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|err| Error::InvalidInput(format!("读取插件图片失败：{err}")))?;
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            return Err(Error::InvalidInput("插件图片体积超出上限".to_owned()));
        }
        let content_type = detect_safe_image_type(None, &bytes)?;
        self.memory.lock().expect("image_proxy 锁不会中毒").insert(
            mem_key,
            bytes.clone(),
            content_type.clone(),
        );
        Ok(ProxiedImage {
            bytes,
            content_type,
            from_cache: true,
        })
    }
}

enum ReadBodyFailure {
    Reqwest(reqwest::Error),
    TooLarge(u64),
}

impl ReadBodyFailure {
    fn into_error(self) -> Error {
        match self {
            Self::Reqwest(err) => Error::InvalidInput(format!("读取图片数据失败：{err}")),
            Self::TooLarge(len) => Error::InvalidInput(format!(
                "图片体积 {len} 字节超过上限 {MAX_IMAGE_BYTES} 字节"
            )),
        }
    }
}

async fn read_bounded_image_body(
    response: &mut reqwest::Response,
) -> Result<(Vec<u8>, Option<String>), ReadBodyFailure> {
    if let Some(len) = response.content_length()
        && len > MAX_IMAGE_BYTES as u64
    {
        return Err(ReadBodyFailure::TooLarge(len));
    }
    let header_ct = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ReadBodyFailure::Reqwest)? {
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > MAX_IMAGE_BYTES {
            return Err(ReadBodyFailure::TooLarge(next_len as u64));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, header_ct))
}

fn validate_public_host_of(url: Url) -> Result<Url, Error> {
    let host = url
        .host_str()
        .ok_or_else(|| Error::InvalidInput("图片 URL 缺少主机名".to_owned()))?;
    let trimmed = host.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = trimmed.trim_matches(['[', ']']).parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(Error::InvalidInput(format!(
                "图片代理禁止访问私网或本机地址：{host}"
            )));
        }
        return Ok(url);
    }
    if is_restricted_hostname(&trimmed) {
        return Err(Error::InvalidInput(format!(
            "图片代理禁止访问本机或内网域名：{host}"
        )));
    }
    Ok(url)
}

/// 严格校验图片 URL 仅允许 `https://`、无 userinfo、有合法公网主机（拦截本机/内网域名与私网 IP 字面量）。
pub fn parse_and_validate_https_url(raw: &str) -> Result<Url, Error> {
    solen_plugin::validate_https_image_url(raw, "image.url").map_err(Error::InvalidInput)?;
    let url = Url::parse(raw).map_err(|err| Error::InvalidInput(format!("图片地址无效：{err}")))?;
    validate_public_host_of(url)
}

/// 严格校验公网封面图片 URL：允许无凭据的 `http://` 与 `https://` 及合法公网主机（拦截本机/内网/私网/云元数据地址）。
pub fn parse_and_validate_image_url(raw: &str) -> Result<Url, Error> {
    solen_plugin::validate_public_image_url(raw, "image.url").map_err(Error::InvalidInput)?;
    let url = Url::parse(raw).map_err(|err| Error::InvalidInput(format!("图片地址无效：{err}")))?;
    validate_public_host_of(url)
}

fn is_restricted_hostname(lower_host: &str) -> bool {
    lower_host.is_empty()
        || !lower_host.contains('.')
        || lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host == "metadata.goog"
        || lower_host.ends_with(".metadata.goog")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".internal")
        || lower_host.ends_with(".lan")
        || lower_host.ends_with(".home.arpa")
        || lower_host.ends_with(".localdomain")
        || lower_host.ends_with(".nip.io")
        || lower_host.ends_with(".sslip.io")
        || lower_host.ends_with(".xip.io")
        || lower_host.ends_with(".lvh.me")
        || lower_host == "localtest.me"
        || lower_host.ends_with(".localtest.me")
}

/// 域名经本地 DNS 解析后的公网检查：与 [`is_public_ip`] 相同，但放行 `198.18.0.0/15`（Clash/Surge/Sing-box TUN Fake-IP 段；字面 IP 仍由 `is_public_ip` 拦截）。
fn is_dns_resolved_public_ip(ip: IpAddr) -> bool {
    if let IpAddr::V4(v4) = ip {
        let [a, b, ..] = v4.octets();
        if a == 198 && (b == 18 || b == 19) {
            return true;
        }
    }
    is_public_ip(ip)
}

/// 判断给定 IP 是否为允许图片代理访问的公网单播地址（严格拦截回环、私网、链路本地、CGNAT、ULA、多播与保留段）。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_documentation()
    {
        return false;
    }
    // 0.0.0.0/8, 100.64.0.0/10 (CGNAT), 192.0.0.0/24, 198.18.0.0/15 (benchmark), 240.0.0.0/4 (reserved)
    if a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
    {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_ipv4(mapped);
    }
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    let segs = ip.segments();
    let seg0 = segs[0];
    // 0000::/8（含 IPv4-compatible ::/96 与 RFC 2765 ::ffff:0:0:0/96）
    if (seg0 & 0xff00) == 0x0000 {
        return false;
    }
    // 2001::/32 (Teredo) 与 2002::/16 (6to4) 可能封装任意私网 IPv4
    if (seg0 == 0x2001 && segs[1] == 0x0000) || seg0 == 0x2002 {
        return false;
    }
    // fc00::/7 (Unique Local), fe80::/10 (Link-Local), fec0::/10 (Site-Local), 2001:db8::/32 (Documentation)
    if (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xffc0) == 0xfec0
        || (seg0 == 0x2001 && segs[1] == 0x0db8)
    {
        return false;
    }
    // 64:ff9b::/96 (NAT64) 与 100::/64 (Discard) 同样禁止
    if (seg0 == 0x0064 && segs[1] == 0xff9b) || seg0 == 0x0100 {
        return false;
    }
    true
}

fn cache_key_of(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

async fn read_disk_cache(dir: &Path, key: &str) -> Option<(Vec<u8>, String)> {
    let bin_path = dir.join(format!("{key}.bin"));
    let ct_path = dir.join(format!("{key}.ct"));
    let bytes = tokio::fs::read(&bin_path).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        let _ = tokio::fs::remove_file(&bin_path).await;
        let _ = tokio::fs::remove_file(&ct_path).await;
        return None;
    }
    let ct = tokio::fs::read_to_string(&ct_path).await.ok()?;
    let ct = ct.trim().to_owned();
    if ct.is_empty() {
        return None;
    }
    match detect_safe_image_type(Some(&ct), &bytes) {
        Ok(verified_ct) => Some((bytes, verified_ct)),
        Err(_) => {
            let _ = tokio::fs::remove_file(&bin_path).await;
            let _ = tokio::fs::remove_file(&ct_path).await;
            None
        }
    }
}

async fn write_disk_cache(dir: &Path, key: &str, bytes: &[u8], content_type: &str) {
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let bin_tmp = dir.join(format!("{key}.{pid}.{seq}.bin.tmp"));
    let bin_dst = dir.join(format!("{key}.bin"));
    let ct_tmp = dir.join(format!("{key}.{pid}.{seq}.ct.tmp"));
    let ct_dst = dir.join(format!("{key}.ct"));
    if tokio::fs::write(&bin_tmp, bytes).await.is_ok() {
        if tokio::fs::rename(&bin_tmp, &bin_dst).await.is_err() {
            let _ = tokio::fs::remove_file(&bin_tmp).await;
            return;
        }
    } else {
        let _ = tokio::fs::remove_file(&bin_tmp).await;
        return;
    }
    if tokio::fs::write(&ct_tmp, content_type.as_bytes())
        .await
        .is_ok()
    {
        if tokio::fs::rename(&ct_tmp, &ct_dst).await.is_err() {
            let _ = tokio::fs::remove_file(&ct_tmp).await;
        }
    } else {
        let _ = tokio::fs::remove_file(&ct_tmp).await;
    }
    prune_disk_cache_if_needed(dir).await;
}

async fn prune_disk_cache_if_needed(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let mut bins: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("bin") {
            let modified = entry
                .metadata()
                .await
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            bins.push((modified, path));
        }
    }
    if bins.len() <= DISK_CACHE_MAX_ENTRIES {
        return;
    }
    bins.sort_by_key(|(ts, _)| *ts);
    let remove_count = bins.len().saturating_sub(DISK_CACHE_MAX_ENTRIES);
    for (_, bin_path) in bins.into_iter().take(remove_count) {
        let ct_path = bin_path.with_extension("ct");
        let _ = tokio::fs::remove_file(&bin_path).await;
        let _ = tokio::fs::remove_file(&ct_path).await;
    }
}

fn effective_proxy_url(proxy: &Proxy, url: &Url) -> Result<Option<Url>, Error> {
    match proxy {
        Proxy::Direct => Ok(None),
        Proxy::Url(u) => Ok(Some(u.clone())),
        Proxy::System => match hs_m3u8_core::system_proxy() {
            Ok(Some(sys)) => Ok(sys.proxy_for(url).cloned()),
            Ok(None) => Ok(None),
            Err(err) => Err(Error::InvalidInput(format!("读取系统代理失败：{err}"))),
        },
    }
}

/// 校验图片响应的 `Content-Type` 与字节魔数，仅放行安全光栅图片格式（显式拒绝 SVG/HTML）。
pub fn detect_safe_image_type(header_ct: Option<&str>, bytes: &[u8]) -> Result<String, Error> {
    if bytes.is_empty() {
        return Err(Error::InvalidInput("图片响应内容为空".to_owned()));
    }
    if let Some(ct) = header_ct {
        let lower = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if lower.contains("svg") || lower.starts_with("text/") || lower.contains("html") {
            return Err(Error::InvalidInput(format!(
                "图片代理拒绝非光栅内容类型：{lower}"
            )));
        }
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok("image/jpeg".to_owned());
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Ok("image/png".to_owned());
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp".to_owned());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Ok("image/gif".to_owned());
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if matches!(brand, b"avif" | b"avis" | b"mif1" | b"heic") {
            return Ok("image/avif".to_owned());
        }
    }
    Err(Error::InvalidInput(
        "图片代理仅支持 JPEG / PNG / WebP / GIF / AVIF 光栅图像".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_filter_blocks_all_private_and_loopback_ranges() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "2002:7f00:0001::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "2001:db8::1",
            "64:ff9b::1.1.1.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "{blocked} 应被拦截");
        }
        for allowed in ["1.1.1.1", "8.8.8.8", "140.82.121.4", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "{allowed} 应被放行");
        }
    }

    #[test]
    fn url_and_image_magic_validation_rejects_http_userinfo_and_svg() {
        assert!(parse_and_validate_https_url("http://example.org/a.png").is_err());
        assert!(parse_and_validate_https_url("https://user:pass@example.org/a.png").is_err());
        assert!(parse_and_validate_https_url("https://127.0.0.1/a.png").is_err());
        assert!(parse_and_validate_https_url("https://[::1]/a.png").is_err());
        assert!(parse_and_validate_https_url("https://localhost/a.png").is_err());
        assert!(parse_and_validate_https_url("https://api.localhost/a.png").is_err());
        assert!(parse_and_validate_https_url("https://nas.local/a.png").is_err());
        assert!(parse_and_validate_https_url("https://intranet/a.png").is_err());
        assert!(parse_and_validate_https_url("https://cdn.example.org/poster.jpg").is_ok());

        // 公网封面图片放行无凭据 http:// 与 https://，仍严禁私网/回环/云元数据与 userinfo
        assert!(parse_and_validate_image_url("http://cdn.example.org/poster.jpg").is_ok());
        assert!(parse_and_validate_image_url("https://cdn.example.org/poster.jpg").is_ok());
        assert!(parse_and_validate_image_url("http://user:pass@cdn.example.org/p.jpg").is_err());
        assert!(parse_and_validate_image_url("http://127.0.0.1/p.jpg").is_err());
        assert!(parse_and_validate_image_url("http://169.254.169.254/p.jpg").is_err());
        assert!(parse_and_validate_image_url("http://192.168.1.1/p.jpg").is_err());
        assert!(parse_and_validate_image_url("http://localhost/p.jpg").is_err());
        assert!(parse_and_validate_image_url("http://nas.local/p.jpg").is_err());

        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
        assert!(detect_safe_image_type(Some("image/svg+xml"), svg).is_err());

        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        assert_eq!(
            detect_safe_image_type(Some("image/png"), &png).unwrap(),
            "image/png"
        );
    }

    #[tokio::test]
    async fn disk_and_memory_cache_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "solen-img-proxy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proxy = ImageProxy::new(Some(dir.clone()));
        let url = "https://cdn.example.org/cached.png";
        let key = cache_key_of(url);
        let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        write_disk_cache(&dir, &key, &png, "image/png").await;

        let first = proxy.fetch(url, &Proxy::Direct).await.unwrap();
        assert!(first.from_cache);
        assert_eq!(first.bytes, png);
        assert_eq!(first.content_type, "image/png");

        assert!(parse_and_validate_image_url("https://metadata.goog/x.png").is_err());
        assert!(parse_and_validate_https_url("https://metadata.goog/x.png").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plugin_cache_image_enforces_sandbox_and_magic() {
        let base = std::env::temp_dir().join(format!(
            "solen-plugin-cache-img-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache_dir = base.join("cache");
        let avatars_dir = cache_dir.join("avatars");
        std::fs::create_dir_all(&avatars_dir).unwrap();
        let outside_secret = base.join("secret.jpg");
        let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        std::fs::write(&outside_secret, &jpeg).unwrap();
        std::fs::write(avatars_dir.join("ok.jpg"), &jpeg).unwrap();
        std::fs::write(
            avatars_dir.join("bad.svg"),
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
        )
        .unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_secret, avatars_dir.join("escape.jpg")).unwrap();

        let proxy = ImageProxy::new(None);
        let ok = proxy
            .fetch_plugin_cache("demo", &cache_dir, "cache://avatars/ok.jpg")
            .await
            .unwrap();
        assert_eq!(ok.content_type, "image/jpeg");
        assert_eq!(ok.bytes, jpeg);

        assert!(
            proxy
                .fetch_plugin_cache("demo", &cache_dir, "cache://../secret.jpg")
                .await
                .is_err()
        );
        assert!(
            proxy
                .fetch_plugin_cache("demo", &cache_dir, "cache://avatars/bad.svg")
                .await
                .is_err()
        );
        #[cfg(unix)]
        assert!(
            proxy
                .fetch_plugin_cache("demo", &cache_dir, "cache://avatars/escape.jpg")
                .await
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
