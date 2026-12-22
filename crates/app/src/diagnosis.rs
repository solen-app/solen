//! BT 任务下得慢、下不动时的逐项诊断：监听、路由器的端口映射、有没有节点从外面连进来、DHT、tracker、公共 tracker、
//! 种子的人数与上传限速，每项一个结论与说明。这里只按查到的情况下结论，查由服务做（[`crate::Handle::diagnose`]）。

use std::num::NonZeroU32;

use crate::language::{ReportText, diagnostic};
use crate::socks::ProxyCheck;

/// 诊断的一项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckItem {
    /// 本机在不在监听、别人能不能连进来
    Listen,
    /// 路由器有没有把端口映射到这台电脑（UPnP、NAT-PMP）
    PortMapping,
    /// 有没有节点从外面连进来：没有多半在运营商内网（CGNAT）或被防火墙挡着
    Incoming,
    Dht,
    Trackers,
    /// 补没补上公共 tracker（ngosang/trackerslist 的列表，补给不是私有的种子）
    PublicTrackers,
    /// tracker 报的做种与在下的人数
    Swarm,
    Upload,
}

/// 一项的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckLevel {
    Ok,
    /// 可能拖慢，或还说不准
    Warn,
    /// 这一项不通
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub item: CheckItem,
    pub level: CheckLevel,
    /// 查到的情况与能做的事
    pub text: ReportText,
}

/// 诊断时查到的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Facts {
    /// 经的 SOCKS5 代理；直连时为 None。经代理时不接受外部连入、不映射端口
    pub proxy: Option<ProxyFact>,
    /// 在监听的端口；0 为没在监听
    pub listen_port: u16,
    pub listen_error: String,
    /// UPnP、NAT-PMP 映射到的外部 TCP / UDP 端口（0 为没映射成）与最近一次失败的说明
    pub upnp_tcp_port: u16,
    pub upnp_udp_port: u16,
    pub upnp_error: String,
    pub natpmp_tcp_port: u16,
    pub natpmp_udp_port: u16,
    pub natpmp_error: String,
    /// 本机默认出接口 IPv4 位于 RFC 6598 运营商级 NAT（100.64.0.0/10）地址段
    pub cgnat_local: bool,
    /// DHT 路由表里的节点数；None 为没统计到
    pub dht_nodes: Option<u64>,
    pub incoming: bool,
    pub private: bool,
    /// 在做种（下完了）：人数一项看有没有人要，不看凑不凑得齐
    pub seeding: bool,
    /// 这个种子连着的节点数
    pub peers: u32,
    /// 种子自己的 tracker（补的公共 tracker 在 `public` 里）
    pub trackers: Vec<Tracker>,
    /// 种子的做种与在下的人数（tracker 报的，取各处最多的）；None 为没报
    pub seeds: Option<u32>,
    pub leechers: Option<u32>,
    pub public: Public,
    /// 上传限速，字节每秒；None 为不限
    pub upload_limit: Option<NonZeroU32>,
}

/// BT 代理的状况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyFact {
    /// 去掉凭据的地址
    pub address: String,
    pub check: ProxyCheck,
    /// libtorrent 经它的 UDP 最近一次出的错；没有时为空
    pub error: String,
}

/// 公共 tracker 的状况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Public {
    /// 不补（没有列表的来源）
    Off,
    /// 列表还在取
    Fetching,
    /// 列表这次没取到，为原因
    Failed(String),
    /// 列表取到了：给这个种子补上的（还没补时为空）
    Added(Vec<Tracker>),
    /// 列表取到了，里面的都已在种子自己的 tracker 里，不用补
    Covered,
}

/// 一组 tracker 有没有回应。
enum Responses {
    /// 有这么多个回应了
    Working(usize),
    /// 都连不上；为第一个说了原因的原因（本机路由不到的排在后面：它的说明盖住别的 tracker 的真正原因），带括号，没有时
    /// 为空
    AllFailed(String),
    /// 这么多个连不上（原因同上），其余的还没回应
    SomeFailed(usize, String),
    /// 都还没回应
    Pending,
}

/// 非空的一组 tracker 有没有回应。
fn responses(trackers: &[Tracker]) -> Responses {
    let working = trackers.iter().filter(|t| t.working).count();
    let failed: Vec<&Tracker> = trackers.iter().filter(|t| t.failed).collect();
    let why = failed
        .iter()
        .filter(|t| !t.message.is_empty())
        .min_by_key(|t| t.unroutable)
        .map_or_else(String::new, |t| format!(" ({})", t.message));
    match () {
        () if working > 0 => Responses::Working(working),
        () if failed.len() == trackers.len() => Responses::AllFailed(why),
        () if !failed.is_empty() => Responses::SomeFailed(failed.len(), why),
        () => Responses::Pending,
    }
}

