//! 检测 BT 用的网络：DHT（直连与经 BT 代理）、UDP 的 tracker、IPv6、监听与端口映射、外部连入，各下结论，再按「BT
//! 现在经不经代理」给一句建议。只发握手类的包（DHT 的 ping 与 find_node、BEP 15 的 connect，事务号随机），不带任何
//! 种子的信息哈希。探测与下结论分开：各探测函数量出 [`Measured`]（由 [`crate::Handle::check_network`] 汇总），
//! [`report`] 只照它下结论。

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, Hasher as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hs_m3u8_core::Url;
use tokio::net::UdpSocket;

use crate::diagnosis::CheckLevel;
use crate::language::{ReportText, diagnostic};
use crate::socks::{ProxyCheck, UdpRelay};

/// 内置默认 DHT 引导节点（已按冷启动实测验证）：BT 会话默认照它引导 DHT，探 BT 代理与网络检测也问它们。
pub(crate) const DHT_BOOTSTRAP: [(&str, u16); 5] = [
    ("dht.libtorrent.org", 25401),
    ("router.bt.ouinet.work", 6881),
    ("router.bittorrent.com", 6881),
    ("router.utorrent.com", 6881),
    ("dht.transmissionbt.com", 6881),
];

/// 内置默认 DHT 引导节点的字符串列表（`主机:端口`），供界面默认展示。
pub fn default_dht_bootstrap_nodes() -> Vec<String> {
    DHT_BOOTSTRAP
        .iter()
        .map(|(host, port)| format!("{host}:{port}"))
        .collect()
}

/// 将用户自定义的 DHT 引导节点解析为 `(host, port)` 列表；为空时返回内置默认引导节点。
pub(crate) fn resolve_dht_bootstrap(custom: &[String]) -> Vec<(String, u16)> {
    let parsed: Vec<(String, u16)> = custom
        .iter()
        .filter_map(|entry| crate::settings::parse_dht_bootstrap_node(entry).ok())
        .collect();
    if parsed.is_empty() {
        DHT_BOOTSTRAP
            .iter()
            .map(|&(host, port)| (host.to_owned(), port))
            .collect()
    } else {
        parsed
    }
}

/// 将 `(host, port)` 引导节点列表格式化为 libtorrent `dht_bootstrap_nodes` 逗号分隔字符串。
pub(crate) fn format_dht_bootstrap(hosts: &[(String, u16)]) -> String {
    hosts
        .iter()
        .map(|(host, port)| {
            if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}
/// 解析一个引导节点最多等多久。
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(3);
/// 每一轮发出后等回应多久；没回的再发一次、再等这么久（UDP 会丢包）。DHT 节点与 tracker 正常都在一两秒内回。
const REPLY_WAIT: Duration = Duration::from_secs(2);
/// 从引导节点要来的普通节点最多 ping 多少个：样本太少时回应率不可信。
const NODES_PINGED: usize = 32;

/// 问了几个、回了几个。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ratio {
    pub asked: usize,
    pub replied: usize,
}

/// 一路 UDP 的通畅程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Health {
    /// 普通 DHT 节点至少四分之一回应（节点表里常有已下线的，正常网络也回不满），且至少问了 8 个
    Healthy,
    /// 介于两者之间，或样本太少：再测一次
    Uncertain,
    /// 普通节点至多十分之一回应，引导节点（运营稳定的服务器）也至多一半回应
    Blocked,
    /// 解析不出引导节点的地址，没测
    Untested,
}

/// 一次 DHT 探测量到的。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Dht {
    /// 解析得出的引导节点（`asked`）与回了的
    pub bootstrap: Ratio,
    /// 解析不出地址的引导节点
    pub unresolved: usize,
    /// 引导节点给的普通节点
    pub nodes: Ratio,
    /// 回应里写的「对方看到的本机地址」（BEP 42 的 ip），至少两个回应一致才算
    pub external: Option<IpAddr>,
    /// 引导节点（有的）解析成了 198.18.0.0/15：系统里的 TUN 代理（fake-ip）接管了，「直连」其实经它
    pub tun: bool,
    /// 有引导节点解析成了真实地址（不在 198.18.0.0/15 里）
    pub real: bool,
    /// 收发本身出的错（见 [`Udp::exchange`]）；有时上面的回应数不可信
    pub failure: Option<String>,
}

impl Dht {
    pub(crate) fn health(&self) -> Health {
        let (nodes, bootstrap) = (self.nodes, self.bootstrap);
        if bootstrap.asked == 0 {
            Health::Untested
        } else if nodes.asked >= 8 && nodes.replied * 4 >= nodes.asked {
            Health::Healthy
        } else if nodes.replied * 10 <= nodes.asked && bootstrap.replied * 2 <= bootstrap.asked {
            Health::Blocked
        } else {
            Health::Uncertain
        }
    }
}

/// BT 会话报的监听与端口映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Session {
    /// 在监听的端口；0 为完全没监听上
    pub listen_port: u16,
    /// 监听失败原因（完全未监听，或部分协议如 UDP / IPv6 端口冲突）
    pub listen_error: Option<String>,
    pub mapping: Mapping,
    /// 有过节点从外面连进来
    pub incoming: bool,
    /// 本机默认出接口 IPv4 位于 RFC 6598 CGNAT（100.64.0.0/10）地址段
    pub cgnat_local: bool,
}

/// 路由器的端口映射（区分 TCP 与 UDP）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mapping {
    /// TCP 与 UDP 均映射成功（分别记录外部端口）
    Mapped { tcp: u16, udp: u16 },
    /// 仅映射成功了其中一种协议
    Partial {
        tcp: Option<u16>,
        udp: Option<u16>,
        error: Option<String>,
    },
    /// 路由器回了失败，为说明
    Failed(String),
    /// 还没有结果
    Pending,
}

/// 经 BT 代理量到的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proxied {
    /// 去掉凭据的地址
    pub address: String,
    pub check: ProxyCheck,
    /// 经它的 DHT；用不了时为 None
    pub dht: Option<Dht>,
}

/// 检测量到的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Measured {
    pub dht: Dht,
    /// UDP 的 tracker 握手；没测成时为原因（公共 tracker 列表还没取到、收发出错等）
    pub trackers: Result<Ratio, ReportText>,
    /// IPv6：没有公网地址时为 None；有时为 IPv6 的 DHT 引导节点（解析不出的不算），没测成（开不了套接字、收发出错）
    /// 时为原因
    pub ipv6: Option<Result<Ratio, String>>,
    /// 设了 BT 代理时
    pub proxy: Option<Proxied>,
    /// BT 会话的；还没建（没用过 BT）时为 None
    pub session: Option<Session>,
}

/// 检测的一项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetItem {
    Dht,
    UdpTrackers,
    Ipv6,
    Proxy,
    Incoming,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetCheck {
    pub item: NetItem,
    pub level: CheckLevel,
    pub text: ReportText,
}

/// 检测的结果：各项与一句总的建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkReport {
    pub checks: Vec<NetCheck>,
    pub verdict: ReportText,
}

/// 设了 BT 代理而经它的引导节点一个都没回、直连的却有回的：代理接了 UDP 转发却没转发出去（节点不支持 UDP 等）。引导
/// 节点解析成了 TUN 代理的假地址时（见 [`Dht::tun`]，假地址经别的代理本来就到不了）、经代理收发出错时（原因另有）不下
/// 这个结论。
pub(crate) fn drops_udp(direct: &Dht, proxied: &Dht) -> bool {
    !proxied.tun
        && proxied.failure.is_none()
        && direct.bootstrap.replied > 0
        && proxied.bootstrap.asked > 0
        && proxied.bootstrap.replied == 0
}

/// 代理接了 UDP 转发却没转发出去时的说明。
pub(crate) const DROPS_UDP: &str =
    "代理未能转发 UDP，当前仅走 HTTP / TCP（已自动关闭出站 uTP），请更换节点或在代理中开启 UDP";

/// 经代理问的 DHT 引导节点被 TUN 代理解析成假地址、一个都没回时的说明。libtorrent 解析引导节点同样用本机的 DNS，
/// 拿到的也是这些假地址。
pub(crate) static PROXY_FAKE_IP: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let hosts: Vec<&str> = DHT_BOOTSTRAP.iter().map(|(host, _)| *host).collect();
    format!(
        "DHT 引导节点被系统中的 TUN 代理解析为虚假地址（198.18.0.0/15），使用此代理时无响应。请在 TUN 代理中把 {} 排除出 fake-ip 并重启 Solen，或改用 TUN 代理的 SOCKS 端口；已使用该端口时，请更换节点或开启 UDP",
        hosts.join("、")
    )
});

/// TUN 代理的 fake-ip 改好之后、BT 还拿着之前解析到的假地址时的说明（见 [`crate::torrent::Bt::set_proxy_check`]）。
pub(crate) const RESTART_AFTER_FAKE_IP: &str = "DHT 引导节点的地址需要重新解析，请重启 Solen";

/// 经代理问的引导节点解析得怎样；没量（握手没成）或一个都没解析出来时都为假。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Resolved {
    /// 有解析成 TUN 的假地址的
    pub fake: bool,
    /// 有解析成真实地址的
    pub real: bool,
}

