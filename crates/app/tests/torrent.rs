//! BT 任务的端到端测试：真实的 SQLite 文件，服务的 BT 会话只在回环地址上；做种的是测试自己建的另一个会话，磁力链接用
//! `x.pe` 给出它的地址（之后的任务从续传数据里记的节点连它）。服务自带 tokio 运行时，在测试自己的运行时外面建、外面
//! 丢弃；等事件在测试的运行时里。

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hs_m3u8_core::{Proxy, Url};
use solen_app::{
    Answer, Ask, CheckItem, CheckLevel, Error, Event, MetadataProgress, Offer, SeedEnd, Seeding,
    Service, Stage, Status, Step, Store, Task, TaskId, TorrentInfo, TorrentNetwork, TorrentPhase,
    TorrentProgress,
};
use solen_torrent::{
    AddOptions, CreateOptions, Session, SessionConfig, State, TorrentId, create_torrent,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

/// 每个测试独立的空目录。
fn test_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("app-torrent")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `len` 字节的内容，按 `seed` 变化。
fn content(len: u32, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_add(seed).wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect()
}

const A: u32 = 100_000;
const B: u32 = 70_001;
/// 分块大小。libtorrent 建的是 v1 与 v2 兼有的种子，每个文件从新的一块开始（中间是对齐用的填充文件）：a.bin 占 7 块、
/// b.bin 占 5 块
const PIECE: i32 = 16 << 10;

/// 在 `dir` 下写 album/a.bin 与 album/b.bin，建种子（`v1_only` 时只有 v1：文件首尾相接，第 7 块跨 a.bin 与 b.bin）；
/// `without_b` 时建完再删掉 b.bin，做种的一方只有 a.bin 的块。在只监听回环地址的新会话里校验已有的文件后上传，返回
/// 会话与种子的编号。
fn seed(dir: &Path, without_b: bool, v1_only: bool) -> (Session, TorrentId) {
    let options = CreateOptions {
        piece_size: PIECE,
        v1_only,
        private_torrent: false,
        tracker: String::new(),
    };
    let (seeder, id, _) = seed_with(dir, without_b, &options);
    (seeder, id)
}

/// 同 [`seed`]，种子照 `options` 建；另返回种子文件。
fn seed_with(
    dir: &Path,
    without_b: bool,
    options: &CreateOptions,
) -> (Session, TorrentId, Vec<u8>) {
    let album = dir.join("album");
    std::fs::create_dir_all(&album).unwrap();
    std::fs::write(album.join("a.bin"), content(A, 1)).unwrap();
    std::fs::write(album.join("b.bin"), content(B, 2)).unwrap();
    let torrent = create_torrent(album.to_str().unwrap(), options).unwrap();
    if without_b {
        std::fs::remove_file(album.join("b.bin")).unwrap();
    }
    let resume = solen_torrent::resume_from_torrent_file(&torrent).unwrap();
    let id = solen_torrent::describe(&resume).unwrap().id;
    let seeder = Session::new(&SessionConfig {
        listen_interfaces: "127.0.0.1:0".into(),
        dht: false,
        dht_bootstrap_nodes: String::new(),
        upnp: false,
        natpmp: false,
        lsd: false,
        user_agent: "solen-test-seeder".into(),
        peer_fingerprint: "-SL0000-".into(),
        upload_limit: 0,
        download_limit: 0,
        proxy: Default::default(),
        outgoing_utp: true,
        state: Vec::new(),
    })
    .unwrap();
    let options = AddOptions {
        trust_pieces: false,
        paused: false,
        upload_only: false,
        sequential: false,
        prioritize_first_last: false,
    };
    seeder
        .add_resume(&resume, &id, dir.to_str().unwrap(), options)
        .unwrap();
    // 等它校验完、开始监听；取事件即是等待（不取时事件队列会满）
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = seeder.status(&id).unwrap().state();
        if matches!(state, Some(State::Seeding | State::Downloading)) && seeder.listen_port() != 0 {
            return (seeder, id, torrent);
        }
        assert!(Instant::now() < deadline, "做种的一方 20 秒内没准备好");
        seeder.pop_alerts(100).unwrap();
    }
}

fn magnet(id: &TorrentId, seeder: &Session) -> String {
    format!(
        "magnet:?xt=urn:btih:{id}&x.pe=127.0.0.1:{}",
        seeder.listen_port()
    )
}

fn service(store: &Path) -> (Service, mpsc::UnboundedReceiver<Event>) {
    service_with(store, Vec::new())
}

/// 公共 tracker 列表依次从 `public_trackers` 取的服务。
fn service_with(
    store: &Path,
    public_trackers: Vec<Url>,
) -> (Service, mpsc::UnboundedReceiver<Event>) {
    Service::new(
        Store::open(store).unwrap(),
        NonZeroUsize::new(8).unwrap(),
        TorrentNetwork::Loopback { public_trackers },
        solen_app::pikpak::Endpoints::official(),
        // 网页视频不在这里测：不给组件
        solen_app::PluginConfig::without_plugins(std::env::temp_dir().join("solen-no-plugins")),
    )
    .unwrap()
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// 粘贴 `text` 建出的一个任务的编号。
fn pasted(rt: &Runtime, service: &Service, text: &str, folder: &Path) -> TaskId {
    let mut pasted = rt.block_on(service.paste(text, folder, 1)).unwrap();
    match pasted.pop() {
        Some(Ok(task)) if pasted.is_empty() => task.id,
        other => panic!("应建出一个任务：{other:?}"),
    }
}

/// 任务 `id` 取种子信息的进度里 `pick` 选出的第一个；不再取（取到了、停下了）时为 None。20 秒没有结果即失败。
fn fetching<T>(
    rt: &Runtime,
    events: &mut mpsc::UnboundedReceiver<Event>,
    id: TaskId,
    mut pick: impl FnMut(&MetadataProgress) -> Option<T>,
) -> Option<T> {
    let waiting = async {
        loop {
            match events.recv().await.expect("服务还在，事件通道不会关闭") {
                Event::Stage {
                    id: at,
                    stage: Some(stage),
                } if at == id => {
                    if let Stage::Working(Step::Metadata(progress)) = *stage
                        && let Some(picked) = pick(&progress)
                    {
                        return Some(picked);
                    }
                }
                Event::Ended { id: at, .. } if at == id => return None,
                _ => {}
            }
        }
    };
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), waiting).await })
        .expect("20 秒内没等到")
}

