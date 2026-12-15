//! BT 的公共 tracker 列表（ngosang/trackerslist 的 `trackers_best_ip.txt` + `trackers_all_http.txt` +
//! `trackers_all_https.txt` 合并去重）：补给不是私有的种子，多一条找节点的路，在 UDP 受限或代理仅通 TCP/HTTP 的网络里
//! 尤其要紧。列表在数据目录持久化缓存（启动即用、后台刷新），补的不随种子存下（见
//! [`solen_torrent::Session::add_trackers`]），每次加入会话时补当时的列表。

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hs_m3u8_core::{Engine, Proxy, Source, Url};

/// 列表的镜像来源前缀，依次试，取到一个即止：jsDelivr CDN、GitHub Pages、GitHub 原始文件。
const MIRRORS: [&str; 3] = [
    "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/",
    "https://ngosang.github.io/trackerslist/",
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/",
];

/// 合并拉取的三份列表文件名：纯 IP 最佳列表（抗 DNS 污染）+ 全部 HTTP + 全部 HTTPS（代理无 UDP 时走 TCP）。
const LIST_FILES: [&str; 3] = [
    "trackers_best_ip.txt",
    "trackers_all_http.txt",
    "trackers_all_https.txt",
];

/// 默认网络下的三组公共 tracker 来源（每组为同一列表文件的多个镜像地址）。
pub(crate) fn internet_source_groups() -> Vec<Vec<Url>> {
    LIST_FILES
        .iter()
        .map(|file| {
            MIRRORS
                .iter()
                .map(|prefix| {
                    Url::parse(&format!("{prefix}{file}")).expect("列表的来源是写死的有效地址")
                })
                .collect()
        })
        .collect()
}

/// 单份列表最多多少字节：超过即不是这份列表。
const LIMIT: u64 = 256 << 10;
/// 每个来源最多试几次、每次最多多久：连不上的来源尽快换下一个，外面还有隔一阵再取的退避。
const ATTEMPTS: NonZeroU32 = NonZeroU32::new(2).unwrap();
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 没取到时第一次隔多久再取，之后每次翻倍，最多隔 [`LAST_RETRY`]。
pub(crate) const FIRST_RETRY: Duration = Duration::from_secs(60);
pub(crate) const LAST_RETRY: Duration = Duration::from_secs(30 * 60);
/// 报错时最多引用列表里一行的多少个字符：取到的不是列表时（如网页）那一行可能很长。
const QUOTED: usize = 80;

/// 公共 tracker 列表的状况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublicTrackers {
    /// 不补：没有列表的来源（只用于测试）
    Off,
    /// 还没开始取：BT 会话还没建
    Idle,
    Fetching,
    /// 取到了：tracker 的地址，去重、保持列表里的顺序，至少一个
    Ready(Arc<[String]>),
    /// 这次没取到，为原因（各来源的原因以「；」相连）；隔一阵再取
    Failed(String),
}

/// 从 `sources` 依次试单个列表的各个镜像地址，经代理 `proxy`，每个来源最多试 [`ATTEMPTS`] 次、每次最多
/// [`REQUEST_TIMEOUT`]；都没取到时为各来源的原因。
pub(crate) async fn fetch(
    engine: &Engine,
    sources: &[Url],
    proxy: &Proxy,
) -> Result<Vec<String>, String> {
    let mut failures = Vec::new();
    for url in sources {
        let mut source = Source::new(url.clone());
        source.http.proxy = proxy.clone();
        source.http.retry.attempts = ATTEMPTS;
        source.http.timeouts.request = REQUEST_TIMEOUT;
        let fetched = match engine.fetch(&source, LIMIT).await {
            Ok(fetched) => parse(&fetched.body).map_err(|why| format!("{url} 取到的{why}")),
            Err(error) => Err(error.to_string()),
        };
        match fetched {
            Ok(trackers) => return Ok(trackers),
            Err(why) => failures.push(why),
        }
    }
    Err(failures.join("；"))
}

/// 分组并发拉取公共 tracker 列表的结果：保留仍失败的分组供调用方经备用代理补拉或后续重试。
pub(crate) struct MergedFetch {
    /// 成功拉取并按组顺序去重后的 tracker 地址
    pub trackers: Vec<String>,
    /// 未能成功拉取的分组（保持原顺序）
    pub failed_groups: Vec<Vec<Url>>,
    /// 各失败分组对应的错误说明
    pub errors: Vec<String>,
}

/// 将 `extra` 按原有顺序合并进 `base`，跳过已存在的条目。
pub(crate) fn merge_dedup(base: &mut Vec<String>, extra: impl IntoIterator<Item = String>) {
    for url in extra {
        if !base.iter().any(|known| known == &url) {
            base.push(url);
        }
    }
}

