//! 界面语言只影响显示。文本在绘制时选择，格式参数由三份 format! 在编译期分别检查。
use gpui_kit::{App, Context, Global, Window, component::input::InputState};
use solen_app::Language;
use std::sync::atomic::{AtomicU8, Ordering};

static CURRENT: AtomicU8 = AtomicU8::new(Language::Hans as u8);

pub fn current() -> Language {
    let value = CURRENT.load(Ordering::Relaxed);
    [Language::Hans, Language::Hant, Language::English]
        .into_iter()
        .find(|lang| *lang as u8 == value)
        .expect("界面语言只能写入 Language 的枚举值")
}

pub struct LocaleChanged;
impl Global for LocaleChanged {}

pub fn set_default(language: Language) {
    CURRENT.store(language as u8, Ordering::Relaxed);
}

pub fn set(language: Language, cx: &mut App) {
    set_default(language);
    gpui_kit::component::set_locale(match language {
        Language::Hans => "zh-CN",
        Language::Hant => "zh-TW",
        Language::English => "en",
    });
    cx.set_global(LocaleChanged);
}

/// 输入框跨多次绘制存活。切换语言只更新占位提示，保留内容、焦点和选区。
pub fn input(
    window: &mut Window,
    cx: &mut Context<InputState>,
    label: impl Fn() -> &'static str + 'static,
) -> InputState {
    let state = InputState::new(window, cx).placeholder(label());
    cx.observe_global_in::<LocaleChanged>(window, move |state, window, cx| {
        state.set_placeholder(label(), window, cx);
    })
    .detach();
    state
}

macro_rules! tr {
    ($hans:expr, $hant:expr, $en:expr $(,)?) => {
        match $crate::i18n::current() {
            solen_app::Language::Hans => $hans,
            solen_app::Language::Hant => $hant,
            solen_app::Language::English => $en,
        }
    };
}

macro_rules! tr_format {
    ($hans:literal, $hant:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        tr!(format!($hans $(, $arg)*), format!($hant $(, $arg)*), format!($en $(, $arg)*))
    };
}

pub fn plugin<'a>(original: &'a str, translations: &'a solen_app::plugin::Translations) -> &'a str {
    translations.get(current().tag()).unwrap_or(original)
}

/// 按类型分目录的 7 类名称。
pub fn category(category: solen_app::Category) -> &'static str {
    use solen_app::Category as C;
    match category {
        C::Video => tr!("视频", "影片", "Videos"),
        C::Audio => tr!("音频", "音訊", "Audio"),
        C::Archive => tr!("压缩包", "壓縮檔", "Archives"),
        C::Document => tr!("文档", "文件", "Documents"),
        C::Program => tr!("程序", "程式", "Programs"),
        C::Torrent => "BT",
        C::Other => tr!("其他", "其他", "Other"),
    }
}

pub fn isolation(iso: solen_app::plugin::Isolation) -> String {
    use solen_app::plugin::{
        Isolation, SandboxBackend as Backend, SandboxUnsupportedReason as Reason, UnisolatedReason,
    };
    let reason = match iso {
        Isolation::Isolated(backend) => {
            return match backend {
                Backend::MacosSeatbelt => tr!(
                    "隔离 · macOS Seatbelt",
                    "隔離 · macOS Seatbelt",
                    "Sandboxed · macOS Seatbelt"
                )
                .to_owned(),
                Backend::LinuxLandlock { abi } => tr_format!(
                    "隔离 · Linux Landlock ABI v{abi}",
                    "隔離 · Linux Landlock ABI v{abi}",
                    "Sandboxed · Linux Landlock ABI v{abi}"
                ),
                Backend::WindowsRestrictedToken => tr!(
                    "隔离 · 受限令牌 + Job Object",
                    "隔離 · 受限權杖 + Job Object",
                    "Sandboxed · Restricted Token + Job Object"
                )
                .to_owned(),
            };
        }
        Isolation::Unisolated(UnisolatedReason::BrowserCookiesPermission) => tr!(
            "需读取浏览器登录信息",
            "需讀取瀏覽器登入資訊",
            "browser sign-in access required"
        )
        .to_owned(),
        Isolation::Unisolated(UnisolatedReason::Platform(reason)) => match reason {
            Reason::OtherPlatform => tr!(
                "当前平台不支持插件隔离",
                "目前平台不支援外掛隔離",
                "unsupported on this platform"
            )
            .to_owned(),
            Reason::MissingSymbol(symbol) => tr_format!(
                "缺少系统接口 {symbol}",
                "缺少系統介面 {symbol}",
                "missing system interface {symbol}"
            ),
            Reason::MissingHelper(path) => tr_format!(
                "缺少沙盒组件 {path}",
                "缺少沙箱元件 {path}",
                "missing sandbox component {path}"
            ),
            Reason::KernelUnsupported => tr!(
                "内核不支持 Landlock",
                "核心不支援 Landlock",
                "kernel lacks Landlock support"
            )
            .to_owned(),
            Reason::KernelDisabled => {
                tr!("未启用 Landlock", "未啟用 Landlock", "Landlock disabled").to_owned()
            }
            Reason::WindowsTokenUnavailable => tr!(
                "当前环境不支持受限令牌",
                "目前環境不支援受限權杖",
                "restricted token unavailable"
            )
            .to_owned(),
            Reason::FilesystemLacksAcls => tr!(
                "数据磁盘不支持文件权限（需 NTFS）",
                "資料磁碟不支援檔案權限（需 NTFS）",
                "data drive lacks file permissions (NTFS required)"
            )
            .to_owned(),
        },
    };
    tr_format!(
        "未隔离 · {reason}",
        "未隔離 · {reason}",
        "No sandbox · {reason}"
    )
}

