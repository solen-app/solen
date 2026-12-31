//! 桌面应用的入口：打开任务存储、启动任务服务、建托盘、开主窗口；任务存储已被开着的应用占着时，把启动参数里的链接
//! 转交给它后退出（见 solen-instance）。有任务在跑时关掉主窗口可以让它们在后台继续，应用只在明确退出时退出（见
//! main_window）。

// Windows 上按图形界面程序链接，不带控制台窗口。起控制台程序（python、taskkill、powershell 等）的子进程要带
// CREATE_NO_WINDOW，否则每起一个就弹一个控制台窗口。
#![windows_subsystem = "windows"]

#[macro_use]
mod i18n;
mod backdrop;
mod clipboard;
mod clock;
mod control;
mod disk_access;
mod format;
mod headers;
mod main_window;
mod native_messaging;
mod notifications;
mod pages;
mod places;
mod player;
mod plugin_ui;
mod plugins;
mod power;
mod rate;
mod route;
mod settings;
mod shell;
mod signals;
mod stage;
mod tasks;
mod theme;
mod toolbox;
mod tray;
mod ui;
mod updates;
mod video;
mod vod_picker;
mod wait;
mod web_route;
mod widgets;

use std::borrow::Cow;
#[cfg(target_os = "windows")]
use std::cell::Cell;
use std::ffi::OsString;
use std::num::NonZeroUsize;
#[cfg(any(target_os = "windows", test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AppContext as _, AssetSource, Bounds, FontWeight, ParentElement as _, QuitMode, Render,
    SharedString, Styled as _, WindowBounds, WindowOptions, div, px, size,
};
use solen_app::{DataDir, PagePace, Service, Store, TorrentNetwork};
use solen_instance::HandOverError;

use crate::control::Control;
use crate::tasks::Tasks;
use crate::tray::Tray;
use crate::ui::{PAD, TITLE_HEIGHT};
use crate::updates::Updates;

/// 全部任务合计同时最多多少个请求（见 `Engine::new`）。
const MAX_REQUESTS: NonZeroUsize = NonZeroUsize::new(32).unwrap();

/// 随应用打包的字体：Geist 1.9.2 的 300 到 600 四个字重与 Geist Mono 的 400、500（SIL OFL 1.1，许可证见同目录
/// OFL.txt）。界面最粗用到 600。
const FONTS: [&[u8]; 6] = [
    include_bytes!("../assets/fonts/Geist-Light.ttf"),
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Medium.ttf"),
];

/// 随应用带的 Python 与 QuickJS-NG（make runtime 备好、build.rs 交来，见 scripts/runtime.py）：第一次安装或启动插件时解进
/// 插件目录。
#[cfg(bundled_runtime)]
fn bundle() -> Option<solen_app::plugin::Bundle> {
    use std::borrow::Cow;
    Some(solen_app::plugin::Bundle {
        python: solen_app::plugin::Bundled {
            id: env!("SOLEN_RUNTIME_PYTHON_ID").to_owned(),
            bytes: Cow::Borrowed(include_bytes!(env!("SOLEN_RUNTIME_PYTHON_PATH"))),
            executable: env!("SOLEN_RUNTIME_PYTHON_EXECUTABLE").to_owned(),
        },
        quickjs: solen_app::plugin::Bundled {
            id: env!("SOLEN_RUNTIME_QUICKJS_ID").to_owned(),
            bytes: Cow::Borrowed(include_bytes!(env!("SOLEN_RUNTIME_QUICKJS_PATH"))),
            executable: env!("SOLEN_RUNTIME_QUICKJS_FILE").to_owned(),
        },
    })
}

/// 应用不发布的平台没有随带的运行时：插件装不了。
#[cfg(not(bundled_runtime))]
fn bundle() -> Option<solen_app::plugin::Bundle> {
    None
}

/// 解析应用数据根目录：macOS / Linux 为系统应用数据目录下的 `solen`（首次启动自动迁入同级 `0.5.x` 的 `hs-dlx` 数据），
/// Windows 优先使用程序旁的 `data/` 目录（否则回退 `%LOCALAPPDATA%\solen`）并在首次启动时迁移旧版 Roaming 目录数据。
fn resolve_data_dir() -> std::io::Result<DataDir> {
    let exe = std::env::current_exe()?;
    let local = dirs::data_local_dir();
    let roaming = dirs::data_dir();
    DataDir::resolve(exe.parent(), local.as_deref(), roaming.as_deref())
}

