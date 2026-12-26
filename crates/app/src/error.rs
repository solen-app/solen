//! 业务层的错误。

use crate::TaskId;

#[derive(Debug, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum IoAction {
    #[error("创建")]
    Create,
    #[error("加锁")]
    Lock,
    #[error("设置权限")]
    SetPermissions,
    #[error("检查")]
    Check,
    #[error("启动")]
    Start,
    #[error("打开")]
    Open,
    #[error("规整")]
    Normalize,
    #[error("读取")]
    Read,
    #[error("删除")]
    Delete,
}
#[derive(Debug, thiserror::Error)]
pub enum TimeoutAction {
    #[error("检测网络")]
    Network,
    #[error("读{0}的任务目录")]
    Inspect(TaskId),
    #[error("放弃{0}")]
    Discard(TaskId),
    #[error("检查保存目录 {}", .0.display())]
    CheckFolder(std::path::PathBuf),
}
#[derive(Debug, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryError {
    #[error("请填写 GitHub 仓库地址（<所有者>/<仓库>）")]
    Empty,
    #[error("仅支持 GitHub 仓库地址（github.com/<所有者>/<仓库>）")]
    Host,
    #[error("GitHub 仓库地址不能包含查询参数或片段")]
    Query,
    #[error("GitHub 仓库地址应为 https://github.com/<所有者>/<仓库>")]
    Format,
    #[error("默认官方插件仓库不可移除")]
    Builtin,
    #[error("仓库地址无法解析：{0}")]
    Parse(String),
    #[error("插件仓库 {0} 已添加")]
    Duplicate(String),
    #[error("尚未添加插件仓库 {0}")]
    Missing(String),
    #[error("最多可添加 {0} 个第三方插件仓库")]
    Limit(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BatchError {
    #[error("{0}已开始下载")]
    AlreadyStarted(crate::BatchId),
    #[error("{batch}中没有条目 {}", .item.0)]
    ItemNotFound {
        batch: crate::BatchId,
        item: crate::BatchItemId,
    },
    #[error("请至少勾选一项可下载的内容")]
    NothingChecked,
    #[error("本批没有与该 cURL 命令同源且需补充请求头的失败条目")]
    NoMatchingCurlTarget,
    #[error("种子文件或磁力链接无效：{0}")]
    InvalidTorrentSource(String),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 调用方给的值不合要求（如没法存的选轨偏好、不是 UTF-8 的输出路径）
    #[error("参数不合要求：{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Batch(#[from] BatchError),
    #[error("保存目录应为绝对路径：{}", .0.display())]
    RelativeFolder(std::path::PathBuf),
    #[error("内置网页同时开 {} 到 {} 个：{}", crate::Settings::WEB_PAGES.start(), crate::Settings::WEB_PAGES.end(), .0)]
    WebPages(u8),
    #[error("同时下载数应在 {} 到 {} 个之间：{}", crate::Settings::MAX_CONCURRENT.start(), crate::Settings::MAX_CONCURRENT.end(), .0)]
    MaxConcurrent(u8),
    #[error("BT 监听端口应在 {} 到 {} 之间：{}", crate::Settings::TORRENT_PORT.start(), crate::Settings::TORRENT_PORT.end(), .0)]
    TorrentPort(u16),
    #[error("BT 监听端口 {0} 已被其他程序占用，请更换端口")]
    TorrentPortInUse(u16),
    #[error(transparent)]
    DhtBootstrap(#[from] crate::settings::DhtBootstrapError),
    #[error(transparent)]
    TrackLanguage(#[from] crate::settings::TrackLanguageError),
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error("参数不合要求：{0}")]
    Intake(#[from] crate::intake::InputError),
    /// 任务存储读写失败（盘满、文件被删、权限）；照原样报出，不可重试与否看包着的原因
    #[error("任务存储出错：{0}")]
    Store(#[from] rusqlite::Error),
    /// 任务存储里的内容认不出：本应用写入的都能读回，读不回即文件被改动过或被别的程序写过
    #[error("任务存储中的内容无法识别：{0}")]
    Corrupt(String),
    /// 任务库由更高版本的 Solen 升级过；若同目录保留了兼容旧版本的迁移前备份，附上恢复指引
    #[error("{}", newer_schema_message(*.found, *.supported, .path.as_deref(), .restore_backup.as_deref()))]
    NewerSchema {
        found: usize,
        supported: usize,
        path: Option<std::path::PathBuf>,
        restore_backup: Option<std::path::PathBuf>,
    },
    #[error("没有{0}")]
    NotFound(TaskId),
    #[error("没有{0}")]
    BatchNotFound(crate::BatchId),
    /// 任务正在运行，这个操作要等它停下
    #[error("{0}正在运行")]
    Running(TaskId),
    /// 任务正在放弃（停下、删任务目录），不能再继续或移除
    #[error("{0}正在放弃")]
    Discarding(TaskId),
    /// 只从列表移除（不删任务目录）只用于已完成或没有自己的任务目录的任务
    #[error("{0}没有完成，要连同任务目录一起放弃")]
    NotFinished(TaskId),
    /// 已完成的任务不能再继续
    #[error("{0}已完成")]
    AlreadyDone(TaskId),
    /// 只有 HLS 任务有的操作（只写出已录的、改存本地 HLS）用在了别的任务上
    #[error("{0}不是 HLS 任务")]
    NotHls(TaskId),
    /// 任务没有自己的任务目录（见 [`crate::Task::work_dir`]），不能继续
    #[error("{0}没有自己的任务目录，只能从列表移除")]
    NoWorkDir(TaskId),
    /// 放弃时任务目录没删干净（里面有不是本库写的文件，或删除出错）：任务留在存储里，处理后可再放弃
    #[error("{id}的任务目录未能完全删除，任务保留在列表中：{}", join(.leftovers))]
    WorkDirLeft {
        id: TaskId,
        leftovers: Vec<hs_m3u8_core::Leftover>,
    },
    /// 磁盘操作超时（如网络盘没有响应）：`action` 为在做什么；可重试
    #[error("{action}超过 {} 秒没有结果", .after.as_secs())]
    TimedOut {
        action: TimeoutAction,
        after: std::time::Duration,
    },
    /// 放弃时任务目录删了、存储里的记录没删掉：`leftovers` 为核心报出的残留（之后不再报），`cause` 为删记录时的错误；
    /// 再放弃一次即删掉记录
    #[error("{id}的任务目录已删除，记录未能删除（{cause}），请再次放弃{}", left(.leftovers))]
    RecordNotDeleted {
        id: TaskId,
        leftovers: Vec<hs_m3u8_core::Leftover>,
        cause: Box<Error>,
    },
    /// 服务已关闭（[`crate::Service::close`]），不再开始任务
    #[error("正在退出，不再开始任务")]
    Closed,
    #[error("交接超时，下载由浏览器继续")]
    HandoffExpired,
    /// 新任务的输出或任务目录与存储里已有任务的输出或任务目录相同
    #[error("路径已被另一个任务使用：{}", .0.display())]
    PathTaken(std::path::PathBuf),
    /// 放弃没做完（中途出错、超时或应用退出），任务目录可能已删了一部分：不能继续，只能再放弃
    #[error("{0}的放弃未完成，需要再次放弃")]
    DiscardUnfinished(TaskId),
    /// 任务存储已被另一个运行中的应用打开；两个应用同时改同一份任务会互相覆盖状态
    #[error("任务存储已被另一个运行中的 Solen 打开：{}", .0.display())]
    InUse(std::path::PathBuf),
    /// 核心库报的错误
    #[error(transparent)]
    Core(#[from] hs_m3u8_core::Error),
    /// BT 引擎（libtorrent）报的错误，或等它一步的结果超时；说明里 libtorrent 的部分为英文
    #[error("BT：{0}")]
    Torrent(String),
    /// 应用更新没成（查不到、下载不了、签名不符、装不上）：说明里写明哪一步与原因；已装的版本不受影响
    #[error("更新：{0}")]
    Update(String),
    #[error("无法获取最新版本：{0}")]
    UpdateCheck(#[source] hs_m3u8_core::Error),
    /// 应用更新换到一半，新旧两份都没在原来的位置：说明里写明各在哪、怎么处理；不能再试
    #[error("更新未完成：{0}")]
    UpdateStranded(String),
    /// BT 任务在做种：再开始做种时，或从列表移除等它停下的期间又开始了做种
    #[error("{0}正在做种")]
    Seeding(TaskId),
    /// 新建的 BT 任务的种子已在这个任务里：两个任务会写同一批文件
    #[error("这个种子已在{0}里")]
    TorrentTaken(TaskId),
    /// 放弃 BT 任务时下了的文件没删干净（里面有不是这个种子的文件，或删除出错）：任务留在存储里，处理后可再放弃
    #[error("{id}下载的文件未能完全删除，任务保留在列表中：{cause}")]
    ContentLeft { id: TaskId, cause: Box<Error> },
    /// 用云离线前要先登录网盘
    #[error("未登录 PikPak")]
    NotLoggedIn,
    /// 这个平台没有随应用带的插件运行时：插件装不了
    #[error("此平台不支持插件")]
    PluginUnavailable,
    /// 没有这个插件（没装，或仓库里没有）
    #[error("没有插件 {0}")]
    PluginNotFound(String),
    /// 插件正在安装或换版本：等它做完
    #[error("插件 {0} 正在安装或更新")]
    PluginBusy(String),
    /// 插件仓库的索引取不到或认不出：原因；已装的插件不受影响
    #[error("无法获取插件仓库的索引：{0}")]
    PluginIndex(String),
    /// 插件要的权限不在用户确认过的里面：那次安装什么也没留
    #[error("插件 {id} 要的权限未经确认：{}", permissions(.missing))]
    Permissions {
        id: String,
        missing: Vec<solen_plugin::Permission>,
    },
    /// 装插件没成（下载、核对、解包、依赖库、自检）
    #[error(transparent)]
    Install(#[from] solen_plugin::InstallError),
    /// 改动之后重合主机的记录不成立（几个已启用的插件都认的主机没有指向其中之一的记录）：程序错误，那次改动什么也没写
    #[error("重合主机的记录不成立：{0}")]
    SitePlugin(solen_plugin::InvariantViolation),
    /// 调网盘的接口失败（提交、登录等不在任务里做的）
    #[error(transparent)]
    PikPak(#[from] solen_cloud::pikpak::Error),
    /// 文件系统或系统资源的操作失败：建存储所在的目录、设权限、给存储加锁、取名时检查路径是否已存在、启动 tokio
    /// 运行时；照原样报出
    #[error("{action} {path} 失败：{cause}")]
    Io {
        action: IoAction,
        path: std::path::PathBuf,
        cause: std::io::Error,
    },
}

impl Error {
    /// 写存储时违反了表的约束（CHECK、NOT NULL 等）：本应用写的值与表结构不一致，不是外部故障。
    pub(crate) fn violates_constraint(&self) -> bool {
        matches!(
            self,
            Error::Store(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == rusqlite::ErrorCode::ConstraintViolation
        )
    }
}

fn permissions(missing: &[solen_plugin::Permission]) -> String {
    missing
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("、")
}

fn newer_schema_message(
    found: usize,
    supported: usize,
    path: Option<&std::path::Path>,
    restore_backup: Option<&std::path::Path>,
) -> String {
    let base = format!(
        "任务库结构版本为 v{found}，当前版本的 Solen 仅支持至 v{supported}，请升级到更新版本"
    );
    let Some(backup) = restore_backup else {
        return base;
    };
    let backup_name = backup
        .file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| backup.display().to_string(), str::to_owned);
    let target_name = path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("tasks.sqlite");
    format!(
        "{base}；若确需回退当前版本，可退出 Solen 后在数据目录将自动备份 {backup_name} 覆盖恢复为 {target_name}"
    )
}

fn join(leftovers: &[hs_m3u8_core::Leftover]) -> String {
    leftovers
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("；")
}

/// 残留的说明接在句末；没有时为空。
fn left(leftovers: &[hs_m3u8_core::Leftover]) -> String {
    if leftovers.is_empty() {
        String::new()
    } else {
        format!("；未能删除：{}", join(leftovers))
    }
}