pub(crate) fn resolved(through: &Result<Dht, ProxyCheck>) -> Resolved {
    match through {
        Ok(through) => Resolved {
            fake: through.tun,
            real: through.real,
        },
        Err(_) => Resolved::default(),
    }
}

/// 经 BT 代理问 DHT 引导节点（`through` 为经它量到的，握手或申请转发 UDP 没成时为 [`crate::socks::associate`] 的
/// 结论）的结论，网络检测与后台看护记进 BT 引擎的都照它：只看经代理的，不拿直连的比。收发出错、引导节点一个都没回为
/// [`ProxyCheck::Silent`]（解析成 TUN 的假地址时说明为 [`PROXY_FAKE_IP`]）。引导节点都解析不出、没问成时握手成了即
/// 算能用。
pub(crate) fn judge_proxy(through: &Result<Dht, ProxyCheck>) -> ProxyCheck {
    match through {
        Err(check) => check.clone(),
        Ok(Dht {
            failure: Some(why), ..
        }) => ProxyCheck::Silent(why.clone()),
        Ok(through) if through.bootstrap.asked == 0 => ProxyCheck::Usable,
        Ok(through) if through.bootstrap.replied == 0 => ProxyCheck::Silent(if through.tun {
            PROXY_FAKE_IP.clone()
        } else {
            PROXY_SILENT.to_owned()
        }),
        Ok(_) => ProxyCheck::Usable,
    }
}

/// 经 BT 代理 `url` 探 DHT：握手、申请转发 UDP，再经它向引导节点 `hosts` 要节点（`hosts` 为空时只握手）。握手或申请
/// 没成时内层为 [`crate::socks::associate`] 的结论；开不了本机的 UDP 套接字时为外层的错。
pub(crate) async fn through_proxy(
    url: &Url,
    hosts: &[(String, u16)],
) -> std::io::Result<Result<Dht, ProxyCheck>> {
    let relay = match crate::socks::associate(url).await {
        Ok(relay) => relay,
        Err(check) => return Ok(Err(check)),
    };
    let udp = match Udp::via(relay).await? {
        Ok(udp) => udp,
        Err(why) => {
            return Ok(Ok(Dht {
                failure: Some(why),
                ..Dht::default()
            }));
        }
    };
    let (found, unresolved) = bootstrap(hosts, false).await;
    Ok(Ok(dht(&udp, &found, unresolved).await))
}

/// 经代理问 DHT 引导节点一个都没回时的说明（只经代理问，分不清是代理还是网络的问题）。
pub(crate) const PROXY_SILENT: &str =
    "使用代理时 DHT 引导节点无响应，代理可能未转发 UDP，当前仅走 HTTP / TCP（已自动关闭出站 uTP）";

/// 后台看着 BT 代理时探它（只经代理发包，不从本机直连发）：握手、申请转发 UDP，再经它向引导节点 `hosts` 各发一个
/// find_node（不 ping 别的节点），照 [`judge_proxy`] 下结论，并给出引导节点解析得怎样。开不了本机的 UDP 套接字时也
/// 算用不了，原因写明。
pub(crate) async fn probe_proxy(url: &Url, hosts: &[(String, u16)]) -> (ProxyCheck, Resolved) {
    let relay = match crate::socks::associate(url).await {
        Ok(relay) => relay,
        Err(check) => return (check, Resolved::default()),
    };
    let udp = match Udp::via(relay).await {
        Ok(Ok(udp)) => udp,
        Ok(Err(why)) => return (ProxyCheck::Silent(why), Resolved::default()),
        Err(error) => {
            return (
                ProxyCheck::Silent(format!("无法打开 UDP 套接字：{error}")),
                Resolved::default(),
            );
        }
    };
    let (found, unresolved) = bootstrap(hosts, false).await;
    let requests: Vec<_> = found.iter().map(|to| (*to, krpc("find_node"))).collect();
    let exchanged = udp.exchange(&requests, is_krpc_reply).await;
    let through = Ok(Dht {
        bootstrap: Ratio {
            asked: found.len(),
            replied: exchanged.replies.len(),
        },
        unresolved,
        nodes: Ratio::default(),
        external: None,
        tun: found.iter().any(fake_ip),
        real: found.iter().any(|address| !fake_ip(address)),
        failure: exchanged.failure,
    });
    (judge_proxy(&through), resolved(&through))
}

/// 198.18.0.0/15 里的地址：TUN 代理（fake-ip）给域名的假地址。
fn fake_ip(address: &SocketAddr) -> bool {
    match address.ip() {
        IpAddr::V4(ip) => ip.octets()[0] == 198 && (ip.octets()[1] & 0xfe) == 18,
        IpAddr::V6(_) => false,
    }
}