/// 业务错误的参数保留到界面边界。系统、引擎和插件提供的诊断原文附在提示后。
pub fn error(err: &solen_app::Error) -> String {
    use solen_app::{
        Error as E,
        intake::{InputError, MAX_LINES},
    };
    let (title, detail) = match err {
        E::Intake(problem) => {
            return match problem {
                InputError::Empty => tr!("没有链接", "沒有連結", "No links provided").to_owned(),
                InputError::TooMany(n) => tr_format!(
                    "一次最多 {MAX_LINES} 行，当前 {n} 行",
                    "一次最多 {MAX_LINES} 行，目前有 {n} 行",
                    "Received {n} lines. The limit is {MAX_LINES}."
                ),
                InputError::Unsupported => tr!(
                    "仅支持 HTTP、HTTPS、磁力链接与种子文件",
                    "僅支援 HTTP、HTTPS、磁力連結與種子檔案",
                    "Use an HTTP, HTTPS or magnet link, or a torrent file."
                )
                .to_owned(),
                InputError::Scheme(url) => tr_format!(
                    "专用链接中的地址须为 HTTP 或 HTTPS（{url}）",
                    "專用連結中的位址須為 HTTP 或 HTTPS（{url}）",
                    "The embedded URL must use HTTP or HTTPS ({url})."
                ),
                InputError::InvalidLink(link) => {
                    use solen_app::special_link::SpecialLinkError::*;
                    match link {
                        NotBase64(prefix) => tr_format!(
                            "{prefix} 链接不完整，请重新复制",
                            "{prefix} 連結不完整，請重新複製",
                            "Copy the complete {prefix} link."
                        ),
                        NotUtf8(prefix) => tr_format!(
                            "{prefix} 链接中的地址不是 UTF-8 编码，请使用原始链接",
                            "{prefix} 連結中的網址未使用 UTF-8 編碼，請使用原始連結",
                            "The {prefix} URL is not encoded in UTF-8. Use the original link."
                        ),
                        Unwrapped(prefix) => tr_format!(
                            "{prefix} 链接格式不正确",
                            "{prefix} 連結格式不正確",
                            "Invalid {prefix} link format."
                        ),
                    }
                }
                InputError::Curl(problem) => curl_error(problem),
            };
        }
        E::NotFound(id) => {
            return tr_format!(
                "找不到任务 {}",
                "找不到任務 {}",
                "Task {} was not found",
                id.0
            );
        }
        E::BatchNotFound(id) => {
            return tr_format!(
                "找不到批次 {}",
                "找不到批次 {}",
                "Batch {} was not found",
                id.0
            );
        }
        E::Batch(problem) => {
            use solen_app::BatchError as B;
            return match problem {
                B::AlreadyStarted(id) => tr_format!(
                    "批次 {} 已开始下载",
                    "批次 {} 已開始下載",
                    "Batch {} has already started",
                    id.0
                ),
                B::ItemNotFound { batch, item } => tr_format!(
                    "批次 {} 中没有条目 {}",
                    "批次 {} 中沒有項目 {}",
                    "Item {} was not found in batch {}",
                    if current() == Language::English {
                        item.0
                    } else {
                        batch.0
                    },
                    if current() == Language::English {
                        batch.0
                    } else {
                        item.0
                    }
                ),
                B::NothingChecked => tr!(
                    "请至少勾选一项可下载的内容",
                    "請至少勾選一項可下載的內容",
                    "Select at least one downloadable item"
                )
                .to_owned(),
                B::NoMatchingCurlTarget => tr!(
                    "本批没有与该 cURL 命令同源且需要补充请求头的失败项目",
                    "本批沒有與該 cURL 指令同源且需要補充請求標頭的失敗項目",
                    "No failed item in this batch matches the cURL origin"
                )
                .to_owned(),
                B::InvalidTorrentSource(detail) => tr_format!(
                    "种子文件或磁力链接无效：{detail}",
                    "種子檔案或磁力連結無效：{detail}",
                    "Invalid torrent or magnet link: {detail}"
                ),
            };
        }
        E::Running(id) => {
            return tr_format!(
                "任务 {} 正在运行",
                "任務 {} 正在執行",
                "Task {} is running",
                id.0
            );
        }
        E::Discarding(id) => {
            return tr_format!(
                "正在放弃任务 {}",
                "正在放棄任務 {}",
                "Discarding task {}",
                id.0
            );
        }
        E::NotFinished(id) => {
            return tr_format!(
                "任务 {} 尚未完成，须同时删除任务目录",
                "任務 {} 尚未完成，須同時刪除任務目錄",
                "Task {} is incomplete. Discard it along with its folder.",
                id.0
            );
        }
        E::AlreadyDone(id) => {
            return tr_format!(
                "任务 {} 已完成",
                "任務 {} 已完成",
                "Task {} has finished",
                id.0
            );
        }
        E::NotHls(id) => {
            return tr_format!(
                "任务 {} 不是 HLS 任务",
                "任務 {} 不是 HLS 任務",
                "Task {} does not use HLS",
                id.0
            );
        }
        E::NoWorkDir(id) => {
            return tr_format!(
                "任务 {} 没有任务目录，只能从列表移除",
                "任務 {} 沒有任務目錄，只能從清單移除",
                "Task {} has no folder. Remove it from the list.",
                id.0
            );
        }
        E::Seeding(id) => {
            return tr_format!(
                "任务 {} 正在做种",
                "任務 {} 正在做種",
                "Task {} is seeding",
                id.0
            );
        }
        E::TorrentTaken(id) => {
            return tr_format!(
                "此种子已在任务 {} 中",
                "此種子已在任務 {} 中",
                "Task {} already uses this torrent",
                id.0
            );
        }
        E::DiscardUnfinished(id) => {
            return tr_format!(
                "请再次放弃任务 {} 以完成清理",
                "請再次放棄任務 {} 以完成清理",
                "Discard task {} again to finish cleanup.",
                id.0
            );
        }
        E::HandoffExpired => {
            return tr!(
                "交接超时，下载由浏览器继续",
                "交接逾時，下載由瀏覽器繼續",
                "Handoff timed out. The download stays in your browser."
            )
            .to_owned();
        }
        E::Closed => {
            return tr!(
                "正在退出，无法开始任务",
                "正在結束，無法開始任務",
                "Cannot start tasks while quitting"
            )
            .to_owned();
        }
        E::NotLoggedIn => {
            return tr!(
                "请先登录云离线插件账号",
                "請先登入雲離線外掛帳號",
                "Sign in to a cloud offload plugin first."
            )
            .to_owned();
        }
        E::PluginUnavailable => {
            return tr!(
                "此平台不支持插件",
                "此平台不支援外掛",
                "Plugins are unavailable on this platform."
            )
            .to_owned();
        }
        E::PluginNotFound(id) => {
            return tr_format!(
                "找不到插件 {id}",
                "找不到外掛 {id}",
                "Plugin {id} was not found"
            );
        }
        E::PluginBusy(id) => {
            return tr_format!(
                "插件 {id} 正在安装或更新",
                "外掛 {id} 正在安裝或更新",
                "Plugin {id} is being installed or updated"
            );
        }
        E::Permissions { id, missing } => {
            let names = missing
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return tr_format!(
                "插件 {id} 尚未获准使用 {names}",
                "外掛 {id} 尚未獲准使用 {names}",
                "Plugin {id} needs permission for {names}"
            );
        }
        E::PathTaken(path) => (
            tr!("路径已被占用", "路徑已被占用", "Path already in use"),
            path.display().to_string(),
        ),
        E::InUse(path) => (
            tr!(
                "任务库已由另一实例打开",
                "任務庫已由另一個執行個體開啟",
                "Another instance has opened the task database"
            ),
            path.display().to_string(),
        ),
        E::TimedOut { action, after } => {
            use solen_app::TimeoutAction::*;
            let action = match action {
                Network => tr!("检测网络", "檢測網路", "Network test").to_owned(),
                Inspect(id) => tr_format!(
                    "读取任务 {} 的目录",
                    "讀取任務 {} 的目錄",
                    "Read folder for task {}",
                    id.0
                ),
                Discard(id) => tr_format!("放弃任务 {}", "放棄任務 {}", "Discard task {}", id.0),
                CheckFolder(path) => tr_format!(
                    "检查保存目录 {}",
                    "檢查儲存目錄 {}",
                    "Check download folder {}",
                    path.display()
                ),
            };
            return tr_format!(
                "{action} 超过 {} 秒没有结果",
                "{action} 超過 {} 秒沒有結果",
                "Timed out after {} s · {action}",
                after.as_secs()
            );
        }
        E::Io {
            action,
            path,
            cause,
        } => (
            tr!("文件操作失败", "檔案操作失敗", "File operation failed"),
            {
                use solen_app::IoAction::*;
                let action = match action {
                    Create => tr!("创建", "建立", "Create"),
                    Lock => tr!("加锁", "鎖定", "Lock"),
                    SetPermissions => tr!("设置权限", "設定權限", "Set permissions"),
                    Check => tr!("检查", "檢查", "Check"),
                    Start => tr!("启动", "啟動", "Start"),
                    Open => tr!("打开", "開啟", "Open"),
                    Normalize => tr!("规整", "正規化", "Normalize"),
                    Read => tr!("读取", "讀取", "Read"),
                    Delete => tr!("删除", "刪除", "Delete"),
                };
                format!("{action} {} · {cause}", path.display())
            },
        ),
        E::WorkDirLeft { leftovers, .. } => (
            tr!(
                "任务目录未完全删除，任务仍在列表中",
                "任務目錄未完全刪除，任務仍在清單中",
                "Some files remain. The task is still listed."
            ),
            leftovers
                .iter()
                .map(|item| solen_app::format_leftover(item, current()))
                .collect::<Vec<_>>()
                .join(" · "),
        ),
        E::RecordNotDeleted {
            leftovers, cause, ..
        } => {
            let mut details = vec![error(cause)];
            details.extend(
                leftovers
                    .iter()
                    .map(|item| solen_app::format_leftover(item, current())),
            );
            (
                tr!(
                    "目录已删除，记录未删除，请再次放弃",
                    "目錄已刪除，記錄未刪除，請再次放棄",
                    "Folder deleted. Discard again to remove the record."
                ),
                details.join(" · "),
            )
        }
        E::ContentLeft { cause, .. } => (
            tr!(
                "文件未完全删除，任务仍在列表中",
                "檔案未完全刪除，任務仍在清單中",
                "Some files remain. The task is still listed."
            ),
            error(cause),
        ),
        E::RelativeFolder(path) => (
            tr!(
                "保存目录应为绝对路径",
                "儲存目錄應為絕對路徑",
                "Use an absolute path for the download folder"
            ),
            path.display().to_string(),
        ),
        E::WebPages(value) => {
            let range = solen_app::Settings::WEB_PAGES;
            return tr_format!(
                "内置网页数量应在 {} 到 {} 之间，当前为 {value}",
                "內建網頁數量應在 {} 到 {} 之間，目前為 {value}",
                "Enter a page count between {} and {}. Received {value}.",
                range.start(),
                range.end()
            );
        }
        E::MaxConcurrent(value) => {
            let range = solen_app::Settings::MAX_CONCURRENT;
            return tr_format!(
                "同时下载数应在 {} 到 {} 之间，当前为 {value}",
                "同時下載數應在 {} 到 {} 之間，目前為 {value}",
                "Enter a concurrent limit between {} and {}. Received {value}.",
                range.start(),
                range.end()
            );
        }
        E::TorrentPort(value) => {
            let range = solen_app::Settings::TORRENT_PORT;
            return tr_format!(
                "BT 监听端口应在 {} 到 {} 之间，当前为 {value}",
                "BT 監聽連接埠應在 {} 到 {} 之間，目前為 {value}",
                "Enter a BT listening port between {} and {}. Received {value}.",
                range.start(),
                range.end()
            );
        }
        E::TorrentPortInUse(port) => {
            return tr_format!(
                "端口 {port} 已被其他程序占用，请更换端口",
                "連接埠 {port} 已被其他程式占用，請更換連接埠",
                "Port {port} is already in use by another program. Choose another port."
            );
        }
        E::DhtBootstrap(problem) => return dht_bootstrap_error(problem),
        E::TrackLanguage(problem) => return track_language_error(problem),
        E::Repository(problem) => {
            use solen_app::RepositoryError::*;
            return match problem {
                Empty => tr!(
                    "请填写 GitHub 仓库地址（<所有者>/<仓库>）",
                    "請輸入 GitHub 儲存庫位址（<擁有者>/<儲存庫>）",
                    "Enter a GitHub repository in owner/repository format."
                ),
                Host => tr!(
                    "仅支持 GitHub 仓库地址（github.com/<所有者>/<仓库>）",
                    "僅支援 GitHub 儲存庫位址（github.com/<擁有者>/<儲存庫>）",
                    "Only GitHub repositories are supported."
                ),
                Query => tr!(
                    "GitHub 仓库地址不能包含查询参数或片段",
                    "GitHub 儲存庫位址不得包含查詢參數或片段",
                    "Remove the query string and fragment from the GitHub URL."
                ),
                Format => tr!(
                    "GitHub 仓库地址应为 https://github.com/<所有者>/<仓库>",
                    "GitHub 儲存庫位址應為 https://github.com/<擁有者>/<儲存庫>",
                    "Use owner/repository or https://github.com/owner/repository."
                ),
                Builtin => tr!(
                    "默认官方插件仓库不可移除",
                    "無法移除預設的官方外掛儲存庫",
                    "The default plugin repository cannot be removed."
                ),
                Parse(cause) => {
                    return tr_format!(
                        "仓库地址无法解析：{cause}",
                        "無法解析儲存庫位址：{cause}",
                        "Could not parse the repository URL. {cause}"
                    );
                }
                Duplicate(name) => {
                    return tr_format!(
                        "插件仓库 {name} 已添加",
                        "已新增外掛儲存庫 {name}",
                        "Plugin repository {name} has already been added."
                    );
                }
                Missing(name) => {
                    return tr_format!(
                        "尚未添加插件仓库 {name}",
                        "尚未新增外掛儲存庫 {name}",
                        "Plugin repository {name} has not been added."
                    );
                }
                Limit(max) => {
                    return tr_format!(
                        "最多可添加 {max} 个第三方插件仓库",
                        "最多可新增 {max} 個第三方外掛儲存庫",
                        "You can add up to {max} third-party plugin repositories."
                    );
                }
            }
            .to_owned();
        }
        E::InvalidInput(reason) => (
            tr!("参数无效", "參數無效", "Invalid input"),
            localize_invalid_input(reason),
        ),
        E::Store(cause) => (
            tr!(
                "任务库访问失败",
                "無法存取任務庫",
                "Cannot access the task database"
            ),
            cause.to_string(),
        ),
        E::Corrupt(reason) => (
            tr!("任务库数据无效", "任務庫資料無效", "Invalid task data"),
            backend_text(reason),
        ),
        E::NewerSchema {
            found,
            supported,
            path,
            restore_backup,
        } => {
            if let Some(backup) = restore_backup {
                let backup_name = backup
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map_or_else(|| backup.display().to_string(), str::to_owned);
                let target_name = path
                    .as_deref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("tasks.sqlite");
                return tr_format!(
                    "任务库由新版 Solen 创建（结构 v{found}，当前仅支持至 v{supported}），请升级 Solen；若确需回退，请退出程序后将备份 {backup_name} 恢复为 {target_name}",
                    "任務庫由新版 Solen 建立（結構 v{found}，目前僅支援至 v{supported}），請升級 Solen；若確需回退，請結束程式後將備份 {backup_name} 還原為 {target_name}",
                    "This task database was created by a newer Solen (schema v{found}, supported up to v{supported}). Upgrade Solen, or quit and restore {backup_name} over {target_name} to roll back."
                );
            }
            return tr_format!(
                "任务库由新版 Solen 创建（结构 v{found}，当前仅支持至 v{supported}），请升级 Solen",
                "任務庫由新版 Solen 建立（結構 v{found}，目前僅支援至 v{supported}），請升級 Solen",
                "This task database was created by a newer Solen (schema v{found}, supported up to v{supported}). Upgrade Solen."
            );
        }
        E::Torrent(reason) => ("BT", backend_text(reason)),
        E::UpdateCheck(cause) => {
            let failure = crate::format::failure(solen_app::FailureKind::of(cause));
            return tr_format!(
                "无法检查更新 · {}（{}）",
                "無法檢查更新 · {}（{}）",
                "Could not check for updates · {} ({})",
                failure.reason,
                failure.short
            );
        }
        E::Update(reason) => (
            tr!("更新失败", "更新失敗", "Update failed"),
            backend_text(reason),
        ),
        E::UpdateStranded(reason) => (
            tr!("更新未完成", "更新未完成", "Update incomplete"),
            backend_text(reason),
        ),
        E::PluginIndex(reason) => (
            tr!(
                "无法读取插件仓库索引",
                "無法讀取外掛儲存庫索引",
                "Cannot read plugin index"
            ),
            backend_text(reason),
        ),
        E::Install(solen_app::plugin::InstallError::Incompatible(reason)) => (
            tr!(
                "插件与当前 Solen 不兼容",
                "外掛與目前 Solen 不相容",
                "Plugin is incompatible with this version of Solen"
            ),
            incompat_reason(reason),
        ),
        E::Install(cause) => (
            tr!("插件安装失败", "外掛安裝失敗", "Plugin installation failed"),
            install_error_text(cause),
        ),
        E::SitePlugin(cause) => (
            tr!(
                "网站的插件选择无效",
                "網站的外掛選擇無效",
                "Invalid site plugin selection"
            ),
            cause.to_string(),
        ),
        E::PikPak(cause) => ("PikPak", pikpak_error_text(cause)),
        E::Core(cause) => (
            crate::format::failure(solen_app::FailureKind::of(cause)).reason,
            solen_app::Failure::of(cause).text(current()),
        ),
    };
    format!("{title} · {detail}")
}