/// 粘贴磁力链接或种子文件的地址 `uri`、存到 `folder`，等它取到种子信息、停下选文件，返回任务的编号与种子信息。
fn paste(rt: &Runtime, service: &Service, uri: &str, folder: &Path) -> (TaskId, TorrentInfo) {
    let mut events = service.subscribe();
    let id = pasted(rt, service, uri, folder);
    let waiting = async {
        let mut info = None;
        loop {
            match events.recv().await.expect("服务还在，事件通道不会关闭") {
                Event::Stage { id: at, stage } if at == id => {
                    if let Some(Stage::Asking(Offer::Files { info: offered, .. })) =
                        stage.map(|stage| *stage)
                    {
                        info = Some(*offered);
                    }
                }
                // 停下的状态写进存储之后才能选
                Event::Ended {
                    id: at,
                    status,
                    unsaved,
                    ..
                } if at == id => {
                    assert_eq!((status, unsaved), (Status::Waiting(Ask::Files), None));
                    return info.expect("停下选文件时给了种子信息");
                }
                _ => {}
            }
        }
    };
    let info = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(30), waiting).await })
        .expect("30 秒内没取到种子信息");
    (id, info)
}

/// 粘贴 `uri`（见 [`paste`]），照 `pick` 从种子信息里选的文件开始下载；返回定下的任务与种子信息。
fn start(
    rt: &Runtime,
    service: &Service,
    uri: &str,
    folder: &Path,
    pick: impl FnOnce(&TorrentInfo) -> Vec<i32>,
) -> (Task, TorrentInfo) {
    let (id, info) = paste(rt, service, uri, folder);
    let mut events = service.subscribe();
    service
        .choose(
            id,
            Answer::Files {
                wanted: pick(&info),
                folder: folder.to_path_buf(),
            },
        )
        .unwrap();
    let task = rt.block_on(async {
        loop {
            match events.recv().await.expect("服务还在，事件通道不会关闭") {
                Event::Changed { task } if task.id == id && task.spec.pending().is_none() => {
                    return *task;
                }
                Event::Ended { id: at, status, .. } if at == id => {
                    panic!("没定下就停了：{status:?}")
                }
                _ => {}
            }
        }
    });
    (task, info)
}

/// 磁力链接 `uri` 取到后存在 `dir` 的存储里的续传数据；任务随即放弃。
fn fetched(rt: &Runtime, service: &Service, dir: &Path, uri: &str) -> Vec<u8> {
    let (id, _) = paste(rt, service, uri, dir);
    let resume = rusqlite::Connection::open(dir.join("tasks.sqlite"))
        .unwrap()
        .query_row(
            "SELECT pending_torrent FROM task WHERE id = ?1",
            [id.0],
            |row| row.get(0),
        )
        .unwrap();
    rt.block_on(service.discard(id)).unwrap().unwrap();
    resume
}

/// 种子里的全部文件。
fn all(info: &TorrentInfo) -> Vec<i32> {
    info.files.iter().map(|file| file.index).collect()
}