/// 照量到的下结论。
pub(crate) fn report(measured: &Measured) -> NetworkReport {
    let check = |item, level, text: ReportText| NetCheck { item, level, text };
    let dht = &measured.dht;
    // 收发出错时回应数不可信
    let direct = if dht.failure.is_some() {
        Health::Uncertain
    } else {
        dht.health()
    };
    let tun = if dht.tun {
        diagnostic!(
            "；系统中的 TUN 代理已接管网络，「直连」实际经过该代理",
            "；系統中的 TUN 代理已接管網路，「直接連線」實際經過該代理",
            ". Direct traffic passes through the system TUN proxy."
        )
    } else {
        ReportText::default()
    };
    let mut checks = vec![match direct {
        _ if dht.failure.is_some() => check(
            NetItem::Dht,
            CheckLevel::Bad,
            diagnostic!(
                "直连的 DHT 检测未完成：{}",
                "直接連線的 DHT 檢測未完成：{}",
                "Direct DHT test incomplete · {}",
                dht.failure.as_deref().unwrap_or_default()
            ),
        ),
        Health::Untested => check(
            NetItem::Dht,
            CheckLevel::Warn,
            diagnostic!(
                "无法解析 DHT 引导节点的地址，未检测 DHT，请检查 DNS",
                "無法解析 DHT 引導節點的位址，未檢測 DHT，請檢查 DNS",
                "Could not resolve DHT bootstrap nodes. Check DNS."
            ),
        ),
        Health::Healthy => check(
            NetItem::Dht,
            CheckLevel::Ok,
            diagnostic!(
                tun,
                "直连的 DHT 正常：{} 个节点中 {} 个响应{tun}",
                "直接連線的 DHT 正常：{} 個節點中 {} 個回應{tun}",
                "Direct DHT works. Replies from {1} of {0} nodes{tun}",
                dht.nodes.asked,
                dht.nodes.replied
            ),
        ),
        Health::Uncertain => check(
            NetItem::Dht,
            CheckLevel::Warn,
            diagnostic!(
                tun,
                "直连的 DHT 无法确定：{} 个节点中 {} 个响应（引导节点 {} 个中 {} 个），请重新检测{tun}",
                "直接連線的 DHT 無法確定：{} 個節點中 {} 個回應（引導節點 {} 個中 {} 個），請重新檢測{tun}",
                "Direct DHT inconclusive. Replies from {1} of {0} nodes and {3} of {2} bootstrap nodes. Test again{tun}",
                dht.nodes.asked,
                dht.nodes.replied,
                dht.bootstrap.asked,
                dht.bootstrap.replied
            ),
        ),
        Health::Blocked => check(
            NetItem::Dht,
            CheckLevel::Bad,
            diagnostic!(
                tun,
                "直连的 DHT 大多不通：{} 个节点中 {} 个响应（引导节点 {} 个中 {} 个），UDP 可能被运营商或路由器限制{tun}",
                "直接連線的 DHT 大多不通：{} 個節點中 {} 個回應（引導節點 {} 個中 {} 個），UDP 可能被電信業者或路由器限制{tun}",
                "Direct DHT largely unreachable. Replies from {1} of {0} nodes and {3} of {2} bootstrap nodes. Your ISP or router may restrict UDP{tun}",
                dht.nodes.asked,
                dht.nodes.replied,
                dht.bootstrap.asked,
                dht.bootstrap.replied
            ),
        ),
    }];
    checks.push(match &measured.trackers {
        Err(why) => check(
            NetItem::UdpTrackers,
            CheckLevel::Warn,
            diagnostic!(
                why,
                "UDP tracker 检测失败：{why}",
                "UDP tracker 檢測失敗：{why}",
                "UDP tracker test failed · {why}"
            ),
        ),
        Ok(ratio) if ratio.asked == 0 => check(
            NetItem::UdpTrackers,
            CheckLevel::Warn,
            diagnostic!(
                "公共 tracker 列表中没有可检测的 UDP tracker",
                "公共 tracker 清單中沒有可檢測的 UDP tracker",
                "No UDP trackers to test in the public list"
            ),
        ),
        Ok(ratio) if ratio.replied > 0 => check(
            NetItem::UdpTrackers,
            CheckLevel::Ok,
            diagnostic!(
                "UDP tracker {} 个中 {} 个响应",
                "UDP tracker {} 個中 {} 個回應",
                "UDP tracker replies · {1} of {0}",
                ratio.asked,
                ratio.replied
            ),
        ),
        Ok(ratio) => check(
            NetItem::UdpTrackers,
            CheckLevel::Bad,
            diagnostic!(
                "UDP tracker {} 个均无响应",
                "UDP tracker {} 個均無回應",
                "None of the {} UDP trackers responded",
                ratio.asked
            ),
        ),
    });
    checks.push(match &measured.ipv6 {
        None => check(
            NetItem::Ipv6,
            CheckLevel::Ok,
            diagnostic!("没有公网 IPv6", "沒有公網 IPv6", "No public IPv6 address"),
        ),
        Some(Err(why)) => check(
            NetItem::Ipv6,
            CheckLevel::Warn,
            diagnostic!(
                "有公网 IPv6，IPv6 的 UDP 检测未完成：{why}",
                "有公網 IPv6，IPv6 的 UDP 檢測未完成：{why}",
                "Public IPv6 available. UDP test incomplete · {why}"
            ),
        ),
        Some(Ok(ratio)) if ratio.asked == 0 => check(
            NetItem::Ipv6,
            CheckLevel::Warn,
            diagnostic!(
                "有公网 IPv6，但无法解析引导节点的 IPv6 地址，未检测 IPv6 的 UDP",
                "有公網 IPv6，但無法解析引導節點的 IPv6 位址，未檢測 IPv6 的 UDP",
                "Could not resolve IPv6 bootstrap addresses. IPv6 UDP was not tested."
            ),
        ),
        Some(Ok(ratio)) if ratio.replied > 0 => check(
            NetItem::Ipv6,
            CheckLevel::Ok,
            diagnostic!(
                "有公网 IPv6，IPv6 的 DHT 正常",
                "有公網 IPv6，IPv6 的 DHT 正常",
                "Public IPv6 available. IPv6 DHT works."
            ),
        ),
        Some(Ok(_)) => check(
            NetItem::Ipv6,
            CheckLevel::Warn,
            diagnostic!(
                "有公网 IPv6，但 IPv6 的 UDP 无响应",
                "有公網 IPv6，但 IPv6 的 UDP 無回應",
                "Public IPv6 available but no UDP replies"
            ),
        ),
    });
    // 经代理的：用不了的为大多不通；握手正常而引导节点都解析不出的为没测
    let proxied = measured.proxy.as_ref().map(|proxy| {
        let health = match (&proxy.check, &proxy.dht) {
            (check, _) if check.problem().is_some() => Health::Blocked,
            (_, Some(through)) => through.health(),
            (_, None) => Health::Blocked,
        };
        (proxy, health)
    });
    checks.push(match &proxied {
        None => check(NetItem::Proxy, CheckLevel::Ok, diagnostic!("未设置 BT 代理", "未設定 BT 代理", "No BT proxy configured")),
        Some((proxy, health)) => match (proxy.check.problem(), &proxy.dht, health) {
            (_, Some(through), _) if drops_udp(dht, through) => check(
                NetItem::Proxy,
                CheckLevel::Bad,
                diagnostic!(
                    "BT 代理 {}：{DROPS_UDP}",
                    "BT 代理 {} 未能轉送 UDP，目前僅走 HTTP / TCP（已自動關閉連出 uTP），請更換節點或在代理伺服器中啟用 UDP",
                    "BT proxy {} did not forward UDP. Using HTTP / TCP only (outgoing uTP disabled). Switch nodes or enable UDP on the proxy.",
                    proxy.address
                ),
            ),
            (Some(RESTART_AFTER_FAKE_IP), _, _) => check(
                NetItem::Proxy,
                CheckLevel::Bad,
                diagnostic!("BT 代理 {} 可用，但 DHT 引导节点的地址需要重新解析，请重启 Solen", "BT 代理 {} 可用，但 DHT 引導節點的位址需要重新解析，請重新啟動 Solen", "BT proxy {} works. Restart Solen to resolve DHT bootstrap nodes again.",
                    proxy.address
                ),
            ),
            (Some(PROXY_SILENT), _, _) => check(
                NetItem::Proxy,
                CheckLevel::Bad,
                diagnostic!(
                    "BT 代理 {} 未能转发 UDP（DHT 引导节点无响应），当前仅走 HTTP / TCP（已自动关闭出站 uTP），请更换节点或在代理中开启 UDP",
                    "BT 代理 {} 未能轉送 UDP（DHT 引導節點無回應），目前僅走 HTTP / TCP（已自動關閉連出 uTP），請更換節點或在代理伺服器中啟用 UDP",
                    "BT proxy {} did not forward UDP (no reply from DHT bootstrap nodes). Using HTTP / TCP only (outgoing uTP disabled). Switch nodes or enable UDP on the proxy.",
                    proxy.address
                ),
            ),
            (Some(why), _, _) => check(
                NetItem::Proxy,
                CheckLevel::Bad,
                diagnostic!("BT 代理 {} 不可用：{why}", "BT 代理 {} 不可用：{why}", "BT proxy {} unavailable · {why}", proxy.address),
            ),
            (None, _, Health::Untested) => check(
                NetItem::Proxy,
                CheckLevel::Warn,
                diagnostic!("BT 代理 {} 握手正常，但无法解析 DHT 引导节点的地址，未检测 UDP 转发", "BT 代理 {} 握手正常，但無法解析 DHT 引導節點的位址，未檢測 UDP 轉發", "BT proxy {} connected. Could not resolve bootstrap nodes to test UDP forwarding.",
                    proxy.address
                ),
            ),
            (None, Some(through), Health::Healthy) => check(
                NetItem::Proxy,
                CheckLevel::Ok,
                diagnostic!("使用 BT 代理 {} 的 DHT 正常：{} 个节点中 {} 个响应", "使用 BT 代理 {} 的 DHT 正常：{} 個節點中 {} 個回應", "DHT works via BT proxy {0}. Replies from {2} of {1} nodes.",
                    proxy.address, through.nodes.asked, through.nodes.replied
                ),
            ),
            (_, through, _) => {
                let through = through.clone().unwrap_or_default();
                check(
                    NetItem::Proxy,
                    CheckLevel::Warn,
                    diagnostic!("使用 BT 代理 {} 的 DHT 大多不通或无法确定：{} 个节点中 {} 个响应", "使用 BT 代理 {} 的 DHT 大多不通或無法確定：{} 個節點中 {} 個回應", "DHT is limited or inconclusive via BT proxy {0}. Replies from {2} of {1} nodes.",
                        proxy.address, through.nodes.asked, through.nodes.replied
                    ),
                )
            }
        },
    });
    // 出口 IP 与路由器的外网 IPv4 一比即知是不是运营商级 NAT；经 TUN 代理时量到的是代理的出口，不比
    let nat_hint = match dht.external {
        Some(ip) if !dht.tun => diagnostic!(
            "；出口 IP 为 {ip}，未使用 VPN 或全局代理时，与路由器的外网 IPv4 不同即为运营商级 NAT，端口映射无效",
            "；出口 IP 為 {ip}，未使用 VPN 或全局代理時，與路由器的外網 IPv4 不同即為電信業者級 NAT，連接埠對應無效",
            ". External IP · {ip}. Without a VPN or global proxy, a different router WAN IPv4 address indicates carrier-grade NAT. Port mapping will not work."
        ),
        _ => ReportText::default(),
    };
    checks.push(match (&measured.proxy, &measured.session) {
        (Some(_), _) => check(
            NetItem::Incoming,
            CheckLevel::Ok,
            diagnostic!("使用 BT 代理时不映射端口、不接受外部连入", "使用 BT 代理時不對應連接埠、不接受外部連入", "Port mapping and incoming connections are off when using a BT proxy."),
        ),
        (None, None) => check(
            NetItem::Incoming,
            CheckLevel::Warn,
            diagnostic!("尚未使用过 BT，未检测端口映射与外部连入", "尚未使用過 BT，未檢測連接埠對應與外部連入", "BT has not run yet. Port mapping and incoming connections were not tested."),
        ),
        (None, Some(session)) => {
            match (
                session.listen_port,
                &session.listen_error,
                session.incoming,
                session.cgnat_local,
                &session.mapping,
            ) {
                (0, Some(why), _, _, _) => check(
                    NetItem::Incoming,
                    CheckLevel::Bad,
                    diagnostic!("BT 未监听端口（{why}），外部节点无法连入", "BT 未監聽連接埠（{why}），外部節點無法連入", "No BT listening port ({why}). Incoming connections are unavailable."),
                ),
                (port, Some(why), _, _, _) => check(
                    NetItem::Incoming,
                    CheckLevel::Warn,
                    diagnostic!(
                        "BT 已在端口 {port} 监听，但部分协议绑定冲突（{why}），可能影响外部节点连入",
                        "BT 已在連接埠 {port} 監聽，但部分協定繫結衝突（{why}），可能影響外部節點連入",
                        "BT is listening on port {port}, but some protocols failed to bind ({why}). Incoming peers may be affected."
                    ),
                ),
                (_, None, true, _, _) => check(
                    NetItem::Incoming,
                    CheckLevel::Ok,
                    diagnostic!("已有外部节点连入", "已有外部節點連入", "Incoming connections detected"),
                ),
                (_, None, false, true, _) => check(
                    NetItem::Incoming,
                    CheckLevel::Warn,
                    diagnostic!(
                        "检测到本机处于运营商级 NAT（CGNAT，100.64.0.0/10），IPv4 端口映射无效，外部节点无法经 IPv4 连入；建议开启 IPv6 或使用支持 UDP 的代理",
                        "偵測到本機處於電信業者級 NAT（CGNAT，100.64.0.0/10），IPv4 連接埠對應無效，外部節點無法經 IPv4 連入；建議開啟 IPv6 或使用支援 UDP 的代理",
                        "Detected carrier-grade NAT (CGNAT, 100.64.0.0/10). IPv4 port mapping will not allow incoming peers. Enable IPv6 or use a UDP-capable proxy."
                    ),
                ),
                (_, None, false, false, Mapping::Mapped { tcp, udp }) => {
                    if tcp == udp {
                        check(
                            NetItem::Incoming,
                            CheckLevel::Ok,
                            diagnostic!(nat_hint, "路由器已映射 TCP / UDP 端口（外部 {tcp}），尚无外部节点连入{nat_hint}", "路由器已對應 TCP / UDP 連接埠（外部 {tcp}），尚無外部節點連入{nat_hint}", "External TCP / UDP port {tcp} mapped. No incoming connections yet{nat_hint}"),
                        )
                    } else {
                        check(
                            NetItem::Incoming,
                            CheckLevel::Ok,
                            diagnostic!(nat_hint, "路由器已映射端口（外部 TCP {tcp} / UDP {udp}），尚无外部节点连入{nat_hint}", "路由器已對應連接埠（外部 TCP {tcp} / UDP {udp}），尚無外部節點連入{nat_hint}", "External ports mapped (TCP {tcp} / UDP {udp}). No incoming connections yet{nat_hint}"),
                        )
                    }
                }
                (_, None, false, false, Mapping::Partial { tcp, udp, error }) => {
                    let why_zh = error
                        .as_deref()
                        .map(|e| format!("（{e}）"))
                        .unwrap_or_default();
                    let why_en = error
                        .as_deref()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    match (tcp, udp) {
                        (Some(p), None) => check(
                            NetItem::Incoming,
                            CheckLevel::Warn,
                            diagnostic!(
                                nat_hint,
                                "路由器仅映射了 TCP 端口（外部 {p}），UDP 未映射{why_zh}，建议在路由器手动映射 UDP{nat_hint}",
                                "路由器僅對應了 TCP 連接埠（外部 {p}），UDP 未對應{why_zh}，建議在路由器手動對應 UDP{nat_hint}",
                                "Router mapped TCP port {p} only; UDP is not mapped{why_en}. Forward UDP on your router{nat_hint}"
                            ),
                        ),
                        (None, Some(p)) => check(
                            NetItem::Incoming,
                            CheckLevel::Warn,
                            diagnostic!(
                                nat_hint,
                                "路由器仅映射了 UDP 端口（外部 {p}），TCP 未映射{why_zh}，建议在路由器手动映射 TCP{nat_hint}",
                                "路由器僅對應了 UDP 連接埠（外部 {p}），TCP 未對應{why_zh}，建議在路由器手動對應 TCP{nat_hint}",
                                "Router mapped UDP port {p} only; TCP is not mapped{why_en}. Forward TCP on your router{nat_hint}"
                            ),
                        ),
                        _ => check(
                            NetItem::Incoming,
                            CheckLevel::Warn,
                            diagnostic!(
                                nat_hint,
                                "路由器仅完成部分端口映射{why_zh}，建议在路由器手动映射 TCP / UDP{nat_hint}",
                                "路由器僅完成部分連接埠對應{why_zh}，建議在路由器手動對應 TCP / UDP{nat_hint}",
                                "Partial port mapping{why_en}. Forward both TCP and UDP on your router{nat_hint}"
                            ),
                        ),
                    }
                }
                (_, None, false, false, Mapping::Pending) => check(
                    NetItem::Incoming,
                    CheckLevel::Warn,
                    diagnostic!("路由器尚未响应端口映射", "路由器尚未回應連接埠對應", "No response to the port mapping request yet"),
                ),
                (_, None, false, false, Mapping::Failed(why)) => check(
                    NetItem::Incoming,
                    CheckLevel::Warn,
                    diagnostic!(nat_hint, "路由器未映射端口（{why}），外部节点无法连入{nat_hint}", "路由器未對應連接埠（{why}），外部節點無法連入{nat_hint}", "Port mapping failed ({why}). Incoming connections are unavailable{nat_hint}"),
                ),
            }
        }
    });
    let verdict = match &proxied {
        _ if dht.failure.is_some() => diagnostic!(
            "直连的 DHT 检测未完成，请重新检测",
            "直接連線的 DHT 檢測未完成，請重新檢測",
            "Direct DHT test incomplete. Test again."
        ),
        Some((proxy, _)) if proxy.check.problem() == Some(RESTART_AFTER_FAKE_IP) => {
            diagnostic!(
                "请重启 Solen，详见上方「BT 代理」",
                "請重新啟動 Solen，詳見上方「BT 代理」",
                "Restart Solen. See BT proxy above."
            )
        }
        Some((proxy, _)) if proxy.check.problem() == Some(PROXY_FAKE_IP.as_str()) => {
            diagnostic!(
                "使用 BT 代理的 DHT 不通，与系统中的 TUN 代理有关，详见上方「BT 代理」",
                "使用 BT 代理的 DHT 不通，與系統中的 TUN 代理有關，詳見上方「BT 代理」",
                "The system TUN proxy interferes with DHT over the BT proxy. See details above."
            )
        }
        None => match direct {
            Health::Healthy => diagnostic!(
                "网络正常，BT 可以直连",
                "網路正常，BT 可以直接連線",
                "Network OK. BT can connect directly."
            ),
            Health::Uncertain => diagnostic!(
                "无法确定结果，请重新检测",
                "無法確定結果，請重新檢測",
                "Inconclusive result. Test again."
            ),
            Health::Blocked => {
                diagnostic!(
                    "直连的 UDP 大多不通，DHT 不可用，冷门磁力链接可能无法获取种子信息。可在「BT 代理」中设置支持 UDP 的 SOCKS5 代理",
                    "直接連線的 UDP 大多不通，DHT 不可用，冷門磁力連結可能無法取得種子資訊。可在「BT 代理」中設定支援 UDP 的 SOCKS5 代理",
                    "Direct UDP is limited. DHT is unavailable and some magnets may not load. Choose a SOCKS5 proxy with UDP support under BT proxy."
                )
            }
            Health::Untested => diagnostic!(
                "无法解析 DHT 引导节点，请检查网络与 DNS",
                "無法解析 DHT 引導節點，請檢查網路與 DNS",
                "Could not resolve bootstrap nodes. Check your network and DNS."
            ),
        },
        Some((proxy, health)) => {
            // 改法：没转发 UDP 时换节点或打开 UDP；连不上、被拒时看上面那一项写的原因
            let fix = if matches!(
                proxy.check,
                ProxyCheck::Unreachable(_) | ProxyCheck::Refused(_)
            ) {
                diagnostic!(
                    "详见上方「BT 代理」",
                    "詳見上方「BT 代理」",
                    "see BT proxy above"
                )
            } else {
                diagnostic!(
                    "更换节点或在代理中开启 UDP",
                    "更換節點或在代理中開啟 UDP",
                    "switch nodes or enable UDP on your proxy"
                )
            };
            match (health, direct) {
                (Health::Healthy, Health::Healthy) => {
                    diagnostic!(
                        "BT 代理与直连均正常，可关闭 BT 代理以允许外部节点连入",
                        "BT 代理與直接連線均正常，可關閉 BT 代理以允許外部節點連入",
                        "Both routes work. Turn off the BT proxy to allow incoming connections."
                    )
                }
                (Health::Healthy, _) => diagnostic!(
                    "直连受限，BT 代理正常，建议保持使用 BT 代理",
                    "直接連線受限，BT 代理正常，建議保持使用 BT 代理",
                    "Direct connections are limited. Keep using the working BT proxy."
                ),
                (Health::Uncertain, _) => diagnostic!(
                    "无法确定 BT 代理的结果，请重新检测",
                    "無法確定 BT 代理的結果，請重新檢測",
                    "BT proxy test inconclusive. Test again."
                ),
                (Health::Untested, _) => diagnostic!(
                    "BT 代理握手正常，UDP 检测未完成，详见上方「BT 代理」",
                    "BT 代理握手正常，UDP 檢測未完成，詳見上方「BT 代理」",
                    "BT proxy connected. UDP test incomplete. See details above."
                ),
                (_, Health::Healthy) => {
                    diagnostic!(
                        fix,
                        "BT 代理不通，直连正常，请关闭 BT 代理或修复代理（{fix}）",
                        "BT 代理不通，直接連線正常，請關閉 BT 代理或修復代理（{fix}）",
                        "Direct connections work. Disable or fix the BT proxy ({fix})."
                    )
                }
                (_, Health::Uncertain) => {
                    diagnostic!(
                        fix,
                        "BT 代理不通，直连的结果无法确定，请修复代理（{fix}），或关闭代理后重新检测",
                        "BT 代理不通，直接連線的結果無法確定，請修復代理（{fix}），或關閉代理後重新檢測",
                        "Direct test inconclusive. Fix the BT proxy ({fix}) or disable it and test again."
                    )
                }
                (_, Health::Blocked) => {
                    diagnostic!(
                        fix,
                        "BT 代理不通，直连的 UDP 也大多不通，请修复代理（{fix}）",
                        "BT 代理不通，直接連線的 UDP 也大多不通，請修復代理（{fix}）",
                        "Both the BT proxy and direct UDP are limited. Fix the proxy ({fix})."
                    )
                }
                (_, Health::Untested) => diagnostic!(
                    "BT 代理不通，且无法解析 DHT 引导节点，请检查网络与 DNS",
                    "BT 代理不通，且無法解析 DHT 引導節點，請檢查網路與 DNS",
                    "BT proxy unavailable and bootstrap names unresolved. Check your network and DNS."
                ),
            }
        }
    };
    NetworkReport { checks, verdict }
}