fn localize_invalid_input(reason: &str) -> String {
    backend_text(reason)
}

/// 将服务层与插件层返回的简体中文诊断文本按当前界面语言映射为繁中或英文。
pub fn backend_text(reason: &str) -> String {
    backend_text_for(reason, current())
}

/// 按指定语言 `lang` 翻译服务层、控制协议与插件层产生的简体中文错误原因（纯函数，无全局状态依赖）。
pub fn backend_text_for(reason: &str, lang: Language) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() || lang == Language::Hans {
        return trimmed.to_owned();
    }
    if let Some(exact) = localize_exact_backend(trimmed, lang) {
        return exact.to_owned();
    }
    if let Some(prefixed) = localize_prefixed_backend(trimmed, lang) {
        return prefixed;
    }
    if let Some(structured) = localize_structured_backend(trimmed, lang) {
        return structured;
    }
    trimmed.to_owned()
}

fn pick_lang<'a>(lang: Language, hant: &'a str, en: &'a str) -> &'a str {
    match lang {
        Language::Hans => hant,
        Language::Hant => hant,
        Language::English => en,
    }
}

fn localize_exact_backend(trimmed: &str, lang: Language) -> Option<&'static str> {
    let (hant, en) = match trimmed {
        // 保存目录与通用入队/控制校验
        "未配置默认保存目录" => (
            "未設定預設儲存目錄",
            "Default download folder is not configured",
        ),
        "未配置默认保存目录，无法通过 MCP 创建下载" => (
            "未設定預設儲存目錄，無法透過 MCP 建立下載",
            "Default download folder is not configured; cannot create download via MCP",
        ),
        "该直播预约已超过计划结束时间，请重新创建预约" => (
            "該直播預約已超過計畫結束時間，請重新建立預約",
            "This live reservation has passed its scheduled end time; create a new reservation",
        ),
        "请指定直播预约保存目录或先配置默认下载目录" => (
            "請指定直播預約儲存目錄或先設定預設下載目錄",
            "Choose a save folder for the live reservation or set a default download folder first",
        ),
        "下载链接缺少主机名" => {
            ("下載連結缺少主機名稱", "Download URL is missing a hostname")
        }
        "仅支持 http 或 https 网址" => (
            "僅支援 http 或 https 網址",
            "Only http or https URLs are supported",
        ),
        "仅支持为 HTTP(S) 网站获取登录信息" | "仅支持为 HTTP(S) 网址获取站点登录信息" => {
            (
                "僅支援為 HTTP(S) 網站取得登入資訊",
                "Sign-in import is only supported for HTTP(S) sites",
            )
        }
        "该插件声明的网站域名无效，无法同步浏览器登录态" => (
            "該外掛宣告的網站網域名稱無效，無法同步瀏覽器登入狀態",
            "Plugin declared an invalid site domain; cannot sync browser sign-in",
        ),
        "已取消本次浏览器登录态导入" => (
            "已取消本次瀏覽器登入狀態匯入",
            "Browser sign-in import cancelled",
        ),
        "已取消统计" => ("已取消統計", "Preparation cancelled"),
        "已取消" | "请求已取消" => ("已取消", "Cancelled"),
        "任务状态已变更，请重试" => {
            ("任務狀態已變更，請重試", "Task state changed; try again")
        }
        "只有在下或做种的 BT 任务能诊断" => (
            "僅下載中或做種中的 BT 任務支援診斷",
            "Diagnostics are only available for active or seeding BT tasks",
        ),
        "仅 BT 任务支持查看文件列表" => (
            "僅 BT 任務支援檢視檔案清單",
            "File listing is only supported for BT tasks",
        ),
        "至少选择一个要下载的文件" => (
            "請至少選擇一個要下載的檔案",
            "Select at least one file to download",
        ),
        "仅 BT 任务支持修改所选文件" => (
            "僅 BT 任務支援修改所選檔案",
            "Modifying selected files is only supported for BT tasks",
        ),
        "当前状态不支持修改所选文件" => (
            "目前狀態不支援修改所選檔案",
            "Selected files cannot be modified in the current task state",
        ),
        "文件总大小未知，暂不支持边下边播" => (
            "檔案總大小未知，暫不支援邊下邊播",
            "File size is unknown; streaming while downloading is unavailable",
        ),
        "空文件无法边下边播" => ("空檔案無法邊下邊播", "Cannot stream an empty file"),
        "图片响应内容为空" => ("圖片回應內容為空", "Image response is empty"),

        // 探活、影视接口（vod-api）、Torznab 与多源实例
        "探活超时" => ("探活逾時", "Health check timed out"),
        "探活超时，将在下个周期重试" => (
            "探活逾時，將在下個週期重試",
            "Health check timed out; retrying next cycle",
        ),
        "未找到可解析的分集线路" => (
            "找不到可解析的分集線路",
            "No resolvable episode stream found",
        ),
        "全部可用线路均解析失败" => (
            "全部可用線路均解析失敗",
            "All available streams failed to resolve",
        ),
        "未能创建分集下载任务" => (
            "未能建立分集下載任務",
            "Could not create episode download task",
        ),
        "磁力 infohash 格式无效" => {
            ("磁力 infohash 格式無效", "Invalid magnet infohash format")
        }
        "影视接口地址须以 http:// 或 https:// 开头" => (
            "影視介面位址須以 http:// 或 https:// 開頭",
            "Video API URL must start with http:// or https://",
        ),
        "影视接口地址为空或包含非法字符" => (
            "影視介面位址為空或包含非法字元",
            "Video API URL is empty or contains invalid characters",
        ),
        "影视接口地址 URL 格式无效" => {
            ("影視介面位址 URL 格式無效", "Invalid Video API URL format")
        }
        "影视接口地址端口无效" | "影视接口端口无效" => {
            ("影視介面連接埠無效", "Invalid Video API port")
        }
        "影视接口地址禁止内嵌用户名或密码" | "请勿在接口地址中拼接用户名或密码" => {
            (
                "請勿在介面位址中內嵌使用者名稱或密碼",
                "Do not embed username or password in the API URL",
            )
        }
        "影视接口地址包含非法主机名字符" => (
            "影視介面位址包含非法主機名稱字元",
            "Video API URL contains invalid hostname characters",
        ),
        "影视接口校验失败" => ("影視介面驗證失敗", "Video API validation failed"),
        "影视接口路径不存在（HTTP 404），请确认地址" => (
            "影視介面路徑不存在（HTTP 404），請確認位址",
            "Video API path not found (HTTP 404); verify the URL",
        ),
        "影视接口请求过于频繁（HTTP 429），请稍后重试" => (
            "影視介面請求過於頻繁（HTTP 429），請稍後重試",
            "Video API rate limited (HTTP 429); try again later",
        ),
        "连接影视接口超时" => ("連線影視介面逾時", "Timed out connecting to Video API"),
        "影视接口网络连接被对端断开（站点可能已停服或拒绝连接）" => (
            "影視介面網路連線被遠端中斷（站點可能已停用或拒絕連線）",
            "Video API connection reset by peer (endpoint may be offline or refusing connections)",
        ),
        "影视接口重定向地址格式无效" => (
            "影視介面重新導向位址格式無效",
            "Invalid Video API redirect URL",
        ),
        "影视接口 HTTP 重定向次数超出上限" => (
            "影視介面 HTTP 重新導向次數超出上限",
            "Video API exceeded maximum HTTP redirects",
        ),
        "缺少影视实例接口地址" => {
            ("缺少影視執行個體介面位址", "Missing Video API instance URL")
        }
        "作品编号无效" => ("作品編號無效", "Invalid work ID"),
        "分集标识无效" | "无效的分集标识格式" | "无法识别的分集标识格式" => {
            ("分集識別碼格式無效", "Invalid episode identifier")
        }
        "分集标识解码失败" => ("分集識別碼解碼失敗", "Failed to decode episode identifier"),
        "无效的分集引用标识" | "分集引用索引非法" => {
            ("分集參照識別碼無效", "Invalid episode reference")
        }
        "指定分集已不存在或线路列表已变化" => (
            "指定分集已不存在或線路清單已變更",
            "Episode no longer exists or stream list has changed",
        ),
        "该作品属于成人分类内容，当前已按设置隐藏" => (
            "該作品屬於成人分類內容，目前已依設定隱藏",
            "This work is categorized as adult content and is hidden by current settings",
        ),
        "Torznab 接口地址为空或包含非法字符" => (
            "Torznab 介面位址為空或包含非法字元",
            "Torznab API URL is empty or contains invalid characters",
        ),
        "Torznab 接口地址 URL 格式无效" => (
            "Torznab 介面位址 URL 格式無效",
            "Invalid Torznab API URL format",
        ),
        "Torznab 接口地址须以 http:// 或 https:// 开头" => (
            "Torznab 介面位址須以 http:// 或 https:// 開頭",
            "Torznab API URL must start with http:// or https://",
        ),
        "Torznab 接口地址禁止内嵌用户名或密码" => (
            "Torznab 介面位址禁止內嵌使用者名稱或密碼",
            "Do not embed username or password in the Torznab API URL",
        ),
        "Torznab 接口地址包含非法主机名字符" => (
            "Torznab 介面位址包含非法主機名稱字元",
            "Torznab API URL contains invalid hostname characters",
        ),
        "Torznab 接口地址端口无效" | "Torznab 接口端口无效" => {
            ("Torznab 介面連接埠無效", "Invalid Torznab API port")
        }
        "缺少 Torznab 实例接口地址" => (
            "缺少 Torznab 執行個體介面位址",
            "Missing Torznab instance URL",
        ),
        "Torznab 接口路径不存在（HTTP 404），请确认地址" => (
            "Torznab 介面路徑不存在（HTTP 404），請確認位址",
            "Torznab endpoint not found (HTTP 404); verify the URL",
        ),
        "Torznab 实例请求过于频繁（HTTP 429），请稍后重试" => (
            "Torznab 執行個體請求過於頻繁（HTTP 429），請稍後重試",
            "Torznab instance rate limited (HTTP 429); try again later",
        ),
        "Torznab 实例校验失败" => (
            "Torznab 執行個體驗證失敗",
            "Torznab instance validation failed",
        ),
        "Torznab 重定向地址格式无效" => (
            "Torznab 重新導向位址格式無效",
            "Invalid Torznab redirect URL",
        ),
        "实例名称不能为空且不可包含控制字符" => (
            "執行個體名稱不能為空且不可包含控制字元",
            "Instance name cannot be empty or contain control characters",
        ),
        "实例配置字段不能为空" => (
            "執行個體設定欄位不能為空",
            "Instance configuration fields cannot be empty",
        ),
        "粘贴内容不能为空" => ("貼上內容不能為空", "Pasted content cannot be empty"),
        "JSON 数组不能为空" => ("JSON 陣列不能為空", "JSON array cannot be empty"),
        "未解析出任何有效的导入条目" => (
            "未解析出任何有效的匯入項目",
            "No valid entries found to import",
        ),
        "批量导入预览缺少契约类型" => (
            "批次匯入預覽缺少契約類型",
            "Batch import preview is missing contract type",
        ),
        "对应实例已被删除，已自动跳过" => (
            "對應執行個體已被刪除，已自動略過",
            "Instance was deleted and skipped",
        ),
        "实例与所属插件或契约不匹配" => (
            "執行個體與所屬外掛或契約不相符",
            "Instance does not match plugin or contract",
        ),
        "该实例已停用" => ("該執行個體已停用", "Instance is disabled"),
        "成人实例默认不参与自动请求" => (
            "成人執行個體預設不參與自動請求",
            "Adult instances are excluded by default",
        ),
        "该节点处于熔断冷却期，已自动跳过" => (
            "該節點處於熔斷冷卻期，已自動略過",
            "Instance is in circuit-breaker cooldown and skipped",
        ),
        "多源插件调用缺少有效实例标识" => (
            "多源外掛呼叫缺少有效執行個體識別碼",
            "Multi-source plugin call is missing a valid instance ID",
        ),
        "当前任务未等待此插件登录" => (
            "目前任務未等待此外掛登入",
            "This task is not waiting for sign-in on this plugin",
        ),
        "请先登录支持 eD2k 的云离线插件后再继续" => (
            "請先登入支援 eD2k 的雲離線外掛後再繼續",
            "Sign in to a cloud offload plugin supporting eD2k before continuing",
        ),

        // 代理、SOCKS5 与安全拦截
        "代理地址缺少有效主机或端口" => (
            "代理位址缺少有效主機或連接埠",
            "Proxy URL is missing a valid host or port",
        ),
        "代理地址缺少主机名" => {
            ("代理位址缺少主機名稱", "Proxy URL is missing a hostname")
        }
        "代理地址或端口格式无效" => (
            "代理位址或連接埠格式無效",
            "Invalid proxy host or port format",
        ),
        "代理连接提前关闭" => ("代理連線提前關閉", "Proxy connection closed unexpectedly"),
        "SOCKS5 代理拒绝认证方式" => (
            "SOCKS5 代理拒絕驗證方式",
            "SOCKS5 proxy rejected authentication method",
        ),
        "SOCKS5 凭据超长" => (
            "SOCKS5 憑證過長",
            "SOCKS5 credentials exceed maximum length",
        ),
        "SOCKS5 代理认证失败" => {
            ("SOCKS5 代理驗證失敗", "SOCKS5 proxy authentication failed")
        }
        "HTTP 代理要求认证（407）" => (
            "HTTP 代理要求驗證（407）",
            "HTTP proxy authentication required (407)",
        ),
        "BT 代理应为 SOCKS5（socks5:// 开头），HTTP 代理不支持 DHT 与 UDP" => (
            "BT 代理應為 SOCKS5（socks5:// 開頭），HTTP 代理不支援 DHT 與 UDP",
            "BT proxy must use SOCKS5 (socks5://); HTTP proxies do not support DHT or UDP",
        ),
        "BT 代理不支持 IPv6 地址，请使用 IPv4 地址或主机名" => (
            "BT 代理不支援 IPv6 位址，請使用 IPv4 位址或主機名稱",
            "BT proxy does not support IPv6 addresses; use an IPv4 address or hostname",
        ),
        "BT 代理需要主机与端口，如 socks5://127.0.0.1:1080" => (
            "BT 代理需要主機與連接埠，如 socks5://127.0.0.1:1080",
            "BT proxy requires host and port, e.g. socks5://127.0.0.1:1080",
        ),
        "BT 的代理地址只写主机与端口（可带用户名与密码）" => (
            "BT 代理位址僅可包含主機與連接埠（可附帶使用者名稱與密碼）",
            "BT proxy URL must only contain host and port (with optional credentials)",
        ),
        "BT 代理的用户名不是 UTF-8" => (
            "BT 代理的使用者名稱不是 UTF-8 編碼",
            "BT proxy username is not valid UTF-8",
        ),
        "BT 代理的密码不是 UTF-8" => (
            "BT 代理的密碼不是 UTF-8 編碼",
            "BT proxy password is not valid UTF-8",
        ),
        "BT 代理填写密码时需要填写用户名" => (
            "BT 代理填寫密碼時必須同時填寫使用者名稱",
            "BT proxy username is required when a password is set",
        ),
        "该插件共享连接，请将任务代理改为跟随全局后重试" => (
            "該外掛共用連線，請將任務代理改為跟隨全域設定後重試",
            "This plugin shares a multiplexed connection; set task proxy to follow global settings and retry",
        ),
        "拒绝访问云元数据或链路本地保留地址"
        | "拒绝指向云元数据或链路本地保留地址的播放链接"
        | "拒绝指向云元数据或链路保留地址的播放链接" => (
            "拒絕存取雲端中繼資料或鏈路本機保留位址",
            "Blocked access to cloud metadata or link-local reserved address",
        ),
        "拒绝公网影视域名解析至内网或本机回环地址"
        | "拒绝公网 Torznab 域名解析至内网或本机回环地址"
        | "拒绝指向非公网内网或回环地址的播放链接"
        | "拒绝指向本机或内网主机名的播放链接" => (
            "拒絕將公網網域或播放位址導向內網或本機回環位址",
            "Blocked private network or loopback target address",
        ),
        "拒绝跨源重定向以保护访问凭据安全" | "拒绝跨源重定向以保护 Torznab API Key 安全" => {
            (
                "拒絕跨來源重新導向以保護存取憑證安全",
                "Blocked cross-origin redirect to protect credentials",
            )
        }

        // 插件安装、包校验、自检与索引
        "插件正在更换版本，请稍后再试" => (
            "外掛正在更換版本，請稍後再試",
            "Plugin is switching versions; try again shortly",
        ),
        "应用不发布这个平台的依赖库" => (
            "應用程式未提供此平台的相依套件",
            "Bundled dependencies are not published for this platform",
        ),
        "应用没有为这个平台带插件的运行时" => (
            "應用程式未內建此平台的外掛執行環境",
            "Plugin runtime is not bundled for this platform",
        ),
        "进程在 hello 阶段意外退出" => (
            "處理序在 hello 自我檢查階段意外結束",
            "Plugin process exited unexpectedly during hello self-check",
        ),
        "hello 响应须包含 ok 或 error" | "hello 响应须恰好包含 ok 或 error 之一" => {
            (
                "hello 自我檢查回應須包含 ok 或 error",
                "hello self-check response must contain either ok or error",
            )
        }
        "源码包里应只有一个顶层目录" => (
            "原始碼壓縮包內應只有一個頂層目錄",
            "Source archive must contain a single top-level directory",
        ),
        "包里的 ops 声明与索引不符" => (
            "套件內的 ops 宣告與索引不符",
            "Package ops declaration does not match repository index",
        ),
        "包里的 runtimes 声明与索引不符" => (
            "套件內的 runtimes 宣告與索引不符",
            "Package runtimes declaration does not match repository index",
        ),
        "包里的权限声明与索引不符" => (
            "套件內的權限宣告與索引不符",
            "Package permissions declaration does not match repository index",
        ),
        "包里的认领规则与索引不符" => (
            "套件內的認領規則與索引不符",
            "Package claim rules do not match repository index",
        ),
        "索引拉取已中断" => ("索引擷取已中斷", "Plugin index fetch was interrupted"),
        "说明文档不是有效的 UTF-8 文本" => (
            "說明文件不是有效的 UTF-8 文字",
            "README is not valid UTF-8 text",
        ),
        "说明文档超过大小上限" => (
            "說明文件超過大小上限",
            "README exceeds the maximum size limit",
        ),
        _ => return None,
    };
    Some(pick_lang(lang, hant, en))
}

