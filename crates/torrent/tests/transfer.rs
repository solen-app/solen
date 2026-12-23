//! 本机两个会话互传：一个做种，另一个用磁力链接（只有信息哈希）连上它取种子信息，或直接用种子文件，再照选择加入、
//! 下完内容。不用 DHT、tracker 与端口映射，不出本机。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use solen_torrent::{
    AddOptions, AlertKind, CreateOptions, Removal, Session, SessionConfig, State, TorrentId,
    create_torrent, describe, place, resume_from_torrent_file,
};

/// 照续传数据里记的已有块，加入后就运行。
const TRUSTED: AddOptions = AddOptions {
    trust_pieces: true,
    paused: false,
    upload_only: false,
    sequential: false,
    prioritize_first_last: false,
};
/// 不信续传数据里的已有块（磁盘上有文件就整体校验），加入后就运行。
const CHECKED: AddOptions = AddOptions {
    trust_pieces: false,
    paused: false,
    upload_only: false,
    sequential: false,
    prioritize_first_last: false,
};

/// 测试用的空目录，名字带进程号。
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("solen-torrent-{name}-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 只在回环地址上监听（端口由系统挑）、不找外面的节点的会话。
fn local_session() -> Session {
    session_on("127.0.0.1:0")
}

/// 只在 `listen` 上监听、不找外面节点的会话。
fn session_on(listen: &str) -> Session {
    Session::new(&SessionConfig {
        listen_interfaces: listen.into(),
        dht: false,
        dht_bootstrap_nodes: String::new(),
        upnp: false,
        natpmp: false,
        lsd: false,
        user_agent: "solen-test".into(),
        peer_fingerprint: "-SL0000-".into(),
        upload_limit: 0,
        download_limit: 0,
        proxy: Default::default(),
        outgoing_utp: true,
        state: Vec::new(),
    })
    .unwrap()
}

/// `len` 字节的内容，按 `seed` 变化：不同的文件内容不同。
fn content(len: u32, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_add(seed).wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

/// 做种：`path`（`dir` 里的文件或目录，分块 `piece_size` 字节）建种子、在新会话里校验已有的文件后做种，等它可以连；
/// 返回会话、种子与种子文件转成的续传数据。
fn seed(dir: &Path, path: &Path, piece_size: i32) -> (Session, TorrentId, Vec<u8>) {
    let options = CreateOptions {
        piece_size,
        v1_only: false,
        private_torrent: false,
        tracker: String::new(),
    };
    let torrent = create_torrent(path_str(path), &options).unwrap();
    let resume = resume_from_torrent_file(&torrent).unwrap();
    let id = describe(&resume).unwrap().id;
    let seeder = local_session();
    seeder
        .add_resume(&resume, &id, path_str(dir), CHECKED)
        .unwrap();
    wait_until(&seeder, Duration::from_secs(20), |s| {
        s.status(&id).unwrap().state() == Some(State::Seeding) && s.listen_port() != 0
    });
    (seeder, id, resume)
}

/// 下完选了的文件（要下的字节都下完并校验过）。
fn done(session: &Session, id: &TorrentId) -> bool {
    let status = session.status(id).unwrap();
    status.has_metadata && status.pieces > 0 && status.total_wanted_done == status.total_wanted
}

/// 多文件的种子改了根名、只下选了的文件；从续传数据恢复的会话不重下、也不连节点就是完成的，不信续传数据时校验磁盘上
/// 的文件得出同样的结果；加入时可以暂停；移除完之前不能再加。
#[test]
fn placed_files_download_and_resume_without_peers() {
    let seed_dir = scratch("multi-seed");
    let fetch_dir = scratch("multi-fetch");
    let album = seed_dir.join("album");
    std::fs::create_dir_all(album.join("extra")).unwrap();
    let files = [
        ("album/a.bin", content(100_000, 1)),
        ("album/b.bin", content(70_001, 2)),
        ("album/extra/c.bin", content(250_000, 3)),
    ];
    for (path, data) in &files {
        std::fs::write(seed_dir.join(path), data).unwrap();
    }
    let (seeder, id, resume) = seed(&seed_dir, &album, 16 << 10);

    let metadata = describe(&resume).unwrap();
    assert_eq!((metadata.name.as_str(), metadata.private), ("album", false));
    assert!(metadata.files.iter().all(|f| f.wanted));
    let mut paths: Vec<(String, i64)> = metadata
        .files
        .iter()
        .map(|f| (f.path.replace('\\', "/"), f.size))
        .collect();
    paths.sort();
    let expected: Vec<(String, i64)> = files
        .iter()
        .map(|(path, data)| ((*path).to_owned(), i64::try_from(data.len()).unwrap()))
        .collect();
    assert_eq!(paths, expected);
    let wanted: Vec<i32> = metadata
        .files
        .iter()
        .filter(|f| !f.path.ends_with("b.bin"))
        .map(|f| f.index)
        .collect();
    assert!(place(&resume, "a/b", &wanted).is_err());
    assert!(place(&resume, "..", &wanted).is_err());
    assert!(place(&resume, "专辑", &[99]).is_err());
    let placed = place(&resume, "专辑", &wanted).unwrap();
    let renamed: Vec<String> = describe(&placed)
        .unwrap()
        .files
        .iter()
        .map(|f| f.path.replace('\\', "/"))
        .collect();
    assert!(
        renamed.iter().all(|path| path.starts_with("专辑/")),
        "{renamed:?}"
    );

    let fetcher = local_session();
    fetcher
        .add_resume(&placed, &id, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    // 已在会话里的不能再加：报错，另有一条加入失败的事件
    assert!(
        fetcher
            .add_resume(&placed, &id, path_str(&fetch_dir), TRUSTED)
            .is_err()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fetcher
        .pop_alerts(100)
        .unwrap()
        .iter()
        .any(|a| a.kind == AlertKind::AddFailed)
    {
        assert!(Instant::now() < deadline, "没等到加入失败的事件");
    }
    fetcher
        .connect_peer(&id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(60), |s| done(s, &id));
    assert_eq!(fetcher.status(&id).unwrap().total_wanted, 100_000 + 250_000);
    // 写到磁盘后看文件；再写出续传数据，换一个不连任何节点的会话恢复
    flushed(&fetcher, &id);
    let saved = resume_data(&fetcher, &id);
    // 续传数据里：没选的文件不要，已有的块落在要下的文件里的字节即两个文件的全部
    let described = describe(&saved).unwrap();
    let unwanted: Vec<&str> = described
        .files
        .iter()
        .filter(|f| !f.wanted)
        .map(|f| f.path.as_str())
        .collect();
    assert!(
        unwanted.len() == 1 && unwanted[0].ends_with("b.bin"),
        "{unwanted:?}"
    );
    assert_eq!(described.done, 100_000 + 250_000);
    assert_eq!(describe(&placed).unwrap().done, 0);
    assert_file(&fetch_dir, "专辑/a.bin", &files[0].1);
    assert_file(&fetch_dir, "专辑/extra/c.bin", &files[2].1);
    assert!(!fetch_dir.join("专辑/b.bin").exists());
    assert!(!fetch_dir.join("album").exists());
    drop(fetcher);
    drop(seeder);
    let restored = local_session();
    let other = TorrentId::parse(&"0".repeat(40)).unwrap();
    assert!(
        restored
            .add_resume(&saved, &other, path_str(&fetch_dir), TRUSTED)
            .is_err()
    );
    restored
        .add_resume(&saved, &id, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    wait_until(&restored, Duration::from_secs(20), |s| done(s, &id));
    assert_eq!(restored.status(&id).unwrap().peers, 0);
    // 移除完（移除的事件）之前不许再加同一个种子，之后可以
    restored.remove(&id, Removal::Keep).unwrap();
    assert!(restored.status(&id).is_err());
    assert!(restored.removing(&id));
    assert!(
        restored
            .add_resume(&saved, &id, path_str(&fetch_dir), TRUSTED)
            .is_err()
    );
    removed(&restored, &id, false);
    assert!(!restored.removing(&id));
    // 不信续传数据：校验磁盘上的文件，改坏了的那块不算已有
    let a = fetch_dir.join("专辑").join("a.bin");
    let mut corrupted = std::fs::read(&a).unwrap();
    corrupted[0] ^= 0xff;
    std::fs::write(&a, &corrupted).unwrap();
    restored
        .add_resume(&saved, &id, path_str(&fetch_dir), CHECKED)
        .unwrap();
    wait_until(&restored, Duration::from_secs(20), |s| {
        s.status(&id).unwrap().state() == Some(State::Downloading)
    });
    assert_eq!(
        restored.status(&id).unwrap().total_wanted_done,
        100_000 + 250_000 - (16 << 10)
    );
    restored.remove(&id, Removal::Keep).unwrap();
    removed(&restored, &id, false);
    // 做种时只上传
    restored
        .add_resume(
            &saved,
            &id,
            path_str(&fetch_dir),
            AddOptions {
                upload_only: true,
                ..TRUSTED
            },
        )
        .unwrap();
    assert!(restored.status(&id).unwrap().held);
    restored.remove(&id, Removal::Keep).unwrap();
    removed(&restored, &id, false);
    // 加入时暂停
    restored
        .add_resume(
            &saved,
            &id,
            path_str(&fetch_dir),
            AddOptions {
                trust_pieces: true,
                paused: true,
                upload_only: false,
                sequential: false,
                prioritize_first_last: false,
            },
        )
        .unwrap();
    assert!(restored.status(&id).unwrap().paused);
    assert!(!restored.status(&id).unwrap().held);
    // 连文件一起删：libtorrent 先发删的结果、后发移除的事件，两个都到了才算移除完
    restored.remove(&id, Removal::Files).unwrap();
    removed(&restored, &id, true);
    assert!(!fetch_dir.join("专辑").exists(), "文件与目录都删掉了");
    restored
        .add_resume(&saved, &id, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    assert!(
        local_session()
            .add_resume(b"not bencode", &id, path_str(&fetch_dir), TRUSTED)
            .is_err()
    );
    assert!(describe(b"not bencode").is_err());
    assert!(resume_from_torrent_file(b"not bencode").is_err());

    drop(restored);
    std::fs::remove_dir_all(&seed_dir).unwrap();
    std::fs::remove_dir_all(&fetch_dir).unwrap();
}

/// 等种子 `id` 移除完（`deleted` 时还要删文件的结果），其间加入它都报错；10 秒内没等到即失败。
fn removed(session: &Session, id: &TorrentId, deleted: bool) {
    let (mut removed, mut settled) = (false, !deleted);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(removed && settled) {
        assert!(Instant::now() < deadline, "没等到移除完");
        assert!(session.removing(id), "移除完之前就不算移除中了");
        for alert in session.pop_alerts(100).unwrap() {
            if alert.torrent != id.as_str() {
                continue;
            }
            match alert.kind {
                AlertKind::Removed => removed = true,
                AlertKind::Deleted | AlertKind::DeleteFailed => settled = true,
                _ => {}
            }
        }
    }
    assert!(!session.removing(id));
}

/// DHT 的状态写得出、下次建会话时载得进。
#[test]
fn session_state_round_trips() {
    let state = local_session().session_state().unwrap();
    assert!(!state.is_empty());
    let config = |state: Vec<u8>| SessionConfig {
        listen_interfaces: "127.0.0.1:0".into(),
        dht: false,
        dht_bootstrap_nodes: String::new(),
        upnp: false,
        natpmp: false,
        lsd: false,
        user_agent: "solen-test".into(),
        peer_fingerprint: "-SL0000-".into(),
        upload_limit: 0,
        download_limit: 0,
        proxy: Default::default(),
        outgoing_utp: true,
        state,
    };
    Session::new(&config(state)).unwrap();
    assert!(Session::new(&config(b"not bencode".to_vec())).is_err());
}

/// 等到 `done` 成立，期间不断取走事件（不取时 libtorrent 的事件队列会满）；超过 `limit` 即失败。
fn wait_until(session: &Session, limit: Duration, mut done: impl FnMut(&Session) -> bool) {
    let deadline = Instant::now() + limit;
    while !done(session) {
        assert!(Instant::now() < deadline, "超过 {limit:?} 没等到");
        for alert in session.pop_alerts(100).unwrap() {
            assert!(
                !matches!(
                    alert.kind,
                    AlertKind::AddFailed | AlertKind::TorrentError | AlertKind::FileError
                ),
                "{alert:?}"
            );
        }
    }
}

/// 把 `id` 已下的数据写到磁盘并等它报来（libtorrent 先校验、再异步写盘，下完并校验过时数据可能还在内存里）。
fn flushed(session: &Session, id: &TorrentId) {
    session.flush(id).unwrap();
    wait_for(session, id, AlertKind::CacheFlushed, "写到磁盘");
}

/// 写出 `id` 的续传数据并等它报来，返回续传数据。
fn resume_data(session: &Session, id: &TorrentId) -> Vec<u8> {
    session.save_resume_data(id).unwrap();
    wait_for(session, id, AlertKind::ResumeData, "续传数据").data
}

/// 等到种子 `id` 的一条 `kind` 的事件（期间的别的事件丢掉）；20 秒内没等到即失败。
fn wait_for(
    session: &Session,
    id: &TorrentId,
    kind: AlertKind,
    what: &str,
) -> solen_torrent::Alert {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "没等到{what}");
        if let Some(alert) = session
            .pop_alerts(100)
            .unwrap()
            .into_iter()
            .find(|a| a.kind == kind && a.torrent == id.as_str())
        {
            return alert;
        }
    }
}

/// `dir` 下的 `relative`（`/` 分隔）是 `expected`：不在时列出 `dir` 下实际有的，不同时报两边的长度与第一个不同的位置
/// （整个内容打出来太长，CI 的日志里看不到）。
fn assert_file(dir: &Path, relative: &str, expected: &[u8]) {
    let path = relative
        .split('/')
        .fold(dir.to_path_buf(), |path, part| path.join(part));
    let actual = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "读不出 {}（{error}）；{} 下有：{:?}",
            path.display(),
            dir.display(),
            tree(dir)
        )
    });
    if actual != expected {
        let first = actual.iter().zip(expected).position(|(a, b)| a != b);
        panic!(
            "{relative} 的内容不对：{} 字节，应为 {} 字节；第一个不同在 {first:?}",
            actual.len(),
            expected.len()
        );
    }
}

/// `dir` 下各文件的相对路径与字节数。
fn tree(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::metadata(&path).unwrap();
            if meta.is_dir() {
                pending.push(path);
            } else {
                found.push((path.strip_prefix(dir).unwrap().to_path_buf(), meta.len()));
            }
        }
    }
    found.sort();
    found
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("临时目录的路径是 UTF-8")
}