/// 设置里没有保存位置时，新建任务默认保存到哪：下载目录，没有时影片目录，再没有时主目录。
fn default_folder() -> Option<PathBuf> {
    dirs::download_dir()
        .or_else(dirs::video_dir)
        .or_else(dirs::home_dir)
}

/// 启动参数：开控制协议，后面跟端口（0 为由系统分配）。
const CONTROL_PORT: &str = "--control-port";

/// 启动参数里给的。
#[derive(Debug, Default, PartialEq, Eq)]
struct Arguments {
    /// 要建任务的链接：从终端或别的程序把链接交给应用。不是 UTF-8 的字节换成了替换字符，粘贴栏下面会提示它不是链接
    link: Option<String>,
    /// 只对这一次运行开控制协议的端口
    control_port: Option<u16>,
}

/// 读出启动参数（不含程序名）；链接只取第一个。端口没写或不对时为原因。
fn arguments(given: impl Iterator<Item = OsString>) -> Result<Arguments, String> {
    let mut given = given.map(|argument| argument.to_string_lossy().into_owned());
    let mut arguments = Arguments::default();
    while let Some(argument) = given.next() {
        if argument == CONTROL_PORT {
            let port = given.next().and_then(|port| port.parse().ok());
            let port = port.ok_or_else(|| {
                tr_format!(
                    "{CONTROL_PORT} 后应为 0 到 65535 的端口",
                    "{CONTROL_PORT} 後應為 0 到 65535 的連接埠",
                    "Enter a port from 0 to 65535 after {CONTROL_PORT}"
                )
            })?;
            arguments.control_port = Some(port);
        } else {
            arguments.link.get_or_insert(argument);
        }
    }
    Ok(arguments)
}

// 在 `gpui_kit::assets::Assets` 默认组件图标之外额外嵌入的顶栏、位置与浮层图标（只嵌用到的，不引入整套全量目录）。
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Blocks,
        Check,
        ChevronRight,
        Download,
        Folder,
        Link,
        ListFilter,
        Search
    ]
);

/// 应用的资源源：优先查额外嵌入的图标，再回退到组件库默认图标集。
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Some(data) = ExtraIcons.load(path)? {
            return Ok(Some(data));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut items = gpui_kit::assets::Assets.list(path)?;
        items.extend(ExtraIcons.list(path)?);
        Ok(items)
    }
}

/// 打开平台。Linux 上有 X11（含 Wayland 会话里的 XWayland）时只用它：内置网页只能嵌进 X11 窗口；没有时照默认选，
/// 打开网页时说明原因。
fn application() -> gpui_kit::Application {
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        return gpui_kit::platform::linux(gpui_kit::WindowingModes::X11);
    }
    gpui_kit::application()
}