fn localize_prefixed_backend(trimmed: &str, lang: Language) -> Option<String> {
    const RECURSIVE_PREFIXES: &[(&str, &str, &str)] = &[
        (
            "全部可用线路均解析失败：",
            "全部可用線路均解析失敗：",
            "All available streams failed to resolve: ",
        ),
        (
            "影视接口网络请求失败：",
            "影視介面網路請求失敗：",
            "Video API network request failed: ",
        ),
        (
            "读取影视接口响应超时：",
            "讀取影視介面回應逾時：",
            "Timed out reading Video API response: ",
        ),
        (
            "影视接口地址格式无效：",
            "影視介面位址格式無效：",
            "Invalid Video API URL: ",
        ),
        (
            "不支持的影视接口地址：",
            "不支援的影視介面位址：",
            "Unsupported Video API URL: ",
        ),
        (
            "Torznab 地址格式无效：",
            "Torznab 位址格式無效：",
            "Invalid Torznab URL: ",
        ),
        (
            "不支持的 Torznab 地址：",
            "不支援的 Torznab 位址：",
            "Unsupported Torznab URL: ",
        ),
        (
            "构造磁力链接失败：",
            "建構磁力連結失敗：",
            "Failed to build magnet link: ",
        ),
        (
            "代理配置无效：",
            "代理設定無效：",
            "Invalid proxy configuration: ",
        ),
        (
            "读取系统代理失败：",
            "讀取系統代理失敗：",
            "Failed to read system proxy: ",
        ),
        (
            "系统代理设置用不了：",
            "系統代理設定無法使用：",
            "System proxy settings are unusable: ",
        ),
        (
            "读不出操作系统的代理设置：",
            "無法讀取作業系統的代理設定：",
            "Could not read OS proxy settings: ",
        ),
        (
            "不支持的代理协议：",
            "不支援的代理協定：",
            "Unsupported proxy scheme: ",
        ),
        (
            "代理只支持 http、https、socks4、socks4a、socks5、socks5h：",
            "代理僅支援 http、https、socks4、socks4a、socks5、socks5h：",
            "Proxy only supports http, https, socks4, socks4a, socks5, or socks5h: ",
        ),
        (
            "代理地址的主机名不合法（国际化域名须先转成 punycode）：",
            "代理位址的主機名稱無效（國際化網域名稱須先轉為 punycode）：",
            "Invalid proxy hostname (IDN domains must use punycode): ",
        ),
        (
            "插件进程异常：",
            "外掛處理序異常：",
            "Plugin process error: ",
        ),
        (
            "共享插件进程因其他请求异常重置：",
            "共用外掛處理序因其他請求異常重設：",
            "Shared plugin process reset due to another request: ",
        ),
        ("插件无法运行：", "外掛無法執行：", "Plugin cannot run: "),
        (
            "无法启动插件进程：",
            "無法啟動外掛處理序：",
            "Could not start plugin process: ",
        ),
        (
            "配置插件沙盒失败：",
            "設定外掛沙箱失敗：",
            "Failed to configure plugin sandbox: ",
        ),
        (
            "解析 Python 沙盒路径失败：",
            "解析 Python 沙箱路徑失敗：",
            "Failed to resolve Python sandbox path: ",
        ),
        (
            "写入 hello 失败：",
            "寫入 hello 自我檢查失敗：",
            "Failed to send hello self-check: ",
        ),
        (
            "读取 hello 失败：",
            "讀取 hello 自我檢查失敗：",
            "Failed to read hello self-check: ",
        ),
        (
            "hello 响应不是合法 JSON：",
            "hello 回應不是有效的 JSON：",
            "hello self-check response is not valid JSON: ",
        ),
        (
            "hello 响应格式错误：",
            "hello 回應格式錯誤：",
            "Invalid hello self-check response format: ",
        ),
        (
            "读取说明文档失败：",
            "讀取說明文件失敗：",
            "Failed to read README: ",
        ),
        ("链接格式无效：", "連結格式無效：", "Invalid URL format: "),
        ("无效的网址：", "無效的網址：", "Invalid URL: "),
        (
            "请输入合法的网址：",
            "請輸入有效的網址：",
            "Enter a valid URL: ",
        ),
        (
            "读取浏览器登录态任务中断：",
            "讀取瀏覽器登入狀態任務中斷：",
            "Browser sign-in import interrupted: ",
        ),
        (
            "未找到流水线预设：",
            "找不到流水線預設：",
            "Pipeline preset not found: ",
        ),
        (
            "图片代理拒绝非光栅内容类型：",
            "圖片代理拒絕非點陣圖片內容類型：",
            "Image proxy rejected non-raster content type: ",
        ),
    ];

    for &(zh_prefix, hant_prefix, en_prefix) in RECURSIVE_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(zh_prefix) {
            let localized_rest = backend_text_for(rest, lang);
            let head = pick_lang(lang, hant_prefix, en_prefix);
            return Some(format!("{head}{localized_rest}"));
        }
    }

    if let Some(num) = trimmed.strip_prefix("未找到直播预约 #") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("找不到直播預約 #{num}"),
            Language::English => format!("Live reservation #{num} was not found"),
        });
    }
    if let Some(rt) = trimmed.strip_prefix("应用没有带运行时 ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("應用程式未內建執行環境 {rt}"),
            Language::English => format!("Runtime {rt} is not bundled"),
        });
    }
    if let Some(rt) = trimmed.strip_prefix("缺少运行时 ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("缺少執行環境 {rt}"),
            Language::English => format!("Missing runtime {rt}"),
        });
    }
    if let Some(dir) = trimmed.strip_prefix("源码包里没有目录 ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("原始碼壓縮包內沒有目錄 {dir}"),
            Language::English => format!("Directory {dir} not found in source archive"),
        });
    }
    if let Some(id) = trimmed.strip_prefix("未安装或未启用支持云离线（provides.cloud）的插件 ")
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("未安裝或未啟用支援雲離線（provides.cloud）的外掛 {id}"),
            Language::English => format!("Cloud offload plugin {id} is not installed or enabled"),
        });
    }
    None
}