/// 等到任务 `id` 停下、状态写进存储，返回它的状态；其间的进度交给 `on_progress`，它返回 true 时不再等、返回 None。
async fn until(
    events: &mut mpsc::UnboundedReceiver<Event>,
    id: TaskId,
    mut on_progress: impl FnMut(&TorrentProgress) -> bool,
) -> Option<Status> {
    let waiting = async {
        loop {
            match events.recv().await.expect("服务还在，事件通道不会关闭") {
                Event::TorrentProgress { id: at, progress } if at == id => {
                    if on_progress(&progress) {
                        return None;
                    }
                }
                Event::Ended {
                    id: at,
                    status,
                    unsaved,
                    ..
                } if at == id && !matches!(status, Status::Waiting(_)) => {
                    assert!(unsaved.is_none(), "没写进存储：{unsaved:?}");
                    return Some(status);
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), waiting)
        .await
        .expect("60 秒内没等到")
}

fn index_of(info: &TorrentInfo, name: &str) -> i32 {
    info.files
        .iter()
        .find(|file| file.path.ends_with(name))
        .unwrap()
        .index
}

/// 磁力链接取种子信息、只选一个文件下完（设置为下完不做种）：根名避开保存目录里已有的，完成的结果为选了的字节数，不
/// 做种；同一个种子不能再建，完成的可以从列表移除；关闭时记下 BT 会话的端口与 DHT 状态。
#[test]
fn a_magnet_link_downloads_the_chosen_file() {
    let dir = test_dir("download");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let folder = dir.join("downloads");
    std::fs::create_dir_all(folder.join("album")).unwrap();
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let (service, mut events) = service(&store);
    service.set_seeding(Seeding::Off).unwrap();

    let uri = magnet(&id, &seeder);
    let (task, info) = start(&rt, &service, &uri, &folder, |info| {
        vec![index_of(info, "a.bin")]
    });
    assert_eq!(
        (info.name.as_str(), info.files.len(), info.done),
        ("album", 2, 0)
    );
    assert_eq!(task.spec.title, "album 2");
    assert_eq!(task.spec.torrent().unwrap().root, folder.join("album 2"));
    assert_eq!(task.spec.torrent().unwrap().info_hash, id.as_str());

    let status = rt.block_on(until(&mut events, task.id, |_| false));
    assert_eq!(status, Some(Status::Done));
    let done = service.task(task.id).unwrap();
    assert!(!done.seeding);
    assert_eq!(done.result.unwrap().bytes, u64::from(A));
    // 不在下也不在做种：不能诊断
    assert!(matches!(
        rt.block_on(service.diagnose(task.id)).unwrap(),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(
        std::fs::read(folder.join("album 2").join("a.bin")).unwrap(),
        content(A, 1)
    );
    assert!(!folder.join("album 2").join("b.bin").exists());

    let again = rt.block_on(service.paste(&uri, &folder, 2)).unwrap();
    assert!(
        matches!(again.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::TorrentTaken(at) if at == task.id)),
        "{again:?}"
    );
    rt.block_on(service.forget(task.id)).unwrap().unwrap();

    service.close().unwrap();
    drop(service);
    let conn = rusqlite::Connection::open(&store).unwrap();
    let (port, dht): (Option<i64>, Option<Vec<u8>>) = conn
        .query_row(
            "SELECT torrent_port, torrent_dht FROM settings WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(port.is_some() && dht.is_some_and(|dht| !dht.is_empty()));
    drop(seeder);
}

/// 做种的一方只有一部分：下到凑不齐为止（能凑齐的块数少于要下的）；暂停时存下已有的块，重开应用后看得到、继续时不
/// 重下；放弃时删掉下了的文件与记录。
#[test]
fn a_task_that_cannot_finish_keeps_what_it_has_until_discarded() {
    let dir = test_dir("partial");
    let (seeder, id) = seed(&dir.join("seed"), true, false);
    let folder = dir.join("downloads");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let (service, mut events) = service(&store);

    let uri = magnet(&id, &seeder);
    let (task, _) = start(&rt, &service, &uri, &folder, all);
    // a.bin 的 7 块，共 12 块
    let have = u64::from(A);
    let mut last = None;
    let stopped = rt.block_on(until(&mut events, task.id, |progress| {
        last = Some(progress.clone());
        progress.done == have && progress.reachable == 7
    }));
    assert_eq!(stopped, None, "凑不齐的任务停下了");
    let last = last.unwrap();
    assert_eq!(
        (last.pieces, last.wanted, last.seeds),
        (12, u64::from(A + B), 0)
    );

    service.pause(task.id);
    let status = rt.block_on(until(&mut events, task.id, |_| false));
    assert_eq!(status, Some(Status::Paused));
    let saved = rt
        .block_on(service.inspect_torrent(task.id))
        .unwrap()
        .unwrap();
    assert!(saved.trusted);
    assert_eq!(
        (saved.info.done, saved.info.wanted()),
        (have, u64::from(A + B))
    );

    service.close().unwrap();
    drop(service);
    let (service, mut events) = self::service(&store);
    assert_eq!(service.task(task.id).unwrap().status, Status::Paused);
    service.resume(task.id).unwrap();
    // 信续传数据：一开始就是已有的块，不重新校验
    let mut first = None;
    rt.block_on(until(&mut events, task.id, |progress| {
        first.get_or_insert_with(|| progress.clone());
        true
    }));
    assert_eq!(first.unwrap().done, have);
    // 从续传数据里记的节点连回做种的一方
    let reconnected = rt.block_on(until(&mut events, task.id, |progress| {
        progress.peers > 0 && progress.reachable == 7
    }));
    assert_eq!(reconnected, None, "继续后的任务停下了");

    // 连着节点而凑不齐，持续一阵才算资源不足
    let scarce = rt.block_on(until(&mut events, task.id, |progress| progress.scarce));
    assert_eq!(scarce, None, "继续后的任务停下了");

    // 诊断：在回环地址上监听着；测试的会话不开 DHT，种子里没有 tracker（不算问题：非私有种子靠 DHT 与公共 tracker）
    let checks = rt.block_on(service.diagnose(task.id)).unwrap().unwrap();
    let level = |item| checks.iter().find(|c| c.item == item).unwrap().level;
    assert_eq!(checks.len(), 8);
    assert_eq!(level(CheckItem::Listen), CheckLevel::Ok);
    assert_eq!(level(CheckItem::Dht), CheckLevel::Warn);
    assert_eq!(level(CheckItem::Trackers), CheckLevel::Warn);

    // 根里有用户自己放的文件：删不干净，写明留下了什么，任务留着
    let root = folder.join("album");
    assert!(root.join("a.bin").exists());
    std::fs::write(root.join("笔记.txt"), b"mine").unwrap();
    std::fs::write(root.join(".DS_Store"), b"finder").unwrap();
    let left = rt.block_on(service.discard(task.id)).unwrap();
    match left {
        Err(Error::ContentLeft { id, cause }) => {
            assert_eq!(id, task.id);
            assert!(cause.to_string().contains("笔记.txt"), "{cause}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        service.task(task.id).unwrap().status,
        Status::DiscardUnfinished
    );
    assert!(!root.join("a.bin").exists());
    // 拿走自己的文件后再放弃：操作系统建的文件（.DS_Store）一起删掉
    std::fs::remove_file(root.join("笔记.txt")).unwrap();
    let leftovers = rt.block_on(service.discard(task.id)).unwrap().unwrap();
    assert!(leftovers.is_empty());
    assert!(!root.exists(), "下了的文件与目录都删掉了");
    assert!(matches!(service.task(task.id), Err(Error::NotFound(_))));
    drop(service);
    drop(seeder);
}

/// 选文件时核对：至少一个、都在种子里；磁力链接没有请求头。读不出的种子文件建不出任务。
#[test]
fn torrent_choices_are_checked() {
    let dir = test_dir("choices");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let rt = runtime();
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let folder = dir.join("downloads");
    let (task, info) = paste(&rt, &service, &magnet(&id, &seeder), &folder);
    let files = |wanted| Answer::Files {
        wanted,
        folder: folder.clone(),
    };
    for answer in [
        files(vec![]),
        files(vec![99]),
        Answer::Headers(vec![("Cookie".to_owned(), "a=1".to_owned())]),
    ] {
        let chosen = service.choose(task, answer);
        assert!(matches!(chosen, Err(Error::InvalidInput(_))), "{chosen:?}");
    }
    assert_eq!(
        service.task(task).unwrap().status,
        Status::Waiting(Ask::Files)
    );

    let answer = files(vec![index_of(&info, "a.bin")]);
    let name = "专辑.2026";
    let preview = service.preview_output(task, &answer, Some(name)).unwrap();
    assert_eq!(preview.stem, name);
    assert!(preview.suffix.is_empty());
    assert_eq!(preview.path, folder.join(name));
    assert_eq!(preview.entries, solen_app::OutputEntries::Directory);
    service.choose_named(task, answer, name.to_owned()).unwrap();
    assert_eq!(
        rt.block_on(until(&mut events, task, |_| false)),
        Some(Status::Done)
    );
    assert_eq!(
        std::fs::read(preview.path.join("a.bin")).unwrap(),
        content(A, 1)
    );

    let broken = dir.join("broken.torrent");
    std::fs::write(&broken, b"not bencode").unwrap();
    let url = Url::from_file_path(&broken).unwrap();
    let refused = rt
        .block_on(service.paste(url.as_str(), &folder, 2))
        .unwrap();
    assert!(
        matches!(refused.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::InvalidInput(_))),
        "{refused:?}"
    );
    drop(service);
    drop(seeder);
}

/// 种子文件的 http 链接（类型是种子文件的，或文件名以 `.torrent` 结尾）：取回来、照种子走，停下选文件，选了即定下为
/// BT 任务、下完；同一个种子的链接再粘贴，取回后以种子已在别的任务里失败。名字像种子而内容不是的照普通文件下。
#[test]
fn a_link_to_a_torrent_file_becomes_a_torrent_task() {
    use axum::http::header::CONTENT_TYPE;
    use axum::routing::get;
    let dir = test_dir("link");
    let (seeder, _, torrent) = seed_with(
        &dir.join("seed"),
        false,
        &CreateOptions {
            piece_size: PIECE,
            v1_only: false,
            private_torrent: false,
            tracker: String::new(),
        },
    );
    let rt = runtime();
    let base = rt.block_on(async {
        let (named, typed) = (torrent.clone(), torrent);
        let app = axum::Router::new()
            .route("/album.torrent", get(move || async move { named }))
            .route(
                "/download",
                get(move || async move { ([(CONTENT_TYPE, "application/x-bittorrent")], typed) }),
            )
            .route("/notes.torrent", get(|| async { "只是名字像种子" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    });
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    let folder = dir.join("downloads");
    let link = base.join("album.torrent").unwrap();
    let (task, info) = start(&rt, &service, link.as_str(), &folder, all);
    assert_eq!(info.name, "album");
    assert!(task.spec.torrent().is_some());
    assert_eq!(task.spec.url, link);
    // 做种的一方的地址不在种子文件里：这里只看定下，不等下完
    service.pause(task.id);

    let again = pasted(
        &rt,
        &service,
        base.join("download").unwrap().as_str(),
        &folder,
    );
    let status = rt.block_on(until(&mut events, again, |_| false));
    assert!(
        matches!(&status, Some(Status::Failed(failure)) if failure.message.contains("已在")),
        "{status:?}"
    );

    let notes = pasted(
        &rt,
        &service,
        base.join("notes.torrent").unwrap().as_str(),
        &folder,
    );
    assert_eq!(
        rt.block_on(until(&mut events, notes, |_| false)),
        Some(Status::Done)
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("notes.torrent")).unwrap(),
        "只是名字像种子"
    );
    drop(service);
    drop(seeder);
}

/// 没人监听的 tracker：通告随即被拒。
const REFUSED: &str = "http://127.0.0.1:9/announce";

/// 取种子信息时放弃，马上再粘贴同一个磁力链接：加得进，不报「正在取」或「还在移除中」。
#[test]
fn a_discarded_magnet_can_be_pasted_again_at_once() {
    let dir = test_dir("refetch");
    let rt = runtime();
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    // 系统代理可能不放过回环地址
    service.set_proxy(&Proxy::Direct).unwrap();
    // 没有节点：一直取不到
    let uri = format!("magnet:?xt=urn:btih:{}&tr={REFUSED}", "ab".repeat(20));
    for round in 0..10 {
        let id = pasted(&rt, &service, &uri, &dir);
        // 报了 tracker 的错即已加进会话
        let added = fetching(&rt, &mut events, id, |progress| {
            progress.tracker_error.clone()
        });
        assert!(added.is_some(), "第 {round} 次没加进会话");
        rt.block_on(service.discard(id)).unwrap().unwrap();
    }
    drop(service);
}

/// 等到 `pick` 认的一个事件（期间的别的丢掉），返回它认出的；60 秒内没等到即失败。
async fn event<T>(
    events: &mut mpsc::UnboundedReceiver<Event>,
    mut pick: impl FnMut(Event) -> Option<T>,
) -> T {
    let waiting = async {
        loop {
            let event = events.recv().await.expect("服务还在，事件通道不会关闭");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), waiting)
        .await
        .expect("60 秒内没等到")
}

/// 任务 `id` 的做种停了，返回原因（停下时的进度与「不再做种」都写进了存储）。
async fn seeding_ended(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> SeedEnd {
    event(events, |event| match event {
        Event::SeedingEnded {
            id: at,
            end,
            unsaved,
        } if at == id => {
            assert!(unsaved.is_none(), "没写进存储：{unsaved:?}");
            Some(end)
        }
        _ => None,
    })
    .await
}

/// 任务 `id` 做着种（校验完、在上传）的一次进度。
async fn seeding(events: &mut mpsc::UnboundedReceiver<Event>, id: TaskId) -> TorrentProgress {
    event(events, |event| match event {
        Event::TorrentProgress { id: at, progress }
            if at == id && progress.phase == TorrentPhase::Seeding =>
        {
            Some(*progress)
        }
        _ => None,
    })
    .await
}

/// 照默认的设置下完接着做种；重开应用接着做；设置改成下完不做种即停；手动停止与再做种；文件不全时停下、不补下；做种
/// 时从列表移除，先停止做种、停下后删掉记录。
#[test]
fn a_finished_task_seeds_until_stopped_or_the_setting_says_so() {
    let dir = test_dir("seeding");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let folder = dir.join("downloads");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let (service, mut events) = service(&store);

    let uri = magnet(&id, &seeder);
    let (task, _) = start(&rt, &service, &uri, &folder, all);
    let status = rt.block_on(until(&mut events, task.id, |_| false));
    assert_eq!(status, Some(Status::Done));
    let progress = rt.block_on(seeding(&mut events, task.id));
    assert_eq!(progress.done, u64::from(A + B));
    assert!(service.task(task.id).unwrap().seeding);
    // 别的 BT 任务没在做种，不能停
    service.stop_seeding(TaskId(task.id.0 + 100)).unwrap();

    // 退出时停下、记着在做种，重开接着做
    service.close().unwrap();
    drop(service);
    let (service, mut events) = self::service(&store);
    assert!(service.task(task.id).unwrap().seeding);
    rt.block_on(event(&mut events, |event| {
        matches!(event, Event::SeedingStarted { id } if id == task.id).then_some(())
    }));
    rt.block_on(seeding(&mut events, task.id));

    // 设置改成下完不做种：到了停的条件
    service.set_seeding(Seeding::Off).unwrap();
    assert_eq!(
        rt.block_on(seeding_ended(&mut events, task.id)),
        SeedEnd::Reached
    );
    assert!(!service.task(task.id).unwrap().seeding);
    assert!(matches!(
        service.seed(TaskId(task.id.0 + 100)),
        Err(Error::NotFound(_))
    ));

    // 手动再做种、再停
    service.set_seeding(Seeding::default()).unwrap();
    service.seed(task.id).unwrap();
    assert!(matches!(service.seed(task.id), Err(Error::Seeding(_))));
    rt.block_on(seeding(&mut events, task.id));
    service.stop_seeding(task.id).unwrap();
    assert_eq!(
        rt.block_on(seeding_ended(&mut events, task.id)),
        SeedEnd::Stopped
    );
    assert!(!service.task(task.id).unwrap().seeding);

    // 删了一个文件再做种：校验出不全即停，不补下
    let b = folder.join("album").join("b.bin");
    std::fs::remove_file(&b).unwrap();
    service.seed(task.id).unwrap();
    assert_eq!(
        rt.block_on(seeding_ended(&mut events, task.id)),
        SeedEnd::Incomplete
    );
    assert!(!b.exists(), "做种时补下了");
    assert!(!service.task(task.id).unwrap().seeding);
    // 文件放回去再做种：存着的进度没被不全的那次盖掉，照常做种
    std::fs::copy(dir.join("seed").join("album").join("b.bin"), &b).unwrap();
    service.seed(task.id).unwrap();
    rt.block_on(seeding(&mut events, task.id));
    let forgetting = service.forget(task.id);
    assert_eq!(
        rt.block_on(seeding_ended(&mut events, task.id)),
        SeedEnd::Stopped
    );
    rt.block_on(forgetting).unwrap().unwrap();
    assert!(matches!(service.task(task.id), Err(Error::NotFound(_))));
    assert!(b.exists(), "移除删了下好的文件");
    drop(service);
    drop(seeder);
}

/// 只有 v1 的种子只选 a.bin：跨 a.bin 与 b.bin 的那块里 b.bin 的部分存在保存目录的 .parts 里。下完做种、退出再打开
/// 接着做种、停止做种都留着它（再做种要读），从列表移除时一起删。
#[test]
fn the_part_file_stays_for_seeding_until_the_task_is_forgotten() {
    let dir = test_dir("part-file");
    let (seeder, id) = seed(&dir.join("seed"), false, true);
    let folder = dir.join("downloads");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let (service, mut events) = service(&store);

    let uri = magnet(&id, &seeder);
    let (task_id, info) = paste(&rt, &service, &uri, &folder);
    let files = |wanted| Answer::Files {
        wanted,
        folder: folder.clone(),
    };
    let full = service
        .preview_output(task_id, &files(all(&info)), None)
        .unwrap();
    assert_eq!(full.entries, solen_app::OutputEntries::Directory);
    let answer = files(vec![index_of(&info, "a.bin")]);
    let partial = service.preview_output(task_id, &answer, None).unwrap();
    assert_eq!(partial.entries, solen_app::OutputEntries::Both);
    let task = service.choose(task_id, answer).unwrap();
    let status = rt.block_on(until(&mut events, task.id, |_| false));
    assert_eq!(status, Some(Status::Done));
    rt.block_on(seeding(&mut events, task.id));
    let part = folder.join(&info.part_file);
    assert!(part.exists(), "{} 不在", part.display());

    service.close().unwrap();
    drop(service);
    assert!(part.exists());
    let (service, mut events) = self::service(&store);
    rt.block_on(seeding(&mut events, task.id));
    service.stop_seeding(task.id).unwrap();
    assert_eq!(
        rt.block_on(seeding_ended(&mut events, task.id)),
        SeedEnd::Stopped
    );
    assert!(part.exists());
    rt.block_on(service.forget(task.id)).unwrap().unwrap();
    // .parts 在后台删：关闭时等后台的收尾做完
    service.close().unwrap();
    assert!(!part.exists(), "从列表移除时删掉 .parts");
    assert!(
        folder.join("album").join("a.bin").exists(),
        "下的文件归用户"
    );
    drop(service);
    drop(seeder);
}

/// 还没连上过节点时 tracker 报错照常报出，为「tracker 的地址：原因」：磁力链接只带一个连不上的 tracker、不给节点，取
/// 种子信息时报它连不上。
#[test]
fn a_tracker_error_is_shown_while_no_peer_has_connected() {
    let rt = runtime();
    let dir = test_dir("tracker-error");
    let (service, mut events) = service(&dir.join("tasks.sqlite"));
    // 系统代理可能不放过回环地址
    service.set_proxy(&Proxy::Direct).unwrap();
    let uri = format!("magnet:?xt=urn:btih:5123456789abcdef0123456789abcdef01234567&tr={REFUSED}");
    let id = pasted(&rt, &service, &uri, &dir);
    let (shown, peers) = fetching(&rt, &mut events, id, |progress| {
        Some((progress.tracker_error.clone()?, progress.peers))
    })
    .expect("没人给种子信息，一直在取");
    assert!(shown.starts_with(&format!("{REFUSED}：")), "{shown}");
    assert_eq!(peers, 0);
}

/// 测试的 tracker：在回环地址上的 HTTP 服务，`/list` 为只有它自己的公共 tracker 列表，`/announce` 回一个节点（建时
/// 给出，[`Tracker::point_to`] 可改）；记下通告来的信息哈希（十六进制）。在自己的线程与运行时上跑，随测试进程结束。
struct Tracker {
    list: Url,
    announce: String,
    peer: Arc<Mutex<SocketAddrV4>>,
    announced: Arc<Mutex<Vec<String>>>,
}

impl Tracker {
    fn start(peer: SocketAddrV4) -> Tracker {
        use axum::extract::{RawQuery, State as Shared};
        type Answer = (Arc<Mutex<SocketAddrV4>>, Arc<Mutex<Vec<String>>>);
        async fn announce(
            Shared((peer, announced)): Shared<Answer>,
            RawQuery(query): RawQuery,
        ) -> Vec<u8> {
            let query = query.unwrap_or_default();
            let hash = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("info_hash="))
                .map(|hash| {
                    percent_encoding::percent_decode_str(hash)
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                })
                .unwrap_or_default();
            announced.lock().unwrap().push(hash);
            let port = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("port="))
                .and_then(|port| port.parse::<u16>().ok());
            let peer = *peer.lock().unwrap();
            // 同真实的 tracker：不把请求者自己回给它
            if port == Some(peer.port()) {
                return b"d8:intervali60e5:peers0:e".to_vec();
            }
            let mut body = b"d8:intervali60e5:peers6:".to_vec();
            body.extend_from_slice(&peer.ip().octets());
            body.extend_from_slice(&peer.port().to_be_bytes());
            body.push(b'e');
            body
        }
        let peer = Arc::new(Mutex::new(peer));
        let announced = Arc::new(Mutex::new(Vec::new()));
        let (sender, receiver) = std::sync::mpsc::channel();
        let shared: Answer = (peer.clone(), announced.clone());
        std::thread::spawn(move || {
            let rt = runtime();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let list = format!("{base}/announce\n");
                let app = axum::Router::new()
                    .route("/list", axum::routing::get(move || async move { list }))
                    .route("/announce", axum::routing::get(announce))
                    .with_state(shared);
                sender.send(base).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        let base = receiver.recv().unwrap();
        Tracker {
            list: Url::parse(&format!("{base}/list")).unwrap(),
            announce: format!("{base}/announce"),
            peer,
            announced,
        }
    }

    /// 之后的通告回 `seeder` 的地址。
    fn point_to(&self, seeder: &Session) {
        *self.peer.lock().unwrap() = SocketAddrV4::new(Ipv4Addr::LOCALHOST, seeder.listen_port());
    }

    fn announced(&self, id: &TorrentId) -> bool {
        self.announced.lock().unwrap().contains(&id.to_string())
    }
}

/// 磁力链接既没带 tracker 也没给节点（测试的会话不开 DHT）：只能经补的公共 tracker（测试的 tracker，回做种一方的地址）
/// 找到节点、取到种子信息；取到的续传数据里没有补的 tracker。下完接着做种时诊断报补上了它。带了 tracker 的磁力链接取
/// 种子信息时不补；私有种子（由种子文件建）下载、做种时都不补：公共 tracker 收不到它们的通告。
#[test]
fn public_trackers_go_to_bare_magnet_links_and_never_to_private_torrents() {
    let dir = test_dir("public-trackers");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let public = Tracker::start(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    public.point_to(&seeder);
    let rt = runtime();
    let (service, mut events) = service_with(&dir.join("tasks.sqlite"), vec![public.list.clone()]);
    // 系统代理可能不放过回环地址
    service.set_proxy(&Proxy::Direct).unwrap();

    let uri = format!("magnet:?xt=urn:btih:{id}");
    let resume = fetched(&rt, &service, &dir, &uri);
    assert!(public.announced(&id));
    let contains = |data: &[u8], text: &str| data.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(
        !contains(&resume, &public.announce),
        "补的 tracker 存进了续传数据"
    );
    let (task, _) = start(&rt, &service, &uri, &dir.join("downloads"), all);
    assert_eq!(
        rt.block_on(until(&mut events, task.id, |_| false)),
        Some(Status::Done)
    );
    rt.block_on(seeding(&mut events, task.id));
    let public_check = |id| {
        rt.block_on(service.diagnose(id))
            .unwrap()
            .unwrap()
            .into_iter()
            .find(|check| check.item == CheckItem::PublicTrackers)
            .unwrap()
    };
    let check = public_check(task.id);
    assert_eq!(
        (check.level, check.text.get(solen_app::Language::Hans)),
        (CheckLevel::Ok, "已添加 1 个公共 tracker，1 个已响应")
    );

    // 带了 tracker 的磁力链接取种子信息时不补（经它自己的 tracker 找到做种一方）
    let own = Tracker::start(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let (tracked_seeder, tracked_id) = seed(&dir.join("tracked-seed"), false, true);
    own.point_to(&tracked_seeder);
    let tracked = fetched(
        &rt,
        &service,
        &dir,
        &format!("magnet:?xt=urn:btih:{tracked_id}&tr={}", own.announce),
    );
    assert!(
        contains(&tracked, &own.announce),
        "种子自己的 tracker 没存下"
    );
    assert!(own.announced(&tracked_id));
    assert!(
        !public.announced(&tracked_id),
        "带了 tracker 的磁力链接补了公共 tracker"
    );
    drop(tracked_seeder);

    // 私有种子（libtorrent 不向节点要私有种子的种子信息，只能用种子文件），自带 tracker：下载、做种都不补
    let (private_seeder, private_id, torrent) = seed_with(
        &dir.join("private-seed"),
        false,
        &CreateOptions {
            piece_size: PIECE,
            v1_only: true,
            private_torrent: true,
            tracker: own.announce.clone(),
        },
    );
    own.point_to(&private_seeder);
    let file = dir.join("private.torrent");
    std::fs::write(&file, &torrent).unwrap();
    let url = Url::from_file_path(&file).unwrap();
    let (task, info) = start(&rt, &service, url.as_str(), &dir.join("downloads"), all);
    assert!(info.private);
    assert_eq!(task.spec.url, url);
    assert_eq!(
        rt.block_on(until(&mut events, task.id, |_| false)),
        Some(Status::Done)
    );
    rt.block_on(seeding(&mut events, task.id));
    assert_eq!(
        public_check(task.id).text.get(solen_app::Language::Hans),
        "私有种子不添加公共 tracker"
    );
    assert!(own.announced(&private_id));
    assert!(
        !public.announced(&private_id),
        "私有种子的信息哈希通告给了公共 tracker"
    );
    // 再粘贴同一个种子文件：读出时即说出占着它的任务
    let again = rt
        .block_on(service.paste(url.as_str(), &dir.join("downloads"), 2))
        .unwrap();
    assert!(
        matches!(again.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::TorrentTaken(at) if at == task.id)),
        "{again:?}"
    );
    drop(service);
    drop(seeder);
    drop(private_seeder);
}

/// 测试的 SOCKS5 代理：在回环地址上，不认证；CONNECT 照转并记下目的地址，UDP ASSOCIATE 照 `udp` 转发（记下发往的
/// 地址）或回「不支持」。释放时停下：不再接受连接，各转发随连接断开结束。
struct Socks {
    port: u16,
    connected: Arc<Mutex<Vec<std::net::SocketAddr>>>,
    relayed: Arc<Mutex<Vec<std::net::SocketAddr>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Socks {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // 叫醒在等连接的那一头，它看到停下的标记即退出
        let _woken = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

impl Socks {
    fn start(udp: bool) -> Socks {
        use std::io::{Read, Write};
        use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
        type Seen = Arc<Mutex<Vec<SocketAddr>>>;

        fn read_address(client: &mut TcpStream, kind: u8) -> SocketAddr {
            let ip = match kind {
                1 => {
                    let mut v4 = [0; 4];
                    client.read_exact(&mut v4).unwrap();
                    IpAddr::from(v4)
                }
                4 => {
                    let mut v6 = [0; 16];
                    client.read_exact(&mut v6).unwrap();
                    IpAddr::from(v6)
                }
                other => panic!("测试的代理不解析主机名（地址类型 {other}）"),
            };
            let mut port = [0; 2];
            client.read_exact(&mut port).unwrap();
            SocketAddr::new(ip, u16::from_be_bytes(port))
        }

        /// 转发 UDP：客户端发来的去掉 SOCKS 头转给目的地址，目的地址回的加上头转回客户端；`waker` 发来任何包即停。
        fn relay(socket: UdpSocket, waker: SocketAddr, relayed: Seen) {
            let mut client = None;
            let mut buffer = [0; 65536];
            loop {
                let (len, from) = socket.recv_from(&mut buffer).unwrap();
                if from == waker {
                    return;
                }
                let datagram = &buffer[..len];
                if client.is_none_or(|client| client == from)
                    && datagram.len() > 10
                    && datagram[3] == 1
                {
                    client = Some(from);
                    let ip = IpAddr::from([datagram[4], datagram[5], datagram[6], datagram[7]]);
                    let target =
                        SocketAddr::new(ip, u16::from_be_bytes([datagram[8], datagram[9]]));
                    relayed.lock().unwrap().push(target);
                    let _sent = socket.send_to(&datagram[10..], target);
                } else if let (Some(client), SocketAddr::V4(back)) = (client, from) {
                    let mut wrapped = vec![0, 0, 0, 1];
                    wrapped.extend_from_slice(&back.ip().octets());
                    wrapped.extend_from_slice(&back.port().to_be_bytes());
                    wrapped.extend_from_slice(datagram);
                    let _sent = socket.send_to(&wrapped, client);
                }
            }
        }

        fn serve(mut client: TcpStream, udp: bool, connected: Seen, relayed: Seen) {
            let mut head = [0; 2];
            client.read_exact(&mut head).unwrap();
            let mut methods = vec![0; usize::from(head[1])];
            client.read_exact(&mut methods).unwrap();
            client.write_all(&[5, 0]).unwrap();
            let mut request = [0; 4];
            client.read_exact(&mut request).unwrap();
            let target = read_address(&mut client, request[3]);
            match request[1] {
                1 => {
                    let Ok(upstream) = TcpStream::connect(target) else {
                        let _closed = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                        return;
                    };
                    connected.lock().unwrap().push(target);
                    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
                    let (mut up_read, mut client_write) =
                        (upstream.try_clone().unwrap(), client.try_clone().unwrap());
                    let (mut up_write, mut client_read) = (upstream, client);
                    // 一头断了就关上另一头，免得对方以为连接还在
                    std::thread::spawn(move || {
                        let _done = std::io::copy(&mut up_read, &mut client_write);
                        let _closed = client_write.shutdown(std::net::Shutdown::Both);
                    });
                    let _done = std::io::copy(&mut client_read, &mut up_write);
                    let _closed = up_write.shutdown(std::net::Shutdown::Both);
                }
                3 if udp => {
                    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    let waker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                    let at = socket.local_addr().unwrap();
                    let mut reply = vec![5, 0, 0, 1, 127, 0, 0, 1];
                    reply.extend_from_slice(&at.port().to_be_bytes());
                    client.write_all(&reply).unwrap();
                    let wake_from = waker.local_addr().unwrap();
                    let relaying = std::thread::spawn(move || relay(socket, wake_from, relayed));
                    // 控制连接断开即结束这次转发
                    let _closed = std::io::copy(&mut client, &mut std::io::sink());
                    waker.send_to(b"stop", at).unwrap();
                    relaying.join().unwrap();
                }
                _ => {
                    let _closed = client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]);
                }
            }
        }

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (connected, relayed): (Seen, Seen) = Default::default();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (seen, sent, stopped) = (connected.clone(), relayed.clone(), stop.clone());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let Ok(client) = client else { continue };
                let (seen, sent) = (seen.clone(), sent.clone());
                std::thread::spawn(move || serve(client, udp, seen, sent));
            }
        });
        Socks {
            port,
            connected,
            relayed,
            stop,
        }
    }

    fn url(&self) -> Url {
        Url::parse(&format!("socks5://127.0.0.1:{}", self.port)).unwrap()
    }
}

/// 取 `uri` 的种子信息，等到报出含 `wanted` 的 BT 代理的问题（之前报的别的问题，如 libtorrent 自己连代理出的错，
/// 跳过）。代理的问题由后台的探测记下，取到种子信息比它还早时这一次一回也没报：放弃了再取一次，最多 20 秒。
fn reports_proxy_problem(rt: &Runtime, service: &Service, uri: &str, folder: &Path, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = None;
    while Instant::now() < deadline {
        let mut events = service.subscribe();
        let id = pasted(rt, service, uri, folder);
        let found = fetching(rt, &mut events, id, |progress| {
            last = progress.proxy_problem.clone().or(last.take());
            last.as_ref()
                .is_some_and(|problem| problem.contains(wanted))
                .then_some(())
        });
        rt.block_on(service.discard(id)).unwrap().unwrap();
        if found.is_some() {
            return;
        }
    }
    panic!("没报出「{wanted}」：{last:?}");
}

/// BT 经 SOCKS5 代理：磁力链接连做种的一方经代理转发（TCP 与 uTP 都经它），取到种子信息；HTTP 代理不收。代理连不上、
/// 不转发 UDP 时，取种子信息的进度里报出原因。
#[test]
fn torrents_connect_through_the_socks_proxy() {
    let dir = test_dir("socks-proxy");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let seeder_at = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, seeder.listen_port()));
    let rt = runtime();
    let (service, _events) = service(&dir.join("tasks.sqlite"));
    assert!(matches!(
        service.set_torrent_proxy(Some(Url::parse("http://127.0.0.1:1").unwrap())),
        Err(Error::InvalidInput(_))
    ));

    let socks = Socks::start(true);
    service.set_torrent_proxy(Some(socks.url())).unwrap();
    assert_eq!(service.settings().unwrap().torrent_proxy, Some(socks.url()));
    let uri = magnet(&id, &seeder);
    let (task, info) = paste(&rt, &service, &uri, &dir);
    assert_eq!(info.info_hash, id.as_str());
    rt.block_on(service.discard(task)).unwrap().unwrap();
    let through =
        |seen: &Mutex<Vec<std::net::SocketAddr>>| seen.lock().unwrap().contains(&seeder_at);
    assert!(
        through(&socks.connected) || through(&socks.relayed),
        "没经代理连做种的一方"
    );
    // 会话刚建起时 UDP 转发还没谈好，第一次连节点的 uTP 发不出去、改走 TCP；再取一次时 uTP 经代理的 UDP 转发
    let (task, _) = paste(&rt, &service, &uri, &dir);
    rt.block_on(service.discard(task)).unwrap().unwrap();
    assert!(
        through(&socks.relayed),
        "uTP 没经代理转发：{:?}",
        socks.relayed.lock().unwrap()
    );

    // 不转发 UDP 的代理
    let tcp_only = Socks::start(false);
    service.set_torrent_proxy(Some(tcp_only.url())).unwrap();
    reports_proxy_problem(&rt, &service, &uri, &dir, "不转发 UDP");

    // 连不上的代理：端口上没人
    let closed = tcp_only.url();
    drop(tcp_only);
    service.set_torrent_proxy(Some(closed)).unwrap();
    reports_proxy_problem(&rt, &service, &uri, &dir, "无法连接代理");
    drop(service);
    drop(seeder);
}

/// 磁力链接取到种子信息、停下选文件时关掉应用：重开后还在等，可选项由存着的种子信息得出（不重新取：做种的一方已
/// 不在），选了即下不了也照样定下；同一条磁力链接仍占着。
#[test]
fn a_magnet_waiting_for_files_keeps_its_choices_across_reopening() {
    let dir = test_dir("waiting-files");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let folder = dir.join("downloads");
    let store = dir.join("tasks.sqlite");
    let rt = runtime();
    let uri = magnet(&id, &seeder);
    let (task, info) = {
        let (service, _events) = service(&store);
        paste(&rt, &service, &uri, &folder)
    };
    drop(seeder);

    let (service, mut events) = service(&store);
    assert_eq!(
        service.task(task).unwrap().status,
        Status::Waiting(Ask::Files)
    );
    let restored = rt.block_on(async {
        let waiting = async {
            loop {
                if let Event::Stage { id: at, stage } = events.recv().await.unwrap()
                    && at == task
                {
                    return *stage.expect("可选项还在");
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), waiting).await
    });
    assert_eq!(
        restored.expect("30 秒内没给出可选项"),
        Stage::Asking(Offer::Files {
            info: Box::new(info.clone()),
            pikpak: false,
        })
    );
    assert!(service.stage(task).unwrap().is_some());
    let again = rt.block_on(service.paste(&uri, &folder, 2)).unwrap();
    assert!(
        matches!(again.as_slice(), [Err(rejected)] if matches!(*rejected.reason, Error::TorrentTaken(at) if at == task)),
        "{again:?}"
    );
    let mut watching = service.subscribe();
    service
        .choose(
            task,
            Answer::Files {
                wanted: all(&info),
                folder: folder.clone(),
            },
        )
        .unwrap();
    let settled = rt.block_on(async {
        loop {
            if let Event::Changed { task: changed } = watching.recv().await.unwrap()
                && changed.id == task
                && changed.spec.pending().is_none()
            {
                return *changed;
            }
        }
    });
    assert_eq!(settled.spec.torrent().unwrap().root, folder.join("album"));
    assert_eq!(settled.spec.title, "album");
    rt.block_on(service.discard(task)).unwrap().unwrap();
}

/// 8b 综合验证：公共 tracker 缓存持久化（重启后即使拉取源不可用仍即刻使用缓存）、监听端口范围与持久化、
/// 自定义 DHT 引导节点持久化、以及运行/做种中的 `reannounce_torrent` 与诊断排序。
#[test]
fn public_tracker_cache_bt_settings_and_reannounce_work_end_to_end() {
    let dir = test_dir("bt-8b-e2e");
    let (seeder, id) = seed(&dir.join("seed"), false, false);
    let public = Tracker::start(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    public.point_to(&seeder);
    let store_path = dir.join("tasks.sqlite");
    let rt = runtime();

    // 首次拉取公共 tracker 并落盘到 <dir>/public_trackers.txt
    {
        let (service, _events) = service_with(&store_path, vec![public.list.clone()]);
        service.set_proxy(&Proxy::Direct).unwrap();
        // 端口范围校验、随机端口立即落库与指定端口持久化
        assert!(matches!(
            service.set_torrent_port(Some(80)),
            Err(Error::TorrentPort(80))
        ));
        service.set_torrent_port(None).unwrap();
        let random_port = service
            .settings()
            .unwrap()
            .torrent_port
            .expect("设置随机端口应立即分配并落库");
        assert!(solen_app::Settings::TORRENT_PORT.contains(&random_port));
        service.set_torrent_port(Some(51413)).unwrap();
        assert_eq!(service.settings().unwrap().torrent_port, Some(51413));
        // 自定义 DHT 引导节点校验与持久化
        assert!(matches!(
            service.set_dht_bootstrap_nodes(vec!["bad-node".to_owned()]),
            Err(Error::DhtBootstrap(_))
        ));
        service
            .set_dht_bootstrap_nodes(vec![
                "DHT.Libtorrent.Org:25401".to_owned(),
                "router.bt.ouinet.work:6881".to_owned(),
            ])
            .unwrap();
        assert_eq!(
            service.settings().unwrap().dht_bootstrap_nodes,
            vec![
                "dht.libtorrent.org:25401".to_owned(),
                "router.bt.ouinet.work:6881".to_owned()
            ]
        );
        // 粘贴裸 40 位 InfoHash（自动补全 magnet:），经公共 tracker 找到做种方
        let raw_hash = id.to_string();
        let _resume = fetched(&rt, &service, &dir, &raw_hash);
        assert!(public.announced(&id));
        service.close().unwrap();
    }
    let cache_file = dir.join("public_trackers.txt");
    assert!(cache_file.is_file(), "公共 tracker 缓存应已落盘");

    // 二次重启：给一个不可达的公共 tracker 列表源，但因为有缓存文件，启动即用仍能找到节点并下完
    let (seeder2, id2) = seed(&dir.join("seed2"), false, false);
    public.point_to(&seeder2);
    let (service, mut events) = service_with(&store_path, vec![Url::parse(REFUSED).unwrap()]);
    service.set_proxy(&Proxy::Direct).unwrap();
    // 设置在重启后完整保留
    assert_eq!(service.settings().unwrap().torrent_port, Some(51413));
    assert_eq!(
        service.settings().unwrap().dht_bootstrap_nodes,
        vec![
            "dht.libtorrent.org:25401".to_owned(),
            "router.bt.ouinet.work:6881".to_owned()
        ]
    );
    let (task, _) = start(&rt, &service, &id2.to_string(), &dir.join("downloads"), all);
    assert_eq!(
        rt.block_on(until(&mut events, task.id, |_| false)),
        Some(Status::Done)
    );
    rt.block_on(seeding(&mut events, task.id));
    // 做种中可手动刷新节点，且诊断按 Bad → Warn → Ok 排序
    service.reannounce_torrent(task.id).unwrap();
    let checks = rt.block_on(service.diagnose(task.id)).unwrap().unwrap();
    assert!(
        checks.windows(2).all(|pair| pair[0].level >= pair[1].level),
        "诊断面板应按 Bad → Warn → Ok 置顶异常项：{checks:?}"
    );
    service.close().unwrap();
    drop(seeder);
    drop(seeder2);
}

/// 端到端验证：BT 任务下载中/完成后动态改选文件（共享边界块 .parts 无损复用、不重复下载）、
/// 顺序下载与首尾块优先开关持久化并在重启后保留。
#[test]
fn dynamic_file_selection_and_sequential_options_persist_and_finish() {
    let dir = test_dir("dynamic-files-and-options");
    let store_path = dir.join("tasks.sqlite");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let rt = Runtime::new().unwrap();
    // v1_only=true 让 a.bin 与 b.bin 共享边界块
    let (seeder, id) = seed(&dir.join("seed"), false, true);
    let uri = magnet(&id, &seeder);

    let task_id = {
        let (service, mut events) = service_with(&store_path, Vec::new());
        service.set_seeding(Seeding::Off).unwrap();

        // 1. 仅选 a.bin 开始下载，途中开启顺序下载与首尾块优先
        let (task, info) = start(&rt, &service, &uri, &downloads, |info| {
            info.files
                .iter()
                .filter(|f| f.path.ends_with("a.bin"))
                .map(|f| f.index)
                .collect()
        });
        let idx_a = info
            .files
            .iter()
            .find(|f| f.path.ends_with("a.bin"))
            .unwrap()
            .index;
        let idx_b = info
            .files
            .iter()
            .find(|f| f.path.ends_with("b.bin"))
            .unwrap()
            .index;

        let updated = service
            .set_torrent_options(task.id, Some(true), Some(true))
            .unwrap();
        let spec = updated.spec.torrent().unwrap();
        assert!(spec.sequential && spec.prioritize_first_last);

        assert_eq!(
            rt.block_on(until(&mut events, task.id, |_| false)),
            Some(Status::Done)
        );
        assert_eq!(
            std::fs::read(downloads.join("album/a.bin")).unwrap(),
            content(A, 1)
        );
        assert!(!downloads.join("album/b.bin").exists());

        // 2. 已完成非做种任务动态增选 b.bin：状态自动切回 Paused，重启服务后保留顺序/首尾块开关并补下 b.bin
        let files_before = rt
            .block_on(service.torrent_files(task.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            files_before.iter().find(|f| f.index == idx_a).unwrap().done,
            u64::from(A)
        );
        assert!(
            !files_before
                .iter()
                .find(|f| f.index == idx_b)
                .unwrap()
                .wanted
        );

        let reopened = rt
            .block_on(service.set_torrent_files(task.id, vec![idx_a, idx_b]))
            .unwrap()
            .unwrap();
        assert_eq!(reopened.status, Status::Paused);
        service.close().unwrap();
        task.id
    };

    // 3. 重启后确认 sequential/prioritize_first_last 保留，继续下载补齐 b.bin 且两文件内容 100% 准确
    let (service, mut events) = service_with(&store_path, Vec::new());
    let persisted = service
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap();
    let persisted_spec = persisted.spec.torrent().unwrap();
    assert!(persisted_spec.sequential && persisted_spec.prioritize_first_last);

    service.resume(task_id).unwrap();
    assert_eq!(
        rt.block_on(until(&mut events, task_id, |_| false)),
        Some(Status::Done)
    );
    assert_eq!(
        std::fs::read(downloads.join("album/a.bin")).unwrap(),
        content(A, 1)
    );
    assert_eq!(
        std::fs::read(downloads.join("album/b.bin")).unwrap(),
        content(B, 2)
    );
    service.close().unwrap();
    drop(seeder);
}