fn main() {
    // 浏览器 Native Messaging 宿主模式必须在初始化 GPUI / wgpu / 托盘之前立即拦截进入，
    // 且严禁向 stdout 打印任何非协议帧内容（清单 path 为纯可执行文件路径，不附带参数）。
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(caller) = native_messaging::detect_invocation(&raw_args) {
        std::process::exit(native_messaging::run_stdio_bridge(caller));
    }
    // 本机分权 MCP stdio 桥接模式（`solen --mcp-stdio`）：在初始化任何图形上下文前直接以标准输入输出转发至运行中桌面宿主。
    if raw_args.iter().any(|arg| arg == "--mcp-stdio") {
        let code = match resolve_data_dir() {
            Ok(data_dir) => solen_control::run_mcp_stdio_bridge(&data_dir.mcp()),
            Err(err) => {
                eprintln!("无法定位 Solen 数据目录：{err}");
                1
            }
        };
        std::process::exit(code);
    }
    i18n::set_default(solen_app::Language::system());
    // 尽早注册已知的便携版崩溃日志目录（绝不创建目录或认领陌生 data/），确保 GPUI 平台与 DirectX
    // 初始化阶段发生 panic 时也能落盘到便携 data/crashes/；待完整解析数据目录后会再次更新。
    #[cfg(target_os = "windows")]
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent().and_then(early_portable_crash_dir)
    {
        solen_app::set_crash_dir(dir);
    }
    // 自动化控制模式（--control-port）或 CI 环境禁止弹出模态系统对话框，避免无人值守测试卡死。
    let allow_native_dialogs =
        !raw_args.iter().any(|arg| arg == CONTROL_PORT) && std::env::var_os("CI").is_none();
    // panic 是不变量被破坏：照常打印后中止进程，不让界面带着坏掉的状态继续，也不让任务服务里的任务悄悄消失；存储里
    // 还标着运行中的任务下次打开时按暂停处理。背景渲染器等 GPU 初始化、画帧与释放的那一刻除外：wgpu 把设备丢失等外部
    // 故障当 panic 报，渲染器收住后只停掉背景（见 solen_scene::panics_contained）
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !solen_scene::panics_contained() {
            let logged = solen_app::write_crash_log(env!("CARGO_PKG_VERSION"), info);
            report(info);
            #[cfg(target_os = "windows")]
            if allow_native_dialogs {
                let payload = info
                    .payload()
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| info.payload().downcast_ref::<&str>().copied())
                    .unwrap_or("unknown internal error");
                let title = if STARTUP_COMPLETE.load(Ordering::Acquire) {
                    tr!(
                        "Solen 遇到严重错误",
                        "Solen 遇到嚴重錯誤",
                        "Solen encountered a fatal error"
                    )
                } else {
                    tr!("Solen 启动失败", "Solen 啟動失敗", "Solen failed to start")
                };
                show_windows_fatal_dialog(title, payload, logged.as_deref());
            }
            #[cfg(not(target_os = "windows"))]
            let _ = (&logged, allow_native_dialogs);
            std::process::abort();
        }
        report(info);
    }));
    // 程序坞、注销、关机时先问：在 GPUI 设好应用代理之前给它加上询问的方法（回调见 main_window）
    #[cfg(target_os = "macos")]
    solen_macos::install();
    let app = application().with_assets(AppAssets);
    // 点程序坞里的图标：回到窗口（关着时重新打开）
    app.on_reopen(main_window::reopen);
    // 拖入程序坞图标或系统协议打开的 URL / 种子文件：统一转交主窗口建单
    app.on_open_urls(main_window::queue_external_urls);
    app.run(move |cx| {
            gpui_kit::init(cx);
            i18n::set(solen_app::Language::system(), cx);
            cx.text_system()
                .add_fonts(FONTS.iter().map(|font| Cow::Borrowed(*font)).collect())
                .expect("随应用打包的字体是有效的 TrueType 文件");
            // 输入框等组件跟着窗口的深色底；窗口的根按它的字体排字
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            gpui_kit::component::Theme::update(cx, |theme| {
                theme.font_family = widgets::SANS.into();
                theme.mono_font_family = widgets::MONO.into();
                // 内容放不下时滚动条一直在：看得出还有
                theme.scrollbar_mode = gpui_kit::component::scroll::ScrollbarMode::Always;
            });
            cx.bind_keys(shell::key_bindings());
            let started = arguments(std::env::args_os().skip(1))
                .map_err(|reason| Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), reason))
                .and_then(|arguments| {
                    #[cfg(target_os = "windows")]
                    if let Ok(exe) = std::env::current_exe()
                        && let Some(exe_dir) = exe.parent()
                        && is_windows_zip_preview_dir(exe_dir, &std::env::temp_dir())
                    {
                        return Err(Failure::new(
                            tr!("请先解压后再运行", "請先解壓縮後再執行", "Extract before running"),
                            tr!(
                                "检测到 Solen 正从压缩包临时预览目录直接启动，缺少随附运行库与数据目录。请先将压缩包完整解压到独立文件夹，再运行 solen.exe。",
                                "偵測到 Solen 正從壓縮檔暫存預覽目錄直接啟動，缺少隨附執行庫與資料目錄。請先將壓縮檔完整解壓縮到獨立資料夾，再執行 solen.exe。",
                                "Solen was launched directly from a temporary archive preview folder without its bundled runtime files. Extract the full ZIP archive to a separate folder first, then run solen.exe."
                            ),
                        ));
                    }
                    let data_dir = resolve_data_dir().map_err(|error| {
                        let detail = if error.kind() == std::io::ErrorKind::InvalidData {
                            tr_format!(
                                "无法确认以下目录属于 Solen。请将程序安装或解压到单独的空文件夹。{error}",
                                "無法確認以下目錄屬於 Solen。請將程式安裝或解壓縮到獨立的空資料夾。{error}",
                                "Solen could not identify this data folder. Install or extract Solen to a separate empty folder. {error}"
                            )
                        } else {
                            tr_format!("无法打开应用数据目录：{error}", "無法開啟應用程式資料目錄：{error}", "Cannot open the app data folder. {error}")
                        };
                        Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), detail)
                    })?;
                    solen_app::set_crash_dir(data_dir.crashes());
                    Ok((arguments, data_dir))
                })
                .and_then(|(Arguments { link, control_port }, data_dir)| {
                    let path = data_dir.store();
                    let store = match Store::open_for_desktop(&path) {
                        Ok(store) => store,
                        // 已经开着一个：把链接交给它（或请它到前台）就退出
                        Err(solen_app::Error::InUse(_)) if control_port.is_some() => {
                            return Err(Failure::new(
                                tr!("Solen 已经在运行", "Solen 已經在執行", "Solen is already running"),
                                tr_format!("{CONTROL_PORT} 只在启动应用时有效，请先退出已打开的应用", "{CONTROL_PORT} 只在啟動應用程式時有效，請先結束已開啟的應用程式", "Quit Solen before launching it with {CONTROL_PORT}."),
                            ));
                        }
                        Err(solen_app::Error::InUse(_)) => {
                            return match solen_instance::hand_over(&path, link.as_deref()) {
                                Ok(()) => Ok(None),
                                Err(HandOverError::Leaving) => Err(Failure::new(
                                    tr!("Solen 正在退出", "Solen 正在結束", "Solen is quitting"),
                                    match &link {
                                        Some(link) => {
                                            tr_format!("请在退出后重新打开这个链接：{link}", "請在結束後重新開啟這個連結：{link}", "Reopen this link after Solen quits. {link}")
                                        }
                                        None => tr!("请在退出后重新打开", "請在結束後重新開啟", "Reopen Solen after it quits.").to_owned(),
                                    },
                                )),
                                Err(HandOverError::Failed(reason)) => Err(Failure::new(
                                    tr!("Solen 已经在运行", "Solen 已經在執行", "Solen is already running"),
                                    match &link {
                                        Some(link) => tr_format!("无法把链接交给已打开的窗口（{reason}），请在该窗口中粘贴 {link}", "無法把連結交給已開啟的視窗（{reason}），請在該視窗中貼上 {link}", "Could not send the link to the open window ({reason}). Paste {link} there."
                                        ),
                                        None => tr_format!("无法切换到已打开的窗口（{reason}），请手动切换", "無法切換到已開啟的視窗（{reason}），請手動切換", "Could not activate the open window ({reason}). Switch to it manually."
                                        ),
                                    },
                                )),
                            };
                        }
                        Err(error) => return Err(Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), i18n::error(&error))),
                    };
                    let handoffs = solen_instance::listen(&path);
                    let (service, events) = Service::new(
                        store,
                        MAX_REQUESTS,
                        TorrentNetwork::Internet,
                        solen_app::pikpak::Endpoints::official(),
                        // 插件放在数据根目录的 plugins 下；旧版本的 components 存在时启动后自动迁移并清理
                        solen_app::PluginConfig {
                            legacy: Some(data_dir.legacy_components()),
                            ..solen_app::PluginConfig::official(data_dir.plugins(), bundle())
                        },
                    )
                        .map_err(|error| Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), i18n::error(&error)))?;
                    let webview_dir = cfg!(target_os = "windows").then(|| data_dir.webview());
                    let pages = Arc::new(pages::Host::new(webview_dir));
                    service.set_page_host(pages.clone(), PagePace::default());
                    let settings = service
                        .settings()
                        .map_err(|error| Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), i18n::error(&error)))?;
                    theme::set(settings.theme);
                    i18n::set(settings.language.unwrap_or_else(solen_app::Language::system), cx);
                    let folder = settings
                        .folder
                        .clone()
                        .or_else(default_folder)
                        .ok_or_else(|| Failure::new(tr!("启动失败", "啟動失敗", "Startup failed"), tr!("找不到保存视频的目录", "找不到儲存影片的目錄", "Cannot locate a folder for videos")))?;
                    let update_mode = settings.update_mode;
                    Ok(Some((
                        service,
                        pages,
                        events,
                        folder,
                        data_dir,
                        settings,
                        handoffs,
                        update_mode,
                        link,
                        control_port,
                    )))
                });
            match started {
                Ok(None) => cx.quit(),
                Ok(Some((
                    service,
                    pages,
                    events,
                    folder,
                    data_dir,
                    settings,
                    handoffs,
                    update_mode,
                    link,
                    control_port,
                ))) => {
                    // 最后一个窗口关掉不自动退出：在后台继续时窗口关着、应用照跑；退出由 main_window 发出
                    cx.set_quit_mode(QuitMode::Explicit);
                    let update_dir = data_dir.update();
                    let control_file = data_dir.control();
                    let mcp_file = data_dir.mcp();
                    let bridge_file = data_dir.browser_bridge();
                    let relaunch_retry_file = data_dir.relaunch_retry();
                    let data_dir_root = data_dir.root.clone();
                    let portable = data_dir.portable;
                    let migration_notice = data_dir.notice.clone();
                    let tasks = cx.new(|cx| {
                        Tasks::new(service, events, folder, data_dir, settings, handoffs, cx)
                    });
                    let updates = cx.new(|cx| {
                        Updates::new(
                            tasks.clone(),
                            updates::feed(update_dir.clone()),
                            update_mode,
                            cx,
                        )
                    });
                    disk_access::DiskAccessGuide::install(
                        tasks.clone(),
                        relaunch_retry_file,
                        control_port,
                        cx,
                    );
                    main_window::install(tasks.clone(), pages, updates, cx);
                    Control::install(
                        tasks.clone(),
                        control_file,
                        mcp_file,
                        control_port,
                        portable,
                        cx,
                    );
                    native_messaging::BrowserBridge::install(
                        tasks.clone(),
                        bridge_file,
                        data_dir_root,
                        cx,
                    );
                    let mut problems = Vec::new();
                    if let Some(notice) = migration_notice {
                        problems.push(notice);
                    }
                    if let Some(reason) = solen_app::take_update_failure(&update_dir) {
                        problems.push(tr_format!("上次更新失败：{reason}", "上次更新失敗：{reason}", "Last update failed. {reason}"));
                    }
                    if let Err(left) = solen_app::sweep_update(&update_dir) {
                        problems.push(left);
                    }
                    #[cfg(target_os = "macos")]
                    if let Err(error) = main_window::ask_before_terminate(cx) {
                        problems.push(tr_format!("从程序坞退出或注销时无法先行询问：{error}", "從 Dock 結束或登出時無法先行詢問：{error}", "Unable to confirm before quitting from the Dock or logging out. {error}"));
                    }
                    if let Err(reason) =
                        Tray::install(tasks.clone(), main_window::from_tray, cx)
                    {
                        problems.push(tr_format!("{reason}。任务在后台继续时，再次打开应用可回到窗口", "{reason}。任務在背景繼續時，再次開啟應用程式可回到視窗", "{reason}. Reopen Solen to view tasks running in the background."
                        ));
                    }
                    tasks.update(cx, |tasks, cx| {
                        for problem in problems {
                            tasks.tell(problem, cx);
                        }
                    });
                    let activate_initial = !std::env::var_os("SOLEN_NO_ACTIVATE")
                        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                    assert!(
                        main_window::open_initial(link, activate_initial, cx, move |result, cx| {
                            if let Err(error) = result {
                                report_fatal_startup(
                                    tr!("启动失败", "啟動失敗", "Startup failed"),
                                    &tr_format!(
                                        "无法创建应用窗口：{error}",
                                        "無法建立應用程式視窗：{error}",
                                        "Could not create the application window. {error}"
                                    ),
                                    allow_native_dialogs,
                                );
                                std::process::exit(1);
                            }
                            #[cfg(target_os = "windows")]
                            STARTUP_COMPLETE.store(true, Ordering::Release);
                            disk_access::DiskAccessGuide::consume_relaunch_retry(cx);
                        }),
                        "任务状态刚装上"
                    );
                }
                Err(failure) => {
                    cx.set_quit_mode(QuitMode::LastWindowClosed);
                    let title = failure.title.clone();
                    let detail = failure.detail.clone();
                    let options = WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                            None,
                            size(px(560.), px(320.)),
                            cx,
                        ))),
                        window_min_size: None,
                        ..main_window::options(cx)
                    };
                    let open_task =
                        gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| failure));
                    cx.spawn(async move |_| {
                        if let Err(error) = open_task.await {
                            report_fatal_startup(
                                &title,
                                &format!("{detail}\n\n({error})"),
                                allow_native_dialogs,
                            );
                            std::process::exit(1);
                        }
                    })
                    .detach();
                }
            }
        });
}