fn localize_structured_backend(trimmed: &str, lang: Language) -> Option<String> {
    // 端口 <port> 无法使用：<cause>
    if let Some(rest) = trimmed.strip_prefix("端口 ")
        && let Some((port, cause)) = rest.split_once(" 无法使用：")
    {
        let loc_cause = backend_text_for(cause, lang);
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("連接埠 {port} 無法使用：{loc_cause}"),
            Language::English => format!("Port {port} is unavailable: {loc_cause}"),
        });
    }
    // 探活超时（><ms>ms）
    if let Some(inner) = trimmed
        .strip_prefix("探活超时（>")
        .and_then(|s| s.strip_suffix("ms）"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("探活逾時（>{inner}ms）"),
            Language::English => format!("Health check timed out (>{inner}ms)"),
        });
    }
    // 直播预约 #<id> ...
    if let Some(rest) = trimmed
        .strip_prefix("直播预约 #")
        .and_then(|s| s.strip_suffix(" 当前状态不支持立即检测"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("直播預約 #{rest} 目前狀態不支援立即檢測"),
            Language::English => {
                format!("Live reservation #{rest} cannot be checked in its current state")
            }
        });
    }
    if let Some(rest) = trimmed
        .strip_prefix("直播预约 #")
        .and_then(|s| s.strip_suffix(" 状态已变更，无法立即检测"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("直播預約 #{rest} 狀態已變更，無法立即檢測"),
            Language::English => {
                format!("Live reservation #{rest} changed state before it could be checked")
            }
        });
    }
    if let Some(max) = trimmed
        .strip_prefix("活跃直播预约最多同时保留 ")
        .and_then(|s| s.strip_suffix(" 条"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("活躍直播預約最多同時保留 {max} 條"),
            Language::English => {
                format!("Up to {max} active live reservations are allowed at once")
            }
        });
    }
    // 影视 / Torznab HTTP 状态与字段校验模板
    if let Some(code) = trimmed
        .strip_prefix("影视接口访问被拒绝或令牌无效（HTTP ")
        .and_then(|s| s.strip_suffix('）'))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("影視介面存取被拒絕或權杖無效（HTTP {code}）"),
            Language::English => {
                format!("Video API access denied or invalid token (HTTP {code})")
            }
        });
    }
    if let Some(code) = trimmed
        .strip_prefix("影视接口鉴权失败（HTTP ")
        .and_then(|s| s.strip_suffix("），请检查访问令牌"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("影視介面驗證失敗（HTTP {code}），請檢查存取權杖"),
            Language::English => {
                format!("Video API authentication failed (HTTP {code}); check access token")
            }
        });
    }
    if let Some(code) = trimmed.strip_prefix("影视接口返回异常状态码 HTTP ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("影視介面回傳異常狀態碼 HTTP {code}"),
            Language::English => format!("Video API returned HTTP {code}"),
        });
    }
    if let Some(code) = trimmed
        .strip_prefix("Torznab API Key 无效或无权访问（HTTP ")
        .and_then(|s| s.strip_suffix('）'))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("Torznab API Key 無效或無權存取（HTTP {code}）"),
            Language::English => {
                format!("Invalid Torznab API Key or access denied (HTTP {code})")
            }
        });
    }
    if let Some(code) = trimmed
        .strip_prefix("Torznab 鉴权失败（HTTP ")
        .and_then(|s| s.strip_suffix("），请检查 API Key"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("Torznab 驗證失敗（HTTP {code}），請檢查 API Key"),
            Language::English => {
                format!("Torznab authentication failed (HTTP {code}); check API Key")
            }
        });
    }
    if let Some(code) = trimmed
        .strip_prefix("Torznab 搜索接口返回 HTTP ")
        .or_else(|| trimmed.strip_prefix("Torznab 实例返回异常状态码 HTTP "))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("Torznab 介面回傳 HTTP {code}"),
            Language::English => format!("Torznab endpoint returned HTTP {code}"),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("缺少必填字段「")
        && let Some((label, key_tail)) = rest.split_once("」(")
        && let Some(key) = key_tail.strip_suffix(')')
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("缺少必填欄位「{label}」({key})"),
            Language::English => format!("Missing required field \"{label}\" ({key})"),
        });
    }
    if let Some(idx) = trimmed
        .strip_prefix("JSON 数组第 ")
        .and_then(|s| s.strip_suffix(" 项须为对象或网址字符串"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("JSON 陣列第 {idx} 項須為物件或網址字串"),
            Language::English => format!("JSON array item #{idx} must be an object or URL string"),
        });
    }
    if let Some(id) = trimmed
        .strip_prefix("实例 ")
        .and_then(|s| s.strip_suffix(" 不存在"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("執行個體 {id} 不存在"),
            Language::English => format!("Instance {id} does not exist"),
        });
    }
    if let Some(id) = trimmed
        .strip_prefix("未找到编号为 ")
        .and_then(|s| s.strip_suffix(" 的作品详情"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("找不到編號為 {id} 的作品詳情"),
            Language::English => format!("Work {id} was not found"),
        });
    }
    // 插件契约、云离线与进程/自检超时
    if let Some(id) = trimmed
        .strip_prefix("插件 ")
        .and_then(|s| s.strip_suffix(" 未安装、未启用或不可用"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("外掛 {id} 未安裝、未啟用或不可用"),
            Language::English => format!("Plugin {id} is not installed, enabled, or available"),
        });
    }
    if let Some(id) = trimmed
        .strip_prefix("插件 ")
        .and_then(|s| s.strip_suffix(" 未启用或不存在"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("外掛 {id} 未啟用或不存在"),
            Language::English => format!("Plugin {id} is not enabled or does not exist"),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("插件 ") {
        if let Some((id, ver)) = rest
            .split_once(" 为协议第 ")
            .and_then(|(id, r)| r.strip_suffix(" 版，不支持多源契约").map(|v| (id, v)))
        {
            return Some(match lang {
                Language::Hans => trimmed.to_owned(),
                Language::Hant => format!("外掛 {id} 為協定第 {ver} 版，不支援多源契約"),
                Language::English => {
                    format!(
                        "Plugin {id} uses protocol v{ver} and does not support multi-source contracts"
                    )
                }
            });
        }
        if let Some((id, contract)) = rest
            .split_once(" 未声明 ")
            .and_then(|(id, r)| r.strip_suffix(" 契约").map(|c| (id, c)))
        {
            return Some(match lang {
                Language::Hans => trimmed.to_owned(),
                Language::Hant => format!("外掛 {id} 未宣告 {contract} 契約"),
                Language::English => format!("Plugin {id} does not declare {contract} contract"),
            });
        }
        if let Some((id, scheme)) = rest
            .split_once(" 不支持 ")
            .and_then(|(id, r)| r.strip_suffix(" 协议的云离线").map(|s| (id, s)))
        {
            return Some(match lang {
                Language::Hans => trimmed.to_owned(),
                Language::Hant => format!("外掛 {id} 不支援 {scheme} 協定的雲離線"),
                Language::English => {
                    format!("Plugin {id} does not support {scheme} cloud offload")
                }
            });
        }
    }
    if let Some(scheme) = trimmed
        .strip_prefix("未安装支持 ")
        .and_then(|s| s.strip_suffix(" 的云离线插件：请先在插件市场安装并登录云离线插件"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => {
                format!("未安裝支援 {scheme} 的雲離線外掛：請先在外掛市場安裝並登入雲離線外掛")
            }
            Language::English => {
                format!(
                    "No cloud offload plugin installed for {scheme}; install and sign in to one in Plugins first"
                )
            }
        });
    }
    if let Some(secs) = trimmed
        .strip_prefix("插件操作超过 ")
        .and_then(|s| s.strip_suffix(" 秒未完成"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("外掛操作超過 {secs} 秒未完成"),
            Language::English => format!("Plugin operation timed out after {secs} s"),
        });
    }
    if let Some(secs) = trimmed
        .strip_prefix("hello 自检超过 ")
        .and_then(|s| s.strip_suffix(" 秒未响应"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("hello 自我檢查超過 {secs} 秒未回應"),
            Language::English => format!("hello self-check timed out after {secs} s"),
        });
    }
    if let Some(lock_file) = trimmed.strip_prefix("清单声明了 requires，包里却没有 ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("清單宣告了 requires，但套件內缺少 {lock_file}"),
            Language::English => {
                format!("Manifest declares requires, but {lock_file} is missing from package")
            }
        });
    }
    if let Some(rest) = trimmed.strip_prefix("包里的插件是 ") {
        if let Some((actual, expected)) = rest
            .split_once("，与索引里的 ")
            .and_then(|(a, r)| r.strip_suffix(" 不符").map(|b| (a, b)))
        {
            return Some(match lang {
                Language::Hans => trimmed.to_owned(),
                Language::Hant => format!("套件內的外掛為 {actual}，與索引中的 {expected} 不符"),
                Language::English => {
                    format!("Package plugin ID is {actual}, expected {expected} from index")
                }
            });
        }
        if let Some((actual, expected)) = rest.split_once("，不是 ") {
            return Some(match lang {
                Language::Hans => trimmed.to_owned(),
                Language::Hant => format!("套件內的外掛為 {actual}，而非 {expected}"),
                Language::English => {
                    format!("Package plugin ID is {actual}, expected {expected}")
                }
            });
        }
    }
    if let Some((actual, expected)) = trimmed
        .strip_prefix("包里的版本是 ")
        .and_then(|s| s.split_once("，与索引里的 "))
        .and_then(|(a, r)| r.strip_suffix(" 不符").map(|b| (a, b)))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("套件內的版本為 {actual}，與索引中的 {expected} 不符"),
            Language::English => {
                format!("Package version is {actual}, expected {expected} from index")
            }
        });
    }
    if let Some((actual, expected)) = trimmed
        .strip_prefix("包里的协议版本是 ")
        .and_then(|s| s.split_once("，与索引里的 "))
        .and_then(|(a, r)| r.strip_suffix(" 不符").map(|b| (a, b)))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("套件內的協定版本為 {actual}，與索引中的 {expected} 不符"),
            Language::English => {
                format!("Package protocol is v{actual}, expected v{expected} from index")
            }
        });
    }
    if let Some(addr) = trimmed.strip_prefix("无法连接 SOCKS5 代理 ") {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("無法連線至 SOCKS5 代理 {addr}"),
            Language::English => format!("Could not connect to SOCKS5 proxy {addr}"),
        });
    }
    if let Some(addr) = trimmed
        .strip_prefix("连接 HTTP 代理 ")
        .and_then(|s| s.strip_suffix(" 失败"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("連線至 HTTP 代理 {addr} 失敗"),
            Language::English => format!("Could not connect to HTTP proxy {addr}"),
        });
    }
    if let Some(code) = trimmed
        .strip_prefix("SOCKS5 代理连接目标失败（状态码 ")
        .and_then(|s| s.strip_suffix('）'))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("SOCKS5 代理連線目標失敗（狀態碼 {code}）"),
            Language::English => {
                format!("SOCKS5 proxy failed to connect to target (code {code})")
            }
        });
    }
    if let Some(limit) = trimmed
        .strip_prefix("BT 代理的用户名与密码各不能超过 ")
        .and_then(|s| s.strip_suffix(" 字节"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("BT 代理的使用者名稱與密碼各不得超過 {limit} 位元組"),
            Language::English => {
                format!("BT proxy username and password must each be at most {limit} bytes")
            }
        });
    }
    if let Some(id) = trimmed
        .strip_prefix("未找到云离线插件 ")
        .and_then(|s| s.strip_suffix("：已保留全部已下载分片与进度，请安装并启用该插件后继续"))
    {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => {
                format!(
                    "找不到雲離線外掛 {id}：已保留全部已下載分片與進度，請安裝並啟用該外掛後繼續"
                )
            }
            Language::English => {
                format!(
                    "Cloud offload plugin {id} was not found; downloaded shards and progress are preserved. Install and enable the plugin to resume."
                )
            }
        });
    }
    if let Some(name) = trimmed.strip_prefix("云离线插件「").and_then(|s| {
        s.strip_suffix("」尚未登录有效账号，请登录后继续（已保留全部已下载分片与进度）")
    }) {
        return Some(match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => {
                format!(
                    "雲離線外掛「{name}」尚未登入有效帳號，請登入後繼續（已保留全部已下載分片與進度）"
                )
            }
            Language::English => {
                format!(
                    "Cloud offload plugin \"{name}\" has no signed-in account; sign in to resume (downloaded shards and progress are preserved)."
                )
            }
        });
    }
    None
}