/// 磁力链接先只取种子信息（不下内容）；要到续传数据、移除之后，照选择加入再下完。
#[test]
fn a_magnet_link_downloads_from_a_local_seed() {
    let seed_dir = scratch("seed");
    let fetch_dir = scratch("fetch");
    // 3 MiB 加零头的内容，分成 64 KiB 的块：最后一块不满
    let content: Vec<u8> = (0..(3 << 20) + 12_345)
        .map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let file = seed_dir.join("sample.bin");
    std::fs::write(&file, &content).unwrap();
    let (seeder, seeding, _) = seed(&seed_dir, &file, 64 << 10);

    // 名字不是 UTF-8（%FF）：照样加得进，名字里换成替换字符
    let fetcher = local_session();
    let magnet = format!("magnet:?xt=urn:btih:{seeding}&dn=a%FFb");
    let fetching: TorrentId = fetcher.add_magnet(&magnet, path_str(&fetch_dir)).unwrap();
    assert_eq!(fetching, seeding);
    assert_eq!(fetcher.status(&fetching).unwrap().name, "a\u{fffd}b");
    fetcher
        .connect_peer(&fetching, "127.0.0.1", seeder.listen_port())
        .unwrap();
    // 取到种子信息、校验完：只上传，一块也不下
    wait_for(&fetcher, &fetching, AlertKind::Metadata, "种子信息");
    wait_until(&fetcher, Duration::from_secs(60), |s| {
        s.status(&fetching).unwrap().state() == Some(State::Downloading)
    });
    let held = fetcher.status(&fetching).unwrap();
    assert!(held.held);
    assert_eq!(held.total_wanted_done, 0);
    // 没下完的种子 libtorrent 不会自己发写完的事件：等得到即说明 flush 真的写了、事件转了出来
    flushed(&fetcher, &fetching);
    let probed = resume_data(&fetcher, &fetching);
    fetcher.remove(&fetching, Removal::Keep).unwrap();
    removed(&fetcher, &fetching, false);
    assert!(
        !fetch_dir.join("sample.bin").exists(),
        "取种子信息时不写文件"
    );

    let metadata = describe(&probed).unwrap();
    assert_eq!(metadata.name, "sample.bin");
    let placed = place(&probed, "样本 (2).bin", &[metadata.files[0].index]).unwrap();
    fetcher
        .add_resume(&placed, &fetching, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    assert!(!fetcher.status(&fetching).unwrap().held);
    fetcher
        .connect_peer(&fetching, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(60), |s| done(s, &fetching));

    flushed(&fetcher, &fetching);
    let status = fetcher.status(&fetching).unwrap();
    assert!(status.finished);
    assert_eq!(status.total_wanted, i64::try_from(content.len()).unwrap());
    // 网络状况：在回环地址上监听着，没开 DHT（统计过后为 0 个节点），没映射端口；种子里没有 tracker
    let network = fetcher.network();
    assert_ne!(network.listen_port, 0);
    assert_eq!(network.dht_nodes, -1, "还没统计过");
    fetcher.request_stats();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fetcher
        .pop_alerts(100)
        .unwrap()
        .iter()
        .any(|a| a.kind == AlertKind::Stats)
    {
        assert!(Instant::now() < deadline, "没等到统计");
    }
    assert_eq!(fetcher.network().dht_nodes, 0);
    assert_eq!(
        (
            network.upnp_tcp_port,
            network.upnp_udp_port,
            network.natpmp_tcp_port,
            network.natpmp_udp_port
        ),
        (0, 0, 0, 0)
    );
    assert!(fetcher.trackers(&fetching).unwrap().is_empty());
    assert_eq!(status.swarm_seeds, -1);
    // 做种的一方累计上传了全部内容（libtorrent 每秒统计一次）
    let sent = i64::try_from(content.len()).unwrap();
    wait_until(&seeder, Duration::from_secs(10), |s| {
        s.status(&seeding).unwrap().all_time_upload >= sent
    });
    assert_eq!(status.reachable_pieces, status.pieces);
    assert_file(&fetch_dir, "样本 (2).bin", &content);

    drop(fetcher);
    drop(seeder);
    std::fs::remove_dir_all(&seed_dir).unwrap();
    std::fs::remove_dir_all(&fetch_dir).unwrap();
}

/// 补的 tracker：已有的（种子自己的、补过的）不重复补，查 tracker 时标为补的，报的错另成一类；写出的续传数据里只去掉
/// 补的，种子自己的留着；再加入时清空，要再补。
#[test]
fn added_trackers_stay_out_of_resume_data() {
    let dir = scratch("added-trackers");
    let session = local_session();
    // 本机这两个端口没人监听：通告随即被拒
    let own = "http://127.0.0.1:9/announce";
    let public = "http://127.0.0.1:7/announce";
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let uri = format!("magnet:?xt=urn:btih:{hash}&tr={own}");
    let id = session.add_magnet(&uri, path_str(&dir)).unwrap();
    let urls = [own.to_owned(), public.to_owned()];
    assert_eq!(session.add_trackers(&id, &urls).unwrap(), 1);
    assert_eq!(session.add_trackers(&id, &urls).unwrap(), 0);
    let listed: Vec<(String, bool)> = session
        .trackers(&id)
        .unwrap()
        .into_iter()
        .map(|tracker| (tracker.url, tracker.added))
        .collect();
    assert_eq!(listed, [(own.to_owned(), false), (public.to_owned(), true)]);
    // 两个都报错：种子自己的与补的各是一类，说明里是各自的地址
    let mut errors = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while errors.len() < 2 {
        assert!(
            Instant::now() < deadline,
            "没等到两个 tracker 都报错：{errors:?}"
        );
        for alert in session.pop_alerts(100).unwrap() {
            let url = if alert.message.contains(own) {
                own
            } else {
                public
            };
            let pair = match alert.kind {
                AlertKind::TrackerError => (false, url),
                AlertKind::AddedTrackerError => (true, url),
                _ => continue,
            };
            if !errors.contains(&pair) {
                errors.push(pair);
            }
        }
    }
    errors.sort();
    assert_eq!(errors, [(false, own), (true, public)]);
    let contains = |data: &[u8], text: &str| data.windows(text.len()).any(|w| w == text.as_bytes());
    let resume = resume_data(&session, &id);
    assert!(contains(&resume, own) && !contains(&resume, public));

    session.remove(&id, Removal::Keep).unwrap();
    wait_until(&session, Duration::from_secs(10), |s| !s.removing(&id));
    let again = session.add_magnet(&uri, path_str(&dir)).unwrap();
    assert_eq!(session.add_trackers(&again, &urls).unwrap(), 1);
}

/// 每个监听地址都路由不到的 tracker（只在 IPv4 回环上监听时的 IPv6 地址）报出错，说明是中文的；被拒的照常报
/// libtorrent 的原因。
#[test]
fn a_tracker_no_listen_address_can_route_to_is_reported_as_unroutable() {
    let dir = scratch("unroutable-tracker");
    let session = local_session();
    let unroutable = "http://[2001:db8::1]/announce";
    // 本机这个端口没人监听：通告随即被拒
    let refused = "http://127.0.0.1:9/announce";
    let hash = "1123456789abcdef0123456789abcdef01234567";
    let uri = format!(
        "magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2F%5B2001%3Adb8%3A%3A1%5D%2Fannounce&tr={refused}"
    );
    let id = session.add_magnet(&uri, path_str(&dir)).unwrap();
    let errors = tracker_errors_until_failed(&session, &id);
    let about = |url: &str| -> Vec<&String> { errors.iter().filter(|m| m.contains(url)).collect() };
    assert!(!about(unroutable).is_empty(), "{errors:?}");
    assert!(
        about(unroutable)
            .iter()
            .all(|m| m.contains("本机的网络地址都连不到它")),
        "{errors:?}"
    );
    assert!(
        about(refused)
            .iter()
            .all(|m| !m.contains("本机的网络地址都连不到它") && !m.contains("skipping")),
        "{errors:?}"
    );
    let message = tracker_message(&session, &id, unroutable);
    assert!(message.contains("本机的网络地址都连不到它"), "{message}");

    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 跳过的事件还在队列里时种子移除完了：照样取得出事件，不因查不到这个种子的 tracker 出错。
#[test]
fn a_skipped_announce_of_a_removed_torrent_still_pops() {
    let dir = scratch("skipped-then-removed");
    let session = local_session();
    let hash = "3123456789abcdef0123456789abcdef01234567";
    let uri =
        format!("magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2F%5B2001%3Adb8%3A%3A1%5D%2Fannounce");
    let id = session.add_magnet(&uri, path_str(&dir)).unwrap();
    // 先不取事件：跳过的事件留在队列里
    let deadline = Instant::now() + Duration::from_secs(20);
    while !session.trackers(&id).unwrap().iter().all(|t| t.failed) {
        assert!(Instant::now() < deadline, "没等到 tracker 算连不上");
    }
    session.remove(&id, Removal::Keep).unwrap();
    // 没有种子信息的种子没有存储：移除在会话的线程上做完时随即发出移除的事件。之后的同步调用（取监听端口）在会话的线程
    // 上排在移除之后，返回时移除已做完、事件已在队列里
    session.listen_port();
    let kinds: Vec<AlertKind> = session
        .pop_alerts(100)
        .unwrap()
        .into_iter()
        .map(|a| a.kind)
        .collect();
    assert!(kinds.contains(&AlertKind::Removed), "{kinds:?}");

    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 只有部分监听地址路由不到的 tracker（在 IPv6 与 IPv4 回环上监听时的 IPv4 地址，被跳过的 IPv6
/// 地址排在前面）：跳过的那个地址不报错，查 tracker 时说明是能通告的那个地址的真正原因。
#[test]
fn a_tracker_skipped_on_some_listen_addresses_reports_the_real_failure() {
    let dir = scratch("partly-skipped-tracker");
    let session = session_on("[::1]:0,127.0.0.1:0");
    let refused = "http://127.0.0.1:9/announce";
    let hash = "2123456789abcdef0123456789abcdef01234567";
    let uri = format!("magnet:?xt=urn:btih:{hash}&tr={refused}");
    let id = session.add_magnet(&uri, path_str(&dir)).unwrap();
    let errors = tracker_errors_until_failed(&session, &id);
    assert!(!errors.is_empty());
    assert!(
        errors
            .iter()
            .all(|m| !m.contains("skipping") && !m.contains("本机的网络地址都连不到它")),
        "{errors:?}"
    );
    let message = tracker_message(&session, &id, refused);
    assert!(
        !message.is_empty() && !message.contains("skipping"),
        "{message}"
    );

    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// tracker 出错的说明为「tracker 的地址：原因」：回了 failure reason 的取它，连不上的取错误说明；不带种子、监听地址与
/// 连续失败的次数。
#[test]
fn tracker_errors_read_as_the_url_and_the_reason() {
    let dir = scratch("tracker-error-text");
    let session = local_session();
    let failing = LocalTracker::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 33\r\nConnection: close\r\n\r\nd14:failure reason11:not allowede",
    );
    let missing = LocalTracker::start(
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let refused = "http://127.0.0.1:9/announce";
    let hash = "4123456789abcdef0123456789abcdef01234567";
    let uri = format!(
        "magnet:?xt=urn:btih:{hash}&tr={}&tr={}&tr={refused}",
        failing.url, missing.url
    );
    let id = session.add_magnet(&uri, path_str(&dir)).unwrap();
    let errors = tracker_errors_until_failed(&session, &id);
    assert!(
        errors.contains(&format!("{}：not allowed", failing.url)),
        "{errors:?}"
    );
    assert!(
        errors.contains(&format!("{}：404 Not Found", missing.url)),
        "{errors:?}"
    );
    let refusals: Vec<&str> = errors
        .iter()
        .filter_map(|m| m.strip_prefix(&format!("{refused}：")))
        .collect();
    assert!(!refusals.is_empty(), "{errors:?}");
    assert!(
        refusals
            .iter()
            .all(|reason| !reason.is_empty() && !reason.contains(['"', '['])),
        "{errors:?}"
    );
    assert!(
        errors.iter().all(|m| [&failing.url, &missing.url, refused]
            .iter()
            .any(|url| m.starts_with(&format!("{url}：")))),
        "{errors:?}"
    );

    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 回环地址上的 HTTP tracker，在自己的线程上：每次通告都原样回 `reply`。释放时让线程停下并等它结束。
struct LocalTracker {
    /// 通告的地址
    url: String,
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalTracker {
    fn start(reply: &'static [u8]) -> LocalTracker {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::Relaxed) {
                    return;
                }
                let mut stream = stream.unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = stream.read(&mut buf).unwrap();
                    if read == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..read]);
                }
                stream.write_all(reply).unwrap();
            }
        });
        LocalTracker {
            url: format!("http://{address}/announce"),
            address,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for LocalTracker {
    /// 置位后连一次，把线程从等连接里叫醒；测试已在 panic 时不再因线程出错 panic（同时两个 panic 会直接中止进程）。
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let woken = TcpStream::connect(self.address);
        let joined = self.thread.take().expect("只在这里取走").join();
        if !std::thread::panicking() {
            woken.unwrap();
            joined.unwrap();
        }
    }
}

/// 等到 `id` 的每个 tracker 都算连不上，返回期间报的 tracker 出错的说明。状态先于事件更新：都算连不上之后再取一次，
/// 那时报的事件必已在队列里。
fn tracker_errors_until_failed(session: &Session, id: &TorrentId) -> Vec<String> {
    let mut errors = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let failed = session.trackers(id).unwrap().iter().all(|t| t.failed);
        errors.extend(
            session
                .pop_alerts(100)
                .unwrap()
                .into_iter()
                .filter(|alert| alert.kind == AlertKind::TrackerError)
                .map(|alert| alert.message),
        );
        if failed {
            return errors;
        }
        assert!(Instant::now() < deadline, "没等到每个 tracker 都算连不上");
    }
}