/// 仅在已确认归属 Solen 的便携 `data/` 目录旁提前返回 `crashes/` 路径；不创建文件，不触碰陌生目录。
#[cfg(any(target_os = "windows", test))]
fn early_portable_crash_dir(exe_dir: &Path) -> Option<PathBuf> {
    let data = exe_dir.join("data");
    if data.join(".solen-data").is_file() || data.join("tasks.sqlite").is_file() {
        Some(data.join("crashes"))
    } else {
        None
    }
}

/// 判断是否正从 Windows 资源管理器的 `.zip` 临时预览目录（`%TEMP%\Temp<数字>_*.zip`）直接运行单文件：
/// 此类目录未解压随附的 `data/`、`.solen-managed-by` 与播放内核。
#[cfg(any(target_os = "windows", test))]
fn is_windows_zip_preview_dir(exe_dir: &Path, temp_dir: &Path) -> bool {
    if exe_dir.join("data").exists() || exe_dir.join(solen_app::MANAGED_BY_FILE).exists() {
        return false;
    }
    let exe_norm = std::fs::canonicalize(exe_dir).unwrap_or_else(|_| exe_dir.to_path_buf());
    let temp_norm = std::fs::canonicalize(temp_dir).unwrap_or_else(|_| temp_dir.to_path_buf());
    let exe_parts = normalized_path_components(&exe_norm);
    let temp_parts = normalized_path_components(&temp_norm);
    if temp_parts.is_empty() || exe_parts.len() <= temp_parts.len() {
        return false;
    }
    if !exe_parts
        .iter()
        .zip(&temp_parts)
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
    {
        return false;
    }
    exe_parts[temp_parts.len()..].iter().any(|name| {
        let lower = name.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("temp") else {
            return false;
        };
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with('_') && lower.ends_with(".zip")
    })
}