fn localize_install_what_for(what: &str, lang: Language) -> String {
    let trimmed = what.trim();
    if lang == Language::Hans {
        return trimmed.to_owned();
    }
    if trimmed == "插件包" {
        return pick_lang(lang, "外掛套件", "plugin package").to_owned();
    }
    if let Some(base) = trimmed.strip_suffix("的大小") {
        let loc_base = localize_install_what_for(base, lang);
        return match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("{loc_base} 的大小"),
            Language::English => format!("{loc_base} size"),
        };
    }
    if let Some(base) = trimmed.strip_suffix("的 SHA-256") {
        let loc_base = localize_install_what_for(base, lang);
        return match lang {
            Language::Hans => trimmed.to_owned(),
            Language::Hant => format!("{loc_base} 的 SHA-256"),
            Language::English => format!("{loc_base} SHA-256"),
        };
    }
    trimmed.to_owned()
}

/// 将插件安装失败原因格式化为三语提示。
fn install_error_text(cause: &solen_app::plugin::InstallError) -> String {
    use solen_app::plugin::InstallError as I;
    let lang = current();
    match cause {
        I::Download { what, message, .. } => {
            let loc_what = localize_install_what_for(what, lang);
            let loc_msg = backend_text_for(message, lang);
            tr_format!(
                "下载 {loc_what} 失败：{loc_msg}",
                "下載 {loc_what} 失敗：{loc_msg}",
                "Failed to download {loc_what}: {loc_msg}"
            )
        }
        I::Mismatch {
            what,
            expected,
            actual,
        } => {
            let loc_what = localize_install_what_for(what, lang);
            tr_format!(
                "{loc_what} 校验不符（期望 {expected}，实际 {actual}）",
                "{loc_what} 校驗不符（期望 {expected}，實際 {actual}）",
                "{loc_what} checksum mismatch (expected {expected}, got {actual})"
            )
        }
        I::Package(detail) => {
            let loc = backend_text_for(detail, lang);
            tr_format!(
                "插件包无效：{loc}",
                "外掛套件無效：{loc}",
                "Invalid plugin package: {loc}"
            )
        }
        I::Incompatible(reason) => incompat_reason(reason),
        I::Unsupported(detail) => {
            let loc = backend_text_for(detail, lang);
            tr_format!(
                "当前平台不支持安装：{loc}",
                "目前平台不支援安裝：{loc}",
                "Unsupported on this platform: {loc}"
            )
        }
        I::Disk(detail) => backend_text_for(detail, lang),
        I::Pip(detail) => {
            let loc = backend_text_for(detail, lang);
            tr_format!(
                "依赖库安装失败：{loc}",
                "相依套件安裝失敗：{loc}",
                "Failed to install dependencies: {loc}"
            )
        }
        I::Broken(detail) => {
            let loc = backend_text_for(detail, lang);
            tr_format!(
                "插件自检未通过：{loc}",
                "外掛自我檢查未通過：{loc}",
                "Plugin self-check failed: {loc}"
            )
        }
        I::Cancelled => tr!("安装已取消", "安裝已取消", "Installation cancelled").to_owned(),
    }
}