/// 并发拉取多组列表（每组内按镜像顺序回退），将成功拉取的列表按组顺序合并去重并记录失败分组。
pub(crate) async fn fetch_groups(
    engine: &Engine,
    groups: &[Vec<Url>],
    proxy: &Proxy,
) -> MergedFetch {
    if groups.is_empty() {
        return MergedFetch {
            trackers: Vec::new(),
            failed_groups: Vec::new(),
            errors: vec!["没有公共 tracker 列表来源".to_owned()],
        };
    }
    let mut handles = Vec::with_capacity(groups.len());
    for group in groups {
        let engine = engine.clone();
        let group = group.clone();
        let proxy = proxy.clone();
        handles.push(tokio::spawn(
            async move { fetch(&engine, &group, &proxy).await },
        ));
    }
    let mut trackers = Vec::new();
    let mut failed_groups = Vec::new();
    let mut errors = Vec::new();
    for (group, handle) in groups.iter().zip(handles) {
        match handle.await {
            Ok(Ok(list)) => merge_dedup(&mut trackers, list),
            Ok(Err(why)) => {
                failed_groups.push(group.clone());
                errors.push(why);
            }
            Err(error) => {
                failed_groups.push(group.clone());
                errors.push(error.to_string());
            }
        }
    }
    MergedFetch {
        trackers,
        failed_groups,
        errors,
    }
}

/// 从缓存文件读出上次成功拉取的公共 tracker 列表；文件不存在或内容无效时返回 `None`。
pub(crate) fn load_cache(path: &Path) -> Option<Vec<String>> {
    let body = std::fs::read(path).ok()?;
    parse(&body).ok()
}

/// 生成进程内唯一临时文件名用的递增序号，避免并发写缓存互相踩踏。
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 将成功拉取的公共 tracker 列表原子写入缓存文件（先写独立临时文件再替换）。
pub(crate) fn save_cache(path: &Path, trackers: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("public_trackers.txt");
    let tmp = path.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
    let content = trackers.join("\n") + "\n";
    std::fs::write(&tmp, content.as_bytes())?;
    if let Err(error) = std::fs::rename(&tmp, path) {
        // Windows 上 rename 不能直接覆盖已存在文件，先移除旧缓存再重命名
        if path.exists() {
            let _ = std::fs::remove_file(path);
            if std::fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// 读出列表：UTF-8 的文字，每行一个 tracker 的地址（udp、http 或 https，有主机），空行不算；去重，保持顺序。有一行
/// 不是 tracker 的地址、或一个也没有时为原因：取到的不是这份列表（如出错的网页），整份不用。
pub(crate) fn parse(body: &[u8]) -> Result<Vec<String>, String> {
    let text = std::str::from_utf8(body).map_err(|_| "不是 UTF-8 的文字".to_owned())?;
    let mut trackers: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let tracker = Url::parse(line)
            .ok()
            .filter(|url| matches!(url.scheme(), "udp" | "http" | "https") && url.host().is_some());
        if tracker.is_none() {
            let quoted: String = line.chars().take(QUOTED).collect();
            let more = if quoted.len() < line.len() { "…" } else { "" };
            return Err(format!(
                "不是 tracker 列表：「{quoted}{more}」不是 tracker 的地址"
            ));
        }
        if !trackers.iter().any(|known| known == line) {
            trackers.push(line.to_owned());
        }
    }
    if trackers.is_empty() {
        return Err("tracker 列表是空的".to_owned());
    }
    Ok(trackers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_read_line_by_line() {
        let body = b"udp://93.158.213.92:1337/announce\n\nhttp://211.75.205.187:80/announce\r\n\
                     udp://93.158.213.92:1337/announce\n";
        assert_eq!(
            parse(body).unwrap(),
            [
                "udp://93.158.213.92:1337/announce",
                "http://211.75.205.187:80/announce"
            ]
        );
    }

    #[test]
    fn anything_else_is_refused_whole() {
        assert!(parse(b"\n \n").unwrap_err().contains("空的"));
        assert!(parse(&[0xff, 0xfe]).unwrap_err().contains("UTF-8"));
        let page = format!(
            "udp://93.158.213.92:1337/announce\n<html>{}</html>",
            "x".repeat(200)
        );
        let why = parse(page.as_bytes()).unwrap_err();
        assert!(why.contains("<html>") && why.ends_with("…」不是 tracker 的地址"));
        assert!(parse(b"wss://tracker.example/announce").is_err());
        assert!(parse(b"udp:announce").is_err());
    }

    #[test]
    fn cache_round_trips_and_rejects_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("solen-pub-trackers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("public_trackers.txt");
        assert!(load_cache(&path).is_none());
        let list = vec![
            "udp://93.158.213.92:1337/announce".to_owned(),
            "https://tracker.example/announce".to_owned(),
            "http://211.75.205.187:80/announce".to_owned(),
        ];
        save_cache(&path, &list).unwrap();
        assert_eq!(load_cache(&path).unwrap(), list);
        std::fs::write(&path, b"<html>not a tracker list</html>").unwrap();
        assert!(load_cache(&path).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn internet_groups_cover_best_ip_http_and_https() {
        let groups = internet_source_groups();
        assert_eq!(groups.len(), 3);
        assert!(groups[0][0].as_str().ends_with("trackers_best_ip.txt"));
        assert!(groups[1][0].as_str().ends_with("trackers_all_http.txt"));
        assert!(groups[2][0].as_str().ends_with("trackers_all_https.txt"));
    }
}