/// 一个 tracker 的状况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tracker {
    pub working: bool,
    /// 每个监听地址的通告都失败过，且没有成功的
    pub failed: bool,
    /// tracker 回的错误或连不上的原因；没有时为空
    pub message: String,
    /// 本机的网络地址都路由不到它
    pub unroutable: bool,
}

/// 按查到的下结论，顺序同 [`CheckItem`]。
pub(crate) fn checks(facts: &Facts) -> Vec<Check> {
    let check = |item, level, text: ReportText| Check { item, level, text };
    let mut checks = Vec::new();
    if let Some(proxy) = &facts.proxy {
        let address = &proxy.address;
        checks.push(match &proxy.check {
            ProxyCheck::Silent(why) if why == crate::netcheck::RESTART_AFTER_FAKE_IP => check(
                CheckItem::Listen,
                CheckLevel::Bad,
                diagnostic!("BT 代理 {address} 可用，但 DHT 引导节点的地址需要重新解析，请重启 Solen", "BT 代理 {address} 可用，但 DHT 引導節點的位址需要重新解析，請重新啟動 Solen", "BT proxy {address} works. Restart Solen to resolve the DHT bootstrap nodes again."),
            ),
            ProxyCheck::Silent(why) if why == crate::netcheck::PROXY_SILENT => check(
                CheckItem::Listen,
                CheckLevel::Bad,
                diagnostic!(
                    "BT 代理 {address} 未转发 UDP（DHT 引导节点无响应），当前仅走 HTTP / TCP（已关闭出站 uTP）",
                    "BT 代理 {address} 未轉送 UDP（DHT 引導節點無回應），目前僅走 HTTP / TCP（已關閉連出 uTP）",
                    "BT proxy {address} did not forward UDP (no reply from DHT bootstrap nodes). Using HTTP / TCP only (outgoing uTP disabled)."
                ),
            ),
            ProxyCheck::Silent(why) => check(
                CheckItem::Listen,
                CheckLevel::Bad,
                diagnostic!(
                    "BT 代理 {address} 未转发 UDP（{why}），当前仅走 HTTP / TCP（已关闭出站 uTP）",
                    "BT 代理 {address} 未轉送 UDP（{why}），目前僅走 HTTP / TCP（已關閉連出 uTP）",
                    "BT proxy {address} is not forwarding UDP ({why}). Using HTTP / TCP only (outgoing uTP disabled)."
                ),
            ),
            ProxyCheck::Unreachable(why) | ProxyCheck::Refused(why) => check(
                CheckItem::Listen,
                CheckLevel::Bad,
                diagnostic!(
                    "BT 代理不可用：{why}",
                    "BT 代理不可用：{why}",
                    "BT proxy unavailable · {why}"
                ),
            ),
            _ if !proxy.error.is_empty() => check(
                CheckItem::Listen,
                CheckLevel::Warn,
                diagnostic!("BT 代理 {address} 最近出错：{}", "BT 代理 {address} 最近出錯：{}", "Recent BT proxy error on {address} · {}", proxy.error),
            ),
            ProxyCheck::Usable => check(
                CheckItem::Listen,
                CheckLevel::Ok,
                diagnostic!("使用 SOCKS5 代理 {address}，外部节点无法连入", "使用 SOCKS5 代理 {address}，外部節點無法連入", "Using SOCKS5 proxy {address}. Incoming connections are unavailable."),
            ),
            ProxyCheck::Direct | ProxyCheck::Unchecked | ProxyCheck::Checking => check(
                CheckItem::Listen,
                CheckLevel::Warn,
                diagnostic!("正在检测 BT 代理 {address}", "正在檢測 BT 代理 {address}", "Testing BT proxy {address}"),
            ),
        });
        checks.push(check(
            CheckItem::PortMapping,
            CheckLevel::Ok,
            diagnostic!(
                "使用代理时不映射端口",
                "使用代理時不對應連接埠",
                "Port mapping is off when using a proxy."
            ),
        ));
        checks.push(check(
            CheckItem::Incoming,
            CheckLevel::Ok,
            diagnostic!(
                "使用代理时不接受外部连入",
                "使用代理時不接受外部連入",
                "Incoming connections are off when using a proxy."
            ),
        ));
        return checks_after_connectivity(facts, checks);
    }
    checks.push(if facts.listen_port > 0 && facts.listen_error.is_empty() {
        check(
            CheckItem::Listen,
            CheckLevel::Ok,
            diagnostic!(
                "在端口 {} 接受连入",
                "在連接埠 {} 接受連入",
                "Listening on port {}",
                facts.listen_port
            ),
        )
    } else if facts.listen_port > 0 {
        check(
            CheckItem::Listen,
            CheckLevel::Warn,
            diagnostic!(
                "已在端口 {} 监听，但部分协议绑定失败（{}），可能存在端口冲突",
                "已在連接埠 {} 監聽，但部分協定繫結失敗（{}），可能存在連接埠衝突",
                "Listening on port {}, but some protocols failed to bind ({}). Port may be in use.",
                facts.listen_port,
                facts.listen_error
            ),
        )
    } else {
        let why = if facts.listen_error.is_empty() {
            String::new()
        } else {
            format!(" ({})", facts.listen_error)
        };
        check(
            CheckItem::Listen,
            CheckLevel::Bad,
            diagnostic!(
                "未监听端口{why}，外部节点无法连入",
                "未監聽連接埠{why}，外部節點無法連入",
                "No listening port{why}. Incoming connections are unavailable."
            ),
        )
    });
    let listening = facts.listen_port > 0;
    let mapped_tcp = [
        ("UPnP", facts.upnp_tcp_port),
        ("NAT-PMP", facts.natpmp_tcp_port),
    ]
    .into_iter()
    .find(|(_, port)| *port > 0);
    let mapped_udp = [
        ("UPnP", facts.upnp_udp_port),
        ("NAT-PMP", facts.natpmp_udp_port),
    ]
    .into_iter()
    .find(|(_, port)| *port > 0);
    let errors: Vec<String> = [
        ("UPnP", &facts.upnp_error),
        ("NAT-PMP", &facts.natpmp_error),
    ]
    .into_iter()
    .filter(|(_, error)| !error.is_empty())
    .map(|(via, error)| format!("{via} · {error}"))
    .collect();
    checks.push(match (mapped_tcp, mapped_udp) {
        _ if !listening => check(
            CheckItem::PortMapping,
            CheckLevel::Warn,
            diagnostic!("未监听端口，无法映射", "未監聽連接埠，無法對應", "No listening port to map"),
        ),
        (Some((via_tcp, tcp_port)), Some((via_udp, udp_port))) => {
            if via_tcp == via_udp && tcp_port == udp_port {
                check(
                    CheckItem::PortMapping,
                    CheckLevel::Ok,
                    diagnostic!(
                        "路由器已映射 TCP / UDP 端口（{via_tcp}，外部 {tcp_port}）",
                        "路由器已對應 TCP / UDP 連接埠（{via_tcp}，外部 {tcp_port}）",
                        "TCP / UDP port mapped via {via_tcp} to external port {tcp_port}"
                    ),
                )
            } else {
                check(
                    CheckItem::PortMapping,
                    CheckLevel::Ok,
                    diagnostic!(
                        "路由器已映射端口（TCP：{via_tcp} {tcp_port}，UDP：{via_udp} {udp_port}）",
                        "路由器已對應連接埠（TCP：{via_tcp} {tcp_port}，UDP：{via_udp} {udp_port}）",
                        "Ports mapped (TCP · {via_tcp} {tcp_port}, UDP · {via_udp} {udp_port})"
                    ),
                )
            }
        }
        (Some((via, port)), None) => {
            let reason = if errors.is_empty() {
                String::new()
            } else {
                format!("（{}）", errors.join(" · "))
            };
            check(
                CheckItem::PortMapping,
                CheckLevel::Warn,
                diagnostic!(
                    "仅映射了 TCP 端口（{via}，外部 {port}），UDP 尚未映射{reason}；请在路由器手动映射端口 {} 的 UDP",
                    "僅對應了 TCP 連接埠（{via}，外部 {port}），UDP 尚未對應{reason}；請在路由器手動對應連接埠 {} 的 UDP",
                    "TCP port mapped via {via} (external {port}), but UDP is not mapped{reason}. Forward UDP port {} on your router.",
                    facts.listen_port
                ),
            )
        }
        (None, Some((via, port))) => {
            let reason = if errors.is_empty() {
                String::new()
            } else {
                format!("（{}）", errors.join(" · "))
            };
            check(
                CheckItem::PortMapping,
                CheckLevel::Warn,
                diagnostic!(
                    "仅映射了 UDP 端口（{via}，外部 {port}），TCP 尚未映射{reason}；请在路由器手动映射端口 {} 的 TCP",
                    "僅對應了 UDP 連接埠（{via}，外部 {port}），TCP 尚未對應{reason}；請在路由器手動對應連接埠 {} 的 TCP",
                    "UDP port mapped via {via} (external {port}), but TCP is not mapped{reason}. Forward TCP port {} on your router.",
                    facts.listen_port
                ),
            )
        }
        (None, None) if errors.is_empty() => check(
            CheckItem::PortMapping,
            CheckLevel::Warn,
            diagnostic!("路由器尚未响应端口映射", "路由器尚未回應連接埠對應", "No response to the port mapping request yet"),
        ),
        (None, None) => check(
            CheckItem::PortMapping,
            CheckLevel::Warn,
            diagnostic!(
                "路由器未映射端口（{}）。请在路由器上开启 UPnP，或将端口 {} 的 TCP / UDP 手动映射到此电脑（若处于运营商级 NAT / CGNAT 则映射无效）",
                "路由器未對應連接埠（{}）。請在路由器上開啟 UPnP，或將連接埠 {} 的 TCP / UDP 手動對應到此電腦（若處於電信業者級 NAT / CGNAT 則對應無效）",
                "Port mapping failed ({}). Enable UPnP on your router or forward TCP / UDP port {} to this computer (mapping will not work behind carrier-grade NAT / CGNAT).",
                errors.join(" · "),
                facts.listen_port
            ),
        ),
    });
    checks.push(if facts.incoming {
        check(
            CheckItem::Incoming,
            CheckLevel::Ok,
            diagnostic!("已有外部节点连入", "已有外部節點連入", "Incoming connections detected"),
        )
    } else if !listening {
        check(
            CheckItem::Incoming,
            CheckLevel::Warn,
            diagnostic!("未监听端口，外部节点无法连入", "未監聽連接埠，外部節點無法連入", "No listening port. Incoming connections are unavailable."),
        )
    } else if facts.cgnat_local {
        check(
            CheckItem::Incoming,
            CheckLevel::Warn,
            diagnostic!(
                "检测到本机处于运营商级 NAT（CGNAT，100.64.0.0/10），IPv4 端口映射无效，外部节点无法经 IPv4 连入；建议开启 IPv6 或使用支持 UDP 的代理",
                "偵測到本機處於電信業者級 NAT（CGNAT，100.64.0.0/10），IPv4 連接埠對應無效，外部節點無法經 IPv4 連入；建議開啟 IPv6 或使用支援 UDP 的代理",
                "Detected carrier-grade NAT (CGNAT, 100.64.0.0/10). IPv4 port mapping will not allow incoming peers. Enable IPv6 or use a UDP-capable proxy."
            ),
        )
    } else {
        check(
            CheckItem::Incoming,
            CheckLevel::Warn,
            diagnostic!("尚无外部节点连入，可能处于运营商内网（CGNAT）或被防火墙阻止，可连接的节点会减少", "尚無外部節點連入，可能處於電信業者內網（CGNAT）或被防火牆阻止，可連接的節點會減少", "No incoming connections yet. Carrier-grade NAT or a firewall may limit the number of available peers."),
        )
    });
    checks_after_connectivity(facts, checks)
}