/// 查 tracker 时 `url` 的说明。
fn tracker_message(session: &Session, id: &TorrentId, url: &str) -> String {
    session
        .trackers(id)
        .unwrap()
        .into_iter()
        .find(|t| t.url == url)
        .unwrap()
        .message
}

/// 监听端口修改对运行中会话即时生效；`set_outgoing_utp` 可切换；私有种子严禁追加公共 tracker 且允许遵守 `min_interval` 的 `force_reannounce`。
#[test]
fn runtime_listen_port_private_guard_and_reannounce() {
    let dir = scratch("private-and-port");
    let file = dir.join("payload.bin");
    std::fs::write(&file, content(64 << 10, 7)).unwrap();
    let tracker =
        LocalTracker::start(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\nd8:intervali60ee");
    let torrent = create_torrent(
        path_str(&file),
        &CreateOptions {
            piece_size: 16 << 10,
            v1_only: true,
            private_torrent: true,
            tracker: tracker.url.clone(),
        },
    )
    .unwrap();
    let resume = resume_from_torrent_file(&torrent).unwrap();
    let meta = describe(&resume).unwrap();
    assert!(meta.private);

    let session = local_session();
    wait_until(&session, Duration::from_secs(10), |s| s.listen_port() != 0);
    let initial_port = session.listen_port();
    // 找一个空闲回环端口并动态切换，验证对运行中会话即时生效
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let new_port = probe.local_addr().unwrap().port();
    drop(probe);
    assert_ne!(initial_port, new_port);
    session.set_listen_interfaces(&format!("127.0.0.1:{new_port}"));
    wait_until(&session, Duration::from_secs(10), |s| {
        s.listen_port() == new_port
    });

    session.set_outgoing_utp(false);
    session.set_outgoing_utp(true);

    session
        .add_resume(&resume, &meta.id, path_str(&dir), CHECKED)
        .unwrap();
    assert!(session.status(&meta.id).unwrap().private_torrent);
    // 私有种子调用 add_trackers 必须被 C++ 层直接拒绝并返回 0
    let added = session
        .add_trackers(
            &meta.id,
            &[
                "http://public.example:80/announce".to_owned(),
                "udp://93.158.213.92:1337/announce".to_owned(),
            ],
        )
        .unwrap();
    assert_eq!(added, 0);
    let urls: Vec<String> = session
        .trackers(&meta.id)
        .unwrap()
        .into_iter()
        .map(|t| t.url)
        .collect();
    assert_eq!(urls, vec![tracker.url.clone()]);
    session.force_reannounce(&meta.id, true).unwrap();
    session.force_reannounce(&meta.id, false).unwrap();
    assert!(solen_torrent::hide_file(path_str(&file)));

    // 裸磁力链接允许追加公共 tracker，之后 force_reannounce 照常可用（不会因已补公共 tracker 而误跳过 DHT/LSD）
    let bare_id = session
        .add_magnet(
            "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            path_str(&dir),
        )
        .unwrap();
    assert_eq!(
        session
            .add_trackers(&bare_id, &["http://public.example:80/announce".to_owned()])
            .unwrap(),
        1
    );
    session.force_reannounce(&bare_id, true).unwrap();

    // 显式指定被占用端口时绝不静默漂移或回退到系统随机端口，必须报出 ListenFailed
    let occupied_tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_port = occupied_tcp.local_addr().unwrap().port();
    let occupied_udp = std::net::UdpSocket::bind(("127.0.0.1", occupied_port)).unwrap();
    let failed_session = Session::new(&SessionConfig {
        listen_interfaces: format!("127.0.0.1:{occupied_port}"),
        dht: false,
        dht_bootstrap_nodes: String::new(),
        upnp: false,
        natpmp: false,
        lsd: false,
        user_agent: "solen-test/0".into(),
        peer_fingerprint: "-SL0000-".into(),
        upload_limit: 0,
        download_limit: 0,
        proxy: solen_torrent::SocksProxy::default(),
        outgoing_utp: true,
        state: Vec::new(),
    })
    .unwrap();
    wait_until(&failed_session, Duration::from_secs(10), |s| {
        !s.network().listen_error.is_empty()
    });
    assert_eq!(
        failed_session.listen_port(),
        0,
        "显式端口被占用时不应静默顺延或回退到其他端口"
    );
    drop(occupied_udp);
    drop(occupied_tcp);
}

/// 验证 `pread_disk_io` + 磁盘写队列/校验内存上限下，16 MiB 本地做种、下载、校验、刷盘与移除链路完整收敛。
#[test]
fn multi_megabyte_transfer_completes_with_bounded_disk_io() {
    let seed_dir = scratch("bounded-io-seed");
    let fetch_dir = scratch("bounded-io-fetch");
    let payload_path = seed_dir.join("large.bin");
    let payload = content(16 * 1024 * 1024, 42);
    std::fs::write(&payload_path, &payload).unwrap();

    let (seeder, id, resume) = seed(&seed_dir, &payload_path, 256 << 10);
    let fetcher = local_session();
    fetcher
        .add_resume(&resume, &id, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    fetcher
        .connect_peer(&id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(60), |s| done(s, &id));
    flushed(&fetcher, &id);
    assert_file(&fetch_dir, "large.bin", &payload);

    fetcher.remove(&id, Removal::Keep).unwrap();
    removed(&fetcher, &id, false);
    assert!(!fetcher.removing(&id));
    drop(fetcher);
    drop(seeder);
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&fetch_dir);
}

/// 共享边界块（v1_only）的多文件种子：下载途中动态新增文件（.parts 边界数据直接复用、已校验分片零重复拉取）
/// 与离线 update_wanted_files 后重启恢复，均保证零重复下载且最终所选文件内容 100% 准确。
#[test]
fn dynamic_file_selection_preserves_partfile_and_zero_redownload() {
    let seed_dir = scratch("dyn-files-seed");
    let fetch_dir = scratch("dyn-files-fetch");
    let pack = seed_dir.join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    // 16 KiB 分片，非对齐长度使 a/b 与 b/c 必然共享边界块
    let a_data = content(25_000, 11);
    let b_data = content(25_000, 22);
    let c_data = content(30_000, 33);
    std::fs::write(pack.join("a.bin"), &a_data).unwrap();
    std::fs::write(pack.join("b.bin"), &b_data).unwrap();
    std::fs::write(pack.join("c.bin"), &c_data).unwrap();

    let torrent = create_torrent(
        path_str(&pack),
        &CreateOptions {
            piece_size: 16 << 10,
            v1_only: true,
            private_torrent: false,
            tracker: String::new(),
        },
    )
    .unwrap();
    let resume = resume_from_torrent_file(&torrent).unwrap();
    let meta = describe(&resume).unwrap();
    assert!(
        meta.files.iter().any(|f| f.shares_previous_piece),
        "v1_only 非对齐多文件应共享边界块"
    );
    // 按种子内实际文件顺序（不假设操作系统 readdir 顺序）取前两个相邻文件与最后一个文件
    let ordered: Vec<_> = {
        let mut files = meta.files.clone();
        files.sort_by_key(|f| f.index);
        files
    };
    assert_eq!(ordered.len(), 3);
    let data_for = |path: &str| -> &[u8] {
        if path.ends_with("a.bin") {
            &a_data
        } else if path.ends_with("b.bin") {
            &b_data
        } else {
            &c_data
        }
    };
    let (f0, f1, f2) = (&ordered[0], &ordered[1], &ordered[2]);
    let (idx_a, idx_b, idx_c) = (f0.index, f1.index, f2.index);
    let (len_a, len_b) = (f0.size, f1.size);
    let piece_len = 16 * 1024i64;
    let covered_a = ((len_a + piece_len - 1) / piece_len) * piece_len;

    let seeder = local_session();
    seeder
        .add_resume(&resume, &meta.id, path_str(&seed_dir), CHECKED)
        .unwrap();
    wait_until(&seeder, Duration::from_secs(20), |s| {
        s.status(&meta.id).unwrap().state() == Some(State::Seeding) && s.listen_port() != 0
    });

    // 1. 仅选首个文件下载完成（会拉取 piece 0 与共享边界块 piece 1，后者落入 .parts）
    let placed = place(&resume, "pack", &[idx_a]).unwrap();
    let fetcher = local_session();
    fetcher
        .add_resume(&placed, &meta.id, path_str(&fetch_dir), TRUSTED)
        .unwrap();
    fetcher
        .connect_peer(&meta.id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(30), |s| done(s, &meta.id));
    flushed(&fetcher, &meta.id);
    let downloaded_after_a = fetcher.status(&meta.id).unwrap().downloaded;
    assert!(
        (len_a..=covered_a).contains(&downloaded_after_a),
        "首个文件仅应拉取覆盖自身（含共享边界块）的分片，实际 {downloaded_after_a}"
    );
    assert!(
        fetch_dir.join(&meta.part_file).exists(),
        "共享边界块应生成 .parts"
    );
    let live_files = fetcher.files(&meta.id).unwrap();
    assert_eq!(
        live_files.iter().find(|f| f.index == idx_a).unwrap().done,
        len_a
    );
    assert!(!live_files.iter().find(|f| f.index == idx_b).unwrap().wanted);

    // 2. 运行中动态新增第二个文件（已校验共享边界块直接从 .parts 复用，零重复拉取）
    assert!(
        fetcher.set_wanted_files(&meta.id, &[]).is_err(),
        "空选择应被拒绝"
    );
    fetcher.set_wanted_files(&meta.id, &[idx_a, idx_b]).unwrap();
    // prioritize_files 在 libtorrent 磁盘线程异步生效，等它退出 Finished 再重连本地 seeder
    wait_until(&fetcher, Duration::from_secs(10), |s| {
        s.files(&meta.id)
            .unwrap()
            .iter()
            .find(|f| f.index == idx_b)
            .unwrap()
            .wanted
            && !s.status(&meta.id).unwrap().finished
    });
    fetcher
        .connect_peer(&meta.id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(30), |s| {
        let files = s.files(&meta.id).unwrap();
        let a_done = files.iter().find(|f| f.index == idx_a).unwrap().done == len_a;
        let b_done = files.iter().find(|f| f.index == idx_b).unwrap().done == len_b;
        a_done && b_done && done(s, &meta.id)
    });
    let downloaded_after_b = fetcher.status(&meta.id).unwrap().downloaded;
    assert!(
        ((len_a + len_b)..80_000).contains(&downloaded_after_b),
        "新增第二个文件后累计拉取应严格小于全种子大小，实际 {downloaded_after_b}"
    );
    flushed(&fetcher, &meta.id);
    let saved = resume_data(&fetcher, &meta.id);
    assert_file(&fetch_dir, &f0.path, data_for(&f0.path));
    assert_file(&fetch_dir, &f1.path, data_for(&f1.path));
    assert!(!fetch_dir.join(&f2.path).exists());
    drop(fetcher);

    // 3. 暂停态加载旧 resume（保留 .parts 映射）再 set_wanted_files 新增 c.bin，触发 libtorrent export_file
    // 导出 .parts 中的共享边界块，验证三阶段总计拉取精确等于全种子 80_000B（真正 0 字节重复拉取）
    let restored = local_session();
    restored
        .add_resume(
            &saved,
            &meta.id,
            path_str(&fetch_dir),
            AddOptions {
                paused: true,
                ..TRUSTED
            },
        )
        .unwrap();
    restored
        .set_wanted_files(&meta.id, &[idx_a, idx_b, idx_c])
        .unwrap();
    wait_until(&restored, Duration::from_secs(10), |s| {
        s.files(&meta.id)
            .unwrap()
            .iter()
            .find(|f| f.index == idx_c)
            .unwrap()
            .wanted
    });
    restored.resume(&meta.id).unwrap();
    restored
        .connect_peer(&meta.id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&restored, Duration::from_secs(30), |s| {
        let st = s.status(&meta.id).unwrap();
        st.total_wanted == 80_000 && st.total_wanted_done == 80_000
    });
    let restored_downloaded = restored.status(&meta.id).unwrap().downloaded;
    assert_eq!(
        downloaded_after_b + restored_downloaded,
        80_000,
        "三阶段（初始只选 a -> 运行中加选 b -> 暂停态加选 c 重启恢复）累计拉取应精确等于全种子总长，已校验分片零重复拉取"
    );
    flushed(&restored, &meta.id);
    assert_file(&fetch_dir, "pack/a.bin", &a_data);
    assert_file(&fetch_dir, "pack/b.bin", &b_data);
    assert_file(&fetch_dir, "pack/c.bin", &c_data);

    drop(restored);
    drop(seeder);
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&fetch_dir);
}

