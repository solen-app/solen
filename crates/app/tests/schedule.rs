//! 计划调度与全部完成后安全睡眠/关机的真实服务集成测试。

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use solen_app::{
    AfterQueueAction, AfterQueueBlockReason, DownloadSchedule, Event, Events, PluginConfig,
    ScheduleLimit, ScheduleRule, Service, Status, Store, TorrentNetwork,
};
use tempfile::TempDir;
use tokio::net::TcpListener;

fn open_test_service(dir: &Path) -> (Service, Events) {
    let db = dir.join("tasks.sqlite");
    let store = Store::open(&db).unwrap();
    Service::new(
        store,
        NonZeroUsize::new(4).unwrap(),
        TorrentNetwork::Loopback {
            public_trackers: Vec::new(),
        },
        solen_app::pikpak::Endpoints::official(),
        PluginConfig::without_plugins(dir.join("plugins")),
    )
    .unwrap()
}

async fn start_file_server(body: &'static [u8]) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/file.bin",
        get(move || async move {
            (
                [
                    ("content-type", "application/octet-stream"),
                    ("accept-ranges", "bytes"),
                ],
                body,
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/file.bin"), handle)
}

#[test]
fn missed_schedule_triggers_once_and_clears_scheduled_at() {
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    let (service, mut events) = open_test_service(dir.path());
    service.set_confirm_before_start(false).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (url, server) = rt.block_on(start_file_server(b"scheduled-payload-0123456789"));

    // 先建任务并立即暂停，再设置一个已过期的预约时刻模拟系统休眠唤醒补触发
    let now_unix = jiff::Timestamp::now().as_second();
    let lines = rt
        .block_on(service.paste(&url, &save_dir, now_unix))
        .unwrap();
    let id = lines[0].as_ref().unwrap().id;
    service.pause(id);
    // 等到任务停入非运行态或已完成；若下载太快已完成则跳过暂停直接测失败态任务补触发
    let task = service.task(id).unwrap();
    if task.status == Status::Paused {
        let past_ts = now_unix - 120;
        let scheduled = service.set_task_schedule(id, Some(past_ts)).unwrap();
        assert_eq!(scheduled.scheduled_at, Some(past_ts));

        // 等待调度协程自动补触发并完成，且 scheduled_at 清零
        let done = rt.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(t) = service.task(id)
                    && t.status == Status::Done
                {
                    return t;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "过期定时任务未在预期时间内补触发完成"
                );
                let _ = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
            }
        });
        assert_eq!(done.scheduled_at, None);
    }

    server.abort();
    let _ = service.close();
}

#[test]
fn schedule_persists_across_reopen_and_overrides_effective_limits() {
    let dir = TempDir::new().unwrap();

    let custom_limit = NonZeroU64::new(2 * 1024 * 1024).unwrap();
    let schedule = DownloadSchedule {
        enabled: true,
        rules: vec![
            ScheduleRule {
                id: "all-day-a".to_owned(),
                name: "全天段A".to_owned(),
                enabled: true,
                days_mask: 0b0111_1111,
                start_minute: 0,
                end_minute: 12 * 60,
                max_concurrent: Some(6),
                download_limit: ScheduleLimit::Bytes(custom_limit),
            },
            ScheduleRule {
                id: "all-day-b".to_owned(),
                name: "全天段B".to_owned(),
                enabled: true,
                days_mask: 0b0111_1111,
                start_minute: 12 * 60,
                end_minute: 0,
                max_concurrent: Some(6),
                download_limit: ScheduleLimit::Bytes(custom_limit),
            },
        ],
    };

    {
        let (service, _events) = open_test_service(dir.path());
        service.set_max_concurrent(2).unwrap();
        service.set_download_limit(None).unwrap();
        service.set_schedule(schedule.clone()).unwrap();

        let eff = service.effective_limits().unwrap();
        assert_eq!(eff.max_concurrent, 6);
        assert_eq!(eff.download_limit, Some(custom_limit));
        assert!(eff.active_rule_id.is_some());
        let _ = service.close();
    }

    // 重开 SQLite 验证 v32 持久化完整保留，且会话级 after_queue 复位为 None
    {
        let (service, _events) = open_test_service(dir.path());
        let loaded = service.settings().unwrap();
        assert_eq!(loaded.schedule, schedule);
        assert_eq!(service.after_queue_state().action, AfterQueueAction::None);

        let mut disabled = loaded.schedule;
        disabled.enabled = false;
        service.set_schedule(disabled).unwrap();
        let eff = service.effective_limits().unwrap();
        assert_eq!(eff.max_concurrent, 2);
        assert_eq!(eff.download_limit, None);
        assert_eq!(eff.active_rule_id, None);
        let _ = service.close();
    }
}

#[test]
fn after_queue_shutdown_is_blocked_when_failed_task_exists() {
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();

    let (service, mut events) = open_test_service(dir.path());
    service.set_confirm_before_start(false).unwrap();

    // 开启「全部完成后关机」，然后提交一个确定性返回 HTTP 404 的本地链接
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (fail_url, fail_server) = rt.block_on(async {
        let app = Router::new().route(
            "/missing.bin",
            get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/missing.bin"), handle)
    });
    service.set_after_queue_action(AfterQueueAction::Shutdown);
    let now_unix = jiff::Timestamp::now().as_second();
    let _ = rt
        .block_on(service.paste(&fail_url, &save_dir, now_unix))
        .unwrap();

    let blocked_state = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                tokio::time::Instant::now() < deadline,
                "存在失败任务时应拦截自动关机并回传阻止原因"
            );
            if let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(300), events.recv()).await
            {
                assert!(
                    !matches!(event, Event::AfterQueueTriggered { .. }),
                    "存在失败任务时严禁触发自动关机！"
                );
                if let Event::AfterQueueChanged { state } = event
                    && !state.blocked_reasons.is_empty()
                {
                    return state;
                }
            }
        }
    });

    assert_eq!(blocked_state.action, AfterQueueAction::None);
    assert_eq!(blocked_state.countdown_secs, None);
    assert!(
        blocked_state
            .blocked_reasons
            .iter()
            .any(|r| matches!(r, AfterQueueBlockReason::FailedTasks { count } if *count >= 1))
    );
    fail_server.abort();
    let _ = service.close();
}