/// 剥离 Windows verbatim 前缀（`\\?\`）并按路径分隔符拆段，消除单边 `canonicalize` 成功与大小写差异。
#[cfg(any(target_os = "windows", test))]
fn normalized_path_components(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let trimmed = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\"))
        .unwrap_or(&raw);
    trimmed
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 主窗口是否已成功打开（用于区分致命错误弹窗标题是「启动失败」还是运行期「严重错误」）。
#[cfg(target_os = "windows")]
static STARTUP_COMPLETE: AtomicBool = AtomicBool::new(false);

/// 防止多线程同时触发致命崩溃时连续弹出多个系统对话框，或后到线程抢先 `abort()` 销毁正在显示的对话框。
#[cfg(target_os = "windows")]
static FATAL_DIALOG_SHOWN: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "windows")]
thread_local! {
    static IN_FATAL_DIALOG: Cell<bool> = const { Cell::new(false) };
}

#[cfg(target_os = "windows")]
fn show_windows_fatal_dialog(title: &str, detail: &str, log_path: Option<&Path>) {
    // 同一线程弹窗期间重入时直接返回，避免自死锁；其他并发崩溃线程在此驻留，等待首个弹窗线程在用户确认后统一结束进程。
    if IN_FATAL_DIALOG.get() {
        return;
    }
    if FATAL_DIALOG_SHOWN.swap(true, Ordering::AcqRel) {
        loop {
            std::thread::park();
        }
    }
    IN_FATAL_DIALOG.set(true);
    let body = format_fatal_dialog_message(detail, log_path);
    solen_webview::show_error_dialog(title, &body);
}