/// `N` 个随机字节：节点 ID、查找目标与事务号，只用于这次探测。用标准库给每个哈希器的随机键，不需要密码学强度。
fn random<const N: usize>() -> [u8; N] {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut out = [0; N];
    for chunk in out.chunks_mut(8) {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let bytes = hasher.finish().to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

/// 发 UDP 包的通道：直连，或经 SOCKS5 代理转发。
pub(crate) struct Udp {
    socket: UdpSocket,
    relay: Option<UdpRelay>,
}

impl Udp {
    /// 直连的 IPv4 或 IPv6 通道。
    pub async fn direct(v6: bool) -> std::io::Result<Udp> {
        let any: IpAddr = if v6 {
            Ipv6Addr::UNSPECIFIED.into()
        } else {
            Ipv4Addr::UNSPECIFIED.into()
        };
        Ok(Udp {
            socket: UdpSocket::bind((any, 0)).await?,
            relay: None,
        })
    }

    /// 经已谈好的 UDP 转发：套接字连到转发地址，只收它发来的，转发端口没开时收包即报错。开不了本机的套接字时为外层的
    /// 错；连不到转发地址（没有到它的路由等）时内层为原因。
    pub async fn via(relay: UdpRelay) -> std::io::Result<Result<Udp, String>> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        if let Err(error) = socket.connect(relay.address).await {
            return Ok(Err(format!(
                "发不到代理的 UDP 转发地址 {}：{error}",
                relay.address
            )));
        }
        Ok(Ok(Udp {
            socket,
            relay: Some(relay),
        }))
    }

    /// 发一个包。直连时发往单个节点发不出（网络不可达等）算那个节点没回，不报错；经代理时都发往代理的转发地址，发不
    /// 出即经不了代理，为原因。
    async fn send(&self, to: SocketAddr, data: &[u8]) -> Result<(), String> {
        match (&self.relay, to) {
            (None, _) => {
                let _unreachable = self.socket.send_to(data, to).await;
                Ok(())
            }
            (Some(relay), SocketAddr::V4(to)) => {
                let mut wrapped = vec![0, 0, 0, 1];
                wrapped.extend_from_slice(&to.ip().octets());
                wrapped.extend_from_slice(&to.port().to_be_bytes());
                wrapped.extend_from_slice(data);
                self.socket.send(&wrapped).await.map(drop).map_err(|error| {
                    format!("发不到代理的 UDP 转发地址 {}：{error}", relay.address)
                })
            }
            // 经代理只转发 IPv4（libtorrent 同样只用 IPv4）
            (Some(_), SocketAddr::V6(_)) => Ok(()),
        }
    }

    /// 收一个包，返回内容与真正的来源；经代理时去掉 SOCKS5 的头，认不出的包丢掉接着收。直连时之前发往已下线的地址回来
    /// 的「端口不可达」（Windows 上未连接的 UDP 套接字照样报给收的一方）不算失败，接着收；经代理时它只能是代理的转发
    /// 端口没开，报错。
    async fn recv(&self, buffer: &mut [u8]) -> std::io::Result<(Vec<u8>, SocketAddr)> {
        loop {
            let (len, from) = match self.socket.recv_from(buffer).await {
                Ok(received) => received,
                Err(error)
                    if self.relay.is_none()
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionRefused
                        ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let datagram = &buffer[..len];
            if self.relay.is_none() {
                return Ok((datagram.to_vec(), from));
            }
            if datagram.len() > 10 && datagram[3] == 1 {
                let ip = Ipv4Addr::new(datagram[4], datagram[5], datagram[6], datagram[7]);
                let port = u16::from_be_bytes([datagram[8], datagram[9]]);
                return Ok((datagram[10..].to_vec(), SocketAddr::new(ip.into(), port)));
            }
        }
    }

    /// 发出 `requests`（地址与内容），在 [`REPLY_WAIT`] 内收各地址的回应（每个地址算一次，`accept` 认的才算）；没回的
    /// 再发一次、再等 [`REPLY_WAIT`]。发（见 [`Udp::send`]）或收出错即停，记下原因。
    async fn exchange(
        &self,
        requests: &[(SocketAddr, Vec<u8>)],
        accept: impl Fn(&[u8]) -> bool,
    ) -> Exchanged {
        let mut replies = Vec::new();
        let mut seen = HashSet::new();
        let mut buffer = vec![0; 65536];
        for _round in 0..2 {
            for (to, data) in requests.iter().filter(|(to, _)| !seen.contains(to)) {
                if let Err(why) = self.send(*to, data).await {
                    return Exchanged {
                        replies,
                        failure: Some(why),
                    };
                }
            }
            let deadline = tokio::time::Instant::now() + REPLY_WAIT;
            while seen.len() < requests.len() {
                let (data, from) =
                    match tokio::time::timeout_at(deadline, self.recv(&mut buffer)).await {
                        Ok(Ok(received)) => received,
                        Ok(Err(error)) => {
                            let failure = match &self.relay {
                                Some(relay)
                                    if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::ConnectionReset
                                            | std::io::ErrorKind::ConnectionRefused
                                    ) =>
                                {
                                    format!("代理回的 UDP 转发地址 {} 没开", relay.address)
                                }
                                _ => format!("收 UDP 包出错：{error}"),
                            };
                            return Exchanged {
                                replies,
                                failure: Some(failure),
                            };
                        }
                        Err(_) => break,
                    };
                let wanted = requests.iter().any(|(to, _)| *to == from);
                if wanted && accept(&data) && seen.insert(from) {
                    replies.push((from, data));
                }
            }
        }
        Exchanged {
            replies,
            failure: None,
        }
    }
}

/// 一次收发的结果。
struct Exchanged {
    /// 回了的地址与回应
    replies: Vec<(SocketAddr, Vec<u8>)>,
    /// 发或收出的错；有时 `replies` 只是出错之前收到的
    failure: Option<String>,
}

/// 并行解析各引导节点的地址（各最多等 [`RESOLVE_TIMEOUT`]）：`v6` 时取 IPv6 的（不含 IPv4 映射的），否则取 IPv4 的。
/// 返回解析出的与解析不出的个数。
pub(crate) async fn bootstrap(hosts: &[(String, u16)], v6: bool) -> (Vec<SocketAddr>, usize) {
    let mut lookups = tokio::task::JoinSet::new();
    for (host, port) in hosts {
        let host = host.clone();
        let port = *port;
        lookups.spawn(async move {
            let found = tokio::time::timeout(
                RESOLVE_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await
            .ok()?
            .ok()?;
            found.into_iter().find(|address| match address {
                SocketAddr::V4(_) => !v6,
                SocketAddr::V6(v6_address) => v6 && v6_address.ip().to_ipv4_mapped().is_none(),
            })
        });
    }
    let mut found = Vec::new();
    let mut unresolved = 0;
    while let Some(result) = lookups.join_next().await {
        match result.expect("解析不会 panic，本函数返回前不取消") {
            Some(address) => found.push(address),
            None => unresolved += 1,
        }
    }
    (found, unresolved)
}

/// DHT 的请求（KRPC）：`query` 为 `ping` 或 `find_node`（带随机的目标），节点 ID 与事务号随机。
fn krpc(query: &str) -> Vec<u8> {
    let mut message = b"d1:ad2:id20:".to_vec();
    message.extend(random::<20>());
    if query == "find_node" {
        message.extend_from_slice(b"6:target20:");
        message.extend(random::<20>());
    }
    message.extend_from_slice(format!("e1:q{}:{query}1:t2:", query.len()).as_bytes());
    message.extend(random::<2>());
    message.extend_from_slice(b"1:y1:qe");
    message
}

/// 是 KRPC 的回应（y 为 r）。
fn is_krpc_reply(data: &[u8]) -> bool {
    bencode::decode(data)
        .is_some_and(|message| message.get(b"y").and_then(bencode::Value::bytes) == Some(b"r"))
}

/// 经 `udp` 探 DHT：向解析得出的引导节点 `bootstrap` 要节点，再 ping 它们给的（最多 [`NODES_PINGED`] 个）。
/// `unresolved` 为解析不出的引导节点个数。
pub(crate) async fn dht(udp: &Udp, bootstrap: &[SocketAddr], unresolved: usize) -> Dht {
    let requests: Vec<_> = bootstrap
        .iter()
        .map(|to| (*to, krpc("find_node")))
        .collect();
    let Exchanged { replies, failure } = udp.exchange(&requests, is_krpc_reply).await;
    let mut seen_ips: HashMap<IpAddr, usize> = HashMap::new();
    let mut nodes = Vec::new();
    for (_, data) in &replies {
        let Some(message) = bencode::decode(data) else {
            continue;
        };
        if let Some(ip) = message.get(b"ip").and_then(external_ip) {
            *seen_ips.entry(ip).or_default() += 1;
        }
        if let Some(compact) = message
            .get(b"r")
            .and_then(|r| r.get(b"nodes"))
            .and_then(bencode::Value::bytes)
        {
            for node in compact.as_chunks::<26>().0 {
                let ip = Ipv4Addr::new(node[20], node[21], node[22], node[23]);
                let address = SocketAddr::new(ip.into(), u16::from_be_bytes([node[24], node[25]]));
                if !nodes.contains(&address) && !bootstrap.contains(&address) {
                    nodes.push(address);
                }
            }
        }
    }
    nodes.truncate(NODES_PINGED);
    let requests: Vec<_> = nodes.iter().map(|to| (*to, krpc("ping"))).collect();
    let pinged = if failure.is_none() {
        udp.exchange(&requests, is_krpc_reply).await
    } else {
        Exchanged {
            replies: Vec::new(),
            failure: None,
        }
    };
    let failure = failure.or(pinged.failure);
    let pinged = pinged.replies;
    for (_, data) in &pinged {
        if let Some(ip) =
            bencode::decode(data).and_then(|message| message.get(b"ip").and_then(external_ip))
        {
            *seen_ips.entry(ip).or_default() += 1;
        }
    }
    let external = seen_ips
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .max_by_key(|(_, count)| *count)
        .map(|(ip, _)| ip);
    Dht {
        bootstrap: Ratio {
            asked: bootstrap.len(),
            replied: replies.len(),
        },
        unresolved,
        nodes: Ratio {
            asked: nodes.len(),
            replied: pinged.len(),
        },
        external,
        tun: bootstrap.iter().any(fake_ip),
        real: bootstrap.iter().any(|address| !fake_ip(address)),
        failure,
    }
}

/// BEP 42 的 ip：IPv4 或 IPv6 地址，后跟端口。
fn external_ip(value: &bencode::Value) -> Option<IpAddr> {
    match value.bytes()? {
        [a, b, c, d, _, _] => Some(Ipv4Addr::new(*a, *b, *c, *d).into()),
        compact if compact.len() == 18 => {
            let octets: [u8; 16] = compact[..16].try_into().ok()?;
            Some(Ipv6Addr::from(octets).into())
        }
        _ => None,
    }
}

/// 对 `trackers` 里 udp:// 开头、主机为 IP 的做 BEP 15 的 connect（事务号随机），看回不回；收发出错时为原因。
pub(crate) async fn udp_trackers(udp: &Udp, trackers: &[String]) -> Result<Ratio, String> {
    let addresses: Vec<SocketAddr> = trackers
        .iter()
        .filter_map(|tracker| Url::parse(tracker).ok())
        .filter(|url| url.scheme() == "udp")
        .filter_map(|url| Some(SocketAddr::new(url.host_str()?.parse().ok()?, url.port()?)))
        .collect();
    let transaction = random::<4>();
    let mut connect = 0x0417_2710_1980_u64.to_be_bytes().to_vec();
    connect.extend_from_slice(&0_u32.to_be_bytes());
    connect.extend_from_slice(&transaction);
    let requests: Vec<_> = addresses.iter().map(|to| (*to, connect.clone())).collect();
    let exchanged = udp
        .exchange(&requests, |data| {
            data.len() >= 16 && data[..4] == [0, 0, 0, 0] && data[4..8] == transaction
        })
        .await;
    match exchanged.failure {
        Some(why) => Err(why),
        None => Ok(Ratio {
            asked: addresses.len(),
            replied: exchanged.replies.len(),
        }),
    }
}

/// 本机默认出接口 IPv4 是否位于 RFC 6598 运营商级 NAT（`100.64.0.0/10`）地址段：仅绑定并 connect UDP 套接字查询本地源地址，不发外网包。
pub(crate) async fn has_cgnat_ipv4() -> bool {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
        return false;
    };
    if socket
        .connect((Ipv4Addr::new(1, 1, 1, 1), 53))
        .await
        .is_err()
    {
        return false;
    }
    matches!(
        socket.local_addr().map(|address| address.ip()),
        Ok(IpAddr::V4(ip)) if is_cgnat_ipv4(ip)
    )
}

/// 判断 IPv4 地址是否属于 RFC 6598 CGNAT 保留段 `100.64.0.0/10`（`100.64.0.0` – `100.127.255.255`）。
pub(crate) fn is_cgnat_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0xc0) == 64
}