/// 将 PikPak 云端错误格式化为三语提示（避免底层 `hs_m3u8_core::Error` 中文直出）。
fn pikpak_error_text(cause: &solen_app::pikpak::Error) -> String {
    use solen_app::pikpak::Error as P;
    match cause {
        P::Transport(core_err) => solen_app::Failure::of(core_err).text(current()),
        P::Rejected(rej) => rej.to_string(),
        P::Unrecognized(detail) => tr_format!(
            "响应格式无法识别：{detail}",
            "回應格式無法識別：{detail}",
            "Unrecognized response format: {detail}"
        ),
        P::Verification(_) => tr!(
            "需要在浏览器中完成人机验证",
            "需要在瀏覽器中完成人機驗證",
            "Verification required in browser"
        )
        .to_owned(),
        P::Save(detail) => tr_format!(
            "无法保存刷新后的登录凭证：{detail}",
            "無法儲存重新整理後的登入憑證：{detail}",
            "Could not save refreshed session token: {detail}"
        ),
        P::LoginExpired => tr!(
            "登录授权已过期，请重新登录",
            "登入授權已過期，請重新登入",
            "Sign-in expired. Please sign in again."
        )
        .to_owned(),
        P::LoginDenied => tr!(
            "浏览器中已拒绝登录授权",
            "瀏覽器中已拒絕登入授權",
            "Sign-in was declined in the browser."
        )
        .to_owned(),
        P::LoggedOut => tr!(
            "已退出登录或切换了账号",
            "已登出或切換了帳號",
            "Signed out or account switched."
        )
        .to_owned(),
        P::NoRandom(detail) => tr_format!(
            "系统随机数不可用：{detail}",
            "系統隨機數不可用：{detail}",
            "System RNG unavailable: {detail}"
        ),
    }
}

/// 将插件与当前宿主不兼容的原因转为三语书面提示。
pub fn incompat_reason(reason: &solen_app::plugin::IncompatReason) -> String {
    use solen_app::plugin::IncompatReason as R;
    match reason {
        R::SolenVersion { required, current } => tr_format!(
            "需要 Solen {required} 或更高版本（当前为 {current}）",
            "需要 Solen {required} 或更高版本（目前為 {current}）",
            "Requires Solen {required} or later (current: {current})"
        ),
        R::Protocol {
            required,
            supported,
        } => {
            if supported.is_empty() {
                tr_format!(
                    "需要插件协议第 {required} 版（当前版本不支持）",
                    "需要外掛協定第 {required} 版（目前版本不支援）",
                    "Requires plugin protocol v{required} (not supported)"
                )
            } else {
                let list = supported
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(tr!("、", "、", ", "));
                tr_format!(
                    "需要插件协议第 {required} 版（当前支持第 {list} 版）",
                    "需要外掛協定第 {required} 版（目前支援第 {list} 版）",
                    "Requires plugin protocol v{required} (supported: v{list})"
                )
            }
        }
        R::UiVersion {
            required,
            supported,
        } => {
            if supported.is_empty() {
                tr_format!(
                    "需要插件界面协议第 {required} 版（当前版本不支持）",
                    "需要外掛介面協定第 {required} 版（目前版本不支援）",
                    "Requires plugin UI protocol v{required} (not supported)"
                )
            } else {
                let list = supported
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(tr!("、", "、", ", "));
                tr_format!(
                    "需要插件界面协议第 {required} 版（当前支持第 {list} 版）",
                    "需要外掛介面協定第 {required} 版（目前支援第 {list} 版）",
                    "Requires plugin UI protocol v{required} (supported: v{list})"
                )
            }
        }
        R::Runtime { runtime } => tr_format!(
            "需要当前版本不支持的运行时 {runtime}",
            "需要目前版本不支援的執行環境 {runtime}",
            "Requires unsupported runtime {runtime}"
        ),
        R::UnsupportedCapability { detail } => tr_format!(
            "需要当前版本不支持的插件能力（{detail}）",
            "需要目前版本不支援的外掛能力（{detail}）",
            "Requires unsupported plugin capability ({detail})"
        ),
    }
}