/// 组装面向用户的致命错误弹窗正文（对敏感片段脱敏，识别图形/DirectX 故障并附带排查指引与日志路径）。
#[cfg(any(target_os = "windows", test))]
fn format_fatal_dialog_message(detail: &str, log_path: Option<&Path>) -> String {
    let safe_detail = solen_app::redact::redact_text(detail);
    let lower = safe_detail.to_ascii_lowercase();
    let graphics_hint = [
        "directx",
        "directwrite",
        "directcomposition",
        "direct manipulation",
        "d3d11",
        "dxgi",
        "swap chain",
    ]
    .iter()
    .any(|needle| lower.contains(needle));

    let mut lines = vec![safe_detail];
    if graphics_hint {
        lines.push(
            tr!(
                "提示：请确认系统为 Windows 10 1809 及以上版本并更新显卡驱动；若在远程桌面或老旧显卡环境下仍无法打开，可尝试设置环境变量 GPUI_DISABLE_DIRECT_COMPOSITION=1 后重试。",
                "提示：請確認系統為 Windows 10 1809 及以上版本並更新顯示卡驅動；若在遠端桌面或老舊顯示卡環境下仍無法開啟，可嘗試設定環境變數 GPUI_DISABLE_DIRECT_COMPOSITION=1 後重試。",
                "Tip: Ensure Windows 10 1809 or newer with up-to-date graphics drivers. On remote desktop or older GPUs, try setting GPUI_DISABLE_DIRECT_COMPOSITION=1 and relaunching."
            )
            .to_owned(),
        );
    }
    if let Some(path) = log_path {
        lines.push(tr_format!(
            "错误日志：{}",
            "錯誤日誌：{}",
            "Crash log: {}",
            path.display()
        ));
    }
    lines.join("\n\n")
}

