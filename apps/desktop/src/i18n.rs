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
            reason.clone(),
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
        E::Torrent(reason) => ("BT", reason.clone()),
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
        E::Update(reason) => (tr!("更新失败", "更新失敗", "Update failed"), reason.clone()),
        E::UpdateStranded(reason) => (
            tr!("更新未完成", "更新未完成", "Update incomplete"),
            reason.clone(),
        ),
        E::PluginIndex(reason) => (
            tr!(
                "无法读取插件仓库索引",
                "無法讀取外掛儲存庫索引",
                "Cannot read plugin index"
            ),
            reason.clone(),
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
    let trimmed = reason.trim();
    match trimmed {
        "该直播预约已超过计划结束时间，请重新创建预约" => tr!(
            "该直播预约已超过计划结束时间，请重新创建预约",
            "該直播預約已超過計畫結束時間，請重新建立預約",
            "This live reservation has passed its scheduled end time; create a new reservation"
        )
        .to_owned(),
        "请指定直播预约保存目录或先配置默认下载目录" => tr!(
            "请指定直播预约保存目录或先配置默认下载目录",
            "請指定直播預約儲存目錄或先設定預設下載目錄",
            "Choose a save folder for the live reservation or set a default download folder first"
        )
        .to_owned(),
        _ => {
            if let Some(num) = trimmed.strip_prefix("未找到直播预约 #") {
                return tr_format!(
                    "未找到直播预约 #{num}",
                    "找不到直播預約 #{num}",
                    "Live reservation #{num} was not found"
                );
            }
            if let Some(rest) = trimmed
                .strip_prefix("直播预约 #")
                .and_then(|s| s.strip_suffix(" 当前状态不支持立即检测"))
            {
                return tr_format!(
                    "直播预约 #{rest} 当前状态不支持立即检测",
                    "直播預約 #{rest} 目前狀態不支援立即檢測",
                    "Live reservation #{rest} cannot be checked in its current state"
                );
            }
            if let Some(rest) = trimmed
                .strip_prefix("直播预约 #")
                .and_then(|s| s.strip_suffix(" 状态已变更，无法立即检测"))
            {
                return tr_format!(
                    "直播预约 #{rest} 状态已变更，无法立即检测",
                    "直播預約 #{rest} 狀態已變更，無法立即檢測",
                    "Live reservation #{rest} changed state before it could be checked"
                );
            }
            if let Some(max) = trimmed
                .strip_prefix("活跃直播预约最多同时保留 ")
                .and_then(|s| s.strip_suffix(" 条"))
            {
                return tr_format!(
                    "活跃直播预约最多同时保留 {max} 条",
                    "活躍直播預約最多同時保留 {max} 條",
                    "Up to {max} active live reservations are allowed at once"
                );
            }
            if let Some(pid) = trimmed.strip_prefix("未找到流水线预设：") {
                return tr_format!(
                    "未找到流水线预设：{pid}",
                    "找不到流水線預設：{pid}",
                    "Pipeline preset not found: {pid}"
                );
            }
            trimmed.to_owned()
        }
    }
}

/// 将插件安装失败原因格式化为三语提示。
fn install_error_text(cause: &solen_app::plugin::InstallError) -> String {
    use solen_app::plugin::InstallError as I;
    match cause {
        I::Download { what, message, .. } => tr_format!(
            "下载 {what} 失败：{message}",
            "下載 {what} 失敗：{message}",
            "Failed to download {what}: {message}"
        ),
        I::Mismatch {
            what,
            expected,
            actual,
        } => tr_format!(
            "{what} 校验不符（期望 {expected}，实际 {actual}）",
            "{what} 校驗不符（期望 {expected}，實際 {actual}）",
            "{what} checksum mismatch (expected {expected}, got {actual})"
        ),
        I::Package(detail) => tr_format!(
            "插件包无效：{detail}",
            "外掛套件無效：{detail}",
            "Invalid plugin package: {detail}"
        ),
        I::Incompatible(reason) => incompat_reason(reason),
        I::Unsupported(detail) => tr_format!(
            "当前平台不支持安装：{detail}",
            "目前平台不支援安裝：{detail}",
            "Unsupported on this platform: {detail}"
        ),
        I::Disk(detail) => detail.clone(),
        I::Pip(detail) => tr_format!(
            "依赖库安装失败：{detail}",
            "相依套件安裝失敗：{detail}",
            "Failed to install dependencies: {detail}"
        ),
        I::Broken(detail) => tr_format!(
            "插件自检未通过：{detail}",
            "外掛自我檢查未通過：{detail}",
            "Plugin self-check failed: {detail}"
        ),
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