pub fn curl_error(error: &solen_app::curl::CurlError) -> String {
    use solen_app::curl::CurlError as E;
    match error {
        E::NotCurl => tr!(
            "请输入 curl 命令",
            "請輸入 curl 指令",
            "Enter a cURL command."
        )
        .to_owned(),
        E::Unclosed => tr!(
            "命令不完整，请检查引号和续行符",
            "指令不完整，請檢查引號和續行符號",
            "Check the quotes and line breaks in the incomplete cURL command."
        )
        .to_owned(),
        E::Shell(_) => tr!(
            "仅支持 curl 参数，请移除 shell 语法",
            "僅支援 curl 參數，請移除 shell 語法",
            "Remove shell syntax and use literal cURL arguments."
        )
        .to_owned(),
        E::MultipleCommands => tr!(
            "一次只支持一条 curl 命令",
            "一次僅支援一條 curl 指令",
            "Paste one cURL command at a time."
        )
        .to_owned(),
        E::NoUrl => tr!(
            "命令中没有地址",
            "指令中沒有網址",
            "The cURL command needs a URL."
        )
        .to_owned(),
        E::MultipleUrls => tr!(
            "命令中有多个地址，一次只能下载一个",
            "指令中有多個網址，一次只能下載一個",
            "Use a single URL in the cURL command."
        )
        .to_owned(),
        E::Glob => tr!(
            "如需按原样下载包含 [ ] 或 { } 的地址，请加 -g",
            "若要保留網址中的 [ ] 或 { }，請加上 -g",
            "Add -g to use [ ] or { } literally in the URL."
        )
        .to_owned(),
        E::BadUrl(url) => tr_format!(
            "仅支持 HTTP 或 HTTPS 链接（{url}）",
            "僅支援 HTTP 或 HTTPS 連結（{url}）",
            "Use an HTTP or HTTPS URL ({url})."
        ),
        E::MissingValue(opt) => tr_format!(
            "{opt} 后面缺少值",
            "{opt} 後面缺少值",
            "Missing value for {opt}."
        ),
        E::Method(method) => tr_format!(
            "仅支持 GET 请求，命令的请求方法是 {method}",
            "僅支援 GET 請求，指令的請求方法為 {method}",
            "This command uses {method}. Only GET requests are supported."
        ),
        E::Data(opt) => tr_format!(
            "{opt} 会发送请求体，仅支持不带请求体的 GET 请求",
            "{opt} 會傳送請求本文，僅支援不含本文的 GET 請求",
            "Remove {opt}. Only GET requests without a body are supported."
        ),
        E::CookieFile(path) => tr_format!(
            "-b 指定了 Cookie 文件（{path}），请改为 名=值",
            "-b 指定了 Cookie 檔案（{path}），請改用 名稱=值",
            "Use -b name=value in place of a cookie file ({path})."
        ),
        E::FromFile(opt) => tr_format!(
            "{opt} 需要读取文件，请把内容直接写入命令",
            "{opt} 需要讀取檔案，請將內容直接寫入指令",
            "Enter a value directly for {opt} without a file reference."
        ),
        E::NoPassword => tr!(
            "-u 缺少密码，格式应为 用户名:密码",
            "-u 缺少密碼，格式應為 使用者名稱:密碼",
            "Enter both credentials as -u username:password."
        )
        .to_owned(),
        E::UnknownOption(opt) => tr_format!(
            "不支持参数 {opt}，请删除后重试",
            "不支援參數 {opt}，請移除後再試",
            "Remove the unsupported option {opt} and try again."
        ),
        E::HeaderFormat(opt) => tr_format!(
            "{opt} 后面应为「名称: 值」",
            "{opt} 後面應為「名稱: 值」",
            "Use the format {opt} 'Name: value'."
        ),
        E::Header(detail) => tr_format!(
            "请求头无效 · {detail}",
            "請求標頭無效 · {detail}",
            "Invalid header · {detail}"
        ),
        E::DuplicateHeader(name) => tr_format!(
            "请只保留一条 {name} 请求头",
            "請只保留一個 {name} 請求標頭",
            "Keep only one {name} header."
        ),
        E::NotUtf8 => tr!(
            "命令中有非 UTF-8 字符",
            "指令中有非 UTF-8 字元",
            "Use UTF-8 text for the command."
        )
        .to_owned(),
        E::CrossOrigin { command, target } => tr_format!(
            "命令的地址（{command}）与任务的地址（{target}）不同源",
            "指令的網址（{command}）與任務的網址（{target}）不同源",
            "The command origin ({command}) must match the task origin ({target})."
        ),
    }
}

/// 自定义 DHT 引导节点格式错误的三语提示。
pub fn dht_bootstrap_error(error: &solen_app::DhtBootstrapError) -> String {
    use solen_app::DhtBootstrapError as E;
    match error {
        E::Format(entry) => tr_format!(
            "DHT 引导节点格式应为「主机:端口」：{entry}",
            "DHT 引導節點格式應為「主機:連接埠」：{entry}",
            "Use host:port format for DHT bootstrap node: {entry}"
        ),
        E::Ipv6(entry) => tr_format!(
            "DHT 引导节点 IPv6 地址无效：{entry}",
            "DHT 引導節點 IPv6 位址無效：{entry}",
            "Invalid IPv6 address for DHT bootstrap node: {entry}"
        ),
        E::Host(entry) => tr_format!(
            "DHT 引导节点主机无效：{entry}",
            "DHT 引導節點主機無效：{entry}",
            "Invalid host for DHT bootstrap node: {entry}"
        ),
        E::Port(entry) => tr_format!(
            "DHT 引导节点端口应在 1 到 65535 之间：{entry}",
            "DHT 引導節點連接埠應在 1 到 65535 之間：{entry}",
            "DHT bootstrap node port must be between 1 and 65535: {entry}"
        ),
    }
}

/// 必选音轨/字幕语言标签格式错误的三语提示。
pub fn track_language_error(error: &solen_app::TrackLanguageError) -> String {
    use solen_app::TrackLanguageError as E;
    match error {
        E::Empty => tr!(
            "语言标签不能为空",
            "語言標籤不能為空",
            "Language tag cannot be empty"
        )
        .to_owned(),
        E::TooLong(tag) => tr_format!(
            "语言标签过长：{tag}",
            "語言標籤過長：{tag}",
            "Language tag is too long: {tag}"
        ),
        E::InvalidTag(tag) => tr_format!(
            "无效的语言标签：{tag}",
            "無效的語言標籤：{tag}",
            "Invalid language tag: {tag}"
        ),
        E::InvalidPrimary(tag) => tr_format!(
            "无效的主语言代码：{tag}",
            "無效的主語言代碼：{tag}",
            "Invalid primary language code: {tag}"
        ),
        E::TooMany(count) => tr_format!(
            "必选语言最多设置 16 项（当前 {count} 项）",
            "必選語言最多設定 16 項（目前 {count} 項）",
            "Up to 16 required languages are allowed (got {count})"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_chinese_errors_map_cleanly_to_hant_and_english_including_nested_chains() {
        let cases = [
            (
                "未配置默认保存目录",
                "未設定預設儲存目錄",
                "Default download folder is not configured",
            ),
            ("探活超时", "探活逾時", "Health check timed out"),
            (
                "探活超时（>6000ms）",
                "探活逾時（>6000ms）",
                "Health check timed out (>6000ms)",
            ),
            (
                "影视接口网络请求失败：timed out",
                "影視介面網路請求失敗：timed out",
                "Video API network request failed: timed out",
            ),
            (
                "影视接口地址须以 http:// 或 https:// 开头",
                "影視介面位址須以 http:// 或 https:// 開頭",
                "Video API URL must start with http:// or https://",
            ),
            (
                "未找到可解析的分集线路",
                "找不到可解析的分集線路",
                "No resolvable episode stream found",
            ),
            (
                "全部可用线路均解析失败：影视接口网络请求失败：connection refused",
                "全部可用線路均解析失敗：影視介面網路請求失敗：connection refused",
                "All available streams failed to resolve: Video API network request failed: connection refused",
            ),
            (
                "磁力 infohash 格式无效",
                "磁力 infohash 格式無效",
                "Invalid magnet infohash format",
            ),
            (
                "构造磁力链接失败：empty input",
                "建構磁力連結失敗：empty input",
                "Failed to build magnet link: empty input",
            ),
            (
                "端口 6800 无法使用：Address already in use",
                "連接埠 6800 無法使用：Address already in use",
                "Port 6800 is unavailable: Address already in use",
            ),
            (
                "代理地址缺少有效主机或端口",
                "代理位址缺少有效主機或連接埠",
                "Proxy URL is missing a valid host or port",
            ),
            (
                "插件无法运行：hello 自检超过 10 秒未响应",
                "外掛無法執行：hello 自我檢查超過 10 秒未回應",
                "Plugin cannot run: hello self-check timed out after 10 s",
            ),
            (
                "当前任务未等待此插件登录",
                "目前任務未等待此外掛登入",
                "This task is not waiting for sign-in on this plugin",
            ),
        ];

        for (hans, expected_hant, expected_en) in cases {
            assert_eq!(backend_text_for(hans, Language::Hans), hans);
            assert_eq!(backend_text_for(hans, Language::Hant), expected_hant);
            assert_eq!(backend_text_for(hans, Language::English), expected_en);
        }
    }
}
