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
mod tray;
mod ui;
mod updates;
mod wait;
mod web_route;
mod widgets;

use std::borrow::Cow;
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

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

// 在 `gpui_kit::assets::Assets` 默认组件图标之外额外嵌入的顶栏插件与列表筛选图标（只嵌用到的，不引入整套全量目录）。
gpui_kit::assets::icon_assets!(ExtraIcons, [Blocks, ListFilter]);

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
    // panic 是不变量被破坏：照常打印后中止进程，不让界面带着坏掉的状态继续，也不让任务服务里的任务悄悄消失；存储里
    // 还标着运行中的任务下次打开时按暂停处理。背景渲染器等 GPU 画完与释放的那一刻除外：wgpu 把设备丢失等外部故障当 panic
    // 报，渲染器收住后只停掉背景（见 solen_scene::panics_contained）
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !solen_scene::panics_contained() {
            let _logged = solen_app::write_crash_log(env!("CARGO_PKG_VERSION"), info);
        }
        report(info);
        if !solen_scene::panics_contained() {
            std::process::abort();
        }
    }));
    // 程序坞、注销、关机时先问：在 GPUI 设好应用代理之前给它加上询问的方法（回调见 main_window）
    #[cfg(target_os = "macos")]
    solen_macos::install();
    let app = application().with_assets(AppAssets);
    // 点程序坞里的图标：回到窗口（关着时重新打开）
    app.on_reopen(main_window::reopen);
    // 拖入程序坞图标或系统协议打开的 URL / 种子文件：统一转交主窗口建单
    app.on_open_urls(main_window::queue_external_urls);
    app.run(|cx| {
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
                    let check_updates = settings.check_updates;
                    Ok(Some((
                        service,
                        pages,
                        events,
                        folder,
                        data_dir,
                        settings,
                        handoffs,
                        check_updates,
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
                    check_updates,
                    link,
                    control_port,
                ))) => {
                    // 最后一个窗口关掉不自动退出：在后台继续时窗口关着、应用照跑；退出由 main_window 发出
                    cx.set_quit_mode(QuitMode::Explicit);
                    let update_dir = data_dir.update();
                    let control_file = data_dir.control();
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
                            check_updates,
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
                    Control::install(tasks.clone(), control_file, control_port, portable, cx);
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
                    main_window::show(link, cx)
                        .expect("任务状态刚装上")
                        .expect("开不了窗口");
                    disk_access::DiskAccessGuide::consume_relaunch_retry(cx);
                }
                Err(failure) => {
                    cx.set_quit_mode(QuitMode::LastWindowClosed);
                    let options = WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                            None,
                            size(px(560.), px(320.)),
                            cx,
                        ))),
                        window_min_size: None,
                        ..main_window::options(cx)
                    };
                    gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| failure))
                        .expect("开不了窗口");
                }
            }
        });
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
        assert!(
            AppAssets
                .load(&gpui_kit::assets::IconName::Blocks.path())
                .unwrap()
                .is_some()
        );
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
}