/// 顺序下载与首尾块优先开关支持加入时设定与运行中动态切换，且不破坏下载完整性。
#[test]
fn sequential_and_first_last_priority_toggle_works() {
    let seed_dir = scratch("seq-seed");
    let fetch_dir = scratch("seq-fetch");
    let video = seed_dir.join("movie.mp4");
    let payload = content(512 * 1024, 77);
    std::fs::write(&video, &payload).unwrap();

    let (seeder, id, resume) = seed(&seed_dir, &video, 16 << 10);
    let fetcher = local_session();
    fetcher
        .add_resume(
            &resume,
            &id,
            path_str(&fetch_dir),
            AddOptions {
                sequential: true,
                prioritize_first_last: true,
                ..TRUSTED
            },
        )
        .unwrap();
    assert!(fetcher.status(&id).unwrap().sequential);
    fetcher.set_sequential(&id, false).unwrap();
    assert!(!fetcher.status(&id).unwrap().sequential);
    fetcher.set_sequential(&id, true).unwrap();
    assert!(fetcher.status(&id).unwrap().sequential);
    fetcher.set_prioritize_first_last(&id, false).unwrap();
    fetcher.set_prioritize_first_last(&id, true).unwrap();

    fetcher
        .connect_peer(&id, "127.0.0.1", seeder.listen_port())
        .unwrap();
    wait_until(&fetcher, Duration::from_secs(30), |s| done(s, &id));
    flushed(&fetcher, &id);
    assert_file(&fetch_dir, "movie.mp4", &payload);

    drop(fetcher);
    drop(seeder);
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&fetch_dir);
}