/// 本机有没有公网 IPv6 地址（2000::/3 里的）：向一个公网地址「连接」UDP 套接字（不发包）看系统选的源地址。
pub(crate) async fn has_public_ipv6() -> bool {
    let Ok(socket) = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await else {
        return false;
    };
    let target = (
        Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
        53,
    );
    if socket.connect(target).await.is_err() {
        return false;
    }
    matches!(
        socket.local_addr().map(|address| address.ip()),
        Ok(IpAddr::V6(address)) if address.segments()[0] & 0xe000 == 0x2000
    )
}

/// 供模糊测试直接喂任意字节给 DHT bencode 解码器。
#[doc(hidden)]
pub fn fuzz_bencode(data: &[u8]) {
    let _ = bencode::decode(data);
}

/// 只认 DHT 回应要用到的那点 bencode：整数、字节串、列表、字典。
mod bencode {
    #[derive(Debug, PartialEq, Eq)]
    pub enum Value {
        Int(i64),
        Bytes(Vec<u8>),
        List(Vec<Value>),
        Dict(Vec<(Vec<u8>, Value)>),
    }

    impl Value {
        pub fn get(&self, key: &[u8]) -> Option<&Value> {
            match self {
                Value::Dict(entries) => entries
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| value),
                _ => None,
            }
        }