/// 当界面窗口（含启动失败窗口自身）无法打开时，将错误落盘、输出到 stderr，并在 Windows 交互桌面弹出原生提示框。
fn report_fatal_startup(title: &str, detail: &str, allow_native_dialogs: bool) {
    let logged = solen_app::write_startup_error_log(env!("CARGO_PKG_VERSION"), title, detail);
    let safe_detail = solen_app::redact::redact_text(detail);
    if let Some(path) = &logged {
        eprintln!("{title}: {safe_detail} (log: {})", path.display());
    } else {
        eprintln!("{title}: {safe_detail}");
    }
    #[cfg(target_os = "windows")]
    if allow_native_dialogs {
        show_windows_fatal_dialog(title, detail, logged.as_deref());
    }
    #[cfg(not(target_os = "windows"))]
    let _ = allow_native_dialogs;
}

/// 启动失败时的窗口：一句标题与原因。
struct Failure {
    title: SharedString,
    detail: SharedString,
}

impl Failure {
    fn new(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Failure {
        Failure {
            title: title.into(),
            detail: detail.into(),
        }
    }
}

impl Render for Failure {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        widgets::typeset(div())
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .text_color(theme::ink())
            .child(
                TitleBar::new()
                    .h(px(TITLE_HEIGHT))
                    .bg(theme::bg())
                    .border_color(theme::bg()),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::warn())
                            .child(self.title.clone()),
                    )
                    .child(
                        div()
                            .max_w(px(480.))
                            .px(px(PAD))
                            .text_center()
                            .text_color(theme::ink_3())
                            .child(self.detail.clone()),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_assets_load_default_and_plugin_icons() {
        use gpui_kit::assets::IconNamed as _;
        for icon in [
            gpui_kit::assets::IconName::Blocks,
            gpui_kit::assets::IconName::Check,
            gpui_kit::assets::IconName::ChevronRight,
            gpui_kit::assets::IconName::Download,
            gpui_kit::assets::IconName::Folder,
            gpui_kit::assets::IconName::Link,
            gpui_kit::assets::IconName::ListFilter,
            gpui_kit::assets::IconName::Search,
        ] {
            assert!(AppAssets.load(&icon.path()).unwrap().is_some());
        }
        assert!(
            AppAssets
                .load(&gpui_kit::component::IconName::Settings.path())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn the_port_may_come_before_or_after_the_link() {
        let read = |given: &[&str]| arguments(given.iter().map(OsString::from));
        let both = Arguments {
            link: Some("https://a.com/b".to_owned()),
            control_port: Some(0),
        };
        assert_eq!(
            read(&["--control-port", "0", "https://a.com/b"]).as_ref(),
            Ok(&both)
        );
        assert_eq!(read(&["https://a.com/b", "--control-port", "0"]), Ok(both));
        assert_eq!(read(&[]), Ok(Arguments::default()));
        assert!(read(&["--control-port"]).is_err());
        assert!(read(&["--control-port", "65536"]).is_err());
    }

    #[test]
    fn early_portable_crash_dir_only_uses_known_solen_data() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(early_portable_crash_dir(dir.path()), None);
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        // 空目录或陌生文件目录不提前认领，避免在校验前污染目录
        assert_eq!(early_portable_crash_dir(dir.path()), None);
        std::fs::write(data.join("other.txt"), b"x").unwrap();
        assert_eq!(early_portable_crash_dir(dir.path()), None);
        // 已有 .solen-data 标记或 tasks.sqlite 时立即指向 data/crashes
        std::fs::write(data.join(".solen-data"), b"").unwrap();
        assert_eq!(
            early_portable_crash_dir(dir.path()),
            Some(data.join("crashes"))
        );
    }

    #[test]
    fn windows_zip_preview_dir_detection_matches_only_unextracted_explorer_preview() {
        let temp = tempfile::tempdir().unwrap();
        let preview = temp.path().join("Temp1_solen_0.7.8_x64.zip");
        std::fs::create_dir_all(&preview).unwrap();
        assert!(is_windows_zip_preview_dir(&preview, temp.path()));

        let nested = preview.join("solen");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(is_windows_zip_preview_dir(&nested, temp.path()));

        // 已完整解压（含 data/ 或 .solen-managed-by）不应拦截
        let extracted_in_temp = temp.path().join("Temp2_solen_0.7.8_x64.zip");
        std::fs::create_dir_all(extracted_in_temp.join("data")).unwrap();
        assert!(!is_windows_zip_preview_dir(&extracted_in_temp, temp.path()));

        // 普通临时测试目录不应误报
        let normal_temp = temp.path().join("solen-audit-078");
        std::fs::create_dir_all(&normal_temp).unwrap();
        assert!(!is_windows_zip_preview_dir(&normal_temp, temp.path()));

        // 不在 temp 目录下的任意路径不应误报
        let outside = tempfile::tempdir().unwrap();
        let outside_named = outside.path().join("Temp1_solen_0.7.8_x64.zip");
        std::fs::create_dir_all(&outside_named).unwrap();
        assert!(!is_windows_zip_preview_dir(&outside_named, temp.path()));

        // Windows verbatim `\\?\` 前缀与盘符/目录大小写差异仍应准确识别
        assert!(is_windows_zip_preview_dir(
            Path::new(r"\\?\C:\Users\Alice\AppData\Local\Temp\Temp3_Solen_0.7.8_x64.ZIP"),
            Path::new(r"c:\users\alice\appdata\local\temp"),
        ));
    }

    #[test]
    fn fatal_dialog_message_adds_graphics_hint_and_redacts_secrets() {
        let log = PathBuf::from("/tmp/solen-crash-1.log");
        let msg = format_fatal_dialog_message(
            "failed to initialize DirectX: token=secret123",
            Some(&log),
        );
        assert!(!msg.contains("secret123"), "{msg}");
        assert!(msg.contains("GPUI_DISABLE_DIRECT_COMPOSITION=1"), "{msg}");
        assert!(msg.contains("/tmp/solen-crash-1.log"), "{msg}");

        let plain = format_fatal_dialog_message("some other failure", None);
        assert!(
            !plain.contains("GPUI_DISABLE_DIRECT_COMPOSITION"),
            "{plain}"
        );
    }
}