/// 监听、端口映射与连入之后的各项：DHT、tracker、公共 tracker、人数与上传限速，接在 `checks` 后面。
fn checks_after_connectivity(facts: &Facts, mut checks: Vec<Check>) -> Vec<Check> {
    let check = |item, level, text: ReportText| Check { item, level, text };
    checks.push(match (facts.private, facts.dht_nodes) {
        (true, _) => check(
            CheckItem::Dht,
            CheckLevel::Ok,
            diagnostic!("私有种子不使用 DHT", "私有種子不使用 DHT", "Private torrents do not use DHT."),
        ),
        // 第一项「BT 代理」报了问题（用不了、出过错、还在探）时原因与改法在那里
        (false, Some(0))
            if facts.proxy.as_ref().is_some_and(|proxy| {
                proxy.check != ProxyCheck::Usable || !proxy.error.is_empty()
            }) =>
        {
            check(
                CheckItem::Dht,
                CheckLevel::Warn,
                diagnostic!(
                    "DHT 暂无节点，请稍候；长时间没有时，请查看「BT 代理」诊断项",
                    "DHT 暫無節點，請稍候；長時間沒有時，請查看「BT 代理」診斷項",
                    "No DHT nodes yet. If this persists, check the BT proxy diagnostic."
                ),
            )
        }
        (false, Some(0)) if facts.proxy.is_some() => check(
            CheckItem::Dht,
            CheckLevel::Warn,
            diagnostic!("DHT 暂无节点，请稍候；长时间没有时，请在设置中运行网络检测", "DHT 暫無節點，請稍候；長時間沒有時，請在設定中執行網路檢測", "No DHT nodes yet. If this persists, run the network test in Settings."),
        ),
        (false, Some(0)) => check(
            CheckItem::Dht,
            CheckLevel::Warn,
            diagnostic!("DHT 暂无节点，请稍候；长时间没有时，可能是网络限制了 UDP，只能通过 tracker 查找节点", "DHT 暫無節點，請稍候；長時間沒有時，可能是網路限制了 UDP，只能通過 tracker 尋找節點", "No DHT nodes yet. If UDP is restricted, only trackers can find peers."),
        ),
        (false, Some(nodes)) => check(
            CheckItem::Dht,
            CheckLevel::Ok,
            diagnostic!("DHT 中有 {nodes} 个节点", "DHT 中有 {nodes} 個節點", "DHT nodes · {nodes}"),
        ),
        (false, None) => check(
            CheckItem::Dht,
            CheckLevel::Warn,
            diagnostic!("未取得 DHT 的节点数", "未取得 DHT 的節點數", "DHT node count unavailable"),
        ),
    });
    let total = facts.trackers.len();
    checks.push(match responses(&facts.trackers) {
        _ if total == 0 && facts.private => check(
            CheckItem::Trackers,
            CheckLevel::Bad,
            diagnostic!(
                "私有种子没有 tracker，无法查找节点",
                "私有種子沒有 tracker，無法尋找節點",
                "No tracker for this private torrent. Peers cannot be found."
            ),
        ),
        _ if total == 0 => match &facts.public {
            Public::Added(added) if !added.is_empty() => check(
                CheckItem::Trackers,
                CheckLevel::Ok,
                diagnostic!(
                    "种子没有 tracker，通过 DHT 与公共 tracker 查找节点",
                    "種子沒有 tracker，通過 DHT 與公共 tracker 尋找節點",
                    "No tracker in the torrent. Finding peers via DHT and public trackers."
                ),
            ),
            _ => check(
                CheckItem::Trackers,
                CheckLevel::Warn,
                diagnostic!(
                    "种子没有 tracker，公共 tracker 尚未添加，仅通过 DHT 查找节点",
                    "種子沒有 tracker，公共 tracker 尚未新增，僅通過 DHT 尋找節點",
                    "No tracker in the torrent. Using DHT until public trackers are added."
                ),
            ),
        },
        // 一层里找到一个能用的就不再挨个试同层别的，回应了的往往每层只有一个
        Responses::Working(working) => check(
            CheckItem::Trackers,
            CheckLevel::Ok,
            diagnostic!(
                "种子的 tracker 正常（{working} 个已响应）",
                "種子的 tracker 正常（{working} 個已回應）",
                "Torrent trackers responding · {working}"
            ),
        ),
        Responses::AllFailed(why) => check(
            CheckItem::Trackers,
            if facts.private {
                CheckLevel::Bad
            } else {
                CheckLevel::Warn
            },
            diagnostic!(
                "种子的 {total} 个 tracker 均无法连接{why}",
                "種子的 {total} 個 tracker 均無法連接{why}",
                "None of the {total} torrent trackers could be reached{why}"
            ),
        ),
        Responses::SomeFailed(failed, why) => check(
            CheckItem::Trackers,
            CheckLevel::Warn,
            diagnostic!(
                "种子的 {failed} 个 tracker 无法连接{why}，其余尚未响应",
                "種子的 {failed} 個 tracker 無法連接{why}，其餘尚未回應",
                "Unreachable trackers · {failed}{why}. Waiting for the others."
            ),
        ),
        Responses::Pending => check(
            CheckItem::Trackers,
            CheckLevel::Warn,
            diagnostic!(
                "种子的 {total} 个 tracker 尚未响应",
                "種子的 {total} 個 tracker 尚未回應",
                "Waiting for all {total} torrent trackers"
            ),
        ),
    });
    checks.push(match &facts.public {
        _ if facts.private => check(
            CheckItem::PublicTrackers,
            CheckLevel::Ok,
            diagnostic!("私有种子不添加公共 tracker", "私有種子不新增公共 tracker", "Public trackers are disabled for private torrents."),
        ),
        Public::Off => check(
            CheckItem::PublicTrackers,
            CheckLevel::Ok,
            diagnostic!("不添加公共 tracker", "不新增公共 tracker", "Public trackers disabled"),
        ),
        Public::Fetching => check(
            CheckItem::PublicTrackers,
            CheckLevel::Warn,
            diagnostic!("正在获取公共 tracker 列表", "正在取得公共 tracker 清單", "Fetching the public tracker list"),
        ),
        Public::Failed(why) => check(
            CheckItem::PublicTrackers,
            CheckLevel::Warn,
            diagnostic!("公共 tracker 列表获取失败（{why}），稍后重试；可检查设置中的「代理」", "公共 tracker 清單取得失敗（{why}），稍後重試；可檢查設定中的「代理」", "Could not fetch public trackers ({why}). Retrying later. Check proxy settings."),
        ),
        Public::Covered => check(
            CheckItem::PublicTrackers,
            CheckLevel::Ok,
            diagnostic!("公共 tracker 已包含在种子中", "公共 tracker 已包含在種子中", "All public trackers are already in this torrent."),
        ),
        Public::Added(added) if added.is_empty() => check(
            CheckItem::PublicTrackers,
            CheckLevel::Warn,
            diagnostic!("公共 tracker 列表已获取，尚未添加", "公共 tracker 清單已取得，尚未新增", "Public tracker list received. Waiting to add trackers."),
        ),
        Public::Added(added) => {
            let total = added.len();
            match responses(added) {
                Responses::Working(working) => check(
                    CheckItem::PublicTrackers,
                    CheckLevel::Ok,
                    diagnostic!("已添加 {total} 个公共 tracker，{working} 个已响应", "已新增 {total} 個公共 tracker，{working} 個已回應", "Public trackers added · {total}. Responding · {working}"),
                ),
                Responses::AllFailed(why) => check(
                    CheckItem::PublicTrackers,
                    CheckLevel::Warn,
                    diagnostic!("已添加的 {total} 个公共 tracker 均无法连接{why}", "已新增的 {total} 個公共 tracker 均無法連接{why}", "None of the {total} added public trackers could be reached{why}"),
                ),
                Responses::SomeFailed(failed, why) => check(
                    CheckItem::PublicTrackers,
                    CheckLevel::Warn,
                    diagnostic!("已添加 {total} 个公共 tracker，{failed} 个无法连接{why}，其余尚未响应", "已新增 {total} 個公共 tracker，{failed} 個無法連接{why}，其餘尚未回應", "Public trackers added · {total}. Unreachable · {failed}{why}. Waiting for the others."
                    ),
                ),
                Responses::Pending => check(
                    CheckItem::PublicTrackers,
                    CheckLevel::Warn,
                    diagnostic!("已添加 {total} 个公共 tracker，尚未响应", "已新增 {total} 個公共 tracker，尚未回應", "Waiting for all {total} added public trackers"),
                ),
            }
        }
    });
    let downloads = facts
        .leechers
        .map(|n| diagnostic!("、{n} 人下载", "、{n} 人下載", " · Downloading · {n}"))
        .unwrap_or_default();
    let counted = |seeds: u32| {
        diagnostic!(
            downloads,
            "tracker 显示 {seeds} 人做种{downloads}",
            "tracker 顯示 {seeds} 人做種{downloads}",
            "Seeders · {seeds}{downloads}"
        )
    };
    checks.push(match (facts.seeding, facts.seeds, facts.leechers) {
        (true, _, Some(0)) => check(
            CheckItem::Swarm,
            CheckLevel::Ok,
            diagnostic!(
                "tracker 显示无人下载，暂时不会上传",
                "tracker 顯示無人下載，暫時不會上傳",
                "No peers downloading. Uploads are idle."
            ),
        ),
        (true, Some(seeds), _) => check(CheckItem::Swarm, CheckLevel::Ok, counted(seeds)),
        (true, None, _) => check(
            CheckItem::Swarm,
            CheckLevel::Ok,
            diagnostic!(
                "tracker 未提供人数",
                "tracker 未提供人數",
                "No peer count reported"
            ),
        ),
        (false, Some(0), Some(0)) if facts.peers > 0 => check(
            CheckItem::Swarm,
            CheckLevel::Warn,
            diagnostic!(
                "tracker 显示 0 人，已连接 {} 个节点",
                "tracker 顯示 0 人，已連接 {} 個節點",
                "Tracker reports no peers. Connected peers · {}",
                facts.peers
            ),
        ),
        (false, Some(0), Some(0)) => check(
            CheckItem::Swarm,
            CheckLevel::Bad,
            diagnostic!(
                "tracker 显示无人提供该种子",
                "tracker 顯示無人提供該種子",
                "No peers offering this torrent"
            ),
        ),
        (false, Some(0), _) => check(
            CheckItem::Swarm,
            CheckLevel::Warn,
            diagnostic!(
                downloads,
                "tracker 显示无人做种{downloads}，可能无法完整下载",
                "tracker 顯示無人做種{downloads}，可能無法完整下載",
                "No seeders{downloads}. The download may not finish."
            ),
        ),
        (false, Some(seeds), _) => check(CheckItem::Swarm, CheckLevel::Ok, counted(seeds)),
        (false, None, _) => check(
            CheckItem::Swarm,
            if facts.peers > 0 {
                CheckLevel::Ok
            } else {
                CheckLevel::Warn
            },
            diagnostic!(
                "tracker 未提供人数，已连接 {} 个节点",
                "tracker 未提供人數，已連接 {} 個節點",
                "No peer count reported. Connected peers · {}",
                facts.peers
            ),
        ),
    });
    checks.push(match facts.upload_limit {
        Some(limit) => check(
            CheckItem::Upload,
            CheckLevel::Ok,
            diagnostic!(
                "上传限速 {} KB/s",
                "上傳限速 {} KB/s",
                "Upload limit · {} KB/s",
                limit.get() >> 10
            ),
        ),
        None => check(
            CheckItem::Upload,
            CheckLevel::Ok,
            diagnostic!("上传不限速", "上傳不限速", "Unlimited upload speed"),
        ),
    });
    // 异常项置顶：Bad → Warn → Ok，同级保持 CheckItem 顺序
    checks.sort_by_key(|c| std::cmp::Reverse(c.level));
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Facts {
        Facts {
            proxy: None,
            listen_port: 51413,
            listen_error: String::new(),
            upnp_tcp_port: 51413,
            upnp_udp_port: 51413,
            upnp_error: String::new(),
            natpmp_tcp_port: 0,
            natpmp_udp_port: 0,
            natpmp_error: String::new(),
            cgnat_local: false,
            dht_nodes: Some(320),
            incoming: true,
            private: false,
            seeding: false,
            peers: 5,
            trackers: vec![Tracker {
                working: true,
                failed: false,
                message: String::new(),
                unroutable: false,
            }],
            seeds: Some(12),
            leechers: Some(3),
            public: Public::Added(vec![Tracker {
                working: true,
                failed: false,
                message: String::new(),
                unroutable: false,
            }]),
            upload_limit: None,
        }
    }

    fn level(facts: &Facts, item: CheckItem) -> CheckLevel {
        checks(facts)
            .into_iter()
            .find(|check| check.item == item)
            .unwrap()
            .level
    }

    #[test]
    fn a_healthy_session_passes_every_check() {
        assert!(
            checks(&healthy())
                .iter()
                .all(|check| check.level == CheckLevel::Ok)
        );
    }

    #[test]
    fn problems_are_told_apart() {
        let mut facts = healthy();
        facts.listen_port = 0;
        facts.listen_error = "address in use".into();
        assert_eq!(level(&facts, CheckItem::Listen), CheckLevel::Bad);
        // 没在监听：映射与连入无从判断
        facts.incoming = false;
        let text = |facts: &Facts, item| {
            checks(facts)
                .into_iter()
                .find(|check| check.item == item)
                .unwrap()
                .text
                .get(crate::Language::Hans)
                .to_owned()
        };
        assert!(text(&facts, CheckItem::PortMapping).contains("未监听端口"));
        assert!(text(&facts, CheckItem::Incoming).contains("未监听端口"));
        let mut facts = healthy();
        facts.upnp_tcp_port = 0;
        facts.upnp_udp_port = 0;
        facts.upnp_error = "no router".into();
        assert_eq!(level(&facts, CheckItem::PortMapping), CheckLevel::Warn);
        let mapping = text(&facts, CheckItem::PortMapping);
        assert!(mapping.contains("no router") && mapping.contains("51413"));
        // 仅 TCP 映射成功而 UDP 缺失时应报 Warn 并提示映射 UDP
        let mut partial_map = healthy();
        partial_map.upnp_udp_port = 0;
        assert_eq!(
            level(&partial_map, CheckItem::PortMapping),
            CheckLevel::Warn
        );
        assert!(text(&partial_map, CheckItem::PortMapping).contains("UDP"));
        // 部分协议端口冲突（TCP 已监听但 UDP 绑定失败）应报 Warn 而非 Ok
        let mut partial_listen = healthy();
        partial_listen.listen_error = "udp address in use".into();
        assert_eq!(level(&partial_listen, CheckItem::Listen), CheckLevel::Warn);
        assert!(text(&partial_listen, CheckItem::Listen).contains("端口冲突"));
        // 本机处于 CGNAT（100.64.0.0/10）且无外部连入时明确提示
        let mut cgnat = healthy();
        cgnat.incoming = false;
        cgnat.cgnat_local = true;
        assert_eq!(level(&cgnat, CheckItem::Incoming), CheckLevel::Warn);
        assert!(text(&cgnat, CheckItem::Incoming).contains("100.64.0.0/10"));
        let mut facts = healthy();
        facts.dht_nodes = Some(0);
        assert_eq!(level(&facts, CheckItem::Dht), CheckLevel::Warn);
        facts.private = true;
        assert_eq!(level(&facts, CheckItem::Dht), CheckLevel::Ok);
        // tracker：都连不上、一部分连不上、还没回应
        let mut facts = healthy();
        let tracker = |failed| Tracker {
            working: false,
            failed,
            message: if failed {
                "timed out".into()
            } else {
                String::new()
            },
            unroutable: false,
        };
        facts.trackers = vec![tracker(true), tracker(true)];
        assert_eq!(level(&facts, CheckItem::Trackers), CheckLevel::Warn);
        assert!(text(&facts, CheckItem::Trackers).contains("timed out"));
        // 本机路由不到的排在后面，说的是别的 tracker 的真正原因
        let unroutable = Tracker {
            message: "本机的网络地址都连不到它".into(),
            unroutable: true,
            ..tracker(true)
        };
        facts.trackers = vec![unroutable, tracker(true)];
        assert!(text(&facts, CheckItem::Trackers).contains("timed out"));
        // 私有种子只有自己的 tracker 能用：都连不上即不通
        facts.private = true;
        assert_eq!(level(&facts, CheckItem::Trackers), CheckLevel::Bad);
        facts.private = false;
        // 补的公共 tracker 与种子自己的分开下结论
        facts.public = Public::Added(vec![tracker(true), tracker(true)]);
        assert_eq!(level(&facts, CheckItem::PublicTrackers), CheckLevel::Warn);
        assert!(
            text(&facts, CheckItem::PublicTrackers)
                .starts_with("已添加的 2 个公共 tracker 均无法连接")
        );
        facts.trackers = vec![tracker(true), tracker(false)];
        assert_eq!(level(&facts, CheckItem::Trackers), CheckLevel::Warn);
        assert!(text(&facts, CheckItem::Trackers).contains("其余尚未响应"));
        facts.trackers = vec![tracker(false)];
        assert!(text(&facts, CheckItem::Trackers).contains("尚未响应"));
        // 经代理：不接受连入、不映射端口不算问题；代理用不了、出过错时报在第一项
        let mut facts = healthy();
        facts.proxy = Some(ProxyFact {
            address: "socks5://127.0.0.1:1080".into(),
            check: ProxyCheck::Usable,
            error: String::new(),
        });
        facts.listen_port = 0;
        facts.upnp_tcp_port = 0;
        facts.upnp_udp_port = 0;
        facts.incoming = false;
        assert!(
            checks(&facts)
                .iter()
                .all(|check| check.level == CheckLevel::Ok)
        );
        assert!(text(&facts, CheckItem::Listen).contains("socks5://127.0.0.1:1080"));
        assert_eq!(checks(&facts).len(), checks(&healthy()).len());
        let proxy = facts.proxy.as_mut().unwrap();
        proxy.error = "connection refused".into();
        assert_eq!(level(&facts, CheckItem::Listen), CheckLevel::Warn);
        facts.proxy.as_mut().unwrap().check = ProxyCheck::Refused("代理不转发 UDP".into());
        assert_eq!(level(&facts, CheckItem::Listen), CheckLevel::Bad);
        assert!(text(&facts, CheckItem::Listen).contains("不转发 UDP"));
        facts.dht_nodes = Some(0);
        assert!(text(&facts, CheckItem::Dht).contains("BT 代理"));
        // 公共 tracker：没取到时带上原因；私有种子不补
        let mut facts = healthy();
        facts.public = Public::Failed("connection refused".into());
        assert_eq!(level(&facts, CheckItem::PublicTrackers), CheckLevel::Warn);
        assert!(text(&facts, CheckItem::PublicTrackers).contains("connection refused"));
        facts.private = true;
        assert_eq!(level(&facts, CheckItem::PublicTrackers), CheckLevel::Ok);
        // 人数：没人且没连着节点为不通；tracker 报没人而连着节点的不算
        let mut facts = healthy();
        facts.seeds = Some(0);
        facts.leechers = Some(0);
        assert_eq!(level(&facts, CheckItem::Swarm), CheckLevel::Warn);
        facts.peers = 0;
        assert_eq!(level(&facts, CheckItem::Swarm), CheckLevel::Bad);
        facts.leechers = Some(4);
        assert_eq!(level(&facts, CheckItem::Swarm), CheckLevel::Warn);
        // 做种时没人在下不算问题
        facts.seeding = true;
        facts.leechers = Some(0);
        assert_eq!(level(&facts, CheckItem::Swarm), CheckLevel::Ok);
        let mut facts = healthy();
        facts.incoming = false;
        assert_eq!(level(&facts, CheckItem::Incoming), CheckLevel::Warn);

        // 异常项按 Bad → Warn → Ok 稳定置顶；代理 Silent 写明仅走 HTTP / TCP
        let mut facts = healthy();
        facts.proxy = Some(ProxyFact {
            address: "socks5://127.0.0.1:1080".into(),
            check: ProxyCheck::Silent("无响应".into()),
            error: String::new(),
        });
        facts.dht_nodes = Some(0);
        let ordered = checks(&facts);
        assert!(
            ordered
                .windows(2)
                .all(|pair| pair[0].level >= pair[1].level),
            "诊断结果应按 Bad → Warn → Ok 排序：{:?}",
            ordered
                .iter()
                .map(|c| (c.item, c.level))
                .collect::<Vec<_>>()
        );
        assert_eq!(ordered[0].item, CheckItem::Listen);
        assert_eq!(ordered[0].level, CheckLevel::Bad);
        assert!(
            ordered[0]
                .text
                .get(crate::Language::Hans)
                .contains("HTTP / TCP")
        );
        assert!(
            ordered[0]
                .text
                .get(crate::Language::English)
                .contains("HTTP / TCP")
        );

        // PROXY_SILENT 在三语下均输出纯净对应语言，不重复拼接或夹带简体中文
        let mut facts = healthy();
        facts.proxy = Some(ProxyFact {
            address: "socks5://127.0.0.1:1080".into(),
            check: ProxyCheck::Silent(crate::netcheck::PROXY_SILENT.to_owned()),
            error: String::new(),
        });
        let silent_listen = checks(&facts)
            .into_iter()
            .find(|c| c.item == CheckItem::Listen)
            .unwrap();
        let hans = silent_listen.text.get(crate::Language::Hans);
        assert_eq!(hans.matches("HTTP / TCP").count(), 1, "{hans}");
        let en = silent_listen.text.get(crate::Language::English);
        assert!(en.contains("HTTP / TCP") && en.is_ascii(), "{en}");
    }
}