        pub fn bytes(&self) -> Option<&[u8]> {
            match self {
                Value::Bytes(bytes) => Some(bytes),
                _ => None,
            }
        }
    }

    /// 解出整段；不是一个完整的 bencode 值（或后面还有多余的字节）时为 None。
    pub fn decode(data: &[u8]) -> Option<Value> {
        let (value, rest) = value(data, 0)?;
        rest.is_empty().then_some(value)
    }

    /// 嵌套最多这么深：DHT 的回应只有两三层，防恶意的包把栈撑爆。
    const DEPTH: usize = 16;

    fn value(data: &[u8], depth: usize) -> Option<(Value, &[u8])> {
        if depth > DEPTH {
            return None;
        }
        match data.first()? {
            b'i' => {
                let end = data.iter().position(|&b| b == b'e')?;
                let number = std::str::from_utf8(&data[1..end]).ok()?.parse().ok()?;
                Some((Value::Int(number), &data[end + 1..]))
            }
            b'l' => {
                let mut rest = &data[1..];
                let mut items = Vec::new();
                while *rest.first()? != b'e' {
                    let (item, next) = value(rest, depth + 1)?;
                    items.push(item);
                    rest = next;
                }
                Some((Value::List(items), &rest[1..]))
            }
            b'd' => {
                let mut rest = &data[1..];
                let mut entries = Vec::new();
                while *rest.first()? != b'e' {
                    let (Value::Bytes(key), next) = value(rest, depth + 1)? else {
                        return None;
                    };
                    let (item, next) = value(next, depth + 1)?;
                    entries.push((key, item));
                    rest = next;
                }
                Some((Value::Dict(entries), &rest[1..]))
            }
            b'0'..=b'9' => {
                let colon = data.iter().position(|&b| b == b':')?;
                let len: usize = std::str::from_utf8(&data[..colon]).ok()?.parse().ok()?;
                let start = colon + 1;
                let bytes = data.get(start..start.checked_add(len)?)?;
                Some((Value::Bytes(bytes.to_vec()), &data[start + len..]))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(asked: usize, replied: usize) -> Ratio {
        Ratio { asked, replied }
    }

    fn dht_of(bootstrap: Ratio, nodes: Ratio) -> Dht {
        Dht {
            bootstrap,
            unresolved: 0,
            nodes,
            external: Some(Ipv4Addr::new(203, 0, 113, 7).into()),
            tun: false,
            real: true,
            failure: None,
        }
    }

    fn healthy() -> Measured {
        Measured {
            dht: dht_of(ratio(4, 3), ratio(32, 14)),
            trackers: Ok(ratio(17, 12)),
            ipv6: None,
            proxy: None,
            session: Some(Session {
                listen_port: 51413,
                listen_error: None,
                mapping: Mapping::Mapped {
                    tcp: 51413,
                    udp: 51413,
                },
                incoming: false,
                cgnat_local: false,
            }),
        }
    }

    /// 这台机器上量到的：普通节点几乎不回、引导节点只回一个，IPv6 有地址而 UDP 不通，路由器不映射。
    fn restricted() -> Measured {
        let mut measured = healthy();
        measured.dht = dht_of(ratio(4, 1), ratio(32, 1));
        measured.dht.external = Some(Ipv4Addr::new(120, 229, 78, 85).into());
        measured.trackers = Ok(ratio(17, 4));
        measured.ipv6 = Some(Ok(ratio(2, 0)));
        measured.session = Some(Session {
            listen_port: 51413,
            listen_error: None,
            mapping: Mapping::Failed("no router".into()),
            incoming: false,
            cgnat_local: false,
        });
        measured
    }

    fn proxied(check: ProxyCheck, dht: Option<Dht>) -> Option<Proxied> {
        Some(Proxied {
            address: "socks5://127.0.0.1:7897".into(),
            check,
            dht,
        })
    }

    fn level(report: &NetworkReport, item: NetItem) -> CheckLevel {
        report.checks.iter().find(|c| c.item == item).unwrap().level
    }

    fn text(report: &NetworkReport, item: NetItem) -> String {
        report
            .checks
            .iter()
            .find(|c| c.item == item)
            .unwrap()
            .text
            .get(crate::Language::Hans)
            .to_owned()
    }

    #[test]
    fn health_needs_enough_replies_and_samples() {
        assert_eq!(dht_of(ratio(4, 3), ratio(32, 8)).health(), Health::Healthy);
        assert_eq!(dht_of(ratio(4, 1), ratio(32, 3)).health(), Health::Blocked);
        // 普通节点回得少而引导节点大多回了、样本太少、介于两者之间：说不准
        assert_eq!(
            dht_of(ratio(4, 4), ratio(32, 2)).health(),
            Health::Uncertain
        );
        assert_eq!(dht_of(ratio(4, 2), ratio(4, 2)).health(), Health::Uncertain);
        assert_eq!(
            dht_of(ratio(4, 2), ratio(32, 5)).health(),
            Health::Uncertain
        );
        assert_eq!(dht_of(ratio(0, 0), ratio(0, 0)).health(), Health::Untested);
    }

    #[test]
    fn a_healthy_network_is_said_to_be_fine() {
        let report = report(&healthy());
        assert!(report.checks.iter().all(|c| c.level == CheckLevel::Ok));
        assert!(
            report
                .verdict
                .get(crate::Language::Hans)
                .contains("网络正常")
        );
    }

    #[test]
    fn restricted_udp_points_to_the_proxy() {
        let plain = report(&restricted());
        assert_eq!(level(&plain, NetItem::Dht), CheckLevel::Bad);
        assert_eq!(level(&plain, NetItem::Ipv6), CheckLevel::Warn);
        assert!(!text(&plain, NetItem::Ipv6).contains("关闭"));
        let incoming = text(&plain, NetItem::Incoming);
        assert!(incoming.contains("120.229.78.85") && incoming.contains("运营商级 NAT"));
        assert!(plain.verdict.get(crate::Language::Hans).contains("BT 代理"));
    }

    #[test]
    fn verdicts_follow_whether_bt_goes_through_the_proxy() {
        let good = dht_of(ratio(4, 2), ratio(32, 10));
        // 直连受限、经代理正常
        let mut measured = restricted();
        measured.proxy = proxied(ProxyCheck::Usable, Some(good.clone()));
        assert!(
            report(&measured)
                .verdict
                .get(crate::Language::Hans)
                .contains("保持使用 BT 代理")
        );
        // 直连也正常：可关掉
        let mut both = healthy();
        both.proxy = proxied(ProxyCheck::Usable, Some(good));
        assert!(
            report(&both)
                .verdict
                .get(crate::Language::Hans)
                .contains("可关闭 BT 代理")
        );
        // 代理用不了、直连正常：不能说「网络正常」
        let mut broken = healthy();
        broken.proxy = proxied(ProxyCheck::Unreachable("连不上代理".into()), None);
        let broken = report(&broken);
        assert_eq!(level(&broken, NetItem::Proxy), CheckLevel::Bad);
        assert!(
            broken
                .verdict
                .get(crate::Language::Hans)
                .contains("关闭 BT 代理"),
            "{}",
            broken.verdict.get(crate::Language::Hans)
        );
        // 代理用不了、直连说不准：不说直连大多不通
        let mut unsure = healthy();
        unsure.dht = dht_of(ratio(4, 2), ratio(4, 1));
        unsure.proxy = proxied(ProxyCheck::Unreachable("连不上代理".into()), None);
        let unsure = report(&unsure);
        assert!(
            !unsure
                .verdict
                .get(crate::Language::Hans)
                .contains("大多不通"),
            "{}",
            unsure.verdict.get(crate::Language::Hans)
        );
        // 代理接了 UDP 转发却没转发出去
        let mut dropping = restricted();
        dropping.proxy = proxied(ProxyCheck::Usable, Some(dht_of(ratio(4, 0), ratio(0, 0))));
        let dropping = report(&dropping);
        assert!(text(&dropping, NetItem::Proxy).contains("未能转发 UDP"));
        assert!(
            dropping
                .verdict
                .get(crate::Language::Hans)
                .contains("请修复代理")
        );
    }

    #[test]
    fn unknowns_are_not_blamed_on_the_network() {
        // DNS 解析不出：不说 UDP 被挡
        let mut no_dns = healthy();
        no_dns.dht = Dht {
            unresolved: 4,
            ..Dht::default()
        };
        let no_dns = report(&no_dns);
        assert!(text(&no_dns, NetItem::Dht).contains("DNS"));
        assert!(no_dns.verdict.get(crate::Language::Hans).contains("DNS"));
        // 没测到出口 IP：不写运营商级 NAT 的比较
        let mut unknown = restricted();
        unknown.dht.external = None;
        assert!(!text(&report(&unknown), NetItem::Incoming).contains("运营商级 NAT"));
        // 经 TUN 代理：不拿出口 IP 下结论
        let mut tun = restricted();
        tun.dht.tun = true;
        let tun = report(&tun);
        assert!(text(&tun, NetItem::Dht).contains("TUN"));
        assert!(!text(&tun, NetItem::Incoming).contains("运营商级 NAT"));
        // 公共 tracker 列表没取到：写明原因，不说「BT 用过之后才取」
        let mut failed = healthy();
        failed.trackers = Err(diagnostic!("连不上", "無法連線", "Connection failed"));
        assert!(text(&report(&failed), NetItem::UdpTrackers).contains("连不上"));
        // 经 TUN 的假地址经别的代理到不了：不说代理没转发
        let mut proxied_tun = dht_of(ratio(4, 0), ratio(0, 0));
        proxied_tun.tun = true;
        assert!(!drops_udp(&healthy().dht, &proxied_tun));
        // 收发出错：不说网络正常，写明原因
        let mut broken = healthy();
        broken.dht.failure = Some("收 UDP 包出错：boom".into());
        let broken = report(&broken);
        assert!(text(&broken, NetItem::Dht).contains("boom"));
        assert!(
            !broken
                .verdict
                .get(crate::Language::Hans)
                .contains("网络正常")
        );
        // BT 没用过、监听失败
        let mut fresh = healthy();
        fresh.session = None;
        assert!(text(&report(&fresh), NetItem::Incoming).contains("尚未使用过"));
        fresh.session = Some(Session {
            listen_port: 0,
            listen_error: Some("address in use".into()),
            mapping: Mapping::Pending,
            incoming: false,
            cgnat_local: false,
        });
        assert_eq!(level(&report(&fresh), NetItem::Incoming), CheckLevel::Bad);
        // 部分协议端口冲突（TCP 已监听但 UDP 失败）报 Warn
        fresh.session = Some(Session {
            listen_port: 51413,
            listen_error: Some("udp in use".into()),
            mapping: Mapping::Pending,
            incoming: false,
            cgnat_local: false,
        });
        assert_eq!(level(&report(&fresh), NetItem::Incoming), CheckLevel::Warn);
        // CGNAT 地址段识别
        assert!(is_cgnat_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_cgnat_ipv4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_cgnat_ipv4(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(!is_cgnat_ipv4(Ipv4Addr::new(100, 128, 0, 1)));
    }

    #[test]
    fn the_engine_records_only_what_went_through_the_proxy() {
        let silent = dht_of(ratio(4, 0), ratio(0, 0));
        assert_eq!(
            judge_proxy(&Ok(silent.clone())),
            ProxyCheck::Silent(PROXY_SILENT.into())
        );
        assert_eq!(
            judge_proxy(&Ok(dht_of(ratio(4, 1), ratio(0, 0)))),
            ProxyCheck::Usable
        );
        // 问不成（解析不出）：按握手算
        assert_eq!(
            judge_proxy(&Ok(dht_of(ratio(0, 0), ratio(0, 0)))),
            ProxyCheck::Usable
        );
        // 解析成 TUN 的假地址而没回：BT 同样照这些地址问，用不了，写明怎么改
        let mut tun = silent.clone();
        tun.tun = true;
        assert_eq!(
            judge_proxy(&Ok(tun.clone())),
            ProxyCheck::Silent(PROXY_FAKE_IP.clone())
        );
        let mut report_of_tun = healthy();
        report_of_tun.proxy = proxied(ProxyCheck::Silent(PROXY_FAKE_IP.clone()), Some(tun));
        assert!(text(&report(&report_of_tun), NetItem::Proxy).contains("fake-ip"));
        let mut unsent = silent;
        unsent.failure = Some("发不到代理的 UDP 转发地址".into());
        assert_eq!(
            judge_proxy(&Ok(unsent)),
            ProxyCheck::Silent("发不到代理的 UDP 转发地址".into())
        );
        assert_eq!(
            judge_proxy(&Err(ProxyCheck::Unreachable("连不上代理".into()))),
            ProxyCheck::Unreachable("连不上代理".into())
        );
    }

    #[test]
    fn bencode_reads_what_dht_replies_carry() {
        let reply =
            b"d2:ip6:\x78\xe5\x4e\x55\x1a\xe11:rd2:id20:aaaaaaaaaaaaaaaaaaaa5:nodes0:e1:t2:hs1:y1:re";
        let message = bencode::decode(reply).unwrap();
        assert_eq!(
            message.get(b"ip").and_then(external_ip),
            Some(Ipv4Addr::new(120, 229, 78, 85).into())
        );
        assert!(is_krpc_reply(reply));
        assert_eq!(bencode::decode(b"d1:a"), None);
        assert_eq!(bencode::decode(b"i1ee"), None);
        assert_eq!(bencode::decode(b"99999999999999999999:x"), None);
        let deep = format!("{}{}", "l".repeat(64), "e".repeat(64));
        assert_eq!(bencode::decode(deep.as_bytes()), None);
        assert_ne!(krpc("ping"), krpc("ping"));
    }

    /// 本机的假 DHT 节点：回 find_node 时给出 `nodes`，回 ping；`silent` 的不回。
    async fn fake_node(nodes: Vec<SocketAddr>, silent: bool) -> SocketAddr {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0; 2048];
            while let Ok((len, from)) = socket.recv_from(&mut buffer).await {
                if silent {
                    continue;
                }
                let mut compact = Vec::new();
                for node in &nodes {
                    let SocketAddr::V4(node) = node else { continue };
                    compact.extend_from_slice(&[b'n'; 20]);
                    compact.extend_from_slice(&node.ip().octets());
                    compact.extend_from_slice(&node.port().to_be_bytes());
                }
                let find = buffer[..len].windows(9).any(|w| w == b"find_node");
                let mut reply =
                    b"d2:ip6:\x7f\x00\x00\x01\x00\x011:rd2:id20:bbbbbbbbbbbbbbbbbbbb".to_vec();
                if find {
                    reply.extend_from_slice(format!("5:nodes{}:", compact.len()).as_bytes());
                    reply.extend_from_slice(&compact);
                }
                reply.extend_from_slice(b"e1:t2:hs1:y1:re");
                let _sent = socket.send_to(&reply, from).await;
            }
        });
        address
    }

    /// 一个引导节点，给出四个普通节点，其中两个回。
    async fn fake_network() -> SocketAddr {
        let mut nodes = Vec::new();
        for silent in [false, false, true, true] {
            nodes.push(fake_node(Vec::new(), silent).await);
        }
        fake_node(nodes, false).await
    }

    #[tokio::test]
    async fn dht_probe_counts_who_answers() {
        let router = fake_network().await;
        let udp = Udp::direct(false).await.unwrap();
        let measured = dht(&udp, &[router], 1).await;
        assert_eq!(measured.bootstrap, ratio(1, 1));
        assert_eq!(measured.unresolved, 1);
        assert_eq!(measured.nodes, ratio(4, 2));
        // 引导节点与两个回了的节点都说是 127.0.0.1
        assert_eq!(measured.external, Some(Ipv4Addr::LOCALHOST.into()));
    }

    /// 本机的 SOCKS5 代理：只做免认证的 UDP ASSOCIATE，回 `bound` 作为转发地址（0.0.0.0 时照 libtorrent 的约定为本机），
    /// 照 RFC 1928 第 7 节转发；控制连接断开即停。
    async fn fake_socks(bound: Ipv4Addr) -> Url {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut control, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 3];
            control.read_exact(&mut greeting).await.unwrap();
            control.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 10];
            control.read_exact(&mut request).await.unwrap();
            let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let mut reply = vec![5, 0, 0, 1];
            reply.extend_from_slice(&bound.octets());
            reply.extend_from_slice(&relay.local_addr().unwrap().port().to_be_bytes());
            control.write_all(&reply).await.unwrap();
            let mut client = None;
            let mut buffer = [0; 4096];
            let mut closed = [0; 1];
            loop {
                tokio::select! {
                    _ = control.read(&mut closed) => return,
                    received = relay.recv_from(&mut buffer) => {
                        let (len, from) = received.unwrap();
                        let datagram = &buffer[..len];
                        if client.is_none_or(|client| client == from) && datagram.len() > 10 {
                            client = Some(from);
                            let ip = Ipv4Addr::new(datagram[4], datagram[5], datagram[6], datagram[7]);
                            let to = SocketAddr::new(
                                ip.into(),
                                u16::from_be_bytes([datagram[8], datagram[9]]),
                            );
                            let _sent = relay.send_to(&datagram[10..], to).await;
                        } else if let (Some(client), SocketAddr::V4(back)) = (client, from) {
                            let mut wrapped = vec![0, 0, 0, 1];
                            wrapped.extend_from_slice(&back.ip().octets());
                            wrapped.extend_from_slice(&back.port().to_be_bytes());
                            wrapped.extend_from_slice(datagram);
                            let _sent = relay.send_to(&wrapped, client).await;
                        }
                    }
                }
            }
        });
        Url::parse(&format!("socks5://127.0.0.1:{port}")).unwrap()
    }

    #[tokio::test]
    async fn dht_goes_through_the_socks_relay() {
        let router = fake_network().await;
        let proxy = fake_socks(Ipv4Addr::LOCALHOST).await;
        let relay = crate::socks::associate(&proxy).await.unwrap();
        let udp = Udp::via(relay).await.unwrap().unwrap();
        let measured = dht(&udp, &[router], 0).await;
        assert_eq!(measured.nodes, ratio(4, 2));
        // 回 0.0.0.0 的：libtorrent 收不到经它回来的包
        let unspecified = fake_socks(Ipv4Addr::UNSPECIFIED).await;
        let refused = crate::socks::associate(&unspecified).await.err().unwrap();
        assert!(
            matches!(&refused, ProxyCheck::Refused(why) if why.contains("0.0.0.0")),
            "{refused:?}"
        );
    }

    /// 后台探 BT 代理只经代理：引导节点经它有回应为能用，一个都不回为用不了，连不上代理写明原因。
    #[tokio::test]
    async fn the_background_probe_asks_bootstraps_through_the_proxy() {
        let answering = fake_network().await;
        let silent = fake_node(Vec::new(), true).await;
        let proxy = fake_socks(Ipv4Addr::LOCALHOST).await;
        assert_eq!(
            probe_proxy(&proxy, &[("127.0.0.1".to_owned(), answering.port())]).await,
            (
                ProxyCheck::Usable,
                Resolved {
                    fake: false,
                    real: true
                }
            )
        );
        let proxy = fake_socks(Ipv4Addr::LOCALHOST).await;
        assert_eq!(
            probe_proxy(&proxy, &[("127.0.0.1".to_owned(), silent.port())]).await,
            (
                ProxyCheck::Silent(PROXY_SILENT.to_owned()),
                Resolved {
                    fake: false,
                    real: true
                }
            )
        );
        let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let unreachable = Url::parse(&format!(
            "socks5://127.0.0.1:{}",
            closed.local_addr().unwrap().port()
        ))
        .unwrap();
        assert!(matches!(
            probe_proxy(&unreachable, &[("127.0.0.1".to_owned(), answering.port())]).await,
            (ProxyCheck::Unreachable(why), _) if why.contains("无法连接代理")
        ));
    }

    #[test]
    fn proxy_silent_report_is_trilingual_without_contradiction() {
        let measured = Measured {
            dht: Dht {
                bootstrap: Ratio {
                    asked: 4,
                    replied: 0,
                },
                ..Dht::default()
            },
            trackers: Ok(Ratio {
                asked: 2,
                replied: 0,
            }),
            ipv6: None,
            proxy: Some(Proxied {
                address: "socks5://127.0.0.1:7897".into(),
                check: ProxyCheck::Silent(PROXY_SILENT.to_owned()),
                dht: Some(Dht {
                    bootstrap: Ratio {
                        asked: 4,
                        replied: 0,
                    },
                    ..Dht::default()
                }),
            }),
            session: None,
        };
        let reported = report(&measured);
        let proxy_check = reported
            .checks
            .iter()
            .find(|c| c.item == NetItem::Proxy)
            .unwrap();
        let hans = proxy_check.text.get(crate::Language::Hans);
        assert!(
            hans.contains("HTTP / TCP") && !hans.contains("不可用"),
            "{hans}"
        );
        let en = proxy_check.text.get(crate::Language::English);
        assert!(
            en.contains("HTTP / TCP") && !en.contains("unavailable") && en.is_ascii(),
            "{en}"
        );
    }
}
